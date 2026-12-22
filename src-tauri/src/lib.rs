mod settings;
mod widget_window_state;
mod window_state;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, Monitor, PhysicalPosition, PhysicalSize, Runtime, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};

#[cfg(windows)]
use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SetWindowLongPtrW, SetWindowPos, GWLP_HWNDPARENT, HWND_TOP, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE,
};

/// Sidecar 连接配置
const SIDECAR_PORT: u16 = 7453;
const SIDECAR_URL: &str = "http://localhost:7453/api/hardware";

/// 天气结果缓存
static WEATHER_CACHE: Mutex<Option<WeatherEntry>> = Mutex::new(None);
const WEATHER_TTL: Duration = Duration::from_secs(60);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
const WIDGET_MIN_WIDTH: u32 = 1;
const WIDGET_MIN_HEIGHT: u32 = 1;
const WIDGET_DEFAULT_WIDTH: u32 = 360;
const WIDGET_DEFAULT_HEIGHT: u32 = 220;
const MAIN_CARD_HORIZONTAL_INSET: f64 = 16.0;
const MAIN_CARD_NARROW_HORIZONTAL_INSET: f64 = 8.0;
const MAIN_CARD_NARROW_BREAKPOINT: f64 = 279.0;

#[derive(Clone, Copy)]
struct MainCardArea {
    left: i32,
    width: u32,
}

static MAIN_CARD_AREA: Mutex<Option<MainCardArea>> = Mutex::new(None);
static ATTACHED_WIDGET_SYNC_TICKET: AtomicU64 = AtomicU64::new(0);

/// Sidecar 子进程句柄(仅 Windows)
static SIDECAR_CHILD: Mutex<Option<std::process::Child>> = Mutex::new(None);

/// sidecar 是否正在启动中。
///
/// 🔴 为什么需要这个标记(2026-11-05 修复):
///   `ensure_sidecar()` 要等 sidecar 报 READY 才返回,最长 10 秒。
///   这段时间里 `SIDECAR_CHILD` 是 `None`(句柄还没写进去),
///   守护线程看到 None 会以为「sidecar 没了」→ **并发启动第二个** →
///   端口冲突 → 连锁失败(实测日志里出现过
///   "sidecar exited (unknown), restarting…" 后面跟着三次启动失败)。
static SIDECAR_STARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 启动 sidecar 的互斥锁。
///
/// 🔴 为什么需要:
///   setup 里的启动线程和守护线程都可能调 `ensure_sidecar()`。
///   `SIDECAR_STARTING` 只是给守护线程看的"状态",两个线程仍可能**同时**通过检查
///   → 各自 spawn 一个 sidecar → 一个抢到端口、另一个失败退出 →
///   端口释放又被抢走,反复循环。
///
///   这把锁保证同一时刻只有一个启动流程。
static SIDECAR_START_LOCK: Mutex<()> = Mutex::new(());

/// 共享的 HTTP 客户端。
///
/// 🔴 为什么必须复用(而不是每次请求新建):
///   reqwest::Client 内部持有连接池,新建一个 Client 会连 TLS/TCP 连接池一起新建、
///   旧的丢弃。面板 2Hz 轮询 ⇒ 每秒建 2 个连接池 ⇒ 连接反复建立/断开
///   (TIME_WAIT 堆积)+ 每次分配缓冲池。复用同一个 Client 后连接保持长连,
///   侧车响应从"每次握手"变成"复用 socket"。
///
/// 用 OnceLock 做懒初始化:第一次用时创建,之后永久复用。
static HTTP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

/// HDD 手动刷新专用客户端(20 秒超时)。必须与硬件数据客户端分开 ——
/// OnceLock 只初始化一次,共用的话 timeout 会被先到者定死。
static HDD_REFRESH_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

/// 天气查询专用客户端(10 秒超时)。
static WEATHER_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

/// 硬件数据请求的超时。
///
/// 🔴 为什么不能太长:
///   sidecar 启动要 ~7 秒(LHM 打开 3.7s + WMI 预热 1.5s + 传感器预热),
///   这期间前端一直在轮询。超时长 ⇒ 每个请求都干等 ⇒ 前端 await 被挂住
///   ⇒ React 渲染停摆 ⇒ **面板 freeze**。
///
///   所以:连接失败要**快速失败**(sidecar 没起来时直接报错,不等满超时),
///   只有"已连上但响应慢"才需要较长的超时。
const HARDWARE_TIMEOUT: Duration = Duration::from_secs(3);

/// 拿到共享的 HTTP 客户端(硬件数据用,3 秒超时)。
fn hardware_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(HARDWARE_TIMEOUT)
            .pool_max_idle_per_host(2)
            // 连接超时单独设短一点:sidecar 没起来时连接会被立刻拒绝
            // (connection refused),不会真的等满 connect_timeout。
            .connect_timeout(Duration::from_millis(500))
            .build()
            // 建不出客户端是极端情况(证书库损坏等),退回一个默认客户端,
            // 让真正的错误在 send() 时以更明确的形式报出来。
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// HDD 手动刷新专用的 HTTP 客户端(20 秒超时)。
///
/// 🔴 必须**独立**一个 Client(2026-11-05 修复,子 agent 报告):
///
///   原来所有用途共用一个 `OnceLock<Client>`,而 `OnceLock::get_or_init`
///   **只初始化一次** —— 第一次调用者传的 timeout 生效,之后全都沿用。
///   `get_hardware_data`(3 秒)先跑,于是 `refresh_hdds` 写的 20 秒
///   超时**完全无效**,实际也是 3 秒。
///
///   后果:机械盘 spin down 后首次 SMART 读可能远超 3 秒,
///   此时双击硬盘卡片会超时失败;而前端是 `.catch(() => {})`
///   —— **静默失败**,用户看到"双击没反应",温度还是旧值。
///
///   机械盘 SMART 读实测单块 320ms,冷盘会更多,所以这个超时必须真的生效。
fn hdd_refresh_client() -> &'static reqwest::Client {
    HDD_REFRESH_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(2)
            .connect_timeout(Duration::from_millis(500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 天气查询用的 HTTP 客户端(10 秒超时)。
fn weather_client() -> &'static reqwest::Client {
    WEATHER_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(concat!(
                "HWDash/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/0xSynt4x/HWDash)"
            ))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

struct WeatherEntry {
    key: (String, String),
    fetched_at: std::time::Instant,
    value: String,
}

// ─── Sidecar 进程管理 ─────────────────────────────────

/// 查找 sidecar 可执行文件
fn find_sidecar_exe() -> Option<std::path::PathBuf> {
    // 1. exe 同目录
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("hwdash-sidecar.exe");
            if p.exists() {
                return Some(p);
            }
        }
    }

    // 2. exe 同目录下的 binaries 子目录
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("binaries").join("hwdash-sidecar.exe");
            if p.exists() {
                return Some(p);
            }
        }
    }

    // 3. 开发模式:相对于 Cargo workspace 根目录
    if let Ok(exe) = std::env::current_exe() {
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
    }

    None
}

/// 单次启动最多等 sidecar 多久(LHM 初始化 + 5 次预热约 1~3 秒)
const SIDECAR_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// 启动失败后的重试次数
const SIDECAR_MAX_ATTEMPTS: u32 = 3;
/// 两次尝试之间的间隔 —— 留给上一个 sidecar 退出、http.sys 释放端口注册的时间
const SIDECAR_RETRY_DELAY: Duration = Duration::from_millis(1500);

/// 启动 sidecar 并确认它真的起来了,失败自动重试。
///
/// 为什么需要重试:
/// sidecar 监听的是 http.sys 的 URL 前缀注册(`http://localhost:7453/`),
/// 这个注册要等上一个 sidecar 进程**彻底退出**才释放。上一个实例刚被强杀时,
/// 注册还会残留几十~几百毫秒,新实例撞上就会绑定失败直接退出。
/// 所以失败后等一下再试,通常第二次就能成功。
fn ensure_sidecar() -> Result<(), String> {
    // 互斥:同一时刻只允许一个启动流程(见 SIDECAR_START_LOCK 的说明)。
    let _guard = match SIDECAR_START_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    // 标记「启动中」,让守护线程在这期间别插手(见 SIDECAR_STARTING 的说明)。
    SIDECAR_STARTING.store(true, std::sync::atomic::Ordering::SeqCst);

    let result = ensure_sidecar_inner();

    SIDECAR_STARTING.store(false, std::sync::atomic::Ordering::SeqCst);
    result
}

fn ensure_sidecar_inner() -> Result<(), String> {
    let exe = find_sidecar_exe().ok_or_else(|| {
        "Sidecar executable not found. Build hwmon-sidecar first with: cd hwmon-sidecar && dotnet publish -c Release -o ../src-tauri/binaries/"
            .to_string()
    })?;

    let mut last_err = String::new();
    for attempt in 1..=SIDECAR_MAX_ATTEMPTS {
        match spawn_sidecar_once(&exe, attempt) {
            Ok(child) => {
                eprintln!("[HWDash] Sidecar ready (PID: {})", child.id());
                *SIDECAR_CHILD.lock().unwrap() = Some(child);
                return Ok(());
            }
            Err(e) => {
                eprintln!(
                    "[HWDash] Sidecar start attempt {attempt}/{SIDECAR_MAX_ATTEMPTS} failed: {e}"
                );
                last_err = e;
                if attempt < SIDECAR_MAX_ATTEMPTS {
                    std::thread::sleep(SIDECAR_RETRY_DELAY);
                }
            }
        }
    }

    Err(format!(
        "sidecar failed to start after {SIDECAR_MAX_ATTEMPTS} attempts: {last_err}"
    ))
}

/// 单次启动尝试:拉起进程 → 等它的 "READY" 就绪信号 → 成功则返回子进程句柄。
fn spawn_sidecar_once(exe: &std::path::Path, attempt: u32) -> Result<std::process::Child, String> {
    eprintln!(
        "[HWDash] Starting sidecar (attempt {attempt}): {}",
        exe.display()
    );

    #[cfg(windows)]
    use std::os::windows::process::CommandExt;

    #[cfg(windows)]
    let mut child = std::process::Command::new(exe)
        // 把本进程 PID 传给 sidecar:它据此盯住本进程,一旦本进程消失就自行退出,
        // 避免本进程被强杀/崩溃时 sidecar 变成孤儿。
        .arg(format!("--parent-pid={}", std::process::id()))
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .stdout(std::process::Stdio::piped())
        // 🔴 stderr 以前是 Stdio::null() —— sidecar 所有诊断信息(启动失败、
        //    传感器读不到、慢操作埋点、异常堆栈)全被丢掉,一旦出问题毫无线索。
        //    现在转存到 exe 同目录的 hwdash-sidecar.err.log。
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn sidecar: {e}"))?;

    #[cfg(not(windows))]
    let mut child = std::process::Command::new(exe)
        .arg(format!("--parent-pid={}", std::process::id()))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn sidecar: {e}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "sidecar stdout pipe unavailable".to_string())?;

    // stderr 也要一直读到进程结束 —— 读端提前关闭的话,sidecar 再往 stderr 写
    // 会拿到 EPIPE,同样可能把 sidecar 卡死。
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "sidecar stderr pipe unavailable".to_string())?;

    // stderr 转存到日志文件:sidecar 自己也会写 hwdash-sidecar.log,
    // 这个是 Rust 侧的兜底副本 —— 万一 sidecar 自己写不了文件,这里还有一份。
    {
        let log_path = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("hwdash-sidecar.err.log")));
        if let Some(path) = log_path {
            std::thread::spawn(move || {
                use std::io::{BufRead, Write};

                // 🔴 日志上限:sidecar 自己的 hwdash-sidecar.log 有 2MB 上限,
                //   这个兜底副本原来没有 —— 长期运行会无限增长撑爆磁盘。
                //   现在同样限制:超过 2MB 就清空重写(不做轮转,免得留一堆文件)。
                const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

                let open_append = || {
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                };

                let mut out = match open_append() {
                    Ok(f) => f,
                    Err(_) => {
                        // 落不了盘就把 stderr 丢进本进程的控制台,总比全丢好。
                        let reader = std::io::BufReader::new(stderr);
                        for line in reader.lines().map_while(Result::ok) {
                            eprintln!("[sidecar] {line}");
                        }
                        return;
                    }
                };

                let reader = std::io::BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    // 超限就截断重开。检查放在**写入前** —— 不重新读 stderr
                    // (那会丢数据),当前这一行直接写进新文件。
                    if std::fs::metadata(&path)
                        .map(|m| m.len() > MAX_LOG_BYTES)
                        .unwrap_or(false)
                    {
                        drop(out);
                        let _ = std::fs::write(&path, b"");
                        out = match open_append() {
                            Ok(f) => f,
                            Err(_) => {
                                // 清空后打不开就退回控制台,别静默丢数据。
                                // (reader 已被 lines() 消费,剩下的行读不到了 ——
                                //  这种情况下"丢日志"比"崩进程"好。)
                                eprintln!("[sidecar] {line}");
                                return;
                            }
                        };
                    }
                    let _ = writeln!(out, "{line}");
                    let _ = out.flush();
                }
            });
        } else {
            // 拿不到 exe 路径就直接丢弃读端,让 sidecar 的 stderr 变成 null。
            std::thread::spawn(move || {
                use std::io::BufRead;
                let reader = std::io::BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    eprintln!("[sidecar] {line}");
                }
            });
        }
    }

    // 后台线程持续读 sidecar 的 stdout:
    //   ① 读到 "READY" 就发信号,表示监听已就绪;
    //   ② 必须一直读到进程结束 —— 读端提前关闭的话,sidecar 再往 stdout 写会拿到 EPIPE,
    //      而且管道缓冲区写满会把 sidecar 卡死。
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    std::thread::spawn(move || {
        use std::io::BufRead;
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
            // 进程结束或读出错,始终没等到 READY
            let _ = tx.send(false);
        }
    });

    match rx.recv_timeout(SIDECAR_READY_TIMEOUT) {
        Ok(true) => Ok(child),
        Ok(false) | Err(_) => {
            // 提前退出(端口被占等)或超时:两种情况都杀掉重来
            let status = child.try_wait().ok().flatten();
            let _ = child.kill();
            let _ = child.wait();
            Err(match status {
                Some(s) => {
                    format!(
                        "sidecar exited early ({s}), port may still be held by a previous instance"
                    )
                }
                None => format!("sidecar did not report READY within {SIDECAR_READY_TIMEOUT:?}"),
            })
        }
    }
}

#[cfg(test)]
mod widget_layout_tests {
    use super::{
        attached_widget_geometry, attached_widget_size_on_drop, centered_widget_outer_x,
        centered_widget_x,
    };
    use crate::widget_window_state::WidgetWindowBounds;
    use tauri::{PhysicalPosition, PhysicalSize};

    fn widget_bounds() -> WidgetWindowBounds {
        WidgetWindowBounds {
            x: 0,
            y: 0,
            width: 600,
            height: 150,
            monitor_name: None,
            offset_x: 0,
            offset_y: 300,
            zoom: 1.0,
            attached_to_main: true,
            attached_offset_y: 300,
            attached_width_ratio: Some(0.5),
            attached_height_ratio: Some(0.25),
            attached_main_height: Some(800),
            attached_offset_y_ratio: Some(0.5),
        }
    }

    #[test]
    fn attached_widget_is_centered_horizontally_in_main_window() {
        assert_eq!(centered_widget_x(100, 800, 300), 350);
    }

    #[test]
    fn wider_widget_is_centered_across_main_window_edges() {
        assert_eq!(centered_widget_x(100, 300, 500), 0);
    }

    #[test]
    fn centered_client_area_accounts_for_invisible_window_inset() {
        assert_eq!(centered_widget_outer_x(200, 230, 230, 8), 192);
    }

    #[test]
    fn attached_widget_scales_width_height_and_offset_with_main_window() {
        let (position, size) = attached_widget_geometry(
            PhysicalPosition::new(-640, 100),
            PhysicalSize::new(1200, 800),
            PhysicalSize::new(1184, 784),
            PhysicalPosition::new(-620, 100),
            PhysicalSize::new(1160, 800),
            &widget_bounds(),
        );

        assert_eq!(size, PhysicalSize::new(580, 196));
        assert_eq!(position, PhysicalPosition::new(-330, 500));
    }

    #[test]
    fn dropping_widget_fills_main_width_and_keeps_card_height() {
        assert_eq!(
            attached_widget_size_on_drop(248, PhysicalSize::new(220, 84),),
            PhysicalSize::new(248, 84),
        );
    }

    #[test]
    fn attached_widget_uses_full_main_width_after_resize() {
        let mut bounds = widget_bounds();
        bounds.attached_width_ratio = Some(1.0);

        let (position, size) = attached_widget_geometry(
            PhysicalPosition::new(1600, -900),
            PhysicalSize::new(300, 1000),
            PhysicalSize::new(284, 984),
            PhysicalPosition::new(1608, -900),
            PhysicalSize::new(284, 1000),
            &bounds,
        );

        assert_eq!(size.width, 284);
        assert_eq!(size.height, 246);
        assert_eq!(position.x, 1608);
    }

    #[test]
    fn legacy_attachment_keeps_saved_client_height_until_rebased() {
        let mut bounds = widget_bounds();
        bounds.attached_main_height = None;
        bounds.height = 150;

        let (_, size) = attached_widget_geometry(
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(300, 1000),
            PhysicalSize::new(284, 984),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(284, 250),
            &bounds,
        );

        assert_eq!(size.height, 150);
    }
}

/// 杀死 sidecar 子进程
fn kill_sidecar() {
    // 🔴 先停 ETW 会话,再杀进程。
    //
    //   顺序很重要:sidecar 里注册了 `AppDomain.ProcessExit` 钩子来停 ETW 会话,
    //   但 Rust 侧用的是 `child.kill()` —— 那是 TerminateProcess **强杀**,
    //   .NET 运行时根本来不及跑 ProcessExit,**ETW 会话就变成孤儿**:
    //   内核里一个永久空转的采集器(本机实际发生过,日志显示已丢 283 万事件),
    //   症状是"系统每隔一段时间整体卡一分多钟"。
    //
    //   所以这里在强杀之前显式 logman stop,把会话收干净。
    //   (sidecar 正常退出路径自己也会停一次,这里停两次是幂等的。)
    stop_etw_session();

    if let Ok(mut guard) = SIDECAR_CHILD.lock() {
        if let Some(mut child) = guard.take() {
            let pid = child.id();
            eprintln!("[HWDash] Stopping sidecar (PID: {pid})");
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// ETW 会话名(必须与 sidecar 里的常量一致)。
const SIDECAR_ETW_SESSION: &str = "hwdash-fps";

/// sidecar 子进程的状态(用于守护线程判断要不要重启)。
enum ChildState {
    /// 已退出,带退出码
    Exited(i32),
    /// 状态未知(句柄异常 / 没有句柄)
    Unknown,
}

/// 启动 sidecar 守护线程:sidecar 死了就自动拉起来。
///
/// 🔴 为什么需要:
///   sidecar 是个独立进程,可能因为各种原因死掉(端口被占、
///   未捕获异常、被人为结束……)。而 `ensure_sidecar()` 只在 setup() 里调一次,
///   **一旦 sidecar 死了,面板就永久空白,而且没有任何补救**。
///
///   这层守护让面板能自愈:sidecar 一死,几秒内自动重启,
///   用户最多看到几秒空窗,而不是永久失效。
///
/// 守护线程每 2 秒检查一次(用 try_wait 探测,非阻塞)。
/// 重启有退避:连续失败时逐次拉长间隔,避免疯狂重启刷屏。
fn spawn_sidecar_watchdog() {
    std::thread::spawn(|| {
        let mut consecutive_failures = 0u32;

        loop {
            std::thread::sleep(Duration::from_secs(2));

            // 🔴 sidecar 正在启动中 ⇒ 什么都别做。
            //   启动要等 READY(最长 10 秒),期间 SIDECAR_CHILD 是 None,
            //   不判断就会误判成「sidecar 死了」→ 并发启动 → 端口冲突。
            if SIDECAR_STARTING.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }

            // 检查子进程是否还活着
            let status = {
                let mut guard = match SIDECAR_CHILD.lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                match guard.as_mut() {
                    Some(child) => match child.try_wait() {
                        // 还在跑
                        Ok(None) => None,
                        // 已经退出了,拿到退出状态
                        Ok(Some(exit)) => Some(ChildState::Exited(exit.code().unwrap_or(-1))),
                        // try_wait 失败(句柄有问题)—— 当成需要重启
                        Err(_) => Some(ChildState::Unknown),
                    },
                    // 没有子进程句柄(还没起来 或 已被清理)→ 需要拉起
                    None => Some(ChildState::Unknown),
                }
            };

            match status {
                // 还活着,重置失败计数
                None => {
                    consecutive_failures = 0;
                }
                // 已经退出了 → 重启
                Some(exit) => {
                    // 退出的那个要先把句柄清掉,否则 ensure_sidecar 起不来
                    if let Ok(mut guard) = SIDECAR_CHILD.lock() {
                        let _ = guard.take();
                    }
                    // 退避:连续失败越多,间隔越长(2s → 4s → 8s → 封顶 30s)
                    let backoff = match consecutive_failures {
                        0 => 0,
                        1 => 2,
                        2 => 4,
                        3 => 8,
                        _ => 30,
                    };
                    if backoff > 0 {
                        std::thread::sleep(Duration::from_secs(backoff));
                    }

                    eprintln!(
                        "[HWDash] sidecar exited ({}), restarting…",
                        match &exit {
                            ChildState::Exited(code) => format!("code {code}"),
                            ChildState::Unknown => "unknown".to_string(),
                        }
                    );

                    match ensure_sidecar() {
                        Ok(()) => {
                            eprintln!("[HWDash] sidecar restarted successfully");
                            consecutive_failures = 0;
                        }
                        Err(e) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            eprintln!(
                                "[HWDash] sidecar restart failed (attempt {}): {e}",
                                consecutive_failures + 1
                            );
                        }
                    }
                }
            }
        }
    });
}

/// 停止 sidecar 创建的 ETW 会话。
///
/// sidecar 用 PresentMon 抓帧,PresentMon 会开一个 ETW 会话。
/// 进程被强杀时这个会话停不掉,会变成永久空转的内核采集器。
/// 这里显式停一次,保证不留孤儿。
fn stop_etw_session() {
    use std::process::{Command, Stdio};

    let result = Command::new("logman.exe")
        .args(["stop", SIDECAR_ETW_SESSION, "-ets"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match result {
        Ok(status) if status.success() => {
            eprintln!("[HWDash] Stopped ETW session '{SIDECAR_ETW_SESSION}'");
        }
        // 会话不存在是正常情况(PresentMon 没起来过),不用报错。
        Ok(_) => {}
        Err(e) => {
            eprintln!("[HWDash] ETW session cleanup failed: {e}");
        }
    }
}

// ─── Tauri 命令 ───────────────────────────────────────

/// 慢请求阈值(毫秒):超过就记一条日志,用来定位 freeze。
const SLOW_REQUEST_MS: u128 = 500;

/// 记录一次请求耗时。慢请求才记,免得日志被正常请求刷屏。
fn log_request_duration(label: &str, started: std::time::Instant) {
    let ms = started.elapsed().as_millis();
    if ms >= SLOW_REQUEST_MS {
        eprintln!("[HWDash] SLOW {ms}ms: {label}");
    }
}

#[tauri::command]
async fn get_hardware_data() -> Result<HashMap<String, String>, String> {
    let started = std::time::Instant::now();
    let client = hardware_client();

    match client.get(SIDECAR_URL).send().await {
        Ok(resp) => {
            let data: HashMap<String, String> = resp
                .json()
                .await
                .map_err(|e| format!("Sidecar JSON error: {e}"))?;
            log_request_duration("get_hardware_data", started);
            Ok(data)
        }
        Err(e) => {
            // 🔴 连接失败就**立刻**返回,不要 sleep 后重试。
            //
            //   以前这里是「等 500ms 再试一次」,而 reqwest 的超时是 3~5 秒,
            //   所以每次失败要拖 3.5~5.5 秒。前端 500ms 轮询一次,
            //   sidecar 启动那 7 秒里会堆积十几个这样的请求,
            //   每个返回都触发一次 React 重渲染 —— **面板看上去就是冻住了**。
            //
            //   现在:失败就失败,前端下一拍(500ms 后)自然会再试。
            //   sidecar 起来后数据自动补上,不需要在这里等。
            log_request_duration("get_hardware_data (error)", started);
            Err(format!(
                "Hardware monitor not available. Is the sidecar running? ({e})"
            ))
        }
    }
}

#[tauri::command]
async fn check_sidecar_status() -> Result<String, String> {
    let client = hardware_client();

    match client.get("http://localhost:7453/health").send().await {
        Ok(_) => Ok("Connected".to_string()),
        Err(e) => Err(format!("Sidecar not reachable: {e}")),
    }
}

/// 前端诊断日志的落盘路径。
///
/// 与 settings.json / window-state.json 同策略:exe 同目录,不写 AppData。
fn diagnostic_log_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("hwdash-webview.log")))
        .unwrap_or_else(|| std::path::PathBuf::from("hwdash-webview.log"))
}

/// 写一条前端诊断日志。
///
/// 🔴 面板 freeze 的时候后端日志看不到任何线索 —— 采集正常、接口正常,
///    但界面就是不动。必须从 webview 这一侧记录,所以有这个命令。
///
/// 日志文件上限 2MB,超了从头覆盖(不留一堆碎片文件)。
#[tauri::command]
async fn write_diagnostic(level: String, message: String) -> Result<(), String> {
    use std::io::Write;

    let path = diagnostic_log_path();
    let line = format!("[{}] [{}] {}\n", chrono_like_timestamp(), level, message);

    // 同步文件写:每条一行、几百字节,量级完全不构成负担。
    // 用 append 模式 + 打开时检查大小,避免频繁读文件判断。
    let result = (|| -> std::io::Result<()> {
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > 2 * 1024 * 1024 {
                let _ = std::fs::write(&path, "");
            }
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        f.write_all(line.as_bytes())?;
        f.flush()?;
        Ok(())
    })();

    result.map_err(|e| e.to_string())
}

/// 生成 `YYYY-MM-DD HH:mm:ss.fff` 形式的时间戳(不引 chrono 依赖)。
fn chrono_like_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    let days = secs / 86400;
    let tod = secs % 86400;

    // 民用日期转换(Howard Hinnant 算法)
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        y,
        m,
        d,
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60,
        millis
    )
}

/// 手动刷新机械盘(HDD)后返回最新完整数据。
///
/// HDD 运行期永不自动 Update(`HddRefreshInterval = TimeSpan.Zero`,避免磁头被
/// 周期性惊醒),所以硬盘卡片上的温度和读写速率会一直是启动预热时读到的旧值。
/// 用户双击硬盘卡片时前端调这里 → sidecar 强制读一次 HDD → 立刻返回全量数据。
///
/// 为什么不让前端直接 fetch sidecar:CSP 的 connect-src 只放行 'self' / ipc,
/// webview 里 fetch localhost:7453 会被直接拦掉(双击没反应就是这么来的)。
#[tauri::command]
async fn refresh_hdds() -> Result<HashMap<String, String>, String> {
    let started = std::time::Instant::now();
    let client = hdd_refresh_client();

    let resp = client
        .get("http://localhost:7453/api/hdd-refresh")
        .send()
        .await
        .map_err(|e| format!("HDD refresh request failed: {e}"))?;

    let data = resp
        .json::<HashMap<String, String>>()
        .await
        .map_err(|e| format!("HDD refresh JSON error: {e}"))?;

    // 手动刷盘必然是慢操作(SMART 读盘),每次都记一笔,便于日后追查。
    log_request_duration("refresh_hdds", started);
    Ok(data)
}

/// 腾讯天气 weather_code -> 图标
fn tencent_weather_icon(code: &str) -> &'static str {
    match code {
        "00" => "☀",                                                  // 晴
        "01" => "⛅",                                                 // 多云
        "02" => "☁",                                                  // 阴
        "03" | "21" | "22" | "23" | "24" | "25" => "🌦",               // 阵雨 / 小到中雨…
        "04" | "05" => "⛈",                                           // 雷阵雨(伴冰雹)
        "06" => "🌨",                                                  // 雨夹雪
        "07" | "08" | "09" | "10" | "11" | "12" => "🌧",               // 小雨 ~ 特大暴雨
        "13" | "14" | "15" | "16" | "17" | "26" | "27" | "28" => "❄", // 阵雪 ~ 大到暴雪
        "18" | "53" => "🌫",                                           // 雾 / 霾
        "19" => "🌧",                                                  // 冻雨
        "20" | "29" | "30" | "31" => "🌪",                             // 沙尘暴 / 浮尘 / 扬沙
        _ => "☁",
    }
}

#[tauri::command]
async fn get_weather(province: String, city: String) -> Result<String, String> {
    let cache_key = (province.clone(), city.clone());

    if let Ok(guard) = WEATHER_CACHE.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.key == cache_key && entry.fetched_at.elapsed() < WEATHER_TTL {
                return Ok(entry.value.clone());
            }
        }
    }

    let client = weather_client();

    // 腾讯天气:国内可直连、免 key、返回 JSON。必须同时给 province + city 才有数据。
    let body = client
        .get("https://wis.qq.com/weather/common")
        .query(&[
            ("source", "pc"),
            ("weather_type", "observe"),
            ("province", province.as_str()),
            ("city", city.as_str()),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    let json: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let observe = &json["data"]["observe"];
    let degree = observe["degree"].as_str().unwrap_or("");
    let code = observe["weather_code"].as_str().unwrap_or("");

    if degree.is_empty() {
        return Err(format!(
            "Weather source returned empty data for {province}/{city}"
        ));
    }

    let result = format!("{}|{}°C", tencent_weather_icon(code), degree);

    if let Ok(mut guard) = WEATHER_CACHE.lock() {
        *guard = Some(WeatherEntry {
            key: cache_key,
            fetched_at: std::time::Instant::now(),
            value: result.clone(),
        });
    }

    Ok(result)
}

// ─── 应用入口 ─────────────────────────────────────────

/// 前端首帧渲染完成后调用：把主窗口显示出来。
///
/// 配合建窗时的 `.visible(false)`：先让页面在"暗处"把首帧渲染好，
/// 再让窗口可见 —— DWM 拿到的第一帧就是有内容的，不会全透明。
#[tauri::command]
fn show_main_window(window: tauri::WebviewWindow) {
    let _ = window.show();
}

#[derive(Clone, Copy)]
struct WidgetWindowSpec {
    id: &'static str,
    title: &'static str,
}

fn widget_window_spec(id: &str) -> Option<WidgetWindowSpec> {
    Some(match id {
        "cpu" => WidgetWindowSpec {
            id: "cpu",
            title: "CPU",
        },
        "gpu" => WidgetWindowSpec {
            id: "gpu",
            title: "GPU",
        },
        "system" => WidgetWindowSpec {
            id: "system",
            title: "System",
        },
        "memory" => WidgetWindowSpec {
            id: "memory",
            title: "Memory",
        },
        "network" => WidgetWindowSpec {
            id: "network",
            title: "Network",
        },
        "storage" => WidgetWindowSpec {
            id: "storage",
            title: "Storage",
        },
        "frames" => WidgetWindowSpec {
            id: "frames",
            title: "Frame Metrics",
        },
        "uptime" => WidgetWindowSpec {
            id: "uptime",
            title: "Uptime",
        },
        _ => return None,
    })
}

fn default_widget_position<R: Runtime>(app: &tauri::AppHandle<R>) -> PhysicalPosition<i32> {
    if let Some(main_window) = app.get_webview_window("main") {
        if let Ok(position) = main_window.outer_position() {
            return PhysicalPosition::new(position.x + 36, position.y + 36);
        }
    }

    app.primary_monitor()
        .ok()
        .flatten()
        .map(|monitor| {
            let position = monitor.position();
            PhysicalPosition::new(position.x + 36, position.y + 36)
        })
        .unwrap_or_else(|| PhysicalPosition::new(36, 36))
}

fn monitor_for_position(monitors: &[Monitor], position: PhysicalPosition<i32>) -> Option<&Monitor> {
    monitors.iter().find(|monitor| {
        let origin = monitor.position();
        let size = monitor.size();
        position.x >= origin.x
            && position.x < origin.x + size.width as i32
            && position.y >= origin.y
            && position.y < origin.y + size.height as i32
    })
}

fn centered_widget_x(main_x: i32, main_width: u32, widget_width: u32) -> i32 {
    main_x + (main_width as i32 - widget_width as i32) / 2
}

fn centered_widget_outer_x(
    card_area_x: i32,
    card_area_width: u32,
    widget_client_width: u32,
    client_inset_x: i32,
) -> i32 {
    centered_widget_x(card_area_x, card_area_width, widget_client_width) - client_inset_x
}

fn valid_dimension_ratio(ratio: Option<f64>) -> Option<f64> {
    ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0)
}

fn dimension_ratio(ratio: Option<f64>, main_dimension: u32, widget_dimension: u32) -> f64 {
    valid_dimension_ratio(ratio)
        .unwrap_or_else(|| widget_dimension.max(1) as f64 / main_dimension.max(1) as f64)
}

fn scale_dimension(main_dimension: u32, ratio: f64) -> u32 {
    (main_dimension.max(1) as f64 * ratio)
        .round()
        .clamp(1.0, u32::MAX as f64) as u32
}

fn attached_offset_y(bounds: &widget_window_state::WidgetWindowBounds, main_height: u32) -> i32 {
    let ratio = bounds
        .attached_offset_y_ratio
        .filter(|ratio| ratio.is_finite())
        .unwrap_or_else(|| bounds.attached_offset_y as f64 / main_height.max(1) as f64);
    (main_height.max(1) as f64 * ratio)
        .round()
        .clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

fn attached_widget_geometry(
    main_position: PhysicalPosition<i32>,
    main_outer_size: PhysicalSize<u32>,
    main_inner_size: PhysicalSize<u32>,
    card_area_position: PhysicalPosition<i32>,
    card_area_size: PhysicalSize<u32>,
    bounds: &widget_window_state::WidgetWindowBounds,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let width_ratio = dimension_ratio(
        bounds.attached_width_ratio,
        card_area_size.width,
        bounds.width,
    );
    let height_ratio = dimension_ratio(
        bounds.attached_height_ratio,
        main_inner_size.height,
        bounds.height,
    );
    let height = if bounds.attached_main_height.is_some() {
        scale_dimension(main_inner_size.height, height_ratio)
    } else {
        bounds.height.max(1)
    };
    let size = PhysicalSize::new(scale_dimension(card_area_size.width, width_ratio), height);
    let y = main_position
        .y
        .saturating_add(attached_offset_y(bounds, main_outer_size.height));
    (
        PhysicalPosition::new(
            card_area_position.x + (card_area_size.width as i32 - size.width as i32) / 2,
            y,
        ),
        size,
    )
}

fn main_card_area_geometry<R: Runtime>(
    main: &WebviewWindow<R>,
    main_position: PhysicalPosition<i32>,
    main_size: PhysicalSize<u32>,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let inner_position = main.inner_position().unwrap_or(main_position);
    let inner_size = main.inner_size().unwrap_or(main_size);
    let measured_area = MAIN_CARD_AREA
        .lock()
        .ok()
        .and_then(|area| *area)
        .filter(|area| {
            area.left >= 0
                && area.width > 0
                && (area.left as u32) < inner_size.width
                && area.width <= inner_size.width.saturating_sub(area.left as u32)
        });
    let (left, width) = measured_area.map_or_else(
        || {
            let scale_factor = main.scale_factor().unwrap_or(1.0).max(0.5);
            let zoom = settings::read_settings().zoom;
            let viewport_width = inner_size.width as f64 / scale_factor;
            let padding = if viewport_width <= MAIN_CARD_NARROW_BREAKPOINT {
                MAIN_CARD_NARROW_HORIZONTAL_INSET
            } else {
                MAIN_CARD_HORIZONTAL_INSET
            };
            let inset = (padding * zoom * scale_factor).round().max(0.0) as u32;
            let left = inset.min(inner_size.width.saturating_sub(1));
            let width = inner_size
                .width
                .saturating_sub(left.saturating_add(inset))
                .max(1);
            (left as i32, width)
        },
        |area| (area.left, area.width),
    );
    (
        PhysicalPosition::new(inner_position.x.saturating_add(left), main_position.y),
        PhysicalSize::new(width, main_size.height.max(1)),
    )
}

fn schedule_attached_widget_resize(app: tauri::AppHandle) {
    let ticket = ATTACHED_WIDGET_SYNC_TICKET.fetch_add(1, Ordering::SeqCst) + 1;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(75)).await;
        if ATTACHED_WIDGET_SYNC_TICKET.load(Ordering::SeqCst) == ticket {
            sync_attached_widgets(&app, true);
        }
    });
}

fn attached_widget_size_on_drop(
    card_area_width: u32,
    widget_size: PhysicalSize<u32>,
) -> PhysicalSize<u32> {
    PhysicalSize::new(card_area_width.max(1), widget_size.height.max(1))
}

fn create_widget_window<R: Runtime>(
    app: &tauri::AppHandle<R>,
    id: &str,
    mut saved_bounds: Option<widget_window_state::WidgetWindowBounds>,
) -> Result<(), String> {
    let spec = widget_window_spec(id).ok_or_else(|| format!("Unknown widget: {id}"))?;
    let label = format!("widget-{}", spec.id);

    if let Some(bounds) = saved_bounds
        .as_mut()
        .filter(|bounds| bounds.attached_to_main && bounds.attached_width_ratio != Some(1.0))
    {
        if let Some(main) = app.get_webview_window("main") {
            if let (Ok(main_outer_size), Ok(main_inner_size)) =
                (main.outer_size(), main.inner_size())
            {
                let height_ratio = if bounds.attached_main_height.is_some() {
                    dimension_ratio(
                        bounds.attached_height_ratio,
                        main_inner_size.height,
                        bounds.height,
                    )
                } else {
                    bounds.height.max(1) as f64 / main_inner_size.height.max(1) as f64
                };
                let offset_y_ratio = bounds
                    .attached_offset_y_ratio
                    .filter(|ratio| ratio.is_finite())
                    .unwrap_or_else(|| {
                        bounds.attached_offset_y as f64 / main_outer_size.height.max(1) as f64
                    });
                widget_window_state::attach_to_main(
                    spec.id,
                    bounds.attached_offset_y,
                    1.0,
                    height_ratio,
                    offset_y_ratio,
                    main_inner_size.height,
                );
                bounds.attached_width_ratio = Some(1.0);
                bounds.attached_height_ratio = Some(height_ratio);
                bounds.attached_offset_y_ratio = Some(offset_y_ratio);
            }
        }
    }

    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.show();
        let _ = existing.set_focus();
        #[cfg(windows)]
        {
            if widget_window_state::all()
                .get(spec.id)
                .is_some_and(|bounds| bounds.attached_to_main)
            {
                if let Some(main) = app.get_webview_window("main") {
                    set_widget_owner(&existing, Some(&main))?;
                }
            }
        }
        return Ok(());
    }

    let attached_to_main = saved_bounds
        .as_ref()
        .is_some_and(|bounds| bounds.attached_to_main);
    let attached_geometry = if attached_to_main {
        saved_bounds.as_ref().and_then(|bounds| {
            let main = app.get_webview_window("main")?;
            let position = main.outer_position().ok()?;
            let outer_size = main.outer_size().ok()?;
            let inner_size = main.inner_size().ok()?;
            let (card_area_position, card_area_size) =
                main_card_area_geometry(&main, position, outer_size);
            Some(attached_widget_geometry(
                position,
                outer_size,
                inner_size,
                card_area_position,
                card_area_size,
                bounds,
            ))
        })
    } else {
        None
    };
    let width = attached_geometry
        .as_ref()
        .map_or_else(
            || {
                saved_bounds
                    .as_ref()
                    .map_or(WIDGET_DEFAULT_WIDTH, |bounds| bounds.width)
            },
            |(_, size)| size.width,
        )
        .max(WIDGET_MIN_WIDTH);
    let height = attached_geometry
        .as_ref()
        .map_or_else(
            || {
                saved_bounds
                    .as_ref()
                    .map_or(WIDGET_DEFAULT_HEIGHT, |bounds| bounds.height)
            },
            |(_, size)| size.height,
        )
        .max(WIDGET_MIN_HEIGHT);
    let attached_position = attached_geometry.map(|(position, _)| position);
    let position = attached_position
        .or_else(|| {
            saved_bounds
                .as_ref()
                .and_then(|bounds| widget_window_state::resolve_position(app, bounds))
        })
        .unwrap_or_else(|| default_widget_position(app));
    let monitors = app.available_monitors().unwrap_or_default();
    let scale_factor = monitor_for_position(&monitors, position)
        .map_or(1.0, Monitor::scale_factor)
        .max(1.0);

    let mut builder = WebviewWindowBuilder::new(
        app,
        &label,
        WebviewUrl::App(format!("index.html?widget={}", spec.id).into()),
    )
    .title(format!("HWDash · {}", spec.title))
    .position(
        position.x as f64 / scale_factor,
        position.y as f64 / scale_factor,
    )
    .inner_size(width as f64 / scale_factor, height as f64 / scale_factor)
    .min_inner_size(
        WIDGET_MIN_WIDTH as f64 / scale_factor,
        WIDGET_MIN_HEIGHT as f64 / scale_factor,
    )
    .resizable(true)
    .decorations(false)
    .transparent(true)
    .always_on_top(false)
    .skip_taskbar(true)
    .visible(false)
    .focused(false);

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            builder = builder.data_directory(dir.join("webview-data"));
        }
    }

    let window = builder.build().map_err(|error| error.to_string())?;
    let _ = window.set_position(position);
    window
        .set_size(PhysicalSize::new(width, height))
        .map_err(|error| error.to_string())?;
    if let Some(content_position) = attached_position {
        if let (Ok(outer_position), Ok(inner_position)) =
            (window.outer_position(), window.inner_position())
        {
            let frame_inset_x = inner_position.x.saturating_sub(outer_position.x);
            let _ = window.set_position(PhysicalPosition::new(
                content_position.x.saturating_sub(frame_inset_x),
                outer_position.y,
            ));
        }
    }

    let monitor = window.current_monitor().ok().flatten();
    if let (Ok(actual_position), Ok(actual_size)) = (window.outer_position(), window.inner_size()) {
        widget_window_state::record(spec.id, actual_position, actual_size, monitor);
        widget_window_state::flush();
    }

    #[cfg(windows)]
    {
        if attached_to_main {
            if let Some(main) = app.get_webview_window("main") {
                set_widget_owner(&window, Some(&main))?;
            }
        }
    }

    let fallback_window = window.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(8));
        if !fallback_window.is_visible().unwrap_or(true) {
            let _ = fallback_window.show();
        }
    });

    Ok(())
}

#[tauri::command]
async fn open_widget_window(
    app: tauri::AppHandle,
    widget: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<(), String> {
    if widget_window_spec(&widget).is_none() {
        return Err(format!("Unknown widget: {widget}"));
    }

    let bounds = widget_window_state::WidgetWindowBounds {
        x,
        y,
        width,
        height,
        monitor_name: None,
        offset_x: 0,
        offset_y: 0,
        zoom: 1.0,
        attached_to_main: false,
        attached_offset_y: 0,
        attached_width_ratio: None,
        attached_height_ratio: None,
        attached_main_height: None,
        attached_offset_y_ratio: None,
    };
    tauri::async_runtime::spawn_blocking(move || {
        create_widget_window(&app, &widget, Some(bounds))?;
        announce_widget_windows(&app);
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
fn move_widget_window(app: tauri::AppHandle, widget: String, x: i32, y: i32) -> Result<(), String> {
    if widget_window_spec(&widget).is_none() {
        return Err(format!("Unknown widget: {widget}"));
    }
    let window = app
        .get_webview_window(&format!("widget-{widget}"))
        .ok_or_else(|| format!("Widget window {widget} is not open"))?;
    if widget_window_state::all()
        .get(&widget)
        .is_some_and(|bounds| bounds.attached_to_main)
    {
        detach_widget_from_main(&window)?;
    }
    window
        .set_position(PhysicalPosition::new(x, y))
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn finish_widget_drag(
    app: tauri::AppHandle,
    widget: String,
    x: i32,
    y: i32,
    cursor_x: i32,
    cursor_y: i32,
) -> Result<(), String> {
    if widget_window_spec(&widget).is_none() {
        return Err(format!("Unknown widget: {widget}"));
    }
    let window = app
        .get_webview_window(&format!("widget-{widget}"))
        .ok_or_else(|| format!("Widget window {widget} is not open"))?;
    window
        .set_position(PhysicalPosition::new(x, y))
        .map_err(|error| error.to_string())?;
    if widget_drop_targets_main(
        &app,
        &window,
        PhysicalPosition::new(x, y),
        PhysicalPosition::new(cursor_x, cursor_y),
    ) {
        attach_widget_to_main(&app, &window)?;
        window.set_focus().map_err(|error| error.to_string())?;
    } else if widget_window_state::all()
        .get(&widget)
        .is_some_and(|bounds| bounds.attached_to_main)
    {
        detach_widget_from_main(&window)?;
    }
    Ok(())
}

#[tauri::command]
fn get_detached_widgets() -> Vec<String> {
    widget_window_state::list()
        .into_iter()
        .filter(|widget| widget_window_spec(widget).is_some())
        .collect()
}

#[tauri::command]
fn report_main_card_area(app: tauri::AppHandle, left: i32, width: u32) -> Result<(), String> {
    if left < 0 || width == 0 {
        return Err("Invalid main card area".to_string());
    }
    *MAIN_CARD_AREA.lock().map_err(|error| error.to_string())? = Some(MainCardArea { left, width });
    rebase_legacy_attached_widgets(&app);
    schedule_attached_widget_resize(app);
    Ok(())
}

#[tauri::command]
fn get_widget_zoom(window: WebviewWindow) -> f64 {
    window
        .label()
        .strip_prefix("widget-")
        .map(widget_window_state::zoom)
        .unwrap_or(1.0)
}

#[tauri::command]
fn set_widget_zoom(window: WebviewWindow, zoom: f64) -> Result<f64, String> {
    let widget = window
        .label()
        .strip_prefix("widget-")
        .ok_or_else(|| "Widget zoom is only available in a widget window".to_string())?;
    if widget_window_spec(widget).is_none() || !zoom.is_finite() {
        return Err("Invalid widget zoom".to_string());
    }

    let zoom = zoom.clamp(0.5, 2.0);
    widget_window_state::set_zoom(widget, zoom)?;
    Ok(zoom)
}

fn nearest_snap(value: i32, candidates: &[i32], threshold: i32) -> Option<i32> {
    candidates
        .iter()
        .copied()
        .min_by_key(|candidate| value.abs_diff(*candidate))
        .filter(|candidate| value.abs_diff(*candidate) <= threshold as u32)
}

fn snap_widget_window<R: Runtime>(window: &tauri::Window<R>) {
    if !window.label().starts_with("widget-") {
        return;
    }
    let Some(widget) = window.label().strip_prefix("widget-") else {
        return;
    };
    if widget_window_state::all()
        .get(widget)
        .is_some_and(|bounds| bounds.attached_to_main)
    {
        return;
    }

    let (Ok(position), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return;
    };
    let app = window.app_handle();
    let monitors = app.available_monitors().unwrap_or_default();
    let scale_factor = window
        .current_monitor()
        .ok()
        .flatten()
        .map_or(1.0, |monitor| monitor.scale_factor());
    let threshold = (18.0 * scale_factor).round() as i32;
    let width = size.width as i32;
    let height = size.height as i32;
    let mut x_candidates = Vec::new();
    let mut y_candidates = Vec::new();

    for monitor in monitors {
        let origin = monitor.position();
        let monitor_size = monitor.size();
        x_candidates.push(origin.x);
        x_candidates.push(origin.x + monitor_size.width as i32 - width);
        y_candidates.push(origin.y);
        y_candidates.push(origin.y + monitor_size.height as i32 - height);
    }

    for (label, other) in app.webview_windows() {
        if label == window.label() || !label.starts_with("widget-") {
            continue;
        }
        let (Ok(other_position), Ok(other_size)) = (other.outer_position(), other.outer_size())
        else {
            continue;
        };
        let other_right = other_position.x + other_size.width as i32;
        let other_bottom = other_position.y + other_size.height as i32;
        x_candidates.extend([
            other_position.x - width,
            other_position.x,
            other_right - width,
            other_right,
        ]);
        y_candidates.extend([
            other_position.y - height,
            other_position.y,
            other_bottom - height,
            other_bottom,
        ]);
    }

    let x = nearest_snap(position.x, &x_candidates, threshold).unwrap_or(position.x);
    let y = nearest_snap(position.y, &y_candidates, threshold).unwrap_or(position.y);
    if x != position.x || y != position.y {
        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
}

fn widget_drop_targets_main<R: Runtime>(
    app: &tauri::AppHandle<R>,
    window: &WebviewWindow<R>,
    widget_position: PhysicalPosition<i32>,
    cursor: PhysicalPosition<i32>,
) -> bool {
    let Some(main_window) = app.get_webview_window("main") else {
        return false;
    };
    if !main_window.is_visible().unwrap_or(false) {
        return false;
    }
    let (Ok(position), Ok(size), Ok(widget_size)) = (
        main_window.outer_position(),
        main_window.outer_size(),
        window.outer_size(),
    ) else {
        return false;
    };
    let threshold = (18.0 * main_window.scale_factor().unwrap_or(1.0)).round() as i32;
    let left = position.x.saturating_sub(threshold);
    let top = position.y.saturating_sub(threshold);
    let right = position
        .x
        .saturating_add(size.width as i32)
        .saturating_add(threshold);
    let bottom = position
        .y
        .saturating_add(size.height as i32)
        .saturating_add(threshold);
    let cursor_is_inside =
        cursor.x >= left && cursor.x <= right && cursor.y >= top && cursor.y <= bottom;
    let widget_overlaps = widget_position.x < right
        && widget_position.x.saturating_add(widget_size.width as i32) > left
        && widget_position.y < bottom
        && widget_position.y.saturating_add(widget_size.height as i32) > top;
    cursor_is_inside || widget_overlaps
}

#[cfg(windows)]
fn set_widget_owner<R: Runtime>(
    window: &WebviewWindow<R>,
    owner: Option<&WebviewWindow<R>>,
) -> Result<(), String> {
    let widget_handle = window.hwnd().map_err(|error| error.to_string())?;
    let owner_handle = match owner {
        Some(owner) => owner.hwnd().map_err(|error| error.to_string())?.0 as isize,
        None => 0,
    };

    unsafe {
        // Owned windows stay above their owner when it is activated or dragged.
        SetLastError(0);
        let previous_owner = SetWindowLongPtrW(widget_handle.0 as _, GWLP_HWNDPARENT, owner_handle);
        if previous_owner == 0 && GetLastError() != 0 {
            return Err(format!(
                "Could not set widget owner: {}",
                std::io::Error::last_os_error()
            ));
        }
        if SetWindowPos(
            widget_handle.0 as _,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        ) == 0
        {
            return Err(format!(
                "Could not raise widget window: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn sync_attached_widgets<R: Runtime>(app: &tauri::AppHandle<R>, resize_widgets: bool) {
    let Some(main) = app.get_webview_window("main") else {
        return;
    };
    let (Ok(main_position), Ok(main_outer_size), Ok(main_inner_size)) =
        (main.outer_position(), main.outer_size(), main.inner_size())
    else {
        return;
    };
    let (card_area_position, card_area_size) =
        main_card_area_geometry(&main, main_position, main_outer_size);

    for (widget_id, bounds) in widget_window_state::all() {
        if !bounds.attached_to_main {
            continue;
        }
        let Some(widget) = app.get_webview_window(&format!("widget-{widget_id}")) else {
            continue;
        };
        let attached_size = if resize_widgets {
            let width_ratio = dimension_ratio(
                bounds.attached_width_ratio,
                card_area_size.width,
                bounds.width,
            );
            let height_ratio = dimension_ratio(
                bounds.attached_height_ratio,
                main_inner_size.height,
                bounds.height,
            );
            let offset_y_ratio = bounds
                .attached_offset_y_ratio
                .filter(|ratio| ratio.is_finite())
                .unwrap_or_else(|| {
                    bounds.attached_offset_y as f64 / main_outer_size.height.max(1) as f64
                });
            if valid_dimension_ratio(bounds.attached_width_ratio).is_none()
                || valid_dimension_ratio(bounds.attached_height_ratio).is_none()
                || bounds
                    .attached_offset_y_ratio
                    .is_none_or(|ratio| !ratio.is_finite())
            {
                widget_window_state::attach_to_main(
                    &widget_id,
                    bounds.attached_offset_y,
                    width_ratio,
                    height_ratio,
                    offset_y_ratio,
                    main_inner_size.height,
                );
            }

            let mut size = attached_widget_geometry(
                main_position,
                main_outer_size,
                main_inner_size,
                card_area_position,
                card_area_size,
                &bounds,
            )
            .1;
            if bounds.attached_main_height.is_none() {
                if let Ok(current_size) = widget.inner_size() {
                    size.height = current_size.height.max(1);
                }
            }
            Some(size)
        } else {
            widget.inner_size().ok()
        };
        let Some(attached_size) = attached_size else {
            continue;
        };
        if resize_widgets && widget.inner_size().ok() != Some(attached_size) {
            if let Err(error) = widget.set_size(attached_size) {
                eprintln!("[HWDash] Could not resize attached {widget_id} window: {error}");
            }
        }
        let frame_inset_x = match (widget.outer_position(), widget.inner_position()) {
            (Ok(outer), Ok(inner)) => inner.x.saturating_sub(outer.x),
            _ => 0,
        };
        let position_x = centered_widget_outer_x(
            card_area_position.x,
            card_area_size.width,
            attached_size.width,
            frame_inset_x,
        );
        let position = PhysicalPosition::new(
            position_x,
            main_position
                .y
                .saturating_add(attached_offset_y(&bounds, main_outer_size.height)),
        );
        if widget.outer_position().ok() != Some(position) {
            if let Err(error) = widget.set_position(position) {
                eprintln!("[HWDash] Could not move attached {widget_id} window: {error}");
            }
        }
    }
}

fn rebase_legacy_attached_widgets<R: Runtime>(app: &tauri::AppHandle<R>) {
    let Some(main) = app.get_webview_window("main") else {
        return;
    };
    let (Ok(main_outer_size), Ok(main_inner_size)) = (main.outer_size(), main.inner_size()) else {
        return;
    };

    for (widget_id, bounds) in widget_window_state::all() {
        if !bounds.attached_to_main || bounds.attached_main_height.is_some() {
            continue;
        }
        let Some(widget) = app.get_webview_window(&format!("widget-{widget_id}")) else {
            continue;
        };
        let Ok(widget_size) = widget.inner_size() else {
            continue;
        };
        let height_ratio = widget_size.height.max(1) as f64 / main_inner_size.height.max(1) as f64;
        let offset_y_ratio = bounds
            .attached_offset_y_ratio
            .filter(|ratio| ratio.is_finite())
            .unwrap_or_else(|| {
                (bounds.attached_offset_y as f64) / main_outer_size.height.max(1) as f64
            });
        widget_window_state::attach_to_main(
            &widget_id,
            bounds.attached_offset_y,
            1.0,
            height_ratio,
            offset_y_ratio,
            main_inner_size.height,
        );
    }
}

fn attach_widget_to_main<R: Runtime>(
    app: &tauri::AppHandle<R>,
    window: &WebviewWindow<R>,
) -> Result<(), String> {
    let widget_id = window
        .label()
        .strip_prefix("widget-")
        .ok_or_else(|| "Only widget windows can attach to main".to_string())?;
    let main = app
        .get_webview_window("main")
        .ok_or_else(|| "Main window is unavailable".to_string())?;
    let main_position = main.outer_position().map_err(|error| error.to_string())?;
    let main_outer_size = main.outer_size().map_err(|error| error.to_string())?;
    let main_inner_size = main.inner_size().map_err(|error| error.to_string())?;
    let (card_area_position, card_area_size) =
        main_card_area_geometry(&main, main_position, main_outer_size);
    let widget_position = window.outer_position().map_err(|error| error.to_string())?;
    // set_size applies the client area size. Feeding it outer_size would add
    // the transparent window's shadow inset again every time the card reattaches.
    let widget_size = window.inner_size().map_err(|error| error.to_string())?;

    let offset_y = widget_position.y - main_position.y;
    let attached_size = attached_widget_size_on_drop(card_area_size.width, widget_size);
    let width_ratio = attached_size.width as f64 / card_area_size.width.max(1) as f64;
    let height_ratio = widget_size.height.max(1) as f64 / main_inner_size.height.max(1) as f64;
    let offset_y_ratio = offset_y as f64 / main_outer_size.height.max(1) as f64;
    #[cfg(windows)]
    set_widget_owner(window, Some(&main))?;
    window
        .set_size(attached_size)
        .map_err(|error| error.to_string())?;
    let frame_inset_x = match (window.outer_position(), window.inner_position()) {
        (Ok(outer), Ok(inner)) => inner.x.saturating_sub(outer.x),
        _ => 0,
    };
    let position_x = centered_widget_outer_x(
        card_area_position.x,
        card_area_size.width,
        attached_size.width,
        frame_inset_x,
    );
    window
        .set_position(PhysicalPosition::new(position_x, widget_position.y))
        .map_err(|error| error.to_string())?;
    widget_window_state::attach_to_main(
        widget_id,
        offset_y,
        width_ratio,
        height_ratio,
        offset_y_ratio,
        main_inner_size.height,
    );
    Ok(())
}

fn detach_widget_from_main<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), String> {
    let widget_id = window
        .label()
        .strip_prefix("widget-")
        .ok_or_else(|| "Only widget windows can detach from main".to_string())?;
    #[cfg(windows)]
    set_widget_owner(window, None)?;
    widget_window_state::detach_from_main(widget_id);
    Ok(())
}

fn announce_widget_windows<R: Runtime>(app: &tauri::AppHandle<R>) {
    let _ = app.emit("widget-windows-changed", widget_window_state::list());
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            // ─── 主窗口改为手动创建（不再用 tauri.conf.json 的 app.windows）───
            //
            // 原因：Tauri 会把 WebView2 的数据目录强制设成 %LOCALAPPDATA%\<identifier>
            // （tauri 源码 manager/webview.rs：data_directory 为空时兜底为 app_local_data_dir()）。
            // 而 tauri.conf.json 里的 dataDirectory 只接受「相对路径」，
            // 拼出来永远出不了 LOCALAPPDATA；环境变量 WEBVIEW2_USER_DATA_FOLDER 也会被
            // Tauri 显式传入的路径覆盖。只有 WebviewWindowBuilder::data_directory() 收绝对路径。
            //
            // 所以把数据目录指到 exe 同目录的 webview-data，让程序完全自包含、不写 AppData。
            // ⚠️ 下面的窗口属性必须与原先 tauri.conf.json 里的保持一致，
            //    否则界面行为会变（边框 / 透明 / 任务栏 / 抢焦点）。
            let mut window_builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("HWDash")
                    .inner_size(280.0, 960.0)
                    .min_inner_size(240.0, 760.0)
                    .resizable(true)
                    .decorations(false)
                    .transparent(true)
                    .skip_taskbar(true)
                    // ⚠️ 不能一建窗就 visible(true)：窗口一可见，DWM 就要求
                    // WebView2 立刻交出一帧，而 WebView2 的合成器这时往往还没
                    // 产出首帧，DWM 拿到空 surface ⇒ 整块面板全透明
                    // （且是间歇性的，取决于 WebView2 初始化快慢）。
                    // 改成「先隐藏 → 前端首帧渲染完再 show()」，绕开这段竞态。
                    // 见下面的 show_main_window 命令。
                    .visible(false)
                    .focused(false);

            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    window_builder = window_builder.data_directory(dir.join("webview-data"));
                }
            }

            // 恢复上次退出时的窗口位置（含所在显示器）。
            // 三块屏都是 100% 缩放，逻辑坐标 == 物理坐标，直接按 f64 传即可。
            if let Some(pos) = window_state::resolve_position(app.handle()) {
                window_builder = window_builder.position(pos.x as f64, pos.y as f64);
            }

            let main_window = window_builder.build()?;

            // 兜底：万一前端 JS 出错、show_main_window 永远调不到，窗口会一直
            // 不显示（比"透明"更难排查）。8 秒后强制亮出来，至少能看见内容。
            {
                let w = main_window.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(8));
                    if !w.is_visible().unwrap_or(true) {
                        let _ = w.show();
                    }
                });
            }

            // 建窗后先记一次初始位置：保证从头到尾没拖过窗口也有状态可写。
            if let Ok(position) = main_window.outer_position() {
                let monitor = main_window.current_monitor().ok().flatten();
                window_state::record(position, monitor);
            }

            for (widget, bounds) in widget_window_state::all() {
                if widget_window_spec(&widget).is_none() {
                    continue;
                }
                if let Err(error) = create_widget_window(app.handle(), &widget, Some(bounds)) {
                    eprintln!("[HWDash] Could not restore {widget} widget window: {error}");
                    widget_window_state::remove(&widget);
                }
            }

            // 启动 sidecar 子进程（内部会等就绪信号，失败自动重试）。
            //
            // ⚠️ 必须丢到后台线程：setup() 不返回，Tauri 就不会启动事件循环，
            // 窗口虽然已经 build 出来，但没有消息泵，WebView2 的异步初始化推不动
            // ⇒ 窗口一片透明（"覆盖后第一次启动就透明"就是这个原因）。
            // ensure_sidecar 最坏要等 3×10s + 2×1.5s，放主线程等于几十秒空窗。
            // 前端是 1Hz 轮询（useHardware），sidecar 晚几秒起来数据会自己补上。
            std::thread::spawn(move || match ensure_sidecar() {
                Ok(()) => eprintln!("[HWDash] Sidecar started successfully"),
                Err(e) => eprintln!("[HWDash] Warning: Could not start sidecar: {e}"),
            });

            // 守护 sidecar:它死了就自动拉起来。
            //
            // 🔴 以前没有任何重启机制 —— sidecar 一死,面板就**永久空白**
            //   (ensure_sidecar 只在 setup() 里调一次)。
            //   2026-11-05 实测:客户端断连就能让 sidecar 整个退出(已修),
            //   但任何别的原因导致它挂掉时,面板同样会永久失效。
            //   这层守护让面板能自愈。
            spawn_sidecar_watchdog();

            let show_item = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

            let icon = app.default_window_icon().cloned().ok_or_else(
                || -> Box<dyn std::error::Error> { "missing default window icon".into() },
            )?;

            let _tray = TrayIconBuilder::new()
                .icon(icon)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => {
                        // 退出前保存窗口位置 + 清理 sidecar
                        SHUTTING_DOWN.store(true, Ordering::SeqCst);
                        window_state::flush();
                        widget_window_state::flush();
                        kill_sidecar();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                })
                .build(app)?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_hardware_data,
            check_sidecar_status,
            refresh_hdds,
            get_weather,
            show_main_window,
            open_widget_window,
            move_widget_window,
            finish_widget_drag,
            get_detached_widgets,
            report_main_card_area,
            get_widget_zoom,
            set_widget_zoom,
            write_diagnostic,
            settings::read_settings,
            settings::write_settings,
            settings::settings_file_path,
        ])
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { .. } if window.label() == "main" => {
                SHUTTING_DOWN.store(true, Ordering::SeqCst);
                window_state::flush();
                widget_window_state::flush();
                window.app_handle().exit(0);
            }
            tauri::WindowEvent::CloseRequested { .. } => {
                if let Some(widget) = window.label().strip_prefix("widget-") {
                    if !SHUTTING_DOWN.load(Ordering::SeqCst) {
                        widget_window_state::remove(widget);
                        announce_widget_windows(&window.app_handle());
                    }
                }
            }
            // 吸附独立卡片窗口，并保存其位置。
            tauri::WindowEvent::Moved(position) => {
                if window.label() == "main" {
                    let monitor = window.current_monitor().ok().flatten();
                    window_state::record(*position, monitor);
                    sync_attached_widgets(&window.app_handle(), false);
                } else if let Some(widget) = window.label().strip_prefix("widget-") {
                    snap_widget_window(window);
                    if let (Ok(actual_position), Ok(size)) =
                        (window.outer_position(), window.inner_size())
                    {
                        let monitor = window.current_monitor().ok().flatten();
                        widget_window_state::record(widget, actual_position, size, monitor);
                    }
                }
            }
            tauri::WindowEvent::Resized(_) => {
                if window.label() == "main" {
                    schedule_attached_widget_resize(window.app_handle().clone());
                } else if let Some(widget) = window.label().strip_prefix("widget-") {
                    if let (Ok(position), Ok(size)) = (window.outer_position(), window.inner_size())
                    {
                        let monitor = window.current_monitor().ok().flatten();
                        widget_window_state::record(widget, position, size, monitor);
                    }
                }
            }
            // 仅主窗口退出时清理 sidecar；关闭一张独立卡片会把它放回主面板。
            tauri::WindowEvent::Destroyed if window.label() == "main" => {
                window_state::flush();
                widget_window_state::flush();
                kill_sidecar();
            }
            _ => {}
        })
        .run(tauri::generate_context!());

    if let Err(e) = result {
        let msg = format!("HWDash failed to start: {e}");
        eprintln!("{msg}");
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let log_path = dir.join("hwdash-crash.log");
                let _ = std::fs::write(&log_path, &msg);
            }
        }
        std::process::exit(1);
    }
}
