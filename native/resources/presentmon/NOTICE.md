# PresentMon（帧指标逻辑移植来源）

`native/src/frames.rs` 的 ETW 事件处理与帧聚合逻辑对照移植自
[PresentMon](https://github.com/GameTechDev/PresentMon)（Intel，
MIT 许可，许可全文见同目录 `LICENSE.txt`）：事件启用与过滤、
DmaPacket/QueuePacket 入队与完成匹配（GpuTrace）、HwQueue
归属、帧定稿与 GPU Busy/Latency 计算口径。

Copyright (C) 2017-2024 Intel Corporation
