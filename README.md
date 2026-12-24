# HWDash

原生 Win32 硬件监控面板，跑在副屏上实时显示 CPU / GPU / 内存 / 网络 / 存储 / 帧指标。**单 exe**：Rust 原生窗口 + Direct2D 软件光栅渲染，**不占用显存**，无 WebView2、无浏览器内核；传感器采集内嵌在同一进程，无 sidecar、无 .NET 依赖。

## 下载

正式版在 [Releases](https://github.com/0xSynt4x/HWDash/releases/latest)：`HWDash_<版本>_x64-setup.exe` 为安装包，`HWDash_<版本>_portable.zip` 为便携包（解压即用）。

## 功能

- **监控卡片**：CPU（温度/电压/功耗/频率/负载/风扇）、GPU（核心与显存温度、电压/功耗/频率/PCIe/显存）、内存（含 DDR5 内存条温度）、网络（速率与累计流量）、存储（各盘温度与读写速率）、帧指标（FrameTime / GPU Busy / GPU Lat / CPU Busy）、UPTIME（CPU/GPU 功耗与 FPS 历史曲线）
- **卡片分离与贴附**：卡片可拖出主面板成为独立窗口，拖回抽屉自动贴附；抽屉内拖动带磁性吸附
- **主面板**：纵向/横向布局、滚轮缩放、托盘显隐、右键菜单（布局/主题/网卡/设置）
- **设置**：四套主题、卡片配色自定义、卡片改名、天气城市、网卡选择，草稿预览后保存/取消
- **天气与时钟**：标题栏显示天气、时钟、日期与状态灯
- **低占用**：软件渲染显存占用 0；平时不写磁盘，仅报错时往 exe 同目录 `hwdash-error.log` 写一行

## 运行要求

1. Windows 10/11 x64
2. 管理员权限：读取硬件传感器与帧指标需要，程序启动时会请求提权
3. PawnIO 驱动：官方安装器已嵌入 HWDash.exe（未修改，构建时下载并校验 SHA-256），设置里打开「内核传感器」开关时自动静默安装（驱动已装默认开、未装默认关），无需手动装。安装失败时内核传感器显示缺失、其余采集正常。卸载 HWDash 不移除 PawnIO（共享驱动）

无需预装 .NET Runtime 或其他运行时。

## 硬件覆盖

| 部件 | 覆盖 | 数据路径 |
| --- | --- | --- |
| CPU | AMD Zen（SMN/SMU 表精确匹配）；Intel 未覆盖 | PawnIO 直读 + Windows API（负载/频率） |
| GPU | NVIDIA；AMD/Intel 未覆盖 | NVAPI 全量 |
| 主板 | IT8696E（CHIP/VRM/电压/风扇）；其他 SuperIO 未覆盖 | PawnIO LpcIO |
| 内存 | 占用 + DDR5 内存条温度 | Windows API + SMBus |
| 网卡 / 硬盘 | 速率/累计流量；NVMe/SATA SMART 温度与读写速率 | Windows API / 存储 IOCTL |
| 帧指标 | 前台进程 FPS 与四项帧指标 | 进程内 ETW 会话 |

未覆盖的硬件对应读数显示缺失，不会套用相邻型号的布局编造数值。

## 适配你的硬件、增加皮肤（欢迎 PR）

当前覆盖范围以作者机器为准，但**欢迎 Pull Request**，两条路都行：

- **硬件适配**：在 Intel CPU、AMD/Intel GPU 或其他 SuperIO 主板上想读全传感器，按 [docs/porting.md](docs/porting.md) 适配：先跑 `--diag` 看识别与缺口，再按缺口加数据路径（IntelMSR / ADLX / SuperIO 寄存器表），并与 HWiNFO 实机对照验证。验证通过后欢迎提 PR 回主线，附 diag 关键段与对照结论，让同硬件的人开箱可用。
- **皮肤与前端**：采集层与界面之间隔着一份快照契约（[docs/contracts.md](docs/contracts.md)），加一套主题配色只改三处，卡片布局/样式、乃至整个换前端也换得动。做法、合入条件与 PR 要求见 [docs/skins.md](docs/skins.md)。

两份文档末尾各附一段可直接丢给 AI 编程助手的 prompt，把仓库交给你的 AI 就能动手。适配与换肤都不得违背 [docs/design-decisions.md](docs/design-decisions.md) 的既定规范（单 exe、软件渲染显存 0、零落盘、2Hz 上限、机械盘双击刷新、传感器不编造、PawnIO 开关安装）；违背规范的方案欢迎在自己的 fork 里做，默认不合入主线。

## 使用

下载便携包解压到任意目录，运行 `HWDash.exe` 即可；或运行安装包（perMachine，默认装到 `Program Files\HWDash`）。

所有配置都落在 exe 同目录，不写注册表和 AppData：

| 文件 | 内容 |
| --- | --- |
| `settings.json` | 主题、布局、缩放、配色、天气城市、网卡等设置 |
| `window-state.json` | 主窗口位置与尺寸 |
| `widget-window-state.json` | 分离卡片的位置、尺寸与贴附状态 |

删除这三份文件即恢复默认。覆盖升级时它们不会被覆盖。

## 架构

```
HWDash.exe            Rust 单 exe（native/）
  Win32 窗口 + Direct2D 软件光栅 → 内存位图 → 分层窗口呈现
  托盘、卡片拖放/贴附/吸附、设置窗口、配置读写
  内嵌采集层（后台线程，500ms 快照）：
    PawnIO 直读（AMD CPU SMN/SMU、IT8696E 主板、DDR5 SMBus）
    NVAPI（NVIDIA GPU）
    Windows API（内存/网卡/硬盘 SMART/CPU 负载）
    ETW 会话（帧指标）
```

- 锁屏或全部窗口隐藏时暂停采集，恢复后立即刷新
- 单实例运行，重复启动会激活已有窗口
- 数据键名/格式契约见 [docs/contracts.md](docs/contracts.md)

## 从源码构建

前置：Rust 工具链（MSVC target）；打安装包另需 NSIS。

```powershell
cd native && cargo build --release --target x86_64-pc-windows-msvc
```

一键打包（构建 + NSIS 安装包，产物在 `native\dist-native\` 与 `native\installer\`）：

```powershell
powershell -ExecutionPolicy Bypass -File native\build-release.ps1
```

## 仓库结构

```
native/           Rust 单 exe（窗口、渲染、卡片、设置、配置、采集层）
  resources/      PawnIO 签名模块与许可声明
  installer/      NSIS 安装脚本
docs/             数据契约、设计决策、硬件适配与皮肤指南、验收状态、采集层设计记录
scripts/          版本递增与资源占用测量脚本
```

## 致谢与许可

- [PawnIO](https://pawnio.eu/) — 内核驱动通信；随包嵌入的 PawnIO.Modules 签名模块为 LGPL-2.1-or-later，声明与许可证全文见 `native/resources/pawnio/NOTICE.md` 与同目录 `COPYING`，随包分发
- Digital-7 Mono 字体（Sizenko Alexander / Style-7）嵌入 exe 用于数字显示；freeware 许可（freeware 软件使用须署名、允许 embedding），声明与原许可见 `native/resources/fonts/NOTICE.md`，随包分发
- 传感器寄存器布局参考了 LibreHardwareMonitor 与 Argus 的公开资料（未复制其代码）；帧指标 ETW 处理与聚合逻辑对照移植自 PresentMon（MIT，声明见 `native/resources/presentmon/NOTICE.md`）
