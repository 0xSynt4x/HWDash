#!/usr/bin/env python3
"""
并发压力测试:验证「读缓存无锁」的重构是否安全。

做法:
  1. 一边持续发 HTTP 请求(模拟前端 2Hz 轮询,这里并发更高),
  2. 一边触发 HDD 强制刷新(占着采集锁,机械盘 SMART 要 320ms),
  3. 检查所有响应都是**完整合法**的 JSON、字段数一致、无异常。

这正是原来会 freeze 的场景 —— 现在应该只是 HDD 刷新慢,其它请求照常返回。
"""
import json
import io
import sys
import threading
import time
import urllib.request
import urllib.error

sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", errors="replace")

DURATION = 12
errors = []
slow = []
lock = threading.Lock()
stop = threading.Event()


def poll_loop(name, path, results):
    while not stop.is_set():
        t0 = time.time()
        try:
            with urllib.request.urlopen(f"http://localhost:7453{path}", timeout=30) as r:
                body = r.read()
                data = json.loads(body)
                dt = time.time() - t0
                if len(data) < 60:
                    with lock:
                        errors.append(f"{name}: 字段数异常 {len(data)}")
                if dt > 1.0:
                    with lock:
                        slow.append((name, round(dt, 2)))
                results.append((name, len(data), round(dt, 3)))
        except Exception as e:
            with lock:
                errors.append(f"{name}: {type(e).__name__}: {e}")
        time.sleep(0.2)


def refresh_loop(results):
    while not stop.is_set():
        t0 = time.time()
        try:
            with urllib.request.urlopen(
                "http://localhost:7453/api/hdd-refresh", timeout=30
            ) as r:
                body = r.read()
                data = json.loads(body)
                dt = time.time() - t0
                results.append(("hdd-refresh", len(data), round(dt, 3)))
                if dt > 1.0:
                    with lock:
                        slow.append(("hdd-refresh", round(dt, 2)))
        except Exception as e:
            with lock:
                errors.append(f"hdd-refresh: {type(e).__name__}: {e}")
        time.sleep(1.0)


results = []
threads = [
    threading.Thread(target=poll_loop, args=("poll-a", "/api/hardware", results), daemon=True),
    threading.Thread(target=poll_loop, args=("poll-b", "/api/hardware", results), daemon=True),
    threading.Thread(target=poll_loop, args=("poll-c", "/api/hardware", results), daemon=True),
    threading.Thread(target=refresh_loop, args=(results,), daemon=True),
]

print(f"=== 并发压力测试 ({DURATION} 秒) ===")
print("3 个轮询线程 + 1 个 HDD 刷新线程")
print()

for t in threads:
    t.start()
time.sleep(DURATION)
stop.set()
time.sleep(1)

print(f"请求总数     : {len(results)}")
print(f"错误数       : {len(errors)}")
print(f"慢请求(>1s)  : {len(slow)}")
print()

if errors:
    print("🔴 错误明细(前 10 条):")
    for e in errors[:10]:
        print(f"   {e}")
else:
    print("✅ 无错误 —— 所有响应都是合法且完整的")

if slow:
    print()
    print("慢请求明细:")
    for name, dt in slow[:10]:
        print(f"   {name}: {dt}s")

print()
# 统计各线程的最大延迟
by_name = {}
for name, _, dt in results:
    if name not in by_name or dt > by_name[name]:
        by_name[name] = dt
print("各线程最大延迟:")
for name, dt in by_name.items():
    print(f"   {name:14} {dt:.3f}s")

sys.exit(1 if errors else 0)
