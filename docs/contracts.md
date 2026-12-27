# HWDash 数据与行为契约

单 exe 架构：Rust 原生窗口 + 内嵌采集层（`native/src/collector.rs`、
`native/src/frames.rs`）。共享类型在
`native/src/contract.rs`；接口变更先改本文再改代码。
采集设计背景见 `docs/rust-collector-plan.md`（已实施完成）。

## 数据契约

- 采集层在后台线程以 500 ms 节奏产出硬件快照：全部值为字符串的
  有序键值对（`HardwareSnapshot`），键名、键序与格式化口径以
  本文为准，卡片层只认这份快照。任何子项采集失败只让对应键
  回落缺失口径，绝不整体报错、不编造读数。
- 缺失口径：数值键无数据填 `"0"`（PCIe 有 GPU 无数据填 `"0.00"`）；
  电压/主板/硬盘温度无数据填 `"--"`；`TDIMM1..4` 无数据填空串。
  值存在但为 0 与缺失在部分键上不可区分，属历史口径，不要改。
- `SFREEVEM` 拼写是历史遗留，不要改。
- 后台结果经 `PostMessageW(WM_APP+n)` 以 `Box<AppMsg>` 回传窗口
  线程，同类数据只留最新一份；应用状态只在窗口线程访问。
- 锁屏或全部监控窗口隐藏/最小化时暂停采集与重绘；有独立卡片
  可见则继续；恢复可见且解锁后立即采一轮。
- 天气：腾讯 `wis.qq.com/weather/common`（province/city），
  10 分钟刷新，失败展示旧缓存并标注过期；HTTPS 走系统 TLS
  （Schannel）。不读 Windows 系统代理。

### 固定键（按产出顺序）

格式化：F0 整数、F1 一位小数、F2 两位小数、F3 三位小数。

| 键 | 含义 | 格式 | 数据源 |
| --- | --- | --- | --- |
| TCPU | CPU 温度 °C | F0 | PawnIO SMN/SMU |
| SCPUUTI / SCPUMAX | CPU 总负载 / 最高核负载 % | F1 | Windows 性能计数 |
| SCPUCLK / SCPUCLKEFF | CPU 请求频率 / 有效频率 MHz | F0 | PawnIO 逐核；无驱动回退 Windows 当前频率 |
| VCPU | CPU 电压 V | F3 | SuperIO Vcore 优先，SMU SVI3 回退 |
| PCPUPKG | CPU 封装功耗 W | F1 | PawnIO 能量计数器差分 |
| TCHIP / TVRM | 主板 / VRM 温度 °C | F0 | PawnIO LpcIO（IT8696E） |
| FCPU / FCHA1 | CPU / 机箱风扇 RPM | F0 | PawnIO LpcIO（IT8696E） |
| TGPU1 / TGPU1MEM | GPU 核心 / 显存温度 °C | F0 | NVAPI ThermalSettings / 热传感器 |
| SGPU1UTI | GPU 负载 % | F1 | NVAPI DynamicPstates |
| SVMEMUSAGE | 显存占用率 % | F1 | NVAPI MemoryInfoEx |
| SGPU1CLK / SGPU1MEMCLK | GPU / 显存频率 MHz | F0 | NVAPI AllClockFrequencies |
| PGPU1 / PGPU1CORE | GPU 整卡 / 核心功耗 W | F1 | NVML PowerUsage / NVAPI PowerTopology Gpu 域 |
| SPCIE1RX / SPCIE1TX | PCIe 收 / 发 MB/s | F2 | NVML PcieThroughput |
| VGPU1 | GPU 电压 V | F3 | NVAPI ClientVoltRailsGetStatus |
| DGPU1 / DGPU1GPU2 | GPU 风扇 1/2 RPM | F0 | NVAPI FanCoolersStatus |
| SUSEDVMEM / SFREEVEM | 显存已用 / 空闲 MiB | F0 | NVAPI MemoryInfoEx |
| SUSEDMEM / SFREEMEM | 内存已用 / 可用 MiB | F0 | GlobalMemoryStatusEx |
| TDIMM1..4 | DDR5 内存条温度 °C | F1 | PawnIO SMBus（SPD5118/TSOD） |
| SUPTIME | 系统运行时间 `Xd HH:MM:SS` | — | GetTickCount64 |
| SPRIIPADDR | 主 IP | — | GetAdaptersAddresses |
| SRTSSFPS | 前台进程 FPS | F1 | ETW 帧采集 |
| SFRAMETIME | 帧时间 ms（最新帧 Present 间隔） | F1 | ETW 帧采集 |
| SGPUBUSY / SGPULATENCY / SCPUBUSY | GPU 忙 / GPU 延迟 / CPU 忙 ms | F1 | ETW 帧采集 |
| __admin | 是否管理员 `true`/`false` | — | 令牌提权检查 |
| __pawnio_status | PawnIO 状态 `installed`/`missing`/`unknown` | — | 驱动打开结果 |

### 动态键

- 硬盘（最多 8 块，按盘符排序）：`SDISK{1..8}NAME` 型号、
  `SDISK{1..8}LETTER` 盘符、`TDISK{1..8}` 温度 °C（F0）、
  `SDISK{1..8}R` / `SDISK{1..8}W` 读写速率 MB/s（F1）。
  读取频率（保护老机械盘，原设计）：机械盘（seek-penalty
  旋转介质判定，查不到按机械盘保守处理）只在启动时读一次，
  之后双击存储卡片才刷新温度/速率，平时零读取、不阻止休眠；
  SSD/NVMe 周期读取（温度 5 s、速率 2 Hz 走 OS 计数器）。
  枚举/型号/盘符只在启动与双击时查，热插拔靠双击。
  温度路径：NVMe 健康日志 / Windows 温度查询，SATA 走 SMART
  （predict-failure、ATA pass-through、SAT 多路径回退）。
- 网卡（按名称排序）：`SNIC{1..n}NAME`、`SNIC{1..n}DLRATE` /
  `SNIC{1..n}ULRATE` 下行 / 上行 KB/s（F2）、`SNIC{1..n}TOTDL`
  累计下行 MiB（F1）。无网卡时只产出 `SNIC1DLRATE` /
  `SNIC1ULRATE` / `SNIC1TOTDL` 三个零值键，不产出 NAME。

### 硬件覆盖与降级

- CPU：AMD Zen（SMN/SMU PM 表按表版本精确匹配，未知版本不套
  相邻布局，相关键回落缺失）。Intel CPU 未覆盖，内核传感器键
  显示缺失，负载/频率等 Windows API 项仍有。
- GPU：NVIDIA（NVAPI 为主；整卡功耗与 PCIe 走 NVML，接受其 dll 私有驻留约 20MB）。
  AMD / Intel GPU 未覆盖，GPU 键全 `"0"`。
- 主板 SuperIO：仅 IT8696E（CHIP/VRM/电压/双风扇）。其他
  SuperIO 芯片未覆盖，主板键显示 `"--"`。
- PawnIO 可选：驱动缺失时内核传感器（CPU 温度/电压/功耗、
  主板、DIMM 温度）显示缺失，其余（GPU、内存、网卡、硬盘、
  帧指标）正常；状态灯经 `__pawnio_status` 提示。程序不安装
  驱动，只检测可用性；PawnIO 模块 .bin 以 `include_bytes!`
  嵌入 exe、只调用只读入口，许可声明见
  `native/resources/pawnio/NOTICE.md` 与同目录 `COPYING`
  （LGPL-2.1-or-later，随包分发）。
- 帧指标：进程内 ETW 会话（DXGI/D3D9 Present + DxgKrnl 队列
  事件），只统计前台窗口进程（主进程无帧时取子孙进程中帧数
  最多者），约 1 秒查询窗口；无帧或最新帧超过 2 秒回落 `"0"`。
  退出时停自己的 ETW 会话，不残留。

## 状态契约

- `AppState`（contract.rs）：设置、草稿（配色预览）、硬件快照、
  连接状态、天气、插座整机功耗（`plug_w`，None 显示 `--`）、
  60 点历史曲线、已分离卡片。
- 卡片 ID：`cpu/gpu/system/memory/network/storage/frames/uptime`
  （历史卡 palette kind 为 `history`，widget ID 为 `uptime`）。
  UPTIME 四项是 CPU 功耗 / GPU 功耗 / FPS / PLUG（米家插座
  cuco.plug.v3 整机功耗，局域网 miio 只读 siid11/piid2，3 秒一读，
  曲线量程 600W；token 读 vanward-remote 的
  `%APPDATA%\heater-remote\mijia.json` 按 MAC 匹配，只读不写）。

## 文件契约

- 不写 AppData / 注册表。所有用户数据落 exe 同目录 `config/` 三份 JSON（旧版散在 exe 旁的文件自动迁移进 `config/`）：
  - `settings.json`：`Settings`（contract.rs），配色字段单独
    容错；解析失败备份原文件为 `.bak` 后回默认，不覆盖用户配置。
  - `window-state.json`：主窗物理坐标 + 显示器名/偏移，
    三级回退恢复。
  - `widget-window-state.json`：8 种卡片的物理位置/尺寸/zoom/
    贴附字段。
- 写入：临时文件 + `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`
  原子替换；设置写入保留三方合并。窗口状态只在退出/用户操作
  时落盘，不定时刷盘。
- 平时不写磁盘：仅报错/panic 时往 exe 同目录
  `hwdash-error.log` 写一行。例外：用户主动运行
  `HWDash.exe --diag-disks` 诊断命令会写 `diag-disks.txt`
  并退出，不启动 UI。

## 窗口与渲染决策

- Win32 无边框窗口 + Direct2D 软件光栅到内存位图、分层窗口
  呈现，不创建 GPU 设备/交换链，显存占用为 0。
- 透明区鼠标行为定死：圆角外透明区 `HTTRANSPARENT` 点击穿透；
  面板背景/标题区拖动窗口，卡片区拖卡片（8 px 阈值后分离），
  边缘缩放；卡片拖回抽屉贴附，抽屉内拖动带磁性吸附。
- PerMonitorV2 manifest；`WM_DPICHANGED` 重算布局/字号；
  位置恢复处理负坐标与混合缩放。
- 全机单实例：`Global\` 命名互斥体在建窗/读配置前判定，
  持有到退出清理完成；同会话重复启动通知已有实例显示主窗后
  退出，其他会话直接退出。普通权限第二实例给已提权实例发
  消息可能被 UIPI 拦截，激活失败时接受直接退出。
- 托盘监听 `TaskbarCreated`，Explorer 重启后重注册。
- 设置窗口自绘控件；文本字段用原生 EDIT（输入法）。
- 窗口过程 `catch_unwind`，panic 写 `hwdash-error.log` 一行；
  release 保持 `panic=unwind`（abort 会让后台线程 panic
  杀整进程），不穿过 FFI。
- requireAdministrator：读硬件传感器与 ETW 帧采集需要。

## 构建

- 原生 crate 在 `native/`，独立构建：
  `cargo build --release --target x86_64-pc-windows-msvc`
- 依赖：`windows` 0.62（最小 feature 集）、`serde`/`serde_json`、
  `ureq`（native-tls）、`ferrisetw`（ETW 消费）。
- manifest（`native/app.manifest`）：requireAdministrator、
  PerMonitorV2、ComCtl32 v6、长路径；Windows 主机用 rc.exe 嵌入。
- 安装包：`native/installer/` NSIS perMachine，覆盖升级保留
  三份配置，卸载可选保留配置。包内含 HWDash.exe 与 PawnIO
  模块许可声明（NOTICE + COPYING）。
