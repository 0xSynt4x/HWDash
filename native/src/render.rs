//! 渲染层（A 线）：D3D11 -> DXGI 交换链（composition）-> Direct2D/DirectWrite
//! -> DirectComposition。坐标为逻辑像素，Renderer 内部按 scale 做变换。
//! 签名冻结（见 docs/migration/contracts.md）。
use crate::contract::{Color, RectF};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign { Left, Center, Right }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFamily { Ui, Mono, Digital }

#[derive(Debug, Clone, Copy)]
pub struct TextStyle {
    pub size: f32,
    pub color: Color,
    pub bold: bool,
    pub align: TextAlign,
    pub family: FontFamily,
}
impl TextStyle {
    pub fn new(size: f32, color: Color) -> Self {
        Self { size, color, bold: false, align: TextAlign::Left, family: FontFamily::Ui }
    }
    pub fn bold(mut self) -> Self { self.bold = true; self }
    pub fn align(mut self, align: TextAlign) -> Self { self.align = align; self }
    pub fn family(mut self, family: FontFamily) -> Self { self.family = family; self }
}

#[derive(Debug)]
pub enum RenderError {
    DeviceLost,
    Other(String),
}
impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::DeviceLost => write!(f, "graphics device lost"),
            RenderError::Other(s) => write!(f, "{s}"),
        }
    }
}

pub struct Renderer { _private: () }

impl Renderer {
    /// hwnd 为 isize 形式的 HWND。无 GPU 时回退 WARP，保证能启动。
    pub fn new(hwnd: isize) -> Result<Self, String> { let _ = hwnd; unimplemented!() }
    /// 交换链尺寸（物理像素）。
    pub fn resize(&mut self, width: u32, height: u32) { let _ = (width, height); unimplemented!() }
    /// 逻辑->物理缩放（DPI scale × zoom），begin 前设置。
    pub fn set_scale(&mut self, scale: f32) { let _ = scale; unimplemented!() }
    pub fn begin(&mut self, clear: Color) { let _ = clear; unimplemented!() }
    /// Present；设备丢失返回 Err(DeviceLost)，调用方重建 Renderer。
    pub fn end(&mut self) -> Result<(), RenderError> { unimplemented!() }
    pub fn fill_rounded(&mut self, rect: RectF, radius: f32, color: Color) { let _ = (rect, radius, color); unimplemented!() }
    pub fn stroke_rounded(&mut self, rect: RectF, radius: f32, color: Color, width: f32) { let _ = (rect, radius, color, width); unimplemented!() }
    pub fn fill_rect(&mut self, rect: RectF, color: Color) { let _ = (rect, color); unimplemented!() }
    pub fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, width: f32) { let _ = (x1, y1, x2, y2, color, width); unimplemented!() }
    pub fn circle(&mut self, cx: f32, cy: f32, radius: f32, fill: Option<Color>, stroke: Option<(Color, f32)>) { let _ = (cx, cy, radius, fill, stroke); unimplemented!() }
    /// 折线；fill 为 Some 时以 baseline_y 为底填充（渐变或纯色由实现决定，alpha 渐隐）。
    pub fn polyline(&mut self, points: &[(f32, f32)], color: Color, width: f32, fill: Option<Color>, baseline_y: Option<f32>) {
        let _ = (points, color, width, fill, baseline_y);
        unimplemented!()
    }
    /// 在 rect 内按 align 水平对齐、垂直居中绘制单行文本（超出裁剪/省略由实现处理）。
    pub fn text(&mut self, rect: RectF, s: &str, style: &TextStyle) { let _ = (rect, s, style); unimplemented!() }
    pub fn measure_text(&mut self, s: &str, style: &TextStyle) -> (f32, f32) { let _ = (s, style); unimplemented!() }
}
