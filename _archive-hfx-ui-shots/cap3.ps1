param([string]$Title, [string]$Out, [string]$Mode = "client")
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class C4 {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][C4]::SetProcessDpiAwarenessContext([IntPtr](-4))
$h = [C4]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOWINDOW $Title"; exit 3 }
if ($Mode -eq "full") {
  $r = New-Object C4+RECT; [void][C4]::GetWindowRect($h, [ref]$r)
  $x = $r.Left; $y = $r.Top; $w = $r.Right - $r.Left; $hh = $r.Bottom - $r.Top
} else {
  $cr = New-Object C4+RECT; [void][C4]::GetClientRect($h, [ref]$cr)
  $pt = New-Object C4+POINT; [void][C4]::ClientToScreen($h, [ref]$pt)
  $x = $pt.X; $y = $pt.Y; $w = $cr.Right - $cr.Left; $hh = $cr.Bottom - $cr.Top
}
$bmp = New-Object System.Drawing.Bitmap($w, $hh)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
Write-Output ("CAPTURED $Mode $w x $hh -> $Out")