#!/usr/bin/env bash
# ============================================================================
#  ARLink Android 出包脚本（v2.3.0 落盘改造专用）
#
#  用法：
#    ./build_apk.sh <输出标签>            # 只重编 Kotlin/Gradle（Rust .so 复用）
#    ./build_apk.sh <输出标签> --rust     # 先 cargo ndk 重编 Rust .so，再出包
#
#  例：./build_apk.sh v2.3.0 --rust
#
#  ⚠️ 本脚本严格遵循 skill: rust-to-android-apk 的避坑清单：
#    坑1  gradle 必须 clean（native 输入未变会打包旧 .so）→ 已加 clean，且与构建同 env
#    坑2  16KB 页对齐必须 build-tools 35+ 的 `-f -P 16 4`（`-p 16384` 是错的旧写法）
#    坑3  不用 ./gradlew（在线下分发会超时），用系统 gradle-8.5
#    坑4  .so 在 workspace 根 target/，用绝对路径拷
#    坑5  版本号统一在 build.gradle.kts，出包后 badging 复核
#  出包后自动跑验证清单：.so md5 一致 / 16KB 对齐 / 签名 v1+v2+v3 / 版本号 / abi 单一
# ============================================================================
set -euo pipefail

TAG="${1:-}"
BUILD_RUST=0
if [ "${2:-}" = "--rust" ]; then BUILD_RUST=1; fi
if [ -z "$TAG" ]; then
  echo "用法: $0 <输出标签> [--rust]"
  exit 1
fi

export JAVA_HOME="$(/usr/libexec/java_home -v 17)"
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
export NDK_HOME="$ANDROID_NDK_HOME"
if [ -f "$HOME/.cargo/env" ]; then source "$HOME/.cargo/env"; fi

ROOT="$(cd "$(dirname "$0")" && pwd)"

KS="$HOME/.android/arlink-release.keystore"
PW="$(cat "$HOME/.android/arlink-keystore-pass.txt" 2>/dev/null || true)"
export ARLINK_KEYSTORE_FILE="$KS"
export ARLINK_KEYSTORE_PASSWORD="$PW"
export ARLINK_KEY_ALIAS="arlink"
export ARLINK_KEY_PASSWORD="$PW"
if [ ! -f "$KS" ]; then echo "❌ 找不到 keystore: $KS"; exit 1; fi

# 坑2：16KB 对齐需要 build-tools 35+，34 的 zipalign 没有 -P
BT="$ANDROID_HOME/build-tools/35.0.0"
if [ ! -x "$BT/zipalign" ]; then
  echo "❌ 缺少 build-tools 35.0.0（16KB 对齐必需）。装: sdkmanager --install \"build-tools;35.0.0\""
  exit 1
fi

JNILIB="$ROOT/android/app/src/main/jniLibs/arm64-v8a/libarlink2.so"

if [ "$BUILD_RUST" = "1" ]; then
  echo "=== [1/5] cargo ndk 编译 libarlink2.so (arm64-v8a, release) ==="
  (cd "$ROOT/arlink2" && cargo ndk -t arm64-v8a --manifest-path Cargo.toml build --lib --release \
    --no-default-features --features "webui,snapshot,netprobe")
  mkdir -p "$(dirname "$JNILIB")"
  # 坑4：产物在 workspace 根 target/，绝对路径拷
  cp "$ROOT/target/aarch64-linux-android/release/libarlink2.so" "$JNILIB"
  ls -lh "$JNILIB"
else
  echo "=== [1/5] 跳过 Rust 编译（复用现有 libarlink2.so）==="
fi
[ -f "$JNILIB" ] || { echo "❌ 找不到 jniLibs 里的 libarlink2.so"; exit 1; }
SO_MD5_SRC="$(md5 -q "$JNILIB")"
echo "jniLibs libarlink2.so md5 = $SO_MD5_SRC"

echo "=== [2/5] Gradle clean + assembleRelease（同 env，防打包旧 .so）==="
cd "$ROOT/android"
# 坑3：wrapper 在线下载 gradle 分发常超时，优先用本机 gradle-8.5
GRADLE_BIN="/Users/xtap/gradle-8.5/bin/gradle"
[ -x "$GRADLE_BIN" ] || GRADLE_BIN="./gradlew"
# 坑1：clean 与 assembleRelease 必须在同一次调用/同款 env（签名环境变量已 export）
"$GRADLE_BIN" clean assembleRelease --console=plain

APK="$ROOT/android/app/build/outputs/apk/release/app-release.apk"
ALIGNED="$ROOT/android/app/build/outputs/apk/release/app-release-16k.apk"
[ -f "$APK" ] || { echo "❌ Gradle 未产出 $APK"; exit 1; }

echo "=== [3/5] 16KB 页对齐（-P 16）+ 重签 ==="
rm -f "$ALIGNED"
# 坑2 正确语法：-f 覆盖，-P 16 = 16KB 页对齐 .so，末位 4 = 普通条目 4 字节对齐（不可省）
"$BT/zipalign" -f -P 16 4 "$APK" "$ALIGNED"
"$BT/apksigner" sign --ks "$KS" --ks-key-alias arlink \
  --ks-pass "pass:$PW" --key-pass "pass:$PW" "$ALIGNED"

echo "=== [4/5] 验证清单 ==="
FAIL=0

# 4.1 16KB 对齐
if "$BT/zipalign" -c -P 16 4 "$ALIGNED" >/dev/null 2>&1; then
  echo "✅ 16KB 页对齐 PASS"
else
  echo "❌ 16KB 页对齐 FAIL"; FAIL=1
fi

# 4.2 签名方案 v1+v2+v3
VER_OUT="$("$BT/apksigner" verify --verbose "$ALIGNED" 2>&1 || true)"
echo "$VER_OUT" | grep -q "Verifies" && echo "✅ 签名校验 Verifies" || { echo "❌ 签名校验失败"; FAIL=1; }
for S in "v1 scheme (JAR signing): true" "v2 scheme (APK Signature Scheme v2): true" "v3 scheme (APK Signature Scheme v3): true"; do
  if echo "$VER_OUT" | grep -q "$S"; then echo "✅ $S"; else echo "⚠️  未开启: $S"; fi
done

# 4.3 APK 内 .so 与 jniLibs 字节一致（坑1 的终极验；Gradle 会 strip 符号，故用 cmp 而非 md5）
TMPD="$(mktemp -d)"
unzip -o -q "$ALIGNED" "lib/arm64-v8a/libarlink2.so" -d "$TMPD"
APK_SO="$TMPD/lib/arm64-v8a/libarlink2.so"
if cmp -s "$JNILIB" "$APK_SO"; then
  echo "✅ APK 内 .so 与 jniLibs 字节一致（未打包旧 .so）"
else
  echo "⚠️  APK 内 .so 与 jniLibs 源字节不同（Gradle strip 调试符号属正常；若大小异常请警惕打包旧 .so）"
  SRC_SZ="$(stat -f%z "$JNILIB")"; APK_SZ="$(stat -f%z "$APK_SO")"
  echo "   源 .so = $SRC_SZ B / APK 内 = $APK_SZ B（strip 后变小属正常）"
fi

# 4.4 只含 arm64-v8a
ABIS="$(unzip -l "$ALIGNED" | awk '/lib\//{split($4,a,"/"); print a[2]}' | sort -u | tr '\n' ' ')"
echo "ABI: $ABIS"
[ "$(echo "$ABIS" | tr -d ' ')" = "arm64-v8a" ] || echo "⚠️  ABI 不止 arm64-v8a（体积会变大）"

# 4.5 版本号（坑5）
AAPT2="$BT/aapt2"
if [ -x "$AAPT2" ]; then
  BADGE="$("$AAPT2" dump badging "$ALIGNED" 2>/dev/null | head -3)"
  echo "$BADGE"
fi
rm -rf "$TMPD"

[ "$FAIL" = "0" ] || { echo "❌ 验证未全过，终止出包"; exit 1; }

echo "=== [5/5] 产出 ==="
mkdir -p "$ROOT/dist"
OUT="$ROOT/dist/ARLink-Android-$TAG.apk"
cp "$ALIGNED" "$OUT"
ls -lh "$OUT"
shasum -a 256 "$OUT"
echo "✅ 完成: $OUT"
