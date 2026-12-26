# Draws the icons again that build.rs puts into the program. Needed only after changing how they look.
Set-Location $PSScriptRoot\..
cargo build -p dobongzip --bin DobongZip
if ($LASTEXITCODE) { exit $LASTEXITCODE }
& target\debug\DobongZip.exe --icons "$PWD\crates\app\assets\icons"
if ($LASTEXITCODE) { "exit code $LASTEXITCODE"; exit $LASTEXITCODE }
Get-ChildItem crates\app\assets\icons | Select-Object Name, Length