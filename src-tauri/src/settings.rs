use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static FILE_LOCK: Mutex<()> = Mutex::new(());

/// 应用设置:替代 localStorage,便携模式持久化为 JSON
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppSettings {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_layout")]
    pub layout: String,
    #[serde(default = "default_zoom")]
    pub zoom: f64,
    #[serde(default = "default_cpu_name")]
    pub cpu_name: String,
    #[serde(default = "default_gpu_name")]
    pub gpu_name: String,
    #[serde(default = "default_network_name")]
    pub network_name: String,
    #[serde(default = "default_nic_index")]
    pub nic_index: i32,
    #[serde(default = "default_latitude")]
    pub latitude: f64,
    #[serde(default = "default_longitude")]
    pub longitude: f64,
    #[serde(default = "default_location_name")]
    pub location_name: String,
    /// 腾讯天气接口所需的省 / 市名称(仅覆盖国内城市)。
    /// 两个都非空时才发起请求;任一为空则天气留空不请求。
    /// latitude / longitude 仅用于设置界面回显城市预设,不再参与天气取值。
    #[serde(default = "default_weather_province")]
    pub weather_province: String,
    #[serde(default = "default_weather_city")]
    pub weather_city: String,
    #[serde(default)]
    pub card_palette: CardPaletteSettings,
}

/// 单独容错配色字段,避免一处无效值使整份设置回落到默认值。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(from = "serde_json::Value")]
pub struct CardPaletteSettings {
    pub enabled: bool,
    pub strength: f64,
    pub colors: CardPaletteColors,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(from = "serde_json::Value")]
pub struct CardPaletteColors {
    pub cpu: String,
    pub gpu: String,
    pub system: String,
    pub frames: String,
    pub history: String,
}

impl Default for CardPaletteSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            strength: 4.0,
            colors: CardPaletteColors::default(),
        }
    }
}

impl Default for CardPaletteColors {
    fn default() -> Self {
        Self {
            cpu: "#3058FF".to_string(),
            gpu: "#4EB58D".to_string(),
            system: "#C9A05C".to_string(),
            frames: "#9D81C3".to_string(),
            history: "#FFDE48".to_string(),
        }
    }
}

impl From<Value> for CardPaletteSettings {
    fn from(value: Value) -> Self {
        let mut palette = Self::default();
        if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
            palette.enabled = enabled;
        }
        if let Some(strength) = value
            .get("strength")
            .and_then(Value::as_f64)
            .filter(|strength| strength.is_finite())
        {
            palette.strength = strength.clamp(0.0, 12.0);
        }
        if let Some(colors) = value.get("colors") {
            palette.colors = CardPaletteColors::from(colors.clone());
        }
        palette
    }
}

impl From<Value> for CardPaletteColors {
    fn from(value: Value) -> Self {
        let mut colors = Self::default();
        for (kind, color) in [
            ("cpu", &mut colors.cpu),
            ("gpu", &mut colors.gpu),
            ("system", &mut colors.system),
            ("frames", &mut colors.frames),
            ("history", &mut colors.history),
        ] {
            if let Some(input) = value.get(kind).and_then(Value::as_str) {
                if input.len() == 7
                    && input.starts_with('#')
                    && input.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
                {
                    *color = input.to_ascii_uppercase();
                }
            }
        }
        colors
    }
}

fn default_theme() -> String {
    "dark".to_string()
}
fn default_layout() -> String {
    "vertical".to_string()
}
fn default_zoom() -> f64 {
    1.0
}
fn default_cpu_name() -> String {
    "CPU".to_string()
}
fn default_gpu_name() -> String {
    "GPU".to_string()
}
fn default_network_name() -> String {
    "NETWORK".to_string()
}
fn default_nic_index() -> i32 {
    -1
}
// 隐私默认:首次启动不暴露用户大致位置,使用 0,0(空岛)作为占位。
// 用户在设置面板选择城市/输入自定义坐标后才发起天气请求。
fn default_latitude() -> f64 {
    0.0
}
fn default_longitude() -> f64 {
    0.0
}
fn default_location_name() -> String {
    "—".to_string()
}
fn default_weather_province() -> String {
    "新疆".to_string()
}
fn default_weather_city() -> String {
    "乌鲁木齐".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            layout: default_layout(),
            zoom: default_zoom(),
            cpu_name: default_cpu_name(),
            gpu_name: default_gpu_name(),
            network_name: default_network_name(),
            nic_index: default_nic_index(),
            latitude: default_latitude(),
            longitude: default_longitude(),
            location_name: default_location_name(),
            weather_province: default_weather_province(),
            weather_city: default_weather_city(),
            card_palette: CardPaletteSettings::default(),
        }
    }
}

/// 缓存路径解析结果,避免每次 read/write 都做磁盘 probe
/// (用户调整 zoom 时去抖写入会高频调用此函数)
static CACHED_PATH: OnceLock<PathBuf> = OnceLock::new();

/// 获取设置文件路径:固定为 exe 同目录(便携模式),不写 AppData。
///
/// 安装目录是 `C:\Program Files\HWDash`(per-machine),程序带
/// `requireAdministrator` 清单、每次启动都会提权,所以该目录始终可写。
/// 因此不再保留 `%APPDATA%` 回退分支 —— 万一真写不进去,
/// `write_settings` 会把错误返回给前端,不会静默丢设置。
fn settings_path() -> PathBuf {
    if let Some(p) = CACHED_PATH.get() {
        return p.clone();
    }

    let resolved = resolve_settings_path();
    // OnceLock::set 仅第一次成功,后续返回 Err — 直接忽略,以已写入值为准
    let _ = CACHED_PATH.set(resolved.clone());
    resolved
}

fn resolve_settings_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("settings.json");
        }
    }
    // 仅当拿不到 current_exe 时才会走到这里
    PathBuf::from("settings.json")
}

#[tauri::command]
pub fn read_settings() -> AppSettings {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    read_settings_from_disk()
}

fn read_settings_from_disk() -> AppSettings {
    let path = settings_path();
    match fs::read_to_string(&path) {
        Ok(content) => match serde_json::from_str::<AppSettings>(&content) {
            Ok(s) => s,
            Err(e) => {
                // 解析失败时打印日志,避免静默吞错导致用户困惑(看到设置全没了)
                eprintln!(
                    "[HWDash] settings.json parse error at {}: {}. Falling back to defaults.",
                    path.display(),
                    e
                );
                AppSettings::default()
            }
        },
        Err(_) => AppSettings::default(),
    }
}

#[tauri::command]
pub fn write_settings(
    settings: AppSettings,
    base_settings: AppSettings,
    app: tauri::AppHandle,
) -> Result<AppSettings, String> {
    let _guard = FILE_LOCK.lock().map_err(|error| error.to_string())?;
    let current_settings = read_settings_from_disk();
    let settings = merge_settings(&current_settings, &base_settings, &settings);
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;

    // 原子写:临时文件名加 PID,避免多实例并发竞态
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, json).map_err(|e| e.to_string())?;

    // Windows 上 fs::rename 在目标存在时会失败,需要先删除目标
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
    }

    fs::rename(&tmp, &path).map_err(|e| {
        // 失败时清理临时文件,避免残留
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })?;
    let _ = tauri::Emitter::emit(&app, "settings-changed", &settings);
    Ok(settings)
}

fn merge_settings(
    current: &AppSettings,
    base: &AppSettings,
    incoming: &AppSettings,
) -> AppSettings {
    let mut merged = current.clone();

    macro_rules! merge_field {
        ($field:ident) => {
            if incoming.$field != base.$field {
                merged.$field = incoming.$field.clone();
            }
        };
    }

    merge_field!(theme);
    merge_field!(layout);
    merge_field!(zoom);
    merge_field!(cpu_name);
    merge_field!(gpu_name);
    merge_field!(network_name);
    merge_field!(nic_index);
    merge_field!(latitude);
    merge_field!(longitude);
    merge_field!(location_name);
    merge_field!(weather_province);
    merge_field!(weather_city);
    merge_field!(card_palette);

    merged
}

#[tauri::command]
pub fn settings_file_path() -> String {
    settings_path().to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::{merge_settings, AppSettings, CardPaletteColors, CardPaletteSettings};
    use serde_json::json;

    #[test]
    fn legacy_settings_keep_existing_values_and_default_the_palette() {
        let legacy = json!({
            "theme": "light",
            "layout": "horizontal",
            "zoom": 1.25,
            "cpu_name": "Custom CPU",
            "gpu_name": "Custom GPU",
            "network_name": "Ethernet",
            "nic_index": 7,
            "latitude": 22.54,
            "longitude": 114.06,
            "location_name": "深圳",
            "weather_province": "广东",
            "weather_city": "深圳"
        });
        let settings: AppSettings =
            serde_json::from_value(legacy.clone()).expect("legacy settings should remain readable");
        let mut expected = legacy;
        expected["card_palette"] = json!({
            "enabled": true,
            "strength": 4.0,
            "colors": {
                "cpu": "#3058FF",
                "gpu": "#4EB58D",
                "system": "#C9A05C",
                "frames": "#9D81C3",
                "history": "#FFDE48"
            }
        });

        assert_eq!(serde_json::to_value(settings).unwrap(), expected);
    }

    #[test]
    fn non_default_palette_survives_settings_json_round_trip() {
        let mut expected = serde_json::to_value(AppSettings::default()).unwrap();
        expected["theme"] = json!("light");
        expected["zoom"] = json!(1.5);
        expected["card_palette"] = json!({
            "enabled": false,
            "strength": 8.75,
            "colors": {
                "cpu": "#123456",
                "gpu": "#ABCDEF",
                "system": "#654321",
                "frames": "#FEDCBA",
                "history": "#010203"
            }
        });
        let input = serde_json::to_string(&expected).unwrap();
        let settings: AppSettings = serde_json::from_str(&input).unwrap();
        let saved = serde_json::to_string_pretty(&settings).unwrap();
        let reloaded: AppSettings = serde_json::from_str(&saved).unwrap();

        assert_eq!(serde_json::to_value(reloaded).unwrap(), expected);
    }

    #[test]
    fn partial_palette_defaults_only_missing_members() {
        let settings: AppSettings = serde_json::from_value(json!({
            "card_palette": {
                "enabled": false,
                "colors": { "gpu": "#a1b2c3" }
            }
        }))
        .unwrap();

        assert_eq!(
            settings.card_palette,
            CardPaletteSettings {
                enabled: false,
                colors: CardPaletteColors {
                    gpu: "#A1B2C3".to_string(),
                    ..CardPaletteColors::default()
                },
                ..CardPaletteSettings::default()
            }
        );
    }

    #[test]
    fn malformed_palette_containers_do_not_reset_other_settings() {
        for malformed in [
            json!(null),
            json!(false),
            json!(42),
            json!("bad"),
            json!([]),
        ] {
            let settings: AppSettings = serde_json::from_value(json!({
                "theme": "light",
                "zoom": 1.75,
                "cpu_name": "Keep this CPU",
                "weather_city": "深圳",
                "card_palette": malformed.clone()
            }))
            .expect("a malformed palette should not reject valid settings");

            assert_eq!(settings.theme, "light");
            assert_eq!(settings.zoom, 1.75);
            assert_eq!(settings.cpu_name, "Keep this CPU");
            assert_eq!(settings.weather_city, "深圳");
            assert_eq!(settings.card_palette, CardPaletteSettings::default());

            let palette: CardPaletteSettings = serde_json::from_value(json!({
                "enabled": false,
                "strength": 6.5,
                "colors": malformed
            }))
            .expect("malformed colors should not reject valid palette settings");
            assert_eq!(
                palette,
                CardPaletteSettings {
                    enabled: false,
                    strength: 6.5,
                    ..CardPaletteSettings::default()
                }
            );
        }
    }

    #[test]
    fn invalid_palette_members_fall_back_individually() {
        let settings: AppSettings = serde_json::from_value(json!({
            "theme": "light",
            "card_palette": {
                "enabled": "false",
                "strength": { "value": 8 },
                "colors": {
                    "cpu": "#123456",
                    "gpu": 123456,
                    "system": null,
                    "frames": "#abcdef",
                    "history": "#GGGGGG"
                }
            }
        }))
        .expect("invalid palette members should be repaired independently");

        assert_eq!(settings.theme, "light");
        assert_eq!(
            settings.card_palette,
            CardPaletteSettings {
                colors: CardPaletteColors {
                    cpu: "#123456".to_string(),
                    frames: "#ABCDEF".to_string(),
                    ..CardPaletteColors::default()
                },
                ..CardPaletteSettings::default()
            }
        );
    }

    #[test]
    fn palette_strength_is_clamped_without_rounding() {
        for (input, expected) in [
            (-3.0, 0.0),
            (0.0, 0.0),
            (4.25, 4.25),
            (12.0, 12.0),
            (30.0, 12.0),
        ] {
            let palette: CardPaletteSettings =
                serde_json::from_value(json!({ "strength": input })).unwrap();
            assert_eq!(palette.strength, expected);
        }
        for input in [json!(null), json!("8"), json!(true), json!([]), json!({})] {
            let palette: CardPaletteSettings =
                serde_json::from_value(json!({ "strength": input })).unwrap();
            assert_eq!(palette.strength, CardPaletteSettings::default().strength);
        }
    }

    #[test]
    fn invalid_hex_colors_do_not_replace_valid_siblings() {
        for invalid in [
            json!("#123"),
            json!("#1234567"),
            json!("123456"),
            json!("#12GG56"),
            json!(" #123456"),
            json!("#123456 "),
            json!("#１２"),
            json!(null),
            json!(false),
            json!([]),
            json!({}),
        ] {
            let palette: CardPaletteSettings = serde_json::from_value(json!({
                "enabled": false,
                "strength": 7.5,
                "colors": { "cpu": invalid, "gpu": "#ab12ef" }
            }))
            .unwrap();

            assert_eq!(
                palette,
                CardPaletteSettings {
                    enabled: false,
                    strength: 7.5,
                    colors: CardPaletteColors {
                        gpu: "#AB12EF".to_string(),
                        ..CardPaletteColors::default()
                    }
                }
            );
        }
    }

    #[test]
    fn simultaneous_window_changes_preserve_unmodified_settings() {
        let base = AppSettings::default();
        let mut current = base.clone();
        current.theme = "light".to_string();

        let mut incoming = base.clone();
        incoming.gpu_name = "Custom GPU".to_string();

        let merged = merge_settings(&current, &base, &incoming);

        assert_eq!(merged.theme, "light");
        assert_eq!(merged.gpu_name, "Custom GPU");
        assert_eq!(merged.cpu_name, base.cpu_name);
    }
}
