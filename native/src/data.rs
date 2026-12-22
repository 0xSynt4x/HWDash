//! 数据契约实现（B 线）：sidecar 启动/守护/退出清理、HTTP 轮询（单飞+退避）、天气。
//! 签名冻结（见 docs/migration/contracts.md）。
use crate::contract::{AppMsg, HardwareSnapshot, Weather};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub const SIDECAR_BASE: &str = "http://localhost:7453";

pub fn find_sidecar_exe() -> Option<PathBuf> { unimplemented!() }
pub fn parse_hardware_json(body: &str) -> Result<HardwareSnapshot, String> { let _ = body; unimplemented!() }
pub fn fetch_hardware() -> Result<HardwareSnapshot, String> { unimplemented!() }
pub fn fetch_hdd_refresh() -> Result<HardwareSnapshot, String> { unimplemented!() }
pub fn check_health() -> Result<(), String> { unimplemented!() }
pub fn weather_icon(code: &str) -> &'static str { let _ = code; unimplemented!() }
pub fn fetch_weather(province: &str, city: &str) -> Result<Weather, String> { let _ = (province, city); unimplemented!() }

/// sidecar 进程管理：start 后台守护重启，shutdown 走完整清理（先停 ETW 再杀进程）。
pub struct SidecarManager { _private: () }
impl SidecarManager {
    pub fn new() -> Self { unimplemented!() }
    pub fn start(&mut self) { unimplemented!() }
    pub fn shutdown(&mut self) { unimplemented!() }
    pub fn is_running(&self) -> bool { unimplemented!() }
}

/// 轮询控制（窗口线程写，轮询线程读）。
pub struct PollControl {
    pub paused: AtomicBool,
    pub stop: AtomicBool,
    pub hdd_request: AtomicBool,
    pub weather_target: Mutex<Option<(String, String)>>,
}
impl PollControl {
    pub fn new() -> Self { unimplemented!() }
    pub fn set_paused(&self, paused: bool) { let _ = paused; unimplemented!() }
    pub fn request_hdd(&self) { unimplemented!() }
    pub fn set_weather_target(&self, province: &str, city: &str) { let _ = (province, city); unimplemented!() }
    pub fn stop(&self) { unimplemented!() }
}

/// 启动轮询线程：500ms 单飞请求 /api/hardware，失败指数退避；
/// 结果以 Box<AppMsg> 经 PostMessageW(WM_APP_*) 发到 hwnd（isize 形式的 HWND）。
/// paused 时不请求；恢复可见时由 set_paused(false) 立即唤醒请求一次。
/// 天气按 weather_target 每 10 分钟请求一次，目标变化立即请求。
pub fn spawn_poller(hwnd: isize, control: Arc<PollControl>) -> std::thread::JoinHandle<()> {
    let _ = (hwnd, control);
    unimplemented!()
}
