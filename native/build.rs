//! 嵌入 manifest（requireAdministrator + PerMonitorV2 + ComCtl32 v6 + 长路径）
//! 与应用图标（app.rc）。只在 Windows 主机上用 rc.exe 嵌入；
//! Linux 交叉 check 时跳过（不影响类型检查）。嵌入失败必须让构建失败，
//! 不能产出无管理员/DPI manifest 的 exe 还报成功。
fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=app.rc");
    embed_pawnio_setup();
    #[cfg(windows)]
    {
        match embed_resource::compile("app.rc", embed_resource::NONE) {
            embed_resource::CompilationResult::Ok => {}
            other => panic!("嵌入 app.rc（manifest/图标）失败: {other:?}"),
        }
    }
}

/// PawnIO 官方安装器嵌入：构建前由 scripts/fetch-pawnio.ps1 下载+哈希
/// 校验到 resources/pawnio/PawnIO_setup.exe（gitignore，不进仓库），
/// 这里生成 OUT_DIR/pawnio_setup.rs 以 include_bytes! 嵌入 exe，
/// 运行时驱动缺失才临时释放静默安装（见 collector.rs）。
/// 本地无文件时回退空数组（运行时跳过自动安装）；CI 设
/// HWDASH_REQUIRE_PAWNIO_SETUP=1 时缺失/过小直接构建失败，
/// 保证发布包一定真嵌入。
fn embed_pawnio_setup() {
    use std::path::PathBuf;
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let setup = std::env::var("HWDASH_PAWNIO_SETUP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest.join("resources/pawnio/PawnIO_setup.exe"));
    println!("cargo:rerun-if-changed={}", setup.display());
    println!("cargo:rerun-if-env-changed=HWDASH_PAWNIO_SETUP");
    println!("cargo:rerun-if-env-changed=HWDASH_REQUIRE_PAWNIO_SETUP");
    let size = std::fs::metadata(&setup).map(|m| m.len()).unwrap_or(0);
    let require = std::env::var("HWDASH_REQUIRE_PAWNIO_SETUP").as_deref() == Ok("1");
    if require && size < 1_000_000 {
        panic!(
            "HWDASH_REQUIRE_PAWNIO_SETUP=1 但安装器缺失/过小: {} ({size} bytes)，先跑 scripts/fetch-pawnio.ps1",
            setup.display()
        );
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("pawnio_setup.rs");
    let code = if size >= 1_000_000 {
        format!(
            "pub static PAWNIO_SETUP: &[u8] = include_bytes!(r#\"{}\"#);\n",
            setup.display()
        )
    } else {
        "pub static PAWNIO_SETUP: &[u8] = &[];\n".to_string()
    };
    std::fs::write(out, code).unwrap();
}
