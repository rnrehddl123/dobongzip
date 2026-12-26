# Fails if what the server says about the newest version (latest.txt) is not what has just been put there. A new program next
# to the words about an older one would never reach anybody.
function Assert-Published([byte[]]$There, [byte[]]$Own, [string]$Version, [long]$Size, [string]$Hash) {
    $text = [Text.Encoding]::UTF8.GetString($There)
    foreach ($line in "version $Version", "size $Size", "sha256 $($Hash.ToLower())") {
        $name = $line.Split(' ')[0]
        $said = [regex]::Match($text, "(?m)^$name (.*?)\r?$").Groups[1].Value
        if ("$name $said" -cne $line) { throw "latest.txt on the server says '$name $said', and it should be '$line'." }
    }
    if ([Convert]::ToHexString($There) -ne [Convert]::ToHexString($Own)) { throw 'latest.txt on the server is not the one from here.' }
}
