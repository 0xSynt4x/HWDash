# AGENTS.md —— HWDash

> AI 每次会话自动加载。**只放「开工前必须知道的」**。

## 项目

- **原生 Win32 硬件监控面板，Rust 单 exe**（`native/`），跑在副屏上。Direct2D 软件光栅渲染到内存位图、分层窗口呈现，不占显存。
- **采集内嵌**（`native/src/collector.rs` + `frames.rs`）：PawnIO 直读（AMD Zen CPU SMN/SMU、主板 IT8696E、DDR5 DIMM 温度 SMBus）+ NVAPI（NVIDIA GPU 温度/电压/频率/风扇/显存）+ NVML（整卡功耗/PCIe 吞吐，dll 私有驻留约 20MB，NVAPI 口径不可用故保留）+ Windows API（内存/网卡/硬盘 NVMe·SATA SMART/CPU 负载）+ ETW 帧指标。不要引入浏览器内核、独立采集进程或本地服务。
- 硬件覆盖：AMD Zen CPU（SMU PM 表按表版本精确匹配，未知版本不套相邻布局）、NVIDIA GPU、主板仅 IT8696E。Intel CPU、AMD/Intel GPU、其他 SuperIO 未覆盖，对应键显示缺失，不编造读数。
- PawnIO 官方安装器嵌入 exe（`scripts/fetch-pawnio.ps1` 构建前下载+哈希校验到 `native/resources/pawnio/`，gitignore 不进仓库，build.rs 嵌入；CI 设 HWDASH_REQUIRE_PAWNIO_SETUP=1 保证真嵌入）：设置开关打开时才释放临时文件静默安装、装完即删（驱动已装默认开、未装默认关，关闭停用采集不卸载）；卸载不移除 PawnIO。驱动缺失时内核传感器显示缺失、其余正常。PawnIO 模块 .bin 以 `include_bytes!` 嵌入、只调用只读入口；模块为 LGPL-2.1-or-later，声明在 `native/resources/pawnio/NOTICE.md` + `COPYING`，分发必须随包保留。

## 设计决策（开工前必读）

- 改采集、刷新频率、落盘、驱动安装、渲染或发布流程前，先读 `docs/design-decisions.md`。其中机械盘双击刷新、天气 10 分钟与条件变量唤醒、2Hz 上限、零落盘、传感器不许占位、PawnIO 开关安装、NVML 保留、GPU Busy 全局回退、DMI 不硬门控等均为已拍板设计；确需改变时同一提交更新该文档与 `CHANGELOG.md` 并说明实机证据。
- 硬件覆盖只承诺作者机器类型（AMD Zen + NVIDIA + IT8696E），维护者不主动扩展覆盖；但社区的硬件适配与皮肤/布局 PR 欢迎（2026-12-24 用户决定），审查标准见 `docs/porting.md`（适配：先 `--diag`、按缺口选路径、实机对照验证、覆盖表只写验证过的范围）与 `docs/skins.md`（皮肤三处改动、布局要求）。换 UI 框架、前后端分离不收 PR，违背既定规范的也不合入，fork 自用不限。

## 铁律

- **不写 AppData / 注册表** —— 所有用户数据落 **exe 同目录 `config/`**：`settings.json`、`window-state.json`、`widget-window-state.json`（旧版散在 exe 同目录的文件自动迁移进 `config/`）。配置原子写、损坏备份、逐字段容错。第三方声明随包放安装根目录单个 `THIRD-PARTY-LICENSES.txt`（源文件在 `native/resources/`，构建时 `scripts/merge-licenses.ps1` 合并）。
- **平时不写磁盘** —— 仅报错/panic 往 exe 同目录 `hwdash-error.log` 写一行；窗口状态只在退出/用户操作时落盘。（例外：用户主动运行 `--diag`/`--diag-disks` 写诊断文件；用户打开内核传感器开关且驱动缺失时临时释放安装器、装完即删。）
- 单实例、PerMonitorV2 DPI、requireAdministrator（读传感器与 ETW 需要）。
- 卡片 ID：`cpu/gpu/system/memory/network/storage/frames/uptime`（历史卡 palette kind 为 `history`，widget ID 为 `uptime`）。UPTIME 四项是 CPU 功耗 / GPU 功耗 / FPS / PLUG（米家插座整机功耗，`native/src/plug.rs` 局域网 miio 只读，token 与 vanward-remote 共用 `%APPDATA%\heater-remote\mijia.json`）。
- 快照键名/键序/格式以 `docs/contracts.md` 为准，不要编造字段；`SFREEVEM` 拼写是历史遗留，不要改。验收状态见 `docs/acceptance.md`，采集设计记录见 `docs/rust-collector-plan.md`（已完成）。

## 构建

- 构建：`cd native && cargo build --release --target x86_64-pc-windows-msvc`（只需 Rust 工具链）
- 一键打包：`native\build-release.ps1`（cargo 构建 + NSIS 安装包，NSIS 需在 PATH）
- PawnIO 模块与许可声明在 `native/resources/pawnio/`，图标 `native/icon.ico`
- 验证：`cargo fmt && cargo check --target x86_64-pc-windows-msvc && cargo test`
- Linux 交叉打 verify 包（llvm-mingw + `x86_64-pc-windows-gnu`）：必须静态链接 unwind，否则 exe 导入 `libunwind.dll` 实机起不来。做法：`RUSTFLAGS="-C link-arg=<app-res.o> -C target-feature=+crt-static -L <shim目录>"`，shim 目录放 `libgcc_eh.a`（llvm-mingw 的 `libunwind.a` 副本）与空 `libgcc.a`（crt-static 时 rustc 会找 -lgcc_eh/-lgcc，llvm-mingw 没有）。`-static` 不可用（clang 找 -lgcc 失败）。打包前用 `llvm-objdump -p` 查导入表，只允许系统 DLL 与 api-ms-*。

## 版本约定

- 版本号唯一来源是 `native/Cargo.toml` 的 `version`，安装脚本与 CI 产物命名都读它，不要在别处写死。
- 发版时递增：修复 +0.0.1（0.5.0 → 0.5.1），新功能 +0.1.0，破坏性变更 +1.0.0；同步更新 `native/installer/HWDash.nsi` 的 VERSION 与 `CHANGELOG.md` 新条目。
- 用 `scripts/bump-version.ps1 -Patch|-Minor|-Major` 一键完成三处修改，不要手动逐个改。
- CI 每次 main 构建发布正式版 `v<版本>`（非 prerelease，资产 `HWDash_<版本>_x64-setup.exe` / `HWDash_<版本>_portable.zip`，同版本重复构建覆盖资产并刷新 notes，notes 取 CHANGELOG 对应版本段落）；不再发 native-preview 预发布，旧 preview 由 CI 在正式版发布成功后自动删除。构建失败日志走 Actions artifact，不再挂 release。
