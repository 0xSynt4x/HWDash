# HWDash

放在副屏上的硬件监控面板：CPU、GPU、内存、网络、存储、帧指标，一眼看全。

Rust 单 exe，软件渲染**不占显存**，无 WebView2、无 .NET、无 sidecar；平时不写磁盘。

## 下载

[Releases](https://github.com/0xSynt4x/HWDash/releases/latest) 里有安装包和便携包（解压即用）。

## 功能

- CPU / GPU 温度、电压、功耗、频率、负载、风扇；内存与内存条温度；网速与累计流量；各盘温度与读写速率；FPS 与帧指标；功耗/FPS 历史曲线
- 卡片可拖出主面板单独放，拖回自动贴附；主面板纵/横布局、滚轮缩放、托盘显隐
- 四套主题、卡片配色与改名、天气与时钟

## 运行要求

- Windows 10/11 x64，管理员权限（读传感器与帧指标需要，启动时会请求）
- 内核传感器靠 PawnIO 驱动：设置里打开「内核传感器」开关即自动安装，不用手动装；装不上时相关读数显示缺失，其余正常
- 配置都在 exe 同目录的 `config/` 里，不写注册表和 AppData；删掉 `config/` 即恢复默认

## 硬件覆盖

按作者自己的机器做的：**AMD Zen CPU、NVIDIA GPU、IT8696E 主板**读得全；内存条温度、网卡、硬盘、帧指标与品牌无关。Intel CPU、AMD/Intel GPU、其他主板芯片未覆盖，对应读数显示缺失，不会编造数值。

## 欢迎 PR

- **适配你的硬件**：按 [docs/porting.md](docs/porting.md) 跑诊断、加数据路径、实机对照验证，成功后欢迎提 PR，让同硬件的人开箱可用
- **增加皮肤/布局**：在现有前端内加主题配色或改卡片布局，见 [docs/skins.md](docs/skins.md)

两份文档末尾各有一段可直接丢给 AI 编程助手的 prompt。换 UI 框架、前后端分离不收 PR，欢迎在自己的 fork 里做；既定规范（零落盘、2Hz 上限、机械盘保护等）见 [docs/design-decisions.md](docs/design-decisions.md)。

## 从源码构建

```powershell
cd native && cargo build --release --target x86_64-pc-windows-msvc
```

打安装包（需 NSIS）：`powershell -ExecutionPolicy Bypass -File native\build-release.ps1`

## 致谢与许可

- [PawnIO](https://pawnio.eu/) 内核驱动通信；随包模块为 LGPL-2.1-or-later，声明见 `native/resources/pawnio/NOTICE.md`
- Digital-7 Mono 字体嵌入 exe 显示数字，声明见 `native/resources/fonts/NOTICE.md`
- 寄存器布局参考 LibreHardwareMonitor 与 Argus 的公开资料（未复制代码）；帧指标逻辑对照移植自 PresentMon（MIT）
