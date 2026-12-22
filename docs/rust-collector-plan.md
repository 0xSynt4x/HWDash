# HWDash Rust 采集层计划（替代 C# sidecar + LHM）

> **状态：已完成（0.6.0）。** 本计划全部阶段已实施：采集层内嵌为
> 后台线程（`native/src/collector.rs`），帧指标走进程内 ETW
> （`native/src/frames.rs`），C# sidecar / LibreHardwareMonitor /
> PresentMon / .NET 依赖已删除，用户机器（9800X3D + RTX 5070 Ti +
> IT8696E）已与旧 sidecar 逐键对照对齐。本文保留为设计记录；
> 当前键名/格式/覆盖口径以 `docs/contracts.md` 为准，验收状态见
> `docs/acceptance.md`。下文的阶段与建议均为实施当时的计划表述。

目标：单 exe。前端现有 Rust 原生窗口不变，采集层内嵌为后台线程，
直接产出与旧 sidecar `/api/hardware` 相同的键值快照（字符串值、键序不变），
卡片层零改动。先服务用户机器：Ryzen 7 9800X3D、RTX 5070 Ti、
Gigabyte X870 AORUS ELITE WIFI7（ITE IT8696E）。架构按芯片/厂商查表扩展。

参考来源（多参考现成实现，不重复造轮子；只借鉴接口用法/结构/寄存器事实，
不复制 AGPL 代码文本）：
- Argus（AGPL-3.0）：PawnIO 封装结构、SMU 表布局、NVML 动态绑定方式
- PawnIO.Modules 0.2.12（LGPL-2.1-or-later）：签名模块随包分发
- LibreHardwareMonitor：IT87xx 等 SuperIO 寄存器表与分压系数
- LACT：NVAPI 电压（ClientVoltRailsGetStatus）用法
- AMD OSRR、Linux k10temp、NVML 文档
- 成熟 crate 优先：NVML 绑定 crate、ETW 用 ferrisetw（后续阶段），
  不手写已有轮子
现有键语义以 `docs/contracts.md` 为准（实施时对照旧
sidecar 的 MapSensors，sidecar 已删除）。

## 1. PawnIO 用户态接口

- 驱动由官方安装器装好（用户机器已有）；本程序不装驱动、不写注册表，
  只检测可用性，缺失时状态灯显示 PawnIO（与现在一致）。
- 设备路径：`\\?\GLOBALROOT\Device\PawnIO`，CreateFileW 读写打开，
  共享读/写/删除，OPEN_EXISTING。打开失败 = 驱动不可用。
- 两个 IOCTL（设备类型 41394）：
  - LOAD = `(41394<<16)|(0x821<<2)`：输入为签名模块 .bin 全文，
    无输出。每个模块一个独立句柄（打开设备→LOAD 一次），
    句柄关闭即卸载。模块必须用官方签名版，自行编译的模块会被拒。
  - EXECUTE = `(41394<<16)|(0x841<<2)`：输入 = 32 字节 NUL 填充的
    函数名（如 `ioctl_read_msr`）+ 若干 u64 参数格；输出 = u64 数组，
    返回字节数必须与预期一致才算成功。常规函数参数 ≤2 格、
    输出 ≤512 格；SMBus 传输是例外（4 格输入）。
- 模块 .bin 用 include_bytes! 嵌入 exe（每个几 KB~几十 KB），
  不落盘。需要用到的模块：
  - `AMDFamily17.bin`：Zen MSR/SMN 读取（ioctl_read_msr / ioctl_read_smn）
  - `RyzenSMU.bin`：SMU PM 表（ioctl_resolve_pm_table /
    ioctl_update_pm_table / ioctl_read_pm_table）
  - `LpcIO.bin`：SuperIO（ioctl_select_slot / ioctl_find_bars /
    ioctl_superio_inb/inw/outb / ioctl_pio_inb/outb）
  - 内存温度：SmbusPIIX4.bin / SmbusI801.bin（DDR5 SMBus，已实施）；
    IntelMSR.bin、IntelPCHThermal.bin 未引入（Intel CPU 未覆盖）
- 并发协调：SMN 选择器与 SuperIO 总线要与其他监控软件互斥，
  用全局命名互斥体（PCI/SMBus 惯例名）短超时抢占，抢不到跳过本轮采样，
  不阻塞面板。SMU 邮箱偶发拒绝（ERROR_INTERNAL_ERROR 1359）时
  延时 10ms 重试一次。
- 只读原则：只调用读函数，绝不调用模块的写 MSR/PWM/风扇曲线入口。
- Argus 封装位置（参考）：`crates/argus-service/src/sensors/cpu.rs`
  的 Module 类型（open/read/call 三层），模块文件在
  `crates/argus-service/vendor/pawnio/`，清单与哈希在同目录 manifest.json。

## 2. 各传感器数据路径

### CPU（9800X3D，Zen 5）

- 温度 TCPU：SMN 温度寄存器（Tctl/Tdie）经 AMDFamily17 模块读，
  或 SMU PM 表封装温度；优先封装温度。注意 X3D 的 Tctl 偏移校正。
- 电压 VCPU：SMU PM 表 SVI3 遥测字段（实测电压与 VID 分开），
  按 SMU 表版本精确匹配偏移。9800X3D 对应 Zen 5 表版本
  （Argus 已知表含 0x621202 / 0x620205 / 0x620105 等，
  实施时先读表版本再选布局，未知版本只给基础读数不套相邻布局）。
- 功耗 PCPUPKG：AMD 能量计数器 MSR 差分（封装能量），
  或 PM 表 PPT 字段；能量计数器不依赖表版本，优先它。
- 频率 SCPUCLK / SCPUCLKEFF：APERF/MPERF MSR 差分算有效频率，
  逐核读需绑线程亲和性（SetThreadGroupAffinity）；或 PM 表每核频率字段。
  整体频率取活跃核均值/最高，与现 sidecar 口径对齐时实测校准。
- 负载 SCPUUTI / SCPUMAX：Windows 性能计数或空闲周期计数
  （NtQuerySystemInformation / PDH Processor Information），无需驱动。
- 每核温度/功耗（当前面板未显示，可选）：PM 表每核槽位，
  禁用核槽位要跳过。

### GPU（RTX 5070 Ti，NVML）

- 动态加载 `nvml.dll`（System32，驱动自带），GetProcAddress 取函数，
  加载失败则 GPU 卡显示 --。Argus 在
  `crates/argus-core/src/hardware/nvml.rs` 等文件里动态绑定。
- 需要的函数：nvmlInit、nvmlDeviceGetCount、nvmlDeviceGetHandleByIndex、
  nvmlDeviceGetPciInfo（匹配适配器）、nvmlDeviceGetUtilizationRates（负载）、
  nvmlDeviceGetPowerUsage（功耗）、nvmlDeviceGetPcieThroughput（PCIe 收发）、
  nvmlDeviceGetFieldValues（温度/显存温度/频率/风扇等字段值批量读）、
  nvmlDeviceGetMarginTemperature（显存温度余量，可选）。
- 显存占用/空闲：NVML 内存信息或 DXGI 查询本地显存预算与用量。
- GPU 电压 VGPU1：NVML 不提供，走 NVAPI ClientVoltRailsGetStatus
  （nvapi_QueryInterface 0x465F9BCF，LACT 已有现成用法可参考，
  结构体 76 字节、电压 µV），GPU 阶段与 NVML 一起实现。

### 内存 / 网卡 / 硬盘（Windows API，无驱动）

- 内存 SUSEDMEM/SFREEMEM：GlobalMemoryStatusEx。
- 网卡 SNIC*：GetIfTable2 / IP Helper 接口表差分算速率与累计，
  适配器枚举与现 sidecar 的 NIC 索引语义对齐；IP 用 GetAdaptersAddresses。
- 硬盘 SDISK*/TDISK*：存储 IOCTL（温度、健康日志）、
  PDH PhysicalDisk 计数算读写速率、卷映射取盘符、型号走存储属性查询。
  NVMe 温度优先 Windows 温度查询，失败读健康日志。
- 系统 SUPTIME：GetTickCount64。SPRIIPADDR：GetAdaptersAddresses 取主 IP。

### 主板 SuperIO（IT8696E，需补）

- 通道：LpcIO 模块。流程：ioctl_select_slot 选槽（端口 0x2e/0x4e）、
  按厂商进配置模式（ITE 在 0x2e 用 0x87,0x01,0x55,0x55 解锁序列）、
  读芯片 ID 寄存器 0x20（inw）、ioctl_find_bars 找 HWM 基址、
  之后 ioctl_superio_inb/inw/outb 读写 HWM 寄存器；
  或直接 ioctl_pio_inb/outb 访问基址+偏移。
- Argus 现状（`sensors/cpu/board.rs`）：只支持 Nuvoton NCT6779/679x
  与 ITE IT8728F（仅风扇），电压/温度只适配了一块 ROG X670E-A。
  IT8696E 不在名单，需自补：
  - 芯片 ID 识别（IT8696E 的 ID 值与版本寄存器，查 LHM 的
    IT87xx 驱动表确认，属寄存器事实）
  - HWM 寄存器表：温度通道、电压通道（分压系数按技嘉 X870 板级接线，
    现 sidecar 用编号布局 Voltage#1 / Temperature#2,#5 / Fan#1,#2
    对应 Vcore/CHIP/VRM/CPU风扇/机箱风扇，映射沿用这一已验证结论）
  - 风扇转速：16 位计数寄存器换算 RPM（IT87xx 通用公式，
    含分频位处理）
  - 电压换算：ADC 原始值 × 分压比，系数以与 sidecar 同机对照校准
- 读写纪律：读前保存、读后恢复配置寄存器选择器与监控使能位，
  不改 PWM、不改风扇曲线；总线互斥同 §1。

## 3. 现有键逐项映射

固定键（41 个量级）与动态键（SDISK1..8*、SNIC1..n*）映射如下。
「源」列：PawnIO=驱动模块，NVML，Win=Windows API，ETW=帧采集（§4）。

| 键 | 含义 | Rust 数据源 | 状态 |
| --- | --- | --- | --- |
| TCPU | CPU 温度 | PawnIO SMN/SMU | 有源 |
| SCPUUTI / SCPUMAX | CPU 负载/最高核负载 | Win 性能计数 | 有源 |
| SCPUCLK / SCPUCLKEFF | CPU 频率/有效频率 | PawnIO APERF/MPERF 或 PM 表 | 有源，口径需校准 |
| VCPU | CPU 电压 | PawnIO SMU SVI3 | 有源，依赖表版本 |
| PCPUPKG | CPU 封装功耗 | PawnIO 能量计数器 MSR | 有源 |
| TCHIP / TVRM | 主板/VRM 温度 | PawnIO LpcIO IT8696E | 需补寄存器表 |
| FCPU / FCHA1 | CPU/机箱风扇 | PawnIO LpcIO IT8696E | 需补寄存器表 |
| TGPU1 / TGPU1MEM | GPU/显存温度 | NVML FieldValues | 有源 |
| SGPU1UTI | GPU 负载 | NVML UtilizationRates | 有源 |
| SVMEMUSAGE | 显存占用率 | NVML/DXGI | 有源 |
| SGPU1CLK / SGPU1MEMCLK | GPU/显存频率 | NVML FieldValues | 有源 |
| PGPU1 / PGPU1CORE | GPU 功耗 | NVML PowerUsage | 有源（core 分项可能无） |
| SPCIE1RX / SPCIE1TX | PCIe 收发 | NVML PcieThroughput | 有源 |
| VGPU1 | GPU 电压 | NVAPI ClientVoltRailsGetStatus（0x465F9BCF） | 有源，参考 LACT |
| DGPU1 / DGPU1GPU2 | GPU 风扇 1/2 | NVML FieldValues | 有源 |
| SUSEDVMEM / SFREEVEM | 显存已用/空闲 | NVML/DXGI | 有源 |
| SUSEDMEM / SFREEMEM | 内存已用/可用 | Win GlobalMemoryStatusEx | 有源 |
| SUPTIME | 系统运行时间 | Win GetTickCount64 | 有源 |
| SPRIIPADDR | 主 IP | Win GetAdaptersAddresses | 有源 |
| SRTSSFPS | FPS | ETW（§4） | 已实施 |
| SFRAMETIME | 帧时间 | ETW | 已实施 |
| SGPUBUSY / SGPULATENCY / SCPUBUSY | GPU忙/延迟/CPU忙 | ETW DxgKrnl 队列事件 | 已实施，见 §4 |
| SDISK{1..8}NAME/LETTER/R/W、TDISK{1..8} | 硬盘型号/盘符/读写/温度 | Win 存储 IOCTL + PDH | 有源 |
| SNIC{1..n}NAME/DLRATE/ULRATE/TOTDL/TOTUL | 网卡名/速率/累计 | Win GetIfTable2 | 有源 |
| __pawnio_status / __admin | 状态灯 | 驱动打开结果 / 令牌提权检查 | 有源 |

存疑：PGPU1CORE 分项、SCPUCLKEFF 口径。处理原则：读不到的键
保持缺失口径，前端已按 -- 显示，不编造。

## 4. PresentMon 替代（ETW 帧采集，已实施）

- 原理：ETW 实时会话订阅 Microsoft-Windows-DxgKrnl 与 DXGI/D3D9
  Present 事件，按进程过滤前台游戏，Present 时间戳差分得
  FrameTime/FPS；GPU Busy/Latency 需再订阅 DxgKrnl 队列/翻转事件
  做帧生命周期拼装（PresentMon 的核心复杂度在此）。
- Rust 生态：ferrisetw 可做 ETW 消费（StartTrace/EnableTraceEx2/
  ProcessTrace 封装）；已有 Rust 项目用 ETW 做 FPS
  （如 stutter-watch、OpenFPS、PulseTray 的前台帧计数），
  但多为 FPS/FrameTime 级别，GPU Busy/Latency/CPU Busy
  四项全拼装的公开实现基本只有 PresentMon 本身。
- 复杂度评估：FPS+FrameTime 中等（事件订阅+进程过滤+差分）；
  四项全量高（多 provider 事件关联、翻转队列模型、不同
  API/呈现模式分支），且需管理员权限（现有 manifest 已满足）。
- 实施结果：ETW 自研已完成四项全量（FPS/FrameTime/GPU Busy/
  GPU Latency/CPU Busy），PresentMon64.exe 已从包中删除，
  真正单 exe。

## 5. 分阶段实施计划（全部完成）

每阶段独立验证：新采集层与 sidecar 并行跑，同一时刻快照逐键对照
（温度 ±1°C、功耗 ±5%、频率 ±2%、风扇 ±3% 为对齐标准），
对齐一项切换一项，sidecar 保留到全部切换完成。

1. **骨架**：采集线程 + 快照结构（同键序字符串值）+ PawnIO Module
   封装（LOAD/EXECUTE）+ 驱动缺失状态灯。验证：能打开设备、
   加载 AMDFamily17/RyzenSMU/LpcIO 三个模块并读到任意寄存器。
2. **Windows API 项**：内存、网卡、硬盘、uptime、IP、CPU 负载。
   验证：与 sidecar 同机对照全对齐。
3. **GPU**：NVML 动态加载 + NVAPI 电压，全部键。验证：对照 sidecar。
4. **CPU**：SMN 温度、能量功耗、APERF/MPERF 频率、SMU 表版本
   识别与 SVI3 电压。验证：负载/待机两态对照，表版本未知时降级路径。
5. **主板 IT8696E**：LpcIO 识别、HWM 寄存器表、温度/电压/风扇换算，
   分压系数同机校准。验证：CHIP/VRM/电压/双风扇与 sidecar 对照。
6. **切换**：前端改读内嵌采集快照，删除 sidecar 拉起/守护/HTTP 轮询，
   打包去掉 hwdash-sidecar.exe 与 .NET 8 Runtime 要求，README/AGENTS 同步。
7. **ETW 帧采集**：FPS/FrameTime 与 GPU Busy/Latency/CPU Busy
   四项全量拼装完成，去掉 PresentMon64.exe，真正单 exe。

扩展性：CPU 按厂商/家族分派（AMD SMU 表查表已实施，Intel MSR
路径未做）、GPU 按厂商分派（NVML/NVAPI 已实施，AMD/Intel GPU
未做）、SuperIO 按芯片 ID 查表（仅 IT8696E，NCT679x/IT87xx
未做）。未知/未覆盖硬件一律显示缺失，不套用相邻型号布局。
