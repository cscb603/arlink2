//! WebUI 单页仪表盘（§2.8）。
//!
//! 编译时嵌入 `index.html`，由 `include_str!` 注入二进制（零运行时文件依赖）。
//! 仅在 `webui` feature 下编译。

/// 返回嵌入的 WebUI HTML 页面。
pub async fn index_handler() -> impl axum::response::IntoResponse {
    axum::response::Html(include_str!("../webui/index.html"))
}
