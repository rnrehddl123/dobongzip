# What is missing on this computer for the tests that play films. They pass without having tested anything if Windows cannot
# play films or if there is no ffmpeg that can make them. Returns nothing if everything is there.
param([string]$Tool = '')
$ErrorActionPreference = 'Stop'
if (-not (Test-Path "$env:SystemRoot\System32\mfplat.dll")) { 'Windows cannot play films: Media Foundation is missing (mfplat.dll). Install the Media Feature Pack.' }
if (-not $Tool) {
    # The same places, and in the same order, as in ffmpeg.rs.
    $places = @("$env:LOCALAPPDATA\DobongZip\tools"; $env:PATH -split ';'; "$env:LOCALAPPDATA\Microsoft\WinGet\Links"
        (Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\*FFmpeg*\*\bin" -Directory -ErrorAction Ignore).FullName
        "$env:ProgramFiles\WinGet\Links"; "$env:ProgramFiles\ffmpeg\bin"
        $env:SCOOP, "$env:USERPROFILE\scoop", $env:SCOOP_GLOBAL, "$env:ProgramData\scoop" | Where-Object { $_ } | ForEach-Object { "$_\apps\ffmpeg\current\bin" }
        "$env:ProgramData\chocolatey\bin")
    $Tool = $places | Where-Object { $_ -and [IO.Path]::IsPathFullyQualified($_) } | ForEach-Object { Join-Path $_ 'ffmpeg.exe' } | Where-Object { [IO.File]::Exists($_) } | Select-Object -First 1
}
if (-not $Tool -or -not [IO.File]::Exists($Tool)) { return 'There is no ffmpeg.exe. Install FFmpeg, for example with: winget install Gyan.FFmpeg' }
# What the tests make films with, and what the program itself asks for.
$needs = [ordered]@{ encoders = 'libx264', 'aac', 'mpeg4', 'pcm_s16le', 'wmv2', 'wmav2', 'subrip'; muxers = 'mp4', 'matroska', 'flv', 'avi', 'asf', 'srt' }
foreach ($kind in $needs.Keys) {
    try { $words = (& $Tool -hide_banner "-$kind" 2>$null) -split '\s+' } catch { $words = @() }
    $missing = $needs[$kind] | Where-Object { $_ -notin $words }
    if ($missing) { "$Tool has no $kind for $($missing -join ', '). Take a complete build of FFmpeg." }
}
