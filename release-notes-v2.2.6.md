# ARLink v2.2.6 — 跨平台点对点加密直传（三端互通）

**一句话**：Mac / Windows / 安卓 之间直接传文件、文件夹、图片、文字，不走微信、不传网盘，点对点加密。22MB 免安装，U 盘拷着走。

## 🆕 本次新功能（v2.2.3 → v2.2.6）

### 1. 微信式粘贴发图（桌面端）
- **Ctrl+V 粘贴即发**：剪贴板里的图，直接往输入框一贴就发出去，像在文档里粘贴一样顺手。
- **图片消息内联显示**：对方收到的不是"一个文件"，而是聊天里直接弹出的图片，像微信消息一样。
- **可查看大图 / 保存原图 / 打开文件夹**：点开放大看原图，想存就存，想找原件一按定位。

### 2. 图片乱码修复（关键）
- WebUI 响应显式声明 `text/html; charset=utf-8`，修复 WKWebView/WRY 按 Latin1 解码 UTF-8 中文导致的乱码。三端均已修复。

### 3. 文件夹整包传
- 一个文件夹拖过去，自动 tar 打包，接收端自动解压还原。自媒体人素材/工程文件夹一键同步。

### 4. 智能选路（传输提速）
- 发文件 / 图片 / 文字 / 群聊消息都自动**优先走 TCP 直连**（同 WiFi 秒达），中途断 / 跨网自动回退 iroh 加密通道，全程尽量保证送达。
- 修复此前"对端显示已送达、本端毫无反应"的多处独立丢消息缺陷。

### 5. 设备改名
- 桌面端右键设备名、手机端长按设备名即可改名，消息来源自动跟随。

### 6. 三端互通
- Mac ↔ Windows ↔ 安卓，跨网跨国实测可用（硅谷实测）。

## 📡 AI 接入（最大差异化）

ARLink 不只是给"人"用——它开放了 **MCP 服务（端口 8222）**，本地 AI 助手（如 WorkBuddy）可直接接入，帮你：
- 自动发文件、发消息
- 双向 AI 通道（两台设备的 AI 可互相对话）
- 查收件箱、定时发消息

详见包内 `AGENTS.md`（MCP 5 个工具 + AI 双向通道）。

## ✅ 质量校验
- `cargo fmt` / `cargo clippy --all-targets` 零警告
- 双端隔离实测互传正常（含大文件、图片、群聊、粘贴发图）
- Mac 包已 ad-hoc 签名，朋友收到可直接打开
- Win 包为静态链接 CRT 的单 exe，自包含

## 📦 资产
| 文件 | 平台 | 说明 |
|---|---|---|
| `ARLink-Mac-v2.2.6-release.zip` | macOS 11+ (Apple Silicon / Intel) | ARLink.app + 首次打开必看 + 使用说明 + AI接入说明 |
| `ARLink-Win-v2.2.6-release.zip` | Windows 10+ (x64) | arlink2.exe（单文件自包含）+ 首次打开必看 + 说明 |
| `ARLink-Android-v2.2.6-release.apk` | Android 8+ (arm64-v8a) | 手机端 APK（无键盘，选文件/图片发送） |
| `ARLink-source-2.2.6.zip` | 源码 | git archive 完整源码（含构建说明，可自行编译） |

## 🔗 蓝奏云下载（国内加速）
- Windows：https://wwbfk.lanzoub.com/iEC0u45clzad
- Mac：https://wwbfk.lanzoub.com/iQePN45clz7a
- 安卓：https://wwbfk.lanzoub.com/iUYrA45cr3sf

---
**星TAP 实验室 · 出品** | 永久免费 · 点对点加密 · 三端互通
