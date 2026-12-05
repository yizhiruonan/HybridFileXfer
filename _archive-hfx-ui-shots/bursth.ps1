param([string]$Proc="hfx-gui-afe1d95",[int]$X=141,[int]$Y=16,[int]$Count=30,[int]$GapMs=60,[string]$Dir="")
Add-Type @"
using System;using System.Runtime.InteropServices;
public class BH {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c,string t);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h,uint m,IntPtr w,IntPtr l);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
}
"@
[void][BH]::SetProcessDpiAwarenessContext([IntPtr](-4))
$h=[BH]::FindWindowW([NullString]::Value,"多轨快传")
if($h -eq [IntPtr]::Zero){Write-Output "NOWINDOW";exit 1}
$sw=[Diagnostics.Stopwatch]::StartNew()
$lp=[IntPtr](($Y -shl 16) -bor $X)
[void][BH]::PostMessage($h,0x0200,[IntPtr]0,$lp)
[void][BH]::PostMessage($h,0x0201,[IntPtr]1,$lp)
[void][BH]::PostMessage($h,0x0202,[IntPtr]0,$lp)
$tc=$sw.ElapsedMilliseconds
for($i=0;$i -lt $Count;$i++){
  $r=New-Object BH+RECT; [void][BH]::GetClientRect($h,[ref]$r)
  Write-Output ("t={0}ms {1}x{2}" -f ($sw.ElapsedMilliseconds-$tc), ($r.Right-$r.Left), ($r.Bottom-$r.Top))
  Start-Sleep -Milliseconds $GapMs
}