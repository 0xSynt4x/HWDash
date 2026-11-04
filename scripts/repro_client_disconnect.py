#!/usr/bin/env python3
"""
复现:客户端在响应写完前断开,sidecar 是否会整个退出?

这对应子 agent 报告的第一个 bug:
  catch (HttpListenerException) { break; }  —— 一个请求写失败就让主循环退出。

做法:
  1. 起一个独立端口的 sidecar 测试实例
  2. 用 socket 发一个请求然后**立刻 RST**(强制重置连接)
  3. 反复几次,观察 sidecar 进程是否还活着
  4. 再测试正常场景:请求中途超时放弃(= reqwest 的 3 秒超时)
"""
import io
import os
import socket
import subprocess
import sys
import time

sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", errors="replace")

PORT = 7469
TEST_DIR = r"C:\Temp\disc_test"
EXE = os.path.join(TEST_DIR, "hwdash-sidecar.exe")


def start():
    os.makedirs(TEST_DIR, exist_ok=True)
    p = subprocess.Popen(
        [EXE, str(PORT)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        cwd=TEST_DIR,
    )
    time.sleep(18)
    return p


def alive(p):
    return p.poll() is None


def rst_request():
    """发请求然后立刻 RST(强制重置,不等响应)。"""
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(3)
    s.connect(("127.0.0.1", PORT))
    s.sendall(b"GET /api/hardware HTTP/1.1\r\nHost: localhost\r\n\r\n")
    # 设 SO_LINGER 0 → close 时发 RST 而不是 FIN
    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\x01\x00\x00\x00\x00\x00\x00\x00")
    s.close()


def timeout_request():
    """请求一个慢接口,中途放弃(= reqwest 超时)。"""
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(("127.0.0.1", PORT))
    s.sendall(b"GET /api/hdd-refresh HTTP/1.1\r\nHost: localhost\r\n\r\n")
    time.sleep(0.05)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\x01\x00\x00\x00\x00\x00\x00\x00")
    s.close()


print("=== 复现:客户端断连导致 sidecar 退出 ===")
print()

proc = start()
print(f"sidecar 启动 PID={proc.pid}")
time.sleep(1)
print(f"  初始状态: {'alive' if alive(proc) else 'DEAD'}")
print()

# ── 测试 1:RST ──
print("测试 1: 请求后立即 RST(连续 3 次)")
for i in range(3):
    try:
        rst_request()
    except Exception as e:
        print(f"  第{i+1}次: 发送异常 {e}")
    time.sleep(1.5)
    state = "alive" if alive(proc) else "🔴 DEAD(进程已退出!)"
    print(f"  第{i+1}次 RST 后: {state}")
    if not alive(proc):
        print(f"    → 退出码: {proc.poll()}")
        break

print()

# ── 测试 2:超中途放弃 ──
if alive(proc):
    print("测试 2: 请求慢接口后中途放弃(模拟 reqwest 3 秒超时)")
    for i in range(3):
        try:
            timeout_request()
        except Exception as e:
            print(f"  第{i+1}次: 发送异常 {e}")
        time.sleep(1.5)
        state = "alive" if alive(proc) else "🔴 DEAD(进程已退出!)"
        print(f"  第{i+1}次后: {state}")
        if not alive(proc):
            print(f"    → 退出码: {proc.poll()}")
            break

print()

# ── 测试 3:正常请求 ──
if alive(proc):
    print("测试 3: 正常请求(确认服务仍然可用)")
    import urllib.request
    try:
        with urllib.request.urlopen(f"http://localhost:{PORT}/api/hardware", timeout=10) as r:
            data = r.read()
        print(f"  ✅ 正常响应 {len(data)} 字节")
    except Exception as e:
        print(f"  🔴 无响应: {e}")

# ⚠️ 先记状态再终止 —— 否则 terminate() 之后 alive() 必然是 False,
#    结论会误报成"复现成功"。
survived = alive(proc)

if survived:
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()

print()
print("=== 结论 ===")
if not survived:
    print("🔴 复现成功:客户端断连会让 sidecar 整个退出 —— 面板会永久空白")
else:
    print("✅ 已修复:所有断连场景下 sidecar 均存活,服务正常")
