//! 设置界面（第 2 波 C 线）：自绘控件逻辑 + 草稿/预览/保存/取消状态机。
//! 文本输入字段由 app 层用原生 EDIT 子窗口承载，本模块只管布局/绘制/命中/状态。
//! 签名冻结（见 docs/contracts.md）。
//!
//! 与 app 层的约定：
//! - `draw` 传入的 rect 为设置窗口客户区逻辑像素矩形（约 520×677）；
//!   `on_click`/`on_drag` 的坐标须与该 rect 同一坐标系。本模块记住最近一次
//!   `draw` 的 rect 做命中测试（未绘制过时按 520×677 原点假设）。
//! - `text_fields(rect)` 给出需放置原生 EDIT 的字段矩形与当前值，EDIT 应恰好
//!   覆盖该矩形（本模块在矩形内自绘的底框/文字只是 EDIT 未就位时的兜底）。
//!   EDIT 内容变化时 app 调 `set_text_field` 回填；草稿变化（含预设/配色等
//!   程序化改动）后 app 应按 `text_fields` 刷新 EDIT 内容，但注意不要覆盖
//!   正在输入的字段（值相同则跳过即可）。
//! - 点击色块不直接改色：app 在每次 `on_click`/`on_key` 后调
//!   `take_color_pick_request`，有请求则弹 ChooseColorW，再调
//!   `apply_color_pick` 回填。点击「复制配色」同理：调 `take_copy_text`
//!   取文本写剪贴板。两者都返回 `SettingsAction::None`（草稿未变）。
//! - 滑杆拖动：鼠标按下调 `on_click`、移动调 `on_drag`、抬起调 `on_release`。
//!   只有按下命中滑杆轨道/手柄才进入拖动，`on_drag` 路过滑杆不认领。
//! - 保存/取消按下只记录，`on_release` 时指针仍在按钮上才执行（拖开
//!   松手即放弃）；其余按钮保持按下触发。app 须处理 `on_release`
//!   返回的动作（Save/Cancel 由此产生）。
use crate::contract::{CardKind, CardPaletteSettings, Color, RectF, Settings};
use crate::render::{FontFamily, Renderer, TextAlign, TextStyle};

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    None,
    /// 草稿变化，主面板立即预览。
    Preview(Settings),
    Save(Settings),
    Cancel,
}

/// 城市预设：(location_name, province, city, latitude, longitude)
/// 全表见 docs/contracts.md；境外三城省市为空（天气不请求，显示占位）。
pub const CITY_PRESETS: &[(&str, &str, &str, f64, f64)] = &[
    ("Urumqi", "新疆", "乌鲁木齐", 43.8, 87.6),
    ("Beijing", "北京", "北京", 39.9, 116.4),
    ("Shanghai", "上海", "上海", 31.23, 121.47),
    ("Shenzhen", "广东", "深圳", 22.54, 114.06),
    ("Chengdu", "四川", "成都", 30.57, 104.07),
    ("Tokyo", "", "", 35.68, 139.69),
    ("New York", "", "", 40.71, -74.0),
    ("London", "", "", 51.51, -0.13),
];

const THEMES: [(&str, &str); 4] = [
    ("dark", "Dark"),
    ("light", "Light"),
    ("tesla", "Tesla"),
    ("ferrari", "Ferrari"),
];

/// 配色五类：(CardKind, 中文标签, hex 字段标识)，顺序/标签与旧版一致。
const PALETTE_KINDS: [(CardKind, &str, &str); 5] = [
    (CardKind::Cpu, "CPU", "hex_cpu"),
    (CardKind::Gpu, "GPU", "hex_gpu"),
    (CardKind::System, "系统数据", "hex_system"),
    (CardKind::Frames, "帧指标", "hex_frames"),
    (CardKind::History, "历史图表", "hex_history"),
];

const VK_TAB: u32 = 0x09;
const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;

const ZOOM_MIN: f64 = 0.3;
const ZOOM_MAX: f64 = 3.0;
const ZOOM_STEP: f64 = 0.05;
const STRENGTH_MAX: f64 = 12.0;
const STRENGTH_STEP: f64 = 0.5;
const NIC_MIN: i32 = -1;
const NIC_MAX: i32 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Theme(usize),
    Layout(bool), // true = horizontal
    ZoomMinus,
    ZoomPlus,
    ZoomReset,
    Preset(usize),
    NicMinus,
    NicPlus,
    KernelToggle,
    PaletteToggle,
    Swatch(usize), // PALETTE_KINDS 下标
    RestoreDefault,
    CopyPalette,
    Cancel,
    Save,
}

/// Tab 焦点顺序（文本字段由原生 EDIT 自行处理 Tab，不在此列）。
const FOCUS_ORDER: &[Control] = &[
    Control::Theme(0),
    Control::Theme(1),
    Control::Theme(2),
    Control::Theme(3),
    Control::Layout(false),
    Control::Layout(true),
    Control::ZoomMinus,
    Control::ZoomPlus,
    Control::ZoomReset,
    Control::Preset(0),
    Control::Preset(1),
    Control::Preset(2),
    Control::Preset(3),
    Control::Preset(4),
    Control::Preset(5),
    Control::Preset(6),
    Control::Preset(7),
    Control::NicMinus,
    Control::NicPlus,
    Control::KernelToggle,
    Control::PaletteToggle,
    Control::Swatch(0),
    Control::Swatch(1),
    Control::Swatch(2),
    Control::Swatch(3),
    Control::Swatch(4),
    Control::RestoreDefault,
    Control::CopyPalette,
    Control::Cancel,
    Control::Save,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slider {
    Zoom,
    Strength,
}

pub struct SettingsUi {
    base: Settings,
    draft: Settings,
    /// 最近一次 draw 的 rect，命中测试用；初始假设 520×677 原点。
    last_rect: RectF,
    focus: usize, // FOCUS_ORDER 下标
    dragging: Option<Slider>,
    /// 按下待抬起确认的按钮（仅 Save/Cancel）。
    pressed: Option<Control>,
    /// 最近一次指针位置（on_click/on_drag 更新），on_release 据此
    /// 判断松手时是否仍在按下记录的按钮上。
    last_pointer: Option<(f32, f32)>,
    pending_color_pick: Option<CardKind>,
    copy_text: Option<String>,
    status: Option<String>,
}

impl SettingsUi {
    pub fn new(current: &Settings) -> Self {
        let sanitized = sanitize(current.clone());
        Self {
            base: sanitized.clone(),
            draft: sanitized,
            last_rect: RectF::new(0.0, 0.0, 520.0, 677.0),
            // 初始焦点落在「保存」，误按 Enter 不会改动设置。
            focus: FOCUS_ORDER.len() - 1,
            dragging: None,
            pressed: None,
            last_pointer: None,
            pending_color_pick: None,
            copy_text: None,
            status: None,
        }
    }

    pub fn draft(&self) -> &Settings {
        &self.draft
    }

    /// 打开设置时的原始设置（取消时 app 用它恢复预览）。
    pub fn base(&self) -> &Settings {
        &self.base
    }

    /// app 写盘成功后调用：把当前草稿确认为新 base。
    /// Save 动作本身不提前同步 base——写盘失败时 base 仍是打开时的
    /// 原始设置，app 保留窗口后用户取消即可按 base 恢复预览。
    pub fn mark_saved(&mut self) {
        self.base = self.draft.clone();
        self.status = Some("已保存。".to_string());
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.draft != self.base
    }

    /// 取走待选色请求（点击色块后产生）；app 弹 ChooseColorW 后调 apply_color_pick。
    pub fn take_color_pick_request(&mut self) -> Option<CardKind> {
        let request = self.pending_color_pick.take();
        if request.is_some() && self.status.as_deref() == Some("请选择颜色…") {
            // app 随即弹模态选色框；用户取消时 app 不回填，若不清掉，
            // 状态行会一直卡在「请选择颜色…」。取消/非法由
            // apply_color_pick 给出明确状态。
            self.status = None;
        }
        request
    }

    /// ChooseColorW 结果回填：校验 #RRGGBB（容忍缺 #，与旧版色号框一致），
    /// 转大写并自动启用底色（旧版行为）；非法返回 None 且不改草稿。
    pub fn apply_color_pick(&mut self, kind: CardKind, hex: &str) -> SettingsAction {
        let Some(normalized) = normalize_hex(hex) else {
            // 取消（空串）/非法都不改草稿，且状态行不卡「请选择颜色…」。
            self.status = Some(
                if hex.trim().is_empty() {
                    "已取消选色。"
                } else {
                    "颜色无效，未更改。"
                }
                .to_string(),
            );
            return SettingsAction::None;
        };
        self.draft.card_palette.colors.set(kind, normalized);
        self.draft.card_palette.enabled = true;
        self.status = None;
        SettingsAction::Preview(self.draft.clone())
    }

    /// 取走「复制配色」生成的文本（格式与旧版一致），app 写剪贴板。
    /// 状态行只说文本已生成，不预设剪贴板写入成功。
    pub fn take_copy_text(&mut self) -> Option<String> {
        self.copy_text.take()
    }

    /// 鼠标抬起：结束滑杆拖动；Save/Cancel 按下记录在此确认——
    /// 指针仍在该按钮上才执行，拖开松手返回 None。app 须处理返回值。
    pub fn on_release(&mut self) -> SettingsAction {
        self.dragging = None;
        let Some(control) = self.pressed.take() else {
            return SettingsAction::None;
        };
        let l = layout(self.last_rect);
        match self.last_pointer {
            Some((x, y)) if control_rect(&l, control).contains(x, y) => self.activate(control),
            _ => SettingsAction::None,
        }
    }

    pub fn draw(&mut self, renderer: &mut Renderer, rect: RectF) {
        self.last_rect = rect;
        let l = layout(rect);
        let c = ui_colors(&self.draft.theme);
        let fs = l.font_scale;

        renderer.fill_rounded(rect, 10.0, c.panel);
        renderer.stroke_rounded(rect, 10.0, c.border, 1.0);

        // 标题
        renderer.text(l.title, "设置", &TextStyle::new(16.0 * fs, c.text).bold());
        renderer.text(
            l.title_hint,
            "改动即时预览，保存后落盘",
            &TextStyle::new(11.0 * fs, c.muted).align(TextAlign::Right),
        );

        // 主题 / 布局
        row_label(renderer, l.theme_label, "主题", &c, fs);
        for (i, (id, name)) in THEMES.iter().enumerate() {
            button(
                renderer,
                l.theme_btns[i],
                name,
                self.draft.theme == *id,
                &c,
                fs,
            );
        }
        row_label(renderer, l.layout_label, "布局", &c, fs);
        button(
            renderer,
            l.layout_btns[0],
            "纵向",
            !self.draft.is_horizontal(),
            &c,
            fs,
        );
        button(
            renderer,
            l.layout_btns[1],
            "横向",
            self.draft.is_horizontal(),
            &c,
            fs,
        );

        // 缩放
        row_label(renderer, l.zoom_label, "缩放", &c, fs);
        button(renderer, l.zoom_minus, "−", false, &c, fs);
        let zoom_t = ((self.draft.zoom_clamped() as f64 - ZOOM_MIN) / (ZOOM_MAX - ZOOM_MIN))
            .clamp(0.0, 1.0) as f32;
        slider(renderer, l.zoom_slider, zoom_t, &c);
        button(renderer, l.zoom_plus, "+", false, &c, fs);
        button(renderer, l.zoom_reset, "1×", false, &c, fs);
        renderer.text(
            l.zoom_value,
            &format!("{:.2}×", self.draft.zoom_clamped()),
            &TextStyle::new(12.0 * fs, c.accent)
                .align(TextAlign::Right)
                .family(FontFamily::Digital),
        );

        // 卡片名称（三字段，EDIT 覆盖）
        row_label(renderer, l.names_label, "卡片名称", &c, fs);
        for (i, mini) in ["CPU", "GPU", "NET"].iter().enumerate() {
            renderer.text(
                l.name_mini_labels[i],
                mini,
                &TextStyle::new(11.0 * fs, c.muted).align(TextAlign::Right),
            );
            field_box(
                renderer,
                l.name_fields[i],
                name_value(&self.draft, i),
                &c,
                fs,
            );
        }

        // 天气省/市 + 当前地点
        row_label(renderer, l.weather_label, "天气", &c, fs);
        renderer.text(
            l.weather_mini_labels[0],
            "省",
            &TextStyle::new(11.0 * fs, c.muted).align(TextAlign::Right),
        );
        field_box(
            renderer,
            l.weather_fields[0],
            &self.draft.weather_province,
            &c,
            fs,
        );
        renderer.text(
            l.weather_mini_labels[1],
            "市",
            &TextStyle::new(11.0 * fs, c.muted).align(TextAlign::Right),
        );
        field_box(
            renderer,
            l.weather_fields[1],
            &self.draft.weather_city,
            &c,
            fs,
        );
        renderer.text(
            l.location_text,
            &format!("当前：{}", self.draft.location_name),
            &TextStyle::new(11.0 * fs, c.accent).align(TextAlign::Right),
        );

        // 预设城市（8 个，两行）
        row_label(renderer, l.presets_label, "预设城市", &c, fs);
        for (i, preset) in CITY_PRESETS.iter().enumerate() {
            let selected = (self.draft.latitude - preset.3).abs() < 0.01
                && (self.draft.longitude - preset.4).abs() < 0.01;
            button(renderer, l.preset_btns[i], preset.0, selected, &c, fs);
        }

        // 网卡索引步进
        row_label(renderer, l.nic_label, "网卡", &c, fs);
        button(renderer, l.nic_minus, "−", false, &c, fs);
        let nic_text = if self.draft.nic_index < 0 {
            "自动".to_string()
        } else {
            format!("网卡 {}", self.draft.nic_index)
        };
        renderer.text(
            l.nic_value,
            &nic_text,
            &TextStyle::new(12.0 * fs, c.text).align(TextAlign::Center),
        );
        button(renderer, l.nic_plus, "+", false, &c, fs);
        renderer.text(
            l.nic_hint,
            "索引 -1 为自动，范围 -1 至 7",
            &TextStyle::new(11.0 * fs, c.muted),
        );

        // 内核传感器开关
        row_label(renderer, l.kernel_label, "内核传感器", &c, fs);
        toggle(
            renderer,
            l.kernel_toggle,
            self.draft
                .kernel_sensors
                .unwrap_or_else(crate::collector::kernel_sensors_enabled),
            &c,
        );
        renderer.text(
            l.kernel_text,
            "启用 PawnIO（CPU 温度/主板/内存条温度，打开时自动安装驱动）",
            &TextStyle::new(11.0 * fs, c.muted),
        );

        // 配色：启用开关 + 浓度滑杆
        renderer.line(
            l.content_x,
            l.divider_y,
            l.content_x + l.content_w,
            l.divider_y,
            c.border,
            1.0,
        );
        row_label(renderer, l.palette_label, "卡片配色", &c, fs);
        toggle(
            renderer,
            l.palette_toggle,
            self.draft.card_palette.enabled,
            &c,
        );
        renderer.text(
            l.palette_enabled_text,
            "启用底色",
            &TextStyle::new(12.0 * fs, c.text),
        );
        renderer.text(
            l.strength_label,
            "浓度",
            &TextStyle::new(12.0 * fs, c.muted).align(TextAlign::Right),
        );
        let strength_t =
            (self.draft.card_palette.strength.clamp(0.0, STRENGTH_MAX) / STRENGTH_MAX) as f32;
        slider(renderer, l.strength_slider, strength_t, &c);
        renderer.text(
            l.strength_value,
            &format!("{}%", trim_num(self.draft.card_palette.strength)),
            &TextStyle::new(12.0 * fs, c.accent)
                .align(TextAlign::Right)
                .family(FontFamily::Digital),
        );

        // 五色：色块 + 标签 + hex 字段（EDIT 覆盖）
        for (i, (kind, label, _)) in PALETTE_KINDS.iter().enumerate() {
            let hex = self.draft.card_palette.colors.get(*kind);
            let fill = Color::from_hex(hex).unwrap_or(c.track);
            renderer.fill_rounded(l.swatches[i], 5.0, fill);
            renderer.stroke_rounded(l.swatches[i], 5.0, c.border_strong, 1.0);
            renderer.text(l.color_labels[i], label, &TextStyle::new(12.0 * fs, c.text));
            field_box(renderer, l.hex_fields[i], hex, &c, fs);
            if i == 0 {
                renderer.text(
                    l.color_hint,
                    "点色块选色，或直接改色号",
                    &TextStyle::new(11.0 * fs, c.muted),
                );
            }
        }

        // 恢复默认 / 复制
        button(renderer, l.restore_btn, "恢复默认", false, &c, fs);
        button(renderer, l.copy_btn, "复制配色", false, &c, fs);

        // 状态提示 + 保存/取消
        let status = self
            .status
            .as_deref()
            .unwrap_or("改动即时预览，满意后保存；取消恢复原设置。");
        renderer.text(l.status, status, &TextStyle::new(11.0 * fs, c.muted));
        button(renderer, l.cancel_btn, "取消", false, &c, fs);
        // 保存按钮：accent 实底
        renderer.fill_rounded(l.save_btn, 6.0, c.accent);
        renderer.text(
            l.save_btn,
            "保存",
            &TextStyle::new(13.0 * fs, c.on_accent)
                .bold()
                .align(TextAlign::Center),
        );

        // 焦点框
        if let Some(control) = FOCUS_ORDER.get(self.focus) {
            let r = control_rect(&l, *control).inset(-2.0, -2.0);
            renderer.stroke_rounded(r, 7.0, c.accent, 1.5);
        }
    }

    pub fn on_click(&mut self, x: f32, y: f32) -> SettingsAction {
        self.last_pointer = Some((x, y));
        self.pressed = None;
        let l = layout(self.last_rect);
        // 滑杆优先（轨道细，命中带上下放宽）
        for (kind, track) in [
            (Slider::Zoom, l.zoom_slider),
            (Slider::Strength, l.strength_slider),
        ] {
            if slider_hit(track, x, y) {
                self.dragging = Some(kind);
                return self.set_slider(kind, track, x);
            }
        }
        for control in FOCUS_ORDER {
            if control_rect(&l, *control).contains(x, y) {
                self.focus = FOCUS_ORDER.iter().position(|c| c == control).unwrap_or(0);
                // Save/Cancel 按下只记录，抬起时仍在按钮上才执行；
                // 其余按钮按下即触发。
                if matches!(control, Control::Save | Control::Cancel) {
                    self.pressed = Some(*control);
                    return SettingsAction::None;
                }
                return self.activate(*control);
            }
        }
        SettingsAction::None
    }

    pub fn on_drag(&mut self, x: f32, y: f32) -> SettingsAction {
        self.last_pointer = Some((x, y));
        // 只有 on_click 按下命中滑杆才进入 dragging；路过滑杆不认领，
        // 避免拖窗口/拖开按钮时误改缩放/浓度。
        let Some(kind) = self.dragging else {
            return SettingsAction::None;
        };
        let l = layout(self.last_rect);
        let track = match kind {
            Slider::Zoom => l.zoom_slider,
            Slider::Strength => l.strength_slider,
        };
        self.set_slider(kind, track, x)
    }

    /// key 为虚拟键码（VK_*）；Esc=取消，Tab=切换焦点，Enter/空格=激活焦点按钮。
    pub fn on_key(&mut self, key: u32) -> SettingsAction {
        match key {
            VK_ESCAPE => SettingsAction::Cancel,
            VK_TAB => {
                self.focus = (self.focus + 1) % FOCUS_ORDER.len();
                SettingsAction::None
            }
            VK_RETURN | VK_SPACE => match FOCUS_ORDER.get(self.focus) {
                Some(control) => self.activate(*control),
                None => SettingsAction::None,
            },
            _ => SettingsAction::None,
        }
    }

    /// 原生 EDIT 字段回填：field 为字段标识（cpu_name/gpu_name/network_name/
    /// weather_province/weather_city/hex_cpu/hex_gpu/hex_system/hex_frames/hex_history）。
    /// hex 字段校验合法才更新 draft 并 Preview，非法不更新返回 None；
    /// 名称/省市直接更新。未知字段返回 None。
    pub fn set_text_field(&mut self, field: &str, value: &str) -> SettingsAction {
        let before = self.draft.clone();
        match field {
            "cpu_name" => self.draft.cpu_name = value.to_string(),
            "gpu_name" => self.draft.gpu_name = value.to_string(),
            "network_name" => self.draft.network_name = value.to_string(),
            "weather_province" => self.draft.weather_province = value.to_string(),
            "weather_city" => self.draft.weather_city = value.to_string(),
            _ => {
                let Some((kind, _, _)) = PALETTE_KINDS.iter().find(|(_, _, id)| *id == field)
                else {
                    return SettingsAction::None;
                };
                let Some(normalized) = normalize_hex(value) else {
                    return SettingsAction::None;
                };
                self.draft.card_palette.colors.set(*kind, normalized);
                // 旧版行为：改任一颜色自动启用底色。
                self.draft.card_palette.enabled = true;
            }
        }
        self.preview_if_changed(before)
    }

    /// 需要 app 层放置原生 EDIT 的字段及其矩形（逻辑像素，相对设置窗口客户区）。
    /// 与 draw 共用同一套 layout 计算，矩形不会与自绘底框错位。
    pub fn text_fields(&self, rect: RectF) -> Vec<(&'static str, RectF, String)> {
        let l = layout(rect);
        let mut fields = vec![
            ("cpu_name", l.name_fields[0], self.draft.cpu_name.clone()),
            ("gpu_name", l.name_fields[1], self.draft.gpu_name.clone()),
            (
                "network_name",
                l.name_fields[2],
                self.draft.network_name.clone(),
            ),
            (
                "weather_province",
                l.weather_fields[0],
                self.draft.weather_province.clone(),
            ),
            (
                "weather_city",
                l.weather_fields[1],
                self.draft.weather_city.clone(),
            ),
        ];
        for (i, (kind, _, id)) in PALETTE_KINDS.iter().enumerate() {
            fields.push((
                *id,
                l.hex_fields[i],
                self.draft.card_palette.colors.get(*kind).to_string(),
            ));
        }
        fields
    }

    fn preview_if_changed(&self, before: Settings) -> SettingsAction {
        if self.draft != before {
            SettingsAction::Preview(self.draft.clone())
        } else {
            SettingsAction::None
        }
    }

    fn set_slider(&mut self, kind: Slider, track: RectF, x: f32) -> SettingsAction {
        let before = self.draft.clone();
        let t = if track.w > 0.0 {
            ((x - track.x) / track.w).clamp(0.0, 1.0) as f64
        } else {
            0.0
        };
        match kind {
            Slider::Zoom => {
                let raw = ZOOM_MIN + t * (ZOOM_MAX - ZOOM_MIN);
                self.draft.zoom =
                    round2((raw / ZOOM_STEP).round() * ZOOM_STEP).clamp(ZOOM_MIN, ZOOM_MAX);
            }
            Slider::Strength => {
                let raw = t * STRENGTH_MAX;
                self.draft.card_palette.strength =
                    ((raw / STRENGTH_STEP).round() * STRENGTH_STEP).clamp(0.0, STRENGTH_MAX);
                // 旧版行为：改浓度自动启用底色。
                self.draft.card_palette.enabled = true;
            }
        }
        self.preview_if_changed(before)
    }

    fn activate(&mut self, control: Control) -> SettingsAction {
        let before = self.draft.clone();
        match control {
            Control::Theme(i) => {
                self.draft.theme = THEMES[i].0.to_string();
                self.preview_if_changed(before)
            }
            Control::Layout(horizontal) => {
                self.draft.layout = if horizontal { "horizontal" } else { "vertical" }.to_string();
                self.preview_if_changed(before)
            }
            Control::ZoomMinus => {
                self.draft.zoom =
                    round2(self.draft.zoom_clamped() as f64 - ZOOM_STEP).clamp(ZOOM_MIN, ZOOM_MAX);
                self.preview_if_changed(before)
            }
            Control::ZoomPlus => {
                self.draft.zoom =
                    round2(self.draft.zoom_clamped() as f64 + ZOOM_STEP).clamp(ZOOM_MIN, ZOOM_MAX);
                self.preview_if_changed(before)
            }
            Control::ZoomReset => {
                self.draft.zoom = 1.0;
                self.preview_if_changed(before)
            }
            Control::Preset(i) => {
                let (name, province, city, lat, lon) = CITY_PRESETS[i];
                self.draft.location_name = name.to_string();
                self.draft.weather_province = province.to_string();
                self.draft.weather_city = city.to_string();
                self.draft.latitude = lat;
                self.draft.longitude = lon;
                // 显式选择：即使与当前相同也 Preview，app 据此刷新 EDIT/天气。
                SettingsAction::Preview(self.draft.clone())
            }
            Control::NicMinus => {
                // 网卡编号从 1 起：-1（自动）与 1 之间跳过不存在的 0。
                self.draft.nic_index = if self.draft.nic_index <= 1 {
                    NIC_MIN
                } else {
                    (self.draft.nic_index - 1).clamp(NIC_MIN, NIC_MAX)
                };
                self.preview_if_changed(before)
            }
            Control::NicPlus => {
                self.draft.nic_index = if self.draft.nic_index < 1 {
                    1
                } else {
                    (self.draft.nic_index + 1).clamp(NIC_MIN, NIC_MAX)
                };
                self.preview_if_changed(before)
            }
            Control::KernelToggle => {
                let cur = self
                    .draft
                    .kernel_sensors
                    .unwrap_or_else(crate::collector::kernel_sensors_enabled);
                self.draft.kernel_sensors = Some(!cur);
                self.preview_if_changed(before)
            }
            Control::PaletteToggle => {
                self.draft.card_palette.enabled = !self.draft.card_palette.enabled;
                self.preview_if_changed(before)
            }
            Control::Swatch(i) => {
                self.pending_color_pick = Some(PALETTE_KINDS[i].0);
                self.status = Some("请选择颜色…".to_string());
                SettingsAction::None
            }
            Control::RestoreDefault => {
                self.draft.card_palette = CardPaletteSettings::default();
                self.status = Some("已恢复默认配色，保存后保留。".to_string());
                SettingsAction::Preview(self.draft.clone())
            }
            Control::CopyPalette => {
                self.copy_text = Some(copy_palette_text(&self.draft.card_palette));
                self.status = Some("配色文本已生成。".to_string());
                SettingsAction::None
            }
            Control::Cancel => SettingsAction::Cancel,
            // 不提前 base=draft：等 app 写盘成功后调 mark_saved()。
            Control::Save => SettingsAction::Save(self.draft.clone()),
        }
    }
}

/// 打开时规范化草稿（与旧版 normalizeCardPalette 同规则，另钳制 zoom/nic）。
fn sanitize(mut s: Settings) -> Settings {
    if !s.zoom.is_finite() {
        s.zoom = 1.0;
    }
    s.zoom = s.zoom.clamp(ZOOM_MIN, ZOOM_MAX); // 只钳范围，不舍入改精度
    s.nic_index = s.nic_index.clamp(NIC_MIN, NIC_MAX);
    let defaults = CardPaletteSettings::default();
    if !s.card_palette.strength.is_finite() {
        s.card_palette.strength = defaults.strength;
    }
    s.card_palette.strength = s.card_palette.strength.clamp(0.0, STRENGTH_MAX);
    for (kind, _, _) in PALETTE_KINDS {
        let current = s.card_palette.colors.get(kind).to_string();
        let normalized =
            normalize_hex(&current).unwrap_or_else(|| defaults.colors.get(kind).to_string());
        s.card_palette.colors.set(kind, normalized);
    }
    s
}

/// `#RRGGBB` 校验（容忍缺 `#`，旧版色号框规则），返回大写规范形。
fn normalize_hex(value: &str) -> Option<String> {
    let digits = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("#{}", digits.to_ascii_uppercase()))
    } else {
        None
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// JS 模板字符串的数字格式：4 -> "4"，4.5 -> "4.5"。
fn trim_num(v: f64) -> String {
    if v == v.trunc() && v.is_finite() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// 与旧版 CardPaletteEditor 完全相同的复制文本格式（7 行）。
fn copy_palette_text(palette: &CardPaletteSettings) -> String {
    let mut lines = vec![
        format!("启用底色：{}", if palette.enabled { "是" } else { "否" }),
        format!("底色浓度：{}%", trim_num(palette.strength)),
    ];
    for (kind, label, _) in PALETTE_KINDS {
        lines.push(format!("{label}：{}", palette.colors.get(kind)));
    }
    lines.join("\n")
}

fn name_value(s: &Settings, i: usize) -> &str {
    match i {
        0 => &s.cpu_name,
        1 => &s.gpu_name,
        _ => &s.network_name,
    }
}

fn slider_hit(track: RectF, x: f32, y: f32) -> bool {
    x >= track.x - 6.0 && x <= track.right() + 6.0 && (y - (track.y + track.h / 2.0)).abs() <= 12.0
}

// ---------------------------------------------------------------------------
// 布局：draw / text_fields / 命中测试共用同一计算。按 rect 自适应：
// 纵向以 677 为基准缩放行高（下限 0.6），横向按宽度分配；保存/取消锚定底部。
// ---------------------------------------------------------------------------

struct Layout {
    font_scale: f32,
    content_x: f32,
    content_w: f32,
    title: RectF,
    title_hint: RectF,
    theme_label: RectF,
    theme_btns: [RectF; 4],
    layout_label: RectF,
    layout_btns: [RectF; 2],
    zoom_label: RectF,
    zoom_minus: RectF,
    zoom_slider: RectF,
    zoom_plus: RectF,
    zoom_reset: RectF,
    zoom_value: RectF,
    names_label: RectF,
    name_mini_labels: [RectF; 3],
    name_fields: [RectF; 3],
    weather_label: RectF,
    weather_mini_labels: [RectF; 2],
    weather_fields: [RectF; 2],
    location_text: RectF,
    presets_label: RectF,
    preset_btns: [RectF; 8],
    nic_label: RectF,
    nic_minus: RectF,
    nic_value: RectF,
    nic_plus: RectF,
    nic_hint: RectF,
    kernel_label: RectF,
    kernel_toggle: RectF,
    kernel_text: RectF,
    divider_y: f32,
    palette_label: RectF,
    palette_toggle: RectF,
    palette_enabled_text: RectF,
    strength_label: RectF,
    strength_slider: RectF,
    strength_value: RectF,
    swatches: [RectF; 5],
    color_labels: [RectF; 5],
    hex_fields: [RectF; 5],
    color_hint: RectF,
    restore_btn: RectF,
    copy_btn: RectF,
    status: RectF,
    cancel_btn: RectF,
    save_btn: RectF,
}

fn layout(rect: RectF) -> Layout {
    let w = rect.w.max(280.0);
    let h = rect.h.max(360.0);
    let s = (h / 677.0).clamp(0.6, 1.0);
    let pad = (w * 0.027).clamp(8.0, 16.0);
    let content_x = rect.x + pad;
    let content_w = w - pad * 2.0;
    let label_w = (w * 0.135).clamp(52.0, 72.0);
    let ctrl_x = content_x + label_w + 8.0;
    let ctrl_w = (content_w - label_w - 8.0).max(120.0);
    let row_h = 30.0 * s;
    let gap = 7.0 * s;
    let label_rect = |y: f32, height: f32| RectF::new(content_x, y, label_w, height);

    let mut y = rect.y + 10.0 * s;
    let title = RectF::new(content_x, y, 120.0, 24.0 * s);
    let title_hint = RectF::new(content_x + 120.0, y, content_w - 120.0, 24.0 * s);
    y += 24.0 * s + 10.0 * s;

    // 主题：4 等宽按钮
    let theme_label = label_rect(y, row_h);
    let bw = (ctrl_w - 18.0) / 4.0;
    let mut theme_btns = [RectF::default(); 4];
    for (i, btn) in theme_btns.iter_mut().enumerate() {
        *btn = RectF::new(ctrl_x + i as f32 * (bw + 6.0), y, bw, row_h);
    }
    y += row_h + gap;

    // 布局：2 等宽按钮
    let layout_label = label_rect(y, row_h);
    let bw = (ctrl_w - 6.0) / 2.0;
    let layout_btns = [
        RectF::new(ctrl_x, y, bw, row_h),
        RectF::new(ctrl_x + bw + 6.0, y, bw, row_h),
    ];
    y += row_h + gap;

    // 缩放：[-] 滑杆 [+] [1×] 数值
    let zoom_label = label_rect(y, row_h);
    let step_w = 28.0;
    let reset_w = 40.0;
    let value_w = 56.0;
    let slider_w = (ctrl_w - step_w * 2.0 - reset_w - value_w - 24.0).max(60.0);
    let zoom_minus = RectF::new(ctrl_x, y, step_w, row_h);
    let zoom_slider = RectF::new(ctrl_x + step_w + 6.0, y + row_h / 2.0 - 3.0, slider_w, 6.0);
    let zoom_plus = RectF::new(zoom_slider.right() + 6.0, y, step_w, row_h);
    let zoom_reset = RectF::new(zoom_plus.right() + 6.0, y, reset_w, row_h);
    let zoom_value = RectF::new(zoom_reset.right() + 6.0, y, value_w, row_h);
    y += row_h + gap;

    // 卡片名称：3 组（小标签 + 字段）
    let names_label = label_rect(y, row_h);
    let group_w = (ctrl_w - 16.0) / 3.0;
    let mut name_mini_labels = [RectF::default(); 3];
    let mut name_fields = [RectF::default(); 3];
    for i in 0..3 {
        let gx = ctrl_x + i as f32 * (group_w + 8.0);
        name_mini_labels[i] = RectF::new(gx, y, 34.0, row_h);
        name_fields[i] = RectF::new(gx + 38.0, y, group_w - 38.0, row_h);
    }
    y += row_h + gap;

    // 天气：省/市字段 + 当前地点
    let weather_label = label_rect(y, row_h);
    let field_w = ((ctrl_w - 16.0) * 0.30).max(64.0);
    let mut weather_mini_labels = [RectF::default(); 2];
    let mut weather_fields = [RectF::default(); 2];
    for i in 0..2 {
        let gx = ctrl_x + i as f32 * (24.0 + field_w + 8.0);
        weather_mini_labels[i] = RectF::new(gx, y, 20.0, row_h);
        weather_fields[i] = RectF::new(gx + 24.0, y, field_w, row_h);
    }
    let loc_x = weather_fields[1].right() + 8.0;
    let location_text = RectF::new(loc_x, y, (ctrl_x + ctrl_w - loc_x).max(0.0), row_h);
    y += row_h + gap;

    // 预设城市：4×2
    let preset_h = 26.0 * s;
    let presets_label = label_rect(y, preset_h * 2.0 + 4.0);
    let bw = (ctrl_w - 18.0) / 4.0;
    let mut preset_btns = [RectF::default(); 8];
    for (i, btn) in preset_btns.iter_mut().enumerate() {
        let col = (i % 4) as f32;
        let row = (i / 4) as f32;
        *btn = RectF::new(
            ctrl_x + col * (bw + 6.0),
            y + row * (preset_h + 4.0),
            bw,
            preset_h,
        );
    }
    y += preset_h * 2.0 + 4.0 + gap;

    // 网卡：[-] 值 [+] 提示
    let nic_label = label_rect(y, row_h);
    let nic_minus = RectF::new(ctrl_x, y, step_w, row_h);
    let nic_value = RectF::new(nic_minus.right() + 4.0, y, 72.0, row_h);
    let nic_plus = RectF::new(nic_value.right() + 4.0, y, step_w, row_h);
    let nic_hint = RectF::new(
        nic_plus.right() + 10.0,
        y,
        (ctrl_x + ctrl_w - nic_plus.right() - 10.0).max(0.0),
        row_h,
    );
    y += row_h + gap;

    // 内核传感器：开关 + 说明
    let kernel_label = label_rect(y, row_h);
    let kernel_toggle = RectF::new(ctrl_x, y + (row_h - 24.0 * s) / 2.0, 44.0, 24.0 * s);
    let kernel_text = RectF::new(
        kernel_toggle.right() + 8.0,
        y,
        (ctrl_x + ctrl_w - kernel_toggle.right() - 8.0).max(0.0),
        row_h,
    );
    y += row_h + 12.0 * s;

    // 配色头：开关 + 启用文字 + 浓度滑杆 + 数值
    let divider_y = y - 6.0 * s;
    let palette_label = label_rect(y, row_h);
    let palette_toggle = RectF::new(ctrl_x, y + (row_h - 24.0 * s) / 2.0, 44.0, 24.0 * s);
    let palette_enabled_text = RectF::new(palette_toggle.right() + 8.0, y, 64.0, row_h);
    let strength_label = RectF::new(palette_enabled_text.right() + 8.0, y, 36.0, row_h);
    let strength_value_w = 48.0;
    let strength_slider_x = strength_label.right() + 8.0;
    let strength_slider_w =
        (ctrl_x + ctrl_w - strength_slider_x - strength_value_w - 8.0).max(60.0);
    let strength_slider = RectF::new(
        strength_slider_x,
        y + row_h / 2.0 - 3.0,
        strength_slider_w,
        6.0,
    );
    let strength_value = RectF::new(strength_slider.right() + 8.0, y, strength_value_w, row_h);
    y += row_h + gap;

    // 五色行
    let color_row_h = 28.0 * s;
    let mut swatches = [RectF::default(); 5];
    let mut color_labels = [RectF::default(); 5];
    let mut hex_fields = [RectF::default(); 5];
    for i in 0..5 {
        let ry = y + i as f32 * (color_row_h + 4.0 * s);
        swatches[i] = RectF::new(ctrl_x, ry, 34.0, color_row_h);
        color_labels[i] = RectF::new(ctrl_x + 42.0, ry, 76.0, color_row_h);
        hex_fields[i] = RectF::new(ctrl_x + 122.0, ry, 110.0, color_row_h);
    }
    let color_hint = RectF::new(
        hex_fields[0].right() + 10.0,
        y,
        (ctrl_x + ctrl_w - hex_fields[0].right() - 10.0).max(0.0),
        color_row_h,
    );
    y += 5.0 * color_row_h + 4.0 * 4.0 * s + gap;

    // 恢复默认 / 复制
    let util_w = ((ctrl_w - 8.0) / 2.0).min(160.0);
    let restore_btn = RectF::new(ctrl_x, y, util_w, row_h);
    let copy_btn = RectF::new(ctrl_x + util_w + 8.0, y, util_w, row_h);

    // 状态 + 保存/取消锚定底部
    let btn_h = 32.0 * s;
    let save_y = rect.y + h - pad - btn_h;
    let cancel_w = (content_w - 8.0) * 0.38;
    let cancel_btn = RectF::new(content_x, save_y, cancel_w, btn_h);
    let save_btn = RectF::new(
        content_x + cancel_w + 8.0,
        save_y,
        content_w - cancel_w - 8.0,
        btn_h,
    );
    let status = RectF::new(content_x, save_y - 22.0 * s, content_w, 18.0 * s);

    Layout {
        font_scale: s.clamp(0.75, 1.0),
        content_x,
        content_w,
        title,
        title_hint,
        theme_label,
        theme_btns,
        layout_label,
        layout_btns,
        zoom_label,
        zoom_minus,
        zoom_slider,
        zoom_plus,
        zoom_reset,
        zoom_value,
        names_label,
        name_mini_labels,
        name_fields,
        weather_label,
        weather_mini_labels,
        weather_fields,
        location_text,
        presets_label,
        preset_btns,
        nic_label,
        nic_minus,
        nic_value,
        nic_plus,
        nic_hint,
        kernel_label,
        kernel_toggle,
        kernel_text,
        divider_y,
        palette_label,
        palette_toggle,
        palette_enabled_text,
        strength_label,
        strength_slider,
        strength_value,
        swatches,
        color_labels,
        hex_fields,
        color_hint,
        restore_btn,
        copy_btn,
        status,
        cancel_btn,
        save_btn,
    }
}

fn control_rect(l: &Layout, control: Control) -> RectF {
    match control {
        Control::Theme(i) => l.theme_btns[i],
        Control::Layout(horizontal) => l.layout_btns[usize::from(horizontal)],
        Control::ZoomMinus => l.zoom_minus,
        Control::ZoomPlus => l.zoom_plus,
        Control::ZoomReset => l.zoom_reset,
        Control::Preset(i) => l.preset_btns[i],
        Control::NicMinus => l.nic_minus,
        Control::NicPlus => l.nic_plus,
        Control::KernelToggle => l.kernel_toggle,
        Control::PaletteToggle => l.palette_toggle,
        Control::Swatch(i) => l.swatches[i],
        Control::RestoreDefault => l.restore_btn,
        Control::CopyPalette => l.copy_btn,
        Control::Cancel => l.cancel_btn,
        Control::Save => l.save_btn,
    }
}

// ---------------------------------------------------------------------------
// 绘制辅助。配色取 docs/contracts.md 主题表；不调用 cards::theme_for
// （并行线实现中），避免设置窗依赖主面板主题结构。
// ---------------------------------------------------------------------------

struct UiColors {
    panel: Color,
    border: Color,
    border_strong: Color,
    text: Color,
    muted: Color,
    accent: Color,
    on_accent: Color,
    track: Color,
    field_bg: Color,
}

fn hex(s: &str) -> Color {
    Color::from_hex(s).unwrap_or(Color::rgb(0.5, 0.5, 0.5))
}

fn ui_colors(theme: &str) -> UiColors {
    match theme {
        "light" => UiColors {
            panel: hex("#FFFFFF").with_alpha(0.97),
            border: Color::rgba(0.0, 0.0, 0.0, 0.12),
            border_strong: Color::rgba(0.0, 0.0, 0.0, 0.25),
            text: hex("#1A1D24"),
            muted: hex("#6B7280"),
            accent: hex("#0088FF"),
            on_accent: hex("#FFFFFF"),
            track: Color::rgba(0.0, 0.0, 0.0, 0.12),
            field_bg: hex("#F5F6F8"),
        },
        "tesla" => UiColors {
            panel: hex("#1C1C1E").with_alpha(0.97),
            border: Color::rgba(1.0, 1.0, 1.0, 0.10),
            border_strong: Color::rgba(1.0, 1.0, 1.0, 0.25),
            text: hex("#FFFFFF"),
            muted: hex("#A5A5A5"),
            accent: hex("#E82127"),
            on_accent: hex("#FFFFFF"),
            track: Color::rgba(1.0, 1.0, 1.0, 0.14),
            field_bg: hex("#121212"),
        },
        "ferrari" => UiColors {
            panel: hex("#FFFFFF").with_alpha(0.97),
            border: Color::rgba(0.0, 0.0, 0.0, 0.12),
            border_strong: Color::rgba(0.0, 0.0, 0.0, 0.25),
            text: hex("#0C0C0C"),
            muted: hex("#666666"),
            accent: hex("#EF1A2D"),
            on_accent: hex("#FFFFFF"),
            track: Color::rgba(0.0, 0.0, 0.0, 0.12),
            field_bg: hex("#FAFAFA"),
        },
        // dark 及未知主题
        _ => UiColors {
            panel: hex("#16191E").with_alpha(0.97),
            border: Color::rgba(1.0, 1.0, 1.0, 0.12),
            border_strong: Color::rgba(1.0, 1.0, 1.0, 0.28),
            text: hex("#F0F0F5"),
            muted: hex("#8A919C"),
            accent: hex("#00D4FF"),
            on_accent: hex("#0F1115"),
            track: Color::rgba(1.0, 1.0, 1.0, 0.14),
            field_bg: hex("#0F1115"),
        },
    }
}

fn row_label(r: &mut Renderer, rect: RectF, text: &str, c: &UiColors, fs: f32) {
    r.text(rect, text, &TextStyle::new(12.0 * fs, c.muted).bold());
}

fn button(r: &mut Renderer, rect: RectF, label: &str, selected: bool, c: &UiColors, fs: f32) {
    if selected {
        r.fill_rounded(rect, 6.0, c.accent.with_alpha(0.18));
        r.stroke_rounded(rect, 6.0, c.accent.with_alpha(0.65), 1.0);
    } else {
        r.fill_rounded(rect, 6.0, c.field_bg.with_alpha(0.65));
        r.stroke_rounded(rect, 6.0, c.border, 1.0);
    }
    let mut style = TextStyle::new(12.5 * fs, if selected { c.accent } else { c.text })
        .align(TextAlign::Center);
    if selected {
        style = style.bold();
    }
    r.text(rect, label, &style);
}

/// EDIT 底框 + 当前值（EDIT 就位后覆盖此绘制）。
fn field_box(r: &mut Renderer, rect: RectF, value: &str, c: &UiColors, fs: f32) {
    r.fill_rounded(rect, 5.0, c.field_bg);
    r.stroke_rounded(rect, 5.0, c.border, 1.0);
    r.text(
        rect.inset(6.0, 0.0),
        value,
        &TextStyle::new(12.0 * fs, c.text),
    );
}

fn slider(r: &mut Renderer, track: RectF, t: f32, c: &UiColors) {
    let t = t.clamp(0.0, 1.0);
    r.fill_rounded(track, 3.0, c.track);
    if t > 0.0 {
        r.fill_rounded(
            RectF::new(track.x, track.y, track.w * t, track.h),
            3.0,
            c.accent,
        );
    }
    let cx = track.x + track.w * t;
    let cy = track.y + track.h / 2.0;
    r.circle(cx, cy, 8.0, Some(c.accent), Some((c.panel, 1.5)));
}

fn toggle(r: &mut Renderer, rect: RectF, on: bool, c: &UiColors) {
    let radius = rect.h / 2.0;
    r.fill_rounded(rect, radius, if on { c.accent } else { c.track });
    let knob_r = radius - 3.0;
    let cx = if on {
        rect.right() - radius
    } else {
        rect.x + radius
    };
    r.circle(
        cx,
        rect.y + radius,
        knob_r,
        Some(if on { c.on_accent } else { c.muted }),
        None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: RectF = RectF::new(0.0, 0.0, 520.0, 677.0);

    fn ui() -> SettingsUi {
        SettingsUi::new(&Settings::default())
    }

    fn click(ui: &mut SettingsUi, rect: RectF) -> SettingsAction {
        ui.on_click(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    /// 按下+抬起（Save/Cancel 抬起才执行）。
    fn click_release(ui: &mut SettingsUi, rect: RectF) -> SettingsAction {
        assert_eq!(click(ui, rect), SettingsAction::None);
        ui.on_release()
    }

    #[test]
    fn city_presets_complete() {
        assert_eq!(CITY_PRESETS.len(), 8);
        let mut names = Vec::new();
        for (name, province, city, lat, lon) in CITY_PRESETS {
            assert!(!name.is_empty());
            assert!((-90.0..=90.0).contains(lat), "{name} lat");
            assert!((-180.0..=180.0).contains(lon), "{name} lon");
            // 国内预设省市齐全，境外三城为空（旧版行为）。
            assert_eq!(province.is_empty(), city.is_empty(), "{name}");
            assert!(!names.contains(name), "duplicate {name}");
            names.push(name);
        }
        assert_eq!(CITY_PRESETS[0], ("Urumqi", "新疆", "乌鲁木齐", 43.8, 87.6));
    }

    #[test]
    fn theme_and_layout_clicks_change_draft() {
        let mut ui = ui();
        let l = layout(WIN);
        let action = click(&mut ui, l.theme_btns[1]);
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert_eq!(ui.draft().theme, "light");
        // 重复点已选中项不产生 Preview。
        assert_eq!(click(&mut ui, l.theme_btns[1]), SettingsAction::None);
        for (i, (id, _)) in THEMES.iter().enumerate() {
            click(&mut ui, l.theme_btns[i]);
            assert_eq!(ui.draft().theme, *id);
        }
        let action = click(&mut ui, l.layout_btns[1]);
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert!(ui.draft().is_horizontal());
        click(&mut ui, l.layout_btns[0]);
        assert!(!ui.draft().is_horizontal());
    }

    #[test]
    fn zoom_slider_drag_clamps_and_steps() {
        let mut ui = ui();
        let l = layout(WIN);
        let cy = l.zoom_slider.y + l.zoom_slider.h / 2.0;
        // 按下轨道右端后拖出窗口：钳制到 3.0。
        ui.on_click(l.zoom_slider.right(), cy);
        assert_eq!(ui.draft().zoom, 3.0);
        ui.on_drag(l.zoom_slider.right() + 500.0, cy);
        assert_eq!(ui.draft().zoom, 3.0);
        ui.on_drag(l.zoom_slider.x - 500.0, cy);
        assert_eq!(ui.draft().zoom, 0.3);
        assert_eq!(ui.on_release(), SettingsAction::None);
        // 路过滑杆（未经按下命中）不认领：拖动不改值。
        let mid = l.zoom_slider.x + l.zoom_slider.w / 2.0;
        assert_eq!(ui.on_drag(mid, cy), SettingsAction::None);
        assert_eq!(ui.draft().zoom, 0.3);
        // 按下命中中点：0.3+0.5*2.7=1.65，步进 0.05。
        let action = ui.on_click(mid, cy);
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert!((ui.draft().zoom - 1.65).abs() < 1e-9, "{}", ui.draft().zoom);
        ui.on_release();
        // +/- 与重置
        click(&mut ui, l.zoom_plus);
        assert!((ui.draft().zoom - 1.70).abs() < 1e-9);
        click(&mut ui, l.zoom_minus);
        click(&mut ui, l.zoom_minus);
        assert!((ui.draft().zoom - 1.60).abs() < 1e-9);
        click(&mut ui, l.zoom_reset);
        assert_eq!(ui.draft().zoom, 1.0);
    }

    #[test]
    fn strength_slider_steps_and_auto_enables() {
        let mut ui = ui();
        let l = layout(WIN);
        click(&mut ui, l.palette_toggle);
        assert!(!ui.draft().card_palette.enabled);
        let cy = l.strength_slider.y + l.strength_slider.h / 2.0;
        // 未按下路过不认领。
        assert_eq!(
            ui.on_drag(l.strength_slider.x + l.strength_slider.w * 0.3, cy),
            SettingsAction::None
        );
        assert!(!ui.draft().card_palette.enabled);
        ui.on_click(l.strength_slider.x + l.strength_slider.w * 0.3, cy);
        // 0.3*12=3.6 -> 步进 0.5 取 3.5，并自动启用。
        assert_eq!(ui.draft().card_palette.strength, 3.5);
        assert!(ui.draft().card_palette.enabled);
        ui.on_drag(l.strength_slider.right() + 30.0, cy);
        assert_eq!(ui.draft().card_palette.strength, 12.0);
    }

    #[test]
    fn hex_field_validation() {
        let mut ui = ui();
        click(&mut ui, layout(WIN).palette_toggle);
        assert!(!ui.draft().card_palette.enabled);
        let action = ui.set_text_field("hex_cpu", "#aabbcc");
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert_eq!(ui.draft().card_palette.colors.cpu, "#AABBCC");
        assert!(ui.draft().card_palette.enabled, "改色自动启用");
        // 无 # 也合法（旧版规则）。
        ui.set_text_field("hex_gpu", "112233");
        assert_eq!(ui.draft().card_palette.colors.gpu, "#112233");
        // 非法不更新。
        for bad in ["#12345", "#1234567", "#GGGGGG", "red", "", "#"] {
            assert_eq!(
                ui.set_text_field("hex_cpu", bad),
                SettingsAction::None,
                "{bad}"
            );
            assert_eq!(ui.draft().card_palette.colors.cpu, "#AABBCC");
        }
        // 五个 hex 字段各归其位。
        ui.set_text_field("hex_system", "#010203");
        ui.set_text_field("hex_frames", "#040506");
        ui.set_text_field("hex_history", "#070809");
        assert_eq!(ui.draft().card_palette.colors.system, "#010203");
        assert_eq!(ui.draft().card_palette.colors.frames, "#040506");
        assert_eq!(ui.draft().card_palette.colors.history, "#070809");
    }

    #[test]
    fn text_fields_each() {
        let mut ui = ui();
        for (field, value) in [
            ("cpu_name", "Ryzen"),
            ("gpu_name", "RTX"),
            ("network_name", "LAN"),
            ("weather_province", "广东"),
            ("weather_city", "深圳"),
        ] {
            let action = ui.set_text_field(field, value);
            assert!(matches!(action, SettingsAction::Preview(_)), "{field}");
        }
        assert_eq!(ui.draft().cpu_name, "Ryzen");
        assert_eq!(ui.draft().gpu_name, "RTX");
        assert_eq!(ui.draft().network_name, "LAN");
        assert_eq!(ui.draft().weather_province, "广东");
        assert_eq!(ui.draft().weather_city, "深圳");
        // 未知字段 / 同值不产生 Preview。
        assert_eq!(ui.set_text_field("nope", "x"), SettingsAction::None);
        assert_eq!(ui.set_text_field("cpu_name", "Ryzen"), SettingsAction::None);
    }

    #[test]
    fn preset_click_sets_location_and_weather() {
        let mut ui = ui();
        let l = layout(WIN);
        let action = click(&mut ui, l.preset_btns[3]); // Shenzhen
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert_eq!(ui.draft().location_name, "Shenzhen");
        assert_eq!(ui.draft().weather_province, "广东");
        assert_eq!(ui.draft().weather_city, "深圳");
        assert_eq!(ui.draft().latitude, 22.54);
        assert_eq!(ui.draft().longitude, 114.06);
        // 境外预设省市清空。
        click(&mut ui, l.preset_btns[5]); // Tokyo
        assert_eq!(ui.draft().location_name, "Tokyo");
        assert_eq!(ui.draft().weather_province, "");
        assert_eq!(ui.draft().weather_city, "");
    }

    #[test]
    fn nic_stepper_clamps() {
        let mut ui = ui();
        let l = layout(WIN);
        assert_eq!(ui.draft().nic_index, -1);
        assert_eq!(click(&mut ui, l.nic_minus), SettingsAction::None);
        assert_eq!(ui.draft().nic_index, -1);
        // 步进跳过不存在的 0：-1 -> 1 -> 2 ... -> 31 封顶。
        for expected in 1..=31 {
            click(&mut ui, l.nic_plus);
            assert_eq!(ui.draft().nic_index, expected);
        }
        assert_eq!(click(&mut ui, l.nic_plus), SettingsAction::None);
        assert_eq!(ui.draft().nic_index, 31);
        click(&mut ui, l.nic_minus);
        assert_eq!(ui.draft().nic_index, 30);
        // 1 再减直接回 -1（自动），不经过 0。
        ui.draft.nic_index = 1;
        click(&mut ui, l.nic_minus);
        assert_eq!(ui.draft().nic_index, -1);
        // 已选的大编号（右键菜单选的）打开设置不被 sanitize 钳掉。
        let mut s = Settings::default();
        s.nic_index = 12;
        assert_eq!(SettingsUi::new(&s).draft().nic_index, 12);
    }

    #[test]
    fn restore_default_palette() {
        let mut ui = ui();
        ui.set_text_field("hex_cpu", "#000000");
        click(&mut ui, layout(WIN).palette_toggle);
        let action = click(&mut ui, layout(WIN).restore_btn);
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert_eq!(ui.draft().card_palette, CardPaletteSettings::default());
    }

    #[test]
    fn swatch_pick_roundtrip() {
        let mut ui = ui();
        let l = layout(WIN);
        assert_eq!(click(&mut ui, l.swatches[1]), SettingsAction::None);
        assert_eq!(ui.status.as_deref(), Some("请选择颜色…"));
        assert_eq!(ui.take_color_pick_request(), Some(CardKind::Gpu));
        // 取走请求后状态行不卡「请选择颜色…」（用户取消时 app 不回填）。
        assert_eq!(ui.status, None);
        assert_eq!(ui.take_color_pick_request(), None);
        let action = ui.apply_color_pick(CardKind::Gpu, "#00ff00");
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert_eq!(ui.draft().card_palette.colors.gpu, "#00FF00");
        // 非法回填不改草稿，状态行给出明确提示。
        assert_eq!(
            ui.apply_color_pick(CardKind::Gpu, "green"),
            SettingsAction::None
        );
        assert_eq!(ui.draft().card_palette.colors.gpu, "#00FF00");
        assert_eq!(ui.status.as_deref(), Some("颜色无效，未更改。"));
        // 取消（空串）同样不卡状态。
        assert_eq!(ui.apply_color_pick(CardKind::Gpu, ""), SettingsAction::None);
        assert_eq!(ui.status.as_deref(), Some("已取消选色。"));
    }

    #[test]
    fn copy_text_matches_legacy_format() {
        let mut ui = ui();
        let l = layout(WIN);
        assert_eq!(click(&mut ui, l.copy_btn), SettingsAction::None);
        // 文案不预设剪贴板写入成功。
        assert_eq!(ui.status.as_deref(), Some("配色文本已生成。"));
        let text = ui.take_copy_text().expect("copy text");
        assert_eq!(
            text,
            "启用底色：是\n底色浓度：4%\nCPU：#3058FF\nGPU：#4EB58D\n\
             系统数据：#C9A05C\n帧指标：#9D81C3\n历史图表：#FFDE48"
        );
        assert_eq!(ui.take_copy_text(), None);
    }

    #[test]
    fn save_cancel_require_release_on_button() {
        let mut ui = ui();
        let l = layout(WIN);
        ui.set_text_field("cpu_name", "X");
        // 按下保存、拖开松手：不保存，仍 dirty。
        assert_eq!(click(&mut ui, l.save_btn), SettingsAction::None);
        ui.on_drag(5.0, 5.0);
        assert_eq!(ui.on_release(), SettingsAction::None);
        assert!(ui.is_dirty());
        // 按下保存、拖开又拖回、松手：保存。
        assert_eq!(click(&mut ui, l.save_btn), SettingsAction::None);
        ui.on_drag(5.0, 5.0);
        ui.on_drag(l.save_btn.x + 4.0, l.save_btn.y + 4.0);
        assert!(matches!(ui.on_release(), SettingsAction::Save(_)));
        // Save 不提前同步 base：写盘结果未知前仍 dirty，
        // 失败后取消可按原 base 恢复预览；成功后 app 调 mark_saved。
        assert!(ui.is_dirty());
        assert_eq!(ui.base().cpu_name, Settings::default().cpu_name);
        ui.mark_saved();
        assert!(!ui.is_dirty());
        // 按下取消、拖开松手：不取消。
        assert_eq!(click(&mut ui, l.cancel_btn), SettingsAction::None);
        ui.on_drag(l.save_btn.x + 4.0, l.save_btn.y + 4.0);
        assert_eq!(ui.on_release(), SettingsAction::None);
        // 其余按钮保持按下触发（主题）。
        assert!(matches!(
            click(&mut ui, l.theme_btns[1]),
            SettingsAction::Preview(_)
        ));
        assert_eq!(ui.on_release(), SettingsAction::None);
    }

    #[test]
    fn esc_cancel_save_and_tab_focus() {
        let mut ui = ui();
        assert_eq!(ui.on_key(VK_ESCAPE), SettingsAction::Cancel);
        // 初始焦点为保存，Enter 直接保存当前草稿。
        ui.set_text_field("cpu_name", "X");
        match ui.on_key(VK_RETURN) {
            SettingsAction::Save(s) => assert_eq!(s.cpu_name, "X"),
            other => panic!("expected Save, got {other:?}"),
        }
        assert!(ui.is_dirty(), "Save 后未 mark_saved 前 base 不变");
        ui.mark_saved();
        assert!(!ui.is_dirty(), "mark_saved 后 base 同步");
        // Tab 循环一整圈回到保存；中途 Enter 激活主题按钮。
        let start = ui.focus;
        for _ in 0..FOCUS_ORDER.len() {
            assert_eq!(ui.on_key(VK_TAB), SettingsAction::None);
        }
        assert_eq!(ui.focus, start);
        ui.focus = 1; // Theme(1) = light
        let action = ui.on_key(VK_RETURN);
        assert!(matches!(action, SettingsAction::Preview(_)));
        assert_eq!(ui.draft().theme, "light");
        // 取消按钮：按下不执行，抬起仍在按钮上才取消。
        assert_eq!(
            click_release(&mut ui, layout(WIN).cancel_btn),
            SettingsAction::Cancel
        );
        // 保存按钮返回完整草稿
        match click_release(&mut ui, layout(WIN).save_btn) {
            SettingsAction::Save(s) => assert_eq!(s, *ui.draft()),
            other => panic!("expected Save, got {other:?}"),
        }
    }

    #[test]
    fn text_fields_match_layout_and_values() {
        let ui = ui();
        let l = layout(WIN);
        let fields = ui.text_fields(WIN);
        assert_eq!(fields.len(), 10);
        let ids: Vec<&str> = fields.iter().map(|f| f.0).collect();
        assert_eq!(
            ids,
            [
                "cpu_name",
                "gpu_name",
                "network_name",
                "weather_province",
                "weather_city",
                "hex_cpu",
                "hex_gpu",
                "hex_system",
                "hex_frames",
                "hex_history"
            ]
        );
        assert_eq!(fields[0].1, l.name_fields[0]);
        assert_eq!(fields[5].1, l.hex_fields[0]);
        assert_eq!(fields[5].2, "#3058FF");
        for (_, rect, _) in &fields {
            assert!(rect.x >= WIN.x && rect.right() <= WIN.right(), "{rect:?}");
            assert!(rect.y >= WIN.y && rect.bottom() <= WIN.bottom(), "{rect:?}");
            assert!(rect.w > 40.0 && rect.h >= 20.0, "{rect:?}");
        }
    }

    #[test]
    fn layout_fits_window_and_scales_down() {
        for win in [
            WIN,
            RectF::new(0.0, 0.0, 400.0, 480.0),
            RectF::new(10.0, 20.0, 520.0, 677.0),
        ] {
            let l = layout(win);
            let mut rects: Vec<RectF> = FOCUS_ORDER.iter().map(|c| control_rect(&l, *c)).collect();
            rects.extend(l.name_fields);
            rects.extend(l.weather_fields);
            rects.extend(l.hex_fields);
            rects.push(l.zoom_slider);
            rects.push(l.strength_slider);
            for r in rects {
                assert!(
                    r.x >= win.x - 0.5 && r.right() <= win.right() + 0.5,
                    "{win:?} {r:?}"
                );
                assert!(
                    r.y >= win.y - 0.5 && r.bottom() <= win.bottom() + 0.5,
                    "{win:?} {r:?}"
                );
                assert!(r.w > 0.0 && r.h > 0.0, "{r:?}");
            }
            // 底部按钮在状态行之下、恢复/复制行之上不重叠（标准尺寸）。
            assert!(l.restore_btn.bottom() <= l.status.y + 0.5, "{win:?}");
            assert!(l.status.bottom() <= l.save_btn.y + 0.5, "{win:?}");
        }
    }

    #[test]
    fn new_sanitizes_out_of_range() {
        let mut s = Settings::default();
        s.zoom = 99.0;
        s.nic_index = 42;
        s.card_palette.strength = f64::NAN;
        s.card_palette.colors.cpu = "bogus".to_string();
        s.card_palette.colors.gpu = "#aabbcc".to_string();
        let ui = SettingsUi::new(&s);
        assert_eq!(ui.draft().zoom, 3.0);
        assert_eq!(ui.draft().nic_index, 31);
        assert_eq!(ui.draft().card_palette.strength, 4.0);
        assert_eq!(ui.draft().card_palette.colors.cpu, "#3058FF");
        assert_eq!(ui.draft().card_palette.colors.gpu, "#AABBCC");
        assert!(!ui.is_dirty());
        // sanitize 只钳 zoom 范围，不舍入改精度。
        let mut s2 = Settings::default();
        s2.zoom = 1.234567;
        assert_eq!(SettingsUi::new(&s2).draft().zoom, 1.234567);
    }
}
