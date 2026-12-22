//! HWDash 原生前端入口（迁移分支）。
//! 旧 Tauri 入口在 src-tauri/，验收通过前保留作对照/回滚；本 crate 独立构建：
//!   cargo build --release --target x86_64-pc-windows-msvc   （在 native/ 下）
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod cards;
mod config;
mod contract;
mod data;
mod render;
mod settings_ui;
mod window;

fn main() {
    std::process::exit(app::run());
}
