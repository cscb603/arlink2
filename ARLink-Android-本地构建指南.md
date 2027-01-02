# ARLink Android APK 本地构建指南（macOS）

> 适用项目：`cscb603/arlink2` 的 Android 端口
> 目标：在本地 Mac 上从零搭建环境，编译出可安装的 APK
> 最后更新：2026-08-29（2026-12-31 维护：SDK 组件/NDK 描述与实际环境对齐，NDK 28.2.13676358）

---

## 一、硬件与系统要求

| 项目 | 要求 |
|------|------|
| 系统 | macOS 13 (Ventura) 或更高 |
| 芯片 | Intel / Apple Silicon (M1/M2/M3/M4) 均可 |
| 内存 | 最低 8GB，推荐 16GB+（Rust 交叉编译吃内存） |
| 磁盘 | 至少 30GB 空闲（SDK + NDK + Rust 工具链 + 构建缓存） |
| 网络 | 能访问 Google / crates.io（或配置国内镜像） |

---

## 二、工具链版本清单（必须严格对齐）

| 工具 | 版本 | 说明 |
|------|------|------|
| **JDK** | 17 (Temurin/Adoptium) | AGP 8.2 要求 JDK 17 |
| **Android SDK** | platforms;android-34（另已装 android-37.2 备用） | compileSdk = 34 |
| **Android Build-Tools** | 34.0.0（本机另装 35.0.0 / 37.0.0） | |
| **Android NDK** | 28.2.13676358（r28c） | 项目 ndkVersion 已锁定；16KB 页对齐要求 r28+ |
| **Gradle** | 8.5 | 项目 wrapper 已锁定 |
| **AGP** | 8.2.2 | 项目 build.gradle.kts 已锁定 |
| **Kotlin** | 1.9.22 | 项目已锁定 |
| **Rust** | stable（2026-12-31 本机 1.101.0） | 带 `aarch64-linux-android` target |
| **cargo-ndk** | 4.1.2 | 简化 Rust→Android 交叉编译 |
| **minSdk** | 24 | Android 7.0+ |
| **targetSdk** | 34 | Android 14 |
| **目标 ABI** | arm64-v8a | 仅 64 位 ARM（现代手机全覆盖） |

---

## 三、安装步骤

### 3.1 安装 Homebrew（如已有可跳过）

```bash
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
```

### 3.2 安装 JDK 17

```bash
brew install --cask temurin@17
```

验证：
```bash
java -version
# 应显示 openjdk version "17.x.x"
```

如果系统有多个 JDK，确保默认是 17：
```bash
/usr/libexec/java_home -V
export JAVA_HOME=$(/usr/libexec/java_home -v 17)
```

### 3.3 安装 Android SDK（命令行方式，无需 Android Studio）

下载 command-line-tools：
```bash
cd ~/Downloads
curl -O https://dl.google.com/android/repository/commandlinetools-mac-11076708_latest.zip
unzip commandlinetools-mac-11076708_latest.zip
```

安装到标准位置：
```bash
mkdir -p ~/Library/Android/sdk/cmdline-tools
mv cmdline-tools ~/Library/Android/sdk/cmdline-tools/latest
```

配置环境变量（加到 `~/.zshrc`）：
```bash
export ANDROID_HOME="$HOME/Library/Android/sdk"
export PATH="$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$PATH"
```

生效：
```bash
source ~/.zshrc
```

接受许可并安装 SDK 组件：
```bash
yes | sdkmanager --licenses
sdkmanager "platforms;android-34" "build-tools;34.0.0" "platform-tools"
```

验证：
```bash
sdkmanager --list_installed
# 应看到 platforms;android-34 和 build-tools;34.0.0
```

### 3.4 安装 Android NDK r28c（28.2.13676358）

> 2026-12-31 维护：原文 NDK r26d 描述已过时（16KB 页对齐要求 NDK r28+，且项目 `ndkVersion = "28.2.13676358"`）。用 zip 安装（不用 dmg）。

```bash
cd /tmp
curl -fSL -C - --retry 5 --retry-delay 10 -o ndk.zip \
  "https://dl.google.com/android/repository/android-ndk-r28c-darwin.zip"
rm -rf /tmp/ndk-extract && mkdir -p /tmp/ndk-extract
unzip -q ndk.zip -d /tmp/ndk-extract
# ⚠️ source.properties 的 Pkg.Revision 等号两侧有空格，必须清洗
REV=$(grep -E "^\s*Pkg\.Revision\s*=" /tmp/ndk-extract/android-ndk-r28c/source.properties | cut -d= -f2 | tr -d ' \r')
echo "NDK 版本: $REV"   # 应为 28.2.13676358
mkdir -p ~/Library/Android/sdk/ndk
mv /tmp/ndk-extract/android-ndk-r28c ~/Library/Android/sdk/ndk/$REV
rm -f ndk.zip && rm -rf /tmp/ndk-extract
```

验证 clang 存在（macOS 版 NDK 只有 darwin-x86_64 预编译目录，属正常）：
```bash
ls ~/Library/Android/sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/darwin-x86_64/bin/aarch64-linux-android34-clang
```

配置 NDK 环境变量（加到 `~/.zshrc`）：
```bash
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
export NDK_HOME="$ANDROID_NDK_HOME"
```

### 3.5 安装 Rust 工具链

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

添加 Android 交叉编译目标：
```bash
rustup target add aarch64-linux-android
```

安装 cargo-ndk：
```bash
cargo install cargo-ndk --version 4.1.2
```

验证：
```bash
rustc --version
cargo ndk --version
rustup target list --installed | grep aarch64-linux-android
```

### 3.6 （可选）配置国内镜像加速

如果 crates.io 下载慢，配置 `~/.cargo/config.toml`：
```toml
[source.crates-io]
replace-with = 'rsproxy-sparse'

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[registries.rsproxy]
index = "https://rsproxy.cn/crates.io-index"

[net]
git-fetch-with-cli = true
```

Gradle 国内镜像（项目级 `android/settings.gradle.kts` 已配 google() + mavenCentral()，如需要可加阿里云镜像）。

---

## 四、项目结构

```
arlink2-android/
├── arlink2/                          # Rust 核心库
│   ├── Cargo.toml
│   ├── src/
│   │   ├── lib.rs                    # 库入口
│   │   ├── android.rs                # JNI 绑定（startArLink/stopArLink/initContext）
│   │   ├── peer.rs                   # TCP 传输 + 设备登记
│   │   ├── discover.rs               # mDNS 发现 + 自动重连
│   │   ├── api.rs                    # HTTP API (端口 8221)
│   │   ├── iroh_node.rs              # iroh P2P 节点
│   │   └── bin/test_server.rs        # 本地无头测试服务器
│   └── webui/
│       └── index.html                # 前端界面（include_str! 嵌入二进制）
├── android/                          # Android 工程
│   ├── build.gradle.kts              # 项目级（AGP 8.2.2 + Kotlin 1.9.22）
│   ├── settings.gradle.kts
│   ├── gradle.properties
│   ├── gradle/wrapper/               # Gradle 8.5 wrapper
│   └── app/
│       ├── build.gradle.kts          # 应用级（compileSdk 34, minSdk 24, arm64-v8a）
│       └── src/main/
│           ├── AndroidManifest.xml
│           ├── java/com/arlink2/
│           │   ├── MainActivity.kt   # WebView 界面
│           │   ├── ArLinkService.kt  # 前台服务（Rust 核心在此运行）
│           │   └── ArLinkNative.kt   # JNI 外部函数声明
│           ├── jniLibs/arm64-v8a/
│           │   └── libarlink2.so     # Rust 编译产物（需手动复制）
│           └── res/
├── test_client.py                    # Python 测试客户端（模拟电脑端）
└── dist/                             # 最终 APK 输出目录
```

---

## 五、构建流程

### 步骤 1：获取源码

```bash
git clone https://github.com/cscb603/arlink2.git
cd arlink2
# 如果 Android 代码在单独分支或子目录，切换到对应位置
```

### 步骤 2：交叉编译 Rust 核心库

```bash
cd arlink2-android/arlink2

cargo ndk -t arm64-v8a \
  --manifest-path Cargo.toml \
  build --lib --release \
  --no-default-features \
  --features "webui,snapshot,netprobe"
```

> **参数说明**：
> - `-t arm64-v8a`：目标 ABI
> - `--lib`：只编译库，不编译 binary（test_server 不能交叉编译到 Android）
> - `--no-default-features`：关闭桌面端默认 feature
> - `--features "webui,snapshot,netprobe"`：启用 WebUI 嵌入、快照、网络探测

编译产物位置：
```
target/aarch64-linux-android/release/libarlink2.so
```

### 步骤 3：复制 .so 到 Android 工程

```bash
cp target/aarch64-linux-android/release/libarlink2.so \
   ../android/app/src/main/jniLibs/arm64-v8a/libarlink2.so

ls -lh ../android/app/src/main/jniLibs/arm64-v8a/libarlink2.so
# 约 20MB
```

### 步骤 4：打包 APK

```bash
cd ../android

# 用项目自带的 Gradle wrapper（自动下载 Gradle 8.5）
./gradlew assembleDebug
```

> **首次运行**：wrapper 会自动下载 Gradle 8.5，约 130MB。
> **如果 wrapper 不可用**：`chmod +x gradlew`

APK 输出位置：
```
app/build/outputs/apk/debug/app-debug.apk
```

### 步骤 5：安装到手机

```bash
# 手机开启 USB 调试，连接 Mac
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

或直接把 APK 传到手机安装。

---

## 六、一键构建脚本

把以下内容保存为 `build.sh`，放在项目根目录：

```bash
#!/bin/bash
set -e

# 环境变量
export JAVA_HOME=$(/usr/libexec/java_home -v 17 2>/dev/null || echo "/Library/Java/JavaVirtualMachines/temurin-17.jdk/Contents/Home")
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
export NDK_HOME="$ANDROID_NDK_HOME"
source "$HOME/.cargo/env"

PROJECT_ROOT="$(cd "$(dirname "$0")" && pwd)"
VERSION="2.2.2"
OUTPUT_NAME="ARLink-v${VERSION}-android-arm64.apk"

echo "=== [1/4] 交叉编译 Rust 核心 ==="
cd "$PROJECT_ROOT/arlink2"
cargo ndk -t arm64-v8a \
  --manifest-path Cargo.toml \
  build --lib --release \
  --no-default-features \
  --features "webui,snapshot,netprobe"

echo "=== [2/4] 复制 .so ==="
cp target/aarch64-linux-android/release/libarlink2.so \
   "$PROJECT_ROOT/android/app/src/main/jniLibs/arm64-v8a/libarlink2.so"
ls -lh "$PROJECT_ROOT/android/app/src/main/jniLibs/arm64-v8a/libarlink2.so"

echo "=== [3/4] Gradle 打包 APK ==="
cd "$PROJECT_ROOT/android"
./gradlew assembleDebug

echo "=== [4/4] 输出 APK ==="
mkdir -p "$PROJECT_ROOT/dist"
cp app/build/outputs/apk/debug/app-debug.apk \
   "$PROJECT_ROOT/dist/$OUTPUT_NAME"
ls -lh "$PROJECT_ROOT/dist/$OUTPUT_NAME"
echo ""
echo "构建完成: $PROJECT_ROOT/dist/$OUTPUT_NAME"
```

使用：
```bash
chmod +x build.sh
./build.sh
```

---

## 七、本地调试与验证

### 7.1 查看日志

手机连接 Mac 后：
```bash
adb logcat | grep -E "ARLink|arlink2|rust"
```

或在应用内点「复制日志」按钮，粘贴到文本编辑器查看。

### 7.2 本地集成测试（无需真机）

在 Mac 上启动无头测试服务器：
```bash
cd arlink2-android/arlink2
cargo run --bin test_server -- --home /tmp/arlink-test --port 8221
```

另开终端，用 Python 模拟电脑端连接：
```bash
cd arlink2-android
python3 test_client.py
```

验证：
- HTTP API 可访问：`curl http://127.0.0.1:8221/api/info`
- 设备登记成功：peers 列表出现 test-pc
- 消息接收成功：日志显示收到消息

### 7.3 关键日志关键词

启动成功时应看到：
```
ARLink Android: bootstrap 开始
iroh: 端点绑定成功, node_id=xxx
启动 HTTP API 服务 (端口 8221)
TCP 服务端监听 0.0.0.0:8120
mDNS 已注册服务 arlink-android-xxx (_arlink._tcp.local.)
HTTP 端口 8221 已就绪，加载 WebView
```

设备连接成功时应看到：
```
[handshake] 收到 Hello from=xxx
登记对端: node_id=xxx, device=mac, ip=192.168.1.x
手动连接对端成功: mac (192.168.1.x:8120)
```

---

## 八、已知坑点与解决方案

### 8.1 ndk-context 未初始化

**现象**：日志出现 `panic: android context was not initialized` 和 `Failed to read the system's DNS config`。

**原因**：Rust 核心运行在独立前台 Service 中，绕开了 Activity 生命周期，Tauri/uniFFI 的自动 JNI 上下文初始化没执行。

**影响**：仅 iroh 的 DNS 解析 fallback 到 Google DNS，**不影响 TCP/HTTP/mDNS 核心功能**。

**当前处理**：暂不调用 `initContext`（ndk-context 0.1.x 的 `initialize_android_context` 传入指针后会导致 iroh 绑定时 segfault 闪退）。后续研究正确初始化方式后再启用。

### 8.2 iroh 中继在国内不通

**现象**：日志显示 iroh 连接走 `https://usw1-1.relay.n0.iroh.link./`，8 秒超时后才回退 TCP。

**原因**：iroh 默认使用 Number 0 中继服务器，国内访问不通。

**解决方案**：Android 上使用 `presets::N0DisableRelay` 禁用中继，直接用 TCP 直连。`auto_reconnect` 和 `load_known_peers` 在 Android 上也跳过 iroh 用 TCP。

### 8.3 mDNS 浏览收不到响应

**现象**：安卓端注册了 mDNS 服务（电脑能看到安卓），但安卓浏览不到其他设备。

**原因**：Android 默认过滤多播流量以省电，必须获取 `MulticastLock`。

**解决方案**：`ArLinkService.onCreate()` 中调用 `wifiManager.createMulticastLock("arlink-mdns").acquire()`。已实现。

### 8.4 Rust 核心被意外停止

**现象**：日志出现 `收到外部关闭信号，正在排空`，服务刚启动就被杀。

**原因**：Rust 核心运行在 Activity 子线程中，Activity 销毁时 `onDestroy()` 调用 `stopArLink()`。

**解决方案**：Rust 核心移到 `ArLinkService` 前台服务，与 Activity 生命周期解耦。`onDestroy()` 不再停止服务。已实现。

### 8.5 handle_conn 收到 Hello 不登记对端

**现象**：电脑主动连安卓发 Hello → 安卓回 Ack → 电脑登记安卓 → 但安卓不登记电脑 → 安卓永远看不到设备。

**原因**：`peer.rs` 的 `handle_conn` 收到 `MsgType::Hello` 时只回 Ack，不调用 `upsert_peer_online`。

**解决方案**：在 Hello 分支中添加 `upsert_peer_online` 调用，从 `peer_addr` 设置真实 IP。已修复。

### 8.6 auto_reconnect 存活检测失败立即置离线

**现象**：设备偶尔消失，WebUI 只显示 `online=true` 的设备。

**原因**：auto_reconnect 每 15 秒用完整 TCP 握手做存活检测，电脑端偶发并发限制导致失败 → 立即 `mark_peer_offline` → WebUI 不显示。

**解决方案**：Android 上存活检测失败时不立即置离线，只记录日志；由 `prune_offline` 根据 `last_seen` 超时（100秒）兜底置离线。已修复。

### 8.7 serde 版本冲突

**现象**：编译报错 `serde_core` build script 失败。

**原因**：serde 1.0.229 拆分了 serde_core，有 build script bug。

**解决方案**：Cargo.toml 中 serde 用 `"1.0"`（不锁具体版本），让 cargo 自动选择兼容版本。

### 8.8 test_server 不能交叉编译到 Android

**现象**：`cargo ndk build` 时报 `if_addrs` crate 的 `freeifaddrs` 未定义。

**原因**：`test_server.rs` binary 依赖的某些 crate 不支持 Android。

**解决方案**：交叉编译时加 `--lib` 参数，只编译库，不编译 binary。

---

## 九、端口与协议

| 端口 | 协议 | 用途 |
|------|------|------|
| 8120 | TCP | 核心传输（消息 + 文件） |
| 8221 | HTTP | REST API + WebUI 静态文件 |
| 8222 | HTTP | MCP server（本地回环，AI 用） |
| 5353 | UDP | mDNS 服务发现 (`_arlink._tcp.local.`) |

**mDNS TXT 记录字段**：
- `api_port`: HTTP API 端口（8221）
- `tcp_port`: TCP 传输端口（8120）
- `node_id`: iroh 节点 ID
- `device`: 设备类型（android/mac/win）
- `pairing_code`: 配对码（如 AND-07d1）
- `token_hash`: BLAKE3(token)，用于鉴权
- `hostname`: 主机名

---

## 十、常见问题 FAQ

**Q: 编译时报 `NDK not found`？**
A: 确认 `ANDROID_NDK_HOME` 和 `NDK_HOME` 环境变量指向 `~/Library/Android/sdk/ndk/28.2.13676358`，且该目录下有 `toolchains/llvm/prebuilt/darwin-*/bin/aarch64-linux-android34-clang`。

**Q: Gradle 报 `SDK location not found`？**
A: 在 `android/local.properties` 中添加：`sdk.dir=/Users/你的用户名/Library/Android/sdk`

**Q: APK 安装后闪退？**
A: 用 `adb logcat | grep ARLink` 查看崩溃日志。最常见原因是 ndk-context 初始化导致的 segfault（见 8.1）。

**Q: 电脑能看到安卓，安卓看不到电脑？**
A: 检查 8.3（MulticastLock）和 8.5（handle_conn 登记对端）。确保用的是包含这些修复的最新代码。

**Q: 怎么只改 Kotlin 代码快速测试？**
A: Kotlin 代码改了不需要重新编译 Rust，直接 `./gradlew assembleDebug` 即可，约 30 秒。

**Q: 怎么只改 Rust 代码快速测试？**
A: 重新执行步骤 2-4（cargo ndk build + cp .so + gradlew assembleDebug），Rust 增量编译约 1-2 分钟。

**Q: Release 版怎么打？**
A: `./gradlew assembleRelease`，但需要配置签名密钥。调试阶段用 debug 版即可。

---

## 十一、参考资源

- [cargo-ndk GitHub](https://github.com/bbqsrc/cargo-ndk)
- [Android NDK r28c 文档](https://developer.android.com/ndk/downloads)
- [iroh 文档](https://iroh.computer/docs)
- [mdns-sd crate](https://docs.rs/mdns-sd)
- [LocalSend（参考项目，同类 P2P 传输）](https://github.com/localsend/localsend)

---

*文档结束。如有问题，查看应用内「复制日志」获取完整运行日志用于排查。*
