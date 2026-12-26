//! HWDash 原生前端入口（迁移分支）。
//! 本 crate 独立构建：
//!   cargo build --release --target x86_64-pc-windows-msvc   （在 native/ 下）
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// 非 Windows 构建只跑契约/配置/数据层测试（app_win 不参与），
// 仅 Windows 路径使用的代码在此必然 dead_code；Windows 目标仍全量检查。
#![cfg_attr(not(windows), allow(dead_code))]

mod app;
mod cards;
mod collector;
mod config;
mod contract;
mod data;
mod frames;
mod memdiag;
mod plug;
mod render;
mod settings_ui;
mod window;

fn main() {
    // 临时诊断入口：用户主动运行 --diag-disks 时枚举物理盘逐路径
    // 打印温度 IOCTL 结果到 exe 同目录 diag-disks.txt 并退出，不启动
    // UI。用户主动运行的诊断命令写文件，不违反平时不写磁盘规范。
    // --diag：SuperIO 探测 + ETW 帧会话状态，写 diag.txt。
    // --diag-disks：逐盘温度 IOCTL，写 diag-disks.txt。
    for (arg, file, report) in [
        (
            "--diag",
            "diag.txt",
            collector::diag_report as fn() -> String,
        ),
        (
            "--diag-disks",
            "diag-disks.txt",
            collector::diag_disks_report as fn() -> String,
        ),
    ] {
        if std::env::args().any(|a| a == arg) {
            let report = report();
            print!("{report}");
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    write_diag_report(&dir.join(file), &report);
                }
            }
            return;
        }
    }
    std::process::exit(app::run());
}

/// 写 diag-disks.txt，防符号链接/reparse 点：目标已存在时只删普通
/// 文件或链接本身（不跟随），目录等其他类型拒绝写；落盘用
/// create_new，命名与创建之间无覆盖窗口。
fn write_diag_report(path: &std::path::Path, report: &str) {
    use std::io::Write;
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() || md.is_file() => {
            if std::fs::remove_file(path).is_err() {
                return;
            }
        }
        Ok(_) => return, // 目录等：不写
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        let _ = f.write_all(report.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::write_diag_report;

    #[test]
    fn diag_report_replaces_file_and_refuses_dir() {
        let dir = std::env::temp_dir().join(format!("hwdash-diag-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("diag-disks.txt");
        std::fs::write(&path, "old").unwrap();
        write_diag_report(&path, "new");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        // 目标是目录：拒绝写、不删目录
        let sub = dir.join("sub");
        let _ = std::fs::create_dir_all(&sub);
        write_diag_report(&sub, "x");
        assert!(sub.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn diag_report_does_not_follow_symlink() {
        let dir = std::env::temp_dir().join(format!("hwdash-diag-link-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("diag-disks.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_diag_report(&link, "report");
        // 链接被替换为普通文件，目标内容未被改写
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(!link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "report");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
