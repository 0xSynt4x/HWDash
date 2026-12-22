using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Linq;
using System.Management;
using System.Net;
using System.Net.NetworkInformation;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Text.Json;
using LibreHardwareMonitor.Hardware;

namespace HwMonitorSidecar;

class Program
{
    static Computer? _computer;
    static string _pawnIoStatus = "unknown";
    static string _baseboardManufacturer = "";
    static string _baseboardProduct = "";

    /// <summary>
    /// 采集锁:串行化所有 LHM 对象操作(采集、映射、强制刷新)。
    ///
    /// 🔴 与「读缓存」严格分开:
    ///   - 采集侧持这把锁(LHM 的 Hardware 对象非线程安全,必须串行);
    ///   - HTTP 读缓存**不持这把锁** —— 所以采集再慢(机械盘 SMART 320ms),
    ///     前端的请求也不会被阻塞 ⇒ 不会 freeze。
    /// </summary>
    static readonly object _collectLock = new();

    static DateTime _lastUpdate = DateTime.MinValue;

    // ─── 诊断日志 ──────────────────────────────────────────────
    //
    // 为什么要有:sidecar 的 stderr 以前被 Rust 侧 Stdio::null() 整个丢掉,
    // 一旦出问题时(卡顿 / 读不到传感器 / 子进程起不来)什么线索都没有。
    // 现在改成:stderr 既走 stdout 管道(给 Rust 转存),也落一份滚动日志文件到
    // exe 同目录 hwdash-sidecar.log(单文件上限 2MB,超了从头覆盖)。
    //
    // 🔴 写日志绝不能成为新的性能负担或阻塞点:文件句柄只写一次(长期持有),
    //    每行 Flush 到 StreamWriter(autoflush)即可 —— 单行几百字节,
    //    一天下来也就几万行,量级完全不构成问题。
    static readonly object _logLock = new();
    static StreamWriter? _logWriter;
    static string? _logPath;
    static int _logLineCount;

    /// <summary>
    /// 2026-11-10: 按用户要求移除日志 —— 默认彻底关闭文件日志与 stderr 输出。
    /// 原因:sidecar 每 ~23 秒记一行 CYCLE 汇总,既写 hwdash-sidecar.log,
    /// 又写 stderr(被 Rust 侧转存到 hwdash-sidecar.err.log),造成持续磁盘 I/O。
    /// 需要恢复诊断时设环境变量 HWDASH_SIDECAR_LOG=1 即可,无需改代码。
    /// </summary>
    static readonly bool LogEnabled =
        Environment.GetEnvironmentVariable("HWDASH_SIDECAR_LOG") is { } v && v != "0";

    /// <summary>日志文件大小上限(2MB)。超过就清空重写。</summary>
    const long MAX_LOG_BYTES = 2 * 1024 * 1024;

    /// <summary>慢操作阈值(毫秒):超过这个耗时的操作会被记进日志,用来定位卡顿。</summary>
    const long SLOW_OP_MS = 500;

    /// <summary>
    /// 初始化滚动日志文件。exe 同目录(与 settings.json 同策略:不写 AppData)。
    /// 打不开就只留 stderr,不影响功能。
    /// </summary>
    static void InitFileLog()
    {
        if (!LogEnabled) return;   // 日志已移除(见 LogEnabled 注释)
        try
        {
            var dir = AppContext.BaseDirectory;
            var path = Path.Combine(dir, "hwdash-sidecar.log");

            // 单文件上限 2MB:超了就清空重写(不做轮转 —— 免得留下一堆文件)。
            // 运行期也会定期检查(见 Log 里的逻辑),不只是在启动时清一次。
            if (File.Exists(path) && new FileInfo(path).Length > MAX_LOG_BYTES)
            {
                File.WriteAllText(path, "");
            }

            var writer = new StreamWriter(
                new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.ReadWrite),
                new UTF8Encoding(false))
            {
                AutoFlush = true,
            };

            lock (_logLock)
            {
                _logWriter = writer;
                _logPath = path;
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[hwdash-sidecar] File log unavailable: {ex.Message}");
        }
    }

    /// <summary>写一行诊断日志(stderr + 文件)。绝不抛异常。</summary>
    static void Log(string message)
    {
        if (!LogEnabled) return;   // 日志已移除(见 LogEnabled 注释)
        var line = $"[{DateTime.Now:yyyy-MM-dd HH:mm:ss.fff}] {message}";

        lock (_logLock)
        {
            try
            {
                _logWriter?.WriteLine(line);

                // 🔴 运行期也检查大小。
                //   启动时清过一次不够 —— 程序可能连续跑好几周。
                //   每 200 行查一次文件大小(几乎零成本),超限就截断重开。
                _logLineCount++;
                if (_logLineCount % 200 == 0 && _logPath != null)
                {
                    try
                    {
                        if (new FileInfo(_logPath).Length > MAX_LOG_BYTES)
                        {
                            _logWriter?.Flush();
                            _logWriter?.Dispose();
                            File.WriteAllText(_logPath, "");
                            _logWriter = new StreamWriter(
                                new FileStream(_logPath, FileMode.Append, FileAccess.Write, FileShare.ReadWrite),
                                new UTF8Encoding(false))
                            { AutoFlush = true };
                        }
                    }
                    catch
                    {
                        // 截断失败就算了,继续写(总比日志写不进去崩掉强)
                    }
                }
            }
            catch
            {
                // 日志失败不能影响主流程
            }
        }
        try { Console.Error.WriteLine(line); } catch { }
    }

    /// <summary>
    /// 计时器:量一段操作的耗时,超过阈值就记进日志。
    ///
    /// 用途:定位 freeze。sidecar 里最可疑的慢操作是 LHM 的 Hardware.Update()
    /// (SMART 读盘可能要几百毫秒),以及被 presentmon 拖慢的接口响应。
    /// 以前这些耗时完全不可见,只能靠猜。
    ///
    /// 用法:
    ///   using var _t = SlowTimer("LHM Update CPU");
    ///   ...被测代码...
    ///   (析构时自动记,若超阈值)
    /// </summary>
    readonly struct SlowTimer : IDisposable
    {
        private readonly string _label;
        private readonly long _startTicks;
        private readonly bool _enabled;

        public SlowTimer(string label)
        {
            _label = label;
            _startTicks = Stopwatch.GetTimestamp();
            _enabled = true;
        }

        public void Dispose()
        {
            if (!_enabled) return;
            var ms = (Stopwatch.GetTimestamp() - _startTicks) * 1000.0 / Stopwatch.Frequency;
            if (ms >= SLOW_OP_MS)
            {
                Log($"SLOW {ms:F0}ms: {_label}");
            }
        }
    }

    /// <summary>启动时的运行环境快照 —— 排查问题时第一手要看的东西。</summary>
    static void LogEnvironment()
    {
        try
        {
            using var proc = Process.GetCurrentProcess();
            Log($"=== sidecar start === pid={proc.Id} ver={typeof(Program).Assembly.GetName().Version} " +
                $"admin={IsRunningAsAdmin()} base={AppContext.BaseDirectory}");
            Log($"log file: {_logPath ?? "(unavailable)"}");
        }
        catch (Exception ex)
        {
            Log($"LogEnvironment failed: {ex.Message}");
        }
    }
    // 传感器缓存时长。
    //
    // 前端 useHardware 是 500ms 轮询,所以这个值必须 **小于 500ms** ——
    // 否则每隔一拍就会命中缓存、把上一拍的数据原样返回:前端刷新率翻倍了,
    // 拿到的却有一半是重复值,等于白刷。
    //
    // 原来的 900ms 是配合前端 1000ms 轮询的(请求间隔 > TTL ⇒ 每次都是真读),
    // 那时缓存实际上只在并发请求/重试时才起作用。
    static readonly TimeSpan CacheTtl = TimeSpan.FromMilliseconds(400);

    // ─── 后台刷新节奏 ────────────────────────────────────────
    //
    // 刷新由 sidecar 自己的后台线程驱动(见 StartBackgroundRefresher),
    // HTTP 接口只读缓存。所以 CacheTtl 现在的作用退化成"缓存新鲜度上限":
    // 如果后台刷新线程卡死/死了,超过这个时间还没更新,接口就自己去同步读一次
    // (兜底,保证不会永远返回旧值)。
    //
    // 🔴 节奏必须是 2Hz(500ms) —— 寒哥明确要求过面板刷新率是 2Hz,
    //    不许降。取 400ms 而不是 500ms 是为了跟前端 500ms 轮询错开相位,
    //    避免两边节拍撞在一起、前端连续两拍读到同一份缓存。
    static readonly TimeSpan RefreshInterval = TimeSpan.FromMilliseconds(400);

    /// <summary>后台刷新线程的心跳:超过这个时间没刷新过就是刷新器出问题了。</summary>
    static readonly TimeSpan RefreshStaleThreshold = TimeSpan.FromSeconds(10);

    static DateTime _lastRefreshAt = DateTime.MinValue;
    static long _refreshCount = 0;
    static long _refreshErrorCount = 0;
    static long _skippedRefreshCount = 0;
    static long _cycleNo = 0;
    static volatile bool _refreshInProgress = false;

    const int DefaultPort = 7453;

    static void Main(string[] args)
    {
        InitFileLog();
        LogEnvironment();

        var isAdmin = IsRunningAsAdmin();
        Log($"Initializing LibreHardwareMonitor... Admin={isAdmin}");
        _pawnIoStatus = DetectPawnIoStatus();
        if (_pawnIoStatus == "missing")
        {
            Log("PawnIO is not installed. Some CPU and motherboard sensors may be unavailable.");
        }

        if (!isAdmin)
        {
            Log("WARNING: Not running as Administrator! CPU/GPU temperature, voltage, power, and clock sensors may not be available.");
        }

        _computer = new Computer
        {
            IsCpuEnabled = true,
            IsGpuEnabled = true,
            IsMemoryEnabled = true,
            IsMotherboardEnabled = true,
            IsNetworkEnabled = true,
            IsStorageEnabled = true,
        };

        using (var _t = new SlowTimer("LHM Computer.Open"))
        {
            _computer.Open();
        }

        // 传感器首次更新较慢,需要多次采样。
        // 必须递归更新子硬件(SuperIO),见 UpdateAndCollect 的说明。
        for (int i = 0; i < 5; i++)
        {
            var warmup = new Dictionary<string, float>();
            using (var _t = new SlowTimer($"warmup round {i + 1}/5"))
            {
                foreach (var hw in _computer.Hardware)
                    UpdateAndCollect(hw, warmup);
            }
            Thread.Sleep(200);
        }

        // HDD 温度首次读取偶发失败(LHM 的 SMART 就绪慢,实测首轮温度为 null)。
        // 运行期 HDD 永不自动刷新(见 HddRefreshInterval),这个值不会再被补上,
        // 面板会一直显示 "--",所以必须在预热阶段就重试到拿到为止。
        for (int retry = 0; retry < 10; retry++)
        {
            var missing = new List<IHardware>();
            foreach (var hw in _computer.Hardware)
            {
                var ident = hw.Identifier?.ToString() ?? "";
                if (!ident.StartsWith("/hdd/", StringComparison.OrdinalIgnoreCase)) continue;
                var hasTemp = hw.Sensors.Any(s =>
                    s.SensorType == SensorType.Temperature && s.Value.HasValue && s.Value.Value > 0);
                if (!hasTemp) missing.Add(hw);
            }
            if (missing.Count == 0) break;
            foreach (var hw in missing) hw.Update();
            Thread.Sleep(300);
        }

        var port = args.Length > 0 && int.TryParse(args[0], out var p) ? p : DefaultPort;

        // ─── 预热 WMI 缓存 ─────────────────────────────────────
        //
        // 🔴 这两个 WMI 查询很慢(实测 Win32_DiskDrive 三级关联要 1.4 秒),
        //   但结果几乎不变(盘符、网卡都是静态的),查一次记下来就够。
        //
        //   以前它们是在**第一次 MapSensors 时**才被触发 —— 那已经是 sidecar
        //   报 READY 之后了,前端正在轮询,于是第一轮采集要 1.5 秒,
        //   前端第一次请求直接撞上慢路径。这就是"启动后卡一下"的来源。
        //
        //   现在提到 READY 之前预热:sidecar 只有在缓存热了之后才对外服务,
        //   前端拿到的第一份数据就是快的。
        var tWarm = Stopwatch.GetTimestamp();
        var warmLetters = GetDiskLetters();
        var warmNics = GetPhysicalNicNames();
        var warmIp = GetPrimaryIP();
        (_baseboardManufacturer, _baseboardProduct) = GetBaseboardIdentity();
        var warmMs = (Stopwatch.GetTimestamp() - tWarm) * 1000.0 / Stopwatch.Frequency;
        Log($"WMI warmup: {warmMs:F0}ms (disks={warmLetters.Count}, nics={warmNics?.Count ?? -1}, ip={warmIp}, baseboard={_baseboardManufacturer} {_baseboardProduct})");

        // 父进程监控:父进程(hwdash)一旦消失就自行退出。
        // hwdash 被强杀/崩溃时它的清理代码跑不到,靠这里兜底,避免本进程变成
        // 孤儿进程一直占着内存和 7453 端口。
        var parentPid = ParseParentPid(args);
        if (parentPid.HasValue)
        {
            Log($"Watching parent process (PID: {parentPid.Value})");
            StartParentWatchdog(parentPid.Value);
        }

        // 端口被占用时:不换端口,但留在原地等一会儿重试(见 BindListenerWithRetry)。
        //
        // 为什么不让主程序去重启本进程:
        //   主程序是在 setup() 里等 sidecar 的,而 setup() 不返回,Tauri 就不会
        //   启动事件循环 → 窗口建出来也没有消息泵 → WebView2 初始化推不动 →
        //   整个窗口一片透明,等得越久透明越久(原来最坏 3×10s + 2×1.5s)。
        //   所以把"等端口释放"这件事留在 sidecar 自己做,主程序那一次 spawn
        //   就能直接成功。
        //
        // 为什么每次重试都要新建 HttpListener:
        //   Start() 一旦失败,内部已经 Close() 掉自己,此时再访问它的成员
        //   (如 Prefixes)会抛 ObjectDisposedException —— 那不是 HttpListenerException,
        //   catch 不住 → 进程直接崩,还会把真正的错误信息一起吞掉。
        using var listener = BindListenerWithRetry(port);

        // ─── 退出时清理 ETW 会话 ────────────────────────────────
        //
        // 🔴 Job Object 只能保证 PresentMon **进程**跟着死,
        //    停不掉内核里的 ETW 会话 —— 被强杀时 PresentMon 来不及停自己,
        //    会话就变成永久空转的采集器(本机实际发生过,已丢 283 万事件)。
        //
        //    所以正常退出路径上显式 logman stop,把会话收干净。
        //    (被强杀的路径靠 PresentMon 自己的 --stop_existing_session
        //     在下次启动时接管清理。)
        AppDomain.CurrentDomain.ProcessExit += (_, _) => PresentMonBridge.StopSession();
        Console.CancelKeyPress += (_, _) => PresentMonBridge.StopSession();

        // ─── 后台刷新器 ────────────────────────────────────────
        //
        // 🔴 这是本轮最重要的负载改造。
        //
        // 以前:前端每 500ms 拉一次 /api/hardware → sidecar 在**请求处理线程上**
        //       同步跑一遍 LHM Update() → 整个 LHM 采集成本(每次几百毫秒)
        //       全压在 HTTP 响应上。后果有二:
        //         ① sidecar CPU 常驻 5%+,而且请求要等 Update 跑完才返回;
        //         ② 前端 await 卡住 → React 渲染停滞 → **面板 freeze**。
        //
        // 现在:sidecar 自己按固定节奏在后台线程刷新,HTTP 接口只读缓存,
        //       永远立即返回(几毫秒)。前端 await 不再被采集阻塞,
        //       freeze 的头号嫌疑直接消掉。
        //
        // 刷新节奏 2Hz(400ms)—— 与前端 500ms 轮询配套,面板刷新率保持不变。
        // 关键变化不是频率,而是**采集与请求解耦**:采集在后台线程跑,
        // HTTP 只读缓存,前端永远不会被慢速 SMART 读盘阻塞(那才是 freeze 头号嫌疑)。
        StartBackgroundRefresher(RefreshInterval);

        Log($"Listening on http://localhost:{port}");
        Console.WriteLine("READY");
        Console.Out.Flush();

        while (true)
        {
            var path = "/";
            try
            {
                var ctx = listener.GetContext();
                path = ctx.Request.Url?.AbsolutePath ?? "/";
                var reqStart = Stopwatch.GetTimestamp();

                ctx.Response.Headers.Add("Access-Control-Allow-Origin", "*");
                ctx.Response.Headers.Add("Access-Control-Allow-Methods", "GET, OPTIONS");

                if (ctx.Request.HttpMethod == "OPTIONS")
                {
                    ctx.Response.StatusCode = 204;
                    ctx.Response.Close();
                    continue;
                }

                if (path == "/api/hardware" || path == "/" || path == "/api/hardware/")
                {
                    var data = ReadSensors();
                    data["__admin"] = isAdmin.ToString().ToLowerInvariant();
                    data["__pawnio_status"] = _pawnIoStatus;
                    var json = JsonSerializer.Serialize(data, new JsonSerializerOptions
                    {
                        WriteIndented = false
                    });
                    var buffer = Encoding.UTF8.GetBytes(json);
                    ctx.Response.ContentType = "application/json; charset=utf-8";
                    ctx.Response.ContentLength64 = buffer.Length;
                    ctx.Response.OutputStream.Write(buffer);
                    ctx.Response.OutputStream.Flush();
                }
                else if (path == "/api/hdd-refresh" || path == "/api/hdd-refresh/")
                {
                    // 手动刷新机械盘:POST(或 GET,前端 fetch 偷懒时也能用)。
                    // 只刷 HDD 一次,刷完照常走缓存读;返回刷新后的完整数据,
                    // 前端拿返回值直接更新,不用等下一个 500ms 轮询拍。
                    //
                    // 🔴 锁的用法(2026-11-05 修正):
                    //   原来这里在 lock(_lock) 里跑 ForceRefreshHdds() + 全量采集。
                    //   ForceRefreshHdds 强制 Update 所有机械盘,实测**单次 320ms**
                    //   (LHM 的 SMART 读盘很慢)。这段时间 _lock 被占着,
                    //   后台刷新器和所有 /api/hardware 请求全在排队 ——
                    //   前端 await 被卡住 ⇒ **面板 freeze**。
                    //
                    //   现在:采集用独立的 _collectLock 串行化(保证 LHM 对象不被并发操作),
                    //   而读缓存完全不加锁 —— HTTP 读缓存只是读一个 Dictionary 引用,
                    //   .NET 的 Dictionary 读是线程安全的(只要不同时写同一个 key)。
                    //   写入侧统一走 _collectLock,读侧不阻塞。
                    var data = RefreshHddsAndCollect();
                    data["__admin"] = isAdmin.ToString().ToLowerInvariant();
                    data["__pawnio_status"] = _pawnIoStatus;
                    var json = JsonSerializer.Serialize(data, new JsonSerializerOptions
                    {
                        WriteIndented = false
                    });
                    var buffer = Encoding.UTF8.GetBytes(json);
                    ctx.Response.ContentType = "application/json; charset=utf-8";
                    ctx.Response.ContentLength64 = buffer.Length;
                    ctx.Response.OutputStream.Write(buffer);
                    ctx.Response.OutputStream.Flush();
                }

                else if (path == "/api/sensors" || path == "/api/sensors/")
                {
                    var raw = ReadRawSensors();
                    var json = JsonSerializer.Serialize(raw, new JsonSerializerOptions
                    {
                        WriteIndented = true
                    });
                    var buffer = Encoding.UTF8.GetBytes(json);
                    ctx.Response.ContentType = "application/json; charset=utf-8";
                    ctx.Response.ContentLength64 = buffer.Length;
                    ctx.Response.OutputStream.Write(buffer);
                    ctx.Response.OutputStream.Flush();
                }
                else if (path == "/health" || path == "/api/health")
                {
                    var buffer = Encoding.UTF8.GetBytes("{\"ok\":true}");
                    ctx.Response.ContentType = "application/json";
                    ctx.Response.ContentLength64 = buffer.Length;
                    ctx.Response.OutputStream.Write(buffer);
                    ctx.Response.OutputStream.Flush();
                }
                else
                {
                    ctx.Response.StatusCode = 404;
                }
                ctx.Response.Close();

                // 请求耗时埋点:超过阈值就记一笔。
                // 以前完全看不到"某个请求卡了多久",现在能直接定位慢接口。
                var reqMs = (Stopwatch.GetTimestamp() - reqStart) * 1000.0 / Stopwatch.Frequency;
                if (reqMs >= SLOW_OP_MS)
                {
                    Log($"SLOW {reqMs:F0}ms: HTTP {path}");
                }
            }
            catch (HttpListenerException ex)
            {
                // 🔴 这里**绝不能 break**(2026-11-05 修复,子 agent 报告 + 实测复现)。
                //
                //   以前这里是 `break` —— 一个请求写响应时失败就让整个
                //   `while(true)` 主循环退出 ⇒ **sidecar 进程直接结束**。
                //
                //   触发条件很容易达成:客户端在响应写完之前断开就会抛
                //   HttpListenerException(1229 = ERROR_BROKEN_PIPE)。
                //   实测:发一个请求然后立刻 RST,sidecar 立刻退出(退出码 0)。
                //   Rust 侧 reqwest 的 3 秒超时也会走这条路 ——
                //   请求还排队时客户端放弃,服务端后来 dequeue 到这个死连接,
                //   写响应时抛 1229。
                //
                //   后果极严重:sidecar 没了,而 Rust 侧 `ensure_sidecar()` 只在
                //   setup() 调一次,**没有任何重启逻辑** ⇒ 面板从此永久空白。
                //
                //   现在:只放弃这一个请求,继续服务下一个。
                //   监听器本身真被关闭(ListenerClosed)才退出 —— 那是真的该退。
                if (ex.ErrorCode == 995)   // ERROR_OPERATION_ABORTED:监听器被关
                {
                    Log("HTTP listener aborted, shutting down");
                    break;
                }
                Log($"Client disconnected during request ({ex.ErrorCode}), continuing");
                continue;
            }
            catch (Exception ex)
            {
                Log($"Request error on {path}: {ex.GetType().Name}: {ex.Message}");
            }
        }
    }

    /// <summary>
    /// 从命令行参数解析 --parent-pid=NNN(hwdash 启动本进程时传入)。
    /// 解析不到返回 null,此时不启用父进程监控(独立运行场景)。
    /// </summary>
    /// <summary>
    /// 绑定监听端口;被占用时留在原地重试。
    ///
    /// 上一个 sidecar 刚被强杀(TerminateProcess)时,http.sys 的 URL 前缀注册
    /// (http://localhost:7453/)还要几十~几百毫秒才释放,立刻绑定必然失败 ——
    /// "覆盖后第一次启动窗口透明"就是这么来的。在这里自己等,主程序就不必进入
    /// 10s×3 的重试链(那段时间窗口是空的)。
    ///
    /// 每次重试都新建 HttpListener:Start() 失败时内部已 Close() 掉自己,
    /// 复用同一个实例会抛 ObjectDisposedException。
    /// </summary>
    static HttpListener BindListenerWithRetry(int port, int maxAttempts = 10, int delayMs = 500)
    {
        for (var attempt = 1; attempt <= maxAttempts; attempt++)
        {
            var candidate = new HttpListener();
            candidate.Prefixes.Add($"http://localhost:{port}/");
            try
            {
                candidate.Start();
                if (attempt > 1)
                {
                    Console.Error.WriteLine($"[hwdash-sidecar] Port {port} bound on attempt {attempt}.");
                    Console.Out.Flush();
                }
                return candidate;
            }
            catch (HttpListenerException ex)
            {
                try { candidate.Close(); } catch { /* 已 dispose,忽略 */ }

                Console.Error.WriteLine(
                    $"[hwdash-sidecar] Failed to bind port {port} (attempt {attempt}/{maxAttempts}): {ex.Message}");
                Console.Out.Flush();

                if (attempt == maxAttempts)
                {
                    Console.Error.WriteLine(
                        $"[hwdash-sidecar] Gave up binding port {port} after {maxAttempts} attempts.");
                    Console.Out.Flush();
                    Environment.Exit(2);
                }

                Thread.Sleep(delayMs);
            }
        }

        throw new InvalidOperationException("unreachable: BindListenerWithRetry loop exited without returning");
    }

    static int? ParseParentPid(string[] args)
    {
        const string prefix = "--parent-pid=";
        foreach (var arg in args)
        {
            if (arg.StartsWith(prefix, StringComparison.Ordinal) &&
                int.TryParse(arg.Substring(prefix.Length), out var pid) && pid > 0)
            {
                return pid;
            }
        }
        return null;
    }

    /// <summary>
    /// 盯住父进程。父进程消失后自行退出,避免 hwdash 被强杀/崩溃时本进程变孤儿。
    /// 用进程启动时间做二次校验,防止 PID 被系统复用后误判成"父进程还活着"。
    /// </summary>
    static void StartParentWatchdog(int parentPid)
    {
        DateTime parentStart;
        try
        {
            using var proc = Process.GetProcessById(parentPid);
            parentStart = proc.StartTime;
        }
        catch (Exception ex)
        {
            // 拿不到父进程信息就放弃监控(宁可残留,也不要误杀自己)。
            Console.Error.WriteLine($"[hwdash-sidecar] Parent watchdog disabled: {ex.Message}");
            return;
        }

        var watchdog = new Thread(() =>
        {
            while (true)
            {
                Thread.Sleep(1000);
                try
                {
                    using var proc = Process.GetProcessById(parentPid);
                    bool sameProcess;
                    try
                    {
                        sameProcess = proc.StartTime == parentStart;
                    }
                    catch
                    {
                        // 读不到启动时间时保守处理,继续下一轮。
                        continue;
                    }
                    if (!sameProcess) break;
                }
                catch (ArgumentException)
                {
                    break; // 进程已不存在
                }
                catch
                {
                    // 权限/竞态等异常忽略,下一轮再判。
                }
            }

            Console.Error.WriteLine($"[hwdash-sidecar] Parent process {parentPid} is gone, exiting.");
            Environment.Exit(0);
        })
        {
            IsBackground = true,
            Name = "parent-watchdog",
        };

        watchdog.Start();
    }

    static bool IsRunningAsAdmin()
    {
        try
        {
            using var identity = WindowsIdentity.GetCurrent();
            var principal = new WindowsPrincipal(identity);
            return principal.IsInRole(WindowsBuiltInRole.Administrator);
        }
        catch
        {
            return false;
        }
    }

    static string DetectPawnIoStatus()
    {
        try
        {
            return LibreHardwareMonitor.PawnIo.PawnIo.IsInstalled ? "installed" : "missing";
        }
        catch (Exception ex)
        {
            Log($"PawnIO detection failed: {ex.GetType().Name}: {ex.Message}");
            return "unknown";
        }
    }

    static (string Manufacturer, string Product) GetBaseboardIdentity()
    {
        try
        {
            using var searcher = new ManagementObjectSearcher(
                "SELECT Manufacturer, Product FROM Win32_BaseBoard");
            using var boards = searcher.Get();

            foreach (ManagementObject board in boards)
            {
                var manufacturer = board["Manufacturer"]?.ToString()?.Trim() ?? "";
                var product = board["Product"]?.ToString()?.Trim() ?? "";
                if (manufacturer.Length > 0 || product.Length > 0)
                    return (manufacturer, product);
            }
        }
        catch (Exception ex)
        {
            Log($"Baseboard identification failed: {ex.GetType().Name}: {ex.Message}");
        }

        return ("", "");
    }

    static bool HasVerifiedIt8696SensorLayout(string manufacturer, string product)
    {
        // 实机验证（2026-12-23 原生版首跑）：严格 Equals 时编号兜底没生效，
        // CHIP/VRM/电压/风扇全 --，但 /api/sensors 里 IT8696E 编号传感器齐全。
        // WMI 的 Product 常带后缀/空格差异，改 Contains；厂商名兼容 GIGA-BYTE。
        var gigabyte = manufacturer.Contains("Gigabyte", StringComparison.OrdinalIgnoreCase) ||
                       manufacturer.Contains("GIGA-BYTE", StringComparison.OrdinalIgnoreCase);
        return gigabyte &&
               product.Contains("X870 AORUS ELITE WIFI7", StringComparison.OrdinalIgnoreCase);
    }

    // WMI 识别失败时的第二签名：SuperIO 芯片为 IT8696E 且编号传感器布局
    // 与已验证主板一致（Voltage #1 / Temperature #2/#5 / Fan #1/#2 均有值）。
    static bool HasIt8696NumberedLayout(List<KeyValuePair<string, float>> entries)
    {
        bool Has(string suffix) => entries.Any(e =>
            e.Key.Contains("ITE IT8696E", StringComparison.OrdinalIgnoreCase) &&
            e.Key.EndsWith(suffix, StringComparison.OrdinalIgnoreCase) && e.Value > 0);
        return Has("/Voltage/Voltage #1") && Has("/Temperature/Temperature #2") &&
               Has("/Temperature/Temperature #5") && Has("/Fan/Fan #1") &&
               Has("/Fan/Fan #2");
    }

    static KeyValuePair<string, float> FindMotherboardSensor(
        List<KeyValuePair<string, float>> entries,
        string manufacturer,
        string product,
        string[] semanticNames,
        string numberedFallback)
    {
        foreach (var entry in entries)
        {
            foreach (var semanticName in semanticNames)
            {
                if (entry.Key.Contains(semanticName, StringComparison.OrdinalIgnoreCase) &&
                    entry.Value > 0)
                {
                    return entry;
                }
            }
        }

        if (!HasVerifiedIt8696SensorLayout(manufacturer, product) &&
            !HasIt8696NumberedLayout(entries))
            return default;

        return entries.FirstOrDefault(entry =>
            entry.Key.EndsWith(numberedFallback, StringComparison.OrdinalIgnoreCase) &&
            entry.Value > 0);
    }

    /// <summary>
    /// 机械盘单独降频:默认 **完全不读**(间隔 0 = 永不自动 Update)。
    ///
    /// 历史:最初 10 秒读一次(每次 Update 实测 320ms,占整轮 76%);
    /// 后来寒哥反馈周期性读取会一直"激活" HDD(磁头动作、噪音、
    /// 永远安静不下来),干脆改成 0 —— 只在启动预热时读一次,之后
    /// 传感器值常驻内存,前端照常展示(最多就是"旧"),要新数据走
    /// POST /api/hdd-refresh 手动触发。
    ///
    /// 判据用 LHM 的 Identifier 前缀,实测它自己已经分好类:
    ///   /hdd/  = 机械盘   ← 只降这一类
    ///   /ssd/  = SATA 固态
    ///   /nvme/ = NVMe 固态
    /// 不能用硬件名(换块盘就失效),也不能用实现类名(实测四块盘都是 StorageDevice)。
    ///
    /// 跳过 Update() 不会丢数据:传感器对象还在,Value 保持上次读到的值,
    /// 调用方照常收集。
    ///
    /// ⚠️ 只在 ReadRawSensors() 的 _lock 内被调用,所以这里不再单独加锁。
    /// </summary>
    static readonly TimeSpan HddRefreshInterval = TimeSpan.Zero;   // 0 = 永不自动读

    /// <summary>
    /// SSD / NVMe 的降频间隔。
    ///
    /// 🔴 为什么也降频(2026-11-05 实测):
    ///   以前只有机械盘被降频,SSD/NVMe 每次 Update 都照跑。而 LHM 读固态盘
    ///   温度/健康度要走 SMART 命令,单块盘一次几十到几百毫秒 —— 四块盘加起来
    ///   就是 sidecar CPU 常驻 4.7% 的主因。
    ///   固态盘温度变化本来就慢(几秒一个台阶),2 秒读一次完全够看,
    ///   频率砍到 1/5 后视觉上几乎看不出差别,CPU 直接省掉一大截。
    ///
    /// 手动刷新(双击硬盘卡片)不受这个限制,照样强制读全部盘。
    /// </summary>
    static readonly TimeSpan SsdRefreshInterval = TimeSpan.FromSeconds(5);

    /// <summary>
    /// GPU 降频间隔。
    ///
    /// 🔴 2026-11-05 实测结论(推翻了我最初的猜测):
    ///   单块 NVIDIA RTX 5070 Ti 的 Update() 约 **68ms**,但一轮采集里
    ///   GPU 只跑一次就够,不是主要开销。
    ///   降频到 1Hz 实测只把 CPU 从 3.44% 降到 3.28% —— 收益可以忽略,
    ///   代价却是 GPU 温度/功耗显示慢半拍。**不划算,所以默认不降频**。
    ///
    ///   真正的大头是 WMI(见 Main 里的预热),已经移到 READY 之前。
    /// </summary>
    static readonly TimeSpan GpuRefreshInterval = TimeSpan.FromSeconds(1);   // 0 = 不降频

    static readonly Dictionary<string, DateTime> _hddLastUpdate =
        new(StringComparer.OrdinalIgnoreCase);
    static readonly Dictionary<string, DateTime> _storageLastUpdate =
        new(StringComparer.OrdinalIgnoreCase);
    static readonly Dictionary<string, DateTime> _gpuLastUpdate =
        new(StringComparer.OrdinalIgnoreCase);

    static bool ShouldSkipHdd(IHardware hw)
    {
        if (hw.HardwareType != HardwareType.Storage) return false;

        var ident = hw.Identifier?.ToString() ?? "";
        if (!ident.StartsWith("/hdd/", StringComparison.OrdinalIgnoreCase)) return false;

        if (HddRefreshInterval <= TimeSpan.Zero) return true;   // 永不自动读

        var now = DateTime.UtcNow;
        if (_hddLastUpdate.TryGetValue(ident, out var last) && (now - last) < HddRefreshInterval)
            return true;

        _hddLastUpdate[ident] = now;
        return false;
    }

    /// <summary>
    /// GPU 降频判断。GPU 温度/功耗变化慢,超过 GpuRefreshInterval 没读过就跳过本轮。
    /// </summary>
    static bool ShouldSkipGpu(IHardware hw)
    {
        // 降频间隔为 0 ⇒ 永不跳过(GPU 保持 2Hz 刷新)。
        if (GpuRefreshInterval <= TimeSpan.Zero) return false;

        if (hw.HardwareType != HardwareType.GpuNvidia &&
            hw.HardwareType != HardwareType.GpuAmd &&
            hw.HardwareType != HardwareType.GpuIntel)
            return false;

        var ident = hw.Identifier?.ToString() ?? hw.Name;
        var now = DateTime.UtcNow;
        if (_gpuLastUpdate.TryGetValue(ident, out var last) && (now - last) < GpuRefreshInterval)
            return true;

        _gpuLastUpdate[ident] = now;
        return false;
    }

    /// <summary>
    /// 固态盘(SSD/NVMe)降频判断。超过 SsdRefreshInterval 没读过就跳过本轮。
    /// 机械盘走 ShouldSkipHdd 那套(永不自动读),两条路互不干扰。
    /// </summary>
    static bool ShouldSkipStorage(IHardware hw)
    {
        if (hw.HardwareType != HardwareType.Storage) return false;

        var ident = hw.Identifier?.ToString() ?? "";
        if (ident.StartsWith("/hdd/", StringComparison.OrdinalIgnoreCase)) return false;

        var now = DateTime.UtcNow;
        if (_storageLastUpdate.TryGetValue(ident, out var last) && (now - last) < SsdRefreshInterval)
            return true;

        _storageLastUpdate[ident] = now;
        return false;
    }

    /// <summary>
    /// 手动刷新所有机械盘(POST /api/hdd-refresh)。
    /// 无视 HddRefreshInterval,把每块 HDD 强制 Update 一次并收集新值。
    /// ⚠️ 必须在 _lock 内调用(LHM 对象非线程安全)。
    /// </summary>
    static void ForceRefreshHdds()
    {
        if (_computer == null) return;
        foreach (var hw in _computer.Hardware)
        {
            var ident = hw.Identifier?.ToString() ?? "";
            if (!ident.StartsWith("/hdd/", StringComparison.OrdinalIgnoreCase)) continue;
            hw.Update();
        }
        Console.Error.WriteLine("[hwdash-sidecar] HDD manual refresh done");
    }

    static Dictionary<string, float> ReadRawSensors()
    {
        // 🔴 用 _collectLock 而不是原来的 _lock:
        //   采集必须串行(LHM 对象非线程安全),但这把锁只被采集侧持有 ——
        //   HTTP 读缓存不碰它,所以采集卡住也不会拖慢前端请求。
        lock (_collectLock)
        {
            var raw = new Dictionary<string, float>();
            if (_computer == null) return raw;

            foreach (var hw in _computer.Hardware)
                UpdateAndCollect(hw, raw);

            return raw;
        }
    }

    // ─── 后台刷新器 ──────────────────────────────────────────
    //
    // 独立线程按固定节奏做 LHM 采集,HTTP 请求只读缓存。
    //
    // 🔴 为什么要拆开:
    //   以前采集跑在 HTTP 请求线程上。一个 /api/hardware 请求 = 一整轮 LHM
    //   Update()(实测几百毫秒),前端 2Hz 拉一次 ⇒ sidecar 永远在忙,
    //   CPU 常驻 5%+;更要命的是**前端 await 被卡住**,React 渲染停摆,
    //   表现出来就是面板 freeze 一会。
    //
    //   现在采集与请求彻底解耦:后台线程自己刷,HTTP 立刻返回缓存。
    //   就算某一轮采集慢(比如 SMART 读盘卡了 2 秒),也只是那一拍数据旧一点,
    //   **前端永远不会被阻塞**。
    static void StartBackgroundRefresher(TimeSpan interval)
    {
        var thread = new Thread(() =>
        {
            // 启动后先立刻刷一轮,别让前端空等一个周期。
            RefreshOnce();

            while (true)
            {
                Thread.Sleep(interval);
                try
                {
                    RefreshOnce();
                }
                catch (Exception ex)
                {
                    _refreshErrorCount++;
                    Log($"Background refresh error: {ex.GetType().Name}: {ex.Message}");
                }
            }
        })
        {
            IsBackground = true,
            Name = "sensor-refresher",
        };
        thread.Start();
        Log($"Background refresher started (interval: {interval.TotalMilliseconds:F0}ms)");
    }

    /// <summary>执行一轮采集并写入缓存。线程安全由 _lock 保证。</summary>
    static void RefreshOnce()
    {
        // 🔴 防止堆积:
        //   采集一轮要 1.5 秒,而节奏是 400ms。如果无条件按固定节奏跑,
        //   采集会**永远追不上** —— 后台线程 100% 占满,CPU 全烧在这上面。
        //   所以这里判断:上一轮还没跑完就跳过这一拍(不排队、不堆积)。
        //
        //   代价:实际刷新率会低于名义 2Hz(受采集耗时限制)。
        //   这是物理约束 —— 采集本身就要那么久,硬跑只会更卡。
        //   优化方向应该是把单轮采集压短(见逐硬件埋点日志)。
        if (_refreshInProgress)
        {
            _skippedRefreshCount++;
            return;
        }

        _refreshInProgress = true;
        try
        {
            var t0 = Stopwatch.GetTimestamp();

            // 🔴 采集与映射在 _collectLock 里串行化(LHM 对象非线程安全),
            //   但**读缓存的 HTTP 请求完全不加这把锁** ⇒ 采集再慢也不会阻塞前端。
            Dictionary<string, float> raw;
            Dictionary<string, string> result;
            lock (_collectLock)
            {
                raw = ReadRawSensors();
                result = new Dictionary<string, string>();
                MapSensors(raw, result);
            }
            var t1 = Stopwatch.GetTimestamp();

            // 发布快照(整体替换引用)—— 读侧此刻就能拿到新数据。
            PublishCache(result);
            _refreshCount++;
            var t2 = Stopwatch.GetTimestamp();

            // 分段计时:采集(Marshal/Update) 与 映射(WMI/IP/格式化) 分开量。
            var collectMs = (t1 - t0) * 1000.0 / Stopwatch.Frequency;
            var mapMs = (t2 - t1) * 1000.0 / Stopwatch.Frequency;
            _cycleNo++;
            // 每 50 轮记一次汇总(太密会刷屏)。
            if (_cycleNo % 50 == 1)
            {
                Log($"CYCLE#{_cycleNo} collect={collectMs:F0}ms map={mapMs:F0}ms total={collectMs + mapMs:F0}ms (累计 {_refreshCount} 轮, 跳过 {_skippedRefreshCount})");
            }
        }
        finally
        {
            _refreshInProgress = false;
        }
    }

    /// <summary>
    /// 递归更新硬件并收集传感器。
    /// 关键:LHM 的 Motherboard.Update() 是空实现,不会级联到子硬件,
    /// 所以挂在主板下的 SuperIO(如 ITE IT8696E)子硬件必须靠这里手动递归更新,
    /// 否则其电压/温度/风扇传感器永远是 null、一个都读不到。
    /// (LHM 官方用法是 Computer.Accept(new UpdateVisitor()),此处等价手写。)
    /// </summary>
    // ─── 传感器 key 缓存 ──────────────────────────────────────
    //
    // 🔴 为什么要缓存:
    //   raw 的 key 形如 "{硬件类型}/{硬件名}/{传感器类型}/{传感器名}",
    //   这四段在运行期**恒定**(只有值在变)。但原实现每轮都重新拼一遍 ——
    //   259 个传感器 × 2.5 轮/秒 = **每秒 647 个字符串分配**,
    //   这些垃圾全进 GC,是 sidecar 侧实实在在的 CPU 开销。
    //
    //   缓存后每轮只是字典查表,零分配。
    //
    // 🔴 语义保证:
    //   缓存的 key 与原来拼出来的**逐字符相同**(同样的顺序、同样的内容),
    //   所以 raw 字典的键和插入顺序都不变 —— 依赖"第一个匹配"的查询逻辑不受影响。

    /// <summary>一个硬件的传感器 key 缓存。</summary>
    sealed class HardwareKeyCache
    {
        /// <summary>「传感器类型/传感器名」→ 完整 key。</summary>
        public readonly Dictionary<string, string> Keys = new(StringComparer.Ordinal);

        /// <summary>该硬件的 LHM Identifier(用来检测硬件是否被替换)。</summary>
        public string Identifier = "";

        /// <summary>该硬件的完整前缀「硬件类型/硬件名/」。</summary>
        public string Prefix = "";
    }

    static readonly Dictionary<string, HardwareKeyCache> _hardwareKeyCaches =
        new(StringComparer.OrdinalIgnoreCase);

    /// <summary>取(或建立)某个硬件的 key 缓存。</summary>
    static HardwareKeyCache GetHardwareKeyCache(IHardware hw, string hwName)
    {
        // 缓存键:硬件类型 + 硬件名 —— 同一块硬件每轮都命中同一个缓存。
        var cacheKey = $"{hw.HardwareType}/{hwName}";
        var ident = hw.Identifier?.ToString() ?? "";
        var prefix = $"{hw.HardwareType}/{hwName}/";

        if (_hardwareKeyCaches.TryGetValue(cacheKey, out var cache))
        {
            // 硬件被替换(标识变了)⇒ 缓存作废,重建。
            if (!string.Equals(cache.Identifier, ident, StringComparison.Ordinal) ||
                !string.Equals(cache.Prefix, prefix, StringComparison.Ordinal))
            {
                cache = new HardwareKeyCache { Identifier = ident, Prefix = prefix };
                _hardwareKeyCaches[cacheKey] = cache;
            }
            return cache;
        }

        cache = new HardwareKeyCache { Identifier = ident, Prefix = prefix };
        _hardwareKeyCaches[cacheKey] = cache;
        return cache;
    }

    /// <summary>取某个传感器的完整 key(优先用缓存)。</summary>
    static string GetSensorKey(HardwareKeyCache cache, ISensor sensor)
    {
        // 缓存键用「传感器类型 + 名字」,避免同名不同类型的传感器撞车。
        var sensorKey = $"{sensor.SensorType}/{sensor.Name}";
        if (cache.Keys.TryGetValue(sensorKey, out var fullKey))
        {
            return fullKey;
        }

        // 首次遇到:拼出完整 key 并缓存。
        fullKey = cache.Prefix + sensorKey;
        cache.Keys[sensorKey] = fullKey;
        return fullKey;
    }

    /// <summary>递归更新硬件并收集传感器。</summary>
    static void UpdateAndCollect(IHardware hw, Dictionary<string, float> raw)
    {
        // 老机械盘降频 —— 见 ShouldSkipHdd()。
        // 固态盘降频 —— 见 ShouldSkipStorage()。
        // 跳过 Update() 时它的传感器值仍是上次读到的,照常收集即可。
        if (!ShouldSkipHdd(hw) && !ShouldSkipStorage(hw) && !ShouldSkipGpu(hw))
        {
            // 逐硬件埋点:一轮采集要 1.5 秒,必须知道是哪块硬件吃的。
            // 只在超过阈值时记,避免日志被刷屏。
            var t0 = Stopwatch.GetTimestamp();
            hw.Update();
            var ms = (Stopwatch.GetTimestamp() - t0) * 1000.0 / Stopwatch.Frequency;
            // 逐硬件埋点:某一轮要是被某块硬件拖慢,这里能直接点名。
            // 阈值用统一的 SLOW_OP_MS(500ms) —— 排查时临时调低即可,
            // 10ms 会把日志刷爆(2Hz × 十几块硬件)。
            if (ms >= SLOW_OP_MS)
            {
                Log($"SLOW {ms:F0}ms: Update {hw.HardwareType}/{hw.Name}");
            }
        }

        // raw 是字典,key 由 {硬件类型}/{硬件名}/... 拼成。
        // 硬盘(Storage)的"硬件名"就是型号字符串,两块同型号的盘会撞名、互相覆盖,
        // 所以这里给硬盘名追加 LHM 的唯一标识(LHM 的 Identifier 形如 "/nvme/0"、"/hdd/1",
        // 取末段数字做后缀 ⇒ "Samsung SSD 990 PRO 2TB #0"),保证 key 唯一。
        var hwName = hw.Name;
        if (hw.HardwareType == HardwareType.Storage)
        {
            var ident = hw.Identifier?.ToString() ?? "";
            var slash = ident.LastIndexOf('/');
            if (slash >= 0 && slash < ident.Length - 1)
                hwName = $"{hw.Name} #{ident.Substring(slash + 1)}";
        }

        // 🔴 key 缓存:key 的四个组成部分在运行期恒定,只有值在变。
        //   原实现每轮拼 259 个字符串(每秒 647 个)—— 纯浪费,全进 GC。
        //   这里按硬件缓存「传感器 → 完整 key」,之后每轮直接取,零分配。
        var keyCache = GetHardwareKeyCache(hw, hwName);

        foreach (var sensor in hw.Sensors)
        {
            // LHM 默认保留 24 小时历史,这里只用当前值;面板曲线由前端自行维护。
            // 每轮检查也覆盖 Update() 中新激活的传感器,包括暂时没有读数的项。
            if (sensor.ValuesTimeWindow != TimeSpan.Zero)
                sensor.ValuesTimeWindow = TimeSpan.Zero;

            if (sensor.Value.HasValue)
            {
                raw[GetSensorKey(keyCache, sensor)] = sensor.Value.Value;
            }
        }
        foreach (var sub in hw.SubHardware)
            UpdateAndCollect(sub, raw);
    }

    /// <summary>
    /// 读缓存(给 HTTP 用)—— **完全不加锁**。
    ///
    /// 🔴 为什么读缓存不能加锁(2026-11-05 修正):
    ///   采集一轮要几毫秒~几百毫秒(机械盘 SMART 读盘最慢,单次 320ms)。
    ///   如果读缓存也用同一把锁,HTTP 请求就会排在采集后面等 ——
    ///   前端 await 被卡住 ⇒ **面板 freeze**。
    ///
    ///   现在:采集写完缓存后,把**不可变快照**整体替换掉引用;
    ///   读侧拿到的引用永远指向一个完整的、不会再被修改的字典。
    ///   .NET 里 Dictionary 的读是线程安全的(前提是没人同时写同一个 key),
    ///   而我们写的是**新对象**而不是修改旧对象 —— 所以读侧完全安全。
    ///
    ///   `volatile` 保证 CPU 缓存一致性:写线程替换引用后,
    ///   读线程一定能看到新引用。
    /// </summary>
    static Dictionary<string, string> ReadSensors()
    {
        // 快路径:缓存新鲜 ⇒ 直接返回快照的拷贝,零耗时、无锁。
        var snapshot = _cachedSnapshot;
        if (snapshot != null && (DateTime.UtcNow - snapshot.UpdatedAt) < RefreshInterval + CacheTtl)
        {
            return new Dictionary<string, string>(snapshot.Data);
        }

        // 慢路径:缓存过期(后台刷新器卡死/刚启动还没刷第一轮)。
        // 此时同步采一次,保证前端拿到的不是陈旧数据。
        // 罕见路径 —— 正常运行时后台线程每 400ms 刷一次,永远走快路径。
        Log("Cache stale, performing synchronous refresh");
        var raw = ReadRawSensors();
        var result = new Dictionary<string, string>();
        MapSensors(raw, result);

        PublishCache(result);
        return new Dictionary<string, string>(result);
    }

    /// <summary>
    /// 发布新的缓存快照(整体替换引用,不修改旧对象)。
    ///
    /// 🔴 整体替换是关键:读侧拿到的旧快照永远保持完整一致,
    ///   不会出现"读到一半被改了"的情况。
    /// </summary>
    static void PublishCache(Dictionary<string, string> data)
    {
        var now = DateTime.UtcNow;
        _cachedSnapshot = new CacheSnapshot
        {
            Data = data,
            UpdatedAt = now,
        };
        _lastUpdate = now;
        _lastRefreshAt = now;
    }

    /// <summary>缓存快照:数据 + 更新时间。</summary>
    sealed class CacheSnapshot
    {
        public Dictionary<string, string> Data = new();
        public DateTime UpdatedAt;
    }

    /// <summary>
    /// 当前缓存快照。写侧整体替换,读侧只读引用 —— 所以不需要锁。
    /// volatile 保证跨线程可见性。
    /// </summary>
    static volatile CacheSnapshot? _cachedSnapshot;

    /// <summary>
    /// 强制刷新所有机械盘,并返回刷新后的完整数据。
    ///
    /// 🔴 锁的用法:
    ///   采集在 _collectLock 里串行化(和后台刷新器互斥,避免同时操作 LHM 对象);
    ///   但**锁的临界区只包住采集**,快照的发布和返回都在锁外 ——
    ///   HTTP 请求读缓存完全不碰这把锁,所以别的请求不会被拖住。
    /// </summary>
    static Dictionary<string, string> RefreshHddsAndCollect()
    {
        Dictionary<string, string> result;
        lock (_collectLock)
        {
            ForceRefreshHdds();
            var raw = ReadRawSensors();
            result = new Dictionary<string, string>();
            MapSensors(raw, result);
        }

        // 发布快照,让后台刷新器和前端都能立刻看到新数据。
        PublishCache(result);
        _refreshCount++;
        return new Dictionary<string, string>(result);
    }

    /// <summary>
    /// 从所有 GPU 传感器中筛选出首选(独显)GPU 的传感器。
    /// 优先级: NVIDIA > AMD RX系列 > AMD核显 > Intel
    /// </summary>
    static List<KeyValuePair<string, float>> GetPreferredGpuEntries(Dictionary<string, float> raw)
    {
        var allGpu = raw.Where(kv =>
            kv.Key.StartsWith("GpuNvidia/") ||
            kv.Key.StartsWith("GpuAmd/") ||
            kv.Key.StartsWith("GpuIntel/")).ToList();

        if (allGpu.Count == 0) return allGpu;

        // 获取所有独立 GPU 硬件前缀 (如 "GpuNvidia/NVIDIA GeForce RTX 5070 Ti")
        var gpuPrefixes = allGpu
            .Select(kv => string.Join("/", kv.Key.Split('/').Take(2)))
            .Distinct()
            .ToList();

        // 按优先级排序: NVIDIA > AMD RX > AMD其他 > Intel
        var preferred = gpuPrefixes
            .OrderBy(p =>
            {
                if (p.StartsWith("GpuNvidia/")) return 0;
                if (p.StartsWith("GpuAmd/") && (p.Contains("RX") || p.Contains("Radeon RX"))) return 1;
                if (p.StartsWith("GpuAmd/")) return 2;
                if (p.StartsWith("GpuIntel/")) return 3;
                return 4;
            })
            .First();

        return allGpu.Where(kv => kv.Key.StartsWith(preferred + "/")).ToList();
    }

    /// <summary>
    /// 传感器查询索引。
    ///
    /// 🔴 为什么需要(2026-11-05 实测):
    ///   MapSensors 里有 41 处 `FirstOrDefault(kv => kv.Key.Contains(...))`、
    ///   103 处字符串 Contains。raw 字典有 259 条 ⇒ **每轮约 1 万次字符串比较**,
    ///   2.5 轮/秒 ⇒ 每秒 2.5 万次纯字符串匹配。这是 sidecar CPU 的大头,
    ///   跟传感器读不读得快无关 —— 纯 CPU 浪费。
    ///
    /// 怎么优化:
    ///   key 结构是固定的 4 段:`硬件类型/硬件名/传感器类型/传感器名`。
    ///   所以可以按「硬件类型 + 传感器类型」建二级索引,查询时直接命中,
    ///   不再全表扫描。
    ///
    /// 🔴 语义必须一模一样:
    ///   原来的 `FirstOrDefault` 取的是**遍历顺序里第一个**匹配的条目
    ///   (Dictionary 保持插入顺序 = LHM 枚举顺序)。
    ///   索引必须保留这个「第一个」语义,否则温度/功耗会取到别的传感器,
    ///   面板直接显示错值。所以每个索引槽只存**首个**匹配项。
    /// </summary>
    sealed class SensorIndex
    {
        /// <summary>硬件类型 → 该类型下的全部条目(保持原始顺序)。</summary>
        public readonly Dictionary<string, List<KeyValuePair<string, float>>> ByHardwareType =
            new(StringComparer.OrdinalIgnoreCase);

        /// <summary>
        /// 「硬件类型/传感器类型」→ 该组内的条目(保持原始顺序)。
        /// 例:"Cpu/Temperature" → CPU 的全部温度传感器。
        /// </summary>
        public readonly Dictionary<string, List<KeyValuePair<string, float>>> ByHardwareAndSensorType =
            new(StringComparer.OrdinalIgnoreCase);

        /// <summary>「硬件类型/传感器类型/传感器名」→ 值(精确匹配,O(1))。</summary>
        public readonly Dictionary<string, float> ByExactName =
            new(StringComparer.OrdinalIgnoreCase);

        /// <summary>本索引对应的 key 集合指纹,用来判断是否需要重建。</summary>
        public readonly int KeyCount;

        public SensorIndex(Dictionary<string, float> raw)
        {
            foreach (var kv in raw)
            {
                var parts = kv.Key.Split('/');
                if (parts.Length < 3) continue;

                var hwType = parts[0];
                var sensorType = parts[2];

                if (!ByHardwareType.TryGetValue(hwType, out var hwList))
                {
                    hwList = new List<KeyValuePair<string, float>>();
                    ByHardwareType[hwType] = hwList;
                }
                hwList.Add(kv);

                var group = hwType + "/" + sensorType;
                if (!ByHardwareAndSensorType.TryGetValue(group, out var gList))
                {
                    gList = new List<KeyValuePair<string, float>>();
                    ByHardwareAndSensorType[group] = gList;
                }
                gList.Add(kv);

                // 精确名索引:只在第一个出现时写入(保持"第一个"语义)。
                var exact = group + "/" + parts[3];
                if (!ByExactName.ContainsKey(exact))
                {
                    ByExactName[exact] = kv.Value;
                }
            }
            KeyCount = raw.Count;
            // 记下 key 列表的快照,用于判断索引是否还有效。
            _keySnapshot = new List<string>(raw.Keys);
        }

        /// <summary>建索引时的 key 快照(用于失效判断)。</summary>
        private readonly List<string> _keySnapshot;

        /// <summary>
        /// 判断这个索引对给定的 raw 是否仍然有效。
        ///
        /// 🔴 必须比**内容**不能只比数量:硬件插拔时 key 集合可能变了但数量
        ///   恰好相同,只比数量会让索引带着旧值继续用 ⇒ 面板显示错数据。
        /// </summary>
        public bool Matches(Dictionary<string, float> raw)
        {
            if (raw.Count != _keySnapshot.Count) return false;

            // 数量相同 ⇒ 逐个比对 key(顺序也要一致,因为"第一个匹配"依赖顺序)。
            var i = 0;
            foreach (var kv in raw)
            {
                if (i >= _keySnapshot.Count) return false;
                if (!string.Equals(kv.Key, _keySnapshot[i], StringComparison.Ordinal)) return false;
                i++;
            }
            return true;
        }
    }

    /// <summary>
    /// 查询加速器:包装一个「子集条目列表」,提供按子串查找的能力。
    ///
    /// 原理:所有查询片段都形如 "/传感器类型/名字"(例如 "/Temperature/CPU Package")。
    /// 先按传感器类型把范围缩小到几条,再在其中做 Contains 匹配 ——
    /// 扫描量从「整个子集(几十~上百条)」降到「同类型传感器(通常 3~10 条)」。
    ///
    /// 🔴 语义保证:
    ///   - 返回的仍是**原始顺序里第一个**匹配的条目(与 FirstOrDefault 完全一致);
    ///   - 缩小范围是安全的,因为 Contains 片段里明确带了传感器类型,
    ///     不含该类型的条目本来也匹配不上;
    ///   - 片段里**解析不出**传感器类型时(例如只写 "/Clock/"),退回全量扫描,
    ///     保证行为不变。
    /// </summary>
    sealed class SubsetQuery
    {
        private readonly List<KeyValuePair<string, float>> _items;
        private readonly Dictionary<string, List<IndexedItem>> _bySensorType;

        /// <summary>
        /// 各传感器类型组里的条目,**带原始索引**。
        ///
        /// 🔴 为什么要有原始索引:
        ///   查询语义是「取**原始顺序里第一个**匹配的条目」。缩小范围后如果只在
        ///   组内找第一个,当查询片段**横跨多种类型**时就会取错 ——
        ///   例如 SUSEDVMEM 的片段同时含 "/SmallData/..." 和 "/Data/...",
        ///   两组的条目在原始列表里是交错的,组内第一个 ≠ 全局第一个。
        ///
        ///   带上原始索引,合并多组后按索引排序,「第一个」的含义就与原始实现一致。
        /// </summary>
        readonly struct IndexedItem
        {
            public readonly int Index;
            public readonly KeyValuePair<string, float> Item;
            public IndexedItem(int index, KeyValuePair<string, float> item)
            {
                Index = index;
                Item = item;
            }
        }

        public SubsetQuery(List<KeyValuePair<string, float>> items)
        {
            _items = items;
            _bySensorType = new Dictionary<string, List<IndexedItem>>(StringComparer.OrdinalIgnoreCase);
            for (int i = 0; i < items.Count; i++)
            {
                var kv = items[i];
                var parts = kv.Key.Split('/');
                if (parts.Length < 3) continue;
                if (!_bySensorType.TryGetValue(parts[2], out var list))
                {
                    list = new List<IndexedItem>();
                    _bySensorType[parts[2]] = list;
                }
                list.Add(new IndexedItem(i, kv));
            }
        }

        /// <summary>取片段里的传感器类型部分,取不到返回 null。</summary>
        private static string? ExtractSensorType(string fragment)
        {
            // 片段形如 "/Temperature/CPU Package" 或 "/Power/GPU Package"
            var start = fragment.IndexOf('/');
            if (start < 0) return null;
            var rest = fragment.Substring(start + 1);
            var slash = rest.IndexOf('/');
            if (slash <= 0) return null;
            var type = rest.Substring(0, slash);
            return type.Length == 0 ? null : type;
        }

        /// <summary>
        /// 找出第一个 key 包含任一给定片段的条目(与 FirstOrDefault(多条件) 语义一致)。
        /// </summary>
        public KeyValuePair<string, float> FirstOrDefault(params string[] fragments)
        {
            foreach (var kv in Scan(fragments, null, null))
            {
                if (ContainsAny(kv.Key, fragments)) return kv;
            }
            return default;
        }

        /// <summary>
        /// 收集候选条目:按片段涉及的所有传感器类型分组,再按**原始索引**合并排序。
        ///
        /// 🔴 语义保证(与原始全量扫描完全一致):
        ///   - 合并后按原始索引排序 ⇒ 遍历顺序与原始列表相同;
        ///   - 涉及多种类型时,各组的条目会按原始位置交错排列(而不是"先 A 组再 B 组");
        ///   - 某个类型在子集里不存在时**不会放弃** —— 其它类型的片段照样能匹配
        ///     (原实现是全量扫描,一定能找到;这里必须等价)。
        ///
        /// 片段里解析不出类型时(比如 "/Clock/"),退回全量扫描。
        /// </summary>
        private List<KeyValuePair<string, float>> Scan(
            string[] fragments, string[]? required, string[]? exclude)
        {
            // 收集涉及的类型
            var types = new List<string>();
            bool anyTypeResolved = false;
            foreach (var frag in fragments)
            {
                var type = ExtractSensorType(frag);
                if (type == null) continue;
                anyTypeResolved = true;
                if (!types.Contains(type)) types.Add(type);
            }

            if (!anyTypeResolved)
            {
                // 片段里没有类型信息 ⇒ 全量扫描(保证行为不变)
                return _items;
            }

            // 把所有涉及类型的组按原始索引合并
            var merged = new List<IndexedItem>();
            bool found = false;
            foreach (var type in types)
            {
                if (!_bySensorType.TryGetValue(type, out var list)) continue;
                found = true;
                merged.AddRange(list);
            }

            if (!found)
            {
                // 一个涉及的类型都不存在 ⇒ 整组都不可能匹配 ⇒ 空
                return new List<KeyValuePair<string, float>>();
            }

            merged.Sort((a, b) => a.Index.CompareTo(b.Index));

            var result = new List<KeyValuePair<string, float>>(merged.Count);
            foreach (var m in merged) result.Add(m.Item);
            return result;
        }

        /// <summary>key 是否包含任一给定片段。</summary>
        static bool ContainsAny(string key, string[] fragments)
        {
            foreach (var frag in fragments)
            {
                if (key.Contains(frag, StringComparison.Ordinal)) return true;
            }
            return false;
        }

        /// <summary>
        /// 找出第一个「key 包含任一 include 片段、且不含任何 exclude 片段」的条目。
        ///
        /// 用于带否定条件的查询,例如:
        ///   GPU 核心温度 = 含 "/Temperature/GPU" 但不含 "Memory"/"Junction"/"VR SoC"
        ///
        /// 🔴 语义与原始 `FirstOrDefault(kv =&gt; kv.Key.Contains(A) &amp;&amp; !kv.Key.Contains(B))` 一致:
        ///   - 仍是原始顺序里第一个满足条件的条目;
        ///   - 扫描范围先用 include 片段里的传感器类型缩小(若该类型在子集里不存在,
        ///     则整组都不可能匹配,直接返回空 —— 这与原逻辑等价,
        ///     因为原逻辑也会因为找不到该类型而返回 default);
        ///   - exclude 条件逐条照旧检查。
        /// </summary>
        public KeyValuePair<string, float> FirstOrDefault(
            string[] include, string[] exclude)
        {
            // 候选集:涉及的所有类型按原始索引合并(见 Scan 的说明)
            foreach (var kv in Scan(include, null, exclude))
            {
                if (!ContainsAny(kv.Key, include)) continue;

                bool excluded = false;
                foreach (var frag in exclude)
                {
                    if (kv.Key.Contains(frag, StringComparison.Ordinal)) { excluded = true; break; }
                }
                if (excluded) continue;

                return kv;
            }
            return default;
        }

        /// <summary>
        /// 找出第一个 key 以给定后缀结尾的条目。
        ///
        /// 原来的写法是 `FirstOrDefault(kv =&gt; kv.Key.EndsWith("/Temperature/Temperature #2"))`。
        /// 这里用「传感器类型 + 传感器名」精确查表 —— 后缀本身就等价于
        /// 「类型是 Temperature 且名字是 Temperature #2」,结果一致。
        /// </summary>
        public KeyValuePair<string, float> FirstEndingWith(string suffix)
        {
            // suffix 形如 "/Temperature/Temperature #2"
            var parts = suffix.Split('/');
            if (parts.Length >= 3)
            {
                var sensorType = parts[1];
                var sensorName = string.Join("/", parts.Skip(2));
                if (_bySensorType.TryGetValue(sensorType, out var group))
                {
                    foreach (var indexed in group)
                    {
                        if (indexed.Item.Key.EndsWith(suffix, StringComparison.Ordinal))
                            return indexed.Item;
                    }
                    return default;
                }
                return default;
            }
            // 解析不了就退回全量扫描。
            foreach (var kv in _items)
            {
                if (kv.Key.EndsWith(suffix, StringComparison.Ordinal)) return kv;
            }
            return default;
        }

        /// <summary>
        /// 三段式查找:key 需同时满足
        ///   (含任一 include) 且 (含任一 required,若非空) 且 (不含任何 exclude)。
        ///
        /// 对应原始写法:
        ///   kv.Key.Contains(A) || kv.Key.Contains(B)
        ///   &amp;&amp; (kv.Key.Contains(C) || kv.Key.Contains(D))
        ///   &amp;&amp; !kv.Key.Contains(E)
        ///
        /// 🔴 语义与原始 FirstOrDefault 完全一致(仍是原始顺序里第一个满足条件的)。
        /// </summary>
        public KeyValuePair<string, float> FirstOrDefault(
            string[] include, string[] required, string[] exclude)
        {
            // 候选集:涉及的所有类型按原始索引合并(见 Scan 的说明)
            foreach (var kv in Scan(include, required, exclude))
            {
                if (!ContainsAny(kv.Key, include)) continue;

                if (required.Length > 0)
                {
                    bool hasRequired = false;
                    foreach (var frag in required)
                    {
                        if (kv.Key.Contains(frag, StringComparison.Ordinal)) { hasRequired = true; break; }
                    }
                    if (!hasRequired) continue;
                }

                bool excluded = false;
                foreach (var frag in exclude)
                {
                    if (kv.Key.Contains(frag, StringComparison.Ordinal)) { excluded = true; break; }
                }
                if (excluded) continue;

                return kv;
            }
            return default;
        }

        /// <summary>按谓词找所有匹配项的值(用于 Max/Average/Sum 计算)。</summary>
        public List<float> ValuesWhere(Func<string, bool> predicate)
        {
            var list = new List<float>();
            foreach (var kv in _items)
            {
                if (predicate(kv.Key)) list.Add(kv.Value);
            }
            return list;
        }

        /// <summary>
        /// 按「含某片段」筛选出全部值(用于 Max/Average/Sum 计算)。
        ///
        /// 与原写法 `items.Where(kv =&gt; kv.Key.Contains(frag)).Select(kv =&gt; kv.Value)` 等价。
        /// </summary>
        /// <summary>
        /// 按「含某片段且不含排除片段」筛选出全部值。
        ///
        /// 对应原写法:
        ///   items.Where(kv =&gt; kv.Key.Contains(A) &amp;&amp; !kv.Key.Contains(B)).Select(kv =&gt; kv.Value)
        /// </summary>
        public List<float> ValuesContainingExcluding(string include, string[] exclude)
        {
            var list = new List<float>();
            foreach (var kv in _items)
            {
                if (!kv.Key.Contains(include, StringComparison.Ordinal)) continue;
                bool excluded = false;
                foreach (var frag in exclude)
                {
                    if (kv.Key.Contains(frag, StringComparison.Ordinal)) { excluded = true; break; }
                }
                if (excluded) continue;
                list.Add(kv.Value);
            }
            return list;
        }

        /// <summary>
        /// 三条件版本:key 必须同时含 include、含 required,且不含 exclude 里的任何一个。
        ///
        /// 对应原写法:
        ///   kv.Key.Contains(A) &amp;&amp; kv.Key.Contains(B) &amp;&amp; !kv.Key.Contains(C)
        /// </summary>
        public List<float> ValuesContainingExcluding(string include, string required, string[] exclude)
        {
            var list = new List<float>();
            foreach (var kv in _items)
            {
                if (!kv.Key.Contains(include, StringComparison.Ordinal)) continue;
                if (!kv.Key.Contains(required, StringComparison.Ordinal)) continue;
                bool excluded = false;
                foreach (var frag in exclude)
                {
                    if (kv.Key.Contains(frag, StringComparison.Ordinal)) { excluded = true; break; }
                }
                if (excluded) continue;
                list.Add(kv.Value);
            }
            return list;
        }

        public List<float> ValuesContaining(params string[] fragments)
        {
            var list = new List<float>();
            foreach (var kv in _items)
            {
                foreach (var frag in fragments)
                {
                    if (kv.Key.Contains(frag, StringComparison.Ordinal))
                    {
                        list.Add(kv.Value);
                        break;
                    }
                }
            }
            return list;
        }

        /// <summary>子集里全部条目(用于需要全量遍历的场合)。</summary>
        public List<KeyValuePair<string, float>> Items => _items;
    }

    /// <summary>缓存的索引。key 集合不变时直接复用(索引重建本身也有成本)。</summary>
    static SensorIndex? _sensorIndex;

    /// <summary>
    /// 取得(必要时重建)传感器索引。
    ///
    /// 🔴 失效判断必须看**内容**而不是只看数量:
    ///   原来只比 raw.Count。硬件插拔时,如果 key 集合变了但数量恰好相同
    ///   (比如换了一块同数量的盘),索引就会被误判为有效 —— 里面存的是
    ///   **上一轮的旧值**,面板会显示错数据。
    ///
    ///   现在比对 key 集合(逐个字符串比较)。265 个 key 的比较成本远低于
    ///   重建索引,而且只在数量相同时才做 —— 平时零开销。
    /// </summary>
    static SensorIndex GetSensorIndex(Dictionary<string, float> raw)
    {
        if (_sensorIndex != null && _sensorIndex.Matches(raw))
        {
            return _sensorIndex;
        }

        var sw = Stopwatch.GetTimestamp();
        var idx = new SensorIndex(raw);
        _sensorIndex = idx;
        var ms = (Stopwatch.GetTimestamp() - sw) * 1000.0 / Stopwatch.Frequency;
        Log($"Sensor index rebuilt: {raw.Count} entries, {ms:F1}ms");

        return idx;
    }

    /// <summary>
    /// 取某个进程的所有子孙进程 PID。
    ///
    /// 用 System.Diagnostics 枚举(比 WMI 快得多:实测 5ms vs 100ms+),
    /// 结果缓存 2 秒 —— 前端 2Hz 查询,缓存能挡掉大部分重复枚举。
    /// </summary>
    internal static List<uint> GetDescendantPids(uint rootPid)
    {
        var now = DateTime.UtcNow;
        if (_descendantCachePid == rootPid && (now - _descendantCacheAt) < TimeSpan.FromSeconds(2))
        {
            return _descendantCache;
        }

        var result = new List<uint>();
        try
        {
            // 用 Win32 ToolHelp 快照枚举进程树(比 WMI 快得多:
            // 实测 5ms vs 100ms+)。System.Diagnostics.Process 没有 ParentId 属性,
            // 要拿父子关系只能走 ToolHelp 或 WMI —— 这里用 ToolHelp。
            var children = GetChildPidsNative(rootPid);
            result.AddRange(children);

            // 递归收集更深层
            var queue = new Queue<uint>(children);
            while (queue.Count > 0)
            {
                var current = queue.Dequeue();
                foreach (var c in GetChildPidsNative(current))
                {
                    if (!result.Contains(c))
                    {
                        result.Add(c);
                        queue.Enqueue(c);
                    }
                }
            }
        }
        catch
        {
            // 枚举失败就返回空(退化成只匹配主进程)
        }

        _descendantCachePid = rootPid;
        _descendantCacheAt = now;
        _descendantCache = result;
        return result;
    }

    static List<uint> _descendantCache = new();
    static uint _descendantCachePid = 0;
    static DateTime _descendantCacheAt = DateTime.MinValue;

    /// <summary>
    /// 取某进程的直接子进程 PID(走 Win32 ToolHelp 快照,比 WMI 快得多)。
    /// </summary>
    static List<uint> GetChildPidsNative(uint parentPid)
    {
        var result = new List<uint>();
        var snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if (snapshot == INVALID_HANDLE_VALUE) return result;

        try
        {
            var entry = new PROCESSENTRY32();
            entry.dwSize = (uint)Marshal.SizeOf<PROCESSENTRY32>();
            if (Process32First(snapshot, ref entry))
            {
                do
                {
                    if (entry.th32ParentProcessID == parentPid)
                        result.Add(entry.th32ProcessID);
                    entry.dwSize = (uint)Marshal.SizeOf<PROCESSENTRY32>();
                } while (Process32Next(snapshot, ref entry));
            }
        }
        catch
        {
            // 忽略
        }
        finally
        {
            CloseHandle(snapshot);
        }
        return result;
    }

    const uint TH32CS_SNAPPROCESS = 0x00000002;
    static readonly IntPtr INVALID_HANDLE_VALUE = new(-1);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct PROCESSENTRY32
    {
        public uint dwSize;
        public uint cntUsage;
        public uint th32ProcessID;
        public IntPtr th32DefaultHeapID;
        public uint th32ModuleID;
        public uint cntThreads;
        public uint th32ParentProcessID;
        public int pcPriClassBase;
        public uint dwFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string szExeFile;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr CreateToolhelp32Snapshot(uint dwFlags, uint th32ProcessID);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool Process32First(IntPtr hSnapshot, ref PROCESSENTRY32 lppe);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool Process32Next(IntPtr hSnapshot, ref PROCESSENTRY32 lppe);

    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr hObject);

    static void MapSensors(Dictionary<string, float> raw, Dictionary<string, string> result)
    {
        // ─── 取子集 ───────────────────────────────────────────
        //
        // 🔴 这里必须用**当前这一轮的 raw** 过滤,不能用缓存索引里的条目:
        //   索引是跨轮复用的,里面存的是**建索引那一轮的旧值**。
        //   拿旧值当子集 ⇒ 面板显示的是上一轮的读数(温度/负载/频率全是错的)。
        //
        //   索引只用来加速「按传感器类型查」,不用来提供数据本身。
        List<KeyValuePair<string, float>> GetGroup(params string[] hwTypes)
        {
            var list = new List<KeyValuePair<string, float>>();
            foreach (var kv in raw)
            {
                var slash = kv.Key.IndexOf('/');
                if (slash <= 0) continue;
                var hwType = kv.Key.Substring(0, slash);
                foreach (var t in hwTypes)
                {
                    if (string.Equals(hwType, t, StringComparison.OrdinalIgnoreCase))
                    {
                        list.Add(kv);
                        break;
                    }
                }
            }
            return list;
        }

        // ⚠️ 上面的 GetGroup 保持 raw 原始顺序 —— 这点很关键:
        //   原始代码是 `raw.Where(kv => kv.Key.StartsWith("Motherboard/") || kv.Key.StartsWith("SuperIO/"))`,
        //   Motherboard 和 SuperIO 的条目是**按 raw 顺序交替出现**的。
        //   如果改成"先全 Motherboard 再全 SuperIO",顺序就变了 ——
        //   而"取第一个匹配项"依赖顺序,会导致风扇转速/温度取到**另一个传感器**。
        //   实测踩过:SuperIO 在 raw 里排在 Motherboard 前面,重排后
        //   FCPU 从 772 变成 789(读到了不同的风扇)。

        // ==================== CPU ====================
        var cpuEntries = GetGroup("Cpu");
        var cpuQ = new SubsetQuery(cpuEntries);
        // 主板条目提前取出:CPU 电压优先用主板的 Vcore(见下方说明)
        var moboEntries = GetGroup("Motherboard", "SuperIO");
        var moboQ = new SubsetQuery(moboEntries);

        // CPU 温度: Package > Core Average > Core Max > 所有Core平均
        var cpuTemp = cpuQ.FirstOrDefault("/Temperature/CPU Package", "/Temperature/Package", "/Temperature/Core Average", "/Temperature/Core (Tctl/Tdie)");
        if (cpuTemp.Value > 0)
        {
            result["TCPU"] = cpuTemp.Value.ToString("F0", CultureInfo.InvariantCulture);
        }
        else
        {
            var coreAvgs = cpuQ.ValuesContaining("/Temperature/Core Average");
            var cores = cpuQ.ValuesContainingExcluding("/Temperature/Core", new[] { "Max", "Average" });
            if (coreAvgs.Count > 0)
                result["TCPU"] = coreAvgs.Max().ToString("F0", CultureInfo.InvariantCulture);
            else if (cores.Count > 0)
                result["TCPU"] = cores.Average().ToString("F0", CultureInfo.InvariantCulture);
            else
                result["TCPU"] = "0";
        }

        // CPU 利用率: Total > Core Average > 所有Core平均
        var cpuLoad = cpuQ.FirstOrDefault("/Load/CPU Total", "/Load/Total", "/Load/Core Average");
        if (cpuLoad.Value > 0)
        {
            result["SCPUUTI"] = cpuLoad.Value.ToString("F1", CultureInfo.InvariantCulture);
        }
        else
        {
            var coreLoads = cpuQ.ValuesContainingExcluding("/Load/Core", new[] { "Max", "Average" });
            result["SCPUUTI"] = coreLoads.Count > 0
                ? coreLoads.Average().ToString("F1", CultureInfo.InvariantCulture)
                : "0";
        }

        // CPU 单核最高负载:16 线程的平均值会把"有核在满载"这件事稀释掉
        // (实测平均 23.2% 的同时,单核最高 53.6%),这个数才反映真实压力。
        var cpuCoreMax = cpuQ.FirstOrDefault("/Load/CPU Core Max", "/Load/Core Max");
        if (cpuCoreMax.Value > 0)
        {
            result["SCPUMAX"] = cpuCoreMax.Value.ToString("F1", CultureInfo.InvariantCulture);
        }
        else
        {
            var coreLoadsPeak = cpuQ.ValuesContainingExcluding("/Load/Core", new[] { "Max", "Average", "Total" });
            result["SCPUMAX"] = coreLoadsPeak.Count > 0
                ? coreLoadsPeak.Max().ToString("F1", CultureInfo.InvariantCulture)
                : "0";
        }

        // CPU 频率 (取最高核心频率)
        var cpuClocks = cpuQ.ValuesContainingExcluding("/Clock/Core", new[] { "Bus", "Cache" });
        result["SCPUCLK"] = cpuClocks.Count > 0
            ? cpuClocks.Max().ToString("F0", CultureInfo.InvariantCulture)
            : (cpuQ.FirstOrDefault("/Clock/").Value > 0
                ? cpuQ.FirstOrDefault("/Clock/").Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0");

        // CPU 有效频率:上面那个是"最高请求频率"(核心向系统申请的频率),
        // 这个才是核心真正在跑的频率。取所有核里**最高**的那个有效频率
        // (LHM 的 key 形如 ".../Clock/Core #3 (Effective)"),
        // 不用 LHM 自带的 "Cores (Average Effective)" —— 那是平均值,轻载时会被其他核拉低。
        var effClocks = cpuQ.ValuesContainingExcluding(
            "/Clock/", "(Effective)", new[] { "Cores (Average" });

        // 兜底:该 CPU 不暴露单核有效频率时,退回 LHM 的平均值
        if (effClocks.Count == 0)
        {
            var avgEff = cpuQ.FirstOrDefault("/Clock/Cores (Average Effective)");
            if (avgEff.Value > 0) effClocks.Add(avgEff.Value);
        }

        result["SCPUCLKEFF"] = effClocks.Count > 0
            ? effClocks.Max().ToString("F0", CultureInfo.InvariantCulture)
            : "0";

        // CPU 电压(Vcore):
        // LHM 对 Zen5(CPU model 0x44) 不暴露 SVI2 电压(源码里显式跳过),
        // 其 "Core #N VID" 是拿 SVI2 公式解码 Zen5 的 CurCpuVid,实测得 0.46V 这类
        // 物理上不可能的值,所以 CPU 侧的 VID 一律不可用。
        // 唯一可信来源是主板 SuperIO 的 Vcore(IT8696E 的 Voltage #1,实测 ~1.0V,
        // 与 AIDA64 快照的 VCPU=1.020 一致)。
        // 原逻辑:含 "/Voltage/" 且(含 "Vcore" 或 "VCore")。
        // "/Voltage/Vcore" 这种片段本身就同时满足两个条件,所以合成一个正向片段即可。
        var moboVcore = moboQ.FirstOrDefault(
            new[] { "/Voltage/Vcore", "/Voltage/VCore" }, new string[0]);
        if (moboVcore.Value <= 0 &&
            (HasVerifiedIt8696SensorLayout(_baseboardManufacturer, _baseboardProduct) ||
             HasIt8696NumberedLayout(moboEntries)))
        {
            // 兜底:LHM default 分支下电压传感器是通用占位名 "Voltage #1"
            moboVcore = moboQ.FirstEndingWith("/Voltage/Voltage #1");
        }
        result["VCPU"] = moboVcore.Value > 0
            ? moboVcore.Value.ToString("F3", CultureInfo.InvariantCulture)
            : "--";

        // CPU 功耗: Package > PPT > Core Power之和 > CPU Power
        var cpuPower = cpuQ.FirstOrDefault("/Power/CPU Package", "/Power/Package", "/Power/PPT", "/Power/CPU Power");
        if (cpuPower.Value > 0)
        {
            result["PCPUPKG"] = cpuPower.Value.ToString("F1", CultureInfo.InvariantCulture);
        }
        else
        {
            var corePowers = cpuQ.ValuesContainingExcluding("/Power/Core", new[] { "Uncore" });
            result["PCPUPKG"] = corePowers.Count > 0
                ? corePowers.Sum().ToString("F1", CultureInfo.InvariantCulture)
                : (cpuQ.FirstOrDefault("/Power/").Value > 0
                    ? cpuQ.FirstOrDefault("/Power/").Value.ToString("F1", CultureInfo.InvariantCulture)
                    : "0");
        }

        // ==================== 主板 (SuperIO: ITE IT8696E) ====================
        // LHM 的部分主板分支会提供语义名称，另一些只返回 Temperature #N / Fan #N。
        // 通用编号只在 WMI 确认型号为 Gigabyte X870 AORUS ELITE WIFI7 时使用，
        // 该布局对应 LHM 对此型号的 IT8696E 传感器顺序。其他型号只按语义名称匹配。

        // 芯片组温度 (PCH):先按语义名匹配,已验证型号才使用编号兜底。
        var chipTemp = FindMotherboardSensor(
            moboEntries,
            _baseboardManufacturer,
            _baseboardProduct,
            new[] { "/Temperature/PCH", "/Temperature/Chipset" },
            "/Temperature/Temperature #2");
        result["TCHIP"] = chipTemp.Value > 0
            ? chipTemp.Value.ToString("F0", CultureInfo.InvariantCulture)
            : "--";

        // VRM 温度:先按语义名匹配,已验证型号才使用编号兜底。
        var vrmTemp = FindMotherboardSensor(
            moboEntries,
            _baseboardManufacturer,
            _baseboardProduct,
            new[] { "/Temperature/VRM", "/Temperature/Voltage Regulator" },
            "/Temperature/Temperature #5");
        result["TVRM"] = vrmTemp.Value > 0
            ? vrmTemp.Value.ToString("F0", CultureInfo.InvariantCulture)
            : "--";

        // CPU 风扇:先按语义名匹配,已验证型号才使用编号兜底。
        var cpuFan = FindMotherboardSensor(
            moboEntries,
            _baseboardManufacturer,
            _baseboardProduct,
            new[] { "/Fan/CPU Fan", "/Fan/CPU Fan #1" },
            "/Fan/Fan #1");
        result["FCPU"] = cpuFan.Value > 0
            ? cpuFan.Value.ToString("F0", CultureInfo.InvariantCulture)
            : "--";

        // 机箱风扇:先按语义名匹配,已验证型号才使用编号兜底。
        var chassisFan = FindMotherboardSensor(
            moboEntries,
            _baseboardManufacturer,
            _baseboardProduct,
            new[] { "/Fan/System Fan #1", "/Fan/Chassis", "/Fan/Case Fan" },
            "/Fan/Fan #2");
        result["FCHA1"] = chassisFan.Value > 0
            ? chassisFan.Value.ToString("F0", CultureInfo.InvariantCulture)
            : "--";

        // ==================== GPU (优先独显) ====================
        var gpuEntries = GetPreferredGpuEntries(raw);
        var gpuQ = new SubsetQuery(gpuEntries);

        if (gpuEntries.Count > 0)
        {
            // GPU 核心温度: 优先精确匹配 "GPU Core",再匹配 "Hot Spot",最后兜底 "GPU"
            var gpuTemp = gpuQ.FirstOrDefault("/Temperature/GPU Core");
            if (gpuTemp.Value <= 0)
                gpuTemp = gpuQ.FirstOrDefault("/Temperature/GPU Hot Spot");
            if (gpuTemp.Value <= 0)
                gpuTemp = gpuQ.FirstOrDefault(
                    new[] { "/Temperature/GPU" },
                    new[] { "Memory", "Junction", "VR SoC" });
            result["TGPU1"] = gpuTemp.Value > 0
                ? gpuTemp.Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 显存/热点温度
            var gpuMemTemp = gpuQ.FirstOrDefault("/Temperature/GPU Hot Spot", "/Temperature/GPU Memory Junction", "/Temperature/GPU Memory", "/Temperature/Hot Spot", "/Temperature/Memory");
            // 过滤无效值(如255表示传感器未就绪)
            result["TGPU1MEM"] = (gpuMemTemp.Value > 0 && gpuMemTemp.Value < 250)
                ? gpuMemTemp.Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 核心利用率: 优先精确匹配 "GPU Core",再匹配 D3D 3D
            var gpuLoad = gpuQ.FirstOrDefault("/Load/GPU Core");
            if (gpuLoad.Value <= 0)
                gpuLoad = gpuQ.FirstOrDefault("/Load/D3D 3D", "/Load/D3D");
            if (gpuLoad.Value <= 0)
                gpuLoad = gpuQ.FirstOrDefault(
                    new[] { "/Load/GPU" },
                    new[] { "Memory", "Bus", "Board", "Power" });
            result["SGPU1UTI"] = gpuLoad.Value > 0
                ? gpuLoad.Value.ToString("F1", CultureInfo.InvariantCulture)
                : "0";

            // GPU 显存利用率
            var gpuMemLoad = gpuQ.FirstOrDefault(
                new[] { "/Load/GPU Memory" }, new[] { "Controller" });
            if (gpuMemLoad.Value <= 0)
                gpuMemLoad = gpuQ.FirstOrDefault("/Load/Memory", "/Load/VRAM");
            result["SVMEMUSAGE"] = gpuMemLoad.Value > 0
                ? gpuMemLoad.Value.ToString("F1", CultureInfo.InvariantCulture)
                : "0";

            // GPU 核心时钟
            var gpuClock = gpuQ.FirstOrDefault("/Clock/GPU Core", "/Clock/Core", "/Clock/GPU Clock");
            result["SGPU1CLK"] = gpuClock.Value > 0
                ? gpuClock.Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 显存时钟
            var gpuMemClock = gpuQ.FirstOrDefault("/Clock/GPU Memory", "/Clock/Memory", "/Clock/VRAM");
            result["SGPU1MEMCLK"] = gpuMemClock.Value > 0
                ? gpuMemClock.Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 功耗: GPU Package > GPU Power > GPU TGP > PPT > Board Power
            var gpuPower = gpuQ.FirstOrDefault("/Power/GPU Package", "/Power/GPU Power", "/Power/GPU TGP", "/Power/PPT", "/Power/Board Power", "/Power/Package Power", "/Power/Power");
            result["PGPU1"] = gpuPower.Value > 0
                ? gpuPower.Value.ToString("F1", CultureInfo.InvariantCulture)
                : "0";

            // GPU 核心功耗:注意 LHM 把 NVIDIA 的核心功耗挂在 Load 类别下(名字叫 "GPU Power"),
            // 不是 Power 类别 —— 这是 LHM 的历史遗留。它和上面的 "GPU Package"(整卡)是两个口径,
            // 空闲时差距明显(实测核心 ~13W / 整卡 ~40W)。
            var gpuCorePower = gpuQ.FirstOrDefault("/Load/GPU Power", "/Load/GPU Core Power");
            result["PGPU1CORE"] = gpuCorePower.Value > 0
                ? gpuCorePower.Value.ToString("F1", CultureInfo.InvariantCulture)
                : "0";

            // GPU PCIe 吞吐(bytes/s → MB/s):显卡与 CPU 之间的实时搬运速率
            var pcieRx = gpuQ.FirstOrDefault("/Throughput/GPU PCIe Rx", "/Throughput/PCIe Rx");
            result["SPCIE1RX"] = pcieRx.Value > 0
                ? Math.Round(pcieRx.Value / 1048576f, 2).ToString("F2", CultureInfo.InvariantCulture)
                : "0.00";

            var pcieTx = gpuQ.FirstOrDefault("/Throughput/GPU PCIe Tx", "/Throughput/PCIe Tx");
            result["SPCIE1TX"] = pcieTx.Value > 0
                ? Math.Round(pcieTx.Value / 1048576f, 2).ToString("F2", CultureInfo.InvariantCulture)
                : "0.00";

            // GPU 电压
            var gpuVolt = gpuQ.FirstOrDefault("/Voltage/GPU Core", "/Voltage/Core", "/Voltage/GPU Voltage");
            result["VGPU1"] = gpuVolt.Value > 0
                ? gpuVolt.Value.ToString("F3", CultureInfo.InvariantCulture)
                : "0";

            // GPU 风扇 1 (优先 Fan 类型,再 Control 类型)
            var gpuFan1 = gpuQ.FirstOrDefault(
                new[] { "/Fan/GPU Fan" }, new string[0], new[] { "#2", "Fan 2" });
            if (gpuFan1.Value <= 0)
                gpuFan1 = gpuQ.FirstOrDefault(
                    new[] { "/Control/GPU Fan", "/Control/Fan" },
                    new string[0], new[] { "#2", "Fan 2" });
            result["DGPU1"] = gpuFan1.Value > 0
                ? gpuFan1.Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 风扇 2
            var gpuFan2 = gpuQ.FirstOrDefault(
                new[] { "/Fan/", "/Control/" },
                new[] { "Fan 2", "Fan #2" }, new string[0]);
            result["DGPU1GPU2"] = gpuFan2.Value > 0
                ? gpuFan2.Value.ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 显存用量 (MB)
            var gpuMemUsed = gpuQ.FirstOrDefault(
                new[] {
                    "/SmallData/GPU Memory Used",
                    "/SmallData/Memory Used",
                    "/Data/GPU Memory Used",
                    "/Data/Memory Used",
                    "/SmallData/VRAM Used",
                    "/Data/VRAM Used" },
                new string[0],
                new[] { "Free", "Total", "Available" });
            result["SUSEDVMEM"] = gpuMemUsed.Value > 0
                ? Math.Round(gpuMemUsed.Value).ToString("F0", CultureInfo.InvariantCulture)
                : "0";

            // GPU 空闲显存 (MB)
            var gpuMemFree = gpuQ.FirstOrDefault("/SmallData/GPU Memory Free", "/SmallData/Memory Free", "/Data/GPU Memory Free", "/Data/Memory Free", "/SmallData/GPU Memory Available", "/Data/GPU Memory Available", "/SmallData/VRAM Free", "/Data/VRAM Free");
            result["SFREEVEM"] = gpuMemFree.Value > 0
                ? Math.Round(gpuMemFree.Value).ToString("F0", CultureInfo.InvariantCulture)
                : "0";
        }
        else
        {
            foreach (var key in new[] {
                "TGPU1", "TGPU1MEM", "SGPU1UTI", "SVMEMUSAGE",
                "SGPU1CLK", "SGPU1MEMCLK", "PGPU1", "PGPU1CORE",
                "SPCIE1RX", "SPCIE1TX",
                "VGPU1", "DGPU1", "DGPU1GPU2", "SUSEDVMEM", "SFREEVEM"
            })
            {
                result.TryAdd(key, "0");
            }
        }

        // ==================== 系统内存 ====================
        // 注意: LibreHardwareMonitor 返回的内存值单位是 GB,不是 bytes
        // LHM 0.9.4+ 会同时输出 "Total Memory" 与 "Virtual Memory" 两组,
        // 两组都带 /Data/Memory Used 与 /Data/Memory Available,
        // 必须排除虚拟内存组,否则 FirstOrDefault 可能取到虚拟内存的数值。
        var ramEntries = raw
            .Where(kv => kv.Key.StartsWith("Memory/") &&
                         !kv.Key.StartsWith("Memory/Virtual"))
            .ToList();
        var ramQ = new SubsetQuery(ramEntries);

        var memUsed = ramQ.FirstOrDefault("/Data/Memory Used", "/Data/Used Memory");
        // LibreHardwareMonitor 返回 GB,转换为 MB
        result["SUSEDMEM"] = memUsed.Value > 0
            ? Math.Round(memUsed.Value * 1024f) // GB → MB
                .ToString("F0", CultureInfo.InvariantCulture)
            : "0";

        var memAvail = ramQ.FirstOrDefault("/Data/Memory Available", "/Data/Available Memory");
        result["SFREEMEM"] = memAvail.Value > 0
            ? Math.Round(memAvail.Value * 1024f).ToString("F0", CultureInfo.InvariantCulture) // GB → MB
            : "0";

        // 内存条温度(DDR5 的 SPD Hub 温度传感器):插了几条就有几个。
        // LHM 的 key 形如 "Memory/Acer - BL.9BWWR.661 (#1)/Temperature/DIMM #1",
        // 只认传感器名里带 "DIMM" 的;必须排除 "Thermal Sensor * Limit" 那几条 ——
        // 它们同样是 Temperature 类型,但值是 55/85 这种规格上限,不是实测温度。
        var dimmTemps = raw
            .Where(kv => kv.Key.StartsWith("Memory/") &&
                         !kv.Key.StartsWith("Memory/Virtual") &&
                         kv.Key.Contains("/Temperature/DIMM"))
            .OrderBy(kv => kv.Key, StringComparer.OrdinalIgnoreCase)
            .Select(kv => kv.Value)
            .ToList();
        for (int i = 0; i < 4; i++)
        {
            result[$"TDIMM{i + 1}"] = (i < dimmTemps.Count && dimmTemps[i] > 0)
                ? dimmTemps[i].ToString("F1", CultureInfo.InvariantCulture)
                : "";
        }

        // ==================== 系统运行时间 ====================
        var uptimeSec = Environment.TickCount64 / 1000;
        var uptimeTs = TimeSpan.FromSeconds(uptimeSec);
        result["SUPTIME"] = $"{(int)uptimeTs.TotalDays}d {uptimeTs.Hours:D2}:{uptimeTs.Minutes:D2}:{uptimeTs.Seconds:D2}";

        // ==================== IP 地址 ====================
        var tIp = Stopwatch.GetTimestamp();
        result["SPRIIPADDR"] = GetPrimaryIP();
        LogTiming("GetPrimaryIP", tIp);

        // ==================== FPS ====================
        // 取"前台窗口那个应用"的实时帧率。
        //
        // 数据来源:PresentMon(ETW 外部观察呈现事件,不注入任何进程)。
        // 🔴 RTSS 共享内存那条路径已于 2026-11-05 移除 —— 本机不再使用 RTSS,
        //   那段代码是永远不会命中的死分支,只会让人误以为 FPS 有两个来源。
        //
        // 键名保持 SRTSSFPS 不变:前端(App.tsx)用的是这个键,改名要动前端,
        //   而历史命名已经用惯了,没必要为了"名字对得上"去改显示层。
        result["SRTSSFPS"] = PresentMonBridge.GetFps();

        // ==================== 前台应用帧指标(PresentMon) ====================
        // 帧时间 / GPU忙时 / GPU延迟 / CPU忙时 —— 同样只统计前台进程。
        // PresentMon 没跑或前台无呈现活动时全部回落 "0",前端照常显示。
        result["SFRAMETIME"] = PresentMonBridge.GetMetric("frametime");
        result["SGPUBUSY"]   = PresentMonBridge.GetMetric("gpubusy");
        result["SGPULATENCY"] = PresentMonBridge.GetMetric("gpulatency");
        result["SCPUBUSY"]   = PresentMonBridge.GetMetric("cpubusy");

        // ==================== 硬盘 ====================
        var tDisk = Stopwatch.GetTimestamp();
        MapStorageSensors(result);
        LogTiming("MapStorageSensors", tDisk);

        // ==================== 网络 ====================
        var tNet = Stopwatch.GetTimestamp();
        MapNetworkSensors(raw, result);
        LogTiming("MapNetworkSensors", tNet);
    }

    /// <summary>
    /// 分段计时辅助:记录某个阶段耗时,超过阈值才记。
    ///
    /// 🔴 这套埋点是 2026-11-05 定位 freeze 时加的:
    ///   实测单轮采集 1.5 秒,但所有硬件 Update 加起来只有 70ms ——
    ///   大头不在传感器读取,而在"把传感器整理成面板字段"这一步。
    ///   没有分段计时就只能瞎猜,现在每个子阶段都有数。
    /// </summary>
    static void LogTiming(string label, long startTicks)
    {
        var ms = (Stopwatch.GetTimestamp() - startTicks) * 1000.0 / Stopwatch.Frequency;
        if (ms >= 50)
        {
            Log($"TIMING {label}: {ms:F0}ms");
        }
    }

    [DllImport("user32.dll")]
    static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);






    /// <summary>
    /// 硬盘温度 + 盘符。
    /// 直接遍历 Computer.Hardware 里的 Storage 硬件,不走 raw 传感器字典 ——
    /// 因为读不到温度时该硬件在 raw 里一条记录都没有(会被误判成"这块盘不存在"),
    /// 而型号名一定要能拿到。
    ///
    /// ⚠️ LHM 枚举硬盘的顺序**不等于**物理磁盘号顺序(实测磁盘 0~3 出来的顺序是 2,3,1,0),
    /// 所以盘符不能按输出序号猜,必须用 LHM 的 Identifier 末段(实测等于物理磁盘号)
    /// 去查 WMI 的"物理磁盘号 → 盘符"映射表。
    ///
    /// 输出 TDISK1..8(温度) / SDISK1..8NAME(型号) / SDISK1..8LETTER(盘符,如 "C:")。
    /// </summary>
    static void MapStorageSensors(Dictionary<string, string> result)
    {
        if (_computer == null) return;

        var letters = GetDiskLetters();
        var disks = new List<(string Model, string Letter, string Temp, string Read, string Write)>();

        foreach (var hw in _computer.Hardware)
        {
            if (hw.HardwareType != HardwareType.Storage) continue;

            // LHM 的 Identifier 形如 "/nvme/2"、"/hdd/0",末段数字即物理磁盘号
            var ident = hw.Identifier?.ToString() ?? "";
            var slash = ident.LastIndexOf('/');
            var diskNo = slash >= 0 && int.TryParse(ident.Substring(slash + 1), out var n) ? n : -1;
            var letter = diskNo >= 0 && letters.TryGetValue(diskNo, out var l) ? l : "";

            // 温度:优先叫 "Temperature" 的,其次是 NVMe 的 "Composite Temperature";
            // 必须排除 Warning/Critical 这类**阈值**传感器 —— 它们也是 Temperature 类型,
            // 值可能是 85 这种上限,误取会让面板显示一个假的"温度"。
            var temp = hw.Sensors.FirstOrDefault(s =>
                s.SensorType == SensorType.Temperature && s.Name == "Temperature");
            if (temp == null)
                temp = hw.Sensors.FirstOrDefault(s =>
                    s.SensorType == SensorType.Temperature && s.Name == "Composite Temperature");
            if (temp == null)
                temp = hw.Sensors.FirstOrDefault(s =>
                    s.SensorType == SensorType.Temperature &&
                    !s.Name.Contains("Warning") && !s.Name.Contains("Critical") &&
                    !s.Name.Contains("Threshold") && !s.Name.Contains("Limit"));

            // 实时读写速率:LHM 单位是 bytes/s,这里换算成 MB/s。
            // 硬盘读写动辄几十~几千 MB/s,用 MB/s 数字最短;空闲时就是 0.0。
            var readRate = hw.Sensors.FirstOrDefault(s =>
                s.SensorType == SensorType.Throughput && s.Name == "Read Rate");
            var writeRate = hw.Sensors.FirstOrDefault(s =>
                s.SensorType == SensorType.Throughput && s.Name == "Write Rate");

            disks.Add((
                hw.Name.Trim(),
                letter,
                (temp?.Value.HasValue == true && temp.Value.Value > 0)
                    ? temp.Value.Value.ToString("F0", CultureInfo.InvariantCulture)
                    : "--",
                (readRate?.Value.HasValue == true && readRate.Value.Value > 0)
                    ? (readRate.Value.Value / 1048576f).ToString("F1", CultureInfo.InvariantCulture)
                    : "0.0",
                (writeRate?.Value.HasValue == true && writeRate.Value.Value > 0)
                    ? (writeRate.Value.Value / 1048576f).ToString("F1", CultureInfo.InvariantCulture)
                    : "0.0"
            ));
        }

        // 按盘符字母升序排(C: → D: → E: → G:);没盘符的排最后、按型号名排。
        // 必须排 —— LHM 枚举硬盘的顺序跟物理磁盘号没关系(实测是 2,3,1,0),
        // 不排的话面板上的格子顺序是乱的。
        disks.Sort((a, b) =>
        {
            var ha = !string.IsNullOrEmpty(a.Letter);
            var hb = !string.IsNullOrEmpty(b.Letter);
            if (ha && hb) return string.Compare(a.Letter, b.Letter, StringComparison.OrdinalIgnoreCase);
            if (ha != hb) return ha ? -1 : 1;
            return string.Compare(a.Model, b.Model, StringComparison.OrdinalIgnoreCase);
        });

        int idx = 1;
        foreach (var d in disks)
        {
            if (idx > 8) break;
            result[$"SDISK{idx}NAME"] = d.Model;
            result[$"SDISK{idx}LETTER"] = d.Letter;
            result[$"TDISK{idx}"] = d.Temp;
            result[$"SDISK{idx}R"] = d.Read;
            result[$"SDISK{idx}W"] = d.Write;
            idx++;
        }
    }

    static Dictionary<int, string>? _diskLettersCache;

    /// <summary>
    /// 物理磁盘号 → 盘符(如 2 → "C:")。
    /// 走 WMI 两级关联:Win32_DiskDrive → Win32_DiskPartition → Win32_LogicalDisk。
    /// 盘符基本不会变,只查一次并缓存(插拔硬盘后重启程序即可)。
    /// 查不到就返回空表,调用方把盘符留空。
    /// </summary>
    static Dictionary<int, string> GetDiskLetters()
    {
        if (_diskLettersCache != null) return _diskLettersCache;

        var tWmi = Stopwatch.GetTimestamp();
        var map = new Dictionary<int, string>();
        try
        {
            using var searcher = new ManagementObjectSearcher("SELECT * FROM Win32_DiskDrive");
            using var disks = searcher.Get();
            foreach (ManagementObject disk in disks)
            {
                using (disk)
                {
                    if (disk["Index"] == null) continue;
                    var index = Convert.ToInt32(disk["Index"]);

                    foreach (ManagementObject part in disk.GetRelated("Win32_DiskPartition"))
                    {
                        using (part)
                        {
                            foreach (ManagementObject vol in part.GetRelated("Win32_LogicalDisk"))
                            {
                                using (vol)
                                {
                                    var letter = vol["DeviceID"] as string;
                                    if (!string.IsNullOrEmpty(letter) && !map.ContainsKey(index))
                                        map[index] = letter;
                                }
                            }
                        }
                    }
                }
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[hwdash-sidecar] Disk letter lookup failed: {ex.Message}");
        }

        _diskLettersCache = map;
        var wmiMs = (Stopwatch.GetTimestamp() - tWmi) * 1000.0 / Stopwatch.Frequency;
        Log($"WMI Win32_DiskDrive: {wmiMs:F0}ms (cached for later calls)");
        return map;
    }

    static HashSet<string>? _physicalNicCache;
    static bool _physicalNicQueried = false;

    /// <summary>
    /// 取"真实物理网卡"的连接名集合(如 "WLAN"、"Realtek PCIe 2.5G")。
    ///
    /// 判据:Win32_NetworkAdapter 的 PNPDeviceID 以 PCI\ 或 USB\ 开头 ——
    /// 这两类是真插在总线上的网卡(板载/独立 PCIe 网卡、USB 网卡)。虚拟适配器各有别的前缀:
    ///   BTH\  = 蓝牙 PAN(没人拿蓝牙上网)
    ///   SWD\  = 软件设备(Wintun / Mihomo 这类代理 TUN)
    ///   ROOT\ = 根枚举虚拟适配器(热点、Wi-Fi Direct、"本地连接* N")
    ///
    /// ⚠️ 不能用 Win32_NetworkAdapter 的 PhysicalAdapter 属性来判断 ——
    ///    实测它把"蓝牙网络连接"和"Mihomo"都标成了 True。
    ///
    /// 查询失败或一个都没查到时返回 null,调用方按"不过滤"处理(宁可多显示,不能全藏)。
    /// </summary>
    static HashSet<string>? GetPhysicalNicNames()
    {
        // 🔴 缓存必须区分「查过但为空」和「没查过」:
        //   以前一个 _physicalNicCache 字段同时表示两种状态,导致查不到时
        //   (返回 null)每次都重跑 WMI —— 实测每轮多花 115ms。
        //   现在用 _physicalNicQueried 标记"查过了",哪怕结果是空也直接返回。
        if (_physicalNicQueried) return _physicalNicCache;
        _physicalNicQueried = true;

        try
        {
            var names = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            using var searcher = new ManagementObjectSearcher(
                "SELECT NetConnectionID, PNPDeviceID FROM Win32_NetworkAdapter");
            using var results = searcher.Get();
            foreach (ManagementObject obj in results)
            {
                var connId = obj["NetConnectionID"] as string;
                var pnp = obj["PNPDeviceID"] as string;
                if (string.IsNullOrWhiteSpace(connId) || string.IsNullOrWhiteSpace(pnp)) continue;
                if (pnp.StartsWith("PCI\\", StringComparison.OrdinalIgnoreCase) ||
                    pnp.StartsWith("USB\\", StringComparison.OrdinalIgnoreCase))
                {
                    names.Add(connId.Trim());
                }
            }

            if (names.Count == 0) return null;
            _physicalNicCache = names;
            return names;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[hwdash-sidecar] Physical NIC lookup failed: {ex.Message}");
            return null;
        }
    }

    static void MapNetworkSensors(Dictionary<string, float> raw, Dictionary<string, string> result)
    {
        var netEntries = raw.Where(kv =>
            kv.Key.StartsWith("Network/") || kv.Key.StartsWith("Ethernet/")).ToList();
        var netQ = new SubsetQuery(netEntries);

        // 只留真实物理网卡:代理 TUN、蓝牙 PAN、热点 / Wi-Fi Direct 这类虚拟适配器全部剔掉。
        // 判据见 GetPhysicalNicNames;它返回 null(查询失败)时不过滤,避免把整块网络卡片清空。
        var physicalNics = GetPhysicalNicNames();

        int nicIdx = 1;
        var groups = netEntries
            .GroupBy(kv =>
            {
                var parts = kv.Key.Split('/');
                return parts.Length >= 2 ? parts[1] : "Unknown";
            })
            .Where(g => physicalNics == null || physicalNics.Contains(g.Key))
            .OrderBy(g => g.Key);

        foreach (var group in groups)
        {
            string prefix = $"SNIC{nicIdx}";

            // 网卡真名 —— 前端菜单直接显示它,不再用 "NIC 1 / NIC 2" 这种编号
            // (编号是按网卡名现排的,网卡数量一变(6↔5)整体错位,选中项会漂移)。
            result[$"{prefix}NAME"] = group.Key;

            // 下载速率 (LibreHardwareMonitor 返回 bytes/s,转换为 KB/s)
            var dlRate = group.FirstOrDefault(kv =>
                kv.Key.Contains("/Throughput/Download") ||
                kv.Key.Contains("/Load/Download Speed") ||
                kv.Key.Contains("/Data/Download Speed"));
            result[$"{prefix}DLRATE"] = dlRate.Value > 0
                ? Math.Round(dlRate.Value / 1024f, 2).ToString("F2", CultureInfo.InvariantCulture)
                : "0.00";

            // 上传速率 (KB/s)
            var ulRate = group.FirstOrDefault(kv =>
                kv.Key.Contains("/Throughput/Upload") ||
                kv.Key.Contains("/Load/Upload Speed") ||
                kv.Key.Contains("/Data/Upload Speed"));
            result[$"{prefix}ULRATE"] = ulRate.Value > 0
                ? Math.Round(ulRate.Value / 1024f, 2).ToString("F2", CultureInfo.InvariantCulture)
                : "0.00";

            // 累计下载 (LibreHardwareMonitor 返回 GB,转换为 MB)
            var totDownload = group.FirstOrDefault(kv =>
                kv.Key.Contains("/Data/Data Downloaded") ||
                kv.Key.Contains("/Data/Download") ||
                kv.Key.Contains("/Data/Total Received") ||
                kv.Key.Contains("/Data/Received"));
            result[$"{prefix}TOTDL"] = totDownload.Value > 0
                ? Math.Round(totDownload.Value * 1024f, 1).ToString("F1", CultureInfo.InvariantCulture) // GB → MB
                : "0.0";

            nicIdx++;
        }

        if (nicIdx == 1)
        {
            result["SNIC1DLRATE"] = "0.00";
            result["SNIC1ULRATE"] = "0.00";
            result["SNIC1TOTDL"] = "0.0";
        }
    }

    /// <summary>
    /// 取本机首选 IPv4 地址。
    /// 按"局域网可达性"排序:192.168.x.x > 10.x.x.x > 172.16-31.x.x > 其他,
    /// 并排除回环、APIPA(169.254)、以及代理软件的 TUN 虚拟段(198.18.0.0/15, Mihomo 等会占用)。
    /// </summary>
    static string GetPrimaryIP()
    {
        try
        {
            var candidates = new List<IPAddress>();

            foreach (var ni in NetworkInterface.GetAllNetworkInterfaces())
            {
                if (ni.OperationalStatus != OperationalStatus.Up) continue;
                if (ni.NetworkInterfaceType == NetworkInterfaceType.Loopback) continue;
                if (ni.NetworkInterfaceType == NetworkInterfaceType.Tunnel) continue;

                foreach (var ua in ni.GetIPProperties().UnicastAddresses)
                {
                    var ip = ua.Address;
                    if (ip.AddressFamily != System.Net.Sockets.AddressFamily.InterNetwork) continue;
                    if (IPAddress.IsLoopback(ip)) continue;

                    var b = ip.GetAddressBytes();
                    if (b[0] == 169 && b[1] == 254) continue;          // APIPA
                    if (b[0] == 198 && (b[1] == 18 || b[1] == 19)) continue; // TUN 虚拟段

                    candidates.Add(ip);
                }
            }

            if (candidates.Count == 0) return "127.0.0.1";

            return candidates
                .OrderBy(ip =>
                {
                    var b = ip.GetAddressBytes();
                    if (b[0] == 192 && b[1] == 168) return 0;                  // 家用/办公局域网
                    if (b[0] == 10) return 1;                                  // 大型内网
                    if (b[0] == 172 && b[1] >= 16 && b[1] <= 31) return 2;     // 私有段
                    if (b[0] == 100 && b[1] >= 64 && b[1] <= 127) return 4;    // CGNAT
                    return 3;
                })
                .ThenBy(ip => ip.ToString(), StringComparer.Ordinal)
                .First()
                .ToString();
        }
        catch { }
        return "127.0.0.1";
    }
}

/// <summary>
/// PresentMon 桥:后台子进程抓全局呈现事件,按前台进程过滤,提供 FPS/帧时间/GPU忙/延迟。
///
/// 设计要点:
///   - PresentMon 走 ETW(内核事件追踪)从系统外部观察呈现,不注入、不钩任何
///     渲染 API —— 不会重蹈 RTSSHooks64 冻窗口的覆辙。需要管理员权限,
///     而 sidecar 本来就以管理员跑(LHM 读 CPU 温度就要),权限天然满足。
///   - 抓"全部进程"而不是 --process_name 指定目标:前台窗口随焦点切换,
///     逐个重启 PresentMon 子进程切换目标会丢帧且费劲;全局抓再在内存里
///     按前台 PID 过滤,切焦点零成本。
///   - 帧指标只对"有呈现活动的进程"有意义。浏览器/webview 也呈现(60fps),
///     但切到它们看帧时间同样成立 —— 跟"取前台窗口"的语义一致。
///
/// 数据管线:
///   PresentMon64 --output_stdout --no_console_stats --no_track_gpu 不行 ——
///   GPU 忙时/延迟必须有 --track 默认的 GPU 段。标准参数跑起,CSV 逐行进
///   _framesPerPid[pid] 环形队列(约 2 秒窗口),查询时只取前台 PID。
///
/// 健壮性:
///   - PresentMon64.exe 找不到 ⇒ 永不启动,所有指标返回 "0"(安静降级)。
///   - 子进程死了(被杀/崩溃) ⇒ 下轮查询发现输出流关闭,自动重启(限频)。
///   - 前台进程无呈现(桌面/资源管理器) ⇒ 队列里没它的帧,返回 "0"。
///   - 一切异常吞掉返回 "0",绝不让 FPS 这种锦上添花的指标拖垮整个 /api/hardware。
/// </summary>
static class PresentMonBridge
{
    // ─── 默认开启(可用环境变量临时关) ──────────────────────────
    //
    // PresentMon 是「帧时间 / GPU忙时 / GPU延迟 / CPU忙时」这四个指标的
    // **唯一数据来源** —— RTSS 共享内存那条路径已在 2026-11-05 移除。
    // 寒哥明确要求保留(2026-11-05),所以默认开。
    //
    // 🔴 它的开销是真存在的,所以在实现上做了针对性优化:
    //   ① CSV 解析零分配(手工切分,不用 string.Split)—— 避免每秒几千个
    //      临时字符串进 GC,那才是 sidecar 侧的真实开销来源;
    //   ② 帧环形缓冲定长,不用 Queue+ToArray(每帧都复制一遍数组);
    //   ③ 只保留最近 N 个进程的帧,不让每个开着的程序都堆积帧数据;
    //   ④ ETW 会话用独立名字 + 启动前清理孤儿 + 退出时显式停止。
    //
    // ETW 采集本身在系统内核侧的开销降不了(那是 PresentMon 抓帧的代价),
    // 但**解析和存储**的开销我们能压到接近零。
    //
    // 要临时关掉:设环境变量 HWDASH_DISABLE_PRESENTMON=1
    static bool _enabled = !ReadDisabledFromEnv();

    /// <summary>ETW 会话名。必须独占,不能撞用户的 PresentMon 默认会话。</summary>
    const string SessionName = "hwdash-fps";

    /// <summary>
    /// 停止本进程创建的 ETW 会话(退出时调用)。
    ///
    /// 进程被强杀时这个方法跑不到 —— 那条路靠 PresentMon 的
    /// --stop_existing_session 在下次启动时接管。但正常退出(托盘退出、
    /// 父进程退出)走这里,能把会话收干净,不留空转采集器。
    /// </summary>
    public static void StopSession()
    {
        try
        {
            var psi = new ProcessStartInfo
            {
                FileName = "logman.exe",
                Arguments = $"stop \"{SessionName}\" -ets",
                UseShellExecute = false,
                CreateNoWindow = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
            };
            using var p = Process.Start(psi);
            if (p == null) return;
            p.StandardOutput.ReadToEnd();
            p.StandardError.ReadToEnd();
            p.WaitForExit(5000);
        }
        catch
        {
            // 停不掉也无所谓 —— 下次启动时会清理。
        }
    }

    /// <summary>
    /// 孤儿 ETW 会话清理。
    ///
    /// PresentMon 被强杀(TerminateProcess)时来不及停自己的 ETW 会话,
    /// 会话就变成永久空转的采集器 —— 本机上实际发生过一次,表现为
    /// "每隔一段时间整个系统卡一分多钟"。Job Object 只能保证进程死,
    /// 停不掉内核里的 ETW 会话,必须显式 logman stop。
    /// </summary>
    static void CleanupOrphanSession()
    {
        try
        {
            var psi = new ProcessStartInfo
            {
                FileName = "logman.exe",
                Arguments = $"stop \"{SessionName}\" -ets",
                UseShellExecute = false,
                CreateNoWindow = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
            };
            using var p = Process.Start(psi);
            if (p == null) return;
            var stdout = p.StandardOutput.ReadToEnd();
            p.WaitForExit(5000);

            // logman 找不到会话时返回非 0 且输出里带"没有找到"/"not found"
            if (p.ExitCode == 0)
            {
                Console.Error.WriteLine($"[hwdash-sidecar] Stopped orphan ETW session '{SessionName}'");
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[hwdash-sidecar] ETW session cleanup failed: {ex.Message}");
        }
    }

    /// <summary>从环境变量读取「禁用」开关。默认不禁用。</summary>
    static bool ReadDisabledFromEnv()
    {
        var v = Environment.GetEnvironmentVariable("HWDASH_DISABLE_PRESENTMON");
        return !string.IsNullOrWhiteSpace(v) &&
               (v == "1" || v.Equals("true", StringComparison.OrdinalIgnoreCase) ||
                v.Equals("yes", StringComparison.OrdinalIgnoreCase));
    }

    // user32 前台窗口查询(P/Invoke,Program 类里也有一份 —— static class 不共享,
    // 各自声明各自的,合并进 Program 会把 PresentMon 的文件 IO 类型全拽进去,不值得)。
    [DllImport("user32.dll")]
    static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

    // PresentMon 随安装包放在 sidecar 同目录,只从这个确定位置加载。
    static readonly string[] ExeCandidates =
    {
        Path.Combine(AppContext.BaseDirectory, "PresentMon64.exe"),
    };

    // ─── Job Object:把 PresentMon 子进程绑死在 sidecar 上 ───────────────
    //
    // 血的教训(2026-10-27 实机):测试脚本 kill 了 sidecar,PresentMon 变成孤儿,
    // 它开的全局 ETW 实时会话一直挂着、CSV 也没人读 —— 之后系统每隔一段时间
    // 整体卡一分多钟,装 HWDash 时每点一步卡 1 分钟。杀掉孤儿进程 + 停掉 ETW
    // 会话后才恢复。
    //
    // 而且 HWDash 覆盖安装时必然强杀 sidecar(提权进程杀不动,只能由安装器
    // 结束),不走正常退出 —— 只靠 ProcessExit 事件根本兜不住。所以用
    // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE:job 句柄随 sidecar 进程一起消亡,
    // 内核负责把子进程一并干掉。sidecar 哪怕被 TerminateProcess 强杀,
    // PresentMon 也活不下来。
    const uint JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000;
    const int JobObjectExtendedLimitInformation = 9;

    [StructLayout(LayoutKind.Sequential)]
    struct JOBOBJECT_BASIC_LIMIT_INFORMATION
    {
        public long PerProcessUserTimeLimit;
        public long PerJobUserTimeLimit;
        public uint LimitFlags;
        public UIntPtr MinimumWorkingSetSize;
        public UIntPtr MaximumWorkingSetSize;
        public uint ActiveProcessLimit;
        public UIntPtr Affinity;
        public uint PriorityClass;
        public uint SchedulingClass;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct IO_COUNTERS
    {
        public ulong ReadOperationCount;
        public ulong WriteOperationCount;
        public ulong OtherOperationCount;
        public ulong ReadTransferCount;
        public ulong WriteTransferCount;
        public ulong OtherTransferCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION
    {
        public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation;
        public IO_COUNTERS IoInfo;
        public UIntPtr ProcessMemoryLimit;
        public UIntPtr JobMemoryLimit;
        public UIntPtr PeakProcessMemoryUsed;
        public UIntPtr PeakJobMemoryUsed;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObject(IntPtr lpJobAttributes, string? lpName);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetInformationJobObject(IntPtr hJob, int infoClass,
        ref JOBOBJECT_EXTENDED_LIMIT_INFORMATION lpInfo, uint cbInfoLength);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr hJob, IntPtr hProcess);

    static IntPtr _jobHandle = IntPtr.Zero;

    /// <summary>懒创建 job(sidecar 整个生命周期一个)。失败就退化成普通子进程。</summary>
    static IntPtr EnsureJob()
    {
        if (_jobHandle != IntPtr.Zero) return _jobHandle;

        var job = CreateJobObject(IntPtr.Zero, null);
        if (job == IntPtr.Zero)
        {
            Console.Error.WriteLine($"[hwdash-sidecar] CreateJobObject failed: {Marshal.GetLastWin32Error()}");
            return IntPtr.Zero;
        }

        var info = new JOBOBJECT_EXTENDED_LIMIT_INFORMATION();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, ref info,
                (uint)Marshal.SizeOf<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()))
        {
            Console.Error.WriteLine($"[hwdash-sidecar] SetInformationJobObject failed: {Marshal.GetLastWin32Error()}");
        }

        _jobHandle = job;
        return job;
    }

    static Process? _proc;
    static StreamReader? _stdout;
    static readonly object _lock = new();
    static DateTime _lastRestartAttempt = DateTime.MinValue;
    static string[] _csvColumns = Array.Empty<string>();

    // pid → 该进程最近的帧(定长环形缓冲)。
    static readonly Dictionary<uint, FrameRing> _framesPerPid = new();

    readonly struct FrameRow
    {
        public readonly double MsBetweenPresents;
        public readonly double MsGPUBusy;
        public readonly double MsGPULatency;
        public readonly double MsCPUBusy;

        public FrameRow(double presents, double gpuBusy, double gpuLatency, double cpuBusy)
        {
            MsBetweenPresents = presents;
            MsGPUBusy = gpuBusy;
            MsGPULatency = gpuLatency;
            MsCPUBusy = cpuBusy;
        }
    }

    /// <summary>
    /// 定长环形缓冲:存某个进程最近 N 帧。
    ///
    /// 🔴 为什么不用 Queue&lt;FrameRow&gt;:
    ///   原实现每收一帧就 Enqueue,然后**每次查询都 ToArray() 把整个队列复制一遍**
    ///   —— 每秒几百次数组分配,GC 压力全在这。而帧数据只有一个消费者
    ///   (面板每 500ms 查一次),根本不需要 Queue 的动态扩容。
    /// </summary>
    sealed class FrameRing
    {
        public const int Capacity = 240;      // 240 帧 ≈ 4 秒 @60fps,足够算 1 秒窗口
        private readonly FrameRow[] _buf = new FrameRow[Capacity];
        private int _head;      // 下一个写入位置
        private int _count;

        public int Count => _count;

        /// <summary>最后一次更新的时刻(Ticks),用于淘汰最久没活动的进程。</summary>
        public long LastUpdate;

        public void Push(in FrameRow row)
        {
            _buf[_head] = row;
            _head = (_head + 1) % Capacity;
            if (_count < Capacity) _count++;
        }

        /// <summary>取第 i 个元素(0 = 最新)。</summary>
        public FrameRow Get(int i)
        {
            int idx = _head - 1 - i;
            if (idx < 0) idx += Capacity;
            return _buf[idx];
        }

        public void Clear()
        {
            _head = 0;
            _count = 0;
        }

        /// <summary>裁掉太老的帧(保留约 2 秒)。</summary>
        public void Trim(double windowMs)
        {
            double kept = 0;
            for (int i = 0; i < _count; i++)
            {
                kept += Get(i).MsBetweenPresents;
                if (kept > windowMs)
                {
                    // 最新的 i+1 帧要保留,更早的全丢
                    _count = Math.Min(_count, i + 1);
                    return;
                }
            }
        }
    }

    /// <summary>最多保留多少个进程的帧数据。</summary>
    const int MaxTrackedPids = 8;

    static bool TryFindExe(out string exe)
    {
        foreach (var candidate in ExeCandidates)
        {
            if (File.Exists(candidate)) { exe = candidate; return true; }
        }
        exe = "";
        return false;
    }

    /// <summary>确保 PresentMon 子进程在跑;没跑且能找到 exe 就拉起。限频重启。</summary>
    static void EnsureRunning()
    {
        // 没启用就不起 —— 见 _enabled 的说明。
        if (!_enabled) return;

        if (_proc != null && !_proc.HasExited) return;

        if ((DateTime.UtcNow - _lastRestartAttempt) < TimeSpan.FromSeconds(10)) return;
        _lastRestartAttempt = DateTime.UtcNow;

        if (!TryFindExe(out var exe)) return;

        try
        {
            _framesPerPid.Clear();
            _csvColumns = Array.Empty<string>();

            // 启动前先把可能残留的同名会话停掉。
            // PresentMon 被强杀过就会留下永久空转的 ETW 会话 —— 本机实际发生过,
            // 症状是"系统每隔一段时间整体卡一分多钟"。
            CleanupOrphanSession();

            var psi = new ProcessStartInfo
            {
                FileName = exe,
                // --session_name:独占自己的 ETW 会话名。用默认名 "PresentMon" 的话,
                // 用户自己开着的 PresentMon(或历史孤儿留下的会话)会撞名,启动直接失败。
                // --stop_existing_session:上次被强杀留下的同名会话先停掉再接管,
                // 否则残留会话会一直以 Running 状态在系统里空转采集。
                Arguments = "--output_stdout --no_console_stats --no_track_input " +
                            $"--session_name {SessionName} --stop_existing_session",
                UseShellExecute = false,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                CreateNoWindow = true,
            };
            _proc = Process.Start(psi);
            if (_proc == null) return;

            // 立刻塞进 job:此后 sidecar 无论正常退出还是被强杀,它都跟着死。
            var job = EnsureJob();
            if (job != IntPtr.Zero && !AssignProcessToJobObject(job, _proc.Handle))
            {
                Console.Error.WriteLine($"[hwdash-sidecar] AssignProcessToJobObject failed: {Marshal.GetLastWin32Error()}");
            }

            _stdout = _proc.StandardOutput;
            // 捕获本次进程的错误流,异步读完即丢,不攒成一个等到退出才返回的字符串。
            _ = DrainStandardErrorAsync(_proc.StandardError);

            var reader = new Thread(ReadLoop) { IsBackground = true, Name = "presentmon-csv" };
            reader.Start();
            Console.Error.WriteLine("[hwdash-sidecar] PresentMon started (PID " + _proc.Id + ")");
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[hwdash-sidecar] PresentMon start failed: {ex.Message}");
            _proc = null;
            _stdout = null;
        }
    }

    /// <summary>用定长缓冲排空 stderr,避免日志随子进程运行时长积累。</summary>
    static async Task DrainStandardErrorAsync(StreamReader stderr)
    {
        try
        {
            using (stderr)
            {
                // 不解析文本也不按行读取:即使错误输出没有换行,内存占用仍有界。
                await stderr.BaseStream.CopyToAsync(Stream.Null, 4096).ConfigureAwait(false);
            }
        }
        catch (IOException) { }             // 子进程退出或管道断开
        catch (ObjectDisposedException) { } // 退出清理已关闭流
    }

    /// <summary>
    /// CSV 读取循环:第一行是表头(列序各版本可能不同,按表头建列索引),
    /// 之后每行按索引取值,塞进对应 pid 的队列。队列保留约 2 秒的帧。
    /// </summary>
    static void ReadLoop()
    {
        var stdout = _stdout;
        if (stdout == null) return;

        try
        {
            string? header = stdout.ReadLine();
            if (header != null)
                _csvColumns = header.Split(',');

            int colPid = IndexOf("ProcessID");
            int colPresents = IndexOf("MsBetweenPresents");
            int colGpuBusy = IndexOf("MsGPUBusy");
            int colGpuLatency = IndexOf("MsGPULatency");
            int colCpuBusy = IndexOf("MsCPUBusy");
            // 关键列全缺就别白读了
            if (colPid < 0 || colPresents < 0) return;

            string? line;
            while ((line = stdout.ReadLine()) != null)
            {
                if (line.Length == 0) continue;

                // 🔴 零分配解析:直接在这行字符串上按逗号走一遍,
                //   边走边把数字解析出来 —— 不做 line.Split(',')(会产生 string[]),
                //   也不做 double.TryParse(f[col])(要先切出 string 再解析)。
                //   PresentMon 全局采集时每秒能出几百到几千行,
                //   这里的每次分配都会被 GC 放大成实实在在的 CPU 开销。
                if (!TryParseCsvRow(line, colPid, colPresents, colGpuBusy, colGpuLatency, colCpuBusy,
                                   out var pid, out var presents, out var gpuBusy,
                                   out var gpuLatency, out var cpuBusy))
                {
                    continue;
                }

                lock (_lock)
                {
                    if (!_framesPerPid.TryGetValue(pid, out var ring))
                    {
                        // 进程数上限:只保留最近活跃的少数几个。
                        // 不限制的话,每个开着的窗口都会堆积帧数据,内存和
                        // 遍历成本都白花 —— 而我们只用得到前台那个进程的。
                        if (_framesPerPid.Count >= MaxTrackedPids)
                        {
                            // 淘汰最久没更新的那个
                            uint oldestPid = 0;
                            long oldestStamp = long.MaxValue;
                            foreach (var kv in _framesPerPid)
                            {
                                if (kv.Value.LastUpdate < oldestStamp)
                                {
                                    oldestStamp = kv.Value.LastUpdate;
                                    oldestPid = kv.Key;
                                }
                            }
                            if (oldestPid != 0) _framesPerPid.Remove(oldestPid);
                        }

                        ring = new FrameRing();
                        _framesPerPid[pid] = ring;
                    }

                    ring.Push(new FrameRow(presents, gpuBusy, gpuLatency, cpuBusy));
                    ring.LastUpdate = DateTime.UtcNow.Ticks;
                    // 修剪:保留约 2 秒窗口。1 秒就够算指标,
                    // 取 2 秒是给慢速呈现(桌面 30fps)留余量。
                    ring.Trim(2000);
                }
            }
        }
        catch
        {
            // 流关闭(子进程退出) ⇒ EnsureRunning 下轮查询会重启。
        }
    }

    static int IndexOf(string column)
    {
        for (int i = 0; i < _csvColumns.Length; i++)
            if (string.Equals(_csvColumns[i], column, StringComparison.OrdinalIgnoreCase))
                return i;
        return -1;
    }

    /// <summary>
    /// 零分配的 CSV 行解析。
    ///
    /// 行格式:逗号分隔的数字字段。做法是按列号在原字符串上定位起止位置,
    /// 然后就地解析 —— 全程不产生中间字符串/数组。
    /// </summary>
    static bool TryParseCsvRow(
        string line,
        int colPid, int colPresents, int colGpuBusy, int colGpuLatency, int colCpuBusy,
        out uint pid, out double presents, out double gpuBusy,
        out double gpuLatency, out double cpuBusy)
    {
        pid = 0; presents = 0; gpuBusy = 0; gpuLatency = 0; cpuBusy = 0;

        // 先定位每一列的起止位置(只扫一遍行)。
        // 🔴 槽位必须够用!PresentMon 2.5 的 CSV 有 **26 列**
        //   (Application, ProcessID, ..., MsBetweenPresents, ..., MsCPUBusy,
        //    MsGPUBusy, ...)。之前只开 8 个,后面的列全被截断 ——
        //    关键列(MsBetweenPresents 在第 11 列、MsGPUBusy 在第 22 列)
        //    根本取不到,结果帧指标永远是 0。
        //   这里开 64 个,足够任何版本的 PresentMon。
        const int MaxCols = 64;
        Span<int> starts = stackalloc int[MaxCols];
        Span<int> ends = stackalloc int[MaxCols];
        int col = 0;
        int fieldStart = 0;
        for (int i = 0; i <= line.Length && col < MaxCols; i++)
        {
            if (i == line.Length || line[i] == ',')
            {
                starts[col] = fieldStart;
                ends[col] = i;
                col++;
                fieldStart = i + 1;
                if (i == line.Length) break;
            }
        }
        int fieldCount = col;

        if (colPid >= fieldCount || colPresents >= fieldCount) return false;

        if (!TryParseUInt(line, starts[colPid], ends[colPid], out pid)) return false;
        if (!TryParseDouble(line, starts[colPresents], ends[colPresents], out presents) || presents <= 0) return false;

        if (colGpuBusy >= 0 && colGpuBusy < fieldCount)
            TryParseDouble(line, starts[colGpuBusy], ends[colGpuBusy], out gpuBusy);
        if (colGpuLatency >= 0 && colGpuLatency < fieldCount)
            TryParseDouble(line, starts[colGpuLatency], ends[colGpuLatency], out gpuLatency);
        if (colCpuBusy >= 0 && colCpuBusy < fieldCount)
            TryParseDouble(line, starts[colCpuBusy], ends[colCpuBusy], out cpuBusy);

        return true;
    }

    /// <summary>就地解析一个无符号整数(不产生中间字符串)。</summary>
    static bool TryParseUInt(string s, int start, int end, out uint value)
    {
        value = 0;
        if (end <= start) return false;
        uint acc = 0;
        for (int i = start; i < end; i++)
        {
            char c = s[i];
            if (c < '0' || c > '9') return false;
            acc = acc * 10 + (uint)(c - '0');
        }
        value = acc;
        return true;
    }

    /// <summary>就地解析一个双精度数(不产生中间字符串)。</summary>
    static bool TryParseDouble(string s, int start, int end, out double value)
    {
        value = 0;
        if (end <= start) return false;

        // 快速路径:纯整数(PresentMon 的绝大多数字段都是整数或简单小数)
        int i = start;
        bool neg = false;
        if (s[i] == '-') { neg = true; i++; }
        else if (s[i] == '+') { i++; }

        double acc = 0;
        bool anyDigit = false;
        while (i < end && s[i] >= '0' && s[i] <= '9')
        {
            acc = acc * 10 + (s[i] - '0');
            i++;
            anyDigit = true;
        }
        if (i < end && s[i] == '.')
        {
            i++;
            double scale = 0.1;
            while (i < end && s[i] >= '0' && s[i] <= '9')
            {
                acc += (s[i] - '0') * scale;
                scale *= 0.1;
                i++;
                anyDigit = true;
            }
        }
        if (!anyDigit) return false;
        if (i != end) return false;   // 有其它字符(科学计数法等)→ 交给慢路径

        value = neg ? -acc : acc;
        return true;
    }

    /// <summary>
    /// 找到「负责呈现前台窗口内容」的进程,返回它的帧环形缓冲。
    ///
    /// 🔴 为什么不能直接用 GetForegroundWindow 的 PID(2026-11-05 修复):
    ///
    ///   Chromium/Electron 系应用(Edge、VSCode、所有 webview2 程序)的窗口
    ///   属于**主进程**,但真正在呈现画面的是它的**子渲染进程**。
    ///   实测:前台窗口 PID=21816(DeepSeek Harness 主进程),
    ///   而 PresentMon 报的是 27812 —— 21816 的**子进程**,它有 121 帧。
    ///   按主 PID 匹配 ⇒ 永远匹配不上 ⇒ 帧指标恒为 0。
    ///
    ///   游戏则相反:呈现进程就是主进程本身,所以游戏一直能正常显示。
    ///
    /// 策略:
    ///   ① 先查 fgPid 本身(游戏等传统程序直接命中);
    ///   ② 不中则查 fgPid 的**子孙进程**(Chromium/Electron 命中);
    ///   ③ 只在必要时才枚举进程树(枚举一次约 5ms,不能每次查询都做)。
    /// </summary>
    static FrameRing? FindPresentingRing(uint fgPid)
    {
        // ① 主进程本身
        if (_framesPerPid.TryGetValue(fgPid, out var direct) && direct.Count >= 2)
            return direct;

        // ② 子孙进程
        var descendants = Program.GetDescendantPids(fgPid);
        FrameRing? best = null;
        int bestFrames = 0;
        foreach (var pid2 in descendants)
        {
            if (!_framesPerPid.TryGetValue(pid2, out var ring)) continue;
            if (ring.Count <= bestFrames) continue;
            best = ring;
            bestFrames = ring.Count;
        }
        return best;
    }

    /// <summary>
    /// 查询指标。metric ∈ { fps, frametime, gpubusy, gpulatency, cpubusy }。
    /// 取当前前台窗口进程,在它的帧队列上按窗口尾部约 1 秒的帧算指标。
    /// </summary>
    static string Query(string metric)
    {
        // 没开启就一律返回 0 —— 连 EnsureRunning 都不调用,PresentMon 根本不会起。
        if (!_enabled) return "0";

        EnsureRunning();
        if (_proc == null || _proc.HasExited) return "0";

        var hwnd = GetForegroundWindow();
        if (hwnd == IntPtr.Zero) return "0";
        GetWindowThreadProcessId(hwnd, out var fgPid);
        if (fgPid == 0) return "0";

        lock (_lock)
        {
            // 🔴 匹配呈现进程(主进程或它的子孙),见 FindPresentingRing 的说明。
            var ring = FindPresentingRing(fgPid);
            if (ring == null || ring.Count < 2)
                return "0";

            // 🔴 直接在环形缓冲上遍历,不再 ToArray()。
            //   原实现每次查询都把整个队列复制成数组 —— 每秒 2 次 × 5 个指标
            //   = 每秒 10 次数组分配,纯浪费。
            //
            //   取最新的帧往回走,累计约 1 秒(至少 2 帧)。
            int frameCount = 0;
            double acc = 0.0;
            for (int i = 0; i < ring.Count; i++)
            {
                frameCount++;
                acc += ring.Get(i).MsBetweenPresents;
                if (acc >= 1000) break;
            }
            if (frameCount < 2) return "0";

            double value;
            switch (metric)
            {
                case "fps":
                    // FPS = 窗口内帧数 / 窗口时长
                    value = frameCount * 1000.0 / acc;
                    break;
                case "frametime":
                    value = ring.Get(0).MsBetweenPresents;
                    break;
                case "gpubusy":
                    value = AverageOver(ring, frameCount, fr => fr.MsGPUBusy);
                    break;
                case "gpulatency":
                    value = AverageOver(ring, frameCount, fr => fr.MsGPULatency);
                    break;
                case "cpubusy":
                    value = AverageOver(ring, frameCount, fr => fr.MsCPUBusy);
                    break;
                default:
                    return "0";
            }

            if (value <= 0 || value > 100000) return "0";
            return value.ToString("F1", CultureInfo.InvariantCulture);
        }
    }

    public static string GetFps() => Query("fps");
    public static string GetMetric(string metric) => Query(metric);

    /// <summary>在环形缓冲的前 frameCount 帧上求平均值(不分配中间集合)。</summary>
    static double AverageOver(FrameRing ring, int frameCount, Func<FrameRow, double> selector)
    {
        double sum = 0;
        for (int i = 0; i < frameCount; i++)
        {
            sum += selector(ring.Get(i));
        }
        return sum / frameCount;
    }
}
