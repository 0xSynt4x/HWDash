//! 数据层：Rust 采集器轮询（默认唯一数据源）+ 天气。
//! 数据契约见 docs/contracts.md。
//!
//! - 硬件数据由 collector::Collector 在轮询线程内直接采集，
//!   500ms 一轮、单飞，panic 隔离并退避重建采集器；
//! - 天气在独立线程请求（腾讯 wis.qq.com，60s 缓存、10 分钟刷新），
//!   失败回退旧缓存并标 stale；
//! - 规范：平时不写磁盘，只有报错才往 exe 同目录 hwdash-error.log
//!   写一行（并行对照模式为 hwdash-error-parallel.log）。

use crate::contract::{
    now_ms, AppMsg, HardwareSnapshot, Weather, WM_APP_HARDWARE, WM_APP_PLUG, WM_APP_WEATHER,
};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// 硬件采集节奏。
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// 天气刷新间隔（fetch_weather 内部另有 60s 缓存，见下）。
const WEATHER_INTERVAL: Duration = Duration::from_secs(10 * 60);
const WEATHER_TTL: Duration = Duration::from_secs(60);
/// 日志文件上限：超过 2MiB 清空重写，不轮转。
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// HDD 手动刷新请求的有效期：排队超过此时长未执行就丢弃，
/// 免得暂停/退避很久后恢复时突然执行一个早已过时的刷新。
const HDD_REQUEST_MAX_AGE: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// 日志：exe 同目录 hwdash-error.log（不写 AppData，项目铁律）
// ---------------------------------------------------------------------------

/// 日志串行化锁：多线程（轮询/天气）并发写同一文件时整行不交错，
/// 2MiB 截断与追加也不互相踩。
static LOG_LOCK: Mutex<()> = Mutex::new(());

fn lock_log() -> MutexGuard<'static, ()> {
    LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 写一条诊断日志（仅报错路径调用）：eprintln 的同时落盘到
/// hwdash-error.log（并行模式加后缀隔离，见 config::error_log_path），
/// 超 2MiB 先清空。落盘失败只退回 eprintln，绝不影响主流程。
pub fn log_line(msg: &str) {
    let _guard = lock_log();
    eprintln!("{msg}");
    let path = crate::config::error_log_path();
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

/// 天气 HTTP（ureq 3 + native-tls/Schannel）。
///
/// ureq 3 的 TLS provider 默认是 Rustls 且「永不自动切换」：只开 native-tls
/// feature 不设 provider，https 请求会直接 panic（实机首跑天气线程崩溃、
/// panic=abort 连带整进程一闪而过）。天气 Agent 显式指定 NativeTls
/// （Windows 上即 Schannel）。
fn native_tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build()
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

/// GET 并读回文本。非 2xx 报错。错误串只含状态码/底层错误，由调用方包装。
fn http_get_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status} for {url}"));
    }
    resp.body_mut().read_to_string().map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// 天气（腾讯 wis.qq.com；60s 缓存、degree 为空报错）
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
// 轮询线程：500ms 单飞采集 + HDD 优先 + 天气 10 分钟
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
    /// 唤醒条件变量：状态变化（暂停/恢复/HDD/天气目标/停机）即通知，
    /// 轮询/天气线程睡到下一拍而非 50ms 轮询醒来（20Hz 空转唤醒）。
    wake: (Mutex<()>, Condvar),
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
            wake: (Mutex::new(()), Condvar::new()),
        }
    }

    /// 暂停/恢复轮询。由暂停恢复（true→false）时置立即请求标志：
    /// 轮询线程在 ≤50ms 内醒来立即请求一次，不等退避剩余时间。
    /// 重复 set_paused(false)（窗口层 recompute_pause 会频繁调用）
    /// 不重复触发立即请求，避免绕过退避高频采集。
    fn notify(&self) {
        let _guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.1.notify_all();
    }

    /// 睡 dur 或被状态变化唤醒（虚假唤醒由调用方循环复查状态）。
    fn wait(&self, dur: Duration) {
        let guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.wake.1.wait_timeout(guard, dur);
    }

    pub fn set_paused(&self, paused: bool) {
        if paused {
            self.paused.store(true, Ordering::SeqCst);
        } else if self.paused.swap(false, Ordering::SeqCst) {
            self.immediate_request.store(true, Ordering::SeqCst);
        }
        self.notify();
    }

    /// 请求一次硬盘手动刷新（双击硬盘卡片）；轮询线程优先于常规轮询执行。
    /// 带时间戳：超过 HDD_REQUEST_MAX_AGE 未被执行（暂停/长退避）则丢弃。
    pub fn request_hdd(&self) {
        // 先写时间戳再置标志：轮询线程看到标志时时间戳必然已就绪。
        if let Ok(mut guard) = self.hdd_requested_at.lock() {
            *guard = Some(Instant::now());
        }
        self.hdd_request.store(true, Ordering::SeqCst);
        self.notify();
    }

    /// 设置天气省/市；目标变化时天气线程立即请求，之后每 10 分钟一次。
    /// 两者任一为空视为清空目标：天气线程发 AppMsg::WeatherCleared
    /// 让窗口清掉已显示的天气（与设置契约一致）。
    pub fn set_weather_target(&self, province: &str, city: &str) {
        if let Ok(mut guard) = self.weather_target.lock() {
            *guard = Some((province.to_string(), city.to_string()));
        }
        self.notify();
    }

    /// 清除投递目标窗口：窗口销毁前调用。之后 post 一律丢弃，
    /// 不往已销毁的 HWND 投递。
    pub fn clear_hwnd(&self) {
        self.hwnd.store(0, Ordering::SeqCst);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.notify();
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

/// 启动轮询线程：500ms 一轮 Rust 采集（唯一数据源），panic 退避重建；
/// 结果以 Box<AppMsg> 经 PostMessageW(WM_APP_*) 发到 hwnd（isize 形式的 HWND，
/// 存入 control.hwnd，窗口销毁前 clear_hwnd 清零）。
/// paused 时不请求；恢复可见时 set_paused(false) 置立即请求标志唤醒请求一次。
///
/// 天气在独立线程跑（10s 超时不阻塞硬件轮询）：按 weather_target
/// 每 10 分钟请求一次，目标变化立即请求，目标变空发 WeatherCleared。
/// 天气线程不 join（分离）：stop 置位后它在当前请求结束即退出且不再投递，
/// join 会让退出路径被天气的 10s 超时拖住。
///
/// 硬件线程内优先级：HDD 刷新 > 常规采集。HDD 结果经 WM_APP_HARDWARE
/// 通道发 AppMsg::HddRefresh（窗口线程按变体区分）。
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
    let plug_control = Arc::clone(&control);
    if let Err(e) = std::thread::Builder::new()
        .name("hwdash-plug".to_string())
        .spawn(move || plug_loop(&plug_control))
    {
        log_line(&format!("[HWDash] failed to spawn plug thread: {e}"));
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

/// Rust 采集一轮，panic 隔离：collect panic 时重建 Collector 并
/// 退避（连续 panic 指数退避上限 30s），轮询线程不死、面板其余
/// 功能照常。返回 (结果, 退避时长)；退避为零表示正常。
fn collect_guarded(
    collector: &mut crate::collector::Collector,
    consecutive_panics: &mut u32,
    refresh_disks: bool,
) -> (Result<HardwareSnapshot, String>, Duration) {
    if refresh_disks {
        // 双击存储卡片：本轮强制重读硬盘（平时硬盘零周期读取）。
        collector.request_disk_refresh();
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collector.collect())) {
        Ok(snap) => {
            *consecutive_panics = 0;
            (Ok(snap), Duration::ZERO)
        }
        Err(_) => {
            *consecutive_panics = consecutive_panics.saturating_add(1);
            log_line(&format!(
                "[HWDash] collector panicked ({} in a row); rebuilding collector",
                *consecutive_panics
            ));
            *collector = crate::collector::Collector::new();
            let secs = 1u64
                .checked_shl((*consecutive_panics - 1).min(5))
                .unwrap_or(32)
                .min(30);
            (
                Err("collector panicked; rebuilt".to_string()),
                Duration::from_secs(secs),
            )
        }
    }
}

fn poller_loop(control: &PollControl) {
    // Rust 采集器为默认唯一数据源；天气走独立线程（见 weather_loop）。
    let mut collector = crate::collector::Collector::new();
    let mut collector_panics = 0u32;
    let mut next_hardware_due = Instant::now(); // 启动立即采集一次

    loop {
        if control.stop.load(Ordering::SeqCst) {
            break;
        }

        // 暂停（锁屏/全部窗口隐藏）：不采集，50ms 检查恢复与停机。
        // HDD/立即请求标记保留，恢复后处理（HDD 过期则丢弃，见下）。
        if control.paused.load(Ordering::SeqCst) {
            control.wait(Duration::from_secs(3600));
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
                continue;
            }
            // HDD 手动刷新：全量快照 + 强制重读硬盘静态/温度。
            let (result, panic_backoff) =
                collect_guarded(&mut collector, &mut collector_panics, true);
            control.post(WM_APP_HARDWARE, AppMsg::HddRefresh(result));
            // 无论成败，常规轮询至少等一个节奏，避免紧跟一次重复采集；
            // collector panic 时按退避延后。
            next_hardware_due = Instant::now() + POLL_INTERVAL.max(panic_backoff);
            continue;
        }

        // 2) 硬件轮询到期。
        if Instant::now() >= next_hardware_due {
            let started = Instant::now();
            let (result, panic_backoff) =
                collect_guarded(&mut collector, &mut collector_panics, false);
            match &result {
                Ok(_) => {
                    // 按采集开始时刻计节奏：单轮慢于 500ms 时下一拍紧跟，
                    // 但开始间隔仍 ≥500ms。
                    next_hardware_due = started + POLL_INTERVAL;
                }
                Err(_) => {
                    // 仅 collector panic 会走到这里：按 panic 退避延后下一轮。
                    next_hardware_due = Instant::now() + panic_backoff.max(POLL_INTERVAL);
                }
            }
            control.post(WM_APP_HARDWARE, AppMsg::Hardware(result));
            continue;
        }

        // 空闲等待：睡到下一拍，停机/暂停/HDD/立即请求经条件变量即时唤醒。
        let wait = next_hardware_due.saturating_duration_since(Instant::now());
        control.wait(wait.max(Duration::from_millis(1)));
    }
}

/// 插座线程：每 3 秒只问功率一个数。插座自身读数约 2.4 秒才刷新
/// 一次（用户 2026-12-27 本机实测），问得更勤只是拿旧数。独立线程，
/// UDP 超时不阻塞硬件轮询；暂停（锁屏/全隐藏）时不问，与天气一致。
/// token 文件缺失时每 30 秒重试加载（文件补上后自动恢复）；
/// 连续失败退避到 5 秒一问，避免离线时高频打局域网，恢复后回 3 秒。
fn plug_loop(control: &PollControl) {
    let mut client: Option<crate::plug::PlugClient> = None;
    let mut failures: u32 = 0;
    loop {
        if control.stop.load(Ordering::SeqCst) {
            break;
        }
        if control.paused.load(Ordering::SeqCst) {
            control.wait(Duration::from_secs(3600));
            continue;
        }
        let started = Instant::now();
        if client.is_none() {
            match crate::plug::PlugClient::load() {
                Ok(c) => client = Some(c),
                Err(e) => {
                    control.post(WM_APP_PLUG, AppMsg::Plug(Err(e)));
                    control.wait(Duration::from_secs(30));
                    continue;
                }
            }
        }
        let result = client.as_mut().expect("just loaded").read_power();
        match &result {
            Ok(_) => failures = 0,
            Err(_) => failures = failures.saturating_add(1),
        }
        control.post(WM_APP_PLUG, AppMsg::Plug(result));
        let interval = if failures >= 3 {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(3)
        };
        let wait = interval.saturating_sub(started.elapsed());
        if !wait.is_zero() {
            control.wait(wait);
        }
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
            control.wait(Duration::from_secs(3600));
            continue;
        };
        had_target = true;

        // 暂停时不请求天气（与旧版一致）；目标变化在恢复后立即生效。
        if control.paused.load(Ordering::SeqCst) {
            control.wait(Duration::from_secs(3600));
            continue;
        }

        let due = attempted_target.as_ref() != Some(&target)
            || attempted_at
                .map(|at| at.elapsed() >= WEATHER_INTERVAL)
                .unwrap_or(true);
        if !due {
            let wait = attempted_at
                .map(|at| WEATHER_INTERVAL.saturating_sub(at.elapsed()))
                .unwrap_or(Duration::from_secs(1));
            control.wait(wait.max(Duration::from_millis(1)));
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
    fn weather_agent_uses_native_tls_provider() {
        // 回归：ureq 默认 Rustls provider + 只开 native-tls feature 时
        // https 请求 panic（实机首跑崩溃）。天气 Agent 必须显式 NativeTls。
        assert_eq!(
            weather_agent().config().tls_config().provider(),
            ureq::tls::TlsProvider::NativeTls
        );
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
}
