param([int]$X = 0, [int]$Y = 80)
Add-Type @"
using System;using System.Runtime.InteropServices;
public class MV {
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X,Y; }
}
"@
$p = Get-Process HybridFileXfer-Receiver -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output "NOWINDOW"; exit 1 }
$h = $p.MainWindowHandle
$wr = New-Object MV+RECT; [void][MV]::GetWindowRect($h, [ref]$wr)
$cp = New-Object MV+POINT; [void][MV]::GetCursorPos([ref]$cp)
Write-Output ("before=" + $wr.Left + "," + $wr.Top + " " + ($wr.Right-$wr.Left) + "x" + ($wr.Bottom-$wr.Top) + "  cursor=" + $cp.X + "," + $cp.Y)
# SWP_NOSIZE(0x1)|SWP_NOZORDER(0x4)|SWP_NOACTIVATE(0x10) = 只挪位置
[void][MV]::SetWindowPos($h, [IntPtr]::Zero, $X, $Y, 0, 0, 0x0001 -bor 0x0004 -bor 0x0010)
Start-Sleep -Milliseconds 400
$wr2 = New-Object MV+RECT; [void][MV]::GetWindowRect($h, [ref]$wr2)
$cp2 = New-Object MV+POINT; [void][MV]::GetCursorPos([ref]$cp2)
Write-Output ("after=" + $wr2.Left + "," + $wr2.Top + " " + ($wr2.Right-$wr2.Left) + "x" + ($wr2.Bottom-$wr2.Top) + "  cursor=" + $cp2.X + "," + $cp2.Y)