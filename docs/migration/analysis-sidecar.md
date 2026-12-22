# HWDash sidecar 契约清单（第 0 波冻结用）

> 范围：`hwmon-sidecar/`（`Program.cs`、`HwMonitorSidecar.csproj`、`build.ps1`）、`scripts/`、`tests/`、`package.json`、`README.md`、`CHANGELOG.md`、`docs/KNOWN-FACTS.md`、`AGENTS.md`；版本号一节额外核对了 `src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`package-lock.json`。
> 每条标注来源文件。查不到/代码未写明的写「未确认」，不推测为事实。
> 结论先行：迁移不改 sidecar。Rust 侧只需按本文契约启动 sidecar、读 `READY`、轮询 HTTP、退出时回收；PresentMon / ETW / PawnIO / 前台筛选全部在 sidecar 内部，Rust 不碰（唯一例外见 §4 末尾的兜底清理提醒）。

## 1. HTTP 接口

来源：`hwmon-sidecar/Program.cs` 的 `Main` 监听循环与 `BindListenerWithRetry`；`AGENTS.md`（localhost 约束）。

### 1.1 通用规则

- 监听前缀写死 `http://localhost:{port}/`（`HttpListener.Prefixes`）。**只认 `localhost` 这个 Host**，用 `127.0.0.1` 访问会失败（`AGENTS.md` 明示；`scripts/repro_client_disconnect.py` 是靠 socket 连 127.0.0.1 但手写 `Host: localhost` 头绕过）。Rust 侧 URL 必须写 `http://localhost:7453/...`，不要写 127.0.0.1。
- 端口来源：命令行**第一个参数**能解析为整数时用它，否则默认 `7453`（常量 `DefaultPort`）。注意顺序敏感：若第一个参数是 `--parent-pid=NNN`，整数解析失败，端口回落 7453——即自定义端口必须放在参数表第一位。端口范围无校验，非法端口的行为**未确认**（代码只捕获 `HttpListenerException`）。
- 无 token、无任何鉴权；不读请求体；不解析 query string（路由只看 `Url.AbsolutePath`，query 被忽略）。
- 路由是**精确字符串匹配、大小写敏感**。下表之外的路径一律 404。
- **方法基本不校验**：除 `OPTIONS` 外，GET/POST/PUT/DELETE 等任何方法走同一处理。注释里说 hdd-refresh 是「POST（或 GET）」，实际代码对所有方法一视同仁。
- 所有响应（含 404）都带 CORS 头：`Access-Control-Allow-Origin: *`、`Access-Control-Allow-Methods: GET, OPTIONS`。
- `OPTIONS`（任意路径）→ 状态码 `204`，空体，立即关闭。
- 成功响应状态码未显式设置，即默认 `200`。代码中显式设置的状态码只有 204 与 404。
- **单线程顺序处理**：主循环 `listener.GetContext()` 逐个处理请求。慢请求（如 `/api/hdd-refresh`、`/api/sensors` 的同步采集）会阻塞其后所有请求，包括 `/health`。Rust 侧超时与单飞设计要按这个模型考虑。
- 失败行为：
  - 客户端中途断开抛 `HttpListenerException`（如 1229 broken pipe）：只放弃该请求，继续服务，不退出。仅错误码 `995`（监听器被关）时跳出主循环、进程结束。
  - 其他异常：只记日志（默认日志关闭，见 §3.5），**不回 500、不显式关闭响应**，循环继续。该连接在客户端侧的表现（挂起至超时还是被重置）**未确认**。
  - 请求处理耗时 ≥500ms 记一条 `SLOW` 日志（默认关闭）。

### 1.2 端点逐个

| 路径（完整 URL 以默认端口为例） | 方法 | 请求参数 | 响应 | 状态码 | 备注 |
|---|---|---|---|---|---|
| `http://localhost:7453/api/hardware`，及别名 `/`、`http://localhost:7453/api/hardware/` | 任意（约定 GET） | 无 | JSON 对象，**全部值为字符串**（`Dictionary<string,string>`），不缩进；`Content-Type: application/json; charset=utf-8`。字段见 §2 | 200 | 读后台缓存快照，通常毫秒级返回；缓存超过 800ms 未更新时走同步采集慢路径（见 §1.3） |
| `http://localhost:7453/api/hdd-refresh`，及别名 `.../api/hdd-refresh/` | 任意（注释称 POST 或 GET） | 无 | 与 `/api/hardware` **完全同构**的 JSON（强制刷新全部机械盘后重新采集映射的完整数据，含 `__admin`、`__pawnio_status`） | 200 | 同步执行：持采集锁强制 `Update()` 每块 `/hdd/` 盘（注释实测单次约 320ms）再全量采集，期间阻塞其他 HTTP 请求；结果同时发布为新缓存快照 |
| `http://localhost:7453/api/sensors`，及别名 `.../api/sensors/` | 任意（约定 GET） | 无 | JSON 对象，**值为 JSON 数字**（float），缩进排版；键为原始传感器路径 `{硬件类型}/{硬件名}/{传感器类型}/{传感器名}`，存储硬件的硬件名带 ` #磁盘号` 后缀；只含当前有读数（`Value.HasValue`）的传感器，条数随硬件动态变化（注释称本机约 259 条）。不含 `__admin`/`__pawnio_status` | 200 | **不走缓存**：每次请求同步全量采集（持采集锁递归 `UpdateAndCollect`，含降频跳过规则），可能明显慢于 `/api/hardware`。属诊断端点（`scripts/probe_sensor_persistence.py` 在用），面板不应轮询它 |
| `http://localhost:7453/health`，及别名 `http://localhost:7453/api/health` | 任意（约定 GET） | 无 | 固定字节 `{"ok":true}`；`Content-Type: application/json`（无 charset） | 200 | 只证明 HTTP 循环在响应，不检查传感器/PresentMon/缓存新鲜度。注意**没有尾斜杠别名**：`/health/`、`/api/health/` 返回 404 |
| 其他一切路径 | 任意 | — | 空体（未设置 Content-Type/Content-Length），带 CORS 头 | 404 | 含 `/api/verify-mapping`——`docs/KNOWN-FACTS.md` 提到它曾是临时端点，当前代码中**不存在**，请求它得 404 |

### 1.3 数据新鲜度与采集节奏（Rust 轮询需知）

来源：`hwmon-sidecar/Program.cs`（`StartBackgroundRefresher`、`RefreshOnce`、`ReadSensors` 及各降频常量）；`docs/KNOWN-FACTS.md` §三、§八。

- sidecar 后台线程自驱采集：启动后立即刷一轮，之后每轮「采集 + `Thread.Sleep(400ms)`」，即实际周期 = 采集耗时 + 400ms；上一轮未完则跳过本拍不堆积。名义 2Hz，KNOWN-FACTS 实测约 447ms/轮（2026-11-05 数据，仅供参考）。
- `/api/hardware` 读不可变缓存快照、不加采集锁；快照年龄 < 800ms（`RefreshInterval 400ms + CacheTtl 400ms`）直接返回拷贝；≥800ms 视为后台刷新器异常，请求线程同步采集一次并发布新快照。Rust 500ms 轮询与之配套，正常永远走快路径。
- 降频（跳过 `Update()` 时 LHM 保留旧值，不清零）：机械盘（Identifier `/hdd/` 前缀）**永不自动读**，只在启动预热和 `/api/hdd-refresh` 时读；SSD/NVMe 5 秒；GPU 1 秒。
- 传感器历史缓存已关闭（`ValuesTimeWindow = 0`，含子硬件与空读数传感器），曲线历史由前端自己维护——原生前端需同样自维护。

## 2. `/api/hardware` 全部字段

来源：`hwmon-sidecar/Program.cs` 的 `MapSensors`、`MapStorageSensors`、`MapNetworkSensors`、`PresentMonBridge.Query`，及 `Main` 中追加的两个元字段。

总规则：

- **所有值都是 JSON 字符串**，数字也是字符串（如 `"72"`、`"23.5"`），小数点为不变文化格式。Rust 侧需自行 parse。
- 绝大多数字段以「值 > 0 才输出读数」为判据：传感器缺失、读数为 0 或负数时输出该字段的空值表示。**真实的 0 与缺失不可区分**（如 GPU 风扇停转与无风扇都显示 `0`；CPU 风扇 0 转显示 `--`）。
- 固定字段共 41 个（含 2 个元字段），另加每块盘 5 个、每块网卡 4 个动态字段；盘/网卡数量少时对应键**直接缺席**（无占位），Rust 侧必须容忍键不存在。`scripts/stress_concurrency.py` 以「字段数 ≥60」作为本机完整性判据，可作参考量级。
- 单位中代码注释未明示、按 LibreHardwareMonitor 传感器类型惯例标注的，标「（惯例）」。

### 2.1 CPU 与主板（11 个）

| 键 | 含义 | 格式 | 空值 | 单位 |
|---|---|---|---|---|
| `TCPU` | CPU 温度（Package 优先） | 整数 `F0` | `"0"` | °C |
| `SCPUUTI` | CPU 总利用率 | `F1` | `"0"` | % |
| `SCPUMAX` | CPU 单核最高负载 | `F1` | `"0"` | % |
| `SCPUCLK` | CPU 最高核心频率（请求频率） | `F0` | `"0"` | MHz（惯例） |
| `SCPUCLKEFF` | CPU 最高单核有效频率 | `F0` | `"0"` | MHz（惯例） |
| `VCPU` | CPU 电压 Vcore（取主板 SuperIO） | `F3` | `"--"` | V |
| `PCPUPKG` | CPU 封装功耗 | `F1` | `"0"` | W |
| `TCHIP` | 芯片组/PCH 温度 | `F0` | `"--"` | °C |
| `TVRM` | VRM 温度 | `F0` | `"--"` | °C |
| `FCPU` | CPU 风扇转速 | `F0` | `"--"`（含真实 0 转） | RPM（惯例） |
| `FCHA1` | 机箱风扇 1 转速 | `F0` | `"--"`（含真实 0 转） | RPM（惯例） |

注：`TCHIP`/`TVRM`/`FCPU`/`FCHA1`/`VCPU` 的通用编号传感器兜底（如 `Temperature #2`、`Fan #1`）只对 WMI 确认的 Gigabyte X870 AORUS ELITE WIFI7 启用，其他主板只按语义名匹配、匹配不到即 `--`（`AGENTS.md`、`CHANGELOG.md` 0.4.6）。

### 2.2 GPU（15 个，取首选独显：NVIDIA > AMD RX > AMD 其他 > Intel）

无 GPU 传感器时以下 15 键全部为 `"0"`（仍存在）。

| 键 | 含义 | 格式 | 空值 | 单位 |
|---|---|---|---|---|
| `TGPU1` | GPU 核心温度 | `F0` | `"0"` | °C |
| `TGPU1MEM` | GPU 显存/热点温度（≥250 视为未就绪过滤） | `F0` | `"0"` | °C |
| `SGPU1UTI` | GPU 核心利用率 | `F1` | `"0"` | % |
| `SVMEMUSAGE` | GPU 显存利用率 | `F1` | `"0"` | % |
| `SGPU1CLK` | GPU 核心时钟 | `F0` | `"0"` | MHz（惯例） |
| `SGPU1MEMCLK` | GPU 显存时钟 | `F0` | `"0"` | MHz（惯例） |
| `PGPU1` | GPU 整卡功耗 | `F1` | `"0"` | W |
| `PGPU1CORE` | GPU 核心功耗（LHM 挂在 Load 类别下） | `F1` | `"0"` | W（注释以 W 计） |
| `SPCIE1RX` | PCIe 接收吞吐 | `F2` | `"0.00"` | MB/s（bytes/s ÷ 1048576，实为 MiB/s） |
| `SPCIE1TX` | PCIe 发送吞吐 | `F2` | `"0.00"` | MB/s（同上） |
| `VGPU1` | GPU 核心电压 | `F3` | `"0"` | V |
| `DGPU1` | GPU 风扇 1 | `F0` | `"0"` | 优先 Fan 传感器为 RPM；回退 Control 传感器时为 %——**单位随来源变化** |
| `DGPU1GPU2` | GPU 风扇 2 | `F0` | `"0"` | 同 `DGPU1` |
| `SUSEDVMEM` | 已用显存 | `F0` | `"0"` | MB |
| `SFREEVEM` | 空闲显存（注意拼写是 `VEM` 不是 `VMEM`） | `F0` | `"0"` | MB |

### 2.3 内存、运行时间、IP（8 个）

| 键 | 含义 | 格式 | 空值 | 单位 |
|---|---|---|---|---|
| `SUSEDMEM` | 已用物理内存 | `F0` | `"0"` | MB（LHM GB × 1024） |
| `SFREEMEM` | 可用物理内存 | `F0` | `"0"` | MB（同上） |
| `TDIMM1` | 内存条 1 温度 | `F1` | `""`（空串） | °C |
| `TDIMM2` | 内存条 2 温度 | `F1` | `""` | °C |
| `TDIMM3` | 内存条 3 温度 | `F1` | `""` | °C |
| `TDIMM4` | 内存条 4 温度 | `F1` | `""` | °C |
| `SUPTIME` | 系统运行时间 | `"{天}d {HH}:{MM}:{SS}"`，如 `3d 04:05:06` | 无（恒有值） | — |
| `SPRIIPADDR` | 首选局域网 IPv4 | 点分十进制字符串 | 无候选时 `"127.0.0.1"` | — |

`TDIMM1..4` 四键恒存在；没插的条位是空串（不是 null、不是 `"0"`），与 `docs/KNOWN-FACTS.md` §七一致。

### 2.4 FPS 与帧指标（5 个，PresentMon 来源）

| 键 | 含义 | 格式 | 空值 | 单位 |
|---|---|---|---|---|
| `SRTSSFPS` | 前台应用帧率（历史键名，**不读 RTSS 共享内存**，来源是 PresentMon） | `F1` | `"0"` | fps |
| `SFRAMETIME` | 帧时间（**最新一帧**的 MsBetweenPresents，非平均） | `F1` | `"0"` | ms |
| `SGPUBUSY` | GPU 忙时（约 1 秒窗口平均） | `F1` | `"0"` | ms |
| `SGPULATENCY` | GPU 延迟（约 1 秒窗口平均） | `F1` | `"0"` | ms |
| `SCPUBUSY` | CPU 忙时（约 1 秒窗口平均） | `F1` | `"0"` | ms |

PresentMon 未运行/被禁用/前台无呈现活动/帧数不足 2 时五键全 `"0"`，不影响其他字段。详见 §4。

### 2.5 存储（动态，每盘 5 键，最多 8 盘）

`n` 从 1 起，按盘符字母升序、无盘符的排最后按型号名；超过 8 块的盘被丢弃。没有盘时无任何 `SDISK*`/`TDISK*` 键。

| 键 | 含义 | 格式 | 空值 | 单位 |
|---|---|---|---|---|
| `SDISK{n}NAME` | 盘型号名（trim 后） | 字符串 | 无（有盘即有值） | — |
| `SDISK{n}LETTER` | 盘符，如 `"C:"`（多分区只取第一个） | 字符串 | `""`（查不到映射） | — |
| `TDISK{n}` | 盘温度 | `F0` | `"--"` | °C |
| `SDISK{n}R` | 实时读速率 | `F1` | `"0.0"` | MB/s（bytes/s ÷ 1048576） |
| `SDISK{n}W` | 实时写速率 | `F1` | `"0.0"` | MB/s（同上） |

注意机械盘温度/速率在两次手动刷新之间是启动预热或上次刷新的旧值（§1.3）。

### 2.6 网络（动态，每网卡 4 键，无上限）

只含物理网卡（WMI `Win32_NetworkAdapter` 的 PNPDeviceID 以 `PCI\` 或 `USB\` 开头；查询失败则不过滤）。按网卡名排序编号。**没有累计上传字段**。

| 键 | 含义 | 格式 | 空值 | 单位 |
|---|---|---|---|---|
| `SNIC{n}NAME` | 网卡连接名（真名，前端选择菜单用） | 字符串 | 无 | — |
| `SNIC{n}DLRATE` | 下载速率 | `F2` | `"0.00"` | KB/s（bytes/s ÷ 1024） |
| `SNIC{n}ULRATE` | 上传速率 | `F2` | `"0.00"` | KB/s（同上） |
| `SNIC{n}TOTDL` | 累计下载 | `F1` | `"0.0"` | MB（LHM GB × 1024） |

无任何网卡时只输出 `SNIC1DLRATE="0.00"`、`SNIC1ULRATE="0.00"`、`SNIC1TOTDL="0.0"`，**不输出 `SNIC1NAME`**——这个不对称 Rust 侧要处理。

### 2.7 元字段（2 个，HTTP 层追加，`/api/hardware` 与 `/api/hdd-refresh` 都有）

| 键 | 取值 | 说明 |
|---|---|---|
| `__admin` | `"true"` / `"false"`（小写字符串） | sidecar 是否以管理员运行，启动时判定一次。非管理员不退出，只可能缺传感器 |
| `__pawnio_status` | `"installed"` / `"missing"` / `"unknown"` | 见 §5 |

## 3. sidecar 启动、READY、父进程监控、退出、日志

来源：`hwmon-sidecar/Program.cs`（`Main`、`ParseParentPid`、`StartParentWatchdog`、`BindListenerWithRetry`、日志相关静态成员）。

### 3.1 启动参数

- 位置参数 1（可选）：端口整数，缺省/不可解析 → `7453`。自定义端口必须放第一位（见 §1.1）。
- `--parent-pid=<PID>`（可选，任意位置，取第一个匹配且 >0 的）：启用父进程监控。Rust 侧应传自己的 PID，即计划中的 `--parent-pid=<HWDash PID>`。
- 其他参数一律忽略。无 `--help`。
- 环境变量两个：
  - `HWDASH_SIDECAR_LOG`：存在且不为 `"0"` 时启用诊断日志（§3.5）；默认关闭。
  - `HWDASH_DISABLE_PRESENTMON`：值为 `1`/`true`/`yes`（不分大小写）时禁用 PresentMon，帧指标恒 `"0"`（§4）。
- 工作目录无要求：日志、PresentMon 都按 exe 所在目录（`AppContext.BaseDirectory`）定位。Rust 侧把 `PresentMon64.exe` 放在 sidecar exe 同目录即可，cwd 随意。

### 3.2 启动顺序与 READY 信号

顺序：初始化日志 → 判定管理员 → 检测 PawnIO → 打开 LHM（CPU/GPU/内存/主板/网络/存储全开）→ 5 轮传感器预热（每轮间隔 200ms）→ HDD 温度重试（最多 10 次、间隔 300ms）→ WMI 预热（盘符、物理网卡、主 IP、主板型号）→ 启动父进程监控 → 绑定端口（重试见下）→ 注册退出清理 → 启动后台刷新线程 → 输出 READY → 进入 HTTP 循环。

- **READY 信号确切形式：stdout 一行原文 `READY` 后换行，并显式 Flush。** 无文件信号、无接口信号。stdout 除此之外不写任何东西（绑定重试等信息都走 stderr），Rust 侧读 stdout 行、精确匹配 `READY` 即可。
- READY 在端口绑定成功、后台刷新线程启动之后发出；但后台第一轮采集是异步的，READY 时缓存可能尚未发布——紧接着的第一次 `/api/hardware` 可能走同步采集慢路径（§1.3），Rust 侧首请求超时要留足。
- PresentMon **不在启动时拉起**，而是第一次映射帧指标时懒启动（后台第一轮采集即触发）。READY 不代表 FPS 已就绪。
- 端口绑定重试：占用时每 500ms 重试、共 10 次（每次新建 `HttpListener`），每次失败往 stderr 写一行 `[hwdash-sidecar] Failed to bind port {port} (attempt {n}/10): ...`（不受日志开关控制）；10 次全失败写一行 `Gave up binding port ...` 后以**退出码 2** 结束。Rust 侧守护逻辑可据退出码 2 区分「端口被占」与其他崩溃。

### 3.3 父进程监控

- 传了 `--parent-pid` 才启用；启动时先取父进程启动时间做指纹，取不到（如 PID 不存在）则往 stderr 写 `Parent watchdog disabled: ...` 并**放弃监控、继续运行**（宁残留不误杀）。
- 监控线程每 1 秒查一次：进程不存在，或同 PID 但启动时间不同（PID 被复用）→ 往 stderr 写 `Parent process {pid} is gone, exiting.` 后 `Environment.Exit(0)`。
- 读启动时间偶发失败时保守跳过本轮，不退出。
- 含义：Rust 主进程无论正常退出、崩溃还是被强杀，sidecar 最迟约 1 秒后自退（退出码 0）。Rust 侧正常退出流程仍应主动回收子进程，不要只靠这个兜底（端口释放时机、ETW 清理都更可控）。

### 3.4 退出行为

- **没有 HTTP 关停端点、没有 stdin 命令**。退出路径只有：父进程消失（Exit 0）；监听器被关（错误码 995，主循环结束，退出码 0）；端口绑定失败（退出码 2）；外部终止（TerminateProcess 等）；Ctrl+C（`CancelKeyPress` 处理器只做 ETW 清理、不取消终止，之后进程按默认行为结束）。
- `AppDomain.ProcessExit` 与 `Console.CancelKeyPress` 都注册了 `PresentMonBridge.StopSession()`（`logman stop "hwdash-fps" -ets`），无条件注册——**即使 PresentMon 被环境变量禁用、从未启动，退出时也会执行这条 logman stop**。这正是计划里提醒的：测试实例正常退出会清掉同名 `hwdash-fps` 会话，端口隔离挡不住。
- 被强杀时 ProcessExit 不跑：PresentMon 进程由 Job Object 连带杀死（§4），但 ETW 会话会残留为空转采集器，靠下次 sidecar 启动 PresentMon 前的孤儿清理 + `--stop_existing_session` 接管。
- 代码中未见 `Computer.Close()`/Dispose 调用，退出时 LHM 释放方式**未确认**（进程结束即回收，迁移无需处理）。

### 3.5 日志

- 默认**彻底关闭**：`HWDASH_SIDECAR_LOG` 未设或为 `"0"` 时，`Log()` 全部 no-op，不写文件、不写 stderr 诊断行（2026-11-10 按用户要求移除，见代码注释；`CHANGELOG.md` 0.4.5 亦记录保留此开关）。
- 启用时：exe 同目录 `hwdash-sidecar.log`（UTF-8 无 BOM、追加、AutoFlush）与 stderr 双写，行格式 `[{yyyy-MM-dd HH:mm:ss.fff}] {消息}`；单文件上限 2MB，启动时超限清空、运行期每 200 行检查并截断重写（不轮转多文件）。日志文件打不开只往 stderr 报一行，不影响功能。落 exe 同目录、不写 AppData，与项目约束一致（`AGENTS.md`）。
- **注意：有一批直写 stderr 的消息不受开关控制**，默认也会出现：端口绑定失败/成功（第 2 次后）/放弃、父进程监控禁用与触发、HDD 手动刷新完成（`[hwdash-sidecar] HDD manual refresh done`）、盘符/网卡 WMI 查询失败、PresentMon 启动/失败/Job Object 失败/孤儿会话清理。Rust 侧若把 stderr 转存文件（如旧版 `hwdash-sidecar.err.log`，见 `scripts/verify_log_rotation.py` 注释），要预期这些行存在；若丢弃 stderr，READY 判定不受影响（READY 在 stdout）。

## 4. PresentMon 管理（迁移不改，Rust 侧不碰）

来源：`hwmon-sidecar/Program.cs` 的 `PresentMonBridge` 与 `Program.GetDescendantPids`；`AGENTS.md`；`docs/KNOWN-FACTS.md` §十。

- 可执行文件定位：**只找 sidecar exe 同目录的 `PresentMon64.exe`**（`AppContext.BaseDirectory`），找不到就永不启动、帧指标恒 `"0"`，安静降级、不报错。Rust/打包侧的唯一职责：保证 `PresentMon64.exe` 与两份许可文本和 sidecar 同目录发布（现由 Tauri resources 配置完成，见 §6）。
- 启动时机：懒启动。每次查询帧指标（每轮映射查 5 次）先 `EnsureRunning`；子进程不在且距上次启动尝试 ≥10 秒才重试（限频）。被 `HWDASH_DISABLE_PRESENTMON` 禁用时连尝试都不做。
- 启动参数原文：`--output_stdout --no_console_stats --no_track_input --session_name hwdash-fps --stop_existing_session`。无控制台窗口，stdout/stderr 重定向；stderr 用 4096 字节定长缓冲异步排空丢弃（不积累）。
- ETW 会话名固定 `hwdash-fps`（独占，避免撞用户自己的 PresentMon 默认会话）。创建由 PresentMon 按 `--session_name` 完成，sidecar 不直接建会话。清理时机三处：① 每次（重）启动 PresentMon 前，先 `logman stop "hwdash-fps" -ets` 清孤儿，再靠 `--stop_existing_session` 接管；② sidecar 正常退出/Ctrl+C 时 `StopSession()` 同样 logman stop（无条件，见 §3.4）；③ 被强杀时无人清理，残留到下次启动的 ①。
- Job Object：无名 job，`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE (0x2000)`，句柄由 sidecar 持有终身不显式关闭；PresentMon 启动后立即 `AssignProcessToJobObject`。sidecar 无论正常退出还是被 TerminateProcess，内核连带杀死 PresentMon。创建/分配失败只写 stderr、退化为普通子进程，不阻断功能。
- 数据管线：PresentMon CSV 逐行读 stdout，第一行表头建列索引（按列名找 `ProcessID`、`MsBetweenPresents`、`MsGPUBusy`、`MsGPULatency`、`MsCPUBusy`，兼容列序变化；KNOWN-FACTS 记 2.5 版为 26 列，解析槽位开 64）。按 PID 存定长环形缓冲（240 帧、修剪保留约 2 秒），最多保留 8 个最近活跃进程。
- 前台筛选概要：取前台窗口 PID，先查其本身的帧环（游戏类），不中再查其子孙进程（Chromium/Electron 的渲染子进程，进程树枚举走 ToolHelp、缓存 2 秒），取帧数最多的子孙。在约 1 秒窗口（至少 2 帧）上算：FPS = 帧数×1000/窗口总帧时；帧时间 = 最新一帧；GPU 忙/延迟、CPU 忙 = 窗口平均。值 ≤0 或 >100000 回落 `"0"`。
- **Rust 侧不需要碰的**：PresentMon 参数、CSV 解析、Job Object、ETW 会话创建/清理、前台与子孙进程筛选、帧环缓冲——全部在 sidecar 内闭环。Rust 只读 §2.4 五个字段。
- 唯一要 Rust 留意的（计划已提及，此处确认）：计划要求主程序退出时对本实例 `hwdash-fps` 做兜底清理——sidecar 正常退出路径自己会清（§3.4），Rust 的兜底只覆盖 sidecar 被强杀等 ProcessExit 没跑到的情况；且因会话名全局固定，任何测试实例的启停都会影响生产会话，测试须用独立 Windows 环境（计划已如此规定）。

## 5. PawnIO 检测与 `__pawnio_status`

来源：`hwmon-sidecar/Program.cs` 的 `DetectPawnIoStatus` 与 `Main`；`AGENTS.md`；`README.md`；`CHANGELOG.md` 0.4.6。

- 检测方式：启动时、打开 LHM 之前，调用 `LibreHardwareMonitor.PawnIo.PawnIo.IsInstalled` 一次，结果缓存整个进程生命周期，**不复检**（装好驱动后须重启 sidecar/应用，`AGENTS.md` 的 UI 提示文案也是「安装驱动并重启」）。
- 取值枚举（字符串）：`"installed"`（已安装）、`"missing"`（未安装）、`"unknown"`（检测抛异常；也是字段初始值，但 READY 前必被覆盖，正常请求不会看到初始值）。
- `missing` 时只记一条日志（默认关闭），不退出、不降级其他功能；部分 CPU/主板传感器可能缺失（表现为相应字段空值）。PawnIO 是 LHM 0.9.4+ 的内核驱动依赖，LHM 不捆绑、不自动安装；sidecar 也不负责安装。
- Rust/UI 侧职责：读 `__pawnio_status`，`missing` 时状态灯提示（现 UI 为变黄 + 悬停提示）；`unknown` 的 UI 表现代码未规定，**未确认**，原生版需自定（建议按缺失同等提示或中性显示，集成时定）。

## 6. 构建与打包

来源：`hwmon-sidecar/build.ps1`、`hwmon-sidecar/HwMonitorSidecar.csproj`、`package.json`、`README.md`、`AGENTS.md`、`CHANGELOG.md`；版本号位置另核对 `src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`package-lock.json`。

### 6.1 sidecar 发布（build.ps1）

- 前置：.NET 8 SDK（脚本注释）。在 `hwmon-sidecar/` 下运行 `powershell -ExecutionPolicy Bypass -File .\build.ps1`。
- 参数：`-Release` 开关，**默认 `$true`**（要 Debug 须写 `-Release:$false`）；`-Output` 输出目录，默认 `../src-tauri/binaries`（相对脚本所在目录解析为绝对路径，自动建目录）。
- 发布命令实质：`dotnet publish -c Release -r win-x64 --self-contained true -p:PublishSingleFile=true -p:IncludeNativeLibrariesForSelfExtract=false -p:DebugType=None -p:DebugSymbols=false`。即 **win-x64 自包含单文件**，目标机无需预装 .NET 8 Runtime（`README.md`、`CHANGELOG.md` 0.4.6）。
- csproj：`net8.0`、`OutputType=Exe`、`AssemblyName=hwdash-sidecar`、唯一包依赖 `LibreHardwareMonitorLib 0.9.6`、Nullable/ImplicitUsings 开。csproj 内**未声明版本号**（程序集版本走 SDK 默认，确切值**未确认**；启动日志会打印它）。
- 输出文件名两个：`hwdash-sidecar.exe`，脚本再复制一份为 `hwdash-sidecar-x86_64-pc-windows-msvc.exe`（Tauri externalBin 命名约定）。发布成功但 exe 不存在则报错退出 1；publish 失败透传其退出码。
- `AGENTS.md` 要求改 sidecar 后同步 `src-tauri/binaries/` 下这两份 exe，检查更新时核对 SHA-256。原生迁移若不再用 Tauri externalBin，第二份带三元组后缀的副本是否还需要，取决于新打包方式——第 0 波应定死，避免双份漂移。
- `IncludeNativeLibrariesForSelfExtract=false` 意味着原生库不自解压；输出目录除两个 exe 外是否还有伴随文件，**未确认**（需在 Windows 上实际 publish 后清点；打包清单应以清点结果为准，不要假设只有一个 exe）。

### 6.2 现有全流程（旧版，基线与回滚对照用）

1. `npm install`（Node 18+；另需 Rust 工具链、Windows C++ Build Tools、.NET 8 SDK，`README.md`）。
2. 发布 sidecar：`hwmon-sidecar/build.ps1`（§6.1），产物进 `src-tauri/binaries/`。
3. 开发：`npm run tauri dev`。构建：`npm run tauri build`（`AGENTS.md` 写 `npm run tauri -- build`）。Tauri 配置的 beforeBuild 跑 `npm run build`（`tsc && vite build`），frontendDist 为 `../dist`。
4. 打包：Tauri bundle，NSIS `installMode=perMachine`；`externalBin` 带入 sidecar；resources 把 `src-tauri/resources/PresentMon64.exe` 与 `PresentMon-LICENSE.txt`、`PresentMon-THIRD-PARTY.txt` 放到安装目录（与 sidecar 同目录）。产物默认在 `src-tauri/target/release/bundle/nsis/`（`README.md`）。
5. 运行要求：Windows 10/11 x64、WebView2 Runtime、管理员权限（`build.rs` 注入 `requireAdministrator` manifest，`AGENTS.md`）；PawnIO 可选。

`package.json` 脚本全表：`dev`=vite、`build`=`tsc && vite build`、`preview`=vite preview、`tauri`=tauri CLI、`typecheck`=`tsc --noEmit`。没有 test/lint 脚本；sidecar 测试是独立的 dotnet 工程（§7.3）。

### 6.3 版本号位置（当前均为 0.4.6）

改版本需同步的手工文件（已核对）：

| 文件 | 位置 |
|---|---|
| `package.json` | 顶层 `"version": "0.4.6"` |
| `src-tauri/tauri.conf.json` | 顶层 `"version": "0.4.6"`（安装包版本来源） |
| `src-tauri/Cargo.toml` | `[package] version = "0.4.6"` |
| `CHANGELOG.md` | 最新条目标题 `## [0.4.6] - 2026-12-22` |

生成文件（随工具自动同步，不手工改）：`package-lock.json` 内两处 `0.4.6`（顶层与 `packages.""`，`npm install`/改 version 时更新）。`src-tauri/Cargo.lock` 中 hwdash 包版本本次未核对，标**未确认**（cargo 构建时自动更新）。sidecar 无版本号（§6.1）。README 内未见版本号。

## 7. scripts/ 与 tests/（基线测量相关）

### 7.1 性能基线可直接用的脚本

| 脚本 | 用途 | 用法与要点 |
|---|---|---|
| `scripts/measure-resources.ps1` | 精确测 CPU 与内存：对 `hwdash`、`hwdash-sidecar`、`PresentMon64`、`msedgewebview2` 全部进程，用 `TotalProcessorTime` 差除以墙钟得核当量、再除逻辑核数得任务管理器百分比；内存报 WorkingSet | `powershell -File scripts/measure-resources.ps1 -Seconds 60`（默认 20）。**与计划口径的差距**：报的是 WorkingSet 而非私有内存，且无句柄数——第 0 波基线要私有内存/句柄需另行补测（如 `PrivateMemorySize64`/`HandleCount`），不要把 WorkingSet 当私有内存记 |
| `scripts/measure-gpu.ps1` | 按进程/引擎测 GPU 利用率（`\GPU Engine(*)\Utilization Percentage` 计数器），标注哪些是本应用进程，另报 3D 引擎峰值 | `powershell -File scripts/measure-gpu.ps1 -Seconds 10`（默认 10）。注意报的是采样期**峰值**不是平均，基线记录时注明 |
| `scripts/verify_refresh_rate.py` | 验证 sidecar 采集节奏（读日志 `CYCLE#` 时间戳、按轮数差折算，目标 400ms±30%）+ `/api/hardware` 响应延迟（20 次，中位数应 <50ms） | `python scripts/verify_refresh_rate.py`。硬编码：日志路径 `D:\tools\HWDash\hwdash-sidecar.log`、端口 7453。**前置**：日志默认关闭（§3.5），须先以 `HWDASH_SIDECAR_LOG=1` 启动 sidecar 才有 CYCLE 行；路径与本机安装位置不符时先改脚本或对齐路径 |
| `scripts/stress_concurrency.py` | 并发压测：3 线程轮询 `/api/hardware` + 1 线程每秒 `/api/hdd-refresh`，共 12 秒，校验 JSON 完整、字段数 ≥60、统计慢请求与最大延迟，有错误退出码 1 | `python scripts/stress_concurrency.py`，打生产端口 7453（硬编码），要求 sidecar 已在跑。KNOWN-FACTS 记历史结果 142 请求/12 秒 0 错误、HDD 刷新期轮询最大延迟 0.44s |
| `scripts/probe_sensor_persistence.py` | 探针：连抓 8 次 `/api/sensors`（间隔 0.55s），检测传感器值是否 0/非 0 跳变（验证降频跳过 Update 时旧值保留） | `python scripts/probe_sensor_persistence.py`，硬编码 7453。基线期验证降频行为时用 |

测量方法论（`docs/KNOWN-FACTS.md` §一、§二，2026-11-05 实测）：禁用 `Get-Process.CPU`（整数秒精度）做精确测量，用 `TotalProcessorTime`；同时报核当量与整机百分比；本机 8 逻辑核；不拿启动首轮当稳态（首轮约 1.5s，稳态每轮 4~40ms）。历史稳态参考值（30 秒测量）：sidecar 0.031 核/0.384%，WebView2 GPU 进程 0.020 核、渲染进程 0.007 核，PresentMon64 0.003 核，hwdash.exe 0.002 核；HTTP 延迟约 1.0ms。这些是旧数据，**只能作量级参照，第 0 波须按计划口径重测**（面板可见、静置 5 分钟、私有内存、60 秒 CPU 采样等）。

### 7.2 其他脚本（非基线，列明防误用）

| 脚本 | 用途与注意 |
|---|---|
| `scripts/bench-nvidiasmi.ps1` | 独立测 nvidia-smi 轮询的 CPU 成本（1Hz/0.5Hz/紧循环三档），与 HWDash 无关，验证 NVAPI 本身开销。`-MeasureSeconds` 默认 15；在当前目录写 `nsmi_out.txt`/`nsmi_err.txt` 后删除 |
| `scripts/bench-nv-full.ps1` | 同上对照实验：nvidia-smi 查 3 字段 vs 18 字段、1Hz vs 5Hz。`-MeasureSeconds` 默认 15；同样写临时文件 |
| `scripts/freeze-watchdog.ps1` | 系统 freeze 捕获：每 3 秒探 Explorer 窗口响应性，连续 2 次无响应则抓 WPR trace、进程/线程、nvidia-smi、ETW 会话、事件日志、计数器到 `C:\Temp\freeze-captures`。参数 `-ProbeIntervalSec/-MessageTimeoutMs/-ConsecutiveNeeded/-TraceSeconds/-OutDir`。文件头注释编码已损坏（乱码），参数与逻辑可读。长跑稳定性出问题时用，不是基线工具 |
| `scripts/repro_client_disconnect.py` | 回归验证「客户端 RST/中途放弃不杀 sidecar」。自起独立端口 7469 的测试实例，但要求 `C:\Temp\disc_test\hwdash-sidecar.exe` 预先放好；启动后固定等 18 秒。注意其测试实例退出会清 `hwdash-fps` 会话（§3.4），勿与生产并行跑 |
| `scripts/verify_log_rotation.py` | 验证日志 2MB 截断：造 3MB 日志、起独立端口 7456 实例、查截断与服务可用。要求 `C:\Temp\rot_test\hwdash-sidecar.exe` 预先放好，等 20 秒。**疑似已过期**：日志默认关闭后，不设 `HWDASH_SIDECAR_LOG=1` 时 sidecar 根本不碰日志文件，此脚本结论不可信，用前先确认环境变量 |

### 7.3 tests/

`tests/HwMonitorSidecar.MemoryTests/`：.NET 8 控制台回归套件，无测试框架依赖，共 18 项（传感器历史缓存清除/递归子硬件/降频跳过路径/刷新间隔断言 12 项 + PresentMon stderr 有界排空 6 项）。反射绑定真实 sidecar 程序集的私有方法，不启动 sidecar 入口、不开 LHM、不起 PresentMon、不绑端口、不写日志（测试进程内强制 `HWDASH_DISABLE_PRESENTMON=1`、`HWDASH_SIDECAR_LOG=0`）。运行（仓库根目录）：

```powershell
dotnet restore tests/HwMonitorSidecar.MemoryTests/HwMonitorSidecar.MemoryTests.csproj --ignore-failed-sources -p:NuGetAudit=false   # 首次
dotnet run --project tests/HwMonitorSidecar.MemoryTests/HwMonitorSidecar.MemoryTests.csproj --no-restore -p:NuGetAudit=false
```

失败打印 `FAIL` 退出码 1，成功退出码 0。注意它与 sidecar 共用构建中间产物，勿与 sidecar 的 build/publish 并发跑（`tests/HwMonitorSidecar.MemoryTests/README.md`）。它不覆盖 HTTP 契约与字段映射——迁移期字段回归仍靠 §2 清单与实机对照。

## 8. 未确认项汇总（第 0 波需定或实测）

1. 非法端口参数（超范围/负数）的 sidecar 行为（§1.1）。
2. HTTP 处理抛非断连异常时，客户端实际看到的连接表现（§1.1）。
3. `DGPU1`/`DGPU1GPU2` 在本机实际来源是 Fan（RPM）还是 Control（%）（§2.2）——影响原生 UI 单位标注，实机看 `/api/sensors` 可定。
4. `SCPUCLK`/`SCPUCLKEFF`/`SGPU1CLK`/`SGPU1MEMCLK`/`FCPU`/`FCHA1` 单位为 LHM 惯例（MHz/RPM），代码未标注（§2.1、§2.2）。
5. `__pawnio_status="unknown"` 的 UI 表现（§5）。
6. sidecar 程序集版本确切值；publish 输出目录除两个 exe 外的伴随文件清单（§6.1）。
7. `src-tauri/Cargo.lock` 内 hwdash 版本记录（§6.3，生成文件，影响小）。
8. 基线测量缺口：现有脚本无私有内存、无句柄数、无冷启动计时、无安装包体积对比——第 0 波需新写或扩展测量，`measure-resources.ps1` 的 WorkingSet 不能替代私有内存（§7.1）。
