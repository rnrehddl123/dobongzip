# Helpers for trying the real window. Only looks at windows of the program itself; input goes to them as messages, so
# the mouse and keyboard of the user are left alone.
Add-Type -TypeDefinition @"
using System; using System.Collections.Generic; using System.Runtime.InteropServices; using System.Text;
public static class Win {
  public struct RECT { public int L, T, R, B; }
  delegate bool Each(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(Each e, IntPtr l);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int hh, uint f);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  public static IntPtr[] Of(int pid) { var l = new List<IntPtr>(); EnumWindows((h, _) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) { var s = new StringBuilder(100); GetClassNameW(h, s, 100); if (s.ToString() == "DobongZipWindow") l.Add(h); } return true; }, IntPtr.Zero); return l.ToArray(); }
  // Dialogs that belong to Windows, like the one for choosing a file.
  public static IntPtr[] Dialogs(int pid) { var l = new List<IntPtr>(); EnumWindows((h, _) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) { var s = new StringBuilder(100); GetClassNameW(h, s, 100); if (s.ToString() == "#32770") l.Add(h); } return true; }, IntPtr.Zero); return l.ToArray(); }
  public static string Title(IntPtr h) { var s = new StringBuilder(300); GetWindowTextW(h, s, 300); return s.ToString(); }
  static IntPtr At(int x, int y) { return (IntPtr)((y << 16) | (x & 0xffff)); }
  public static void Click(IntPtr h, int x, int y, bool twice) { PostMessageW(h, 0x200, IntPtr.Zero, At(x, y)); PostMessageW(h, 0x201, (IntPtr)1, At(x, y)); PostMessageW(h, 0x202, IntPtr.Zero, At(x, y)); if (twice) { PostMessageW(h, 0x203, (IntPtr)1, At(x, y)); PostMessageW(h, 0x202, IntPtr.Zero, At(x, y)); } }
  public static void Key(IntPtr h, int code) { PostMessageW(h, 0x100, (IntPtr)code, (IntPtr)1); PostMessageW(h, 0x101, (IntPtr)code, (IntPtr)unchecked((int)0xC0000001)); }
}
"@
Add-Type -AssemblyName System.Drawing
[void][Win]::SetProcessDpiAwarenessContext([IntPtr]-4)
# Saves a picture of one window, whatever lies in front of it.
function Save-Window([IntPtr]$Window, [string]$File) {
    $r = [Win+RECT]::new(); [void][Win]::GetWindowRect($Window, [ref]$r)
    $b = [Drawing.Bitmap]::new($r.R - $r.L, $r.B - $r.T, [Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [Drawing.Graphics]::FromImage($b); $dc = $g.GetHdc(); [void][Win]::PrintWindow($Window, $dc, 2); $g.ReleaseHdc($dc); $g.Dispose()
    $b.Save($File); $b.Dispose()
}
# Starts the program and returns process, window and the time until the window was there.
function Start-Dobong([string[]]$Arguments, [string]$Exe = "$PWD\target\debug\DobongZip.exe") {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $info = [Diagnostics.ProcessStartInfo]::new($Exe); $info.UseShellExecute = $false; $Arguments | Where-Object { $_ } | ForEach-Object { $info.ArgumentList.Add($_) }
    $process = [Diagnostics.Process]::Start($info)
    while ($clock.ElapsedMilliseconds -lt 8000 -and -not $process.HasExited) { $w = [Win]::Of($process.Id); if ($w.Count) { break }; [Threading.Thread]::Sleep(2) }
    [pscustomobject]@{ Process = $process; Window = $(if ($w.Count) { $w[0] } else { [IntPtr]::Zero }); Ms = $clock.ElapsedMilliseconds }
}
function Stop-Dobong($p) {
    foreach ($w in [Win]::Of($p.Process.Id)) { [void][Win]::PostMessageW($w, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) }
    if (-not $p.Process.WaitForExit(4000)) { 'did not close, killed'; $p.Process.Kill() } else { "closed, exit $($p.Process.ExitCode)" }
}