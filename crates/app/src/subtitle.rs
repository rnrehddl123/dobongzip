//! Subtitles: what is to be read while a film is running. Every program that makes them has a notation of its own, and nobody
//! keeps to the rules, so whatever looks like a time and a text is taken for that.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::ops::Range;

use dz_engine::lang::tr;
use dz_engine::names;
use windows::core::Result;
use windows::Win32::Foundation::E_FAIL;

use crate::gfx::{Align, Canvas, Color, Font, Pixels, Rect};
use crate::markup::{Event, Markup};
use crate::novel;
use crate::sorting;
use crate::tree::{kind_of, Kind};

/// In bytes. Larger files are something else.
pub const LARGEST: usize = 16 << 20;

pub const ENDINGS: [&str; 6] = ["srt", "vtt", "smi", "sami", "ass", "ssa"];

pub fn is_subtitle(name: &str) -> bool {
    ENDINGS.contains(&names::extension(name).as_str())
}

// ---- languages ----

pub const KOREAN: &str = "한국어";
const ENGLISH: &str = "영어";

/// How people call a language, how they do it in English, and how files do that. The first one stands for the language
/// everywhere in the program.
const LANGUAGES: [(&str, &str, &[&str]); 14] = [
    (KOREAN, "Korean", &["ko", "kor", "kr", "krcc", "kocc", "korean", "한국어", "한글"]),
    (ENGLISH, "English", &["en", "eng", "encc", "egcc", "english", "영어", "영문"]),
    ("일본어", "Japanese", &["ja", "jpn", "jp", "jpcc", "jacc", "japanese", "일본어", "일어"]),
    ("중국어", "Chinese", &["zh", "zho", "chi", "chs", "cht", "cn", "cncc", "zhcc", "chinese", "중국어"]),
    ("스페인어", "Spanish", &["es", "spa", "spanish"]),
    ("프랑스어", "French", &["fr", "fre", "fra", "french"]),
    ("독일어", "German", &["de", "ger", "deu", "german"]),
    ("이탈리아어", "Italian", &["it", "ita", "italian"]),
    ("포르투갈어", "Portuguese", &["pt", "por", "portuguese"]),
    ("러시아어", "Russian", &["ru", "rus", "russian"]),
    ("베트남어", "Vietnamese", &["vi", "vie", "vietnamese"]),
    ("태국어", "Thai", &["th", "tha", "thai"]),
    ("인도네시아어", "Indonesian", &["id", "ind", "indonesian"]),
    ("아랍어", "Arabic", &["ar", "ara", "arabic"]),
];

/// "ko-KR", "kor", "KRCC" and "한글" are all the same. The first word that is known counts.
pub fn language(text: &str) -> Option<&'static str> {
    text.split(|c: char| !c.is_alphanumeric()).find_map(|word| {
        let word = word.to_lowercase();
        LANGUAGES.iter().find(|(_, _, names)| names.contains(&word.as_str())).map(|(name, ..)| *name)
    })
}

/// What to show for one of them.
pub fn called(language: &'static str) -> &'static str {
    LANGUAGES.iter().find(|(name, ..)| *name == language).map_or(language, |(korean, english, _)| tr(korean, english))
}

/// The one that people most likely want to read, which is that of the program.
pub fn own() -> &'static str {
    tr(KOREAN, ENGLISH)
}

/// For those who do not say so. Letters that many languages share do not tell anything.
fn language_of(texts: &[String]) -> Option<&'static str> {
    let some: String = texts.iter().take(500).flat_map(|text| [text.as_str(), "\n"]).collect();
    match novel::language_of(&some, None) {
        "ko" => Some(KOREAN),
        "ja" => Some("일본어"),
        "zh" | "zh-tw" => Some("중국어"),
        _ => None,
    }
}

// ---- what is to be read when ----

/// One subtitle as it is written down, in milliseconds.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    from: u32,
    to: u32,
    text: String,
}

/// What is to be read between two moments. No two of them overlap.
#[derive(Clone, Debug, PartialEq)]
struct Moment {
    from: u32,
    to: u32,
    /// Its part of [`Track::shown`].
    shown: Range<usize>,
}

/// The subtitles in one language.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// How the file calls it, if there are several in there.
    pub name: String,
    pub language: Option<&'static str>,
    /// Every text once, however many moments it is to be read in.
    texts: Vec<String>,
    /// Positions in there, for one moment after the other.
    shown: Vec<u32>,
    moments: Vec<Moment>,
}

impl Track {
    fn new(name: String, language: Option<&'static str>, lines: Vec<Line>) -> Option<Track> {
        let (texts, shown, moments) = arranged(lines);
        let language = language.or_else(|| language_of(&texts));
        (!moments.is_empty()).then_some(Track { name, language, texts, shown, moments })
    }

    pub fn is_own(&self) -> bool {
        self.language == Some(own())
    }

    /// How much memory it takes, in bytes.
    pub fn size(&self) -> usize {
        let texts: usize = self.texts.iter().map(|text| text.len() + size_of::<String>()).sum();
        texts + size_of_val(&self.shown[..]) + size_of_val(&self.moments[..])
    }

    /// What is to be read after so many seconds. Whoever wants subtitles to come sooner looks at a later time.
    pub fn at(&self, seconds: f64) -> Option<Cow<'_, str>> {
        let (next, time) = self.next(seconds)?;
        let moment = self.moments[..next].last().filter(|m| time < m.to.into())?;
        let text = |at: &u32| self.texts[*at as usize].as_str();
        Some(match &self.shown[moment.shown.clone()] {
            [only] => text(only).into(),
            several => several.iter().map(text).collect::<Vec<_>>().join("\n").into(),
        })
    }

    /// Seconds until something else is to be read.
    pub fn changes_in(&self, seconds: f64) -> Option<f64> {
        let (next, time) = self.next(seconds)?;
        let end = self.moments[..next].last().map(|m| m.to).filter(|to| i64::from(*to) > time);
        let change = end.or(self.moments.get(next).map(|m| m.from))?;
        Some(change as f64 / 1000.0 - seconds)
    }

    /// The first moment that has not begun yet, and the time in its numbers. Whoever lets subtitles come later is before the
    /// beginning for a while, where not even the first one is to be read.
    fn next(&self, seconds: f64) -> Option<(usize, i64)> {
        if !seconds.is_finite() {
            return None;
        }
        let time = (seconds * 1000.0).round() as i64;
        Some((self.moments.partition_point(|m| i64::from(m.from) <= time), time))
    }
}

/// People cannot read more than this at once.
const MOST_AT_ONCE: usize = 8;

/// Subtitles may be shown at the same time: somebody speaks while there is something written on a wall. Returns the texts, which
/// of them are to be read for one moment after the other, and those moments.
fn arranged(mut lines: Vec<Line>) -> (Vec<String>, Vec<u32>, Vec<Moment>) {
    /// Nobody means it if two of them overlap for such a short time.
    const SLOPPY: u32 = 150;
    lines.retain(|l| l.to > l.from && !l.text.is_empty());
    sorting::sort_by_key(&mut lines, |l| l.from);
    for i in 1..lines.len() {
        let next = lines[i].from;
        let line = &mut lines[i - 1];
        if line.to > next && line.to - next <= SLOPPY && line.from < next {
            line.to = next;
        }
    }
    let mut known = HashMap::<&str, u32>::new();
    let mut numbers = Vec::with_capacity(lines.len());
    for line in &lines {
        let new = known.len() as u32;
        numbers.push(*known.entry(line.text.as_str()).or_insert(new));
    }
    let mut turns: Vec<u32> = lines.iter().flat_map(|l| [l.from, l.to]).collect();
    turns.sort_unstable();
    turns.dedup();

    let (mut shown, mut moments) = (Vec::<u32>::new(), Vec::<Moment>::new());
    // Everything that is to be read at the moment, by the line that it came with first: its text, and until when. There may be
    // more than anybody can read, because those that have no room yet get it when others go.
    let (mut open, mut next) = (BTreeMap::<usize, (u32, u32)>::new(), 0);
    let mut places = HashMap::<u32, usize>::new();
    let mut ends = BinaryHeap::<Reverse<(u32, usize)>>::new();
    for turn in turns.windows(2) {
        let (from, to) = (turn[0], turn[1]);
        while let Some(Reverse((_, place))) = ends.peek().copied().filter(|Reverse((end, _))| *end <= from) {
            ends.pop();
            // The same text may have come once more in the meantime, and stays longer then.
            if let Some((text, _)) = open.get(&place).copied().filter(|(_, end)| *end <= from) {
                open.remove(&place);
                places.remove(&text);
            }
        }
        while let Some(line) = lines.get(next).filter(|l| l.from <= from) {
            // Signs often lie on top of each other several times, to give them an edge. They are read once.
            let place = *places.entry(numbers[next]).or_insert(next);
            let (_, end) = open.entry(place).or_insert((numbers[next], line.to));
            *end = line.to.max(*end);
            ends.push(Reverse((line.to, place)));
            next += 1;
        }
        if open.is_empty() {
            continue;
        }
        let begin = shown.len();
        shown.extend(open.values().take(MOST_AT_ONCE).map(|(text, _)| *text));
        match moments.last_mut() {
            Some(last) if last.to == from && shown[last.shown.clone()] == shown[begin..] => {
                last.to = to;
                shown.truncate(begin);
            }
            _ => moments.push(Moment { from, to, shown: begin..shown.len() }),
        }
    }
    shown.shrink_to_fit();
    moments.shrink_to_fit();
    let mut texts = Vec::with_capacity(known.len());
    for (line, number) in lines.into_iter().zip(numbers) {
        if number as usize == texts.len() {
            texts.push(line.text);
        }
    }
    (texts, shown, moments)
}

// ---- notations ----

/// Reads a file. The one notation that is common in Korea may hold several languages. `declared` is the language that the name
/// of the file speaks of.
pub fn read(name: &str, data: &[u8], declared: Option<&'static str>) -> Vec<Track> {
    let text = novel::text_of(data).0.replace("\r\n", "\n").replace('\r', "\n");
    // Names are often wrong about it.
    let start: String = text.chars().take(4096).collect::<String>().to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| start.contains(word));
    let ending = names::extension(name);
    let lines = if start.trim_start().starts_with("webvtt") {
        in_vtt(&text)
    } else if has(&["<sami", "<sync"]) || matches!(ending.as_str(), "smi" | "sami") {
        return in_smi(&text, declared);
    } else if has(&["[script info]", "[events]", "[v4"]) || matches!(ending.as_str(), "ass" | "ssa") {
        in_ass(&text)
    } else if ending == "vtt" {
        in_vtt(&text)
    } else {
        in_srt(&text)
    };
    Track::new(String::new(), declared, lines).into_iter().collect()
}

/// "1:02:03,450", also without hours and with a point.
fn time(text: &str) -> Option<u32> {
    let text = text.trim();
    let (clock, fraction) = text.rsplit_once([',', '.']).unwrap_or((text, "0"));
    let parts: Vec<u64> = clock.split(':').map(|part| part.trim().parse::<u32>().ok().map(u64::from)).collect::<Option<_>>()?;
    let digits: String = fraction.trim().chars().take(3).collect();
    if !(2..=3).contains(&parts.len()) || digits.is_empty() {
        return None;
    }
    let seconds = parts.iter().fold(0u64, |sum, part| sum * 60 + part);
    u32::try_from(seconds * 1000 + format!("{digits:0<3}").parse::<u64>().ok()?).ok()
}

/// "00:00:01,000 --> 00:00:02,500", and perhaps something about the place.
fn span(line: &str) -> Option<(u32, u32)> {
    let (from, to) = line.split_once("-->")?;
    Some((time(from)?, time(to.split_whitespace().next()?)?))
}

fn in_srt(text: &str) -> Vec<Line> {
    let lines: Vec<&str> = text.split('\n').collect();
    let spans: Vec<(usize, (u32, u32))> = lines.iter().enumerate().filter_map(|(at, line)| Some((at, span(line)?))).collect();
    let mut found = Vec::new();
    for (i, (at, (from, to))) in spans.iter().enumerate() {
        // Everything until the next one belongs to it, because there may be empty lines in between. Only not its number.
        let next = spans.get(i + 1).map(|(at, _)| *at);
        let mut own = &lines[at + 1..next.unwrap_or(lines.len())];
        if let (Some(_), Some((number, rest))) = (next, own.split_last()) {
            let number = trimmed(number);
            if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
                own = rest;
            }
        }
        found.push(Line { from: *from, to: *to, text: plain(&own.join("\n"), false) });
    }
    found
}

/// Subtitles that are still on their way, in the notation of [`in_srt`]. What has been read once is not read again.
#[derive(Default)]
pub struct Growing {
    lines: Vec<Line>,
    /// How much of the text they are.
    done: usize,
}

impl Growing {
    /// `text` is all there is so far, up to the end of one of them.
    pub fn read(&mut self, text: &str, language: Option<&'static str>) -> Option<Track> {
        if !text.is_char_boundary(self.done) {
            // This is not what it was before.
            *self = Growing::default();
        }
        let fresh = &text[self.done..];
        // The last one may go on after an empty line. It begins with its number, if it has one.
        let (mut last, mut at, mut before) = (0, 0, None);
        for line in fresh.split_inclusive('\n') {
            if span(line).is_some() {
                last = before.unwrap_or(at);
            }
            let number = trimmed(line);
            before = (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(at);
            at += line.len();
        }
        let read = |text: &str| in_srt(&text.replace('\r', ""));
        self.lines.extend(read(&fresh[..last]));
        self.done += last;
        let lines = self.lines.iter().cloned().chain(read(&fresh[last..])).collect();
        Track::new(String::new(), language, lines)
    }
}

fn in_vtt(text: &str) -> Vec<Line> {
    let (mut found, mut lines) = (Vec::new(), text.split('\n'));
    while let Some(line) = lines.next() {
        if let Some((from, to)) = span(line) {
            // Remarks may follow after an empty line.
            let own: Vec<&str> = lines.by_ref().take_while(|line| !line.trim().is_empty()).collect();
            found.push(Line { from, to, text: plain(&own.join("\n"), false) });
        }
    }
    found
}

fn in_ass(text: &str) -> Vec<Line> {
    // Unless the file says something else.
    let (mut count, mut from, mut to, mut words) = (10, 1, 2, 9);
    let mut found = Vec::new();
    for line in text.split('\n') {
        let Some((key, value)) = line.split_once(':') else { continue };
        if key.trim().eq_ignore_ascii_case("format") {
            let names: Vec<String> = value.split(',').map(|name| name.trim().to_ascii_lowercase()).collect();
            let place = |name: &str| names.iter().position(|n| n == name);
            // There is another one for the styles.
            if let (Some(start), Some(end), Some(text)) = (place("start"), place("end"), place("text")) {
                (count, from, to, words) = (names.len(), start, end, text);
            }
        } else if key.trim().eq_ignore_ascii_case("dialogue") {
            let parts: Vec<&str> = value.splitn(count, ',').collect();
            let part = |at: usize| parts.get(at).copied().unwrap_or_default();
            if let (Some(from), Some(to)) = (time(part(from)), time(part(to))) {
                found.push(Line { from, to, text: plain(&without_drawings(part(words)), true) });
            }
        }
    }
    found
}

/// Takes out what is drawn with letters, which stands behind something like "{\p1}", and says what else is written in signs.
fn without_drawings(text: &str) -> String {
    let (mut out, mut rest, mut is_drawing) = (String::new(), text, false);
    while !rest.is_empty() {
        let (words, more) = rest.split_at(rest.find('{').unwrap_or(rest.len()));
        if !is_drawing {
            out.push_str(words);
        }
        let Some((signs, after)) = more.split_once('}') else {
            // It never ends, so it is just a letter.
            out.push_str(if is_drawing { "" } else { more });
            break;
        };
        for sign in signs.split('\\').skip(1) {
            if let Some(size) = sign.strip_prefix('p').and_then(|size| size.trim().parse::<u32>().ok()) {
                is_drawing = size > 0;
            }
        }
        rest = after;
    }
    out.replace("\\N", "\n").replace("\\n", " ").replace("\\h", " ")
}

/// Without tags and signs. In some notations everything in braces is one.
fn plain(text: &str, all_braces: bool) -> String {
    let mut letters = String::with_capacity(text.len());
    for event in Markup::html(text) {
        match event {
            Event::Text(text) => letters.push_str(&text),
            Event::Open(tag) if tag.name == "br" => letters.push('\n'),
            _ => {}
        }
    }
    let mut out = String::with_capacity(letters.len());
    let mut rest = letters.as_str();
    // "{\an8}" is a sign, and so is "<00:01:02.500>".
    while let Some(at) = rest.find(['{', '<']) {
        out.push_str(&rest[..at]);
        let (open, inner) = (&rest[at..at + 1], &rest[at + 1..]);
        let is_sign = match open {
            "{" => all_braces || inner.starts_with('\\') || inner.as_bytes().get(1) == Some(&b':'),
            _ => inner.starts_with(|c: char| c.is_ascii_digit()) && inner.find('>').is_some_and(|end| time(&inner[..end]).is_some()),
        };
        match inner.find(if open == "{" { '}' } else { '>' }).filter(|_| is_sign) {
            Some(end) => rest = &inner[end + 1..],
            None => {
                out.push_str(open);
                rest = inner;
            }
        }
    }
    out.push_str(rest);
    out.split('\n').map(trimmed).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n")
}

/// Some letters cannot be seen at all, and mean that nothing is to be read.
fn trimmed(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{200B}' | '\u{FEFF}'))
}

/// One of the languages in a file, with what is to be read from each moment on.
#[derive(Default)]
struct Class {
    key: String,
    name: String,
    language: Option<&'static str>,
    points: Vec<(u32, String)>,
}

fn in_smi(text: &str, declared: Option<&'static str>) -> Vec<Track> {
    fn class<'a>(classes: &'a mut Vec<Class>, key: &str) -> &'a mut Class {
        let at = classes.iter().position(|c| c.key == key).unwrap_or_else(|| {
            classes.push(Class { key: key.to_string(), name: key.to_string(), language: language(key), points: Vec::new() });
            classes.len() - 1
        });
        &mut classes[at]
    }
    let mut classes = Vec::new();
    let (mut now, mut key, mut in_style) = (None::<u32>, String::new(), false);
    for event in Markup::html(text) {
        let words = match event {
            Event::Open(tag) => match tag.name.as_str() {
                "style" => {
                    in_style = true;
                    continue;
                }
                "sync" => {
                    let start = tag.get("start").unwrap_or_default();
                    let digits = start.trim().split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
                    now = digits.parse().ok();
                    continue;
                }
                "p" => {
                    if let Some(name) = tag.get("class") {
                        key = name.trim().to_uppercase();
                    }
                    "".into()
                }
                "br" => "\n".into(),
                _ => continue,
            },
            Event::Close(name) => {
                in_style &= name != "style";
                continue;
            }
            Event::Text(words) if in_style => {
                for rule in words.split('}') {
                    let Some((selector, body)) = rule.split_once('{') else { continue };
                    let Some((_, name)) = selector.rsplit_once('.') else { continue };
                    let of = |wanted: &str| {
                        let pairs = body.split(';').filter_map(|pair| pair.split_once(':'));
                        pairs.filter(|(name, _)| name.trim().eq_ignore_ascii_case(wanted)).map(|(_, value)| value.trim().to_string()).next()
                    };
                    let known = class(&mut classes, &name.trim().to_uppercase());
                    known.language = of("lang").and_then(|l| language(&l)).or(known.language).or_else(|| language(&of("name")?));
                    known.name = of("name").filter(|n| !n.is_empty()).unwrap_or(std::mem::take(&mut known.name));
                }
                continue;
            }
            // Line breaks are only there to make the file look better.
            Event::Text(words) => words.replace(['\n', '\t'], " "),
        };
        if let Some(now) = now {
            let points = &mut class(&mut classes, &key).points;
            match points.last_mut().filter(|(at, _)| *at == now) {
                // The name of the speaker may stand in a paragraph of its own.
                Some((_, text)) => {
                    let is_new = words.is_empty() && !text.is_empty();
                    text.push_str(if is_new { "\n" } else { &words });
                }
                None => points.push((now, words)),
            }
        }
    }
    let is_only = classes.iter().filter(|c| !c.points.is_empty()).count() == 1;
    let track = |mut class: Class| {
        // The languages may stand one after the other, or together at each moment.
        sorting::sort_by_key(&mut class.points, |(at, _)| *at);
        let ends = class.points.iter().skip(1).map(|(at, _)| *at).chain(class.points.last().map(|(at, _)| at.saturating_add(5000)));
        let line = |((from, text), to): (&(u32, String), u32)| Line { from: *from, to, text: in_order(&plain(text, false)) };
        let lines = class.points.iter().zip(ends.collect::<Vec<_>>()).map(line).collect();
        Track::new(if is_only { String::new() } else { class.name }, class.language.or(declared.filter(|_| is_only)), lines)
    };
    classes.into_iter().filter_map(track).collect()
}

/// With one space where there were several.
fn in_order(text: &str) -> String {
    let line = |line: &str| line.split(' ').filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
    text.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

// ---- which ones belong to a film ----

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Match {
    /// Position among the names.
    pub index: usize,
    pub language: Option<&'static str>,
}

/// The subtitles that belong to a film, out of the names of everything that lies next to it. The best ones come first.
pub fn matching(film: &str, names: &[&str]) -> Vec<Match> {
    let stem = |name: &str| names::split_extension(name).0.to_lowercase();
    let own = stem(film);
    let is_audio = kind_of(film) == Kind::Audio;
    let films: Vec<String> = names.iter().filter(|n| kind_of(n) == Kind::Video).map(|n| stem(n)).collect();
    let mut found = Vec::new();
    for (index, name) in names.iter().enumerate() {
        if !is_subtitle(name) || names::is_junk(name) {
            continue;
        }
        let whole = stem(name);
        let (rank, language) = match whole.strip_prefix(&own) {
            Some("") => (0, None),
            // "1화.ko.srt" belongs to "1화.mp4", but not if there is a "1화.ko.mp4" as well.
            Some(rest) if rest.starts_with('.') || rest.starts_with([' ', '_', '-', '(', '[']) && language(rest).is_some() => {
                if films.iter().any(|film| film.len() > own.len() && whole.starts_with(film.as_str())) {
                    continue;
                }
                // Some only hold what is written on walls.
                (if rest.contains("forced") { 2 } else { 1 }, language(rest))
            }
            // Next to a single film there are no others that it could belong to.
            // Audio folders hold many tracks, so a song never picks up an unrelated subtitle.
            _ if !is_audio && films.len() <= 1 => (3, language(&whole)),
            _ => continue,
        };
        found.push(((rank, names::sort_key(name)), Match { index, language }));
    }
    sorting::sort_by(&mut found, |a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, found)| found).collect()
}

/// The one to begin with.
pub fn best<'a>(tracks: impl Iterator<Item = &'a Track>) -> Option<usize> {
    let mut first = None;
    for (at, track) in tracks.enumerate() {
        if track.is_own() {
            return Some(at);
        }
        first = first.or(Some(at));
    }
    first
}

// ---- drawing ----

/// Writes into the lower part of the window. `lift` makes room for whatever is down there, `percent` is how large the
/// letters are to be, and `backdrop` puts a dark box behind them instead of a thin outline.
pub fn draw(c: &Canvas, window: Rect, lift: f32, text: &str, percent: u32, backdrop: bool) {
    if text.is_empty() {
        return;
    }
    let size = (window.h * 0.043).clamp(14.0, 64.0) * percent as f32 / 100.0;
    let (font, line) = (Font::new(size, 600), (size * 1.38).round());
    // Large letters in a small window still need some room.
    let widest = (window.w * 0.88 - size).max(40.0);
    let width = text.split('\n').map(|line| c.text_width(line, font)).fold(0.0, f32::max).min(widest).ceil() + 1.0;
    // Never more than what fits into the window.
    let lines = ((window.h - lift) * 0.8 / line).max(1.0) as u32;
    let height = c.paragraph_height(width, text, font, line, lines);
    let bottom = window.bottom() - (window.h * 0.045).max(14.0) - lift;
    let (beside, above) = (size * 0.5, size * 0.18);
    let place = Rect::new(window.cx() - width / 2.0, bottom - above - height, width, height);
    if backdrop {
        c.fill(c.snapped(place.inset_xy(-beside, -above)), size * 0.32, Color::BLACK.alpha(0.58));
    } else {
        // Without a box behind them, a thin dark rim and soft shadow keep white letters readable on bright scenes.
        let rim = (size * 0.055).clamp(1.0, 2.4);
        let diag = rim * std::f32::consts::FRAC_1_SQRT_2;
        let shifted = |dx, dy| Rect::new(place.x + dx, place.y + dy, place.w, place.h);
        c.paragraph(shifted(0.0, rim * 1.25), text, font, Align::Center, Color::BLACK.alpha(0.45), line, lines);
        for (dx, dy) in [(-rim, 0.0), (rim, 0.0), (0.0, -rim), (0.0, rim), (-diag, -diag), (diag, -diag), (-diag, diag), (diag, diag)] {
            c.paragraph(shifted(dx, dy), text, font, Align::Center, Color::BLACK.alpha(0.78), line, lines);
        }
    }
    c.paragraph(place, text, font, Align::Center, Color::WHITE, line, lines);
}

/// How large one unit of [`draw`] is in a picture that is so many pixels high. Its largest letters are meant for windows, and would be
/// tiny in a picture of a 4K film. So everything looks as it does in a window 1080 high. Smaller pictures keep letters that can be read.
fn zoom_for(height: u32) -> f32 {
    (height as f32 / 1080.0).max(1.0)
}

/// A picture of a film with its subtitles written into it, with as many pixels as before. Without any text it stays as it is.
pub fn written_on(picture: Pixels, text: &str, percent: u32, backdrop: bool) -> Result<Pixels> {
    if text.is_empty() {
        return Ok(picture);
    }
    let (width, height, zoom) = (picture.width, picture.height, zoom_for(picture.height));
    let c = Canvas::offscreen(width as f32 / zoom, height as f32 / zoom, zoom)?;
    let image = c.upload(&picture).ok_or(E_FAIL)?;
    // It is on the graphics card now, and a second one is about to come back from there.
    drop(picture);
    let whole = Rect::new(0.0, 0.0, c.size.0, c.size.1);
    c.begin(Color::BLACK);
    // Every pixel stays what it is.
    c.image_part(&image, whole, 1.0, true);
    draw(&c, whole, 0.0, text, percent, backdrop);
    c.end(false)?;
    // Everything is drawn, and what comes back needs its room twice: once on the graphics card, and once here.
    drop(image);
    let written = c.read_pixels()?;
    if (written.width, written.height) == (width, height) { Ok(written) } else { Err(E_FAIL.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dz_engine::zipnames;

    use crate::novel::tests::encode;

    fn texts(track: &Track) -> Vec<(u32, u32, &'static str)> {
        let text = |m: &Moment| track.at(m.from as f64 / 1000.0).unwrap().into_owned().leak();
        track.moments.iter().map(|m| (m.from, m.to, &*text(m))).collect()
    }

    fn only(name: &str, text: &str) -> Track {
        let mut tracks = read(name, text.as_bytes(), None);
        assert_eq!(tracks.len(), 1, "{tracks:?}");
        tracks.remove(0)
    }

    const SRT: &str = "1\n00:00:01,000 --> 00:00:02,500\n<i>안녕하세요</i>\n반갑습니다\n\n2\n00:00:03,000 --> 00:00:04,000 X1:10 Y1:20\n{\\an8}둘 &amp; 셋\n\n3\n00:00:05,5 --> 0:0:06.25\n\n42\n\n끝 <3\n\n4\n00:00:07,000 --> 00:00:08,000\n&nbsp;\n";

    #[test]
    fn plain_subtitles() {
        let track = only("a.srt", SRT);
        let expected = [(1000, 2500, "안녕하세요\n반갑습니다"), (3000, 4000, "둘 & 셋"), (5500, 6250, "42\n끝 <3")];
        assert_eq!(texts(&track), expected);
        assert!(track.is_own());
        // The same text in every encoding, with every kind of line break.
        let wide = |mark: &[u8], bytes: fn(u16) -> [u8; 2]| [mark, &SRT.encode_utf16().flat_map(bytes).collect::<Vec<_>>()].concat();
        let copies = [
            SRT.replace('\n', "\r\n").into_bytes(),
            SRT.replace('\n', "\r").into_bytes(),
            [&[0xEF, 0xBB, 0xBF], SRT.as_bytes()].concat(),
            wide(&[0xFF, 0xFE], u16::to_le_bytes),
            wide(&[0xFE, 0xFF], u16::to_be_bytes),
            wide(&[], u16::to_le_bytes),
            encode(zipnames::KOREAN, SRT),
        ];
        for (i, copy) in copies.iter().enumerate() {
            assert_eq!(read("a.srt", copy, None), std::slice::from_ref(&track), "{i}");
        }
        // Other languages have code pages of their own.
        let japanese = "1\n00:00:01,000 --> 00:00:02,000\nおはようございます。今日はいい天気ですね。\n\n2\n00:00:02,500 --> 00:00:04,000\nそれでは、始めましょう。ありがとう。\n";
        let chinese = "1\n00:00:01,000 --> 00:00:02,000\n你好，我们现在开始吧。这是一个很好的开始。\n\n2\n00:00:02,500 --> 00:00:04,000\n谢谢大家，再见。\n";
        for (text, page, language) in [(japanese, 932, "일본어"), (chinese, 936, "중국어")] {
            let tracks = read("a.srt", &encode(page, text), None);
            assert_eq!((texts(&tracks[0]), tracks[0].language), (texts(&only("a.srt", text)), Some(language)));
        }
        // What has no times, or only the wrong ones, is nothing.
        for text in ["", "그냥 글입니다.\n둘째 줄", "1\n00:00:05,000 --> 00:00:04,000\n거꾸로\n", "00:00:aa --> 00:00:02,000\nx"] {
            assert!(read("a.srt", text.as_bytes(), None).is_empty(), "{text}");
        }
        assert_eq!([time("1:02:03,450"), time("02:03.4"), time("99:59:59,999"), time("5"), time("1:2:3:4"), time("-1:00,0")], [Some(3_723_450), Some(123_400), Some(359_999_999), None, None, None]);
    }

    #[test]
    fn subtitles_from_the_web() {
        let text = "WEBVTT - 제목\n\nSTYLE\n::cue { color: red }\n\nNOTE 이것은 메모입니다\n\nfirst\n00:01.000 --> 00:02.000 line:90% align:center\n<v 철수>안녕 <c.yellow>친구</c>야\n- <00:00:01.500>둘째 줄\n\n01:00:03.000 --> 01:00:04.000\na < b\n\nNOTE 끝\n";
        let track = only("a.vtt", text);
        assert_eq!(texts(&track), [(1000, 2000, "안녕 친구야\n- 둘째 줄"), (3_603_000, 3_604_000, "a < b")]);
        // Its name says something else.
        assert_eq!(only("a.srt", text), track);
    }

    const SMI: &str = r##"<SAMI>
<HEAD><TITLE>영화</TITLE>
<STYLE TYPE="text/css">
<!--
P { margin-left:8pt; font-size:14pt; }
.KRCC { Name:한국어 자막; lang:ko-KR; SAMIType:CC; }
.ENCC { Name:English; lang:en-US; SAMIType:CC; }
#STDPrn { Name:Standard Print; }
-->
</STYLE></HEAD>
<BODY>
<SYNC Start=1000><P Class=KRCC>
첫 번째   자막<br>둘째 줄
<SYNC Start=1000><P Class=ENCC>First line
<SYNC Start="2500"><P Class="KRCC">&nbsp;
<SYNC Start=2500><P Class=ENCC>&nbsp;
<!-- <SYNC Start=2600><P Class=KRCC>빠진 자막 -->
<sync start=3000ms><p class=krcc><font color="#FFFF00">노란 글자</font> &#44032;&hellip;
<SYNC Start=4000><P Class=KRCC>이어서
<P Class=ENCC>Both
<SYNC Start=5000><P Class=KRCC>&nbsp;<P Class=ENCC>
</BODY></SAMI>"##;

    #[test]
    fn languages_in_the_same_file_are_kept_apart() {
        let check = |tracks: Vec<Track>| {
            assert_eq!(tracks.len(), 2, "{tracks:?}");
            assert_eq!((tracks[0].name.as_str(), tracks[0].language), ("한국어 자막", Some(KOREAN)));
            assert_eq!((tracks[1].name.as_str(), tracks[1].language), ("English", Some("영어")));
            assert_eq!(texts(&tracks[0]), [(1000, 2500, "첫 번째 자막\n둘째 줄"), (3000, 4000, "노란 글자 가…"), (4000, 5000, "이어서")]);
            assert_eq!(texts(&tracks[1]), [(1000, 2500, "First line"), (4000, 5000, "Both")]);
        };
        check(read("a.smi", SMI.as_bytes(), None));
        check(read("a.smi", &encode(zipnames::KOREAN, SMI), None));
        check(read("a.sami", &[&[0xFF, 0xFE], &SMI.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()[..]].concat(), None));
        // One language after the other instead of both together, and without any header. The last one stays for a while.
        let text = "<sync start=100><p class=KRCC>하나<sync start=200><p class=KRCC>둘<sync start=100><p class=EGCC>one<sync start=200><p class=EGCC>two";
        let tracks = read("a.smi", text.as_bytes(), None);
        assert_eq!((texts(&tracks[0]), tracks[0].language), (vec![(100, 200, "하나"), (200, 5200, "둘")], Some(KOREAN)));
        assert_eq!((texts(&tracks[1]), tracks[1].language), (vec![(100, 200, "one"), (200, 5200, "two")], Some("영어")));
        // Without any class. The name of the file says what it is then.
        let tracks = read("a.en.smi", b"<SAMI><BODY><SYNC Start=0>Hello<SYNC Start=900>&nbsp;", Some("영어"));
        assert_eq!((texts(&tracks[0]), tracks[0].name.as_str(), tracks[0].language), (vec![(0, 900, "Hello")], "", Some("영어")));
    }

    #[test]
    fn subtitles_with_styles() {
        let text = r"[Script Info]
Title: 제목
[V4+ Styles]
Format: Name, Fontname, Fontsize
Style: Default,Arial,20
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:09.00,Default,,0,0,0,,보이면 안 됩니다
Dialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\pos(10,20)\fad(200,0)}첫 줄, 그리고\N{\i1}둘째{\i0} 줄\h끝
Dialogue: 1,0:00:03.00,0:00:04.00,Sign,,0,0,0,,{\p1}m 0 0 l 100 0 100 100{\p0}간판
Dialogue: 0,0:00:03.50,0:00:05.00,Default,,0,0,0,,대사
Dialogue: 0,0:00:06.00,0:00:07.00,Sign,,0,0,0,,{\an5\p2}m 0 0 l 1 1
";
        let track = only("a.ass", text);
        let expected = [(1000, 2500, "첫 줄, 그리고\n둘째 줄 끝"), (3000, 3500, "간판"), (3500, 4000, "간판\n대사"), (4000, 5000, "대사")];
        assert_eq!(texts(&track), expected);
        // The older version has other names for the first column, and some put the text elsewhere.
        let old = "[Events]\nFormat: Marked, Start, End, Text\nDialogue: Marked=0,0:00:01.00,0:00:02.00,하나, 둘 {닫히지 않음\n";
        assert_eq!(texts(&only("a.ssa", old)), [(1000, 2000, "하나, 둘 {닫히지 않음")]);
    }

    #[test]
    fn finding_what_is_to_be_read() {
        let line = |from, to, text: &str| Line { from, to, text: text.into() };
        let lines = (0..5000).map(|i| line(i * 1000 + 500, i * 1000 + 1200, &i.to_string())).collect();
        let track = Track::new(String::new(), None, lines).unwrap();
        // The next one begins 300 milliseconds after the last one has ended.
        for (seconds, text, change) in [(0.0, None, 0.5), (0.5, Some("0"), 0.7), (1.19, Some("0"), 0.01), (1.2, None, 0.3), (4321.8, Some("4321"), 0.4), (-3.0, None, 3.5)] {
            assert_eq!(track.at(seconds).as_deref(), text, "{seconds}");
            assert!((track.changes_in(seconds).unwrap() - change).abs() < 0.001, "{seconds}: {:?}", track.changes_in(seconds));
        }
        assert_eq!((track.at(5000.3), track.changes_in(5000.3), track.at(f64::NAN), track.at(1e300)), (None, None, None, None));
        // Subtitles that come half a second too late are looked for half a second later.
        assert_eq!([1.0 - 0.6, 1.0 - 0.5, 1.0 + 0.5].map(|at| track.at(at).map(Cow::into_owned)), [None, Some("0".into()), Some("1".into())]);

        // Two of them at the same time are read together. A short overlap only happens by mistake, and doubles are left out.
        let texts = |lines: &[Line]| texts(&Track::new(String::new(), None, lines.to_vec()).unwrap());
        let moment = |from: u32, to: u32, text: &'static str| (from, to, text);
        assert_eq!(texts(&[line(0, 1040, "a"), line(1000, 2000, "b")]), [moment(0, 1000, "a"), moment(1000, 2000, "b")]);
        assert_eq!(
            texts(&[line(500, 900, "b"), line(0, 2000, "a"), line(500, 900, "b")]),
            [moment(0, 500, "a"), moment(500, 900, "a\nb"), moment(900, 2000, "a")]
        );
        assert_eq!(texts(&[line(0, 100, "a"), line(100, 200, "a"), line(200, 200, "x"), line(300, 400, "")]), [moment(0, 200, "a")]);
        // However many there are, only a few are shown.
        let many: Vec<Line> = (0..30_000).map(|i| line(i, 100_000, &i.to_string())).collect();
        assert_eq!(arranged(many).2.iter().map(|m| m.shown.len()).max(), Some(MOST_AT_ONCE));
    }

    #[test]
    fn nothing_is_read_before_the_film_begins() {
        let track = only("a.srt", "1\n00:00:00,000 --> 00:00:02,000\n첫 줄\n");
        // Half a second later than they come by themselves, so a tenth of a second is still before the beginning.
        let delay = 0.5;
        assert_eq!((track.at(0.1 - delay), track.at(0.49 - delay)), (None, None));
        assert!((track.changes_in(0.1 - delay).unwrap() - 0.4).abs() < 0.001);
        assert_eq!((track.at(0.5 - delay).as_deref(), track.at(2.4 - delay).as_deref(), track.at(2.5 - delay)), (Some("첫 줄"), Some("첫 줄"), None));
        assert!((track.changes_in(0.6 - delay).unwrap() - 1.9).abs() < 0.001);
    }

    #[test]
    fn subtitles_that_overlap_stay_until_their_own_end() {
        let line = |from, to, text: &str| Line { from, to, text: text.into() };
        let track = |lines: Vec<Line>| Track::new(String::new(), None, lines).unwrap();
        // The same text twice is read once, until the later one ends.
        assert_eq!(texts(&track(vec![line(1000, 3000, "가"), line(2000, 4000, "가")])), [(1000, 4000, "가")]);
        assert_eq!(texts(&track(vec![line(1000, 4000, "가"), line(2000, 3000, "가"), line(3500, 5000, "나")])), [(1000, 3500, "가"), (3500, 4000, "가\n나"), (4000, 5000, "나")]);
        // Whatever has no room at first gets it as soon as the others are gone.
        let mut many: Vec<Line> = (1..=8).map(|i| line(1000, 2000, &i.to_string())).collect();
        many.push(line(1000, 4000, "아홉째"));
        assert_eq!(texts(&track(many)), [(1000, 2000, "1\n2\n3\n4\n5\n6\n7\n8"), (2000, 4000, "아홉째")]);
    }

    #[test]
    fn a_long_text_is_only_kept_once() {
        let size = |length: usize| {
            let long = Line { from: 0, to: 40_000, text: "가".repeat(length) };
            let short = (0..200).map(|i| Line { from: i * 150 + 200, to: i * 150 + 300, text: format!("짧은 {i}") });
            let track = Track::new(String::new(), None, [long].into_iter().chain(short).collect()).unwrap();
            assert_eq!(track.moments.len(), 401);
            track.size()
        };
        let (once, twice) = (size(4096 / 3), size(8192 / 3));
        assert!(once < 40_000, "{once}");
        // It does not matter how many moments there are.
        assert!(twice - once < 4200, "{once} {twice}");
    }

    #[test]
    fn what_has_been_read_once_is_not_read_again() {
        let text = "1\r\n00:00:01,000 --> 00:00:02,000\r\n하나\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\n둘 --> 셋\r\n\r\n7\r\n\r\n3\r\n00:00:05,000 --> 00:00:06,000\r\n끝\r\n\r\n";
        let whole = read("inside.srt", text.as_bytes(), Some(KOREAN)).remove(0);
        let mut growing = Growing::default();
        let ends = text.match_indices("\r\n\r\n").map(|(at, end)| at + end.len());
        let mut counts = Vec::new();
        for end in ends {
            counts.push(growing.read(&text[..end], Some(KOREAN)).unwrap().moments.len());
        }
        assert_eq!((counts, growing.lines.len()), (vec![1, 2, 2, 3], 2));
        assert_eq!(growing.read(text, Some(KOREAN)), Some(whole.clone()));
        // All at once, and something shorter than before.
        assert_eq!(Growing::default().read(text, Some(KOREAN)), Some(whole));
        assert_eq!(growing.read("", None), None);
    }

    #[test]
    fn subtitles_are_found_by_their_names() {
        let find = |film: &str, names: &[&str]| matching(film, names).iter().map(|m| (names[m.index].to_string(), m.language)).collect::<Vec<_>>();
        let found = |name: &str, language: Option<&'static str>| (name.to_string(), language);
        let names = ["1화.mp4", "1화.en.srt", "1화.SMI", "1화.ko-KR.forced.ass", "1화.txt", "2화.srt", "1화.5.mp4", "1화.5.srt", "1화 (한글).vtt", "1화 후기.srt", "._1화.srt", "10화.mp4"];
        let expected = [
            found("1화.SMI", None),
            found("1화 (한글).vtt", Some(KOREAN)),
            found("1화.en.srt", Some("영어")),
            found("1화.ko-KR.forced.ass", Some(KOREAN)),
        ];
        assert_eq!(find("1화.mp4", &names), expected);
        assert_eq!(find("1화.5.mp4", &names), [found("1화.5.srt", None)]);
        assert_eq!(find("10화.mp4", &names), []);
        // Next to a single film, everything belongs to it.
        assert_eq!(find("Movie.2024.mkv", &["Movie.2024.mkv", "Korean.srt", "movie.2024.srt", "a.txt"]), [found("movie.2024.srt", None), found("Korean.srt", Some(KOREAN))]);
        // Songs never grab an unrelated subtitle from another track in the same folder.
        assert_eq!(find("01.mp3", &["01.mp3", "02.mp3", "02.srt"]), []);
        assert_eq!(find("01.mp3", &["01.mp3", "02.mp3", "01.ko.srt", "02.srt"]), [found("01.ko.srt", Some(KOREAN))]);

        assert_eq!([language("ko-KR"), language(".kor.sdh"), language("English (US)"), language("완전판"), language("")], [Some(KOREAN), Some(KOREAN), Some("영어"), None, None]);
        let track = |language| Track { name: String::new(), language, texts: Vec::new(), shown: Vec::new(), moments: Vec::new() };
        assert_eq!(best([track(Some("영어")), track(None), track(Some(KOREAN))].iter()), Some(2));
        assert_eq!((best([track(Some("영어")), track(None)].iter()), best([].iter())), (Some(0), None));
        assert!(is_subtitle("a.SRT") && is_subtitle("b.ko.ssa") && !is_subtitle("srt") && !is_subtitle("a.sub"));
    }

    #[test]
    fn outlined_subtitles_have_no_box_but_stay_readable_on_white() {
        let sample = "자막 테스트 Subtitle";
        let count_dark = |backdrop: bool| {
            let canvas = Canvas::offscreen(640.0, 360.0, 1.0).unwrap();
            let size = (360.0_f32 * 0.043).clamp(14.0, 64.0);
            let half_text = (canvas.text_width(sample, Font::new(size, 600)) / 2.0).ceil() as usize;
            canvas.begin(Color::WHITE);
            draw(&canvas, Rect::new(0.0, 0.0, 640.0, 360.0), 0.0, sample, 100, backdrop);
            canvas.end(false).unwrap();
            let pixels = canvas.read_pixels().unwrap();
            let dark = pixels.data.as_chunks::<4>().0.iter().filter(|p| p[0] < 200 && p[1] < 200 && p[2] < 200).count();
            // Check just outside the text glyph span (inside the backdrop's horizontal padding, outside the outline).
            let (w, h) = (pixels.width as usize, pixels.height as usize);
            let offset = half_text + 5;
            let mut pad_dark = 0usize;
            for y in (h - 46)..(h - 14) {
                for x in [w / 2 - offset, w / 2 + offset] {
                    let p = &pixels.data[(y * w + x) * 4..][..4];
                    if p[0] < 200 {
                        pad_dark += 1;
                    }
                }
            }
            (dark, pad_dark)
        };
        let (outline_dark, outline_pad) = count_dark(false);
        let (box_dark, box_pad) = count_dark(true);
        // Outline leaves crisp dark edges around the white letters without darkening the surrounding box.
        assert!(outline_dark > 300, "expected readable dark outline on white, got {outline_dark}");
        assert!(box_dark > outline_dark * 2, "box ({box_dark}) should cover much more area than outline ({outline_dark})");
        assert_eq!(outline_pad, 0, "outline mode must not paint a wide background box (pad_dark={outline_pad})");
        assert!(box_pad > 10, "backdrop mode should paint the rounded dark box (pad_dark={box_pad})");
    }

    fn gray(width: u32, height: u32) -> Pixels {
        Pixels { width, height, data: [90, 120, 60, 255].repeat(width as usize * height as usize) }
    }

    /// The first and the last row that is not as it was, and how many pixels are not.
    fn written_rows(before: &Pixels, after: &Pixels) -> (usize, usize, usize) {
        let row = before.width as usize * 4;
        let rows = || before.data.chunks(row).zip(after.data.chunks(row));
        let changed = before.data.as_chunks::<4>().0.iter().zip(after.data.as_chunks::<4>().0).filter(|(a, b)| a != b).count();
        (rows().position(|(a, b)| a != b).unwrap(), rows().rposition(|(a, b)| a != b).unwrap(), changed)
    }

    #[test]
    fn subtitles_are_written_into_a_picture() {
        // An odd size that no scale divides evenly, too.
        for (width, height) in [(640, 360), (1921, 1081), (2538, 1439)] {
            let picture = gray(width, height);
            // Without a text, not even the graphics card is asked.
            assert!(written_on(picture.clone(), "", 100, true).unwrap().data == picture.data);
            for backdrop in [false, true] {
                let written = written_on(picture.clone(), "자막 Subtitle", 100, backdrop).unwrap();
                assert_eq!((written.width, written.height), (width, height));
                let (top, bottom, changed) = written_rows(&picture, &written);
                // Only the lower part is another one, and nothing becomes transparent.
                assert!(changed > 300 && top > height as usize * 3 / 4 && bottom < height as usize, "{width}x{height}: {top} {bottom} {changed}");
                assert!(written.data.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
                assert!(written.data.as_chunks::<4>().0.contains(&[255; 4]), "white letters");
            }
        }
        crate::gfx::shutdown();
    }

    #[test]
    fn a_picture_without_room_for_its_subtitles_is_an_error() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;
        let picture = gray(640, 360);
        let write = |text: &str| written_on(picture.clone(), text, 100, true);
        let before = write("자막").unwrap();
        crate::gfx::NO_ROOM.set(true);
        assert_eq!(write("자막").err().map(|e| e.code()), Some(E_OUTOFMEMORY));
        // Nothing has to be brought back without a text.
        assert!(write("").unwrap().data == picture.data);
        crate::gfx::NO_ROOM.set(false);
        // The next one is as good as ever.
        assert!(write("자막").unwrap().data == before.data);
        crate::gfx::shutdown();
    }

    #[test]
    fn letters_are_as_large_in_a_picture_of_a_4k_film() {
        // From 1080 on, they take the same part of the picture, whatever its shape.
        let part = |width: u32, height: u32| {
            let picture = gray(width, height);
            let (top, bottom, _) = written_rows(&picture, &written_on(picture.clone(), "자막 Subtitle", 100, true).unwrap());
            (bottom + 1 - top) as f32 / height as f32
        };
        let usual = part(1920, 1080);
        for (width, height) in [(1280, 720), (2560, 1440), (3840, 2160), (2160, 3840)] {
            let part = part(width, height);
            assert!((part / usual - 1.0).abs() < 0.06, "{width}x{height}: {part} {usual}");
        }
        assert_eq!([360, 720, 1080, 2160, 4320].map(zoom_for), [1.0, 1.0, 1.0, 2.0, 4.0]);
        crate::gfx::shutdown();
    }
}
