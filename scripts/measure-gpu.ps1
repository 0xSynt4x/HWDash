# GPU engine utilization per process
#
# Uses the "GPU Engine" performance counter class, which Windows exposes
# per-process and per-engine (3D / Video Decode / Copy / Compute ...).
#
# Note: "GPU utilization %" on this counter is the share of the GPU engine
# busy time attributable to that process -- NOT a percentage of the card's
# raw capability. A game at 3D 60% means the 3D engine was busy 60% of the time.

param([int]$Seconds = 10)

$ErrorActionPreference = 'SilentlyContinue'

Write-Host "=== GPU engines in use ==="
Write-Host ""

# Collect GPU Engine samples
$samples = (Get-Counter '\GPU Engine(*)\Utilization Percentage' -SampleInterval 1 -MaxSamples $Seconds).CounterSamples

# Aggregate by PID
$byPid = @{}
foreach ($s in $samples) {
    if ($s.CookedValue -le 0.01) { continue }
    $inst = $s.InstanceName
    if ($inst -notmatch 'pid_(\d+)') { continue }
    $pid2 = [int]$Matches[1]
    $engine = 'unknown'
    if ($inst -match 'engtype_(\w+)') { $engine = $Matches[1] }
    if (-not $byPid.ContainsKey($pid2)) {
        $byPid[$pid2] = @{ Max = 0.0; Engines = @{} }
    }
    if ($s.CookedValue -gt $byPid[$pid2].Max) { $byPid[$pid2].Max = $s.CookedValue }
    if (-not $byPid[$pid2].Engines.ContainsKey($engine)) {
        $byPid[$pid2].Engines[$engine] = 0.0
    }
    if ($s.CookedValue -gt $byPid[$pid2].Engines[$engine]) {
        $byPid[$pid2].Engines[$engine] = $s.CookedValue
    }
}

$targets = @('hwdash', 'hwdash-sidecar', 'PresentMon64', 'msedgewebview2')

foreach ($pid2 in ($byPid.Keys | Sort-Object { -$byPid[$_].Max })) {
    $proc = Get-Process -Id $pid2 -ErrorAction SilentlyContinue
    if (-not $proc) { continue }
    $isOurs = $targets -contains $proc.ProcessName
    $tag = if ($isOurs) { 'OURS' } else { 'other' }
    $eng = ($byPid[$pid2].Engines.GetEnumerator() | Sort-Object Value -Descending |
            ForEach-Object { "$($_.Key)=$([math]::Round($_.Value,1))%" }) -join ' '
    Write-Host ("  [{0}] {1,-16} PID={2,-6} peakGPU={3,5:F1}%   {4}" -f `
        $tag, $proc.ProcessName, $pid2, $byPid[$pid2].Max, $eng)
}

Write-Host ""
Write-Host "=== Also: raw GPU adapter utilization ==="
$adapters = (Get-Counter '\GPU Engine(*)\Utilization Percentage' -SampleInterval 1 -MaxSamples 3).CounterSamples |
    Where-Object { $_.InstanceName -match 'engtype_3D' } |
    Group-Object { ($_.InstanceName -split '_')[0] } |
    ForEach-Object {
        [PSCustomObject]@{
            Engine = $_.Name
            Peak   = [math]::Round(($_.Group | Measure-Object CookedValue -Maximum).Maximum, 1)
        }
    }
foreach ($a in $adapters) {
    Write-Host ("  {0,-12} peak {1,5:F1}%" -f $a.Engine, $a.Peak)
}
