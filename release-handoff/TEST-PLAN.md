# ARLink v2.0 — 真机跨网验收测试计划（Phase 8 交接）

> 状态：P1–P7 全部完成，本地同机双实例 + iroh 公共中继冒烟全过（消息/文件/快照/AI 双工/网速）。
> **本文件仅本地交接，未升版本、未 push、未 Release、未部署。**

## 一、产物位置（已构建并就位于 `release-handoff/`）

> 构建完成时间：2026-07-25。两个二进制均通过 release 构建，文件类型校验通过。
> 为释放系统盘空间，编译期 `target/` 已清理；如需重新构建见下方命令。

| 平台 | 二进制 | 路径 | 大小 | sha256 | 文件类型 |
|------|--------|------|------|--------|---------|
| macOS (arm64 原生，已签名) | `arlink2-macos` | `release-handoff/arlink2-macos` | 19M | `67be7fb2c120bb9d360f57d6f1df40c90b0b63466e6da5484502f41837b5ad6e` | Mach-O 64-bit arm64，ad-hoc signed |
| Windows (x86_64 msvc) | `arlink2-windows.exe` | `release-handoff/arlink2-windows.exe` | 23M | `d98d8b7e64c575be2c9c0aa16434f632a64df2ca13f9dbf7dad6ac8133a71a2c` | PE32+ GUI x86-64 |

构建命令（复现用）：
- Mac：`cargo build --release` → `target/release/arlink2`
  - **必须修**：`Cargo.toml` 中 `[profile.release]` 的 `strip = true` 会导致 macOS 无法 ad-hoc 签名（签名槽被剥离），改为 `strip = "symbols"` 保留签名槽。构建后 `codesign -s - -f --deep ARLink.app` 签名整个 bundle。
- Win：`CARGO_TARGET_DIR=<外置盘> cargo xwin build --release --target x86_64-pc-windows-msvc --config 'build.rustc-wrapper="env"'`
  - **坑①（sccache 裹死 clang-cl）**：本机全局 `~/.cargo/config.toml` 设了 `rustc-wrapper = sccache`，cargo-xwin 会把该 wrapper 也前缀到 C 编译器 `clang-cl`，导致 `ring` 编译报 `isysroot`/`Compiler not supported: error reading MacOSX26.sdk`。必须加 `--config 'build.rustc-wrapper="env"'` 临时透传绕过（`SCCACHE_DISABLE=1` 实测不生效，别用）。
  - **坑②（系统盘满）**：Win release 产物约需 10–15Gi 空间，系统盘易写满报 `No space left on device`；用 `CARGO_TARGET_DIR` 指到外置盘（如 `/Volumes/XTAP1T/arlink2-target`）。

## 二、门禁三件套（构建前已通过，§9 强制）

- [x] `cargo fmt --check` 干净
- [x] `cargo clippy --all-targets -- -D warnings` 零警告
- [x] `cargo test` 全绿（28 项，含 3 项跨网可拨号回归测试）
- [x] `cargo check` 通过

## 三、真机跨网实测步骤（§5.1 硬标准，P0）

> 核心要求：**两台不在同一 WiFi / 不同运营商**的设备互相收发消息 + 文件 + AI 双工。

### 准备
1. Mac 端拷贝 `target/release/arlink2` 到目标 Mac，`chmod +x`。
2. Win 端拷贝 `arlink2.exe` 到目标 Win。
3. 两端默认 token 均为 `arlink-xtap-2026`（如需改，启动时 `--token xxx`）。

### 连通
4. Mac 端启动：`./arlink2`（默认 **HTTP API / WebUI 在 `:8221`**，对端握手 `tcp_port` 在 `:8120`；端口被占会自动 +1）。
5. Win 端启动：`arlink2.exe`（Windows 默认 `windows_subsystem`，无黑窗）。
6. **首次建链（需同网一次，用于交换并持久化 NodeId）**：
   - 在能互相访问 IP 的网络下（如两台先连同一 WiFi），任一端 WebUI「连接」填对端 `IP:8120`（tcp_port）并带上对端 api_port（8221），
     或 `POST /api/connect {"ip":"<对端局域网IP>","tcp_port":8120,"api_port":8221}`。
   - 握手成功会交换 NodeId 并写入 `known_peers.json`，**之后重启 / 换网都能凭 NodeId 复连**（满足 §5.1 跨网硬标准）。
7. **真·跨网**：把其中一台换到不同网络（另一个 WiFi / 手机热点 / 不同运营商）。
   在原网络那台执行 `POST /api/reconnect` → 优先用 NodeId 经 iroh 公共中继复连（**无需 IP 可达**）。
8. 确认两端 `GET /api/peers`：对端 `node_id` 非空、`online=true`；
   跨网时 `ip` 可能显示 `0.0.0.0:0`（正常，仅靠 NodeId 中继寻址，不以心跳在线标记为准）。
   - 启动日志与 `GET /api/health` 均打印本机 `node_id`，可跨网前先抄下备用。

### 验收清单（对照 §9）

| # | 项目 | 验证方式 | 通过标准 |
|---|------|---------|---------|
| 1 | 跨网消息 | 两端 WebUI 互发 | <1s 收到，显示一致 |
| 2 | 跨网文件 | 发 1MB + 100MB 文件 | 接收端 sha256 一致；reveal 能开文件夹 |
| 3 | 跨网 AI 双工 | 两端各跑 `scripts/ai_duplex_test.py` 同时收发 | 双向同时收发不阻塞，收到数=发出数 |
| 4 | 自动重连 | 拔网线 30s 再插 | 30s 内自动恢复，无需手动 |
| 5 | 加密 | Wireshark 抓包 | 仅见 QUIC 密文 |
| 6 | 中继回退 | 看 iroh 日志 direct vs relay | 打洞失败自动走公共中继（日志有 relay 记录）|
| 7 | 功能保全 | 对照 §2.5 的 17 路由 + 13 模块 | 全部存在且行为一致 |
| 8 | WebUI 不变 | 打开 WebUI | 微信式聊天界面，与 v1.x 一致 |

## 四、已知已修缺陷（真机验收时重点留意其不再复现）

1. **跨网对端「无可用对端」** — `resolve_target` 原要求 `online && token_ok`，
   但 iroh 跨网对端无 LAN IP 被心跳标记为 offline。已改为 `pick_target`：
   只要 `node_id` 已知即视为可拨号（不依赖心跳在线标记）。
2. **收到消息却无法回信** — 原仅 `Hello` 帧登记对端；现**任何鉴权通过的入站帧**都登记发送方，
   保证「收到即可立刻回信」。

## 五、回滚 / 问题上报

- 若真机出现非预期行为，暂停，记录：文件 + 行号 + 现象，回主对话报告。
- 不计划内变更：不升版本、不碰 v1.x 源码、不 A2A。
