//! iroh_node.rs —— ARLink v2.0 iroh 加密 P2P 端点封装（Phase 1 骨架）。
//!
//! 职责（白皮书 §1 契约：网络层 TCP → iroh 加密 P2P，可跨网）：
//!   - 生成 / 持久化节点密钥 `SecretKey`（重启后 NodeId 不变，known_peers 才能稳定复连）；
//!   - 绑定 `Endpoint`（`presets::N0`：QUIC + n0 公共中继 relay + Pkarr/DNS 地址发现，
//!     因此**仅凭对端 NodeId 即可跨网连接**，无需存储对端 IP —— 满足 §2.2#5）；
//!   - 注册 3 条 ALPN 协议路由：`arlink-msg` / `arlink-file` / `arlink-ai`；
//!   - 暴露 `node_id()` / `connect()` / `endpoint()` 供上层各 transport 复用。
//!
//! Phase 1 边界：三条 ALPN 均挂「桩 handler」（accept 后记录日志即 drop 连接），
//!              真正的帧收发在 Phase 2（msg）/ Phase 3（file）/ Phase 7（ai）逐条替换。
//!              帧协议 `message.rs::{write_frame, read_frame}` 泛型于 AsyncRead/AsyncWrite，
//!              iroh 的 `SendStream`/`RecvStream` 实现这两个 trait，届时可零改复用。

use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use iroh::{
    Endpoint, EndpointId, SecretKey,
    endpoint::presets,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use serde_json::json;

use crate::message::{Envelope, MsgType, read_frame, write_frame};
use crate::state::{AppState, LogEntry, SseEvent};

/// v2.2: 重导出 Connection 类型，供 peer.rs 多流接收使用。
pub use iroh::endpoint::Connection;

/// 全局 AppState 句柄：`IrohNode` 在 `AppState` 之前构造（见 `main::bootstrap` 鸡生蛋），
/// 故 ALPN handler 无法在 `bind()` 时持有 `Arc<AppState>`。改由 `bootstrap` 构造完
/// `AppState` 后调用 `set_state()` 写入此 `OnceLock`，handler 在 `accept()` 时读取。
static APP_STATE: OnceLock<Arc<AppState>> = OnceLock::new();

/// ALPN：消息通道（Phase 2 实现帧收发）。
pub const ALPN_MSG: &[u8] = b"arlink-msg";
/// ALPN：文件通道（Phase 3）。
pub const ALPN_FILE: &[u8] = b"arlink-file";
/// ALPN：AI 双向双工通道（Phase 7，基于 open_bi）。
pub const ALPN_AI: &[u8] = b"arlink-ai";

/// 节点密钥文件名（存于 `~/.arlink/cache/`，32 原始字节）。
const SECRET_FILE: &str = "node_secret.key";

/// iroh 端点封装。
///
/// 持有 `Endpoint` 与 `Router`：`Router` 一旦 drop 即中止 accept 循环，
/// 故必须随 `AppState` 一起长期存活（见 `main::bootstrap`）。
pub struct IrohNode {
    endpoint: Endpoint,
    /// 仅需保持存活以维持 accept 循环，字段本身不再被读取。
    _router: Router,
    /// 本节点 NodeId 的字符串形式（公钥 hex），跨网寻址唯一标识。
    node_id: String,
}

impl IrohNode {
    /// 绑定端点并挂载 3 条 ALPN 的桩 handler。
    ///
    /// `secret` 为持久化的节点密钥，保证重启后 NodeId 不变。
    pub async fn bind(secret: SecretKey) -> Result<Self> {
        // 注意：ALPN 由 `Router::spawn()` 内部 `endpoint.set_alpns(..)` 自动写入 endpoint，
        // 故此处**无需**在 builder 上再调 `.alpns(..)`（实测 iroh-1.0.3 protocol.rs::spawn）。
        //
        // preset 选择（基于 iroh 官方推荐）：
        // - 桌面端：N0（公共中继 + DNS/PKARR 全局寻址，支持跨网连接）
        // - Android：原为 N0DisableRelay（禁用公共中继，避免国内网络下中继/DNS 阻塞；
        //   但导致安卓永远无法跨网——用户反馈「硅谷 Win 看不到安卓、无法互发」）。
        //   v2.2.3.1 起安卓也改回 N0，与桌面端一致，使安卓能被跨网自动发现互发。
        //   （同网 mDNS/QUIC 直连不受影响；若个别网络 n0 慢，仅表现为启动/首连略缓。）
        // v2.2.4：两端既已统一为 N0，原先的 cfg 分支完全相同，去掉死分支。
        let preset = presets::N0;
        let preset_name = "N0";
        log::info!("iroh: 开始绑定端点 (presets::{preset_name})...");
        let endpoint = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            Endpoint::builder(preset).secret_key(secret).bind(),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("iroh 端点绑定超时（15秒，preset={preset_name}），可能是网络/DNS 问题")
        })?
        .context(format!("iroh 端点绑定失败（presets::{preset_name}）"))?;
        log::info!("iroh: 端点绑定成功, node_id={}", endpoint.id());

        let node_id = endpoint.id().to_string();

        // Phase 7：三条 ALPN 全部挂真 handler（msg / file / ai 双工）。
        let router = Router::builder(endpoint.clone())
            .accept(ALPN_MSG, MsgHandler)
            .accept(ALPN_FILE, FileHandler)
            .accept(ALPN_AI, AiHandler)
            .spawn();

        Ok(Self {
            endpoint,
            _router: router,
            node_id,
        })
    }

    /// 本节点的 NodeId（公钥地址，跨网寻址唯一标识；重启不变）。
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// 注入全局 `AppState`（`bootstrap` 构造完 `AppState` 后调用一次）。
    ///
    /// 解决「IrohNode 先于 AppState 构造」的鸡生蛋：ALPN handler 需要 `AppState`
    /// 推 SSE / 校验 Token，但 handler 在 `bind()` 时已注册。此处把 `AppState`
    /// 写入进程级 `OnceLock`，handler 在 `accept()` 时读取。重复调用无副作用（忽略）。
    pub fn set_state(&self, state: Arc<AppState>) {
        if APP_STATE.set(state).is_err() {
            tracing::warn!("iroh set_state 重复调用，已忽略（AppState 只应注入一次）");
        }
    }

    /// 主动连接对端某条 ALPN。
    ///
    /// 仅凭对端 `EndpointId`（=NodeId）即可 —— `presets::N0` 的 Pkarr/DNS
    /// 地址发现会自动补全 relay/IP 地址，实现跨网连接。
    pub async fn connect(&self, peer: EndpointId, alpn: &[u8]) -> Result<Connection> {
        self.endpoint
            .connect(peer, alpn)
            .await
            .with_context(|| format!("iroh 连接对端失败: {peer}"))
    }

    /// 底层 `Endpoint` 句柄（后续 phase 的 transport 需要）。
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

/// 机器指纹文件名（与 key 同目录）：内容 = 本机唯一机器 ID。
/// 用于检测「key 被整盘克隆到另一台机器」——Syncthing/Tailscale 同类问题的
/// 业界惯例都是"检测克隆 → 重生身份"（systemd machine-id 同理）。
const MACHINE_FILE: &str = "node_secret.machine";
/// 身份重生标记：网络侧检测到 node_id 撞车时写入，下次启动强制重生。
const REGEN_MARKER: &str = "regen_identity";

/// 本机机器指纹：mac=IOPlatformUUID / win=MachineGuid / linux=machine-id；
/// 取不到时回退 hostname（弱指纹，聊胜于无）。
/// Android 上 machine-uid crate 不兼容，直接回退 hostname。
pub fn machine_fingerprint() -> String {
    #[cfg(not(target_os = "android"))]
    {
        machine_uid::get().unwrap_or_else(|_| {
            std::env::var("HOSTNAME")
                .or_else(|_| std::env::var("COMPUTERNAME"))
                .unwrap_or_else(|_| "unknown-machine".into())
        })
    }
    #[cfg(target_os = "android")]
    {
        std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "android-device".into())
    }
}

/// 从 `dir/node_secret.key` 加载节点密钥；不存在则新生成并持久化。
///
/// 文件内容为 32 原始字节（`SecretKey::to_bytes`）。读取到的字节数不为 32
/// 时视为损坏，重新生成覆盖，保证服务始终能启动。
///
/// v2.1 身份-机器绑定：key 旁存机器指纹文件。
///   - 指纹缺失（老版本升级）→ 补写指纹，key 照用；
///   - 指纹不匹配（key 是从别的机器克隆来的）→ **自动重生新身份**，
///     根治「两台电脑同一个 node_id 导致消息乱投」；
///   - 存在 `regen_identity` 标记（运行时检测到撞车）→ 同样强制重生。
pub fn load_or_create_secret(dir: &Path) -> Result<SecretKey> {
    let path = dir.join(SECRET_FILE);
    let machine_path = dir.join(MACHINE_FILE);
    let marker_path = dir.join(REGEN_MARKER);
    let my_machine = machine_fingerprint();

    let force_regen = marker_path.exists();
    if force_regen {
        let _ = std::fs::remove_file(&marker_path);
        tracing::warn!("[identity] 检测到身份重生标记（此前发现 node_id 撞车），强制生成新身份");
    }

    if !force_regen
        && let Ok(bytes) = std::fs::read(&path)
        && bytes.len() == 32
    {
        let stored_machine = std::fs::read_to_string(&machine_path).unwrap_or_default();
        if stored_machine.trim().is_empty() {
            // 老版本升级：首次补写指纹，key 照用
            let _ = std::fs::write(&machine_path, &my_machine);
            tracing::info!("[identity] 已为现有身份补写机器指纹绑定");
        } else if stored_machine.trim() != my_machine {
            // v2.1.1：不再自动换身份（上次 Phase A 自动换身份导致家庭跨网断连），
            // 仅报 warning 并交由用户手动点 ♻️ 重置。撞车检测仍在 discover.rs 运行。
            tracing::warn!(
                "[identity] ⚠️ 机器指纹不匹配（key 疑似整盘克隆自另一台机器），\
                 已安排发送通知。如需更换请点♻️重置。 stored={} current={}",
                stored_machine.trim(),
                my_machine
            );
            // 更新指纹为本机，避免每次启动重复警告
            let _ = std::fs::write(&machine_path, &my_machine);
            // 不 regen，直接返回现有密钥（clone key 仍能正常工作，仅身份撞车需手动处理）
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            return Ok(SecretKey::from_bytes(&arr));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        return Ok(SecretKey::from_bytes(&arr));
    }
    regen_secret(&path, &machine_path, &my_machine)
}

/// 生成新密钥并落地（同时写机器指纹绑定）。写失败不影响本次运行，仅告警。
fn regen_secret(path: &Path, machine_path: &Path, my_machine: &str) -> Result<SecretKey> {
    let secret = SecretKey::generate();
    if let Err(e) = std::fs::write(path, secret.to_bytes()) {
        tracing::warn!("节点密钥持久化失败（本次运行仍可用，重启后 NodeId 会变化）: {e}");
    } else {
        let _ = std::fs::write(machine_path, my_machine);
        // 私钥文件收紧权限为 0600（仅属主可读写），防止多用户机器上被他人读取冒充。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                tracing::warn!("收紧节点密钥文件权限失败（不影响运行）: {e}");
            }
        }
    }
    Ok(secret)
}

/// 网络侧撞车自愈入口：写重生标记，下次启动 `load_or_create_secret` 强制换新身份。
pub fn schedule_identity_regen(dir: &Path) {
    let _ = std::fs::write(dir.join(REGEN_MARKER), chrono::Utc::now().to_rfc3339());
}

/// Phase 2 消息协议处理器（ALPN `arlink-msg`）。
///
/// 与 TCP 版 `peer::handle_conn` 的 Message 分支行为一致：接受对端发起的双向流，
/// 读一帧 → 校验 Token 摘要 → 推 SSE `message` 事件 → 回 `Ack` → `finish`。
/// 帧协议 `message.rs::{read_frame, write_frame}` 泛型于 AsyncRead/AsyncWrite，
/// iroh 的 `RecvStream`/`SendStream` 实现这两个 trait，故零改复用。
#[derive(Debug, Clone)]
struct MsgHandler;

impl ProtocolHandler for MsgHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote = connection.remote_id();
        // AppState 尚未注入（极早期入站）时静默丢弃，避免 panic。
        let Some(state) = APP_STATE.get() else {
            tracing::warn!("[iroh:arlink-msg] AppState 未就绪，丢弃来自 {remote} 的入站连接");
            return Ok(());
        };

        // v2.3.2 / v2.5：来自被拒 node_id 的入站连接直接丢弃（不 accept_bi、不读帧）。
        if state.is_peer_denied(&remote.to_string()).await {
            tracing::warn!("[iroh:arlink-msg] 来自被拒设备 {remote} 的入站连接，丢弃");
            return Ok(());
        }

        // 接受对端发起的双向流（发送端 open_bi 与此配对）。
        let (mut send, mut recv) = connection.accept_bi().await?;

        // 读取一帧消息（anyhow 错误经 boxed 转 AcceptError::User）。
        // payload 仅 SpeedProbe 分支回显需要，其余帧类型忽略。
        let (env, payload) = read_frame(&mut recv)
            .await
            .map_err(|e| AcceptError::from_boxed(e.into()))?;

        // §2.4：逐帧校验 Token 摘要，不匹配直接拒绝（不回 Ack）。
        if env.token_hash != state.token_hash {
            tracing::warn!("[iroh:arlink-msg] 来自 {remote} 的消息 Token 不匹配，拒绝");
            return Ok(());
        }

        // 任何通过鉴权的入站帧都证明对端在线且 NodeId（remote_id 握手可信）有效，
        // 立即登记/刷新对端 —— 保证「收到消息即可立刻回信」。
        // Phase 5 冒烟踩坑：若仅 Hello 帧登记，B 收到 A 的 Message 后 peers 表
        // 仍为空，B 回信会报「无可用对端」，须等 A 下一轮 Hello 心跳才恢复。
        crate::discover::upsert_peer_online(state, &remote.to_string(), &env.from, true).await;

        match env.kind {
            MsgType::Hello | MsgType::Ping => {
                // v2.1.1 双路 PEX：消化对端 Hello 捎带的设备圈 + 本机地址簿捎回 Ack
                crate::discover::learn_pex(state, &env.extra).await;
                let mut ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                ack.node_id = Some(state.iroh.node_id().to_string());
                // PEX：本机地址簿捎给对端
                let remote_id = remote.to_string();
                ack.extra = Some(
                    serde_json::json!({"pex": crate::discover::pex_list(state, &remote_id).await}),
                );
                write_frame(&mut send, &ack, &[])
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
                send.finish()?;
            }
            MsgType::Message => {
                let text = env.text.clone().unwrap_or_default();
                tracing::info!(
                    "[iroh:arlink-msg] ✅ 收到消息 from={} (remote={}…): {text}",
                    env.from,
                    &remote.to_string()[..remote.to_string().len().min(8)]
                );
                state.emit(SseEvent::new(
                    "message",
                    json!({
                        "from": env.from,
                        "text": text,
                        "msg_id": env.msg_id,
                        "thumb": env.thumb.clone(),
                    }),
                ));
                // 落盘（务必在回 Ack 之前）。
                // `emit` 是 fire-and-forget 广播：没有活跃订阅者（UI 的 SSE 断开重连中、
                // 窗口被系统挂起、页面尚未建立 EventSource）时事件**直接丢弃**，
                // 而 Ack 照发 —— 对端显示「已送达」，本端却什么都没有。
                // 落盘后前端/AI 可经 /api/messages?since=N 增量补拉，消息不再依赖
                // 「恰好有人在线听」。（TCP 老路径 peer.rs 早已落盘，iroh 路径此前漏了，
                //  而实际传输全走 iroh —— 这就是文字消息间歇性丢失的根因。）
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
                write_frame(&mut send, &ack, &[])
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
                send.finish()?;
            }
            MsgType::GroupMessage => {
                let text = env.text.clone().unwrap_or_default();
                tracing::info!(
                    "[iroh:arlink-msg] ✅ 收到群聊消息 from={} (remote={}…): {text}",
                    env.from,
                    &remote.to_string()[..remote.to_string().len().min(8)]
                );
                state.emit(SseEvent::new(
                    "group_message",
                    json!({
                        "from": env.from,
                        "text": text,
                        "msg_id": env.msg_id,
                        "thumb": env.thumb.clone(),
                    }),
                ));
                // 群聊文本同样落盘（kind="text"），理由同上。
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
                write_frame(&mut send, &ack, &[])
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
                send.finish()?;
            }
            MsgType::Snapshot => {
                // Phase 6：快照同步走 iroh（与 TCP 版 handle_conn 的 Snapshot 分支一致）。
                tracing::info!("[iroh:arlink-msg] 收到快照 from={}", env.from);
                state.emit(SseEvent::new(
                    "snapshot",
                    env.extra.clone().unwrap_or(json!({})),
                ));
                let ack =
                    Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
                write_frame(&mut send, &ack, &[])
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
                send.finish()?;
            }
            MsgType::SpeedProbe => {
                // Phase 6：测速回显走 iroh —— 原样把 payload 送回，供发送端测 RTT/吞吐。
                let mut echo = Envelope::control(
                    MsgType::SpeedEcho,
                    &state.device,
                    &env.from,
                    &state.token_hash,
                );
                echo.msg_id = env.msg_id.clone();
                write_frame(&mut send, &echo, &payload)
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
                send.finish()?;
            }
            other => {
                tracing::debug!("[iroh:arlink-msg] 暂不处理的帧类型: {other:?}");
            }
        }

        // 等待对端关闭，确保 Ack 完整送达后再结束（drop connection）。
        // 加 5s 超时保护：万一发送端异常未关闭（如旧版/bug 对端），不永久挂起本任务。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), connection.closed()).await;
        Ok(())
    }
}

/// Phase 3 文件协议处理器（ALPN `arlink-file`）。
///
/// 与 TCP 版 `peer::handle_conn` 的文件相关分支行为一致：
///   - `Probe`（§2.7 去重探询）→ 查本机去重表回 `Have` / `Need`；
///   - `ProbeResume`（§2.6 断点续传询问）/ `File`（首片）→ 交
///     `peer::recv_file_stream`，复用同一套分片落盘 / BLAKE3 校验 / 合并 /
///     收件箱索引 / SSE 进度逻辑（白皮书 §3.3「复用 resume/dedup」）。
///
/// iroh 的 `open_bi` 返回**分离**的 `SendStream`/`RecvStream`，而
/// `recv_file_stream` 面向单一「可读可写」流（读写交织）。此处用
/// `tokio::io::join` 把二者合成一个 AsyncRead+AsyncWrite 对象，令泛型逻辑零改复用。
#[derive(Debug, Clone)]
struct FileHandler;

impl ProtocolHandler for FileHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote = connection.remote_id();
        let Some(state) = APP_STATE.get() else {
            tracing::warn!("[iroh:arlink-file] AppState 未就绪，丢弃来自 {remote} 的入站连接");
            return Ok(());
        };

        // v2.3.2 / v2.5：来自被拒 node_id 的入站连接直接丢弃，分片不落盘。
        if state.is_peer_denied(&remote.to_string()).await {
            tracing::warn!("[iroh:arlink-file] 来自被拒设备 {remote} 的入站连接，丢弃");
            return Ok(());
        }

        // 接受对端发起的双向流，并合成单一双工对象。
        let (send, recv) = connection.accept_bi().await?;
        let mut duplex = tokio::io::join(recv, send);

        // 读首帧（anyhow 错误经 boxed 转 AcceptError::User）。
        let (env, payload) = read_frame(&mut duplex)
            .await
            .map_err(|e| AcceptError::from_boxed(e.into()))?;

        // §2.4：逐帧校验 Token 摘要，不匹配直接拒绝。
        if env.token_hash != state.token_hash {
            tracing::warn!("[iroh:arlink-file] 来自 {remote} 的文件帧 Token 不匹配，拒绝");
            return Ok(());
        }

        // 过鉴权即登记发送方（与 MsgHandler 同理：收到文件即可立刻回发）。
        crate::discover::upsert_peer_online(state, &remote.to_string(), &env.from, true).await;

        match env.kind {
            MsgType::Probe => {
                // §2.7 去重探询：查本机去重表，回 Have/Need。
                let hash = env.blake3.clone().unwrap_or_default();
                let have = state.dedup.read().await.contains(&hash);
                let reply_kind = if have { MsgType::Have } else { MsgType::Need };
                let reply =
                    Envelope::control(reply_kind, &state.device, &env.from, &state.token_hash);
                write_frame(&mut duplex, &reply, &[])
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
            }
            MsgType::ProbeResume | MsgType::File => {
                // v2.2: 多流文件接收（兼容并行和串行传输）
                crate::peer::recv_file_iroh(state, &connection, &mut duplex, env, payload)
                    .await
                    .map_err(|e| AcceptError::from_boxed(e.into()))?;
            }
            other => {
                tracing::debug!("[iroh:arlink-file] 暂不处理的帧类型: {other:?}");
            }
        }

        // 优雅关闭发送半流，确保回帧（Need/Ack/Nack）完整送达后再结束。
        let (_recv, mut send) = duplex.into_inner();
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

/// Phase 7 AI 双向双工协议处理器（ALPN `arlink-ai`，白皮书 §7.1）。
///
/// **双工语义**：`accept_bi` 得到分离的 `RecvStream`/`SendStream`——
/// 本 handler 在**同一条流上循环读帧**（对端可连发 N 条 Ai 帧），
/// 每读到一帧立即推 SSE `ai_message` + 在发送半流回一帧 Ack 式回执；
/// 因收/发是两条独立半流（QUIC 双向流本质是两条单向流），
/// 读与写互不阻塞——对端「一边发一边收」时两方向可同时进行（P0 双工）。
///
/// 帧协议复用 `message.rs`（`MsgType::Ai`，JSON 载荷在 `extra`），
/// Token 逐帧校验（§2.4），与 msg/file 通道同一安全模型。
#[derive(Debug, Clone)]
struct AiHandler;

impl ProtocolHandler for AiHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote = connection.remote_id();
        let Some(state) = APP_STATE.get() else {
            tracing::warn!("[iroh:arlink-ai] AppState 未就绪，丢弃来自 {remote} 的入站连接");
            return Ok(());
        };

        // v2.3.2 / v2.5：来自被拒 node_id 的入站 AI 帧直接丢弃。
        if state.is_peer_denied(&remote.to_string()).await {
            tracing::warn!("[iroh:arlink-ai] 来自被拒设备 {remote} 的入站连接，丢弃");
            return Ok(());
        }

        let (mut send, mut recv) = connection.accept_bi().await?;

        // 长驻循环：一条流可承载多帧（对端持续发，本端持续回执）。
        // 对端 finish 半流 / 断开时 read_frame 返回 Err → 正常结束。
        let mut served = 0u64;
        loop {
            let (env, _payload) = match read_frame(&mut recv).await {
                Ok(v) => v,
                Err(_) => break, // 对端读尽 / finish / 断开
            };
            if env.token_hash != state.token_hash {
                tracing::warn!("[iroh:arlink-ai] 来自 {remote} 的 AI 帧 Token 不匹配，断开");
                break;
            }
            if env.kind != MsgType::Ai {
                tracing::debug!("[iroh:arlink-ai] 忽略非 Ai 帧: {:?}", env.kind);
                continue;
            }
            // 过鉴权即登记发送方（首帧时机；与 msg/file 通道同一在线判定语义）。
            if served == 0 {
                crate::discover::upsert_peer_online(state, &remote.to_string(), &env.from, true)
                    .await;
            }
            let data = env.extra.clone().unwrap_or(json!({}));
            tracing::info!("[iroh:arlink-ai] 收到 AI 帧 from={} #{}", env.from, served);
            // 推 SSE：本机 AI 消费者（Python 脚本等）经 /events 订阅 ai_message。
            state.emit(SseEvent::new(
                "ai_message",
                json!({"from": env.from, "data": data, "msg_id": env.msg_id}),
            ));
            // ARLink Agent Link：AI JSON 帧落盘，供 AI 经 `agent recv` 增量轮询
            state
                .push_agent_log(LogEntry {
                    msg_id: env.msg_id.clone(),
                    from_device: env.from.clone(),
                    to_device: state.device.clone(),
                    ts: chrono::Utc::now().timestamp(),
                    kind: "ai".to_string(),
                    reply_to: None,
                    body: serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string()),
                    thumb: None,
                    cursor: 0,
                })
                .await;
            // 回执帧（Ack 语义，带原 msg_id）；写发送半流，不阻塞后续读。
            let mut ack =
                Envelope::control(MsgType::Ack, &state.device, &env.from, &state.token_hash);
            ack.msg_id = env.msg_id.clone();
            if write_frame(&mut send, &ack, &[]).await.is_err() {
                break; // 对端已关读侧
            }
            served += 1;
        }
        let _ = send.finish();
        connection.closed().await;
        tracing::debug!("[iroh:arlink-ai] 会话结束 remote={remote} served={served}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_roundtrip_bytes() {
        // to_bytes → from_bytes 应还原出同一公钥。
        let a = SecretKey::generate();
        let bytes = a.to_bytes();
        let b = SecretKey::from_bytes(&bytes);
        assert_eq!(a.public(), b.public());
    }

    #[test]
    fn load_or_create_persists_and_is_stable() {
        let dir = std::env::temp_dir().join(format!("arlink_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 首次：生成并落地。
        let first = load_or_create_secret(&dir).unwrap();
        assert!(dir.join(SECRET_FILE).exists());

        // 再次加载：应得到同一密钥（NodeId 稳定）。
        let second = load_or_create_secret(&dir).unwrap();
        assert_eq!(first.public(), second.public());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_secret_regenerates() {
        let dir = std::env::temp_dir().join(format!("arlink_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 写入损坏内容（长度非 32）。
        std::fs::write(dir.join(SECRET_FILE), b"broken").unwrap();
        // 不应报错，应重新生成合法密钥。
        let secret = load_or_create_secret(&dir).unwrap();
        assert_eq!(secret.to_bytes().len(), 32);
        // 覆盖后文件长度应为 32。
        assert_eq!(std::fs::read(dir.join(SECRET_FILE)).unwrap().len(), 32);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
