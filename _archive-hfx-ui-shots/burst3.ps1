param([string]$Title = [NullString]::Value, [int]$X = -1, [int]$Y = -1, [string]$Dir = "C:\Users\nil\Desktop\hfx-ui\shots\anim", [int]$Count = 8, [int]$GapMs = 20)
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class C3 {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][C3]::SetProcessDpiAwarenessContext([IntPtr](-4))
$h = [C3]::FindWindowW($Title, "多轨快传")
if ($h -eq [IntPtr]::Zero) { $h = [C3]::FindWindowW([NullString]::Value, "多轨快传") }
if ($h -eq [IntPtr]::Zero) { Write-Output "NOWINDOW"; exit 3 }
New-Item -ItemType Directory -Force -Path $Dir | Out-Null
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$tClick = -1
function Snap([IntPtr]$hw, [string]$path) {
  $cr = New-Object C3+RECT; [void][C3]::GetClientRect($hw, [ref]$cr)
  $pt = New-Object C3+POINT; [void][C3]::ClientToScreen($hw, [ref]$pt)
  $w = $cr.Right - $cr.Left; $hh = $cr.Bottom - $cr.Top
  if ($w -le 0 -or $hh -le 0) { return "$w x $hh" }
  $bmp = New-Object System.Drawing.Bitmap($w, $hh)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($pt.X, $pt.Y, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose()
  return "$w x $hh"
}
$sz = Snap $h "$Dir\f00.png"
Write-Output ("f00 t=0 CLIENT " + $sz)
if ($X -ge 0 -and $Y -ge 0) {
  $lp = [IntPtr](($Y -shl 16) -bor $X)
  [void][C3]::PostMessage($h, 0x0200, [IntPtr]0, $lp)
  [void][C3]::PostMessage($h, 0x0201, [IntPtr]1, $lp)
  [void][C3]::PostMessage($h, 0x0202, [IntPtr]0, $lp)
  $tClick = $sw.ElapsedMilliseconds
}
for ($i = 1; $i -le $Count; $i++) {
  if ($GapMs -gt 0) { Start-Sleep -Milliseconds $GapMs }
  $sz = Snap $h ("$Dir\f{0:d2}.png" -f $i)
  Write-Output (("f{0:d2} t={1}ms CLIENT {2}" -f $i, $sw.ElapsedMilliseconds, $sz))
}
Write-Output ("clickAt=" + $tClick + "ms")