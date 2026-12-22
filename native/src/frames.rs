//! 帧指标 ETW 采集（替代 PresentMon，见 docs/rust-collector-plan.md §4）。
//!
//! 事件选择（接口事实参考 PresentMon 的 ETW provider 定义，MIT）：
//! - Microsoft-Windows-DXGI Present_Start/Stop（42/43）、
//!   Microsoft-Windows-D3D9 Present_Start/Stop（1/2）：帧的 Present 起止。
//! - Microsoft-Windows-DxgKrnl QueuePacket_Start（0xb2）/Stop（0xb4）：
//!   GPU 队列包提交/完成，用于拼 GPU Busy/Latency。
//! ETW 消费用 ferrisetw（StartTrace/EnableTraceEx2/ProcessTrace 封装，
//! 属性按名 TDH 解析）；时间戳为系统时间 100ns 单位（ferrisetw 未开
//! RAW_TIMESTAMP），差分精度足够帧指标使用。
//!
//! 口径对齐 sidecar PresentMonBridge：只统计前台窗口进程（主进程无帧
//! 时找子孙进程中帧数最多者，Chromium/Electron 渲染子进程场景）；
//! 每进程保留最近 240 帧/约 2 秒；查询取最新帧往回累计约 1 秒窗口，
//! FPS=帧数/窗口时长，FrameTime=最新一帧 MsBetweenPresents，其余三项
//! 窗口内平均；无数据回落 "0"，格式 F1。
//!
//! 指标定义对齐 PresentMon：
//! - MsBetweenPresents：相邻两次 Present_Start 间隔。
//! - MsCPUBusy：CPUStart（上一帧 Present_Stop）到本帧 Present_Start。
//! - MsGPULatency：CPUStart 到本帧第一段 GPU 执行开始。
//! - MsGPUBusy：本帧 GPU 执行区间并集时长（至少一个引擎在跑的时间）。
//! GPU 执行区间由队列包推算：同一 hContext 队列 FIFO，包的执行区间
//! 取 [max(提交时刻, 同队列上一包完成时刻), 完成时刻]（PresentMon
//! GpuTrace 同款近似：队首包视为正在执行）。
//!
//! 规范：不写磁盘；会话名与正式版 hwdash-fps 隔离（见 session_name），
//! 启动前停同名孤儿会话，退出（Drop）停自己的会话，绝不误停正式版的。

use std::collections::{HashMap, VecDeque};

/// 每进程帧环容量（与 sidecar FrameRing 一致：240 帧 ≈ 4 秒 @60fps）。
const RING_CAPACITY: usize = 240;
/// 最多跟踪进程数（与 sidecar MaxTrackedPids 一致）。
const MAX_TRACKED_PIDS: usize = 8;
/// 帧环保留窗口（ms，与 sidecar Trim(2000) 一致）。
const RING_WINDOW_MS: f64 = 2000.0;
/// 查询窗口（ms，与 sidecar Query 累计约 1 秒一致）。
const QUERY_WINDOW_MS: f64 = 1000.0;
/// GPU 执行区间保留时长（100ns 单位，2 秒）。
const INTERVAL_KEEP_100NS: i64 = 20_000_000;
/// 最多跟踪的 GPU 上下文数（超出淘汰最久未活动的，防无界增长）。
const MAX_CONTEXTS: usize = 512;
/// 查询时效：最新帧超过 2 秒（100ns 单位）视为无帧回 "0"，
/// 不拿暂停/切走前的旧帧冒充当前帧率。
const QUERY_STALE_100NS: i64 = 20_000_000;

/// ETW 会话名：与正式版 sidecar 的 hwdash-fps 隔离；并行对照模式再加
/// 后缀（正式版与对照版同时跑时互不干扰，对照版退出不误停正式版会话）。
pub fn session_name(parallel: bool) -> &'static str {
    if parallel {
        "hwdash-fps-rust-parallel"
    } else {
        "hwdash-fps-rust"
    }
}

/// shutdown 已显式停会话标志：置位后 ensure_started 不再重启
/// （轮询线程 detach 退出竞态下不把会话重新拉起来）。
#[cfg_attr(not(windows), allow(dead_code))]
static ETW_STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 显式停自己的 ETW 会话（rust/parallel 名，绝不碰正式版
/// hwdash-fps）。shutdown 路径调用：轮询线程被 detach 时
/// FrameSource 的 Drop 未必来得及跑，靠这里保证会话不残留。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn stop_own_session(parallel: bool) {
    ETW_STOPPED.store(true, std::sync::atomic::Ordering::SeqCst);
    #[cfg(windows)]
    {
        let _ = ferrisetw::trace::stop_trace_by_name(session_name(parallel));
    }
    #[cfg(not(windows))]
    let _ = parallel;
}

/// 一帧的四项原始指标（ms），对应 PresentMon CSV 的
/// MsBetweenPresents/MsGPUBusy/MsGPULatency/MsCPUBusy。
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameRow {
    pub between_ms: f64,
    pub gpu_busy_ms: f64,
    pub gpu_latency_ms: f64,
    pub cpu_busy_ms: f64,
}

/// 查询结果五键（已按 sidecar 口径格式化：F1 或 "0"）。
#[derive(Clone, Debug, PartialEq)]
pub struct FrameValues {
    pub fps: String,
    pub frametime: String,
    pub gpu_busy: String,
    pub gpu_latency: String,
    pub cpu_busy: String,
}

impl FrameValues {
    pub fn zero() -> Self {
        Self {
            fps: "0".into(),
            frametime: "0".into(),
            gpu_busy: "0".into(),
            gpu_latency: "0".into(),
            cpu_busy: "0".into(),
        }
    }

    /// 按 contracts 键序产出 (键, 值)。
    pub fn pairs(&self) -> [(&'static str, String); 5] {
        [
            ("SRTSSFPS", self.fps.clone()),
            ("SFRAMETIME", self.frametime.clone()),
            ("SGPUBUSY", self.gpu_busy.clone()),
            ("SGPULATENCY", self.gpu_latency.clone()),
            ("SCPUBUSY", self.cpu_busy.clone()),
        ]
    }
}

/// sidecar Query 的数值校验与格式化：<=0 或 >100000 回落 "0"，否则 F1。
pub fn fmt_metric(v: f64) -> String {
    if !(v > 0.0) || v > 100_000.0 {
        "0".into()
    } else {
        format!("{v:.1}")
    }
}

/// 区间并集总时长（100ns 单位输入，返回 ms）。区间可乱序/重叠。
pub fn union_ms(intervals: &[(i64, i64)]) -> f64 {
    if intervals.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<(i64, i64)> = intervals.iter().copied().filter(|(s, e)| e > s).collect();
    sorted.sort_unstable();
    let mut total: i64 = 0;
    let (mut cur_s, mut cur_e) = match sorted.first() {
        Some(v) => *v,
        None => return 0.0,
    };
    for &(s, e) in &sorted[1..] {
        if s > cur_e {
            total += cur_e - cur_s;
            cur_s = s;
            cur_e = e;
        } else if e > cur_e {
            cur_e = e;
        }
    }
    total += cur_e - cur_s;
    total as f64 / 10_000.0
}

/// 待定帧：Present_Start 已到，等 present 队列包完成（或下一帧开始）
/// 才定稿 GPU 指标（GPU 执行通常在 Present 调用之后才完成）。
struct PendingFrame {
    present_start: i64,
    cpu_start: i64,
    between_ms: f64,
    cpu_busy_ms: f64,
}

#[derive(Default)]
struct PidState {
    /// 最近帧（旧→新），容量/窗口修剪同 sidecar。
    ring: VecDeque<FrameRow>,
    last_present_start: Option<i64>,
    /// 上一帧 Present_Stop（本帧 CPUStart）。
    cpu_start: Option<i64>,
    pending: Option<PendingFrame>,
    /// 近期 GPU 执行区间 (start, end)，100ns。
    intervals: VecDeque<(i64, i64)>,
    last_update: i64,
    /// 最新已定稿帧的 Present_Start（查询时效判定）。
    last_frame_ts: Option<i64>,
}

impl PidState {
    fn push_frame(&mut self, row: FrameRow, present_start: i64) {
        self.last_frame_ts = Some(present_start);
        self.ring.push_back(row);
        while self.ring.len() > RING_CAPACITY {
            self.ring.pop_front();
        }
        // 修剪：保留约 2 秒（从最新往回累计 between，sidecar Trim 同款）。
        let mut kept = 0.0;
        let mut keep = self.ring.len();
        for (i, fr) in self.ring.iter().rev().enumerate() {
            kept += fr.between_ms;
            if kept > RING_WINDOW_MS {
                keep = i + 1;
                break;
            }
        }
        while self.ring.len() > keep {
            self.ring.pop_front();
        }
    }

    /// 定稿待定帧：GPU Busy 取 [cpu_start, 定稿时刻] 内、且开始时刻
    /// 不晚于 present_start 的执行区间并集（之后开始的算下一帧的活）；
    /// GPU Latency 取 cpu_start 后第一段执行的开始偏移。
    fn finalize_pending(&mut self, finalize_ts: i64) {
        let Some(p) = self.pending.take() else {
            return;
        };
        // 按开始时刻归帧：上一帧 GPU 尾巴（开始早于 cpu_start）不算
        // 本帧，Present 之后才开始的算下一帧。
        let clipped: Vec<(i64, i64)> = self
            .intervals
            .iter()
            .filter(|(s, _)| *s >= p.cpu_start && *s <= p.present_start)
            .map(|(s, e)| (*s, (*e).min(finalize_ts)))
            .collect();
        let gpu_busy_ms = union_ms(&clipped);
        let gpu_latency_ms = self
            .intervals
            .iter()
            .map(|(s, _)| *s)
            .filter(|s| *s >= p.cpu_start && *s <= p.present_start)
            .min()
            .map(|s| (s - p.cpu_start) as f64 / 10_000.0)
            .unwrap_or(0.0);
        self.push_frame(
            FrameRow {
                between_ms: p.between_ms,
                gpu_busy_ms,
                gpu_latency_ms,
                cpu_busy_ms: p.cpu_busy_ms,
            },
            p.present_start,
        );
        // 已定稿帧之前的区间不再需要（下一帧 cpu_start 更晚）。
        while let Some(&(_, e)) = self.intervals.front() {
            if e <= p.cpu_start {
                self.intervals.pop_front();
            } else {
                break;
            }
        }
    }
}

struct CtxQueue {
    pid: u32,
    /// 已提交未完成包 (submit_sequence, submit_ts, is_present)。
    queue: VecDeque<(u32, i64, bool)>,
    last_complete: i64,
    /// 最近提交/完成时刻（淘汰判定）。
    last_update: i64,
}

/// 帧事件聚合器（纯逻辑，ETW 回调喂事件、查询读五键）。
#[derive(Default)]
pub struct Aggregator {
    pids: HashMap<u32, PidState>,
    contexts: HashMap<u64, CtxQueue>,
}

impl Aggregator {
    pub fn new() -> Self {
        Self::default()
    }

    fn pid_state(&mut self, pid: u32, ts: i64) -> &mut PidState {
        if !self.pids.contains_key(&pid) && self.pids.len() >= MAX_TRACKED_PIDS {
            // 淘汰最久没活动的进程（sidecar 同款）。
            if let Some(oldest) = self
                .pids
                .iter()
                .min_by_key(|(_, s)| s.last_update)
                .map(|(p, _)| *p)
            {
                self.pids.remove(&oldest);
                self.contexts.retain(|_, ctx| ctx.pid != oldest);
            }
        }
        let st = self.pids.entry(pid).or_default();
        st.last_update = ts;
        st
    }

    /// DXGI/D3D9 Present_Start。
    pub fn on_present_start(&mut self, pid: u32, ts: i64) {
        let st = self.pid_state(pid, ts);
        // 上一帧还没等到 present 包完成就来了下一帧：先定稿上一帧。
        st.finalize_pending(ts);
        let between_ms = st
            .last_present_start
            .map(|prev| (ts - prev) as f64 / 10_000.0)
            .unwrap_or(0.0);
        let cpu_start = st.cpu_start.unwrap_or(ts);
        let cpu_busy_ms = ((ts - cpu_start).max(0)) as f64 / 10_000.0;
        st.last_present_start = Some(ts);
        if between_ms > 0.0 {
            st.pending = Some(PendingFrame {
                present_start: ts,
                cpu_start,
                between_ms,
                cpu_busy_ms,
            });
        }
    }

    /// DXGI/D3D9 Present_Stop：记为下一帧 CPUStart。只更新已跟踪
    /// 进程，不建状态、不刷新活动时刻（建/刷新仅 Present_Start，
    /// 否则幽灵进程占跟踪名额、淘汰判定被 Stop 事件刷活）。
    pub fn on_present_stop(&mut self, pid: u32, ts: i64) {
        if let Some(st) = self.pids.get_mut(&pid) {
            st.cpu_start = Some(ts);
        }
    }

    /// DxgKrnl QueuePacket_Start：队列包提交。
    pub fn on_queue_submit(
        &mut self,
        pid: u32,
        h_context: u64,
        submit_sequence: u32,
        is_present: bool,
        ts: i64,
    ) {
        if !self.contexts.contains_key(&h_context) && self.contexts.len() >= MAX_CONTEXTS {
            // 淘汰最久未活动的上下文（完成事件丢失的僵尸队列）。
            if let Some(oldest) = self
                .contexts
                .iter()
                .min_by_key(|(_, c)| c.last_update)
                .map(|(h, _)| *h)
            {
                self.contexts.remove(&oldest);
            }
        }
        let ctx = self.contexts.entry(h_context).or_insert_with(|| CtxQueue {
            pid,
            queue: VecDeque::new(),
            last_complete: 0,
            last_update: ts,
        });
        ctx.pid = pid;
        ctx.last_update = ts;
        ctx.queue.push_back((submit_sequence, ts, is_present));
        // 队列异常堆积（完成事件丢失）时丢最旧的，防无界增长。
        while ctx.queue.len() > 1024 {
            ctx.queue.pop_front();
        }
    }

    /// DxgKrnl QueuePacket_Stop：队列包完成，推算执行区间；
    /// present 包完成则定稿对应进程的待定帧。
    pub fn on_queue_complete(&mut self, h_context: u64, submit_sequence: u32, ts: i64) {
        let Some(ctx) = self.contexts.get_mut(&h_context) else {
            return;
        };
        let pid = ctx.pid;
        let pos = ctx
            .queue
            .iter()
            .position(|(seq, _, _)| *seq == submit_sequence);
        let Some(pos) = pos else {
            return;
        };
        ctx.last_update = ts;
        // FIFO：该包及之前未完成的包都视为此刻完成（完成事件可能合并）。
        // 记下完成 present 包的提交时刻：定稿必须按包对应——旧帧的
        // present 包迟到完成时不能误定稿新帧（新帧 GPU 区间还没齐）。
        let mut present_submits: Vec<i64> = Vec::new();
        let mut done_intervals: Vec<(i64, i64)> = Vec::new();
        for _ in 0..=pos {
            let Some((_, submit_ts, is_present)) = ctx.queue.pop_front() else {
                break;
            };
            let start = submit_ts.max(ctx.last_complete);
            // present 包是翻转本身，不计入 GPU Busy（工作包才算）。
            if ts > start && !is_present {
                done_intervals.push((start, ts));
            }
            if is_present {
                present_submits.push(submit_ts);
            }
            ctx.last_complete = ts;
        }
        if !done_intervals.is_empty() {
            // 只喂已跟踪进程，不建状态/不刷新活动时刻（同 Stop）。
            if let Some(st) = self.pids.get_mut(&pid) {
                st.intervals.extend(done_intervals);
                while let Some(&(s, _)) = st.intervals.front() {
                    if ts - s > INTERVAL_KEEP_100NS {
                        st.intervals.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }
        if !present_submits.is_empty() {
            if let Some(st) = self.pids.get_mut(&pid) {
                // present 包在 Present 调用内提交，提交时刻不早于
                // 对应帧的 Present_Start；提交早于待定帧开始的包
                // 属于旧帧，不定稿新帧（新帧等自己的包或下一帧
                // Present_Start 兜底定稿）。
                if st
                    .pending
                    .as_ref()
                    .is_some_and(|p| present_submits.iter().any(|&sub| sub >= p.present_start))
                {
                    st.finalize_pending(ts);
                }
            }
        }
    }

    fn fresh(st: &PidState, now_ts: i64) -> bool {
        st.ring.len() >= 2
            && st
                .last_frame_ts
                .is_some_and(|ts| now_ts - ts <= QUERY_STALE_100NS)
    }

    /// 按 sidecar Query 口径查询前台进程五键。
    /// descendants 为前台进程子孙 PID（调用方枚举，仅主进程无帧时用）。
    /// now_ts 为当前时刻（100ns，与事件时间戳同钟）：最新帧超过
    /// 2 秒视为无帧回 "0"。
    pub fn query(&self, fg_pid: u32, descendants: &[u32], now_ts: i64) -> FrameValues {
        let ring = match self.pids.get(&fg_pid) {
            Some(st) if Self::fresh(st, now_ts) => Some(&st.ring),
            _ => descendants
                .iter()
                .filter_map(|p| self.pids.get(p))
                .filter(|st| Self::fresh(st, now_ts))
                .max_by_key(|st| st.ring.len())
                .map(|st| &st.ring),
        };
        let Some(ring) = ring.filter(|r| r.len() >= 2) else {
            return FrameValues::zero();
        };
        // 最新帧往回累计约 1 秒（至少 2 帧），sidecar 同款。
        let mut frame_count = 0usize;
        let mut acc = 0.0;
        for fr in ring.iter().rev() {
            frame_count += 1;
            acc += fr.between_ms;
            if acc >= QUERY_WINDOW_MS {
                break;
            }
        }
        if frame_count < 2 || acc <= 0.0 {
            return FrameValues::zero();
        }
        let window: Vec<&FrameRow> = ring.iter().rev().take(frame_count).collect();
        let avg = |f: fn(&FrameRow) -> f64| {
            window.iter().map(|fr| f(fr)).sum::<f64>() / frame_count as f64
        };
        FrameValues {
            fps: fmt_metric(frame_count as f64 * 1000.0 / acc),
            frametime: fmt_metric(window[0].between_ms),
            gpu_busy: fmt_metric(avg(|fr| fr.gpu_busy_ms)),
            gpu_latency: fmt_metric(avg(|fr| fr.gpu_latency_ms)),
            cpu_busy: fmt_metric(avg(|fr| fr.cpu_busy_ms)),
        }
    }

    /// 前台主进程是否有足够的新鲜帧（决定调用方要不要枚举子孙进程）。
    pub fn has_frames(&self, pid: u32, now_ts: i64) -> bool {
        self.pids
            .get(&pid)
            .is_some_and(|st| Self::fresh(st, now_ts))
    }
}

// ---------------------------------------------------------------------------
// Windows ETW 层
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::{session_name, Aggregator, FrameValues};
    use ferrisetw::parser::Parser;
    use ferrisetw::provider::{EventFilter, Provider};
    use ferrisetw::schema_locator::SchemaLocator;
    use ferrisetw::trace::{stop_trace_by_name, UserTrace};
    use ferrisetw::EventRecord;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    /// 聚合器锁：毒化后接管内部状态继续（回调 panic 不让帧采集
    /// 永久失效）。
    fn lock_agg(agg: &Mutex<Aggregator>) -> MutexGuard<'_, Aggregator> {
        agg.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 当前时刻 100ns（FILETIME 纪元，与 ETW 事件时间戳同钟）。
    fn now_100ns() -> i64 {
        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        extern "system" {
            fn GetSystemTimeAsFileTime(ft: *mut FileTime);
        }
        let mut ft = FileTime::default();
        unsafe { GetSystemTimeAsFileTime(&mut ft) };
        ((ft.high as i64) << 32) | ft.low as i64
    }

    // Provider GUID（PresentMon ETW 定义，接口事实）。
    const DXGI_GUID: &str = "ca11c036-0102-4a2d-a6ad-f03cfed5d3c9";
    const D3D9_GUID: &str = "783aca0a-790e-4d7f-8451-aa850511c6b9";
    const DXGKRNL_GUID: &str = "802ec45a-1e99-4b83-9920-87c98277ba9d";

    // 事件 ID。
    const DXGI_PRESENT_START: u16 = 42;
    const DXGI_PRESENT_STOP: u16 = 43;
    const D3D9_PRESENT_START: u16 = 1;
    const D3D9_PRESENT_STOP: u16 = 2;
    const DXGK_QUEUE_PACKET_START: u16 = 0xb2;
    const DXGK_QUEUE_PACKET_STOP: u16 = 0xb4;

    /// ETW 帧数据源：懒启动、失败限频重试、Drop 停会话。
    pub struct FrameSource {
        agg: Arc<Mutex<Aggregator>>,
        trace: Option<UserTrace>,
        attempt: Option<Instant>,
        parallel: bool,
        /// 子孙 PID 缓存（前台 PID, 时刻, 列表），2 秒内复用（sidecar 同款）。
        descendant_cache: Option<(u32, Instant, Vec<u32>)>,
    }

    impl FrameSource {
        pub fn new(parallel: bool) -> Self {
            Self {
                agg: Arc::new(Mutex::new(Aggregator::new())),
                trace: None,
                attempt: None,
                parallel,
                descendant_cache: None,
            }
        }

        fn ensure_started(&mut self) {
            if self.trace.is_some() || super::ETW_STOPPED.load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            if self
                .attempt
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
            {
                return;
            }
            self.attempt = Some(Instant::now());
            let name = session_name(self.parallel);
            // 停同名孤儿会话（上次被强杀残留会空转采集）；只停自己的名字，
            // 绝不碰正式版 hwdash-fps。无会话时报错忽略。
            let _ = stop_trace_by_name(name);

            let agg = Arc::clone(&self.agg);
            let present_cb = move |record: &EventRecord, _schema: &SchemaLocator| {
                // 回调 panic 隔离：不穿 FFI、不毒化后续采集。
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let pid = record.process_id();
                    let ts = record.raw_timestamp();
                    let mut agg = lock_agg(&agg);
                    match record.event_id() {
                        DXGI_PRESENT_START | D3D9_PRESENT_START => agg.on_present_start(pid, ts),
                        DXGI_PRESENT_STOP | D3D9_PRESENT_STOP => agg.on_present_stop(pid, ts),
                        _ => {}
                    }
                }));
            };
            let agg = Arc::clone(&self.agg);
            let queue_cb = move |record: &EventRecord, schema_locator: &SchemaLocator| {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let ts = record.raw_timestamp();
                    let Ok(schema) = schema_locator.event_schema(record) else {
                        return;
                    };
                    let parser = Parser::create(record, &schema);
                    let Ok(h_context) = parser.try_parse::<u64>("hContext") else {
                        return;
                    };
                    let Ok(seq) = parser.try_parse::<u32>("SubmitSequence") else {
                        return;
                    };
                    let mut agg = lock_agg(&agg);
                    match record.event_id() {
                        DXGK_QUEUE_PACKET_START => {
                            // bPresent 为 BOOL(i32)；解析失败按非 present 处理。
                            let is_present = parser.try_parse::<i32>("bPresent").unwrap_or(0) != 0;
                            agg.on_queue_submit(
                                record.process_id(),
                                h_context,
                                seq,
                                is_present,
                                ts,
                            );
                        }
                        DXGK_QUEUE_PACKET_STOP => agg.on_queue_complete(h_context, seq, ts),
                        _ => {}
                    }
                }));
            };

            // keyword：DXGI/D3D9 Present 事件 keyword 低位 0x2；
            // DxgKrnl 队列包 Base(0x1)（不用 Performance 位，PresentMon
            // 明确警告其有性能副作用）。level 5=Verbose 全收。
            let dxgi = Provider::by_guid(DXGI_GUID)
                .any(0x2)
                .level(5)
                .add_filter(EventFilter::ByEventIds(vec![
                    DXGI_PRESENT_START,
                    DXGI_PRESENT_STOP,
                ]))
                .add_callback(present_cb.clone())
                .build();
            let d3d9 = Provider::by_guid(D3D9_GUID)
                .any(0x2)
                .level(5)
                .add_filter(EventFilter::ByEventIds(vec![
                    D3D9_PRESENT_START,
                    D3D9_PRESENT_STOP,
                ]))
                .add_callback(present_cb)
                .build();
            let dxgkrnl = Provider::by_guid(DXGKRNL_GUID)
                .any(0x1)
                .level(5)
                .add_filter(EventFilter::ByEventIds(vec![
                    DXGK_QUEUE_PACKET_START,
                    DXGK_QUEUE_PACKET_STOP,
                ]))
                .add_callback(queue_cb)
                .build();

            match UserTrace::new()
                .named(name.to_string())
                .enable(dxgi)
                .enable(d3d9)
                .enable(dxgkrnl)
                .start_and_process()
            {
                Ok(trace) => self.trace = Some(trace),
                Err(_) => self.trace = None,
            }
        }

        /// 查询前台进程五键（无前台/无帧回落全 "0"，sidecar 口径）。
        pub fn query(&mut self) -> FrameValues {
            self.ensure_started();
            let Some(fg_pid) = foreground_pid() else {
                return FrameValues::zero();
            };
            let now_ts = now_100ns();
            let need_descendants = !lock_agg(&self.agg).has_frames(fg_pid, now_ts);
            let descendants = if need_descendants {
                self.descendants(fg_pid)
            } else {
                Vec::new()
            };
            lock_agg(&self.agg).query(fg_pid, &descendants, now_ts)
        }

        fn descendants(&mut self, root: u32) -> Vec<u32> {
            if let Some((pid, at, list)) = &self.descendant_cache {
                if *pid == root && at.elapsed() < Duration::from_secs(2) {
                    return list.clone();
                }
            }
            let list = descendant_pids(root);
            self.descendant_cache = Some((root, Instant::now(), list.clone()));
            list
        }
    }

    impl Drop for FrameSource {
        fn drop(&mut self) {
            // 停自己的 ETW 会话（名字隔离，不误停正式版 hwdash-fps）。
            if let Some(trace) = self.trace.take() {
                let _ = trace.stop();
            }
        }
    }

    fn foreground_pid() -> Option<u32> {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            (pid != 0).then_some(pid)
        }
    }

    /// ToolHelp 快照枚举子孙进程（sidecar GetDescendantPids 同款）。
    fn descendant_pids(root: u32) -> Vec<u32> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        let mut parent_of: Vec<(u32, u32)> = Vec::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return Vec::new();
            };
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    parent_of.push((entry.th32ProcessID, entry.th32ParentProcessID));
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = windows::Win32::Foundation::CloseHandle(snapshot);
        }
        let mut result = Vec::new();
        let mut frontier = vec![root];
        while let Some(parent) = frontier.pop() {
            for &(pid, ppid) in &parent_of {
                if ppid == parent && pid != root && !result.contains(&pid) {
                    result.push(pid);
                    frontier.push(pid);
                }
            }
        }
        result
    }
}

#[cfg(windows)]
pub use win::FrameSource;

#[cfg(not(windows))]
pub struct FrameSource;

#[cfg(not(windows))]
impl FrameSource {
    pub fn new(_parallel: bool) -> Self {
        Self
    }

    pub fn query(&mut self) -> FrameValues {
        FrameValues::zero()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000; // 1ms in 100ns units

    #[test]
    fn union_merges_overlaps() {
        assert_eq!(union_ms(&[]), 0.0);
        assert_eq!(union_ms(&[(0, 5 * MS)]), 5.0);
        // 重叠区间只算并集
        assert_eq!(union_ms(&[(0, 5 * MS), (3 * MS, 8 * MS)]), 8.0);
        assert_eq!(union_ms(&[(0, 2 * MS), (4 * MS, 6 * MS)]), 4.0);
    }

    #[test]
    fn session_names_isolated() {
        assert_eq!(session_name(false), "hwdash-fps-rust");
        assert_eq!(session_name(true), "hwdash-fps-rust-parallel");
        assert_ne!(session_name(false), "hwdash-fps");
        assert_ne!(session_name(true), "hwdash-fps");
    }

    #[test]
    fn fmt_metric_matches_sidecar() {
        assert_eq!(fmt_metric(0.0), "0");
        assert_eq!(fmt_metric(-1.0), "0");
        assert_eq!(fmt_metric(f64::NAN), "0");
        assert_eq!(fmt_metric(33.333), "33.3");
        assert_eq!(fmt_metric(100_001.0), "0");
    }

    /// 模拟 100fps 游戏：每帧 CPU 忙 4ms、GPU 执行 [cpu_start+5ms,
    /// present_start+3ms] 共 8ms，present 包完成定稿。
    #[test]
    fn aggregator_computes_five_metrics() {
        let mut agg = Aggregator::new();
        let pid = 42;
        let ctx = 0x1000u64;
        for frame in 0..150i64 {
            let cpu_start = frame * 10 * MS;
            let present_start = cpu_start + 4 * MS;
            // GPU 工作包：cpu_start+5ms 提交（队列空闲，立即执行），
            // present_start+3ms 完成；present 包紧随其后完成。
            agg.on_queue_submit(pid, ctx, (frame * 2) as u32, false, cpu_start + 5 * MS);
            agg.on_present_start(pid, present_start);
            agg.on_present_stop(pid, present_start + MS / 2);
            agg.on_queue_submit(pid, ctx, (frame * 2 + 1) as u32, true, present_start);
            agg.on_queue_complete(ctx, (frame * 2) as u32, present_start + 3 * MS);
            agg.on_queue_complete(ctx, (frame * 2 + 1) as u32, present_start + 3 * MS);
        }
        let v = agg.query(pid, &[], 1500 * MS);
        assert_eq!(v.fps, "100.0");
        assert_eq!(v.frametime, "10.0");
        assert_eq!(v.cpu_busy, "9.5"); // present_start - prev present_stop
                                       // 本帧窗口内工作区间长 2ms，开始于 CPUStart 后 0.5ms。
        assert_eq!(v.gpu_busy, "2.0");
        assert_eq!(v.gpu_latency, "0.5");
    }

    /// GPU 工作在 Present 之前提交并开始执行（典型游戏帧）。
    #[test]
    fn aggregator_gpu_busy_and_latency() {
        let mut agg = Aggregator::new();
        let pid = 7;
        let ctx = 0x2000u64;
        for frame in 0..150i64 {
            let cpu_start = frame * 10 * MS;
            let present_start = cpu_start + 4 * MS;
            // 工作包 cpu_start+1ms 提交执行，present_start+2ms 完成（5ms）
            agg.on_queue_submit(pid, ctx, (frame * 2) as u32, false, cpu_start + MS);
            agg.on_present_start(pid, present_start);
            agg.on_present_stop(pid, present_start + MS / 2);
            agg.on_queue_submit(pid, ctx, (frame * 2 + 1) as u32, true, present_start);
            agg.on_queue_complete(ctx, (frame * 2) as u32, present_start + 2 * MS);
            agg.on_queue_complete(ctx, (frame * 2 + 1) as u32, present_start + 2 * MS);
        }
        let v = agg.query(pid, &[], 1500 * MS);
        assert_eq!(v.fps, "100.0");
        assert_eq!(v.gpu_busy, "5.0");
        assert_eq!(v.gpu_latency, "6.5"); // 工作包开始 - CPUStart(上一帧 Present_Stop)
    }

    #[test]
    fn query_falls_back_to_descendant() {
        let mut agg = Aggregator::new();
        // 前台主进程 1 无帧，渲染子进程 2 有帧。
        for frame in 0..150i64 {
            agg.on_present_start(2, frame * 16 * MS);
            agg.on_present_stop(2, frame * 16 * MS + MS);
        }
        assert!(!agg.has_frames(1, 2400 * MS));
        let v = agg.query(1, &[2], 2400 * MS);
        assert_eq!(v.frametime, "16.0");
        assert_eq!(agg.query(1, &[], 2400 * MS), FrameValues::zero());
        assert_eq!(agg.query(999, &[], 2400 * MS), FrameValues::zero());
        // 最新帧超过 2 秒：时效过期回 "0"，不冒充当前帧率
        assert_eq!(
            agg.query(2, &[], 2400 * MS + 2001 * MS),
            FrameValues::zero()
        );
        assert!(!agg.has_frames(2, 2400 * MS + 2001 * MS));
    }

    #[test]
    fn old_present_packet_does_not_finalize_new_frame() {
        let mut agg = Aggregator::new();
        let pid = 9;
        let ctx = 0x3000u64;
        // 帧1 present_start=10ms，present 包提交于 10ms 但迟迟未完成；
        // 帧2 present_start=20ms 到达时帧1兜底定稿，帧2待定。
        agg.on_present_start(pid, 0);
        agg.on_present_start(pid, 10 * MS);
        agg.on_queue_submit(pid, ctx, 1, true, 10 * MS);
        agg.on_present_start(pid, 20 * MS);
        // 旧 present 包此刻完成：不得误定稿帧2（ring 仍只有帧1）。
        agg.on_queue_complete(ctx, 1, 21 * MS);
        assert_eq!(agg.pids[&pid].ring.len(), 1);
        assert!(agg.pids[&pid].pending.is_some());
        // 帧2自己的 present 包完成才定稿。
        agg.on_queue_submit(pid, ctx, 2, true, 20 * MS);
        agg.on_queue_complete(ctx, 2, 23 * MS);
        assert_eq!(agg.pids[&pid].ring.len(), 2);
    }

    #[test]
    fn pid_state_only_created_by_present_start() {
        let mut agg = Aggregator::new();
        agg.on_present_stop(55, 10 * MS);
        assert!(!agg.pids.contains_key(&55));
        // 队列完成也不建 pid 状态
        agg.on_queue_submit(56, 0x4000, 1, false, 0);
        agg.on_queue_complete(0x4000, 1, 5 * MS);
        assert!(!agg.pids.contains_key(&56));
    }

    #[test]
    fn contexts_capped_with_eviction() {
        let mut agg = Aggregator::new();
        for i in 0..(MAX_CONTEXTS as u64 + 10) {
            agg.on_queue_submit(1, 0x10000 + i, 1, false, i as i64 * MS);
        }
        assert_eq!(agg.contexts.len(), MAX_CONTEXTS);
        // 最旧的被淘汰，最新的保留
        assert!(!agg.contexts.contains_key(&0x10000));
        assert!(agg
            .contexts
            .contains_key(&(0x10000 + MAX_CONTEXTS as u64 + 9)));
    }
}
