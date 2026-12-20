# Starts the app, measures start time, idle memory and idle CPU, takes a
# screenshot of its window, then closes it.
#   .\scripts\measure.ps1 -Exe target\release\dbfinch.exe -Shot docs\screenshots\x.png -Wait 5
param(
    [string]$Exe = "target\release\dbfinch.exe",
    [string]$Shot = "",
    [int]$Wait = 5,
    [string]$AppArgs = "",
    [switch]$KeepOpen
)

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Win {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int size);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
}
"@
[Win]::SetProcessDPIAware() | Out-Null

$watch = [System.Diagnostics.Stopwatch]::StartNew()
if ($AppArgs) {
    $proc = Start-Process -FilePath $Exe -ArgumentList $AppArgs -PassThru
} else {
    $proc = Start-Process -FilePath $Exe -PassThru
}

while ($proc.MainWindowHandle -eq 0 -and $watch.ElapsedMilliseconds -lt 10000) {
    Start-Sleep -Milliseconds 10
    $proc.Refresh()
}
$startMs = $watch.ElapsedMilliseconds

Start-Sleep -Seconds $Wait
$proc.Refresh()
$cpuBefore = $proc.TotalProcessorTime.TotalMilliseconds
Start-Sleep -Seconds 3
$proc.Refresh()
$cpuAfter = $proc.TotalProcessorTime.TotalMilliseconds
$cpuPercent = [math]::Round(($cpuAfter - $cpuBefore) / 3000 * 100 / [Environment]::ProcessorCount, 2)

$privateMb = [math]::Round($proc.PrivateMemorySize64 / 1MB, 1)
$perf = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess = $($proc.Id)"
$privateWsMb = [math]::Round($perf.WorkingSetPrivate / 1MB, 1)
$workingMb = [math]::Round($proc.WorkingSet64 / 1MB, 1)

if ($Shot) {
    $handle = $proc.MainWindowHandle
    [Win]::SetForegroundWindow($handle) | Out-Null
    Start-Sleep -Milliseconds 400
    $rect = New-Object Win+RECT
    # DWMWA_EXTENDED_FRAME_BOUNDS = 9: the visible frame, without the shadow.
    [Win]::DwmGetWindowAttribute($handle, 9, [ref]$rect, 16) | Out-Null
    $width = $rect.Right - $rect.Left
    $height = $rect.Bottom - $rect.Top
    $bitmap = New-Object System.Drawing.Bitmap $width, $height
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bitmap.Size)
    $bitmap.Save((Join-Path (Get-Location) $Shot), [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()
}

[pscustomobject]@{
    StartMs = $startMs
    PrivateMB = $privateMb
    PrivateWorkingSetMB = $privateWsMb
    WorkingSetMB = $workingMb
    IdleCpuPercent = $cpuPercent
    Pid = $proc.Id
} | Format-List

if (-not $KeepOpen) {
    $proc.CloseMainWindow() | Out-Null
    Start-Sleep -Milliseconds 800
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force }
}
