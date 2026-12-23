# 下载 PawnIO 官方安装器（未修改）到指定目录并校验 SHA-256，供 build.rs 嵌入 exe。
# 用法：powershell -ExecutionPolicy Bypass -File scripts\fetch-pawnio.ps1 -OutDir native\resources\pawnio
# 二进制不进仓库：CI / 本地打包时从官方 release 拉取，哈希钉死，版本升级改下面三行。
param([Parameter(Mandatory = $true)][string]$OutDir)
$ErrorActionPreference = 'Stop'
$version = '2.2.0'
$url = "https://github.com/namazso/PawnIO.Setup/releases/download/$version/PawnIO_setup.exe"
$sha256 = '1F519A22E47187F70A1379A48CA604981C4FCF694F4E65B734AAA74A9FBA3032'
New-Item -ItemType Directory -Force $OutDir | Out-Null
$dest = Join-Path $OutDir 'PawnIO_setup.exe'
Invoke-WebRequest -Uri $url -OutFile $dest
$actual = (Get-FileHash $dest -Algorithm SHA256).Hash
if ($actual -ne $sha256) {
    Remove-Item $dest -Force
    throw "PawnIO_setup.exe SHA256 mismatch: $actual (expected $sha256)"
}
Write-Host "PawnIO_setup.exe $version OK sha256=$actual"
