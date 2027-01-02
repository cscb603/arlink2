#!/usr/bin/env bash
# ============================================================================
#  ARLink Android 发布构建脚本（商业化分发用）
#  流程：cargo ndk 编 Rust .so  →  拷进 jniLibs  →  Gradle assembleRelease（自有稳定签名）
#
#  关键约定（不可破坏）：
#   - 签名 keystore 在仓库外 $HOME/.android/arlink-release.keystore，绝不进 git。
#   - 同一把钥匙用于所有版本，朋友才能覆盖安装升级；丢钥匙 = 老用户无法升级。
#   - NDK 锁 r28.2.13676358，保证 16KB 页对齐（Android 15 新机不闪退）。
#   - ABI 仅 arm64-v8a（现代手机全覆盖）；老 32 位机不兼容属预期。
#
#  用法：./build_release_apk.sh
# ============================================================================
set -euo pipefail

export JAVA_HOME="$(/usr/libexec/java_home -v 17)"
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
export NDK_HOME="$ANDROID_NDK_HOME"
# 载入 cargo（rustup 安装的 cargo 不在默认 PATH）
if [ -f "$HOME/.cargo/env" ]; then source "$HOME/.cargo/env"; fi

ROOT="$(cd "$(dirname "$0")" && pwd)"

# ── 签名环境变量（从仓库外安全文件读取，不写死在脚本/git）──
KS="$HOME/.android/arlink-release.keystore"
PW="$(cat "$HOME/.android/arlink-keystore-pass.txt" 2>/dev/null || true)"
export ARLINK_KEYSTORE_FILE="$KS"
export ARLINK_KEYSTORE_PASSWORD="$PW"
export ARLINK_KEY_ALIAS="arlink"
export ARLINK_KEY_PASSWORD="$PW"

if [ ! -f "$KS" ]; then
  echo "❌ 找不到 keystore: $KS（先运行一次 keystore 生成步骤）"
  exit 1
fi

echo "=== [1/4] cargo ndk 编译 libarlink2.so (arm64-v8a, release) ==="
cd "$ROOT/arlink2"
cargo ndk -t arm64-v8a --manifest-path Cargo.toml build --lib --release \
  --no-default-features --features "webui,snapshot,netprobe"

echo "=== [2/4] 拷贝 .so 到 jniLibs ==="
mkdir -p "$ROOT/android/app/src/main/jniLibs/arm64-v8a"
# 注意：cargo-ndk 输出在 workspace 根 target/（因 arlink2 是 workspace 成员），
# 必须用 $ROOT/target 绝对路径，不能用 cwd 相对 target/（cwd 在 arlink2 下无 target/）。
cp "$ROOT/target/aarch64-linux-android/release/libarlink2.so" \
   "$ROOT/android/app/src/main/jniLibs/arm64-v8a/libarlink2.so"
ls -lh "$ROOT/android/app/src/main/jniLibs/arm64-v8a/libarlink2.so"

echo "=== [3/4] Gradle assembleRelease（自有签名）==="
cd "$ROOT/android"
# 优先用系统已装 gradle（与 wrapper 要求的 8.5 一致），避免 wrapper 在线下载 gradle 分发超时。
export PATH="/Users/xtap/gradle-8.5/bin:$PATH"
GRADLE_BIN="$(command -v gradle || true)"
if [ -z "$GRADLE_BIN" ]; then GRADLE_BIN="./gradlew"; fi
echo "使用 gradle: ${GRADLE_BIN:-./gradlew}"
# clean 必做：native .so 未变时 Gradle 会 UP-TO-DATE 直接打进旧 .so（实证坑）
# 同时清空宿主注入的 HTTP_PROXY，避免 Java HTTP 客户端下载 Maven 工件拿 502
env -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy -u ALL_PROXY -u all_proxy \
  "${GRADLE_BIN:-./gradlew}" clean assembleRelease

echo "=== [4/4] 16KB 重排 + 重签 + 校验 + 产出 ==="
APK="$ROOT/android/app/build/outputs/apk/release/app-release.apk"
ALIGNED="$ROOT/android/app/build/outputs/apk/release/app-release-16k.apk"
# 16KB 页对齐（Android 15 / 16KB 页新机硬性要求，否则闪退或拒绝安装）。
# 关键顺序：zipalign 必须在签名之前，所以先对未签名的 app-release.apk 重排，再重新签名。
"$ANDROID_HOME/build-tools/34.0.0/zipalign" -p 16384 "$APK" "$ALIGNED"
"$ANDROID_HOME/build-tools/34.0.0/apksigner" sign \
  --ks "$KS" --ks-key-alias arlink \
  --ks-pass "pass:$PW" --key-pass "pass:$PW" "$ALIGNED"
echo "--- 最终校验 ---"
"$ANDROID_HOME/build-tools/34.0.0/zipalign" -c -p 16384 "$ALIGNED" \
  && echo "✅ 16KB 页对齐 PASS" || { echo "❌ 16KB 对齐失败"; exit 1; }
"$ANDROID_HOME/build-tools/34.0.0/apksigner" verify --print-certs "$ALIGNED" \
  || { echo "❌ 签名校验失败"; exit 1; }
mkdir -p "$ROOT/dist"
# 版本号统一从 arlink2/Cargo.toml 读取，避免发版时忘了改文件名导致版本错标
VERSION="$(grep -m1 '^version' "$ROOT/arlink2/Cargo.toml" | sed -E 's/.*"(.*)".*/\1/')"
[ -n "$VERSION" ] || { echo "❌ 无法从 arlink2/Cargo.toml 解析版本号"; exit 1; }
OUT="$ROOT/dist/ARLink-Android-v${VERSION}-release.apk"
cp "$ALIGNED" "$OUT"
ls -lh "$OUT"
echo "✅ 发布包完成（可分发）: $OUT"
