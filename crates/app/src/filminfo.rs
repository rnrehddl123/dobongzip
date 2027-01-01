//! What film files say about themselves: how their pictures and their sound are packed, how large and how fast they are, and
//! in which languages somebody speaks. The usual kinds are read here. About all others, ffmpeg or Windows know something.

use dz_engine::lang::tr;

use crate::containers::{boxes, bytes, chunks, elements};
use crate::ffmpeg;
use crate::imageinfo::{color_space, large, small};
use crate::novel;
use crate::stream::{Source, PATIENT};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Video,
    Sound,
    Subtitles,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub kind: Kind,
    /// "H.264"
    pub codec: String,
    /// "High@L4.1"
    pub profile: String,
    /// In pixels, as it is stored.
    pub size: Option<(u32, u32)>,
    /// As it is meant to be seen, if that is something else.
    pub shown: Option<(u32, u32)>,
    /// So many degrees to the right, until it stands upright.
    pub turn: u32,
    /// Pictures per second.
    pub rate: Option<f64>,
    /// For every color of a pixel, or for every sample.
    pub bits: Option<u32>,
    /// "4:2:0"
    pub chroma: &'static str,
    /// "BT.2020 PQ (HDR)"
    pub colors: Option<String>,
    /// "Dolby Vision 8.1"
    pub vision: String,
    pub channels: Option<u32>,
    /// Samples per second.
    pub samples: Option<u32>,
    /// Bits per second.
    pub bitrate: Option<u64>,
    /// As the file says it: "kor", "ko-KR". Empty if it does not.
    pub language: String,
    pub title: String,
    pub is_default: bool,
    pub is_forced: bool,
}

impl Track {
    /// Its pictures are stored on their side.
    pub fn lies(&self) -> bool {
        matches!(self.turn, 90 | 270)
    }

    /// How large its pictures are as they are seen: upright, and with square pixels.
    pub fn upright(&self) -> Option<(u32, u32)> {
        self.shown.or(self.size).map(|(w, h)| if self.lies() { (h, w) } else { (w, h) })
    }
}

/// Somebody has marked that something begins there.
#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    /// In seconds.
    pub start: f64,
    /// Empty if nobody has given it a name.
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Movie {
    /// "Matroska"
    pub format: String,
    /// In seconds.
    pub duration: Option<f64>,
    /// When it was made, in the ticks of Windows.
    pub made: Option<u64>,
    pub tracks: Vec<Track>,
    pub chapters: usize,
    /// As far as it is known where they begin, one after the other. So far, only MP4 files are asked for that.
    pub chapter_list: Vec<Chapter>,
    /// What else is written there: "title", "artist", "encoder".
    pub tags: Vec<(String, String)>,
    /// When the file was written, as others show it. That is not said in the file itself.
    pub modified: String,
}

/// Nobody writes longer texts than this into a film.
const LONGEST: usize = 8 << 20;
/// Nor so many of them, and all of them together do not get much longer.
const MOST: usize = 300;
/// Long recordings (such as DobongCam's) may hold up to ten thousand chapter markers.
const MOST_CHAPTERS: usize = 10_000;
const ALL: usize = 4 * LONGEST;
/// Names of tracks and the like are short.
const LONGEST_NAME: usize = 1000;
/// A table that tells about every single sample of a very long film.
const LARGEST_TABLE: u64 = 32 << 20;

type Place = (u64, u64);

/// What stands between two places. Of something longer only the beginning.
fn block(source: &dyn Source, (from, to): Place, most: usize) -> Option<Vec<u8>> {
    let mut data = vec![0; to.saturating_sub(from).min(most as u64) as usize];
    (source.read_at(&mut data, from, &PATIENT).ok()? == data.len()).then_some(data)
}

/// Texts may end with a zero, or with several of them.
fn words(data: &[u8]) -> String {
    let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).trim().to_string()
}

fn text(source: &dyn Source, place: Place) -> String {
    block(source, place, LONGEST).map(|data| words(&data)).unwrap_or_default()
}

fn name(source: &dyn Source, place: Place) -> String {
    block(source, place, LONGEST_NAME).map(|data| words(&data)).unwrap_or_default()
}

/// AVI files do not say how their texts are written, and old ones have the letters of their country.
fn old_text(source: &dyn Source, place: Place, most: usize) -> String {
    let data = block(source, place, most).unwrap_or_default();
    novel::note_of(data.split(|b| *b == 0).next().unwrap_or_default()).0.trim().to_string()
}

/// In films from Apple, languages may have numbers. Zero would be English, but it also stands where nobody has said anything.
const NUMBERED: [&str; 47] = [
    "", "fra", "deu", "ita", "nld", "swe", "spa", "dan", "por", "nor", "heb", "jpn", "ara", "fin", "ell", "isl", "mlt", "tur", "hrv", "zho", "urd", "hin", "tha", "kor", "lit",
    "pol", "hun", "est", "lav", "sme", "fao", "fas", "rus", "zho", "nld", "gle", "sqi", "ron", "ces", "slk", "slv", "yid", "srp", "mkd", "bul", "ukr", "bel",
];

/// Neither says anything about the language.
fn language(code: String) -> String {
    if matches!(code.as_str(), "und" | "mis" | "zxx") { String::new() } else { code }
}

fn some(number: usize) -> Option<u32> {
    u32::try_from(number).ok().filter(|n| *n > 0)
}

fn size(width: usize, height: usize) -> Option<(u32, u32)> {
    Some((some(width)?, some(height)?))
}

/// How wide it gets if every pixel is `across` wide and `down` high. `None` if that changes nothing.
pub fn stretched((width, height): (u32, u32), across: u64, down: u64) -> Option<(u32, u32)> {
    let wide = (width as u64).checked_mul(across)?.checked_add(down / 2)?.checked_div(down)?;
    let size = (u32::try_from(wide).ok()?, height);
    (across > 0 && wide.abs_diff(width as u64) > 1).then_some(size)
}

/// `bytes` that take so many of these `ticks`, in bits per second.
fn speed(bytes: u64, ticks: u64, scale: usize) -> Option<u64> {
    let bits = bytes as f64 * 8.0 * scale as f64 / ticks as f64;
    Some(bits.round() as u64).filter(|n| bits.is_finite() && *n > 0)
}

impl Movie {
    fn of_kind(format: &str) -> Movie {
        Movie { format: format.to_string(), ..Default::default() }
    }

    /// What stands behind `reach` is left alone, because it may take a while until it is there.
    pub fn read(source: &dyn Source, reach: u64) -> Option<Movie> {
        let start: [u8; 12] = bytes(source, 0)?;
        let is_packet = |at: u64| bytes(source, at) == Some([0x47]);
        Some(match &start {
            [0x1A, 0x45, 0xDF, 0xA3, ..] => return matroska(source, reach),
            [b'R', b'I', b'F', b'F', _, _, _, _, b'A', b'V', b'I', b' '] => return avi(source),
            [_, _, _, _, b'f', b't', b'y', b'p', ..] | [_, _, _, _, b'm', b'o', b'o', b'v', ..] => return mp4(source, reach),
            [_, _, _, _, b'm', b'd', b'a', b't', ..] | [_, _, _, _, b'w', b'i', b'd', b'e', ..] => return mp4(source, reach),
            [_, _, _, _, b'f', b'r', b'e', b'e', ..] | [_, _, _, _, b's', b'k', b'i', b'p', ..] => return mp4(source, reach),
            [0x30, 0x26, 0xB2, 0x75, ..] => return Some(asf(source)),
            [b'F', b'L', b'V', ..] => Movie::of_kind("Flash Video"),
            [b'O', b'g', b'g', b'S', ..] => Movie::of_kind("Ogg"),
            [b'.', b'R', b'M', b'F', ..] => Movie::of_kind("RealMedia"),
            [0, 0, 1, 0xBA, ..] => Movie::of_kind("MPEG-PS"),
            [0x47, ..] if is_packet(188) => Movie::of_kind("MPEG-TS"),
            // Every packet has a time in front of it.
            [_, _, _, _, 0x47, ..] if is_packet(196) => Movie::of_kind("M2TS"),
            _ => return None,
        })
    }

    /// Whether somebody else may know more about its tracks.
    pub fn is_poor(&self) -> bool {
        self.tracks.is_empty() || self.duration.is_none() || self.of(Kind::Video).any(|track| track.rate.is_none() || track.size.is_none())
    }

    /// Takes over what somebody else knows, and the file itself does not say.
    pub fn complete(&mut self, other: Movie) {
        self.duration = self.duration.or(other.duration);
        if self.tracks.is_empty() {
            self.tracks = other.tracks;
            return;
        }
        let pictures = other.tracks.iter().find(|track| track.kind == Kind::Video);
        if let (Some(own), Some(other)) = (self.tracks.iter_mut().find(|track| track.kind == Kind::Video), pictures) {
            own.rate = own.rate.or(other.rate);
            own.size = own.size.or(other.size);
        }
    }

    pub fn of(&self, kind: Kind) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(move |track| track.kind == kind)
    }

    fn tag(&mut self, name: &str, value: String) {
        let has_room = || self.tags.len() < MOST && self.tags.iter().map(|(_, value)| value.len()).sum::<usize>() + value.len() <= ALL;
        let is_new = || !self.tags.iter().any(|(own, other)| own == name && *other == value);
        if !value.is_empty() && has_room() && is_new() {
            self.tags.push((name.to_string(), value));
        }
    }

    fn add(&mut self, track: Track) {
        if self.tracks.len() < MOST {
            self.tracks.push(track);
        }
    }
}

// ---- how something is packed ----

/// Four letters stand for it. Not everybody agrees whether they are large or small ones.
fn by_letters(kind: Kind, letters: [u8; 4]) -> String {
    let name = match &letters.map(|b| b.to_ascii_uppercase()) {
        b"MP4S" if kind == Kind::Subtitles => "VobSub",
        b"RAW " | b"NONE" | [0, 0, 0, 0] if kind == Kind::Video => "RGB",
        b"AVC1" | b"AVC2" | b"AVC3" | b"AVC4" | b"H264" | b"X264" | b"DAVC" => "H.264",
        b"HVC1" | b"HEV1" | b"HEVC" | b"HEVS" | b"H265" | b"X265" | b"DVH1" | b"DVHE" => "HEVC",
        b"AV01" | b"DAV1" => "AV1",
        b"VP09" | b"VP90" => "VP9",
        b"VP08" | b"VP80" => "VP8",
        b"XVID" => "Xvid",
        b"DIVX" | b"DX50" => "DivX",
        b"DIV3" | b"DIV4" | b"DIV5" | b"DIV6" | b"MP43" => "DivX 3",
        b"MP4V" | b"FMP4" | b"M4S2" | b"MP4S" => "MPEG-4",
        b"MP42" | b"MP41" | b"MPG4" => "MS MPEG-4",
        b"MPG1" | b"MPEG" | b"M1V " => "MPEG-1",
        b"MPG2" | b"MP2V" | b"M2V1" => "MPEG-2",
        b"WMV1" => "WMV 7",
        b"WMV2" => "WMV 8",
        b"WMV3" => "WMV 9",
        b"WVC1" | b"WMVA" | b"VC-1" => "VC-1",
        b"MJPG" | b"JPEG" | b"MJPA" | b"MJPB" => "Motion JPEG",
        b"APCO" => "ProRes 422 Proxy",
        b"APCS" => "ProRes 422 LT",
        b"APCN" => "ProRes 422",
        b"APCH" => "ProRes 422 HQ",
        b"AP4H" | b"AP4X" => "ProRes 4444",
        b"AVDN" | b"AVDH" => "DNxHD",
        b"S263" | b"H263" => "H.263",
        b"CVID" => "Cinepak",
        b"IV31" | b"IV32" => "Indeo 3",
        b"IV41" => "Indeo 4",
        b"IV50" => "Indeo 5",
        b"SVQ1" | b"SVQ3" => "Sorenson Video",
        b"THEO" => "Theora",
        b"DVSD" | b"DVC " | b"DVCP" | b"DV25" | b"DV50" | b"DVHD" => "DV",
        b"HFYU" | b"FFVH" => "Huffyuv",
        b"MP4A" => "AAC",
        b"AC-3" | b"SAC3" => "AC-3",
        b"EC-3" => "E-AC-3",
        b"DTSC" | b"DTSE" | b"DTS " => "DTS",
        b"DTSH" | b"DTSL" => "DTS-HD",
        b"MLPA" => "TrueHD",
        b"OPUS" => "Opus",
        b".MP3" => "MP3",
        b"SAMR" => "AMR",
        b"SAWB" => "AMR-WB",
        b"LPCM" | b"IPCM" | b"FPCM" | b"TWOS" | b"SOWT" | b"IN24" | b"IN32" | b"FL32" | b"FL64" | b"RAW " | b"NONE" => "PCM",
        b"ULAW" | b"ALAW" => "G.711",
        b"IMA4" => "ADPCM",
        b"TX3G" | b"TEXT" => "Timed Text",
        b"WVTT" => "WebVTT",
        b"STPP" => "TTML",
        b"C608" | b"C708" => "CC",
        // These are called what they say.
        other => return if other.iter().all(|b| (32..127).contains(b)) { String::from_utf8_lossy(other).trim().to_string() } else { String::new() },
    };
    name.to_string()
}

/// Windows has a number for every kind of sound.
fn by_number(number: usize) -> String {
    let name = match number {
        1 | 3 | 0xFFFE => "PCM",
        2 | 0x11 => "ADPCM",
        6 | 7 => "G.711",
        0x50 => "MP2",
        0x55 => "MP3",
        0xFF | 0x1600..=0x1602 | 0x1610 | 0x706D | 0xA106 => "AAC",
        0x160 | 0x161 => "WMA",
        0x162 => "WMA Pro",
        0x163 => "WMA Lossless",
        0x0A => "WMA Voice",
        0x92 | 0x2000 => "AC-3",
        8 | 0x2001 => "DTS",
        0x674F..=0x6771 => "Vorbis",
        0x704F => "Opus",
        0xF1AC => "FLAC",
        0x6C61 => "ALAC",
        0x7361 => "AMR",
        0x7362 => "AMR-WB",
        _ => "",
    };
    name.to_string()
}

/// Matroska has names, some of which say more than anybody wants to know.
fn by_id(id: &str) -> String {
    const NAMES: [(&str, &str); 35] = [
        ("V_MPEG4/ISO/AVC", "H.264"),
        ("V_MPEGH/ISO/HEVC", "HEVC"),
        ("V_MPEG4/MS/V3", "DivX 3"),
        ("V_MPEG4", "MPEG-4"),
        ("V_MPEG1", "MPEG-1"),
        ("V_MPEG2", "MPEG-2"),
        ("V_THEORA", "Theora"),
        ("V_PRORES", "ProRes"),
        ("V_MJPEG", "Motion JPEG"),
        ("V_REAL", "RealVideo"),
        ("A_AAC", "AAC"),
        ("A_AC3", "AC-3"),
        ("A_EAC3", "E-AC-3"),
        ("A_DTS/LOSSLESS", "DTS-HD"),
        ("A_DTS", "DTS"),
        ("A_TRUEHD", "TrueHD"),
        ("A_OPUS", "Opus"),
        ("A_VORBIS", "Vorbis"),
        ("A_MPEG/L3", "MP3"),
        ("A_MPEG/L2", "MP2"),
        ("A_PCM", "PCM"),
        ("A_WAVPACK4", "WavPack"),
        ("A_TTA1", "TTA"),
        ("A_REAL", "RealAudio"),
        ("S_TEXT/UTF8", "SRT"),
        ("S_TEXT/ASCII", "SRT"),
        ("S_TEXT/ASS", "ASS"),
        ("S_ASS", "ASS"),
        ("S_TEXT/SSA", "SSA"),
        ("S_SSA", "SSA"),
        ("S_TEXT/WEBVTT", "WebVTT"),
        ("D_WEBVTT", "WebVTT"),
        ("S_HDMV/PGS", "PGS"),
        ("S_VOBSUB", "VobSub"),
        ("S_DVBSUB", "DVB"),
    ];
    // What its colors are like stands somewhere else.
    if id.starts_with("V_UNCOMPRESSED") {
        return tr("무압축", "Uncompressed").to_string();
    }
    // "A_FLAC" and "V_VP9" are already called that way.
    let own = id.split_once('_').map_or(id, |(_, name)| name).split('/').next().unwrap_or(id);
    NAMES.iter().find(|(start, _)| id.starts_with(start)).map_or(own, |(_, name)| name).to_string()
}

/// ffmpeg has short names, most of which are the usual ones without anything between their letters.
fn by_tool(name: &str) -> String {
    const NAMES: [(&str, &str); 36] = [
        ("h264", "H.264"),
        ("hevc", "HEVC"),
        ("mpeg4", "MPEG-4"),
        ("msmpeg4v3", "DivX 3"),
        ("msmpeg4", "MS MPEG-4"),
        ("mpeg1video", "MPEG-1"),
        ("mpeg2video", "MPEG-2"),
        ("wmv1", "WMV 7"),
        ("wmv2", "WMV 8"),
        ("wmv3", "WMV 9"),
        ("vc1", "VC-1"),
        ("flv1", "Sorenson H.263"),
        ("h263", "H.263"),
        ("theora", "Theora"),
        ("mjpeg", "Motion JPEG"),
        ("prores", "ProRes"),
        ("dnxhd", "DNxHD"),
        ("rv", "RealVideo"),
        ("cook", "RealAudio"),
        ("ac3", "AC-3"),
        ("eac3", "E-AC-3"),
        ("truehd", "TrueHD"),
        ("opus", "Opus"),
        ("vorbis", "Vorbis"),
        ("wmav", "WMA"),
        ("wmapro", "WMA Pro"),
        ("wmalossless", "WMA Lossless"),
        ("amr_nb", "AMR"),
        ("amr_wb", "AMR-WB"),
        ("pcm_", "PCM"),
        ("adpcm_", "ADPCM"),
        ("subrip", "SRT"),
        ("hdmv_pgs", "PGS"),
        ("dvd_subtitle", "VobSub"),
        ("mov_text", "Timed Text"),
        ("dvb_", "DVB"),
    ];
    NAMES.iter().find(|(start, _)| name.starts_with(start)).map_or_else(|| if name == "webvtt" { "WebVTT".to_string() } else { name.to_uppercase() }, |(_, name)| name.to_string())
}

/// Only what keeps every sample as it was says how many bits they had.
fn has_bits(codec: &str) -> bool {
    ["PCM", "FLAC", "ALAC", "TrueHD", "DTS-HD", "WavPack", "TTA", "WMA Lossless"].contains(&codec)
}

const CHROMA: [&str; 4] = ["4:0:0", "4:2:0", "4:2:2", "4:4:4"];

/// "High@L4.1"
fn leveled(name: &str, tenths: u32) -> String {
    let level = if tenths.is_multiple_of(10) { (tenths / 10).to_string() } else { format!("{}.{}", tenths / 10, tenths % 10) };
    match (name, tenths) {
        (_, 0) => name.to_string(),
        ("", _) => format!("L{level}"),
        _ => format!("{name}@L{level}"),
    }
}

/// Whoever saves room does not care where a byte ends.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, count: usize) -> Option<u32> {
        let mut number = 0;
        for _ in 0..count {
            let byte = *self.data.get(self.at / 8)?;
            number = number << 1 | (byte >> (7 - self.at % 8) & 1) as u32;
            self.at += 1;
        }
        Some(number)
    }

    /// Small numbers take few bits here: so many zeros come first as there are bits after the next one.
    fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.take(1)? == 0 {
            zeros += 1;
            if zeros > 30 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.take(zeros)?)
    }
}

/// What has to be known before the first picture of H.264, as MP4 and Matroska files keep it.
fn avc(track: &mut Track, data: &[u8]) -> Option<()> {
    let [_, profile, flags, level, _, _] = *data.first_chunk()?;
    let name = match profile {
        66 if flags & 0x40 != 0 => "Constrained Baseline",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4",
        _ => "",
    };
    track.profile = leveled(name, level as u32);
    (track.bits, track.chroma) = (Some(8), CHROMA[1]);
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128) {
        // The first set of parameters repeats what stands above, and says the rest. What is read here comes too early for the
        // signs that are put between many zeros.
        let mut bits = Bits { data: data.get(12..8 + large(data, 6, 2)?)?, at: 0 };
        bits.golomb()?;
        let chroma = bits.golomb()?;
        if chroma == 3 {
            bits.take(1)?;
        }
        track.chroma = CHROMA.get(chroma as usize)?;
        track.bits = Some(8 + bits.golomb()?.min(8));
    }
    Some(())
}

/// The same for H.265.
fn hevc(track: &mut Track, data: &[u8]) -> Option<()> {
    let (general, level) = (*data.get(1)?, *data.get(12)? as u32 / 3);
    let depth = (*data.get(17)? & 7) as u32 + 8;
    (track.chroma, track.bits) = (CHROMA[(*data.get(16)? & 3) as usize], Some(depth));
    let name = match general & 31 {
        1 => "Main".to_string(),
        2 => "Main 10".to_string(),
        4 if track.chroma == CHROMA[1] => format!("Main {depth}"),
        4 => format!("Main {} {depth}", track.chroma),
        _ => String::new(),
    };
    let is_high = general & 0x20 != 0;
    track.profile = leveled(&name, level) + if is_high { "@High" } else { "" };
    Some(())
}

fn av1(track: &mut Track, data: &[u8]) -> Option<()> {
    let [_, first, second] = *data.first_chunk()?;
    let name = ["Main", "High", "Professional"].get((first >> 5) as usize).copied().unwrap_or_default();
    let level = (first & 31) as u32;
    // The last number stands for no limits at all.
    track.profile = leveled(name, if level == 31 { 0 } else { (2 + level / 4) * 10 + level % 4 });
    track.bits = Some(match second >> 5 & 3 {
        0 | 1 => 8,
        2 => 10,
        _ => 12,
    });
    track.chroma = match second >> 2 & 7 {
        4.. => CHROMA[0],
        3 => CHROMA[1],
        2 => CHROMA[2],
        _ => CHROMA[3],
    };
    Some(())
}

fn vp9(track: &mut Track, profile: u8, level: u8, bits: u8, chroma: u8) {
    track.profile = leveled(&format!("Profile {profile}"), level as u32);
    track.bits = Some(bits as u32).filter(|n| *n > 0);
    track.chroma = CHROMA[match chroma {
        0 | 1 => 1,
        2 => 2,
        _ => 3,
    }];
}

const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

fn aac(track: &mut Track, data: &[u8]) -> Option<()> {
    let mut bits = Bits { data, at: 0 };
    let rate = |bits: &mut Bits| match bits.take(4)? {
        15 => bits.take(24),
        n => RATES.get(n as usize).copied(),
    };
    let kind = match bits.take(5)? {
        31 => 32 + bits.take(6)?,
        n => n,
    };
    let (mut samples, channels) = (rate(&mut bits)?, bits.take(4)?);
    // The upper half of the tones is described in a way of its own, and comes on top.
    if matches!(kind, 5 | 29) {
        samples = rate(&mut bits)?;
    }
    let (name, profile) = match kind {
        1 => ("AAC", "Main"),
        2 => ("AAC", "LC"),
        4 => ("AAC", "LTP"),
        5 => ("HE-AAC", ""),
        23 => ("AAC", "LD"),
        29 => ("HE-AAC v2", ""),
        39 => ("AAC", "ELD"),
        42 => ("xHE-AAC", ""),
        _ => ("AAC", ""),
    };
    (track.codec, track.profile, track.samples) = (name.to_string(), profile.to_string(), Some(samples));
    track.channels = match channels {
        // Two channels are made out of one.
        1 if kind == 29 => Some(2),
        1..=6 => Some(channels),
        7 | 12 | 14 => Some(8),
        11 => Some(7),
        _ => track.channels,
    };
    Some(())
}

/// Both kinds of Dolby Digital begin in the same way.
fn dolby_digital(track: &mut Track, data: &[u8], is_plus: bool) -> Option<()> {
    const KILOBITS: [u64; 19] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
    let mut bits = Bits { data, at: 0 };
    if is_plus {
        track.bitrate = Some(bits.take(13)? as u64 * 1000).filter(|n| *n > 0);
        bits.take(3)?;
    }
    track.samples = [48000, 44100, 32000].get(bits.take(2)? as usize).copied().or(track.samples);
    bits.take(if is_plus { 10 } else { 8 })?;
    let mut channels = [2, 1, 2, 3, 3, 4, 4, 5][bits.take(3)? as usize] + bits.take(1)?;
    if is_plus {
        bits.take(3)?;
        if bits.take(4)? > 0 {
            // More of them come in a stream of their own. Some of these places are pairs.
            let places = bits.take(9)?;
            channels += (0..9).filter(|n| places >> n & 1 == 1).map(|n| if [0, 1, 4, 5, 6].contains(&n) { 2 } else { 1 }).sum::<u32>();
        }
    } else {
        track.bitrate = KILOBITS.get(bits.take(5)? as usize).map(|n| n * 1000);
    }
    track.channels = Some(channels);
    Some(())
}

// ---- MP4 and MOV ----

/// Contents of the first box at the end of this path.
fn inner(source: &dyn Source, (mut from, mut to): Place, path: &[&[u8; 4]]) -> Option<Place> {
    for name in path {
        let mut found = None;
        boxes(source, from, to, |kind, a, b| {
            if kind == **name {
                found = Some((a, b));
            }
            found.is_none()
        });
        (from, to) = found?;
    }
    Some((from, to))
}

/// If nobody knew it, all bits are set.
fn length(data: &[u8], at: usize, count: usize) -> Option<usize> {
    large(data, at, count).filter(|n| *n > 0 && *n != usize::MAX >> (usize::BITS as usize - count * 8))
}

/// Times in these files begin with the year 1904, and those of Windows with 1601.
const YEAR_1904: u64 = 9_561_628_800;

fn mp4(source: &dyn Source, reach: u64) -> Option<Movie> {
    // The oldest ones do not say what they are.
    let mut movie = Movie::of_kind("QuickTime");
    boxes(source, 0, source.size()?, |kind, from, to| {
        match &kind {
            b"ftyp" => {
                let brand = bytes::<4>(source, from).unwrap_or_default();
                let format = if &brand == b"qt  " { "QuickTime" } else if brand.starts_with(b"3g") { "3GP" } else { "MP4" };
                movie.format = format.to_string();
            }
            b"moov" => in_moov(source, (from, to), reach, &mut movie),
            _ => {}
        }
        &kind != b"moov" && to < reach
    });
    Some(movie)
}

struct Trak {
    number: usize,
    scale: usize,
    samples: u64,
    /// Another track that only has the names of the chapters.
    chapters: Option<usize>,
    place: Place,
    track: Track,
}

fn in_moov(source: &dyn Source, moov: Place, reach: u64, movie: &mut Movie) {
    let (mut tracks, mut steps, mut clock) = (Vec::new(), Vec::new(), 0);
    boxes(source, moov.0, moov.1, |kind, from, to| {
        match &kind {
            b"mvhd" => {
                let data = block(source, (from, to), 32).unwrap_or_default();
                let (made, scale, ticks) = match data.first() {
                    Some(1) => (large(&data, 4, 8), large(&data, 20, 4), length(&data, 24, 8)),
                    _ => (large(&data, 4, 4), large(&data, 12, 4), length(&data, 16, 4)),
                };
                clock = scale.unwrap_or(0);
                if let (Some(scale @ 1..), Some(ticks)) = (scale, ticks) {
                    movie.duration = Some(ticks as f64 / scale as f64);
                }
                movie.made = made.filter(|n| *n > 0).and_then(|n| (n as u64).checked_add(YEAR_1904)?.checked_mul(10_000_000));
            }
            b"trak" if tracks.len() < MOST => tracks.extend(trak(source, (from, to))),
            // The film comes in pieces, and usually every picture is there for the same time.
            b"mvex" => boxes(source, from, to, |kind, from, to| {
                if let (b"trex", Some(data)) = (&kind, block(source, (from, to), 24)) {
                    steps.extend(large(&data, 4, 4).zip(length(&data, 12, 4)));
                }
                true
            }),
            b"udta" => in_udta(source, (from, to), movie),
            b"meta" => in_meta(source, (from, to), movie),
            _ => {}
        }
        true
    });
    let chapters: Vec<usize> = tracks.iter().filter_map(|trak: &Trak| trak.chapters).collect();
    for Trak { number, scale, samples, place, mut track, .. } in tracks {
        if chapters.contains(&number) {
            movie.chapters = movie.chapters.max(samples as usize);
            // Both lists say the same, but the other one may have been full.
            if movie.chapter_list.is_empty() || movie.chapter_list.len() == FULL && samples > FULL as u64 {
                let found = in_chapter_track(source, place, (scale, clock), reach).unwrap_or_default();
                if found.len() > movie.chapter_list.len() {
                    movie.chapter_list = found;
                }
            }
            continue;
        }
        if track.kind == Kind::Video && track.rate.is_none() {
            track.rate = steps.iter().find(|(own, _)| *own == number).map(|(_, step)| scale as f64 / *step as f64);
        }
        movie.tracks.push(track);
    }
    movie.chapters = movie.chapters.max(movie.chapter_list.len());
}

/// So many chapters have room in the list of their own, because most programs read their number from a single byte.
const FULL: usize = 255;

fn in_order(mut chapters: Vec<Chapter>) -> Vec<Chapter> {
    chapters.retain(|chapter| chapter.start.is_finite() && chapter.start >= 0.0);
    chapters.sort_by(|a, b| a.start.total_cmp(&b.start));
    chapters
}

/// It is shown in a single line.
fn title_of_chapter(data: &[u8]) -> String {
    words(data).replace(char::is_control, " ")
}

/// The list that Nero has invented: times in units of 100 ns, each with the length of its title and the title itself.
fn in_chpl(data: &[u8]) -> Vec<Chapter> {
    // Returns what is there, and whether that is exactly what there should be.
    let read = |at: usize, count: usize| {
        let (said, mut at) = (large(data, at, count).unwrap_or(0), at + count);
        let mut found = Vec::new();
        while found.len() < said.min(MOST) {
            let Some((ticks, length)) = large(data, at, 8).zip(large(data, at + 8, 1)) else { break };
            let Some(title) = data.get(at + 9..at + 9 + length) else { break };
            found.push(Chapter { start: ticks as f64 / 1e7, title: title_of_chapter(title) });
            at += 9 + length;
        }
        let is_exact = !found.is_empty() && found.len() == said && at == data.len();
        (found, is_exact)
    };
    if data.first() == Some(&1) {
        // One byte without a meaning, and a number with four. Others take that for four bytes and a number with one.
        return in_order(read(5, 4).0);
    }
    // Nobody has written down what older ones look like, and programs do not agree about the bytes in front of the number.
    let ways = [(4, 1), (4, 4), (5, 4)].map(|(at, count)| read(at, count));
    let exact = ways.iter().position(|(_, is_exact)| *is_exact).unwrap_or(0);
    in_order(ways.into_iter().nth(exact).unwrap_or_default().0)
}

/// How many seconds later than its own clock a track begins. Its own clock has `scale` ticks per second, and that of the film `clock`.
fn delay(source: &dyn Source, track: Place, (scale, clock): (usize, usize)) -> Option<f64> {
    let data = block(source, inner(source, track, &[b"edts", b"elst"])?, 1 << 12)?;
    let (entry, wide) = if data.first() == Some(&1) { (20, 8) } else { (12, 4) };
    let mut late = 0.0;
    for entry in data.get(8..)?.chunks_exact(entry) {
        let (length, begins) = (large(entry, 0, wide)?, large(entry, wide, wide)?);
        if begins != usize::MAX >> (usize::BITS as usize - wide * 8) {
            return Some(late - begins as f64 / scale as f64);
        }
        // Nothing is shown for so long.
        late += length as f64 / clock.max(1) as f64;
    }
    Some(late)
}

/// The names in a track of their own, each of which is there until the next one comes. Those that lie behind `reach` are left out.
fn in_chapter_track(source: &dyn Source, track: Place, clocks: (usize, usize), reach: u64) -> Option<Vec<Chapter>> {
    if clocks.0 == 0 {
        return None;
    }
    let table = inner(source, track, &[b"mdia", b"minf", b"stbl"])?;
    // Nobody needs more than the beginning of each list.
    let list = |name: &[u8; 4], front: usize, entry: usize| block(source, inner(source, table, &[name])?, front + entry * MOST_CHAPTERS);
    let numbers = |data: &[u8], width: usize| data.get(8..).unwrap_or_default().chunks_exact(width).filter_map(|n| large(n, 0, width)).collect::<Vec<_>>();

    let lengths = list(b"stts", 8, 8)?;
    let runs = lengths.get(8..)?.as_chunks::<8>().0.iter().flat_map(|run| std::iter::repeat_n(large(run, 4, 4).unwrap_or(0), large(run, 0, 4).unwrap_or(0).min(MOST_CHAPTERS)));
    let late = delay(source, track, clocks).unwrap_or(0.0);
    let starts = runs.scan(0u64, |ticks, each| Some(std::mem::replace(ticks, *ticks + each as u64) as f64 / clocks.0 as f64 + late));

    let sizes = list(b"stsz", 12, 4)?;
    let count = large(&sizes, 8, 4)?.min(MOST_CHAPTERS);
    let size = |at: usize| large(&sizes, 4, 4).filter(|each| *each > 0).or_else(|| large(&sizes, 12 + at * 4, 4));

    let chunks = list(b"stco", 8, 4).map(|data| numbers(&data, 4)).or_else(|| list(b"co64", 8, 8).map(|data| numbers(&data, 8)))?;
    let groups = list(b"stsc", 8, 12)?;
    let groups: Vec<(usize, usize)> = groups.get(8..)?.as_chunks::<12>().0.iter().filter_map(|group| large(group, 0, 4).zip(large(group, 4, 4))).collect();

    let mut places = Vec::new();
    for (number, chunk) in chunks.into_iter().enumerate() {
        let inside = groups.iter().rev().find(|(first, _)| *first <= number + 1).map_or(0, |(_, inside)| *inside);
        let mut from = chunk as u64;
        for _ in 0..inside.min(count - places.len()) {
            let to = from.checked_add(size(places.len())? as u64)?;
            places.push((from, to));
            from = to;
        }
    }
    let name = |place: Place| {
        if place.1 > reach {
            return None;
        }
        let data = block(source, place, 2 + LONGEST_NAME)?;
        let text = data.get(2..)?;
        let text = &text[..large(&data, 0, 2)?.min(text.len())];
        Some(match text {
            [0xFE, 0xFF, wide @ ..] => String::from_utf16_lossy(&wide.as_chunks::<2>().0.iter().map(|pair| u16::from_be_bytes(*pair)).collect::<Vec<_>>()).trim().replace(char::is_control, " "),
            _ => title_of_chapter(text),
        })
    };
    // Without a name, it only fills the time until the first chapter, or after the last one.
    let found = starts.zip(places).filter_map(|(start, place)| Some(Chapter { start: start.max(0.0), title: name(place).filter(|title| !title.is_empty())? }));
    Some(in_order(found.collect()))
}

/// What the part of a program is called that plays a track, unless that only says what kind of track it is. Some write the name of the track
/// itself there.
fn handler(data: &[u8]) -> String {
    let said = data.get(24..).unwrap_or_default();
    // Apple writes the length in front of it, and everybody else a zero behind it.
    let name = match said.split_first() {
        Some((length, rest)) if *length < 32 && *length as usize <= rest.len() || *length as usize == rest.len() && rest.last() != Some(&0) => &rest[..*length as usize],
        _ => said,
    };
    let name = words(name).trim_matches(char::is_control).to_string();
    let lower = name.to_ascii_lowercase();
    // "SoundHandler", "GPAC ISO Video Handler", "Core Media Audio" and many others.
    let is_nobody = ["handler", "handle"].iter().any(|end| lower.ends_with(end)) || ["core media ", "iso media file"].iter().any(|start| lower.starts_with(start));
    if is_nobody { String::new() } else { name }
}

fn trak(source: &dyn Source, place: Place) -> Option<Trak> {
    let part = |path: &[&[u8; 4]], most: usize| block(source, inner(source, place, path)?, most);
    let player = part(&[b"mdia", b"hdlr"], 24 + LONGEST_NAME)?;
    let kind = match player.get(8..12)? {
        b"vide" => Kind::Video,
        b"soun" => Kind::Sound,
        b"sbtl" | b"subt" | b"text" | b"clcp" => Kind::Subtitles,
        _ => return None,
    };
    let (head, times) = (part(&[b"tkhd"], 92)?, part(&[b"mdia", b"mdhd"], 36).unwrap_or_default());
    // With longer times, everything else stands further behind.
    let (number, matrix) = if head.first() == Some(&1) { (20, 52) } else { (12, 40) };
    let sign = |at: usize| large(&head, matrix + at, 4).map_or(0, |n| (n as u32 as i32).signum());
    let (scale, code) = if times.first() == Some(&1) { (20, 32) } else { (12, 20) };
    let code = large(&times, code, 2).unwrap_or(0);
    // Three small letters, unless it is a number.
    let letters = [10, 5, 0].map(|shift| (code >> shift & 31) as u8 + 0x60);
    let written = || if letters.iter().all(u8::is_ascii_lowercase) { String::from_utf8_lossy(&letters).into_owned() } else { String::new() };
    let mut trak = Trak {
        number: large(&head, number, 4)?,
        scale: large(&times, scale, 4).unwrap_or(0),
        samples: 0,
        chapters: part(&[b"tref", b"chap"], 4).and_then(|data| large(&data, 0, 4)),
        place,
        track: Track {
            kind,
            turn: match [0, 4, 12, 16].map(sign) {
                [0, 1, -1, 0] => 90,
                [-1, 0, 0, -1] => 180,
                [0, -1, 1, 0] => 270,
                _ => 0,
            },
            language: language(NUMBERED.get(code).map_or_else(written, |name| name.to_string())),
            title: part(&[b"udta", b"name"], LONGEST_NAME).map(|data| words(&data)).filter(|name| !name.is_empty()).unwrap_or_else(|| handler(&player)),
            is_default: large(&head, 3, 1).is_some_and(|flags| flags & 1 == 1),
            ..Default::default()
        },
    };
    let Some(table) = inner(source, place, &[b"mdia", b"minf", b"stbl"]) else { return Some(trak) };
    if let Some(place) = inner(source, table, &[b"stsd"]) {
        describe(source, place, &mut trak.track);
    }
    // Half of it would say something else.
    let long = |name: &[u8; 4]| inner(source, table, &[name]).filter(|(from, to)| to - from <= LARGEST_TABLE).and_then(|place| block(source, place, usize::MAX));
    // So many samples take so many ticks each.
    let runs = long(b"stts").unwrap_or_default();
    let (mut samples, mut ticks) = (0u64, 0u64);
    for run in runs.get(8..).unwrap_or_default().as_chunks::<8>().0 {
        let [count, each] = [0, 4].map(|at| large(run, at, 4).unwrap_or(0) as u64);
        (samples, ticks) = (samples.saturating_add(count), ticks.saturating_add(count.saturating_mul(each)));
    }
    trak.samples = samples;
    let track = &mut trak.track;
    if kind == Kind::Video && samples > 1 && ticks > 0 && trak.scale > 0 {
        track.rate = Some(samples as f64 * trak.scale as f64 / ticks as f64);
    }
    if track.codec == "PCM" {
        track.bitrate = plain_speed(track);
    } else if track.bitrate.is_none() && ticks > 0 {
        let sizes = long(b"stsz").unwrap_or_default();
        let bytes = match large(&sizes, 4, 4) {
            Some(0) => sizes.get(12..).unwrap_or_default().as_chunks::<4>().0.iter().map(|n| u32::from_be_bytes(*n) as u64).sum(),
            Some(each) => (each as u64).saturating_mul(large(&sizes, 8, 4).unwrap_or(0) as u64),
            None => 0,
        };
        track.bitrate = speed(bytes, ticks, trak.scale);
    }
    Some(trak)
}

/// Of sound that is not packed at all.
fn plain_speed(track: &Track) -> Option<u64> {
    (track.samples? as u64 * track.channels? as u64).checked_mul(track.bits? as u64)
}

/// How the track is packed. If there are several ways, the first one counts.
fn describe(source: &dyn Source, (from, to): Place, track: &mut Track) {
    let mut first = None;
    boxes(source, from + 8, to, |kind, from, to| {
        first = Some((kind, from, to));
        false
    });
    let Some((letters, from, to)) = first else { return };
    track.codec = by_letters(track.kind, letters);
    let data = block(source, (from, to), 78).unwrap_or_default();
    let number = |at: usize, count: usize| large(&data, at, count).unwrap_or(0);
    let inside = match track.kind {
        Kind::Video => {
            track.size = size(number(24, 2), number(26, 2));
            78
        }
        Kind::Sound => {
            (track.channels, track.samples) = (some(number(16, 2)), some(number(24, 2)));
            let mut bits = number(18, 2);
            // Programs from Apple have written more and more here.
            let inside = match number(8, 2) {
                1 => 44,
                2 => {
                    let rate = data.get(32..40).map_or(0.0, |rate| f64::from_be_bytes(rate.try_into().unwrap()));
                    (track.channels, track.samples, bits) = (some(number(40, 4)), some(rate as usize), number(48, 4));
                    64
                }
                _ => 28,
            };
            let bits = match &letters {
                // Here it says 16 whatever they have.
                b"in24" => Some(24),
                b"in32" | b"fl32" => Some(32),
                b"fl64" => Some(64),
                _ => some(bits),
            };
            track.bits = bits.filter(|_| has_bits(&track.codec));
            inside
        }
        Kind::Subtitles => return,
    };
    let mut tell = |kind: &[u8; 4], place: Place| {
        if let Some(data) = block(source, place, 1 << 16) {
            let _ = detail(track, kind, &data);
        }
    };
    boxes(source, from + inside, to, |kind, from, to| {
        if &kind == b"wave" {
            // Films from Apple have another box around it.
            boxes(source, from, to, |kind, from, to| {
                tell(&kind, (from, to));
                true
            });
        } else {
            tell(&kind, (from, to));
        }
        true
    });
}

fn detail(track: &mut Track, kind: &[u8; 4], data: &[u8]) -> Option<()> {
    match kind {
        b"avcC" => avc(track, data)?,
        b"hvcC" => hevc(track, data)?,
        b"av1C" => av1(track, data)?,
        b"vpcC" => {
            let [profile, level, depth, primaries, transfer] = *data.get(4..)?.first_chunk()?;
            vp9(track, profile, level, depth >> 4, depth >> 1 & 7);
            track.colors = color_space(primaries as usize, transfer as usize).or(track.colors.take());
        }
        b"esds" => in_esds(track, data.get(4..)?)?,
        b"dac3" => dolby_digital(track, data, false)?,
        b"dec3" => dolby_digital(track, data, true)?,
        b"colr" if data.starts_with(b"ncl") => track.colors = color_space(large(data, 4, 2)?, large(data, 6, 2)?),
        b"pasp" => track.shown = stretched(track.size?, large(data, 0, 4)? as u64, large(data, 4, 4)? as u64),
        b"btrt" => track.bitrate = some(large(data, 8, 4)?).map(u64::from),
        b"dvcC" | b"dvvC" => dolby_vision(track, data)?,
        _ => {}
    }
    Some(())
}

/// Another layer makes the colors of the picture better, and the last number says who can do without it.
fn dolby_vision(track: &mut Track, data: &[u8]) -> Option<()> {
    let (profile, other) = (data.get(2)? >> 1, data.get(4)? >> 4);
    track.vision = if matches!(profile, 8..=10) { format!("Dolby Vision {profile}.{other}") } else { format!("Dolby Vision {profile}") };
    Some(())
}

/// One piece of a description: its kind, what is in it, and what follows.
fn descriptor(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (kind, mut rest) = data.split_first()?;
    let mut length = 0;
    for _ in 0..4 {
        let (byte, after) = rest.split_first()?;
        (length, rest) = (length << 7 | (byte & 0x7F) as usize, after);
        if byte & 0x80 == 0 {
            break;
        }
    }
    let (inside, after) = rest.split_at(length.min(rest.len()));
    Some((*kind, inside, after))
}

fn in_esds(track: &mut Track, mut data: &[u8]) -> Option<()> {
    while let Some((kind, inside, after)) = descriptor(data) {
        data = match kind {
            // What is meant stands inside, behind things that may be there or not.
            3 => {
                let flags = *inside.get(2)?;
                let link = if flags & 0x80 != 0 { 5 } else { 3 };
                let clock = if flags & 0x40 != 0 { link + 1 + *inside.get(link)? as usize } else { link };
                inside.get(if flags & 0x20 != 0 { clock + 2 } else { clock }..)?
            }
            4 => {
                let name = match inside.first()? {
                    0x40 | 0x66..=0x68 => "AAC",
                    0x69 | 0x6B => "MP3",
                    0x20 => "MPEG-4",
                    0x21 => "H.264",
                    0x23 => "HEVC",
                    0x60..=0x65 => "MPEG-2",
                    0x6A => "MPEG-1",
                    0x6C => "Motion JPEG",
                    0xA3 => "VC-1",
                    0xA5 => "AC-3",
                    0xA6 => "E-AC-3",
                    0xA9 => "DTS",
                    0xDD => "Vorbis",
                    _ => track.codec.as_str(),
                };
                track.codec = name.to_string();
                track.bitrate = large(inside, 9, 4).and_then(some).map(u64::from);
                inside.get(13..)?
            }
            5 => {
                if track.codec == "AAC" {
                    aac(track, inside)?;
                }
                after
            }
            _ => after,
        };
    }
    Some(())
}

/// What people have written into it. Apple has two ways to do that, and phones have a third one.
fn in_udta(source: &dyn Source, (from, to): Place, movie: &mut Movie) {
    boxes(source, from, to, |kind, from, to| {
        match &kind {
            b"meta" => in_meta(source, (from, to), movie),
            b"chpl" if movie.chapter_list.is_empty() => {
                // No title is longer than 255 bytes.
                movie.chapter_list = block(source, (from, to), 9 + MOST * (9 + 255)).map(|data| in_chpl(&data)).unwrap_or_default();
            }
            // The length and the language come first.
            [0xA9, rest @ ..] => {
                let value = block(source, (from, to), LONGEST).unwrap_or_default();
                let end = 4 + large(&value, 0, 2).unwrap_or(0);
                movie.tag(called(rest).unwrap_or("comment"), words(value.get(4..end.min(value.len())).unwrap_or_default()));
            }
            _ => {}
        }
        true
    });
}

/// What the last three letters behind a sign for copyright stand for.
fn called(letters: &[u8]) -> Option<&'static str> {
    Some(match letters {
        b"nam" => "title",
        b"ART" => "artist",
        b"alb" => "album",
        b"day" => "date",
        b"cmt" => "comment",
        b"des" => "description",
        b"gen" => "genre",
        b"too" | b"swr" | b"enc" => "encoder",
        b"mak" => "make",
        b"mod" => "model",
        b"xyz" => "location",
        b"cpy" => "copyright",
        _ => return None,
    })
}

fn in_meta(source: &dyn Source, (from, to): Place, movie: &mut Movie) {
    // By the rules, there are four bytes in front, but Apple does without them.
    let from = if bytes::<8>(source, from).is_some_and(|start| start.ends_with(b"hdlr")) { from } else { from + 4 };
    let mut names = Vec::new();
    if let Some(keys) = inner(source, (from, to), &[b"keys"]).and_then(|place| block(source, place, 1 << 16)) {
        let mut rest = keys.get(8..).unwrap_or_default();
        while let Some(length @ 8..) = large(rest, 0, 4).filter(|length| *length <= rest.len()) {
            names.push(words(&rest[8..length]));
            rest = &rest[length..];
        }
    }
    let Some((from, to)) = inner(source, (from, to), &[b"ilst"]) else { return };
    boxes(source, from, to, |kind, from, to| {
        let Some((from, end)) = inner(source, (from, to), &[b"data"]) else { return true };
        // Everything else is a number or a picture.
        if bytes(source, from) != Some([0, 0, 0, 1]) {
            return true;
        }
        let name = match &kind {
            [0xA9, rest @ ..] => called(rest).map(str::to_string),
            b"desc" | b"ldes" => Some("description".to_string()),
            b"cprt" => Some("copyright".to_string()),
            _ => (u32::from_be_bytes(kind) as usize).checked_sub(1).and_then(|at| names.get(at)).map(|name| name.rsplit("quicktime.").next().unwrap_or(name).to_string()),
        };
        if let Some(name) = name {
            movie.tag(&name, text(source, (from + 8, end)));
        }
        true
    });
}

// ---- Matroska and WebM ----

const SEGMENT: u64 = 0x1853_8067;
const CONTENTS: u64 = 0x114D_9B74;
const INFO: u64 = 0x1549_A966;
const TRACKS: u64 = 0x1654_AE6B;
const CHAPTERS: u64 = 0x1043_A770;
const TAGS: u64 = 0x1254_C367;
const CLUSTER: u64 = 0x1F43_B675;

/// Times in these files begin with the year 2001, in billionths of a second.
const YEAR_2001: i64 = 126_227_808_000_000_000;

fn whole(source: &dyn Source, place: Place) -> Option<u64> {
    block(source, place, 8).map(|data| data.iter().fold(0, |n, b| n << 8 | *b as u64))
}

fn broken(source: &dyn Source, place: Place) -> Option<f64> {
    let data = block(source, place, 8)?;
    let number = data.as_slice().try_into().map(f64::from_be_bytes).or_else(|_| data.as_slice().try_into().map(|n| f32::from_be_bytes(n) as f64));
    number.ok().filter(|n| n.is_finite() && *n > 0.0)
}

/// "01:52:33.123000000"
fn clock(text: &str) -> Option<f64> {
    text.split(':').try_fold(0.0, |sum, part| Some(sum * 60.0 + part.trim().parse::<f64>().ok()?))
}

#[derive(Default)]
struct Reading {
    movie: Movie,
    /// The numbers of the tracks, in the same order.
    numbers: Vec<u64>,
    seen: Vec<u64>,
    /// Where else something is to be found, counted from the beginning of everything.
    places: Vec<(u64, u64)>,
    /// What the tags say about single tracks.
    about: Vec<(u64, String, String)>,
}

fn matroska(source: &dyn Source, reach: u64) -> Option<Movie> {
    let (mut segment, mut reading) = (None, Reading::default());
    reading.movie.format = "Matroska".to_string();
    elements(source, 0, source.size()?, |kind, from, to| {
        match kind {
            0x1A45_DFA3 => elements(source, from, to, |kind, from, to| {
                if kind == 0x4282 && text(source, (from, to)) == "webm" {
                    reading.movie.format = "WebM".to_string();
                }
                true
            }),
            SEGMENT => segment = Some((from, to)),
            _ => {}
        }
        segment.is_none()
    });
    let (begin, end) = segment?;
    elements(source, begin, end, |kind, from, to| {
        reading.part(source, kind, (from, to));
        // Here the film itself begins. The list at the beginning knows what comes after it.
        kind != CLUSTER && to < reach
    });
    let mut next = 0;
    while let Some((kind, place)) = reading.places.get(next).copied().filter(|_| next < 40) {
        next += 1;
        let at = begin.saturating_add(place);
        if at < end.min(reach) && (kind == CONTENTS || !reading.seen.contains(&kind)) {
            elements(source, at, end, |own, from, to| {
                if own == kind {
                    reading.part(source, own, (from, to));
                }
                false
            });
        }
    }
    Some(reading.finish())
}

impl Reading {
    fn part(&mut self, source: &dyn Source, kind: u64, (from, to): Place) {
        self.seen.push(kind);
        match kind {
            CONTENTS => elements(source, from, to, |_, from, to| {
                let (mut what, mut at) = (None, None);
                elements(source, from, to, |kind, from, to| {
                    match kind {
                        0x53AB => what = whole(source, (from, to)),
                        0x53AC => at = whole(source, (from, to)),
                        _ => {}
                    }
                    true
                });
                if let Some(place) = what.zip(at).filter(|place| [CONTENTS, INFO, TRACKS, CHAPTERS, TAGS].contains(&place.0) && !self.places.contains(place)) {
                    self.places.push(place);
                }
                self.places.len() < MOST
            }),
            INFO => self.info(source, (from, to)),
            TRACKS => elements(source, from, to, |kind, from, to| {
                if let (0xAE, Some((number, track))) = (kind, entry(source, (from, to)).filter(|_| self.numbers.len() < MOST)) {
                    self.numbers.push(number);
                    self.movie.add(track);
                }
                self.numbers.len() < MOST
            }),
            // Of several editions, one is as good as the other.
            CHAPTERS => elements(source, from, to, |_, from, to| {
                let mut count = 0;
                elements(source, from, to, |kind, _, _| {
                    count += (kind == 0xB6) as usize;
                    true
                });
                self.movie.chapters = self.movie.chapters.max(count);
                true
            }),
            TAGS => elements(source, from, to, |kind, from, to| {
                if kind == 0x7373 && self.about.len() < MOST * 10 {
                    self.tag(source, (from, to));
                }
                self.about.len() < MOST * 10
            }),
            _ => {}
        }
    }

    fn info(&mut self, source: &dyn Source, (from, to): Place) {
        let (mut scale, mut ticks, mut muxer) = (1_000_000, None, String::new());
        elements(source, from, to, |kind, from, to| {
            let place = (from, to);
            match kind {
                0x2A_D7B1 => scale = whole(source, place).unwrap_or(scale),
                0x4489 => ticks = broken(source, place),
                0x4461 => {
                    let made = whole(source, place).map(|n| n as i64 / 100 + YEAR_2001);
                    self.movie.made = made.and_then(|ticks| u64::try_from(ticks).ok());
                }
                0x7BA9 => self.movie.tag("title", text(source, place)),
                0x5741 => self.movie.tag("encoder", text(source, place)),
                0x4D80 => muxer = text(source, place),
                _ => {}
            }
            true
        });
        if !self.movie.tags.iter().any(|(name, _)| name == "encoder") {
            self.movie.tag("encoder", muxer);
        }
        self.movie.duration = ticks.map(|ticks| ticks * scale as f64 / 1e9);
    }

    fn tag(&mut self, source: &dyn Source, (from, to): Place) {
        let (mut track, mut is_other, mut texts, mut room) = (0, false, Vec::new(), ALL);
        elements(source, from, to, |kind, from, to| {
            match kind {
                0x63C0 => elements(source, from, to, |kind, from, to| {
                    let number = whole(source, (from, to)).unwrap_or(0);
                    match kind {
                        0x63C5 => track = number,
                        // A chapter, an edition, or something that was attached.
                        0x63C4 | 0x63C9 | 0x63C6 => is_other |= number > 0,
                        _ => {}
                    }
                    true
                }),
                0x67C8 => {
                    let (mut name, mut value) = (String::new(), String::new());
                    elements(source, from, to, |kind, from, to| {
                        match kind {
                            0x45A3 => name = self::name(source, (from, to)),
                            0x4487 => value = text(source, (from, to)),
                            _ => {}
                        }
                        true
                    });
                    room = room.saturating_sub(value.len());
                    texts.push((name, value));
                }
                _ => {}
            }
            texts.len() < MOST && room > 0
        });
        for (name, value) in texts {
            if track > 0 {
                // Only numbers matter there.
                if value.len() < 100 {
                    self.about.push((track, name, value));
                }
            } else if !is_other {
                let name = match name.as_str() {
                    "DATE_RELEASED" | "DATE_RECORDED" | "DATE" => "date".to_string(),
                    // Its own program for every track, and only the one for the film matters.
                    _ => name.to_lowercase(),
                };
                self.movie.tag(&name, value);
            }
        }
    }

    fn finish(mut self) -> Movie {
        for (number, track) in self.numbers.iter().zip(&mut self.movie.tracks) {
            let said = |name: &str| self.about.iter().find(|(own, other, _)| own == number && other.split('-').next() == Some(name)).map(|(.., value)| value.as_str());
            track.bitrate = track.bitrate.or_else(|| said("BPS")?.parse().ok());
            if track.kind == Kind::Video && track.rate.is_none() {
                let pictures = said("NUMBER_OF_FRAMES").and_then(|n| n.parse::<f64>().ok());
                track.rate = pictures.zip(said("DURATION").and_then(clock)).map(|(count, time)| count / time).filter(|rate| rate.is_finite() && *rate > 0.0);
            }
        }
        self.movie
    }
}

/// One track, and the number that others call it by.
fn entry(source: &dyn Source, (from, to): Place) -> Option<(u64, Track)> {
    let mut track = Track { is_default: true, ..Default::default() };
    let (mut number, mut kind, mut id, mut own, mut is_exact) = (0, 0, String::new(), Vec::new(), false);
    elements(source, from, to, |what, from, to| {
        let place = (from, to);
        match what {
            0x73C5 => number = whole(source, place).unwrap_or(0),
            0x83 => kind = whole(source, place).unwrap_or(0),
            0x86 => id = name(source, place),
            0x63A2 => own = block(source, place, 1 << 16).unwrap_or_default(),
            0x23_E383 => track.rate = whole(source, place).filter(|n| *n > 0).map(|n| 1e9 / n as f64),
            0x22_B59C if !is_exact => track.language = language(name(source, place)),
            // The newer way to say it.
            0x22_B59D => (track.language, is_exact) = (language(name(source, place)), true),
            0x536E => track.title = name(source, place),
            0x88 => track.is_default = whole(source, place) != Some(0),
            0x55AA => track.is_forced = whole(source, place) == Some(1),
            0xE0 => in_pictures(source, place, &mut track),
            0xE1 => {
                (track.samples, track.channels) = (Some(8000), Some(1));
                elements(source, from, to, |kind, from, to| {
                    let place = (from, to);
                    match kind {
                        0xB5 | 0x78B5 => track.samples = broken(source, place).and_then(|n| some(n as usize)).or(track.samples),
                        0x9F => track.channels = whole(source, place).and_then(|n| some(n as usize)),
                        0x6264 => track.bits = whole(source, place).and_then(|n| some(n as usize)),
                        _ => {}
                    }
                    true
                });
            }
            // What comes with every picture.
            0x41E4 => elements(source, from, to, |kind, from, to| {
                if let (0x41ED, Some(data)) = (kind, block(source, (from, to), 24).filter(|data| data.len() == 24)) {
                    let _ = dolby_vision(&mut track, &data);
                }
                true
            }),
            _ => {}
        }
        true
    });
    track.kind = match kind {
        1 => Kind::Video,
        2 => Kind::Sound,
        0x11 => Kind::Subtitles,
        _ => return None,
    };
    track.codec = by_id(&id);
    let _ = match id.as_str() {
        "V_MPEG4/ISO/AVC" => avc(&mut track, &own),
        "V_MPEGH/ISO/HEVC" => hevc(&mut track, &own),
        "V_AV1" => av1(&mut track, &own),
        "A_AAC" => aac(&mut track, &own),
        "V_VP9" => {
            // Kinds and values, one after the other.
            let said = |kind: u8| own.as_chunks::<3>().0.iter().find(|one| one[0] == kind).map(|one| one[2]);
            if let (Some(profile), Some(bits)) = (said(1), said(3)) {
                vp9(&mut track, profile, said(2).unwrap_or(0), bits, said(4).unwrap_or(1));
            }
            Some(())
        }
        // As Windows would have it in an AVI file.
        "V_MS/VFW/FOURCC" => own.get(16..20).map(|letters| track.codec = by_letters(Kind::Video, letters.try_into().unwrap())),
        "A_MS/ACM" => small(&own, 0, 2).map(|number| track.codec = by_number(number)),
        _ => Some(()),
    };
    if track.kind != Kind::Video {
        track.rate = None;
        track.bits = track.bits.filter(|_| has_bits(&track.codec));
    }
    if track.codec == "PCM" {
        track.bitrate = plain_speed(&track);
    }
    Some((number, track))
}

fn in_pictures(source: &dyn Source, (from, to): Place, track: &mut Track) {
    let (mut stored, mut shown, mut unit, mut colors, mut bits) = ([0; 2], [0; 2], 0, [0; 2], None);
    elements(source, from, to, |kind, from, to| {
        let number = |from: u64, to: u64| whole(source, (from, to)).unwrap_or(0) as usize;
        match kind {
            0xB0 => stored[0] = number(from, to),
            0xBA => stored[1] = number(from, to),
            0x54B0 => shown[0] = number(from, to),
            0x54BA => shown[1] = number(from, to),
            0x54B2 => unit = number(from, to),
            0x55B0 => elements(source, from, to, |kind, from, to| {
                match kind {
                    0x55B2 => bits = some(number(from, to)),
                    0x55BB => colors[0] = number(from, to),
                    0x55BA => colors[1] = number(from, to),
                    _ => {}
                }
                true
            }),
            _ => {}
        }
        true
    });
    track.size = size(stored[0], stored[1]);
    (track.bits, track.colors) = (bits, color_space(colors[0], colors[1]));
    // Pixels, or only how much wider it is than high. Nobody can do anything with inches.
    if let (Some((w, h)), 0 | 3, true) = (track.size, unit, shown.iter().all(|n| (1..1 << 24).contains(n))) {
        track.shown = stretched((w, h), shown[0] as u64 * h as u64, shown[1] as u64 * w as u64);
    }
}

// ---- AVI ----

fn avi(source: &dyn Source) -> Option<Movie> {
    let mut movie = Movie::of_kind("AVI");
    chunks(source, 12, source.size()?, |kind, list, from, to| {
        match (&kind, &list) {
            (b"LIST", b"hdrl") => chunks(source, from, to, |kind, list, from, to| {
                if let (b"LIST", b"strl", Some((track, seconds))) = (&kind, &list, strl(source, (from, to))) {
                    movie.duration = Some(seconds).filter(|s| s.is_finite() && *s > 0.0 && track.kind == Kind::Video).or(movie.duration);
                    movie.add(track);
                }
                movie.tracks.len() < MOST
            }),
            (b"LIST", b"INFO") => chunks(source, from, to, |kind, _, from, to| {
                let name = match &kind {
                    b"INAM" => "title",
                    b"IART" => "artist",
                    b"ICMT" => "comment",
                    b"ICRD" => "date",
                    b"ICOP" => "copyright",
                    b"ISFT" => "encoder",
                    b"IGNR" => "genre",
                    _ => return true,
                };
                movie.tag(name, old_text(source, (from - 4, to), LONGEST));
                true
            }),
            _ => {}
        }
        // Here the film itself begins, and after it there are only lists for programs.
        (&kind, &list) != (b"LIST", b"movi")
    });
    Some(movie)
}

/// One track, and how many seconds it takes.
fn strl(source: &dyn Source, (from, to): Place) -> Option<(Track, f64)> {
    let (mut head, mut form, mut title) = (Vec::new(), Vec::new(), String::new());
    chunks(source, from, to, |kind, _, from, to| {
        // The first four letters are only a part of it in lists.
        let place = (from - 4, to);
        match &kind {
            b"strh" => head = block(source, place, 56).unwrap_or_default(),
            b"strf" => form = block(source, place, 40).unwrap_or_default(),
            b"strn" => title = old_text(source, place, LONGEST_NAME),
            _ => {}
        }
        true
    });
    let number = |at: usize, count: usize| small(&form, at, count).unwrap_or(0);
    let [scale, rate, length] = [20, 24, 32].map(|at| small(&head, at, 4).unwrap_or(0) as f64);
    let rate = Some(rate / scale).filter(|rate| rate.is_finite() && *rate > 0.0);
    let mut track = Track { title, is_default: true, ..Default::default() };
    match head.get(..4)? {
        b"vids" => {
            // Those that stand on their head have a height below zero.
            (track.size, track.rate) = (size(number(4, 4), (number(8, 4) as u32 as i32).unsigned_abs() as usize), rate);
            let letters = form.get(16..20).filter(|letters| *letters != [0; 4]).or(head.get(4..8))?;
            track.codec = by_letters(Kind::Video, letters.try_into().unwrap());
        }
        b"auds" => {
            (track.kind, track.codec) = (Kind::Sound, by_number(number(0, 2)));
            (track.channels, track.samples) = (some(number(2, 2)), some(number(4, 4)));
            track.bitrate = some(number(8, 4)).map(|n| n as u64 * 8);
            track.bits = some(number(14, 2)).filter(|_| has_bits(&track.codec));
        }
        b"txts" => track.kind = Kind::Subtitles,
        _ => return None,
    }
    Some((track, rate.map_or(0.0, |rate| length / rate)))
}

// ---- Windows Media ----

/// Everything has a number with 128 bits here, but the first 32 are enough to know it.
mod object {
    pub const FILE: usize = 0x8CAB_DCA1;
    pub const STREAM: usize = 0xB7DC_0791;
    pub const MORE: usize = 0x5FBF_03B5;
    pub const MORE_ABOUT_STREAM: usize = 0x14E6_A5CB;
    pub const LANGUAGES: usize = 0x7C43_46A9;
    pub const BITRATES: usize = 0x7BF8_75CE;
    pub const TEXTS: usize = 0x75B2_2633;
    pub const MORE_TEXTS: usize = 0xD2D0_A440;
    /// What a stream may be.
    pub const SOUND: usize = 0xF869_9E40;
    pub const PICTURES: usize = 0xBC19_EFC0;
}

/// What is said about a stream in other places than the one where it is described.
#[derive(Default)]
struct Said {
    number: usize,
    /// Position in the list of languages.
    language: Option<usize>,
    rate: Option<f64>,
    bitrate: Option<u64>,
}

fn asf(source: &dyn Source) -> Movie {
    let mut movie = Movie::of_kind("Windows Media");
    // A header of its own, with everything in it. Its length is that of the whole, and the number of its parts follows.
    let length = bytes::<8>(source, 16).map_or(0, u64::from_le_bytes);
    let data = block(source, (30, length.max(30)), LONGEST).unwrap_or_default();
    let (mut tracks, mut said, mut languages) = (Vec::new(), Vec::new(), Vec::new());
    let mut lists = vec![&data[..]];
    while let Some(mut rest) = lists.pop() {
        while let (Some(kind), Some(length)) = (small(rest, 0, 4), small(rest, 16, 8)) {
            if length < 24 || length > rest.len() {
                break;
            }
            let (own, after) = rest.split_at(length);
            (rest, _) = (after, in_object(kind, &own[24..], &mut movie, &mut tracks, &mut said, &mut languages));
            if kind == object::MORE && lists.is_empty() {
                lists.extend(own.get(46..));
            }
        }
    }
    for (number, mut track) in tracks {
        for more in said.iter().take(MOST).filter(|more: &&Said| more.number == number) {
            track.rate = track.rate.or(more.rate.filter(|_| track.kind == Kind::Video));
            track.bitrate = track.bitrate.or(more.bitrate);
            if let Some(name) = more.language.and_then(|at| languages.get(at)) {
                track.language = language(String::clone(name));
            }
        }
        movie.tracks.push(track);
    }
    movie
}

/// Texts have two bytes for each letter.
fn wide(data: &[u8]) -> String {
    let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).take_while(|unit| *unit != 0).collect();
    String::from_utf16_lossy(&units).trim().to_string()
}

fn in_object(kind: usize, data: &[u8], movie: &mut Movie, tracks: &mut Vec<(usize, Track)>, said: &mut Vec<Said>, languages: &mut Vec<String>) -> Option<()> {
    let number = |at: usize, count: usize| small(data, at, count);
    match kind {
        object::FILE => {
            movie.made = number(24, 8).filter(|ticks| *ticks > 0).map(|ticks| ticks as u64);
            // It begins to count while the first pictures are still being gathered.
            let seconds = number(40, 8)? as f64 / 1e7 - number(56, 8)? as f64 / 1e3;
            movie.duration = Some(seconds).filter(|seconds| *seconds > 0.0);
        }
        object::STREAM if tracks.len() < MOST => {
            let own = data.get(54..)?;
            let form = |at: usize, count: usize| small(own, at, count);
            let track = match number(0, 4)? {
                object::PICTURES => Track { size: size(form(0, 4)?, form(4, 4)?), codec: by_letters(Kind::Video, own.get(27..31)?.try_into().ok()?), ..Default::default() },
                object::SOUND => {
                    let codec = by_number(form(0, 2)?);
                    let bits = form(14, 2).and_then(some).filter(|_| has_bits(&codec));
                    Track { kind: Kind::Sound, codec, channels: some(form(2, 2)?), samples: some(form(4, 4)?), bitrate: some(form(8, 4)?).map(|n| n as u64 * 8), bits, ..Default::default() }
                }
                _ => return None,
            };
            tracks.push((number(48, 2)? & 0x7F, Track { is_default: true, ..track }));
        }
        object::MORE_ABOUT_STREAM if said.len() < MOST => {
            let time = number(52, 8)?;
            said.push(Said { number: number(48, 2)?, language: number(50, 2), rate: (time > 0).then_some(1e7 / time as f64), bitrate: number(16, 4).and_then(some).map(u64::from) });
        }
        object::BITRATES => {
            let bitrate = |one: &[u8; 6]| Some(Said { number: small(one, 0, 2)? & 0x7F, bitrate: some(small(one, 2, 4)?).map(u64::from), ..Default::default() });
            said.extend(data.get(2..)?.as_chunks::<6>().0.iter().take(MOST).filter_map(bitrate));
        }
        object::LANGUAGES => {
            let mut at = 2;
            while let Some(name) = number(at, 1).and_then(|length| data.get(at + 1..at + 1 + length)).filter(|_| languages.len() < MOST) {
                languages.push(wide(name));
                at += 1 + name.len();
            }
        }
        object::TEXTS => {
            let mut at = 10;
            for (i, name) in ["title", "artist", "copyright", "description"].iter().enumerate() {
                let length = number(i * 2, 2)?;
                movie.tag(name, wide(data.get(at..at + length)?));
                at += length;
            }
        }
        object::MORE_TEXTS => {
            let mut at = 2;
            for _ in 0..number(0, 2)?.min(MOST) {
                let length = number(at, 2)?;
                let name = wide(data.get(at + 2..at + 2 + length)?);
                at += 2 + length;
                let (kind, length) = (number(at, 2)?, number(at + 2, 2)?);
                let value = data.get(at + 4..at + 4 + length)?;
                at += 4 + length;
                let name = match name.as_str() {
                    "WM/AlbumTitle" => "album",
                    "WM/Genre" => "genre",
                    "WM/Year" => "date",
                    "WM/ToolName" | "WM/EncodingSettings" => "encoder",
                    other => other,
                };
                // Everything else is a number, or something that only programs understand.
                if kind == 0 {
                    movie.tag(name, wide(value));
                }
            }
        }
        _ => {}
    }
    Some(())
}

// ---- what others say ----

/// ffmpeg has a line for each track, and perhaps a title: "1(eng): Audio: aac (LC), 48000 Hz, stereo, fltp, 128 kb/s (default)".
pub fn from_ffmpeg(said: &[(String, String)]) -> Vec<Track> {
    said.iter().filter_map(|(line, title)| Some(Track { title: title.clone(), ..one_line(line)? })).collect()
}

/// Commas in brackets do not count.
fn parts(text: &str) -> Vec<&str> {
    let (mut depth, mut begin, mut parts) = (0i32, 0, Vec::new());
    for (at, letter) in text.char_indices() {
        match letter {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth <= 0 => {
                parts.push(text[begin..at].trim());
                begin = at + 1;
            }
            _ => {}
        }
    }
    parts.push(text[begin..].trim());
    parts
}

/// It says "23.98" and means something that cannot be written down with so few digits.
fn exact(rate: f64) -> f64 {
    let near = (rate * 1.001).round() / 1.001;
    if (rate - near).abs() < 0.006 && rate.fract() > 0.0 { near } else { rate }
}

fn one_line(line: &str) -> Option<Track> {
    let (place, what) = line.split_once(": ")?;
    let (kind, what) = what.split_once(": ")?;
    let kind = match kind {
        "Video" if !what.contains("(attached pic)") => Kind::Video,
        "Audio" => Kind::Sound,
        "Subtitle" => Kind::Subtitles,
        _ => return None,
    };
    let own = place.split_once('(').and_then(|(_, rest)| rest.split(')').next()).unwrap_or_default();
    let mut track = Track { kind, language: language(own.to_string()), is_default: what.contains("(default)"), is_forced: what.contains("(forced)"), ..Default::default() };
    let parts = parts(what);
    let mut first = parts[0].split(" (");
    track.codec = by_tool(first.next().unwrap_or_default());
    // Other things stand there as well: what unpacks it, the letters that the file has for it, and what makes it special.
    let is_profile = |text: &&str| text.starts_with(|c: char| c.is_ascii_uppercase() || c.is_ascii_digit()) && !text.contains(" / 0x");
    track.profile = first.map(|rest| rest.split(')').next().unwrap_or(rest)).find(is_profile).unwrap_or_default().to_string();
    for (at, part) in parts.iter().enumerate().skip(1) {
        let (number, unit) = part.split_once(' ').unwrap_or((part, ""));
        let unit = unit.split(' ').next().unwrap_or_default();
        match unit {
            "kb/s" => track.bitrate = number.parse::<u64>().ok().map(|n| n * 1000),
            "fps" => track.rate = number.parse().ok().map(exact),
            "Hz" => {
                track.samples = number.parse().ok();
                track.channels = Some(ffmpeg::channels(what));
            }
            _ => {}
        }
        if kind != Kind::Video {
            continue;
        }
        if let (Some((w, h)), None) = (number.split_once('x').and_then(|(w, h)| size(w.parse().ok()?, h.parse().ok()?)), track.size) {
            track.size = Some((w, h));
            let pixel = part.split_once("SAR ").and_then(|(_, rest)| rest.split(' ').next()?.split_once(':'));
            track.shown = pixel.and_then(|(across, down)| stretched((w, h), across.parse().ok()?, down.parse().ok()?));
        }
        if at == 1 {
            let (name, inside) = part.split_once('(').unwrap_or((part, ""));
            pixels(&mut track, name, inside.trim_end_matches(')'));
        }
    }
    Some(track)
}

/// "yuv420p10le", and what is known about its colors: "tv, bt2020nc/bt2020/smpte2084".
fn pixels(track: &mut Track, name: &str, colors: &str) {
    let is_gray = name.starts_with("gray");
    let known = ["yuv", "yuvj", "yuva", "rgb", "bgr", "gbr", "nv", "p01", "gray"].iter().any(|start| name.starts_with(start));
    if !known {
        return;
    }
    track.chroma = match name {
        _ if is_gray => CHROMA[0],
        _ if name.contains("420") || name.starts_with("nv12") || name.starts_with("p01") => CHROMA[1],
        _ if name.contains("422") => CHROMA[2],
        _ if name.contains("444") => CHROMA[3],
        _ => "",
    };
    let digits = |end: &str| name.trim_end_matches("le").trim_end_matches("be").ends_with(end);
    track.bits = Some(if digits("p10") || digits("p010") || digits("gray10") { 10 } else if digits("p12") || digits("gray12") { 12 } else if digits("p16") || digits("gray16") { 16 } else { 8 });
    let Some(said) = colors.split(", ").find(|word| word.contains("bt") || word.contains("smpte") || word.contains('/')) else { return };
    // One name if all three are the same.
    let mut names = said.split('/').cycle().skip(1);
    let (primaries, transfer) = (names.next().unwrap_or(said), names.next().unwrap_or(said));
    let primaries = match primaries {
        "bt709" => 1,
        "bt470bg" => 5,
        "smpte170m" => 6,
        "bt2020" | "bt2020nc" => 9,
        "smpte432" => 12,
        _ => return,
    };
    let transfer = match transfer {
        "smpte2084" => 16,
        "arib-std-b67" => 18,
        _ => 1,
    };
    track.colors = color_space(primaries, transfer);
}

/// Windows knows how something is packed by a number with 128 bits, but only the first 32 differ for most of them.
pub fn by_windows(kind: Kind, id: u128) -> String {
    const USUAL: u128 = 0x0000_0010_8000_00AA_0038_9B71;
    let first = (id >> 96) as u32;
    match id {
        0xE06D_802C_DB46_11CF_B4D1_0080_5F6C_BBEA => "AC-3".to_string(),
        0xA7FB_87AF_2D02_42FB_A4D4_05CD_9384_3BDD => "E-AC-3".to_string(),
        0xE06D_8033_DB46_11CF_B4D1_0080_5F6C_BBEA => "DTS".to_string(),
        0xA2E5_8EB7_0FA9_48BB_A40C_FA0E_156D_0645 => "DTS-HD".to_string(),
        0x8D2F_D10B_5841_4A6B_8905_588F_EC1A_DED9 => "Vorbis".to_string(),
        0xE06D_8032_DB46_11CF_B4D1_0080_5F6C_BBEA => "PCM".to_string(),
        // Without a box around it, as in the broadcasts of television.
        0x3F40_F4F0_5622_4FF8_B6D8_A17A_584B_EE5E => "H.264".to_string(),
        0xE06D_8026_DB46_11CF_B4D1_0080_5F6C_BBEA => "MPEG-2".to_string(),
        _ if id << 32 >> 32 != USUAL => String::new(),
        _ if kind == Kind::Sound => by_number(first as usize),
        // Small numbers are ways to write down pictures that are not packed.
        _ if first < 256 => "RGB".to_string(),
        _ => by_letters(kind, first.to_le_bytes()),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::shell;

    fn atom(kind: &[u8; 4], contents: &[&[u8]]) -> Vec<u8> {
        let contents = contents.concat();
        [&(contents.len() as u32 + 8).to_be_bytes()[..], kind, &contents].concat()
    }

    fn be(number: u32) -> [u8; 4] {
        number.to_be_bytes()
    }

    /// The first entry of a table with ways to unpack something.
    fn entry_of(kind: &[u8; 4], front: &[u8], more: &[Vec<u8>]) -> Vec<u8> {
        atom(b"stsd", &[&[0; 4], &be(1), &atom(kind, &[&[0, 0, 0, 0, 0, 0, 0, 1], front, &more.concat()])])
    }

    fn picture_of(kind: &[u8; 4], (w, h): (u16, u16), more: &[Vec<u8>]) -> Vec<u8> {
        entry_of(kind, &[&[0; 16][..], &w.to_be_bytes(), &h.to_be_bytes(), &[0; 50]].concat(), more)
    }

    fn sound_of(kind: &[u8; 4], channels: u16, rate: u16, more: &[Vec<u8>]) -> Vec<u8> {
        entry_of(kind, &[&[0; 8][..], &channels.to_be_bytes(), &[0, 16, 0, 0, 0, 0], &rate.to_be_bytes(), &[0, 0]].concat(), more)
    }

    /// `letters` name the language, and the matrix says how to turn it.
    fn trak_of(number: u32, kind: &[u8; 4], letters: &[u8; 3], matrix: [i32; 5], scale: u32, table: &[Vec<u8>], more: &[Vec<u8>]) -> Vec<u8> {
        let matrix: Vec<u8> = matrix.iter().flat_map(|n| (n << 16).to_be_bytes()).collect();
        let tkhd = atom(b"tkhd", &[&[0, 0, 0, 1], &[0; 8], &be(number), &[0; 24], &matrix, &[0; 24]]);
        let code = letters.iter().fold(0u16, |n, b| n << 5 | (b - 0x60) as u16);
        let mdhd = atom(b"mdhd", &[&[0; 12], &be(scale), &be(scale * 60), &code.to_be_bytes(), &[0; 2]]);
        let hdlr = atom(b"hdlr", &[&[0; 8], kind, &[0; 13]]);
        let minf = atom(b"minf", &[&atom(b"stbl", &[&table.concat()])]);
        atom(b"trak", &[&tkhd, &more.concat(), &atom(b"mdia", &[&mdhd, &hdlr, &minf])])
    }

    const UPRIGHT: [i32; 5] = [1, 0, 0, 0, 1];

    fn steady(samples: u32, ticks: u32) -> Vec<u8> {
        atom(b"stts", &[&[0; 4], &be(1), &be(samples), &be(ticks)])
    }

    /// `each` is zero if they are listed.
    fn sizes(each: u32, count: u32) -> Vec<u8> {
        let list: Vec<u8> = if each == 0 { (0..count).flat_map(|_| be(1000)).collect() } else { Vec::new() };
        atom(b"stsz", &[&[0; 4], &be(each), &be(count), &list])
    }

    fn mvhd(made: u32, seconds: u32) -> Vec<u8> {
        atom(b"mvhd", &[&[0; 4], &be(made), &[0; 4], &be(1000), &be(seconds * 1000), &[0; 80]])
    }

    /// Exp-Golomb and all: High 10, 4:2:0, ten bits.
    const AVCC: &[u8] = &[1, 110, 0, 41, 0xFF, 0xE1, 0, 7, 0x67, 110, 0, 41, 0b1010_0110, 0b1100_0000, 0];

    #[test]
    fn matroska_has_names_of_its_own() {
        let names = ["V_MPEG4/ISO/AVC", "V_MPEG4/MS/V3", "V_VP9", "V_UNCOMPRESSED", "A_FLAC", "A_DTS/LOSSLESS", "A_AAC/MPEG4/LC/SBR", "S_TEXT/UTF8"];
        assert_eq!(names.map(by_id), ["H.264", "DivX 3", "VP9", "무압축", "FLAC", "DTS-HD", "AAC", "SRT"]);
    }

    #[test]
    fn mp4_files_tell_what_is_in_them() {
        let pasp = atom(b"pasp", &[&be(4), &be(3)]);
        let colr = atom(b"colr", &[b"nclx", &[0, 9, 0, 16, 0, 9, 0]]);
        let video = trak_of(1, b"vide", b"und", UPRIGHT, 24000, &[picture_of(b"avc1", (1440, 1080), &[atom(b"avcC", &[AVCC]), pasp, colr]), steady(1440, 1001), sizes(0, 1440)], &[]);
        // AAC with 5.1 channels at 48 kHz and 384 kbit/s, as every encoder writes it.
        let esds = [&[0, 0, 0, 0, 3, 0x80, 0x80, 0x80, 25, 0, 2, 0, 4, 17, 0x40, 0x15, 0, 0, 0][..], &be(400_000), &be(384_000), &[5, 2, 0x11, 0xB0, 6, 1, 2]].concat();
        let sound = trak_of(2, b"soun", b"kor", UPRIGHT, 48000, &[sound_of(b"mp4a", 2, 48000, &[atom(b"esds", &[&esds])]), steady(2813, 1024), sizes(0, 10)], &[atom(b"udta", &[&atom(b"name", &["해설".as_bytes()])])]);
        let dolby = trak_of(3, b"soun", b"eng", UPRIGHT, 48000, &[sound_of(b"ac-3", 2, 48000, &[atom(b"dac3", &[&[0x10, 0x3D, 0xE0]])])], &[]);
        let texts = trak_of(4, b"sbtl", b"eng", UPRIGHT, 1000, &[entry_of(b"tx3g", &[0; 30], &[])], &[]);
        let chapters = trak_of(5, b"text", b"eng", UPRIGHT, 1000, &[entry_of(b"text", &[0; 40], &[]), steady(7, 1000)], &[]);
        let video = [&video[..8], &atom(b"tref", &[&atom(b"chap", &[&be(5)])]), &video[8..]].concat();
        let video = [&(video.len() as u32).to_be_bytes()[..], &video[4..]].concat();
        let data = |kind: &[u8; 4], text: &str| atom(kind, &[&atom(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()])]);
        let cover = atom(b"covr", &[&atom(b"data", &[&[0, 0, 0, 13, 0, 0, 0, 0], b"JFIF"])]);
        let ilst = atom(b"ilst", &[&data(b"\xA9nam", "도봉산의 가을"), &data(b"\xA9too", "Lavf61.7.100"), &cover]);
        let udta = atom(b"udta", &[&atom(b"meta", &[&[0; 4], &atom(b"hdlr", &[&[0; 25]]), &ilst])]);
        // 2026-10-24 03:00 UTC
        let made = 3_875_828_400;
        let moov = atom(b"moov", &[&mvhd(made, 60), &video, &sound, &dolby, &texts, &chapters, &udta]);
        let file = [atom(b"ftyp", &[b"isom", &[0; 8]]), atom(b"mdat", &[&[7; 5000]]), moov].concat();
        let movie = Movie::read(&file, u64::MAX).unwrap();
        assert_eq!((movie.format.as_str(), movie.duration, movie.chapters, movie.tracks.len()), ("MP4", Some(60.0), 7, 4));
        assert!(shell::format_time(movie.made.unwrap()).starts_with("2026-10-2"), "{}", shell::format_time(movie.made.unwrap()));
        assert_eq!(movie.tags, [("title".to_string(), "도봉산의 가을".to_string()), ("encoder".into(), "Lavf61.7.100".into())]);
        let first = &movie.tracks[0];
        assert_eq!((first.codec.as_str(), first.profile.as_str(), first.size, first.shown), ("H.264", "High 10@L4.1", Some((1440, 1080)), Some((1920, 1080))));
        assert_eq!((first.bits, first.chroma, first.colors.as_deref(), first.turn, first.language.as_str()), (Some(10), "4:2:0", Some("BT.2020 PQ (HDR)"), 0, ""));
        assert!((first.rate.unwrap() - 24000.0 / 1001.0).abs() < 1e-9);
        assert_eq!(first.bitrate, Some((1000.0 * 8.0 * 24000.0 / 1001.0f64).round() as u64));
        let second = &movie.tracks[1];
        assert_eq!((second.kind, second.codec.as_str(), second.profile.as_str(), second.channels, second.samples), (Kind::Sound, "AAC", "LC", Some(6), Some(48000)));
        assert_eq!((second.bitrate, second.bits, second.language.as_str(), second.title.as_str()), (Some(384_000), None, "kor", "해설"));
        let third = &movie.tracks[2];
        assert_eq!((third.codec.as_str(), third.channels, third.samples, third.bitrate), ("AC-3", Some(6), Some(48000), Some(448_000)));
        assert_eq!((movie.tracks[3].kind, movie.tracks[3].codec.as_str()), (Kind::Subtitles, "Timed Text"));

        // Nobody has to wait for what stands at the end. Until then, only the kind of file is known.
        let early = Movie::read(&file, 3000).unwrap();
        assert_eq!((early.format.as_str(), early.tracks.len(), early.duration), ("MP4", 0, None));
    }

    /// Phones hold the camera as they like, and write where they were.
    #[test]
    fn films_from_phones_tell_what_is_in_them() {
        let mut hvcc = [0u8; 23];
        (hvcc[0], hvcc[1], hvcc[12], hvcc[16], hvcc[17], hvcc[18]) = (1, 0x22, 153, 0xFD, 0xFA, 0xFA);
        let vision = atom(b"dvvC", &[&[1, 0, 16, 45, 0x40], &[0; 19]]);
        let video = trak_of(1, b"vide", b"und", [0, 1, 0, -1, 0], 600, &[picture_of(b"hvc1", (3840, 2160), &[atom(b"hvcC", &[&hvcc]), vision, atom(b"colr", &[b"nclx", &[0, 9, 0, 18, 0, 9, 0]])]), steady(1800, 20)], &[]);
        // Version 1 of the entry has sixteen bytes more, and the rest lies in a box of its own.
        let wave = atom(b"wave", &[&atom(b"frma", &[b"mp4a"]), &atom(b"esds", &[&[0, 0, 0, 0, 3, 22, 0, 0, 0, 4, 17, 0x40, 0x15, 0, 0, 0], &be(0), &be(0), &[5, 2, 0x12, 0x10]])]);
        let front = [&[0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 16, 0, 0, 0, 0, 0xAC, 0x44, 0, 0][..], &[0; 16]].concat();
        let sound = trak_of(2, b"soun", b"und", UPRIGHT, 44100, &[entry_of(b"mp4a", &front, &[wave]), steady(100, 1024), sizes(500, 100)], &[]);
        let names = ["com.apple.quicktime.location.ISO6709", "com.apple.quicktime.make", "com.apple.quicktime.model"];
        let keys: Vec<u8> = names.iter().flat_map(|name| [&(name.len() as u32 + 8).to_be_bytes()[..], b"mdta", name.as_bytes()].concat()).collect();
        let value = |at: u32, text: &str| atom(&at.to_be_bytes(), &[&atom(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()])]);
        let ilst = atom(b"ilst", &[&value(1, "+37.6987+127.0154+640/"), &value(2, "Apple"), &value(3, "iPhone 17 Pro"), &value(9, "nobody knows")]);
        let meta = atom(b"meta", &[&atom(b"hdlr", &[&[0; 25]]), &atom(b"keys", &[&[0; 4], &be(3), &keys]), &ilst]);
        let place = atom(b"udta", &[&atom(b"\xA9xyz", &[&[0, 18, 0x15, 0xC7], b"+37.6987+127.0154/"])]);
        let file = [atom(b"ftyp", &[b"qt  ", &[0; 8]]), atom(b"moov", &[&mvhd(0, 60), &video, &sound, &meta, &place]), atom(b"mdat", &[&[7; 50]])].concat();
        let movie = Movie::read(&file, u64::MAX).unwrap();
        assert_eq!((movie.format.as_str(), movie.made), ("QuickTime", None));
        let tags: Vec<_> = movie.tags.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        assert_eq!(tags, [("location.ISO6709", "+37.6987+127.0154+640/"), ("make", "Apple"), ("model", "iPhone 17 Pro"), ("location", "+37.6987+127.0154/")]);
        let first = &movie.tracks[0];
        assert_eq!((first.codec.as_str(), first.profile.as_str(), first.turn, first.rate), ("HEVC", "Main 10@L5.1@High", 90, Some(30.0)));
        assert_eq!((first.bits, first.vision.as_str(), first.colors.as_deref()), (Some(10), "Dolby Vision 8.4", Some("BT.2020 HLG (HDR)")));
        let second = &movie.tracks[1];
        assert_eq!((second.codec.as_str(), second.profile.as_str(), second.channels, second.samples), ("AAC", "LC", Some(2), Some(44100)));
        assert_eq!(second.bitrate, Some((500.0 * 8.0 * 44100.0 / 1024.0f64).round() as u64));
        // In pieces, the header only says how long each of them is.
        let trex = atom(b"mvex", &[&atom(b"trex", &[&[0; 4], &be(1), &be(1), &be(512), &[0; 8]])]);
        let video = trak_of(1, b"vide", b"und", UPRIGHT, 12800, &[picture_of(b"vp09", (1280, 720), &[atom(b"vpcC", &[&[1, 0, 0, 0, 2, 31, 0xA2, 9, 16, 9, 0, 0]])]), atom(b"stts", &[&[0; 8]])], &[]);
        let movie = Movie::read(&[atom(b"ftyp", &[b"iso5"]), atom(b"moov", &[&mvhd(0, 0), &video, &trex])].concat(), u64::MAX).unwrap();
        let first = &movie.tracks[0];
        assert_eq!((movie.duration, first.rate, first.bitrate), (None, Some(25.0), None));
        assert_eq!((first.codec.as_str(), first.profile.as_str(), first.bits, first.chroma, first.colors.as_deref()), ("VP9", "Profile 2@L3.1", Some(10), "4:2:0", Some("BT.2020 PQ (HDR)")));
    }

    /// As DobongCam writes it: version 1, a byte without a meaning, and a number with four bytes.
    fn chpl(chapters: &[(f64, &str)]) -> Vec<u8> {
        let list: Vec<u8> = chapters.iter().flat_map(|(start, title)| [&((start * 1e7).round() as u64).to_be_bytes()[..], &[title.len() as u8], title.as_bytes()].concat()).collect();
        atom(b"chpl", &[&[1, 0, 0, 0, 0], &be(chapters.len() as u32), &list])
    }

    /// The film from [`TINY`](crate::media::tests::TINY) with such a list. What belongs to it lies so much further behind.
    #[cfg(debug_assertions)]
    pub fn with_chapters(chapters: &[(f64, &str)]) -> Vec<u8> {
        let mut film = crate::media::tests::TINY.to_vec();
        let udta = atom(b"udta", &[&chpl(chapters)]);
        let more = udta.len() as u32;
        let add = |film: &mut Vec<u8>, at: usize| {
            let number = large(film, at, 4).unwrap() as u32 + more;
            film[at..at + 4].copy_from_slice(&be(number));
        };
        let begin = large(&film, 0, 4).unwrap();
        let end = begin + large(&film, begin, 4).unwrap();
        for at in (begin..end).filter(|at| film[*at..].starts_with(b"stco")).collect::<Vec<_>>() {
            (0..large(&film, at + 8, 4).unwrap()).for_each(|i| add(&mut film, at + 12 + i * 4));
        }
        add(&mut film, begin);
        film.splice(end..end, udta);
        film
    }

    fn listed(movie: &Movie) -> Vec<(f64, &str)> {
        movie.chapter_list.iter().map(|chapter| (chapter.start, chapter.title.as_str())).collect()
    }

    fn film_with(parts: &[Vec<u8>]) -> Vec<u8> {
        [atom(b"ftyp", &[b"isom", &[0; 8]]), atom(b"moov", &[&mvhd(0, 60), &parts.concat()])].concat()
    }

    #[test]
    fn chapters_are_listed_as_nero_does() {
        let said = [(12.3456, "하이라이트 1"), (0.0, "처음"), (59.9999, "")];
        let movie = Movie::read(&film_with(&[atom(b"udta", &[&chpl(&said)])]), u64::MAX).unwrap();
        assert_eq!((listed(&movie), movie.chapters), (vec![said[1], said[0], said[2]], 3));

        // Programs do not agree about the bytes in front of the number, as long as there is no version.
        let list = [&20_000_000u64.to_be_bytes()[..], &[3], b"two", &10_000_000u64.to_be_bytes(), &[4], b"o\nne"].concat();
        for front in [&[0, 0, 0, 0, 2][..], &[0, 0, 0, 0, 0, 0, 0, 2], &[0, 0, 0, 0, 0, 0, 0, 0, 2], &[1, 0, 0, 0, 0, 0, 0, 0, 2]] {
            let found = in_chpl(&[front, &list].concat());
            assert_eq!(found.iter().map(|chapter| (chapter.start, chapter.title.as_str())).collect::<Vec<_>>(), [(1.0, "o ne"), (2.0, "two")], "{front:?}");
        }
    }

    #[test]
    fn damaged_lists_of_chapters_do_no_harm() {
        let all = chpl(&[(1.0, "one"), (2.0, "two"), (3.0, "three")])[8..].to_vec();
        for version in [0, 1] {
            for length in 0..all.len() {
                let data = [&[version], &all[1..length.max(1)]].concat();
                let found = in_chpl(&data);
                assert!(found.len() <= 2 && found.iter().zip([1.0, 2.0]).all(|(chapter, start)| chapter.start == start), "{version} {length}: {found:?}");
            }
        }
        // What is complete counts, even if there should be more.
        assert_eq!(in_chpl(&all[..all.len() - 1]).len(), 2);
        let many = [&all[..5], &be(u32::MAX), &all[9..]].concat();
        assert_eq!(in_chpl(&many).len(), 3);
        // Nobody wants to see thousands of them.
        let many = [&[1, 0, 0, 0, 0][..], &be(5000), &[0; 9 * 5000]].concat();
        assert_eq!(in_chpl(&many).len(), MOST);
        let broken = [f64::NAN, -1.0, f64::INFINITY, 2.0, 1.0].map(|start| Chapter { start, title: String::new() });
        assert_eq!(in_order(broken.to_vec()).iter().map(|chapter| chapter.start).collect::<Vec<_>>(), [1.0, 2.0]);
    }

    /// A film with a track of titles, which lie at the end of it, each behind something else. With `is_new`, its numbers are longer.
    fn with_titles(titles: &[(u32, Vec<u8>)], edits: &[(i64, i64)], is_new: bool, more: &[Vec<u8>]) -> (Vec<u8>, u64) {
        let samples: Vec<Vec<u8>> = titles.iter().map(|(_, title)| [&(title.len() as u16).to_be_bytes()[..], title].concat()).collect();
        let make = |begin: u64| {
            let count = be(titles.len() as u32);
            let wide = |n: i64| if is_new { n.to_be_bytes().to_vec() } else { (n as i32).to_be_bytes().to_vec() };
            let edits: Vec<u8> = edits.iter().flat_map(|(length, begins)| [wide(*length), wide(*begins), be(0x10000).to_vec()].concat()).collect();
            let edts = atom(b"edts", &[&atom(b"elst", &[&[is_new as u8, 0, 0, 0], &be(2), &edits])]);
            let stts = atom(b"stts", &[&[0; 4], &count, &titles.iter().flat_map(|(ticks, _)| [be(1), be(*ticks)].concat()).collect::<Vec<_>>()]);
            let stsz = atom(b"stsz", &[&[0; 8], &count, &samples.iter().flat_map(|sample| be(sample.len() as u32)).collect::<Vec<_>>()]);
            let stsc = atom(b"stsc", &[&[0; 4], &be(1), &be(1), &be(1), &be(1)]);
            let places = samples.iter().scan(begin, |at, sample| Some(std::mem::replace(at, *at + sample.len() as u64 + 8) + 8));
            let chunks = if is_new { atom(b"co64", &[&[0; 4], &count, &places.flat_map(u64::to_be_bytes).collect::<Vec<_>>()]) } else { atom(b"stco", &[&[0; 4], &count, &places.flat_map(|at| be(at as u32)).collect::<Vec<_>>()]) };
            let text = trak_of(2, b"text", b"und", UPRIGHT, 10_000, &[entry_of(b"text", &[0; 40], &[]), stts, stsc, stsz, chunks], &[edts]);
            let video = trak_of(1, b"vide", b"und", UPRIGHT, 600, &[picture_of(b"avc1", (96, 64), &[])], &[atom(b"tref", &[&atom(b"chap", &[&be(2)])])]);
            film_with(&[video, text, more.concat()])
        };
        let begin = make(0).len() as u64;
        (make(begin).into_iter().chain(samples.iter().flat_map(|sample| [&[7; 8][..], sample].concat())).collect(), begin)
    }

    #[test]
    fn chapters_are_listed_in_a_track_of_their_own() {
        let titles = |names: &[&str]| names.iter().map(|name| (25_000, name.as_bytes().to_vec())).collect::<Vec<_>>();
        let all = titles(&["하이라이트 1", "둘", "셋"]);
        // The first one begins after 1.5 seconds, which only the list of edits says. The clock of the film has 1000 ticks per second.
        for is_new in [true, false] {
            let (film, begin) = with_titles(&all, &[(1500, -1), (7500, 0)], is_new, &[]);
            let movie = Movie::read(&film, u64::MAX).unwrap();
            assert_eq!((listed(&movie), movie.chapters, movie.tracks.len()), (vec![(1.5, "하이라이트 1"), (4.0, "둘"), (6.5, "셋")], 3, 1));
            // What has not come out of the archive yet is not read at all, let alone waited for.
            struct Guarded<'a>(&'a Vec<u8>, u64);
            impl Source for Guarded<'_> {
                fn size(&self) -> Option<u64> {
                    Some(self.0.len() as u64)
                }
                fn read_at(&self, buffer: &mut [u8], at: u64, stop: &std::sync::atomic::AtomicBool) -> std::io::Result<usize> {
                    assert!(at + buffer.len() as u64 <= self.1, "read past reach: {at}..{} > {}", at + buffer.len() as u64, self.1);
                    self.0.read_at(buffer, at, stop)
                }
            }
            let second = begin + 8 + 2 + "하이라이트 1".len() as u64;
            for (reach, count) in [(begin, 0), (second - 1, 0), (second, 1), (film.len() as u64, 3)] {
                let movie = Movie::read(&Guarded(&film, reach), reach).unwrap();
                assert_eq!((movie.chapter_list.len(), movie.chapters), (count, 3), "{reach}");
            }
            // Or what is missing.
            assert_eq!(Movie::read(&film[..film.len() - 1].to_vec(), u64::MAX).unwrap().chapter_list.len(), 2);
        }
        // Without such a list, they begin at once. One without a name is none, and others have two bytes for each letter.
        let wide = [&[0xFE, 0xFF][..], &"둘".encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<_>>()].concat();
        let movie = Movie::read(&with_titles(&[(5000, Vec::new()), (5000, wide), (5000, b"three".to_vec())], &[], false, &[]).0, u64::MAX).unwrap();
        assert_eq!(listed(&movie), [(0.5, "둘"), (1.0, "three")]);

        // The other list comes first, unless it was full. Over 300 markers (up to MOST_CHAPTERS) are preserved from the track.
        let nero = |count: usize| atom(b"udta", &[&chpl(&(0..count).map(|at| (at as f64, "nero")).collect::<Vec<_>>())]);
        let movie = Movie::read(&with_titles(&all, &[], true, &[nero(2)]).0, u64::MAX).unwrap();
        assert_eq!((listed(&movie), movie.chapters), (vec![(0.0, "nero"), (1.0, "nero")], 3));
        let many = titles(&["track"; 500]);
        let movie = Movie::read(&with_titles(&many, &[], true, &[nero(FULL)]).0, u64::MAX).unwrap();
        assert!(movie.chapter_list.len() == 500 && movie.chapter_list[499] == Chapter { start: 1247.5, title: "track".into() });
    }

    /// Several titles may lie next to each other.
    #[test]
    fn titles_of_chapters_lie_in_groups() {
        let samples = b"\0\x01a\0\x01b\0\x01c";
        let make = |begin: u32| {
            let stsc = atom(b"stsc", &[&[0; 4], &be(2), &be(1), &be(2), &be(1), &be(2), &be(1), &be(1)]);
            let stco = atom(b"stco", &[&[0; 4], &be(2), &be(begin), &be(begin + 6)]);
            let text = trak_of(2, b"text", b"und", UPRIGHT, 1000, &[steady(3, 2000), stsc, sizes(3, 3), stco], &[]);
            let video = trak_of(1, b"vide", b"und", UPRIGHT, 600, &[picture_of(b"avc1", (96, 64), &[])], &[atom(b"tref", &[&atom(b"chap", &[&be(2)])])]);
            film_with(&[video, text])
        };
        let film = [make(make(0).len() as u32), samples.to_vec()].concat();
        assert_eq!(listed(&Movie::read(&film, u64::MAX).unwrap()), [(0.0, "a"), (2.0, "b"), (4.0, "c")]);
    }

    #[test]
    fn tracks_are_called_what_their_handler_says() {
        let of = |name: &[u8]| handler(&[&[0; 24], name].concat());
        for (name, title) in [
            (&b"Mix\0"[..], "Mix"),
            (b"Microphone", "Microphone"),
            (b"\x06System", "System"),
            (b"\x06System\0\0", "System"),
            ("도봉캠\0".as_bytes(), "도봉캠"),
            (b"SoundHandler\0", ""),
            (b"VideoHandler\0", ""),
            (b"SubtitleHandler\0", ""),
            (b"ClosedCaptionHandler\0", ""),
            (b"\x10Core Media Audio", ""),
            (b"Core Media Video\0", ""),
            (b"GPAC ISO Audio Handler\0", ""),
            (b"\0", ""),
            (b"", ""),
            (b"\x1Fshort", "short"),
        ] {
            assert_eq!(of(name), title, "{name:?}");
        }
        assert_eq!((handler(&[]), handler(&[0; 12])), (String::new(), String::new()));

        // The name of the track itself counts more.
        let sound = |number: u32, name: &str, more: &[Vec<u8>]| {
            let track = trak_of(number, b"soun", b"und", UPRIGHT, 48000, &[sound_of(b"mp4a", 2, 48000, &[])], more);
            // The handler of these has only a zero for its name.
            let at = track.windows(4).position(|word| word == b"hdlr").unwrap() - 4;
            let hdlr = atom(b"hdlr", &[&[0; 8], b"soun", &[0; 12], name.as_bytes(), &[0]]);
            let rest = &track[at + large(&track, at, 4).unwrap()..];
            let mdia = track.windows(4).position(|word| word == b"mdia").unwrap() + 4;
            atom(b"trak", &[&track[8..mdia - 8], &atom(b"mdia", &[&track[mdia..at], &hdlr, rest])])
        };
        let named = |name: &str| atom(b"udta", &[&atom(b"name", &[name.as_bytes()])]);
        let tracks = [sound(1, "Mix", &[]), sound(2, "SoundHandler", &[named("System")]), sound(3, "Microphone", &[named("")]), sound(4, "SoundHandler", &[]), sound(5, "other", &[named("해설")])];
        let movie = Movie::read(&film_with(&tracks), u64::MAX).unwrap();
        assert_eq!(movie.tracks.iter().map(|track| track.title.as_str()).collect::<Vec<_>>(), ["Mix", "System", "Microphone", "", "해설"]);
    }

    fn element(kind: u32, contents: &[u8]) -> Vec<u8> {
        let kind: Vec<u8> = kind.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        [&kind[..], &(contents.len() as u32 | 0x1000_0000).to_be_bytes(), contents].concat()
    }

    fn list(kind: u32, parts: &[Vec<u8>]) -> Vec<u8> {
        element(kind, &parts.concat())
    }

    #[test]
    fn matroska_files_tell_what_is_in_them() {
        let number = |kind: u32, number: u64| element(kind, &number.to_be_bytes());
        let info = list(0x1549_A966, &[number(0x2A_D7B1, 1_000_000), element(0x4489, &6_753_000.0f64.to_be_bytes()), element(0x7BA9, "도봉산".as_bytes()), element(0x4D80, b"libebml"), element(0x5741, b"mkvmerge v90.0"), element(0x4461, &0i64.to_be_bytes())]);
        let colors = list(0x55B0, &[number(0x55BB, 9), number(0x55BA, 16), number(0x55B2, 10)]);
        let video = list(
            0xAE,
            &[number(0xD7, 1), number(0x73C5, 77), number(0x83, 1), element(0x86, b"V_AV1"), element(0x63A2, &[0x81, 0x0D, 0x4C, 0]), number(0x23_E383, 41_708_333), list(0xE0, &[number(0xB0, 3840), number(0xBA, 1600), number(0x54B0, 3840), number(0x54BA, 1600), colors])],
        );
        let sound = list(
            0xAE,
            &[number(0x73C5, 78), number(0x83, 2), element(0x86, b"A_DTS/LOSSLESS"), element(0x22_B59C, b"eng"), element(0x22_B59D, b"ko-KR"), element(0x536E, "감독 해설".as_bytes()), number(0x23_E383, 10_666_667), list(0xE1, &[element(0xB5, &48000.0f32.to_be_bytes()), number(0x9F, 8), number(0x6264, 24)])],
        );
        let old = list(0xAE, &[number(0x73C5, 79), number(0x83, 1), element(0x86, b"V_MS/VFW/FOURCC"), element(0x63A2, &[&[0; 16][..], b"XVID", &[0; 20]].concat()), list(0xE0, &[number(0xB0, 720), number(0xBA, 480), number(0x54B0, 16), number(0x54BA, 9), number(0x54B2, 3)])]);
        let texts = list(0xAE, &[number(0x73C5, 80), number(0x83, 0x11), element(0x86, b"S_HDMV/PGS"), element(0x22_B59C, b"und"), number(0x88, 0), number(0x55AA, 1)]);
        let button = list(0xAE, &[number(0x83, 0x12), element(0x86, b"B_VOBBTN")]);
        let tracks = list(0x1654_AE6B, &[video, sound, old, texts, button]);
        let tag = |track: u64, name: &str, value: &str| list(0x7373, &[list(0x63C0, &[number(0x63C5, track)]), list(0x67C8, &[element(0x45A3, name.as_bytes()), element(0x4487, value.as_bytes())])]);
        let chapter = list(0x7373, &[list(0x63C0, &[number(0x63C4, 5)]), list(0x67C8, &[element(0x45A3, b"TITLE"), element(0x4487, b"only a chapter")])]);
        let tags = list(0x1254_C367, &[tag(77, "BPS", "15300000"), tag(78, "BPS-eng", "3500000"), tag(79, "NUMBER_OF_FRAMES", "250"), tag(79, "DURATION", "00:00:10.000000000"), tag(0, "ARTIST", "도봉이"), chapter]);
        let chapters = list(0x1043_A770, &[list(0x45B9, &[number(0x45BC, 1), list(0xB6, &[]), list(0xB6, &[]), list(0xB6, &[])])]);
        let cluster = element(0x1F43_B675, &[0; 9000]);
        // The list at the beginning says where the rest is. It has the same length whatever stands in it.
        let seek = |kind: u32, at: usize| list(0x4DBB, &[element(0x53AB, &kind.to_be_bytes()), number(0x53AC, at as u64)]);
        let contents = |tags: usize, chapters: usize| list(0x114D_9B74, &[seek(0x1254_C367, tags), seek(0x1043_A770, chapters), seek(0x1C53_BB6B, 5)]);
        let begin = contents(0, 0).len() + info.len() + tracks.len() + cluster.len();
        let segment = list(0x1853_8067, &[contents(begin, begin + tags.len()), info, tracks, cluster, tags.clone(), chapters]);
        let file = [list(0x1A45_DFA3, &[element(0x4282, b"matroska")]), segment].concat();

        let movie = Movie::read(&file, u64::MAX).unwrap();
        assert_eq!((movie.format.as_str(), movie.duration, movie.chapters, movie.tracks.len()), ("Matroska", Some(6753.0), 3, 4));
        assert!(shell::format_time(movie.made.unwrap()).starts_with("200"));
        let said: Vec<_> = movie.tags.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        assert_eq!(said, [("title", "도봉산"), ("encoder", "mkvmerge v90.0"), ("artist", "도봉이")]);
        let [first, second, third, fourth] = &movie.tracks[..] else { panic!() };
        assert_eq!((first.codec.as_str(), first.profile.as_str(), first.size, first.shown, first.bitrate), ("AV1", "Main@L5.1", Some((3840, 1600)), None, Some(15_300_000)));
        assert_eq!((first.bits, first.chroma, first.colors.as_deref()), (Some(10), "4:2:0", Some("BT.2020 PQ (HDR)")));
        assert!((first.rate.unwrap() - 23.976).abs() < 0.001);
        assert_eq!((second.codec.as_str(), second.channels, second.samples, second.bits, second.bitrate, second.rate), ("DTS-HD", Some(8), Some(48000), Some(24), Some(3_500_000), None));
        assert_eq!((second.language.as_str(), second.title.as_str(), second.is_default, second.is_forced), ("ko-KR", "감독 해설", true, false));
        assert_eq!((third.codec.as_str(), third.shown, third.rate), ("Xvid", Some((853, 480)), Some(25.0)));
        assert_eq!((fourth.codec.as_str(), fourth.language.as_str(), fourth.is_default, fourth.is_forced), ("PGS", "", false, true));

        // Without waiting for the end, the tags of the tracks are missing.
        let early = Movie::read(&file, 6000).unwrap();
        assert_eq!((early.tracks.len(), early.tracks[0].bitrate, early.chapters, early.duration), (4, None, 0, Some(6753.0)));
        // Lists that lead to themselves come to an end.
        let round = list(0x1853_8067, &[list(0x114D_9B74, &[seek(0x114D_9B74, 0), seek(0x1654_AE6B, 0)])]);
        assert!(Movie::read(&[list(0x1A45_DFA3, &[element(0x4282, b"webm")]), round].concat(), u64::MAX).is_some_and(|movie| movie.format == "WebM" && movie.tracks.is_empty()));
    }

    #[test]
    fn avi_files_tell_what_is_in_them() {
        let chunk = |kind: &[u8; 4], contents: &[u8]| [kind, &(contents.len() as u32).to_le_bytes()[..], contents, &vec![0; contents.len() % 2]].concat();
        let list = |kind: &[u8; 4], contents: &[u8]| chunk(b"LIST", &[kind, contents].concat());
        let numbers = |numbers: &[u32]| numbers.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<u8>>();
        let strh = |kind: &[u8; 4], scale: u32, rate: u32, length: u32| chunk(b"strh", &[&kind[..], &[0; 16], &numbers(&[scale, rate, 0, length]), &[0; 20]].concat());
        let bitmap = [&numbers(&[40, 640, -480i32 as u32])[..], &[1, 0, 24, 0], b"DX50", &[0; 20]].concat();
        let wave = [&[0x55, 0, 2, 0][..], &numbers(&[44100, 16000]), &[1, 0, 0, 0]].concat();
        let header = list(b"hdrl", &[chunk(b"avih", &[0; 56]), list(b"strl", &[strh(b"vids", 1001, 30000, 30000), chunk(b"strf", &bitmap)].concat()), list(b"strl", &[strh(b"auds", 1, 16000, 16_016_000), chunk(b"strf", &wave), chunk(b"strn", "한국어".as_bytes())].concat())].concat());
        let file = chunk(b"RIFF", &[&b"AVI "[..], &header, &list(b"INFO", &chunk(b"ISFT", b"VirtualDub\0")), &list(b"movi", &[0; 300]), &list(b"INFO", &chunk(b"INAM", b"too late"))].concat());
        let movie = Movie::read(&file, u64::MAX).unwrap();
        assert_eq!((movie.format.as_str(), movie.tags.as_slice()), ("AVI", &[("encoder".to_string(), "VirtualDub".to_string())][..]));
        assert!((movie.duration.unwrap() - 1001.0).abs() < 1e-6);
        let [video, sound] = &movie.tracks[..] else { panic!() };
        assert_eq!((video.codec.as_str(), video.size), ("DivX", Some((640, 480))));
        assert!((video.rate.unwrap() - 29.97).abs() < 0.001);
        assert_eq!((sound.codec.as_str(), sound.channels, sound.samples, sound.bitrate, sound.title.as_str()), ("MP3", Some(2), Some(44100), Some(128_000), "한국어"));
        // They do not say how their texts are written.
        let words = [chunk(b"INAM", &crate::novel::tests::encode(949, "봄 소풍\0")), chunk(b"IART", "홍길동\0..".as_bytes())].concat();
        let old = Movie::read(&chunk(b"RIFF", &[&b"AVI "[..], &header, &list(b"INFO", &words)].concat()), u64::MAX).unwrap();
        assert_eq!(old.tags, [("title", "봄 소풍"), ("artist", "홍길동")].map(|(name, value)| (name.to_string(), value.to_string())));
    }

    /// Files can say the same thing thousands of times, but nobody wants to see that, or to wait for it.
    #[test]
    fn nobody_sees_thousands_of_tracks() {
        let track = list(0x1654_AE6B, &[list(0xAE, &[element(0x73C5, &[1]), element(0x83, &[2]), element(0x86, b"A_AAC")])]);
        let speed = list(0x1254_C367, &[list(0x7373, &[list(0x63C0, &[element(0x63C5, &[1])]), list(0x67C8, &[element(0x45A3, b"BPS"), element(0x4487, b"128000")])])]);
        let matroska = [list(0x1A45_DFA3, &[]), list(0x1853_8067, &[track.repeat(9000), speed.repeat(9000)])].concat();
        let chunk = |kind: &[u8; 4], contents: &[u8]| [kind, &(contents.len() as u32).to_le_bytes()[..], contents].concat();
        let strl = chunk(b"LIST", &[&b"strl"[..], &chunk(b"strh", &[&b"txts"[..], &[0; 52]].concat())].concat());
        let avi = chunk(b"RIFF", &[&b"AVI "[..], &chunk(b"LIST", &[&b"hdrl"[..], &strl].concat()).repeat(9000)].concat());
        for file in [matroska, avi] {
            let movie = Movie::read(&file, u64::MAX).unwrap();
            assert_eq!((movie.tracks.len(), movie.tracks.iter().all(|track| track.bitrate == movie.tracks[0].bitrate)), (MOST, true), "{}", movie.format);
        }
        // Very long texts leave less room for others.
        let mut movie = Movie::default();
        for letter in ["a", "b", "c", "d", "e"] {
            movie.tag("comment", letter.repeat(LONGEST));
        }
        assert_eq!(movie.tags.iter().map(|(_, text)| &text[..1]).collect::<String>(), "abcd");
    }

    #[test]
    fn others_know_something_as_well() {
        let lines = [
            "0(eng): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1440x1080 [SAR 4:3 DAR 16:9], 4500 kb/s, 23.98 fps, 23.98 tbr, 16k tbn (default)",
            "1[0x101](kor): Audio: dts (DTS-HD MA) (DTS / 0x20535444), 48000 Hz, 5.1(side), s32p (24 bit), 3500 kb/s (default)",
            "2(und): Subtitle: hdmv_pgs_subtitle (pgssub), 1920x1080 (forced)",
            "3: Video: mjpeg (Baseline), yuvj444p(pc), 600x600, 90k tbr (attached pic)",
            "4: Video: hevc (Main 10), yuv420p10le(tv, bt2020nc/bt2020/smpte2084), 3840x2160, 25 fps",
            "5: Audio: wmav2 (a[1][0][0] / 0x0161), 44100 Hz, mono, fltp, 64 kb/s",
            "8: Video: av1 (libdav1d) (Main), yuv420p10le(tv), 96x64, 29.97 fps",
            "9: Audio: mp3 (mp3float) (U[0][0][0] / 0x0055), 44100 Hz, mono, fltp",
            "6: Data: bin_data (text / 0x74786574)",
            "nonsense",
        ];
        let tracks = from_ffmpeg(&lines.map(|line| (line.to_string(), "a title".to_string())));
        assert_eq!((tracks.len(), tracks[4].title.as_str()), (7, "a title"));
        assert_eq!([(tracks[5].codec.as_str(), tracks[5].profile.as_str()), (tracks[6].codec.as_str(), tracks[6].profile.as_str())], [("AV1", "Main"), ("MP3", "")]);
        let video = &tracks[0];
        assert_eq!((video.codec.as_str(), video.profile.as_str(), video.size, video.shown, video.bitrate), ("H.264", "High", Some((1440, 1080)), Some((1920, 1080)), Some(4_500_000)));
        assert_eq!((video.bits, video.chroma, video.colors.as_deref(), video.language.as_str(), video.is_default), (Some(8), "4:2:0", Some("BT.709"), "eng", true));
        assert!((video.rate.unwrap() - 24000.0 / 1001.0).abs() < 1e-9);
        let sound = &tracks[1];
        assert_eq!((sound.codec.as_str(), sound.profile.as_str(), sound.channels, sound.samples, sound.bitrate, sound.language.as_str()), ("DTS", "DTS-HD MA", Some(6), Some(48000), Some(3_500_000), "kor"));
        assert_eq!((tracks[2].codec.as_str(), tracks[2].language.as_str(), tracks[2].is_forced, tracks[2].size), ("PGS", "", true, None));
        assert_eq!((tracks[3].codec.as_str(), tracks[3].profile.as_str(), tracks[3].bits, tracks[3].colors.as_deref(), tracks[3].rate), ("HEVC", "Main 10", Some(10), Some("BT.2020 PQ (HDR)"), Some(25.0)));
        assert_eq!((tracks[4].codec.as_str(), tracks[4].profile.as_str(), tracks[4].channels), ("WMA", "", Some(1)));
        assert_eq!([23.98, 29.97, 59.94, 25.0, 12.5, 14.99, 119.88].map(|rate| format!("{:.3}", exact(rate))), ["23.976", "29.970", "59.940", "25.000", "12.500", "14.985", "119.880"]);

        // As Windows calls them.
        use windows::Win32::Media::MediaFoundation::*;
        let pictures = [MFVideoFormat_H264, MFVideoFormat_H264_ES, MFVideoFormat_HEVC, MFVideoFormat_HEVC_ES, MFVideoFormat_MP4V, MFVideoFormat_MPEG2, MFVideoFormat_WVC1, MFVideoFormat_Theora, MFVideoFormat_RGB32];
        assert_eq!(pictures.map(|id| by_windows(Kind::Video, id.to_u128())), ["H.264", "H.264", "HEVC", "HEVC", "MPEG-4", "MPEG-2", "VC-1", "Theora", "RGB"]);
        let sounds = [MFAudioFormat_AAC, MFAudioFormat_MP3, MFAudioFormat_WMAudioV8, MFAudioFormat_Dolby_AC3, MFAudioFormat_Dolby_DDPlus, MFAudioFormat_DTS_HD, MFAudioFormat_DTS_RAW, MFAudioFormat_Vorbis, MFAudioFormat_Opus, MFAudioFormat_PCM, MFAudioFormat_AMR_NB];
        assert_eq!(sounds.map(|id| by_windows(Kind::Sound, id.to_u128())), ["AAC", "MP3", "WMA", "AC-3", "E-AC-3", "DTS-HD", "DTS", "Vorbis", "Opus", "PCM", "AMR"]);
        assert_eq!(by_windows(Kind::Video, 7), "");
        // They only have to say what is missing.
        let mut movie = Movie { format: "MPEG-TS".into(), ..Default::default() };
        movie.complete(Movie { duration: Some(5.0), tracks: tracks.clone(), ..Default::default() });
        assert_eq!((movie.duration, movie.tracks.len(), movie.format.as_str()), (Some(5.0), 7, "MPEG-TS"));
        let mut movie = Movie { duration: Some(7.0), tracks: vec![Track { codec: "VP9".into(), ..Default::default() }], ..Default::default() };
        movie.complete(Movie { duration: Some(5.0), tracks, ..Default::default() });
        assert_eq!((movie.duration, movie.tracks.len(), movie.tracks[0].codec.as_str(), movie.tracks[0].rate.is_some()), (Some(7.0), 1, "VP9", true));
    }

    #[test]
    fn sound_says_how_it_is_packed() {
        let of = |data: &[u8]| {
            let mut track = Track { codec: "AAC".into(), channels: Some(2), ..Default::default() };
            aac(&mut track, data);
            (track.codec, track.profile, track.samples, track.channels)
        };
        assert_eq!(of(&[0x12, 0x10]), ("AAC".into(), "LC".into(), Some(44100), Some(2)));
        // The second rate is what comes out in the end.
        assert_eq!(of(&[0x2B, 0x92, 0x08, 0]), ("HE-AAC".into(), "".into(), Some(44100), Some(2)));
        assert_eq!(of(&[0xEB, 0x8A, 0x08, 0]), ("HE-AAC v2".into(), "".into(), Some(44100), Some(2)));
        assert_eq!(of(&[]), ("AAC".into(), "".into(), None, Some(2)));
        let mut track = Track::default();
        // 768 kbit/s with 5.1 channels, and two more in a stream of their own.
        dolby_digital(&mut track, &[0x18, 0, 0x20, 0x0F, 0x02, 0x02], true).unwrap();
        assert_eq!((track.channels, track.samples, track.bitrate), (Some(8), Some(48000), Some(768_000)));
        assert_eq!([(1, 0), (100, 41), (100, 40), (0, 0)].map(|(name, level)| leveled(if name == 1 { "Main" } else if name == 100 { "High" } else { "" }, level)), ["Main", "High@L4.1", "High@L4", ""]);
    }

    /// Only with ffmpeg on this computer, which makes these films and says what is in them.
    #[cfg(debug_assertions)]
    #[test]
    fn films_of_all_kinds_are_read_as_ffmpeg_reads_them() {
        use crate::ffmpeg::tests::{look_into_all, made_with};
        let Some(tool) = ffmpeg::find(None) else { return };
        let dir = crate::stream::tests::Folder::new("all-kinds");
        let tiny = dir.write("tiny.mp4", crate::media::tests::TINY);
        let kinds: [(&str, &[&str]); 13] = [
            ("h264.mp4", &["-c:v", "libx264", "-c:a", "aac", "-ac", "2"]),
            ("fragments.mp4", &["-c:v", "libx264", "-c:a", "eac3", "-ar", "48000", "-ac", "6", "-movflags", "frag_keyframe+empty_moov+delay_moov"]),
            ("hevc.mp4", &["-c:v", "libx265", "-x265-params", "pools=none:frame-threads=1", "-pix_fmt", "yuv420p10le", "-c:a", "ac3", "-ar", "48000", "-ac", "6"]),
            ("prores.mov", &["-c:v", "prores_ks", "-c:a", "pcm_s24le", "-ac", "2"]),
            ("mjpeg.mov", &["-c:v", "mjpeg", "-c:a", "alac"]),
            ("hevc.mkv", &["-c:v", "libx265", "-x265-params", "pools=none:frame-threads=1", "-pix_fmt", "yuv422p10le", "-c:a", "libopus", "-ar", "48000", "-ac", "2"]),
            ("av1.mkv", &["-c:v", "libsvtav1", "-svtav1-params", "lp=1", "-pix_fmt", "yuv420p10le", "-c:a", "flac", "-ar", "44100"]),
            ("mpeg2.mkv", &["-c:v", "mpeg2video", "-c:a", "dca", "-strict", "-2", "-ar", "48000", "-ac", "6"]),
            ("vp9.webm", &["-c:v", "libvpx-vp9", "-c:a", "libvorbis"]),
            ("vp8.webm", &["-c:v", "libvpx", "-c:a", "libopus", "-ar", "48000"]),
            ("xvid.avi", &["-c:v", "mpeg4", "-vtag", "XVID", "-c:a", "libmp3lame", "-ar", "44100"]),
            ("raw.avi", &["-c:v", "ffv1", "-c:a", "pcm_s16le"]),
            ("old.wmv", &["-c:v", "wmv2", "-c:a", "wmav2", "-ar", "44100", "-b:v", "300k"]),
        ];
        // Without help from many threads, which would only get in the way of other tests.
        let common = ["-threads", "1", "-vf", "fps=30000/1001", "-metadata", "title=도봉산", "-metadata:s:a:0", "language=kor"];
        // Not every ffmpeg knows how to make all of them.
        let paths: Vec<_> = kinds.iter().filter_map(|(name, how)| made_with(&tool, &tiny, &[&common[..], how].concat(), &dir.0.join(name))).collect();
        assert!(paths.len() > 3, "{paths:?}");
        let mut wrong = Vec::new();
        for (path, about) in paths.iter().zip(look_into_all(&tool, &paths)) {
            let name = path.file_name().unwrap().to_str().unwrap();
            let own = Movie::read(&std::fs::read(path).unwrap(), u64::MAX).unwrap();
            let others = from_ffmpeg(&about.tracks);
            let title = own.tags.iter().find(|(name, _)| name == "title").map(|(_, title)| title.as_str());
            // Films in pieces do not have to say at the beginning how long they are, or how fast. Nor does Windows Media.
            let is_long = own.duration.is_none() && name == "fragments.mp4" || (own.duration.unwrap_or(0.0) - about.duration.unwrap_or(0.0)).abs() < 0.06;
            if own.tracks.len() != 2 || others.len() != 2 || title != Some("도봉산") || !is_long {
                wrong.push(format!("{name}: {} {} {:?} {:?}", own.tracks.len(), others.len(), own.duration, about.duration));
            }
            for (own, other) in own.tracks.iter().zip(&others) {
                let rates = [own.rate, other.rate].map(|rate| rate.map(|rate| (rate * 100.0).round() as u32));
                // It has a name for all kinds of ProRes, and for all that come after DivX.
                let is_called = own.codec.starts_with(&other.codec) || own.codec == "Xvid" && other.codec == "MPEG-4";
                let is_as_fast = rates[0] == rates[1] || rates[0].is_none() && ["old.wmv", "fragments.mp4"].contains(&name);
                let is_same = is_called && own.size == other.size && own.shown == other.shown && is_as_fast && own.samples == other.samples && own.channels == other.channels;
                let has_same = own.bits.is_none_or(|bits| other.bits.is_none_or(|other| bits == other)) && (own.chroma.is_empty() || own.chroma == other.chroma);
                // "ko" and "kor" are the same. There is no place for it in the old kind of file.
                let languages = [own, other].map(|track| crate::subtitle::language(&track.language));
                let speaks = own.kind != Kind::Sound || languages[0] == languages[1] && languages[0].is_some() != name.ends_with("avi");
                let has_profile = own.profile.is_empty() || own.profile.starts_with(&other.profile) || other.profile == "Rext" && own.profile.starts_with("Main 4:2:2 10");
                if !is_same || !has_same || !speaks || !has_profile {
                    wrong.push(format!("{name}:\n   {own:?}\n   {other:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Whatever is wrong with a file, nobody has to wait for long, and nothing breaks.
    #[test]
    fn damaged_films_do_no_harm() {
        assert_eq!((Movie::read(&Vec::new(), u64::MAX), Movie::read(&vec![0; 400], u64::MAX)), (None, None));
        let packets: Vec<u8> = (0..400).map(|at| if at % 188 == 0 { 0x47 } else { 1 }).collect();
        assert_eq!(Movie::read(&packets, u64::MAX).unwrap().format, "MPEG-TS");
        let starts: [&[u8]; 3] = [b"\0\0\0\x14ftypisom\0\0\0\0\0\0\0\0", &[0x1A, 0x45, 0xDF, 0xA3, 0x80, 0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], b"RIFF\0\0\0\0AVI "];
        let kinds: [&[u8; 4]; 13] = [b"moov", b"trak", b"mdia", b"stbl", b"stsd", b"meta", b"ilst", b"udta", b"chpl", b"LIST", b"strl", b"\x16\x54\xAE\x6B", b"\x12\x54\xC3\x67"];
        // Some numbers that are not very random, but always the same.
        let mut seed = 7u32;
        let mut next = |most: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 8) % most
        };
        for round in 0..3000 {
            let mut file = starts[round % 3].to_vec();
            for _ in 0..next(40) {
                match next(3) {
                    0 => file.extend(next(200).to_be_bytes()),
                    1 => file.extend(kinds[next(13) as usize]),
                    _ => file.extend((0..next(30)).map(|_| next(256) as u8)),
                }
            }
            let _ = Movie::read(&file, u64::MAX);
        }
    }
}
