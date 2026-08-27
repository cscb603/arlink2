# ARLink v2.2 白皮书 — 工业级优化 + 群聊 + 智能管家

> AI 可消费契约。执行另开对话，不在此对话编码。
> 版本：v2.2 | 基座：v2.1.1（git tag v2.1.1）

---

## §0 项目定位

| 维度 | 内容 |
|------|------|
| 项目名 | ARLink v2.2 |
| 基座版本 | v2.1.1（invite code + gentle reset + PEX） |
| 目标 | 一次性升级：大文件并行加速 + 广播群聊 + 定时消息 + 工业级代码 + UX |
| 铁律 | 不丢功能、不换架构、不改 iroh 版本、不引外部服务、零新依赖 |
| 空间预算 | 二进制增量 ≤ 2MB（当前 ~22MB → ≤24MB） |

### §0.1 不做什么

- ❌ 不引入外部服务器/数据库
- ❌ 不改 iroh 1.0.3 版本
- ❌ 不改身份/邀请码/PEX 机制
- ❌ 不加 WebRTC（已用 QUIC）
- ❌ 不加群聊持久化到数据库（仍用内存+文件）
- ❌ 不改成非 P2P 架构

### §0.2 技能调用指南

```
1. 本白皮书是唯一执行依据
2. 先备份源码（git tag + zip），再动手改代码
3. 改一处验一处（cargo check），不批量改完再回头
4. 跨平台编译走 rust-cross-platform-packaging 技能
5. clippy 零警告门禁
```

---

## §1 大文件并行加速（P0）

### §1.1 现状

- 单文件单 QUIC 流串行发送分片（peer.rs `send_file`）
- `merge_chunks` 按 `chunk_{idx:06}.bin` 序号合并
- `recv_one` 按 idx 写入同名文件

### §1.2 并行设计

**发送侧（`send_file`）**：
```
1. state.iroh.connect() → 一条 iroh 连接 conn（可 Clone，Arc 内部引用）
2. conn.open_bi() → 第一条流：做 ProbeResume 探询 + 发 chunk[0..end]（原有逻辑，但只发前 1/N 块）
3. 另 spawn N-1 个 tokio 任务，每个：
   - conn.clone() 拿到同一连接的引用
   - conn.open_bi() → 新流
   - 发 chunk[my_start..my_end]
4. 每个任务写完 chunk 后等待对端 Ack（空帧）
```

**并行度**：
- 固定 4 流（`PARALLEL_STREAMS = 4`，可配置环境变量 `ARLINK_PARALLEL`）
- 仅对大小 > `PARALLEL_MIN_SIZE`（256MB）启用并行
- 小文件走原串行逻辑不变

**接收侧（`handle_conn` / `handle_file_conn`）**：
- 当前 TCP 版 `handle_conn` 循环读帧——**TCP 无法多流，只有单通道，不改**
- iroh 版（ALPN_FILE）接收侧需要改造：
  - `accept_bi()` 接受多条流
  - 每条流独立写 `chunk_{idx}.bin`（`recv_one` 共享 tmp_dir，无需加锁——不同 idx 写不同文件）
  - 所有流完成后 `merge_chunks`
  - 难点：如何检测"所有流都已完成"？方案：发送端最后一条流完成后 write_frame 发 `MsgType::Done`，接收端收到 Done 后检查是否还有未到 chunk→开始合并

**下策**：如果并行流太复杂改不动，一个**更简单的加速**是：`send_file` 内部对每个 chunk `tokio::spawn` 发同一个流，利用 tokio 的 write 并发（QUIC 会自动打包）。但收益有限。

### §1.3 防护

| 风险 | 处理 |
|------|------|
| 多流写同一 chunk_idx | 发送端保证每流独立 idx 区间，不重叠 |
| 某流失败 | 其他流继续，失败的 chunk 由最终 `merge_chunks` 发现缺失 → 报错 → 发起端重传 |
| 接收端收到 Done 时还有 chunk 未到 | 设 `DONE_TIMEOUT = 30s` 等待；超时后缺失 chunk 报错 |
| BLAKE3 校验失败 | 现有关闭文件报错逻辑不变 |

### §1.4 文件变更

| 文件 | 改动 |
|------|------|
| `src/peer.rs` `send_file` | 并行分片发送逻辑（~50 行新代码） |
| `src/peer.rs` `handle_conn` iroh 分支 | 多流 accept + 完成检测（~40 行） |
| `src/message.rs` | 新增 `MsgType::StreamDone` 帧类型（1 行枚举 + 1 行匹配） |
| **新增依赖** | 无（全用现有 tokio + iroh） |

---

## §2 广播群聊（P0）

### §2.1 现状

- 消息走 `MsgType::Message`，一对一发送
- "小组"概念不存在

### §2.2 设计

**协议层**：新增 `MsgType::GroupMessage`
```rust
MsgType::GroupMessage => {
    // 已有字段：text, from, msg_id, token_hash
    // 新增字段：无（复用 Envelope 现有字段）
    // 约定：msg_id 以 "grp_" 前缀标记，group 由 msg_id 分组
}
```

**后端 API**：
```
POST /api/broadcast
Body: { "text": "大家早安" }
行为：遍历 peers 表中所有 online && token_ok 的对端
      每人调一次 send_message（复用现有函数）
      同时本地也 push_inbox 一条消息标记为 group
用途：AI 接口/MCP 也可直接调
```

**前端 UI**：
- 设备列表末尾追加「📢 小组」虚拟 chip
- 点击小组 chip → 显示小组对话视图
- 发送的消息以 `GroupMessage` 类型发到所有人
- 收到 `GroupMessage` → 归类到小组视图
- 显示格式：`[小组] 张三: 大家早安`
- 去重：同一 `msg_id` 不重复显示

**SSE 事件**：
- 新增 `group_message` 事件类型（与 `message` 并行）
- 前端按事件类型分路到不同视图

### §2.3 防护

| 风险 | 处理 |
|------|------|
| 离线设备收不到广播 | 跳过，不影响在线设备（与现有 send_message 一致） |
| 发送者自己也看不到 | AP侧产本地 `group_message` SSE 事件 |
| 消息顺序混乱 | 按 `received_at` 时间戳排序（与现有 inbox 逻辑一致） |

### §2.4 文件变更

| 文件 | 改动 |
|------|------|
| `src/message.rs` | 新增 `MsgType::GroupMessage`（1 行） |
| `src/api.rs` | 新增 `POST /api/broadcast` 路由 + handler（~20 行） |
| `src/peer.rs` `handle_conn` | `GroupMessage` 分支：emit `group_message` SSE + push_inbox（~15 行） |
| `webui/index.html` | 新增「📢 小组」chip + 视图切换 + 广播发送（~30 行） |
| **新增依赖** | 无 |

---

## §3 定时消息（P1）

### §3.1 设计

**后端 API**：
```
POST /api/schedule
Body: { "at": "07:00", "to": "A", "text": "早安", "repeat": "once" | "daily" }
返回: { "scheduled": true, "id": "sched_xxx" }

DELETE /api/schedule/:id
删除已安排的任务

GET /api/schedule
列出所有已安排的任务
```

**后端实现**：
- 新增 `src/scheduler.rs` 模块：Scheduler 结构体
- 存储：`Vec<ScheduledTask>` 内存 + `schedules.json` 持久化
- 调度线程：`tokio::spawn` 一个 loop，每 30 秒检查一次到期任务
- 到期任务：调 `send_message()`（复用现有函数）
- 支持：一次性（执行后删除）和每日重复

**ScheduledTask 结构**：
```rust
struct ScheduledTask {
    id: String,
    at: String,        // "HH:MM" 格式
    to: String,         // 设备 key
    text: String,
    repeat: RepeatMode, // Once | Daily
    enabled: bool,
}
```

### §3.2 不做的

- ❌ 不支持 cron 表达式（"HH:MM" 格式足够了）
- ❌ 不支持"每隔 X 分钟"（先最小化）
- ❌ 不 SMS/推送通知（只通过 ARLink 发消息）

### §3.3 文件变更

| 文件 | 改动 |
|------|------|
| `src/scheduler.rs` | 新建：Scheduler 结构 + 调度逻辑（~80 行） |
| `src/api.rs` | 新增 3 个 API 路由（~40 行） |
| `src/main.rs` | 初始化 Scheduler（~5 行） |
| `src/state.rs` | 新增 `AppState.scheduler` 字段（~3 行） |
| `Cargo.toml` | 无新增依赖 |
| `webui/index.html` | 定时面板：添加/查看/删除（~40 行） |

---

## §4 工业级代码优化（P2）

### §4.1 清单

| 检查项 | 当前状态 | 目标 |
|--------|---------|------|
| clippy 零警告 | ✅ 已达标 | 保持 |
| cargo test 全过 | ✅ 28/28 | 保持或增加 |
| 所有 `unwrap()` 审查 | ⚠️ 不确定 | 全部替换为 `context()` / `expect()` 或 `?` |
| 错误类型统一 | ✅ 已有 `ArError` | 保持 |
| 日志分级 | ⚠️ 部分 info 应为 debug | trace/debug/info/warn/error 分级 |
| 死代码 | ⚠️ 可能有 | 编译器 `#[warn(dead_code)]` 检查 |
| `unsafe` 块审查 | ⚠️ 可能有 | 最少化 + 加 safety 注释 |
| webui JS 无 console 泄漏 | ✅ | 保持 |

### §4.2 执行策略

```
grep -rn "\.unwrap()" src/ | grep -v "\.unwrap_or\|#\[test\]"  # 审查每个 unwrap
grep -rn "unsafe" src/                                          # 审查每个 unsafe
grep -rn "tracing::info" src/ | grep -v "启动\|接收完成\|发送完成"  # 评估日志级别
```

---

## §5 UX 打磨（P2）

| 改进 | 描述 |
|------|------|
| 文件传输进度条 | SSE `progress` 事件已有 → 前端显示进度条或百分比 |
| 小组对话视图 | 见 §2.2 |
| 定时任务面板 | 见 §3.1 |
| macOS 原生窗口 | 窗口标题显示传输状态 |
| 断连优雅提示 | 连接断开时显示横幅而非 JS alert |

---

## §6 备份与回滚

### §6.1 事前备份

```
git tag v2.1.1   # 已做
git checkout v2.1.1   # 回滚到此
```
另打源码 zip：
- `~/Downloads/ARLink2-源码备份-v2.1.1.zip`
- 同步外置盘 `/Volumes/XTAP1T/存档/星 TAP 软件/`

### §6.2 事中备份

每完成一个 Phase（大文件/群聊/定时/代码清理）提交 git，
打完通过后同步一份 zip。

---

## §7 架构总览（改动文件一览）

```
src/
├── message.rs        # +GroupMessage, +StreamDone 枚举值
├── peer.rs           # send_file 并行化 + handle_conn 多流 + GroupMessage 分支
├── api.rs            # +/api/broadcast, +/api/schedule, +/api/schedule/:id
├── scheduler.rs      # [NEW] 定时调度模块
├── state.rs          # +scheduler 字段
└── main.rs           # +scheduler 初始化
webui/index.html      # 小组chip + 定时面板 + 进度条
Cargo.toml            # 无新增依赖
```

### §7.1 Phase 冲突矩阵

| Phase | 改 peer.rs | 改 api.rs | 改 message.rs | 新建 scheduler.rs | 改 webui |
|-------|-----------|-----------|--------------|------------------|---------|
| §1 并行加速 | ✅ | ❌ | ✅ | ❌ | ❌ |
| §2 群聊 | ✅ | ✅ | ✅ | ❌ | ✅ |
| §3 定时 | ❌ | ✅ | ❌ | ✅ | ✅ |
| §4 代码清理 | ✅ | ✅ | ✅ | ✅ | ✅ |
| §5 UX | ❌ | ❌ | ❌ | ❌ | ✅ |

冲突可并行：§1/§2/§3 改不同函数，git add 无冲突。

---

## §8 验收标准

| # | 标准 | 检查方式 |
|---|------|---------|
| 1 | 单文件 >256MB 并行分 4 流传速 | e2e 测：100MB+500MB+1GB 文件传输时间对比 |
| 2 | 群聊发一条所有人收到 | 双实例 e2e 测：A 发广播 → B/C 都收到 |
| 3 | 定时消息准点发送 | `curl /api/schedule` → 等 1 分钟 → 消息到达 |
| 4 | clippy 0 warning | `cargo clippy 2>&1 | grep -c warning` = 0 |
| 5 | 28 测试全过 | `cargo test` = 28 passed |
| 6 | 跨平台编译 | mac release + windows xwin 双通 |
| 7 | 升级不丢身份 | 本机 app 替换后 MAC-b850 不变，Win-ce05 仍在线 |
| 8 | 空间预算 | 二进制增量 ≤ 2MB |

---

## §9 执行顺序

```
执行顺序（依赖关系自上而下）：
1. 备份源码 + git tag
2. §1 并行加速（最核心，先改）
   → cargo test + e2e 测大文件
3. §2 广播群聊（独立，可并行 §3）
   → e2e 测双实例广播
4. §3 定时消息（独立）
   → e2e 测定时发送
5. §4 代码清理（独立，最后一并做）
6. §5 UX 打磨
7. 全量编译 + 双端打包 + 外置盘同步
8. 替换本机 app
9. 验收
```
