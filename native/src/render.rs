//! 渲染层：Direct2D 软件光栅（DC RenderTarget + 内存 DIB section），
//! 不创建任何 GPU 设备、不占显存。坐标为逻辑像素，Renderer 内部按
//! scale 做变换。签名冻结（见 docs/contracts.md）。
//!
//! 两种呈现：主窗/卡片窗为分层窗口，`end()` 用 UpdateLayeredWindow
//! 逐像素 alpha 呈现；设置窗为普通窗口，`end()` 后由调用方在
//! WM_PAINT 里 `present_paint` BitBlt。D2D/DWrite 工厂全进程共享，
//! 每窗口只有一块与窗口等大的 DIB（resize 时才重建）。
//! BindDC/EndDraw/DIB 失败时 `end()` 返回 `RenderError::DeviceLost`，
//! 调用方丢弃整个 Renderer 并重建（沿用旧硬件路径的重建逻辑）。
//! 非 Windows 平台提供同签名空实现（构造返回 Err），保证 Linux 可编译/测试。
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
    use std::cell::RefCell;
    use std::collections::HashMap;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
        D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
        D2D_RECT_F,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Brush, ID2D1DCRenderTarget, ID2D1Factory, ID2D1Geometry,
        ID2D1Layer, ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
        D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_FEATURE_LEVEL_DEFAULT, D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS,
        D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, IDWriteFactory, IDWriteFactory3, IDWriteFactory5,
        IDWriteFontCollection, IDWriteInMemoryFontFileLoader, IDWriteTextFormat, IDWriteTextLayout,
        DWRITE_FACTORY_TYPE_ISOLATED, DWRITE_FONT_SIMULATIONS_NONE, DWRITE_FONT_STRETCH_NORMAL,
        DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
        DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        DWRITE_WORD_WRAPPING_NO_WRAP,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject,
        AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
        DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetWindowRect, IsIconic, UpdateLayeredWindow, ULW_ALPHA,
    };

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

    thread_local! {
        /// 存活 DIB 总字节（diag 内存段报告；窗口线程维护）。
        static DIB_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        /// D2D/DWrite 工厂全进程共享一份（单例）：Renderer 只在窗口线程
        /// 创建/使用，SINGLE_THREADED 工厂足够；每窗口只剩一个 DC
        /// RenderTarget + 一块 DIB，不再各建图形设备。
        static FACTORIES: RefCell<Option<(ID2D1Factory, IDWriteFactory)>> =
            const { RefCell::new(None) };
        /// Digital-7 嵌入字体集合 + loader（loader 必须与集合同寿，
        /// 否则内存字体文件失效）。None = 加载失败，Digital 回落 Consolas。
        static DIGITAL_FONT: RefCell<
            Option<Option<(IDWriteInMemoryFontFileLoader, IDWriteFontCollection)>>,
        > = const { RefCell::new(None) };
    }

    pub fn dib_bytes() -> u64 {
        DIB_BYTES.with(|c| c.get())
    }

    fn factories() -> Result<(ID2D1Factory, IDWriteFactory), String> {
        FACTORIES.with(|cell| {
            let mut slot = cell.borrow_mut();
            if let Some((d2d, dwrite)) = slot.as_ref() {
                return Ok((d2d.clone(), dwrite.clone()));
            }
            let d2d: ID2D1Factory =
                unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                    .map_err(|e| e.to_string())?;
            // ISOLATED 而非 SHARED：字形缓存归本工厂所有，
            // reset_factories 销毁工厂时能真正释放（SHARED 是
            // 进程级单例，drop 不释放、只涨不缩）。
            let dwrite: IDWriteFactory =
                unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
                    .map_err(|e| e.to_string())?;
            *slot = Some((d2d.clone(), dwrite.clone()));
            Ok((d2d, dwrite))
        })
    }

    /// 销毁共享工厂与嵌入字体集合（调用方须先 drop 所有
    /// Renderer，否则旧工厂被其克隆引用保活、缓存不释放）。
    /// 下次 factories() 重建。实机证据：私有可写区域 26 小时
    /// 涨约 17MB，清渲染缓存只能清一部分，字形/表面缓存的
    /// 重建下限在抬，须连工厂一起周期重建。
    pub fn reset_factories() {
        DIGITAL_FONT.with(|cell| {
            if let Some(Some((loader, _collection))) = cell.borrow_mut().take() {
                FACTORIES.with(|f| {
                    if let Some((_, dwrite)) = f.borrow().as_ref() {
                        unsafe {
                            let _ = dwrite.UnregisterFontFileLoader(&loader);
                        }
                    }
                });
            }
        });
        FACTORIES.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }

    /// Digital-7 Mono 嵌入字体（freeware，署名见 resources/fonts/NOTICE.md）：
    /// IDWriteFactory5 内存加载器建自定义集合，不落盘、不装系统字体。
    /// 任一步失败返回 None，调用方回落 Consolas。
    fn digital_collection(dwrite: &IDWriteFactory) -> Option<IDWriteFontCollection> {
        DIGITAL_FONT.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(load_digital_font(dwrite));
            }
            slot.as_ref().unwrap().as_ref().map(|(_, c)| c.clone())
        })
    }

    fn load_digital_font(
        dwrite: &IDWriteFactory,
    ) -> Option<(IDWriteInMemoryFontFileLoader, IDWriteFontCollection)> {
        use windows::core::Interface;
        static FONT: &[u8] = include_bytes!("../resources/fonts/digital-7-mono.ttf");
        let factory5: IDWriteFactory5 = dwrite.cast().ok()?;
        let factory3: IDWriteFactory3 = dwrite.cast().ok()?;
        unsafe {
            let loader = factory5.CreateInMemoryFontFileLoader().ok()?;
            dwrite.RegisterFontFileLoader(&loader).ok()?;
            let file = loader
                .CreateInMemoryFontFileReference(
                    dwrite,
                    FONT.as_ptr() as *const core::ffi::c_void,
                    FONT.len() as u32,
                    None::<&windows::core::IUnknown>,
                )
                .ok()?;
            let builder = factory3.CreateFontSetBuilder().ok()?;
            let face_ref = factory3
                .CreateFontFaceReference(&file, 0, DWRITE_FONT_SIMULATIONS_NONE)
                .ok()?;
            builder.AddFontFaceReference2(&face_ref).ok()?;
            let set = builder.CreateFontSet().ok()?;
            let collection = factory3.CreateFontCollectionFromFontSet(&set).ok()?;
            let collection: IDWriteFontCollection = collection.cast().ok()?;
            Some((loader, collection))
        }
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

    /// 内存 DC + 32bpp top-down DIB section（预乘 alpha 像素）。
    /// Drop 时还原旧位图并释放 GDI 对象；只在 resize 时重建，
    /// 不每帧分配。
    struct Surface {
        dc: HDC,
        dib: HBITMAP,
        old_bitmap: HGDIOBJ,
        bytes: u64,
    }

    impl Surface {
        fn new(width: u32, height: u32) -> Result<Self, String> {
            let dc = unsafe { CreateCompatibleDC(None) };
            if dc.is_invalid() {
                return Err("CreateCompatibleDC failed".to_string());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    // 负高度 = top-down，与 D2D/ULW 的行序一致。
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: width.saturating_mul(height).saturating_mul(4),
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: Default::default(),
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib = match unsafe {
                CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            } {
                Ok(dib) => dib,
                Err(e) => {
                    unsafe {
                        let _ = DeleteDC(dc);
                    }
                    return Err(e.to_string());
                }
            };
            let old_bitmap = unsafe { SelectObject(dc, dib.into()) };
            if old_bitmap.is_invalid() {
                unsafe {
                    let _ = DeleteObject(dib.into());
                    let _ = DeleteDC(dc);
                }
                return Err("SelectObject(DIB) failed".to_string());
            }
            let bytes = width as u64 * height as u64 * 4;
            DIB_BYTES.with(|c| c.set(c.get() + bytes));
            Ok(Self {
                dc,
                dib,
                old_bitmap,
                bytes,
            })
        }
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            DIB_BYTES.with(|c| c.set(c.get().saturating_sub(self.bytes)));
            unsafe {
                // 先把旧位图选回去，DIB 才能被删除。
                SelectObject(self.dc, self.old_bitmap);
                let _ = DeleteObject(self.dib.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    /// 呈现模式：分层窗口（逐像素 alpha）或普通窗口（BitBlt）。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Layered,
        Opaque,
    }

    pub struct Renderer {
        // 字段声明序即 drop 序：先画刷/裁剪等目标相关资源，再 render
        // target，最后 GDI surface（target 释放后才删内存 DC/DIB）。
        brushes: HashMap<u32, ID2D1SolidColorBrush>,
        /// 复用的裁剪 layer（避免每帧每卡新建中间表面）。
        layer_cache: Vec<ID2D1Layer>,
        formats: HashMap<(u8, bool, i32), IDWriteTextFormat>,
        /// 文本布局缓存（格式键+文本+盒尺寸 → layout+度量）：标签与
        /// 重复数值不再每帧 CreateTextLayout。超 128 清空重建。
        layouts: HashMap<((u8, bool, i32), String, u32, u32), (IDWriteTextLayout, f32, f32)>,
        clips: Vec<ClipEntry>,
        target: ID2D1DCRenderTarget,
        d2d_factory: ID2D1Factory,
        dwrite: IDWriteFactory,
        surface: Surface,
        hwnd: HWND,
        mode: Mode,
        width: u32,
        height: u32,
        scale: f32,
        drawing: bool,
        /// 已呈现帧数：每 1200 帧（2Hz 约 10 分钟）释放一次
        /// 布局/画刷/格式/layer 缓存。D2D/DWrite 内部表面与
        /// 字形缓存只涨不缩（实机 8 小时私有区域多出约 28MB
        /// 的 1-2MB 表面），定期释放后下一帧按需重建。
        paints: u64,
        /// BindDC/EndDraw/DIB 创建失败后置位，end() 以 DeviceLost
        /// 上报，调用方丢弃并重建整个 Renderer（沿用旧重建路径）。
        failed: bool,
    }

    impl Renderer {
        /// 分层窗口（主窗/卡片窗，须带 WS_EX_LAYERED）：end() 用
        /// UpdateLayeredWindow 逐像素 alpha 呈现。
        pub fn new_layered(hwnd: isize) -> Result<Self, String> {
            Self::try_new(hwnd, Mode::Layered)
        }

        /// 普通窗口（设置窗，有标题栏）：end() 只结束绘制，调用方在
        /// WM_PAINT 里用 present_paint 把内存 DC BitBlt 到窗口 DC。
        pub fn new_opaque(hwnd: isize) -> Result<Self, String> {
            Self::try_new(hwnd, Mode::Opaque)
        }

        fn try_new(hwnd: isize, mode: Mode) -> Result<Self, String> {
            let hwnd = HWND(hwnd as *mut core::ffi::c_void);
            let (width, height) = unsafe {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                (
                    (rc.right - rc.left).max(1) as u32,
                    (rc.bottom - rc.top).max(1) as u32,
                )
            };
            let (d2d_factory, dwrite) = factories()?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                // 明确 SOFTWARE：纯 CPU 光栅，不创建任何 GPU 设备/显存分配。
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    // DXGI_FORMAT_B8G8R8A8_UNORM 的数值（不再依赖 Dxgi feature）。
                    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target =
                unsafe { d2d_factory.CreateDCRenderTarget(&props) }.map_err(|e| e.to_string())?;
            // 透明底上 ClearType 会出脏边，固定灰度抗锯齿。
            unsafe { target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE) };
            let surface = Surface::new(width, height)?;
            Ok(Self {
                brushes: HashMap::new(),
                layer_cache: Vec::new(),
                formats: HashMap::new(),
                layouts: HashMap::new(),
                clips: Vec::new(),
                target,
                d2d_factory,
                dwrite,
                surface,
                hwnd,
                mode,
                width,
                height,
                scale: 1.0,
                drawing: false,
                paints: 0,
                failed: false,
            })
        }

        /// 表面尺寸（物理像素）。尺寸变化时重建 DIB；失败置 failed，
        /// 由下一次 end() 以 DeviceLost 上报（调用方重建 Renderer）。
        pub fn resize(&mut self, width: u32, height: u32) {
            if width == 0 || height == 0 || (width == self.width && height == self.height) {
                return;
            }
            if self.failed || self.drawing {
                return;
            }
            match Surface::new(width, height) {
                Ok(surface) => {
                    // 旧 surface 在此 drop（还原旧位图+删 DIB/DC）。
                    self.surface = surface;
                    self.width = width;
                    self.height = height;
                }
                Err(_) => self.failed = true,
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
            if self.failed || !self.drawing || rect.w <= 0.0 || rect.h <= 0.0 {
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
            let layer = match self.layer_cache.pop() {
                Some(l) => Ok(l),
                None => unsafe { self.target.CreateLayer(None) },
            };
            if let (Ok(geometry), Ok(layer)) = (geometry, layer) {
                let mut params = D2D1_LAYER_PARAMETERS {
                    contentBounds: rect_f(rect),
                    geometricMask: std::mem::ManuallyDrop::new(Some(geometry)),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Matrix3x2::identity(),
                    opacity: 1.0,
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS_NONE,
                };
                unsafe {
                    self.target.PushLayer(&params, &layer);
                    // PushLayer 已 AddRef mask，释放本处持有的引用。
                    std::mem::ManuallyDrop::drop(&mut params.geometricMask);
                }
                self.clips.push(ClipEntry::Layer(layer));
            } else {
                unsafe {
                    self.target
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
                ClipEntry::Layer(layer) => {
                    unsafe { self.target.PopLayer() };
                    if self.layer_cache.len() < 2 {
                        self.layer_cache.push(layer);
                    }
                }
                ClipEntry::AxisAligned => unsafe { self.target.PopAxisAlignedClip() },
                ClipEntry::None => {}
            }
        }

        fn clear_clips(&mut self) {
            while !self.clips.is_empty() {
                self.pop_clip();
            }
        }

        pub fn begin(&mut self, clear: Color) {
            if self.failed || self.drawing {
                return;
            }
            // 上一帧若异常未走完 end，这里兜底清掉残留裁剪记录
            // （此时未在绘制中，pop 只丢弃记录、不调 D2D）。
            self.clear_clips();
            // 每帧重新 BindDC：resize 后内存 DC 已换，绑定必须刷新。
            let sub = RECT {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            };
            if unsafe { self.target.BindDC(self.surface.dc, &sub) }.is_err() {
                self.failed = true;
                return;
            }
            unsafe {
                self.target.BeginDraw();
                let s = self.scale;
                let m = Matrix3x2 {
                    M11: s,
                    M12: 0.0,
                    M21: 0.0,
                    M22: s,
                    M31: 0.0,
                    M32: 0.0,
                };
                self.target.SetTransform(&m);
                // 预乘 alpha 目标：Clear 颜色须先乘 alpha。
                let a = clear.a.clamp(0.0, 1.0);
                let c = D2D1_COLOR_F {
                    r: clear.r.clamp(0.0, 1.0) * a,
                    g: clear.g.clamp(0.0, 1.0) * a,
                    b: clear.b.clamp(0.0, 1.0) * a,
                    a,
                };
                self.target.Clear(Some(&c));
            }
            self.drawing = true;
        }

        /// 结束绘制并呈现：分层模式 UpdateLayeredWindow，普通模式
        /// 只 EndDraw（等 present_paint）。失败返回 DeviceLost，
        /// 调用方重建 Renderer。
        pub fn end(&mut self) -> Result<(), RenderError> {
            if self.failed {
                self.drawing = false;
                self.clear_clips();
                return Err(RenderError::DeviceLost);
            }
            if self.drawing {
                // 调用方漏 pop 时在此配对清理，裁剪不跨帧泄漏。
                self.clear_clips();
                self.drawing = false;
                if unsafe { self.target.EndDraw(None, None) }.is_err() {
                    self.failed = true;
                    return Err(RenderError::DeviceLost);
                }
            }
            if self.mode == Mode::Layered {
                self.present_layered()?;
            }
            self.paints = self.paints.wrapping_add(1);
            if self.paints % 1200 == 0 {
                self.layouts.clear();
                self.brushes.clear();
                self.formats.clear();
                self.layer_cache.clear();
            }
            Ok(())
        }

        pub fn paints(&self) -> u64 {
            self.paints
        }

        fn present_layered(&mut self) -> Result<(), RenderError> {
            // 最小化时窗口矩形是 -32000，ULW 的 pptDst 会把窗口真的
            // 挪过去，必须跳过（恢复后 WM_PAINT 会重新呈现）。
            if unsafe { IsIconic(self.hwnd) }.as_bool() {
                return Ok(());
            }
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_err() {
                return Err(RenderError::Other("GetWindowRect failed".to_string()));
            }
            // 位置/尺寸每次 present 现取：拖动移动后系统保留分层表面，
            // 这里再 ULW 只是把新帧贴到当前窗口矩形上。
            let dst = POINT {
                x: rc.left,
                y: rc.top,
            };
            let size = SIZE {
                cx: self.width as i32,
                cy: self.height as i32,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    Some(&dst),
                    Some(&size),
                    Some(self.surface.dc),
                    Some(&src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
            }
            .map_err(|e| RenderError::Other(format!("UpdateLayeredWindow: {e}")))
        }

        /// 普通窗口呈现：把内存 DC BitBlt 到 WM_PAINT 的窗口 DC
        /// （hdc 为 isize 形式的 HDC）。分层模式调用无操作。
        pub fn present_paint(&mut self, hdc: isize) {
            if self.mode != Mode::Opaque || self.failed {
                return;
            }
            let dst = HDC(hdc as *mut core::ffi::c_void);
            if dst.is_invalid() {
                return;
            }
            unsafe {
                let _ = BitBlt(
                    dst,
                    0,
                    0,
                    self.width as i32,
                    self.height as i32,
                    Some(self.surface.dc),
                    0,
                    0,
                    SRCCOPY,
                );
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
            let brush = unsafe { self.target.CreateSolidColorBrush(&color_f(color), None) }.ok()?;
            self.brushes.insert(key, brush.clone());
            Some(brush)
        }

        pub fn fill_rounded(&mut self, rect: RectF, radius: f32, color: Color) {
            if self.failed || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                let r = radius.clamp(0.0, (rect.w.min(rect.h)) / 2.0);
                let rr = D2D1_ROUNDED_RECT {
                    rect: rect_f(rect),
                    radiusX: r,
                    radiusY: r,
                };
                unsafe { self.target.FillRoundedRectangle(&rr, &brush) };
            }
        }

        pub fn stroke_rounded(&mut self, rect: RectF, radius: f32, color: Color, width: f32) {
            if self.failed || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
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
                    self.target.DrawRoundedRectangle(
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
            if self.failed || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                unsafe { self.target.FillRectangle(&rect_f(rect), &brush) };
            }
        }

        pub fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, width: f32) {
            if self.failed || color.a <= 0.0 {
                return;
            }
            if let Some(brush) = self.brush(color) {
                unsafe {
                    self.target.DrawLine(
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
            if self.failed || radius <= 0.0 {
                return;
            }
            let ellipse = D2D1_ELLIPSE {
                point: v2(cx, cy),
                radiusX: radius,
                radiusY: radius,
            };
            if let Some(color) = fill.filter(|c| c.a > 0.0) {
                if let Some(brush) = self.brush(color) {
                    unsafe { self.target.FillEllipse(&ellipse, &brush) };
                }
            }
            if let Some((color, width)) = stroke.filter(|(c, _)| c.a > 0.0) {
                if let Some(brush) = self.brush(color) {
                    unsafe {
                        self.target.DrawEllipse(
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
            if self.failed {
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
                            self.target.FillGeometry(&geo, &brush, None::<&ID2D1Brush>);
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
                            self.target.DrawGeometry(
                                &geo,
                                &brush,
                                width,
                                None::<&ID2D1StrokeStyle>,
                            );
                        }
                    }
                }
            }
        }

        fn format_key(style: &TextStyle) -> (u8, bool, i32) {
            let size_key = (style.size.max(1.0) * 2.0).round() as i32;
            let family_key = match style.family {
                FontFamily::Ui => 0u8,
                FontFamily::Mono => 1,
                FontFamily::Digital => 2,
            };
            (family_key, style.bold, size_key)
        }

        fn text_format(&mut self, style: &TextStyle) -> Option<IDWriteTextFormat> {
            // 字号取整到 0.5，避免缓存膨胀；绘制尺寸差可忽略。
            let key = Self::format_key(style);
            let size_key = key.2;
            if let Some(f) = self.formats.get(&key) {
                return Some(f.clone());
            }
            // 缓存上限同画刷：超 256 清空重建。
            if self.formats.len() > 256 {
                self.formats.clear();
            }
            // Digital 用嵌入的 Digital-7 Mono，字号与旧版 WebView2
            // 一致（不放大：1.25 倍在窄窗下全线溢出，实机已证）；
            // 集合加载失败回落 Consolas。中文/标签仍走 Ui/Mono。
            let digital = matches!(style.family, FontFamily::Digital)
                .then(|| digital_collection(&self.dwrite))
                .flatten();
            let families: &[&str] = match style.family {
                FontFamily::Ui => &["Microsoft YaHei UI", "Segoe UI", "Microsoft YaHei"],
                FontFamily::Digital if digital.is_some() => &["Digital-7 Mono"],
                FontFamily::Mono | FontFamily::Digital => {
                    &["Consolas", "Segoe UI", "Microsoft YaHei UI"]
                }
            };
            let weight = if style.bold && digital.is_none() {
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
                        digital.as_ref(),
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

        fn layout(
            &mut self,
            s: &str,
            style: &TextStyle,
            w: f32,
            h: f32,
        ) -> Option<(IDWriteTextLayout, f32, f32)> {
            let key = (
                Self::format_key(style),
                s.to_string(),
                w.to_bits(),
                h.to_bits(),
            );
            if let Some(hit) = self.layouts.get(&key) {
                return Some(hit.clone());
            }
            let format = self.text_format(style)?;
            let text: Vec<u16> = s.encode_utf16().collect();
            let layout = unsafe { self.dwrite.CreateTextLayout(&text, &format, w, h) }.ok()?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            let _ = unsafe { layout.GetMetrics(&mut metrics) };
            let entry = (layout, metrics.width, metrics.height);
            if self.layouts.len() > 128 {
                self.layouts.clear();
            }
            self.layouts.insert(key, entry.clone());
            Some(entry)
        }

        /// 在 rect 内按 align 水平对齐、垂直居中绘制单行文本（超出省略号截断）。
        pub fn text(&mut self, rect: RectF, s: &str, style: &TextStyle) {
            if self.failed || s.is_empty() || rect.w <= 0.0 || rect.h <= 0.0 {
                return;
            }
            let Some(brush) = self.brush(style.color) else {
                return;
            };
            let Some((layout, width, height)) = self.layout(s, style, rect.w, rect.h) else {
                return;
            };
            let x = match style.align {
                TextAlign::Left => rect.x,
                TextAlign::Center => rect.x + (rect.w - width) / 2.0,
                TextAlign::Right => rect.x + rect.w - width,
            };
            let y = rect.y + (rect.h - height) / 2.0;
            unsafe {
                self.target
                    .DrawTextLayout(v2(x, y), &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE)
            };
        }

        pub fn measure_text(&mut self, s: &str, style: &TextStyle) -> (f32, f32) {
            let fallback = (s.chars().count() as f32 * style.size * 0.6, style.size);
            // 给足宽度测自然宽；trimming 只在超宽时触发，这里不会截断。
            match self.layout(s, style, 100_000.0, 100_000.0) {
                Some((_, width, height)) => (width, height),
                None => fallback,
            }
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
        pub fn new_layered(hwnd: isize) -> Result<Self, String> {
            let _ = hwnd;
            Err("native rendering requires Windows".to_string())
        }
        pub fn new_opaque(hwnd: isize) -> Result<Self, String> {
            let _ = hwnd;
            Err("native rendering requires Windows".to_string())
        }
        pub fn present_paint(&mut self, hdc: isize) {
            let _ = hdc;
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
        pub fn paints(&self) -> u64 {
            0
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

#[cfg(windows)]
pub use imp::reset_factories;
pub use imp::Renderer;
#[cfg(not(windows))]
pub fn reset_factories() {}

/// 存活 DIB 总字节（本进程；diag 外部测时不可见，保留供后续自报）。
#[allow(dead_code)]
pub fn dib_bytes() -> u64 {
    #[cfg(windows)]
    {
        imp::dib_bytes()
    }
    #[cfg(not(windows))]
    {
        0
    }
}
