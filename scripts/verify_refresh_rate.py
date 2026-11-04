#!/usr/bin/env python3
"""
验证刷新率:sidecar 后台采集的实际节奏必须是 2Hz(400ms)。

方法:从 sidecar 日志里读 CYCLE# 记录的时间戳,算相邻两轮的间隔。
      间隔的**中位数**应该接近 400ms。

同时验证 HTTP 接口的响应延迟(应该恒定在几毫秒,不受采集影响)。
"""
import io
import re
import sys
import statistics
import time
import urllib.request

sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", errors="replace")

LOG = r"D:\tools\HWDash\hwdash-sidecar.log"

# ── 1. 从日志算采集节奏 ──
try:
    with open(LOG, encoding="utf-8", errors="replace") as f:
        lines = f.readlines()
except OSError as e:
    print(f"读日志失败: {e}")
    lines = []

stamps = []
rounds = []
for line in lines:
    m = re.match(r"\[(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3})\] CYCLE#(\d+)", line)
    if m:
        hh, mm, ss = m.group(1).split()[1].split(":")
        ts = int(hh) * 3600 + int(mm) * 60 + float(ss)
        stamps.append(ts)
        rounds.append(int(m.group(2)))

if len(stamps) >= 3:
    # ⚠️ 日志是每隔 N 轮记一次(见 RefreshOnce 里的 _cycleNo % K),
    #    所以「日志间隔」≠「采集间隔」。必须用轮数差换算真实节奏:
    #    真实间隔 = 时间差 / (轮数差 / K)
    gaps = []
    for i in range(len(stamps) - 1):
        dr = rounds[i + 1] - rounds[i]
        if dr <= 0:
            continue
        gaps.append((stamps[i + 1] - stamps[i]) * 1000 / dr)

    med = statistics.median(gaps)
    print("=== sidecar 后台采集节奏 ===")
    print(f"  日志样本数 : {len(gaps)}")
    print(f"  轮间隔中位 : {med:.0f} ms  (已按轮数差折算)")
    print(f"  换算频率   : {1000 / med:.2f} Hz")
    print(f"  最小/最大  : {min(gaps):.0f} / {max(gaps):.0f} ms")
    print()
    # 2Hz ⇒ 400ms。允许 ±30% 抖动(Windows 定时器精度 + GC)。
    ok = 320 <= med <= 520
    print(f"  {'✅' if ok else '🔴'} 目标 400ms(2Hz),实测 {med:.0f}ms")
else:
    print("⚠️ 日志里样本不足,无法算节奏")

# ── 2. HTTP 响应延迟 ──
print()
print("=== HTTP 响应延迟(20 次) ===")
lat = []
for _ in range(20):
    t0 = time.time()
    with urllib.request.urlopen("http://localhost:7453/api/hardware", timeout=20) as r:
        r.read()
    lat.append((time.time() - t0) * 1000)
    time.sleep(0.25)

med = statistics.median(lat)
print(f"  中位数 : {med:.1f} ms")
print(f"  最大值 : {max(lat):.1f} ms")
print(f"  {'✅' if med < 50 else '🔴'} 应该恒定在几毫秒(采集在后台,不阻塞响应)")
