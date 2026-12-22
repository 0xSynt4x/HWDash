//! 设置界面（第 2 波 C 线）：自绘控件逻辑 + 草稿/预览/保存/取消状态机。
//! 文本输入字段由 app 层用原生 EDIT 子窗口承载，本模块只管布局/绘制/命中/状态。
//! 签名冻结（见 docs/migration/contracts.md）。
use crate::contract::{RectF, Settings};
use crate::render::Renderer;

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    None,
    /// 草稿变化，主面板立即预览。
    Preview(Settings),
    Save(Settings),
    Cancel,
}

/// 城市预设：(location_name, province, city, latitude, longitude)
pub const CITY_PRESETS: &[(&str, &str, &str, f64, f64)] = &[];

pub struct SettingsUi {
    _private: (),
}

impl SettingsUi {
    pub fn new(current: &Settings) -> Self {
        let _ = current;
        unimplemented!()
    }
    pub fn draft(&self) -> &Settings {
        unimplemented!()
    }
    pub fn draw(&mut self, renderer: &mut Renderer, rect: RectF) {
        let _ = (renderer, rect);
        unimplemented!()
    }
    pub fn on_click(&mut self, x: f32, y: f32) -> SettingsAction {
        let _ = (x, y);
        unimplemented!()
    }
    pub fn on_drag(&mut self, x: f32, y: f32) -> SettingsAction {
        let _ = (x, y);
        unimplemented!()
    }
    /// key 为虚拟键码（VK_*）；Esc=取消，Tab=切换焦点。
    pub fn on_key(&mut self, key: u32) -> SettingsAction {
        let _ = key;
        unimplemented!()
    }
    /// 原生 EDIT 字段回填：field 为字段标识（cpu_name/gpu_name/network_name/
    /// weather_province/weather_city/hex_cpu/hex_gpu/hex_system/hex_frames/hex_history）。
    pub fn set_text_field(&mut self, field: &str, value: &str) -> SettingsAction {
        let _ = (field, value);
        unimplemented!()
    }
    /// 需要 app 层放置原生 EDIT 的字段及其矩形（逻辑像素，相对设置窗口客户区）。
    pub fn text_fields(&self, rect: RectF) -> Vec<(&'static str, RectF, String)> {
        let _ = rect;
        unimplemented!()
    }
}
