# AGENTS.md —— HWDash

> AI 每次会话自动加载。**只放「开工前必须知道的」**。
> 本机环境细节、部署路径、踩坑过程在 `.workbuddy-ai/memory/`（见文末）。

## 一、这是什么项目

- **Tauri v2 桌面应用**（Rust `src-tauri/` + React/TS `src/`）—— 硬件监控面板，跑在副屏上。
- **`hwmon-sidecar/`**（C# .NET 8）走 LibreHardwareMonitorLib **0.9.6**，通过 HTTP 暴露传感器数据。
- 仓库 `0xSynt4x/HWDash`。

## 二、🔴 铁律

**数据落盘**

- **不写 AppData / LOCALAPPDATA** —— 所有用户数据落 **exe 同目录**：`settings.json`（设置）、`window-state.json`（窗口位置）、`webview-data/`（WebView2 数据目录，靠 `WebviewWindowBuilder::data_directory()` 传绝对路径）。
- ⇒ 窗口必须**手动建**（`tauri.conf.json` 里 `app.windows = []`），窗口 label 固定 **`main`**（托盘依赖它）。
- **窗口状态不用官方 `tauri-plugin-window-state`** —— 它写死 `app_config_dir()`，与「不写 AppData」冲突。

**权限与安装**

- **必须管理员运行** —— `build.rs` 注入 `requireAdministrator` manifest（读 CPU 温度 / 主板 SuperIO 必需）。
- **安装模式 per-machine**（`bundle.windows.nsis.installMode = "perMachine"`）。

**传感器读取（最容易踩）**

- **LHM 取传感器必须递归 `SubHardware`** —— `Hardware.Update()` 不级联，`Motherboard` / `SuperIO` 的数据全在 `SubHardware[]` 里，只读顶层等于没读。
- **PawnIO 是 LHM 0.9.4+ 的内核驱动依赖**（替代被拉黑的 WinRing0）—— LHM 不捆绑、不自动安装。Sidecar 启动时通过 LHM 检测 PawnIO，并在 `/api/hardware` 返回 `__pawnio_status`；缺失时 UI 状态灯变黄，悬停提示安装驱动并重启，CPU 与主板部分传感器可能缺失。
- **FPS（`SRTSSFPS`）和帧指标由 PresentMon 采集** —— sidecar 启动随安装包发布的 `PresentMon64.exe`，通过 ETW 观察呈现事件并按前台窗口及其后代进程筛选。`SRTSSFPS` 是前端沿用的字段名，当前实现不读取 RTSS 共享内存。PresentMon 子进程须绑定 Job Object，并使用独立 ETW session 名 `hwdash-fps`。
- **主板通用编号映射只用于已验证的 Gigabyte X870 AORUS ELITE WIFI7**。其他型号按语义名称匹配传感器，未知编号显示 `--`。
- **sidecar 的 HTTP 只认 `localhost`** —— `HttpListener` 前缀写死 `http://localhost:PORT/`，用 `127.0.0.1` 访问会失败。

## 三、怎么干活

**构建**

- 前端 + Rust + 打包：`npm run tauri -- build`（项目根）
- sidecar 重新发布：在 `hwmon-sidecar/` 执行 `powershell -ExecutionPolicy Bypass -File .\build.ps1`。脚本发布 win-x64 自包含 sidecar，并生成 Tauri externalBin 需要的 `hwdash-sidecar-x86_64-pc-windows-msvc.exe`。
- `src-tauri/resources/PresentMon64.exe` 与两份许可文本由 Tauri 资源配置放到 sidecar 同目录。发布安装包时随应用一同打包。

**改 sidecar 后要同步两处**

- `src-tauri/binaries/hwdash-sidecar.exe`
- `hwdash-sidecar-x86_64-pc-windows-msvc.exe`（Tauri externalBin 命名）
- sidecar 是框架依赖单文件，目标机必须预装 .NET 8 Runtime（x64）。检查更新时核对 sidecar exe 的 SHA-256。

**验证 sidecar 改动** —— 用技能 `hwdash-sidecar-verify`：独立端口起测试实例，**不动生产文件、不抢生产端口**。

## 四、详细记忆在哪

- 🔴 **长期记忆** —— `.workbuddy-ai/memory/MEMORY.md`（约 4KB，结论 + 约定）。
  **本机环境细节（实际安装路径、多屏分辨率、覆盖部署步骤）都在这里**，开工前先读。
- **每日工作日志** —— `.workbuddy-ai/memory/2026-10-03.md`（v0.3.0 从 AIDA64 换 sidecar 的全过程）、`2026-10-05.md`。
- ⚠️ 这套记忆目录**不会自动加载**，需要时手动读。
