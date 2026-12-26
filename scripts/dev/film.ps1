# Plays a film in the real window and takes pictures of it, which end up in target\real. It does what it is told, step by step:
# .\scripts\dev\hidden.ps1 -File scripts\dev\film.ps1 -With 'name', 'C:\a.mp4', '900; shot; key 32; mouse 700 900 600; shot'
# A debug build has settings of its own. The volume in them (VideoVolume) should be 0, or everybody hears it.
param([string]$Case, [string]$File, [string]$Do, [string]$First = 'open', [string]$Exe = "$PWD\target\debug\DobongZip.exe", [string]$Hide = '')
. "$PSScriptRoot\window.ps1"
$out = "$PWD\target\real"; New-Item -ItemType Directory -Force $out | Out-Null
# As if there was no ffmpeg on this computer. The program may bring one of its own, but not to where the user has it.
$own = Join-Path ([IO.Path]::GetTempPath()) "dz-local-$PID"
if ($Hide -eq 'ffmpeg') { $env:PATH = "$env:SystemRoot\System32;$env:SystemRoot"; $env:USERPROFILE = $env:ProgramData = $env:ProgramFiles = $env:SCOOP = $env:SCOOP_GLOBAL = 'C:\nowhere'; $env:LOCALAPPDATA = $own }
# Says what the program has brought there. Nothing of it stays.
function Remove-Own { if (Test-Path $own) { Get-ChildItem $own -Recurse -File | ForEach-Object { '{0}, {1:n1} MB' -f $_.FullName.Substring($own.Length + 1), ($_.Length / 1MB) }; Remove-Item -Recurse -Force $own } }
$p = $null
try {
    $p = Start-Dobong @($First, $File) $Exe
    $w = $p.Window; $shots = 0; $clock = [Diagnostics.Stopwatch]::StartNew()
    if ($w -eq [IntPtr]::Zero) { "$Case : no window"; return }
    function Send([int]$Message, [int]$X, [int]$Y, [int]$Word = 0) { [void][Win]::PostMessageW($w, $Message, [IntPtr]$Word, [IntPtr](($Y -shl 16) -bor ($X -band 0xFFFF))) }
    foreach ($step in ($Do -split ';').Trim() | Where-Object { $_ }) {
        $verb, [int[]]$n = $step -split '\s+'
        switch -Regex ($verb) {
            '^\d+$' { Start-Sleep -Milliseconds ([int]$verb) }
            '^key$' { $n | ForEach-Object { [Win]::Key($w, $_); Start-Sleep -Milliseconds 60 } }
            # The real mouse is somewhere else, so this one has to come back all the time: mouse x y milliseconds
            '^mouse$' { $until = $clock.ElapsedMilliseconds + $n[2]; do { Send 0x200 ($n[0] + ($clock.ElapsedMilliseconds % 2)) $n[1]; Start-Sleep -Milliseconds 12 } while ($clock.ElapsedMilliseconds -lt $until) }
            '^click$' { [Win]::Click($w, $n[0], $n[1], $false) }
            '^double$' { [Win]::Click($w, $n[0], $n[1], $true) }
            '^right$' { Send 0x200 $n[0] $n[1]; Send 0x204 $n[0] $n[1] 2; Send 0x205 $n[0] $n[1] }
            '^down$' { Send 0x200 $n[0] $n[1]; Send 0x201 $n[0] $n[1] 1 }
            '^pull$' { Send 0x200 $n[0] $n[1] 1 }
            '^up$' { Send 0x202 $n[0] $n[1] }
            '^size$' { [void][Win]::SetWindowPos($w, [IntPtr]::Zero, 100, 100, $n[0], $n[1], 0x14) }
            '^shot$' { $shots++; Save-Window $w "$out\film-$Case-$shots.png" }
            # From now on it is about another window of the same program.
            '^other$' { $w = @([Win]::Of($p.Process.Id) | Where-Object { $_ -ne $w })[0] }
            # A dialog of Windows: takes a picture of it and closes it.
            '^dialog$' { $shots++; $d = @([Win]::Dialogs($p.Process.Id))[0]; if ($d) { Save-Window $d "$out\film-$Case-$shots.png"; [void][Win]::PostMessageW($d, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) } else { 'no dialog' } }
            default { "what is $step ?" }
        }
    }
    $r = [Win+RECT]::new(); [void][Win]::GetWindowRect($w, [ref]$r)
    $q = Get-Process -Id $p.Process.Id -ErrorAction Ignore
    if (-not $q) { "$Case : has ended by itself, exit $($p.Process.ExitCode)"; return }
    $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($q.Id)" | ForEach-Object Name)
    "{0}: ""{1}"" {2}x{3}, dpi {4}, window after {5} ms, cpu {6:n1} of {7:n1} s, memory {8:n0} MB, children: {9}; {10}" -f $Case, [Win]::Title($w), ($r.R - $r.L), ($r.B - $r.T), [Win]::GetDpiForWindow($w), $p.Ms, $q.TotalProcessorTime.TotalSeconds, $clock.Elapsed.TotalSeconds, ($q.WorkingSet64 / 1MB), ($children -join ' '), $(Stop-Dobong $p)
} finally {
    # Whatever has gone wrong: the program that was started here ends, and no other one.
    if ($p -and -not $p.Process.HasExited) { Stop-Dobong $p; [void]$p.Process.WaitForExit(2000) }
    Remove-Own
}
