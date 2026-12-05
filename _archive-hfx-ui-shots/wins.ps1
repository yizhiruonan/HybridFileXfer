Add-Type @"
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class E {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  public static List<string> List(uint target) {
    var res = new List<string>();
    EnumWindows((h, l) => {
      uint pid; GetWindowThreadProcessId(h, out pid);
      if (pid == target) {
        var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256);
        res.Add(string.Format("{0}|{1}|{2}", h.ToString(), IsWindowVisible(h) ? "vis" : "hid", sb.ToString()));
      }
      return true;
    }, IntPtr.Zero);
    return res;
  }
}
"@
$p = Get-Process -Name HybridFileXfer-Receiver -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $p) { Write-Output "NOPROC"; exit }
[E]::List([uint32]$p.Id) | ForEach-Object { $_ }
