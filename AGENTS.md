# AGENTS.md —— HWDash

> AI 每次会话自动加载。**只放「开工前必须知道的」**。

## 项目

- **原生 Win32 硬件监控面板**（Rust `native/`），跑在副屏上。Direct2D 软件光栅渲染到内存位图、分层窗口呈现，不占显存，无 WebView2。
- **`hwmon-sidecar/`**（C# .NET 8）走 LibreHardwareMonitorLib **0.9.6**，通过 HTTP `localhost:7453` 暴露传感器数据；PresentMon 采帧指标。
- sidecar 为**框架依赖单文件**，目标机必须预装 **.NET 8 Runtime（x64）**。裁剪发布（PublishTrimmed）实机验证会弄坏 LHM，不要用。

## 铁律

- **不写 AppData / 注册表** —— 所有用户数据落 **exe 同目录**：`settings.json`、`window-state.json`、`widget-window-state.json`。配置原子写、损坏备份、逐字段容错。
- 前端与 sidecar 同目录部署；sidecar 由前端拉起守护，退出时清理 PresentMon ETW 会话 `hwdash-fps`。
- 单实例、PerMonitorV2 DPI、requireAdministrator（读传感器需要）。
- 卡片 ID：`cpu/gpu/system/memory/network/storage/frames/uptime`（历史卡 palette kind 为 `history`，widget ID 为 `uptime`）。UPTIME 三项是 CPU 功耗 / GPU 功耗 / FPS。
- sidecar 键名以 `docs/migration/contracts.md` 为准，不要编造字段；`SFREEVEM` 拼写是历史遗留，不要改。

## 构建

- 前端：`cd native && cargo build --release --target x86_64-pc-windows-msvc`
- sidecar：`hwmon-sidecar\build.ps1`（框架依赖发布到 `native\dist-native`）
- 一键打包：`native\build-release.ps1`（含 NSIS 安装包）
- PresentMon 与许可文本在 `native/resources/`，图标 `native/icon.ico`
- 验证：`cargo fmt && cargo check --target x86_64-pc-windows-msvc && cargo test`

## 版本约定

- 版本号唯一来源是 `native/Cargo.toml` 的 `version`，安装脚本与 CI 产物命名都读它，不要在别处写死。
- 发版时递增：修复 +0.0.1（0.5.0 → 0.5.1），新功能 +0.1.0，破坏性变更 +1.0.0；同步更新 `native/installer/HWDash.nsi` 的 VERSION 与 `CHANGELOG.md` 新条目。
- 用 `scripts/bump-version.ps1 -Patch|-Minor|-Major` 一键完成三处修改，不要手动逐个改。
- CI 每次 main 构建覆盖发布到 native-preview 预发布；正式发版打 tag `v<版本>`。
