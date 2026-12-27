//! Where the items of an archive lie. Those that are neither compressed nor encrypted can be read right from its file, at any
//! position and without writing anything somewhere else. Ordinary files in a ZIP archive can also be unpacked without 7-Zip:
//! the stored ones always, and the deflated ones if there is a [`crate::codec`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::archive::{ArchiveInfo, Item, SourceReader};
use crate::codec::{Codec, Inflater};
use crate::crc::Crc;
use crate::error::{Error, Result};
use crate::sevenzip::{op_result, S_OK};
use crate::streams::{lock, Failure, ReadAt};
use crate::util;
use crate::zipnames::Directory;

/// Where the bytes of an item lie.
pub struct Raw {
    /// The archive. Files that it was only cut into follow each other here, and of a compressed TAR archive, this is what was
    /// unpacked to list it.
    pub source: Arc<dyn ReadAt>,
    pub offset: u64,
    pub size: u64,
}

impl ArchiveInfo {
    /// Position and length of an item in the archive, if it lies there as it is.
    pub fn raw_span(&self, index: u32) -> Option<(u64, u64)> {
        self.raw(index).map(|raw| (raw.offset, raw.size))
    }

    /// The same, going only by the list. That takes no time, so it can be asked whenever something is drawn, and it is wrong
    /// only about archives with something unusual in them.
    pub fn seems_raw(&self, item: &Item) -> bool {
        let is_stored = match self.handler_name() {
            // 7-Zip may have more to say after that.
            "zip" => item.method.starts_with("Store"),
            "tar" => true,
            _ => false,
        };
        let has_data = !item.is_dir && item.link.is_none() && item.size.is_some_and(|size| size > 0);
        is_stored && has_data && !item.encrypted && self.is_one_stream() && self.missing_volume.is_none()
    }

    /// The same together with what to read it from. Anything unusual about an archive leads to `None`, because 7-Zip can read
    /// it all the same.
    pub fn raw(&self, index: u32) -> Option<Raw> {
        let item = self.items.iter().find(|i| i.index == index).filter(|item| self.seems_raw(item))?;
        let size = item.size?;
        let find = match self.handler_name() {
            "zip" => in_zip,
            "tar" => in_tar,
            _ => return None,
        };
        let source = self.open_source().ok()?.0;
        let offset = find(&source, item)?;
        (offset.checked_add(size)? <= source.size()).then_some(Raw { source, offset, size })
    }
}

/// False if there are not so many bytes.
fn read_exact_at(source: &Arc<dyn ReadAt>, buffer: &mut [u8], at: u64) -> bool {
    let mut done = 0;
    while done < buffer.len() {
        let Some(from) = at.checked_add(done as u64) else { return false };
        match source.read_at(&mut buffer[done..], from) {
            Ok(0) | Err(_) => return false,
            Ok(n) => done += n,
        }
    }
    true
}

// ---- ZIP ----

/// Encrypted, a patch for another file, encrypted in another way, or with a hidden header.
const UNUSUAL: u16 = 0x0001 | 0x0020 | 0x0040 | 0x2000;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// The list of all files, if its numbers can be relied on.
fn directory_of(source: &Arc<dyn ReadAt>) -> Option<Directory> {
    let directory = Directory::read(&mut SourceReader::new(source.clone())).ok()??;
    // Where volumes are missing, the numbers lead to somewhere else.
    (directory.is_exact && directory.disks == (0, 0)).then_some(directory)
}

fn in_zip(source: &Arc<dyn ReadAt>, item: &Item) -> Option<u64> {
    let directory = directory_of(source)?;
    let entry = directory.entries().nth(item.index as usize)?;
    // With the same length and checksum, it is the same file, whatever 7-Zip may have counted differently.
    let is_same = Some(entry.size) == item.size && Some(entry.packed) == item.packed && Some(entry.crc) == item.crc;
    let is_stored = entry.method == 0 && entry.packed == entry.size && entry.flags & UNUSUAL == 0 && entry.disk == 0;
    if !is_same || !is_stored {
        return None;
    }
    // Before the data, everything is said once more. The names may have another length there.
    let at = entry.start.checked_add(directory.shift)?;
    let mut header = [0; 30];
    let number = |header: &[u8], i: usize| u16::from_le_bytes([header[i], header[i + 1]]);
    let is_header = read_exact_at(source, &mut header, at) && header.starts_with(b"PK\x03\x04");
    let is_stored = number(&header, 8) == 0 && number(&header, 6) & UNUSUAL == 0;
    let names = 30 + number(&header, 26) as u64 + number(&header, 28) as u64;
    at.checked_add(names).filter(|_| is_header && is_stored)
}

// ---- unpacking ZIP without 7-Zip ----

/// The ordinary files of a ZIP archive: stored or deflated, not encrypted, and with nothing unusual about them. Whatever is
/// not in here is left to 7-Zip.
pub(crate) struct ZipIndex<'a> {
    info: &'a ArchiveInfo,
    source: Arc<dyn ReadAt>,
    /// By the number of the item.
    places: HashMap<u32, Place>,
}

/// What the list of the archive says about a file.
struct Place {
    /// Where everything is said once more, right before the data.
    header: u64,
    method: u16,
    flags: u16,
    name_len: usize,
    name_hash: u64,
    packed: u64,
    size: u64,
    crc: u32,
}

/// A file whose data is where the list says.
pub(crate) struct Spot<'a> {
    place: &'a Place,
    data: u64,
}

impl Spot<'_> {
    /// Length and checksum, as they are once the file has come out right.
    pub fn measure(&self) -> (u64, u32) {
        (self.place.size, self.place.crc)
    }
}

impl<'a> ZipIndex<'a> {
    /// Reads the list once for all files. `None` if there is anything unusual about the archive as a whole.
    pub fn of(info: &'a ArchiveInfo) -> Option<ZipIndex<'a>> {
        let is_ordinary = info.handler_name() == "zip" && info.is_one_stream() && info.missing_volume.is_none() && !info.encrypted && !info.damaged;
        if !is_ordinary {
            return None;
        }
        let source = info.open_source().ok()?.0;
        let directory = directory_of(&source)?;
        let items: HashMap<u32, &Item> = info.items.iter().map(|item| (item.index, item)).collect();
        let place = |(index, entry): (u32, crate::zipnames::Entry)| {
            let item = items.get(&index).filter(|item| !item.is_dir && !item.encrypted && item.link.is_none())?;
            let is_same = (Some(entry.size), Some(entry.packed), Some(entry.crc)) == (item.size, item.packed, item.crc);
            let is_known = entry.method == DEFLATED || entry.method == STORED && entry.packed == entry.size;
            if !is_same || !is_known || entry.flags & UNUSUAL != 0 || entry.disk != 0 {
                return None;
            }
            let place = Place {
                header: entry.start.checked_add(directory.shift)?,
                method: entry.method,
                flags: entry.flags,
                name_len: entry.name.len(),
                name_hash: util::fnv1a(entry.name),
                packed: entry.packed,
                size: entry.size,
                crc: entry.crc,
            };
            Some((index, place))
        };
        let places: HashMap<u32, Place> = (0..).zip(directory.entries()).filter_map(place).collect();
        (!places.is_empty()).then_some(ZipIndex { info, source, places })
    }

    /// The same for a job that is about these items, or `None` if 7-Zip alone is as fast. Without a codec, whatever is not
    /// stored is left to it in any case.
    pub fn for_job(info: &'a ArchiveInfo, codec: Option<&Codec>, is_wanted: impl Fn(u32) -> bool) -> Option<ZipIndex<'a>> {
        #[cfg(test)]
        if tests::ONLY_7_ZIP.get() {
            return None;
        }
        if codec.is_some() {
            return ZipIndex::of(info);
        }
        let wanted = || info.items.iter().filter(|item| !item.is_dir && item.link.is_none() && is_wanted(item.index));
        // What is known already is enough to say no, and then nobody has to read the list of the archive again.
        if info.handler_name() != "zip" || !is_worth_it(wanted().map(|item| (item.method.starts_with("Store"), item.size.unwrap_or(u64::MAX)))) {
            return None;
        }
        let index = ZipIndex::of(info)?;
        is_worth_it(wanted().map(|item| (index.is_stored(item.index), item.size.unwrap_or(u64::MAX)))).then_some(index)
    }

    /// Whether this is an ordinary file that nobody has to decompress.
    fn is_stored(&self, index: u32) -> bool {
        self.places.get(&index).is_some_and(|place| place.method == STORED)
    }

    /// Goes through the passes with up to `workers` threads. `unpack` gets every file that lies where it should, and says
    /// whether it is done with it. Returns the items that 7-Zip still has to look at: whatever is not an ordinary file, what
    /// is deflated if there is no codec, and whatever did not come out right, because 7-Zip has the last word about damage.
    pub fn unpack_each(
        &self,
        codec: Option<&'static Codec>,
        passes: &[Vec<u32>],
        workers: usize,
        unpack: impl Fn(&mut Unpacker, u32, &Spot) -> Result<bool> + Sync,
    ) -> Result<HashSet<u32>> {
        let (next, has_failed, failure) = (AtomicUsize::new(0), AtomicBool::new(false), Failure::default());
        let left = Mutex::new(HashSet::new());
        let run_pass = |unpacker: &mut Unpacker, pass: &[u32]| {
            for index in pass {
                if has_failed.load(Ordering::Relaxed) {
                    break;
                }
                let is_done = match unpacker.find(*index) {
                    Some(found) => unpack(unpacker, *index, &found)?,
                    None => false,
                };
                if !is_done {
                    lock(&left).insert(*index);
                }
            }
            Ok(())
        };
        let work = |source: &Arc<dyn ReadAt>| {
            // Without enough memory for this one, the others do it, or 7-Zip.
            let Ok(mut unpacker) = Unpacker::new(self, source, codec) else { return };
            while let Some(pass) = passes.get(next.fetch_add(1, Ordering::Relaxed)) {
                if failure.guard(|| run_pass(&mut unpacker, pass)) != S_OK {
                    has_failed.store(true, Ordering::Relaxed);
                }
                if has_failed.load(Ordering::Relaxed) {
                    return;
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..workers.min(passes.len()) {
                // This one gets through everything alone if none of the others can start.
                let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                    // Windows only lets one of them read at a time from a file that was opened once for all.
                    let own = self.info.open_source();
                    work(own.as_ref().map_or(&self.source, |(source, _)| source));
                });
            }
            work(&self.source);
        });
        if let Some(error) = failure.take() {
            return Err(error);
        }
        let mut left = std::mem::take(&mut *lock(&left));
        left.extend(passes.iter().skip(next.load(Ordering::Relaxed)).flatten());
        Ok(left)
    }
}

/// Whether it helps to read the stored files directly if everything else is left to 7-Zip. Gets every file with its length,
/// and whether it is stored.
fn is_worth_it(files: impl Iterator<Item = (bool, u64)>) -> bool {
    /// With less than this, there is nothing to be saved.
    const ENOUGH: u64 = 8 << 20;
    /// 7-Zip reads stored files while others are being decompressed. Doing one after the other takes longer than that, unless
    /// there is next to nothing left for it.
    const SHARE: u64 = 128;
    let (mut has_others, mut stored, mut others) = (false, None, 0u64);
    for (is_stored, size) in files {
        if is_stored {
            stored = Some(stored.unwrap_or(0u64).saturating_add(size));
        } else {
            (has_others, others) = (true, others.saturating_add(size));
        }
    }
    stored.is_some_and(|stored| !has_others || stored >= ENOUGH && others <= stored / SHARE)
}

/// So much of a compressed file is read at once, and of a stored one, which takes no time to unpack.
const INPUT: usize = 256 << 10;
const STORED_INPUT: usize = 1 << 20;
/// So much is unpacked before it is handed over.
const OUTPUT: usize = 256 << 10;

/// Unpacks one file after the other, for a single thread.
pub(crate) struct Unpacker<'a> {
    index: &'a ZipIndex<'a>,
    input: Window<'a>,
    /// With room for what comes out. Without a codec, there is none, and only stored files can be unpacked.
    inflater: Option<(Inflater, Vec<u8>)>,
}

impl<'a> Unpacker<'a> {
    fn new(index: &'a ZipIndex<'a>, source: &'a Arc<dyn ReadAt>, codec: Option<&'static Codec>) -> Result<Unpacker<'a>> {
        let memory = |size| util::try_vec(size).ok_or(Error::OutOfMemory);
        let input = Window { source, data: memory(STORED_INPUT)?, start: 0, filled: 0 };
        let inflater = codec.map(|codec| Ok((codec.inflater()?, memory(OUTPUT)?))).transpose()?;
        Ok(Unpacker { index, input, inflater })
    }

    /// Compares the list of the archive with what stands right before the data. 7-Zip has its own opinion about archives
    /// where the two differ.
    fn find(&mut self, index: u32) -> Option<Spot<'a>> {
        let place = self.index.places.get(&index).filter(|place| place.method == STORED || self.inflater.is_some())?;
        let start = 30 + place.name_len;
        // Usually the data follows soon, and a small file is all there already.
        let likely = (start as u64 + 64).saturating_add(place.packed).min(INPUT as u64) as usize;
        let header = self.input.at(place.header, start, likely).get(..start).filter(|h| h.starts_with(b"PK\x03\x04"))?;
        let short = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
        let long = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
        // The numbers may follow after the data instead, or be too large for their place.
        let has_numbers = place.flags & 0x0008 == 0;
        let is_number = |at: usize, number: u64| long(at) as u64 == number || long(at) == u32::MAX;
        let is_same = (short(6), short(8), short(26) as usize) == (place.flags, place.method, place.name_len)
            && (!has_numbers || long(14) == place.crc && is_number(18, place.packed) && is_number(22, place.size))
            && util::fnv1a(&header[30..]) == place.name_hash;
        let data = place.header.checked_add(start as u64 + short(28) as u64)?;
        let is_there = data.checked_add(place.packed)? <= self.index.source.size();
        (is_same && is_there).then_some(Spot { place, data })
    }

    /// Hands over what comes out, piece by piece. Only if this returns [`op_result::OK`], it was the right thing: as long as
    /// it should be, with the right checksum, and with nothing left over.
    pub fn unpack(&mut self, spot: &Spot, mut write: impl FnMut(&[u8]) -> Result<()>) -> Result<i32> {
        let place = spot.place;
        let (mut at, end) = (spot.data, spot.data + place.packed);
        let (mut crc, mut size) = (Crc::default(), 0);
        if place.method == STORED {
            while at < end {
                let piece = self.input.until(at, end, STORED_INPUT);
                if piece.is_empty() {
                    return Ok(op_result::UNEXPECTED_END);
                }
                crc.update(piece);
                write(piece)?;
                at += piece.len() as u64;
            }
            size = place.packed;
        } else {
            let Some((inflater, output)) = &mut self.inflater else { return Ok(op_result::UNAVAILABLE) };
            if inflater.reset().is_err() {
                return Ok(op_result::UNAVAILABLE);
            }
            let mut is_end = false;
            while !is_end {
                let mut filled = 0;
                while !is_end && filled < output.len() {
                    let Some(step) = inflater.step(self.input.until(at, end, INPUT), &mut output[filled..]) else {
                        return Ok(op_result::DATA_ERROR);
                    };
                    if !step.is_end && (step.used, step.made) == (0, 0) {
                        return Ok(op_result::UNEXPECTED_END);
                    }
                    at += step.used as u64;
                    filled += step.made;
                    is_end = step.is_end;
                }
                size += filled as u64;
                // However much more there is, nobody wants it.
                if size > place.size {
                    return Ok(op_result::DATA_ERROR);
                }
                let piece = &output[..filled];
                crc.update(piece);
                write(piece)?;
            }
        }
        Ok(if size != place.size {
            op_result::DATA_ERROR
        } else if crc.value() != place.crc {
            op_result::CRC_ERROR
        } else if at != end {
            op_result::DATA_AFTER_END
        } else {
            op_result::OK
        })
    }
}

/// The part of the archive that was read last. Small files lie close to each other, so the next one is often in there.
struct Window<'a> {
    source: &'a Arc<dyn ReadAt>,
    data: Vec<u8>,
    start: u64,
    filled: usize,
}

impl Window<'_> {
    /// What lies there, and that is `least` bytes or more, unless the archive ends before that or cannot be read. If they
    /// have to be read first, `wanted` are read, or more if one thing comes after the other.
    fn at(&mut self, at: u64, least: usize, wanted: usize) -> &[u8] {
        const NEAR: u64 = 64 << 10;
        let known = at.checked_sub(self.start).map_or(usize::MAX, |skip| usize::try_from(skip).unwrap_or(usize::MAX));
        if known > self.filled || self.filled - known < least {
            let is_next = self.filled > 0 && known != usize::MAX && known as u64 <= self.filled as u64 + NEAR;
            let count = if is_next { wanted.max(INPUT) } else { wanted }.max(least).min(self.data.len());
            (self.start, self.filled) = (at, 0);
            while self.filled < count {
                let Some(from) = at.checked_add(self.filled as u64) else { break };
                match self.source.read_at(&mut self.data[self.filled..count], from) {
                    Ok(n @ 1..) => self.filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
            return &self.data[..self.filled];
        }
        &self.data[known..self.filled]
    }

    /// What lies there, but nothing behind `end`. Empty if there is nothing more.
    fn until(&mut self, at: u64, end: u64, most: usize) -> &[u8] {
        let rest = usize::try_from(end - at).unwrap_or(usize::MAX);
        if rest == 0 {
            return &[];
        }
        let piece = self.at(at, 1, rest.min(most));
        &piece[..piece.len().min(rest)]
    }
}

// ---- TAR ----

const BLOCK: u64 = 512;
/// Looking for an item behind more files than this would take too long.
const MOST_HEADERS: u32 = 200_000;
/// A name, or what is said about the next file, is never this long.
const LONGEST_NOTE: u64 = 1 << 20;

/// What was said about a file before its header.
#[derive(Default)]
struct Note {
    name: Option<Vec<u8>>,
    size: Option<u64>,
    /// Only the parts that are not empty follow.
    is_sparse: bool,
}

impl Note {
    /// Reads lines like "20 path=some/file\n". The number is the length of the whole line. `None` if that is wrong.
    fn read(&mut self, mut data: &[u8]) -> Option<()> {
        while !data.is_empty() && data[0] != 0 {
            let space = data.iter().position(|b| *b == b' ')?;
            let length: usize = std::str::from_utf8(&data[..space]).ok()?.parse().ok()?;
            let line = data.get(space + 1..length)?.strip_suffix(b"\n")?;
            let equals = line.iter().position(|b| *b == b'=')?;
            let (key, value) = (&line[..equals], &line[equals + 1..]);
            match key {
                b"path" => self.name = Some(value.to_vec()),
                b"size" => self.size = Some(std::str::from_utf8(value).ok()?.parse().ok()?),
                _ if key.starts_with(b"GNU.sparse") => self.is_sparse = true,
                _ => {}
            }
            data = &data[length..];
        }
        Some(())
    }
}

/// Goes from one header to the next until the item comes. Each of them is followed by the file itself.
fn in_tar(source: &Arc<dyn ReadAt>, item: &Item) -> Option<u64> {
    let mut headers = Headers { source, start: 0, buffer: Vec::new() };
    let (mut at, mut number, mut note) = (0, 0, Note::default());
    for _ in 0..MOST_HEADERS {
        let header = headers.read(at)?;
        let (kind, stored) = (header[156], number_in(&header[124..136])?);
        let data = u64::checked_add(at, BLOCK)?;
        let mut size = stored;
        match kind {
            // What follows says something about the next file, or about all of them.
            b'L' | b'K' | b'x' | b'X' | b'g' => {
                let mut text = vec![0; Some(size).filter(|s| *s <= LONGEST_NOTE)? as usize];
                if !read_exact_at(source, &mut text, data) {
                    return None;
                }
                match kind {
                    b'L' => note.name = Some(text.split(|b| *b == 0).next().unwrap_or_default().to_vec()),
                    b'x' | b'X' => note.read(&text)?,
                    b'g' => {
                        let mut all = Note::default();
                        all.read(&text)?;
                        if all.size.is_some() || all.is_sparse {
                            return None;
                        }
                    }
                    _ => {}
                }
            }
            _ => {
                let Note { name, size: noted, is_sparse } = std::mem::take(&mut note);
                size = noted.unwrap_or(size);
                if number == item.index {
                    let is_plain = matches!(kind, 0 | b'0' | b'7') && !is_sparse;
                    let is_same = Some(size) == item.size && is_name_of(&name.unwrap_or_else(|| name_in(&header)), item);
                    return (is_plain && is_same).then_some(data);
                }
                // Links and folders have no data, but may have a size. Whoever wrote that had something else in mind.
                if (b'1'..=b'6').contains(&kind) && size != 0 || kind == b'S' || is_sparse {
                    return None;
                }
                number += 1;
            }
        }
        at = data.checked_add(size.checked_next_multiple_of(BLOCK)?)?;
    }
    None
}

/// Reads one header after the other. Those of small files lie close to each other.
struct Headers<'a> {
    source: &'a Arc<dyn ReadAt>,
    start: u64,
    buffer: Vec<u8>,
}

impl Headers<'_> {
    /// `None` where there is no header, in particular after the last file.
    fn read(&mut self, at: u64) -> Option<[u8; 512]> {
        let end = at.checked_add(BLOCK)?;
        let has = |h: &Headers| at >= h.start && end - h.start <= h.buffer.len() as u64;
        if !has(self) {
            self.buffer.resize(64 << 10, 0);
            let mut filled = 0;
            while filled < self.buffer.len() {
                let Some(from) = at.checked_add(filled as u64) else { break };
                match self.source.read_at(&mut self.buffer[filled..], from) {
                    Ok(n @ 1..) => filled += n,
                    _ => break,
                }
            }
            self.buffer.truncate(filled);
            self.start = at;
        }
        let from = (at - self.start) as usize;
        let header: [u8; 512] = self.buffer.get(from..from + 512).filter(|_| has(self))?.try_into().ok()?;
        // The sum counts itself as spaces.
        let sum: u64 = header.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { b' ' as u64 } else { *b as u64 }).sum();
        (number_in(&header[148..156]) == Some(sum)).then_some(header)
    }
}

/// Numbers are written with digits from 0 to 7, and large ones as they are.
fn number_in(field: &[u8]) -> Option<u64> {
    match field {
        [0x80, rest @ ..] => rest.iter().try_fold(0u64, |n, b| n.checked_mul(256)?.checked_add(*b as u64)),
        [0x81..=0xFF, ..] => None,
        _ => {
            let digits = std::str::from_utf8(field).ok()?.trim_matches(['\0', ' ']);
            if digits.is_empty() { Some(0) } else { u64::from_str_radix(digits, 8).ok() }
        }
    }
}

/// The name as it is in the header. Only the standard has a place for its beginning.
fn name_in(header: &[u8; 512]) -> Vec<u8> {
    let text = |field: &[u8]| field.split(|b| *b == 0).next().unwrap_or_default().to_vec();
    match (&header[257..263], text(&header[345..500])) {
        (b"ustar\0", start) if !start.is_empty() => [start, text(&header[..100])].join(&b'/'),
        _ => text(&header[..100]),
    }
}

/// Only what can be compared may speak against it.
fn is_name_of(name: &[u8], item: &Item) -> bool {
    std::str::from_utf8(name).map_or(true, |name| name.replace('\\', "/").trim_end_matches('/').rsplit('/').next() == Some(item.name()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::codec::tests::{both_ways, codec, with_codec};
    use crate::extract::{extract, ExtractOptions, Layout, Outcome, Problem};
    use crate::{Archive, OpenOptions};
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};

    thread_local! {
        /// See [`only_7_zip`].
        pub(super) static ONLY_7_ZIP: Cell<bool> = const { Cell::new(false) };
    }

    /// Leaves everything to 7-Zip, also what is stored. That is what all others have to agree with. The jobs have to be
    /// started on this very thread.
    pub(crate) fn only_7_zip<T>(work: impl FnOnce() -> T) -> T {
        /// Also after a panic, because the thread may go on with another test.
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ONLY_7_ZIP.set(false);
            }
        }
        let _reset = Reset;
        ONLY_7_ZIP.set(true);
        work()
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let path = std::env::temp_dir().join(format!("dz-{name}-{}", util::unique_id()));
            fs::create_dir_all(&path).unwrap();
            Folder(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = util::remove_tree(&self.0);
        }
    }

    /// A file in an archive, with whatever the archive says about it.
    #[derive(Clone)]
    struct File {
        name: &'static str,
        method: u16,
        flags: u16,
        crc: u32,
        size: u32,
        data: Vec<u8>,
        external: u32,
        /// Changes what stands before the data and leaves the list as it is.
        local: fn(&mut Vec<u8>),
    }

    fn sum_of(data: &[u8]) -> u32 {
        let mut crc = Crc::default();
        crc.update(data);
        crc.value()
    }

    fn stored(name: &'static str, data: &[u8]) -> File {
        File { name, method: STORED, flags: 0, crc: sum_of(data), size: data.len() as u32, data: data.to_vec(), external: 0, local: |_| () }
    }

    fn deflated(name: &'static str, data: &[u8]) -> File {
        let mut room = vec![0; data.len() + data.len() / 100 + 100];
        let len = codec().deflater(6).unwrap().compress(&[], data, true, &mut room).unwrap().unwrap();
        room.truncate(len);
        File { method: DEFLATED, data: room, ..stored(name, data) }
    }

    fn zip(files: &[File]) -> Vec<u8> {
        let (mut out, mut list) = (Vec::new(), Vec::new());
        for file in files {
            let mut shared = Vec::new();
            [20, file.flags, file.method, 0x6000, 0x5999].iter().for_each(|n: &u16| shared.extend(n.to_le_bytes()));
            [file.crc, file.data.len() as u32, file.size, file.name.len() as u32].iter().for_each(|n| shared.extend(n.to_le_bytes()));
            list.extend(b"PK\x01\x02\x1E\x03");
            list.extend(&shared);
            list.extend([0; 6]);
            list.extend(file.external.to_le_bytes());
            list.extend((out.len() as u32).to_le_bytes());
            list.extend(file.name.as_bytes());
            let mut local = [b"PK\x03\x04", shared.as_slice(), file.name.as_bytes()].concat();
            (file.local)(&mut local);
            out.extend(local);
            out.extend(&file.data);
        }
        let start = out.len() as u32;
        out.extend(&list);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend([(files.len() as u16).to_le_bytes(), (files.len() as u16).to_le_bytes()].concat());
        out.extend((list.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    fn text(len: usize) -> Vec<u8> {
        (0u32..).flat_map(|i| format!("{} {} ", i.wrapping_mul(2654435761) >> 18, i % 97).into_bytes()).take(len).collect()
    }

    fn open(path: &Path) -> Archive {
        Archive::open(path, &OpenOptions::default()).unwrap()
    }

    /// What the codec alone says about every item, or `None` for what it does not take on.
    fn verdicts(archive: &Archive) -> Vec<Option<i32>> {
        let index = ZipIndex::of(&archive.info).unwrap();
        let mut unpacker = Unpacker::new(&index, &index.source, Some(codec())).unwrap();
        archive.info.items.iter().map(|item| unpacker.find(item.index).map(|spot| unpacker.unpack(&spot, |_| Ok(())).unwrap())).collect()
    }

    /// A file on the disk: its path, what is in it, and when it was changed.
    type There = (PathBuf, Vec<u8>, std::time::SystemTime);

    /// Extracts everything into a new folder. What was said about it, and what is there now.
    fn unpacked(archive: &Archive, to: &Path) -> (Result<Outcome>, Vec<There>) {
        let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(to) };
        let outcome = extract(archive, &options, &Arc::default());
        let (mut files, mut folders) = (Vec::new(), vec![to.to_path_buf()]);
        while let Some(folder) = folders.pop() {
            for path in fs::read_dir(folder).into_iter().flatten().map(|e| e.unwrap().path()) {
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.push((path.strip_prefix(to).unwrap().to_path_buf(), fs::read(&path).unwrap(), path.metadata().unwrap().modified().unwrap()));
                }
            }
        }
        files.sort();
        let _ = util::remove_tree(to);
        (outcome, files)
    }

    /// What is left to 7-Zip if there is no codec, or `None` if it gets everything from the start.
    fn left_without_codec(archive: &Archive) -> Option<HashSet<u32>> {
        let index = ZipIndex::for_job(&archive.info, None, |_| true)?;
        let passes: Vec<Vec<u32>> = archive.info.items.iter().map(|item| vec![item.index]).collect();
        let left = [1, 4].map(|workers| {
            let unpack = |unpacker: &mut Unpacker, _: u32, spot: &Spot| {
                assert!(unpacker.inflater.is_none() && spot.place.method == STORED);
                let (mut len, mut crc) = (0, Crc::default());
                let result = unpacker.unpack(spot, |data| { len += data.len() as u64; crc.update(data); Ok(()) })?;
                assert!(result != op_result::OK || (len, crc.value()) == spot.measure());
                Ok(result == op_result::OK)
            };
            index.unpack_each(None, &passes, workers, unpack).unwrap()
        });
        assert_eq!(left[0], left[1]);
        left.into_iter().next()
    }

    /// Every way has to tell the same about an archive as 7-Zip alone, and leave the same behind. Returns what is wrong with
    /// it.
    fn compare(dir: &Folder, bytes: &[u8]) -> Vec<Problem> {
        let path = dir.0.join(format!("{}.zip", util::unique_id()));
        fs::write(&path, bytes).unwrap();
        let archive = open(&path);
        let look = || {
            let (outcome, files) = unpacked(&archive, &dir.0.join("out"));
            let said = outcome.map(|o| (o.files, o.bytes, o.failures, o.skipped, o.placed));
            let progress = Arc::<crate::extract::Progress>::default();
            let problems = crate::create::test(&archive, &progress).unwrap();
            ((problems, progress.files_done.load(Ordering::Relaxed)), said, files)
        };
        let expected = only_7_zip(look);
        for found in [look(), with_codec(look)] {
            assert_eq!((&found.0, &found.1), (&expected.0, &expected.1));
            assert!(found.2 == expected.2);
        }
        expected.0.0
    }

    #[test]
    fn ordinary_files_are_unpacked_without_7_zip() {
        let dir = Folder::new("quick");
        let long = text(3 * STORED_INPUT + 12_345);
        let files = [
            deflated("empty.txt", b""),
            stored("nothing.txt", b""),
            deflated("a/small.txt", b"small"),
            stored("a/stored.txt", b"stored"),
            deflated("long.txt", &long),
            stored("long stored.txt", &long),
            deflated("same.bin", &vec![7; 5 * OUTPUT]),
            deflated("exactly.txt", &long[..OUTPUT]),
            deflated("one more.txt", &long[..OUTPUT + 1]),
            // The numbers would follow after the data. 7-Zip does not look at them there either.
            File { flags: 8, local: |header| header[14..26].fill(0), ..deflated("streamed.txt", &long[..50_000]) },
        ];
        let path = dir.0.join("x.zip");
        // Behind a program, everything lies further back than the archive says.
        for before in [[].as_slice(), &[b"MZ".as_slice(), &[0; 70_000]].concat()] {
            fs::write(&path, [before, &zip(&files)].concat()).unwrap();
            assert_eq!(verdicts(&open(&path)), vec![Some(op_result::OK); files.len()]);
            assert_eq!(compare(&dir, &fs::read(&path).unwrap()), []);
        }
        // Not a single one of them is left to 7-Zip, whoever does it.
        let archive = open(&path);
        let passes: Vec<Vec<u32>> = (0..files.len() as u32).map(|i| vec![i]).collect();
        for workers in [1, 4] {
            let (index, count) = (ZipIndex::of(&archive.info).unwrap(), AtomicUsize::new(0));
            let left = index.unpack_each(Some(codec()), &passes, workers, |unpacker, number, spot| {
                let mut out = Vec::new();
                assert_eq!(unpacker.unpack(spot, |data| { out.extend_from_slice(data); Ok(()) }), Ok(op_result::OK));
                assert_eq!(((out.len() as u64, sum_of(&out)), files[number as usize].crc), (spot.measure(), sum_of(&out)));
                count.fetch_add(1, Ordering::Relaxed);
                Ok(true)
            });
            assert_eq!((left, count.into_inner()), (Ok(HashSet::new()), files.len()));
        }
    }

    #[test]
    fn damage_is_never_taken_for_a_good_file() {
        let dir = Folder::new("quick-damage");
        // So long that a part of it is on the disk before anybody notices.
        let data = text(2_700_000);
        let good = deflated("b.txt", &data);
        let cut = |by: usize| File { data: good.data[..good.data.len() - by].to_vec(), ..good.clone() };
        let changed = |at: usize| {
            let mut file = good.clone();
            file.data[at] ^= 0x10;
            file
        };
        let bad = [
            (File { crc: good.crc ^ 1, ..good.clone() }, Some(op_result::CRC_ERROR)),
            (File { crc: 5, ..stored("b.txt", &data) }, Some(op_result::CRC_ERROR)),
            (File { size: good.size - 1, ..good.clone() }, Some(op_result::DATA_ERROR)),
            (File { size: good.size + 1, ..good.clone() }, Some(op_result::DATA_ERROR)),
            (File { size: 0, ..good.clone() }, Some(op_result::DATA_ERROR)),
            (cut(1), Some(op_result::UNEXPECTED_END)),
            (cut(good.data.len() / 2), Some(op_result::UNEXPECTED_END)),
            (cut(good.data.len()), Some(op_result::UNEXPECTED_END)),
            (File { data: vec![0xFF; 1000], ..good.clone() }, Some(op_result::DATA_ERROR)),
            (File { data: [good.data.as_slice(), b"more"].concat(), ..good.clone() }, Some(op_result::DATA_AFTER_END)),
            // It does not matter where it is, only that somebody notices.
            (changed(0), None),
            (changed(100), None),
            (changed(good.data.len() / 2), None),
            // The last byte may hold nothing but filling, see below.
            (changed(good.data.len() - 2), None),
        ];
        let (before, after) = (deflated("a.txt", &data[..5000]), stored("c.txt", &data[..5000]));
        for (number, (file, expected)) in bad.into_iter().enumerate() {
            let bytes = zip(&[before.clone(), file, after.clone()]);
            let path = dir.0.join("bad.zip");
            fs::write(&path, &bytes).unwrap();
            let found = verdicts(&open(&path));
            assert_eq!((found[0], found[2]), (Some(op_result::OK), Some(op_result::OK)), "{number}");
            assert!(found[1].is_some_and(|code| code != op_result::OK && expected.is_none_or(|e| e == code)), "{number}: {found:?}");
            let problems = compare(&dir, &bytes);
            assert!(problems.len() == 1 && problems[0].path == "b.txt", "{number}: {problems:?}");
        }
        // The bits after the end of the stream only fill up the last byte. 7-Zip does not mind them either.
        let filling = zip(&[before, changed(good.data.len() - 1), after]);
        fs::write(dir.0.join("filling.zip"), &filling).unwrap();
        assert_eq!(verdicts(&open(&dir.0.join("filling.zip"))), [Some(op_result::OK); 3]);
        assert_eq!(compare(&dir, &filling), []);
    }

    #[test]
    fn stored_files_need_no_codec() {
        let dir = Folder::new("quick-stored");
        let long = text(3 * STORED_INPUT + 12_345);
        let files = [
            stored("nothing.txt", b""),
            stored("a/small.txt", b"stored"),
            stored("long.txt", &long),
            stored("exactly.txt", &long[..STORED_INPUT]),
            stored("a/one more.txt", &long[..STORED_INPUT + 1]),
            File { flags: 8, local: |header| header[14..26].fill(0), ..stored("streamed.txt", &long[..50_000]) },
        ];
        let path = dir.0.join("x.zip");
        for before in [[].as_slice(), &[b"MZ".as_slice(), &[0; 70_000]].concat()] {
            let bytes = [before, &zip(&files)].concat();
            fs::write(&path, &bytes).unwrap();
            assert_eq!(left_without_codec(&open(&path)), Some(HashSet::new()));
            assert_eq!(compare(&dir, &bytes), []);
        }
        // A link is nothing to unpack, so it does not make this another kind of archive.
        let link = File { external: 0o120777 << 16, ..stored("link", b"long.txt") };
        let bytes = zip(&[files.as_slice(), &[link]].concat());
        fs::write(&path, &bytes).unwrap();
        assert_eq!(left_without_codec(&open(&path)), Some(HashSet::from([files.len() as u32])));
        compare(&dir, &bytes);
    }

    /// Without a codec, two ways are only taken if there is something to be gained from that.
    #[test]
    fn few_stored_files_are_left_to_7_zip() {
        const ENOUGH: u64 = 8 << 20;
        let is = |files: &[(bool, u64)]| is_worth_it(files.iter().copied());
        assert!(is(&[(true, 0)]) && is(&[(true, 5), (true, 7)]) && !is(&[]) && !is(&[(false, 5)]) && !is(&[(false, 0)]));
        assert!(is(&[(true, ENOUGH), (false, ENOUGH / 128)]) && !is(&[(true, ENOUGH), (false, ENOUGH / 128 + 1)]));
        assert!(!is(&[(true, ENOUGH - 1), (false, 0)]) && is(&[(false, 0), (true, ENOUGH - 1), (true, 1)]));
        assert!(!is(&[(true, u64::MAX), (false, u64::MAX), (false, u64::MAX)]));

        let dir = Folder::new("quick-mixed");
        let long = text(ENOUGH as usize / 2);
        let (first, second) = (stored("a.jpg", &long), stored("c/c.jpg", &long));
        let broken = |file: &File| File { crc: file.crc ^ 1, ..file.clone() };
        let (few, many) = (deflated("b.txt", &long[..50_000]), deflated("b.txt", &long[..70_000]));
        for (files, left, wrong) in [
            ([first.clone(), few.clone(), second.clone()], Some([1].as_slice()), [].as_slice()),
            ([first.clone(), broken(&few), second.clone()], Some(&[1]), &["b.txt"]),
            ([first.clone(), few.clone(), broken(&second)], Some(&[1, 2]), &["c/c.jpg"]),
            ([broken(&first), broken(&few), second.clone()], Some(&[0, 1]), &["a.jpg", "b.txt"]),
            ([first.clone(), many.clone(), second.clone()], None, &[]),
            ([first.clone(), broken(&many), second.clone()], None, &["b.txt"]),
            ([broken(&first), many, second.clone()], None, &["a.jpg"]),
        ] {
            let bytes = zip(&files);
            let path = dir.0.join("mixed.zip");
            fs::write(&path, &bytes).unwrap();
            let archive = open(&path);
            assert_eq!(left_without_codec(&archive), left.map(|left| left.iter().copied().collect()));
            // It only matters what somebody wants to have.
            assert!(ZipIndex::for_job(&archive.info, None, |index| index != 1).is_some() && ZipIndex::for_job(&archive.info, None, |index| index == 1).is_none());
            assert!(ZipIndex::for_job(&archive.info, Some(codec()), |index| index == 1).is_some());
            assert_eq!(compare(&dir, &bytes).iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), wrong);
        }
    }

    #[test]
    fn damage_to_stored_files_is_noticed_without_a_codec() {
        let dir = Folder::new("quick-stored-damage");
        let data = text(1_200_000);
        let good = stored("b.txt", &data);
        let (before, after) = (stored("a.txt", &data[..5000]), stored("c.txt", &data[..5000]));
        let changed = |at: usize| {
            let mut file = good.clone();
            file.data[at] ^= 0x10;
            file
        };
        // Whether 7-Zip finds something wrong as well. It does not look at everything that stands before the data.
        let bad: [(File, bool); 12] = [
            (File { crc: good.crc ^ 1, ..good.clone() }, true),
            (changed(0), true),
            (changed(data.len() / 2), true),
            (changed(data.len() - 1), true),
            (File { size: good.size - 1, ..good.clone() }, true),
            (File { size: good.size + 1, ..good.clone() }, true),
            (File { data: data[..data.len() - 1].to_vec(), ..good.clone() }, true),
            (File { data: Vec::new(), ..good.clone() }, true),
            (File { local: |header| header[0] = b'x', ..good.clone() }, true),
            (File { local: |header| header[8] = 8, ..good.clone() }, false),
            (File { local: |header| header[14] ^= 1, ..good.clone() }, false),
            (File { local: |header| header[30] = b'x', ..good.clone() }, false),
        ];
        let path = dir.0.join("bad.zip");
        for (number, (file, is_wrong)) in bad.into_iter().enumerate() {
            let bytes = zip(&[before.clone(), file, after.clone()]);
            fs::write(&path, &bytes).unwrap();
            if let Some(left) = left_without_codec(&open(&path)) {
                assert_eq!(left, HashSet::from([1]), "{number}");
            }
            let problems = compare(&dir, &bytes);
            assert!(!is_wrong || problems.iter().any(|p| p.path == "b.txt"), "{number}: {problems:?}");
        }
        // Cut off at the end, and with a piece missing in the middle.
        let whole = zip(&[before, good, after]);
        for bytes in [&whole[..whole.len() - 30], &whole[..whole.len() / 2], &[&whole[..100_000], &whole[101_000..]].concat()] {
            assert!(!compare(&dir, bytes).is_empty());
        }
        // Without the first part, 7-Zip has nothing to say about the file that is gone, and then nobody else has either.
        compare(&dir, &whole[1000..]);
    }

    /// A single bit is enough, wherever in the archive it is.
    #[test]
    fn every_changed_bit_is_noticed_as_before() {
        let dir = Folder::new("quick-bits");
        let good = zip(&[deflated("a.txt", &text(3000)), stored("b.txt", &text(300))]);
        let path = dir.0.join("x.zip");
        for at in (0..good.len()).step_by(7) {
            let mut bad = good.clone();
            bad[at] ^= 1 << (at % 8);
            fs::write(&path, &bad).unwrap();
            // The list itself can be so wrong that it is no archive any more.
            let Ok(archive) = Archive::open(&path, &OpenOptions::default()) else { continue };
            let test = || crate::create::test(&archive, &Arc::default());
            let expected = only_7_zip(test);
            assert_eq!((&test(), &with_codec(test)), (&expected, &expected), "{at}");
        }
    }

    #[test]
    fn unusual_files_are_left_to_7_zip() {
        let dir = Folder::new("quick-unusual");
        let data = text(20_000);
        let good = deflated("good.txt", &data);
        let odd: [(File, &str); 5] = [
            (File { external: 0o120777 << 16, ..stored("link", b"good.txt") }, "a link"),
            (File { method: 12, ..stored("b.txt", &data) }, "another method, which is not even right"),
            (File { local: |header| header[8] = 0, ..deflated("b.txt", &data) }, "another method before the data"),
            (File { local: |header| header[30] = b'x', ..deflated("b.txt", &data) }, "another name before the data"),
            (File { local: |header| header[14] ^= 1, ..deflated("b.txt", &data) }, "another checksum before the data"),
        ];
        for (file, what) in odd {
            let bytes = zip(&[good.clone(), file, deflated("z.txt", &data)]);
            let path = dir.0.join("odd.zip");
            fs::write(&path, &bytes).unwrap();
            assert_eq!(verdicts(&open(&path)), [Some(op_result::OK), None, Some(op_result::OK)], "{what}");
            compare(&dir, &bytes);
        }
        // Volumes that are missing, encryption, and other kinds of archives concern everything in there.
        use crate::create::{create, CreateOptions, Kind};
        fs::write(dir.0.join("a.txt"), &data).unwrap();
        let make = |name: &str, change: &dyn Fn(&mut CreateOptions)| {
            let mut options = CreateOptions::new(dir.0.join(name), if name.ends_with("7z") { Kind::SevenZip } else { Kind::Zip });
            change(&mut options);
            create(&[dir.0.join("a.txt")], &options, &Arc::default()).unwrap().output
        };
        let is_quick = |path: &Path| ZipIndex::of(&open(path).info).is_some();
        assert!(is_quick(&make("plain.zip", &|_| ())) && !is_quick(&make("x.7z", &|_| ())));
        assert!(!is_quick(&make("secret.zip", &|o| o.password = Some("a".into()))));
        // Cut into volumes that only have to be put together, it is still one.
        assert!(is_quick(&make("cut.zip", &|o| o.volume_size = Some(1000))));
    }

    /// Whoever begins to read somewhere gets what is there, however much of it is known already.
    #[test]
    fn the_window_shows_what_is_there() {
        let dir = Folder::new("window");
        let data = text(3 * INPUT);
        fs::write(dir.0.join("x"), &data).unwrap();
        let source: Arc<dyn ReadAt> = Arc::new(crate::streams::Files::open(&[dir.0.join("x")]).unwrap());
        let mut window = Window { source: &source, data: vec![0; STORED_INPUT], start: 0, filled: 0 };
        for (at, least, wanted) in [(0, 30, 30), (10, 20, 20), (10, 21, 100), (200, 5, 9), (90_000, 5, 9), (89_000, 1, 1), (3 * INPUT - 4, 30, 30), (3 * INPUT, 1, 9), (0, 1, 3 * INPUT), (3 * INPUT + 9, 1, 9)] {
            let found = window.at(at as u64, least, wanted);
            let there = data.get(at..).unwrap_or_default();
            assert!(found.len() >= least.min(there.len()) && there.starts_with(found), "{at}");
        }
        assert!(window.at(u64::MAX - 3, 30, 30).is_empty() && window.until(5, 5, 100).is_empty());
        assert_eq!(window.until(100, 107, 1000), &data[100..107]);
    }

    /// A panic or an error ends the work of everybody, and there is something to be said about it.
    #[test]
    fn errors_stop_all_of_them() {
        let dir = Folder::new("quick-stop");
        let path = dir.0.join("x.zip");
        fs::write(&path, zip(&vec![deflated("a.txt", b"a"); 100])).unwrap();
        let archive = open(&path);
        let index = ZipIndex::of(&archive.info).unwrap();
        let passes: Vec<Vec<u32>> = (0..100).map(|i| vec![i]).collect();
        for workers in [1, 5] {
            assert_eq!(index.unpack_each(Some(codec()), &passes, workers, |_, _, _| Err(Error::Cancelled)), Err(Error::Cancelled));
            assert!(matches!(index.unpack_each(Some(codec()), &passes, workers, |_, _, _| panic!("on purpose")), Err(Error::Other(_))));
            assert_eq!(index.unpack_each(Some(codec()), &passes, workers, |_, index, _| Ok(index != 7)), Ok(HashSet::from([7])));
        }
        both_ways(|_| {
            let progress = Arc::<crate::extract::Progress>::default();
            progress.control.cancel();
            assert_eq!(crate::create::test(&open(&path), &progress), Err(Error::Cancelled));
            assert_eq!(extract(&open(&path), &ExtractOptions::smart(&dir.0), &progress).err(), Some(Error::Cancelled));
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        });
    }

    #[test]
    fn numbers_in_headers() {
        assert_eq!(number_in(b"00000001750\0"), Some(1000));
        assert_eq!((number_in(b"     17 \0"), number_in(b"\0\0\0"), number_in(b"12a\0")), (Some(15), Some(0), None));
        // Files of more than 8 GB.
        assert_eq!(number_in(&[0x80, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1]), Some((5 << 32) + 1));
        assert_eq!((number_in(&[0xFF; 12]), number_in(&[[0x80].as_slice(), &[0xFF; 11]].concat())), (None, None));
    }

    #[test]
    fn notes_about_the_next_file() {
        let mut note = Note::default();
        note.read("22 path=영상/a.mp4\n14 size=70000\n\0\0\0".as_bytes()).unwrap_or_default();
        assert_eq!((note.name.as_deref(), note.size), (None, None), "the length counts bytes and not letters");
        let line = |key: &str, value: &str| {
            let rest = format!(" {key}={value}\n");
            let mut length = rest.len() + 1;
            while length != rest.len() + length.to_string().len() {
                length += 1;
            }
            format!("{length}{rest}")
        };
        let text = line("path", "영상/a.mp4") + &line("mtime", "1.5") + &line("size", "70000");
        assert!(note.read(text.as_bytes()).is_some());
        assert_eq!((note.name.as_deref(), note.size, note.is_sparse), (Some("영상/a.mp4".as_bytes()), Some(70000), false));
        assert!(note.read(line("GNU.sparse.major", "1").as_bytes()).is_some() && note.is_sparse);
        assert!(note.read(b"99 path=a\n").is_none() && note.read(b"x").is_none());
    }

    #[test]
    fn positions_do_not_start_over() {
        /// Has bytes wherever somebody asks.
        struct Endless;
        impl ReadAt for Endless {
            fn size(&self) -> u64 {
                u64::MAX
            }

            fn read_at(&self, buffer: &mut [u8], _: u64) -> std::io::Result<usize> {
                buffer.fill(b'0');
                Ok(buffer.len().min(100))
            }
        }
        let source: Arc<dyn ReadAt> = Arc::new(Endless);
        assert!(read_exact_at(&source, &mut [0; 300], 5) && !read_exact_at(&source, &mut [0; 300], u64::MAX - 150));
        for at in [u64::MAX, u64::MAX - 511, u64::MAX - 512, u64::MAX - 600] {
            assert!(Headers { source: &source, start: 0, buffer: Vec::new() }.read(at).is_none());
        }
        use std::io::{Seek, SeekFrom};
        let mut reader = SourceReader::new(source);
        for wrong in [SeekFrom::End(1), SeekFrom::Current(-1)] {
            assert!(reader.seek(wrong).is_err());
        }
        assert_eq!(reader.seek(SeekFrom::Start(u64::MAX)).unwrap(), u64::MAX);
        assert!(reader.seek(SeekFrom::Current(1)).is_err());
        assert_eq!(reader.seek(SeekFrom::End(-1)).unwrap(), u64::MAX - 1);
    }
}
