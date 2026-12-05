param([string]$Title="配对手机",[string]$Out="C:\Users\nil\Desktop\hfx-rc-run\pw.png")
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;using System.Runtime.InteropServices;
public class PW {
  [DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c,string t);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
}
"@
[void][PW]::SetProcessDpiAwarenessContext([IntPtr](-4))
$h=[PW]::FindWindowW([NullString]::Value,$Title)
if($h -eq [IntPtr]::Zero){Write-Output "NOWINDOW";exit 1}
$r=New-Object PW+RECT; [void][PW]::GetWindowRect($h,[ref]$r)
$w=$r.Right-$r.Left; $hh=$r.Bottom-$r.Top
$bmp=New-Object System.Drawing.Bitmap($w,$hh)
$g=[System.Drawing.Graphics]::FromImage($bmp)
$hdc=$g.GetHdc()
$ok=[PW]::PrintWindow($h,$hdc,2)
$g.ReleaseHdc($hdc); $g.Dispose()
$bmp.Save($Out,[System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose()
Write-Output ("PRINTWINDOW ok=" + $ok + " " + $w + "x" + $hh + " -> " + $Out)