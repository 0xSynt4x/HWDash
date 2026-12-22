# Build script for hwdash-sidecar
# Requires .NET 8 SDK installed
# Run from the hwmon-sidecar directory

param(
    [switch]$Release = $true,
    [string]$Output = "../src-tauri/binaries"
)

$config = if ($Release) { "Release" } else { "Debug" }

Write-Host "Building hwdash-sidecar ($config)..."

$outputPath = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot $Output))
New-Item -ItemType Directory -Force -Path $outputPath | Out-Null

dotnet publish -c $config -r win-x64 --self-contained false `
    -o $outputPath `
    -p:PublishSingleFile=true `
    -p:IncludeNativeLibrariesForSelfExtract=false `
    -p:DebugType=None `
    -p:DebugSymbols=false

if ($LASTEXITCODE -eq 0) {
    $sidecarExe = Join-Path $outputPath "hwdash-sidecar.exe"
    if (-not (Test-Path -LiteralPath $sidecarExe -PathType Leaf)) {
        Write-Error "Publish completed without hwdash-sidecar.exe"
        exit 1
    }

    Copy-Item -LiteralPath $sidecarExe `
        -Destination (Join-Path $outputPath "hwdash-sidecar-x86_64-pc-windows-msvc.exe") `
        -Force -ErrorAction Stop
    Write-Host "Build successful! Output: $outputPath"
} else {
    Write-Host "Build failed with exit code $LASTEXITCODE"
    exit $LASTEXITCODE
}
