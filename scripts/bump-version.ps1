# 版本递增：同步 native/Cargo.toml、native/installer/HWDash.nsi、CHANGELOG.md
# 用法：powershell -ExecutionPolicy Bypass -File scripts\bump-version.ps1 -Patch
param([switch]$Patch, [switch]$Minor, [switch]$Major)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$cargo = Join-Path $repo 'native\Cargo.toml'
$text = Get-Content $cargo -Raw
if ($text -notmatch 'version = "(\d+)\.(\d+)\.(\d+)"') { throw 'version not found in Cargo.toml' }
$major, $minor, $patch = [int]$Matches[1], [int]$Matches[2], [int]$Matches[3]
if ($Major) { $major++; $minor = 0; $patch = 0 }
elseif ($Minor) { $minor++; $patch = 0 }
else { $patch++ }
$new = "$major.$minor.$patch"
$text = $text -replace 'version = "\d+\.\d+\.\d+"', "version = `"$new`""
Set-Content $cargo $text -NoNewline
$nsi = Join-Path $repo 'native\installer\HWDash.nsi'
(Get-Content $nsi -Raw) -replace '!define VERSION "\d+\.\d+\.\d+"', "!define VERSION `"$new`"" |
    Set-Content $nsi -NoNewline
$changelog = Join-Path $repo 'CHANGELOG.md'
$date = Get-Date -Format 'yyyy-MM-dd'
$entry = "# 更新日志`n`n## [$new] - $date`n`n- （待填写）`n"
(Get-Content $changelog -Raw) -replace '# 更新日志\n', $entry |
    Set-Content $changelog -NoNewline
Write-Host "version -> $new (Cargo.toml / HWDash.nsi / CHANGELOG.md)"
