# Runs a script on a desktop of its own that is never shown, so that windows neither appear nor take the focus.
param([Parameter(Mandatory)][string]$File, [string[]]$With = @(), [int]$Seconds = 50)
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices; using System.Text;
public static class Hidden {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] struct SI { public int cb; public string r, desktop, title; public int x, y, xs, ys, xc, yc, fill, flags; public short show, r2; public IntPtr r3, i, o, e; }
  [StructLayout(LayoutKind.Sequential)] struct PI { public IntPtr p, t; public int pid, tid; }
  [StructLayout(LayoutKind.Sequential)] struct JOBLIMIT { public long a, b; public uint flags; public UIntPtr c, d; public uint e; public UIntPtr f; public uint g, h; public ulong i1, i2, i3, i4, i5, i6; public UIntPtr m1, m2, m3, m4; }
  [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern IntPtr CreateDesktopW(string n, IntPtr a, IntPtr b, int f, uint access, IntPtr s);
  [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr d);
  [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool CreateProcessW(string a, StringBuilder c, IntPtr p, IntPtr t, bool inherit, uint flags, IntPtr env, string dir, ref SI si, out PI pi);
  [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr h, uint ms);
  [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr h, out uint c);
  [DllImport("kernel32.dll")] static extern uint ResumeThread(IntPtr h);
  [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] static extern IntPtr CreateJobObjectW(IntPtr a, string n);
  [DllImport("kernel32.dll")] static extern bool SetInformationJobObject(IntPtr j, int c, ref JOBLIMIT l, int size);
  [DllImport("kernel32.dll", SetLastError=true)] static extern bool AssignProcessToJobObject(IntPtr j, IntPtr p);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
  // Everything that was started ends together with the job, also when the time is over.
  public static string Run(string command, string dir, int seconds) {
    var desktop = CreateDesktopW("dz-hidden" + System.Diagnostics.Process.GetCurrentProcess().Id, IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
    if (desktop == IntPtr.Zero) return "no desktop: " + Marshal.GetLastWin32Error();
    var job = CreateJobObjectW(IntPtr.Zero, null); var limit = new JOBLIMIT(); limit.flags = 0x2000; SetInformationJobObject(job, 9, ref limit, Marshal.SizeOf(typeof(JOBLIMIT)));
    var si = new SI(); si.cb = Marshal.SizeOf(typeof(SI)); si.desktop = "WinSta0\\dz-hidden" + System.Diagnostics.Process.GetCurrentProcess().Id; PI pi;
    if (!CreateProcessW(null, new StringBuilder(command), IntPtr.Zero, IntPtr.Zero, false, 0x08000004, IntPtr.Zero, dir, ref si, out pi)) return "not started: " + Marshal.GetLastWin32Error();
    AssignProcessToJobObject(job, pi.p); ResumeThread(pi.t);
    uint waited = WaitForSingleObject(pi.p, (uint)seconds * 1000), code; GetExitCodeProcess(pi.p, out code);
    CloseHandle(job); CloseHandle(pi.p); CloseHandle(pi.t); CloseDesktop(desktop);
    return waited == 0 ? "exit " + code : "stopped after " + seconds + " s";
  }
}
"@
$log = "$env:TEMP\dz-hidden-$PID.log"; Remove-Item $log -ErrorAction Ignore
$list = ($With | ForEach-Object { "'" + $_.Replace("'", "''") + "'" }) -join ' '
$inner = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Set-Location '$PWD'; try { & '$File' $list *>&1 | Out-File -Encoding utf8 '$log' } catch { `$_ | Out-String | Out-File -Append -Encoding utf8 '$log' }"
$code = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($inner))
$pwsh = (Get-Process -Id $PID).Path
$end = [Hidden]::Run("`"$pwsh`" -NoProfile -NonInteractive -STA -EncodedCommand $code", "$PWD", $Seconds)
Get-Content $log -ErrorAction Ignore; Remove-Item $log -ErrorAction Ignore
"(hidden desktop: $end)"