# HWDash 原生迁移 · 第 0 波冻结契约

分支 `native-win32-migration`。旧 Tauri 入口保留对照/回滚，验收通过前不删除。
依据三份只读分析：`analysis-frontend.md`、`analysis-rust.md`、`analysis-sidecar.md`
（对现有实现的逐项核对，含来源行号）。共享类型在 `native/src/contract.rs`，
各模块签名在各自文件头注释中冻结；接口变更先改契约再通知各线。

## 数据契约

- sidecar 接口不变：`http://localhost:7453`（只认 localhost Host，无 token），
  `GET /api/hardware`、`GET /health`、`GET /api/hdd-refresh`。
  响应为全部值为字符串的 JSON 对象，键序保持 sidecar 枚举序（传感器映射依赖顺序）。
- Rust 后台单线程轮询：500 ms 节奏、单飞、失败指数退避（上限 30 s），
  请求失败保留上次有效数据并更新状态灯。硬盘仅双击卡片时请求 `/api/hdd-refresh`。
- 天气：腾讯 `wis.qq.com/weather/common`（province/city），10 分钟刷新，
  失败展示旧缓存并标注过期（旧版直接报错，此为改进）；HTTPS 走系统 TLS（Schannel）。
- PresentMon / PawnIO / ETW `hwdash-fps` 全在 sidecar 闭环，Rust 不碰；
  Rust 仅保留退出时 `logman stop hwdash-fps -ets` 兜底清理（与旧版一致）。
  注意：sidecar 退出无条件清理该 ETW 会话，测试实例会误杀正式版采集，端口隔离无效。
- 后台结果经 `PostMessageW(WM_APP+n)` 以 `Box<AppMsg>` 回传窗口线程，
  同类数据只留最新一份；应用状态只在窗口线程访问。

## 状态契约

- `AppState`（contract.rs）：设置、草稿（配色预览）、硬件快照、连接状态、
  天气、60 点历史曲线、已分离卡片、sidecar 运行状态。
- 锁屏或全部监控窗口隐藏/最小化时暂停轮询与重绘；有独立卡片可见则继续；
  恢复可见且解锁后立即请求一次。sidecar/PresentMon 按原逻辑采集。

## 文件契约

三份文件仍在 exe 同目录（不写 AppData），字段/默认值/坐标语义与旧版完全一致：

- `settings.json`：`Settings`（contract.rs），配色字段单独容错；
  解析失败备份原文件为 `.bak` 后回默认，不覆盖用户配置（旧版无备份，此为补齐）。
- `window-state.json`：主窗物理坐标 + 显示器名/偏移，三级回退恢复。
- `widget-window-state.json`：8 种卡片的物理位置/尺寸/zoom/贴附字段。
- 写入：临时文件 + `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 真原子替换
  （旧版先删后 rename 有丢文件窗口，此为补齐）。设置写入保留三方合并。

## 窗口与渲染决策（spike 待 Windows 实机验证）

- Win32 无边框窗口 + DirectComposition 逐像素透明，不用 `WS_EX_LAYERED`+GDI。
- 透明区鼠标行为定死：圆角外透明区 `HTTRANSPARENT` 点击穿透；
  面板背景/标题区拖动窗口，卡片区拖卡片（8 px 阈值后分离），边缘缩放。
- PerMonitorV2 manifest；`WM_DPICHANGED` 重算布局/字号/交换链；
  位置恢复处理负坐标与混合缩放（修复旧版物理坐标当逻辑坐标的偏位）。
- 全机单实例：`Global\` 命名互斥体在建窗/读配置/启动 sidecar 前判定，
  持有到退出清理完成；同会话重复启动通知已有实例显示主窗后退出，
  其他会话直接退出。注意普通权限第二实例给已提权实例发消息可能被 UIPI 拦截，
  激活失败时接受直接退出（实机验证项）。
- 托盘监听 `TaskbarCreated`，Explorer 重启后重注册（旧版缺失，此为补齐）。
- 设备丢失（`D2DERR_RECREATE_TARGET`/`DXGI_ERROR_DEVICE_REMOVED`）重建
  设备/交换链/设备相关资源；无 GPU 回退 WARP。
- 设置窗口自绘控件；文本字段用原生 EDIT（输入法），与 DComp 层叠在 spike 验证。
- 窗口过程 `catch_unwind`，panic 写日志文件；release 保持 `panic=unwind`
  （abort 会让后台线程 panic 杀整进程，2026-12-23 实机验证后改），
  不穿过 FFI。

## 构建

- 原生 crate 在 `native/`，独立构建：
  `cargo build --release --target x86_64-pc-windows-msvc`
- 依赖：`windows` 0.62（最小 feature 集）、`serde`/`serde_json`、`ureq`（native-tls）。
  移除 Tauri/tokio/reqwest 在验收后随旧前端一并进行。
- manifest（`native/app.manifest`）：requireAdministrator、PerMonitorV2、
  ComCtl32 v6、长路径；Windows 主机用 rc.exe 嵌入。
- 安装包：`native/installer/` NSIS perMachine，覆盖升级保留三份配置，
  卸载可选保留配置。sidecar/PresentMon/许可文本随包同目录。

## 验收状态说明

本分支在 Linux 环境开发：代码经 `cargo check --target x86_64-pc-windows-msvc`
与 windows-gnu 链接验证，配置/数据/几何层有可在 Linux 跑的单元测试。
以下必须在 Windows 实机完成，**未做完前不合并 main、不删旧前端**：
渲染 spike（透明/圆角/字体/DPI/EDIT 层叠）、五项指标实测（见 baseline.md）、
24 小时长跑、驱动重置恢复、perMachine 干净安装与覆盖升级、并排截图对比。
