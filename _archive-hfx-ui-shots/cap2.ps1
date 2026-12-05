param([string]$Proc = "HybridFileXfer-Receiver", [string]$Title = "", [string]$Out = "C:\Users\nil\Desktop\hfx-ui\shots\shot.png")
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class W2 {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][W2]::SetProcessDpiAwarenessContext([IntPtr](-4))
if ($Title -ne "") {
  $h = [W2]::FindWindowW([NullString]::Value, $Title)
  if ($h -eq [IntPtr]::Zero) { Write-Output "NOTITLE $Title"; exit 3 }
} else {
  $p = Get-Process -Name $Proc -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
  if (-not $p) { Write-Output "NOWINDOW"; exit 1 }
  $h = $p.MainWindowHandle
}
$SWP = 0x0001 -bor 0x0040
[void][W2]::SetWindowPos($h, [IntPtr](-1), 0, 0, 0, 0, $SWP)
[void][W2]::SetForegroundWindow($h)
Start-Sleep -Milliseconds 800
$cr = New-Object W2+RECT
[void][W2]::GetClientRect($h, [ref]$cr)
$pt = New-Object W2+POINT
[void][W2]::ClientToScreen($h, [ref]$pt)
$w = $cr.Right - $cr.Left; $hh = $cr.Bottom - $cr.Top
if ($w -le 0 -or $hh -le 0) { Write-Output "EMPTY $w x $hh"; exit 4 }
$bmp = New-Object System.Drawing.Bitmap($w, $hh)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($pt.X, $pt.Y, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
$g.Dispose()
New-Item -ItemType Directory -Force -Path (Split-Path $Out) | Out-Null
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
[void][W2]::SetWindowPos($h, [IntPtr](-2), 0, 0, 0, 0, $SWP)
Write-Output "CLIENT $w x $hh -> $Out"
