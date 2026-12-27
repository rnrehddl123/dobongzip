# Builds the program that is given to others: dist\DobongZip.exe
# With -Full also dist\DobongZip-full-<version>.zip: the very same program, and next to it the font that it would otherwise ask
# for. The font is taken from its maker once and kept in %LOCALAPPDATA%\DobongZip\build-cache. Only the one that update.rs knows
# (FONT) is taken, because the program does not accept any other either. ffmpeg stays out: it is under the GPL, and the program
# brings it from its maker when somebody needs it.
# The codec (crates\codec) is built first in any case, because the program only loads the one whose size and SHA-256 it was built
# with. So it is the same program with and without -Full, but only the full package brings the codec along.
param([switch]$Full)
# What goes wrong must not leave an older program in dist that somebody takes for the new one.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot\..
# In bytes. Speed comes before size, so there is room to grow, but it takes a good reason to do so. If something large like the
# font got in by mistake, this would notice.
$most = 10000000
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
cargo build --release --locked -p dobongzip --bin DobongZip
$code = $LASTEXITCODE
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS, Env:DZ_CODEC_SIZE, Env:DZ_CODEC_SHA256
if ($code) { exit $code }
$leaks = @(& "$PSScriptRoot\leaks.ps1" target\release\DobongZip.exe)
if ($leaks) { "The program contains '$($leaks -join "', '")'. It is not to be given to others."; exit 1 }
$size = (Get-Item target\release\DobongZip.exe -ErrorAction Stop).Length
if ($size -gt $most) { "The program has {0:n0} bytes, {1:n0} more than expected. If there is a good reason for that, raise `$most in release.ps1." -f $size, ($size - $most); exit 1 }
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\DobongZip.exe dist\DobongZip.exe
$exe = Get-Item dist\DobongZip.exe
"dist\DobongZip.exe: {0:n1} MB, {1}" -f ($exe.Length / 1MB), $exe.VersionInfo.FileVersion
if (-not $Full) { return }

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
# in update.rs as well.
$components = @{
    'dz-codec.dll' = @{ File = $codec.FullName; Expected = $known }
    'PretendardVariable.woff2' = @{ Address = "https://$(Get-Constant 'FONT_HOST')$(Get-Constant 'FONT_PATH')"; Expected = Get-Expected 'FONT' }
}
# Their licenses, for people who look into the package.
$licenses = @('crates\app\assets\Pretendard-License.txt', 'crates\app\assets\Zlib-rs-License.txt')

$name = "DobongZip-full-$($exe.VersionInfo.FileVersion).zip"
$work = Join-Path ([IO.Path]::GetTempPath()) "dz-full-$PID"
New-Item -ItemType Directory $work, "$work\full\components", "$work\full\licenses" | Out-Null
try {
    Copy-Item $exe "$work\full\DobongZip.exe"
    Copy-Item $licenses "$work\full\licenses"
    foreach ($part in $components.Keys) {
        $file = $components[$part].File ?? (Get-Component $part $components[$part].Address $components[$part].Expected)
        Copy-Item -LiteralPath $file "$work\full\components\$part"
        # What is packed is what was checked, whatever has happened to the file in the meantime.
        if (-not (Test-Component "$work\full\components\$part" $components[$part].Expected)) { throw "$part changed while it was being copied." }
    }
    [IO.Compression.ZipFile]::CreateFromDirectory("$work\full", "$work\$name", [IO.Compression.CompressionLevel]::Optimal, $false)
    Move-Item "$work\$name" "dist\$name" -Force
} finally { Remove-Item -Recurse -Force $work -ErrorAction Continue }
"dist\${name}: {0:n1} MB, with $(($components.Keys | Sort-Object) -join ', ')" -f ((Get-Item "dist\$name").Length / 1MB)
