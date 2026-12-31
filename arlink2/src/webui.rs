//! WebUI 单页仪表盘（§2.8）。
//!
//! 编译时嵌入 `index.html`，由 `include_str!` 注入二进制（零运行时文件依赖）。
//! 仅在 `webui` feature 下编译。

use crate::state::AppState;
use axum::extract::{ConnectInfo, State};
use std::net::SocketAddr;
use std::sync::Arc;

/// 返回嵌入的 WebUI HTML 页面。
///
/// 服务器端直接把 node_id / pairing_code 烤进 HTML，避免 WRY 跳转时 URL 参数丢失。
///
/// **Token 注入（安卓端必需）**：安卓 WebView 是 `loadUrl("http://127.0.0.1:8221/")`
/// ——不带任何参数，导致前端 `TOKEN=''`，所有 `/api/*` 全部 401，设备列表永远空白
/// （页面本身免 Token 能打开，表现为「能进界面但一个设备都没有」）。
/// 这里把 Token 烤进 HTML 兜底，**且仅限本机回环访问**才注入，不向局域网泄露凭据。
pub async fn index_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> impl axum::response::IntoResponse {
    let token_for_local = if addr.ip().is_loopback() {
        state.token.as_str()
    } else {
        ""
    };
    let html = include_str!("../webui/index.html")
        .replace("__SERVER_NODE_ID__", state.iroh.node_id())
        .replace("__SERVER_CODE__", &state.pairing_code)
        .replace("__SERVER_TOKEN__", token_for_local);
    // v2.2.5：必须显式声明 charset=utf-8，否则 WebView 默认按 Latin1 解码，
    // 导致中文 JSON 内容全部乱码（表现为 "闛氳俊瀹佃細..."）。
    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html,
    )
}
