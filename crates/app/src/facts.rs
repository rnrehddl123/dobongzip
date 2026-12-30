//! Everything that is known about a picture or a film, in the words and in the order in which people want to read it. What the
//! files say comes from `imageinfo` and `filminfo`, and `factsview` shows it.

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};
use dz_engine::Control;

use crate::decode::{ImagingThread, LowestBits};
use crate::drawing::{self, is_drawing};
use crate::exif::{Exif, List, Value, COMMENT};
use crate::filminfo::{Kind, Movie, Track};
use crate::imageinfo::Found;
use crate::player::clock;
use crate::recipe::{self, Recipe};
use crate::store::{Reach, Store};
use crate::task::Task;
use crate::tree::{self, is_in_cloud, kind_of};
use crate::window::Waker;
use crate::{novel, shell, subtitle};

/// Between things that stand in one line.
const DOT: &str = "  ·  ";

/// Whatever goes beyond that was written by somebody who wants to do harm. Each of them is laid out as a whole, even if only its
/// beginning is to be seen.
const LONGEST_NAME: usize = 200;
const LONGEST_LINE: usize = 400;

/// Of something longer only the beginning.
fn beginning(text: String, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    pub name: String,
    pub value: String,
    /// Too long to stand beside its name.
    pub is_text: bool,
}

impl Fact {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Fact {
        Fact { name: beginning(name.into(), LONGEST_NAME), value: value.into(), is_text: false }
    }

    fn text(name: impl Into<String>, value: impl Into<String>) -> Fact {
        Fact { is_text: true, ..Fact::new(name, value) }
    }
}

/// Facts that belong together.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub title: String,
    pub facts: Vec<Fact>,
    /// What others can read, if that is something else than its facts one below the other.
    own_text: Option<String>,
    /// Only for programs. Nobody wants to have it among everything else.
    pub is_raw: bool,
}

impl Section {
    /// `None` if there is nothing to be said.
    pub fn new(title: impl Into<String>, facts: Vec<Fact>) -> Option<Section> {
        let facts: Vec<Fact> = facts.into_iter().filter(|fact| !fact.value.trim().is_empty()).collect();
        (!facts.is_empty()).then(|| Section { title: title.into(), facts, own_text: None, is_raw: false })
    }

    /// As it is copied.
    pub fn text(&self) -> String {
        let line = |fact: &Fact| if fact.is_text { format!("{}:\n{}", fact.name, fact.value) } else { format!("{}: {}", fact.name, fact.value) };
        self.own_text.clone().unwrap_or_else(|| self.facts.iter().map(line).collect::<Vec<_>>().join("\n"))
    }
}

/// One line of the short version.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// What it is about, if that is not clear by itself.
    pub label: &'static str,
    pub text: String,
    /// It may go on in so many lines.
    pub most: u32,
    /// Not as important as the others.
    pub is_quiet: bool,
}

impl Line {
    pub fn new(label: &'static str, parts: impl IntoIterator<Item = String>) -> Option<Line> {
        let text = parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(DOT);
        (!text.is_empty()).then(|| Line { label, text: beginning(text, LONGEST_LINE), most: 1, is_quiet: false })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub name: String,
    pub brief: Vec<Line>,
    pub sections: Vec<Section>,
}

impl Facts {
    /// Everything that people can read.
    pub fn text(&self) -> String {
        let sections = self.sections.iter().filter(|section| !section.is_raw).map(|section| format!("[{}]\n{}", section.title, section.text()));
        sections.collect::<Vec<_>>().join("\n\n")
    }
}

/// "3.4 MB (3,565,158바이트)"
pub fn exact_size(bytes: u64) -> String {
    if bytes < 1024 { format_size(bytes) } else { trf!("{} ({}바이트)", "{} ({} bytes)", format_size(bytes), format_count(bytes)) }
}

/// The last part of a name that may have folders in front.
pub fn short_name(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

fn ending_of(name: &str) -> String {
    let name = short_name(name);
    name.rsplit_once('.').map(|(_, ending)| ending.to_ascii_lowercase()).unwrap_or_default()
}

// ---- pictures ----

/// What the viewer knows without looking into the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picture {
    /// Also with the folders that it lies in within an archive.
    pub name: String,
    /// The folder, or the archive.
    pub place: PathBuf,
    pub in_archive: bool,
    pub bytes: u64,
    /// Standing upright. It may take a while until that is known.
    pub pixels: Option<(u32, u32)>,
}

/// What the file itself says.
#[derive(Clone, Debug, Default)]
pub struct Known {
    found: Found,
    recipe: Option<Recipe>,
    /// When it was written, as others show it.
    modified: String,
}

/// The raw data of cameras. Its beginning looks like something else.
const RAW: [&str; 8] = ["cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "raf"];

/// Endings that go with what is in the file.
const ENDINGS: &[(&str, &str)] = &[
    ("PNG", "png"),
    ("JPEG", "jpg jpeg jpe jfif"),
    ("WebP", "webp"),
    ("GIF", "gif"),
    ("BMP", "bmp dib"),
    ("TIFF", "tif tiff"),
    ("HEIC", "heic heif hif"),
    ("AVIF", "avif"),
    ("JPEG XL", "jxl"),
    ("JPEG 2000", "jp2"),
    ("JPEG XR", "jxr wdp"),
    ("PSD", "psd"),
    ("PSB", "psb"),
    ("TGA", "tga"),
    ("OpenEXR", "exr"),
    ("Radiance HDR", "hdr"),
    ("QOI", "qoi"),
    ("PPM", "ppm"),
    ("PGM", "pgm"),
    ("PBM", "pbm"),
    ("SVG", "svg svgz"),
    ("CR3", "cr3"),
    ("MP4", "mp4 m4v mov 3gp 3g2 f4v m4a"),
    ("QuickTime", "mov qt mp4 m4v m4a"),
    ("3GP", "3gp 3g2 mp4"),
    ("Matroska", "mkv mk3d"),
    ("WebM", "webm mkv"),
    ("AVI", "avi divx"),
    ("Windows Media", "wmv asf wma"),
    ("Flash Video", "flv f4v"),
    ("Ogg", "ogv ogg ogm opus"),
    ("RealMedia", "rm rmvb"),
    ("MPEG-PS", "mpg mpeg vob mpe m2p dat"),
    ("MPEG-TS", "ts tp trp m2ts mts mpg mpeg"),
    ("M2TS", "m2ts mts ts"),
];

/// "JPEG", and what is wrong with the name of the file if it says something else.
fn format_of(name: &str, format: &str) -> String {
    let ending = ending_of(name);
    if RAW.contains(&ending.as_str()) {
        return format!("{} (RAW)", ending.to_uppercase());
    }
    let is_right = ENDINGS.iter().any(|(own, endings)| *own == format && endings.split(' ').any(|own| own == ending));
    match format {
        "" => ending.to_uppercase(),
        _ if is_right || ending.is_empty() => format.to_string(),
        _ => trf!("{format} (확장자는 {ending})", "{format} (named .{ending})"),
    }
}

/// What HEIC files and their relatives say first about themselves. Films begin in the same way, but with other names.
const HEIF: [&[u8]; 14] = [b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs", b"mif1", b"mif2", b"msf1", b"miaf", b"avci", b"avcs"];

/// The name of a picture, with an ending that goes with what is in it, because everything else here goes by the ending. `None` if it is
/// no picture.
pub fn rightly_named(name: &str, data: &[u8]) -> Option<String> {
    let ending = ending_of(name);
    // All of them say at their beginning what they are.
    let head = &data[..data.len().min(4 << 10)];
    let is_packed = data.starts_with(&[0x1F, 0x8B]);
    let endings = match Found::read(head).format {
        // Of what is packed, a part says nothing.
        _ if is_packed => drawing::unpacked(data).is_some_and(|data| is_drawing(&data)).then_some("svgz")?,
        // Everything that is made like a film and not known by its name is called that.
        "HEIC" if !head.get(8..12).is_some_and(|name| HEIF.contains(&name)) => return None,
        "" if ending == "ico" && head.starts_with(&[0, 0, 1, 0]) => "ico",
        "" if is_drawing(data) => "svg",
        format => ENDINGS.iter().find(|(own, _)| *own == format)?.1,
    };
    let own = short_name(name);
    let folders = &name[..name.len() - own.len()];
    // Anything else behind a dot belongs to the name. Without a letter in front, nobody else would take ".png" for an ending.
    let title = own.rsplit_once('.').filter(|_| kind_of(&format!("a.{ending}")) == tree::Kind::Image).map_or(own, |(title, _)| title);
    let is_right = endings.split(' ').any(|own| own == ending);
    let ending = if is_right { &own[title.len()..] } else { &format!(".{}", endings.split(' ').next()?) };
    // Nothing but dots is no name.
    let title = if title.trim_matches(['.', ' ']).is_empty() { tr("사진", "Picture") } else { title };
    Some(format!("{folders}{title}{ending}"))
}

/// "4032 × 3024 (12.2 MP)"
fn pixels((width, height): (u32, u32)) -> String {
    let millions = width as f64 * height as f64 / 1e6;
    if millions < 0.1 { format!("{width} × {height}") } else { format!("{width} × {height} ({millions:.1} MP)") }
}

/// "3.4초"
pub fn seconds(seconds: f64) -> String {
    let text = format!("{seconds:.1}");
    let text = text.trim_end_matches(".0");
    trf!("{text}초", "{text} s")
}

/// Longer than anybody would read beside its name.
fn is_long(value: &str) -> bool {
    value.len() > 300 || value.trim().contains('\n')
}

impl Known {
    /// `beside` is what stands in a file with the same name for texts, where some programs write what they were told.
    pub fn read(data: &[u8], beside: Option<&str>, modified: String) -> Known {
        // Whoever has unpacked all of it gives us all of it.
        let data = &data[..data.len().min(LONGEST as usize)];
        let mut found = Found::read(data);
        found.profile = found.profile.map(|name| beginning(name, LONGEST_NAME));
        let in_xmp = || ["exif:UserComment", "dc:description"].iter().find_map(|name| recipe::read_comment(found.property(name)?));
        let anywhere = || found.texts.iter().find_map(|(_, text)| recipe::read_beside(text));
        let own = recipe::read(&found.texts, found.exif.as_ref());
        let mut recipe = own.or_else(in_xmp).or_else(anywhere).or_else(|| recipe::read_beside(beside?));
        if recipe.is_none() && ["PNG", "WebP"].contains(&found.format) {
            // Colors are only what they were in PNG files, but the transparency mostly is in the others as well.
            let bits = LowestBits::of(data).ok().filter(|bits| bits.is_transparent || found.format == "PNG");
            if let Some(texts) = bits.and_then(|bits| recipe::hidden(&bits)) {
                recipe = recipe::read(&texts, None);
                found.texts.extend(texts);
            }
        }
        Known { found, recipe, modified }
    }

    /// How much room it takes, more or less.
    fn weight(&self) -> usize {
        let notes = self.found.exif.iter().flat_map(|exif| &exif.notes).map(|note| match &note.value {
            Value::Text(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            _ => 0,
        });
        let texts = self.found.texts.iter().chain(&self.found.xmp).map(|(name, text)| name.len() + text.len());
        // What was asked for stands there once more in pieces.
        let recipe = self.recipe.iter().map(|recipe| 2 * recipe.text.len());
        notes.chain(texts).chain(recipe).sum()
    }

    fn about_file(&self, picture: &Picture) -> Vec<Fact> {
        let found = &self.found;
        let size = picture.pixels.or(found.size());
        let folder = if picture.in_archive { tr("압축파일", "Archive") } else { tr("폴더", "Folder") };
        let animation = found.frames.map(|(count, time)| if time > 0.0 { trf!("{}장{DOT}{}", "{} frames{DOT}{}", count, seconds(time)) } else { trf!("{}장", "{} frames", count) });
        let signature = found.signature.as_ref().map(|who| if who.is_empty() { "C2PA".to_string() } else { format!("C2PA ({who})") });
        let all = [
            (tr("이름", "Name"), Some(picture.name.clone())),
            (folder, Some(picture.place.to_string_lossy().into_owned())),
            (tr("형식", "Format"), Some(format_of(&picture.name, found.format))),
            (tr("크기", "Dimensions"), size.map(pixels)),
            (tr("용량", "File size"), Some(picture.bytes).filter(|bytes| *bytes > 0).map(exact_size)),
            (tr("수정한 날짜", "Modified"), Some(self.modified.clone())),
            (tr("색상", "Colors"), Some(found.colors.join(", "))),
            (tr("색 프로파일", "Color profile"), found.profile.clone()),
            (tr("인쇄 해상도", "Print resolution"), found.density.map(|density| format!("{density} dpi"))),
            (tr("애니메이션", "Animation"), animation),
            (tr("출처 증명", "Content credentials"), signature),
        ];
        all.into_iter().filter_map(|(name, value)| Some(Fact::new(name, value?))).collect()
    }

    /// What people have written about it. That may stand in any of three places.
    fn description(&self) -> Vec<Fact> {
        const PLACES: [(Text, &str, &str); 8] = [
            (Text("제목", "Title"), "dc:title", "Title"),
            (Text("설명", "Description"), "dc:description", "Description"),
            (Text("메모", "Comment"), "exif:UserComment", "Comment"),
            (Text("태그", "Keywords"), "dc:subject", "Keywords"),
            (Text("별점", "Rating"), "xmp:Rating", "Rating"),
            (Text("만든 사람", "Author"), "dc:creator", "Author"),
            (Text("저작권", "Copyright"), "dc:rights", "Copyright"),
            (Text("프로그램", "Software"), "xmp:CreatorTool", "Software"),
        ];
        let found = &self.found;
        let own = found.exif.as_ref().map(Exif::about_picture).unwrap_or_default();
        let one = |(name, property, text): &(Text, &str, &str)| {
            let noted = || own.iter().find(|(own, _)| *own == name.get()).map(|(_, value)| value.clone());
            let comment = || found.exif.as_ref().filter(|_| *text == "Comment")?.text(List::Photo, COMMENT);
            let stars = |value: &str| if *text == "Rating" { value.parse().ok().filter(|n| (1..=5).contains(n)).map(|n| "★".repeat(n)) } else { Some(value.to_string()) };
            let written = || found.texts.iter().find(|(own, _)| own == text).map(|(_, value)| value.clone());
            let value = noted().or_else(comment).or_else(|| stars(found.property(property)?)).or_else(written)?;
            // That is what the recipe was read from.
            let is_recipe = self.recipe.as_ref().is_some_and(|recipe| is_long(&value) || value.starts_with('{') || value.trim() == recipe.prompt || value.contains("Steps: "));
            (!is_recipe).then(|| if is_long(&value) { Fact::text(name.get(), value.trim()) } else { Fact::new(name.get(), value.trim()) })
        };
        let mut all: Vec<Fact> = PLACES.iter().filter_map(one).collect();
        // Windows writes the title into the description as well.
        all.dedup_by(|next, last| next.value == last.value);
        all
    }

    /// Every single thing that the file says, with the names that it has there: short ones, and those that need room.
    fn everything(&self) -> (Vec<Fact>, Vec<Fact>) {
        let found = &self.found;
        let notes = found.exif.as_ref().map(Exif::all).unwrap_or_default().into_iter().map(|(name, value)| (name.to_string(), value));
        let all = notes.chain(found.xmp.iter().cloned()).chain(found.texts.iter().cloned());
        let (long, short): (Vec<_>, Vec<_>) = all.partition(|(_, value)| is_long(value));
        // What the recipe has kept as it was written can be copied there.
        let is_new = |text: &str| self.recipe.as_ref().is_none_or(|recipe| recipe.text != text.trim());
        let short = short.into_iter().map(|(name, value)| Fact::new(name, value)).collect();
        (short, long.into_iter().filter(|(_, text)| is_new(text)).map(|(name, text)| Fact::text(name, text)).collect())
    }
}

fn about_recipe(recipe: &Recipe) -> Option<Section> {
    let mut facts = vec![
        Fact::text(tr("프롬프트", "Prompt"), recipe.prompt.clone()),
        Fact::text(tr("네거티브 프롬프트", "Negative prompt"), recipe.negative.clone()),
        Fact::new(tr("만든 도구", "Made with"), recipe.tool.clone()),
    ];
    facts.extend(recipe.settings.iter().map(|(name, value)| Fact::new(recipe::label(name), value.clone())));
    facts.extend(recipe.others.iter().map(|(name, value)| if is_long(value) { Fact::text(recipe::label(name), value.clone()) } else { Fact::new(recipe::label(name), value.clone()) }));
    Section::new(tr("생성 정보", "Generation data"), facts).map(|section| Section { own_text: Some(recipe.text.clone()).filter(|text| !text.is_empty()), ..section })
}

impl Facts {
    /// As long as nobody has looked into the file, that is only what everybody can see.
    pub fn of_picture(picture: &Picture, known: Option<&Known>) -> Facts {
        let nothing = Known::default();
        let known = known.unwrap_or(&nothing);
        let (exif, recipe) = (known.found.exif.as_ref(), known.recipe.as_ref());
        let photo = exif.map(Exif::about_photo).unwrap_or_default();
        let (short, long) = known.everything();
        let facts = |list: Vec<(&'static str, String)>| list.into_iter().map(|(name, value)| Fact::new(name, value)).collect();
        let sections = [
            recipe.and_then(about_recipe),
            Section::new(tr("촬영 정보", "Camera"), facts(photo.clone())),
            Section::new(tr("설명", "Description"), known.description()),
            Section::new(tr("파일", "File"), known.about_file(picture)),
            Section::new(tr("모든 태그", "All tags"), short),
            Section::new(tr("원본 데이터", "Raw data"), long).map(|section| Section { is_raw: true, ..section }),
        ];

        let size = picture.pixels.or(known.found.size()).map(pixels);
        let bytes = Some(picture.bytes).filter(|bytes| *bytes > 0).map(format_size);
        let is_photo = !photo.is_empty();
        let date = exif.filter(|_| is_photo).and_then(Exif::taken).unwrap_or(known.modified.clone());
        let camera = exif.and_then(Exif::camera);
        // The lens of a phone has the name of the phone in it.
        let lens = exif.and_then(Exif::lens).filter(|lens| !exif.and_then(|exif| exif.text(List::Picture, crate::exif::MODEL)).is_some_and(|model| lens.contains(&model)));
        let shot = exif.map(|exif| [exif.exposure(), exif.aperture(), exif.sensitivity().map(|iso| format!("ISO {iso}")), exif.length().map(|(length, _)| length)]);
        let words = recipe.map(|recipe| if recipe.prompt.is_empty() { String::new() } else { recipe.prompt.split_whitespace().collect::<Vec<_>>().join(" ") });
        let brief = [
            Line::new("", [Some(format_of(&picture.name, known.found.format)), size, bytes].into_iter().flatten()),
            Line::new("", [date]),
            Line::new("", [camera, lens].into_iter().flatten()),
            shot.and_then(|shot| Line::new("", shot.into_iter().flatten())),
            recipe.and_then(|recipe| Line::new("", [Some(recipe.tool.clone()), recipe.get("Model").map(str::to_string)].into_iter().flatten())),
            recipe.and_then(|recipe| Line::new("", [recipe.in_short()])),
            words.and_then(|words| Line::new("", [words])).map(|line| Line { most: 3, is_quiet: true, ..line }),
        ];
        Facts { name: short_name(&picture.name).to_string(), brief: brief.into_iter().flatten().collect(), sections: sections.into_iter().flatten().collect() }
    }
}

// ---- films ----

/// What the player knows without looking into the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Film {
    pub name: String,
    /// The folder, or the archive.
    pub place: PathBuf,
    pub in_archive: bool,
    pub bytes: u64,
    pub pixels: Option<(u32, u32)>,
    pub duration: Option<f64>,
    /// Who turns it into pictures and sound.
    pub player: &'static str,
    /// Subtitles that do not lie in the film: what can be read there, and in which file.
    pub beside: Vec<(String, String)>,
}

/// Without zeros that say nothing.
fn decimal(number: f64, digits: usize) -> String {
    let text = format!("{number:.digits$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text }
}

/// "5.3 Mbps"
fn speed(bits: u64) -> String {
    match bits as f64 / 1000.0 {
        kilo if kilo < 1000.0 => format!("{kilo:.0} kbps"),
        kilo if kilo < 100_000.0 => format!("{:.1} Mbps", kilo / 1000.0),
        kilo => format!("{:.0} Mbps", kilo / 1000.0),
    }
}

pub fn channels(count: u32) -> String {
    match count {
        1 => tr("모노", "Mono").to_string(),
        2 => tr("스테레오", "Stereo").to_string(),
        6 => "5.1".to_string(),
        7 => "6.1".to_string(),
        8 => "7.1".to_string(),
        _ => trf!("{count}채널", "{count} channels"),
    }
}

/// Everybody knows some of them by their names. The others stay as they are written in the file.
pub fn language(code: &str) -> String {
    subtitle::language(code).map_or_else(|| code.to_string(), |known| subtitle::called(known).to_string())
}

/// "+37.6987+127.0154+640/" is meant for programs. People want to find it on a map.
fn place_of(text: &str) -> Option<String> {
    let sign = |from: usize| Some(from + text.get(from..)?.find(['+', '-', '/'])?);
    let (first, second) = (sign(1)?, sign(sign(1)? + 1).unwrap_or(text.len()));
    let [height, side] = [&text[..first], &text[first..second]].map(|part| part.parse::<f64>().ok());
    // With more digits in front, they would be minutes.
    let (height, side) = (height.filter(|n| n.abs() <= 90.0)?, side.filter(|n| n.abs() <= 180.0)?);
    Some(format!("{}, {}", decimal(height, 6), decimal(side, 6)))
}

fn called(tag: &str) -> &str {
    match tag {
        "title" => tr("제목", "Title"),
        "artist" => tr("아티스트", "Artist"),
        "album" => tr("앨범", "Album"),
        "genre" => tr("장르", "Genre"),
        "date" => tr("날짜", "Date"),
        "comment" => tr("메모", "Comment"),
        "description" => tr("설명", "Description"),
        "copyright" => tr("저작권", "Copyright"),
        "encoder" => tr("프로그램", "Software"),
        "make" => tr("제조사", "Make"),
        "model" => tr("기종", "Model"),
        "location" | "location.ISO6709" => tr("위치", "Location"),
        other => other,
    }
}

impl Track {
    /// "H.264 High@L4.1"
    fn packed(&self) -> String {
        // "DTS-HD MA" says already that it is DTS.
        if self.profile.contains(&self.codec) { self.profile.clone() } else { format!("{} {}", self.codec, self.profile).trim().to_string() }
    }

    /// As somebody sees it.
    fn upright(&self) -> Option<(u32, u32)> {
        self.shown.or(self.size).map(|(w, h)| if self.turn.is_multiple_of(180) { (w, h) } else { (h, w) })
    }

    fn flags(&self, has_others: bool) -> String {
        let all = [(self.is_default && has_others, tr("기본", "Default")), (self.is_forced, tr("강제", "Forced"))];
        all.into_iter().filter(|(is_so, _)| *is_so).map(|(_, name)| name).collect::<Vec<_>>().join(", ")
    }

    fn depth(&self) -> String {
        let bits = self.bits.map(|bits| trf!("{bits}비트", "{bits}-bit"));
        [bits.as_deref(), Some(self.chroma)].into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(", ")
    }

    fn all_colors(&self) -> String {
        [self.colors.as_deref().unwrap_or_default(), &self.vision].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(", ")
    }

    /// What everybody asks for first.
    fn in_short(&self) -> Vec<String> {
        let bitrate = self.bitrate.map(speed);
        let parts = match self.kind {
            Kind::Video => {
                // Everybody else has eight, and the usual colors.
                let bits = self.bits.filter(|bits| *bits > 8).map(|bits| trf!("{bits}비트", "{bits}-bit"));
                let colors = Some(self.all_colors()).filter(|colors| colors.contains("HDR") || !self.vision.is_empty());
                [Some(self.packed()), self.upright().map(pixels_only), self.rate.map(frames), bits, colors, bitrate]
            }
            Kind::Sound => [Some(language(&self.language)), Some(self.packed()), self.channels.map(channels), self.samples.map(tones), bitrate, None],
            Kind::Subtitles => {
                let name = if self.language.is_empty() { self.title.clone() } else { language(&self.language) };
                [Some(if name.is_empty() { self.codec.clone() } else if self.codec.is_empty() { name } else { format!("{name} ({})", self.codec) }), None, None, None, None, None]
            }
        };
        parts.into_iter().flatten().collect()
    }

    fn facts(&self, has_others: bool) -> Vec<Fact> {
        let all = [
            (tr("제목", "Title"), Some(self.title.clone())),
            (tr("언어", "Language"), Some(language(&self.language))),
            (tr("코덱", "Codec"), Some(self.codec.clone())),
            (tr("프로파일", "Profile"), Some(self.profile.clone())),
            (tr("크기", "Dimensions"), self.size.map(pixels_only)),
            (tr("보이는 크기", "Shown as"), self.upright().filter(|size| Some(*size) != self.size).map(pixels_only)),
            (tr("회전", "Rotation"), Some(self.turn).filter(|turn| *turn > 0).map(|turn| format!("{turn}°"))),
            (tr("프레임 속도", "Frame rate"), self.rate.map(frames)),
            (tr("채널", "Channels"), self.channels.map(channels)),
            (tr("샘플레이트", "Sample rate"), self.samples.map(tones)),
            (tr("비트 심도", "Bit depth"), Some(self.depth())),
            (tr("색 공간", "Color space"), Some(self.all_colors())),
            (tr("비트레이트", "Bitrate"), self.bitrate.map(speed)),
            (tr("표시", "Flags"), Some(self.flags(has_others))),
        ];
        all.into_iter().filter_map(|(name, value)| Some(Fact::new(name, value?))).collect()
    }
}

fn pixels_only((width, height): (u32, u32)) -> String {
    format!("{width} × {height}")
}

/// "23.976 fps"
fn frames(rate: f64) -> String {
    format!("{} fps", decimal(rate, 3))
}

/// "44.1 kHz"
fn tones(samples: u32) -> String {
    format!("{} kHz", decimal(samples as f64 / 1000.0, 3))
}

/// More of them than anybody wants to have in front of a film.
fn some_of(mut all: Vec<String>, most: usize) -> Vec<String> {
    let left = all.len().saturating_sub(most);
    if left > 0 {
        all.truncate(most);
        all.push(trf!("외 {left}개", "{left} more"));
    }
    all
}

fn about_tags(tags: &[(String, String)], has_recipe: bool) -> (Vec<Fact>, Vec<Fact>) {
    let (mut short, mut raw): (Vec<Fact>, Vec<Fact>) = (Vec::new(), Vec::new());
    for (name, value) in tags {
        let is_for_programs = value.starts_with('{') || has_recipe && matches!(name.as_str(), "prompt" | "workflow" | "parameters");
        let value = if name.starts_with("location") { place_of(value) } else { None }.unwrap_or(value.clone());
        let fact = match (is_for_programs, is_long(&value)) {
            (true, _) => Fact::text(name, value),
            (false, true) => Fact::text(called(name), value.trim()),
            (false, false) => Fact::new(called(name), value),
        };
        let list = if is_for_programs { &mut raw } else { &mut short };
        // Phones say where they were in two ways.
        if !list.contains(&fact) {
            list.push(fact);
        }
    }
    (short, raw)
}

/// What there is to be heard, in one line: "FLAC  ·  44.1 kHz  ·  912 kbps  ·  스테레오". `None` as long as nobody knows.
pub fn about_sound(movie: &Movie, bytes: u64, duration: Option<f64>) -> Option<String> {
    let track = movie.of(Kind::Sound).next()?;
    // Where nobody says how much there is for each second, everything together says it well enough.
    let whole = || duration.or(movie.duration).filter(|seconds| *seconds > 0.0 && bytes > 0).map(|seconds| (bytes as f64 * 8.0 / seconds) as u64);
    let is_alone = movie.tracks.len() == 1;
    let bitrate = track.bitrate.or_else(|| whole().filter(|_| is_alone));
    let parts = [Some(track.packed()), track.samples.map(tones), bitrate.map(speed), track.channels.map(channels)];
    Line::new("", parts.into_iter().flatten()).map(|line| line.text)
}

impl Facts {
    /// As long as nobody has looked into the file, that is only what the player knows.
    pub fn of_film(film: &Film, movie: Option<&Movie>) -> Facts {
        let nothing = Movie::default();
        let movie = movie.unwrap_or(&nothing);
        let duration = film.duration.or(movie.duration).filter(|seconds| *seconds > 0.0);
        let length = duration.map(|seconds| clock(seconds, seconds));
        let bytes = Some(film.bytes).filter(|bytes| *bytes > 0);
        let bitrate = bytes.zip(duration).map(|(bytes, seconds)| speed((bytes as f64 * 8.0 / seconds) as u64));
        let format = format_of(&film.name, &movie.format);
        let recipe = recipe::read_film(&movie.tags);
        let (tags, raw) = about_tags(&movie.tags, recipe.is_some());

        let file = [
            (tr("이름", "Name"), Some(film.name.clone())),
            (if film.in_archive { tr("압축파일", "Archive") } else { tr("폴더", "Folder") }, Some(film.place.to_string_lossy().into_owned())),
            (tr("형식", "Format"), Some(format.clone())),
            (tr("길이", "Duration"), length.clone()),
            (tr("용량", "File size"), bytes.map(exact_size)),
            (tr("전체 비트레이트", "Overall bitrate"), bitrate.clone()),
            (tr("만든 날짜", "Created"), movie.made.map(shell::format_time)),
            (tr("수정한 날짜", "Modified"), Some(movie.modified.clone())),
            (tr("챕터", "Chapters"), Some(movie.chapters).filter(|count| *count > 0).map(|count| trf!("{count}개", "{count}"))),
            (tr("재생", "Played by"), Some(film.player.to_string())),
        ];
        let mut sections = vec![recipe.as_ref().and_then(about_recipe), Section::new(tr("파일", "File"), file.into_iter().filter_map(|(name, value)| Some(Fact::new(name, value?))).collect())];
        for (kind, title) in [(Kind::Video, tr("영상", "Video")), (Kind::Sound, tr("음성", "Audio"))] {
            let tracks: Vec<&Track> = movie.of(kind).collect();
            let has_others = tracks.iter().any(|track| !track.is_default);
            for (i, track) in tracks.iter().enumerate() {
                let title = if tracks.len() > 1 { format!("{title} {}", i + 1) } else { title.to_string() };
                sections.push(Section::new(title, track.facts(has_others)));
            }
        }
        let texts: Vec<&Track> = movie.of(Kind::Subtitles).collect();
        let has_others = texts.iter().any(|track| !track.is_default);
        let inside = texts.iter().enumerate().map(|(i, track)| {
            let parts = [language(&track.language), track.title.clone(), track.codec.clone(), track.flags(has_others)];
            Fact::new(trf!("트랙 {}", "Track {}", i + 1), parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(DOT))
        });
        let beside = film.beside.iter().map(|(label, file)| Fact::new(tr("파일", "File"), format!("{file}{DOT}{label}")));
        sections.push(Section::new(tr("자막", "Subtitles"), inside.chain(beside).collect()));
        sections.push(Section::new(tr("태그", "Tags"), tags));
        sections.push(Section::new(tr("원본 데이터", "Raw data"), raw).map(|section| Section { is_raw: true, ..section }));

        // Long ones may go on in a second line.
        let line = |label: &'static str, parts: Vec<String>| Line::new(label, parts).map(|line| Line { most: 2, ..line });
        let mut brief = vec![line(tr("파일", "File"), [Some(format), length, bytes.map(format_size), bitrate].into_iter().flatten().collect())];
        let pictures = movie.of(Kind::Video).next().map(Track::in_short).or_else(|| Some(vec![pixels_only(film.pixels?)]));
        brief.push(pictures.and_then(|parts| line(tr("영상", "Video"), parts)));
        const MOST: usize = 3;
        let sounds: Vec<Vec<String>> = movie.of(Kind::Sound).map(Track::in_short).collect();
        for (i, parts) in sounds.iter().take(MOST).enumerate() {
            let mut parts = parts.clone();
            if i + 1 == MOST && sounds.len() > MOST {
                parts.push(trf!("외 {}개", "{} more", sounds.len() - MOST));
            }
            brief.push(line(if i == 0 { tr("음성", "Audio") } else { "" }, parts));
        }
        let beside = film.beside.iter().map(|(label, file)| format!("{label} ({})", ending_of(file).to_uppercase()));
        let texts: Vec<String> = texts.iter().flat_map(|track| track.in_short()).chain(beside).collect();
        brief.push(line(tr("자막", "Subtitles"), some_of(texts, 5)));
        if film.player != "Windows" {
            brief.push(line(tr("재생", "Played by"), vec![film.player.to_string()]));
        }
        if let Some(recipe) = &recipe {
            brief.push(line(tr("생성", "Made with"), [Some(recipe.tool.clone()), recipe.get("Model").map(str::to_string), Some(recipe.in_short())].into_iter().flatten().collect()));
        }
        Facts { name: short_name(&film.name).to_string(), brief: brief.into_iter().flatten().collect(), sections: sections.into_iter().flatten().collect() }
    }
}

// ---- reading in the background ----

/// Looks into pictures while somebody goes through them, one after the other.
pub struct Reader {
    store: Arc<Store>,
    waker: Waker,
    /// Those that were looked at last are at the end.
    known: Vec<(u32, Known)>,
    /// Those in the cloud that did not arrive although somebody looks at them. They are left alone until that changes.
    failed: Vec<u32>,
    task: Option<(Wish, Task<Option<Known>>, Arc<Control>)>,
}

/// One of the pictures that somebody wants to know about.
#[derive(Clone, Debug)]
pub struct Wish {
    pub id: u32,
    pub bytes: u64,
    /// If it is a file of its own.
    pub path: Option<PathBuf>,
    /// Whoever goes on is not going to need it for all of those next to it.
    pub reach: Reach,
}

/// Of files that are larger than this only the beginning is read. Nearly all of them say everything there.
const LONGEST: u64 = 64 << 20;
/// Nobody writes more about one picture.
const LONGEST_TEXT: u64 = 1 << 20;

/// The text in a file that differs only in its ending, unless it would have to be downloaded for that.
fn text_beside(path: &Path) -> Option<String> {
    let file = path.with_extension("txt");
    let is_short = file.metadata().is_ok_and(|about| about.is_file() && about.len() <= LONGEST_TEXT && !is_in_cloud(about.file_attributes()));
    is_short.then(|| std::fs::read(file).ok()).flatten().map(|data| novel::text_of(&data).0)
}

impl Reader {
    /// Enough to go back a few steps without waiting.
    const MOST: usize = 32;
    /// Those that say very much leave less room for others.
    const ROOM: usize = 64 << 20;

    pub fn new(store: Arc<Store>, waker: Waker) -> Reader {
        Reader { store, waker, known: Vec::new(), failed: Vec::new(), task: None }
    }

    pub fn get(&self, id: u32) -> Option<&Known> {
        self.known.iter().find(|(own, _)| *own == id).map(|(_, known)| known)
    }

    /// The most urgent one comes first. Whatever is not wanted any more is left alone.
    pub fn want(&mut self, wishes: &[Wish]) {
        if let Some((id, reach, result)) = self.task.as_ref().and_then(|(wish, task, _)| Some((wish.id, wish.reach, task.poll()?))) {
            self.task = None;
            let found = result.ok().flatten();
            // Nothing is known about one that cannot be read, and that does not change by asking again. One that has gone to the
            // cloud can be read as soon as somebody looks at it, unless that is what has just failed.
            if found.is_some() || !self.store.is_in_cloud(id) {
                self.known.push((id, found.unwrap_or_default()));
            } else if reach == Reach::Anywhere {
                self.failed.push(id);
            }
            let is_full = |known: &[(u32, Known)]| known.len() > Reader::MOST || known.iter().map(|(_, known)| known.weight()).sum::<usize>() > Reader::ROOM;
            while is_full(&self.known) {
                // Those that somebody wants to see would have to be read again right away.
                let Some(at) = self.known.iter().position(|(id, _)| !wishes.iter().any(|wish| wish.id == *id)) else { break };
                self.known.remove(at);
            }
        }
        // Whoever comes back to one gets another try, and so does one that somebody else was able to read in the meantime.
        let store = &self.store;
        self.failed.retain(|id| store.is_in_cloud(*id) && wishes.iter().any(|wish| wish.id == *id && wish.reach == Reach::Anywhere));
        if let Some((_, _, control)) = self.task.as_ref().filter(|(own, ..)| !wishes.iter().any(|wish| wish.id == own.id)) {
            control.cancel();
            self.task = None;
        }
        if self.task.is_some() {
            return;
        }
        let Some(wish) = wishes.iter().find(|wish| self.get(wish.id).is_none() && !self.failed.contains(&wish.id)).cloned() else { return };
        let (store, control, own) = (self.store.clone(), Arc::<Control>::default(), wish.clone());
        let stop = control.clone();
        let work = move || {
            let _imaging = ImagingThread::new();
            store.make_way(&stop);
            let data = if wish.bytes > LONGEST { store.read_start(wish.id, LONGEST as usize, wish.reach, &stop) } else { store.read_from(wish.id, wish.reach, &stop) }?;
            let modified = store.modified(wish.id).map(shell::format_time).unwrap_or_default();
            Some(Known::read(&data, wish.path.as_deref().and_then(text_beside).as_deref(), modified))
        };
        self.task = Some((own, Task::start(self.waker, work), control));
    }

    /// Whatever did not arrive may be asked for once more.
    pub fn try_again(&mut self) {
        self.failed.clear();
    }

    #[cfg(any(test, debug_assertions))]
    pub fn is_reading(&self) -> bool {
        self.task.is_some()
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some((_, _, control)) = &self.task {
            control.cancel();
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::exif::tests::{ascii, unicode_comment, write};
    use crate::exif::{MAKE, MODEL, SOFTWARE};
    use crate::imageinfo::tests::{jpeg, png, XMP};
    use crate::recipe::tests::{COMFY, WEBUI};
    use crate::stream::tests::Folder;

    fn picture(name: &str) -> Picture {
        Picture { name: name.into(), place: r"C:\사진".into(), in_archive: false, bytes: 3_565_158, pixels: Some((4032, 3024)) }
    }

    fn titles(facts: &Facts) -> Vec<&str> {
        facts.sections.iter().map(|section| section.title.as_str()).collect()
    }

    fn section<'a>(facts: &'a Facts, title: &str) -> &'a Section {
        facts.sections.iter().find(|section| section.title == title).unwrap()
    }

    fn values(section: &Section) -> Vec<(&str, &str)> {
        section.facts.iter().map(|fact| (fact.name.as_str(), fact.value.as_str())).collect()
    }

    fn lines(facts: &Facts) -> Vec<&str> {
        facts.brief.iter().map(|line| line.text.as_str()).collect()
    }

    /// Before anybody has looked into it, and if there is nothing in it.
    #[test]
    fn every_picture_has_a_name_and_a_size() {
        let facts = Facts::of_picture(&picture("산/도봉산.tga"), None);
        assert_eq!((facts.name.as_str(), titles(&facts)), ("도봉산.tga", vec!["파일"]));
        assert_eq!(lines(&facts), ["TGA  ·  4032 × 3024 (12.2 MP)  ·  3.40 MB"]);
        let expected = [("이름", "산/도봉산.tga"), ("폴더", r"C:\사진"), ("형식", "TGA"), ("크기", "4032 × 3024 (12.2 MP)"), ("용량", "3.40 MB (3,565,158바이트)")];
        assert_eq!(values(&facts.sections[0]), expected);
        assert_eq!(facts.text(), "[파일]\n이름: 산/도봉산.tga\n폴더: C:\\사진\n형식: TGA\n크기: 4032 × 3024 (12.2 MP)\n용량: 3.40 MB (3,565,158바이트)");
        let known = Known::read(b"nothing that anybody knows", None, "2026-12-28 10:00".into());
        let facts = Facts::of_picture(&Picture { in_archive: true, bytes: 0, pixels: None, ..picture("a.tga") }, Some(&known));
        assert_eq!(values(&facts.sections[0]), [("이름", "a.tga"), ("압축파일", r"C:\사진"), ("형식", "TGA"), ("수정한 날짜", "2026-12-28 10:00")]);
    }

    #[test]
    fn photos_tell_how_they_were_taken() {
        let ratio = |parts: &[u32]| parts.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<u8>>();
        let exif = write(
            true,
            [
                vec![ascii(MAKE, "SONY"), ascii(MODEL, "ILCE-7M4"), ascii(SOFTWARE, "ILCE-7M4 v2.00")],
                vec![
                    (0x829A, 5, 1, ratio(&[1, 250])),
                    (0x829D, 5, 1, ratio(&[28, 10])),
                    (0x8827, 3, 1, vec![0x90, 1]),
                    ascii(0x9003, "2026:04:05 14:00:00"),
                    (0x920A, 5, 1, ratio(&[85, 1])),
                    unicode_comment("벚꽃이 피었다", true),
                    ascii(0xA434, "FE 85mm F1.4 GM"),
                ],
                vec![],
            ],
        );
        let data = jpeg(&[(0xE1, &[b"Exif\0\0", &exif[..]].concat()), (0xE1, &[b"http://ns.adobe.com/xap/1.0/\0", XMP.as_bytes()].concat())]);
        let facts = Facts::of_picture(&picture("봄.png"), Some(&Known::read(&data, None, "2026-12-28 10:00".into())));
        // Its name says that it is something else.
        assert_eq!(
            lines(&facts),
            ["JPEG (확장자는 png)  ·  4032 × 3024 (12.2 MP)  ·  3.40 MB", "2026-04-05 14:00:00", "SONY ILCE-7M4  ·  FE 85mm F1.4 GM", "1/250초  ·  f/2.8  ·  ISO 400  ·  85 mm"]
        );
        assert_eq!(titles(&facts), ["촬영 정보", "설명", "파일", "모든 태그"]);
        // From all three places, and the notes of the camera go first.
        let expected = [("제목", "도봉산 & 봄"), ("메모", "벚꽃이 피었다"), ("태그", "산, 봄"), ("별점", "★★★★"), ("프로그램", "ILCE-7M4 v2.00")];
        assert_eq!(values(section(&facts, "설명")), expected);
        let twice = png(&[(b"tEXt", b"Title\0one"), (b"tEXt", b"Description\0one"), (b"tEXt", b"Comment\0two")]);
        let both = Facts::of_picture(&picture("a.png"), Some(&Known::read(&twice, None, String::new())));
        assert_eq!(values(section(&both, "설명")), [("제목", "one"), ("메모", "two")]);
        let all = values(section(&facts, "모든 태그"));
        assert!(all.contains(&("LensModel", "FE 85mm F1.4 GM")) && all.contains(&("xmp:CreatorTool", "Adobe Photoshop 25.0")) && all.contains(&("Make", "SONY")));
    }

    #[test]
    fn painted_pictures_tell_what_was_asked_for() {
        let known = Known::read(&png(&[(b"tEXt", &[b"parameters\0", WEBUI.as_bytes()].concat())]), None, "2026-12-28 10:00".into());
        let facts = Facts::of_picture(&picture("0001.png"), Some(&known));
        assert_eq!(titles(&facts), ["생성 정보", "파일"]);
        let own = &facts.sections[0];
        assert!(own.facts[0].is_text && own.facts[1].is_text && !own.facts[2].is_text);
        assert_eq!((own.facts[0].name.as_str(), own.facts[1].name.as_str(), own.facts[2].name.as_str()), ("프롬프트", "네거티브 프롬프트", "만든 도구"));
        assert!(own.facts[0].value.starts_with("masterpiece, (best quality:1.2)") && own.facts[1].value.starts_with("lowres"));
        // Whoever copies it gets what the program itself has written.
        assert_eq!(own.text(), WEBUI);
        assert!(facts.text().starts_with("[생성 정보]\nmasterpiece") && facts.text().contains("\n\n[파일]\n이름: 0001.png"));
        assert_eq!(facts.brief.last().unwrap().most, 3);
        assert!(lines(&facts).iter().any(|line| line.contains("시드")), "{:?}", lines(&facts));

        // Its graph is there for programs, and does not get in the way of anybody else.
        let workflow = format!(r#"{{"nodes":[{}]}}"#, "1,".repeat(300));
        let known = Known::read(&png(&[(b"tEXt", &[b"prompt\0", COMFY.as_bytes()].concat()), (b"tEXt", &[b"workflow\0", workflow.as_bytes()].concat())]), None, String::new());
        let facts = Facts::of_picture(&picture("ComfyUI_0001.png"), Some(&known));
        assert_eq!(titles(&facts), ["생성 정보", "파일", "원본 데이터"]);
        let raw = section(&facts, "원본 데이터");
        assert_eq!(values(raw), [("prompt", COMFY), ("workflow", workflow.as_str())]);
        assert!(raw.is_raw && raw.facts.iter().all(|fact| fact.is_text) && !facts.text().contains("class_type"));

        // The same in the notes of a photo, and in a text that lies beside the picture.
        let exif = write(false, [vec![], vec![unicode_comment(WEBUI, false)], vec![]]);
        let data = jpeg(&[(0xE1, &[b"Exif\0\0", &exif[..]].concat())]);
        for (data, beside) in [(data, None), (png(&[]), Some(WEBUI)), (jpeg(&[(0xFE, WEBUI.as_bytes())]), None)] {
            let facts = Facts::of_picture(&picture("0001.png"), Some(&Known::read(&data, beside, String::new())));
            assert_eq!((facts.sections[0].title.as_str(), facts.sections[0].text().as_str()), ("생성 정보", WEBUI));
            assert!(!titles(&facts).contains(&"설명"), "{:?}", titles(&facts));
        }
        // Whatever else somebody has written there is nothing of the kind.
        assert!(Known::read(&png(&[]), Some("도봉산에 갔다. Steps: many"), String::new()).recipe.is_none());
        // On an iPad it stands where Adobe writes.
        let words = r#"{"c":"a cat","uc":"dog","seed":7,"steps":20,"sampler":"DPM++ 2M","size":"512x512","scale":7.5,"model":"sd_xl"}"#;
        let xmp = format!("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF><rdf:Description><exif:UserComment><rdf:Alt><rdf:li>{}</rdf:li></rdf:Alt></exif:UserComment></rdf:Description></rdf:RDF></x:xmpmeta>", words.replace('"', "&quot;"));
        let known = Known::read(&png(&[(b"iTXt", &[b"XML:com.adobe.xmp\0\0\0\0\0", xmp.as_bytes()].concat())]), None, String::new());
        assert_eq!(known.recipe.map(|recipe| (recipe.tool, recipe.prompt)), Some(("Draw Things".into(), "a cat".into())));
    }

    /// Photographers and shops write lists of things as well, in the same places as the programs that paint.
    #[test]
    fn what_people_write_about_photos_is_no_recipe() {
        let everywhere = |words: &str| {
            let photo = |notes: Vec<_>, name: &str| {
                let camera = write(true, [vec![ascii(MODEL, "ILCE-7M4")], notes, vec![]]);
                let written = words.replace('<', "&lt;").replace('"', "&quot;");
                let xmp = format!("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF><rdf:Description><{name}><rdf:Alt><rdf:li>{written}</rdf:li></rdf:Alt></{name}></rdf:Description></rdf:RDF></x:xmpmeta>");
                jpeg(&[(0xE1, &[b"Exif\0\0", &camera[..]].concat()), (0xE1, &[b"http://ns.adobe.com/xap/1.0/\0", xmp.as_bytes()].concat())])
            };
            let in_exif = write(true, [vec![ascii(MODEL, "ILCE-7M4")], vec![unicode_comment(words, true)], vec![]]);
            [
                ("설명", photo(vec![], "dc:description"), None),
                ("메모", photo(vec![], "exif:UserComment"), None),
                ("메모", jpeg(&[(0xE1, &[b"Exif\0\0", &in_exif[..]].concat())]), None),
                ("메모", jpeg(&[(0xFE, words.as_bytes())]), None),
                ("", png(&[]), Some(words.to_string())),
            ]
        };
        for words in [
            "Model: Jane, Photographer: John, Location: Seoul",
            "Size: 30x40, Color: red, Year: 2026",
            "Steps: climbed, Seed: planted, Weather: sunny",
            "Steps: up to the temple",
            r#"{"model": "Jane", "size": "30x40", "seed": 1}"#,
        ] {
            for (name, data, beside) in everywhere(words) {
                let known = Known::read(&data, beside.as_deref(), String::new());
                assert_eq!(known.recipe, None, "{name}: {words}");
                let facts = Facts::of_picture(&picture("봄.jpg"), Some(&known));
                assert!(name.is_empty() || values(section(&facts, "설명")) == [(name, words)], "{name}: {words}");
            }
        }
        for (name, data, beside) in everywhere(WEBUI) {
            let known = Known::read(&data, beside.as_deref(), String::new());
            assert_eq!(known.recipe.map(|recipe| recipe.text).as_deref(), Some(WEBUI), "{name}");
        }
    }

    /// A real PNG file. Its pixels have three bytes, or four with their transparency.
    fn real_png((width, height): (usize, usize), pixels: &[u8]) -> Vec<u8> {
        let sum = |data: &[u8]| !data.iter().fold(!0u32, |sum, byte| (0..8).fold(sum ^ *byte as u32, |sum, _| if sum & 1 == 1 { sum >> 1 ^ 0xEDB8_8320 } else { sum >> 1 }));
        let part = |kind: &[u8; 4], body: &[u8]| {
            let named = [&kind[..], body].concat();
            [&(body.len() as u32).to_be_bytes()[..], &named, &sum(&named).to_be_bytes()].concat()
        };
        let bytes = pixels.len() / (width * height);
        // Every row says how it differs from the one before, which is not at all.
        let rows: Vec<u8> = pixels.chunks(width * bytes).flat_map(|row| [&[0], row].concat()).collect();
        let (a, b) = rows.iter().fold((1u32, 0u32), |(a, b), byte| ((a + *byte as u32) % 65521, (b + (a + *byte as u32) % 65521) % 65521));
        let blocks: Vec<u8> = rows.chunks(60_000).enumerate().flat_map(|(i, block)| [&[((i + 1) * 60_000 >= rows.len()) as u8][..], &(block.len() as u16).to_le_bytes(), &(!(block.len() as u16)).to_le_bytes(), block].concat()).collect();
        let header = [&(width as u32).to_be_bytes()[..], &(height as u32).to_be_bytes(), &[8, if bytes == 4 { 6 } else { 2 }, 0, 0, 0]].concat();
        [&b"\x89PNG\r\n\x1A\n"[..], &part(b"IHDR", &header), &part(b"IDAT", &[&[0x78, 1][..], &blocks, &(b << 16 | a).to_be_bytes()].concat()), &part(b"IEND", b"")].concat()
    }

    /// Writes it into the lowest bits, from the top to the bottom and then on in the next column.
    fn with_hidden(mark: &str, text: &[u8], (width, height): (usize, usize), bytes: usize) -> Vec<u8> {
        let all = [mark.as_bytes(), &(text.len() as u32 * 8).to_be_bytes(), text].concat();
        let mut pixels = vec![0xFE; width * height * bytes];
        for (at, bit) in all.iter().flat_map(|byte| (0..8).rev().map(move |i| byte >> i & 1)).enumerate() {
            let (pixel, color) = if bytes == 4 { (at, 3) } else { (at / 3, at % 3) };
            pixels[(pixel % height * width + pixel / height) * bytes + color] |= bit;
        }
        real_png((width, height), &pixels)
    }

    #[test]
    fn what_was_hidden_in_the_pixels_is_found() {
        let _imaging = ImagingThread::new();
        let packed = |text: &str| [&b"\x1F\x8B\x08\0\0\0\0\0\0\xFF\x01"[..], &(text.len() as u16).to_le_bytes(), &(!(text.len() as u16)).to_le_bytes(), text.as_bytes(), &[0; 8]].concat();
        let find = |data: Vec<u8>| Known::read(&data, None, String::new());
        // WebUI hides its own text, in either of two places, and packed or not. The last picture is just large enough.
        let mut long = packed(WEBUI);
        while !((19 + long.len()) * 8).is_multiple_of(21) {
            long.push(0);
        }
        for data in [
            with_hidden("stealth_pnginfo", WEBUI.as_bytes(), (150, 100), 4),
            with_hidden("stealth_pngcomp", &long, (150, 90), 4),
            with_hidden("stealth_rgbinfo", WEBUI.as_bytes(), (90, 100), 3),
            with_hidden("stealth_rgbcomp", &long, ((19 + long.len()) * 8 / 21, 7), 3),
        ] {
            assert_eq!(find(data).recipe.map(|recipe| recipe.text).as_deref(), Some(WEBUI));
        }
        // NovelAI hides everything that stands beside the pixels, too.
        let words = r#"{"prompt": "a cat", "steps": 28, "scale": 5.0, "seed": 7, "sampler": "k_euler", "uc": "dog"}"#;
        let all = format!(r#"{{"Title": "NovelAI generated image", "Description": "a cat", "Software": "NovelAI", "Source": "NovelAI Diffusion V4.5", "Generation time": 3.5, "Comment": "{}"}}"#, words.replace('"', "\\\""));
        let known = find(with_hidden("stealth_pngcomp", &packed(&all), (100, 100), 4));
        assert_eq!(known.recipe.as_ref().map(|recipe| (recipe.tool.as_str(), recipe.prompt.as_str(), recipe.get("Seed"))), Some(("NovelAI", "a cat", Some("7"))));
        let facts = Facts::of_picture(&picture("0001.png"), Some(&known));
        assert_eq!((facts.sections[0].title.as_str(), known.found.texts.len()), ("생성 정보", 6));

        // Nobody believes how long it says that it is, and most pictures hide nothing at all.
        let mut wrong = b"stealth_pnginfo\xFF\xFF\xFF\xF8".to_vec();
        for (mark, text) in [("stealth_pngcomp", &b"nothing that was packed"[..]), ("stealth_pnginfo", &[0xFF; 30]), ("something else!", b"")] {
            assert!(find(with_hidden(mark, text, (100, 100), 4)).recipe.is_none());
        }
        for length in [[0xFF; 4], [0, 1, 0, 0]] {
            wrong.splice(15.., length);
            let mut pixels = vec![0xFE; 100 * 100 * 4];
            wrong.iter().flat_map(|byte| (0..8).rev().map(move |i| byte >> i & 1)).enumerate().for_each(|(at, bit)| pixels[(at % 100 * 100 + at / 100) * 4 + 3] |= bit);
            assert!(find(real_png((100, 100), &pixels)).recipe.is_none());
        }
        for size in [(1, 1), (100, 1), (1, 100)] {
            assert!(find(real_png(size, &vec![0xFF; size.0 * size.1 * 4])).recipe.is_none());
        }
    }

    #[test]
    fn formats_are_called_by_their_names() {
        let names = [("a.jpg", "JPEG", "JPEG"), ("a.JFIF", "JPEG", "JPEG"), ("a.webp", "PNG", "PNG (확장자는 webp)"), ("a.NEF", "TIFF", "NEF (RAW)"), ("a.raf", "RAF", "RAF (RAW)"), ("그림", "PNG", "PNG"), ("a.svg", "", "SVG"), ("그림", "", ""), ("a.svgz", "SVG", "SVG"), ("a.HIF", "HEIC", "HEIC"), ("a.exr", "OpenEXR", "OpenEXR"), ("a.png", "QOI", "QOI (확장자는 png)")];
        for (name, format, expected) in names {
            assert_eq!(format_of(name, format), expected, "{name}");
        }
        assert_eq!((pixels((100, 100)), pixels((640, 480)), seconds(3.0), seconds(0.56)), ("100 × 100".into(), "640 × 480 (0.3 MP)".into(), "3초".into(), "0.6초".into()));
        assert_eq!(exact_size(512), "512바이트");
    }

    fn film(name: &str) -> Film {
        Film { name: name.into(), place: r"C:\영화".into(), bytes: 4_510_000_000, pixels: Some((1920, 1080)), duration: Some(6753.4), player: "Windows", ..Default::default() }
    }

    fn sound(language: &str, codec: &str, channels: u32, bitrate: u64) -> Track {
        Track { kind: Kind::Sound, language: language.into(), codec: codec.into(), channels: Some(channels), samples: Some(48000), bitrate: Some(bitrate), ..Default::default() }
    }

    #[test]
    fn endings_go_with_what_is_in_a_picture() {
        // The first name is what it is, and the others only go with it.
        let atom = |names: &[u8]| [&(names.len() as u32 + 12).to_be_bytes()[..], b"ftyp", &names[..4], &[0; 4], &names[4..]].concat();
        let (jpeg, png) = (jpeg(&[]), png(&[]));
        let bmp = [&b"BM"[..], &[0; 12], &40u32.to_le_bytes(), &[0; 40]].concat();
        let wide: Vec<u8> = "\u{FEFF}<svg/>".encode_utf16().flat_map(u16::to_le_bytes).collect();
        // Neither long nor deep ones take their time, and it does no harm to break off in the middle of a letter.
        let long = format!("<svg><text>{}</text></svg>", "가".repeat(1 << 20));
        let deep = "<svg>".repeat(1 << 20);
        let pictures: &[(&[u8], &str, &str)] = &[
            (&png, "a.png", "a.png"),
            (&png, "a.b.webp", "a.b.png"),
            (&png, "v1.5", "v1.5.png"),
            (&jpeg, "a.JFIF", "a.JFIF"),
            (&jpeg, "a.png", "a.jpg"),
            (b"GIF89a", "a.jpg", "a.gif"),
            (b"RIFF\0\0\0\0WEBPVP8 ", "a.jpg", "a.webp"),
            (&bmp, "a", "a.bmp"),
            (&atom(b"avif"), "a.jpg", "a.avif"),
            (&atom(b"mif1avifmiaf"), "a.jpg", "a.avif"),
            (&atom(b"heic"), "a.heif", "a.heif"),
            (&atom(b"heicmif1heic"), "a.jpg", "a.heic"),
            (&atom(b"mif1heic"), "a", "a.heic"),
            (&atom(b"msf1hevciso8"), "a", "a.heic"),
            (&atom(b"crx isom"), "a.CR3", "a.CR3"),
            (&atom(b"jxl "), "a", "a.jxl"),
            (&[0xFF, 0x0A, 0], "a", "a.jxl"),
            (&[&b"\0\0\0\x0CjP  \r\n\x87\n"[..], &atom(b"jp2 ")].concat(), "a", "a.jp2"),
            // A drawing is one whatever it is called, and whatever stands in front of it.
            (b"<?xml version=\"1.0\"?><svg xmlns=\"\"/>", "a.svg", "a.svg"),
            (b"<svg/>", "a.png", "a.svg"),
            (b"<svg/>", "a", "a.svg"),
            (b"\xEF\xBB\xBF\r\n<!DOCTYPE svg [<!ENTITY a \"<html>\">]>\n<!-- <html> -->\n<v:svg xmlns:v=\"\"/>", "a.html", "a.html.svg"),
            (&wide, "a.svg", "a.svg"),
            (long.as_bytes(), "a.svg", "a.svg"),
            (deep.as_bytes(), "a.svg", "a.svg"),
            // Packed, and only as a whole.
            (&crate::inflate::tests::gzipped(b"<svg/>"), "a", "a.svgz"),
            (&crate::inflate::tests::gzipped(long.as_bytes()), "a.SVGZ", "a.SVGZ"),
            (b"qoif\0\0\0\x01\0\0\0\x01\x04\0", "a.png", "a.qoi"),
            (b"P6\n# x\n4 2\n255\n", "a", "a.ppm"),
            (&atom(b"heic"), "DSC1.HIF", "DSC1.HIF"),
            (&[0, 0, 1, 0, 1, 0], "favicon.ico", "favicon.ico"),
            (b"GIF89a", "산/a.gif", "산/a.gif"),
            (b"GIF89a", "산/a.png", "산/a.gif"),
            (b"GIF89a", "v1.5/a", "v1.5/a.gif"),
            // There has to be something in front of the ending.
            (&png, ".png", "사진.png"),
            (&png, ".PNG", "사진.PNG"),
            (&jpeg, ".png", "사진.jpg"),
            (&png, "...", "사진.png"),
            (&png, "...png", "사진.png"),
            (&png, " .png", "사진.png"),
            (&png, "", "사진.png"),
            (&png, ".hidden", ".hidden.png"),
            (&png, ".a.png", ".a.png"),
            (&png, "a.url", "a.url.png"),
            (b"<svg/>", ".svg", "사진.svg"),
            (&[0, 0, 1, 0, 1, 0], ".ico", "사진.ico"),
            (b"GIF89a", "산/.gif", "산/사진.gif"),
            (b"GIF89a", "산/", "산/사진.gif"),
        ];
        for (data, name, right) in pictures {
            let named = rightly_named(name, data);
            assert_eq!(named.as_deref(), Some(*right), "{name}");
            // Otherwise it would be packed instead of shown.
            assert_eq!(kind_of(right), tree::Kind::Image, "{right}");
        }
        let others: &[(&[u8], &str)] = &[
            (b"<html>", "a.png"),
            (&crate::inflate::tests::gzipped(b"<html>"), "a.svgz"),
            (b"\x1F\x8B", "a.svgz"),
            (b"", "a.png"),
            (b"<html>", "a.svg"),
            (b"<html><body><svg/></body></html>", "a.svg"),
            (b"<!DOCTYPE html><!-- <svg> --><html><svg/></html>", "a.svg"),
            (b"look at <svg/>", "a.svg"),
            (b"</a><svg/>", "a.svg"),
            (b"<!-- <svg/>", "a.svg"),
            (b"<svgs/>", "a.svg"),
            (&atom(b"mp42mp42isom"), "movie.mp4"),
            (&atom(b"mp42mp42isom"), "a.heic"),
            (&atom(b"isomiso2avc1mp41"), "a.jpg"),
            (&atom(b"qt  "), "a.mov"),
            (&atom(b"M4A "), "a.png"),
            (b"\0\0\0\x08ftyp", "a.heic"),
            (b"MZ", "a.ico"),
            (&[0, 0, 1, 0, 1, 0], "a.png"),
            (b"PK\x03\x04", "a.jpg"),
        ];
        for (data, name) in others {
            assert_eq!(rightly_named(name, data), None, "{name}: {}", data.escape_ascii());
        }
        // Whoever only wants to know what is in a file still gets an answer.
        assert_eq!(Found::read(&atom(b"mp42mp42isom")).format, "HEIC");
    }

    #[test]
    fn films_tell_what_is_in_them() {
        // Before anybody has looked into it.
        let facts = Facts::of_film(&film("산/도봉산.mkv"), None);
        assert_eq!((facts.name.as_str(), titles(&facts)), ("도봉산.mkv", vec!["파일"]));
        assert_eq!(lines(&facts), ["MKV  ·  1:52:33  ·  4.20 GB  ·  5.3 Mbps", "1920 × 1080"]);

        let pictures = Track { codec: "HEVC".into(), profile: "Main 10@L5.1".into(), size: Some((3840, 1600)), rate: Some(24000.0 / 1001.0), bits: Some(10), chroma: "4:2:0", colors: Some("BT.2020 PQ (HDR)".into()), vision: "Dolby Vision 8.1".into(), bitrate: Some(15_340_000), is_default: true, ..Default::default() };
        let texts = |language: &str, codec: &str, title: &str| Track { kind: Kind::Subtitles, language: language.into(), codec: codec.into(), title: title.into(), ..Default::default() };
        let movie = Movie {
            format: "Matroska".into(),
            tracks: vec![
                pictures.clone(),
                Track { is_default: true, profile: "DTS-HD MA".into(), bits: Some(24), ..sound("ko-KR", "DTS", 8, 3_500_000) },
                Track { title: "감독 해설".into(), profile: "LC".into(), ..sound("eng", "AAC", 2, 192_000) },
                Track { is_default: true, ..texts("kor", "PGS", "완전판") },
                Track { is_forced: true, ..texts("fil", "SRT", "") },
            ],
            chapters: 12,
            tags: vec![("title".into(), "도봉산의 가을".into()), ("encoder".into(), "mkvmerge v90.0".into()), ("DIRECTOR".into(), "도봉이".into())],
            modified: "2026-12-28 10:00".into(),
            ..Default::default()
        };
        let beside = vec![("한국어".to_string(), "도봉산.smi".to_string())];
        let facts = Facts::of_film(&Film { beside, player: "FFmpeg", ..film("도봉산.mp4") }, Some(&movie));
        let expected = [
            "Matroska (확장자는 mp4)  ·  1:52:33  ·  4.20 GB  ·  5.3 Mbps",
            "HEVC Main 10@L5.1  ·  3840 × 1600  ·  23.976 fps  ·  10비트  ·  BT.2020 PQ (HDR), Dolby Vision 8.1  ·  15.3 Mbps",
            "한국어  ·  DTS-HD MA  ·  7.1  ·  48 kHz  ·  3.5 Mbps",
            "영어  ·  AAC LC  ·  스테레오  ·  48 kHz  ·  192 kbps",
            "한국어 (PGS)  ·  fil (SRT)  ·  한국어 (SMI)",
            "FFmpeg",
        ];
        assert_eq!(lines(&facts), expected);
        assert_eq!(facts.brief.iter().map(|line| line.label).collect::<Vec<_>>(), ["파일", "영상", "음성", "", "자막", "재생"]);
        assert_eq!(titles(&facts), ["파일", "영상", "음성 1", "음성 2", "자막", "태그"]);
        let expected = [("이름", "도봉산.mp4"), ("폴더", r"C:\영화"), ("형식", "Matroska (확장자는 mp4)"), ("길이", "1:52:33"), ("용량", "4.20 GB (4,510,000,000바이트)"), ("전체 비트레이트", "5.3 Mbps"), ("수정한 날짜", "2026-12-28 10:00"), ("챕터", "12개"), ("재생", "FFmpeg")];
        assert_eq!(values(section(&facts, "파일")), expected);
        let expected = [("코덱", "HEVC"), ("프로파일", "Main 10@L5.1"), ("크기", "3840 × 1600"), ("프레임 속도", "23.976 fps"), ("비트 심도", "10비트, 4:2:0"), ("색 공간", "BT.2020 PQ (HDR), Dolby Vision 8.1"), ("비트레이트", "15.3 Mbps")];
        assert_eq!(values(section(&facts, "영상")), expected);
        // Which one is played first only matters where there are several.
        let expected = [("언어", "한국어"), ("코덱", "DTS"), ("프로파일", "DTS-HD MA"), ("채널", "7.1"), ("샘플레이트", "48 kHz"), ("비트 심도", "24비트"), ("비트레이트", "3.5 Mbps"), ("표시", "기본")];
        assert_eq!(values(section(&facts, "음성 1")), expected);
        assert_eq!(values(section(&facts, "음성 2"))[0], ("제목", "감독 해설"));
        assert_eq!(values(section(&facts, "자막")), [("트랙 1", "한국어  ·  완전판  ·  PGS  ·  기본"), ("트랙 2", "fil  ·  SRT  ·  강제"), ("파일", "도봉산.smi  ·  한국어")]);
        assert_eq!(values(section(&facts, "태그")), [("제목", "도봉산의 가을"), ("프로그램", "mkvmerge v90.0"), ("DIRECTOR", "도봉이")]);

        // Nobody wants to read a hundred languages in front of a film.
        let mut movie = movie;
        movie.tracks.extend((0..3).map(|_| sound("jpn", "AC-3", 6, 448_000)).chain((0..9).map(|_| texts("jpn", "SRT", ""))));
        let facts = Facts::of_film(&film("도봉산.mkv"), Some(&movie));
        assert_eq!(lines(&facts)[4..], ["일본어  ·  AC-3  ·  5.1  ·  48 kHz  ·  448 kbps  ·  외 2개", "한국어 (PGS)  ·  fil (SRT)  ·  일본어 (SRT)  ·  일본어 (SRT)  ·  일본어 (SRT)  ·  외 6개"]);
    }

    #[test]
    fn music_tells_how_it_sounds() {
        let own = Film { bytes: 5_760_000, duration: Some(180.0), pixels: None, ..film("도봉산의 노래.flac") };
        let track = Track { kind: Kind::Sound, codec: "FLAC".into(), channels: Some(2), samples: Some(44100), ..Default::default() };
        let movie = |track: Track| Movie { tracks: vec![track], ..Default::default() };
        let facts = Facts::of_film(&own, Some(&movie(track.clone())));
        assert_eq!(lines(&facts), ["FLAC  ·  3:00  ·  5.49 MB  ·  256 kbps", "FLAC  ·  스테레오  ·  44.1 kHz"]);
        assert_eq!((titles(&facts), facts.brief[1].label), (vec!["파일", "음성"], "음성"));

        // The file as a whole says how much there is for each second, if nobody else does.
        let said = |movie: &Movie| about_sound(movie, own.bytes, own.duration);
        assert_eq!(said(&movie(track.clone())).as_deref(), Some("FLAC  ·  44.1 kHz  ·  256 kbps  ·  스테레오"));
        let aac = Track { profile: "LC".into(), bitrate: Some(192_000), channels: Some(1), ..Track { codec: "AAC".into(), ..track.clone() } };
        assert_eq!(said(&movie(aac)).as_deref(), Some("AAC LC  ·  44.1 kHz  ·  192 kbps  ·  모노"));
        // Not if there is something else in it.
        let with_pictures = Movie { tracks: vec![Track::default(), track.clone()], ..Default::default() };
        assert_eq!(said(&with_pictures).as_deref(), Some("FLAC  ·  44.1 kHz  ·  스테레오"));
        assert_eq!((said(&Movie::default()), about_sound(&movie(track), 0, None).as_deref()), (None, Some("FLAC  ·  44.1 kHz  ·  스테레오")));
        // None of these is called by a wrong name.
        for (name, format) in [("a.m4a", "MP4"), ("a.opus", "Ogg"), ("a.ogg", "Ogg"), ("a.wma", "Windows Media"), ("a.mts", "M2TS"), ("a.f4v", "MP4"), ("a.3g2", "3GP"), ("a.vob", "MPEG-PS")] {
            assert_eq!(format_of(name, format), format, "{name}");
        }
        assert_eq!((format_of("a.mp3", ""), format_of("a.mp3", "Ogg")), ("MP3".into(), "Ogg (확장자는 mp3)".into()));
    }

    #[test]
    fn films_from_phones_and_programs_tell_more() {
        let pictures = Track { codec: "H.264".into(), profile: "High@L4".into(), size: Some((1920, 1080)), turn: 90, rate: Some(30.0), ..Default::default() };
        let tags = [("location.ISO6709", "+37.6987+127.0154+640/"), ("location", "+37.6987+127.0154/"), ("make", "Apple"), ("model", "iPhone 17 Pro")];
        let own = |tags: &[(&str, &str)]| tags.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect::<Vec<_>>();
        let movie = Movie { format: "QuickTime".into(), tracks: vec![pictures.clone()], tags: own(&tags), ..Default::default() };
        let facts = Facts::of_film(&film("IMG_0001.MOV"), Some(&movie));
        assert_eq!(lines(&facts)[1], "H.264 High@L4  ·  1080 × 1920  ·  30 fps");
        let expected = [("코덱", "H.264"), ("프로파일", "High@L4"), ("크기", "1920 × 1080"), ("보이는 크기", "1080 × 1920"), ("회전", "90°"), ("프레임 속도", "30 fps")];
        assert_eq!(values(section(&facts, "영상")), expected);
        assert_eq!(values(section(&facts, "태그")), [("위치", "37.6987, 127.0154"), ("제조사", "Apple"), ("기종", "iPhone 17 Pro")]);
        assert_eq!(["-33.8567+151.2152/", "+3741.92+12700.92/", "nowhere", "", "+37.5"].map(place_of), [Some("-33.8567, 151.2152".into()), None, None, None, None]);

        // What was asked for stands in tags of its own, or all of it in one of them.
        let text = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let comment = format!("{{\"prompt\": {}, \"workflow\": {{\"nodes\": []}}}}", text(COMFY));
        for tags in [own(&[("prompt", COMFY), ("workflow", "{\"nodes\": []}")]), own(&[("comment", &comment)]), own(&[("comment", &format!("{{\"prompt\": {COMFY}}}"))])] {
            let facts = Facts::of_film(&film("ComfyUI_0001.mp4"), Some(&Movie { tags, tracks: vec![pictures.clone()], ..Default::default() }));
            assert_eq!(titles(&facts), ["생성 정보", "파일", "영상", "원본 데이터"]);
            assert!(facts.brief.last().unwrap().label == "생성" && facts.brief.last().unwrap().text.starts_with("ComfyUI"), "{:?}", facts.brief);
            assert!(section(&facts, "원본 데이터").is_raw && !facts.text().contains("class_type"));
        }
        let facts = Facts::of_film(&film("a.mp4"), Some(&Movie { tags: own(&[("comment", WEBUI)]), ..Default::default() }));
        assert_eq!((facts.sections[0].title.as_str(), facts.sections[0].text().as_str()), ("생성 정보", WEBUI));
        // Whatever else somebody has written about a film is just that.
        let facts = Facts::of_film(&film("a.mp4"), Some(&Movie { tags: own(&[("comment", "하나\n둘")]), ..Default::default() }));
        assert_eq!((titles(&facts), section(&facts, "태그").facts[0].clone()), (vec!["파일", "태그"], Fact::text("메모", "하나\n둘")));
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!([64_000, 999_000, 1_000_000, 25_340_000, 140_000_000].map(speed), ["64 kbps", "999 kbps", "1.0 Mbps", "25.3 Mbps", "140 Mbps"]);
        assert_eq!([25.0, 30000.0 / 1001.0, 12.5, 119.88].map(frames), ["25 fps", "29.97 fps", "12.5 fps", "119.88 fps"]);
        assert_eq!(([44100, 48000, 22050].map(tones), [1, 2, 3, 6, 8].map(channels)), (["44.1 kHz", "48 kHz", "22.05 kHz"].map(String::from), ["모노", "스테레오", "3채널", "5.1", "7.1"].map(String::from)));
    }

    /// Laying out millions of letters would take for ever, even if nobody gets to see most of them.
    #[test]
    fn names_and_lines_come_to_an_end() {
        let long = "가나 ".repeat(30_000);
        let camera = write(true, [vec![ascii(MODEL, &long)], vec![(0x8827, 3, 1, vec![0x90, 1])], vec![]]);
        let settings = format!("{long}\nSteps: 4, Sampler: {long}, Seed: 1");
        let known = Known::read(&png(&[(b"eXIf", &camera), (b"iCCP", &[long.as_bytes(), b"\0\0x"].concat()), (b"iTXt", &[long.as_bytes(), b"\0\0\0\0\0x"].concat()), (b"iTXt", &[b"parameters\0\0\0\0\0", settings.as_bytes()].concat())]), None, String::new());
        let facts = Facts::of_picture(&picture("a.png"), Some(&known));
        let all = || facts.sections.iter().flat_map(|section| &section.facts);
        assert_eq!(all().map(|fact| fact.name.chars().count()).max(), Some(LONGEST_NAME + 1));
        // Nor does anybody call a color space like that.
        assert_eq!(known.found.profile.map(|name| name.chars().count()), Some(LONGEST_NAME + 1));
        assert_eq!(facts.brief.iter().filter(|line| line.text.chars().count() == LONGEST_LINE + 1).count(), 3);
        assert!(facts.brief.iter().all(|line| line.text.chars().count() <= LONGEST_LINE + 1));
        // Whoever copies them gets all of it.
        assert_eq!(all().find(|fact| fact.name == "카메라").map(|fact| fact.value.as_str()), Some(long.trim()));
    }

    #[test]
    fn what_has_gone_to_the_cloud_is_read_when_somebody_gets_there() {
        let _thread = crate::decode::ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("facts-cloud");
        let picture = crate::gfx::png(&crate::gfx::Pixels { width: 4, height: 6, data: vec![0x80; 4 * 6 * 4] }).unwrap();
        let path = folder.write("a.png", &picture);
        let store = Arc::new(Store::files(vec![path.clone()]));
        let mut reader = Reader::new(store.clone(), Waker::none());
        crate::tree::tests::put_in_cloud(&path);
        let mut want = |reach: Reach| {
            let wish = Wish { id: 0, bytes: picture.len() as u64, path: Some(path.clone()), reach };
            // It is asked for again and again. The window stops that as soon as it is known where the picture is.
            let mut left = 5000;
            while left > 0 {
                reader.want(std::slice::from_ref(&wish));
                let is_clear = reader.get(0).is_some() || reach == Reach::Here && store.is_in_cloud(0);
                left = if is_clear { left.min(20) - 1 } else { left - 1 };
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            (reader.get(0).is_some(), crate::tree::tests::is_away(&path))
        };
        // Nothing is known about it, but that does not stay like that.
        assert_eq!((want(Reach::Here), want(Reach::Here)), ((false, true), (false, true)));
        assert_eq!(want(Reach::Anywhere), (true, false));
    }

    /// Whoever has no connection gets nothing by asking for it with every frame, and those next to it are here.
    #[test]
    fn what_does_not_arrive_is_not_asked_for_again_and_again() {
        use std::os::windows::fs::OpenOptionsExt;
        let _thread = ImagingThread::new();
        let folder = Folder::new("facts-offline");
        let files: Vec<PathBuf> = ["a.png", "b.png", "c.png"].iter().map(|name| folder.write(name, png(&[(b"tEXt", b"Title\0one")]))).collect();
        crate::tree::tests::put_in_cloud(&files[0]);
        // Everybody can see that it is there, but nobody can read it.
        let lock = || std::fs::OpenOptions::new().read(true).share_mode(0).open(&files[0]).unwrap();
        let locked = lock();
        let store = Arc::new(Store::files_and_cloud(files.clone(), [0].into()));
        let mut reader = Reader::new(store.clone(), Waker::none());
        let wish = |id: u32, reach: Reach| Wish { id, bytes: 100, path: Some(files[id as usize].clone()), reach };
        // Long after there is nothing left to do. Returns what is known, and how many files have been read so far.
        let look = |reader: &mut Reader, wishes: &[Wish]| {
            let mut quiet = 0;
            for _ in 0..5000 {
                reader.want(wishes);
                quiet = if reader.is_reading() { 0 } else { quiet + 1 };
                if quiet > 50 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(quiet > 50, "it never comes to an end after {} files", store.reads());
            ([0, 1, 2].map(|id| reader.get(id).is_some()), store.reads())
        };
        let first = [wish(0, Reach::Anywhere), wish(1, Reach::Here), wish(2, Reach::Here)];
        assert_eq!(look(&mut reader, &first), ([false, true, true], 3));
        assert_eq!(look(&mut reader, &first), ([false, true, true], 3));
        // Somebody goes on, and comes back.
        let second = [wish(1, Reach::Anywhere), wish(2, Reach::Here)];
        assert_eq!(look(&mut reader, &second), ([false, true, true], 3));
        assert_eq!(look(&mut reader, &first), ([false, true, true], 4));
        reader.try_again();
        assert_eq!(look(&mut reader, &first), ([false, true, true], 5));
        // The connection is there again, and the picture itself was read by whoever shows it.
        drop(locked);
        assert_eq!(look(&mut reader, &first), ([false, true, true], 5));
        assert!(store.read(0, &Control::default()).is_some());
        assert_eq!(look(&mut reader, &first), ([true; 3], 7));

        // Those that were left out before somebody got there are still read then.
        crate::tree::tests::put_in_cloud(&files[0]);
        let mut reader = Reader::new(store.clone(), Waker::none());
        for _ in 0..5000 {
            reader.want(&[wish(0, Reach::Here)]);
            if store.is_in_cloud(0) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!((store.is_in_cloud(0), store.reads()), (true, 7));
        assert_eq!(look(&mut reader, &first[..1]), ([true, false, false], 8));
    }

    /// Some archives give a whole file, even if somebody wants to have only its beginning.
    #[test]
    fn only_the_beginning_of_large_files_is_read() {
        let title = |size: usize| {
            let data = png(&[(b"tEXt", b"Title\0one"), (b"IDAT", &vec![0; size]), (b"tEXt", b"Author\0two")]);
            Known::read(&data, None, String::new()).found.texts.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
        };
        assert_eq!((title(1000), title(LONGEST as usize)), (vec!["Title".to_string(), "Author".to_string()], vec!["Title".to_string()]));
    }

    #[test]
    fn pictures_are_read_while_somebody_looks_at_them() {
        let folder = Folder::new("facts-reader");
        let files = [folder.write("a.png", png(&[(b"tEXt", b"Title\0one")])), folder.write("b.png", png(&[(b"tEXt", b"Title\0two")])), folder.0.join("gone.png")];
        folder.write("b.txt", WEBUI);
        let mut reader = Reader::new(Arc::new(Store::files(files.to_vec())), Waker::none());
        let wishes: Vec<Wish> = files.iter().enumerate().map(|(id, path)| Wish { id: id as u32, bytes: 100, path: Some(path.clone()), reach: Reach::Here }).collect();
        let until = |reader: &mut Reader, wishes: &[Wish]| {
            for _ in 0..500 {
                reader.want(wishes);
                if !reader.is_reading() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("it takes too long");
        };
        until(&mut reader, &wishes);
        let title = |id: u32| reader.get(id).unwrap().found.texts.first().map(|(_, text)| text.clone());
        assert_eq!((title(0).as_deref(), title(1).as_deref(), title(2)), (Some("one"), Some("two"), None));
        assert!(reader.get(0).unwrap().recipe.is_none() && reader.get(1).unwrap().recipe.is_some());
        // The date comes from the disk.
        assert_eq!((reader.get(0).unwrap().modified.len(), reader.get(2).unwrap().modified.as_str()), ("2026-12-28 10:00".len(), ""));
        // Only those looked at last are kept.
        let many: Vec<Wish> = (10..60).map(|id| Wish { id, bytes: 0, path: None, reach: Reach::Here }).collect();
        for wish in many.chunks(1) {
            until(&mut reader, wish);
        }
        assert!(reader.get(0).is_none() && reader.get(59).is_some() && reader.known.len() == Reader::MOST);
        // Those that somebody goes back to stay, however long ago they were read.
        let wish = |id: u32| Wish { id, bytes: 0, path: None, reach: Reach::Here };
        until(&mut reader, &[wish(28), wish(70)]);
        assert_eq!([28, 29, 30, 70].map(|id| reader.get(id).is_some()), [true, false, true, true]);
        // Some say so much that there is no room for many of them.
        let mut long = Known::default();
        long.found.texts.push((String::new(), "a".repeat(Reader::ROOM / 2)));
        reader.known = (1..5).map(|id| (id, long.clone())).collect();
        until(&mut reader, &[wish(1), wish(80)]);
        assert_eq!([1, 2, 3, 4, 80].map(|id| reader.get(id).is_some()), [true, false, false, true, true]);
        // Nobody waits for one that is not wanted any more.
        reader.want(&wishes[..1]);
        assert!(reader.is_reading());
        reader.want(&[]);
        assert!(!reader.is_reading() && reader.get(0).is_none());
    }
}
