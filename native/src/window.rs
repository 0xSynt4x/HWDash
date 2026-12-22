//! 窗口系统辅助（第 1/2 波 B 线）：显示器枚举、吸附/限位几何、托盘。
//! 纯几何函数须带单元测试且可在非 Windows 上编译；Win32 部分 cfg(windows)。
use crate::contract::{WidgetState, WindowState};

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

pub fn monitors() -> Vec<MonitorInfo> { unimplemented!() }

/// 吸附：pos 为窗口左上角物理坐标，size 为窗口物理尺寸，
/// candidates 为候选矩形（显示器全矩形 + 其他卡片窗），threshold 物理像素。
/// 返回吸附后的左上角（与旧版规则一致：见 analysis-rust §3.4）。
pub fn snap_position(pos: (i32, i32), size: (i32, i32), candidates: &[(i32, i32, i32, i32)], threshold: i32) -> (i32, i32) {
    let _ = (pos, size, candidates, threshold);
    unimplemented!()
}

/// 把窗口限制在某块显示器工作区内（至少标题区可见）；无显示器信息时原样返回。
pub fn clamp_to_work(pos: (i32, i32), size: (i32, i32), monitors: &[MonitorInfo]) -> (i32, i32) {
    let _ = (pos, size, monitors);
    unimplemented!()
}

/// 主窗位置恢复三级回退（同名显示器 offset -> 绝对坐标在屏内 -> None）。
pub fn resolve_main_position(state: &WindowState, monitors: &[MonitorInfo]) -> Option<(i32, i32)> {
    let _ = (state, monitors);
    unimplemented!()
}

/// 卡片窗位置恢复（同名显示器 offset -> 矩形相交用绝对坐标 -> 第一块显示器 +(32,32)）。
pub fn resolve_widget_position(state: &WidgetState, monitors: &[MonitorInfo]) -> Option<(i32, i32)> {
    let _ = (state, monitors);
    unimplemented!()
}

/// 托盘图标（Windows）。菜单：显示窗口 / 退出；左键松开显示主窗；
/// Explorer 重启（TaskbarCreated）后调用 reregister()。
#[cfg(windows)]
pub struct Tray { _private: () }
#[cfg(windows)]
impl Tray {
    pub fn new(hwnd: isize, tooltip: &str) -> Result<Self, String> { let _ = (hwnd, tooltip); unimplemented!() }
    pub fn reregister(&mut self) { unimplemented!() }
    pub fn remove(&mut self) { unimplemented!() }
}
#[cfg(windows)]
impl Drop for Tray {
    fn drop(&mut self) {}
}
