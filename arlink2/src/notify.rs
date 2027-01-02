//! 接收端「新文件到达」原生提示（v2.5.11）。
//!
//! 触发点：`peer.rs::finalize_into_inbox` 落盘成功并推 `new_file` 之后。
//! 不依赖 WebUI 存活——手机 App 在后台/锁屏、电脑窗口没打开时也能提示。
//!
//! - **Android**：JNI → Kotlin `ArLinkNotify.onFileReceived` → 系统通知（声音+震动）
//!   + MediaStore 递归扫描（图片/文件夹内照片进相册）。
//! - **macOS**：`osascript display notification` 发通知中心提示（标题 ARLink）。
//! - **Windows / 其他**：暂无系统级通知（应用内气泡 + 页面提示已覆盖）。
use std::path::Path;

/// 落盘成功后调用（任意线程，fire-and-forget，永不 panic）。
pub fn file_received(path: &Path, filename: &str, from: &str, is_dir: bool, is_image: bool) {
    #[cfg(target_os = "android")]
    {
        crate::android::notify_file_received(path, filename, from, is_dir, is_image);
    }
    #[cfg(target_os = "macos")]
    {
        let kind = if is_dir {
            "文件夹"
        } else if is_image {
            "图片"
        } else {
            "文件"
        };
        let from_txt = if from.trim().is_empty() {
            "对端"
        } else {
            from
        };
        let msg = format!("收到来自 {from_txt} 的{kind}：{filename}");
        let script = format!(
            "display notification \"{}\" with title \"ARLink\"",
            escape_applescript(&msg)
        );
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .spawn();
        let _ = path;
    }
    #[cfg(not(any(target_os = "android", target_os = "macos")))]
    {
        let _ = (path, filename, from, is_dir, is_image);
    }
}

/// 平台是否有系统级通知（供 /api/selftest 报告）。
pub fn native_notify_supported() -> bool {
    cfg!(any(target_os = "android", target_os = "macos"))
}

/// AppleScript 字符串字面量转义（`\` 与 `"`）。
#[cfg(target_os = "macos")]
fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
