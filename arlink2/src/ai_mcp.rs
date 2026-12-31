//! ARLink AI 通信层 — MCP Server 薄壳。
//!
//! 独立端口运行（默认 8222），不干扰 WebUI / HTTP API 路由。
//! 复用 core_lib::mcp 暴露 5 个 Tool，WorkBuddy 等 MCP 客户端自动发现调用。

use crate::pipe::TransferTask;
use crate::state::AppState;
use core_lib::mcp::axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use core_lib::mcp::{McpServer, Tool};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// 在独立端口启动 MCP 服务（由 start_services spawn）。
pub async fn serve_mcp(state: Arc<AppState>, port: u16) -> anyhow::Result<()> {
    let biz = Router::new()
        .route("/send_message", post(handle_send_message))
        .route("/send_file", post(handle_send_file))
        .route("/check_inbox", post(handle_check_inbox))
        .route("/list_peers", get(handle_list_peers))
        .route("/get_alias", post(handle_get_alias))
        .route("/agent_recv", post(handle_agent_recv))
        .route("/agent_ack", post(handle_agent_ack))
        .with_state(state.clone());

    let send_msg_schema = json!({
        "type": "object",
        "properties": {
            "target": {"type": "string", "description": "目标设备 key (ip:port)"},
            "text":   {"type": "string", "description": "消息文本内容"}
        },
        "required": ["target", "text"]
    });
    let send_file_schema = json!({
        "type": "object",
        "properties": {
            "target":    {"type": "string", "description": "目标设备 key (ip:port)"},
            "file_path": {"type": "string", "description": "本地文件绝对路径"}
        },
        "required": ["target", "file_path"]
    });
    let inbox_schema = json!({
        "type": "object",
        "properties": {
            "since": {"type": "integer", "description": "游标值，只返回之后的新消息（首次填 0）"}
        }
    });
    let peers_schema = json!({
        "type": "object",
        "properties": {}
    });
    let alias_schema = json!({
        "type": "object",
        "properties": {
            "device_key": {"type": "string", "description": "设备 key (ip:port)"}
        },
        "required": ["device_key"]
    });
    let agent_recv_schema = json!({
        "type": "object",
        "properties": {
            "since": {"type": "integer", "description": "游标值，只返回之后的新 AI 互通消息（首次填 0）"}
        }
    });
    let agent_ack_schema = json!({
        "type": "object",
        "properties": {
            "msg_id": {"type": "string", "description": "要标记已读的原消息 msg_id"}
        },
        "required": ["msg_id"]
    });

    McpServer::new(
        "arlink-ai",
        env!("CARGO_PKG_VERSION"),
        "ARLink AI 通信层：Mac-Win 间收发消息/文件。用法：先 arlink_list_peers 拿在线设备的 key 作为 target，再 arlink_send_message/send_file 发送；收消息用 arlink_check_inbox（首次 since=0，之后传上次返回的 latest_cursor 只取新消息）。全部 HTTP JSON，无弹窗无交互。统一响应信封：成功 {schema_version,status:\"ok\",data:{...}}，失败 {schema_version,status:\"error\",error:\"...\"}；先判 status 再取 data/error。",
    )
    .tool(Tool::new(
        "arlink_send_message",
        "发送文本消息到目标设备。对端 AI 查收件箱即可收到。",
        send_msg_schema,
    ))
    .tool(Tool::new(
        "arlink_send_file",
        "发送本地文件到目标设备。对端 AI 查收件箱可收到文件条目。",
        send_file_schema,
    ))
    .tool(Tool::new(
        "arlink_check_inbox",
        "增量查询收件箱。since=0 返回全部，之后传返回的最新 cursor 值只查新消息。",
        inbox_schema,
    ))
    .tool(Tool::new(
        "arlink_list_peers",
        "列出当前在线且 Token 匹配的对端设备。",
        peers_schema,
    ))
    .tool(Tool::new(
        "arlink_get_alias",
        "查询某个设备 key 的别名。没设别名返回空字符串。",
        alias_schema,
    ))
    .tool(Tool::new(
        "arlink_agent_recv",
        "增量查询 AI 互通日志（文本/AI 帧落盘记录）。since=0 返回全部，之后传返回的最新 cursor 只查新消息。供 AI 可靠轮询对端消息，无需依赖 SSE。",
        agent_recv_schema,
    ))
    .tool(Tool::new(
        "arlink_agent_ack",
        "标记某条 AI 互通消息为已读，向对端回执。body 传 msg_id。",
        agent_ack_schema,
    ))
    .merge(biz)
    .serve("127.0.0.1", port)
    .await
}

// ── 统一 JSON 信封（工业级 AI 契约）──
// 所有 AI 面向的响应（MCP + CLI 代理）统一结构，通用 AI 用同一套逻辑判断成败：
//   成功: {"schema_version":"1.0","status":"ok","data":{...}}
//   失败: {"schema_version":"1.0","status":"error","error":"..."}
const SCHEMA_VERSION: &str = "1.0";

fn ok(data: Value) -> Json<Value> {
    Json(json!({"schema_version": SCHEMA_VERSION, "status": "ok", "data": data}))
}

fn err(msg: impl Into<String>) -> Json<Value> {
    Json(json!({"schema_version": SCHEMA_VERSION, "status": "error", "error": msg.into()}))
}

// ── Handler 实现 ──

/// POST /send_message
async fn handle_send_message(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let target = body.get("target").and_then(|v| v.as_str()).unwrap_or("");
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if target.is_empty() || text.is_empty() {
        return err("target 和 text 不能为空");
    }
    match crate::peer::send_message(&state, target, text, None, None).await {
        Ok(()) => ok(json!({})),
        Err(e) => err(e.to_string()),
    }
}

/// POST /send_file
async fn handle_send_file(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let target = body.get("target").and_then(|v| v.as_str()).unwrap_or("");
    let file_path = body.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
    if target.is_empty() || file_path.is_empty() {
        return err("target 和 file_path 不能为空");
    }
    let path = std::path::Path::new(file_path);
    if !path.exists() {
        return err(format!("文件不存在: {file_path}"));
    }
    let task = TransferTask {
        path: path.to_path_buf(),
        to: target.to_string(),
        msg_id: Some(uuid::Uuid::new_v4().to_string()),
        compress_force: None,
        delete_after: false,
        force_send: false,
    };
    match crate::peer::send_file(&state, &task).await {
        Ok(()) => ok(json!({"msg_id": task.msg_id.unwrap_or_default()})),
        Err(e) => err(e.to_string()),
    }
}

/// POST /check_inbox — 增量收件箱查询
async fn handle_check_inbox(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let since = body.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
    let messages = state.query_inbox(since).await;
    let latest_cursor = state
        .inbox_cursor
        .load(std::sync::atomic::Ordering::Relaxed);
    ok(json!({"messages": messages, "latest_cursor": latest_cursor}))
}

/// GET /list_peers — 列出在线设备
async fn handle_list_peers(State(state): State<Arc<AppState>>) -> Json<Value> {
    let peers = state.peers.read().await;
    let list: Vec<Value> = peers
        .values()
        .filter(|p| p.token_ok)
        .map(|p| {
            json!({
                "key": p.key(),
                "device": p.device,
                "hostname": p.hostname,
                "ip": p.ip.to_string(),
                "online": p.online,
            })
        })
        .collect();
    ok(json!({"peers": list}))
}

/// POST /get_alias — 查别名
async fn handle_get_alias(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let key = body
        .get("device_key")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if key.is_empty() {
        return err("device_key 不能为空");
    }
    let alias = read_alias(&state, key).await;
    ok(json!({"device_key": key, "alias": alias}))
}

/// POST /agent_recv — 增量查询 AI 互通日志（落盘文本/AI 帧）
async fn handle_agent_recv(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let since = body.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
    let messages = state.query_agent_log(since).await;
    let latest_cursor = state
        .agent_cursor
        .load(std::sync::atomic::Ordering::Relaxed);
    ok(json!({"messages": messages, "latest_cursor": latest_cursor}))
}

/// POST /agent_ack — 标记已读（本地记录回执）
async fn handle_agent_ack(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let msg_id = body.get("msg_id").and_then(|v| v.as_str()).unwrap_or("");
    if msg_id.is_empty() {
        return err("msg_id 不能为空");
    }
    state
        .push_agent_log(crate::state::LogEntry {
            msg_id: uuid::Uuid::new_v4().to_string(),
            from_device: state.device.clone(),
            to_device: state.device.clone(),
            ts: chrono::Utc::now().timestamp(),
            kind: "read".to_string(),
            reply_to: Some(msg_id.to_string()),
            body: String::new(),
            thumb: None,
            cursor: 0,
        })
        .await;
    ok(json!({"acked": msg_id}))
}

async fn read_alias(state: &Arc<AppState>, key: &str) -> String {
    let path = state.dirs.root.join("aliases.json");
    let data = match tokio::fs::read_to_string(&path).await {
        Ok(s) => s,
        Err(_) => return String::new(),
    };
    let map: HashMap<String, String> = match serde_json::from_str(&data) {
        Ok(m) => m,
        Err(_) => return String::new(),
    };
    map.get(key).cloned().unwrap_or_default()
}
