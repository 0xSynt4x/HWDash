//! 窗口系统辅助（第 1/2 波 B 线）：显示器枚举、吸附/限位几何、托盘。
//! 纯几何函数带单元测试且可在非 Windows 上编译；Win32 部分 cfg(windows)。
//! 几何规则与旧版一致，依据 docs/migration/analysis-rust.md §3.4、§5.2、§5.3。
use crate::contract::{WidgetState, WindowState};

/// 托盘回调消息（WM_APP + 10）。窗口过程收到后 lParam 低字为鼠标消息
/// （如 WM_LBUTTONUP / WM_RBUTTONUP），据此显示主窗或弹菜单。
pub const WM_APP_TRAY: u32 = 0x8000 + 10;

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorInfo {
    pub name: String,
    /// 显示器全矩形（物理像素 x,y,w,h，可为负坐标）。
    pub rect: (i32, i32, i32, i32),
    /// 工作区（物理像素）。
    pub work: (i32, i32, i32, i32),
    pub scale: f32,
    pub primary: bool,
}

/// 枚举全部显示器（主屏排第一，其余保持系统枚举序）。
/// 非 Windows 返回空 Vec。
#[cfg(windows)]
pub fn monitors() -> Vec<MonitorInfo> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    unsafe extern "system" fn collect(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let handles = &mut *(data.0 as *mut Vec<HMONITOR>);
        handles.push(hmonitor);
        BOOL(1)
    }

    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut handles as *mut Vec<HMONITOR> as isize),
        );
    }

    let mut result: Vec<MonitorInfo> = Vec::new();
    for hmonitor in handles {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ok = unsafe {
            GetMonitorInfoW(
                hmonitor,
                &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
            )
        };
        if !ok.as_bool() {
            continue;
        }
        let name_len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let name = String::from_utf16_lossy(&info.szDevice[..name_len]);
        let rc = info.monitorInfo.rcMonitor;
        let work = info.monitorInfo.rcWork;
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let scale = match unsafe {
            GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
        } {
            Ok(()) if dpi_x > 0 => dpi_x as f32 / 96.0,
            _ => 1.0,
        };
        result.push(MonitorInfo {
            name,
            rect: (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top),
            work: (
                work.left,
                work.top,
                work.right - work.left,
                work.bottom - work.top,
            ),
            scale,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    // 主屏排第一（resolve_widget_position 的兜底落点取第一块），其余保序。
    result.sort_by_key(|m| !m.primary);
    result
}

#[cfg(not(windows))]
pub fn monitors() -> Vec<MonitorInfo> {
    Vec::new()
}

/// 在候选值中找距 `value` 最近且距离 ≤ threshold 的一个；同距取先出现者。
fn nearest_snap(value: i64, candidates: impl Iterator<Item = i64>, threshold: i64) -> i64 {
    let mut best: Option<(i64, i64)> = None; // (距离, 候选值)
    for cand in candidates {
        let dist = (cand - value).abs();
        if dist <= threshold && best.map_or(true, |(best_dist, _)| dist < best_dist) {
            best = Some((dist, cand));
        }
    }
    best.map_or(value, |(_, cand)| cand)
}

/// 吸附：pos 为窗口左上角物理坐标，size 为窗口物理尺寸，threshold 物理像素。
/// 返回吸附后的左上角（与旧版规则一致：见 analysis-rust §3.4）。
/// x/y 两轴独立判定，距离 ≤ threshold 吸到最近候选。
///
/// 显示器候选只给内侧（左/右-宽、上/下-高）：窗口探出屏外时不吸到
/// 显示器外侧贴边（旧版行为）。卡片候选给四候选（左-宽、左、右-宽、右 /
/// 上-高、上、下-高、下），即贴边与对齐。
pub fn snap_position_typed(
    pos: (i32, i32),
    size: (i32, i32),
    monitors: &[(i32, i32, i32, i32)],
    cards: &[(i32, i32, i32, i32)],
    threshold: i32,
) -> (i32, i32) {
    let threshold = i64::from(threshold.max(0));
    let (w, h) = (i64::from(size.0), i64::from(size.1));
    let x = nearest_snap(
        i64::from(pos.0),
        monitors
            .iter()
            .flat_map(|&(cx, _, cw, _)| {
                let (cx, cw) = (i64::from(cx), i64::from(cw));
                [cx, cx + cw - w]
            })
            .chain(cards.iter().flat_map(|&(cx, _, cw, _)| {
                let (cx, cw) = (i64::from(cx), i64::from(cw));
                [cx - w, cx, cx + cw - w, cx + cw]
            })),
        threshold,
    );
    let y = nearest_snap(
        i64::from(pos.1),
        monitors
            .iter()
            .flat_map(|&(_, cy, _, ch)| {
                let (cy, ch) = (i64::from(cy), i64::from(ch));
                [cy, cy + ch - h]
            })
            .chain(cards.iter().flat_map(|&(_, cy, _, ch)| {
                let (cy, ch) = (i64::from(cy), i64::from(ch));
                [cy - h, cy, cy + ch - h, cy + ch]
            })),
        threshold,
    );
    (x as i32, y as i32)
}

/// 兼容旧签名：全部候选按卡片四候选处理。
/// 调用方应改用 snap_position_typed 把显示器与卡片分开传，
/// 否则显示器外侧候选仍会触发。
#[cfg(test)]
pub fn snap_position(
    pos: (i32, i32),
    size: (i32, i32),
    candidates: &[(i32, i32, i32, i32)],
    threshold: i32,
) -> (i32, i32) {
    snap_position_typed(pos, size, &[], candidates, threshold)
}

/// 矩形相交面积（无相交为 0）。坐标 (x, y, w, h)，内部用 i64 防溢出。
fn overlap_area(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> i64 {
    let x = (i64::from(a.0) + i64::from(a.2)).min(i64::from(b.0) + i64::from(b.2))
        - i64::from(a.0).max(i64::from(b.0));
    let y = (i64::from(a.1) + i64::from(a.3)).min(i64::from(b.1) + i64::from(b.3))
        - i64::from(a.1).max(i64::from(b.1));
    if x > 0 && y > 0 {
        x * y
    } else {
        0
    }
}

/// 把窗口限制在某块显示器工作区内（至少标题区可见）；无显示器信息时原样返回。
/// 选屏：与窗口重叠面积最大的显示器；完全无重叠时选距窗口最近的一块。
/// 窗口大于工作区时左上角对齐工作区左上角。
pub fn clamp_to_work(pos: (i32, i32), size: (i32, i32), monitors: &[MonitorInfo]) -> (i32, i32) {
    let Some(first) = monitors.first() else {
        return pos;
    };
    let window = (pos.0, pos.1, size.0, size.1);
    let mut chosen = first;
    let mut best_overlap = overlap_area(window, first.rect);
    for m in &monitors[1..] {
        let overlap = overlap_area(window, m.rect);
        if overlap > best_overlap {
            best_overlap = overlap;
            chosen = m;
        }
    }
    if best_overlap == 0 {
        // 无重叠：按窗口左上角到各显示器矩形的距离选最近一块。
        let dist2 = |m: &MonitorInfo| {
            let dx = (i64::from(m.rect.0) - i64::from(pos.0))
                .max(i64::from(pos.0) - (i64::from(m.rect.0) + i64::from(m.rect.2)))
                .max(0);
            let dy = (i64::from(m.rect.1) - i64::from(pos.1))
                .max(i64::from(pos.1) - (i64::from(m.rect.1) + i64::from(m.rect.3)))
                .max(0);
            dx * dx + dy * dy
        };
        chosen = monitors.iter().min_by_key(|m| dist2(m)).unwrap_or(first);
    }
    let (wx, wy, ww, wh) = chosen.work;
    let x = if size.0 >= ww {
        wx
    } else {
        pos.0.clamp(wx, wx + ww - size.0)
    };
    let y = if size.1 >= wh {
        wy
    } else {
        pos.1.clamp(wy, wy + wh - size.1)
    };
    (x, y)
}

/// 主窗位置恢复三级回退（同名显示器 offset -> 绝对坐标在屏内 -> None）。
/// 与旧版一致（analysis-rust §5.2）：同名命中不校验偏移后是否仍在屏内，
/// 调用方如需限位再过一遍 clamp_to_work；绝对坐标判定为左闭右开。
pub fn resolve_main_position(state: &WindowState, monitors: &[MonitorInfo]) -> Option<(i32, i32)> {
    if monitors.is_empty() {
        return None;
    }
    if let Some(name) = &state.monitor_name {
        if let Some(m) = monitors.iter().find(|m| &m.name == name) {
            return Some((
                m.rect.0.saturating_add(state.offset_x),
                m.rect.1.saturating_add(state.offset_y),
            ));
        }
    }
    let inside = monitors.iter().any(|m| {
        state.x >= m.rect.0
            && state.x < m.rect.0 + m.rect.2
            && state.y >= m.rect.1
            && state.y < m.rect.1 + m.rect.3
    });
    inside.then_some((state.x, state.y))
}

/// 卡片窗位置恢复（同名显示器 offset -> 矩形相交用绝对坐标 -> 第一块显示器 +(32,32)）。
/// 与旧版一致（analysis-rust §5.3）：相交判定不要求左上角在屏内；
/// 无显示器返回 None（上层再退默认位置）。
pub fn resolve_widget_position(
    state: &WidgetState,
    monitors: &[MonitorInfo],
) -> Option<(i32, i32)> {
    let first = monitors.first()?;
    if let Some(name) = &state.monitor_name {
        if let Some(m) = monitors.iter().find(|m| &m.name == name) {
            return Some((
                m.rect.0.saturating_add(state.offset_x),
                m.rect.1.saturating_add(state.offset_y),
            ));
        }
    }
    let rect = (
        state.x,
        state.y,
        state.width.min(i32::MAX as u32) as i32,
        state.height.min(i32::MAX as u32) as i32,
    );
    if monitors.iter().any(|m| overlap_area(rect, m.rect) > 0) {
        return Some((state.x, state.y));
    }
    Some((
        first.rect.0.saturating_add(32),
        first.rect.1.saturating_add(32),
    ))
}

/// 托盘图标（Windows）。菜单：显示窗口 / 退出；左键松开显示主窗；
/// Explorer 重启（TaskbarCreated）后调用 reregister()。
#[cfg(windows)]
pub struct Tray {
    hwnd: isize,
    tooltip: String,
    added: bool,
}

#[cfg(windows)]
impl Tray {
    pub fn new(hwnd: isize, tooltip: &str) -> Result<Self, String> {
        let mut tray = Self {
            hwnd,
            tooltip: tooltip.to_string(),
            added: false,
        };
        if tray.notify(windows::Win32::UI::Shell::NIM_ADD) {
            tray.added = true;
            Ok(tray)
        } else {
            Err("Shell_NotifyIconW(NIM_ADD) failed".to_string())
        }
    }

    /// Explorer 重启后图标已消失，重新 NIM_ADD；若图标其实还在
    /// （误报重启），NIM_ADD 会失败，退回 NIM_MODIFY 刷新。
    pub fn reregister(&mut self) {
        use windows::Win32::UI::Shell::{NIM_ADD, NIM_MODIFY};
        if self.notify(NIM_ADD) || self.notify(NIM_MODIFY) {
            self.added = true;
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            self.notify(windows::Win32::UI::Shell::NIM_DELETE);
            self.added = false;
        }
    }

    fn notify(&self, message: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) -> bool {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::Shell::{
            Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NOTIFYICONDATAW,
        };
        use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_APPLICATION};

        // SAFETY: NOTIFYICONDATAW 为纯数据结构，零初始化后逐字段填。
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = HWND(self.hwnd as *mut core::ffi::c_void);
        data.uID = 1;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_APP_TRAY;
        // 优先用嵌入的 app.ico 资源（id 1，见 native/app.rc，多尺寸由系统
        // 按 DPI 选）；资源缺失（开发构建未嵌）回退系统图标。
        data.hIcon = unsafe {
            let module = GetModuleHandleW(None).ok();
            let instance = module.map(|m| HINSTANCE(m.0));
            LoadIconW(instance, PCWSTR(1 as *const u16))
                .or_else(|_| LoadIconW(None, IDI_APPLICATION))
                .unwrap_or_default()
        };
        // szTip 128 个 u16，截断到 127 字符留 NUL。
        for (dst, src) in data
            .szTip
            .iter_mut()
            .zip(self.tooltip.encode_utf16().take(127))
        {
            *dst = src;
        }
        unsafe { Shell_NotifyIconW(message, &data) }.as_bool()
    }
}

#[cfg(windows)]
impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(name: &str, rect: (i32, i32, i32, i32), primary: bool) -> MonitorInfo {
        MonitorInfo {
            name: name.to_string(),
            rect,
            work: rect,
            scale: 1.0,
            primary,
        }
    }

    // 主屏 1920x1080 在原点，副屏在其左侧（负坐标），第三块在右侧。
    fn screens() -> Vec<MonitorInfo> {
        vec![
            mon(r"\\.\DISPLAY1", (0, 0, 1920, 1080), true),
            mon(r"\\.\DISPLAY2", (-1920, 0, 1920, 1080), false),
            mon(r"\\.\DISPLAY3", (1920, -200, 2560, 1440), false),
        ]
    }

    #[test]
    fn snap_to_display_edges() {
        let cands = [(0, 0, 1920, 1080)];
        // 靠近左/上边吸到 0；靠近右/下边吸到右-宽、下-高。
        assert_eq!(snap_position((10, 8), (300, 400), &cands, 18), (0, 0));
        assert_eq!(
            snap_position((1610, 672), (300, 400), &cands, 18),
            (1620, 680)
        );
    }

    #[test]
    fn snap_to_other_window_adjacency_and_alignment() {
        let cands = [(500, 300, 300, 400)];
        // 贴对方右边（x=800）与上边对齐（y=300）。
        assert_eq!(
            snap_position((792, 308), (280, 200), &cands, 18),
            (800, 300)
        );
        // 贴对方左边（x=500-280=220）与下边对齐（y=700-200=500）。
        assert_eq!(
            snap_position((228, 492), (280, 200), &cands, 18),
            (220, 500)
        );
    }

    #[test]
    fn snap_beyond_threshold_and_exact_threshold() {
        let cands = [(0, 0, 1920, 1080)];
        assert_eq!(snap_position((19, 500), (300, 400), &cands, 18), (19, 500));
        // 距离恰等于阈值也吸（旧版 ≤ 阈值）。
        assert_eq!(snap_position((18, 500), (300, 400), &cands, 18), (0, 500));
    }

    #[test]
    fn snap_negative_coordinates() {
        let cands = [(-1920, 0, 1920, 1080)];
        assert_eq!(
            snap_position((-1912, 10), (300, 400), &cands, 18),
            (-1920, 0)
        );
        // 副屏右缘与主屏左缘重合处：吸到 -300（右-宽）。
        assert_eq!(
            snap_position((-308, 500), (300, 400), &cands, 18),
            (-300, 500)
        );
    }

    #[test]
    fn snap_axes_independent_and_nearest_wins() {
        // x 在两个候选之间取最近，y 超阈值不动。
        let cands = [(0, 0, 1000, 800), (1020, 0, 1000, 800)];
        assert_eq!(
            snap_position((1005, 350), (200, 200), &cands, 18),
            (1000, 350)
        );
        assert_eq!(
            snap_position((1012, 350), (200, 200), &cands, 18),
            (1020, 350)
        );
    }

    #[test]
    fn snap_typed_monitor_inner_only_card_four() {
        let monitor = [(0, 0, 1920, 1080)];
        // 窗口探出左屏外、距显示器外侧候选（-300）仅 8：不吸（内侧 only）。
        assert_eq!(
            snap_position_typed((-308, 500), (300, 400), &monitor, &[], 18),
            (-308, 500)
        );
        // 同一矩形作为卡片候选：四候选含外侧贴边，吸到 -300。
        assert_eq!(
            snap_position_typed((-308, 500), (300, 400), &[], &monitor, 18),
            (-300, 500)
        );
        // 显示器内侧照常吸：左缘与右-宽。
        assert_eq!(
            snap_position_typed((10, 8), (300, 400), &monitor, &[], 18),
            (0, 0)
        );
        assert_eq!(
            snap_position_typed((1610, 672), (300, 400), &monitor, &[], 18),
            (1620, 680)
        );
    }

    #[test]
    fn clamp_inside_and_offscreen() {
        let screens = screens();
        assert_eq!(clamp_to_work((100, 100), (300, 400), &screens), (100, 100));
        // 主屏右下探出但与 DISPLAY3 重叠更多：按重叠最大的 DISPLAY3 限位。
        assert_eq!(
            clamp_to_work((1800, 900), (300, 400), &screens),
            (1920, 840)
        );
        // 完全在屏外右下方：选距左上角最近的 DISPLAY3 并拉回其工作区。
        assert_eq!(
            clamp_to_work((9000, 9000), (300, 400), &screens),
            (4180, 840)
        );
    }

    #[test]
    fn clamp_on_negative_monitor_and_oversize() {
        let mut screens = screens();
        screens[1].work = (-1920, 0, 1920, 1040); // 副屏任务栏占 40
                                                  // 窗口大半在副屏：按副屏工作区限位，底部贴工作区下沿。
        assert_eq!(
            clamp_to_work((-1800, 800), (300, 400), &screens),
            (-1800, 640)
        );
        // 窗口比工作区还大：左上角对齐工作区左上角。
        assert_eq!(clamp_to_work((50, 50), (3000, 2000), &screens), (0, 0));
    }

    #[test]
    fn clamp_without_monitors_returns_pos() {
        assert_eq!(clamp_to_work((-500, 700), (300, 400), &[]), (-500, 700));
    }

    #[test]
    fn resolve_main_same_name_offset_after_monitor_moved() {
        // DISPLAY2 原在左侧，现挪到主屏上方：offset 跟着新原点走。
        let screens = vec![
            mon(r"\\.\DISPLAY1", (0, 0, 1920, 1080), true),
            mon(r"\\.\DISPLAY2", (0, -1080, 1920, 1080), false),
        ];
        let state = WindowState {
            x: -1800,
            y: 100,
            width: 0,
            height: 0,
            monitor_name: Some(r"\\.\DISPLAY2".to_string()),
            offset_x: 120,
            offset_y: 100,
        };
        assert_eq!(resolve_main_position(&state, &screens), Some((120, -980)));
    }

    #[test]
    fn resolve_main_absolute_fallback_and_outside() {
        let screens = screens();
        let mut state = WindowState {
            x: -100,
            y: 50,
            width: 0,
            height: 0,
            monitor_name: Some(r"\\.\DISPLAY9".to_string()), // 已拔掉
            offset_x: 0,
            offset_y: 0,
        };
        // 绝对坐标落在副屏（负坐标）内：用绝对坐标。
        assert_eq!(resolve_main_position(&state, &screens), Some((-100, 50)));
        // 坐标在所有屏外：None（系统默认位置）。
        state.x = 9000;
        assert_eq!(resolve_main_position(&state, &screens), None);
        // 右开边界：x=1920 不在主屏内，但在 DISPLAY3 内（y 须落在 -200..1240）。
        state.x = 1920;
        state.y = 0;
        assert_eq!(resolve_main_position(&state, &screens), Some((1920, 0)));
        assert!(resolve_main_position(&state, &[]).is_none());
    }

    #[test]
    fn resolve_widget_same_name_offset() {
        let screens = screens();
        let mut state = WidgetState::new(0, 0, 360, 220);
        state.monitor_name = Some(r"\\.\DISPLAY3".to_string());
        state.offset_x = 100;
        state.offset_y = 50;
        assert_eq!(
            resolve_widget_position(&state, &screens),
            Some((2020, -150))
        );
    }

    #[test]
    fn resolve_widget_intersecting_rect_uses_absolute() {
        let screens = screens();
        // 左上角在屏外、矩形与主屏相交：仍用绝对坐标（与主窗判定不同）。
        let state = WidgetState::new(-200, 100, 360, 220);
        assert_eq!(resolve_widget_position(&state, &screens), Some((-200, 100)));
        // 仅与主屏底边相切（零面积）不算相交：落到第一块屏 +(32,32)。
        let state = WidgetState::new(100, 1080, 360, 220);
        assert_eq!(resolve_widget_position(&state, &screens), Some((32, 32)));
    }

    #[test]
    fn resolve_widget_fallback_first_monitor_and_empty() {
        let screens = screens();
        let state = WidgetState::new(9000, 9000, 360, 220);
        assert_eq!(resolve_widget_position(&state, &screens), Some((32, 32)));
        assert!(resolve_widget_position(&state, &[]).is_none());
    }

    #[test]
    fn resolve_same_name_monitors_first_match_wins() {
        // 两块同名显示器（克隆/驱动怪癖）：取枚举序第一块的原点。
        let screens = vec![
            mon(r"\\.\DISPLAY1", (0, 0, 1920, 1080), true),
            mon(r"\\.\DISPLAY1", (1920, 0, 1920, 1080), false),
        ];
        let state = WindowState {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            monitor_name: Some(r"\\.\DISPLAY1".to_string()),
            offset_x: 10,
            offset_y: 20,
        };
        assert_eq!(resolve_main_position(&state, &screens), Some((10, 20)));
        let mut widget = WidgetState::new(0, 0, 360, 220);
        widget.monitor_name = Some(r"\\.\DISPLAY1".to_string());
        widget.offset_x = 10;
        widget.offset_y = 20;
        assert_eq!(resolve_widget_position(&widget, &screens), Some((10, 20)));
    }
}
