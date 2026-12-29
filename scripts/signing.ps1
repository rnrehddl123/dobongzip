# Reads the key for signing updates from a file, and fails if nobody could sign anything with it. A file with nothing but the public
# half can be read as well, and looks the same from outside. That must not be found out on the day on which the key is needed.
# Never changes the file. Whoever gets the key has to dispose of it.
function Read-SigningKey([string]$File) {
    $key = [Security.Cryptography.ECDsa]::Create()
    try {
        $key.ImportFromPem([IO.File]::ReadAllText($File))
        $public = $key.ExportParameters($false)
        if ($public.Curve.Oid.FriendlyName -notin 'nistP256', 'ECDSA_P256') { throw "This is a key for $($public.Curve.Oid.FriendlyName), and not for P-256." }
        # Something that nobody has ever signed, and somebody who only knows the public half, like the programs.
        $data = [Security.Cryptography.RandomNumberGenerator]::GetBytes(64)
        $algorithm = [Security.Cryptography.HashAlgorithmName]::SHA256
        try { $signature = $key.SignData($data, $algorithm) } catch { throw "Nothing can be signed with the key in $File. Is it only the public half? $($_.Exception.Message)" }
        $reader = [Security.Cryptography.ECDsa]::Create($public)
        try { $isGood = $reader.VerifyData($data, $signature, $algorithm) } finally { $reader.Dispose() }
        if (-not $isGood) { throw "What the key in $File signs does not belong to its public half." }
    } catch {
        $key.Dispose()
        throw
    }
    $key
}

# The public half, as it is written in update.rs.
function Get-Author([Security.Cryptography.ECDsa]$Key) {
    $point = $Key.ExportParameters($false).Q
    [Convert]::ToHexString($point.X + $point.Y).ToLower()
}
