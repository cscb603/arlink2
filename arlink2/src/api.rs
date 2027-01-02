//! HTTP 全量 API（§5），供 AI 自动调用 + WebUI 使用。仅 `webui` feature 下编译。
//!
//! Token 鉴权（§2.4 step4）：除 `/api/health` 与 WebUI 静态资源外，`/api/*` 与
//! `/events` 均需携带 Token——请求头 `X-Arlink-Token` 或查询参数 `?token=`。

use crate::state::{AppState, SseEvent};
use axum::extract::Path as AxumPath;
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use futures_core::Stream;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

/// 构建 API 路由（不含 WebUI 静态与 SSE，那些在 webui/sse 模块合并）。
pub fn api_router(state: Arc<AppState>) -> Router {
    let router = Router::new()
        .route("/api/health", get(health))
        .route("/api/capabilities", get(capabilities))
        .route("/api/peers", get(peers))
        .route("/api/inbox", get(inbox))
        .route("/api/send", post(send))
        .route("/api/upload", post(upload))
        .route("/api/cancel", post(cancel_transfer))
        .route("/api/message", post(message))
        .route("/api/broadcast", post(broadcast))
        .route("/api/schedule", get(list_schedule).post(add_schedule))
        .route("/api/schedule/:id", delete(delete_schedule))
        .route("/api/ai/send", post(ai_send))
        .route("/api/network/speed", get(network_speed))
        .route("/api/snapshot", get(snapshot))
        .route("/api/snapshot/push", post(snapshot_push))
        .route("/api/connect", post(connect))
        .route("/api/token", get(token_info))
        .route("/api/reconnect", post(reconnect))
        .route("/api/scan", post(scan_lan_handler))
        .route("/api/cleanup", post(cleanup))
        .route("/api/reset", post(reset))
        .route("/api/settings", get(settings_info))
        .route("/api/settings/inbox", post(settings_inbox))
        .route("/api/update/check", get(update_check))
        .route("/api/update/install", post(update_install))
        .route("/api/group/info", get(group_info))
        .route("/api/group/join", post(group_join))
        .route("/api/group/leave", post(group_leave))
        .route("/api/blocked", get(blocked_list))
        .route("/api/peer/block", post(peer_block))
        .route("/api/peer/unblock", post(peer_unblock))
        .route("/api/allowlist", get(allowlist_get))
        .route("/api/allowlist/toggle", post(allowlist_toggle))
        .route("/api/allowlist/add", post(allowlist_add))
        .route("/api/allowlist/remove", post(allowlist_remove))
        .route("/api/allowlist/clear", post(allowlist_clear))
        .route("/api/box/config", get(box_config_get).post(box_config_post))
        .route("/api/box/tickets", get(box_tickets))
        .route("/api/box/deposit", post(box_deposit))
        .route("/api/box/upload", post(box_upload))
        .route("/api/box/download/:id", get(box_download))
        .route("/api/box/ticket/:id", delete(box_delete))
        .route("/api/aliases", get(get_aliases).post(set_aliases))
        .route("/api/reveal", post(reveal))
        .route("/api/inbox/file/:msg_id", get(inbox_file))
        .route("/api/last_peer", get(last_peer_handler))
        // 文字消息增量补拉：SSE 断线窗口期的兜底（见 messages_since）
        .route("/api/messages", get(messages_since))
        // AI 通信层：增量收件箱查询
        .route("/api/ai/inbox", get(ai_inbox))
        // v2.5.11：接收端「📋 复制到剪贴板」+ 一键自检（AI 与 WebUI 共用）
        .route("/api/clipboard", post(clipboard_copy))
        .route("/api/selftest", get(selftest_handler))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            token_guard,
        ));

    // SSE 事件推送（Phase 4）
    let router = router.route("/events", get(crate::sse::sse_handler));

    // WebUI 首页（Token 豁免，由中间件处理）
    let router = router
        .route("/", get(crate::webui::index_handler))
        .route("/index.html", get(crate::webui::index_handler));

    router.with_state(state)
}

/// Token 鉴权中间件。
async fn token_guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    // 豁免：健康检查与 WebUI 首页
    if path == "/api/health" || path == "/" || path == "/index.html" {
        return next.run(req).await;
    }
    // 关闭中：拒绝新请求（§2.8）
    if state.shutdown.is_cancelled() {
        return (StatusCode::SERVICE_UNAVAILABLE, "服务正在关闭").into_response();
    }
    let header_token = req
        .headers()
        .get("x-arlink-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let query_token = req.uri().query().and_then(|q| url_query_get(q, "token"));
    let provided = header_token.or(query_token);
    if provided.as_deref() == Some(state.token.as_str()) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "Token 鉴权失败").into_response()
    }
}

/// 极简 query 解析（避免额外依赖）。
fn url_query_get(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next() == Some(key) {
            return it.next().map(percent_decode);
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 上次成功发送的对端 key（pk 格式），供 WebUI「发给上次设备」一键直达。
async fn last_peer_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let lp = state.get_last_peer().await;
    Json(json!({ "last_peer": lp })).into_response()
}

/// 文字消息增量补拉：`GET /api/messages?since=N`
///
/// **为什么需要**：`state.emit` 的 SSE 是 fire-and-forget 广播，事件只投递给
/// **当下正在订阅**的接收者；UI 的 EventSource 处于断开/重连窗口、或页面刚加载
/// 尚未订阅时，期间到达的消息会被静默丢弃，而对端早已收到 Ack 显示「已送达」。
/// 文件侧本就有 `/api/ai/inbox` 轮询兜底（所以文件只要真落盘就不会丢），
/// 文字侧此前没有任何兜底 —— 这就是「间歇性收不到文字」的直接原因。
///
/// 前端在 SSE 之外并行轮询本接口，按 `msg_id` 去重，SSE 负责「快」，
/// 轮询负责「不丢」。
async fn messages_since(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let since = q
        .get("since")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let all = state.query_agent_log(since).await;
    // 只回文本类（AI JSON 帧由 /api/ai/agent 系列消费，不进聊天气泡）
    let messages: Vec<_> = all.into_iter().filter(|e| e.kind == "text").collect();
    let latest = state
        .agent_cursor
        .load(std::sync::atomic::Ordering::Relaxed);
    Json(json!({"messages": messages, "latest_cursor": latest}))
}

async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let status = if state.shutdown.is_cancelled() {
        "shutting_down"
    } else {
        "ok"
    };
    Json(json!({
        "status": status,
        "device": state.device,
        "hostname": state.hostname,
        "tcp_port": state.tcp_port,
        "api_port": state.api_port,
        "version": env!("CARGO_PKG_VERSION"),
        "pairing_code": state.pairing_code,
        "node_id": state.iroh.node_id().to_string(),
        "local_ip": state.local_ip,
    }))
}

/// 机器可读能力清单（AI 接入管理入口）：一次调用即可发现全部 API 与鉴权方式。
/// 不新增服务/进程，仍走现有本地 HTTP API + token 鉴权。
async fn capabilities(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let api = format!("http://127.0.0.1:{}", state.api_port);
    Json(json!({
        "status": "ok",
        "schema": 1,
        "product": "ARLink",
        "version": env!("CARGO_PKG_VERSION"),
        "base": api,
        "auth": "所有请求追加 ?token=<本地 token>；token 见 /api/token 或启动参数 --token",
        "convention": "统一 JSON 信封 {\"status\":\"ok\",\"data\":...}；错误 {\"status\":\"error\",\"error\":\"...\"}",
        "events": "SSE /api/events?token=...（在线设备、消息、文件、取消、白名单、更新提示）",
        "groups": [
            {"name": "发现与状态", "apis": [
                "GET /api/health", "GET /api/peers", "GET /api/token", "GET /api/inbox",
                "GET /api/settings", "GET /api/network/speed", "GET /api/snapshot"
            ]},
            {"name": "收发文件与消息", "apis": [
                "POST /api/send", "POST /api/upload", "POST /api/cancel", "POST /api/cleanup",
                "POST /api/message", "POST /api/broadcast", "POST /api/ai/send"
            ]},
            {"name": "连接与分组", "apis": [
                "POST /api/connect", "POST /api/reconnect", "POST /api/scan", "POST /api/reset",
                "GET/POST /api/group/info", "POST /api/group/join", "POST /api/group/leave",
                "GET /api/blocked", "POST /api/peer/block", "POST /api/peer/unblock"
            ]},
            {"name": "我的设备（白名单）", "apis": [
                "GET /api/allowlist", "POST /api/allowlist/toggle", "POST /api/allowlist/add",
                "POST /api/allowlist/remove", "POST /api/allowlist/clear"
            ]},
            {"name": "接收目录与定时", "apis": [
                "POST /api/settings/inbox", "GET/POST /api/schedule", "DELETE /api/schedule/:id"
            ]},
            {"name": "离线信箱（南京服务器）", "apis": [
                "GET/POST /api/box/config", "GET /api/box/tickets", "POST /api/box/deposit",
                "POST /api/box/upload", "GET /api/box/download/:id", "DELETE /api/box/ticket/:id"
            ]},
            {"name": "自动升级", "apis": [
                "GET /api/update/check", "POST /api/update/install"
            ]},
            {"name": "接收端处理（v2.5.11）", "apis": [
                "POST /api/clipboard  body {kind:\"text\"|\"image\"|\"file\"|\"auto\", text?, path?}  → 写系统剪贴板",
                "GET /api/selftest  → 全能力自检报告（checks 数组，passed/total）"
            ]}
        ]
    }))
}

/// 链路类型判定（v2.5 P4）：同 WiFi 直连优先，跨网走 iroh，离线标灰。
fn peer_link_kind(p: &crate::state::PeerInfo, local_ip: &str) -> &'static str {
    if !p.online {
        return "offline";
    }
    let IpAddr::V4(ip) = p.ip else {
        return "iroh";
    };
    let a = ip.octets();
    let private = a[0] == 10
        || (a[0] == 192 && a[1] == 168)
        || (a[0] == 172 && (16..=31).contains(&a[1]))
        || (a[0] == 169 && a[1] == 254);
    if private && p.tcp_port > 0 {
        let b = match local_ip.parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) => v4.octets(),
            _ => [0, 0, 0, 0],
        };
        if a[0] == b[0] && a[1] == b[1] && a[2] == b[2] {
            return "lan-tcp"; // 同 WiFi / 同网段，TCP 直连
        }
        return "lan"; // 私网但不同网段
    }
    "iroh"
}

async fn peers(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let peers = state.peers.read().await;
    let list: Vec<_> = peers
        .values()
        .map(|p| {
            let mut v = serde_json::to_value(p).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("link".into(), json!(peer_link_kind(p, &state.local_ip)));
            }
            v
        })
        .collect();
    Json(json!({"count": list.len(), "peers": list}))
}

async fn inbox(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let idx = state.inbox_index.read().await;
    Json(json!({"count": idx.len(), "files": *idx}))
}

/// AI 增量收件箱查询：`GET /api/ai/inbox?since=N`
async fn ai_inbox(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let since = q
        .get("since")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let messages = state.query_inbox(since).await;
    let latest = state
        .inbox_cursor
        .load(std::sync::atomic::Ordering::Relaxed);
    Json(json!({"messages": messages, "latest_cursor": latest}))
}

#[derive(Deserialize)]
struct SendReq {
    path: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    compress_force: Option<bool>,
}

/// 带宽连续暴跌（drop_streak >= 3）→ 暂停接收新发送任务（防打爆链路）。
/// 复用 netprobe::SpeedWindow::should_pause_intake()，不改测速引擎。
/// 返回 true 时调用方应拒绝 enqueue（回 HTTP 503，前端可识别）。
async fn intake_paused(state: &Arc<AppState>, to: &str) -> bool {
    // 目标对端在线且 TCP 直连可达（局域网）：不受 iroh relay 测速误杀——
    // 文件/消息走独立 TCP 直连链路，直接放行，避免「同 WiFi 也报网络拥堵暂停」。
    if let Some(p) = state.peers.read().await.get(to)
        && p.online
        && p.tcp_port > 0
    {
        return false;
    }
    state.speed.read().await.should_pause_intake()
}

async fn send(State(state): State<Arc<AppState>>, Json(req): Json<SendReq>) -> Response {
    let path = PathBuf::from(&req.path);

    // v2.1 P0：文件夹发送——tar 流式归档为单文件，白嫖现有分块/断点续传/BLAKE3
    // 校验/去重整条管道；接收端识别 `.arlinkdir.tar` 后缀自动解包（见 peer.rs finish_recv）。
    if path.is_dir() {
        let dir_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "folder".into());
        // 【v2.2.2 修复】用 state.dirs.tmp 而非 std::env::temp_dir()（Android 系统 temp 不可写）。
        let tar_dir = state
            .dirs
            .tmp
            .join(format!("arlink_dirsend_{}", uuid::Uuid::new_v4()));
        if let Err(e) = std::fs::create_dir_all(&tar_dir) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("临时目录创建失败: {e}"),
            )
                .into_response();
        }
        let tar_path = tar_dir.join(format!(
            "{}{}",
            crate::path_util::sanitize_filename(&dir_name),
            crate::message::DIR_TAR_SUFFIX
        ));
        // 归档放阻塞线程池（大文件夹不阻塞异步运行时）
        // v2.5 P1：归档前先估算文件夹体积并做磁盘余量预检，避免 1.2G 文件夹
        // 把磁盘写满后卡死 / 留下半截 tar。
        let src = path.clone();
        let dst = tar_path.clone();
        let dn = dir_name.clone();
        let archived = tokio::task::spawn_blocking(move || -> anyhow::Result<u64> {
            fn dir_bytes(p: &std::path::Path) -> u64 {
                let mut sum = 0u64;
                if let Ok(entries) = std::fs::read_dir(p) {
                    for e in entries.flatten() {
                        if let Ok(meta) = e.metadata() {
                            if meta.is_dir() {
                                sum += dir_bytes(&e.path());
                            } else {
                                sum += meta.len();
                            }
                        }
                    }
                }
                sum
            }
            let estimated = dir_bytes(&src);
            if let Some(free) = free_space_bytes(&dst)
                && estimated + DISK_RESERVE_BYTES > free
            {
                anyhow::bail!(
                    "磁盘空间不足（需约 {:.1} GB，可用 {:.1} GB），已取消文件夹归档",
                    estimated as f64 / 1e9,
                    free as f64 / 1e9
                );
            }
            let f = std::fs::File::create(&dst)?;
            let mut builder = tar::Builder::new(std::io::BufWriter::new(f));
            builder.follow_symlinks(false); // 不跟符号链接，防环/防逃逸
            builder.append_dir_all(&dn, &src)?;
            builder.into_inner()?; // flush
            Ok(std::fs::metadata(&dst)?.len())
        })
        .await;
        let size = match archived {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                let _ = std::fs::remove_dir_all(&tar_dir);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("文件夹归档失败: {e}"),
                )
                    .into_response();
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tar_dir);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("归档任务异常: {e}"),
                )
                    .into_response();
            }
        };
        tracing::info!("[dirsend] 文件夹 {dir_name} 已归档 {size} 字节，进入发送管道");
        let msg_id = uuid::Uuid::new_v4().to_string();
        if intake_paused(&state, &req.to).await {
            return (StatusCode::SERVICE_UNAVAILABLE, "网络拥堵，暂时暂停发送").into_response();
        }
        let task = crate::pipe::TransferTask {
            path: tar_path,
            to: req.to,
            msg_id: Some(msg_id.clone()),
            compress_force: req.compress_force,
            delete_after: true, // 发送成功后删除临时 tar
            force_send: true, // 用户显式发送文件夹：与单文件拖放一致绕过内容去重，避免重复拖同一夹被静默跳过
        };
        return match state.pipes.enqueue(task).await {
            Ok(()) => Json(json!({"queued": true, "msg_id": msg_id, "folder": dir_name, "archived_bytes": size}))
                .into_response(),
            Err(crate::error::ArError::PipeSaturated) => {
                (StatusCode::TOO_MANY_REQUESTS, "发送管道已满").into_response()
            }
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
    }

    if !path.is_file() {
        return (StatusCode::BAD_REQUEST, format!("文件不存在: {}", req.path)).into_response();
    }
    let msg_id = uuid::Uuid::new_v4().to_string();
    if intake_paused(&state, &req.to).await {
        return (StatusCode::SERVICE_UNAVAILABLE, "网络拥堵，暂时暂停发送").into_response();
    }
    let task = crate::pipe::TransferTask {
        path,
        to: req.to,
        msg_id: Some(msg_id.clone()),
        compress_force: req.compress_force,
        delete_after: false,
        force_send: true, // 用户显式拖放发送：绕过内容去重，强制送达
    };
    match state.pipes.enqueue(task).await {
        Ok(()) => Json(json!({"queued": true, "msg_id": msg_id})).into_response(),
        Err(crate::error::ArError::PipeSaturated) => {
            (StatusCode::TOO_MANY_REQUESTS, "发送管道已满").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// 单文件上传上限（2GB，与旧 DefaultBodyLimit 一致；流式落盘不再整文件进内存）。
const MAX_UPLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// 磁盘空间安全余量（512MB），低于此值拒绝接收大文件。
const DISK_RESERVE_BYTES: u64 = 512 * 1024 * 1024;

/// 查询指定目录所在磁盘的可用字节（snapshot feature 启用时精确，否则跳过检查）。
fn free_space_bytes(dir: &std::path::Path) -> Option<u64> {
    #[cfg(feature = "snapshot")]
    {
        let disks = sysinfo::Disks::new_with_refreshed_list();
        let mut best: Option<u64> = None;
        for d in disks.list() {
            if d.mount_point() == dir || dir.starts_with(d.mount_point()) {
                let avail = d.available_space();
                best = Some(best.map_or(avail, |b: u64| b.max(avail)));
            }
        }
        best
    }
    #[cfg(not(feature = "snapshot"))]
    {
        let _ = dir;
        None
    }
}

/// 浏览器拖拽上传：POST /api/upload?name=文件名[&to=设备名]，body 为文件原始字节。
///
/// v2.5 P1：改为 1MB 流式落盘（旧版 `body: Bytes` 整文件进内存，1.2G 文件直接 OOM/卡死）。
/// 同时做单文件上限、磁盘空间预检；前端用 AbortController 可随时中断上传。
async fn upload(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let raw_name = q.get("name").cloned().unwrap_or_default();
    // 只取文件名部分，防路径穿越
    let name = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, "缺少 ?name= 文件名").into_response();
    }
    // 文件名清洗后再拼路径：防 `..` / 非法字符
    let name = crate::path_util::sanitize_filename(&name);
    let to = q.get("to").cloned().unwrap_or_default();
    // 每次上传独立子目录，保留原始文件名（对端收到的就是原名）。
    // 【v2.2.2 修复】用 state.dirs.tmp 而非 std::env::temp_dir()——
    // Android 上系统 temp_dir() 不可写（Permission denied），导致 upload 必失败。
    let dir = state
        .dirs
        .tmp
        .join("arlink_upload")
        .join(&uuid::Uuid::new_v4().to_string()[..8]);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("临时目录创建失败: {e}"),
        )
            .into_response();
    }
    let path = dir.join(&name);

    // 流式落盘：逐块读取请求体，内存占用恒定 ~1MB
    let mut stream = body.into_data_stream();
    let mut file = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("创建临时文件失败: {e}"),
            )
                .into_response();
        }
    };
    let mut total = 0u64;
    loop {
        let next = std::future::poll_fn(|cx| std::pin::Pin::new(&mut stream).poll_next(cx)).await;
        let Some(chunk) = next else { break };
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return (StatusCode::BAD_REQUEST, format!("上传中断: {e}")).into_response();
            }
        };
        if chunk.is_empty() {
            continue;
        }
        total += chunk.len() as u64;
        if total > MAX_UPLOAD_BYTES {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return (StatusCode::PAYLOAD_TOO_LARGE, "单文件超过 2GB 上限").into_response();
        }
        if let Some(free) = free_space_bytes(&state.dirs.tmp)
            && total + DISK_RESERVE_BYTES > free
        {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return (StatusCode::INSUFFICIENT_STORAGE, "磁盘空间不足，已中止上传").into_response();
        }
        if let Err(e) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("写入失败: {e}")).into_response();
        }
    }
    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("刷新失败: {e}")).into_response();
    }
    drop(file);
    if total == 0 {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return (StatusCode::BAD_REQUEST, "空文件").into_response();
    }
    let msg_id = uuid::Uuid::new_v4().to_string();
    if intake_paused(&state, &to).await {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return (StatusCode::SERVICE_UNAVAILABLE, "网络拥堵，暂时暂停发送").into_response();
    }
    state
        .pending_uploads
        .write()
        .await
        .insert(msg_id.clone(), path.clone());
    let task = crate::pipe::TransferTask {
        path,
        to,
        msg_id: Some(msg_id.clone()),
        compress_force: None,
        delete_after: true,
        force_send: true, // 浏览器拖放上传：绕过内容去重，强制送达
    };
    match state.pipes.enqueue(task).await {
        Ok(()) => Json(json!({"queued": true, "msg_id": msg_id, "size": total})).into_response(),
        Err(crate::error::ArError::PipeSaturated) => {
            state.pending_uploads.write().await.remove(&msg_id);
            let _ = tokio::fs::remove_dir_all(&dir).await;
            (StatusCode::TOO_MANY_REQUESTS, "发送管道已满").into_response()
        }
        Err(e) => {
            state.pending_uploads.write().await.remove(&msg_id);
            let _ = tokio::fs::remove_dir_all(&dir).await;
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

/// 取消正在上传 / 排队 / 发送中的任务：`POST /api/cancel?msg_id=...`。
/// 发送循环每分片检查标记后立刻停流，临时文件同步清理。
async fn cancel_transfer(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let msg_id = q.get("msg_id").cloned().unwrap_or_default();
    if msg_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "缺少 ?msg_id=").into_response();
    }
    state.cancel_transfer(&msg_id).await;
    Json(json!({"status": "ok", "data": {"cancelled": true, "msg_id": msg_id}})).into_response()
}

#[derive(Deserialize)]
struct MsgReq {
    #[serde(default)]
    to: String,
    #[serde(default)]
    text: String,
    /// v2.2 P0-1：图片缩略图（WebP data URL），随消息走 BLAKE3 之外的聊天 JSON。
    #[serde(default)]
    thumb: Option<String>,
    /// v2.2 P0-1：关联的原图文件 msg_id（原图经 /api/upload 的 BLAKE3 管道传出）。
    #[serde(default)]
    file_msg_id: Option<String>,
}

async fn message(State(state): State<Arc<AppState>>, Json(req): Json<MsgReq>) -> Response {
    match crate::peer::send_message(
        &state,
        &req.to,
        &req.text,
        req.thumb.as_deref(),
        req.file_msg_id.as_deref(),
    )
    .await
    {
        Ok(()) => Json(json!({"sent": true})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

/// POST /api/broadcast — 群聊广播，向所有在线且 Token 匹配的对端发送 GroupMessage。
async fn broadcast(State(state): State<Arc<AppState>>, Json(req): Json<MsgReq>) -> Response {
    let peers = state.peers.read().await;
    let targets: Vec<String> = peers
        .values()
        .filter(|p| p.token_ok && p.online && !p.node_id.is_empty())
        .map(|p| p.key())
        .collect();
    // 不持有锁时异步发送
    let count = targets.len();
    drop(peers);

    let mut sent = 0usize;
    let mut errors = Vec::new();
    for key in &targets {
        match crate::peer::send_group_message(&state, key, &req.text).await {
            Ok(()) => sent += 1,
            Err(e) => errors.push(format!("{key}: {e}")),
        }
    }

    if errors.is_empty() {
        Json(json!({"sent": true, "count": sent})).into_response()
    } else {
        (
            StatusCode::BAD_GATEWAY,
            format!("{} / {} 送达失败: {:?}", count - sent, count, errors),
        )
            .into_response()
    }
}

/// POST /api/schedule — 创建定时消息
#[derive(Deserialize)]
struct ScheduleReq {
    at: String,
    to: String,
    text: String,
    #[serde(default = "default_repeat")]
    repeat: String,
}
fn default_repeat() -> String {
    "once".to_string()
}

async fn add_schedule(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ScheduleReq>,
) -> Response {
    let repeat = match req.repeat.as_str() {
        "daily" => crate::scheduler::RepeatMode::Daily,
        _ => crate::scheduler::RepeatMode::Once,
    };
    let task = crate::scheduler::ScheduledTask {
        id: uuid::Uuid::new_v4().to_string(),
        at: req.at,
        to: req.to,
        text: req.text,
        repeat,
        enabled: true,
        created_at: chrono::Utc::now().timestamp(),
        last_sent_date: String::new(),
    };
    let id = task.id.clone();
    state.scheduler.add(task).await;
    Json(json!({"scheduled": true, "id": id})).into_response()
}

/// GET /api/schedule — 列出所有定时任务
async fn list_schedule(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let tasks = state.scheduler.list().await;
    Json(json!({"tasks": tasks}))
}

/// DELETE /api/schedule/:id — 删除定时任务
async fn delete_schedule(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if state.scheduler.remove(&id).await {
        Json(json!({"deleted": true})).into_response()
    } else {
        (StatusCode::NOT_FOUND, "任务未找到").into_response()
    }
}

#[derive(Deserialize)]
struct AiSendReq {
    #[serde(default)]
    to: String,
    /// 任意 JSON 载荷（AI 间自定义协议，ARLink 只负责加密送达）。
    data: serde_json::Value,
}

/// Phase 7：AI 双向双工通道 HTTP 入口（白皮书 §7.2）。
/// Python 等本机 AI 脚本 POST JSON → 经 iroh `arlink-ai` 双向流送达对端；
/// 对端 AiHandler 推 SSE `ai_message`，其 AI 消费者经 `/events` 订阅接收。
async fn ai_send(State(state): State<Arc<AppState>>, Json(req): Json<AiSendReq>) -> Response {
    match crate::peer::send_ai(&state, &req.to, req.data).await {
        Ok(msg_id) => Json(json!({"sent": true, "msg_id": msg_id})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

async fn network_speed(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let w = state.speed.read().await;
    Json(w.snapshot())
}

async fn snapshot(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let _ = &state;
    Json(crate::snapshot::collect())
}

#[derive(Deserialize)]
struct SnapPushReq {
    #[serde(default)]
    to: String,
}

/// 采集本机快照并主动推送给对端（走 0 级控制管道，§5 Phase 3）。
async fn snapshot_push(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SnapPushReq>,
) -> Response {
    let snap = crate::snapshot::collect();
    match crate::peer::send_snapshot(&state, &req.to, snap).await {
        Ok(()) => Json(json!({"pushed": true})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct ConnectReq {
    #[serde(default)]
    ip: String,
    #[serde(default)]
    tcp_port: u16,
    #[serde(default)]
    api_port: u16,
    #[serde(default)]
    pair_code: String,
}

async fn connect(State(state): State<Arc<AppState>>, Json(req): Json<ConnectReq>) -> Response {
    // 配对码连接（跨网/iroh）：通过配对码查找已知设备的 node_id 发起 iroh 握手
    if !req.pair_code.is_empty() {
        match crate::discover::connect_by_pair_code(&state, &req.pair_code).await {
            Ok(info) => return Json(json!({"connected": true, "peer": info})).into_response(),
            Err(e) => return (StatusCode::BAD_GATEWAY, format!("配对失败: {e}")).into_response(),
        }
    }
    // 原有 IP 直连
    let ip: IpAddr = match req.ip.parse() {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, "非法 IP 或缺少 pair_code").into_response(),
    };
    match crate::discover::manual_connect(&state, ip, req.tcp_port, req.api_port).await {
        Ok(info) => Json(json!({"connected": true, "peer": info})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, format!("连接失败: {e}")).into_response(),
    }
}

async fn token_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // 仅暴露摘要，不泄露明文
    Json(json!({"device": state.device, "token_hash": state.token_hash}))
}

/// 在操作系统的文件管理器中显示指定路径的文件。
///
/// - macOS：`open -R <path>`（打开文件夹并选中文件）
/// - Windows：`explorer /select,<path>`（打开资源管理器并选中文件）
///
/// 安全限制：只允许 ARLink 管理的目录（`root` 或 `inbox`）内的路径。
#[derive(Deserialize)]
struct RevealReq {
    path: String,
}

async fn reveal(State(state): State<Arc<AppState>>, Json(req): Json<RevealReq>) -> Response {
    let path = std::path::Path::new(&req.path);
    if !path.exists() {
        return (StatusCode::BAD_REQUEST, "路径不存在").into_response();
    }
    // 安全校验：允许 root（~/.arlink/）或 inbox（~/Downloads/ARLink/）内的路径
    let allowed = path.starts_with(&state.dirs.root) || path.starts_with(&state.dirs.inbox);
    if !allowed {
        return (StatusCode::FORBIDDEN, "路径不在 ARLink 数据目录内").into_response();
    }
    let path_str = req.path;
    #[cfg(target_os = "macos")]
    match std::process::Command::new("open")
        .args(["-R", &path_str])
        .spawn()
    {
        Ok(_) => Json(json!({"revealed": true})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("无法在 Finder 中显示: {e}"),
        )
            .into_response(),
    }
    #[cfg(target_os = "windows")]
    match std::process::Command::new("explorer")
        .args(["/select,", &path_str])
        .spawn()
    {
        Ok(_) => Json(json!({"revealed": true})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("无法在资源管理器中显示: {e}"),
        )
            .into_response(),
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // Android 等：系统没有「在文件管理器里定位某文件」的等价 API。
        //
        // v2.3.0 起真正的打开动作由前端走原生桥完成（`window.ARLinkAndroid.reveal()`
        // → MainActivity.RevealBridge → FileReveal 四级降级 Intent），
        // 本分支只是**桥不可用时的兜底文案**（例如用浏览器直连手机的 8221 端口访问 UI）。
        //
        // 落盘位置自 v2.3.0 起为扁平的 `Download/ARLink/<文件名>`，不再有设备/日期子目录。
        Json(json!({
            "revealed": false,
            "platform": "android",
            "path": path_str,
            "message": "文件已存入 下载/ARLink，可在文件管理器「下载 → ARLink」里查看",
        }))
        .into_response()
    }
}

/// 通过 msg_id 获取收件箱文件的字节流（用于图片内联显示）。
async fn inbox_file(
    State(state): State<Arc<AppState>>,
    AxumPath(msg_id): AxumPath<String>,
) -> Response {
    let idx = state.inbox_index.read().await;
    let entry = idx.iter().find(|e| e.msg_id == msg_id);
    match entry {
        Some(e) => match tokio::fs::read(&e.path).await {
            Ok(data) => {
                let mime = &e.mime;
                ([(header::CONTENT_TYPE, mime.as_str())], data).into_response()
            }
            Err(_) => (StatusCode::NOT_FOUND, "文件未找到").into_response(),
        },
        None => (StatusCode::NOT_FOUND, "msg_id 未找到").into_response(),
    }
}

/// 尝试重新连接所有已知设备（遍历 peers，逐个发起 reconnect）。
async fn reconnect(State(state): State<Arc<AppState>>) -> Response {
    let targets: Vec<(String, IpAddr, u16, u16)> = {
        let peers = state.peers.read().await;
        peers
            .values()
            .filter(|p| !p.online)
            .map(|p| (p.node_id.clone(), p.ip, p.tcp_port, p.api_port))
            .collect()
    };
    let mut joined = 0u32;
    for (node_id, ip, tcp_port, api_port) in &targets {
        // v2.0 优先：仅凭 NodeId 经 iroh 跨网复连；失败再回退 TCP（同网）。
        if !node_id.is_empty()
            && crate::discover::iroh_handshake(&state, node_id)
                .await
                .is_ok()
        {
            joined += 1;
            continue;
        }
        if *ip != std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
            && *tcp_port != 0
            && crate::discover::manual_connect(&state, *ip, *tcp_port, *api_port)
                .await
                .is_ok()
        {
            joined += 1;
        }
    }
    Json(json!({"reconnected": joined, "total": targets.len()})).into_response()
}

/// 一键扫描局域网：全 /24 子网扫描 TCP 8120 端口，发现 ARLink 设备。
async fn scan_lan_handler(State(state): State<Arc<AppState>>) -> Response {
    let found = crate::discover::scan_lan(&state).await;
    Json(json!({"found": found.len(), "devices": found})).into_response()
}

/// 清理收件箱文件。查询参数：
/// - `days=30`：删除 N 天前的文件（默认 30）
/// - `all=true`：清空所有文件（忽略 days）
async fn cleanup(
    State(state): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let all = q.get("all").map(|v| v == "true").unwrap_or(false);
    let days: i64 = q.get("days").and_then(|v| v.parse().ok()).unwrap_or(30);
    let cutoff = chrono::Utc::now().timestamp() - days * 86400;

    let mut idx = state.inbox_index.write().await;
    let before = idx.len();
    let mut keep = Vec::new();
    let mut deleted_files = 0u64;
    let mut deleted_size = 0u64;

    for entry in idx.drain(..) {
        let should_delete = all || entry.received_at > 0 && entry.received_at < cutoff;
        if should_delete {
            let path = std::path::Path::new(&entry.path);
            if path.exists() {
                if let Ok(meta) = path.metadata() {
                    deleted_size += meta.len();
                }
                let _ = tokio::fs::remove_file(path).await;
                deleted_files += 1;
            }
        } else {
            keep.push(entry);
        }
    }
    *idx = keep.into();

    Json(json!({
        "deleted": deleted_files,
        "freed_bytes": deleted_size,
        "remaining": idx.len(),
        "total_before": before,
    }))
    .into_response()
}

/// 一键重置连接：清空所有已知对端记忆（含虚假/离线死节点）+ `~/.arlink/known_peers.json`，
/// 随后 mDNS/iroh 自动重新发现真实在线设备。统一 JSON 信封返回清除数量。
///
/// v2.1 追加 `?identity=1`：额外安排「重启后重生本机身份」（node_id 换新），
/// 根治 secret key 被整盘克隆导致的两机身份撞车（Syncthing/Tailscale 同款处理惯例）。
async fn reset(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cleared = crate::discover::reset_known_peers(&state).await;
    let reset_identity = q.get("identity").map(|v| v == "1").unwrap_or(false);
    if reset_identity {
        crate::iroh_node::schedule_identity_regen(&state.dirs.cache);
        tracing::warn!("[identity] 用户请求重置身份：已写重生标记，重启 ARLink 后 node_id 换新");
    }
    Json(json!({
        "schema_version": "1.0",
        "status": "ok",
        "data": {"cleared": cleared, "identity_scheduled": reset_identity}
    }))
    .into_response()
}

/// 接收目录设置请求体（v2.5，白皮书 §4.4）。
#[derive(Deserialize)]
struct InboxSettingReq {
    #[serde(default)]
    path: String,
    #[serde(default)]
    reset: bool,
}

/// 手动检查更新（对接南京 xtap-upd，公开 manifest，不消耗包流量）。
async fn update_check() -> impl IntoResponse {
    let endpoint = match crate::update::endpoint() {
        Some(e) => e,
        None => {
            return Json(json!({"status": "ok", "data": {"available": false, "disabled": true}}));
        }
    };
    let info = tokio::task::spawn_blocking(move || crate::update::check_latest(&endpoint)).await;
    match info {
        Ok(Some(u)) => Json(json!({"status": "ok", "data": {"available": true, "update": u}})),
        Ok(None) => Json(json!({"status": "ok", "data": {"available": false}})),
        Err(e) => Json(json!({"status": "error", "error": e.to_string()})),
    }
}

/// 一键下载并校验新版本安装包（密码门 + SHA256），桌面端重启生效、Android 待 JNI 拉起安装。
async fn update_install(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let endpoint = match crate::update::endpoint() {
        Some(e) => e,
        None => return (StatusCode::SERVICE_UNAVAILABLE, "更新入口未启用").into_response(),
    };
    let info = match tokio::task::spawn_blocking(move || crate::update::check_latest(&endpoint))
        .await
    {
        Ok(Some(u)) => u,
        Ok(None) => {
            return Json(json!({"status": "ok", "data": {"up_to_date": true}})).into_response();
        }
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("检查更新失败: {e}")).into_response(),
    };
    // 可选 version 参数防误装旧包
    if let Some(want) = q.get("version")
        && !want.is_empty()
        && want != &info.version
    {
        return (StatusCode::BAD_REQUEST, "版本已变化，请重新检查").into_response();
    }
    let path = match tokio::task::spawn_blocking({
        let info = info.clone();
        move || crate::update::download_and_verify(&info)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return (StatusCode::BAD_GATEWAY, format!("下载失败: {e}")).into_response(),
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("任务异常: {e}")).into_response();
        }
    };
    state.emit(SseEvent::new(
        "update_ready",
        serde_json::json!({"version": info.version, "filename": info.filename, "path": path}),
    ));
    Json(json!({"status": "ok", "data": {
        "downloaded": true,
        "version": info.version,
        "filename": info.filename,
        "sha256": info.sha256,
        "restart_required": cfg!(not(target_os = "android")),
    }}))
    .into_response()
}

/// 查询当前设置（主要是接收目录路径与生效来源）。
async fn settings_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let env_override = std::env::var("ARLINK_INBOX")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let cfg_override = crate::load_inbox_dir(&state.dirs.root);
    let source = if env_override.is_some() {
        "env"
    } else if cfg_override.is_some() {
        "config"
    } else {
        "default"
    };
    Json(json!({
        "status": "ok",
        "data": {
            "inbox_dir": state.dirs.inbox.to_string_lossy(),
            "inbox_source": source,
            "env_override": env_override,
            "config_inbox_dir": cfg_override,
            "restart_required": cfg!(not(target_os = "android")),
        }
    }))
}

/// 设置/恢复默认接收目录。改动写入 `~/.arlink/arlink.json`，重启后生效。
async fn settings_inbox(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InboxSettingReq>,
) -> Response {
    let env_override = std::env::var("ARLINK_INBOX")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let raw = req.path.trim();
    if req.reset || raw.is_empty() {
        crate::save_inbox_dir(&state.dirs.root, None);
        return Json(json!({
            "status": "ok",
            "data": {
                "inbox_dir": state.dirs.inbox.to_string_lossy(),
                "reset": true,
                "restart_required": cfg!(not(target_os = "android")),
                "env_override_active": env_override.is_some(),
            }
        }))
        .into_response();
    }

    // 支持 `~/` 前缀，方便用户直接填家目录路径
    let expanded = if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        match core_lib::path::get_home_dir() {
            Ok(home) => home.join(rest),
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "无法解析用户主目录").into_response();
            }
        }
    } else {
        PathBuf::from(raw)
    };
    if !expanded.is_absolute() {
        return (StatusCode::BAD_REQUEST, "请填写绝对路径（可用 ~ 开头）").into_response();
    }
    if expanded == state.dirs.root {
        return (
            StatusCode::BAD_REQUEST,
            "接收目录不能是程序工作目录 ~/.arlink",
        )
            .into_response();
    }
    if !expanded.exists() {
        return (
            StatusCode::BAD_REQUEST,
            format!("目录不存在: {}", expanded.display()),
        )
            .into_response();
    }
    if !expanded.is_dir() {
        return (StatusCode::BAD_REQUEST, "目标不是文件夹").into_response();
    }
    if let Err(e) = crate::path_util::check_writable(&expanded) {
        return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response();
    }

    let value = expanded.to_string_lossy().to_string();
    crate::save_inbox_dir(&state.dirs.root, Some(&value));
    Json(json!({
        "status": "ok",
        "data": {
            "inbox_dir": value,
            "reset": false,
            "restart_required": cfg!(not(target_os = "android")),
            "env_override_active": env_override.is_some(),
        }
    }))
    .into_response()
}

/// 查询当前组信息（组码明文 = 本机生效的组身份，供 UI 显示/复制）。
async fn group_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let is_default = state.token == crate::DEFAULT_TOKEN;
    Json(json!({
        "group_code": state.token,
        "device": state.device,
        "is_default": is_default,
    }))
}

/// 加入/创建组：设置组码并清空对端，随后自重启应用（安卓提示手动重启）。
async fn group_join(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let code = q
        .get("code")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let code = crate::discover::join_group(&state, &code).await;
    let restarting = schedule_restart();
    Json(json!({
        "status": "ok",
        "data": {"group_code": code, "restarting": restarting}
    }))
}

/// 退出当前组：清空对端 + 生成新组码，随后自重启应用。
async fn group_leave(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let new_code = crate::discover::leave_group(&state).await;
    let restarting = schedule_restart();
    Json(json!({
        "status": "ok",
        "data": {"group_code": new_code, "restarting": restarting}
    }))
}

/// 列出已拉黑设备（node_id + 设备名）。
async fn blocked_list(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let blocked = state.blocked.read().await;
    let list: Vec<_> = blocked
        .iter()
        .map(|(node_id, device)| json!({"node_id": node_id, "device": device}))
        .collect();
    Json(json!({"count": list.len(), "blocked": list}))
}

/// 单向拉黑某设备（即时生效、无需重启）。
async fn peer_block(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let node = q.get("node").cloned().unwrap_or_default();
    let ok = crate::discover::block_peer(&state, &node).await;
    Json(json!({"status": "ok", "data": {"blocked": ok, "node_id": node}}))
}

/// 解除拉黑（即时生效、无需重启）。
async fn peer_unblock(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let node = q.get("node").cloned().unwrap_or_default();
    let ok = crate::discover::unblock_peer(&state, &node).await;
    Json(json!({"status": "ok", "data": {"unblocked": ok, "node_id": node}}))
}

// ── v2.5「我的设备」白名单 ───────────────────────────────────────────

/// 广播白名单变更，供 WebUI 实时刷新。
fn emit_allowlist_changed(state: &Arc<AppState>, enabled: bool, count: usize) {
    state.emit(crate::state::SseEvent::new(
        "allowlist_changed",
        json!({"enabled": enabled, "count": count}),
    ));
}

/// 按 node_id 从 peers 表摘除设备（开启白名单时移除/清空后立刻断联）。
async fn purge_peers_by_node(state: &Arc<AppState>, node_id: &str) {
    let mut peers = state.peers.write().await;
    let keys: Vec<String> = peers
        .iter()
        .filter(|(k, p)| k.as_str() == node_id || p.node_id == node_id)
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys {
        peers.remove(&k);
    }
}

/// 查询白名单开关与已加入设备。
async fn allowlist_get(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let enabled = *state.allowlist_only.read().await;
    let devices = state.allowlist.read().await;
    let list: Vec<_> = devices
        .iter()
        .map(|(node_id, device)| json!({"node_id": node_id, "device": device}))
        .collect();
    Json(json!({"enabled": enabled, "count": list.len(), "devices": list}))
}

#[derive(Deserialize)]
struct AllowlistToggleReq {
    enabled: bool,
}

/// 一键「🔒 只连我的设备」（即时生效，无需重启）。
async fn allowlist_toggle(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AllowlistToggleReq>,
) -> impl IntoResponse {
    *state.allowlist_only.write().await = req.enabled;
    let devices = state.allowlist.read().await.clone();
    crate::save_allowlist(&state.dirs.root, req.enabled, &devices);
    emit_allowlist_changed(&state, req.enabled, devices.len());
    let warning = if req.enabled && devices.is_empty() {
        Some("白名单为空，开启后暂时不会连接任何设备，请先从在线设备加入")
    } else {
        None
    };
    Json(json!({
        "status": "ok",
        "data": {"enabled": req.enabled, "count": devices.len(), "restart_required": false, "warning": warning}
    }))
}

#[derive(Deserialize)]
struct AllowlistNodeReq {
    node_id: String,
    device: Option<String>,
}

/// 把某台设备加入「我的设备」（可加回已删除的设备）。
async fn allowlist_add(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AllowlistNodeReq>,
) -> Response {
    let node_id = req.node_id.trim().to_string();
    if node_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "缺少 node_id").into_response();
    }
    let device = req.device.unwrap_or_default().trim().to_string();
    let device = if device.is_empty() {
        let from_peers = {
            let peers = state.peers.read().await;
            peers
                .iter()
                .find(|(k, p)| k.as_str() == node_id || p.node_id == node_id)
                .map(|(_, p)| p.device.clone())
        };
        from_peers
            .unwrap_or_else(|| format!("设备 {}", &node_id[node_id.len().saturating_sub(6)..]))
    } else {
        device
    };
    let (enabled, count) = {
        let mut list = state.allowlist.write().await;
        list.insert(node_id.clone(), device.clone());
        let enabled = *state.allowlist_only.read().await;
        crate::save_allowlist(&state.dirs.root, enabled, &list);
        (enabled, list.len())
    };
    emit_allowlist_changed(&state, enabled, count);
    Json(json!({
        "status": "ok",
        "data": {"node_id": node_id, "device": device, "enabled": enabled, "count": count}
    }))
    .into_response()
}

/// 从「我的设备」移除（开启白名单时立刻断联；关闭时可再加回来）。
async fn allowlist_remove(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AllowlistNodeReq>,
) -> Response {
    let node_id = req.node_id.trim().to_string();
    if node_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "缺少 node_id").into_response();
    }
    let (enabled, count, removed) = {
        let mut list = state.allowlist.write().await;
        let removed = list.remove(&node_id).is_some();
        let enabled = *state.allowlist_only.read().await;
        crate::save_allowlist(&state.dirs.root, enabled, &list);
        (enabled, list.len(), removed)
    };
    if enabled {
        purge_peers_by_node(&state, &node_id).await;
    }
    emit_allowlist_changed(&state, enabled, count);
    Json(json!({
        "status": "ok",
        "data": {"node_id": node_id, "removed": removed, "enabled": enabled, "count": count}
    }))
    .into_response()
}

/// 清空「我的设备」（开启白名单时立刻断开全部设备）。
async fn allowlist_clear(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let enabled = {
        let mut list = state.allowlist.write().await;
        list.clear();
        let enabled = *state.allowlist_only.read().await;
        crate::save_allowlist(&state.dirs.root, enabled, &list);
        enabled
    };
    if enabled {
        let all: Vec<String> = state.peers.read().await.keys().cloned().collect();
        for nid in all {
            purge_peers_by_node(&state, &nid).await;
        }
    }
    emit_allowlist_changed(&state, enabled, 0);
    Json(json!({"status": "ok", "data": {"enabled": enabled, "count": 0}}))
}

// ── v2.5 南京离线信箱（Cloud Box，默认关闭） ─────────────────────────────

fn box_public(cfg: &crate::cloud_box::BoxConfig) -> serde_json::Value {
    json!({
        "enabled": cfg.enabled,
        "configured": cfg.configured(),
        "server": cfg.server,
    })
}

async fn box_config_get(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cfg = crate::cloud_box::load_config(&state.dirs.root);
    Json(json!({"status": "ok", "data": box_public(&cfg)}))
}

#[derive(Deserialize)]
struct BoxConfigReq {
    enabled: Option<bool>,
    password: Option<String>,
    clear: Option<bool>,
}

async fn box_config_post(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BoxConfigReq>,
) -> Response {
    let mut cfg = crate::cloud_box::load_config(&state.dirs.root);
    if req.clear.unwrap_or(false) {
        cfg = crate::cloud_box::BoxConfig::default();
    }
    if let Some(pwd) = req.password {
        let pwd = pwd.trim();
        if pwd.len() < 4 {
            return (StatusCode::BAD_REQUEST, "密码至少 4 位").into_response();
        }
        cfg.key_sha = crate::cloud_box::key_hash(pwd);
    }
    if let Some(en) = req.enabled {
        cfg.enabled = en;
    }
    if cfg.enabled && !cfg.configured() {
        return (StatusCode::BAD_REQUEST, "请先设置信箱密码再开启").into_response();
    }
    if let Err(e) = crate::cloud_box::save_config(&state.dirs.root, &cfg) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("保存失败: {e}")).into_response();
    }
    Json(json!({"status": "ok", "data": box_public(&cfg)})).into_response()
}

async fn box_tickets(State(state): State<Arc<AppState>>) -> Response {
    let cfg = crate::cloud_box::load_config(&state.dirs.root);
    if !cfg.enabled || !cfg.configured() {
        return Json(json!({"status": "ok", "data": {"enabled": false, "tickets": []}}))
            .into_response();
    }
    let device = state.iroh.node_id().to_string();
    let cfg_c = cfg.clone();
    match tokio::task::spawn_blocking(move || crate::cloud_box::tickets(&cfg_c, &device)).await {
        Ok(Ok(list)) => Json(json!({"status": "ok", "data": {"enabled": true, "tickets": list}}))
            .into_response(),
        Ok(Err(e)) => Json(json!({"status": "error", "error": e.to_string()})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct BoxDepositReq {
    path: String,
    to: String,
    name: Option<String>,
}

async fn box_deposit(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BoxDepositReq>,
) -> Response {
    let cfg = crate::cloud_box::load_config(&state.dirs.root);
    if !cfg.enabled || !cfg.configured() {
        return (StatusCode::BAD_REQUEST, "离线信箱未开启或未设置密码").into_response();
    }
    // 白名单联动：开启「只连我的设备」时，仅可向白名单内设备投递
    if *state.allowlist_only.read().await && !state.allowlist.read().await.contains_key(&req.to) {
        return (StatusCode::FORBIDDEN, "目标设备不在「我的设备」白名单中").into_response();
    }
    let path = std::path::PathBuf::from(&req.path);
    if !path.is_file() {
        return (StatusCode::BAD_REQUEST, "文件不存在").into_response();
    }
    let name = req
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".into())
        });
    let from = state.iroh.node_id().to_string();
    let cfg_c = cfg.clone();
    let to = req.to.clone();
    match tokio::task::spawn_blocking(move || {
        crate::cloud_box::deposit(&cfg_c, &from, &to, &name, &path)
    })
    .await
    {
        Ok(Ok(v)) => Json(json!({"status": "ok", "data": v})).into_response(),
        Ok(Err(e)) => Json(json!({"status": "error", "error": e.to_string()})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// 手机/浏览器直传离线信箱：流式落盘到本机临时区后转投南京服务器，内存恒定。
async fn box_upload(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let cfg = crate::cloud_box::load_config(&state.dirs.root);
    if !cfg.enabled || !cfg.configured() {
        return (StatusCode::BAD_REQUEST, "离线信箱未开启或未设置密码").into_response();
    }
    let to = q.get("to").cloned().unwrap_or_default();
    if *state.allowlist_only.read().await && !state.allowlist.read().await.contains_key(&to) {
        return (StatusCode::FORBIDDEN, "目标设备不在「我的设备」白名单中").into_response();
    }
    let name = crate::path_util::sanitize_filename(
        q.get("name")
            .cloned()
            .unwrap_or_default()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(""),
    );
    if name.is_empty() || to.is_empty() {
        return (StatusCode::BAD_REQUEST, "缺少 ?name= 或 ?to=").into_response();
    }
    let dir = state
        .dirs
        .tmp
        .join("arlink_box_upload")
        .join(&uuid::Uuid::new_v4().to_string()[..8]);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("临时目录失败: {e}"),
        )
            .into_response();
    }
    let path = dir.join(&name);
    let mut f = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("创建失败: {e}")).into_response();
        }
    };
    use tokio::io::AsyncWriteExt;
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    let max = crate::cloud_box::MAX_DEPOSIT_BYTES;
    loop {
        let next = std::future::poll_fn(|cx| std::pin::Pin::new(&mut stream).poll_next(cx)).await;
        let Some(chunk) = next else { break };
        let Ok(bytes) = chunk else {
            let _ = tokio::fs::remove_file(&path).await;
            return (StatusCode::BAD_REQUEST, "读取上传流失败").into_response();
        };
        total += bytes.len() as u64;
        if total > max {
            let _ = tokio::fs::remove_file(&path).await;
            return (StatusCode::PAYLOAD_TOO_LARGE, "超过 500MB 单件上限").into_response();
        }
        if let Err(e) = f.write_all(&bytes).await {
            let _ = tokio::fs::remove_file(&path).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("写入失败: {e}")).into_response();
        }
    }
    if let Err(e) = f.flush().await {
        let _ = tokio::fs::remove_file(&path).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("落盘失败: {e}")).into_response();
    }
    drop(f);
    let from = state.iroh.node_id().to_string();
    let cfg_c = cfg.clone();
    let to_c = to.clone();
    let name_c = name.clone();
    let res = tokio::task::spawn_blocking(move || {
        let r = crate::cloud_box::deposit(&cfg_c, &from, &to_c, &name_c, &path);
        let _ = std::fs::remove_file(&path);
        r
    })
    .await;
    match res {
        Ok(Ok(v)) => Json(json!({"status": "ok", "data": v})).into_response(),
        Ok(Err(e)) => Json(json!({"status": "error", "error": e.to_string()})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn box_download(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let cfg = crate::cloud_box::load_config(&state.dirs.root);
    if !cfg.enabled || !cfg.configured() {
        return (StatusCode::BAD_REQUEST, "离线信箱未开启").into_response();
    }
    // 幂等：同一 ticket 正在下载时直接返回，防止连点并发写同一临时文件
    if !state.box_downloading.write().await.insert(id.clone()) {
        return Json(json!({"status": "ok", "data": {"already_downloading": true}}))
            .into_response();
    }
    let device = state.iroh.node_id().to_string();
    let inbox = state.dirs.inbox.clone();
    let cfg_c = cfg.clone();
    let result = tokio::task::spawn_blocking({
        let id = id.clone();
        move || crate::cloud_box::download(&cfg_c, &id, &device, &inbox)
    })
    .await;
    state.box_downloading.write().await.remove(&id);
    match result {
        Ok(Ok(name)) => {
            crate::scan_inbox(&state).await;
            Json(json!({"status": "ok", "data": {"saved_as": name}})).into_response()
        }
        Ok(Err(e)) => {
            let msg = e.to_string();
            let friendly = if msg.contains("HTTP 404") {
                "该取件已被领取或已过期".to_string()
            } else {
                msg
            };
            Json(json!({"status": "error", "error": friendly})).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn box_delete(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let cfg = crate::cloud_box::load_config(&state.dirs.root);
    if !cfg.enabled || !cfg.configured() {
        return (StatusCode::BAD_REQUEST, "离线信箱未开启").into_response();
    }
    let device = state.iroh.node_id().to_string();
    let cfg_c = cfg.clone();
    match tokio::task::spawn_blocking(move || crate::cloud_box::delete_ticket(&cfg_c, &id, &device))
        .await
    {
        Ok(Ok(())) => Json(json!({"status": "ok", "data": {"deleted": true}})).into_response(),
        Ok(Err(e)) => Json(json!({"status": "error", "error": e.to_string()})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// 安排自重启：安卓无自重启能力，恒返回 false（UI 提示手动重启）。
fn schedule_restart() -> bool {
    #[cfg(target_os = "android")]
    {
        false
    }
    #[cfg(not(target_os = "android"))]
    {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(800));
            crate::self_restart();
        });
        true
    }
}

/// 获取设备别名映射（持久化到 `~/.arlink/aliases.json`）。
async fn get_aliases(State(state): State<Arc<AppState>>) -> Response {
    let path = state.dirs.root.join("aliases.json");
    match tokio::fs::read_to_string(&path).await {
        Ok(s) => match serde_json::from_str::<std::collections::HashMap<String, String>>(&s) {
            Ok(m) => Json(m).into_response(),
            Err(_) => Json(json!({})).into_response(),
        },
        Err(_) => Json(json!({})).into_response(),
    }
}

/// 设置设备别名映射。
async fn set_aliases(
    State(state): State<Arc<AppState>>,
    Json(aliases): Json<std::collections::HashMap<String, String>>,
) -> Response {
    let path = state.dirs.root.join("aliases.json");
    match serde_json::to_string_pretty(&aliases) {
        Ok(s) => match tokio::fs::write(&path, s).await {
            Ok(_) => Json(json!({"saved": true})).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("保存别名失败: {e}"),
            )
                .into_response(),
        },
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("序列化别名失败: {e}"),
        )
            .into_response(),
    }
}

/// 供其他模块复用的 query map 解析（保留）。
#[allow(dead_code)]
pub fn parse_query(q: &Query<HashMap<String, String>>) -> HashMap<String, String> {
    q.0.clone()
}

// ═══════════ v2.5.11：剪贴板复制 + 一键自检 ═══════════

#[derive(Deserialize)]
struct ClipboardReq {
    /// text / image / file / 空(自动按 path 判定)
    #[serde(default)]
    kind: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    path: String,
}

/// 剪贴板复制共用实现（`/api/clipboard` 与 MCP `/copy_to_clipboard` 共用同一套校验）。
/// 返回 `Ok(中文结果文案)` 或 `Err((HTTP 状态码, 原因))`。
/// 安全：`path` 只允许 ARLink 数据目录（root / inbox）内的文件，防被诱导复制任意文件。
pub async fn clipboard_copy_impl(
    state: &Arc<AppState>,
    kind: &str,
    text: &str,
    path: &str,
) -> Result<String, (StatusCode, String)> {
    let mut path = path.to_string();
    if !path.is_empty() {
        let p = std::path::Path::new(&path);
        if !p.exists() {
            return Err((StatusCode::BAD_REQUEST, "文件不存在".into()));
        }
        let cp = match p.canonicalize() {
            Ok(c) => c,
            Err(_) => return Err((StatusCode::BAD_REQUEST, "文件路径无法解析".into())),
        };
        let croot = state
            .dirs
            .root
            .canonicalize()
            .unwrap_or_else(|_| state.dirs.root.clone());
        let cinbox = state
            .dirs
            .inbox
            .canonicalize()
            .unwrap_or_else(|_| state.dirs.inbox.clone());
        if !(cp.starts_with(&croot) || cp.starts_with(&cinbox)) {
            return Err((
                StatusCode::FORBIDDEN,
                "只允许复制 ARLink 目录内的文件".into(),
            ));
        }
        path = cp.to_string_lossy().to_string();
    }
    let (kind, text) = (kind.to_string(), text.to_string());
    match tokio::task::spawn_blocking(move || crate::clipboard::copy(&kind, &text, &path)).await {
        Ok(Ok(m)) => Ok(m),
        Ok(Err(e)) => Err((StatusCode::BAD_REQUEST, e.to_string())),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("复制任务失败: {e}"),
        )),
    }
}

/// `POST /api/clipboard`：把收到的文本 / 图片 / 文件写入系统剪贴板。
/// - 桌面端（Mac/Win）由系统工具完成；Android 上请走 App 内 Kotlin 桥
///   `ARLinkAndroid.copyToClipboard`（本接口在手机上会返回“不支持”）。
/// - 成功 `{copied:true, message}`；失败一律 JSON `{copied:false, error}`（不再返回纯文本，前端/CLI 好解析）。
async fn clipboard_copy(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ClipboardReq>,
) -> Response {
    match clipboard_copy_impl(&state, &req.kind, &req.text, &req.path).await {
        Ok(m) => Json(json!({"copied": true, "message": m})).into_response(),
        Err((code, msg)) => (code, Json(json!({"copied": false, "error": msg}))).into_response(),
    }
}

/// 全能力自检报告（v2.5.11）：WebUI / HTTP API / MCP / CLI 共用同一份。
/// 结果直接可给 AI 判断：`ok` + `passed/total` + 每项 `checks[{name, ok, detail}]`。
pub async fn build_selftest(state: &Arc<AppState>) -> serde_json::Value {
    let mut checks: Vec<serde_json::Value> = Vec::new();
    checks.push(json!({
        "name": "version", "ok": true,
        "detail": format!("ARLink {}", env!("CARGO_PKG_VERSION"))
    }));
    checks.push(json!({
        "name": "platform", "ok": true, "detail": std::env::consts::OS
    }));

    // 收件箱真实写→读回→删除（不只查目录存在）
    let probe = state
        .dirs
        .inbox
        .join(format!(".arlink_selftest_{}", std::process::id()));
    let inbox_res = (|| -> Result<(), String> {
        std::fs::create_dir_all(&state.dirs.inbox).map_err(|e| e.to_string())?;
        std::fs::write(&probe, b"arlink-selftest").map_err(|e| e.to_string())?;
        let back = std::fs::read(&probe).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&probe);
        if back == b"arlink-selftest" {
            Ok(())
        } else {
            Err("读回内容不一致".into())
        }
    })();
    checks.push(json!({
        "name": "inbox_writable",
        "ok": inbox_res.is_ok(),
        "detail": inbox_res.err().unwrap_or_else(|| state.dirs.inbox.to_string_lossy().to_string())
    }));

    let inbox_n = state.inbox_index.read().await.len();
    checks.push(json!({"name": "inbox_entries", "ok": true, "detail": inbox_n.to_string()}));

    let (online, total) = {
        let peers = state.peers.read().await;
        let total = peers.len();
        let online = peers.values().filter(|p| p.online && p.token_ok).count();
        (online, total)
    };
    checks.push(json!({"name": "peers_online", "ok": true, "detail": format!("{online}/{total}")}));

    // Android 的剪贴板写入走 WebView 内的 Kotlin 桥（ARLinkAndroid.copyToClipboard，FileProvider content:// Uri），
    // 不走 Rust 的 /api/clipboard；能力存在，故自检记为通过（detail 说明通道）。
    checks.push(json!({
        "name": "clipboard",
        "ok": crate::clipboard::supported() || cfg!(target_os = "android"),
        "detail": if cfg!(target_os = "macos") {
            "macOS: pbcopy + osascript"
        } else if cfg!(target_os = "windows") {
            "Windows: PowerShell Clipboard"
        } else {
            "Android: App 内 Kotlin 桥 ARLinkAndroid.copyToClipboard（content:// Uri）"
        }
    }));
    checks.push(json!({
        "name": "native_notify",
        "ok": crate::notify::native_notify_supported(),
        "detail": if cfg!(target_os = "android") {
            "Kotlin 系统通知 + MediaStore 扫描"
        } else if cfg!(target_os = "macos") {
            "macOS 通知中心（osascript）"
        } else {
            "应用内气泡提示"
        }
    }));

    let cur = state
        .inbox_cursor
        .load(std::sync::atomic::Ordering::Relaxed);
    checks.push(json!({"name": "inbox_cursor", "ok": true, "detail": cur.to_string()}));

    let passed = checks.iter().filter(|c| c["ok"] == true).count();
    let total = checks.len();
    json!({
        "ok": passed == total,
        "passed": passed,
        "total": total,
        "version": env!("CARGO_PKG_VERSION"),
        "device": state.device.clone(),
        "api_port": state.api_port,
        "tcp_port": state.tcp_port,
        "checks": checks
    })
}

async fn selftest_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(build_selftest(&state).await)
}
