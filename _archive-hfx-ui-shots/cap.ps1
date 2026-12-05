param([string]$Proc = "hfx-gui", [string]$Out = "C:\Users\nil\Desktop\hfx-ui\shots\shot.png")
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class W {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][W]::SetProcessDpiAwarenessContext([IntPtr](-4))
$p = Get-Process -Name $Proc -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output "NOWINDOW proc=$Proc"; exit 1 }
$h = $p.MainWindowHandle
if (-not [W]::IsWindowVisible($h)) { Write-Output "HIDDEN"; exit 2 }
$HWND_TOPMOST = [IntPtr](-1)
$SWP = 0x0001 -bor 0x0040   # NOSIZE | SHOWWINDOW
[void][W]::SetWindowPos($h, $HWND_TOPMOST, 0, 0, 0, 0, $SWP)
[void][W]::SetForegroundWindow($h)
Start-Sleep -Milliseconds 700
$wr = New-Object W+RECT
[void][W]::GetWindowRect($h, [ref]$wr)
$dpi = [W]::GetDpiForWindow($h)
$cr = New-Object W+RECT
[void][W]::GetClientRect($h, [ref]$cr)
$pt = New-Object W+POINT
[void][W]::ClientToScreen($h, [ref]$pt)
$w = $cr.Right - $cr.Left
$hh = $cr.Bottom - $cr.Top
$bmp = New-Object System.Drawing.Bitmap($w, $hh)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($pt.X, $pt.Y, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
$g.Dispose()
New-Item -ItemType Directory -Force -Path (Split-Path $Out) | Out-Null
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
[void][W]::SetWindowPos($h, [IntPtr](-2), 0, 0, 0, 0, $SWP)
Write-Output "DPI $dpi WINDOW $($wr.Right-$wr.Left)x$($wr.Bottom-$wr.Top) CLIENT $w x $hh AT $($pt.X) $($pt.Y) -> $Out"
