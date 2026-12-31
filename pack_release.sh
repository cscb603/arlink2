#!/usr/bin/env bash
# ARLink v2.2.1 发布打包脚本（Mac = .app + Win = .exe + 小白说明）
# 用法：./pack_release.sh          # 同时打 Mac + Win 两个 zip
#       ./pack_release.sh mac
#       ./pack_release.sh win
# 铁律：中文文件名用 Python zipfile（禁用 ditto/zip），ad-hoc 签名 Mac .app。
set -euo pipefail

MODE="${1:-all}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"

VERSION="2.2.2"
DIST="$ROOT/../ARLink-dist-${VERSION}"
mkdir -p "$DIST"

PY="/Users/xtap/.workbuddy/binaries/python/envs/default/bin/python3"

# ---------- Mac .app ----------
pack_mac() {
  echo "==> 打包 Mac .app"
  local APP="ARLink.app"
  rm -rf "$DIST/$APP"
  mkdir -p "$DIST/$APP/Contents/MacOS" "$DIST/$APP/Contents/Resources"

  cp "target/release/arlink2" "$DIST/$APP/Contents/MacOS/ARLink"
  chmod +x "$DIST/$APP/Contents/MacOS/ARLink"
  cp "arlink2/assets/arlink2.icns" "$DIST/$APP/Contents/Resources/AppIcon.icns"

  # Info.plist
  cat > "$DIST/$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>            <string>ARLink</string>
  <key>CFBundleDisplayName</key>     <string>ARLink</string>
  <key>CFBundleIdentifier</key>      <string>com.startap.arlink</string>
  <key>CFBundleVersion</key>         <string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleExecutable</key>      <string>ARLink</string>
  <key>CFBundlePackageType</key>     <string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>NSPrincipalClass</key>        <string>NSApplication</string>
  <key>NSHighResolutionCapable</key> <true/>
  <key>LSMinimumSystemVersion</key>  <string>11.0</string>
  <key>CFBundleIconFile</key>        <string>AppIcon</string>
</dict>
</plist>
PLIST

  # ad-hoc 签名（Mac 免费分发必需）
  codesign --force --deep --sign - "$DIST/$APP" 2>/dev/null || echo "  ⚠️ ad-hoc 签名跳过"

  # 拷贝小白说明
  cp "ARLINK-Windows-使用说明.txt" "$DIST/首次打开必看-ARLink-Mac.txt" 2>/dev/null || true

  # Python zipfile 打包（根为 ARLink.app/ + 说明 txt 并列，防中文乱码）
  ( cd "$DIST" && "$PY" - "$APP" "首次打开必看-ARLink-Mac.txt" "ARLink-${VERSION}-mac.zip" <<'EOF'
import os, sys, zipfile
app, txt, out = sys.argv[1], sys.argv[2], sys.argv[3]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as zf:
    # 先写说明 txt（顶层文件）
    if os.path.exists(txt):
        zf.write(txt, os.path.basename(txt))
    # 再写 app 目录（根为 ARLink.app/，不含外层父目录）
    for root, _, files in os.walk(app):
        for f in files:
            p = os.path.join(root, f)
            zf.write(p, os.path.relpath(p, os.path.dirname(app)))
print("  ✅", out)
EOF
)
}

# ---------- Windows .exe ----------
pack_win() {
  echo "==> 打包 Windows exe"
  local EXE="target/x86_64-pc-windows-msvc/release/arlink2.exe"
  [ -f "$EXE" ] || { echo "  ❌ 未找到 $EXE，先跑 cargo xwin build"; exit 1; }
  local W="$DIST/ARLink-Win-${VERSION}"
  rm -rf "$W"
  mkdir -p "$W"
  cp "$EXE" "$W/arlink2.exe"
  cp "ARLINK-Windows-使用说明.txt" "$W/首次打开必看-ARLink.txt"
  # 文档类
  cp "编译说明.txt" "$W/" 2>/dev/null || true
  echo "  ✅ $W 就绪"
}

# ---------- Mac exe（裸二进制，可选）----------
pack_mac_exe() {
  echo "==> 打包 Mac 裸二进制（CLI 用）"
  local BIN="target/release/arlink2"
  [ -f "$BIN" ] || return 0
  local B="$DIST/ARLink-mac-cli-${VERSION}"
  rm -rf "$B"; mkdir -p "$B"
  cp "$BIN" "$B/arlink2"
  chmod +x "$B/arlink2"
  echo "  ✅ $B 就绪"
}

case "$MODE" in
  mac)  pack_mac ;;
  win)  pack_win ;;
  all)  pack_mac; pack_win; pack_mac_exe ;;
  *)    echo "用法: $0 [all|mac|win]"; exit 1 ;;
esac

echo "==> 完成，产物目录: $DIST"
