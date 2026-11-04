# nvidia-smi 轮询的 CPU 成本基准
#
# 目的:独立验证「查询 NVIDIA 传感器」到底烧多少 CPU,
#       不依赖 HWDash 的任何代码 —— 如果 nvidia-smi 也占 1%+,
#       就说明是 NVAPI 本身重,跟我们的实现无关。
#
# 方法:用 nvidia-smi 的 loop 模式(-l)起一个长驻进程,
#       再用 Get-Process 精确读它的 User+Kernel CPU 时间。
#       这是 Windows 上唯一能干净区分「wall time(含等待)」和「真烧的 CPU」的办法。

param([int]$MeasureSeconds = 15)

$ErrorActionPreference = 'Continue'

$script:Cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors

function Measure-NvidiaSmiLoop {
    param(
        [string]$Label,
        [string]$NsmiArgs,
        [int]$Seconds
    )

    Write-Host "--- $Label ---"

    $p = Start-Process -FilePath 'nvidia-smi.exe' -ArgumentList $NsmiArgs `
         -NoNewWindow -PassThru -RedirectStandardOutput 'nsmi_out.txt' -RedirectStandardError 'nsmi_err.txt'

    Start-Sleep -Seconds 3   # 让它跑起来

    $p.Refresh()
    $cpu0 = $p.UserProcessorTime.TotalSeconds + $p.PrivilegedProcessorTime.TotalSeconds
    $wall0 = (Get-Date)

    Start-Sleep -Seconds $Seconds

    $p.Refresh()
    $cpu1 = $p.UserProcessorTime.TotalSeconds + $p.PrivilegedProcessorTime.TotalSeconds
    $wall1 = (Get-Date)

    $wallSec = ($wall1 - $wall0).TotalSeconds
    $cpuSec = $cpu1 - $cpu0

    if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }

    $pct = if ($wallSec -gt 0) { $cpuSec / $wallSec * 100 } else { 0 }

    Write-Host ("  wall: {0:F1}s   CPU(user+sys): {1:F3}s   => {2:F2}% of one core" -f $wallSec, $cpuSec, $pct)
    Write-Host ("  => as % of whole machine ({0} logical cores): {1:F3}%" -f $script:Cores, ($pct / $script:Cores))
    Write-Host ""
}

Write-Host "=== logical cores ==="
Write-Host ("  {0}" -f $script:Cores)
Write-Host ""

Write-Host "=== system baseline (no nvidia-smi) ==="
$base = (Get-Counter '\Processor(_Total)\% Processor Time' -SampleInterval 1 -MaxSamples 5).CounterSamples | ForEach-Object { $_.CookedValue }
Write-Host ("  whole-machine CPU: {0:F1}%" -f ($base | Measure-Object -Average).Average)
Write-Host ""

$q = '--query-gpu=temperature.gpu,power.draw,clocks.current.graphics --format=csv,noheader'

Measure-NvidiaSmiLoop -Label "loop 1s (1Hz)"    -NsmiArgs "-l 1 $q" -Seconds $MeasureSeconds
Measure-NvidiaSmiLoop -Label "loop 2s (0.5Hz)"  -NsmiArgs "-l 2 $q" -Seconds $MeasureSeconds
Measure-NvidiaSmiLoop -Label "tight loop (max)"  -NsmiArgs "-l 0 $q" -Seconds $MeasureSeconds

Remove-Item nsmi_out.txt, nsmi_err.txt -ErrorAction SilentlyContinue
