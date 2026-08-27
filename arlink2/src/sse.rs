//! SSE 事件推送（§2.9）：基于 `broadcast` 通道的服务器推送事件。
//!
//! 监听 `state.sse` 广播，断线订阅自动重放 catchup 事件。
//!
//! 仅在 `webui` feature 下编译。

use crate::state::AppState;
use axum::extract::State;
use std::convert::Infallible;
use std::sync::Arc;

/// SSE 端点：订阅全局事件广播，推送至浏览器 / AI 客户端。
pub async fn sse_handler(
    State(state): State<Arc<AppState>>,
) -> axum::response::sse::Sse<
    impl futures_core::Stream<Item = Result<axum::response::sse::Event, Infallible>>,
> {
    let rx = state.sse.subscribe();
    let stream = async_stream::stream! {
        let mut rx = rx;
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let data = serde_json::to_string(&ev.data).unwrap_or_default();
                    yield Ok(axum::response::sse::Event::default()
                        .event(ev.event)
                        .data(data));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    yield Ok(axum::response::sse::Event::default()
                        .event("catchup")
                        .data(format!("lost {n} events")));
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    axum::response::sse::Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text("ping"),
    )
}
