# 增加皮肤与布局

**欢迎 PR**：新皮肤（主题配色）、卡片布局/样式改动，都可以提
Pull Request。硬件适配（Intel CPU、AMD GPU、其他 SuperIO 等）同样
欢迎，见 [docs/porting.md](porting.md)。本文说明皮肤这条路怎么走、
合入主线要满足什么；不想手动的，文末有一段可直接丢给 AI 的 prompt。

范围说死：PR 只收现有 Win32 + Direct2D 前端之内的换皮与布局。
换 UI 框架、前后端分离（采集拆独立进程、加本地 HTTP/管道输出等）
不收 PR——那等于换一个程序，维护面和资源占用账都变了；想那么做
的欢迎在自己的 fork 里做，采集层与快照契约照样可以整份拿去用。

为什么换得动：采集层（`native/src/collector.rs` + `frames.rs`）每 500ms
产出一份 `HardwareSnapshot` 有序键值对（键名/格式契约见
[docs/contracts.md](contracts.md)），卡片层只认这份快照，不直接调用
采集。界面怎么画与传感器怎么读是分开的，换皮不碰采集，适配硬件也不
碰界面。

## 两种改动

### 1. 新皮肤（主题配色）

现有四套主题 `dark / light / tesla / ferrari`，加一套要改三处，缺一处
就会出现某处不跟随新皮肤：

| 位置 | 改什么 |
| --- | --- |
| `native/src/cards.rs` 的 `theme_for` + `extras_for` | 卡片配色：背景、面板、文字、强调色、good/warn/bad 阈值色、渐变与三条历史曲线色 |
| `native/src/settings_ui.rs` 的 `THEMES` + `ui_colors` | 设置窗口的主题列表与设置界面配色 |
| `native/src/app_win.rs` 的 `THEMES` | 右键菜单的主题列表 |

约定：主题 id 用小写英文单词（存进 `settings.json` 的 `theme` 字段）；
未知 id 自动回落 `dark`，不要改这个回落；good/warn/bad 要与
`cards.rs` 的阈值变色语义对得上（温度/负载越高越偏 bad），不要为了
好看把警示色做得和正常色分不清。只加配色、不改布局时不要动采集层、
契约和配置结构。

### 2. 卡片布局与样式

改 `native/src/cards.rs`（卡片绘制）与 `native/src/render.rs`
（Direct2D 软件光栅绘制原语）。要求：

- 卡片 ID（`cpu/gpu/system/memory/network/storage/frames/uptime`）、
  快照键名与格式不变；数值口径、阈值档位属于行为不是皮肤，改了要在
  PR 里单独说明理由。
- 窄窗与宽窗、纵向与横向布局、卡片分离成独立窗口、不同 DPI 下都不
  截断不重叠；长标签/大数值（如三位数功耗、MB 级网速）要留得下。
- 拖放、贴附、磁性吸附、滚轮缩放等既有交互不回退；改交互要在 PR
  里写清改了什么、为什么。

## PR 要求（皮肤与适配通用）

- 一个 PR 一件事：加皮肤就只加皮肤，适配新硬件就只适配该硬件，
  不要顺手重构无关代码。
- 验证：`cargo fmt --check`、`cargo check --target
  x86_64-pc-windows-msvc`、`cargo test` 全过（在 `native/` 下）。
- 皮肤 PR 附截图：主面板（纵向+横向）、分离卡片、设置窗口各一张，
  注明窗口宽度与 DPI 缩放；适配 PR 附 `--diag` 关键段与 HWiNFO
  并排对照结论（见 porting.md 第三步）。
- 资源占用：说明改动前后的常驻内存/显存/CPU 量级；新增依赖、字体、
  图片资源要说明体积与许可，字体/素材只收可再分发的。
- 同步文档：`CHANGELOG.md` 的 Unreleased 条目；改了行为或契约的，
  同步 `docs/contracts.md` / `docs/design-decisions.md`。
- 不要改 `.github/workflows/`（发布流水线由维护者管理），不要提交
  `target/`、本地配置、diag 原始文件里的个人信息或任何 token。
- 欢迎不等于无条件合并：换 UI 框架、前后端分离，以及违背既定规范
  （零落盘、2Hz 上限、机械盘双击刷新、传感器不编造、PawnIO 开关
  安装、软件渲染显存 0）的 PR 不合入，理由会在 PR 里说明，fork
  自用不受此限。

## 丢给 AI 的 prompt

把下面整段复制给你的 AI 编程助手，替换尖括号里的内容；有参考图
（想要的风格截图、配色表）一并给它：

```text
你要在 HWDash 仓库（Rust 单 exe 的 Win32 硬件监控面板）里增加一套
皮肤。皮肤名 <id，小写英文>，显示名 <Name>，风格 <一句话描述，
如：深蓝底、青色强调、弱化边框>。参考配色/截图附在后面。

开工前先读：AGENTS.md、docs/design-decisions.md、docs/contracts.md、
docs/skins.md。已拍板设计不得推翻，确需改变时先说明理由。

任务：
1. 先把方案和改动文件清单告诉我，我确认后再写代码。只加配色时
   改动应限于三处：native/src/cards.rs 的 theme_for + extras_for、
   native/src/settings_ui.rs 的 THEMES + ui_colors、
   native/src/app_win.rs 的 THEMES；不要动采集层（collector.rs /
   frames.rs）、快照契约和配置结构，未知主题回落 dark 的行为保留。
2. 配色要完整：背景、面板、边框、主/次文字、强调色、good/warn/bad
   阈值色、渐变、三条历史曲线色、设置界面配色；警示色与正常色要
   能一眼分清，次要文字在面板底色上要可读。
3. 如果我还要改布局/样式（<是/否，改什么>）：只改 cards.rs /
   render.rs，卡片 ID 与快照键名格式不变；窄窗、宽窗、纵向、横向、
   分离卡片、不同 DPI 下都不截断不重叠；拖放贴附、滚轮缩放等
   交互不回退，改了交互要单独说明。
4. 不可违背：只在现有 Win32 + Direct2D 前端内换皮/改布局，不换
   UI 框架、不做前后端分离；单 exe、软件光栅显存 0、平时零落盘（仅报错
   写 hwdash-error.log 一行，配置落 exe 同目录 config/）、周期行为
   不超过 2Hz、不引入 WebView2/sidecar/.NET/本地 HTTP 服务；
   新增依赖/字体/图片先报体积与许可，我确认后再加。
5. 验证：cargo fmt --check、cargo check --target
   x86_64-pc-windows-msvc、cargo test 全过。然后告诉我怎么截图
   自查：主面板纵向/横向、分离卡片、设置窗口，注明窗口宽度与
   DPI；我把截图发回给你确认。
6. 收尾：CHANGELOG.md 加 Unreleased 条目；准备 PR 描述——改了
   什么、截图、验证结果、资源占用有无变化。不要改
   .github/workflows/，不要提交 target/、本地配置或个人信息。
```
