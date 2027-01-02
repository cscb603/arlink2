//! ARLink 核心库（lib target）。
//!
//! 双用途：
//! - 桌面端 bin（src/main.rs）通过 `use arlink2::*;` 引用核心函数
//! - Android cdylib（.so）通过 JNI 调用 `android::start_arlink()`
//!
//! 桌面专属代码（wry/tao 窗口、PidLock、自动更新、objc2 菜单）
//! 全部留在 src/main.rs，本文件不依赖任何桌面 GUI 库。

#![allow(dead_code)]

// ── 模块声明（与原 main.rs 一致，改为 pub 供 bin 和 android 引用）──
#[cfg(feature = "webui")]
pub mod ai_mcp;
#[cfg(feature = "webui")]
pub mod api;
pub mod clipboard;
pub mod cloud_box;
pub mod dedup;
pub mod discover;
pub mod error;
pub mod iroh_node;
pub mod message;
pub mod netprobe;
pub mod notify;
pub mod path_util;
pub mod peer;
pub mod pipe;
pub mod resume;
pub mod scheduler;
pub mod send_image;
#[cfg(feature = "snapshot")]
pub mod snapshot;
#[cfg(feature = "webui")]
pub mod sse;
pub mod state;
pub mod update;
pub mod watcher;
#[cfg(feature = "webui")]
pub mod webui;

// Android JNI 入口（仅 android target 编译）
#[cfg(target_os = "android")]
pub mod android;

// ── 公共 use（供核心函数内部使用）──
use crate::netprobe::SpeedWindow;
use crate::path_util::ArDirs;
use crate::pipe::Pipes;
use crate::state::{AppState, SSE_CAPACITY};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

/// Android 外部关闭令牌（由 JNI stopArLink 设置并触发）。
/// 桌面端为 None，走 Ctrl+C/SIGTERM 信号路径。
static ANDROID_SHUTDOWN: OnceLock<CancellationToken> = OnceLock::new();

/// 设置 Android 关闭令牌（由 android.rs 的 JNI 初始化时调用）。
pub fn set_android_shutdown(token: CancellationToken) {
    let _ = ANDROID_SHUTDOWN.set(token);
}
use tokio::sync::{RwLock, broadcast};
use tokio_util::sync::CancellationToken;

// ── 常量与配置 ──────────────────────────────────────────────

/// 内置默认 Token。
///
/// 公开发布版编译期设 `ARLINK_DEFAULT_TOKEN=arlink`；
/// 未设置时回落到私有 lab 暗号。
pub const DEFAULT_TOKEN: &str = match option_env!("ARLINK_DEFAULT_TOKEN") {
    Some(t) if !t.is_empty() => t,
    _ => "arlink-xtap-2026",
};

/// 组码配置文件名（`~/.arlink/arlink.json`）：持久化"组"身份（即 token）。
const GROUP_CONFIG_FILE: &str = "arlink.json";
/// 设备黑名单文件名（`~/.arlink/blocked.json`）：单向拉黑的 node_id 列表。
const BLOCKED_FILE: &str = "blocked.json";
/// 我的设备白名单文件名（`~/.arlink/allowlist.json`）：v2.5「只连我的设备」。
const ALLOWLIST_FILE: &str = "allowlist.json";

/// 读取持久化组码；无文件或为空返回 None。
fn load_group_code(root: &std::path::Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Cfg {
        #[serde(default)]
        group_code: String,
    }
    let s = std::fs::read_to_string(root.join(GROUP_CONFIG_FILE)).ok()?;
    let cfg: Cfg = serde_json::from_str(&s).ok()?;
    if cfg.group_code.is_empty() {
        None
    } else {
        Some(cfg.group_code)
    }
}

/// 读取配置中的自定义接收目录（v2.5，`arlink.json` 的 `inbox_dir`）。
pub fn load_inbox_dir(root: &std::path::Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Cfg {
        #[serde(default)]
        inbox_dir: String,
    }
    let s = std::fs::read_to_string(root.join(GROUP_CONFIG_FILE)).ok()?;
    let cfg: Cfg = serde_json::from_str(&s).ok()?;
    (!cfg.inbox_dir.trim().is_empty()).then_some(cfg.inbox_dir.trim().to_string())
}

/// 写入组码 / 自定义接收目录到同一份配置（`arlink.json`），读改写互不覆盖。
pub fn save_group_code(root: &std::path::Path, code: &str) {
    save_json_field(root, "group_code", &serde_json::json!(code));
}

/// 写入或清除自定义接收目录（`None` = 恢复默认）。
pub fn save_inbox_dir(root: &std::path::Path, dir: Option<&str>) {
    save_json_field(root, "inbox_dir", &serde_json::json!(dir.unwrap_or("")));
}

fn save_json_field(root: &std::path::Path, key: &str, value: &serde_json::Value) {
    let path = root.join(GROUP_CONFIG_FILE);
    let mut cfg: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    cfg.insert(key.to_string(), value.clone());
    if let Ok(s) = serde_json::to_string_pretty(&cfg) {
        let _ = std::fs::write(&path, s);
    }
}

/// 读取设备黑名单（node_id -> 设备名）。
pub fn load_blocked(root: &std::path::Path) -> std::collections::HashMap<String, String> {
    match std::fs::read_to_string(root.join(BLOCKED_FILE)) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(_) => std::collections::HashMap::new(),
    }
}

/// 持久化设备黑名单。
pub fn save_blocked(root: &std::path::Path, blocked: &std::collections::HashMap<String, String>) {
    let path = root.join(BLOCKED_FILE);
    if let Ok(s) = serde_json::to_string_pretty(blocked) {
        let _ = std::fs::write(&path, s);
    }
}

/// 读取「我的设备」白名单（v2.5）：返回 (是否启用仅白名单, node_id -> 设备名)。
/// 默认不启用，保证从 v2.3.x 升级后已有连接不被突然切断。
pub fn load_allowlist(root: &std::path::Path) -> (bool, std::collections::HashMap<String, String>) {
    #[derive(serde::Deserialize)]
    struct Cfg {
        #[serde(default)]
        enabled: bool,
        #[serde(default)]
        devices: std::collections::HashMap<String, String>,
    }
    match std::fs::read_to_string(root.join(ALLOWLIST_FILE)) {
        Ok(s) => match serde_json::from_str::<Cfg>(&s) {
            Ok(cfg) => (cfg.enabled, cfg.devices),
            Err(_) => (false, std::collections::HashMap::new()),
        },
        Err(_) => (false, std::collections::HashMap::new()),
    }
}

/// 持久化「我的设备」白名单。
pub fn save_allowlist(
    root: &std::path::Path,
    enabled: bool,
    devices: &std::collections::HashMap<String, String>,
) {
    let path = root.join(ALLOWLIST_FILE);
    let cfg = serde_json::json!({"enabled": enabled, "devices": devices});
    if let Ok(s) = serde_json::to_string_pretty(&cfg) {
        let _ = std::fs::write(&path, s);
    }
}

/// 解析本机 token：CLI `--token` > 配置 group_code > 内置默认。
/// 若落到内置默认且配置缺失，落盘一份，保证后续"换组码"有处可写。
pub fn resolve_token(args: &Args, root: &std::path::Path) -> String {
    if let Some(t) = &args.token {
        return t.clone();
    }
    if let Some(code) = load_group_code(root) {
        return code;
    }
    let t = DEFAULT_TOKEN.to_string();
    save_group_code(root, &t);
    t
}

/// 生成一个可读短组码（如 `A7F3-9K2`），避开易混字符；非加密用途（token_hash 才是摘要）。
pub fn gen_group_code() -> String {
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
    let bytes = uuid::Uuid::new_v4().as_bytes().to_owned();
    let mut s = String::with_capacity(7);
    for (i, byte) in bytes.iter().take(6).enumerate() {
        s.push(ALPHABET[(*byte as usize) % ALPHABET.len()] as char);
        if i == 2 {
            s.push('-');
        }
    }
    s
}

/// 换组码后自重启（桌面端）：写入新配置后由 API 层调用。
/// 安卓（`cfg(target_os = "android")`）不适用，走 UI 提示手动重启。
#[cfg(not(target_os = "android"))]
pub fn self_restart() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    #[cfg(target_os = "macos")]
    {
        if let Some(app) = app_bundle_path(&exe) {
            let _ = std::process::Command::new("open").arg(app).spawn();
        } else {
            let _ = std::process::Command::new(&exe).spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new(&exe).spawn();
    }
    std::process::exit(0);
}

/// 若当前二进制位于 `*.app/Contents/MacOS/` 内，返回 .app 根目录（用于 `open` 重启整包）。
#[cfg(target_os = "macos")]
fn app_bundle_path(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    if contents.file_name()? == "Contents" {
        contents.parent().map(|p| p.to_path_buf())
    } else {
        None
    }
}

/// 命令行 / 启动参数（桌面端 CLI 解析，Android 端由 JNI 构造）。
#[derive(Clone)]
pub struct Args {
    pub token: Option<String>,
    pub tcp_port: u16,
    pub api_port: u16,
    pub device: String,
    pub connect: Option<String>,
    pub no_browser: bool,
    pub agent_link: bool,
}

impl Args {
    /// Android 端默认参数：device=android，无浏览器，端口与桌面一致。
    pub fn android_defaults() -> Self {
        Args {
            token: None,
            tcp_port: 8120,
            api_port: 8221,
            device: "android".to_string(),
            connect: None,
            no_browser: true,
            agent_link: false,
        }
    }
}

// ── 工具函数 ────────────────────────────────────────────────

/// 默认设备名（按目标 OS）。
pub fn default_device() -> String {
    if cfg!(target_os = "windows") {
        "win".to_string()
    } else if cfg!(target_os = "macos") {
        "mac".to_string()
    } else if cfg!(target_os = "android") {
        "android".to_string()
    } else {
        "linux".to_string()
    }
}

/// 探测一个可用端口（从 start 起，被占则 +1）。
pub fn find_free_port(start: u16) -> u16 {
    let mut port = start;
    loop {
        if std::net::TcpListener::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
        if port == u16::MAX {
            return start;
        }
        port += 1;
    }
}

/// 主机名字符串。
pub fn hostname_string() -> String {
    #[cfg(feature = "snapshot")]
    {
        sysinfo::System::host_name().unwrap_or_else(|| "unknown-host".to_string())
    }
    #[cfg(not(feature = "snapshot"))]
    {
        std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "unknown-host".to_string())
    }
}

/// 启动横幅（打印到 stdout，Android 上经 logcat 可见）。
pub fn print_banner(state: &Arc<AppState>, token: &str) {
    println!("\n============================================================");
    println!("  ARLink v{} 已启动", env!("CARGO_PKG_VERSION"));
    println!("  设备标识 : {}", state.device);
    println!("  主机名   : {}", state.hostname);
    println!("  TCP 端口 : {}", state.tcp_port);
    println!("  API 端口 : {}", state.api_port);
    println!(
        "  Web 地址 : http://127.0.0.1:{}/?token=***",
        state.api_port
    );
    println!("  Token    : {token}");
    println!("  NodeId   : {}", state.iroh.node_id());
    println!("  (v2.0 iroh 加密 P2P：把 NodeId 发给对方即可跨网互连)");
    println!("============================================================\n");
}

// ── 核心启动流程 ────────────────────────────────────────────

/// 启动前准备：token / 目录 / 端口 / state / 收件箱与续传扫描。
/// 返回 (state, token, api_port)。
pub async fn bootstrap(args: &Args) -> error::Result<(Arc<AppState>, String, u16)> {
    log::info!("bootstrap: 初始化目录...");
    let dirs = ArDirs::init()?;
    path_util::check_writable(&dirs.inbox)?;
    log::info!("bootstrap: 目录就绪, root={}", dirs.root.display());

    // v2.3：token 解析需在目录初始化之后（要读 group_code 配置），
    // 优先级 CLI --token > 配置 group_code > 内置默认。
    let token = resolve_token(args, &dirs.root);
    let token_hash = AppState::hash_token(&token);

    let tcp_port = args.tcp_port;
    let api_port = args.api_port;
    let hostname = hostname_string();
    let shutdown = CancellationToken::new();
    let (pipes, task_rx) = Pipes::new();
    let (sse_tx, _sse_rx) = broadcast::channel(SSE_CAPACITY);

    let dedup = dedup::DedupTable::load(&dirs.cache.join("dedup.json"));

    log::info!("bootstrap: 加载/创建 iroh 密钥...");
    let secret = iroh_node::load_or_create_secret(&dirs.cache)?;
    log::info!("bootstrap: 绑定 iroh 节点（可能需要几秒）...");
    let iroh = Arc::new(iroh_node::IrohNode::bind(secret).await?);

    let node_id_str = iroh.node_id().to_string();
    let short = &node_id_str[node_id_str.len().saturating_sub(4)..];
    let pairing_code = format!("{}-{}", args.device[..3].to_uppercase(), short);

    let scheduler = Arc::new(crate::scheduler::Scheduler::new(&dirs.root).await);
    let (allowlist_only, allowlist_devices) = load_allowlist(&dirs.root);

    let state = Arc::new(AppState {
        token: token.clone(),
        token_hash: token_hash.clone(),
        device: args.device.clone(),
        hostname: hostname.clone(),
        dirs: dirs.clone(),
        tcp_port,
        api_port,
        speed: Arc::new(RwLock::new(SpeedWindow::new())),
        pipes,
        peers: RwLock::new(std::collections::HashMap::new()),
        blocked: RwLock::new(load_blocked(&dirs.root)),
        allowlist: RwLock::new(allowlist_devices),
        allowlist_only: RwLock::new(allowlist_only),
        inbox_index: RwLock::new(VecDeque::new()),
        inbox_cursor: AtomicU64::new(0),
        agent_log: RwLock::new(VecDeque::new()),
        agent_cursor: AtomicU64::new(0),
        shutdown: shutdown.clone(),
        sse: sse_tx,
        dedup: RwLock::new(dedup),
        iroh,
        pairing_code: pairing_code.clone(),
        local_ip: crate::discover::local_ip(),
        scheduler: Arc::clone(&scheduler),
        last_peer: RwLock::new(None),
        cancelled: RwLock::new(std::collections::HashSet::new()),
        pending_uploads: RwLock::new(std::collections::HashMap::new()),
        box_downloading: RwLock::new(std::collections::HashSet::new()),
    });

    state.iroh.set_state(Arc::clone(&state));

    // 发送调度器
    {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            peer::spawn_send_dispatcher(st, task_rx).await;
        });
    }

    log::info!("bootstrap: 扫描收件箱...");
    scan_inbox(&state).await;

    // 加载已知设备并尝试重连（后台异步）
    #[cfg(feature = "webui")]
    {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            discover::load_known_peers(&st).await;
        });
    }

    // 续传扫描
    {
        let incomplete = resume::scan_incomplete(&state.dirs.tmp);
        if !incomplete.is_empty() {
            for m in &incomplete {
                tracing::info!(
                    "待恢复续传: {} ({}/{} 分片已收, from={})",
                    m.filename,
                    m.received_chunks.len(),
                    m.total_chunks,
                    m.from_device
                );
            }
        }
    }

    // 启动自愈：补回孤儿传输
    {
        let n = peer::recover_orphaned_transfers(&state).await;
        if n > 0 {
            tracing::info!("启动自愈：共补回 {n} 个此前中断未入库的文件");
        }
    }

    log::info!("bootstrap: 全部完成，启动服务");
    print_banner(&state, &token);
    Ok((state, token, api_port))
}

/// 启动所有后台服务（均为非阻塞 tokio 任务）。
pub async fn start_services(state: &Arc<AppState>, args: &Args) {
    // 1) TCP 服务端
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            if let Err(e) = peer::run_server(st).await {
                tracing::error!("TCP 服务端退出: {e}");
            }
        });
    }

    // 2) 测速探针
    #[cfg(feature = "netprobe")]
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            peer::run_speed_probe(st).await;
        });
    }

    // 自动更新检查（桌面端；Android 上 update.rs 内部会降级）
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            update::check_and_prepare(st).await;
        });
    }

    // 4) HTTP API + WebUI
    #[cfg(feature = "webui")]
    {
        let st = Arc::clone(state);
        log::info!("启动 HTTP API 服务 (端口 {})...", state.api_port);
        tokio::spawn(async move {
            if let Err(e) = serve_http(st).await {
                tracing::error!("HTTP 服务退出: {e}");
            }
        });
    }

    // 4.5) AI MCP 服务
    #[cfg(feature = "webui")]
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let mcp_port = st.api_port + 1;
            if let Err(e) = ai_mcp::serve_mcp(st, mcp_port).await {
                tracing::error!("MCP 服务退出: {e}");
            }
        });
    }

    // 5) mDNS 设备发现
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            if let Err(e) = discover::run_mdns(st).await {
                tracing::warn!("mDNS 主循环退出: {e}");
            }
        });
    }

    // 6) outbox 目录监听
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            watcher::run_watcher(st).await;
        });
    }

    // 6.5) 去重表定时持久化
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = st.shutdown.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                if let Err(e) = st.dedup.write().await.persist() {
                    tracing::warn!("去重表定时持久化失败: {e}");
                }
            }
        });
    }

    // v2.2: 定时消息调度器
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            st.scheduler.clone().run_loop(st).await;
        });
    }

    // 6.6) tmp 续传碎片兜底清理
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1800));
            loop {
                tokio::select! {
                    _ = st.shutdown.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                // 启动立即清理一次历史残留，之后每 30 分钟兜底
                let n = resume::cleanup_stale(&st.dirs.tmp, 2 * 3600);
                if n > 0 {
                    tracing::info!("清理 {n} 个超时残留（续传/上传/归档/信箱半成品）");
                }
            }
        });
    }

    // 7) 启动时手动连接
    if let Some(target) = args.connect.clone()
        && let Some((ip_s, port_s)) = target.rsplit_once(':')
        && let (Ok(ip), Ok(port)) = (ip_s.parse::<IpAddr>(), port_s.parse::<u16>())
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            match discover::manual_connect(&st, ip, port, 0).await {
                Ok(p) => tracing::info!("已连接 {}", p.device),
                Err(e) => tracing::warn!("手动连接失败: {e}"),
            }
        });
    }

    // 8) 自动重连
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            discover::auto_reconnect(st).await;
        });
    }
}

/// 优雅关闭：等关闭信号 → 停止收新任务 → 排空管道 → 持久化。
pub async fn shutdown_and_drain(state: &Arc<AppState>) {
    wait_for_shutdown(state).await;
    tracing::info!("正在优雅关闭…");
    state.pipes.shutdown();
    tracing::info!("已停止接受新任务");

    let drain = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while state.pipes.pending_count() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await;
    match drain {
        Ok(()) => tracing::info!("发送管道已清空"),
        Err(_) => tracing::warn!("发送管道未在 30s 内清空，强制退出"),
    }

    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

    if let Err(e) = state.dedup.write().await.persist() {
        tracing::warn!("去重表持久化失败: {e}");
    }
    tracing::info!("ARLink 已退出。");
}

/// 等待关闭信号（Ctrl+C / SIGTERM）。
pub async fn wait_for_shutdown(state: &Arc<AppState>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut s) = signal(SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    state.shutdown.cancel();
}

/// HTTP 服务（webui feature）。
#[cfg(feature = "webui")]
pub async fn serve_http(state: Arc<AppState>) -> error::Result<()> {
    let api_port = state.api_port;
    let router = api::api_router(Arc::clone(&state));
    let addr = format!("0.0.0.0:{api_port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("HTTP API 监听 {addr}");
    let shutdown = state.shutdown.clone();
    // 带 ConnectInfo：WebUI 首页据此判断客户端是否本机回环，
    // 只有回环访问才把 Token 烤进 HTML（安卓 WebView 是裸 loadUrl，不带 ?token=）。
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.cancelled().await;
    })
    .await?;
    Ok(())
}

/// 扫描 inbox 目录，重建收件箱索引。
pub async fn scan_inbox(state: &Arc<AppState>) {
    let inbox = state.dirs.inbox.clone();
    let mut entries = VecDeque::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&inbox).await {
        while let Ok(Some(f)) = rd.next_entry().await {
            let p = f.path();
            if p.is_file() {
                let size = f.metadata().await.map(|m| m.len()).unwrap_or(0);
                let msg_id = uuid::Uuid::new_v4().to_string();
                entries.push_back(crate::state::InboxEntry {
                    msg_id,
                    filename: p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                    size,
                    from: String::new(),
                    mime: mime_guess::from_path(&p)
                        .first_or_octet_stream()
                        .to_string(),
                    blake3: String::new(),
                    received_at: 0,
                    path: p.to_string_lossy().to_string(),
                    cursor: 0,
                });
            }
        }
    }
    let mut cursor = 0u64;
    for e in entries.iter_mut() {
        cursor += 1;
        e.cursor = cursor;
    }
    state
        .inbox_cursor
        .store(cursor, std::sync::atomic::Ordering::Relaxed);
    *state.inbox_index.write().await = entries;
}

/// 便捷入口：一键启动全部服务并阻塞直到关闭（供 Android JNI 调用）。
///
/// `home_dir`：应用私有数据目录（Android filesDir），通过 `ARLINK_HOME`
/// 环境变量注入 `ArDirs::init()`。
/// `inbox_dir`：接收文件存放目录（Android 公共 Download/ARLink/），通过
/// `ARLINK_INBOX` 环境变量注入，确保用户能在文件管理器中找到接收的文件。
///
/// 关闭路径：
/// - Android：等待 `ANDROID_SHUTDOWN` 外部令牌（由 stopArLink 触发）
/// - 桌面：等待 Ctrl+C / SIGTERM 信号
pub async fn run_headless(home_dir: &str, inbox_dir: Option<&str>) -> error::Result<()> {
    // 设置 ARLINK_HOME，使 ArDirs 使用 Android 应用私有目录
    // Rust 1.98+ 中 set_var 为 unsafe（多线程环境下修改环境变量），
    // 此处程序启动初期单线程调用，安全。
    unsafe {
        std::env::set_var("ARLINK_HOME", home_dir);
        // 设置 ARLINK_INBOX，使接收文件存到公共存储目录（用户可见）
        if let Some(inbox) = inbox_dir {
            std::env::set_var("ARLINK_INBOX", inbox);
        }
    }

    // 初始化日志
    #[cfg(target_os = "android")]
    {
        // Android：输出到 logcat
        //
        // 【v2.2.4 性能修复】必须掐掉 iroh 的传输层噪声。
        // 实测未过滤时 iroh::socket::*（poll_send / remote_state / relay::actor 的 tx span）
        // 以每秒 160+ 行的速度狂刷 logcat，占总日志量约 96%：
        //   → 日志缓冲被瞬间冲垮、主线程被日志刷新拖到 91% CPU、GC 线程 38%
        //   → 表现为界面卡死、输入框点了半天没反应。
        //
        // 这里在写 logcat 之前就丢弃，是根治手段（Kotlin 侧另有按内容的兜底过滤）。
        //
        // 注意 directive 写法：不能用 `iroh::socket=off` 按 target 前缀过滤。
        // env_filter 按 record.target() 做前缀匹配，而 relay::actor 的 `tx;` 日志来自
        // `#[instrument(name = "tx")]` 的 **span**（不是 event），span 镜像到 log 时
        // target 不等于模块路径 → 前缀过滤对它无效，实测仍会漏出约 48 行/秒。
        // 因此改用「全局降到 warn + 只给 arlink2 开 info」：不依赖 target，
        // 稳定拦掉所有第三方 Info 噪声，同时保留真正的警告/错误。
        let log_filter = android_logger::FilterBuilder::new()
            .parse("warn,arlink2=info")
            .build();
        let _ = android_logger::init_once(
            android_logger::Config::default()
                .with_tag("ARLink")
                .with_max_level(log::LevelFilter::Info)
                .with_filter(log_filter),
        );
        // 手动设置 panic hook，将 panic 信息输出到 logcat
        std::panic::set_hook(Box::new(|info| {
            log::error!("ARLink panic: {}", info);
        }));
    }
    #[cfg(not(target_os = "android"))]
    {
        // 桌面：输出到 stdout
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .try_init();
    }

    let args = Args::android_defaults();
    log::info!("ARLink Android: bootstrap 开始, home={}", home_dir);
    let (state, _token, _port) = bootstrap(&args).await?;
    log::info!(
        "ARLink Android: bootstrap 完成, node_id={}",
        state.iroh.node_id()
    );
    start_services(&state, &args).await;
    log::info!(
        "ARLink Android: 全部服务已启动, API 端口={}",
        state.api_port
    );

    // 等待关闭信号
    if ANDROID_SHUTDOWN.get().is_some() {
        // Android 路径：等待外部令牌
        if let Some(token) = ANDROID_SHUTDOWN.get() {
            token.cancelled().await;
        }
        state.shutdown.cancel();
        tracing::info!("收到外部关闭信号，正在排空…");
        state.pipes.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(30), async {
            while state.pipes.pending_count() > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Err(e) = state.dedup.write().await.persist() {
            tracing::warn!("去重表持久化失败: {e}");
        }
        tracing::info!("ARLink Android 已退出。");
    } else {
        // 桌面路径：等待信号 + 完整优雅关闭
        shutdown_and_drain(&state).await;
    }
    Ok(())
}
