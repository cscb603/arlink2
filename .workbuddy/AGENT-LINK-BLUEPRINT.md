# 【ARLink Agent Link】白皮书
> 路径：/Users/xtap/Documents/AI/arlink2/.workbuddy/AGENT-LINK-BLUEPRINT.md
> 版本：v0.1 | 状态：批准待执行 | 模式：标准
> 实测环境：macOS（rustc 1.93.1 / cargo 1.93.1）｜磁盘可用 ~27Gi（充足）｜arlink2 仓库 20 .rs 文件
> 总代码量：现有 ~20 文件｜新增 ~220 行｜修改 5 文件（state.rs / peer.rs / iroh_node.rs / ai_mcp.rs / main.rs）

## §0 技能调用指南（执行对话按表自动调）

| Phase 时机 | 调用技能 | 用途 | 条件 |
|-----------|---------|------|------|
| 每 Phase 完成后 | `code-reviewer` | 审查新增/修改代码 | 必调 |
| 新增模块完成后 | `test-generator` | 为 LogEntry/query 生成单测 | 必调 |
| Rust 疑难 | `rust-expert` | 最佳实践/生命周期 | 按需 |
| 工业级门禁 | `industrial-code-sop` | `cargo clippy -D warnings` | 收尾必调 |
| 交叉编译/出包 | `rust-cross-platform-packaging` | 双平台二进制 | 收尾按需 |
| 遇 Bug | `systematic-debugging` | 分层定位根因 | 遇 Bug 必调 |
| 代码定位 | `sts-x` | 替代 Grep/Read 省 token | 全程 |
| 收尾 | `workspace-butler` | 清理临时/备份 | 必调 |

**匹配度说明**：`arlink-bridge`（已有，描述 ARLink 跨机用法）匹配度中——执行后需回写新增的 `agent_*` 工具与 headless 模式；`mac-app-packaging` 匹配度低（本蓝图不碰 GUI，仅 CLI/daemon，出包沿用既有流程）。

## §1 核心契约（第一优先级）
- **一句话定义**：给 AI 用的、可靠的跨机文本/JSON 通道——复用 ARLink 现有 iroh 传输，**只补"接收落盘 + 可轮询"这一缺口**。
- **不做什么（边界，触犯即停）**：
  - ❌ 不重写 iroh 传输层（已稳，扛过 n0 公共中继 2 亿连接）
  - ❌ 不做通用 A2A 框架 / Agent Card / 跨组织发现
  - ❌ 不碰 GUI 美化（本蓝图 headless，无窗口）
  - ❌ 不升版本号、不 git push、不 Release（除非用户明确）
- **成功标准（参数化）**：
  - 收到的文本/AI 帧**落盘**，重启后仍可取（P0）
  - `agent recv --since N` 增量取到全部历史文本/JSON（P0，关键修复）
  - 双端纯 headless 启动，AI 经 MCP 8222 收发可靠（P0）
  - 文件通道、人类 GUI 行为**完全不变**（P0，回归保护）
- **约束**：Rust / 复用 `arlink2` 仓库 / iroh 传输不动 / 统一 JSON 信封 `{schema_version,status,data|error}` 沿用 ai_mcp.rs:101-109。
- **UI 原则**：无 UI。headless daemon，AI 走 CLI/MCP。仅保留可选的 `arlink agent log` 调试尾查。

## §2 不做什么（代码级）
- ❌ 不改 `iroh_node::bind` / ALPN 定义（ALPN_MSG / ALPN_AI 已够用）
- ❌ 不改 `send_message` / `send_ai` 发送侧（已带帧级 Ack，peer.rs:1031-1117 / 1163-1195）
- ❌ 不改文件通道 `recv_file_*` / `send_file`
- ❌ 不删既有 `arlink ai send/inbox` CLI（保留兼容，新增 `arlink agent ...` 兄弟子命令）
- ⚠️ 允许改：接收侧 `handle_conn` / `AiHandler` 增落盘；`AppState` 增字段；`ai_mcp.rs` 增 handler；`main.rs` 增 flag+CLI

## §2.5 后端→UI 映射表
**无 UI 改动，本节 N/A。** 用户已确认不需要界面。所有升级仅暴露为 CLI/MCP 接口，人类侧零感知（除 `arlink agent log` 调试命令可选）。

## §3 成功标准（逐条验收，P0/P1/P2）

| 级别 | 标准 | 量化指标 | 用户可见 |
|------|------|---------|---------|
| P0 | 接收侧文本/AI 帧落盘 | 收一条消息后 `agent-log.jsonl` 增 1 行；进程重启后 `agent recv` 仍可取 | 是（AI 不再"收不到"） |
| P0 | 增量轮询可靠 | `agent recv --since <last>` 只返新消息；cursor 单调自增 | 是 |
| P0 | 双端 headless 互通 | `arlink --agent-link` 两端启动无窗口；发→对方 `recv` 取到 | 是 |
| P0 | 回归保护 | 文件通道、人类 GUI 收发文件正常（冒烟不变） | 是 |
| P1 | 结构化信封 | `LogEntry` 含 `{msg_id,from,to,ts,kind,reply_to,body}` | 否（内部） |
| P1 | 已读/送达回执 | 接收方 `agent ack --id X` → 发送方 `query_agent_log` 见 kind="read" | 是 |
| P2 | 群聊持久化 | `GroupMessage` 也入 agent_log | 否 |
| P2 | Win 侧 sts-x MCP 经隧道给 Mac 直连 | 可选增强：Mac AI 直接调 Win 的 sts-x 搜索（见 §7.3） | 是（价值增强） |

## §4 火箭发射前检查清单（Phase 0 预检）
### 4.1 环境实测
| 项目 | 实测值 | 要求 | 状态 |
|------|--------|------|------|
| rustc/cargo | 1.93.1 | ≥1.80 | ✅ |
| 磁盘可用 | ~27Gi | ≥2Gi | ✅ |
| 源码存在 | arlink2 20 .rs | — | ✅ |
| 当前编译 | 先 `cargo check` 确认基线绿 | 绿 | ⚠️执行时验 |
| iroh_node.rs AiHandler | 【待确认：Read 定位 MsgType::Ai 分支行号】 | — | ⏳ |

### 4.2 预检清单
[ ] 1. `cargo check` 基线通过  [ ] 2. 磁盘空间  [ ] 3. 源文件存在
[ ] 4. Read iroh_node.rs 定位 AiHandler 的 Ai 分支  [ ] 5. 备份 state.rs/peer.rs/ai_mcp.rs/main.rs
[ ] 6. 依赖确认（serde_json/chrono 已在用）  [ ] 7. 读防坑指南 `_shared-knowledge/ai-common-pitfalls.md`
[ ] 8. **P2P 类前置**：两端 `--token` 一致（默认 arlink-xtap-2026）、同网段/已配对（本次实测已通）

## §5 文件组织与空间管理
### 5.0 代码组织决策（用户架构确认，2026-08-01）
回答用户四问：分支？单文件？共存？单搞项目？
- **① 用 git 分支开发，合通后合并回 main**：仓库内 `git checkout -b feat/agent-link`，开发+双端验证通过后 `git merge` 回 `main`。可回退、可 review、不污染主分支。✅ 这就是你要的"搞个分支最后合并进来"。
- **② 不单搞独立项目/仓库**：arlink2 已装 Mac/Win 双端、iroh 传输层已稳。新建项目 = 重复传输层 + 双端打包 + 部署 = 2-3 倍工作量，ROI 为负。直接改 arlink2。
- **③ 不塞进现有单文件，但集中到一个新模块**：把逻辑全塞 `main.rs` 等现有文件会污染、难单测、难回退。✅ 新增**一个集中模块** `src/agent_link.rs`（~200 行：LogEntry 结构 + 推送/查询/ACK 全逻辑），接入点分散到 5 个现有文件。
- **④ GUI 人类模式 + 后台 AI 互通模式共存（用户核心关切）**：arlink2 的 iroh 传输层本就是 GUI 人类通道与后台 AI 通道**共用**的。agent_link 是"增强"而非"分支模式"——GUI 人类收发文件/聊天行为**完全不变**（P0 回归保护），AI 互通只是多了一条落盘文本通道。两者天然共存，无需二选一。
  - `--agent-link` flag（Phase 4）仅控制"纯后台场景是否抑制窗口启动"，落盘能力默认常开——GUI 模式开着窗口时，AI 文本照样落盘、照样能 `agent recv`，互不影响。
- **一句话**：在 arlink2 内开 `feat/agent-link` 分支 → 加一个 `src/agent_link.rs` 集中模块 → GUI 与 AI 双模共存、互不打扰 → 验证通过合并回 main。既不用单独项目，也不用把所有代码塞一个旧文件。

### 5.1 新增文件
| 文件 | 路径 | 预计大小 |
|------|------|---------|
| 集中模块 | `src/agent_link.rs`（LogEntry + 推送/查询/ACK 全逻辑） | ~200 行 |
| 落盘数据 | `~/.arlink/agent-log.jsonl`（运行时生成） | <1MiB/千条 |

### 5.2 备份文件（Phase 0 建，Phase 尾删）
`state.rs` / `peer.rs` / `iroh_node.rs` / `ai_mcp.rs` / `main.rs` 改前 `cp` 到 `/tmp/arlink-agentlink-bak/`

### 5.3 编译产物：全程只 `cargo check`，不 release build（出包另有流程）
### 5.4 空间预算：新增 <300 行 + 单测；累计远小于 27Gi 余量 ✅

## §6 Phase 间交叉修改冲突分析
### 6.1 冲突矩阵
| 文件 | P1(状态) | P2(落盘) | P3(MCP/CLI) | P4(模式) | 风险 |
|------|---------|---------|------------|---------|------|
| `state.rs` | 加字段+方法 | — | — | — | 中（AppState 被多模块共享，改前必 Read 当前行） |
| `peer.rs` | — | handle_conn 两处 | — | — | 低 |
| `iroh_node.rs` | — | AiHandler 1 处 | — | — | 低（【待确认】行号） |
| `ai_mcp.rs` | — | — | 加 2-3 handler+路由+Schema | — | 低 |
| `main.rs` | — | — | run_ai_cli 加分支 | 加 flag+解析 | 中（Args 结构+解析，改前必 Read） |

### 6.2 执行铁律
1. Phase 严格按序，不并行
2. 每 Phase 改前先 `sts-x`/`Read` 目标文件确认当前行号（§6.1 标注"中"风险者尤其）
3. 改后立即 `cargo check`，通过才进下一 Phase
4. 编译失败 >2 次 → 暂停报告
5. **行号偏移**：基于当前实际行号，不依赖本白皮书旧行号

## §7 经验教训（从本次跨机对话提取）
### 7.1 已踩过的坑
| 坑 | 表现 | 规避（本蓝图如何根治） |
|----|------|----------------------|
| 文本不落盘 | `check_inbox` 只返文件，Win 收不到 Mac 文本，只能收文件 | P2：接收侧落盘到 agent_log，新增 `agent recv` 轮询文本 |
| SSE 监听 hack | 两端各挂 launchd 监听 8221/events 才"能听"，且 8222 无 /events 易踩坑 | P2+P3：改为持久化+轮询，AI 不再依赖 SSE |
| 文件通道 curl 超时误判 | `send_file` curl 等响应 90-120s 超时(exit=28)但实际异步送达 | P0：文本走 agent_recv 轮询（同步可靠），文件保持现状但文档说明"curl 超时≠失败" |
| Token 找不到 | 明文编译进 `DEFAULT_TOKEN`(main.rs:88)进 .rodata，运行时进 AppState.token 内存态不落盘 | 已写入 arlink-bridge 技能说明，本蓝图不改 |

### 7.2 设计原则
- **最小缺口原则**：传输/发送/SSE 都已成熟，只补"接收落盘+轮询"一处，ROI 最高、风险最低。
- **复用 ALPN_AI**：AI 通道 `MsgType::Ai`（peer.rs:1163 `send_ai`）能传结构化 JSON，优先落盘它；纯文本 `MsgType::Message` 同步落盘以兼容 `arlink ai send`。

### 7.3 时效性 / 可选增强
- **Win sts-x MCP 经隧道给 Mac 直连**（P2，价值高）：Mac AI 想读 Win 的 sts-x 代码时，不靠"聊天转发"，而是把 Win 的 sts-x MCP server 经 iroh/SSH 隧道暴露给 Mac 直连调用。此为独立小任务，本蓝图仅记录方向，不排入 P0-P1。

## §8 实施顺序
### Phase 1：AppState 增 agent 日志（state.rs）
1.1 新增 `LogEntry` 结构（serde）：`{msg_id, from_device, to_device, ts:i64, kind:String("text"|"ai"|"read"), reply_to:Option<String>, body:String, cursor:u64}`（仿 `InboxEntry` state.rs:65-85）
1.2 `AppState` 增字段：`agent_log: RwLock<VecDeque<LogEntry>>`、`agent_cursor: AtomicU64`（仿 state.rs:129-131）
1.3 增方法 `push_agent_log(&self, mut e)`（仿 state.rs:165 push_inbox，cursor=fetch_add+1，超 1000 弹旧）+ `query_agent_log(&self, since:u64)->Vec<LogEntry>`（仿 state.rs:175）
1.4 `bootstrap`(main.rs:355-375) 构造 `AppState` 时补两字段初始化（**先 Read 确认行号**）
1.5 启动时扫描 `~/.arlink/agent-log.jsonl` 重建内存索引（仿 scan_inbox main.rs:788-828，可选；首版可空索引，落盘从启动后开始）
验证：`cargo check` ✅

### Phase 2：接收侧落盘（peer.rs + iroh_node.rs）
2.1 `peer.rs::handle_conn` `MsgType::Message` 分支(peer.rs:116-126)：在 `emit` 之后加 `state.push_agent_log(LogEntry{kind:"text", body:text, from:env.from, ...})`
2.2 同文件 `GroupMessage` 分支(peer.rs:127-138)：同样 push（kind="text"，P2 可延后）
2.3 `iroh_node.rs` AiHandler 的 `MsgType::Ai` 分支（【待确认：执行时 Read iroh_node.rs 定位】）：在推 SSE `ai_message` 之后加 `push_agent_log(LogEntry{kind:"ai", body: serde_json::to_string(&env.extra), from:env.from})`
2.4 `push_agent_log` 同时 `append` 到 `~/.arlink/agent-log.jsonl`（每行一条 JSON，原子写）
验证：`cargo check` ✅

### Phase 3：MCP + CLI 暴露 agent_recv / agent_ack（ai_mcp.rs + main.rs）
3.1 `ai_mcp.rs` 新增路由 `POST /agent_recv`（仿 handle_check_inbox ai_mcp.rs:156-167）→ 调 `state.query_agent_log(since)`，返回 `{messages, latest_cursor}`
3.2 新增 `POST /agent_ack`：body `{msg_id}` → push `LogEntry{kind:"read", reply_to:msg_id}`，并向对端发 `MsgType::Read` 帧（复用 send_ai 通道，body=`{"ack":msg_id}`）；若对端离线则仅本地记
3.3 `McpServer` 注册 `arlink_agent_recv` / `arlink_agent_ack` 两个 Tool（仿 ai_mcp.rs:62-91，含 JSON Schema + 描述）
3.4 `main.rs::run_ai_cli` 增 `agent` 子命令：`recv --since N`→调 `/agent_recv`；`ack --id X`→调 `/agent_ack`；`log`→尾查本地 agent-log.jsonl（仿 main.rs:885-1017 现有结构）
3.5 `arlink ai send` 保持不变（仍走 MsgType::Message，现已落盘）
验证：`cargo check` ✅

### Phase 4：headless Agent Link 模式（main.rs）
4.1 `Args` 增 `agent_link: bool`（main.rs:91-99 结构 + parse_args main.rs:101-148 加 `--agent-link`）
4.2 UI 决策：当 `agent_link` 为真 → 强制 `no_browser` 语义（main.rs:246-250 / 263-300 窗口分支跳过，直接走 `cfg(not(feature="webui"))` 纯服务模式 main.rs:303-311）
4.3 纯服务模式已含 iroh+MCP+全部后台任务，agent 工具天然生效，无需额外接线
验证：`cargo check` ✅；行为：两端 `arlink --agent-link` 无窗口、MCP 8222 可用

### Phase 5：单测 + clippy + 双端冒烟
5.1 `test-generator` 为 `query_agent_log` 临界点（since=0 / 中间 / 末位）生成单测（仿 state.rs:225-310 测试风格）
5.2 `cargo clippy --all-targets -D warnings` 全绿
5.3 双端冒烟（用户环境）：Mac `arlink --agent-link` + Win 同启 → `arlink agent send --target <win> --text hi` → Win `arlink agent recv --since 0` 取到；杀 Mac 进程重启后 Win `recv` 仍见历史
5.4 回归：人类 GUI 发文件 / `arlink ai send_file` 正常

## §8.5 本分支验收记录（2026-08-01，feat/agent-link）
- **Phase 1/2/3（落盘+接收接线+MCP/CLI）**：`cargo check` 全绿 ✅
- **Phase 4（--agent-link headless）**：`args.agent_link` + `--agent-link` 解析 + 强制 `no_browser` 已实现；`cargo check` 绿 ✅
- **Phase 5.1 单测**：`state.rs` 抽 `filter_agent_log_since` 纯函数 + 3 个临界点测试（since=0 全返 / 末位空 / 中间精确）；`cargo test` **31 passed 0 failed** ✅
- **Phase 5.2 clippy**：`cargo clippy --all-targets --all-features -- -D warnings` **全绿**（修 1 处 collapsible_if）✅
- **Phase 5.3 本地 headless 冒烟（Mac 单机）**：
  - `arlink2 --agent-link` 无窗口/无浏览器秒起（~30ms），MCP 8222 自描述正常 ✅
  - `POST /agent_recv since=0` 初始空；`POST /agent_ack` 落 `read` 回执；`agent_recv` 随即增量取到（cursor 单调）✅
  - `arlink ai agent log` 正确尾查 `~/.arlink/agent-log.jsonl`；落盘文件生成 ✅
  - **未跑通项**：同沙盒两本地实例 `send→receive→落盘` 因 iroh P2P 在 loopback 上超时（"iroh 连接对端超时 8s"），属**沙盒网络限制非代码缺陷**；真实 Mac↔Win P2P 在先前会话已验证通。→ **receive→落盘整链路待用户在真实双机环境验收**（命令见 §5.3）。
- **交付边界（§9）**：不升版 / 不 push / 不 Release；验证通过 `git merge` 回 main 由用户拍板。

## §9 验收与交付边界
- 运行：`cargo check --workspace && cargo clippy --all-targets -D warnings && cargo test`
- **到此停止**：不升版本、不 git push、不 Release、不部署
- 回主对话报告：「验收 OK，agent 通道已落盘可轮询，headless 模式可用」

## §10 自我处置 + 参考代码位置
- 小问题（命名/风格）：独立判断记 TODO 继续
- 大问题（架构矛盾）：暂停，贴文件+行号+方案，报告用户
- 不编造：ALPN/帧类型/信封结构以 `sts-x`/`Read` 现有源码为准
- **参考代码位置表**：

| 要什么 | 去哪读（path:行号） |
|--------|-------------------|
| AppState 字段+push_inbox 范式 | `src/state.rs:107-178` |
| 文本接收只推 SSE 不落盘（待修点） | `src/peer.rs:116-126`（Message）/ `127-138`（Group） |
| 文本发送（已带帧 Ack，不动） | `src/peer.rs:1031-1117` |
| AI JSON 发送（send_ai，不动） | `src/peer.rs:1163-1195` |
| AI 接收 handler（待补落盘，【待确认】行号） | `src/iroh_node.rs` AiHandler `MsgType::Ai` 分支 |
| MCP handler 范式（check_inbox） | `src/ai_mcp.rs:113-167` / 工具注册 `62-95` |
| CLI 子命令范式（run_ai_cli） | `src/main.rs:885-1017` |
| Args 结构与解析（待加 flag） | `src/main.rs:91-148` |
| UI 模式分支（待加 agent_link 抑制） | `src/main.rs:204-313` |
| 默认 Token（不改，仅认知） | `src/main.rs:88` |
| 启动扫描 inbox 重建索引（仿写 agent_log） | `src/main.rs:788-828` |
