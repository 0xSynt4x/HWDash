//! 渲染层（A 线）：D3D11 -> DXGI 交换链（composition）-> Direct2D/DirectWrite
//! -> DirectComposition。坐标为逻辑像素，Renderer 内部按 scale 做变换。
//! 签名冻结（见 docs/migration/contracts.md）。
//!
//! 设备丢失（驱动更新/显卡重置/远程桌面切换）时 `end()` 返回
//! `RenderError::DeviceLost`，调用方丢弃整个 Renderer 并重建；画刷等
//! 设备相关资源随 Renderer 一起丢弃，文本格式缓存同理（重建成本可忽略）。
//! 非 Windows 平台提供同签名空实现（`new` 返回 Err），保证 Linux 可编译/测试。
use crate::contract::{Color, RectF};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFamily {
    Ui,
    Mono,
    Digital,
}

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
        Self {
            size,
            color,
            bold: false,
            align: TextAlign::Left,
            family: FontFamily::Ui,
        }
    }
    pub fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub fn align(mut self, align: TextAlign) -> Self {
        self.align = align;
        self
    }
    pub fn family(mut self, family: FontFamily) -> Self {
        self.family = family;
        self
    }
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

#[cfg(windows)]
mod imp {
    use super::{Color, FontFamily, RectF, RenderError, TextAlign, TextStyle};
    use std::collections::HashMap;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, RECT};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
        D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
        D2D_RECT_F,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Bitmap1, ID2D1Brush, ID2D1Device, ID2D1DeviceContext,
        ID2D1Factory1, ID2D1Geometry, ID2D1Image, ID2D1Layer, ID2D1SolidColorBrush,
        ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
        D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1, D2D1_ROUNDED_RECT,
        D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    };
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat,
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
        DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGIOutput, IDXGISurface, IDXGISwapChain1,
        DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_DRIVER_INTERNAL_ERROR, DXGI_PRESENT, DXGI_SCALING_STRETCH,
        DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

    use windows_numerics::{Matrix3x2, Vector2};

    fn v2(x: f32, y: f32) -> Vector2 {
        Vector2 { X: x, Y: y }
    }
    fn v2_slice(points: &[[f32; 2]]) -> Vec<Vector2> {
        points.iter().map(|p| v2(p[0], p[1])).collect()
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn color_f(c: Color) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: c.r.clamp(0.0, 1.0),
            g: c.g.clamp(0.0, 1.0),
            b: c.b.clamp(0.0, 1.0),
            a: c.a.clamp(0.0, 1.0),
        }
    }

    fn rect_f(r: RectF) -> D2D_RECT_F {
        D2D_RECT_F {
            left: r.x,
            top: r.y,
            right: r.right(),
            bottom: r.bottom(),
        }
    }

    fn is_device_lost(hr: windows::core::HRESULT) -> bool {
        hr == D2DERR_RECREATE_TARGET
            || hr == DXGI_ERROR_DEVICE_REMOVED
            || hr == DXGI_ERROR_DEVICE_RESET
            || hr == DXGI_ERROR_DEVICE_HUNG
            || hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR
    }

    /// 一次 push_clip_rounded 的实际实现，pop 时按种配对清理。
    enum ClipEntry {
        /// 持有 layer 引用直到 pop（字段本身不读）。
        #[allow(dead_code)]
        Layer(ID2D1Layer),
        AxisAligned,
        /// 未在绘制中/参数无效时的占位，保证 push/pop 次数配对。
        None,
    }

    /// 把交换链 backbuffer 绑为 D2D 绘制目标，返回目标位图（须持有，
    /// resize 前先 SetTarget(None) 并释放它，ResizeBuffers 才能成功）。
    fn bind_target(
        ctx: &ID2D1DeviceContext,
        swapchain: &IDXGISwapChain1,
    ) -> windows::core::Result<ID2D1Bitmap1> {
        let surface: IDXGISurface = unsafe { swapchain.GetBuffer(0)? };
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let bitmap = unsafe { ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))? };
        unsafe { ctx.SetTarget(&bitmap) };
        Ok(bitmap)
    }

    pub struct Renderer {
        // 字段声明序即 drop 序：先释放设备相关资源（画刷/目标位图），
        // 再上下文/设备，最后交换链与 D3D 设备。
        brushes: HashMap<u32, ID2D1SolidColorBrush>,
        formats: HashMap<(u8, bool, i32), IDWriteTextFormat>,
        target: Option<ID2D1Bitmap1>,
        ctx: ID2D1DeviceContext,
        _d2d_device: ID2D1Device,
        d2d_factory: ID2D1Factory1,
        dwrite: IDWriteFactory,
        _visual: IDCompositionVisual,
        _comp_target: IDCompositionTarget,
        comp: IDCompositionDevice,
        swapchain: IDXGISwapChain1,
        _dxgi_device: IDXGIDevice,
        _d3d_device: ID3D11Device,
        width: u32,
        height: u32,
        scale: f32,
        drawing: bool,
        device_lost: bool,
        clips: Vec<ClipEntry>,
    }

    impl Renderer {
        /// hwnd 为 isize 形式的 HWND。硬件链任一步失败则整链回退 WARP
        /// （软件光栅，保证能启动），而不是只在 D3D11CreateDevice 一步回退。
        pub fn new(hwnd: isize) -> Result<Self, String> {
            match Self::try_new(hwnd, D3D_DRIVER_TYPE_HARDWARE) {
                Ok(renderer) => Ok(renderer),
                Err(hardware_err) => Self::try_new(hwnd, D3D_DRIVER_TYPE_WARP)
                    .map_err(|warp_err| format!("hardware: {hardware_err}; WARP: {warp_err}")),
            }
        }

        fn try_new(hwnd: isize, driver: D3D_DRIVER_TYPE) -> Result<Self, String> {
            let hwnd = HWND(hwnd as *mut core::ffi::c_void);
            let (width, height) = unsafe {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                (
                    (rc.right - rc.left).max(1) as u32,
                    (rc.bottom - rc.top).max(1) as u32,
                )
            };

            let mut dev: Option<ID3D11Device> = None;
            unsafe {
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    driver,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    None,
                )
            }
            .map_err(|e| e.to_string())?;
            let d3d_device =
                dev.ok_or_else(|| "D3D11CreateDevice returned no device".to_string())?;
            let dxgi_device: IDXGIDevice = d3d_device.cast().map_err(|e| e.to_string())?;

            // 交换链（composition 用，预乘 alpha 逐像素透明）。
            let factory: IDXGIFactory2 = unsafe {
                dxgi_device
                    .GetAdapter()
                    .and_then(|adapter| adapter.GetParent::<IDXGIFactory2>())
                    .map_err(|e| e.to_string())?
            };
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swapchain = unsafe {
                factory
                    .CreateSwapChainForComposition(&d3d_device, &desc, None::<&IDXGIOutput>)
                    .map_err(|e| e.to_string())?
            };

            // Direct2D 设备/上下文 + backbuffer 目标。
            let d2d_factory: ID2D1Factory1 = unsafe {
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| e.to_string())?
            };
            let d2d_device = unsafe {
                d2d_factory
                    .CreateDevice(&dxgi_device)
                    .map_err(|e| e.to_string())?
            };
            let ctx = unsafe {
                d2d_device
                    .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                    .map_err(|e| e.to_string())?
            };
            // 透明底上 ClearType 会出脏边，固定灰度抗锯齿。
            unsafe { ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE) };
            let target = bind_target(&ctx, &swapchain).map_err(|e| e.to_string())?;

            let dwrite: IDWriteFactory = unsafe {
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(|e| e.to_string())?
            };

            // DirectComposition：visual 绑交换链，挂到窗口（非置顶）。
            let comp: IDCompositionDevice =
                unsafe { DCompositionCreateDevice(&dxgi_device).map_err(|e| e.to_string())? };
            let comp_target = unsafe {
                comp.CreateTargetForHwnd(hwnd, false)
                    .map_err(|e| e.to_string())?
            };
            let visual = match unsafe { comp.CreateVisual() } {
                Ok(visual) => visual,
                Err(e) => {
                    // 回退 WARP 前显式释放已建的 DComp target，
                    // 否则同一 hwnd 再 CreateTargetForHwnd 可能失败。
                    drop(comp_target);
                    drop(comp);
                    return Err(e.to_string());
                }
            };
            let setup = unsafe {
                visual
                    .SetContent(&swapchain)
                    .and_then(|()| comp_target.SetRoot(&visual))
                    .and_then(|()| comp.Commit())
            };
            if let Err(e) = setup {
                // 已挂根时先摘根并提交，再按 visual -> target -> device
                // 顺序显式 drop，确保 WARP 整链重建时 hwnd 无残留 target。
                unsafe {
                    let _ = comp_target.SetRoot(None::<&IDCompositionVisual>);
                    let _ = comp.Commit();
                }
                drop(visual);
                drop(comp_target);
                drop(comp);
                return Err(e.to_string());
            }

            Ok(Self {
                brushes: HashMap::new(),
                formats: HashMap::new(),
                target: Some(target),
                ctx,
                _d2d_device: d2d_device,
                d2d_factory,
                dwrite,
                _visual: visual,
                _comp_target: comp_target,
                comp,
                swapchain,
                _dxgi_device: dxgi_device,
                _d3d_device: d3d_device,
                width,
                height,
                scale: 1.0,
                drawing: false,
                device_lost: false,
                clips: Vec::new(),
            })
        }

        /// 交换链尺寸（物理像素）。失败（多为设备丢失）不 panic，
        /// 置 device_lost 标志，由下一次 `end()` 以 DeviceLost 上报。
        pub fn resize(&mut self, width: u32, height: u32) {
            if width == 0 || height == 0 || (width == self.width && height == self.height) {
                return;
            }
            if self.device_lost {
                return;
            }
            unsafe { self.ctx.SetTarget(None::<&ID2D1Image>) };
            self.target = None;
            // BufferCount=0 表示保持现有 buffer 数（2）。
            let r = unsafe {
                self.swapchain.ResizeBuffers(
                    0,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG::default(),
                )
            };
            match r.and_then(|()| bind_target(&self.ctx, &self.swapchain)) {
                Ok(bitmap) => {
                    self.target = Some(bitmap);
                    self.width = width;
                    self.height = height;
                    // 交换链尺寸变化后需 Commit 通知合成器。
                    let _ = unsafe { self.comp.Commit() };
                }
                Err(_) => self.device_lost = true,
            }
        }

        /// 逻辑->物理缩放（DPI scale × zoom），begin 前设置。
        pub fn set_scale(&mut self, scale: f32) {
            self.scale = if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            };
        }

        /// 圆角矩形裁剪（layer + 圆角几何 mask）。创建失败时退化为
        /// 轴对齐裁剪近似。每次 push 都入栈一项（哪怕未在绘制中），
        /// pop_clip / end 保证配对清理，不会把裁剪泄漏到下一帧。
        pub fn push_clip_rounded(&mut self, rect: RectF, radius: f32) {
            if self.device_lost || !self.drawing || rect.w <= 0.0 || rect.h <= 0.0 {
                self.clips.push(ClipEntry::None);
                return;
            }
            let r = radius.clamp(0.0, rect.w.min(rect.h) / 2.0);
            let rounded = D2D1_ROUNDED_RECT {
                rect: rect_f(rect),
                radiusX: r,
                radiusY: r,
            };
            let geometry = unsafe { self.d2d_factory.CreateRoundedRectangleGeometry(&rounded) }
                .and_then(|g| g.cast::<ID2D1Geometry>());
            let layer = unsafe { self.ctx.CreateLayer(None) };
            if let (Ok(geometry), Ok(layer)) = (geometry, layer) {
                let mut params = D2D1_LAYER_PARAMETERS1 {
                    contentBounds: rect_f(rect),
                    geometricMask: std::mem::ManuallyDrop::new(Some(geometry)),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Matrix3x2::identity(),
                    opacity: 1.0,
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                };
                unsafe {
                    self.ctx.PushLayer(&params, &layer);
                    // PushLayer 已 AddRef mask，释放本处持有的引用。
                    std::mem::ManuallyDrop::drop(&mut params.geometricMask);
                }
                self.clips.push(ClipEntry::Layer(layer));
            } else {
                unsafe {
                    self.ctx
                        .PushAxisAlignedClip(&rect_f(rect), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE)
                };
                self.clips.push(ClipEntry::AxisAligned);
            }
        }

        pub fn pop_clip(&mut self) {
            let Some(entry) = self.clips.pop() else {
                return;
            };
            if !self.drawing {
                return;
            }
            match entry {
                ClipEntry::Layer(_) => unsafe { self.ctx.PopLayer() },
                ClipEntry::AxisAligned => unsafe { self.ctx.PopAxisAlignedClip() },
                ClipEntry::None => {}
            }
        }

        fn clear_clips(&mut self) {
            while !self.clips.is_empty() {
                self.pop_clip();
            }
        }

        pub fn begin(&mut self, clear: Color) {
            if self.device_lost || self.drawing {
                return;
            }
            // 上一帧若异常未走完 end，这里兜底清掉残留裁剪记录
            // （此时未在绘制中，pop 只丢弃记录、不调 D2D）。
            self.clear_clips();
            unsafe {
                self.ctx.BeginDraw();
                let s = self.scale;
                let m = Matrix3x2 {
                    M11: s,
                    M12: 0.0,
                    M21: 0.0,
                    M22: s,
                    M31: 0.0,
                    M32: 0.0,
                };
                self.ctx.SetTransform(&m);
                // 预乘 alpha 目标：Clear 颜色须先乘 alpha。
                let a = clear.a.clamp(0.0, 1.0);
                let c = D2D1_COLOR_F {
                    r: clear.r.clamp(0.0, 1.0) * a,
                    g: clear.g.clamp(0.0, 1.0) * a,
                    b: clear.b.clamp(0.0, 1.0) * a,
                    a,
                };
                self.ctx.Clear(Some(&c));
            }
            self.drawing = true;
        }

        /// Present；设备丢失返回 Err(DeviceLost)，调用方重建 Renderer。
        pub fn end(&mut self) -> Result<(), RenderError> {
            if self.device_lost {
                self.drawing = false;
                self.clear_clips();
                return Err(RenderError::DeviceLost);
            }
            if self.drawing {
                // 调用方漏 pop 时在此配对清理，裁剪不跨帧泄漏。
                self.clear_clips();
                self.drawing = false;
                // EndDraw 失败一律按设备丢失上报：重建整个 Renderer
                // 成本低，不必区分具体错误码（已知丢失码见 is_device_lost）。
                if let Err(e) = unsafe { self.ctx.EndDraw(None, None) } {
                    let _known_lost = is_device_lost(e.code());
                    self.device_lost = true;
                    return Err(RenderError::DeviceLost);
                }
            }
            // SyncInterval=0：数据 2Hz 刷新，不等 vsync，避免拖动/多窗口
            // 时 Present 阻塞消息循环。
            let hr = unsafe { self.swapchain.Present(0, DXGI_PRESENT::default()) };
            if hr.is_err() {
                let _known_lost = is_device_lost(hr);
                self.device_lost = true;
                Err(RenderError::DeviceLost)
            } else {
                Ok(())
            }
        }

        fn brush(&mut self, color: Color) -> Option<ID2D1SolidColorBrush> {
            let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
            let key = (q(color.r) << 24) | (q(color.g) << 16) | (q(color.b) << 8) | q(color.a);
            if let Some(b) = self.brushes.get(&key) {
                return Some(b.clone());
            }
            // 缓存上限：颜色组合（主题/alpha 渐变）长期运行可能无限增长，
            // 超 256 清空重建（当前帧画刷随即重新创建，成本可忽略）。
            if self.brushes.len() > 256 {
                self.brushes.clear();
            }
            // 画刷颜色用直通 alpha，Direct2D 内部做预乘。
            let brush = unsafe { self.ctx.CreateSolidColorBrush(&color_f(color), None) }.ok()?;
            self.brushes.insert(key, brush.clone());
            Some(brush)
        }

        pub fn fill_rounded(&mut self, rect: RectF, radius: f32, color: Color) {
            if self.device_lost || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                let r = radius.clamp(0.0, (rect.w.min(rect.h)) / 2.0);
                let rr = D2D1_ROUNDED_RECT {
                    rect: rect_f(rect),
                    radiusX: r,
                    radiusY: r,
                };
                unsafe { self.ctx.FillRoundedRectangle(&rr, &brush) };
            }
        }

        pub fn stroke_rounded(&mut self, rect: RectF, radius: f32, color: Color, width: f32) {
            if self.device_lost || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                let r = radius.clamp(0.0, (rect.w.min(rect.h)) / 2.0);
                let rr = D2D1_ROUNDED_RECT {
                    rect: rect_f(rect),
                    radiusX: r,
                    radiusY: r,
                };
                unsafe {
                    self.ctx.DrawRoundedRectangle(
                        &rr,
                        &brush,
                        width.max(0.0),
                        None::<&ID2D1StrokeStyle>,
                    )
                };
            }
        }

        // 冻结签名保留（当前调用方改用 fill_rounded）。
        #[allow(dead_code)]
        pub fn fill_rect(&mut self, rect: RectF, color: Color) {
            if self.device_lost || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                unsafe { self.ctx.FillRectangle(&rect_f(rect), &brush) };
            }
        }

        pub fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, width: f32) {
            if self.device_lost || color.a <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                unsafe {
                    self.ctx.DrawLine(
                        v2(x1, y1),
                        v2(x2, y2),
                        &brush,
                        width.max(0.0),
                        None::<&ID2D1StrokeStyle>,
                    )
                };
            }
        }

        pub fn circle(
            &mut self,
            cx: f32,
            cy: f32,
            radius: f32,
            fill: Option<Color>,
            stroke: Option<(Color, f32)>,
        ) {
            if self.device_lost || radius <= 0.0 {
                return;
            }
            let ellipse = D2D1_ELLIPSE {
                point: v2(cx, cy),
                radiusX: radius,
                radiusY: radius,
            };
            if let Some(color) = fill.filter(|c| c.a > 0.0) {
                if let Some(brush) = self.brush(color) {
                    unsafe { self.ctx.FillEllipse(&ellipse, &brush) };
                }
            }
            if let Some((color, width)) = stroke.filter(|(c, _)| c.a > 0.0) {
                if let Some(brush) = self.brush(color) {
                    unsafe {
                        self.ctx.DrawEllipse(
                            &ellipse,
                            &brush,
                            width.max(0.0),
                            None::<&ID2D1StrokeStyle>,
                        )
                    };
                }
            }
        }

        /// 折线；fill 为 Some 时以 baseline_y 为底填充（纯色，alpha 用传入色）。
        pub fn polyline(
            &mut self,
            points: &[(f32, f32)],
            color: Color,
            width: f32,
            fill: Option<Color>,
            baseline_y: Option<f32>,
        ) {
            if self.device_lost {
                return;
            }
            // 入口过滤非有限坐标，避免 NaN/∞ 污染几何（整条线消失）。
            let pts: Vec<[f32; 2]> = points
                .iter()
                .filter(|&&(x, y)| x.is_finite() && y.is_finite())
                .map(|&(x, y)| [x, y])
                .collect();
            if pts.len() < 2 {
                return;
            }

            if let (Some(fill_color), Some(base)) = (
                fill.filter(|c| c.a > 0.0),
                baseline_y.filter(|b| b.is_finite()),
            ) {
                if let (Ok(geo), Some(brush)) = (
                    unsafe { self.d2d_factory.CreatePathGeometry() },
                    self.brush(fill_color),
                ) {
                    if let Ok(sink) = unsafe { geo.Open() } {
                        unsafe {
                            sink.BeginFigure(v2(pts[0][0], pts[0][1]), D2D1_FIGURE_BEGIN_FILLED);
                            sink.AddLines(&v2_slice(&pts[1..]));
                            sink.AddLine(v2(pts[pts.len() - 1][0], base));
                            sink.AddLine(v2(pts[0][0], base));
                            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                            let _ = sink.Close();
                            self.ctx.FillGeometry(&geo, &brush, None::<&ID2D1Brush>);
                        }
                    }
                }
            }

            if color.a > 0.0 && width > 0.0 {
                if let (Ok(geo), Some(brush)) = (
                    unsafe { self.d2d_factory.CreatePathGeometry() },
                    self.brush(color),
                ) {
                    if let Ok(sink) = unsafe { geo.Open() } {
                        unsafe {
                            sink.BeginFigure(v2(pts[0][0], pts[0][1]), D2D1_FIGURE_BEGIN_HOLLOW);
                            sink.AddLines(&v2_slice(&pts[1..]));
                            sink.EndFigure(D2D1_FIGURE_END_OPEN);
                            let _ = sink.Close();
                            self.ctx
                                .DrawGeometry(&geo, &brush, width, None::<&ID2D1StrokeStyle>);
                        }
                    }
                }
            }
        }

        fn text_format(&mut self, style: &TextStyle) -> Option<IDWriteTextFormat> {
            // 字号取整到 0.5，避免缓存膨胀；绘制尺寸差可忽略。
            let size_key = (style.size.max(1.0) * 2.0).round() as i32;
            let family_key = match style.family {
                FontFamily::Ui => 0u8,
                FontFamily::Mono => 1,
                FontFamily::Digital => 2,
            };
            let key = (family_key, style.bold, size_key);
            if let Some(f) = self.formats.get(&key) {
                return Some(f.clone());
            }
            // Digital 暂用 Consolas：Digital-7 嵌入字体（AddFontResourceEx /
            // IDWriteFontCollectionLoader）留待 Windows 实机 spike 验证后接入。
            let families: &[&str] = match style.family {
                FontFamily::Ui => &["Microsoft YaHei UI", "Segoe UI", "Microsoft YaHei"],
                FontFamily::Mono | FontFamily::Digital => {
                    &["Consolas", "Segoe UI", "Microsoft YaHei UI"]
                }
            };
            let weight = if style.bold {
                DWRITE_FONT_WEIGHT_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            };
            let size = (size_key as f32 / 2.0).max(1.0);
            let locale = wide("zh-CN");
            let create = |name: &str| {
                let name = wide(name);
                unsafe {
                    self.dwrite.CreateTextFormat(
                        PCWSTR(name.as_ptr()),
                        None::<&IDWriteFontCollection>,
                        weight,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        size,
                        PCWSTR(locale.as_ptr()),
                    )
                }
            };
            // 依次试候选家族名，不用空家族名（行为不确定）；中文字符
            // 另有 DirectWrite 系统字体回退兜底。
            let mut format = None;
            for name in families {
                if let Ok(created) = create(name) {
                    format = Some(created);
                    break;
                }
            }
            let format = format?;
            unsafe {
                let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                // 超出宽度省略号截断（单行）。
                if let Ok(sign) = self.dwrite.CreateEllipsisTrimmingSign(&format) {
                    let trimming = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = format.SetTrimming(&trimming, &sign);
                }
            }
            self.formats.insert(key, format.clone());
            Some(format)
        }

        /// 在 rect 内按 align 水平对齐、垂直居中绘制单行文本（超出省略号截断）。
        pub fn text(&mut self, rect: RectF, s: &str, style: &TextStyle) {
            if self.device_lost || s.is_empty() || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            let (Some(format), Some(brush)) = (self.text_format(style), self.brush(style.color))
            else {
                return;
            };
            let text: Vec<u16> = s.encode_utf16().collect();
            let layout = unsafe { self.dwrite.CreateTextLayout(&text, &format, rect.w, rect.h) };
            let Ok(layout) = layout else { return };
            let mut metrics = DWRITE_TEXT_METRICS::default();
            let _ = unsafe { layout.GetMetrics(&mut metrics) };
            let x = match style.align {
                TextAlign::Left => rect.x,
                TextAlign::Center => rect.x + (rect.w - metrics.width) / 2.0,
                TextAlign::Right => rect.x + rect.w - metrics.width,
            };
            let y = rect.y + (rect.h - metrics.height) / 2.0;
            unsafe {
                self.ctx
                    .DrawTextLayout(v2(x, y), &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE)
            };
        }

        pub fn measure_text(&mut self, s: &str, style: &TextStyle) -> (f32, f32) {
            let fallback = (s.chars().count() as f32 * style.size * 0.6, style.size);
            let Some(format) = self.text_format(style) else {
                return fallback;
            };
            let text: Vec<u16> = s.encode_utf16().collect();
            // 给足宽度测自然宽；trimming 只在超宽时触发，这里不会截断。
            let Ok(layout) = (unsafe {
                self.dwrite
                    .CreateTextLayout(&text, &format, 100_000.0, 100_000.0)
            }) else {
                return fallback;
            };
            let mut metrics = DWRITE_TEXT_METRICS::default();
            if unsafe { layout.GetMetrics(&mut metrics) }.is_err() {
                return fallback;
            }
            (metrics.width, metrics.height)
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Color, RectF, RenderError, TextStyle};

    /// 非 Windows 空实现：仅保证 crate 可编译/跑几何与配置测试。
    pub struct Renderer {
        _private: (),
    }

    impl Renderer {
        pub fn new(hwnd: isize) -> Result<Self, String> {
            let _ = hwnd;
            Err("native rendering requires Windows".to_string())
        }
        pub fn resize(&mut self, width: u32, height: u32) {
            let _ = (width, height);
        }
        pub fn set_scale(&mut self, scale: f32) {
            let _ = scale;
        }
        pub fn push_clip_rounded(&mut self, rect: RectF, radius: f32) {
            let _ = (rect, radius);
        }
        pub fn pop_clip(&mut self) {}
        pub fn begin(&mut self, clear: Color) {
            let _ = clear;
        }
        pub fn end(&mut self) -> Result<(), RenderError> {
            Ok(())
        }
        pub fn fill_rounded(&mut self, rect: RectF, radius: f32, color: Color) {
            let _ = (rect, radius, color);
        }
        pub fn stroke_rounded(&mut self, rect: RectF, radius: f32, color: Color, width: f32) {
            let _ = (rect, radius, color, width);
        }
        pub fn fill_rect(&mut self, rect: RectF, color: Color) {
            let _ = (rect, color);
        }
        pub fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, width: f32) {
            let _ = (x1, y1, x2, y2, color, width);
        }
        pub fn circle(
            &mut self,
            cx: f32,
            cy: f32,
            radius: f32,
            fill: Option<Color>,
            stroke: Option<(Color, f32)>,
        ) {
            let _ = (cx, cy, radius, fill, stroke);
        }
        pub fn polyline(
            &mut self,
            points: &[(f32, f32)],
            color: Color,
            width: f32,
            fill: Option<Color>,
            baseline_y: Option<f32>,
        ) {
            let _ = (points, color, width, fill, baseline_y);
        }
        pub fn text(&mut self, rect: RectF, s: &str, style: &TextStyle) {
            let _ = (rect, s, style);
        }
        pub fn measure_text(&mut self, s: &str, style: &TextStyle) -> (f32, f32) {
            (s.chars().count() as f32 * style.size * 0.6, style.size)
        }
    }
}

pub use imp::Renderer;
