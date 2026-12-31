# Builds the program and all tests in one go, then runs the tests of the program, after that all others at the same time, and then
# renders windows. Some tests play films of three seconds, and one that has to share the processors may come too late for them.
# Usage: scripts\check.ps1 [-Tests app|engine|all|none] [-Filter name] [-Skip name] [-Films] [groups of pictures, e.g. comic:dark job:light]
#        [-Design default,classic] [-Lang ko,en] [-Font pretendard,malgun] [-Scale 1,1.25,1.5,1.75,2]
# "all" stands for every group there is. The pictures go to target\shots. With any of the last four, there is one for each combination, in
# target\shots\<design>\<lang>\<theme>\<font>\<dpi>, and scripts\diff.ps1 compares them with others.
# Fails right away if the engine asks Windows for something anywhere else than in its module `platform`, see boundary.ps1.
# The exit code is 0 only if everything that was asked for has been done and went well.
[CmdletBinding(PositionalBinding = $false)]
param(
    [ValidateSet('app', 'engine', 'all', 'none')][string]$Tests = 'app',
    [string]$Filter = '',
    # A single test that is left out, see CONTRIBUTING.md for the one that needs an ordinary terminal.
    [string]$Skip = '',
    # Fails right away if the tests that play films could not do so here. Otherwise they pass without having done anything.
    [switch]$Films,
    # The program itself says which ones there are.
    [string[]]$Design,
    [string[]]$Lang,
    [string[]]$Font,
    [string[]]$Scale,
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

$ran = 0
$failed = 0
# Says how each of them went, one after the other, and counts.
function Receive-All($jobs) {
    foreach ($job in $jobs) {
        $result = $null
        # The last thing that a job hands over says how it went. One that broke off does not get that far.
        Receive-Job $job -Wait -ErrorAction SilentlyContinue -ErrorVariable broken | ForEach-Object { if ($_ -is [hashtable]) { $result = $_ } else { $_ } }
        $broken | ForEach-Object { "$_" }
        if ($result) { $script:ran += $result.Ran }
        if ($job.State -ne 'Completed' -or -not $result -or -not $result.Good) { "FAILED: $($job.Title)"; $script:failed++ }
        Remove-Job $job -Force
    }
}

# These look at single pictures of films, or switch audio tracks while a film is playing. With dozens of other films and encoders at the
# same time, the graphics card or clock now and then falls behind. Nobody watches that many, so these run one after the other.
$alone = 'playback::tests::every_little_step_leads_to_the_next_picture', 'playback::tests::little_steps_are_possible_with_ffmpeg_as_well',
    'playback::tests::pictures_are_shown_when_ffmpeg_shows_them', 'playback::tests::pictures_stay_where_they_are_when_ffmpeg_helps',
    'playback::tests::pictures_that_stay_for_different_times_come_one_by_one', 'playback::tests::another_track_is_heard_at_the_same_place',
    'playback::tests::nobody_is_sent_to_what_has_gone_away', 'player::tests::a_part_begins_with_the_picture_that_was_chosen',
    'player::tests::sound_before_or_after_pictures_can_still_be_marked'
$single = @($alone | Where-Object { (-not $Filter -or $_.Contains($Filter)) -and (-not $Skip -or -not $_.Contains($Skip)) })
$own, $others = $programs.Where({ (Split-Path $_ -Leaf) -like 'DobongZip*' }, 'Split')
$usual = @(if ($Filter) { $Filter }; if ($Skip) { '--skip', $Skip })
$rounds = @(
    @{ Programs = $own; Arguments = $usual + @($alone | ForEach-Object { '--skip', $_ }) }
    if ($single) { @{ Programs = $own; Arguments = @('--exact', '--test-threads=1') + $single; Expected = $single.Count } }
    @{ Programs = $others; Arguments = $usual }
)
foreach ($round in $rounds) {
    $before = $ran
    Receive-All @($round.Programs | Where-Object { $_ } | ForEach-Object {
        Start-ThreadJob -ThrottleLimit 12 -ArgumentList $_, $round.Arguments {
            param($program, $arguments)
            $clock = [Diagnostics.Stopwatch]::StartNew()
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
    # One that has another name by now would be left out of both rounds.
    if ($round.Programs -and $round.Expected -and $ran - $before -ne $round.Expected) { "FAILED: $($ran - $before) of $($round.Expected) tests that run alone were found."; $failed++ }
}

# With pwsh -File, everything between two spaces is a single word.
$Design, $Lang, $Font, $Scale, $Groups = foreach ($words in $Design, $Lang, $Font, $Scale, $Groups) { , @($words -split ',' | Where-Object { $_ }) }
if ($Groups -contains 'all') {
    # The last ones look the same in both themes.
    $Groups = @('home', 'shelf', 'dialog', 'job', 'icons', 'options-beginner', 'options-expert', 'book', 'paper' | ForEach-Object { "${_}:light", "${_}:dark" }) +
        @('viewer', 'comic', 'options-viewer', 'player', 'facts' | ForEach-Object { "${_}:dark" })
}
if ($Groups) {
    $out = "$PWD\target\shots"
    $exe = "$PWD\target\debug\DobongZip.exe"
    # What can be seen in the pictures. Two that need it at the same time must not both make it.
    & $exe --shots $out none
    if ($LASTEXITCODE -ne 0) { "FAILED: the samples for the pictures, exit $LASTEXITCODE"; $failed++ }
    [object[]]$looks = , @()
    if ($Design -or $Lang -or $Font -or $Scale) {
        $looks = @(foreach ($d in $Design ? $Design : 'default') { foreach ($l in $Lang ? $Lang : 'ko') { foreach ($f in $Font ? $Font : 'pretendard') { foreach ($s in $Scale ? $Scale : '1.5') {
            , @('--tree', '--design', $d, '--lang', $l, '--font', $f, '--scale', $s)
        } } } })
    }
    # Each of them has several threads of its own.
    $most = [Math]::Clamp([Environment]::ProcessorCount / 2, 1, 12)
    Receive-All @(foreach ($look in $looks) { foreach ($group in $Groups) {
        $words = @($group -split ':') + $look
        Start-ThreadJob -ThrottleLimit $most -ArgumentList $exe, $out, $words {
            param($exe, $out, $words)
            $clock = [Diagnostics.Stopwatch]::StartNew()
            $text = & $exe --shots $out @words 2>&1
            $code = $LASTEXITCODE
            "{0}: exit {1}, {2:n1} s" -f ($words -join ' '), $code, $clock.Elapsed.TotalSeconds
            $text | Select-Object -First 8
            @{ Good = $code -eq 0; Ran = 0 }
        } | Add-Member Title "pictures of $words" -PassThru
    } })
}

# With a filter, most programs have nothing to do, but one of them should.
if ($Tests -ne 'none' -and $ran -eq 0) { 'FAILED: no test was run.'; $failed++ }
"all done after {0:n1} s, {1} tests, {2} failed" -f $clock.Elapsed.TotalSeconds, $ran, $failed
exit ($failed ? 1 : 0)
