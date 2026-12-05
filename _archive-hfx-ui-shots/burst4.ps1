# 连拍：Mode=tab 量下划线 x 走位；Mode=fold 量折叠内容下沿。
# 关键点：每帧重新 GetClientRect + ClientToScreen，窗口在动画中途变高也不会拍错区域。
param(
  [ValidateSet("tab","fold")][string]$Mode = "tab",
  [string]$Title = "多轨快传",
  [int]$X = -1, [int]$Y = -1,
  [int]$Count = -1, [int]$GapMs = 15,
  [string]$Dir = "",
  [int]$MinWidth = 500,
  [int]$CropTop = 0,
  [switch]$Topmost,
  [switch]$WaitStable
)
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class C5 {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
}
"@
[void][C5]::SetProcessDpiAwarenessContext([IntPtr](-4))

# 每种模式的默认点击点 / 帧数 / 输出目录（点都是以前实测过的行中心）
if ($Mode -eq "tab") {
  if ($X -lt 0) { $X = 141 }      # 第二个标签「设备」的中心
  if ($Y -lt 0) { $Y = 16 }
  if ($Count -lt 0) { $Count = 12 }
  if ($Dir -eq "") { $Dir = "C:\Users\nil\Desktop\hfx-ui\shots\frames-tab" }
} else {
  if ($X -lt 0) { $X = 80 }       # 「更多设置（端口、连接方式、开机启动）」这一行
  if ($Y -lt 0) { $Y = 168 }
  if ($Count -lt 0) { $Count = 14 }
  if ($Dir -eq "") { $Dir = "C:\Users\nil\Desktop\hfx-ui\shots\frames-fold" }
}
$h = [C5]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOWINDOW $Title"; exit 3 }
if ($Topmost) {
  # HWND_TOPMOST(-1) + SWP_NOMOVE|SWP_NOSIZE|SWP_NOACTIVATE = 只改 Z 序，不动位置和大小
  [void][C5]::SetWindowPos($h, [IntPtr](-1), 0, 0, 0, 0, 0x0002 -bor 0x0001 -bor 0x0010)
}

if ($WaitStable) {
  # 应用启动后窗口尺寸是逐步落到最终值的（设备列表/页高变化）。
  # 等到「连续 3 次读到的客户区尺寸一致且宽 >= MinWidth」再开拍，
  # 否则 f00 会拍到一张还没定型的窗口（上次就是 286 宽）。
  $last = ""; $same = 0; $t0 = [System.Diagnostics.Stopwatch]::StartNew()
  while ($t0.ElapsedMilliseconds -lt 15000) {
    $cr0 = New-Object C5+RECT; [void][C5]::GetClientRect($h, [ref]$cr0)
    $w0 = $cr0.Right - $cr0.Left; $h0 = $cr0.Bottom - $cr0.Top
    if ($CropTop -gt 0) { $key = "$w0" } else { $key = "$w0 x $h0" }
    if ($key -eq $last -and $w0 -ge $MinWidth) { $same++ } else { $same = 0; $last = $key }
    if ($same -ge 3) { Write-Output "STABLE $key after $($t0.ElapsedMilliseconds)ms"; break }
    Start-Sleep -Milliseconds 100
  }
  if ($same -lt 3) { Write-Output "UNSTABLE last=$last" }
}

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
Remove-Item -Path "$Dir\timing.csv" -ErrorAction SilentlyContinue

function Snap([IntPtr]$hw, [string]$path) {
  $cr = New-Object C5+RECT; [void][C5]::GetClientRect($hw, [ref]$cr)
  $pt = New-Object C5+POINT; [void][C5]::ClientToScreen($hw, [ref]$pt)
  $w = $cr.Right - $cr.Left; $hh = $cr.Bottom - $cr.Top
  if ($w -le 0 -or $hh -le 0) { return "0x0" }
  $capH = $hh
  if ($CropTop -gt 0 -and $CropTop -lt $hh) { $capH = $CropTop }
  $bmp = New-Object System.Drawing.Bitmap($w, $capH)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($pt.X, $pt.Y, 0, 0, (New-Object System.Drawing.Size($w, $capH)))
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose()
  return "$w x $hh"
}

$sw = [System.Diagnostics.Stopwatch]::StartNew()
Write-Output ("MODE=" + $Mode + " CLICK=" + $X + "," + $Y + " DIR=" + $Dir)
Write-Output ("f00 t=0 CLIENT " + (Snap $h "$Dir\f00.png"))

# 合成点击：WM_MOUSEMOVE → WM_LBUTTONDOWN → WM_LBUTTONUP（坐标是客户区）
$lp = [IntPtr](($Y -shl 16) -bor $X)
[void][C5]::PostMessage($h, 0x0200, [IntPtr]0, $lp)
[void][C5]::PostMessage($h, 0x0201, [IntPtr]1, $lp)
[void][C5]::PostMessage($h, 0x0202, [IntPtr]0, $lp)
$tClick = $sw.ElapsedMilliseconds

for ($i = 1; $i -le $Count; $i++) {
  if ($GapMs -gt 0) { Start-Sleep -Milliseconds $GapMs }
  $sz = Snap $h ("$Dir\f{0:d2}.png" -f $i)
  Write-Output (("f{0:d2} t={1}ms CLIENT {2}" -f $i, $sw.ElapsedMilliseconds, $sz))
  Add-Content -Path "$Dir\timing.csv" -Value ("f{0:d2},{1}" -f $i, $sw.ElapsedMilliseconds)
}
Add-Content -Path "$Dir\timing.csv" -Value ("click," + $tClick)
Write-Output ("clickAt=" + $tClick + "ms")
Write-Output ("DIR=" + $Dir)