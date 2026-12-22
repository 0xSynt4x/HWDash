# HWDash 迁移基线测量（旧版/原生版同口径，见 docs/migration/baseline.md）
# 用法（管理员 PowerShell，面板可见、静置后运行）:
#   .\scripts\measure-native-baseline.ps1 -Label old    -Seconds 60
#   .\scripts\measure-native-baseline.ps1 -Label native -Seconds 60
param(
    [Parameter(Mandatory = $true)][string]$Label,
    [int]$Seconds = 60,
    [string[]]$ProcessNames = @('HWDash', 'hwdash-native', 'hwdash-sidecar', 'PresentMon64', 'msedgewebview2')
)
$ErrorActionPreference = 'Stop'
function Snapshot {
    $rows = @()
    foreach ($name in $ProcessNames) {
        foreach ($p in (Get-Process -Name $name -ErrorAction SilentlyContinue)) {
            $rows += [pscustomobject]@{
                Name        = $p.ProcessName
                Id          = $p.Id
                PrivateMB   = [math]::Round($p.PrivateMemorySize64 / 1MB, 2)
                Handles     = $p.HandleCount
                CpuSeconds  = $p.TotalProcessorTime.TotalSeconds
            }
        }
    }
    return $rows
}
$before = Snapshot
if (-not $before) { Write-Warning '未找到目标进程，请先启动 HWDash'; exit 1 }
Write-Host "采样 $Seconds 秒（保持面板可见、不要操作）..."
Start-Sleep -Seconds $Seconds
$after = Snapshot
$cores = [Environment]::ProcessorCount
$result = foreach ($a in $after) {
    $b = $before | Where-Object { $_.Id -eq $a.Id } | Select-Object -First 1
    $cpuPct = if ($b) { [math]::Round((($a.CpuSeconds - $b.CpuSeconds) / $Seconds / $cores) * 100, 3) } else { $null }
    [pscustomobject]@{
        Label = $Label; Name = $a.Name; Id = $a.Id
        PrivateMB = $a.PrivateMB; Handles = $a.Handles; CpuPercentWholeMachine = $cpuPct
    }
}
$result | Format-Table -AutoSize
$ui = $result | Where-Object { $_.Name -in @('HWDash', 'hwdash-native', 'msedgewebview2') }
Write-Host ("界面进程合计: 私有内存 {0} MB, CPU {1}%（整机）" -f `
    [math]::Round(($ui | Measure-Object PrivateMB -Sum).Sum, 2), `
    [math]::Round(($ui | Measure-Object CpuPercentWholeMachine -Sum).Sum, 3))
Write-Host ("整套应用合计: 私有内存 {0} MB, CPU {1}%（整机）, 句柄 {2}" -f `
    [math]::Round(($result | Measure-Object PrivateMB -Sum).Sum, 2), `
    [math]::Round(($result | Measure-Object CpuPercentWholeMachine -Sum).Sum, 3), `
    ($result | Measure-Object Handles -Sum).Sum)
