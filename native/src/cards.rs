//! 卡片绘制（第 2 波 A 线）：主题、布局、全部监控卡片。只读 AppState，只管画。
//! 签名冻结（见 docs/contracts.md）。
//!
//! 字段/键名/格式化/阈值依据 docs/contracts.md。
//! 与任务描述的两处出入（以 sidecar 实际键名为准，不编造字段）：
//! - sidecar 无 1%/0.1% Low、硬盘容量/占用、网卡 IP 键（见 docs/contracts.md），
//!   Storage 只画盘符/温度/读写速率；Network 只画速率/累计下载。
//! - UPTIME 卡四读数/四曲线 = CPU 功耗 / GPU 功耗 / FPS / 插座整机功耗（量程 150W/350W/144/600W），
//!   Frames 卡 = FrameTime/GPU Busy/GPU Lat/CPU Busy 四列（均与旧版一致）。
use crate::contract::{AppState, CardKind, Color, ConnStatus, RectF, Settings};
use crate::render::{FontFamily, Renderer, TextAlign, TextStyle};
use std::collections::VecDeque;

// ---------------------------------------------------------------------------
// 主题（docs/contracts.md 变量表）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub bg: Color,
    pub panel: Color,
    pub panel_border: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub track: Color,
    pub good: Color,
    pub warn: Color,
    pub bad: Color,
}

/// Theme 冻结字段之外的旧版变量（渐变、图表色、次强调色、分隔线），内部使用。
#[derive(Debug, Clone, Copy)]
struct Extras {
    accent2: Color,
    grad1: Color,
    grad2: Color,
    border: Color,
    chart_cpu: Color,
    chart_gpu: Color,
    chart_fps: Color,
    chart_plug: Color,
}

fn hex(s: &str) -> Color {
    Color::from_hex(s).unwrap_or(Color::rgb(0.0, 0.0, 0.0))
}
fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a)
}

/// bg=bg-main、panel=glass-bg、panel_border=glass-border、text=text-primary、
/// muted=text-secondary、track=border-color、good=success、warn=warning、bad=danger。
/// 未知主题回 dark（与旧版无 class 用 :root 一致）。
pub fn theme_for(settings: &Settings) -> Theme {
    match settings.theme.as_str() {
        "light" => Theme {
            bg: hex("#f5f6f8"),
            panel: rgba(255, 255, 255, 0.85),
            panel_border: rgba(0, 0, 0, 0.08),
            text: hex("#1a1d24"),
            muted: hex("#6b7280"),
            accent: hex("#0088ff"),
            track: rgba(0, 0, 0, 0.08),
            good: hex("#00c853"),
            warn: hex("#ff9100"),
            bad: hex("#ff1744"),
        },
        "tesla" => Theme {
            bg: hex("#121212"),
            panel: rgba(35, 35, 38, 0.8),
            panel_border: rgba(255, 255, 255, 0.08),
            text: hex("#ffffff"),
            muted: hex("#a5a5a5"),
            accent: hex("#e82127"),
            track: rgba(255, 255, 255, 0.06),
            good: hex("#34c759"),
            warn: hex("#ff9500"),
            bad: hex("#ff3b30"),
        },
        "ferrari" => Theme {
            bg: hex("#fafafa"),
            panel: rgba(255, 255, 255, 0.9),
            panel_border: rgba(239, 26, 45, 0.15),
            text: hex("#0c0c0c"),
            muted: hex("#666666"),
            accent: hex("#ef1a2d"),
            track: rgba(0, 0, 0, 0.08),
            good: hex("#00a650"),
            warn: hex("#ff8c00"),
            bad: hex("#ef1a2d"),
        },
        _ => Theme {
            // dark（默认 :root）
            bg: hex("#0f1115"),
            panel: rgba(25, 28, 35, 0.7),
            panel_border: rgba(255, 255, 255, 0.1),
            text: hex("#f0f0f5"),
            muted: hex("#8a919c"),
            accent: hex("#00d4ff"),
            track: rgba(255, 255, 255, 0.08),
            good: hex("#00d491"),
            warn: hex("#ffb347"),
            bad: hex("#ff4d6a"),
        },
    }
}

fn extras_for(settings: &Settings) -> Extras {
    match settings.theme.as_str() {
        "light" => Extras {
            accent2: hex("#00c853"),
            grad1: rgba(0, 136, 255, 0.06),
            grad2: rgba(255, 107, 53, 0.04),
            border: rgba(0, 0, 0, 0.08),
            chart_cpu: hex("#d500f9"),
            chart_gpu: hex("#00b0ff"),
            chart_fps: hex("#ffd600"),
            chart_plug: hex("#00a152"),
        },
        "tesla" => Extras {
            accent2: hex("#34c759"),
            grad1: rgba(232, 33, 39, 0.05),
            grad2: rgba(0, 0, 0, 0.08),
            border: rgba(255, 255, 255, 0.06),
            chart_cpu: hex("#ff3b30"),
            chart_gpu: hex("#007aff"),
            chart_fps: hex("#34c759"),
            chart_plug: hex("#ff9500"),
        },
        "ferrari" => Extras {
            accent2: hex("#000000"),
            grad1: rgba(239, 26, 45, 0.06),
            grad2: rgba(255, 242, 0, 0.05),
            border: rgba(0, 0, 0, 0.08),
            chart_cpu: hex("#ef1a2d"),
            chart_gpu: hex("#000000"),
            chart_fps: hex("#ffd700"),
            chart_plug: hex("#009444"),
        },
        _ => Extras {
            accent2: hex("#00ff88"),
            grad1: rgba(0, 212, 255, 0.06),
            grad2: rgba(255, 0, 128, 0.04),
            border: rgba(255, 255, 255, 0.08),
            chart_cpu: hex("#91ade8"),
            chart_gpu: hex("#83c0a6"),
            chart_fps: hex("#dec784"),
            chart_plug: hex("#d8a2c8"),
        },
    }
}

// ---------------------------------------------------------------------------
// 阈值变色（utils/colors.ts，analysis §2.1）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    Temp,
    Dimm,
    Fan,
    Load,
    VoltCpu,
    VoltGpu,
    Ram,
}

impl Metric {
    fn thresholds(self) -> [f64; 3] {
        match self {
            Metric::Temp => [55.0, 70.0, 80.0],
            Metric::Dimm => [45.0, 45.0, 55.0], // 跳过 success 档
            Metric::Fan => [1000.0, 1200.0, 1500.0],
            Metric::Load => [15.0, 50.0, 80.0],
            Metric::VoltCpu => [1.1, 1.2, 1.3],
            Metric::VoltGpu => [0.9, 0.95, 1.05],
            Metric::Ram => [50.0, 75.0, 85.0],
        }
    }
}

/// getValueColor：<t0 主色 / <t1 success / <t2 warning / ≥t2 danger。缺失回 muted。
fn value_color(theme: &Theme, val: Option<f64>, metric: Metric) -> Color {
    let Some(v) = val.filter(|v| v.is_finite()) else {
        return theme.muted;
    };
    let t = metric.thresholds();
    if v < t[0] {
        theme.text
    } else if v < t[1] {
        theme.good
    } else if v < t[2] {
        theme.warn
    } else {
        theme.bad
    }
}

/// getGlowColor（温度竖条）：第一档为 accent 而非主色。
fn glow_color(theme: &Theme, val: Option<f64>, metric: Metric) -> Color {
    let Some(v) = val.filter(|v| v.is_finite()) else {
        return theme.muted;
    };
    let t = metric.thresholds();
    if v < t[0] {
        theme.accent
    } else if v < t[1] {
        theme.good
    } else if v < t[2] {
        theme.warn
    } else {
        theme.bad
    }
}

// ---------------------------------------------------------------------------
// 格式化纯函数
// ---------------------------------------------------------------------------

/// 硬盘速率 fmtRate：非有限/缺失 → "0.0"；≥100 取整；<100 一位小数。
fn fmt_rate(val: Option<f64>) -> String {
    match val.filter(|v| v.is_finite()) {
        Some(v) if v >= 100.0 => format!("{}", v.round() as i64),
        Some(v) => format!("{v:.1}"),
        None => "0.0".to_string(),
    }
}

/// 帧指标：字符串恰为 "0" 显示 "--"（"0.0" 不转，旧版原文逻辑）。
fn fmt_frame(raw: &str) -> &str {
    if raw == "0" {
        "--"
    } else {
        raw
    }
}

/// 内存占用 %：总量（已用+空闲，MB）≤0 或缺失 → None（显示 "—"）。
fn mem_usage_pct(used_mb: Option<f64>, free_mb: Option<f64>) -> Option<f64> {
    let used = used_mb?;
    let total = used + free_mb?;
    if total <= 0.0 {
        return None;
    }
    Some((used / total * 100.0).clamp(0.0, 100.0))
}

/// 显存占用 %：优先 SVMEMUSAGE（>0），否则 SUSEDVMEM/(SUSEDVMEM+SFREEVEM)。
/// 注意空闲键名拼写 SFREEVEM（少一个 M，旧版原文）。
fn vram_usage_pct(usage: Option<f64>, used: Option<f64>, free: Option<f64>) -> Option<f64> {
    if let Some(u) = usage.filter(|u| *u > 0.0) {
        return Some(u);
    }
    let used = used?;
    let total = used + free?;
    if total <= 0.0 {
        return Some(0.0);
    }
    Some(used / total * 100.0)
}

fn fmt_clock(hour: u32, minute: u32) -> String {
    format!("{hour:02}:{minute:02}")
}

/// 日期格式 YYYY/MM DD（月日之间是空格，旧版原文）。
fn fmt_date(year: i32, month: u32, day: u32) -> String {
    format!("{year:04}/{month:02} {day:02}")
}

/// 状态灯颜色（§2.8）：未连接红 #FF0055；已连接但 PawnIO missing/unknown 黄
/// #FFB347；否则绿 #00FF00。
fn status_color(conn: ConnStatus, pawnio: Option<&str>) -> Color {
    if conn != ConnStatus::Connected {
        return hex("#FF0055");
    }
    match pawnio {
        // sidecar 的取值是 installed/missing/unknown（不是 "ok"，
        // 写错会导致状态灯恒黄、PawnIO 旁注恒显，实机截图已验证）。
        Some("installed") => hex("#00FF00"),
        _ => hex("#FFB347"), // missing / unknown / 缺失
    }
}

/// 历史曲线点：量程 [0, max] 钳制，最新点贴右缘（capacity 定宽步距）。
fn series_points(
    values: &VecDeque<f32>,
    rect: RectF,
    max: f32,
    capacity: usize,
) -> Vec<(f32, f32)> {
    if values.is_empty() || rect.w <= 0.0 || rect.h <= 0.0 || max <= 0.0 {
        return Vec::new();
    }
    let cap = capacity.max(2);
    let step = rect.w / (cap - 1) as f32;
    let n = values.len();
    values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = rect.right() - (n - 1 - i) as f32 * step;
            // 非有限值（NaN/±∞）按 0 处理，不让曲线整条消失/冲出量程。
            let v = if v.is_finite() { *v } else { 0.0 };
            let frac = (v / max).clamp(0.0, 1.0);
            (x, rect.bottom() - frac * rect.h)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 布局（analysis §1.2/§1.3）
// ---------------------------------------------------------------------------

const PAD: f32 = 16.0;
// 60：日期（y+38 起 16 高）与底边框线（HEADER_H-4）拉开间距，
// 原 56 时线贴着日期数字下沿（用户实机反馈）。
const HEADER_H: f32 = 60.0;
const GAP: f32 = 8.0;
const CPU_GPU_H: f32 = 164.0;
// 56：标签 16px + 数值 19px，数值在标签下方剩余空间居中。
const FRAMES_H: f32 = 56.0;
const MEMORY_H: f32 = 46.0;
const NETWORK_H: f32 = 66.0;
const HISTORY_MIN_V: f32 = 88.0;
const HISTORY_MIN_H: f32 = 76.0;

/// 独立卡片最小尺寸（逻辑像素）：按各卡自然高度，不一刀切 110
/// （帧指标卡自然高只有 50，110 会留大片空白）。
pub fn card_min_size(kind: CardKind) -> (f32, f32) {
    match kind {
        CardKind::Cpu | CardKind::Gpu => (200.0, 140.0),
        CardKind::System => (200.0, 120.0),
        CardKind::Memory => (180.0, MEMORY_H),
        CardKind::Network => (180.0, NETWORK_H),
        CardKind::Storage => (180.0, 80.0),
        CardKind::Frames => (240.0, FRAMES_H),
        CardKind::History => (200.0, HISTORY_MIN_V),
    }
}

/// 固定自然高度的卡（贴附抽屉时高度按此，不保留分离缩放高）。
pub fn card_natural_height(kind: CardKind) -> Option<f32> {
    match kind {
        CardKind::Memory => Some(MEMORY_H),
        CardKind::Network => Some(NETWORK_H),
        CardKind::Frames => Some(FRAMES_H),
        _ => None,
    }
}

/// 已发现硬盘编号（SDISK{i}NAME 非空，i=1..8）。
fn disk_indices(state: &AppState) -> Vec<u32> {
    (1..=8)
        .filter(|i| {
            state
                .hardware
                .get_frontend(&format!("SDISK{i}NAME"))
                .is_some_and(|v| !v.trim().is_empty())
        })
        .collect()
}

/// 存储段列数判定（高度计算与绘制共用，窄卡单列时行数翻倍，
/// 高度必须按同一列数算，否则窄卡丢盘）。
/// 入参为存储段内宽（卡片内宽，system/storage 均为 rect.w-12）。
fn storage_cols(inner_w: f32) -> usize {
    if inner_w < 150.0 {
        1
    } else {
        2
    }
}

fn storage_height(disk_rows: usize) -> f32 {
    // header 20 + 每行 18 + 上下 padding 8
    28.0 + disk_rows.max(1) as f32 * 18.0
}

fn system_height(disk_rows: usize) -> f32 {
    // MEM 51 + NET 54 + STORAGE header 20 + 盘行 + 段间隙 8 + padding 8
    141.0 + disk_rows.max(1) as f32 * 18.0
}

fn disk_rows(state: &AppState, cols: usize) -> usize {
    let n = disk_indices(state).len();
    if n == 0 {
        1
    } else {
        n.div_ceil(cols.max(1))
    }
}

/// 主窗口内各卡片矩形（逻辑像素，含标题栏区之外的卡片区），供绘制与命中测试共用。
/// size 为窗口逻辑尺寸（已除以 zoom 的画布尺寸）。
///
/// 纵向：标题栏 + cpu/gpu/system/frames 纵向栈（gap 8），history 吃剩余高度
/// （最小 88）。横向：左列 250（标题+memory/storage/network 贴底），右列
/// cpu/gpu 并排，下方 frames+history。已分离卡片不占位、其余补位；
/// 纵向 system 与横向 memory/network/storage 互斥出现（与旧版一致）。
/// 横向无硬盘（已有数据且 SDISK 全空）时 storage 卡不出现（旧版返回 null）。
pub fn main_card_rects(state: &AppState, size: (f32, f32)) -> Vec<(CardKind, RectF)> {
    let settings = state.effective_settings();
    let w = size.0.max(0.0);
    let h = size.1.max(0.0);
    if settings.is_horizontal() {
        horizontal_rects(state, w, h)
    } else {
        vertical_rects(state, w, h)
    }
}

fn vertical_rects(state: &AppState, w: f32, h: f32) -> Vec<(CardKind, RectF)> {
    let x = PAD;
    let cw = (w - PAD * 2.0).max(0.0);
    let top = PAD + GAP + HEADER_H + GAP; // pt-2 + 标题栏 + gap
    let bottom = (h - PAD).max(top);
    let avail = bottom - top;

    let mut fixed: Vec<(CardKind, f32)> = Vec::new();
    for (kind, natural) in [
        (CardKind::Cpu, CPU_GPU_H),
        (CardKind::Gpu, CPU_GPU_H),
        (
            CardKind::System,
            system_height(disk_rows(state, storage_cols(cw - 12.0))),
        ),
        (CardKind::Frames, FRAMES_H),
    ] {
        if !state.is_detached(kind) {
            fixed.push((kind, natural));
        }
    }
    let has_history = !state.is_detached(CardKind::History);
    let fixed_sum: f32 = fixed.iter().map(|(_, hh)| hh).sum();
    let gaps = GAP * (fixed.len() as f32 + if has_history { 1.0 } else { -1.0 }).max(0.0);

    // 空间不足时等比压缩固定卡，history 至少保留最小高。
    let history_reserve = if has_history { HISTORY_MIN_V } else { 0.0 };
    let scale = if fixed_sum > 0.0 && fixed_sum + gaps + history_reserve > avail {
        ((avail - gaps - history_reserve) / fixed_sum).clamp(0.3, 1.0)
    } else {
        1.0
    };

    let mut out = Vec::new();
    let mut y = top;
    for (kind, natural) in &fixed {
        let ch = natural * scale;
        out.push((*kind, RectF::new(x, y, cw, ch)));
        y += ch + GAP;
    }
    if has_history {
        let hh = (bottom - y).max(0.0);
        out.push((CardKind::History, RectF::new(x, y, cw, hh)));
    }
    out
}

fn horizontal_rects(state: &AppState, w: f32, h: f32) -> Vec<(CardKind, RectF)> {
    let x = PAD;
    let cw = (w - PAD * 2.0).max(0.0);
    let top = PAD + GAP; // pt-2
    let bottom = (h - PAD - 4.0).max(top); // pb-1
    let avail = bottom - top;

    let left_w = 250.0_f32.min(cw);
    let right_x = x + left_w + 16.0;
    let right_w = (cw - left_w - 16.0).max(0.0);

    // 左列卡片（标题栏占 HEADER_H，卡片组贴底）。
    let no_disks = state.hardware.fetched_at_ms > 0 && disk_indices(state).is_empty();
    let mut left: Vec<(CardKind, f32)> = Vec::new();
    for (kind, natural) in [
        (CardKind::Memory, MEMORY_H),
        (
            CardKind::Storage,
            storage_height(disk_rows(state, storage_cols(left_w - 12.0))),
        ),
        (CardKind::Network, NETWORK_H),
    ] {
        if state.is_detached(kind) || (kind == CardKind::Storage && no_disks) {
            continue;
        }
        left.push((kind, natural));
    }
    let left_cards_h: f32 =
        left.iter().map(|(_, hh)| hh).sum::<f32>() + GAP * (left.len().saturating_sub(1)) as f32;
    let left_total = HEADER_H
        + if left.is_empty() {
            0.0
        } else {
            GAP + left_cards_h
        };

    let right: Vec<CardKind> = [CardKind::Cpu, CardKind::Gpu]
        .into_iter()
        .filter(|k| !state.is_detached(*k))
        .collect();
    let has_frames = !state.is_detached(CardKind::Frames);
    let has_history = !state.is_detached(CardKind::History);

    let natural_top = left_total.max(if right.is_empty() { 0.0 } else { CPU_GPU_H });
    let below_min = (if has_frames { FRAMES_H + 12.0 } else { 0.0 })
        + if has_history {
            HISTORY_MIN_H + 12.0
        } else {
            0.0
        };
    let top_h = natural_top.min((avail - below_min).max(60.0)).max(0.0);

    // 左列同步压缩：最小高度时 top_h 被下方 frames/history 挤小，
    // 左列卡片按标题栏以下的可用高同比例压缩（gap 不压），保证不冲出
    // 标题栏底、底边不越过 top 区。原实现贴底排布会把首卡顶到负坐标。
    let left_gaps = GAP * (left.len().saturating_sub(1)) as f32;
    let left_sum: f32 = left.iter().map(|(_, hh)| hh).sum();
    let left_avail = (top_h - HEADER_H - GAP).max(0.0);
    let left_scale = if left_sum > 0.0 && left_cards_h > left_avail {
        ((left_avail - left_gaps) / left_sum).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let left_cards_h = left_sum * left_scale + left_gaps;

    let mut out = Vec::new();
    // 左列贴底补位。
    let mut y = (top + top_h - left_cards_h).max(top + HEADER_H + GAP);
    for (kind, ch) in &left {
        out.push((*kind, RectF::new(x, y, left_w, ch * left_scale)));
        y += ch * left_scale + GAP;
    }
    // 右列 cpu/gpu 并排；只剩一张占满整列。
    match right.len() {
        2 => {
            let each = ((right_w - 16.0) / 2.0).max(0.0);
            out.push((right[0], RectF::new(right_x, top, each, top_h)));
            out.push((
                right[1],
                RectF::new(right_x + each + 16.0, top, each, top_h),
            ));
        }
        1 => out.push((right[0], RectF::new(right_x, top, right_w, top_h))),
        _ => {}
    }

    let mut y = top + top_h;
    if has_frames {
        y += 12.0;
        out.push((CardKind::Frames, RectF::new(x, y, cw, FRAMES_H)));
        y += FRAMES_H;
    }
    if has_history {
        y += 12.0;
        let hh = (bottom - y).max(0.0);
        out.push((CardKind::History, RectF::new(x, y, cw, hh)));
    }
    out
}

// ---------------------------------------------------------------------------
// 绘制上下文与通用组件
// ---------------------------------------------------------------------------

struct Ctx<'a> {
    state: &'a AppState,
    settings: &'a Settings,
    theme: Theme,
    extras: Extras,
}

impl<'a> Ctx<'a> {
    fn new(state: &'a AppState) -> Self {
        let settings = state.effective_settings();
        Self {
            state,
            settings,
            theme: theme_for(settings),
            extras: extras_for(settings),
        }
    }
    /// 显示字符串：键缺失/空串时，fallback 为哨兵值（"0"/"--"）一律
    /// 显示 "--"，让传感器缺失可见，不用 "0" 冒充真实零值；fallback
    /// 为真兜底文案（如 SUPTIME 的 "00:00:00"、盘符的 ""）时原样使用。
    /// 键存在且值为 "0" 时仍显示 0——与真实零不可区分是 sidecar
    /// 契约限制（缺失传感器也报 "0" 的键无法在此分辨）。
    fn disp(&self, key: &str, fallback: &str) -> String {
        let missing = if matches!(fallback, "0" | "--") {
            "--"
        } else {
            fallback
        };
        self.state.hardware.display(key, missing)
    }
    fn num(&self, key: &str) -> Option<f64> {
        self.state.hardware.f64(key).filter(|v| v.is_finite())
    }
}

fn style(size: f32, color: Color, family: FontFamily) -> TextStyle {
    TextStyle::new(size, color).family(family)
}

fn text(r: &mut Renderer, rect: RectF, s: &str, st: TextStyle) {
    r.text(rect, s, &st);
}

/// 文本自适应字号：实测宽超过可用宽时等比缩小（下限 8px），
/// 窄窗不截断；放得下保持原字号（旧版字号口径）。
fn fit_size(r: &mut Renderer, s: &str, st: &TextStyle, avail_w: f32) -> f32 {
    let w = r.measure_text(s, st).0;
    if w <= avail_w || w <= 0.0 {
        st.size
    } else {
        (st.size * avail_w / w).clamp(8.0, st.size)
    }
}

/// 卡片通用外观：圆角 6、panel 底、配色 tint、1px 边框（§1.4）。
fn panel_bg(r: &mut Renderer, ctx: &Ctx, kind: CardKind, rect: RectF) {
    r.fill_rounded(rect, 6.0, ctx.theme.panel);
    let palette = &ctx.settings.card_palette;
    if palette.enabled {
        if let Some(c) = Color::from_hex(palette.colors.get(kind)) {
            let alpha = (palette.strength.clamp(0.0, 12.0) / 100.0) as f32;
            r.fill_rounded(rect, 6.0, c.with_alpha(alpha));
        }
    }
    r.stroke_rounded(rect.inset(0.5, 0.5), 6.0, ctx.theme.panel_border, 1.0);
}

/// 旧版 Lucide 图标（Widgets.tsx/UIComponents.tsx）的矢量近似：
/// 24 网格坐标缩放绘制，线宽约 1.4，不引图标字体/图片资源。
#[derive(Clone, Copy, PartialEq)]
enum Icon {
    Cpu,
    HardDrive,
    MemoryStick,
    Globe,
    Zap,
    Plug,
    Gauge,
    Activity,
    Fan,
    ArrowLeftRight,
    Download,
    Upload,
    Calendar,
}

fn draw_icon(r: &mut Renderer, icon: Icon, x: f32, y: f32, size: f32, color: Color) {
    if size <= 0.0 {
        return;
    }
    let u = size / 24.0;
    let pt = |gx: f32, gy: f32| (x + gx * u, y + gy * u);
    let line = |r: &mut Renderer, a: (f32, f32), b: (f32, f32)| {
        let (x1, y1) = pt(a.0, a.1);
        let (x2, y2) = pt(b.0, b.1);
        r.line(x1, y1, x2, y2, color, 1.4);
    };
    let poly = |r: &mut Renderer, pts: &[(f32, f32)], close: bool| {
        let mut v: Vec<(f32, f32)> = pts.iter().map(|&(gx, gy)| pt(gx, gy)).collect();
        if close {
            if let Some(&first) = v.first() {
                v.push(first);
            }
        }
        r.polyline(&v, color, 1.4, None, None);
    };
    let rect = |r: &mut Renderer, gx: f32, gy: f32, gw: f32, gh: f32, rad: f32| {
        let (rx, ry) = pt(gx, gy);
        r.stroke_rounded(RectF::new(rx, ry, gw * u, gh * u), rad * u, color, 1.4);
    };
    match icon {
        Icon::Cpu => {
            rect(r, 5.0, 5.0, 14.0, 14.0, 2.0);
            rect(r, 9.5, 9.5, 5.0, 5.0, 1.0);
            for g in [9.0, 12.0, 15.0] {
                line(r, (g, 2.0), (g, 5.0));
                line(r, (g, 19.0), (g, 22.0));
                line(r, (2.0, g), (5.0, g));
                line(r, (19.0, g), (22.0, g));
            }
        }
        Icon::HardDrive => {
            rect(r, 3.0, 5.0, 18.0, 14.0, 2.0);
            line(r, (3.0, 15.0), (21.0, 15.0));
            let (dx, dy) = pt(17.5, 17.5);
            r.circle(dx, dy, 1.1 * u.max(0.6), Some(color), None);
        }
        Icon::MemoryStick => {
            rect(r, 2.0, 7.0, 20.0, 9.0, 1.5);
            for gx in [6.0, 10.5, 15.0] {
                rect(r, gx, 10.0, 3.0, 3.5, 0.5);
            }
            for gx in [5.0, 9.0, 13.0, 17.0] {
                line(r, (gx, 16.0), (gx, 19.0));
            }
        }
        Icon::Globe => {
            let (cx, cy) = pt(12.0, 12.0);
            r.circle(cx, cy, 9.0 * u, None, Some((color, 1.4)));
            line(r, (3.0, 12.0), (21.0, 12.0));
            let ellipse: Vec<(f32, f32)> = (0..=20)
                .map(|i| {
                    let a = i as f32 * std::f32::consts::TAU / 20.0;
                    (12.0 + 4.2 * a.cos(), 12.0 + 9.0 * a.sin())
                })
                .collect();
            poly(r, &ellipse, false);
        }
        Icon::Zap => {
            poly(
                r,
                &[
                    (13.0, 2.0),
                    (4.0, 14.0),
                    (11.0, 14.0),
                    (9.0, 22.0),
                    (20.0, 9.0),
                    (13.0, 9.0),
                ],
                true,
            );
        }
        Icon::Plug => {
            line(r, (9.0, 2.0), (9.0, 7.0));
            line(r, (15.0, 2.0), (15.0, 7.0));
            poly(
                r,
                &[
                    (6.0, 7.0),
                    (18.0, 7.0),
                    (18.0, 11.0),
                    (15.5, 15.0),
                    (12.0, 16.0),
                    (8.5, 15.0),
                    (6.0, 11.0),
                ],
                true,
            );
            line(r, (12.0, 16.0), (12.0, 22.0));
        }
        Icon::Gauge => {
            let arc: Vec<(f32, f32)> = (0..=16)
                .map(|i| {
                    let a = std::f32::consts::PI * (1.0 - i as f32 / 16.0);
                    (12.0 + 9.0 * a.cos(), 16.0 - 9.0 * a.sin())
                })
                .collect();
            poly(r, &arc, false);
            line(r, (12.0, 16.0), (16.5, 10.5));
            let (cx, cy) = pt(12.0, 16.0);
            r.circle(cx, cy, 1.2 * u.max(0.6), Some(color), None);
            line(r, (4.0, 20.0), (20.0, 20.0));
        }
        Icon::Activity => {
            poly(
                r,
                &[
                    (2.0, 12.0),
                    (7.0, 12.0),
                    (10.0, 5.0),
                    (14.0, 19.0),
                    (17.0, 12.0),
                    (22.0, 12.0),
                ],
                false,
            );
        }
        Icon::Fan => {
            let (cx, cy) = pt(12.0, 12.0);
            draw_fan_icon(r, cx, cy, 9.0 * u, color);
        }
        Icon::ArrowLeftRight => {
            line(r, (4.0, 8.0), (20.0, 8.0));
            poly(r, &[(16.0, 4.0), (20.0, 8.0), (16.0, 12.0)], false);
            line(r, (20.0, 16.0), (4.0, 16.0));
            poly(r, &[(8.0, 12.0), (4.0, 16.0), (8.0, 20.0)], false);
        }
        Icon::Download => {
            line(r, (12.0, 3.0), (12.0, 15.0));
            poly(r, &[(6.0, 10.0), (12.0, 16.0), (18.0, 10.0)], false);
            poly(
                r,
                &[(4.0, 19.0), (4.0, 21.0), (20.0, 21.0), (20.0, 19.0)],
                false,
            );
        }
        Icon::Upload => {
            line(r, (12.0, 15.0), (12.0, 3.0));
            poly(r, &[(6.0, 8.0), (12.0, 2.0), (18.0, 8.0)], false);
            poly(
                r,
                &[(4.0, 19.0), (4.0, 21.0), (20.0, 21.0), (20.0, 19.0)],
                false,
            );
        }
        Icon::Calendar => {
            rect(r, 3.0, 5.0, 18.0, 16.0, 2.0);
            line(r, (3.0, 10.0), (21.0, 10.0));
            line(r, (8.0, 3.0), (8.0, 7.0));
            line(r, (16.0, 3.0), (16.0, 7.0));
        }
    }
}

/// PanelHeader：15px 等宽大写标题（accent）+ 右侧文本 + 底边框。返回内容起始 y。
fn panel_header(
    r: &mut Renderer,
    ctx: &Ctx,
    rect: RectF,
    icon: Icon,
    title: &str,
    right: Option<(&str, Color)>,
) -> f32 {
    let inner = rect.inset(10.0, 0.0);
    let y = rect.y + 4.0;
    let right_w = if right.is_some() { inner.w * 0.45 } else { 0.0 };
    // 旧版 PanelHeader 图标 13px、opacity-80，标题在其右侧。
    draw_icon(
        r,
        icon,
        inner.x,
        y + 2.0,
        13.0,
        ctx.theme.accent.with_alpha(0.8),
    );
    let title_x = inner.x + 17.0;
    let title = title.to_uppercase();
    let title_style = style(15.0, ctx.theme.accent, FontFamily::Mono).bold();
    let title_size = fit_size(r, &title, &title_style, (inner.w - right_w - 17.0).max(0.0));
    text(
        r,
        RectF::new(title_x, y, (inner.w - right_w - 17.0).max(0.0), 18.0),
        &title,
        style(title_size, ctx.theme.accent, FontFamily::Mono).bold(),
    );
    if let Some((s, color)) = right {
        let right_style = style(12.0, color, FontFamily::Digital);
        let right_size = fit_size(r, s, &right_style, right_w.max(0.0));
        text(
            r,
            RectF::new(inner.right() - right_w, y + 3.0, right_w, 14.0),
            s,
            style(right_size, color, FontFamily::Digital).align(TextAlign::Right),
        );
    }
    let line_y = y + 19.0;
    r.line(
        inner.x,
        line_y,
        inner.right(),
        line_y,
        ctx.extras
            .border
            .with_alpha(ctx.extras.border.a * 0.5 + 0.04),
        1.0,
    );
    line_y + 2.0
}

/// StatRow：14px，标签左（muted，宽 96 或窄卡自适应）、值右（Digital）+ 单位。
#[allow(clippy::too_many_arguments)]
fn stat_row(
    r: &mut Renderer,
    ctx: &Ctx,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    icon: Icon,
    label: &str,
    label_w: f32,
    value: &str,
    unit: &str,
    color: Color,
    value_size: f32,
) {
    // 旧版 StatRow 图标 12px、opacity-60，标签在其右侧。
    draw_icon(
        r,
        icon,
        x + 4.0,
        y + (h - 12.0).max(0.0) / 2.0,
        12.0,
        ctx.theme.muted.with_alpha(0.6),
    );
    // 标签列宽由调用方按五行最长标签实测宽给定（见 processor_rows），
    // 不写死 52：放大/字体回落时实测宽可能超过 52，写死会把标签截断，
    // 而卡内其实还有宽度。框宽再 +4 容错，数值区从 label_w 后起算。
    text(
        r,
        RectF::new(x + 20.0, y, label_w + 4.0, h),
        label,
        style(14.0, ctx.theme.muted, FontFamily::Mono),
    );
    let unit_style = style(13.0, ctx.theme.muted.with_alpha(0.7), FontFamily::Mono);
    // 单位列固定宽（按最宽单位 MHZ 实测）：数字右边缘对齐到单位列左侧，
    // 不随 °C/W/V/MHZ/%/RPM/MB 等单位字宽漂移；单位右边缘对齐卡片右内边距。
    let unit_col_w = r.measure_text("MHZ", &unit_style).0 + 3.0;
    let vx = x + label_w + 20.0;
    text(
        r,
        RectF::new(vx, y, (x + w - unit_col_w - vx).max(0.0), h),
        value,
        style(value_size, color, FontFamily::Digital).align(TextAlign::Right),
    );
    if !unit.is_empty() {
        text(
            r,
            RectF::new(x + w - unit_col_w + 3.0, y + 2.0, unit_col_w - 3.0, h - 2.0),
            unit,
            unit_style.align(TextAlign::Right),
        );
    }
}

/// 横向进度条：frac=None 只画轨道（值缺失不画满条）。
fn hbar(r: &mut Renderer, rect: RectF, frac: Option<f64>, color: Color, track: Color) {
    r.fill_rounded(rect, rect.h / 2.0, track.with_alpha(track.a.max(0.12)));
    if let Some(f) = frac.filter(|f| f.is_finite()) {
        let w = rect.w * (f.clamp(0.0, 1.0) as f32);
        if w > 0.5 {
            r.fill_rounded(RectF::new(rect.x, rect.y, w, rect.h), rect.h / 2.0, color);
        }
    }
}

/// 温度竖条：16×36 容器自底向上填充，高度 min(100,temp)%。
fn temp_bar(r: &mut Renderer, ctx: &Ctx, x: f32, y: f32, temp: Option<f64>) {
    let rect = RectF::new(x, y, 16.0, 36.0);
    r.fill_rounded(rect, 2.0, rgba(255, 255, 255, 0.05));
    r.stroke_rounded(rect.inset(0.5, 0.5), 2.0, ctx.extras.border, 1.0);
    if let Some(t) = temp.filter(|t| t.is_finite()) {
        let frac = (t.min(100.0).max(0.0) / 100.0) as f32;
        let fh = (rect.h - 2.0) * frac;
        if fh > 0.5 {
            let c = glow_color(&ctx.theme, temp, Metric::Temp);
            r.fill_rounded(
                RectF::new(rect.x + 1.0, rect.bottom() - 1.0 - fh, rect.w - 2.0, fh),
                1.5,
                c,
            );
        }
    }
}

/// 大温度字 + °C 单位。返回占用宽度（供后续元素排版，粗估）。
fn big_temp(
    r: &mut Renderer,
    ctx: &Ctx,
    x: f32,
    y: f32,
    value: &str,
    color: Color,
    size: f32,
) -> f32 {
    let st = style(size, color, FontFamily::Digital);
    let vw = r.measure_text(value, &st).0;
    text(r, RectF::new(x, y, vw + 4.0, size + 4.0), value, st);
    text(
        r,
        RectF::new(x + vw + 2.0, y + size * 0.45, 26.0, 16.0),
        "°C",
        style(13.0, ctx.theme.muted.with_alpha(0.7), FontFamily::Mono),
    );
    vw + 20.0
}

// ---------------------------------------------------------------------------
// 主面板
// ---------------------------------------------------------------------------

/// 本地时间 (年, 月, 日, 时, 分)。Windows 用 GetLocalTime（kernel32 直接声明，
/// 不依赖 windows crate feature）；非 Windows 用 UTC 手算占位（仅测试构建）。
#[cfg(windows)]
fn local_now() -> (i32, u32, u32, u32, u32) {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        _day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        _second: u16,
        _millis: u16,
    }
    extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }
    let mut st = SystemTime::default();
    unsafe { GetLocalTime(&mut st) };
    (
        st.year as i32,
        st.month as u32,
        st.day as u32,
        st.hour as u32,
        st.minute as u32,
    )
}

#[cfg(not(windows))]
fn local_now() -> (i32, u32, u32, u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    civil_from_unix(secs)
}

/// Unix 秒 → UTC 民用日期时间（Howard Hinnant 算法）。
#[cfg(any(not(windows), test))]
fn civil_from_unix(secs: i64) -> (i32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (hour, minute) = ((rem / 3600) as u32, ((rem % 3600) / 60) as u32);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { y + 1 } else { y } as i32;
    (year, month, day, hour, minute)
}

/// 绘制整个主面板（背景、标题/天气/时钟、状态灯、全部未分离卡片）。
pub fn draw_main(renderer: &mut Renderer, state: &AppState, size: (f32, f32)) {
    let ctx = Ctx::new(state);
    let (w, h) = (size.0.max(0.0), size.1.max(0.0));
    // 主面板圆角半径 8，与 app_win::CORNER_RADIUS_LOGICAL 一致（互指：
    // 改一处须同步另一处）。整帧 clip 到圆角矩形，渐变圆不溢出圆角。
    const PANEL_RADIUS: f32 = 8.0;
    let panel = RectF::new(0.0, 0.0, w, h);
    renderer.push_clip_rounded(panel, PANEL_RADIUS);

    // 背景：bg 纯色（圆角）+ 两层径向渐变近似（同心圆低 alpha 叠加柔化边缘）。
    renderer.fill_rounded(panel, PANEL_RADIUS, ctx.theme.bg);
    for (cx, cy, color) in [
        (w * 0.2, h * 0.3, ctx.extras.grad1),
        (w * 0.8, h * 0.7, ctx.extras.grad2),
    ] {
        let radius = w.max(h) * 0.4;
        for (scale, alpha_mul) in [(1.0, 0.35), (0.7, 0.45), (0.45, 0.6), (0.25, 0.8)] {
            renderer.circle(
                cx,
                cy,
                radius * scale,
                Some(color.with_alpha(color.a * alpha_mul)),
                None,
            );
        }
    }

    draw_header(renderer, &ctx, w);

    for (kind, rect) in main_card_rects(state, size) {
        draw_card_ctx(renderer, &ctx, kind, rect);
    }

    // 状态灯最后画（横向时右上是 GPU 卡，先画会被盖住）：右上 8px 圆
    // + 发光晕（§1.1/§2.8）；异常时旁注小字说明原因。
    let pawnio = state.hardware.pawnio_status();
    let dot = status_color(state.conn, pawnio);
    let (cx, cy) = (w - PAD - 4.0, PAD + 4.0);
    let note = if state.conn != ConnStatus::Connected {
        Some("未连接")
    } else if pawnio != Some("installed") {
        Some("PawnIO")
    } else {
        None
    };
    if let Some(note) = note {
        let note_style = style(10.0, dot, FontFamily::Ui);
        let note_w = renderer.measure_text(note, &note_style).0 + 12.0;
        let pill = RectF::new(cx - 12.0 - note_w, cy - 8.0, note_w, 16.0);
        renderer.fill_rounded(pill, 8.0, ctx.theme.bg.with_alpha(0.85));
        renderer.stroke_rounded(pill.inset(0.5, 0.5), 8.0, dot.with_alpha(0.5), 1.0);
        text(renderer, pill, note, note_style.align(TextAlign::Center));
    }
    renderer.circle(cx, cy, 8.0, Some(dot.with_alpha(0.25)), None);
    renderer.circle(cx, cy, 4.0, Some(dot), None);

    renderer.pop_clip();
}

/// 标题栏横向分配：(天气图标宽, 天气文本宽, 时钟宽)。
/// 窄宽（纵向最小 240 → 内容宽 208）时先保时钟区、天气区缩短截断，
/// 两区矩形永不重叠（旧固定 90/110/130 在 208 宽下必然重叠）。
fn header_layout(width: f32) -> (f32, f32, f32) {
    let width = width.max(0.0);
    // 右侧状态灯预留 16，天气与时钟之间留 8 间隙。
    let clock_w = (width * 0.48).clamp(102.0, 130.0).min(width);
    let weather_w = (width - clock_w - 16.0 - 8.0).max(0.0);
    let icon_w = (weather_w * 0.38).clamp(0.0, 40.0);
    let text_w = (weather_w - icon_w - 2.0).max(0.0);
    (icon_w, text_w, clock_w)
}

/// 标题栏：左天气图标+温度+城市，右时钟 HH:MM 与日期 YYYY/MM DD（§7）。
/// 横向布局标题栏在左列内，宽度取左列宽；纵向占满内容宽。
fn draw_header(r: &mut Renderer, ctx: &Ctx, canvas_w: f32) {
    let x = PAD + 4.0;
    let y = PAD + GAP + 2.0;
    let width = if ctx.settings.is_horizontal() {
        250.0
    } else {
        (canvas_w - PAD * 2.0).max(0.0)
    };
    let right_edge = x + width - 4.0;

    // 左：天气。无数据占位 ☁ / --°C（§5.2）；stale 标注过期。
    let (icon, temp, city, stale) = match &ctx.state.weather {
        Some(weather) => (
            if weather.icon.is_empty() {
                "☁".to_string()
            } else {
                weather.icon.clone()
            },
            if weather.degree_c.is_empty() {
                "--°C".to_string()
            } else {
                weather.degree_c.clone()
            },
            if weather.city.is_empty() {
                ctx.settings.weather_city.clone()
            } else {
                weather.city.clone()
            },
            weather.stale,
        ),
        None => (
            "☁".to_string(),
            "--°C".to_string(),
            ctx.settings.weather_city.clone(),
            false,
        ),
    };
    let (icon_w, weather_text_w, clock_w) = header_layout(width);
    text(
        r,
        RectF::new(x, y, icon_w, 40.0),
        &icon,
        style((icon_w * 0.75).max(12.0), ctx.theme.accent, FontFamily::Ui),
    );
    let tx = x + icon_w + 2.0;
    let temp_style = style(18.0, ctx.theme.muted, FontFamily::Digital);
    let temp_size = fit_size(r, &temp, &temp_style, weather_text_w.max(0.0));
    text(
        r,
        RectF::new(tx, y + 2.0, weather_text_w, 22.0),
        &temp,
        style(temp_size, ctx.theme.muted, FontFamily::Digital),
    );
    let city_label = if stale {
        format!("{city} · 过期")
    } else {
        city
    };
    text(
        r,
        RectF::new(tx, y + 26.0, weather_text_w, 16.0),
        &city_label,
        style(11.0, ctx.theme.muted.with_alpha(0.8), FontFamily::Ui),
    );

    // 右：时钟 + 日期（给状态灯留 16px）。
    let (year, month, day, hour, minute) = local_now();
    let clock_right = right_edge - 16.0;
    // 旧版时钟 text-4xl=36、日期 text-base=16；窄宽按实测统一缩小不截断。
    let clock_text = fmt_clock(hour, minute);
    let clock_style = style(36.0, ctx.theme.text, FontFamily::Digital).bold();
    let clock_size = fit_size(r, &clock_text, &clock_style, clock_w.max(0.0));
    text(
        r,
        RectF::new(clock_right - clock_w, y, clock_w, 36.0),
        &clock_text,
        style(clock_size, ctx.theme.text, FontFamily::Digital)
            .bold()
            .align(TextAlign::Right),
    );
    let date_text = fmt_date(year, month, day);
    let date_style = style(16.0, ctx.theme.muted, FontFamily::Digital);
    let date_size = fit_size(r, &date_text, &date_style, clock_w.max(0.0));
    text(
        r,
        RectF::new(clock_right - clock_w, y + 38.0, clock_w, 16.0),
        &date_text,
        style(date_size, ctx.theme.muted, FontFamily::Digital).align(TextAlign::Right),
    );
    // 旧版日期前 Calendar 图标，紧贴日期文本左侧。
    let date_w = r
        .measure_text(
            &date_text,
            &style(date_size, ctx.theme.muted, FontFamily::Digital),
        )
        .0;
    if clock_w - date_w >= 16.0 {
        draw_icon(
            r,
            Icon::Calendar,
            clock_right - date_w - 16.0,
            y + 39.0,
            12.0,
            ctx.theme.muted.with_alpha(0.8),
        );
    }

    // 底边框（border-color 50%）。
    let line_y = y + HEADER_H - 4.0;
    r.line(
        x - 4.0,
        line_y,
        x - 4.0 + width,
        line_y,
        ctx.extras
            .border
            .with_alpha(ctx.extras.border.a * 0.5 + 0.04),
        1.0,
    );
}

// ---------------------------------------------------------------------------
// 单卡绘制
// ---------------------------------------------------------------------------

/// 在 rect 内绘制单张卡片（独立卡片窗口与主面板共用）。
pub fn draw_card(renderer: &mut Renderer, state: &AppState, kind: CardKind, rect: RectF) {
    let ctx = Ctx::new(state);
    // 独立卡片窗口背景同样圆角 8（与 app_win::CORNER_RADIUS_LOGICAL
    // 一致，见 draw_main），clip 防止卡内填充（如内存占用层）溢出圆角。
    renderer.push_clip_rounded(rect, 8.0);
    renderer.fill_rounded(rect, 8.0, ctx.theme.bg);
    draw_card_ctx(renderer, &ctx, kind, rect);
    renderer.pop_clip();
}

fn draw_card_ctx(r: &mut Renderer, ctx: &Ctx, kind: CardKind, rect: RectF) {
    if rect.w <= 4.0 || rect.h <= 4.0 {
        return;
    }
    panel_bg(r, ctx, kind, rect);
    match kind {
        CardKind::Cpu => draw_cpu(r, ctx, rect),
        CardKind::Gpu => draw_gpu(r, ctx, rect),
        CardKind::System => draw_system(r, ctx, rect),
        CardKind::Memory => draw_memory(r, ctx, rect),
        CardKind::Network => draw_network(r, ctx, rect),
        CardKind::Storage => draw_storage(r, ctx, rect),
        CardKind::Frames => draw_frames(r, ctx, rect),
        CardKind::History => draw_history(r, ctx, rect),
    }
}

/// processor_rows 行高：可用高/5 封顶 19，不设下限——矮卡压行高
/// 也不丢行（旧 clamp 下限 12 会让末行被 break 掉）。
fn processor_row_h(avail: f32) -> f32 {
    (avail.max(0.0) / 5.0).min(19.0)
}

/// CPU/GPU 共用骨架的行区：5 行 StatRow，按可用高度均分（封顶 19px）。
fn processor_rows(
    r: &mut Renderer,
    ctx: &Ctx,
    rect: RectF,
    top_y: f32,
    rows: [(Icon, &str, String, &str, Color); 5],
) {
    let inner = rect.inset(6.0, 0.0);
    let avail = (rect.bottom() - 4.0 - top_y).max(0.0);
    let row_h = processor_row_h(avail);
    // 五行数值统一字号：按最宽值在可用宽内能放下的字号（旧版 14px），
    // 窄卡同号缩小，不逐行大小不一、不截断。
    let unit_col_w = r
        .measure_text("MHZ", &style(13.0, ctx.theme.muted, FontFamily::Mono))
        .0
        + 3.0;
    // 标签列按五行最长标签实测宽（14px Mono）+6 间距，不写死：
    // 写死 52 在放大/字体回落时截断标签。宽卡长标签（VOLTAGE: 等）
    // 实测自然更宽，无需另设 96 档。
    let label_style = style(14.0, ctx.theme.muted, FontFamily::Mono);
    let label_w = rows
        .iter()
        .map(|(_, label, _, _, _)| r.measure_text(label, &label_style).0)
        .fold(0.0f32, f32::max)
        + 6.0;
    let value_avail = (inner.w - label_w - 20.0 - unit_col_w).max(0.0);
    let base = style(14.0, ctx.theme.text, FontFamily::Digital);
    let max_value_w = rows
        .iter()
        .map(|(_, _, value, _, _)| r.measure_text(value, &base).0)
        .fold(0.0f32, f32::max);
    let value_size = if max_value_w > value_avail && max_value_w > 0.0 {
        (14.0 * value_avail / max_value_w).clamp(9.0, 14.0)
    } else {
        14.0
    };
    for (i, (icon, label, value, unit, color)) in rows.iter().enumerate() {
        let y = top_y + i as f32 * row_h;
        stat_row(
            r, ctx, inner.x, y, inner.w, row_h, *icon, label, label_w, value, unit, *color,
            value_size,
        );
    }
}

fn pair(a: String, b: String) -> String {
    format!("{a} / {b}")
}

fn draw_cpu(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    let theme = &ctx.theme;
    let content_y = panel_header(r, ctx, rect, Icon::Cpu, &ctx.settings.cpu_name, None);
    let inner = rect.inset(10.0, 0.0);
    let top_y = content_y + 2.0;

    let temp = ctx.num("TCPU");
    temp_bar(r, ctx, inner.x, top_y, temp);
    let used = big_temp(
        r,
        ctx,
        inner.x + 22.0,
        top_y,
        &ctx.disp("TCPU", "0"),
        value_color(theme, temp, Metric::Temp),
        36.0,
    );
    // 高温警告 ⚠（≥85 红色，否则不画；旧版占位不消失）。
    if temp.is_some_and(|t| t >= 85.0) {
        text(
            r,
            RectF::new(inner.x + 22.0 + used, top_y + 4.0, 20.0, 18.0),
            "⚠",
            style(14.0, hex("#FF0055"), FontFamily::Ui),
        );
    }
    // 右侧 CHIP / VRM 小字列：标签紧跟数值，按实测宽相邻排列
    // 不留固定间隔列（原标签框 42 + 数值框 34 把标签与数值拉得太远）。
    // °C 右边缘与下方五行单位列对齐：processor_rows 内边距 6，
    // 单位右边缘在 rect.right()-6（此处 inner 内边距 10，不能用
    // inner.right()，会比下方 V/W 左 4px）；数字与 °C 留 4px 间隔。
    for (i, (label, key)) in [("CHIP:", "TCHIP"), ("VRM:", "TVRM")].iter().enumerate() {
        let y = top_y + 2.0 + i as f32 * 17.0;
        let val = ctx.num(key);
        let label_style = style(12.0, theme.muted.with_alpha(0.6), FontFamily::Mono);
        let value_style = style(
            13.0,
            value_color(theme, val, Metric::Temp),
            FontFamily::Digital,
        );
        let unit_style = style(10.0, theme.muted.with_alpha(0.6), FontFamily::Mono);
        let disp = ctx.disp(key, "--");
        let label_w = r.measure_text(label, &label_style).0;
        let value_w = r.measure_text(&disp, &value_style).0;
        let unit_w = r.measure_text("°C", &unit_style).0;
        let unit_x = rect.right() - 6.0 - unit_w;
        let value_x = unit_x - 4.0 - value_w;
        text(
            r,
            RectF::new(value_x - 4.0 - label_w, y, label_w + 4.0, 15.0),
            label,
            label_style,
        );
        text(
            r,
            RectF::new(value_x, y, value_w + 4.0, 15.0),
            &disp,
            value_style,
        );
        text(
            r,
            RectF::new(unit_x, y + 2.0, unit_w + 4.0, 13.0),
            "°C",
            unit_style,
        );
    }

    let compact = rect.w < 265.0;
    processor_rows(
        r,
        ctx,
        rect,
        top_y + 40.0,
        [
            (
                Icon::Zap,
                if compact { "VOLT:" } else { "VOLTAGE:" },
                ctx.disp("VCPU", "0"),
                "V",
                value_color(theme, ctx.num("VCPU"), Metric::VoltCpu),
            ),
            (
                Icon::Plug,
                if compact { "PWR:" } else { "POWER:" },
                ctx.disp("PCPUPKG", "0"),
                "W",
                theme.text,
            ),
            (
                Icon::Gauge,
                if compact { "CLK:" } else { "CLOCK:" },
                pair(ctx.disp("SCPUCLKEFF", "0"), ctx.disp("SCPUCLK", "0")),
                "MHZ",
                theme.text,
            ),
            (
                Icon::Activity,
                "LOAD:",
                pair(ctx.disp("SCPUUTI", "0"), ctx.disp("SCPUMAX", "0")),
                "%",
                value_color(theme, ctx.num("SCPUMAX"), Metric::Load),
            ),
            (
                Icon::Fan,
                "FAN:",
                pair(ctx.disp("FCPU", "0"), ctx.disp("FCHA1", "0")),
                "RPM",
                value_color(theme, ctx.num("FCPU"), Metric::Fan),
            ),
        ],
    );
}

/// 小风扇图标：外圈 + 轮毂 + 5 片弯叶（折线近似 Lucide Fan）。
fn draw_fan_icon(r: &mut Renderer, cx: f32, cy: f32, radius: f32, color: Color) {
    r.circle(cx, cy, radius, None, Some((color, 1.0)));
    r.circle(cx, cy, radius * 0.22, Some(color), None);
    for i in 0..5 {
        let a = i as f32 * std::f32::consts::TAU / 5.0 - std::f32::consts::FRAC_PI_2;
        let (sin, cos) = a.sin_cos();
        // 叶片：从轮毂斜出到外圈内侧，带一个弯折点模拟扇叶弧度。
        let x0 = cx + cos * radius * 0.25;
        let y0 = cy + sin * radius * 0.25;
        let bend = a + 0.7;
        let (bs, bc) = bend.sin_cos();
        let x1 = cx + bc * radius * 0.62;
        let y1 = cy + bs * radius * 0.62;
        let tip = a + 1.05;
        let (ts, tc) = tip.sin_cos();
        let x2 = cx + tc * radius * 0.88;
        let y2 = cy + ts * radius * 0.88;
        r.line(x0, y0, x1, y1, color, 1.2);
        r.line(x1, y1, x2, y2, color, 1.2);
    }
}

fn draw_gpu(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    let theme = &ctx.theme;
    let content_y = panel_header(r, ctx, rect, Icon::HardDrive, &ctx.settings.gpu_name, None);
    let inner = rect.inset(10.0, 0.0);
    let top_y = content_y + 2.0;

    let temp = ctx.num("TGPU1");
    temp_bar(r, ctx, inner.x, top_y, temp);
    // GPU 大温度 + VRAM 温度：两组各自量宽排版，无 MEM 标签/分隔线
    // （用户要求去掉），显存温度数字与大温度下对齐。
    let gpu_val = ctx.disp("TGPU1", "0");
    let gpu_style = style(
        36.0,
        value_color(theme, temp, Metric::Temp),
        FontFamily::Digital,
    );
    let gpu_vw = r.measure_text(&gpu_val, &gpu_style).0;
    let gx = inner.x + 22.0;
    text(
        r,
        RectF::new(gx, top_y, gpu_vw + 4.0, 40.0),
        &gpu_val,
        gpu_style,
    );
    text(
        r,
        RectF::new(gx + gpu_vw + 3.0, top_y + 16.0, 24.0, 16.0),
        "°C",
        style(13.0, theme.muted.with_alpha(0.7), FontFamily::Mono),
    );
    let mx = gx + gpu_vw + 36.0;
    // 显存温度再放大两号（22→24 / 26→28）；窄卡按右侧风扇前可用宽适配不重叠。
    let mem_base = if rect.w < 240.0 { 24.0 } else { 28.0 };
    let mem_val = ctx.disp("TGPU1MEM", "0");
    let mem_color = value_color(theme, ctx.num("TGPU1MEM"), Metric::Temp);
    let mem_avail = (inner.right() - 56.0 - mx - 18.0).max(0.0);
    let mem_base_w = r
        .measure_text(&mem_val, &style(mem_base, mem_color, FontFamily::Digital))
        .0;
    let mem_size = if mem_base_w > mem_avail && mem_base_w > 0.0 {
        (mem_base * mem_avail / mem_base_w).clamp(16.0, mem_base)
    } else {
        mem_base
    };
    let mem_style = style(mem_size, mem_color, FontFamily::Digital);
    let mem_vw = r.measure_text(&mem_val, &mem_style).0;
    let mem_y = top_y + 36.0 - mem_size;
    text(
        r,
        RectF::new(mx, mem_y, mem_vw + 4.0, mem_size + 4.0),
        &mem_val,
        mem_style,
    );
    text(
        r,
        RectF::new(mx + mem_vw + 2.0, mem_y + mem_size * 0.35, 20.0, 13.0),
        "°C",
        style(10.0, theme.muted.with_alpha(0.7), FontFamily::Mono),
    );
    // 右侧两风扇（无单位文字，旧版原文）。
    for (i, key) in ["DGPU1", "DGPU1GPU2"].iter().enumerate() {
        let y = top_y + 2.0 + i as f32 * 17.0;
        // 风扇图标矢量绘制（旧版 Lucide Fan；文本字形 ✣ 实机渲染像加号）。
        draw_fan_icon(
            r,
            inner.right() - 56.0,
            y + 7.5,
            4.0,
            theme.muted.with_alpha(0.6),
        );
        text(
            r,
            RectF::new(inner.right() - 50.0, y, 50.0, 15.0),
            &ctx.disp(key, "0"),
            style(
                13.0,
                value_color(theme, ctx.num(key), Metric::Fan),
                FontFamily::Digital,
            )
            .align(TextAlign::Right),
        );
    }

    let compact = rect.w < 265.0;
    let pcie = pair(
        format!("{}", ctx.num("SPCIE1RX").unwrap_or(0.0).round() as i64),
        format!("{}", ctx.num("SPCIE1TX").unwrap_or(0.0).round() as i64),
    );
    let vram_pct = vram_usage_pct(
        ctx.num("SVMEMUSAGE"),
        ctx.num("SUSEDVMEM"),
        ctx.num("SFREEVEM"),
    );
    processor_rows(
        r,
        ctx,
        rect,
        top_y + 40.0,
        [
            (
                Icon::Zap,
                if compact { "VOLT:" } else { "VOLTAGE:" },
                ctx.disp("VGPU1", "0"),
                "V",
                value_color(theme, ctx.num("VGPU1"), Metric::VoltGpu),
            ),
            (
                Icon::Plug,
                if compact { "PWR:" } else { "POWER:" },
                ctx.disp("PGPU1", "0"),
                "W",
                theme.text,
            ),
            (
                Icon::Gauge,
                if compact { "CLK:" } else { "CLOCK:" },
                pair(ctx.disp("SGPU1CLK", "0"), ctx.disp("SGPU1MEMCLK", "0")),
                "MHZ",
                theme.text,
            ),
            (Icon::ArrowLeftRight, "PCIE:", pcie, "MB", theme.text),
            (
                Icon::Activity,
                "VRAM:",
                ctx.disp("SUSEDVMEM", "0"),
                "MB",
                value_color(theme, vram_pct, Metric::Ram),
            ),
        ],
    );
}

// --- 内存 / 网络 / 存储三段（合并卡与独立卡共用） ---

/// DIMM 温度串（TDIMM1..4 中 >0 的，toFixed(1) 以 / 连接）与最大值。
fn dimm_temps(ctx: &Ctx) -> Option<(String, f64)> {
    let vals: Vec<f64> = (1..=4)
        .filter_map(|i| ctx.num(&format!("TDIMM{i}")))
        .filter(|v| *v > 0.0)
        .collect();
    if vals.is_empty() {
        return None;
    }
    let max = vals.iter().copied().fold(f64::MIN, f64::max);
    let s = vals
        .iter()
        .map(|v| format!("{v:.1}"))
        .collect::<Vec<_>>()
        .join("/");
    Some((format!("{s}°C"), max))
}

/// MEM 段内容（不含 header）：已用/总量 GB + 占用% + 进度条 + DIMM 温度。
/// 返回占用高度。
fn mem_section(r: &mut Renderer, ctx: &Ctx, x: f32, y: f32, w: f32) -> f32 {
    let theme = &ctx.theme;
    let used = ctx.num("SUSEDMEM");
    let free = ctx.num("SFREEMEM");
    let pct = mem_usage_pct(used, free);
    match (used, free, pct) {
        (Some(u), Some(f), Some(p)) => {
            let left = format!("{:.1} / {:.1} GB", u / 1024.0, (u + f) / 1024.0);
            let left_style = style(12.0, theme.text, FontFamily::Digital);
            let left_size = fit_size(r, &left, &left_style, (w * 0.62).max(0.0));
            text(
                r,
                RectF::new(x + 4.0, y, w * 0.62, 17.0),
                &left,
                style(left_size, theme.text, FontFamily::Digital),
            );
            text(
                r,
                RectF::new(x + w * 0.62, y, w * 0.38 - 4.0, 17.0),
                &format!("{p:.1}%"),
                style(12.0, theme.accent, FontFamily::Digital).align(TextAlign::Right),
            );
        }
        _ => {
            text(
                r,
                RectF::new(x + 4.0, y, w - 8.0, 17.0),
                "—",
                style(13.0, theme.muted, FontFamily::Mono),
            );
        }
    }
    // 进度条 + DIMM 温度（右）。
    let dimm = dimm_temps(ctx);
    let dimm_w = match &dimm {
        Some((s, _)) => (r
            .measure_text(s, &style(10.0, theme.muted, FontFamily::Digital))
            .0
            + 6.0)
            .clamp(56.0, (w * 0.55).max(56.0)),
        None => 0.0,
    };
    hbar(
        r,
        RectF::new(x + 4.0, y + 21.0, (w - 8.0 - dimm_w).max(10.0), 3.0),
        pct.map(|p| p / 100.0),
        theme.accent.with_alpha(0.7),
        theme.track,
    );
    if let Some((s, max)) = dimm {
        text(
            r,
            RectF::new(x + w - dimm_w - 4.0, y + 15.0, dimm_w, 14.0),
            &s,
            style(
                10.0,
                value_color(theme, Some(max), Metric::Dimm),
                FontFamily::Digital,
            )
            .align(TextAlign::Right),
        );
    }
    28.0
}

/// 网络速率格（下载/上传）。active 高亮仅独立卡（旧版合并版无高亮）。
#[allow(clippy::too_many_arguments)]
fn net_box(
    r: &mut Renderer,
    ctx: &Ctx,
    rect: RectF,
    icon: Icon,
    value: &str,
    unit: &str,
    color: Color,
    active: bool,
    highlight: bool,
) {
    let theme = &ctx.theme;
    if highlight && active {
        r.fill_rounded(rect, 4.0, ctx.extras.grad1.with_alpha(0.5));
        r.stroke_rounded(rect.inset(0.5, 0.5), 4.0, color.with_alpha(0.35), 1.0);
    } else {
        r.stroke_rounded(
            rect.inset(0.5, 0.5),
            4.0,
            ctx.extras
                .border
                .with_alpha(ctx.extras.border.a * 0.5 + 0.04),
            1.0,
        );
    }
    let icon_color = if highlight && !active {
        theme.muted
    } else {
        color.with_alpha(0.85)
    };
    draw_icon(
        r,
        icon,
        rect.x + 5.0,
        rect.y + (rect.h - 12.0).max(0.0) / 2.0,
        12.0,
        icon_color,
    );
    let unit_style = style(9.0, theme.muted, FontFamily::Mono);
    // 单位列宽按 KB/MB 实测最宽（不截断），数值与单位留 4px 间隔，
    // 单位右边缘留 3px 内边距。
    let unit_w = r
        .measure_text("KB", &unit_style)
        .0
        .max(r.measure_text("MB", &unit_style).0);
    let gap = 4.0;
    let value_w = (rect.w - 19.0 - gap - unit_w - 3.0).max(0.0);
    let value_style = style(12.0, theme.text, FontFamily::Digital);
    let value_size = fit_size(r, value, &value_style, value_w);
    text(
        r,
        RectF::new(rect.x + 19.0, rect.y, value_w, rect.h),
        value,
        style(value_size, theme.text, FontFamily::Digital).align(TextAlign::Right),
    );
    text(
        r,
        RectF::new(
            rect.right() - 3.0 - unit_w,
            rect.y + 2.0,
            unit_w,
            rect.h - 2.0,
        ),
        unit,
        unit_style.align(TextAlign::Right),
    );
}

/// 实际显示的网卡编号：所选编号存在（SNIC{i}NAME 非空）则用它；
/// nic_index<0（自动）或所选不存在时用第一个可用网卡（SNIC1NAME
/// 存在即 1 号）；无任何网卡返回 None（显示 —）。
/// 注意无网卡时 sidecar 仍报 SNIC1DLRATE 等速率键但不报 NAME，
/// 故以 NAME 为可用判据。
fn effective_nic(state: &AppState, selected: i32) -> Option<i32> {
    let mut available: Vec<i32> = Vec::new();
    for (key, value) in &state.hardware.values {
        if value.trim().is_empty() {
            continue;
        }
        let key = key.strip_prefix("Value.").unwrap_or(key);
        if let Some(index) = key
            .strip_prefix("SNIC")
            .and_then(|rest| rest.strip_suffix("NAME"))
            .and_then(|num| num.parse::<i32>().ok())
        {
            if !available.contains(&index) {
                available.push(index);
            }
        }
    }
    available.sort_unstable();
    if selected >= 0 && available.contains(&selected) {
        Some(selected)
    } else {
        available.first().copied()
    }
}

/// 网速显示：KB 原值；≥10MB（10240 KB/s）换 MB 缩短宽度。
/// 单位只显示 KB/MB 不带 /s（用户要求，数值不再被单位挤截断）。
fn fmt_net_rate(raw: &str, rate_kb: Option<f64>) -> (String, &'static str) {
    match rate_kb.filter(|v| v.is_finite() && *v >= 10240.0) {
        Some(v) => {
            let mb = v / 1024.0;
            if mb >= 100.0 {
                (format!("{mb:.0}"), "MB")
            } else {
                (format!("{mb:.1}"), "MB")
            }
        }
        None => (raw.to_string(), "KB"),
    }
}

/// 网络段内容（不含 header）：下载/上传两格。返回占用高度。
fn net_section(r: &mut Renderer, ctx: &Ctx, x: f32, y: f32, w: f32, highlight: bool) -> f32 {
    let (dl, ul, dl_rate, ul_rate) = match effective_nic(ctx.state, ctx.settings.nic_index) {
        None => ("—".to_string(), "—".to_string(), None, None),
        Some(nic) => (
            ctx.disp(&format!("SNIC{nic}DLRATE"), "0"),
            ctx.disp(&format!("SNIC{nic}ULRATE"), "0"),
            ctx.num(&format!("SNIC{nic}DLRATE")),
            ctx.num(&format!("SNIC{nic}ULRATE")),
        ),
    };
    let box_w = (w - 8.0) / 2.0;
    // 活跃判定：速率 >100 KB/s（§2.5）。
    let (dl_text, dl_unit) = fmt_net_rate(&dl, dl_rate);
    let (ul_text, ul_unit) = fmt_net_rate(&ul, ul_rate);
    net_box(
        r,
        ctx,
        RectF::new(x, y, box_w, 26.0),
        Icon::Download,
        &dl_text,
        dl_unit,
        ctx.theme.accent,
        dl_rate.is_some_and(|v| v > 100.0),
        highlight,
    );
    net_box(
        r,
        ctx,
        RectF::new(x + box_w + 8.0, y, box_w, 26.0),
        Icon::Upload,
        &ul_text,
        ul_unit,
        ctx.extras.accent2,
        ul_rate.is_some_and(|v| v > 100.0),
        highlight,
    );
    26.0
}

/// 累计下载 header 右侧文本。
fn nic_total(ctx: &Ctx) -> String {
    match effective_nic(ctx.state, ctx.settings.nic_index) {
        None => "—".to_string(),
        Some(nic) => {
            let mb = ctx.num(&format!("SNIC{nic}TOTDL"));
            match mb.filter(|v| v.is_finite() && *v >= 1024.0) {
                Some(v) => {
                    let gb = v / 1024.0;
                    if gb >= 100.0 {
                        format!("{gb:.1} GB")
                    } else {
                        format!("{gb:.2} GB")
                    }
                }
                _ => format!("{} MB", ctx.disp(&format!("SNIC{nic}TOTDL"), "0")),
            }
        }
    }
}

/// 存储段内容（不含 header）：两列盘网格。返回占用高度。
fn storage_section(r: &mut Renderer, ctx: &Ctx, x: f32, y: f32, w: f32, max_h: f32) -> f32 {
    let theme = &ctx.theme;
    let disks = disk_indices(ctx.state);
    if disks.is_empty() {
        text(
            r,
            RectF::new(x + 4.0, y, w - 8.0, 17.0),
            "—",
            style(12.0, theme.muted, FontFamily::Mono),
        );
        return 18.0;
    }
    let cols = storage_cols(w);
    let rows = disks.len().div_ceil(cols);
    // 行高只封顶不设下限：矮卡等比压行高，绝不 break 丢盘。
    let row_h = (max_h / rows as f32).min(18.0).max(0.0);
    let col_w = (w - 8.0) / cols as f32;
    for (idx, i) in disks.iter().enumerate() {
        let cx = x + 4.0 + (idx % cols) as f32 * col_w;
        let cy = y + (idx / cols) as f32 * row_h;
        let letter = ctx.disp(&format!("SDISK{i}LETTER"), "");
        let letter_style = style(11.0, theme.accent.with_alpha(0.8), FontFamily::Mono).bold();
        let letter_w = r.measure_text(&letter, &letter_style).0;
        text(
            r,
            RectF::new(cx, cy, letter_w + 2.0, row_h),
            &letter,
            letter_style,
        );
        // 盘符与温度紧凑排列（颜色已区分，不留固定间隔列）。
        let temp = ctx.num(&format!("TDISK{i}"));
        let temp_str = ctx.disp(&format!("TDISK{i}"), "--");
        let temp_style = style(
            12.0,
            value_color(theme, temp, Metric::Temp),
            FontFamily::Digital,
        );
        let temp_w = r.measure_text(&temp_str, &temp_style).0;
        let temp_x = cx + letter_w + 3.0;
        text(
            r,
            RectF::new(temp_x, cy, temp_w + 2.0, row_h),
            &temp_str,
            temp_style,
        );
        text(
            r,
            RectF::new(temp_x + temp_w + 1.0, cy + 2.0, 14.0, row_h - 2.0),
            "°C",
            style(9.0, theme.muted.with_alpha(0.6), FontFamily::Mono),
        );
        let rates = format!(
            "{}/{}",
            fmt_rate(ctx.num(&format!("SDISK{i}R"))),
            fmt_rate(ctx.num(&format!("SDISK{i}W")))
        );
        let rates_x = temp_x + temp_w + 15.0;
        let rates_avail = (cx + col_w - 4.0 - rates_x).max(0.0);
        let rates_style = style(10.0, theme.muted, FontFamily::Digital);
        let rates_size = fit_size(r, &rates, &rates_style, rates_avail);
        text(
            r,
            RectF::new(rates_x, cy, rates_avail, row_h),
            &rates,
            style(rates_size, theme.muted, FontFamily::Digital).align(TextAlign::Right),
        );
    }
    rows as f32 * row_h
}

fn draw_system(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    // 三段堆叠，每段自己的 header（§2.4）。段高按剩余空间分配，存储吃剩余。
    let mut y = panel_header(r, ctx, rect, Icon::MemoryStick, "MEM", None);
    let inner = rect.inset(6.0, 0.0);
    y += mem_section(r, ctx, inner.x, y, inner.w) + 2.0;

    if y > rect.bottom() - 24.0 {
        return;
    }
    let seg = RectF::new(rect.x, y, rect.w, 20.0);
    y = panel_header(
        r,
        ctx,
        seg,
        Icon::Globe,
        &ctx.settings.network_name,
        Some((&nic_total(ctx), ctx.theme.muted)),
    );
    y += net_section(r, ctx, inner.x + 4.0, y, inner.w - 8.0, false) + 2.0;

    if y > rect.bottom() - 24.0 {
        return;
    }
    let seg = RectF::new(rect.x, y, rect.w, 20.0);
    y = panel_header(
        r,
        ctx,
        seg,
        Icon::HardDrive,
        "STORAGE",
        Some(("MB/S R/W", ctx.theme.muted.with_alpha(0.6))),
    );
    let max_h = (rect.bottom() - 4.0 - y).max(0.0);
    storage_section(r, ctx, inner.x, y, inner.w, max_h);
}

fn draw_memory(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    // 背景占用填充层（旧版硬编码渐变近似为纯色，宽=占用%，不钳制外溢由卡片边框兜底）。
    let pct = mem_usage_pct(ctx.num("SUSEDMEM"), ctx.num("SFREEMEM"));
    if let Some(p) = pct {
        let fill_w = (rect.w * (p / 100.0) as f32).min(rect.w);
        if fill_w > 1.0 {
            r.fill_rounded(
                RectF::new(rect.x, rect.y, fill_w, rect.h),
                6.0,
                rgba(15, 43, 51, 0.55),
            );
        }
    }
    // 高卡走 mem_section（自带 DIMM 温度），header 不重复显示。
    let dimm = if rect.h >= 64.0 {
        None
    } else {
        dimm_temps(ctx)
    };
    let right = dimm.as_ref().map(|(s, max)| {
        (
            s.as_str(),
            value_color(&ctx.theme, Some(*max), Metric::Dimm),
        )
    });
    let y = panel_header(r, ctx, rect, Icon::MemoryStick, "MEMORY", right);
    let inner = rect.inset(6.0, 0.0);
    // 独立卡补已用/总量与占用条（旧版仅背景条表达，见文件头说明）。
    if rect.h >= 64.0 {
        mem_section(r, ctx, inner.x, y, inner.w);
    } else if let Some(p) = pct {
        text(
            r,
            RectF::new(inner.x + 4.0, y, inner.w - 8.0, 16.0),
            &format!("{p:.1}%"),
            style(12.0, ctx.theme.accent, FontFamily::Digital).align(TextAlign::Right),
        );
    }
}

fn draw_network(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    let y = panel_header(
        r,
        ctx,
        rect,
        Icon::Globe,
        &ctx.settings.network_name,
        Some((&nic_total(ctx), ctx.theme.muted)),
    );
    let inner = rect.inset(10.0, 0.0);
    net_section(r, ctx, inner.x, y + 2.0, inner.w, true);
    // 高卡时补网卡真名（SNIC{i}NAME；无 IP 键，见文件头说明）。
    if rect.h >= 92.0 {
        if let Some(name) = effective_nic(ctx.state, ctx.settings.nic_index)
            .and_then(|nic| ctx.state.hardware.get_frontend(&format!("SNIC{nic}NAME")))
        {
            if !name.trim().is_empty() {
                text(
                    r,
                    RectF::new(inner.x + 4.0, y + 34.0, inner.w - 8.0, 15.0),
                    name.trim(),
                    style(11.0, ctx.theme.muted, FontFamily::Mono),
                );
            }
        }
    }
}

fn draw_storage(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    let y = panel_header(
        r,
        ctx,
        rect,
        Icon::HardDrive,
        "STORAGE",
        Some(("MB/S R/W", ctx.theme.muted.with_alpha(0.6))),
    );
    let inner = rect.inset(6.0, 0.0);
    let max_h = (rect.bottom() - 4.0 - y).max(0.0);
    storage_section(r, ctx, inner.x, y, inner.w, max_h);
}

/// 标签字号适配：文本在基准字号下宽于可用宽时等比缩小，
/// 下限 6px 保持可读；放得下时保持基准字号。
fn fit_label_size(measured_w: f32, base_size: f32, avail_w: f32) -> f32 {
    if measured_w <= avail_w || measured_w <= 0.0 {
        return base_size;
    }
    (base_size * avail_w / measured_w).clamp(6.0, base_size)
}

fn draw_frames(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    // 旧版 FrameMetricsWidget：四列单行，名称在上数值在下，无大号 FPS
    // （FPS 在 UPTIME 卡）。窄面板也排得下。
    let theme = &ctx.theme;
    let inner = rect.inset(10.0, 0.0);
    let metrics: [(&str, &str, Color); 4] = [
        ("FRAME TIME", "SFRAMETIME", ctx.extras.chart_fps),
        ("GPU BUSY", "SGPUBUSY", ctx.extras.chart_gpu),
        ("GPU LAT", "SGPULATENCY", ctx.extras.chart_gpu),
        ("CPU BUSY", "SCPUBUSY", ctx.extras.chart_cpu),
    ];
    let cell_w = inner.w / 4.0;
    // 标签顶部留 4（高 18），数值在下方剩余空间（22..52）居中：
    // 数值区高 24，y = 22 + (30-24)/2 = 25（相对卡顶）。
    let cy = rect.y + 4.0;
    // 四标签统一字号：按最长标签（FRAME TIME）在列宽内能放下的字号，
    // 四列同号，不只缩一个；基准 16px，窄卡等比缩。
    let base = style(16.0, theme.accent, FontFamily::Mono);
    let max_label_w = metrics
        .iter()
        .map(|(label, _, _)| r.measure_text(label, &base).0)
        .fold(0.0f32, f32::max);
    let size = fit_label_size(max_label_w, 16.0, (cell_w - 4.0).max(0.0));
    // 数值基准 19px，四列统一字号按最宽值适配列宽。
    let values: Vec<String> = metrics
        .iter()
        .map(|(_, key, _)| fmt_frame(&ctx.disp(key, "0")).to_string())
        .collect();
    let value_base = style(19.0, theme.text, FontFamily::Digital);
    let max_value_w = values
        .iter()
        .map(|v| r.measure_text(v, &value_base).0)
        .fold(0.0f32, f32::max);
    let value_size = if max_value_w > cell_w - 4.0 && max_value_w > 0.0 {
        (19.0 * (cell_w - 4.0) / max_value_w).clamp(8.0, 19.0)
    } else {
        19.0
    };
    for (i, (label, _, color)) in metrics.iter().enumerate() {
        let cx = inner.x + i as f32 * cell_w;
        text(
            r,
            RectF::new(cx, cy, cell_w - 2.0, 18.0),
            label,
            style(size, theme.accent, FontFamily::Mono).align(TextAlign::Center),
        );
        let val = &values[i];
        let st = style(value_size, *color, FontFamily::Digital);
        let vw = r.measure_text(val, &st).0;
        let vx = cx + (cell_w - vw).max(0.0) / 2.0;
        text(r, RectF::new(vx, rect.y + 25.0, vw + 4.0, 24.0), val, st);
    }
}

/// History 读数区高度与曲线区：纵向（窄卡）读数区随卡高缩放，
/// 曲线至少保留约 24px（卡高足够时），最小高度下曲线不消失。
/// 返回 (读数区高, 曲线矩形)；横向宽卡曲线在右列、读数区固定高。
fn history_layout(rect: RectF, landscape: bool, left_w: f32) -> (f32, RectF) {
    if landscape {
        let graph = RectF::new(
            rect.x + left_w + 8.0,
            rect.y + 10.0,
            (rect.w - left_w - 18.0).max(0.0),
            (rect.h - 20.0).max(0.0),
        );
        return (42.0, graph);
    }
    let read_y = rect.y + 32.0;
    // 读数区可用高 = 底部留白以上减去曲线最小高；自然高 42。
    let avail = (rect.bottom() - 8.0 - read_y).max(0.0);
    let reading_h = (avail - 24.0).clamp(16.0, 42.0).min(avail.max(0.0));
    let graph_y = read_y + reading_h;
    let graph = RectF::new(
        rect.x + 10.0,
        graph_y,
        (rect.w - 20.0).max(0.0),
        (rect.bottom() - 8.0 - graph_y).max(0.0),
    );
    (reading_h, graph)
}

fn draw_history(r: &mut Renderer, ctx: &Ctx, rect: RectF) {
    let theme = &ctx.theme;
    let landscape = rect.w >= 520.0;
    let left_w = if landscape { 240.0 } else { rect.w };
    let inner_x = rect.x + 10.0;

    // Header：UPTIME + SUPTIME（fallback 00:00:00）。
    text(
        r,
        RectF::new(inner_x, rect.y + 6.0, 90.0, 18.0),
        "UPTIME",
        style(14.0, theme.muted, FontFamily::Mono).bold(),
    );
    text(
        r,
        RectF::new(inner_x + left_w - 130.0, rect.y + 6.0, 110.0, 18.0),
        &ctx.disp("SUPTIME", "00:00:00"),
        style(14.0, theme.accent, FontFamily::Digital).align(TextAlign::Right),
    );
    r.line(
        inner_x,
        rect.y + 27.0,
        inner_x + left_w - 20.0,
        rect.y + 27.0,
        ctx.extras.border,
        1.0,
    );

    // 四读数：CPU W / GPU W / FPS / PLUG W（插座整机功耗，
    // 2026-12-27 用户定加第四列；读不到显示 -- 且不带单位）。
    let plug = ctx.state.plug_w;
    let readings: [(&str, String, &str, Color); 4] = [
        ("CPU", ctx.disp("PCPUPKG", "0"), "W", ctx.extras.chart_cpu),
        ("GPU", ctx.disp("PGPU1", "0"), "W", ctx.extras.chart_gpu),
        ("FPS", ctx.disp("SRTSSFPS", "0"), "", ctx.extras.chart_fps),
        (
            "PLUG",
            plug.map(|w| format!("{w:.0}"))
                .unwrap_or_else(|| "--".to_string()),
            if plug.is_some() { "W" } else { "" },
            ctx.extras.chart_plug,
        ),
    ];
    let read_y = rect.y + 32.0;
    let (reading_h, graph) = history_layout(rect, landscape, left_w);
    // 读数区字号/间距随高度缩放（自然高 42 时 scale=1）。
    let scale = (reading_h / 42.0).clamp(0.5, 1.0);
    let col_w = ((left_w - 20.0).max(0.0)) / 4.0;
    for (i, (label, value, unit, color)) in readings.iter().enumerate() {
        let cx = inner_x + i as f32 * col_w;
        if i > 0 {
            r.line(
                cx - 6.0,
                read_y + 2.0 * scale,
                cx - 6.0,
                read_y + reading_h - 6.0 * scale,
                ctx.extras.border,
                1.0,
            );
        }
        // 列内水平居中：标签（无圆点，放大一号）与数值+单位分别居中。
        let label_style = style((11.0 * scale).max(9.0), *color, FontFamily::Mono);
        let label_w = r.measure_text(label, &label_style).0;
        let head_x = cx + ((col_w - label_w) / 2.0).max(0.0);
        text(
            r,
            RectF::new(head_x, read_y, label_w + 4.0, 14.0 * scale + 2.0),
            label,
            label_style,
        );
        let st = style((20.0 * scale).max(12.0), *color, FontFamily::Digital);
        let vw = r.measure_text(value, &st).0;
        let unit_style = style(10.0, color.with_alpha(0.75), FontFamily::Mono);
        let unit_w = if unit.is_empty() {
            0.0
        } else {
            r.measure_text(unit, &unit_style).0 + 3.0
        };
        let val_x = cx + ((col_w - vw - unit_w) / 2.0).max(0.0);
        text(
            r,
            RectF::new(
                val_x,
                read_y + 14.0 * scale,
                vw + 4.0,
                reading_h - 14.0 * scale,
            ),
            value,
            st,
        );
        if !unit.is_empty() {
            text(
                r,
                RectF::new(val_x + vw + 3.0, read_y + 22.0 * scale, 16.0, 13.0),
                unit,
                unit_style,
            );
        }
    }

    // 曲线区：横向版在右列，纵向版在读数下方（至少约 24px，见
    // history_layout）；极矮时也尽量画，不因阈值整条消失。
    if graph.w < 20.0 || graph.h < 8.0 {
        return;
    }
    // 只画曲线：无背景填充、无网格横线（实机反馈）。
    // PLUG 量程 600W（整机：CPU 150 + GPU 350 + 其余，封顶钳住）。
    let history = &ctx.state.history;
    let series: [(&VecDeque<f32>, f32, Color); 4] = [
        (&history.cpu, 150.0, ctx.extras.chart_cpu),
        (&history.gpu, 350.0, ctx.extras.chart_gpu),
        (&history.fps, 144.0, ctx.extras.chart_fps),
        (&history.plug, 600.0, ctx.extras.chart_plug),
    ];
    for (values, max, color) in series {
        let points = series_points(values, graph, max, history.capacity);
        if points.len() >= 2 {
            r.polyline(&points, color.with_alpha(0.95), 1.1, None, None);
        } else if let Some(&(px, py)) = points.first() {
            r.circle(px, py, 2.0, Some(color), None);
        }
    }
}

// ---------------------------------------------------------------------------
// 测试（纯函数，Linux 可跑）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::HardwareSnapshot;

    fn state(layout: &str, detached: &[&str]) -> AppState {
        let mut settings = Settings::default();
        settings.layout = layout.to_string();
        let mut s = AppState::new(settings);
        s.detached = detached.iter().map(|d| d.to_string()).collect();
        s
    }

    fn kinds(rects: &[(CardKind, RectF)]) -> Vec<CardKind> {
        rects.iter().map(|(k, _)| *k).collect()
    }

    fn assert_no_overlap(rects: &[(CardKind, RectF)]) {
        for (i, (ka, a)) in rects.iter().enumerate() {
            assert!(a.w > 0.0 && a.h > 0.0, "{ka:?} empty rect {a:?}");
            for (kb, b) in &rects[i + 1..] {
                let overlap =
                    a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom();
                assert!(!overlap, "{ka:?} {a:?} overlaps {kb:?} {b:?}");
            }
        }
    }

    #[test]
    fn vertical_layout_cards_and_no_overlap() {
        let rects = main_card_rects(&state("vertical", &[]), (280.0, 960.0));
        assert_eq!(
            kinds(&rects),
            [
                CardKind::Cpu,
                CardKind::Gpu,
                CardKind::System,
                CardKind::Frames,
                CardKind::History
            ]
        );
        assert_no_overlap(&rects);
        // history 吃剩余高度且贴底（底边 = 960-16）。
        let history = rects.last().unwrap().1;
        assert!(history.h >= HISTORY_MIN_V);
        assert!((history.bottom() - 944.0).abs() < 0.01);
        // 纵向不出现 memory/network/storage。
        assert!(!kinds(&rects).contains(&CardKind::Memory));
    }

    #[test]
    fn horizontal_layout_cards_and_no_overlap() {
        let rects = main_card_rects(&state("horizontal", &[]), (860.0, 480.0));
        let ks = kinds(&rects);
        for expected in [
            CardKind::Memory,
            CardKind::Storage,
            CardKind::Network,
            CardKind::Cpu,
            CardKind::Gpu,
            CardKind::Frames,
            CardKind::History,
        ] {
            assert!(ks.contains(&expected), "missing {expected:?} in {ks:?}");
        }
        assert!(!ks.contains(&CardKind::System));
        assert_no_overlap(&rects);
        // cpu/gpu 并排同高；左列宽 250。
        let cpu = rects.iter().find(|(k, _)| *k == CardKind::Cpu).unwrap().1;
        let gpu = rects.iter().find(|(k, _)| *k == CardKind::Gpu).unwrap().1;
        assert_eq!(cpu.y, gpu.y);
        assert!(gpu.x > cpu.right());
        let mem = rects
            .iter()
            .find(|(k, _)| *k == CardKind::Memory)
            .unwrap()
            .1;
        assert_eq!(mem.w, 250.0);
    }

    #[test]
    fn detached_cards_reflow() {
        // 纵向分离 cpu：其余上移补位，history 变高。
        let full = main_card_rects(&state("vertical", &[]), (280.0, 960.0));
        let cut = main_card_rects(&state("vertical", &["cpu"]), (280.0, 960.0));
        assert_eq!(cut[0].0, CardKind::Gpu);
        assert_eq!(cut[0].1.y, full[0].1.y);
        assert!(cut.last().unwrap().1.h > full.last().unwrap().1.h);
        assert_no_overlap(&cut);

        // 横向只剩一张 cpu/gpu 时占满右列。
        let one = main_card_rects(&state("horizontal", &["gpu"]), (860.0, 480.0));
        let cpu = one.iter().find(|(k, _)| *k == CardKind::Cpu).unwrap().1;
        assert!(cpu.w > 400.0);
        assert_no_overlap(&one);

        // 全部分离 → 无卡片。
        let none = main_card_rects(
            &state("vertical", &["cpu", "gpu", "system", "frames", "uptime"]),
            (280.0, 960.0),
        );
        assert!(none.is_empty());
    }

    #[test]
    fn horizontal_storage_hidden_when_no_disks() {
        let mut s = state("horizontal", &[]);
        s.hardware = HardwareSnapshot {
            values: vec![("TCPU".into(), "50".into())],
            fetched_at_ms: 1,
        };
        let ks = kinds(&main_card_rects(&s, (860.0, 480.0)));
        assert!(!ks.contains(&CardKind::Storage));
        // 有盘则出现。
        s.hardware.values.push(("SDISK1NAME".into(), "SSD".into()));
        let ks = kinds(&main_card_rects(&s, (860.0, 480.0)));
        assert!(ks.contains(&CardKind::Storage));
    }

    #[test]
    fn small_window_still_fits() {
        for (layout, size) in [("vertical", (240.0, 760.0)), ("horizontal", (794.0, 360.0))] {
            let rects = main_card_rects(&state(layout, &[]), size);
            assert_no_overlap(&rects);
            for (_, rect) in &rects {
                assert!(rect.bottom() <= size.1 - 8.0, "{layout} {rect:?} overflow");
            }
        }
    }

    #[test]
    fn min_size_cards_stay_inside_panel() {
        // 纵/横最小尺寸（app_win MAIN_MIN_*）：所有卡片不冲出顶部、
        // 底边不越过窗口高；标题栏以下的卡片 y 不小于标题栏底。
        // 横向 cpu/gpu 与标题栏并排（左列标题、右列卡片），故右列
        // 只断言 y>=内容顶，左列三卡断言 y>=标题栏底。
        let header_bottom = PAD + GAP + HEADER_H + GAP;
        for detached in [&[][..], &["cpu"][..], &["gpu"][..]] {
            let rects = main_card_rects(&state("vertical", detached), (240.0, 760.0));
            assert_no_overlap(&rects);
            for (kind, rect) in &rects {
                assert!(rect.y >= header_bottom, "vertical {kind:?} {rect:?}");
                assert!(rect.bottom() <= 760.0, "vertical {kind:?} {rect:?}");
            }
            let rects = main_card_rects(&state("horizontal", detached), (794.0, 360.0));
            assert_no_overlap(&rects);
            for (kind, rect) in &rects {
                assert!(rect.y >= PAD + GAP, "horizontal {kind:?} {rect:?}");
                assert!(rect.bottom() <= 360.0, "horizontal {kind:?} {rect:?}");
                if matches!(
                    kind,
                    CardKind::Memory | CardKind::Storage | CardKind::Network
                ) {
                    assert!(
                        rect.y >= header_bottom,
                        "horizontal left {kind:?} {rect:?} above header bottom"
                    );
                }
            }
        }
    }

    #[test]
    fn theme_mapping_and_fallback() {
        let mut settings = Settings::default();
        let dark = theme_for(&settings);
        assert_eq!(dark.bg, hex("#0f1115"));
        assert_eq!(dark.accent, hex("#00d4ff"));
        settings.theme = "light".into();
        assert_eq!(theme_for(&settings).bg, hex("#f5f6f8"));
        settings.theme = "tesla".into();
        assert_eq!(theme_for(&settings).accent, hex("#e82127"));
        settings.theme = "ferrari".into();
        assert_eq!(theme_for(&settings).text, hex("#0c0c0c"));
        settings.theme = "bogus".into();
        assert_eq!(theme_for(&settings).bg, dark.bg);
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(fmt_rate(None), "0.0");
        assert_eq!(fmt_rate(Some(12.34)), "12.3");
        assert_eq!(fmt_rate(Some(123.6)), "124");
        assert_eq!(fmt_frame("0"), "--");
        assert_eq!(fmt_frame("0.0"), "0.0");
        assert_eq!(fmt_frame("16.7"), "16.7");
        assert_eq!(fmt_clock(9, 5), "09:05");
        assert_eq!(fmt_date(2026, 12, 23), "2026/12 23");
        assert_eq!(mem_usage_pct(Some(8192.0), Some(8192.0)), Some(50.0));
        assert_eq!(mem_usage_pct(Some(0.0), Some(0.0)), None);
        assert_eq!(mem_usage_pct(None, Some(1.0)), None);
        // VRAM：SVMEMUSAGE 优先；为 0 时按已用/(已用+空闲) 算。
        assert_eq!(vram_usage_pct(Some(62.0), Some(1.0), Some(1.0)), Some(62.0));
        assert_eq!(vram_usage_pct(Some(0.0), Some(3.0), Some(1.0)), Some(75.0));
        assert_eq!(vram_usage_pct(None, Some(0.0), Some(0.0)), Some(0.0));
    }

    #[test]
    fn threshold_colors() {
        let theme = theme_for(&Settings::default());
        assert_eq!(value_color(&theme, Some(50.0), Metric::Temp), theme.text);
        assert_eq!(value_color(&theme, Some(60.0), Metric::Temp), theme.good);
        assert_eq!(value_color(&theme, Some(75.0), Metric::Temp), theme.warn);
        assert_eq!(value_color(&theme, Some(85.0), Metric::Temp), theme.bad);
        // dimm 跳过 success 档。
        assert_eq!(value_color(&theme, Some(44.0), Metric::Dimm), theme.text);
        assert_eq!(value_color(&theme, Some(46.0), Metric::Dimm), theme.warn);
        assert_eq!(value_color(&theme, None, Metric::Temp), theme.muted);
        // glow 第一档 accent。
        assert_eq!(glow_color(&theme, Some(40.0), Metric::Temp), theme.accent);
    }

    #[test]
    fn net_rate_switches_to_mb() {
        assert_eq!(
            fmt_net_rate("641.76", Some(641.76)),
            ("641.76".into(), "KB")
        );
        assert_eq!(fmt_net_rate("10240", Some(10240.0)), ("10.0".into(), "MB"));
        assert_eq!(fmt_net_rate("204800", Some(204800.0)), ("200".into(), "MB"));
    }

    #[test]
    fn status_light_rules() {
        assert_eq!(
            status_color(ConnStatus::Disconnected, Some("ok")),
            hex("#FF0055")
        );
        assert_eq!(status_color(ConnStatus::Unknown, None), hex("#FF0055"));
        assert_eq!(
            status_color(ConnStatus::Connected, Some("missing")),
            hex("#FFB347")
        );
        assert_eq!(
            status_color(ConnStatus::Connected, Some("unknown")),
            hex("#FFB347")
        );
        assert_eq!(status_color(ConnStatus::Connected, None), hex("#FFB347"));
        assert_eq!(
            status_color(ConnStatus::Connected, Some("installed")),
            hex("#00FF00")
        );
    }

    #[test]
    fn series_points_clamp_and_right_align() {
        let values: VecDeque<f32> = [0.0, 75.0, 300.0].into_iter().collect();
        let rect = RectF::new(0.0, 0.0, 118.0, 100.0);
        let pts = series_points(&values, rect, 150.0, 60);
        assert_eq!(pts.len(), 3);
        assert_eq!(pts[2].0, 118.0); // 最新贴右缘
        assert_eq!(pts[2].1, 0.0); // 超量程钳到顶
        assert_eq!(pts[0].1, 100.0);
        assert!(series_points(&VecDeque::new(), rect, 150.0, 60).is_empty());
        // 非有限值按 0 处理（贴底），不产生 NaN/∞ 坐标。
        let values: VecDeque<f32> = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 75.0]
            .into_iter()
            .collect();
        let pts = series_points(&values, rect, 150.0, 60);
        assert_eq!(pts.len(), 4);
        for (x, y) in &pts {
            assert!(x.is_finite() && y.is_finite(), "{pts:?}");
        }
        assert_eq!(pts[0].1, 100.0);
        assert_eq!(pts[1].1, 100.0);
        assert_eq!(pts[2].1, 100.0);
        assert_eq!(pts[3].1, 50.0);
    }

    #[test]
    fn history_graph_survives_min_height() {
        // 纵向最小 history 高 88：读数区压缩，曲线至少约 24px。
        let rect = RectF::new(16.0, 0.0, 248.0, HISTORY_MIN_V);
        let (reading_h, graph) = history_layout(rect, false, rect.w);
        assert!(reading_h < 42.0, "reading_h={reading_h}");
        assert!(graph.h >= 24.0, "graph={graph:?}");
        assert!(graph.bottom() <= rect.bottom());
        // 自然高时读数区不压缩。
        let tall = RectF::new(16.0, 0.0, 248.0, 200.0);
        let (reading_h, graph) = history_layout(tall, false, tall.w);
        assert_eq!(reading_h, 42.0);
        assert!(graph.h > 100.0);
    }

    #[test]
    fn missing_sensor_shows_dashes_not_zero() {
        let mut s = state("vertical", &[]);
        s.hardware.values = vec![("TCPU".into(), "0".into()), ("TGPU1".into(), "  ".into())];
        let ctx = Ctx::new(&s);
        // 键存在值为 "0" 仍显示 0（与真实零不可区分，契约限制）。
        assert_eq!(ctx.disp("TCPU", "0"), "0");
        // 空串/缺失一律 "--"，不用调用方 "0" fallback。
        assert_eq!(ctx.disp("TGPU1", "0"), "--");
        assert_eq!(ctx.disp("NOPE", "0"), "--");
        // 真 fallback 通道：SUPTIME 缺失显示 00:00:00、无盘符显示空白。
        assert_eq!(ctx.disp("SUPTIME", "00:00:00"), "00:00:00");
        assert_eq!(ctx.disp("SDISK1LETTER", ""), "");
    }

    #[test]
    fn header_layout_narrow_no_overlap() {
        // 纵向最小宽 240 -> 内容宽 208；横向左列 250；常规 248。
        for width in [208.0, 248.0, 250.0, 400.0] {
            let (icon_w, text_w, clock_w) = header_layout(width);
            let weather_right = icon_w + 2.0 + text_w;
            let clock_left = width - 16.0 - clock_w;
            assert!(
                weather_right <= clock_left,
                "width={width} weather_right={weather_right} clock_left={clock_left}"
            );
            assert!(clock_w >= 84.0 && text_w > 30.0, "width={width}");
        }
    }

    #[test]
    fn processor_rows_short_card_keeps_all_rows() {
        // 可用高只有 40（矮卡）：5 行各 8px 全部画完，不丢末行。
        assert_eq!(processor_row_h(40.0), 8.0);
        assert!(processor_row_h(40.0) * 5.0 <= 40.0);
        assert_eq!(processor_row_h(200.0), 19.0);
        assert_eq!(processor_row_h(0.0), 0.0);
    }

    #[test]
    fn storage_cols_shared_by_height_and_draw() {
        assert_eq!(storage_cols(149.0), 1);
        assert_eq!(storage_cols(150.0), 2);
        // 旧版恒两列：窄卡内宽 168 仍双列 2 行；极窄单列 4 行不丢盘。
        let mut s = state("vertical", &[]);
        s.hardware.values = (1..=4)
            .map(|i| (format!("SDISK{i}NAME"), format!("Disk{i}")))
            .collect();
        assert_eq!(disk_rows(&s, storage_cols(168.0)), 2);
        assert_eq!(disk_rows(&s, storage_cols(140.0)), 4);
        assert_eq!(disk_rows(&s, storage_cols(236.0)), 2);
        assert!(storage_height(4) > storage_height(2));
    }

    #[test]
    fn effective_nic_auto_and_fallback() {
        let mut s = state("vertical", &[]);
        // 无网卡：只有速率键（sidecar 无网卡时的不对称输出）也算无。
        s.hardware.values = vec![("SNIC1DLRATE".into(), "0.00".into())];
        assert_eq!(effective_nic(&s, -1), None);
        assert_eq!(effective_nic(&s, 1), None);
        // 自动：第一个可用（SNIC1NAME 存在用 1 号）。
        s.hardware.values = vec![
            ("SNIC2NAME".into(), "Wi-Fi".into()),
            ("SNIC1NAME".into(), "Ethernet".into()),
            ("SNIC3NAME".into(), " ".into()),
        ];
        assert_eq!(effective_nic(&s, -1), Some(1));
        // 所选存在用所选；所选不存在/为空回退第一个可用。
        assert_eq!(effective_nic(&s, 2), Some(2));
        assert_eq!(effective_nic(&s, 7), Some(1));
        assert_eq!(effective_nic(&s, 3), Some(1));
        assert_eq!(effective_nic(&s, 0), Some(1));
    }

    #[test]
    fn fit_label_size_shrinks_only_when_needed() {
        // 放得下保持 9px；FRAME TIME 窄列等比缩小；极窄下限 6px。
        assert_eq!(fit_label_size(40.0, 9.0, 51.0), 9.0);
        assert!((fit_label_size(54.0, 9.0, 45.0) - 7.5).abs() < 0.01);
        assert_eq!(fit_label_size(200.0, 9.0, 40.0), 6.0);
        assert_eq!(fit_label_size(0.0, 9.0, 40.0), 9.0);
    }

    #[test]
    fn civil_from_unix_known_date() {
        // 2026-12-23 01:15:00 UTC
        assert_eq!(civil_from_unix(1797988500), (2026, 12, 23, 1, 15));
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0));
    }
}
