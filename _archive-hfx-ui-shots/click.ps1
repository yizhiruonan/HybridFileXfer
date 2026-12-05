param([int]$X, [int]$Y, [string]$Proc = "HybridFileXfer-Receiver", [string]$Mode = "post")
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class M {
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint msg, IntPtr wp, IntPtr lp);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint msg, IntPtr wp, IntPtr lp);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, IntPtr e);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][M]::SetProcessDpiAwarenessContext([IntPtr](-4))
$p = Get-Process -Name $Proc -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output "NOWINDOW"; exit 1 }
$h = $p.MainWindowHandle
$lp = [IntPtr](($Y -shl 16) -bor ($X -band 0xFFFF))
if ($Mode -eq "post") {
    # 合成鼠标消息：winit 的窗口过程直接吃 WM_LBUTTONDOWN/UP，不需要抢焦点
    [void][M]::PostMessage($h, 0x0200, [IntPtr]0, $lp)          # WM_MOUSEMOVE
    Start-Sleep -Milliseconds 80
    [void][M]::PostMessage($h, 0x0201, [IntPtr]1, $lp)          # WM_LBUTTONDOWN
    Start-Sleep -Milliseconds 80
    [void][M]::PostMessage($h, 0x0202, [IntPtr]0, $lp)          # WM_LBUTTONUP
    Write-Output "POSTED $X $Y"
} else {
    $pt = New-Object M+POINT
    $pt.X = $X; $pt.Y = $Y
    [void][M]::ClientToScreen($h, [ref]$pt)
    [void][M]::SetCursorPos($pt.X, $pt.Y)
    Start-Sleep -Milliseconds 120
    [void][M]::mouse_event(0x0002, 0, 0, 0, [IntPtr]0)           # LEFTDOWN
    Start-Sleep -Milliseconds 80
    [void][M]::mouse_event(0x0004, 0, 0, 0, [IntPtr]0)           # LEFTUP
    Write-Output "REALCLICK $($pt.X) $($pt.Y)"
}
