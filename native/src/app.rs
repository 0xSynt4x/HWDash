//! 应用骨架：单实例、窗口过程、消息循环、托盘、拖动/吸附、状态保存。
//! 集成方维护；各线模块只通过 contract.rs 的类型与本文件交互。

pub fn run() -> i32 {
    #[cfg(windows)]
    {
        app_win::run()
    }
    #[cfg(not(windows))]
    {
        eprintln!(
            "hwdash-native 只支持 Windows（当前为非 Windows 构建，仅用于契约/配置/数据层测试）"
        );
        1
    }
}

#[cfg(windows)]
#[path = "app_win.rs"]
mod app_win;
