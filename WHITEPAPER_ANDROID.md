# ARLink Android 移植实施白皮书

> 版本：v1.0 · 2026-08-28
> 目标：将 ARLink v2.2.2（Mac/Win 桌面端）移植为 Android APK，实现 P2P 文件直传同等功能。
> 策略：Rust 核心交叉编译为 `.so` + JNI 桥接 + Android WebView 套壳，最大化复用现有代码。

---

## 1. 项目现状分析

### 1.1 技术栈

| 层级 | 技术 | Android 兼容性 |
|------|------|---------------|
| 网络层 | iroh 1.x（QUIC 加密 P2P，支持跨网中继） | ✅ iroh 官方支持 Android |
| 异步运行时 | tokio 1.40（multi-thread） | ✅ 兼容 |
| HTTP 服务 | axum 0.7 + SSE | ✅ 兼容（本地 localhost 服务） |
| 传输引擎 | zstd 压缩 / blake3 去重 / tar 文件夹归档 / 断点续传 | ✅ 纯 Rust，全平台兼容 |
| 设备发现 | mdns-sd 0.12（局域网）+ iroh NodeId（跨网） | ⚠️ mDNS 需 Android 多播权限 |
| GUI 壳 | wry 0.47 + tao 0.34（桌面 WebView 窗口） | ❌ 不支持 Android，需替换为系统 WebView |
| 桌面专属 | macOS objc2 菜单 / Windows winresource 图标 / PidLock / 自动更新 | ❌ 全部剥离 |

### 1.2 可复用核心（~85% 代码）

以下模块为纯 Rust，不依赖桌面 GUI，可直接交叉编译到 Android：

```
bootstrap()          — 初始化 token/目录/端口/state/iroh 节点
start_services()     — 启动 TCP/HTTP/mDNS/watcher/去重持久化/续传清理/自动重连
serve_http()         — axum WebUI + API 服务（端口 8221）
api.rs               — 全量 HTTP API（上传/下载/消息/对等设备/收件箱）
webui.rs             — 嵌入 index.html 的 WebUI 处理器
iroh_node.rs         — iroh 加密 P2P 端点绑定与 ALPN
peer.rs / pipe.rs    — P2P 传输管道与调度
dedup.rs / resume.rs — 内容去重与断点续传
message.rs           — 消息帧协议
discover.rs          — mDNS 发现与手动连接
watcher.rs           — outbox 目录监听
scheduler.rs         — 定时消息调度
state.rs             — 全局共享状态
sse.rs               — SSE 事件推送
path_util.rs         — 跨平台路径工具（通过 ARLINK_HOME 环境变量适配 Android）
```

### 1.3 需剥离的桌面依赖

| 模块 | 原因 | Android 替代 |
|------|------|-------------|
| `run_window_show()` | wry/tao 桌面窗口 | Android WebView（系统原生） |
| `PidLock` | 桌面单实例锁 | Android 应用级单实例（manifest `singleTask`） |
| `update.rs` | 桌面自动更新 | APK 安装包更新（Google Play / 手动） |
| `install_edit_menu()` | macOS objc2 剪贴板菜单 | WebView 原生支持长按复制 |
| `load_window_icon()` | tao 窗口图标 | Android 资源图标 |
| `winresource` build-dependency | Windows exe 图标 | 不需要 |
| `objc2` / `objc2-foundation` | macOS 菜单 | 不需要 |

### 1.4 WebUI 前端适配评估

现有 `webui/index.html`（982 行）已具备：
- ✅ `<input type="file" multiple>` 文件选择器 → 走 `/api/upload`
- ✅ `onFiles(files)` → `fetch('/api/upload?name=...&to=...&token=...', {method:'POST', body:f})`
- ✅ SSE 实时事件（进度/对等设备/收件箱）
- ✅ 响应式布局（最小宽度 420px，适配手机竖屏）
- ✅ Token 通过 URL query 参数传递（`?token=...`）

**结论：前端零改动。** Android WebView 只需启用 `onShowFileChooser` 响应文件选择器，即可完整复用上传链路。

---

## 2. 技术方案

### 2.1 整体架构

```
┌─────────────────────────────────────────────────┐
│                  Android APK                      │
│                                                    │
│  ┌──────────────┐    ┌────────────────────────┐  │
│  │  Kotlin 层   │    │    Rust 层 (.so)       │  │
│  │              │    │                        │  │
│  │ MainActivity │───▶│ JNI: start_arlink()   │  │
│  │  - WebView   │    │   │                    │  │
│  │  - 文件选择  │    │   ▼                    │  │
│  │  - 权限申请  │    │ bootstrap()            │  │
│  │              │    │ start_services()       │  │
│  │ ForegroundSvc│    │ serve_http (axum)      │  │
│  │  - 通知栏    │    │   │                    │  │
│  │  - 保活      │    │   ▼                    │  │
│  │              │    │ iroh P2P 节点          │  │
│  │ ArLinkNative │    │ mDNS / 传输 / 去重     │  │
│  │  (JNI 加载)  │    │                        │  │
│  └──────────────┘    └────────────────────────┘  │
│         │                      ▲                   │
│         │    http://localhost  │                   │
│         └──────────────────────┘                   │
│                                                    │
└─────────────────────────────────────────────────┘
```

### 2.2 Rust 端改造

#### 2.2.1 Cargo.toml 变更

```toml
# 新增 lib target（Android 编译为 cdylib）
[lib]
name = "arlink2"
path = "src/lib.rs"
crate-type = ["cdylib", "rlib"]

# bin target 仅在 desktop feature 下编译
[[bin]]
name = "arlink2"
path = "src/main.rs"
required-features = ["desktop"]

# 新增 desktop feature，收拢所有桌面专属依赖
[features]
default = ["webui", "snapshot", "netprobe", "desktop"]
desktop = ["dep:wry", "dep:tao", "dep:image"]
webui = ["dep:axum", "dep:tower-http", "dep:async-stream", "dep:futures-core"]
snapshot = ["dep:sysinfo"]
netprobe = []
minimal = []

# 桌面依赖改为 optional
wry = { version = "0.47", default-features = false, features = ["os-webview", "drag-drop"], optional = true }
tao = { version = "0.34", default-features = false, features = ["rwh_06"], optional = true }
image = { version = "0.25", optional = true }

# macOS objc2 仅 desktop + macos
[target.'cfg(all(target_os = "macos", feature = "desktop"))'.dependencies]
objc2 = { version = "0.5", features = ["exception"] }
objc2-foundation = { version = "0.2", features = ["NSString"] }

# Windows winresource 仅 desktop + windows
[target.'cfg(all(target_os = "windows", feature = "desktop"))'.build-dependencies]
winresource = "0.1"
```

#### 2.2.2 源码拆分

- **`src/lib.rs`（新增）**：声明所有 `pub mod`，导出 `bootstrap()` / `start_services()` / `serve_http()` 等核心函数，包含 Android JNI 入口。
- **`src/main.rs`（改造）**：仅保留桌面专属代码（`run_window_show` / `PidLock` / `LOADER_TEMPLATE` / `install_edit_menu` / `load_window_icon`），核心逻辑通过 `use arlink2::*;` 引用。
- **`src/android.rs`（新增）**：JNI 函数实现，调用 `lib.rs` 导出的核心函数。

#### 2.2.3 JNI 接口契约

```rust
// Java 包名: com.arlink2
// 类名: ArLinkNative

/// 启动 ARLink 服务（阻塞调用，应在子线程执行）
/// 参数: home_dir - Android 应用私有目录（filesDir 绝对路径）
/// 返回: 0=成功, 非0=错误码
#[no_mangle]
pub extern "system" fn Java_com_arlink2_ArLinkNative_startArLink(
    _env: JNIEnv,
    _class: JClass,
    home_dir: JString,
) -> jint

/// 获取当前服务状态
/// 返回: 0=未启动, 1=运行中, 2=已停止
#[no_mangle]
pub extern "system" fn Java_com_arlink2_ArLinkNative_getStatus(
    _env: JNIEnv,
    _class: JClass,
) -> jint

/// 停止 ARLink 服务
#[no_mangle]
pub extern "system" fn Java_com_arlink2_ArLinkNative_stopArLink(
    _env: JNIEnv,
    _class: JClass,
)
```

#### 2.2.4 Android 目录适配

通过环境变量 `ARLINK_HOME` 指向 Android 应用私有目录：

```
ARLINK_HOME = /data/data/com.arlink2/files/arlink/
├── inbox/       — 接收文件（应用私有，通过 MediaStore 共享给系统相册/下载）
├── outbox/      — 待发送目录
├── tmp/         — 分片临时目录
├── cache/       — 去重表 / node_secret.key
└── agent-log.jsonl
```

`ArDirs::init()` 已支持 `ARLINK_HOME` 环境变量覆盖，**无需修改 path_util.rs**。

### 2.3 Android 端实现

#### 2.3.1 项目结构

```
android/
├── app/
│   ├── build.gradle.kts
│   ├── proguard-rules.pro
│   └── src/main/
│       ├── AndroidManifest.xml
│       ├── java/com/arlink2/
│       │   ├── MainActivity.kt        # WebView 主界面
│       │   ├── ArLinkService.kt       # 前台服务（保活+通知栏）
│       │   ├── ArLinkNative.kt        # JNI 绑定
│       │   └── FileChooser.kt         # WebView 文件选择器桥接
│       ├── jniLibs/
│       │   └── arm64-v8a/
│       │       └── libarlink2.so      # cargo-ndk 编译产物
│       └── res/
│           ├── layout/activity_main.xml
│           ├── values/strings.xml
│           ├── values/colors.xml
│           ├── xml/network_security_config.xml
│           └── mipmap-xxxhdpi/ic_launcher.png
├── build.gradle.kts
├── settings.gradle.kts
├── gradle.properties
└── gradle/wrapper/
```

#### 2.3.2 MainActivity 职责

1. **权限申请**：`INTERNET` / `ACCESS_NETWORK_STATE` / `CHANGE_WIFI_MULTICAST_STATE` / `POST_NOTIFICATIONS`（Android 13+）
2. **启动前台服务**：`ArLinkService`（保活 + 通知栏显示传输状态）
3. **加载 .so 并启动 Rust 服务**：子线程调用 `ArLinkNative.startArLink(filesDir)`
4. **WebView 配置**：
   - `setJavaScriptEnabled(true)`
   - `setDomStorageEnabled(true)`
   - `setAllowFileAccess(true)`
   - `setMixedContentMode(MIXED_CONTENT_ALWAYS_ALLOW)`（localhost 同源）
   - `webViewClient` + `webChromeClient`（重写 `onShowFileChooser`）
   - 加载 `http://127.0.0.1:8221/?token=<token>&code=<code>&node=<node_id>`
5. **文件选择器**：`onShowFileChooser` → `Intent.ACTION_OPEN_DOCUMENT` → 回调 `filePathCallback`
6. **返回键处理**：`WebView.canGoBack()` → `goBack()`，否则退出

#### 2.3.3 ArLinkService 职责

1. **前台服务**：`startForeground()` + 通知渠道（`ARLINK_CHANNEL`）
2. **通知栏**：显示「ARLink 运行中 · 暗号 XXX」，点击返回 MainActivity
3. **保活**：前台服务优先级，降低被系统回收概率
4. **生命周期**：与 Rust 服务绑定，服务销毁时调用 `stopArLink()`

#### 2.3.4 AndroidManifest.xml 权限

```xml
<uses-permission android:name="android.permission.INTERNET" />
<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />
<uses-permission android:name="android.permission.ACCESS_WIFI_STATE" />
<uses-permission android:name="android.permission.CHANGE_WIFI_MULTICAST_STATE" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_DATA_SYNC" />
<uses-permission android:name="android.permission.WAKE_LOCK" />
```

**不需要**：`READ_EXTERNAL_STORAGE` / `WRITE_EXTERNAL_STORAGE`（通过 SAF 存储访问框架，无需存储权限）。

---

## 3. 编译契约

### 3.1 环境要求

| 工具 | 版本 | 用途 |
|------|------|------|
| Rust | stable (1.80+) | Rust 编译 |
| rustup target | aarch64-linux-android | Android ARM64 目标 |
| cargo-ndk | 4.x | NDK 交叉编译集成 |
| Android NDK | r26 (26.3.11579264) | C 交叉编译工具链（iroh/quiche 依赖） |
| Android SDK Platform | android-34 | 编译目标 |
| Android Build Tools | 34.0.0 | APK 打包 |
| OpenJDK | 17 | Gradle 运行 |
| Gradle | 8.5+ | Android 构建 |

### 3.2 Rust 交叉编译命令

```bash
# 设置 NDK 环境
export ANDROID_NDK_HOME=$HOME/android-sdk/ndk/26.3.11579264
export ANDROID_HOME=$HOME/android-sdk

# 编译 Android ARM64 .so（不含 desktop feature）
cd arlink2
cargo ndk -t arm64-v8a --platform 34 \
  build --release --no-default-features \
  --features "webui,snapshot,netprobe"

# 产物位置
# target/aarch64-linux-android/release/libarlink2.so
```

### 3.3 APK 打包命令

```bash
cd android
./gradlew assembleRelease

# 产物位置
# android/app/build/outputs/apk/release/app-release.apk
```

### 3.4 签名配置

使用 debug keystore 签名（可直接安装测试）：
- Keystore: `~/.android/debug.keystore`
- Alias: `androiddebugkey`
- Password: `android`

---

## 4. 阶段目标与验收标准

### Phase 1：Rust 核心可编译为 Android .so

**目标**：`cargo ndk build` 成功产出 `libarlink2.so`，无编译错误。

**验收标准**：
- [ ] `arlink2` crate 拆分 lib.rs + main.rs 完成
- [ ] `desktop` feature 收拢所有桌面依赖（wry/tao/image/objc2/winresource）
- [ ] `--no-default-features --features "webui,snapshot,netprobe"` 桌面端编译通过
- [ ] `cargo ndk -t arm64-v8a build --release` 成功
- [ ] 产物 `libarlink2.so` 存在且 > 5MB（包含 iroh/tokio/axum）

### Phase 2：JNI 桥接 + Android 壳工程

**目标**：Android 工程能加载 .so，启动 Rust 服务，WebView 显示 WebUI。

**验收标准**：
- [ ] JNI 函数 `startArLink` / `getStatus` / `stopArLink` 实现完成
- [ ] Android 工程编译通过（`./gradlew assembleDebug`）
- [ ] APK 安装后启动，前台服务通知栏显示
- [ ] WebView 加载 `http://127.0.0.1:8221` 显示 ARLink 界面
- [ ] `/api/health` 返回 `{"status":"ok",...}`
- [ ] 配对码 / NodeId 正确显示

### Phase 3：功能对等验证

**目标**：Android 端与桌面端（Mac/Win）实现 P2P 文件直传同等功能。

**验收标准**：
- [ ] Android ↔ Mac 局域网 mDNS 自动发现对端
- [ ] Android ↔ Mac 跨网 iroh 中继连接
- [ ] Android 发送文件到 Mac（通过 WebView 文件选择器 + /api/upload）
- [ ] Mac 发送文件到 Android（接收文件落地应用私有目录）
- [ ] 文件夹发送（tar 归档）正常
- [ ] 大文件（>100MB）分块传输 + 断点续传正常
- [ ] BLAKE3 去重生效（重复文件秒传）
- [ ] zstd 压缩生效
- [ ] 文字消息双向收发
- [ ] SSE 实时进度推送正常
- [ ] 收件箱列表 / 文件下载正常

### Phase 4：体验优化与打包

**目标**：APK 体积合理，运行稳定，可分发。

**验收标准**：
- [ ] APK 体积 < 30MB（Rust .so 压缩后）
- [ ] 冷启动到 WebUI 显示 < 5s
- [ ] 后台传输不被系统回收（前台服务保活）
- [ ] 通知栏显示传输状态
- [ ] release 签名 APK 可直接安装
- [ ] 无崩溃 / ANR

---

## 5. 风险与应对

| 风险 | 影响 | 应对 |
|------|------|------|
| iroh Android 交叉编译失败（quiche/boringssl C 依赖） | P0 - 核心功能不可用 | cargo-ndk 自动处理 NDK 工具链；iroh 1.x 官方验证 Android 可用；备用方案：降级到纯 TCP 传输（peer.rs 已有 TCP 服务端） |
| mDNS 在 Android 上被系统限制 | P1 - 局域网自动发现失效 | 申请 `CHANGE_WIFI_MULTICAST_STATE` 权限；Android 12+ 多播可能受限，备用方案：手动输入配对码 / NodeId 连接（已有 `/api/connect`） |
| WebView 文件选择器大文件上传 OOM | P1 - 大文件发送失败 | `/api/upload` 已支持 2GB body limit；Android `content://` URI 流式读取，WebView `onShowFileChooser` 返回 URI，fetch 自动分块；备用：超大文件通过 SAF 复制到应用目录再走 `/api/send` |
| 接收文件在应用私有目录，用户无法直接访问 | P2 - 体验问题 | 接收完成后通过 `MediaStore` 扫描入库，或提供「分享到」按钮调用系统分享面板 |
| Android 后台限制导致 iroh 连接断开 | P2 - 跨网传输中断 | 前台服务 + `WAKE_LOCK`；iroh 自动重连机制（已有 `auto_reconnect`） |
| APK 体积过大（iroh+tokio+axum 静态链接） | P3 - 分发体验 | `crate-type = ["cdylib"]` + release LTO + strip；APK 压缩后预计 15-25MB |

---

## 6. 关键决策记录

| 决策 | 选择 | 理由 |
|------|------|------|
| GUI 方案 | Android 系统 WebView 套壳 | 复用现有 webui/index.html（982 行），零前端改动； wry 不支持 Android |
| Rust 入口 | JNI + cdylib | 标准 Android Rust 集成方式；cargo-ndk 成熟工具链 |
| 源码组织 | 拆分 lib.rs（核心）+ main.rs（桌面壳） | 桌面 bin 和 Android lib 共享核心模块，避免代码重复 |
| 桌面依赖管理 | `desktop` feature 收拢 | 条件编译，Android 编译时零桌面依赖 |
| 文件发送路径 | WebView `<input type="file">` → `/api/upload` | 现有前端已实现，无需拿真实文件路径；SAF 权限友好 |
| 目录适配 | `ARLINK_HOME` 环境变量 | `ArDirs::init()` 已支持，无需修改 path_util.rs |
| 最低 SDK | API 24 (Android 7.0) | 覆盖 98%+ 设备；iroh/axum 无更高要求 |
| 目标 SDK | API 34 (Android 14) | 2026 年 Google Play 要求 |
| ABI | arm64-v8a 仅 | 2026 年 99%+ Android 设备为 64 位；减小 APK 体积 |

---

## 7. 文件清单

### 新增文件

```
WHITEPAPER_ANDROID.md                              # 本文档
arlink2/src/lib.rs                                  # Rust 库入口（核心模块 + JNI）
arlink2/src/android.rs                              # Android JNI 实现
android/                                             # Android 工程根目录
├── build.gradle.kts
├── settings.gradle.kts
├── gradle.properties
├── gradle/wrapper/gradle-wrapper.properties
├── gradlew / gradlew.bat
└── app/
    ├── build.gradle.kts
    ├── proguard-rules.pro
    └── src/main/
        ├── AndroidManifest.xml
        ├── java/com/arlink2/
        │   ├── MainActivity.kt
        │   ├── ArLinkService.kt
        │   ├── ArLinkNative.kt
        │   └── FileChooser.kt
        ├── jniLibs/arm64-v8a/libarlink2.so       # 编译产物（不入库）
        └── res/
            ├── layout/activity_main.xml
            ├── values/strings.xml
            ├── values/colors.xml
            ├── xml/network_security_config.xml
            └── mipmap-xxxhdpi/ic_launcher.png
```

### 修改文件

```
arlink2/Cargo.toml       # 新增 [lib] / [[bin]] / desktop feature / 条件依赖
arlink2/src/main.rs      # 剥离核心逻辑到 lib.rs，仅保留桌面专属代码
```

---

*白皮书结束 · 实施阶段见各模块代码注释与 commit log*
