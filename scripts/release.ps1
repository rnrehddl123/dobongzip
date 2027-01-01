# Builds the program that is given to others: dist\DobongZip.exe
# With -Full also dist\DobongZip-full-<version>.zip: the very same program, and next to it the font that it would otherwise ask
# for. The font is taken from its maker once and kept in %LOCALAPPDATA%\DobongZip\build-cache. Only the one that update.rs knows
# (FONT) is taken, because the program does not accept any other either. ffmpeg stays out: it is under the GPL, and the program
# brings it from its maker when somebody needs it.
# The codec (crates\codec) is built first in any case, because the program only loads the one whose size and SHA-256 it was built
# with. So it is the same program with and without -Full, but only the full package brings the codec along.
# With -Portable also dist\DobongZip-portable-<version>.zip: the same as the full package, and DobongZip.ini, which has the program
# keep everything in its own folder (see portable.rs). It brings the 7z.dll as well that is in the program already: from a stick that
# is write-protected, the program cannot unpack it, but takes the one next to it (see sevenzip.rs). ffmpeg stays out of that one for the same reason. It is put next to the
# program when somebody has it brought there. Both can be made at the same time.
param([switch]$Full, [switch]$Portable)
# What goes wrong must not leave an older program in dist that somebody takes for the new one.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot\..
# In bytes. Speed comes before size, so there is room to grow, but it takes a good reason to do so. If something large like the
# font got in by mistake, this would notice. Raised from 10,000,000 for 2.0.0, which has 9.96 million. Work on 2.1.0 began with taking
# 0.4 million off that, by sharing code between types, so there is room for what is new in it.
$most = 11000000
# Same safeguard for the standalone CLI (embeds 7z.dll and zlib-rs). Currently ~4.25 million.
$mostCli = 6000000
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
# Messages about crashes contain names of source files. Folder names of this computer have no place in there.
$flags = '-C', 'target-feature=+crt-static', '--remap-path-prefix', "$cargo=cargo", '--remap-path-prefix', "$PWD=dobongzip"
# Without the time in it, the same source makes the same codec. One that somebody has already stays good after an update then.
$env:CARGO_ENCODED_RUSTFLAGS = ($flags + '-C', 'link-arg=/Brepro') -join [char]0x1f
cargo build --release --locked --offline --manifest-path crates\codec\Cargo.toml --target-dir target\codec
$code = $LASTEXITCODE
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
if ($code) { exit $code }
$codec = Get-Item target\codec\release\dz_codec.dll -ErrorAction Stop
$leaks = @(& "$PSScriptRoot\leaks.ps1" $codec)
if ($leaks) { "The codec contains '$($leaks -join "', '")'. It is not to be given to others."; exit 1 }
$known = @{ Size = $codec.Length; Hash = (Get-FileHash -LiteralPath $codec -Algorithm SHA256 -ErrorAction Stop).Hash.ToLower() }

$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
$env:DZ_CODEC_SIZE = $known.Size
$env:DZ_CODEC_SHA256 = $known.Hash
cargo build --release --locked -p dobongzip --bin DobongZip -p dz-cli --bin dz
$code = $LASTEXITCODE
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS, Env:DZ_CODEC_SIZE, Env:DZ_CODEC_SHA256
if ($code) { exit $code }
$leaks = @(& "$PSScriptRoot\leaks.ps1" target\release\DobongZip.exe)
if ($leaks) { "The program contains '$($leaks -join "', '")'. It is not to be given to others."; exit 1 }
$leaksCli = @(& "$PSScriptRoot\leaks.ps1" target\release\dz.exe)
if ($leaksCli) { "The CLI contains '$($leaksCli -join "', '")'. It is not to be given to others."; exit 1 }
$size = (Get-Item target\release\DobongZip.exe -ErrorAction Stop).Length
if ($size -gt $most) { "The program has {0:n0} bytes, {1:n0} more than expected. If there is a good reason for that, raise `$most in release.ps1." -f $size, ($size - $most); exit 1 }
$sizeCli = (Get-Item target\release\dz.exe -ErrorAction Stop).Length
if ($sizeCli -gt $mostCli) { "The CLI has {0:n0} bytes, {1:n0} more than expected. If there is a good reason for that, raise `$mostCli in release.ps1." -f $sizeCli, ($sizeCli - $mostCli); exit 1 }
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\DobongZip.exe dist\DobongZip.exe
Copy-Item target\release\dz.exe dist\dz.exe
$exe = Get-Item dist\DobongZip.exe
$cli = Get-Item dist\dz.exe
"dist\DobongZip.exe: {0:n1} MB, {1}" -f ($exe.Length / 1MB), $exe.VersionInfo.FileVersion
"dist\dz.exe:        {0:n1} MB, $((& $cli --version | Select-Object -First 1))" -f ($cli.Length / 1MB)
if (-not ($Full -or $Portable)) { return }

$ProgressPreference = 'SilentlyContinue'
$rust = Get-Content crates\app\src\update.rs -Raw
function Get-Constant([string]$Name) {
    $found = [regex]::Match($rust, "(?m)^const ${Name}: &str = `"([^`"]+)`";")
    if (-not $found.Success) { throw "$Name in update.rs looks different than it did." }
    $found.Groups[1].Value
}
function Get-Expected([string]$Name) {
    $found = [regex]::Match($rust, "(?m)^const ${Name}: \(&str, usize, &str\) = \(`"([\d.]+)`", ([\d_]+), `"([0-9a-f]{64})`"\);")
    if (-not $found.Success) { throw "$Name in update.rs looks different than it did." }
    @{ Version = $found.Groups[1].Value; Size = [long]$found.Groups[2].Value.Replace('_', ''); Hash = $found.Groups[3].Value }
}
function Test-Component([string]$File, [hashtable]$Expected) {
    (Test-Path -LiteralPath $File -PathType Leaf) -and (Get-Item -LiteralPath $File).Length -eq $Expected.Size -and
        (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash -eq $Expected.Hash
}
$cache = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'DobongZip\build-cache'
# Where the file is in the cache, after it was loaded if it is not there yet.
function Get-Component([string]$Name, [string]$Address, [hashtable]$Expected) {
    $file = Join-Path $cache $Name
    if (Test-Component $file $Expected) { return $file }
    New-Item -ItemType Directory -Force $cache | Out-Null
    $new = "$file.$PID.new"
    try {
        Invoke-WebRequest $Address -OutFile $new -TimeoutSec 600
        if (-not (Test-Component $new $Expected)) { throw "$Address is not the file that update.rs expects." }
        Move-Item -LiteralPath $new $file -Force
    } finally { if (Test-Path -LiteralPath $new) { Remove-Item -LiteralPath $new } }
    $file
}

# What lies in the folder "components", by its name there: either from here or from an address. Whatever is added needs a check
# in update.rs as well. The program only takes a 7z.dll that is the same as its own.
$seven = Get-Item crates\engine\assets\7z.dll
$components = @{
    '7z.dll' = @{ File = $seven.FullName; Expected = @{ Size = $seven.Length; Hash = (Get-FileHash -LiteralPath $seven -Algorithm SHA256).Hash }; OnlyPortable = $true }
    'dz-codec.dll' = @{ File = $codec.FullName; Expected = $known }
    'PretendardVariable.woff2' = @{ Address = "https://$(Get-Constant 'FONT_HOST')$(Get-Constant 'FONT_PATH')"; Expected = Get-Expected 'FONT' }
}
# Their licenses, for people who look into the package.
$licenses = @('crates\app\assets\Pretendard-License.txt', 'crates\app\assets\Zlib-rs-License.txt')
$portableLicenses = @('crates\engine\assets\7-Zip-License.txt', 'crates\engine\assets\LGPL-2.1.txt')

function Add-Component([string]$Part) {
    $about = $components[$Part]
    $file = $about.File ?? (Get-Component $Part $about.Address $about.Expected)
    Copy-Item -LiteralPath $file "$work\full\components\$Part"
    # What is packed is what was checked, whatever has happened to the file in the meantime.
    if (-not (Test-Component "$work\full\components\$Part" $about.Expected)) { throw "$Part changed while it was being copied." }
}

# Packs everything that is in the folder by now.
function New-Package([string]$Kind) {
    $name = "DobongZip-$Kind-$($exe.VersionInfo.FileVersion).zip"
    [IO.Compression.ZipFile]::CreateFromDirectory("$work\full", "$work\$name", [IO.Compression.CompressionLevel]::Optimal, $false)
    Move-Item "$work\$name" "dist\$name" -Force
    "dist\${name}: {0:n1} MB, with $((Get-ChildItem "$work\full\components" | Sort-Object Name).Name -join ', ')" -f ((Get-Item "dist\$name").Length / 1MB)
}
$work = Join-Path ([IO.Path]::GetTempPath()) "dz-full-$PID"
New-Item -ItemType Directory $work, "$work\full\components", "$work\full\licenses" | Out-Null
try {
    Copy-Item $exe "$work\full\DobongZip.exe"
    Copy-Item $licenses "$work\full\licenses"
    foreach ($part in $components.Keys) { if (-not $components[$part].OnlyPortable) { Add-Component $part } }
    if ($Full) { New-Package full }
    if ($Portable) {
        foreach ($part in $components.Keys) { if ($components[$part].OnlyPortable) { Add-Component $part } }
        Copy-Item $portableLicenses "$work\full\licenses"
        Copy-Item crates\app\assets\DobongZip.ini "$work\full\DobongZip.ini"
        New-Package portable
    }
} finally { Remove-Item -Recurse -Force $work -ErrorAction Continue }
