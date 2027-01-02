//! TCP 服务端 / 客户端：分片流式传输、ACK/NACK、Token 校验、发送调度器。
//!
//! Phase 1 实现直连短连接传输（每次传输一条 TCP 连接，控制帧独立连接，
//! 天然满足「控制不排队、不被大文件阻塞」）；压缩 / 去重探询 / 续传协商在
//! Phase 3 接入。

use crate::error::Result;
use crate::message::{
    self, CHUNK_SIZE, Envelope, MsgType, PipeLevel, read_frame, total_chunks_for, write_frame,
};
use crate::netprobe::{self};
use crate::pipe::TransferTask;
use crate::state::{AppState, InboxEntry, LogEntry, PeerInfo, SseEvent};
use anyhow::{Context, bail};
use iroh::endpoint::Connection;
use serde_json::json;
use socket2::{SockRef, TcpKeepalive};
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};

/// v2.2: 大文件并行传输参数。
/// 并行流数——固定 4，可由环境变量 `ARLINK_PARALLEL` 覆盖。
/// v2.2.1: 已被 `SpeedWindow::recommended_concurrency()`（带宽驱动，2/4/8 路）接管，
/// 此处仅作冷启动兜底基准（推荐并发冷启动返回 4，与默认一致）。
const PARALLEL_STREAMS: usize = 4;
/// 触发并行的最小文件字节（>256MB）。
/// v2.2.1: 门槛从 256MB 降到 16MB，让中文件也能吃上并行（P0）。
const PARALLEL_MIN_SIZE: u64 = 16 * 1024 * 1024;

/// 单文件并行路数：由当前实测带宽推导（2/4/8 路），上限 8（防 OOM）。
/// 复用 SpeedWindow::recommended_concurrency()，与 set_limit(文件数) 解耦。
/// 冷启动（无样本）返回 4；连续带宽暴跌时自动收缩，连续上涨时自动拉满。
async fn parallel_streams_for(state: &Arc<AppState>) -> usize {
    let n = state.speed.read().await.recommended_concurrency();
    n.clamp(1, 8) // 至少 1，至多 8
}

/// 接收端主循环空闲超时：两路（stream0 / 并行流 channel）都这么久没分片到达，
/// 判定对端已异常消失，退出并保留 tmp 断点（下次可续传），避免任务永久挂起。
const RECV_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 发送端等待接收端最终 Ack/Nack 的超时。
///
/// 接收端拿到最后一片后还要做「合并 + BLAKE3 全量校验 + 落盘（大文件夹还要解 tar）」，
/// 慢盘上可能耗时较久，故给到 120s；但绝不能像旧实现那样无限等待——
/// 一旦对端异常，整条发送队列会被永久卡死，后续文件全部发不出去。
const ACK_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// 建立 TCP 连接并设置 keepalive（Windows 下 NAT 保活特别重要）。
///
/// v2.0 保留：Phase 6 后消息/文件/快照/测速客户端均改走 iroh，本 helper 暂无调用者，
/// 作为 LAN 直连 TCP 回退能力保留（TCP 服务端 `run_server`/`handle_conn` 仍常驻）。
#[allow(dead_code)]
pub async fn connect_keepalive(addr: &str) -> Result<TcpStream> {
    let stream = TcpStream::connect(addr).await?;
    let ka = TcpKeepalive::new().with_time(Duration::from_secs(15));
    let s = SockRef::from(&stream);
    s.set_tcp_keepalive(&ka)?;
    Ok(stream)
}

/// 启动 TCP 服务端监听（阻塞直到 shutdown）。
pub async fn run_server(state: Arc<AppState>) -> Result<()> {
    let addr = format!("0.0.0.0:{}", state.tcp_port);
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("TCP 监听绑定失败: {addr}"))?;
    tracing::info!("TCP 服务端监听 {addr}");
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => {
                tracing::info!("TCP 服务端收到关闭信号，停止接受新连接");
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        // 设置 TCP keepalive（Windows NAT 保活）
                        let ka = TcpKeepalive::new().with_time(Duration::from_secs(15));
                        let s = SockRef::from(&stream);
                        if let Err(e) = s.set_tcp_keepalive(&ka) {
                            tracing::warn!("设置 keepalive 失败: {e}");
                        }
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(e) = handle_conn(st, stream, peer_addr).await {
                                tracing::debug!("连接 {peer_addr} 处理结束: {e}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!("accept 失败: {e}"),
                }
            }
        }
    }
    Ok(())
}

/// v2.2.2 传输修复：TCP 被动接入时登记对端设备。
///
/// 根因：主动方 manual_connect 握手成功会 upsert_peer_online，被动方却只回 Ack、
/// 不做任何登记 → 「A 连 B」只有 A 看得见 B，B 的设备列表里没有 A，B 想回消息时
/// resolve_target 直接找不到对端。
///
/// 策略：
/// - 以 env.node_id 为主键（空则跳过、交给 mDNS）；
/// - ip 用 TCP 连接真实源地址（比对端自报可信）；
/// - 从 env.extra 取对端自报的 tcp_port / api_port；
/// - 仅在字段为占位（0 / 0.0.0.0）时写入，绝不覆盖 mDNS 已探到的准确值；
/// - 有补全则 save_known_peers 持久化。
async fn register_inbound_peer(
    state: &Arc<AppState>,
    env: &Envelope,
    peer_addr: std::net::SocketAddr,
) {
    let Some(peer_nid) = &env.node_id else {
        tracing::warn!("[register_inbound] Hello 未携带 node_id，跳过登记（交给 mDNS）");
        return;
    };
    if peer_nid.is_empty() {
        return;
    }
    if peer_nid == state.iroh.node_id() {
        tracing::warn!("[register_inbound] 对端 node_id 与本机相同，跳过登记（身份撞车）");
        return;
    }

    // 先登记在线（新建设备时 ip=0.0.0.0, 端口=0, token_ok 由内部校验）
    crate::discover::upsert_peer_online(state, peer_nid, &env.from, true).await;

    // 从 extra 解析对端自报端口
    let (extra_tcp, extra_api) = if let Some(extra) = &env.extra {
        let t = extra
            .get("tcp_port")
            .and_then(|v| v.as_u64())
            .map(|v| v as u16)
            .unwrap_or(0);
        let a = extra
            .get("api_port")
            .and_then(|v| v.as_u64())
            .map(|v| v as u16)
            .unwrap_or(0);
        (t, a)
    } else {
        (0u16, 0u16)
    };

    let mut changed = false;
    let mut peers = state.peers.write().await;
    if let Some(p) = peers.get_mut(peer_nid) {
        // ip：用连接真实源地址，仅占位时写入
        if p.ip.is_unspecified() {
            p.ip = peer_addr.ip();
            changed = true;
        }
        // tcp_port：优先用对端 extra 自报，其次默认 8120
        if p.tcp_port == 0 {
            p.tcp_port = if extra_tcp != 0 { extra_tcp } else { 8120 };
            changed = true;
        }
        // api_port：优先用对端 extra 自报，其次默认 8221
        if p.api_port == 0 {
            p.api_port = if extra_api != 0 { extra_api } else { 8221 };
            changed = true;
        }
        tracing::info!(
            "[register_inbound] 对端已登记: device={}, ip={}, tcp_port={}, api_port={}, online={}, token_ok={}",
            p.device,
            p.ip,
            p.tcp_port,
            p.api_port,
            p.online,
            p.token_ok
        );
    }
    drop(peers);

    if changed {
        crate::discover::save_known_peers(state).await;
    }
}

/// 处理单条入站连接：循环读帧，逐帧鉴权与分发。
async fn handle_conn(
    state: Arc<AppState>,
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
) -> Result<()> {
    loop {
        let (env, payload) = match read_frame(&mut stream).await {
            Ok(v) => v,
            Err(_) => break, // 对端关闭或读尽
        };
        // §2.4 step3：逐帧校验 Token 摘要，不匹配直接断开
        if env.token_hash != state.token_hash {
            tracing::warn!("来自 {peer_addr} 的连接 Token 不匹配，断开");
            break;
        }

        // v2.3.2 / v2.5：用帧内 node_id（发送端已随帧上报）或 IP 反查 peers 判准入。
        let sender_nid = env.node_id.clone().unwrap_or_default();
        let denied_sender = if !sender_nid.is_empty() {
            state.is_peer_denied(&sender_nid).await
        } else {
            let ip = peer_addr.ip().to_string();
            let found = {
                let peers = state.peers.read().await;
                peers
                    .values()
                    .find(|p| p.ip.to_string() == ip)
                    .map(|p| p.node_id.clone())
            };
            match found {
                Some(nid) if !nid.is_empty() => state.is_peer_denied(&nid).await,
                _ => false,
            }
        };
        if denied_sender {
            tracing::warn!("来自 {peer_addr} 的连接来自被拒设备，丢弃帧");
            break;
        }

        // v2.5.8 速度回归修复：每个入站帧都自带 node_id + token_hash，
        // 在帧入口按需登记对端（仅未知/离线时），发送端就不必再单独发 Hello 并等 Ack，
        // 省掉一次完整 TCP 往返，恢复到 v2.3.2「连上即发」的同 WiFi 秒达速度；
        // 同时保留 v2.2.2「A 连 B，B 也能看到 A」的被动登记能力。
        if !sender_nid.is_empty() && sender_nid != state.iroh.node_id() {
            let need_reg = {
                let peers = state.peers.read().await;
                peers
                    .get(&sender_nid)
                    .map(|p| !p.online || p.tcp_port == 0)
                    .unwrap_or(true)
            };
            if need_reg {
                register_inbound_peer(&state, &env, peer_addr).await;
            }
        }

        match env.kind {
            MsgType::Hello | MsgType::Ping => {
                tracing::info!(
                    "[handle_conn] 收到 {} from={} node_id={:?} addr={peer_addr}",
                    if env.kind == MsgType::Hello {
                        "Hello"
                    } else {
                        "Ping"
                    },
                    env.from,
                    env.node_id
                );
                // v2.2.2 传输修复：被动接入时登记对端（解决「A连B，B看不到A」）
                register_inbound_peer(&state, &env, peer_addr).await;

                let mut ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                // v2.0：Hello/Ping 的 Ack 回带本机 NodeId，供发起端跨子网握手回填对端 NodeId
                ack.node_id = Some(state.iroh.node_id().to_string());
                // v2.2.2 传输修复：Ack 回带本机监听端口，供对端补全信息（双向对称）
                ack.extra = Some(json!({
                    "tcp_port": state.tcp_port,
                    "api_port": state.api_port,
                }));
                write_frame(&mut stream, &ack, &[]).await?;
            }
            MsgType::SpeedProbe => {
                // 回显：原样把 payload 送回，供发送端测 RTT / 吞吐
                let mut echo = Envelope::control(
                    MsgType::SpeedEcho,
                    &state.device,
                    &env.from,
                    &state.token_hash,
                );
                echo.msg_id = env.msg_id.clone();
                write_frame(&mut stream, &echo, &payload).await?;
            }
            MsgType::Message => {
                let text = env.text.clone().unwrap_or_default();
                tracing::info!("收到消息 from={}: {text}", env.from);
                state.emit(SseEvent::new(
                    "message",
                    json!({
                        "from": env.from,
                        "text": text,
                        "msg_id": env.msg_id,
                        "thumb": env.thumb.clone(),
                    }),
                ));
                // ARLink Agent Link：文本帧落盘，供 AI 经 `agent recv` 增量轮询
                state
                    .push_agent_log(LogEntry {
                        msg_id: env.msg_id.clone(),
                        from_device: env.from.clone(),
                        to_device: state.device.clone(),
                        ts: chrono::Utc::now().timestamp(),
                        kind: "text".to_string(),
                        reply_to: None,
                        body: text.clone(),
                        thumb: env.thumb.clone(),
                        cursor: 0,
                    })
                    .await;
                let ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                write_frame(&mut stream, &ack, &[]).await?;
            }
            MsgType::GroupMessage => {
                let text = env.text.clone().unwrap_or_default();
                tracing::info!("收到群聊消息 from={}: {text}", env.from);
                state.emit(SseEvent::new(
                    "group_message",
                    json!({
                        "from": env.from,
                        "text": text,
                        "msg_id": env.msg_id,
                        "thumb": env.thumb.clone(),
                    }),
                ));
                // ARLink Agent Link：群聊文本也落盘（kind="text"）
                state
                    .push_agent_log(LogEntry {
                        msg_id: env.msg_id.clone(),
                        from_device: env.from.clone(),
                        to_device: state.device.clone(),
                        ts: chrono::Utc::now().timestamp(),
                        kind: "text".to_string(),
                        reply_to: None,
                        body: text.clone(),
                        thumb: env.thumb.clone(),
                        cursor: 0,
                    })
                    .await;
                // 群聊消息不入收件箱——仅在 SSE 实时广播
                let ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                write_frame(&mut stream, &ack, &[]).await?;
            }
            MsgType::Snapshot => {
                tracing::info!("收到快照 from={}", env.from);
                state.emit(SseEvent::new(
                    "snapshot",
                    env.extra.clone().unwrap_or(json!({})),
                ));
                let ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                write_frame(&mut stream, &ack, &[]).await?;
            }
            MsgType::Probe => {
                // §2.7 去重探询：查本机去重表，回 Have/Need
                let hash = env.blake3.clone().unwrap_or_default();
                let have = state.dedup.read().await.contains(&hash);
                let reply_kind = if have { MsgType::Have } else { MsgType::Need };
                let reply =
                    Envelope::control(reply_kind, &state.device, &env.from, &state.token_hash);
                write_frame(&mut stream, &reply, &[]).await?;
            }
            MsgType::ProbeResume => {
                // §2.6 断点续传询问：接收端查缺失分片并回 Need
                recv_file_stream(&state, &mut stream, env, payload).await?;
            }
            MsgType::File => {
                recv_file_stream(&state, &mut stream, env, payload).await?;
            }
            other => {
                tracing::debug!("暂不处理的帧类型: {other:?}");
            }
        }
    }
    Ok(())
}

/// 入站单文件硬上限（默认 4GB，容纳用户 1.2G 文件夹归档；`ARLINK_MAX_INBOUND_MB` 可收紧）。
/// 防止被他人推送超大文件耗尽本机磁盘与流量。
fn max_inbound_bytes() -> u64 {
    std::env::var("ARLINK_MAX_INBOUND_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(4 * 1024 * 1024 * 1024)
}

/// 超限拒收并回 Nack，让发送端立即停止而不是干等超时。
async fn reject_oversized<S: AsyncWrite + Unpin + Send>(
    state: &Arc<AppState>,
    stream: &mut S,
    first: &Envelope,
    limit: u64,
) -> Result<()> {
    tracing::warn!(
        "[inbound] 拒收超限文件 {} ({} 字节 > {} 字节) from {}",
        first.filename.as_deref().unwrap_or("?"),
        first.size,
        limit,
        first.from
    );
    let nack = Envelope::control(MsgType::Nack, &state.device, &first.from, &state.token_hash);
    let _ = write_frame(stream, &nack, &[]).await;
    bail!("入站文件超过上限（{} > {} 字节）", first.size, limit)
}

/// 接收一次完整文件传输：首帧可能是 `File`（首次）或 `ProbeResume`（续传询问）。
/// 支持断点续传（§2.6）：`tmp/{msg_id}/meta.json` 持久化已收分片，
/// 中断 / 重启后从缺失分片续收，不重传全部。
pub(crate) async fn recv_file_stream<S>(
    state: &Arc<AppState>,
    stream: &mut S,
    first: Envelope,
    first_payload: Vec<u8>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let limit = max_inbound_bytes();
    if first.size > limit {
        return reject_oversized(state, stream, &first, limit).await;
    }
    // 续传入口：发送端先发 ProbeResume 询问缺失分片
    let (tmp_dir, mut meta, total, first_env, first_pl) = if first.kind == MsgType::ProbeResume {
        let blake3 = first.blake3.clone().unwrap_or_default();
        let root = state.dirs.tmp.clone();
        let meta = match crate::resume::find_meta_by_blake3(&root, &blake3) {
            Some(m) => m,
            None => crate::resume::ResumeMeta {
                msg_id: first.msg_id.clone(),
                filename: first
                    .filename
                    .clone()
                    .unwrap_or_else(|| "unnamed".to_string()),
                size: first.size,
                total_chunks: first.total_chunks.max(1),
                blake3: blake3.clone(),
                from_device: first.from.clone(),
                received_chunks: Vec::new(),
                created_at: chrono::Utc::now().timestamp(),
            },
        };
        let tmp_dir = state.dirs.tmp_for(&meta.msg_id);
        tokio::fs::create_dir_all(&tmp_dir).await?;
        let missing = if meta.is_complete() {
            Vec::new()
        } else {
            meta.missing()
        };
        // Need 回复携带对端存储的 msg_id，令发送端后续分片落入既有 tmp 目录
        let mut reply =
            Envelope::control(MsgType::Need, &state.device, &first.from, &state.token_hash);
        reply.msg_id = meta.msg_id.clone();
        reply.blake3 = Some(blake3);
        reply.missing = Some(missing.clone());
        write_frame(stream, &reply, &[]).await?;
        if missing.is_empty() {
            // 对端已有全部分片：直接合并 + 回 ACK
            return finish_recv(state, stream, &tmp_dir, &meta).await;
        }
        // 继续读发送端随后发来的缺失 File 分片（下一帧即第一个缺失分片）
        let (env, payload) = read_frame(stream).await?;
        if env.token_hash != state.token_hash {
            bail!("分片 Token 不匹配");
        }
        if env.kind != MsgType::File || env.msg_id != meta.msg_id {
            bail!("续传意外帧，期望文件分片");
        }
        let total = meta.total_chunks;
        (tmp_dir, meta, total, env, payload)
    } else {
        let msg_id = first.msg_id.clone();
        let total = first.total_chunks.max(1);
        let tmp_dir = state.dirs.tmp_for(&msg_id);
        tokio::fs::create_dir_all(&tmp_dir).await?;
        let filename = first
            .filename
            .clone()
            .unwrap_or_else(|| "unnamed".to_string());
        let expected_hash = first.blake3.clone().unwrap_or_default();
        let meta = match crate::resume::load_meta(&tmp_dir) {
            Some(m) => m,
            None => crate::resume::ResumeMeta {
                msg_id: msg_id.clone(),
                filename: filename.clone(),
                size: first.size,
                total_chunks: total,
                blake3: expected_hash.clone(),
                from_device: first.from.clone(),
                received_chunks: Vec::new(),
                created_at: chrono::Utc::now().timestamp(),
            },
        };
        (tmp_dir, meta, total, first, first_payload)
    };

    // 首个分片（续收场景自动跳过已存在分片）
    recv_one(&tmp_dir, &mut meta, &first_env, &first_pl).await?;
    emit_progress(
        state,
        &meta.msg_id,
        meta.received_chunks.len() as u32,
        total,
        first_env.size,
    );

    // 继续接收后续分片（同连接）
    while (meta.received_chunks.len() as u32) < total {
        let (env, payload) = read_frame(stream).await?;
        if env.token_hash != state.token_hash {
            bail!("分片 Token 不匹配");
        }
        if env.kind != MsgType::File || env.msg_id != meta.msg_id {
            bail!("意外帧，期望同一文件的 File 分片");
        }
        recv_one(&tmp_dir, &mut meta, &env, &payload).await?;
        emit_progress(
            state,
            &meta.msg_id,
            meta.received_chunks.len() as u32,
            total,
            env.size,
        );
    }

    finish_recv(state, stream, &tmp_dir, &meta).await
}

/// v2.2: iroh 多流文件接收——同一连接上接受多条 QUIC 流的 File 分片。
///
/// 启动后台 acceptor 接收新流 + 读者任务，所有 File 帧汇集到同一 channel，
/// 主循环独占写分片（recv_one），分片到齐后 merge。
///
/// 兼容串行传输（仅 stream 0 无其他流，后台 acceptor 在连接关闭后退出）。
pub(crate) async fn recv_file_iroh(
    state: &Arc<AppState>,
    connection: &Connection,
    stream0: &mut (impl AsyncRead + AsyncWrite + Unpin + Send),
    first: Envelope,
    first_payload: Vec<u8>,
) -> Result<()> {
    use tokio::sync::mpsc;

    let limit = max_inbound_bytes();
    if first.size > limit {
        return reject_oversized(state, stream0, &first, limit).await;
    }

    // ── 设置接收状态（同 recv_file_stream） ──
    let (tmp_dir, mut meta, total, first_env, first_pl) = if first.kind == MsgType::ProbeResume {
        let blake3 = first.blake3.clone().unwrap_or_default();
        let root = state.dirs.tmp.clone();
        let meta = match crate::resume::find_meta_by_blake3(&root, &blake3) {
            Some(m) => m,
            None => crate::resume::ResumeMeta {
                msg_id: first.msg_id.clone(),
                filename: first
                    .filename
                    .clone()
                    .unwrap_or_else(|| "unnamed".to_string()),
                size: first.size,
                total_chunks: first.total_chunks.max(1),
                blake3: blake3.clone(),
                from_device: first.from.clone(),
                received_chunks: Vec::new(),
                created_at: chrono::Utc::now().timestamp(),
            },
        };
        let tmp_dir = state.dirs.tmp_for(&meta.msg_id);
        tokio::fs::create_dir_all(&tmp_dir).await?;
        let missing = if meta.is_complete() {
            Vec::new()
        } else {
            meta.missing()
        };
        let mut reply =
            Envelope::control(MsgType::Need, &state.device, &first.from, &state.token_hash);
        reply.msg_id = meta.msg_id.clone();
        reply.blake3 = Some(blake3);
        reply.missing = Some(missing.clone());
        write_frame(stream0, &reply, &[]).await?;
        if missing.is_empty() {
            return finish_recv(state, stream0, &tmp_dir, &meta).await;
        }
        let (env, payload) = read_frame(stream0).await?;
        if env.token_hash != state.token_hash {
            bail!("分片 Token 不匹配");
        }
        if env.kind != MsgType::File || env.msg_id != meta.msg_id {
            bail!("续传意外帧，期望文件分片");
        }
        let total = meta.total_chunks;
        (tmp_dir, meta, total, env, payload)
    } else {
        let msg_id = first.msg_id.clone();
        let total = first.total_chunks.max(1);
        let tmp_dir = state.dirs.tmp_for(&msg_id);
        tokio::fs::create_dir_all(&tmp_dir).await?;
        let filename = first
            .filename
            .clone()
            .unwrap_or_else(|| "unnamed".to_string());
        let expected_hash = first.blake3.clone().unwrap_or_default();
        let meta = match crate::resume::load_meta(&tmp_dir) {
            Some(m) => m,
            None => crate::resume::ResumeMeta {
                msg_id: msg_id.clone(),
                filename: filename.clone(),
                size: first.size,
                total_chunks: total,
                blake3: expected_hash.clone(),
                from_device: first.from.clone(),
                received_chunks: Vec::new(),
                created_at: chrono::Utc::now().timestamp(),
            },
        };
        (tmp_dir, meta, total, first, first_payload)
    };

    // 首个分片
    recv_one(&tmp_dir, &mut meta, &first_env, &first_pl).await?;
    emit_progress(
        state,
        &meta.msg_id,
        meta.received_chunks.len() as u32,
        total,
        first_env.size,
    );
    // ⚠️ 首帧即收齐 → 必须立刻收尾，绝不能进下面的 select! 等下一帧。
    //
    // 死锁根因（v2.2 线上故障）：串行发送端写完全部分片后**不发 StreamDone、
    // 也不 finish 半流**，而是直接 `read_frame` 等接收端的最终 Ack
    //（见本文件 send 侧「等待接收端最终 ACK / NACK」）。
    // 而旧实现把「是否收齐」的判断放在 select! **之后**，于是单分片文件
    //（CHUNK_SIZE=4MB，即一切 ≤4MB 的文件）走到这里时：
    //   接收端 → 阻塞在 read_frame(stream0) 等一个永不到来的帧
    //   发送端 → 阻塞在 read_frame(stream)  等一个永不发出的 Ack
    // 双方互等 → 永久死锁：分片已完整落在 tmp/，但永不合并进收件箱，
    // UI 毫无反应；发送端进度已走到 100%，用户误以为「已送达」。
    // >4MB 的多分片文件因最后一片在 select! 内到达、当轮即判定收齐而幸免，
    // 这正是故障表现为「有时行有时不行」的原因（实为按文件大小分界）。
    if all_chunks_received(meta.received_chunks.len(), total) {
        return finish_recv(state, stream0, &tmp_dir, &meta).await;
    }

    // ── 后台：acceptor + 多流读者 ──
    let (chunk_tx, mut chunk_rx) = mpsc::channel::<(Envelope, Vec<u8>)>(128);
    let token_hash = state.token_hash.clone();

    // 后台：acceptor + 每条新流的读者 task
    let conn_clone = connection.clone();
    let tx_new = chunk_tx.clone();
    tokio::spawn(async move {
        while let Ok((send, recv)) = conn_clone.accept_bi().await {
            let mut duplex = tokio::io::join(recv, send);
            let tx = tx_new.clone();
            tokio::spawn(async move {
                while let Ok((env, payload)) = read_frame(&mut duplex).await {
                    if env.kind == MsgType::File {
                        let _ = tx.send((env, payload)).await;
                    } else {
                        break; // StreamDone / 其他帧 → 流结束
                    }
                }
            });
        }
    });
    drop(chunk_tx); // 主循环持有 chunk_rx，此 drop 后 acceptor 发出所有帧后 channel 自然关闭

    // ── 主循环：从 stream0 和 channel 读 ──
    loop {
        tokio::select! {
            // stream 0 后续帧
            result = read_frame(stream0) => {
                match result {
                    Ok((env, payload)) if env.kind == MsgType::File && env.msg_id == meta.msg_id => {
                        if env.token_hash == token_hash {
                            recv_one(&tmp_dir, &mut meta, &env, &payload).await?;
                            emit_progress(state, &meta.msg_id, meta.received_chunks.len() as u32, total, env.size);
                        }
                    }
                    Ok(_) => {} // StreamDone 或其他帧-忽略
                    Err(_) => break,
                }
            }
            // 其他流的分片
            Some((env, payload)) = chunk_rx.recv() => {
                if env.token_hash == token_hash && env.msg_id == meta.msg_id {
                    recv_one(&tmp_dir, &mut meta, &env, &payload).await?;
                    emit_progress(state, &meta.msg_id, meta.received_chunks.len() as u32, total, env.size);
                }
            }
            // 空闲超时兜底：两路都久无数据（对端进程被杀 / 网络静默断开，
            // QUIC 未及时报错）时不再无限等待，退出后保留 tmp 分片，
            // 下次发送方重发会走 ProbeResume 续传，已收分片不白费。
            //（原 else 分支是死代码：read_frame 分支永远处于 enabled 状态，
            //  select! 的 else 只在所有分支被禁用时才执行，故永不触发。）
            _ = tokio::time::sleep(RECV_IDLE_TIMEOUT) => {
                bail!(
                    "接收 {} 空闲超时（{}s 无分片到达，已收 {}/{} 片，保留断点可续传）",
                    meta.filename,
                    RECV_IDLE_TIMEOUT.as_secs(),
                    meta.received_chunks.len(),
                    total
                );
            }
        }
        if all_chunks_received(meta.received_chunks.len(), total) {
            break;
        }
    }

    // 全部分片到齐
    finish_recv(state, stream0, &tmp_dir, &meta).await
}

/// 是否已收齐全部分片。
///
/// 抽成独立函数的唯一目的：让「单分片文件首帧即收齐」这一死锁分界点
/// 可被单测覆盖（`recv_file_iroh` 依赖 iroh Connection，无法单测）。
/// 判定必须用 `>=` 而非 `==`：重复分片虽已在 `recv_one` 内去重，
/// 但此处宁可宽松也不能漏判——漏判即死锁。
fn all_chunks_received(received: usize, total: u32) -> bool {
    received as u32 >= total
}

/// 合并分片、BLAKE3 校验、记去重、清理 tmp、更新收件箱索引、回 ACK / NACK。
/// 收尾：合并落盘 → 回 ACK / NACK。
///
/// 实际的合并逻辑在 `finalize_into_inbox`（不碰网络），本函数只负责把结果
/// 翻译成协议帧。这样拆分是为了让「启动自愈」（`recover_orphaned_transfers`）
/// 能复用完全相同的落盘路径——对端早已断开，那里没有 stream 可写。
async fn finish_recv<S>(
    state: &Arc<AppState>,
    stream: &mut S,
    tmp_dir: &Path,
    meta: &crate::resume::ResumeMeta,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    match finalize_into_inbox(state, tmp_dir, meta).await {
        Ok(_) => {
            let ack = Envelope::control(
                MsgType::Ack,
                &state.device,
                &meta.from_device,
                &state.token_hash,
            );
            write_frame(stream, &ack, &[]).await?;
            Ok(())
        }
        Err(e) => {
            // 任何落盘失败都必须回 Nack。旧实现只在「哈希不符」和「解包失败」
            // 时回 Nack，磁盘满 / 无权限等错误直接 `?` 返回，发送端只能干等到
            // 超时——现在统一告知对端，它可立即报错或重试。
            // v2.5.9：打印完整错误链（{:#}），否则手机端 logcat 只能看到 Nack，无法定位落盘断点。
            tracing::warn!(
                "[recv] 落盘失败 filename={} msg_id={} err={:?}",
                meta.filename,
                meta.msg_id,
                e
            );
            let nack = Envelope::control(
                MsgType::Nack,
                &state.device,
                &meta.from_device,
                &state.token_hash,
            );
            let _ = write_frame(stream, &nack, &[]).await;
            Err(e)
        }
    }
}

/// 安全解包文件夹 tar，**不设置权限 / 时间戳 / 属主 / xattr**。
///
/// 为什么不用 `tar::Archive::unpack`：tar 0.4 的 `_set_perms` 无论
/// `set_preserve_permissions(false)` 与否都会调用 `fs::set_permissions`；
/// Android 公共 Download 目录（FUSE / MediaProvider）禁止 chmod，
/// 实测报 `Permission denied (os error 13)`，导致文件夹接收全部 Nack。
/// 本函数用官方 `Archive::entries()` + `Entry: Read` 自己落盘，既保留
/// 路径穿越防护，又完全不触碰平台不允许的元信息操作。
fn unpack_dir_tar_no_meta(tar_file: &Path, staging: &Path) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io;
    use std::path::Component;

    let f = std::fs::File::open(tar_file)?;
    let mut ar = tar::Archive::new(std::io::BufReader::new(f));
    for entry in ar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let raw_path = entry.path()?.to_path_buf();

        // 路径穿越防护：只接受相对 Normal 组件，拒绝绝对路径与 `..`。
        let mut rel = std::path::PathBuf::new();
        for c in raw_path.components() {
            match c {
                Component::Normal(p) => rel.push(p),
                Component::CurDir => {}
                _ => anyhow::bail!("文件夹归档含不安全路径: {}", raw_path.display()),
            }
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        let dst = staging.join(&rel);
        if !dst.starts_with(staging) {
            anyhow::bail!("文件夹归档路径越界: {}", raw_path.display());
        }

        if kind.is_dir() {
            std::fs::create_dir_all(&dst)?;
            continue;
        }
        // 只还原普通文件；符号链接 / 硬链接 / 设备节点一律跳过（发送端 follow_symlinks(false)）。
        if !kind.is_file() {
            tracing::warn!(
                "[recv] 跳过非普通文件条目: {} ({:?})",
                raw_path.display(),
                kind
            );
            continue;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let expected = entry.header().size()?;
        let mut out = match OpenOptions::new().write(true).create_new(true).open(&dst) {
            Ok(out) => out,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&dst)?;
                OpenOptions::new().write(true).create_new(true).open(&dst)?
            }
            Err(e) => return Err(e.into()),
        };
        let copied = io::copy(&mut entry, &mut out)?;
        if copied != expected {
            anyhow::bail!(
                "文件夹归档条目写入不完整 {}: copied={} expected={}",
                dst.display(),
                copied,
                expected
            );
        }
    }
    Ok(())
}

/// 合并分片、BLAKE3 校验、记去重、清理 tmp、（文件夹则解包）、写入收件箱并推 SSE。
///
/// 纯本地操作，不读写网络流，因此既能用于正常接收收尾，也能用于进程重启后的
/// 孤儿分片自愈。成功返回落库的收件箱条目。
async fn finalize_into_inbox(
    state: &Arc<AppState>,
    tmp_dir: &Path,
    meta: &crate::resume::ResumeMeta,
) -> Result<InboxEntry> {
    let msg_id = &meta.msg_id;
    let total = meta.total_chunks;
    let filename = &meta.filename;
    let expected_hash = &meta.blake3;

    // v2.1 P0 文件夹接收：发送端把目录 tar 成 `<夹名>.arlinkdir.tar`（api.rs send），
    // 归档先合并到 tmp（收件箱不出现中间 .tar），校验通过后解包，原子改名进收件箱。
    let is_dir_archive = filename.ends_with(crate::message::DIR_TAR_SUFFIX);
    tracing::info!(
        "[recv] finalize 开始 filename={} msg_id={} chunks={} dir_archive={} expected_hash={}",
        filename,
        msg_id,
        total,
        is_dir_archive,
        expected_hash
    );
    let dir_display = filename
        .strip_suffix(crate::message::DIR_TAR_SUFFIX)
        .unwrap_or(filename)
        .to_string();

    let final_path = if is_dir_archive {
        state.dirs.tmp.join(format!(
            "{}.merged.tar",
            crate::path_util::sanitize_component(msg_id)
        ))
    } else {
        // v2.3.0 阶段 1：扁平落盘，与桌面端 `peer.rs:592` 行为对齐。
        //
        // 旧逻辑（v2.2.6 及更早，仅安卓端有）按 `<来源设备>/<日期>` 建两层子目录，
        // 实测造成两个问题：
        //   ① 文件管理器要点三层才看到文件，用户反馈「找不到」；
        //   ② MIUI/HyperOS 相册按目录聚合（`bucket_display_name` 取末级目录名），
        //      相册里出现的是「2026-09-02」这种无意义日期相册，而不是「ARLink」。
        // 扁平落盘后图片直接躺在收件箱根，MediaStore 的 bucket 自动变成 `ARLink`，
        // 相册里直接出现「ARLink」相册——无需引入 MediaStore 写入链路。
        //
        // 重名仍走 `名称 (1).ext` 递增，与桌面端一致。
        state.dirs.unique_inbox_path(filename)
    };
    if let Some(parent) = final_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let (actual_hash, size) = merge_chunks(tmp_dir, total, &final_path).await?;
    tracing::info!(
        "[recv] merge 完成 final_path={:?} size={} actual_hash={}",
        final_path,
        size,
        actual_hash
    );

    if !expected_hash.is_empty() && actual_hash != *expected_hash {
        let _ = tokio::fs::remove_file(&final_path).await;
        bail!("完整性校验失败 expected={expected_hash} actual={actual_hash}");
    }

    {
        let mut dedup = state.dedup.write().await;
        dedup.insert(&actual_hash, size);
    }

    let _ = tokio::fs::remove_dir_all(tmp_dir).await;

    // 文件夹归档：解包到收件箱内隐藏 staging（同卷保证 rename 原子），成功后改名为正式文件夹。
    // v2.5.9 修复：不能用 tar::Archive::unpack —— 它即使关闭 preserve_permissions/preserve_mtime，
    // 仍会对每个条目调用 fs::set_permissions；Android 公共 Download 目录（FUSE/MediaProvider）
    // 禁止 chmod，实测报 `Permission denied (os error 13)` 导致全部文件夹接收 Nack。
    // 改用 unpack_dir_tar_no_meta：仅还原目录结构与文件内容，不触碰权限/时间戳/属主/xattr。
    let (entry_path, entry_name, entry_mime, is_dir) = if is_dir_archive {
        let staging = state.dirs.inbox.join(format!(
            ".arlink_unpack_{}",
            crate::path_util::sanitize_component(msg_id)
        ));
        let dest = state.dirs.unique_inbox_dir(&dir_display);
        let tar_file = final_path.clone();
        let staging_c = staging.clone();
        let unpacked =
            tokio::task::spawn_blocking(move || -> anyhow::Result<std::path::PathBuf> {
                std::fs::create_dir_all(&staging_c)?;
                unpack_dir_tar_no_meta(&tar_file, &staging_c)?;
                // 正常情况归档内只有一个顶层目录（append_dir_all(&dir_name, ..)）
                let mut top: Option<std::path::PathBuf> = None;
                let mut count = 0usize;
                for e in std::fs::read_dir(&staging_c)? {
                    top = Some(e?.path());
                    count += 1;
                }
                match (count, top) {
                    (1, Some(p)) if p.is_dir() => Ok(p),
                    _ => Ok(staging_c.clone()), // 兜底：多顶层项时整个 staging 即内容
                }
            })
            .await;
        let _ = tokio::fs::remove_file(&final_path).await; // 中间 tar 用完即删
        // JoinError 拍平成 anyhow::Error，统一走失败分支
        let unpacked = unpacked
            .map_err(anyhow::Error::from)
            .and_then(|inner| inner);
        let top_dir = match unpacked {
            Ok(p) => p,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                // e 已是 anyhow::Error（含 tar::TarError -> io::Error 链）；
                // 旧写法 bail!("...: {e}") 会丢掉 source，logcat 只能看到外层路径。
                return Err(e.context("文件夹解包失败"));
            }
        };
        tokio::fs::rename(&top_dir, &dest)
            .await
            .with_context(|| format!("文件夹改名失败 {top_dir:?} -> {dest:?}"))?;
        let _ = tokio::fs::remove_dir_all(&staging).await;
        tracing::info!("[recv] 文件夹解包并落盘成功 dest={:?}", dest);
        let name = dest
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or(dir_display.clone());
        (dest, name, "inode/directory".to_string(), true)
    } else {
        let mime = mime_guess::from_path(&final_path)
            .first_or_octet_stream()
            .to_string();
        (final_path.clone(), filename.clone(), mime, false)
    };

    let entry = InboxEntry {
        msg_id: msg_id.clone(),
        filename: entry_name.clone(),
        size,
        from: meta.from_device.clone(),
        mime: entry_mime,
        blake3: actual_hash,
        received_at: chrono::Utc::now().timestamp(),
        path: entry_path.to_string_lossy().to_string(),
        cursor: 0,
    };
    state.push_inbox(entry.clone()).await;
    state.emit(SseEvent::new(
        "new_file",
        json!({"from": entry.from, "filename": entry.filename, "size": entry.size, "msg_id": entry.msg_id, "path": entry.path, "mime": entry.mime, "is_dir": is_dir}),
    ));
    if is_dir {
        tracing::info!("文件夹接收完成: {} -> {:?}", entry_name, entry.path);
    } else {
        tracing::info!("文件接收完成: {} ({} 字节)", filename, size);
    }
    // v2.5.11：落盘即触发原生提示（Android 通知 + 相册扫描 / macOS 通知中心）。
    // 不依赖 WebUI 是否活着：手机在后台/锁屏、电脑窗口没开也能提醒 + 进相册。
    let is_image = !is_dir
        && (entry.mime.starts_with("image/") || crate::clipboard::is_image_path(&entry.filename));
    crate::notify::file_received(
        std::path::Path::new(&entry.path),
        &entry.filename,
        &entry.from,
        is_dir,
        is_image,
    );

    Ok(entry)
}

/// 启动自愈：把「分片已收齐、却从未合并进收件箱」的孤儿传输补完。
///
/// 何时会出现这种残留：
/// * v2.2 及更早版本的单分片接收死锁（分片完整落盘，双方互等直到进程退出）；
/// * 进程在「最后一片写完」与「合并落盘」之间被杀 / 断电。
///
/// 为什么不能靠已有机制兜底：`resume::scan_incomplete` 只挑 **未收齐** 的任务
/// 等发送端重连补发，收齐的会被直接跳过；而 `cleanup_stale` 到期后会把整个
/// tmp 目录删掉 —— 数据已经完整传完却被静默丢弃，用户永远看不到这个文件。
///
/// 对端此时早已断开，无法也无需回 Ack（它要么已超时报错、要么当时就误显示
/// 「已送达」），所以直接走 `finalize_into_inbox` 落盘并推 `new_file`。
pub async fn recover_orphaned_transfers(state: &Arc<AppState>) -> usize {
    let root = state.dirs.tmp.clone();
    let entries = match std::fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(_) => return 0,
    };
    let mut recovered = 0usize;
    for e in entries.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(meta) = crate::resume::load_meta(&dir) else {
            continue;
        };
        if !meta.is_complete() {
            continue; // 未收齐 → 交给正常续传流程
        }
        match finalize_into_inbox(state, &dir, &meta).await {
            Ok(entry) => {
                recovered += 1;
                tracing::warn!(
                    "启动自愈：补回中断未合并的文件 {}（{} 字节，来自 {}）",
                    entry.filename,
                    entry.size,
                    entry.from
                );
            }
            Err(err) => {
                // 保留 tmp 目录不删：留给用户/后续版本排查，过期后由 cleanup_stale 处理
                tracing::error!("启动自愈失败 {}：{err}", meta.filename);
            }
        }
    }
    recovered
}

/// 接收一个分片：断点续收场景跳过已存在分片，否则写入并更新 meta（§2.6）。
async fn recv_one(
    tmp_dir: &Path,
    meta: &mut crate::resume::ResumeMeta,
    env: &Envelope,
    payload: &[u8],
) -> Result<()> {
    if meta.received_chunks.contains(&env.chunk_idx) {
        return Ok(()); // 续收：该分片已落盘，跳过
    }
    write_chunk(tmp_dir, env.chunk_idx, env, payload).await?;
    meta.received_chunks.push(env.chunk_idx);
    meta.save_async(tmp_dir).await?;
    Ok(())
}

async fn write_chunk(tmp_dir: &Path, idx: u32, env: &Envelope, payload: &[u8]) -> Result<()> {
    // Phase 3 会在此解压；Phase 1 payload 即原始数据
    let data = if env.compress {
        message::zstd_decompress(payload)?
    } else {
        payload.to_vec()
    };
    let chunk_path = tmp_dir.join(format!("chunk_{idx:06}.bin"));
    tokio::fs::write(&chunk_path, &data).await?;
    Ok(())
}

/// 顺序合并分片到目标文件，返回 (blake3_hex, size)。
async fn merge_chunks(tmp_dir: &Path, total: u32, final_path: &Path) -> Result<(String, u64)> {
    use tokio::io::AsyncWriteExt;
    let mut out = tokio::fs::File::create(final_path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut size: u64 = 0;
    for idx in 0..total {
        let chunk_path = tmp_dir.join(format!("chunk_{idx:06}.bin"));
        let data = tokio::fs::read(&chunk_path).await?;
        hasher.update(&data);
        out.write_all(&data).await?;
        size += data.len() as u64;
    }
    out.flush().await?;
    Ok((hasher.finalize().to_hex().to_string(), size))
}

fn emit_progress(state: &Arc<AppState>, msg_id: &str, chunk: u32, total: u32, size: u64) {
    let percent = ((chunk as f64 / total as f64) * 100.0).round() as u32;
    state.emit(SseEvent::new(
        "progress",
        json!({"msg_id": msg_id, "percent": percent, "chunk": chunk, "total_chunks": total, "size": size}),
    ));
}

/// 发送调度器（§2.2）：从队列取任务，受信号量并发限制，逐任务 spawn 传输。
pub async fn spawn_send_dispatcher(
    state: Arc<AppState>,
    mut task_rx: tokio::sync::mpsc::Receiver<TransferTask>,
) {
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            maybe = task_rx.recv() => {
                let Some(task) = maybe else { break };
                // acquire() 会把 pending 转为 active，故取消检查放其后，保证 finish() 配平计数
                let permit = state.pipes.acquire().await;
                // v2.5：已取消的任务直接丢弃，不再占用并发许可与带宽
                if let Some(mid) = &task.msg_id
                    && state.is_cancelled(mid).await
                {
                    drop(permit);
                    state.pipes.finish();
                    continue;
                }
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let _permit = permit;
                    let res = send_file(&st, &task).await;
                    if let Err(e) = &res {
                        tracing::warn!("发送失败 {:?}: {e}", task.path);
                    }
                    // v2.5.10：任务必须真正「收尾」——发一条 done 进度事件给前端。
                    // 旧实现只在传输中发 percent，没有任何终态事件，前端气泡上的
                    // 「✕ 取消」永不消失、也没有「已发送」提示（用户实测一直卡在发送中）。
                    if let Some(mid) = task.msg_id.as_deref() {
                        let raw_name = task
                            .path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let name = raw_name
                            .strip_suffix(crate::message::DIR_TAR_SUFFIX)
                            .map(|s| s.to_string())
                            .unwrap_or(raw_name);
                        let payload = match &res {
                            Ok(()) => json!({"msg_id": mid, "done": true, "ok": true, "filename": name, "percent": 100}),
                            Err(e) => json!({"msg_id": mid, "done": true, "ok": false, "filename": name, "error": e.to_string()}),
                        };
                        st.emit(SseEvent::new("progress", payload));
                    }
                    st.pipes.finish();
                    st.emit(SseEvent::new("queue", serde_json::to_value(st.pipes.stats()).unwrap_or_default()));
                });
            }
        }
    }
}

/// 文件传输统一读写流：同时满足 `AsyncRead + AsyncWrite`（iroh 走 `tokio::io::join` 合成流，
/// TCP 回退走 `TcpStream`）。用单 trait 对象统一下游分片协议，规避 `dyn A + B` 双非自动 trait 非法；
/// 加 `Send + Unpin` 以满足 `tokio::spawn` 对 future 的 Send 要求。
trait FileDuplex: tokio::io::AsyncRead + tokio::io::AsyncWrite {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + ?Sized> FileDuplex for T {}

/// 发送一个文件到目标对端。
pub async fn send_file(state: &Arc<AppState>, task: &TransferTask) -> Result<()> {
    let peer = state
        .resolve_target(&task.to)
        .await
        .with_context(|| format!("无可用对端（to={}）", task.to))?;

    // v2.3.2 彻底拉黑：本端固定 node_id，随每个出站帧上报，供接收端识别 sender 并做 blocked 拦截
    let sender_nid = state.iroh.node_id().to_string();

    let path = &task.path;
    let meta = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("读取文件元数据失败: {path:?}"))?;
    let size = meta.len();
    let total = total_chunks_for(size);
    let raw_filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unnamed".to_string());
    let filename = crate::path_util::sanitize_filename(&raw_filename);
    // §2.3 智能压缩决策：文本/代码类默认 zstd；API 显式关闭则跳过；低速时更激进。
    let slow = state.is_slow_link().await;
    let compress = message::should_compress(&raw_filename, size, task.compress_force, slow);
    let mime = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();
    let msg_id = task
        .msg_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if state.is_cancelled(&msg_id).await {
        bail!("用户取消传输");
    }

    // 计算完整 BLAKE3（大文件放阻塞线程池）
    let path_clone = path.clone();
    let file_hash = tokio::task::spawn_blocking(move || hash_file_blocking(&path_clone)).await??;

    // §2.7 去重探询：本机曾收发过该内容 → 问对端是否已有（跳过重复传输）。
    // 显式发送(force_send=true, 用户拖放/浏览器上传)不走去重：用户明确要发的文件必须送达对端，
    // 否则会误标"已发送"而对方其实早已存有相同内容(去重索引持久化), 造成"发了但没收到"的困惑。
    let need_send = if task.force_send {
        true
    } else {
        let hit = state.dedup.read().await.contains(&file_hash);
        if hit {
            match probe_peer_need(state, &peer, &file_hash).await {
                Ok(peer_has) => {
                    if !peer_has {
                        tracing::info!("对端已有相同内容，跳过发送: {filename}");
                        false
                    } else {
                        true
                    }
                }
                Err(e) => {
                    tracing::warn!("去重探询失败，保守照常发送: {e}");
                    true
                }
            }
        } else {
            true
        }
    };
    if !need_send {
        return Ok(());
    }

    // v2.2.2 传输修复：文件通道 iroh 优先，失败自动回退 TCP 直连（与 send_message 对称）。
    // 背景：Android 端 iroh 中继国内常不通；若只走 iroh，Android→Win 发起的文件/图片传输会
    // 静默失败（文字消息因有 TCP 回退可达，文件没有 → 表现为「发了但对方收不到」）。
    // 故与 send_message 保持一致：先 iroh（8s 超时），连接/握手失败则回退 TCP 直连。
    use std::str::FromStr;
    if peer.node_id.is_empty() {
        bail!(
            "对端 {} 暂无 NodeId（等待 mDNS/握手补全），无法经 iroh 发送文件",
            peer.device
        );
    }
    // 通路 1：TCP 直连优先（局域网同网段秒达；接收端 handle_conn 完整支持文件协议，
    //         绕过 iroh relay 国内不通 + 部分对端 iroh 不收文件流导致「发了对方收不到」）
    let tcp_try: anyhow::Result<Box<dyn FileDuplex + Send + Unpin>> =
        send_file_tcp_connect(state, &peer).await;
    // 通路 2：iroh 回退（仅 TCP 不可达时，用于跨网打洞）
    let (conn, mut stream): (
        Option<iroh::endpoint::Connection>,
        Box<dyn FileDuplex + Send + Unpin>,
    ) = match tcp_try {
        Ok(s) => (None, s),
        Err(e) => {
            tracing::warn!("[send-file] TCP 直连不可用（{}），回退 iroh 对端…", e);
            let node_id = iroh::EndpointId::from_str(&peer.node_id)
                .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;
            let c = tokio::time::timeout(
                Duration::from_secs(8),
                state.iroh.connect(node_id, crate::iroh_node::ALPN_FILE),
            )
            .await
            .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s)"))?
            .with_context(|| format!("连接对端失败: {}", peer.device))?;
            let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
            let st: Box<dyn FileDuplex + Send + Unpin> = Box::new(tokio::io::join(recv, send));
            (Some(c), st)
        }
    };

    // §2.6 断点续传：连接后先问对端本次传输已收哪些分片，仅补发缺失分片。
    let mut probe = Envelope::control(
        MsgType::ProbeResume,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    probe.msg_id = msg_id.clone();
    probe.blake3 = Some(file_hash.clone());
    probe.filename = Some(filename.clone());
    probe.size = size;
    probe.total_chunks = total;
    probe.node_id = Some(sender_nid.clone());
    write_frame(&mut stream, &probe, &[]).await?;
    let (resume_resp, _) = read_frame(&mut stream).await?;
    let (send_msg_id, missing) = match resume_resp.kind {
        MsgType::Need => {
            // 采用对端存储的 msg_id，令续传分片落入其既有 tmp 目录
            let mid = if resume_resp.msg_id.is_empty() {
                msg_id.clone()
            } else {
                resume_resp.msg_id.clone()
            };
            (mid, resume_resp.missing.clone().unwrap_or_default())
        }
        other => bail!("续传探询意外响应帧: {other:?}"),
    };

    // 对端已收齐全部分片：直接等待其合并后的最终 ACK
    if missing.is_empty() {
        let (ack, _) = read_frame(&mut stream).await?;
        return match ack.kind {
            MsgType::Ack => {
                {
                    let mut dedup = state.dedup.write().await;
                    dedup.insert(&file_hash, size);
                }
                tracing::info!("对端已持有全部分片，无需补发: {filename}");
                if task.delete_after {
                    let _ = tokio::fs::remove_file(path).await;
                }
                Ok(())
            }
            MsgType::Nack => bail!("对端校验失败，请求重传"),
            other => bail!("意外响应帧: {other:?}"),
        };
    }

    let missing_total = missing.len() as u32;
    let start_all = Instant::now();
    let mut sent_bytes: u64 = 0;

    // v2.2.1: 大文件并行分片传输（>16MB + 足够分片数；并行路数由带宽动态推导）。
    // 所有并行流都走 conn.open_bi() 新建，不复用原有 stream。
    // 原有 stream 保留用于 ProbeResume 握手和最终 Ack。
    let streams = parallel_streams_for(state).await;
    // 并行分片仅 iroh 支持（需 conn.open_bi 开额外 QUIC 流）；TCP 回退走顺序单流。
    let use_parallel = size > PARALLEL_MIN_SIZE && missing.len() > streams && conn.is_some();
    if use_parallel {
        // 修正 v2.2.1 大文件死锁（Mac/Win 两端都收不到）：
        // 接收端 recv_file_iroh 的 ProbeResume 分支会从 stream0 预读首个分片
        // (peer.rs ~395)。旧并行实现把所有分片都丢进并行流、stream0 不发任何分片，
        // 导致接收端永久阻塞在 read_frame(stream0) → 收不齐 → 不回 ACK → 发送端卡死。
        // 故并行模式必须：① 首片固定在 stream0 发送；② 其余分片走并行流。
        let first_idx = missing[0];
        {
            let mut f0 = tokio::fs::File::open(path).await?;
            let mut b0 = vec![0u8; CHUNK_SIZE];
            f0.seek(SeekFrom::Start(first_idx as u64 * CHUNK_SIZE as u64))
                .await?;
            let n0 = read_full(&mut f0, &mut b0).await?;
            let p0 = if compress {
                message::zstd_compress(&b0[..n0])?
            } else {
                b0[..n0].to_vec()
            };
            let env0 = Envelope {
                msg_id: send_msg_id.clone(),
                kind: MsgType::File,
                pipe_level: PipeLevel::Send as u8,
                from: state.device.clone(),
                to: peer.device.clone(),
                filename: Some(filename.clone()),
                raw_filename: Some(raw_filename.clone()),
                size,
                chunk_idx: first_idx,
                total_chunks: total,
                resume_offset: 0,
                mime: Some(mime.clone()),
                blake3: Some(file_hash.clone()),
                compress,
                missing: None,
                token_hash: state.token_hash.clone(),
                priority: 1,
                timestamp: chrono::Utc::now().timestamp(),
                text: None,
                extra: None,
                node_id: Some(sender_nid.clone()),
                thumb: None,
            };
            write_frame(&mut stream, &env0, &p0).await?;
            emit_progress(state, &msg_id, 1, missing_total, size);
        }
        let bins = split_into_bins(&missing[1..], streams);
        let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let done_env = Envelope {
            msg_id: String::new(),
            kind: MsgType::StreamDone,
            pipe_level: 1,
            from: String::new(),
            to: String::new(),
            filename: None,
            raw_filename: None,
            size: 0,
            chunk_idx: 0,
            total_chunks: 0,
            resume_offset: 0,
            mime: None,
            blake3: None,
            compress: false,
            missing: None,
            token_hash: String::new(),
            priority: 0,
            timestamp: 0,
            text: None,
            extra: None,
            node_id: Some(sender_nid.clone()),
            thumb: None,
        };

        let mut handles = Vec::new();
        for bin in &bins {
            if bin.is_empty() {
                continue;
            }
            let bin = bin.clone();
            let conn_c = conn.clone();
            let path_c = path.clone();
            let send_msg_id_c = send_msg_id.clone();
            let filename_c = filename.clone();
            let raw_filename_c = raw_filename.clone();
            let peer_c = peer.clone();
            let mime_c = mime.clone();
            let file_hash_c = file_hash.clone();
            let sent_c = Arc::clone(&sent);
            let compress_c = compress;
            let done_env_c = done_env.clone();
            let token_hash_c = state.token_hash.clone();
            let sender_nid_c = sender_nid.clone();
            let st_c = Arc::clone(state);
            let msg_id_c = msg_id.clone();

            handles.push(tokio::spawn(async move {
                let (s, r) = conn_c
                    .as_ref()
                    .expect("并行流仅在 iroh 通路(conn.is_some)下启用")
                    .open_bi()
                    .await
                    .context("并行流 open_bi 失败")?;
                let mut duplex = tokio::io::join(r, s);
                let mut file = tokio::fs::File::open(&path_c)
                    .await
                    .context("并行流打开文件失败")?;
                let mut buf = vec![0u8; CHUNK_SIZE];

                for &idx in &bin {
                    if st_c.is_cancelled(&msg_id_c).await {
                        anyhow::bail!("用户取消传输");
                    }
                    file.seek(SeekFrom::Start(idx as u64 * CHUNK_SIZE as u64))
                        .await?;
                    let n = read_full(&mut file, &mut buf).await?;
                    let chunk = &buf[..n];
                    let payload = if compress_c {
                        message::zstd_compress(chunk)?
                    } else {
                        chunk.to_vec()
                    };
                    let env = Envelope {
                        msg_id: send_msg_id_c.clone(),
                        kind: MsgType::File,
                        pipe_level: PipeLevel::Send as u8,
                        from: String::new(),
                        to: peer_c.device.clone(),
                        filename: Some(filename_c.clone()),
                        raw_filename: Some(raw_filename_c.clone()),
                        size,
                        chunk_idx: idx,
                        total_chunks: total,
                        resume_offset: 0,
                        mime: Some(mime_c.clone()),
                        blake3: Some(file_hash_c.clone()),
                        compress: compress_c,
                        missing: None,
                        token_hash: token_hash_c.clone(),
                        priority: 1,
                        timestamp: chrono::Utc::now().timestamp(),
                        text: None,
                        extra: None,
                        node_id: Some(sender_nid_c.clone()),
                        thumb: None,
                    };
                    write_frame(&mut duplex, &env, &payload).await?;
                    sent_c.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                }
                // 写 StreamDone 帧
                let _ = write_frame(&mut duplex, &done_env_c, &[]).await;
                let (_recv, mut send) = duplex.into_inner();
                let _ = send.finish();
                anyhow::Ok(())
            }));
        }

        // 等待所有并行流完成
        for h in handles {
            h.await
                .map_err(|e| anyhow::anyhow!("并行流任务失败: {e}"))??;
        }
        sent_bytes = sent.load(std::sync::atomic::Ordering::Relaxed);
        // 读最终 Ack（仍用原有 stream）
        let (resp, _) = read_frame(&mut stream).await?;
        match resp.kind {
            MsgType::Ack => {
                let mut dedup = state.dedup.write().await;
                dedup.insert(&file_hash, size);
            }
            MsgType::Nack => bail!("对端校验失败，请求重传（并行）"),
            other => bail!("意外响应帧（并行）: {other:?}"),
        }
    } else {
        let mut file = tokio::fs::File::open(path).await?;
        let mut buf = vec![0u8; CHUNK_SIZE];

        for (done, &idx) in missing.iter().enumerate() {
            if state.is_cancelled(&msg_id).await {
                bail!("用户取消传输");
            }
            file.seek(SeekFrom::Start(idx as u64 * CHUNK_SIZE as u64))
                .await?;
            let n = read_full(&mut file, &mut buf).await?;
            let chunk = &buf[..n];
            let payload = if compress {
                message::zstd_compress(chunk)?
            } else {
                chunk.to_vec()
            };
            let env = Envelope {
                msg_id: send_msg_id.clone(),
                kind: MsgType::File,
                pipe_level: PipeLevel::Send as u8,
                from: state.device.clone(),
                to: peer.device.clone(),
                filename: Some(filename.clone()),
                raw_filename: Some(raw_filename.clone()),
                size,
                chunk_idx: idx,
                total_chunks: total,
                resume_offset: 0,
                mime: Some(mime.clone()),
                blake3: Some(file_hash.clone()),
                compress,
                missing: None,
                token_hash: state.token_hash.clone(),
                priority: 1,
                timestamp: chrono::Utc::now().timestamp(),
                text: None,
                extra: None,
                node_id: Some(sender_nid.clone()),
                thumb: None,
            };
            let t0 = Instant::now();
            write_frame(&mut stream, &env, &payload).await?;
            let dt = t0.elapsed().as_secs_f64();
            record_speed(state, n as u64, dt).await;
            sent_bytes += n as u64;
            emit_progress(state, &msg_id, (done + 1) as u32, missing_total, size);
        }

        // 等待接收端最终 ACK / NACK
        let (resp, _) = read_frame(&mut stream).await?;
        match resp.kind {
            MsgType::Ack => {
                let mut dedup = state.dedup.write().await;
                dedup.insert(&file_hash, size);
            }
            MsgType::Nack => bail!("对端校验失败，请求重传"),
            other => bail!("意外响应帧: {other:?}"),
        }
    }

    {
        let mbps = netprobe::mbps_from(sent_bytes, start_all.elapsed().as_secs_f64());
        tracing::info!(
            "发送完成 {} ({} 分片, {} 字节, {:.1} MB/s)",
            filename,
            missing_total,
            sent_bytes,
            mbps
        );
        let mut dedup = state.dedup.write().await;
        dedup.insert(&file_hash, size);
        if task.delete_after {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
    Ok(())
}

/// 将切片均匀切分为 N 个 bin（轮询分配，保证负载均衡）。
fn split_into_bins(items: &[u32], n: usize) -> Vec<Vec<u32>> {
    if n == 0 || items.is_empty() {
        return vec![items.to_vec()];
    }
    let mut bins = vec![Vec::new(); n];
    for (i, &item) in items.iter().enumerate() {
        bins[i % n].push(item);
    }
    bins
}

/// 去重探询：问对端是否已存在该 BLAKE3 内容。
/// 返回 true=对端需要（需发送），false=对端已有（应跳过）。
async fn probe_peer_need(state: &Arc<AppState>, peer: &PeerInfo, hash: &str) -> Result<bool> {
    use std::str::FromStr;
    if peer.node_id.is_empty() {
        bail!("对端 {} 暂无 NodeId，无法去重探询", peer.device);
    }
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;
    let conn = state
        .iroh
        .connect(node_id, crate::iroh_node::ALPN_FILE)
        .await
        .with_context(|| format!("去重探询连接对端失败: {}", peer.device))?;
    let (mut send, mut recv) = conn.open_bi().await.context("iroh open_bi 失败")?;
    let mut env = Envelope::control(
        MsgType::Probe,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    env.blake3 = Some(hash.to_string());
    env.node_id = Some(state.iroh.node_id().to_string());
    write_frame(&mut send, &env, &[]).await?;
    send.finish().context("iroh send.finish 失败")?;
    let (resp, _) = read_frame(&mut recv).await?;
    match resp.kind {
        MsgType::Have => Ok(false),
        MsgType::Need => Ok(true),
        other => bail!("意外去重响应帧: {other:?}"),
    }
}

/// v2.2.2 传输修复：经 iroh 发送一帧并等待 Ack（原 send_message 主体提取）。
///
/// 超时：connect 8s + 读 Ack 8s。校验 Ack.from 与目标一致（防 node_id 撞车环回）。
/// 成功返回 Ok(())，失败返回 Err（供上层回退 TCP）。
async fn send_frame_iroh(state: &Arc<AppState>, peer: &PeerInfo, env: &Envelope) -> Result<()> {
    use std::str::FromStr;
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;

    let t0 = std::time::Instant::now();
    let conn = match tokio::time::timeout(
        Duration::from_secs(8),
        state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
    )
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => bail!("iroh 连接失败: {e}"),
        Err(_) => bail!("iroh 连接超时(8s)"),
    };

    let (mut send, mut recv) = conn.open_bi().await.context("iroh open_bi 失败")?;
    write_frame(&mut send, env, &[]).await?;
    send.finish().context("iroh send.finish 失败")?;

    match tokio::time::timeout(Duration::from_secs(8), read_frame(&mut recv)).await {
        Ok(Ok((ack, _))) => {
            if !ack.from.is_empty() && ack.from != peer.device {
                bail!("Ack 来自 {} 而非 {}（node_id 撞车）", ack.from, peer.device);
            }
        }
        Ok(Err(e)) => bail!("对端未回 Ack: {e}"),
        Err(_) => bail!("读取 Ack 超时(8s)"),
    }
    conn.close(0u32.into(), b"arlink-msg-done");
    tracing::info!(
        "[send-iroh] ✅ 送达 {}，耗时 {:?}",
        peer.device,
        t0.elapsed()
    );
    Ok(())
}

/// v2.2.2 传输修复：经 TCP 直连发送一帧并等待 Ack（iroh 不可用时的回退通路）。
///
/// 前提：peer.ip 已知且 tcp_port != 0（由 mDNS / 被动登记 / extra 补全）。
/// 超时：connect 3s + 读 Ack 5s。校验 token_hash 与 ack.from。
/// 成功返回 Ok(())，失败返回 Err。
async fn send_frame_tcp(_state: &Arc<AppState>, peer: &PeerInfo, env: &Envelope) -> Result<()> {
    if peer.ip.is_unspecified() {
        bail!("对端 IP 未知（等待 mDNS/握手补全）");
    }
    if peer.tcp_port == 0 {
        bail!("对端 TCP 端口未知");
    }

    let t0 = std::time::Instant::now();
    let addr = std::net::SocketAddr::new(peer.ip, peer.tcp_port);
    let mut stream =
        match tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => bail!("TCP 连接 {addr} 失败: {e}"),
            Err(_) => bail!("TCP 连接 {addr} 超时(3s)"),
        };

    // v2.5.8：消息帧自带 node_id + token_hash，对端 handle_conn 帧入口已按需登记，
    // 无需单独 Hello/Ack 往返（v2.3.2 同 WiFi 秒达路径），直接发消息帧 → 读 Ack。
    write_frame(&mut stream, env, &[]).await?;

    // 读消息 Ack
    match tokio::time::timeout(Duration::from_secs(5), read_frame(&mut stream)).await {
        Ok(Ok((ack, _))) => {
            if !ack.from.is_empty() && ack.from != peer.device {
                bail!("Ack 来自 {} 而非 {}", ack.from, peer.device);
            }
        }
        Ok(Err(e)) => bail!("消息 Ack 读取失败: {e}"),
        Err(_) => bail!("消息 Ack 超时(5s)"),
    }
    tracing::info!(
        "[send-tcp] ✅ 送达 {}，耗时 {:?}",
        peer.device,
        t0.elapsed()
    );
    Ok(())
}

/// v2.2.2 传输修复：经 TCP 直连建立文件传输通道（iroh 不可用时的回退通路）。
///
/// 与 `send_frame_tcp` 同构：connect（3s 超时）→ 发 Hello（携带本机 node_id + 监听端口）
/// → 读 Ack（补全对端 api_port）。返回的单一读写流交给 `send_file` 的通用分片协议使用；
/// 接收端 `handle_conn` 在 Hello 之后会继续读取 `MsgType::File` 帧，帧协议完全一致。
async fn send_file_tcp_connect(
    _state: &Arc<AppState>,
    peer: &PeerInfo,
) -> Result<Box<dyn FileDuplex + Send + Unpin>> {
    if peer.ip.is_unspecified() {
        bail!("对端 IP 未知（等待 mDNS/握手补全），无法经 TCP 发送文件");
    }
    if peer.tcp_port == 0 {
        bail!("对端 TCP 端口未知，无法经 TCP 发送文件");
    }
    let addr = std::net::SocketAddr::new(peer.ip, peer.tcp_port);
    let stream = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow::anyhow!("TCP 连接 {addr} 超时(3s)"))?
        .with_context(|| format!("TCP 连接 {addr} 失败"))?;

    // v2.5.8：首个 ProbeResume/File 帧自带 node_id + token_hash，
    // 对端 handle_conn 帧入口已按需登记，省掉 Hello/Ack 往返，恢复同 WiFi 秒达。
    Ok(Box::new(stream))
}

/// 发送一条文本消息（v2.2.2：iroh 优先，失败自动回退 TCP 直连）。
///
/// 流程：解析对端 → 构造 Envelope → iroh 发送 → 失败则 WARN 后回退 TCP →
/// 两条通路都失败才报错。帧协议与 TCP 版完全一致（复用 `message.rs`）。
///
/// v2.2 P0-1「对话框发图」扩展：`thumb` 携带发送端生成的 WebP 缩略图（data URL），
/// `file_msg_id` 关联已通过 BLAKE3 文件管道送出的原图 msg_id——此时本消息信封的
/// `msg_id` 复用该文件 msg_id，接收端据此懒加载原图。纯文本消息两参数传 `None`。
pub async fn send_message(
    state: &Arc<AppState>,
    to: &str,
    text: &str,
    thumb: Option<&str>,
    file_msg_id: Option<&str>,
) -> Result<()> {
    let peer = state.resolve_target(to).await.context("无可用对端")?;
    state.record_last_peer(&peer.key()).await;

    if peer.node_id.is_empty() {
        bail!("对端 {} 暂无 NodeId（等待 mDNS/握手补全）", peer.device);
    }

    // 构造消息信封
    let mut env = Envelope::control(
        MsgType::Message,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    env.text = Some(text.to_string());
    env.node_id = Some(state.iroh.node_id().to_string());
    if let Some(t) = thumb {
        env.thumb = Some(t.to_string());
    }
    if let Some(fid) = file_msg_id {
        env.msg_id = fid.to_string();
    }

    let t0 = Instant::now();
    tracing::info!(
        "[send] 开始发送给 {} (node_id={}…)",
        peer.device,
        &peer.node_id[..peer.node_id.len().min(8)]
    );

    // v2.2.3 消息加速：同网优先走 TCP 直连（局域网秒达，不经 iroh 海外 relay），
    //   仅当 TCP 不可达（跨网/离线/超时）才回退 iroh 加密 P2P。
    //   ——与桌面端 send_message/send_file 的 use_tcp 逻辑对齐。
    match send_frame_tcp(state, &peer, &env).await {
        Ok(()) => {
            tracing::info!(
                "[send] ✅ 消息已送达 {}（TCP 直连），总耗时 {:?}",
                peer.device,
                t0.elapsed()
            );
            return Ok(());
        }
        Err(e) => {
            tracing::warn!("[send] TCP 直连不可用（{}），回退 iroh 加密通道…", e);
        }
    }

    // 通路 2：iroh 加密 P2P 回退（跨网）
    match send_frame_iroh(state, &peer, &env).await {
        Ok(()) => {
            tracing::info!(
                "[send] ✅ 消息已送达 {}（iroh 回退），总耗时 {:?}",
                peer.device,
                t0.elapsed()
            );
            Ok(())
        }
        Err(e) => {
            tracing::error!(
                "[send] ❌ 消息未送达 {}：TCP 直连、iroh 均失败",
                peer.device
            );
            bail!("消息未送达 {}：TCP 直连（{}）、iroh 均失败", peer.device, e);
        }
    }
}

/// v2.2.2 传输修复：发送群聊广播消息（iroh 优先，失败回退 TCP）。
/// 与 send_message 语义一致，仅帧类型不同（GroupMessage）。
pub async fn send_group_message(state: &Arc<AppState>, to: &str, text: &str) -> Result<()> {
    let peer = state.resolve_target(to).await.context("无可用对端")?;
    if peer.node_id.is_empty() {
        bail!("对端 {} 暂无 NodeId（等待 mDNS/握手补全）", peer.device);
    }

    let mut env = Envelope::control(
        MsgType::GroupMessage,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    env.text = Some(text.to_string());
    env.node_id = Some(state.iroh.node_id().to_string());

    let t0 = Instant::now();
    // v2.2.3 群聊加速：同网优先 TCP 直连，失败回退 iroh（与 send_message 对齐）
    match send_frame_tcp(state, &peer, &env).await {
        Ok(()) => {
            tracing::info!(
                "[send-group] ✅ 群聊消息送达 {}（TCP 直连），耗时 {:?}",
                peer.device,
                t0.elapsed()
            );
            return Ok(());
        }
        Err(e) => {
            tracing::warn!("[send-group] TCP 直连不可用（{}），回退 iroh…", e);
        }
    }
    // 通路 2：iroh 回退
    match send_frame_iroh(state, &peer, &env).await {
        Ok(()) => {
            tracing::info!(
                "[send-group] ✅ 群聊消息送达 {}（iroh 回退），耗时 {:?}",
                peer.device,
                t0.elapsed()
            );
            Ok(())
        }
        Err(e) => {
            bail!(
                "群聊消息未送达 {}：TCP 直连、iroh 均失败（{}）",
                peer.device,
                e
            );
        }
    }
}

/// 发送一帧 AI JSON（Phase 7，ALPN `arlink-ai` 双向双工通道）。
///
/// 供 `POST /api/ai/send` 调用：Python 等外部 AI 脚本经本机 HTTP 发 JSON，
/// 本函数经 iroh 双向流送达对端 AiHandler（对端推 SSE `ai_message` 给其 AI 消费者）。
/// 单帧短会话：connect → open_bi → 写 Ai 帧 → finish → 读回执。
/// （双工性由两端各自会话叠加实现：A→B 与 B→A 是两条独立 QUIC 流，
/// 天然互不阻塞，满足 §7.3「一边发一边收」。）
pub async fn send_ai(state: &Arc<AppState>, to: &str, data: serde_json::Value) -> Result<String> {
    use std::str::FromStr;
    let peer = state.resolve_target(to).await.context("无可用对端")?;
    if peer.node_id.is_empty() {
        bail!(
            "对端 {} 暂无 NodeId（等待 mDNS/握手补全），无法经 iroh 发送 AI 帧",
            peer.device
        );
    }
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;
    let conn = state
        .iroh
        .connect(node_id, crate::iroh_node::ALPN_AI)
        .await?;
    let (mut send, mut recv) = conn.open_bi().await.context("iroh open_bi 失败")?;

    let mut env = Envelope::control(MsgType::Ai, &state.device, &peer.device, &state.token_hash);
    env.extra = Some(data);
    env.node_id = Some(state.iroh.node_id().to_string());
    let msg_id = env.msg_id.clone();
    write_frame(&mut send, &env, &[]).await?;
    send.finish().context("iroh send.finish 失败")?;
    // 读对端回执（确认送达）。
    let _ = read_frame(&mut recv).await?;
    Ok(msg_id)
}

/// 发送环境快照（v2.0：经 iroh 加密 P2P 双向流发给对端，可跨网）。
///
/// 复用 `ALPN_MSG` 消息通道：`connect(node_id, ALPN_MSG)` → `open_bi` → 写 Snapshot 帧
/// → `finish` → 读 Ack。接收端由 `iroh_node::MsgHandler` 的 Snapshot 分支处理（推 SSE + 回 Ack），
/// 与 TCP 版 `handle_conn` 的 Snapshot 分支行为一致。
pub async fn send_snapshot(state: &Arc<AppState>, to: &str, snap: serde_json::Value) -> Result<()> {
    use std::str::FromStr;
    let peer = state.resolve_target(to).await.context("无可用对端")?;
    if peer.node_id.is_empty() {
        bail!(
            "对端 {} 暂无 NodeId（等待 mDNS/握手补全），无法经 iroh 发送快照",
            peer.device
        );
    }
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;
    let conn = state
        .iroh
        .connect(node_id, crate::iroh_node::ALPN_MSG)
        .await?;
    let (mut send, mut recv) = conn.open_bi().await.context("iroh open_bi 失败")?;
    let mut env = Envelope::control(
        MsgType::Snapshot,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    env.extra = Some(snap);
    env.node_id = Some(state.iroh.node_id().to_string());
    write_frame(&mut send, &env, &[]).await?;
    send.finish().context("iroh send.finish 失败")?;
    let _ = read_frame(&mut recv).await?;
    Ok(())
}

async fn record_speed(state: &Arc<AppState>, bytes: u64, elapsed: f64) {
    let mbps = netprobe::mbps_from(bytes, elapsed);
    if mbps > 0.0 {
        let mut w = state.speed.write().await;
        w.record(mbps, mbps, 0.0);
    }
}

/// 读满一个缓冲（除非到达 EOF）。返回实际字节数。
async fn read_full(file: &mut tokio::fs::File, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// WiFi 双向测速探针（§2.0）：每 2s 对每个在线对端发一次空白 probe 小包，
/// 测 RTT 与瞬时吞吐，记入滑动窗口；随后按窗口调整发送并发（§2.2）。
///
/// v2.0：探针改走 iroh 加密 P2P（ALPN_MSG）。`connect → open_bi → 写 SpeedProbe(payload)
/// → finish → 读 SpeedEcho`，对端由 `iroh_node::MsgHandler` 的 SpeedProbe 分支回显。
/// 跨网时测得的 RTT/吞吐反映真实 P2P/中继链路，比原 LAN TCP 更贴近实际传输面。
pub async fn run_speed_probe(state: Arc<AppState>) {
    use std::str::FromStr;
    const PROBE_BYTES: usize = 64 * 1024;
    let payload = vec![0u8; PROBE_BYTES];
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let targets: Vec<_> = {
            let peers = state.peers.read().await;
            peers
                .values()
                .filter(|p| p.online && p.token_ok)
                .cloned()
                .collect()
        };
        for peer in targets {
            if peer.node_id.is_empty() {
                continue; // 尚无 NodeId（等待 mDNS/握手补全），本轮跳过测速
            }
            let node_id = match iroh::EndpointId::from_str(&peer.node_id) {
                Ok(n) => n,
                Err(_) => continue,
            };
            let t0 = Instant::now();
            let conn = match state
                .iroh
                .connect(node_id, crate::iroh_node::ALPN_MSG)
                .await
            {
                Ok(c) => c,
                Err(_) => continue,
            };
            let (mut send, mut recv) = match conn.open_bi().await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let mut env = Envelope::control(
                MsgType::SpeedProbe,
                &state.device,
                &peer.device,
                &state.token_hash,
            );
            env.pipe_level = PipeLevel::Control as u8;
            if write_frame(&mut send, &env, &payload).await.is_err() {
                continue;
            }
            if send.finish().is_err() {
                continue;
            }
            match read_frame(&mut recv).await {
                Ok((resp, echo)) if resp.kind == MsgType::SpeedEcho => {
                    let rtt = t0.elapsed().as_secs_f64();
                    // 往返传输 2×payload；吞吐取单向近似
                    let bytes = (PROBE_BYTES + echo.len()) as u64;
                    let mbps = netprobe::mbps_from(bytes, rtt);
                    let mut w = state.speed.write().await;
                    w.record(mbps, mbps, rtt * 1000.0);
                }
                _ => {}
            }
        }
        // 联动自适应并发（§2.2）
        let target = { state.speed.read().await.recommended_concurrency() };
        state.pipes.set_limit(target).await;
    }
}

/// 阻塞式流式计算文件 BLAKE3（1MB 读块）。
fn hash_file_blocking(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::unpack_dir_tar_no_meta;

    #[test]
    fn dir_tar_unpack_no_meta_keeps_chinese_and_nested_files() {
        let root = std::env::temp_dir().join(format!("arlink_tar_test_{}", uuid::Uuid::new_v4()));
        let src = root.join("src").join("测试相册");
        let nested = src.join("子目录");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("照片A.txt"), "hello 中文").unwrap();

        let tar_path = root.join("测试相册.arlinkdir.tar");
        {
            let f = std::fs::File::create(&tar_path).unwrap();
            let mut b = tar::Builder::new(f);
            b.follow_symlinks(false);
            b.append_dir_all("测试相册", &src).unwrap();
            b.into_inner().unwrap();
        }
        let staging = root.join("staging");
        unpack_dir_tar_no_meta(&tar_path, &staging).unwrap();
        let got = std::fs::read_to_string(staging.join("测试相册/子目录/照片A.txt")).unwrap();
        assert_eq!(got, "hello 中文");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dir_tar_unpack_no_meta_rejects_path_traversal() {
        let root = std::env::temp_dir().join(format!("arlink_tar_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let tar_path = root.join("evil.tar");
        {
            let f = std::fs::File::create(&tar_path).unwrap();
            let mut b = tar::Builder::new(f);
            let mut h = tar::Header::new_gnu();
            // append_data 会拒绝 `..`，这里直接写 header 原始 name 字段构造恶意归档
            h.as_old_mut().name[..11].copy_from_slice(b"../evil.txt");
            h.set_size(3);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            b.append(&h, &b"bad"[..]).unwrap();
            b.into_inner().unwrap();
        }
        let staging = root.join("staging");
        assert!(unpack_dir_tar_no_meta(&tar_path, &staging).is_err());
        assert!(!root.join("evil.txt").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
