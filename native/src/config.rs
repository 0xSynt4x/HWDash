//! 文件契约实现（C 线）：三份 JSON 的读写、原子替换、损坏备份、三方合并。
//! 签名冻结（见 docs/migration/contracts.md）；实现细节可自由发挥，须带单元测试。
use crate::contract::{Settings, WidgetStates, WindowState};
use std::path::PathBuf;

pub fn exe_dir() -> PathBuf { unimplemented!() }
pub fn settings_path() -> PathBuf { unimplemented!() }
pub fn window_state_path() -> PathBuf { unimplemented!() }
pub fn widget_state_path() -> PathBuf { unimplemented!() }
/// 读 settings.json；缺失回默认，解析失败备份原文件（.bak）后回默认，不覆盖原文件。
pub fn read_settings() -> Settings { unimplemented!() }
/// 三方合并后原子写 settings.json，返回合并结果。
pub fn write_settings(incoming: &Settings, base: &Settings) -> Result<Settings, String> { unimplemented!() }
pub fn merge_settings(disk: &Settings, incoming: &Settings, base: &Settings) -> Settings { unimplemented!() }
pub fn read_window_state() -> Option<WindowState> { unimplemented!() }
pub fn write_window_state(state: &WindowState) -> Result<(), String> { unimplemented!() }
pub fn read_widget_states() -> WidgetStates { unimplemented!() }
pub fn write_widget_states(states: &WidgetStates) -> Result<(), String> { unimplemented!() }
/// 临时文件 + 原子替换写 JSON（Windows 用 MoveFileExW REPLACE_EXISTING）。
pub fn atomic_write_json<T: serde::Serialize>(path: &std::path::Path, value: &T) -> Result<(), String> { let _ = (path, value); unimplemented!() }
