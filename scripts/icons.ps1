#requires -Version 7.5
# Draws the icons again that build.rs puts into the program. Needed only after changing how they look.
# Windows packs PNG files badly, so they are packed again afterwards. No pixel changes, which is checked before a file is replaced.
# With -PackOnly the icons stay as they are drawn, and are only packed.
param([switch]$PackOnly)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot\..
$folder = "$PWD\crates\app\assets\icons"
if (-not $PackOnly) {
    cargo build -p dobongzip --bin DobongZip
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    & target\debug\DobongZip.exe --icons $folder
    if ($LASTEXITCODE) { "exit code $LASTEXITCODE"; exit $LASTEXITCODE }
}

Add-Type -AssemblyName PresentationCore, WindowsBase
Add-Type -TypeDefinition @'
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Text;

/// An icon file whose pictures are all PNG files with 8 bits for each of red, green, blue and alpha.
public static class Icon
{
    const int Pixel = 4;

    /// Several at a time, but half of the processors are left to others.
    public static byte[][] PackAll(byte[][] icons) =>
        icons.AsParallel().AsOrdered().WithDegreeOfParallelism(Math.Max(1, Environment.ProcessorCount / 2)).Select(Pack).ToArray();

    /// The same icon in fewer bytes. What comes out depends on nothing but the pixels, unless a picture was smaller before.
    public static byte[] Pack(byte[] icon)
    {
        var pictures = Pictures(icon).Select(old => { var packed = PackPicture(old); return packed.Length < old.Length ? packed : old; }).ToList();
        var head = icon.AsSpan(0, 6 + 16 * pictures.Count).ToArray();
        int offset = head.Length;
        for (int i = 0; i < pictures.Count; i++)
        {
            BinaryPrimitives.WriteInt32LittleEndian(head.AsSpan(6 + 16 * i + 8), pictures[i].Length);
            BinaryPrimitives.WriteInt32LittleEndian(head.AsSpan(6 + 16 * i + 12), offset);
            offset += pictures[i].Length;
        }
        return pictures.Aggregate((IEnumerable<byte>)head, (all, picture) => all.Concat(picture)).ToArray();
    }

    public static List<byte[]> Pictures(byte[] icon)
    {
        if (BinaryPrimitives.ReadInt32LittleEndian(icon) != 0x10000) throw new InvalidDataException("This is no icon.");
        var pictures = new List<byte[]>();
        for (int at = 6; pictures.Count < BinaryPrimitives.ReadUInt16LittleEndian(icon.AsSpan(4)); at += 16)
            pictures.Add(icon.AsSpan(BinaryPrimitives.ReadInt32LittleEndian(icon.AsSpan(at + 12)), BinaryPrimitives.ReadInt32LittleEndian(icon.AsSpan(at + 8))).ToArray());
        return pictures;
    }

    static byte[] PackPicture(byte[] png)
    {
        var parts = Parts(png);
        var head = parts[0].Data;
        // 8 bits, all four colors, not interlaced.
        if (parts[0].Name != "IHDR" || head[8] != 8 || head[9] != 6 || head[12] != 0) throw new InvalidDataException("Such a PNG file is not expected here.");
        int stride = BinaryPrimitives.ReadInt32BigEndian(head) * Pixel, height = BinaryPrimitives.ReadInt32BigEndian(head.AsSpan(4));
        var pixels = Unfilter(Inflate(parts.Where(p => p.Name == "IDAT").SelectMany(p => p.Data).ToArray()), stride, height);

        var body = Filtered(pixels, stride, height).Select(Deflate).MinBy(d => d.Length);
        using var file = new MemoryStream();
        file.Write(png, 0, 8);
        bool written = false;
        foreach (var part in parts)
        {
            if (part.Name != "IDAT") Write(file, part.Name, part.Data);
            else if (!written) { Write(file, "IDAT", body); written = true; }
        }
        return file.ToArray();
    }

    static List<(string Name, byte[] Data)> Parts(byte[] png)
    {
        var parts = new List<(string, byte[])>();
        for (int at = 8; at < png.Length;)
        {
            int length = BinaryPrimitives.ReadInt32BigEndian(png.AsSpan(at));
            parts.Add((Encoding.ASCII.GetString(png, at + 4, 4), png.AsSpan(at + 8, length).ToArray()));
            at += 12 + length;
        }
        return parts;
    }

    static void Write(Stream file, string name, byte[] data)
    {
        var number = new byte[4];
        BinaryPrimitives.WriteInt32BigEndian(number, data.Length);
        file.Write(number);
        var body = Encoding.ASCII.GetBytes(name).Concat(data).ToArray();
        file.Write(body);
        uint crc = ~0u;
        foreach (byte b in body)
        {
            crc ^= b;
            for (int i = 0; i < 8; i++) crc = (crc & 1) != 0 ? crc >> 1 ^ 0xEDB88320 : crc >> 1;
        }
        BinaryPrimitives.WriteUInt32BigEndian(number, ~crc);
        file.Write(number);
    }

    /// What a filter expects at a place, from the pixels to the left, above, and above to the left.
    static int Expected(int filter, int left, int above, int corner)
    {
        int l = Math.Abs(above - corner), a = Math.Abs(left - corner), c = Math.Abs(left + above - 2 * corner);
        return filter switch { 0 => 0, 1 => left, 2 => above, 3 => (left + above) / 2, 4 => l <= a && l <= c ? left : a <= c ? above : corner, _ => throw new InvalidDataException("There is no such filter.") };
    }

    static int Expected(int filter, byte[] pixels, int stride, int y, int x)
    {
        int at = y * stride + x;
        bool first = x < Pixel;
        return Expected(filter, first ? 0 : pixels[at - Pixel], y == 0 ? 0 : pixels[at - stride], first || y == 0 ? 0 : pixels[at - stride - Pixel]);
    }

    static byte[] Unfilter(byte[] data, int stride, int height)
    {
        if (data.Length != height * (stride + 1)) throw new InvalidDataException("The size of the picture is wrong.");
        var pixels = new byte[height * stride];
        for (int y = 0; y < height; y++)
            for (int x = 0; x < stride; x++)
                pixels[y * stride + x] = (byte)(data[y * (stride + 1) + 1 + x] + Expected(data[y * (stride + 1)], pixels, stride, y, x));
        return pixels;
    }

    /// Different ways to write the same pixels. Nobody can tell beforehand which one gets the smallest.
    static IEnumerable<byte[]> Filtered(byte[] pixels, int stride, int height)
    {
        var rows = Enumerable.Range(0, height).Select(y => Enumerable.Range(0, 5).Select(filter =>
        {
            var row = new byte[stride + 1];
            row[0] = (byte)filter;
            for (int x = 0; x < stride; x++) row[x + 1] = (byte)(pixels[y * stride + x] - Expected(filter, pixels, stride, y, x));
            return row;
        }).ToArray()).ToArray();
        // The same filter for all rows.
        for (int filter = 0; filter < 5; filter++) yield return rows.SelectMany(row => row[filter]).ToArray();
        // For every row the one that leaves the smallest numbers, or the fewest different ones.
        yield return rows.SelectMany(row => row.MinBy(r => r.Skip(1).Sum(b => Math.Min((int)b, 256 - b)))).ToArray();
        yield return rows.SelectMany(row => row.MinBy(r => r.Skip(1).Distinct().Count())).ToArray();
        // For every row the one that packs best after those before it.
        var chosen = new List<byte>();
        foreach (var row in rows)
        {
            var before = chosen.Skip(chosen.Count - 32 * 1024).ToArray();
            chosen.AddRange(row.MinBy(r => Deflate(before.Concat(r).ToArray(), ZLibCompressionStrategy.Default).Length));
        }
        yield return chosen.ToArray();
    }

    static byte[] Deflate(byte[] data) =>
        new[] { ZLibCompressionStrategy.Default, ZLibCompressionStrategy.Filtered }.Select(strategy => Deflate(data, strategy)).MinBy(d => d.Length);

    static byte[] Deflate(byte[] data, ZLibCompressionStrategy strategy)
    {
        using var packed = new MemoryStream();
        using (var stream = new ZLibStream(packed, new ZLibCompressionOptions { CompressionLevel = 9, CompressionStrategy = strategy }, true)) stream.Write(data);
        return packed.ToArray();
    }

    static byte[] Inflate(byte[] data)
    {
        using var stream = new ZLibStream(new MemoryStream(data), CompressionMode.Decompress);
        using var all = new MemoryStream();
        stream.CopyTo(all);
        return all.ToArray();
    }
}
'@

# Size and pixels of every picture as Windows reads them, so that a mistake up there cannot hide itself.
function Get-Pixels([byte[]]$Icon) {
    foreach ($png in [Icon]::Pictures($Icon)) {
        $decoder = [Windows.Media.Imaging.PngBitmapDecoder]::new([IO.MemoryStream]::new($png), 'PreservePixelFormat', 'OnLoad')
        $frame = $decoder.Frames[0]
        if ($frame.Format -ne [Windows.Media.PixelFormats]::Bgra32) { throw "The pixels are $($frame.Format)." }
        $pixels = [byte[]]::new($frame.PixelWidth * $frame.PixelHeight * 4)
        $frame.CopyPixels($pixels, $frame.PixelWidth * 4, 0)
        "$($frame.PixelWidth)x$($frame.PixelHeight) $([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($pixels)))"
    }
}
# What the list at the beginning says about every picture, except for where it is and how many bytes it has.
function Get-Entries([byte[]]$Icon) {
    for ($at = 6; $at -lt 6 + 16 * [BitConverter]::ToUInt16($Icon, 4); $at += 16) { [Convert]::ToHexString($Icon, $at, 8) }
}

$files = @(Get-ChildItem $folder -Filter *.ico)
[byte[][]]$drawn = foreach ($file in $files) { , [IO.File]::ReadAllBytes($file) }
$smaller = [Icon]::PackAll($drawn)
$packed = for ($i = 0; $i -lt $files.Count; $i++) {
    $file, $old, $new = $files[$i], $drawn[$i], $smaller[$i]
    $pixels = @(Get-Pixels $old)
    if (-not $pixels -or ($pixels -join "`n") -cne (@(Get-Pixels $new) -join "`n")) { throw "$($file.Name) would not look the same any more." }
    if ((@(Get-Entries $old) -join "`n") -cne (@(Get-Entries $new) -join "`n")) { throw "The pictures in $($file.Name) would be called something else." }
    [pscustomobject]@{ File = $file; Data = $new; Name = $file.Name; Pictures = $pixels.Count; Before = $old.Length; After = $new.Length }
}
# Only now, when all of them are known to be good.
$packed | Where-Object { $_.After -lt $_.Before } | ForEach-Object {
    [IO.File]::WriteAllBytes("$($_.File).new", $_.Data)
    Move-Item -LiteralPath "$($_.File).new" $_.File -Force
}
$packed | Select-Object Name, Pictures, Before, After
$before, $after = ($packed | Measure-Object Before -Sum).Sum, ($packed | Measure-Object After -Sum).Sum
"{0} pictures with the same pixels as before: {1:n0} -> {2:n0} bytes, {3:n0} less" -f ($packed | Measure-Object Pictures -Sum).Sum, $before, $after, ($before - $after)
