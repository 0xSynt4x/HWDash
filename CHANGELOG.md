# 更新日志

## [Unreleased]

- 文档：新增 `docs/skins.md`（增加皮肤/布局的说明与给 AI 的 prompt）；硬件适配与皮肤/布局均欢迎提 PR 回主线（原移植文档「不要提 PR」口径撤销），换 UI 框架与前后端分离不收 PR；README、AGENTS 与设计决策同步更新合入条件。

## [0.7.4] - 2026-12-24

- CHIP/VRM 的 °C 右边缘与下方五行单位列（V/W 等）竖向对齐（原内边距差 4px），数字与 °C 间隔 2→4px。
- 帧卡标签字号 14→16px（窄卡四标签统一等比适配）；彩色数值 15→19px 并在标签下方剩余空间垂直居中，卡高 44→56px。

## [0.7.3] - 2026-12-23

- CPU/GPU 卡五行标签列宽改按最长标签实测宽（原写死 52px，放大/字体回落时标签被截断）；帧卡高度 52→44px 压缩，数值字号放大 2 号至 15px、标签字号放大至 14px（窄卡仍统一等比适配不截断）；GPU 卡去掉显存温度的 MEM 标签与中间竖线，显存温度读数放大至 24/28px（窄卡按风扇前可用宽适配）；网络速率单位只显示 KB/MB 不带 /s、数值与单位留间隔且单位列宽按实测不截断、PCIE 单位 MB/S 改 MB（数值不再被单位挤截断）；CHIP/VRM 标签与数值紧凑排列（实测宽相邻，°C 紧跟居右）。
- 补齐旧版 Lucide 图标（矢量绘制）：卡片标题 Cpu/HardDrive/MemoryStick/Globe、CPU/GPU 行 Zap/Plug/Gauge/Activity/Fan/ArrowLeftRight、网络 Download/Upload、日期 Calendar；STORAGE 盘符与温度改为紧凑排列（按实测宽相邻，不留固定间隔列）。

- 窄窗布局照旧版 WebView2 规格修复：Digital-7 去掉原生版自加的 1.25 倍字号放大（旧版无此放大，窄窗下日期/数值/帧卡全线溢出截断）；时钟 36/日期 16、帧卡标签 10/数值 13、GPU MEM 温度 24 等字号对齐旧版；标题栏、卡片标题右侧文本、CPU/GPU 五行数值（统一同号）、MEM/网络/存储/帧卡数值按实测宽自适应缩小不截断；存储恒两列（旧版 grid-cols-2）。

- UPTIME 卡三列（CPU/GPU/FPS）标签与数值改为列内水平居中，标签去掉圆点并放大一号。
- CPU/GPU 卡数值行单位列固定宽（按最宽 MB/S），数字右对齐到单位列左侧、单位右边缘对齐卡片右内边距，不随单位字宽漂移；网络速率格单位同样居右，存储盘温固定/右对齐。
- 标题栏加高 4px，日期下方横线下移与日期数字拉开间距。
- 帧卡片标签 FRAMETIME 改为 FRAME TIME（与 GPU BUSY 等两词风格一致），四标签按最长标签能放下的字号统一同号，窄卡不再截断。

## [0.7.2] - 2026-12-23

- 安装目录整合：三份配置 JSON 移入 `config/` 子目录（旧版散在 exe 旁的文件首次启动自动迁移，含 .bak）；PawnIO/Digital-7/PresentMon 声明合并为安装根目录单个 `THIRD-PARTY-LICENSES.txt`。`hwdash-error.log` 仍在 exe 同目录。

## [0.7.1] - 2026-12-23

- 帧指标修复（TDH 属性分开读：合并两描述符时 seq 恒为 0 导致 DMA 匹配全灭，改回逐属性解析）；PresentMon MIT 许可声明随包。
- 帧指标修复（Edge 播放视频 GPU BUSY/LAT 显示 --）：查询始终枚举前台进程树并优先选带 GPU 区间的子进程帧环；HwQueue 父队列归属映射（视频解码硬件队列）；完成 seq 不精确匹配时按序号单调性完成；跟踪 pid/上下文上限放宽。diag frames 段新增 fg_tree/selected_pid/complete_unmatched/evictions。

## [0.7.0] - 2026-12-23

- 嵌入 Digital-7 Mono 字体（34KB，freeware 署名随包）：面板数字改七段数码管字形，DWrite 内存字体集合加载不落盘，失败回落 Consolas；中文/标签字体不变。

- 新增 `docs/design-decisions.md` 设计决策记录，集中保存机械盘保护、天气与线程唤醒、2Hz 采样上限、零落盘、传感器完整性、PawnIO 开关安装、NVML 保留、GPU Busy 全局回退、DMI 不硬门控、软件渲染、版本与正式版发布、GitHub 推送分工等已拍板设计及理由；`AGENTS.md` 增加开工前必读指针，防止后续会话丢失设计背景。

## [0.6.4] - 2026-12-23

- CPU 优化（采样仍 500ms/轮）：硬盘句柄常开+型号缓存不再每轮枚举 16 个 PhysicalDrive、主板 Vcore 在位时跳过 SMU 电压表整表读、dwm PID 30s 缓存、ETW 回调静态宽串零分配且 TDH 解析合并、DWrite 文本布局缓存、时钟分钟变化才重绘、轮询/天气线程条件变量睡到下一拍不再 50ms 空转；主 IP 10s 缓存、NVAPI 恒零温度调用 60s 重试。
- 机械硬盘保护恢复旧版设计：启动读一次、双击存储卡片刷新，平时零周期读取不阻止休眠；SSD/NVMe 温度 5s、速率 500ms（OS 计数器）照常刷新。
- 天气每 10 分钟查询一次（失败同样 10 分钟后重试，不高频打接口）。
- `--diag` 新增 cpu 自测段（单轮采集耗时与估算占用）。

## [0.6.3] - 2026-12-23

- 内存优化：ETW 缓冲 64KB×8..64 收紧为 16KB×4..32（映射上限 4MB→512KB）、D2D layer 改池复用不再每帧新建、每分钟 HeapCompact 归还堆碎片、全局 GPU 区间池/上下文上限收紧。实机工作集约 86MB→70MB、私有驻留约 46MB→40MB（nvml.dll 约 20MB 为 GPU 功耗/PCIe 取数代价，保持常驻）。
- `--diag` 内存段新增 config 行与 top_regions（最大 commit 区域），便于定位内存构成。

## [0.6.2] - 2026-12-23

- 首个正式版：CI 发布 `v0.6.2` 正式 Release（安装包 + 便携包），不再使用 native-preview 预发布。
- PawnIO 官方安装器嵌入 HWDash.exe：设置里打开「内核传感器」开关时自动静默安装（驱动已装默认开、未装默认关，关闭停用采集不卸载驱动），便携包/安装包不再单独附 setup 文件，开箱即用。

## [0.6.1] - 2026-12-23

- 帧指标修复：ETW 手写采集（弃 ferrisetw），FPS/FrameTime/CPU Busy/GPU Busy/GPU Lat 桌面与游戏均可显示；GPU Busy/Lat 走 DmaPacket 完成事件 + 全局区间回退。
- 主板传感器修复：删除 DMI 型号硬门槛，IT8696E 芯片 ID 确认即读（B850M 等板型不再误拦 CHIP/VRM/风扇）。
- GPU 功耗/PCIe 恢复 NVML 取数（NVAPI Board 域口径偏低）；其余 GPU 键仍走 NVAPI。私有驻留约 35MB（nvml.dll 约 20MB）。
- PawnIO 官方安装器随包分发：安装包检测驱动缺失时静默安装（已装跳过），便携包附 `pawnio/PawnIO_setup.exe` 可手动装；卸载不移除 PawnIO。
- 新增 `--diag` 诊断（主板/GPU/帧指标事件计数/内存按模块归因）。

## [0.6.0] - 2026-12-23

### 单 exe 切换

- 传感器采集由 C# sidecar（LibreHardwareMonitor）切换为 Rust 内嵌采集层：PawnIO 直读 AMD Zen CPU（SMN/SMU）与主板 IT8696E、DDR5 内存条温度走 SMBus，NVIDIA GPU 走 NVML + NVAPI（电压/显存温度/核心功耗），内存/网卡/硬盘（NVMe/SATA SMART）走 Windows API。
- 帧指标由 PresentMon 切换为进程内 ETW 采集（FPS/FrameTime/GPU Busy/GPU Lat/CPU Busy）。
- 删除 sidecar、PresentMon 与 .NET 8 Runtime 依赖，真正单 exe；不再需要预装任何运行时。快照键名/格式与旧版一致，配置三份 JSON 兼容。
- PawnIO 改为可选：驱动缺失时内核传感器显示缺失、其余采集正常，状态灯提示。随包嵌入的 PawnIO.Modules 签名模块为 LGPL-2.1-or-later，许可声明随包分发。
- 硬件覆盖：AMD Zen CPU、NVIDIA GPU、主板 IT8696E；Intel CPU、AMD/Intel GPU、其他 SuperIO 未覆盖，对应读数显示缺失。
- 用户机器（9800X3D + RTX 5070 Ti + IT8696E）已与旧 sidecar 逐键对照对齐。

## [0.5.0] - 2026-12-23

### 原生前端

- 前端由 Tauri/React/WebView2 重写为 Rust 原生 Win32 窗口，Direct2D 软件光栅渲染，显存占用为 0，不再需要 WebView2 Runtime。
- 主面板、卡片分离/贴附/磁性吸附、托盘、设置窗口全部原生实现；配置仍落 exe 同目录三份 JSON，兼容旧版设置。
- 平时不写磁盘：仅报错时往 exe 同目录 `hwdash-error.log` 写一行，窗口状态只在退出/用户操作时落盘。

### 兼容性

- sidecar 改为框架依赖发布，机器必须预装 .NET 8 Runtime（x64）；整包约 3.5MB，主程序内存约 16MB、sidecar 约 52MB。
- 运行要求已写明于 README 首页。

## [0.4.6] - 2026-12-22

### 兼容性

- sidecar 改为 win-x64 自包含 .NET 发布，安装版无需预装 .NET 8 Runtime。
- 安装包包含 PresentMon 和许可文件，FPS 与帧指标通过 PresentMon ETW 采集。
- 增加 PawnIO 状态检测，缺少驱动时在界面状态灯显示提示。
- 主板通用传感器编号只对已验证型号应用，其他型号显示语义可确认的读数。

## [0.4.5] - 2026-12-20

### 界面

- 滚轮缩放保留拖拽调整后的窗口比例，窗口尺寸按自定义布局大小同比变化。
- 纵向窗口最小高度降至 760 逻辑像素；矮窗口下收紧间距与 UPTIME 卡片留白，同时保持字号。
- 窄布局改用更短的 CPU / GPU 指标标签，GPU 风扇行使用风扇图标并移除重复的 RPM 单位。

### 修复

- 关闭侧车传感器库里未使用的 24 小时历史缓存，覆盖子硬件、空读数和后续激活的传感器；当前读数、刷新间隔和面板曲线保持不变。
- 帧率采集程序的错误输出改用固定大小缓冲读取后丢弃，不再一直积累到子进程退出；流关闭或管道断开时释放资源。
- 保留本机已使用的诊断日志开关：默认关闭文件日志与常规诊断输出，需要时可通过环境变量启用。
- 新增 18 项侧车内存回归测试，包含传感器历史、更新节奏以及 64 MiB 无换行错误输出的有界读取检查。

## [0.4.4] - 2026-11-30

### 界面

- UPTIME 卡片改为三列数值排版，CPU、GPU、FPS 数字更清晰；横竖布局共用同一组件，横向模式将读数与曲线并排显示，硬盘较多时上方区域可滚动。
- 默认深色主题的历史曲线改为柔和蓝、绿、麦色，使用固定 1.1 像素细实线，减少卡片拉伸时的线宽变化；不显示底部 HISTORY / NOW 文字。
- 卡片配色支持五类卡片独立底色、统一浓度、即时草稿预览、保存与取消，并兼容旧设置。
- 纵向布局将内存、网络和硬盘信息合并显示；内存标题精简为 MEM。
