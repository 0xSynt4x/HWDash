//! 帧指标逻辑对照移植自 PresentMon (MIT, Intel)，声明见
//! native/resources/presentmon/NOTICE.md。
//! 帧指标 ETW 采集（替代 PresentMon；契约见 docs/contracts.md）。
//!
//! 事件选择（接口事实参考 PresentMon 的 ETW provider 定义，MIT）：
//! - Microsoft-Windows-DXGI Present_Start/Stop（42/43）、
//!   Microsoft-Windows-D3D9 Present_Start/Stop（1/2）：帧的 Present 起止。
//! - Microsoft-Windows-DxgKrnl QueuePacket_Start（0xb2）/Stop（0xb4）：
//!   HWS 硬件队列的提交/完成（PresentMon 仅对 HwQueue 用队列包时长
//!   作 GPU 工作代理）；普通上下文的 GPU 工作走 DmaPacket_Start
//!   （0xaf，入队）/DmaPacket_Info（0xb1，DMA_COMPLETED 中断，
//!   PresentMon 用它而非 DmaPacket_Stop 作完成界）。2026-12-23
//!   实机（5070 Ti）：QueuePacket 只有 WAIT 变体 Start_2（0xf4）、
//!   无 Start/Stop，DmaPacket Start/Info 各约 508/5s——只接队列包
//!   时 GPU Busy/Latency 恒 0。
//! ETW 消费手写（StartTrace/OpenTrace/ProcessTrace/EnableTraceEx2，
//! 属性按名 TDH 解析；不用 ferrisetw，其封装在实机上三 provider
//! 全零事件）；会话 ClientContext=2，事件时间戳为系统时间
//! （FILETIME 100ns），时效判定同钟（now_100ns）。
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
//! GPU 执行区间由包推算：同一 hContext 队列 FIFO，包的执行区间
//! 取 [max(提交/入队时刻, 同队列上一包完成时刻), 完成时刻]
//! （PresentMon GpuTrace 同款近似：队首包视为正在执行）。队列包与
//! DMA 包分开记队列（序号空间不同，混记会误匹配完成）。
//!
//! 规范：不写磁盘；正式版与并行对照版会话名隔离（见 session_name），
//! 启动前停同名孤儿会话，退出（Drop）停自己的会话，绝不误停对方的。

use std::collections::{HashMap, VecDeque};

/// 每进程帧环容量（与 sidecar FrameRing 一致：240 帧 ≈ 4 秒 @60fps）。
const RING_CAPACITY: usize = 240;
/// ETW 缓冲配置（KB/个数），diag 内存段报告用。
/// 缓冲量级对照 PresentMon（64KB/块、256 块起）：此前
/// 16KB×4..32 在游戏事件洪流下灌满丢事件、内核反复分配。
/// 取 64KB×32..128（映射上限 8MB，驻留按实际使用）。
pub const ETW_BUFFER_KB: u32 = 64;
pub const ETW_MIN_BUFFERS: u32 = 32;
pub const ETW_MAX_BUFFERS: u32 = 128;
/// 最多跟踪进程数（与 sidecar MaxTrackedPids 一致）。
const MAX_TRACKED_PIDS: usize = 32;
/// 帧环保留窗口（ms，与 sidecar Trim(2000) 一致）。
const RING_WINDOW_MS: f64 = 2000.0;
/// 查询窗口（ms，与 sidecar Query 累计约 1 秒一致）。
const QUERY_WINDOW_MS: f64 = 1000.0;
/// GPU 执行区间保留时长（100ns 单位，2 秒）。
const INTERVAL_KEEP_100NS: i64 = 20_000_000;
/// 最多跟踪的 GPU 上下文数（超出淘汰最久未活动的，防无界增长）。
pub(crate) const MAX_CONTEXTS: usize = 256;
/// 每上下文未完成包上限（正常队列深度远小于此；完成事件丢失时
/// 丢最旧，防单上下文容量被峰值撑大后长期滞留）。
const MAX_QUEUE_PACKETS: usize = 1024;
/// 每进程已交付 GPU 区间上限（Present 定期修剪之外再封顶：进程
/// 不再 Present 但 GPU 持续干活时区间只进不出，必须有硬上限）。
const MAX_PID_INTERVALS: usize = 4096;
/// 查询时效：最新帧超过 2 秒（100ns 单位）视为无帧回 "0"，
/// 不拿暂停/切走前的旧帧冒充当前帧率。
const QUERY_STALE_100NS: i64 = 20_000_000;

/// ETW 会话名：正式版 hwdash-fps-rust；并行对照模式加后缀
/// （正式版与对照版同时跑时互不干扰，对照版退出不误停正式版会话）。
pub fn session_name(parallel: bool) -> &'static str {
    if parallel {
        "hwdash-fps-rust-parallel"
    } else {
        "hwdash-fps-rust"
    }
}

/// --diag 会话名：带 PID 唯一名，与正式版/对照版固定名隔离，
/// diag 启动/退出绝不触碰运行中实例的会话。
pub fn diag_session_name(parallel: bool, pid: u32) -> String {
    format!("{}-diag-{pid}", session_name(parallel))
}

/// 每会话唯一 GUID 字节（Wnode.Guid 与 EnableTraceEx2 SourceId
/// 共用同一值）。ETW 会话按 GUID 唯一：固定 GUID 时 diag 与运行中
/// 正式版即使会话名不同也 StartTrace rc=183 冲突（2026-12-23
/// 实机）。以进程/尝试序号/时刻混合生成，正式/并行/diag 及同
/// 进程重启互不冲突；版本/变体位按 RFC4122 v4 形态置位。
fn session_guid_bytes(pid: u32, attempt: u32, nanos: u128, parallel: bool) -> [u8; 16] {
    let mut x = (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(23)
        ^ (pid as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (attempt as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
        ^ if parallel {
            0x4857_4441_5348_4650
        } else {
            0x5352_5553_5445_5457
        };
    let mut out = [0u8; 16];
    for chunk in out.chunks_mut(8) {
        // splitmix64
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
    }
    out[6] = (out[6] & 0x0f) | 0x40;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

/// shutdown 已显式停会话标志：置位后 ensure_started 不再重启
/// （轮询线程 detach 退出竞态下不把会话重新拉起来）。
#[cfg_attr(not(windows), allow(dead_code))]
static ETW_STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 显式停自己的 ETW 会话（按 parallel 选名，绝不碰对方会话）。
/// shutdown 路径调用：轮询线程被 detach 时
/// FrameSource 的 Drop 未必来得及跑，靠这里保证会话不残留。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn stop_own_session(parallel: bool) {
    ETW_STOPPED.store(true, std::sync::atomic::Ordering::SeqCst);
    #[cfg(windows)]
    {
        win::stop_trace_by_name(session_name(parallel));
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
    /// 帧窗口 [cpu_start, finalize_ts]（100ns）：查询时同 pid 无
    /// 区间则用全局 DMA 区间回退计算 GPU Busy/Latency。
    pub cpu_start: i64,
    pub finalize_ts: i64,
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
    /// 最近 DXGI/D3D9 Present_Start（内核 Present/Flip 去重用）。
    last_runtime_present: Option<i64>,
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

    /// 定稿待定帧：GPU Busy 取与 [cpu_start, 定稿时刻] 重叠的执行
    /// 区间并集（裁剪到窗口内）；GPU Latency 取窗口内第一段执行的
    /// 开始偏移。按重叠而非开始时刻归帧：内核 Present 帧的
    /// cpu_start=上一帧 Present 时刻，本帧 GPU 工作可能更早就开始
    /// （长帧/桌面合成），按开始时刻过滤会整段丢弃（2026-12-23
    /// 实机 dma 区间齐全但 GPU Busy 恒 0 的嫌疑之一）。PresentMon
    /// 同款思路：自上一帧完成以来累计的包时长归本帧，跨界尾巴
    /// 切分给下一帧。
    fn finalize_pending(&mut self, finalize_ts: i64) {
        let Some(p) = self.pending.take() else {
            return;
        };
        let clipped: Vec<(i64, i64)> = self
            .intervals
            .iter()
            .filter(|(s, e)| *e > p.cpu_start && *s < finalize_ts)
            .map(|(s, e)| ((*s).max(p.cpu_start), (*e).min(finalize_ts)))
            .collect();
        let gpu_busy_ms = union_ms(&clipped);
        let gpu_latency_ms = clipped
            .iter()
            .map(|(s, _)| *s)
            .min()
            .map(|s| (s - p.cpu_start) as f64 / 10_000.0)
            .unwrap_or(0.0);
        self.push_frame(
            FrameRow {
                between_ms: p.between_ms,
                gpu_busy_ms,
                gpu_latency_ms,
                cpu_busy_ms: p.cpu_busy_ms,
                cpu_start: p.cpu_start,
                finalize_ts,
            },
            p.present_start,
        );
        // 窗口内已计的区间移除；跨过定稿时刻的尾巴切分保留给
        // 下一帧（开始时刻钳到定稿时刻防重复计）。
        self.intervals.retain(|(_, e)| *e > finalize_ts);
        for (s, _) in self.intervals.iter_mut() {
            *s = (*s).max(finalize_ts);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PacketFlag {
    Work,
    Present,
    /// WAIT/SIGNAL 监控包：只作队列阻塞，不计 GPU 工作、不定稿帧。
    Wait,
}

struct CtxQueue {
    pid: u32,
    /// 已提交未完成包 (submit_sequence, submit_ts, flag)。
    queue: VecDeque<(u32, i64, PacketFlag)>,
    /// 已完成但尚未交付 PidState 的执行区间：归属 pid 未知、或
    /// 该 pid 还没 Present 建状态时暂存，学到 pid/帧出现后交付，
    /// 不直接丢弃（旧逻辑 pid 无状态即丢，桌面 dwm 上下文在会话
    /// 开始前已存在、归属靠后续 QueuePacket 才学到，区间全丢）。
    done: VecDeque<(i64, i64)>,
    last_complete: i64,
    /// 最近提交/完成时刻（淘汰判定）。
    last_update: i64,
}

/// 帧事件聚合器（纯逻辑，ETW 回调喂事件、查询读五键）。
#[derive(Default)]
pub struct Aggregator {
    pids: HashMap<u32, PidState>,
    /// (hContext, is_dma) 分开：QueuePacket SubmitSequence 与
    /// DmaPacket ulQueueSubmitSequence 是不同序号空间。
    contexts: HashMap<(u64, bool), CtxQueue>,
    /// hContext → 归属 pid。只由 Context_Start 头 pid、或
    /// QueuePacket（含 WAIT 变体）头 pid 建立（PresentMon 同款：
    /// EnqueueQueuePacket 在上下文无归属时用头 pid 补登记）。
    /// DmaPacket 头 pid 不可信（调度/中断上下文发出，PresentMon
    /// EnqueueDmaPacket 根本不传 pid），绝不覆盖已有映射——旧
    /// 逻辑每包用 DMA 头 pid 覆盖，区间归到错误 pid 后因无帧
    /// 状态被丢，GPU Busy/Latency 恒 0（2026-12-23 实机
    /// dma_start=dma_stop=608 但五键 GPU 两项为 0）。
    context_pids: HashMap<u64, u32>,
    /// --diag 计数：DMA 完成 seq 匹配成功数、生成区间总数、
    /// 已交付 PidState 区间数（差值=暂存/被淘汰）。
    dma_matched: u64,
    /// 完成事件无上下文/seq 不在队列的次数（diag 定位区间丢失）。
    complete_unmatched: u64,
    /// 上下文/队列溢出淘汰次数。
    evictions: u64,
    /// 最近一次查询选中的帧环 pid 与前台 pid（diag）。
    last_selected_pid: std::cell::Cell<u32>,
    last_fg_pid: std::cell::Cell<u32>,
    intervals_total: u64,
    intervals_delivered: u64,
    /// 全局 GPU 执行区间（所有上下文，不分 pid）：帧 pid 与区间
    /// pid 对不上时（2026-12-23 实机 delivered=0）查询回退用
    /// 帧窗口内全局区间并集算 GPU Busy/Latency。
    global_intervals: VecDeque<(i64, i64)>,
    /// 最近一次查询 GPU Busy 来源：0=none 1=pid 2=global 3=mixed。
    last_busy_source: std::cell::Cell<u8>,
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
        self.pid_state(pid, ts);
        // 该 pid 上下文暂存的已完成区间先交付，上一帧定稿才有数。
        self.deliver_pending_for_pid(pid, ts);
        let st = self.pid_state(pid, ts);
        st.last_runtime_present = Some(ts);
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

    /// DxgKrnl Present_Info/Flip_Info/Blit_Info：桌面 DWM、OpenGL/
    /// Vulkan 等无 DXGI Present 的帧源（PresentMon 同款兜底）。
    /// 该 pid 近 2 秒有 DXGI/D3D9 Present 时跳过防双计。
    pub fn on_kernel_present(&mut self, pid: u32, ts: i64) {
        if self
            .pids
            .get(&pid)
            .and_then(|st| st.last_runtime_present)
            .is_some_and(|last| ts - last < QUERY_STALE_100NS && last - ts < QUERY_STALE_100NS)
        {
            return;
        }
        self.on_present_start(pid, ts);
        // 内核事件无 Start/Stop 对：cpu_start 记同一时刻，
        // 下一帧 CPU Busy = 帧间隔（桌面口径近似）。
        if let Some(st) = self.pids.get_mut(&pid) {
            st.last_runtime_present = None;
            st.cpu_start = Some(ts);
        }
    }

    /// Context_Start：记 hContext 归属 pid（权威来源，可覆盖；
    /// DCStart 头 pid 是采集进程，调用方传 0 不覆盖）。
    pub fn on_context_start(&mut self, h_context: u64, pid: u32) {
        if pid != 0 {
            self.learn_context_pid(h_context, pid, true);
        }
    }

    /// 登记上下文归属并交付暂存区间。authoritative=false 时仅在
    /// 尚无映射时登记（QueuePacket 头 pid 补登记，PresentMon
    /// EnqueueQueuePacket 同款），不覆盖已有映射。
    fn learn_context_pid(&mut self, h_context: u64, pid: u32, authoritative: bool) {
        if pid == 0 {
            return;
        }
        if !authoritative && self.context_pids.contains_key(&h_context) {
            return;
        }
        if self.context_pids.len() >= MAX_CONTEXTS * 2
            && !self.context_pids.contains_key(&h_context)
        {
            self.context_pids.clear();
        }
        self.context_pids.insert(h_context, pid);
        for is_dma in [false, true] {
            if let Some(ctx) = self.contexts.get_mut(&(h_context, is_dma)) {
                ctx.pid = pid;
            }
            self.deliver_context(h_context, is_dma);
        }
    }

    /// HwQueue_Start/DCStart：QueuePacket 的 hContext 是
    /// ParentDxgHwQueue 而非 Context_Start 的 hContext（硬件
    /// 队列/视频解码路径，PresentMon RegisterHwQueueContext
    /// 同款）。把父队列映射到上下文归属 pid，队列包区间才能
    /// 交付到帧 pid。
    pub fn on_hwqueue_start(&mut self, h_context: u64, parent_hwqueue: u64) {
        if parent_hwqueue == 0 || parent_hwqueue == h_context {
            return;
        }
        if let Some(&pid) = self.context_pids.get(&h_context) {
            self.learn_context_pid(parent_hwqueue, pid, false);
        }
    }

    /// QueuePacket 路径的 pid 解析：已有映射优先，头 pid 只补登记。
    fn resolve_pid(&mut self, h_context: u64, header_pid: u32) -> u32 {
        if let Some(&pid) = self.context_pids.get(&h_context) {
            return pid;
        }
        self.learn_context_pid(h_context, header_pid, false);
        header_pid
    }

    /// 把某上下文暂存的已完成区间交付给归属 pid 的帧状态；
    /// pid 未知或该 pid 尚无帧状态时继续暂存（按保留窗修剪）。
    fn deliver_context(&mut self, h_context: u64, is_dma: bool) {
        let key = (h_context, is_dma);
        let Some(ctx) = self.contexts.get_mut(&key) else {
            return;
        };
        if ctx.pid == 0 || ctx.done.is_empty() || !self.pids.contains_key(&ctx.pid) {
            return;
        }
        let pid = ctx.pid;
        let done: Vec<(i64, i64)> = ctx.done.drain(..).collect();
        self.intervals_delivered += done.len() as u64;
        if let Some(st) = self.pids.get_mut(&pid) {
            st.intervals.extend(done);
            while st.intervals.len() > MAX_PID_INTERVALS {
                st.intervals.pop_front();
            }
        }
    }

    /// 帧出现后交付该 pid 全部上下文的暂存区间，并修剪过期暂存。
    fn deliver_pending_for_pid(&mut self, pid: u32, ts: i64) {
        let keys: Vec<(u64, bool)> = self
            .contexts
            .iter()
            .filter(|(_, ctx)| ctx.pid == pid && !ctx.done.is_empty())
            .map(|(k, _)| *k)
            .collect();
        for (h_context, is_dma) in keys {
            self.deliver_context(h_context, is_dma);
        }
        if let Some(st) = self.pids.get_mut(&pid) {
            st.intervals.retain(|(s, _)| ts - s <= INTERVAL_KEEP_100NS);
        }
    }

    /// DxgKrnl QueuePacket_Start：队列包提交（HWS 硬件队列路径）。
    pub fn on_queue_submit(
        &mut self,
        pid: u32,
        h_context: u64,
        submit_sequence: u32,
        is_present: bool,
        ts: i64,
    ) {
        let pid = self.resolve_pid(h_context, pid);
        let flag = if is_present {
            PacketFlag::Present
        } else {
            PacketFlag::Work
        };
        self.submit_packet(pid, h_context, false, submit_sequence, flag, ts);
    }

    /// QueuePacket_Start_2/_3：WAIT/SIGNAL 监控包，只作阻塞。
    pub fn on_queue_wait(&mut self, pid: u32, h_context: u64, submit_sequence: u32, ts: i64) {
        let pid = self.resolve_pid(h_context, pid);
        self.submit_packet(pid, h_context, false, submit_sequence, PacketFlag::Wait, ts);
    }

    /// DmaPacket_Start：DMA 包入队到节点（普通上下文 GPU 工作源，
    /// PresentMon EnqueueDmaPacket 同款；seq=0 为抢占/通知包，
    /// 调用方已过滤）。头 pid 不可信（调度上下文发出），只认
    /// Context_Start/QueuePacket 建立的映射，未知则 pid=0 暂存
    /// 区间待学到归属后交付。
    pub fn on_dma_enqueue(&mut self, _header_pid: u32, h_context: u64, sequence: u32, ts: i64) {
        let pid = self.context_pids.get(&h_context).copied().unwrap_or(0);
        self.submit_packet(pid, h_context, true, sequence, PacketFlag::Work, ts);
    }

    fn submit_packet(
        &mut self,
        pid: u32,
        h_context: u64,
        is_dma: bool,
        submit_sequence: u32,
        flag: PacketFlag,
        ts: i64,
    ) {
        let key = (h_context, is_dma);
        if !self.contexts.contains_key(&key) && self.contexts.len() >= MAX_CONTEXTS {
            // 淘汰最久未活动的上下文（完成事件丢失的僵尸队列）。
            if let Some(oldest) = self
                .contexts
                .iter()
                .min_by_key(|(_, c)| c.last_update)
                .map(|(h, _)| *h)
            {
                self.contexts.remove(&oldest);
                self.evictions += 1;
            }
        }
        let ctx = self.contexts.entry(key).or_insert_with(|| CtxQueue {
            pid,
            queue: VecDeque::new(),
            done: VecDeque::new(),
            last_complete: 0,
            last_update: ts,
        });
        if pid != 0 && ctx.pid == 0 {
            ctx.pid = pid;
        }
        // 暂存区间过期修剪（归属长期学不到不无界堆积）。
        ctx.done.retain(|(s, _)| ts - s <= INTERVAL_KEEP_100NS);
        ctx.last_update = ts;
        ctx.queue.push_back((submit_sequence, ts, flag));
        // 队列异常堆积（完成事件丢失）时丢最旧的，防无界增长。
        while ctx.queue.len() > MAX_QUEUE_PACKETS {
            ctx.queue.pop_front();
            self.evictions += 1;
        }
    }

    /// DxgKrnl QueuePacket_Stop：队列包完成。
    pub fn on_queue_complete(&mut self, h_context: u64, submit_sequence: u32, ts: i64) {
        self.complete_packet(h_context, false, submit_sequence, ts);
    }

    /// DmaPacket_Info：DMA_COMPLETED 中断，包完成（PresentMon
    /// CompleteDmaPacket 同款，不用 DmaPacket_Stop）。
    pub fn on_dma_complete(&mut self, h_context: u64, sequence: u32, ts: i64) {
        self.complete_packet(h_context, true, sequence, ts);
    }

    fn complete_packet(&mut self, h_context: u64, is_dma: bool, submit_sequence: u32, ts: i64) {
        let Some(ctx) = self.contexts.get_mut(&(h_context, is_dma)) else {
            self.complete_unmatched += 1;
            return;
        };
        let pid = ctx.pid;
        // 精确匹配优先；找不到时按序号单调性完成所有 seq<=完成
        // seq 的包（提交事件被过滤/淘汰或监控栅栏包乱序完成时，
        // PresentMon 同款容错；Edge 视频解码队列包形态下精确
        // 匹配失败会让区间整段丢失、GPU Busy 显示 --）。
        let pos = ctx
            .queue
            .iter()
            .position(|(seq, _, _)| *seq == submit_sequence)
            .or_else(|| {
                ctx.queue
                    .iter()
                    .rposition(|(seq, _, _)| submit_sequence.wrapping_sub(*seq) < 0x8000_0000)
            });
        let Some(pos) = pos else {
            self.complete_unmatched += 1;
            return;
        };
        if is_dma {
            self.dma_matched += 1;
        }
        ctx.last_update = ts;
        // FIFO：该包及之前未完成的包都视为此刻完成（完成事件可能合并）。
        // 记下完成 present 包的提交时刻：定稿必须按包对应——旧帧的
        // present 包迟到完成时不能误定稿新帧（新帧 GPU 区间还没齐）。
        let mut present_submits: Vec<i64> = Vec::new();
        let mut done_intervals: Vec<(i64, i64)> = Vec::new();
        for _ in 0..=pos {
            let Some((_, submit_ts, flag)) = ctx.queue.pop_front() else {
                break;
            };
            let start = submit_ts.max(ctx.last_complete);
            // present/WAIT 包不是 GPU 工作，不计入 GPU Busy。
            if ts > start && flag == PacketFlag::Work {
                done_intervals.push((start, ts));
            }
            if flag == PacketFlag::Present {
                present_submits.push(submit_ts);
            }
            ctx.last_complete = ts;
        }
        if !done_intervals.is_empty() {
            // 先暂存到上下文再交付：pid 未知/无帧状态时不丢，
            // 学到归属或帧出现时 deliver（见 deliver_context）。
            self.intervals_total += done_intervals.len() as u64;
            self.global_intervals.extend(done_intervals.iter().copied());
            self.global_intervals
                .retain(|(s, _)| ts - s <= INTERVAL_KEEP_100NS);
            while self.global_intervals.len() > 4096 {
                self.global_intervals.pop_front();
            }
            if let Some(ctx) = self.contexts.get_mut(&(h_context, is_dma)) {
                ctx.done.extend(done_intervals);
                ctx.done.retain(|(s, _)| ts - s <= INTERVAL_KEEP_100NS);
            }
            self.deliver_context(h_context, is_dma);
        }
        if pid != 0 && !present_submits.is_empty() {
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
                // now<ts 为时钟微偏/事件时间戳略超前，按新鲜处理，
                // 不能因负差绝对值大误判过期。
                .is_some_and(|ts| {
                    now_ts - ts <= QUERY_STALE_100NS && ts - now_ts <= QUERY_STALE_100NS
                })
    }

    /// 按 sidecar Query 口径查询前台进程五键。
    /// descendants 为前台进程子孙 PID（调用方枚举，仅主进程无帧时用）。
    /// now_ts 为当前时刻（100ns，与事件时间戳同钟）：最新帧超过
    /// 2 秒视为无帧回 "0"。
    #[cfg(test)]
    pub fn query(&self, fg_pid: u32, descendants: &[u32], now_ts: i64) -> FrameValues {
        self.query_with_dwm(fg_pid, descendants, None, now_ts)
    }

    /// query + dwm 回退：前台与子孙都无帧时用 dwm.exe 帧
    /// （桌面静止/拖窗口时 Present 来自 dwm，旧 PresentMon 口径）。
    pub fn query_with_dwm(
        &self,
        fg_pid: u32,
        descendants: &[u32],
        dwm_pid: Option<u32>,
        now_ts: i64,
    ) -> FrameValues {
        self.last_fg_pid.set(fg_pid);
        // 前台进程树内选帧环：浏览器主进程有 UI 帧、GPU/渲染
        // 子进程才有视频帧与 GPU 区间（Edge 播放视频时主进程
        // 帧环 gpu_busy 恒 0 显示 --）。优先选带 GPU 区间的环，
        // 其次帧数多者；主进程环仅在无更好候选时用。
        let mut candidates: Vec<(u32, &PidState)> = Vec::new();
        if let Some(st) = self.pids.get(&fg_pid) {
            if Self::fresh(st, now_ts) {
                candidates.push((fg_pid, st));
            }
        }
        for p in descendants {
            if let Some(st) = self.pids.get(p) {
                if Self::fresh(st, now_ts) {
                    candidates.push((*p, st));
                }
            }
        }
        let ring = candidates
            .iter()
            .max_by_key(|(_, st)| {
                let has_gpu = st.ring.iter().rev().take(60).any(|fr| fr.gpu_busy_ms > 0.0);
                (has_gpu, st.ring.len())
            })
            .map(|(pid, st)| {
                self.last_selected_pid.set(*pid);
                &st.ring
            })
            .or_else(|| {
                dwm_pid
                    .and_then(|p| self.pids.get(&p).map(|st| (p, st)))
                    .filter(|(_, st)| Self::fresh(st, now_ts))
                    .map(|(pid, st)| {
                        self.last_selected_pid.set(pid);
                        &st.ring
                    })
            });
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
        // GPU Busy/Latency：同 pid 区间优先（帧定稿时已算）；窗口
        // 内无同 pid 区间时用全局 DMA 区间回退——pid 归因在实机
        // 上完全对不上（delivered=0），不能让两项恒 0。全局口径：
        // Busy=查询窗口内全局区间并集/帧数，Latency=每帧 cpu_start
        // 到其后第一段全局区间开始的平均。含其他进程 GPU 工作，
        // 桌面/单游戏场景近似成立，来源在 diag 标明。
        let pid_busy = avg(|fr| fr.gpu_busy_ms);
        let (gpu_busy_ms, gpu_latency_ms) = if pid_busy > 0.0 {
            self.last_busy_source.set(1);
            (pid_busy, avg(|fr| fr.gpu_latency_ms))
        } else {
            let win_start = window.iter().map(|fr| fr.cpu_start).min().unwrap_or(0);
            let win_end = window.iter().map(|fr| fr.finalize_ts).max().unwrap_or(0);
            let clipped: Vec<(i64, i64)> = self
                .global_intervals
                .iter()
                .filter(|(s, e)| *e > win_start && *s < win_end)
                .map(|(s, e)| ((*s).max(win_start), (*e).min(win_end)))
                .collect();
            let busy = union_ms(&clipped) / frame_count as f64;
            if busy > 0.0 {
                self.last_busy_source.set(2);
                let mut lat_sum = 0.0;
                let mut lat_n = 0usize;
                for fr in &window {
                    if let Some(s) = self
                        .global_intervals
                        .iter()
                        .map(|(s, _)| *s)
                        .filter(|s| *s >= fr.cpu_start && *s < fr.finalize_ts)
                        .min()
                    {
                        lat_sum += (s - fr.cpu_start) as f64 / 10_000.0;
                        lat_n += 1;
                    }
                }
                (
                    busy,
                    if lat_n > 0 {
                        lat_sum / lat_n as f64
                    } else {
                        0.0
                    },
                )
            } else {
                self.last_busy_source.set(0);
                (0.0, 0.0)
            }
        };
        FrameValues {
            fps: fmt_metric(frame_count as f64 * 1000.0 / acc),
            frametime: fmt_metric(window[0].between_ms),
            gpu_busy: fmt_metric(gpu_busy_ms),
            gpu_latency: fmt_metric(gpu_latency_ms),
            cpu_busy: fmt_metric(avg(|fr| fr.cpu_busy_ms)),
        }
    }

    /// --diag 统计：(跟踪进程数, 总帧数, 最新帧时间戳)。
    pub fn stats(&self) -> (usize, usize, Option<i64>) {
        (
            self.pids.len(),
            self.pids.values().map(|st| st.ring.len()).sum(),
            self.pids.values().filter_map(|st| st.last_frame_ts).max(),
        )
    }

    /// --diag 归因统计：DMA seq 匹配数、区间生成/交付/暂存数、
    /// 已知归属上下文数，以及按 pid 的帧数/区间数/暂存数 top。
    /// 定位 GPU Busy=0 时看：matched>0 而 total=0 是区间生成问题；
    /// total>0 而 delivered=0 是归因/交付问题；delivered>0 而
    /// 五键仍 0 是归帧窗口问题（对照 pid_top 里帧与区间是否同 pid）。
    /// 周期回收容器峰值容量：VecDeque/HashMap 的 retain/drain 只删
    /// 元素不缩容量，打游戏时被峰值撑大的容量会长期滞留（实机
    /// 6 小时匿名堆多涨约 36MB 的头号嫌疑）。容量远大于长度时
    /// shrink_to_fit，正常负载下几乎不触发重分配。
    pub fn compact_capacities(&mut self) {
        fn shrink<T>(q: &mut VecDeque<T>) {
            if q.capacity() > q.len() * 4 + 64 {
                q.shrink_to_fit();
            }
        }
        for ctx in self.contexts.values_mut() {
            shrink(&mut ctx.queue);
            shrink(&mut ctx.done);
        }
        for st in self.pids.values_mut() {
            shrink(&mut st.ring);
            shrink(&mut st.intervals);
        }
        shrink(&mut self.global_intervals);
        if self.contexts.capacity() > self.contexts.len() * 4 + 64 {
            self.contexts.shrink_to_fit();
        }
        if self.context_pids.capacity() > self.context_pids.len() * 4 + 64 {
            self.context_pids.shrink_to_fit();
        }
        if self.pids.capacity() > self.pids.len() * 4 + 64 {
            self.pids.shrink_to_fit();
        }
    }

    pub fn diag_stats(&self) -> String {
        let pending: usize = self.contexts.values().map(|c| c.done.len()).sum();
        let mut rows: Vec<(u32, usize, usize, usize)> = self
            .pids
            .iter()
            .map(|(pid, st)| {
                let pend: usize = self
                    .contexts
                    .values()
                    .filter(|c| c.pid == *pid)
                    .map(|c| c.done.len())
                    .sum();
                (*pid, st.ring.len(), st.intervals.len(), pend)
            })
            .collect();
        // 有暂存区间但无帧状态的 pid 也列出（归因错位一眼可见）。
        for ctx in self.contexts.values() {
            if ctx.pid != 0 && !ctx.done.is_empty() && !self.pids.contains_key(&ctx.pid) {
                match rows.iter_mut().find(|r| r.0 == ctx.pid) {
                    Some(r) => r.3 += ctx.done.len(),
                    None => rows.push((ctx.pid, 0, 0, ctx.done.len())),
                }
            }
        }
        rows.sort_by_key(|r| std::cmp::Reverse((r.1, r.2 + r.3)));
        rows.truncate(8);
        let top = rows
            .iter()
            .map(|(pid, frames, intervals, pend)| {
                format!("{pid}:frames={frames},intervals={intervals},pending={pend}")
            })
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "agg dma_matched={} intervals_total={} intervals_delivered={} intervals_pending={} global_intervals={} busy_source={} context_pids={} contexts={} complete_unmatched={} evictions={} fg_pid={} selected_pid={}\npid_top [{}]",
            self.dma_matched,
            self.intervals_total,
            self.intervals_delivered,
            pending,
            self.global_intervals.len(),
            match self.last_busy_source.get() {
                1 => "pid",
                2 => "global",
                3 => "mixed",
                _ => "none",
            },
            self.context_pids.len(),
            self.contexts.len(),
            self.complete_unmatched,
            self.evictions,
            self.last_fg_pid.get(),
            self.last_selected_pid.get(),
            top
        )
    }

    /// 前台主进程是否有足够的新鲜帧。
    #[cfg(test)]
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
    use std::ffi::c_void;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};
    use windows::core::{GUID, PCWSTR, PWSTR};
    use windows::Win32::System::Diagnostics::Etw::{
        CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
        TdhGetProperty, CONTROLTRACE_HANDLE, ENABLE_TRACE_PARAMETERS,
        ENABLE_TRACE_PARAMETERS_VERSION_2, EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0,
        EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_EVENT_ID, EVENT_RECORD,
        EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
        EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
        PROCESS_TRACE_MODE_REAL_TIME, PROPERTY_DATA_DESCRIPTOR, WNODE_FLAG_TRACED_GUID,
    };

    /// 回调入口原始事件计数（--diag 定位用）。计数在回调最前面，
    /// 不受聚合/解析成败影响。
    struct EventCounters {
        dxgi_raw: AtomicU64,
        d3d9_raw: AtomicU64,
        dxgkrnl_raw: AtomicU64,
        present_start: AtomicU64,
        present_stop: AtomicU64,
        queue_parse_fail: AtomicU64,
        queue_start: AtomicU64,
        queue_stop: AtomicU64,
        dma_start: AtomicU64,
        dma_stop: AtomicU64,
        dma_seq_zero: AtomicU64,
        dma_samples: Mutex<Vec<String>>,
        kernel_present: AtomicU64,
        /// 事件 ID 直方图（diag 实机确认真实 ID；dxgi/d3d9 全量，
        /// dxgkrnl 只计相关 ID 防 30 万事件刷爆）。
        dxgi_ids: [AtomicU64; 128],
        d3d9_ids: [AtomicU64; 128],
        dxgkrnl_ids: [AtomicU64; 512],
    }

    impl Default for EventCounters {
        fn default() -> Self {
            Self {
                dxgi_raw: AtomicU64::new(0),
                d3d9_raw: AtomicU64::new(0),
                dxgkrnl_raw: AtomicU64::new(0),
                present_start: AtomicU64::new(0),
                present_stop: AtomicU64::new(0),
                queue_parse_fail: AtomicU64::new(0),
                queue_start: AtomicU64::new(0),
                queue_stop: AtomicU64::new(0),
                dma_start: AtomicU64::new(0),
                dma_stop: AtomicU64::new(0),
                dma_seq_zero: AtomicU64::new(0),
                dma_samples: Mutex::new(Vec::new()),
                kernel_present: AtomicU64::new(0),
                dxgi_ids: std::array::from_fn(|_| AtomicU64::new(0)),
                d3d9_ids: std::array::from_fn(|_| AtomicU64::new(0)),
                dxgkrnl_ids: std::array::from_fn(|_| AtomicU64::new(0)),
            }
        }
    }

    fn histogram(ids: &[AtomicU64]) -> String {
        let mut rows: Vec<(usize, u64)> = ids
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.load(Ordering::Relaxed)))
            .filter(|(_, c)| *c > 0)
            .collect();
        rows.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        rows.truncate(12);
        rows.iter()
            .map(|(i, c)| format!("{i}:{c}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    impl EventCounters {
        fn total(&self) -> u64 {
            self.dxgi_raw.load(Ordering::Relaxed)
                + self.d3d9_raw.load(Ordering::Relaxed)
                + self.dxgkrnl_raw.load(Ordering::Relaxed)
        }
        fn describe(&self) -> String {
            format!(
                "events dxgi={} d3d9={} dxgkrnl={} present_start={} present_stop={} queue_start={} queue_stop={} dma_start={} dma_stop={} dma_seq_zero={} kernel_present={} queue_parse_fail={}\ndma_samples [{}]\nids dxgi[{}] d3d9[{}] dxgkrnl[{}]",
                self.dxgi_raw.load(Ordering::Relaxed),
                self.d3d9_raw.load(Ordering::Relaxed),
                self.dxgkrnl_raw.load(Ordering::Relaxed),
                self.present_start.load(Ordering::Relaxed),
                self.present_stop.load(Ordering::Relaxed),
                self.queue_start.load(Ordering::Relaxed),
                self.queue_stop.load(Ordering::Relaxed),
                self.dma_start.load(Ordering::Relaxed),
                self.dma_stop.load(Ordering::Relaxed),
                self.dma_seq_zero.load(Ordering::Relaxed),
                self.kernel_present.load(Ordering::Relaxed),
                self.queue_parse_fail.load(Ordering::Relaxed),
                self.dma_samples
                    .lock()
                    .map(|v| v.join(" "))
                    .unwrap_or_default(),
                histogram(&self.dxgi_ids),
                histogram(&self.d3d9_ids),
                histogram(&self.dxgkrnl_ids),
            )
        }
    }

    fn lock_agg(agg: &Mutex<Aggregator>) -> MutexGuard<'_, Aggregator> {
        agg.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 当前时刻 100ns（FILETIME 纪元，与 ETW 事件时间戳同钟：
    /// 会话 ClientContext=2 系统时间）。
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
    const DXGI_GUID: GUID = GUID::from_values(
        0xca11c036,
        0x0102,
        0x4a2d,
        [0xa6, 0xad, 0xf0, 0x3c, 0xfe, 0xd5, 0xd3, 0xc9],
    );
    const D3D9_GUID: GUID = GUID::from_values(
        0x783aca0a,
        0x790e,
        0x4d7f,
        [0x84, 0x51, 0xaa, 0x85, 0x05, 0x11, 0xc6, 0xb9],
    );
    const DXGKRNL_GUID: GUID = GUID::from_values(
        0x802ec45a,
        0x1e99,
        0x4b83,
        [0x99, 0x20, 0x87, 0xc9, 0x82, 0x77, 0xba, 0x9d],
    );

    const DXGI_PRESENT_START: u16 = 42;
    const DXGI_PRESENT_STOP: u16 = 43;
    const D3D9_PRESENT_START: u16 = 1;
    const D3D9_PRESENT_STOP: u16 = 2;
    const DXGK_QUEUE_PACKET_START: u16 = 0xb2;
    const DXGK_QUEUE_PACKET_START_2: u16 = 0xf4; // WAIT 包
    const DXGK_QUEUE_PACKET_START_3: u16 = 0xf5; // SIGNAL 包
    const DXGK_QUEUE_PACKET_STOP: u16 = 0xb4;
    const DXGK_DMA_PACKET_START: u16 = 0xaf;
    const DXGK_DMA_PACKET_INFO: u16 = 0xb1;
    const DXGK_CONTEXT_START: u16 = 0x1e;
    const DXGK_CONTEXT_DCSTART: u16 = 0x20;
    const DXGK_PRESENT_INFO: u16 = 0xb8;
    const DXGK_FLIP_INFO: u16 = 0xa8;
    const DXGK_BLIT_INFO: u16 = 0xa6;
    const DXGI_PRESENT_MPO_START: u16 = 0x37;
    const DXGI_PRESENT_MPO_STOP: u16 = 0x38;

    fn guid_from_bytes(b: [u8; 16]) -> GUID {
        GUID::from_values(
            u32::from_le_bytes(b[0..4].try_into().unwrap()),
            u16::from_le_bytes(b[4..6].try_into().unwrap()),
            u16::from_le_bytes(b[6..8].try_into().unwrap()),
            b[8..16].try_into().unwrap(),
        )
    }

    struct CallbackCtx {
        agg: Arc<Mutex<Aggregator>>,
        counters: Arc<EventCounters>,
    }

    // TDH 属性名静态宽串：此前每事件每属性 wide() 分配 Vec，
    // 游戏时数千事件/秒即数千次分配。
    const NAME_HCONTEXT: &[u16] = &[
        b'h' as u16,
        b'C' as u16,
        b'o' as u16,
        b'n' as u16,
        b't' as u16,
        b'e' as u16,
        b'x' as u16,
        b't' as u16,
        0,
    ];
    const NAME_DMA_SEQ: &[u16] = &[
        b'u' as u16,
        b'l' as u16,
        b'Q' as u16,
        b'u' as u16,
        b'e' as u16,
        b'u' as u16,
        b'e' as u16,
        b'S' as u16,
        b'u' as u16,
        b'b' as u16,
        b'm' as u16,
        b'i' as u16,
        b't' as u16,
        b'S' as u16,
        b'e' as u16,
        b'q' as u16,
        b'u' as u16,
        b'e' as u16,
        b'n' as u16,
        b'c' as u16,
        b'e' as u16,
        0,
    ];
    const NAME_QUEUE_SEQ: &[u16] = &[
        b'S' as u16,
        b'u' as u16,
        b'b' as u16,
        b'm' as u16,
        b'i' as u16,
        b't' as u16,
        b'S' as u16,
        b'e' as u16,
        b'q' as u16,
        b'u' as u16,
        b'e' as u16,
        b'n' as u16,
        b'c' as u16,
        b'e' as u16,
        0,
    ];
    const NAME_PARENT_HWQUEUE: &[u16] = &[
        b'P' as u16,
        b'a' as u16,
        b'r' as u16,
        b'e' as u16,
        b'n' as u16,
        b't' as u16,
        b'D' as u16,
        b'x' as u16,
        b'g' as u16,
        b'H' as u16,
        b'w' as u16,
        b'Q' as u16,
        b'u' as u16,
        b'e' as u16,
        b'u' as u16,
        b'e' as u16,
        0,
    ];
    const NAME_BRESENT: &[u16] = &[
        b'b' as u16,
        b'P' as u16,
        b'r' as u16,
        b'e' as u16,
        b's' as u16,
        b'e' as u16,
        b'n' as u16,
        b't' as u16,
        0,
    ];

    /// TDH 按名取标量属性（QueuePacket 的 hContext 等）。
    unsafe fn tdh_scalar<T: Copy>(record: *const EVENT_RECORD, name: &[u16]) -> Option<T> {
        let desc = PROPERTY_DATA_DESCRIPTOR {
            PropertyName: name.as_ptr() as u64,
            ArrayIndex: u32::MAX,
            Reserved: 0,
        };
        let mut buf = [0u8; 8];
        let size = std::mem::size_of::<T>();
        let rc = TdhGetProperty(record, None, &[desc], &mut buf[..size]);
        if rc != 0 {
            return None;
        }
        Some(std::ptr::read_unaligned(buf.as_ptr().cast::<T>()))
    }

    /// TDH 取 hContext(u64)+seq(u32)：两次单独 TdhGetProperty。
    /// 不可合并为两描述符单次调用：实机 seq 全解析为 0（描述符
    /// 输出布局与假设的紧凑 12 字节不符），dma_matched 全灭
    /// （2026-12-23 晚 diag：dma_start=stop=624、matched=0、
    /// complete_unmatched=0，即 seq=0 提前 return）。合并前
    /// matched=166 正常。省一半调用不值得丢全部 GPU 区间。
    unsafe fn tdh_context_seq(record: *const EVENT_RECORD, seq_name: &[u16]) -> Option<(u64, u32)> {
        let h_context = tdh_scalar::<u64>(record, NAME_HCONTEXT)?;
        let seq = tdh_scalar::<u32>(record, seq_name)?;
        Some((h_context, seq))
    }

    unsafe extern "system" fn event_callback(record: *mut EVENT_RECORD) {
        if record.is_null() {
            return;
        }
        let ctx = (*record).UserContext.cast::<CallbackCtx>();
        if ctx.is_null() {
            return;
        }
        let ctx = &*ctx;
        let header = &(*record).EventHeader;
        let provider = header.ProviderId;
        let id = header.EventDescriptor.Id;
        let pid = header.ProcessId;
        let ts = header.TimeStamp;
        // 回调 panic 隔离：不穿 FFI、不毒化后续采集。
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if provider == DXGI_GUID || provider == D3D9_GUID {
                if provider == DXGI_GUID {
                    ctx.counters.dxgi_raw.fetch_add(1, Ordering::Relaxed);
                    if let Some(c) = ctx.counters.dxgi_ids.get(id as usize) {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    ctx.counters.d3d9_raw.fetch_add(1, Ordering::Relaxed);
                    if let Some(c) = ctx.counters.d3d9_ids.get(id as usize) {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if !matches!(
                    id,
                    DXGI_PRESENT_START
                        | DXGI_PRESENT_STOP
                        | DXGI_PRESENT_MPO_START
                        | DXGI_PRESENT_MPO_STOP
                        | D3D9_PRESENT_START
                        | D3D9_PRESENT_STOP
                ) {
                    return;
                }
                let mut agg = lock_agg(&ctx.agg);
                match (provider == DXGI_GUID, id) {
                    (true, DXGI_PRESENT_START)
                    | (true, DXGI_PRESENT_MPO_START)
                    | (false, D3D9_PRESENT_START) => {
                        ctx.counters.present_start.fetch_add(1, Ordering::Relaxed);
                        agg.on_present_start(pid, ts);
                    }
                    (true, DXGI_PRESENT_STOP)
                    | (true, DXGI_PRESENT_MPO_STOP)
                    | (false, D3D9_PRESENT_STOP) => {
                        ctx.counters.present_stop.fetch_add(1, Ordering::Relaxed);
                        agg.on_present_stop(pid, ts);
                    }
                    _ => {}
                }
            } else if provider == DXGKRNL_GUID {
                ctx.counters.dxgkrnl_raw.fetch_add(1, Ordering::Relaxed);
                if let Some(c) = ctx.counters.dxgkrnl_ids.get(id as usize) {
                    c.fetch_add(1, Ordering::Relaxed);
                }
                if matches!(id, DXGK_PRESENT_INFO | DXGK_FLIP_INFO | DXGK_BLIT_INFO) {
                    ctx.counters.kernel_present.fetch_add(1, Ordering::Relaxed);
                    lock_agg(&ctx.agg).on_kernel_present(pid, ts);
                    return;
                }
                if matches!(id, DXGK_CONTEXT_START | DXGK_CONTEXT_DCSTART) {
                    if let Some(h_context) = tdh_scalar::<u64>(record, NAME_HCONTEXT) {
                        // DCStart 头 pid 是采集进程而非归属进程，传 0。
                        let owner = if id == DXGK_CONTEXT_START { pid } else { 0 };
                        lock_agg(&ctx.agg).on_context_start(h_context, owner);
                    }
                    return;
                }
                if matches!(id, 0x1a6 | 0x1a8) {
                    // HwQueue_Start/DCStart：父队列归属映射。
                    if let (Some(h_context), Some(parent)) = (
                        tdh_scalar::<u64>(record, NAME_HCONTEXT),
                        tdh_scalar::<u64>(record, NAME_PARENT_HWQUEUE),
                    ) {
                        lock_agg(&ctx.agg).on_hwqueue_start(h_context, parent);
                    }
                    return;
                }
                if matches!(id, DXGK_DMA_PACKET_START | DXGK_DMA_PACKET_INFO) {
                    let is_start = id == DXGK_DMA_PACKET_START;
                    if is_start {
                        ctx.counters.dma_start.fetch_add(1, Ordering::Relaxed);
                    } else {
                        ctx.counters.dma_stop.fetch_add(1, Ordering::Relaxed);
                    }
                    let Some((h_context, seq)) = tdh_context_seq(record, NAME_DMA_SEQ) else {
                        ctx.counters
                            .queue_parse_fail
                            .fetch_add(1, Ordering::Relaxed);
                        return;
                    };
                    if let Ok(mut v) = ctx.counters.dma_samples.lock() {
                        if v.len() < 8 {
                            v.push(format!(
                                "{}:ctx={:#x},seq={}",
                                if is_start { "start" } else { "stop" },
                                h_context,
                                seq
                            ));
                        }
                    }
                    // seq=0 为抢占/通知包，无 GPU 工作（PresentMon 同款）。
                    if seq == 0 {
                        ctx.counters.dma_seq_zero.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    let mut agg = lock_agg(&ctx.agg);
                    if is_start {
                        agg.on_dma_enqueue(pid, h_context, seq, ts);
                    } else {
                        agg.on_dma_complete(h_context, seq, ts);
                    }
                    return;
                }
                let is_queue_start = matches!(
                    id,
                    DXGK_QUEUE_PACKET_START | DXGK_QUEUE_PACKET_START_2 | DXGK_QUEUE_PACKET_START_3
                );
                if !is_queue_start && id != DXGK_QUEUE_PACKET_STOP {
                    return;
                }
                if is_queue_start {
                    ctx.counters.queue_start.fetch_add(1, Ordering::Relaxed);
                } else {
                    ctx.counters.queue_stop.fetch_add(1, Ordering::Relaxed);
                }
                let Some((h_context, seq)) = tdh_context_seq(record, NAME_QUEUE_SEQ) else {
                    ctx.counters
                        .queue_parse_fail
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                };
                let mut agg = lock_agg(&ctx.agg);
                if id == DXGK_QUEUE_PACKET_START {
                    let is_present: i32 = tdh_scalar(record, NAME_BRESENT).unwrap_or(0);
                    agg.on_queue_submit(pid, h_context, seq, is_present != 0, ts);
                } else if is_queue_start {
                    // WAIT/SIGNAL 监控包只作阻塞，不计工作。
                    agg.on_queue_wait(pid, h_context, seq, ts);
                } else {
                    agg.on_queue_complete(h_context, seq, ts);
                }
            }
        }));
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// EnableTraceEx2 + 事件 ID 过滤器（PresentMon FilteredProvider
    /// 同款：Version2、IGNORE_KEYWORD_0、FilterIn ID 列表）。
    /// 过滤器启用失败时回退无过滤启用（keyword 已收窄，量可控）。
    unsafe fn enable_filtered(
        control: CONTROLTRACE_HANDLE,
        guid: &GUID,
        any_keyword: u64,
        ids: &[u16],
        source_id: GUID,
    ) -> windows::Win32::Foundation::WIN32_ERROR {
        // EVENT_FILTER_EVENT_ID 布局：BOOLEAN FilterIn / UCHAR
        // Reserved / USHORT Count / USHORT Events[]，events 在
        // 偏移 4。filter_in 写 i32 会把 Count 顶到偏移 6，内核
        // 在偏移 2 读到 Count=0，过滤器形同虚设（64k 事件/5s
        // 且 QueuePacket 不进，2026-12-23 实机）。
        #[repr(C)]
        struct FilterIds {
            filter_in: u8,
            reserved: u8,
            count: u16,
            events: [u16; 32],
        }
        debug_assert_eq!(std::mem::offset_of!(FilterIds, events), 4);
        let mut filter = FilterIds {
            filter_in: 1,
            reserved: 0,
            count: ids.len() as u16,
            events: [0; 32],
        };
        filter.events[..ids.len()].copy_from_slice(ids);
        let mut desc = EVENT_FILTER_DESCRIPTOR {
            Ptr: &mut filter as *mut FilterIds as u64,
            Size: (std::mem::offset_of!(FilterIds, events) + ids.len() * std::mem::size_of::<u16>())
                as u32,
            Type: EVENT_FILTER_TYPE_EVENT_ID,
        };
        let params = ENABLE_TRACE_PARAMETERS {
            Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
            EnableProperty: EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0,
            ControlFlags: 0,
            // PresentMon 同款：SourceId = 会话 GUID。
            SourceId: source_id,
            EnableFilterDesc: &mut desc,
            FilterDescCount: 1,
        };
        let rc = EnableTraceEx2(control, guid, 1, 5, any_keyword, 0, 0, Some(&params));
        if rc.0 != 0 {
            return EnableTraceEx2(control, guid, 1, 5, any_keyword, 0, 0, None);
        }
        rc
    }

    /// 手写 ETW 实时会话（不用 ferrisetw：其 EventFilter/SourceId/
    /// ProcessTrace 起始时间/ClientContext=QPC 等封装细节在实机上
    /// 表现为三 provider 全零事件，2026-12-23）。参数对照
    /// PresentMon/GPUView：StartTrace → OpenTrace+ProcessTrace 线程
    /// → EnableTraceEx2（level 5、无事件过滤器、无 EnableParameters）；
    /// keyword 取宽口径（DXGI/D3D9 0xf、DxgKrnl 全位），回调内按
    /// provider+事件 ID 过滤；ClientContext=2 系统时间与
    /// now_100ns 同钟。
    struct EtwSession {
        control: CONTROLTRACE_HANDLE,
        process: PROCESSTRACE_HANDLE,
        thread: Option<std::thread::JoinHandle<()>>,
        ctx: *mut CallbackCtx,
        name: String,
    }

    // 句柄只在本结构内使用，stop 时序保证线程先退出再释放 ctx。
    unsafe impl Send for EtwSession {}

    impl EtwSession {
        fn start(
            name: &str,
            session_guid: GUID,
            agg: Arc<Mutex<Aggregator>>,
            counters: Arc<EventCounters>,
        ) -> Result<Self, (Option<u32>, String)> {
            unsafe {
                // EVENT_TRACE_PROPERTIES 后跟会话名缓冲。
                #[repr(C)]
                struct Props {
                    props: EVENT_TRACE_PROPERTIES,
                    name: [u16; 128],
                }
                let mut boxed = Box::new(Props {
                    props: EVENT_TRACE_PROPERTIES::default(),
                    name: [0; 128],
                });
                let name_w = wide(name);
                if name_w.len() > boxed.name.len() {
                    return Err((None, "session name too long".into()));
                }
                boxed.name[..name_w.len()].copy_from_slice(&name_w);
                boxed.props.Wnode.BufferSize = std::mem::size_of::<Props>() as u32;
                boxed.props.Wnode.Guid = session_guid;
                boxed.props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
                boxed.props.Wnode.ClientContext = 2; // 系统时间 100ns
                boxed.props.BufferSize = super::ETW_BUFFER_KB; // KB（事件已内核过滤，量小；64KB×64 上限映射过大）
                boxed.props.MinimumBuffers = super::ETW_MIN_BUFFERS;
                boxed.props.MaximumBuffers = super::ETW_MAX_BUFFERS;
                // 不设 NO_PER_PROCESSOR_BUFFERING：与 PresentMon
                // 一致用每处理器缓冲，游戏多核事件不抢同一块。
                boxed.props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
                boxed.props.FlushTimer = 1;
                boxed.props.LoggerNameOffset = std::mem::offset_of!(Props, name) as u32;
                let mut control = CONTROLTRACE_HANDLE { Value: 0 };
                let rc = StartTraceW(&mut control, PCWSTR(name_w.as_ptr()), &mut boxed.props);
                if rc.0 != 0 {
                    return Err((Some(rc.0), format!("StartTraceW rc={}", rc.0)));
                }
                // OpenTrace（实时消费）+ ProcessTrace 线程先行，
                // 再 EnableTraceEx2（PresentMon 顺序）。
                let ctx = Box::into_raw(Box::new(CallbackCtx { agg, counters }));
                let mut logfile: EVENT_TRACE_LOGFILEW = std::mem::zeroed();
                logfile.LoggerName = PWSTR(name_w.as_ptr().cast_mut());
                logfile.Anonymous1.ProcessTraceMode =
                    PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
                logfile.Anonymous2.EventRecordCallback = Some(event_callback);
                logfile.Context = ctx.cast::<c_void>();
                let process = OpenTraceW(&mut logfile);
                if process.Value == u64::MAX {
                    let _ = stop_by_handle(control, name);
                    drop(Box::from_raw(ctx));
                    return Err((None, "OpenTraceW failed".into()));
                }
                let thread = std::thread::spawn(move || {
                    let handle = PROCESSTRACE_HANDLE {
                        Value: process.Value,
                    };
                    let _ = ProcessTrace(&[handle], None, None);
                });
                // keyword 按 PresentMon FilteredProvider 口径：any =
                // 所需事件 keyword（去 Performance 高位后）并集，
                // all = 交集（DxgKrnl 为 0）。DxgKrnl：Present 类
                // 0x8000001 | QueuePacket/DmaPacket 0x1 |
                // Context/HwQueue 0x840 = 0x8000841。只给 Base 0x1
                // 时 QueuePacket 不进（实机 queue_start=0），须与
                // PresentMon 的事件集+keyword 并集一致。事件 ID
                // 过滤器在内核层只放行所需 ID，量可控。
                for (guid, any, ids) in [
                    (
                        DXGI_GUID,
                        0x2u64,
                        &[
                            DXGI_PRESENT_START,
                            DXGI_PRESENT_STOP,
                            DXGI_PRESENT_MPO_START,
                            DXGI_PRESENT_MPO_STOP,
                        ][..],
                    ),
                    (
                        D3D9_GUID,
                        0x2u64,
                        &[D3D9_PRESENT_START, D3D9_PRESENT_STOP][..],
                    ),
                    (
                        DXGKRNL_GUID,
                        0x800_0841u64,
                        &[
                            // PresentMon mTrackDisplay + mTrackGPU 事件集
                            0xab, // PresentHistory_Start
                            DXGK_BLIT_INFO,
                            0x1f5, // BlitCancel_Info
                            DXGK_FLIP_INFO,
                            0x10a, // IndependentFlip_Info
                            0xfc,  // FlipMultiPlaneOverlay_Info
                            0x17e, // HSyncDPCMultiPlane_Info
                            0x111, // VSyncDPCMultiPlane_Info
                            0x74,  // MMIOFlip_Info
                            0x103, // MMIOFlipMultiPlaneOverlay_Info
                            DXGK_PRESENT_INFO,
                            0xac, // PresentHistory_Info
                            0xd7, // PresentHistoryDetailed_Start
                            DXGK_QUEUE_PACKET_START,
                            DXGK_QUEUE_PACKET_START_2,
                            DXGK_QUEUE_PACKET_START_3,
                            DXGK_QUEUE_PACKET_STOP,
                            0x11,  // VSyncDPC_Info
                            0x20,  // Context_DCStart
                            0x1e,  // Context_Start
                            0x1f,  // Context_Stop
                            0x1d,  // Device_DCStart
                            0x1b,  // Device_Start
                            0x1c,  // Device_Stop
                            0x1a8, // HwQueue_DCStart
                            0x1a6, // HwQueue_Start
                            0x1a7, // HwQueue_Stop
                            0xb1,  // DmaPacket_Info
                            0xaf,  // DmaPacket_Start
                        ][..],
                    ),
                ] {
                    let rc = enable_filtered(control, &guid, any, ids, session_guid);
                    if rc.0 != 0 {
                        let mut session = EtwSession {
                            control,
                            process,
                            thread: Some(thread),
                            ctx,
                            name: name.to_string(),
                        };
                        session.stop();
                        return Err((Some(rc.0), format!("EnableTraceEx2 rc={}", rc.0)));
                    }
                }
                Ok(EtwSession {
                    control,
                    process,
                    thread: Some(thread),
                    ctx,
                    name: name.to_string(),
                })
            }
        }

        fn stop(&mut self) {
            unsafe {
                let _ = stop_by_handle(self.control, &self.name);
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
                let _ = CloseTrace(self.process);
                if !self.ctx.is_null() {
                    drop(Box::from_raw(self.ctx));
                    self.ctx = std::ptr::null_mut();
                }
            }
        }
    }

    impl Drop for EtwSession {
        fn drop(&mut self) {
            self.stop();
        }
    }

    unsafe fn stop_by_handle(control: CONTROLTRACE_HANDLE, name: &str) -> u32 {
        #[repr(C)]
        struct Props {
            props: EVENT_TRACE_PROPERTIES,
            name: [u16; 128],
        }
        let mut boxed = Box::new(Props {
            props: EVENT_TRACE_PROPERTIES::default(),
            name: [0; 128],
        });
        boxed.props.Wnode.BufferSize = std::mem::size_of::<Props>() as u32;
        boxed.props.LoggerNameOffset = std::mem::offset_of!(Props, name) as u32;
        let name_w = wide(name);
        ControlTraceW(
            control,
            PCWSTR(name_w.as_ptr()),
            &mut boxed.props,
            EVENT_TRACE_CONTROL_STOP,
        )
        .0
    }

    /// 按名停会话（孤儿清理/shutdown；只停自己的名字）。
    pub fn stop_trace_by_name(name: &str) {
        unsafe {
            let _ = stop_by_handle(CONTROLTRACE_HANDLE { Value: 0 }, name);
        }
    }

    /// ETW 帧数据源：懒启动、失败限频重试、Drop 停会话。
    pub struct FrameSource {
        agg: Arc<Mutex<Aggregator>>,
        trace: Option<EtwSession>,
        attempt: Option<Instant>,
        parallel: bool,
        active_name: Option<String>,
        last_error: Option<String>,
        failures: u32,
        counters: Arc<EventCounters>,
        started_at: Option<Instant>,
        events_at_start: u64,
        restarts: u32,
        descendant_cache: Option<(u32, Instant, Vec<u32>)>,
        /// dwm.exe PID 缓存（30s）：此前每轮查询全进程快照找 dwm。
        dwm_cache: Option<(Instant, Option<u32>)>,
        /// --diag 专用会话名（带 PID 唯一名），不停同名会话。
        diag_name: Option<String>,
        /// query 计数：每 120 次（2Hz 约 60s）回收聚合器峰值容量。
        queries: u64,
    }

    impl FrameSource {
        pub fn new(parallel: bool) -> Self {
            Self {
                agg: Arc::new(Mutex::new(Aggregator::new())),
                trace: None,
                attempt: None,
                parallel,
                active_name: None,
                last_error: None,
                failures: 0,
                counters: Arc::new(EventCounters::default()),
                started_at: None,
                events_at_start: 0,
                restarts: 0,
                descendant_cache: None,
                dwm_cache: None,
                diag_name: None,
                queries: 0,
            }
        }

        pub fn new_diag(parallel: bool) -> Self {
            let mut source = Self::new(parallel);
            source.diag_name = Some(super::diag_session_name(parallel, std::process::id()));
            source
        }

        fn ensure_started(&mut self) {
            if super::ETW_STOPPED.load(Ordering::SeqCst) {
                return;
            }
            if self.trace.is_some() {
                // 自愈：启动后 12 秒仍零原始事件判定会话已死，
                // 丢弃用唯一名重启。
                let dead = self.started_at.is_some_and(|at| {
                    at.elapsed() >= Duration::from_secs(12)
                        && self.counters.total() == self.events_at_start
                });
                if !dead {
                    return;
                }
                self.trace = None;
                self.active_name = None;
                self.started_at = None;
                self.failures = self.failures.max(1);
                self.restarts = self.restarts.saturating_add(1);
                self.attempt = None;
            }
            let backoff = Duration::from_secs((2u64 << self.failures.min(3)).min(10));
            if self.attempt.is_some_and(|at| at.elapsed() < backoff) {
                return;
            }
            self.attempt = Some(Instant::now());
            let base_name: String = if let Some(diag) = &self.diag_name {
                diag.clone()
            } else if self.failures == 0 {
                session_name(self.parallel).to_string()
            } else {
                format!("{}-{}", session_name(self.parallel), std::process::id())
            };
            // rc=183（ERROR_ALREADY_EXISTS：同名或同 GUID 会话已
            // 存在）时换唯一名 + 新 GUID 立即重试，最多 4 次；
            // 每会话 GUID 本就唯一，183 多为同名孤儿未清干净。
            let mut last_err = String::new();
            for retry in 0..4u32 {
                let name = if retry == 0 {
                    base_name.clone()
                } else {
                    format!("{base_name}-{}-{retry}", std::process::id())
                };
                // 停同名孤儿（只停自己的名字）；diag 唯一名与
                // 重试唯一名跳过，绝不干扰运行中正式版。
                if self.diag_name.is_none() && retry == 0 {
                    stop_trace_by_name(&name);
                }
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let guid = guid_from_bytes(super::session_guid_bytes(
                    std::process::id(),
                    self.failures.wrapping_add(retry),
                    nanos,
                    self.parallel,
                ));
                match EtwSession::start(
                    &name,
                    guid,
                    Arc::clone(&self.agg),
                    Arc::clone(&self.counters),
                ) {
                    Ok(trace) => {
                        self.trace = Some(trace);
                        self.active_name = Some(name);
                        self.last_error = None;
                        self.started_at = Some(Instant::now());
                        self.events_at_start = self.counters.total();
                        if self.restarts == 0 {
                            self.failures = 0;
                        }
                        return;
                    }
                    Err((rc, e)) => {
                        last_err = e;
                        if rc != Some(183) {
                            break;
                        }
                    }
                }
            }
            self.trace = None;
            self.last_error = Some(last_err);
            self.failures = self.failures.saturating_add(1);
        }

        pub fn query(&mut self) -> FrameValues {
            self.ensure_started();
            let Some(fg_pid) = foreground_pid() else {
                return FrameValues::zero();
            };
            let now_ts = now_100ns();
            // 始终枚举子孙（2s 缓存）：浏览器主进程有帧时 GPU
            // 子进程才是视频帧/GPU 区间所在，只在主进程无帧时
            // 枚举会漏掉它（Edge 视频 GPU BUSY 显示 --）。
            let descendants = self.descendants(fg_pid);
            let dwm = match self.dwm_cache {
                Some((at, pid)) if at.elapsed() < Duration::from_secs(30) => pid,
                _ => {
                    let pid = dwm_pid();
                    self.dwm_cache = Some((Instant::now(), pid));
                    pid
                }
            };
            self.queries = self.queries.wrapping_add(1);
            let mut agg = lock_agg(&self.agg);
            if self.queries % 120 == 0 {
                agg.compact_capacities();
            }
            agg.query_with_dwm(fg_pid, &descendants, dwm, now_ts)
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

    impl FrameSource {
        fn diag(&mut self) -> String {
            let mut out = String::new();
            out.push_str(
                "hint=run diag with a game in foreground; desktop idle may have no Present events\n",
            );
            out.push_str(&format!(
                "session={} parallel={} etw_stopped={}\n",
                self.diag_name
                    .as_deref()
                    .unwrap_or_else(|| session_name(self.parallel)),
                self.parallel,
                super::ETW_STOPPED.load(Ordering::SeqCst)
            ));
            let v1 = self.query();
            std::thread::sleep(Duration::from_millis(5000));
            let v2 = self.query();
            out.push_str(&format!(
                "trace_started={} active_name={:?} failures={} restarts={} last_error={:?}\n",
                self.trace.is_some(),
                self.active_name,
                self.failures,
                self.restarts,
                self.last_error
            ));
            out.push_str(&format!("{}\n", self.counters.describe()));
            let fg = foreground_pid();
            out.push_str(&format!("fg_pid={fg:?}\n"));
            if let Some(fg) = fg {
                out.push_str(&format!("fg_tree={:?}\n", self.descendants(fg)));
            }
            let (pids, frames, last_ts) = lock_agg(&self.agg).stats();
            let age_ms = last_ts.map(|ts| (now_100ns() - ts) as f64 / 10_000.0);
            out.push_str(&format!(
                "tracked_pids={pids} ring_frames={frames} last_frame_age_ms={age_ms:?}\n"
            ));
            out.push_str(&format!("{}\n", lock_agg(&self.agg).diag_stats()));
            out.push_str(&format!(
                "values_t0={:?}\nvalues_t1={:?}\n",
                v1.pairs(),
                v2.pairs()
            ));
            out
        }
    }

    pub fn diag_frames(parallel: bool) -> String {
        FrameSource::new_diag(parallel).diag()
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

    /// dwm.exe PID（桌面帧回退；ToolHelp 按名找，找不到 None）。
    fn dwm_pid() -> Option<u32> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut found = None;
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let is_dwm = entry.szExeFile[..8]
                        .iter()
                        .zip(b"dwm.exe\0".iter())
                        .all(|(&c, &b)| c == b as u16);
                    if is_dwm {
                        found = Some(entry.th32ProcessID);
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = windows::Win32::Foundation::CloseHandle(snapshot);
            found
        }
    }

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

/// --diag 帧段：以带 PID 唯一会话名启动 ETW（不干扰运行中正式版），
/// 等约 5s 后报告状态与五键；建议游戏前台时运行。
pub fn diag_frames(parallel: bool) -> String {
    #[cfg(windows)]
    {
        win::diag_frames(parallel)
    }
    #[cfg(not(windows))]
    {
        let _ = parallel;
        "frames: windows only\n".into()
    }
}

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
    fn session_guid_unique_per_session() {
        let a = super::session_guid_bytes(100, 0, 1_000_000, false);
        assert_ne!(a, super::session_guid_bytes(101, 0, 1_000_000, false));
        assert_ne!(a, super::session_guid_bytes(100, 1, 1_000_000, false));
        assert_ne!(a, super::session_guid_bytes(100, 0, 1_000_001, false));
        assert_ne!(a, super::session_guid_bytes(100, 0, 1_000_000, true));
        assert_eq!(a[6] >> 4, 4);
        assert_eq!(a[8] >> 6, 2);
    }

    #[test]
    fn session_names_isolated() {
        assert_eq!(session_name(false), "hwdash-fps-rust");
        assert_eq!(session_name(true), "hwdash-fps-rust-parallel");
        assert_ne!(session_name(false), "hwdash-fps");
        assert_ne!(session_name(true), "hwdash-fps");
        // diag 名带 PID 且与两固定名都不同，不会互相停会话
        assert_eq!(diag_session_name(false, 123), "hwdash-fps-rust-diag-123");
        assert_ne!(diag_session_name(false, 123), session_name(false));
        assert_ne!(diag_session_name(true, 123), session_name(true));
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
                                       // 本帧工作区间 [cpu_start+5ms, present_start+3ms] 长 2ms；
                                       // CPUStart=上一帧 Present_Stop（cpu_start-5.5ms），
                                       // Latency=10.5ms（旧按开始时刻归帧时该区间被
                                       // present_start 上界排除、靠上一帧区间凑出 0.5，
                                       // 是错位一帧的假象）。
        assert_eq!(v.gpu_busy, "2.0");
        assert_eq!(v.gpu_latency, "10.5");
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
    fn kernel_present_and_dwm_fallback() {
        let mut agg = Aggregator::new();
        // dwm(3) 内核 Present 每 16ms；前台 explorer(1) 无帧。
        for frame in 0..150i64 {
            agg.on_kernel_present(3, frame * 16 * MS);
        }
        let v = agg.query_with_dwm(1, &[], Some(3), 2400 * MS);
        assert_eq!(v.frametime, "16.0");
        // 有 DXGI Present 的 pid 内核事件不双计
        let mut agg2 = Aggregator::new();
        for frame in 0..150i64 {
            agg2.on_present_start(5, frame * 10 * MS);
            agg2.on_present_stop(5, frame * 10 * MS + MS);
            agg2.on_kernel_present(5, frame * 10 * MS + MS);
        }
        assert_eq!(agg2.query(5, &[], 1500 * MS).frametime, "10.0");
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

    /// 普通上下文（非 HWS）：GPU 工作走 DmaPacket 入队/完成，
    /// QueuePacket 只有 WAIT 包。复刻 2026-12-23 实机事件形态。
    #[test]
    fn aggregator_dma_busy_and_latency() {
        let mut agg = Aggregator::new();
        let pid = 11;
        let ctx = 0x5000u64;
        for frame in 0..150i64 {
            let cpu_start = frame * 10 * MS;
            let present_start = cpu_start + 4 * MS;
            // WAIT 包（不计工作）+ DMA 工作包 cpu_start+1ms 入队、
            // present_start+2ms 完成（5ms）。
            agg.on_queue_wait(pid, ctx, (frame * 2) as u32, cpu_start);
            // DMA 头 pid 是调度上下文（如 System=4），不可信：
            // 归因靠 WAIT 包登记的映射，头 pid 不得覆盖。
            agg.on_dma_enqueue(4, ctx, (frame + 1) as u32, cpu_start + MS);
            agg.on_present_start(pid, present_start);
            agg.on_present_stop(pid, present_start + MS / 2);
            agg.on_dma_complete(ctx, (frame + 1) as u32, present_start + 2 * MS);
        }
        let v = agg.query(pid, &[], 1500 * MS);
        assert_eq!(v.fps, "100.0");
        assert_eq!(v.gpu_busy, "5.0");
        assert_eq!(v.gpu_latency, "6.5");
    }

    /// 上下文在会话开始前已存在（只有 DCStart、无归属）：DMA
    /// 区间先暂存，QueuePacket 头 pid 学到归属、帧出现后交付，
    /// 不丢弃。复刻桌面 dwm 形态。
    #[test]
    fn dma_intervals_stashed_until_pid_learned() {
        let mut agg = Aggregator::new();
        let pid = 21;
        let ctx = 0x6000u64;
        agg.on_context_start(ctx, 0); // DCStart：无归属
        for frame in 0..150i64 {
            let cpu_start = frame * 10 * MS;
            let present_start = cpu_start + 4 * MS;
            agg.on_dma_enqueue(4, ctx, (frame + 1) as u32, cpu_start + MS);
            agg.on_dma_complete(ctx, (frame + 1) as u32, present_start + 2 * MS);
            // 第 10 帧起 WAIT 包带真实 pid，学到归属后暂存交付。
            if frame >= 10 {
                agg.on_queue_wait(pid, ctx, (frame * 2) as u32, cpu_start);
            }
            agg.on_present_start(pid, present_start);
            agg.on_present_stop(pid, present_start + MS / 2);
        }
        let v = agg.query(pid, &[], 1500 * MS);
        assert_eq!(v.gpu_busy, "5.0");
        assert!(agg.diag_stats().contains("dma_matched=150"));
        assert!(agg.diag_stats().contains("intervals_pending=0"));
    }

    /// 内核 Present 帧：GPU 工作在上一帧 Present 之前就开始
    /// （长帧），区间与窗口重叠部分计入本帧，不整段丢弃。
    #[test]
    fn kernel_frame_counts_overlapping_interval() {
        let mut agg = Aggregator::new();
        let pid = 31;
        let ctx = 0x7000u64;
        agg.on_context_start(ctx, pid);
        for frame in 0..150i64 {
            let present = frame * 16 * MS;
            // 工作 [present-20ms, present+2ms]，开始早于 cpu_start
            // （上一帧 Present 时刻 present-16ms）。
            agg.on_dma_enqueue(4, ctx, (frame + 1) as u32, present - 20 * MS);
            agg.on_kernel_present(pid, present);
            agg.on_dma_complete(ctx, (frame + 1) as u32, present + 2 * MS);
        }
        let v = agg.query_with_dwm(1, &[], Some(pid), 2400 * MS);
        // 窗口 [prev_present, next_present] 内重叠 16ms 满帧忙。
        assert_eq!(v.gpu_busy, "16.0");
    }

    /// 帧 pid 与区间 pid 完全对不上（归属永不学到）：GPU
    /// Busy/Latency 用全局区间回退，不恒 0。
    #[test]
    fn gpu_busy_falls_back_to_global_intervals() {
        let mut agg = Aggregator::new();
        let pid = 41;
        let ctx = 0x8000u64; // 无归属上下文，区间永不交付
        for frame in 0..150i64 {
            let cpu_start = frame * 10 * MS;
            let present_start = cpu_start + 4 * MS;
            agg.on_dma_enqueue(4, ctx, (frame + 1) as u32, cpu_start + MS);
            agg.on_present_start(pid, present_start);
            agg.on_present_stop(pid, present_start + MS / 2);
            agg.on_dma_complete(ctx, (frame + 1) as u32, present_start + 2 * MS);
        }
        let v = agg.query(pid, &[], 1500 * MS);
        assert_eq!(v.gpu_busy, "5.0");
        assert_eq!(v.gpu_latency, "6.5");
        assert!(agg.diag_stats().contains("busy_source=global"));
        assert!(agg.diag_stats().contains("global_intervals="));
    }

    #[test]
    fn contexts_capped_with_eviction() {
        let mut agg = Aggregator::new();
        for i in 0..(MAX_CONTEXTS as u64 + 10) {
            agg.on_queue_submit(1, 0x10000 + i, 1, false, i as i64 * MS);
        }
        assert_eq!(agg.contexts.len(), MAX_CONTEXTS);
        // 最旧的被淘汰，最新的保留
        assert!(!agg.contexts.contains_key(&(0x10000, false)));
        assert!(agg
            .contexts
            .contains_key(&(0x10000 + MAX_CONTEXTS as u64 + 9, false)));
    }
    #[test]
    fn compact_capacities_shrinks_peak_and_intervals_capped() {
        let mut agg = Aggregator::new();
        let (pid, ctx) = (7u32, 0x7000u64);
        agg.on_context_start(ctx, pid);
        agg.on_present_start(pid, 0);
        // 撑大队列与区间：提交远超上限的包并全部完成交付。
        for seq in 1..=(MAX_PID_INTERVALS as u32 + 500) {
            agg.on_dma_enqueue(pid, ctx, seq, seq as i64 * MS);
            agg.on_dma_complete(ctx, seq, seq as i64 * MS + MS / 2);
        }
        let st = agg.pids.get(&pid).unwrap();
        assert!(st.intervals.len() <= MAX_PID_INTERVALS);
        let queue_cap_before = agg.contexts[&(ctx, true)].queue.capacity();
        agg.compact_capacities();
        let queue_cap_after = agg.contexts[&(ctx, true)].queue.capacity();
        assert!(queue_cap_after <= queue_cap_before);
        assert!(queue_cap_after < 1024);
    }

    /// Edge 形态：主进程有 UI 帧但无 GPU 区间，GPU 子进程有
    /// 视频帧+区间。查询应选子进程帧环，GPU Busy 不显示 --。
    #[test]
    fn query_prefers_descendant_ring_with_gpu() {
        let mut agg = Aggregator::new();
        let (main_pid, gpu_pid, ctx) = (100u32, 101u32, 0x9000u64);
        agg.on_context_start(ctx, gpu_pid);
        for frame in 0..150i64 {
            let t = frame * 16 * MS;
            agg.on_present_start(main_pid, t);
            agg.on_present_stop(main_pid, t + MS);
            agg.on_dma_enqueue(4, ctx, (frame + 1) as u32, t + MS);
            agg.on_present_start(gpu_pid, t + 2 * MS);
            agg.on_present_stop(gpu_pid, t + 3 * MS);
            agg.on_dma_complete(ctx, (frame + 1) as u32, t + 7 * MS);
        }
        let v = agg.query(main_pid, &[gpu_pid], 2400 * MS);
        assert_ne!(v.gpu_busy, "0");
        assert!(agg.diag_stats().contains("selected_pid=101"));
    }

    /// 完成 seq 与队列不精确匹配（提交事件丢失/栅栏乱序）：
    /// 按序号单调性完成，区间不整段丢失。
    #[test]
    fn complete_with_unmatched_seq_still_counts() {
        let mut agg = Aggregator::new();
        let (pid, ctx) = (55u32, 0xa000u64);
        agg.on_context_start(ctx, pid);
        for frame in 0..150i64 {
            let t = frame * 16 * MS;
            agg.on_queue_submit(pid, ctx, (frame * 2) as u32, false, t + MS);
            agg.on_present_start(pid, t + 4 * MS);
            agg.on_present_stop(pid, t + 5 * MS);
            // 完成事件 seq 跳号（奇数从未提交）。
            agg.on_queue_complete(ctx, (frame * 2 + 1) as u32, t + 7 * MS);
        }
        let v = agg.query(pid, &[], 2400 * MS);
        assert_ne!(v.gpu_busy, "0");
    }

    /// HwQueue 父队列映射：QueuePacket hContext=ParentDxgHwQueue
    /// 时区间交付到上下文归属 pid。
    #[test]
    fn hwqueue_parent_maps_to_context_pid() {
        let mut agg = Aggregator::new();
        let (pid, ctx, parent) = (66u32, 0xb000u64, 0xb100u64);
        agg.on_context_start(ctx, pid);
        agg.on_hwqueue_start(ctx, parent);
        for frame in 0..150i64 {
            let t = frame * 16 * MS;
            agg.on_queue_submit(pid, parent, (frame + 1) as u32, false, t + MS);
            agg.on_present_start(pid, t + 4 * MS);
            agg.on_present_stop(pid, t + 5 * MS);
            agg.on_queue_complete(parent, (frame + 1) as u32, t + 7 * MS);
        }
        let v = agg.query(pid, &[], 2400 * MS);
        assert_ne!(v.gpu_busy, "0");
    }
}
