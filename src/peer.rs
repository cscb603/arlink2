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
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde_json::json;
use socket2::{SockRef, TcpKeepalive};
use std::io::SeekFrom;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

/// v2.2: 大文件并行传输参数。
/// 并行流数——固定 4，可由环境变量 `ARLINK_PARALLEL` 覆盖。
const PARALLEL_STREAMS: usize = 4;
/// 触发并行的最小文件字节（>256MB）。
const PARALLEL_MIN_SIZE: u64 = 256 * 1024 * 1024;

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

        // v2.3.2 彻底拉黑：用帧内 node_id（发送端已随帧上报）或 IP 反查 peers 判断是否被拉黑。
        // 两种路径任命中即丢弃本帧（不入库、不回执、不断连接持续读到 EOF）。
        let sender_nid = env.node_id.clone().unwrap_or_default();
        let blocked_sender = if !sender_nid.is_empty() {
            state.blocked.read().await.contains_key(&sender_nid)
        } else {
            // TCP 帧无 node_id（旧版对端/极早期帧）：退回按 IP 在 peers 表反查 node_id。
            let ip = peer_addr.ip().to_string();
            let found = {
                let peers = state.peers.read().await;
                peers
                    .values()
                    .find(|p| p.ip.to_string() == ip)
                    .map(|p| p.node_id.clone())
            };
            match found {
                Some(nid) if !nid.is_empty() => state.blocked.read().await.contains_key(&nid),
                _ => false,
            }
        };
        if blocked_sender {
            tracing::warn!("来自 {peer_addr} 的连接来自被拉黑设备，丢弃帧");
            break;
        }

        match env.kind {
            MsgType::Hello | MsgType::Ping => {
                let mut ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                // v2.0：Hello/Ping 的 Ack 回带本机 NodeId，供发起端跨子网握手回填对端 NodeId
                ack.node_id = Some(state.iroh.node_id().to_string());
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
                    json!({"from": env.from, "text": text, "msg_id": env.msg_id}),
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
                    json!({"from": env.from, "text": text, "msg_id": env.msg_id}),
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
                    Ok(_) => {} // StreamDone 或其他帧—忽略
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
            //（原 `else` 分支是死代码：read_frame 分支永远处于 enabled 状态，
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
        state.dirs.unique_inbox_path(filename)
    };
    if let Some(parent) = final_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let (actual_hash, size) = merge_chunks(tmp_dir, total, &final_path).await?;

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
    // `tar` crate 的 unpack 自带路径穿越防护（拒绝 `../` 与绝对路径条目）。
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
                let f = std::fs::File::open(&tar_file)?;
                let mut ar = tar::Archive::new(std::io::BufReader::new(f));
                ar.set_preserve_permissions(false); // 跨平台不保留权限位，Win/Mac 一致
                ar.unpack(&staging_c)?;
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
                bail!("文件夹解包失败: {e}");
            }
        };
        tokio::fs::rename(&top_dir, &dest)
            .await
            .with_context(|| format!("文件夹改名失败 {top_dir:?} -> {dest:?}"))?;
        let _ = tokio::fs::remove_dir_all(&staging).await;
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

/// 发送端等待接收端最终 Ack/Nack，带超时。
///
/// 旧实现直接 `read_frame(..).await?` 无限等待：接收端一旦异常（如历史上的
/// 单分片死锁），发送任务会永久挂起，且因发送调度器有并发信号量，
/// 挂住的任务会逐步吃光配额，最终**整条发送队列瘫痪**——表现为
/// 「后来发什么都没反应」。此处给出上限，超时即报错让上层走失败/重试路径。
async fn wait_ack<S>(stream: &mut S, filename: &str) -> Result<(Envelope, Vec<u8>)>
where
    S: AsyncRead + Unpin,
{
    wait_ack_within(stream, filename, ACK_WAIT_TIMEOUT).await
}

/// `wait_ack` 的可注入超时版本（单测用短超时，生产走 `ACK_WAIT_TIMEOUT`）。
async fn wait_ack_within<S>(
    stream: &mut S,
    filename: &str,
    limit: Duration,
) -> Result<(Envelope, Vec<u8>)>
where
    S: AsyncRead + Unpin,
{
    match tokio::time::timeout(limit, read_frame(stream)).await {
        Ok(r) => r,
        Err(_) => bail!(
            "等待对端确认超时（{}s）：{}（对端可能未完成合并校验，请重试）",
            limit.as_secs(),
            filename
        ),
    }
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
                let permit = state.pipes.acquire().await;
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = send_file(&st, &task).await {
                        tracing::warn!("发送失败 {:?}: {e}", task.path);
                    }
                    st.pipes.finish();
                    st.emit(SseEvent::new("queue", serde_json::to_value(st.pipes.stats()).unwrap_or_default()));
                });
            }
        }
    }
}

/// 发送一个文件到目标对端。
/// 发送主连接双工流：局域网走 TCP 直连（`TcpStream`），跨网回退走 iroh（`join(Recv, Send)`）。
/// 两种底层都满足 `AsyncRead + AsyncWrite + Unpin`，`send_file` 的帧协议对两者零差别复用。
enum Duplex {
    Tcp(TcpStream),
    Iroh(tokio::io::Join<RecvStream, SendStream>),
}

impl AsyncRead for Duplex {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Duplex::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Duplex::Iroh(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Duplex {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Duplex::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Duplex::Iroh(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Duplex::Tcp(s) => Pin::new(s).poll_flush(cx),
            Duplex::Iroh(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Duplex::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Duplex::Iroh(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// v2.2.3：为 Duplex 提供写半关闭 `finish()`，Tcp 与 iroh 统一走 `AsyncWriteExt::shutdown()`。
/// 该 trait 方法通过 `poll_shutdown`（上面的实现）转发——对 TCP 即写侧 shutdown，
/// 对 iroh `Join` 委托给内部 `SendStream`，其 `poll_shutdown` 发送 QUIC FIN（等价 finish）。
impl Duplex {
    async fn finish(&mut self) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.shutdown().await
    }
}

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

    // 计算完整 BLAKE3（大文件放阻塞线程池）
    let path_clone = path.clone();
    let file_hash = tokio::task::spawn_blocking(move || hash_file_blocking(&path_clone)).await??;

    // §2.7 去重探询：本机曾收发过该内容 → 问对端是否已有（跳过重复传输）
    let need_send = {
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

    // v2.0：文件通道改走 iroh 加密 P2P 双向流（可跨网），复用同一帧协议。
    // open_bi 返回分离的 SendStream/RecvStream，用 tokio::io::join 合成单一
    // AsyncRead+AsyncWrite 对象，令下方既有分片协议（读写交织）零改复用。
    use std::str::FromStr;
    if peer.node_id.is_empty() {
        bail!(
            "对端 {} 暂无 NodeId（等待 mDNS/握手补全），无法发送文件",
            peer.device
        );
    }
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;

    // §2.3 局域网优先：对端在线且暴露 TCP 端口 → 直连其 tcp_port。
    // 接收端 `handle_conn` 完整支持文件协议（Hello/ProbeResume/File…），秒达且不经海外 relay。
    // 仅当 TCP 不可达（跨网/离线）才回退 iroh 加密 P2P 双向流。
    let use_tcp = peer.online && peer.tcp_port > 0 && !peer.ip.is_unspecified();
    let (mut stream, conn): (Duplex, Option<iroh::endpoint::Connection>) = if use_tcp {
        match tokio::time::timeout(
            Duration::from_secs(3),
            TcpStream::connect((peer.ip, peer.tcp_port)),
        )
        .await
        {
            Ok(Ok(tcp)) => {
                tracing::info!(
                    "[send-file] TCP 直连 {}:{} 成功，走局域网直传",
                    peer.ip,
                    peer.tcp_port
                );
                (Duplex::Tcp(tcp), None)
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    "[send-file] TCP 直连 {}:{} 失败({e})，回退 iroh",
                    peer.ip,
                    peer.tcp_port
                );
                let c = state
                    .iroh
                    .connect(node_id, crate::iroh_node::ALPN_FILE)
                    .await
                    .with_context(|| format!("连接对端失败: {}", peer.device))?;
                let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
                (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
            }
            Err(_) => {
                tracing::warn!(
                    "[send-file] TCP 直连 {}:{} 超时，回退 iroh",
                    peer.ip,
                    peer.tcp_port
                );
                let c = state
                    .iroh
                    .connect(node_id, crate::iroh_node::ALPN_FILE)
                    .await
                    .with_context(|| format!("连接对端失败: {}", peer.device))?;
                let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
                (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
            }
        }
    } else {
        let c = state
            .iroh
            .connect(node_id, crate::iroh_node::ALPN_FILE)
            .await
            .with_context(|| format!("连接对端失败: {}", peer.device))?;
        let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
        (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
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
        let (ack, _) = wait_ack(&mut stream, &filename).await?;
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

    // v2.2: 大文件并行分片传输（>256MB + 足够分片数）
    // 所有并行流都走 conn.open_bi() 新建，不复用原有 stream。
    // 原有 stream 保留用于 ProbeResume 握手和最终 Ack。
    let use_parallel =
        size > PARALLEL_MIN_SIZE && missing.len() > PARALLEL_STREAMS && conn.is_some();
    if use_parallel {
        let bins = split_into_bins(&missing, PARALLEL_STREAMS);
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
        };

        let mut handles = Vec::new();
        for bin in &bins {
            if bin.is_empty() {
                continue;
            }
            let bin = bin.clone();
            let conn_c = conn
                .as_ref()
                .expect("use_parallel 已在 guard 中保证 iroh 主连接存在")
                .clone();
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
            let sender_nid_c = sender_nid.clone();

            handles.push(tokio::spawn(async move {
                let (s, r) = conn_c.open_bi().await.context("并行流 open_bi 失败")?;
                let mut duplex = tokio::io::join(r, s);
                let mut file = tokio::fs::File::open(&path_c)
                    .await
                    .context("并行流打开文件失败")?;
                let mut buf = vec![0u8; CHUNK_SIZE];

                for &idx in &bin {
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
                        token_hash: String::new(),
                        priority: 1,
                        timestamp: chrono::Utc::now().timestamp(),
                        text: None,
                        extra: None,
                        node_id: Some(sender_nid_c.clone()),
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
        let (resp, _) = wait_ack(&mut stream, &filename).await?;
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
            };
            let t0 = Instant::now();
            write_frame(&mut stream, &env, &payload).await?;
            let dt = t0.elapsed().as_secs_f64();
            record_speed(state, n as u64, dt).await;
            sent_bytes += n as u64;
            emit_progress(state, &msg_id, (done + 1) as u32, missing_total, size);
        }

        // 等待接收端最终 ACK / NACK
        let (resp, _) = wait_ack(&mut stream, &filename).await?;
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

/// 发送一条文本消息（v2.0：经 iroh 加密 P2P 双向流发给目标 NodeId，可跨网）。
///
/// 流程：解析对端 NodeId → `iroh.connect(node_id, ALPN_MSG)` → `open_bi()`
/// → 写 Message 帧 → `finish` → 读 Ack。帧协议与 TCP 版完全一致（复用 `message.rs`）。
pub async fn send_message(state: &Arc<AppState>, to: &str, text: &str) -> Result<()> {
    use std::str::FromStr;
    let peer = state.resolve_target(to).await.context("无可用对端")?;
    if peer.node_id.is_empty() {
        bail!(
            "对端 {} 暂无 NodeId（等待 mDNS/握手补全），无法经 iroh 发送",
            peer.device
        );
    }
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;

    let t0 = std::time::Instant::now();
    tracing::info!(
        "[send] 开始发送给 {} (node_id={}…)",
        peer.device,
        &peer.node_id[..peer.node_id.len().min(8)]
    );
    // v2.2.3 消息加速：局域网优先走 TCP 直连（同网秒达，不经 iroh 海外 relay）；
    //   仅当 TCP 不可达（跨网/离线）才回退 iroh 加密 P2P。与 send_file 的 use_tcp 对称。
    let use_tcp = peer.online && peer.tcp_port > 0 && !peer.ip.is_unspecified();
    // 统一读写流：同网 TCP 直连秒达；跨网走 iroh
    let (mut stream, conn): (Duplex, Option<iroh::endpoint::Connection>) = if use_tcp {
        match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::TcpStream::connect((peer.ip, peer.tcp_port)),
        )
        .await
        {
            Ok(Ok(tcp)) => {
                tracing::info!(
                    "[send] TCP 直连 {}:{} 成功，走局域网直传（免海外 relay）",
                    peer.ip,
                    peer.tcp_port
                );
                (Duplex::Tcp(tcp), None)
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    "[send] TCP 直连 {}:{} 失败({e})，回退 iroh",
                    peer.ip,
                    peer.tcp_port
                );
                let c = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
                )
                .await
                .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s): {}", peer.device))?
                .map_err(|_e| anyhow::anyhow!("iroh 连接失败: {}", peer.device))?;
                let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
                (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
            }
            Err(_) => {
                tracing::warn!(
                    "[send] TCP 直连 {}:{} 超时，回退 iroh",
                    peer.ip,
                    peer.tcp_port
                );
                let c = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
                )
                .await
                .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s): {}", peer.device))?
                .map_err(|_e| anyhow::anyhow!("iroh 连接失败: {}", peer.device))?;
                let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
                (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
            }
        }
    } else {
        // 跨网：对端未暴露 TCP / 离线 → 直接走 iroh 加密 P2P
        let c = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
        )
        .await
        .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s): {}", peer.device))?
        .map_err(|_e| anyhow::anyhow!("iroh 连接失败: {}", peer.device))?;
        let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
        (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
    };
    tracing::info!("[send] 通道建立 {}，耗时 {:?}", peer.device, t0.elapsed());

    let mut env = Envelope::control(
        MsgType::Message,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    env.text = Some(text.to_string());
    env.node_id = Some(state.iroh.node_id().to_string());
    write_frame(&mut stream, &env, &[]).await?;
    stream.finish().await.ok();

    // 读取对端 Ack（确认送达），同样 8s 超时，避免收不到 Ack 时空挂。
    // v2.1：校验 Ack 的 from 与目标一致——身份克隆场景下 Ack 可能环回自错误设备
    //（历史 bug：两台 Mac 撞 node_id 消息全环回），必须暴露而非谎报「已送达」。
    // v2.2.3：改为从统一读写流 stream 读取（TCP 直连 / iroh 双通道已封进 Duplex）。
    match tokio::time::timeout(std::time::Duration::from_secs(8), read_frame(&mut stream)).await {
        Ok(Ok((ack, _))) => {
            if !ack.from.is_empty() && ack.from != peer.device {
                tracing::error!(
                    "[send] ⚠️ Ack 来自「{}」但目标是「{}」——对端身份异常（疑似 node_id 撞车）",
                    ack.from,
                    peer.device
                );
                bail!(
                    "送达确认异常：回执来自 {} 而非 {}（设备身份可能重复，请两边都点 ♻️ 重置）",
                    ack.from,
                    peer.device
                );
            }
        }
        Ok(Err(e)) => {
            tracing::error!("[send] 对端未回 Ack {}: {e}", peer.device);
            bail!("对端未确认收到消息: {}", peer.device);
        }
        Err(_) => {
            tracing::error!(
                "[send] 读取对端 Ack 超时(8s) {}：消息可能未送达",
                peer.device
            );
            bail!("读取对端确认超时(8s): {}（消息可能未送达）", peer.device);
        }
    }
    // 官方 QUIC 最佳实践（iroh using-quic 指南）：单交互模式下发送方收到响应后
    // 必须显式关闭连接，否则接收方 QUIC 层会卡约 30s 才发现连接关闭，造成「假连接」、
    // 连接资源滞留。close 为优雅关闭（error_code=0）。仅在 iroh 连接存在时关闭。
    if let Some(c) = conn {
        c.close(0u32.into(), b"arlink-msg-done");
    }
    tracing::info!(
        "[send] ✅ 消息已送达对端 {}，总耗时 {:?}",
        peer.device,
        t0.elapsed()
    );
    Ok(())
}

/// v2.2: 发送群聊广播消息（MsgType::GroupMessage）到指定对端。
/// 与 send_message 语义一致，仅帧类型不同。
/// v2.2.3：同样改为局域网 TCP 直连优先（同网秒达），失败回退 iroh 加密 P2P。
pub async fn send_group_message(state: &Arc<AppState>, to: &str, text: &str) -> Result<()> {
    use std::str::FromStr;
    let peer = state.resolve_target(to).await.context("无可用对端")?;
    if peer.node_id.is_empty() {
        bail!("对端 {} 暂无 NodeId，无法经 iroh 发送群聊消息", peer.device);
    }
    let node_id = iroh::EndpointId::from_str(&peer.node_id)
        .map_err(|e| anyhow::anyhow!("对端 NodeId 解析失败 ({}): {e}", peer.node_id))?;

    let t0 = std::time::Instant::now();
    // v2.2.3 群聊加速与 send_message 对称：局域网优先 TCP 直连，失败回退 iroh。
    let use_tcp = peer.online && peer.tcp_port > 0 && !peer.ip.is_unspecified();
    let (mut stream, conn): (Duplex, Option<iroh::endpoint::Connection>) = if use_tcp {
        match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::TcpStream::connect((peer.ip, peer.tcp_port)),
        )
        .await
        {
            Ok(Ok(tcp)) => {
                tracing::info!(
                    "[send-group] TCP 直连 {}:{} 成功，走局域网直传",
                    peer.ip,
                    peer.tcp_port
                );
                (Duplex::Tcp(tcp), None)
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    "[send-group] TCP 直连 {}:{} 失败({e})，回退 iroh",
                    peer.ip,
                    peer.tcp_port
                );
                let c = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
                )
                .await
                .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s): {}", peer.device))?
                .map_err(|e| anyhow::anyhow!("iroh 连接失败: {e}"))?;
                let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
                (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
            }
            Err(_) => {
                tracing::warn!(
                    "[send-group] TCP 直连 {}:{} 超时，回退 iroh",
                    peer.ip,
                    peer.tcp_port
                );
                let c = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
                )
                .await
                .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s): {}", peer.device))?
                .map_err(|e| anyhow::anyhow!("iroh 连接失败: {e}"))?;
                let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
                (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
            }
        }
    } else {
        // 跨网：对端未暴露 TCP / 离线 → 直接走 iroh 加密 P2P
        let c = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
        )
        .await
        .map_err(|_| anyhow::anyhow!("iroh 连接超时(8s): {}", peer.device))?
        .map_err(|e| anyhow::anyhow!("iroh 连接失败: {e}"))?;
        let (send, recv) = c.open_bi().await.context("iroh open_bi 失败")?;
        (Duplex::Iroh(tokio::io::join(recv, send)), Some(c))
    };
    tracing::info!(
        "[send-group] 通道建立 {}，耗时 {:?}",
        peer.device,
        t0.elapsed()
    );

    let mut env = Envelope::control(
        MsgType::GroupMessage,
        &state.device,
        &peer.device,
        &state.token_hash,
    );
    env.text = Some(text.to_string());
    env.node_id = Some(state.iroh.node_id().to_string());
    write_frame(&mut stream, &env, &[]).await?;
    stream.finish().await.ok();

    // 读 Ack
    match tokio::time::timeout(std::time::Duration::from_secs(8), read_frame(&mut stream)).await {
        Ok(Ok((ack, _))) => {
            if !ack.from.is_empty() && ack.from != peer.device {
                bail!("群聊 Ack 来自异常设备 {}（可能身份重复）", ack.from);
            }
        }
        Ok(Err(e)) => bail!("对端未回 Ack: {e}"),
        Err(_) => bail!("读取群聊 Ack 超时(8s)"),
    }
    if let Some(c) = conn {
        c.close(0u32.into(), b"arlink-msg-done");
    }
    Ok(())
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
            env.node_id = Some(state.iroh.node_id().to_string());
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
    use super::*;
    use crate::message::total_chunks_for;

    /// 回归：单分片文件（≤4MB）首帧到达即必须判定收齐。
    ///
    /// 这是 v2.2「Windows 说已送达、Mac 毫无反应」故障的分界点：
    /// 旧实现把判定放在 `select!` 之后，导致此场景下接收端继续等下一帧、
    /// 发送端同时等 Ack，双方永久互等。实测卡死样本为 1.7MB 的 zip。
    #[test]
    fn single_chunk_file_completes_on_first_frame() {
        // 实测卡死样本：TokenTrim-v0.4.1-源码.zip ≈ 1.7MB
        let total = total_chunks_for(1_782_579);
        assert_eq!(total, 1, "≤4MB 文件必须只有 1 个分片");
        assert!(
            all_chunks_received(1, total),
            "首帧收完即应收齐——不得再进 select! 等下一帧，否则死锁"
        );
    }

    /// 边界：0 字节文件也算 1 个分片，同样走首帧收尾路径。
    #[test]
    fn empty_file_is_single_chunk() {
        assert_eq!(total_chunks_for(0), 1);
        assert!(all_chunks_received(1, total_chunks_for(0)));
    }

    /// 恰好 4MB 仍是单分片；4MB+1 字节起进入多分片。
    #[test]
    fn chunk_boundary_is_exactly_4mb() {
        assert_eq!(total_chunks_for(CHUNK_SIZE as u64), 1);
        assert_eq!(total_chunks_for(CHUNK_SIZE as u64 + 1), 2);
    }

    /// 多分片文件在最后一片到达前不得判定收齐（防止误提前合并、校验失败）。
    #[test]
    fn multi_chunk_not_complete_until_last() {
        let total = total_chunks_for(10 * 1024 * 1024); // 10MB → 3 片
        assert_eq!(total, 3);
        assert!(!all_chunks_received(1, total));
        assert!(!all_chunks_received(2, total));
        assert!(all_chunks_received(3, total));
        // 去重后不应出现，但宽松判定要能兜住
        assert!(all_chunks_received(4, total));
    }

    /// 启动自愈的选取条件：真实故障现场的 meta.json 必须被判为「已收齐」，
    /// 从而被 `recover_orphaned_transfers` 捞回，而不是被 `scan_incomplete`
    /// 跳过、最终被 `cleanup_stale` 静默删除。
    ///
    /// 夹具取自 2026-08-01 实际卡死的 `~/.arlink/tmp/dfe46b6a-…/meta.json`。
    #[test]
    fn real_stuck_transfer_is_recognized_as_orphan() {
        let raw = r#"{
            "msg_id":"dfe46b6a-286c-4404-9311-63ddbdd13c96",
            "filename":"TokenTrim-v0.4.1-源码.zip",
            "size":1709600,
            "total_chunks":1,
            "blake3":"51b3147916f7cf3dcf448f6711aaad0b706c53091513a2ff25fb98c800024e23",
            "from_device":"win",
            "received_chunks":[0],
            "created_at":1785555382
        }"#;
        let meta: crate::resume::ResumeMeta = serde_json::from_str(raw).unwrap();
        assert!(meta.is_complete(), "分片已收齐 → 应被自愈捞回");
        assert!(meta.missing().is_empty(), "不应再向发送端索要任何分片");
        assert_eq!(total_chunks_for(meta.size), meta.total_chunks);
    }

    /// `wait_ack` 正常路径：对端已回 Ack 时应原样读出。
    #[tokio::test]
    async fn wait_ack_reads_normal_ack() {
        let env = Envelope::control(MsgType::Ack, "win", "mac", "tokenhash");
        let mut buf: Vec<u8> = Vec::new();
        write_frame(&mut buf, &env, &[]).await.unwrap();

        let mut cur = std::io::Cursor::new(buf);
        let (got, payload) = wait_ack_within(&mut cur, "a.zip", Duration::from_secs(5))
            .await
            .expect("正常 Ack 必须被读出");
        assert_eq!(got.kind, MsgType::Ack);
        assert_eq!(got.from, "win");
        assert!(payload.is_empty());
    }

    /// 回归：对端静默（进程被杀 / 网络黑洞）时发送端必须超时退出，
    /// 不能像旧实现那样无限 `read_frame`——否则并发信号量被逐步吃光，
    /// 整条发送队列瘫痪，表现为「后来发什么都没反应」。
    #[tokio::test]
    async fn wait_ack_times_out_on_silent_peer() {
        // 保留 _peer 绑定：另一端存活 → 不会 EOF，read 会一直 pending
        let (mut me, _peer) = tokio::io::duplex(64);
        let err = wait_ack_within(&mut me, "big.iso", Duration::from_millis(80))
            .await
            .expect_err("静默对端必须触发超时");
        let msg = err.to_string();
        assert!(msg.contains("超时"), "错误信息应说明超时，实际：{msg}");
        assert!(msg.contains("big.iso"), "错误信息应带文件名，实际：{msg}");
    }
}
