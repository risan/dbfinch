# Drives the app for screenshots and smoke checks: starts it, runs steps,
# then closes it. Coordinates are client-area pixels (physical).
#   .\scripts\drive.ps1 -ConfigDir $dir -Steps "wait:3000","keys:^{ENTER}","wait:2000","shot:docs\screenshots\x.png","mem"
# Steps:
#   wait:<ms>          sleep
#   keys:<sendkeys>    send keys (SendKeys syntax: ^ Ctrl, + Shift, {ENTER}, {ESC})
#   type:<text>        type literal text
#   click:<x>,<y>      left click; dclick:<x>,<y> double click; rclick:<x>,<y> right click
#   drag:<x1>,<y1>,<x2>,<y2>  press, move and release the left button
#   shot:<path>        save a PNG of the window
#   mem                print private bytes, private working set and working set
#   close              post WM_CLOSE (the app may ask before quitting)
# -AttachPid <id> drives an instance that is already running instead of starting one.
#   scale:<percent>    (informational only; scaling is a Windows setting)
param(
    [string]$Exe = "target\release\dbfinch.exe",
    [string]$ConfigDir = "",
    [string[]]$Steps = @(),
    [switch]$KeepOpen,
    [int]$AttachPid = 0
)

Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Drive {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
    [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int size);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
    // The visible DBFinch window, excluding the small helper windows made by winit.
    public static IntPtr Find(uint target) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            uint pid;
            GetWindowThreadProcessId(h, out pid);
            if (pid == target && IsWindowVisible(h)) {
                var title = new System.Text.StringBuilder(256);
                GetWindowText(h, title, 256);
                if (title.ToString().StartsWith("DBFinch", StringComparison.Ordinal)) { found = h; return false; }
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
"@
[Drive]::SetProcessDPIAware() | Out-Null

if ($ConfigDir) {
    $env:DBFINCH_CONFIG_DIR = $ConfigDir
}

$watch = [System.Diagnostics.Stopwatch]::StartNew()
if ($AttachPid) {
    $proc = Get-Process -Id $AttachPid
} else {
    $proc = Start-Process -FilePath $Exe -PassThru
}

$handle = [IntPtr]::Zero

while ($handle -eq [IntPtr]::Zero -and $watch.ElapsedMilliseconds -lt 10000) {
    Start-Sleep -Milliseconds 10
    $handle = [Drive]::Find([uint32]$proc.Id)
}

"StartMs: $($watch.ElapsedMilliseconds)  Pid: $($proc.Id)"
Add-Type -Name Post -Namespace W -MemberDefinition '[DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);'


function Focus-App {
    [Drive]::SetForegroundWindow($handle) | Out-Null
    Start-Sleep -Milliseconds 120
}

function Click-At([int]$x, [int]$y, [uint32]$down, [uint32]$up, [int]$times) {
    Focus-App
    $point = New-Object Drive+POINT
    $point.X = $x
    $point.Y = $y
    [Drive]::ClientToScreen($handle, [ref]$point) | Out-Null
    [Drive]::SetCursorPos($point.X, $point.Y) | Out-Null
    Start-Sleep -Milliseconds 80

    for ($i = 0; $i -lt $times; $i++) {
        [Drive]::mouse_event($down, 0, 0, 0, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 30
        [Drive]::mouse_event($up, 0, 0, 0, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 60
    }
}

foreach ($step in $Steps) {
    $kind, $arg = $step.Split(":", 2)

    switch ($kind) {
        "wait" {
            Start-Sleep -Milliseconds ([int]$arg)
        }
        "keys" {
            Focus-App
            [System.Windows.Forms.SendKeys]::SendWait($arg)
        }
        "type" {
            Focus-App
            $escaped = ($arg -replace '([+^%~(){}\[\]])', '{$1}')
            [System.Windows.Forms.SendKeys]::SendWait($escaped)
        }
        "click" {
            $x, $y = $arg.Split(",")
            Click-At ([int]$x) ([int]$y) 0x0002 0x0004 1
        }
        "drag" {
            $x1, $y1, $x2, $y2 = $arg.Split(",") | ForEach-Object { [int]$_ }
            Focus-App
            $point = New-Object Drive+POINT
            $point.X = $x1
            $point.Y = $y1
            [Drive]::ClientToScreen($handle, [ref]$point) | Out-Null
            [Drive]::SetCursorPos($point.X, $point.Y) | Out-Null
            Start-Sleep -Milliseconds 80
            [Drive]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)

            for ($i = 1; $i -le 10; $i++) {
                Start-Sleep -Milliseconds 30
                [Drive]::SetCursorPos($point.X + ($x2 - $x1) * $i / 10, $point.Y + ($y2 - $y1) * $i / 10) | Out-Null
            }

            Start-Sleep -Milliseconds 60
            [Drive]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
        }
        "dclick" {
            $x, $y = $arg.Split(",")
            Click-At ([int]$x) ([int]$y) 0x0002 0x0004 2
        }
        "rclick" {
            $x, $y = $arg.Split(",")
            Click-At ([int]$x) ([int]$y) 0x0008 0x0010 1
        }
        "move" {
            $x, $y = $arg.Split(",")
            $point = New-Object Drive+POINT
            $point.X = [int]$x
            $point.Y = [int]$y
            [Drive]::ClientToScreen($handle, [ref]$point) | Out-Null
            [Drive]::SetCursorPos($point.X, $point.Y) | Out-Null
        }
        "shot" {
            Focus-App
            Start-Sleep -Milliseconds 300
            $rect = New-Object Drive+RECT
            # DWMWA_EXTENDED_FRAME_BOUNDS = 9: the visible frame, without the shadow.
            [Drive]::DwmGetWindowAttribute($handle, 9, [ref]$rect, 16) | Out-Null
            $width = $rect.Right - $rect.Left
            $height = $rect.Bottom - $rect.Top
            $bitmap = New-Object System.Drawing.Bitmap $width, $height
            $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
            $graphics.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bitmap.Size)
            $path = if ([System.IO.Path]::IsPathRooted($arg)) { $arg } else { Join-Path (Get-Location) $arg }
            $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
            $graphics.Dispose()
            $bitmap.Dispose()
            "Shot: $arg ($width x $height)"
        }
        "close" {
            [W.Post]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
        }
        "mem" {
            $proc.Refresh()
            $perf = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess = $($proc.Id)"
            "Memory: private {0} MB, private WS {1} MB, WS {2} MB" -f `
                [math]::Round($proc.PrivateMemorySize64 / 1MB, 1), `
                [math]::Round($perf.WorkingSetPrivate / 1MB, 1), `
                [math]::Round($proc.WorkingSet64 / 1MB, 1)
        }
        "cpu" {
            $proc.Refresh()
            $before = $proc.TotalProcessorTime.TotalMilliseconds
            Start-Sleep -Seconds 3
            $proc.Refresh()
            $after = $proc.TotalProcessorTime.TotalMilliseconds
            "IdleCpu: {0}%" -f [math]::Round(($after - $before) / 3000 * 100 / [Environment]::ProcessorCount, 2)
        }
    }
}

if (-not $KeepOpen) {
    # WM_CLOSE to the main window, so the app saves its state.
    [W.Post]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    Start-Sleep -Milliseconds 1000

    if (-not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force
    }
}
