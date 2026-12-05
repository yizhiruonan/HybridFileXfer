param([string]$Proc = "hfx-gui-8d61220")
Add-Type @"
using System;using System.Runtime.InteropServices;
public class WG3 {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X,Y; }
}
"@
[void][WG3]::SetProcessDpiAwarenessContext([IntPtr](-4))
$p = Get-Process -Name $Proc -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output "NOWINDOW"; exit 1 }
$h = $p.MainWindowHandle
$wr = New-Object WG3+RECT; [void][WG3]::GetWindowRect($h, [ref]$wr)
$cr = New-Object WG3+RECT; [void][WG3]::GetClientRect($h, [ref]$cr)
$pt = New-Object WG3+POINT; [void][WG3]::ClientToScreen($h, [ref]$pt)
Write-Output ("proc=" + $p.ProcessName + " hwnd=" + $h + " title=[" + $p.MainWindowTitle + "]")
Write-Output ("window=" + $wr.Left + "," + $wr.Top + " " + ($wr.Right-$wr.Left) + "x" + ($wr.Bottom-$wr.Top))
Write-Output ("client=" + ($cr.Right-$cr.Left) + "x" + ($cr.Bottom-$cr.Top) + " origin=" + $pt.X + "," + $pt.Y)