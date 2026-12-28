# Compares two folders of pictures, see dev\diff-shots.py. Usage: scripts\diff.ps1 <before> <after> [-MaxDiff N] [-Out folder] [-Quiet]
# To see what a change does to the windows:
#   scripts\check.ps1 -Tests none -Design default all; Move-Item target\shots\default target\before
#   (change something)
#   scripts\check.ps1 -Tests none -Design default all; scripts\diff.ps1 target\before target\shots\default -Out target\diff
param(
    [Parameter(Mandatory)][string]$Before,
    [Parameter(Mandatory)][string]$After,
    # How much red, green, blue or alpha of a pixel may differ.
    [ValidateRange(0, 255)][int]$MaxDiff = 0,
    [string]$Out = '',
    [switch]$Quiet
)
$more = @(if ($Out) { '--out', $Out }; if ($Quiet) { '--quiet' })
python "$PSScriptRoot\dev\diff-shots.py" $Before $After --max-diff $MaxDiff @more
exit $LASTEXITCODE
