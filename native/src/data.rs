//! 数据契约实现（B 线）：sidecar 启动/守护/退出清理、HTTP 轮询（单飞+退避）、天气。
//! 签名冻结（见 docs/migration/contracts.md）。
//!
//! 移植来源：src-tauri/src/lib.rs §sidecar 管理 / HTTP 客户端 / 天气命令，
//! 行为对照 docs/migration/analysis-rust.md §1、§2.1 与 analysis-sidecar.md §1-3、§5。
//! 与旧版的差异（均为计划要求或明确改进，逐处有注释）：
//! - 守护线程检查停机标记，退出时不会把 sidecar 重新拉起（修旧版竞态）；
//! - HTTP 检查状态码，非 2xx 报错（旧版不查）；
//! - 天气失败由轮询层回退旧缓存并标 stale（旧版直接报错）；
//! - 主进程诊断日志落 exe 同目录 hwdash-sidecar.err.log（旧版只 eprintln，
//!   release 无控制台等于无日志），与 sidecar stderr 转存共用同一文件与 2MiB 上限。

use crate::contract::{
    now_ms, AppMsg, HardwareSnapshot, Weather, WM_APP_HARDWARE, WM_APP_SIDECAR, WM_APP_WEATHER,
};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const SIDECAR_BASE: &str = "http://localhost:7453";

/// ETW 会话名（必须与 sidecar 内常量一致，见 analysis-sidecar §4）。
const SIDECAR_ETW_SESSION: &str = "hwdash-fps";
/// 单次启动等 READY 的上限（旧版 SIDECAR_READY_TIMEOUT）。
const SIDECAR_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// 启动总尝试次数（含首次，旧版 SIDECAR_MAX_ATTEMPTS）。
const SIDECAR_MAX_ATTEMPTS: u32 = 3;
/// 两次尝试间隔：留给上一个 sidecar 退出、http.sys 释放 URL 前缀注册（旧版 1.5s）。
const SIDECAR_RETRY_DELAY: Duration = Duration::from_millis(1500);
/// 守护线程存活轮询间隔（旧版 2s）。
const WATCHDOG_POLL: Duration = Duration::from_secs(2);
/// 硬件轮询节奏。
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// 天气刷新间隔（fetch_weather 内部另有 60s 缓存，见下）。
const WEATHER_INTERVAL: Duration = Duration::from_secs(10 * 60);
const WEATHER_TTL: Duration = Duration::from_secs(60);
/// 日志文件上限：超过 2MiB 清空重写，不轮转（旧版 MAX_LOG_BYTES）。
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// 旧版 Rust 侧 sidecar stderr 转存日志名（analysis-rust §1.8）。
const SIDECAR_ERR_LOG: &str = "hwdash-sidecar.err.log";

// ---------------------------------------------------------------------------
// 日志：exe 同目录 hwdash-sidecar.err.log（不写 AppData，项目铁律）
// ---------------------------------------------------------------------------

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
}

fn sidecar_err_log_path() -> Option<PathBuf> {
    exe_dir().map(|d| d.join(SIDECAR_ERR_LOG))
}

/// 写一条主进程诊断日志。旧版只 eprintln!（release 无控制台、实际看不到）；
/// 原生版同时落盘到 sidecar stderr 转存文件，超 2MiB 先清空。
/// 落盘失败只退回 eprintln，绝不影响主流程。
fn log_line(msg: &str) {
    eprintln!("{msg}");
    let Some(path) = sidecar_err_log_path() else {
        return;
    };
    if std::fs::metadata(&path)
        .map(|m| m.len() > MAX_LOG_BYTES)
        .unwrap_or(false)
    {
        let _ = std::fs::write(&path, b"");
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// 慢请求阈值（旧版 SLOW_REQUEST_MS=500ms），用于定位 freeze。
fn log_request_duration(label: &str, started: Instant) {
    let ms = started.elapsed().as_millis();
    if ms >= 500 {
        log_line(&format!("[HWDash] SLOW {ms}ms: {label}"));
    }
}

// ---------------------------------------------------------------------------
// 后台线程 → 窗口线程消息（PostMessageW + Box<AppMsg>，窗口线程负责回收）
// ---------------------------------------------------------------------------

/// 把 AppMsg 以 Box 指针经 PostMessageW 发到 hwnd。
/// 发送失败（窗口已销毁等）时回收 Box 防泄漏；非 Windows / hwnd=0 时直接丢弃。
fn post_msg(hwnd: isize, msg: u32, payload: AppMsg) {
    #[cfg(windows)]
    {
        if hwnd == 0 {
            return;
        }
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
        let ptr = Box::into_raw(Box::new(payload));
        // SAFETY: ptr 是刚 Box::into_raw 的有效指针；发送成功后所有权归窗口线程
        // （其在 WM_APP_* 处理中 Box::from_raw 回收）；失败则下方立即回收。
        let result = unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut core::ffi::c_void)),
                msg,
                WPARAM(0),
                LPARAM(ptr as isize),
            )
        };
        if result.is_err() {
            // SAFETY: 发送失败，消息未入队，ptr 仍归本线程所有。
            drop(unsafe { Box::from_raw(ptr) });
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, msg, payload);
    }
}

// ---------------------------------------------------------------------------
// sidecar 查找（旧版三级路径，analysis-rust §1.1）
// ---------------------------------------------------------------------------

pub fn find_sidecar_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;

    // 1. exe 同目录（安装版走这条）
    let p = dir.join("hwdash-sidecar.exe");
    if p.exists() {
        return Some(p);
    }

    // 2. exe 同目录下的 binaries 子目录
    let p = dir.join("binaries").join("hwdash-sidecar.exe");
    if p.exists() {
        return Some(p);
    }

    // 3. 开发模式：从 exe 路径向上退 7 级父目录（与旧版硬编码层级一致，
    //    对目录层级敏感，保留仅为开发对照）。
    let p = exe
        .parent()?
        .parent()?
        .parent()?
        .parent()?
        .parent()?
        .parent()?
        .parent()?
        .join("hwmon-sidecar")
        .join("bin")
        .join("Release")
        .join("net8.0")
        .join("hwdash-sidecar.exe");
    if p.exists() {
        return Some(p);
    }

    None
}

// ---------------------------------------------------------------------------
// sidecar 进程管理：start 后台守护重启，shutdown 走完整清理（先停 ETW 再杀进程）
// ---------------------------------------------------------------------------

/// 守护线程与 SidecarManager 共享的状态。
/// child 放共享区：shutdown 能在 READY 等待期间就强杀子进程，不必等满 10s 超时。
struct SidecarShared {
    /// 停机标记：守护线程每一步都查（修旧版退出竞态：kill 后守护把 sidecar 拉回来）。
    stop: AtomicBool,
    /// READY 后为 true，死亡/启动失败/shutdown 后为 false。
    running: AtomicBool,
    /// 状态变化通知目标窗口（0 = 未设置）。
    notify_hwnd: AtomicIsize,
    child: Mutex<Option<Child>>,
}

impl SidecarShared {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
            notify_hwnd: AtomicIsize::new(0),
            child: Mutex::new(None),
        }
    }

    fn lock_child(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 更新运行状态；变化时通知窗口线程（若已设置 hwnd）。
    fn set_running(&self, running: bool) {
        if self.running.swap(running, Ordering::SeqCst) != running {
            let hwnd = self.notify_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                post_msg(hwnd, WM_APP_SIDECAR, AppMsg::SidecarRunning(running));
            }
        }
    }

    /// 取出并强杀当前子进程（无子进程则无操作）。锁外 kill/wait，避免堵守护线程。
    fn kill_child(&self) {
        self.kill_child_inner(true);
    }

    /// READY 失败清理专用：不打 Stopping 日志（旧版失败路径同样不打，避免误读为退出清理）。
    fn kill_child_quiet(&self) {
        self.kill_child_inner(false);
    }

    fn kill_child_inner(&self, log: bool) {
        let child = self.lock_child().take();
        if let Some(mut child) = child {
            if log {
                log_line(&format!("[HWDash] Stopping sidecar (PID: {})", child.id()));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// 可中断睡眠：停机标记置位后尽快返回 true。
    fn sleep_interruptible(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
        }
    }
}

pub struct SidecarManager {
    shared: Arc<SidecarShared>,
    guardian: Option<std::thread::JoinHandle<()>>,
}

impl SidecarManager {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(SidecarShared::new()),
            guardian: None,
        }
    }

    /// 设置状态变化通知窗口。设置后立即上报一次当前状态，
    /// 避免 start 已先于 set_notify_hwnd 时窗口错过初始 true。
    pub fn set_notify_hwnd(&mut self, hwnd: isize) {
        self.shared.notify_hwnd.store(hwnd, Ordering::SeqCst);
        if hwnd != 0 {
            let running = self.shared.running.load(Ordering::SeqCst);
            post_msg(hwnd, WM_APP_SIDECAR, AppMsg::SidecarRunning(running));
        }
    }

    /// 后台启动并守护 sidecar（不阻塞调用方；最坏启动耗时约 33s，见 analysis-rust §1.4）。
    /// 重复 start 无操作；shutdown 后可再次 start。
    pub fn start(&mut self) {
        if self.guardian.is_some() {
            return;
        }
        self.shared.stop.store(false, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        self.guardian = Some(std::thread::spawn(move || guardian_loop(&shared)));
    }

    /// 完整清理，顺序与旧版 kill_sidecar 一致并加停机标记：
    /// 置停机 → logman 停 ETW 会话 → 强杀 sidecar → join 守护线程。
    /// 幂等；从未 start 也会做 ETW 兜底清理（与旧版一致）。
    pub fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // 🔴 先停 ETW 再杀进程：child.kill() 是 TerminateProcess 强杀，
        // sidecar 的 ProcessExit 钩子来不及跑，ETW 会话会变孤儿内核采集器。
        stop_etw_session();
        self.shared.kill_child();
        if let Some(handle) = self.guardian.take() {
            let _ = handle.join();
        }
        self.shared.set_running(false);
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }
}

impl Default for SidecarManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SidecarManager {
    fn drop(&mut self) {
        // 忘调 shutdown 就析构时也走完整清理，避免守护线程脱管继续拉起 sidecar。
        // 从未 start（或已 shutdown）则什么都不做：尤其不能无条件 logman 停 ETW，
        // 否则单实例判定失败的第二实例析构时会误杀正式实例的 hwdash-fps 会话。
        if self.guardian.is_some() {
            self.shutdown();
        }
    }
}

/// 守护重启退避表（旧版 watchdog：连续失败 0→0s、1→2s、2→4s、3→8s、≥4→30s）。
fn sidecar_backoff(consecutive_failures: u32) -> Duration {
    Duration::from_secs(match consecutive_failures {
        0 => 0,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => 30,
    })
}

/// 守护线程主循环：统一负责首次启动与死亡重启（旧版是 setup 启动线程 + watchdog
/// 两条线靠 SIDECAR_STARTING 标记防并发；原生版合并为一条线，天然无并发启动）。
fn guardian_loop(shared: &SidecarShared) {
    let mut consecutive_failures = 0u32;
    let mut first_start = true;

    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        // 重启退避（首次启动与首次死亡重启均为 0s，与旧版一致）。
        if shared.sleep_interruptible(sidecar_backoff(consecutive_failures)) {
            break;
        }

        match ensure_sidecar(shared) {
            Ok(pid) => {
                if first_start {
                    log_line(&format!("[HWDash] Sidecar ready (PID: {pid})"));
                } else {
                    log_line("[HWDash] sidecar restarted successfully");
                }
                first_start = false;
                consecutive_failures = 0;
                shared.set_running(true);

                // 运行期每 2s 轮询存活（只看进程，不做 HTTP 健康检查，与旧版一致：
                // sidecar 假死——进程在、接口不回——不会被重启，靠轮询状态灯暴露）。
                match monitor_until_exit(shared) {
                    MonitorOutcome::Stopped => break,
                    MonitorOutcome::Exited(desc) => {
                        shared.set_running(false);
                        log_line(&format!("[HWDash] sidecar exited ({desc}), restarting…"));
                        // consecutive_failures 保持 0：首次死亡立即重启（旧版退避表 0 次→0s）。
                        // 若 sidecar 每次 READY 后立刻再死，旧版同样是 ~2s 一轮重启、不升级退避。
                    }
                }
            }
            Err(e) => {
                if shared.stop.load(Ordering::SeqCst) {
                    break;
                }
                shared.set_running(false);
                consecutive_failures = consecutive_failures.saturating_add(1);
                // 旧版日志 attempt 数字是计数+1（与实际轮次差一），原生版按实际失败轮次打。
                log_line(&format!(
                    "[HWDash] sidecar restart failed (attempt {consecutive_failures}): {e}"
                ));
                // 旧版 watchdog 失败后先睡 2s 轮询间隔、再睡退避表；此处等价保留。
                if shared.sleep_interruptible(WATCHDOG_POLL) {
                    break;
                }
            }
        }
    }
    shared.set_running(false);
}

enum MonitorOutcome {
    Stopped,
    Exited(String),
}

/// 每 2s try_wait 探测子进程，直到退出或停机。
fn monitor_until_exit(shared: &SidecarShared) -> MonitorOutcome {
    loop {
        if shared.sleep_interruptible(WATCHDOG_POLL) {
            return MonitorOutcome::Stopped;
        }
        let outcome = {
            let mut guard = shared.lock_child();
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(None) => None, // 还活着
                    Ok(Some(exit)) => {
                        let code = exit.code().unwrap_or(-1);
                        // try_wait 已回收僵尸，句柄可直接丢弃。
                        let _ = guard.take();
                        Some(format!("code {code}"))
                    }
                    Err(_) => {
                        // 句柄异常按未知处理并重启；旧版只 take 丢弃句柄不杀进程
                        // （Child drop 不终止子进程，可能留孤儿），原生版强杀回收。
                        if let Some(mut child) = guard.take() {
                            let _ = child.kill();
                            let _ = child.wait();
                        }
                        Some("unknown".to_string())
                    }
                },
                // 句柄被 shutdown 取走或从未起来：停机则退出，否则按未知重启。
                None => Some("unknown".to_string()),
            }
        };
        if let Some(desc) = outcome {
            if shared.stop.load(Ordering::SeqCst) {
                return MonitorOutcome::Stopped;
            }
            return MonitorOutcome::Exited(desc);
        }
    }
}

/// 启动 sidecar 并确认 READY，失败重试 3 次、间隔 1.5s（旧版 ensure_sidecar_inner）。
fn ensure_sidecar(shared: &SidecarShared) -> Result<u32, String> {
    let exe = find_sidecar_exe().ok_or_else(|| {
        "Sidecar executable not found. Build hwmon-sidecar first with: cd hwmon-sidecar && dotnet publish -c Release -o ../src-tauri/binaries/"
            .to_string()
    })?;

    let mut last_err = String::new();
    for attempt in 1..=SIDECAR_MAX_ATTEMPTS {
        if shared.stop.load(Ordering::SeqCst) {
            return Err("sidecar start aborted: shutting down".to_string());
        }
        match spawn_sidecar_once(shared, &exe, attempt) {
            Ok(pid) => {
                if shared.stop.load(Ordering::SeqCst) {
                    shared.kill_child();
                    return Err("sidecar start aborted: shutting down".to_string());
                }
                return Ok(pid);
            }
            Err(e) => {
                log_line(&format!(
                    "[HWDash] Sidecar start attempt {attempt}/{SIDECAR_MAX_ATTEMPTS} failed: {e}"
                ));
                last_err = e;
                if attempt < SIDECAR_MAX_ATTEMPTS && shared.sleep_interruptible(SIDECAR_RETRY_DELAY)
                {
                    return Err("sidecar start aborted: shutting down".to_string());
                }
            }
        }
    }

    Err(format!(
        "sidecar failed to start after {SIDECAR_MAX_ATTEMPTS} attempts: {last_err}"
    ))
}

/// 单次启动尝试：拉起进程 → 后台线程转存 stderr / 读 stdout 等 READY 整行（10s 超时）。
fn spawn_sidecar_once(shared: &SidecarShared, exe: &Path, attempt: u32) -> Result<u32, String> {
    log_line(&format!(
        "[HWDash] Starting sidecar (attempt {attempt}): {}",
        exe.display()
    ));

    let mut cmd = Command::new(exe);
    cmd
        // 把本进程 PID 传给 sidecar：它据此盯住本进程，父进程消失时自行退出防孤儿。
        .arg(format!("--parent-pid={}", std::process::id()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // stderr 转存日志文件（见 spawn_stderr_logger），不丢弃。
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn sidecar: {e}"))?;
    let pid = child.id();

    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("sidecar stdout pipe unavailable".to_string());
        }
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("sidecar stderr pipe unavailable".to_string());
        }
    };

    // 子进程句柄立即入共享区：shutdown 可在 READY 等待期间强杀它。
    {
        let old = shared.lock_child().replace(child);
        if let Some(mut old) = old {
            // 守护线程是唯一启动者，正常不会有旧句柄；有则强杀防双开抢端口。
            let _ = old.kill();
            let _ = old.wait();
        }
    }
    if shared.stop.load(Ordering::SeqCst) {
        shared.kill_child();
        return Err("sidecar start aborted: shutting down".to_string());
    }

    spawn_stderr_logger(stderr);

    // 后台线程持续读 stdout：读到整行 READY 发信号；必须读到进程结束，
    // 否则管道写满/EPIPE 会把 sidecar 卡死（旧版同理）。
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stdout);
        let mut ready = false;
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if !ready && l.trim() == "READY" {
                        ready = true;
                        let _ = tx.send(true);
                    }
                }
                Err(_) => break,
            }
        }
        if !ready {
            let _ = tx.send(false);
        }
    });

    match rx.recv_timeout(SIDECAR_READY_TIMEOUT) {
        Ok(true) => Ok(pid),
        Ok(false) | Err(_) => {
            if shared.stop.load(Ordering::SeqCst) {
                shared.kill_child();
                return Err("sidecar start aborted: shutting down".to_string());
            }
            // 提前退出（端口被占等）或超时：两种情况都杀掉重来（旧版行为）。
            let status = {
                let mut guard = shared.lock_child();
                guard.as_mut().and_then(|c| c.try_wait().ok().flatten())
            };
            shared.kill_child_quiet();
            Err(match status {
                Some(s) => format!(
                    "sidecar exited early ({s}), port may still be held by a previous instance"
                ),
                None => {
                    format!("sidecar did not report READY within {SIDECAR_READY_TIMEOUT:?}")
                }
            })
        }
    }
}

/// sidecar stderr 逐行转存 exe 同目录 hwdash-sidecar.err.log（原文、无时间戳、每行 flush）。
/// 超 2MiB 在写下一行前清空重写。必须读到进程结束，防管道写满卡死 sidecar。
fn spawn_stderr_logger(stderr: std::process::ChildStderr) {
    std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stderr);
        let path = sidecar_err_log_path();
        let mut out = path.as_ref().and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });
        for line in reader.lines().map_while(Result::ok) {
            let Some(file) = out.as_mut() else {
                // 落不了盘（拿不到 exe 路径/打开失败）就打本进程 stderr，总比全丢好。
                eprintln!("[sidecar] {line}");
                continue;
            };
            // 超限截断重开。检查放在写入前，当前行直接写进新文件、不丢数据。
            if let Some(p) = &path {
                if std::fs::metadata(p)
                    .map(|m| m.len() > MAX_LOG_BYTES)
                    .unwrap_or(false)
                {
                    drop(out.take());
                    let _ = std::fs::write(p, b"");
                    out = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                        .ok();
                    if out.is_none() {
                        // 旧版此处 return 丢弃后续全部 stderr；原生版退回 eprintln 继续读。
                        eprintln!("[sidecar] {line}");
                        continue;
                    }
                    let file = out.as_mut().expect("checked above");
                    let _ = writeln!(file, "{line}");
                    let _ = file.flush();
                    continue;
                }
            }
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    });
}

/// 停止 sidecar 创建的 ETW 会话（logman.exe stop hwdash-fps -ets）。
/// 幂等：会话不存在时 logman 非零退出，静默忽略。非 Windows 无此会话，直接跳过
/// （旧版在非 Windows 也会试跑 logman.exe 并报错，原生版不做无意义调用）。
fn stop_etw_session() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let result = Command::new("logman.exe")
            .args(["stop", SIDECAR_ETW_SESSION, "-ets"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // 旧版未设此标志（可能闪控制台）；原生版加 CREATE_NO_WINDOW 防闪窗。
            .creation_flags(0x0800_0000)
            .status();
        match result {
            Ok(status) if status.success() => {
                log_line(&format!(
                    "[HWDash] Stopped ETW session '{SIDECAR_ETW_SESSION}'"
                ));
            }
            Ok(_) => {} // 会话不存在是正常情况（PresentMon 没起来过）
            Err(e) => log_line(&format!("[HWDash] ETW session cleanup failed: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP（ureq 3 + native-tls/Schannel；三个 Agent 分开，超时不可共用，见 analysis-rust §1.9）
// ---------------------------------------------------------------------------

fn hardware_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(3)))
                .timeout_connect(Some(Duration::from_millis(500)))
                .max_idle_connections_per_host(2)
                // 本地 sidecar 必须直连：不走环境变量代理（ureq 默认读 env 代理，
                // HTTP_PROXY 误配会把 localhost 请求送去代理而全灭）。
                .proxy(None)
                // 状态码自己查（见 http_get_text），不用 ureq 的 StatusCode 错误。
                .http_status_as_error(false)
                .build(),
        )
    })
}

fn hdd_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                // 机械盘冷读 SMART 可能远超 3s，独立 20s 超时（旧版同理）。
                .timeout_global(Some(Duration::from_secs(20)))
                .timeout_connect(Some(Duration::from_millis(500)))
                .max_idle_connections_per_host(2)
                .proxy(None)
                .http_status_as_error(false)
                .build(),
        )
    })
}

fn weather_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(10)))
                .user_agent(concat!(
                    "HWDash/",
                    env!("CARGO_PKG_VERSION"),
                    " (https://github.com/0xSynt4x/HWDash)"
                ))
                .http_status_as_error(false)
                .build(),
        )
    })
}

/// GET 并读回文本。非 2xx 报错（旧版不查状态码，4xx/5xx 的合法 JSON 也当数据；
/// 原生版补查，见计划）。错误串只含状态码/底层错误，由调用方按旧版文案包装。
fn http_get_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status} for {url}"));
    }
    resp.body_mut().read_to_string().map_err(|e| e.to_string())
}

/// 解析 /api/hardware 响应：保持 sidecar 键序（serde_json preserve_order 已开，
/// 传感器映射依赖顺序），值统一转字符串。
///
/// 旧版用 HashMap<String,String> 解析：任一值非字符串（数字/bool/null）整份报错，
/// 且键序丢失。原生版容错：数字/bool 转字符串、嵌套对象/数组转紧凑 JSON、
/// null 跳过该键（等同动态键缺席，显示层走缺失回退，比空串更不易误读为真实 0）。
pub fn parse_hardware_json(body: &str) -> Result<HardwareSnapshot, String> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "hardware response is not a JSON object".to_string())?;
    let mut values = Vec::with_capacity(object.len());
    for (key, v) in object {
        let text = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Null => continue,
            other => other.to_string(),
        };
        values.push((key.clone(), text));
    }
    Ok(HardwareSnapshot {
        values,
        fetched_at_ms: now_ms(),
    })
}

pub fn fetch_hardware() -> Result<HardwareSnapshot, String> {
    let started = Instant::now();
    let url = format!("{SIDECAR_BASE}/api/hardware");
    // 连接失败立即报错不重试：轮询层按退避节奏自然再试（旧版同理，防面板 freeze）。
    let body = http_get_text(hardware_agent(), &url).map_err(|e| {
        log_request_duration("get_hardware_data (error)", started);
        format!("Hardware monitor not available. Is the sidecar running? ({e})")
    })?;
    let snapshot = parse_hardware_json(&body).map_err(|e| format!("Sidecar JSON error: {e}"))?;
    log_request_duration("get_hardware_data", started);
    Ok(snapshot)
}

pub fn fetch_hdd_refresh() -> Result<HardwareSnapshot, String> {
    let started = Instant::now();
    let url = format!("{SIDECAR_BASE}/api/hdd-refresh");
    let body =
        http_get_text(hdd_agent(), &url).map_err(|e| format!("HDD refresh request failed: {e}"))?;
    let snapshot =
        parse_hardware_json(&body).map_err(|e| format!("HDD refresh JSON error: {e}"))?;
    // 手动刷盘必然是慢操作，每次记一笔便于日后追查（旧版同理）。
    log_request_duration("refresh_hdds", started);
    Ok(snapshot)
}

pub fn check_health() -> Result<(), String> {
    let url = format!("{SIDECAR_BASE}/health");
    // 旧版只要请求成功（不看状态码/body）就算 Connected；原生版查状态码。
    http_get_text(hardware_agent(), &url)
        .map(|_| ())
        .map_err(|e| format!("Sidecar not reachable: {e}"))
}

// ---------------------------------------------------------------------------
// 天气（腾讯 wis.qq.com，旧版 get_weather；60s 缓存、degree 为空报错）
// ---------------------------------------------------------------------------

/// 腾讯天气 weather_code -> 图标（旧版映射表原样）。
pub fn weather_icon(code: &str) -> &'static str {
    match code {
        "00" => "☀",                                                  // 晴
        "01" => "⛅",                                                 // 多云
        "02" => "☁",                                                  // 阴
        "03" | "21" | "22" | "23" | "24" | "25" => "🌦",               // 阵雨 / 小到中雨…
        "04" | "05" => "⛈",                                           // 雷阵雨（伴冰雹）
        "06" => "🌨",                                                  // 雨夹雪
        "07" | "08" | "09" | "10" | "11" | "12" => "🌧",               // 小雨 ~ 特大暴雨
        "13" | "14" | "15" | "16" | "17" | "26" | "27" | "28" => "❄", // 阵雪 ~ 大到暴雪
        "18" | "53" => "🌫",                                           // 雾 / 霾
        "19" => "🌧",                                                  // 冻雨
        "20" | "29" | "30" | "31" => "🌪",                             // 沙尘暴 / 浮尘 / 扬沙
        _ => "☁",
    }
}

/// 手写 percent-encode（不加依赖）：RFC 3986 unreserved 原样，其余 UTF-8 字节 %XX。
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

struct WeatherEntry {
    key: (String, String),
    fetched_at: Instant,
    value: Weather,
}

/// 60s 内存缓存，只存一份（新城市覆盖旧，与旧版一致）。
static WEATHER_CACHE: Mutex<Option<WeatherEntry>> = Mutex::new(None);

fn parse_weather_json(body: &str, province: &str, city: &str) -> Result<Weather, String> {
    let json: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let observe = &json["data"]["observe"];
    // 旧版只认字符串 degree；原生版兼容数字型（接口若改型不至于整块失效）。
    let degree = match &observe["degree"] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    let code = observe["weather_code"].as_str().unwrap_or("");
    if degree.is_empty() {
        return Err(format!(
            "Weather source returned empty data for {province}/{city}"
        ));
    }
    Ok(Weather {
        icon: weather_icon(code).to_string(),
        degree_c: degree,
        province: province.to_string(),
        city: city.to_string(),
        fetched_at_ms: now_ms(),
        stale: false,
    })
}

pub fn fetch_weather(province: &str, city: &str) -> Result<Weather, String> {
    let cache_key = (province.to_string(), city.to_string());
    if let Ok(guard) = WEATHER_CACHE.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.key == cache_key && entry.fetched_at.elapsed() < WEATHER_TTL {
                return Ok(entry.value.clone());
            }
        }
    }

    // 腾讯天气：国内可直连、免 key。必须同时给 province + city 才有数据。
    // 旧版靠 reqwest query() 编码；原生版手写 percent-encode。
    let url = format!(
        "https://wis.qq.com/weather/common?source=pc&weather_type=observe&province={}&city={}",
        percent_encode(province),
        percent_encode(city)
    );
    let body = http_get_text(weather_agent(), &url)?;
    let weather = parse_weather_json(&body, province, city)?;

    if let Ok(mut guard) = WEATHER_CACHE.lock() {
        *guard = Some(WeatherEntry {
            key: cache_key,
            fetched_at: Instant::now(),
            value: weather.clone(),
        });
    }
    Ok(weather)
}

// ---------------------------------------------------------------------------
// 轮询线程：500ms 单飞硬件请求 + 失败指数退避 + HDD 优先 + 天气 10 分钟
// ---------------------------------------------------------------------------

/// 轮询控制（窗口线程写，轮询线程读）。
pub struct PollControl {
    pub paused: AtomicBool,
    pub stop: AtomicBool,
    pub hdd_request: AtomicBool,
    pub weather_target: Mutex<Option<(String, String)>>,
}

impl PollControl {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            hdd_request: AtomicBool::new(false),
            weather_target: Mutex::new(None),
        }
    }

    /// 暂停/恢复轮询。恢复后轮询线程在 ≤50ms 内立即请求一次（50ms 检查间隔）。
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    /// 请求一次硬盘手动刷新（双击硬盘卡片）；轮询线程优先于常规轮询执行。
    pub fn request_hdd(&self) {
        self.hdd_request.store(true, Ordering::SeqCst);
    }

    /// 设置天气省/市；目标变化时轮询线程立即请求，之后每 10 分钟一次。
    /// 两者任一为空则不请求天气（与设置契约一致）。
    pub fn set_weather_target(&self, province: &str, city: &str) {
        if let Ok(mut guard) = self.weather_target.lock() {
            *guard = Some((province.to_string(), city.to_string()));
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Default for PollControl {
    fn default() -> Self {
        Self::new()
    }
}

/// 硬件轮询失败退避：连续失败 1→1s、2→2s、3→4s、…、上限 30s。
fn poll_failure_backoff(consecutive_failures: u32) -> Duration {
    if consecutive_failures == 0 {
        return POLL_INTERVAL;
    }
    let secs = 1u64
        .checked_shl(consecutive_failures - 1)
        .unwrap_or(u64::MAX)
        .min(30);
    Duration::from_secs(secs)
}

/// 启动轮询线程：500ms 单飞请求 /api/hardware，失败指数退避；
/// 结果以 Box<AppMsg> 经 PostMessageW(WM_APP_*) 发到 hwnd（isize 形式的 HWND）。
/// paused 时不请求；恢复可见时由 set_paused(false) 立即唤醒请求一次。
/// 天气按 weather_target 每 10 分钟请求一次，目标变化立即请求。
///
/// 单线程串行执行三类请求（天然单飞）；优先级：HDD 刷新 > 硬件 > 天气。
/// HDD 结果经 WM_APP_HARDWARE 通道发 AppMsg::HddRefresh（契约只定义了
/// HARDWARE/WEATHER/SIDECAR 三个消息号，窗口线程按变体区分）。
pub fn spawn_poller(hwnd: isize, control: Arc<PollControl>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || poller_loop(hwnd, &control))
}

fn poller_loop(hwnd: isize, control: &PollControl) {
    let mut consecutive_failures = 0u32;
    let mut next_hardware_due = Instant::now(); // 启动立即请求一次
    let mut was_paused = false;
    // 天气状态：上次尝试的目标/时刻/成功值（失败回退 stale 用）。
    let mut weather_attempted_target: Option<(String, String)> = None;
    let mut weather_attempted_at: Option<Instant> = None;
    let mut last_weather: Option<Weather> = None;

    loop {
        if control.stop.load(Ordering::SeqCst) {
            break;
        }

        // 暂停（锁屏/全部窗口隐藏）：不发任何请求，50ms 检查恢复与停机。
        // HDD 请求标记保留，恢复后优先执行；天气目标变化也在恢复后立即生效。
        if control.paused.load(Ordering::SeqCst) {
            was_paused = true;
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if was_paused {
            // 恢复可见：立即请求一次，不等原节奏/退避。
            was_paused = false;
            next_hardware_due = Instant::now();
        }

        // 1) HDD 手动刷新优先。
        if control.hdd_request.swap(false, Ordering::SeqCst) {
            let result = fetch_hdd_refresh();
            if result.is_ok() {
                // 返回的是全量快照：等同一次成功轮询，重置退避。
                consecutive_failures = 0;
            }
            post_msg(hwnd, WM_APP_HARDWARE, AppMsg::HddRefresh(result));
            // 无论成败，常规轮询至少等一个节奏，避免紧跟一次重复请求。
            next_hardware_due = Instant::now() + POLL_INTERVAL;
            continue;
        }

        // 2) 硬件轮询到期。
        if Instant::now() >= next_hardware_due {
            let started = Instant::now();
            let result = fetch_hardware();
            match &result {
                Ok(_) => {
                    consecutive_failures = 0;
                    // 按请求开始时刻计节奏：响应慢于 500ms 时下一拍紧跟，
                    // 但开始间隔仍 ≥500ms，不会打爆 sidecar。
                    next_hardware_due = started + POLL_INTERVAL;
                }
                Err(_) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    next_hardware_due = Instant::now() + poll_failure_backoff(consecutive_failures);
                }
            }
            post_msg(hwnd, WM_APP_HARDWARE, AppMsg::Hardware(result));
            continue;
        }

        // 3) 天气到期（目标变化立即 / 10 分钟周期；省市任一为空不请求）。
        let target = control
            .weather_target
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .filter(|(p, c)| !p.is_empty() && !c.is_empty());
        let weather_due = match &target {
            Some(t) => {
                weather_attempted_target.as_ref() != Some(t)
                    || weather_attempted_at
                        .map(|at| at.elapsed() >= WEATHER_INTERVAL)
                        .unwrap_or(true)
            }
            None => false,
        };
        if weather_due {
            let (province, city) = target.clone().expect("weather_due implies target");
            let attempted_at = Instant::now();
            match fetch_weather(&province, &city) {
                Ok(weather) => {
                    last_weather = Some(weather.clone());
                    post_msg(hwnd, WM_APP_WEATHER, AppMsg::Weather(Ok(weather)));
                }
                Err(e) => {
                    // 有同城旧值则发 stale 旧值（计划改进，旧版直接报错）；
                    // 换了城市且失败时不拿旧城市数据冒充，发 Err。
                    match &last_weather {
                        Some(old) if old.province == province && old.city == city => {
                            let mut stale = old.clone();
                            stale.stale = true;
                            post_msg(hwnd, WM_APP_WEATHER, AppMsg::Weather(Ok(stale)));
                        }
                        _ => post_msg(hwnd, WM_APP_WEATHER, AppMsg::Weather(Err(e))),
                    }
                }
            }
            weather_attempted_target = target;
            // 失败也记尝试时刻：10 分钟后再试，不在故障期高频打天气接口。
            weather_attempted_at = Some(attempted_at);
            continue;
        }

        // 空闲等待：睡到下一拍，但 ≤50ms 检查一次停机/暂停/HDD/天气目标变化。
        let wait = next_hardware_due
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        std::thread::sleep(wait.max(Duration::from_millis(1)));
    }
}

// ---------------------------------------------------------------------------
// 纯函数测试（Linux 可跑）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hardware_keeps_order_and_stringifies_values() {
        let snap = parse_hardware_json(
            r#"{"TCPU":"72","SCPUUTI":23.5,"__admin":true,"TDIMM1":"","MISSING":null,"NESTED":{"a":1}}"#,
        )
        .unwrap();
        assert_eq!(
            snap.values,
            vec![
                ("TCPU".to_string(), "72".to_string()),
                ("SCPUUTI".to_string(), "23.5".to_string()),
                ("__admin".to_string(), "true".to_string()),
                ("TDIMM1".to_string(), "".to_string()),
                // null 跳过（等同键缺席）
                ("NESTED".to_string(), r#"{"a":1}"#.to_string()),
            ]
        );
        assert!(snap.fetched_at_ms > 0);
    }

    #[test]
    fn parse_hardware_rejects_invalid_and_non_object() {
        assert!(parse_hardware_json("not json").is_err());
        assert!(parse_hardware_json("[1,2]").is_err());
        assert!(parse_hardware_json("42").is_err());
        let empty = parse_hardware_json("{}").unwrap();
        assert!(empty.values.is_empty());
    }

    #[test]
    fn weather_icon_mapping_matches_legacy() {
        assert_eq!(weather_icon("00"), "☀");
        assert_eq!(weather_icon("01"), "⛅");
        assert_eq!(weather_icon("02"), "☁");
        for code in ["03", "21", "22", "23", "24", "25"] {
            assert_eq!(weather_icon(code), "🌦", "{code}");
        }
        assert_eq!(weather_icon("04"), "⛈");
        assert_eq!(weather_icon("05"), "⛈");
        assert_eq!(weather_icon("06"), "🌨");
        for code in ["07", "08", "09", "10", "11", "12", "19"] {
            assert_eq!(weather_icon(code), "🌧", "{code}");
        }
        for code in ["13", "14", "15", "16", "17", "26", "27", "28"] {
            assert_eq!(weather_icon(code), "❄", "{code}");
        }
        assert_eq!(weather_icon("18"), "🌫");
        assert_eq!(weather_icon("53"), "🌫");
        for code in ["20", "29", "30", "31"] {
            assert_eq!(weather_icon(code), "🌪", "{code}");
        }
        assert_eq!(weather_icon("99"), "☁");
        assert_eq!(weather_icon(""), "☁");
    }

    #[test]
    fn percent_encode_escapes_non_unreserved() {
        assert_eq!(percent_encode("abcXYZ019-_.~"), "abcXYZ019-_.~");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a/b?c=d&e"), "a%2Fb%3Fc%3Dd%26e");
        assert_eq!(percent_encode("新疆"), "%E6%96%B0%E7%96%86");
        assert_eq!(
            percent_encode("乌鲁木齐"),
            "%E4%B9%8C%E9%B2%81%E6%9C%A8%E9%BD%90"
        );
        assert_eq!(percent_encode(""), "");
    }

    #[test]
    fn sidecar_backoff_table_matches_legacy() {
        assert_eq!(sidecar_backoff(0), Duration::from_secs(0));
        assert_eq!(sidecar_backoff(1), Duration::from_secs(2));
        assert_eq!(sidecar_backoff(2), Duration::from_secs(4));
        assert_eq!(sidecar_backoff(3), Duration::from_secs(8));
        assert_eq!(sidecar_backoff(4), Duration::from_secs(30));
        assert_eq!(sidecar_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn poll_backoff_doubles_to_cap() {
        assert_eq!(poll_failure_backoff(0), POLL_INTERVAL);
        assert_eq!(poll_failure_backoff(1), Duration::from_secs(1));
        assert_eq!(poll_failure_backoff(2), Duration::from_secs(2));
        assert_eq!(poll_failure_backoff(3), Duration::from_secs(4));
        assert_eq!(poll_failure_backoff(4), Duration::from_secs(8));
        assert_eq!(poll_failure_backoff(5), Duration::from_secs(16));
        assert_eq!(poll_failure_backoff(6), Duration::from_secs(30));
        assert_eq!(poll_failure_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn parse_weather_extracts_degree_and_icon() {
        let w = parse_weather_json(
            r#"{"data":{"observe":{"degree":"-5","weather_code":"13"}}}"#,
            "新疆",
            "乌鲁木齐",
        )
        .unwrap();
        assert_eq!(w.icon, "❄");
        assert_eq!(w.degree_c, "-5");
        assert_eq!(w.province, "新疆");
        assert_eq!(w.city, "乌鲁木齐");
        assert!(!w.stale);
        // 数字型 degree 兼容
        let w = parse_weather_json(
            r#"{"data":{"observe":{"degree":21,"weather_code":"00"}}}"#,
            "广东",
            "深圳",
        )
        .unwrap();
        assert_eq!(w.degree_c, "21");
    }

    #[test]
    fn parse_weather_empty_degree_errors() {
        assert!(parse_weather_json(
            r#"{"data":{"observe":{"degree":"","weather_code":"00"}}}"#,
            "新疆",
            "乌鲁木齐"
        )
        .is_err());
        assert!(parse_weather_json(r#"{"data":{}}"#, "新疆", "乌鲁木齐").is_err());
        assert!(parse_weather_json("oops", "新疆", "乌鲁木齐").is_err());
    }

    #[test]
    fn poll_control_state_transitions() {
        let control = PollControl::new();
        assert!(!control.paused.load(Ordering::SeqCst));
        control.set_paused(true);
        assert!(control.paused.load(Ordering::SeqCst));
        control.set_paused(false);
        assert!(!control.paused.load(Ordering::SeqCst));
        control.request_hdd();
        assert!(control.hdd_request.load(Ordering::SeqCst));
        control.set_weather_target("新疆", "乌鲁木齐");
        assert_eq!(
            control.weather_target.lock().unwrap().clone(),
            Some(("新疆".to_string(), "乌鲁木齐".to_string()))
        );
        control.stop();
        assert!(control.stop.load(Ordering::SeqCst));
    }

    #[test]
    fn sidecar_manager_initial_state() {
        let mut manager = SidecarManager::new();
        assert!(!manager.is_running());
        manager.set_notify_hwnd(0); // 未设置窗口时不发消息、不 panic
        assert!(!manager.is_running());
        // 不 start/shutdown：避免在测试环境拉起进程或写日志文件。
        // Drop 会走 shutdown（非 Windows 下 ETW 清理为 no-op，无守护线程可 join）。
    }

    #[test]
    fn find_sidecar_exe_result_exists_if_some() {
        if let Some(p) = find_sidecar_exe() {
            assert!(p.exists());
        }
    }
}
