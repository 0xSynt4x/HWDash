# HWDash 原生迁移验收状态

分支 `native-win32-migration`。代码在 Linux 环境完成并交叉验证；
**实机项全部待 Windows 验证，未通过前不合并 main、不删除旧前端。**

## 已验证（Linux 环境）

- `cargo check --target x86_64-pc-windows-msvc` 通过
- `cargo test` 单元测试通过（配置/数据/几何/布局/设置状态机）
- `cargo build --release --target x86_64-pc-windows-gnu` 链接成功，
  GUI 子系统 exe 约 1.3 MB（MSVC 构建体积待实机记录）
- NSIS 脚本 `makensis` 编译通过（dummy staging）
- `app.rc`（manifest+图标）windres 编译通过
- 两轮只读审查（代码 bug 审查 + 验收清单对照）发现的问题已分线修复，
  严重项包括滚轮 zoom 落盘、最小化坐标持久化、模态消息丢失、
  ETW 清理竞态、配置读错误覆盖、网卡自动选择、传感器缺失显示

## 待 Windows 实机验证（按计划验收清单）

- [ ] 渲染 spike：无边框透明圆角无黑边/闪烁、透明区穿透、拖动/缩放流畅
- [ ] DirectWrite 中文+数字透明底清晰、数字等宽不跳动（Digital-7 字体未嵌入，
      当前 Consolas 占位，spike 后决定是否嵌入）
- [ ] 跨 DPI 显示器拖动尺寸/字体正确（PerMonitorV2 + WM_DPICHANGED）
- [ ] 设置窗原生 EDIT 与 DirectComposition 层叠/重绘/焦点/中文输入法
- [ ] 管理员启动、进程树无 WebView2；sidecar 数据、硬盘双击刷新
- [ ] PresentMon FPS/帧指标、退出回收 ETW、sidecar 异常重启恢复
- [ ] 全部卡片与旧版并排截图对比（图标为文本字形、无阴影/hover 动画，
      Frames/Storage/Network 因 sidecar 无对应键有字段删减）
- [ ] PawnIO 缺失 / sidecar 断开 / 传感器缺失三状态可见
- [ ] 主窗与独立卡片位置恢复/拖动/缩放/分离/吸附（贴附落点为近似，
      与旧版卡片区对齐方式待核对）
- [ ] 设置/配色/网卡/天气读写；覆盖升级读回三份配置
- [ ] 托盘 + Explorer 重启图标恢复
- [ ] 单实例：重复/同时/不同目录/不同会话启动（UIPI 下激活可能失败，
      接受直接退出；新旧两版互斥体不同可同时运行，升级靠安装脚本关旧进程）
- [ ] 锁屏/全隐藏暂停轮询，独立卡片可见时继续更新
- [ ] 五项指标实测（docs/migration/baseline.md，脚本已备）
- [ ] 24 小时长跑内存/句柄；驱动重置后界面自动恢复
- [ ] perMachine 干净安装 + 原目录覆盖升级（旧 Tauri 版安装目录识别
      靠默认路径相同，未证实注册表键一致；升级前 taskkill 强杀旧进程）
- [ ] 预装 .NET 8 Runtime 机器上框架依赖 sidecar 启动采集（2026-12-23 用户决定：.NET 8 Runtime 为运行要求，写明于 README 首页；sidecar 改框架依赖发布瘦身）

## 已知简化（实机后按需补）

- 天气走 ureq 环境代理，不读 Windows 系统代理
- sidecar 假死靠连续请求失败触发重启（阈值待实机调）
- 同类轮询结果未做待发合并（UI 长时间阻塞时队列增长）
- 独立卡片恢复尺寸不按 DPI 换算（存档无 DPI 字段）
- 设置窗无自定义经纬度输入、无配色编辑器收起/展开

## 实机进展（2026-12-23 凌晨，用户 Windows 机器）

- 已通过：启动渲染（透明圆角面板）、天气 https（修 ureq TLS provider 后）、
  主板 SuperIO 传感器（修 IT8696E 兜底门后 CHIP/VRM/电压/风扇齐全）、
  状态灯/PawnIO 旁注（修 installed 取值后）、GPU 风扇图标、托盘菜单退出
  （修 drain_pending 模态自旋后）。
- exe 约 1.7 MB（panic=unwind 后）。
- 2026-12-23 二次全量审查（四线并行）发现的问题修复中，见提交记录。
- 软件渲染版实机：显存 0（两进程），主程序工作集约 41MB/提交 17MB；
  sidecar 加 GC 堆上限后提交 102MB→56MB，工作集约 111MB。
- sidecar 裁剪发布（PublishTrimmed，含根程序集保留 LHM 版）实机验证
  不可行：LHM 数据全失/连不上，放弃裁剪，维持自包含未裁剪 + GC 限制。
- 框架依赖 sidecar 实机（2026-12-23）：主程序内存 16.3MB、sidecar 52.4MB、
  PresentMon 5.9MB，GPU 0%。整包 zip 2.8MB。
