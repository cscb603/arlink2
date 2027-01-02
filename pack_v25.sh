#!/bin/sh
# ARLink2 v2.5 桌面发布打包（真源树唯一入口）
#
# 用法：
#   ./pack_v25.sh mac        # 只打 Mac 包（需先 cargo build --release）
#   ./pack_v25.sh win        # 只打 Win 包（需先 cargo xwin build ...）
#   ./pack_v25.sh all
#   VER=2.5.0 ./pack_v25.sh all
#
# 铁律：
#   - 二进制在 workspace 根 target/，不是 arlink2/target/
#   - 打包一律用 Python zipfile（禁用 ditto / zip），否则中文文件名乱码 + ._ AppleDouble
#   - Mac .app 必须 ad-hoc 签名（带 entitlements），覆盖二进制后必须重签
#   - Windows 交叉编译必须带 --target，且清空 RUSTC_WRAPPER / SDKROOT
set -e
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

VER="${VER:-2.5.0}"
DIST="$ROOT/dist"
STAGE="$ROOT/release-assets"
# 图标：严格沿用上代 v2.3.2 已验证 icns（sha256 0d3411...），与 Info.plist 的 CFBundleIconFile=arlink 对应
ICNS="$STAGE/arlink.icns"
README="$STAGE/首次打开必看-ARLink.txt"
PY="/Users/xtap/.workbuddy/binaries/python/versions/3.13.12/bin/python3"
[ -x "$PY" ] || PY="/opt/homebrew/bin/python3"

MODE="${1:-all}"

# ─────────────────────────── Mac ───────────────────────────
pack_mac() {
  BIN="$ROOT/target/release/arlink2"
  if [ ! -f "$BIN" ]; then
    echo "❌ 找不到 $BIN，请先 cargo build --release"
    return 1
  fi
  echo "==> [Mac] 构建 ARLink.app ..."
  rm -rf "$DIST/ARLink.app"
  mkdir -p "$DIST/ARLink.app/Contents/MacOS" "$DIST/ARLink.app/Contents/Resources"

  cp "$BIN" "$DIST/ARLink.app/Contents/MacOS/arlink"
  chmod +x "$DIST/ARLink.app/Contents/MacOS/arlink"
  cp "$ICNS" "$DIST/ARLink.app/Contents/Resources/arlink.icns"

  # Info.plist 版本号跟随 VER（兼容 2.3.1 / 2.3.2 模板）
  sed -E "s|<string>2\.3\.[0-9]+</string>|<string>$VER</string>|g; s|ARLink v2\.3\.[0-9]+|ARLink v$VER|g" \
    "$STAGE/Info.plist" > "$DIST/ARLink.app/Contents/Info.plist"

  cp "$README" "$DIST/ARLink.app/Contents/Resources/"

  echo "==> [Mac] 权限 + 清扩展属性 + ad-hoc 签名（与上代 v2.3.2 基准完全一致）..."
  # 铁律：chmod 755 与 xattr -cr 必须在 codesign 之前，否则破坏 seal
  chmod -R 755 "$DIST/ARLink.app"
  find "$DIST/ARLink.app" -name '._*' -delete
  xattr -cr "$DIST/ARLink.app"
  codesign --force --deep --sign - \
    --entitlements "$STAGE/entitlements.plist" \
    "$DIST/ARLink.app"
  codesign --verify --deep --strict "$DIST/ARLink.app"
  codesign -d --entitlements - "$DIST/ARLink.app" 2>/dev/null | grep -q 'network.client' || {
    echo "❌ entitlements 缺失 network.client"; return 1
  }

  echo "==> [Mac] 打包 zip（Python zipfile，UTF-8 安全，zip 根放说明文件）..."
  rm -f "$DIST/ARLink2-v${VER}-Mac.zip"
  "$PY" - "$DIST" "$VER" "$README" <<'PYEOF'
import os, sys, zipfile
dist, ver, readme = sys.argv[1], sys.argv[2], sys.argv[3]
app, out = f"{dist}/ARLink.app", f"{dist}/ARLink2-v{ver}-Mac.zip"
n = 0
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for root, dirs, files in os.walk(app):
        dirs[:] = [d for d in dirs if not d.startswith(".")]
        for f in files:
            if f.startswith("._") or f == ".DS_Store":
                continue
            p = os.path.join(root, f)
            z.write(p, os.path.relpath(p, dist))
            n += 1
    z.write(readme, os.path.basename(readme))   # 外带说明放 zip 根
    n += 1
print(f"    ✓ {out}  ({n} 个文件, {os.path.getsize(out)/1048576:.1f} MB)")
PYEOF
  # 用 macOS 原生 unzip 验证权限与中文文件名 UTF-8 标志（Python extractall 不还原执行位）
  VDIR="$DIST/.verify-mac"
  rm -rf "$VDIR" && mkdir -p "$VDIR"
  /usr/bin/unzip -q "$DIST/ARLink2-v${VER}-Mac.zip" -d "$VDIR"
  test -x "$VDIR/ARLink.app/Contents/MacOS/arlink" || { echo "❌ 二进制执行位丢失"; return 1; }
  codesign --verify --deep --strict "$VDIR/ARLink.app" || { echo "❌ 解压后签名失效"; return 1; }
  test -z "$(find "$VDIR" -name '._*')" || { echo "❌ 混入 AppleDouble"; return 1; }
  "$PY" -c "
import sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
for i in z.infolist():
    if any(ord(c) > 127 for c in i.filename):
        assert i.flag_bits & 0x800, 'UTF-8 flag missing: ' + i.filename
print('    ✓ 解压权限/签名/UTF-8 标志全部通过')
" "$DIST/ARLink2-v${VER}-Mac.zip"
  rm -rf "$VDIR"
}

# ─────────────────────────── Windows ───────────────────────────
pack_win() {
  EXE="$ROOT/target/x86_64-pc-windows-msvc/release/arlink2.exe"
  # 上游 xwin SDK 缺 x86_64 headers 时的标准兜底：mingw-w64 + gnu target
  if [ ! -f "$EXE" ] && [ -f "$ROOT/target/x86_64-pc-windows-gnu/release/arlink2.exe" ]; then
    EXE="$ROOT/target/x86_64-pc-windows-gnu/release/arlink2.exe"
    echo "==> [Win] 使用 mingw-w64 (gnu) 交叉编译产物"
  fi
  if [ ! -f "$EXE" ]; then
    echo "❌ 找不到 $EXE，请先运行："
    echo "   RUSTC_WRAPPER= SDKROOT= cargo xwin build --release --target x86_64-pc-windows-msvc"
    echo "   或兜底：RUSTC_WRAPPER= SDKROOT= cargo build --release --target x86_64-pc-windows-gnu"
    return 1
  fi
  echo "==> [Win] 打包 zip ..."
  rm -rf "$DIST/win-stage"
  mkdir -p "$DIST/win-stage"
  cp "$EXE" "$DIST/win-stage/ARLink.exe"
  # 官方 webview2-com-sys 源码 crate：`target_env = "msvc"` 会静态链接
  # WebView2LoaderStatic.lib（单 exe、零额外 DLL）；只有 `not(target_env = "msvc")`
  # （mingw gnu 兜底）才动态 import WebView2Loader.dll。按 PE 导入表实测，不凭猜测。
  NEED_LOADER=0
  if strings "$EXE" | grep -q 'WebView2Loader\.dll'; then NEED_LOADER=1; fi
  if [ "$NEED_LOADER" = 1 ]; then
    LOADER="$(ls $HOME/.cargo/registry/src/*/webview2-com-sys-0.39.*/x64/WebView2Loader.dll 2>/dev/null | head -1 || true)"
    if [ -n "$LOADER" ] && [ -f "$LOADER" ]; then
      cp "$LOADER" "$DIST/win-stage/WebView2Loader.dll"
      echo "    ✓ 该 exe 依赖 WebView2Loader.dll，已附带 ($(stat -f%z "$LOADER") 字节)"
    else
      echo "❌ 该 exe 依赖 WebView2Loader.dll，但找不到文件"
      return 1
    fi
  else
    echo "    ✓ MSVC 静态链接 WebView2LoaderStatic，单 exe 无需附带 DLL"
  fi
  "$PY" -c "
src = open('$README', encoding='utf-8').read()
if $NEED_LOADER == 1:
    src += '\n4. 别删 exe 旁边的 WebView2Loader.dll，少了它程序打不开（Win10/11 一般自带 WebView2 运行时，若仍提示缺组件请装微软 Edge WebView2 运行时）。\n'
open('$DIST/win-stage/首次打开必看.txt', 'w', encoding='utf-8', newline='\r\n').write(src)
print('    ✓ 说明文件已转 CRLF')
"
  rm -f "$DIST/ARLink2-v${VER}-Win.zip"
  "$PY" - "$DIST" "$VER" <<'PYEOF'
import os, sys, zipfile
dist, ver = sys.argv[1], sys.argv[2]
stage, out = f"{dist}/win-stage", f"{dist}/ARLink2-v{ver}-Win.zip"
n = 0
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for f in sorted(os.listdir(stage)):
        p = os.path.join(stage, f)
        if os.path.isfile(p):
            z.write(p, f)
            n += 1
print(f"    ✓ {out}  ({n} 个文件, {os.path.getsize(out)/1048576:.1f} MB)")
PYEOF
  rm -rf "$DIST/win-stage"
}

mkdir -p "$DIST"
case "$MODE" in
  mac) pack_mac ;;
  win) pack_win ;;
  all) pack_mac; pack_win ;;
  *) echo "用法: $0 {mac|win|all}"; exit 1 ;;
esac
echo "==> 完成，产物在 $DIST/"
