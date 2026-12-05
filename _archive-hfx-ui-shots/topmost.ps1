param([string]$Title)
Add-Type @"
using System;using System.Runtime.InteropServices;
public class TM {
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x,int y,int cx,int cy,uint f);
}
"@
$h = [TM]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOWINDOW"; exit 1 }
[void][TM]::SetWindowPos($h, [IntPtr](-1), 0,0,0,0, 0x0002 -bor 0x0001 -bor 0x0010)
Write-Output "TOPMOST $Title"