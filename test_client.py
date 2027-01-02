#!/usr/bin/env python3
"""ARLink 本地集成测试：模拟电脑端连接安卓端，发送 Hello 和消息，验证设备登记和消息接收"""
import socket
import struct
import json
import uuid
import time
import sys
import urllib.request

def compute_token_hash(token):
    """计算 BLAKE3 哈希"""
    try:
        import blake3
        return blake3.blake3(token.encode()).hexdigest()
    except ImportError:
        # 回退：用 hashlib 的 blake2s（仅作占位，实际应与服务端一致）
        import hashlib
        print("WARNING: blake3 not installed, using blake2s (may not match)")
        return hashlib.blake2s(token.encode()).hexdigest()

def make_envelope(kind, from_dev, to_dev, token_hash, node_id=None, text=None):
    """构造 Envelope JSON"""
    env = {
        "msg_id": str(uuid.uuid4()),
        "type": kind,
        "pipe_level": 0,
        "from": from_dev,
        "to": to_dev,
        "token_hash": token_hash,
        "timestamp": int(time.time()),
    }
    if node_id:
        env["node_id"] = node_id
    if text:
        env["text"] = text
    return env

def write_frame(sock, env, payload=b""):
    """写入一帧"""
    json_data = json.dumps(env).encode()
    json_len = len(json_data)
    frame_len = 4 + json_len + len(payload)
    sock.sendall(struct.pack(">I", frame_len))
    sock.sendall(struct.pack(">I", json_len))
    sock.sendall(json_data)
    if payload:
        sock.sendall(payload)

def read_frame(sock):
    """读取一帧"""
    len_buf = sock.recv(4)
    if len(len_buf) < 4:
        return None, None
    frame_len = struct.unpack(">I", len_buf)[0]
    jl_buf = sock.recv(4)
    json_len = struct.unpack(">I", jl_buf)[0]
    json_data = b""
    while len(json_data) < json_len:
        chunk = sock.recv(json_len - len(json_data))
        if not chunk:
            break
        json_data += chunk
    payload_len = frame_len - 4 - json_len
    payload = b""
    while len(payload) < payload_len:
        chunk = sock.recv(payload_len - len(payload))
        if not chunk:
            break
        payload += chunk
    env = json.loads(json_data)
    return env, payload

def http_get(url):
    """HTTP GET"""
    try:
        with urllib.request.urlopen(url, timeout=5) as resp:
            return json.loads(resp.read())
    except Exception as e:
        return {"error": str(e)}

def main():
    if len(sys.argv) < 2:
        print("Usage: python test_client.py <token_hash> [api_port] [tcp_port]")
        print("  Get token_hash from: curl http://127.0.0.1:8221/api/status")
        sys.exit(1)

    token_hash = sys.argv[1]
    api_port = int(sys.argv[2]) if len(sys.argv) > 2 else 8221
    tcp_port = int(sys.argv[3]) if len(sys.argv) > 3 else 8120

    fake_node_id = "a" * 64  # 模拟电脑端的 NodeId
    from_dev = "test-pc"

    print("=" * 60)
    print("ARLink 本地集成测试")
    print("=" * 60)

    # 1. 检查服务状态
    print("\n[1] 检查服务状态...")
    status = http_get(f"http://127.0.0.1:{api_port}/api/status")
    print(f"  状态: {json.dumps(status, indent=2, ensure_ascii=False)[:500]}")

    # 2. 检查当前 peers 列表
    print("\n[2] 检查当前 peers 列表（连接前）...")
    peers_before = http_get(f"http://127.0.0.1:{api_port}/api/peers")
    print(f"  peers: {json.dumps(peers_before, indent=2, ensure_ascii=False)[:500]}")

    # 3. 建立 TCP 连接，发送 Hello
    print("\n[3] 建立 TCP 连接，发送 Hello...")
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.settimeout(10)
    try:
        sock.connect(("127.0.0.1", tcp_port))
        print(f"  TCP 连接成功: 127.0.0.1:{tcp_port}")
    except Exception as e:
        print(f"  TCP 连接失败: {e}")
        sys.exit(1)

    hello = make_envelope("hello", from_dev, "android", token_hash, node_id=fake_node_id)
    write_frame(sock, hello)
    print(f"  已发送 Hello: from={from_dev}, node_id={fake_node_id[:16]}...")

    # 4. 读取 Ack
    print("\n[4] 读取 Ack...")
    ack, _ = read_frame(sock)
    if ack:
        print(f"  收到 Ack: type={ack.get('type')}, from={ack.get('from')}, node_id={str(ack.get('node_id'))[:16]}...")
    else:
        print("  未收到 Ack！")

    # 5. 等待一下，然后检查 peers 列表（验证 Hello 后是否登记了设备）
    time.sleep(1)
    print("\n[5] 检查 peers 列表（Hello 后）...")
    peers_after_hello = http_get(f"http://127.0.0.1:{api_port}/api/peers")
    print(f"  peers: {json.dumps(peers_after_hello, indent=2, ensure_ascii=False)[:800]}")

    # 检查是否登记了 test-pc
    peers_list = peers_after_hello if isinstance(peers_after_hello, list) else peers_after_hello.get("peers", [])
    found = any(p.get("device") == from_dev or p.get("from") == from_dev for p in peers_list)
    print(f"\n  >>> 设备登记验证: {'✓ 成功 - test-pc 已登记' if found else '✗ 失败 - test-pc 未登记'}")

    # 6. 发送消息
    print("\n[6] 发送测试消息...")
    msg = make_envelope("message", from_dev, "android", token_hash, node_id=fake_node_id, text="Hello from test-pc! 这是一条测试消息")
    write_frame(sock, msg)
    print(f"  已发送消息: {msg.get('text')}")

    # 7. 读取 Ack
    print("\n[7] 读取消息 Ack...")
    msg_ack, _ = read_frame(sock)
    if msg_ack:
        print(f"  收到 Ack: type={msg_ack.get('type')}")
    else:
        print("  未收到 Ack！")

    # 8. 等待一下，然后检查收件箱/消息
    time.sleep(1)
    print("\n[8] 检查消息接收...")
    inbox = http_get(f"http://127.0.0.1:{api_port}/api/inbox")
    print(f"  inbox: {json.dumps(inbox, indent=2, ensure_ascii=False)[:800]}")

    # 也检查 agent log（消息会落盘到 agent_log）
    agent = http_get(f"http://127.0.0.1:{api_port}/api/agent/recv?cursor=0")
    print(f"  agent_log: {json.dumps(agent, indent=2, ensure_ascii=False)[:800]}")

    sock.close()
    print("\n" + "=" * 60)
    print("测试完成")
    print("=" * 60)

if __name__ == "__main__":
    main()
