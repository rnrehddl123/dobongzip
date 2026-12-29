//! What cameras write into their photos. It is written like a TIFF file: a list of numbered notes, some of which lead to more
//! lists. Programs that paint pictures put their own things into the same places.

use dz_engine::lang::{tr, Text};
use dz_engine::trf;

use crate::markup::wide;
use crate::novel;

/// The same number means something else in each of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// About the picture.
    Picture,
    /// About how it was taken.
    Photo,
    /// About where that was.
    Place,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Text(String),
    Whole(Vec<i64>),
    /// Above and below the line.
    Ratio(Vec<(i64, i64)>),
    Real(Vec<f64>),
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub list: List,
    pub number: u16,
    pub value: Value,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exif {
    pub notes: Vec<Note>,
    /// Numbers begin with their smallest byte.
    is_small: bool,
}

const DESCRIPTION: u16 = 0x010E;
pub const MAKE: u16 = 0x010F;
pub const MODEL: u16 = 0x0110;
pub const ORIENTATION: u16 = 0x0112;
pub const SOFTWARE: u16 = 0x0131;
const CHANGED: u16 = 0x0132;
const ARTIST: u16 = 0x013B;
const RATING: u16 = 0x4746;
const COPYRIGHT: u16 = 0x8298;
const TITLE: u16 = 0x9C9B;
const REMARK: u16 = 0x9C9C;
const AUTHOR: u16 = 0x9C9D;
const KEYWORDS: u16 = 0x9C9E;
const SUBJECT: u16 = 0x9C9F;

const EXPOSURE: u16 = 0x829A;
const APERTURE: u16 = 0x829D;
const PROGRAM: u16 = 0x8822;
const SENSITIVITY: u16 = 0x8827;
/// Where else it may stand. Which of them is used says a lot about the camera, but little about the photo.
const MORE_SENSITIVITY: [u16; 3] = [0x8832, 0x8831, 0x8833];
const TAKEN: u16 = 0x9003;
const DIGITIZED: u16 = 0x9004;
const ZONE: u16 = 0x9011;
const BIAS: u16 = 0x9204;
const METERING: u16 = 0x9207;
const LIGHT: u16 = 0x9208;
const FLASH: u16 = 0x9209;
const LENGTH: u16 = 0x920A;
pub const COMMENT: u16 = 0x9286;
const COLORS: u16 = 0xA001;
const EXPOSURE_MODE: u16 = 0xA402;
const WHITE: u16 = 0xA403;
const LENGTH_IN_35: u16 = 0xA405;
const SCENE: u16 = 0xA406;
const LENS_MAKE: u16 = 0xA433;
const LENS: u16 = 0xA434;

/// How the place was found, and what is there.
const METHOD: u16 = 27;
const AREA: u16 = 28;

/// Names as everybody knows them, for notes that follow each other. A "-" stands for one that has none, or that nobody wants to
/// read.
const NAMES: [(List, u16, &str); 34] = [
    (List::Picture, 0x0100, "ImageWidth ImageLength BitsPerSample Compression"),
    (List::Picture, 0x0106, "PhotometricInterpretation"),
    (List::Picture, 0x010D, "DocumentName ImageDescription Make Model - Orientation"),
    (List::Picture, 0x0115, "SamplesPerPixel"),
    (List::Picture, 0x011A, "XResolution YResolution"),
    (List::Picture, 0x0128, "ResolutionUnit PageNumber"),
    (List::Picture, 0x0131, "Software DateTime"),
    (List::Picture, 0x013B, "Artist HostComputer - WhitePoint PrimaryChromaticities"),
    (List::Picture, 0x0211, "YCbCrCoefficients YCbCrSubSampling YCbCrPositioning ReferenceBlackWhite"),
    (List::Picture, 0x4746, "Rating - - RatingPercent"),
    (List::Picture, 0x8298, "Copyright"),
    (List::Picture, 0x9C9B, "XPTitle XPComment XPAuthor XPKeywords XPSubject"),
    (List::Picture, 0xC612, "DNGVersion - UniqueCameraModel"),
    (List::Photo, 0x829A, "ExposureTime - - FNumber"),
    (List::Photo, 0x8822, "ExposureProgram - SpectralSensitivity"),
    (List::Photo, 0x8827, "ISOSpeedRatings"),
    (List::Photo, 0x8830, "SensitivityType StandardOutputSensitivity RecommendedExposureIndex ISOSpeed"),
    (List::Photo, 0x9000, "ExifVersion - - DateTimeOriginal DateTimeDigitized"),
    (List::Photo, 0x9010, "OffsetTime OffsetTimeOriginal OffsetTimeDigitized"),
    (List::Photo, 0x9101, "ComponentsConfiguration CompressedBitsPerPixel"),
    (
        List::Photo,
        0x9201,
        "ShutterSpeedValue ApertureValue BrightnessValue ExposureBiasValue MaxApertureValue SubjectDistance MeteringMode LightSource Flash \
         FocalLength",
    ),
    (List::Photo, 0x9214, "SubjectArea"),
    (List::Photo, 0x9286, "UserComment"),
    (List::Photo, 0x9290, "SubSecTime SubSecTimeOriginal SubSecTimeDigitized"),
    (List::Photo, 0x9400, "AmbientTemperature Humidity Pressure WaterDepth Acceleration CameraElevationAngle"),
    (List::Photo, 0xA000, "FlashpixVersion ColorSpace PixelXDimension PixelYDimension RelatedSoundFile"),
    (List::Photo, 0xA20E, "FocalPlaneXResolution FocalPlaneYResolution FocalPlaneResolutionUnit"),
    (List::Photo, 0xA214, "SubjectLocation ExposureIndex - SensingMethod"),
    (List::Photo, 0xA300, "FileSource SceneType"),
    (
        List::Photo,
        0xA401,
        "CustomRendered ExposureMode WhiteBalance DigitalZoomRatio FocalLengthIn35mmFilm SceneCaptureType GainControl Contrast Saturation \
         Sharpness - SubjectDistanceRange",
    ),
    (List::Photo, 0xA420, "ImageUniqueID"),
    (
        List::Photo,
        0xA430,
        "CameraOwnerName BodySerialNumber LensSpecification LensMake LensModel LensSerialNumber ImageTitle Photographer ImageEditor \
         CameraFirmware RAWDevelopingSoftware ImageEditingSoftware MetadataEditingSoftware",
    ),
    (List::Photo, 0xA460, "CompositeImage"),
    (
        List::Place,
        0,
        "GPSVersionID GPSLatitudeRef GPSLatitude GPSLongitudeRef GPSLongitude GPSAltitudeRef GPSAltitude GPSTimeStamp GPSSatellites \
         GPSStatus GPSMeasureMode GPSDOP GPSSpeedRef GPSSpeed GPSTrackRef GPSTrack GPSImgDirectionRef GPSImgDirection GPSMapDatum \
         GPSDestLatitudeRef GPSDestLatitude GPSDestLongitudeRef GPSDestLongitude GPSDestBearingRef GPSDestBearing GPSDestDistanceRef \
         GPSDestDistance GPSProcessingMethod GPSAreaInformation GPSDateStamp GPSDifferential GPSHPositioningError",
    ),
];

/// What the numbers in some notes stand for.
const MEANINGS: [(u16, &[(i64, Text)]); 9] = [
    (
        ORIENTATION,
        &[
            (1, Text("그대로", "Upright")),
            (2, Text("좌우 뒤집힘", "Mirrored")),
            (3, Text("180° 돌아감", "Rotated 180°")),
            (4, Text("위아래 뒤집힘", "Flipped")),
            (5, Text("뒤집히고 왼쪽으로 90°", "Mirrored, rotated 90° left")),
            (6, Text("오른쪽으로 90°", "Rotated 90° right")),
            (7, Text("뒤집히고 오른쪽으로 90°", "Mirrored, rotated 90° right")),
            (8, Text("왼쪽으로 90°", "Rotated 90° left")),
        ],
    ),
    (0x0128, &[(2, Text("인치", "Inches")), (3, Text("센티미터", "Centimeters"))]),
    (
        PROGRAM,
        &[
            (1, Text("수동", "Manual")),
            (2, Text("프로그램 자동", "Program")),
            (3, Text("조리개 우선", "Aperture priority")),
            (4, Text("셔터 우선", "Shutter priority")),
            (5, Text("심도 우선", "Creative")),
            (6, Text("동체", "Action")),
            (7, Text("인물", "Portrait")),
            (8, Text("풍경", "Landscape")),
        ],
    ),
    (
        METERING,
        &[
            (1, Text("평균", "Average")),
            (2, Text("중앙부 중점", "Center-weighted")),
            (3, Text("스팟", "Spot")),
            (4, Text("멀티 스팟", "Multi-spot")),
            (5, Text("다분할", "Multi-segment")),
            (6, Text("부분", "Partial")),
        ],
    ),
    (
        LIGHT,
        &[
            (1, Text("태양광", "Daylight")),
            (2, Text("형광등", "Fluorescent")),
            (3, Text("백열등", "Tungsten")),
            (4, Text("플래시", "Flash")),
            (9, Text("맑음", "Fine weather")),
            (10, Text("흐림", "Cloudy")),
            (11, Text("그늘", "Shade")),
        ],
    ),
    (COLORS, &[(1, Text::same("sRGB")), (2, Text::same("Adobe RGB")), (0xFFFF, Text("정해지지 않음", "Uncalibrated"))]),
    (EXPOSURE_MODE, &[(0, Text("자동", "Auto")), (1, Text("수동", "Manual")), (2, Text("자동 브라케팅", "Auto bracket"))]),
    (WHITE, &[(0, Text("자동", "Auto")), (1, Text("수동", "Manual"))]),
    (SCENE, &[(0, Text("표준", "Standard")), (1, Text("풍경", "Landscape")), (2, Text("인물", "Portrait")), (3, Text("야경", "Night"))]),
];

/// No list has more notes than this, no note more numbers than that, and nobody writes longer texts, not even all together.
const MOST_NOTES: usize = 2000;
const MOST_NUMBERS: usize = 32;
const LONGEST: usize = 16 << 20;

struct Data<'a> {
    data: &'a [u8],
    is_small: bool,
}

/// What has been read so far.
struct Found {
    notes: Vec<Note>,
    /// Any number of notes may lead to the same list, but it is read once.
    lists: Vec<List>,
    /// How much may still come in texts, many of which may be the same one.
    room: usize,
}

impl<'a> Data<'a> {
    fn bytes(&self, at: usize, count: usize) -> Option<&'a [u8]> {
        self.data.get(at..at.checked_add(count)?)
    }

    fn number(&self, at: usize, count: usize) -> Option<u64> {
        let bytes = self.bytes(at, count)?.iter();
        let add = |n: u64, b: &u8| n << 8 | *b as u64;
        Some(if self.is_small { bytes.rev().fold(0, add) } else { bytes.fold(0, add) })
    }

    fn value(&self, kind: u64, at: usize, count: usize) -> Option<Value> {
        let whole = |size: usize, signed: bool| {
            let read = |i: usize| {
                let number = self.number(at + i * size, size)?;
                let unused = 64 - 8 * size as u32;
                Some(if signed { (number << unused) as i64 >> unused } else { number as i64 })
            };
            (0..count).map(read).collect::<Option<Vec<i64>>>()
        };
        let pairs = |list: Vec<i64>| list.as_chunks::<2>().0.iter().map(|pair| (pair[0], pair[1])).collect();
        Some(match kind {
            2 => Value::Text(text(self.bytes(at, count)?)),
            // Numbers, letters, or something else, which only depends on what the note is about.
            1 | 7 => Value::Bytes(self.bytes(at, count)?.to_vec()),
            3 => Value::Whole(whole(2, false)?),
            4 | 13 => Value::Whole(whole(4, false)?),
            6 => Value::Whole(whole(1, true)?),
            8 => Value::Whole(whole(2, true)?),
            9 => Value::Whole(whole(4, true)?),
            5 | 10 => {
                let own = Data { data: self.data, is_small: self.is_small };
                let read = |i: usize| {
                    let number = own.number(at + i * 4, 4)?;
                    Some(if kind == 10 { number as u32 as i32 as i64 } else { number as i64 })
                };
                Value::Ratio(pairs((0..count * 2).map(read).collect::<Option<Vec<i64>>>()?))
            }
            11 => Value::Real((0..count).map(|i| self.number(at + i * 4, 4).map(|n| f32::from_bits(n as u32) as f64)).collect::<Option<_>>()?),
            12 => Value::Real((0..count).map(|i| self.number(at + i * 8, 8).map(f64::from_bits)).collect::<Option<_>>()?),
            _ => return None,
        })
    }

    fn list(&self, list: List, at: usize, found: &mut Found) {
        if found.lists.contains(&list) {
            return;
        }
        found.lists.push(list);
        let count = self.number(at, 2).unwrap_or(0) as usize;
        for entry in (0..count.min(MOST_NOTES)).map(|i| at + 2 + i * 12) {
            let (Some(number), Some(kind), Some(count)) = (self.number(entry, 2), self.number(entry + 2, 2), self.number(entry + 4, 4)) else { return };
            let (number, count) = (number as u16, count as usize);
            let size = match kind {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 | 13 => 4,
                5 | 10 | 12 => 8,
                _ => continue,
            };
            let is_text = matches!(kind, 1 | 2 | 7);
            let most = if is_text { found.room } else { MOST_NUMBERS };
            if count == 0 || count > most {
                continue;
            }
            // What is short enough stands right there.
            let place = if count * size <= 4 { Some(entry + 8) } else { self.number(entry + 8, 4).map(|at| at as usize) };
            let Some(value) = place.and_then(|place| self.value(kind, place, count)) else { continue };
            if is_text {
                found.room -= count;
            }
            // The others lead to nothing more.
            let next = match (list, number) {
                (List::Picture, 0x8769) => Some(List::Photo),
                (List::Picture, 0x8825) => Some(List::Place),
                _ => None,
            };
            match (next, &value) {
                (Some(next), Value::Whole(at)) => self.list(next, at[0] as usize, found),
                _ if found.notes.len() < MOST_NOTES => found.notes.push(Note { list, number, value }),
                _ => {}
            }
        }
    }
}

/// Without what C needs at the end of its texts.
pub fn text(data: &[u8]) -> String {
    let is_wide = matches!(data, [0xFF, 0xFE, ..] | [0xFE, 0xFF, ..]);
    let end = data.iter().rposition(|b| *b != 0 || is_wide).map_or(0, |at| at + 1);
    novel::note_of(&data[..end]).0.replace('\0', " ").trim().to_string()
}

/// These say at their beginning how they are written.
fn is_comment(list: List, number: u16) -> bool {
    matches!((list, number), (List::Photo, COMMENT) | (List::Place, METHOD | AREA))
}

/// Makes one number out of two bytes.
type Order = fn([u8; 2]) -> u16;

/// Two bytes for each letter. Some say at the beginning which of them comes first.
fn wide_text(data: &[u8], order: Order) -> String {
    let text = match data {
        [0xFF, 0xFE, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => wide(rest, u16::from_be_bytes),
        _ => wide(data, order),
    };
    text.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()
}

/// Which of the two bytes comes first in a comment is not always what the rest of the notes says. That is only so if the other
/// way around, less of it is what nobody writes.
fn likely_order(data: &[u8], is_small: bool) -> Order {
    let (said, other): (Order, Order) = if is_small { (u16::from_le_bytes, u16::from_be_bytes) } else { (u16::from_be_bytes, u16::from_le_bytes) };
    let odd = |order: Order| char::decode_utf16(data.as_chunks::<2>().0.iter().map(|pair| order(*pair))).filter(|letter| letter.as_ref().map_or(true, is_odd)).count();
    if odd(other) < odd(said) { other } else { said }
}

/// Hardly anybody uses these, but many of them come out if the two bytes of other letters are taken the wrong way around.
fn is_odd(letter: &char) -> bool {
    match *letter {
        '\t' | '\n' | '\r' => false,
        // Simple letters look like the next ones that way, but these few are really used.
        '─' | '☀' | '\u{3000}' | '一' | '刀' | '开' | '最' | '紀' => false,
        '\u{2000}'..='\u{7E00}' if *letter as u32 & 0xFF == 0 => true,
        // Among them "가" and "관".
        '\0'..='\x1F' | '\x7F'..='\u{9F}' | '¬' | '\u{AD}' => true,
        '\u{3400}'..='\u{4DFF}' | '\u{A000}'..='\u{ABFF}' | '\u{E000}'..='\u{F8FF}' | '\u{FFF0}'..='\u{FFFF}' => true,
        _ => false,
    }
}

/// All notes that have a name.
fn names() -> impl Iterator<Item = (List, u16, &'static str)> {
    let numbered = |(list, first, names): &(List, u16, &'static str)| {
        let (list, first) = (*list, *first);
        (first..).zip(names.split_whitespace()).filter(|(_, name)| *name != "-").map(move |(number, name)| (list, number, name))
    };
    NAMES.iter().flat_map(numbered)
}

fn decimal(value: f64) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn divided((above, below): (i64, i64)) -> Option<f64> {
    (below != 0).then_some(above as f64 / below as f64)
}

impl Value {
    fn first(&self) -> Option<f64> {
        match self {
            Value::Whole(list) => list.first().map(|n| *n as f64),
            Value::Ratio(list) => divided(*list.first()?),
            Value::Real(list) => list.first().copied(),
            Value::Text(text) => text.parse().ok(),
            Value::Bytes(bytes) => bytes.first().map(|b| *b as f64),
        }
        .filter(|n| n.is_finite())
    }
}

impl Exif {
    /// Takes whole TIFF files as well, among them the raw data of many cameras.
    pub fn read(data: &[u8]) -> Option<Exif> {
        let data = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
        let is_small = match data.get(..4)? {
            // Olympus and Panasonic have signs of their own, and so has JPEG XR.
            b"II*\0" | b"IIRO" | b"IIRS" | b"IIU\0" | [b'I', b'I', 0xBC, 1] => true,
            b"MM\0*" | b"MMOR" => false,
            _ => return None,
        };
        let data = Data { data, is_small };
        let mut found = Found { notes: Vec::new(), lists: Vec::new(), room: LONGEST };
        data.list(List::Picture, data.number(4, 4)? as usize, &mut found);
        Some(Exif { notes: found.notes, is_small })
    }

    /// Some cameras do not write one list that leads to the others, but each of them by itself, and each of them once.
    pub fn add(&mut self, list: List, data: &[u8]) {
        if !self.notes.iter().any(|note| note.list == list) {
            let other = Exif::read(data).unwrap_or_default();
            self.notes.extend(other.notes.into_iter().map(|note| Note { list, ..note }));
        }
    }

    pub fn get(&self, list: List, number: u16) -> Option<&Value> {
        self.notes.iter().find(|note| (note.list, note.number) == (list, number)).map(|note| &note.value)
    }

    /// `None` if there is nothing to be read.
    pub fn text(&self, list: List, number: u16) -> Option<String> {
        self.text_in(list, number, self.get(list, number)?)
    }

    fn text_in(&self, list: List, number: u16, value: &Value) -> Option<String> {
        let text = match value {
            Value::Text(text) => text.clone(),
            Value::Bytes(bytes) if is_comment(list, number) => self.comment(bytes),
            // Windows always writes its own ones like this, whatever the rest does.
            Value::Bytes(bytes) if list == List::Picture && (TITLE..=SUBJECT).contains(&number) => wide_text(bytes, u16::from_le_bytes),
            Value::Bytes(bytes) => text(bytes),
            _ => return None,
        };
        // Cameras that have nothing to say fill it with spaces.
        Some(text).filter(|text| !text.trim().is_empty())
    }

    fn number(&self, list: List, number: u16) -> Option<f64> {
        self.get(list, number)?.first()
    }

    /// Says at its beginning how it is written.
    fn comment(&self, data: &[u8]) -> String {
        let Some((kind, rest)) = data.split_at_checked(8) else { return text(data) };
        match kind {
            b"UNICODE\0" => wide_text(rest, likely_order(rest, self.is_small)),
            b"ASCII\0\0\0" | [0, 0, 0, 0, 0, 0, 0, 0] => text(rest),
            b"JIS\0\0\0\0\0" => String::new(),
            _ => text(data),
        }
    }

    /// Number of the way in which the picture has to be turned, from 1 to 8.
    pub fn turn(&self) -> Option<u32> {
        self.number(List::Picture, ORIENTATION).map(|turn| turn as u32).filter(|turn| (1..=8).contains(turn))
    }

    /// The pixels of the picture that a TIFF file begins with. `None` if it says that this is only a small version of another one,
    /// as many cameras do.
    pub fn stored_size(&self) -> Option<(u32, u32)> {
        let number = |number: u16| self.number(List::Picture, number).map(|n| n as u32);
        let is_whole = number(0x00FE).is_none_or(|kind| kind & 1 == 0);
        is_whole.then_some((number(0x0100)?, number(0x0101)?))
    }

    // ---- as people say it ----
    /// "2026-12-24 15:32:10"
    fn date(&self, list: List, number: u16) -> Option<String> {
        let text = self.text(list, number)?;
        let digits = text.bytes().filter(u8::is_ascii_digit).count();
        // A clock that nobody has ever set writes zeros.
        let is_date = text.len() >= 10 && digits >= 8 && !text.starts_with("0000") && text.is_char_boundary(10);
        is_date.then(|| format!("{}{}", text[..10].replace(':', "-"), &text[10..]))
    }

    /// When the photo was taken, or at least when somebody has worked on it.
    pub fn taken(&self) -> Option<String> {
        let taken = self.date(List::Photo, TAKEN).map(|date| match self.text(List::Photo, ZONE) {
            Some(zone) if zone.len() == 6 => format!("{date} ({zone})"),
            _ => date,
        });
        taken.or_else(|| self.date(List::Photo, DIGITIZED)).or_else(|| self.date(List::Picture, CHANGED))
    }

    /// Most of them say who has made them in the name of the camera as well.
    pub fn camera(&self) -> Option<String> {
        whole_name(self.text(List::Picture, MAKE), self.text(List::Picture, MODEL)?)
    }

    pub fn lens(&self) -> Option<String> {
        // Cameras that do not know which one it is write "----".
        let name = self.text(List::Photo, LENS).filter(|name| name.contains(char::is_alphanumeric))?;
        whole_name(self.text(List::Photo, LENS_MAKE), name)
    }

    /// "1/120초"
    pub fn exposure(&self) -> Option<String> {
        let seconds = self.number(List::Photo, EXPOSURE).filter(|s| *s > 0.0)?;
        // Longer ones are not said in parts of a second.
        let text = if seconds >= 0.3 { decimal((seconds * 10.0).round() / 10.0) } else { format!("1/{}", (1.0 / seconds).round()) };
        Some(trf!("{text}초", "{text} s"))
    }

    pub fn aperture(&self) -> Option<String> {
        self.number(List::Photo, APERTURE).filter(|f| *f > 0.0).map(|f| format!("f/{}", decimal((f * 10.0).round() / 10.0)))
    }

    pub fn sensitivity(&self) -> Option<String> {
        let read = |number: u16| self.number(List::Photo, number).filter(|iso| *iso > 0.0);
        // The usual place has no room for more than that, so the real number stands somewhere else.
        let is_full = |iso: &f64| *iso >= u16::MAX as f64;
        let usual = read(SENSITIVITY);
        usual.filter(|iso| !is_full(iso)).or_else(|| MORE_SENSITIVITY.into_iter().find_map(read)).or(usual).map(decimal)
    }

    /// The length of the lens, and what would show the same on film.
    pub fn length(&self) -> Option<(String, Option<String>)> {
        let own = self.number(List::Photo, LENGTH).filter(|mm| *mm > 0.0)?;
        let film = self.number(List::Photo, LENGTH_IN_35).filter(|mm| *mm > 0.0);
        let rounded = |mm: f64| format!("{} mm", decimal((mm * 10.0).round() / 10.0));
        Some((rounded(own), film.filter(|film| (film - own).abs() > 0.5).map(rounded)))
    }

    fn degrees(&self, number: u16, reference: u16, negative: &str) -> Option<f64> {
        let parts: Vec<f64> = match self.get(List::Place, number)? {
            Value::Ratio(parts) => parts.iter().map(|part| divided(*part)).collect::<Option<_>>()?,
            Value::Real(parts) => parts.clone(),
            _ => return None,
        };
        let sum = parts.iter().rev().fold(0.0, |sum, part| sum / 60.0 + part);
        let is_negative = self.text(List::Place, reference).is_some_and(|r| r.eq_ignore_ascii_case(negative));
        Some(if is_negative { -sum } else { sum }).filter(|sum| sum.is_finite() && parts.len() <= 3)
    }

    /// "37.566535, 126.977969", as every map understands it.
    pub fn place(&self) -> Option<String> {
        let (north, east) = (self.degrees(2, 1, "S")?, self.degrees(4, 3, "W")?);
        // Phones that did not know where they were write zeros.
        let is_somewhere = north.abs() <= 90.0 && east.abs() <= 180.0 && (north, east) != (0.0, 0.0);
        is_somewhere.then(|| format!("{north:.6}, {east:.6}"))
    }

    fn height(&self) -> Option<String> {
        let height = self.number(List::Place, 6)?;
        let is_below = self.number(List::Place, 5) == Some(1.0);
        self.place().map(|_| format!("{} m", decimal((if is_below { -height } else { height } * 10.0).round() / 10.0)))
    }

    fn flash(&self) -> Option<String> {
        let state = self.number(List::Photo, FLASH)? as u32;
        // Some have none at all.
        (state & 0x20 == 0).then(|| {
            let how = if state >> 3 & 3 == 3 { tr(" (자동)", " (auto)") } else { "" };
            format!("{}{how}", if state & 1 == 1 { tr("켜짐", "Fired") } else { tr("꺼짐", "Did not fire") })
        })
    }

    fn meaning(&self, list: List, number: u16) -> Option<String> {
        let value = self.number(list, number)? as i64;
        meaning(number, value).map(str::to_string)
    }

    /// What somebody who takes photos wants to know, the most important things first.
    pub fn about_photo(&self) -> Vec<(&'static str, String)> {
        let length = self.length().map(|(own, film)| match film {
            Some(film) => trf!("{own} (35mm 환산 {film})", "{own} (35mm equivalent: {film})"),
            None => own,
        });
        let bias = self.number(List::Photo, BIAS).filter(|ev| ev.abs() >= 0.05).map(|ev| format!("{}{} EV", if ev > 0.0 { "+" } else { "" }, decimal((ev * 10.0).round() / 10.0)));
        let photo = |number: u16| self.meaning(List::Photo, number);
        let all = [
            (tr("찍은 날짜", "Taken"), self.taken()),
            (tr("카메라", "Camera"), self.camera()),
            (tr("렌즈", "Lens"), self.lens()),
            (tr("셔터 속도", "Shutter speed"), self.exposure()),
            (tr("조리개", "Aperture"), self.aperture()),
            (tr("ISO 감도", "ISO"), self.sensitivity()),
            (tr("초점 거리", "Focal length"), length),
            (tr("노출 보정", "Exposure bias"), bias),
            (tr("촬영 모드", "Program"), photo(PROGRAM)),
            (tr("측광", "Metering"), photo(METERING)),
            (tr("화이트 밸런스", "White balance"), photo(WHITE)),
            (tr("플래시", "Flash"), self.flash()),
            (tr("위치", "Location"), self.place()),
            (tr("고도", "Altitude"), self.height()),
        ];
        let is_photo = all.iter().skip(1).any(|(_, value)| value.is_some());
        all.into_iter().filter(|_| is_photo).filter_map(|(name, value)| Some((name, value?))).collect()
    }

    /// What somebody has written about it.
    pub fn about_picture(&self) -> Vec<(&'static str, String)> {
        let own = |number: u16| self.text(List::Picture, number);
        let rating = self.number(List::Picture, RATING).filter(|stars| (1.0..=5.0).contains(stars)).map(|stars| "★".repeat(stars as usize));
        let all = [
            (tr("제목", "Title"), own(TITLE)),
            (tr("설명", "Description"), own(DESCRIPTION)),
            (tr("메모", "Comment"), own(REMARK)),
            (tr("태그", "Keywords"), own(KEYWORDS)),
            (tr("별점", "Rating"), rating),
            (tr("만든 사람", "Author"), own(ARTIST).or_else(|| own(AUTHOR))),
            (tr("저작권", "Copyright"), own(COPYRIGHT)),
            (tr("프로그램", "Software"), own(SOFTWARE)),
        ];
        all.into_iter().filter_map(|(name, value)| Some((name, value?))).collect()
    }

    /// Every single note that says something, with its usual name.
    pub fn all(&self) -> Vec<(&'static str, String)> {
        let names: Vec<_> = names().collect();
        let written = |note: &Note| {
            let (_, _, name) = names.iter().find(|(list, number, _)| (*list, *number) == (note.list, note.number))?;
            Some((*name, self.written(note)?))
        };
        self.notes.iter().filter_map(written).collect()
    }

    fn written(&self, note: &Note) -> Option<String> {
        let Note { list, number, value } = note;
        let list_of = |parts: Vec<String>| Some(parts.join(", ")).filter(|text| !text.is_empty());
        let numbers = |all: Vec<i64>| {
            let known = all.first().filter(|_| all.len() == 1).and_then(|value| meaning(*number, *value));
            known.map(str::to_string).or_else(|| list_of(all.iter().map(i64::to_string).collect()))
        };
        // A few bytes are numbers, except where people write.
        let is_written = is_comment(*list, *number) || matches!((list, *number), (List::Picture, TITLE..=SUBJECT));
        match (list, *number, value) {
            (List::Photo, EXPOSURE, _) => self.exposure(),
            (List::Photo, APERTURE, _) => self.aperture(),
            (List::Photo, FLASH, _) => self.flash(),
            (List::Place, 2 | 4, Value::Ratio(parts)) if parts.len() == 3 => {
                let [degrees, minutes, seconds] = [0, 1, 2].map(|i| divided(parts[i]).map(decimal));
                Some(format!("{}° {}′ {}″", degrees?, minutes?, seconds?))
            }
            (_, _, Value::Whole(all)) => numbers(all.clone()),
            (_, _, Value::Ratio(all)) => list_of(all.iter().filter_map(|part| divided(*part)).map(decimal).collect()),
            (_, _, Value::Real(all)) => list_of(all.iter().copied().map(decimal).collect()),
            // "0232"
            (List::Photo, 0x9000 | 0xA000, Value::Bytes(version)) if version.len() == 4 => Some(text(version)),
            (_, _, Value::Bytes(bytes)) if bytes.len() <= 4 && !is_written => numbers(bytes.iter().map(|b| i64::from(*b)).collect()),
            // There may be others with the same number, each of which says something of its own.
            (list, number, value) => self.text_in(*list, number, value),
        }
    }
}

fn meaning(number: u16, value: i64) -> Option<&'static str> {
    let (_, meanings) = MEANINGS.iter().find(|(own, _)| *own == number)?;
    meanings.iter().find(|(own, _)| *own == value).map(|(_, text)| text.get())
}

/// "Canon" and "Canon EOS R5" are only the second one.
fn whole_name(maker: Option<String>, name: String) -> Option<String> {
    let first = maker.as_deref().and_then(|maker| maker.split_whitespace().next()).unwrap_or_default();
    // "NIKON CORPORATION" is not what anybody calls it.
    let is_said = first.is_empty() || name.to_lowercase().contains(&first.to_lowercase());
    Some(if is_said { name } else { format!("{first} {name}") })
}

/// Writes such notes, for tests and for pictures of this program.
#[cfg(any(test, debug_assertions))]
pub mod sample {
    #[cfg(test)]
    use super::COMMENT;

    /// One note as it is written: its number, its kind, how many there are, and what it says.
    pub type Written = (u16, u16, u32, Vec<u8>);

    pub fn ascii(number: u16, text: &str) -> Written {
        (number, 2, text.len() as u32 + 1, [text.as_bytes(), b"\0"].concat())
    }

    #[cfg(test)]
    pub fn unicode_comment(text: &str, is_small: bool) -> Written {
        let letters = text.encode_utf16().flat_map(|u| if is_small { u.to_le_bytes() } else { u.to_be_bytes() });
        let data: Vec<u8> = b"UNICODE\0".iter().copied().chain(letters).collect();
        (COMMENT, 7, data.len() as u32, data)
    }

    /// Lists for the picture, for the photo and for the place, one after the other.
    pub fn write(is_small: bool, lists: [Vec<Written>; 3]) -> Vec<u8> {
        let number = |value: u32, count: usize| if is_small { value.to_le_bytes()[..count].to_vec() } else { value.to_be_bytes()[4 - count..].to_vec() };
        let mut data = [if is_small { &b"II*\0"[..] } else { b"MM\0*" }, &number(8, 4)].concat();
        let [mut first, photo, place] = lists;
        let size = |list: &Vec<Written>, more: usize| 2 + (list.len() + more) * 12 + 4 + list.iter().map(|(.., v)| if v.len() > 4 { v.len() + v.len() % 2 } else { 0 }).sum::<usize>();
        let more = [&photo, &place].iter().filter(|l| !l.is_empty()).count();
        let photo_at = 8 + size(&first, more);
        let place_at = photo_at + if photo.is_empty() { 0 } else { size(&photo, 0) };
        for (list, number_of_it, at) in [(&photo, 0x8769, photo_at), (&place, 0x8825, place_at)] {
            if !list.is_empty() {
                first.push((number_of_it, 4, 1, number(at as u32, 4)));
            }
        }
        for list in [first, photo, place].iter().filter(|l| !l.is_empty()) {
            let (mut notes, mut values) = (number(list.len() as u32, 2), Vec::new());
            let values_at = data.len() + 2 + list.len() * 12 + 4;
            for (tag, kind, count, value) in list {
                notes.extend([number(*tag as u32, 2), number(*kind as u32, 2), number(*count, 4)].concat());
                if value.len() > 4 {
                    notes.extend(number((values_at + values.len()) as u32, 4));
                    values.extend(value);
                    values.resize(values.len().next_multiple_of(2), 0);
                } else {
                    notes.extend(value.iter().copied().chain([0; 4]).take(4));
                }
            }
            data.extend([notes, vec![0; 4], values].concat());
        }
        data
    }
}

#[cfg(test)]
pub mod tests {
    pub use super::sample::*;
    use super::*;

    fn photo(is_small: bool) -> Vec<u8> {
        let number = |value: u32| if is_small { value.to_le_bytes() } else { value.to_be_bytes() };
        let short = |value: u16| if is_small { value.to_le_bytes().to_vec() } else { value.to_be_bytes().to_vec() };
        let ratio = |parts: &[(u32, u32)]| parts.iter().flat_map(|(a, b)| [number(*a), number(*b)].concat()).collect::<Vec<u8>>();
        let title: Vec<u8> = "도봉산\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        write(
            is_small,
            [
                vec![ascii(MAKE, "Apple"), ascii(MODEL, "iPhone 15 Pro"), (ORIENTATION, 3, 1, short(6)), ascii(SOFTWARE, "17.1"), (TITLE, 1, title.len() as u32, title)],
                vec![
                    (EXPOSURE, 5, 1, ratio(&[(1, 120)])),
                    (APERTURE, 5, 1, ratio(&[(178, 100)])),
                    (SENSITIVITY, 3, 1, short(80)),
                    (0x9000, 7, 4, b"0232".to_vec()),
                    ascii(TAKEN, "2026:12:24 15:32:10"),
                    ascii(ZONE, "+09:00"),
                    (BIAS, 10, 1, ratio(&[(-1i32 as u32, 3)])),
                    (METERING, 3, 1, short(5)),
                    (FLASH, 3, 1, short(0x18)),
                    (LENGTH, 5, 1, ratio(&[(6765, 1000)])),
                    (0x927C, 7, 9, b"Apple iOS".to_vec()),
                    (LENGTH_IN_35, 3, 1, short(24)),
                    ascii(LENS, "iPhone 15 Pro back triple camera 6.765mm f/1.78"),
                ],
                vec![
                    ascii(1, "N"),
                    (2, 5, 3, ratio(&[(37, 1), (33, 1), (5953, 100)])),
                    ascii(3, "W"),
                    (4, 5, 3, ratio(&[(126, 1), (58, 1), (4069, 100)])),
                    (5, 1, 1, vec![1]),
                    (6, 5, 1, ratio(&[(384, 10)])),
                ],
            ],
        )
    }

    #[test]
    fn photos_say_how_they_were_taken() {
        for is_small in [true, false] {
            let exif = Exif::read(&photo(is_small)).unwrap();
            let expected = [
                ("찍은 날짜", "2026-12-24 15:32:10 (+09:00)"),
                ("카메라", "Apple iPhone 15 Pro"),
                ("렌즈", "iPhone 15 Pro back triple camera 6.765mm f/1.78"),
                ("셔터 속도", "1/120초"),
                ("조리개", "f/1.8"),
                ("ISO 감도", "80"),
                ("초점 거리", "6.8 mm (35mm 환산 24 mm)"),
                ("노출 보정", "-0.3 EV"),
                ("측광", "다분할"),
                ("플래시", "꺼짐 (자동)"),
                ("위치", "37.566536, -126.977969"),
                ("고도", "-38.4 m"),
            ];
            assert_eq!(exif.about_photo(), expected.map(|(name, value)| (name, value.to_string())));
            assert_eq!(exif.about_picture(), [("제목", "도봉산".to_string()), ("프로그램", "17.1".into())]);
            let all = exif.all();
            let find = |name: &str| all.iter().find(|(own, _)| *own == name).map(|(_, value)| value.as_str());
            assert_eq!((find("Orientation"), find("ExifVersion"), find("FNumber")), (Some("오른쪽으로 90°"), Some("0232"), Some("f/1.8")));
            assert_eq!((find("GPSLatitude"), find("GPSAltitudeRef"), find("MakerNote")), (Some("37° 33′ 59.53″"), Some("1"), None));
            // The same with the sign that JPEG files have in front of it.
            assert_eq!(Exif::read(&[b"Exif\0\0", &photo(is_small)[..]].concat()).as_ref(), Some(&exif));
        }
    }

    #[test]
    fn every_note_has_one_name() {
        let all: Vec<_> = names().collect();
        for (i, (list, number, name)) in all.iter().enumerate() {
            assert!(all[..i].iter().all(|(l, n, other)| other != name && (l, n) != (list, number)), "{name}");
        }
        let number = |wanted: &str| all.iter().find(|(.., name)| *name == wanted).map(|(_, number, _)| *number);
        for (name, wanted) in [("Orientation", 0x112), ("FNumber", 0x829D), ("FocalLength", 0x920A), ("SubjectDistanceRange", 0xA40C), ("SensingMethod", 0xA217), ("PrimaryChromaticities", 0x13F), ("LensModel", 0xA434), ("GPSHPositioningError", 31), ("RatingPercent", 0x4749)] {
            assert_eq!(number(name), Some(wanted), "{name}");
        }
    }

    #[test]
    fn comments_are_read_however_they_are_written() {
        let prompt = "a cat, 고양이, <lora:cat:0.8>\nNegative prompt: dog";
        let read = |is_small, note: Written| Exif::read(&write(is_small, [vec![], vec![note], vec![]])).unwrap().text(List::Photo, COMMENT);
        // Many programs do not care for the order that the rest is written in.
        for (whole, own) in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(read(whole, unicode_comment(prompt, own)).as_deref(), Some(prompt), "{whole} {own}");
        }
        let bytes = |data: &[u8]| (COMMENT, 7, data.len() as u32, data.to_vec());
        for start in [&b"ASCII\0\0\0"[..], &[0; 8], b""] {
            assert_eq!(read(true, bytes(&[start, prompt.as_bytes()].concat())).as_deref(), Some(prompt));
        }
        assert_eq!((read(true, bytes(b"ASCII\0\0\0      \0")), read(false, bytes(&[0; 40])), read(true, bytes(b"abc")).as_deref()), (None, None, Some("abc")));
        for is_small in [true, false] {
            // Nothing is turned around without need, whatever somebody writes.
            for text in [
                "도봉산", "가족", "저녁", "가", "봄·여름", "“가을”", "♥가족♥", "── 가족 ──", "ㅋㅋㅋ", "今日は　晴れ", "最後", "一", "ガス", "山に 😀", "😀", "É", "ÄÖÜ", "שלום", "سلام",
                "สวัสดี ๒๕", "Привет", "1.5 m³ ¬",
            ] {
                assert_eq!(read(is_small, unicode_comment(text, is_small)).as_deref(), Some(text));
            }
            // Spaces and simple letters are nothing that anybody writes if their bytes are the other way around.
            for text in ["오늘 산에 갔다", "가을, 저녁", "대전 2박 3일", "저 a", "a", "今日は晴れ (東京)"] {
                assert_eq!(read(is_small, unicode_comment(text, !is_small)).as_deref(), Some(text));
            }
        }
        // Phones say in the same way how they have found the place.
        for (written, method) in [(&b"ASCII\0\0\0CELLID"[..], "CELLID"), (b"GPS", "GPS")] {
            let place = Exif::read(&write(true, [vec![], vec![], vec![(METHOD, 7, written.len() as u32, written.to_vec())]])).unwrap();
            assert_eq!(place.all(), [("GPSProcessingMethod", method.to_string())]);
        }
    }

    /// Two people may have a right to the same photo. That does not mean that each letter has two bytes.
    #[test]
    fn texts_may_have_empty_bytes() {
        let read = |written: &[u8]| Exif::read(&write(true, [vec![(COPYRIGHT, 2, written.len() as u32, written.to_vec())], vec![], vec![]])).unwrap().text(List::Picture, COPYRIGHT);
        for (written, text) in [
            (&b"John Smith\0Jane Doe\0"[..], "John Smith Jane Doe"),
            (b" \0Jane Doe\0", "Jane Doe"),
            ("홍길동\0임꺽정\0\0".as_bytes(), "홍길동 임꺽정"),
            // Some do that, and say so.
            (b"\xFF\xFE\x00\xAC\x71\xC8\x41\x00\0\0", "가족A"),
            (b"\xFE\xFF\xAC\x00\xC8\x71\0\0", "가족"),
        ] {
            assert_eq!(read(written).as_deref(), Some(text));
        }
    }

    /// Four bytes stand where otherwise the place of a longer text does.
    #[test]
    fn one_letter_is_a_text_as_well() {
        for (written, title) in [("봄\0", "봄"), ("봄", "봄"), ("A\0", "A"), ("도봉산\0", "도봉산"), ("가\0", "가"), ("一\0", "一")] {
            let letters: Vec<u8> = written.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let exif = Exif::read(&write(true, [vec![(TITLE, 1, letters.len() as u32, letters)], vec![], vec![]])).unwrap();
            assert_eq!((exif.about_picture(), exif.all()), (vec![("제목", title.to_string())], vec![("XPTitle", title.to_string())]), "{written:?}");
        }
        let short = Exif::read(&write(true, [vec![(TITLE, 1, 2, vec![0, 0])], vec![(COMMENT, 7, 3, b"abc".to_vec())], vec![]])).unwrap();
        assert_eq!((short.about_picture(), short.all()), (vec![], vec![("UserComment", "abc".to_string())]));
        // Others with as many bytes are numbers, and some of them mean something.
        let numbers = Exif::read(&write(true, [vec![(ORIENTATION, 1, 1, vec![6])], vec![], vec![(0, 1, 4, vec![2, 3, 0, 0]), (5, 1, 1, vec![1])]])).unwrap();
        assert_eq!(numbers.all(), [("Orientation", "오른쪽으로 90°"), ("GPSVersionID", "2, 3, 0, 0"), ("GPSAltitudeRef", "1")].map(|(name, value)| (name, value.to_string())));
        assert_eq!(numbers.turn(), Some(6));
    }

    /// Windows has written these bytes itself. The small one always comes first, whatever the rest does.
    #[test]
    fn titles_from_windows_are_read() {
        let written: [(u16, &[u8]); 4] = [
            (TITLE, &[0x00, 0xAC, 0x71, 0xC8, 0, 0]),
            (REMARK, &[0x00, 0xC8, 0x41, 0xB1, 0, 0]),
            (KEYWORDS, &[0x00, 0xB3, 0x04, 0xC8, 0x3B, 0, 0x00, 0xAC, 0x44, 0xC7, 0, 0]),
            (SUBJECT, &[0x00, 0xAD, 0x11, 0xAD, 0, 0]),
        ];
        for is_small in [false, true] {
            let exif = Exif::read(&write(is_small, [written.map(|(number, data)| (number, 1, data.len() as u32, data.to_vec())).to_vec(), vec![], vec![]])).unwrap();
            assert_eq!(exif.about_picture(), [("제목", "가족"), ("메모", "저녁"), ("태그", "대전;가을")].map(|(name, value)| (name, value.to_string())));
            assert_eq!(exif.all().last(), Some(&("XPSubject", "관광".to_string())));
        }
    }

    #[test]
    fn some_cameras_do_not_know_their_lens() {
        let lens = |name: &str| Exif::read(&write(true, [vec![], vec![ascii(LENS, name)], vec![]])).unwrap().lens();
        assert_eq!((lens("----"), lens("FE 85mm F1.4 GM").as_deref()), (None, Some("FE 85mm F1.4 GM")));
    }

    #[test]
    fn high_sensitivities_have_a_place_of_their_own() {
        let iso = |notes: &[(u16, u32)]| {
            let notes = notes.iter().map(|(number, value)| (*number, if *number == SENSITIVITY { 3 } else { 4 }, 1, value.to_le_bytes().to_vec())).collect();
            Exif::read(&write(true, [vec![], notes, vec![]])).unwrap().sensitivity()
        };
        assert_eq!(iso(&[(SENSITIVITY, 65535), (0x8830, 2), (0x8832, 102_400)]).as_deref(), Some("102400"));
        assert_eq!(iso(&[(SENSITIVITY, 65535), (0x8831, 204_800), (0x8832, 0)]).as_deref(), Some("204800"));
        assert_eq!((iso(&[(SENSITIVITY, 200), (0x8832, 100)]).as_deref(), iso(&[(SENSITIVITY, 65535)]).as_deref()), (Some("200"), Some("65535")));
        assert_eq!((iso(&[(0x8833, 400)]).as_deref(), iso(&[(SENSITIVITY, 0)])), (Some("400"), None));
    }

    /// A small file may say that the same long text stands in it thousands of times.
    #[test]
    fn notes_do_not_take_all_the_memory() {
        let count = 1500u16;
        let long = 1u32 << 20;
        let mut data = [&b"II*\0"[..], &8u32.to_le_bytes(), &count.to_le_bytes()].concat();
        for number in 0..count {
            data.extend([&number.to_le_bytes()[..], &2u16.to_le_bytes(), &long.to_le_bytes(), &0u32.to_le_bytes()].concat());
        }
        data.resize(long as usize, b'a');
        let exif = Exif::read(&data).unwrap();
        assert_eq!(exif.notes.len(), LONGEST >> 20);

        // Each of a million numbers would take up more room than a letter.
        let numbers = |count: u32| Exif::read(&write(true, [vec![(DESCRIPTION, 6, count, vec![0xFF; count as usize])], vec![], vec![]])).unwrap().all();
        assert_eq!((numbers(3), numbers(1_000_000)), (vec![("ImageDescription", "-1, -1, -1".to_string())], vec![]));

        // Nor does every note say what another one with the same number says.
        let title = |text: &str| ascii(DESCRIPTION, text);
        let exif = Exif::read(&write(true, [vec![title(&"a".repeat(1000)), title("b"), title("c")], vec![], vec![]])).unwrap();
        assert_eq!(exif.all().iter().map(|(_, text)| text.len()).collect::<Vec<_>>(), [1000, 1, 1]);
        // A camera that has written its lists one by one has written each of them once.
        let mut exif = Exif::default();
        for text in ["a", "b"] {
            exif.add(List::Picture, &write(true, [vec![title(text)], vec![], vec![]]));
            exif.add(List::Photo, &write(false, [vec![title(text)], vec![], vec![]]));
        }
        assert_eq!((exif.notes.len(), exif.text(List::Picture, DESCRIPTION).as_deref()), (2, Some("a")));
    }

    /// However many notes lead to it.
    #[test]
    fn each_list_is_read_once() {
        let read = |count: usize| {
            let place = (8 + 2 + (count + 1) * 12 + 4) as u32;
            let leads = vec![(0x8769, 4, 1, place.to_le_bytes().to_vec()); count];
            Exif::read(&write(true, [leads, vec![(SENSITIVITY, 3, 1, vec![100, 0]); 50], vec![]])).unwrap().notes.len()
        };
        assert_eq!((read(0), read(1), read(1000)), (50, 50, 50));
    }

    #[test]
    fn long_texts_leave_room_for_the_rest() {
        // One that is not there, because only the beginning of a large file is read, and one that takes all the room.
        for (place, is_there) in [(u32::MAX, false), (0, true)] {
            let long = (0x02BC, 7, LONGEST as u32, place.to_le_bytes().to_vec());
            let mut data = write(true, [vec![long], vec![(SENSITIVITY, 3, 1, vec![100, 0]), ascii(LENS, "FE 85mm")], vec![]]);
            data.resize(LONGEST, 0);
            let exif = Exif::read(&data).unwrap();
            assert_eq!((exif.get(List::Picture, 0x02BC).is_some(), exif.sensitivity().as_deref(), exif.lens().is_none()), (is_there, Some("100"), is_there));
        }
    }

    #[test]
    fn makers_are_not_named_twice() {
        let name = |maker: &str, model: &str| whole_name(Some(maker.to_string()).filter(|m| !m.is_empty()), model.to_string()).unwrap();
        assert_eq!(name("Canon", "Canon EOS R5"), "Canon EOS R5");
        assert_eq!(name("NIKON CORPORATION", "NIKON Z 6"), "NIKON Z 6");
        assert_eq!((name("samsung", "SM-S928N"), name("", "X100V")), ("samsung SM-S928N".into(), "X100V".into()));
    }

    #[test]
    fn odd_notes_do_no_harm() {
        // Whatever is wrong with one byte of it.
        for is_small in [true, false] {
            let whole = photo(is_small);
            for at in 0..whole.len() {
                assert!(Exif::read(&whole[..at]).is_none_or(|exif| exif.notes.len() < 40));
                for wrong in [0, 0x7F, 0xFF] {
                    let mut data = whole.clone();
                    data[at] = wrong;
                    if let Some(exif) = Exif::read(&data) {
                        let _ = (exif.about_photo(), exif.about_picture(), exif.all());
                    }
                }
            }
        }
        // A list that leads to itself, and nothing at all.
        let round = write(true, [vec![(0x8769, 4, 1, 8u32.to_le_bytes().to_vec()), (0x8825, 4, 1, 8u32.to_le_bytes().to_vec())], vec![], vec![]]);
        assert!(Exif::read(&round).unwrap().notes.len() < 10);
        assert!([&b""[..], b"II", b"II*\0", b"PNG.....", b"II*\0\xFF\xFF\xFF\xFF"].iter().all(|data| Exif::read(data).is_none_or(|exif| exif.notes.is_empty())));
        // A clock that nobody has set, a phone that does not know where it is, and a speed of nothing.
        let ratio = |parts: &[u32]| parts.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<u8>>();
        let empty = write(
            true,
            [vec![], vec![ascii(TAKEN, "0000:00:00 00:00:00"), (EXPOSURE, 5, 1, ratio(&[0, 0]))], vec![(2, 5, 3, ratio(&[0, 1, 0, 1, 0, 1])), (4, 5, 3, ratio(&[0, 1, 0, 1, 0, 1]))]],
        );
        assert_eq!(Exif::read(&empty).unwrap().about_photo(), []);
    }
}
