//! Puts GIF files behind each other that are pieces of the same moving picture.
//!
//! Whoever made a piece did not know what was there before it, so each of them begins with a whole picture, while all others only have what
//! changes. That first one is drawn once more in here, with nothing but what is different from the end of the piece before. Everything else
//! stays as it is, and whoever looks at it sees exactly the same pixels for exactly the same time.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

/// Nothing has been drawn here yet, so whatever was there before can be seen.
const BELOW: u32 = 0;
/// There is nothing at all. All real colors have their highest byte set.
const CLEAR: u32 = 1;

/// What is done with a picture when its time is over: it stays in the first two cases.
const REMOVED: u8 = 2;
const UNDONE: u8 = 3;

fn is_different() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// How many bytes a list of colors has. Their number is a power of two.
fn colors_in(flags: u8) -> usize {
    if flags & 0x80 == 0 { 0 } else { 3 * (2 << (flags & 7)) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

impl Area {
    /// Where its rows are within a picture that is so wide.
    fn rows(self, width: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
        (self.top..self.top + self.height).map(move |y| y * width + self.left..y * width + self.left + self.width)
    }
}

/// Where a picture is in its file.
struct Picture {
    /// Where the block is that belongs to it, and what that says: flags, two bytes with the time, and which color cannot be seen.
    control: Option<(u64, [u8; 4])>,
    at: u64,
    end: u64,
    area: Area,
}

impl Picture {
    fn control(&self) -> [u8; 4] {
        self.control.map_or([0; 4], |(_, control)| control)
    }

    fn disposal(&self) -> u8 {
        self.control()[0] >> 2 & 7
    }
}

/// An unpacked picture.
struct Drawing<'a> {
    area: Area,
    colors: &'a [u8],
    has_own_colors: bool,
    /// The color that cannot be seen.
    hidden: Option<u8>,
    pixels: Vec<u8>,
}

impl<'a> Drawing<'a> {
    /// `None` if anything about it is wrong, because then nobody knows what others make of it.
    fn read(data: &'a [u8], picture: &Picture, global: &'a [u8]) -> Option<Self> {
        let (area, flags) = (picture.area, *data.get(9)?);
        let own = colors_in(flags);
        let (own_colors, packed) = data.get(10..)?.split_at_checked(own)?;
        let colors = if own > 0 { own_colors } else { global };
        let [about, .., hidden] = picture.control();
        let hidden = (about & 1 != 0).then_some(hidden);
        let mut pixels = unpack(packed, area.width * area.height)?;
        let count = colors.len() / 3;
        if count == 0 || count < 256 && pixels.iter().any(|pixel| *pixel as usize >= count && Some(*pixel) != hidden) {
            return None;
        }
        if flags & 0x40 != 0 {
            let stored = pixels.clone();
            let order = [(0, 8), (4, 8), (2, 4), (1, 2)].into_iter().flat_map(|(first, step)| (first..area.height).step_by(step));
            for (row, y) in stored.chunks_exact(area.width).zip(order) {
                pixels[y * area.width..][..area.width].copy_from_slice(row);
            }
        }
        Some(Drawing { area, colors, has_own_colors: own > 0, hidden, pixels })
    }

    /// What each number stands for.
    fn palette(&self) -> [u32; 256] {
        let mut palette = [BELOW; 256];
        for (color, rgb) in palette.iter_mut().zip(self.colors.as_chunks::<3>().0) {
            *color = u32::from_be_bytes([0xFF, rgb[0], rgb[1], rgb[2]]);
        }
        if let Some(hidden) = self.hidden {
            palette[hidden as usize] = BELOW;
        }
        palette
    }

    /// Draws only what is different from `under`. `control` is what has been said about this picture, and its time stays the same.
    fn redrawn(&self, [about, low, high, hidden]: [u8; 4], width: usize, under: &[u32]) -> Vec<u8> {
        let palette = self.palette();
        let is_new = |pixel: u8, under: u32| palette[pixel as usize] != BELOW && palette[pixel as usize] != under;
        let (mut first, mut last) = ((usize::MAX, usize::MAX), (0, 0));
        for (y, (row, pixels)) in self.area.rows(width).zip(self.pixels.chunks_exact(self.area.width)).enumerate() {
            let mut news = pixels.iter().zip(&under[row]).map(|(pixel, under)| is_new(*pixel, *under));
            if let Some(x) = news.position(|is_new| is_new) {
                let mut until = x;
                news.enumerate().filter(|(_, is_new)| *is_new).for_each(|(more, _)| until = x + 1 + more);
                first = (first.0.min(x), first.1.min(y));
                last = (last.0.max(until), y);
            }
        }
        if first.1 == usize::MAX {
            // There still has to be a picture for the time that it takes.
            let dot = Area { left: 0, top: 0, width: 1, height: 1 };
            // Any list of colors will do.
            return write([about | 1, low, high, 0], dot, if self.has_own_colors { self.colors } else { &[] }, 2, &[0]);
        }
        let area = Area { left: self.area.left + first.0, top: self.area.top + first.1, width: last.0 - first.0 + 1, height: last.1 - first.1 + 1 };
        let inner = Area { left: first.0, top: first.1, ..area };
        let mut buf = Vec::with_capacity(area.width * area.height);
        let (mut has_below, mut is_used) = (false, [false; 256]);
        for (own, row) in inner.rows(self.area.width).zip(area.rows(width)) {
            for (&pixel, &below) in self.pixels[own].iter().zip(&under[row]) {
                buf.push(pixel);
                let color = palette[pixel as usize];
                if color == BELOW {
                    has_below = true;
                } else if color != below {
                    is_used[pixel as usize] = true;
                }
            }
        }

        let count = self.colors.len() / 3;
        let own_colors = if self.has_own_colors { self.colors } else { &[] };
        // All numbers have to fit into the first code.
        let bits = |most: usize| most.next_power_of_two().trailing_zeros().max(2);
        // Without leaving out anything in between. That is larger most of the time, but not if every other pixel is another one.
        let whole = (!has_below).then(|| write([about, low, high, hidden], area, own_colors, bits(count), &buf));
        let free = self.hidden.map(usize::from).or_else(|| (0..count).find(|at| !is_used[*at])).or((count < 256).then_some(count));
        let sparse = free.map(|free| {
            let mut at = 0;
            for row in area.rows(width) {
                for &below in &under[row] {
                    if !is_new(buf[at], below) {
                        buf[at] = free as u8;
                    }
                    at += 1;
                }
            }
            let mut more = Vec::new();
            if self.hidden.is_none() && free == count {
                more.reserve_exact(self.colors.len() * 2);
                more.extend_from_slice(self.colors);
                more.resize(self.colors.len() * 2, 0);
            }
            write([about | 1, low, high, free as u8], area, if more.is_empty() { own_colors } else { &more }, bits(count.max(free + 1)), &buf)
        });
        // One of them is always there: if something cannot be seen, there is a color for that.
        whole.into_iter().chain(sparse).min_by_key(Vec::len).unwrap_or_default()
    }
}

/// A picture with everything that belongs to it. `colors` is empty if it uses those of the file.
fn write([about, low, high, hidden]: [u8; 4], area: Area, colors: &[u8], bits: u32, pixels: &[u8]) -> Vec<u8> {
    let mut data = vec![0x21, 0xF9, 4, about, low, high, hidden, 0, 0x2C];
    data.extend([area.left, area.top, area.width, area.height].iter().flat_map(|side| (*side as u16).to_le_bytes()));
    data.push(if colors.is_empty() { 0 } else { 0x80 | ((colors.len() / 3).trailing_zeros() - 1) as u8 });
    data.extend_from_slice(colors);
    pack(pixels, bits, &mut data);
    data
}

// ---- LZW ----

/// No code is longer than twelve bits.
const CODES: usize = 4096;

/// Writes the numbers of colors, all of which have so many bits at most, the way they are stored in a GIF.
fn pack(pixels: &[u8], bits: u32, target: &mut Vec<u8>) {
    /// Twice as many places as codes, so that a free one is never far. Each has the code in front, the pixel behind it, and the code of both.
    const PLACES: usize = CODES * 2;
    const FREE: u32 = u32::MAX;
    let (clear, mut width) = (1u32 << bits, bits + 1);
    let (mut packed, mut waiting, mut held) = (Vec::with_capacity((pixels.len() / 2).max(64)), 0u32, 0);
    let mut put = |code: u32, width: u32| {
        waiting |= code << held;
        held += width;
        while held >= 8 {
            packed.push(waiting as u8);
            waiting >>= 8;
            held -= 8;
        }
    };
    let (mut known, mut next) = (vec![FREE; PLACES], clear + 2);
    put(clear, width);
    let mut pixels = pixels.iter().map(|pixel| *pixel as u32);
    if let Some(mut code) = pixels.next() {
        for pixel in pixels {
            let key = code << 8 | pixel;
            let mut place = (key.wrapping_mul(0x9E37_79B1) >> (32 - PLACES.trailing_zeros())) as usize;
            while known[place] != FREE && known[place] >> 12 != key {
                place = (place + 1) % PLACES;
            }
            if known[place] != FREE {
                code = known[place] & 0xFFF;
                continue;
            }
            put(code, width);
            code = pixel;
            if next == CODES as u32 {
                put(clear, width);
                known.fill(FREE);
                (width, next) = (bits + 1, clear + 2);
            } else {
                known[place] = key << 12 | next;
                // Whoever reads this is always one code behind.
                width += (next == 1 << width) as u32;
                next += 1;
            }
        }
        put(code, width);
        width += (next == 1 << width && width < 12) as u32;
    }
    put(clear + 1, width);
    // Pushes out the last bits.
    put(0, 7);

    target.push(bits as u8);
    for block in packed.chunks(255) {
        target.push(block.len() as u8);
        target.extend_from_slice(block);
    }
    target.push(0);
}

/// The other way round. `None` if there are fewer pixels than that, or if anything else is wrong.
fn unpack(data: &[u8], count: usize) -> Option<Vec<u8>> {
    let (bits, mut data) = data.split_first().filter(|(bits, _)| (1..=8).contains(*bits))?;
    let mut packed = Vec::with_capacity(data.len());
    while let Some((length, rest)) = data.split_first().filter(|(length, _)| **length > 0) {
        let (block, rest) = rest.split_at_checked(*length as usize)?;
        packed.extend_from_slice(block);
        data = rest;
    }

    let clear = 1usize << bits;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(count).ok()?;
    // Each code stands for pixels that are there already: where they begin, and how many they are.
    let (mut known, mut next, mut width) = (vec![(0u32, 0u32); CODES], clear + 2, *bits as u32 + 1);
    let mut last: Option<(u32, u32)> = None;
    let (mut waiting, mut held, mut bytes) = (0u32, 0, packed.iter());
    while pixels.len() < count {
        while held < width {
            waiting |= (*bytes.next()? as u32) << held;
            held += 8;
        }
        let code = waiting as usize & ((1 << width) - 1);
        waiting >>= width;
        held -= width;
        if code == clear {
            (next, width, last) = (clear + 2, *bits as u32 + 1, None);
            continue;
        }
        if code == clear + 1 {
            return None;
        }
        // The one before, and the first pixel of this one, which is where that one ends.
        if let (Some((start, length)), true) = (last, next < CODES) {
            known[next] = (start, length + 1);
            next += 1;
            width += (next == 1 << width && width < 12) as u32;
        }
        let place = pixels.len();
        let length = if code < clear {
            pixels.push(code as u8);
            1
        } else if code < next {
            let (start, length) = (known[code].0 as usize, known[code].1 as usize);
            // Some decoders let pictures have too much, and some do not even look at it.
            let length = length.min(count - place);
            // It may end with its own first pixel.
            let there = length.min(place - start);
            pixels.extend_from_within(start..start + there);
            if there < length {
                pixels.push(pixels[start]);
            }
            length
        } else {
            return None;
        };
        last = Some((place as u32, length as u32));
    }
    Some(pixels)
}

// ---- files ----

/// How a picture looks when everything in a piece has been shown, as far as that piece knows.
struct Canvas {
    pixels: Vec<u32>,
    /// How many of them are [`BELOW`].
    left: usize,
}

impl Canvas {
    fn new(count: usize) -> Option<Self> {
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(count).ok()?;
        pixels.resize(count, BELOW);
        Some(Canvas { pixels, left: count })
    }

    fn put(&mut self, at: usize, color: u32) {
        if color != BELOW && self.pixels[at] == BELOW {
            self.pixels[at] = color;
            self.left -= 1;
        }
    }

    /// Fills in what was there before this piece, which is nothing for the first one. `None` if nobody knows.
    fn over(mut self, under: Option<Vec<u32>>, is_first: bool) -> Option<Vec<u32>> {
        if self.left > 0 {
            let under = if is_first { None } else { Some(under?) };
            for (at, pixel) in self.pixels.iter_mut().enumerate().filter(|(_, pixel)| **pixel == BELOW) {
                *pixel = under.as_ref().map_or(CLEAR, |under| under[at]);
            }
        }
        Some(self.pixels)
    }
}

struct Piece<R> {
    file: BufReader<R>,
    /// The size and the colors.
    head: Vec<u8>,
    size: (usize, usize),
    /// Behind what only the first piece has to say, like how often it is shown.
    start: u64,
    end: u64,
    pictures: Vec<Picture>,
}

impl<R: Read + Seek> Piece<R> {
    fn open(file: R) -> io::Result<Self> {
        fn take<const N: usize>(file: &mut impl Read) -> io::Result<[u8; N]> {
            let mut data = [0; N];
            file.read_exact(&mut data).map(|()| data)
        }
        /// Behind all the small blocks with their lengths in front of them.
        fn skip(file: &mut BufReader<impl Read + Seek>) -> io::Result<()> {
            loop {
                match take::<1>(file)? {
                    [0] => return Ok(()),
                    [length] => file.seek_relative(length as i64)?,
                }
            }
        }
        let number = |low: u8, high: u8| u16::from_le_bytes([low, high]) as usize;
        let mut file = BufReader::with_capacity(1 << 16, file);
        let mut head = take::<13>(&mut file)?.to_vec();
        if !head.starts_with(b"GIF8") {
            return Err(is_different());
        }
        let size = (number(head[6], head[7]), number(head[8], head[9]));
        head.resize(13 + colors_in(head[10]), 0);
        file.read_exact(&mut head[13..])?;

        let (mut start, mut control, mut pictures) = (None, None, Vec::new());
        loop {
            let at = file.stream_position()?;
            match take::<1>(&mut file)? {
                [0x21] => match take::<1>(&mut file)? {
                    [0xF9] => {
                        let [length, data @ ..] = take::<5>(&mut file)?;
                        // Nobody knows what the others would mean.
                        if length != 4 || data[0] >> 2 & 7 > UNDONE {
                            return Err(is_different());
                        }
                        start.get_or_insert(at);
                        control = Some((at, data));
                        skip(&mut file)?;
                    }
                    // Text that is drawn over the picture, which hardly anybody shows.
                    [1] => return Err(is_different()),
                    _ => skip(&mut file)?,
                },
                [0x2C] => {
                    start.get_or_insert(at);
                    let [a, b, c, d, e, f, g, h, flags] = take::<9>(&mut file)?;
                    let area = Area { left: number(a, b), top: number(c, d), width: number(e, f), height: number(g, h) };
                    if area.width == 0 || area.height == 0 || area.left + area.width > size.0 || area.top + area.height > size.1 {
                        return Err(is_different());
                    }
                    file.seek_relative(colors_in(flags) as i64 + 1)?;
                    skip(&mut file)?;
                    pictures.push(Picture { control: control.take(), at, end: file.stream_position()?, area });
                }
                [0x3B] => return Ok(Piece { file, head, size, start: start.unwrap_or(at), end: at, pictures }),
                _ => return Err(is_different()),
            }
        }
    }

    /// Goes from the last picture to the first one, and only as long as there are pixels of which nobody knows yet what they look like at the
    /// end. What is removed or undone after it has been shown does not even have to be unpacked.
    fn canvas(&mut self) -> Option<Canvas> {
        let (width, height) = self.size;
        let (mut canvas, mut data) = (Canvas::new(width * height)?, Vec::new());
        for picture in self.pictures.iter().rev() {
            if canvas.left == 0 {
                break;
            }
            match picture.disposal() {
                UNDONE => {}
                REMOVED => picture.area.rows(width).flatten().for_each(|at| canvas.put(at, CLEAR)),
                _ => {
                    read(&mut self.file, picture, &mut data).ok()?;
                    let drawing = Drawing::read(&data, picture, &self.head[13..])?;
                    let palette = drawing.palette();
                    let places = picture.area.rows(width).flatten();
                    places.zip(&drawing.pixels).for_each(|(at, pixel)| canvas.put(at, palette[*pixel as usize]));
                }
            }
        }
        Some(canvas)
    }

    /// The first picture, if it gets smaller by leaving out what is there already. `None` if it has to stay as it is.
    fn first(&mut self, under: &[u32]) -> Option<Vec<u8>> {
        let (picture, mut data) = (self.pictures.first()?, Vec::new());
        let (at, control) = picture.control?;
        // If it does not stay, something else than what it has drawn may go away with it.
        if picture.disposal() >= REMOVED || at + 8 != picture.at {
            return None;
        }
        read(&mut self.file, picture, &mut data).ok()?;
        let new = Drawing::read(&data, picture, &self.head[13..])?.redrawn(control, self.size.0, under);
        ((new.len() as u64) < picture.end - at).then_some(new)
    }

    fn copy(&mut self, from: u64, to: u64, target: &mut impl Write) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(from))?;
        let mut left = to - from;
        while left > 0 {
            let data = self.file.fill_buf()?;
            let count = (data.len() as u64).min(left) as usize;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            target.write_all(&data[..count])?;
            self.file.consume(count);
            left -= count as u64;
        }
        Ok(())
    }
}

fn read(file: &mut BufReader<impl Read + Seek>, picture: &Picture, data: &mut Vec<u8>) -> io::Result<()> {
    file.seek(SeekFrom::Start(picture.at))?;
    data.resize((picture.end - picture.at) as usize, 0);
    file.read_exact(data)
}

/// Puts GIF files behind each other that have the same size and the same colors. Returns how many pictures there are.
pub fn join_gifs(paths: &[PathBuf], target: &mut File) -> io::Result<usize> {
    join(paths.iter().map(File::open).collect::<io::Result<_>>()?, target)
}

fn join<R: Read + Seek + Send>(files: Vec<R>, target: &mut impl Write) -> io::Result<usize> {
    // Unpacking takes the longest, and no piece needs another one for that.
    let pieces = std::thread::scope(|scope| {
        let count = files.len();
        let look = move |at: usize, file: R| {
            let mut piece = Piece::open(file)?;
            // Nothing comes after the last one.
            let canvas = if at + 1 < count { piece.canvas() } else { None };
            io::Result::Ok((piece, canvas))
        };
        let workers = files.into_iter().enumerate().map(|(at, file)| std::thread::Builder::new().spawn_scoped(scope, move || look(at, file))).collect::<io::Result<Vec<_>>>()?;
        workers.into_iter().map(|worker| worker.join().unwrap_or_else(|_| Err(is_different()))).collect::<io::Result<Vec<_>>>()
    })?;
    if pieces.windows(2).any(|pair| pair[0].0.head != pair[1].0.head) {
        return Err(is_different());
    }
    let (mut under, mut count) = (None, 0);
    for (at, (mut piece, canvas)) in pieces.into_iter().enumerate() {
        count += piece.pictures.len();
        let mut from = if at == 0 { 0 } else { piece.start };
        if let Some(first) = under.as_deref().and_then(|under| piece.first(under)) {
            let (place, end) = (piece.pictures[0].at - 8, piece.pictures[0].end);
            piece.copy(from, place, target)?;
            target.write_all(&first)?;
            from = end;
        }
        piece.copy(from, piece.end, target)?;
        under = canvas.and_then(|canvas| canvas.over(under, at == 0));
    }
    target.write_all(&[0x3B])?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Cursor;

    #[derive(Clone)]
    struct Shot {
        area: Area,
        pixels: Vec<u8>,
        disposal: u8,
        time: u16,
        hidden: Option<u8>,
        colors: Vec<u8>,
        is_interlaced: bool,
    }

    impl Shot {
        fn new(left: usize, top: usize, width: usize, height: usize, pixels: Vec<u8>) -> Shot {
            assert_eq!(pixels.len(), width * height);
            Shot { area: Area { left, top, width, height }, pixels, disposal: 1, time: 7, hidden: None, colors: Vec::new(), is_interlaced: false }
        }

        fn bytes(&self, global: &[u8]) -> Vec<u8> {
            let count = if self.colors.is_empty() { global.len() } else { self.colors.len() } / 3;
            let bits = count.max(self.hidden.map_or(0, |hidden| hidden as usize + 1)).next_power_of_two().trailing_zeros().max(2);
            let [low, high] = self.time.to_le_bytes();
            let (width, mut pixels) = (self.area.width, self.pixels.clone());
            if self.is_interlaced {
                let rows = |first: usize, step| (first..self.area.height).step_by(step);
                pixels = rows(0, 8).chain(rows(4, 8)).chain(rows(2, 4)).chain(rows(1, 2)).flat_map(|y| self.pixels[y * width..][..width].to_vec()).collect();
            }
            let mut data = write([self.disposal << 2 | self.hidden.is_some() as u8, low, high, self.hidden.unwrap_or(0)], self.area, &self.colors, bits, &pixels);
            data[17] |= (self.is_interlaced as u8) << 6;
            data
        }
    }

    /// Colors that are all different.
    fn colors(count: usize) -> Vec<u8> {
        (0..count).flat_map(|at| [at as u8, 255 - at as u8, (at * 37) as u8]).collect()
    }

    fn gif(size: (u16, u16), global: &[u8], shots: &[Shot]) -> Vec<u8> {
        let mut file = b"GIF89a".to_vec();
        file.extend([size.0.to_le_bytes(), size.1.to_le_bytes()].concat());
        file.extend([if global.is_empty() { 0 } else { 0x80 | ((global.len() / 3).trailing_zeros() - 1) as u8 }, 0, 0]);
        file.extend(global);
        file.extend(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\0\0\0");
        shots.iter().for_each(|shot| file.extend(shot.bytes(global)));
        file.push(0x3B);
        file
    }

    /// The pixels of every picture and its time. Goes forwards and does everything that it is told, unlike what is tested here.
    fn shown(file: &[u8]) -> Vec<(Vec<u32>, u16)> {
        let number = |at: usize| u16::from_le_bytes([file[at], file[at + 1]]) as usize;
        let (width, height) = (number(6), number(8));
        let global = &file[13..13 + colors_in(file[10])];
        let (mut screen, mut all, mut at, mut control) = (vec![0u32; width * height], Vec::new(), 13 + global.len(), [0; 4]);
        loop {
            let mut behind = match file[at] {
                0x21 => {
                    if file[at + 1] == 0xF9 {
                        control = file[at + 3..at + 7].try_into().unwrap();
                    }
                    at + 2
                }
                0x2C => at + 11 + colors_in(file[at + 9]),
                end => {
                    assert!(end == 0x3B && at + 1 == file.len());
                    return all;
                }
            };
            while file[behind] != 0 {
                behind += 1 + file[behind] as usize;
            }
            if file[at] == 0x2C {
                let (left, top, columns, rows, flags) = (number(at + 1), number(at + 3), number(at + 5), number(at + 7), file[at + 9]);
                let own = &file[at + 10..][..colors_in(flags)];
                let colors = if own.is_empty() { global } else { own };
                let pixels = unpack(&file[at + 10 + own.len()..], columns * rows).unwrap();
                let order: Vec<usize> = if flags & 0x40 == 0 { (0..rows).collect() } else { [(0, 8), (4, 8), (2, 4), (1, 2)].into_iter().flat_map(|(first, step)| (first..rows).step_by(step)).collect() };
                let before = screen.clone();
                for (row, y) in order.into_iter().enumerate() {
                    for x in 0..columns {
                        let pixel = pixels[row * columns + x];
                        if control[0] & 1 == 0 || pixel != control[3] {
                            let rgb = &colors[pixel as usize * 3..][..3];
                            screen[(top + y) * width + left + x] = u32::from_be_bytes([0xFF, rgb[0], rgb[1], rgb[2]]);
                        }
                    }
                }
                all.push((screen.clone(), u16::from_le_bytes([control[1], control[2]])));
                match control[0] >> 2 & 7 {
                    2 => (top..top + rows).for_each(|y| screen[y * width + left..][..columns].fill(0)),
                    3 => screen = before,
                    _ => {}
                }
                control = [0; 4];
            }
            at = behind + 1;
        }
    }

    /// What Windows makes of it.
    fn shown_by_windows(file: &[u8]) -> Vec<(Vec<u32>, u16)> {
        let _thread = crate::decode::ImagingThread::new();
        let decoded = crate::decode::decode(file, crate::loader::Detail::Full).unwrap();
        decoded.frames.into_iter().map(|(pixels, seconds)| (pixels.data.as_chunks::<4>().0.iter().map(|pixel| u32::from_le_bytes(*pixel)).collect(), (seconds * 100.0).round() as u16)).collect()
    }

    /// Joins them, looks whether everything is the same as if nothing had been drawn once more, and returns both files: that one and the new one.
    fn joined(size: (u16, u16), global: &[u8], pieces: &[Vec<Shot>]) -> (Vec<u8>, Vec<u8>) {
        let (files, mut new) = (pieces.iter().map(|shots| Cursor::new(gif(size, global, shots))).collect(), Vec::new());
        assert_eq!(join(files, &mut new).unwrap(), pieces.iter().map(Vec::len).sum::<usize>());
        let plain = gif(size, global, &pieces.concat());
        assert!(new.len() <= plain.len() && shown(&new) == shown(&plain));
        (plain, new)
    }

    /// Always the same numbers, which do not look like it.
    struct Dice(u32);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) as usize % sides
        }

        fn pixels(&mut self, count: usize, sides: usize) -> Vec<u8> {
            (0..count).map(|_| self.roll(sides) as u8).collect()
        }
    }

    #[test]
    fn packed_pixels_come_back() {
        // An example that is in many descriptions of the format.
        let rows = ["1111122222", "1111122222", "1111122222", "1110000222", "1110000222", "2220000111", "2220000111", "2222211111", "2222211111", "2222211111"];
        let pixels: Vec<u8> = rows.concat().bytes().map(|digit| digit - b'0').collect();
        let packed = b"\x02\x16\x8C\x2D\x99\x87\x2A\x1C\xDC\x33\xA0\x02\x75\xEC\x95\xFA\xA8\xDE\x60\x8C\x04\x91\x4C\x01\0";
        let mut data = Vec::new();
        pack(&pixels, 2, &mut data);
        assert_eq!(data, packed);
        assert_eq!(unpack(packed, 100), Some(pixels));

        let mut dice = Dice(1);
        for bits in 2..=8 {
            // So that it ends near every place where codes get longer, and often enough begins anew.
            for count in (1..80).chain([250, 255, 256, 257, 1000, 4000, 30_000, 70_000]) {
                for sides in [1, 2, 1 << bits] {
                    let pixels = dice.pixels(count, sides);
                    let mut data = Vec::new();
                    pack(&pixels, bits, &mut data);
                    assert!(unpack(&data, count) == Some(pixels), "{bits} {count} {sides}");
                    assert!(unpack(&data, count + 1).is_none() && unpack(&data[..data.len() / 2], count).is_none());
                }
            }
        }
        // The last code is the end, and it is exactly as long as others expect it, although nobody has to read that far.
        for count in 1..3000 {
            let mut data = Vec::new();
            pack(&dice.pixels(count, 4), 2, &mut data);
            assert!(ends_well(&data), "{count}");
        }
        for broken in [&b""[..], b"\x02", b"\x02\x00", b"\x09\x01\x00\x00", b"\x02\x05\x00", b"\x02\x01\xFF\x00", b"\x02\x01\x3C\x00"] {
            assert_eq!(unpack(broken, 9), None, "{broken:?}");
        }
    }

    /// Only looks at how long the codes are.
    fn ends_well(data: &[u8]) -> bool {
        let packed: Vec<u8> = data[1..data.len() - 1].chunks(256).flat_map(|block| block[1..].to_vec()).collect();
        let bit = |at: usize| (packed[at / 8] >> (at % 8) & 1) as usize;
        let (mut at, mut width, mut next, mut is_first) = (0, 3, 6, true);
        while at + width <= packed.len() * 8 {
            let code = (0..width).map(|more| bit(at + more) << more).sum::<usize>();
            at += width;
            match code {
                4 => (width, next, is_first) = (3, 6, true),
                5 => return packed.len() * 8 - at < 8,
                _ if is_first => is_first = false,
                _ if next < 4096 => {
                    next += 1;
                    width += (next == 1 << width && width < 12) as usize;
                }
                _ => {}
            }
        }
        false
    }

    #[test]
    fn the_end_of_a_piece_is_known() {
        let canvas = |global: &[u8], shots: &[Shot]| Piece::open(Cursor::new(gif((3, 1), global, shots))).unwrap().canvas().unwrap().pixels;
        let global = colors(4);
        let color = |at: u8| u32::from_be_bytes([0xFF, at, 255 - at, (at as usize * 37) as u8]);
        let all = Shot::new(0, 0, 3, 1, vec![1, 1, 1]);
        let two = |disposal| Shot { disposal, hidden: Some(0), ..Shot::new(1, 0, 2, 1, vec![2, 0]) };
        // Both of the first two stay.
        for disposal in [0, 1] {
            assert_eq!(canvas(&global, &[all.clone(), two(disposal)]), [color(1), color(2), color(1)]);
        }
        // All of it goes away, also where nothing could be seen.
        assert_eq!(canvas(&global, &[all.clone(), two(2)]), [color(1), CLEAR, CLEAR]);
        assert_eq!(canvas(&global, &[all.clone(), two(3)]), [color(1); 3]);
        assert_eq!(canvas(&global, &[all.clone(), two(2), Shot::new(1, 0, 1, 1, vec![3])]), [color(1), color(3), CLEAR]);
        // What a piece does not draw is what was there before.
        assert_eq!(canvas(&global, &[two(1)]), [BELOW, color(2), BELOW]);
        assert_eq!(canvas(&global, &[two(3)]), [BELOW; 3]);
        // Its own colors are only for one picture.
        let own = Shot { colors: vec![9, 8, 7, 6, 5, 4], ..Shot::new(0, 0, 1, 1, vec![1]) };
        assert_eq!(canvas(&global, &[all.clone(), own.clone()]), [0xFF06_0504, color(1), color(1)]);
        assert_eq!(canvas(&[], &[own]), [0xFF06_0504, BELOW, BELOW]);
    }

    /// Dots that stay where they are, in front of which something moves. Every piece begins with a whole picture. Also the same made at once.
    fn sprite(count: usize, each: usize) -> (Vec<Vec<Shot>>, Vec<Shot>) {
        const SIZE: (usize, usize) = (160, 90);
        let background = Dice(5).pixels(SIZE.0 * SIZE.1, 200);
        let picture = |at: usize| {
            let mut pixels = background.clone();
            (0..12).for_each(|y| pixels[(20 + y) * SIZE.0 + at * 3..][..12].fill(201));
            pixels
        };
        let whole = |at: usize| Shot { hidden: Some(255), time: 3 + at as u16, ..Shot::new(0, 0, SIZE.0, SIZE.1, picture(at)) };
        let part = |at: usize| {
            let (old, new, area) = (picture(at - 1), picture(at), Area { left: at * 3 - 3, top: 20, width: 15, height: 12 });
            let pixels = area.rows(SIZE.0).flatten().map(|place| if old[place] == new[place] { 255 } else { new[place] }).collect();
            Shot { area, pixels, ..whole(at) }
        };
        let pieces = (0..count).map(|piece| (piece * each..(piece + 1) * each).map(|at| if at % each == 0 { whole(at) } else { part(at) }).collect()).collect();
        (pieces, (0..count * each).map(|at| if at == 0 { whole(at) } else { part(at) }).collect())
    }

    #[test]
    fn pieces_take_no_more_room_than_the_whole() {
        for count in [4, 8] {
            let (pieces, whole) = sprite(count, 5);
            let global = colors(256);
            let (plain, new) = joined((160, 90), &global, &pieces);
            let once = gif((160, 90), &global, &whole);
            println!("{count} pieces: {} bytes as they are, {} now, {} in one go", plain.len(), new.len(), once.len());
            // It may even be a little smaller, because nothing else tries whether it is better not to leave anything out.
            assert!(new.len() <= once.len() && shown(&new) == shown(&once) && new.len() * count * 3 / 4 < plain.len());
            assert!(shown_by_windows(&new) == shown_by_windows(&plain) && shown_by_windows(&new) == shown(&new));
        }
    }

    #[test]
    fn nothing_new_is_a_single_pixel() {
        let pixels = Dice(3).pixels(64 * 64, 16);
        for (global, own) in [(colors(16), vec![]), (vec![], colors(16)), (colors(4), colors(16))] {
            for hidden in [None, Some(15)] {
                let shot = |time| Shot { time, hidden, colors: own.clone(), ..Shot::new(0, 0, 64, 64, pixels.clone()) };
                let moved = Shot { time: 11, colors: own.clone(), ..Shot::new(9, 9, 2, 2, vec![1, 2, 3, 4]) };
                let back = Shot { time: 12, colors: own.clone(), ..Shot::new(9, 9, 2, 2, [9, 10].iter().flat_map(|y| pixels[y * 64 + 9..][..2].to_vec()).collect()) };
                // A piece of which every picture is hidden somewhere still has its own time.
                let (plain, new) = joined((64, 64), &global, &[vec![shot(3), moved.clone(), back.clone()], vec![shot(1234), moved.clone()], vec![moved.clone()]]);
                assert_eq!(shown(&new).iter().map(|(_, time)| *time).collect::<Vec<_>>(), [3, 11, 12, 1234, 11, 11]);
                let dot = [&b"\x21\xF9\x04\x05\xD2\x04\0\0\x2C\0\0\0\0\x01\0\x01\0"[..], &[if own.is_empty() { 0 } else { 0x83 }], &own, b"\x02\x02\x44\x01\0"].concat();
                assert!(new.windows(dot.len()).any(|data| data == dot) && new.len() < plain.len() - 1000);
                assert!(shown_by_windows(&new) == shown(&plain));
            }
        }
    }

    #[test]
    fn colors_that_cannot_be_seen_are_found() {
        let mut dice = Dice(8);
        // So many colors, as many of them where something changes, and the color that is used for what does not.
        for (count, used, free) in [(4, 4, Some(4)), (4, 3, Some(3)), (256, 255, Some(255)), (256, 256, None)] {
            let old: Vec<u8> = (0..120 * 120).map(|_| dice.roll(count) as u8).collect();
            let mut new = old.clone();
            // Changes a frame around the middle, which stays as it is.
            for at in (0..120 * 120).filter(|at| (at % 120).clamp(5, 110) == at % 120 && (at / 120).clamp(5, 110) == at / 120) {
                let is_edge = [at % 120, at / 120].iter().any(|side| !(10..106).contains(side));
                if is_edge {
                    new[at] = (0..).map(|more| ((at + more) % used) as u8).find(|pixel| *pixel != old[at]).unwrap();
                }
            }
            let whole = |pixels: &[u8]| Shot::new(0, 0, 120, 120, pixels.to_vec());
            let after = Shot::new(50, 2, 30, 30, dice.pixels(900, count));
            let first = |file: &[u8]| {
                let at = file.windows(4).enumerate().filter(|(_, data)| data == b"\x21\xF9\x04\x04" || data == b"\x21\xF9\x04\x05").nth(1).unwrap().0;
                (file[at + 3] & 1 != 0).then_some(file[at + 6])
            };
            let (plain, joined) = joined((120, 120), &colors(count), &[vec![whole(&old)], vec![whole(&new), after]]);
            assert!(joined.len() < plain.len() && first(&joined) == free, "{count} {used}: {} {}", plain.len(), joined.len());
            assert!(shown_by_windows(&joined) == shown(&plain));
        }
        // With all colors in use and everything changed, there is nothing to win.
        let pixels = dice.pixels(64 * 64, 256);
        let other = pixels.iter().map(|pixel| pixel.wrapping_add(1)).collect();
        let (plain, new) = joined((64, 64), &colors(256), &[vec![Shot::new(0, 0, 64, 64, pixels)], vec![Shot::new(0, 0, 64, 64, other)]]);
        assert!(new == plain);
    }

    #[test]
    fn what_goes_away_stays_as_it_is() {
        let pixels = Dice(4).pixels(32 * 32, 15);
        for disposal in 0..=3 {
            let whole = Shot { hidden: Some(15), ..Shot::new(0, 0, 32, 32, pixels.clone()) };
            let after = Shot { hidden: Some(15), ..Shot::new(3, 3, 2, 2, vec![1, 15, 15, 2]) };
            let (plain, new) = joined((32, 32), &colors(16), &[vec![whole.clone()], vec![Shot { disposal, ..whole }, after.clone(), after]]);
            assert_eq!(new == plain, disposal > 1, "{disposal}");
            assert!(shown_by_windows(&new) == shown(&plain));
        }
        // Nobody knows what these mean, or what is outside. A single ffmpeg makes it then.
        for shot in [Shot { disposal: 4, ..Shot::new(0, 0, 1, 1, vec![0]) }, Shot::new(32, 0, 1, 1, vec![0]), Shot::new(0, 0, 0, 1, vec![])] {
            assert!(join(vec![Cursor::new(gif((32, 32), &colors(2), &[shot]))], &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn whatever_comes_looks_the_same() {
        let (mut dice, mut smaller) = (Dice(2027), 0);
        for round in 0..300 {
            let size = (1 + dice.roll(24), 1 + dice.roll(24));
            let global = if dice.roll(5) == 0 { Vec::new() } else { colors(2 << dice.roll(8)) };
            let mut shot = |is_first: bool| {
                let is_whole = is_first && dice.roll(4) > 0;
                let (left, top) = if is_whole { (0, 0) } else { (dice.roll(size.0), dice.roll(size.1)) };
                let (width, height) = if is_whole { size } else { (1 + dice.roll(size.0 - left), 1 + dice.roll(size.1 - top)) };
                let own = if global.is_empty() || dice.roll(4) == 0 { colors(2 << dice.roll(8)) } else { Vec::new() };
                let count = if own.is_empty() { global.len() } else { own.len() } / 3;
                // With few colors, there is much that does not change.
                let sides = if dice.roll(2) == 0 { count } else { 2 };
                let hidden = (dice.roll(2) == 0).then(|| dice.roll(sides) as u8);
                let disposal = if dice.roll(2) == 0 { 1 } else { dice.roll(4) as u8 };
                Shot { disposal, time: dice.roll(500) as u16, hidden, colors: own, is_interlaced: dice.roll(4) == 0, ..Shot::new(left, top, width, height, dice.pixels(width * height, sides)) }
            };
            let pieces: Vec<Vec<Shot>> = (0..2 + round % 4).map(|piece| (0..1 + (round + piece) % 5).map(|at| shot(at == 0)).collect()).collect();
            let (plain, new) = joined((size.0 as u16, size.1 as u16), &global, &pieces);
            smaller += (new.len() < plain.len()) as usize;
        }
        assert!(smaller > 100, "{smaller}");
    }
}
