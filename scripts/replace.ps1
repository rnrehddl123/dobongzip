# Puts new content into several files, or into none of them: if one cannot be replaced, those before it get back what they had.
# Each change has a File, which has to be there already, and its new Bytes. $Work is a folder for what was there before.
function Set-Files([object[]]$Changes, [string]$Work) {
    $own = "$PID.$([guid]::NewGuid().ToString('N'))"
    $before = Join-Path $Work "before-$own"
    New-Item -ItemType Directory $before | Out-Null
    $all = @(for ($i = 0; $i -lt $Changes.Count; $i++) {
        $file = [IO.Path]::GetFullPath($Changes[$i].File)
        @{ File = $file; Bytes = [byte[]]$Changes[$i].Bytes; New = "$file.$own.new"; Before = Join-Path $before "$i-$([IO.Path]::GetFileName($file))"; IsReplaced = $false }
    })
    $isDone = $false
    $lost = @()
    try {
        # Everything that takes room or can go wrong comes first. The new files lie next to the old ones, so they only need another name.
        foreach ($one in $all) {
            [IO.File]::WriteAllBytes($one.Before, [IO.File]::ReadAllBytes($one.File))
            [IO.File]::WriteAllBytes($one.New, $one.Bytes)
            if ([Convert]::ToHexString([IO.File]::ReadAllBytes($one.New)) -ne [Convert]::ToHexString($one.Bytes)) { throw "$($one.New) is not what was written." }
        }
        foreach ($one in $all) {
            try { [IO.File]::Move($one.New, $one.File, $true) } catch { throw "$($one.File) cannot be replaced, so everything stays as it was: $($_.Exception.InnerException.Message)" }
            $one.IsReplaced = $true
        }
        $isDone = $true
    } finally {
        # Also if somebody presses Ctrl+C.
        if (-not $isDone) {
            foreach ($one in $all | Where-Object { $_.IsReplaced }) {
                try {
                    [IO.File]::Copy($one.Before, $one.New, $true)
                    [IO.File]::Move($one.New, $one.File, $true)
                } catch { $lost += "$($one.File) could not be put back ($($_.Exception.Message)). What was in it is in $($one.Before)." }
            }
        }
        foreach ($one in $all) { try { [IO.File]::Delete($one.New) } catch { Write-Warning "$($one.New) is left over." } }
        if (-not $lost) { Remove-Item -Recurse -Force $before -ErrorAction Continue }
        $lost | ForEach-Object { Write-Warning $_ }
    }
}
