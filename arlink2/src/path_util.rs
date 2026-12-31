//! 跨平台路径与文件名工具（§2.11）。
//!
//! - 目录解析复用 `core_lib::path`（仅 path feature）。
//! - 文件名清洗 / NFC 归一化 / Windows 非法字符处理在本模块自行实现。

use crate::error::Result;
use anyhow::Context;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// ARLink 的工作根目录：`~/.arlink/`。
///
/// 子目录 `tmp/ cache/` 会自动创建。收件箱放在 `~/Downloads/ARLink/` 方便用户直接找到文件。
#[derive(Debug, Clone)]
pub struct ArDirs {
    /// 根目录 `~/.arlink`。
    pub root: PathBuf,
    /// 接收文件存放目录 `~/Downloads/ARLink/`。
    pub inbox: PathBuf,
    /// 待发送目录（watcher 监听）。
    pub outbox: PathBuf,
    /// 分片临时目录（断点续传）。
    pub tmp: PathBuf,
    /// 通用缓存目录（去重表等）。
    pub cache: PathBuf,
}

impl ArDirs {
    /// 初始化并创建全部子目录。
    ///
    /// 环境变量 `ARLINK_HOME` 可覆盖根目录（默认 `~/.arlink`）——用于同机双实例
    /// 测试（白皮书 §5.2：两实例须各有独立 node_secret.key 才有不同 NodeId）。
    /// 设置后收件箱也移入 `$ARLINK_HOME/inbox`，完全互不干扰；日常使用不感知。
    pub fn init() -> Result<Self> {
        // 优先使用 ARLINK_HOME（Android 上必须设置，因为 dirs::home_dir() 可能返回 None）。
        // 设置后收件箱也移入 $ARLINK_HOME/inbox，完全互不干扰。
        let (root, mut inbox) = match std::env::var("ARLINK_HOME") {
            Ok(custom) if !custom.trim().is_empty() => {
                let root = PathBuf::from(custom.trim());
                let inbox = root.join("inbox");
                (root, inbox)
            }
            _ => {
                // 未设置 ARLINK_HOME 时才需要解析 home 目录（桌面端路径）
                let home = core_lib::path::get_home_dir().context("无法解析用户主目录")?;
                (home.join(".arlink"), home.join("Downloads").join("ARLink"))
            }
        };
        let outbox = root.join("outbox");
        let tmp = root.join("tmp");
        let cache = root.join("cache");
        // v2.5 桌面端：配置文件中的自定义接收目录（优先级低于环境变量）。
        if let Some(custom) = crate::load_inbox_dir(&root) {
            inbox = PathBuf::from(custom);
        }
        // Android：ARLINK_INBOX 环境变量可覆盖收件箱到公共存储目录（如 Download/ARLink/），
        // 否则接收的文件存在应用私有目录，用户在文件管理器中看不到。
        if let Ok(custom_inbox) = std::env::var("ARLINK_INBOX")
            && !custom_inbox.trim().is_empty()
        {
            inbox = PathBuf::from(custom_inbox.trim());
        }
        for d in [&root, &inbox, &outbox, &tmp, &cache] {
            std::fs::create_dir_all(d).with_context(|| format!("创建目录失败: {d:?}"))?;
        }
        Ok(Self {
            root,
            inbox,
            outbox,
            tmp,
            cache,
        })
    }

    /// 初始化并创建全部子目录，支持自定义收件箱路径（Android 专用）。
    ///
    /// Android 上接收的文件必须存到公共存储目录（如 `Download/ARLink/`），
    /// 用户才能在文件管理器中看到。应用私有目录其他应用无法访问。
    ///
    /// `inbox_override` 为 `Some` 时覆盖默认收件箱路径；为 `None` 时行为同 `init()`。
    pub fn init_with_inbox(inbox_override: Option<&Path>) -> Result<Self> {
        let (root, mut inbox) = match std::env::var("ARLINK_HOME") {
            Ok(custom) if !custom.trim().is_empty() => {
                let root = PathBuf::from(custom.trim());
                let inbox = root.join("inbox");
                (root, inbox)
            }
            _ => {
                let home = core_lib::path::get_home_dir().context("无法解析用户主目录")?;
                (home.join(".arlink"), home.join("Downloads").join("ARLink"))
            }
        };
        // Android：覆盖收件箱到公共存储目录
        if let Some(custom_inbox) = inbox_override {
            inbox = custom_inbox.to_path_buf();
        }
        let outbox = root.join("outbox");
        let tmp = root.join("tmp");
        let cache = root.join("cache");
        for d in [&root, &inbox, &outbox, &tmp, &cache] {
            std::fs::create_dir_all(d).with_context(|| format!("创建目录失败: {d:?}"))?;
        }
        Ok(Self {
            root,
            inbox,
            outbox,
            tmp,
            cache,
        })
    }

    /// 某次传输的分片临时目录：`tmp/{msg_id}/`。
    pub fn tmp_for(&self, msg_id: &str) -> PathBuf {
        self.tmp.join(sanitize_component(msg_id))
    }

    /// 获取收件箱中唯一的文件路径（处理文件名冲突，如 `照片 2.jpg`）。
    pub fn unique_inbox_path(&self, filename: &str) -> PathBuf {
        let clean = sanitize_filename(filename);
        let base = self.inbox.join(&clean);
        if !base.exists() {
            return base;
        }
        let stem = std::path::Path::new(&clean)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let ext = std::path::Path::new(&clean)
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        for i in 1..1000 {
            let candidate =
                self.inbox
                    .join(format!("{} ({}).{}", stem, i, ext.trim_start_matches('.')));
            if !candidate.exists() {
                return candidate;
            }
        }
        // 极端冲突：加时间戳
        self.inbox.join(format!(
            "{}_{}{}",
            stem,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            ext
        ))
    }

    /// 获取收件箱中唯一的**目录**路径（文件夹接收解包用）。
    ///
    /// 与 `unique_inbox_path` 分开实现：目录没有扩展名，直接 `夹名 (1)` 递增，
    /// 避免文件版拼出 `夹名 (1).` 结尾点（Windows 不允许文件名以点结尾）。
    pub fn unique_inbox_dir(&self, dirname: &str) -> PathBuf {
        let clean = sanitize_filename(dirname);
        let base = self.inbox.join(&clean);
        if !base.exists() {
            return base;
        }
        for i in 1..1000 {
            let candidate = self.inbox.join(format!("{clean} ({i})"));
            if !candidate.exists() {
                return candidate;
            }
        }
        self.inbox.join(format!(
            "{clean}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ))
    }
}

/// Windows 非法字符集合。
const WIN_ILLEGAL: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

/// 清洗单个文件名（不含路径分隔）。
///
/// 规则（§2.11）：
/// 1. 全链路 UTF-8，统一 NFC 归一化（修复 Mac NFD 中文乱码）。
/// 2. Windows 非法字符 `\ / : * ? " < > |` 替换为 `_`。
/// 3. 去除控制字符与首尾空白 / 点。
/// 4. 字节长度截断到 255（保留 UTF-8 边界）。
/// 5. 空结果回退为 `unnamed`。
pub fn sanitize_filename(raw: &str) -> String {
    // NFC 归一化
    let nfc: String = raw.nfc().collect();
    let mut out = String::with_capacity(nfc.len());
    for ch in nfc.chars() {
        if WIN_ILLEGAL.contains(&ch) || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    // 去首尾空白与点（Windows 不允许文件名以点/空格结尾）
    let trimmed = out.trim().trim_matches('.').trim();
    let mut result = trimmed.to_string();
    if result.is_empty() {
        return "unnamed".to_string();
    }
    truncate_bytes(&mut result, 255);
    result
}

/// 清洗用作目录名的组件（如 msg_id），更严格，仅保留字母数字与 `-_`。
pub fn sanitize_component(raw: &str) -> String {
    let nfc: String = raw.nfc().collect();
    let cleaned: String = nfc
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "id".to_string()
    } else {
        let mut s = trimmed.to_string();
        truncate_bytes(&mut s, 128);
        s
    }
}

/// 按字节上限截断字符串，保证不切断 UTF-8 字符。
fn truncate_bytes(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

/// 校验目录是否可写（尝试创建并删除探针文件）。
pub fn check_writable(dir: &Path) -> Result<()> {
    let probe = dir.join(".arlink_write_probe");
    std::fs::write(&probe, b"ok").with_context(|| format!("目录不可写: {dir:?}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn illegal_chars_replaced() {
        assert_eq!(sanitize_filename("a/b:c*d?.txt"), "a_b_c_d_.txt");
    }

    #[test]
    fn empty_becomes_unnamed() {
        assert_eq!(sanitize_filename("   "), "unnamed");
        assert_eq!(sanitize_filename("..."), "unnamed");
    }

    #[test]
    fn chinese_preserved_and_nfc() {
        // NFD 输入（分解形式）应被归一化为 NFC，且中文保留
        let nfd = "café";
        let out = sanitize_filename(nfd);
        assert!(out.contains("caf"));
        assert_eq!(sanitize_filename("测试文件.jpg"), "测试文件.jpg");
    }

    #[test]
    fn component_only_alnum() {
        assert_eq!(sanitize_component("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_component("abc-123_DEF"), "abc-123_DEF");
    }

    #[test]
    fn byte_truncation_keeps_boundary() {
        let long = "中".repeat(200); // 每个 3 字节 => 600 字节
        let out = sanitize_filename(&long);
        assert!(out.len() <= 255);
        // 不应 panic，且是合法 UTF-8（能再次统计字符）
        assert!(out.chars().count() <= 85);
    }
}
