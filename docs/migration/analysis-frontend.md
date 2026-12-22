# HWDash 前端只读分析（原生 Win32/Direct2D 迁移第 0 波契约清单）

> 范围：`index.html`、`src/main.tsx`、`src/App.tsx`、`src/components/*`、`src/hooks/*`、`src/utils/*`、`src/assets/*.css`。本文只记录前端代码能证实的行为；Rust/Tauri 后端、sidecar 内部实现不在本次分析范围，凡前端看不到的一律标「未确认」，实现时须与后端/数据契约分析对齐后再定。
>
> 单位约定：CSS px = 逻辑像素（DIP）。Tailwind 类按其默认比例换算（间距 1 单位 = 4px，如 `p-4`=16px、`gap-2`=8px、`mb-1`=4px；`text-xs`=12px、`text-sm`=14px、`text-base`=16px、`text-lg`=18px、`text-2xl`=24px、`text-4xl`=36px；`rounded-sm`=2px、`rounded`=4px、`rounded-md`=6px、`rounded-full`=全圆）。任意值类（如 `text-[13px]`）直接写数值。
>
> 入口：`index.html` 仅 `<div id="root">` + `/src/main.tsx`，`lang="zh-CN"`，标题 `HWDash`。`src/main.tsx` 先 `installErrorCapture()` 再以 React `StrictMode` 渲染 `App`，只 import `src/assets/main.css`。`src/assets/base.css`、`src/assets/*.svg` 在 `src/` 内无任何引用（未使用，迁移可忽略）。`src/env.d.ts` 与 `src/vite-env.d.ts` 内容相同（均只有 vite/client 类型引用）。

---

## 1. 主窗口布局

来源：`src/App.tsx`（布局/尺寸/缩放）、`src/assets/main.css`（主题变量/字体/容器查询）、`src/components/UIComponents.tsx`（`Panel`/`PanelHeader`/`StatRow`）、`src/components/UptimeCard.css`、`src/components/CardPaletteEditor.css`。

### 1.1 窗口尺寸、缩放与画布

| 项 | 值 | 来源 |
|---|---|---|
| 纵向基准尺寸 `BASE_SIZES.vertical` | 280 × 960 | App.tsx:41-44 |
| 横向基准尺寸 `BASE_SIZES.horizontal` | 860 × 480 | App.tsx:41-44 |
| 纵向最小尺寸 `MIN_WIDTHS/MIN_HEIGHTS.vertical` | 宽 240、高 760 | App.tsx:46-54 |
| 横向最小尺寸 | 宽 794、高 360 | App.tsx:46-54 |
| 主窗口 zoom 范围 | 0.3–3.0，步进 0.05，保留 2 位小数（`settings.zoom`，默认 1） | App.tsx `handleWheel`；SettingsMenu Zoom 区 |
| 独立卡片窗口 zoom 范围 | 0.5–2.0，步进 0.05，保留 2 位小数（与主窗口 zoom 独立存储） | App.tsx `changeWidgetZoom` |

- 缩放实现是「画布反算 + 整体 transform」：内层容器宽高设为 `100/zoom %`，`transform: scale(zoom)`，`transformOrigin: 'top left'`；即所有 CSS 尺寸都是 zoom=1 时的逻辑尺寸，实际窗口尺寸 = 画布尺寸 × zoom（App.tsx 主窗口与 WidgetWindow 相同套路）。
- 窗口实际尺寸跟随逻辑：设置加载完成后才施加尺寸（避免首屏闪烁）；首次施加或布局切换时画布重置为基准尺寸；之后用户拖拽改变的窗口尺寸被 `captureDraggedSize` 记录为新画布尺寸（`window.innerWidth/zoom`，且不小于该布局最小尺寸），缩放时按记录的画布尺寸 × 新 zoom 设置窗口。施加顺序：先 `setMinSize(null)` 解除旧下限 → `setSize(画布×zoom)` → `setMinSize(最小尺寸×zoom)`；多次缩放串行排队，最终应用最后一次（App.tsx `windowSizeQueue`）。
- 程序化 resize 期间不记录画布尺寸（`programmaticResize` 标志，resize 完成后等一帧再恢复记录）。
- 显示时机：设置加载完成、尺寸队列完成、再等两帧（双 `requestAnimationFrame`）后 invoke `show_main_window`（独立卡片窗口还要等其 zoom 加载完；注意独立卡片窗口同样调用这个名为 `show_main_window` 的 command，前端如此，后端如何区分未确认）。
- 主窗口根元素 `w-screen h-screen overflow-hidden bg-transparent`；面板表面 `.dashboard-surface` 占满，`padding: 16px`（`p-4`），背景 `var(--bg-main)`（不透明）叠加两层径向渐变：`radial-gradient(circle at 20% 30%, var(--bg-gradient-1) 0%, transparent 40%)` 与 `radial-gradient(circle at 80% 70%, var(--bg-gradient-2) 0%, transparent 40%)`；`shadow-2xl`（Tailwind 默认 `0 25px 50px -12px rgb(0 0 0 / 0.25)`）；`overflow-hidden`；**表面本身无圆角**（无 `rounded-*`）。`body` 背景强制透明、`overflow: hidden`（main.css）。
  - 即：旧版主窗口视觉上是直角不透明面板；窗口本身是否透明/无边框由 Tauri 窗口配置决定，前端代码未确认（不在 `src/` 内）。
- 顶部有一条高 32px（`h-8`）、全宽、`z-50`、`pointer-events-none` 的 `data-tauri-drag-region` 覆盖层（App.tsx 注释称左键拖动区；因 `pointer-events-none` 点击穿透到表面，实际拖动由表面 `onMouseDown` 与标题栏拖动区承担，见 §3.1）。
- 状态灯：绝对定位 `top:16px; right:16px`（`top-4 right-4`），8×8px（`w-2 h-2`）圆形，`z-50`，发光 `box-shadow: 0 0 8px currentColor`，颜色过渡动画。颜色逻辑见 §2.8。

### 1.2 纵向布局（`layout: 'vertical'`，默认）

容器 `.dashboard-card-area.dashboard-layout-vertical`：纵向 flex，`gap: 8px`，宽高 100%，`padding-top: 8px`（`pt-2`）。自上而下：

1. **标题栏**（天气 + 时钟，见 §7）：横向 flex，两端对齐，`padding: 0 4px 8px`（`px-1 pb-2`），`margin-top: 4px`，底部 1px 边框 `var(--border-color)` 50% 透明度；整栏是拖动区（`data-tauri-drag-region` + `cursor-move` + 禁止选字）。
2. **卡片栈** `.dashboard-card-stack`：纵向 flex，`gap: 8px`，全宽，依次：
   - CPU 卡（`wrapCard('cpu', …)`，`w-full`）
   - GPU 卡（`'gpu'`，`w-full`）
   - 系统卡 `SystemTelemetryWidget`（`'system'`，`w-full`；内含 MEM + 网络 + STORAGE 三段，见 §2.4）
3. **帧指标卡** `FrameMetricsWidget`（`'frames'`，`w-full`，见 §2.6）
4. **UPTIME 卡**（`'uptime'`，`flex-1 mt-auto min-h-[88px] w-full`：吃掉剩余高度并贴底，最小高 88px，见 §2.7）

已分离（detached）的卡片在主窗口中直接不渲染（`wrapCard` 返回 `null`），其余卡片补位；UPTIME 的 `mt-auto` 保证底部对齐。

### 1.3 横向布局（`layout: 'horizontal'`）

容器：纵向 flex，`gap: 12px`（`gap-3`），`padding-top: 8px`、`padding-bottom: 4px`。自上而下：

1. **上部网格**：`grid-template-columns: 250px 1fr`，`gap: 16px`（`gap-4`），`min-height: 0`，可纵向滚动（`overflow-y-auto`），该区域滚轮不触发缩放（`onWheel stopPropagation`）。
   - 左列（纵向 flex，`justify-between`，全高）：
     - 标题栏（同纵向，底边框为 `--border-color` 40% 透明度）；
     - 底部卡片组（纵向 flex，`gap: 8px`，`mt-auto` 贴底，`padding-top: 8px`），依次：**MEMORY 卡** `RamWidget`（`'memory'`）、**STORAGE 卡** `StorageWidget`（`'storage'`）、**网络卡** `NetworkWidget`（`'network'`，标题为 `settings.network_name`）。
   - 右列：网格 `gap: 16px`、全高；CPU、GPU 两卡并排（`grid-cols-2`，各 `h-full min-w-0`）；若 CPU/GPU 恰有一张被分离，改为单列（`grid-cols-1`），剩下一张占满。
2. **帧指标卡**（`'frames'`，`w-full`）
3. **UPTIME 卡横向版**（`'uptime'`，`flex-1 min-h-0 w-full`，卡片加 `uptime-card-landscape` 类，内部改两列网格，见 §2.7）

注意两种布局的卡片集合不同：纵向用合并的 `system` 卡（MEM+网络+存储合一），横向拆成 `memory`/`storage`/`network` 三张独立卡；`cpu`/`gpu`/`frames`/`uptime` 两布局共用。独立卡片窗口 id 全集共 8 个：`cpu, gpu, system, memory, network, storage, frames, uptime`（App.tsx `widgetWindowIds`、DetachableCard.tsx `WidgetWindowId`）。

### 1.4 卡片通用外观（`Panel`，UIComponents.tsx）

- 纵向 flex；`margin-bottom: 4px`（`mb-1`，注意与父容器 gap 叠加）；背景 `var(--glass-bg)`；1px 边框 `var(--glass-border)`；圆角 6px（`rounded-md`）；内边距 6px（`p-1.5`）；阴影 `var(--shadow-sm)`，悬停变 `var(--shadow-md)` 且边框变 `var(--border-hover)`；`transition-all duration-300`。
- 无 `backdrop-filter`：`--glass-blur: blur(16px)` 只在 `:root` 定义，全仓前端未引用（即旧版没有毛玻璃模糊，只有半透明底色）。
- 卡片配色底色层：`data-card-kind` ∈ `cpu/gpu/system/frames/history` 的元素，在配色启用时叠加一层同色渐变（等效纯色）：`linear-gradient(rgb(var(--card-color) / var(--card-tint-opacity)), 同色)`，即以 `strength%` 不透明度把该类颜色盖在卡片背景之上（CardPaletteEditor.css:2-9）。`memory`/`network`/`storage` 三卡的 `Panel card="system"`，与合并系统卡同色；UPTIME 卡是 `data-card-kind="history"` 的 `<section>`（不走 `Panel`）。
- `PanelHeader`：横向 flex 两端对齐；等宽字体 15px、大写、`letter-spacing: 2px`、颜色 `var(--accent)`；`margin-bottom: 2px`、`padding: 0 4px 2px`，底边框 1px `var(--border-color)` 50% 透明度，行高 1。左侧图标（Lucide，13px，描边 2，opacity 0.8）+ 标题（font-weight 600）；右侧 `rightText` 11px、`margin-left: 8px`。
- `StatRow`：横向 flex 两端对齐，`padding: 0 4px`，等宽字体 14px，行高 tight（1.25），圆角 4px，悬停背景 `var(--bg-gradient-1)` 30% 透明度。左标签区宽 96px（`w-24`）不收缩：图标 12px（opacity 0.6）+ 标签文字（`var(--text-secondary)`，截断）；右值区右对齐、溢出隐藏，颜色由 `colorClass` 决定（默认 `var(--text-primary)`）。

### 1.5 字体

来源：main.css。

- 数码管字体 `Digital-7 Mono`（`src/assets/fonts/digital-7-mono.ttf`，`@font-face`，normal 字重）；Tailwind 主题把 `--font-sans` 与 `--font-mono` 都覆盖为 `'Digital-7 Mono', 'JetBrains Mono', 'Consolas', 'Microsoft YaHei', monospace`；`body` 同字体栈，`letter-spacing: 0.05em`。
- `.font-digital` 工具类：`'Digital-7 Mono', 'JetBrains Mono', 'Consolas', monospace`（注意无 Microsoft YaHei），`font-feature-settings: 'tnum' 1`，`letter-spacing: 0.07em`。注释明确：Digital-7 只有数字+少量符号，单位/标签不用此字体。前端实际把绝大多数数字（含时钟、温度大字、各 StatRow 数值、帧指标、UPTIME 读数）套 `.font-digital`，标签与单位用等宽栈。
- 配色编辑器及设置入口例外：`'Segoe UI', 'Microsoft YaHei UI', sans-serif`，`letter-spacing: 0`（CardPaletteEditor.css:10-13）；色号输入框/浓度输出用 Consolas。
- 全局过渡：所有元素 `background-color/border-color/box-shadow/color 0.3s ease` 过渡（主题切换平滑）；`prefers-reduced-motion: reduce` 时动画/过渡压到 0.01ms。
- 滚动条：6×6px，轨道透明，滑块 `var(--border-color)` 圆角 3px，悬停 `var(--text-muted)`。选区背景 `var(--accent)`、文字白色。

### 1.6 主题变量全表（main.css）

主题 class 加在 `<html>` 上（`theme-light/theme-tesla/theme-ferrari`；`dark` 无 class 用 `:root`），使 fixed 弹层也继承变量（App.tsx 主题 effect）。下表为四主题确切值；「未用」指前端除定义外无引用，迁移可保留定义但无视觉作用。

| 变量 | dark（默认 `:root`） | light | tesla | ferrari |
|---|---|---|---|---|
| `--bg-main` | `#0f1115` | `#f5f6f8` | `#121212` | `#fafafa` |
| `--bg-panel` | `rgba(22,25,30,0.85)` | `rgba(255,255,255,0.95)` | `rgba(28,28,30,0.9)` | `rgba(255,255,255,0.92)` |
| `--text-primary` | `#f0f0f5` | `#1a1d24` | `#ffffff` | `#0c0c0c` |
| `--text-secondary` | `#8a919c` | `#6b7280` | `#a5a5a5` | `#666666` |
| `--text-muted` | `#5a6270` | `#9ca3af` | `#6e6e73` | `#999999` |
| `--border-color` | `rgba(255,255,255,0.08)` | `rgba(0,0,0,0.08)` | `rgba(255,255,255,0.06)` | `rgba(0,0,0,0.08)` |
| `--border-hover` | `rgba(255,255,255,0.15)` | `rgba(0,0,0,0.15)` | `rgba(255,255,255,0.12)` | `rgba(239,26,45,0.3)` |
| `--accent` | `#00d4ff` | `#0088ff` | `#e82127` | `#ef1a2d` |
| `--accent-secondary` | `#00ff88` | `#00c853` | `#34c759` | `#000000` |
| `--accent-tertiary`（未用） | `#ff6b35` | `#ff6d00` | `#ff9500` | `#ffd700` |
| `--accent-glow` | `rgba(0,212,255,0.4)` | `rgba(0,136,255,0.25)` | `rgba(232,33,39,0.35)` | `rgba(239,26,45,0.25)` |
| `--bg-gradient-1` | `rgba(0,212,255,0.06)` | `rgba(0,136,255,0.06)` | `rgba(232,33,39,0.05)` | `rgba(239,26,45,0.06)` |
| `--bg-gradient-2` | `rgba(255,0,128,0.04)` | `rgba(255,107,53,0.04)` | `rgba(0,0,0,0.08)` | `rgba(255,242,0,0.05)` |
| `--bg-gradient-3`（未用） | `rgba(0,255,136,0.03)` | `rgba(0,200,83,0.03)` | `rgba(52,199,89,0.03)` | `rgba(0,0,0,0.02)` |
| `--success` | `#00d491` | `#00c853` | `#34c759` | `#00a650` |
| `--warning` | `#ffb347` | `#ff9100` | `#ff9500` | `#ff8c00` |
| `--danger` | `#ff4d6a` | `#ff1744` | `#ff3b30` | `#ef1a2d` |
| `--info`（未用） | `#5c7cfa` | `#2979ff` | `#007aff` | `#1e88e5` |
| `--chart-cpu` | `#91ade8` | `#d500f9` | `#ff3b30` | `#ef1a2d` |
| `--chart-gpu` | `#83c0a6` | `#00b0ff` | `#007aff` | `#000000` |
| `--chart-fps` | `#dec784` | `#ffd600` | `#34c759` | `#ffd700` |
| `--shadow-sm` | `0 1px 2px rgba(0,0,0,0.3)` | `0 1px 3px rgba(0,0,0,0.1)` | `0 1px 3px rgba(0,0,0,0.4)` | `0 1px 3px rgba(0,0,0,0.12)` |
| `--shadow-md` | `0 4px 6px -1px rgba(0,0,0,0.4), 0 2px 4px -1px rgba(0,0,0,0.2)` | `0 4px 6px -1px rgba(0,0,0,0.1), 0 2px 4px -1px rgba(0,0,0,0.06)` | `0 4px 12px rgba(0,0,0,0.5)` | `0 4px 12px rgba(0,0,0,0.15)` |
| `--shadow-lg` | `0 10px 15px -3px rgba(0,0,0,0.5), 0 4px 6px -2px rgba(0,0,0,0.3)` | `0 10px 15px -3px rgba(0,0,0,0.1), 0 4px 6px -2px rgba(0,0,0,0.05)` | `0 12px 24px rgba(0,0,0,0.6)` | `0 12px 24px rgba(0,0,0,0.18)` |
| `--shadow-glow`（未用） | `0 0 20px var(--accent-glow)` | `0 0 15px var(--accent-glow)` | `0 0 25px var(--accent-glow)` | `0 0 20px var(--accent-glow)` |
| `--glass-bg` | `rgba(25,28,35,0.7)` | `rgba(255,255,255,0.85)` | `rgba(35,35,38,0.8)` | `rgba(255,255,255,0.9)` |
| `--glass-border` | `rgba(255,255,255,0.1)` | `rgba(0,0,0,0.08)` | `rgba(255,255,255,0.08)` | `rgba(239,26,45,0.15)` |

仅 `:root` 定义（四主题共用）：`--glass-blur: blur(16px)`（未用）、`--panel-padding: 14px`（未用）、`--gap-sm: 8px`、`--gap-md: 12px`、`--gap-lg: 16px`（三者均未用，实际间距全是 Tailwind 类）。

硬编码颜色（不随主题）：状态灯 `#ff0055`（未连接）/`#ffb347`（PawnIO 警告）/`#00ff00`（正常），CPU 高温警告 `⚠` 为 `#ff0055`；RamWidget 背景填充渐变 `linear-gradient(90deg, rgba(15,43,51,0.6), rgba(17,66,73,0.4))`；温度竖条底 `rgba(255,255,255,0.05)`；配色编辑器色块占位色 `#7799d2/#80b29d/#dac57b`（仅前三色块的 CSS 兜底，实际由 inline style 覆盖）。

### 1.7 响应式/紧凑规则（main.css）

- 容器查询（`.dashboard-surface` 是 `container: dashboard / size`）：当面板高度 ≤744px 时，纵向布局与卡片栈 `gap` 8→4px；UPTIME 卡 `min-height: 88px`、`padding: 5px 8px 4px`；其 header 高 20px、`padding-bottom: 3px`；readouts `padding: 2px 1px`；reading `gap: 2px`；label 行高 11px。
- 媒体查询 `max-width: 279px`：`.dashboard-surface` padding 16→8px；所有 `[data-card-kind]` 左右 padding 4px；StatRow 标签区宽自适应、`gap: 4px`，完整标签隐藏、改显紧凑标签（`compactLabel`，见各卡）；`.disk-grid` 列距 2px、左右 padding 2px。
- 独立卡片窗口内（`.widget-window-scaled-content > [data-card-kind]` 及 `> .uptime-card`）：卡片宽高 100%、`min-width/min-height: 0`、`flex: 1 1 auto`、可收缩、`margin: 0`（覆盖 Panel 的 `mb-1` 等）。

### 1.8 动画（main.css / AnimatedWeather.tsx）

- `fadeIn` 0.3s、`scaleIn` 0.4s（0.95→1）、`slideIn` 0.3s（translateY -10px→0）三个工具类已定义，但 `src/` 内无引用（未用）。
- 天气图标动画默认静止，仅悬停（`.we-hover:hover`）时播放，细节见 §5.3。网络下载图标在活跃时 `animate-bounce`（Tailwind 默认）；CPU 高温 `⚠` 用 `animate-pulse`。

---

## 2. 每张卡片：字段、键名、格式化、阈值变色

### 2.0 通用取值与格式化规则（useHardware.ts）

- 数据是 `Record<string,string>`（键值全是字符串）。`getStr(key, fallback='0')`：先查 `hwData['Value.'+key]`，没有再查 `hwData[key]`；值为 `undefined/null/''`（空串也算无值）时返回 fallback。`getNum(key)`：同键查找，缺失或 `parseFloat` 非有限数返回 0。
- **绝大多数数值前端不做格式化，原样显示 sidecar 给的字符串**——小数位、取整都由 sidecar 决定，前端未确认。下表「显示」列写「原样」即 `getStr` 直出；只有明确写了 `toFixed/Math.round` 的才是前端格式化。
- 下表键名均为传给 `getStr/getNum` 的原文（实际数据里可能带 `Value.` 前缀，见上）。

### 2.1 阈值变色总表（utils/colors.ts）

`getValueColor(val, type)` 四档：`< t0` → `var(--text-primary)`；`< t1` → `var(--success)`；`< t2` → `var(--warning)`；`≥ t2` → `var(--danger)`。

| type | t0/t1/t2 | 用于 |
|---|---|---|
| `temp` | 55 / 70 / 80（°C） | CPU/GPU/VRAM/CHIP/VRM/硬盘温度大字与数值 |
| `dimm` | 45 / 45 / 55（跳过 success 档：<45 主色、45–55 warning、≥55 danger） | 内存条温度（取各条最大值判色） |
| `fan` | 1000 / 1200 / 1500（RPM） | CPU 风扇行（按 `FCPU`）、GPU 两风扇 |
| `load` | 15 / 50 / 80（%） | CPU LOAD 行（按单核最高 `SCPUMAX` 判色） |
| `voltage_cpu` | 1.1 / 1.2 / 1.3（V） | CPU 电压行 |
| `voltage_gpu` | 0.9 / 0.95 / 1.05（V） | GPU 电压行 |
| `ram` | 50 / 75 / 85（%） | GPU VRAM 行（按显存占用百分比判色） |

`getGlowColor(val, type)`（温度竖条填充色）：`temp` 阈值 55/70/80，`ram` 阈值 50/75/90（`ram` 分支前端无调用）；四档颜色依次 `var(--accent)` / `var(--success)` / `var(--warning)` / `var(--danger)`。注意与 `getValueColor` 第一档不同（accent vs text-primary）。

### 2.2 CPU 卡（Widgets.tsx `CpuWidget`，`Panel card="cpu"`，图标 Lucide `Cpu`）

标题：`settings.cpu_name`（默认 `AMD RYZEN 7 9800X3D`），可点击改名（见 §3.5）。卡片 `min-w-0 w-full h-full` 纵向 flex；内容区 `padding: 2px`（`p-0.5`）。

顶部区（横向两端对齐，`margin-bottom: 4px`，左右 padding 4px）：

| 元素 | 键名 | 显示/格式 | 样式与逻辑 |
|---|---|---|---|
| 温度竖条 | `TCPU`（getNum） | 高度 `min(100, TCPU)%`（无下限钳制，负数未处理） | 容器 16×32px（`w-4 h-8`），1px 边框 `--border-color`，圆角 2px，内 padding 1px，底 `rgba(255,255,255,0.05)`，填充自底向上；填充色 `getGlowColor(TCPU,'temp')`，`box-shadow: 0 0 10px 同色`，`transition-all` |
| CPU 温度大字 | `TCPU`（getStr，fallback `0`） | 原样 + 单位 `°C`（13px，opacity 0.5） | `.font-digital` 36px（`text-4xl`）font-light 行高 1，颜色 `getValueColor(TCPU,'temp')` |
| 高温警告 | `TCPU ≥ 85` | `⚠` | 13px 列内第二行；≥85 时 `#ff0055` + `animate-pulse`，否则 `opacity-0`（占位不消失） |
| CHIP 温度 | `TCHIP`（fallback `--`） | 原样 + `°C` | 右侧小字列 13px 等宽、`var(--text-secondary)`、行高 tight；标签 `CHIP:` opacity 0.5；数值 `.font-digital`，颜色 `getValueColor(TCHIP,'temp')` |
| VRM 温度 | `TVRM`（fallback `--`） | 同上 | 标签 `VRM:`，同上 |

StatRow 行（图标 12px；标签/紧凑标签/值）：

| 标签（紧凑） | 图标 | 键名与显示 | 单位 | 判色 |
|---|---|---|---|---|
| `VOLTAGE:`（`VOLT`） | Zap | `VCPU` 原样（fallback `0`） | `V`（13px opacity 0.5） | 整行值 `getValueColor(VCPU,'voltage_cpu')` |
| `POWER:`（`PWR`） | Plug | `PCPUPKG` 原样 | `W` | 无（默认主色） |
| `CLOCK:`（`CLK`） | Gauge | `SCPUCLKEFF` `/` `SCPUCLK` 均原样，`gap: 4px` 基线对齐；悬停 title 分别「有效频率（所有核里最高的那个）」「最高请求频率」 | `MHZ` | 无 |
| `LOAD:`（`LOAD`） | Activity | `SCPUUTI` `/` `SCPUMAX` 原样；title「所有核心的平均占用」「单核最高占用（平均值会稀释单核满载）」 | `%` | 按 `SCPUMAX` 用 `load` 阈值 |
| `FAN:`（`FAN`） | Fan | `FCPU` `/` `FCHA1` 原样 | `RPM` | 按 `FCPU` 用 `fan` 阈值 |

### 2.3 GPU 卡（Widgets.tsx `GpuWidget`，`Panel card="gpu"`，图标 Lucide `HardDrive`——注意不是显卡图标）

标题：`settings.gpu_name`（默认 `INNO3D RTX 5070 TI`），可改名。结构同 CPU 卡。

顶部区：

| 元素 | 键名 | 显示/格式 | 样式与逻辑 |
|---|---|---|---|
| 温度竖条 | `TGPU1`（getNum） | 高度 `min(100, TGPU1)%` | 同 CPU 竖条，`getGlowColor(TGPU1,'temp')` |
| GPU 核心温度大字 | `TGPU1`（fallback `0`） | 原样 + `°C` | 36px `.font-digital`，`getValueColor(TGPU1,'temp')`；容器 title `GPU Core Temp` |
| VRAM 温度 | `TGPU1MEM`（fallback `0`） | 原样 + `°C` | 24px（`text-2xl`）`.font-digital`，`getValueColor(TGPU1MEM,'temp')`；上方绝对定位小标签 `MEM`（9px，`var(--accent)`，opacity 0.6，`top:-12px`）；title `VRAM Temp`；与核心温度间距 `margin-left: 8px` |
| GPU 风扇 1 | `DGPU1`（fallback `0`） | 原样，**无单位文字** | 右侧小字列两行，Fan 图标 12px opacity 0.5 + `.font-digital`，`getValueColor(DGPU1,'fan')`；title `GPU fan 1` |
| GPU 风扇 2 | `DGPU1GPU2`（fallback `0`） | 同上 | title `GPU fan 2` |

StatRow 行：

| 标签（紧凑） | 图标 | 键名与显示 | 单位 | 判色 |
|---|---|---|---|---|
| `VOLTAGE:`（`VOLT`） | Zap | `VGPU1` 原样 | `V` | `getValueColor(VGPU1,'voltage_gpu')` |
| `POWER:`（`PWR`） | Plug | `PGPU1` 原样，title「整卡功耗」 | `W` | 无 |
| `CLOCK:`（`CLK`） | Gauge | `SGPU1CLK` `/` `SGPU1MEMCLK` 原样 | `MHZ` | 无 |
| `PCIE:`（`PCIE`） | ArrowLeftRight | `Math.round(SPCIE1RX)` `/` `Math.round(SPCIE1TX)`（前端取整）；title「PCIe 接收吞吐」「PCIe 发送吞吐」 | `MB/S` | 无 |
| `VRAM:`（`VRAM`） | Activity | `SUSEDVMEM` 原样（已用显存） | `MB` | 按显存占用%用 `ram` 阈值：优先 `SVMEMUSAGE`（>0 时），否则 `SUSEDVMEM/(SUSEDVMEM+SFREEVEM)*100`（注意键名拼写是 `SFREEVEM`，少一个 M，前端原文如此）；分母 0 时 0% |

### 2.4 系统卡（纵向布局，Widgets.tsx `SystemTelemetryWidget`，`Panel card="system"`，`!py-1` 即上下 padding 4px 覆盖默认 6px）

三段堆叠，每段有自己的 `PanelHeader`：

**段 1 MEM**（图标 MemoryStick，标题 `MEM`，不可改名）：
- 键：`SUSEDMEM`、`SFREEMEM`（getNum，单位按 MB 处理：除以 1024 显示 GB）。
- 第一行高 18px：左 `(已用/1024).toFixed(1)` + 小字 ` / (总量/1024).toFixed(1) GB`（9px opacity 0.5）；右占用率 `usagePercent.toFixed(1)%`（`var(--accent)`，12px `.font-digital`）。总量 = 已用+空闲；总量 ≤0 视为无数据，左右都显示 `—`。
- 第二行高 13px：进度条（高 3px，圆角全圆，底 `var(--border-color)` 50% 透明度，填充 `var(--accent)` 70% 透明度，宽 = 占用%（钳制 0–100），`transition-[width] duration-500`；带 `role="meter"` 与 aria 值）+ 内存条温度（见下）。
- 内存条温度：`TDIMM1..TDIMM4`（getNum），只保留 >0 的，`toFixed(1)` 以 `/` 连接 + `°C`（9px opacity 0.7），10px `.font-digital`，按最大值 `getValueColor(max,'dimm')`，title `DIMM temperature · °C`；一条都读不到则整块不显示。

**段 2 网络**（图标 Globe，标题 `settings.network_name` 默认 `NETWORK`，可改名；整段右键打开网卡菜单，见 §3.3）：
- Header 右侧：累计下载 `SNIC{nic_index}TOTDL` 原样（fallback `0`）12px `.font-digital` + `MB`（10px opacity 0.5）；无网卡（`nic_index < 0`）显示 `—` 且字体退回等宽。
- 两列网格 `gap: 8px`，每格：1px 边框 `--border-color` 50%、圆角 4px、`padding: 2px 4px`，图标 11px + 数值 12px `.font-digital`（截断）+ 单位 `KB/s`（9px `var(--text-muted)`）。
  - 下载格：Download 图标 `var(--accent)` opacity 0.7，值 `SNIC{i}DLRATE` 原样（fallback `0`，无网卡 `—`）。
  - 上传格：Upload 图标 `var(--accent-secondary)` opacity 0.7，值 `SNIC{i}ULRATE` 原样。
  - 注意：此合并版**没有**活跃高亮/跳动动画（与横向独立网络卡不同，见 §2.5）。

**段 3 STORAGE**（图标 HardDrive，标题 `STORAGE`，Header 右侧 `MB/S R/W` opacity 0.5）：
- 磁盘发现：遍历 i=1..8，`SDISK{i}NAME` 非空（fallback `''`）的盘才显示；两列网格 `.disk-grid`，列距 8px（`gap-x-2`），左右 padding 4px。
- 每盘一行高 18px：盘符 `SDISK{i}LETTER`（fallback `''`，宽 16px，11px font-semibold，`var(--accent)` opacity 0.7）+ 温度 `TDISK{i}` 原样（fallback `--`，12px `.font-digital`，`getValueColor(TDISK{i},'temp')`，后跟 9px `°C` opacity 0.5）+ 右对齐读写速率 `fmtRate(SDISK{i}R)/fmtRate(SDISK{i}W)`（10px `.font-digital`，`var(--text-secondary)`，斜杠 opacity 0.4）。
- `fmtRate`：`parseFloat` 非有限数 → `0.0`；≥100 → `Math.round` 取整；<100 → `toFixed(1)`。fallback `0.0`。
- 整行悬停 title = 完整型号 `SDISK{i}NAME`；光标 `cursor-help`；双击刷新 HDD（见 §3.4）；该行带 `data-window-drag-ignore`（不触发卡片拖动分离）。

### 2.5 横向布局三张独立卡（Widgets.tsx）

**MEMORY 卡 `RamWidget`**（`Panel card="system"`，`min-w-[240px]`，`!p-1` 内边距 4px，`relative overflow-hidden`）：
- 背景填充层：绝对定位左起宽 = 占用%（`SUSEDMEM/(SUSEDMEM+SFREEMEM)*100`，总量 0 时按 1 算即 0%；**此处不钳制 0–100**），渐变 `linear-gradient(90deg, rgba(15,43,51,0.6) 0%, rgba(17,66,73,0.4) 100%)`，`transition-all duration-700 ease-out`。
- 内容行：MemoryStick 图标 14px + `MEMORY`（15px 等宽、大写、`letter-spacing: 2px`、`var(--accent)`、font-semibold）；右侧内存条温度（同 §2.4 规则，但 13px、单位 10px）。
- **不显示已用/总量 MB 或百分比数字**（注释：占用率由背景色条表达）。

**STORAGE 卡 `StorageWidget`**（`Panel card="system"`，`!py-1`）：与 §2.4 段 3 基本相同，差异：无盘时整卡返回 `null` 不渲染（合并版段 3 则保留标题、空网格）；网格列距 24px（`gap-x-6`）；盘符 12px、温度 13px、速率 11px。

**网络卡 `NetworkWidget`**（`Panel card="system"`，`min-w-[240px]`；整卡右键网卡菜单，title `Right click to change Network Adapter`，光标 `cursor-context-menu`）：
- Header：Globe 图标 + `network_name`（可改名）；右侧累计下载 `SNIC{i}TOTDL` 原样 14px（`text-sm`）`.font-digital` + `MB`（13px opacity 0.5）；无网卡 `—`。
- 下方两格横排（`gap: 8px`，每格 flex-1，`padding: 4px`，圆角 4px，1px 边框）：Download/Upload 图标 12px + 速率原样 12px（`text-xs`）`.font-digital` + 箭头 `↓`/`↑`（9px `var(--text-muted)`）。**无 KB/s 单位文字**（与合并版不同）。
- 活跃判定：速率（KB/s）>100 为活跃。下载活跃：格子背景 `var(--bg-gradient-1)` 50%、边框 `var(--accent)` 30%，图标 `var(--accent)` + `animate-bounce`；不活跃图标 `var(--text-muted)`、边框 `--border-color` 50%。上传活跃：背景 `var(--bg-gradient-2)` 50%、边框 `var(--accent-secondary)` 30%，图标 `var(--accent-secondary)`（无跳动动画）。

### 2.6 帧指标卡（FrameMetricsWidget.tsx，`Panel card="frames"`，`!mb-0`）

无标题栏，四列网格（`grid-cols-4`），每列上下两行居中：标签 0.5625rem=9px、大写、`letter-spacing: wider`（0.05em）、`var(--accent)`；数值 13px `.font-digital`。

| 标签 | 键名 | 数值颜色 | 格式 |
|---|---|---|---|
| `FrameTime` | `SFRAMETIME` | `var(--chart-fps)` | 原样；字符串恰为 `0` 时显示 `--` |
| `GPU Busy` | `SGPUBUSY` | `var(--chart-gpu)` | 同上 |
| `GPU Lat` | `SGPULATENCY` | `var(--chart-gpu)` | 同上 |
| `CPU Busy` | `SCPUBUSY` | `var(--chart-cpu)` | 同上 |

fallback 均为 `0`（故无数据→`--`）。单位 ms 只在代码注释中说明，界面不显示单位。`0.0` 之类非恰好 `0` 的字符串不会转 `--`（前端原文逻辑）。

### 2.7 UPTIME / 历史卡（UptimeCard.tsx + UptimeCard.css，`data-card-kind="history"`）

- 卡片：纵向 flex，`padding: 9px 10px 8px`，1px 边框 `var(--border-color)`，圆角 6px，背景 `rgba(255,255,255,0.02)`（叠加配色底色层），溢出隐藏。
- Header：高 24px，`padding: 0 1px 6px`，底边框 1px `--border-color`，两端对齐。左 `UPTIME`（14px，font-weight 600，`letter-spacing: 0.095em`，`var(--text-secondary)`）；右运行时间 `SUPTIME` 原样（fallback `00:00:00`），`.font-digital` 14px，`letter-spacing: 0.105em`，`var(--accent)`，不换行。SUPTIME 格式由 sidecar 决定（前端只给 fallback 样式），未确认。
- 三个读数（3 列等分网格，`padding: 10px 1px 8px`；每列左 padding 10px + 左边框 1px `--border-color`，首列无）：标签行（10px，行高 14px，`letter-spacing: 0.1em`，opacity 0.9，前置 4×4px 圆点同色）+ 数值（`.font-digital` 20px/行高 20px，`letter-spacing: 0.03em`，单位 10px opacity 0.75，间距 3px）。
  - `CPU`：`PCPUPKG` 原样（fallback `0`）+ `W`，颜色 `var(--chart-cpu)`；
  - `GPU`：`PGPU1` 原样 + `W`，颜色 `var(--chart-gpu)`；
  - `FPS`：`SRTSSFPS` 原样，无单位，颜色 `var(--chart-fps)`。
- 曲线区 `.uptime-card-graph`：flex-1 占剩余高度，内嵌 `DynamicLineGraph`（见 §6.4）。
- 横向版 `.uptime-card-landscape`：改两列网格 `240px 1fr`、行 `18px 1fr`、列距 16px、`min-height: 76px`、`padding: 6px 10px`；header 与读数在左列（header 高 18px，标题/时间 12px，读数 `padding: 4px 1px 0`，reading gap 2px，label 行高 12px），曲线占右列跨两行（`min-height: 48px`）。

### 2.8 状态灯与 PawnIO 警告（App.tsx）

- 数据：`pawnIoStatus = hwData.__pawnio_status ?? 'unknown'`（useHardware.ts；注意此键不走 `Value.` 前缀查找）。
- `pawnIoStatus === 'missing'` 时警告文案：`未检测到 PawnIO。安装 PawnIO 驱动并重启 HWDash，部分 CPU 和主板传感器才能读取。`
- 状态灯颜色：连接状态 `status !== 'Connected'` → `#ff0055`；已连接但有 PawnIO 警告 → `#ffb347`；否则 `#00ff00`。悬停 title 与 aria-label = 警告文案（若有）否则 status 原文（status 取值见 §6.1）。
- 独立卡片窗口**没有**状态灯（WidgetWindow 内无此元素）。

---

## 3. 交互

来源：App.tsx、components/DetachableCard.tsx、components/WidgetWindow.tsx、utils/widgetWindowDrag.ts、components/UIComponents.tsx、components/Widgets.tsx。

### 3.1 主窗口拖动

- 标题栏（天气/时钟栏）带 `data-tauri-drag-region`，Tauri 据此拖动窗口；表面根元素 `onMouseDown`：左键且事件目标恰为表面本身（即点在 padding/空白处）时调用 `getCurrentWindow().startDragging()`。
- 顶部 32px 覆盖层同为 drag-region 但 `pointer-events-none`（实际点击穿透，见 §1.1）。
- 卡片区域按下左键不拖主窗口，而是进入卡片拖动分离判定（§3.2）；标题文字点击是改名（§3.5），不触发拖动。
- 窗口边缘缩放：前端无自绘缩放手柄代码；用户拖边缩放依赖 Tauri 窗口配置（是否可缩放、边框样式前端未确认）。前端只在 resize 事件里记录画布尺寸（§1.1），并施加最小尺寸。

### 3.2 卡片拖动分离 / 独立窗口拖动 / 吸附（widgetWindowDrag.ts）

统一入口 `startWidgetWindowDrag(event, widget, cardBounds?)`：主窗口内卡片由 `DetachableCard` 在 `onPointerDown` 时传入卡片的 `getBoundingClientRect()`；独立卡片窗口由 `WidgetWindow` 根元素 `onPointerDown` 调用且不传 bounds。

触发与排除：
- 仅主指针（`isPrimary`）左键（`button === 0`），且在 Tauri 环境；浏览器模式直接返回。
- 按下目标若在 `button, input, select, textarea, .cursor-text, [data-window-drag-ignore]` 内则不启动（即可改名标题、硬盘行、所有按钮/输入框不触发拖卡）。
- `.detachable-card` 与 `.widget-window-surface` 均 `touch-action: none`；后者还禁止选字。

拖动过程：
- 按下时记录 `screenX/screenY` 起点，并异步读取窗口位置与缩放因子：有 bounds 时用 `innerPosition()` + 卡片 rect×scaleFactor 算出卡片的物理像素位置/尺寸；无 bounds 时用 `outerPosition()`（宽高记 0/1 兜底）。指针物理坐标 = `screenX×scaleFactor` 取整。
- 移动距离（`Math.hypot`，以 screen 坐标计）< 8px 不算拖动（普通点击不受影响）；达到 8px 才真正开始：对 `document.documentElement` 做 pointer capture（保证卡片从主窗口 DOM 移除后拖动不中断）、清除文本选区。
- 若是主窗口内卡片（有 bounds）：先 invoke `open_widget_window { widget, x, y, width, height }`（物理像素）在原位置打开独立窗口；独立窗口内拖动则跳过此步。
- 移动中以 `requestAnimationFrame` 节流，每帧通过 Tauri `cursorPosition()` 读全局光标物理坐标，invoke `move_widget_window { widget, x, y }`（= 起始位置 + 光标位移）；同一时刻只飞一个移动请求，后续位置排队合并（只保留最新）。
- 结束（pointerup/pointercancel/窗口 blur/lostpointercapture，或移动中检测到左键已松开）：释放 capture；若确实拖动过，抑制紧随其后的一次 click（capture 阶段拦截、下一 tick 移除）；读松手时光标位置，等移动队列排空后 invoke `finish_widget_drag { widget, x, y, cursorX, cursorY }`（物理像素）。吸附/回贴主窗口的判定在后端 `finish_widget_drag` 内完成，前端只上报最终位置与光标坐标——吸附阈值、贴回规则前端未确认。
- 全程错误只 `console.error`，不弹窗；几何读取失败则本次拖动静默失效。

分离状态同步（App.tsx）：主窗口启动时 invoke `get_detached_widgets` 取已分离 id 列表，并 listen `widget-windows-changed`（payload 为 id 字符串数组，前端过滤掉不在 8 个合法 id 内的）；已分离卡片在主窗口不渲染（§1.2/1.3）。独立窗口关闭后如何回贴、由谁触发，属后端行为，前端未确认（前端无关闭按钮代码）。

### 3.3 右键菜单

- 全局右键（主窗口表面、独立卡片窗口根元素）：`preventDefault`，在光标处打开设置菜单 `SettingsMenu`（§4）。例外：配色编辑器草稿存在时，右键不打开设置，而是把收起的配色编辑器展开（`setPaletteCollapsed(false)`）。
- 网络段/网络卡右键：阻止冒泡，打开网卡选择菜单（配色草稿存在时不打开）。菜单样式：fixed 定位于光标，`z-100`，背景 `var(--bg-panel)`，1px 边框 `var(--accent)`，圆角 4px，`shadow-lg`，上下 padding 4px，等宽 13px。标题行 `Select Network Adapter`（`var(--text-secondary)`，`padding: 4px 8px`，底边框，`margin-bottom: 4px`）；每项 `padding: 4px 16px`，文字为 `SNIC{i}NAME`（fallback `NIC {i}`），当前选中项 `var(--accent)` 色，其余 `var(--text-primary)`，悬停背景 `var(--accent)` 20% 透明度；点击即 `update('nic_index', i)` 并关菜单。无网卡时显示 `No NICs found`。
  - 网卡发现：扫描 hwData 全部键，正则 `^(?:Value\.)?SNIC(\d+)` 收集编号去重升序（App.tsx `availableNics`）。
  - 自动选择：设置加载后，若 `nic_index < 0` 或当前编号不在可用列表且列表非空，自动 `update('nic_index', 第一个可用编号)`（会落盘）。
- 关闭规则：window 任意 click 关闭设置菜单与网卡菜单；两菜单自身 click/contextmenu 阻止冒泡（点菜单内部不关）；设置菜单有 ✕ 关闭按钮；配色编辑器右键被其自身拦截（preventDefault + stopPropagation）。
- 设置菜单定位钳制：宽 200px（`max-width: calc(100vw - 16px)`，`max-height: calc(100vh - 16px)` 可滚动），初始 x 钳制在 `[8, innerWidth-208]`、y=8，挂载后按实际尺寸钳制到距窗口边缘 ≥8px，尺寸变化（ResizeObserver）与窗口 resize 时重新钳制。网卡菜单无钳制（直接放在光标处，可能溢出，前端原文如此）。

### 3.4 双击、滚轮、键盘

- 双击：仅硬盘行——双击 invoke `refresh_hdds`（无参，失败静默吞掉），不手动刷新状态，靠下一拍 500ms 轮询带回新值（Widgets.tsx 两处：合并系统卡与独立存储卡）。注释说明：运行期 HDD 不自动读，双击才手动刷新；必须走 command 因 CSP 不放行 webview 直连 localhost。
- 滚轮缩放：主窗口任意处滚轮（设置菜单打开或配色草稿存在时禁用）：上滚（`deltaY<0`）zoom +0.05、下滚 −0.05，钳制 0.3–3.0 后 `update('zoom', …)`（落盘）并按 §1.1 施加窗口尺寸；缩放前先记录当前拖拽尺寸。独立卡片窗口滚轮改该窗口 zoom（0.5–2.0，见 §3.6）。不响应滚轮的区域：设置菜单、配色编辑器/收起按钮、横向布局上部网格（各自 `stopPropagation`，该网格可滚动浏览）。
- 键盘：前端仅处理三处——标题改名输入框 Enter 确认/Esc 取消（§3.5）；配色色号输入框 Enter 失焦提交；配色编辑器全局 Esc 取消草稿（保存中禁用；焦点在编辑器外其他 input/textarea/select/contenteditable 时不触发）。设置菜单无 Esc/Tab 特殊处理（靠浏览器默认焦点顺序）。

### 3.5 卡片标题改名（UIComponents.tsx `PanelHeader`）

- 可改名标题：CPU（`cpu_name`）、GPU（`gpu_name`）、网络（`network_name`，合并版与独立版共用同一设置）。`MEM`/`STORAGE`/`MEMORY`/`UPTIME` 等固定标题不可改。
- 单击标题（光标 `cursor-text`，悬停变 `var(--text-primary)`）进入编辑：原地变透明底输入框（底边框 `var(--accent)`，自动聚焦，全宽，font-weight 600）；失焦或 Enter 提交：`trim` 后非空才 `onTitleChange`（即 `update(...)` 落盘），为空则恢复原标题；Esc 取消恢复。外部标题变化（如设置加载、跨窗口同步）时同步编辑框初值。

### 3.6 独立卡片窗口（WidgetWindow.tsx + App.tsx widget 分支）

- 判定方式：URL 查询参数 `?widget=<id>`，id 须在 8 个合法 id 内，否则按主窗口渲染；浏览器模式恒为主窗口。
- 内容映射：`cpu→CpuWidget`、`gpu→GpuWidget`、`system→SystemTelemetryWidget`、`memory→RamWidget`、`network→NetworkWidget`、`storage→StorageWidget`、`frames→FrameMetricsWidget`、`uptime→UptimeCard`（无横向类）。标题改名、网卡右键、硬盘双击在独立窗口内同样可用。
- 外观：根元素占满窗口、透明背景（`bg-transparent`，卡片自身底色即窗口视觉）、等宽字体、`var(--text-primary)`，带配色变量与 `data-card-palette` 属性（配色底色同样生效）；卡片按 §1.7 规则撑满窗口。无标题栏、无状态灯、无天气时钟。
- zoom：独立于主窗口，启动时（设置加载后）invoke `get_widget_zoom` 读取（失败保持 1 并打日志），加载完成前不显示窗口；滚轮调整时先 invoke `set_widget_zoom { zoom }` 落盘、以后端返回值为准，再按「当前窗口尺寸/旧 zoom × 新 zoom」`setSize`。注意 zoom 是**全独立窗口共用一个值**还是每卡一个，前端看不出（command 无 widget 参数），未确认。
- 交互：整窗任意处（排除按钮/输入/可改名标题/硬盘行）按下拖动即拖窗口（§3.2 无 bounds 分支）；右键打开设置菜单；配色编辑器、网卡菜单在独立窗口内同样可打开（App.tsx widget 分支内含三者）。天气请求在独立窗口禁用（`useWeather(..., !widgetId)`）。
- 每个窗口（主+各独立）各自跑一份 `useHardware` 500ms 轮询与 `useSettings`（前端如此；原生版是否共享数据层需另行决定，本文只记录现状）。

---

## 4. 设置界面

来源：components/SettingsMenu.tsx、components/CardPaletteEditor.tsx/.css、utils/cardPalette.ts、hooks/useSettings.ts、App.tsx 配色草稿状态。

### 4.1 设置数据结构与默认值（useSettings.ts `AppSettings`）

| 字段 | 类型 | 默认值 | 界面入口 |
|---|---|---|---|
| `theme` | `'dark'\|'light'\|'tesla'\|'ferrari'` | `'dark'` | 设置菜单 Theme 下拉 |
| `layout` | `'vertical'\|'horizontal'` | `'vertical'` | 设置菜单 Layout 按钮组 |
| `zoom` | number | `1` | 设置菜单 Zoom 滑杆/按钮 + 主窗口滚轮 |
| `cpu_name` | string | `'AMD RYZEN 7 9800X3D'` | CPU 卡标题点击改名 |
| `gpu_name` | string | `'INNO3D RTX 5070 TI'` | GPU 卡标题点击改名 |
| `network_name` | string | `'NETWORK'` | 网络卡/段标题点击改名 |
| `nic_index` | number | `-1`（未选，启动后自动选第一个可用） | 网络区右键菜单 |
| `latitude` | number | `43.8` | 设置菜单 Location |
| `longitude` | number | `87.6` | 设置菜单 Location |
| `location_name` | string | `'Urumqi'` | 设置菜单 Location（只读展示当前名） |
| `weather_province` | string | `'新疆'` | 仅随 Location 预设写入，无文本输入框 |
| `weather_city` | string | `'乌鲁木齐'` | 同上 |
| `card_palette` | `CardPaletteSettings`（§4.3） | 见 §4.3 | 配色编辑器（显式保存） |

### 4.2 设置菜单（SettingsMenu.tsx）

容器：fixed，宽 200px，背景 `var(--bg-panel)`，1px 边框 `var(--border-color)`，圆角 6px，`shadow-2xl`，`padding: 8px 12px`，等宽 13px，纵向 flex `gap: 8px`，`z-100`；定位钳制见 §3.3。标题行 `Settings`（12px 大写、`letter-spacing: widest`、font-weight 700、`var(--text-secondary)`）+ ✕ 关闭按钮（悬停 `var(--accent)`）。各分区标签统一 11px 大写、`letter-spacing: widest`、`var(--text-secondary)` opacity 0.6。

1. **Theme**：自绘下拉（按钮 + 展开列表）。按钮全宽、`padding: 4px 8px`、13px 大写、`letter-spacing: wider`、背景 `var(--bg-main)` 40%、1px 边框 `--border-color`（悬停 `--accent` 50%）、圆角 4px，右侧 ChevronDown 12px（展开时旋转 180°）。列表绝对定位于按钮下方 4px，`z-110`，背景 `var(--bg-panel)`，边框，圆角，`shadow-lg`，`max-height: 180px` 可滚动；选项 `padding: 6px 12px`，选中项背景 `var(--accent)` 20% + `var(--accent)` 色 + 粗体，未选悬停背景 `var(--accent)` 10%。点外部（document mousedown）收起。选项即四主题名原文（大写显示）。
2. **Layout**：两个等宽按钮 `vertical`/`horizontal`（12px 大写），选中态背景 `var(--accent)` 20%、文字 `var(--accent)`、边框 `var(--accent)` 60%、粗体；未选边框 `--border-color`、悬停边框 `var(--accent)` 40%。
3. **卡片配色入口**：全宽按钮，上边框 1px `--border-color`，`padding: 8px 0 2px`，12px Segoe UI 字体；左文字「卡片配色」，右 5 个 7×7px 圆角 2px 色块（间距 3px）显示当前已保存配色；悬停文字 `var(--accent)`。点击打开配色编辑器并关闭设置菜单。
4. **Location**：标签右侧显示当前 `location_name`（11px `var(--accent)` opacity 0.8）。下拉（同 Theme 控件）选项为 8 个预设 + `Custom...`：

   | name | lat | lon | province | city |
   |---|---|---|---|---|
   | Urumqi | 43.8 | 87.6 | 新疆 | 乌鲁木齐 |
   | Beijing | 39.9 | 116.4 | 北京 | 北京 |
   | Shanghai | 31.23 | 121.47 | 上海 | 上海 |
   | Shenzhen | 22.54 | 114.06 | 广东 | 深圳 |
   | Chengdu | 30.57 | 104.07 | 四川 | 成都 |
   | Tokyo | 35.68 | 139.69 | （空） | （空） |
   | New York | 40.71 | -74.0 | （空） | （空） |
   | London | 51.51 | -0.13 | （空） | （空） |

   - 当前选中项按经纬度与预设差 <0.01 匹配，否则显示 `Custom...`。
   - 选预设：依次 `update` latitude/longitude/location_name/weather_province/weather_city（境外三城省市为空 → 天气不请求，显示占位），并同步自定义输入框初值。
   - 选 `Custom...`：展开自定义区（背景 `var(--bg-main)` 40%、边框、圆角、`padding: 8px`）：Lat/Lon 两个 `type=number step=0.01` 输入框（11px，标签宽 24px），`Apply`/`Hide` 按钮。Apply 校验：两值有限数且 lat∈[-90,90]、lon∈[-180,180]，通过才写入 latitude/longitude 并把 `location_name` 设为 `'Custom'`——**注意：自定义坐标不改 `weather_province/weather_city`**，天气仍按旧省市请求（前端原文行为）。Hide 仅收起该区。
5. **Zoom**：标签右侧显示 `zoom.toFixed(2)×`（数字 `.font-digital`）。控件行：`−` 按钮（24×24px）、滑杆 `input[type=range] min=0.3 max=3 step=0.05`（`accent-color: var(--accent)`）、`+` 按钮、`1×` 重置按钮（title `Reset to 1.0×`）。−/+ 步进 0.05 并钳制 [0.3,3]，所有写入保留 2 位小数。

所有设置项改动即时生效并经 `update` 去抖落盘（§6.3），无「保存/取消」概念（配色除外）。

### 4.3 配色编辑器（CardPaletteEditor.tsx + utils/cardPalette.ts + App.tsx）

数据结构 `CardPaletteSettings`：`{ enabled: boolean, strength: number, colors: Record<CardKind,string> }`，`CardKind = 'cpu'|'gpu'|'system'|'frames'|'history'`，中文标签依次 `CPU`/`GPU`/`系统数据`/`帧指标`/`历史图表`。默认值：`enabled: true`，`strength: 4`，颜色 `cpu #3058FF`、`gpu #4EB58D`、`system #C9A05C`、`frames #9D81C3`、`history #FFDE48`。

规范化 `normalizeCardPalette(value)`：非对象→全默认；`enabled` 非 boolean→默认 true；`strength` 非有限数→默认 4，否则钳制 [0,12]；每色须匹配 `^#[0-9a-f]{6}$`（不分大小写）并转大写，否则用该类默认色。读取设置、收到 `settings-changed`、打开编辑器、保存前都过规范化。

生效方式 `cardPaletteVariables(palette)`：生成 CSS 变量 `--card-tint-opacity = strength/100`（字符串），`--card-color-{kind} = "R G B"`（十进制分量空格分隔）；注入主窗口表面与独立卡片窗口根元素。`enabled=false` 时根元素 `data-card-palette="disabled"`，底色层不绘制（变量仍注入但不生效）。

草稿/预览/保存/取消（App.tsx 状态机）：
- 打开：设置菜单点「卡片配色」（设置未加载完时不打开）；关闭设置与网卡菜单；草稿 = 当前已保存配色的规范化副本（已有草稿则保留原草稿不覆盖）；展开状态；清错误。编辑器打开期间：滚轮缩放禁用、全局右键改为展开编辑器、网络右键禁用。
- 预览：界面实际渲染的配色 = `paletteDraft ?? settings.card_palette`，草稿任何改动即时预览（含独立窗口？独立窗口各有自己的 App 实例与草稿状态，预览只作用于打开编辑器的那个窗口；其他窗口等保存后经 `settings-changed` 同步——此为前端结构推论，事件广播范围未确认）。
- 保存：点「保存配色」→ `saveCardPalette(草稿)`（§6.3：只有落盘成功才提交到 settings）；成功后草稿清空、编辑器关闭；失败保留草稿并显示错误「保存失败，配色草稿仍保留。请重试，或取消恢复原配色。」（`role="alert"`，`var(--accent)` 色 10px）。保存中：编辑器 `aria-busy`、主体 `inert`、收起/取消/保存按钮禁用（opacity 0.55、光标 wait），保存按钮文案变「正在保存…」，Esc 与取消均被拦截。
- 取消：点「取消」或按 Esc（§3.4 条件）→ 草稿丢弃、恢复已保存配色预览、编辑器关闭、清错误。无二次确认。
- 收起/展开：点「收起 ⌄」把编辑器收成底部居中偏右的悬浮按钮（5 色块 +「继续调整配色 ⌃」），草稿保留、预览继续；点该按钮或在面板上右键重新展开。展开时标题自动聚焦（`tabIndex=-1`，preventScroll）。

编辑器控件（自上而下）：
- 头部：小字「外观」（10px `var(--text-secondary)`）+ 标题「卡片配色」（15px font-weight 600）+ 右侧「收起 ⌄」文字按钮（11px）。
- 「启用卡片底色」开关：`input[type=checkbox] role="switch"` 自绘（29×17px 胶囊，圆点 11px，选中背景 `var(--accent)`，圆点右移 12px，过渡 0.15s）。
- 「卡片颜色 / 点色块调整」小字行（10px `var(--text-secondary)`），其下 5 行颜色字段（网格列 `30px 1fr 75px`，间距 8px，行高 ≥33px，行距 5px）：色块 `input[type=color]`（28×27px，padding 3px，边框 `var(--text-muted)`，圆角 5px）+ 类别标签（11px，点击聚焦色块）+ 色号文本框（75px，11px Consolas 居中，`maxLength=7`）。改任一颜色会自动把 `enabled` 置 true。色号框：输入匹配 `^#?[0-9a-f]{6}$` 时立即生效（补 `#`、转大写）；无效输入标 `aria-invalid`（边框变 `var(--accent)`），失焦恢复为当前生效值；Enter 触发失焦。title 提示「输入六位十六进制色号，例如 #3058FF；无效输入离开后恢复」。
- 「底色浓度」滑杆：`input[type=range] min=0 max=12 step=0.5`，右侧输出 `{strength}%`（12px Consolas `var(--accent)`）；改动自动 `enabled=true`；下方刻度小字「无底色 / 更明显」（9px）。
- 工具行：「恢复默认」——草稿整体换成默认配色（`enabled/strength/五色` 全默认），提示变「已恢复默认，保存后保留。」（仍是草稿，需保存才落盘）；「复制配色」——把文本写入剪贴板，格式为 7 行：`启用底色：是/否`、`底色浓度：{strength}%`、每类 `{标签}：{#RRGGBB}`；成功提示「配色已复制。」；剪贴板不可用/失败时在编辑器内展开只读 textarea（6 行）并自动聚焦全选，提示「按 Ctrl+C 复制选中的色号。」。
- 状态提示行 `role="status"` 初始文案「改动即时预览，满意后保存。」（10px `var(--text-secondary)`）。
- 底部：网格 `1fr 1.6fr` 两按钮——「取消」（透明底、边框 `--border-hover`）/「保存配色」（`var(--accent)` 底、`var(--bg-main)` 字、粗体），悬停 `brightness(1.12)`。

编辑器外观：绝对定位 `right:12px; bottom:12px`，宽 `min(100%-24px, 256px)`，`max-height: calc(100% - 36px)`，`z-120`，圆角 9px，边框 `var(--border-hover)`，背景 `color-mix(in srgb, var(--bg-main), var(--text-primary) 8%)`，阴影 `var(--shadow-lg)`，12px/1.5 Segoe UI 字体；主体可纵向滚动。收起按钮：`right:35px; bottom:13px`，宽 `min(210px, 100%-70px)`，圆角 6px，背景 `var(--bg-main)`，阴影 `var(--shadow-md)`。焦点可见轮廓统一 `2px solid var(--accent)`、偏移 3px。

---

## 5. 天气

来源：hooks/useWeather.ts、components/AnimatedWeather.tsx、App.tsx 标题栏、SettingsMenu.tsx 注释。

### 5.1 接口与参数（前端可见部分）

- 前端**不直接发 HTTP**，无 URL、无缓存逻辑：invoke Tauri command `get_weather { province, city }`，参数为设置中的 `weather_province`/`weather_city`（中文省市名），返回字符串。真实接口 URL、请求参数拼装、后端缓存策略前端未确认（SettingsMenu 注释称「腾讯天气接口」，境外城市不覆盖故省市留空）。
- 返回格式约定：`图标字符|温度文本`，App 以 `weather.split('|')` 取 `[0]` 为图标、`[1]` 为温度文本原样显示（如 `☀|25°C`、`☁|--°C`）。温度文本的单位/小数位由后端决定，前端未确认；若返回不含 `|`，温度处显示为空（`undefined`），前端无兜底。

### 5.2 刷新节奏与状态

- 仅主窗口请求（独立卡片窗口 `enabled=false`，直接 `loading=false` 不请求）。
- 省或市为空（占位）→ 不请求，天气固定 `☁|--°C`，且不启动轮询。
- 正常：挂载/省市变化时立即请求一次，之后每 10 分钟（`REFRESH_INTERVAL_MS = 600000`）轮询；省市变化重置定时器，旧请求结果以 cancelled 标志丢弃（无单飞锁，慢请求可能与下一拍重叠，最终以后返回者为准——前端原文如此）。
- 失败：`console.error` 并把天气设为 `☁|--°C`（不保留旧值、无过期标注）。
- 浏览器模式（非 Tauri）：固定假数据 `☀|25°C`。
- 初始值 `☁|--°C`，`loading` 初始 true、每次请求结束置 false；App 只取 `weather`，`loading` 未被界面使用。

### 5.3 图标种类与动画（AnimatedWeather.tsx）

图标字符 → SVG 图形映射（`ICON_MAP`），未知字符回退为太阳：

| 字符 | 图形 | 字符 | 图形 |
|---|---|---|---|
| `☀` | Sun（圆+8 向射线） | `🌧` | Rain（云+3 雨线） |
| `⛅` | PartlyCloudy（小太阳+云） | `🌦` | Rain（同上） |
| `☁` | Cloud | `❄` | Snow（云+3 雪花十字） |
| `🌫` | Fog（三横线） | `⛈` | Thunder（云+闪电） |

- 全部手绘 SVG，`viewBox 0 0 64 64`，`currentColor` 描边/填充（云填充 opacity 0.95，太阳圆填充 opacity 0.2），线宽 2–4，圆头。标题栏调用处：图标字号 36px（`text-4xl`）、颜色 `var(--accent)`、font-semibold；组件容器 1em×1em，内部 SVG `transform: scale(1.8)` 放大且溢出可见；title「悬停查看动画」。
- 动画默认全部静止（注释：无限动画让 WebView2 合成器永不休眠），仅悬停容器时播放：太阳射线旋转 8s 线性无限、云浮动 4s ease-in-out（上移 4px）、雨线下落 1s（3 条延迟 0/0.33/0.66s）、雪花下落旋转 2s（延迟 0/0.6/1.2s）、闪电闪烁 3s、雾线漂移 4s（延迟 0/1/2s）。
- 组件 `scheme` prop 已声明但未使用。

---

## 6. useHardware / useSettings / 历史曲线 / 诊断

### 6.1 useHardware（hooks/useHardware.ts）

- 节奏：挂载立即 tick 一次，之后 `setInterval` 每 500ms（`TICK_INTERVAL_MS`，注释要求与 sidecar CacheTtl 400ms 配套，否则隔拍命中缓存）。
- 每拍：先更新时钟（§7）、打诊断心跳（§6.5）；非 Tauri 环境设 status `Browser mode (No Hardware)` 后返回（时钟照常走）。
- 单飞：上一请求未返回则跳过本拍硬件请求（时钟/心跳不跳）；无指数退避——失败后下一拍（500ms）照常重试。
- 请求：invoke `get_hardware_data`（无参），返回 `Record<string,string>`。前端不直连 `localhost:7453`（CSP 限制，见硬盘双击注释）；HTTP 契约在 Rust 侧，前端未确认。
- 成功且非空：整体替换 `hwData`、status=`Connected`、标记 paint。成功但空对象：status=`No sensor data. Is Sidecar running?`，**保留旧 hwData 继续显示**。抛错：status=`Error: {String(e)}`，保留旧数据。初始 status=`Connecting...`。
- 卸载：cancelled 标志 + 清定时器，迟到结果丢弃。
- 导出：`hwData, time, status, pawnIoStatus, getStr, getNum`（取值规则 §2.0）。

### 6.2 Tauri command / event 全表（前端调用点）

| 名称 | 类型 | 参数 | 返回/载荷 | 调用处与时机 |
|---|---|---|---|---|
| `get_hardware_data` | command | 无 | `Record<string,string>` | useHardware 每 500ms 单飞 |
| `get_weather` | command | `{ province, city }` | string（`图标\|温度`） | useWeather 立即+每 10 分钟 |
| `read_settings` | command | 无 | `AppSettings` | useSettings 启动 |
| `write_settings` | command | `{ settings, baseSettings }` | 落盘后的 `AppSettings` | useSettings 去抖/配色保存（队列串行） |
| `settings-changed` | event listen | — | `AppSettings` | useSettings，加载完成后订阅 |
| `get_detached_widgets` | command | 无 | `string[]` | App 主窗口启动 |
| `widget-windows-changed` | event listen | — | `string[]`（已分离 id） | App 主窗口订阅 |
| `open_widget_window` | command | `{ widget, x, y, width, height }`（物理像素） | 未用 | 拖卡达 8px 阈值时 |
| `move_widget_window` | command | `{ widget, x, y }`（物理像素） | 未用 | 拖动中每帧（单飞合并） |
| `finish_widget_drag` | command | `{ widget, x, y, cursorX, cursorY }`（物理像素） | 未用 | 松手后 |
| `get_widget_zoom` | command | 无 | number | 独立窗口启动（设置加载后） |
| `set_widget_zoom` | command | `{ zoom }` | number（实际保存值） | 独立窗口滚轮 |
| `report_main_card_area` | command | `{ left, width }`（物理像素） | 未用 | 主窗口卡片区 ResizeObserver+rAF（布局/zoom/加载变化时） |
| `show_main_window` | command | 无 | 未用 | 加载+尺寸施加+两帧后（主/独立窗口都调） |
| `refresh_hdds` | command | 无 | 未用 | 双击硬盘行 |
| `write_diagnostic` | command | `{ level, message }` | 未用 | diagnostics 落盘日志 |

另用 Tauri window API：`getCurrentWindow().startDragging()/setSize(LogicalSize)/setMinSize(LogicalSize|null)/innerPosition()/outerPosition()/scaleFactor()`、`cursorPosition()`。`report_main_card_area` 的后端用途（推测与吸附判定有关）前端未说明，未确认。所有 command 的后端语义、错误类型前端未确认。

### 6.3 useSettings（hooks/useSettings.ts）

- 启动：初始 state 为默认值、`loaded=false`；Tauri 环境 invoke `read_settings`，结果与默认值浅合并（缺字段补默认）且 `card_palette` 过规范化后作为当前设置与「基准快照」`baseSettingsRef`；失败只 `console.error` 保持默认值；无论成败最后 `loaded=true`。浏览器模式直接 `loaded=true`，纯内存态不持久化。
- 修改：`update(key,value)` 值相同则忽略；`updateMany(patch)` 无条件合并（App 实际未用 updateMany，前端原文）。两者都置 dirty 并即时更新 state。
- 自动落盘：`loaded` 后，dirty 且不在保存配色时，300ms 去抖 invoke `write_settings { settings: 当前快照, baseSettings: 基准快照 }`；所有写入经 Promise 队列串行（自动与显式共用），避免旧快照覆盖新值；成功后基准快照更新为后端返回的已保存设置，若此时无待写改动且不在保存配色，用返回设置覆盖本地 state（以后端为准）；失败恢复 dirty 并 `console.error`（下次改动时再触发去抖重试，无定时重试）。
- 跨窗口同步：`loaded` 后 listen `settings-changed`；本窗口有未落盘改动（dirty）或正在保存配色时忽略事件，否则以事件载荷（合并默认+规范化配色）覆盖本地设置与基准快照。
- 配色显式保存 `saveCardPalette(palette)`：未 loaded 或已在保存则抛错「设置尚未就绪，请稍后重试」；取消待执行的去抖写入；等写入队列排空；以当前设置为底、换上规范化配色组快照，经同一队列 `write_settings`；成功才提交本地 state/基准快照；失败抛错给调用方（编辑器保留草稿）、恢复此前 dirty 状态；浏览器模式直接以快照为已提交。保存期间自动落盘暂停。

### 6.4 历史曲线（UIComponents.tsx `DynamicLineGraph`，UPTIME 卡内）

- 数据结构：`HistoryPoint { cpu, gpu, fps }` 数组，定长 60，初值全 0；props `cpuPower/gpuPower/fps` 任一变化时 `[...prev.slice(1), 新点]` 滚动追加。注意：追加由 prop 变化驱动而非定时器——数值不变时不追加新点（曲线停滞），数值变化频率即 500ms 轮询节奏下每拍至多一点；60 点约覆盖 30 秒（数值持续变化时）。
- 数据来源：`cpu=PCPUPKG`、`gpu=PGPU1`、`fps=SRTSSFPS`（getNum）。
- 量程（各自独立标尺，超限钳制到顶）：CPU 0–150W、GPU 0–350W、FPS 0–144。
- 几何：SVG `viewBox="0 0 236 143"`，`preserveAspectRatio="none"` 拉伸填满容器；x 从 2 到 234 等距，y = `139 - min(值,量程)/量程*135`（即 4–139）。三条折线（polyline）线宽 1.1、圆头圆角连接、opacity 0.95、`vector-effect: non-scaling-stroke`（拉伸不变线宽），颜色分别为 `--chart-cpu/--chart-gpu/--chart-fps`。无面积填充、无平滑曲线（直线段连接）。
- 网格：4 条水平虚线 y=14.3/50.05/85.8/121.55（x 2–234，`--border-color`，线宽 0.5，opacity 0.5，虚线 `1 4`）+ 底部实线 y=139（线宽 0.6）。无坐标轴文字。
- 无障碍：`role="img"`，aria-label 与 desc 说明三量程。
- 另有 `BarGraph` 组件（30 点柱状历史，高度 `max(2,load)%`，opacity 按新旧 0.3–1，末柱发光）已导出但**全仓无引用**，迁移可忽略。

### 6.5 诊断（utils/diagnostics.ts，main.tsx 安装）

- `installErrorCapture`：监听 window `error` 与 `unhandledrejection`，经 invoke `write_diagnostic { level, message }` 落盘（level 分别 `ERROR`/`REJECT`，消息含文件名行列号或错误名信息）；启动时发一条 `INFO Webview diagnostics installed`。浏览器模式退化为 console。
- 心跳：useHardware 每拍调用 `heartbeat()`；两拍间隔 >3000ms（500×6）判定主线程卡死，发 `FREEZE` 日志（含卡顿时长与距上次 paint 时长），同一卡死只报一次、恢复后重置。`markPaint()` 在每拍成功拿到数据时更新时间戳。
- 落盘失败静默退化 console，不影响主流程。日志文件名注释称 exe 同目录 `hwdash-webview.log`（后端行为，前端未确认）。

---

## 7. 时钟 / 标题栏 / UPTIME 等非硬件数据

来源：App.tsx 标题栏与格式化函数、useHardware.ts 时钟、UptimeCard.tsx。

- 标题栏左：天气图标（36px，`var(--accent)`，§5.3）+ 下方温度文本（18px `text-lg`，font-light，`var(--text-secondary)`，原样显示后端字符串如 `25°C`/`--°C`）；纵向排列 `gap: 4px`，行高 1。
- 标题栏右：时钟 `HH:MM`（24 小时制、补零，如 `09:05`），`.font-digital` 36px、font-bold、`letter-spacing: widest`（0.1em，叠加 `.font-digital` 的 0.07em 以工具类为准）、行高 1、`var(--text-primary)`；下方日期行：Calendar 图标 12px + 日期文本（16px `text-base`，`var(--text-secondary)`，大写），格式 `YYYY/MM DD`（年/补零月 空格 补零日，如 `2026/12 23`——注意月日之间是空格不是斜杠，前端原文）。
- 时钟数据：本地 `new Date()`；useHardware 每 500ms 检查，仅当 `HH:MM` 显示文本变化时才更新 state（避免无谓重渲染）；初始值为挂载时刻。日期随同一 `time` 更新（跨午夜在分钟变化时一并刷新）。
- UPTIME 读数与运行时间见 §2.7（`SUPTIME` 为 sidecar 键，非前端计时）。
- 状态灯见 §2.8；连接状态文本只出现在状态灯悬停 title 中，界面无常驻文字。
- 卡片标题默认值见 §4.1；`MEMORY/STORAGE/MEM/UPTIME/FrameTime/GPU Busy/GPU Lat/CPU Busy` 为硬编码英文标签。

---

## 附录 A：前端引用的全部硬件键名清单

（传给 `getStr/getNum` 的原文；实际数据可带 `Value.` 前缀。`{i}` 为编号占位。）

- CPU：`TCPU`、`TCHIP`、`TVRM`、`VCPU`、`PCPUPKG`、`SCPUCLKEFF`、`SCPUCLK`、`SCPUUTI`、`SCPUMAX`、`FCPU`、`FCHA1`
- GPU：`TGPU1`、`TGPU1MEM`、`DGPU1`、`DGPU1GPU2`、`VGPU1`、`PGPU1`、`SGPU1CLK`、`SGPU1MEMCLK`、`SPCIE1RX`、`SPCIE1TX`、`SUSEDVMEM`、`SVMEMUSAGE`、`SFREEVEM`（原文拼写）
- 内存：`SUSEDMEM`、`SFREEMEM`、`TDIMM{1..4}`
- 网络：`SNIC{i}NAME`、`SNIC{i}TOTDL`、`SNIC{i}DLRATE`、`SNIC{i}ULRATE`（i 由键扫描发现，见 §3.3）
- 存储：`SDISK{1..8}NAME`、`SDISK{i}LETTER`、`TDISK{i}`、`SDISK{i}R`、`SDISK{i}W`
- 帧指标：`SFRAMETIME`、`SGPUBUSY`、`SGPULATENCY`、`SCPUBUSY`、`SRTSSFPS`
- 其他：`SUPTIME`、`__pawnio_status`（特殊键，不走 `Value.` 前缀）

## 附录 B：未确认事项（前端代码无法证实，迁移实现前需与后端/实机核对）

1. 天气真实接口 URL、请求参数、后端缓存与过期策略、温度文本格式（仅知 command 名、省市参数与 `图标|温度` 返回约定；注释称腾讯天气）。
2. `/api/hardware` 等 HTTP 契约、sidecar 数值字符串的小数位/取整规则（前端绝大多数原样显示）、`SUPTIME` 确切格式。
3. 主窗口/独立窗口的窗口样式（透明、无边框、置顶、任务栏、边缘缩放手柄）——在 Tauri 配置与 Rust 代码中，不在 `src/`。
4. 吸附/回贴判定（`finish_widget_drag` 后端逻辑、阈值）、独立窗口关闭与回贴方式、`report_main_card_area` 后端用途。
5. `get_widget_zoom/set_widget_zoom` 是全局一份还是每卡一份（command 无 widget 参数）。
6. `settings-changed`/`widget-windows-changed` 的广播范围与触发时机；配色预览是否跨窗口同步。
7. `show_main_window` 在独立窗口被调用时后端的实际行为。
8. 诊断日志落盘路径与格式（注释称 exe 同目录 `hwdash-webview.log`）。
9. 各 command 的错误返回形式（前端多为 console 记录或静默吞掉）。
