# HWDash 发布构建（Windows 主机，管理员 PowerShell）
# 前置：Rust MSVC 工具链、NSIS（makensis 在 PATH）。单 exe，无 .NET/sidecar/PresentMon。
# 产物：native\dist-native\（staging）+ native\installer\HWDash_<ver>_x64-setup.exe
$ErrorActionPreference = 'Stop'
$nativeDir = $PSScriptRoot
$stage = Join-Path $nativeDir 'dist-native'
$version = (Select-String -Path (Join-Path $nativeDir 'Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
Write-Host "HWDash native $version"

# PawnIO 安装器先下载校验，build.rs 嵌入 exe（REQUIRE 保证真嵌入）
& (Join-Path $nativeDir '..\scripts\fetch-pawnio.ps1') -OutDir (Join-Path $nativeDir 'resources\pawnio')
$env:HWDASH_REQUIRE_PAWNIO_SETUP = '1'
Push-Location $nativeDir
try {
    cargo build --release --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed: $LASTEXITCODE" }
} finally { Pop-Location }

# staging：单 exe + PawnIO/Digital-7 许可文本（模块与字体已嵌入 exe，声明须随包分发）
New-Item -ItemType Directory -Force (Join-Path $stage 'pawnio') | Out-Null
New-Item -ItemType Directory -Force (Join-Path $stage 'fonts') | Out-Null
New-Item -ItemType Directory -Force (Join-Path $stage 'presentmon') | Out-Null
# 清掉旧架构在 staging 的残留，避免混入安装包/便携包
foreach ($stale in 'hwdash-sidecar.exe', 'PresentMon64.exe',
        'PresentMon-LICENSE.txt', 'PresentMon-THIRD-PARTY.txt') {
    Remove-Item (Join-Path $stage $stale) -Force -ErrorAction SilentlyContinue
}
Copy-Item (Join-Path $nativeDir 'target\x86_64-pc-windows-msvc\release\hwdash-native.exe') `
    (Join-Path $stage 'HWDash.exe') -Force
Copy-Item (Join-Path $nativeDir 'resources\pawnio\NOTICE.md') (Join-Path $stage 'pawnio') -Force
Copy-Item (Join-Path $nativeDir 'resources\pawnio\COPYING') (Join-Path $stage 'pawnio') -Force
Copy-Item (Join-Path $nativeDir 'resources\fonts\NOTICE.md') (Join-Path $stage 'fonts') -Force
Copy-Item (Join-Path $nativeDir 'resources\fonts\Digital-7-readme.txt') (Join-Path $stage 'fonts') -Force
Copy-Item (Join-Path $nativeDir 'resources\presentmon\NOTICE.md') (Join-Path $stage 'presentmon') -Force
Copy-Item (Join-Path $nativeDir 'resources\presentmon\LICENSE.txt') (Join-Path $stage 'presentmon') -Force
# PawnIO 安装器已嵌入 exe，staging 不再单独放 setup（清旧残留）
Remove-Item (Join-Path $stage 'pawnio\PawnIO_setup.exe') -Force -ErrorAction SilentlyContinue

Get-ChildItem $stage -Recurse -File | ForEach-Object {
    "{0,-32} {1,10:N0} bytes  sha256={2}" -f $_.Name, $_.Length,
        (Get-FileHash $_.FullName -Algorithm SHA256).Hash.Substring(0, 16)
}

Push-Location (Join-Path $nativeDir 'installer')
try {
    makensis "/DSTAGE=$stage" "/DVERSION=$version" HWDash.nsi
    if ($LASTEXITCODE -ne 0) { throw "makensis failed: $LASTEXITCODE" }
} finally { Pop-Location }
Write-Host "Done. Installer in native\installer\, staging in native\dist-native\"
