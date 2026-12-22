//! 第 0 波冻结契约：数据 / 状态 / 文件三份契约的共享类型。
//!
//! 依据：docs/migration/analysis-{frontend,rust,sidecar}.md（对现有实现的逐项核对）。
//! 并行各线只依赖本文件定义的接口；接口变更先改这里并通知集成方，不要在各线私自改签名。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

// ---------------------------------------------------------------------------
// 基础几何与颜色（逻辑像素，f32；物理像素换算在窗口层按 DPI 做）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    pub fn inset(&self, dx: f32, dy: f32) -> Self {
        Self::new(
            self.x + dx,
            self.y + dy,
            self.w - dx * 2.0,
            self.h - dy * 2.0,
        )
    }
}

/// 预乘 alpha 语义在渲染层处理；这里存直通 RGBA，0.0..=1.0。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::rgba(r, g, b, 1.0)
    }
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.strip_prefix('#')?;
        if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let v = u32::from_str_radix(s, 16).ok()?;
        Some(Self::rgb(
            ((v >> 16) & 0xff) as f32 / 255.0,
            ((v >> 8) & 0xff) as f32 / 255.0,
            (v & 0xff) as f32 / 255.0,
        ))
    }
    pub fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }
    /// 与另一颜色按 t 线性混合（t=0 为 self，t=1 为 other）。
    pub fn mix(self, other: Color, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self::rgba(
            self.r + (other.r - self.r) * t,
            self.g + (other.g - self.g) * t,
            self.b + (other.b - self.b) * t,
            self.a + (other.a - self.a) * t,
        )
    }
}

// ---------------------------------------------------------------------------
// 文件契约 1：settings.json（字段/默认值与 src-tauri/src/settings.rs 完全一致）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_layout")]
    pub layout: String,
    #[serde(default = "default_zoom")]
    pub zoom: f64,
    #[serde(default = "default_cpu_name")]
    pub cpu_name: String,
    #[serde(default = "default_gpu_name")]
    pub gpu_name: String,
    #[serde(default = "default_network_name")]
    pub network_name: String,
    #[serde(default = "default_nic_index")]
    pub nic_index: i32,
    #[serde(default)]
    pub latitude: f64,
    #[serde(default)]
    pub longitude: f64,
    #[serde(default = "default_location_name")]
    pub location_name: String,
    /// 腾讯天气省/市名；两者都非空才请求天气。latitude/longitude 仅回显预设。
    #[serde(default = "default_weather_province")]
    pub weather_province: String,
    #[serde(default = "default_weather_city")]
    pub weather_city: String,
    #[serde(default)]
    pub card_palette: CardPaletteSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            layout: default_layout(),
            zoom: default_zoom(),
            cpu_name: default_cpu_name(),
            gpu_name: default_gpu_name(),
            network_name: default_network_name(),
            nic_index: default_nic_index(),
            latitude: 0.0,
            longitude: 0.0,
            location_name: default_location_name(),
            weather_province: default_weather_province(),
            weather_city: default_weather_city(),
            card_palette: CardPaletteSettings::default(),
        }
    }
}

impl Settings {
    pub fn is_horizontal(&self) -> bool {
        self.layout == "horizontal"
    }
    /// 主面板缩放钳制（前端滚轮范围见 analysis-frontend §3.4；读盘值不钳制，绘制时钳制）。
    pub fn zoom_clamped(&self) -> f32 {
        if self.zoom.is_finite() {
            self.zoom.clamp(0.3, 3.0) as f32
        } else {
            1.0
        }
    }
}

fn default_theme() -> String {
    "dark".to_string()
}
fn default_layout() -> String {
    "vertical".to_string()
}
fn default_zoom() -> f64 {
    1.0
}
fn default_cpu_name() -> String {
    "CPU".to_string()
}
fn default_gpu_name() -> String {
    "GPU".to_string()
}
fn default_network_name() -> String {
    "NETWORK".to_string()
}
fn default_nic_index() -> i32 {
    -1
}
fn default_location_name() -> String {
    "—".to_string()
}
fn default_weather_province() -> String {
    "新疆".to_string()
}
fn default_weather_city() -> String {
    "乌鲁木齐".to_string()
}

/// 配色单独容错：任一字段畸形只回该字段默认，不拖垮整份设置（与旧版一致）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(from = "serde_json::Value")]
pub struct CardPaletteSettings {
    pub enabled: bool,
    pub strength: f64,
    pub colors: CardPaletteColors,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(from = "serde_json::Value")]
pub struct CardPaletteColors {
    pub cpu: String,
    pub gpu: String,
    pub system: String,
    pub frames: String,
    pub history: String,
}

impl Default for CardPaletteSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            strength: 4.0,
            colors: CardPaletteColors::default(),
        }
    }
}

impl Default for CardPaletteColors {
    fn default() -> Self {
        Self {
            cpu: "#3058FF".to_string(),
            gpu: "#4EB58D".to_string(),
            system: "#C9A05C".to_string(),
            frames: "#9D81C3".to_string(),
            history: "#FFDE48".to_string(),
        }
    }
}

impl From<Value> for CardPaletteSettings {
    fn from(value: Value) -> Self {
        let mut palette = Self::default();
        if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
            palette.enabled = enabled;
        }
        if let Some(strength) = value
            .get("strength")
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite())
        {
            palette.strength = strength.clamp(0.0, 12.0);
        }
        if let Some(colors) = value.get("colors") {
            palette.colors = CardPaletteColors::from(colors.clone());
        }
        palette
    }
}

impl From<Value> for CardPaletteColors {
    fn from(value: Value) -> Self {
        let mut colors = Self::default();
        for (kind, color) in [
            ("cpu", &mut colors.cpu),
            ("gpu", &mut colors.gpu),
            ("system", &mut colors.system),
            ("frames", &mut colors.frames),
            ("history", &mut colors.history),
        ] {
            if let Some(input) = value.get(kind).and_then(Value::as_str) {
                if input.len() == 7
                    && input.starts_with('#')
                    && input.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
                {
                    *color = input.to_ascii_uppercase();
                }
            }
        }
        colors
    }
}

impl CardPaletteColors {
    pub fn get(&self, kind: CardKind) -> &str {
        match kind {
            CardKind::Cpu => &self.cpu,
            CardKind::Gpu => &self.gpu,
            CardKind::System | CardKind::Memory | CardKind::Network | CardKind::Storage => {
                &self.system
            }
            CardKind::Frames => &self.frames,
            CardKind::History => &self.history,
        }
    }
    pub fn set(&mut self, kind: CardKind, hex: String) {
        match kind {
            CardKind::Cpu => self.cpu = hex,
            CardKind::Gpu => self.gpu = hex,
            CardKind::System | CardKind::Memory | CardKind::Network | CardKind::Storage => {
                self.system = hex
            }
            CardKind::Frames => self.frames = hex,
            CardKind::History => self.history = hex,
        }
    }
}

// ---------------------------------------------------------------------------
// 文件契约 2/3：window-state.json / widget-window-state.json（物理像素）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    /// 主窗物理宽高（原生版新增；旧存档无此字段回 0 = 用布局基准尺寸）。
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub monitor_name: Option<String>,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WidgetState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub monitor_name: Option<String>,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
    #[serde(default = "default_zoom")]
    pub zoom: f64,
    #[serde(default)]
    pub attached_to_main: bool,
    #[serde(default)]
    pub attached_offset_y: i32,
    #[serde(default)]
    pub attached_width_ratio: Option<f64>,
    #[serde(default)]
    pub attached_height_ratio: Option<f64>,
    #[serde(default)]
    pub attached_main_height: Option<u32>,
    #[serde(default)]
    pub attached_offset_y_ratio: Option<f64>,
}

impl WidgetState {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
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
        }
    }
    pub fn clear_attachment(&mut self) {
        self.attached_to_main = false;
        self.attached_offset_y = 0;
        self.attached_width_ratio = None;
        self.attached_height_ratio = None;
        self.attached_main_height = None;
        self.attached_offset_y_ratio = None;
    }
}

pub type WidgetStates = BTreeMap<String, WidgetState>;

// ---------------------------------------------------------------------------
// 卡片种类（8 种独立卡片 id 与旧版一致，见 analysis-rust §3.2）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CardKind {
    Cpu,
    Gpu,
    System,
    Memory,
    Network,
    Storage,
    Frames,
    History,
}

impl CardKind {
    pub const ALL: [CardKind; 8] = [
        CardKind::Cpu,
        CardKind::Gpu,
        CardKind::System,
        CardKind::Memory,
        CardKind::Network,
        CardKind::Storage,
        CardKind::Frames,
        CardKind::History,
    ];
    pub fn id(&self) -> &'static str {
        match self {
            CardKind::Cpu => "cpu",
            CardKind::Gpu => "gpu",
            CardKind::System => "system",
            CardKind::Memory => "memory",
            CardKind::Network => "network",
            CardKind::Storage => "storage",
            CardKind::Frames => "frames",
            CardKind::History => "uptime",
        }
    }
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.id() == id)
    }
    pub fn default_title(&self) -> &'static str {
        match self {
            CardKind::Cpu => "CPU",
            CardKind::Gpu => "GPU",
            CardKind::System => "SYSTEM",
            CardKind::Memory => "MEMORY",
            CardKind::Network => "NETWORK",
            CardKind::Storage => "STORAGE",
            CardKind::Frames => "FRAMES",
            CardKind::History => "UPTIME",
        }
    }
}

// ---------------------------------------------------------------------------
// 数据契约：sidecar /api/hardware（全部值为字符串，键序 = sidecar 枚举序）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct HardwareSnapshot {
    /// 保持 sidecar 返回顺序（传感器映射依赖原始顺序，见 docs/KNOWN-FACTS.md §五）。
    pub values: Vec<(String, String)>,
    /// 本地接收时刻（Unix 毫秒），0 = 从未收到。
    pub fetched_at_ms: u64,
}

impl HardwareSnapshot {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    /// 前端取值规则：先查原键，再查 `Value.{key}`（见 analysis-frontend §2.0）。
    pub fn get_frontend(&self, key: &str) -> Option<&str> {
        self.get(key).or_else(|| {
            let prefixed = format!("Value.{key}");
            self.get(&prefixed)
        })
    }
    pub fn f64(&self, key: &str) -> Option<f64> {
        self.get_frontend(key)?.trim().parse::<f64>().ok()
    }
    pub fn f64_or(&self, key: &str, fallback: f64) -> f64 {
        self.f64(key).unwrap_or(fallback)
    }
    /// 显示用字符串：缺失/空串回 fallback（前端区分 "0" / "--" / "—"，由调用方选）。
    pub fn display(&self, key: &str, fallback: &str) -> String {
        match self.get_frontend(key) {
            Some(v) if !v.trim().is_empty() => v.trim().to_string(),
            _ => fallback.to_string(),
        }
    }
    pub fn pawnio_status(&self) -> Option<&str> {
        self.get("__pawnio_status")
    }
    pub fn is_admin(&self) -> Option<bool> {
        self.get("__admin")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }
    /// 动态键：以 prefix 开头、按出现顺序返回 (键, 值)。
    pub fn prefixed<'a>(
        &'a self,
        prefix: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
        self.values
            .iter()
            .filter(move |(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Weather {
    /// 图标字符（旧版映射表，见 analysis-rust §2.1 get_weather）。
    pub icon: String,
    pub degree_c: String,
    pub province: String,
    pub city: String,
    pub fetched_at_ms: u64,
    /// true = 请求失败后展示的旧缓存（计划要求标注过期；旧版直接报错，原生版改进）。
    pub stale: bool,
}

// ---------------------------------------------------------------------------
// 状态契约：窗口线程独占的应用状态；后台线程只通过 AppMsg 回传
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnStatus {
    Unknown,
    Connected,
    Disconnected,
}

#[derive(Debug, Clone)]
pub struct History {
    pub cpu: VecDeque<f32>,
    pub gpu: VecDeque<f32>,
    pub fps: VecDeque<f32>,
    pub capacity: usize,
}

impl Default for History {
    fn default() -> Self {
        Self {
            cpu: VecDeque::new(),
            gpu: VecDeque::new(),
            fps: VecDeque::new(),
            capacity: 60,
        }
    }
}

impl History {
    pub fn push(&mut self, cpu: f32, gpu: f32, fps: f32) {
        for (q, v) in [
            (&mut self.cpu, cpu),
            (&mut self.gpu, gpu),
            (&mut self.fps, fps),
        ] {
            q.push_back(v);
            while q.len() > self.capacity {
                q.pop_front();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub settings: Settings,
    /// 设置窗口打开时的草稿（配色预览用）；None = 未在编辑。
    pub draft: Option<Settings>,
    pub hardware: HardwareSnapshot,
    pub conn: ConnStatus,
    pub last_error: Option<String>,
    pub weather: Option<Weather>,
    pub weather_error: Option<String>,
    pub history: History,
    /// 已分离（有持久化记录）的卡片 id，主面板据此隐藏对应卡片。
    pub detached: Vec<String>,
    /// sidecar 进程是否在运行（守护线程上报）。
    pub sidecar_running: bool,
    /// 首份真实数据是否已上屏（冷启动计时/显示窗口用）。
    pub first_data_shown: bool,
}

impl AppState {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            draft: None,
            hardware: HardwareSnapshot::default(),
            conn: ConnStatus::Unknown,
            last_error: None,
            weather: None,
            weather_error: None,
            history: History::default(),
            detached: Vec::new(),
            sidecar_running: false,
            first_data_shown: false,
        }
    }
    /// 绘制时生效的设置（有草稿用草稿，实现配色实时预览）。
    pub fn effective_settings(&self) -> &Settings {
        self.draft.as_ref().unwrap_or(&self.settings)
    }
    pub fn is_detached(&self, kind: CardKind) -> bool {
        self.detached.iter().any(|id| id == kind.id())
    }
}

/// 后台线程 → 窗口线程的消息。经 PostMessageW(WM_APP + n) 以 Box 指针传递，
/// 窗口线程负责回收；同类数据只留最新一份（发送方合并，见 data.rs）。
#[derive(Debug)]
pub enum AppMsg {
    Hardware(Result<HardwareSnapshot, String>),
    HddRefresh(Result<HardwareSnapshot, String>),
    Weather(Result<Weather, String>),
    /// 天气目标被清空（省/市任一为空）：窗口线程应清掉已显示的天气。
    /// 经 WM_APP_WEATHER 通道发送。
    WeatherCleared,
    SidecarRunning(bool),
}

pub const WM_APP_HARDWARE: u32 = 0x8000 + 1; // WM_APP + 1
pub const WM_APP_WEATHER: u32 = 0x8000 + 2;
pub const WM_APP_SIDECAR: u32 = 0x8000 + 3;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
