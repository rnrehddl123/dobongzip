//! Novels in plain text files. Such a file says nothing about itself: neither which code page it is written in, nor where
//! its chapters begin, nor which of its lines belong to the same paragraph. All of that is guessed here, and always in the
//! same way, because the places where people stopped reading are counted in what comes out.

use std::collections::{BTreeMap, HashMap};

use dz_engine::zipnames;

use crate::epub::{Block, Book, Chapter, Entry, Kind, Look, Run, Spot, Text};
use crate::markup;
use crate::sorting;
use crate::styles::Align;

/// In bytes. A series of three thousand episodes has less.
pub const LARGEST: u64 = 64 << 20;

/// In UTF-16 units. Chapters are always set as a whole, so that longer ones are divided, if possible where the text
/// pauses.
const LONGEST: u32 = 60_000;
const LONG: u32 = 40_000;

/// `None` if there is nothing in it to be read.
pub fn read(data: &[u8]) -> Option<Book> {
    let (text, page) = text_of(data);
    let text = cleaned(&text);
    let lines = lines_of(&text);
    if lines.is_empty() {
        return None;
    }
    let headings = headings_of(&lines);
    let habits = Habits::of(&lines, &headings);
    let mut writer = Writer::default();
    let mut at = 0;
    while at < lines.len() {
        let line = &lines[at];
        let pauses = line.blank > habits.blank;
        if let Some(heading) = headings.get(&at) {
            // Below another one it belongs to the same chapter.
            if !headings.contains_key(&at.wrapping_sub(1)) {
                writer.turn();
            }
            writer.heading(heading);
        } else if let Some(ornament) = ornament(line.text) {
            writer.make_room(true);
            writer.add(ornament, 1.2, false);
            writer.below = 1.2;
        } else {
            let mut whole = line.text.to_string();
            while let Some(next) = lines.get(at + 1).filter(|next| {
                habits.goes_on(&lines[at], next) && !headings.contains_key(&(at + 1)) && ornament(next.text).is_none()
            }) {
                if habits.needs_space(&lines[at], next) {
                    whole.push(' ');
                }
                whole.push_str(next.text);
                at += 1;
            }
            let above = match (habits.blank, line.blank) {
                (_, 0) => 0.0,
                (0, _) => 1.2,
                (usual, blank) => if blank > usual { 1.6 } else { 0.7 },
            };
            let indent = if habits.is_indented(line) { 1.0 } else { 0.0 };
            let text = Text { letters: whole.encode_utf16().collect(), indent, ..Text::EMPTY };
            for (i, part) in text.in_parts().into_iter().enumerate() {
                writer.make_room(pauses && i == 0);
                writer.add(Kind::Text(part), if i == 0 { above } else { 0.0 }, false);
            }
        }
        at += 1;
    }
    writer.turn();
    Some(Book::of(language_of(&text, page), writer.chapters, writer.contents))
}

/// Puts the book together.
#[derive(Default)]
struct Writer {
    chapters: Vec<Chapter>,
    contents: Vec<Entry>,
    blocks: Vec<Block>,
    /// Of the present chapter.
    length: u32,
    /// The least space that the next block leaves above.
    below: f32,
}

impl Writer {
    /// What comes next begins a chapter.
    fn turn(&mut self) {
        if !self.blocks.is_empty() {
            self.chapters.push(Chapter::of(std::mem::take(&mut self.blocks)));
        }
        (self.length, self.below) = (0, 0.0);
    }

    fn make_room(&mut self, pauses: bool) {
        if self.length > if pauses { LONG } else { LONGEST } {
            self.turn();
        }
    }

    fn add(&mut self, kind: Kind, above: f32, keep: bool) {
        let above = if self.blocks.is_empty() { 0.0 } else { above.max(std::mem::take(&mut self.below)) };
        let block = Block { at: 0, kind, above, left: 0.0, right: 0.0, breaks: false, keep };
        self.length += block.length();
        self.blocks.push(block);
    }

    fn heading(&mut self, heading: &Heading) {
        if let Some(level) = heading.level {
            let spot = Spot { chapter: self.chapters.len() as u32, at: self.length };
            self.contents.push(Entry { title: heading.title.clone(), level, spot });
        }
        let letters: Vec<u16> = heading.title.encode_utf16().collect();
        let look = Look { size: 1.3, bold: true, ..Look::PLAIN };
        let runs = vec![Run { from: 0, to: letters.len() as u32, look }];
        self.add(Kind::Text(Text { letters, size: look.size, runs, ..Text::EMPTY }), 0.4, true);
        self.below = 1.6;
    }
}

// ---- letters ----

/// The text of a file, and the code page that it is written in if it is an old one.
pub fn text_of(data: &[u8]) -> (String, Option<u32>) {
    let is_marked = matches!(data, [0xEF, 0xBB, 0xBF, ..] | [0xFF, 0xFE, ..] | [0xFE, 0xFF, ..]);
    match byte_order(data).filter(|_| !is_marked) {
        Some(number) => (markup::wide(data, number), None),
        None => note_of(data),
    }
}

/// The same for a few words somewhere in another file. An empty byte says nothing about the others there: if each letter has two
/// bytes, that has to be said at the beginning.
pub fn note_of(data: &[u8]) -> (String, Option<u32>) {
    match data {
        [0xEF, 0xBB, 0xBF, rest @ ..] => return (String::from_utf8_lossy(rest).into_owned(), None),
        [0xFF, 0xFE, rest @ ..] => return (markup::wide(rest, u16::from_le_bytes), None),
        [0xFE, 0xFF, rest @ ..] => return (markup::wide(rest, u16::from_be_bytes), None),
        _ => {}
    }
    if is_utf8(data) {
        return (String::from_utf8_lossy(data).into_owned(), None);
    }
    let page = page_of(data);
    let text = zipnames::decode(page, data).unwrap_or_else(|| {
        // Only the lines that are damaged suffer from it.
        let line = |line: &[u8]| zipnames::decode(page, line).unwrap_or_else(|| zipnames::decode_damaged(page, line));
        data.split_inclusive(|b| *b == b'\n').map(line).collect()
    });
    (text, Some(page))
}

/// How to read a text of two bytes for each letter that does not say so. In that of spaces and line breaks, one of them is
/// empty, and nowhere else is there anything like it. "가" has an empty one as well, but nothing simple in the other.
fn byte_order(data: &[u8]) -> Option<fn([u8; 2]) -> u16> {
    let pairs = data[..data.len().min(16 << 10)].as_chunks::<2>().0;
    let empty = |i: usize| pairs.iter().filter(|pair| pair[i] == 0 && pair[1 - i].is_ascii()).count();
    let (first, second) = (empty(0), empty(1));
    let is = |some: usize, others: usize| some * 20 > pairs.len() && others * 10 < some;
    if is(second, first) {
        Some(u16::from_le_bytes)
    } else if is(first, second) {
        Some(u16::from_be_bytes)
    } else {
        None
    }
}

/// Also if a few letters are damaged, or the end is missing.
fn is_utf8(data: &[u8]) -> bool {
    let (mut good, mut bad, mut is_cut) = (0, 0, false);
    for chunk in data.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += !chunk.invalid().is_empty() as usize;
        is_cut = !chunk.invalid().is_empty();
    }
    bad == 0 || good >= bad * 20 || bad == 1 && is_cut && good > 0
}

fn page_of(data: &[u8]) -> u32 {
    const WESTERN: u32 = 1252;
    let lines: Vec<&[u8]> = data.split(|b| *b == b'\n').filter(|line| !line.is_ascii()).collect();
    let some: Vec<Vec<u8>> = lines.iter().step_by((lines.len() / 400).max(1)).map(|line| line.to_vec()).collect();
    match zipnames::detect(&some) {
        // In western texts, only a few letters have an accent.
        zipnames::DOS_LATIN if data.iter().filter(|b| **b >= 0x80).count() * 4 < data.len() => WESTERN,
        zipnames::DOS_LATIN | zipnames::UTF8 => zipnames::KOREAN,
        page => page,
    }
}

/// With the same line breaks everywhere, and without anything that is no letter.
fn cleaned(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = ' ';
    for c in text.chars() {
        match c {
            '\n' if last == '\r' => {}
            '\n' | '\r' | '\u{B}' | '\u{C}' | '\u{85}' | '\u{2028}' | '\u{2029}' => out.push('\n'),
            '\t' => out.push(' '),
            // The second one stands for a picture in books.
            '\u{FEFF}' | '\u{FFFC}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
        last = c;
    }
    out
}

pub fn language_of(text: &str, page: Option<u32>) -> &'static str {
    let (mut hangul, mut kana, mut hanja, mut old, mut new) = (0, 0, 0, 0, 0);
    for c in text.chars().take(200_000) {
        match c {
            '가'..='힣' => hangul += 1,
            '\u{3041}'..='\u{30FF}' => kana += 1,
            '\u{4E00}'..='\u{9FFF}' => {
                hanja += 1;
                old += "們這個來說時為會對發裡後沒過".contains(c) as usize;
                new += "们这个来说时为会对发里后没过".contains(c) as usize;
            }
            _ => {}
        }
    }
    if hangul + kana + hanja == 0 {
        "en"
    } else if hangul >= kana + hanja {
        "ko"
    } else if kana * 20 > hanja {
        "ja"
    } else if page == Some(zipnames::CHINESE_TRADITIONAL) || old > new {
        "zh-tw"
    } else {
        "zh"
    }
}

// ---- lines ----

struct Line<'a> {
    text: &'a str,
    /// Begins with white space.
    is_set_in: bool,
    ends_with_space: bool,
    /// How many empty lines are above.
    blank: u32,
    /// How wide it is in a font where Korean letters take up two cells and western ones take up one.
    cells: u32,
    letters: u32,
}

fn lines_of(text: &str) -> Vec<Line<'_>> {
    let (mut lines, mut blank) = (Vec::new(), 0);
    for line in text.split('\n') {
        let text = line.trim();
        if text.is_empty() {
            blank += 1;
            continue;
        }
        lines.push(Line {
            text,
            is_set_in: line.starts_with(char::is_whitespace),
            ends_with_space: line.ends_with(char::is_whitespace),
            blank: if lines.is_empty() { 0 } else { blank },
            cells: cells(text),
            letters: text.chars().count() as u32,
        });
        blank = 0;
    }
    lines
}

fn cells(text: &str) -> u32 {
    text.chars().map(|c| if (c as u32) < 0x1100 { 1 } else { 2 }).sum()
}

fn is_dash(c: char) -> bool {
    "-=─━—―–_ㅡ".contains(c)
}

/// A line without a word, as they stand between two scenes.
fn ornament(line: &str) -> Option<Kind> {
    let is_sign = |c: char| is_dash(c) || c == ' ' || "*~※◆◇■□●○◎★☆#+▲△▼▽♠♣♥♡♧♤✦✧❖＊☼".contains(c);
    if !line.chars().all(is_sign) {
        return None;
    }
    if line.chars().all(is_dash) && line.chars().count() >= 5 {
        return Some(Kind::Rule);
    }
    let letters = line.encode_utf16().take(80).collect();
    Some(Kind::Text(Text { letters, align: Align::Center, ..Text::EMPTY }))
}

fn ends_sentence(line: &str) -> bool {
    line.ends_with(|c| ".?!…。？！\"”’'」』)）~".contains(c))
}

/// What the lines of a file have in common.
struct Habits {
    /// How many empty lines are usually between two paragraphs.
    blank: u32,
    /// In cells, if every line ends where there was no more room for it.
    width: Option<u32>,
    /// Lines end in the middle of a word.
    by_letters: bool,
    indent: Indent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Indent {
    None,
    /// Where the file has one.
    Own,
    All,
}

impl Habits {
    fn of(lines: &[Line], headings: &BTreeMap<usize, Heading>) -> Habits {
        let texts: Vec<&Line> = (0..).zip(lines).filter(|(at, line)| !headings.contains_key(at) && ornament(line.text).is_none()).map(|(_, line)| line).collect();
        let (width, by_letters) = Habits::width(&texts).map_or((None, false), |(width, by_letters)| (Some(width), by_letters));
        let mut habits = Habits { blank: 0, width, by_letters, indent: Indent::Own };
        // Between the lines of a paragraph there is nothing.
        let mut blanks: HashMap<u32, usize> = HashMap::new();
        for pair in texts.windows(2).filter(|pair| !habits.goes_on(pair[0], pair[1])) {
            *blanks.entry(pair[1].blank).or_default() += 1;
        }
        habits.blank = blanks.into_iter().max_by_key(|(blank, count)| (*count, *blank)).map_or(0, |(blank, _)| blank);
        let set_in = texts.iter().filter(|line| line.is_set_in).count() * 10;
        habits.indent = if set_in > texts.len() * 9 {
            Indent::All
        } else if set_in >= texts.len() {
            Indent::Own
        } else if habits.blank == 0 {
            // Nothing else would show where a paragraph begins.
            Indent::All
        } else {
            Indent::None
        };
        habits
    }

    /// How wide the lines are if a program has broken them, and whether it has torn words apart.
    fn width(texts: &[&Line]) -> Option<(u32, bool)> {
        let mut widths: Vec<u32> = texts.iter().map(|line| line.cells).collect();
        widths.sort_unstable();
        // A few may be longer, such as addresses.
        let width = *widths.get(widths.len() * 98 / 100).filter(|_| widths.len() >= 20)?;
        let full: Vec<&&Line> = texts.iter().filter(|line| (width.saturating_sub(8)..=width).contains(&line.cells)).collect();
        // Otherwise lines have all lengths, and end where a sentence does.
        let open = full.iter().filter(|line| !ends_sentence(line.text)).count();
        if !(30..=160).contains(&width) || full.len() * 4 < texts.len() || open * 10 < full.len() * 6 {
            return None;
        }
        let tight = full.iter().filter(|line| line.cells + 1 >= width).count();
        Some((width, tight * 10 >= full.len() * 9))
    }

    /// Whether the next line belongs to the same paragraph.
    fn goes_on(&self, line: &Line, next: &Line) -> bool {
        let Some(width) = self.width else { return false };
        if next.blank > 0 || self.indent == Indent::Own && next.is_set_in && !line.is_set_in {
            return false;
        }
        // Whoever speaks begins a paragraph, and ends it.
        let is_quote = |c: char| "\"“”「」『』".contains(c);
        if ends_sentence(line.text) && (next.text.starts_with(is_quote) || line.text.ends_with(is_quote)) {
            return false;
        }
        // There would have been room for the next word if this were not the end.
        if !self.by_letters {
            return line.cells + 1 + cells(next.text.split(' ').next().unwrap_or_default()) > width;
        }
        // A space at the end takes up room as well, but it may have been left out.
        line.cells + line.ends_with_space as u32 + 2 > width || line.cells + 3 > width && !ends_sentence(line.text)
    }

    fn needs_space(&self, line: &Line, next: &Line) -> bool {
        let is_tight = |c: Option<char>| c.is_some_and(|c| matches!(c, '\u{3000}'..='\u{9FFF}' | '\u{FF00}'..='\u{FFEF}'));
        if is_tight(line.text.chars().last()) || is_tight(next.text.chars().next()) {
            // Neither Chinese nor Japanese have spaces between words.
            return line.ends_with_space;
        }
        !self.by_letters || line.ends_with_space || next.is_set_in
    }

    fn is_indented(&self, line: &Line) -> bool {
        match self.indent {
            Indent::None => false,
            Indent::Own => line.is_set_in,
            Indent::All => true,
        }
    }
}

// ---- headings ----

#[derive(Debug, PartialEq)]
struct Heading {
    title: String,
    /// In the contents. `None` if it is there already.
    level: Option<usize>,
}

/// What a line says if it is a heading.
#[derive(Clone, Debug, PartialEq)]
struct Sign {
    rank: u8,
    /// What is counted: '화' in "제12화". In several languages it is the same.
    unit: char,
    number: u32,
    /// What stands in front of the number, such as the title of the novel.
    before: String,
    /// Hardly anything else looks like this.
    is_certain: bool,
}

// From large to small.
const VOLUME: u8 = 0;
const PART: u8 = 1;
const ACT: u8 = 2;
const CHAPTER: u8 = 3;
const EPISODE: u8 = 4;
const SCENE: u8 = 5;
/// Only a number.
const PLAIN: u8 = 6;
/// Without a number, such as a prologue.
const WORD: u8 = 7;

/// The headings among the lines, by their numbers.
fn headings_of(lines: &[Line]) -> BTreeMap<usize, Heading> {
    let mut signs: Vec<(usize, Sign)> = (0..).zip(lines).filter_map(|(at, line)| Some((at, sign_of(line)?))).collect();
    drop_lists(&mut signs, lines);

    // The title of the novel stands in front of all of its numbers. Anything else would only do so once.
    let mut titles: HashMap<(u8, String), usize> = HashMap::new();
    for (_, sign) in &signs {
        *titles.entry((sign.rank, sign.before.clone())).or_default() += 1;
    }
    signs.retain(|(_, sign)| sign.before.is_empty() || titles[&(sign.rank, sign.before.clone())] >= 3);

    let mut groups: BTreeMap<(u8, char), Vec<&(usize, Sign)>> = BTreeMap::new();
    for sign in signs.iter().filter(|(_, sign)| sign.rank < WORD) {
        groups.entry((sign.1.rank, sign.1.unit)).or_default().push(sign);
    }
    let mut found: Vec<&(usize, Sign)> = Vec::new();
    let mut plain: Vec<&(usize, Sign)> = Vec::new();
    for rank in VOLUME..=PLAIN {
        // Innings are counted as well as episodes, but there are not as many of them, and not with such certainty.
        let of_rank = groups.iter().filter(|((r, _), _)| *r == rank).map(|(_, group)| {
            let numbers: Vec<u32> = group.iter().map(|(_, sign)| sign.number).collect();
            sequence(&numbers).into_iter().map(|i| group[i]).collect::<Vec<_>>()
        });
        let certain = |group: &[&(usize, Sign)]| group.iter().filter(|(_, sign)| sign.is_certain).count();
        let Some(best) = of_rank.max_by_key(|group| (certain(group), group.len())) else { continue };
        if rank == PLAIN {
            plain = best;
        } else if certain(&best) > 0 || best.len() >= 3 {
            found.extend(best);
        }
    }
    if found.len() < 3 && plain.len() >= 3 && are_far_apart(&plain, lines) {
        found.extend(plain);
    }
    sorting::sort_by_key(&mut found, |(at, _)| *at);

    // The larger ones contain the smaller ones, whichever there are.
    let mut ranks: Vec<u8> = found.iter().map(|(_, sign)| sign.rank).collect();
    sorting::sort_by_key(&mut ranks, |rank| *rank);
    ranks.dedup();
    let level = |sign: &Sign| ranks.binary_search(&sign.rank).unwrap_or(0);
    let mut all: Vec<(usize, &Sign, usize)> = found.iter().map(|(at, sign)| (*at, sign, level(sign))).collect();
    let mut repeated: HashMap<&str, usize> = HashMap::new();
    for (at, _) in signs.iter().filter(|(_, sign)| sign.rank == WORD) {
        *repeated.entry(lines[*at].text).or_default() += 1;
    }
    for (at, sign) in signs.iter().filter(|(at, sign)| sign.rank == WORD && repeated[lines[*at].text] <= 3) {
        // It stands beside the smaller one of its neighbours.
        let next = found.partition_point(|(other, _)| other < at);
        let beside = [next.checked_sub(1), Some(next)].into_iter().flatten().filter_map(|i| found.get(i));
        all.push((*at, sign, beside.map(|(_, sign)| level(sign)).max().unwrap_or(0)));
    }
    sorting::sort_by_key(&mut all, |(at, ..)| *at);

    let mut headings: BTreeMap<usize, Heading> = BTreeMap::new();
    let mut last: Option<(usize, &Sign)> = None;
    for (at, sign, level) in all {
        let title = title_of(lines[at].text);
        // Some have the number first, and then the same with a name.
        let above = last.filter(|(above, other)| above + 1 == at && sign.rank < WORD && (other.rank, other.number) == (sign.rank, sign.number));
        let above = above.and_then(|(above, _)| headings.get_mut(&above));
        let level = match above {
            Some(above) if title.chars().count() > above.title.chars().count() => above.level.take(),
            Some(_) => None,
            None => Some(level),
        };
        headings.insert(at, Heading { title, level });
        last = Some((at, sign));
    }
    headings
}

/// Without the signs around it.
fn title_of(line: &str) -> String {
    let title = line.trim_matches(|c: char| c == ' ' || is_dash(c) || "*~※◆◇■□●○◎★☆#+▶▷|♠♣♥♡".contains(c));
    let inner = |pair: &str| {
        let (first, last) = (pair.chars().next()?, pair.chars().next_back()?);
        title.strip_prefix(first)?.strip_suffix(last).filter(|inner| !inner.contains([first, last]))
    };
    let title = ["[]", "<>", "【】", "〈〉", "《》", "〔〕", "［］", "()", "（）"].iter().find_map(|pair| inner(pair)).unwrap_or(title).trim();
    if title.is_empty() { line.to_string() } else { title.to_string() }
}

/// Takes the lines away that only list what follows later: one after the other, without any text between them.
fn drop_lists(signs: &mut Vec<(usize, Sign)>, lines: &[Line]) {
    let mut kept = Vec::new();
    for run in signs.chunk_by(|a, b| a.0 + 1 == b.0) {
        let is_same = |a: &(usize, Sign), b: &(usize, Sign)| a.1.rank == b.1.rank && if a.1.rank == WORD { lines[a.0].text == lines[b.0].text } else { a.1.number == b.1.number };
        if run.len() < 3 || !has_sisters(run.iter().map(|(_, sign)| (sign.rank, sign.number))) {
            kept.extend_from_slice(run);
            continue;
        }
        // Right after the list, the first of them may begin.
        if let Some(begin) = (1..run.len()).rev().find(|i| is_same(&run[*i], &run[0])) {
            kept.extend_from_slice(&run[begin..]);
        }
    }
    *signs = kept;
}

/// Whether two of these ranks and numbers are of the same rank, but have different numbers. A whole book can be such a run,
/// so nothing is compared with everything before it.
fn has_sisters(signs: impl Iterator<Item = (u8, u32)>) -> bool {
    let mut first = [None; WORD as usize];
    signs.filter(|(rank, _)| *rank < WORD).any(|(rank, number)| *first[rank as usize].get_or_insert(number) != number)
}

/// Lists in the middle of the text have their numbers close to each other, and so do the pages of a printed book.
fn are_far_apart(signs: &[&(usize, Sign)], lines: &[Line]) -> bool {
    let is_bare = |line: &Line| !line.text.chars().any(|c| c.is_alphabetic() && !matches!(c, 'I' | 'V' | 'X' | 'L' | 'C'));
    let bare = signs.iter().filter(|(at, _)| is_bare(&lines[*at])).count();
    let least = if bare * 2 > signs.len() { 2000 } else { 800 };
    let mut gaps: Vec<u32> = signs.windows(2).map(|pair| lines[pair[0].0..pair[1].0].iter().map(|line| line.letters).sum()).collect();
    gaps.sort_unstable();
    gaps.get(gaps.len() / 2).is_some_and(|gap| *gap >= least)
}

/// Which of these numbers count something: the longest way through them that goes on by one, begins anew, or at least does
/// not leave much out.
fn sequence(numbers: &[u32]) -> Vec<usize> {
    // The value of the best way to each of them, and where it comes from.
    let mut ways: Vec<(f32, Option<usize>)> = Vec::with_capacity(numbers.len());
    let mut last_with: HashMap<u32, usize> = HashMap::new();
    let mut best: Option<usize> = None;
    for (i, number) in numbers.iter().enumerate() {
        let is_first = *number <= 1;
        let mut way = (if is_first { 1.0 } else { 0.5 }, None);
        let mut offer = |from: Option<usize>, gain: f32| {
            if let Some(value) = from.map(|from| ways[from].0 + gain).filter(|value| *value > way.0) {
                way = (value, from);
            }
        };
        for step in 0..=number.saturating_sub(1).min(10) {
            offer(last_with.get(&(number - step)).copied(), [0.3, 1.0].get(step as usize).copied().unwrap_or(0.6));
        }
        offer(best, if is_first { 0.9 } else { -1.5 });
        ways.push(way);
        let is_better = |other: Option<usize>| other.is_none_or(|other| ways[i].0 >= ways[other].0);
        if is_better(last_with.get(number).copied()) {
            last_with.insert(*number, i);
        }
        if is_better(best) {
            best = Some(i);
        }
    }
    let mut chosen: Vec<usize> = std::iter::successors(best, |i| ways[*i].1).collect();
    chosen.reverse();
    chosen
}

fn sign_of(line: &Line) -> Option<Sign> {
    const LONGEST: u32 = 60;
    // Whoever speaks may well mention a chapter.
    if line.letters > LONGEST || line.text.starts_with(|c| "\"“”'‘’「『".contains(c)) {
        return None;
    }
    let is_around = |c: char| c == ' ' || is_dash(c) || "[]<>【】〈〉《》〔〕()（）［］*~#※◆◇■□●○◎★☆▶▷+|♠♣♥♡".contains(c);
    let inner: Vec<char> = line.text.trim_matches(is_around).chars().collect();
    let is_sentence = |sign: &Sign| {
        let is_stop = line.text.ends_with([',', '，', '、', '。']) || line.text.ends_with('.') && !line.text.ends_with("..");
        is_stop && !sign.is_certain
    };
    word(&inner).or_else(|| numbered(&inner)).or_else(|| plain(&inner)).filter(|sign| !is_sentence(sign))
}

/// Whether a heading may go on like this behind its number, and if so, whether hardly anything else would.
fn what_follows(rest: &[char]) -> Option<bool> {
    let is_mark = |c: &char| is_dash(*c) || ".:;)]>】〉》」』([<【〈《「『（［：．|".contains(*c);
    match rest {
        [] => Some(true),
        [c, ..] if is_mark(c) => Some(true),
        [c, next, ..] if c.is_whitespace() => Some(is_mark(next)),
        _ => None,
    }
}

fn word(line: &[char]) -> Option<Sign> {
    const WORDS: &[&str] = &[
        "프롤로그", "에필로그", "프롤", "서장", "종장", "서문", "서막", "종막", "서시", "머리말", "맺음말", "들어가며", "들어가는 말", "작가의 말", "작가의말", "작가 후기", "작가후기",
        "후기", "후일담", "외전", "번외편", "번외", "특별편", "특별외전", "막간", "인터루드", "プロローグ", "エピローグ", "あとがき", "はじめに", "おわりに", "序章", "終章",
        "终章", "序幕", "終幕", "幕間", "閑話", "番外編", "番外篇", "番外", "楔子", "尾声", "後記", "后记", "prologue", "epilogue", "interlude", "foreword", "preface", "afterword",
    ];
    const LONGEST: usize = 40;
    if line.len() > LONGEST {
        return None;
    }
    let sign = |is_certain| Some(Sign { rank: WORD, unit: ' ', number: 0, before: String::new(), is_certain });
    if matches!(line, ['서'] | ['序'] | ['跋']) {
        return sign(true);
    }
    let length = WORDS.iter().filter(|word| starts_with(line, word)).map(|word| word.chars().count()).max()?;
    let rest = &line[length..];
    let is_counted = |c: &char| c.is_ascii_digit();
    let is_certain = rest.first().is_some_and(is_counted) || what_follows(rest)? || rest.get(1).is_some_and(is_counted);
    // "후기 잘 봤습니다"
    let is_said = matches!(line.last(), Some('다' | '요' | '?' | '!' | '~'));
    (is_certain || !is_said).then(|| sign(is_certain)).flatten()
}

fn starts_with(line: &[char], word: &str) -> bool {
    let mut letters = line.iter().flat_map(|c| c.to_lowercase());
    word.chars().all(|c| letters.next() == Some(c))
}

/// "제12화", "第三章", "Chapter 4", or the same behind the title of the novel.
fn numbered(line: &[char]) -> Option<Sign> {
    for at in 0..line.len() {
        let last = at.checked_sub(1).map(|at| line[at]);
        let is_digit = line[at].is_ascii_digit() || matches!(line[at], '０'..='９');
        // The number is not the end of another one, and a word is not the end of another word.
        let begins = last.is_none_or(|last| if is_digit { !last.is_ascii_digit() && !matches!(last, '.' | ',' | '~' | '제' | '第') } else { !last.is_alphanumeric() });
        if !begins {
            continue;
        }
        if let Some((rank, unit, number, is_certain)) = counted(&line[at..]).or_else(|| named(&line[at..])) {
            let is_around = |c: char| !c.is_alphanumeric();
            let before: String = line[..at].iter().collect();
            let before = before.trim_matches(is_around);
            // At least something in front of it could be a title.
            return Some(Sign { rank, unit, number, before: before.to_string(), is_certain });
        }
    }
    None
}

type Counted = (u8, char, u32, bool);

/// "제12화"
fn counted(line: &[char]) -> Option<Counted> {
    let skip = |at: usize| at + line[at..].iter().take(1).filter(|c| **c == ' ').count();
    let mark = line.first().copied().filter(|c| matches!(c, '제' | '第'));
    let at = if mark.is_some() { skip(1) } else { 0 };
    let (number, length) = arabic(&line[at..]).or_else(|| chinese(&line[at..], mark == Some('제')))?;
    let at = skip(at + length);
    let (rank, unit) = match line.get(at)? {
        '권' | '巻' | '卷' | '冊' | '册' | '集' => (VOLUME, '권'),
        '부' | '部' => (PART, '부'),
        '편' | '編' | '篇' | '编' => (ACT, '편'),
        '막' | '幕' => (ACT, '막'),
        '장' | '章' => (CHAPTER, '장'),
        '화' | '話' | '话' => (EPISODE, '화'),
        '회' | '回' => (EPISODE, '회'),
        '절' | '節' | '节' => (SCENE, '절'),
        _ => return None,
    };
    let rest = &line[at + 1..];
    match what_follows(rest) {
        Some(is_certain) => Some((rank, unit, number, is_certain || mark.is_some())),
        // Neither Chinese nor Japanese need a space there.
        None if mark == Some('第') && !rest[0].is_ascii_alphanumeric() => Some((rank, unit, number, false)),
        None => None,
    }
}

/// "Chapter 12"
fn named(line: &[char]) -> Option<Counted> {
    const NAMES: &[(&str, u8, char)] = &[
        ("volume", VOLUME, '권'), ("vol", VOLUME, '권'), ("book", VOLUME, '권'), ("season", VOLUME, '즌'), ("시즌", VOLUME, '즌'), ("part", PART, '부'),
        ("파트", PART, '부'), ("act", ACT, '막'), ("chapter", CHAPTER, '장'), ("챕터", CHAPTER, '장'), ("episode", EPISODE, '화'), ("에피소드", EPISODE, '화'),
        ("ep", EPISODE, '화'), ("scene", SCENE, '절'),
    ];
    let (name, rank, unit) = NAMES.iter().find(|(name, ..)| starts_with(line, name))?;
    let rest = &line[name.chars().count()..];
    let rest = &rest[rest.iter().take_while(|c| matches!(c, '.' | ' ' | '#')).count()..];
    let (number, length) = arabic(rest).or_else(|| roman(rest)).or_else(|| english(rest))?;
    Some((*rank, *unit, number, what_follows(&rest[length..])?))
}

/// "12", "012. 제목", "IV", "三"
fn plain(line: &[char]) -> Option<Sign> {
    let (number, length) = arabic(line).or_else(|| roman(line)).or_else(|| chinese(line, false))?;
    let is_padded = line[0] == '0' && length >= 2;
    let is_one = match &line[length..] {
        [] => true,
        ['.' | ')', next, ..] => !next.is_ascii_digit(),
        ['.' | ')'] => true,
        [' ', ..] => is_padded,
        _ => false,
    };
    is_one.then(|| Sign { rank: PLAIN, unit: ' ', number, before: String::new(), is_certain: true })
}

// ---- numbers, with how many letters they have ----

fn arabic(line: &[char]) -> Option<(u32, usize)> {
    let digit = |c: &char| match c {
        '0'..='9' => Some(*c as u32 - '0' as u32),
        '０'..='９' => Some(*c as u32 - '０' as u32),
        _ => None,
    };
    let digits: Vec<u32> = line.iter().map_while(digit).collect();
    if !(1..=4).contains(&digits.len()) {
        return None;
    }
    let number = digits.iter().fold(0, |all, digit| all * 10 + digit);
    // There are episodes between two others.
    let half = match &line[digits.len()..] {
        ['.', next, unit, ..] if next.is_ascii_digit() && !unit.is_ascii_digit() && *unit != '.' => 2,
        _ => 0,
    };
    Some((number, digits.len() + half))
}

/// "二十三", and with Korean letters "이십삼".
fn chinese(line: &[char], in_korean: bool) -> Option<(u32, usize)> {
    let digit = |c: char| {
        let korean = if in_korean { "영일이삼사오육칠팔구" } else { "" };
        ["〇一二三四五六七八九", "零壹貳參肆伍陸柒捌玖", korean].iter().find_map(|digits| digits.chars().position(|d| d == c)).map(|d| d as u32)
    };
    let tens = |c: char| match c {
        '十' | '拾' => Some(10),
        '百' => Some(100),
        '千' => Some(1000),
        '십' if in_korean => Some(10),
        '백' if in_korean => Some(100),
        _ => None,
    };
    let (mut all, mut last, mut length) = (0, None, 0);
    for c in line.iter().take(8) {
        if let Some(digit) = digit(*c) {
            // "一二" is twelve as well.
            last = Some(last.unwrap_or(0) * 10 + digit);
        } else if let Some(tens) = tens(*c) {
            all += last.take().unwrap_or(1).min(9) * tens;
        } else {
            break;
        }
        length += 1;
    }
    (length > 0).then(|| (all + last.unwrap_or(0).min(9999), length))
}

fn roman(line: &[char]) -> Option<(u32, usize)> {
    let value = |c: &char| Some(match c {
        'I' => 1,
        'V' => 5,
        'X' => 10,
        'L' => 50,
        'C' => 100,
        _ => return None,
    });
    let values: Vec<u32> = line.iter().map_while(value).collect();
    if !(1..=8).contains(&values.len()) || line.get(values.len()).is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    // A smaller one in front of a larger one is taken away from it.
    let (all, _) = values.iter().rev().fold((0u32, 0), |(all, last), v| if *v < last { (all.saturating_sub(*v), last) } else { (all + v, *v) });
    Some((all, values.len()))
}

fn english(line: &[char]) -> Option<(u32, usize)> {
    const NUMBERS: [&str; 20] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen",
        "seventeen", "eighteen", "nineteen", "twenty",
    ];
    let word: String = line.iter().take_while(|c| c.is_alphabetic()).flat_map(|c| c.to_lowercase()).collect();
    NUMBERS.iter().position(|number| *number == word).map(|i| (i as u32 + 1, word.chars().count()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use windows::Win32::Globalization::WideCharToMultiByte;

    pub fn encode(page: u32, text: &str) -> Vec<u8> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let mut out = vec![0; WideCharToMultiByte(page, 0, &wide, None, None, None) as usize];
            WideCharToMultiByte(page, 0, &wide, Some(&mut out), None, None);
            out
        }
    }

    /// The same as comparing every one of them with all others, only sooner.
    #[test]
    fn sisters_are_found_in_one_go() {
        let compared = |run: &[(u8, u32)]| run.iter().enumerate().any(|(i, a)| run[..i].iter().any(|b| b.0 < WORD && b.0 == a.0 && b.1 != a.1));
        let mut seed = 7u32;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % below
        };
        let mut found = [0; 2];
        for _ in 0..3000 {
            let run: Vec<(u8, u32)> = (0..next(7)).map(|_| (next(WORD as u32 + 1) as u8, next(3))).collect();
            assert_eq!(has_sisters(run.iter().copied()), compared(&run), "{run:?}");
            found[compared(&run) as usize] += 1;
        }
        assert!(found.iter().all(|n| *n > 200), "{found:?}");
        // A book that lists nothing but the same chapter.
        assert!(!has_sisters((0..2_000_000).map(|_| (1, 5))));
    }

    /// The table of contents, with a dot for every level.
    fn contents(text: &str) -> Vec<String> {
        let book = read(text.as_bytes()).unwrap();
        book.contents.iter().map(|e| format!("{}{}", ".".repeat(e.level), e.title)).collect()
    }

    /// The paragraphs, with "^" in front of those that are set in, "_" for each space above and "=" around headings.
    fn paragraphs(text: &str) -> Vec<String> {
        let book = read(text.as_bytes()).unwrap();
        let blocks = book.chapters.iter().flat_map(|c| &c.blocks);
        let shown = blocks.map(|block| {
            let Kind::Text(text) = &block.kind else { return "―".to_string() };
            let letters = String::from_utf16_lossy(&text.letters);
            let gap = if block.above > 1.0 { "__" } else if block.above > 0.0 { "_" } else { "" };
            match (block.keep, text.align == Align::Center, text.indent > 0.0) {
                (true, ..) => format!("={letters}="),
                (_, true, _) => format!("[{letters}]"),
                (.., true) => format!("{gap}^{letters}"),
                _ => format!("{gap}{letters}"),
            }
        });
        shown.collect()
    }

    const PROSE: &str = "산에 오르는 길은 생각보다 멀었다. 해가 지기 전에는 돌아와야 했다.\n";

    /// Each of these lines with some text below it.
    pub fn novel(headings: &[&str], lines: usize) -> String {
        headings.iter().map(|heading| format!("{heading}\n\n{}\n", PROSE.repeat(lines))).collect()
    }

    #[test]
    fn letters_are_recognized() {
        let korean = "제1화 시작\n\n산에 오르는 길은 생각보다 멀었다.\n\"뷁!\" 하고 그가 말했다.\n";
        let wide: Vec<u16> = korean.encode_utf16().collect();
        let (little, big): (Vec<u8>, Vec<u8>) = (wide.iter().flat_map(|u| u.to_le_bytes()).collect(), wide.iter().flat_map(|u| u.to_be_bytes()).collect());
        let marked = |mark: &[u8], data: &[u8]| [mark, data].concat();
        for (i, data) in [
            korean.as_bytes().to_vec(),
            marked(&[0xEF, 0xBB, 0xBF], korean.as_bytes()),
            encode(949, korean),
            marked(&[0xFF, 0xFE], &little),
            marked(&[0xFE, 0xFF], &big),
            little,
            big,
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(text_of(data).0, korean, "{i}");
        }
        // Some Korean letters have an empty byte as well, and one line may be full of them.
        let line = "그가 저 대관령 너머로 가 버렸다.";
        for order in [u16::to_le_bytes, u16::to_be_bytes] {
            assert_eq!(text_of(&line.encode_utf16().flat_map(order).collect::<Vec<u8>>()).0, line);
        }
        for (page, text, language) in [
            (932, "第一章　始まり\n\n山に登る道は思ったより遠かった。\n「行こう」と彼は言った。\n", "ja"),
            (936, "第一章 开始\n\n上山的路比想象中还要远。他们说这个时候没有人来。\n", "zh"),
            (950, "第一章 開始\n\n上山的路比想像中還要遠。他們說這個時候沒有人來。\n", "zh-tw"),
            (1252, "Chapter One\n\nThe café was closed, and Zoë went on — alone. It was déjà vu.\n", "en"),
        ] {
            assert_eq!(text_of(&encode(page, text)).0, text);
            let book = read(&encode(page, text)).unwrap();
            assert_eq!((book.language.as_str(), book.contents.len()), (language, 1), "{text}");
        }
    }

    #[test]
    fn damaged_files_can_still_be_read() {
        let lines = "산에 오르는 길은 생각보다 멀었다.\n".repeat(30);
        // Cut off in the middle of a letter.
        let data = lines.trim_end().trim_end_matches('.').as_bytes();
        assert!(text_of(&data[..data.len() - 1]).0.starts_with(&lines[..lines.len() / 2]));
        let mut old = encode(949, &lines);
        let count = old.len();
        old[count / 2] = 0xFF;
        old.truncate(count - 4);
        let text = text_of(&old).0;
        assert!(text.lines().filter(|line| *line == "산에 오르는 길은 생각보다 멀었다.").count() >= 28, "{text}");
        assert!(read(b"").is_none() && read(b" \r\n\t\r\n").is_none() && read(&[0xEF, 0xBB, 0xBF]).is_none());
        // Whatever it is, it does no harm.
        for odd in [&[0u8; 3000][..], &[0xFF; 3001], &(0..=255).collect::<Vec<u8>>().repeat(40), b"\x1A", b"1", "제".as_bytes(), "第".as_bytes(), b"Ep."] {
            read(odd);
        }
    }

    #[test]
    fn headings_have_many_forms() {
        for (line, expected) in [
            ("제1화", Some((EPISODE, 1))),
            ("제 12 화 - 산으로", Some((EPISODE, 12))),
            ("[ 3화 ]", Some((EPISODE, 3))),
            ("<제4장. 강>", Some((CHAPTER, 4))),
            ("=== 5권 ===", Some((VOLUME, 5))),
            ("제이십삼장 산으로 가다", Some((CHAPTER, 23))),
            ("第二十三章 山", Some((CHAPTER, 23))),
            ("第１話　始まり", Some((EPISODE, 1))),
            ("第三章新的开始", Some((CHAPTER, 3))),
            ("12.5화 막간", Some((EPISODE, 12))),
            ("Chapter 7: The Hill", Some((CHAPTER, 7))),
            ("CHAPTER XIV", Some((CHAPTER, 14))),
            ("Part Two", Some((PART, 2))),
            ("EP.8 산", Some((EPISODE, 8))),
            ("도봉산의 봄 41화", Some((EPISODE, 41))),
            ("프롤로그", Some((WORD, 0))),
            ("외전 3. 겨울", Some((WORD, 0))),
            ("Epilogue", Some((WORD, 0))),
            ("001", Some((PLAIN, 1))),
            ("#12", Some((PLAIN, 12))),
            ("3. 강가에서", Some((PLAIN, 3))),
            ("IV", Some((PLAIN, 4))),
            ("1화부터 다시 읽었다", None),
            ("\"3화 봤어?\"", None),
            ("사과를 3개 샀다", None),
            ("2장 남았다.", None),
            ("1화~10화", None),
            ("후기 잘 봤습니다", None),
            ("3.14", None),
            ("I went home", None),
            ("Partly 3", None),
        ] {
            let all = lines_of(line);
            let sign = sign_of(&all[0]);
            assert_eq!(sign.as_ref().map(|s| (s.rank, s.number)), expected, "{line}: {sign:?}");
        }
        assert_eq!([sign_of(&lines_of("도봉산의 봄 41화")[0]).unwrap().before.as_str(), title_of("== [제1화 (상)] ==").as_str()], ["도봉산의 봄", "제1화 (상)"]);
        assert_eq!([title_of("<1화> 산 <상>"), title_of("★ 1화 ★"), title_of("---")], ["<1화> 산 <상>", "1화", "---"]);
    }

    #[test]
    fn chapters_are_found() {
        assert_eq!(contents(&novel(&["프롤로그", "1화 산", "2화 강", "3화 바다", "에필로그"], 5)), ["프롤로그", "1화 산", "2화 강", "3화 바다", "에필로그"]);
        // Larger ones contain smaller ones.
        let nested = ["1권\n제1장 산", "제2장 강", "외전", "2권\n제1장 들", "제2장 바다", "작가 후기"];
        assert_eq!(contents(&novel(&nested, 5)), ["1권", ".제1장 산", ".제2장 강", ".외전", "2권", ".제1장 들", ".제2장 바다", ".작가 후기"]);
        // The title may stand in front of every number.
        assert_eq!(contents(&novel(&["봄 산 1화", "봄 산 2화", "봄 산 3화"], 5)).len(), 3);
        // What only mentions a chapter is none.
        assert_eq!(contents(&novel(&["1화 산", "2화 강", "그것은 7화", "7화 남았다", "3화 들", "4화 바다"], 5)), ["1화 산", "2화 강", "3화 들", "4화 바다"]);
        assert_eq!(contents(&novel(&["2부 리그", "그날은 추웠다"], 5)), [""; 0]);
        // Innings of a game are no episodes.
        assert_eq!(contents(&novel(&["1화.", "1회 초", "1회 말", "2회 초", "2화.", "3회 초", "3회 말", "3화."], 5)), ["1화.", "2화.", "3화."]);
    }

    #[test]
    fn lists_are_no_chapters() {
        let list = "목차\n1화 산\n2화 강\n3화 들\n";
        assert_eq!(contents(&format!("{list}\n{}", novel(&["1화 산", "2화 강", "3화 들"], 5))), ["1화 산", "2화 강", "3화 들"]);
        // Several things in a row, or the pages of a printed book.
        assert_eq!(contents(&format!("{}1. 사과\n2. 배\n3. 감\n{}", PROSE.repeat(9), PROSE.repeat(9))), [""; 0]);
        let pages: Vec<String> = (1..40).map(|i| format!("- {i} -")).collect();
        let pages: Vec<&str> = pages.iter().map(|p| p.as_str()).collect();
        assert_eq!(contents(&novel(&pages, 15)), [""; 0]);
        // Chapters are longer.
        assert_eq!(contents(&novel(&["1", "2", "3", "4"], 80)), ["1", "2", "3", "4"]);
        // A number, and below it the same with a name.
        assert_eq!(contents(&novel(&["1화\n1화. 산", "2화\n2화. 강"], 5)), ["1화. 산", "2화. 강"]);
        // What stands below every episode is nothing to go to.
        assert_eq!(contents(&novel(&["1화", "후기", "2화", "후기", "3화", "후기", "4화", "후기"], 5)), ["1화", "2화", "3화", "4화"]);
    }

    #[test]
    fn numbers_that_count_something() {
        assert_eq!(sequence(&[1, 2, 7, 3, 4]), [0, 1, 3, 4]);
        assert_eq!(sequence(&[1, 2, 3, 1, 2]), [0, 1, 2, 3, 4]);
        assert_eq!(sequence(&[1, 2, 5, 6]), [0, 1, 2, 3]);
        // Many are missing.
        assert_eq!(sequence(&[1, 2, 3, 151, 152, 153, 154]).len(), 7);
        assert_eq!(sequence(&[1, 2, 3, 500, 4, 5]), [0, 1, 2, 4, 5]);
        assert_eq!(sequence(&[]), [0; 0]);
    }

    #[test]
    fn paragraphs_look_like_those_of_a_book() {
        assert_eq!(paragraphs("1화\n\n산에 갔다.\n강에 갔다.\n\n들에 갔다.\n* * *\n바다에 갔다.\n----------\n끝."), [
            "=1화=", "__^산에 갔다.", "^강에 갔다.", "__^들에 갔다.", "[* * *]", "__^바다에 갔다.", "―", "__^끝."
        ]);
        // Empty lines between all of them only mean something when there are more than usual.
        assert_eq!(paragraphs("산에 갔다.\n\n강에 갔다.\n\n들에 갔다.\n\n\n\n바다에 갔다."), ["산에 갔다.", "_강에 갔다.", "_들에 갔다.", "__바다에 갔다."]);
        assert_eq!(paragraphs("　山に行った。\r\n「川だ」\r\n　海に行った。"), ["^山に行った。", "「川だ」", "^海に行った。"]);
        // Dots are something to say.
        assert_eq!(paragraphs("산.\n……\n강."), ["^산.", "^……", "^강."]);
    }

    /// Breaks a text into lines of this many cells.
    fn wrap(text: &str, width: u32, by_letters: bool) -> String {
        let (mut out, mut used) = (String::new(), 0);
        let parts: Vec<String> = if by_letters { text.chars().map(String::from).collect() } else { text.split_inclusive(' ').map(String::from).collect() };
        for part in parts {
            if used + cells(part.trim_end()) > width {
                if !by_letters {
                    out.truncate(out.trim_end().len());
                }
                out.push('\n');
                used = 0;
            }
            out.push_str(&part);
            used += cells(&part);
        }
        out
    }

    #[test]
    fn broken_lines_are_put_together() {
        let words = "산에 오르는 길은 생각보다 멀었고 해가 지기 전에는 반드시 돌아와야 했지만 아무도 그 말을 꺼내지 않았다";
        let whole: Vec<String> = (0..12).map(|i| format!("{}{words}, 그것이 {i}번째 이야기였다.", "그러나 ".repeat(i % 5))).collect();
        for by_letters in [false, true] {
            // Paragraphs are told apart by empty lines, or only by where their last lines end.
            for between in ["\n\n", "\n"] {
                let text = whole.iter().map(|p| wrap(p, 60, by_letters)).collect::<Vec<_>>().join(between);
                let read: Vec<String> = paragraphs(&text).iter().map(|p| p.trim_start_matches(['^', '_']).to_string()).collect();
                assert_eq!(read, whole, "{by_letters} {between:?}");
            }
        }
        // Lines that end where their sentences end are left alone.
        let lines: Vec<String> = (0..30).map(|i| format!("{}갔다.", "산에 ".repeat(i % 9 + 1))).collect();
        assert_eq!(paragraphs(&lines.join("\n")).len(), 30);
    }

    #[test]
    fn long_chapters_are_divided() {
        let book = read(PROSE.repeat(5000).as_bytes()).unwrap();
        assert!(book.contents.is_empty() && book.chapters.len() >= 3);
        assert!(book.chapters.iter().all(|c| c.length < LONGEST + 100));
        assert_eq!(book.chapters.iter().map(|c| c.blocks.len()).sum::<usize>(), 5000);
        // Rather between two scenes.
        let scene = format!("{}* * *\n", PROSE.repeat(300));
        let book = read(scene.repeat(12).as_bytes()).unwrap();
        assert!(book.chapters[1..].iter().all(|c| matches!(&c.blocks[0].kind, Kind::Text(text) if text.align == Align::Center)));
        // Without a single line break.
        let book = read(PROSE.trim_end().repeat(20_000).as_bytes()).unwrap();
        assert!(book.chapters.len() > 10 && book.chapters.iter().all(|c| c.length <= LONGEST + 6000));
        // Places are found again.
        let spot = Spot { chapter: 3, at: 700 };
        assert_eq!(book.spot_at(book.fraction(spot)).chapter, 3);
    }
}
