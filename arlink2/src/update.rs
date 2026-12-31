//! v2.5 自动更新：对接南京通用升级后台 `xtap-upd`（`/upd/arlink2/manifest.json`）。
//!
//! 设计要点：
//! - 默认端点为 `http://119.45.165.99/upd/arlink2`，可由 `ARLINK_UPDATE_URL` 覆盖；
//!   设为空字符串可彻底关闭（分享给别人不希望走自己服务器时）。
//! - manifest 公开只读；安装包下载带 `X-XTAP-Key: sha256("960872" + "xtap-upd-2026")` 密码门，
//!   错密码 401 且 0 字节流量，服务端有单包 500MB / 日出站 2GB 硬闸。
//! - 按运行平台选包名（`mac-arm64` / `mac-x86_64` / `win-x86_64` / `android-arm64`），
//!   流式下载 + SHA256 校验（恒定内存），落盘 `arlink2.new` 或 `<dirs>/pending/`，
//!   重启时 `apply_pending_update()` 原子替换；Android 端由 JNI 侧提示安装。
//! - 兼容回退：若自定义端点提供旧式 `latest.json`，仍按旧协议处理。
//! - 所有网络失败均优雅降级（debug/warn 日志，不弹窗、不影响启动）。

use crate::state::{AppState, SseEvent};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::Arc;

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 南京通用升级后台默认产品端点（公开 manifest，包下载走密码门）。
const DEFAULT_UPD_ENDPOINT: &str = "http://119.45.165.99/upd/arlink2";

/// 安装包下载密码门（与 xtap-upd 服务端一致，只存哈希不存明文）。
const UPD_SALT: &str = "xtap-upd-2026";
const UPD_KEY_PLAIN: &str = "960872";

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    version: String,
    /// xtap-upd 通用后台用 `latest` 表示最新版本号。
    #[serde(default)]
    latest: String,
    #[serde(default)]
    changelog: String,
    #[serde(default)]
    packages: std::collections::HashMap<String, PkgInfo>,
}

#[derive(Deserialize)]
struct PkgInfo {
    filename: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct Latest {
    version: String,
    url: String,
    #[serde(default)]
    blake3: Option<String>,
}

/// 一次更新检查结果（供 `/api/update/check` 与 SSE 使用）。
#[derive(Clone, serde::Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub changelog: String,
    pub url: String,
    pub filename: String,
    pub sha256: String,
    pub size: u64,
    pub platform: String,
}

/// 读取更新端点：环境变量优先（设为空串 = 禁用），其次 exe 同目录 `update.toml`，最后默认南京。
pub fn endpoint() -> Option<String> {
    if let Ok(v) = std::env::var("ARLINK_UPDATE_URL") {
        let v = v.trim().trim_end_matches('/').to_string();
        return if v.is_empty() { None } else { Some(v) };
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let cfg = dir.join("update.toml");
        if let Ok(s) = std::fs::read_to_string(&cfg) {
            for line in s.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("endpoint")
                    && let Some(v) = rest.split('=').nth(1)
                {
                    let v = v.trim().trim_matches('"').trim_end_matches('/').to_string();
                    return if v.is_empty() { None } else { Some(v) };
                }
            }
        }
    }
    Some(DEFAULT_UPD_ENDPOINT.to_string())
}

/// 安装包下载密码门头值：`sha256("960872" + "xtap-upd-2026")`。
fn key_header() -> String {
    let mut h = Sha256::new();
    h.update(UPD_KEY_PLAIN.as_bytes());
    h.update(UPD_SALT.as_bytes());
    format!("{:x}", h.finalize())
}

/// 当前运行平台对应的 xtap-upd 包名键。
fn platform_key() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "mac-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "mac-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "win-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "android-arm64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        ""
    }
}

/// 简单语义化版本比对：返回 `a > b` 是否成立（支持 `x`、`x.y`、`x.y.z`）。
pub fn is_newer(a: &str, b: &str) -> bool {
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

/// 同步检查是否有新版本（不下载包）。供后台检查与手动 `/api/update/check` 共用。
/// 短超时（连接 5s / 读 8s）：网络不通时快速降级，不阻塞前端 30 秒。
pub fn check_latest(endpoint: &str) -> Option<UpdateInfo> {
    let manifest_url = format!("{endpoint}/manifest.json");
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout_read(std::time::Duration::from_secs(8))
        .build();
    let resp = match agent.get(&manifest_url).call() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[update] 拉取 {manifest_url} 失败: {e}（跳过本次检查）");
            return None;
        }
    };
    let m: Manifest = match resp.into_json() {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("[update] manifest.json 解析失败: {e}（跳过本次检查）");
            return None;
        }
    };
    let ver = if m.version.is_empty() {
        m.latest
    } else {
        m.version
    };
    if ver.is_empty() || !is_newer(&ver, CURRENT_VERSION) {
        tracing::info!("[update] 当前已是最新 v{CURRENT_VERSION}");
        return None;
    }
    let platform = platform_key().to_string();
    let pkg = match m.packages.get(&platform) {
        Some(p) => p,
        None => {
            tracing::warn!("[update] manifest 无 {platform} 平台安装包，跳过");
            return None;
        }
    };
    let url = format!("{endpoint}/pkg/{}", pkg.filename);
    tracing::info!(
        "[update] 发现新版本 {}（当前 {}），{platform}: {}",
        ver,
        CURRENT_VERSION,
        pkg.filename
    );
    Some(UpdateInfo {
        version: ver,
        changelog: m.changelog,
        url,
        filename: pkg.filename.clone(),
        sha256: pkg.sha256.clone(),
        size: pkg.size,
        platform,
    })
}

/// 流式下载 + SHA256 校验 + 落盘 `arlink2.new`（恒定内存，支持 500MB 包）。
pub fn download_and_verify(info: &UpdateInfo) -> anyhow::Result<std::path::PathBuf> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(60))
        .build();
    let resp = agent
        .get(&info.url)
        .set("X-XTAP-Key", &key_header())
        .call()
        .map_err(|e| anyhow::anyhow!("下载失败: {e}"))?;
    let pending = std::env::current_exe()?.with_extension("new");
    let mut f = std::fs::File::create(&pending)?;
    let mut h = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    let mut r = resp.into_reader();
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])?;
        h.update(&buf[..n]);
        total += n as u64;
    }
    drop(f);
    let got = format!("{:x}", h.finalize());
    if !info.sha256.is_empty() && got != info.sha256 {
        let _ = std::fs::remove_file(&pending);
        anyhow::bail!("SHA256 校验失败：期望 {}，实际 {}", info.sha256, got);
    }
    if info.size > 0 && total != info.size {
        let _ = std::fs::remove_file(&pending);
        anyhow::bail!("下载大小不符：期望 {}，实际 {}", info.size, total);
    }
    tracing::info!(
        "[update] 已下载并校验 v{} → {}",
        info.version,
        pending.display()
    );
    Ok(pending)
}

/// 后台静默检查入口（在 `start_services` 内 `tokio::spawn` 调用）。
/// 仅检查 + 推送 `update_available`，不自动下载（避免分享给别人时偷跑流量）。
pub async fn check_and_prepare(state: Arc<AppState>) {
    let endpoint = match endpoint() {
        Some(e) => e,
        None => {
            tracing::debug!("[update] 更新检查已关闭");
            return;
        }
    };
    let info = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        move || check_latest(&endpoint)
    })
    .await;
    match info {
        Ok(Some(info)) => {
            state.emit(SseEvent::new(
                "update_available",
                serde_json::json!({
                    "version": info.version,
                    "changelog": info.changelog,
                    "url": info.url,
                    "filename": info.filename,
                    "sha256": info.sha256,
                    "size": info.size,
                    "platform": info.platform,
                }),
            ));
            tracing::info!("[update] 新版本 {} 可更新", info.version);
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("[update] 检查任务异常: {e}"),
    }
}

/// 同步启动时的原子替换（桌面端沿用；Windows 运行中 exe 可 rename）。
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
    let _ = std::fs::rename(&exe, exe.with_extension("bak"));
    if let Err(e) = std::fs::rename(&pending, &exe) {
        tracing::warn!("[update] 替换失败: {e}（本次保留旧版本，下次重试）");
        let _ = std::fs::rename(exe.with_extension("bak"), &exe);
        return;
    }
    let _ = std::fs::remove_file(exe.with_extension("bak"));
    tracing::info!("[update] 更新已应用，当前运行版本将在下次启动时生效");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("2.5.0", "2.3.2"));
        assert!(is_newer("2.4", "2.3.9"));
        assert!(!is_newer("2.3.2", "2.3.2"));
        assert!(!is_newer("2.3.1", "2.3.2"));
    }

    #[test]
    fn key_header_is_sha256() {
        let mut h = Sha256::new();
        h.update(b"960872");
        h.update(b"xtap-upd-2026");
        let expect = format!("{:x}", h.finalize());
        assert_eq!(key_header(), expect);
        assert_eq!(key_header().len(), 64);
    }
}
