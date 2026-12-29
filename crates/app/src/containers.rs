//! What film files say about themselves. Windows plays some of them without sound and does not say so, but their headers know
//! whether there should be any. And what comes from ffmpeg has to be told when it begins.

use std::io;
use std::sync::atomic::AtomicBool;

use crate::stream::{Source, PATIENT};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Tracks {
    pub video: bool,
    pub audio: bool,
    pub subtitles: bool,
    /// There is sound, but nothing that Windows is known to play out of such a file by itself. Some computers have learned more.
    pub unsupported_audio: bool,
}

/// `None` for files that are of another kind, or damaged. May have to wait for the end of the file, where some have their
/// header.
pub fn tracks(source: &dyn Source) -> Option<Tracks> {
    let start: [u8; 12] = bytes(source, 0)?;
    match &start {
        [0x1A, 0x45, 0xDF, 0xA3, ..] => in_matroska(source),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'A', b'V', b'I', b' '] => in_avi(source),
        [_, _, _, _, b'f', b't', b'y', b'p', ..] | [_, _, _, _, b'm', b'o', b'o', b'v', ..] => in_mp4(source),
        [_, _, _, _, b'm', b'd', b'a', b't', ..] | [_, _, _, _, b'w', b'i', b'd', b'e', ..] => in_mp4(source),
        [_, _, _, _, b'f', b'r', b'e', b'e', ..] | [_, _, _, _, b's', b'k', b'i', b'p', ..] => in_mp4(source),
        _ => None,
    }
}

pub fn bytes<const N: usize>(source: &dyn Source, at: u64) -> Option<[u8; N]> {
    let mut data = [0; N];
    (source.read_at(&mut data, at, &PATIENT).ok()? == N).then_some(data)
}

/// No header has more parts than this next to each other.
const MOST_PARTS: usize = 20_000;

// ---- MP4 and MOV ----

/// Looks at the boxes between two positions, one after the other: their kinds, and where their contents begin and end. Stops
/// when `each` says so by returning false.
pub fn boxes(source: &dyn Source, mut at: u64, end: u64, mut each: impl FnMut([u8; 4], u64, u64) -> bool) {
    for _ in 0..MOST_PARTS {
        let Some(header) = bytes::<8>(source, at).filter(|_| at + 8 <= end) else { return };
        let kind = [header[4], header[5], header[6], header[7]];
        let (length, contents) = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
            // Goes on until the end.
            0 => (end - at, at + 8),
            1 => match bytes::<8>(source, at + 8) {
                Some(long) => (u64::from_be_bytes(long), at + 16),
                None => return,
            },
            length => (length as u64, at + 8),
        };
        let Some(next) = at.checked_add(length).filter(|next| *next >= contents && end >= contents) else { return };
        if !each(kind, contents, next.min(end)) || next >= end {
            return;
        }
        at = next;
    }
}

fn in_mp4(source: &dyn Source) -> Option<Tracks> {
    let mut found = None;
    boxes(source, 0, source.size()?, |kind, from, to| {
        if &kind != b"moov" {
            return true;
        }
        let mut tracks = Tracks::default();
        boxes(source, from, to, |kind, from, to| {
            if &kind == b"trak" {
                boxes(source, from, to, |kind, from, to| {
                    if &kind != b"mdia" {
                        return true;
                    }
                    boxes(source, from, to, |kind, from, _| {
                        if &kind != b"hdlr" {
                            return true;
                        }
                        match bytes::<4>(source, from + 8).as_ref() {
                            Some(b"vide") => tracks.video = true,
                            Some(b"soun") => tracks.audio = true,
                            Some(b"sbtl" | b"subt" | b"text") => tracks.subtitles = true,
                            _ => {}
                        }
                        false
                    });
                    false
                });
            }
            true
        });
        found = Some(tracks);
        false
    });
    found
}

// ---- Matroska and WebM ----

/// The number that begins here, and its length. The first byte says how long it is. `keep` leaves that sign in it, as it is
/// usual for the kinds of elements.
fn variable(source: &dyn Source, at: u64, keep: bool) -> Option<(u64, u64)> {
    let [first] = bytes::<1>(source, at)?;
    let length = first.leading_zeros() as u64 + 1;
    if length > 8 {
        return None;
    }
    let mut number = if keep { first as u64 } else { first as u64 & (0xFF >> length) };
    let mut is_open = first as u64 | (0xFF00 >> length) & 0xFF == 0xFF;
    for i in 1..length {
        let [byte] = bytes::<1>(source, at + i)?;
        number = number << 8 | byte as u64;
        is_open &= byte == 0xFF;
    }
    // Whoever writes while the film is still going on does not know how long it will be.
    Some((if is_open && !keep { u64::MAX } else { number }, length))
}

/// The same for elements of these files: their kinds, and where their contents begin and end.
pub fn elements(source: &dyn Source, mut at: u64, end: u64, mut each: impl FnMut(u64, u64, u64) -> bool) {
    for _ in 0..MOST_PARTS {
        if at >= end {
            return;
        }
        let Some((kind, a)) = variable(source, at, true) else { return };
        let Some((length, b)) = variable(source, at + a, false) else { return };
        let contents = at + a + b;
        let next = contents.saturating_add(length).min(end);
        if !each(kind, contents, next) {
            return;
        }
        at = next;
    }
}

/// By itself, Windows does not play a film at all if its sound is packed like this, and takes a while to say so. Somebody may have
/// taught it to, so this only tells that help is likely to be needed.
fn is_unknown_to_windows(codec: &[u8]) -> bool {
    matches!(codec, b"A_VORBIS" | b"A_DTS" | b"A_TRUEHD" | b"A_MLP") || codec.starts_with(b"A_DTS/") || codec.starts_with(b"A_REAL/")
}

/// How a track is packed. Such names may end with zeros.
fn codec(source: &dyn Source, from: u64, to: u64) -> Vec<u8> {
    /// Those that matter here are shorter.
    const LONGEST: u64 = 32;
    let mut name = vec![0; to.saturating_sub(from).min(LONGEST) as usize];
    let count = source.read_at(&mut name, from, &PATIENT).unwrap_or(0);
    name.truncate(count);
    name.truncate(name.iter().position(|b| *b == 0).unwrap_or(count));
    name
}

fn in_matroska(source: &dyn Source) -> Option<Tracks> {
    const SEGMENT: u64 = 0x1853_8067;
    const TRACKS: u64 = 0x1654_AE6B;
    const CLUSTER: u64 = 0x1F43_B675;
    const TRACK: u64 = 0xAE;
    const KIND: u64 = 0x83;
    const CODEC: u64 = 0x86;
    const SOUND: Option<[u8; 1]> = Some([2]);
    let mut found = None;
    elements(source, 0, source.size()?, |kind, from, to| {
        if kind != SEGMENT {
            return true;
        }
        elements(source, from, to, |kind, from, to| {
            if kind == TRACKS {
                // Whether Windows may play one of those with sound. What does not say how it is packed counts as well.
                let (mut tracks, mut is_playable) = (Tracks::default(), false);
                elements(source, from, to, |kind, from, to| {
                    if kind == TRACK {
                        // They may come in any order.
                        let (mut what, mut is_unknown) = (None, None);
                        elements(source, from, to, |kind, from, to| {
                            match kind {
                                KIND => what = Some(bytes::<1>(source, to.saturating_sub(1).max(from))),
                                CODEC => is_unknown = Some(is_unknown_to_windows(&codec(source, from, to))),
                                _ => {}
                            }
                            what.is_none_or(|what| what == SOUND && is_unknown.is_none())
                        });
                        match what.flatten() {
                            Some([1]) => tracks.video = true,
                            SOUND => (tracks.audio, is_playable) = (true, is_playable || is_unknown != Some(true)),
                            Some([0x11]) => tracks.subtitles = true,
                            _ => {}
                        }
                    }
                    true
                });
                tracks.unsupported_audio = tracks.audio && !is_playable;
                found = Some(tracks);
            }
            // The film itself begins there, and looking for a header behind it would take too long.
            found.is_none() && kind != CLUSTER
        });
        false
    });
    found
}

// ---- AVI ----

fn in_avi(source: &dyn Source) -> Option<Tracks> {
    let mut found = None;
    chunks(source, 12, source.size()?, |kind, list, from, to| {
        if (&kind, &list) != (b"LIST", b"hdrl") {
            return true;
        }
        let mut tracks = Tracks::default();
        chunks(source, from, to, |kind, list, from, to| {
            if (&kind, &list) == (b"LIST", b"strl") {
                chunks(source, from, to, |kind, stream, _, _| {
                    match (&kind, &stream) {
                        (b"strh", b"vids") => tracks.video = true,
                        (b"strh", b"auds") => tracks.audio = true,
                        (b"strh", b"txts") => tracks.subtitles = true,
                        _ => {}
                    }
                    &kind != b"strh"
                });
            }
            true
        });
        found = Some(tracks);
        false
    });
    found
}

/// Hands over the first four letters in each chunk as well. For lists they are part of the header.
pub fn chunks(source: &dyn Source, mut at: u64, end: u64, mut each: impl FnMut([u8; 4], [u8; 4], u64, u64) -> bool) {
    for _ in 0..MOST_PARTS {
        let Some(h) = bytes::<12>(source, at).filter(|_| at + 12 <= end) else { return };
        let length = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as u64;
        let next = at + 8 + length + length % 2;
        if !each([h[0], h[1], h[2], h[3]], [h[8], h[9], h[10], h[11]], at + 12, next.min(end)) {
            return;
        }
        at = next;
    }
}

// ---- what comes from ffmpeg ----

/// One of the pieces that the film comes in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
    /// Its position in what was handed on.
    pub at: u64,
    /// In seconds since the beginning of the first one.
    pub time: f64,
    /// Nothing in front of it is needed to draw its pictures. They are cut every second, and most of those need others.
    pub is_key: bool,
}

/// Nothing to be heard, as AAC writes it for two channels and for six.
pub const SILENCE: [&[u8]; 2] = [
    &[0x21, 0x10, 0, 0, 0, 0x1C],
    &[0, 0, 0x20, 0x01, 0x08, 0x80, 0, 0, 0, 0x23, 0x10, 0, 0, 0, 0x0C, 0, 0, 0, 0xE0],
];
/// Samples in each of them.
const FRAME: i64 = 1024;
/// So many seconds of silence come in one piece, and a longer hole gets several of them.
const SILENT_PIECE: i64 = 10;
/// Nobody makes a film that says nothing for so many seconds. The clock of the file has jumped, and is only followed.
const LONGEST_SILENCE: i64 = 30 * 60;

/// ffmpeg hands over an MP4 file in pieces, and Windows does not get along with all of them as they are.
///
/// Each of them says when it begins. That is the time in the original, which does not begin at zero when somebody has gone to
/// the middle of the film. For playing, it has to. What the times were tells exactly where in the film we are: pictures that
/// are only copied can only begin at certain places.
///
/// And where nothing can be heard, some films have no sound at all instead of silence. Windows goes on looking for it until the
/// end of the film then, and takes that for the end of everything. So silence is put into the holes.
#[derive(Default)]
pub struct Mender {
    silence: Option<&'static [u8]>,
    /// What has come so far of something that can only be read as a whole.
    pending: Vec<u8>,
    /// So many bytes are only handed on.
    pass: u64,
    tracks: Vec<Track>,
    /// When the first piece begins, in ticks and ticks per second.
    base: Option<(i64, u32)>,
    /// Until when there is some sound, in its own ticks since then.
    heard: i64,
    count: u32,
    done: u64,
    pub pieces: Vec<Piece>,
    /// When there is something to be seen for the first time, in seconds since the beginning of the first piece.
    pub pictures_from: Option<f64>,
    /// When the last sample of all ends that has come so far, in the same seconds.
    pub until: f64,
}

#[derive(Clone, Copy)]
struct Track {
    number: u32,
    /// Ticks per second.
    scale: u32,
    is_sound: bool,
    has_pictures: bool,
}

/// What a piece has of one track.
#[derive(Clone, Copy)]
struct Part {
    track: Track,
    begin: i64,
    length: i64,
    /// Where the beginning is written, and whether there is room for a long number.
    place: usize,
    is_long: bool,
    /// Its first sample does not need any others.
    is_key: bool,
}

impl Part {
    fn seconds(&self) -> f64 {
        self.begin as f64 / self.track.scale as f64
    }

    fn end(&self) -> i64 {
        self.begin.saturating_add(self.length)
    }
}

/// Headers in memory can be read like files.
pub struct Data<'a>(pub &'a [u8]);

impl Source for Data<'_> {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, _: &AtomicBool) -> io::Result<usize> {
        let rest = self.0.get(at.min(self.0.len() as u64) as usize..).unwrap_or(&[]);
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

/// `None` if that is more than such a box can say about its length.
fn atom(kind: &[u8; 4], contents: &[&[u8]]) -> Option<Vec<u8>> {
    let contents = contents.concat();
    let length = u32::try_from(contents.len()).ok()?.checked_add(8)?;
    Some([&length.to_be_bytes()[..], kind, &contents].concat())
}

/// A piece with nothing but silence, from `begin` on and for `ticks`. These are not to be more than [`SILENT_PIECE`] says.
fn silent_piece(track: u32, begin: i64, ticks: i64, silence: &[u8]) -> Option<Vec<u8>> {
    let count = (ticks / FRAME).max(1);
    // The last one is a little longer than the others, so that not the smallest hole is left.
    let last = ticks - FRAME * (count - 1);
    let durations: Vec<u8> = (1..=count).flat_map(|i| (if i == count { last } else { FRAME } as u32).to_be_bytes()).collect();
    let whole = |offset: u32| {
        // Everything is counted from the beginning of the piece, and every sample has the same size.
        let tfhd = atom(b"tfhd", &[&[0, 2, 0, 0x10], &track.to_be_bytes(), &(silence.len() as u32).to_be_bytes()])?;
        let tfdt = atom(b"tfdt", &[&[1, 0, 0, 0], &begin.to_be_bytes()])?;
        let trun = atom(b"trun", &[&[0, 0, 1, 1], &(count as u32).to_be_bytes(), &offset.to_be_bytes(), &durations])?;
        atom(b"moof", &[&atom(b"mfhd", &[&[0; 8]])?, &atom(b"traf", &[&tfhd, &tfdt, &trun])?])
    };
    let header = whole(whole(0)?.len() as u32 + 8)?;
    Some([header, atom(b"mdat", &[&silence.repeat(count as usize)])?].concat())
}

impl Mender {
    /// No header of ours is longer.
    const LONGEST: u64 = 64 << 20;

    /// Holes in the sound are filled with `silence`.
    pub fn new(silence: &'static [u8]) -> Mender {
        Mender { silence: Some(silence), ..Default::default() }
    }

    /// Seconds in the original at which the first piece begins, as soon as it is there.
    pub fn base(&self) -> Option<f64> {
        self.base.map(|(ticks, scale)| ticks as f64 / scale as f64)
    }

    /// Hands `data` on, as far as it is complete. False if that is no MP4 file.
    pub fn feed(&mut self, mut data: &[u8], out: &mut Vec<u8>) -> bool {
        let before = out.len();
        loop {
            if self.pass > 0 {
                let n = self.pass.min(data.len() as u64) as usize;
                out.extend_from_slice(&data[..n]);
                data = &data[n..];
                self.pass -= n as u64;
            }
            // First the length and the kind, and then the whole box if it is one of those that we want to read.
            let header = match self.pending.get(..4) {
                Some([0, 0, 0, 1]) => 16,
                _ => 8,
            };
            let want = match self.box_length() {
                None => header,
                Some(length) if length < header as u64 => return false,
                Some(length) if self.is_interesting() => {
                    if length > Self::LONGEST {
                        return false;
                    }
                    length as usize
                }
                Some(length) => {
                    out.append(&mut self.pending);
                    self.pass = length - header as u64;
                    if data.is_empty() {
                        break;
                    }
                    continue;
                }
            };
            let n = (want - self.pending.len()).min(data.len());
            self.pending.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.pending.len() == want && self.box_length().is_some_and(|l| l == want as u64 && self.is_interesting()) {
                let mut whole = std::mem::take(&mut self.pending);
                if &whole[4..8] == b"moov" {
                    self.read_tracks(&whole);
                } else {
                    let mended = self.mend(&mut whole, out);
                    self.pieces.extend(mended.map(|(time, is_key)| Piece { at: self.done + (out.len() - before) as u64, time, is_key }));
                }
                out.append(&mut whole);
            } else if n == 0 {
                break;
            }
        }
        self.done += (out.len() - before) as u64;
        true
    }

    fn is_interesting(&self) -> bool {
        matches!(self.pending.get(4..8), Some(b"moov" | b"moof"))
    }

    /// `None` until enough of the header is there.
    fn box_length(&self) -> Option<u64> {
        let short = u32::from_be_bytes(self.pending.get(..8)?[..4].try_into().ok()?);
        match short {
            1 => Some(u64::from_be_bytes(self.pending.get(8..16)?.try_into().ok()?)),
            0 => Some(u64::MAX),
            length => Some(length as u64),
        }
    }

    fn read_tracks(&mut self, header: &[u8]) {
        let source = Data(header);
        // The newer version of both has longer dates in front of the number.
        let number = |from: u64| {
            let [version] = bytes::<1>(&source, from)?;
            bytes::<4>(&source, from + if version == 0 { 12 } else { 20 }).map(u32::from_be_bytes)
        };
        let tracks = &mut self.tracks;
        boxes(&source, 8, header.len() as u64, |kind, from, to| {
            if &kind == b"trak" {
                let (mut track, mut scale, mut what) = (None, None, None);
                boxes(&source, from, to, |kind, from, to| {
                    match &kind {
                        b"tkhd" => track = number(from),
                        b"mdia" => boxes(&source, from, to, |kind, from, _| {
                            match &kind {
                                b"mdhd" => scale = number(from),
                                b"hdlr" => what = bytes(&source, from + 8),
                                _ => {}
                            }
                            true
                        }),
                        _ => {}
                    }
                    true
                });
                if let (Some(number), Some(scale @ 1..)) = (track, scale) {
                    tracks.push(Track { number, scale, is_sound: what == Some(*b"soun"), has_pictures: what == Some(*b"vide") });
                }
            }
            true
        });
    }

    fn parts(&self, piece: &[u8]) -> Vec<Part> {
        let (source, mut parts) = (Data(piece), Vec::new());
        let number = |at: u64| bytes::<4>(&source, at).map_or(0, u32::from_be_bytes);
        boxes(&source, 8, piece.len() as u64, |kind, from, to| {
            if &kind == b"traf" {
                /// What is said of samples that need others.
                const NEEDS_OTHERS: u32 = 0x1_0000;
                let (mut track, mut usual, mut length, mut begin) = (None, 0, 0i64, None);
                // The same for all of its samples, and then for the first one.
                let (mut usual_kind, mut first_kind) = (None, None);
                boxes(&source, from, to, |kind, from, to| {
                    let flags = number(from) & 0xFF_FFFF;
                    match &kind {
                        b"tfhd" => {
                            track = self.tracks.iter().find(|t| t.number == number(from + 4)).copied();
                            if flags & 8 != 0 {
                                usual = number(from + 8 + if flags & 1 != 0 { 8 } else { 0 } + if flags & 2 != 0 { 4 } else { 0 });
                            }
                            if flags & 0x20 != 0 {
                                // Behind one long number and three short ones, as far as they are there.
                                let short = (flags & 2 | flags >> 1 & 0xC).count_ones() as u64;
                                usual_kind = Some(number(from + 8 + 8 * (flags & 1) as u64 + 4 * short));
                            }
                        }
                        b"tfdt" => {
                            let is_long = bytes::<1>(&source, from) != Some([0]);
                            // Films may begin a little before zero.
                            let short = || bytes(&source, from + 4).map(|ticks| i32::from_be_bytes(ticks) as i64);
                            let ticks = if is_long { bytes(&source, from + 4).map(i64::from_be_bytes) } else { short() };
                            // The number has to be a part of this box, because another one is written into its place.
                            let ticks = ticks.filter(|_| from + if is_long { 12 } else { 8 } <= to);
                            begin = ticks.map(|ticks| (ticks, from as usize + 4, is_long));
                        }
                        b"trun" => {
                            let count = number(from + 4) as u64;
                            // Up to four numbers are said of every sample, and how long it takes is the first of them.
                            let first = from + 8 + 4 * (flags & 1) as u64 + (flags & 4) as u64;
                            let step = 4 * (flags >> 8 & 0xF).count_ones() as u64;
                            let sum = if flags & 0x100 != 0 {
                                let each = |i: u64| number(first + i * step) as i64;
                                (0..count.min(piece.len() as u64)).map(each).fold(0, i64::saturating_add)
                            } else {
                                (count as i64).saturating_mul(usual as i64)
                            };
                            length = length.saturating_add(sum);
                            if count > 0 && first_kind.is_none() {
                                first_kind = Some(match flags {
                                    _ if flags & 4 != 0 => Some(number(first - 4)),
                                    // Behind how long it takes, and its size.
                                    _ if flags & 0x400 != 0 => Some(number(first + 4 * (flags >> 8 & 3).count_ones() as u64)),
                                    _ => usual_kind,
                                });
                            }
                        }
                        _ => {}
                    }
                    true
                });
                if let (Some(track), Some((begin, place, is_long))) = (track, begin) {
                    let is_key = first_kind.flatten().is_some_and(|kind| kind & NEEDS_OTHERS == 0);
                    parts.push(Part { track, begin, length, place, is_long, is_key });
                }
            }
            true
        });
        parts
    }

    /// Takes the time of the first piece away from those of this one, and puts silence in front of it if there is a hole.
    /// Returns when it begins, and whether it can be drawn without those in front of it.
    fn mend(&mut self, piece: &mut [u8], out: &mut Vec<u8>) -> Option<(f64, bool)> {
        let mut parts = self.parts(piece);
        let first = parts.iter().min_by(|a, b| a.seconds().total_cmp(&b.seconds())).copied();
        if let Some(first) = first {
            let (base, base_scale) = *self.base.get_or_insert((first.begin, first.track.scale));
            for part in &mut parts {
                part.begin = (part.begin as i128 - base as i128 * part.track.scale as i128 / base_scale as i128).max(0) as i64;
                let (long, short) = (part.begin.to_be_bytes(), u32::try_from(part.begin).unwrap_or(u32::MAX).to_be_bytes());
                let number = if part.is_long { &long[..] } else { &short[..] };
                if let Some(place) = piece.get_mut(part.place..part.place + number.len()) {
                    place.copy_from_slice(number);
                }
            }
        }
        let time = parts.iter().map(Part::seconds).min_by(f64::total_cmp);
        self.until = parts.iter().map(|p| p.end() as f64 / p.track.scale as f64).fold(self.until, f64::max);
        self.pictures_from = self.pictures_from.or(parts.iter().find(|p| p.track.has_pictures).map(Part::seconds));
        let sound = self.tracks.iter().find(|t| t.is_sound).copied();
        if let (Some(silence), Some(track), Some(time)) = (self.silence, sound, time) {
            let own = parts.iter().find(|p| p.track.number == track.number);
            // If there is none in this piece, it may still come in the next one.
            let until = own.map_or((time * track.scale as f64) as i64, |own| own.begin);
            let hole = until.saturating_sub(self.heard);
            if hole >= FRAME || hole > 0 && self.heard == 0 {
                self.fill(track, until, silence, out);
            }
            self.heard = own.map_or(self.heard, Part::end);
        }
        self.number(piece);
        let is_key = !self.tracks.iter().any(|t| t.has_pictures) || parts.iter().any(|p| p.track.has_pictures && p.is_key);
        time.map(|time| (time, is_key))
    }

    /// Puts silence into the hole that ends at `until`.
    fn fill(&mut self, track: Track, until: i64, silence: &[u8], out: &mut Vec<u8>) {
        let second = track.scale as i64;
        if until.saturating_sub(self.heard) <= LONGEST_SILENCE * second {
            while self.heard < until {
                // What is left for the last one is never less than a sample needs.
                let rest = until - self.heard;
                let ticks = if rest < 2 * SILENT_PIECE * second { rest } else { SILENT_PIECE * second };
                let Some(mut silent) = silent_piece(track.number, self.heard, ticks, silence) else { break };
                self.number(&mut silent);
                out.append(&mut silent);
                self.heard += ticks;
            }
        }
        self.heard = until;
    }

    /// They are counted, too.
    fn number(&mut self, piece: &mut [u8]) {
        let mut place = None;
        boxes(&Data(piece), 8, piece.len() as u64, |kind, from, _| {
            if &kind == b"mfhd" {
                place = Some(from as usize + 4);
            }
            place.is_none()
        });
        self.count += 1;
        if let Some(number) = place.and_then(|at| piece.get_mut(at..at + 4)) {
            number.copy_from_slice(&self.count.to_be_bytes());
        }
    }
}
#[cfg(test)]
pub mod tests {
    use super::*;

    impl Source for Vec<u8> {
        fn size(&self) -> Option<u64> {
            Data(self).size()
        }

        fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
            Data(self).read_at(buffer, at, stop)
        }
    }

    fn atom(kind: &[u8; 4], contents: &[&[u8]]) -> Vec<u8> {
        super::atom(kind, contents).unwrap()
    }

    fn track(number: u32, kind: &[u8; 4], scale: u32) -> Vec<u8> {
        let tkhd = atom(b"tkhd", &[&[0; 12], &number.to_be_bytes(), &[0; 68]]);
        let mdhd = atom(b"mdhd", &[&[0; 12], &scale.to_be_bytes(), &[0; 8]]);
        let hdlr = atom(b"hdlr", &[&[0; 8], kind, &[0; 13]]);
        atom(b"trak", &[&tkhd, &atom(b"mdia", &[&mdhd, &hdlr])])
    }

    pub fn mp4(kinds: &[&[u8; 4]]) -> Vec<u8> {
        let tracks: Vec<u8> = kinds.iter().enumerate().flat_map(|(i, kind)| track(i as u32 + 1, kind, 1000)).collect();
        [atom(b"ftyp", &[b"isom0000"]), atom(b"mdat", &[&[7; 5000]]), atom(b"moov", &[&atom(b"mvhd", &[&[0; 100]]), &tracks])].concat()
    }

    fn element(kind: &[u8], contents: &[u8]) -> Vec<u8> {
        // Always with a length of four bytes.
        [kind, &(contents.len() as u32 | 0x1000_0000).to_be_bytes(), contents].concat()
    }

    pub fn matroska(kinds: &[u8]) -> Vec<u8> {
        matroska_with(&kinds.iter().map(|kind| element(&[0x83], &[*kind])).collect::<Vec<_>>())
    }

    /// With what is said about each track.
    fn matroska_with(tracks: &[Vec<u8>]) -> Vec<u8> {
        let track = |about: &Vec<u8>| element(&[0xAE], &[element(&[0xD7], &[1]), about.clone()].concat());
        let tracks = element(&[0x16, 0x54, 0xAE, 0x6B], &tracks.iter().flat_map(track).collect::<Vec<_>>());
        let info = element(&[0x15, 0x49, 0xA9, 0x66], &[0; 40]);
        let cluster = element(&[0x1F, 0x43, 0xB6, 0x75], &[0; 900]);
        // The length of the whole is not known, as in films that were recorded live.
        let segment = [&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF][..], &info, &tracks, &cluster].concat();
        [element(&[0x1A, 0x45, 0xDF, 0xA3], b"webm...."), segment].concat()
    }

    pub fn avi(kinds: &[&[u8; 4]]) -> Vec<u8> {
        let chunk = |kind: &[u8; 4], contents: &[u8]| [kind, &(contents.len() as u32).to_le_bytes()[..], contents, &vec![0; contents.len() % 2]].concat();
        let list = |kind: &[u8; 4], contents: &[u8]| chunk(b"LIST", &[kind, contents].concat());
        let streams = kinds.iter().flat_map(|kind| list(b"strl", &[chunk(b"strh", &[&kind[..], &[0; 52]].concat()), chunk(b"strf", &[0; 41])].concat()));
        let header = list(b"hdrl", &[chunk(b"avih", &[0; 56]), streams.collect()].concat());
        chunk(b"RIFF", &[&b"AVI "[..], &header, &list(b"movi", &[0; 300])].concat())
    }

    #[test]
    fn headers_say_what_there_is() {
        let of = |video, audio, subtitles| Some(Tracks { video, audio, subtitles, unsupported_audio: false });
        assert_eq!(tracks(&mp4(&[b"vide", b"soun"])), of(true, true, false));
        assert_eq!(tracks(&mp4(&[b"vide", b"sbtl"])), of(true, false, true));
        assert_eq!(tracks(&mp4(&[])), of(false, false, false));
        assert_eq!(tracks(&matroska(&[1, 2, 2, 0x11])), of(true, true, true));
        assert_eq!(tracks(&matroska(&[1])), of(true, false, false));
        assert_eq!(tracks(&avi(&[b"vids", b"auds"])), of(true, true, false));
        assert_eq!(tracks(&avi(&[b"vids"])), of(true, false, false));
        // Another kind of file, one that ends too early, and one that leads nowhere.
        assert_eq!(tracks(&b"\x30\x26\xB2\x75\x8E\x66\xCF\x11 something".to_vec()), None);
        assert_eq!(tracks(&mp4(&[b"vide"])[..4000].to_vec()), None);
        assert_eq!((tracks(&vec![0; 4]), tracks(&Vec::new())), (None, None));
        let mut odd = mp4(&[b"vide"]);
        odd[16..20].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(tracks(&odd), None);
    }

    #[test]
    fn sound_that_windows_does_not_know_is_noticed() {
        let sound = |codec: &str| [element(&[0x83], &[2]), element(&[0x86], codec.as_bytes())].concat();
        let video = [element(&[0x83], &[1]), element(&[0x86], b"V_MPEG4/ISO/AVC")].concat();
        let is_unsupported = |sounds: &[Vec<u8>]| {
            let found = tracks(&matroska_with(&[std::slice::from_ref(&video), sounds].concat())).unwrap();
            assert_eq!((found.video, found.audio), (true, !sounds.is_empty()));
            found.unsupported_audio
        };
        for codec in ["A_VORBIS", "A_DTS", "A_DTS/LOSSLESS", "A_DTS/EXPRESS", "A_TRUEHD", "A_MLP", "A_REAL/COOK", "A_VORBIS\0\0"] {
            assert!(is_unsupported(&[sound(codec)]), "{codec}");
            // One that Windows knows is enough, wherever it is.
            for other in ["A_AAC", "A_OPUS"] {
                assert!(!is_unsupported(&[sound(codec), sound(other)]) && !is_unsupported(&[sound(other), sound(codec)]), "{codec} {other}");
            }
        }
        assert!(is_unsupported(&[sound("A_VORBIS"), sound("A_DTS"), sound("A_TRUEHD")]));
        for codec in ["A_AAC/MPEG4/LC/SBR", "A_OPUS", "A_FLAC", "A_MPEG/L3", "A_AC3", "A_EAC3", "A_PCM/INT/LIT", "A_VORBIS2", "A_DTSX", "a_vorbis", ""] {
            assert!(!is_unsupported(&[sound(codec)]), "{codec}");
        }
        // The name may come first, or not at all, and what is not sound does not count.
        let turned = [element(&[0x86], b"A_VORBIS"), element(&[0x83], &[2])].concat();
        assert!(is_unsupported(&[turned]) && !is_unsupported(&[]) && !is_unsupported(&[element(&[0x83], &[2])]));
        assert!(!tracks(&matroska_with(&[[element(&[0x83], &[1]), element(&[0x86], b"A_VORBIS")].concat()])).unwrap().unsupported_audio);
    }

    #[test]
    fn a_box_has_no_more_than_the_one_around_it() {
        let within = |data: &[u8], end: u64| {
            let mut found = Vec::new();
            boxes(&Data(data), 0, end, |_, from, to| {
                found.push((from, to));
                true
            });
            found
        };
        // The second one gives its length behind its name, because that is a long number.
        let data = [atom(b"free", &[&[0; 4]]), vec![0, 0, 0, 1], b"free".to_vec(), 500u64.to_be_bytes().to_vec(), vec![0; 30]].concat();
        assert_eq!([12, 19, 27, 28, 40].map(|end| within(&data, end)), [vec![(8, 12)], vec![(8, 12)], vec![(8, 12)], vec![(8, 12), (28, 28)], vec![(8, 12), (28, 40)]]);
    }

    fn head() -> Vec<u8> {
        [atom(b"ftyp", &[b"isom0000"]), atom(b"moov", &[&track(1, b"vide", 16000), &track(2, b"soun", 48000)])].concat()
    }

    /// So many samples of a track, the last one of which is a little longer. ffmpeg only says so if they are not all the same.
    fn part(track: u32, begin: i64, count: u32, each: u32, more: u32) -> Vec<u8> {
        let tfhd = atom(b"tfhd", &[&[0, 2, 0, 0x38], &track.to_be_bytes(), &each.to_be_bytes(), &[0; 8]]);
        let tfdt = atom(b"tfdt", &[&[1, 0, 0, 0], &begin.to_be_bytes()]);
        let samples: Vec<u8> = (1..=count).flat_map(|i| [each + if i == count { more } else { 0 }, 7]).flat_map(u32::to_be_bytes).collect();
        let flags: [u8; 4] = if more > 0 { [0, 0, 3, 5] } else { [0, 0, 0, 5] };
        let trun = atom(b"trun", &[&flags, &count.to_be_bytes(), &[0; 8], if more > 0 { &samples } else { &[] }]);
        atom(b"traf", &[&tfhd, &tfdt, &trun])
    }

    fn piece(number: u32, parts: &[Vec<u8>], film: &[u8]) -> Vec<u8> {
        [atom(b"moof", &[&atom(b"mfhd", &[&[0; 4], &number.to_be_bytes()]), &parts.concat()]), atom(b"mdat", &[film])].concat()
    }

    fn mended(mut mender: Mender, original: &[u8]) -> (Mender, Vec<u8>) {
        let mut out = Vec::new();
        assert!(mender.feed(original, &mut out));
        (mender, out)
    }

    #[test]
    fn films_from_the_middle_begin_at_zero() {
        // The pictures begin at 11.933 seconds, the sound later, and nothing gets out of step.
        let original = [
            head(),
            piece(1, &[part(1, 190928, 30, 1000, 2000), part(2, 598976, 60, 1024, 0)], &[1; 700]),
            piece(2, &[part(1, 222928, 5, 1000, 0), part(2, 660416, 1, 1024, 0)], &[2; 30]),
        ];
        let moved = |at: i64| at - 190928 * 3;
        let expected = [
            head(),
            piece(1, &[part(1, 0, 30, 1000, 2000), part(2, moved(598976), 60, 1024, 0)], &[1; 700]),
            piece(2, &[part(1, 32000, 5, 1000, 0), part(2, moved(660416), 1, 1024, 0)], &[2; 30]),
        ];
        // However it is cut on the way.
        for size in [1, 7, 100, 1 << 20] {
            let (mut mender, mut out) = (Mender::default(), Vec::new());
            for data in original.concat().chunks(size) {
                let before = mender.base();
                assert!(mender.feed(data, &mut out));
                assert!(before.is_none() || before == mender.base());
            }
            assert!(out == expected.concat(), "{size}");
            assert_eq!(mender.base(), Some(11.933));
            let second = (expected[0].len() + expected[1].len()) as u64;
            // The sound of the second one begins before its pictures.
            let time = moved(660416) as f64 / 48000.0;
            assert_eq!((mender.pieces.len(), mender.pieces[0].time, mender.pieces[1]), (2, 0.0, Piece { at: second, time, is_key: true }));
        }
        // A film may begin a little before zero.
        let early = [head(), piece(1, &[part(1, -1024, 30, 1024, 0)], &[3; 5]), piece(2, &[part(1, 29696, 1, 1024, 0)], &[4; 5])];
        let (mender, _) = mended(Mender::default(), &early.concat());
        assert!(mender.base() == Some(-0.064) && mender.pieces[1].time == 1.92);
        // What is no film is not waited for.
        assert!(!Mender::default().feed(&[0, 0, 0, 5, 1, 2, 3, 4, 5], &mut Vec::new()));
    }

    /// As if ffmpeg had made these pieces: where they are, when they begin, and whether they can be drawn alone.
    pub fn made(base: f64, pictures_from: Option<f64>, pieces: &[(u64, f64, bool)], until: f64) -> Mender {
        let pieces = pieces.iter().map(|(at, time, is_key)| Piece { at: *at, time: *time, is_key: *is_key }).collect();
        Mender { base: Some(((base * 1000.0) as i64, 1000)), pieces, pictures_from, until, ..Default::default() }
    }

    #[test]
    fn pieces_say_whether_they_need_others() {
        const ALONE: u32 = 0x0200_0000;
        const NOT_ALONE: u32 = 0x0101_0000;
        // What is said of all samples, of the first one, and of each of them.
        let part = |track: u32, usual: Option<u32>, first: Option<u32>, each: Option<u32>| {
            let long = |number: Option<u32>| number.map(u32::to_be_bytes).into_iter().flatten().collect::<Vec<u8>>();
            let tfhd = atom(b"tfhd", &[&[0, 2, 0, 0x18 | if usual.is_some() { 0x20 } else { 0 }], &track.to_be_bytes(), &1000u32.to_be_bytes(), &[0; 4], &long(usual)]);
            let flags = [0, 0, if each.is_some() { 7 } else { 0 }, if first.is_some() { 5 } else { 1 }];
            let trun = atom(b"trun", &[&flags, &1u32.to_be_bytes(), &[0; 4], &long(first), &if each.is_some() { [1000u32.to_be_bytes(), [0xFF; 4]].concat() } else { vec![] }, &long(each)]);
            atom(b"traf", &[&tfhd, &atom(b"tfdt", &[&[0; 8]]), &trun])
        };
        let sound = || part(2, Some(ALONE), None, None);
        let is_key = |parts: &[Vec<u8>]| mended(Mender::default(), &[head(), piece(1, parts, &[1; 9])].concat()).0.pieces[0].is_key;
        for (first, expected) in [(ALONE, true), (NOT_ALONE, false)] {
            let other = Some(ALONE ^ NOT_ALONE ^ first);
            for own in [part(1, Some(first), None, None), part(1, other, Some(first), None), part(1, other, None, Some(first))] {
                assert_eq!((is_key(&[own.clone(), sound()]), is_key(&[own])), (expected, expected));
            }
        }
        // Nobody says so, or there are no pictures in this one.
        assert!(!is_key(&[part(1, None, None, None), sound()]) && !is_key(&[sound()]));
        // Sound never needs anything else.
        let alone = [atom(b"moov", &[&track(2, b"soun", 48000)]), piece(1, &[sound()], &[1; 9])].concat();
        assert!(mended(Mender::default(), &alone).0.pieces[0].is_key);
    }

    #[test]
    fn holes_in_the_sound_are_filled_with_silence() {
        let pictures = |second: i64| part(1, second * 16000, 25, 640, 0);
        let sound = |begin: i64, count: u32| part(2, begin, count, 1024, 0);
        // It begins after two and a half seconds, stops after four and goes on after seven.
        let begin = 48000 * 5 / 2;
        let original = [
            vec![pictures(0)],
            vec![pictures(1)],
            vec![pictures(2), sound(begin, 23)],
            vec![pictures(3), sound(begin + 23 * 1024 + 5, 46)],
            vec![pictures(4)],
            vec![pictures(5)],
            vec![pictures(6)],
            vec![pictures(7), sound(48000 * 7, 46)],
        ];
        let original: Vec<Vec<u8>> = original.iter().map(|parts| piece(9, parts, &[1; 10])).collect();
        let (mender, out) = mended(Mender::new(SILENCE[0]), &[head(), original.concat()].concat());
        // Everything with sound in the order in which it comes, in ticks.
        let (mut heard, mut numbers, mut at) = (Vec::new(), Vec::new(), head().len());
        while at < out.len() {
            let length = u32::from_be_bytes(out[at..at + 4].try_into().unwrap()) as usize;
            let moof = &out[at..at + length];
            numbers.push(u32::from_be_bytes(moof[20..24].try_into().unwrap()));
            heard.extend(mender.parts(moof).iter().filter(|p| p.track.is_sound).map(|p| (p.begin, p.begin + p.length)));
            at += length;
            at += u32::from_be_bytes(out[at..at + 4].try_into().unwrap()) as usize;
        }
        let stops = begin + 69 * 1024 + 5;
        let expected = [
            (0, 48000),
            (48000, begin),
            (begin, begin + 23 * 1024),
            (begin + 23 * 1024 + 5, stops),
            (stops, 48000 * 4),
            (48000 * 4, 48000 * 5),
            (48000 * 5, 48000 * 6),
            (48000 * 6, 48000 * 7),
            (48000 * 7, 48000 * 7 + 46 * 1024),
        ];
        assert_eq!(heard, expected);
        assert_eq!(numbers, (1..=14).collect::<Vec<_>>());
        // The pieces of the film itself are still found.
        for (i, piece) in mender.pieces.iter().enumerate() {
            assert!((piece.time - i as f64).abs() < 0.02 && &out[piece.at as usize + 4..][..4] == b"moof", "{i}: {piece:?}");
        }
        assert_eq!(mender.pictures_from, Some(0.0));
        // Where the sound begins a moment after the pictures, there is silence as well.
        let (_, out) = mended(Mender::new(SILENCE[1]), &[head(), piece(1, &[pictures(0), sound(700, 46)], &[1; 10])].concat());
        let silent = silent_piece(2, 0, 700, SILENCE[1]).unwrap();
        assert_eq!(out.len(), head().len() + silent.len() + original[2].len());
        assert!(silent.ends_with(SILENCE[1]) && silent[silent.len() - SILENCE[1].len() - 4..].starts_with(b"mdat"));
        // Films without sound do not need any.
        let alone = [atom(b"moov", &[&track(1, b"vide", 16000)]), piece(1, &[pictures(0)], &[]), piece(2, &[pictures(9)], &[])].concat();
        assert!(mended(Mender::new(SILENCE[0]), &alone).1 == alone);
    }

    #[test]
    fn a_clock_that_jumps_does_not_take_all_the_memory() {
        let pictures = |second: i64| part(1, second * 16000, 25, 640, 0);
        let sound = |second: i64| part(2, second * 48000, 46, 1024, 0);
        let film = |second: i64| [head(), piece(1, &[pictures(0), sound(0)], &[1; 10]), piece(2, &[pictures(second), sound(second)], &[1; 10])].concat();
        // The longest hole that is still filled, in more than one piece, and one that is a second longer.
        let (mender, filled) = mended(Mender::new(SILENCE[0]), &film(LONGEST_SILENCE));
        let holes = filled.windows(4).filter(|w| *w == b"moof").count() - 2;
        assert_eq!((holes as i64, mender.heard), (LONGEST_SILENCE / SILENT_PIECE - 1, LONGEST_SILENCE * 48000 + 46 * 1024));
        assert!(filled.len() < 2 << 20, "{}", filled.len());
        // Ten hours, and almost as far as a number can say.
        for second in [LONGEST_SILENCE + 2, 36_000, i64::MAX / 48_000] {
            let original = film(second);
            let (mender, out) = mended(Mender::new(SILENCE[1]), &original);
            assert_eq!((out.len(), mender.pieces.len()), (original.len(), 2), "{second}");
        }
        assert!((mender.until - (LONGEST_SILENCE as f64 + 1.0)).abs() < 0.01, "{}", mender.until);
    }

    #[test]
    fn odd_pieces_do_no_harm() {
        let tfhd = atom(b"tfhd", &[&[0, 2, 0, 8], &1u32.to_be_bytes(), &u32::MAX.to_be_bytes()]);
        let moof = |parts: &[&[u8]]| [atom(b"moof", &[&atom(b"mfhd", &[&[0; 8]]), &atom(b"traf", parts)]), atom(b"mdat", &[b"x"])].concat();
        // The time is said to be there, but the piece ends before it, or something else follows.
        for times in [&[0u8, 0, 0, 0][..], &[0, 0, 0, 0, 1, 2], &[1, 0, 0, 0, 0, 0, 0, 1], &[]] {
            for more in [&[][..], &atom(b"free", &[])] {
                let original = [head(), moof(&[&tfhd, &atom(b"tfdt", &[times]), more])].concat();
                let (mender, out) = mended(Mender::new(SILENCE[0]), &original);
                assert!(mender.base().is_none() && mender.pieces.is_empty() && out.len() == original.len(), "{times:?}");
            }
        }
        // Four billion samples that take as long as possible, said once for all of them.
        let tfdt = atom(b"tfdt", &[&[0; 4], &7u32.to_be_bytes()]);
        let trun = atom(b"trun", &[&[0; 4], &u32::MAX.to_be_bytes()]);
        let (mender, _) = mended(Mender::new(SILENCE[0]), &[head(), moof(&[&tfhd, &tfdt, &trun, &trun])].concat());
        assert!(mender.pieces.len() == 1 && mender.until > 1e14);
        // A short number stays a short one.
        let early = [head(), moof(&[&tfhd, &tfdt]), moof(&[&tfhd, &atom(b"tfdt", &[&[0; 4], &16007u32.to_be_bytes()])])].concat();
        let (mender, _) = mended(Mender::default(), &early);
        assert_eq!(mender.pieces.iter().map(|p| p.time).collect::<Vec<_>>(), [0.0, 1.0]);
    }
}
