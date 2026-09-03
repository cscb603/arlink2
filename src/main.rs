//! ARLink v1.4 —— 纯 Rust 局域网 P2P 中继工具入口。
//!
//! 零固定端口 / 零配置 / 单二进制 / AI 优先 HTTP API。
//!
//! UI 模式（方案 B）：
//!   - macOS：系统 WebKit 零依赖，永远用原生 WebView 窗口。
//!   - Windows：尝试 WebView2 原生窗口；若系统缺 WebView2（老 Win10 / Win7-8
//!     微软已停止支持），静默回退到浏览器（功能 100% 一致），绝不崩。
//!   - 任何原生窗口创建失败都接住 → 回退浏览器 + 保持进程存活。

#![allow(dead_code)]
// Windows release build: 隐藏控制台窗口（debug 保留用于 stdout/stderr）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "webui")]
mod ai_mcp;
#[cfg(feature = "webui")]
mod api;
mod dedup;
mod discover;
mod error;
mod iroh_node;
mod message;
mod netprobe;
mod path_util;
mod peer;
mod pipe;
mod resume;
mod scheduler;
#[cfg(feature = "snapshot")]
mod snapshot;
#[cfg(feature = "webui")]
mod sse;
mod state;
mod watcher;
#[cfg(feature = "webui")]
mod webui;

use crate::netprobe::SpeedWindow;
use crate::path_util::ArDirs;
use crate::pipe::Pipes;
use crate::state::{AppState, SSE_CAPACITY};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use tokio::sync::{RwLock, broadcast};
use tokio_util::sync::CancellationToken;

/// PID 文件锁：启动时检查旧实例，禁止双开。
struct PidLock {
    path: std::path::PathBuf,
}
impl PidLock {
    fn new(cache_dir: &std::path::Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(cache_dir).ok();
        let path = cache_dir.join("arlink2.pid");
        #[cfg(unix)]
        {
            if let Ok(s) = std::fs::read_to_string(&path)
                && let Ok(pid) = s.trim().parse::<u32>()
            {
                let alive = std::process::Command::new("kill")
                    .arg("-0")
                    .arg(pid.to_string())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if alive {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("PID {pid} 仍在运行，请先关闭旧实例"),
                    ));
                }
            }
        }
        std::fs::write(&path, format!("{}\n", std::process::id()))?;
        Ok(Self { path })
    }
}
impl Drop for PidLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 内置默认 Token：两端使用同一份二进制即自动一致，无需用户配置。
/// 如需多组设备隔离，仍可各自用 `--token <自定义>` 覆盖。
pub const DEFAULT_TOKEN: &str = "arlink-xtap-2026";

/// 组码配置文件名（`~/.arlink/arlink.json`）：持久化"组"身份（即 token）。
const GROUP_CONFIG_FILE: &str = "arlink.json";
/// 设备黑名单文件名（`~/.arlink/blocked.json`）：单向拉黑的 node_id 列表。
const BLOCKED_FILE: &str = "blocked.json";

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

/// 写入组码到配置。
pub fn save_group_code(root: &std::path::Path, code: &str) {
    let path = root.join(GROUP_CONFIG_FILE);
    if let Ok(s) = serde_json::to_string_pretty(&serde_json::json!({ "group_code": code })) {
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

/// 解析本机 token：CLI `--token` > 配置 group_code > 内置默认。
/// 若落到内置默认且配置缺失，落盘一份，保证后续"换组码"有处可写。
fn resolve_token(args: &Args, root: &std::path::Path) -> String {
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
    // 保留原始命令行参数（--api-port / --tcp-port / --agent-link / --token 等），
    // 否则重启后会退回默认端口与默认行为，用户自定义启动方式丢失。
    let argv: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "macos")]
    {
        if let Some(app) = app_bundle_path(&exe) {
            // `open` 无法传参，但 .app 场景本来就是双击启动（无参数），直接重启整包。
            let _ = std::process::Command::new("open").arg(app).spawn();
        } else {
            let _ = std::process::Command::new(&exe).args(&argv).spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new(&exe).args(&argv).spawn();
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

/// 命令行参数（极简手写解析，不引入 clap）。
#[derive(Clone)]
struct Args {
    token: Option<String>,
    tcp_port: u16,
    api_port: u16,
    device: String,
    connect: Option<String>,
    no_browser: bool,
    agent_link: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        token: None,
        tcp_port: 8120,
        api_port: 8221,
        device: default_device(),
        connect: None,
        no_browser: false,
        agent_link: false,
    };
    let mut it = std::env::args().skip(1);
    // AI CLI 子命令：arlink2 ai send/inbox/peers/alias
    let first = it.next();
    if first.as_deref() == Some("ai") {
        run_ai_cli(it.collect::<Vec<_>>());
        std::process::exit(0);
    }
    let mut args_vec: Vec<String> = first.into_iter().collect();
    args_vec.extend(it);
    let mut it = args_vec.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--token" => args.token = it.next(),
            "--tcp-port" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    args.tcp_port = v;
                }
            }
            "--api-port" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    args.api_port = v;
                }
            }
            "--device" => {
                if let Some(v) = it.next() {
                    args.device = v;
                }
            }
            "--connect" => args.connect = it.next(),
            "--no-browser" => args.no_browser = true,
            "--agent-link" => args.agent_link = true,
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            _ => {}
        }
    }
    args
}

fn print_help() {
    println!(
        "ARLink v{} — Mac/Win 跨网 P2P 传消息/文件（人用 GUI + AI 用 CLI/MCP）\n\
         \n\
         ── 人用（GUI）──\n\
         直接双击运行即弹原生窗口；或命令行:\n\
         arlink [--token <字符串>] [--tcp-port N] [--api-port N] [--device mac|win] [--connect IP:PORT] [--no-browser]\n\
         已内置默认 token，双击即用、两端自动互通；多组隔离可加 --token <自定义>。\n\
         --no-browser: 无窗口纯服务模式（服务器/AI 场景）。\n\
         --agent-link: AI 互通专用 headless 模式，无窗口无浏览器、仅跑服务（落盘日志 + MCP 8222 可轮询）。\n\
         \n\
         ── AI 用（CLI 子命令，纯 JSON 输出、无弹窗；需主程序已在运行）──\n\
         arlink ai peers  [--json]                          # 列出在线设备（拿 target key）\n\
         arlink ai send   --target <key> --text <消息>      # 发消息\n\
         arlink ai inbox  [--since N] [--json]              # 增量查收件箱（首次 since=0，之后用返回的 latest_cursor）\n\
         arlink ai alias  --key <device_key>                # 查设备别名\n\
         （默认连 127.0.0.1:8222，可加 --port N）\n\
         \n\
         ── AI 用（MCP/HTTP，端口 8222）──\n\
         GET  http://127.0.0.1:8222/        # 服务自述 + 工具清单（AI 自发现入口）\n\
         GET  http://127.0.0.1:8222/tools   # 5 个工具的完整 JSON Schema\n\
         POST /send_message /send_file /check_inbox /get_alias，GET /list_peers\n\
         \n\
         端口约定: 8221=WebUI/HTTP API，8222=MCP(AI)，8120=TCP P2P（被占自动顺延）。",
        env!("CARGO_PKG_VERSION")
    );
}

fn default_device() -> String {
    if cfg!(target_os = "windows") {
        "win".to_string()
    } else if cfg!(target_os = "macos") {
        "mac".to_string()
    } else {
        "linux".to_string()
    }
}

/// 探测一个可用端口（从 start 起，被占则 +1），返回可绑定端口号。
fn find_free_port(start: u16) -> u16 {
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

// 端口冲突由 PidLock 单实例锁统一处理（见 main()），此处不再重复探测。

/// UI 呈现模式。
#[cfg(feature = "webui")]
enum UiMode {
    /// 原生 WebView 窗口（macOS / 有 WebView2 的 Windows）。
    Window,
    /// 回退到系统默认浏览器打开 WebUI。
    Browser,
}

#[cfg(feature = "webui")]
fn ui_mode() -> UiMode {
    // macOS：优先尝试原生 WebView 窗口，失败时回退浏览器
    #[cfg(target_os = "macos")]
    {
        UiMode::Window
    }
    // Windows 尝试原生窗口；真正能否创建由 run_window 的回退兜住
    #[cfg(target_os = "windows")]
    {
        UiMode::Window
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        UiMode::Browser
    }
}

fn main() -> error::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut args = parse_args();
    // Agent Link：纯后台 headless 模式，抑制窗口与浏览器，仅跑服务（MCP 8222 可用）
    if args.agent_link {
        args.no_browser = true;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    #[cfg(feature = "webui")]
    {
        let mode = if args.no_browser {
            UiMode::Browser
        } else {
            ui_mode()
        };
        match mode {
            UiMode::Browser => {
                rt.block_on(async {
                    let (state, token, port) = bootstrap(&args).await?;
                    start_services(&state, &args).await;
                    if !args.no_browser {
                        open_browser(&format!("http://127.0.0.1:{port}/?token={token}"));
                    }
                    shutdown_and_drain(&state).await;
                    Ok::<(), anyhow::Error>(())
                })?;
            }
            UiMode::Window => {
                // ── 启动前锁：防止双开 ──
                let cache_dir = path_util::ArDirs::init()?.cache.clone();
                let _lock = PidLock::new(&cache_dir);
                if let Err(ref e) = _lock {
                    eprintln!("另一 ARLink 已在运行 ({e})。请先关闭已有实例再启动。");
                    std::process::exit(1);
                }
                let _lock = _lock.unwrap();

                // 秒出窗口：从缓存预计算暗号，后台跑 bootstrap，立即弹窗
                let dirs = path_util::ArDirs::init()?;
                let secret = iroh_node::load_or_create_secret(&dirs.cache)?;
                let node_id_str = iroh::EndpointId::from(secret.public()).to_string();
                let short = &node_id_str[node_id_str.len().saturating_sub(4)..];
                let pre_code = format!("{}-{}", &args.device[..3].to_uppercase(), short);
                // 端口分配一次，固定值写入 args，后台 bootstrap 直接使用
                let api_port = find_free_port(args.api_port.max(8221));
                let tcp_port = find_free_port(args.tcp_port.max(8120));
                args.api_port = api_port;
                args.tcp_port = tcp_port;
                let token = args
                    .token
                    .clone()
                    .unwrap_or_else(|| DEFAULT_TOKEN.to_string());
                // 后台线程跑 bootstrap + 全部服务
                let args_clone = args.clone();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(async {
                        let (state, _, _) = match bootstrap(&args_clone).await {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("bootstrap 失败: {e}");
                                return;
                            }
                        };
                        start_services(&state, &args_clone).await;
                        shutdown_and_drain(&state).await;
                    });
                });
                // 主线程秒弹窗口——boot HTML 内置轮询，服务就绪后自动跳转
                run_window_show(&pre_code, api_port, &token, tcp_port, &node_id_str)?;
            }
        }
    }
    #[cfg(not(feature = "webui"))]
    {
        rt.block_on(async {
            let (state, _token, _port) = bootstrap(&args).await?;
            start_services(&state, &args).await;
            shutdown_and_drain(&state).await;
            Ok::<(), anyhow::Error>(())
        })?;
    }
    Ok(())
}

/// 启动前准备：token / 目录 / 端口 / state / 收件箱与续传扫描。
/// 返回 (state, token, api_port)，供后续服务模式或原生窗口使用。
async fn bootstrap(args: &Args) -> error::Result<(Arc<AppState>, String, u16)> {
    // 目录初始化（§2.11）——需先于 token 解析（组码持久化在 dirs.root 下）
    let dirs = ArDirs::init()?;
    path_util::check_writable(&dirs.inbox)?;

    // Token 优先级：CLI --token > 配置 group_code > 内置默认（两端一致即可零配置互通）
    let token = resolve_token(args, &dirs.root);
    let token_hash = AppState::hash_token(&token);

    // 端口已由 main 线程一次性分配并写入 args（含单实例 PID 锁防双开），
    // 此处直接使用，不再二次探测，避免主线程窗口与后台服务端口不一致的竞态白屏。
    let tcp_port = args.tcp_port;
    let api_port = args.api_port;

    let hostname = hostname_string();
    let shutdown = CancellationToken::new();
    let (pipes, task_rx) = Pipes::new();
    let (sse_tx, _sse_rx) = broadcast::channel(SSE_CAPACITY);

    // 去重表加载
    let dedup = dedup::DedupTable::load(&dirs.cache.join("dedup.json"));

    // iroh 加密 P2P 端点（v2.0 网络层）：加载/生成持久化节点密钥后绑定端点，
    // 挂载 3 条 ALPN（Phase 1 桩 handler）。NodeId 重启不变，供跨网寻址。
    let secret = iroh_node::load_or_create_secret(&dirs.cache)?;
    let iroh = Arc::new(iroh_node::IrohNode::bind(secret).await?);

    // 4 位配对码：取自 NodeId 末尾 4 位 + 设备名首字母，如 "Mac-A4K2"
    let node_id_str = iroh.node_id().to_string();
    let short = &node_id_str[node_id_str.len().saturating_sub(4)..];
    let pairing_code = format!("{}-{}", &args.device[..3].to_uppercase(), short);

    // v2.2: 定时调度器（从 schedules.json 加载）
    let scheduler = Arc::new(crate::scheduler::Scheduler::new(&dirs.root).await);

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
    });

    // 把 AppState 注入 iroh（解决 IrohNode 先于 AppState 构造的鸡生蛋）：
    // arlink-msg 等 ALPN handler 由此拿到 AppState 推 SSE / 校验 Token。
    state.iroh.set_state(Arc::clone(&state));

    // 发送调度器：消费 1 级管道 task_rx（必须在 bootstrap 内 spawn，
    // 因为 task_rx 作用域仅在此；移动后由调度器独占）
    {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            peer::spawn_send_dispatcher(st, task_rx).await;
        });
    }

    // 启动前扫描已有收件箱，重建索引
    scan_inbox(&state).await;

    // 加载已知设备列表并尝试重连——**后台异步，绝不阻塞 HTTP/UI 启动**。
    // 根因修复：跨网 iroh 复连在 VPN/慢 relay 下单个可耗时数十秒，若在此 await
    // 会把 bootstrap 拖住 → HTTP 服务延迟绑定 → 界面长时间白屏/转圈。
    // 改为 spawn 后台执行：bootstrap 秒返回，HTTP 立即就绪，复连成功后经 SSE 推给界面。
    #[cfg(feature = "webui")]
    {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            discover::load_known_peers(&st).await;
        });
    }

    // 启动自愈：先把「已收齐但没合并」的孤儿传输补进收件箱（见 peer::recover_orphaned_transfers）。
    // 必须排在下面的续传扫描之前——补完即从 tmp 移除，避免被当成待续传任务重复登记。
    {
        let n = peer::recover_orphaned_transfers(&state).await;
        if n > 0 {
            tracing::info!("启动自愈：共补回 {n} 个此前中断未入库的文件");
        }
    }

    // 启动扫描未完成的续传分片（§2.6 step1）：接收端被动待发送端重连 ProbeResume 补发缺失分片
    {
        let incomplete = resume::scan_incomplete(&state.dirs.tmp);
        if incomplete.is_empty() {
            tracing::debug!("无待恢复的续传任务");
        } else {
            for m in &incomplete {
                tracing::info!(
                    "待恢复续传: {} ({}/{} 分片已收, from={})，等待发送端重连补发",
                    m.filename,
                    m.received_chunks.len(),
                    m.total_chunks,
                    m.from_device
                );
            }
        }
    }

    print_banner(&state, &token);
    Ok((state, token, api_port))
}

/// 启动所有后台服务（均为非阻塞 tokio 任务）。
/// 编排器本身 fire-and-forget：各 spawn 内部已自行处理错误，故返回 `()`。
async fn start_services(state: &Arc<AppState>, args: &Args) {
    // 1) TCP 服务端
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            if let Err(e) = peer::run_server(st).await {
                tracing::error!("TCP 服务端退出: {e}");
            }
        });
    }

    // 2) 测速探针（netprobe feature；默认开）
    #[cfg(feature = "netprobe")]
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            peer::run_speed_probe(st).await;
        });
    }

    // 4) HTTP API + WebUI（webui feature）
    #[cfg(feature = "webui")]
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            if let Err(e) = serve_http(st).await {
                tracing::error!("HTTP 服务退出: {e}");
            }
        });
    }

    // 4.5) AI MCP 服务（独立端口，不干扰 WebUI）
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

    // 5) mDNS 设备发现（注册 + 浏览 + 离线剪枝，§2.4；不可用时内部降级手动连接）
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            if let Err(e) = discover::run_mdns(st).await {
                tracing::warn!("mDNS 主循环退出: {e}");
            }
        });
    }

    // 6) outbox 目录监听（新文件自动送入 1 级发送管道，§5 Phase 2）
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            watcher::run_watcher(st).await;
        });
    }

    // 6.5) 去重表定时持久化（§2.7：每 30s 落地，关闭信号后停止）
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

    // v2.2: 定时消息调度器后台循环
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            st.scheduler.clone().run_loop(st).await;
        });
    }

    // 6.6) tmp 续传碎片兜底清理（§2.6：每 30min 清理 >2h 未完成目录）
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1800));
            loop {
                tokio::select! {
                    _ = st.shutdown.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                let n = resume::cleanup_stale(&st.dirs.tmp, 2 * 3600);
                if n > 0 {
                    tracing::info!("清理 {n} 个超时未完成续传目录");
                }
            }
        });
    }

    // 7) 启动时手动连接（--connect IP:PORT）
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

    // 8) 自动重连后台任务：每 15s 尝试重连离线设备
    {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            discover::auto_reconnect(st).await;
        });
    }
}

/// 优雅关闭时序（§2.9）：等关闭信号 → 停止收新任务 → 排空管道 → 持久化。
async fn shutdown_and_drain(state: &Arc<AppState>) {
    wait_for_shutdown(state).await;
    tracing::info!("正在优雅关闭…");
    // 1) 停止接受新任务（Token 鉴权中间件同时拒绝新请求，见 shutdown.is_cancelled）
    state.pipes.shutdown();
    tracing::info!("已停止接受新任务");

    // 2) 等待发送管道清空（§2.9：30s 硬超时）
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

    // 3) 给正在收尾的分片一点时间（§2.9）
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

    // 4) 持久化去重表
    if let Err(e) = state.dedup.write().await.persist() {
        tracing::warn!("去重表持久化失败: {e}");
    }

    tracing::info!("ARLink 已退出。");
}

/// 启动加载页模板（纯 CSS，零网络依赖，秒出原生窗口）。
/// 窗口先以 `with_html` 渲染此页；后台服务就绪后由页内 no-cors ping 自动
/// `location.replace` 到同源真实 WebUI。彻底避免：
///   - 主线程阻塞等服务器 20s（任务栏乱跳、无界面）
///   - 服务器未起就 `with_url` → WKWebView 白错误页
///   - 跨源 CORS（跳转后是同源，fetch 同源无限制）
#[cfg(feature = "webui")]
const LOADER_TEMPLATE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><style>
html,body{height:100%;margin:0;background:#0f1419;color:#e2e8f0;
font-family:-apple-system,BlinkMacSystemFont,"PingFang SC","Microsoft YaHei",sans-serif;
display:flex;flex-direction:column;align-items:center;justify-content:center;gap:18px}
.sp{width:42px;height:42px;border:4px solid #1e293b;border-top-color:#f59e0b;border-radius:50%;animation:sspin 1s linear infinite}
@keyframes sspin{to{transform:rotate(360deg)}}
.t{font-size:15px;color:#64748b}.c{font-size:13px;color:#f59e0b;font-weight:700}
</style></head><body>
<div class="sp"></div>
<div class="t">正在唤醒 ARLink 伙伴…</div>
<div class="c">你的暗号：__CODE__</div>
<script>
var PORT=__PORT__,TOKEN="__TOKEN__",CODE="__CODE__",NODE_ID="__NODE_ID__";
var U="http://127.0.0.1:"+PORT, tries=0;
function go(){ location.replace(U+"/?token="+encodeURIComponent(TOKEN)+"&code="+encodeURIComponent(CODE)+"&node="+encodeURIComponent(NODE_ID)); }
function ping(){
  tries++;
  if(tries>60){ document.querySelector(".t").textContent="启动超时，请重启 ARLink"; return; }
  fetch(U+"/api/health",{mode:"no-cors"}).then(go).catch(function(){ setTimeout(ping,400); });
}
ping();
</script></body></html>"#;

/// 秒出原生窗口：先 `with_html` 渲染加载页（无需服务器），
/// 后台服务就绪后由加载页自动跳转真实 WebUI（同源，无 CORS 问题）。
#[cfg(feature = "webui")]
/// 从编译期内嵌的 `assets/arlink2-window.png`（256×256 RGBA）解码为窗口图标。
/// Windows 任务栏按钮使用此图标；macOS 忽略（Dock 用 .app 包图标）。
/// 解析失败返回 None，不影响窗口创建（仅缺任务栏图标）。
fn load_window_icon() -> Option<tao::window::Icon> {
    let bytes = include_bytes!("../assets/arlink2-window.png");
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

/// macOS：给 app 安装 Edit 菜单（Cut/Copy/Paste/Select All），
/// 让 WKWebView 响应系统剪贴板快捷键。WRY 文档明确要求自建 menu。
#[cfg(all(target_os = "macos", feature = "webui"))]
fn install_edit_menu() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    use objc2_foundation::NSString;
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        // 主菜单栏
        let menubar: *mut AnyObject = msg_send![class!(NSMenu), new];
        // Edit 菜单项
        let edit_item: *mut AnyObject = msg_send![class!(NSMenuItem), new];
        let edit_title = NSString::from_str("Edit");
        let _: () = msg_send![edit_item, setTitle: &*edit_title];
        // Edit 子菜单
        let edit_menu: *mut AnyObject = msg_send![class!(NSMenu), new];
        let _: () = msg_send![edit_menu, setTitle: &*edit_title];
        let items = [
            ("Cut", "x", sel!(cut:)),
            ("Copy", "c", sel!(copy:)),
            ("Paste", "v", sel!(paste:)),
            ("Select All", "a", sel!(selectAll:)),
        ];
        for (title, key, action) in items {
            let item: *mut AnyObject = msg_send![class!(NSMenuItem), new];
            let t = NSString::from_str(title);
            let _: () = msg_send![item, setTitle: &*t];
            let _: () = msg_send![item, setAction: action];
            let k = NSString::from_str(key);
            let _: () = msg_send![item, setKeyEquivalent: &*k];
            let _: () = msg_send![edit_menu, addItem: item];
        }
        let _: () = msg_send![edit_item, setSubmenu: edit_menu];
        let _: () = msg_send![menubar, addItem: edit_item];
        let _: () = msg_send![app, setMainMenu: menubar];
    }
}

#[cfg(not(all(target_os = "macos", feature = "webui")))]
fn install_edit_menu() {}

fn run_window_show(
    code: &str,
    api_port: u16,
    token: &str,
    _tcp_port: u16,
    node_id_str: &str,
) -> error::Result<()> {
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoop, EventLoopBuilder},
        window::WindowBuilder,
    };
    use wry::WebViewBuilder;

    /// 原生拖放 → 事件循环用户事件（v2.1 P0：拖文件夹/大文件拿真实路径，
    /// 走 /api/send 零拷贝管道，不再经浏览器内存上传）。
    /// Windows 不注册原生拖放（见下方 WebViewBuilder 处说明），故不构造这些变体。
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    enum UserEvent {
        DragEnter,
        DragLeave,
        Drop(Vec<std::path::PathBuf>),
    }

    install_edit_menu();
    let loader = LOADER_TEMPLATE
        .replace("__PORT__", &api_port.to_string())
        .replace("__TOKEN__", token)
        .replace("__CODE__", code)
        .replace("__NODE_ID__", node_id_str);
    let event_loop: EventLoop<UserEvent> = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("ARLink · 星TAP")
        .with_inner_size(LogicalSize::new(760.0, 880.0))
        .with_min_inner_size(LogicalSize::new(420.0, 520.0))
        // Windows 任务栏图标需显式设置窗口图标（文件/文件夹图标由 winresource 烤进 exe，
        // 但运行中的任务栏按钮用窗口图标）。macOS 忽略此项（Dock 用 .app 包图标）。
        .with_window_icon(load_window_icon())
        .build(&event_loop)?;
    if let Some(m) = window.current_monitor() {
        let s = m.size();
        let o = m.position();
        let w = window.outer_size();
        window.set_outer_position(tao::dpi::PhysicalPosition::new(
            o.x + ((s.width as i32) - (w.width as i32)).max(0) / 2,
            o.y + ((s.height as i32) - (w.height as i32)).max(0) / 2,
        ));
    }
    window.set_visible(true);
    let wv_builder = WebViewBuilder::new()
        .with_html(&loader)
        .with_devtools(false)
        .with_clipboard(true);

    // ── 拖放按平台分流：Windows 必须「完全不注册」handler ──────────────────────
    // wry 0.47 的 WebView2 后端只要收到 drag_drop_handler，就会在建 WebView 时
    // 无条件执行 SetAllowExternalDrop(false)
    //   （wry-0.47.2/src/webview2/mod.rs:142，注释原文
    //     "Disable file drops, so our handler can capture it"）
    // 此后 WebView2 拒收一切外部拖放 —— 前端连 dragover 都收不到，鼠标显示禁止符号。
    // 而 wry 自己那套接管同样不成立：它在 WebView 创建瞬间用 EnumChildWindows 往
    // 子窗口注册 IDropTarget，但 WebView2 是异步初始化，此刻渲染子窗口尚未生成，
    // 注册落空 → DragDropEvent::Drop 永不触发。两头落空 = Windows 拖拽全废。
    // ⚠️ 闭包返回 false 救不回来：AllowExternalDrop 在建 WebView 时就已关闭，
    //    与返回值无关 —— 唯一解是根本不调用 with_drag_drop_handler。
    // Windows 下改由前端 HTML5 drop 接手（webui/index.html 的 dragover/drop 监听
    // → onFiles → /api/upload）。代价：拿不到真实路径，拖文件夹受限，改用附件按钮。
    #[cfg(not(target_os = "windows"))]
    let wv_builder = wv_builder.with_drag_drop_handler(move |e| {
        use wry::DragDropEvent as D;
        match e {
            D::Enter { .. } => {
                let _ = proxy.send_event(UserEvent::DragEnter);
            }
            D::Leave => {
                let _ = proxy.send_event(UserEvent::DragLeave);
            }
            D::Drop { paths, .. } => {
                let _ = proxy.send_event(UserEvent::Drop(paths));
            }
            _ => {}
        }
        // macOS/Linux：消费事件走原生路径，拿到真实文件系统路径，由前端结合
        // 「当前选中目标」调 /api/send（文件夹自动 tar、大文件零拷贝分块）。
        true
    });
    #[cfg(target_os = "windows")]
    let _ = proxy; // Windows 不注册原生拖放，proxy 无消费者

    let wv = wv_builder.build(&window)?;
    event_loop.run(move |event,_,control_flow| {
        *control_flow=ControlFlow::Wait;
        match event {
            Event::WindowEvent{event:WindowEvent::CloseRequested,..} => *control_flow=ControlFlow::Exit,
            Event::UserEvent(ue) => {
                let js = match ue {
                    UserEvent::DragEnter => "window.__dragMask&&__dragMask(true)".to_string(),
                    UserEvent::DragLeave => "window.__dragMask&&__dragMask(false)".to_string(),
                    UserEvent::Drop(paths) => {
                        let list: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
                        let arr = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                        format!("window.__dragMask&&__dragMask(false);window.nativeDrop&&nativeDrop({arr})")
                    }
                };
                let _ = wv.evaluate_script(&js);
            }
            _ => {}
        }
    });
}

// 窗口改为 `with_html` 即时加载 + 加载页 no-cors 探测跳转，不再阻塞等待服务器就绪。

/// 等待 Ctrl+C / SIGTERM，触发全局取消令牌。
async fn wait_for_shutdown(state: &Arc<AppState>) {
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

/// HTTP 服务（webui feature）。Phase 4 合并 WebUI 静态与 SSE 路由。
#[cfg(feature = "webui")]
async fn serve_http(state: Arc<AppState>) -> error::Result<()> {
    let api_port = state.api_port;
    let router = api::api_router(Arc::clone(&state));
    let addr = format!("0.0.0.0:{api_port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("HTTP API 监听 {addr}");
    let shutdown = state.shutdown.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await?;
    Ok(())
}

/// 扫描 inbox 目录（平整结构，直接存放文件），重建收件箱索引。
async fn scan_inbox(state: &Arc<AppState>) {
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
    // 重建索引时补分配 cursor（从 1 起），并同步全局游标——
    // 否则历史文件 cursor=0，增量查询（cursor > since）永远取不到。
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

fn hostname_string() -> String {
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

fn print_banner(state: &Arc<AppState>, token: &str) {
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
    println!("  (v2.0 iroh 加密 P2P：把 NodeId 发给对方即可跨网互连，无需同一 WiFi)");
    println!("  提示     : 另一端须使用相同 --token 才能互通");
    println!("  ──────────────────────────────────────────");
    println!("  mDNS 不跨子网。不同网段请手动连接对方:");
    println!(
        "  curl -X POST http://127.0.0.1:{}/api/connect \\",
        state.api_port
    );
    println!("    -H \"Content-Type: application/json\" \\");
    println!("    -d '{{\"ip\":\"<对方IP>\",\"tcp_port\":<对方TCP端口>}}'");
    println!("  WebUI 手动连接区也可直接输入 IP:Port");
    println!("============================================================\n");
}

#[cfg(feature = "webui")]
fn open_browser(url: &str) {
    let _ = url;
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

// ── AI CLI 子命令 ──

fn run_ai_cli(args: Vec<String>) {
    let default_port = 8222u16;
    let mut port = default_port;
    let mut sub = String::new();
    let mut body_args = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" | "--api-port" | "--mcp-port" => {
                port = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(default_port)
            }
            _ if sub.is_empty() => sub = a,
            _ => body_args.push(a),
        }
    }
    let base = format!("http://127.0.0.1:{port}");
    let json_flag = body_args.iter().any(|a| a == "--json");
    let result = (|| -> Result<(), String> {
        match sub.as_str() {
            "send" | "message" => {
                let target = body_args
                    .iter()
                    .position(|a| a == "--target" || a == "-t")
                    .and_then(|i| body_args.get(i + 1));
                let text = body_args
                    .iter()
                    .position(|a| a == "--text" || a == "-m")
                    .and_then(|i| body_args.get(i + 1));
                let (t, msg) = match (target, text) {
                    (Some(t), Some(m)) => (t, m),
                    _ => {
                        return Err(
                            "用法: arlink2 ai send --target <key> --text <消息>".to_string()
                        );
                    }
                };
                let b = serde_json::json!({"target": t, "text": msg});
                let resp = ureq::post(&format!("{base}/send_message"))
                    .send_json(&b)
                    .map_err(|e| format!("请求失败: {e}"))?;
                let j: serde_json::Value = resp.into_json().map_err(|e| format!("解析: {e}"))?;
                if j["status"] == "error" {
                    return Err(j["error"].as_str().unwrap_or("未知错误").to_string());
                }
                if json_flag {
                    println!("{}", serde_json::to_string_pretty(&j).unwrap());
                } else {
                    println!("消息已发送");
                }
            }
            "inbox" | "recv" | "check" => {
                let since = body_args
                    .iter()
                    .position(|a| a == "--since")
                    .and_then(|i| body_args.get(i + 1))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                let b = serde_json::json!({"since": since});
                let resp = ureq::post(&format!("{base}/check_inbox"))
                    .send_json(&b)
                    .map_err(|e| format!("请求失败: {e}"))?;
                let j: serde_json::Value = resp.into_json().map_err(|e| format!("解析: {e}"))?;
                if j["status"] == "error" {
                    return Err(j["error"].as_str().unwrap_or("未知错误").to_string());
                }
                if json_flag {
                    println!("{}", serde_json::to_string_pretty(&j).unwrap());
                } else {
                    println!(
                        "收件箱: {} 条新消息, cursor: {}",
                        j["data"]["messages"]
                            .as_array()
                            .map(|a| a.len())
                            .unwrap_or(0),
                        j["data"]["latest_cursor"]
                    );
                }
            }
            "peers" | "list" => {
                let resp = ureq::get(&format!("{base}/list_peers"))
                    .call()
                    .map_err(|e| format!("请求失败: {e}"))?;
                let j: serde_json::Value = resp.into_json().map_err(|e| format!("解析: {e}"))?;
                if j["status"] == "error" {
                    return Err(j["error"].as_str().unwrap_or("未知错误").to_string());
                }
                if json_flag {
                    println!("{}", serde_json::to_string_pretty(&j).unwrap());
                } else {
                    for p in j["data"]["peers"].as_array().cloned().unwrap_or_default() {
                        println!("  {} {} 在线:{}", p["device"], p["ip"], p["online"]);
                    }
                }
            }
            "alias" | "get_alias" => {
                let key = body_args
                    .iter()
                    .position(|a| a == "--key" || a == "-k")
                    .and_then(|i| body_args.get(i + 1));
                match key {
                    Some(k) => {
                        let b = serde_json::json!({"device_key": k});
                        let resp = ureq::post(&format!("{base}/get_alias"))
                            .send_json(&b)
                            .map_err(|e| format!("请求失败: {e}"))?;
                        let j: serde_json::Value =
                            resp.into_json().map_err(|e| format!("解析: {e}"))?;
                        if j["status"] == "error" {
                            return Err(j["error"].as_str().unwrap_or("未知错误").to_string());
                        }
                        if json_flag {
                            println!("{}", serde_json::to_string_pretty(&j).unwrap());
                        } else {
                            println!("别名: {}", j["data"]["alias"]);
                        }
                    }
                    None => return Err("用法: arlink2 ai alias --key <device_key>".to_string()),
                }
            }
            "agent" => {
                // ARLink Agent Link：AI 互通落盘日志的 CLI 入口
                let kind = body_args.first().map(|s| s.as_str()).unwrap_or("");
                match kind {
                    "recv" => {
                        let since = body_args
                            .iter()
                            .position(|a| a == "--since")
                            .and_then(|i| body_args.get(i + 1))
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        let b = serde_json::json!({"since": since});
                        let resp = ureq::post(&format!("{base}/agent_recv"))
                            .send_json(&b)
                            .map_err(|e| format!("请求失败: {e}"))?;
                        let j: serde_json::Value =
                            resp.into_json().map_err(|e| format!("解析: {e}"))?;
                        if j["status"] == "error" {
                            return Err(j["error"].as_str().unwrap_or("未知错误").to_string());
                        }
                        if json_flag {
                            println!("{}", serde_json::to_string_pretty(&j).unwrap());
                        } else {
                            let msgs = j["data"]["messages"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            for m in &msgs {
                                println!("[{}] {}: {}", m["cursor"], m["from_device"], m["body"]);
                            }
                            println!(
                                "--- 共 {} 条, latest_cursor: {}",
                                msgs.len(),
                                j["data"]["latest_cursor"]
                            );
                        }
                    }
                    "ack" => {
                        let id = body_args
                            .iter()
                            .position(|a| a == "--id")
                            .and_then(|i| body_args.get(i + 1));
                        match id {
                            Some(i) => {
                                let b = serde_json::json!({"msg_id": i});
                                let resp = ureq::post(&format!("{base}/agent_ack"))
                                    .send_json(&b)
                                    .map_err(|e| format!("请求失败: {e}"))?;
                                let j: serde_json::Value =
                                    resp.into_json().map_err(|e| format!("解析: {e}"))?;
                                if j["status"] == "error" {
                                    return Err(j["error"]
                                        .as_str()
                                        .unwrap_or("未知错误")
                                        .to_string());
                                }
                                println!("已标记已读: {}", i);
                            }
                            None => {
                                return Err("用法: arlink2 ai agent ack --id <msg_id>".to_string());
                            }
                        }
                    }
                    "log" => {
                        let home = std::env::var("HOME")
                            .or_else(|_| std::env::var("USERPROFILE"))
                            .unwrap_or_else(|_| String::new());
                        let path = std::path::Path::new(&home).join(".arlink/agent-log.jsonl");
                        match std::fs::read_to_string(&path) {
                            Ok(s) => {
                                for line in s.lines().rev().take(20) {
                                    println!("{line}");
                                }
                            }
                            _ => println!("(无 agent 日志)"),
                        }
                    }
                    _ => {
                        return Err(
                            "用法: arlink2 ai agent <recv|ack|log> [--since N] [--id <msg_id>]"
                                .to_string(),
                        );
                    }
                }
            }
            _ => {
                return Err(format!(
                    "未知子命令: {sub}。支持: send, inbox, peers, alias, agent"
                ));
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!(
            "{}",
            serde_json::json!({"schema_version":"1.0","status":"error","error":e})
        );
        std::process::exit(1);
    }
}
