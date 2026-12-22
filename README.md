
[中文](https://github.com/0xSynt4x/HWDash/blob/main/README.md)  [english](https://github.com/0xSynt4x/HWDash/blob/main/README-en.md)
# HWDash

HWDash 是基于 Tauri、React 和 Vite 的 Windows 硬件监控面板。应用通过随程序运行的 LibreHardwareMonitor sidecar 读取 CPU、GPU、内存、网络、磁盘和主板传感器，并由随包提供的 PresentMon 采集 FPS 与帧时间数据。

<img width="260" height="962" alt="image" src="https://github.com/user-attachments/assets/ff9ac4fa-e62c-4f2e-b0e8-bfdc8ba65832" />
<img width="260" height="966" alt="image" src="https://github.com/user-attachments/assets/e45d570c-adac-42cd-9017-3f54231868bb" />
<img width="261" height="964" alt="image" src="https://github.com/user-attachments/assets/985783b8-e47d-4f2c-b9f6-add6a70677e9" />


## 当前项目特性

- 实时读取 CPU、GPU、内存、网络、磁盘和主板传感器
- 使用 PresentMon 采集前台应用 FPS 与帧指标
- 展示 CPU、GPU、RAM、网络等核心监控模块
- 内置功耗和 FPS 动态曲线
- 全局 7 段数码管字体（Digital-7 Mono），数字读数清晰
- 支持深色、浅色、Tesla、Ferrari 四种主题
- 支持纵向和横向两种布局，滚轮缩放（0.3×–3×）
- 设置以便携模式持久化为 `settings.json`（与 exe 同目录），可直接复制到 U 盘使用
- 系统托盘常驻：左键唤出窗口，右键菜单提供显示/退出
- 集成动态天气图标与时间显示，天气数据来自腾讯天气服务
- 透明无边框窗口，适合做副屏常驻监控面板

## 技术栈

- Tauri 2
- React 19
- Vite 7
- TypeScript
- Tailwind CSS 4
- Rust

## 运行方式

### 前置条件

安装版运行要求：

1. Windows 10/11 x64
2. .NET 8 Runtime（x64）：sidecar 为框架依赖发布，机器必须预装
3. PawnIO 可选驱动。缺少时应用会提示，部分 CPU 和主板传感器可能无法读取

原生版前端不再需要 Microsoft Edge WebView2 Runtime。

从源代码构建还需要 Node.js 18+、Rust 工具链、Windows C++ Build Tools 和 .NET 8 SDK。

### 安装依赖

```bash
npm install
```

在 `hwmon-sidecar/` 目录发布自包含 sidecar：

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

### 开发模式

```bash
npm run tauri dev
```

### 构建桌面应用

```bash
npm run tauri build
```

构建产物默认位于 `src-tauri/target/release/bundle/nsis/`。

## 数据来源

硬件传感器由 LibreHardwareMonitor sidecar 采集，FPS 与帧指标由 PresentMon 通过 ETW 采集。PresentMon 随安装包发布。

PawnIO 缺失或硬件没有暴露某项传感器时，相应读数可能显示缺失。

## 项目结构

```text
src/
  components/    React UI 组件与监控卡片
  hooks/         硬件、天气、设置 hooks
  utils/         颜色与展示辅助逻辑
  assets/
    fonts/       Digital-7 Mono 数码管字体
    main.css     全局样式 + 主题变量 + Tailwind
src-tauri/
  src/
    lib.rs       Tauri 入口、托盘、sidecar 管理、天气接口
    settings.rs  便携模式 settings.json 读写
  capabilities/  Tauri v2 权限声明
  tauri.conf.json  应用配置（含 CSP）
  Cargo.toml     Rust 依赖
```

## 可配置项

应用当前支持以下运行时配置（右键面板任意位置打开设置）：

- 主题切换（Dark / Light / Tesla / Ferrari）
- 布局切换（纵向 / 横向）
- CPU / GPU / 网络名称自定义（点击卡片标题直接编辑）
- 网卡选择（右键 NETWORK 卡片）
- 整体缩放（滚轮调整或 Settings 内拖动滑块，0.3×–3×）
- 位置选择（预设城市或自定义经纬度，用于天气）

设置和窗口位置保存为 exe 同目录的 `settings.json` 与 `window-state.json`。

## 数据与隐私

- 硬件与帧数据在本机采集，应用不会上传硬件读数或遥测数据
- 天气由 Rust 后端请求腾讯天气服务，天气位置由用户设置
- CSP 限制 WebView 直接发起的外部连接，天气和 sidecar 请求由 Rust 命令转发

## 适用场景

- 副屏硬件监控面板
- 桌面实时硬件监控
- 紧凑型常驻系统状态展示

## 开发建议

推荐使用以下开发环境：

- VS Code
- rust-analyzer
- Tauri VS Code 插件
- ESLint

## License

本项目使用 MIT License。
