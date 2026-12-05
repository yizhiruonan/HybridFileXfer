param([int]$Vk = 0x23, [string]$Proc = "HybridFileXfer-Receiver")
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class K {
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint msg, IntPtr wp, IntPtr lp);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
}
"@
$p = Get-Process -Name $Proc -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output "NOWINDOW"; exit 1 }
$h = $p.MainWindowHandle
[void][K]::SetForegroundWindow($h)
Start-Sleep -Milliseconds 200
[void][K]::PostMessage($h, 0x0100, [IntPtr]$Vk, [IntPtr]0x00000001)   # WM_KEYDOWN
Start-Sleep -Milliseconds 80
[void][K]::PostMessage($h, 0x0101, [IntPtr]$Vk, [IntPtr]0xC0000001)   # WM_KEYUP
Write-Output "KEY 0x$('{0:X}' -f $Vk)"
