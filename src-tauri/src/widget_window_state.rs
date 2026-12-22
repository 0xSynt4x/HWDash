//! Portable state for independently opened dashboard widgets.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Monitor, PhysicalPosition, PhysicalSize, Runtime};

const FILE_NAME: &str = "widget-window-state.json";
const WRITE_THROTTLE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetWindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub monitor_name: Option<String>,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
    #[serde(default = "default_zoom")]
    pub zoom: f64,
    #[serde(default)]
    pub attached_to_main: bool,
    #[serde(default)]
    pub attached_offset_y: i32,
    #[serde(default)]
    pub attached_width_ratio: Option<f64>,
    #[serde(default)]
    pub attached_height_ratio: Option<f64>,
    /// Inner height of the main window used as the basis for attached_height_ratio.
    /// Missing values identify state written before attached sizes used client dimensions.
    #[serde(default)]
    pub attached_main_height: Option<u32>,
    #[serde(default)]
    pub attached_offset_y_ratio: Option<f64>,
}

fn default_zoom() -> f64 {
    1.0
}

static STATES: OnceLock<Mutex<HashMap<String, WidgetWindowBounds>>> = OnceLock::new();
static LAST_WRITE: Mutex<Option<Instant>> = Mutex::new(None);
static CACHED_PATH: OnceLock<PathBuf> = OnceLock::new();

fn state_path() -> PathBuf {
    CACHED_PATH
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join(FILE_NAME)))
                .unwrap_or_else(|| PathBuf::from(FILE_NAME))
        })
        .clone()
}

fn load_states() -> HashMap<String, WidgetWindowBounds> {
    let content = match fs::read_to_string(state_path()) {
        Ok(content) => content,
        Err(_) => return HashMap::new(),
    };

    serde_json::from_str(&content).unwrap_or_else(|error| {
        eprintln!("[HWDash] Widget window state could not be read: {error}");
        HashMap::new()
    })
}

fn states() -> &'static Mutex<HashMap<String, WidgetWindowBounds>> {
    STATES.get_or_init(|| Mutex::new(load_states()))
}

fn save_states(snapshot: &HashMap<String, WidgetWindowBounds>) {
    let path = state_path();
    let json = match serde_json::to_string_pretty(snapshot) {
        Ok(json) => json,
        Err(error) => {
            eprintln!("[HWDash] Widget window state serialization failed: {error}");
            return;
        }
    };

    let temporary_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if let Err(error) = fs::write(&temporary_path, json) {
        eprintln!("[HWDash] Widget window state write failed: {error}");
        return;
    }

    #[cfg(windows)]
    if path.exists() {
        let _ = fs::remove_file(&path);
    }

    if let Err(error) = fs::rename(&temporary_path, &path) {
        eprintln!("[HWDash] Widget window state commit failed: {error}");
        let _ = fs::remove_file(temporary_path);
    }
}

fn should_write_now() -> bool {
    match LAST_WRITE.lock() {
        Ok(mut last_write) => match *last_write {
            Some(last) if last.elapsed() < WRITE_THROTTLE => false,
            _ => {
                *last_write = Some(Instant::now());
                true
            }
        },
        Err(_) => false,
    }
}

fn monitor_name(monitor: &Monitor) -> Option<&str> {
    monitor.name().map(|name| name.as_str())
}

pub fn all() -> HashMap<String, WidgetWindowBounds> {
    states()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default()
}

pub fn list() -> Vec<String> {
    let mut widgets: Vec<_> = all().into_keys().collect();
    widgets.sort();
    widgets
}

pub fn resolve_position<R: Runtime>(
    app: &AppHandle<R>,
    bounds: &WidgetWindowBounds,
) -> Option<PhysicalPosition<i32>> {
    let monitors = app.available_monitors().ok()?;
    if let Some(name) = bounds.monitor_name.as_deref() {
        if let Some(monitor) = monitors
            .iter()
            .find(|monitor| monitor_name(monitor) == Some(name))
        {
            let origin = monitor.position();
            return Some(PhysicalPosition::new(
                origin.x + bounds.offset_x,
                origin.y + bounds.offset_y,
            ));
        }
    }

    let saved_right = bounds.x.saturating_add(bounds.width as i32);
    let saved_bottom = bounds.y.saturating_add(bounds.height as i32);
    if monitors.iter().any(|monitor| {
        let origin = monitor.position();
        let size = monitor.size();
        bounds.x < origin.x + size.width as i32
            && saved_right > origin.x
            && bounds.y < origin.y + size.height as i32
            && saved_bottom > origin.y
    }) {
        return Some(PhysicalPosition::new(bounds.x, bounds.y));
    }

    monitors.first().map(|monitor| {
        let origin = monitor.position();
        PhysicalPosition::new(origin.x + 32, origin.y + 32)
    })
}

pub fn zoom(widget: &str) -> f64 {
    states()
        .lock()
        .ok()
        .and_then(|state| state.get(widget).map(|bounds| bounds.zoom))
        .unwrap_or(1.0)
}

pub fn set_zoom(widget: &str, zoom: f64) -> Result<(), String> {
    let snapshot = {
        let mut state = states().lock().map_err(|error| error.to_string())?;
        let bounds = state
            .get_mut(widget)
            .ok_or_else(|| format!("Widget window {widget} is not open"))?;
        bounds.zoom = zoom.clamp(0.5, 2.0);
        state.clone()
    };
    save_states(&snapshot);
    Ok(())
}

pub fn record(
    widget: &str,
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    monitor: Option<Monitor>,
) {
    let name = monitor.as_ref().and_then(monitor_name).map(str::to_string);
    let (offset_x, offset_y) = monitor.as_ref().map_or((0, 0), |monitor| {
        let origin = monitor.position();
        (position.x - origin.x, position.y - origin.y)
    });

    let snapshot = {
        let mut state = match states().lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let previous_zoom = state.get(widget).map_or(1.0, |bounds| bounds.zoom);
        let attached_to_main = state
            .get(widget)
            .is_some_and(|bounds| bounds.attached_to_main);
        let attached_offset_y = state
            .get(widget)
            .map_or(0, |bounds| bounds.attached_offset_y);
        let attached_width_ratio = state
            .get(widget)
            .and_then(|bounds| bounds.attached_width_ratio);
        let attached_height_ratio = state
            .get(widget)
            .and_then(|bounds| bounds.attached_height_ratio);
        let attached_main_height = state
            .get(widget)
            .and_then(|bounds| bounds.attached_main_height);
        let attached_offset_y_ratio = state
            .get(widget)
            .and_then(|bounds| bounds.attached_offset_y_ratio);
        state.insert(
            widget.to_string(),
            WidgetWindowBounds {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
                monitor_name: name,
                offset_x,
                offset_y,
                zoom: previous_zoom,
                attached_to_main,
                attached_offset_y,
                attached_width_ratio,
                attached_height_ratio,
                attached_main_height,
                attached_offset_y_ratio,
            },
        );
        if !should_write_now() {
            return;
        }
        state.clone()
    };

    save_states(&snapshot);
}

pub fn attach_to_main(
    widget: &str,
    offset_y: i32,
    width_ratio: f64,
    height_ratio: f64,
    offset_y_ratio: f64,
    main_height: u32,
) {
    let snapshot = {
        let mut state = match states().lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let Some(bounds) = state.get_mut(widget) else {
            return;
        };
        bounds.attached_to_main = true;
        bounds.attached_offset_y = offset_y;
        bounds.attached_width_ratio = Some(width_ratio);
        bounds.attached_height_ratio = Some(height_ratio);
        bounds.attached_main_height = Some(main_height.max(1));
        bounds.attached_offset_y_ratio = Some(offset_y_ratio);
        state.clone()
    };
    save_states(&snapshot);
}

pub fn detach_from_main(widget: &str) {
    let snapshot = {
        let mut state = match states().lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let Some(bounds) = state.get_mut(widget) else {
            return;
        };
        bounds.attached_to_main = false;
        bounds.attached_offset_y = 0;
        bounds.attached_width_ratio = None;
        bounds.attached_height_ratio = None;
        bounds.attached_main_height = None;
        bounds.attached_offset_y_ratio = None;
        state.clone()
    };
    save_states(&snapshot);
}

pub fn remove(widget: &str) {
    let snapshot = {
        let mut state = match states().lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        state.remove(widget);
        state.clone()
    };
    save_states(&snapshot);
}

pub fn flush() {
    save_states(&all());
}
