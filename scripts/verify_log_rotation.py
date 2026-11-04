#!/usr/bin/env python3
"""
验证日志上限逻辑:造一个超过 2MB 的日志文件,启动 sidecar,
确认它被正确截断(而不是无限增长)。

sidecar 侧: hwdash-sidecar.log —— 启动时检查 + 运行期每 200 行检查
Rust 侧:   hwdash-sidecar.err.log —— 写入前检查
"""
import io
import os
import sys
import time
import urllib.request

sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", errors="replace")

TEST_DIR = r"C:\Temp\rot_test"
LOG_NAME = "hwdash-sidecar.log"
MAX = 2 * 1024 * 1024

os.makedirs(TEST_DIR, exist_ok=True)
log_path = os.path.join(TEST_DIR, LOG_NAME)

# 造一个 3MB 的日志文件
with open(log_path, "wb") as f:
    f.write(b"X" * (3 * 1024 * 1024))
size_before = os.path.getsize(log_path)
print(f"=== 日志上限验证 ===")
print(f"  测试目录   : {TEST_DIR}")
print(f"  造出文件   : {size_before / 1024 / 1024:.1f} MB (超过 {MAX / 1024 / 1024:.0f}MB 上限)")
print()

# 启动 sidecar(独立端口)
import subprocess
exe = os.path.join(TEST_DIR, "hwdash-sidecar.exe")
proc = subprocess.Popen(
    [exe, "7456"],
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    cwd=TEST_DIR,
)
print(f"  sidecar 已启动 (PID {proc.pid}, 端口 7456)")
time.sleep(20)

try:
    size_after = os.path.getsize(log_path)
    print()
    print(f"  启动后大小 : {size_after / 1024 / 1024:.2f} MB")
    if size_after < size_before:
        print(f"  ✅ 已被正确截断(从 {size_before / 1024 / 1024:.1f}MB 降到 {size_after / 1024 / 1024:.2f}MB)")
    else:
        print(f"  🔴 没有截断 —— 日志会无限增长")

    # 顺便确认服务正常
    try:
        with urllib.request.urlopen("http://localhost:7456/api/hardware", timeout=20) as r:
            import json
            d = json.load(r)
        print(f"  ✅ sidecar 正常工作({len(d)} 个字段)")
    except Exception as e:
        print(f"  ⚠️ sidecar 无响应: {e}")
finally:
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
    print()
    print("  sidecar 已停止")
