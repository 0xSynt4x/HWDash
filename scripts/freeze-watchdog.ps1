# Freeze         「      」    ,      
#
#   (2026-11-05):
#       :「Edge     webview2     freeze,        」;
#        :             , **        ** 
#
#      (  ):       GPU      /   WHEA      
#                             ETW    DWM/Explorer      
#
#   (  ):
#     「CPU   」      CPU    ,      
#      **SendMessageTimeout         **:
#         Explorer / Chromium    **  **  ;
#              , **  ** 
#      Windows     「   」       ,     
#
#   :
#         ,  WPR      trace(GPU + Edge + DesktopComposition),
#       /     nvidia-smi            
#
#   :
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/freeze-watchdog.ps1
#   (   ;Ctrl+C       )

param(
    [int]$ProbeIntervalSec = 3,
    #       (  )         ;        
    [int]$MessageTimeoutMs = 1500,
    #            freeze(    )
    [int]$ConsecutiveNeeded = 2,
    # WPR     ( )
    [int]$TraceSeconds = 10,
    [string]$OutDir = 'C:\Temp\freeze-captures'
)

$ErrorActionPreference = 'SilentlyContinue'
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$LogFile = Join-Path $OutDir 'watchdog.log'

function Write-Log($msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss.fff'), $msg
    Add-Content -Path $LogFile -Value $line -Encoding UTF8
}

# ──        ──
if (-not ('Win32Probe' -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;

public class Win32Probe {
    [DllImport("user32.dll", SetLastError=true)]
    public static extern IntPtr SendMessageTimeout(
        IntPtr hWnd, uint Msg, UIntPtr wParam, StringBuilder lParam,
        uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);

    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr hWnd);

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);

    [DllImport("user32.dll")]
    public static extern IntPtr GetShellWindow();

    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetClassName(IntPtr hWnd, StringBuilder s, int n);

    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    public const uint WM_NULL = 0x0000;
    public const uint SMTO_ABORTIFHUNG = 0x0002;

    /// <summary>            true =     </summary>
    public static bool IsResponsive(IntPtr hWnd, uint timeoutMs) {
        UIntPtr result;
        var sb = new StringBuilder(64);
        IntPtr ok = SendMessageTimeout(hWnd, WM_NULL, UIntPtr.Zero, sb,
            SMTO_ABORTIFHUNG, timeoutMs, out result);
        return ok != IntPtr.Zero;
    }

    /// <summary>                   </summary>
    public static IntPtr[] FindWindows(uint targetPid) {
        var list = new System.Collections.Generic.List<IntPtr>();
        EnumWindows((h, l) => {
            uint pid;
            GetWindowThreadProcessId(h, out pid);
            if (pid == targetPid && IsWindowVisible(h)) list.Add(h);
            return true;
        }, IntPtr.Zero);
        return list.ToArray();
    }
}
'@
}

function Get-ExplorerWindows {
    $p = Get-Process explorer -ErrorAction SilentlyContinue
    if (-not $p) { return @() }
    [Win32Probe]::FindWindows([uint32]$p.Id)
}

function Get-CriticalWindows {
    # Explorer(   /     )            「Shell     」
    $result = @()
    $shell = [Win32Probe]::GetShellWindow()
    if ($shell -ne [IntPtr]::Zero) { $result += $shell }
    foreach ($w in Get-ExplorerWindows) { $result += $w }
    #   
    $result | Select-Object -Unique
}

Write-Log "==============================================="
Write-Log "Freeze watchdog started"
Write-Log "  probe interval: ${ProbeIntervalSec}s   window timeout: ${MessageTimeoutMs}ms   consecutive needed: $ConsecutiveNeeded"
Write-Log "  output dir: $OutDir"
Write-Log "==============================================="

$consecutive = 0

while ($true) {
    $windows = Get-CriticalWindows

    if ($windows.Count -eq 0) {
        $consecutive = 0
        Start-Sleep -Seconds $ProbeIntervalSec
        continue
    }

    $unresponsive = @()
    foreach ($w in $windows) {
        if (-not [Win32Probe]::IsResponsive($w, [uint32]$MessageTimeoutMs)) {
            $unresponsive += $w
        }
    }

    if ($unresponsive.Count -gt 0) {
        $consecutive++
        Write-Log ("probe {0}: {1}/{2} windows unresponsive (consecutive #{3})" -f `
            (Get-Date -Format 'HH:mm:ss'), $unresponsive.Count, $windows.Count, $consecutive)

        if ($consecutive -ge $ConsecutiveNeeded) {
            $consecutive = 0
            Capture-Freeze
        }
    } else {
        if ($consecutive -gt 0) {
            Write-Log "recovered (was unresponsive for $consecutive consecutive probes)"
        }
        $consecutive = 0
    }

    Start-Sleep -Seconds $ProbeIntervalSec
}

function Capture-Freeze {
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $dir = Join-Path $OutDir $stamp
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    Write-Log "FREEZE CAPTURED - saving to $dir"

    # 1) WPR trace(GPU + Edge +     )
    try {
        & wpr.exe -start GPU -filemode 2>&1 | Out-Null
        & wpr.exe -start EdgeBrowser -filemode 2>&1 | Out-Null
        Start-Sleep -Seconds $TraceSeconds
        & wpr.exe -stop (Join-Path $dir 'trace.etl') 2>&1 | Out-Null
        Write-Log "  WPR trace saved"
    } catch {
        Write-Log "  WPR failed: $_"
    }

    # 2)     
    Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match 'msedgewebview2|msedge|explorer|dwm|HWDash|hwdash-sidecar|SearchIndexer|ShellExperience|StartMenu' } |
        Select-Object ProcessId, ParentProcessId, Name, CreationDate, CommandLine |
        Format-List | Out-File (Join-Path $dir 'processes.txt') -Encoding UTF8

    # 3)     (          )
    foreach ($n in 'explorer','msedgewebview2','msedge','dwm') {
        foreach ($p in (Get-Process $n -ErrorAction SilentlyContinue)) {
            try {
                $p.Threads | Select-Object Id, ThreadState, WaitReason, TotalProcessorTime, StartTime |
                    Sort-Object TotalProcessorTime -Descending | Select-Object -First 40 |
                    Format-Table -AutoSize | Out-File (Join-Path $dir "threads-$n-$($p.Id).txt") -Encoding UTF8
            } catch {}
        }
    }

    # 4)     
    & nvidia-smi -q 2>&1 | Out-File (Join-Path $dir 'nvidia-smi-q.txt') -Encoding UTF8
    & nvidia-smi 2>&1 | Out-File (Join-Path $dir 'nvidia-smi.txt') -Encoding UTF8

    # 5) ETW   
    & logman query -ets 2>&1 | Out-File (Join-Path $dir 'etw-sessions.txt') -Encoding UTF8

    # 6)     (    5   )
    $since = (Get-Date).AddMinutes(-5)
    Get-WinEvent -FilterHashtable @{LogName='System'; StartTime=$since} -MaxEvents 200 -ErrorAction SilentlyContinue |
        Select-Object TimeCreated, Id, ProviderName, Message | Format-List |
        Out-File (Join-Path $dir 'events-system.txt') -Encoding UTF8
    Get-WinEvent -FilterHashtable @{LogName='Application'; StartTime=$since} -MaxEvents 200 -ErrorAction SilentlyContinue |
        Select-Object TimeCreated, Id, ProviderName, Message | Format-List |
        Out-File (Join-Path $dir 'events-app.txt') -Encoding UTF8

    # 7)      
    $counters = @(
        '\Processor(_Total)\% Processor Time','\System\Processor Queue Length',
        '\Memory\Available MBytes','\Memory\Committed Bytes','\Memory\Pool Nonpaged Bytes',
        '\PhysicalDisk(_Total)\Avg. Disk sec/Transfer','\PhysicalDisk(_Total)\Current Disk Queue Length',
        '\System\Context Switches/sec','\System\Threads'
    )
    try {
        (Get-Counter $counters -SampleInterval 1 -MaxSamples 5 -ErrorAction SilentlyContinue).CounterSamples |
            Select-Object Path, CookedValue | Export-Csv (Join-Path $dir 'counters.csv') -NoTypeInformation -Encoding UTF8
    } catch {}

    Write-Log "  capture complete"
}
