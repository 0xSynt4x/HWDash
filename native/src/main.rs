//! HWDash 原生前端入口（迁移分支）。
//! 本 crate 独立构建：
//!   cargo build --release --target x86_64-pc-windows-msvc   （在 native/ 下）
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod cards;
mod collector;
mod config;
mod contract;
mod data;
mod frames;
mod render;
mod settings_ui;
mod window;

fn main() {
    // 临时诊断入口：用户主动运行 --diag-disks 时枚举物理盘逐路径
    // 打印温度 IOCTL 结果到 exe 同目录 diag-disks.txt 并退出，不启动
    // UI。用户主动运行的诊断命令写文件，不违反平时不写磁盘规范。
    if std::env::args().any(|a| a == "--diag-disks") {
        let report = collector::diag_disks_report();
        print!("{report}");
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let _ = std::fs::write(dir.join("diag-disks.txt"), &report);
            }
        }
        return;
    }
    std::process::exit(app::run());
}
