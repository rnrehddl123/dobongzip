# Takes 7z.dll (x64) out of what 7-Zip has released, looks whether this program can use it, and puts it into the program (DLL_VERSION
# in crates\engine\src\sevenzip.rs, and wherever else the version is written). updates.ps1 says when there is a newer one.
# The installer is an archive as well, so nothing of it is run. The 7za.dll in the "extra" package is smaller and knows fewer formats.
# scripts\sevenzip.ps1 26.07          With -Check, nothing is changed.
param([Parameter(Mandatory)][ValidatePattern('^\d+\.\d+$')][string]$Version, [switch]$Check)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
. "$PSScriptRoot\replace.ps1"
$root = (Resolve-Path -LiteralPath "$PSScriptRoot\..").ProviderPath
$dll = "$root\crates\engine\assets\7z.dll"
$license = "$root\crates\engine\assets\7-Zip-License.txt"
$name = "7z$($Version.Replace('.', ''))-x64.exe"
$work = Join-Path ([IO.Path]::GetTempPath()) "dz-sevenzip-$PID"
New-Item -ItemType Directory $work | Out-Null
# Otherwise it shows the whole page that says that there is nothing.
function Get-Address([string]$Address, [hashtable]$How) { try { Invoke-WebRequest $Address @How } catch { throw "$Address : $($_.Exception.Message)" } }

# The names of what a library offers. It is only read and never loaded.
function Get-Exports([Reflection.PortableExecutable.PEReader]$Library) {
    $at = $Library.PEHeaders.PEHeader.ExportTableDirectory.RelativeVirtualAddress
    if (-not $at) { return }
    $table = $Library.GetSectionData($at).GetReader()
    $table.Offset = 24
    $count = $table.ReadInt32()
    $table.Offset = 32
    $names = $Library.GetSectionData($table.ReadInt32()).GetReader()
    for ($i = 0; $i -lt $count; $i++) {
        $letters = $Library.GetSectionData($names.ReadInt32()).GetReader()
        $letters.ReadUTF8($letters.IndexOf(0))
    }
}

try {
    $packed = "$work\$name"
    Get-Address "https://github.com/ip7z/7zip/releases/download/$Version/$name" @{ OutFile = $packed; TimeoutSec = 600 }
    $hash = (Get-FileHash -LiteralPath $packed -Algorithm SHA256).Hash.ToLower()
    # Nobody has signed it, and 7-zip.org sends everybody to GitHub. So this is all there is: what GitHub wrote down when it was uploaded.
    $release = (Get-Address "https://api.github.com/repos/ip7z/7zip/releases/tags/$Version" @{ TimeoutSec = 30 }).Content | ConvertFrom-Json
    $said = @($release.assets | Where-Object name -CEQ $name).digest
    if ($said -cne "sha256:$hash") { throw "GitHub says '$said', but this is sha256:$hash." }

    New-Item -ItemType Directory "$work\files" | Out-Null
    & "$env:SystemRoot\System32\tar.exe" -xf $packed -C "$work\files" 7z.dll License.txt
    if ($LASTEXITCODE) { throw "tar failed ($LASTEXITCODE)." }
    $new = "$work\files\7z.dll"
    $library = [Reflection.PortableExecutable.PEReader]::new([IO.File]::OpenRead($new))
    try {
        $headers = $library.PEHeaders
        if (-not $headers.IsDll -or $headers.CoffHeader.Machine -ne 'Amd64' -or $headers.PEHeader.Magic -ne 'PE32Plus') { throw "This is no library for x64, but for $($headers.CoffHeader.Machine)." }
        $exports = @(Get-Exports $library)
    } finally { $library.Dispose() }
    # What sevenzip.rs asks of it.
    $missing = 'CreateObject', 'GetNumberOfFormats', 'GetHandlerProperty2', 'CreateEncoder', 'GetNumberOfMethods', 'GetMethodProperty' | Where-Object { $_ -cnotin $exports }
    if ($missing) { throw "It has no $($missing -join ', ')." }
    $about = (Get-Item -LiteralPath $new).VersionInfo.FileVersion
    if ($about -ne $Version) { throw "This is version $about." }
    $hash = (Get-FileHash -LiteralPath $new -Algorithm SHA256).Hash
    $isSame = $hash -eq (Get-FileHash -LiteralPath $dll -Algorithm SHA256).Hash
    "7z.dll {0} (x64): {1:#,0} bytes, {2}" -f $about, (Get-Item -LiteralPath $new).Length, ($isSame ? 'the same as the one here' : "another one than the one here ($((Get-Item -LiteralPath $dll).VersionInfo.FileVersion))")
    "sha256 $($hash.ToLower())"
    $isLicenseNew = (Get-FileHash -LiteralPath "$work\files\License.txt" -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath $license -Algorithm SHA256).Hash
    if ($isLicenseNew) { 'The license is not the one here any more. Read what is new in it.' }
    if ($Check) { return }

    # Everything is looked at before anything is changed.
    $places = @(
        @{ File = 'crates\engine\src\sevenzip.rs'; Before = '(?m)(?<=^pub const DLL_VERSION: &str = ")' }
        @{ File = 'README.md'; Before = '(?<=\[7-Zip\]\(https://www\.7-zip\.org\) )' }
        @{ File = 'crates\app\assets\Notes.txt'; Before = '(?m)(?<=^■ 7-Zip )' }
        @{ File = 'crates\app\assets\Notes.en.txt'; Before = '(?m)(?<=^■ 7-Zip )' }
    )
    foreach ($place in $places) {
        $text = [IO.File]::ReadAllText("$root\$($place.File)")
        $written = [regex]"$($place.Before)\d+\.\d+"
        if ($written.Matches($text).Count -ne 1) { throw "The version in $($place.File) looks different than it did." }
        $place.Text = $written.Replace($text, $Version)
    }
    # All of it, or nothing: a new library next to the words about the old one would be a mess.
    $changes = @(
        @{ File = $dll; Bytes = [IO.File]::ReadAllBytes($new) }
        if ($isLicenseNew) { @{ File = $license; Bytes = [IO.File]::ReadAllBytes("$work\files\License.txt") } }
        foreach ($place in $places) { @{ File = "$root\$($place.File)"; Bytes = [Text.UTF8Encoding]::new($false).GetBytes($place.Text) } }
    )
    Set-Files $changes ([IO.Path]::GetTempPath())
    'It is in its place now. Run scripts\check.ps1 -Tests all, and look at what is new: https://www.7-zip.org/history.txt'
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction Continue
}
