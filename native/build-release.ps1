# HWDash 原生版发布构建（Windows 主机，管理员 PowerShell）
# 前置：Rust MSVC 工具链、.NET 8 SDK、NSIS（makensis 在 PATH）
# 产物：native\dist-native\（staging）+ native\installer\HWDash_<ver>_x64-setup.exe
$ErrorActionPreference = 'Stop'
$nativeDir = $PSScriptRoot
$repoDir = Split-Path $nativeDir -Parent
$stage = Join-Path $nativeDir 'dist-native'
$version = (Select-String -Path (Join-Path $nativeDir 'Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
Write-Host "HWDash native $version"

Push-Location $nativeDir
try {
    cargo build --release --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed: $LASTEXITCODE" }
} finally { Pop-Location }

# sidecar 自包含发布到 staging（无 .NET 8 Runtime 的机器也能跑）
& (Join-Path $repoDir 'hwmon-sidecar\build.ps1') -Output $stage
if ($LASTEXITCODE -ne 0) { throw "sidecar build failed: $LASTEXITCODE" }
Remove-Item (Join-Path $stage 'hwdash-sidecar-x86_64-pc-windows-msvc.exe') -ErrorAction SilentlyContinue

Copy-Item (Join-Path $nativeDir 'target\x86_64-pc-windows-msvc\release\hwdash-native.exe') `
    (Join-Path $stage 'HWDash.exe') -Force
Copy-Item (Join-Path $repoDir 'src-tauri\resources\PresentMon64.exe') $stage -Force
Copy-Item (Join-Path $repoDir 'src-tauri\resources\PresentMon-LICENSE.txt') $stage -Force
Copy-Item (Join-Path $repoDir 'src-tauri\resources\PresentMon-THIRD-PARTY.txt') $stage -Force

Get-ChildItem $stage | ForEach-Object {
    "{0,-32} {1,10:N0} bytes  sha256={2}" -f $_.Name, $_.Length,
        (Get-FileHash $_.FullName -Algorithm SHA256).Hash.Substring(0, 16)
}

Push-Location (Join-Path $nativeDir 'installer')
try {
    makensis "/DSTAGE=$stage" "/DVERSION=$version" HWDash.nsi
    if ($LASTEXITCODE -ne 0) { throw "makensis failed: $LASTEXITCODE" }
} finally { Pop-Location }
Write-Host "Done. Installer in native\installer\, staging in native\dist-native\"
