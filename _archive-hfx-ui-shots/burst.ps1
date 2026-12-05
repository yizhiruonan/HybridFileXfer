param([int]$X = 0, [int]$Y = 0, [string]$Dir = "C:\Users\nil\Desktop\hfx-ui\shots\anim", [int]$Count = 8, [int]$GapMs = 0)
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class B {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][B]::SetProcessDpiAwarenessContext([IntPtr](-4))
$p = Get-Process -Name HybridFileXfer-Receiver -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output "NOWINDOW"; exit 1 }
$h = $p.MainWindowHandle
New-Item -ItemType Directory -Force -Path $Dir | Out-Null
[void][B]::SetWindowPos($h, [IntPtr](-1), 0, 0, 0, 0, 0x0041)
[void][B]::SetForegroundWindow($h)
Start-Sleep -Milliseconds 600
$cr = New-Object B+RECT; [void][B]::GetClientRect($h, [ref]$cr)
$pt = New-Object B+POINT; [void][B]::ClientToScreen($h, [ref]$pt)
$w = $cr.Right - $cr.Left; $hh = $cr.Bottom - $cr.Top
$bmp = New-Object System.Drawing.Bitmap($w, $hh)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$sw = [System.Diagnostics.Stopwatch]::StartNew()
# 先拍一帧「点之前」
$g.CopyFromScreen($pt.X, $pt.Y, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
$bmp.Save("$Dir\f00.png", [System.Drawing.Imaging.ImageFormat]::Png)
Write-Output ("f00 t={0}ms" -f $sw.ElapsedMilliseconds)
# 发点击
$lp = [IntPtr](($Y -shl 16) -bor $X)
[void][B]::PostMessage($h, 0x0200, [IntPtr]0, $lp)
[void][B]::PostMessage($h, 0x0201, [IntPtr]1, $lp)
Start-Sleep -Milliseconds 20
[void][B]::PostMessage($h, 0x0202, [IntPtr]0, $lp)
for ($i = 1; $i -le $Count; $i++) {
  $g.CopyFromScreen($pt.X, $pt.Y, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
  $bmp.Save(("$Dir\f{0:d2}.png" -f $i), [System.Drawing.Imaging.ImageFormat]::Png)
  Write-Output ("f{0:d2} t={1}ms" -f $i, $sw.ElapsedMilliseconds)
  if ($GapMs -gt 0) { Start-Sleep -Milliseconds $GapMs }
}
$g.Dispose(); $bmp.Dispose()
[void][B]::SetWindowPos($h, [IntPtr](-2), 0, 0, 0, 0, 0x0041)
Write-Output "CLIENT $w x $hh"
