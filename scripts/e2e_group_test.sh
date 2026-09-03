#!/bin/sh
# ARLink2 v2.3.2 组管理 + 设备拉黑 —— 端到端实测
# 隔离目录启动一个 headless 实例，跑完整条链路：默认组 → 拉黑/加回 → 换组码 → 自重启 → 新组生效
set -u
cd "$(dirname "$0")/.."   # 回到仓库根（脚本在 scripts/ 下）

BIN="./target/release/arlink2"
HOME_DIR=/tmp/arlink-e2e
API=9221
TOK=arlink-xtap-2026   # 默认组 token

# 让 curl 直连 127.0.0.1，不经任何本地/全局代理（沙箱会注入 HTTP_PROXY，
# 否则 curl 会把 localhost 走代理 → "upstream connect failed" / 空响应，造成偶发误报）。
# --retry-connrefused 处理冷启动端口刚起、首个请求偶发 reset/refused 的竞态。
_C="curl -s --noproxy '*' --max-time 5 --retry-connrefused"

pass=0; fail=0
chk() { # chk "描述" "实际" "期望"
  if [ "$2" = "$3" ]; then echo "  ✅ $1"; pass=$((pass+1));
  else echo "  ❌ $1  (实际=$2 期望=$3)"; fail=$((fail+1)); fi
}
# $1 形如 "/api/x?a=1"（可能已带 query），自动选 ? 或 & 拼接 token
_q() { case "$1" in *\?*) echo "$1&token=$TOK";; *) echo "$1?token=$TOK";; esac; }
get()  { $_C "http://127.0.0.1:${API}$(_q "$1")"; }
post() { $_C -X POST "http://127.0.0.1:${API}$(_q "$1")"; }
# 等待服务就绪并对 group/info 做短重试——/api/health 可能先于组配置/首个请求就绪返回 200，
# 冷启动端口刚起时首个请求偶发空响应(reset/refused)。以 group/info 返回合法 JSON 为准。
# 参数 $1 为超时迭代次数（默认 60）。
wait_api() {
  local tries="${1:-60}"
  for i in $(seq 1 "$tries"); do
    r=$($_C "http://127.0.0.1:${API}/api/group/info?token=$TOK" 2>/dev/null)
    echo "$r" | grep -q '"group_code"' && return 0
    sleep 0.5
  done
  return 1
}

echo "🧪 ARLink2 v2.3.2 组管理/拉黑 端到端测试"
echo "────────────────────────────────────────"

# 干净起步：按端口杀（自重启后的进程 cmdline 不含 ARLINK_HOME，pkill 抓不到）
lsof -ti tcp:${API} 2>/dev/null | xargs kill -9 2>/dev/null
pkill -9 -f "api-port ${API}" 2>/dev/null
sleep 1
rm -rf "$HOME_DIR"
mkdir -p "$HOME_DIR"

echo "▶ 启动隔离实例（ARLINK_HOME=$HOME_DIR, api=${API}）"
ARLINK_HOME="$HOME_DIR" "$BIN" --agent-link --api-port $API --tcp-port 9120 >/tmp/arlink-e2e.log 2>&1 &
PID=$!
# 等待服务就绪
wait_api \
  || { echo "❌ 服务未起来，日志："; tail -20 /tmp/arlink-e2e.log; kill $PID 2>/dev/null; exit 1; }
echo "  ✓ 服务已就绪"

echo ""
echo "【1】默认组：应识别为默认组、自动连回"
r=$(get /api/group/info)
chk "is_default=true"        "$(echo "$r" | python3 -c 'import sys,json;print(str(json.load(sys.stdin)["is_default"]).lower())')" "true"
chk "group_code=默认 token"   "$(echo "$r" | python3 -c 'import sys,json;print(json.load(sys.stdin)["group_code"])')" "$TOK"

echo ""
echo "【2】拉黑：应即时写入 blocked.json"
chk "初始黑名单为空" "$(get /api/blocked | python3 -c 'import sys,json;print(json.load(sys.stdin)["count"])')" "0"
r=$(post "/api/peer/block?node=fakenode123456")
chk "拉黑返回 blocked=true" "$(echo "$r" | python3 -c 'import sys,json;print(str(json.load(sys.stdin)["data"]["blocked"]).lower())')" "true"
chk "blocked.json 已落盘" "$([ -f "$HOME_DIR/blocked.json" ] && echo yes || echo no)" "yes"
chk "黑名单计数=1" "$(get /api/blocked | python3 -c 'import sys,json;print(json.load(sys.stdin)["count"])')" "1"

echo ""
echo "【3】加回：应从黑名单移除"
r=$(post "/api/peer/unblock?node=fakenode123456")
chk "加回返回 unblocked=true" "$(echo "$r" | python3 -c 'import sys,json;print(str(json.load(sys.stdin)["data"]["unblocked"]).lower())')" "true"
chk "黑名单计数归零" "$(get /api/blocked | python3 -c 'import sys,json;print(json.load(sys.stdin)["count"])')" "0"

echo ""
echo "【4】换组码 + 自重启：写入配置 → 进程重启 → 新组生效"
r=$(post "/api/group/join?code=TESTGP")
NEWCODE=$(echo "$r" | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["group_code"])')
chk "join 返回组码 TESTGP" "$NEWCODE" "TESTGP"
chk "arlink.json 已落盘" "$([ -f "$HOME_DIR/arlink.json" ] && echo yes || echo no)" "yes"
chk "配置内容正确" "$(python3 -c "import json;print(json.load(open('$HOME_DIR/arlink.json'))['group_code'])" 2>/dev/null)" "TESTGP"

# 等自重启（旧进程 exit(0)，新进程拉起）
sleep 3
# 自重启后走新组码：用新 token 判定就绪（旧 token 此时应已失效，等待/探测都无效）
TOK=TESTGP
wait_api \
  || { echo "  ❌ 自重启后服务未恢复"; tail -20 /tmp/arlink-e2e.log; }
# 为复验旧 token 失效，临时切回旧值再查
OLD_TOK=arlink-xtap-2026
chk "重启后旧 token 已失效" "$($_C "http://127.0.0.1:${API}/api/peers?token=$OLD_TOK")" "Token 鉴权失败"
r=$(get "/api/group/info")
chk "重启后 group_code=TESTGP" "$(echo "$r" | python3 -c 'import sys,json;print(json.load(sys.stdin)["group_code"])' 2>/dev/null)" "TESTGP"
chk "重启后 is_default=false"  "$(echo "$r" | python3 -c 'import sys,json;print(str(json.load(sys.stdin)["is_default"]).lower())' 2>/dev/null)" "false"
chk "重启后黑名单持久化仍在"    "$(get /api/blocked | python3 -c 'import sys,json;print(json.load(sys.stdin)["count"])')" "0"

echo ""
echo "【5】退出重建：应生成新短组码（形如 A7F3-9K2）"
TOK=TESTGP
r=$(post /api/group/leave)
NEWCODE=$(echo "$r" | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["group_code"])')
echo "  生成新组码: $NEWCODE"
chk "组码非空且非旧码" "$([ -n "$NEWCODE" ] && [ "$NEWCODE" != "TESTGP" ] && echo ok || echo bad)" "ok"
chk "组码格式 XXX-XXX"  "$(echo "$NEWCODE" | grep -cE '^[2-9A-HJKMNP-Z]{3}-[2-9A-HJKMNP-Z]{3}$')" "1"

echo ""
echo "────────────────────────────────────────"
echo "结果: $pass 通过 / $fail 失败"

# 清理（同样按端口杀，确保自重启后的实例也被回收）
lsof -ti tcp:${API} 2>/dev/null | xargs kill -9 2>/dev/null
pkill -9 -f "api-port ${API}" 2>/dev/null
sleep 1
rm -rf "$HOME_DIR" /tmp/arlink-e2e.log
echo "（临时实例与 $HOME_DIR 已清理）"
[ "$fail" -eq 0 ] || exit 1
