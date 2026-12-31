//! 全局共享状态与公共数据结构。
//!
//! `AppState` 被 api / peer / watcher / discover / sse 等模块共享（`Arc<AppState>`）。

use crate::netprobe::SpeedWindow;
use crate::path_util::ArDirs;
use crate::pipe::Pipes;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{RwLock, broadcast};
use tokio_util::sync::CancellationToken;

/// SSE 广播通道容量（§2.9）。
pub const SSE_CAPACITY: usize = 256;

/// 一个已发现 / 已连接的对等设备。
#[derive(Debug, Clone, Serialize)]
pub struct PeerInfo {
    /// 设备标识（"win"/"mac"）。
    pub device: String,
    /// 主机名。
    pub hostname: String,
    /// IP 地址。
    pub ip: IpAddr,
    /// 对端 TCP 端口。
    pub tcp_port: u16,
    /// 对端 HTTP API 端口。
    pub api_port: u16,
    /// 对端 iroh NodeId（hex，v2.0 起）：跨网寻址唯一标识；
    /// 经 mDNS TXT / Hello 握手获得，为空表示尚未获知（暂不可经 iroh 发送）。
    #[serde(default)]
    pub node_id: String,
    /// 对端配对码（如 WIN-K7F2）。经 mDNS 广播获得，供 UI 配对。
    #[serde(default)]
    pub pairing_code: String,
    /// 对端 Token 摘要（hex）。
    pub token_hash: String,
    /// Token 是否与本机匹配。
    pub token_ok: bool,
    /// 是否在线。
    pub online: bool,
    /// 最近一次广播/心跳的 Unix 秒。
    pub last_seen: i64,
}

impl PeerInfo {
    /// 稳定唯一键（v2.0 起以 NodeId 为主键）。
    ///
    /// - `node_id` 非空 → 返回 NodeId：跨网对端无有效 IP，只有 NodeId 全局唯一，
    ///   避免多个跨网对端塌缩到 `0.0.0.0:0` 造成 HashMap 键冲突 / 路由错乱。
    /// - `node_id` 为空（尚未握手的纯 mDNS 邻居）→ 回退 `ip:tcp_port`。
    pub fn key(&self) -> String {
        if !self.node_id.is_empty() {
            self.node_id.clone()
        } else {
            format!("{}:{}", self.ip, self.tcp_port)
        }
    }
}

/// 收件箱条目。
#[derive(Debug, Clone, Serialize)]
pub struct InboxEntry {
    /// 传输 msg_id。
    pub msg_id: String,
    /// 文件名（清洗后）。
    pub filename: String,
    /// 字节数。
    pub size: u64,
    /// 来源设备。
    pub from: String,
    /// MIME。
    pub mime: String,
    /// BLAKE3 哈希（hex）。
    pub blake3: String,
    /// 接收完成 Unix 秒。
    pub received_at: i64,
    /// 落地绝对路径。
    pub path: String,
    /// 增量查询游标（自动递增，monotonic）。
    pub cursor: u64,
}

/// AI 互通日志条目（ARLink Agent Link，v2.3 起）。
///
/// 文本 / AI 帧接收后落盘到 `~/.arlink/agent-log.jsonl`，供 AI 经
/// `agent recv` 增量轮询——根治 v2.2 及之前「文本只推 SSE 不落盘、
/// 非 SSE 客户端收不到」的缺陷（2026-08 跨机对话踩坑）。
#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    /// 传输 msg_id（文本帧取自 Message，AI 帧取自 Ai 信封）。
    pub msg_id: String,
    /// 来源设备标识（如 "win"）。
    pub from_device: String,
    /// 目标设备标识（本机，如 "mac"）。
    pub to_device: String,
    /// 接收 Unix 秒。
    pub ts: i64,
    /// 类型：`"text"`（纯文本）/ `"ai"`（AI JSON 信封）/ `"read"`（已读回执）。
    pub kind: String,
    /// 关联的原消息 id（已读回执用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// 消息体（文本原文或 AI 信封 JSON 字符串）。
    pub body: String,
    /// 图片消息缩略图（WebP data URL），供轮询补拉时还原图片气泡（v2.5.6）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /// 增量查询游标（自动递增，monotonic）。
    pub cursor: u64,
}

/// SSE 事件（`event: data`）。
#[derive(Debug, Clone, Serialize)]
pub struct SseEvent {
    /// 事件名：progress/new_file/peer/queue/network/catchup。
    pub event: String,
    /// 事件数据（任意 JSON）。
    pub data: serde_json::Value,
}

impl SseEvent {
    /// 构造事件。
    pub fn new(event: &str, data: serde_json::Value) -> Self {
        SseEvent {
            event: event.to_string(),
            data,
        }
    }
}

/// 全局应用状态。
pub struct AppState {
    /// Token 明文。
    pub token: String,
    /// Token 的 BLAKE3 摘要（hex），全链路只传摘要。
    pub token_hash: String,
    /// 本机设备标识。
    pub device: String,
    /// 本机主机名。
    pub hostname: String,
    /// 工作目录集合。
    pub dirs: ArDirs,
    /// 本机 TCP 端口。
    pub tcp_port: u16,
    /// 本机 HTTP API 端口。
    pub api_port: u16,
    /// 测速滑动窗口。
    pub speed: Arc<RwLock<SpeedWindow>>,
    /// 流量管道。
    pub pipes: Pipes,
    /// 已知对等设备（key -> info）。
    pub peers: RwLock<HashMap<String, PeerInfo>>,
    /// 设备黑名单（node_id -> 设备名，v2.3 起）：单向拉黑的对端，发现层直接忽略、不再连接。
    /// 持久化到 `~/.arlink/blocked.json`。
    pub blocked: RwLock<HashMap<String, String>>,
    /// v2.5「我的设备」白名单（node_id -> 设备名）：配合 `allowlist_only` 使用。
    /// 持久化到 `~/.arlink/allowlist.json`。
    pub allowlist: RwLock<HashMap<String, String>>,
    /// v2.5：是否启用「🔒 只连我的设备」（开启后仅白名单内设备可发现/连接/收发）。
    pub allowlist_only: RwLock<bool>,
    /// 收件箱索引（bounded，上限 1000 条）。
    pub inbox_index: RwLock<VecDeque<InboxEntry>>,
    /// 收件箱自动递增游标。
    pub inbox_cursor: AtomicU64,
    /// AI 互通日志索引（bounded，上限 1000 条）。
    pub agent_log: RwLock<VecDeque<LogEntry>>,
    /// AI 互通日志自动递增游标。
    pub agent_cursor: AtomicU64,
    /// 全局关闭信号。
    pub shutdown: CancellationToken,
    /// SSE 广播发送端。
    pub sse: broadcast::Sender<SseEvent>,
    /// 去重表（Phase 3 装配）。
    pub dedup: RwLock<crate::dedup::DedupTable>,
    /// iroh 加密 P2P 端点（v2.0 网络层，Phase 1 起持有）。
    /// 各 transport（msg/file/ai）后续 phase 经 `iroh.connect(..)` 复用同一端点。
    pub iroh: Arc<crate::iroh_node::IrohNode>,
    /// 4 位配对码（从 NodeId 派生，开机不变）。
    pub pairing_code: String,
    /// 本机局域网 IP。
    pub local_ip: String,
    /// v2.2: 定时消息调度器。
    pub scheduler: Arc<crate::scheduler::Scheduler>,
    /// 上次成功发送的对端 key（pk 格式：NodeId 或 ip:port），供 WebUI
    /// 「发给上次设备」一键直达（Phase 3 · 智能后台）。
    pub last_peer: RwLock<Option<String>>,
    /// v2.5：已取消的传输 msg_id 集合（发送循环 / 调度器检查，立即停止发流）。
    pub cancelled: RwLock<std::collections::HashSet<String>>,
    /// v2.5：浏览器上传临时文件路径（msg_id -> 文件），取消时清理，避免残留占盘。
    pub pending_uploads: RwLock<std::collections::HashMap<String, PathBuf>>,
    /// v2.5.1：离线信箱取件去重（ticket_id），防止连点导致并发写同一临时文件。
    pub box_downloading: RwLock<std::collections::HashSet<String>>,
}

impl AppState {
    /// 标记某传输已取消并广播 SSE。
    pub async fn cancel_transfer(&self, msg_id: &str) {
        if msg_id.is_empty() {
            return;
        }
        {
            let mut set = self.cancelled.write().await;
            // 长跑防内存无限增长：超过 2000 条时保留最近一半
            if set.len() > 2000 {
                let drain: Vec<String> = set.iter().take(1000).cloned().collect();
                for k in drain {
                    set.remove(&k);
                }
            }
            set.insert(msg_id.to_string());
        }
        if let Some(path) = self.pending_uploads.write().await.remove(msg_id) {
            let _ = tokio::fs::remove_file(&path).await;
            // 顺手删掉空上传子目录，避免取消后残留空壳
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::remove_dir(parent).await;
            }
        }
        self.emit(SseEvent::new(
            "cancelled",
            serde_json::json!({"msg_id": msg_id}),
        ));
    }

    /// 该传输是否已被用户取消。
    pub async fn is_cancelled(&self, msg_id: &str) -> bool {
        self.cancelled.read().await.contains(msg_id)
    }

    /// 统一准入判定：被拉黑，或开启了「只连我的设备」且不在白名单中 → 拒绝。
    /// 空 node_id 不判定（身份未知时由上层按 IP 反查后再判定）。
    pub async fn is_peer_denied(&self, node_id: &str) -> bool {
        if node_id.is_empty() {
            return false;
        }
        if self.blocked.read().await.contains_key(node_id) {
            return true;
        }
        if *self.allowlist_only.read().await && !self.allowlist.read().await.contains_key(node_id) {
            return true;
        }
        false
    }
}

/// 纯函数：从 AI 互通日志中筛选 `cursor > since` 的条目（增量轮询临界点）。
///
/// 单独抽出便于单测，避免依赖完整 `AppState`（含 iroh 端点等重型字段）。
/// 与收件箱 `query_inbox` 同构：`cursor` 从 1 起（`push` 用 `fetch_add(1)+1`），
/// 因此 `since=0` 必返回全部（含首条 cursor=1），修复 off-by-one 类缺陷。
pub fn filter_agent_log_since(
    log: &std::collections::VecDeque<LogEntry>,
    since: u64,
) -> Vec<LogEntry> {
    log.iter().filter(|e| e.cursor > since).cloned().collect()
}

impl AppState {
    /// 计算 token 的 BLAKE3 摘要 hex。
    pub fn hash_token(token: &str) -> String {
        blake3::hash(token.as_bytes()).to_hex().to_string()
    }

    /// 非阻塞广播一个 SSE 事件（§2.9：try_send 语义，无订阅者时忽略）。
    pub fn emit(&self, event: SseEvent) {
        let _ = self.sse.send(event);
    }

    /// 推一条收件箱条目（自动分配 cursor，超 1000 条移除最旧）。
    ///
    /// cursor 从 1 起：`fetch_add(1)` 返回旧值，+1 后首条 = 1。
    /// 这样 `query_inbox(since=0)` 能取到首条（修复 off-by-one：
    /// 旧实现首条 cursor=0，`cursor > 0` 永远筛不到，收件箱恒空）。
    pub async fn push_inbox(&self, mut entry: InboxEntry) {
        entry.cursor = self.inbox_cursor.fetch_add(1, Ordering::Relaxed) + 1;
        let mut idx = self.inbox_index.write().await;
        idx.push_back(entry);
        if idx.len() > 1000 {
            idx.pop_front();
        }
    }

    /// 增量查询收件箱（返回 cursor > since 的条目）。
    pub async fn query_inbox(&self, since: u64) -> Vec<InboxEntry> {
        let idx = self.inbox_index.read().await;
        idx.iter().filter(|e| e.cursor > since).cloned().collect()
    }

    /// 推一条 AI 互通日志（自动分配 cursor，超 1000 条移除最旧）。
    ///
    /// 同时 append 到 `~/.arlink/agent-log.jsonl`（每行一条 JSON，原子写），
    /// 进程重启后仍可被 `agent recv` 取到。
    pub async fn push_agent_log(&self, mut entry: LogEntry) {
        entry.cursor = self.agent_cursor.fetch_add(1, Ordering::Relaxed) + 1;
        let mut log = self.agent_log.write().await;
        log.push_back(entry.clone());
        if log.len() > 1000 {
            log.pop_front();
        }
        drop(log);
        // 落盘：append 到 ~/.arlink/agent-log.jsonl（原子写，逐行 JSON）
        let path = self.dirs.root.join("agent-log.jsonl");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            && let Ok(json) = serde_json::to_string(&entry)
        {
            let _ = writeln!(f, "{}", json);
        }
    }

    /// 增量查询 AI 互通日志（返回 cursor > since 的条目）。
    pub async fn query_agent_log(&self, since: u64) -> Vec<LogEntry> {
        let log = self.agent_log.read().await;
        filter_agent_log_since(&log, since)
    }

    /// 选择发送目标对端。
    ///
    /// 匹配优先级（v2.0 起以 key() 为主，key() 可能是 NodeId 或 `ip:port`）：
    /// 1. `to` 为空 → 取首个在线且 token_ok 的对端；
    /// 2. 先按 `key()` 精确匹配（NodeId 或 `ip:port`，设备名重复时也能正确路由）；
    /// 3. 再回退按设备名匹配（旧版 UI / 命令行 `--to mac` 兼容）。
    pub async fn resolve_target(&self, to: &str) -> Option<PeerInfo> {
        let peers = self.peers.read().await;
        let blocked = self.blocked.read().await;
        pick_target(&peers, &blocked, to)
    }

    /// 当前是否为低速网络（< 10 MB/s，§2.3 强制压缩）。
    pub async fn is_slow_link(&self) -> bool {
        self.speed.read().await.force_compress()
    }

    /// 记录上次成功发送的对端 key（pk 格式，与 WebUI `pk(p)` 一致）。
    pub async fn record_last_peer(&self, key: &str) {
        if key.is_empty() {
            return;
        }
        *self.last_peer.write().await = Some(key.to_string());
    }

    /// 读取上次发送对端 key（无则 None）。
    pub async fn get_last_peer(&self) -> Option<String> {
        self.last_peer.read().await.clone()
    }
}

/// 从 peers 表中挑选发送目标（`resolve_target` 的纯函数内核，便于单测）。
///
/// v2.0 可拨号语义：NodeId 已知的对端**即使被心跳标记为离线**也视为可拨号——
/// iroh 仅凭 NodeId 即可跨网重连，真离线由 connect 超时判定。否则心跳瞬时
/// 抖动（公共中继拥塞等）会让发送硬失败（Phase 5 冒烟实测踩坑）。
/// 优先级：在线者优先；同为可拨号时按 key() 精确匹配 > 设备名匹配。
fn pick_target(
    peers: &HashMap<String, PeerInfo>,
    blocked: &HashMap<String, String>,
    to: &str,
) -> Option<PeerInfo> {
    // v2.3.2 彻底拉黑：任何被拉黑的 node_id 一律不作为发送目标（出站全堵）。
    let not_blocked = |p: &PeerInfo| p.node_id.is_empty() || !blocked.contains_key(&p.node_id);
    let dialable =
        |p: &&PeerInfo| p.token_ok && not_blocked(p) && (p.online || !p.node_id.is_empty());
    if to.is_empty() {
        return peers
            .values()
            .find(|p| p.online && p.token_ok && not_blocked(p))
            .or_else(|| peers.values().find(dialable))
            .cloned();
    }
    peers
        .values()
        .find(|p| p.key() == to && p.online && p.token_ok && not_blocked(p))
        .or_else(|| peers.values().find(|p| p.key() == to && dialable(p)))
        .or_else(|| {
            peers
                .values()
                .find(|p| p.device == to && p.online && p.token_ok && not_blocked(p))
        })
        .or_else(|| peers.values().find(|p| p.device == to && dialable(p)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn peer(ip: &str, tcp_port: u16, node_id: &str) -> PeerInfo {
        PeerInfo {
            device: "peer".into(),
            hostname: String::new(),
            ip: ip.parse::<Ipv4Addr>().map(IpAddr::V4).unwrap(),
            tcp_port,
            api_port: 0,
            node_id: node_id.into(),
            pairing_code: String::new(),
            token_hash: String::new(),
            token_ok: true,
            online: true,
            last_seen: 0,
        }
    }

    #[test]
    fn key_prefers_node_id_when_present() {
        // NodeId 非空 → 主键为 NodeId（跨网对端唯一）。
        let p = peer("192.168.1.9", 5000, "abcd1234");
        assert_eq!(p.key(), "abcd1234");
    }

    #[test]
    fn key_falls_back_to_ip_port_when_no_node_id() {
        // 尚未握手的纯 mDNS 邻居（NodeId 为空）→ 回退 ip:tcp_port。
        let p = peer("192.168.1.9", 5000, "");
        assert_eq!(p.key(), "192.168.1.9:5000");
    }

    #[test]
    fn pick_target_allows_offline_peer_with_node_id() {
        // Phase 5 冒烟回归：心跳瞬时把对端标离线，但 NodeId 已知 → 仍可拨号，
        // 发送不应硬失败（真离线由 iroh connect 超时判定）。
        let mut peers = HashMap::new();
        let mut p = peer("0.0.0.0", 0, "node_xyz");
        p.device = "winB".into();
        p.online = false; // 心跳标离线
        peers.insert(p.key(), p);
        // 按设备名 / 按 NodeId / 空 to 三种寻址均应命中
        let empty_blocked = HashMap::new();
        assert!(pick_target(&peers, &empty_blocked, "winB").is_some());
        assert!(pick_target(&peers, &empty_blocked, "node_xyz").is_some());
        assert!(pick_target(&peers, &empty_blocked, "").is_some());
    }

    #[test]
    fn pick_target_rejects_offline_peer_without_node_id() {
        // 反例：无 NodeId 的纯 LAN 对端离线后不可拨号（无跨网重连手段）。
        let mut peers = HashMap::new();
        let mut p = peer("192.168.1.9", 5000, "");
        p.device = "lanOnly".into();
        p.online = false;
        peers.insert(p.key(), p);
        let empty_blocked = HashMap::new();
        assert!(pick_target(&peers, &empty_blocked, "lanOnly").is_none());
        assert!(pick_target(&peers, &empty_blocked, "").is_none());
    }

    #[test]
    fn pick_target_prefers_online_peer() {
        // 在线对端优先于「离线但可拨号」的对端。
        let mut peers = HashMap::new();
        let mut off = peer("0.0.0.0", 0, "node_off");
        off.device = "same".into();
        off.online = false;
        let mut on = peer("0.0.0.0", 0, "node_on");
        on.device = "same".into();
        peers.insert(off.key(), off);
        peers.insert(on.key(), on);
        let empty_blocked = HashMap::new();
        let got = pick_target(&peers, &empty_blocked, "same").expect("应命中");
        assert_eq!(got.node_id, "node_on");
    }

    #[test]
    fn two_crossnet_peers_no_ip_do_not_collide() {
        // 关键回归：两个跨网对端都无有效 IP（0.0.0.0:0），
        // 若仍按 ip:port 建键会塌缩冲突；以 NodeId 主键则各自唯一。
        let a = peer("0.0.0.0", 0, "node_aaaa");
        let b = peer("0.0.0.0", 0, "node_bbbb");
        assert_ne!(a.key(), b.key());
    }

    // ── Agent Link 落盘日志增量轮询临界点（Phase 5.1）──
    fn log_entry(cursor: u64) -> LogEntry {
        LogEntry {
            msg_id: format!("m{cursor}"),
            from_device: "win".into(),
            to_device: "mac".into(),
            ts: 0,
            kind: "text".into(),
            reply_to: None,
            body: format!("body{cursor}"),
            thumb: None,
            cursor,
        }
    }

    #[test]
    fn agent_log_since_zero_returns_all() {
        // 首条 cursor=1，since=0 必须全返回（off-by-one 回归：旧实现 cursor 从 0 起会漏首条）。
        let mut log = std::collections::VecDeque::new();
        for c in 1..=3 {
            log.push_back(log_entry(c));
        }
        let got = filter_agent_log_since(&log, 0);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].cursor, 1);
        assert_eq!(got[2].cursor, 3);
    }

    #[test]
    fn agent_log_since_excludes_prior() {
        // since=N 只返回 cursor > N 的条目。
        let mut log = std::collections::VecDeque::new();
        for c in 1..=5 {
            log.push_back(log_entry(c));
        }
        assert_eq!(filter_agent_log_since(&log, 1).len(), 4); // 2,3,4,5
        assert_eq!(filter_agent_log_since(&log, 3).len(), 2); // 4,5
        assert_eq!(filter_agent_log_since(&log, 5).len(), 0); // 边界：等于最大 cursor → 空
        assert_eq!(filter_agent_log_since(&log, 99).len(), 0); // 远超 → 空
    }

    #[test]
    fn agent_log_since_between_cursors() {
        // since 落在两条记录之间，精确返回其后部分。
        let mut log = std::collections::VecDeque::new();
        for c in [1u64, 2, 4, 7] {
            log.push_back(log_entry(c));
        }
        let got = filter_agent_log_since(&log, 3);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cursor, 4);
        assert_eq!(got[1].cursor, 7);
    }
}
