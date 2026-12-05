Add-Type @"
using System;using System.Runtime.InteropServices;
public class WG2 {
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X,Y; }
}
"@
[void][WG2]::SetProcessDpiAwarenessContext([IntPtr](-4))
Write-Output "--- config.ini ---"
Get-Content "C:\Users\nil\Desktop\hfx-integ\HybridFileXfer-Receiver\target\debug\config.ini"
Write-Output "--- app window ---"
$p = Get-Process HybridFileXfer-Receiver -ErrorAction SilentlyContinue | Select-Object -First 1
if ($p) {
  $h = $p.MainWindowHandle
  $wr = New-Object WG2+RECT; [void][WG2]::GetWindowRect($h, [ref]$wr)
  $cr = New-Object WG2+RECT; [void][WG2]::GetClientRect($h, [ref]$cr)
  $pt = New-Object WG2+POINT; [void][WG2]::ClientToScreen($h, [ref]$pt)
  Write-Output ("hwnd=" + $h + " window=" + $wr.Left + "," + $wr.Top + " " + ($wr.Right-$wr.Left) + "x" + ($wr.Bottom-$wr.Top) + " client=" + ($cr.Right-$cr.Left) + "x" + ($cr.Bottom-$cr.Top) + " clientOrigin=" + $pt.X + "," + $pt.Y)
} else { Write-Output "no app" }
Write-Output "--- all windows with a main handle ---"
Get-Process | Where-Object { $_.MainWindowHandle -ne 0 } | ForEach-Object {
  $h2 = $_.MainWindowHandle
  $r2 = New-Object WG2+RECT; [void][WG2]::GetWindowRect($h2, [ref]$r2)
  Write-Output ($_.ProcessName + " | " + $r2.Left + "," + $r2.Top + " " + ($r2.Right-$r2.Left) + "x" + ($r2.Bottom-$r2.Top))
}