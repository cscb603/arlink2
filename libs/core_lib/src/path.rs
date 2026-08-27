use crate::error::Result;
use anyhow::Context;
use std::path::{Path, PathBuf};

/// 获取绝对路径，支持跨平台路径格式化
pub fn get_absolute_path<P: AsRef<Path>>(path: P) -> Result<PathBuf> {
    let path = path.as_ref();
    std::fs::canonicalize(path).with_context(|| format!("无法解析路径: {:?}", path))
}

/// 安全地获取用户目录
pub fn get_home_dir() -> Result<PathBuf> {
    dirs::home_dir().context("无法获取用户主目录")
}

/// 检查路径是否存在且是文件
pub fn is_file_exists<P: AsRef<Path>>(path: P) -> bool {
    path.as_ref().is_file()
}

/// 获取系统标准缓存目录下的应用子目录
///
/// 跨平台映射：
/// - macOS:   `~/Library/Caches/<app_name>/`
/// - Windows: `%LOCALAPPDATA%/<app_name>/cache/`
/// - Linux:   `~/.cache/<app_name>/`
///
/// 目录会被自动创建。返回的 PathBuf 保证存在且可写。
pub fn cache_dir(app_name: &str) -> Result<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        dirs::home_dir()
            .map(|h| h.join("Library").join("Caches"))
            .context("无法获取 macOS 缓存目录")
    } else if cfg!(target_os = "windows") {
        std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|_| {
                dirs::home_dir()
                    .map(|h| h.join("AppData").join("Local"))
                    .ok_or(std::env::VarError::NotPresent)
            })
            .map(|p| p.join(app_name).join("cache"))
            .context("无法获取 Windows 缓存目录")
    } else {
        // Linux / 其他 Unix
        std::env::var("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|_| {
                dirs::home_dir()
                    .map(|h| h.join(".cache"))
                    .ok_or(std::env::VarError::NotPresent)
            })
            .context("无法获取缓存目录")
    }?;

    let dir = if cfg!(target_os = "macos") || cfg!(not(target_os = "windows")) {
        base.join(app_name)
    } else {
        base
    };

    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建缓存目录失败: {:?}", dir))?;
    Ok(dir)
}
