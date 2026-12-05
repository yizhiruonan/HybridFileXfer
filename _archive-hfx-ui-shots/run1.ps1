param([string]$Dir = "C:\Users\nil\Desktop\hfx-ui\HybridFileXfer-Receiver\target\debug", [string]$Shots = "C:\Users\nil\Desktop\hfx-ui\shots")
$cfg = @"
theme_mode = 1
use_system_accent = 0
minimize_to_tray = 0
"@
Set-Content -Path (Join-Path $Dir "config.ini") -Value $cfg -Encoding UTF8
Stop-Process -Name HybridFileXfer-Receiver -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 700
Start-Process -FilePath (Join-Path $Dir "HybridFileXfer-Receiver.exe") -WorkingDirectory $Dir
Start-Sleep -Seconds 4
function Cap([string]$n) {
  powershell -File (Join-Path $Shots "cap.ps1") -Proc HybridFileXfer-Receiver -Out (Join-Path $Shots "$n.png") | Out-Null
  $r = powershell -File (Join-Path $Shots "cap.ps1") -Proc HybridFileXfer-Receiver -Out (Join-Path $Shots "$n.png")
  Write-Output "$n : $r"
}
function Click([int]$x, [int]$y) {
  powershell -File (Join-Path $Shots "click.ps1") -X $x -Y $y -Mode post | Out-Null
  Start-Sleep -Milliseconds 450
}
Cap "20-tab0-click"
Click 142 16; Cap "21-tab1-click"
Click 232 16; Cap "22-tab2-click"
Click 51 16;  Cap "23-tab0-back-click"
Click 232 16
Click 80 168; Cap "24-settings-more-click"
Click 80 168; Cap "25-settings-fold-click"
Stop-Process -Name HybridFileXfer-Receiver -Force -ErrorAction SilentlyContinue
Write-Output "done"
