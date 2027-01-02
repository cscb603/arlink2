//! v2.5.11：图片消息发送（缩略图 + 文件管道 + 带 thumb 消息）。
//!
//! WebUI 的 `sendImageFile` 在浏览器里用 canvas 做缩略图；这里是**服务端等价实现**，
//! 供 MCP / CLI（AI 直接调用）复用：
//!   1) 图片文件 → 生成 ≤360px WebP/JPEG data URL 缩略图（image crate）
//!   2) 原图走既有 BLAKE3 文件管道（分片/续传/去重，msg_id 复用）
//!   3) 发带 thumb + file_msg_id 的消息（接收端按 msg_id 懒加载原图）
//!
//! `read_clipboard_image_to`：把系统剪贴板里的图片存成 PNG，供“剪贴板粘贴发送”。
use crate::pipe::TransferTask;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::Arc;

/// 发送一张图片文件给 `to`（设备 key / 设备名）。
///
/// - `display_name` 为空时用文件名。
/// - `delete_after`：发送成功后删除源文件（剪贴板临时图用 true）。
/// - 返回 `(msg_id, 是否带缩略图)`。
pub async fn send_image_file(
    state: &Arc<AppState>,
    to: &str,
    path: &Path,
    display_name: &str,
    delete_after: bool,
) -> Result<(String, bool)> {
    if !path.exists() {
        bail!("文件不存在: {}", path.display());
    }
    if !path.is_file() {
        bail!("不是文件: {}", path.display());
    }
    let name = if display_name.trim().is_empty() {
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "图片".to_string())
    } else {
        display_name.trim().to_string()
    };
    let p2 = path.to_path_buf();
    let thumb = tokio::task::spawn_blocking(move || make_thumb(&p2))
        .await
        .ok()
        .and_then(|r| r.ok());
    let msg_id = uuid::Uuid::new_v4().to_string();
    let task = TransferTask {
        path: path.to_path_buf(),
        to: to.to_string(),
        msg_id: Some(msg_id.clone()),
        compress_force: None,
        delete_after,
        force_send: true, // 显式发送图片：绕过内容去重，避免重复发同一张被静默跳过
    };
    state
        .pipes
        .enqueue(task)
        .await
        .map_err(|e| anyhow::anyhow!("发送队列已满/不可用: {e}"))?;
    match crate::peer::send_message(state, to, &name, thumb.as_deref(), Some(&msg_id)).await {
        Ok(()) => Ok((msg_id, thumb.is_some())),
        Err(e) => {
            // 消息没发出去：把还在队列/传输中的原图任务取消，避免“对方只收到图没有消息”
            state.cancel_transfer(&msg_id).await;
            Err(e).context("图片消息发送失败")
        }
    }
}

/// 生成 ≤360px 的 JPEG data URL 缩略图（≤40KB 目标，超了降质量重编）。
#[cfg(feature = "desktop")]
pub(crate) fn make_thumb(path: &Path) -> Result<String> {
    use base64::Engine as _;
    let img = image::open(path).with_context(|| format!("无法解码图片: {}", path.display()))?;
    let t = img.thumbnail(360, 360);
    let rgb = t.to_rgb8();
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 72);
        enc.encode_image(&rgb)?;
    }
    if buf.len() > 40_000 {
        buf.clear();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 55);
        enc.encode_image(&rgb)?;
    }
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    ))
}

#[cfg(not(feature = "desktop"))]
pub(crate) fn make_thumb(_path: &Path) -> Result<String> {
    bail!("当前平台无服务端图片缩略图能力（image crate 仅桌面端）")
}

/// 把系统剪贴板里的图片存为 PNG 到 `dest`。
///
/// - macOS：`osascript` 读 `clipboard as «class PNGf»` 写文件（剪贴板无图时失败）
/// - Windows：PowerShell `System.Windows.Forms.Clipboard::GetImage()` 保存 PNG（-STA）
/// - 其他平台：不支持
pub fn read_clipboard_image_to(dest: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        fn esc(s: &str) -> String {
            s.replace('\\', "\\\\").replace('"', "\\\"")
        }
        let p = dest.to_string_lossy();
        let script = format!(
            "set theImage to the clipboard as «class PNGf»\n\
             set theFile to open for access POSIX file \"{}\" with write permission\n\
             write theImage to theFile\n\
             close access theFile",
            esc(&p)
        );
        let out = std::process::Command::new("osascript")
            .arg("-e")
            .arg(&script)
            .output()
            .context("执行 osascript 失败")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("剪贴板里没有图片（{}）", err.trim());
        }
        let len = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            let _ = std::fs::remove_file(dest);
            bail!("剪贴板里没有图片");
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
                      Add-Type -AssemblyName System.Drawing; \
                      $i=[System.Windows.Forms.Clipboard]::GetImage(); \
                      if($i -eq $null){exit 2}; \
                      $i.Save($env:ARLINK_CLIP_OUT,[System.Drawing.Imaging.ImageFormat]::Png); \
                      $i.Dispose()";
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
            .env("ARLINK_CLIP_OUT", dest.as_os_str())
            .output()
            .context("执行 PowerShell 失败")?;
        if !out.status.success() {
            let _ = std::fs::remove_file(dest);
            bail!("剪贴板里没有图片");
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = dest;
        bail!("当前平台不支持读取系统剪贴板图片（仅桌面端）")
    }
}
