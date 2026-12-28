"""Compares two folders of PNG files, for example the pictures of the windows before and after a change.

    python scripts/dev/diff-shots.py <before> <after> [--max-diff N] [--out <folder>] [--quiet]

Files belong together if they have the same path below their folder. For each of them it says whether it is the same, or how many
pixels are different and by how much at most (0 to 255, in any of red, green, blue and alpha). With --out, there is a picture for
each file that is different: the old one in gray, with everything that has changed in magenta.

The exit code is 0 if no file is missing in <after> and nothing differs by more than N (usually 0), 1 if not, and 2 if there was
nothing to compare. Files that are only in <after> are listed, but they are no mistake.

It only needs Python itself.
"""

import argparse
import os
import struct
import sys
import zlib
from array import array
from concurrent.futures import ProcessPoolExecutor
from itertools import accumulate
from pathlib import Path

SIGNATURE = b"\x89PNG\r\n\x1a\n"
CHANNELS = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}
# The bytes of a changed pixel in the picture that shows them.
MARK = b"\xff\x00\xff\xff"


def add_bytes(a, b):
    """Every byte on its own, without carrying anything over to the next one."""
    size = len(a)
    low, high = int.from_bytes(b"\x7f" * size, "little"), int.from_bytes(b"\x80" * size, "little")
    a, b = int.from_bytes(a, "little"), int.from_bytes(b, "little")
    return (((a & low) + (b & low)) ^ ((a ^ b) & high)).to_bytes(size, "little")


def unfilter(kind, line, above, step):
    """A row of a PNG file as it was before it was filtered."""
    if kind == 0:
        return line
    if kind == 1:
        row = bytearray(len(line))
        for channel in range(step):
            sums = array("Q", accumulate(line[channel::step]))
            if sys.byteorder == "big":
                sums.byteswap()
            row[channel::step] = sums.tobytes()[::8]
        return bytes(row)
    if kind == 2:
        return add_bytes(line, above)
    row = bytearray(line)
    if kind == 3:
        for i in range(step):
            row[i] = (line[i] + (above[i] >> 1)) & 255
        for i in range(step, len(row)):
            row[i] = (line[i] + ((row[i - step] + above[i]) >> 1)) & 255
        return bytes(row)
    if kind == 4:
        for channel in range(step):
            left = corner = 0
            values = []
            for value, up in zip(line[channel::step], above[channel::step]):
                a, b = up - corner, left - corner
                c = abs(a + b)
                a, b = abs(a), abs(b)
                left = (value + (left if a <= b and a <= c else up if b <= c else corner)) & 255
                corner = up
                values.append(left)
            row[channel::step] = bytes(values)
        return bytes(row)
    raise ValueError(f"unknown filter {kind}")


def read_png(data):
    """Width, height, and the rows as RGBA."""
    if not data.startswith(SIGNATURE):
        raise ValueError("no PNG file")
    at, packed, head, palette, clear = 8, [], None, b"", b""
    while at + 12 <= len(data):
        (size,), kind = struct.unpack_from(">I", data, at), data[at + 4 : at + 8]
        body = data[at + 8 : at + 8 + size]
        if len(body) != size or at + 12 + size > len(data) or zlib.crc32(kind + body) != struct.unpack_from(">I", data, at + 8 + size)[0]:
            raise ValueError("damaged")
        if kind == b"IHDR":
            head = struct.unpack(">IIBBBBB", body)
        elif kind == b"PLTE":
            palette = body
        elif kind == b"tRNS":
            clear = body
        elif kind == b"IDAT":
            packed.append(body)
        elif kind == b"IEND":
            break
        at += 12 + size
    if head is None:
        raise ValueError("damaged")
    width, height, depth, color, _, _, interlaced = head
    if depth != 8 or interlaced or color not in CHANNELS or clear and color != 3:
        raise ValueError(f"a kind of PNG file that this cannot read (depth {depth}, color {color}, interlaced {interlaced})")
    step = CHANNELS[color]
    stride = width * step
    raw = zlib.decompress(b"".join(packed))
    if len(raw) != (stride + 1) * height:
        raise ValueError("damaged")
    rows, above = [], bytes(stride)
    for y in range(height):
        start = y * (stride + 1)
        above = unfilter(raw[start], raw[start + 1 : start + 1 + stride], above, step)
        rows.append(above)
    return width, height, [to_rgba(row, color, palette, clear) for row in rows]


def to_rgba(row, color, palette, clear):
    if color == 6:
        return row
    count = len(row) // CHANNELS[color]
    out = bytearray(b"\xff" * (count * 4))
    if color == 3:
        tables = [bytes(palette[channel::3]).ljust(256, b"\0") for channel in range(3)] + [clear.ljust(256, b"\xff")]
        for channel, table in enumerate(tables):
            out[channel::4] = row.translate(table)
    elif color == 2:
        for channel in range(3):
            out[channel::4] = row[channel::3]
    else:
        step = CHANNELS[color]
        for channel in range(3):
            out[channel::4] = row[::step]
        if color == 4:
            out[3::4] = row[1::2]
    return bytes(out)


def write_png(path, width, height, rows):
    def part(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    packed = zlib.compress(b"".join(b"\0" + row for row in rows), 1)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(SIGNATURE + part(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)) + part(b"IDAT", packed) + part(b"IEND", b""))


def faint(row):
    """In gray and much lighter, so that the marks stand out on dark windows as well."""
    gray = bytes((r * 2 + g * 5 + b) // 8 // 3 + 150 for r, g, b in zip(row[0::4], row[1::4], row[2::4]))
    out = bytearray(b"\xff" * len(row))
    for channel in range(3):
        out[channel::4] = gray
    return out


def compare(job):
    """What is to be said about two files: the path, how many pixels differ and by how much, and what is wrong with them."""
    name, before, after, out = job
    try:
        old, new = Path(before, name).read_bytes(), Path(after, name).read_bytes()
        if old == new:
            # Whatever is in there, but it has to be a picture.
            return name, 0, 0, None if old.startswith(SIGNATURE) else "no PNG file"
        width, height, rows = read_png(old)
        new_width, new_height, new_rows = read_png(new)
        if (width, height) != (new_width, new_height):
            return name, 0, 0, f"{width}x{height} has become {new_width}x{new_height}"
        changed, most, marks = 0, 0, []
        for y, (a, b) in enumerate(zip(rows, new_rows)):
            if a == b:
                continue
            most = max(most, max(abs(p - q) for p, q in zip(a, b)))
            one, two = memoryview(a).cast("I"), memoryview(b).cast("I")
            found = [x for x in range(width) if one[x] != two[x]]
            changed += len(found)
            marks.append((y, found))
        if out and changed:
            shown = [faint(row) for row in rows]
            for y, found in marks:
                for x in found:
                    shown[y][x * 4 : x * 4 + 4] = MARK
            write_png(Path(out, name), width, height, shown)
        return name, changed, most, None
    except (ValueError, OSError, zlib.error, struct.error) as error:
        return name, 0, 0, str(error)


def pictures(folder):
    return {path.relative_to(folder).as_posix() for path in Path(folder).rglob("*") if path.suffix.lower() == ".png" and path.is_file()}


def main():
    parser = argparse.ArgumentParser(description="Compares two folders of PNG files.")
    parser.add_argument("before")
    parser.add_argument("after")
    parser.add_argument("--max-diff", type=int, default=0, metavar="N", help="how much red, green, blue or alpha of a pixel may differ (0 to 255, usually 0)")
    parser.add_argument("--out", metavar="FOLDER", help="where to put a picture for each file that is different")
    parser.add_argument("--quiet", action="store_true", help="say nothing about files that are the same")
    options = parser.parse_args()
    # The names of the files are not only in English, and the output may go into a file.
    sys.stdout.reconfigure(encoding="utf-8")
    for folder in (options.before, options.after):
        if not Path(folder).is_dir():
            print(f"{folder} is no folder")
            return 2
    old, new = pictures(options.before), pictures(options.after)
    both = sorted(old & new)
    jobs = [(name, options.before, options.after, options.out) for name in both]
    same = tolerated = failed = 0
    with ProcessPoolExecutor(max(1, min((os.cpu_count() or 2) // 2, len(jobs)))) as pool:
        for name, changed, most, trouble in pool.map(compare, jobs, chunksize=max(1, min(8, len(jobs) // 32))):
            if trouble:
                failed += 1
                print(f"FAILED   {name}: {trouble}")
            elif not changed:
                same += 1
                if not options.quiet:
                    print(f"same     {name}")
            else:
                is_fine = most <= options.max_diff
                tolerated, failed = tolerated + is_fine, failed + (not is_fine)
                print(f"{'close' if is_fine else 'CHANGED':<8} {name}: {changed} pixels, at most by {most}")
    missing, extra = sorted(old - new), sorted(new - old)
    for name in missing:
        print(f"MISSING  {name}")
    for name in extra:
        print(f"extra    {name}")
    print(f"{len(both)} compared: {same} same, {tolerated} close enough, {failed} different; {len(missing)} missing, {len(extra)} extra")
    if not old:
        print("There was nothing to compare.")
        return 2
    return 1 if failed or missing else 0


if __name__ == "__main__":
    sys.exit(main())
