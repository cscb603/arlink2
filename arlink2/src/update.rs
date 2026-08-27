//! Phase 2 (P0-2) 自动更新：后台静默检查 + 校验 + 准备，重启时原子替换。
//!
//! 设计要点（对应蓝图 §3.2，零新增依赖，复用已有 `ureq` + `blake3`）：
//! - 端点可配置：环境变量 `ARLINK_UPDATE_URL`，或 exe 同目录 `update.toml` 的 `endpoint=`。
//!   未配置 → 优雅降级（仅 debug 日志，不报错、不弹窗、不影响启动）。
//! - 个人 / 局域网用途：端点指向硅谷自托管静态文件服务（避 GitHub API 限流），
//!   提供 `latest.json`：`{"version":"x.y.z","url":"https://.../arlink2.exe","blake3":"<hex>"}`。
//! - 检查流程：拉 latest.json → 版本比对 → 下载二进制 → BLAKE3 校验 → 落盘 `arlink2.new`（exe 同目录）。
//! - 提示：仅经 SSE 推 `update_available` 事件，WebUI 顶部横幅提示「重启生效」，用户零点击。
//! - 替换：`apply_pending_update()` 在每次启动早期将 `arlink2.new` 原子替换为自身
//!   （Windows 不能覆盖运行中 exe，故延到下次启动；效果等同蓝图要求的「重启生效」）。

use crate::state::{AppState, SseEvent};
use serde::Deserialize;
use std::io::Read;
use std::sync::Arc;

/// 当前版本（来自 Cargo.toml，编译期注入）。
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Latest {
    version: String,
    url: String,
    #[serde(default)]
    blake3: Option<String>,
}

/// 读取更新端点：环境变量优先，其次 exe 同目录 `update.toml`。
/// 返回 `None` 表示未配置 → 调用方应优雅降级。
fn config_endpoint() -> Option<String> {
    if let Ok(v) = std::env::var("ARLINK_UPDATE_URL") {
        let v = v.trim().trim_end_matches('/').to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            let cfg = dir.join("update.toml");
            if let Ok(s) = std::fs::read_to_string(&cfg) {
                for line in s.lines() {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix("endpoint")
                        && let Some(v) = rest.split('=').nth(1) {
                            let v = v
                                .trim()
                                .trim_matches('"')
                                .trim_end_matches('/')
                                .to_string();
                            if !v.is_empty() {
                                return Some(v);
                            }
                        }
                }
            }
        }
    None
}

/// 简单语义化版本比对：返回 `a > b` 是否成立（支持 `x`、`x.y`、`x.y.z`）。
fn is_newer(a: &str, b: &str) -> bool {
    let pa: Vec<u32> = a.split('.').filter_map(|x| x.parse().ok()).collect();
    let pb: Vec<u32> = b.split('.').filter_map(|x| x.parse().ok()).collect();
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let xa = *pa.get(i).unwrap_or(&0);
        let xb = *pb.get(i).unwrap_or(&0);
        if xa != xb {
            return xa > xb;
        }
    }
    false
}

/// 后台静默检查入口（在 `start_services` 内 `tokio::spawn` 调用）。
///
/// 网络 I/O 为同步阻塞（`ureq`），单独塞进 `spawn_blocking` 以免占住 tokio worker；
/// 该闭包不持有 `AppState`，规避 `IrohNode` 是否 `Send` 的隐患。仅在 async 侧 `emit`。
pub async fn check_and_prepare(state: Arc<AppState>) {
    let endpoint = match config_endpoint() {
        Some(e) => e,
        None => {
            tracing::debug!("[update] 未配置 ARLINK_UPDATE_URL，跳过更新检查（默认关闭）");
            return;
        }
    };
    tracing::info!("[update] 后台检查更新：{endpoint}");
    let checked = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        move || check_network(&endpoint)
    })
    .await;
    match checked {
        Ok(Some((version, url))) => {
            state.emit(SseEvent::new(
                "update_available",
                serde_json::json!({ "version": version, "url": url }),
            ));
            tracing::info!("[update] 新版本 {version} 已就绪，重启生效");
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("[update] 检查任务异常: {e}"),
    }
}

/// 同步网络检查 + 下载 + 校验 + 落盘 pending 文件。返回 `(version, url)` 或 `None`。
fn check_network(endpoint: &str) -> Option<(String, String)> {
    // 1) 拉 latest.json
    let latest_url = format!("{endpoint}/latest.json");
    let resp = match ureq::get(&latest_url).call() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[update] 拉取 latest.json 失败: {e}（跳过本次检查）");
            return None;
        }
    };
    let latest: Latest = match resp.into_json() {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("[update] latest.json 解析失败: {e}（跳过本次检查）");
            return None;
        }
    };
    // 2) 版本比对
    if !is_newer(&latest.version, CURRENT_VERSION) {
        tracing::info!("[update] 当前已是最新 v{CURRENT_VERSION}");
        return None;
    }
    tracing::info!(
        "[update] 发现新版本 {}（当前 {}），开始下载…",
        latest.version,
        CURRENT_VERSION
    );
    // 3) 下载二进制
    let bytes: Vec<u8> = match ureq::get(&latest.url)
        .call()
        .and_then(|r| {
            let mut buf = Vec::new();
            r.into_reader().read_to_end(&mut buf)?;
            Ok(buf)
        }) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("[update] 下载失败: {e}");
            return None;
        }
    };
    // 4) BLAKE3 校验
    if let Some(expected) = &latest.blake3 {
        let got = blake3::hash(&bytes).to_hex().to_string();
        if got != *expected {
            tracing::warn!("[update] 校验失败：期望 {expected}，实际 {got}（丢弃）");
            return None;
        }
    } else {
        tracing::warn!("[update] latest.json 未提供 blake3 校验值，跳过校验直接采用");
    }
    // 5) 落盘 pending 文件（exe 同目录 `arlink2.new`）
    let pending = match std::env::current_exe() {
        Ok(p) => p.with_extension("new"),
        Err(e) => {
            tracing::warn!("[update] 取 exe 路径失败: {e}");
            return None;
        }
    };
    if let Err(e) = std::fs::write(&pending, &bytes) {
        tracing::warn!("[update] 写入 pending 文件失败: {e}");
        return None;
    }
    tracing::info!("[update] 已下载 v{} 至 {}", latest.version, pending.display());
    Some((latest.version, latest.url))
}

/// 启动时原子替换：若检测到 `arlink2.new` 则将其替换为当前 exe。
///
/// Windows 下运行中 exe 不可被覆盖，但可被 rename；故先 rename 当前 exe → `arlink2.bak`，
/// 再把 `arlink2.new` → 当前 exe 名，旧进程继续运行、下次启动即为新版本。
pub fn apply_pending_update() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let pending = exe.with_extension("new");
    if !pending.exists() {
        return;
    }
    tracing::info!("[update] 检测到待应用更新，原子替换中…");
    // 把当前运行中的 exe 改名（释放目录项占用），失败则忽略
    let _ = std::fs::rename(&exe, exe.with_extension("bak"));
    if let Err(e) = std::fs::rename(&pending, &exe) {
        tracing::warn!("[update] 替换失败: {e}（本次保留旧版本，下次重试）");
        // 还原：把 .bak 改回 exe
        let _ = std::fs::rename(exe.with_extension("bak"), &exe);
        return;
    }
    // 替换成功，清理 .bak（占用中可能删不掉，忽略）
    let _ = std::fs::remove_file(exe.with_extension("bak"));
    tracing::info!("[update] 更新已应用，当前运行版本将在下次启动时生效");
}
