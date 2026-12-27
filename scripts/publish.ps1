# Builds a new version, signs it and releases it on GitHub, from where installed programs fetch it.
# First raise the version in Cargo.toml, commit and push. Then: scripts\publish.ps1 -Notes 'what is new', 'something else'
# Without the GitHub CLI (gh), it stops with the files in dist\release. Upload them by hand, then: scripts\publish.ps1 -Check
# The key is in %USERPROFILE%\.dobongzip\update-key.pem. Without it nobody can ever send an update again, so keep a copy.
# -Skip leaves out a single test, see CONTRIBUTING.md for the one that virus scanners do not like.
# -Full also releases the full package (see release.ps1), which is the case as well if dist already has one of this version.
# Installed programs do not care about it: latest.txt only knows the program itself, which is the same in both.
[CmdletBinding(DefaultParameterSetName = 'Make')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Make')][string[]]$Notes,
    [Parameter(ParameterSetName = 'Make')][string]$Skip = '',
    [Parameter(ParameterSetName = 'Make')][switch]$Full,
    [Parameter(Mandatory, ParameterSetName = 'Check')][switch]$Check
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot\..
. "$PSScriptRoot\published.ps1"
$address = 'https://github.com/rnrehddl123/dobongzip/releases'
$out = "$PWD\dist\release"
function Test-Exit([string]$What) { if ($LASTEXITCODE) { throw "$What failed ($LASTEXITCODE)." } }

if ((Get-Content Cargo.toml -Raw) -notmatch '(?m)^version = "(\d+\.\d+\.\d+)"') { throw 'No version in Cargo.toml.' }
$version = $Matches[1]
$name = "DobongZip-$version.exe"
$package = "DobongZip-full-$version.zip"

# The program in the full package has to be the one that is released on its own.
function Assert-Package([string]$File, [string]$Hash) {
    $zip = [IO.Compression.ZipFile]::OpenRead($File)
    try {
        $programs = @($zip.Entries | Where-Object { $_.FullName -like '*.exe' })
        if ($programs.Count -ne 1 -or $programs[0].FullName -cne 'DobongZip.exe') { throw "$File has to hold DobongZip.exe and no other program." }
        $stream = $programs[0].Open()
        try { $there = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($stream)) } finally { $stream.Dispose() }
        if ($there -ne $Hash) { throw "The program in $File is not $name." }
        foreach ($part in 'components/PretendardVariable.woff2', 'components/dz-codec.dll', 'licenses/Pretendard-License.txt', 'licenses/Zlib-rs-License.txt') {
            if ($zip.Entries.FullName -cnotcontains $part) { throw "$File has no $part." }
        }
    } finally { $zip.Dispose() }
}

# As everyone else gets it.
function Test-Release {
    $hash = (Get-FileHash "$out\$name" -Algorithm SHA256).Hash.ToLower()
    $download = [IO.Path]::GetTempFileName()
    try {
        Invoke-WebRequest "$address/download/v$version/$name" -OutFile $download -TimeoutSec 120
        if ((Get-FileHash $download -Algorithm SHA256).Hash -ne $hash) { throw 'The program on GitHub is not the one from here.' }
        if (Test-Path "$out\$package") {
            Assert-Package "$out\$package" $hash
            Invoke-WebRequest "$address/download/v$version/$package" -OutFile $download -TimeoutSec 600
            if ((Get-FileHash $download -Algorithm SHA256).Hash -ne (Get-FileHash "$out\$package" -Algorithm SHA256).Hash) { throw 'The full package on GitHub is not the one from here.' }
        }
    } finally { Remove-Item $download }
    $there = Invoke-WebRequest "$address/latest/download/latest.txt" -TimeoutSec 20
    Assert-Published $there.RawContentStream.ToArray() ([IO.File]::ReadAllBytes("$out\latest.txt")) $version (Get-Item "$out\$name").Length $hash
    & "$PWD\target\debug\DobongZip.exe" --try-update 0.0.1; Test-Exit 'Updating from an older version'
    "$version is out: $address/latest"
}
if ($Check) { Test-Release; return }

$Notes = @($Notes | ForEach-Object { $_.Trim() } | Where-Object { $_ })
if (-not $Notes -or ($Notes -match '[\r\n]')) { throw 'Every note has to be one line.' }
# Everybody can look at the source that a version was made from.
if (git status --porcelain) { throw 'There are changes that have not been committed.' }
Test-Exit 'git status'

# Programs only know this key.
$key = [Security.Cryptography.ECDsa]::Create()
$key.ImportFromPem([IO.File]::ReadAllText("$env:USERPROFILE\.dobongzip\update-key.pem"))
$point = $key.ExportParameters($false).Q
if (-not (Get-Content crates\app\src\update.rs -Raw).Contains([Convert]::ToHexString($point.X + $point.Y).ToLower())) { throw 'This is not the key that programs know (AUTHOR in update.rs).' }

# What has been published stays as it is.
$now = Invoke-WebRequest "$address/latest/download/latest.txt" -SkipHttpErrorCheck -TimeoutSec 20
if ($now.StatusCode -eq 200) {
    $there = ([regex]::Match([Text.Encoding]::UTF8.GetString($now.RawContentStream.ToArray()), '(?m)^version ([\d.]+)$')).Groups[1].Value
    if ([version]$version -le [version]$there) { throw "Version $there is out already. Raise the version in Cargo.toml." }
    "replacing $there by $version"
} elseif ($now.StatusCode -eq 404) { "the first version on GitHub: $version" } else { throw "GitHub says $($now.StatusCode)." }

# One that is there already holds an older program, so it is made again.
$withPackage = $Full -or (Test-Path "dist\$package")
# Both at the same time. The build has a process of its own, because it sets variables that the tests must not see.
$build = Start-Job -WorkingDirectory "$PWD" -ArgumentList $withPackage { param($full) .\scripts\release.ps1 -Full:$full 2>&1 | ForEach-Object { "$_" }; if ($LASTEXITCODE) { throw "Building failed ($LASTEXITCODE)." } }
try {
    $checks = .\scripts\check.ps1 -Tests all -Skip $Skip -Films
    $failed = $LASTEXITCODE
    $checks
    if ($Skip) { "left out: $Skip" }
    if ($failed -or -not ($checks -cmatch 'test result: ok') -or ($checks -cmatch 'FAILED|exit -?[1-9]|cargo failed|^error')) { throw 'The tests did not pass.' }
    Receive-Job $build -Wait | Select-Object -Last 3
} finally { Remove-Job $build -Force }
$exe = Get-Item dist\DobongZip.exe
if ($exe.VersionInfo.FileVersion -ne $version) { throw "dist has version $($exe.VersionInfo.FileVersion)." }
$leaks = @(& "$PSScriptRoot\leaks.ps1" $exe)
if ($leaks) { throw "The program contains '$($leaks -join "', '")'." }

if (Test-Path $out) { Remove-Item -Recurse $out }
New-Item -ItemType Directory $out | Out-Null
Copy-Item $exe "$out\$name"
$hash = (Get-FileHash "$out\$name" -Algorithm SHA256).Hash.ToLower()
$files = @("$out\$name", "$out\latest.txt")
if ($withPackage) {
    Copy-Item "dist\$package" $out
    Assert-Package "$out\$package" $hash
    $files += "$out\$package"
}
# See `read` in update.rs.
$signed = [Text.Encoding]::UTF8.GetBytes("dobongzip-update 1`nversion $version`nsize $($exe.Length)`nsha256 $hash`n`n$($Notes -join "`n")`n")
$signature = [Convert]::ToHexString($key.SignData($signed, [Security.Cryptography.HashAlgorithmName]::SHA256)).ToLower()
[byte[]]$latest = [Text.Encoding]::ASCII.GetBytes("$signature`n") + $signed
[IO.File]::WriteAllBytes("$out\latest.txt", $latest)
[IO.File]::WriteAllText("$out\notes.md", (($Notes | ForEach-Object { "- $_" }) -join "`n") + "`n`nSHA-256: ``$hash```n" + ($withPackage ? "SHA-256 ($package): ``$((Get-FileHash "$out\$package" -Algorithm SHA256).Hash.ToLower())```n" : ''))

if (-not (Get-Command gh -ErrorAction Ignore)) {
    "Everything is in $out. Upload $(($files | Split-Path -Leaf) -join ', ') as version v${version}: $address/new?tag=v$version"
    'The text for it is in notes.md. Then run: scripts\publish.ps1 -Check'
    return
}
# Installed programs only see it once all files are there, because gh publishes a release after uploading them.
gh release create "v$version" @files --repo rnrehddl123/dobongzip --target (git rev-parse HEAD) --title "v$version" --notes-file "$out\notes.md"
Test-Exit 'Releasing'
Test-Release
