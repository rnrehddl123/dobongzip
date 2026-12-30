//! What picture files say about the picture in them. Every kind of file keeps that in places of its own, but what is written
//! there is much the same in all of them.

use std::collections::{HashMap, HashSet};

use dz_engine::lang::tr;
use dz_engine::trf;

use crate::containers::{boxes, Data};
use crate::drawing::{self, Drawing};
use crate::exif::{self, Exif, List, Value};
use crate::inflate;
use crate::markup::{self, Event, Markup};

#[derive(Clone, Debug, Default)]
pub struct Found {
    /// "PNG". Empty if it is something else than what is read here.
    pub format: &'static str,
    /// As it is stored, which may be lying on its side.
    size: Option<(u32, u32)>,
    /// Whether it says by itself, apart from what the camera has noted, that it lies on its side.
    is_sideways: Option<bool>,
    /// "RGB", "8비트"
    pub colors: Vec<String>,
    /// Name of the color space.
    pub profile: Option<String>,
    /// Pixels per inch.
    pub density: Option<u32>,
    /// How many pictures an animation has, and how many seconds they take.
    pub frames: Option<(u32, f64)>,
    pub exif: Option<Exif>,
    /// What programs of Adobe and many others write, with the names that it has there: "dc:title".
    pub xmp: Vec<(String, String)>,
    /// Texts of any kind with their names.
    pub texts: Vec<(String, String)>,
    /// Somebody has signed where it comes from. Who that was may stay unknown.
    pub signature: Option<String>,
    /// So much more may be unpacked, or read as XMP.
    room: usize,
}

/// Nobody writes longer texts than this into a picture.
const LONGEST: usize = 16 << 20;
/// Nor so many of them.
const MOST: usize = 400;
/// Small files can lead to texts without end, by packing them or by naming the same place again and again.
const ALL: usize = 4 * LONGEST;
/// Together with everything that a property lies in, and how much that may be.
const LONGEST_NAME: usize = 1000;
const DEEPEST: usize = 50;

/// The number at this place, with its largest byte first.
pub fn large(data: &[u8], at: usize, count: usize) -> Option<usize> {
    Some(data.get(at..at.checked_add(count)?)?.iter().fold(0, |n, b| n << 8 | *b as usize))
}

/// The same with its smallest byte first.
pub fn small(data: &[u8], at: usize, count: usize) -> Option<usize> {
    Some(data.get(at..at.checked_add(count)?)?.iter().rev().fold(0, |n, b| n << 8 | *b as usize))
}

/// So many bytes from here on, or `None` if there are not that many.
fn part(data: &[u8], at: usize, count: usize) -> Option<&[u8]> {
    data.get(at..at.checked_add(count)?)
}

/// What stands in front of the next zero, and what follows after it.
fn ended(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = data.iter().position(|b| *b == 0)?;
    Some((&data[..at], &data[at + 1..]))
}

/// By the rules these are letters of Western Europe with one byte each. Most programs write UTF-8 all the same.
fn letters(data: &[u8]) -> String {
    std::str::from_utf8(data).map_or_else(|_| data.iter().map(|b| *b as char).collect(), str::to_string)
}

fn position(data: &[u8], wanted: &[u8]) -> Option<usize> {
    data.windows(wanted.len()).position(|w| w == wanted)
}

fn bits(depth: usize) -> String {
    trf!("{depth}비트", "{depth}-bit")
}

fn gray() -> String {
    tr("흑백", "Grayscale").to_string()
}

impl Found {
    pub fn read(data: &[u8]) -> Found {
        let mut found = Found { room: ALL, ..Default::default() };
        // Whatever breaks off in the middle has told us something before that.
        let _ = match data {
            [0x89, b'P', b'N', b'G', _, _, _, _, rest @ ..] => found.png(rest),
            [0xFF, 0xD8, 0xFF, ..] => found.jpeg(data),
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', rest @ ..] => found.webp(rest),
            [b'G', b'I', b'F', b'8', ..] => found.gif(data),
            [b'B', b'M', ..] => found.bmp(data),
            [b'8', b'B', b'P', b'S', ..] => found.psd(data),
            [_, _, _, _, b'f', b't', b'y', b'p', ..] | [_, _, _, _, b'J', b'X', b'L', b' ', ..] | [_, _, _, _, b'j', b'P', ..] => found.boxes(data),
            [0xFF, 0x0A, ..] => {
                found.format = "JPEG XL";
                Some(())
            }
            [0xFF, 0x4F, 0xFF, 0x51, ..] => found.jpeg_2000(data),
            [0x76, 0x2F, 0x31, 0x01, rest @ ..] => found.exr(rest),
            [b'q', b'o', b'i', b'f', rest @ ..] => found.qoi(rest),
            [b'P', b'1'..=b'6', b, ..] if b.is_ascii_whitespace() || *b == b'#' => found.portable(data),
            _ if data.starts_with(b"FUJIFILMCCD-RAW") => found.fuji(data),
            _ if data.starts_with(b"#?RADIANCE") || data.starts_with(b"#?RGBE") => found.radiance(data),
            _ => found.tiff(data).or_else(|| found.drawing(data)).or_else(|| found.targa(data)),
        };
        found
    }

    /// The size of the picture when it stands upright.
    pub fn size(&self) -> Option<(u32, u32)> {
        let is_noted = || self.exif.as_ref().and_then(|exif| exif.turn()).is_some_and(|turn| turn >= 5);
        self.size_if(self.is_sideways.unwrap_or_else(is_noted))
    }

    /// The same for somebody who does not go by the notes of the camera.
    pub fn shown_size(&self) -> Option<(u32, u32)> {
        self.size_if(self.is_sideways == Some(true))
    }

    fn size_if(&self, is_sideways: bool) -> Option<(u32, u32)> {
        self.size.map(|(w, h)| if is_sideways { (h, w) } else { (w, h) }).filter(|(w, h)| *w > 0 && *h > 0)
    }

    /// One of the things that programs of Adobe write.
    pub fn property(&self, name: &str) -> Option<&str> {
        self.xmp.iter().find(|(own, _)| own == name).map(|(_, value)| value.as_str())
    }

    fn read_exif(&mut self, data: &[u8]) {
        if self.exif.is_none() {
            self.exif = Exif::read(data);
        }
    }

    /// Some files say first how far it is to where that begins.
    fn read_exif_behind(&mut self, data: &[u8]) -> Option<()> {
        self.read_exif(data.get(large(data, 0, 4)?.checked_add(4)?..)?);
        Some(())
    }

    fn read_xmp(&mut self, data: &[u8]) {
        if self.xmp.is_empty() {
            let data = &data[..data.len().min(LONGEST).min(self.room)];
            self.room -= data.len();
            self.xmp = properties(&markup::text_of(data));
        }
    }

    fn unpack(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        let text = inflate::zlib(data, LONGEST.min(self.room));
        // Those that are too long or damaged have taken their time as well.
        self.room -= text.as_ref().map_or(self.room / 4, Vec::len);
        text
    }

    fn read_profile(&mut self, data: &[u8]) {
        self.profile = self.profile.take().or_else(|| profile_name(data));
    }

    fn read_signature(&mut self, data: &[u8]) {
        if self.signature.as_ref().is_none_or(String::is_empty) {
            self.signature = Some(signer(data).unwrap_or_default());
        }
    }

    fn add_text(&mut self, name: String, text: String) {
        if self.texts.len() < MOST && !text.trim().is_empty() {
            self.texts.push((name, text));
        }
    }

    // ---- PNG ----

    fn png(&mut self, mut data: &[u8]) -> Option<()> {
        self.format = "PNG";
        let (mut frames, mut seconds) = (1, 0.0);
        loop {
            let length = large(data, 0, 4)?;
            let (kind, body) = (part(data, 4, 4)?, part(data, 8, length)?);
            match kind {
                b"acTL" => frames = large(body, 0, 4).unwrap_or(1),
                b"fcTL" => {
                    if let (Some(above), Some(below)) = (large(body, 20, 2), large(body, 22, 2)) {
                        seconds += above as f64 / if below == 0 { 100.0 } else { below as f64 };
                    }
                }
                _ => _ = self.png_chunk(kind, body),
            }
            if frames > 1 {
                self.frames = Some((frames as u32, seconds));
            }
            data = data.get(length.checked_add(12)?..)?;
        }
    }

    /// `None` if something is wrong with it. Others that are good may still follow.
    fn png_chunk(&mut self, kind: &[u8], body: &[u8]) -> Option<()> {
        match kind {
            b"IHDR" => {
                self.size = Some((large(body, 0, 4)? as u32, large(body, 4, 4)? as u32));
                let (depth, kind) = (large(body, 8, 1)?, large(body, 9, 1)?);
                let kind = match kind {
                    0 => gray(),
                    3 => tr("팔레트", "Palette").to_string(),
                    4 => format!("{} + {}", gray(), tr("투명도", "alpha")),
                    6 => "RGBA".to_string(),
                    _ => "RGB".to_string(),
                };
                self.colors = vec![kind, bits(depth)];
            }
            b"tEXt" => {
                let (name, text) = ended(body)?;
                self.png_text(letters(name), letters(text));
            }
            b"zTXt" => {
                let (name, packed) = ended(body)?;
                let text = self.unpack(packed.get(1..)?)?;
                self.png_text(letters(name), letters(&text));
            }
            b"iTXt" => {
                let (name, rest) = ended(body)?;
                let is_packed = *rest.first()? == 1;
                // The language, and the name in that language.
                let (_, rest) = ended(rest.get(2..)?)?;
                let (_, text) = ended(rest)?;
                let unpacked = if is_packed { Some(self.unpack(text)?) } else { None };
                self.png_text(letters(name), String::from_utf8_lossy(unpacked.as_deref().unwrap_or(text)).into_owned());
            }
            b"eXIf" => self.read_exif(body),
            b"iCCP" => {
                let (name, packed) = ended(body)?;
                if let Some(profile) = self.unpack(packed.get(1..)?) {
                    self.read_profile(&profile);
                }
                self.profile = self.profile.take().or(Some(letters(name)));
            }
            b"sRGB" => self.profile = self.profile.take().or(Some("sRGB".into())),
            // Pixels in a meter.
            b"pHYs" if body.get(8) == Some(&1) => self.density = Some((large(body, 0, 4)? as f64 * 0.0254).round() as u32).filter(|density| *density > 1),
            b"caBX" => self.read_signature(body),
            _ => {}
        }
        Some(())
    }

    fn png_text(&mut self, name: String, text: String) {
        // Older programs write as digits what they have found in other files: a line with the name, one with the length.
        let digits = || {
            let digits: Vec<u8> = text.trim_start().splitn(3, '\n').nth(2)?.bytes().filter_map(|b| (b as char).to_digit(16)).map(|d| d as u8).collect();
            Some(digits.as_chunks::<2>().0.iter().map(|pair| pair[0] << 4 | pair[1]).collect::<Vec<u8>>())
        };
        const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
        match name.strip_prefix("Raw profile type ") {
            Some("exif" | "APP1" | "app1" | "xmp") => {
                let data = digits().unwrap_or_default();
                if let Some(text) = data.strip_prefix(XMP).or(Some(&data[..]).filter(|data| data.starts_with(b"<"))) {
                    self.read_xmp(text);
                } else {
                    self.read_exif(&data);
                }
            }
            Some(_) => {}
            None if name == "XML:com.adobe.xmp" => self.read_xmp(text.as_bytes()),
            None => self.add_text(name, text),
        }
    }

    // ---- JPEG ----

    fn jpeg(&mut self, data: &[u8]) -> Option<()> {
        self.format = "JPEG";
        // Profiles that are too long for one part come in several.
        let mut profile = Vec::new();
        let mut at = 2;
        while let Some([0xFF, kind]) = part(data, at, 2) {
            match kind {
                // Any number of these may stand between two parts, and nothing belongs to the others.
                0xFF => {
                    at += 1;
                    continue;
                }
                0x01 | 0xD0..=0xD8 => {
                    at += 2;
                    continue;
                }
                // The picture itself begins.
                0xD9 | 0xDA => break,
                _ => {}
            }
            let Some(length) = large(data, at + 2, 2) else { break };
            let Some(body) = part(data, at + 4, length.saturating_sub(2)) else { break };
            match kind {
                0xC0..=0xCF if !matches!(kind, 0xC4 | 0xC8 | 0xCC) => _ = self.jpeg_frame(*kind, body),
                0xE0 if body.starts_with(b"JFIF\0") => {
                    self.density = match (body.get(7), large(body, 8, 2)) {
                        (Some(1), Some(density)) => Some(density as u32),
                        (Some(2), Some(density)) => Some((density as f64 * 2.54).round() as u32),
                        _ => None,
                    }
                    .filter(|density| *density > 1);
                }
                0xE1 if body.starts_with(b"Exif\0") => self.read_exif(body),
                0xE1 => {
                    if let Some(text) = body.strip_prefix(b"http://ns.adobe.com/xap/1.0/\0") {
                        self.read_xmp(text);
                    }
                }
                // After the name come the number of the part and how many there are.
                0xE2 if body.starts_with(b"ICC_PROFILE\0") => profile.extend_from_slice(body.get(14..).unwrap_or_default()),
                0xEB if position(&body[..body.len().min(200)], b"c2pa").is_some() || self.signature.is_some() => self.read_signature(body),
                0xED => {
                    if let Some(parts) = body.strip_prefix(b"Photoshop 3.0\0") {
                        self.photoshop(parts);
                    }
                }
                0xFE => self.add_text("Comment".into(), exif::text(body)),
                _ => {}
            }
            at += 2 + length.max(2);
        }
        self.read_profile(&profile);
        Some(())
    }

    fn jpeg_frame(&mut self, kind: u8, body: &[u8]) -> Option<()> {
        self.size = Some((large(body, 3, 2)? as u32, large(body, 1, 2)? as u32));
        let count = large(body, 5, 1)?;
        let name = match count {
            1 => gray(),
            // The colors of most have fewer pixels than what is light and dark.
            3 => match (body.get(7)?, body.get(10)?) {
                (0x22, 0x11) => "YCbCr 4:2:0".into(),
                (0x21, 0x11) | (0x22, 0x12) => "YCbCr 4:2:2".into(),
                (0x41, 0x11) => "YCbCr 4:1:1".into(),
                (0x12, 0x11) => "YCbCr 4:4:0".into(),
                (a, b) if a == b => "YCbCr 4:4:4".into(),
                _ => "YCbCr".to_string(),
            },
            4 => "CMYK".into(),
            _ => return None,
        };
        self.colors = vec![name, bits(large(body, 0, 1)?)];
        match kind {
            0xC2 | 0xC6 | 0xCA | 0xCE => self.colors.push(tr("프로그레시브", "progressive").into()),
            0xC3 | 0xC7 | 0xCB | 0xCF => self.colors.push(tr("무손실", "lossless").into()),
            _ => {}
        }
        Some(())
    }

    /// Parts with a number each. Photoshop puts all kinds of things there, also into the files of others.
    fn photoshop(&mut self, mut data: &[u8]) -> Option<()> {
        for _ in 0..MOST {
            let number = large(data, 4, 2)?;
            // The name and its length take up an even number of bytes.
            let at = 6 + (large(data, 6, 1)? + 1).next_multiple_of(2);
            let length = large(data, at, 4)?;
            let body = part(data, at + 4, length)?;
            match number {
                1039 => self.read_profile(body),
                1058 => self.read_exif(body),
                1060 => self.read_xmp(body),
                _ => {}
            }
            data = data.get((at + 4 + length).next_multiple_of(2)..)?;
        }
        Some(())
    }

    fn psd(&mut self, data: &[u8]) -> Option<()> {
        self.format = if large(data, 4, 2)? == 2 { "PSB" } else { "PSD" };
        self.size = Some((large(data, 18, 4)? as u32, large(data, 14, 4)? as u32));
        let name = match large(data, 24, 2)? {
            0 => tr("비트맵", "Bitmap"),
            1 => tr("흑백", "Grayscale"),
            2 => tr("팔레트", "Palette"),
            3 => "RGB",
            4 => "CMYK",
            9 => "Lab",
            _ => "",
        };
        self.colors = vec![name.to_string(), bits(large(data, 22, 2)?)];
        self.colors.retain(|name| !name.is_empty());
        let at = large(data, 26, 4)?.checked_add(30)?;
        self.photoshop(part(data, at.checked_add(4)?, large(data, at, 4)?)?)
    }

    // ---- WebP and GIF ----

    fn webp(&mut self, mut data: &[u8]) -> Option<()> {
        self.format = "WebP";
        let (mut frames, mut seconds) = (0, 0.0);
        loop {
            let length = small(data, 4, 4)?;
            let (kind, body) = (part(data, 0, 4)?, part(data, 8, length)?);
            if let Some(time) = small(body, 12, 3).filter(|_| kind == b"ANMF") {
                (frames, seconds) = (frames + 1, seconds + time as f64 / 1000.0);
            }
            if frames > 1 {
                self.frames = Some((frames, seconds));
            }
            let _ = self.webp_chunk(kind, body);
            data = data.get(length.checked_add(8)?.next_multiple_of(2)..)?;
        }
    }

    /// `None` if something is wrong with it, as in a PNG file.
    fn webp_chunk(&mut self, kind: &[u8], body: &[u8]) -> Option<()> {
        let (lossy, lossless) = (tr("손실 압축", "lossy"), tr("무손실", "lossless"));
        let mut pack = |name: &str, has_alpha: bool| {
            if self.colors.is_empty() {
                self.colors = vec![if has_alpha { "RGBA" } else { "RGB" }.to_string(), bits(8), name.to_string()];
            }
        };
        match kind {
            b"VP8X" => self.size = Some((small(body, 4, 3)? as u32 + 1, small(body, 7, 3)? as u32 + 1)),
            b"VP8 " => {
                pack(lossy, false);
                self.size = self.size.or(Some((small(body, 6, 2)? as u32 & 0x3FFF, small(body, 8, 2)? as u32 & 0x3FFF)));
            }
            // What can be seen through comes first, and the rest after it.
            b"ALPH" => pack(lossy, true),
            b"VP8L" => {
                let both = small(body, 1, 4)? as u32;
                pack(lossless, both >> 28 & 1 == 1);
                self.size = self.size.or(Some(((both & 0x3FFF) + 1, (both >> 14 & 0x3FFF) + 1)));
            }
            b"ANMF" => match part(body, 16, 4)? {
                b"VP8L" => pack(lossless, true),
                b"ALPH" => pack(lossy, true),
                _ => pack(lossy, false),
            },
            b"EXIF" => self.read_exif(body),
            b"XMP " => self.read_xmp(body),
            b"ICCP" => self.read_profile(body),
            b"C2PA" => self.read_signature(body),
            _ => {}
        }
        Some(())
    }

    fn gif(&mut self, data: &[u8]) -> Option<()> {
        self.format = "GIF";
        self.size = Some((small(data, 6, 2)? as u32, small(data, 8, 2)? as u32));
        // Sizes of lists of colors are powers of two.
        let colors = |flags: usize| if flags & 0x80 == 0 { 0 } else { 2 << (flags & 7) };
        let flags = large(data, 10, 1)?;
        self.colors = vec![tr("팔레트", "Palette").to_string()];
        if colors(flags) > 0 {
            self.colors.push(trf!("{}색", "{} colors", colors(flags)));
        }
        let (mut at, mut frames, mut seconds) = (13 + colors(flags) * 3, 0, 0.0);
        /// What comes in small pieces with their lengths in front of them, and where that ends.
        fn pieces(data: &[u8], mut at: usize, mut each: impl FnMut(&[u8])) -> Option<usize> {
            loop {
                let length = *data.get(at)? as usize;
                if length == 0 {
                    return Some(at + 1);
                }
                each(part(data, at + 1, length)?);
                at += 1 + length;
            }
        }
        loop {
            match large(data, at, 1)? {
                0x21 => {
                    let (kind, mut whole) = (large(data, at + 1, 1)?, Vec::new());
                    let start = at + 2;
                    at = pieces(data, start, |piece| if kind != 0xFF && whole.len() < LONGEST { whole.extend_from_slice(piece) })?;
                    match kind {
                        // Nobody shows them faster than that.
                        0xF9 => seconds += small(&whole, 1, 2).map_or(0.0, |time| if time < 2 { 0.1 } else { time as f64 / 100.0 }),
                        0xFE => self.add_text("Comment".into(), exif::text(&whole)),
                        // That one does not come in pieces. If something is wrong with it, it may be over before it begins.
                        0xFF if part(data, start + 1, 11) == Some(b"XMP DataXMP") => {
                            let text = data.get(start + 12..at).unwrap_or_default();
                            let end = position(text, b"</x:xmpmeta>").map_or(text.len(), |end| end + 12);
                            self.read_xmp(&text[..end]);
                        }
                        _ => {}
                    }
                }
                0x2C => {
                    frames += 1;
                    at = pieces(data, at + 11 + colors(large(data, at + 9, 1)?) * 3, |_| {})?;
                }
                _ => return Some(()),
            }
            if frames > 1 {
                self.frames = Some((frames, seconds));
            }
        }
    }

    // ---- the others ----

    fn bmp(&mut self, data: &[u8]) -> Option<()> {
        // Two letters alone say little.
        let header = small(data, 14, 4).filter(|length| (12..=124).contains(length))?;
        self.format = "BMP";
        if header >= 40 {
            self.size = Some((small(data, 18, 4)? as u32, (small(data, 22, 4)? as i32).unsigned_abs()));
            self.colors = vec![bits(small(data, 28, 2)?)];
        }
        Some(())
    }

    /// These cameras put a photo of the usual kind in front of their own data. It knows when and how it was taken, but it may be
    /// smaller than what the camera has seen.
    fn fuji(&mut self, data: &[u8]) -> Option<()> {
        self.format = "RAF";
        let mut photo = Found { room: self.room, ..Default::default() };
        photo.jpeg(part(data, large(data, 84, 4)?, large(data, 88, 4)?)?);
        *self = Found { format: self.format, exif: photo.exif, xmp: photo.xmp, texts: photo.texts, room: photo.room, ..Default::default() };
        Some(())
    }

    /// Also the raw data of most cameras, which have made something of their own out of it.
    fn tiff(&mut self, data: &[u8]) -> Option<()> {
        self.read_exif(data);
        let exif = self.exif.clone()?;
        let bytes = |number: u16| if let Some(Value::Bytes(bytes)) = exif.get(List::Picture, number) { Some(bytes) } else { None };
        self.format = if data.starts_with(b"II\xBC\x01") { "JPEG XR" } else { "TIFF" };
        self.size = exif.stored_size();
        self.read_xmp(bytes(0x02BC).map_or(&[], Vec::as_slice));
        self.read_profile(bytes(0x8773).map_or(&[], Vec::as_slice));
        Some(())
    }

    /// What renderers write. A list of names, kinds and lengths comes first, and an empty name ends it.
    fn exr(&mut self, data: &[u8]) -> Option<()> {
        self.format = "OpenEXR";
        let mut rest = data.get(4..)?;
        loop {
            let (name, after) = ended(rest).filter(|(name, _)| !name.is_empty())?;
            let (kind, after) = ended(after)?;
            let length = small(after, 0, 4)?;
            let value = part(after, 4, length)?;
            match name {
                b"displayWindow" => {
                    // The first and the last pixel, both of which belong to it.
                    let [left, top, right, bottom] = [0, 4, 8, 12].map(|at| small(value, at, 4).map(|n| n as u32 as i32 as i64));
                    let length = |first: i64, last: i64| u32::try_from(last - first + 1).ok();
                    self.size = Some((length(left?, right?)?, length(top?, bottom?)?));
                }
                b"channels" => self.exr_channels(value),
                _ if kind == b"string" => self.add_text(letters(name), letters(value)),
                _ => {}
            }
            rest = after.get(length.checked_add(4)?..)?;
        }
    }

    fn exr_channels(&mut self, mut data: &[u8]) {
        let (mut names, mut depth) = (Vec::new(), 0);
        while let Some((name, after)) = ended(data).filter(|(name, _)| !name.is_empty() && names.len() < MOST) {
            names.push(name);
            // The others are half as long as those of most programs.
            depth = depth.max(if small(after, 0, 4) == Some(1) { 16 } else { 32 });
            data = after.get(16..).unwrap_or_default();
        }
        let has = |name: &[u8]| names.contains(&name);
        let kind = match (has(b"R") && has(b"G") && has(b"B"), has(b"A")) {
            (true, true) => "RGBA".to_string(),
            (true, false) => "RGB".to_string(),
            _ if has(b"Y") => gray(),
            _ => String::new(),
        };
        self.colors = vec![kind, if depth > 0 { bits(depth) } else { String::new() }];
        self.colors.retain(|name| !name.is_empty());
    }

    /// Some lines of text, an empty one, and one like "-Y 480 +X 640".
    fn radiance(&mut self, data: &[u8]) -> Option<()> {
        self.format = "Radiance HDR";
        self.colors = vec!["RGBE".into(), bits(32)];
        let text = letters(&data[..data.len().min(64 << 10)]);
        let (notes, rest) = text.split_once("\n\n")?;
        for (name, value) in notes.lines().filter_map(|line| line.split_once('=')) {
            self.add_text(name.trim().to_string(), value.trim().to_string());
        }
        let words: Vec<&str> = rest.lines().next()?.split_whitespace().collect();
        let length = |axis: char| words.chunks(2).find(|two| two[0].ends_with(axis))?.get(1)?.parse().ok();
        self.size = Some((length('X')?, length('Y')?));
        Some(())
    }

    fn qoi(&mut self, data: &[u8]) -> Option<()> {
        self.format = "QOI";
        self.size = Some((large(data, 0, 4)? as u32, large(data, 4, 4)? as u32));
        self.colors = vec![if large(data, 8, 1)? == 4 { "RGBA" } else { "RGB" }.into(), bits(8)];
        self.profile = (data.get(9) == Some(&0)).then(|| "sRGB".to_string());
        Some(())
    }

    /// Numbers as text come first: how wide and how high it is, and the largest one for a color. Remarks may stand between them.
    fn portable(&mut self, data: &[u8]) -> Option<()> {
        let head = letters(&data[2..data.len().min(4 << 10)]);
        let mut numbers = head.lines().flat_map(|line| line.split('#').next().unwrap_or_default().split_whitespace()).map_while(|word| word.parse::<u32>().ok());
        let size = (numbers.next()?, numbers.next()?);
        let (format, kind) = match data[1] {
            b'1' | b'4' => ("PBM", tr("비트맵", "Bitmap").to_string()),
            b'2' | b'5' => ("PGM", gray()),
            _ => ("PPM", "RGB".to_string()),
        };
        self.format = format;
        self.size = Some(size);
        self.colors = vec![kind, bits(if format == "PBM" { 1 } else if numbers.next()? > 255 { 16 } else { 8 })];
        Some(())
    }

    /// The picture alone, without the boxes that are mostly around it.
    fn jpeg_2000(&mut self, data: &[u8]) -> Option<()> {
        self.format = "JPEG 2000";
        let length = |at: usize| Some((large(data, at, 4)?.checked_sub(large(data, at + 8, 4)?)?) as u32);
        self.size = Some((length(8)?, length(12)?));
        Some(())
    }

    /// Lines and areas as text, which may be packed.
    fn drawing(&mut self, data: &[u8]) -> Option<()> {
        let data = drawing::unpacked(data)?;
        if !drawing::is_drawing(&data) {
            return None;
        }
        self.format = "SVG";
        self.colors = vec![tr("벡터", "Vector").into()];
        self.size = Some(Drawing::read(&data)?.whole_size());
        Some(())
    }

    /// These say only at their end what they are, and older ones not at all. But then their length has to be right.
    fn targa(&mut self, data: &[u8]) -> Option<()> {
        let (width, height) = targa_size(data)?;
        let (kind, depth) = (data[2] & 7, data[16] as usize);
        let map = if data[1] == 1 { small(data, 5, 2)? * (data[7] as usize).div_ceil(8) } else { 0 };
        let whole = 18 + data[0] as u64 + map as u64 + width as u64 * height as u64 * depth.div_ceil(8) as u64;
        let is_whole = data[2] < 8 && (whole..=whole + (64 << 10)).contains(&(data.len() as u64));
        if !is_whole && !data.ends_with(b"TRUEVISION-XFILE.\0") {
            return None;
        }
        self.format = "TGA";
        self.size = Some((width, height));
        let name = match (kind, depth) {
            (1, _) => tr("팔레트", "Palette").to_string(),
            (3, _) => gray(),
            // Some say how many bits are for that, and most do not.
            (_, 32) => "RGBA".to_string(),
            _ => "RGB".to_string(),
        };
        self.colors = vec![name, trf!("픽셀당 {depth}비트", "{depth} bits per pixel")];
        Some(())
    }

    /// Pictures that are made like films: HEIC, AVIF, JPEG XL, and the raw data of Canon.
    fn boxes(&mut self, data: &[u8]) -> Option<()> {
        const CANON: [u8; 16] = [0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B, 0x6A, 0x48];
        const SIGNED: [u8; 16] = [0xD8, 0xFE, 0xC3, 0xD6, 0x1B, 0x0E, 0x48, 0x3C, 0x92, 0x97, 0x58, 0x28, 0x87, 0x7E, 0xC4, 0x81];
        const XMP: [u8; 16] = [0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC];
        let whole = data.len() as u64;
        boxes(&Data(data), 0, whole, |kind, from, to| {
            let body = &data[from as usize..to as usize];
            match &kind {
                b"ftyp" => {
                    // A number stands behind the first name, and after that come others that go with it as well.
                    let others = || body.get(8..).unwrap_or_default().as_chunks::<4>().0.iter();
                    self.format = match body.get(..4) {
                        Some(b"avif" | b"avis") => "AVIF",
                        Some(b"crx ") => "CR3",
                        Some(b"jxl ") => "JPEG XL",
                        Some(b"jp2 " | b"jpx ") => "JPEG 2000",
                        // Some only say at first that there are pictures in it.
                        Some(b"mif1" | b"msf1" | b"miaf") if others().any(|name| matches!(name, b"avif" | b"avis")) => "AVIF",
                        _ => "HEIC",
                    }
                }
                b"meta" => _ = self.items(data, body),
                // Of a JPEG 2000 file, first the height and then the width.
                b"jp2h" => boxes(&Data(body), 0, body.len() as u64, |kind, from, to| {
                    let inner = &body[from as usize..to as usize];
                    match &kind {
                        b"ihdr" => {
                            self.size = large(inner, 4, 4).zip(large(inner, 0, 4)).map(|(w, h)| (w as u32, h as u32));
                            let kind = match large(inner, 8, 2) {
                                Some(1 | 2) => gray(),
                                Some(4) => "RGBA".into(),
                                _ => "RGB".into(),
                            };
                            self.colors = [kind].into_iter().chain(large(inner, 10, 1).filter(|depth| *depth != 0xFF).map(|depth| bits((depth & 0x7F) + 1))).collect();
                        }
                        b"colr" => match (inner.first(), large(inner, 3, 4)) {
                            (Some(1), Some(16)) => self.profile = self.profile.take().or(Some("sRGB".into())),
                            (Some(2), _) => self.read_profile(&inner[3.min(inner.len())..]),
                            _ => {}
                        },
                        _ => {}
                    }
                    true
                }),
                b"moov" => {
                    boxes(&Data(body), 0, body.len() as u64, |kind, from, to| {
                        let inner = &body[from as usize..to as usize];
                        if &kind == b"uuid" && inner.starts_with(&CANON) {
                            let mut exif = Exif::default();
                            boxes(&Data(inner), 16, inner.len() as u64, |kind, from, to| {
                                let list = match &kind {
                                    b"CMT1" => List::Picture,
                                    b"CMT2" => List::Photo,
                                    b"CMT4" => List::Place,
                                    _ => return true,
                                };
                                exif.add(list, &inner[from as usize..to as usize]);
                                true
                            });
                            self.exif = Some(exif).filter(|exif| !exif.notes.is_empty());
                        }
                        true
                    });
                }
                b"Exif" => _ = self.read_exif_behind(body),
                b"xml " => self.read_xmp(body),
                b"uuid" if body.starts_with(&XMP) => self.read_xmp(&body[16..]),
                b"uuid" if body.starts_with(&SIGNED) => self.read_signature(body),
                _ => {}
            }
            true
        });
        Some(())
    }

    /// Several things lie in such a file, and a list says what they are and where.
    fn items(&mut self, data: &[u8], meta: &[u8]) -> Option<()> {
        let (mut items, mut list, mut main) = (Vec::new(), &[][..], None);
        boxes(&Data(meta), 4, meta.len() as u64, |kind, from, to| {
            let body = &meta[from as usize..to as usize];
            match &kind {
                b"iinf" => {
                    let start = if body.first() == Some(&0) { 6 } else { 8 };
                    boxes(&Data(body), start, body.len() as u64, |_, from, to| {
                        let item = &body[from as usize..to as usize];
                        let width = if item.first().is_some_and(|version| *version >= 3) { 4 } else { 2 };
                        items.extend(large(item, 4, width).zip(part(item, 6 + width, 4)));
                        items.len() < 20_000
                    });
                }
                b"iloc" => list = body,
                b"pitm" => main = large(body, 4, if body.first() == Some(&0) { 2 } else { 4 }),
                b"iprp" => {
                    let (mut all, mut owners) = (&[][..], &[][..]);
                    boxes(&Data(body), 0, body.len() as u64, |kind, from, to| {
                        let inner = &body[from as usize..to as usize];
                        match &kind {
                            b"ipco" => all = inner,
                            b"ipma" if owners.is_empty() => owners = inner,
                            _ => {}
                        }
                        true
                    });
                    self.item_properties(all);
                    if let Some(own) = main.and_then(|main| own_properties(owners, main)) {
                        self.main_properties(all, &own);
                    }
                }
                _ => {}
            }
            true
        });
        items.retain(|(_, kind)| matches!(*kind, b"Exif" | b"mime"));
        let places = item_places(list, &items.iter().map(|(number, _)| *number).collect());
        for (number, kind) in items {
            let Some(body) = places.get(&number).and_then(|(at, length)| part(data, *at, *length)) else { continue };
            if kind == b"Exif" {
                self.read_exif_behind(body);
            } else if position(&body[..body.len().min(400)], b"adobe:ns:meta").is_some() {
                self.read_xmp(body);
            }
        }
        Some(())
    }

    /// Of those above, only the ones that belong to the picture that is shown. They are counted from 1.
    fn main_properties(&mut self, data: &[u8], own: &[usize]) {
        let mut number = 0;
        boxes(&Data(data), 0, data.len() as u64, |kind, from, to| {
            let body = &data[from as usize..to as usize];
            number += 1;
            match &kind {
                _ if !own.contains(&number) => {}
                b"ispe" => self.size = large(body, 4, 4).zip(large(body, 8, 4)).map(|(w, h)| (w as u32, h as u32)).or(self.size),
                // Quarter turns to the left.
                b"irot" => self.is_sideways = body.first().map(|turn| turn & 1 == 1),
                _ => {}
            }
            true
        });
    }

    fn item_properties(&mut self, data: &[u8]) {
        boxes(&Data(data), 0, data.len() as u64, |kind, from, to| {
            let body = &data[from as usize..to as usize];
            match &kind {
                b"ispe" => {
                    // Large ones are put together from many tiles, and there may be a small version as well.
                    let size = (large(body, 4, 4).unwrap_or(0) as u32, large(body, 8, 4).unwrap_or(0) as u32);
                    let area = |(w, h): (u32, u32)| w as u64 * h as u64;
                    self.size = Some(size).filter(|size| self.size.is_none_or(|own| area(*size) > area(own))).or(self.size);
                }
                b"pixi" if self.colors.is_empty() => {
                    let count = large(body, 4, 1).unwrap_or(0);
                    self.colors = vec![if count == 1 { gray() } else { "RGB".into() }];
                    self.colors.extend(large(body, 5, 1).map(bits));
                }
                b"colr" => match body.get(..4) {
                    Some(b"prof" | b"rICC") => self.read_profile(&body[4..]),
                    Some(b"nclx") if self.profile.is_none() => {
                        self.profile = color_space(large(body, 4, 2).unwrap_or(2), large(body, 6, 2).unwrap_or(2));
                    }
                    _ => {}
                },
                _ => {}
            }
            true
        });
    }
}

/// How large a picture is that does not say what it is, if it can be one.
pub fn targa_size(data: &[u8]) -> Option<(u32, u32)> {
    let (has_map, kind, map_depth, depth) = (*data.get(1)?, *data.get(2)?, *data.get(7)?, *data.get(16)?);
    let is_right = match kind {
        1 | 9 => has_map == 1 && matches!(map_depth, 15 | 16 | 24 | 32) && matches!(depth, 8 | 16),
        2 | 10 => has_map <= 1 && matches!(depth, 15 | 16 | 24 | 32),
        3 | 11 => has_map <= 1 && matches!(depth, 8 | 16),
        _ => false,
    };
    let size = (small(data, 12, 2)? as u32, small(data, 14, 2)? as u32);
    (is_right && size.0 > 0 && size.1 > 0).then_some(size)
}

/// Films and pictures say with numbers what their colors mean. `None` if they do not say it.
pub fn color_space(primaries: usize, transfer: usize) -> Option<String> {
    let name = match primaries {
        1 if transfer == 13 => "sRGB",
        1 => "BT.709",
        5 | 6 => "BT.601",
        9 => "BT.2020",
        11 | 12 => "Display P3",
        _ => return None,
    };
    let bright = match transfer {
        16 => " PQ (HDR)",
        18 => " HLG (HDR)",
        _ => "",
    };
    Some(format!("{name}{bright}"))
}

/// The numbers of the properties that belong to one of the things in a file.
fn own_properties(data: &[u8], wanted: usize) -> Option<Vec<usize>> {
    let (id_width, width) = (if data.first()? == &0 { 2 } else { 4 }, 1 + (data.get(3)? & 1) as usize);
    let mut at = 8;
    for _ in 0..large(data, 4, 4)? {
        let (number, count) = (large(data, at, id_width)?, large(data, at + id_width, 1)?);
        at += id_width + 1;
        if number == wanted {
            // The highest bit says that nobody may show it who does not know this property.
            return (0..count).map(|i| Some(large(data, at + i * width, width)? & if width == 1 { 0x7F } else { 0x7FFF })).collect();
        }
        at += count * width;
    }
    None
}

/// Where these things in the file begin, and how long they are. Of those in several pieces only the first one.
fn item_places(data: &[u8], wanted: &HashSet<usize>) -> HashMap<usize, (usize, usize)> {
    let mut found = HashMap::new();
    // Goes through the whole list, or until it breaks off.
    let mut read = || {
        let version = large(data, 0, 1)?;
        let sizes = large(data, 4, 2)?;
        let [offset, length, base, index] = [12, 8, 4, 0].map(|shift| sizes >> shift & 15);
        let width = if version < 2 { 2 } else { 4 };
        let mut at = 6;
        let mut next = |count: usize| {
            let number = large(data, at, count);
            at += count;
            number
        };
        // Otherwise pieces that take up no room could go on for ever.
        if offset + length == 0 {
            return None;
        }
        for _ in 0..next(width)? {
            let number = next(width)?;
            let way = if version == 0 { 0 } else { next(2)? & 15 };
            next(2)?;
            let start = next(base)?;
            for i in 0..next(2)? {
                if version > 0 {
                    next(index)?;
                }
                let (from, size) = (next(offset)?, next(length)?);
                // Counted from the beginning of the file.
                if let Some(from) = start.checked_add(from).filter(|_| (way, i) == (0, 0) && wanted.contains(&number)) {
                    found.entry(number).or_insert((from, size));
                }
            }
        }
        Some(())
    };
    let _ = read();
    found
}

/// What the profile of a color space calls itself.
fn profile_name(data: &[u8]) -> Option<String> {
    let entry = (0..large(data, 128, 4)?.min(100)).map(|i| 132 + i * 12).find(|at| part(data, *at, 4).is_some_and(|kind| kind == b"desc"))?;
    let tag = part(data, large(data, entry + 4, 4)?, large(data, entry + 8, 4)?)?;
    let name = match tag.get(..4)? {
        b"desc" => letters(part(tag, 12, large(tag, 8, 4)?)?),
        // In several languages, of which the first one will do.
        b"mluc" => markup::wide(part(tag, large(tag, 24, 4)?, large(tag, 20, 4)?)?, u16::from_be_bytes),
        _ => return None,
    };
    Some(name.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()).filter(|name| !name.is_empty())
}

/// The program that has signed where a picture comes from: "ChatGPT".
fn signer(data: &[u8]) -> Option<String> {
    // Texts have their length in front of them, and short ones have it in the same byte that says that they are texts.
    let text = |at: usize| {
        let (length, start) = match large(data, at, 1)? {
            short @ 0x60..0x78 => (short - 0x60, at + 1),
            0x78 => (large(data, at + 1, 1)?, at + 2),
            _ => return None,
        };
        Some(letters(part(data, start, length)?)).filter(|text| !text.is_empty())
    };
    let own = position(data, b"claim_generator_info").and_then(|at| Some(at + position(part(data, at, 400).or(data.get(at..))?, b"dname")? + 5)).and_then(text);
    own.or_else(|| text(position(data, b"oclaim_generator")? + 16))
}

/// Every property in a text of the kind that Adobe has thought of.
fn properties(text: &str) -> Vec<(String, String)> {
    // Whatever only holds the others together.
    let is_frame = |name: &str| ["rdf:", "x:", "xml"].iter().any(|start| name.starts_with(start));
    // What was done to it step by step, how the colors were set, and small versions of it: nobody wants to read that.
    let is_endless = |name: &str| ["xmpMM:History", "xmpMM:Ingredients", "xmpMM:Pantry", "photoshop:DocumentAncestors", "xmp:Thumbnails", "crs:"].iter().any(|start| name.starts_with(start));
    // The whole names, and the short ones that their ends have. Looking for those once more at every end takes for ever if a name is long.
    let mut open: Vec<(&str, String)> = Vec::new();
    let mut found: Vec<(String, String)> = Vec::new();
    let mut add = |open: &[(&str, String)], name: Option<&str>, value: &str| {
        let value = value.trim();
        let names = || open.iter().map(|(whole, _)| *whole).filter(|name| !is_frame(name)).chain(name);
        if value.is_empty() || found.len() >= MOST || names().map(str::len).sum::<usize>() > LONGEST_NAME {
            return;
        }
        let path = names().collect::<Vec<_>>().join("/");
        if path.is_empty() || is_endless(&path) {
            return;
        }
        // Lists, and the same in several languages.
        match found.last_mut().filter(|(own, _)| *own == path) {
            Some((_, last)) if last == value => {}
            Some((_, last)) => *last += &format!(", {value}"),
            None => found.push((path, value.to_string())),
        }
    };
    for event in Markup::xml(text) {
        match event {
            Event::Open(tag) if open.len() < DEEPEST => {
                let attributes = tag.attributes();
                open.push((tag.whole_name, tag.name));
                for (name, value) in attributes.filter(|(name, _)| !is_frame(name)) {
                    add(&open, Some(name), &markup::unescape(value));
                }
                if tag.is_empty {
                    open.pop();
                }
            }
            Event::Close(name) => {
                if let Some(at) = open.iter().rposition(|(_, own)| *own == name) {
                    open.truncate(at);
                }
            }
            Event::Text(text) => add(&open, None, &text),
            Event::Open(_) => {}
        }
    }
    found
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::exif::tests::{ascii, write};
    use crate::exif::{MAKE, MODEL};
    use crate::inflate::tests::{stored, zeros};

    /// Notes of a camera that has only a name.
    fn camera() -> Vec<u8> {
        write(true, [vec![ascii(MAKE, "Canon"), ascii(MODEL, "Canon EOS R5"), (0x0112, 3, 1, vec![6, 0])], vec![], vec![]])
    }

    pub const XMP: &str = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?><x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="Adobe XMP Core"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
        <rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" xmp:CreatorTool="Adobe Photoshop 25.0" xmp:Rating="4" crs:Exposure="+1.0">
        <dc:title><rdf:Alt><rdf:li xml:lang="x-default">도봉산 &amp; 봄</rdf:li><rdf:li xml:lang="ko">도봉산 &amp; 봄</rdf:li></rdf:Alt></dc:title>
        <dc:subject><rdf:Bag><rdf:li>산</rdf:li><rdf:li>봄</rdf:li></rdf:Bag></dc:subject>
        <xmpMM:History><rdf:Seq><rdf:li stEvt:action="saved"/></rdf:Seq></xmpMM:History>
        <xmpMM:DerivedFrom stRef:instanceID="xmp.iid:1"/><xmp:Label>빨강</xmp:Label></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end="w"?>"#;

    fn check_xmp(found: &Found) {
        let expected = [
            ("xmp:CreatorTool", "Adobe Photoshop 25.0"),
            ("xmp:Rating", "4"),
            ("dc:title", "도봉산 & 봄"),
            ("dc:subject", "산, 봄"),
            ("xmpMM:DerivedFrom/stRef:instanceID", "xmp.iid:1"),
            ("xmp:Label", "빨강"),
        ];
        assert_eq!(found.xmp, expected.map(|(name, value)| (name.to_string(), value.to_string())), "{}", found.format);
    }

    fn model(found: &Found) -> Option<String> {
        found.exif.as_ref()?.camera()
    }

    fn number(value: usize, count: usize) -> Vec<u8> {
        value.to_be_bytes()[8 - count..].to_vec()
    }

    /// A profile with this name, written the old way or the new one.
    fn profile(name: &str, is_new: bool) -> Vec<u8> {
        let letters: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let tag = if is_new {
            [b"mluc\0\0\0\0", &number(1, 4)[..], &number(12, 4), b"enUS", &number(letters.len(), 4), &number(28, 4), &letters].concat()
        } else {
            [b"desc\0\0\0\0", &number(name.len() + 1, 4)[..], name.as_bytes(), &[0; 80]].concat()
        };
        let before = [&number(2, 4)[..], b"cprt", &number(0, 4), &number(0, 4), b"desc", &number(156, 4), &number(tag.len(), 4)].concat();
        [vec![0; 128], before, tag].concat()
    }

    /// Parts of a PNG file. The sum at the end of each of them is not looked at.
    pub fn png(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let header = [&number(640, 4)[..], &number(480, 4), &[8, 2, 0, 0, 0]].concat();
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, body) in [(b"IHDR", &header[..])].iter().chain(chunks).chain(&[(b"IEND", &b""[..])]) {
            data.extend([&number(body.len(), 4), &kind[..], body, &[0; 4]].concat());
        }
        data
    }

    #[test]
    fn png_files_tell_about_themselves() {
        let itxt = [b"prompt\0\0\0ko\0\0", "고양이".as_bytes()].concat();
        let packed = [&b"notes\0\0"[..], &stored(b"packed text")].concat();
        let packed_too = [&b"more\0\x01\0\0\0"[..], &stored("묶은 글".as_bytes())].concat();
        let icc = [&b"ICC Profile\0\0"[..], &stored(&profile("Display P3", true))].concat();
        let xmp = [b"XML:com.adobe.xmp\0\0\0\0\0", XMP.as_bytes()].concat();
        let data = png(&[
            (b"tEXt", b"parameters\0a cat\nSteps: 20"),
            (b"zTXt", &packed),
            (b"pHYs", &[0, 0, 0x2E, 0x23, 0, 0, 0x2E, 0x23, 1]),
            (b"iCCP", &icc),
            (b"IDAT", &[0; 3000]),
            // Some programs write behind the picture.
            (b"iTXt", &itxt),
            (b"iTXt", &packed_too),
            (b"iTXt", &xmp),
            (b"eXIf", &camera()),
            (b"tEXt", b"Title\0Caf\xE9"),
        ]);
        let found = Found::read(&data);
        let texts = [("parameters", "a cat\nSteps: 20"), ("notes", "packed text"), ("prompt", "고양이"), ("more", "묶은 글"), ("Title", "Café")];
        assert_eq!(found.texts, texts.map(|(name, text)| (name.to_string(), text.to_string())));
        assert_eq!((found.format, found.density, found.profile.as_deref(), model(&found).as_deref()), ("PNG", Some(300), Some("Display P3"), Some("Canon EOS R5")));
        // The camera says that it lies on its side.
        assert_eq!((found.size(), found.colors.join(", ")), (Some((480, 640)), "RGB, 8비트".to_string()));
        check_xmp(&found);

        // An animation: twice 0.1 seconds, and once half a second.
        let time = |above: usize, below: usize| [vec![0; 20], number(above, 2), number(below, 2), vec![0; 2]].concat();
        let moving = png(&[(b"acTL", &number(3 << 32, 8)[..]), (b"fcTL", &time(1, 10)), (b"fcTL", &time(10, 0)), (b"fcTL", &time(1, 2))]);
        let (count, seconds) = Found::read(&moving).frames.unwrap();
        assert!(count == 3 && (seconds - 0.7).abs() < 1e-6);

        // Nobody prints one dot in a meter.
        assert_eq!(Found::read(&png(&[(b"pHYs", &[0, 0, 0, 1, 0, 0, 0, 1, 1])])).density, None);
        // Something is wrong with all of them but the last one.
        let broken = png(&[(b"tEXt", b"no end"), (b"zTXt", b"a\0"), (b"iTXt", b"b\0\x01"), (b"iCCP", b"c"), (b"fcTL", b""), (b"tEXt", b"parameters\0a cat")]);
        assert_eq!(Found::read(&broken).texts, [("parameters".to_string(), "a cat".to_string())]);
    }

    #[test]
    fn old_programs_write_digits_into_png_files() {
        let text = |name: &str, data: &[u8]| {
            let digits: Vec<String> = data.chunks(36).map(|line| line.iter().map(|b| format!("{b:02x}")).collect()).collect();
            format!("Raw profile type {name}\0\n{name}\n{:8}\n{}\n", data.len(), digits.join("\n")).into_bytes()
        };
        let exif = [b"Exif\0\0", &camera()[..]].concat();
        let xmp = [b"http://ns.adobe.com/xap/1.0/\0", XMP.as_bytes()].concat();
        let found = Found::read(&png(&[(b"tEXt", &text("exif", &exif)), (b"tEXt", &text("APP1", &xmp)), (b"tEXt", &text("8bim", &[7; 50]))]));
        assert_eq!((model(&found).as_deref(), found.texts.len()), (Some("Canon EOS R5"), 0));
        check_xmp(&found);
        check_xmp(&Found::read(&png(&[(b"tEXt", &text("xmp", XMP.as_bytes()))])));
    }

    pub fn jpeg(segments: &[(u8, &[u8])]) -> Vec<u8> {
        let mut data = vec![0xFF, 0xD8];
        for (kind, body) in segments {
            data.extend([&[0xFF, *kind][..], &number(body.len() + 2, 2), body].concat());
        }
        data.extend([0xFF, 0xDA, 0, 2, 1, 2, 3, 0xFF, 0xD9]);
        data
    }

    #[test]
    fn jpeg_files_tell_about_themselves() {
        let exif = [b"Exif\0\0", &camera()[..]].concat();
        let xmp = [b"http://ns.adobe.com/xap/1.0/\0", XMP.as_bytes()].concat();
        let whole = profile("Adobe RGB (1998)", false);
        let (first, second) = whole.split_at(150);
        let frame = [8, 0x0B, 0xD0, 0x0F, 0xC0, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1];
        // As newer and older programs write who has signed it.
        let signed = b"JP\0\x01jumbc2pa\0oclaim_generatorgPictomatclaim_generator_info\x81\xA1dnamegChatGPT";
        let signed_before = b"JP\0\x01jumbc2pa\0oclaim_generator\x78\x1Bmake_test_images/0.33.1 c2p";
        let data = jpeg(&[
            (0xE0, b"JFIF\0\x01\x02\x01\0\x48\0\x48\0\0"),
            (0xE1, &exif),
            (0xE1, &xmp),
            (0xE2, &[b"ICC_PROFILE\0\x01\x02", first].concat()),
            (0xE2, &[b"ICC_PROFILE\0\x02\x02", second].concat()),
            (0xEB, signed),
            (0xFE, "봄나들이".as_bytes()),
            (0xC4, &[0; 20]),
            (0xC2, &frame),
        ]);
        let found = Found::read(&data);
        assert_eq!((found.format, found.size(), found.density), ("JPEG", Some((3024, 4032)), Some(72)));
        assert_eq!((found.colors.join(", "), found.profile.as_deref()), ("YCbCr 4:2:0, 8비트, 프로그레시브".to_string(), Some("Adobe RGB (1998)")));
        assert_eq!((model(&found).as_deref(), &found.texts[..]), (Some("Canon EOS R5"), &[("Comment".to_string(), "봄나들이".to_string())][..]));
        assert_eq!(found.signature.as_deref(), Some("ChatGPT"));
        assert_eq!(Found::read(&jpeg(&[(0xEB, signed_before)])).signature.as_deref(), Some("make_test_images/0.33.1 c2p"));
        assert_eq!(Found::read(&jpeg(&[(0xEB, b"JP\0\x01jumbc2pa")])).signature.as_deref(), Some(""));
        check_xmp(&found);

        // What Photoshop puts into its own files is in others as well.
        let one = |number_of_it: usize, body: &[u8]| [b"8BIM", &number(number_of_it, 2)[..], b"\x03abc", &number(body.len(), 4), body, &[0; 1][..body.len() % 2]].concat();
        let parts = [one(1005, &[1; 7]), one(1060, XMP.as_bytes()), one(1058, &camera())].concat();
        let found = Found::read(&jpeg(&[(0xED, &[b"Photoshop 3.0\0", &parts[..]].concat())]));
        assert_eq!(model(&found).as_deref(), Some("Canon EOS R5"));
        check_xmp(&found);
        let header = [b"8BPS\0\x01\0\0\0\0\0\0\0\x03", &number(600, 4)[..], &number(800, 4), &number(16, 2), &number(3, 2), &number(6, 4), &[9; 6], &number(parts.len(), 4)].concat();
        let found = Found::read(&[header, parts, vec![0; 100]].concat());
        assert_eq!((found.format, found.colors.join(", "), found.size()), ("PSD", "RGB, 16비트".to_string(), Some((600, 800))));
        check_xmp(&found);

        // A camera of Fujifilm puts such a photo in front. It may be smaller than what the camera has seen.
        let photo = jpeg(&[(0xE0, b"JFIF\0\x01\x02\x01\0\x48\0\x48\0\0"), (0xE1, &exif), (0xC2, &frame)]);
        let raw = [&b"FUJIFILMCCD-RAW 0201"[..], &[0; 64], &number(120, 4), &number(photo.len(), 4), &[0; 28], &photo, &[5; 50]].concat();
        let found = Found::read(&raw);
        assert_eq!((found.format, model(&found).as_deref(), found.size(), found.colors.len(), found.density), ("RAF", Some("Canon EOS R5"), None, 0, None));
        assert_eq!(Found::read(b"FUJIFILMCCD-RAW 0201").format, "RAF");
    }

    #[test]
    fn webp_and_gif_files_tell_about_themselves() {
        let chunk = |kind: &[u8; 4], body: &[u8]| [&kind[..], &(body.len() as u32).to_le_bytes(), body, &[0; 1][..body.len() % 2]].concat();
        let webp = |chunks: &[Vec<u8>]| [&b"RIFF\0\0\0\0WEBP"[..], &chunks.concat()].concat();
        let canvas = chunk(b"VP8X", &[0x3E, 0, 0, 0, 0x7F, 7, 0, 0x37, 4, 0]);
        let frame = |time: u8, kind: &[u8; 4]| chunk(b"ANMF", &[&[0; 12][..], &[time, 1, 0, 0], kind, &[0; 8]].concat());
        let found = Found::read(&webp(&[canvas, chunk(b"ICCP", &profile("sRGB", false)), frame(0, b"VP8L"), frame(44, b"VP8L"), chunk(b"EXIF", &camera()), chunk(b"XMP ", XMP.as_bytes())]));
        assert_eq!((found.format, found.size(), found.colors.join(", "), found.profile.as_deref()), ("WebP", Some((1080, 1920)), "RGBA, 8비트, 무손실".to_string(), Some("sRGB")));
        assert_eq!((found.frames, model(&found).as_deref()), (Some((2, 0.556)), Some("Canon EOS R5")));
        check_xmp(&found);
        let simple = Found::read(&webp(&[chunk(b"VP8 ", &[0, 0, 0, 0x9D, 1, 0x2A, 0x80, 2, 0xE0, 0x41, 0, 0])]));
        assert_eq!((simple.size(), simple.colors.join(", ")), (Some((640, 480)), "RGB, 8비트, 손실 압축".to_string()));
        let still = Found::read(&webp(&[chunk(b"VP8L", &[0x2F, 0x7F, 0xC2, 0x77, 0x10])]));
        assert_eq!((still.size(), still.colors.join(", ")), (Some((640, 480)), "RGBA, 8비트, 무손실".to_string()));

        // Something is wrong with all of them but the last one.
        let broken = Found::read(&webp(&[chunk(b"VP8X", &[0; 5]), chunk(b"VP8 ", b""), chunk(b"VP8L", b"\x2F"), chunk(b"ANMF", b"a"), chunk(b"EXIF", &camera())]));
        assert_eq!((broken.format, model(&broken).as_deref()), ("WebP", Some("Canon EOS R5")));

        let picture = [&[0x2C, 0, 0, 0, 0, 4, 0, 4, 0, 0x80][..], &[0; 6], &[2, 3, 1, 2, 3, 1, 9, 0]].concat();
        let time = |hundredths: u8| vec![0x21, 0xF9, 4, 0, hundredths, 0, 0, 0];
        let mut parts = vec![b"GIF89a\x40\x01\xF0\0\x91\0\0".to_vec(), vec![0; 12]];
        parts.extend([[&b"\x21\xFE\x05hello\x06 there\0"[..]].concat(), time(50), picture.clone(), time(0), picture.clone()]);
        // It looks like pieces whose lengths are letters, until many bytes that count down lead to the end.
        parts.extend([b"\x21\xFF\x0BXMP DataXMP".to_vec(), XMP.as_bytes().to_vec(), vec![1], (0..=255).rev().collect(), vec![0, 0x3B]]);
        let found = Found::read(&parts.concat());
        assert_eq!((found.format, found.size(), found.colors.join(", "), found.frames), ("GIF", Some((320, 240)), "팔레트, 4색".to_string(), Some((2, 0.6))));
        assert_eq!(found.texts, [("Comment".to_string(), "hello there".to_string())]);
        check_xmp(&found);
        // The first one says nothing about the time.
        let broken = Found::read(b"GIF89a\x40\x01\xF0\0\0\0\0\x21\xF9\0\x21\xFE\x05hello\0\x3B");
        assert_eq!(broken.texts, [("Comment".to_string(), "hello".to_string())]);
        // Some write what C needs at the end of a text as well.
        for (name, data) in [("GIF", b"GIF89a\x40\x01\xF0\0\0\0\0\x21\xFE\x0ELavc63.24.100\0\0\x3B".to_vec()), ("JPEG", jpeg(&[(0xFE, b"Lavc63.24.100\0")]))] {
            assert_eq!(Found::read(&data).texts, [("Comment".to_string(), "Lavc63.24.100".to_string())], "{name}");
        }
    }

    fn atom(kind: &[u8; 4], contents: &[&[u8]]) -> Vec<u8> {
        let contents = contents.concat();
        [&number(contents.len() + 8, 4)[..], kind, &contents].concat()
    }

    #[test]
    fn pictures_in_boxes_tell_about_themselves() {
        let exif = [&number(6, 4)[..], b"Exif\0\0", &camera()].concat();
        let entry = |id: usize, kind: &[u8; 4]| atom(b"infe", &[&[2, 0, 0, 0], &number(id, 2), &[0, 0], kind, b"\0"]);
        let list = atom(b"iinf", &[&[0; 4], &number(3, 2), &entry(1, b"hvc1"), &entry(2, b"Exif"), &entry(3, b"mime")]);
        let size = |w: usize, h: usize| atom(b"ispe", &[&[0; 4], &number(w, 4), &number(h, 4)]);
        let colors = atom(b"colr", &[b"nclx", &number(12, 2), &number(13, 2), &number(6, 2), &[0x80]]);
        let properties = atom(b"iprp", &[&atom(b"ipco", &[&size(512, 512), &size(4032, 3024), &size(320, 240), &colors, &atom(b"pixi", &[&[0; 4], &[3, 10, 10, 10]])])]);
        // Two ways to write where everything is.
        for version in [0u8, 1] {
            let place = |id: usize, at: usize, length: usize| {
                let way = if version == 0 { vec![] } else { vec![0, 0] };
                [number(id, 2), way, vec![0, 0], number(1, 2), number(at, 4), number(length, 4)].concat()
            };
            let start = atom(b"ftyp", &[b"heic\0\0\0\0mif1heic"]);
            let meta = |at: usize| {
                let places = atom(b"iloc", &[&[version, 0, 0, 0, 0x44, 0, 0, 3], &place(1, 0, 10), &place(2, at, exif.len()), &place(3, at + exif.len(), XMP.len())]);
                atom(b"meta", &[&[0; 4], &atom(b"hdlr", &[&[0; 20]]), &list, &properties, &places])
            };
            let at = start.len() + meta(0).len() + 8;
            let found = Found::read(&[start.clone(), meta(at), atom(b"mdat", &[&exif, XMP.as_bytes()])].concat());
            assert_eq!((found.format, found.size(), found.colors.join(", "), found.profile.as_deref()), ("HEIC", Some((3024, 4032)), "RGB, 10비트".to_string(), Some("Display P3")));
            assert_eq!(model(&found).as_deref(), Some("Canon EOS R5"));
            check_xmp(&found);
        }

        // Some begin with a name that goes with several kinds, and say after that which of them it is.
        for (names, format) in [("avif\0\0\0\0mif1miaf", "AVIF"), ("mif1\0\0\0\0mif1avifmiaf", "AVIF"), ("msf1\0\0\0\0avis", "AVIF"), ("mif1\0\0\0\0mif1heic", "HEIC"), ("mif1avif", "HEIC"), ("mif1", "HEIC"), ("he", "HEIC")] {
            assert_eq!(Found::read(&atom(b"ftyp", &[names.as_bytes()])).format, format, "{names}");
        }

        let jxl = [atom(b"JXL ", &[&[0x0D, 0x0A, 0x87, 0x0A]]), atom(b"ftyp", &[b"jxl \0\0\0\0jxl "]), atom(b"xml ", &[XMP.as_bytes()]), atom(b"Exif", &[&exif])].concat();
        let found = Found::read(&jxl);
        assert_eq!((found.format, model(&found).as_deref()), ("JPEG XL", Some("Canon EOS R5")));
        check_xmp(&found);

        // Canon writes each list by itself.
        let canon = [0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B, 0x6A, 0x48];
        let photo = write(true, [vec![(0x8827, 3, 1, vec![0x90, 1])], vec![], vec![]]);
        let raw = [atom(b"ftyp", &[b"crx \0\0\0\x01crx isom"]), atom(b"moov", &[&atom(b"uuid", &[&canon, &atom(b"CMT1", &[&camera()]), &atom(b"CMT2", &[&photo])])])].concat();
        let found = Found::read(&raw);
        assert_eq!((found.format, model(&found).as_deref(), found.exif.unwrap().sensitivity().as_deref()), ("CR3", Some("Canon EOS R5"), Some("400")));
    }

    /// A picture of a renderer with four channels, 640 pixels wide and 480 high.
    fn exr() -> Vec<u8> {
        let entry = |name: &str, kind: &str, value: &[u8]| [name.as_bytes(), b"\0", kind.as_bytes(), b"\0", &(value.len() as u32).to_le_bytes(), value].concat();
        let channels: Vec<u8> = ["A", "B", "G", "R"].iter().flat_map(|name| [name.as_bytes(), b"\0\x01\0\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0"].concat()).chain([0]).collect();
        let window: Vec<u8> = [-10i32, 0, 629, 479].iter().flat_map(|n| n.to_le_bytes()).collect();
        [b"\x76\x2F\x31\x01\x02\0\0\0".to_vec(), entry("channels", "chlist", &channels), entry("displayWindow", "box2i", &window), entry("owner", "string", b"me"), vec![0]].concat()
    }

    /// The same in the way of older programs, with blue first.
    fn targa(depth: u8, end: &[u8]) -> Vec<u8> {
        [&[0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 3, 0, depth, 0][..], &vec![7; 12 * depth as usize / 8], end].concat()
    }

    fn jp2() -> Vec<u8> {
        let header = atom(b"jp2h", &[&atom(b"ihdr", &[&number(480, 4), &number(640, 4), &number(3, 2), &[7, 7, 0, 0]]), &atom(b"colr", &[&[2, 0, 0], &profile("Display P3", true)])]);
        [atom(b"jP  ", &[b"\r\n\x87\n"]), atom(b"ftyp", &[b"jp2 \0\0\0\0jp2 "]), header, atom(b"jp2c", &[&[0; 9]])].concat()
    }

    /// Lying on its side, with a small version that does not, and with a note of the camera that says the same once more.
    fn turned_heic(own: &[u8], is_long: bool) -> Vec<u8> {
        let size = |w: usize, h: usize| atom(b"ispe", &[&[0; 4], &number(w, 4), &number(h, 4)]);
        let list = atom(b"ipco", &[&size(9000, 9000), &size(640, 480), &atom(b"irot", &[&[1]]), &atom(b"irot", &[&[0]])]);
        let numbers = |all: &[u8]| all.iter().flat_map(|n| if is_long { vec![0x80, *n] } else { vec![0x80 | n] }).collect::<Vec<u8>>();
        let owners = atom(b"ipma", &[&[0, 0, 0, is_long as u8], &number(2, 4), &number(1, 2), &[2], &numbers(&[1, 4]), &number(2, 2), &[own.len() as u8], &numbers(own)]);
        let meta = atom(b"meta", &[&[0; 4], &atom(b"pitm", &[&[0; 4], &number(2, 2)]), &atom(b"iprp", &[&list, &owners])]);
        [atom(b"ftyp", &[b"heic\0\0\0\0mif1heic"]), meta].concat()
    }

    #[test]
    fn pictures_of_editors_and_renderers_tell_about_themselves() {
        let ppm = b"P6\n# made by hand 9 9\n640 # wide\n480\n65535\n";
        let j2k = [b"\xFF\x4F\xFF\x51\0\x2F\0\0", &number(650, 4)[..], &number(480, 4), &number(10, 4), &number(0, 4)].concat();
        let hdr = b"#?RADIANCE\nSOFTWARE=Blender\nFORMAT=32-bit_rle_rgbe\n\n-Y 480 +X 640\n\x02\x02";
        let qoi = [b"qoif", &number(640, 4)[..], &number(480, 4), &[4, 0]].concat();
        type Told<'a> = (&'a [u8], &'a str, &'a str, (u32, u32));
        let files: [Told; 13] = [
            (&exr(), "OpenEXR", "RGBA, 16비트", (640, 480)),
            (hdr, "Radiance HDR", "RGBE, 32비트", (640, 480)),
            (&qoi, "QOI", "RGBA, 8비트", (640, 480)),
            (ppm, "PPM", "RGB, 16비트", (640, 480)),
            (b"P5 640 480 255 ", "PGM", "흑백, 8비트", (640, 480)),
            (b"P4\n640 480\n", "PBM", "비트맵, 1비트", (640, 480)),
            (&jp2(), "JPEG 2000", "RGB, 8비트", (640, 480)),
            (&j2k, "JPEG 2000", "", (640, 480)),
            (&targa(24, b""), "TGA", "RGB, 픽셀당 24비트", (4, 3)),
            (&targa(32, b"\0\0\0\0\0\0\0\0TRUEVISION-XFILE.\0"), "TGA", "RGBA, 픽셀당 32비트", (4, 3)),
            (b"<svg width='640' height='479.6'/>", "SVG", "벡터", (640, 480)),
            (&crate::inflate::tests::gzipped(b"<?xml version='1.0'?><svg viewBox='0 0 4 3' width='640'/>"), "SVG", "벡터", (640, 480)),
            (&turned_heic(&[2, 3], false), "HEIC", "", (480, 640)),
        ];
        for (data, format, colors, size) in files {
            let found = Found::read(data);
            assert_eq!((found.format, found.colors.join(", ").as_str(), found.size(), found.shown_size()), (format, colors, Some(size), Some(size)));
        }
        let text = |data: &[u8]| Found::read(data).texts;
        assert_eq!(text(&exr()), [("owner".to_string(), "me".to_string())]);
        assert_eq!(text(hdr)[0], ("SOFTWARE".to_string(), "Blender".to_string()));
        assert_eq!((Found::read(&jp2()).profile.as_deref(), Found::read(&qoi).profile.as_deref()), (Some("Display P3"), Some("sRGB")));
        // Only what belongs to the picture itself counts.
        assert_eq!([&[2, 3][..], &[2, 4], &[2]].map(|own| Found::read(&turned_heic(own, true)).size()), [Some((480, 640)), Some((640, 480)), Some((640, 480))]);
        // One that does not end where it should can be anything.
        for other in [&targa(24, b"")[..50], b"P7 640 480 255", b"P6 wide", b"\x1F\x8B\x08", b"<html/>", &targa(17, b"")] {
            assert_eq!(Found::read(other).format, "", "{}", other.escape_ascii());
        }
    }

    #[test]
    fn other_pictures_tell_what_they_can() {
        let bmp = [b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0", &640u32.to_le_bytes()[..], &(-480i32).to_le_bytes(), &[1, 0, 24, 0]].concat();
        let found = Found::read(&bmp);
        assert_eq!((found.format, found.size(), found.colors.join(", ")), ("BMP", Some((640, 480)), "24비트".to_string()));
        assert_eq!(Found::read(b"BM is not always a picture").format, "");
        let text = XMP.as_bytes().to_vec();
        let tiff = write(false, [vec![(0x0100, 4, 1, number(900, 4)), (0x0101, 3, 1, number(700, 2)), (0x02BC, 1, text.len() as u32, text), ascii(MODEL, "NIKON Z 6")], vec![], vec![]]);
        let found = Found::read(&tiff);
        assert_eq!((found.format, found.size(), model(&found).as_deref()), ("TIFF", Some((900, 700)), Some("NIKON Z 6")));
        check_xmp(&found);
        // Many cameras begin with a small version of the photo, and say so.
        for (kind, size) in [(1, None), (0, Some((160, 120))), (2, Some((160, 120)))] {
            let first = write(false, [vec![(0x00FE, 4, 1, number(kind, 4)), (0x0100, 4, 1, number(160, 4)), (0x0101, 4, 1, number(120, 4))], vec![], vec![]]);
            assert_eq!(Found::read(&first).size(), size, "{kind}");
        }
        for unknown in [&b""[..], b"\0", b"P6 640 480", b"\x89PNG", b"\xFF\xD8", b"GIF8", b"<svg/>"] {
            assert!(Found::read(unknown).texts.is_empty());
        }
    }

    /// A small file must neither take all the memory nor keep anybody waiting for ever.
    #[test]
    fn small_files_do_not_lead_to_endless_texts() {
        // 100 KB lead to 16 MB.
        let endless = zeros(LONGEST);
        let text = [&b"a\0\0"[..], &endless].concat();
        let chunks: Vec<(&[u8; 4], &[u8])> = (0..20).map(|_| (b"zTXt", &text[..])).collect();
        let found = Found::read(&png(&chunks));
        assert_eq!((found.texts.len(), found.room), (4, 0));
        // One that is too long takes something away from the others, but not everything.
        let longer = [&b"a\0\0"[..], &zeros(LONGEST + 1)].concat();
        let usual = [&b"b\0\0"[..], &stored(b"text")].concat();
        let found = Found::read(&png(&[(b"zTXt", &longer), (b"zTXt", &usual)]));
        assert_eq!((found.texts.len(), found.room), (1, ALL / 4 * 3 - 4));

        // Very deep, with very long names, and with more properties than anybody could read.
        let deep = "<a b=\"c\">".repeat(100_000) + &"</d>".repeat(20_000);
        let found = properties(&deep);
        assert_eq!((found.len(), found[0].0.as_str(), found[1].0.as_str()), (DEEPEST, "a/b", "a/a/b"));
        let long = format!("<{0}><{0}><e f=\"g\"/>", "n".repeat(LONGEST_NAME / 2)) + &"<e f=\"g\"/>".repeat(100_000);
        assert_eq!(properties(&long), []);
        let many: String = (0..5000).map(|i| format!("<p:n{i}>v</p:n{i}>")).collect();
        assert_eq!(properties(&many).len(), MOST);
        // One very long name, and very many ends that do not belong to it.
        let began = std::time::Instant::now();
        let ends = format!("<{0} a=\"b\"><c d=\"e\">", "n".repeat(LONGEST / 4)) + &"</x>".repeat(200_000) + "</c></p:c></" + &"N".repeat(LONGEST / 4) + "><f>g</f>";
        assert_eq!(properties(&ends), [("f".to_string(), "g".to_string())]);
        assert!(began.elapsed().as_secs() < 5, "{:?}", began.elapsed());

        // Thousands of things that are all said to be the notes of a camera, in a long list of places.
        let entries: Vec<u8> = (0..20_000).flat_map(|id| atom(b"infe", &[&[2, 0, 0, 0], &number(id, 2), &[0, 0], b"Exif", b"\0"])).collect();
        let places: Vec<u8> = (0..65_535).flat_map(|id| [number(id, 2), vec![0, 0, 0, 1], number(8, 4), number(4, 4)].concat()).collect();
        let list = atom(b"iloc", &[&[0, 0, 0, 0, 0x44, 0], &number(65_535, 2), &places]);
        let heic = [atom(b"ftyp", &[b"heic"]), atom(b"meta", &[&[0; 4], &atom(b"iinf", &[&[0; 4], &number(20_000, 2), &entries]), &list])].concat();
        assert_eq!((Found::read(&heic).exif, item_places(&list[8..], &HashSet::from([7, 65_534, 65_535])).len()), (None, 2));
    }

    /// Nothing that is wrong with a file may stop anybody from looking at the picture.
    #[test]
    fn damaged_files_do_no_harm() {
        let exif = [&number(6, 4)[..], b"Exif\0\0", &camera()].concat();
        let entry = atom(b"infe", &[&[2, 0, 0, 0], &number(2, 2), &[0, 0], b"Exif", b"\0"]);
        let places = atom(b"iloc", &[&[1, 0, 0, 0, 0x44, 0, 0, 1], &[0, 2, 0, 0, 0, 0, 0, 1], &number(200, 4), &number(exif.len(), 4)]);
        let heic = [atom(b"ftyp", &[b"heic"]), atom(b"meta", &[&[0; 4], &atom(b"iinf", &[&[0; 4], &number(1, 2), &entry]), &places]), exif.clone()].concat();
        let icc = [&b"ICC\0\0"[..], &stored(&profile("P3", true))].concat();
        let files = [
            png(&[(b"tEXt", b"a\0b"), (b"iTXt", b"c\0\0\0\0\0d"), (b"iCCP", &icc), (b"eXIf", &camera())]),
            jpeg(&[(0xE1, &exif[4..]), (0xE2, &[b"ICC_PROFILE\0\x01\x01", &profile("x", false)[..]].concat()), (0xED, b"Photoshop 3.0\08BIM\x04\x04\0\0\0\0\0\x02ab"), (0xC0, &[8, 0, 9, 0, 9, 1, 1, 0x11, 0])]),
            [&b"RIFF\0\0\0\0WEBPANMF\x18\0\0\0"[..], &[7; 24], b"EXIF", &(camera().len() as u32).to_le_bytes(), &camera()].concat(),
            b"GIF89a\x40\x01\xF0\0\x80\0\0\0\0\0\0\0\0\x21\xFE\x02hi\0\x2C\0\0\0\0\x04\0\x04\0\0\x02\x02\x01\x02\0\x21\xFF\x0BXMP DataXMP\x02<>\0\x3B".to_vec(),
            heic,
            exr(),
            targa(32, b"TRUEVISION-XFILE.\0"),
            jp2(),
            turned_heic(&[2, 3], false),
            turned_heic(&[2, 3], true),
            b"#?RGBE\nA=b\n\n-Y 3 +X 4\n".to_vec(),
            b"qoif\0\0\0\x01\0\0\0\x01\x04\0".to_vec(),
            b"P5 #\n1 2 255 ".to_vec(),
            b"\xFF\x4F\xFF\x51\0\x2F\0\0\0\0\0\x09\0\0\0\x09\0\0\0\0\0\0\0\0".to_vec(),
            crate::inflate::tests::gzipped(b"<svg width='4' height='3'/>"),
        ];
        for whole in &files {
            for at in 0..whole.len() {
                let _ = Found::read(&whole[..at]).size();
                for wrong in [0, 0x7F, 0xFF] {
                    let mut data = whole.clone();
                    data[at] = wrong;
                    let _ = Found::read(&data).size();
                }
            }
        }
        // A place that cannot be says nothing about the next one.
        let entry = |id: usize, base: u64, from: u64| [&number(id, 2)[..], &[0, 0], &base.to_be_bytes(), &[0, 1], &from.to_be_bytes(), &number(5, 4)].concat();
        let places = [&[0, 0, 0, 0, 0x84, 0x80, 0, 2][..], &entry(1, u64::MAX, 1), &entry(2, 10, 20)].concat();
        assert_eq!(item_places(&places, &HashSet::from([1, 2])), HashMap::from([(2, (30, 5))]));
        // Pieces that take up no room, and more of them than anybody could count.
        let endless = [&[1, 0, 0, 0, 0, 0, 0xFF, 0xFF][..], &[0xFF; 2000]].concat();
        assert_eq!(item_places(&endless, &HashSet::from([7])), HashMap::new());
    }
}
