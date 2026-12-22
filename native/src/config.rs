//! 文件契约实现（C 线）：三份 JSON 的读写、原子替换、损坏备份、三方合并。
//! 签名冻结（见 docs/migration/contracts.md）；实现细节可自由发挥，须带单元测试。
//!
//! 行为移植自旧版 `src-tauri/src/{settings,window_state,widget_window_state}.rs`，
//! 两处按迁移计划补齐：
//! - 解析失败先把原文件备份为 `.bak` 再回默认（旧版无备份）；
//! - 写盘用临时文件 + fsync + 真原子替换（Windows `MoveFileExW`
//!   `REPLACE_EXISTING|WRITE_THROUGH`），旧版先删目标再 rename 有丢文件窗口。
//!
//! 三份文件都在 exe 同目录（便携模式，不写 AppData）。进程内用一把
//! `FILE_LOCK` 串行化三份文件的读写；跨进程靠单实例保证（见 contracts.md）。

use crate::contract::{Settings, WidgetStates, WindowState};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// settings.json 存在但读不出来（权限/锁定等非 NotFound 错误）时置位：
/// 此时内存里只有默认值，后续 write_settings 拒绝覆盖原文件，
/// 免得把读不到的真实配置冲掉。成功读到文件（或文件确实不存在）后清零。
static SETTINGS_UNREADABLE: AtomicBool = AtomicBool::new(false);
/// widget-window-state.json 同上（write_widget_states 拒绝覆盖）。
static WIDGET_STATES_UNREADABLE: AtomicBool = AtomicBool::new(false);

/// 剥掉 UTF-8 BOM：记事本等编辑器保存的 JSON 常带 BOM，
/// serde_json 不接受，剥掉后按正常 JSON 解析。
fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// 不可读文件拒绝覆盖的统一错误文案。
fn refuse_overwrite_err(path: &Path) -> String {
    format!(
        "Refusing to overwrite {}: the file exists but could not be read earlier \
         (permission/lock error), so the in-memory values are defaults. \
         Fix access to the file and restart HWDash before saving.",
        path.display()
    )
}

/// 进程内文件锁（沿用旧版 settings.rs 的 FILE_LOCK，扩到三份文件共用，
/// 避免窗口状态与设置并发写时临时文件/备份互相踩）。
static FILE_LOCK: Mutex<()> = Mutex::new(());

fn lock_files() -> MutexGuard<'static, ()> {
    // 锁里没有需要保持一致性的内存状态，poison 后直接接管即可，
    // 不要因为某次 panic 就让之后所有读写都失败。
    FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// 路径：exe 同目录，OnceLock 缓存（旧版三份文件各缓存一份，这里共用 exe_dir）
// ---------------------------------------------------------------------------

static EXE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// exe 所在目录；拿不到 `current_exe()` 时退回当前工作目录。
pub fn exe_dir() -> PathBuf {
    EXE_DIR
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        })
        .clone()
}

pub fn settings_path() -> PathBuf {
    exe_dir().join("settings.json")
}

pub fn window_state_path() -> PathBuf {
    exe_dir().join("window-state.json")
}

pub fn widget_state_path() -> PathBuf {
    exe_dir().join("widget-window-state.json")
}

// ---------------------------------------------------------------------------
// 损坏备份
// ---------------------------------------------------------------------------

/// 把损坏文件的原始字节备份到 `<原名>.bak`；`.bak` 已存在时改用
/// `<原名>.bak.<毫秒时间戳>`（仍冲突再加序号），绝不覆盖旧备份。
/// 用 `create_new` 落盘，命名与创建之间不存在覆盖窗口。
/// 备份失败只打日志，不影响回默认的主流程。
fn backup_corrupt_file(path: &Path, original_bytes: &[u8]) {
    let file_name = match path.file_name() {
        Some(name) => name.to_os_string(),
        None => return,
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let with_suffix = |suffix: &str| {
        let mut name = file_name.clone();
        name.push(suffix);
        parent.join(name)
    };

    // 去重：已有备份（.bak 或 .bak.<时间戳>…）内容与待备份字节完全相同
    // 就不新建。损坏文件每次启动都会被读一次，不去重会攒出一串时间戳备份。
    let bak_prefix = format!("{}.bak", file_name.to_string_lossy());
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name != bak_prefix && !name.starts_with(&format!("{bak_prefix}.")) {
                continue;
            }
            // 先比长度再读内容，避免无谓读大文件。
            let same_len = entry
                .metadata()
                .map(|m| m.is_file() && m.len() == original_bytes.len() as u64)
                .unwrap_or(false);
            if same_len
                && fs::read(entry.path())
                    .map(|existing| existing == original_bytes)
                    .unwrap_or(false)
            {
                eprintln!(
                    "[HWDash] Corrupt file {} already backed up as {}; skipping duplicate backup.",
                    path.display(),
                    entry.path().display()
                );
                return;
            }
        }
    }

    let mut candidates = vec![with_suffix(".bak")];
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    candidates.push(with_suffix(&format!(".bak.{stamp}")));
    for n in 1..100 {
        candidates.push(with_suffix(&format!(".bak.{stamp}.{n}")));
    }

    for candidate in candidates {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(original_bytes).and_then(|_| file.sync_all()) {
                    eprintln!(
                        "[HWDash] Failed to write backup {}: {e}",
                        candidate.display()
                    );
                    // 半截备份没有价值，删掉免得误导排查。
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                } else {
                    eprintln!(
                        "[HWDash] Corrupt file {} backed up to {}.",
                        path.display(),
                        candidate.display()
                    );
                }
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                eprintln!(
                    "[HWDash] Failed to create backup {}: {e}",
                    candidate.display()
                );
                return;
            }
        }
    }
    eprintln!(
        "[HWDash] Could not find a free backup name for {}.",
        path.display()
    );
}

// ---------------------------------------------------------------------------
// settings.json
// ---------------------------------------------------------------------------

/// 读 settings.json；缺失回默认，解析失败备份原文件（.bak）后回默认，不覆盖原文件。
pub fn read_settings() -> Settings {
    let _guard = lock_files();
    read_settings_at(&settings_path())
}

fn read_settings_at(path: &Path) -> Settings {
    read_settings_at_flagged(path, &SETTINGS_UNREADABLE)
}

fn read_settings_at_flagged(path: &Path, unreadable: &AtomicBool) -> Settings {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 文件确实不存在：回默认、不建文件（与旧版一致），写盘不受限。
            unreadable.store(false, Ordering::SeqCst);
            return Settings::default();
        }
        Err(e) => {
            // 权限/锁定等读错误：文件在但读不到，内存里只有默认值。
            // 标记不可读，后续 write_settings 拒绝覆盖，保住真实配置。
            unreadable.store(true, Ordering::SeqCst);
            eprintln!(
                "[HWDash] settings.json could not be read at {}: {e}. \
                 Falling back to defaults; saving is disabled until it can be read.",
                path.display()
            );
            return Settings::default();
        }
    };
    // 读到了字节（哪怕内容损坏）：不再是不可读状态，允许写盘
    // （损坏走备份后回默认、写合并结果的既有路径）。
    unreadable.store(false, Ordering::SeqCst);
    match serde_json::from_slice::<Settings>(strip_utf8_bom(&bytes)) {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!(
                "[HWDash] settings.json parse error at {}: {e}. Falling back to defaults.",
                path.display()
            );
            backup_corrupt_file(path, &bytes);
            Settings::default()
        }
    }
}

/// 三方合并后原子写 settings.json，返回合并结果。
pub fn write_settings(incoming: &Settings, base: &Settings) -> Result<Settings, String> {
    let _guard = lock_files();
    write_settings_at(&settings_path(), incoming, base)
}

fn write_settings_at(
    path: &Path,
    incoming: &Settings,
    base: &Settings,
) -> Result<Settings, String> {
    write_settings_at_flagged(path, incoming, base, &SETTINGS_UNREADABLE)
}

fn write_settings_at_flagged(
    path: &Path,
    incoming: &Settings,
    base: &Settings,
    unreadable: &AtomicBool,
) -> Result<Settings, String> {
    // 文件曾读不出来（权限/锁定）：拒绝用默认值覆盖真实配置。
    if unreadable.load(Ordering::SeqCst) {
        return Err(refuse_overwrite_err(path));
    }
    // 持锁读磁盘当前值再合并：多窗口并发改不同字段互不覆盖。
    // 磁盘文件损坏时 read_settings_at 已备份并回默认，合并以默认值为底；
    // 若这次读又撞上权限/锁定错误，同样拒绝覆盖。
    let disk = read_settings_at_flagged(path, unreadable);
    if unreadable.load(Ordering::SeqCst) {
        return Err(refuse_overwrite_err(path));
    }
    let mut merged = merge_settings(&disk, incoming, base);
    clamp_settings_f64(&mut merged);
    atomic_write_json(path, &merged)?;
    Ok(merged)
}

/// 写盘前钳制 settings 全部 f64：越界钳到边界，非有限（NaN/±∞）
/// 回该字段默认值。NaN/±∞ 序列化为 null 会让下次读盘整份回默认，
/// 越界 zoom/经纬度则会让绘制与天气定位失常，都在写盘这一关拦住。
fn clamp_settings_f64(settings: &mut Settings) {
    let defaults = Settings::default();
    settings.zoom = clamp_f64(settings.zoom, 0.3, 3.0, defaults.zoom);
    settings.latitude = clamp_f64(settings.latitude, -90.0, 90.0, defaults.latitude);
    settings.longitude = clamp_f64(settings.longitude, -180.0, 180.0, defaults.longitude);
    settings.card_palette.strength = clamp_f64(
        settings.card_palette.strength,
        0.0,
        12.0,
        defaults.card_palette.strength,
    );
}

fn clamp_f64(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

/// 三方合并（照旧版 merge_settings）：以磁盘当前值为底，逐字段比较
/// incoming 与 base（调用方读到的旧值），仅 incoming≠base 的字段才覆盖；
/// `card_palette` 作为整体一个字段比较。
/// 注意参数序与旧版 `(current, base, incoming)` 不同，此处按冻结签名
/// `(disk, incoming, base)`。
pub fn merge_settings(disk: &Settings, incoming: &Settings, base: &Settings) -> Settings {
    let mut merged = disk.clone();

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

// ---------------------------------------------------------------------------
// window-state.json
// ---------------------------------------------------------------------------

/// 缺失/损坏回 `None`（损坏不备份，与旧版一致；位置恢复的回退在窗口层做）。
pub fn read_window_state() -> Option<WindowState> {
    let _guard = lock_files();
    read_window_state_at(&window_state_path())
}

fn read_window_state_at(path: &Path) -> Option<WindowState> {
    let bytes = fs::read(path).ok()?;
    match serde_json::from_slice::<WindowState>(strip_utf8_bom(&bytes)) {
        Ok(state) => Some(state),
        Err(e) => {
            eprintln!(
                "[HWDash] window-state.json parse error at {}: {e}. Ignoring.",
                path.display()
            );
            None
        }
    }
}

pub fn write_window_state(state: &WindowState) -> Result<(), String> {
    let _guard = lock_files();
    write_window_state_at(&window_state_path(), state)
}

fn write_window_state_at(path: &Path, state: &WindowState) -> Result<(), String> {
    atomic_write_json(path, state)
}

// ---------------------------------------------------------------------------
// widget-window-state.json
// ---------------------------------------------------------------------------

/// 缺失回空表；损坏备份 `.bak` 后回空表（旧版无备份，此为补齐）。
pub fn read_widget_states() -> WidgetStates {
    let _guard = lock_files();
    read_widget_states_at(&widget_state_path())
}

fn read_widget_states_at(path: &Path) -> WidgetStates {
    read_widget_states_at_flagged(path, &WIDGET_STATES_UNREADABLE)
}

fn read_widget_states_at_flagged(path: &Path, unreadable: &AtomicBool) -> WidgetStates {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            unreadable.store(false, Ordering::SeqCst);
            return WidgetStates::new();
        }
        Err(e) => {
            // 与 settings 同理：文件在但读不到，标记不可读，
            // 后续 write_widget_states 拒绝用空表覆盖真实记录。
            unreadable.store(true, Ordering::SeqCst);
            eprintln!(
                "[HWDash] Widget window state could not be read at {}: {e}. \
                 Saving is disabled until it can be read.",
                path.display()
            );
            return WidgetStates::new();
        }
    };
    unreadable.store(false, Ordering::SeqCst);
    match serde_json::from_slice::<WidgetStates>(strip_utf8_bom(&bytes)) {
        Ok(states) => states,
        Err(e) => {
            eprintln!(
                "[HWDash] Widget window state could not be read at {}: {e}",
                path.display()
            );
            backup_corrupt_file(path, &bytes);
            WidgetStates::new()
        }
    }
}

/// 整表写盘；每条记录的 zoom 钳制到 [0.5, 2.0]（旧版 set_zoom 的钳制，
/// 这里在写盘统一做）。非有限 zoom（NaN/±∞）写成 1.0：NaN 序列化为
/// null 会让整表下次读不回来，±∞ 同理。
pub fn write_widget_states(states: &WidgetStates) -> Result<(), String> {
    let _guard = lock_files();
    write_widget_states_at(&widget_state_path(), states)
}

fn write_widget_states_at(path: &Path, states: &WidgetStates) -> Result<(), String> {
    write_widget_states_at_flagged(path, states, &WIDGET_STATES_UNREADABLE)
}

fn write_widget_states_at_flagged(
    path: &Path,
    states: &WidgetStates,
    unreadable: &AtomicBool,
) -> Result<(), String> {
    if unreadable.load(Ordering::SeqCst) {
        return Err(refuse_overwrite_err(path));
    }
    let mut clamped = states.clone();
    for state in clamped.values_mut() {
        state.zoom = if state.zoom.is_finite() {
            state.zoom.clamp(0.5, 2.0)
        } else {
            1.0
        };
    }
    atomic_write_json(path, &clamped)
}

// ---------------------------------------------------------------------------
// 原子写
// ---------------------------------------------------------------------------

/// 临时文件 + 原子替换写 JSON（Windows 用 MoveFileExW REPLACE_EXISTING）。
///
/// 临时名 = 原名 + `.tmp.{pid}`（如 `settings.json.tmp.1234`，与旧版一致），
/// 与目标同目录，保证替换不跨卷。写完 flush + `sync_all` 后再替换；
/// Windows 用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)`
/// 一步替换（旧版先删后 rename，中间崩溃会丢文件），非 Windows 用 rename。
/// 任一步失败都清理临时文件并返回 `Err(String)`。
pub fn atomic_write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| format!("Invalid file path: {}", path.display()))?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);

    let write_tmp = |tmp: &Path| -> Result<(), String> {
        let mut file = fs::File::create(tmp)
            .map_err(|e| format!("Failed to create {}: {e}", tmp.display()))?;
        file.write_all(json.as_bytes())
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("Failed to write {}: {e}", tmp.display()))
        // file 在此 drop，句柄关闭后再做替换（Windows 上必需）。
    };
    if let Err(e) = write_tmp(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file(tmp: &Path, path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let tmp_wide: Vec<u16> = tmp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let path_wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 两个缓冲区都是 NUL 结尾的宽字符串，调用期间保持存活。
    unsafe {
        MoveFileExW(
            PCWSTR(tmp_wide.as_ptr()),
            PCWSTR(path_wide.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| format!("Failed to replace {}: {e}", path.display()))
}

#[cfg(not(windows))]
fn replace_file(tmp: &Path, path: &Path) -> Result<(), String> {
    fs::rename(tmp, path).map_err(|e| format!("Failed to replace {}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// 测试（Linux 可跑：临时目录用 std::env::temp_dir 下唯一子目录，无 dev-dependency）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{CardPaletteColors, CardPaletteSettings, WidgetState};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 唯一临时目录，Drop 时清理。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "hwdash-config-test-{test}-{}-{stamp}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        /// 目录下文件名列表（排序后），用于断言备份/临时文件残留。
        fn file_names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // --- settings：往返与旧配置兼容 -------------------------------------

    #[test]
    fn default_settings_round_trip_through_file() {
        let dir = TempDir::new("default-round-trip");
        let path = dir.join("settings.json");

        // 缺失回默认，且不建文件。
        assert_eq!(read_settings_at(&path), Settings::default());
        assert!(!path.exists());

        let written = write_settings_at(&path, &Settings::default(), &Settings::default())
            .expect("write default settings");
        assert_eq!(written, Settings::default());
        assert_eq!(read_settings_at(&path), Settings::default());
        // 临时文件不应残留。
        assert_eq!(dir.file_names(), vec!["settings.json"]);
    }

    #[test]
    fn legacy_settings_keep_existing_values_and_default_the_palette() {
        // 移植旧 settings.rs 测试：无 card_palette 的旧配置可读，补默认配色。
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
        let settings: Settings =
            serde_json::from_value(legacy.clone()).expect("legacy settings should remain readable");
        let mut expected = legacy.clone();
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

        // 同一份旧配置走文件路径读同样成立。
        let dir = TempDir::new("legacy-file");
        let path = dir.join("settings.json");
        fs::write(&path, serde_json::to_string(&legacy).unwrap()).unwrap();
        let from_file = read_settings_at(&path);
        assert_eq!(from_file.theme, "light");
        assert_eq!(from_file.card_palette, CardPaletteSettings::default());
    }

    #[test]
    fn non_default_palette_survives_settings_json_round_trip() {
        // 移植旧 settings.rs 测试。
        let mut expected = serde_json::to_value(Settings::default()).unwrap();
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
        let settings: Settings = serde_json::from_str(&input).unwrap();
        let saved = serde_json::to_string_pretty(&settings).unwrap();
        let reloaded: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(serde_json::to_value(reloaded).unwrap(), expected);
    }

    // --- settings：配色容错（移植旧测试，类型已在 contract.rs，此处锁行为） ---

    #[test]
    fn partial_palette_defaults_only_missing_members() {
        let settings: Settings = serde_json::from_value(json!({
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
            let settings: Settings = serde_json::from_value(json!({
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
        let settings: Settings = serde_json::from_value(json!({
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

    // --- settings：三方合并 ---------------------------------------------

    #[test]
    fn simultaneous_window_changes_preserve_unmodified_settings() {
        // 移植旧 settings.rs 测试（参数序按冻结签名 disk/incoming/base）。
        let base = Settings::default();
        let mut disk = base.clone();
        disk.theme = "light".to_string();
        let mut incoming = base.clone();
        incoming.gpu_name = "Custom GPU".to_string();

        let merged = merge_settings(&disk, &incoming, &base);
        assert_eq!(merged.theme, "light");
        assert_eq!(merged.gpu_name, "Custom GPU");
        assert_eq!(merged.cpu_name, base.cpu_name);
    }

    #[test]
    fn merge_card_palette_is_compared_as_a_whole() {
        let base = Settings::default();
        // 磁盘上别人改了配色，incoming 没动配色只改了主题 → 配色保留磁盘值。
        let mut disk = base.clone();
        disk.card_palette.colors.cpu = "#111111".to_string();
        let mut incoming = base.clone();
        incoming.theme = "light".to_string();
        let merged = merge_settings(&disk, &incoming, &base);
        assert_eq!(merged.theme, "light");
        assert_eq!(merged.card_palette.colors.cpu, "#111111");

        // incoming 改了配色 → 整体覆盖磁盘配色。
        let mut incoming2 = base.clone();
        incoming2.card_palette.enabled = false;
        let merged2 = merge_settings(&disk, &incoming2, &base);
        assert!(!merged2.card_palette.enabled);
        assert_eq!(
            merged2.card_palette.colors.cpu,
            CardPaletteColors::default().cpu
        );
    }

    #[test]
    fn write_settings_merges_concurrent_changes_to_different_fields() {
        let dir = TempDir::new("merge-concurrent");
        let path = dir.join("settings.json");
        let base = Settings::default();
        write_settings_at(&path, &base, &base).unwrap();

        // 窗口 A 基于 base 改主题并落盘。
        let mut a = base.clone();
        a.theme = "light".to_string();
        write_settings_at(&path, &a, &base).unwrap();

        // 窗口 B 仍拿旧 base，只改 GPU 名 → 不应覆盖 A 的主题。
        let mut b = base.clone();
        b.gpu_name = "Custom GPU".to_string();
        let merged = write_settings_at(&path, &b, &base).unwrap();
        assert_eq!(merged.theme, "light");
        assert_eq!(merged.gpu_name, "Custom GPU");
        assert_eq!(read_settings_at(&path), merged);
    }

    // --- settings：损坏备份 ---------------------------------------------

    #[test]
    fn corrupt_settings_backed_up_defaults_returned_original_untouched() {
        let dir = TempDir::new("corrupt-settings");
        let path = dir.join("settings.json");
        let corrupt = "{ this is not json";
        fs::write(&path, corrupt).unwrap();

        assert_eq!(read_settings_at(&path), Settings::default());
        // 原文件未被改写，备份内容与原文件一致。
        assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).unwrap(),
            corrupt
        );
    }

    #[test]
    fn corrupt_backup_never_overwrites_existing_bak() {
        let dir = TempDir::new("corrupt-bak-exists");
        let path = dir.join("settings.json");
        fs::write(dir.join("settings.json.bak"), "older backup").unwrap();
        fs::write(&path, "garbage!!").unwrap();

        assert_eq!(read_settings_at(&path), Settings::default());
        // 旧备份原样保留，新备份带时间戳后缀另存。
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).unwrap(),
            "older backup"
        );
        let names = dir.file_names();
        assert_eq!(names.len(), 3, "files: {names:?}");
        let stamped = names
            .iter()
            .find(|n| n.starts_with("settings.json.bak."))
            .expect("timestamped backup should exist");
        assert_eq!(fs::read_to_string(dir.join(stamped)).unwrap(), "garbage!!");
        assert_eq!(fs::read_to_string(&path).unwrap(), "garbage!!");
    }

    #[test]
    fn write_after_corrupt_settings_backs_up_then_writes_merged() {
        let dir = TempDir::new("write-after-corrupt");
        let path = dir.join("settings.json");
        fs::write(&path, "{\"zoom\": \"big\"}").unwrap();

        let base = Settings::default();
        let mut incoming = base.clone();
        incoming.theme = "light".to_string();
        let merged = write_settings_at(&path, &incoming, &base).unwrap();
        assert_eq!(merged.theme, "light");
        assert_eq!(read_settings_at(&path), merged);
        // 损坏原件已备份，没有被静默吞掉。
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).unwrap(),
            "{\"zoom\": \"big\"}"
        );
    }

    // --- window-state ----------------------------------------------------

    #[test]
    fn window_state_round_trip_and_missing_or_corrupt() {
        let dir = TempDir::new("window-state");
        let path = dir.join("window-state.json");

        assert_eq!(read_window_state_at(&path), None);

        let state = WindowState {
            x: -1920,
            y: 120,
            monitor_name: Some(r"\\.\DISPLAY2".to_string()),
            offset_x: 40,
            offset_y: 120,
        };
        write_window_state_at(&path, &state).unwrap();
        assert_eq!(read_window_state_at(&path), Some(state));

        // 旧版最小存档（只有 x/y）可读，其余字段回默认。
        fs::write(&path, r#"{"x": 10, "y": -5}"#).unwrap();
        assert_eq!(
            read_window_state_at(&path),
            Some(WindowState {
                x: 10,
                y: -5,
                monitor_name: None,
                offset_x: 0,
                offset_y: 0,
            })
        );

        // 损坏回 None，不备份（与旧版一致）。
        fs::write(&path, "nope").unwrap();
        assert_eq!(read_window_state_at(&path), None);
        assert_eq!(dir.file_names(), vec!["window-state.json"]);
    }

    // --- widget-window-state ---------------------------------------------

    #[test]
    fn widget_states_round_trip() {
        let dir = TempDir::new("widget-round-trip");
        let path = dir.join("widget-window-state.json");

        assert!(read_widget_states_at(&path).is_empty());

        let mut states = WidgetStates::new();
        let mut cpu = WidgetState::new(-800, 60, 320, 240);
        cpu.monitor_name = Some(r"\\.\DISPLAY1".to_string());
        cpu.offset_x = 1120;
        cpu.offset_y = 60;
        cpu.zoom = 1.25;
        cpu.attached_to_main = true;
        cpu.attached_offset_y = 300;
        cpu.attached_width_ratio = Some(1.0);
        cpu.attached_height_ratio = Some(0.5);
        cpu.attached_main_height = Some(900);
        cpu.attached_offset_y_ratio = Some(0.33);
        states.insert("cpu".to_string(), cpu);
        states.insert("gpu".to_string(), WidgetState::new(100, 100, 300, 200));

        write_widget_states_at(&path, &states).unwrap();
        assert_eq!(read_widget_states_at(&path), states);

        // 旧版存档缺 zoom/贴附字段时回默认。
        fs::write(
            &path,
            r#"{"cpu": {"x": 1, "y": 2, "width": 300, "height": 200}}"#,
        )
        .unwrap();
        let loaded = read_widget_states_at(&path);
        assert_eq!(loaded["cpu"].zoom, 1.0);
        assert!(!loaded["cpu"].attached_to_main);
    }

    #[test]
    fn widget_zoom_is_clamped_on_write() {
        let dir = TempDir::new("widget-zoom-clamp");
        let path = dir.join("widget-window-state.json");

        let mut states = WidgetStates::new();
        for (id, zoom) in [
            ("cpu", 0.1),
            ("gpu", 5.0),
            ("system", 1.5),
            ("frames", f64::NAN),
            ("history", f64::INFINITY),
        ] {
            let mut state = WidgetState::new(0, 0, 100, 100);
            state.zoom = zoom;
            states.insert(id.to_string(), state);
        }
        write_widget_states_at(&path, &states).unwrap();

        let loaded = read_widget_states_at(&path);
        assert_eq!(loaded["cpu"].zoom, 0.5);
        assert_eq!(loaded["gpu"].zoom, 2.0);
        assert_eq!(loaded["system"].zoom, 1.5);
        // 非有限值不写成 null 毒化整表。
        assert_eq!(loaded["frames"].zoom, 1.0);
        assert_eq!(loaded["history"].zoom, 1.0);
    }

    #[test]
    fn corrupt_widget_states_backed_up_and_return_empty() {
        let dir = TempDir::new("widget-corrupt");
        let path = dir.join("widget-window-state.json");
        // 单条记录缺必填字段 → 整表解析失败（与旧版一致）。
        let corrupt = r#"{"cpu": {"x": 1}}"#;
        fs::write(&path, corrupt).unwrap();

        assert!(read_widget_states_at(&path).is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);
        assert_eq!(
            fs::read_to_string(dir.join("widget-window-state.json.bak")).unwrap(),
            corrupt
        );
    }

    // --- BOM / 不可读拒绝覆盖 / f64 钳制 / 备份去重 -----------------------

    #[test]
    fn utf8_bom_is_stripped_before_parsing_all_three_files() {
        let dir = TempDir::new("bom");
        let bom = [0xEF, 0xBB, 0xBF];

        let settings_path = dir.join("settings.json");
        let mut bytes = bom.to_vec();
        bytes.extend_from_slice(br#"{"theme": "light", "zoom": 1.5}"#);
        fs::write(&settings_path, &bytes).unwrap();
        let settings = read_settings_at(&settings_path);
        assert_eq!(settings.theme, "light");
        assert_eq!(settings.zoom, 1.5);
        // 带 BOM 且能解析的文件不产生备份。
        assert!(!dir.join("settings.json.bak").exists());

        let window_path = dir.join("window-state.json");
        let mut bytes = bom.to_vec();
        bytes.extend_from_slice(br#"{"x": 10, "y": -5}"#);
        fs::write(&window_path, &bytes).unwrap();
        assert_eq!(
            read_window_state_at(&window_path).map(|s| (s.x, s.y)),
            Some((10, -5))
        );

        let widget_path = dir.join("widget-window-state.json");
        let mut bytes = bom.to_vec();
        bytes.extend_from_slice(br#"{"cpu": {"x": 1, "y": 2, "width": 300, "height": 200}}"#);
        fs::write(&widget_path, &bytes).unwrap();
        assert_eq!(read_widget_states_at(&widget_path)["cpu"].width, 300);
    }

    #[test]
    fn unreadable_settings_refuses_overwrite_until_readable_again() {
        let dir = TempDir::new("settings-unreadable");
        // 路径是一个目录：fs::read 必然失败且不是 NotFound，
        // 跨平台模拟权限/锁定读错误。
        let path = dir.join("settings.json");
        fs::create_dir_all(&path).unwrap();
        let unreadable = AtomicBool::new(false);

        assert_eq!(
            read_settings_at_flagged(&path, &unreadable),
            Settings::default()
        );
        assert!(unreadable.load(Ordering::SeqCst));

        let err = write_settings_at_flagged(
            &path,
            &Settings::default(),
            &Settings::default(),
            &unreadable,
        )
        .expect_err("write must refuse to overwrite an unreadable file");
        assert!(err.contains("Refusing to overwrite"), "{err}");
        assert!(path.is_dir(), "original file must be untouched");

        // 文件消失（NotFound）后标记清零，写盘恢复。
        fs::remove_dir_all(&path).unwrap();
        assert_eq!(
            read_settings_at_flagged(&path, &unreadable),
            Settings::default()
        );
        assert!(!unreadable.load(Ordering::SeqCst));
        write_settings_at_flagged(
            &path,
            &Settings::default(),
            &Settings::default(),
            &unreadable,
        )
        .expect("write should succeed once the file is gone/readable");
        assert!(path.is_file());
    }

    #[test]
    fn unreadable_widget_states_refuses_overwrite() {
        let dir = TempDir::new("widget-unreadable");
        let path = dir.join("widget-window-state.json");
        fs::create_dir_all(&path).unwrap();
        let unreadable = AtomicBool::new(false);

        assert!(read_widget_states_at_flagged(&path, &unreadable).is_empty());
        assert!(unreadable.load(Ordering::SeqCst));

        let err = write_widget_states_at_flagged(&path, &WidgetStates::new(), &unreadable)
            .expect_err("write must refuse to overwrite an unreadable file");
        assert!(err.contains("Refusing to overwrite"), "{err}");
        assert!(path.is_dir(), "original file must be untouched");
    }

    #[test]
    fn settings_f64_fields_are_clamped_on_write() {
        let dir = TempDir::new("settings-f64-clamp");
        let path = dir.join("settings.json");
        let base = Settings::default();

        // 越界钳到边界、非有限回默认（zoom/strength 默认 1.0/4.0，经纬度 0.0）。
        let mut incoming = base.clone();
        incoming.zoom = f64::NAN;
        incoming.latitude = 999.0;
        incoming.longitude = -999.0;
        incoming.card_palette.strength = f64::INFINITY;
        let merged = write_settings_at(&path, &incoming, &base).unwrap();
        assert_eq!(merged.zoom, 1.0);
        assert_eq!(merged.latitude, 90.0);
        assert_eq!(merged.longitude, -180.0);
        assert_eq!(merged.card_palette.strength, 4.0);
        // 落盘值与返回的合并结果一致（不写 null 毒化下次读盘）。
        assert_eq!(read_settings_at(&path), merged);

        // 另一侧边界。
        let mut incoming2 = merged.clone();
        incoming2.zoom = 0.01;
        incoming2.latitude = f64::NEG_INFINITY;
        incoming2.longitude = 181.0;
        incoming2.card_palette.strength = -5.0;
        let merged2 = write_settings_at(&path, &incoming2, &merged).unwrap();
        assert_eq!(merged2.zoom, 0.3);
        assert_eq!(merged2.latitude, 0.0);
        assert_eq!(merged2.longitude, 180.0);
        assert_eq!(merged2.card_palette.strength, 0.0);

        let mut incoming3 = merged2.clone();
        incoming3.zoom = 100.0;
        incoming3.card_palette.strength = 100.0;
        let merged3 = write_settings_at(&path, &incoming3, &merged2).unwrap();
        assert_eq!(merged3.zoom, 3.0);
        assert_eq!(merged3.card_palette.strength, 12.0);
    }

    #[test]
    fn corrupt_backup_dedupes_identical_content() {
        let dir = TempDir::new("corrupt-backup-dedup");
        let path = dir.join("settings.json");
        fs::write(&path, "garbage!!").unwrap();

        // 同一份损坏内容反复读，只留一份备份，不攒时间戳备份。
        assert_eq!(read_settings_at(&path), Settings::default());
        assert_eq!(read_settings_at(&path), Settings::default());
        assert_eq!(read_settings_at(&path), Settings::default());
        assert_eq!(dir.file_names(), vec!["settings.json", "settings.json.bak"]);
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).unwrap(),
            "garbage!!"
        );

        // 内容变了才再备份一份（带时间戳后缀，不覆盖旧备份）。
        fs::write(&path, "different garbage").unwrap();
        assert_eq!(read_settings_at(&path), Settings::default());
        let names = dir.file_names();
        assert_eq!(names.len(), 3, "files: {names:?}");
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).unwrap(),
            "garbage!!"
        );
    }

    // --- atomic_write_json ------------------------------------------------

    #[test]
    fn atomic_write_replaces_existing_and_leaves_no_tmp() {
        let dir = TempDir::new("atomic-replace");
        let path = dir.join("nested/settings.json");
        // 父目录不存在时自动创建。
        atomic_write_json(&path, &json!({"a": 1})).unwrap();
        atomic_write_json(&path, &json!({"a": 2})).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            serde_json::to_string_pretty(&json!({"a": 2})).unwrap()
        );
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["settings.json"]);
    }

    #[test]
    fn atomic_write_failure_cleans_up_tmp() {
        let dir = TempDir::new("atomic-failure");
        // 目标是一个已存在的目录，替换必然失败；临时文件应被清理。
        let path = dir.join("settings.json");
        fs::create_dir_all(&path).unwrap();
        let result = atomic_write_json(&path, &Settings::default());
        assert!(result.is_err(), "expected Err, got {result:?}");
        assert_eq!(dir.file_names(), vec!["settings.json"]);
    }
}
