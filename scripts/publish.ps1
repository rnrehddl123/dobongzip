# Builds a new version, signs it and releases it on GitHub, from where installed programs fetch it.
# First raise the version in Cargo.toml, commit and push. Then: scripts\publish.ps1 -Notes 'what is new', 'something else'
# Without the GitHub CLI (gh), it stops with the files in dist\release. Upload them by hand, then: scripts\publish.ps1 -Check
# The key is in %USERPROFILE%\.dobongzip\update-key.pem. Without it nobody can ever send an update again, so keep a copy.
# Programs may know a second key as well (see backup-key.ps1). If the first one is lost, -KeyPath says where that one is.
# -Skip leaves out a single test, in case something on this computer is in its way.
# -Full also releases the full package (see release.ps1), which is the case as well if dist already has one of this version.
# -Portable does the same for the portable package.
# Installed programs do not care about them: latest.txt only knows the program itself, which is the same in all of them.
# The codec is always released next to the program. Whoever has the program alone and wants the full version gets it from there.
# It stops if something from others has a newer version, or if that cannot be found out (see updates.ps1). -KeepOld goes on.
# It also stops if the codec is another one than that of the version before. -NewCodec goes on.
# -Draft uploads everything, but nobody gets it yet. publish-draft.yml releases it later, and then: scripts\publish.ps1 -Check
[CmdletBinding(DefaultParameterSetName = 'Make')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Make')][string[]]$Notes,
    [Parameter(ParameterSetName = 'Make')][string]$Skip = '',
    [Parameter(ParameterSetName = 'Make')][switch]$Full,
    [Parameter(ParameterSetName = 'Make')][switch]$Portable,
    [Parameter(ParameterSetName = 'Make')][switch]$KeepOld,
    [Parameter(ParameterSetName = 'Make')][switch]$NewCodec,
    [Parameter(ParameterSetName = 'Make')][switch]$Draft,
    [Parameter(ParameterSetName = 'Make')][string]$KeyPath = "$env:USERPROFILE\.dobongzip\update-key.pem",
    [Parameter(Mandatory, ParameterSetName = 'Check')][switch]$Check
)
$ErrorActionPreference = 'Stop'
# As seen from where this was called.
$KeyPath = $PSCmdlet.GetUnresolvedProviderPathFromPSPath($KeyPath)
Set-Location $PSScriptRoot\..
. "$PSScriptRoot\published.ps1"
. "$PSScriptRoot\signing.ps1"
$address = 'https://github.com/rnrehddl123/dobongzip/releases'
$out = "$PWD\dist\release"
function Test-Exit([string]$What) { if ($LASTEXITCODE) { throw "$What failed ($LASTEXITCODE)." } }

if ((Get-Content Cargo.toml -Raw) -notmatch '(?m)^version = "(\d+\.\d+\.\d+)"') { throw 'No version in Cargo.toml.' }
$version = $Matches[1]
$name = "DobongZip-$version.exe"
$cliName = "dz-$version.exe"
$package = "DobongZip-full-$version.zip"
$portablePackage = "DobongZip-portable-$version.zip"
# Programs look for it under this name (CODEC_FILE in update.rs).
$library = 'dz-codec.dll'

# The program in a package has to be the one that is released on its own.
function Assert-Package([string]$File, [string]$Hash) {
    $parts = 'components/PretendardVariable.woff2', 'components/dz-codec.dll', 'licenses/Pretendard-License.txt', 'licenses/Zlib-rs-License.txt'
    # With this next to it, the program keeps everything in its own folder.
    $mark = 'DobongZip.ini'
    $isPortable = (Split-Path $File -Leaf) -eq $portablePackage
    if ($isPortable) { $parts += $mark, 'components/7z.dll', 'licenses/7-Zip-License.txt', 'licenses/LGPL-2.1.txt' }
    $zip = [IO.Compression.ZipFile]::OpenRead($File)
    try {
        $programs = @($zip.Entries | Where-Object { $_.FullName -like '*.exe' })
        if ($programs.Count -ne 1 -or $programs[0].FullName -cne 'DobongZip.exe') { throw "$File has to hold DobongZip.exe and no other program." }
        $stream = $programs[0].Open()
        try { $there = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($stream)) } finally { $stream.Dispose() }
        if ($there -ne $Hash) { throw "The program in $File is not $name." }
        foreach ($part in $parts) {
            if ($zip.Entries.FullName -cnotcontains $part) { throw "$File has no $part." }
        }
        if (-not $isPortable -and $zip.Entries.FullName -contains $mark) { throw "$File has $mark, which only belongs in the portable package." }
    } finally { $zip.Dispose() }
}

# Whether the SHA-256 of this codec is built into the program, which loads no other one.
function Test-Codec([string]$Program, [string]$Codec) {
    $text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes($Program))
    $text.Contains((Get-FileHash -LiteralPath $Codec -Algorithm SHA256).Hash.ToLower(), 'Ordinal')
}

# An update brings nothing but the program. If that wants another codec than the one before, it loads it for everybody with the
# full version, and until then 7z.dll does the work. Nobody should have to wait for that only because Rust has a new version.
function Assert-SameCodec([string]$Before, [string]$Codec) {
    $old = [IO.Path]::GetTempFileName()
    try {
        Invoke-WebRequest "$address/download/v$Before/DobongZip-$Before.exe" -OutFile $old -TimeoutSec 120
        if (-not (Test-Codec $old $Codec)) { throw "Version $Before loads another codec, so everybody with the full version would have to get the new one. Build the same one again, or release it with -NewCodec." }
    } finally { Remove-Item $old }
}

# As everyone else gets it.
function Test-Release {
    $hash = (Get-FileHash "$out\$name" -Algorithm SHA256).Hash.ToLower()
    $files = @($name, $cliName, $library)
    foreach ($zip in $package, $portablePackage | Where-Object { Test-Path "$out\$_" }) {
        Assert-Package "$out\$zip" $hash
        $files += $zip
    }
    $download = [IO.Path]::GetTempFileName()
    try {
        foreach ($file in $files) {
            Invoke-WebRequest "$address/download/v$version/$file" -OutFile $download -TimeoutSec 600
            if ((Get-FileHash $download -Algorithm SHA256).Hash -ne (Get-FileHash "$out\$file" -Algorithm SHA256).Hash) { throw "$file on GitHub is not the one from here." }
        }
    } finally { Remove-Item $download }
    # For a minute or two, GitHub still sends everybody to the version before. After three it would be something else.
    $said = ''
    foreach ($try in 1..36) {
        if ($try -gt 1) { Start-Sleep 5 }
        try {
            $there = (Invoke-WebRequest "$address/latest/download/latest.txt" -TimeoutSec 20).RawContentStream.ToArray()
            $newest = [regex]::Match([Text.Encoding]::UTF8.GetString($there), '(?m)^version ([\d.]+)\r?$').Groups[1].Value -as [version]
            if (-not $newest -or $newest -ge [version]$version) { break }
            $why = "On GitHub, $newest is still the newest version."
        } catch {
            # One failure does not mean anything, unless nothing comes after it.
            if ($try -eq 36) { throw }
            $why = "GitHub did not answer as it should: $_"
        }
        if ($why -ne $said) { "$why Waiting."; $said = $why }
    }
    Assert-Published $there ([IO.File]::ReadAllBytes("$out\latest.txt")) $version (Get-Item "$out\$name").Length $hash
    # The program writes UTF-8, which is not what every console takes it for, and what is new is in Korean.
    $before = [Console]::OutputEncoding
    try { [Console]::OutputEncoding = [Text.Encoding]::UTF8; $found = @(& "$PWD\target\debug\DobongZip.exe" --try-update 0.0.1) } finally { [Console]::OutputEncoding = $before }
    $found; Test-Exit 'Updating from an older version'
    # It asks once more, and not every server of GitHub knows the same.
    if (-not ($found -clike "found $version (*")) { throw "The program did not get $version. Try again later: scripts\publish.ps1 -Check" }
    "$version is out: $address/latest"
}
if ($Check) { Test-Release; return }

$Notes = @($Notes | ForEach-Object { $_.Trim() } | Where-Object { $_ })
if (-not $Notes -or ($Notes -match '[\r\n]')) { throw 'Every note has to be one line.' }
# Everybody can look at the source that a version was made from.
if (git status --porcelain) { throw 'There are changes that have not been committed.' }
Test-Exit 'git status'
# While something is being built, an old lock file would change, and then it is not that source any more.
foreach ($manifest in 'Cargo.toml', 'crates\codec\Cargo.toml') {
    cargo metadata --locked --format-version 1 --manifest-path $manifest | Out-Null
    Test-Exit "Checking the lock file for $manifest"
}

# Programs only know this key, and the second one if there is any. Whether it can sign is known before anything is built.
$key = Read-SigningKey $KeyPath
if ((Get-Content crates\app\src\update.rs -Raw) -cnotmatch "(?m)^const (BACKUP_)?AUTHOR: &str = `"$(Get-Author $key)`";") { throw 'This is not a key that programs know (AUTHOR and BACKUP_AUTHOR in update.rs).' }

# What has been published stays as it is.
$now = Invoke-WebRequest "$address/latest/download/latest.txt" -SkipHttpErrorCheck -TimeoutSec 20
if ($now.StatusCode -eq 200) {
    $there = ([regex]::Match([Text.Encoding]::UTF8.GetString($now.RawContentStream.ToArray()), '(?m)^version ([\d.]+)$')).Groups[1].Value
    if ([version]$version -le [version]$there) { throw "Version $there is out already. Raise the version in Cargo.toml." }
    "replacing $there by $version"
} elseif ($now.StatusCode -eq 404) {
    # The address of the newest version leads to the one with its number, or to an empty list if there is none.
    $newest = (Invoke-WebRequest "$address/latest" -TimeoutSec 20).BaseResponse.RequestMessage.RequestUri.Segments[-1]
    if ($newest -ne 'releases') { throw "$newest is out already, but without latest.txt. Upload that first." }
    "the first version on GitHub: $version"
} else { throw "GitHub says $($now.StatusCode)." }

# Before anything is built, because whatever is updated has to be tested as well.
& "$PSScriptRoot\updates.ps1"
if ($LASTEXITCODE -and -not $KeepOld) { throw 'Update what is listed above, or release it as it is with -KeepOld.' }

# One that is there already holds an older program, so it is made again.
$withFull = $Full -or (Test-Path "dist\$package")
$withPortable = $Portable -or (Test-Path "dist\$portablePackage")
# Both at the same time. The build has a process of its own, because it sets variables that the tests must not see.
# Its last line says how it went, so that whatever it has said before that arrives here in any case.
$build = Start-Job -WorkingDirectory "$PWD" -ArgumentList $withFull, $withPortable {
    param($full, $portable)
    try { .\scripts\release.ps1 -Full:$full -Portable:$portable 2>&1 | ForEach-Object { "$_" }; "exit $LASTEXITCODE" } catch { "$_"; 'exit 1' }
}
try {
    $checks = .\scripts\check.ps1 -Tests all -Skip $Skip -Films
    $failed = $LASTEXITCODE
    $checks
    if ($Skip) { "left out: $Skip" }
    if ($failed -or -not ($checks -cmatch 'test result: ok') -or ($checks -cmatch 'FAILED|exit -?[1-9]|cargo failed|^error')) { throw 'The tests did not pass.' }
    $said = @(Receive-Job $build -Wait)
    $isBuilt = $said[-1] -eq 'exit 0'
    $said | Select-Object -SkipLast 1 | Select-Object -Last ($isBuilt ? 3 : 20)
    if (-not $isBuilt) { throw "Building failed ($($said[-1]))." }
} finally { Remove-Job $build -Force }
$exe = Get-Item dist\DobongZip.exe
if ($exe.VersionInfo.FileVersion -ne $version) { throw "dist has version $($exe.VersionInfo.FileVersion)." }
if ((Get-FileHash $exe -Algorithm SHA256).Hash -ne (Get-FileHash target\release\DobongZip.exe -Algorithm SHA256).Hash) { throw 'The program in dist is not the one that was just built.' }
$leaks = @(& "$PSScriptRoot\leaks.ps1" $exe)
if ($leaks) { throw "The program contains '$($leaks -join "', '")'." }
$cli = Get-Item dist\dz.exe
$cliVer = (& $cli --version | Select-Object -First 1)
if ($cliVer -ne "dz $version") { throw "dist\dz.exe says '$cliVer', not 'dz $version'." }
if ((Get-FileHash $cli -Algorithm SHA256).Hash -ne (Get-FileHash target\release\dz.exe -Algorithm SHA256).Hash) { throw 'The CLI in dist is not the one that was just built.' }
$leaksCli = @(& "$PSScriptRoot\leaks.ps1" $cli)
if ($leaksCli) { throw "The CLI contains '$($leaksCli -join "', '")'." }
$codec = "$PWD\target\codec\release\dz_codec.dll"
if (-not (Test-Codec $exe.FullName $codec)) { throw 'The program does not load the codec that was built with it.' }
if ($there -and -not $NewCodec) { Assert-SameCodec $there $codec }

if (Test-Path $out) { Remove-Item -Recurse $out }
New-Item -ItemType Directory $out | Out-Null
Copy-Item $exe "$out\$name"
Copy-Item $cli "$out\$cliName"
Copy-Item $codec "$out\$library"
$hash = (Get-FileHash "$out\$name" -Algorithm SHA256).Hash.ToLower()
$files = @("$out\$name", "$out\$cliName", "$out\$library", "$out\latest.txt")
$packages = @(if ($withFull) { $package }; if ($withPortable) { $portablePackage })
foreach ($zip in $packages) {
    Copy-Item "dist\$zip" $out
    Assert-Package "$out\$zip" $hash
    $files += "$out\$zip"
}
# See `read` in update.rs.
$signed = [Text.Encoding]::UTF8.GetBytes("dobongzip-update 1`nversion $version`nsize $($exe.Length)`nsha256 $hash`n`n$($Notes -join "`n")`n")
$signature = [Convert]::ToHexString($key.SignData($signed, [Security.Cryptography.HashAlgorithmName]::SHA256)).ToLower()
[byte[]]$latest = [Text.Encoding]::ASCII.GetBytes("$signature`n") + $signed
[IO.File]::WriteAllBytes("$out\latest.txt", $latest)
$sums = $files | Where-Object { $_ -notlike '*.txt' } | ForEach-Object { "SHA-256 ($(Split-Path $_ -Leaf)): ``$((Get-FileHash $_ -Algorithm SHA256).Hash.ToLower())``" }
# Nobody should have to guess which of the files is meant for them. Installed programs do not show this.
$choices = @("- **Lite**: ``$name``")
if ($withFull) { $choices += "- **Full**: ``$package`` (ZIP을 더 빠르게 다루는 부품과 글꼴이 함께 들어 있습니다)" }
if ($withPortable) { $choices += "- **포터블**: ``$portablePackage`` (설치하지 않고 USB 등에 담아 쓰는 Full입니다)" }
$choices += "- **명령줄(CLI)**: ``$cliName`` (설치 없이 쓰는 콘솔 프로그램, 고속 ZIP 코덱 내장)"
$guide = @('**하나만 받으면 됩니다.**', '') + $choices + '' + "``$library``과 ``latest.txt``는 프로그램이 알아서 받는 파일이라 따로 받지 않아도 됩니다."
[IO.File]::WriteAllText("$out\notes.md", (@($Notes | ForEach-Object { "- $_" }) + '' + $guide + '' + $sums + '') -join "`n")

if (-not (Get-Command gh -ErrorAction Ignore)) {
    "Everything is in $out. Upload $(($files | Split-Path -Leaf) -join ', ') as version v${version}: $address/new?tag=v$version"
    'The text for it is in notes.md. Then run: scripts\publish.ps1 -Check'
    return
}
if ($Draft) {
    gh release create "v$version" @files --draft --repo rnrehddl123/dobongzip --target (git rev-parse HEAD) --title "v$version" --notes-file "$out\notes.md"
    Test-Exit 'Uploading the draft'
    "v$version is a draft. To release it: gh workflow run publish-draft.yml -f tag=v$version"
    return
}
# Installed programs only see it once all files are there, because gh publishes a release after uploading them.
gh release create "v$version" @files --repo rnrehddl123/dobongzip --target (git rev-parse HEAD) --title "v$version" --notes-file "$out\notes.md"
Test-Exit 'Releasing'
Test-Release
