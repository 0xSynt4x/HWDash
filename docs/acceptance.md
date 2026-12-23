# HWDash 验收状态

当前形态：Rust 单 exe（原生窗口 + 内嵌采集层），无 C# sidecar、
无 LibreHardwareMonitor、无 PresentMon、无 .NET 依赖。
数据契约见 `docs/contracts.md`。

## 已实机验证（用户机器：Ryzen 7 9800X3D + RTX 5070 Ti + IT8696E）

- Rust 采集层与旧 sidecar 并行逐键对照对齐：CPU 温度/电压/功耗/
  频率、主板 CHIP/VRM/电压/双风扇、GPU 核心与显存温度/电压/
  功耗/频率/PCIe/风扇、内存与 DDR5 DIMM 温度、网卡速率与累计、
  硬盘温度（NVMe/SATA SMART）与读写速率、ETW 帧指标
  （FPS/FrameTime/GPU Busy/GPU Lat/CPU Busy）。
- 原生前端：透明圆角面板渲染、卡片分离/贴附/磁性吸附、托盘
  显隐与退出、设置窗口、天气 https、状态灯与 PawnIO 提示。
- 软件渲染显存占用 0；平时不写磁盘（仅报错写
  `hwdash-error.log` 一行），配置落 exe 同目录 `config/` 三份 JSON（旧位置自动迁移）；第三方声明合并为单个 `THIRD-PARTY-LICENSES.txt`。
- PawnIO 缺失时内核传感器显示缺失、其余采集正常。

## 未覆盖 / 待验证

- [ ] Intel CPU、AMD/Intel GPU、IT8696E 以外 SuperIO 芯片：
      未实现对应采集路径，未覆盖项显示缺失（见 contracts.md
      硬件覆盖与降级），无实机验证。
- [ ] 24 小时长跑内存/句柄；驱动重置后界面自动恢复。
- [ ] perMachine 干净安装 + 原目录覆盖升级（配置保留并迁移进
      `config/`、旧声明目录清理为单文件 `THIRD-PARTY-LICENSES.txt`、旧版
      sidecar/PresentMon 文件清理）。
- [ ] 跨 DPI 显示器拖动、锁屏/全隐藏暂停采集的长时表现。

## 已知简化

- 天气走 ureq 环境代理，不读 Windows 系统代理。
- Digital-7 Mono 字体已嵌入（数字文本，加载失败回落 Consolas），用户实机确认可读性提升，天气/日期/设置数值已统一。
- 设置窗 Tab 焦点只在 EDIT 间切换；无自定义经纬度输入、
  无配色编辑器收起/展开。
- 独立卡片恢复尺寸不按 DPI 换算（存档无 DPI 字段）；
  贴附落点为近似。
