//! 本地无头测试服务器：启动 ARLink 核心服务，用于本地集成测试
//! 用法: cargo run --bin test_server --no-default-features --features "webui,snapshot,netprobe" -- /tmp/arlink-test-home

use arlink2::run_headless;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let home_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/arlink-test-home".to_string());
    println!("test_server: starting with home={}", home_dir);
    run_headless(&home_dir, None).await?;
    Ok(())
}
