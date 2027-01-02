//! 系统剪贴板写入（v2.5.11）：接收端「📋 复制」按钮 + AI 工具共用。
//!
//! 支持三种类型：
//! - `text`  → 纯文本
//! - `image` → 图片数据（粘贴到聊天/文档可直接出图）
//! - `file`  → 文件引用（Finder/资源管理器里可直接 ⌘V/粘贴文件）
//!
//! 桌面端用系统自带工具实现（零新依赖）：
//! - macOS：`pbcopy`（文本）、`osascript set the clipboard to ...`（图片/文件）
//! - Windows：PowerShell `Set-Clipboard` / `System.Windows.Forms.Clipboard`（-STA）
//! - Android：走 App 内 Kotlin 桥 `ARLinkAndroid.copyToClipboard()`，不经过本模块。
use anyhow::{Result, bail};

/// 桌面端是否支持系统剪贴板写入。
pub fn supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

/// 按扩展名判断是否图片。
pub fn is_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".heic", ".heif", ".avif",
    ]
    .iter()
    .any(|e| lower.ends_with(e))
}

/// 写入系统剪贴板。
///
/// `kind`：`text` / `image` / `file`；空或 `auto` 时按 `path` 自动判定（有路径→图片/文件，否则文本）。
/// 返回给用户看的结果文案。
pub fn copy(kind: &str, text: &str, path: &str) -> Result<String> {
    let k = match kind.trim() {
        "" | "auto" => {
            if !path.is_empty() && is_image_path(path) {
                "image"
            } else if !path.is_empty() {
                "file"
            } else {
                "text"
            }
        }
        other => other,
    };
    match k {
        "text" => {
            if text.is_empty() {
                bail!("缺少要复制的文本");
            }
            copy_impl("text", text, "")?;
            Ok("已复制文字到剪贴板".to_string())
        }
        "image" | "file" => {
            if path.is_empty() {
                bail!("缺少文件路径");
            }
            if !std::path::Path::new(path).exists() {
                bail!("文件不存在: {path}");
            }
            copy_impl(k, "", path)?;
            Ok(if k == "image" {
                "已复制图片到剪贴板，可直接粘贴".to_string()
            } else {
                "已复制文件到剪贴板，可直接粘贴".to_string()
            })
        }
        other => bail!("不支持的复制类型: {other}（支持 text / image / file）"),
    }
}

// ── macOS ──────────────────────────────────────────────
#[cfg(target_os = "macos")]
fn copy_impl(kind: &str, text: &str, path: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn esc(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }
    fn osa(script: &str) -> Result<()> {
        let out = Command::new("osascript").arg("-e").arg(script).output()?;
        if !out.status.success() {
            bail!(
                "osascript 失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    match kind {
        "text" => {
            let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn()?;
            child
                .stdin
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("pbcopy stdin 不可用"))?
                .write_all(text.as_bytes())?;
            let st = child.wait()?;
            if !st.success() {
                bail!("pbcopy 失败");
            }
        }
        "image" => {
            // PNG 直接用 «class PNGf»；JPEG 用 JPEG picture；
            // 其余（webp/heic/bmp/gif/tiff…）先用 sips 转 PNG 再用 PNGf，保证粘贴兼容。
            let lower = path.to_ascii_lowercase();
            if lower.ends_with(".png") {
                osa(&format!(
                    "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
                    esc(path)
                ))?;
            } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                osa(&format!(
                    "set the clipboard to (read (POSIX file \"{}\") as JPEG picture)",
                    esc(path)
                ))?;
            } else {
                let tmp = std::env::temp_dir()
                    .join(format!("arlink_clip_{}.png", uuid::Uuid::new_v4().simple()));
                let st = Command::new("sips")
                    .args(["-s", "format", "png", path, "--out"])
                    .arg(&tmp)
                    .output()?;
                if !st.status.success() {
                    let _ = std::fs::remove_file(&tmp);
                    bail!("图片格式转换失败（sips 不支持该格式）");
                }
                let r = osa(&format!(
                    "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
                    esc(&tmp.to_string_lossy())
                ));
                let _ = std::fs::remove_file(&tmp);
                r?;
            }
        }
        "file" => {
            // POSIX file → 剪贴板里是文件引用（Finder 可 ⌘V 粘贴这个文件）
            osa(&format!(
                "set the clipboard to (POSIX file \"{}\")",
                esc(path)
            ))?;
        }
        other => bail!("不支持的复制类型: {other}"),
    }
    Ok(())
}

// ── Windows ────────────────────────────────────────────
#[cfg(target_os = "windows")]
fn copy_impl(kind: &str, text: &str, path: &str) -> Result<()> {
    use std::process::Command;

    let run_ps = |script: &str, env_key: &str, env_val: &str| -> Result<()> {
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script]);
        if !env_key.is_empty() {
            cmd.env(env_key, env_val);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            bail!(
                "PowerShell 失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    };

    match kind {
        "text" => {
            // Set-Clipboard 是 PowerShell 5.1+ 内置；文本经环境变量传入，避免命令行转义问题
            run_ps(
                "Set-Clipboard -Value $env:ARLINK_CLIP_TEXT",
                "ARLINK_CLIP_TEXT",
                text,
            )?;
        }
        "image" => {
            run_ps(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 Add-Type -AssemblyName System.Drawing; \
                 $img=[System.Drawing.Image]::FromFile($env:ARLINK_CLIP_PATH); \
                 [System.Windows.Forms.Clipboard]::SetImage($img); \
                 $img.Dispose()",
                "ARLINK_CLIP_PATH",
                path,
            )?;
        }
        "file" => {
            run_ps(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $c=New-Object System.Collections.Specialized.StringCollection; \
                 [void]$c.Add($env:ARLINK_CLIP_PATH); \
                 [System.Windows.Forms.Clipboard]::SetFileDropList($c)",
                "ARLINK_CLIP_PATH",
                path,
            )?;
        }
        other => bail!("不支持的复制类型: {other}"),
    }
    Ok(())
}

// ── 其他平台（Android 等）：前端走 Kotlin 桥，不经这里 ──
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn copy_impl(_kind: &str, _text: &str, _path: &str) -> Result<()> {
    bail!("当前平台不支持系统剪贴板写入，请在 App 内使用「📋 复制」按钮")
}
