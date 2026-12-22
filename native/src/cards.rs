//! 卡片绘制（第 2 波 A 线）：主题、布局、全部监控卡片。只读 AppState，只管画。
//! 签名冻结（见 docs/migration/contracts.md）。
use crate::contract::{AppState, CardKind, Color, RectF, Settings};
use crate::render::Renderer;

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

pub fn theme_for(settings: &Settings) -> Theme {
    let _ = settings;
    unimplemented!()
}

/// 主窗口内各卡片矩形（逻辑像素，含标题栏区之外的卡片区），供绘制与命中测试共用。
/// size 为窗口逻辑尺寸（已除以 zoom 的画布尺寸）。
pub fn main_card_rects(state: &AppState, size: (f32, f32)) -> Vec<(CardKind, RectF)> {
    let _ = (state, size);
    unimplemented!()
}

/// 绘制整个主面板（背景、标题/天气/时钟、状态灯、全部未分离卡片）。
pub fn draw_main(renderer: &mut Renderer, state: &AppState, size: (f32, f32)) {
    let _ = (renderer, state, size);
    unimplemented!()
}

/// 在 rect 内绘制单张卡片（独立卡片窗口与主面板共用）。
pub fn draw_card(renderer: &mut Renderer, state: &AppState, kind: CardKind, rect: RectF) {
    let _ = (renderer, state, kind, rect);
    unimplemented!()
}
