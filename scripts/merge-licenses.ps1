# Merge third-party notices/licenses into a single THIRD-PARTY-LICENSES.txt.
# Source files stay in native/resources/; this script is the only merge
# logic, shared by native/build-release.ps1 and CI staging so the shipped
# file cannot drift between local and CI builds.
param(
    [Parameter(Mandatory = $true)][string]$OutFile
)
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path $PSScriptRoot -Parent
$res = Join-Path $repoRoot 'native\resources'

$sections = @(
    @{ Title = 'PawnIO modules (LGPL-2.1-or-later)'; Files = @('pawnio\NOTICE.md', 'pawnio\COPYING') },
    @{ Title = 'Digital-7 font (Style-7)'; Files = @('fonts\NOTICE.md', 'fonts\Digital-7-readme.txt') },
    @{ Title = 'PresentMon (MIT)'; Files = @('presentmon\NOTICE.md', 'presentmon\LICENSE.txt') }
)

$sb = [System.Text.StringBuilder]::new()
[void]$sb.AppendLine('THIRD-PARTY LICENSES')
[void]$sb.AppendLine('====================')
[void]$sb.AppendLine('')
[void]$sb.AppendLine('HWDash bundles/embeds the third-party components below. Each section')
[void]$sb.AppendLine('contains the component notice followed by its full license text.')

foreach ($section in $sections) {
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine('========================================================================')
    [void]$sb.AppendLine($section.Title)
    [void]$sb.AppendLine('========================================================================')
    foreach ($file in $section.Files) {
        $path = Join-Path $res $file
        if (-not (Test-Path $path)) { throw "missing license source: $path" }
        [void]$sb.AppendLine('')
        [void]$sb.AppendLine("----- $file -----")
        [void]$sb.AppendLine('')
        $text = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8)
        [void]$sb.Append($text.TrimEnd())
        [void]$sb.AppendLine('')
    }
}

if ([System.IO.Path]::IsPathRooted($OutFile)) {
    $outPath = $OutFile
} else {
    $outPath = Join-Path (Get-Location).Path $OutFile
}
$outDir = Split-Path $outPath -Parent
if ($outDir -and -not (Test-Path $outDir)) {
    New-Item -ItemType Directory -Force $outDir | Out-Null
}
[System.IO.File]::WriteAllText($outPath, $sb.ToString(), [System.Text.UTF8Encoding]::new($false))
Write-Host "wrote $outPath ($($sb.Length) chars)"
