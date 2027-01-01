//! Electronic books: which files belong to one, in which order they are read, and how their text is put together. All
//! lengths are in the size of normal letters.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use dz_engine::streams::lock;
use dz_engine::{names, util, Control};
use windows::Win32::Globalization::{NormalizationC, NormalizeString};

use crate::decode::{self, Decoded};
use crate::drawing::{self, Drawing};
use crate::gfx::EmbeddedFont;
use crate::loader::{Detail, Source};
use crate::markup::{self, Element, Event, Markup, Tag};
use crate::sorting;
use crate::store::{Bytes, Reach};
use crate::styles::{self, Align, Display, Extent, Extras, Marker, Sheet, Style, Traits};
use crate::tree::{self, kind_of};
use crate::typeset::{is_from_right, MIDDLE};

/// A place in the text. It stays the same whatever the letters and the window look like.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Spot {
    pub chapter: u32,
    /// In UTF-16 units from the beginning of the chapter.
    pub at: u32,
}

#[derive(Default)]
pub struct Book {
    pub title: String,
    pub author: String,
    /// "ko" or "en-US". Empty if the book does not say.
    pub language: String,
    pub right_to_left: bool,
    pub chapters: Vec<Chapter>,
    pub contents: Vec<Entry>,
    pub fonts: BookFonts,
    /// Some of its pictures are drawings.
    is_drawn: bool,
    /// Where the chapters begin when the book is one long text. The length of everything comes last.
    starts: Vec<u64>,
}

/// The fonts that come with a book and that some of its text is written in.
#[derive(Default)]
pub struct BookFonts {
    /// [`Look::font`] is the number of one of them.
    pub embedded: Vec<EmbeddedFont>,
    /// Without them, nobody could read the book. Some have their letters exchanged, and only their fonts know which ones
    /// are meant.
    pub needs_book_font: bool,
}

/// A line in the table of contents.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub title: String,
    pub level: usize,
    pub spot: Spot,
}

#[derive(Default)]
pub struct Chapter {
    pub blocks: Vec<Block>,
    pub length: u32,
    /// Where the links lead to that the runs refer to by their numbers. `None` for places that do not exist.
    pub links: Vec<Option<Link>>,
    anchors: HashMap<String, u32>,
    /// The first heading, or what the document calls itself.
    title: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Inside(Spot),
    /// An address on the internet.
    Outside(String),
}

/// Something that stands below the others: a paragraph, a picture, a row of a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    /// Where it begins in the chapter.
    pub at: u32,
    pub kind: Kind,
    /// Empty space in front of it.
    pub above: f32,
    pub left: f32,
    pub right: f32,
    /// Begins on a new page.
    pub breaks: bool,
    /// Stays on the same page as what follows, like a heading.
    pub keep: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Text(Text),
    Picture(Picture),
    Row(Row),
    /// A line across.
    Rule,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Text {
    pub letters: Vec<u16>,
    /// Of most of its letters.
    pub size: f32,
    pub align: Align,
    /// Of the first line.
    pub indent: f32,
    /// The stretches that look different from the rest.
    pub runs: Vec<Run>,
    /// Little pictures between the letters, each in the place of one.
    pub pictures: Vec<(u32, Picture)>,
    /// The stretches that stay in one line if there is room for them, from the first letter to the one behind the last.
    /// Some of them may share letters.
    pub bonds: Vec<(u32, u32)>,
    /// How some of the letters are read, from the first to the last.
    pub rubies: Vec<Ruby>,
    /// What stands in front of an item in a list.
    pub marker: String,
}

/// Small letters above others that say how those are read. They are no part of the text: whoever looks for the words or
/// copies them does not mean these, and no place in the book is counted with them.
#[derive(Clone, Debug, PartialEq)]
pub struct Ruby {
    pub from: u32,
    pub to: u32,
    pub letters: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Run {
    pub from: u32,
    pub to: u32,
    pub look: Look,
}

/// How letters look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub size: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub mono: bool,
    /// Which of the book's own fonts it is written in.
    pub font: Option<u16>,
    /// 1 for the numbers of notes, -1 for those in formulas.
    pub raised: i8,
    pub link: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub file: u32,
    pub width: Option<Extent>,
    pub height: Option<Extent>,
    /// Between letters, how far it stands above the line that they stand on, if the book says so.
    pub shift: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The widths that the columns of the table would like to have.
    pub widths: Arc<Vec<f32>>,
    pub is_first: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub column: usize,
    /// How many columns it is wide.
    pub span: usize,
    pub text: Text,
}

/// Whether a file is a book, going by its name.
pub fn is_book_file(path: &Path) -> bool {
    kind_of(&path.to_string_lossy()) == tree::Kind::Book
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// There is nothing in it that could be read.
    Empty,
    /// Encrypted by the shop that sold it.
    Protected,
}

/// How large the letters of a [`Ruby`] are, compared to those below.
pub const RUBY_SIZE: f32 = 0.5;

/// What stands for a picture between the letters.
pub const PICTURE: u16 = 0xFFFC;

impl Look {
    pub const PLAIN: Look = Look { size: 1.0, bold: false, italic: false, underline: false, strike: false, mono: false, font: None, raised: 0, link: None };
}

impl Text {
    pub const EMPTY: Text = Text {
        letters: Vec::new(),
        size: 1.0,
        align: Align::Normal,
        indent: 0.0,
        runs: Vec::new(),
        pictures: Vec::new(),
        bonds: Vec::new(),
        rubies: Vec::new(),
        marker: String::new(),
    };

    /// Some of the letters with their looks. Everything else stays behind.
    pub fn part(&self, from: usize, to: usize) -> Text {
        let (first, last) = (from as u32, to as u32);
        Text {
            letters: self.letters[from..to].to_vec(),
            runs: self
                .runs
                .iter()
                .filter(|r| r.from < last && r.to > first)
                .map(|r| Run { from: r.from.max(first) - first, to: r.to.min(last) - first, look: r.look })
                .collect(),
            pictures: self.pictures.iter().filter(|(at, _)| (first..last).contains(at)).map(|(at, p)| (at - first, p.clone())).collect(),
            bonds: self
                .bonds
                .iter()
                .map(|(from, to)| ((*from).max(first), (*to).min(last)))
                .filter(|(from, to)| from + 1 < *to)
                .map(|(from, to)| (from - first, to - first))
                .collect(),
            rubies: self
                .rubies
                .iter()
                .filter(|r| (first..last).contains(&r.from))
                .map(|r| Ruby { from: r.from - first, to: r.to.min(last) - first, letters: r.letters.clone() })
                .collect(),
            marker: String::new(),
            ..*self
        }
    }

    /// The same in several texts if it is too long for one, because each of them is always set as a whole.
    pub fn in_parts(mut self) -> Vec<Text> {
        let all = self.letters.len();
        if all <= LONGEST {
            return vec![self];
        }
        let (mut parts, mut from) = (Vec::new(), 0);
        while from < all {
            let end = if all - from > LONGEST { from + end_of_sentence(&self.letters[from..from + LONGEST]) } else { all };
            let indent = if from == 0 { self.indent } else { 0.0 };
            parts.push(Text { marker: std::mem::take(&mut self.marker), indent, ..self.part(from, end) });
            from = end;
        }
        parts
    }

    fn is_blank(&self) -> bool {
        // The other two are the ones that must not break, and those as wide as a Chinese letter.
        self.letters.iter().all(|c| matches!(*c, 0x20 | 0xA0 | 0x3000))
    }

    /// About how much room it needs if every line is as long as it likes. Rather a little too much.
    fn width(&self) -> f32 {
        // Where more is above some letters than fits there, these move apart.
        let more = |r: &Ruby| (self.width_of(&r.letters) * RUBY_SIZE - self.width_of(&self.letters[r.from as usize..r.to as usize])).max(0.0);
        self.width_of(&self.letters) + self.rubies.iter().map(more).sum::<f32>()
    }

    /// The same for some of its letters.
    pub fn width_of(&self, letters: &[u16]) -> f32 {
        let wide = |letter: &u16| match u8::try_from(*letter) {
            Ok(b' ' | 0xA0) => 0.3,
            Ok(b'm' | b'w' | b'M' | b'W' | b'@' | b'%') => 0.95,
            Ok(b'A'..=b'Z') => 0.75,
            Ok(b'0'..=b'9') => 0.65,
            Ok(_) => 0.58,
            // Marks for the direction are not seen at all.
            Err(_) if is_guide(*letter) => 0.0,
            // Those of Korean are twice as wide as most others.
            Err(_) => if *letter < 0x1100 { 0.65 } else { 1.0 },
        };
        let line = |line: &[u16]| line.iter().map(wide).sum::<f32>() * self.size;
        letters.split(|c| *c == '\n' as u16).map(line).fold(0.0, f32::max)
    }
}

impl Picture {
    /// Width and height of a picture between letters of this size, and how far it reaches up from the line that they stand
    /// on. It must not be much higher than they are.
    pub fn small_size(&self, letters: f32) -> [f32; 3] {
        let ems = |extent| if let Some(Extent::Ems(length)) = extent { length.max(0.0) } else { letters };
        let (width, height) = (ems(self.width), ems(self.height));
        let by = (letters * 1.3 / height.max(0.01)).min(1.0);
        let (width, height) = (width * by, height * by);
        let middle = height / 2.0 + letters * MIDDLE;
        // Whatever the book says, it stays within its line.
        let up = self.shift.map_or(middle, |shift| height + shift * by).clamp(height - letters * 0.5, letters * 1.2);
        [width, height, up]
    }
}

impl Block {
    /// How many places it takes up in the chapter.
    pub fn length(&self) -> u32 {
        self.texts().map(|(_, text)| text.letters.len() as u32).sum::<u32>().max(1)
    }

    /// The texts in it, with their places in the chapter.
    pub fn texts(&self) -> impl Iterator<Item = (u32, &Text)> {
        let (one, cells) = match &self.kind {
            Kind::Text(text) => (Some(text), [].as_slice()),
            Kind::Row(row) => (None, row.cells.as_slice()),
            _ => (None, [].as_slice()),
        };
        let mut at = self.at;
        one.into_iter().chain(cells.iter().map(|c| &c.text)).map(move |text| {
            let here = at;
            at += text.letters.len() as u32;
            (here, text)
        })
    }

    fn texts_mut(&mut self) -> Vec<&mut Text> {
        match &mut self.kind {
            Kind::Text(text) => vec![text],
            Kind::Row(row) => row.cells.iter_mut().map(|c| &mut c.text).collect(),
            _ => Vec::new(),
        }
    }
}

impl Chapter {
    /// A chapter without links, made of blocks that do not know yet where they begin.
    pub fn of(mut blocks: Vec<Block>) -> Chapter {
        let mut length = 0;
        for block in &mut blocks {
            block.at = length;
            length += block.length();
        }
        Chapter { blocks, length: length.max(1), ..Chapter::default() }
    }

    /// How much of a book this is, compared to other chapters. A picture takes as long to turn over as a page of letters.
    fn weight(&self) -> u64 {
        self.length as u64 + 400 * self.blocks.iter().filter(|b| matches!(b.kind, Kind::Picture(_))).count() as u64
    }

    /// The picture, if there is nothing else.
    pub fn plate(&self) -> Option<&Picture> {
        match self.blocks.as_slice() {
            [Block { kind: Kind::Picture(picture), .. }] => Some(picture),
            _ => None,
        }
    }

    /// Up to version 1.4 pronunciations stood in brackets among the letters. This finds a place again that was written down
    /// then.
    pub fn place_now(&self, before: u32) -> u32 {
        let rubies = self.blocks.iter().flat_map(|b| b.texts()).flat_map(|(at, text)| text.rubies.iter().map(move |r| (at + r.to, r.letters.len() as u32 + 2)));
        let mut gone = 0;
        for (at, length) in rubies {
            if before <= at + gone {
                break;
            }
            if before < at + gone + length {
                return at;
            }
            gone += length;
        }
        before - gone
    }

    /// The block that holds this place.
    pub fn block_at(&self, at: u32) -> usize {
        self.blocks.partition_point(|b| b.at <= at).saturating_sub(1)
    }
}

impl Book {
    /// A book that does not come from the files of one.
    pub fn of(language: &str, chapters: Vec<Chapter>, contents: Vec<Entry>) -> Book {
        let mut book = Book { language: language.to_string(), chapters, contents, ..Book::default() };
        book.measure();
        book
    }

    /// Finds out where the chapters begin.
    fn measure(&mut self) {
        self.starts = vec![0];
        for chapter in &self.chapters {
            self.starts.push(self.starts.last().unwrap() + chapter.weight());
        }
    }

    /// How much of the book is before this place, from 0 to 1.
    pub fn fraction(&self, spot: Spot) -> f32 {
        let Some(chapter) = self.chapters.get(spot.chapter as usize) else { return 0.0 };
        let within = spot.at as f64 / chapter.length.max(1) as f64 * chapter.weight() as f64;
        ((self.starts[spot.chapter as usize] as f64 + within) / self.starts.last().copied().unwrap_or(0).max(1) as f64) as f32
    }

    pub fn spot_at(&self, fraction: f32) -> Spot {
        let all = self.starts.last().copied().unwrap_or(0);
        let wanted = fraction.clamp(0.0, 1.0) as f64 * all as f64;
        let number = self.starts.partition_point(|s| *s as f64 <= wanted).clamp(1, self.chapters.len().max(1)) - 1;
        let Some(chapter) = self.chapters.get(number) else { return Spot::default() };
        let within = (wanted - self.starts[number] as f64) / chapter.weight().max(1) as f64;
        // A letter must not be lost because the numbers are not exact.
        let at = (within * chapter.length as f64 + 1e-3) as u32;
        Spot { chapter: number as u32, at: at.min(chapter.length.saturating_sub(1)) }
    }

    /// The line of the contents that a place belongs to.
    pub fn entry_at(&self, spot: Spot) -> Option<usize> {
        let before = self.contents.iter().enumerate().filter(|(_, e)| e.spot <= spot);
        // Of several that lead to the same place, the last one is the most exact.
        before.max_by_key(|(i, e)| (e.spot, *i)).map(|(i, _)| i)
    }

    /// The pictures of a book that has hardly anything else, like a comic.
    pub fn only_pictures(&self) -> Option<Vec<u32>> {
        let picture = |block: &Block| if let Kind::Picture(picture) = &block.kind { Some(picture.file) } else { None };
        let filled = self.chapters.iter().filter(|c| !c.blocks.is_empty());
        let (drawn, written): (Vec<&Chapter>, Vec<&Chapter>) = filled.partition(|c| c.blocks.iter().all(|b| picture(b).is_some()));
        let pictures: Vec<u32> = drawn.iter().flat_map(|c| &c.blocks).filter_map(picture).collect();
        // A page about the publisher does not make it something to read. Whoever only knows photos cannot show drawings.
        let is_little = written.len() * 10 <= pictures.len() && written.iter().map(|c| c.length as usize).sum::<usize>() < pictures.len() * 100;
        (pictures.len() > 1 && is_little && !self.is_drawn).then_some(pictures)
    }
}

// ---- files ----

/// The files that a book consists of.
pub struct Files {
    numbers: HashMap<String, u32>,
    read: Box<dyn Fn(u32) -> Option<Bytes> + Send + Sync>,
    /// Reads only the beginning, if there is a way to do that. See [`Files::with_starts`].
    read_start: Option<ReadStart>,
    /// The sizes of pictures in pixels, as far as anybody has asked for them.
    sizes: Mutex<HashMap<u32, (f32, f32)>>,
    /// Drawings that stand in the middle of a document instead of having a file, and the paths of the documents.
    drawings: Mutex<Vec<(String, Bytes)>>,
}

type ReadStart = Box<dyn Fn(u32, usize) -> Option<Bytes> + Send + Sync>;

/// Pictures tell their size somewhere in here, unless a photo has a large preview or color profile in front of it.
const START: usize = 64 << 10;

/// The numbers of these drawings begin here.
const DRAWN: u32 = 1 << 31;

impl Files {
    pub fn new(paths: impl Iterator<Item = (String, u32)>, read: impl Fn(u32) -> Option<Bytes> + Send + Sync + 'static) -> Files {
        let numbers = paths.map(|(path, number)| (key(&path), number)).collect();
        Files { numbers, read: Box::new(read), read_start: None, sizes: Mutex::default(), drawings: Mutex::default() }
    }

    /// Finds out the sizes of pictures without reading all of them. `read_start` gets the number of a file and has to return
    /// at least so many bytes from its beginning, or everything if there are fewer.
    pub fn with_starts(self, read_start: impl Fn(u32, usize) -> Option<Bytes> + Send + Sync + 'static) -> Files {
        Files { read_start: Some(Box::new(read_start)), ..self }
    }

    /// For something that is a single file itself.
    pub fn none() -> Files {
        Files::new(std::iter::empty(), |_| None)
    }

    pub fn is_empty(&self) -> bool {
        self.numbers.is_empty()
    }

    pub fn read(&self, number: u32) -> Option<Bytes> {
        match number.checked_sub(DRAWN) {
            Some(at) => lock(&self.drawings).get(at as usize).map(|(_, svg)| svg.clone()),
            None => (self.read)(number),
        }
    }

    /// The size of a picture in pixels, as far as that is known without looking at all of it.
    pub fn size_of(&self, number: u32) -> Option<(f32, f32)> {
        if let Some(size) = lock(&self.sizes).get(&number) {
            return Some(*size);
        }
        let size = self.find_size(number)?;
        lock(&self.sizes).insert(number, size);
        Some(size)
    }

    fn find_size(&self, number: u32) -> Option<(f32, f32)> {
        let told = |data: &[u8]| decode::size_of(data).map(|(w, h)| (w as f32, h as f32));
        let start = match &self.read_start {
            Some(read_start) if number < DRAWN => Some(read_start(number, START)?),
            _ => None,
        };
        if let Some(size) = start.as_ref().and_then(|start| told(start)) {
            return Some(size);
        }
        // Drawings are needed as a whole, and so are photos with too much in front of their size.
        let data = match start.filter(|start| start.len() < START) {
            Some(whole) => whole,
            None => self.read(number)?,
        };
        Drawing::read(&data).map(|drawing| drawing.size()).or_else(|| told(&data))
    }

    /// Gives a number to a drawing that stands in a document.
    fn keep(&self, document: &str, svg: String) -> u32 {
        let mut drawings = lock(&self.drawings);
        drawings.push((document.to_string(), Arc::new(svg.into_bytes())));
        DRAWN + drawings.len() as u32 - 1
    }

    /// Where a file is, or the document that a drawing stands in.
    fn path(&self, number: u32) -> String {
        let path = match number.checked_sub(DRAWN) {
            Some(at) => lock(&self.drawings).get(at as usize).map(|(path, _)| path.clone()),
            None => self.numbers.iter().find(|(_, n)| **n == number).map(|(path, _)| path.clone()),
        };
        path.unwrap_or_default()
    }

    fn find(&self, path: &str) -> Option<u32> {
        self.numbers.get(&key(path)).copied()
    }

    fn text(&self, path: &str) -> Option<String> {
        // The longest books have a third of that in all of their files together.
        const LARGEST: usize = 32 << 20;
        let data = self.read(self.find(path)?)?;
        (data.len() <= LARGEST).then(|| markup::text_of(&data))
    }

    /// The first files with this ending, in the order that people would put them.
    fn with_ending(&self, endings: &[&str]) -> Vec<String> {
        let mut found: Vec<String> = self.numbers.keys().filter(|p| endings.iter().any(|e| p.ends_with(e))).cloned().collect();
        found.sort_by_cached_key(|p| names::sort_key(p));
        found
    }
}

impl Source for Files {
    fn load(&self, number: u32, detail: Detail, _: Reach, stop: &Control) -> Option<Decoded> {
        let data = self.read(number).filter(|_| !stop.is_cancelled())?;
        let mut decoded = match Drawing::read(&data) {
            Some(drawing) => {
                let path = self.path(number);
                let find = |reference: &str| self.read(self.find(&resolve(&path, reference).0)?);
                let (width, height) = drawing.size();
                // They are sharp in every size.
                let by = if let Detail::Fit(w, h) = detail { (w as f32 / width).min(h as f32 / height) } else { 1.0 };
                let whole = |length: f32| length.round().clamp(1.0, 8192.0) as u32;
                let pixels = drawing.draw((whole(width * by), whole(height * by)), &find, stop).ok()?;
                Decoded { width: whole(width), height: whole(height), frames: vec![(pixels, 0.0)], content: None, is_ink: false, is_short: false, is_drawing: true, reel: None }
            }
            None => decode::decode(&data, detail).ok()?,
        };
        decoded.is_ink = decoded.frames.len() == 1 && drawing::is_ink(&decoded.frames[0].0);
        Some(decoded)
    }
}

/// Programs disagree about capitals, and those on a Mac take Korean syllables apart.
fn key(path: &str) -> String {
    let lower = path.trim_start_matches('/').to_lowercase();
    if lower.is_ascii() { lower } else { composed(&lower).unwrap_or(lower) }
}

fn composed(text: &str) -> Option<String> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let most = NormalizeString(NormalizationC, &wide, None);
        let mut buffer = vec![0; usize::try_from(most).ok()?];
        let length = NormalizeString(NormalizationC, &wide, Some(&mut buffer));
        String::from_utf16(buffer.get(..usize::try_from(length).ok()?)?).ok().filter(|t| !t.is_empty())
    }
}

/// What a reference in a document stands for: a file, and the name of a place in it.
fn resolve(document: &str, reference: &str) -> (String, String) {
    let (path, anchor) = reference.trim().split_once('#').unwrap_or((reference.trim(), ""));
    let path = without_percents(path.split('?').next().unwrap_or_default());
    if path.is_empty() {
        return (document.to_string(), without_percents(anchor));
    }
    let folder = document.rsplit_once('/').map_or("", |(folder, _)| folder);
    let mut parts: Vec<&str> = if path.starts_with('/') { Vec::new() } else { folder.split('/').filter(|p| !p.is_empty()).collect() };
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    (parts.join("/"), without_percents(anchor))
}

fn without_percents(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        let code = after.get(..2).filter(|_| *first == b'%').and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        bytes.push(code.unwrap_or(*first));
        rest = if code.is_some() { &after[2..] } else { after };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---- the book as a whole ----

impl Book {
    pub fn read(files: &Files) -> Result<Book, Fault> {
        let tree = |path: &str| files.text(path).map(|text| Element::read(Markup::xml(&text)));
        let named = tree("META-INF/container.xml").and_then(|c| Some(resolve("", c.find("rootfile")?.get("full-path")?).0));
        let package = named.filter(|p| files.find(p).is_some()).or_else(|| files.with_ending(&[".opf"]).into_iter().next());
        let mut book = Book::default();
        let mut paths = Vec::new();
        let mut contents = Vec::new();
        if let Some((path, package)) = package.and_then(|p| tree(&p).map(|t| (p, t))) {
            let values = |name: &str| package.all(name).iter().map(|e| e.text()).filter(|t| !t.is_empty()).collect::<Vec<_>>();
            book.title = values("title").into_iter().next().unwrap_or_default();
            book.author = values("creator").into_iter().take(3).collect::<Vec<_>>().join(", ");
            book.language = values("language").into_iter().next().unwrap_or_default();

            let items = package.find("manifest").map(|m| m.all("item")).unwrap_or_default();
            let path_of = |item: &Element| item.get("href").map(|href| resolve(&path, href).0);
            let by_id: HashMap<&str, &Element> = items.iter().filter_map(|i| Some((i.get("id")?, *i))).collect();
            let spine = package.find("spine");
            book.right_to_left = spine.and_then(|s| s.get("page-progression-direction")) == Some("rtl");
            let order = spine.map(|s| s.all("itemref")).unwrap_or_default();
            paths = order.iter().filter_map(|r| path_of(by_id.get(r.get("idref")?)?)).filter(|p| files.find(p).is_some()).collect();

            let nav = items.iter().find(|i| i.get("properties").is_some_and(|p| p.split_whitespace().any(|p| p == "nav")));
            if let Some(nav) = nav.and_then(|i| path_of(i)) {
                contents = files.text(&nav).map(|text| from_nav(&nav, &Element::read(Markup::html(&text)))).unwrap_or_default();
            }
            if contents.is_empty() {
                let old = spine.and_then(|s| by_id.get(s.get("toc")?).copied());
                let old = old.or_else(|| items.iter().find(|i| i.get("media-type") == Some("application/x-dtbncx+xml")).copied());
                if let Some(ncx) = old.and_then(path_of) {
                    contents = tree(&ncx).map(|tree| from_ncx(&ncx, &tree)).unwrap_or_default();
                }
            }
        }
        if paths.is_empty() {
            // Not a proper book, but there may be something to read all the same.
            paths = files.with_ending(&[".xhtml", ".html", ".htm"]);
        }
        let locked = locked_files(tree("META-INF/encryption.xml"));
        if paths.iter().any(|p| locked.contains(&key(p))) {
            return Err(Fault::Protected);
        }

        let sheets = Sheets::default();
        let drafts: Mutex<Vec<Option<Draft>>> = Mutex::new(paths.iter().map(|_| None).collect());
        let numbers: Vec<usize> = (0..paths.len()).collect();
        util::for_each_parallel(&numbers, util::cpu_count().min(8), |i| {
            let draft = document(files, &sheets, &paths[*i]);
            lock(&drafts)[*i] = Some(draft);
        });
        let drafts: Vec<Draft> = drafts.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().flatten().collect();
        // The pages of a comic can often be read when the pictures on them cannot.
        let locked: HashSet<u32> = locked.iter().filter_map(|path| files.numbers.get(path)).copied().collect();
        let is_locked = |block: &Block| matches!(&block.kind, Kind::Picture(picture) if locked.contains(&picture.file));
        if drafts.iter().flat_map(|d| &d.chapter.blocks).any(is_locked) {
            return Err(Fault::Protected);
        }
        if drafts.iter().all(|d| d.chapter.blocks.is_empty()) {
            return Err(Fault::Empty);
        }

        // Only now is it known where everything is.
        let mut chapters = HashMap::new();
        for (number, path) in paths.iter().enumerate() {
            chapters.entry(key(path)).or_insert(number);
        }
        let find = |(path, anchor): &(String, String)| {
            let number = *chapters.get(&key(path))?;
            Some(Spot { chapter: number as u32, at: drafts[number].chapter.anchors.get(anchor).copied().unwrap_or(0) })
        };
        let links: Vec<Vec<Option<Link>>> = drafts
            .iter()
            .map(|draft| {
                let link = |target: &Target| match target {
                    Target::Outside(address) => Some(Link::Outside(address.clone())),
                    Target::Inside(place) => find(place).map(Link::Inside),
                };
                draft.targets.iter().map(link).collect()
            })
            .collect();
        book.contents = lines(&contents, &find);
        if book.contents.is_empty() {
            let titled = drafts.iter().enumerate().filter(|(_, d)| !d.chapter.title.is_empty());
            let entry = |(number, draft): (usize, &Draft)| Entry {
                title: draft.chapter.title.clone(),
                level: 0,
                spot: Spot { chapter: number as u32, at: 0 },
            };
            book.contents = titled.map(entry).collect();
        }
        for title in book.contents.iter_mut().map(|e| &mut e.title).chain([&mut book.title, &mut book.author]) {
            keep_direction(title);
        }
        book.chapters = drafts.into_iter().zip(links).map(|(draft, links)| Chapter { links, ..draft.chapter }).collect();
        let drawings: HashSet<u32> = files.numbers.iter().filter(|(path, _)| path.ends_with(".svg")).map(|(_, number)| *number).collect();
        let is_drawing = |block: &Block| matches!(&block.kind, Kind::Picture(p) if p.file >= DRAWN || drawings.contains(&p.file));
        book.is_drawn = book.chapters.iter().flat_map(|c| &c.blocks).any(is_drawing);
        even_out(&mut book.chapters);
        book.fonts = fonts_of(&mut book.chapters, files, sheets);
        book.measure();
        Ok(book)
    }
}

/// Files that only the shop's own program can read. Fonts are often scrambled as well, but those just cannot be used then.
fn locked_files(list: Option<Element>) -> Vec<String> {
    const FOR_FONTS: [&str; 2] = ["http://www.idpf.org/2008/embedding", "http://ns.adobe.com/pdf/enc#RC"];
    let Some(list) = list else { return Vec::new() };
    let locked = |data: &&Element| {
        let method = data.children().find(|c| c.name == "encryptionmethod").and_then(|m| m.get("algorithm"));
        !method.is_some_and(|m| FOR_FONTS.contains(&m))
    };
    let path = |data: &Element| data.find("cipherreference")?.get("uri").map(|uri| key(&resolve("", uri).0));
    list.all("encrypteddata").into_iter().filter(locked).filter_map(path).collect()
}

/// Gets the fonts that the text is written in. Those that nobody can read are left out, and from then on the text knows
/// nothing about them.
fn fonts_of(chapters: &mut [Chapter], files: &Files, sheets: Sheets) -> BookFonts {
    /// Korean fonts have about 10 MB. Everything beyond that would only fill the memory.
    const LARGEST: usize = 32 << 20;
    const LARGEST_TOGETHER: usize = 64 << 20;
    const MOST: usize = 16;
    let written: Vec<u32> = sheets.fonts.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut letters: HashMap<u16, Letters> = HashMap::new();
    for (_, text) in chapters.iter().flat_map(|c| &c.blocks).flat_map(|b| b.texts()) {
        for run in &text.runs {
            if let Some(font) = run.look.font {
                letters.entry(font).or_default().count(&text.letters[run.from as usize..run.to as usize]);
            }
        }
    }
    // If there are too many, those with the least text can be done without. The order does not depend on the threads.
    let mut wanted: Vec<u16> = letters.keys().copied().collect();
    sorting::sort_by_key(&mut wanted, |font| (std::cmp::Reverse(letters[font].all), written[*font as usize]));
    let (mut embedded, mut numbers, mut room) = (Vec::new(), HashMap::new(), LARGEST_TOGETHER);
    for font in wanted.into_iter().take(MOST) {
        let read = files.read(written[font as usize]).and_then(|data| EmbeddedFont::read(&data, LARGEST.min(room)).ok());
        if let Some(read) = read {
            room -= read.size;
            numbers.insert(font, embedded.len() as u16);
            embedded.push(read);
        }
    }
    for text in chapters.iter_mut().flat_map(|c| &mut c.blocks).flat_map(|b| b.texts_mut()) {
        text.runs.iter_mut().for_each(|run| run.look.font = run.look.font.and_then(|font| numbers.get(&font).copied()));
    }

    let used = || numbers.keys().map(|font| &letters[font]);
    let together = used().fold(Letters::default(), |all, one| all.and(one));
    let vanishing: usize = sheets.vanishing.into_inner().unwrap_or_else(|e| e.into_inner()).values().sum();
    // Many rules that hide something are there to mislead whoever copies the text.
    let is_guarded = !embedded.is_empty() && vanishing >= 50;
    BookFonts { needs_book_font: is_guarded || used().chain([&together]).any(Letters::is_cipher), embedded }
}

/// What the text in one font consists of, as far as it is saved.
#[derive(Clone, Copy, Default)]
struct Letters {
    all: usize,
    syllables: usize,
    /// Of these, those that every Korean text is full of.
    common: usize,
    /// Signs that mean nothing without their font.
    private: usize,
}

impl Letters {
    fn count(&mut self, letters: &[u16]) {
        const COMMON: &str = "이가은는을를의에서으로와과도만부터까지하한할해했합히있없되된될것수그저우리나너다요네고며면어아여야기대보주말생각사람시간일년월때곳안밖위래앞뒤";
        static KNOWN: LazyLock<HashSet<u16>> = LazyLock::new(|| COMMON.encode_utf16().collect());
        self.all += letters.len();
        for letter in letters {
            match letter {
                0xAC00..=0xD7A3 => {
                    self.syllables += 1;
                    self.common += KNOWN.contains(letter) as usize;
                }
                0xE000..=0xF8FF => self.private += 1,
                _ => {}
            }
        }
    }

    fn and(self, other: &Letters) -> Letters {
        Letters {
            all: self.all + other.all,
            syllables: self.syllables + other.syllables,
            common: self.common + other.common,
            private: self.private + other.private,
        }
    }

    /// Whether other letters are meant than those that are written. About half of all Korean syllables are common ones, but
    /// hardly any if they have been exchanged. A few of them could just as well be names.
    fn is_cipher(&self) -> bool {
        self.syllables >= 100 && (self.common as f32) < self.syllables as f32 * 0.15 || self.private >= 16
    }
}

/// A line of the contents, and what is below it.
struct Line {
    title: String,
    target: Option<(String, String)>,
    below: Vec<Line>,
}

/// The contents of newer books are a list like any other.
fn from_nav(path: &str, tree: &Element) -> Vec<Line> {
    fn items(path: &str, list: &Element) -> Vec<Line> {
        let line = |item: &Element| {
            let label = item.children().find(|c| matches!(c.name.as_str(), "a" | "span")).or_else(|| item.find("a"));
            Line {
                title: label.map(|l| l.text()).unwrap_or_default(),
                target: label.and_then(|l| l.get("href")).map(|href| resolve(path, href)),
                below: item.children().filter(|c| c.name == "ol").flat_map(|ol| items(path, ol)).collect(),
            }
        };
        list.children().filter(|c| c.name == "li").map(line).collect()
    }
    let all = tree.all("nav");
    let is_contents = |nav: &&&Element| nav.get("epub:type").is_some_and(|t| t.split_whitespace().any(|t| t == "toc"));
    let nav = all.iter().find(is_contents).or(all.first());
    nav.and_then(|nav| nav.find("ol")).map(|ol| items(path, ol)).unwrap_or_default()
}

/// Those of older books have a file and elements of their own.
fn from_ncx(path: &str, tree: &Element) -> Vec<Line> {
    fn points(path: &str, around: &Element) -> Vec<Line> {
        let line = |point: &Element| Line {
            title: point.children().find(|c| c.name == "navlabel").map(|l| l.text()).unwrap_or_default(),
            target: point.children().find(|c| c.name == "content").and_then(|c| c.get("src")).map(|src| resolve(path, src)),
            below: points(path, point),
        };
        around.children().filter(|c| c.name == "navpoint").map(line).collect()
    }
    tree.find("navmap").map(|map| points(path, map)).unwrap_or_default()
}

/// The contents in one list. Lines that lead nowhere themselves lead to what is below them.
fn lines(contents: &[Line], find: &dyn Fn(&(String, String)) -> Option<Spot>) -> Vec<Entry> {
    fn add(lines: &[Line], level: usize, find: &dyn Fn(&(String, String)) -> Option<Spot>, all: &mut Vec<Entry>) {
        for line in lines {
            let own = all.len();
            let spot = line.target.as_ref().and_then(find);
            let has_title = !line.title.is_empty();
            if has_title {
                all.push(Entry { title: line.title.clone(), level, spot: spot.unwrap_or_default() });
            }
            add(&line.below, level + has_title as usize, find, all);
            if has_title && spot.is_none() {
                match all.get(own + 1).map(|below| below.spot) {
                    Some(spot) => all[own].spot = spot,
                    None => {
                        all.remove(own);
                    }
                }
            }
        }
    }
    let mut all = Vec::new();
    add(contents, 0, find, &mut all);
    all
}

/// Titles are shown in lines that begin on the left. In Hebrew and Arabic, question marks would end up on the wrong side
/// of the words there, unless marks that nobody sees stand around both of them.
fn keep_direction(title: &mut String) {
    const FROM_RIGHT: char = '\u{200F}';
    if is_from_right(&title.encode_utf16().collect::<Vec<_>>()) {
        *title = format!("{FROM_RIGHT}{title}{FROM_RIGHT}");
    }
}

/// Books are written for letters of many sizes. Here, whatever most of the text is written in is normal.
fn even_out(chapters: &mut [Chapter]) {
    let mut letters: HashMap<u32, usize> = HashMap::new();
    for (_, text) in chapters.iter().flat_map(|c| &c.blocks).flat_map(|b| b.texts()) {
        *letters.entry((text.size * 100.0).round() as u32).or_default() += text.letters.len();
    }
    let usual = letters.into_iter().max_by_key(|(size, count)| (*count, *size)).map_or(1.0, |(size, _)| size as f32 / 100.0);
    // Rounded, so that what was the same stays the same.
    let even = |length: f32| (length / usual * 100.0).round() / 100.0;
    for block in chapters.iter_mut().flat_map(|c| &mut c.blocks) {
        for length in [&mut block.above, &mut block.left, &mut block.right] {
            *length = even(*length);
        }
        if let Kind::Row(row) = &mut block.kind {
            row.widths = Arc::new(row.widths.iter().map(|w| even(*w)).collect());
        }
        for text in block.texts_mut() {
            text.size = even(text.size).clamp(0.6, 3.0);
            text.indent = even(text.indent);
            // Lines are as high as the size of the paragraph asks for.
            text.runs.iter_mut().for_each(|r| r.look.size = even(r.look.size).clamp(text.size * 0.5, text.size * 1.35));
            for (_, picture) in &mut text.pictures {
                for extent in [&mut picture.width, &mut picture.height].into_iter().flatten() {
                    if let Extent::Ems(length) = extent {
                        *length /= usual;
                    }
                }
                picture.shift = picture.shift.map(|shift| shift / usual);
            }
        }
    }
    chapters.iter_mut().for_each(|c| find_headings(&mut c.blocks));
}

/// Many books have headings that nothing but their looks give away: they are short, and larger or bolder than the rest.
fn find_headings(blocks: &mut [Block]) {
    const LONGEST: usize = 60;
    let is_heading = |block: &Block| {
        let Kind::Text(text) = &block.kind else { return false };
        let is_bold = |at: u32| text.runs.iter().any(|r| r.look.bold && (r.from..r.to).contains(&at));
        let mut letters = (0..).zip(&text.letters).filter(|(_, letter)| **letter != ' ' as u16);
        let is_short = text.letters.len() <= LONGEST && text.marker.is_empty() && !text.is_blank();
        is_short && (text.size >= 1.2 || letters.all(|(at, _)| is_bold(at)))
    };
    let mut at = 0;
    while at < blocks.len() {
        let count = blocks[at..].iter().take_while(|b| is_heading(b)).count();
        // Below a picture, it is what the picture is called. More than a few are a list, or the page with the title.
        let is_below_picture = at > 0 && matches!(blocks[at - 1].kind, Kind::Picture(_));
        if count <= 3 && !is_below_picture {
            blocks[at..at + count].iter_mut().for_each(|b| b.keep = true);
        }
        at += count + 1;
    }
}

// ---- one document ----

#[derive(Default)]
struct Draft {
    chapter: Chapter,
    targets: Vec<Target>,
}

enum Target {
    Outside(String),
    /// A file and the name of a place in it.
    Inside((String, String)),
}

/// Style sheets that have been read already.
#[derive(Default)]
struct Sheets {
    /// By the names of all their files.
    known: Mutex<HashMap<String, Arc<Sheet>>>,
    /// The files of their fonts. In the sheets and in the text, the places in this list stand for them.
    fonts: Mutex<Vec<u32>>,
    /// How many rules of each make letters vanish.
    vanishing: Mutex<HashMap<String, usize>>,
}

enum Css {
    File(String),
    /// Stands in a document itself. Its references begin in the folder of that.
    Written { folder: String, css: String },
}

impl Sheets {
    fn get(&self, files: &Files, sources: &[Css]) -> Arc<Sheet> {
        let mut name = String::new();
        for source in sources {
            let (folder, text) = match source {
                Css::File(path) => ("", path),
                Css::Written { folder, css } => (folder.as_str(), css),
            };
            name.extend([folder, "\n", text, "\n"]);
        }
        if let Some(sheet) = lock(&self.known).get(&name) {
            return sheet.clone();
        }
        let (mut sheet, mut visited) = (Sheet::default(), HashSet::new());
        for source in sources {
            match source {
                Css::File(path) => self.add_file(&mut sheet, files, path, 0, &mut visited),
                Css::Written { folder, css } => self.add(&mut sheet, files, folder, css, css),
            }
        }
        let sheet = Arc::new(sheet);
        lock(&self.known).insert(name, sheet.clone());
        sheet
    }

    /// `visited` holds the files that are in the sheet already. Two of them may name each other, and a few that name the next
    /// ones many times would stand for millions.
    fn add_file(&self, sheet: &mut Sheet, files: &Files, path: &str, depth: usize, visited: &mut HashSet<String>) {
        if depth >= 4 || !visited.insert(key(path)) {
            return;
        }
        let Some(css) = files.text(path) else { return };
        for other in styles::imports(&css) {
            self.add_file(sheet, files, &resolve(path, &other).0, depth + 1, visited);
        }
        self.add(sheet, files, path, &css, &key(path));
    }

    /// `path` is where the references in it begin, and `name` is the same whenever the same rules are added once more.
    fn add(&self, sheet: &mut Sheet, files: &Files, path: &str, css: &str, name: &str) {
        let Extras { fonts, vanishing } = sheet.add(css);
        if vanishing > 0 {
            lock(&self.vanishing).insert(name.to_string(), vanishing);
        }
        for face in fonts {
            let file = face.sources.iter().find_map(|source| files.find(&resolve(path, source).0));
            if let Some(number) = file.and_then(|file| self.number_of(file)) {
                sheet.add_font(&face, number);
            }
        }
    }

    /// Two references to the same file mean the same font.
    fn number_of(&self, file: u32) -> Option<u16> {
        let mut fonts = lock(&self.fonts);
        let known = fonts.iter().position(|f| *f == file);
        let number = known.unwrap_or(fonts.len()).try_into().ok()?;
        if known.is_none() {
            fonts.push(file);
        }
        Some(number)
    }
}


fn document(files: &Files, sheets: &Sheets, path: &str) -> Draft {
    if let Some(file) = files.find(path).filter(|_| names::extension(path) != "svg" && kind_of(path) == tree::Kind::Image) {
        let picture = Kind::Picture(Picture { file, width: None, height: None, shift: None });
        let block = Block { at: 0, kind: picture, above: 0.0, left: 0.0, right: 0.0, breaks: false, keep: false };
        return Draft { chapter: Chapter { blocks: vec![block], length: 1, ..Default::default() }, targets: Vec::new() };
    }
    // Encrypted text looks like anything but text.
    let Some(text) = files.text(path).filter(|t| !t.contains('\0')) else { return Draft::default() };

    let (mut css, mut title) = (Vec::new(), String::new());
    let mut inside = String::new();
    let mut events = Markup::html(&text);
    let (mut root, mut body) = (None, None);
    for event in events.by_ref() {
        match event {
            Event::Open(tag) if tag.name == "body" => {
                body = Some(tag);
                break;
            }
            Event::Open(tag) if tag.name == "html" => root = Some(tag),
            Event::Open(tag) if tag.name == "link" => {
                let rel = tag.get("rel").unwrap_or_default().to_ascii_lowercase();
                if let Some(href) = tag.get("href").filter(|_| rel.contains("stylesheet") && !rel.contains("alternate")) {
                    css.push(Css::File(resolve(path, &href).0));
                }
            }
            Event::Open(tag) => inside = if tag.is_empty { String::new() } else { tag.name },
            Event::Close(_) => inside.clear(),
            Event::Text(text) if inside == "style" => {
                let folder = path.rfind('/').map_or("", |end| &path[..=end]).to_string();
                css.push(Css::Written { folder, css: text.into_owned() });
            }
            Event::Text(text) if inside == "title" => title.push_str(&text),
            Event::Text(_) => {}
        }
    }
    let mut builder = Builder::new(files, sheets.get(files, &css), path);
    match body {
        // Rules for the whole document are for its root.
        Some(body) => root.into_iter().chain([body]).for_each(|tag| builder.enter(&tag)),
        None => events = Markup::html(&text),
    }
    while let Some(event) = events.next() {
        match event {
            Event::Open(tag) if tag.name == "svg" && !tag.is_empty && builder.is_new_drawing(&events) => {
                builder.drawing(&tag, events.inside("svg"));
            }
            // What is inside is only for those who cannot show the picture.
            Event::Open(mut tag) if tag.name == "object" && !tag.is_empty && builder.picture_in(&tag).is_some() => {
                events.inside("object");
                tag.is_empty = true;
                builder.enter(&tag);
            }
            Event::Open(tag) => builder.enter(&tag),
            Event::Close(name) => builder.leave(&name),
            Event::Text(text) => builder.text(&text),
        }
    }
    let mut draft = builder.finish();
    if draft.chapter.title.is_empty() {
        draft.chapter.title = markup::in_one_line(&title);
    }
    draft
}

/// Nobody writes elements this deep into each other.
const DEEPEST: usize = 150;

/// A paragraph with more letters is cut into several, because they are always set as a whole.
const LONGEST: usize = 6000;

/// Puts the text of a document together.
struct Builder<'a> {
    files: &'a Files,
    sheet: Arc<Sheet>,
    path: &'a str,
    /// The elements around what comes next. The other two have one more, which stands for the document.
    way: Vec<Traits>,
    open: Vec<Open>,
    inside: Vec<Inside>,
    /// What is finished. In a table, only what belongs to the present cell.
    blocks: Vec<Block>,
    tables: Vec<Table>,
    at: u32,
    /// The paragraph in progress.
    text: Text,
    /// Where the lines of that may end, for all of its letters.
    wraps: Vec<(u32, u32, Wrap)>,
    /// How many elements have begun whose words stay in one line.
    spans: u32,
    /// The "ruby" elements around what comes next.
    ruby: Vec<OpenRuby>,
    /// There was white space with this look, which only counts if something follows.
    space: Option<(Look, Wrap)>,
    /// What comes between two parts of a formula, if there is something in the second one.
    sign: &'static str,
    /// This is the next line of the same paragraph, without a space and an indent of its own.
    goes_on: bool,
    /// What the next block has to leave empty above.
    gap: f32,
    breaks: bool,
    marker: String,
    chapter: Chapter,
    targets: Vec<Target>,
}

/// An element that has not ended yet.
#[derive(Clone, Copy)]
struct Open {
    style: Style,
    left: f32,
    right: f32,
    link: Option<u32>,
    /// Of the next item in a list.
    number: i32,
    is_block: bool,
    /// Nothing inside is shown.
    skips: bool,
    /// Pictures are shown, but no text.
    is_drawing: bool,
    is_formula: bool,
    /// The outermost element around it whose words stay in one line, counted from 1. Paragraphs do not count: if there is
    /// room for one in a line it stays there anyway, and if not, it has to end somewhere.
    span: u32,
    /// Written at the end.
    end: &'static str,
}

/// Letters, and above them how they are read, as far as that has been written.
#[derive(Default)]
struct OpenRuby {
    /// Where the letters begin that have nothing above them yet.
    from: u32,
    /// Those that are waiting for it, if a book has them in elements of their own.
    bases: VecDeque<(u32, u32)>,
    /// What is written at the moment stands above these letters. The number says where it begins.
    above: Option<((u32, u32), u32)>,
}

/// What a book says about the places where lines may end.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Wrap {
    /// [`Open::span`], or 0 if there is none.
    span: u32,
    keep_all: bool,
}

/// What has already ended inside of an element.
#[derive(Default)]
struct Inside {
    last: Option<Traits>,
    names: Vec<String>,
    count: usize,
}

struct Table {
    /// The blocks before it.
    outer: Vec<Block>,
    gap: f32,
    breaks: bool,
    left: f32,
    right: f32,
    /// Text between the cells, like a caption.
    loose: Vec<Block>,
    rows: Vec<Vec<RawCell>>,
}

struct RawCell {
    span: usize,
    rows: usize,
    blocks: Vec<Block>,
}

impl<'a> Builder<'a> {
    fn new(files: &'a Files, sheet: Arc<Sheet>, path: &'a str) -> Builder<'a> {
        let document = Open {
            style: Style::PLAIN,
            left: 0.0,
            right: 0.0,
            link: None,
            number: 1,
            is_block: true,
            skips: false,
            is_drawing: false,
            is_formula: false,
            span: 0,
            end: "",
        };
        Builder {
            files,
            sheet,
            path,
            way: Vec::new(),
            open: vec![document],
            inside: vec![Inside::default()],
            blocks: Vec::new(),
            tables: Vec::new(),
            at: 0,
            text: Text::EMPTY,
            wraps: Vec::new(),
            spans: 0,
            ruby: Vec::new(),
            space: None,
            sign: "",
            goes_on: false,
            gap: 0.0,
            breaks: false,
            marker: String::new(),
            chapter: Chapter::default(),
            targets: Vec::new(),
        }
    }

    fn finish(mut self) -> Draft {
        while !self.way.is_empty() {
            self.leave_last();
        }
        self.end_paragraph();
        let is_blank = |b: &Block| matches!(&b.kind, Kind::Text(text) if text.is_blank());
        // Nothing but empty lines is the same as nothing, and they do not make a picture a page to read.
        if self.blocks.iter().all(|b| is_blank(b) || matches!(b.kind, Kind::Picture(_))) {
            self.blocks.retain(|b| !is_blank(b));
            for (at, block) in self.blocks.iter_mut().enumerate() {
                block.at = at as u32;
            }
            self.at = self.blocks.len() as u32;
            self.chapter.anchors.values_mut().for_each(|at| *at = (*at).min(self.at.saturating_sub(1)));
        }
        self.chapter.length = self.at.max(1);
        self.chapter.blocks = self.blocks;
        Draft { chapter: self.chapter, targets: self.targets }
    }

    fn top(&self) -> &Open {
        self.open.last().unwrap()
    }

    // ---- elements ----

    /// Whether the "svg" that has just begun has to be drawn as a whole. `events` go on inside of it.
    fn is_new_drawing(&self, events: &Markup) -> bool {
        // Inside of one that holds only pictures there is nothing else, and what is hidden does not matter. To find that
        // out anew for each of many that stand in each other would take for ever.
        let top = self.top();
        !top.is_drawing && !top.skips && (self.is_too_deep() || !drawing::has_only_pictures(events.clone().inside("svg")))
    }

    fn is_too_deep(&self) -> bool {
        self.open.len() > DEEPEST
    }

    fn enter(&mut self, tag: &Tag) {
        self.end_implied(&tag.name);
        if self.is_too_deep() {
            return;
        }
        let value = |name: &str| tag.get(name).unwrap_or_default();
        let around = self.inside.last_mut().unwrap();
        let before = around.last.take().map(Box::new);
        let is_first_of_kind = !around.names.contains(&tag.name);
        // Nobody asks about more kinds than that.
        if is_first_of_kind && around.names.len() < 50 {
            around.names.push(tag.name.clone());
        }
        around.count += 1;
        let traits = Traits {
            name: tag.name.clone(),
            id: value("id").into_owned(),
            classes: value("class").split_whitespace().map(str::to_string).collect(),
            is_first: before.is_none(),
            is_first_of_kind,
            before,
        };
        self.way.push(traits);
        self.inside.push(Inside::default());
        let parent = *self.top();
        if parent.skips {
            self.open.push(Open { end: "", ..parent });
        } else {
            self.enter_visible(tag, parent);
        }
        if tag.is_empty {
            self.leave_last();
        }
    }

    fn enter_visible(&mut self, tag: &Tag, parent: Open) {
        let name = tag.name.as_str();
        let value = |name: &str| tag.get(name).unwrap_or_default();
        let is_kind = |all: &[&str]| value("epub:type").split_whitespace().any(|kind| all.contains(&kind));
        if is_kind(&["pagebreak"]) || value("role") == "doc-pagebreak" {
            // The end of a page in print. Links lead there, but its number is only in the way in the middle of a sentence.
            self.name_place(tag);
            self.open.push(Open { skips: true, end: "", ..parent });
            return;
        }
        let mut style = self.sheet.style(&self.way, tag.get("style").as_deref(), &parent.style);
        let is_formula = parent.is_formula || name == "math";
        if is_formula {
            self.dress_formula(tag, &mut style);
        }
        if style.align == parent.style.align {
            match value("align").to_ascii_lowercase().as_str() {
                "center" => style.align = Align::Center,
                "right" => style.align = Align::Right,
                _ => {}
            }
        }
        // Some books only say that a paragraph is a heading.
        style.keep |= is_kind(&["bridgehead", "title", "subtitle"]) || value("role") == "heading";
        // Of several ways to show the same thing, the last one is for everybody.
        let is_special = name == "case" && self.outer().is_some_and(|t| t.name == "switch");
        let is_list_for_machines = name == "nav" && is_kind(&["page-list", "landmarks"]);
        let mut open = Open {
            style,
            is_block: style.display != Display::Inline || matches!(name, "table" | "tr" | "td" | "th"),
            skips: style.display == Display::None || tag.get("hidden").is_some() || is_special || is_list_for_machines,
            is_drawing: parent.is_drawing || name == "svg",
            is_formula,
            number: value("start").parse().unwrap_or(1),
            end: "",
            ..parent
        };
        if open.skips {
            self.open.push(open);
            return;
        }
        if !style.nowrap || style.pre {
            open.span = 0;
        } else if !parent.style.nowrap && !open.is_block {
            self.spans += 1;
            open.span = self.spans;
        }
        if open.is_block {
            self.end_paragraph();
            self.goes_on = false;
            self.breaks |= style.break_before;
            // The edges of the page are up to the reader.
            if !matches!(name, "html" | "body") {
                self.gap = self.gap.max(style.space[0]);
                open.left = (parent.left + style.space[3]).clamp(0.0, 12.0);
                open.right = (parent.right + style.space[1]).clamp(0.0, 12.0);
            }
        }
        self.name_place(tag);
        if style.display == Display::Item {
            let number = value("value").parse().unwrap_or(parent.number);
            self.open.last_mut().unwrap().number = number.saturating_add(1);
            self.marker = marker(style.marker, number);
        }
        if let Some(href) = tag.get("href").filter(|h| name == "a" && !h.trim().is_empty()) {
            open.link = Some(self.targets.len() as u32);
            let target = address(&href).map(|address| Target::Outside(address.to_string()));
            self.targets.push(target.unwrap_or_else(|| Target::Inside(resolve(self.path, &href))));
        }

        let is_hidden = style.hidden;
        self.open.push(open);
        if style.aside && !open.is_block && name != "img" && !is_hidden {
            // At least it does not touch the words beside it.
            if self.text.letters.is_empty() {
                self.open.last_mut().unwrap().end = "\u{2003}";
            } else {
                self.space = None;
                self.write("\u{2003}");
            }
        }
        match name {
            "br" => self.end_line(),
            "hr" => self.add(Kind::Rule),
            "img" | "image" if !is_hidden => self.picture(tag),
            "object" | "embed" if !is_hidden => {
                if let Some(file) = self.picture_in(tag) {
                    self.place(file, tag);
                }
            }
            _ if is_formula => self.begin_formula(tag),
            "ruby" => self.ruby.push(OpenRuby { from: self.text.letters.len() as u32, ..Default::default() }),
            "rb" => {
                if let Some(ruby) = self.ruby.last_mut() {
                    ruby.from = self.text.letters.len() as u32;
                }
            }
            "rt" => self.begin_above(),
            "q" => self.write_marks("“", "”"),
            "table" => {
                let Open { left, right, .. } = *self.top();
                let last = self.open.last_mut().unwrap();
                (last.left, last.right) = (0.0, 0.0);
                self.tables.push(Table {
                    outer: std::mem::take(&mut self.blocks),
                    gap: std::mem::take(&mut self.gap),
                    breaks: std::mem::take(&mut self.breaks),
                    left,
                    right,
                    loose: Vec::new(),
                    rows: Vec::new(),
                });
            }
            "tr" => {
                if let Some(table) = self.tables.last_mut() {
                    table.rows.push(Vec::new());
                }
            }
            "td" | "th" => {
                if let Some(table) = self.tables.last_mut() {
                    table.loose.append(&mut self.blocks);
                    (self.gap, self.breaks) = (0.0, false);
                    let last = self.open.last_mut().unwrap();
                    (last.left, last.right) = (0.0, 0.0);
                    let count = |name: &str| value(name).parse::<usize>().unwrap_or(1).clamp(1, 50);
                    if table.rows.is_empty() {
                        table.rows.push(Vec::new());
                    }
                    table.rows.last_mut().unwrap().push(RawCell { span: count("colspan"), rows: count("rowspan"), blocks: Vec::new() });
                }
            }
            _ => {}
        }
    }

    /// The element around the one that has begun last.
    fn outer(&self) -> Option<&Traits> {
        self.way.len().checked_sub(2).map(|at| &self.way[at])
    }

    /// Links may lead to this element.
    fn name_place(&mut self, tag: &Tag) {
        // What stands above others is going to be taken out of the text.
        let above = self.ruby.iter().find_map(|ruby| ruby.above).map(|(_, start)| start);
        let here = self.at + if self.tables.is_empty() { above.unwrap_or(self.text.letters.len() as u32) } else { 0 };
        for id in [tag.get("id"), tag.get("name").filter(|_| tag.name == "a")].into_iter().flatten().filter(|id| !id.is_empty()) {
            self.chapter.anchors.entry(id.into_owned()).or_insert(here);
        }
    }

    /// Ends elements whose ends may be left out in HTML.
    fn end_implied(&mut self, next: &str) {
        let ends: &[&str] = match next {
            "p" => &["p"],
            "li" => &["li"],
            "dt" | "dd" => &["dt", "dd"],
            "td" | "th" => &["td", "th"],
            "tr" => &["td", "th", "tr"],
            "rb" | "rt" | "rp" => &["rb", "rt", "rp"],
            "rtc" => &["rb", "rt", "rp", "rtc"],
            _ => return,
        };
        // Within what is around them, they begin anew.
        let around = |name: &str| match name {
            "ul" | "ol" | "dl" | "table" | "body" | "td" | "th" => !ends.contains(&name),
            "ruby" => next.starts_with('r'),
            _ => false,
        };
        while let Some(at) = self.way.iter().rposition(|t| around(&t.name) || ends.contains(&t.name.as_str())) {
            if around(&self.way[at].name) {
                break;
            }
            while self.way.len() > at {
                self.leave_last();
            }
        }
    }

    fn leave(&mut self, name: &str) {
        if let Some(at) = self.way.iter().rposition(|t| t.name == name) {
            while self.way.len() > at {
                self.leave_last();
            }
        }
    }

    fn leave_last(&mut self) {
        let Some(mut traits) = self.way.pop() else { return };
        self.inside.pop();
        let Open { style, is_block, skips, end, .. } = *self.top();
        if !skips && !end.is_empty() {
            self.sign = "";
            self.write(end);
        }
        if !skips {
            match traits.name.as_str() {
                "ruby" => drop(self.ruby.pop()),
                "rb" => {
                    let to = self.text.letters.len() as u32;
                    if let Some(ruby) = self.ruby.last_mut() {
                        ruby.bases.push_back((std::mem::replace(&mut ruby.from, to), to));
                    }
                }
                "rt" => self.end_above(),
                _ => {}
            }
        }
        if !skips && is_block {
            self.end_paragraph();
            self.goes_on = false;
            match traits.name.as_str() {
                "td" | "th" if !self.tables.is_empty() => {
                    let blocks = std::mem::take(&mut self.blocks);
                    if let Some(cell) = self.tables.last_mut().unwrap().rows.last_mut().and_then(|r| r.last_mut()) {
                        cell.blocks = blocks;
                    }
                }
                "table" => self.end_table(),
                _ => {}
            }
            if !matches!(traits.name.as_str(), "html" | "body") {
                self.gap = self.gap.max(style.space[2]);
            }
            self.breaks |= style.break_after;
        }
        self.open.pop();
        traits.before = None;
        self.inside.last_mut().unwrap().last = Some(traits);
    }

    // ---- letters ----

    fn look(&self) -> Look {
        let Open { style, link, .. } = self.top();
        Look {
            size: style.size,
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            strike: style.strike,
            mono: style.mono,
            font: self.sheet.font_of(style),
            raised: style.raised,
            link: *link,
        }
    }

    fn wrap(&self) -> Wrap {
        let Open { style, span, .. } = self.top();
        Wrap { span: *span, keep_all: style.keep_all && !style.pre }
    }

    fn text(&mut self, text: &str) {
        let Open { style, skips, is_drawing, is_formula, .. } = *self.top();
        if skips || is_drawing || style.hidden {
            return;
        }
        if is_formula {
            return self.formula(text);
        }
        if style.pre {
            // The first line begins below the tag.
            let is_new = self.text.letters.is_empty() && !self.goes_on;
            let text = text.strip_prefix('\n').filter(|_| is_new).unwrap_or(text);
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    self.end_line();
                }
                self.write(&line.replace('\r', "").replace('\t', "    "));
            }
            return;
        }
        // Between the parts of a pronunciation, it only keeps the lines of the file short.
        let is_between = self.way.last().is_some_and(|t| matches!(t.name.as_str(), "ruby" | "rbc" | "rtc"));
        let text = if is_between { text.trim_matches(markup::is_space) } else { text };
        if text.is_empty() {
            return;
        }
        let look = (self.look(), self.wrap());
        for (i, word) in text.split(markup::is_space).enumerate() {
            if i > 0 {
                self.space.get_or_insert(look);
            }
            if !word.is_empty() {
                self.write_space();
                self.write(word);
            }
        }
    }

    /// The white space before what comes now.
    fn write_space(&mut self) {
        if let Some((look, wrap)) = self.space.take().filter(|_| !self.text.letters.is_empty()) {
            self.write_in(" ", look, wrap);
        }
    }

    /// Adds letters as they are.
    fn write(&mut self, text: &str) {
        self.write_as(text, self.look());
    }

    fn write_as(&mut self, text: &str, look: Look) {
        self.write_in(text, look, self.wrap());
    }

    fn write_in(&mut self, text: &str, look: Look, wrap: Wrap) {
        let from = self.text.letters.len() as u32;
        // Neither marks of the byte order nor control characters are letters.
        let visible = |c: &char| !matches!(c, '\0'..='\x1F' | '\u{7F}' | '\u{FEFF}' | '\u{2061}'..='\u{2064}');
        // Only elements end a line. These would do it as well.
        let in_line = |c: char| if matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}') { ' ' } else { c };
        let mut pair = [0; 2];
        for c in text.chars().filter(visible).map(in_line) {
            self.text.letters.extend_from_slice(c.encode_utf16(&mut pair));
        }
        let to = self.text.letters.len() as u32;
        if to > from {
            match self.text.runs.last_mut() {
                Some(last) if last.look == look && last.to == from => last.to = to,
                _ => self.text.runs.push(Run { from, to, look }),
            }
            match self.wraps.last_mut() {
                Some((_, end, last)) if *last == wrap => *end = to,
                _ => self.wraps.push((from, to, wrap)),
            }
        }
    }

    fn write_marks(&mut self, begin: &'static str, end: &'static str) {
        let Open { style, skips, is_drawing, .. } = *self.top();
        if !skips && !is_drawing && !style.hidden {
            self.write_space();
            self.write(begin);
            self.open.last_mut().unwrap().end = end;
        }
    }

    /// What comes now is how the letters before it are read.
    fn begin_above(&mut self) {
        let here = self.text.letters.len() as u32;
        let base = self.ruby.last_mut().filter(|ruby| ruby.above.is_none()).map(|ruby| ruby.bases.pop_front().unwrap_or((ruby.from, here)));
        // The space before them may only have been written together with them.
        let trimmed = |(from, to): (u32, u32)| {
            let letters = self.text.letters.get(from as usize..to as usize)?;
            let is_seen = |unit: &u16| *unit != 0x20;
            Some((from + letters.iter().position(is_seen)? as u32, from + letters.iter().rposition(is_seen)? as u32 + 1))
        };
        let is_free = |(from, to): &(u32, u32)| self.text.rubies.iter().all(|r| r.to <= *from || r.from >= *to);
        match base.and_then(trimmed).filter(is_free) {
            Some(base) => {
                self.space = None;
                self.ruby.last_mut().unwrap().above = Some((base, here));
            }
            // Something is above them already, or there is nothing at all. Then brackets have to do.
            None => self.write_marks("(", ")"),
        }
    }

    /// Takes what was written since then out of the text again.
    fn end_above(&mut self) {
        /// Whole sentences would tear the words below them apart.
        const LONGEST: usize = 24;
        let Some(((from, to), start)) = self.ruby.last_mut().and_then(|ruby| ruby.above.take()) else { return };
        let look = self.text.runs.last().map(|r| r.look);
        let letters = self.text.letters.split_off(start as usize);
        self.text.runs.retain_mut(|r| {
            r.to = r.to.min(start);
            r.from < r.to
        });
        self.wraps.retain_mut(|(from, to, _)| {
            *to = (*to).min(start);
            *from < *to
        });
        self.text.pictures.retain(|(at, _)| *at < start);
        self.text.rubies.retain(|r| r.to <= start);
        self.space = None;
        let is_seen = |unit: &u16| !matches!(*unit, 0x20 | 0x3000 | PICTURE);
        if let (Some(first), Some(last)) = (letters.iter().position(is_seen), letters.iter().rposition(is_seen)) {
            let letters = letters[first..=last].to_vec();
            if letters.len() <= LONGEST {
                self.text.rubies.push(Ruby { from, to, letters });
            } else {
                self.write_as(&format!("({})", String::from_utf16_lossy(&letters)), look.unwrap_or(self.look()));
            }
        }
        self.ruby.last_mut().unwrap().from = self.text.letters.len() as u32;
    }

    /// A line break in the middle of a paragraph.
    fn end_line(&mut self) {
        if self.text.letters.is_empty() {
            self.write(" ");
        }
        self.end_paragraph();
        self.goes_on = true;
    }

    fn picture(&mut self, tag: &Tag) {
        let source = ["src", "xlink:href", "href", "altimg"].iter().find_map(|name| tag.get(name));
        match source.and_then(|s| self.files.find(&resolve(self.path, &s).0)) {
            Some(file) => self.place(file, tag),
            // Someone has left it out, and often it was a letter.
            None => self.text(&tag.get("alt").unwrap_or_default()),
        }
    }

    /// The picture in an element that could also hold a movie or a program.
    fn picture_in(&self, tag: &Tag) -> Option<u32> {
        let path = resolve(self.path, &tag.get("data").or(tag.get("src"))?).0;
        self.files.find(&path).filter(|_| kind_of(&path) == tree::Kind::Image)
    }

    /// A drawing that has just begun, with everything inside of it.
    fn drawing(&mut self, tag: &Tag, inside: &str) {
        self.enter(tag);
        let Open { style, skips, .. } = *self.top();
        if !skips && !style.hidden {
            let file = self.files.keep(self.path, format!("<svg{}>{inside}</svg>", tag.written()));
            self.place(file, tag);
        }
        self.leave("svg");
    }

    /// Puts a picture between the letters.
    fn place(&mut self, file: u32, tag: &Tag) {
        // The size in a drawing is in the units of the drawing.
        let Style { width, height, shift, size, .. } = self.top().style;
        let given = |name: &str| tag.get(name).filter(|_| tag.name != "image").and_then(|v| styles::extent(&v, size));
        let (width, height) = (width.or(given("width")).or(given("altimg-width")), height.or(given("height")).or(given("altimg-height")));
        let picture = Picture { file, width, height, shift };
        self.write_space();
        let at = self.text.letters.len() as u32;
        self.write_as("\u{FFFC}", Look { raised: 0, ..self.look() });
        self.text.pictures.push((at, picture));
    }

    // ---- formulas ----

    /// Formulas are written in one line, as someone would type them: "x² = (a+b)/2".
    fn dress_formula(&self, tag: &Tag, style: &mut Style) {
        let value = |name: &str| tag.get(name).unwrap_or_default();
        let raised = match (self.outer().map(|t| t.name.as_str()), self.number()) {
            (Some("msup" | "mover"), 1) | (Some("msubsup" | "munderover"), 2) => 1,
            (Some("msub" | "munder" | "msubsup" | "munderover"), 1) => -1,
            _ => 0,
        };
        if raised != 0 {
            style.raised = raised;
            style.size *= 0.65;
        }
        match tag.name.as_str() {
            // One letter stands for something, several are a name.
            "mi" => style.italic = value("mathvariant") != "normal",
            "math" if value("display") == "block" => {
                (style.display, style.align) = (Display::Block, Align::Center);
                (style.space[0], style.space[2]) = (0.6, 0.6);
            }
            "annotation" | "annotation-xml" | "mphantom" => style.display = Display::None,
            _ => {}
        }
    }

    /// How many elements there are before this one inside of the same element.
    fn number(&self) -> usize {
        self.inside.len().checked_sub(2).map_or(0, |at| self.inside[at].count.saturating_sub(1))
    }

    fn begin_formula(&mut self, tag: &Tag) {
        let name = tag.name.as_str();
        let (outer, number) = (self.outer().map(|t| t.name.clone()).unwrap_or_default(), self.number());
        // What stands between the parts.
        let sign = match outer.as_str() {
            _ if number == 0 => "",
            "mfrac" => "/",
            "mroot" | "mfenced" | "mtr" => ", ",
            "mtable" => "; ",
            _ => "",
        };
        // Tables also put formulas below each other, and then most of their cells are empty.
        if !sign.is_empty() && self.sign != "; " {
            self.sign = sign;
        }
        let brackets = match name {
            "math" => {
                self.sign = "";
                self.write_space();
                let before = self.text.pictures.len();
                self.picture(tag);
                let is_drawn = self.text.pictures.len() > before;
                if tag.is_empty && !is_drawn {
                    self.write(&tag.get("alttext").unwrap_or_default());
                }
                self.open.last_mut().unwrap().skips |= is_drawn;
                return;
            }
            "mrow" if outer == "mfrac" => ("(", ")"),
            "msqrt" | "mroot" => ("√(", ")"),
            "mfenced" => match tag.get("open").unwrap_or("(".into()).trim() {
                "[" => ("[", "]"),
                "{" => ("{", "}"),
                "|" => ("|", "|"),
                "" => ("", ""),
                _ => ("(", ")"),
            },
            // Often there are brackets around it already.
            "mtable" if !self.is_behind_bracket() => ("[", "]"),
            _ => return,
        };
        self.write_sign();
        self.write(brackets.0);
        self.open.last_mut().unwrap().end = brackets.1;
    }

    fn is_behind_bracket(&self) -> bool {
        self.text.letters.last().is_some_and(|c| b"([{|".iter().any(|b| *b as u16 == *c))
    }

    fn write_sign(&mut self) {
        let sign = std::mem::take(&mut self.sign);
        if !self.is_behind_bracket() {
            self.write(sign);
        }
    }

    /// Adds letters of a formula. White space between its parts means nothing.
    fn formula(&mut self, text: &str) {
        const RELATIONS: &str = "=≠≈≡<>≤≥→⇒⇔↔∈∉⊂⊆∼";
        let name = self.way.last().map(|t| t.name.as_str()).unwrap_or_default();
        let is_sign = name == "mo";
        if !matches!(name, "mi" | "mn" | "mo" | "ms" | "mtext") {
            return;
        }
        let text = markup::in_one_line(text);
        if text.is_empty() {
            return;
        }
        self.write_sign();
        let mut look = self.look();
        look.italic &= text.chars().count() == 1;
        if is_sign && look.raised == 0 && text.chars().all(|c| RELATIONS.contains(c)) {
            self.write_as(&format!(" {text} "), look);
        } else {
            self.write_as(&text, look);
        }
    }

    // ---- blocks ----

    fn end_paragraph(&mut self) {
        self.space = None;
        if self.text.letters.is_empty() {
            return;
        }
        let mut text = std::mem::replace(&mut self.text, Text::EMPTY);
        let wraps = std::mem::take(&mut self.wraps);
        self.ruby.iter_mut().for_each(|ruby| *ruby = OpenRuby::default());
        let style = self.top().style;
        while !style.pre && text.letters.len() > 1 && text.letters.last() == Some(&(' ' as u16)) {
            text.letters.pop();
        }
        let length = text.letters.len() as u32;
        text.runs.retain_mut(|r| {
            r.to = r.to.min(length);
            r.from < r.to
        });
        text.rubies.retain_mut(|r| {
            r.to = r.to.min(length);
            r.from < r.to
        });
        sorting::sort_by_key(&mut text.rubies, |r| r.from);
        text.bonds = bonds(&text.letters, &wraps);
        text.size = usual_size(&text.runs).unwrap_or(style.size);
        text.runs.retain(|r| r.look != Look { size: text.size, ..Look::PLAIN });
        text.align = style.align;
        text.indent = if self.goes_on { 0.0 } else { style.indent };
        text.marker = std::mem::take(&mut self.marker);

        // Pictures that are higher than a line stand by themselves, and so do those without any text around them. In a
        // table, there is something in the cells beside them.
        let alone = self.tables.is_empty() && text.letters.iter().all(|c| matches!(*c, PICTURE | 0x20 | 0xA0));
        let mut large = Vec::new();
        for (at, picture) in &mut text.pictures {
            let size = if alone { None } else { self.size_in_line(picture) };
            match size.filter(|(_, height)| *height <= text.size * 2.0) {
                Some((width, height)) => (picture.width, picture.height) = (Some(Extent::Ems(width)), Some(Extent::Ems(height))),
                None => large.push(*at as usize),
            }
        }
        let mut from = 0;
        for at in large {
            self.add_text(Text { marker: std::mem::take(&mut text.marker), ..text.part(from, at) }, &text);
            text.indent = 0.0;
            let picture = text.pictures.iter().find(|(p, _)| *p as usize == at).unwrap().1.clone();
            self.add(Kind::Picture(picture));
            from = at + 1;
        }
        if from == 0 {
            self.add_text(text.clone(), &text);
        } else {
            self.add_text(text.part(from, text.letters.len()), &text);
        }
    }

    /// Adds a part of a paragraph. `whole` is what it was cut from.
    fn add_text(&mut self, text: Text, whole: &Text) {
        if text.letters.is_empty() || text.is_blank() && text.letters.len() < whole.letters.len() {
            return;
        }
        for part in text.in_parts() {
            self.add(Kind::Text(part));
        }
    }

    /// The size that a picture has among letters. `None` if it depends on the page, or if nobody knows.
    fn size_in_line(&self, picture: &Picture) -> Option<(f32, f32)> {
        if let (Some(Extent::Ems(width)), Some(Extent::Ems(height))) = (picture.width, picture.height) {
            return Some((width, height));
        }
        if [picture.width, picture.height].iter().any(|extent| matches!(extent, Some(Extent::Part(_)))) {
            return None;
        }
        let (width, height) = self.files.size_of(picture.file)?;
        let (width, height) = (width / styles::PIXELS, height / styles::PIXELS);
        let by = match (picture.width, picture.height) {
            (Some(Extent::Ems(wanted)), _) => wanted / width,
            (_, Some(Extent::Ems(wanted))) => wanted / height,
            _ => 1.0,
        };
        Some((width * by, height * by))
    }

    fn add(&mut self, kind: Kind) {
        let Open { left, right, .. } = *self.top();
        let block = self.open.iter().rev().find(|o| o.is_block);
        let keep = block.is_some_and(|o| o.style.keep) && matches!(kind, Kind::Text(_));
        if let (Kind::Text(text), true, true) = (&kind, keep, self.chapter.title.is_empty()) {
            self.chapter.title = markup::in_one_line(&String::from_utf16_lossy(&text.letters));
        }
        let above = if std::mem::take(&mut self.goes_on) { 0.0 } else { std::mem::take(&mut self.gap) };
        self.gap = 0.0;
        self.add_block(Block { at: 0, kind, above, left, right, breaks: false, keep });
    }

    fn add_block(&mut self, mut block: Block) {
        block.breaks = std::mem::take(&mut self.breaks);
        // What is in a table gets its place when the table is finished.
        if self.tables.is_empty() {
            block.at = self.at;
            self.at += block.length();
        }
        self.blocks.push(block);
    }

    fn end_table(&mut self) {
        let Some(mut table) = self.tables.pop() else { return };
        table.loose.append(&mut self.blocks);
        self.blocks = table.outer;
        (self.gap, self.breaks) = (table.gap, table.breaks);
        let place = |builder: &mut Self, mut block: Block| {
            block.left += table.left;
            block.right += table.right;
            block.above = block.above.max(std::mem::take(&mut builder.gap));
            builder.add_block(block);
        };
        for block in table.loose {
            place(self, block);
        }

        let has_only_text = |cell: &RawCell| cell.blocks.iter().all(|b| matches!(b.kind, Kind::Text(_)));
        let is_grid = table.rows.iter().any(|r| r.len() > 1) && table.rows.iter().flatten().all(has_only_text);
        let columns = if is_grid { places_of_cells(&table.rows) } else { None };
        let Some((columns, count)) = columns else {
            // Only used to put things in their places, or nobody could read what is in it side by side.
            for block in table.rows.into_iter().flatten().flat_map(|c| c.blocks) {
                place(self, block);
            }
            return;
        };
        let mut widths: Vec<f32> = vec![1.5; count];
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        for (raw, columns) in table.rows.into_iter().zip(columns).filter(|(raw, _)| !raw.is_empty()) {
            let mut cells = Vec::new();
            for (RawCell { span, blocks, .. }, column) in raw.into_iter().zip(columns) {
                let text = joined(blocks);
                if span == 1 {
                    widths[column] = widths[column].max(text.width());
                }
                cells.push(Cell { column, span, text });
            }
            rows.push(cells);
        }
        let widths = Arc::new(widths);
        for (i, cells) in rows.into_iter().enumerate() {
            let row = Row { cells, widths: widths.clone(), is_first: i == 0 };
            place(self, Block { at: 0, kind: Kind::Row(row), above: 0.0, left: 0.0, right: 0.0, breaks: false, keep: false });
        }
    }
}

/// The column in which each cell of a table begins, row by row, and how many there are. `None` if those are more than fit
/// beside each other.
fn places_of_cells(rows: &[Vec<RawCell>]) -> Option<(Vec<Vec<usize>>, usize)> {
    const MOST: usize = 32;
    // Cells that reach into the rows below push those there aside.
    let mut covered: Vec<usize> = Vec::new();
    let mut places = Vec::with_capacity(rows.len());
    for row in rows {
        let (mut column, mut own) = (0, Vec::with_capacity(row.len()));
        for cell in row {
            while covered.get(column).is_some_and(|rows| *rows > 0) {
                column += 1;
            }
            let end = column + cell.span;
            if end > MOST {
                return None;
            }
            covered.resize(covered.len().max(end), 0);
            covered[column..end].fill(cell.rows);
            own.push(column);
            column = end;
        }
        covered.iter_mut().for_each(|rows| *rows = rows.saturating_sub(1));
        places.push(own);
    }
    Some((places, covered.len()))
}

/// The address on the internet that a link leads to. Anything else could start a program, and nobody expects that from a
/// book.
fn address(href: &str) -> Option<&str> {
    let href = href.trim();
    let is_kind = |kind: &&str| href.get(..kind.len()).is_some_and(|start| start.eq_ignore_ascii_case(kind));
    let is_known = ["http://", "https://", "mailto:"].iter().any(is_kind);
    (is_known && !href.contains(char::is_control)).then_some(href)
}

/// The size of most of the letters.
fn usual_size(runs: &[Run]) -> Option<f32> {
    let mut sizes: Vec<(f32, u32)> = Vec::new();
    for run in runs.iter().filter(|r| r.look.raised == 0) {
        match sizes.iter_mut().find(|(size, _)| *size == run.look.size) {
            Some((_, count)) => *count += run.to - run.from,
            None => sizes.push((run.look.size, run.to - run.from)),
        }
    }
    sizes.into_iter().max_by_key(|(_, count)| *count).map(|(size, _)| size)
}

/// Marks that only say in which direction the letters run.
fn is_guide(unit: u16) -> bool {
    matches!(unit, 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069)
}

/// The stretches of a paragraph that a book wants to have in one line. `wraps` says where that is, for all of the letters.
fn bonds(letters: &[u16], wraps: &[(u32, u32, Wrap)]) -> Vec<(u32, u32)> {
    /// Whole sentences would not fit into a line, and then it is better if they end between words.
    const LONGEST_SPAN: usize = 40;
    const LONGEST_WORD: usize = 24;
    let mut all: Vec<(u32, u32)> = Vec::new();
    let mut add = |from: u32, to: u32, most: usize| {
        let mut part = &letters[(from as usize).min(letters.len())..(to as usize).min(letters.len())];
        // After the space at its end, the next line can begin.
        while let [rest @ .., 0x20] = part {
            part = rest;
        }
        let count = part.iter().filter(|unit| !is_guide(**unit)).count();
        if (2..=most).contains(&count) {
            all.push((from, from + part.len() as u32));
        }
    };
    for span in wraps.chunk_by(|a, b| a.2.span == b.2.span).filter(|span| span[0].2.span > 0) {
        add(span[0].0, span[span.len() - 1].1, LONGEST_SPAN);
    }
    for part in wraps.chunk_by(|a, b| a.2.keep_all == b.2.keep_all).filter(|part| part[0].2.keep_all) {
        let start = part[0].0;
        let end = part[part.len() - 1].1.min(letters.len() as u32);
        let units = letters.get(start as usize..end as usize).unwrap_or_default();
        // Where the present word begins, and the last sign of it that can be seen.
        let (mut from, mut last, mut at) = (start, None, start);
        for c in char::decode_utf16(units.iter().copied()).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)) {
            let is_seen = c.len_utf16() > 1 || !is_guide(c as u16);
            if is_seen {
                if last.is_some_and(|last| !belong_together(last, c)) {
                    add(from, at, LONGEST_WORD);
                    from = at;
                }
                last = Some(c);
            }
            at += c.len_utf16() as u32;
        }
        add(from, at, LONGEST_WORD);
    }
    all.sort_unstable();
    all
}

/// Whether two signs are in the same word if lines may only end between words. Where neither of them is Korean, Chinese or
/// Japanese, or where a line may end in spite of that, the usual rules are good enough.
fn belong_together(a: char, b: char) -> bool {
    // Letters of the private area are syllables in a font of the book.
    let is_wide = |c: char| {
        matches!(c, '\u{1100}'..='\u{11FF}' | '\u{2E80}'..='\u{2FDF}' | '\u{3005}'..='\u{3007}' | '\u{3040}'..='\u{30FF}' | '\u{3105}'..='\u{318F}'
            | '\u{31A0}'..='\u{31FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{A960}'..='\u{A97F}' | '\u{AC00}'..='\u{D7FF}'
            | '\u{E000}'..='\u{F8FF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}')
    };
    // The one that has no width is only there to say that a line may end.
    let is_gap = |c: char| c.is_whitespace() || matches!(c, '\u{200B}' | '\u{FFFC}');
    let may_end = |c: char| "-\u{AD}‐–—―!?…‥/、。，．！？：；・」』）】〉》〕］｝".contains(c);
    let begins = |c: char| "—―「『（【〈《〔［｛".contains(c);
    (is_wide(a) || is_wide(b)) && !is_gap(a) && !is_gap(b) && !may_end(a) && !begins(b)
}

/// Where a text can be cut with the least harm.
fn end_of_sentence(letters: &[u16]) -> usize {
    let is = |at: usize, all: &str| char::from_u32(letters[at] as u32).is_some_and(|c| all.contains(c));
    let half = letters.len() / 2;
    let after = |wanted: &dyn Fn(usize) -> bool| (half..letters.len()).rev().find(|at| wanted(*at)).map(|at| at + 1);
    after(&|at| is(at, " ") && is(at - 1, ".?!。”\"’…"))
        .or_else(|| after(&|at| is(at, "。？！")))
        .or_else(|| after(&|at| is(at, " ")))
        // Never between the halves of a letter.
        .unwrap_or(letters.len() - (letters[letters.len() - 1] & 0xFC00 == 0xD800) as usize)
}

/// The paragraphs of a cell in one text.
fn joined(blocks: Vec<Block>) -> Text {
    let mut all = Text::EMPTY;
    for (i, block) in blocks.into_iter().enumerate() {
        let Kind::Text(mut text) = block.kind else { continue };
        if i == 0 {
            (all.size, all.align) = (text.size, text.align);
        } else {
            all.letters.push('\n' as u16);
        }
        if !text.marker.is_empty() {
            all.letters.extend(text.marker.encode_utf16());
            all.letters.push(' ' as u16);
        }
        let by = all.letters.len() as u32;
        let look = Look { size: text.size, ..Look::PLAIN };
        if text.size != all.size {
            // Everything that looks like the rest of that paragraph does not look like the rest of the cell.
            let mut at = 0;
            let mut runs = Vec::new();
            for run in text.runs.drain(..) {
                if run.from > at {
                    runs.push(Run { from: at, to: run.from, look });
                }
                at = run.to;
                runs.push(run);
            }
            if (at as usize) < text.letters.len() {
                runs.push(Run { from: at, to: text.letters.len() as u32, look });
            }
            text.runs = runs;
        }
        all.letters.append(&mut text.letters);
        all.runs.extend(text.runs.into_iter().map(|r| Run { from: r.from + by, to: r.to + by, look: r.look }));
        all.pictures.extend(text.pictures.into_iter().map(|(at, p)| (at + by, p)));
        all.bonds.extend(text.bonds.into_iter().map(|(from, to)| (from + by, to + by)));
        all.rubies.extend(text.rubies.into_iter().map(|r| Ruby { from: r.from + by, to: r.to + by, ..r }));
    }
    all
}

/// What stands in front of an item.
fn marker(kind: Marker, number: i32) -> String {
    let cased = |text: String, large: bool| if large { text.to_uppercase() } else { text };
    match kind {
        Marker::None => String::new(),
        Marker::Dot => "•".into(),
        Marker::Letter(large) if number > 0 => {
            let (mut rest, mut letters) = (number, Vec::new());
            while rest > 0 {
                letters.push((b'a' + ((rest - 1) % 26) as u8) as char);
                rest = (rest - 1) / 26;
            }
            cased(letters.into_iter().rev().collect(), large) + "."
        }
        Marker::Roman(large) if (1..4000).contains(&number) => {
            const PARTS: [(i32, &str); 13] = [
                (1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"), (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"),
                (4, "iv"), (1, "i"),
            ];
            let (mut rest, mut letters) = (number, String::new());
            for (value, part) in PARTS {
                while rest >= value {
                    letters.push_str(part);
                    rest -= value;
                }
            }
            cased(letters, large) + "."
        }
        _ => format!("{number}."),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The files of a book, made of names and contents.
    pub fn files(all: &[(&str, &[u8])]) -> Files {
        let contents: Vec<Bytes> = all.iter().map(|(_, data)| Arc::new(data.to_vec())).collect();
        let names: Vec<(String, u32)> = all.iter().enumerate().map(|(i, (name, _))| (name.to_string(), i as u32)).collect();
        Files::new(names.into_iter(), move |number| contents.get(number as usize).cloned())
    }

    /// A book with one chapter.
    fn chapter(head: &str, body: &str) -> Chapter {
        let page = format!("<html><head>{head}</head><body>{body}</body></html>");
        // Pictures of 20 × 16 and 640 × 480 pixels.
        let picture = |w: u16, h: u16| [b"GIF89a".as_slice(), &w.to_le_bytes(), &h.to_le_bytes()].concat();
        let all = files(&[("a.xhtml", page.as_bytes()), ("small.gif", &picture(20, 16)), ("large.gif", &picture(640, 480))]);
        let mut book = Book::read(&all).unwrap_or_default();
        book.chapters.pop().unwrap_or_default()
    }

    /// The blocks of a chapter in short: texts as they are, "▣" for pictures, "―" for rules, "a | b" for rows.
    fn shown(chapter: &Chapter) -> Vec<String> {
        let text = |t: &Text| {
            let marker = if t.marker.is_empty() { String::new() } else { format!("{} ", t.marker) };
            format!("{marker}{}", String::from_utf16_lossy(&t.letters)).replace('\u{FFFC}', "▫")
        };
        let block = |b: &Block| match &b.kind {
            Kind::Text(t) => text(t),
            Kind::Picture(_) => "▣".into(),
            Kind::Rule => "―".into(),
            Kind::Row(row) => row.cells.iter().map(|c| text(&c.text)).collect::<Vec<_>>().join(" | "),
        };
        chapter.blocks.iter().map(block).collect()
    }

    fn text(chapter: &Chapter, block: usize) -> &Text {
        chapter.blocks[block].texts().next().unwrap().1
    }

    const CONTAINER: &[u8] = br#"<container><rootfiles><rootfile full-path="OEBPS/book.opf"/></rootfiles></container>"#;

    #[test]
    fn finds_its_way_through_a_book() {
        let package = r##"<package xmlns:dc="x"><metadata><dc:title>산의 책</dc:title><dc:creator>김산</dc:creator><dc:creator>이물</dc:creator>
            <dc:language>ko</dc:language><meta property="x">y</meta></metadata>
            <manifest><item id="n" href="nav.xhtml" properties="scripted nav"/><item id="b" href="text/%EB%91%98.xhtml"/>
            <item id="a" href="text/one.xhtml"/><item id="gone" href="gone.xhtml"/></manifest>
            <spine><itemref idref="a"/><itemref idref="gone"/><itemref idref="b" linear="no"/></spine></package>"##;
        let nav = r##"<nav epub:type="landmarks"><ol><li><a href="x">표지</a></li></ol></nav><nav epub:type="toc"><ol>
            <li><a href="text/one.xhtml">첫 장</a><ol><li><a href="text/one.xhtml#mid">가운데</a></li></ol></li>
            <li><span>묶음</span><ol><li><a href="text/%EB%91%98.xhtml">둘째 장</a></li></ol></li><li><a href="nowhere.xhtml">없음</a></li></ol></nav>"##;
        let one = r##"<body><p>처음</p><p id="mid">중간 <a href="둘.xhtml#end">저기</a><a href="https://dobong.go.kr/?a=1#b">밖</a><a href="none.xhtml">없음</a><a href="file:///C:/a.exe">실행</a></p></body>"##;
        // A Mac takes the syllables of names apart.
        let two = "OEBPS/text/\u{1103}\u{116E}\u{11AF}.xhtml";
        let book = Book::read(&files(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", CONTAINER),
            ("OEBPS/book.opf", package.as_bytes()),
            ("OEBPS/nav.xhtml", nav.as_bytes()),
            ("OEBPS/Text/One.xhtml", one.as_bytes()),
            (two, "<body><p>가나다</p><p><a name='end'/>끝</p></body>".as_bytes()),
        ]))
        .ok()
        .unwrap();
        assert_eq!((book.title.as_str(), book.author.as_str(), book.language.as_str(), book.chapters.len()), ("산의 책", "김산, 이물", "ko", 2));
        let spot = |chapter, at| Spot { chapter, at };
        let entry = |title: &str, level, spot| Entry { title: title.into(), level, spot };
        assert_eq!(
            book.contents,
            [entry("첫 장", 0, spot(0, 0)), entry("가운데", 1, spot(0, 2)), entry("묶음", 0, spot(1, 0)), entry("둘째 장", 1, spot(1, 0))]
        );
        assert_eq!(book.chapters[0].links, [Some(Link::Inside(spot(1, 3))), Some(Link::Outside("https://dobong.go.kr/?a=1#b".into())), None, None]);
        let runs = text(&book.chapters[0], 1).runs.iter().map(|r| (r.from, r.to, r.look.link));
        assert_eq!(runs.collect::<Vec<_>>(), [(3, 5, Some(0)), (5, 6, Some(1)), (6, 8, Some(2)), (8, 10, Some(3))]);

        // 12 letters in the first chapter, 4 in the second.
        assert_eq!((book.chapters[0].length, book.chapters[1].length), (12, 4));
        assert_eq!(book.fraction(spot(1, 0)), 12.0 / 16.0);
        assert_eq!([0.0, 0.5, 12.0 / 16.0, 1.0].map(|f| book.spot_at(f)), [spot(0, 0), spot(0, 8), spot(1, 0), spot(1, 3)]);
        assert_eq!([spot(0, 0), spot(0, 1), spot(0, 9), spot(1, 2)].map(|s| book.entry_at(s)), [Some(0), Some(0), Some(1), Some(3)]);
        assert_eq!([0, 1, 2, 9].map(|at| book.chapters[0].block_at(at)), [0, 0, 1, 1]);
    }

    #[test]
    fn only_addresses_lead_outside() {
        for good in ["http://a.kr", " HTTPS://a.kr/?a=1#b\n", "mailto:a@b.kr"] {
            assert_eq!(address(good), Some(good.trim()));
        }
        for bad in ["http:a", "https:/a", "file:///C:/a.exe", "http ://a", "ftp://a", "http://a\r\nb", "https://a\0b", "mailto:a\tb", "가http://a", "", "calc.exe"] {
            assert_eq!(address(bad), None, "{bad:?}");
        }
        let all = chapter("", "<p><a href=' https://a.kr/&#10;'>가</a><a href='https://a.kr/&#13;&#10;b'>나</a><a href='http:a.xhtml'>다</a></p>");
        assert_eq!(all.links, [Some(Link::Outside("https://a.kr/".into())), None, None]);
    }

    #[test]
    fn style_sheets_are_read_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Each of them asks for the next one a hundred times. All of it together would be a hundred million rules.
        let layer = |next: &str| format!("{}p {{ font-style: italic }}", format!("@import '{next}'; ").repeat(100));
        let page = "<head><link rel='stylesheet' href='0.css'><link rel='stylesheet' href='/0.CSS'></head><body><p>글</p></body>";
        let all: Vec<(&str, Vec<u8>)> = vec![
            ("a.html", page.into()),
            ("0.css", layer("1.css").into()),
            ("1.css", layer("./2.css").into()),
            ("2.css", layer("x/../3.css").into()),
            ("3.css", format!("@import '0.css'; p {{ font-weight: bold }} {}", "b { margin: 0 }".repeat(100)).into()),
        ];
        let reads = Arc::new(AtomicUsize::new(0));
        let own = reads.clone();
        let names: Vec<(String, u32)> = all.iter().enumerate().map(|(i, (name, _))| (name.to_string(), i as u32)).collect();
        let contents: Vec<Bytes> = all.into_iter().map(|(_, data)| Arc::new(data)).collect();
        let files = Files::new(names.into_iter(), move |number| {
            own.fetch_add(1, Ordering::Relaxed);
            contents.get(number as usize).cloned()
        });
        let book = Book::read(&files).ok().unwrap();
        let look = text(&book.chapters[0], 0).runs[0].look;
        assert!(look.bold && look.italic);
        assert_eq!(reads.load(Ordering::Relaxed), 5);
        // Nobody writes a text that long.
        let long = self::files(&[("a.html", "<p>가</p>".as_bytes()), ("b.html", &vec![b' '; (32 << 20) + 1])]);
        assert!(long.text("a.html").is_some() && long.text("b.html").is_none());
    }

    /// A chapter in a folder of its own, a style sheet and fonts in others.
    fn dressed(css: &str, body: &str, fonts: &[(&str, &[u8])]) -> Book {
        let page = format!("<html><head><link rel='stylesheet' href='../Styles/a.css'/></head><body>{body}</body></html>");
        let all = [&[("OEBPS/Text/a.xhtml", page.as_bytes()), ("OEBPS/Styles/a.css", css.as_bytes())], fonts].concat();
        Book::read(&files(&all)).ok().unwrap()
    }

    const OWN: &str = "@font-face { font-family: 'ềểệ'; src: url('../Fonts/%C3%A9.ttf') } body { font-family: 'ềểệ' }";
    const KOREAN: &str = "마을 사람들은 흐뭇한 기분 속에서 뒷정리를 시작했다. 잔치의 끝을 보지 못하고 잠든 아이는 업혀서 방으로 돌아갔다. ";
    /// The same kind of text after its letters were exchanged.
    const SCRAMBLED: &str = "쩝 츧쯶둅 댈혘 볫뷮 뻑앙쵂욦 힠쩃뺃 꾢밧 숂묣 챵쎜 궜녗큖 꼪삘쿿 혘귾 긵쏎뒂 낱쀿 넹륗꼪 궢쏽쪐촢궜 앙빠팎녭뻑 뒮. ";

    #[test]
    fn text_finds_the_fonts_of_its_book() {
        let font = crate::gfx::tests::consolas();
        let fonts = |book: &Book| text(&book.chapters[0], 0).runs.iter().map(|r| r.look.font).collect::<Vec<_>>();
        // The name in the style sheet is not the one that the font has itself.
        let book = dressed(OWN, &format!("<p>{}</p>", KOREAN.repeat(5)), &[("OEBPS/Fonts/É.TTF", &font)]);
        assert_eq!((fonts(&book), book.fonts.embedded.len(), book.fonts.needs_book_font), (vec![Some(0)], 1, false));
        assert_eq!(book.fonts.embedded[0].family.to_string_lossy(), "Consolas");

        // Only what the text is written in is there, once for every file, and the first one is that of the most letters.
        let css = "@font-face { font-family: a; src: url(../Fonts/a.ttf) } @font-face { font-family: b; src: url(/OEBPS/Fonts/./b.ttf) } \
                   @font-face { font-family: c; src: url(gone.ttf), url(../Fonts/A.ttf) } @font-face { font-family: d; src: url(../Fonts/d.ttf) } \
                   @font-face { font-family: e; src: url(../Fonts/e.ttf) } .a { font-family: a } .b { font-family: b } .c { font-family: c } .e { font-family: e }";
        let body = "<p><i class='a'>가</i><i class='b'>나다라마</i><i class='c'>바</i><i class='e'>사아자차카타파</i><i>하</i></p>";
        let all: [(&str, &[u8]); 4] = [("OEBPS/Fonts/a.ttf", &font), ("OEBPS/Fonts/b.ttf", &font), ("OEBPS/Fonts/d.ttf", &font), ("OEBPS/Fonts/e.ttf", b"not a font")];
        let book = dressed(css, body, &all);
        assert_eq!((fonts(&book), book.fonts.embedded.len()), (vec![Some(1), Some(0), Some(1), None, None], 2));

        // A sheet in the document itself begins in its folder.
        let page = |name| format!("<head><style>@font-face {{ font-family: x; src: url({name}) }} p {{ font-family: x }}</style></head><body><p>가</p></body>");
        let (near, far) = (page("x.ttf"), page("../b/x.ttf"));
        let pages: [(&str, &[u8]); 5] = [("a/1.html", near.as_bytes()), ("b/2.html", near.as_bytes()), ("c/3.html", far.as_bytes()), ("4.html", near.as_bytes()), ("b/x.ttf", &font)];
        let book = Book::read(&files(&pages)).ok().unwrap();
        // They are in the order of their names: "4", "a", "b", "c".
        let found: Vec<Option<u16>> = book.chapters.iter().map(|c| text(c, 0).runs.first().and_then(|r| r.look.font)).collect();
        assert_eq!((found, book.fonts.embedded.len()), (vec![None, None, Some(0), Some(0)], 1));
    }

    #[test]
    fn some_books_need_their_fonts() {
        let font = crate::gfx::tests::consolas();
        let needs = |css: &str, body: &str, font: &[u8]| dressed(css, &format!("<p>{body}</p>"), &[("OEBPS/Fonts/é.ttf", font)]).fonts.needs_book_font;
        let (usual, odd) = (KOREAN.repeat(5), SCRAMBLED.repeat(5));
        assert!(needs(OWN, &odd, &font) && !needs(OWN, &usual, &font));
        // A few strange syllables can be names. Without a font that works, it makes no difference anyway.
        assert!(!needs(OWN, SCRAMBLED, &font) && !needs(OWN, &odd, b"broken") && !needs("", &odd, &font));
        // Only the letters that are written in the font of the book count.
        let part = OWN.replace("body {", "b {");
        assert!(!needs(&part, &format!("{odd}<b>{usual}</b>"), &font) && needs(&part, &format!("{}<b>{odd}</b>", usual.repeat(9)), &font));
        // Signs that nothing but their own font can show.
        assert!(needs(OWN, &"\u{E123}".repeat(16), &font) && !needs(OWN, &format!("{}{usual}", "\u{F8FF}".repeat(15)), &font));
        assert!(!needs(OWN, &"mountain ".repeat(90), &font));
        // Many rules that hide something mislead whoever copies the text, wherever they stand.
        let hiding = |count: usize| format!("{OWN} {}", "x.y { font-size: 0%; } ".repeat(count));
        assert!(needs(&hiding(50), &usual, &font) && !needs(&hiding(49), &usual, &font) && !needs(&hiding(50), &usual, b"broken"));
        // Whoever uses the same sheet many times has not written more rules.
        let page = b"<head><link rel='stylesheet' href='a.css'><style>b { margin: 0 }</style></head><p>\xEA\xB0\x80</p>".as_slice();
        let css = hiding(30).replace("../Fonts/%C3%A9.ttf", "x.ttf").replace("body {", "p {");
        let all = [("1.html", page), ("2.html", b"<link rel='stylesheet' href='a.css'><p>x</p>"), ("a.css", css.as_bytes()), ("x.ttf", &font)];
        let book = Book::read(&files(&all)).ok().unwrap();
        assert!(book.fonts.embedded.len() == 1 && !book.fonts.needs_book_font);
    }

    #[test]
    fn fonts_have_limits() {
        let font = crate::gfx::tests::consolas();
        let names: Vec<String> = (0..20).map(|n| format!("OEBPS/Fonts/{n}.ttf")).collect();
        let css: String = (0..20).map(|n| format!("@font-face {{ font-family: f{n}; src: url(../Fonts/{n}.ttf) }} .c{n} {{ font-family: f{n} }} ")).collect();
        let body: String = (0..20).map(|n| format!("<p class='c{n}'>{}</p>", "가".repeat(n + 1))).collect();
        let book = dressed(&css, &body, &names.iter().map(|n| (n.as_str(), font.as_slice())).collect::<Vec<_>>());
        let found: Vec<Option<u16>> = book.chapters[0].blocks.iter().map(|b| b.texts().next().unwrap().1.runs[0].look.font).collect();
        // Those with the least text are left out.
        assert_eq!((book.fonts.embedded.len(), &found[..4]), (16, [None; 4].as_slice()));
        assert_eq!(found[4..].iter().rev().copied().collect::<Vec<_>>(), (0..16).map(Some).collect::<Vec<_>>());

        // Something behind the end of a font does no harm, but makes it as large as anyone likes.
        let large = |size: usize| [font.to_vec(), vec![0; size - font.len()]].concat();
        let count = |sizes: &[usize]| {
            let all: Vec<Vec<u8>> = sizes.iter().map(|size| large(*size)).collect();
            let fonts: Vec<(&str, &[u8])> = names.iter().zip(&all).map(|(name, data)| (name.as_str(), data.as_slice())).collect();
            dressed(&css, &body, &fonts).fonts.embedded.len()
        };
        assert_eq!([count(&[32 << 20]), count(&[(32 << 20) + 1]), count(&[30 << 20, 30 << 20, 30 << 20])], [1, 0, 2]);
    }

    #[test]
    fn older_books_have_contents_of_their_own() {
        let package = br#"<package><manifest><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/><item id="a" href="a.html"/></manifest>
            <spine toc="ncx"><itemref idref="a"/></spine></package>"#;
        let ncx = r#"<ncx><docTitle><text>책</text></docTitle><navMap><navPoint><navLabel><text>1부</text></navLabel><content src="a.html"/>
            <navPoint><navLabel><text> 1장
              산 </text></navLabel><content src="a.html#x"/></navPoint></navPoint></navMap></ncx>"#;
        let all = |ncx: &str| {
            let page = "<p>가</p><h2 id=x>나 <i>다</i></h2>".as_bytes();
            let book = Book::read(&files(&[("META-INF/container.xml", CONTAINER), ("OEBPS/book.opf", package), ("OEBPS/toc.ncx", ncx.as_bytes()), ("OEBPS/a.html", page)]));
            book.ok().unwrap().contents.iter().map(|e| (e.title.clone(), e.level, e.spot.at)).collect::<Vec<_>>()
        };
        assert_eq!(all(ncx), [("1부".into(), 0, 0), ("1장 산".into(), 1, 1)]);
        // Without any, the headings have to do.
        assert_eq!(all(""), [("나 다".into(), 0, 0)]);
        // The question mark belongs to the left of these words.
        assert_eq!(all(&ncx.replace("1부", "מה זה?"))[0].0, "\u{200F}מה זה?\u{200F}");
    }

    #[test]
    fn some_books_cannot_be_read() {
        let page = "<p>가</p>".as_bytes();
        let lock = |method: &str, file: &str| {
            format!(r#"<encryption><enc:EncryptedData><enc:EncryptionMethod Algorithm="{method}"/><enc:CipherData><enc:CipherReference URI="{file}"/></enc:CipherData></enc:EncryptedData></encryption>"#)
        };
        let read = |list: &str| Book::read(&files(&[("a.html", page), ("META-INF/encryption.xml", list.as_bytes())])).err();
        assert_eq!(read(&lock("http://www.w3.org/2001/04/xmlenc#aes128-cbc", "a.html")), Some(Fault::Protected));
        assert_eq!(read(&lock("http://www.idpf.org/2008/embedding", "fonts/a.otf")), None);
        assert_eq!(read(&lock("http://www.w3.org/2001/04/xmlenc#aes128-cbc", "movie.mp4")), None);
        // Of a comic, only the pictures may be encrypted.
        let comic = |file: &str| {
            let list = lock("http://www.w3.org/2001/04/xmlenc#aes256-cbc", file);
            let pages: [(&str, &[u8]); 4] = [("1.html", b"<img src='img/A.jpg'/>"), ("2.html", b"<svg><image href='img/b.jpg'/></svg>"), ("img/a.jpg", b"?"), ("img/b.jpg", b"?")];
            Book::read(&files(&[pages.as_slice(), &[("img/c.jpg", b"?"), ("META-INF/encryption.xml", list.as_bytes())]].concat())).err()
        };
        assert_eq!(["img/a.jpg", "img/b.jpg", "img/c.jpg"].map(comic), [Some(Fault::Protected), Some(Fault::Protected), None]);
        assert_eq!(Book::read(&files(&[])).err(), Some(Fault::Empty));
        assert_eq!(Book::read(&files(&[("a.html", b"<p> </p><p><br/></p>")])).err(), Some(Fault::Empty));
        assert_eq!(Book::read(&files(&[("a.html", b"\x01\x99\0\x12\xFF")])).err(), Some(Fault::Empty));
    }

    #[test]
    fn text_is_put_together() {
        let body = "글자 <b>굵게</b>\n  이어서<br/>다음 줄<p> 문단 </p>\n\n<p></p><p>&nbsp;</p><p><br/></p><hr/><div>안<div>쪽</div>밖</div>";
        let all = chapter("", body);
        assert_eq!(shown(&all), ["글자 굵게 이어서", "다음 줄", "문단", "\u{A0}", " ", "―", "안", "쪽", "밖"]);
        assert_eq!(text(&all, 0).runs, [Run { from: 3, to: 5, look: Look { bold: true, ..Look::PLAIN } }]);
        assert_eq!(all.blocks.iter().map(|b| b.at).collect::<Vec<_>>(), [0, 9, 13, 15, 16, 17, 18, 19, 20]);
        let styled = "<html class='v'><head><style>.v { writing-mode: vertical-rl } html p { margin: 0 3em 0 1em }</style></head><body><p>글</p></body></html>";
        let book = Book::read(&files(&[("a.html", styled.as_bytes())])).ok().unwrap();
        assert_eq!((book.chapters[0].blocks[0].above, book.chapters[0].blocks[0].left), (3.0, 0.0));
        assert_eq!(all.blocks.iter().map(|b| b.above).collect::<Vec<_>>()[..5], [0.0, 0.0, 1.0, 1.0, 1.0]);
        assert_eq!(all.length, 21);
        assert_eq!(shown(&chapter("", "<p>가<rp>(</rp><ruby>漢<rt>한</rt></ruby> <q>말</q></p><svg><title>x</title></svg>")), ["가漢 “말”"]);
        assert_eq!(shown(&chapter("", "<pre>\na\n  b\n\nc\n</pre>끝")), ["a", "  b", " ", "c", "끝"]);
        assert_eq!(shown(&chapter("", "<p>하나<p>둘<ul><li>셋<li>넷</ul>")), ["하나", "둘", "• 셋", "• 넷"]);
        assert_eq!(shown(&chapter("", "<ol start=3><li>가<ul><li>나</ul><li value=9>다<li><p>라</p><p>마</p></ol>")), ["3. 가", "• 나", "9. 다", "10. 라", "마"]);
        assert_eq!([(Marker::Letter(false), 28), (Marker::Roman(true), 1994), (Marker::Roman(false), 0)].map(|(k, n)| marker(k, n)), ["ab.", "MCMXCIV.", "0."]);
    }

    /// What stands above the letters of the first paragraph.
    fn above(body: &str) -> Vec<(String, String)> {
        let chapter = chapter("", body);
        let text = text(&chapter, 0);
        let part = |r: &Ruby| (String::from_utf16_lossy(&text.letters[r.from as usize..r.to as usize]), String::from_utf16_lossy(&r.letters));
        text.rubies.iter().map(part).collect()
    }

    #[test]
    fn pronunciations_are_no_part_of_the_text() {
        let pairs = |all: &[(&str, &str)]| all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        // All the ways in which they are written: pair by pair, all letters first, in elements of older standards, in several
        // lines, and without the ends that may be left out.
        let ways = [
            "<ruby>漢<rp>(</rp><rt>かん</rt><rp>)</rp>字<rp>(</rp><rt>じ</rt><rp>)</rp></ruby>",
            "<ruby><rb>漢</rb><rb>字</rb><rt>かん</rt><rt>じ</rt></ruby>",
            "<ruby><rbc><rb>漢</rb><rb>字</rb></rbc><rtc><rt>かん</rt><rt>じ</rt></rtc></ruby>",
            "<ruby>\n  漢\n  <rt>\n かん </rt>\n  <span>字</span>\n  <rt>じ</rt>\n</ruby>",
            "<ruby>漢<rp>(<rt>かん<rp>)<rb>字<rp>(<rt>じ<rp>)</ruby>",
            "<ruby>漢<rt>かん</rt></ruby><ruby>字<rt>じ</rt></ruby>",
        ];
        for way in ways {
            let body = format!("<p>これは{way}です。</p>");
            assert_eq!(shown(&chapter("", &body)), ["これは漢字です。"], "{way}");
            assert_eq!(above(&body), pairs(&[("漢", "かん"), ("字", "じ")]), "{way}");
        }
        assert_eq!(above("<p>あ <ruby>流離<rt>さすら</rt></ruby> い</p>"), pairs(&[("流離", "さすら")]));

        // There is only room for one of them, and none for whole sentences. Nothing gets lost.
        let twice = "<p><ruby><ruby>漢字<rt>かんじ</rt></ruby><rt>한자</rt></ruby>와</p>";
        assert_eq!((shown(&chapter("", twice)), above(twice)), (vec!["漢字(한자)와".into()], pairs(&[("漢字", "かんじ")])));
        let more = "<p><ruby><rb>漢字</rb><rt>かんじ</rt><rt>한자</rt></ruby></p>";
        assert_eq!((shown(&chapter("", more)), above(more)), (vec!["漢字(한자)".into()], pairs(&[("漢字", "かんじ")])));
        let long = "글자 위에 놓기에는 아무래도 너무 길다고 할 수밖에 없는 풀이";
        assert_eq!(shown(&chapter("", &format!("<p><ruby>말<rt>{long}</rt></ruby>은</p>"))), [format!("말({long})은")]);
        assert_eq!(shown(&chapter("", "<p>가<ruby><rt>나</rt></ruby>다<rt>라</rt><ruby>마<rt> </rt></ruby></p>")), ["가(나)다(라)마"]);
        // Whatever ends the paragraph in between does not take letters away.
        assert_eq!(shown(&chapter("", "<p><ruby>漢<rt>か<br/>ん</rt></ruby>字</p>")), ["漢か", "ん字"]);

        // Titles are without them, and links lead to the letters below.
        let chapter = chapter("", "<h1>第<ruby>一<rt>いち</rt></ruby>章</h1><p>あ<ruby>山<rt id='x'>やま</rt></ruby>い</p><table><tr><td>1</td><td><ruby>川<rt>かわ</rt></ruby></td></tr></table>");
        assert_eq!((chapter.title.as_str(), chapter.anchors["x"]), ("第一章", 5));
        let Kind::Row(row) = &chapter.blocks[2].kind else { panic!() };
        assert_eq!(row.cells[1].text.rubies, [Ruby { from: 0, to: 1, letters: "かわ".encode_utf16().collect() }]);
        assert!(row.cells[1].text.width() == 1.0 && text(&chapter, 1).part(2, 3).rubies.is_empty() && text(&chapter, 1).part(1, 3).rubies[0].from == 0);
        let nav = Element::read(Markup::html("<ol><li><a href='a'><ruby>山<rp>(</rp><rt>やま</rt><rp>)</rp></ruby>へ</a></li></ol>"));
        assert_eq!(nav.text(), "山へ");
    }

    #[test]
    fn places_from_older_versions_are_found_again() {
        let chapter = chapter("", "<p>あ<ruby>漢<rt>かん</rt>字<rt>じ</rt></ruby>い</p><p>う<ruby>山<rt>やま</rt></ruby>え</p>");
        assert_eq!(shown(&chapter), ["あ漢字い", "う山え"]);
        // As the letters were counted before: every one of these is still the same afterwards.
        let before: Vec<char> = "あ漢(かん)字(じ)いう山(やま)え".chars().collect();
        let now: Vec<char> = "あ漢字いう山え".chars().collect();
        for (at, letter) in before.iter().enumerate() {
            let found = chapter.place_now(at as u32) as usize;
            match now.iter().position(|c| c == letter) {
                Some(place) => assert_eq!(found, place, "{letter}"),
                // What stood in brackets is above the letter before now.
                None => assert!(found == 2 || found == 3 || found == 6, "{at} {found}"),
            }
        }
        assert_eq!(chapter.place_now(before.len() as u32), now.len() as u32);
    }

    #[test]
    fn looks_come_from_the_sheet() {
        let css = "<style>body { font-size: 0.8em } p { margin: 0; text-indent: 1em } .c { text-align: center; margin-top: 2em } .x { display: none } \
                   h1 { page-break-before: always } .quote { margin: 1em 1.6em }</style>";
        let all = chapter(css, "<p>본문이 가장 길다</p><p class='c'>가운데</p><p class='x'>안 보임</p><h1>제목</h1><div class=quote><p>인용<br>둘째 줄</p></div>");
        assert_eq!(shown(&all), ["본문이 가장 길다", "가운데", "제목", "인용", "둘째 줄"]);
        // What most of the text is written in counts as normal, and all lengths follow.
        assert_eq!((text(&all, 0).size, text(&all, 0).indent), (1.0, 1.0));
        assert_eq!((text(&all, 1).align, all.blocks[1].above), (Align::Center, 2.0));
        assert_eq!((text(&all, 2).size, all.blocks[2].breaks, all.blocks[2].keep), (1.6, true, true));
        let called = chapter("", "<p epub:type='z3998:x bridgehead'>작은 제목</p><p role='heading'>더 작은 제목</p><p role='note'>글</p>");
        assert_eq!(called.blocks.iter().map(|b| b.keep).collect::<Vec<_>>(), [true, true, false]);
        assert_eq!((all.blocks[3].left, all.blocks[3].above, text(&all, 3).indent), (1.6, 1.12, 1.0));
        assert_eq!((all.blocks[4].left, all.blocks[4].above, text(&all, 4).indent), (1.6, 0.0, 0.0));
    }

    #[test]
    fn headings_are_known_by_their_looks() {
        let kept = |body: &str| chapter("", &format!("{body}<p>{}</p>", "산에 오른다. ".repeat(20))).blocks.iter().map(|b| b.keep).collect::<Vec<_>>();
        assert_eq!(kept("<p><b>1절.</b> <b>산</b></p><p style='font-size: 1.3em'>높이</p>"), [true, true, false]);
        assert_eq!(kept("<p><b>말:</b> 산에 간다</p><p style='font-size: 1.1em'>물</p>"), [false, false, false]);
        // Neither lists nor what is written below a picture.
        assert_eq!(kept("<ul><li><b>가</b></li></ul>"), [false, false]);
        assert_eq!(kept(&"<p><b>가</b></p>".repeat(4)), [false; 5]);
        assert_eq!(kept("<p>가</p><img src=large.gif><p><b>그림 1</b></p>"), [false; 4]);
        assert_eq!(kept(&format!("<p><b>{}</b></p>", "긴 글".repeat(30))), [false, false]);
    }

    #[test]
    fn pictures_stand_alone_or_in_the_line() {
        assert_eq!(shown(&chapter("", "<p>앞 <img src=small.gif> 뒤</p>")), ["앞 ▫ 뒤"]);
        assert_eq!(shown(&chapter("", "<p>앞 <img src=large.gif> 뒤</p>")), ["앞 ", "▣", " 뒤"]);
        assert_eq!(shown(&chapter("", "<p>앞 <img src=large.gif style='height: 1em'> 뒤</p>")), ["앞 ▫ 뒤"]);
        assert_eq!(shown(&chapter("", "<p><img src=small.gif></p><p>글</p>")), ["▣", "글"]);
        assert_eq!(shown(&chapter("", "<p>글<img src=gone.gif></p>")), ["글"]);
        assert_eq!(shown(&chapter("", "<p>글 <img src=gone.gif alt='하나'>.</p>")), ["글 하나."]);
        // Not everything that is put into a page is a picture, but then something else stands for it.
        assert_eq!(shown(&chapter("", "<object data=large.gif><p>그림</p></object><object data=a.mp4><p>영화</p></object>끝")), ["▣", "영화", "끝"]);
        assert_eq!(shown(&chapter("", "<p>앞 <embed src=small.gif> 뒤<embed src=a.xhtml></p>")), ["앞 ▫ 뒤"]);
        let cover = chapter("", "<div><svg width='100%' viewBox='0 0 600 800'><image width='600' xlink:href='large.gif'/></svg></div>");
        assert_eq!(cover.plate(), Some(&Picture { file: 2, width: None, height: None, shift: None }));
        let pages = files(&[("1.html", b"<img src=a.jpg>"), ("2.html", b"<p><img src=b.jpg></p>"), ("3.html", b" "), ("a.jpg", b"a"), ("b.jpg", b"b")]);
        assert_eq!(Book::read(&pages).ok().unwrap().only_pictures(), Some(vec![3, 4]));
    }

    #[test]
    fn drawings_are_pictures() {
        let drawing = |tag: &str| format!("<svg {tag}><path d='M0 0h9v9z'/><text>x</text></svg>");
        let formula = drawing("width='1em' height='12.8px' style='vertical-align: -0.25em'");
        let all = chapter("<style>body { font-size: 0.8em }</style>", &format!("<p>높이 {formula}는</p><div>{}</div><p>끝<svg/></p><p>.</p>", drawing("")));
        assert_eq!(shown(&all), ["높이 ▫는", "▣", "끝", "."]);
        // The letters around it are the measure for everything.
        let ems = |n: f32| Some(Extent::Ems(n));
        assert_eq!(text(&all, 0).pictures, [(3, Picture { file: DRAWN, width: ems(1.0), height: ems(1.0), shift: Some(-0.25) })]);
        assert_eq!(shown(&chapter("", &format!("<p>글{}</p>", drawing("style='display: none'")))), ["글"]);

        let package = br#"<package><manifest><item id="a" href="a.svg"/><item id="b" href="b.svg"/><item id="c" href="c.html"/></manifest>
            <spine><itemref idref="a"/><itemref idref="b"/><itemref idref="c"/></spine></package>"#;
        let all = [
            ("book.opf", package.as_slice()),
            ("a.svg", b"<?xml version='1.0'?><svg width='30' height='20'><rect width='9' height='9'/><image href='c.gif'/></svg>"),
            ("b.svg", b"<svg><image href='c.gif' width='9' height='9'/></svg>"),
            ("c.html", b"<img src='a.svg'>"),
            ("c.gif", b"GIF89a\x05\0\x04\0"),
        ];
        let files = files(&all);
        let book = Book::read(&files).ok().unwrap();
        // The second one is nothing but a frame around a picture.
        let plates: Vec<u32> = book.chapters.iter().map(|c| c.plate().unwrap().file).collect();
        assert_eq!(plates, [DRAWN, 4, 1]);
        assert_eq!([DRAWN, 4, 1, 2, 9, DRAWN + 1].map(|file| files.size_of(file)), [Some((30.0, 20.0)), Some((5.0, 4.0)), Some((30.0, 20.0)), Some((300.0, 150.0)), None, None]);
        assert_eq!([DRAWN, 4, 9].map(|file| files.path(file)), ["a.svg", "c.gif", ""]);
        // Whoever shows photos could not show these.
        assert_eq!(book.only_pictures(), None);
    }

    #[test]
    fn pictures_are_not_read_for_their_size() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let long = |start: &[u8]| [start, &vec![7; 2 * START]].concat();
        let svg = |length: usize| format!("<svg width='30' height='20'>{}</svg>", " ".repeat(length)).into_bytes();
        // The size of the second photo comes after a preview.
        let preview = [[0xFF, 0xE2, 0xF0, 0x00].as_slice(), &[7; 0xF000 - 2]].concat();
        let size = b"\xFF\xC0\0\x0B\x08\x01\x2C\x02\x58\x03";
        let contents = [
            long(b"GIF89a\x05\0\x04\0"),
            long(&[b"\xFF\xD8".as_slice(), size].concat()),
            long(&[b"\xFF\xD8".as_slice(), &preview, &preview, size].concat()),
            svg(10),
            svg(2 * START),
        ];
        let (contents, reads) = (Arc::new(contents), Arc::new(AtomicUsize::new(0)));
        let (all, starts, own) = (contents.clone(), contents.clone(), reads.clone());
        let files = Files::new(std::iter::empty(), move |number| {
            own.fetch_add(1, Ordering::Relaxed);
            all.get(number as usize).cloned().map(Arc::new)
        });
        let files = files.with_starts(move |number, count| starts.get(number as usize).map(|data| Arc::new(data[..count.min(data.len())].to_vec())));
        for (number, size, wanted) in [(0, Some((5.0, 4.0)), 0), (1, Some((600.0, 300.0)), 0), (2, Some((600.0, 300.0)), 1), (3, Some((30.0, 20.0)), 0), (4, Some((30.0, 20.0)), 1), (9, None, 0)] {
            assert_eq!((files.size_of(number), reads.swap(0, Ordering::Relaxed)), (size, wanted), "{number}");
            // Once is enough.
            assert_eq!((files.size_of(number), reads.swap(0, Ordering::Relaxed)), (size, 0), "{number}");
        }
    }

    #[test]
    fn small_pictures_stay_in_their_line() {
        let size = |width, height, shift| Picture { file: 0, width: Some(Extent::Ems(width)), height: Some(Extent::Ems(height)), shift }.small_size(1.0);
        let near = |size: [f32; 3], wanted: [f32; 3]| assert!(size.iter().zip(wanted).all(|(a, b)| (a - b).abs() < 1e-3), "{size:?}");
        // Its middle is where that of the letters is, or it stands where the book says.
        near(size(3.0, 1.0, None), [3.0, 1.0, 0.5 + MIDDLE]);
        near(size(3.0, 1.0, Some(-0.25)), [3.0, 1.0, 0.75]);
        // One that is too high becomes smaller as a whole.
        near(size(3.0, 2.6, Some(-1.0)), [1.5, 1.3, 0.8]);
        // Nothing leaves the line.
        near(size(1.0, 1.0, Some(5.0)), [1.0, 1.0, 1.2]);
        near(size(1.0, 0.5, Some(-5.0)), [1.0, 0.5, 0.0]);
        // Neither does one that is said to be smaller than nothing.
        near(size(-3.0, -1.0, None), [0.0, 0.0, MIDDLE]);
        let picture = |tag: &str| text(&chapter("", &format!("<p>앞 <img src=small.gif {tag}> 뒤</p>")), 0).pictures[0].1.clone();
        assert_eq!([picture("width=-16"), picture("style='width: -2em; height: -1px'")], [picture(""), picture("")]);
    }

    #[test]
    fn drawings_in_each_other_are_looked_at_once() {
        let clock = std::time::Instant::now();
        let many = 20_000;
        // Looking into each of them anew would take minutes.
        let nested = format!("{}<image href='large.gif'/>{}<p>끝</p>", "<svg>".repeat(many), "</svg>".repeat(many));
        assert_eq!(shown(&chapter("", &nested)), ["끝"]);
        for odd in ["<div><svg></div>", "<div hidden><svg>", "<svg><path/>", "<svg><svg></svg>", "<object data=large.gif><svg>"] {
            chapter("", &odd.repeat(many));
        }
        chapter("", &format!("{}{}", "<div>".repeat(DEEPEST + 9), "<svg><image href='large.gif'/><svg>".repeat(many)));
        assert!(clock.elapsed().as_secs() < 20, "{:?}", clock.elapsed());
        // One that is drawn may still stand in a frame, and the other way round.
        assert_eq!(shown(&chapter("", "<svg><svg><image href='large.gif'/></svg></svg><svg><svg><path/></svg></svg>글")), ["▣", "▣", "글"]);
    }

    #[test]
    fn pictures_have_their_share_of_a_book() {
        let names: Vec<String> = (1..=12).map(|n| format!("{n:02}.html")).collect();
        let mut pages: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"<p>&nbsp;</p><img id=x src=a.gif>".as_slice())).collect();
        pages.push(("a.gif", b"a"));
        let book = |letters: usize| {
            let about = format!("<p>{}</p>", "가".repeat(letters));
            Book::read(&files(&[pages.clone(), vec![("13.html", about.as_bytes())]].concat())).ok().unwrap()
        };
        // A word from the publisher at the end does not make a comic something to read.
        let comic = book(800);
        assert_eq!(comic.only_pictures().map(|p| p.len()), Some(12));
        assert!(book(5000).only_pictures().is_none());
        assert_eq!((comic.chapters[3].plate().is_some(), comic.chapters[3].length), (true, 1));
        // Each of the pictures counts as 401 letters.
        let spot = |chapter, at| Spot { chapter, at };
        assert_eq!([0.0, 0.5, 1.0].map(|f| comic.spot_at(f)), [spot(0, 0), spot(6, 0), spot(12, 799)]);
        assert_eq!(comic.fraction(spot(12, 400)), 5212.0 / 5612.0);
    }

    #[test]
    fn what_is_not_for_reading_stays_out() {
        let page = "<p>나<span epub:type='pagebreak' id='p12'>12</span>무 <a href='#p12'>거기</a></p><div role='doc-pagebreak' id='p13'>13</div><p>끝</p>";
        let all = chapter("", page);
        assert_eq!((shown(&all), &all.links), (vec!["나무 거기".into(), "끝".into()], &vec![Some(Link::Inside(Spot { chapter: 0, at: 1 }))]));
        let nav = "<nav epub:type='toc'><ol><li>첫 장</li></ol></nav><nav epub:type='page-list'><ol><li>1</li></ol></nav>";
        assert_eq!(shown(&chapter("", nav)), ["1. 첫 장"]);
        let switch = "<epub:switch><epub:case><p>CML</p></epub:case><epub:default><p>H2O</p></epub:default></epub:switch>";
        assert_eq!(shown(&chapter("", switch)), ["H2O"]);
        // The numbers of verses do not touch the words.
        let verses = "<p>산에 산에 <span>10</span></p><p><span>20</span>꽃 피네</p>";
        assert_eq!(shown(&chapter("<style>span { float: right }</style>", verses)), ["산에 산에\u{2003}10", "20\u{2003}꽃 피네"]);
    }

    #[test]
    fn formulas_are_written_in_one_line() {
        let formula = |inner: &str| shown(&chapter("", &format!("<p>앞 <math alttext='Alternative text not available'>{inner}</math> 뒤</p>"))).remove(0);
        let fraction = "<mrow> <msup> <mi>x</mi> <mn>2</mn> </msup>\n <mo>=</mo> <mfrac><mrow><mi>a</mi><mo>+</mo><mi>b</mi></mrow><mn>2</mn></mfrac></mrow>";
        assert_eq!(formula(fraction), "앞 x2 = (a+b)/2 뒤");
        assert_eq!(formula("<semantics><msqrt><mi>y</mi></msqrt><annotation>\\sqrt y</annotation></semantics>"), "앞 √(y) 뒤");
        let row = |a: u32, b: u32| format!("<mtr><mtd><mn>{a}</mn></mtd><mtd><mn>{b}</mn></mtd></mtr>");
        assert_eq!(formula(&format!("<mtable>{}{}</mtable>", row(1, 2), row(3, 4))), "앞 [1, 2; 3, 4] 뒤");
        assert_eq!(formula(&format!("<mfenced><mtable>{}</mtable><mi>sin</mi></mfenced>", row(1, 2))), "앞 (1, 2, sin) 뒤");
        // Many cells are only there to put the others in their places.
        let empty = "<mtd/><mtd> </mtd>";
        assert_eq!(formula(&format!("<mtable><mtr>{empty}<mtd><mn>1</mn></mtd>{empty}</mtr><mtr>{empty}</mtr><mtr>{empty}<mtd><mn>2</mn></mtd></mtr><mtr>{empty}</mtr></mtable>")), "앞 [1; 2] 뒤");

        let raised = chapter("", "<p><math><msubsup><mi>a</mi><mn>1</mn><mn>2</mn></msubsup></math></p>");
        assert_eq!(text(&raised, 0).runs.iter().map(|r| (r.from, r.look.raised, r.look.italic)).collect::<Vec<_>>(), [(0, 0, true), (1, -1, false), (2, 1, false)]);
        // Letters that end a line are only spaces.
        assert_eq!(shown(&chapter("", "<p>낱말<sup>1\u{2028}2</sup>은\u{85}이\u{2029}것</p>")), ["낱말1 2은 이 것"]);
        let alone = chapter("", "<p>앞</p><math display='block'><mi>x</mi></math>");
        assert_eq!((shown(&alone), text(&alone, 1).align), (vec!["앞".into(), "x".into()], Align::Center));
        // A picture goes before, and words only help if there is nothing else.
        assert_eq!(shown(&chapter("", "<p>글 <math altimg='small.gif'><mi>c</mi></math></p><p><math alttext='a+b'/></p>")), ["글 ▫", "a+b"]);
    }

    #[test]
    fn tables_become_rows() {
        let table = "<p>앞</p><table><caption>제목</caption><tr><th>이름</th><th>높이</th></tr><tr><td rowspan=2>산</td><td><p>740 m</p><p>둘째</p></td></tr><tr><td>800</td></tr></table>뒤";
        let all = chapter("", table);
        assert_eq!(shown(&all), ["앞", "제목", "이름 | 높이", "산 | 740 m\n둘째", "800", "뒤"]);
        let Kind::Row(row) = &all.blocks[4].kind else { panic!() };
        assert_eq!((row.cells[0].column, row.is_first, row.widths.len()), (1, false, 2));
        assert_eq!(all.blocks[3].texts().map(|(at, _)| at).collect::<Vec<_>>(), [7, 8]);
        assert!(text(&all, 2).runs[0].look.bold && all.blocks[5].at == 19);
        assert_eq!(shown(&chapter("", "<table><tr><td><img src=small.gif></td><td/><td>3 ha</td></tr></table>")), ["▫ |  | 3 ha"]);
        // More columns than anybody could read are no columns.
        let wide = |cells: usize, span: usize| shown(&chapter("", &format!("<table><tr>{}</tr><tr><td>끝</td></tr></table>", format!("<td colspan={span}>가</td>").repeat(cells)))).len();
        assert_eq!([wide(32, 1), wide(4, 8), wide(33, 1), wide(3, 11)], [2, 2, 34, 4]);
        let clock = std::time::Instant::now();
        assert_eq!(wide(20_000, 50), 20_001);
        assert!(clock.elapsed().as_secs() < 10);
        // Tables that only put things in their places.
        assert_eq!(shown(&chapter("", "<table><tr><td>하나</td></tr><tr><td>둘<img src=large.gif></td></tr></table>")), ["하나", "둘", "▣"]);
    }

    /// What stays in one line in the first paragraph.
    fn bound(css: &str, body: &str) -> Vec<String> {
        let chapter = chapter(&format!("<style>{css}</style>"), body);
        let text = text(&chapter, 0);
        assert!(!text.letters.contains(&0x2060));
        text.bonds.iter().map(|(from, to)| String::from_utf16(&text.letters[*from as usize..*to as usize]).unwrap()).collect()
    }

    #[test]
    fn words_of_some_elements_stay_together() {
        let css = "b { white-space: nowrap } .n { white-space: normal } p.w { white-space: nowrap }";
        assert_eq!(bound(css, "<p>그 <b>수도 는</b><b>\u{202E}조차\u{202C}</b> <b>x</b> 끝</p>"), ["수도 는", "\u{202E}조차\u{202C}"]);
        // The elements inside belong to it, unless they say something else.
        assert_eq!(bound(css, "<p><b>가<i>나</i><b>다</b> 라</b></p>"), ["가나다 라"]);
        assert_eq!(bound(css, "<p><b>가나<i class='n'>다 라</i>마바</b></p>"), ["가나", "마바"]);
        // White space belongs to where it was written.
        assert_eq!(bound(css, "<p>가<b> 나다 </b>라 <b> 마바</b></p>"), [" 나다", "마바"]);
        // A paragraph has to end somewhere, and so does a whole sentence.
        assert!(bound(css, "<p class='w'>산은 산이요 <i>물은 물이로다</i></p>").is_empty());
        assert_eq!([40, 41].map(|count| bound(css, &format!("<p><b>{}</b></p>", "가".repeat(count))).len()), [1, 0]);
        assert!(bound(css, "<pre><b class='n'>가 나</b></pre>").is_empty());
    }

    #[test]
    fn some_books_only_break_lines_between_words() {
        let css = "body { word-break: keep-all } .n { word-break: normal }";
        // Between European letters no line ends anyway.
        assert_eq!(bound(css, "<p>산은 A4용지, 돌아<i>갔</i>다. abc def</p>"), ["산은", "4용지,", "돌아갔다."]);
        assert!(bound("", "<p>산은 산이요</p>").is_empty() && bound(css, "<p class='n'>산은 산이요</p>").is_empty());
        assert!(bound(css, "<pre>산은 산이요</pre>").is_empty() && bound(css, "<p>https://dobong.go.kr/a/b-c</p>").is_empty());
        // Marks for the direction are in the middle of words, and do not make them longer.
        let marked = format!("가\u{202E}나{}\u{202C}\u{200E}다.", "\u{200E}".repeat(30));
        assert_eq!(bound(css, &format!("<p>{marked} 라</p>")), [marked]);
        // After some signs a line may end all the same.
        assert_eq!(bound(css, "<p>정말?그래…아니「산이」라고 북한-남한 서울(강북)에서</p>"), ["정말?", "그래…", "아니", "「산이」", "라고", "북한-", "남한", "서울(강북)에서"]);
        assert_eq!(bound(css, "<p>\u{E001}\u{E002} \u{20000}山 가\u{200B}나다</p>"), ["\u{E001}\u{E002}", "\u{20000}山", "나다"]);
        assert_eq!([24, 25].map(|count| bound(css, &format!("<p>{}</p>", "가".repeat(count))).len()), [1, 0]);
    }

    #[test]
    fn bonds_follow_their_letters() {
        let css = "<style>body { word-break: keep-all }</style>";
        let row = chapter(css, "<table><tr><td><p>산은</p><p>물은 강</p></td><td>나라</td></tr></table>");
        assert_eq!(row.blocks[0].texts().map(|(_, text)| text.bonds.clone()).collect::<Vec<_>>(), [vec![(0, 2), (3, 5)], vec![(0, 2)]]);
        let whole = Text { letters: vec![0xAC00; 9], bonds: vec![(0, 3), (4, 9)], ..Text::EMPTY };
        assert_eq!((whole.part(2, 6).bonds, whole.part(1, 3).bonds), (vec![(2, 4)], vec![(0, 2)]));
        // Between two pictures, or where a long paragraph is cut.
        let cut = chapter(css, &format!("<p>산은<img src='large.gif'/>물은 {}</p>", "강산 ".repeat(2500)));
        for (_, text) in cut.blocks.iter().flat_map(|b| b.texts()) {
            assert!(!text.bonds.is_empty() && text.bonds.iter().all(|(from, to)| to - from == 2 && *to as usize <= text.letters.len()));
        }
    }

    #[test]
    fn long_paragraphs_are_cut_between_sentences() {
        let all = chapter("", &format!("<p style='text-indent: 1em'>{}</p>", "산에 오른다. ".repeat(2000)));
        assert_eq!(all.blocks.len(), 3);
        for (i, block) in all.blocks.iter().enumerate() {
            let text = text(&all, i);
            assert!(text.letters.len() <= LONGEST && text.letters.starts_with(&"산에".encode_utf16().collect::<Vec<_>>()));
            assert_eq!((text.indent, block.above), if i == 0 { (1.0, 1.0) } else { (0.0, 0.0) });
        }
        // The first part keeps what stands in front of the whole item.
        let item = chapter("", &format!("<ol><li>{}</li><li>끝</li></ol>", "산에 오른다. ".repeat(2000)));
        let markers: Vec<&str> = (0..item.blocks.len()).map(|i| text(&item, i).marker.as_str()).collect();
        assert_eq!(markers, ["1.", "", "", "2."]);
        let halves = "\u{1F600}".repeat(4000).encode_utf16().collect::<Vec<_>>();
        assert_eq!(end_of_sentence(&halves[1..]) % 2, 1);
        // Whatever a document looks like, it does no harm.
        for odd in ["<table><td><table><tr><td>a</table>b", "</p></table></td><li>", "<img><br><hr", "<p><table><p></table></p>", "<ol><ol><li></ol>"] {
            chapter("", &odd.repeat(300));
        }
    }
}