# 更严格的对照实验:把所有 NVIDIA 字段都查一遍
#
# nvidia-smi 只取 3 个字段时 15 秒才烧 0.016s CPU。
# 但 LHM 要读**全部** GPU 传感器(温度/功耗/各路频率/电压/风扇/利用率…),
# 而且是每次 Update() 都完整重取。
# 这里把字段加满,看成本是不是线性涨。

param([int]$MeasureSeconds = 15)

$script:Cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
$ErrorActionPreference = 'Continue'

function Measure-Loop {
    param([string]$Label, [string]$NsmiArgs, [int]$Seconds)

    Write-Host "--- $Label ---"
    $p = Start-Process -FilePath 'nvidia-smi.exe' -ArgumentList $NsmiArgs `
         -NoNewWindow -PassThru -RedirectStandardOutput 'nsmi_out.txt' -RedirectStandardError 'nsmi_err.txt'
    Start-Sleep -Seconds 3
    $p.Refresh()
    $cpu0 = $p.UserProcessorTime.TotalSeconds + $p.PrivilegedProcessorTime.TotalSeconds
    $wall0 = Get-Date
    Start-Sleep -Seconds $Seconds
    $p.Refresh()
    $cpu1 = $p.UserProcessorTime.TotalSeconds + $p.PrivilegedProcessorTime.TotalSeconds
    $wall1 = Get-Date
    $wallSec = ($wall1 - $wall0).TotalSeconds
    $cpuSec = $cpu1 - $cpu0
    if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }

    # 数一下实际输出了几行(确认真的在跑)
    $lines = (Get-Content 'nsmi_out.txt' -ErrorAction SilentlyContinue | Measure-Object -Line).Lines
    $pct = if ($wallSec -gt 0) { $cpuSec / $wallSec * 100 } else { 0 }
    Write-Host ("  outputs: {0} lines over {1:F0}s  (=> {2:F1} queries/s)" -f $lines, $wallSec, ($lines / $wallSec))
    Write-Host ("  CPU(user+sys): {0:F3}s over {1:F1}s wall = {2:F2}% of one core" -f $cpuSec, $wallSec, $pct)
    Write-Host ("  => whole machine: {0:F4}%   |  per-query CPU: {1:F2}ms" -f ($pct / $script:Cores), $(if ($lines -gt 0) { $cpuSec * 1000 / $lines } else { 0 }))
    Write-Host ""
}

# 全部 NVIDIA 字段
$all = '--query-gpu=timestamp,name,pstate,temperature.gpu,temperature.memory,power.draw,power.limit,clocks.current.graphics,clocks.current.memory,clocks.current.sm,clocks.current.video,utilization.gpu,utilization.memory,memory.total,memory.used,pcie.link.gen.current,pcie.link.width.current --format=csv,noheader'
$few = '--query-gpu=temperature.gpu,power.draw,clocks.current.graphics --format=csv,noheader'

Measure-Loop -Label "3 fields @ 1Hz" -NsmiArgs "-l 1 $few" -Seconds $MeasureSeconds
Measure-Loop -Label "18 fields @ 1Hz" -NsmiArgs "-l 1 $all" -Seconds $MeasureSeconds
Measure-Loop -Label "18 fields @ 0.2s (5Hz)" -NsmiArgs "-l 200 $all" -Seconds $MeasureSeconds

Remove-Item nsmi_out.txt, nsmi_err.txt -ErrorAction SilentlyContinue
