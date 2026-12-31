#!/bin/bash
# ARLink Android 编译环境一键安装脚本（macOS）
# 用法：chmod +x setup-mac.sh && ./setup-mac.sh
# 全部使用国内镜像，避免 Google/Crates 官方源下载慢或超时

set -e

# ===== 配置 =====
export JAVA_HOME="$HOME/Library/Java/JavaVirtualMachines/temurin-17.jdk/Contents/Home"
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/26.3.11579264"
export NDK_HOME="$ANDROID_NDK_HOME"
export GRADLE_HOME="$HOME/gradle-8.5"

# 国内镜像
HOMEBREW_MIRROR="https://mirrors.tuna.tsinghua.edu.cn/git/homebrew/brew.git"
ANDROID_CMDTOOLS_URL="https://dl.google.com/android/repository/commandlinetools-mac-11076708_latest.zip"
# NDK 用 Google 官方（国内镜像暂无 NDK），但支持断点续传
NDK_URL="https://dl.google.com/android/repository/android-ndk-r26d-darwin.dmg"
GRADLE_URL="https://mirrors.cloud.tencent.com/gradle/gradle-8.5-bin.zip"
RUSTUP_MIRROR="https://rsproxy.cn"

echo "============================================"
echo " ARLink Android 编译环境安装（macOS）"
echo "============================================"
echo ""

# ===== 1. Homebrew =====
if ! command -v brew &> /dev/null; then
    echo "[1/6] 安装 Homebrew..."
    /bin/bash -c "$(curl -fsSL https://gitee.com/ineo6/homebrew-install/raw/master/install.sh)"
else
    echo "[1/6] Homebrew 已安装，跳过"
fi

# ===== 2. JDK 17 =====
if [ -x "$JAVA_HOME/bin/java" ]; then
    echo "[2/6] JDK 17 已安装: $($JAVA_HOME/bin/java -version 2>&1 | head -1)"
else
    echo "[2/6] 安装 JDK 17 (Temurin)..."
    brew install --cask temurin@17
    # 验证
    if [ -x "$JAVA_HOME/bin/java" ]; then
        echo "JDK 17 安装成功: $($JAVA_HOME/bin/java -version 2>&1 | head -1)"
    else
        echo "警告: JDK 路径不对，请手动确认 /usr/libexec/java_home -v 17"
        export JAVA_HOME="$(/usr/libexec/java_home -v 17)"
    fi
fi

# ===== 3. Android SDK =====
mkdir -p "$ANDROID_HOME/cmdline-tools"
if [ -x "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" ]; then
    echo "[3/6] Android cmdline-tools 已安装"
else
    echo "[3/6] 下载 Android cmdline-tools..."
    cd /tmp
    curl -fSL --retry 3 -o cmdtools.zip "$ANDROID_CMDTOOLS_URL"
    unzip -q cmdtools.zip -d "$ANDROID_HOME/cmdline-tools"
    mv "$ANDROID_HOME/cmdline-tools/cmdline-tools" "$ANDROID_HOME/cmdline-tools/latest"
    rm -f cmdtools.zip
    echo "cmdline-tools 安装完成"
fi

export PATH="$ANDROID_HOME/cmdline-tools/latest/bin:$PATH"

echo "    安装 SDK platform-34 + build-tools-34.0.0..."
yes | sdkmanager --licenses > /dev/null 2>&1 || true
sdkmanager "platforms;android-34" "build-tools;34.0.0" "platform-tools"

# ===== 4. Android NDK r26d =====
if [ -x "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/darwin-x86_64/bin/aarch64-linux-android34-clang" ] || \
   [ -x "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/darwin-arm64/bin/aarch64-linux-android34-clang" ]; then
    echo "[4/6] Android NDK r26d 已安装"
else
    echo "[4/6] 下载 Android NDK r26d (约 1.5GB，支持断点续传)..."
    cd /tmp
    # 用 curl -C - 断点续传
    curl -fSL -C - --retry 5 --retry-delay 10 -o ndk.dmg "$NDK_URL"
    echo "    挂载 NDK dmg..."
    hdiutil attach ndk.dmg -quiet
    NDK_VOLUME=$(ls /Volumes | grep -i "ndk" | head -1)
    mkdir -p "$ANDROID_HOME/ndk"
    # 从 dmg 中复制 NDK
    cp -R "/Volumes/$NDK_VOLUME/AndroidNDK*.app/Contents/NDK" "$ANDROID_HOME/ndk/26.3.11579264" 2>/dev/null || \
    cp -R "/Volumes/$NDK_VOLUME"/* "$ANDROID_HOME/ndk/26.3.11579264" 2>/dev/null || true
    hdiutil detach "/Volumes/$NDK_VOLUME" -quiet
    rm -f ndk.dmg
    # 验证
    if ls "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/"*/bin/aarch64-linux-android34-clang &>/dev/null; then
        echo "NDK r26d 安装成功"
    else
        echo "警告: NDK 安装可能不完整，请手动检查"
    fi
fi

# ===== 5. Gradle 8.5 =====
if [ -x "$GRADLE_HOME/bin/gradle" ]; then
    echo "[5/6] Gradle 8.5 已安装"
else
    echo "[5/6] 下载 Gradle 8.5 (腾讯云镜像)..."
    cd /tmp
    curl -fSL --retry 3 -o gradle.zip "$GRADLE_URL"
    unzip -q gradle.zip -d "$HOME"
    rm -f gradle.zip
    echo "Gradle 8.5 安装成功: $($GRADLE_HOME/bin/gradle --version 2>&1 | head -2)"
fi

# ===== 6. Rust + cargo-ndk =====
if command -v cargo &> /dev/null; then
    echo "[6/6] Rust 已安装: $(rustc --version)"
else
    echo "[6/6] 安装 Rust (rsproxy 国内镜像)..."
    export RUSTUP_DIST_SERVER="$RUSTUP_MIRROR"
    export RUSTUP_UPDATE_ROOT="$RUSTUP_MIRROR/rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    source "$HOME/.cargo/env"
fi

source "$HOME/.cargo/env"

# 配置 crates.io 国内镜像
mkdir -p "$HOME/.cargo"
cat > "$HOME/.cargo/config.toml" << 'EOF'
[source.crates-io]
replace-with = 'rsproxy-sparse'

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[registries.rsproxy]
index = "https://rsproxy.cn/crates.io-index"

[net]
git-fetch-with-cli = true
EOF

echo "    添加 Android 交叉编译目标..."
rustup target add aarch64-linux-android

echo "    安装 cargo-ndk..."
cargo install cargo-ndk --version 4.1.2

# ===== 写入环境变量 =====
echo ""
echo "============================================"
echo " 安装完成！写入环境变量到 ~/.zshrc"
echo "============================================"

ENV_BLOCK='
# ===== ARLink Android 编译环境 =====
export JAVA_HOME="$HOME/Library/Java/JavaVirtualMachines/temurin-17.jdk/Contents/Home"
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/26.3.11579264"
export NDK_HOME="$ANDROID_NDK_HOME"
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$HOME/gradle-8.5/bin:$HOME/.cargo/bin:$PATH"
source "$HOME/.cargo/env" 2>/dev/null || true
# ===== END ARLink ====='

if ! grep -q "ARLink Android 编译环境" ~/.zshrc 2>/dev/null; then
    echo "$ENV_BLOCK" >> ~/.zshrc
    echo "已写入 ~/.zshrc"
else
    echo "~/.zshrc 已包含环境变量，跳过"
fi

# ===== 验证 =====
echo ""
echo "============================================"
echo " 验证安装"
echo "============================================"
source ~/.zshrc 2>/dev/null || true

echo "JDK:     $(java -version 2>&1 | head -1)"
echo "SDK:     $(ls $ANDROID_HOME/platforms/ 2>/dev/null | tr '\n' ' ')"
echo "Build:   $(ls $ANDROID_HOME/build-tools/ 2>/dev/null | tr '\n' ' ')"
echo "NDK:     $(ls $ANDROID_HOME/ndk/ 2>/dev/null | tr '\n' ' ')"
echo "Gradle:  $(gradle --version 2>&1 | grep Gradle | head -1)"
echo "Rust:    $(rustc --version)"
echo "cargo-ndk: $(cargo ndk --version 2>&1 | head -1)"
echo "Target:  $(rustup target list --installed | grep android)"

echo ""
echo "============================================"
echo " 全部完成！"
echo " 编译命令："
echo "   cd arlink2-android"
echo "   cargo ndk -t arm64-v8a --manifest-path arlink2/Cargo.toml build --lib --release --no-default-features --features \"webui,snapshot,netprobe\""
echo "   cp target/aarch64-linux-android/release/libarlink2.so android/app/src/main/jniLibs/arm64-v8a/"
echo "   cd android && ./gradlew assembleDebug"
echo "============================================"
