//! WebUI 单页仪表盘（§2.8）。
//!
//! 编译时嵌入 `index.html`，由 `include_str!` 注入二进制（零运行时文件依赖）。
//! 仅在 `webui` feature 下编译。

use crate::state::AppState;
use axum::extract::State;
use std::sync::Arc;

/// 返回嵌入的 WebUI HTML 页面。
/// 服务器端直接把 node_id / pairing_code 烤进 HTML，避免 WRY 跳转时 URL 参数丢失。
pub async fn index_handler(
    State(state): State<Arc<AppState>>,
) -> impl axum::response::IntoResponse {
    let html = include_str!("../webui/index.html")
        .replace("__SERVER_NODE_ID__", state.iroh.node_id())
        .replace("__SERVER_CODE__", &state.pairing_code);
    // v2.2.5：必须显式声明 charset=utf-8，否则 wry/WRWebView 默认按 Latin1 解码，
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
