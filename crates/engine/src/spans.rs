//! Items that lie in an archive as they are, neither compressed nor encrypted. They can be read right from its file, at any
//! position and without writing anything somewhere else.

use std::sync::Arc;

use crate::archive::{ArchiveInfo, Item, SourceReader};
use crate::streams::ReadAt;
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

fn in_zip(source: &Arc<dyn ReadAt>, item: &Item) -> Option<u64> {
    /// Encrypted, a patch for another file, encrypted in another way, or with a hidden header.
    const UNUSUAL: u16 = 0x0001 | 0x0020 | 0x0040 | 0x2000;
    let directory = Directory::read(&mut SourceReader::new(source.clone())).ok()??;
    // Where volumes are missing, the numbers lead to somewhere else.
    if !directory.is_exact || directory.disks != (0, 0) {
        return None;
    }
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
mod tests {
    use super::*;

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
