# ARLink v2.3 — AI / 开发者使用指南

> 版本：v2.3（截至 2026-09-02）。
> - 桌面端（Mac / Windows）：协议一致，当前发布版 **v2.3.1**（版本对齐，功能同 v2.2.6），本轮无功能变更。
> - 安卓端（App）：**v2.3.1**，新增「收到图片自动进系统相册」。
> - 三端互通、HTTP / MCP API 协议完全一致（见下文）；仅安卓端多了系统媒体库扫描这一端内行为。
> 本文件是给 AI 工具（如 WorkBuddy）和开发者消费的可执行契约，不是宣传稿。

---

## 1. 这是什么

ARLink 让多台设备（**Mac ↔ Windows ↔ Android** 手机，同 WiFi 或跨网）之间**点对点加密**传消息、发文件、并开放 AI 双向通道。
对端发现走 mDNS（同网）+ iroh 配对码（跨网穿 NAT）；传输走 iroh QUIC 或 TCP 8120 兜底。

> 注意：下方端口 / HTTP / MCP 接口描述的是**桌面端（Mac / Windows）**的对外接口。
> 安卓 App 把同一套 Rust 核心跑在应用内，AI 接口是 WebView JS 桥（`window.ARLinkAndroid`，如 `scanMedia(path)`），
> 不对外暴露 localhost 端口；其收件箱与桌面端一致（见 §11）。

---

## 2. 端口、监听地址与鉴权

| 端口 | 用途 | 监听 | 鉴权 |
|------|------|------|------|
| 8221 | WebUI / HTTP 全量 API | `0.0.0.0`（全网卡） | **需要 Token** |
| 8222 | AI / MCP 服务 | `127.0.0.1`（仅本机） | 免 Token（本机信任） |
| 8120 | TCP P2P 传输 | — | —（被占自动顺延） |

- **Token**：启动时生成，存于数据目录（默认 `~/.arlink/`，可用 `ARLINK_HOME` 覆盖）。
  HTTP API 除 `/api/health` 与 WebUI 首页(`/`、`/index.html`) 外，均需携带 Token：
  请求头 `X-Arlink-Token: <token>`，或查询参数 `?token=<token>`。
- MCP 仅监听本机 127.0.0.1，供本机 AI 进程调用，不暴露到网络，故免 Token。
- 端口被占用时自动顺延（8221→8222…），MCP 端口固定为 `api_port + 1`。

---

## 3. 统一响应信封（所有接口返回同一结构）

```jsonc
// 成功
{ "schema_version": "1.0", "status": "ok",   "data": { ... } }
// 失败
{ "schema_version": "1.0", "status": "error", "error": "原因说明" }
```

**判断规则**：先看 `status` —— `"ok"` 取 `data`；`"error"` 读 `error`。
HTTP 状态码：成功 `200`，鉴权失败 `401`，参数错误 `400`，管道满 `429`，对端不可达 `502`。

---

## 4. MCP 服务（端口 8222）— 5 个工具

WorkBuddy 等 MCP 客户端连接 `http://127.0.0.1:8222` 即可自动发现并调用。

**自发现入口**：
- `GET  /`        → 服务自述 + 工具清单（程序一运行就能探）
- `GET  /tools`   → 5 个工具的完整 JSON Schema

| 工具 | 做什么 | 入参 |
|------|--------|------|
| `arlink_list_peers`  | 列出当前在线且 Token 匹配的对端设备 | 无 |
| `arlink_send_message`| 发送文本消息到目标设备 | `target`(设备 key), `text` |
| `arlink_send_file`   | 发送本地文件到目标设备 | `target`(设备 key), `file_path` |
| `arlink_check_inbox` | 增量查收件箱（不重复拉） | `since`(游标, 首次 0) |
| `arlink_get_alias`   | 查某设备 key 的别名（无则空串） | `device_key` |

**AI 调用标准流程**：
1. `arlink_list_peers` → 取在线设备的 `key` 作为后续 `target`。
2. `arlink_send_message` / `arlink_send_file` → 发送。
3. `arlink_check_inbox` → 首次 `since=0` 取全部；之后用返回里的 `latest_cursor` 只拉新消息。

---

## 5. HTTP AI 双向双工通道（Phase 7，端口 8221，需 Token）

除了 MCP 封装，ARLink 还提供「裸」HTTP 双工通道，适合本机 Python 脚本等直接调用，
让**两台电脑上的 AI 互相发送任意结构化 JSON 并实时接收**：

- `POST /api/ai/send`
  入参：`{ "to": "<device_key>", "data": <任意 JSON> }`
  行为：经 iroh 双向流加密送达对端；ARLink 只负责送达，**不解析 `data`**。
  返回：`{ "sent": true, "msg_id": "..." }`
- `GET  /api/ai/inbox?since=N`
  增量 AI 收件箱：`since=0` 返回全量，之后传上次返回的 `latest_cursor` 只取新消息。
  返回：`{ "messages": [...], "latest_cursor": <N> }`
- `GET  /events`（SSE）
  订阅事件流。对端 AI 数据到达时推 `ai_message` 事件（含 `msg_id` / `from` / `data`），
  订阅方零轮询实时接收。

**典型双向对话**：A 机 `POST /api/ai/send` → B 机 `ai_message` SSE 实时收到 →
B 机处理后 `POST /api/ai/send` 回 A 机。全程经 ARLink 加密管道，无公网暴露。

---

## 6. HTTP 全量 API（端口 8221，均需 Token）

| 方法 | 路径 | 用途 | 关键参数 |
|------|------|------|----------|
| GET  | `/api/health` | 健康检查（**免 Token**） | 返回 device/hostname/version/pairing_code |
| GET  | `/api/peers` | 列出所有已知设备（含离线） | — |
| GET  | `/api/inbox` | 收件箱文件索引 | — |
| POST | `/api/send` | 发送本地文件**或文件夹**（按路径入队；目录自动 tar 归档，接收端自动解包还原为文件夹） | `path`, `to?`, `compress_force?` |
| POST | `/api/upload` | 浏览器拖拽上传（原始字节，≤2GB） | `?name=文件名&to=设备` |
| POST | `/api/message` | 发文本消息 | `to`, `text` |
| POST | `/api/broadcast` | 📢 **v2.2** 群发消息给所有在线设备 | `text` |
| POST | `/api/ai/send` | **AI 双向通道**：发任意 JSON 给对端 AI | `to`, `data` |
| GET  | `/api/ai/inbox` | AI 增量收件箱 | `since` |
| GET  | `/api/network/speed` | 实时网速快照 | — |
| GET  | `/api/snapshot` | 采集本机系统快照 | — |
| POST | `/api/snapshot/push` | 主动推送快照给对端 | `to` |
| POST | `/api/connect` | 连接：IP 直连 或 配对码 或 邀请文本（自动识别。64 位 hex 直接握手，短配对码查地址簿，整段邀请文本自动提取 node_id） | `pair_code`（接受短码/完整邀请文本）或 `ip`/`tcp_port`/`api_port` |
| GET  | `/api/token` | Token 摘要（不泄露明文） | — |
| POST | `/api/reconnect` | 重连所有离线设备 | — |
| POST | `/api/scan` | 扫描局域网 /24 发现设备 | — |
| POST | `/api/cleanup` | 清理收件箱 | `days=30` 或 `all=true` |
| POST | `/api/reset` | 温和重置：清幽灵假节点，保留真实设备的地址簿（跨网地址簿和配对码不受影响） | `identity=1`（可选）：同时安排下次启动更换本机身份（修复整包复制导致的两机 node_id 撞车）|
| GET/POST | `/api/aliases` | 获取 / 设置设备别名（存 `aliases.json`） | POST 体为 key→别名 映射 |
| **GET** | **`/api/group/info`** | **v2.3.2** 查当前组码 | 返回 `group_code` / `device` / `is_default` |
| **POST** | **`/api/group/join`** | **v2.3.2** 加入（或创建）组 | `?code=组码`；空码自动生成。清空旧对端并写组配置 |
| **POST** | **`/api/group/leave`** | **v2.3.2** 退出当前组并重建新组 | — 生成新组码、清空对端与地址簿 |
| **GET** | **`/api/blocked`** | **v2.3.2** 已拉黑设备列表 | 返回 `count` / `blocked[{node_id,device}]` |
| **POST** | **`/api/peer/block`** | **v2.3.2** 单向拉黑某设备（即时生效） | `?node=<node_id>` |
| **POST** | **`/api/peer/unblock`** | **v2.3.2** 解除拉黑（即时生效） | `?node=<node_id>` |
| POST | `/api/reveal` | 在文件管理器定位文件（仅限 ARLink 数据目录内） | `path` |
| GET  | `/api/inbox/file/:msg_id` | 取收件箱文件字节（图片内联显示） | `msg_id` |
| GET  | `/events` | SSE 事件流（含 `ai_message` / peer 更新） | — |
| v2.2 新增 ||||
| GET/POST | `/api/schedule` | 📅 获取/添加定时消息 | GET 返回列表；POST `{at: "HH:MM", repeat: "Daily"/"once", text}` |
| DELETE | `/api/schedule/:id` | 📅 删除定时消息 | id 在路径中 |
| GET  | `/api/network/speed` | ⚡ 实时网速 (MB/s) | — |

> WebUI 首页 `/` 与 `/index.html` 免 Token（由中间件处理），供浏览器直接打开。

---

## 7. CLI（需主程序已运行，默认连 8222）

```bash
arlink ai peers  [--json]                       # 先看谁在线，data.peers[].key 作 target
arlink ai send   --target <key> --text <消息>    # 发消息
arlink ai inbox  [--since N] [--json]           # 首次 since=0，之后用 data.latest_cursor
arlink ai alias  --key <device_key>             # 查设备别名
```
退出码：成功 `0`，失败非 `0`（可直接 `if arlink ai send ...; then`）。

---

## 8. AI 自举路径（第一次接触本程序怎么探）

1. `arlink --help` — 完整用法
2. `GET http://127.0.0.1:8222/`     — 服务自述 + 工具清单
3. `GET http://127.0.0.1:8222/tools` — 5 个工具的完整 JSON Schema

---

## 9. v2.2 新功能

- **📢 群聊广播**：`POST /api/broadcast {text: "..."}`  一键发消息给所有在线设备
- **⏰ 定时消息**：`POST /api/schedule {at: "09:00", repeat: "Daily", text: "..."}` WebUI ⏰ 按钮
- **📊 进度条**：发送大文件时底部显示实时进度
- **⌨️ 剪贴板**：macOS 内置 Edit 菜单（Cmd+C/V/A），Windows 用 Ctrl+C/V
- **📁 拖拽文件夹**：整个文件夹拖进来自动打包发送
- **🔍 本机 IP**：连接面板显示本机局域网 IP

## 9.5 v2.3.x 变更（2026-08 ~ 09）

### v2.3.2（三端统一）：组管理 + 设备拉黑

背景：组的本质就是**共享 token（暗号）**。旧 ♻️ 重置只清对端表和地址簿、**不换 token**，同组设备一握手又自动连回 → 用户感觉「重置没用、清不干净」。

**三层隔离模型**（从底到上，越往上越隔离）：

| 层 | 机制 | 生效方式 | 用途 |
|----|------|----------|------|
| ① 默认组 | token 写死 `arlink-xtap-2026`，所有设备出厂同组 | 开机自动连回，**零配置、不改动** | 家里 / 自己的几台设备，永远自动互通 |
| ② 自定义分组 | 换**组码**（组码即 token） | **重启后生效**（桌面自动重启，安卓提示手动重启） | 朋友圈 / 工作圈彻底分开，只连同组设备 |
| ③ 设备拉黑 | node_id 级单向黑名单 | **即时生效，无需重启** | 组内单独踢掉某人，可随时「加回」 |

**关键语义**

- **分组 = 换暗号**：同组码才能互相发现。换组码后旧组设备不再出现，也不会被自动连回。
- **拉黑是单向的**：你拉黑对方后，你这边不再接/显/连它；对方那边仍能看到你（除非对方也拉黑你，或双方换组）。想彻底断联就用**换组码**。
- **拉黑即时生效且持久化**：写入 `~/.arlink/blocked.json`，重启后也不会被加回（发现层 / 启动重连 / 手动扫描三条路径都会过滤）。
- **换组码必须重启**：约 30 处 token 鉴权代码读的是启动时的 token，故采用「写配置 → 重启应用」而非运行时热切换，避免改一大片。

**新增持久化文件**（均在 `~/.arlink/`）：
- `arlink.json` — `{"group_code": "..."}`，本机生效的组身份
- `blocked.json` — `{"<node_id>": "<设备名>"}`，单向拉黑名单

**WebUI 入口**：连接面板新增「组」区块（显示当前组码 / 复制邀请 / 粘贴加入组 / 退出并重建新组）与「已拉黑设备」列表（每条带「加回」按钮）；设备 chip 上悬停出现 `✕` 可一键拉黑。

---

### 更早的版本

- **v2.3.1（安卓端）**：收到**图片**后自动调用系统媒体库扫描（`MediaScannerConnection`），图片直接进手机系统相册（小米图库聚合成「ARLink」相册），文档/视频/其他格式原样不动。
  - 这是**安卓端专属**行为（桌面端 Mac/Win 没有「系统相册」概念，无需也不做此通知）。
- **v2.3.0（安卓端）**：收件箱从「来源设备 / 日期」多层子目录改为**扁平**落盘（`下载/ARLink/` 根），与桌面端行为一致；并新增「打开文件夹 / 打开文件」按钮。
- **三端协议**：HTTP / MCP API、邀请 / 配对码、P2P 传输逻辑三端完全一致（v2.3.2 仅新增组管理 API，未改传输协议）。

## 10. 常见问题

- **连不上？** 确认双方都开了 ARLink；同网自动发现，跨网用配对码（不是 IP）。
- **列表出现连不上的假设备？** 点 WebUI「♻️ 重置连接」（或 `POST /api/reset`），会清空死节点重新发现。
- **消息/文件没收到？** 看对端「📥 收件箱」；AI 数据看 `GET /api/ai/inbox` 或订阅 `/events`。
- **换了 WiFi / 网络抖动？** 存活探测会自动把掉线的设备置离线并重连，无需手动。
- **换组码后要重启吗？** 要。桌面端会自动重启，安卓端会提示你手动重启（因为 token 在启动时读入）。
- **只想踢掉组内某一个人？** 用设备 chip 上的 `✕` 拉黑，即时生效、不用重启；在「已拉黑设备」列表点「加回」即可恢复。
- **拉黑后对方还能看到我吗？** 能——拉黑是**单向**的。要彻底双向断联，请改用**换组码**（双方用不同组码）。
- **文件太大？** 自动压缩传输，单文件建议 ≤2GB。
- **跨网打不通？** 配对码走 iroh relay 穿网；确认配对码没复制错（前后别带空格）。

---

## 11. 数据目录

- **配置 / 状态目录** `~/.arlink/`（Mac / Linux）或 `C:\Users\你的用户名\.arlink\`（Windows）：
  - `arlink.json` — **v2.3.2** 组配置 `{"group_code": "..."}`（默认组时不写 / 为空即用内置默认组）
  - `blocked.json` — **v2.3.2** 单向拉黑名单 `{"<node_id>": "<设备名>"}`
  - `known_peers.json` — 已知设备记忆（`/api/reset` 会清空它）
  - `aliases.json` — 设备别名
  - `node_secret.key` — 本机身份密钥（整包复制会导致两机 node_id 撞车，用 `/api/reset?identity=1` 换新）
- **收件箱（收到的文件）** 在 **`~/Downloads/ARLink/`**（Mac / Linux）或 `C:\Users\你的用户名\Downloads\ARLink\`（Windows）：
  - **扁平存放**：所有收到的文件 / 文件夹直接落在 `ARLink/` 根，**没有「来源设备」「日期」子目录**（v2.3.0 起安卓端也改为扁平，与桌面端一致）。
  - 重名自动加序号：`照片.png` → `照片 (1).png` → `照片 (2).png`，不覆盖。
  - 在 WebUI 收件箱点「在文件管理器中显示」即定位到该路径。
