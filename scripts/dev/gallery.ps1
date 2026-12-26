# Looks through pictures one after the other in the real window, after typing a password if there is one.
# scripts\dev\hidden.ps1 -File scripts\dev\gallery.ps1 -With name, file, view|open, password, steps, number of pictures
# Steps are keys (key39) and pauses in ms, separated by commas, and happen before every picture but the first.
param([string]$Case, [string]$File, [string]$Verb = 'view', [string]$Password = '', [string]$Do = 'key39,900', [int]$Count = 6)
. "$PSScriptRoot\window.ps1"
. "$PSScriptRoot\sheet.ps1"
$p = Start-Dobong @($Verb, $File)
if (-not $p.Window) { "${Case}: no window"; return }
$w = $p.Window; $shots = @()
function Save-Step([string]$Name) { $f = "$PWD\target\real\gallery-$Case-$Name.png"; Save-Window $w $f; $script:shots += $f; "  $Name $([Win]::Title($w))" }
Start-Sleep -Milliseconds 1300
"${Case}: window after $($p.Ms) ms"
if ($Password) {
    Save-Step 'asked'
    # A wrong one first.
    foreach ($word in 'wrong', $Password) {
        foreach ($c in $word.ToCharArray()) { [void][Win]::PostMessageW($w, 0x102, [IntPtr][int]$c, [IntPtr]1) }
        Start-Sleep -Milliseconds 200; [Win]::Key($w, 13); Start-Sleep -Milliseconds 1500
        Save-Step $(if ($word -eq 'wrong') { 'wrong' } else { 'right' })
        if ($word -eq 'wrong') { foreach ($c in $word.ToCharArray()) { [void][Win]::PostMessageW($w, 0x102, [IntPtr]8, [IntPtr]1) } }
    }
}
for ($i = 1; $i -le $Count -and -not $p.Process.HasExited; $i++) {
    if ($i -gt 1) { foreach ($step in $Do -split ',') { if ($step -like 'key*') { [Win]::Key($w, [int]$step.Substring(3)) } else { Start-Sleep -Milliseconds ([int]$step) } } }
    Save-Step "$i"
}
if ($p.Process.HasExited) { "WRONG: ended by itself, exit $($p.Process.ExitCode)" } else { Stop-Dobong $p }
New-Sheet $shots "$PWD\target\real\gallery-$Case.png" 3 640
