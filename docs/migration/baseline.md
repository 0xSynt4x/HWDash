# HWDash 迁移基线与验收指标

测量口径（计划 v3）：同机、相同显示设置/布局/sidecar/PresentMon 版本；
界面进程 = 主进程 + WebView2 子进程（旧版）；整套应用再加 sidecar + PresentMon。
私有内存用 `PrivateMemorySize64`（旧脚本 measure-resources.ps1 报 WorkingSet，
口径不符，不要用它填本表）；CPU 用 `TotalProcessorTime` 差 / 时长 / 逻辑核数。

工具：`scripts/measure-native-baseline.ps1 -Label old|native -Seconds 60`
（面板可见、静置 5 分钟后运行；长跑时定期重复运行记录内存/句柄）。

## 待实测（Windows 实机，填数后才定降幅门槛）

| 指标 | 旧版 | 原生版 | 目标 |
|---|---|---|---|
| 空闲内存（界面 / 整套，私有内存） | 待测 | 待测 | 第 0 波基线后定降幅门槛 |
| 空闲 CPU（界面合计，500 ms 刷新，60 s 采样） | 待测 | 待测 | 界面 < 0.1%（整机） |
| 冷启动：首个可见界面（已提权进程启动计时，不含 UAC 点击） | 待测 | 待测 | < 1 s |
| 冷启动：sidecar READY / 首份真实数据上屏 | 待测 | 待测 | 给出耗时 |
| 24 小时长跑内存/句柄 | 待测 | 待测 | 预热后无持续增长 |
| NSIS Release 包体积（同架构） | 待测 | 待测 | 给出前后数字 |

## 历史参考（不是基线）

2026-11-05 实测（docs/KNOWN-FACTS.md §二，8 核机 30 s）：sidecar 0.384%、
WebView2 GPU 进程 0.254%、渲染进程 0.091%、PresentMon 0.039%、hwdash.exe 0.026%
（均为整机百分比）；WebView2 合成器 GPU 引擎占用 1.1%。口径与上表不同，
仅作量级参考，不能替代同口径基线。
