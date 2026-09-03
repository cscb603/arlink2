#!/bin/sh
# ARLink2 三端发布打包（v2.3.2）
#
# 用法：
#   ./pack_v232.sh mac        # 只打 Mac 包（需先 cargo build --release）
#   ./pack_v232.sh win        # 只打 Win 包（需先 cargo xwin build --release --target x86_64-pc-windows-msvc）
#   ./pack_v232.sh all        # 两个都打
#
# 铁律：
#   - 打包一律用 Python zipfile（禁用 ditto / zip），否则中文文件名乱码 + 混入 ._ AppleDouble 垃圾
#   - Windows 交叉编译必须带 --target，漏了会静默编成 host Mach-O
#   - 交叉编译前必须清空 RUSTC_WRAPPER / SDKROOT，否则 xwin 找不到 MSVC SDK
set -e
cd "$(dirname "$0")"

VER="2.3.2"
DIST="dist-v${VER}"
STAGE="release-handoff"
PY="/Users/xtap/.workbuddy/binaries/python/versions/3.13.12/bin/python3"
[ -x "$PY" ] || PY="/opt/homebrew/bin/python3"

MODE="${1:-all}"

# ─────────────────────────── Mac ───────────────────────────
pack_mac() {
  echo "==> [Mac] 构建 .app ..."
  rm -rf "$DIST/ARLink.app"
  mkdir -p "$DIST/ARLink.app/Contents/MacOS" "$DIST/ARLink.app/Contents/Resources"

  cp target/release/arlink2 "$DIST/ARLink.app/Contents/MacOS/arlink"
  chmod +x "$DIST/ARLink.app/Contents/MacOS/arlink"

  # 图标：沿用 release-handoff 里已验证的 icns（与初色同源规范，圆角多尺寸正常）
  if [ -f "$STAGE/ARLink.app/Contents/Resources/arlink.icns" ]; then
    cp "$STAGE/ARLink.app/Contents/Resources/arlink.icns" "$DIST/ARLink.app/Contents/Resources/"
  fi

  # Info.plist：版本号随发布版本走
  sed "s|<string>2\.3\.1</string>|<string>$VER</string>|g; s|ARLink v2\.3\.1|ARLink v$VER|g" \
    "$STAGE/ARLink.app/Contents/Info.plist" > "$DIST/ARLink.app/Contents/Info.plist"

  # 随包文档
  cp AGENTS.md "$DIST/ARLink.app/Contents/Resources/AGENTS.md"
  cp "$STAGE/首次打开必看-ARLink.txt" "$DIST/ARLink.app/Contents/Resources/"

  echo "==> [Mac] ad-hoc 签名（免费分发，朋友右键可打开）..."
  codesign --force --deep --sign - \
    --entitlements "$STAGE/entitlements.plist" \
    "$DIST/ARLink.app" 2>/dev/null || echo "    ⚠️ 签名失败（不影响使用，朋友需右键打开）"

  echo "==> [Mac] 打包 zip（Python zipfile，UTF-8 安全）..."
  rm -f "$DIST/ARLink2-v${VER}-Mac.zip"
  "$PY" - "$DIST" "$VER" <<'PYEOF'
import os, sys, zipfile
dist, ver = sys.argv[1], sys.argv[2]
app, out = f"{dist}/ARLink.app", f"{dist}/ARLink2-v{ver}-Mac.zip"
n = 0
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for root, dirs, files in os.walk(app):
        dirs[:] = [d for d in dirs if not d.startswith(".")]
        for f in files:
            if f.startswith("._") or f == ".DS_Store":
                continue
            p = os.path.join(root, f)
            # zip 内以父目录为基准 → 解压后根就是 ARLink.app/
            z.write(p, os.path.relpath(p, dist))
            n += 1
print(f"    ✓ {out}  ({n} 个文件, {os.path.getsize(out)/1048576:.1f} MB)")
PYEOF
}

# ─────────────────────────── Windows ───────────────────────────
pack_win() {
  echo "==> [Win] 打包 zip ..."
  EXE="target/x86_64-pc-windows-msvc/release/arlink2.exe"
  if [ ! -f "$EXE" ]; then
    echo "    ❌ 找不到 $EXE，请先运行："
    echo "       RUSTC_WRAPPER= SDKROOT= cargo xwin build --release --target x86_64-pc-windows-msvc"
    return 1
  fi
  rm -rf "$DIST/win-stage"
  mkdir -p "$DIST/win-stage"
  cp "$EXE" "$DIST/win-stage/ARLink.exe"
  cp AGENTS.md "$DIST/win-stage/AGENTS.md"
  # Windows 说明用 CRLF + 无 BOM（沿用 dist-win 既有规范）
  "$PY" -c "
import sys
src = open('$STAGE/首次打开必看-ARLink.txt', encoding='utf-8').read()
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
