# CPU / GPU usage precise measurement
#
# Key concepts (Windows):
#   - Process.TotalProcessorTime = sum of ALL thread CPU time (seconds)
#   - divided by wall time = how many "core-equivalents" are used (1.0 = one full logical core)
#   - divided by logical core count = the percentage Task Manager shows
#
# Both numbers are reported so "2.89%" is unambiguous.

param([int]$Seconds = 20)

$cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
Write-Host "Logical cores: $cores"
Write-Host ""

$targets = @('hwdash', 'hwdash-sidecar', 'PresentMon64', 'msedgewebview2')

$before = @{}
$procs = Get-Process -ErrorAction SilentlyContinue | Where-Object { $targets -contains $_.ProcessName }
foreach ($p in $procs) {
    $before[$p.Id] = @{
        Cpu = $p.TotalProcessorTime.TotalSeconds
        WS  = $p.WorkingSet64
    }
}

$wall0 = Get-Date
Start-Sleep -Seconds $Seconds
$wall = ((Get-Date) - $wall0).TotalSeconds

$after = Get-Process -ErrorAction SilentlyContinue | Where-Object { $targets -contains $_.ProcessName }

$rows = @()
foreach ($p in $after) {
    if (-not $before.ContainsKey($p.Id)) { continue }
    $b = $before[$p.Id]
    $cpuSec = $p.TotalProcessorTime.TotalSeconds - $b.Cpu
    $coresUsed = $cpuSec / $wall
    $taskMgrPct = $coresUsed / $cores * 100
    $rows += [PSCustomObject]@{
        Name   = $p.ProcessName
        Id     = $p.Id
        CpuSec = [math]::Round($cpuSec, 3)
        Cores  = [math]::Round($coresUsed, 3)
        TmPct  = [math]::Round($taskMgrPct, 3)
        WS_MB  = [math]::Round($p.WorkingSet64 / 1MB, 1)
        Type   = if ($p.ProcessName -eq 'msedgewebview2') { 'webview2' } else { 'native' }
    }
}

Write-Host "=== CPU usage (sampled $Seconds seconds) ==="
Write-Host ("{0,-18} {1,-8} {2,-10} {3,-12} {4,-10} {5,-10} {6}" -f 'Process','PID','CPU(s)','CoreEq','TaskMgr%','Mem(MB)','Kind')
Write-Host ("-" * 82)
foreach ($r in ($rows | Sort-Object Cores -Descending)) {
    Write-Host ("{0,-18} {1,-8} {2,-10} {3,-12} {4,-10} {5,-10} {6}" -f `
        $r.Name, $r.Id, $r.CpuSec, $r.Cores, $r.TmPct, $r.WS_MB, $r.Type)
}

$totalCores = ($rows | Measure-Object Cores -Sum).Sum
Write-Host ""
Write-Host ("TOTAL core-equivalents: {0:F2} cores   whole-machine: {1:F2}%" -f $totalCores, ($totalCores / $cores * 100))
Write-Host ""
Write-Host "Note: CoreEq 1.00 = one full logical core consumed. TaskMgr% = the number Task Manager shows."
