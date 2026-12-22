# HWDash Rust / Tauri 层只读分析（第 0 波契约冻结用）

> 范围：`src-tauri/` 下 `src/lib.rs`（2060 行）、`src/main.rs`、`src/settings.rs`、`src/window_state.rs`、`src/widget_window_state.rs`、`build.rs`、`Cargo.toml`、`tauri.conf.json`、`capabilities/default.json`、`.gitignore`，分支 `native-win32-migration`。
> 行号均为分析时该文件内的行号。凡 Rust 侧看不到、需前端或 sidecar 侧确认的，写「未确认」，不推测为事实。
> 结论先行：Rust 层职责 = 建窗（主窗 + 8 种独立卡片窗）、托盘、sidecar 启停/守护/ETW 兜底、3 个 JSON 文件读写、吸附/贴附几何、以及给前端的 HTTP 代理（硬件/天气/HDD）与诊断日志。前端通过 16 个 Tauri command + 2 个 event 与之通信。

---

## 1. Sidecar 管理（`src/lib.rs`）

### 1.1 查找路径 `find_sidecar_exe()`（lib.rs:166-208）

按顺序，命中第一个存在的文件即返回：

1. `<exe 同目录>/hwdash-sidecar.exe`（lib.rs:168-175）——安装版实际走这条（externalBin 落地名，见 §6.3）。
2. `<exe 同目录>/binaries/hwdash-sidecar.exe`（lib.rs:178-185）。
3. 开发模式：从 exe 路径向上退 7 级父目录，再拼 `hwmon-sidecar/bin/Release/net8.0/hwdash-sidecar.exe`（lib.rs:188-205）。退 7 级是硬编码，对目录层级敏感，迁移时若保留开发入口需复核。
4. 都没有 → `None`，`ensure_sidecar_inner` 返回错误字符串：`Sidecar executable not found. Build hwmon-sidecar first with: cd hwmon-sidecar && dotnet publish -c Release -o ../src-tauri/binaries/`（lib.rs:241-244）。

注意：只查存在性，不查可执行性/版本/签名。

### 1.2 启动命令与参数 `spawn_sidecar_once()`（lib.rs:272-429）

- 命令：直接 `Command::new(exe)`，唯一参数 `--parent-pid=<HWDash 主进程 PID>`（`std::process::id()`），等号形式（lib.rs:282-285 Windows 分支；295-301 非 Windows 分支同参数）。
  - 用途（注释 lib.rs:283-284）：sidecar 据此盯住父进程，父进程消失（强杀/崩溃）时自行退出，防孤儿。sidecar 侧如何轮询父 PID：Rust 侧未确认。
- Windows：`creation_flags(0x08000000)` = `CREATE_NO_WINDOW`（lib.rs:286）。无其他 creation flag（无 Job Object、无 `CREATE_NEW_PROCESS_GROUP`、无 detached）。
- `stdout`、`stderr` 均 `Stdio::piped()`（lib.rs:287-291）；`stdin` 未设置（默认继承？`std::process::Command` 默认 stdin 为 null——此为 std 语义，代码未显式写）。工作目录未设置，继承主进程 cwd；环境变量未增删，全部继承。
- spawn 失败 → `Err("Failed to spawn sidecar: {e}")`（lib.rs:293）。

### 1.3 READY 检测与超时（lib.rs:386-428）

- 独立后台线程逐行读 sidecar stdout（`BufReader::lines()`），某行 `trim() == "READY"` 即经 mpsc channel 发 `true`（lib.rs:390-410）。只认整行恰好为 `READY`（可带首尾空白）；其他 stdout 行直接丢弃（不落日志）。
- 该线程必须读到进程结束为止，防止管道写满/EPIPE 卡死 sidecar（注释 lib.rs:386-389）；READY 之后继续读、继续丢弃。
- 主启动流程 `rx.recv_timeout(SIDECAR_READY_TIMEOUT)`，`SIDECAR_READY_TIMEOUT = 10s`（lib.rs:211、412）。
- stdout 提前 EOF/读出错且未见 READY → 线程发 `false`（lib.rs:406-409）。
- 失败处理（`Ok(false)` 或超时 `Err(_)`，lib.rs:414-428）：先 `try_wait()` 取退出状态，再 `child.kill()` + `child.wait()` 强杀回收，然后报错：
  - 已退出：`sidecar exited early ({status}), port may still be held by a previous instance`；
  - 未退出（超时）：`sidecar did not report READY within 10s`。
- 成功（READY）：子进程句柄存入全局 `SIDECAR_CHILD: Mutex<Option<Child>>`（lib.rs:49、249-252），日志 `[HWDash] Sidecar ready (PID: {pid})`。

### 1.4 重试（lib.rs:210-269）

- `SIDECAR_MAX_ATTEMPTS = 3`（总尝试次数，含首次），`SIDECAR_RETRY_DELAY = 1500ms`（lib.rs:213-215）。
- `ensure_sidecar()`（lib.rs:224-238）：先拿全局启动互斥锁 `SIDECAR_START_LOCK`（防 setup 启动线程与守护线程并发各起一个，lib.rs:61-70），置 `SIDECAR_STARTING = true`（给守护线程看的状态标记，lib.rs:51-59），调 `ensure_sidecar_inner()`，返回前清标记。
- `ensure_sidecar_inner()`（lib.rs:240-269）：逐次尝试，失败打日志 `[HWDash] Sidecar start attempt {n}/3 failed: {e}`，非最后一次则睡 1.5s（留 http.sys 释放 `http://localhost:7453/` URL 前缀注册的时间，注释 lib.rs:217-223）；3 次全败返回 `sidecar failed to start after 3 attempts: {last_err}`。
- 最坏耗时 ≈ 3×10s + 2×1.5s = 33s（注释 lib.rs:1916）。因此 setup 里在后台线程启动，不阻塞建窗/事件循环（lib.rs:1911-1921）；失败只打 `[HWDash] Warning: Could not start sidecar: {e}`，不弹窗、不退出。

### 1.5 守护重启 `spawn_sidecar_watchdog()`（lib.rs:570-664）

- setup 末尾启动（lib.rs:1930），与首次启动线程并行；靠 `SIDECAR_STARTING` 标记避免误判。
- 循环：每 2s 检查一次（lib.rs:586）。若 `SIDECAR_STARTING` 为真直接跳过本轮（lib.rs:592-594）。
- 检查方式：锁 `SIDECAR_CHILD`，`try_wait()` 非阻塞探测（lib.rs:596-614）：
  - `Ok(None)` 还活着 → 连续失败计数清零；
  - `Ok(Some(exit))` 已退出 → 记录退出码（无码记 -1）；
  - `Err(_)` 句柄异常 → 按「未知」处理，重启；
  - 句柄为 `None`（从未起来/已被清理）→ 按「未知」处理，重启。
- 重启前：先把旧句柄 `take()` 清掉（lib.rs:623-626）；退避按连续失败次数：0 次→0s、1→2s、2→4s、3→8s、≥4→30s 封顶（lib.rs:628-637；注意退避在日志之前睡，睡完才打 `sidecar exited (code {n}|unknown), restarting…`）。
- 调 `ensure_sidecar()`（含其内部 3 次尝试）；成功清零计数并打 `sidecar restarted successfully`；失败计数 +1，打 `sidecar restart failed (attempt {计数+1}): {e}`（lib.rs:647-660；日志里的 attempt 数字是计数+1，与实际已失败轮次差一，照抄时注意）。
- **无退出条件**：循环不检查 `SHUTTING_DOWN`（lib.rs:30 的全局仅用于卡片关闭事件，见 §3.5）。即托盘退出路径里 `kill_sidecar()` 后、进程真正退出前，守护线程理论上可能把 sidecar 重新拉起——现有代码靠 `app.exit(0)` 紧随其后（lib.rs:1953-1957）窗口极小。原生版应显式加停机检查（计划已要求单实例+清理顺序，此为现存隐患，记录在此）。
- 守护只看进程存活，不做 HTTP 健康检查；sidecar 假死（进程在、接口不回）不会被重启（Rust 侧无此逻辑）。

### 1.6 退出清理顺序 `kill_sidecar()`（lib.rs:536-557）

1. **先** `stop_etw_session()` 停 ETW 会话（理由：`child.kill()` 是 `TerminateProcess` 强杀，.NET 的 `AppDomain.ProcessExit` 钩子来不及跑，ETW 会话会变孤儿内核采集器；注释 lib.rs:537-546）。
2. 再锁 `SIDECAR_CHILD`，`take()` 出句柄，打 `[HWDash] Stopping sidecar (PID: {pid})`，`child.kill()` + `child.wait()`（lib.rs:549-556）。无优雅停机信号（不写 stdin、不发 HTTP、不发 WM_CLOSE），直接强杀。
3. 调用点共三处：
   - 托盘菜单「退出」：置 `SHUTTING_DOWN=true` → `window_state::flush()` → `widget_window_state::flush()` → `kill_sidecar()` → `app.exit(0)`（lib.rs:1951-1958）。
   - 主窗口 `Destroyed` 事件：两个 flush → `kill_sidecar()`（lib.rs:2040-2044）。主窗 `CloseRequested` 本身不杀 sidecar，只 flush 后 `app.exit(0)`（lib.rs:1998-2003），靠 Destroyed 兜底清理。
   - 无其他调用点。关闭独立卡片不杀 sidecar（lib.rs:2039 注释）。

### 1.7 ETW 兜底清理 `stop_etw_session()`（lib.rs:559-560、666-690）

- 会话名常量 `SIDECAR_ETW_SESSION = "hwdash-fps"`，注释要求与 sidecar 内常量一致（lib.rs:559-560）。
- 具体命令：`logman.exe stop hwdash-fps -ets`，stdout/stderr 均 `Stdio::null()`，同步等退出（lib.rs:674-678）。无超时设置（`status()` 一直等）。
- 结果处理：成功打 `[HWDash] Stopped ETW session 'hwdash-fps'`；非零退出（会话不存在等）静默忽略；`logman.exe` 本身启动失败打 `[HWDash] ETW session cleanup failed: {e}`（lib.rs:680-689）。
- 幂等：sidecar 正常退出自己也会停一次，Rust 侧再停无副作用（注释 lib.rs:546）。
- 注意：这是**按固定名停全机会话**，与计划里「端口隔离无法隔离 ETW 会话」的警告一致；多实例/测试时互相影响。

### 1.8 日志文件（Rust 侧）

| 文件 | 位置 | 写入者/内容 | 上限与格式 |
|---|---|---|---|
| `hwdash-sidecar.err.log` | exe 同目录（lib.rs:318-320） | 后台线程逐行转存 sidecar **stderr** 原文（lib.rs:317-384）；无时间戳、无前缀，原样 `writeln!` + 每行 flush（lib.rs:370-371） | >2MiB 时在写下一行前清空重写（不轮转），`MAX_LOG_BYTES = 2*1024*1024`（lib.rs:328、353-369）。打开失败则改打主进程 stderr 并加 `[sidecar] ` 前缀（lib.rs:337-346）；拿不到 exe 路径同样打 stderr（lib.rs:374-383） |
| `hwdash-webview.log` | exe 同目录（lib.rs:750-761） | 前端经 `write_diagnostic` 命令写入（见 §2.1） | >2MiB 清空；行格式 `[{timestamp}] [{level}] {message}\n`（lib.rs:764-788） |
| `hwdash-crash.log` | exe 同目录（lib.rs:2052-2056） | 仅 Tauri `run()` 返回 Err 时整文件覆盖写一句 `HWDash failed to start: {e}`，随后 `exit(1)`（lib.rs:2049-2059） | 无上限逻辑（单句） |
| `hwdash-sidecar.log` | 未确认（Rust 侧仅注释提及 sidecar 自己写、2MB 上限，lib.rs:315、325） | sidecar 自身日志 | Rust 侧未确认 |

- 主进程自身诊断全部走 `eprintln!`（如启动/重试/守护/慢请求 `[HWDash] SLOW {ms}ms: {label}`，阈值 500ms，lib.rs:694-703）。Release 版 `windows_subsystem = "windows"` 无控制台（main.rs:2），这些输出实际无处可看——原生版若要保留诊断需落文件（计划「崩溃写日志文件」与此相关）。
- `write_diagnostic` 的时间戳 `chrono_like_timestamp()`（lib.rs:791-822）：由 `SystemTime` epoch 秒手工换算民用日期，**不做时区转换，即 UTC**，格式 `YYYY-MM-DD HH:mm:ss.fff`。照抄时注意它不是本地时间。

### 1.9 HTTP 客户端参数（迁移为 ureq 时对照，lib.rs:72-155）

三个独立 `OnceLock<reqwest::Client>`（不可共用，超时会被先到者定死，注释 lib.rs:117-130）：

| 客户端 | 超时 | connect_timeout | 连接池 | 其他 |
|---|---|---|---|---|
| 硬件 `hardware_client()`（lib.rs:102-115） | 3s（`HARDWARE_TIMEOUT`，lib.rs:99） | 500ms | `pool_max_idle_per_host(2)` | 建失败退回默认 Client |
| HDD `hdd_refresh_client()`（lib.rs:131-140） | 20s | 500ms | 2 | 同上 |
| 天气 `weather_client()`（lib.rs:143-155） | 10s | 未设 | 未设 | UA `HWDash/{CARGO_PKG_VERSION} (https://github.com/0xSynt4x/HWDash)` |

---

## 2. Tauri command 与 event 全清单

注册表在 lib.rs:1979-1996，共 **16 个 command**。参数名即前端 invoke 时的键名（Tauri 自动 camelCase 转换与否属前端契约，Rust 侧为 snake_case 原名；`base_settings` 等多词参数前端传参形式未确认，需前端分析对照）。

### 2.1 Command 表

| # | 名称（来源） | 参数 | 返回 | 副作用 / 前端用途 |
|---|---|---|---|---|
| 1 | `get_hardware_data`（lib.rs:705-735，async） | 无 | `Result<HashMap<String,String>, String>` | GET `http://localhost:7453/api/hardware`（`SIDECAR_URL`，lib.rs:25），响应 JSON 解析为字符串键值表原样回前端。连接失败立即报错（不重试、不 sleep），错误串 `Hardware monitor not available. Is the sidecar running? ({e})`；JSON 解析失败 `Sidecar JSON error: {e}`。不查 HTTP 状态码（4xx/5xx 若 body 是合法 JSON 键值表也会当数据返回）。前端轮询主数据源（注释称 500ms/2Hz 与 1Hz 两处说法不一：lib.rs:76、723、1917，实际节奏未确认，以前端为准） |
| 2 | `check_sidecar_status`（lib.rs:737-748，async） | 无 | `Result<String,String>` | GET `http://localhost:7453/health`（3s 超时客户端），只要请求成功（不看状态码、不读 body）回 `"Connected"`，失败回 `Sidecar not reachable: {e}`。前端状态灯用 |
| 3 | `refresh_hdds`（lib.rs:832-851，async） | 无 | `Result<HashMap<String,String>, String>` | GET `http://localhost:7453/api/hdd-refresh`（20s 客户端），回全量键值表。前端双击硬盘卡片触发（注释 lib.rs:828-831）。错误串 `HDD refresh request failed: {e}` / `HDD refresh JSON error: {e}` |
| 4 | `get_weather`（lib.rs:871-923，async） | `province: String, city: String` | `Result<String,String>` | 查腾讯天气 `https://wis.qq.com/weather/common?source=pc&weather_type=observe&province=&city=`（lib.rs:887-899），取 `data.observe.degree` 与 `weather_code`，回 `"{图标}\|{degree}°C"`，图标映射表见 lib.rs:854-869（00☀ 01⛅ 02☁ 03/21-25🌦 04/05⛈ 06🌨 07-12🌧 13-17/26-28❄ 18/53🌫 19🌧 20/29/30/31🌪 其他☁）。60s 内存缓存（`WEATHER_TTL`，lib.rs:29），缓存键 `(province, city)`，仅存一份（新城市覆盖旧）；`degree` 为空回 Err `Weather source returned empty data for {province}/{city}`，不回退旧缓存 |
| 5 | `show_main_window`（lib.rs:931-940） | 注入的调用窗口（前端无参） | 无 | 对**调用者窗口** `show()`。主窗建窗时隐藏，前端首帧渲染完调它显示（注释 lib.rs:927-930）；另有 8s 兜底强制显示（lib.rs:1885-1893） |
| 6 | `open_widget_window`（lib.rs:1335-1371，async） | `widget: String, x: i32, y: i32, width: u32, height: u32`（物理像素） | `Result<(),String>` | 校验 widget id 合法（见 §3.2 的 8 种），构造 bounds（zoom=1.0、未贴附、monitor_name=None）后在 `spawn_blocking` 里建窗，成功后广播 `widget-windows-changed`。未知 id 回 `Unknown widget: {id}`。前端拖出卡片时调用；注意传入的 bounds 会被建窗流程的 `record+flush` 以实际位置/尺寸覆盖落盘（lib.rs:1309-1313），且**已有同 id 窗口时**只 show+focus 不改位置（lib.rs:1188-1203），但仍广播事件 |
| 7 | `move_widget_window`（lib.rs:1373-1390） | `widget: String, x: i32, y: i32`（物理） | `Result<(),String>` | 把卡片窗移到物理坐标 (x,y)；若当前贴附主窗，先解除贴附（清 owner + 清贴附字段落盘）再移动。窗口不存在回 `Widget window {id} is not open`。前端拖动卡片过程中调用（推断自命名与逻辑，前端确切调用时机未确认）。移动会触发 `Moved` 事件 → 吸附 + 记录位置（§3.4） |
| 8 | `finish_widget_drag`（lib.rs:1392-1425） | `widget, x, y, cursor_x, cursor_y`（均 i32 物理） | `Result<(),String>` | 先把窗口放到 (x,y)；再判定是否落到主窗（§3.4 贴附判定）：是→贴附主窗并 `set_focus`；否且原本贴附→解除贴附。前端拖放结束时调用 |
| 9 | `get_detached_widgets`（lib.rs:1427-1433） | 无 | `Vec<String>` | 返回 `widget-window-state.json` 里所有 key（排序后、过滤掉非法 id）。注意语义是「有持久化记录的卡片」（含贴附中的），不是「当前打开的窗口」；前端据此决定主面板里哪些卡片隐藏（推断，未确认）。启动时 Rust 也按此表恢复窗口（lib.rs:1901-1909） |
| 10 | `report_main_card_area`（lib.rs:1435-1444） | `left: i32, width: u32`（物理像素，相对主窗客户区） | `Result<(),String>` | 前端上报主面板卡片列的左偏移与宽度，存入全局 `MAIN_CARD_AREA`（lib.rs:45）；随后 `rebase_legacy_attached_widgets`（旧贴附数据补比例）+ 75ms 去抖后同步贴附卡片尺寸。`left<0` 或 `width==0` 回 `Invalid main card area` |
| 11 | `get_widget_zoom`（lib.rs:1446-1453） | 注入窗口 | `f64` | 从调用窗口 label 解析 widget id，返回其持久化 zoom；主窗调用或无记录回 1.0 |
| 12 | `set_widget_zoom`（lib.rs:1455-1468） | `zoom: f64` + 注入窗口 | `Result<f64,String>` | 仅卡片窗可调；zoom 须有限，钳制到 [0.5, 2.0] 后落盘（`widget_window_state::set_zoom`，无记录回 `Widget window {id} is not open`），返回钳制后的值。主窗调用回 `Widget zoom is only available in a widget window` |
| 13 | `write_diagnostic`（lib.rs:763-789，async） | `level: String, message: String` | `Result<(),String>` | 追加一行到 exe 同目录 `hwdash-webview.log`（见 §1.8）。前端 freeze 诊断用 |
| 14 | `read_settings`（settings.rs:217-221） | 无 | `AppSettings`（永不失败） | 持文件锁读 `settings.json`；缺失/损坏回默认设置（见 §5.1）。前端启动与各窗口初始化读设置 |
| 15 | `write_settings`（settings.rs:242-276） | `settings: AppSettings, base_settings: AppSettings` + 注入 AppHandle | `Result<AppSettings,String>` | 三方合并后原子写 `settings.json` 并广播 `settings-changed`（载荷=合并后完整设置），返回合并结果。合并规则见 §5.1。前端改任何设置（主题/布局/缩放/配色/城市/网卡等）都走这里 |
| 16 | `settings_file_path`（settings.rs:310-313） | 无 | `String` | 返回 `settings.json` 绝对路径字符串。前端展示/打开用（确切用途未确认） |

补充：`tauri-plugin-opener` 已注册（lib.rs:1838），但 Rust 侧无任何 opener 调用；前端是否用它打开链接/文件未确认（capabilities 里有 `opener:default`，见 §6.4）。

### 2.2 Event 表（Rust → 前端广播，`app.emit` 全局广播）

全仓 Rust 侧只有 **2 个**自定义 event：

| 名称 | 载荷 | 触发时机（来源） |
|---|---|---|
| `settings-changed` | 合并后的完整 `AppSettings` 对象（字段见 §5.1） | `write_settings` 落盘成功后（settings.rs:274）。所有窗口（含发起者）都会收到，前端据此同步主题/配色/缩放等 |
| `widget-windows-changed` | `Vec<String>`：当前有持久化记录的 widget id 列表（排序后，`widget_window_state::list()`） | `announce_widget_windows()`（lib.rs:1831-1833），调用点：`open_widget_window` 成功后（lib.rs:1366）；卡片窗被关闭且非退出流程时（lib.rs:2004-2010）。注意 `finish_widget_drag` 贴附/解除、`move_widget_window` **不**广播此事件 |

### 2.3 Rust 侧监听的系统/窗口事件（非前端 event，原生版需等价实现）

`on_window_event`（lib.rs:1997-2046）处理四类 `WindowEvent`：

- `CloseRequested`（主窗）：置停机标记、flush 两份窗口状态、`app.exit(0)`（不 prevent_close，即真的关）。
- `CloseRequested`（卡片窗）：非停机时从持久化表删除该卡片并广播 `widget-windows-changed`（=卡片回到主面板）；停机中则保留记录（下次启动恢复）。
- `Moved(position)`：主窗→记录位置 + 同步贴附卡片位置（不同步尺寸）；卡片窗→先吸附（§3.4）再记录实际位置/尺寸。
- `Resized(_)`：主窗→75ms 去抖后同步贴附卡片（尺寸+位置）；卡片窗→记录位置/尺寸。
- `Destroyed`（主窗）：flush + `kill_sidecar()`。

托盘事件见 §4。无 `RunEvent`、无单实例插件、无全局快捷键、无深链（Rust 侧未确认有此类注册——代码中确实没有）。


---

## 3. 窗口创建、吸附与拖动/缩放（`src/lib.rs`）

### 3.1 主窗口（lib.rs:1839-1909，setup 内手动创建）

`tauri.conf.json` 的 `app.windows = []`（tauri.conf.json:19），窗口全部代码创建，原因是 WebView2 数据目录必须传绝对路径指到 exe 同目录 `webview-data/`（注释 lib.rs:1840-1850）。

| 属性 | 值 | 来源 |
|---|---|---|
| label | `"main"` 固定 | lib.rs:1852 |
| URL | `index.html` | lib.rs:1852 |
| 标题 | `HWDash` | lib.rs:1853 |
| 初始尺寸 | inner 280×960（逻辑像素，Tauri builder 语义） | lib.rs:1854 |
| 最小尺寸 | inner 240×760（逻辑） | lib.rs:1855 |
| resizable | true | lib.rs:1856 |
| decorations | false（无边框） | lib.rs:1857 |
| transparent | true（逐像素透明） | lib.rs:1858 |
| skip_taskbar | true（不进任务栏） | lib.rs:1859 |
| visible | false（隐藏建窗，前端首帧后 `show_main_window` 显示；8s 兜底强制显示 lib.rs:1885-1893） | lib.rs:1866 |
| focused | false（不抢焦点） | lib.rs:1867 |
| always_on_top | **未显式设置**（Tauri 默认 false；原生版按非置顶实现） | — |
| 最大尺寸/最大化/最小化按钮 | 未显式设置（无边框下由前端自绘，未确认） | — |
| WebView2 数据目录 | `<exe 同目录>/webview-data`（拿不到 exe 路径则不设，退回 Tauri 默认 LOCALAPPDATA） | lib.rs:1869-1873 |
| 初始位置 | `window_state::resolve_position()` 恢复（物理坐标，见 §5.2）；无记录则系统默认（主屏） | lib.rs:1875-1879 |

⚠️ 坐标语义坑：恢复位置是物理坐标，但 builder `.position(x as f64, y as f64)` 按 Tauri 语义是**逻辑坐标**，注释明说假设「三块屏都是 100% 缩放，逻辑==物理」（lib.rs:1876）。混合 DPI 下主窗恢复位置会偏。卡片窗则做了除以 scale_factor 的换算并在建窗后用物理坐标 `set_position` 纠正（lib.rs:1269-1296），主窗没有这一步。原生版应直接用物理坐标恢复。

建窗后立即 `record` 一次初始位置（lib.rs:1895-1899），保证从未拖动也有状态可写。随后按 `widget-window-state.json` 逐个恢复卡片窗（lib.rs:1901-1909），恢复失败的卡片从持久化表删除。

主窗尺寸**不持久化**：`window-state.json` 只存位置（§5.2），每次启动都是 280×960 再由前端按布局/缩放调整（前端如何调尺寸未确认，capabilities 给了 `allow-set-size`/`allow-set-min-size`）。

### 3.2 独立卡片窗口（lib.rs:942-980 规格表、1142-1333 建窗）

合法 widget id 共 8 种（lib.rs:942-978），label 规则 `widget-{id}`（lib.rs:1148），标题 `HWDash · {title}`（lib.rs:1268），URL `index.html?widget={id}`（lib.rs:1266）：

| id | title |
|---|---|
| `cpu` | CPU |
| `gpu` | GPU |
| `system` | System |
| `memory` | Memory |
| `network` | Network |
| `storage` | Storage |
| `frames` | Frame Metrics |
| `uptime` | Uptime |

窗口属性（lib.rs:1263-1284）：

| 属性 | 值 |
|---|---|
| 初始尺寸 | 有存档用存档宽高（物理），贴附中用贴附几何算出的尺寸，否则默认 360×220 物理（`WIDGET_DEFAULT_WIDTH/HEIGHT`，lib.rs:33-34）；builder 传 `inner_size(物理/scale)`，建窗后 `set_size(PhysicalSize)` 纠正（lib.rs:1273、1294-1296） |
| 最小尺寸 | `WIDGET_MIN_WIDTH=1, WIDGET_MIN_HEIGHT=1`（lib.rs:31-32），builder 传 `min_inner_size(1/scale, 1/scale)`（lib.rs:1274-1277）——实际等于不限制，靠前端内容撑 |
| resizable | true |
| decorations | false |
| transparent | true |
| always_on_top | false（显式） |
| skip_taskbar | true |
| visible | false（前端首帧后显示的机制同主窗；8s 兜底强制显示 lib.rs:1324-1330） |
| focused | false |
| WebView2 数据目录 | 同主窗 `<exe 同目录>/webview-data`（所有窗口共用） |
| 初始位置 | 贴附几何位置 > 存档位置（`resolve_position` 三级回退，§5.3）> 默认位置（主窗左上角 +36,+36 物理；无主窗则主屏原点 +36,+36；再不行 (36,36)，lib.rs:980-995）。builder 传逻辑坐标（物理/scale，scale 取目标位置所在显示器的 scale_factor 且下限 1.0，lib.rs:1258-1272），建窗后物理 `set_position` 纠正；贴附时再按不可见边框 inset 修正 x（lib.rs:1297-1307） |

同 id 窗口已存在时不新建：show + set_focus，若贴附中则重设 owner（lib.rs:1188-1203）。建窗成功后立即以实际 outer 位置 + inner 尺寸 `record` 并 `flush` 落盘（lib.rs:1309-1313）。

旧存档兼容：贴附中但 `attached_width_ratio != 1.0` 的存档，建窗时先把宽度比例改写为 1.0 并补齐高度/偏移比例再落盘（lib.rs:1150-1186）——即现行规则贴附卡片宽度恒等于主窗卡片区宽度。

### 3.3 贴附（attached to main）几何

这是独立于「吸附 snap」的另一套机制：卡片拖到主窗上松手 → 成为主窗的 owned window 贴在主面板卡片列里，随主窗移动/缩放联动。

- **owner 关系**（Windows，lib.rs:1588-1625）：`SetWindowLongPtrW(GWLP_HWNDPARENT, 主窗 HWND)` 设 owner，再 `SetWindowPos(HWND_TOP, SWP_FRAMECHANGED|SWP_NOACTIVATE|SWP_NOMOVE|SWP_NOSIZE)` 抬升；解除贴附时 owner 置 0。效果：贴附卡片恒在主窗之上、随主窗激活/拖动跟随（注释 lib.rs:1599）。这是 `windows-sys` 在代码中的唯一用途。
- **贴附判定** `widget_drop_targets_main`（lib.rs:1548-1585）：主窗须可见；把主窗 outer 矩形四边各外扩阈值 `round(18 × 主窗 scale_factor)` 物理像素；光标落入外扩矩形 **或** 卡片矩形与外扩矩形相交 → 判定贴附。
- **贴附落点** `attach_widget_to_main`（lib.rs:1765-1818）：宽度 = 主窗卡片区宽度（`attached_widget_size_on_drop`，lib.rs:1135-1140，高度保持卡片当前 inner 高）；x = 卡片区内水平居中（扣不可见边框 inset）；y = 松手时卡片 y 不变。落盘比例：`width_ratio = 贴附宽/卡片区宽`（实际恒 1.0）、`height_ratio = 卡片 inner 高/主窗 inner 高`、`offset_y = 卡片 y − 主窗 outer y`（物理）、`offset_y_ratio = offset_y/主窗 outer 高`、`attached_main_height = 主窗 inner 高`。
- **卡片区几何** `main_card_area_geometry`（lib.rs:1082-1123）：优先用前端 `report_main_card_area` 上报的 (left, width)（校验：left≥0、width>0、且不超出主窗 inner 宽）；无上报时按内边距估算：视口逻辑宽 ≤279（`MAIN_CARD_NARROW_BREAKPOINT`）用 8 逻辑像素边距，否则 16（lib.rs:35-37），再乘 settings.zoom × scale_factor 换算物理 inset，左右对称。卡片区 y/高直接用主窗 outer y/高。
- **联动同步** `sync_attached_widgets`（lib.rs:1627-1727）：主窗 `Moved` → 只同步位置（x 居中于卡片区、y = 主窗 y + 按比例换算的 offset_y）；主窗 `Resized` 或前端上报卡片区 → 75ms 去抖（ticket 机制只执行最后一次，lib.rs:1125-1133）后同步尺寸+位置：宽 = 卡片区宽 × width_ratio、高 = 主窗 inner 高 × height_ratio（旧存档无 `attached_main_height` 时保持当前高不缩放，直到 rebase）。比例缺失/非法（非有限或 ≤0）时按当前尺寸反算并回写存档（lib.rs:1663-1677）。
- **旧存档 rebase** `rebase_legacy_attached_widgets`（lib.rs:1729-1763）：贴附中且 `attached_main_height` 缺失的卡片，在前端上报卡片区时补写 width_ratio=1.0、height_ratio、offset_y_ratio、attached_main_height。
- 几何纯函数有单元测试覆盖（lib.rs:431-533），含负坐标、多显示器原点、居中、比例缩放、旧存档保高 6 个用例，原生版可直接移植测试。

### 3.4 吸附（snap，lib.rs:1470-1546）

- 触发：卡片窗每次 `Moved` 事件（拖动过程中也触发，非仅松手），贴附中的卡片不吸附（lib.rs:1485-1490）。
- 阈值：`round(18.0 × 卡片所在显示器 scale_factor)` 物理像素（lib.rs:1497-1502），x/y 两轴独立判定，距离 ≤ 阈值即吸到最近候选（`nearest_snap`，lib.rs:1470-1476）。
- 候选对象：
  - **每块显示器的四边**：x 候选 = 显示器左、右−卡片 outer 宽；y 候选 = 上、下−卡片 outer 高（lib.rs:1508-1515）。用的是显示器全矩形，**不是工作区**（不扣任务栏）——贴底吸附会贴到屏幕底边而非任务栏上沿。
  - **其他卡片窗**（label 以 `widget-` 开头、非自身）：x 候选 = 对方左−自身宽、对方左、对方右−自身宽、对方右；y 同理（lib.rs:1517-1539）。**主窗不在吸附对象内**（与主窗的关系走贴附机制）。
- 多显示器：遍历全部 `available_monitors()`，负坐标天然支持（候选即物理坐标）；无「只吸当前屏」限制，理论上可吸到邻屏边缘（阈值内才可能）。
- 吸附后 `set_position` 修正，`Moved` 处理里随后记录修正后的实际位置（lib.rs:2018-2025）。

### 3.5 拖动 / 缩放规则（Rust 侧可见部分）

- Rust 侧**不实现**拖动本身：无边框窗口的拖动靠前端（capabilities 给了 `core:window:allow-start-dragging`，见 §6.4；前端在哪些区域触发 startDragging、卡片拖出/拖回的手势判定未确认，需前端分析）。
- 卡片拖动有两条 Rust 通道并存：前端调 `move_widget_window`/`finish_widget_drag` 主动设物理坐标（§2.1 #7/#8），以及窗口系统拖动产生 `Moved` 事件被动吸附+记录。两条通道都会触发 `Moved` → 吸附逻辑对命令驱动的移动同样生效。
- 缩放：主窗/卡片均 `resizable(true)`，边缘缩放热区由 Tauri/WebView2 无边框窗口默认行为提供（Rust 侧无命中测试代码）；`Resized` 事件只做记录与贴附联动（lib.rs:2028-2038）。主窗最小 240×760 逻辑，卡片最小约 1px（§3.2）。
- 关闭语义：主窗关闭 = 整应用退出（flush + exit，Destroyed 时杀 sidecar）；卡片窗关闭 = 删除其持久化记录并广播（卡片回主面板），停机流程中关闭则保留记录（lib.rs:1998-2011）。
- 隐藏/显示：Rust 侧只有托盘「显示窗口」/左键点击 show+focus（§4）与建窗后前端 `show_main_window`；主窗「最小化到托盘」之类逻辑不在 Rust 侧（前端调 hide 的可能性未确认，capabilities 有 `allow-hide`）。

---

## 4. 托盘（lib.rs:1932-1975）

- 菜单两项（无分隔线、无勾选、无图标、无快捷键）：`show` =「显示窗口」、`quit` =「退出」，均 enabled（lib.rs:1932-1934）。
- `show_menu_on_left_click(false)`（lib.rs:1943）：左键不弹菜单，菜单走右键（Tauri 默认行为）。
- 左键单击**松开**（`MouseButton::Left` + `MouseButtonState::Up`）→ 主窗 `show()` + `set_focus()`（lib.rs:1961-1974）。是「显示」不是「切换显隐」：主窗已可见时点击只聚焦，不隐藏。
- 菜单「显示窗口」同上 show+focus（lib.rs:1945-1950）；「退出」走 §1.6 的清理顺序后 `app.exit(0)`（lib.rs:1951-1958）。
- 图标来源：`app.default_window_icon()`（即 tauri.conf.json bundle icon 里的应用图标，lib.rs:1936-1941），无单独托盘图标文件、无 tooltip 文案设置（未设 `.tooltip()`）。
- 托盘句柄 `_tray` 仅在 setup 闭包内持有（lib.rs:1940），靠 Tauri 内部注册存活；无 Explorer 重启后重注册逻辑（`TaskbarCreated` 未处理——计划第 2 波要求补，现版确实没有）。
- capabilities 里 `core:tray:default` 是给前端的权限，Rust 侧建托盘不依赖它。


---

## 5. 三份文件契约（逐字段）

共同约定：

- 三份文件都在 **exe 同目录**（便携模式，不写 AppData）；拿不到 `current_exe()` 时退回相对路径文件名（即 cwd 下）。路径解析结果用 `OnceLock` 缓存，进程内只解析一次（settings.rs:188-215、window_state.rs:45-68、widget_window_state.rs:50-61）。
- 写盘方式三份一致：「临时文件 + rename」：临时名 = 原名把扩展名换成 `json.tmp.{PID}`（如 `settings.json.tmp.1234`）；Windows 上先 `remove_file` 目标再 rename（settings.rs:257-273、window_state.rs:98-114、widget_window_state.rs:88-104）。⚠️ 这不是严格原子写：删除与 rename 之间崩溃会丢文件；且无 `fsync`。计划要求「写入中断后仍有可读取的配置」，原生版需改用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 等真原子替换。
- 序列化均为 `serde_json::to_string_pretty`（2 空格缩进，字段序 = 结构体声明序）。未知字段：serde 默认忽略（读旧/新版本多余字段不报错）；写回时未知字段会被丢弃。
- 无文件锁跨进程：只有进程内 `Mutex`。多实例并发写靠临时名带 PID 防互踩，但最终内容以后写者为准（计划的单实例可消除此问题）。

### 5.1 `settings.json`（settings.rs:9-184）

顶层结构 `AppSettings`，逐字段：

| 字段 | 类型 | 默认值 | 语义 / 备注（来源） |
|---|---|---|---|
| `theme` | String | `"dark"` | 主题名；合法取值集合 Rust 侧不校验（测试里出现 `"light"`，settings.rs:323），前端定义，未确认全集 |
| `layout` | String | `"vertical"` | 布局方向；测试出现 `"horizontal"`（settings.rs:324），Rust 不校验 |
| `zoom` | f64 | `1.0` | 主面板缩放比例；Rust 侧不钳制（卡片区估算里直接乘，lib.rs:1102-1109），合法范围前端定义，未确认 |
| `cpu_name` | String | `"CPU"` | CPU 卡片自定义名称 |
| `gpu_name` | String | `"GPU"` | GPU 卡片自定义名称 |
| `network_name` | String | `"NETWORK"` | 网络卡片自定义名称 |
| `nic_index` | i32 | `-1` | 选中的网卡索引；-1 语义（自动/全部？）Rust 侧未确认，前端/sidecar 契约 |
| `latitude` | f64 | `0.0` | 仅设置界面回显城市预设，不参与天气取值（注释 settings.rs:34）；默认 0,0 为隐私占位（settings.rs:148-149） |
| `longitude` | f64 | `0.0` | 同上 |
| `location_name` | String | `"—"`（em dash） | 位置显示名 |
| `weather_province` | String | `"新疆"` | 腾讯天气省名；与 city 都非空才请求天气（注释 settings.rs:32-33；实际请求在 `get_weather`，空值拦截在前端还是 Rust 未确认——Rust 命令本身不查空） |
| `weather_city` | String | `"乌鲁木齐"` | 腾讯天气市名 |
| `card_palette` | Object | 见下 | 卡片配色，单独容错解析 |

`card_palette`（`CardPaletteSettings`，settings.rs:43-125，经 `#[serde(from = "Value")]` 手工容错解析）：

| 字段 | 类型 | 默认值 | 容错规则 |
|---|---|---|---|
| `enabled` | bool | `true` | 非 bool（如字符串 `"false"`）→ 回默认 true，不影响其他字段 |
| `strength` | f64 | `4.0` | 须为有限数值，否则回默认；合法值钳制到 [0.0, 12.0]，不取整 |
| `colors.cpu` | String | `"#3058FF"` | 须恰好 7 字符、`#` + 6 位 ASCII 十六进制，否则该色单独回默认；合法值转大写存储 |
| `colors.gpu` | String | `"#4EB58D"` | 同上 |
| `colors.system` | String | `"#C9A05C"` | 同上 |
| `colors.frames` | String | `"#9D81C3"` | 同上 |
| `colors.history` | String | `"#FFDE48"` | 同上 |

`card_palette` 整体为 null/false/数字/字符串/数组时整体回默认、其余设置不受影响；`colors` 容器畸形时五色回默认但 enabled/strength 保留（settings.rs:84-125，测试 settings.rs:401-472）。无 `card_palette` 字段的旧版配置可读，补默认配色（测试 settings.rs:320-352）。

读写时机与损坏处理：

- 读：`read_settings` 命令时现读现解析（无内存缓存，每次读盘；持进程内文件锁 `FILE_LOCK`，settings.rs:7、217-221）。另外 `main_card_area_geometry` 估算卡片区时也直接调 `read_settings()` 取 zoom（lib.rs:1102）——即窗口联动路径会读盘。
- 文件缺失/读失败 → 全默认（settings.rs:238），不创建文件。
- JSON 解析失败（顶层类型错、字段类型错如 `zoom: "big"`）→ **整份回默认**，仅 `eprintln!` 一句 `[HWDash] settings.json parse error at {path}: {e}. Falling back to defaults.`（settings.rs:228-236）；原文件不备份、不改写，直到下次 `write_settings` 覆盖。⚠️ 与计划「解析失败备份原文件并回退默认，不覆盖用户配置」不符，原生版要补。
- 单字段缺失 → 该字段默认值（每字段 `#[serde(default = ...)]`）；但字段存在且类型错误 → 整份解析失败回默认（`card_palette` 除外，单独容错）。
- 写：仅 `write_settings` 命令（settings.rs:242-276）。三方合并 `merge_settings`（settings.rs:278-308）：以磁盘当前值为底，逐字段比较 incoming 与 base（调用方读到的旧值），仅 incoming≠base 的字段才覆盖——多窗口并发改不同字段互不覆盖；`card_palette` 作为整体一个字段比较。合并后写盘、广播 `settings-changed`、返回合并结果。写失败（建目录/写临时文件/rename）以 `Err(String)` 回前端，临时文件清理（settings.rs:269-273）；广播在落盘成功后才发。
- 写前 `create_dir_all(parent)` 兜底建目录（settings.rs:252-254），错误忽略。

### 5.2 `window-state.json`（window_state.rs 全文）

主窗口位置，单对象。坐标均为**物理像素**（`PhysicalPosition`，window_state.rs:24-26 注释「窗口外框左上角的绝对物理坐标」）：

| 字段 | 类型 | 默认值（缺失时） | 语义 |
|---|---|---|---|
| `x` | i32 | **无默认，必填** | 主窗 outer 左上角绝对物理 x（可为负，多屏） |
| `y` | i32 | **无默认，必填** | 同上 y |
| `monitor_name` | Option<String> | `null` | 保存时所在显示器设备名（Windows 形如 `\\.\DISPLAY1`，window_state.rs:27-30） |
| `offset_x` | i32 | `0` | 窗口相对该显示器原点的物理偏移 x = x − 显示器原点 x（window_state.rs:31-35、170-176） |
| `offset_y` | i32 | `0` | 同上 y |

- 无宽高、无 DPI/scale 字段：主窗尺寸不持久化（§3.1）。
- 读：仅启动建窗前 `resolve_position()`（window_state.rs:140-165），三级回退：① 同名显示器还在 → 显示器当前原点 + (offset_x, offset_y)；② 否则绝对 (x,y) 仍落在某块显示器矩形内（左闭右开判定，window_state.rs:122-129）→ 用绝对坐标；③ 都不行 → `None`，系统默认位置。显示器列表拿不到/为空 → `None`。
- 损坏处理：文件缺失 → `None`；解析失败（缺 x/y、类型错等）→ `eprintln!` 后 `None`（window_state.rs:72-85），不备份。⚠️ 注意回退①不校验偏移后窗口是否仍在屏内（offset 异常大时窗口可能落到屏外），原生版限位时需注意。
- 写：`record()` 在主窗建窗后、每次 `Moved` 时更新内存缓存 `LAST_STATE`，写盘节流 2s（`WRITE_THROTTLE`，window_state.rs:19-20、167-205）；退出路径 `flush()` 无视节流把内存最后位置落盘（window_state.rs:207-216）。若从未 record 过，flush 不写。写失败只 `eprintln!`，不报错给前端（无前端命令涉及此文件）。
- monitor 为 None 时 offset 写 (0,0)、monitor_name 写 null（window_state.rs:170-176）。

### 5.3 `widget-window-state.json`（widget_window_state.rs 全文）

顶层是 **Map**：`{ "{widget_id}": {bounds}, ... }`，id 为 §3.2 的 8 种（文件中出现非法 id 时启动恢复跳过、`get_detached_widgets` 过滤，但记录本身不主动清理，lib.rs:1427-1433、1901-1909）。坐标/尺寸均为**物理像素**（outer 位置 + inner 尺寸，见下）：

| 字段 | 类型 | 默认值（缺失时） | 语义（来源行号为 widget_window_state.rs 内） |
|---|---|---|---|
| `x` | i32 | **必填** | 卡片窗 outer 左上角绝对物理 x（:15-16） |
| `y` | i32 | **必填** | 同上 y |
| `width` | u32 | **必填** | 卡片窗 **inner**（客户区）物理宽（记录时传 `inner_size`，lib.rs:1310、2020-2024；建窗时按 inner 恢复 lib.rs:1228-1296） |
| `height` | u32 | **必填** | inner 物理高，同上 |
| `monitor_name` | Option<String> | `null` | 所在显示器设备名（:19-20） |
| `offset_x` | i32 | `0` | 相对显示器原点物理偏移 x（:21-22） |
| `offset_y` | i32 | `0` | 同上 y（:23-24） |
| `zoom` | f64 | `1.0` | 该卡片独立缩放，写入时钳制 [0.5, 2.0]（:25-26、180-191）；`record` 时保留旧 zoom 不覆盖（:210） |
| `attached_to_main` | bool | `false` | 是否贴附主窗（:27-28） |
| `attached_offset_y` | i32 | `0` | 贴附时卡片 outer y − 主窗 outer y，物理像素（:29-30；lib.rs:1786） |
| `attached_width_ratio` | Option<f64> | `null` | 贴附宽 / 主窗卡片区宽，现行恒 1.0（:31-32） |
| `attached_height_ratio` | Option<f64> | `null` | 卡片 inner 高 / 主窗 inner 高（:33-34） |
| `attached_main_height` | Option<u32> | `null` | 记录比例时主窗 inner 高（物理）；缺失 = 旧版存档标志，贴附高度不随主窗缩放直至 rebase（:35-38 注释） |
| `attached_offset_y_ratio` | Option<f64> | `null` | `attached_offset_y` / 主窗 outer 高（:39-40） |

- 读：进程内 `OnceLock<Mutex<HashMap>>` 首次访问时整表载入，之后以内存为准（:47、62-76）。文件缺失 → 空表；解析失败 → `eprintln!` 后**整表回空**（:68-72），不备份——即一份坏文件丢全部卡片状态。单条记录缺必填字段（x/y/width/height）也会导致整表解析失败（serde Map 值类型不符）。
- 位置恢复 `resolve_position`（:135-170）：① 同名显示器 → 原点+offset；② 否则存档矩形与任一显示器矩形**相交**（不要求左上角在屏内，与主窗判定不同）→ 用绝对 (x,y)；③ 否则第一块显示器原点 +(32,32)；无显示器 → `None`（上层再退默认位置）。
- 写：整表快照写盘（每次写全表 pretty JSON）。触发点：
  - `record`（建窗后、卡片 Moved/Resized）：更新内存，节流 2s 写盘（:11、193-255）；保留旧 zoom 与全部贴附字段，只更新 x/y/width/height/monitor/offset（:210-246）。
  - `set_zoom`、`attach_to_main`、`detach_from_main`、`remove`：立即写盘，不节流（:180-191、257-314）。detach 清空全部贴附字段（offset_y=0、比例=None）；attach 写入 offset_y/三比例/main_height（main_height 下限 1）。
  - `flush`（退出路径）：整表立即写盘（:316-318）。⚠️ 即使表为空也会写出 `{}` 文件。
- 写失败只 `eprintln!`（:78-103），除 `set_zoom` 的「卡片不存在」外不向前端报错。


---

## 6. Manifest、NSIS、资源与 capabilities

### 6.1 Windows manifest（build.rs 全文 41 行）

`build.rs` 把自定义 manifest 经 `tauri_build::WindowsAttributes::app_manifest()` 注入（build.rs:33-41），替换 tauri-build 默认 manifest。原文要点（build.rs:11-31）：

```xml
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
    </windowsSettings>
  </application>
</assembly>
```

要点：Common Controls 6.0 依赖（注释 build.rs:7-10 强调 app_manifest 是替换而非合并，漏了控件外观退化）、`requireAdministrator` + `uiAccess=false`、PerMonitorV2 + 旧式 `true/pm` 双写。**没有**长路径（`longPathAware`）、没有 `supportedOS`、没有 activeCodePage——计划要求原生构建补长路径，现版确实没有。图标与 VERSION 资源由 tauri-build 一并编译，注释警告不要再手动跑 tauri-winres 否则 CVT1100 资源重复（build.rs:34-43）。

`src/main.rs`（6 行）：release 版 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`，`main()` 只调 `hwdash_lib::run()`。

### 6.2 tauri.conf.json（42 行）与 NSIS

| 项 | 值 | 行号 |
|---|---|---|
| productName | `HWDash` | :3 |
| version | `0.4.6`（与 Cargo.toml version 一致） | :4 |
| identifier | `com.dylan.hwdash` | :5 |
| build.beforeDevCommand / devUrl | `npm run dev` / `http://localhost:5173` | :7-8 |
| build.beforeBuildCommand / frontendDist | `npm run build` / `../dist` | :9-10 |
| app.windows | `[]`（手动建窗，§3.1） | :13 |
| app.security.csp | `default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; connect-src 'self' ipc: http://ipc.localhost`——注意 connect-src 不含 localhost:7453，这正是硬件数据必须经 Rust 代理的原因（lib.rs:830-831 注释） | :14-16 |
| bundle.active / targets | `true` / `"all"` | :19-20 |
| bundle.windows.nsis | 仅 `installMode: "perMachine"` 一项 | :21-25 |

NSIS 除 installMode 外**无任何自定义**：无 installerIcon、无 languages、无自定义脚本/钩子、无安装目录名覆盖、无卸载保留数据选项——全走 Tauri NSIS 模板默认。原生版自写 NSIS 时需自行复刻 Tauri 模板行为（安装识别、快捷方式、卸载项等），仓库内无现成 .nsi 可抄（src-tauri 下无 nsis 目录）。

### 6.3 资源与 externalBin

- `bundle.externalBin: ["binaries/hwdash-sidecar"]`（tauri.conf.json:33-35）。Tauri 约定源文件须带目标三元组后缀（`binaries/hwdash-sidecar-x86_64-pc-windows-msvc.exe`），安装后落地为 exe 同目录 `hwdash-sidecar.exe`——与 §1.1 查找路径第 1 条对应。当前检出中 `src-tauri/binaries/` 目录不存在（sidecar 构建产物不入库，`.gitignore` 未显式忽略它，属未跟踪/未生成状态，未确认其 git 忽略方式）。
- `bundle.resources`（tauri.conf.json:36-40）三项，均为「源路径 → 安装后 exe 同目录文件名」直映射：
  - `resources/PresentMon64.exe` → `PresentMon64.exe`（仓内实存，956,768 字节）
  - `resources/PresentMon-LICENSE.txt` → 同名（1,067 字节）
  - `resources/PresentMon-THIRD-PARTY.txt` → 同名（6,457 字节）
- `bundle.icon`（tauri.conf.json:26-32）：`icons/32x32.png`、`icons/128x128.png`、`icons/128x128@2x.png`、`icons/icon.icns`、`icons/icon.ico`。仓内 icons/ 另有一堆未被 conf 引用的尺寸（64x64、Square*、StoreLogo、android/、ios/ 等 Tauri 脚手架默认图标），托盘图标取自 default window icon（§4）。
- Rust 代码不直接引用 PresentMon 路径——PresentMon 由 sidecar 启动（Rust 侧仅停 ETW 会话，§1.7）；sidecar 如何定位 PresentMon64.exe 未确认（推测同目录）。

### 6.4 capabilities/default.json（22 行）

- identifier `default`，作用窗口 `["main", "widget-*"]`（:3-5）。
- permissions（:6-21）：`core:default`、`opener:default`、`core:app:allow-register-listener`、`core:event:allow-listen`、`core:window:allow-show`、`allow-hide`、`allow-set-focus`、`allow-inner-position`、`allow-scale-factor`、`allow-cursor-position`、`allow-set-size`、`allow-set-min-size`、`allow-close`、`allow-start-dragging`、`core:tray:default`。
- 这份清单反推前端直接调用的窗口 API：show/hide/聚焦、查 inner 位置与 scaleFactor、查光标位置、设尺寸/最小尺寸、关闭、startDragging 拖动、监听 event。前端确切用法未确认。原生版无此概念，但这份清单是「前端需要哪些窗口能力」的对照表。

### 6.5 .gitignore（src-tauri/.gitignore，7 行）

仅 `/target/` 与 `/gen/schemas`。`binaries/`、`webview-data/`、三份 JSON、日志文件均不在此忽略（运行时文件落在 exe 同目录，开发时 exe 在 target 下故被 /target/ 覆盖；根目录 .gitignore 未在本次范围，未确认）。

---

## 7. Cargo 依赖清单与迁移取舍（Cargo.toml，47 行）

包信息：name `hwdash`，version `0.4.6`，description `Hardware Dashboard - LibreHardwareMonitor Sidecar`，authors `["Dylan"]`，edition 2021（Cargo.toml:1-6）。`[lib]` name `hwdash_lib`，crate-type `["staticlib", "cdylib", "rlib"]`（:10-15，Tauri 移动端脚手架遗留，桌面原生版不需要）。**无 `[profile.release]` 段**——现版未开 LTO/strip/opt-level 优化（计划第 3 波要加，现版基线即默认 release）。

| 依赖 | 版本/features | 代码中实际用途 | 迁移判断 |
|---|---|---|---|
| `tauri` | 2，features `tray-icon`、`custom-protocol`（:34） | 全部：建窗、托盘、command/event、Monitor/PhysicalPosition 等类型（lib.rs、settings.rs、window_state.rs、widget_window_state.rs 均依赖其类型） | **移除**（迁移目标本身）。注意 window_state/widget 借用了 Tauri 的 `Monitor`/`PhysicalPosition`/`PhysicalSize` 类型，原生版需自有等价类型 |
| `tauri-plugin-opener` | 2（:35） | 仅 `lib.rs:1838` 注册插件，Rust 侧零调用 | **移除**；前端若用它打开链接/文件，原生版用 ShellExecute 等价（前端是否使用未确认） |
| `serde` | 1，`derive`（:36） | 三份 JSON 结构体的 Serialize/Deserialize（settings.rs:1、window_state.rs:10、widget_window_state.rs:3） | **保留** |
| `serde_json` | 1（:37） | JSON 读写、天气响应解析（lib.rs:901）、配色容错解析的 Value（settings.rs:2）、硬件数据 HashMap 解析（lib.rs:712-715） | **保留** |
| `reqwest` | 0.11，default-features=false，`rustls-tls`+`json`（:38） | 三个 HTTP 客户端（§1.9）：硬件/health/HDD/天气 | **移除**，按计划换 ureq（同步）。注意 reqwest 0.11 的连接池复用语义，ureq 需自管 Agent 复用 |
| `tokio` | 1，features `process`、`io-util`、`time`（:39） | 代码中**仅** `tokio::time::sleep(75ms)` 一处（lib.rs:1128，在 `tauri::async_runtime::spawn` 里）；`process`/`io-util` feature 无对应代码（sidecar 用 std::process）。async command 的运行时由 Tauri 提供 | **移除**；75ms 去抖原生版用窗口定时器/消息实现 |
| `windows-sys` | 0.61，仅 Windows target，features `Win32_Foundation`、`Win32_UI_Input_KeyboardAndMouse`、`Win32_UI_WindowsAndMessaging`（:26-31） | 仅贴附 owner 设置：`SetWindowLongPtrW`/`SetWindowPos`/`GetLastError`/`SetLastError` 及常量（lib.rs:16-22、1588-1625）。`KeyboardAndMouse` feature 无对应代码 | 按计划换 `windows` crate（COM 齐全）；owner 设置逻辑保留移植 |
| `indexmap` | 1.9，`std`，dependencies 与 build-dependencies 各声明一次（:24、:46） | 代码中**零直接使用**；纯为修复 schemars 0.8.22 与 indexmap 1.9.3 的 feature 冲突（注释 Cargo.toml:40-45、17-23） | **移除**（随 Tauri/schemars 一起消失） |
| `tauri-build`（build-dep） | 2（:17） | build.rs 注入 manifest + 编译图标/VERSION 资源（build.rs:44-46） | **移除**；原生版需自备资源编译（.rc + manifest 嵌入，计划工程段已列） |

其他工程事实：

- `Cargo.lock` 存在于仓内（src-tauri/Cargo.lock，未逐项分析）。
- 无 workspace 配置（src-tauri 独立 crate）；无 `rust-toolchain` 约束（本次范围未见，未确认根目录有无）。
- 测试：settings.rs 内 8 个单元测试（配色容错、旧版兼容、合并逻辑，settings.rs:315-545），lib.rs 内 6 个贴附几何测试（lib.rs:431-533）；window_state/widget_window_state 无测试。原生版移植时这 14 个测试是现成的契约回归集。

---

## 8. 迁移时需特别注意的现存行为/隐患汇总

1. **守护线程不查停机标记**（§1.5）：退出清理与守护重启存在理论竞态，原生版加显式停机检查。
2. **主窗位置恢复按逻辑坐标传物理值**（§3.1）：100% 缩放假设，混合 DPI 下偏位；卡片窗已做正确换算，主窗没有。
3. **三份 JSON 的「原子写」先删后 rename**（§5 共同约定）：中断丢文件，且无 fsync、无损坏备份；settings/window-state/widget-state 损坏均整份（整表）回默认/空。
4. **HTTP 不查状态码**（§2.1 #1/#2）：health 只要连通就算 Connected；hardware 的错误页若是合法 JSON 会被当数据。
5. **天气无失败回退**（§2.1 #4）：缓存仅 60s 且只存一份，请求失败直接 Err，不回旧值（计划要求显示缓存并标注过期，现版 Rust 侧不满足，靠前端兜底与否未确认）。
6. **吸附贴显示器全矩形而非工作区**（§3.4），且吸附对象不含主窗；吸附在拖动中（每次 Moved）就生效。
7. **托盘无 TaskbarCreated 重注册、无 tooltip、左键只显示不切换**（§4）。
8. **日志 eprintln 在 release 无控制台不可见**（§1.8）；诊断时间戳为 UTC 非本地时间。
9. **sidecar 假死不重启**（§1.5）：守护只看进程存活。
10. **`get_detached_widgets` 语义是「有存档的卡片」而非「打开中的窗口」**（§2.1 #9），含贴附中的卡片。
11. **manifest 无长路径声明**（§6.1）；NSIS 除 perMachine 外全默认、无现成脚本可抄（§6.2）。
12. **无单实例机制**（Rust 侧无 single-instance 插件/互斥体）：现版可多开，靠临时文件名带 PID 与 sidecar 端口冲突重试硬扛；计划的 Global 互斥体是新增行为。
