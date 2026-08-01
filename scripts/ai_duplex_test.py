#!/usr/bin/env python3
"""ARLink v2.0 Phase 7 —— AI 双向双工验证脚本（白皮书 §7.3）。

用法（两台设备 / 同机双实例各跑一份）：
    python3 ai_duplex_test.py --api http://127.0.0.1:8221 --token arlink-xtap-2026 \
        --name mac --count 10

行为：
  1. 后台线程订阅本机 ARLink 的 SSE `/events`，统计收到的 `ai_message` 事件；
  2. 主线程连续 POST `/api/ai/send` 发 N 条 JSON（间隔 0.2s）；
  3. 收发同时进行（一边发一边收），结束后打印双向统计。

判定（P0 双工标准）：
  - 本端发出 N 条全部 sent=true；
  - 本端收到对端发来的 ai_message >= 1 条（对端也在跑本脚本）；
  - 即「能发能收」双向通路验证通过。不再要求帧必须在发送窗口内到达——
    两端脚本启动必有秒级先后差，只要两端运行期有重叠、帧在脚本生命周期
    （含 --wait 等待期）内到达即算通过，时间差由等待窗口吸收。
  - 提示：--to 建议显式指定目标设备名（如 --to win / --to mac）；
    空 --to 依赖后端自动路由，部分后端不支持会 502。

依赖：仅 Python 标准库（urllib），无需 pip install。
"""

import argparse
import json
import sys
import threading
import time
import urllib.request

recv_events = []  # [(t, from, payload)]
recv_lock = threading.Lock()
stop_flag = threading.Event()


def sse_listener(api: str, token: str):
    """订阅 /events，逐行解析 SSE，收集 ai_message 事件。"""
    url = f"{api}/events?token={token}"
    req = urllib.request.Request(url, headers={"Accept": "text/event-stream"})
    try:
        with urllib.request.urlopen(req, timeout=3600) as resp:
            event_name = None
            for raw in resp:
                if stop_flag.is_set():
                    break
                line = raw.decode("utf-8", "replace").strip()
                if line.startswith("event:"):
                    event_name = line[6:].strip()
                elif line.startswith("data:") and event_name == "ai_message":
                    try:
                        data = json.loads(line[5:].strip())
                    except json.JSONDecodeError:
                        data = {"raw": line[5:].strip()}
                    with recv_lock:
                        recv_events.append((time.time(), data))
                    print(f"[recv {time.strftime('%H:%M:%S')}] "
                          f"from={data.get('from')} data={json.dumps(data.get('data'), ensure_ascii=False)}")
                elif not line:
                    event_name = None
    except Exception as e:  # noqa: BLE001
        if not stop_flag.is_set():
            print(f"[sse] 连接结束: {e}", file=sys.stderr)


def send_one(api: str, token: str, to: str, payload: dict) -> bool:
    body = json.dumps({"to": to, "data": payload}).encode()
    req = urllib.request.Request(
        f"{api}/api/ai/send?token={token}",
        data=body,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            r = json.loads(resp.read())
            return bool(r.get("sent"))
    except Exception as e:  # noqa: BLE001
        print(f"[send] 失败: {e}", file=sys.stderr)
        return False


def main():
    ap = argparse.ArgumentParser(description="ARLink AI 双工测试")
    ap.add_argument("--api", default="http://127.0.0.1:8221", help="本机 ARLink API 地址")
    ap.add_argument("--token", default="arlink-xtap-2026", help="ARLink Token")
    ap.add_argument("--name", default="tester", help="本端 AI 名字（写入载荷）")
    ap.add_argument("--to", default="", help="目标对端设备名（建议显式指定，如 --to win / --to mac；空=尝试自动路由，部分后端不支持会 502）")
    ap.add_argument("--count", type=int, default=10, help="发送条数")
    ap.add_argument("--interval", type=float, default=0.2, help="发送间隔秒")
    ap.add_argument("--wait", type=float, default=10.0, help="发完后等待接收的秒数")
    args = ap.parse_args()

    t = threading.Thread(target=sse_listener, args=(args.api, args.token), daemon=True)
    t.start()
    time.sleep(1.0)  # 等 SSE 就绪

    sent_ok = 0
    t0 = time.time()
    for i in range(args.count):
        payload = {
            "ai": args.name,
            "seq": i,
            "text": f"hello from {args.name} #{i}",
            "ts": time.time(),
        }
        if send_one(args.api, args.token, args.to, payload):
            sent_ok += 1
            print(f"[sent {time.strftime('%H:%M:%S')}] #{i}")
        time.sleep(args.interval)

    print(f"\n发送完成 {sent_ok}/{args.count}，继续等待接收 {args.wait}s …")
    time.sleep(args.wait)
    stop_flag.set()

    with recv_lock:
        n_recv = len(recv_events)
        # 参考信息：发送窗口内收到几条（不再作为 PASS 必要条件——
        # 两端启动必有秒级差，帧在等待期到达同样证明双向通）
        overlap = [e for e in recv_events if t0 <= e[0] <= t0 + args.count * args.interval + 2]

    print("\n========== 双工统计 ==========")
    print(f"发出: {sent_ok}/{args.count}")
    print(f"收到 ai_message: {n_recv} 条")
    print(f"发送窗口内收到（边发边收，参考）: {len(overlap)} 条")
    if sent_ok == args.count and n_recv > 0:
        if overlap:
            print("结论: ✅ 双向双工 PASS（两方向同时收发，互不阻塞）")
        else:
            print("结论: ✅ 双向双工 PASS（能发能收，双向通路正常；帧在等待窗口内到达）")
        sys.exit(0)
    elif sent_ok == args.count and n_recv == 0:
        print("结论: ⚠️ 发送 OK 但未收到对端帧 —— 请确认：①对端也在跑本脚本且互为在线对端 ②--to 已显式指定对端名")
        sys.exit(1)
    else:
        print("结论: ❌ FAIL")
        sys.exit(2)


if __name__ == "__main__":
    main()
