param([string]$Title)
Add-Type @"
using System;using System.Runtime.InteropServices;
public class FG {
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, System.Text.StringBuilder s, int n);
}
"@
$h = [FG]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOWINDOW"; exit 1 }
[void][FG]::SetForegroundWindow($h)
Start-Sleep -Milliseconds 400
$f = [FG]::GetForegroundWindow()
$sb = New-Object System.Text.StringBuilder 256
[void][FG]::GetWindowTextW($f, $sb, 256)
Write-Output ("FG=[" + $sb.ToString() + "] match=" + ($f -eq $h))