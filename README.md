# HWDash

原生 Win32 硬件监控面板，跑在副屏上实时显示 CPU / GPU / 内存 / 网络 / 存储 / 帧指标。前端为 Rust 原生窗口 + Direct2D 软件光栅渲染，**不占用显存**，无 WebView2、无浏览器内核。

## 功能

- **监控卡片**：CPU（温度/电压/功耗/频率/负载/风扇）、GPU（核心与显存温度、电压/功耗/频率/PCIe/显存）、内存、网络（速率与累计流量）、存储（各盘温度与读写速率）、帧指标（FrameTime / GPU Busy / GPU Lat / CPU Busy）、UPTIME（CPU/GPU 功耗与 FPS 历史曲线）
- **卡片分离与贴附**：卡片可拖出主面板成为独立窗口，拖回抽屉自动贴附；抽屉内拖动带磁性吸附
- **主面板**：纵向/横向布局、滚轮缩放、托盘显隐、右键菜单（布局/主题/网卡/设置）
- **设置**：四套主题、卡片配色自定义、卡片改名、天气城市、网卡选择，草稿预览后保存/取消
- **天气与时钟**：标题栏显示天气、时钟、日期与连接状态灯
- **低占用**：软件渲染显存占用 0；实测主程序内存约 16 MB，sidecar 约 52 MB（PresentMon 约 6 MB）

## 运行要求

1. Windows 10/11 x64
2. **.NET 8 Runtime（x64）**：sidecar 为框架依赖发布，机器必须预装
3. PawnIO 驱动（可选）：缺少时部分 CPU 和主板传感器可能无法读取，面板状态灯会提示
4. 管理员权限：读取硬件传感器需要，程序启动时会请求提权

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
HWDash.exe            Rust 原生前端（native/）
  Win32 窗口 + Direct2D 软件光栅 → 内存位图 → 分层窗口呈现
  托盘、卡片拖放/贴附/吸附、设置窗口、配置读写
        │ HTTP localhost:7453（500ms 轮询）
hwdash-sidecar.exe    C# .NET 8 传感器服务（hwmon-sidecar/）
  LibreHardwareMonitorLib 读取 CPU/GPU/主板/内存/硬盘/网卡传感器
  PawnIO 驱动通信、PresentMon 帧指标采集
PresentMon64.exe      Intel PresentMon，帧时间/FPS 数据来源
```

- 前端与 sidecar 同目录部署，sidecar 由前端拉起并守护（崩溃自动重启、父进程退出自清理）
- 锁屏或全部窗口隐藏时暂停轮询，恢复后立即刷新
- 单实例运行，重复启动会激活已有窗口

## 从源码构建

前置：Rust 工具链（MSVC target）、.NET 8 SDK、NSIS（打安装包时）。

```powershell
# 一键构建：前端 + sidecar + 安装包，产物在 native\dist-native\ 与 native\installer\
powershell -ExecutionPolicy Bypass -File native\build-release.ps1
```

分别构建：

```powershell
cd native && cargo build --release --target x86_64-pc-windows-msvc
cd hwmon-sidecar && powershell -ExecutionPolicy Bypass -File .\build.ps1
```

## 仓库结构

```
native/           Rust 原生前端（窗口、渲染、卡片、设置、配置）
  resources/      PresentMon 与许可文本
  installer/      NSIS 安装脚本
hwmon-sidecar/    C# 传感器服务
tests/            sidecar 内存回归测试
docs/migration/   数据契约与验收清单
scripts/          资源占用测量脚本
```

## 致谢

- [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) — 硬件传感器读取
- [PresentMon](https://github.com/GameTechDev/PresentMon) — 帧指标采集（许可文本随包附带）
- [PawnIO](https://pawnio.eu/) — 内核驱动通信
