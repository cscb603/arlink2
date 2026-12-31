#!/usr/bin/env bash
# ============================================================================
#  ARLink v2.2 — macOS 一键构建脚本
#  在 Mac 上运行：同时产出 ① 原生 .app  ② 交叉编译的 Windows .exe
#
#  设计要点（已验证源码跨平台）：
#   - WebUI(index.html) 与窗口图标均编译期内嵌(include_str!/include_bytes!)，
#     所以 .app 不需要带任何资源文件，二进制自包含。
#   - build.rs 已用 `if target.contains("windows")` 守卫 winresource，
#     原生 Mac 构建不会碰 Windows 图标注入，不会翻车。
#   - Cargo.toml 已声明 cfg(macos) 专属依赖(objc2)，Mac 是一等公民。
#
#  用法：
#    ./mac-build.sh            # 默认：.app + Windows exe 都做
#    ./mac-build.sh app        # 只做原生 .app
#    ./mac-build.sh win        # 只交叉编译 Windows exe
#    ./mac-build.sh check      # 只检查环境(rustc/xcode)，不构建
# ============================================================================
set -euo pipefail

MODE="${1:-all}"
APP_NAME="ARLink"
BUNDLE_ID="com.startap.arlink"
VERSION="2.2.0"
MIN_MACOS="11.0"   # Big Sur，覆盖 Intel/Apple Silicon

# ---- 目录定位（脚本放在 arlink2 仓库根目录，即含 arlink2/ 与 libs/ 的那层）----
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

echo "==> 工作目录: $SCRIPT_DIR"

# ---------------------------------------------------------------------------
# 0. 环境检查
# ---------------------------------------------------------------------------
check_env() {
  echo "==> [1/5] 检查工具链"
  if ! command -v cargo >/dev/null 2>&1; then
    echo "❌ 没装 Rust。先装：curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
    exit 1
  fi
  local rustc_ver
  rustc_ver="$(rustc --version | awk '{print $2}')"
  echo "    rustc $rustc_ver"
  # 要求 >= 1.85（edition 2024 硬性要求）
  if [ "$(printf '%s\n' 1.85 "$rustc_ver" | sort -V | head -n1)" != "1.85" ]; then
    echo "❌ rustc 需 >= 1.85，当前 $rustc_ver。升级：rustup update stable"
    exit 1
  fi
  if ! command -v clang >/dev/null 2>&1 && ! xcode-select -p >/dev/null 2>&1; then
    echo "❌ 需要 Xcode Command Line Tools（wry 的 WebView 走系统 WebKit）。安装：xcode-select --install"
    exit 1
  fi
  echo "    ✅ 环境 OK"
}

# ---------------------------------------------------------------------------
# 1. 原生构建（Mac 二进制）
# ---------------------------------------------------------------------------
build_native() {
  echo "==> [2/5] cargo build --release (原生 macOS)"
  cargo build --release
  echo "    ✅ 二进制: target/release/arlink2"
}

# ---------------------------------------------------------------------------
# 2. 打包成 .app（手动 wrapper，零外部依赖，必成功）
#    wry/tao 应用必须位于 .app bundle 内 WKWebView 才能正常创建，
#    所以这一步是“能双击运行”的关键，不是可选项。
# ---------------------------------------------------------------------------
bundle_app() {
  echo "==> [3/5] 打包 $APP_NAME.app"
  local APP="$APP_NAME.app"
  rm -rf "$APP"
  mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

  cp "target/release/arlink2" "$APP/Contents/MacOS/$APP_NAME"
  chmod +x "$APP/Contents/MacOS/$APP_NAME"

  # 可选 Dock 图标：若有 .icns 则带上（没有也能跑，只是默认图标）
  if [ -f "assets/arlink2.icns" ]; then
    cp "assets/arlink2.icns" "$APP/Contents/Resources/AppIcon.icns"
  fi

  cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>            <string>$APP_NAME</string>
  <key>CFBundleDisplayName</key>     <string>$APP_NAME</string>
  <key>CFBundleIdentifier</key>      <string>$BUNDLE_ID</string>
  <key>CFBundleVersion</key>         <string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleExecutable</key>      <string>$APP_NAME</string>
  <key>CFBundlePackageType</key>     <string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>NSPrincipalClass</key>        <string>NSApplication</string>
  <key>NSHighResolutionCapable</key> <true/>
  <key>LSMinimumSystemVersion</key>  <string>$MIN_MACOS</string>
  <key>CFBundleIconFile</key>        <string>AppIcon</string>
</dict>
</plist>
PLIST

  echo "    ✅ $APP_NAME.app 已生成（可直接拖进 Applications 或双击运行）"
}

# ---------------------------------------------------------------------------
# 3. 交叉编译 Windows .exe（cargo xwin，从 Mac 出 Windows 包）
#    build.rs 会在 windows target 下自动注入 assets/arlink2.ico 图标。
# ---------------------------------------------------------------------------
build_win() {
  echo "==> [4/5] 交叉编译 Windows .exe (cargo xwin)"
  if ! cargo xwin --version >/dev/null 2>&1; then
    echo "    cargo-xwin 未安装，正在安装（一次性）…"
    cargo install cargo-xwin
  fi
  # x86_64 兼容性最广；如需 arm64 把下行 target 换成 aarch64-pc-windows-msvc
  cargo xwin build --target x86_64-pc-windows-msvc --release
  local EXE="target/x86_64-pc-windows-msvc/release/arlink2.exe"
  if [ -f "$EXE" ]; then
    echo "    ✅ Windows exe: $EXE"
  else
    echo "    ❌ 未找到 $EXE，交叉编译失败，请检查网络（首次需下载 MSVC SDK）"
    exit 1
  fi
}

# ---------------------------------------------------------------------------
# 4. 汇总
# ---------------------------------------------------------------------------
summary() {
  echo "==> [5/5] 完成"
  echo "-----------------------------------------------------"
  echo "  Mac 应用 : $APP_NAME.app"
  [ -f "target/x86_64-pc-windows-msvc/release/arlink2.exe" ] && \
    echo "  Win 程序 : target/x86_64-pc-windows-msvc/release/arlink2.exe"
  echo "  版本     : $VERSION"
  echo "-----------------------------------------------------"
  echo "提示：自动更新端点默认关闭，需在 update.toml 或环境变量里配置"
  echo "      latest.json 地址才会真正联网拉新版本。"
}

# ---- 入口 ----
check_env
case "$MODE" in
  check) echo "✅ 环境检查完成，未构建。"; exit 0 ;;
  app)   build_native; bundle_app; summary ;;
  win)   build_win; summary ;;
  all|*) build_native; bundle_app; build_win; summary ;;
esac
