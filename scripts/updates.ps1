# Looks whether there are newer versions of what others have made and this program uses: 7-Zip, ffmpeg, Pretendard and all crates.
# It only looks and never changes anything. publish.ps1 asks it before every release.
# The exit code is 0 if everything is up to date, 1 if something is newer, and 2 if that could not be found out for something.
# Crates that Cargo.toml names count with any newer version. The others only with one that `cargo update` would take, because
# the crates that need them decide about the rest.
# Every DLL and everything else that comes with the program has to be in $shipped, or it stops: nothing is left out unnoticed.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = (Resolve-Path "$PSScriptRoot\..").Path

function Get-Written([string]$File, [string]$Pattern) {
    $found = [regex]::Matches([IO.File]::ReadAllText("$root\$File"), $Pattern)
    if ($found.Count -ne 1) { throw "The version in $File looks different than it did." }
    $found[0].Groups[1].Value
}
$parts = @(
    @{ Name = '7-Zip'; Kind = 'github'; Address = 'https://github.com/ip7z/7zip/releases/latest'
        Here = Get-Written 'crates\engine\src\sevenzip.rs' '(?m)^pub const DLL_VERSION: &str = "([\d.]+)";'
        How = 'replace crates\engine\assets\7z.dll (x64), then DLL_VERSION in sevenzip.rs, README.md and Notes*.txt' }
    @{ Name = 'ffmpeg'; Kind = 'text'; Address = 'https://www.gyan.dev/ffmpeg/builds/release-version'
        Here = Get-Written 'crates\app\src\update.rs' '(?m)^const FFMPEG: \(&str, usize, &str\) = \("([\d.]+)"'
        How = 'scripts\ffmpeg.ps1 {0}' }
    @{ Name = 'Pretendard'; Kind = 'github'; Address = 'https://github.com/orioncactus/pretendard/releases/latest'
        Here = Get-Written 'crates\app\src\update.rs' '(?m)^const FONT: \(&str, usize, &str\) = \("([\d.]+)"'
        How = 'FONT_PATH and FONT in crates\app\src\update.rs' }
)
# What the DLL says about itself counts as well, in case only one of the two was changed.
$dll = (Get-Item "$root\crates\engine\assets\7z.dll").VersionInfo.FileVersion
if ($dll -ne $parts[0].Here) { throw "7z.dll is version $dll, but sevenzip.rs says $($parts[0].Here)." }

# What others get from here, by the name of the file, and whose work is in it.
$shipped = [ordered]@{ '7z.dll' = '7-Zip'; 'dz-codec.dll' = 'zlib-rs'; 'PretendardVariable.woff2' = 'Pretendard' }
function Get-Files([string]$Pattern) {
    # New ones count before they are committed, but not what git ignores.
    $files = @(git -C $root ls-files --cached --others --exclude-standard -- $Pattern)
    if ($LASTEXITCODE) { throw "git ls-files failed ($LASTEXITCODE)." }
    $files
}
# Read like PowerShell does it, so that nothing depends on how somebody writes it down.
$release = [Management.Automation.Language.Parser]::ParseFile("$root\scripts\release.ps1", [ref]$null, [ref]$null)
$table = @($release.FindAll({ param($part) $part -is [Management.Automation.Language.AssignmentStatementAst] -and $part.Left.Extent.Text -eq '$components' }, $true))
if ($table.Count -ne 1) { throw 'The components in release.ps1 look different than they did.' }
$packed = @($table[0].Right.Expression.KeyValuePairs | ForEach-Object { $_.Item1.SafeGetValue() })
if (-not $packed) { throw 'The components in release.ps1 look different than they did.' }
$strange = @(@(Get-Files '*.dll' | Split-Path -Leaf) + $packed | Where-Object { $_ -notin $shipped.Keys } | Sort-Object -Unique)
if ($strange) { throw "Nobody looks for new versions of $($strange -join ', '). Add it to `$shipped in updates.ps1, and where it comes from to `$parts." }

# A library that is built on its own, like the codec, has a lock file of its own.
foreach ($folder in Get-Files '*Cargo.lock' | ForEach-Object { ($_ -replace 'Cargo\.lock$').Replace('/', '\') }) {
    $about = cargo metadata --format-version 1 --no-deps --offline --manifest-path "$root\${folder}Cargo.toml"
    if ($LASTEXITCODE) { throw "cargo metadata failed for ${folder}Cargo.toml ($LASTEXITCODE)." }
    $named = @(($about | ConvertFrom-Json).packages.dependencies | Where-Object source | ForEach-Object name)
    $lock = [IO.File]::ReadAllText("$root\${folder}Cargo.lock")
    $elsewhere = [regex]::Matches($lock, '(?m)^source = "(?!registry\+https://github\.com/rust-lang/crates\.io-index")([^"]+)"')
    if ($elsewhere.Count) { throw "Nobody looks for new versions of what ${folder}Cargo.lock takes from $($elsewhere[0].Groups[1].Value)." }
    $locked = [regex]::Matches($lock, '(?m)^name = "([^"]+)"\r?\nversion = "([^"]+)"\r?\nsource = "registry\+')
    if (-not $locked.Count) { throw "${folder}Cargo.lock looks different than it did." }
    foreach ($crate in $locked) {
        $name = $crate.Groups[1].Value
        $low = $name.ToLowerInvariant()
        $place = switch ($low.Length) { 1 { "1/$low" } 2 { "2/$low" } 3 { "3/$($low[0])/$low" } default { "$($low.Substring(0, 2))/$($low.Substring(2, 2))/$low" } }
        $isNamed = $name -in $named
        $parts += @{ Name = $name; Kind = 'crate'; Here = $crate.Groups[2].Value; Named = $isNamed; Address = "https://index.crates.io/$place"
            How = $isNamed ? "${folder}Cargo.toml or the one of the crate that uses it, then cargo update" : "cargo update --manifest-path ${folder}Cargo.toml -p $name" }
    }
}

foreach ($file in $shipped.Keys) { if ($shipped[$file] -notin $parts.Name) { throw "$file is made of $($shipped[$file]), but nobody looks for new versions of that." } }

$results = $parts | ForEach-Object -ThrottleLimit 12 -Parallel {
    $part = $_
    $ProgressPreference = 'SilentlyContinue'
    # Versions that Cargo takes for each other have the same first number that is not 0.
    function Get-Family([version]$Version) {
        if ($Version.Major) { "$($Version.Major)" } elseif ($Version.Minor) { "0.$($Version.Minor)" } else { "$Version" }
    }
    $result = @{ Name = $part.Name; Here = $part.Here; There = $null; Note = ''; How = $part.How; Problem = '' }
    try {
        $answer = Invoke-WebRequest $part.Address -TimeoutSec 15 -MaximumRetryCount 1 -RetryIntervalSec 1 -ErrorAction Stop
        $text = $answer.Content -is [byte[]] ? [Text.Encoding]::UTF8.GetString($answer.Content) : $answer.Content
        $here = [version]($part.Here -replace '\+.*')
        if ($part.Kind -eq 'crate') {
            $all = $text.Trim() -split "`n" | ConvertFrom-Json
            if (($all | Where-Object vers -EQ $part.Here).yanked) { $result.Note = 'the one here was withdrawn' }
            $there = $all | Where-Object { -not $_.yanked -and $_.vers -notmatch '-' } | ForEach-Object { [version]($_.vers -replace '\+.*') } |
                Where-Object { $part.Named -or (Get-Family $_) -eq (Get-Family $here) } | Sort-Object | Select-Object -Last 1
            # Nothing is left if all of them were withdrawn.
            $result.There = "$($there ?? $here)"
        } else {
            # The address of the latest release leads to the one with its version.
            $said = $part.Kind -eq 'github' ? $answer.BaseResponse.RequestMessage.RequestUri.Segments[-1] : $text.Trim()
            if ($said -notmatch '^v?(\d+(\.\d+)+)$') { throw "'$($said.Substring(0, [Math]::Min(40, $said.Length)))' is not a version." }
            $result.There = $Matches[1]
        }
        $result.Newer = [version]$result.There -gt $here
    } catch { $result.Problem = $_.Exception.Message }
    $result
}

$newer = @($results | Where-Object { $_.Newer -or $_.Note } | Sort-Object { $_.Name })
$unknown = @($results | Where-Object { $_.Problem } | Sort-Object { $_.Name })
foreach ($file in $shipped.Keys) {
    $one = $results | Where-Object Name -EQ $shipped[$file] | Select-Object -First 1
    "{0}: {1} {2}, {3}" -f $file, $one.Name, $one.Here, ($one.Problem ? 'unknown' : $one.Newer -or $one.Note ? 'see below' : 'up to date')
}
foreach ($one in $newer) {
    "NEWER: {0} {1} -> {2}{3}" -f $one.Name, $one.Here, $one.There, ($one.Note ? " ($($one.Note))" : '')
    "       $($one.How -f $one.There)"
}
foreach ($one in $unknown) { "UNKNOWN: $($one.Name) $($one.Here): $($one.Problem)" }
"$(@($results).Count) looked at, $($newer.Count) newer, $($unknown.Count) unknown"
exit ($unknown ? 2 : $newer ? 1 : 0)
