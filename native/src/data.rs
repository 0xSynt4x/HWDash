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
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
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
/// 硬件轮询连续失败达此次数判定 sidecar 假死（进程在、接口不回），
/// 通知守护线程重启。之后每再连续失败同样次数再通知一次。
const SIDECAR_HANG_FAILURE_THRESHOLD: u32 = 6;
/// READY 后存活不足此时长就死亡算启动不稳定：计入守护退避计数、不清零；
/// 存活达到此时长才算健康运行，死亡后退避清零、立即重启。
const SIDECAR_MIN_HEALTHY_UPTIME: Duration = Duration::from_secs(10);
/// HDD 手动刷新请求的有效期：排队超过此时长未执行就丢弃，
/// 免得暂停/退避很久后恢复时突然执行一个早已过时的刷盘。
const HDD_REQUEST_MAX_AGE: Duration = Duration::from_secs(30);
/// shutdown 各等待的超时上限：退出路径绝不无限等外部进程/线程。
const LOGMAN_TIMEOUT: Duration = Duration::from_secs(2);
const CHILD_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const GUARDIAN_JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// 轮询线程 → 守护线程的 sidecar 重启请求（假死检测）。
/// 轮询与守护分属 PollControl / SidecarManager 两个对象、签名冻结无共享
/// 句柄可传，全机单实例下用进程级原子标志传递；守护在 monitor 阶段消费，
/// READY 成功与 start/shutdown 时清零，免得旧请求误杀新实例。
static SIDECAR_RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);

fn request_sidecar_restart() {
    SIDECAR_RESTART_REQUESTED.store(true, Ordering::SeqCst);
}

/// 带超时等子进程退出：超时返回 None（调用方决定 kill/放弃），不无限阻塞。
fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// 强杀子进程并带超时回收；超时只打日志放弃等待（进程句柄随 drop 关闭），
/// 退出路径不能被一个杀不掉的进程无限拖住。
fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    if wait_with_timeout(child, CHILD_WAIT_TIMEOUT).is_none() {
        log_line(&format!(
            "[HWDash] process {} did not exit within {CHILD_WAIT_TIMEOUT:?} after kill; giving up waiting",
            child.id()
        ));
    }
}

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
/// 日志串行化锁：多线程（守护/轮询/天气/stderr 转存）并发写同一文件时
/// 整行不交错，2MiB 截断与追加也不互相踩。
static LOG_LOCK: Mutex<()> = Mutex::new(());

fn lock_log() -> MutexGuard<'static, ()> {
    LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn log_line(msg: &str) {
    let _guard = lock_log();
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
    /// 守护代号：每次 start/shutdown 自增。shutdown join 超时 detach 的旧守护
    /// 即使之后再次 start（stop 被清零）也会因代号不符退出，不会复活抢
    /// child 槽/误杀新实例/把 running 状态翻回去。
    generation: AtomicU64,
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
            generation: AtomicU64::new(0),
            running: AtomicBool::new(false),
            notify_hwnd: AtomicIsize::new(0),
            child: Mutex::new(None),
        }
    }

    fn lock_child(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 该代守护是否应停：全局停机或代号已被 start/shutdown 推进。
    fn is_stopped(&self, generation: u64) -> bool {
        self.stop.load(Ordering::SeqCst) || self.generation.load(Ordering::SeqCst) != generation
    }

    /// 更新运行状态；变化时通知窗口线程（若已设置 hwnd）。
    /// stop 置位后不再投递：shutdown 后窗口可能已销毁，
    /// 不能往旧 HWND 发 Box 指针。
    fn set_running(&self, running: bool) {
        if self.running.swap(running, Ordering::SeqCst) != running
            && !self.stop.load(Ordering::SeqCst)
        {
            let hwnd = self.notify_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                post_msg(hwnd, WM_APP_SIDECAR, AppMsg::SidecarRunning(running));
            }
        }
    }

    /// 代号守卫版 set_running：旧代守护不得翻新代的运行状态。
    fn set_running_gen(&self, generation: u64, running: bool) {
        if self.generation.load(Ordering::SeqCst) == generation {
            self.set_running(running);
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

    /// 只杀本代子进程：旧代守护醒来时槽里可能是新代 sidecar，绝不能误杀。
    fn kill_child_gen(&self, generation: u64) {
        if self.generation.load(Ordering::SeqCst) == generation {
            self.kill_child_inner(true);
        }
    }

    fn kill_child_inner(&self, log: bool) {
        let child = self.lock_child().take();
        if let Some(mut child) = child {
            if log {
                log_line(&format!("[HWDash] Stopping sidecar (PID: {})", child.id()));
            }
            kill_and_wait(&mut child);
        }
    }

    /// 可中断睡眠：停机/代号变化后尽快返回 true。
    fn sleep_interruptible(&self, generation: u64, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        loop {
            if self.is_stopped(generation) {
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
        if hwnd != 0 && !self.shared.stop.load(Ordering::SeqCst) {
            let running = self.shared.running.load(Ordering::SeqCst);
            post_msg(hwnd, WM_APP_SIDECAR, AppMsg::SidecarRunning(running));
        }
    }

    /// 清除状态通知目标：窗口销毁前调用（与 PollControl::clear_hwnd 对称），
    /// 之后 set_running 不再往旧 HWND 投递。
    pub fn clear_notify_hwnd(&mut self) {
        self.shared.notify_hwnd.store(0, Ordering::SeqCst);
    }

    /// 后台启动并守护 sidecar（不阻塞调用方；最坏启动耗时约 33s，见 analysis-rust §1.4）。
    /// 重复 start 无操作；shutdown 后可再次 start（代号推进，旧守护不复活）。
    pub fn start(&mut self) {
        if self.guardian.is_some() {
            return;
        }
        self.shared.stop.store(false, Ordering::SeqCst);
        SIDECAR_RESTART_REQUESTED.store(false, Ordering::SeqCst);
        let generation = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let shared = Arc::clone(&self.shared);
        self.guardian = Some(std::thread::spawn(move || {
            guardian_loop(&shared, generation)
        }));
    }

    /// 完整清理：置停机 → logman 停 ETW 会话 → 强杀 sidecar →
    /// join 守护线程 → 再 logman 停一次 ETW 会话。
    /// 幂等；从未 start 也会做 ETW 兜底清理（与旧版一致）。
    pub fn shutdown(&mut self) {
        let t0 = Instant::now();
        log_line("[HWDash] sidecar shutdown begin");
        // 先清通知目标并推进代号：join 超时 detach 的旧守护此后
        // 既不投递、也不会在再次 start 时复活。
        self.clear_notify_hwnd();
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        self.shared.stop.store(true, Ordering::SeqCst);
        SIDECAR_RESTART_REQUESTED.store(false, Ordering::SeqCst);
        // 🔴 先停 ETW 再杀进程：child.kill() 是 TerminateProcess 强杀，
        // sidecar 的 ProcessExit 钩子来不及跑，ETW 会话会变孤儿内核采集器。
        stop_etw_session();
        self.shared.kill_child();
        if let Some(handle) = self.guardian.take() {
            // 带超时 join：守护线程卡住时放弃等待（stop 已置位，
            // 它醒来后只会退出、不会再拉起 sidecar），退出路径不无限等。
            let deadline = Instant::now() + GUARDIAN_JOIN_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                log_line(&format!(
                    "[HWDash] sidecar guardian did not exit within {GUARDIAN_JOIN_TIMEOUT:?}; detaching"
                ));
                drop(handle);
            }
        }
        // 🔴 join 之后再停一次 ETW：守护线程在 shutdown 期间可能正处于
        // 启动流程（新 sidecar 刚 READY 又被 stop 逻辑杀掉），其 PresentMon
        // 可能在第一次 logman 之后才建好 hwdash-fps 会话；最后这次保证
        // 会话不残留。顺序即：置 stop → kill sidecar → join 守护 → logman。
        stop_etw_session();
        self.shared.set_running(false);
        log_line(&format!(
            "[HWDash] sidecar shutdown done in {}ms",
            t0.elapsed().as_millis()
        ));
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
fn guardian_loop(shared: &SidecarShared, generation: u64) {
    let mut consecutive_failures = 0u32;
    let mut first_start = true;

    loop {
        if shared.is_stopped(generation) {
            break;
        }
        // 重启退避（首次启动与首次死亡重启均为 0s，与旧版一致）。
        if shared.sleep_interruptible(generation, sidecar_backoff(consecutive_failures)) {
            break;
        }

        match ensure_sidecar(shared, generation) {
            Ok(pid) => {
                if first_start {
                    log_line(&format!("[HWDash] Sidecar ready (PID: {pid})"));
                } else {
                    log_line("[HWDash] sidecar restarted successfully");
                }
                first_start = false;
                // 不在这里清退避计数：READY 后存活满 SIDECAR_MIN_HEALTHY_UPTIME
                // 才算健康（见下方 Exited 分支）。刚 READY 就死说明启动不稳定，
                // 计数继续累积、退避升级，避免 ~2s 一轮的重启风暴。
                let ready_at = Instant::now();
                // 清掉启动期间积压的假死重启请求：那是冲着上一个实例去的，
                // 不能误杀刚起来的新实例。
                SIDECAR_RESTART_REQUESTED.store(false, Ordering::SeqCst);
                shared.set_running_gen(generation, true);

                // 运行期每 2s 轮询存活，并消费轮询线程的假死重启请求
                // （硬件请求连续失败达阈值时置位，见 poller_loop）。
                match monitor_until_exit(shared, generation, ready_at) {
                    MonitorOutcome::Stopped => break,
                    MonitorOutcome::Exited(desc) => {
                        shared.set_running_gen(generation, false);
                        if ready_at.elapsed() >= SIDECAR_MIN_HEALTHY_UPTIME {
                            // 健康运行过：退避清零，立即重启（旧版行为）。
                            consecutive_failures = 0;
                        } else {
                            // READY 后存活不足 10 秒就死：计入退避计数、不清零。
                            consecutive_failures = consecutive_failures.saturating_add(1);
                        }
                        log_line(&format!("[HWDash] sidecar exited ({desc}), restarting…"));
                    }
                }
            }
            Err(e) => {
                if shared.is_stopped(generation) {
                    break;
                }
                shared.set_running_gen(generation, false);
                consecutive_failures = consecutive_failures.saturating_add(1);
                // 旧版日志 attempt 数字是计数+1（与实际轮次差一），原生版按实际失败轮次打。
                log_line(&format!(
                    "[HWDash] sidecar restart failed (attempt {consecutive_failures}): {e}"
                ));
                // 旧版 watchdog 失败后先睡 2s 轮询间隔、再睡退避表；此处等价保留。
                if shared.sleep_interruptible(generation, WATCHDOG_POLL) {
                    break;
                }
            }
        }
    }
    shared.set_running_gen(generation, false);
}

enum MonitorOutcome {
    Stopped,
    Exited(String),
}

/// 每 2s try_wait 探测子进程，直到退出、停机或收到假死重启请求。
fn monitor_until_exit(
    shared: &SidecarShared,
    generation: u64,
    ready_at: Instant,
) -> MonitorOutcome {
    loop {
        if shared.sleep_interruptible(generation, WATCHDOG_POLL) {
            return MonitorOutcome::Stopped;
        }
        // 假死重启请求：轮询线程连续硬件请求失败达阈值时置位。
        if SIDECAR_RESTART_REQUESTED.swap(false, Ordering::SeqCst) {
            if ready_at.elapsed() < SIDECAR_MIN_HEALTHY_UPTIME {
                // 新实例刚 READY：请求多半是冲着上一个实例的在途失败，
                // 给新实例宽限期，忽略本次（真假死会在下一轮阈值再报）。
                log_line("[HWDash] ignoring sidecar restart request during startup grace period");
            } else if !shared.is_stopped(generation) {
                log_line("[HWDash] sidecar unresponsive to hardware polling; restarting it");
                shared.kill_child_gen(generation);
                return MonitorOutcome::Exited(
                    "restart requested: hardware polling unresponsive".to_string(),
                );
            }
        }
        // 锁内只做 try_wait 探测与 take；kill/wait 一律在锁外做，
        // 免得等进程退出期间堵住 shutdown 的 kill_child。
        let mut child_to_kill: Option<Child> = None;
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
                        // 先 take 出锁，锁外再 kill/wait（见下）。
                        child_to_kill = guard.take();
                        Some("unknown".to_string())
                    }
                },
                // 句柄被 shutdown 取走或从未起来：停机则退出，否则按未知重启。
                None => Some("unknown".to_string()),
            }
        };
        if let Some(mut child) = child_to_kill {
            kill_and_wait(&mut child);
        }
        if let Some(desc) = outcome {
            if shared.is_stopped(generation) {
                return MonitorOutcome::Stopped;
            }
            return MonitorOutcome::Exited(desc);
        }
    }
}

/// 启动 sidecar 并确认 READY，失败重试 3 次、间隔 1.5s（旧版 ensure_sidecar_inner）。
fn ensure_sidecar(shared: &SidecarShared, generation: u64) -> Result<u32, String> {
    let exe = find_sidecar_exe().ok_or_else(|| {
        "Sidecar executable not found. Build hwmon-sidecar first with: cd hwmon-sidecar && dotnet publish -c Release -o ../src-tauri/binaries/"
            .to_string()
    })?;

    let mut last_err = String::new();
    for attempt in 1..=SIDECAR_MAX_ATTEMPTS {
        if shared.is_stopped(generation) {
            return Err("sidecar start aborted: shutting down".to_string());
        }
        match spawn_sidecar_once(shared, generation, &exe, attempt) {
            Ok(pid) => {
                if shared.is_stopped(generation) {
                    shared.kill_child_gen(generation);
                    return Err("sidecar start aborted: shutting down".to_string());
                }
                return Ok(pid);
            }
            Err(e) => {
                log_line(&format!(
                    "[HWDash] Sidecar start attempt {attempt}/{SIDECAR_MAX_ATTEMPTS} failed: {e}"
                ));
                last_err = e;
                if attempt < SIDECAR_MAX_ATTEMPTS
                    && shared.sleep_interruptible(generation, SIDECAR_RETRY_DELAY)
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

/// 按字节逐行排空管道（read_until b'\n' + from_utf8_lossy）。
/// 不能用 BufRead::lines()：一行非 UTF-8 就返回 Err，排空线程随之退出，
/// 管道写满后 sidecar 会被卡死。lossy 转换让坏行变成替换字符继续读，
/// READY 整行判定（trim 后等于 "READY"）不受影响。
/// 单行上限：超长行截断到此长度交付，其余丢弃到下一换行。
/// sidecar 异常刷屏时不让排空线程攒出无界内存。
const MAX_PIPE_LINE_BYTES: usize = 64 * 1024;

fn for_each_line_lossy<R: std::io::Read>(reader: R, mut on_line: impl FnMut(&str)) {
    let mut reader = std::io::BufReader::new(reader);
    let mut line: Vec<u8> = Vec::new();
    // 当前行已超上限：后续字节只找换行、不再入 line。
    let mut overflow = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok([]) => break, // EOF
            Ok(chunk) => chunk,
            Err(_) => break,
        };
        // 先把本轮要消费的字节数与交付内容算好，再 consume（fill_buf 借用期间
        // 不能调 consume/on_line 改 reader）。
        let consumed: usize;
        let mut deliver: Option<Vec<u8>> = None;
        match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                if !overflow {
                    let take = (MAX_PIPE_LINE_BYTES - line.len()).min(pos);
                    line.extend_from_slice(&chunk[..take]);
                }
                consumed = pos + 1;
                deliver = Some(std::mem::take(&mut line));
                overflow = false;
            }
            None => {
                if !overflow {
                    let room = MAX_PIPE_LINE_BYTES - line.len();
                    if chunk.len() > room {
                        line.extend_from_slice(&chunk[..room]);
                        overflow = true;
                    } else {
                        line.extend_from_slice(chunk);
                    }
                }
                consumed = chunk.len();
            }
        }
        reader.consume(consumed);
        if let Some(bytes) = deliver {
            let text = String::from_utf8_lossy(&bytes);
            on_line(text.trim_end_matches('\r'));
        }
    }
    // EOF 时残留的无换行尾行照常交付（与旧行为一致）。
    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line);
        on_line(text.trim_end_matches('\r'));
    }
}

/// 单次启动尝试：拉起进程 → 后台线程转存 stderr / 读 stdout 等 READY 整行（10s 超时）。
fn spawn_sidecar_once(
    shared: &SidecarShared,
    generation: u64,
    exe: &Path,
    attempt: u32,
) -> Result<u32, String> {
    log_line(&format!(
        "[HWDash] Starting sidecar (attempt {attempt}): {}",
        exe.display()
    ));

    let mut cmd = Command::new(exe);
    // sidecar 是 .NET 自包含：限制 GC 堆提交量（默认提交可达 100MB+，
    // 多为保留虚拟内存），工作站 GC + 不保留 VM，面板负载足够。
    cmd.env("DOTNET_gcServer", "0")
        .env("DOTNET_GCRetainVM", "0")
        .env("DOTNET_GCHeapHardLimit", "0x2000000"); // 32MB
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
            kill_and_wait(&mut child);
            return Err("sidecar stdout pipe unavailable".to_string());
        }
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            kill_and_wait(&mut child);
            return Err("sidecar stderr pipe unavailable".to_string());
        }
    };

    // 代号已变（shutdown 后又 start）：本代子进程还没入槽，直接杀掉，
    // 绝不替换/误杀新代槽里的 sidecar。
    if shared.is_stopped(generation) {
        kill_and_wait(&mut child);
        return Err("sidecar start aborted: shutting down".to_string());
    }
    // 子进程句柄立即入共享区：shutdown 可在 READY 等待期间强杀它。
    {
        let old = shared.lock_child().replace(child);
        if let Some(mut old) = old {
            // 守护线程是唯一启动者，正常不会有旧句柄；有则强杀防双开抢端口。
            kill_and_wait(&mut old);
        }
    }
    if shared.is_stopped(generation) {
        shared.kill_child_gen(generation);
        return Err("sidecar start aborted: shutting down".to_string());
    }

    spawn_stderr_logger(stderr);

    // 后台线程持续读 stdout：读到整行 READY 发信号；必须读到进程结束，
    // 否则管道写满/EPIPE 会把 sidecar 卡死（旧版同理）。
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    std::thread::spawn(move || {
        let mut ready = false;
        // 按字节读：非 UTF-8 行不终止排空（见 for_each_line_lossy）。
        for_each_line_lossy(stdout, |line| {
            if !ready && line.trim() == "READY" {
                ready = true;
                let _ = tx.send(true);
            }
        });
        if !ready {
            let _ = tx.send(false);
        }
    });

    match rx.recv_timeout(SIDECAR_READY_TIMEOUT) {
        Ok(true) => Ok(pid),
        Ok(false) | Err(_) => {
            if shared.is_stopped(generation) {
                shared.kill_child_gen(generation);
                return Err("sidecar start aborted: shutting down".to_string());
            }
            // 提前退出（端口被占等）或超时：两种情况都杀掉重来（旧版行为）。
            let status = {
                let mut guard = shared.lock_child();
                guard.as_mut().and_then(|c| c.try_wait().ok().flatten())
            };
            if shared.generation.load(Ordering::SeqCst) == generation {
                shared.kill_child_quiet();
            }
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
        let path = sidecar_err_log_path();
        let mut out = path.as_ref().and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });
        // 按字节读：非 UTF-8 行不终止排空（见 for_each_line_lossy）。
        for_each_line_lossy(stderr, |line| {
            // 与 log_line 共用串行化锁：截断/追加整行原子，不与主进程日志交错。
            let _guard = lock_log();
            if out.is_none() {
                // 落不了盘（拿不到 exe 路径/打开失败）就打本进程 stderr，总比全丢好。
                eprintln!("[sidecar] {line}");
                return;
            }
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
                        return;
                    }
                }
            }
            let file = out.as_mut().expect("checked above");
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        });
    });
}

/// 停止 sidecar 创建的 ETW 会话（logman.exe stop hwdash-fps -ets）。
/// 幂等：会话不存在时 logman 非零退出，静默忽略。非 Windows 无此会话，直接跳过
/// （旧版在非 Windows 也会试跑 logman.exe 并报错，原生版不做无意义调用）。
fn stop_etw_session() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let spawned = Command::new("logman.exe")
            .args(["stop", SIDECAR_ETW_SESSION, "-ets"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // 旧版未设此标志（可能闪控制台）；原生版加 CREATE_NO_WINDOW 防闪窗。
            .creation_flags(0x0800_0000)
            .spawn();
        match spawned {
            Ok(mut child) => match wait_with_timeout(&mut child, LOGMAN_TIMEOUT) {
                Some(status) if status.success() => {
                    log_line(&format!(
                        "[HWDash] Stopped ETW session '{SIDECAR_ETW_SESSION}'"
                    ));
                }
                Some(_) => {} // 会话不存在是正常情况（PresentMon 没起来过）
                None => {
                    // logman 卡住：强杀放弃，退出路径不无限等。
                    log_line(&format!(
                        "[HWDash] logman stop ETW session timed out after {LOGMAN_TIMEOUT:?}; killing it"
                    ));
                    kill_and_wait(&mut child);
                }
            },
            Err(e) => log_line(&format!("[HWDash] ETW session cleanup failed: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP（ureq 3 + native-tls/Schannel；三个 Agent 分开，超时不可共用，见 analysis-rust §1.9）
// ---------------------------------------------------------------------------

/// ureq 3 的 TLS provider 默认是 Rustls 且「永不自动切换」：只开 native-tls
/// feature 不设 provider，https 请求会直接 panic（实机首跑天气线程崩溃、
/// panic=abort 连带整进程一闪而过）。三个 Agent 都显式指定 NativeTls
/// （Windows 上即 Schannel）。
fn native_tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build()
}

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
                .tls_config(native_tls_config())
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
                .tls_config(native_tls_config())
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
                .tls_config(native_tls_config())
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

/// 轮询控制（窗口线程写，轮询/天气线程读）。
pub struct PollControl {
    pub paused: AtomicBool,
    pub stop: AtomicBool,
    pub hdd_request: AtomicBool,
    pub weather_target: Mutex<Option<(String, String)>>,
    /// 结果消息的投递目标窗口（isize 形式的 HWND，0 = 未设置/已清除）。
    /// spawn_poller 时写入；窗口销毁前由窗口线程 clear_hwnd 清零，
    /// 避免后台线程往已销毁（甚至被复用）的 HWND 投递 Box 指针。
    pub hwnd: AtomicIsize,
    /// 立即请求标志：set_paused(false) 恢复时置位，轮询线程消费后
    /// 不等退避/节奏立即请求一次。
    immediate_request: AtomicBool,
    /// HDD 请求的发出时刻：排队超过 HDD_REQUEST_MAX_AGE 未执行则丢弃。
    hdd_requested_at: Mutex<Option<Instant>>,
}

impl PollControl {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            hdd_request: AtomicBool::new(false),
            weather_target: Mutex::new(None),
            hwnd: AtomicIsize::new(0),
            immediate_request: AtomicBool::new(false),
            hdd_requested_at: Mutex::new(None),
        }
    }

    /// 暂停/恢复轮询。由暂停恢复（true→false）时置立即请求标志：
    /// 轮询线程在 ≤50ms 内醒来立即请求一次，不等退避剩余时间。
    /// 重复 set_paused(false)（窗口层 recompute_pause 会频繁调用）
    /// 不重复触发立即请求，避免绕过退避打爆 sidecar。
    pub fn set_paused(&self, paused: bool) {
        if paused {
            self.paused.store(true, Ordering::SeqCst);
        } else if self.paused.swap(false, Ordering::SeqCst) {
            self.immediate_request.store(true, Ordering::SeqCst);
        }
    }

    /// 请求一次硬盘手动刷新（双击硬盘卡片）；轮询线程优先于常规轮询执行。
    /// 带时间戳：超过 HDD_REQUEST_MAX_AGE 未被执行（暂停/长退避）则丢弃。
    pub fn request_hdd(&self) {
        // 先写时间戳再置标志：轮询线程看到标志时时间戳必然已就绪。
        if let Ok(mut guard) = self.hdd_requested_at.lock() {
            *guard = Some(Instant::now());
        }
        self.hdd_request.store(true, Ordering::SeqCst);
    }

    /// 设置天气省/市；目标变化时天气线程立即请求，之后每 10 分钟一次。
    /// 两者任一为空视为清空目标：天气线程发 AppMsg::WeatherCleared
    /// 让窗口清掉已显示的天气（与设置契约一致）。
    pub fn set_weather_target(&self, province: &str, city: &str) {
        if let Ok(mut guard) = self.weather_target.lock() {
            *guard = Some((province.to_string(), city.to_string()));
        }
    }

    /// 清除投递目标窗口：窗口销毁前调用。之后 post 一律丢弃，
    /// 不往已销毁的 HWND 投递。
    pub fn clear_hwnd(&self) {
        self.hwnd.store(0, Ordering::SeqCst);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// 把结果投递到目标窗口：发送前检查 stop 与 hwnd!=0，
    /// 任一不满足直接丢弃（Box 随 payload drop 回收）；
    /// PostMessageW 失败时 post_msg 内部回收 Box 防泄漏。
    ///
    /// TODO(同类合并)：硬件结果目前逐条投递，窗口线程处理慢时队列里
    /// 可能积压多份旧快照。理想做法是待发槽位 Mutex<Option<AppMsg>>
    /// 只留最新一份 + 只发通知消息、窗口线程取走最新；但这需要窗口侧
    /// 约定「取走」接口（并行线负责、尚未约定），本线先只做
    /// clear_hwnd + stop 检查，合并待接口约定后补。
    fn post(&self, msg: u32, payload: AppMsg) {
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd == 0 {
            return;
        }
        post_msg(hwnd, msg, payload);
    }

    /// 当前有效的天气目标（省/市都非空才算有目标）。
    fn current_weather_target(&self) -> Option<(String, String)> {
        self.weather_target
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .filter(|(p, c)| !p.is_empty() && !c.is_empty())
    }
}

impl Default for PollControl {
    fn default() -> Self {
        Self::new()
    }
}

/// 记一次轮询失败（硬件/HDD 共用）：达假死阈值通知守护重启 sidecar，
/// 之后每再连续失败同样次数再通知一次，给新实例留恢复窗口。
fn note_poll_failure(consecutive_failures: &mut u32) {
    *consecutive_failures = consecutive_failures.saturating_add(1);
    if *consecutive_failures % SIDECAR_HANG_FAILURE_THRESHOLD == 0 {
        log_line(&format!(
            "[HWDash] polling failed {} times in a row; requesting sidecar restart",
            *consecutive_failures
        ));
        request_sidecar_restart();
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
/// 结果以 Box<AppMsg> 经 PostMessageW(WM_APP_*) 发到 hwnd（isize 形式的 HWND，
/// 存入 control.hwnd，窗口销毁前 clear_hwnd 清零）。
/// paused 时不请求；恢复可见时 set_paused(false) 置立即请求标志唤醒请求一次。
///
/// 天气在独立线程跑（10s 超时不阻塞硬件轮询）：按 weather_target
/// 每 10 分钟请求一次，目标变化立即请求，目标变空发 WeatherCleared。
/// 天气线程不 join（分离）：stop 置位后它在当前请求结束即退出且不再投递，
/// join 会让退出路径被天气的 10s 超时拖住。
///
/// 硬件线程内优先级：HDD 刷新 > 硬件轮询。HDD 结果经 WM_APP_HARDWARE
/// 通道发 AppMsg::HddRefresh（契约只定义了 HARDWARE/WEATHER/SIDECAR
/// 三个消息号，窗口线程按变体区分）。
/// 线程创建失败不 panic：天气线程失败降级为无天气，轮询线程失败返回
/// None（调用方 poll_thread 本就是 Option，直接赋值即可），面板其余
/// 功能（窗口/托盘/设置）照常，日志留痕。
pub fn spawn_poller(hwnd: isize, control: Arc<PollControl>) -> Option<std::thread::JoinHandle<()>> {
    control.hwnd.store(hwnd, Ordering::SeqCst);
    let weather_control = Arc::clone(&control);
    if let Err(e) = std::thread::Builder::new()
        .name("hwdash-weather".to_string())
        .spawn(move || weather_loop(&weather_control))
    {
        log_line(&format!("[HWDash] failed to spawn weather thread: {e}"));
    }
    match std::thread::Builder::new()
        .name("hwdash-poller".to_string())
        .spawn(move || poller_loop(&control))
    {
        Ok(handle) => Some(handle),
        Err(e) => {
            log_line(&format!("[HWDash] failed to spawn poller thread: {e}"));
            None
        }
    }
}

fn poller_loop(control: &PollControl) {
    let mut consecutive_failures = 0u32;
    let mut next_hardware_due = Instant::now(); // 启动立即请求一次

    loop {
        if control.stop.load(Ordering::SeqCst) {
            break;
        }

        // 暂停（锁屏/全部窗口隐藏）：不发任何请求，50ms 检查恢复与停机。
        // HDD/立即请求标记保留，恢复后处理（HDD 过期则丢弃，见下）。
        if control.paused.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        // 恢复可见的立即请求：不等原节奏/退避剩余时间。
        if control.immediate_request.swap(false, Ordering::SeqCst) {
            next_hardware_due = Instant::now();
        }

        // 1) HDD 手动刷新优先；排队超过 HDD_REQUEST_MAX_AGE 的过期请求丢弃。
        if control.hdd_request.swap(false, Ordering::SeqCst) {
            let requested_at = control
                .hdd_requested_at
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if requested_at
                .map(|at| at.elapsed() > HDD_REQUEST_MAX_AGE)
                .unwrap_or(false)
            {
                log_line("[HWDash] discarding stale HDD refresh request");
                continue;
            }
            let result = fetch_hdd_refresh();
            if result.is_ok() {
                // 返回的是全量快照：等同一次成功轮询，重置退避。
                consecutive_failures = 0;
            } else {
                // HDD 刷新失败同样是 sidecar 不健康的信号，计入假死检测。
                note_poll_failure(&mut consecutive_failures);
            }
            control.post(WM_APP_HARDWARE, AppMsg::HddRefresh(result));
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
                    note_poll_failure(&mut consecutive_failures);
                    next_hardware_due = Instant::now() + poll_failure_backoff(consecutive_failures);
                }
            }
            control.post(WM_APP_HARDWARE, AppMsg::Hardware(result));
            continue;
        }

        // 空闲等待：睡到下一拍，但 ≤50ms 检查一次停机/暂停/HDD/立即请求，
        // 退避等待因此可被 set_paused(false) 在 50ms 内唤醒。
        let wait = next_hardware_due
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        std::thread::sleep(wait.max(Duration::from_millis(1)));
    }
}

/// 天气线程：目标变化立即请求、之后每 10 分钟一次；目标变空发
/// WeatherCleared。独立于硬件轮询，天气接口 10s 超时不阻塞面板数据。
fn weather_loop(control: &PollControl) {
    // 上次尝试的目标/时刻/成功值（失败回退 stale 用）。
    let mut attempted_target: Option<(String, String)> = None;
    let mut attempted_at: Option<Instant> = None;
    let mut last_weather: Option<Weather> = None;
    // 是否曾有过有效目标：只有「有→无」才发 WeatherCleared，
    // 启动时目标为空不发无意义的清除消息。
    let mut had_target = false;

    loop {
        if control.stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(target) = control.current_weather_target() else {
            // 目标变空立即发清除（暂停期间也发：清显示不是请求，
            // 不必等恢复可见才把旧天气撤下）。
            if had_target {
                had_target = false;
                attempted_target = None;
                attempted_at = None;
                last_weather = None;
                control.post(WM_APP_WEATHER, AppMsg::WeatherCleared);
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        had_target = true;

        // 暂停时不请求天气（与旧版一致）；目标变化在恢复后立即生效。
        if control.paused.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let due = attempted_target.as_ref() != Some(&target)
            || attempted_at
                .map(|at| at.elapsed() >= WEATHER_INTERVAL)
                .unwrap_or(true);
        if !due {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let (province, city) = target.clone();
        let attempt_started = Instant::now();
        let result = fetch_weather(&province, &city);
        // 请求期间目标可能已变空/换城：旧结果不再投递，
        // 下一轮按新目标发 WeatherCleared 或立即请求新城市。
        if control.current_weather_target().as_ref() == Some(&target) {
            match result {
                Ok(weather) => {
                    last_weather = Some(weather.clone());
                    control.post(WM_APP_WEATHER, AppMsg::Weather(Ok(weather)));
                }
                Err(e) => {
                    // 有同城旧值则发 stale 旧值（计划改进，旧版直接报错）；
                    // 换了城市且失败时不拿旧城市数据冒充，发 Err。
                    match &last_weather {
                        Some(old) if old.province == province && old.city == city => {
                            let mut stale = old.clone();
                            stale.stale = true;
                            control.post(WM_APP_WEATHER, AppMsg::Weather(Ok(stale)));
                        }
                        _ => control.post(WM_APP_WEATHER, AppMsg::Weather(Err(e))),
                    }
                }
            }
        }
        attempted_target = Some(target);
        // 失败也记尝试时刻：10 分钟后再试，不在故障期高频打天气接口。
        attempted_at = Some(attempt_started);
    }
}

// ---------------------------------------------------------------------------
// 纯函数测试（Linux 可跑）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 联网冒烟（手动跑：cargo test -- --ignored weather_https）：
    /// 验证 https 经 NativeTls 真能通，不只是配置对。
    #[test]
    #[ignore]
    fn weather_https_smoke() {
        let w = fetch_weather("广东", "深圳").expect("weather fetch");
        assert!(!w.degree_c.is_empty());
    }

    #[test]
    fn agents_use_native_tls_provider() {
        // 回归：ureq 默认 Rustls provider + 只开 native-tls feature 时
        // https 请求 panic（实机首跑崩溃）。三个 Agent 必须显式 NativeTls。
        for agent in [hardware_agent(), hdd_agent(), weather_agent()] {
            assert_eq!(
                agent.config().tls_config().provider(),
                ureq::tls::TlsProvider::NativeTls
            );
        }
    }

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
        // 恢复（true→false）置立即请求标志，唤醒退避等待。
        assert!(!control.immediate_request.load(Ordering::SeqCst));
        control.set_paused(false);
        assert!(!control.paused.load(Ordering::SeqCst));
        assert!(control.immediate_request.load(Ordering::SeqCst));
        // 重复 set_paused(false) 不重复触发（消费后不再置位）。
        control.immediate_request.store(false, Ordering::SeqCst);
        control.set_paused(false);
        assert!(!control.immediate_request.load(Ordering::SeqCst));

        control.request_hdd();
        assert!(control.hdd_request.load(Ordering::SeqCst));
        assert!(control.hdd_requested_at.lock().unwrap().is_some());

        control.set_weather_target("新疆", "乌鲁木齐");
        assert_eq!(
            control.weather_target.lock().unwrap().clone(),
            Some(("新疆".to_string(), "乌鲁木齐".to_string()))
        );
        assert_eq!(
            control.current_weather_target(),
            Some(("新疆".to_string(), "乌鲁木齐".to_string()))
        );
        // 目标变空：current_weather_target 为 None（天气线程据此发 WeatherCleared）。
        control.set_weather_target("", "");
        assert_eq!(control.current_weather_target(), None);

        // hwnd 设置/清除；清除后 post 直接丢弃、不 panic。
        assert_eq!(control.hwnd.load(Ordering::SeqCst), 0);
        control.hwnd.store(12345, Ordering::SeqCst);
        control.clear_hwnd();
        assert_eq!(control.hwnd.load(Ordering::SeqCst), 0);
        control.post(WM_APP_WEATHER, AppMsg::WeatherCleared);

        control.stop();
        assert!(control.stop.load(Ordering::SeqCst));
        // stop 后 post 同样丢弃。
        control.hwnd.store(12345, Ordering::SeqCst);
        control.post(WM_APP_WEATHER, AppMsg::WeatherCleared);
    }

    #[test]
    fn line_drain_survives_non_utf8_lines() {
        // 非 UTF-8 行不能终止排空：后续 READY 行仍要读到。
        let data: Vec<u8> = b"garbage \xff\xfe line\r\nREADY\n\xff\nlast-no-newline".to_vec();
        let mut lines: Vec<String> = Vec::new();
        for_each_line_lossy(std::io::Cursor::new(data), |line| {
            lines.push(line.to_string());
        });
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("garbage "));
        assert_eq!(lines[1].trim(), "READY");
        assert_eq!(lines[3], "last-no-newline");
    }

    #[test]
    fn line_drain_truncates_overlong_lines_and_recovers() {
        // 超长行截断到 64KB 交付、余部丢弃，下一行（READY）不受影响。
        let mut data = vec![b'x'; MAX_PIPE_LINE_BYTES + 5000];
        data.extend_from_slice(b"\nREADY\n");
        let mut lines: Vec<String> = Vec::new();
        for_each_line_lossy(std::io::Cursor::new(data), |line| {
            lines.push(line.to_string());
        });
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_PIPE_LINE_BYTES);
        assert_eq!(lines[1], "READY");

        // 无换行的超长尾行同样截断交付。
        let data = vec![b'y'; MAX_PIPE_LINE_BYTES * 2];
        let mut lines: Vec<String> = Vec::new();
        for_each_line_lossy(std::io::Cursor::new(data), |line| {
            lines.push(line.to_string());
        });
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), MAX_PIPE_LINE_BYTES);
    }

    #[test]
    fn sidecar_generation_invalidates_detached_guardian() {
        let shared = SidecarShared::new();
        let gen1 = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(!shared.is_stopped(gen1));
        // shutdown 推进代号 + stop；再次 start 清 stop 并再推进代号后，
        // 旧代守护仍判定停机，不会复活。
        shared.generation.fetch_add(1, Ordering::SeqCst);
        shared.stop.store(true, Ordering::SeqCst);
        assert!(shared.is_stopped(gen1));
        shared.stop.store(false, Ordering::SeqCst);
        let gen2 = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(shared.is_stopped(gen1));
        assert!(!shared.is_stopped(gen2));
        // 旧代 set_running 不翻新代状态。
        shared.set_running_gen(gen1, true);
        assert!(!shared.running.load(Ordering::SeqCst));
        shared.set_running_gen(gen2, true);
        assert!(shared.running.load(Ordering::SeqCst));
    }

    #[test]
    fn sidecar_clear_notify_hwnd_and_stop_suppresses_notify() {
        let mut manager = SidecarManager::new();
        manager.set_notify_hwnd(12345);
        assert_eq!(manager.shared.notify_hwnd.load(Ordering::SeqCst), 12345);
        manager.clear_notify_hwnd();
        assert_eq!(manager.shared.notify_hwnd.load(Ordering::SeqCst), 0);
        // stop 后 set_running 只改状态、不投递（非 Windows 下投递本为 no-op，
        // 此处锁状态语义；投递抑制由 set_running 内的 stop 检查保证）。
        manager.shared.stop.store(true, Ordering::SeqCst);
        manager.shared.set_running(true);
        assert!(manager.is_running());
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
