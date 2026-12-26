param([string]$Case, [string]$File, [string]$Do)
. "$PSScriptRoot\window.ps1"
$p = Start-Dobong @('view', $File) "$PWD\target\debug\DobongZip.exe"
Start-Sleep -Milliseconds 900; $w = $p.Window
Save-Window $w "$PWD\target\real\zoom-$Case-1.png"
$c = [Diagnostics.Stopwatch]::StartNew()
foreach ($step in $Do -split ',') {
    if ($step -eq 'double') { [Win]::Click($w, 700, 500, $true) } elseif ($step -like 'key*') { [Win]::Key($w, [int]$step.Substring(3)) } else { Start-Sleep -Milliseconds ([int]$step) }
}
Save-Window $w "$PWD\target\real\zoom-$Case-2.png"
$q = Get-Process -Id $p.Process.Id
"{0}: cpu {1:n1} s, memory {2:n0} MB, peak {3:n0} MB, {4}" -f $Case, $q.TotalProcessorTime.TotalSeconds, ($q.WorkingSet64 / 1MB), ($q.PeakWorkingSet64 / 1MB), $(Stop-Dobong $p)