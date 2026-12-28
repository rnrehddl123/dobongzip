# Builds the program and all tests in one go, then runs the tests and renders windows at the same time.
# Usage: scripts\check.ps1 [-Tests app|engine|all|none] [-Filter name] [-Skip name] [-Films] [groups of pictures, e.g. comic:dark job:light]
# The exit code is 0 only if everything that was asked for has been done and went well.
[CmdletBinding(PositionalBinding = $false)]
param(
    [ValidateSet('app', 'engine', 'all', 'none')][string]$Tests = 'app',
    [string]$Filter = '',
    # A single test that is left out, see CONTRIBUTING.md for the one that needs an ordinary terminal.
    [string]$Skip = '',
    # Fails right away if the tests that play films could not do so here. Otherwise they pass without having done anything.
    [switch]$Films,
    [Parameter(ValueFromRemainingArguments)][string[]]$Groups
)
Set-Location $PSScriptRoot\..
# Before anything is built, because this takes no time.
$crossed = @(& "$PSScriptRoot\boundary.ps1")
if ($crossed) { $crossed | ForEach-Object { "FAILED: Windows is asked outside of platform: $_" }; exit 1 }
if ($Films) {
    $missing = @(& "$PSScriptRoot\films.ps1")
    if ($missing) { $missing | ForEach-Object { "FAILED: $_" }; exit 1 }
}
$clock = [Diagnostics.Stopwatch]::StartNew()
[string[]]$packages = if ($Tests -in 'engine', 'all') { @('--workspace') } else { @('-p', 'dobongzip') }
[string[]]$targets = if ($Tests -eq 'none') { @('--bins') } else { @('--bins', '--tests') }
$builds = @(, ($packages + $targets))
# The codec is not part of the workspace. Its folder is the one where the tests of the engine build it as well.
if ($Tests -in 'engine', 'all') { $builds += , @('--manifest-path', 'crates\codec\Cargo.toml', '--locked', '--target-dir', 'target\dz-codec', '--tests') }
$lines = @()
foreach ($build in $builds) {
    $said = cargo build @build --message-format json 2>$null | ForEach-Object { $_ | ConvertFrom-Json }
    $code = $LASTEXITCODE
    $errors = $said | Where-Object { $_.reason -eq 'compiler-message' -and $_.message.level -eq 'error' }
    if ($errors) { $errors | Select-Object -First 20 | ForEach-Object { $_.message.rendered }; exit 1 }
    if ($code) { 'cargo failed:'; cargo build @build 2>&1 | Select-Object -Last 20; exit 1 }
    $lines += $said
}
$warnings = @($lines | Where-Object { $_.reason -eq 'compiler-message' -and $_.message.level -eq 'warning' -and $_.message.spans } | ForEach-Object { $_.message.message } | Sort-Object -Unique)
"built in {0:n1} s, {1} warnings" -f $clock.Elapsed.TotalSeconds, $warnings.Count
$programs = $lines | Where-Object { $_.reason -eq 'compiler-artifact' -and $_.profile.test -and $_.executable } | ForEach-Object { $_.executable }
# Only the names of the files count: the folder of the project is called like the program.
$programs = @($programs | Where-Object { $Tests -eq 'all' -or ((Split-Path $_ -Leaf) -like 'DobongZip*') -eq ($Tests -eq 'app') })
if ($Tests -ne 'none' -and -not $programs) { 'No tests found.'; exit 1 }

$jobs = @($programs | Where-Object { $_ } | ForEach-Object {
    Start-ThreadJob -ThrottleLimit 12 -ArgumentList $_, $Filter, $Skip {
        param($program, $filter, $skip)
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $arguments = @(if ($filter) { $filter }; if ($skip) { '--skip', $skip })
        $text = & $program @arguments 2>&1
        $code = $LASTEXITCODE
        if ($code -ne 0) { $text | Select-Object -Last 60 }
        $result = $text | Select-String '^test result: \w+\. (\d+) passed; (\d+) failed' | Select-Object -Last 1
        "{0}: exit {1}, {2:n1} s. {3}" -f (Split-Path $program -Leaf), $code, $clock.Elapsed.TotalSeconds, $result
        # A program that ends without a result has not tested anything.
        $ran = if ($result) { [int]$result.Matches[0].Groups[1].Value + [int]$result.Matches[0].Groups[2].Value } else { 0 }
        @{ Good = $code -eq 0 -and $null -ne $result; Ran = $ran }
    } | Add-Member Title (Split-Path $_ -Leaf) -PassThru
})
$out = "$PWD\target\shots"
$exe = "$PWD\target\debug\DobongZip.exe"
$failed = 0
if ($Groups -and -not (Test-Path "$out\demo")) {
    & $exe --shots $out none light
    if ($LASTEXITCODE -ne 0) { "FAILED: the samples for the pictures, exit $LASTEXITCODE"; $failed++ }
}
$jobs += @($Groups | Where-Object { $_ } | ForEach-Object {
    $name, $theme = $_ -split ':'
    Start-ThreadJob -ThrottleLimit 12 -ArgumentList $exe, $out, $name, $theme {
        param($exe, $out, $name, $theme)
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $arguments = @($name; if ($theme) { $theme })
        $text = & $exe --shots $out @arguments 2>&1
        $code = $LASTEXITCODE
        "{0} {1}: exit {2}, {3:n1} s" -f $name, $theme, $code, $clock.Elapsed.TotalSeconds
        $text | Select-Object -First 8
        @{ Good = $code -eq 0; Ran = 0 }
    } | Add-Member Title "pictures of $_" -PassThru
})
$ran = 0
foreach ($job in $jobs) {
    $result = $null
    # The last thing that a job hands over says how it went. One that broke off does not get that far.
    Receive-Job $job -Wait -ErrorAction SilentlyContinue -ErrorVariable broken | ForEach-Object { if ($_ -is [hashtable]) { $result = $_ } else { $_ } }
    $broken | ForEach-Object { "$_" }
    if ($result) { $ran += $result.Ran }
    if ($job.State -ne 'Completed' -or -not $result -or -not $result.Good) { "FAILED: $($job.Title)"; $failed++ }
    Remove-Job $job -Force
}
# With a filter, most programs have nothing to do, but one of them should.
if ($Tests -ne 'none' -and $ran -eq 0) { 'FAILED: no test was run.'; $failed++ }
"all done after {0:n1} s, {1} tests, {2} failed" -f $clock.Elapsed.TotalSeconds, $ran, $failed
exit ($failed ? 1 : 0)
