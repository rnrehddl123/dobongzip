# Puts several pictures on one sheet: New-Sheet files out columns width
function New-Sheet([string[]]$Files, [string]$Out, [int]$Columns = 4, [int]$Width = 500) {
    Add-Type -AssemblyName System.Drawing
    $first = [Drawing.Image]::FromFile($Files[0]); $h = [int]($Width * $first.Height / $first.Width); $first.Dispose()
    $rows = [int][Math]::Ceiling($Files.Count / $Columns)
    $b = [Drawing.Bitmap]::new($Columns * ($Width + 6), $rows * ($h + 22)); $g = [Drawing.Graphics]::FromImage($b); $g.Clear([Drawing.Color]::DimGray); $g.InterpolationMode = 'HighQualityBicubic'
    $font = [Drawing.Font]::new('Segoe UI', 9)
    for ($i = 0; $i -lt $Files.Count; $i++) {
        $x = ($i % $Columns) * ($Width + 6); $y = [int][Math]::Floor($i / $Columns) * ($h + 22)
        $im = [Drawing.Image]::FromFile($Files[$i]); $s = [Math]::Min($Width / $im.Width, $h / $im.Height)
        $g.DrawImage($im, $x, $y + 18, [int]($im.Width * $s), [int]($im.Height * $s)); $im.Dispose()
        $g.DrawString([IO.Path]::GetFileNameWithoutExtension($Files[$i]), $font, [Drawing.Brushes]::White, $x + 2, $y + 1)
    }
    $g.Dispose(); $b.Save($Out); $b.Dispose()
}