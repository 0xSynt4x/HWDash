#!/usr/bin/env python3
"""
探针:确认「跳过 Update 时,LHM 的 sensor.Value 是否保持旧值」。

这决定了降频是否会导致读数闪烁(比如 GPU 风扇转着时,跳过的轮次读到 0)。

做法:连抓 N 次 /api/sensors,每次间隔略大于降频间隔,
     观察同一个传感器的值序列 —— 如果出现 "有值 → 0 → 有值" 的跳变,
     就说明跳过时 LHM 把值清零了(而不是保留旧值)。
"""
import io
import sys
import time
import urllib.request

sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", errors="replace")

WATCH = [
    ("GpuNvidia", "/Fan/"),
    ("GpuNvidia", "/Temperature/GPU Core"),
    ("Cpu", "/Temperature/"),
    ("SuperIO", "/Fan/"),
    ("SuperIO", "/Temperature/"),
]

samples = []
for i in range(8):
    with urllib.request.urlopen("http://localhost:7453/api/sensors", timeout=25) as r:
        import json
        d = json.load(r)
    row = {}
    for prefix, frag in WATCH:
        vals = [v for k, v in d.items() if k.startswith(prefix) and frag in k]
        row[f"{prefix}{frag}"] = vals
    samples.append(row)
    time.sleep(0.55)

print("=== 各传感器的读数序列(每次间隔 0.55s) ===")
for prefix, frag in WATCH:
    label = f"{prefix}{frag}"
    seq = []
    for row in samples:
        vals = row[label]
        seq.append("/".join(f"{v:g}" for v in vals))
    print(f"  {label:32} {' | '.join(seq)}")

print()
# 检测跳变:同一位置出现 0 和非 0 交替
print("=== 是否存在 0/非0 跳变(说明跳过时值被清零) ===")
found = False
for prefix, frag in WATCH:
    label = f"{prefix}{frag}"
    for idx in range(len(samples[0][label])):
        seq = [row[label][idx] for row in samples]
        nz = [v for v in seq if v != 0]
        z = [v for v in seq if v == 0]
        if nz and z:
            print(f"  🔴 {label}[{idx}]: {' | '.join(f'{v:g}' for v in seq)}")
            found = True
if not found:
    print("  ✅ 没有 0/非0 跳变 —— 跳过 Update 时 LHM 保持旧值")
