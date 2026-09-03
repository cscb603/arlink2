//! HTTP 全量 API（§5），供 AI 自动调用 + WebUI 使用。仅 `webui` feature 下编译。
//!
//! Token 鉴权（§2.4 step4）：除 `/api/health` 与 WebUI 静态资源外，`/api/*` 与
//! `/events` 均需携带 Token——请求头 `X-Arlink-Token` 或查询参数 `?token=`。

use crate::state::AppState;
use axum::extract::Path as AxumPath;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

/// 构建 API 路由（不含 WebUI 静态与 SSE，那些在 webui/sse 模块合并）。
pub fn api_router(state: Arc<AppState>) -> Router {
    let router = Router::new()
        .route("/api/health", get(health))
        .route("/api/peers", get(peers))
        .route("/api/inbox", get(inbox))
        .route("/api/send", post(send))
        .route(
            "/api/upload",
            post(upload).layer(DefaultBodyLimit::max(2 * 1024 * 1024 * 1024)),
        )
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
        .route("/api/group/info", get(group_info))
        .route("/api/group/join", post(group_join))
        .route("/api/group/leave", post(group_leave))
        .route("/api/blocked", get(blocked_list))
        .route("/api/peer/block", post(peer_block))
        .route("/api/peer/unblock", post(peer_unblock))
        .route("/api/aliases", get(get_aliases).post(set_aliases))
        .route("/api/reveal", post(reveal))
        .route("/api/inbox/file/:msg_id", get(inbox_file))
        // AI 通信层：增量收件箱查询
        .route("/api/ai/inbox", get(ai_inbox))
        // 文字消息增量补拉：SSE 断线窗口期的兜底（见 messages_since）
        .route("/api/messages", get(messages_since))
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

async fn peers(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let peers = state.peers.read().await;
    let list: Vec<_> = peers.values().cloned().collect();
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

#[derive(Deserialize)]
struct SendReq {
    path: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    compress_force: Option<bool>,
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
        let tar_dir = std::env::temp_dir().join(format!("arlink_dirsend_{}", uuid::Uuid::new_v4()));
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
        let src = path.clone();
        let dst = tar_path.clone();
        let dn = dir_name.clone();
        let archived = tokio::task::spawn_blocking(move || -> anyhow::Result<u64> {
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
        let task = crate::pipe::TransferTask {
            path: tar_path,
            to: req.to,
            msg_id: Some(msg_id.clone()),
            compress_force: req.compress_force,
            delete_after: true, // 发送成功后删除临时 tar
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
    let task = crate::pipe::TransferTask {
        path,
        to: req.to,
        msg_id: Some(msg_id.clone()),
        compress_force: req.compress_force,
        delete_after: false,
    };
    match state.pipes.enqueue(task).await {
        Ok(()) => Json(json!({"queued": true, "msg_id": msg_id})).into_response(),
        Err(crate::error::ArError::PipeSaturated) => {
            (StatusCode::TOO_MANY_REQUESTS, "发送管道已满").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// 浏览器拖拽上传：POST /api/upload?name=文件名[&to=设备名]，body 为文件原始字节。
/// 存入临时目录后走正常发送管道（发送完成后删除临时文件）。
async fn upload(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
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
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "空文件").into_response();
    }
    let to = q.get("to").cloned().unwrap_or_default();
    // 每次上传独立子目录，保留原始文件名（对端收到的就是原名）
    let dir = std::env::temp_dir()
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
    if let Err(e) = tokio::fs::write(&path, &body).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("写入失败: {e}")).into_response();
    }
    let msg_id = uuid::Uuid::new_v4().to_string();
    let task = crate::pipe::TransferTask {
        path,
        to,
        msg_id: Some(msg_id.clone()),
        compress_force: None,
        delete_after: true,
    };
    match state.pipes.enqueue(task).await {
        Ok(()) => {
            Json(json!({"queued": true, "msg_id": msg_id, "size": body.len()})).into_response()
        }
        Err(crate::error::ArError::PipeSaturated) => {
            (StatusCode::TOO_MANY_REQUESTS, "发送管道已满").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct MsgReq {
    #[serde(default)]
    to: String,
    text: String,
}

async fn message(State(state): State<Arc<AppState>>, Json(req): Json<MsgReq>) -> Response {
    match crate::peer::send_message(&state, &req.to, &req.text).await {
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
    (StatusCode::NOT_IMPLEMENTED, "仅 macOS/Windows 支持").into_response()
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

    // v2.2.4：`?peers=1` 额外淘汰失效设备记录。
    // 旧版 cleanup 只清收件箱文件，peers 只增不减（实测累积 36 条从未连通的僵尸），
    // 每个 15 秒重连周期都会白跑一遍，还会污染设备列表。
    // 自动清理已内置在 auto_reconnect 里，这里提供手动立即触发的入口。
    if q.get("peers")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false)
    {
        let before_peers = state.peers.read().await.len();
        crate::discover::prune_stale_peers(&state).await;
        let after_peers = state.peers.read().await.len();
        return Json(json!({
            "peers_removed": before_peers - after_peers,
            "peers_remaining": after_peers,
        }))
        .into_response();
    }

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

/// 安排自重启：桌面端延迟 800ms 后重启进程（让 HTTP 响应先发出），安卓返回 false（UI 提示手动重启）。
fn schedule_restart() -> bool {
    #[cfg(target_os = "android")]
    {
        return false;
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
