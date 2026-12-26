# Builds the program that is given to others: dist\DobongZip.exe
Set-Location $PSScriptRoot\..
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
# Messages about crashes contain names of source files. Folder names of this computer have no place in there.
$flags = '-C', 'target-feature=+crt-static', '--remap-path-prefix', "$cargo=cargo", '--remap-path-prefix', "$PWD=dobongzip"
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
cargo build --release -p dobongzip --bin DobongZip
$code = $LASTEXITCODE
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
if ($code) { exit $code }
$leaks = @(& "$PSScriptRoot\leaks.ps1" target\release\DobongZip.exe)
if ($leaks) { "The program contains '$($leaks -join "', '")'. It is not to be given to others."; exit 1 }
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\DobongZip.exe dist\DobongZip.exe
$exe = Get-Item dist\DobongZip.exe
"dist\DobongZip.exe: {0:n1} MB, {1}" -f ($exe.Length / 1MB), $exe.VersionInfo.FileVersion