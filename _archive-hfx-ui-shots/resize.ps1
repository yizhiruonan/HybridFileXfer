param([string]$Title="多轨快传",[int]$W=536,[int]$H=620)
Add-Type @"
using System;using System.Runtime.InteropServices;
public class RS {
  [DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c,string t);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h,IntPtr a,int x,int y,int cx,int cy,uint f);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
}
"@
$h=[RS]::FindWindowW([NullString]::Value,$Title)
if($h -eq [IntPtr]::Zero){Write-Output "NOWINDOW";exit 1}
[void][RS]::SetWindowPos($h,[IntPtr](0),0,0,$W,$H,0x0004)
Start-Sleep -Milliseconds 400
$wr=New-Object RS+RECT; [void][RS]::GetWindowRect($h,[ref]$wr)
$cr=New-Object RS+RECT; [void][RS]::GetClientRect($h,[ref]$cr)
Write-Output ("after resize window=" + ($wr.Right-$wr.Left) + "x" + ($wr.Bottom-$wr.Top) + " client=" + ($cr.Right-$cr.Left) + "x" + ($cr.Bottom-$cr.Top))