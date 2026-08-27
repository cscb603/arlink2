/// Windows exe 图标注入（Explorer/任务栏文件图标）。
/// winresource 读 env TARGET 判断目标 triple，macOS→Win 交叉编译（cargo xwin）实证可用。
/// 非 Windows 目标零开销。
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/arlink2.ico");
        res.set("ProductName", "ARLink");
        res.set("FileDescription", "ARLink P2P 传输 · 星TAP");
        res.set("LegalCopyright", "© 2026 星TAP");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winresource 注入失败: {e}");
        }
    }
    println!("cargo:rerun-if-changed=assets/arlink2.ico");
    println!("cargo:rerun-if-changed=build.rs");
}
