# Makes a second key for signing updates, for the day on which the first one is lost, and says what belongs into BACKUP_AUTHOR in
# crates\app\src\update.rs. Only versions that are released with that believe the second key, so it has to be there long before
# it is needed. Keep the file away from this computer, for example on a USB stick in a drawer: whoever has it can sign updates.
# scripts\backup-key.ps1 E:\dobongzip-backup-key.pem          If the file is there already, it stays as it is, and only its public half is shown,
# but only if it is really a key that can sign.
# Once the first key is lost: scripts\publish.ps1 -KeyPath E:\dobongzip-backup-key.pem -Notes ...
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Path)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\signing.ps1"
$Path = $PSCmdlet.GetUnresolvedProviderPathFromPSPath($Path)
$root = (Resolve-Path -LiteralPath "$PSScriptRoot\..").ProviderPath
# There it could be committed by mistake.
if ("$([IO.Path]::GetFullPath($Path))\".StartsWith("$root\", 'OrdinalIgnoreCase')) { throw 'The key must not be in the folder of the project.' }

$isNew = -not (Test-Path -LiteralPath $Path)
if ($isNew) {
    $made = [Security.Cryptography.ECDsa]::Create([Security.Cryptography.ECCurve+NamedCurves]::nistP256)
    try {
        # Fails if something has come there in the meantime, because nothing brings back a key that was overwritten.
        $file = [IO.File]::Open($Path, 'CreateNew', 'Write', 'None')
        try {
            $file.Write([Text.Encoding]::ASCII.GetBytes($made.ExportPkcs8PrivateKeyPem() + "`n"))
            $file.Flush($true)
        } finally { $file.Dispose() }
        $author = Get-Author $made
    } finally { $made.Dispose() }
}
# What counts is what can be read from there, by somebody who has never seen the key before. Nothing is said about it before that.
$key = Read-SigningKey $Path
try {
    if ($isNew -and (Get-Author $key) -cne $author) { throw "The key in $Path is not the one that was written." }
    if ($isNew) { "The new key is in $Path. Keep it somewhere else than the first one, and never commit it." } else { "There is a key in $Path already." }
    'For crates\app\src\update.rs:'
    "const BACKUP_AUTHOR: &str = `"$(Get-Author $key)`";"
} finally { $key.Dispose() }
