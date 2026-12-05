param([string]$Title = "多轨快传", [int]$X = 0, [int]$Y = 0, [string]$Dir = "C:\Users\nil\Desktop\hfx-ui\shots\anim", [int]$Count = 8, [int]$GapMs = 20, [switch]$NoClick)
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class C2 {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][C2]::SetProcessDpiAwarenessContext([IntPtr](-4))
$h = [C2]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOTITLE $Title"; exit 3 }
New-Item -ItemType Directory -Force -Path $Dir | Out-Null
$cr = New-Object C2+RECT; [void][C2]::GetClientRect($h, [ref]$cr)
$pt = New-Object C2+POINT; [void][C2]::ClientToScreen($h, [ref]$pt)
$w = $cr.Right - $cr.Left; $hh = $cr.Bottom - $cr.Top
$bmp = New-Object System.Drawing.Bitmap($w, $hh)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$size = New-Object System.Drawing.Size($w, $hh)
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$g.CopyFromScreen($pt.X, $pt.Y, 0, 0, $size)
$bmp.Save("$Dir\f00.png", [System.Drawing.Imaging.ImageFormat]::Png)
$tClick = -1
if (-not $NoClick) {
  $lp = [IntPtr](($Y -shl 16) -bor $X)
  [void][C2]::PostMessage($h, 0x0200, [IntPtr]0, $lp)
  [void][C2]::PostMessage($h, 0x0201, [IntPtr]1, $lp)
  [void][C2]::PostMessage($h, 0x0202, [IntPtr]0, $lp)
  $tClick = $sw.ElapsedMilliseconds
}
for ($i = 1; $i -le $Count; $i++) {
  if ($GapMs -gt 0) { Start-Sleep -Milliseconds $GapMs }
  $g.CopyFromScreen($pt.X, $pt.Y, 0, 0, $size)
  $bmp.Save(("$Dir\f{0:d2}.png" -f $i), [System.Drawing.Imaging.ImageFormat]::Png)
  Write-Output ("f{0:d2} t={1}ms" -f $i, $sw.ElapsedMilliseconds)
}
Write-Output ("CLIENT $w x $hh clickAt=" + $tClick + "ms")