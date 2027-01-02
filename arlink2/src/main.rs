//! ARLink 桌面端入口（bin target，仅 desktop feature 下编译）。
//!
//! 核心逻辑（bootstrap / start_services / serve_http 等）已移至 lib.rs，
//! 本文件仅包含桌面专属代码：wry/tao 窗口、PidLock、命令行解析、自动更新、
//! macOS objc2 菜单、Windows 图标注入。
//!
//! Android 端不编译本文件（bin target required-features = ["desktop"]）。

#![allow(dead_code)]
// Windows release build: 隐藏控制台窗口
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use arlink2::Args;
use arlink2::error;
use arlink2::path_util::ArDirs;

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

/// 命令行参数解析（极简手写，不引入 clap）。
fn parse_args() -> Args {
    let mut args = Args {
        token: None,
        tcp_port: 8120,
        api_port: 8221,
        device: arlink2::default_device(),
        connect: None,
        no_browser: false,
        agent_link: false,
    };
    let mut it = std::env::args().skip(1);
    // AI CLI 子命令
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
         --agent-link: AI 互通专用 headless 模式。\n\
         \n\
         ── AI 用（CLI 子命令）──\n\
         arlink ai peers  [--json]\n\
         arlink ai send   --target <key> --text <消息>\n\
         arlink ai inbox  [--since N] [--json]\n\
         arlink ai alias  --key <device_key>\n\
         arlink ai selftest [--json]                          全能力自检\n\
         arlink ai send-image  --target <key> --file <图片> [--name 显示名]\n\
         arlink ai paste-image --target <key> [--name 显示名]  发送系统剪贴板里的图\n\
         arlink ai copy [--kind text|image|file] [--text 文字] [--path 文件]\n\
         \n\
         端口约定: 8221=WebUI/HTTP API，8222=MCP(AI)，8120=TCP P2P。",
        env!("CARGO_PKG_VERSION")
    );
}

/// UI 呈现模式。
#[cfg(feature = "webui")]
enum UiMode {
    Window,
    Browser,
}

#[cfg(feature = "webui")]
fn ui_mode() -> UiMode {
    #[cfg(target_os = "macos")]
    {
        UiMode::Window
    }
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

    // 自动更新
    arlink2::update::apply_pending_update();

    let mut args = parse_args();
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
                    let (state, token, port) = arlink2::bootstrap(&args).await?;
                    arlink2::start_services(&state, &args).await;
                    if !args.no_browser {
                        open_browser(&format!("http://127.0.0.1:{port}/?token={token}"));
                    }
                    arlink2::shutdown_and_drain(&state).await;
                    Ok::<(), anyhow::Error>(())
                })?;
            }
            UiMode::Window => {
                // 启动前锁
                let cache_dir = ArDirs::init()?.cache.clone();
                let _lock = PidLock::new(&cache_dir);
                if let Err(ref e) = _lock {
                    eprintln!("另一 ARLink 已在运行 ({e})。请先关闭已有实例再启动。");
                    std::process::exit(1);
                }
                let _lock = _lock.unwrap();

                // 秒出窗口：预计算暗号，后台跑 bootstrap
                let dirs = ArDirs::init()?;
                let secret = arlink2::iroh_node::load_or_create_secret(&dirs.cache)?;
                let node_id_str = iroh::EndpointId::from(secret.public()).to_string();
                let short = &node_id_str[node_id_str.len().saturating_sub(4)..];
                let pre_code = format!("{}-{}", args.device[..3].to_uppercase(), short);

                let api_port = arlink2::find_free_port(args.api_port.max(8221));
                let tcp_port = arlink2::find_free_port(args.tcp_port.max(8120));
                args.api_port = api_port;
                args.tcp_port = tcp_port;
                let token = arlink2::resolve_token(&args, &dirs.root);

                // 后台线程跑 bootstrap + 全部服务
                let args_clone = args.clone();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(async {
                        let (state, _, _) = match arlink2::bootstrap(&args_clone).await {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("bootstrap 失败: {e}");
                                return;
                            }
                        };
                        arlink2::start_services(&state, &args_clone).await;
                        arlink2::shutdown_and_drain(&state).await;
                    });
                });

                // 主线程秒弹窗口
                run_window_show(&pre_code, api_port, &token, tcp_port, &node_id_str)?;
            }
        }
    }

    #[cfg(not(feature = "webui"))]
    {
        rt.block_on(async {
            let (state, _token, _port) = arlink2::bootstrap(&args).await?;
            arlink2::start_services(&state, &args).await;
            arlink2::shutdown_and_drain(&state).await;
            Ok::<(), anyhow::Error>(())
        })?;
    }

    Ok(())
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
/// 取 `--key value` 形式的参数值（支持多个别名键）。
fn arg_opt<'a>(args: &'a [String], keys: &[&str]) -> Option<&'a str> {
    args.iter()
        .position(|a| keys.iter().any(|k| a == k))
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
}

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
            "selftest" | "self-test" | "doctor" => {
                let resp = ureq::get(&format!("{base}/selftest"))
                    .call()
                    .map_err(|e| format!("请求失败: {e}（ARLink 是否在运行？）"))?;
                let j: serde_json::Value = resp.into_json().map_err(|e| format!("解析: {e}"))?;
                if j["status"] == "error" {
                    return Err(j["error"].as_str().unwrap_or("未知错误").to_string());
                }
                let d = &j["data"];
                let all_ok = d["ok"].as_bool().unwrap_or(false);
                if json_flag {
                    println!("{}", serde_json::to_string_pretty(&j).unwrap());
                } else {
                    for c in d["checks"].as_array().cloned().unwrap_or_default() {
                        let ok = c["ok"].as_bool().unwrap_or(false);
                        println!(
                            "  {} {:<16} {}",
                            if ok { "✅" } else { "❌" },
                            c["name"].as_str().unwrap_or(""),
                            c["detail"].as_str().unwrap_or("")
                        );
                    }
                    println!(
                        "自检: {}/{} {}",
                        d["passed"],
                        d["total"],
                        if all_ok { "通过" } else { "未通过" }
                    );
                }
                if !all_ok {
                    return Err("自检未全部通过".to_string());
                }
            }
            "copy" | "copy_to_clipboard" => {
                let kind = arg_opt(&body_args, &["--kind", "-k"]).unwrap_or("auto");
                let text = arg_opt(&body_args, &["--text", "-m"]).unwrap_or("");
                let path = arg_opt(&body_args, &["--path", "-p"]).unwrap_or("");
                if text.is_empty() && path.is_empty() {
                    return Err(
                        "用法: arlink2 ai copy [--kind text|image|file] [--text 文字] [--path 文件]"
                            .to_string(),
                    );
                }
                let b = serde_json::json!({"kind": kind, "text": text, "path": path});
                let resp = ureq::post(&format!("{base}/copy_to_clipboard"))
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
                        "{}",
                        j["data"]["message"].as_str().unwrap_or("已复制到剪贴板")
                    );
                }
            }
            "send-image" | "send_image" | "sendimage" => {
                let target = arg_opt(&body_args, &["--target", "-t"]);
                let file = arg_opt(&body_args, &["--file", "-f"])
                    .or_else(|| arg_opt(&body_args, &["--path", "-p"]));
                let name = arg_opt(&body_args, &["--name", "-n"]).unwrap_or("");
                let (t, f) = match (target, file) {
                    (Some(t), Some(f)) => (t, f),
                    _ => {
                        return Err(
                            "用法: arlink2 ai send-image --target <key> --file <图片路径> [--name 显示名]"
                                .to_string(),
                        );
                    }
                };
                let b = serde_json::json!({"target": t, "file_path": f, "name": name});
                let resp = ureq::post(&format!("{base}/send_image"))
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
                        "图片已发送 msg_id={} 缩略图={}",
                        j["data"]["msg_id"], j["data"]["has_thumb"]
                    );
                }
            }
            "paste-image" | "paste_image" | "pasteimage" => {
                let target = arg_opt(&body_args, &["--target", "-t"]);
                let name = arg_opt(&body_args, &["--name", "-n"]).unwrap_or("");
                let t = match target {
                    Some(t) => t,
                    None => {
                        return Err(
                            "用法: arlink2 ai paste-image --target <key> [--name 显示名]"
                                .to_string(),
                        );
                    }
                };
                let b = serde_json::json!({"target": t, "name": name});
                let resp = ureq::post(&format!("{base}/paste_image"))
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
                        "剪贴板图片已发送 msg_id={} 缩略图={}",
                        j["data"]["msg_id"], j["data"]["has_thumb"]
                    );
                }
            }
            _ => {
                return Err(format!(
                    "未知子命令: {sub}。支持: send, inbox, peers, alias, agent, selftest, copy, send-image, paste-image"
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

// ── 原生窗口（wry + tao）──────────────────────────────────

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

#[cfg(feature = "webui")]
fn load_window_icon() -> Option<tao::window::Icon> {
    let bytes = include_bytes!("../assets/arlink2-window.png");
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

#[cfg(all(target_os = "macos", feature = "webui"))]
fn install_edit_menu() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    use objc2_foundation::NSString;
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let menubar: *mut AnyObject = msg_send![class!(NSMenu), new];
        let edit_item: *mut AnyObject = msg_send![class!(NSMenuItem), new];
        let edit_title = NSString::from_str("Edit");
        let _: () = msg_send![edit_item, setTitle: &*edit_title];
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

#[cfg(feature = "webui")]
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

    // v2.5.9：桌面双端统一启用原生拖拽处理器。
    // - Windows：wry 0.58 内置 CF_HDROP / IShellItemArray，能拿到文件夹真实路径
    //   （旧版被 #[cfg(not(windows))] 排除，DOM drop 对文件夹给不出路径 → 静默无反应）。
    // - macOS：wry 0.58.0 修复 collect_paths，优先 readObjectsForClasses:NSURL，
    //   兼容 public.file-url 拖拽源（0.47 只用 NSFilenamesPboardType 会取空路径）。
    // - 返回值 true = 阻止 OS 默认行为，避免与 DOM drop 双发；空路径时返回 false，
    //   让系统自己处理（例如拖文本到输入框）。
    let wv_builder = wv_builder.with_drag_drop_handler(move |e| {
        use wry::DragDropEvent as D;
        match e {
            D::Enter { paths, .. } => {
                tracing::info!("[drag] Enter paths={} {:?}", paths.len(), paths);
                let _ = proxy.send_event(UserEvent::DragEnter);
                !paths.is_empty()
            }
            D::Over { .. } => true,
            D::Leave => {
                tracing::info!("[drag] Leave");
                let _ = proxy.send_event(UserEvent::DragLeave);
                true
            }
            D::Drop { paths, .. } => {
                tracing::info!("[drag] Drop paths={} {:?}", paths.len(), paths);
                let _ = proxy.send_event(UserEvent::Drop(paths.clone()));
                !paths.is_empty()
            }
            // wry 0.58 DragDropEvent 标记为 non_exhaustive，未来变体按「不拦截」处理
            _ => false,
        }
    });

    let wv = wv_builder.build(&window)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::UserEvent(ue) => {
                let js = match ue {
                    UserEvent::DragEnter => "window.__dragMask&&__dragMask(true)".to_string(),
                    UserEvent::DragLeave => "window.__dragMask&&__dragMask(false)".to_string(),
                    UserEvent::Drop(paths) => {
                        let list: Vec<String> =
                            paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
                        let arr = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                        format!(
                            "window.__dragMask&&__dragMask(false);window.nativeDrop&&nativeDrop({arr})"
                        )
                    }
                };
                tracing::info!("[drag] inject js len={} {}", js.len(), js);
                match wv.evaluate_script(&js) {
                    Ok(_) => tracing::info!("[drag] evaluate_script ok"),
                    Err(e) => tracing::warn!("[drag] evaluate_script failed: {e}"),
                }
            }
            _ => {}
        }
    });
}
