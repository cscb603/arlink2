# ARLink v2.0 白皮书 — iroh P2P 网络层替代方案（方案 A 定稿 + 五道护栏）

> 路径：/Users/xtap/Documents/AI/arlink2/WHITEPAPER-arlink-v2.md
> 版本：v0.3 | 状态：批准待执行 | 模式：智能执行（一路到底，不逐 Phase 确认；仅架构矛盾或同一步编译失败 >2 次时暂停）
> 实测环境：macOS 26 / rustc 1.93.1 / cargo 1.93.1 / 主盘可用 28 GiB / 外置盘 XTAP1T 307 GiB
> 总代码量（v1.x 参考）：src 16 文件 ~7 KB 路由 + WebUI；v2.0 预计新增 ~600 行、修改 ~0 行 v1.x

---

## §0 技能调用指南（执行专用）

| Phase 时机 | 调用技能 | 用途 | 条件 |
|-----------|---------|------|------|
| 每个 Phase 完成后 | `code-reviewer` | 审查新增/修改代码质量 | 必调 |
| 新增模块完成后 | `test-generator` | 为新模块生成单元测试 | 必调 |
| 重构时 | `code-refactorer` | 优化结构 | 按需 |
| Rust 疑难 | `rust-expert` | 最佳实践/性能 | 按需 |
| 工业级门禁 | `industrial-code-sop` | clippy -D warnings 体检 | 按需 |
| 打包/交叉编译 | `rust-cross-platform-packaging` / `mac-app-packaging` | 出包避坑 | 按需 |
| 遇 Bug/故障 | `systematic-debugging` | 分层定位根因，不盲试 | 遇 Bug 必调 |
| 收尾 | `workspace-butler` | 清理临时/备份文件 | 必调 |
| 代码定位 | `sts-x` | 替代 Grep/Read，省 ~80% token | 全程 |

> 🐞 遇 Bug 调 `systematic-debugging`：先复现→分层定位（物理/环境/配置/应用）→验证假设→二分/最小复现→根因修复，不盲试。
> 匹配度说明：以上技能均匹配 v2.0 工作流；`project-blueprint` 仅用于本设计对话，不进执行对话。

---

## §1 核心契约（第一优先级）

**一句话定义**：把 ARLink 的网络层从「同局域网 TCP」换成「iroh 加密 P2P（可跨网）」，其余一切对用户保持不变。

**我们的初衷（必须刻进每个决策）**：
> 在我自己的两台电脑（Mac ↔ Windows）之间传文件、发消息，像微信一样简单——不用 U 盘、不用网盘、不用注册账号、**不要求在同一 WiFi**。办公室 ↔ 家里（不同网络、不同运营商）也能直连或经中继互通，这是 v2.0 存在的唯一理由。普通用户双击就能用。

v2.0 的唯一目的是**让连接更稳、能跨网**，不是做新功能、不是换界面、不是改用户体验。任何偏离这个初衷的设计都算跑偏。

- **不做什么（顶层约束）**：见 §2、§3 护栏。
- **成功标准（参数化）**：见 §3 验收 + §8 实施。
- **约束**：Rust 2024 edition；网络层用 iroh 1.x（`cargo add iroh` 实测版本）；HTTP API + WebUI 完全复用 v1.x；双端（macOS / Windows x86_64）必须都可运行。
- **UI 原则**：**零改动**。WebUI 的 DOM 结构、交互、回调、文案与 v1.x 一致；仅允许新增「连接状态/中继 fallback」等**附加**提示，不得删改既有元素。

---

## §2 不做什么（代码级硬约束）

1. ❌ **不碰 v1.x 代码**。v2.0 是独立 crate `arlink2/`，从 v1.x 复制需要复用的文件后，只在副本上改网络层。
2. ❌ **不引入 A2A 协议**。AI 通道走自定义 JSON over iroh QUIC stream（`arlink-ai` ALPN）。
3. ❌ **不自己写中继 / TURN 服务器**。用 iroh 公共中继（免费）。
4. ❌ **不引入 libp2p / WebRTC / 其他 P2P 栈**。只信 iroh 一个。
5. ❌ **不存储对端 IP 地址**。iroh 公钥（`NodeId`）寻址，不依赖 IP。
6. ❌ **不升版本 / 不 git push / 不 Release / 不部署**（除非用户明确要）。验收停在「编译通过 + 双端本地实测」交接处。
7. ⚠️ **允许**：复制 v1.x 的 `webui/index.html`、`api.rs` 路由骨架、`path_util.rs`、`state.rs` 到 `arlink2/` 后改造；新增 `arlink-ai` ALPN 处理器；新增 iroh 相关模块。

---

## §2.5 功能冻结清单（v1.x 必 100% 保留）★ 防丢功能第一道墙

以下全部来自 **v1.x 实测路由表与模块**（非凭记忆），v2.0 必须逐一保留且**行为一致**。任何 Phase 不得删、不得改语义、不得改对外 JSON 形状（只可加字段）。执行前先用 `sts-x` 读各模块确认当前实现，再动手。

### 2.5.1 HTTP API 路由（实测自 `arlink/src/api.rs:26-60`）
| 路由 | 用途 | 必须保留 |
|------|------|---------|
| `GET /api/health` | 健康检查（Token 豁免） | ✅ |
| `GET /api/peers` | 已发现/已知设备列表 | ✅ |
| `GET /api/inbox` | 收件箱列表 | ✅ |
| `POST /api/send` | 发文件 | ✅ |
| `POST /api/upload`（2GB 上限） | 上传文件 | ✅ |
| `POST /api/message` | 发文本消息 | ✅ |
| `GET /api/network/speed` | 网速探测（`netprobe.rs`） | ✅ |
| `GET /api/snapshot` / `POST /api/snapshot/push` | 快照同步（`snapshot.rs`） | ✅ |
| `POST /api/connect` | 主动连接某设备 | ✅ |
| `GET /api/token` | 令牌信息 | ✅ |
| `POST /api/reconnect` | 手动重连 | ✅ |
| `POST /api/cleanup` | 清理旧文件（默认 30 天） | ✅ |
| `GET/POST /api/aliases` | 设备别名读写（持久化） | ✅ |
| `POST /api/reveal` | 打开文件所在文件夹（平台自适应） | ✅ |
| `GET /api/inbox/file/:msg_id` | 取回某个收到文件 | ✅ |
| `GET /events`（SSE） | 实时事件推送（`sse.rs`） | ✅ |
| `/` + `/index.html` | WebUI 首页 | ✅ |

### 2.5.2 业务模块（实测自 `arlink/src/*.rs`）
| 模块 | 职责 | 必须保留 |
|------|------|---------|
| `discover.rs` | mDNS 发现 + 自动重连 + 已知设备持久化（`known_peers.json`） | ✅ 发现逻辑改为 iroh 等效，但「自动重连 / 记住已知设备」行为保留 |
| `peer.rs` | 对端连接管理（v1.x 用 TCP keepalive） | ✅ 改为 iroh 连接，但「断线可恢复」行为保留 |
| `path_util.rs` | 收件存 `~/Downloads/ARLink/`（扁平、跨平台） | ✅ 路径规则一字不改 |
| `message.rs` | 消息类型定义 | ✅ |
| `netprobe.rs` | 网速探测 | ✅ |
| `snapshot.rs` | 快照同步 | ✅ |
| `resume.rs` | 断点续传 | ✅ 改为 iroh 流续传等效 |
| `dedup.rs` | 收件去重 | ✅ |
| `watcher.rs` | 监视收件目录变化 → 推 SSE | ✅ |
| `sse.rs` | SSE 事件 | ✅ |
| `state.rs` | 应用状态 | ✅ |
| `webui.rs` + `webui/index.html` | 微信式聊天界面（内联缩略图 + 点击放大 + 打开文件夹 + 别名双击编辑 + 设备 chip + 清理/重连按钮） | ✅ **UI 零改动** |
| `error.rs` / `pipe.rs` | 错误类型 / 传输管道 | ✅ |

> **冻结铁律**：上面任一条在 v2.0 里「没了」或「行为变了」，即视为违约，必须回滚到保留态。

---

## §2.6 后端 → UI 映射表（No UX Change 落地）

核心原则：**所有改动对用户不可见（除非是「连接更稳/能跨网」的正向感知）**。

| 后端功能（v2.0 变化） | Phase | UI 落脚点 | 具体改动 | 用户感知 |
|---------|-------|----------|---------|---------|
| iroh 端点初始化 | P1 | 无 | 仅内部 | 启动更快/无感 |
| 消息经 iroh 流收发 | P2 | 无（复用 `/api/message`） | 仅 transport 替换 | 发消息照常 |
| 文件经 iroh 流收发 | P3 | 无（复用 `/api/send`/`/api/upload`） | 仅 transport 替换 | 传文件照常 |
| 中继 fallback 状态 | P1+ | 仅**新增**状态点（如「经中继连接」） | 追加文字，不动既有元素 | 知道连得稳不稳 |
| arlink-ai 通道 | P7 | 无（AI 脚本走 HTTP，不进 WebUI） | 无 UI | 无感（后台能力） |

**UI 安全边界**：✅ 现有容器内追加元素 / 改 Text / 新增 callback；❌ 改卡片样式 / 布局 / 侧边栏 / 弹窗结构 / 删除既有按钮。

---

## §3 五道护栏（执行防偏，用户明确要求）★

> 目的：防止执行 Agent（AR）在跑实现时**丢功能、发散太远、偏离初衷**。每道护栏都是「触发即停」的硬规则。执行者在每个 Phase 结束前须逐条自检。

### 护栏一 · 功能冻结（Feature Freeze）—— 防丢功能
- 触发：任何 Phase 计划动到 §2.5 清单里的路由/模块/UI 元素。
- 规则：清单内每一项在 v2.0 必须存在且行为一致。若「为了用 iroh 而不得不改某功能语义」，先暂停报告，不得私自删改。
- 自检句：「§2.5 的 17 条路由 + 13 个模块，我有没有动任何一条的语义？」

### 护栏二 · 体验零改动（No UX Change）—— 防改界面
- 触发：准备改 `webui/index.html` 的 DOM / 样式 / 交互 / 文案。
- 规则：除「新增连接状态提示」外，禁止删改任何既有的聊天界面、缩略图、lightbox、reveal 按钮、别名编辑、设备 chip、清理/重连按钮。先把 v1.x 的 `index.html` **原样复制**进 `arlink2/`，只替换传输相关 JS 调用。
- 自检句：「WebUI 和 v1.x 比，用户能看到的变化是不是只有『能跨网/更稳』？」

### 护栏三 · 范围冻结（Scope Freeze，不引入 A2A）—— 防发散
- 触发：想加「顺手做个 X」。
- 规则：下列一律禁止，出现即停——A2A 协议、自建中继/TURN、libp2p/WebRTC、账号系统、云同步、群组聊天、历史消息云存储、改 v1.x 源、升版本/git push/Release。
- 例外：仅 `arlink-ai` ALPN（自定义 JSON over iroh QUIC）是计划内**附加**通道，不干扰主流程。
- 自检句：「这个功能是不是用户要的『跨网传文件发消息』？不是就记 TODO 不动手。」

### 护栏四 · 一次一事 + 负向约束自检（单点验证）—— 防乱改
- 触发：每个 Phase 开始与结束。
- 规则：① 每 Phase 只做一件事；② 改前先 `Read` 目标文件确认当前行号；③ 改后 **工业级门禁三件套全过**才进下一段——`cargo fmt --check`（格式零偏离） + `cargo clippy --all-targets -- -D warnings`（零警告） + `cargo check`（类型通过）；④ 编译失败 >2 次 → 暂停报告；⑤ 不删「看着没用」的旧代码（先 `sts-x` probe 活仓库，记忆是假设不是事实）。
- 自检句（每次改动完必答两条）：「**我动了被禁止的东西吗？**」「**我丢了哪条 v1.x 功能？**」

### 护栏五 · 物理/网络层先于应用层（P2P 预检铁律）—— 防瞎重构
- 触发：出现「连不上 / 不通 / 收发失败」。
- 规则：**先查物理层再动代码**。跨网不通先确认：两端 NodeId 是否逐字复制正确、iroh 公共中继是否可达（`https://relay.iroh.network/`）、防火墙是否放行、是否真在俩不同网络。iroh 打洞/中转失败先读 iroh 日志确认是 direct 还是 relay fallback，**不在应用层重写消息/文件协议**。
- 自检句：「这毛病 90% 在物理/网络层，我是不是又想钻应用层改协议了？」

> 五道护栏对应 2026 实证根因：约束丢失 44.6% / 安全盲视 25.8% / 幻觉 24.9% / 开环配置 24.5% / 奖励作弊 22.3%。护栏一二三压「丢约束」，四五压「盲试/开环」。

---

## §4 火箭发射前检查清单（Phase 0 预检，必须）

### 4.1 环境实测（实测，不猜）
| 项目 | 实测值 | 要求 | 状态 |
|------|--------|------|------|
| rustc / cargo | 1.93.1 | ≥ 1.85 | ✅ |
| 主盘可用 | 28 GiB | ≥ 10 GiB | ✅ |
| 外置盘 XTAP1T | 307 GiB | 备选缓存 | ✅ |
| `cargo add iroh` 可拉 1.x | 【待执行确认】 | 能拉到 | ⏳ |

### 4.2 预检清单
- [ ] 1. 环境版本（✅ 已实测）
- [ ] 2. 磁盘空间（✅ 主盘 28G / 外置 307G）
- [ ] 3. v1.x 源文件存在性（`/Users/xtap/Documents/AI/arlink/src/*` 已确认 16 文件）
- [ ] 4. 当前编译状态（v1.x 不要求，v2.0 从 `cargo new` 开始）
- [ ] 5. 参考文件可访问（v1.x src + `webui/index.html`）
- [ ] 6. 依赖检查：`cargo add iroh` 后确认 iroh 实际版本与 1.x API（**执行时以 `cargo doc`/docs.rs 为准，不靠本白皮书 snippet 幻觉**）
- [ ] 7. 备份关键文件（v1.x 不动，故只需不误改）
- [ ] 8. UI 现有属性盘点（已：§2.5 `webui/index.html` 原样复制）
- [ ] 9. 空间预留确认（target/debug ~500MB，主盘足够）
- [ ] 10. **读防坑指南** `/Users/xtap/Documents/AI/_shared-knowledge/ai-common-pitfalls.md`
- [ ] 11. **P2P/跨机前置**：先做"环境/网络层前置检查"（同网段/ping/防火墙/NodeId 一致）——90% 连不上死在物理层

---

## §5 文件组织与空间管理

### 5.1 新增文件（arlink2/）
| 文件 | 路径 | 预计大小 |
|------|------|---------|
| Cargo.toml | `arlink2/Cargo.toml` | < 1 KB |
| 入口 | `arlink2/src/main.rs` | ~80 行 |
| iroh 封装 | `arlink2/src/iroh_node.rs` | ~150 行 |
| 协议 handler | `arlink2/src/protocol/{msg,file,ai}.rs` | ~300 行 |
| HTTP API | `arlink2/src/api.rs`（复用 v1.x 骨架） | ~复制 + 改 transport |
| WebUI | `arlink2/src/webui.rs` + `arlink2/webui/index.html`（原样复制） | 同 v1.x |
| 复用模块 | `path_util.rs`/`state.rs`/`message.rs`/`netprobe.rs`/`snapshot.rs`/`resume.rs`/`dedup.rs`/`watcher.rs`/`sse.rs`/`error.rs`/`pipe.rs` | 同 v1.x（仅改 transport 调用点） |

### 5.2 备份文件：v1.x 不动，无需备份；arlink2 为全新 crate。
### 5.3 编译产物：平时只用「工业级门禁三件套」（`cargo fmt --check` + `cargo clippy --all-targets -- -D warnings` + `cargo check`），**不 build、不 release**；release 二进制仅验收阶段各打一次双端（Mac 原生 + Win xwin 交叉），用于本地跨网实测。
### 5.4 空间预算
| 项目 | 预计占用 | 累计 |
|------|---------|------|
| 源码新增 | < 1 MB | 1 MB |
| Cargo.lock + 依赖（共享 registry） | ~200 MB | 200 MB |
| target/debug | ~500 MB | 700 MB |
| target/release（双端各一次） | ~600 MB | 1.3 GB |
| 最终二进制 | ~15 MB ×2 | — |
| **总计** | **~1.3 GB** | 主盘 28G 足够，外置盘兜底 |

---

## §6 Phase 间交叉修改冲突分析

### 6.1 冲突矩阵
| 文件 | P1 端点 | P2 消息 | P3 文件 | P7 AI | 冲突风险 |
|------|--------|--------|--------|-------|---------|
| `iroh_node.rs` | 新建 | 调用 | 调用 | 调用 | 低（集中封装） |
| `api.rs` | — | 改 send 内部 | 改 upload 内部 | 加 `/api/ai/*` | ⚠️ 中（路由集中，改前 Read） |
| `webui/index.html` | — | 仅改 JS 传输调用 | 仅改 JS 传输调用 | 不动 | ⚠️ 中（原样复制后只换调用） |
| 复用模块 | — | 调用点 | 调用点 | — | 低 |

### 6.2 执行铁律
1. Phase 严格按序，不跳过不并行。
2. 每 Phase 改前先 `Read` 目标文件确认当前行号。
3. 改后立即跑「工业级门禁三件套」：`cargo fmt --check` → `cargo clippy --all-targets -- -D warnings`（零警告）→ `cargo check`，三者全过才进下一 Phase。
4. 编译失败 >2 次 → 暂停报告。
5. **行号偏移原则**：基于当前实际行号，不依赖白皮书旧行号。

---

## §7 经验教训（arlink 血泪，必读）

### 7.1 已踩过的坑
| 坑 | 表现 | 规避 |
|----|------|------|
| 跨机连不上瞎改应用层 | 改一整天代码，根因是两端没连同一 WiFi / NodeId 抄错 | 护栏五：先查物理/网络层 |
| 记忆当事实 | 凭印象改「没用」的旧代码，结果删了还能跑的逻辑 | 护栏四：先 `sts-x` probe 活仓库 |
| 范围发散 | 顺手加功能，越做越大最后崩 | 护栏三：记 TODO 不动手 |
| UI 改坏 | 重构界面把用户习惯的按钮弄丢 | 护栏二：WebUI 原样复制只换调用 |

### 7.2 设计原则（确认后沿用）
- **网络层对上层透明**：HTTP API / WebUI 不感知底下是 TCP 还是 iroh。
- **复用优于重写**：v1.x 跑得好好的功能，复制过来只换 transport，不重写逻辑。
- **跨平台一致**：Mac/Win 双端行为、路径、文案一致（`windows_subsystem="windows"` 无黑窗）。

### 7.3 时效性检查
- iroh 1.0 于 2026-06 发布，wire 协议稳定；**执行时仍以 `cargo add iroh` 实际版本 + docs.rs 为准**（防幻觉）。
- crates.io 活跃度 / 最新版在 exec Phase 0 实测确认。

---

## §8 实施顺序（方案 A 落地）

### Phase 1：建 crate + iroh 端点（骨架）
1.1 `cargo new arlink2 --bin` → 加 iroh / axum / tokio / serde 依赖（**实测 iroh 版本**）。
1.2 写 `iroh_node.rs`：`Endpoint::builder().alpns([arlink-msg, arlink-file, arlink-ai]).bind()`；导出 `node_id()`（=公钥地址）。
1.3 `main.rs`：建端点 + 起 HTTP API（先复用 v1.x `api.rs` 骨架，transport 暂时桩接）。
验证：工业级门禁三件套全 ✅（fmt 干净 / clippy 零警告 / check 通过），端点能打印 `NodeId`。

### Phase 2：消息通道（arlink-msg）
2.1 实现 `MsgHandler`：接收 `arlink-msg` ALPN 双向流，读 JSON 消息存收件箱 + 推 SSE。
2.2 `api.rs` 的 `POST /api/message` 内部改为「经 iroh 流发给目标 NodeId」。
2.3 WebUI 复制 v1.x `index.html`，仅把发消息的 JS 调用指向新 API（行为不变）。
验证：双端（同机两实例或两台机）互发消息 <1s，WebUI 显示一致。

### Phase 3：文件通道（arlink-file）
3.1 实现 `FileHandler`：iroh 流传文件，分片 + sha256 校验 + 断点续传（复用 v1.x `resume.rs` 思路）。
3.2 `api.rs` 的 `/api/send` `/api/upload` 内部改走 iroh 流；收件仍存 `~/Downloads/ARLink/`（路径规则不变）。
3.3 复用 `dedup.rs` / `watcher.rs` / `sse.rs` 让收件箱/缩略图/打开文件夹照常工作。
验证：发 1MB / 100MB 文件，接收端 sha256 一致；reveal 按钮能打开文件夹。

### Phase 4：发现与重连（等价 v1.x discover）
4.1 用 iroh 的 NodeId 寻址替代 mDNS IP 发现；`known_peers.json` 存 NodeId（不是 IP）。
4.2 自动重连：断线后定时用已知 NodeId 重连；`/api/reconnect` 手动触发。
4.3 别名 `aliases.json` 按 NodeId 映射（不是 IP），双击编辑照常。
验证：拔网线 30s 内自动恢复；别名正确对应设备。

### Phase 5：跨网实测（护栏五重点，P0 硬关卡）
5.1 **必须用两台不在同一 WiFi / 不同网络的设备**（如办公室 Mac ↔ 家里 Win）验证 NAT 打洞 / 中继 fallback；这是 v2.0 存在的理由，不可只过局域网。
5.2 若暂时只有一台机器，先用 iroh 公共中继节点模拟跨网路径 + 局域网双实例过一遍，但**上线前必须补真跨网实测**。
5.3 读 iroh 日志确认 direct vs relay；Wireshark 抓包确认 QUIC 密文。
验证：跨网互发消息+文件成功；日志有 relay fallback 记录。

### Phase 6：外围功能等价迁移
6.1 `netprobe.rs`（网速）、`snapshot.rs`（快照同步）改走 iroh 通道。
6.2 `cleanup` / `token` / `health` / `peers` / `inbox` 路由逐一确认行为一致。

### Phase 7：AI 双向双工通道（arlink-ai，计划内附加，用户重点）
7.1 实现 `AiHandler`：`arlink-ai` ALPN，基于 iroh `open_bi` 的**双向双工** QUIC 流（两端可同时收发，互不阻塞）。
7.2 `api.rs` 加 `POST /api/ai/send`（供 Python 脚本调用），不影响主流程。
7.3 写 Python 测试脚本：两端各起一个脚本，**一边发一边收**，验证 duplex（如 Mac 脚本连续发 10 条同时收 Win 回的 10 条，无串扰/无阻塞）。
验证：Mac AI ↔ Win AI **双向双工**互发 JSON 成功；WebUI 无变化。

### Phase 8：打包双端 + 验收
8.1 Mac 原生编译 + Win `cargo xwin build`（复用 v1.x 出包流程）。
8.2 双端本地实测全功能 → 对照 §3 验收表。

---

## §9 验收与交付边界

| 级别 | 标准 | 量化指标 | 用户可见 |
|------|------|---------|---------|
| P0 | 同 WiFi 互发消息 <1s | 实测 | 是 |
| P0 | **跨网硬标准**：两台**不在同一 WiFi / 不同网络**（办公室↔家里、不同运营商）也能互发消息+文件成功 | 实测 | 是 |
| P0 | WebUI 打开显示微信式聊天界面（与 v1.x 一致） | 人工 | 是 |
| P0 | 加密：Wireshark 只见 QUIC 密文 | 抓包 | 否 |
| P0 | 自动重连：断线 30s 内恢复 | 拔网线 | 是 |
| P0 | 文件传输 sha256 一致（1MB/100MB） | 校验 | 是 |
| P0 | **v1.x 全部 17 路由 + 13 模块功能存在且行为一致** | 对照 §2.5 | 是 |
| P0 | **AI 双向双工**：Python 经 HTTP 发 JSON，对端 AI 脚本能**同时双向**收发（duplex 流，互不阻塞） | 实测 | 否（后台） |
| P1 | LAN 无中继（局域网连上后无 relay 流量） | 日志 | 否 |
| P1 | 中继回退（打洞失败自动用公共中继） | 日志 | 否 |

- 门禁三件套（必过）：`cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo check`；通过后**仅此时**各打一次双端 release（Mac 原生 + Win xwin 交叉），用于本地跨网实测。
- **到此停止**：不升版本、不 git push、不 Release、不部署。
- 回主对话报告：「验收 OK，v2.0 已实现，跨网可用，v1.x 功能全保留」。

---

## §10 自我处置 + 参考代码位置

- 小问题（命名/风格/参数）：独立判断记 TODO 继续。
- 大问题（架构矛盾/无法决策/要删 v1.x 功能）：**暂停**，贴文件+行号+方案，回主对话报告。
- **不编造**：iroh API 先 `cargo doc`/docs.rs 确认；v1.x 行为先 `sts-x` 读活源码确认。
- 参考代码位置表：

| 要什么 | 去哪读（path:行号） |
|--------|---------------------|
| v1.x 全部 API 路由 | `arlink/src/api.rs:26-60` |
| v1.x WebUI 界面 | `arlink/webui/index.html`（整体复制） |
| v1.x 收件路径规则 | `arlink/src/path_util.rs` |
| v1.x 发现/重连/别名 | `arlink/src/discover.rs` |
| v1.x 文件传输/续传 | `arlink/src/peer.rs` + `resume.rs` |
| v1.x 快照/网速/去重/监视 | `snapshot.rs` / `netprobe.rs` / `dedup.rs` / `watcher.rs` |
| iroh 1.x 真实 API | `cargo doc -p iroh` / https://docs.rs/iroh （执行时实测，不靠本白皮书 snippet） |
| 防坑指南 | `/Users/xtap/Documents/AI/_shared-knowledge/ai-common-pitfalls.md` |

> iroh API 速查（**仅参考，执行时以实测为准**）：
> ```rust
> use iroh::{Endpoint, NodeAddr, protocol::ProtocolHandler, Router};
> let ep = Endpoint::builder()
>     .alpns(vec![b"arlink-msg", b"arlink-file", b"arlink-ai"])
>     .bind().await?;
> let my_id = ep.node_id();                       // 公钥 = 地址
> let conn = ep.connect(addr, b"arlink-msg").await?;
> let (mut send, mut recv) = conn.open_bi().await?;
> // 接收端实现 ProtocolHandler::accept，按 ALPN 分派
> let router = Router::builder(ep)
>     .accept(b"arlink-msg", Arc::new(MsgHandler)).spawn().await?;
> ```
