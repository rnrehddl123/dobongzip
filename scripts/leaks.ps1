# Looks for names of this computer in a program that is given to others, and returns those that it finds. However they are
# written: with other letters or slashes, as UTF-8 or as UTF-16.
param([Parameter(Mandatory)][string]$File, [string[]]$Words = @($env:USERPROFILE, (Split-Path $PSScriptRoot), $env:USERNAME))
# If it cannot be read, nobody is to believe that nothing was found.
$ErrorActionPreference = 'Stop'
$bytes = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $File).ProviderPath)
# Where versions are released (RELEASES in update.rs) is meant to be known, even if the user of this computer is called alike.
$latin = [Text.Encoding]::Latin1.GetString($bytes).Replace('/rnrehddl123/dobongzip/releases/', "`0")
# Text can begin at any byte.
$wide = @([Text.Encoding]::Unicode.GetString($bytes); if ($bytes.Length) { [Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 1) })
# A shorter name than that is a part of too many other words.
foreach ($word in $Words | Where-Object { $_ -and $_.Length -ge 5 } | Sort-Object -Unique) {
    $forms = $word, $word.Replace('\', '/'), $word.Replace('\', '\\') | Sort-Object -Unique
    $found = $forms | Where-Object {
        $form = $_
        $latin.Contains([Text.Encoding]::Latin1.GetString([Text.Encoding]::UTF8.GetBytes($form)), 'OrdinalIgnoreCase') -or ($wide | Where-Object { $_.Contains($form, 'OrdinalIgnoreCase') })
    }
    if ($found) { $word }
}
