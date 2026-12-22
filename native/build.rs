//! 嵌入 manifest（requireAdministrator + PerMonitorV2 + ComCtl32 v6 + 长路径）
//! 与应用图标（app.rc）。只在 Windows 主机上用 rc.exe 嵌入；
//! Linux 交叉 check 时跳过（不影响类型检查）。嵌入失败必须让构建失败，
//! 不能产出无管理员/DPI manifest 的 exe 还报成功。
fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=app.rc");
    #[cfg(windows)]
    {
        match embed_resource::compile("app.rc", embed_resource::NONE) {
            embed_resource::CompilationResult::Ok => {}
            other => panic!("嵌入 app.rc（manifest/图标）失败: {other:?}"),
        }
    }
}
