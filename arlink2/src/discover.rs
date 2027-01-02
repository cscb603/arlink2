//! mDNS 设备发现 + 手动 IP 直连降级（§2.4）。
//!
//! Phase 1：实现手动直连握手（不依赖 mDNS）。
//! Phase 2：追加 mDNS 注册、广播浏览、离线检测。

use crate::error::Result;
use crate::message::{Envelope, MsgType, read_frame, write_frame};
use crate::state::{AppState, PeerInfo, SseEvent};
use anyhow::Context;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use tokio::net::TcpStream;

/// mDNS 服务类型（两端固定一致）。
pub const SERVICE_TYPE: &str = "_arlink._tcp.local.";

/// 离线判定阈值秒：连续约 3 次广播（30s×3）未见即离线（§2.4）。
const OFFLINE_AFTER_SECS: i64 = 100;

/// 探测本机主 LAN IPv4（UDP connect 技巧，不发实际数据包）。
fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    }
}

/// mDNS 注册 + 浏览 + 离线剪枝主循环（§2.4）。
pub async fn run_mdns(state: Arc<AppState>) -> Result<()> {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("mDNS 不可用（{e}），已降级为手动 IP+Token 连接");
            return Ok(());
        }
    };

    let ip = local_ipv4();
    let instance = format!(
        "arlink-{}-{}",
        state.device,
        &uuid::Uuid::new_v4().to_string()[..8]
    );
    let host = match ip {
        Some(v4) => format!("{v4}.local."),
        None => "arlink-host.local.".to_string(),
    };

    // TXT 记录：只广播 token 的 BLAKE3 摘要，不泄露明文（§2.4）
    let mut props: HashMap<String, String> = HashMap::new();
    props.insert("device".into(), state.device.clone());
    props.insert("hostname".into(), state.hostname.clone());
    props.insert("tcp_port".into(), state.tcp_port.to_string());
    props.insert("api_port".into(), state.api_port.to_string());
    props.insert("token_hash".into(), state.token_hash.clone());
    // v2.0：广播本机 iroh NodeId，供对端跨网寻址（§2.2#5）
    props.insert("node_id".into(), state.iroh.node_id().to_string());
    // 广播配对码，供对端 UI 显示及配对连接
    props.insert("pairing_code".into(), state.pairing_code.clone());

    let info = match ip {
        Some(v4) => ServiceInfo::new(
            SERVICE_TYPE,
            &instance,
            &host,
            IpAddr::V4(v4),
            state.tcp_port,
            props,
        ),
        None => ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", state.tcp_port, props)
            .map(|i| i.enable_addr_auto()),
    };
    let info = match info {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!("mDNS ServiceInfo 构造失败（{e}），降级手动连接");
            return Ok(());
        }
    };
    if let Err(e) = daemon.register(info) {
        tracing::warn!("mDNS 注册失败（{e}），降级手动连接");
        return Ok(());
    }
    tracing::info!("mDNS 已注册服务 {instance} ({SERVICE_TYPE})");

    let receiver = match daemon.browse(SERVICE_TYPE) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("mDNS 浏览失败（{e}），降级手动连接");
            return Ok(());
        }
    };

    // 后台：mDNS 启动 8 秒后无对端，自动扫描相邻子网（§2.4 跨子网降级）
    {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            auto_scan_adjacent_subnet(st).await;
        });
    }

    let mut prune = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => {
                let _ = daemon.shutdown();
                break;
            }
            _ = prune.tick() => {
                prune_offline(&state).await;
            }
            ev = receiver.recv_async() => {
                match ev {
                    Ok(ServiceEvent::ServiceResolved(info)) => {
                        handle_resolved(&state, &info, &instance).await;
                    }
                    Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                        tracing::debug!("mDNS 服务移除: {fullname}");
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

/// 处理一次 mDNS 解析结果，登记 / 刷新对端。
async fn handle_resolved(state: &Arc<AppState>, info: &ServiceInfo, my_instance: &str) {
    // 过滤自身
    if info.get_fullname().starts_with(my_instance) {
        return;
    }
    let get = |k: &str| info.get_property_val_str(k).unwrap_or("").to_string();
    let device = get("device");
    let peer_token_hash = get("token_hash");
    let tcp_port: u16 = get("tcp_port").parse().unwrap_or(0);
    let api_port: u16 = get("api_port").parse().unwrap_or(0);
    let hostname = get("hostname");
    let node_id = get("node_id");
    let pairing_code = get("pairing_code");
    if tcp_port == 0 {
        return;
    }
    // v2.3 / v2.5：黑名单 + 白名单准入过滤——被拒绝的设备即使仍在广播，也直接忽略。
    if state.is_peer_denied(&node_id).await {
        return;
    }
    let Some(ip) = info.get_addresses().iter().next().copied() else {
        return;
    };

    let token_ok = peer_token_hash == state.token_hash;
    // 双保险：IP + TCP 端口都等于本机，则是对端误报的本机回环
    if let Some(my) = local_ipv4()
        && ip == IpAddr::V4(my)
        && tcp_port == state.tcp_port
    {
        return;
    }
    // v2.1 身份撞车检测：对端广播的 node_id 与本机相同、但 IP 不是本机
    // → 一定是「secret key 被克隆到另一台机器」（Tailscale "Duplicate node key" 同款场景）。
    // 处理：告警 + 写重生标记（下次启动自动换新身份），且不将其登记为对端（身份重合无法通信）。
    if !node_id.is_empty()
        && node_id == state.iroh.node_id()
        && local_ipv4().map(IpAddr::V4) != Some(ip)
    {
        tracing::error!(
            "[identity] ⚠️ 检测到身份撞车：{ip} 上的设备与本机 node_id 完全相同（key 被克隆）。\
             已安排本机下次启动自动重生身份。"
        );
        crate::iroh_node::schedule_identity_regen(&state.dirs.cache);
        state.emit(SseEvent::new(
            "identity_conflict",
            json!({"peer_ip": ip.to_string(), "action": "已安排本机重启后自动更换身份，请重启 ARLink"}),
        ));
        return;
    }
    // 同网 mDNS 发现时保留对端暗号，供后续跨网按暗号复连
    let mut peer = PeerInfo {
        device: if device.is_empty() {
            "peer".into()
        } else {
            device
        },
        hostname,
        ip,
        tcp_port,
        api_port,
        node_id,
        pairing_code,
        token_hash: peer_token_hash,
        token_ok,
        online: true,
        last_seen: chrono::Utc::now().timestamp(),
    };
    // 若内存中已有该 NodeId 记录且保存了暗号，保留它（防止 mDNS 广播时暗号为空覆盖）
    {
        let peers = state.peers.read().await;
        if let Some(existing) = peers.get(&peer.key())
            && peer.pairing_code.is_empty()
            && !existing.pairing_code.is_empty()
        {
            peer.pairing_code = existing.pairing_code.clone();
        }
    }
    let key = peer.key();
    let is_new = {
        let mut peers = state.peers.write().await;
        let is_new = !peers.contains_key(&key);
        peers.insert(key, peer.clone());
        is_new
    };
    if is_new {
        tracing::info!(
            "mDNS 发现对端: {} @ {}:{} (token_ok={})",
            peer.device,
            ip,
            tcp_port,
            token_ok
        );
        state.emit(SseEvent::new(
            "peer",
            json!({"device": peer.device, "online": true, "hostname": peer.hostname, "ip": ip.to_string(), "token_ok": token_ok}),
        ));
    }
}

/// 剪枝：last_seen 超阈值的对端标记离线（§2.4）。
async fn prune_offline(state: &Arc<AppState>) {
    let now = chrono::Utc::now().timestamp();
    let mut peers = state.peers.write().await;
    for peer in peers.values_mut() {
        if peer.online && now - peer.last_seen > OFFLINE_AFTER_SECS {
            peer.online = false;
            tracing::info!("对端 {} 超时离线", peer.device);
            state.emit(SseEvent::new(
                "peer",
                json!({"device": peer.device, "online": false, "hostname": peer.hostname}),
            ));
        }
    }
}

/// 跨子网自动扫描降级（§2.4）。
///
/// mDNS 启动 8 秒后仍无在线对端，自动扫描相邻子网（如 192.168.1.x ↔ 192.168.2.x），
/// 对每个 IP 执行 TCP Hello 握手，Token 匹配则登记为对端。
async fn auto_scan_adjacent_subnet(state: Arc<AppState>) {
    // 先等 mDNS 有时间发现对端
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;

    // 已有非本机的在线对端 → 跳过扫描；仅有本机回环不算
    let my_ip = local_ipv4();
    let has_real_peer = state
        .peers
        .read()
        .await
        .values()
        .any(|p| p.online && Some(p.ip) != my_ip.map(IpAddr::V4));
    if has_real_peer {
        tracing::info!("子网扫描: 已有在线对端，跳过");
        return;
    }

    let Some(current_ip) = local_ipv4() else {
        tracing::warn!("子网扫描: 无法获取本机 IP，跳过");
        return;
    };
    let ip_str = current_ip.to_string();
    let parts: Vec<&str> = ip_str.split('.').collect();
    if parts.len() != 4 {
        return;
    }
    let third: u8 = match parts[2].parse() {
        Ok(v) => v,
        Err(_) => return,
    };
    let prefix = format!("{}.{}.", parts[0], parts[1]);
    let port = state.tcp_port;
    let my_ip_str = current_ip.to_string();

    // 尝试当前子网 + 相邻子网（如 192.168.2.x 本身，以及 1.x / 3.x）
    let adj = [third.saturating_sub(1), third, third + 1];
    for &sub in &adj {
        if sub == 0 || sub > 254 {
            continue;
        }
        tracing::info!("子网扫描: 扫描 {prefix}{sub}.x/24 端口 {port}");

        let mut handles = Vec::new();
        // 并发扫描前 50 个 IP（覆盖绝大多数家庭路由器分配范围）
        for suffix in 1..=50 {
            let target = format!("{prefix}{sub}.{suffix}");
            // 跳过本机 IP，避免把自己登记为对端
            if target == my_ip_str {
                continue;
            }
            let st = Arc::clone(&state);
            handles.push(tokio::spawn(async move {
                let ip: IpAddr = match target.parse() {
                    Ok(v) => v,
                    Err(_) => return None,
                };
                // 500ms 超时连接 + 握手
                match tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    manual_connect(&st, ip, port, 0),
                )
                .await
                {
                    Ok(Ok(peer)) => Some(peer.device),
                    _ => None,
                }
            }));
        }

        for h in handles {
            if let Ok(Some(device)) = h.await {
                tracing::info!("子网扫描: 在 {prefix}{sub}.x 发现对端 {device}");
            }
        }
        // 如果已发现非本机的对端，不再扫描更多子网
        let found_real = state
            .peers
            .read()
            .await
            .values()
            .any(|p| p.online && p.ip.to_string() != my_ip_str);
        if found_real {
            tracing::info!("子网扫描: 已发现对端，停止扫描");
            break;
        }
    }
}

/// 手动连接一个对端：Hello 握手校验 Token，成功则登记为在线对端。
pub async fn manual_connect(
    state: &Arc<AppState>,
    ip: IpAddr,
    tcp_port: u16,
    api_port: u16,
) -> Result<PeerInfo> {
    // 过滤本机回环：IP + TCP 端口都等于本机，则跳过
    if let Some(my) = local_ipv4()
        && ip == IpAddr::V4(my)
        && tcp_port == state.tcp_port
    {
        anyhow::bail!("连接目标是本机，跳过");
    }
    let addr = format!("{ip}:{tcp_port}");
    let mut stream = TcpStream::connect(&addr)
        .await
        .with_context(|| format!("TCP 连接失败: {addr}"))?;
    // Keepalive（Windows NAT 保活）
    let ka = socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(15));
    let s = socket2::SockRef::from(&stream);
    let _ = s.set_tcp_keepalive(&ka);
    let mut hello = Envelope::control(MsgType::Hello, &state.device, "peer", &state.token_hash);
    // v2.0：握手时带上本机 NodeId，服务端回 Ack 时同样带对端 NodeId 供跨网寻址
    hello.node_id = Some(state.iroh.node_id().to_string());
    // v2.2.2 传输修复：Hello 携带本机监听端口，供被动方登记我们的端口（否则它只知道临时源端口，回不来）
    hello.extra = Some(json!({
        "tcp_port": state.tcp_port,
        "api_port": state.api_port,
    }));
    write_frame(&mut stream, &hello, &[]).await?;
    let (resp, _) = read_frame(&mut stream)
        .await
        .context("对端未响应 Hello（可能 Token 不匹配已被断开）")?;
    let token_ok = resp.token_hash == state.token_hash;
    if !token_ok {
        anyhow::bail!("Token 摘要不匹配，拒绝登记");
    }
    // v2.2.2 传输修复：调用方未指定端口（传 0）时，从 Ack 的 extra 补齐，双向信息对称
    let resolved_api_port = if api_port != 0 {
        api_port
    } else if let Some(extra) = &resp.extra {
        extra
            .get("api_port")
            .and_then(|v| v.as_u64())
            .map(|v| v as u16)
            .unwrap_or(8221)
    } else {
        8221
    };
    let resolved_tcp_port = if tcp_port != 0 {
        tcp_port
    } else if let Some(extra) = &resp.extra {
        extra
            .get("tcp_port")
            .and_then(|v| v.as_u64())
            .map(|v| v as u16)
            .unwrap_or(8120)
    } else {
        8120
    };
    let info = PeerInfo {
        device: if resp.from.is_empty() {
            "peer".to_string()
        } else {
            resp.from.clone()
        },
        hostname: String::new(),
        ip,
        tcp_port: resolved_tcp_port,
        api_port: resolved_api_port,
        node_id: resp.node_id.clone().unwrap_or_default(),
        pairing_code: String::new(),
        token_hash: resp.token_hash.clone(),
        token_ok,
        online: true,
        last_seen: chrono::Utc::now().timestamp(),
    };
    // v2.3 / v2.5：黑名单 + 白名单准入过滤——握手后不合规的对端不登记、不落盘。
    // 覆盖子网扫描 / 一键扫描等「先连后知身份」的路径。
    if state.is_peer_denied(&info.node_id).await {
        anyhow::bail!("对端被本机拒绝（已拉黑或不在「我的设备」中），拒绝登记");
    }
    // v2.2.4 优化：只在状态真正变化时才广播 SSE + 落盘。
    // `auto_reconnect` 每 15 秒会对**已在线**对端再调一次本函数做存活检测；
    // 若无脑广播 + 写盘，就会周期性刷前端 UI（SSE "peer" 事件触发界面重绘）
    // 并产生无谓磁盘 IO，设备越多越明显。
    let changed = {
        let mut lock = state.peers.write().await;
        let key = info.key();
        let changed = match lock.get(&key) {
            Some(old) => {
                !(old.online
                    && old.ip == info.ip
                    && old.tcp_port == info.tcp_port
                    && old.api_port == info.api_port
                    && old.node_id == info.node_id)
            }
            None => true,
        };
        lock.insert(key, info.clone());
        changed
    };
    if changed {
        state.emit(SseEvent::new(
            "peer",
            json!({"device": info.device, "online": true, "hostname": info.hostname, "ip": ip.to_string()}),
        ));
        // 连上后持久化已知设备列表
        save_known_peers(state).await;
        tracing::info!("手动连接对端成功: {} ({})", info.device, addr);
    } else {
        tracing::debug!(
            "存活检测通过（状态未变，跳过广播/落盘）: {} ({})",
            info.device,
            addr
        );
    }
    Ok(info)
}

/// 全子网一键扫描：扫描当前子网 1-254 的 TCP 8120 端口。
/// 返回发现的 ARLink 对端信息（设备名 + IP + 配对码）。
pub async fn scan_lan(state: &Arc<AppState>) -> Vec<serde_json::Value> {
    let Some(my_ip) = local_ipv4() else {
        return vec![];
    };
    let ip_str = my_ip.to_string();
    let parts: Vec<&str> = ip_str.split('.').collect();
    if parts.len() != 4 {
        return vec![];
    }
    let prefix = format!("{}.{}.{}.", parts[0], parts[1], parts[2]);
    let port = state.tcp_port;
    let my_ip_str = my_ip.to_string();

    tracing::info!("一键扫描: 扫描 {prefix}x/24 端口 {port}");

    let mut handles = Vec::new();
    for suffix in 1..=254 {
        let target = format!("{prefix}{suffix}");
        if target == my_ip_str {
            continue;
        }
        let st = Arc::clone(state);
        handles.push(tokio::spawn(async move {
            let ip: IpAddr = match target.parse() {
                Ok(v) => v,
                Err(_) => return None,
            };
            match tokio::time::timeout(
                std::time::Duration::from_millis(300),
                manual_connect(&st, ip, port, 0),
            )
            .await
            {
                Ok(Ok(peer)) => Some(serde_json::json!({
                    "device": peer.device,
                    "ip": peer.ip.to_string(),
                    "hostname": peer.hostname,
                    "node_id": peer.node_id,
                    "online": true,
                })),
                _ => None,
            }
        }));
    }

    let mut found = Vec::new();
    for h in handles {
        if let Some(info) = h.await.unwrap_or(None) {
            let dev = info["device"].as_str().unwrap_or("?");
            tracing::info!("一键扫描: 发现 {dev}");
            found.push(info);
        }
    }
    tracing::info!("一键扫描: 共发现 {} 台设备", found.len());
    found
}

/// 按 NodeId 登记 / 刷新一个在线对端（v2.0 跨网发现核心）。
///
/// 跨网对端没有有效 LAN IP，仅凭 NodeId 寻址，故本函数以 `node_id` 为主键：
///   - 已存在（可能是 mDNS 先按同一 NodeId 发现的同一对端）→ 保留其真实
///     IP / hostname / 端口，仅刷新 online / last_seen / device / token_ok；
///   - 新对端（纯跨网，无 LAN 地址）→ 以 `0.0.0.0:0` 占位（WebUI 显示「远程」），
///     待后续 mDNS 补全真实地址；
///   - 仅在「新对端」或「离线转在线」时推 SSE `peer` 事件，避免刷屏；
///   - 末尾持久化 known_peers，保证重启后仍能凭 NodeId 复连。
pub async fn upsert_peer_online(
    state: &Arc<AppState>,
    node_id: &str,
    device: &str,
    token_ok: bool,
) {
    // 过滤空 NodeId 与本机自身。
    // v2.1 撞车加固：能走到这里说明是**从网络上收到的远端握手/消息**，若对方自称的
    // node_id 与本机相同，必是 key 克隆（本机 iroh 不会跟自己握手）→ 触发自愈。
    if node_id.is_empty() {
        return;
    }
    // v2.3 / v2.5：黑名单 + 白名单准入过滤——被拒绝的设备握手/消息一律忽略。
    if state.is_peer_denied(node_id).await {
        return;
    }
    if node_id == state.iroh.node_id() {
        tracing::error!(
            "[identity] ⚠️ 收到与本机 node_id 相同的远端握手（device={device}），key 被克隆，已安排重启后自动更换身份"
        );
        crate::iroh_node::schedule_identity_regen(&state.dirs.cache);
        state.emit(SseEvent::new(
            "identity_conflict",
            json!({"peer_device": device, "action": "已安排本机重启后自动更换身份，请重启 ARLink"}),
        ));
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let (is_new, was_offline, snapshot) = {
        let mut peers = state.peers.write().await;
        match peers.get_mut(node_id) {
            Some(p) => {
                let was_offline = !p.online;
                p.online = true;
                p.last_seen = now;
                p.token_ok = token_ok;
                if !device.is_empty() {
                    p.device = device.to_string();
                }
                (false, was_offline, p.clone())
            }
            None => {
                let p = PeerInfo {
                    device: if device.is_empty() {
                        "peer".into()
                    } else {
                        device.to_string()
                    },
                    hostname: String::new(),
                    ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    tcp_port: 0,
                    api_port: 0,
                    node_id: node_id.to_string(),
                    pairing_code: String::new(),
                    // token_ok 已在握手 / handler 层校验通过，用本机 hash 占位即可
                    token_hash: state.token_hash.clone(),
                    token_ok,
                    online: true,
                    last_seen: now,
                };
                peers.insert(node_id.to_string(), p.clone());
                (true, true, p)
            }
        }
    };
    if is_new || was_offline {
        let short = &node_id[..node_id.len().min(8)];
        tracing::info!(
            "iroh 发现对端: {} (node_id={short}…, token_ok={token_ok})",
            snapshot.device
        );
        state.emit(SseEvent::new(
            "peer",
            json!({
                "device": snapshot.device,
                "online": true,
                "hostname": snapshot.hostname,
                "ip": snapshot.ip.to_string(),
                "token_ok": token_ok,
                "node_id": node_id,
            }),
        ));
    }
    // 在线状态变化时持久化（保留 pairing_code 等元数据）
    save_known_peers(state).await;
}

/// 将对端标记离线（仅在状态确实从在线→离线时生效），并推 SSE 让界面实时刷新。
///
/// 设计修复：v2.0 此前只有 `upsert_peer_online` 单向置在线，**没有任何路径把对端
/// 置回离线**。一旦握手成功标记 online=true，之后即使对端真的掉线/重启，UI 仍会
/// 长久显示「已连接」（虚假连接），用户发消息却送不到。本函数配合 `auto_reconnect`
/// 的存活检测，对连不上的在线对端补刀置离线，彻底消除「假在线」。
pub async fn mark_peer_offline(state: &Arc<AppState>, node_id: &str) {
    let (changed, device) = {
        let mut peers = state.peers.write().await;
        match peers.get_mut(node_id) {
            Some(p) if p.online => {
                let dev = p.device.clone();
                p.online = false;
                p.last_seen = chrono::Utc::now().timestamp();
                (true, dev)
            }
            _ => (false, String::new()),
        }
    };
    if changed {
        tracing::warn!(
            "[peer] 对端离线（存活检测失败）: {} ({})",
            device,
            &node_id[..node_id.len().min(8)]
        );
        state.emit(SseEvent::new(
            "peer",
            json!({
                "device": device,
                "online": false,
                "node_id": node_id,
                "reason": "liveness_check_failed",
            }),
        ));
        save_known_peers(state).await;
    }
}

/// 通过配对码查找已知设备（当前 peers 表或持久化 known_peers），并发起 iroh 握手。
///
/// 关键设计：跨网时 mDNS 广播不可达，因此 pairing_code 必须能从持久化记录中
/// 反查到 NodeId。首次同网配对成功后 known_peers.json 会保存 pairing_code，
/// 之后跨网仅凭暗号即可复连。若完全找不到，则给出明确原因和解决办法。
/// PEX（设备圈自动互相介绍，v2.1.1）：把本机地址簿里「有 NodeId 且 token 匹配」
/// 的设备打包成 JSON 列表，随 Hello/Ack 的 extra 捎带给对端。
/// 对端学到陌生设备后登记为离线占位，auto_reconnect 会自动经中继握手 →
/// 圈内任何两台连过一次，第三台/第五台无需任何输入即可全网互认。
pub async fn pex_list(state: &Arc<AppState>, exclude_node_id: &str) -> serde_json::Value {
    let peers = state.peers.read().await;
    let list: Vec<serde_json::Value> = peers
        .values()
        // v2.2.5：只传播**验证过**的设备（`last_seen > 0`，即真正握手成功过的）。
        // 旧实现会把 PEX 学到的离线占位（last_seen=0、从没连通过）原样再广播出去，
        // 导致垃圾节点在设备间指数扩散——实测 Mac 从 Win 一次学到 37 个，
        // 然后每个 15 秒周期对它们全量发起 iroh 中继握手，
        // 在第三方设备上刷出大量 `authentication failed` / `timed out`。
        .filter(|p| {
            !p.node_id.is_empty()
                && p.token_ok
                && p.last_seen > 0
                && p.node_id != exclude_node_id
                && p.node_id != state.iroh.node_id()
        })
        .map(|p| {
            serde_json::json!({
                "device": p.device,
                "node_id": p.node_id,
                "pairing_code": p.pairing_code,
            })
        })
        .collect();
    serde_json::Value::Array(list)
}

/// 消化对端捎带的 PEX 列表：陌生设备登记为离线占位并持久化。
/// 返回新学到的设备数。真实性由后续 iroh 握手保证（Ack 校验 token_hash），
/// 这里只登记线索，不直接标在线。
pub async fn learn_pex(state: &Arc<AppState>, extra: &Option<serde_json::Value>) -> usize {
    let Some(list) = extra
        .as_ref()
        .and_then(|e| e.get("pex"))
        .and_then(|v| v.as_array())
    else {
        return 0;
    };
    // v2.2.5 防护：限制单次学习条数与总表规模。
    // 对端可能捎带大量历史/无效节点（实测一次 37 条），若无节制地登记，
    // 每 15 秒的重连周期都会对它们全量发起 iroh 中继握手，白白消耗资源。
    const MAX_LEARN_PER_BATCH: usize = 8;
    const MAX_PEERS_TOTAL: usize = 32;
    let my_id = state.iroh.node_id().to_string();
    let mut learned = 0usize;
    {
        let mut peers = state.peers.write().await;
        for item in list {
            if learned >= MAX_LEARN_PER_BATCH || peers.len() >= MAX_PEERS_TOTAL {
                break;
            }
            let nid = item.get("node_id").and_then(|v| v.as_str()).unwrap_or("");
            if nid.len() != 64 || nid == my_id {
                continue;
            }
            if peers.values().any(|p| p.node_id == nid) {
                continue; // 已认识
            }
            let device = item
                .get("device")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pairing_code = item
                .get("pairing_code")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            peers.insert(
                nid.to_string(),
                PeerInfo {
                    device,
                    hostname: String::new(),
                    ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    tcp_port: 0,
                    api_port: 0,
                    node_id: nid.to_string(),
                    pairing_code,
                    token_hash: state.token_hash.clone(),
                    token_ok: true,
                    online: false,
                    last_seen: 0,
                },
            );
            learned += 1;
        }
    }
    if learned > 0 {
        save_known_peers(state).await;
        tracing::info!("[pex] 从对端学到 {learned} 个新设备（将自动尝试中继握手）");
    }
    learned
}

/// 从任意粘贴文本中提取 64 位 hex NodeId（邀请码内嵌的完整身份码）。
/// 容忍用户粘贴整段邀请文案 / 前后带别的字符，只认连续 64 个 hex。
fn extract_node_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut len = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        if b.is_ascii_hexdigit() {
            if len == 0 {
                start = i;
            }
            len += 1;
            if len == 64 {
                // 确认后一个字符不是 hex（避免截取更长 hash 的一段）
                let next_is_hex = bytes.get(i + 1).is_some_and(|c| c.is_ascii_hexdigit());
                if !next_is_hex {
                    return Some(text[start..start + 64].to_ascii_lowercase());
                }
                // 更长的 hex 串：跳过这一整段
                len = 65;
            }
        } else {
            len = 0;
        }
    }
    None
}

pub async fn connect_by_pair_code(state: &Arc<AppState>, code: &str) -> Result<PeerInfo> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        anyhow::bail!("暗号不能为空");
    }

    // 0) 邀请码直连（v2.1.1）：输入中若含 64 位 hex NodeId（「📋 复制邀请码」
    //    产生的整段文本粘贴进来即可，无需用户手抄），直接凭 NodeId 经中继握手。
    //    这是「两台从没同网见过面的电脑」唯一的首连通路（Syncthing 设备 ID 同款惯例）。
    if let Some(nid) = extract_node_id(trimmed) {
        if nid == *state.iroh.node_id() {
            anyhow::bail!("这是本机自己的邀请码，请粘贴对方的");
        }
        iroh_handshake(state, &nid).await?;
        let peers = state.peers.read().await;
        return peers
            .values()
            .find(|p| p.node_id == nid)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("握手后未找到设备记录"));
    }

    // 1) 先在当前内存 peers 表中找
    let from_peers = {
        let peers = state.peers.read().await;
        peers
            .values()
            .find(|p| {
                !p.pairing_code.is_empty()
                    && p.pairing_code.eq_ignore_ascii_case(trimmed)
                    && !p.node_id.is_empty()
            })
            .cloned()
    };

    // 2) 内存没有则从 known_peers.json 反查 NodeId
    let peer = if let Some(p) = from_peers {
        p
    } else {
        let path = state.dirs.root.join("known_peers.json");
        let data = match tokio::fs::read_to_string(&path).await {
            Ok(s) => s,
            Err(_) => {
                anyhow::bail!(
                    "未找到暗号「{trimmed}」对应的设备。首次跨网连接需要先同网配对一次，或让对方输入你的暗号连你。"
                );
            }
        };
        #[derive(serde::Deserialize)]
        struct KnownPeer {
            #[serde(default)]
            node_id: String,
            #[serde(default)]
            pairing_code: String,
            #[serde(default)]
            device: String,
            #[serde(default)]
            ip: Option<IpAddr>,
            #[serde(default)]
            tcp_port: u16,
            #[serde(default)]
            api_port: u16,
        }
        let known: Vec<KnownPeer> = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(_) => {
                anyhow::bail!(
                    "未找到暗号「{trimmed}」对应的设备。首次跨网连接需要先同网配对一次，或让对方输入你的暗号连你。"
                );
            }
        };
        let matched = known.iter().find(|p| {
            !p.pairing_code.is_empty()
                && p.pairing_code.eq_ignore_ascii_case(trimmed)
                && !p.node_id.is_empty()
        });
        let Some(kp) = matched else {
            anyhow::bail!(
                "未找到暗号「{trimmed}」对应的设备。首次跨网连接需要先同网配对一次，或让对方输入你的暗号连你。"
            );
        };
        // 预登记到 peers 表（离线占位），握手成功后会刷新为在线
        let peer = PeerInfo {
            device: kp.device.clone(),
            hostname: String::new(),
            ip: kp.ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            tcp_port: kp.tcp_port,
            api_port: kp.api_port,
            node_id: kp.node_id.clone(),
            pairing_code: kp.pairing_code.clone(),
            token_hash: state.token_hash.clone(),
            token_ok: true,
            online: false,
            last_seen: 0,
        };
        state
            .peers
            .write()
            .await
            .insert(kp.node_id.clone(), peer.clone());
        peer
    };

    // 3) 对目标 NodeId 发起 iroh 握手
    iroh_handshake(state, &peer.node_id).await?;

    // 4) 握手成功后返回最新记录
    let peers = state.peers.read().await;
    peers
        .values()
        .find(|p| p.node_id == peer.node_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("握手后未找到设备记录"))
}

///
/// 流程：`connect(NodeId, ALPN_MSG)` → `open_bi` → 写 Hello(带本机 NodeId) →
/// `finish` → 读 Ack → 校验 Token → 以**连接的 `remote_id`**（防伪造）为可信
/// NodeId、`Ack.from` 为设备名调用 `upsert_peer_online`。仅凭 NodeId 即可跨网。
pub async fn iroh_handshake(state: &Arc<AppState>, node_id_str: &str) -> Result<()> {
    use std::str::FromStr;
    if node_id_str.is_empty() {
        anyhow::bail!("目标 NodeId 为空，无法握手");
    }
    if node_id_str == state.iroh.node_id() {
        anyhow::bail!("目标是本机 NodeId，跳过");
    }
    let node_id = iroh::EndpointId::from_str(node_id_str)
        .map_err(|e| anyhow::anyhow!("NodeId 解析失败 ({node_id_str}): {e}"))?;
    // ── 设计修复：握手连接加 8s 超时 ──
    // 旧实现 `state.iroh.connect(...).await` 无超时：对端离线但 NodeId 仍被 relay
    // 解析到的场景，connect 会长时间挂起（拖慢启动复连 / auto_reconnect 卡死），
    // 极端情况下握手「成功」却连到错误/幽灵节点 → 标记假在线。加超时后，连不上的
    // 对端立即失败、绝不产生假在线状态。
    let t0 = std::time::Instant::now();
    tracing::info!("[handshake] 开始 iroh 连接 {node_id_str}");
    let conn: iroh::endpoint::Connection = match tokio::time::timeout(
        std::time::Duration::from_secs(8),
        state.iroh.connect(node_id, crate::iroh_node::ALPN_MSG),
    )
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            tracing::warn!("[handshake] iroh 连接失败 {node_id_str}: {e}");
            return Err(anyhow::anyhow!("iroh 握手连接失败: {node_id_str}: {e}"));
        }
        Err(_) => {
            tracing::warn!(
                "[handshake] iroh 连接超时(8s) {node_id_str}：对端可能离线/不可达（不标记在线）"
            );
            return Err(anyhow::anyhow!(
                "iroh 握手连接超时(8s): {node_id_str}（对端可能离线）"
            ));
        }
    };
    tracing::info!(
        "[handshake] iroh 连接建立 {node_id_str}，耗时 {:?}",
        t0.elapsed()
    );
    let (mut send, mut recv) = conn.open_bi().await.context("iroh open_bi 失败")?;
    let mut hello = Envelope::control(MsgType::Hello, &state.device, "peer", &state.token_hash);
    hello.node_id = Some(state.iroh.node_id().to_string());
    // PEX：随 Hello 捎带本机地址簿，让对端认识圈内其他设备
    hello.extra = Some(serde_json::json!({"pex": pex_list(state, node_id_str).await}));
    write_frame(&mut send, &hello, &[]).await?;
    send.finish().context("iroh send.finish 失败")?;
    let (ack, _) = read_frame(&mut recv)
        .await
        .context("对端未响应 Hello（可能 Token 不匹配已被拒绝）")?;
    if ack.token_hash != state.token_hash {
        anyhow::bail!("Token 摘要不匹配，拒绝登记");
    }
    // 以连接握手得到的 remote_id 为可信 NodeId（防对端在帧内伪造 node_id）
    let trusted = conn.remote_id().to_string();
    upsert_peer_online(state, &trusted, &ack.from, true).await;
    // PEX：消化对端 Ack 捎带的设备圈名单
    learn_pex(state, &ack.extra).await;
    // 握手成功即持久化（确保 pairing_code/NodeId 关系落地，跨网复连可用）
    save_known_peers(state).await;
    tracing::info!(
        "[handshake] 对端确认 Ack，握手完成 {node_id_str}，总耗时 {:?}",
        t0.elapsed()
    );
    Ok(())
}

/// 自动重连 + 存活检测后台任务：每 15s 遍历所有「记住的」对端。
///
/// 双职责（修复「虚假连接」根因）：
///   1) 离线对端 → 尝试重连（原行为）。
///   2) 在线对端 → 做存活检测；若探测失败（对端已掉线/重启/换网），
///      `mark_peer_offline` 置离线并推 SSE，UI 不再显示假在线。
///
/// 【v2.2.4 重大修正：改 TCP 优先 + iroh 回退】
/// 旧实现对**在线**对端只用 `iroh_handshake` 做存活检测。iroh 跨网走海外中继，
/// 国内链路常不通 → 明明在同一个局域网、TCP 直连可达的设备被误判离线，
/// 进而使 `send_message`/`send_file` 的 TCP 直连选路失效（peer.online=false），
/// 消息反而绕远路。同时每个周期都对全部节点发起 iroh 握手，在对端产生大量
/// 失败入站连接（实测安卓端持续刷 `authentication failed` / `timed out`）。
///
/// 现在与 `send_message`/`send_file` 的选路策略对称：
///   **有 LAN 地址 → 先 TCP 直连（秒回）；TCP 失败 → 再 iroh 跨网。**
pub async fn auto_reconnect(state: Arc<AppState>) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => {
                tracing::info!("自动重连任务收到关闭信号，停止");
                break;
            }
            _ = ticker.tick() => {}
        }
        // v2.2.4：先淘汰僵尸记录，否则 peers 表只增不减、每周期白白全量重试。
        prune_stale_peers(&state).await;
        // 取全部「记住且 token 匹配」的对端（含在线与离线），统一做握手/存活检测。
        let targets: Vec<(String, IpAddr, u16, u16, bool)> = {
            let peers = state.peers.read().await;
            peers
                .values()
                .filter(|p| p.token_ok && !p.node_id.is_empty())
                .map(|p| (p.node_id.clone(), p.ip, p.tcp_port, p.api_port, p.online))
                .collect()
        };
        if targets.is_empty() {
            continue;
        }
        for (node_id, ip, tcp_port, api_port, was_online) in &targets {
            if state.shutdown.is_cancelled() {
                return;
            }
            // ① 同网优先：有有效 LAN 地址就先走 TCP 直连（3s 超时，局域网秒回）
            let lan_reachable = *ip != IpAddr::V4(Ipv4Addr::UNSPECIFIED) && *tcp_port != 0;
            if lan_reachable {
                match manual_connect(&state, *ip, *tcp_port, *api_port).await {
                    Ok(_) => continue, // 仍在线，last_seen 已刷新
                    Err(e) => tracing::debug!("TCP 存活检测/重连 {ip}:{tcp_port} 失败: {e}"),
                }
            }
            // ② 跨网回退：iroh（仅当 TCP 不通或无 LAN 地址）
            #[cfg(target_os = "android")]
            {
                // Android：iroh 中继国内不通，跳过（避免每周期长时间挂起）。
                // TCP 失败且原本在线时不立即置离线，交由 prune_offline 按 last_seen 超时兜底，
                // 避免偶发抖动导致设备列表闪烁。
                if !lan_reachable {
                    tracing::debug!("跳过无 LAN 地址的跨网节点 {node_id}（安卓端不走 iroh）");
                }
                let _ = was_online; // 仅桌面分支使用，显式消费消除安卓 target 警告
                continue;
            }
            #[cfg(not(target_os = "android"))]
            {
                match iroh_handshake(&state, node_id).await {
                    Ok(()) => continue,
                    Err(e) => {
                        if *was_online {
                            tracing::warn!(
                                "存活检测: 在线对端 {node_id} TCP 与 iroh 均失败，置离线: {e}"
                            );
                            mark_peer_offline(&state, node_id).await;
                        } else {
                            tracing::debug!("iroh 重连 {node_id} 失败: {e}");
                        }
                    }
                }
            }
        }
    }
}

/// v2.2.4：淘汰失效的对端记录（僵尸清理）。
///
/// 背景：`known_peers.json` 只增不减。实测 Mac 端累积 40 条记录，其中 **36 条**
/// 是 `last_seen == 0`（从未握手成功过）的垃圾——开发测试残留、一次性配对、
/// 或早已不存在的设备。这些记录每个 15 秒周期都会被重试一遍：
///   - 本机白白消耗 CPU 与连接资源；
///   - 在对端产生大量失败入站连接（就是安卓端看到的 `authentication failed`）；
///   - 界面还会显示一堆根本不存在的设备。
///
/// 淘汰条件（`online == true` 的一律保留）：
///   - `last_seen == 0`：从未成功握过手，无保留价值；
///   - 离线超过 30 天：长期不在线，重新上线时会被 mDNS/扫描/暗号配对再次发现。
pub async fn prune_stale_peers(state: &Arc<AppState>) {
    const STALE_SECS: i64 = 30 * 86400;
    let now = chrono::Utc::now().timestamp();
    let dead: Vec<String> = {
        let peers = state.peers.read().await;
        peers
            .values()
            .filter(|p| {
                if p.online {
                    return false;
                }
                if p.last_seen == 0 {
                    return true;
                }
                now - p.last_seen > STALE_SECS
            })
            .map(|p| p.key())
            .collect()
    };
    if dead.is_empty() {
        return;
    }
    {
        let mut lock = state.peers.write().await;
        for k in &dead {
            lock.remove(k);
        }
    }
    tracing::info!(
        "淘汰 {} 条失效对端记录（从未连通或离线超 30 天）",
        dead.len()
    );
    save_known_peers(state).await;
}

/// 持久化已知设备到 `~/.arlink/known_peers.json`（重启后自动重连）。
pub async fn save_known_peers(state: &Arc<AppState>) {
    #[derive(serde::Serialize, Clone)]
    struct KnownPeer {
        device: String,
        hostname: String,
        ip: IpAddr,
        tcp_port: u16,
        api_port: u16,
        /// v2.0：跨网复连主键（重启后仅凭 NodeId 即可 iroh 复连）。
        node_id: String,
        /// v2.0：暗号（配对码），跨网复连时用户只需输入短暗号即可找到 NodeId。
        pairing_code: String,
        token_hash: String,
    }
    let peers = {
        let lock = state.peers.read().await;
        lock.values()
            .filter(|p| p.token_ok && (!p.node_id.is_empty() || p.tcp_port != 0))
            .map(|p| KnownPeer {
                device: p.device.clone(),
                hostname: p.hostname.clone(),
                ip: p.ip,
                tcp_port: p.tcp_port,
                api_port: p.api_port,
                node_id: p.node_id.clone(),
                pairing_code: p.pairing_code.clone(),
                token_hash: p.token_hash.clone(),
            })
            .collect::<Vec<_>>()
    };
    // v2.3 修复：peers 为空也必须落盘写 "[]"，否则残留旧的 known_peers.json，
    // 重启后 `load_known_peers` 会把已拉黑/已退组的设备又读回来。
    let path = state.dirs.root.join("known_peers.json");
    if let Ok(s) = serde_json::to_string_pretty(&peers) {
        let _ = tokio::fs::write(&path, s).await;
    }
}

/// 一键重置连接：清空所有已记忆的对端 + `~/.arlink/known_peers.json`。
///
/// 用途：当 known_peers.json 残留「虚假/离线」死节点（如曾自测的幽灵 win），
/// 启动时 `load_known_peers` 会无脑复连它们并在 UI 列出 → 用户误连「虚假 win」。
/// 点 ♻️ 重置即彻底遗忘所有旧记忆，mDNS/iroh 随后自动重新发现真实在线设备。
/// 返回清除的对端数量。
pub async fn reset_known_peers(state: &Arc<AppState>) -> usize {
    reset_peers_impl(state, false).await
}

/// v2.1.1 重置分两档（修复「重置误清地址簿 → 跨网配对码全部失效」回归）：
/// - 默认（`full=false`）：**只清幽灵**（无 node_id / token 不匹配的假节点），
///   真实设备（有 node_id 且 token_ok）仅置离线保留在地址簿——配对码/跨网复连不受影响。
/// - `full=true`：彻底遗忘所有设备（旧行为），仅在用户明确选择时使用，
///   且清空前自动备份 known_peers.json（带时间戳），可救回。
pub async fn reset_peers_impl(state: &Arc<AppState>, full: bool) -> usize {
    let path = state.dirs.root.join("known_peers.json");
    if full {
        // 全清前先备份（本次家庭跨网回归的教训：地址簿是跨网连接的命根子）
        if let Ok(data) = tokio::fs::read_to_string(&path).await
            && data.trim() != "[]"
            && !data.trim().is_empty()
        {
            let bak = state.dirs.root.join(format!(
                "known_peers.json.bak.{}",
                chrono::Local::now().format("%Y%m%d_%H%M%S")
            ));
            let _ = tokio::fs::write(&bak, &data).await;
        }
        let cleared = {
            let mut lock = state.peers.write().await;
            let n = lock.len();
            lock.clear();
            n
        };
        let _ = tokio::fs::write(&path, "[]\n").await;
        tracing::info!(
            "重置(全清)：清空 {} 个已知对端 + known_peers.json（已备份）",
            cleared
        );
        return cleared;
    }
    // 温和重置：只清幽灵，保留真实设备（置离线，随后 auto_reconnect 自动复连）
    let cleared = {
        let mut lock = state.peers.write().await;
        let before = lock.len();
        lock.retain(|_, p| !p.node_id.is_empty() && p.token_ok);
        for p in lock.values_mut() {
            p.online = false;
        }
        before - lock.len()
    };
    // 持久化保留下来的真实设备（覆盖掉文件里的幽灵条目）
    save_known_peers(state).await;
    tracing::info!(
        "重置(温和)：清掉 {} 个幽灵节点，真实设备保留在地址簿并将自动复连",
        cleared
    );
    cleared
}

/// 退出当前组并生成新组码（v2.3）：清空所有对端 + known_peers.json + 换新组码写配置。
/// 返回新组码。调用方（API 层）随后触发自重启以应用新 token。
pub async fn leave_group(state: &Arc<AppState>) -> String {
    {
        let mut lock = state.peers.write().await;
        lock.clear();
    }
    let _ = tokio::fs::write(state.dirs.root.join("known_peers.json"), "[]\n").await;
    let new_code = crate::gen_group_code();
    crate::save_group_code(&state.dirs.root, &new_code);
    tracing::info!("[group] 退出当前组，已生成新组码 {new_code}（重启后生效）");
    new_code
}

/// 加入指定组码（v2.3）：写入配置并清空旧对端。空码则自动生成一个。返回最终组码。
pub async fn join_group(state: &Arc<AppState>, code: &str) -> String {
    let code = code.trim().to_string();
    let code = if code.is_empty() {
        crate::gen_group_code()
    } else {
        code
    };
    {
        let mut lock = state.peers.write().await;
        lock.clear();
    }
    let _ = tokio::fs::write(state.dirs.root.join("known_peers.json"), "[]\n").await;
    crate::save_group_code(&state.dirs.root, &code);
    tracing::info!("[group] 加入组 {code}（重启后生效）");
    code
}

/// 单向拉黑某设备（v2.3）：加入黑名单 + 从 peers / known_peers 移除，即时生效、无需重启。
/// 返回是否实际拉黑（false = 已在黑名单）。
pub async fn block_peer(state: &Arc<AppState>, node_id: &str) -> bool {
    if node_id.is_empty() {
        return false;
    }
    let device = {
        let peers = state.peers.read().await;
        peers
            .get(node_id)
            .map(|p| p.device.clone())
            .unwrap_or_default()
    };
    let added = {
        let mut blocked = state.blocked.write().await;
        if blocked.contains_key(node_id) {
            false
        } else {
            blocked.insert(node_id.to_string(), device);
            true
        }
    };
    if added {
        {
            let mut peers = state.peers.write().await;
            peers.remove(node_id);
        }
        let snapshot = state.blocked.read().await.clone();
        crate::save_blocked(&state.dirs.root, &snapshot);
        save_known_peers(state).await;
        tracing::info!("[peer] 已拉黑设备 {}", &node_id[..node_id.len().min(8)]);
    }
    added
}

/// 解除拉黑（v2.3）：移出黑名单，设备下次被发现即可重新连接。返回是否实际移除。
pub async fn unblock_peer(state: &Arc<AppState>, node_id: &str) -> bool {
    if node_id.is_empty() {
        return false;
    }
    let removed = {
        let mut blocked = state.blocked.write().await;
        blocked.remove(node_id).is_some()
    };
    if removed {
        let snapshot = state.blocked.read().await.clone();
        crate::save_blocked(&state.dirs.root, &snapshot);
        tracing::info!("[peer] 已解除拉黑设备 {}", &node_id[..node_id.len().min(8)]);
    }
    removed
}

/// 启动时加载已知设备并尝试重连。
pub async fn load_known_peers(state: &Arc<AppState>) {
    let path = state.dirs.root.join("known_peers.json");
    let data = match tokio::fs::read_to_string(&path).await {
        Ok(s) => s,
        Err(_) => return,
    };
    #[derive(serde::Deserialize, Clone)]
    struct KnownPeer {
        ip: IpAddr,
        tcp_port: u16,
        api_port: u16,
        /// v2.0 复连主键；旧版 known_peers.json 无此字段 → 默认空串回退 TCP。
        #[serde(default)]
        node_id: String,
        /// v2.0 暗号；旧版无此字段 → 默认空串。
        #[serde(default)]
        pairing_code: String,
        #[allow(dead_code)]
        device: String,
        #[allow(dead_code)]
        hostname: String,
        #[allow(dead_code)]
        token_hash: String,
    }
    let peers: Vec<KnownPeer> = match serde_json::from_str(&data) {
        Ok(v) => v,
        Err(_) => return,
    };
    // 先把 pairing_code 等元数据补回到 peers 表（即使复连失败，跨网暗号查找也能工作）
    {
        let mut lock = state.peers.write().await;
        for p in &peers {
            if p.node_id.is_empty() {
                continue;
            }
            // v2.3 / v2.5：跳过被拒绝的设备，避免重启后又被加回
            if state.is_peer_denied(&p.node_id).await {
                continue;
            }
            if let Some(existing) = lock.get_mut(&p.node_id) {
                if !p.pairing_code.is_empty() && existing.pairing_code.is_empty() {
                    existing.pairing_code = p.pairing_code.clone();
                }
                continue;
            }
            // 预登记一条离线记录：保留配对码/NodeId，供 connect_by_pair_code 查找
            let peer = PeerInfo {
                device: p.device.clone(),
                hostname: p.hostname.clone(),
                ip: p.ip,
                tcp_port: p.tcp_port,
                api_port: p.api_port,
                node_id: p.node_id.clone(),
                pairing_code: p.pairing_code.clone(),
                token_hash: state.token_hash.clone(),
                token_ok: true,
                online: false,
                last_seen: 0,
            };
            lock.insert(p.node_id.clone(), peer);
        }
    }
    for p in &peers {
        if state.shutdown.is_cancelled() {
            return;
        }
        // v2.3 / v2.5：跳过被拒绝的设备，不发起任何复连
        if state.is_peer_denied(&p.node_id).await {
            continue;
        }
        // Android：跳过 iroh（中继国内不通），直接用 TCP 重连
        #[cfg(target_os = "android")]
        {
            if p.ip != IpAddr::V4(Ipv4Addr::UNSPECIFIED)
                && p.tcp_port != 0
                && let Err(e) = manual_connect(state, p.ip, p.tcp_port, p.api_port).await
            {
                tracing::debug!("启动重连已知设备 {}:{} 失败: {e}", p.ip, p.tcp_port);
            }
            continue;
        }
        // v2.0 优先：仅凭 NodeId 经 iroh 跨网复连；失败再回退 TCP（同网旧设备）。
        // 安卓端已在上面 continue，用 cfg 排除而非留死代码（消除 unreachable_code 警告）。
        #[cfg(not(target_os = "android"))]
        {
            if !p.node_id.is_empty() {
                match iroh_handshake(state, &p.node_id).await {
                    Ok(()) => continue,
                    Err(e) => tracing::debug!("启动 iroh 复连 {} 失败，回退 TCP: {e}", p.node_id),
                }
            }
            // 回退 TCP：仅当有有效 LAN 地址（跨网占位 0.0.0.0:0 无法 TCP 连接）。
            if p.ip != IpAddr::V4(Ipv4Addr::UNSPECIFIED)
                && p.tcp_port != 0
                && let Err(e) = manual_connect(state, p.ip, p.tcp_port, p.api_port).await
            {
                tracing::debug!("启动重连已知设备 {}:{} 失败: {e}", p.ip, p.tcp_port);
            }
        }
    }
}

/// 公开的本机 IP 获取（返回字符串，失败回退 127.0.0.1）。
pub fn local_ip() -> String {
    local_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}
