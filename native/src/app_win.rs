//! Windows 应用骨架（第 2 波 B 线集成）：单实例、窗口过程、消息循环、
//! 主窗口/独立卡片/设置窗口、托盘、拖动分离/吸附/贴附、暂停与退出清理。
//!
//! 约束（见 docs/contracts.md）：
//! - 应用状态只在窗口线程访问（thread_local 全局），后台线程只经
//!   PostMessageW(WM_APP+n) 以 Box<AppMsg> 回传，本文件负责回收。
//! - 单实例判定在建窗/读配置/启动采集轮询之前完成，互斥体持有到退出清理结束。
//! - wndproc 内 catch_unwind，panic 写 exe 同目录 hwdash-native.log，不穿 FFI。
//!
//! 与并行线的接口假设（cards.rs / settings_ui.rs 尚未落地，签名以文件头注释为准）：
//! - cards::draw_main / draw_card / main_card_rects / theme_for（已冻结）。
//! - settings_ui::SettingsUi（C 线已落地）：`take_color_pick_request()
//!   -> Option<CardKind>`、`apply_color_pick(kind, hex: &str)`、
//!   `take_copy_text() -> Option<String>`、`on_release()`（滑杆抬起）。
//!
//! 以下少数 API 用直接 FFI 声明，避免为它们扩大 windows crate feature 集
//! （保持最小 feature 集，见 contracts.md）：
//! - Win32_System_RemoteDesktop：WTSRegisterSessionNotification 等。
//! - Win32_System_DataExchange：OpenClipboard / EmptyClipboard / SetClipboardData。
//! - Win32_System_Memory：GlobalAlloc / GlobalLock / GlobalUnlock / GlobalFree。
//! - Win32_UI_Accessibility：SetFocus / GetFocus。
//! - Win32_Security：CreateMutexW（System::Threading 内被该 feature 门控）。
//! - EN_CHANGE / ES_AUTOHSCROLL 常量在当前 feature 集下不可见，自行定义。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, COLORREF, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateFontW, DeleteObject, EndPaint, InvalidateRect,
    ScreenToClient, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    FF_DONTCARE, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{ChooseColorW, CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, VK_ESCAPE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::cards;
use crate::config;
use crate::contract::{
    AppMsg, AppState, CardKind, Color, ConnStatus, RectF, Settings, WidgetState, WidgetStates,
    WindowState, WM_APP_HARDWARE, WM_APP_PLUG, WM_APP_WEATHER,
};
use crate::data::{spawn_poller, PollControl};
use crate::render::{reset_factories, RenderError, Renderer};
use crate::settings_ui::{SettingsAction, SettingsUi};
use crate::window::{self, Tray};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 主窗口类名（单实例激活时 FindWindowW 用此名；label 固定 main 语义）。
const MAIN_CLASS: PCWSTR = w!("HWDashNativeMain");
const CARD_CLASS: PCWSTR = w!("HWDashNativeCard");
const SETTINGS_CLASS: PCWSTR = w!("HWDashNativeSettings");
const MUTEX_NAME: PCWSTR = w!("Global\\HWDashNativeSingleInstance");
const ACTIVATE_MSG_NAME: PCWSTR = w!("HWDashNativeActivate");
// 并行对照模式（HWDASH_PARALLEL=1）同名对象加后缀，与正式版互不冲突：
// 单实例互斥、激活消息、窗口类（FindWindow 激活定位）全部隔离。
const MAIN_CLASS_PARALLEL: PCWSTR = w!("HWDashNativeMainParallel");
const CARD_CLASS_PARALLEL: PCWSTR = w!("HWDashNativeCardParallel");
const SETTINGS_CLASS_PARALLEL: PCWSTR = w!("HWDashNativeSettingsParallel");
const MUTEX_NAME_PARALLEL: PCWSTR = w!("Global\\HWDashNativeSingleInstanceParallel");
const ACTIVATE_MSG_NAME_PARALLEL: PCWSTR = w!("HWDashNativeActivateParallel");

fn main_class() -> PCWSTR {
    if crate::collector::parallel_enabled() {
        MAIN_CLASS_PARALLEL
    } else {
        MAIN_CLASS
    }
}
fn card_class() -> PCWSTR {
    if crate::collector::parallel_enabled() {
        CARD_CLASS_PARALLEL
    } else {
        CARD_CLASS
    }
}
fn settings_class() -> PCWSTR {
    if crate::collector::parallel_enabled() {
        SETTINGS_CLASS_PARALLEL
    } else {
        SETTINGS_CLASS
    }
}
fn mutex_name() -> PCWSTR {
    if crate::collector::parallel_enabled() {
        MUTEX_NAME_PARALLEL
    } else {
        MUTEX_NAME
    }
}
fn activate_msg_name() -> PCWSTR {
    if crate::collector::parallel_enabled() {
        ACTIVATE_MSG_NAME_PARALLEL
    } else {
        ACTIVATE_MSG_NAME
    }
}
const TASKBAR_CREATED_MSG_NAME: PCWSTR = w!("TaskbarCreated");

/// 主窗基准/最小逻辑尺寸（docs/contracts.md；横向为原生版约定）。
const MAIN_BASE_VERTICAL: (f32, f32) = (280.0, 960.0);
const MAIN_BASE_HORIZONTAL: (f32, f32) = (860.0, 480.0);
const MAIN_MIN_VERTICAL: (f32, f32) = (240.0, 760.0);
const MAIN_MIN_HORIZONTAL: (f32, f32) = (794.0, 360.0);
/// 独立卡片默认逻辑尺寸（docs/contracts.md：360×220）。
const CARD_DEFAULT_LOGICAL: (f32, f32) = (360.0, 220.0);
const SETTINGS_LOGICAL: (f32, f32) = (520.0, 677.0);
/// 边缘缩放热区（物理像素）与圆角半径（逻辑像素）。
const RESIZE_BORDER_PX: i32 = 6;
const CORNER_RADIUS_LOGICAL: f32 = 8.0;
/// 卡片拖动分离阈值（docs/contracts.md）。
const DRAG_THRESHOLD_PX: i32 = 8;
/// 吸附阈值（逻辑像素，乘 DPI scale 后用；docs/contracts.md 为 18×scale）。
const SNAP_THRESHOLD_LOGICAL: f32 = 24.0;

const TIMER_ID: usize = 1;
const TIMER_INTERVAL_MS: u32 = 1000;
/// 状态节流保存间隔（拖动/缩放中只记脏，定时器或松手时落盘）。
const SAVE_THROTTLE: Duration = Duration::from_millis(500);

// 菜单命令 id（WM_COMMAND 低字）。
const CMD_SHOW: usize = 1001;
const CMD_SETTINGS: usize = 1002;
const CMD_LAYOUT_TOGGLE: usize = 1003;
const CMD_TOGGLE_VISIBLE: usize = 1004;
const CMD_QUIT: usize = 1005;
const CMD_THEME_BASE: usize = 1100; // + 主题下标
const CMD_NIC_BASE: usize = 1200; // + (nic_index + 1)，0 = 自动(-1)
const THEMES: [&str; 4] = ["dark", "light", "tesla", "ferrari"];
const THEME_LABELS: [&str; 4] = ["深色 (dark)", "浅色 (light)", "Tesla", "Ferrari"];

// GWLP_USERDATA 窗口种类标识：主窗/设置窗固定值，卡片窗为 100 + CardKind 下标。
const UD_MAIN: isize = 1;
const UD_SETTINGS: isize = 2;
const UD_CARD_BASE: isize = 100;

// ---------------------------------------------------------------------------
// 缺失 feature 的直接 FFI（见文件头说明；集成补 feature 后可删除）
// ---------------------------------------------------------------------------

#[link(name = "wtsapi32")]
extern "system" {
    fn WTSRegisterSessionNotification(hwnd: HWND, flags: u32) -> i32;
    fn WTSUnRegisterSessionNotification(hwnd: HWND) -> i32;
}
extern "system" {
    fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: PCWSTR) -> HANDLE;
    fn SetFocus(hwnd: HWND) -> HWND;
    fn GetFocus() -> HWND;
    fn OpenClipboard(hwnd: HWND) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, mem: HANDLE) -> HANDLE;
    fn GlobalAlloc(flags: u32, bytes: usize) -> HANDLE;
    fn GlobalLock(mem: HANDLE) -> *mut c_void;
    fn GlobalUnlock(mem: HANDLE) -> i32;
    fn GlobalFree(mem: HANDLE) -> HANDLE;
    fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> HANDLE;
    fn CloseDesktop(desktop: HANDLE) -> i32;
    fn GetUserObjectInformationW(
        object: HANDLE,
        index: i32,
        info: *mut c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;
}

/// 启动时会话是否已锁屏：输入桌面不是 "Default"（锁屏在 Winlogon 桌面）
/// 或打不开输入桌面都按锁屏处理；查询本身失败则默认未锁（靠后续
/// WM_WTSSESSION_CHANGE 纠正），避免误暂停轮询。
fn session_locked_at_startup() -> bool {
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const UOI_NAME: i32 = 2;
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_invalid() {
            return true;
        }
        let mut buf = [0u16; 64];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * 2) as u32,
            &mut needed,
        );
        CloseDesktop(desktop);
        if ok == 0 {
            return false;
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        !String::from_utf16_lossy(&buf[..end]).eq_ignore_ascii_case("Default")
    }
}
const NOTIFY_FOR_THIS_SESSION: u32 = 0;
const EN_CHANGE: u32 = 0x0300;
const ES_AUTOHSCROLL: u32 = 0x0080;
const MK_LBUTTON: usize = 0x0001;
const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;

// ---------------------------------------------------------------------------
// 全局（窗口线程独占）与日志
// ---------------------------------------------------------------------------

thread_local! {
    static APP: RefCell<Option<Box<App>>> = const { RefCell::new(None) };
}
/// 注册消息 id（激活 / TaskbarCreated），wndproc 里比对；0 = 未注册。
static ACTIVATE_MSG: AtomicU32 = AtomicU32::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
/// 设置窗句柄（消息循环 IsDialogMessageW 用，避免每条消息借 APP）。
static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);

/// 模态菜单/ChooseColorW 期间 APP 被借用，重入的关键消息暂存于此，
/// 借用释放后由 with_app 重放（Box 指针所有权随队列转移，只回收一次）。
struct PendingMsg {
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    /// WM_DPICHANGED 的建议矩形（系统指针仅消息期间有效，必须拷贝）。
    dpi_rect: Option<RECT>,
}
thread_local! {
    static PENDING: RefCell<VecDeque<PendingMsg>> = const { RefCell::new(VecDeque::new()) };
    static DRAINING: RefCell<bool> = const { RefCell::new(false) };
}

fn app_busy() -> bool {
    APP.with(|cell| cell.try_borrow_mut().is_err())
}

fn is_critical_msg(msg: u32) -> bool {
    matches!(
        msg,
        WM_APP_HARDWARE
            | WM_APP_WEATHER
            | WM_APP_PLUG
            | WM_WTSSESSION_CHANGE
            | WM_CLOSE
            | WM_DPICHANGED
            | WM_QUERYENDSESSION
            | WM_ENDSESSION
            | WM_DESTROY
    ) || msg == window::WM_APP_TRAY
        || (msg != 0 && msg == ACTIVATE_MSG.load(Ordering::SeqCst))
        || (msg != 0 && msg == TASKBAR_CREATED_MSG.load(Ordering::SeqCst))
}

/// 队列上限：模态期间轮询消息已同类合并，正常远达不到；超限优先丢
/// 最旧的轮询类消息（回收 Box），保 WM_CLOSE/WM_DESTROY 等关键消息。
const PENDING_CAP: usize = 64;

fn is_coalescible_msg(msg: u32) -> bool {
    matches!(msg, WM_APP_HARDWARE | WM_APP_WEATHER | WM_APP_PLUG)
}

/// 回收一条暂存消息持有的 Box（轮询类消息 lParam 为 Box<AppMsg>）。
fn recycle_pending(pm: PendingMsg) {
    if is_coalescible_msg(pm.msg) && pm.lparam != 0 {
        drop(unsafe { Box::from_raw(pm.lparam as *mut AppMsg) });
    }
}

fn queue_pending(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let dpi_rect = if msg == WM_DPICHANGED && lparam.0 != 0 {
        Some(unsafe { *(lparam.0 as *const RECT) })
    } else {
        None
    };
    let new = PendingMsg {
        hwnd: hwnd_isize(hwnd),
        msg,
        wparam: wparam.0,
        lparam: lparam.0,
        dpi_rect,
    };
    let mut dropped: Vec<PendingMsg> = Vec::new();
    PENDING.with(|q| {
        let mut q = q.borrow_mut();
        // 同类合并：轮询结果只留最新，旧 Box 回收（模态久开不积压过期帧）。
        if is_coalescible_msg(msg) {
            let mut i = 0;
            while i < q.len() {
                if q[i].msg == msg {
                    dropped.push(q.remove(i).unwrap());
                } else {
                    i += 1;
                }
            }
        }
        if q.len() >= PENDING_CAP {
            // 超限：先丢最旧的轮询类；没有可丢的且新消息本身是轮询类
            // 则丢新消息；否则丢最旧一条（极端情况保新不保旧）。
            if let Some(pos) = q.iter().position(|pm| is_coalescible_msg(pm.msg)) {
                dropped.push(q.remove(pos).unwrap());
            } else if is_coalescible_msg(msg) {
                dropped.push(new);
                return;
            } else if let Some(old) = q.pop_front() {
                dropped.push(old);
            }
        }
        q.push_back(new);
    });
    for pm in dropped {
        recycle_pending(pm);
    }
}

/// 重放暂存消息（借用已释放时调用；DRAINING 防递归，逐条弹出保证 Box 只回收一次）。
fn drain_pending() {
    // 🔴 APP 仍被借用（模态菜单/ChooseColorW 期间）绝不能重放：
    // handle_message 会把关键消息重新入队，drain 循环弹出同一条再入队，
    // 无限自旋冻死界面（实机：托盘菜单点退出即卡死，菜单不返回）。
    // with_app 在借用失败时也会走到这里，所以必须先查 app_busy。
    if app_busy() {
        return;
    }
    // RAII 复位 DRAINING：重放中 panic 也不会把标志卡在 true
    // （否则 pending 队列从此再不重放）。
    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            DRAINING.with(|d| *d.borrow_mut() = false);
        }
    }
    let already = DRAINING.with(|d| {
        let mut d = d.borrow_mut();
        let was = *d;
        *d = true;
        was
    });
    if already {
        return;
    }
    let _guard = DrainGuard;
    // 退出清理已开始：暂存消息只回收 Box、不再重放（避免 shutdown 后
    // 又处理硬件/关闭消息把流程搅乱）。
    let shutting_down = APP.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|app| app.shutting_down))
            .unwrap_or(false)
    });
    if shutting_down {
        let msgs: Vec<PendingMsg> = PENDING.with(|q| q.borrow_mut().drain(..).collect());
        for pm in msgs {
            recycle_pending(pm);
        }
        return;
    }
    loop {
        let next = PENDING.with(|q| q.borrow_mut().pop_front());
        let Some(pm) = next else { break };
        let hwnd = HWND(pm.hwnd as *mut c_void);
        match pm.dpi_rect {
            Some(rc) => {
                handle_message(
                    hwnd,
                    pm.msg,
                    WPARAM(pm.wparam),
                    LPARAM(&rc as *const RECT as isize),
                );
            }
            None => {
                handle_message(hwnd, pm.msg, WPARAM(pm.wparam), LPARAM(pm.lparam));
            }
        }
    }
}

/// 退出时丢弃未重放消息，回收其中 Box 防泄漏。
fn discard_pending() {
    let msgs: Vec<PendingMsg> = PENDING.with(|q| q.borrow_mut().drain(..).collect());
    for pm in msgs {
        recycle_pending(pm);
    }
}

/// 显式停自己的 ETW 会话（见 frames::stop_own_session；
/// 并行对照模式停带后缀的会话，不误停正式版）。
fn stop_own_etw_session() {
    crate::frames::stop_own_session(crate::collector::parallel_enabled());
}

fn log_line(msg: &str) {
    // 规范：不写磁盘。只在报错时往 exe 同目录 hwdash-error.log 写一行
    // （并行对照模式为 hwdash-error-parallel.log，与正式版隔离）。
    use std::io::Write;
    let path = config::error_log_path();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[{}] {msg}", crate::contract::now_ms());
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        log_line(&format!("panic: {info}"));
    }));
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn hwnd_isize(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

fn dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut rc) };
    rc
}

/// 持久化用矩形：最小化/最大化时 rcNormalPosition 仍是正常位置，
/// 避免把 -32000 写进配置文件。
fn normal_rect(hwnd: HWND) -> RECT {
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
        wp.rcNormalPosition
    } else {
        window_rect(hwnd)
    }
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
}

fn rect_w(rc: &RECT) -> i32 {
    rc.right - rc.left
}
fn rect_h(rc: &RECT) -> i32 {
    rc.bottom - rc.top
}

/// 读 EDIT 文本：先 GetWindowTextLengthW 按实际长度分配
/// （固定 512 缓冲会截断长文本、回填比对永远不等）。
fn read_edit_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

fn cursor_pos() -> POINT {
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    pt
}

/// lParam 里的客户区坐标（有符号 16 位打包）。
fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    let v = lparam.0 as u32;
    (
        (v & 0xffff) as i16 as i32,
        ((v >> 16) & 0xffff) as i16 as i32,
    )
}

fn invalidate(hwnd: HWND) {
    if !hwnd.is_invalid() {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn set_window_pos(hwnd: HWND, x: i32, y: i32, w: i32, h: i32, flags: SET_WINDOW_POS_FLAGS) {
    let _ = unsafe { SetWindowPos(hwnd, None, x, y, w, h, flags) };
}

/// 把工作集还给系统（隐藏到托盘时）：数字好看且真释放物理页，
/// 恢复显示时按需换回。面板常驻托盘场景收益明确。
fn trim_working_set() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

fn show_and_focus(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        SetFocus(hwnd);
    }
    invalidate(hwnd);
}

/// 逻辑尺寸 -> 物理尺寸（× zoom × DPI scale，四舍五入，至少 1）。
fn logical_to_physical(logical: (f32, f32), zoom: f32, scale: f32) -> (i32, i32) {
    (
        (logical.0 * zoom * scale).round().max(1.0) as i32,
        (logical.1 * zoom * scale).round().max(1.0) as i32,
    )
}

/// 窗口所在显示器（重叠面积最大者）-> (name, offset_x, offset_y)。
fn monitor_name_offset(pos: (i32, i32), size: (i32, i32)) -> (Option<String>, i32, i32) {
    let monitors = window::monitors();
    let mut best: Option<(&window::MonitorInfo, i64)> = None;
    for m in &monitors {
        let (mx, my, mw, mh) = m.rect;
        let ox = (i64::from(pos.0) + i64::from(size.0)).min(i64::from(mx) + i64::from(mw))
            - i64::from(pos.0).max(i64::from(mx));
        let oy = (i64::from(pos.1) + i64::from(size.1)).min(i64::from(my) + i64::from(mh))
            - i64::from(pos.1).max(i64::from(my));
        let area = if ox > 0 && oy > 0 { ox * oy } else { 0 };
        if best.map_or(true, |(_, a)| area > a) {
            best = Some((m, area));
        }
    }
    match best {
        Some((m, area)) if area > 0 => (Some(m.name.clone()), pos.0 - m.rect.0, pos.1 - m.rect.1),
        _ => (None, 0, 0),
    }
}

// ---------------------------------------------------------------------------
// 应用状态结构（窗口线程独占）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinKind {
    Main,
    Card(CardKind),
    Settings,
}

fn kind_from_userdata(v: isize) -> Option<WinKind> {
    match v {
        UD_MAIN => Some(WinKind::Main),
        UD_SETTINGS => Some(WinKind::Settings),
        n if (UD_CARD_BASE..UD_CARD_BASE + CardKind::ALL.len() as isize).contains(&n) => {
            Some(WinKind::Card(CardKind::ALL[(n - UD_CARD_BASE) as usize]))
        }
        _ => None,
    }
}

fn userdata_for(kind: WinKind) -> isize {
    match kind {
        WinKind::Main => UD_MAIN,
        WinKind::Settings => UD_SETTINGS,
        WinKind::Card(c) => {
            UD_CARD_BASE + CardKind::ALL.iter().position(|k| *k == c).unwrap_or(0) as isize
        }
    }
}

struct CardWin {
    kind: CardKind,
    hwnd: HWND,
    renderer: Option<Renderer>,
}

struct EditField {
    field: &'static str,
    hwnd: HWND,
}

struct SettingsWin {
    hwnd: HWND,
    ui: SettingsUi,
    renderer: Option<Renderer>,
    edits: Vec<EditField>,
    font: HFONT,
    /// 程序回填 EDIT 文本时抑制 EN_CHANGE，避免回环。
    suppress_edit: bool,
    /// 鼠标按下中（拖动转发 on_drag）。
    mouse_down: bool,
}

/// 拖动状态：按下先 pending，移动超阈值才 active（点击不受影响）。
struct DragState {
    /// 按下所在窗口种类；分离后切换为 Card(kind)。
    source: WinKind,
    /// 主窗内命中的卡片（分离候选）；卡片窗拖动时为自身。
    card: Option<CardKind>,
    start_screen: POINT,
    /// 按下时窗口矩形（Esc 取消恢复用）。
    orig_rect: RECT,
    /// 光标相对窗口左上角的偏移（active 后按此定位）。
    grab_dx: i32,
    grab_dy: i32,
    active: bool,
    /// 本次拖动中刚从主窗分离（Esc 时直接收回主面板）。
    detached_in_drag: bool,
    /// 按下时缓存的显示器列表（拖动中吸附用，避免每帧枚举显示器）。
    monitors: Vec<window::MonitorInfo>,
}

struct App {
    state: AppState,
    widget_states: WidgetStates,
    main_hwnd: HWND,
    main_renderer: Option<Renderer>,
    cards: Vec<CardWin>,
    settings_win: Option<SettingsWin>,
    poll: Arc<PollControl>,
    poll_thread: Option<std::thread::JoinHandle<()>>,
    tray: Option<Tray>,
    drag: Option<DragState>,
    /// 会话锁屏中（WM_WTSSESSION_CHANGE）。
    locked: bool,
    /// 退出清理防重入（主窗 WM_DESTROY 与菜单/托盘退出共用路径）。
    shutting_down: bool,
    /// WM_ENDSESSION 快速清理已跑过（独立于 shutting_down：之后真正的
    /// shutdown 仍须走完销毁窗口 + PostQuit，不能被防重入挡掉）。
    end_session_done: bool,
    /// 滚轮 delta 累积余数（精密触控板小步 delta 按 120 折算一步）。
    wheel_remainder: i32,
    /// paint 失败日志限频：(错误键, 上次记录时刻)，同类 10 秒一条。
    last_paint_fail: Option<(String, Instant)>,
    quit_posted: bool,
    /// 主窗已完成首次显示（定时器兜底只补这一次，不与用户隐藏打架）。
    main_shown_once: bool,
    /// 已有实例激活请求在主窗就绪前到达：就绪后补显示。
    pending_activate: bool,
    // 节流保存脏标记。
    main_state_dirty: bool,
    widget_state_dirty: bool,
    settings_dirty: bool,
    last_save: Instant,
    /// 上次成功落盘的 Settings（三方合并 base；启动时为磁盘读入值）。
    last_saved_settings: Settings,
    /// 网卡自动选择只做一次（用户之后手动选自动不再覆盖）。
    nic_auto_done: bool,
}

impl App {
    fn card_hwnd(&self, kind: CardKind) -> Option<HWND> {
        self.cards.iter().find(|c| c.kind == kind).map(|c| c.hwnd)
    }

    fn main_zoom(&self) -> f32 {
        self.state.effective_settings().zoom_clamped()
    }

    fn card_zoom(&self, kind: CardKind) -> f32 {
        self.widget_states
            .get(kind.id())
            .map(|s| {
                if s.zoom.is_finite() {
                    s.zoom.clamp(0.5, 2.0) as f32
                } else {
                    1.0
                }
            })
            .unwrap_or(1.0)
    }

    /// 逻辑画布尺寸 = 客户区物理尺寸 / (dpi_scale × zoom)。
    fn canvas_size(&self, hwnd: HWND, zoom: f32) -> (f32, f32) {
        let (w, h) = client_size(hwnd);
        let denom = (dpi_scale(hwnd) * zoom).max(0.01);
        (w as f32 / denom, h as f32 / denom)
    }

    fn invalidate_monitors(&self) {
        invalidate(self.main_hwnd);
        for c in &self.cards {
            invalidate(c.hwnd);
        }
    }
}

// ---------------------------------------------------------------------------
// 入口：单实例 -> 启动 -> 消息循环 -> 清理（互斥体最后释放）
// ---------------------------------------------------------------------------

pub fn run() -> i32 {
    install_panic_hook();

    // 1. 单实例判定（建窗/读配置/启动采集轮询之前）。
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name()) };
    if mutex.is_invalid() {
        log_line("CreateMutexW failed");
        return 1;
    }
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already {
        // 同会话：通知已有实例显示主窗后退出；找不到窗口（其他会话/UIPI
        // 拦截/已有实例尚在初始化且窗口未建）直接退出。
        // TODO(实机): 已有实例初始化中窗口尚不存在时激活会丢失，靠其自身
        // 首次显示兜底；普通权限第二实例给提权实例发消息可能被 UIPI 拦截。
        let activate = unsafe { RegisterWindowMessageW(activate_msg_name()) };
        if activate != 0 {
            if let Ok(hwnd) = unsafe { FindWindowW(main_class(), PCWSTR::null()) } {
                if !hwnd.is_invalid() {
                    let _ = unsafe { PostMessageW(Some(hwnd), activate, WPARAM(0), LPARAM(0)) };
                }
            }
        }
        let _ = unsafe { CloseHandle(mutex) };
        return 0;
    }

    // 2. 注册消息 + 窗口类，构建 App 并启动。
    ACTIVATE_MSG.store(
        unsafe { RegisterWindowMessageW(activate_msg_name()) },
        Ordering::SeqCst,
    );
    TASKBAR_CREATED_MSG.store(
        unsafe { RegisterWindowMessageW(TASKBAR_CREATED_MSG_NAME) },
        Ordering::SeqCst,
    );
    if !register_classes() {
        log_line("RegisterClassExW failed");
        let _ = unsafe { CloseHandle(mutex) };
        return 1;
    }

    let exit_code = match startup() {
        Ok(()) => message_loop(),
        Err(e) => {
            log_line(&format!("startup failed: {e}"));
            1
        }
    };

    // 3. 清理：shutdown() 幂等（退出路径已跑过则直接返回），随后释放互斥体。
    APP.with(|cell| {
        if let Some(app) = cell.borrow_mut().as_mut() {
            app.shutdown();
        }
        *cell.borrow_mut() = None;
    });
    discard_pending();
    let _ = unsafe { CloseHandle(mutex) };
    exit_code
}

fn register_classes() -> bool {
    let hinstance = match unsafe { GetModuleHandleW(PCWSTR::null()) } {
        Ok(h) => HINSTANCE(h.0),
        Err(_) => return false,
    };
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    // 嵌入的 app.ico 资源（id 1，见 native/app.rc）；缺失时为空图标。
    let icon = unsafe { LoadIconW(Some(hinstance), PCWSTR(1 as *const u16)) }.unwrap_or_default();
    for class in [main_class(), card_class(), settings_class()] {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: Default::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class,
            hIconSm: icon,
        };
        if unsafe { RegisterClassExW(&wc) } == 0 {
            return false;
        }
    }
    true
}

fn message_loop() -> i32 {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == 0 {
            return msg.wParam.0 as i32;
        }
        if ret.0 == -1 {
            log_line("GetMessageW failed");
            return 1;
        }
        unsafe {
            // 设置窗走对话框键盘处理：Tab 在 EDIT 间切换、Esc -> IDCANCEL。
            let settings = SETTINGS_HWND.load(Ordering::SeqCst);
            if settings != 0 && IsDialogMessageW(HWND(settings as *mut c_void), &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 启动流程：读配置 -> 主窗（隐藏建窗、首帧后显示）-> 采集轮询 ->
/// 恢复独立卡片 -> 托盘 -> 定时器 -> 锁屏监听。
fn startup() -> Result<(), String> {
    let settings = config::read_settings();
    crate::collector::set_kernel_sensors(settings.kernel_sensors);
    let last_saved_settings = settings.clone();
    let widget_states = config::read_widget_states();
    let mut state = AppState::new(settings);
    state.detached = widget_states
        .keys()
        .filter(|id| CardKind::from_id(id).is_some())
        .cloned()
        .collect();

    let mut app = Box::new(App {
        state,
        widget_states,
        main_hwnd: HWND::default(),
        main_renderer: None,
        cards: Vec::new(),
        settings_win: None,
        poll: Arc::new(PollControl::new()),
        poll_thread: None,
        tray: None,
        drag: None,
        locked: session_locked_at_startup(),
        shutting_down: false,
        end_session_done: false,
        wheel_remainder: 0,
        last_paint_fail: None,
        quit_posted: false,
        main_shown_once: false,
        pending_activate: false,
        main_state_dirty: false,
        widget_state_dirty: false,
        settings_dirty: false,
        last_save: Instant::now(),
        last_saved_settings,
        nic_auto_done: false,
    });

    // 主窗口：尺寸按布局基准 × zoom × DPI（DPI 先按目标显示器 scale 估，
    // 建窗后以 GetDpiForWindow 为准校正一次）。
    let monitors = window::monitors();
    let zoom = app.main_zoom();
    let horizontal = app.state.settings.is_horizontal();
    let base = if horizontal {
        MAIN_BASE_HORIZONTAL
    } else {
        MAIN_BASE_VERTICAL
    };
    let scale_guess = monitors.first().map(|m| m.scale).unwrap_or(1.0);
    let saved_window = config::read_window_state();
    // 尺寸恢复：存档有物理宽高则用它（clamp 到合理范围与工作区），
    // 旧存档无尺寸（0）回布局基准 × zoom × DPI。
    let saved_size = saved_window.as_ref().and_then(|ws| {
        if ws.width > 0 && ws.height > 0 {
            let max_w = monitors.iter().map(|m| m.work.2).max().unwrap_or(4000);
            let max_h = monitors.iter().map(|m| m.work.3).max().unwrap_or(4000);
            Some((
                (ws.width as i32).clamp(50, max_w.max(50)),
                (ws.height as i32).clamp(50, max_h.max(50)),
            ))
        } else {
            None
        }
    });
    let size = saved_size.unwrap_or_else(|| logical_to_physical(base, zoom, scale_guess));
    let pos = saved_window
        .as_ref()
        .and_then(|ws| window::resolve_main_position(ws, &monitors))
        .unwrap_or_else(|| {
            monitors
                .first()
                .map(|m| (m.work.0 + 32, m.work.1 + 32))
                .unwrap_or((32, 32))
        });
    let pos = window::clamp_to_work(pos, size, &monitors);

    let main_hwnd = create_window(
        main_class(),
        crate::collector::app_display_name(),
        WS_POPUP | WS_THICKFRAME | WS_SYSMENU,
        WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        pos,
        size,
        None,
        WinKind::Main,
    )?;
    app.main_hwnd = main_hwnd;
    // 按实际 DPI 校正尺寸（跨屏恢复时 scale_guess 可能不准）；
    // 存档物理尺寸已是实测值，不再按 DPI 重算覆盖用户尺寸。
    let actual = if saved_size.is_some() {
        size
    } else {
        logical_to_physical(base, zoom, dpi_scale(main_hwnd))
    };
    if actual != size {
        set_window_pos(
            main_hwnd,
            pos.0,
            pos.1,
            actual.0,
            actual.1,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    app.record_main_state();

    // 先放进全局：后续建卡片窗/托盘回调、PostMessage 都要能找到 App。
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    with_app(|app| {
        // 首帧绘制后显示主窗（不抢焦点：SW_SHOWNOACTIVATE 语义用 ShowWindow
        // + 不 SetForegroundWindow 近似；TODO(实机) 核对焦点行为）。
        app.paint_window(WinKind::Main, app.main_hwnd, None);
        unsafe {
            let _ = ShowWindow(app.main_hwnd, SW_SHOWNOACTIVATE);
        }
        app.main_shown_once = true;
        if app.pending_activate {
            app.pending_activate = false;
            show_and_focus(app.main_hwnd);
        }

        // 采集轮询（Rust 采集器为默认唯一数据源；天气目标随设置）。
        let poll = Arc::clone(&app.poll);
        app.poll_thread = spawn_poller(hwnd_isize(app.main_hwnd), poll);
        app.sync_weather_target();

        // 恢复独立卡片窗口：失败的移出 detached 回主面板（不能让卡片
        // 既不在主面板又没有独立窗口）；持久化记录保留，下次启动再试，
        // 手动分离时也会复用其位置/尺寸。
        let detached: Vec<CardKind> = app
            .state
            .detached
            .iter()
            .filter_map(|id| CardKind::from_id(id))
            .collect();
        for kind in detached {
            if let Err(e) = app.open_card_window(kind, None) {
                log_line(&format!("restore card {} failed: {e}", kind.id()));
                app.state.detached.retain(|id| id != kind.id());
                invalidate(app.main_hwnd);
            }
        }
        app.sync_attached_cards(false);

        // 托盘 + 定时器 + 锁屏监听。
        match Tray::new(
            hwnd_isize(app.main_hwnd),
            crate::collector::app_display_name(),
        ) {
            Ok(tray) => app.tray = Some(tray),
            Err(e) => log_line(&format!("tray init failed: {e}")),
        }
        unsafe {
            if SetTimer(Some(app.main_hwnd), TIMER_ID, TIMER_INTERVAL_MS, None) == 0 {
                log_line(&format!("SetTimer failed: {:?}", GetLastError()));
            }
            if WTSRegisterSessionNotification(app.main_hwnd, NOTIFY_FOR_THIS_SESSION) == 0 {
                log_line(&format!(
                    "WTSRegisterSessionNotification failed: {:?}",
                    GetLastError()
                ));
            }
        }
        app.recompute_pause();
    });
    Ok(())
}

/// 在 APP 全局上执行闭包（窗口线程内）。重入（消息处理中同步触发的
/// WM_DESTROY/WM_SIZE 等）时 try_borrow 失败则跳过并记日志，避免 panic；
/// 调用方须保证关键路径不依赖重入执行（见文件头 TODO 说明）。
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    let result = APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(|app| f(app)),
        Err(_) => None,
    });
    // 借用已释放：重放模态期间暂存的关键消息（天气/HDD/锁屏/
    // 托盘重注册/关闭/DPI/激活不丢失）。
    drain_pending();
    result
}

fn create_window(
    class: PCWSTR,
    title: &str,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    pos: (i32, i32),
    size: (i32, i32),
    parent: Option<HWND>,
    kind: WinKind,
) -> Result<HWND, String> {
    let hinstance = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map(|h| HINSTANCE(h.0))
        .map_err(|e| e.to_string())?;
    let title_w = wide(title);
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class,
            PCWSTR(title_w.as_ptr()),
            style,
            pos.0,
            pos.1,
            size.0,
            size.1,
            parent,
            None,
            Some(hinstance),
            // 种类标识经 lpParam 传入，WM_NCCREATE 里写 GWLP_USERDATA，
            // 使首个 WM_NCCALCSIZE 时 userdata 已就绪（EDIT 忽略此参数）。
            Some(userdata_for(kind) as *const c_void),
        )
    }
    .map_err(|e| e.to_string())?;
    Ok(hwnd)
}

// ---------------------------------------------------------------------------
// 绘制（设备丢失重建一次）
// ---------------------------------------------------------------------------

impl App {
    fn paint_window(&mut self, kind: WinKind, hwnd: HWND, paint_dc: Option<isize>) {
        // 最多两遍：首遍 DeviceLost 时丢弃 Renderer 重建再画一次。
        for attempt in 0..2 {
            match self.paint_once(kind, hwnd, paint_dc) {
                Ok(()) => return,
                Err(RenderError::DeviceLost) if attempt == 0 => {
                    self.drop_renderer(kind);
                }
                Err(e) => {
                    // 限频：同类失败 10 秒只记一条（设备丢失重建失败时
                    // 每帧刷日志会把 log 文件打爆）。
                    let key = format!("{kind:?}:{e}");
                    let now = Instant::now();
                    let due = self.last_paint_fail.as_ref().map_or(true, |(k, at)| {
                        *k != key || now.duration_since(*at).as_secs() >= 10
                    });
                    if due {
                        log_line(&format!("paint {kind:?} failed: {e}"));
                        self.last_paint_fail = Some((key, now));
                    }
                    return;
                }
            }
        }
    }

    fn drop_renderer(&mut self, kind: WinKind) {
        match kind {
            WinKind::Main => self.main_renderer = None,
            WinKind::Card(c) => {
                if let Some(card) = self.cards.iter_mut().find(|x| x.kind == c) {
                    card.renderer = None;
                }
            }
            WinKind::Settings => {
                if let Some(sw) = self.settings_win.as_mut() {
                    sw.renderer = None;
                }
            }
        }
    }

    fn paint_once(
        &mut self,
        kind: WinKind,
        hwnd: HWND,
        paint_dc: Option<isize>,
    ) -> Result<(), RenderError> {
        let (cw, ch) = client_size(hwnd);
        if cw <= 0 || ch <= 0 {
            return Ok(());
        }
        let scale = dpi_scale(hwnd);
        match kind {
            WinKind::Main => {
                let zoom = self.main_zoom();
                let mut renderer = match self.main_renderer.take() {
                    Some(r) => r,
                    None => Renderer::new_layered(hwnd_isize(hwnd)).map_err(RenderError::Other)?,
                };
                renderer.resize(cw as u32, ch as u32);
                renderer.set_scale(scale * zoom);
                let canvas = self.canvas_size(hwnd, zoom);
                renderer.begin(Color::rgba(0.0, 0.0, 0.0, 0.0));
                cards::draw_main(&mut renderer, &self.state, canvas);
                let result = renderer.end();
                // 每 7200 帧（2Hz 约 1 小时）销毁主渲染器并重建
                // D2D/DWrite 工厂：字形/表面缓存只涨不缩，清缓存
                // 压不住重建下限（实机 26 小时私有涨约 17MB）。
                // 下一帧按需重建，代价是一帧重建开销。分离卡/
                // 设置窗渲染器若存活会保活旧工厂，关闭后释放。
                // 工厂重建只在无其他渲染器存活时做：分离卡/设置
                // 窗的布局可能引用嵌入字体集合，提前注销 loader
                // 有 use-after-free 风险；有存活者就顺延到下个周期。
                let others_alive = self.cards.iter().any(|c| c.renderer.is_some())
                    || self
                        .settings_win
                        .as_ref()
                        .is_some_and(|sw| sw.renderer.is_some());
                if renderer.paints() >= 7200 && !others_alive {
                    drop(renderer);
                    reset_factories();
                } else {
                    self.main_renderer = Some(renderer);
                }
                result
            }
            WinKind::Card(card_kind) => {
                let zoom = self.card_zoom(card_kind);
                let idx = match self.cards.iter().position(|c| c.kind == card_kind) {
                    Some(i) => i,
                    None => return Ok(()),
                };
                let mut renderer = match self.cards[idx].renderer.take() {
                    Some(r) => r,
                    None => Renderer::new_layered(hwnd_isize(hwnd)).map_err(RenderError::Other)?,
                };
                renderer.resize(cw as u32, ch as u32);
                renderer.set_scale(scale * zoom);
                let canvas = self.canvas_size(hwnd, zoom);
                renderer.begin(Color::rgba(0.0, 0.0, 0.0, 0.0));
                cards::draw_card(
                    &mut renderer,
                    &self.state,
                    card_kind,
                    RectF::new(0.0, 0.0, canvas.0, canvas.1),
                );
                let result = renderer.end();
                if let Some(card) = self.cards.iter_mut().find(|c| c.kind == card_kind) {
                    card.renderer = Some(renderer);
                }
                result
            }
            WinKind::Settings => {
                let Some(sw) = self.settings_win.as_mut() else {
                    return Ok(());
                };
                let mut renderer = match sw.renderer.take() {
                    Some(r) => r,
                    None => Renderer::new_opaque(hwnd_isize(hwnd)).map_err(RenderError::Other)?,
                };
                renderer.resize(cw as u32, ch as u32);
                renderer.set_scale(scale);
                let canvas = (cw as f32 / scale, ch as f32 / scale);
                let theme = cards::theme_for(self.state.effective_settings());
                renderer.begin(theme.bg);
                if let Some(sw) = self.settings_win.as_mut() {
                    sw.ui
                        .draw(&mut renderer, RectF::new(0.0, 0.0, canvas.0, canvas.1));
                }
                let result = renderer.end();
                // 普通窗口呈现：把内存 DC 贴到 WM_PAINT 的窗口 DC。
                if result.is_ok() {
                    if let Some(hdc) = paint_dc {
                        renderer.present_paint(hdc);
                    }
                }
                if let Some(sw) = self.settings_win.as_mut() {
                    sw.renderer = Some(renderer);
                }
                result
            }
        }
    }

    // -----------------------------------------------------------------------
    // 独立卡片窗口
    // -----------------------------------------------------------------------

    /// 打开（或聚焦已存在的）独立卡片窗口。at 为分离拖动给出的物理矩形，
    /// None 时按持久化记录恢复。调用方负责维护 detached 列表与落盘。
    fn open_card_window(&mut self, kind: CardKind, at: Option<RECT>) -> Result<HWND, String> {
        if let Some(hwnd) = self.card_hwnd(kind) {
            show_and_focus(hwnd);
            return Ok(hwnd);
        }
        let monitors = window::monitors();
        let saved = self.widget_states.get(kind.id()).cloned();
        let (pos, size) = if let Some(rc) = at {
            ((rc.left, rc.top), (rect_w(&rc), rect_h(&rc)))
        } else if let Some(ws) = &saved {
            let pos = window::resolve_widget_position(ws, &monitors).unwrap_or((32, 32));
            let size = (
                ws.width.clamp(50, 4000) as i32,
                ws.height.clamp(50, 4000) as i32,
            );
            (pos, size)
        } else {
            // 默认：主窗左上角 +36,+36，尺寸 360×220 逻辑 × zoom × DPI。
            let main_rc = window_rect(self.main_hwnd);
            let zoom = self.card_zoom(kind);
            let scale = if self.main_hwnd.is_invalid() {
                1.0
            } else {
                dpi_scale(self.main_hwnd)
            };
            (
                (main_rc.left + 36, main_rc.top + 36),
                logical_to_physical(CARD_DEFAULT_LOGICAL, zoom, scale),
            )
        };
        let pos = window::clamp_to_work(pos, size, &monitors);
        let title = format!(
            "{} · {}",
            crate::collector::app_display_name(),
            kind.default_title()
        );
        let hwnd = create_window(
            card_class(),
            &title,
            WS_POPUP | WS_THICKFRAME | WS_SYSMENU,
            WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            pos,
            size,
            None,
            WinKind::Card(kind),
        )?;
        // 贴附中的卡片设 owner=主窗（恒在主窗之上、随主窗显隐）。
        if saved.as_ref().map_or(false, |ws| ws.attached_to_main) && !self.main_hwnd.is_invalid() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, hwnd_isize(self.main_hwnd));
            }
        }
        self.cards.push(CardWin {
            kind,
            hwnd,
            renderer: None,
        });
        self.record_card_state(kind);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        invalidate(hwnd);
        self.recompute_pause();
        Ok(hwnd)
    }

    /// 关闭独立卡片窗口。delete_record=true 时删除持久化记录、卡片回主面板；
    /// 退出流程中关闭传 false 保留记录（docs/contracts.md）。
    fn close_card_window(&mut self, kind: CardKind, delete_record: bool) {
        if let Some(idx) = self.cards.iter().position(|c| c.kind == kind) {
            let card = self.cards.remove(idx);
            if !card.hwnd.is_invalid() && unsafe { IsWindow(Some(card.hwnd)) }.as_bool() {
                let _ = unsafe { DestroyWindow(card.hwnd) };
            }
        }
        if delete_record {
            self.widget_states.remove(kind.id());
            self.state.detached.retain(|id| id != kind.id());
            self.widget_state_dirty = true;
            self.flush_saves(true);
            invalidate(self.main_hwnd);
        }
        self.recompute_pause();
    }

    /// 分离：把主窗内卡片变成独立窗口（在光标处建窗），返回卡片窗句柄。
    fn detach_card(&mut self, kind: CardKind, card_rect_logical: RectF) -> Option<HWND> {
        let was_detached = self.state.is_detached(kind);
        if !was_detached {
            self.state.detached.push(kind.id().to_string());
        }
        // 卡片在主窗内的物理矩形 -> 独立窗口初始矩形（保持视觉位置/尺寸）。
        let main_rc = window_rect(self.main_hwnd);
        let scale = dpi_scale(self.main_hwnd) * self.main_zoom();
        // zoom 继承主窗当前 zoom 并钳到卡片范围；按钳制后 zoom 反算窗口
        // 尺寸，保持画布逻辑尺寸不变（主窗 zoom 超出卡片范围时不跳变内容）。
        let zoom = self.main_zoom().clamp(0.5, 2.0);
        let size = logical_to_physical(
            (card_rect_logical.w, card_rect_logical.h),
            zoom,
            dpi_scale(self.main_hwnd),
        );
        let left = main_rc.left + (card_rect_logical.x * scale).round() as i32;
        let top = main_rc.top + (card_rect_logical.y * scale).round() as i32;
        let rc = RECT {
            left,
            top,
            right: left + size.0,
            bottom: top + size.1,
        };
        // 建窗失败要恢复原记录（既有 widget 记录不能因一次失败被删）。
        let prev_entry = self.widget_states.get(kind.id()).cloned();
        let entry = self
            .widget_states
            .entry(kind.id().to_string())
            .or_insert_with(|| {
                WidgetState::new(rc.left, rc.top, rect_w(&rc) as u32, rect_h(&rc) as u32)
            });
        entry.zoom = f64::from(zoom);
        entry.clear_attachment();
        match self.open_card_window(kind, Some(rc)) {
            Ok(hwnd) => {
                self.widget_state_dirty = true;
                self.flush_saves(true);
                invalidate(self.main_hwnd);
                Some(hwnd)
            }
            Err(e) => {
                log_line(&format!("detach {} failed: {e}", kind.id()));
                if !was_detached {
                    self.state.detached.retain(|id| id != kind.id());
                }
                match prev_entry {
                    Some(prev) => {
                        self.widget_states.insert(kind.id().to_string(), prev);
                    }
                    None => {
                        self.widget_states.remove(kind.id());
                    }
                }
                None
            }
        }
    }

    // -----------------------------------------------------------------------
    // 贴附同步（主窗移动/缩放时联动 attached 卡片）
    // -----------------------------------------------------------------------

    fn sync_attached_cards(&mut self, resize: bool) {
        if self.main_hwnd.is_invalid() || unsafe { IsIconic(self.main_hwnd) }.as_bool() {
            return; // 最小化时主窗矩形是 -32000，禁止联动/记录
        }
        let main_rc = window_rect(self.main_hwnd);
        let (mw, mh) = (rect_w(&main_rc), rect_h(&main_rc));
        if mw <= 0 || mh <= 0 {
            return;
        }
        let dragging = self.drag.as_ref().filter(|d| d.active).and_then(|d| d.card);
        let kinds: Vec<CardKind> = self.cards.iter().map(|c| c.kind).collect();
        for kind in kinds {
            if dragging == Some(kind) {
                continue;
            }
            let Some(ws) = self.widget_states.get(kind.id()).cloned() else {
                continue;
            };
            if !ws.attached_to_main {
                continue;
            }
            let Some(hwnd) = self.card_hwnd(kind) else {
                continue;
            };
            if unsafe { IsIconic(hwnd) }.as_bool() {
                continue;
            }
            let cur = window_rect(hwnd);
            let (mut w, mut h) = (rect_w(&cur), rect_h(&cur));
            if resize {
                // 贴附后宽度随抽屉（主窗内容宽 = 主窗宽 - 两侧 PAD），
                // 不保留分离时的缩放宽度（实机反馈）。
                let pad_px = (16.0 * dpi_scale(self.main_hwnd) * self.main_zoom()).round() as i32;
                w = (mw - pad_px).max(50);
                if let Some(natural) = cards::card_natural_height(kind) {
                    h = (natural * dpi_scale(self.main_hwnd) * self.main_zoom()).round() as i32;
                } else if let Some(r) = ws.attached_height_ratio.filter(|r| *r > 0.0) {
                    h = ((mh as f64 * r).round() as i32).max(50);
                }
            }
            // x 在主窗内水平居中（旧版卡片区居中；原生版无卡片区上报，
            // 以主窗全宽居中近似，TODO(实机) 与旧版并排核对）。
            let x = main_rc.left + (mw - w) / 2;
            let offset_y = ws
                .attached_offset_y_ratio
                .filter(|r| r.is_finite())
                .map(|r| (mh as f64 * r).round() as i32)
                .unwrap_or(ws.attached_offset_y);
            let y = main_rc.top + offset_y;
            set_window_pos(hwnd, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            self.record_card_state(kind);
        }
    }

    /// 卡片拖放结束判定贴附：与主窗重叠面积过半或中心落入主窗 -> 贴附；
    /// 否则解除贴附。返回是否贴附。
    fn settle_card_attachment(&mut self, kind: CardKind) -> bool {
        let (Some(hwnd), false) = (self.card_hwnd(kind), self.main_hwnd.is_invalid()) else {
            return false;
        };
        let card_rc = window_rect(hwnd);
        let main_rc = window_rect(self.main_hwnd);
        let main_visible = unsafe { IsWindowVisible(self.main_hwnd) }.as_bool()
            && !unsafe { IsIconic(self.main_hwnd) }.as_bool();
        let overlap_w = card_rc.right.min(main_rc.right) - card_rc.left.max(main_rc.left);
        let overlap_h = card_rc.bottom.min(main_rc.bottom) - card_rc.top.max(main_rc.top);
        let overlap = if overlap_w > 0 && overlap_h > 0 {
            i64::from(overlap_w) * i64::from(overlap_h)
        } else {
            0
        };
        let card_area = i64::from(rect_w(&card_rc).max(1)) * i64::from(rect_h(&card_rc).max(1));
        let center = (
            (card_rc.left + card_rc.right) / 2,
            (card_rc.top + card_rc.bottom) / 2,
        );
        let center_inside = center.0 >= main_rc.left
            && center.0 < main_rc.right
            && center.1 >= main_rc.top
            && center.1 < main_rc.bottom;
        let attach = main_visible && (overlap * 2 > card_area || center_inside);

        let entry = self
            .widget_states
            .entry(kind.id().to_string())
            .or_insert_with(|| {
                WidgetState::new(
                    card_rc.left,
                    card_rc.top,
                    rect_w(&card_rc).max(1) as u32,
                    rect_h(&card_rc).max(1) as u32,
                )
            });
        if attach {
            let mh = rect_h(&main_rc).max(1);
            let mw = rect_w(&main_rc).max(1);
            entry.attached_to_main = true;
            entry.attached_offset_y = card_rc.top - main_rc.top;
            entry.attached_offset_y_ratio =
                Some(f64::from(entry.attached_offset_y) / f64::from(mh));
            entry.attached_width_ratio = Some(f64::from(rect_w(&card_rc)) / f64::from(mw));
            entry.attached_height_ratio = Some(f64::from(rect_h(&card_rc)) / f64::from(mh));
            entry.attached_main_height = Some(mh as u32);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, hwnd_isize(self.main_hwnd));
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            self.sync_attached_cards(true);
        } else {
            entry.clear_attachment();
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
        self.record_card_state(kind);
        self.widget_state_dirty = true;
        attach
    }

    // -----------------------------------------------------------------------
    // 状态记录与节流保存
    // -----------------------------------------------------------------------

    fn record_main_state(&mut self) {
        if self.main_hwnd.is_invalid() {
            return;
        }
        // 只记脏，实际写盘走 flush_saves（节流）并以当时窗口实际
        // 位置/尺寸为准；这里不做会被丢弃的显示器枚举计算（拖动每帧调用）。
        self.main_state_dirty = true;
    }

    fn record_card_state(&mut self, kind: CardKind) {
        let Some(hwnd) = self.card_hwnd(kind) else {
            return;
        };
        let rc = normal_rect(hwnd);
        let (name, ox, oy) = monitor_name_offset((rc.left, rc.top), (rect_w(&rc), rect_h(&rc)));
        let entry = self
            .widget_states
            .entry(kind.id().to_string())
            .or_insert_with(|| {
                WidgetState::new(
                    rc.left,
                    rc.top,
                    rect_w(&rc).max(1) as u32,
                    rect_h(&rc).max(1) as u32,
                )
            });
        entry.x = rc.left;
        entry.y = rc.top;
        entry.width = rect_w(&rc).max(1) as u32;
        entry.height = rect_h(&rc).max(1) as u32;
        entry.monitor_name = name;
        entry.offset_x = ox;
        entry.offset_y = oy;
        // 贴附卡片手动缩放/移位后同步重算贴附比例，否则下一次
        // sync_attached_cards 会按旧比例把手动调整还原掉。
        if entry.attached_to_main
            && !self.main_hwnd.is_invalid()
            && !unsafe { IsIconic(self.main_hwnd) }.as_bool()
        {
            let main_rc = normal_rect(self.main_hwnd);
            let (mw, mh) = (rect_w(&main_rc).max(1), rect_h(&main_rc).max(1));
            entry.attached_offset_y = rc.top - main_rc.top;
            entry.attached_offset_y_ratio =
                Some(f64::from(entry.attached_offset_y) / f64::from(mh));
            entry.attached_width_ratio = Some(f64::from(rect_w(&rc)) / f64::from(mw));
            entry.attached_height_ratio = Some(f64::from(rect_h(&rc)) / f64::from(mh));
            entry.attached_main_height = Some(mh as u32);
        }
        self.widget_state_dirty = true;
    }

    fn flush_saves(&mut self, force: bool) {
        if !force && self.last_save.elapsed() < SAVE_THROTTLE {
            return;
        }
        if self.main_state_dirty && !self.main_hwnd.is_invalid() {
            let rc = normal_rect(self.main_hwnd);
            let (name, ox, oy) = monitor_name_offset((rc.left, rc.top), (rect_w(&rc), rect_h(&rc)));
            let ws = WindowState {
                x: rc.left,
                y: rc.top,
                width: rect_w(&rc).max(1) as u32,
                height: rect_h(&rc).max(1) as u32,
                monitor_name: name,
                offset_x: ox,
                offset_y: oy,
            };
            match config::write_window_state(&ws) {
                Ok(()) => self.main_state_dirty = false,
                Err(e) => log_line(&format!("write window-state failed: {e}")),
            }
        }
        if self.widget_state_dirty {
            match config::write_widget_states(&self.widget_states) {
                Ok(()) => self.widget_state_dirty = false,
                Err(e) => log_line(&format!("write widget states failed: {e}")),
            }
        }
        if self.settings_dirty {
            // 滚轮 zoom 等即时改动：base 必须是上次落盘值，用自身作 base
            // 会让三方合并判定无变更并回滚（zoom 落不了盘）。
            let cur = self.state.settings.clone();
            let base = self.last_saved_settings.clone();
            match config::write_settings(&cur, &base) {
                Ok(merged) => {
                    self.last_saved_settings = merged.clone();
                    self.state.settings = merged;
                    self.settings_dirty = false;
                }
                Err(e) => log_line(&format!("write settings failed: {e}")),
            }
        }
        self.last_save = Instant::now();
    }

    // -----------------------------------------------------------------------
    // 暂停逻辑 / 天气目标 / 退出
    // -----------------------------------------------------------------------

    /// 锁屏或全部监控窗口隐藏/最小化 -> 暂停轮询；任一可见且未锁 -> 恢复。
    fn recompute_pause(&mut self) {
        let visible = |hwnd: HWND| {
            !hwnd.is_invalid()
                && unsafe { IsWindowVisible(hwnd) }.as_bool()
                && !unsafe { IsIconic(hwnd) }.as_bool()
        };
        let main_visible = visible(self.main_hwnd);
        // 贴附卡片随主窗显隐：主窗隐藏/最小化时不算可见（owner 窗口的
        // IsWindowVisible 不可靠，显式判定）。
        let any_visible = main_visible
            || self.cards.iter().any(|c| {
                visible(c.hwnd)
                    && (main_visible
                        || !self
                            .widget_states
                            .get(c.kind.id())
                            .map_or(false, |ws| ws.attached_to_main))
            });
        self.poll.set_paused(self.locked || !any_visible);
    }

    fn sync_weather_target(&mut self) {
        let s = &self.state.settings;
        self.poll
            .set_weather_target(&s.weather_province, &s.weather_city);
    }

    /// 弱限位：标题区与任一工作区交叠不足（宽<80 或高<40）时拉回工作区，
    /// 保证窗口至少能被抓回；正常贴边/部分探出不干预。
    fn ensure_partially_visible(&mut self, hwnd: HWND) {
        if hwnd.is_invalid() || unsafe { IsIconic(hwnd) }.as_bool() {
            return;
        }
        let rc = window_rect(hwnd);
        let (w, h) = (rect_w(&rc), rect_h(&rc));
        let monitors = window::monitors();
        let enough = monitors.iter().any(|m| {
            let (mx, my, mw, mh) = m.work;
            let ow = rc.right.min(mx + mw) - rc.left.max(mx);
            let oh = rc.bottom.min(my + mh) - rc.top.max(my);
            ow >= 80.min(w) && oh >= 40.min(h) && rc.top < my + mh && rc.top + 40 > my
        });
        if !enough && !monitors.is_empty() {
            let pos = window::clamp_to_work((rc.left, rc.top), (w, h), &monitors);
            set_window_pos(
                hwnd,
                pos.0,
                pos.1,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
            );
        }
    }

    /// 显示主窗（托盘/激活/菜单共用）：完全屏外先拉回。
    fn show_main(&mut self) {
        // 先恢复最小化/显示，再弱限位（最小化时矩形是 -32000，
        // ensure_partially_visible 会直接跳过、拉不回屏外窗口）。
        show_and_focus(self.main_hwnd);
        // 贴附卡片显式跟随（运行时改 owner 后 owned 显隐跟随不可靠，
        // 实机反馈主窗隐藏后贴附卡片仍在、看着像没法隐藏）。
        for card in &self.cards {
            let attached = self
                .widget_states
                .get(card.kind.id())
                .map_or(false, |ws| ws.attached_to_main);
            if attached {
                unsafe {
                    let _ = ShowWindow(card.hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
        self.sync_attached_cards(true);
        self.ensure_partially_visible(self.main_hwnd);
        self.recompute_pause();
    }

    fn hide_main(&mut self) {
        trim_working_set();
        unsafe {
            let _ = ShowWindow(self.main_hwnd, SW_HIDE);
            for card in &self.cards {
                let attached = self
                    .widget_states
                    .get(card.kind.id())
                    .map_or(false, |ws| ws.attached_to_main);
                if attached {
                    let _ = ShowWindow(card.hwnd, SW_HIDE);
                }
            }
        }
        self.recompute_pause();
    }

    /// WM_ENDSESSION 快速清理：落盘 + 停轮询 + 停 ETW 会话（不销毁窗口）。
    fn end_session(&mut self) {
        if self.shutting_down || self.end_session_done {
            return;
        }
        // 独立标志：不占 shutting_down，之后 shutdown() 仍能走完
        // 销毁窗口 + PostQuit（否则进程赖着不退）。
        self.end_session_done = true;
        let kinds: Vec<CardKind> = self.cards.iter().map(|c| c.kind).collect();
        for kind in kinds {
            self.record_card_state(kind);
        }
        self.record_main_state();
        self.flush_saves(true);
        self.poll.stop();
        self.poll.clear_hwnd();
        stop_own_etw_session();
    }

    /// 统一退出路径（主窗关闭/托盘退出/菜单退出/WM_DESTROY 共用，防重入）：
    /// 保存状态 -> 停轮询 -> ETW 清理 -> 托盘移除 -> 销毁窗口 -> PostQuit。
    fn shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        // 先藏窗口、摘托盘再做清理：ETW 清理最坏要几秒，
        // 不能让界面冻在屏幕上装死（实机反馈退出卡死）。
        unsafe {
            let _ = ShowWindow(self.main_hwnd, SW_HIDE);
            for card in &self.cards {
                let _ = ShowWindow(card.hwnd, SW_HIDE);
            }
            if let Some(sw) = &self.settings_win {
                let _ = ShowWindow(sw.hwnd, SW_HIDE);
            }
        }
        if let Some(tray) = self.tray.as_mut() {
            tray.remove();
        }
        self.tray = None;

        if !self.end_session_done {
            // 保存最终状态（记录全部卡片与主窗后强制落盘）。
            let kinds: Vec<CardKind> = self.cards.iter().map(|c| c.kind).collect();
            for kind in kinds {
                self.record_card_state(kind);
            }
            self.record_main_state();
            self.flush_saves(true);

            self.poll.stop();
            if let Some(handle) = self.poll_thread.take() {
                // 轮询线程最坏卡在一轮采集里；不无限等，detach 由进程退出回收。
                drop(handle);
            }
        }

        // 显式停自己的 ETW 会话（正式版/并行对照各停自己的名字）：
        // 轮询线程 detach 时 FrameSource Drop 未必来得及跑。
        stop_own_etw_session();

        if !self.main_hwnd.is_invalid() {
            unsafe {
                WTSUnRegisterSessionNotification(self.main_hwnd);
                let _ = KillTimer(Some(self.main_hwnd), TIMER_ID);
            }
        }
        // 销毁主窗前断开轮询回传，避免向已销毁窗口 PostMessage。
        self.poll.clear_hwnd();
        // 销毁窗口（卡片记录保留：直接 DestroyWindow 不走 close_card_window）。
        if let Some(sw) = self.settings_win.take() {
            destroy_settings_win(sw);
        }
        for card in self.cards.drain(..) {
            if !card.hwnd.is_invalid() && unsafe { IsWindow(Some(card.hwnd)) }.as_bool() {
                let _ = unsafe { DestroyWindow(card.hwnd) };
            }
        }
        if !self.main_hwnd.is_invalid() && unsafe { IsWindow(Some(self.main_hwnd)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.main_hwnd) };
        }
        if !self.quit_posted {
            self.quit_posted = true;
            unsafe { PostQuitMessage(0) };
        }
    }
}

fn destroy_settings_win(sw: SettingsWin) {
    if SETTINGS_HWND.load(Ordering::SeqCst) == hwnd_isize(sw.hwnd) {
        SETTINGS_HWND.store(0, Ordering::SeqCst);
    }
    for edit in &sw.edits {
        if unsafe { IsWindow(Some(edit.hwnd)) }.as_bool() {
            let _ = unsafe { DestroyWindow(edit.hwnd) };
        }
    }
    if !sw.font.is_invalid() {
        unsafe {
            let _ = DeleteObject(sw.font.into());
        }
    }
    if unsafe { IsWindow(Some(sw.hwnd)) }.as_bool() {
        let _ = unsafe { DestroyWindow(sw.hwnd) };
    }
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        handle_message(hwnd, msg, wparam, lparam)
    }));
    match result {
        Ok(Some(lresult)) => lresult,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        Err(_) => {
            // panic 已由 hook 落日志；此处吞掉，绝不穿过 FFI。
            log_line(&format!("wndproc panic caught (msg={msg:#x})"));
            LRESULT(0)
        }
    }
}

/// 返回 None 表示走 DefWindowProcW。
fn handle_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    // 模态菜单/ChooseColorW 持借用期间重入的关键消息先入队，借用释放后重放。
    if is_critical_msg(msg) && app_busy() {
        queue_pending(hwnd, msg, wparam, lparam);
        return Some(LRESULT(0));
    }
    // 注册消息（激活 / TaskbarCreated）id 运行时确定，先比对。
    if msg != 0 && msg == ACTIVATE_MSG.load(Ordering::SeqCst) {
        with_app(|app| {
            if app.main_shown_once {
                app.show_main();
            } else {
                app.pending_activate = true;
            }
        });
        return Some(LRESULT(0));
    }
    if msg != 0 && msg == TASKBAR_CREATED_MSG.load(Ordering::SeqCst) {
        with_app(|app| {
            if let Some(tray) = app.tray.as_mut() {
                tray.reregister();
            } else {
                // 托盘此前创建失败：Explorer 重启时补建。
                match Tray::new(
                    hwnd_isize(app.main_hwnd),
                    crate::collector::app_display_name(),
                ) {
                    Ok(tray) => app.tray = Some(tray),
                    Err(e) => log_line(&format!("tray rebuild failed: {e}")),
                }
            }
        });
        return Some(LRESULT(0));
    }

    // 建窗首条消息：lpParam 种类标识写入 userdata，后续 NCCALCSIZE 已就绪。
    if msg == WM_NCCREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            let ud = unsafe { (*cs).lpCreateParams } as isize;
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ud);
            }
        }
        return None;
    }
    let kind = kind_from_userdata(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) })?;

    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let paint_dc = unsafe { BeginPaint(hwnd, &mut ps) };
            // 分层窗口靠 UpdateLayeredWindow 呈现，Begin/EndPaint 只为
            // 验证无效区域；设置窗需要窗口 DC 做 BitBlt。
            let paint_dc = if kind == WinKind::Settings {
                Some(paint_dc.0 as isize)
            } else {
                None
            };
            with_app(|app| app.paint_window(kind, hwnd, paint_dc));
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            Some(LRESULT(0))
        }
        WM_ERASEBKGND => Some(LRESULT(1)), // 自绘全窗：禁止 GDI 擦背景闪烁
        WM_NCCALCSIZE => {
            // 无边框：客户区 = 窗口区（WS_THICKFRAME 的边框不占客户区）。
            // wparam TRUE/FALSE 都返回 0（FALSE 时 lParam 是 RECT，
            // 返回 0 表示客户区即该矩形）；设置窗有标题栏走默认处理。
            if kind == WinKind::Settings {
                None
            } else {
                Some(LRESULT(0))
            }
        }
        WM_NCHITTEST => Some(LRESULT(hit_test(kind, hwnd, lparam))),
        WM_GETMINMAXINFO => {
            if let WinKind::Card(card_kind) = kind {
                with_app(|app| {
                    let (mw, mh) = logical_to_physical(
                        cards::card_min_size(card_kind),
                        app.card_zoom(card_kind),
                        dpi_scale(hwnd),
                    );
                    let info = lparam.0 as *mut MINMAXINFO;
                    if !info.is_null() {
                        unsafe {
                            (*info).ptMinTrackSize = POINT { x: mw, y: mh };
                        }
                    }
                });
                Some(LRESULT(0))
            } else if kind == WinKind::Main {
                with_app(|app| {
                    let horizontal = app.state.settings.is_horizontal();
                    let min = if horizontal {
                        MAIN_MIN_HORIZONTAL
                    } else {
                        MAIN_MIN_VERTICAL
                    };
                    let (mw, mh) = logical_to_physical(min, app.main_zoom(), dpi_scale(hwnd));
                    let info = lparam.0 as *mut MINMAXINFO;
                    if !info.is_null() {
                        unsafe {
                            (*info).ptMinTrackSize = POINT { x: mw, y: mh };
                        }
                    }
                });
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_DPICHANGED => {
            // 按建议矩形调整位置/尺寸，renderer 在下次绘制时 resize。
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let rc = unsafe { *suggested };
                set_window_pos(
                    hwnd,
                    rc.left,
                    rc.top,
                    rect_w(&rc),
                    rect_h(&rc),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            with_app(|app| {
                match kind {
                    WinKind::Main => {
                        app.record_main_state();
                        app.sync_attached_cards(true);
                    }
                    WinKind::Card(c) => app.record_card_state(c),
                    WinKind::Settings => {
                        app.rebuild_settings_font();
                        app.layout_settings_edits();
                    }
                }
                invalidate(hwnd);
            });
            Some(LRESULT(0))
        }
        WM_SIZE => {
            with_app(|app| {
                match kind {
                    WinKind::Main => {
                        app.record_main_state();
                        app.sync_attached_cards(true);
                    }
                    WinKind::Card(c) => app.record_card_state(c),
                    WinKind::Settings => app.layout_settings_edits(),
                }
                app.recompute_pause();
                invalidate(hwnd);
            });
            Some(LRESULT(0))
        }
        WM_MOVE => {
            with_app(|app| {
                match kind {
                    WinKind::Main => {
                        app.record_main_state();
                        // 拖动中由拖动逻辑同步贴附卡片；系统移动（Win+方向键等）
                        // 走这里同步。拖动 active 时跳过避免重复。
                        let dragging_main = app
                            .drag
                            .as_ref()
                            .map_or(false, |d| d.active && d.source == WinKind::Main);
                        if !dragging_main {
                            app.sync_attached_cards(false);
                        }
                    }
                    WinKind::Card(c) => app.record_card_state(c),
                    WinKind::Settings => {}
                }
            });
            Some(LRESULT(0))
        }
        WM_SHOWWINDOW => {
            with_app(|app| app.recompute_pause());
            Some(LRESULT(0))
        }
        WM_WTSSESSION_CHANGE => {
            with_app(|app| {
                match wparam.0 as u32 {
                    WTS_SESSION_LOCK => app.locked = true,
                    WTS_SESSION_UNLOCK => app.locked = false,
                    _ => {}
                }
                app.recompute_pause();
                if !app.locked {
                    app.invalidate_monitors();
                }
            });
            Some(LRESULT(0))
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ID {
                with_app(|app| {
                    // 时钟只显示 HH:MM：分钟变化才重绘（硬件快照 2Hz
                    // 本就重绘，此前每秒定时器多一次全量重绘）。
                    static LAST_MINUTE: std::sync::atomic::AtomicI64 =
                        std::sync::atomic::AtomicI64::new(-1);
                    let minute = (crate::contract::now_ms() / 60_000) as i64;
                    if LAST_MINUTE.swap(minute, std::sync::atomic::Ordering::Relaxed) != minute
                        && !app.locked
                        && unsafe { IsWindowVisible(app.main_hwnd) }.as_bool()
                        && !unsafe { IsIconic(app.main_hwnd) }.as_bool()
                    {
                        invalidate(app.main_hwnd);
                    }
                    // 每分钟合并进程堆碎片，把空闲段归还系统（真实削减
                    // 私有 commit，非工作集假象）。
                    static TICKS: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    if TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 60 == 59 {
                        unsafe {
                            use windows::Win32::System::Memory::{
                                GetProcessHeap, HeapCompact, HEAP_FLAGS,
                            };
                            if let Ok(heap) = GetProcessHeap() {
                                let _ = HeapCompact(heap, HEAP_FLAGS(0));
                            }
                        }
                    }
                    // 规范：不写磁盘。窗口状态只在退出/用户操作时落盘，不做定时刷盘。
                });
            }
            Some(LRESULT(0))
        }
        WM_APP_HARDWARE | WM_APP_WEATHER | WM_APP_PLUG => {
            // 回收 Box<AppMsg>（发送方 data.rs 约定；lParam 为 Box 指针）。
            if lparam.0 != 0 {
                let msg_box = unsafe { Box::from_raw(lparam.0 as *mut AppMsg) };
                with_app(|app| app.on_app_msg(*msg_box));
            }
            Some(LRESULT(0))
        }
        x if x == window::WM_APP_TRAY => {
            with_app(|app| app.on_tray_event(lparam));
            Some(LRESULT(0))
        }
        WM_LBUTTONDOWN => {
            with_app(|app| app.on_lbutton_down(kind, hwnd, lparam));
            Some(LRESULT(0))
        }
        WM_MOUSEMOVE => {
            with_app(|app| app.on_mouse_move(kind, hwnd, wparam));
            Some(LRESULT(0))
        }
        WM_LBUTTONUP => {
            with_app(|app| app.on_lbutton_up(kind, hwnd));
            Some(LRESULT(0))
        }
        WM_LBUTTONDBLCLK => {
            with_app(|app| app.on_lbutton_dblclk(kind, hwnd, lparam));
            Some(LRESULT(0))
        }
        WM_RBUTTONUP => {
            with_app(|app| {
                if kind != WinKind::Settings {
                    app.show_context_menu(hwnd);
                }
            });
            Some(LRESULT(0))
        }
        WM_CONTEXTMENU => {
            // 键盘 Menu 键等：主/卡片窗弹右键菜单；设置窗走默认。
            if kind != WinKind::Settings {
                with_app(|app| app.show_context_menu(hwnd));
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_MOUSEWHEEL => {
            with_app(|app| app.on_mouse_wheel(kind, hwnd, wparam));
            Some(LRESULT(0))
        }
        WM_KEYDOWN => {
            let handled =
                with_app(|app| app.on_key_down(kind, hwnd, wparam.0 as u32)).unwrap_or(false);
            if handled {
                Some(LRESULT(0))
            } else {
                None
            }
        }
        WM_COMMAND => {
            with_app(|app| app.on_command(kind, hwnd, wparam, lparam));
            Some(LRESULT(0))
        }
        WM_CAPTURECHANGED => {
            with_app(|app| {
                // 捕获被系统夺走：等价松手结算（不恢复原位）。
                if app.drag.is_some() {
                    app.finish_drag(false);
                }
                // 设置窗滑杆拖动中丢捕获：清 mouse_down 并走 on_release
                // 结算（mouse_down 已被正常抬起清掉时不重复触发）。
                if kind == WinKind::Settings {
                    let action = match app.settings_win.as_mut() {
                        Some(sw) if sw.mouse_down => {
                            sw.mouse_down = false;
                            Some(sw.ui.on_release())
                        }
                        _ => None,
                    };
                    if let Some(action) = action {
                        app.handle_settings_action(action);
                    }
                }
            });
            Some(LRESULT(0))
        }
        WM_QUERYENDSESSION => Some(LRESULT(1)),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                with_app(|app| app.end_session());
            }
            Some(LRESULT(0))
        }
        WM_CLOSE => {
            with_app(|app| match kind {
                WinKind::Main => app.shutdown(),
                WinKind::Card(c) => {
                    if app.shutting_down {
                        app.close_card_window(c, false);
                    } else {
                        app.close_card_window(c, true);
                    }
                }
                WinKind::Settings => app.close_settings(false),
            });
            Some(LRESULT(0))
        }
        WM_DESTROY => {
            if kind == WinKind::Main {
                with_app(|app| app.shutdown());
            }
            Some(LRESULT(0))
        }
        _ => None,
    }
}

/// WM_NCHITTEST：边缘 6px 缩放、圆角外透明区穿透、其余客户区。
/// 设置窗有标题栏，走默认命中（返回 None 语义由调用方区分：这里直接
/// 给 HTCLIENT 只覆盖客户区，标题栏需 DefWindowProc，故设置窗在
/// handle_message 中不拦截——见下方特判）。
fn hit_test(kind: WinKind, hwnd: HWND, lparam: LPARAM) -> isize {
    if kind == WinKind::Settings {
        // 有 WS_CAPTION：让 DefWindowProc 处理标题栏/边框。
        return unsafe { DefWindowProcW(hwnd, WM_NCHITTEST, WPARAM(0), lparam) }.0;
    }
    let (sx, sy) = lparam_point(lparam);
    let rc = window_rect(hwnd);
    let (x, y) = (sx - rc.left, sy - rc.top);
    let (w, h) = (rect_w(&rc), rect_h(&rc));
    let b = RESIZE_BORDER_PX;
    let left = x < b;
    let right = x >= w - b;
    let top = y < b;
    let bottom = y >= h - b;
    let hit = match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, _, _, _) => HTLEFT,
        (_, true, _, _) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => 0,
    };
    if hit != 0 {
        return hit as isize;
    }
    // 圆角外透明区点击穿透（半径 8 逻辑像素 × zoom × DPI）。
    let zoom = with_app(|app| match kind {
        WinKind::Main => app.main_zoom(),
        WinKind::Card(c) => app.card_zoom(c),
        WinKind::Settings => 1.0,
    })
    .unwrap_or(1.0);
    let r = CORNER_RADIUS_LOGICAL * zoom * dpi_scale(hwnd);
    let (fx, fy, fw, fh) = (x as f32, y as f32, w as f32, h as f32);
    let corner = if fx < r && fy < r {
        Some((r, r))
    } else if fx > fw - r && fy < r {
        Some((fw - r, r))
    } else if fx < r && fy > fh - r {
        Some((r, fh - r))
    } else if fx > fw - r && fy > fh - r {
        Some((fw - r, fh - r))
    } else {
        None
    };
    if let Some((cx, cy)) = corner {
        let dx = fx - cx;
        let dy = fy - cy;
        if dx * dx + dy * dy > r * r {
            return HTTRANSPARENT as isize;
        }
    }
    HTCLIENT as isize
}

// ---------------------------------------------------------------------------
// 后台消息 / 托盘 / 菜单
// ---------------------------------------------------------------------------

impl App {
    fn on_app_msg(&mut self, msg: AppMsg) {
        let is_hdd_refresh = matches!(msg, AppMsg::HddRefresh(_));
        match msg {
            AppMsg::Hardware(result) | AppMsg::HddRefresh(result) => match result {
                Ok(snapshot) => {
                    // 历史样本只由常规轮询产生；HDD 手动刷新是额外快照，
                    // push 会在曲线上插入不等距样本。
                    if !is_hdd_refresh {
                        // 历史曲线量程（cards.rs 约定）：CPU 功耗 W / GPU 功耗 W / 内存占用 %。
                        let cpu = snapshot.f64_or("PCPUPKG", 0.0) as f32;
                        let gpu = snapshot.f64_or("PGPU1", 0.0) as f32;
                        let fps = snapshot.f64_or("SRTSSFPS", 0.0) as f32;
                        self.state.history.push(
                            cpu.clamp(0.0, 500.0),
                            gpu.clamp(0.0, 600.0),
                            fps.clamp(0.0, 300.0),
                            self.state.plug_w.unwrap_or(0.0).clamp(0.0, 1000.0),
                        );
                    }
                    // 网卡自动选择（只做一次）：未选且存在 SNIC1NAME 时选 0 落盘。
                    if !self.nic_auto_done {
                        if self.state.settings.nic_index >= 0 {
                            self.nic_auto_done = true;
                        } else if snapshot
                            .values
                            .iter()
                            .any(|(k, _)| k.strip_prefix("Value.").unwrap_or(k) == "SNIC1NAME")
                        {
                            self.nic_auto_done = true;
                            self.state.settings.nic_index = 0;
                            self.settings_dirty = true;
                            self.flush_saves(true);
                        }
                    }
                    self.state.hardware = snapshot;
                    self.state.conn = ConnStatus::Connected;
                    self.state.last_error = None;
                    self.state.first_data_shown = true;
                }
                Err(e) => {
                    // 保留上次有效数据，只更新状态灯/错误信息。
                    self.state.conn = ConnStatus::Disconnected;
                    self.state.last_error = Some(e);
                }
            },
            AppMsg::Weather(result) => match result {
                Ok(weather) => {
                    self.state.weather = Some(weather);
                    self.state.weather_error = None;
                }
                Err(e) => {
                    // 已有缓存由 data.rs 以 stale 标记回传；这里只记错误。
                    self.state.weather_error = Some(e);
                }
            },
            AppMsg::WeatherCleared => {
                self.state.weather = None;
                self.state.weather_error = None;
            }
            AppMsg::Plug(result) => {
                // 读不到就清成 None 显示 `--`，不拿旧值冒充当前功耗。
                self.state.plug_w = result.ok();
            }
        }
        self.invalidate_monitors();
    }

    fn on_tray_event(&mut self, lparam: LPARAM) {
        // lParam 低字为鼠标消息（window.rs 约定）。
        match (lparam.0 as u32) & 0xffff {
            WM_LBUTTONUP => {
                if unsafe { IsWindowVisible(self.main_hwnd) }.as_bool()
                    && !unsafe { IsIconic(self.main_hwnd) }.as_bool()
                {
                    self.hide_main();
                } else {
                    self.show_main();
                }
            }
            WM_RBUTTONUP => self.show_tray_menu(),
            _ => {}
        }
    }

    fn show_tray_menu(&mut self) {
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, w!("显示窗口"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, w!("设置…"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("退出"));
        }
        let cmd = self.track_menu(menu, self.main_hwnd);
        unsafe {
            let _ = DestroyMenu(menu);
        }
        if cmd != 0 {
            self.on_menu_command(cmd);
        }
    }

    /// 主窗/卡片窗右键菜单：设置、布局、主题、网卡、显示/隐藏、退出。
    fn show_context_menu(&mut self, hwnd: HWND) {
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let settings = self.state.settings.clone();
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, w!("设置…"));
            let layout_label = if settings.is_horizontal() {
                w!("切换为纵向布局")
            } else {
                w!("切换为横向布局")
            };
            let _ = AppendMenuW(menu, MF_STRING, CMD_LAYOUT_TOGGLE, layout_label);

            // 主题子菜单。
            if let Ok(sub) = CreatePopupMenu() {
                for (i, label) in THEME_LABELS.iter().enumerate() {
                    let flags = if settings.theme == THEMES[i] {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let label_w = wide(label);
                    let _ = AppendMenuW(sub, flags, CMD_THEME_BASE + i, PCWSTR(label_w.as_ptr()));
                }
                let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("主题"));
            }

            // 网卡子菜单：从硬件数据 SNIC{i}NAME 动态生成 + 自动。
            // 勾选与 cards::effective_nic 对齐：nic_index>=0 但所选不存在
            // （含自动选择落盘的 0）时实际显示第一个可用网卡（通常 1 号），
            // 菜单就勾那一个，而不是谁都不勾。
            if let Ok(sub) = CreatePopupMenu() {
                let auto_flags = if settings.nic_index < 0 {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(sub, auto_flags, CMD_NIC_BASE, w!("自动"));
                let nics = self.available_nics();
                let effective = if settings.nic_index >= 0 {
                    if nics.iter().any(|(i, _)| *i == settings.nic_index) {
                        Some(settings.nic_index)
                    } else {
                        nics.first().map(|(i, _)| *i)
                    }
                } else {
                    None
                };
                for (index, name) in nics {
                    let flags = if effective == Some(index) {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let label = if name.is_empty() {
                        format!("NIC {index}")
                    } else {
                        name
                    };
                    let label_w = wide(&label);
                    let _ = AppendMenuW(
                        sub,
                        flags,
                        CMD_NIC_BASE + (index + 1) as usize,
                        PCWSTR(label_w.as_ptr()),
                    );
                }
                let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("网卡"));
            }

            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let visible = IsWindowVisible(self.main_hwnd).as_bool();
            let toggle_label = if visible {
                w!("隐藏主窗口")
            } else {
                w!("显示主窗口")
            };
            let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_VISIBLE, toggle_label);
            let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("退出"));
        }
        let cmd = self.track_menu(menu, hwnd);
        unsafe {
            let _ = DestroyMenu(menu);
        }
        if cmd != 0 {
            self.on_menu_command(cmd);
        }
    }

    /// 在光标处弹出菜单并返回选中命令 id（0 = 未选）。
    /// 注意：TrackPopupMenu 模态期间 APP 被借用，WM_PAINT 等重入消息会被
    /// with_app 跳过，菜单关闭后统一重绘。
    fn track_menu(&mut self, menu: HMENU, preferred_owner: HWND) -> usize {
        // 菜单 owner 必须是可见窗口：隐藏窗口作 owner 时菜单可能不
        // 自动关闭/点选不返回（托盘菜单主窗隐藏时最常见）。优先用调用方
        // 窗口（卡片菜单传卡片 hwnd），其次可见主窗/可见卡片；全都隐藏
        // 时临时 SW_SHOWNOACTIVATE 主窗作 owner，菜单后恢复隐藏——面板
        // 只在菜单打开期间露面（不抢焦点），命令随后照常执行
        // （显示窗口会再 show、退出走 shutdown 隐藏）。
        let visible = |hwnd: HWND| {
            !hwnd.is_invalid()
                && unsafe { IsWindowVisible(hwnd) }.as_bool()
                && !unsafe { IsIconic(hwnd) }.as_bool()
        };
        let mut restore_hidden = false;
        let owner = if visible(preferred_owner) {
            preferred_owner
        } else if visible(self.main_hwnd) {
            self.main_hwnd
        } else if let Some(card) = self.cards.iter().find(|c| visible(c.hwnd)) {
            card.hwnd
        } else {
            restore_hidden = true;
            unsafe {
                let _ = ShowWindow(self.main_hwnd, SW_SHOWNOACTIVATE);
            }
            self.main_hwnd
        };
        let pt = cursor_pos();
        unsafe {
            // 托盘菜单规范：弹出前把 owner 设前台，否则菜单不自动关闭。
            let _ = SetForegroundWindow(owner);
        }
        let cmd = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD,
                pt.x,
                pt.y,
                None,
                owner,
                None,
            )
        };
        // 托盘菜单规范：TrackPopupMenu 后投 WM_NULL 促使菜单真正关闭。
        let _ = unsafe { PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0)) };
        if restore_hidden {
            unsafe {
                let _ = ShowWindow(self.main_hwnd, SW_HIDE);
            }
            self.recompute_pause();
        }
        // 菜单关闭后补一帧（模态期间重绘被跳过；关键消息已入 pending 队列，
        // 在最外层 with_app 释放借用后重放）。
        self.invalidate_monitors();
        if cmd.0 > 0 {
            cmd.0 as usize
        } else {
            0
        }
    }

    /// 可用网卡：扫描 SNIC{i}NAME 键（docs/contracts.md）。
    fn available_nics(&self) -> Vec<(i32, String)> {
        let mut nics: Vec<(i32, String)> = Vec::new();
        for (key, value) in &self.state.hardware.values {
            let key = key.strip_prefix("Value.").unwrap_or(key);
            if let Some(rest) = key.strip_prefix("SNIC") {
                if let Some(num) = rest.strip_suffix("NAME") {
                    if let Ok(index) = num.parse::<i32>() {
                        if !nics.iter().any(|(i, _)| *i == index) {
                            nics.push((index, value.trim().to_string()));
                        }
                    }
                }
            }
        }
        nics.sort_by_key(|(i, _)| *i);
        nics
    }

    fn on_menu_command(&mut self, cmd: usize) {
        match cmd {
            CMD_SHOW => self.show_main(),
            CMD_SETTINGS => self.open_settings(),
            CMD_LAYOUT_TOGGLE => {
                let mut next = self.state.settings.clone();
                next.layout = if next.is_horizontal() {
                    "vertical".to_string()
                } else {
                    "horizontal".to_string()
                };
                let base = self.last_saved_settings.clone();
                self.apply_settings(next, base);
            }
            CMD_TOGGLE_VISIBLE => {
                if unsafe { IsWindowVisible(self.main_hwnd) }.as_bool() {
                    self.hide_main();
                } else {
                    self.show_main();
                }
            }
            CMD_QUIT => self.shutdown(),
            c if (CMD_THEME_BASE..CMD_THEME_BASE + THEMES.len()).contains(&c) => {
                let mut next = self.state.settings.clone();
                next.theme = THEMES[c - CMD_THEME_BASE].to_string();
                let base = self.last_saved_settings.clone();
                self.apply_settings(next, base);
            }
            c if c >= CMD_NIC_BASE && c < CMD_NIC_BASE + 64 => {
                let mut next = self.state.settings.clone();
                next.nic_index = (c - CMD_NIC_BASE) as i32 - 1;
                let base = self.last_saved_settings.clone();
                self.apply_settings(next, base);
            }
            _ => {}
        }
    }

    /// 菜单/设置保存共用：写盘（三方合并，base 由调用方给：菜单用
    /// last_saved、设置保存用打开时快照）-> 更新状态 -> 同步天气/尺寸。
    /// 返回是否落盘成功；失败不改当前 settings，调用方保留草稿不关窗。
    /// 尺寸：仅 layout 变化才重置基准尺寸；zoom 变化按当前画布换算。
    fn apply_settings(&mut self, incoming: Settings, base: Settings) -> bool {
        let prev_layout = self.state.settings.layout.clone();
        // prev 必须按落盘前实际 settings 的 zoom 算：main_zoom() 走
        // effective（草稿预览）值，预览已改 zoom 时 prev_canvas 会算错，
        // 保存后窗口尺寸跳变。
        let prev_zoom = self.state.settings.zoom_clamped();
        let prev_canvas = if self.main_hwnd.is_invalid() {
            None
        } else {
            Some(self.canvas_size(self.main_hwnd, prev_zoom))
        };
        let merged = match config::write_settings(&incoming, &base) {
            Ok(merged) => merged,
            Err(e) => {
                log_line(&format!("write settings failed: {e}"));
                return false;
            }
        };
        let layout_changed = merged.layout != prev_layout;
        self.last_saved_settings = merged.clone();
        self.state.settings = merged;
        crate::collector::set_kernel_sensors(self.state.settings.kernel_sensors);
        self.settings_dirty = false;
        self.sync_weather_target();
        if layout_changed {
            self.resize_main_to_layout();
        } else if (self.state.settings.zoom_clamped() - prev_zoom).abs() > f32::EPSILON {
            if let Some(canvas) = prev_canvas {
                if !self.main_hwnd.is_invalid() && !unsafe { IsIconic(self.main_hwnd) }.as_bool() {
                    let size = logical_to_physical(
                        canvas,
                        self.state.settings.zoom_clamped(),
                        dpi_scale(self.main_hwnd),
                    );
                    let rc = normal_rect(self.main_hwnd);
                    let pos = window::clamp_to_work((rc.left, rc.top), size, &window::monitors());
                    set_window_pos(
                        self.main_hwnd,
                        pos.0,
                        pos.1,
                        size.0,
                        size.1,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    self.record_main_state();
                    self.sync_attached_cards(true);
                }
            }
        }
        self.invalidate_monitors();
        true
    }

    /// 按当前布局基准 × zoom × DPI 重设主窗尺寸（位置不变并限位到工作区）。
    fn resize_main_to_layout(&mut self) {
        if self.main_hwnd.is_invalid() || unsafe { IsIconic(self.main_hwnd) }.as_bool() {
            return; // 最小化时不重设尺寸（恢复时按 rcNormalPosition 保持）
        }
        let horizontal = self.state.settings.is_horizontal();
        let base = if horizontal {
            MAIN_BASE_HORIZONTAL
        } else {
            MAIN_BASE_VERTICAL
        };
        let size = logical_to_physical(base, self.main_zoom(), dpi_scale(self.main_hwnd));
        let rc = normal_rect(self.main_hwnd);
        let pos = window::clamp_to_work((rc.left, rc.top), size, &window::monitors());
        set_window_pos(
            self.main_hwnd,
            pos.0,
            pos.1,
            size.0,
            size.1,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        self.record_main_state();
        self.sync_attached_cards(true);
        self.main_state_dirty = true;
    }
}

// ---------------------------------------------------------------------------
// 鼠标交互：拖动分离/吸附/贴附、双击、滚轮、键盘
// ---------------------------------------------------------------------------

impl App {
    fn on_lbutton_down(&mut self, kind: WinKind, hwnd: HWND, lparam: LPARAM) {
        unsafe {
            SetFocus(hwnd);
        }
        match kind {
            WinKind::Settings => {
                let (x, y) = self.settings_logical_point(hwnd, lparam);
                if let Some(sw) = self.settings_win.as_mut() {
                    sw.mouse_down = true;
                }
                unsafe {
                    SetCapture(hwnd);
                }
                let action = self.settings_win.as_mut().map(|sw| sw.ui.on_click(x, y));
                if let Some(action) = action {
                    self.handle_settings_action(action);
                }
            }
            WinKind::Main | WinKind::Card(_) => {
                let (cx, cy) = lparam_point(lparam);
                let mut pt = POINT { x: cx, y: cy };
                unsafe {
                    let _ = ClientToScreen(hwnd, &mut pt);
                }
                // 主窗：命中卡片 -> 分离候选；未命中（标题/背景）-> 拖主窗。
                let card = match kind {
                    WinKind::Main => {
                        let zoom = self.main_zoom();
                        let canvas = self.canvas_size(hwnd, zoom);
                        let denom = (dpi_scale(hwnd) * zoom).max(0.01);
                        let (lx, ly) = (cx as f32 / denom, cy as f32 / denom);
                        cards::main_card_rects(&self.state, canvas)
                            .into_iter()
                            .find(|(_, r)| r.contains(lx, ly))
                            .map(|(c, _)| c)
                    }
                    WinKind::Card(c) => Some(c),
                    WinKind::Settings => None,
                };
                let rc = window_rect(hwnd);
                self.drag = Some(DragState {
                    source: kind,
                    card,
                    start_screen: pt,
                    orig_rect: rc,
                    grab_dx: pt.x - rc.left,
                    grab_dy: pt.y - rc.top,
                    active: false,
                    detached_in_drag: false,
                    monitors: window::monitors(),
                });
                unsafe {
                    SetCapture(hwnd);
                }
            }
        }
    }

    fn on_mouse_move(&mut self, kind: WinKind, hwnd: HWND, wparam: WPARAM) {
        if kind == WinKind::Settings {
            let down = self.settings_win.as_ref().map_or(false, |sw| sw.mouse_down);
            if down && (wparam.0 & MK_LBUTTON) != 0 {
                let pt = cursor_pos();
                let mut client = pt;
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut client);
                }
                let scale = dpi_scale(hwnd).max(0.01);
                let action = self.settings_win.as_mut().map(|sw| {
                    sw.ui
                        .on_drag(client.x as f32 / scale, client.y as f32 / scale)
                });
                if let Some(action) = action {
                    self.handle_settings_action(action);
                }
            }
            return;
        }

        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        if (wparam.0 & MK_LBUTTON) == 0 {
            return;
        }
        let pt = cursor_pos();
        if !drag.active {
            let dx = pt.x - drag.start_screen.x;
            let dy = pt.y - drag.start_screen.y;
            if dx * dx + dy * dy < DRAG_THRESHOLD_PX * DRAG_THRESHOLD_PX {
                return;
            }
            drag.active = true;
            // 主窗内卡片：分离为独立窗口并转入卡片拖动。
            if drag.source == WinKind::Main {
                if let Some(card_kind) = drag.card {
                    let zoom = self.main_zoom();
                    let canvas = self.canvas_size(self.main_hwnd, zoom);
                    let rect = cards::main_card_rects(&self.state, canvas)
                        .into_iter()
                        .find(|(c, _)| *c == card_kind)
                        .map(|(_, r)| r);
                    if let Some(rect) = rect {
                        if let Some(card_hwnd) = self.detach_card(card_kind, rect) {
                            let rc = window_rect(card_hwnd);
                            if let Some(drag) = self.drag.as_mut() {
                                drag.source = WinKind::Card(card_kind);
                                drag.detached_in_drag = true;
                                drag.orig_rect = rc;
                                drag.grab_dx = pt.x - rc.left;
                                drag.grab_dy = pt.y - rc.top;
                            }
                            unsafe {
                                SetCapture(card_hwnd);
                            }
                        } else if let Some(drag) = self.drag.as_mut() {
                            // 分离失败：退化为拖主窗。
                            drag.card = None;
                        }
                    }
                }
            }
        }

        // active：移动目标窗口（吸附到显示器/其他卡片窗）。
        let Some(drag) = self.drag.as_ref() else {
            return;
        };
        let (target_hwnd, is_main) = match drag.source {
            WinKind::Main => (self.main_hwnd, true),
            WinKind::Card(c) => match self.card_hwnd(c) {
                Some(h) => (h, false),
                None => return,
            },
            WinKind::Settings => return,
        };
        let rc = window_rect(target_hwnd);
        let size = (rect_w(&rc), rect_h(&rc));
        let desired = (pt.x - drag.grab_dx, pt.y - drag.grab_dy);
        // 吸附只对非贴附卡片；主窗拖动不吸附（避免吸到显示器外侧）。
        let attached = match drag.source {
            WinKind::Card(c) => self
                .widget_states
                .get(c.id())
                .map_or(false, |ws| ws.attached_to_main),
            _ => false,
        };
        let snapped = if is_main {
            desired
        } else if attached {
            // 贴附卡片在抽屉内拖动：x 强吸附到抽屉内边距位，y 吸附到
            // 其他贴附卡片上下沿（留 8 间隙）与抽屉上下内边。
            let scale = dpi_scale(target_hwnd) * self.main_zoom();
            let thr = (28.0 * scale).round() as i32;
            let mr = window_rect(self.main_hwnd);
            let inset = (8.0 * scale).round() as i32;
            let gap = (8.0 * scale).round() as i32;
            let mut x = desired.0;
            let home_x = mr.left + inset;
            if (x - home_x).abs() <= thr {
                x = home_x;
            }
            let mut y_cands = vec![mr.top + inset, mr.bottom - inset - size.1];
            for card in &self.cards {
                if card.hwnd == target_hwnd {
                    continue;
                }
                let other_attached = self
                    .widget_states
                    .get(card.kind.id())
                    .map_or(false, |ws| ws.attached_to_main);
                if other_attached {
                    let r = window_rect(card.hwnd);
                    y_cands.push(r.bottom + gap);
                    y_cands.push(r.top - gap - size.1);
                    y_cands.push(r.top);
                }
            }
            let mut y = desired.1;
            let mut best: Option<(i32, i32)> = None;
            for cand in y_cands {
                let dist = (y - cand).abs();
                if dist <= thr && best.map_or(true, |(bd, _)| dist < bd) {
                    best = Some((dist, cand));
                }
            }
            if let Some((_, cand)) = best {
                y = cand;
            }
            (x, y)
        } else {
            // 显示器只给内侧候选（工作区），卡片四候选，并加入主窗矩形。
            let monitors: Vec<(i32, i32, i32, i32)> =
                drag.monitors.iter().map(|m| m.work).collect();
            let mut cards: Vec<(i32, i32, i32, i32)> = Vec::new();
            let mr = window_rect(self.main_hwnd);
            cards.push((mr.left, mr.top, rect_w(&mr), rect_h(&mr)));
            for card in &self.cards {
                if card.hwnd != target_hwnd {
                    let r = window_rect(card.hwnd);
                    cards.push((r.left, r.top, rect_w(&r), rect_h(&r)));
                }
            }
            let threshold = (SNAP_THRESHOLD_LOGICAL * dpi_scale(target_hwnd)).round() as i32;
            window::snap_position_typed(desired, size, &monitors, &cards, threshold)
        };
        set_window_pos(
            target_hwnd,
            snapped.0,
            snapped.1,
            size.0,
            size.1,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
        );
        if is_main {
            self.record_main_state();
            self.sync_attached_cards(false);
        } else if let WinKind::Card(c) = drag.source {
            self.record_card_state(c);
        }
    }

    /// 只释放属于本应用窗口（主窗/卡片/设置/EDIT）的鼠标捕获：
    /// 捕获已被系统转给别的窗口时不能替别人 ReleaseCapture。
    fn release_own_capture(&self) {
        let capture = unsafe { GetCapture() };
        if capture.is_invalid() {
            return;
        }
        let own = capture == self.main_hwnd
            || self.cards.iter().any(|c| c.hwnd == capture)
            || self.settings_win.as_ref().map_or(false, |sw| {
                sw.hwnd == capture || sw.edits.iter().any(|e| e.hwnd == capture)
            });
        if own {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
    }

    fn on_lbutton_up(&mut self, kind: WinKind, _hwnd: HWND) {
        if kind == WinKind::Settings {
            // Save/Cancel 在抬起时才执行（拖开松手放弃），动作必须处理。
            let action = if let Some(sw) = self.settings_win.as_mut() {
                sw.mouse_down = false;
                sw.ui.on_release()
            } else {
                SettingsAction::None
            };
            self.release_own_capture();
            self.handle_settings_action(action);
            return;
        }
        if self.drag.is_some() {
            self.finish_drag(false);
        }
    }

    /// 拖动结算：cancel=true 为 Esc 取消（恢复原位；刚分离的卡片收回主面板）。
    fn finish_drag(&mut self, cancel: bool) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        self.release_own_capture();
        if !drag.active {
            return; // 普通点击，无事发生
        }
        match drag.source {
            WinKind::Main => {
                if cancel {
                    set_window_pos(
                        self.main_hwnd,
                        drag.orig_rect.left,
                        drag.orig_rect.top,
                        rect_w(&drag.orig_rect),
                        rect_h(&drag.orig_rect),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    self.sync_attached_cards(false);
                } else {
                    // 松手弱限位：标题区至少部分可见，否则拉回工作区。
                    self.ensure_partially_visible(self.main_hwnd);
                    self.sync_attached_cards(false);
                }
                self.record_main_state();
                self.flush_saves(true);
            }
            WinKind::Card(kind) => {
                if cancel && drag.detached_in_drag {
                    // Esc 收回：删记录、卡片回主面板。
                    self.close_card_window(kind, true);
                    return;
                }
                if cancel {
                    if let Some(hwnd) = self.card_hwnd(kind) {
                        set_window_pos(
                            hwnd,
                            drag.orig_rect.left,
                            drag.orig_rect.top,
                            rect_w(&drag.orig_rect),
                            rect_h(&drag.orig_rect),
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    self.record_card_state(kind);
                } else {
                    // 松手判定贴附/解除贴附（内部记录状态）；未贴附再弱限位。
                    let attached = self.settle_card_attachment(kind);
                    if !attached {
                        if let Some(hwnd) = self.card_hwnd(kind) {
                            self.ensure_partially_visible(hwnd);
                            self.record_card_state(kind);
                        }
                    }
                }
                self.flush_saves(true);
            }
            WinKind::Settings => {}
        }
    }

    fn on_lbutton_dblclk(&mut self, kind: WinKind, hwnd: HWND, lparam: LPARAM) {
        // 双击 system/storage 卡 -> 手动刷新硬盘（docs/contracts.md）。
        let hit = match kind {
            WinKind::Card(c) => Some(c),
            WinKind::Main => {
                let (cx, cy) = lparam_point(lparam);
                let zoom = self.main_zoom();
                let canvas = self.canvas_size(hwnd, zoom);
                let denom = (dpi_scale(hwnd) * zoom).max(0.01);
                cards::main_card_rects(&self.state, canvas)
                    .into_iter()
                    .find(|(_, r)| r.contains(cx as f32 / denom, cy as f32 / denom))
                    .map(|(c, _)| c)
            }
            WinKind::Settings => None,
        };
        if matches!(hit, Some(CardKind::System) | Some(CardKind::Storage)) {
            self.poll.request_hdd();
        }
    }

    fn on_mouse_wheel(&mut self, kind: WinKind, hwnd: HWND, wparam: WPARAM) {
        let delta = ((wparam.0 >> 16) & 0xffff) as i16 as i32;
        if delta == 0 {
            return;
        }
        // delta 累积按 120（一格）折算步进：精密触控板的小 delta
        // 不再一格跳满步，普通滚轮一格正好一步。
        self.wheel_remainder += delta;
        let steps = self.wheel_remainder / 120;
        if steps == 0 {
            return;
        }
        self.wheel_remainder -= steps * 120;
        let step = 0.05 * steps as f32;
        match kind {
            WinKind::Main => {
                // 主窗 zoom 0.3–3.0 步进 0.05，按画布尺寸×新 zoom 调窗口。
                let old_zoom = self.main_zoom();
                let new_zoom = (old_zoom + step).clamp(0.3, 3.0);
                if (new_zoom - old_zoom).abs() < f32::EPSILON {
                    return;
                }
                let canvas = self.canvas_size(hwnd, old_zoom);
                self.state.settings.zoom = f64::from(new_zoom);
                self.settings_dirty = true;
                let size = logical_to_physical(canvas, new_zoom, dpi_scale(hwnd));
                let rc = window_rect(hwnd);
                let pos = window::clamp_to_work((rc.left, rc.top), size, &window::monitors());
                set_window_pos(
                    hwnd,
                    pos.0,
                    pos.1,
                    size.0,
                    size.1,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                self.record_main_state();
                self.sync_attached_cards(true);
                invalidate(hwnd);
                // 节流保存（定时器 flush；不立即写盘避免滚轮连发刷盘）。
            }
            WinKind::Card(card_kind) => {
                // 卡片 zoom 0.5–2.0，存 widget state。
                let old_zoom = self.card_zoom(card_kind);
                let new_zoom = (old_zoom + step).clamp(0.5, 2.0);
                if (new_zoom - old_zoom).abs() < f32::EPSILON {
                    return;
                }
                let canvas = self.canvas_size(hwnd, old_zoom);
                if let Some(entry) = self.widget_states.get_mut(card_kind.id()) {
                    entry.zoom = f64::from(new_zoom);
                }
                let size = logical_to_physical(canvas, new_zoom, dpi_scale(hwnd));
                let rc = window_rect(hwnd);
                set_window_pos(
                    hwnd,
                    rc.left,
                    rc.top,
                    size.0,
                    size.1,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                self.record_card_state(card_kind);
                invalidate(hwnd);
            }
            WinKind::Settings => {}
        }
    }

    fn on_key_down(&mut self, kind: WinKind, _hwnd: HWND, vk: u32) -> bool {
        if vk == u32::from(VK_ESCAPE.0) {
            if self.drag.is_some() {
                self.finish_drag(true);
                return true;
            }
            if kind == WinKind::Settings {
                // Esc 关闭 = 取消（先经 SettingsUi 状态机，再兜底关窗）。
                let action = self.settings_win.as_mut().map(|sw| sw.ui.on_key(vk));
                match action {
                    Some(SettingsAction::Cancel) | None => self.close_settings(false),
                    Some(other) => self.handle_settings_action(other),
                }
                return true;
            }
            return false;
        }
        if kind == WinKind::Settings {
            // Tab 等转发 SettingsUi（焦点切换/可见焦点由 C 线绘制）。
            // TODO(实机): EDIT 子窗口持有焦点时 Tab 默认行为与自绘焦点的协调。
            let action = self.settings_win.as_mut().map(|sw| sw.ui.on_key(vk));
            if let Some(action) = action {
                self.handle_settings_action(action);
            }
            return vk == u32::from(VK_TAB.0);
        }
        false
    }

    fn on_command(&mut self, kind: WinKind, _hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
        // 设置窗 EDIT 的 EN_CHANGE：读文本回填 SettingsUi。
        if kind != WinKind::Settings {
            return;
        }
        // IsDialogMessageW 把 EDIT 焦点下的 Esc 转成 WM_COMMAND(IDCANCEL)，
        // Enter 转 IDOK（忽略，避免误保存/蜂鸣）。
        if lparam.0 == 0 {
            match wparam.0 & 0xffff {
                2 => self.close_settings(false), // IDCANCEL
                1 => {}                          // IDOK
                _ => {}
            }
            return;
        }
        let notify = ((wparam.0 >> 16) & 0xffff) as u32;
        if notify != EN_CHANGE {
            return;
        }
        let edit_hwnd = HWND(lparam.0 as *mut c_void);
        let (field, suppress) = match self.settings_win.as_ref() {
            Some(sw) => (
                sw.edits
                    .iter()
                    .find(|e| e.hwnd == edit_hwnd)
                    .map(|e| e.field),
                sw.suppress_edit,
            ),
            None => (None, false),
        };
        if suppress {
            return;
        }
        let Some(field) = field else {
            return;
        };
        let text = read_edit_text(edit_hwnd);
        let action = self
            .settings_win
            .as_mut()
            .map(|sw| sw.ui.set_text_field(field, &text));
        if let Some(action) = action {
            self.handle_settings_action(action);
        }
    }

    fn settings_logical_point(&self, hwnd: HWND, lparam: LPARAM) -> (f32, f32) {
        let (cx, cy) = lparam_point(lparam);
        let scale = dpi_scale(hwnd).max(0.01);
        (cx as f32 / scale, cy as f32 / scale)
    }
}

// ---------------------------------------------------------------------------
// 设置窗口（自绘 + 原生 EDIT 子窗口承载文本输入/输入法）
// ---------------------------------------------------------------------------

/// EDIT 字体：Microsoft YaHei UI，高度随 DPI scale。
fn make_edit_font(scale: f32) -> HFONT {
    unsafe {
        CreateFontW(
            -(13.0 * scale).round() as i32,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(FF_DONTCARE.0) | u32::from(DEFAULT_PITCH.0),
            w!("Microsoft YaHei UI"),
        )
    }
}

impl App {
    fn open_settings(&mut self) {
        if let Some(sw) = self.settings_win.as_ref() {
            show_and_focus(sw.hwnd);
            return;
        }
        let scale = dpi_scale(self.main_hwnd);
        let size = logical_to_physical(SETTINGS_LOGICAL, 1.0, scale);
        // 居中于主窗所在显示器工作区。
        let monitors = window::monitors();
        let main_rc = window_rect(self.main_hwnd);
        let center = (
            (main_rc.left + main_rc.right) / 2,
            (main_rc.top + main_rc.bottom) / 2,
        );
        let pos = window::clamp_to_work(
            (center.0 - size.0 / 2, center.1 - size.1 / 2),
            size,
            &monitors,
        );
        // 有标题栏的普通窗口（WS_CAPTION|WS_SYSMENU）；客户区尺寸需扣标题栏，
        // 用 AdjustWindowRectExForDpi 把逻辑客户区换算成窗口尺寸。
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: size.0,
            bottom: size.1,
        };
        let _ = unsafe {
            AdjustWindowRectExForDpi(
                &mut rc,
                style,
                false,
                WINDOW_EX_STYLE(0),
                (scale * 96.0).round() as u32,
            )
        };
        let win_size = (rect_w(&rc), rect_h(&rc));
        let hwnd = match create_window(
            settings_class(),
            &format!("{} 设置", crate::collector::app_display_name()),
            style,
            WINDOW_EX_STYLE(0),
            pos,
            win_size,
            None,
            WinKind::Settings,
        ) {
            Ok(h) => h,
            Err(e) => {
                log_line(&format!("create settings window failed: {e}"));
                return;
            }
        };
        let font = make_edit_font(scale);
        self.settings_win = Some(SettingsWin {
            hwnd,
            ui: SettingsUi::new(&self.state.settings),
            renderer: None,
            edits: Vec::new(),
            font,
            suppress_edit: false,
            mouse_down: false,
        });
        SETTINGS_HWND.store(hwnd_isize(hwnd), Ordering::SeqCst);
        self.layout_settings_edits();
        show_and_focus(hwnd);
    }

    /// DPI 变化后重建 EDIT 字体并 WM_SETFONT 到全部 EDIT（旧字体随后释放）。
    fn rebuild_settings_font(&mut self) {
        let Some(sw) = self.settings_win.as_ref() else {
            return;
        };
        let font = make_edit_font(dpi_scale(sw.hwnd));
        let edits: Vec<HWND> = sw.edits.iter().map(|e| e.hwnd).collect();
        for edit in edits {
            unsafe {
                SendMessageW(
                    edit,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
        if let Some(sw) = self.settings_win.as_mut() {
            let old = std::mem::replace(&mut sw.font, font);
            if !old.is_invalid() {
                unsafe {
                    let _ = DeleteObject(old.into());
                }
            }
        }
    }

    /// 按 SettingsUi::text_fields() 放置/更新原生 EDIT 子窗口。
    /// 字段集合变化时重建；文本仅在与当前不同且 EDIT 无焦点时回填，
    /// 避免打字中途被覆盖。设置窗带 WS_CLIPCHILDREN，父窗 BitBlt 不盖 EDIT。
    fn layout_settings_edits(&mut self) {
        let Some(sw) = self.settings_win.as_ref() else {
            return;
        };
        let hwnd = sw.hwnd;
        let scale = dpi_scale(hwnd).max(0.01);
        let (cw, ch) = client_size(hwnd);
        let canvas = RectF::new(0.0, 0.0, cw as f32 / scale, ch as f32 / scale);
        let fields = match self.settings_win.as_mut() {
            Some(sw) => sw.ui.text_fields(canvas),
            None => return,
        };

        // 字段集合变化（增删/改名）时整体重建 EDIT。
        let existing: Vec<&'static str> = self
            .settings_win
            .as_ref()
            .map(|sw| sw.edits.iter().map(|e| e.field).collect())
            .unwrap_or_default();
        let wanted: Vec<&'static str> = fields.iter().map(|(f, _, _)| *f).collect();
        if existing != wanted {
            if let Some(sw) = self.settings_win.as_mut() {
                for edit in sw.edits.drain(..) {
                    if unsafe { IsWindow(Some(edit.hwnd)) }.as_bool() {
                        let _ = unsafe { DestroyWindow(edit.hwnd) };
                    }
                }
            }
            let font = self.settings_win.as_ref().map(|sw| sw.font);
            for (field, _, _) in &fields {
                let edit = match create_window(
                    w!("EDIT"),
                    "",
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    WINDOW_EX_STYLE(0),
                    (0, 0),
                    (10, 10),
                    Some(hwnd),
                    WinKind::Settings,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        log_line(&format!("create EDIT {field} failed: {e}"));
                        continue;
                    }
                };
                if let Some(font) = font {
                    unsafe {
                        SendMessageW(
                            edit,
                            WM_SETFONT,
                            Some(WPARAM(font.0 as usize)),
                            Some(LPARAM(1)),
                        );
                    }
                }
                if let Some(sw) = self.settings_win.as_mut() {
                    sw.edits.push(EditField { field, hwnd: edit });
                }
            }
        }

        // 定位 + 回填文本。
        let focus = unsafe { GetFocus() };
        for (field, rect, value) in &fields {
            let edit_hwnd = self
                .settings_win
                .as_ref()
                .and_then(|sw| sw.edits.iter().find(|e| e.field == *field).map(|e| e.hwnd));
            let Some(edit_hwnd) = edit_hwnd else {
                continue;
            };
            set_window_pos(
                edit_hwnd,
                (rect.x * scale).round() as i32,
                (rect.y * scale).round() as i32,
                (rect.w * scale).round().max(1.0) as i32,
                (rect.h * scale).round().max(1.0) as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if edit_hwnd != focus {
                let current = read_edit_text(edit_hwnd);
                if current != *value {
                    if let Some(sw) = self.settings_win.as_mut() {
                        sw.suppress_edit = true;
                    }
                    let value_w = wide(value);
                    let _ = unsafe { SetWindowTextW(edit_hwnd, PCWSTR(value_w.as_ptr())) };
                    if let Some(sw) = self.settings_win.as_mut() {
                        sw.suppress_edit = false;
                    }
                }
            }
        }
        invalidate(hwnd);
    }

    /// 设置保存：base 用打开时快照 SettingsUi::base()（不用当前
    /// state.settings，否则期间的滚轮 zoom 等会被三方合并回滚）；
    /// 写盘失败保留草稿、不关窗（apply_settings 已记日志）。
    fn save_settings_draft(&mut self, draft: Settings) {
        let base = self
            .settings_win
            .as_ref()
            .map(|sw| sw.ui.base().clone())
            .unwrap_or_else(|| self.last_saved_settings.clone());
        if self.apply_settings(draft.clone(), base) {
            if let Some(sw) = self.settings_win.as_mut() {
                sw.ui.mark_saved();
            }
            self.state.draft = None;
            self.close_settings(true);
        } else {
            self.state.draft = Some(draft);
            log_line("settings save failed; keeping draft and window open");
            if let Some(sw) = self.settings_win.as_ref() {
                invalidate(sw.hwnd);
            }
        }
    }

    /// 处理 SettingsUi 动作；每次交互后顺带处理选色/复制请求并刷新 EDIT 布局。
    fn handle_settings_action(&mut self, action: SettingsAction) {
        match action {
            SettingsAction::None => {}
            SettingsAction::Preview(draft) => {
                crate::collector::set_kernel_sensors(draft.kernel_sensors);
                self.state.draft = Some(draft);
                self.invalidate_monitors();
            }
            SettingsAction::Save(draft) => {
                self.save_settings_draft(draft);
                return;
            }
            SettingsAction::Cancel => {
                self.close_settings(false);
                return;
            }
        }
        // 选色请求：弹系统 ChooseColorW 后回填（模态期间重绘被跳过，关后补帧）。
        let color_request = self
            .settings_win
            .as_mut()
            .and_then(|sw| sw.ui.take_color_pick_request());
        if let Some(kind) = color_request {
            // 初始颜色取草稿当前配色（C 线请求只带 CardKind）。
            let initial = self
                .settings_win
                .as_ref()
                .and_then(|sw| Color::from_hex(sw.ui.draft().card_palette.colors.get(kind)))
                .unwrap_or(Color::rgb(1.0, 1.0, 1.0));
            if let Some(picked) = self.pick_color(initial) {
                let hex = format!(
                    "#{:02X}{:02X}{:02X}",
                    (picked.r.clamp(0.0, 1.0) * 255.0).round() as u32,
                    (picked.g.clamp(0.0, 1.0) * 255.0).round() as u32,
                    (picked.b.clamp(0.0, 1.0) * 255.0).round() as u32
                );
                let action = self
                    .settings_win
                    .as_mut()
                    .map(|sw| sw.ui.apply_color_pick(kind, &hex));
                if let Some(action) = action {
                    // 递归一层处理 Preview 等；apply 后不应再产生选色请求。
                    match action {
                        SettingsAction::Preview(draft) => {
                            self.state.draft = Some(draft);
                            self.invalidate_monitors();
                        }
                        SettingsAction::Save(draft) => {
                            self.save_settings_draft(draft);
                            return;
                        }
                        SettingsAction::Cancel => {
                            self.close_settings(false);
                            return;
                        }
                        SettingsAction::None => {}
                    }
                }
            }
        }
        // 复制请求：写剪贴板 CF_UNICODETEXT。
        let copy_text = self
            .settings_win
            .as_mut()
            .and_then(|sw| sw.ui.take_copy_text());
        if let Some(text) = copy_text {
            self.copy_to_clipboard(&text);
        }
        self.layout_settings_edits();
    }

    fn pick_color(&mut self, initial: Color) -> Option<Color> {
        let owner = self
            .settings_win
            .as_ref()
            .map(|sw| sw.hwnd)
            .unwrap_or(self.main_hwnd);
        let to_byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
        let mut custom = [COLORREF(0x00ff_ffff); 16];
        let mut cc = CHOOSECOLORW {
            lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
            hwndOwner: owner,
            hInstance: HWND::default(),
            rgbResult: COLORREF(
                to_byte(initial.r) | (to_byte(initial.g) << 8) | (to_byte(initial.b) << 16),
            ),
            lpCustColors: custom.as_mut_ptr(),
            Flags: CC_RGBINIT | CC_FULLOPEN,
            lCustData: LPARAM(0),
            lpfnHook: None,
            lpTemplateName: PCWSTR::null(),
        };
        let ok = unsafe { ChooseColorW(&mut cc) }.as_bool();
        // 模态期间被跳过的重绘补上。
        self.invalidate_monitors();
        if let Some(sw) = self.settings_win.as_ref() {
            invalidate(sw.hwnd);
        }
        if !ok {
            return None;
        }
        let v = cc.rgbResult.0;
        Some(Color::rgb(
            (v & 0xff) as f32 / 255.0,
            ((v >> 8) & 0xff) as f32 / 255.0,
            ((v >> 16) & 0xff) as f32 / 255.0,
        ))
    }

    fn copy_to_clipboard(&mut self, text: &str) {
        let owner = self
            .settings_win
            .as_ref()
            .map(|sw| sw.hwnd)
            .unwrap_or(self.main_hwnd);
        let wide_text = wide(text);
        let bytes = wide_text.len() * std::mem::size_of::<u16>();
        unsafe {
            let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if mem.is_invalid() {
                return;
            }
            let ptr = GlobalLock(mem) as *mut u16;
            if ptr.is_null() {
                GlobalFree(mem);
                return;
            }
            std::ptr::copy_nonoverlapping(wide_text.as_ptr(), ptr, wide_text.len());
            GlobalUnlock(mem);
            if OpenClipboard(owner) == 0 {
                GlobalFree(mem);
                return;
            }
            EmptyClipboard();
            // 成功后内存归系统所有，不再释放；失败才自己释放。
            if SetClipboardData(CF_UNICODETEXT, mem).is_invalid() {
                GlobalFree(mem);
            }
            CloseClipboard();
        }
    }

    /// 关闭设置窗口。saved=true 表示已保存（draft 已清）；否则取消：
    /// 清 draft 并重绘主面板恢复原配色。
    fn close_settings(&mut self, saved: bool) {
        if !saved {
            self.state.draft = None;
            crate::collector::set_kernel_sensors(self.state.settings.kernel_sensors);
            self.invalidate_monitors();
        }
        if let Some(sw) = self.settings_win.take() {
            destroy_settings_win(sw);
        }
        // 主窗原本可见才把焦点还给它；隐藏状态下从托盘开设置，关后不强行显示。
        if unsafe { IsWindowVisible(self.main_hwnd) }.as_bool() {
            show_and_focus(self.main_hwnd);
        }
        self.recompute_pause();
    }
}
