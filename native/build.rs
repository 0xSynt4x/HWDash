//! 嵌入 manifest（requireAdministrator + PerMonitorV2 + ComCtl32 v6 + 长路径）。
//! 只在 Windows 主机上用 rc.exe 嵌入；Linux 交叉 check 时跳过（不影响类型检查）。
fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    #[cfg(windows)]
    {
        let _ = embed_resource::compile("app.rc", embed_resource::NONE);
    }
}
