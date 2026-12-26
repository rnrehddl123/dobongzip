# Looks whether a version of ffmpeg is good for films that Windows does not know, and lets the program bring that one from
# then on (FFMPEG in crates\app\src\update.rs). ffmpeg.org only has the source and sends whoever uses Windows to gyan.dev.
# What is released there stays on GitHub, so that this program neither hands ffmpeg on nor needs a server for it.
# scripts\ffmpeg.ps1 9.2          With -Check, nothing is changed.
param([Parameter(Mandatory)][ValidatePattern('^\d+(\.\d+)+$')][string]$Version, [switch]$Check)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$rust = "$PSScriptRoot\..\crates\app\src\update.rs"
$name = "ffmpeg-$Version-essentials_build"
$work = Join-Path ([IO.Path]::GetTempPath()) "dz-ffmpeg-$PID"
New-Item -ItemType Directory $work | Out-Null
# Otherwise it shows the whole page that says that there is nothing.
function Get-Address([string]$Address, [hashtable]$How) { try { Invoke-WebRequest $Address @How } catch { throw "$Address : $($_.Exception.Message)" } }
try {
    $packed = "$work\ffmpeg.7z"
    Get-Address "https://github.com/GyanD/codexffmpeg/releases/download/$Version/$name.7z" @{ OutFile = $packed; TimeoutSec = 600 }
    $hash = (Get-FileHash $packed -Algorithm SHA256).Hash.ToLower()
    # Whoever makes it says on another server what it should be.
    $said = Get-Address "https://www.gyan.dev/ffmpeg/builds/packages/$name.7z.sha256" @{ TimeoutSec = 30 }
    $said = ($said.Content -is [byte[]] ? [Text.Encoding]::ASCII.GetString($said.Content) : $said.Content).Trim()
    if ($said -ne $hash) { throw "gyan.dev says $said, but this is $hash." }

    # The same three files that `unpack` in update.rs takes.
    & "$env:SystemRoot\System32\tar.exe" -xf $packed -C $work "$name/bin/ffmpeg.exe" "$name/LICENSE" "$name/README.txt"
    if ($LASTEXITCODE) { throw "tar failed ($LASTEXITCODE)." }
    $tool = "$work\$name\bin\ffmpeg.exe"
    $about = (& $tool -hide_banner -version) -join "`n"
    if ($LASTEXITCODE -or $about -notmatch "^ffmpeg version $([regex]::Escape($Version))-") { throw 'This does not run by itself, or is another version.' }
    # What ffmpeg.rs asks of it.
    $has = @{ encoders = 'aac', 'subrip', 'libx264', 'h264_nvenc', 'h264_qsv', 'h264_amf'; muxers = 'mp4', 'srt'; demuxers = 'matroska,webm', 'mov,mp4,m4a,3gp,3g2,mj2', 'avi', 'flv', 'mpegts', 'ogg'; protocols = 'http', 'file', 'pipe'; decoders = 'dca', 'truehd', 'ac3', 'h264', 'hevc', 'vp9', 'ass' }
    foreach ($kind in $has.Keys) {
        $words = (& $tool -hide_banner "-$kind") -split '\s+'
        $missing = $has[$kind] | Where-Object { $_ -notin $words }
        if ($missing) { throw "It has no $kind for $($missing -join ', ')." }
    }
    $size = (Get-Item $packed).Length
    "ffmpeg {0}: {1:n1} MB, {2:n1} MB unpacked, {3}" -f $Version, ($size / 1MB), ((Get-Item $tool).Length / 1MB), (Get-Content "$work\$name\LICENSE" -TotalCount 1).Trim()
    "sha256 $hash"
    if ($Check) { return }

    $text = [IO.File]::ReadAllText($rust)
    # The end of the line stays as it is, whether it is that of Windows or not.
    $line = [regex]'(?m)^const FFMPEG: \(&str, usize, &str\) = \([^\r\n]*\);(?=\r?$)'
    if ($line.Matches($text).Count -ne 1) { throw 'FFMPEG in update.rs looks different than it did.' }
    $grouped = $size.ToString('#,0', [cultureinfo]::InvariantCulture).Replace(',', '_')
    [IO.File]::WriteAllText($rust, $line.Replace($text, "const FFMPEG: (&str, usize, &str) = (`"$Version`", $grouped, `"$hash`");"))
    'update.rs has it now. Try it in a real window, see CONTRIBUTING.md.'
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction Continue
}
