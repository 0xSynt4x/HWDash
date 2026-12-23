//! 文件契约实现（C 线）：三份 JSON 的读写、原子替换、损坏备份、三方合并。
//! 签名冻结（见 docs/contracts.md）；实现细节可自由发挥，须带单元测试。
//!
//! 行为移植自旧版 `src-tauri/src/{settings,window_state,widget_window_state}.rs`，
//! 两处按迁移计划补齐：
//! - 解析失败先把原文件备份为 `.bak` 再回默认（旧版无备份）；
//! - 写盘用临时文件 + fsync + 真原子替换（Windows `MoveFileExW`
//!   `REPLACE_EXISTING|WRITE_THROUGH`），旧版先删目标再 rename 有丢文件窗口。
//!
//! 三份文件都在 exe 同目录的 `config/` 子目录（便携模式，不写 AppData；
//! 旧版散在 exe 同目录的文件首次访问时自动迁移进 `config/`）。进程内用一把
//! `FILE_LOCK` 串行化三份文件的读写；跨进程靠单实例保证（见 contracts.md）。

use crate::contract::{Settings, WidgetState, WidgetStates, WindowState};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// 配置文件大小上限：正常三份 JSON 都只有几 KB，超限视为损坏
/// （备份后回默认），防止异常大文件把读盘/解析内存打爆。
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// settings 未知字段暂存（按路径）：contract::Settings 没有 flatten extra
/// 字段（本线不能改 contract），读盘时把未知键按文件路径暂存，
/// write_settings 时合并回写，升级/降级不丢新版字段。
/// 三方合并只管已知字段，未知字段以磁盘当前值为准（write 内部重读刷新）。
static SETTINGS_EXTRA_FIELDS: Mutex<
    Option<HashMap<PathBuf, serde_json::Map<String, serde_json::Value>>>,
> = Mutex::new(None);
/// widget 记录未知字段暂存（按路径 → 卡片 id → 未知键），同上。
static WIDGET_EXTRA_FIELDS: Mutex<
    Option<HashMap<PathBuf, HashMap<String, serde_json::Map<String, serde_json::Value>>>>,
> = Mutex::new(None);

fn store_extra<T: Clone>(
    store: &Mutex<Option<HashMap<PathBuf, T>>>,
    path: &Path,
    extra: T,
    is_empty: bool,
) {
    if let Ok(mut guard) = store.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        if is_empty {
            map.remove(path);
        } else {
            map.insert(path.to_path_buf(), extra);
        }
    }
}

fn load_extra<T: Clone>(store: &Mutex<Option<HashMap<PathBuf, T>>>, path: &Path) -> Option<T> {
    store
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().and_then(|map| map.get(path).cloned()))
}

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

/// 并行对照模式（HWDASH_PARALLEL=1）配置文件名加 -parallel 后缀，
/// 与正式版隔离（同目录同时运行不互踩）；正式版文件名不变。
pub fn parallel_file_name(base: &str, parallel: bool) -> String {
    if !parallel {
        return base.to_string();
    }
    match base.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}-parallel.{ext}"),
        None => format!("{base}-parallel"),
    }
}

/// 配置 JSON 路径：exe 同目录 `config/` 子目录。旧版文件散在 exe
/// 同目录时自动迁移（新位置已有则以新位置为准、旧文件不动）；
/// 迁移失败（权限等）回退旧路径继续读写，不丢配置。
/// `.bak` 备份随主文件一并迁移。
fn migrate_legacy_config(dir: &Path, name: &str) -> PathBuf {
    let new_path = dir.join("config").join(name);
    let old_path = dir.join(name);
    if !new_path.exists() && old_path.is_file() {
        let moved = new_path
            .parent()
            .map(fs::create_dir_all)
            .transpose()
            .is_ok()
            && fs::rename(&old_path, &new_path).is_ok();
        if moved {
            let old_bak = dir.join(format!("{name}.bak"));
            let new_bak = dir.join("config").join(format!("{name}.bak"));
            if old_bak.is_file() && !new_bak.exists() {
                let _ = fs::rename(&old_bak, &new_bak);
            }
        }
    }
    if new_path.exists() || !old_path.is_file() {
        new_path
    } else {
        old_path
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn config_path(base: &str) -> PathBuf {
    let name = parallel_file_name(base, crate::collector::parallel_enabled());
    migrate_legacy_config(&exe_dir(), &name)
}

pub fn settings_path() -> PathBuf {
    config_path("settings.json")
}

pub fn window_state_path() -> PathBuf {
    config_path("window-state.json")
}

pub fn widget_state_path() -> PathBuf {
    config_path("widget-window-state.json")
}

/// 报错日志路径：留在 exe 同目录（不进 config/，出问题时一眼可见；
/// 并行模式同样加后缀隔离）。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn error_log_path() -> PathBuf {
    exe_dir().join(parallel_file_name(
        "hwdash-error.log",
        crate::collector::parallel_enabled(),
    ))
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

/// 带大小上限读配置文件。超限返回 TooLarge（调用方按损坏处理：
/// 备份原件后回默认），不把超大文件整份读进内存。
enum ConfigRead {
    Bytes(Vec<u8>),
    NotFound,
    Unreadable(std::io::Error),
    TooLarge(u64),
}

fn read_config_capped(path: &Path) -> ConfigRead {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() > MAX_CONFIG_BYTES => {
            return ConfigRead::TooLarge(meta.len());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConfigRead::NotFound,
        Err(e) => return ConfigRead::Unreadable(e),
    }
    match fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            // take 上限+1：metadata 与读之间文件被换大也兜得住。
            match file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes) {
                Ok(_) if bytes.len() as u64 > MAX_CONFIG_BYTES => {
                    ConfigRead::TooLarge(bytes.len() as u64)
                }
                Ok(_) => ConfigRead::Bytes(bytes),
                Err(e) => ConfigRead::Unreadable(e),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConfigRead::NotFound,
        Err(e) => ConfigRead::Unreadable(e),
    }
}

/// 超限文件的备份：流式 copy 到 .bak 候选名，不整份读进内存。
fn backup_oversized_file(path: &Path) {
    let Some(file_name) = path.file_name() else {
        return;
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    for suffix in [".bak".to_string(), format!(".bak.{stamp}")] {
        let mut name = file_name.to_os_string();
        name.push(&suffix);
        let candidate = parent.join(name);
        if candidate.exists() {
            continue;
        }
        match fs::copy(path, &candidate) {
            Ok(_) => {
                eprintln!(
                    "[HWDash] Oversized file {} backed up to {}.",
                    path.display(),
                    candidate.display()
                );
                return;
            }
            Err(e) => {
                eprintln!(
                    "[HWDash] Failed to back up oversized {}: {e}",
                    path.display()
                );
                return;
            }
        }
    }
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

/// 逐字段容错解析 settings：单字段类型错误只回退该字段默认值，
/// 其余字段照常生效，不再整份回默认。顶层不是 JSON 对象才算整份损坏。
/// 未知字段单独返回，调用方暂存后在写盘时合并回写。
fn parse_settings_tolerant(
    bytes: &[u8],
) -> Result<(Settings, serde_json::Map<String, serde_json::Value>), String> {
    let value: serde_json::Value =
        serde_json::from_slice(strip_utf8_bom(bytes)).map_err(|e| e.to_string())?;
    let serde_json::Value::Object(mut object) = value else {
        return Err("settings.json top level is not a JSON object".to_string());
    };
    let mut settings = Settings::default();
    macro_rules! field {
        ($name:literal, $target:expr) => {
            if let Some(raw) = object.remove($name) {
                match serde_json::from_value(raw) {
                    Ok(parsed) => $target = parsed,
                    Err(e) => eprintln!(
                        "[HWDash] settings.json field `{}` is invalid ({e}); using default.",
                        $name
                    ),
                }
            }
        };
    }
    field!("theme", settings.theme);
    field!("layout", settings.layout);
    field!("zoom", settings.zoom);
    field!("cpu_name", settings.cpu_name);
    field!("gpu_name", settings.gpu_name);
    field!("network_name", settings.network_name);
    field!("nic_index", settings.nic_index);
    field!("latitude", settings.latitude);
    field!("longitude", settings.longitude);
    field!("location_name", settings.location_name);
    field!("weather_province", settings.weather_province);
    field!("weather_city", settings.weather_city);
    // card_palette 自身已是容错解析（From<Value>），任意类型都不会 Err。
    field!("card_palette", settings.card_palette);
    field!("kernel_sensors", settings.kernel_sensors);
    Ok((settings, object))
}

fn read_settings_at_flagged(path: &Path, unreadable: &AtomicBool) -> Settings {
    let bytes = match read_config_capped(path) {
        ConfigRead::Bytes(bytes) => bytes,
        ConfigRead::NotFound => {
            // 文件确实不存在：回默认、不建文件（与旧版一致），写盘不受限。
            unreadable.store(false, Ordering::SeqCst);
            store_extra(&SETTINGS_EXTRA_FIELDS, path, Default::default(), true);
            return Settings::default();
        }
        ConfigRead::TooLarge(len) => {
            // 超限按损坏处理：备份原件后回默认，允许后续写盘覆盖。
            unreadable.store(false, Ordering::SeqCst);
            eprintln!(
                "[HWDash] settings.json at {} is {len} bytes (limit {MAX_CONFIG_BYTES}); \
                 treating as corrupt.",
                path.display()
            );
            backup_oversized_file(path);
            store_extra(&SETTINGS_EXTRA_FIELDS, path, Default::default(), true);
            return Settings::default();
        }
        ConfigRead::Unreadable(e) => {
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
    match parse_settings_tolerant(&bytes) {
        Ok((settings, extra)) => {
            let empty = extra.is_empty();
            store_extra(&SETTINGS_EXTRA_FIELDS, path, extra, empty);
            settings
        }
        Err(e) => {
            eprintln!(
                "[HWDash] settings.json parse error at {}: {e}. Falling back to defaults.",
                path.display()
            );
            backup_corrupt_file(path, &bytes);
            store_extra(&SETTINGS_EXTRA_FIELDS, path, Default::default(), true);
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
    // 未知字段回写：以磁盘当前未知键为准（上方重读已刷新暂存），
    // 已知字段不被未知键覆盖。
    let mut value = serde_json::to_value(&merged).map_err(|e| e.to_string())?;
    if let (Some(extra), serde_json::Value::Object(object)) =
        (load_extra(&SETTINGS_EXTRA_FIELDS, path), &mut value)
    {
        for (key, val) in extra {
            object.entry(key).or_insert(val);
        }
    }
    atomic_write_json_locked(path, &value)?;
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
    merge_field!(kernel_sensors);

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
    let bytes = match read_config_capped(path) {
        ConfigRead::Bytes(bytes) => bytes,
        ConfigRead::TooLarge(len) => {
            eprintln!(
                "[HWDash] window-state.json at {} is {len} bytes (limit {MAX_CONFIG_BYTES}); ignoring.",
                path.display()
            );
            return None;
        }
        _ => return None,
    };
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
    atomic_write_json_locked(path, state)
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

/// 单条记录读后清洗：zoom 钳制、ratio 非有限置 None（有限值钳到
/// [0, 2]）、width/height 钳到合理像素范围，防损坏/手改存档把
/// 窗口恢复到不可见尺寸或让绘制算出 NaN。
fn sanitize_widget_state(state: &mut WidgetState) {
    state.zoom = if state.zoom.is_finite() {
        state.zoom.clamp(0.5, 2.0)
    } else {
        1.0
    };
    for ratio in [
        &mut state.attached_width_ratio,
        &mut state.attached_height_ratio,
        &mut state.attached_offset_y_ratio,
    ] {
        *ratio = ratio.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 2.0));
    }
    state.width = state.width.clamp(50, 8192);
    state.height = state.height.clamp(50, 8192);
    if let Some(h) = state.attached_main_height {
        state.attached_main_height = Some(h.clamp(50, 8192));
    }
}

const WIDGET_KNOWN_FIELDS: &[&str] = &[
    "x",
    "y",
    "width",
    "height",
    "monitor_name",
    "offset_x",
    "offset_y",
    "zoom",
    "attached_to_main",
    "attached_offset_y",
    "attached_width_ratio",
    "attached_height_ratio",
    "attached_main_height",
    "attached_offset_y_ratio",
];

fn read_widget_states_at_flagged(path: &Path, unreadable: &AtomicBool) -> WidgetStates {
    let bytes = match read_config_capped(path) {
        ConfigRead::Bytes(bytes) => bytes,
        ConfigRead::NotFound => {
            unreadable.store(false, Ordering::SeqCst);
            store_extra(&WIDGET_EXTRA_FIELDS, path, Default::default(), true);
            return WidgetStates::new();
        }
        ConfigRead::TooLarge(len) => {
            unreadable.store(false, Ordering::SeqCst);
            eprintln!(
                "[HWDash] Widget window state at {} is {len} bytes (limit {MAX_CONFIG_BYTES}); \
                 treating as corrupt.",
                path.display()
            );
            backup_oversized_file(path);
            store_extra(&WIDGET_EXTRA_FIELDS, path, Default::default(), true);
            return WidgetStates::new();
        }
        ConfigRead::Unreadable(e) => {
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
    // 逐条容错：单条坏记录只丢该条，不整表回空；顶层不是对象才整份损坏。
    let parsed = serde_json::from_slice::<serde_json::Value>(strip_utf8_bom(&bytes))
        .map_err(|e| e.to_string())
        .and_then(|value| match value {
            serde_json::Value::Object(object) => Ok(object),
            _ => Err("widget window state top level is not a JSON object".to_string()),
        });
    match parsed {
        Ok(object) => {
            let mut states = WidgetStates::new();
            let mut extras: HashMap<String, serde_json::Map<String, serde_json::Value>> =
                HashMap::new();
            for (id, raw) in object {
                if let serde_json::Value::Object(entry) = &raw {
                    let extra: serde_json::Map<String, serde_json::Value> = entry
                        .iter()
                        .filter(|(k, _)| !WIDGET_KNOWN_FIELDS.contains(&k.as_str()))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    if !extra.is_empty() {
                        extras.insert(id.clone(), extra);
                    }
                }
                match serde_json::from_value::<WidgetState>(raw) {
                    Ok(mut state) => {
                        sanitize_widget_state(&mut state);
                        states.insert(id, state);
                    }
                    Err(e) => {
                        eprintln!(
                            "[HWDash] Widget window state entry `{id}` is invalid ({e}); dropping it."
                        );
                        extras.remove(&id);
                    }
                }
            }
            let empty = extras.is_empty();
            store_extra(&WIDGET_EXTRA_FIELDS, path, extras, empty);
            states
        }
        Err(e) => {
            eprintln!(
                "[HWDash] Widget window state could not be read at {}: {e}",
                path.display()
            );
            backup_corrupt_file(path, &bytes);
            store_extra(&WIDGET_EXTRA_FIELDS, path, Default::default(), true);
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
        sanitize_widget_state(state);
    }
    // 未知字段回写（读盘时暂存的、仍存在的卡片记录）。
    let mut value = serde_json::to_value(&clamped).map_err(|e| e.to_string())?;
    if let (Some(extras), serde_json::Value::Object(object)) =
        (load_extra(&WIDGET_EXTRA_FIELDS, path), &mut value)
    {
        for (id, extra) in extras {
            if let Some(serde_json::Value::Object(entry)) = object.get_mut(&id) {
                for (key, val) in extra {
                    entry.entry(key).or_insert(val);
                }
            }
        }
    }
    atomic_write_json_locked(path, &value)
}

// ---------------------------------------------------------------------------
// 原子写
// ---------------------------------------------------------------------------

/// 临时文件 + 原子替换写 JSON（Windows 用 MoveFileExW REPLACE_EXISTING）。
///
/// 临时名 = 原名 + `.tmp.{pid}.{随机后缀}`，与目标同目录保证替换不跨卷；
/// `create_new` 独占创建，撞名换后缀重试，两个写者不会共用同一临时文件。
/// 写完 flush + `sync_all` 后再替换；Windows 用
/// `MoveFileExW(MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)` 一步替换
/// （旧版先删后 rename，中间崩溃会丢文件），非 Windows 用 rename。
/// 任一步失败都清理临时文件并返回 `Err(String)`。
///
/// 本函数自带 FILE_LOCK；已持锁的内部调用方走 atomic_write_json_locked，
/// 避免不可重入 Mutex 自死锁。
#[allow(dead_code)] // 供未来非持锁调用方；当前内部走 _locked 版
pub(crate) fn atomic_write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let _guard = lock_files();
    atomic_write_json_locked(path, value)
}

/// atomic_write_json 的无锁版：调用方必须已持 FILE_LOCK
/// （或单线程测试直调 write_*_at 时与既有行为一致）。
fn atomic_write_json_locked<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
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

    // 独占创建临时文件：后缀 = pid + 纳秒时间戳 + 进程内计数，
    // 撞名（残留/并发）换后缀重试，不覆盖别人的临时文件。
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut tmp_and_file = None;
    for _ in 0..100 {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut tmp_name = file_name.to_os_string();
        tmp_name.push(format!(".tmp.{}.{stamp:x}.{n}", std::process::id()));
        let tmp = path.with_file_name(tmp_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => {
                tmp_and_file = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to create {}: {e}", tmp.display())),
        }
    }
    let (tmp, mut file) =
        tmp_and_file.ok_or_else(|| "Failed to create a unique temp file".to_string())?;

    let write_result = file
        .write_all(json.as_bytes())
        .and_then(|_| file.flush())
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("Failed to write {}: {e}", tmp.display()));
    drop(file); // 句柄关闭后再做替换（Windows 上必需）。
    if let Err(e) = write_result {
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
    fn write_after_bad_field_type_falls_back_field_only() {
        // 单字段类型错误只回退该字段：zoom 回默认、其余合并照常，
        // 不整份损坏、不产生备份。
        let dir = TempDir::new("write-after-bad-field");
        let path = dir.join("settings.json");
        fs::write(&path, "{\"zoom\": \"big\", \"theme\": \"tesla\"}").unwrap();

        let base = Settings::default();
        let mut incoming = base.clone();
        incoming.gpu_name = "Custom GPU".to_string();
        let merged = write_settings_at(&path, &incoming, &base).unwrap();
        assert_eq!(merged.zoom, Settings::default().zoom);
        assert_eq!(merged.theme, "tesla");
        assert_eq!(merged.gpu_name, "Custom GPU");
        assert_eq!(read_settings_at(&path), merged);
        assert!(!dir.join("settings.json.bak").exists());
    }

    #[test]
    fn settings_bad_fields_fall_back_individually_and_unknown_fields_survive() {
        let dir = TempDir::new("settings-field-tolerant");
        let path = dir.join("settings.json");
        fs::write(
            &path,
            r#"{
                "theme": 42,
                "layout": "horizontal",
                "zoom": "big",
                "nic_index": "auto",
                "weather_city": "深圳",
                "future_feature": {"enabled": true, "level": 3}
            }"#,
        )
        .unwrap();
        let loaded = read_settings_at(&path);
        let defaults = Settings::default();
        assert_eq!(loaded.theme, defaults.theme);
        assert_eq!(loaded.layout, "horizontal");
        assert_eq!(loaded.zoom, defaults.zoom);
        assert_eq!(loaded.nic_index, defaults.nic_index);
        assert_eq!(loaded.weather_city, "深圳");
        assert!(!dir.join("settings.json.bak").exists());

        // 写盘后未知字段仍在（升级/降级不丢新版字段）。
        let mut incoming = loaded.clone();
        incoming.theme = "light".to_string();
        write_settings_at(&path, &incoming, &loaded).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["theme"], json!("light"));
        assert_eq!(raw["future_feature"], json!({"enabled": true, "level": 3}));
    }

    #[test]
    fn oversized_config_backed_up_and_defaults_returned() {
        let dir = TempDir::new("oversized-settings");
        let path = dir.join("settings.json");
        let big = vec![b'x'; (MAX_CONFIG_BYTES + 1) as usize];
        fs::write(&path, &big).unwrap();
        assert_eq!(read_settings_at(&path), Settings::default());
        // 原件备份保留，写盘可覆盖超限文件。
        assert_eq!(
            fs::metadata(dir.join("settings.json.bak")).unwrap().len(),
            MAX_CONFIG_BYTES + 1
        );
        write_settings_at(&path, &Settings::default(), &Settings::default()).unwrap();
        assert_eq!(read_settings_at(&path), Settings::default());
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
            width: 560,
            height: 1920,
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
                width: 0,
                height: 0,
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
    fn corrupt_widget_entry_dropped_siblings_kept() {
        let dir = TempDir::new("widget-corrupt-entry");
        let path = dir.join("widget-window-state.json");
        // cpu 缺必填字段只丢 cpu，gpu 照常读出，不整表回空、不备份。
        fs::write(
            &path,
            r#"{"cpu": {"x": 1},
                "gpu": {"x": 1, "y": 2, "width": 300, "height": 200, "future": "keep"}}"#,
        )
        .unwrap();
        let loaded = read_widget_states_at(&path);
        assert!(!loaded.contains_key("cpu"));
        assert_eq!(loaded["gpu"].width, 300);
        assert!(!dir.join("widget-window-state.json.bak").exists());

        // 记录内未知字段写盘回写保留。
        write_widget_states_at(&path, &loaded).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["gpu"]["future"], json!("keep"));
        assert!(raw.get("cpu").is_none());
    }

    #[test]
    fn non_object_widget_states_backed_up_and_return_empty() {
        let dir = TempDir::new("widget-corrupt");
        let path = dir.join("widget-window-state.json");
        let corrupt = r#"[1, 2, 3]"#;
        fs::write(&path, corrupt).unwrap();

        assert!(read_widget_states_at(&path).is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);
        assert_eq!(
            fs::read_to_string(dir.join("widget-window-state.json.bak")).unwrap(),
            corrupt
        );
    }

    #[test]
    fn widget_state_sanitized_on_read() {
        let dir = TempDir::new("widget-sanitize");
        let path = dir.join("widget-window-state.json");
        fs::write(
            &path,
            r#"{"cpu": {"x": 0, "y": 0, "width": 10, "height": 99999,
                        "zoom": 99.0, "attached_width_ratio": 5.0,
                        "attached_height_ratio": -1.0,
                        "attached_offset_y_ratio": 0.5,
                        "attached_main_height": 10}}"#,
        )
        .unwrap();
        let loaded = read_widget_states_at(&path);
        let cpu = &loaded["cpu"];
        assert_eq!(cpu.zoom, 2.0);
        assert_eq!(cpu.width, 50);
        assert_eq!(cpu.height, 8192);
        assert_eq!(cpu.attached_width_ratio, Some(2.0));
        assert_eq!(cpu.attached_height_ratio, Some(0.0));
        assert_eq!(cpu.attached_offset_y_ratio, Some(0.5));
        assert_eq!(cpu.attached_main_height, Some(50));

        // 非有限 ratio（JSON 写不进 NaN，用 sanitize 直测）。
        let mut state = WidgetState::new(0, 0, 100, 100);
        state.attached_width_ratio = Some(f64::NAN);
        state.attached_height_ratio = Some(f64::INFINITY);
        state.zoom = f64::NAN;
        sanitize_widget_state(&mut state);
        assert_eq!(state.attached_width_ratio, None);
        assert_eq!(state.attached_height_ratio, None);
        assert_eq!(state.zoom, 1.0);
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

    #[test]
    fn migrate_legacy_config_moves_json_and_bak() {
        let dir = TempDir::new("migrate");
        fs::write(dir.join("settings.json"), "{}").unwrap();
        fs::write(dir.join("settings.json.bak"), "bak").unwrap();
        let path = migrate_legacy_config(&dir.0, "settings.json");
        assert_eq!(path, dir.join("config/settings.json"));
        assert!(path.is_file());
        assert!(dir.join("config/settings.json.bak").is_file());
        assert!(!dir.join("settings.json").exists());
    }

    #[test]
    fn migrate_legacy_config_prefers_new_location() {
        let dir = TempDir::new("migrate-new");
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::write(dir.join("config/settings.json"), "new").unwrap();
        fs::write(dir.join("settings.json"), "old").unwrap();
        let path = migrate_legacy_config(&dir.0, "settings.json");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        // 旧文件不删不覆盖，留给用户自行处置
        assert_eq!(
            fs::read_to_string(dir.join("settings.json")).unwrap(),
            "old"
        );
    }

    #[test]
    fn migrate_legacy_config_fresh_install_uses_config_dir() {
        let dir = TempDir::new("migrate-fresh");
        let path = migrate_legacy_config(&dir.0, "settings.json");
        assert_eq!(path, dir.join("config/settings.json"));
    }

    #[test]
    fn parallel_file_name_suffix() {
        assert_eq!(parallel_file_name("settings.json", false), "settings.json");
        assert_eq!(
            parallel_file_name("settings.json", true),
            "settings-parallel.json"
        );
        assert_eq!(
            parallel_file_name("window-state.json", true),
            "window-state-parallel.json"
        );
        assert_eq!(
            parallel_file_name("widget-window-state.json", true),
            "widget-window-state-parallel.json"
        );
        assert_eq!(
            parallel_file_name("hwdash-error.log", true),
            "hwdash-error-parallel.log"
        );
        assert_eq!(parallel_file_name("noext", true), "noext-parallel");
    }
}
