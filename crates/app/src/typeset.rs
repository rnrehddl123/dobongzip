//! Setting the paragraphs of a book in lines.

use std::ffi::c_void;
use std::ops::Range;
use std::sync::OnceLock;

use windows::core::{implement, w, IUnknown, Interface, Ref, Result, BOOL, HSTRING, PCWSTR};
use windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush;
use windows::Win32::Graphics::DirectWrite::*;

use dz_engine::lang::tr;

use crate::config::BookFont;
use crate::epub::{BookFonts, Look, Ruby, Run, Text, RUBY_SIZE};
use crate::gfx::{has_family, with_fonts, Canvas, Color, EmbeddedFont, Fonts};
use crate::styles::Align;

/// What all paragraphs of a book have in common.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Manner {
    pub serif: bool,
    /// Text looks as the book wants it, as far as that has brought its fonts along. Everything else is in the usual one.
    pub use_book_font: bool,
    /// Size of normal letters.
    pub em: f32,
    /// Height of their lines, compared to that.
    pub spacing: f32,
    /// Lines end straight on the right as well.
    pub justified: bool,
    pub locale: &'static str,
    /// Pixels on the screen for each unit of length.
    pub scale: f32,
}

impl Manner {
    /// Larger letters need less space between their lines. All lines are whole pixels high, so that they look alike.
    pub fn line(&self, size: f32) -> f32 {
        let spacing = 1.0 + (self.spacing - 1.0) / size.max(1.0).sqrt();
        (size * self.em * spacing * self.scale).round() / self.scale
    }

    /// The same for a text. If there are small letters above others, they need some room between the lines.
    pub fn line_of(&self, text: &Text) -> f32 {
        const LEAST: f32 = 1.55;
        let line = self.line(text.size);
        if text.rubies.is_empty() { line } else { line.max((text.size * self.em * LEAST * self.scale).ceil() / self.scale) }
    }
}

/// How the letters of Chinese and Japanese look depends on the language.
pub fn locale(language: &str) -> &'static str {
    let language = language.to_ascii_lowercase();
    match language.get(..2) {
        Some("ja") => "ja-jp",
        Some("zh") if ["tw", "hk", "hant"].iter().any(|place| language.contains(place)) => "zh-tw",
        Some("zh") => "zh-cn",
        Some("en") => "en-us",
        _ => "ko-kr",
    }
}

/// The first of these that is there is used for books. The last one is part of Windows in Korean.
const SERIF: [PCWSTR; 11] = [
    w!("Noto Serif KR"),
    w!("Noto Serif CJK KR"),
    w!("Source Han Serif K"),
    w!("KoPubWorldBatang"),
    w!("KoPubWorld바탕체 Medium"),
    w!("KoPub바탕체 Medium"),
    w!("RIDIBatang"),
    w!("NanumMyeongjo"),
    w!("함초롬바탕"),
    w!("HCR Batang"),
    w!("Batang"),
];

fn serif(fonts: &Fonts) -> Option<PCWSTR> {
    static FOUND: OnceLock<Option<usize>> = OnceLock::new();
    FOUND.get_or_init(|| SERIF.iter().position(|name| has_family(&fonts.system, *name))).map(|i| SERIF[i])
}

/// Whether there is a font with serifs at all.
pub fn has_serif() -> bool {
    with_fonts(|fonts| Ok(serif(fonts).is_some())).unwrap_or(false)
}

/// The fonts that people can choose from on this computer.
pub fn choices() -> Vec<(&'static str, BookFont)> {
    let mut all = vec![(tr("고딕", "Sans serif"), BookFont::Plain), (tr("명조", "Serif"), BookFont::Serif), (tr("책 글꼴", "Book font"), BookFont::Book)];
    all.retain(|(_, font)| *font != BookFont::Serif || has_serif());
    all
}

const MONO: PCWSTR = w!("Consolas");

/// Whether a text is written from right to left. Its first letter decides, as far as that has a direction at all.
pub fn is_from_right(letters: &[u16]) -> bool {
    letters
        .iter()
        .find_map(|unit| match unit {
            0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFE => Some(true),
            unit => char::from_u32(*unit as u32).is_some_and(char::is_alphabetic).then_some(false),
        })
        .unwrap_or(false)
}

/// How far the middle of letters is above the line that they stand on, compared to their size.
pub const MIDDLE: f32 = 0.36;

/// Whether the lines of a text look good if all of them are equally wide.
fn stretches(text: &Text, width: f32, manner: &Manner) -> bool {
    // Headings are short, whether they are larger or only bold, and in a program every space counts.
    let count = |all: &mut dyn Iterator<Item = u32>| all.sum::<u32>() as usize * 2 > text.letters.len();
    let is_special = count(&mut text.runs.iter().filter(|r| r.look.mono || r.look.bold).map(|r| r.to - r.from));
    // Where lines only end between words, narrow ones would have holes. Fifty letters are enough to close them.
    let is_of_words = count(&mut text.letters.iter().map(|unit| (*unit < 0x1100) as u32));
    manner.justified && text.size <= 1.15 && !is_special && (!is_of_words || width >= 24.0 * text.size * manner.em)
}

/// The font of the book for letters that look like this, if it is to be used at all.
fn own_font<'a>(book: &'a BookFonts, look: &Look, manner: &Manner) -> Option<&'a EmbeddedFont> {
    book.embedded.get(look.font.filter(|_| manner.use_book_font)? as usize)
}

/// The font that all letters of a text are written in, if there is only one from the book.
fn common_font<'a>(book: &'a BookFonts, text: &Text, manner: &Manner) -> Option<&'a EmbeddedFont> {
    let first = text.runs.first()?;
    let mut end = 0;
    let goes_on = |run: &Run| run.look.font == first.look.font && run.from == std::mem::replace(&mut end, run.to);
    let is_everywhere = text.runs.iter().all(goes_on) && end as usize == text.letters.len();
    own_font(book, &first.look, manner).filter(|_| is_everywhere)
}

/// Says that a line must not end here. Nobody sees it.
const JOINER: u16 = 0x2060;

/// The letters as DirectWrite gets them. It cannot be told to leave some words in one piece, so there are signs between
/// their letters that say so. Everybody else goes on counting without them: places in the book stay what they are, and
/// neither what is copied nor what is looked for has anything in it that the book does not.
struct Joined {
    letters: Vec<u16>,
    /// The letters that have such a sign in front of them, by their places in the book.
    joints: Vec<u32>,
}

impl Joined {
    fn new(text: &Text, width: f32, manner: &Manner) -> Joined {
        let mut letters = text.letters.clone();
        let mut joints = Vec::new();
        // What belongs to the same small letters cannot be in two lines either.
        for (from, to) in text.bonds.iter().copied().chain(text.rubies.iter().map(|r| (r.from, r.to))) {
            let part = from as usize..(to as usize).min(letters.len());
            // What is longer than a line has to be cut anyway, and then the usual places are the best ones.
            if text.width_of(&text.letters[part.clone()]) * manner.em > width {
                continue;
            }
            for at in part.clone() {
                if letters[at] == b' ' as u16 {
                    letters[at] = 0xA0;
                }
                if at > part.start && !clings(&text.letters, at) {
                    joints.push(at as u32);
                }
            }
        }
        if joints.is_empty() {
            return Joined { letters, joints };
        }
        joints.sort_unstable();
        joints.dedup();
        let mut all = Vec::with_capacity(letters.len() + joints.len());
        let mut from = 0;
        for at in &joints {
            all.extend_from_slice(&letters[from..*at as usize]);
            all.push(JOINER);
            from = *at as usize;
        }
        all.extend_from_slice(&letters[from..]);
        Joined { letters: all, joints }
    }

    /// Where a letter of the book is in the layout.
    fn place(&self, letter: u32) -> u32 {
        letter + self.joints.partition_point(|at| *at <= letter) as u32
    }

    /// Where the letters before this one end in the layout.
    fn end(&self, letter: u32) -> u32 {
        letter + self.joints.partition_point(|at| *at < letter) as u32
    }

    /// A stretch of the book, together with the sign in front of it. So there is nothing between two of them.
    fn range(&self, from: u32, to: u32) -> DWRITE_TEXT_RANGE {
        range(self.end(from), self.end(to))
    }

    /// The letter of the book at a place in the layout, or the one behind the sign that is there.
    fn letter(&self, place: u32) -> u32 {
        // The sign number `n` has `n` others before it.
        let (mut least, mut most) = (0, self.joints.len());
        while least < most {
            let middle = (least + most) / 2;
            if self.joints[middle] + (middle as u32) < place {
                least = middle + 1;
            } else {
                most = middle;
            }
        }
        place - least as u32
    }
}

/// Whether there is no need for a sign in front of this letter, or whether it would even tear apart what is drawn as one.
fn clings(letters: &[u16], at: usize) -> bool {
    let (a, b) = (letters[at - 1], letters[at]);
    let is_space = |c: u16| matches!(c, 0x20 | 0xA0);
    // Lines do not end between the letters of European words, and some of these move closer to each other.
    let is_european = |c: u16| c < 0x0590 && char::from_u32(c as u32).is_some_and(char::is_alphanumeric);
    // Halves of a letter, and the many signs that people build out of several ones.
    let is_half = a & 0xFC00 == 0xDC00 && b & 0xFC00 == 0xD800;
    is_space(a) || is_space(b) || is_european(a) && is_european(b) || is_part(a, b) || is_half || a == 0x200D
}

/// Whether the second one of these is drawn as a part of the letter before it.
fn is_part(a: u16, b: u16) -> bool {
    // Accents, the later parts of old Korean syllables, and what changes the sign before it.
    let is_added = matches!(b, 0x0300..=0x036F | 0x1160..=0x11FF | 0x20D0..=0x20FF | 0x3099 | 0x309A | 0xD7B0..=0xD7FF | 0xFE00..=0xFE0F | 0x200D);
    // Other forms of a Chinese letter are asked for with a sign that needs two places itself.
    is_added || b & 0xFC00 == 0xDC00 || b == 0xDB40 && a != b
}

/// A paragraph that has been set.
pub struct Setting {
    layout: IDWriteTextLayout,
    joined: Joined,
    above: Vec<Above>,
    /// Empty space that belongs to the first letter.
    indent: f32,
    /// How far below the upper edge of a line its letters stand.
    stands: f32,
    /// Height of a line.
    pub line: f32,
}

/// How some letters are read, in smaller ones above them.
struct Above {
    layout: IDWriteTextLayout,
    /// The letters below.
    from: u32,
    to: u32,
    width: f32,
    /// From the line that the letters below stand on up to the upper edge of these.
    height: f32,
    /// The space that has been put on both sides of each letter below, because there was not enough of it.
    gap: f32,
}

impl Setting {
    /// `book` has the fonts that the text refers to. `links` is the color of links. It is not needed for finding out where
    /// the lines end.
    pub fn new(text: &Text, width: f32, manner: &Manner, book: &BookFonts, links: Option<&ID2D1SolidColorBrush>) -> Result<Setting> {
        let line = manner.line_of(text);
        let joined = Joined::new(text, width, manner);
        let em = text.size * manner.em;
        // The letters stand in the middle of their lines.
        let stands = line / 2.0 + em * MIDDLE;
        // The space before the first letter moves the whole line. Taking space away makes all others stand further in.
        let indent = if text.align == Align::Normal && !text.letters.is_empty() { text.indent * manner.em } else { 0.0 };
        let (layout, above) = with_fonts(|fonts| unsafe {
            let format = format(fonts, manner, common_font(book, text, manner), em)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK)?;
            format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, stands)?;
            let from_right = is_from_right(&text.letters);
            if from_right {
                format.SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT)?;
            }
            format.SetTextAlignment(match text.align {
                Align::Normal if stretches(text, width, manner) => DWRITE_TEXT_ALIGNMENT_JUSTIFIED,
                Align::Normal => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                // The lines of such a text begin there anyway.
                Align::Right if from_right => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })?;
            let layout = fonts.factory.CreateTextLayout(&joined.letters, &format, width.max(1.0), 1e6)?;
            for run in &text.runs {
                let range = joined.range(run.from, run.to);
                dress(fonts, &layout, range, &run.look, own_font(book, &run.look, manner), text.size, manner)?;
                if let Some(brush) = links.filter(|_| run.look.link.is_some()) {
                    layout.SetDrawingEffect(brush, range)?;
                }
            }
            for run in text.runs.iter().filter(|r| r.look.raised != 0) {
                raise(fonts, &layout, joined.range(run.from, run.to), text, run, own_font(book, &run.look, manner), manner)?;
            }
            for (at, picture) in &text.pictures {
                let [width, height, baseline] = picture.small_size(text.size).map(|length| length * manner.em);
                let gap: IDWriteInlineObject = Gap { width, height, baseline }.into();
                let at = joined.place(*at);
                layout.SetInlineObject(&gap, range(at, at + 1))?;
            }
            let mut above = Vec::new();
            for ruby in &text.rubies {
                above.extend(put_above(fonts, &layout, &joined, text, ruby, width, book, manner, links)?);
            }
            if indent != 0.0 {
                let first = 1 + (text.letters[0] & 0xFC00 == 0xD800) as u32;
                let gap = above.first().filter(|a: &&Above| a.from == 0).map_or(0.0, |a| a.gap);
                layout.cast::<IDWriteTextLayout1>()?.SetCharacterSpacing(indent + gap, gap, 0.0, range(0, first))?;
            }
            Ok((layout, above))
        })?;
        Ok(Setting { layout, joined, above, indent, stands, line })
    }

    /// How many letters there are in each line.
    pub fn lines(&self) -> Vec<u32> {
        let mut count = 0;
        unsafe {
            let _ = self.layout.GetLineMetrics(None, &mut count);
            let mut lines = vec![DWRITE_LINE_METRICS::default(); count as usize];
            let found = self.layout.GetLineMetrics(Some(&mut lines), &mut count);
            if found.is_err() {
                return Vec::new();
            }
            let (mut place, mut before) = (0, 0);
            let count = |line: &DWRITE_LINE_METRICS| {
                place += line.length;
                let end = self.joined.letter(place);
                end - std::mem::replace(&mut before, end)
            };
            lines.iter().map(count).collect()
        }
    }

    /// The letter under a point, if there is one.
    pub fn letter_at(&self, (x, y): (f32, f32)) -> Option<u32> {
        let (mut trailing, mut inside, mut metrics) = (BOOL(0), BOOL(0), DWRITE_HIT_TEST_METRICS::default());
        unsafe { self.layout.HitTestPoint(x, y, &mut trailing, &mut inside, &mut metrics).ok()? };
        inside.as_bool().then_some(self.joined.letter(metrics.textPosition))
    }

    /// The gap between two letters that is closest to a point.
    pub fn gap_at(&self, (x, y): (f32, f32)) -> u32 {
        let (mut trailing, mut inside, mut metrics) = (BOOL(0), BOOL(0), DWRITE_HIT_TEST_METRICS::default());
        let _ = unsafe { self.layout.HitTestPoint(x, y, &mut trailing, &mut inside, &mut metrics) };
        self.joined.letter(metrics.textPosition + if trailing.as_bool() { metrics.length } else { 0 })
    }

    /// Left edge, upper edge and width of the letters from here on, line by line.
    pub fn places(&self, from: u32, to: u32) -> Vec<(f32, f32, f32)> {
        let mut found = vec![DWRITE_HIT_TEST_METRICS::default(); 16];
        let (from, to) = (self.joined.place(from), self.joined.end(to));
        loop {
            let mut count = 0;
            let done = unsafe { self.layout.HitTestTextRange(from, to.saturating_sub(from), 0.0, 0.0, Some(&mut found), &mut count) };
            if done.is_err() && count as usize > found.len() {
                // It was more than expected, but now it is known how many there are.
                found.resize(count as usize, Default::default());
                continue;
            }
            let count = if done.is_ok() { count as usize } else { 0 };
            return found[..count].iter().map(|m| (m.left, m.top, m.width)).collect();
        }
    }

    pub fn draw(&self, c: &Canvas, at: (f32, f32), color: Color) {
        c.draw_layout(&self.layout, at, color);
    }

    /// Draws what is above the letters in some of the lines. It reaches into the line before.
    pub fn draw_above(&self, c: &Canvas, at: (f32, f32), color: Color, lines: Range<u32>) {
        for (above, line, x, y) in self.places_above() {
            if lines.contains(&line) {
                c.draw_layout(&above.layout, (at.0 + x, at.1 + y), color);
            }
        }
    }

    /// Everything above the letters, with the number of the line and the upper left corner.
    fn places_above(&self) -> impl Iterator<Item = (&Above, u32, f32, f32)> {
        self.above.iter().filter_map(|above| {
            // More than one line can only hold them if they are longer than that. One of them has to do then.
            let widest = |a: &&(f32, f32, f32), b: &&(f32, f32, f32)| a.2.total_cmp(&b.2);
            let (left, top, width) = *self.places(above.from, above.to).iter().max_by(widest)?;
            let indent = if above.from == 0 && top < 1.0 { self.indent } else { 0.0 };
            let x = left + indent + (width - indent - above.width) / 2.0;
            Some((above, (top / self.line).round() as u32, x, top + self.stands - above.height))
        })
    }
}

fn range(from: u32, to: u32) -> DWRITE_TEXT_RANGE {
    DWRITE_TEXT_RANGE { startPosition: from, length: to.saturating_sub(from) }
}

/// `own` is the font of the book, if all of the text is written in one.
unsafe fn format(fonts: &Fonts, manner: &Manner, own: Option<&EmbeddedFont>, size: f32) -> Result<IDWriteTextFormat> {
    let serif = serif(fonts).filter(|_| manner.serif);
    let usual = serif.map_or((PCWSTR(fonts.face.family.as_ptr()), &fonts.face.collection), |family| (family, &fonts.system));
    let (family, collection) = own.map_or(usual, |own| (PCWSTR(own.family.as_ptr()), &own.collection));
    let (weight, style, stretch) = (DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL);
    fonts.factory.CreateTextFormat(family, collection, weight, style, stretch, size, &HSTRING::from(manner.locale))
}

/// Gives a stretch of letters its look. `own` is the font of the book for it, and `usual` the size of the letters around it.
unsafe fn dress(
    fonts: &Fonts,
    layout: &IDWriteTextLayout,
    range: DWRITE_TEXT_RANGE,
    look: &Look,
    own: Option<&EmbeddedFont>,
    usual: f32,
    manner: &Manner,
) -> Result<()> {
    if let Some(own) = own {
        // Letters that are not in it come from the fonts of Windows, like everywhere else.
        layout.SetFontCollection(&own.collection, range)?;
        layout.SetFontFamilyName(PCWSTR(own.family.as_ptr()), range)?;
    } else if look.mono {
        layout.SetFontCollection(&fonts.system, range)?;
        layout.SetFontFamilyName(MONO, range)?;
    }
    if look.size != usual {
        layout.SetFontSize(look.size * manner.em, range)?;
    }
    if look.bold {
        layout.SetFontWeight(DWRITE_FONT_WEIGHT_BOLD, range)?;
    }
    if look.italic {
        layout.SetFontStyle(DWRITE_FONT_STYLE_ITALIC, range)?;
    }
    if look.underline {
        layout.SetUnderline(true, range)?;
    }
    if look.strike {
        layout.SetStrikethrough(true, range)?;
    }
    Ok(())
}

/// DirectWrite cannot lift letters above the others, but it can draw something else in their place. That is `place` in the
/// layout.
unsafe fn raise(
    fonts: &Fonts,
    layout: &IDWriteTextLayout,
    place: DWRITE_TEXT_RANGE,
    text: &Text,
    run: &Run,
    own: Option<&EmbeddedFont>,
    manner: &Manner,
) -> Result<()> {
    // Whole sentences would not fit into a line any more.
    if run.to - run.from > 24 {
        return Ok(());
    }
    let letters = &text.letters[run.from as usize..run.to as usize];
    // Letters with a line break among them stay where they are. There is no room for several lines.
    let Some(Alone { layout: small, width, height, baseline }) = alone(fonts, letters, &run.look, own, manner)? else { return Ok(()) };
    let lift = if run.look.raised > 0 { 0.38 } else { -0.14 } * text.size * manner.em;
    let raised = Raised { layout: small, width, height, baseline, lift };
    let object: IDWriteInlineObject = raised.into();
    layout.SetInlineObject(&object, place)
}

/// Some letters in a line of their own.
struct Alone {
    layout: IDWriteTextLayout,
    width: f32,
    height: f32,
    baseline: f32,
}

/// `None` if there are several lines.
unsafe fn alone(fonts: &Fonts, letters: &[u16], look: &Look, own: Option<&EmbeddedFont>, manner: &Manner) -> Result<Option<Alone>> {
    let format = format(fonts, manner, own, look.size * manner.em)?;
    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
    let layout = fonts.factory.CreateTextLayout(letters, &format, 1e6, 1e6)?;
    dress(fonts, &layout, range(0, letters.len() as u32), look, own, look.size, manner)?;
    let (mut metrics, mut line, mut count) = (DWRITE_TEXT_METRICS::default(), [DWRITE_LINE_METRICS::default(); 1], 0);
    layout.GetMetrics(&mut metrics)?;
    if metrics.lineCount != 1 {
        return Ok(None);
    }
    layout.GetLineMetrics(Some(&mut line), &mut count)?;
    Ok(Some(Alone { layout, width: metrics.widthIncludingTrailingWhitespace, height: line[0].height, baseline: line[0].baseline }))
}

/// Sets what stands above some letters, and moves these apart if it is wider than they are.
#[allow(clippy::too_many_arguments)]
unsafe fn put_above(
    fonts: &Fonts,
    layout: &IDWriteTextLayout,
    joined: &Joined,
    text: &Text,
    ruby: &Ruby,
    most: f32,
    book: &BookFonts,
    manner: &Manner,
    links: Option<&ID2D1SolidColorBrush>,
) -> Result<Option<Above>> {
    /// How far it may reach over a letter beside it that has nothing above, compared to the size of that.
    const OVERHANG: f32 = 0.25;
    /// Two of them side by side that are both wider than their letters would look like one.
    const APART: f32 = 0.15;
    /// How far above the line of the letters below it stands. Those are hardly as high.
    const RISE: f32 = 0.93;
    let (from, to) = (ruby.from as usize, (ruby.to as usize).min(text.letters.len()));
    let look = text.runs.iter().find(|r| (r.from..r.to).contains(&ruby.from)).map_or(Look { size: text.size, ..Look::PLAIN }, |r| r.look);
    let (own, em) = (own_font(book, &look, manner), look.size * manner.em);
    let below = &text.letters[from..to];
    let count = below.iter().enumerate().filter(|(i, _)| *i == 0 || !is_part(below[i - 1], below[*i])).count();
    // Every one of these is as wide as it is high.
    let width = if below.iter().copied().all(is_ideograph) { Some(count as f32 * em) } else { alone(fonts, below, &look, own, manner)?.map(|a| a.width) };
    let Some(width) = width.filter(|_| !ruby.letters.is_empty()) else { return Ok(None) };

    let mut small = Look { size: look.size * RUBY_SIZE, bold: look.bold, font: look.font, ..Look::PLAIN };
    let Some(mut above) = alone(fonts, &ruby.letters, &small, own, manner)? else { return Ok(None) };
    if above.width > most {
        small.size *= most / above.width * 0.99;
        let Some(smaller) = alone(fonts, &ruby.letters, &small, own, manner)? else { return Ok(None) };
        above = smaller;
    }
    let mut gap = 0.0;
    let missing = above.width - width;
    if missing > 0.0 {
        // Chinese letters keep what is above them for themselves, and so does whatever has something above it as well.
        let is_taken = |at: usize| text.rubies.iter().any(|r| (r.from..r.to).contains(&(at as u32)));
        let is_free = |at: usize| text.letters.get(at).is_some_and(|c| !is_ideograph(*c)) && !is_taken(at);
        let more = match from.checked_sub(1) {
            Some(before) if is_free(before) && is_free(to) => -2.0 * OVERHANG * em,
            before if before.is_some_and(is_taken) || is_taken(to) => APART * em,
            _ => 0.0,
        };
        gap = (missing + more).max(0.0) / (2 * count) as f32;
        if gap > 0.0 {
            let layout: IDWriteTextLayout1 = layout.cast()?;
            layout.SetCharacterSpacing(gap, gap, 0.0, joined.range(ruby.from, to as u32))?;
            for joint in joined.joints.iter().filter(|at| (ruby.from..to as u32).contains(at)) {
                let sign = joined.end(*joint);
                layout.SetCharacterSpacing(0.0, 0.0, 0.0, range(sign, sign + 1))?;
            }
        }
    } else if ruby.letters.iter().all(|c| *c >= 0x3000 && !(0xAC00..0xD7B0).contains(c)) {
        // Over a wider word it is spread out, with half as much space at its ends as between its letters.
        let space = (-missing / ruby.letters.len() as f32).min(em * RUBY_SIZE) / 2.0;
        above.layout.cast::<IDWriteTextLayout1>()?.SetCharacterSpacing(space, space, 0.0, range(0, u32::MAX))?;
        above.width += space * 2.0 * ruby.letters.len() as f32;
    }
    if let Some(brush) = links.filter(|_| look.link.is_some()) {
        above.layout.SetDrawingEffect(brush, range(0, u32::MAX))?;
    }
    Ok(Some(Above { layout: above.layout, from: ruby.from, to: to as u32, width: above.width, height: RISE * em + above.baseline, gap }))
}

/// Chinese letters, which are all equally wide, and how they begin that need two places.
fn is_ideograph(unit: u16) -> bool {
    matches!(unit, 0x3005..=0x3007 | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xD840..=0xD88F | 0xDC00..=0xDFFF)
}

/// Letters that stand higher or lower than those around them.
#[implement(IDWriteInlineObject)]
struct Raised {
    layout: IDWriteTextLayout,
    width: f32,
    height: f32,
    baseline: f32,
    lift: f32,
}

impl IDWriteInlineObject_Impl for Raised_Impl {
    fn Draw(
        &self,
        context: *const c_void,
        renderer: Ref<IDWriteTextRenderer>,
        x: f32,
        y: f32,
        _: BOOL,
        _: BOOL,
        effect: Ref<IUnknown>,
    ) -> Result<()> {
        unsafe {
            self.layout.SetDrawingEffect(effect.as_ref(), range(0, u32::MAX))?;
            self.layout.Draw(Some(context), renderer.as_ref(), x, y - self.lift)
        }
    }

    fn GetMetrics(&self) -> Result<DWRITE_INLINE_OBJECT_METRICS> {
        Ok(DWRITE_INLINE_OBJECT_METRICS { width: self.width, height: self.height, baseline: self.baseline, supportsSideways: false.into() })
    }

    fn GetOverhangMetrics(&self) -> Result<DWRITE_OVERHANG_METRICS> {
        Ok(DWRITE_OVERHANG_METRICS { left: 0.0, top: self.lift.max(0.0), right: 0.0, bottom: (-self.lift).max(0.0) })
    }

    fn GetBreakConditions(&self, before: *mut DWRITE_BREAK_CONDITION, after: *mut DWRITE_BREAK_CONDITION) -> Result<()> {
        // The number of a note stays with its word.
        unsafe { (*before, *after) = (DWRITE_BREAK_CONDITION_MAY_NOT_BREAK, DWRITE_BREAK_CONDITION_NEUTRAL) };
        Ok(())
    }
}

/// Room for a little picture, which is drawn by somebody else.
#[implement(IDWriteInlineObject)]
struct Gap {
    width: f32,
    height: f32,
    baseline: f32,
}

impl IDWriteInlineObject_Impl for Gap_Impl {
    fn Draw(&self, _: *const c_void, _: Ref<IDWriteTextRenderer>, _: f32, _: f32, _: BOOL, _: BOOL, _: Ref<IUnknown>) -> Result<()> {
        Ok(())
    }

    fn GetMetrics(&self) -> Result<DWRITE_INLINE_OBJECT_METRICS> {
        Ok(DWRITE_INLINE_OBJECT_METRICS { width: self.width, height: self.height, baseline: self.baseline, supportsSideways: false.into() })
    }

    fn GetOverhangMetrics(&self) -> Result<DWRITE_OVERHANG_METRICS> {
        Ok(DWRITE_OVERHANG_METRICS::default())
    }

    fn GetBreakConditions(&self, before: *mut DWRITE_BREAK_CONDITION, after: *mut DWRITE_BREAK_CONDITION) -> Result<()> {
        unsafe { (*before, *after) = (DWRITE_BREAK_CONDITION_NEUTRAL, DWRITE_BREAK_CONDITION_NEUTRAL) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use windows::core::ComObject;

    use super::*;

    const MANNER: Manner = Manner { serif: false, use_book_font: false, em: 20.0, spacing: 1.7, justified: true, locale: "ko-kr", scale: 1.0 };

    fn text(letters: &str) -> Text {
        Text { letters: letters.encode_utf16().collect(), ..Text::EMPTY }
    }

    /// Left and right edges of the lines.
    fn edges(setting: &Setting) -> Vec<(f32, f32)> {
        let mut from = 0;
        let edge = |count: u32| {
            let all = setting.places(from, from + count);
            from += count;
            (all.first().unwrap().0, all.last().map(|(x, _, w)| x + w).unwrap())
        };
        setting.lines().into_iter().map(edge).collect()
    }

    #[test]
    fn paragraphs_are_set_in_lines() {
        let words = "산은 산이요 물은 물이로다. ".repeat(12);
        let plain = Setting::new(&text(words.trim_end()), 300.0, &MANNER, &BookFonts::default(), None).unwrap();
        assert_eq!(plain.line, 34.0);
        let lines = plain.lines();
        assert_eq!(lines.iter().sum::<u32>() as usize, words.trim_end().chars().count());
        let sides = edges(&plain);
        // All lines but the last one are as wide as the page. Spaces at their ends do not count.
        for (left, right) in &sides[..sides.len() - 1] {
            assert!(left.abs() < 0.5 && *right > 299.0, "{sides:?}");
        }
        assert!(sides.last().unwrap().1 < 299.0);

        let indented = Setting::new(&Text { indent: 1.0, ..text(words.trim_end()) }, 300.0, &MANNER, &BookFonts::default(), None).unwrap();
        let sides = edges(&indented);
        let first = indented.places(0, 1)[0];
        // The space belongs to the first letter, which stands at its right end.
        assert!(first.2 > 35.0 && sides[0].1 > 299.0 && sides[1].0.abs() < 0.5, "{first:?} {sides:?}");
        assert!(indented.lines()[0] < lines[0]);

        // The first line begins further to the left than all others.
        let hanging = Setting::new(&Text { indent: -2.0, ..text(words.trim_end()) }, 300.0, &MANNER, &BookFonts::default(), None).unwrap();
        assert!(hanging.lines()[0] > lines[0]);
        gone();
    }

    #[test]
    fn only_ordinary_text_is_stretched() {
        // How far the first line of a paragraph reaches in a page of 300 or 500, with letters of 20.
        let reach = |text: &Text, width: f32| edges(&Setting::new(text, width, &MANNER, &BookFonts::default(), None).unwrap())[0].1 / width;
        let (korean, english) = (text(&"산은 산이요 물은 물이로다. ".repeat(12)), text(&"mountain weather changes ".repeat(20)));
        assert!(reach(&korean, 300.0) > 0.995 && reach(&english, 500.0) > 0.995);
        // Long words in narrow lines would leave holes between them.
        assert!(reach(&english, 300.0) < 0.98 && reach(&english, 470.0) < 0.995);
        for look in [Look { mono: true, ..Look::PLAIN }, Look { bold: true, ..Look::PLAIN }] {
            let special = Text { runs: vec![Run { from: 0, to: 400, look }], ..english.part(0, 480) };
            assert!(reach(&special, 505.0) < 0.995, "{}", reach(&special, 505.0));
        }
        let heading = Text { size: 1.6, ..english.part(0, 200) };
        assert!(reach(&heading, 700.0) < 0.995, "{}", reach(&heading, 700.0));
        gone();
    }

    /// The lines of a text in letters of 20.
    fn set(text: &Text, width: f32) -> Vec<String> {
        let setting = Setting::new(text, width, &MANNER, &BookFonts::default(), None).unwrap();
        let mut from = 0;
        let line = |count: u32| {
            from += count as usize;
            String::from_utf16(&text.letters[from - count as usize..from]).unwrap()
        };
        setting.lines().into_iter().map(line).collect()
    }

    #[test]
    fn words_that_belong_together_stay_in_one_line() {
        let bound = |letters: &str, bonds: &[(u32, u32)]| Text { bonds: bonds.to_vec(), ..text(letters) };
        // There is room for seven syllables and two spaces.
        assert_eq!(set(&text("산은 산이요 물은물이"), 140.0), ["산은 산이요 물은", "물이"]);
        assert_eq!(set(&bound("산은 산이요 물은물이", &[(7, 11)]), 140.0), ["산은 산이요 ", "물은물이"]);
        // Spaces as well, and stretches that share letters are one.
        assert_eq!(set(&bound("산은 산이요 물 은 물", &[(7, 12)]), 140.0), ["산은 산이요 ", "물 은 물"]);
        assert_eq!(set(&bound("산은 산이요물은물", &[(3, 7), (6, 9)]), 140.0), ["산은 ", "산이요물은물"]);
        // Whatever is longer than a line ends where it would without that.
        let long = "가나다 라마바 사아자 차카타";
        assert_eq!(set(&bound(long, &[(0, 15)]), 140.0), set(&text(long), 140.0));

        // Words that are written backwards are only right in one piece, and the marks around them do not end a line.
        let backwards = "산은 산이요 물 \u{202E}도수\u{202C}\u{200E}는 물";
        assert_eq!(set(&bound(backwards, &[(9, 15)]), 140.0), ["산은 산이요 물 ", "\u{202E}도수\u{202C}\u{200E}는 물"]);
        assert_ne!(set(&text(backwards), 140.0)[0], "산은 산이요 물 ");
        gone();
    }

    #[test]
    fn nobody_notices_the_signs_between_letters() {
        let words = "산은 산이요 물은 물이로다. fine 각\u{1F600}가 e\u{301} 강산이라 했다";
        let length = words.encode_utf16().count() as u32;
        let note = Run { from: 3, to: 5, look: Look { size: 0.65, raised: 1, ..Look::PLAIN } };
        let large = Run { from: 10, to: 12, look: Look { size: 1.2, ..Look::PLAIN } };
        let plain = Text { runs: vec![note, large], indent: 1.0, ..text(words) };
        let bound = Text { bonds: vec![(0, length)], ..plain.clone() };
        // In one long line they change nothing at all.
        let [a, b] = [&plain, &bound].map(|text| Setting::new(text, 2000.0, &MANNER, &BookFonts::default(), None).unwrap());
        assert!(b.joined.joints.len() > 10 && a.joined.joints.is_empty());
        assert_eq!((a.lines(), b.lines()), (vec![length], vec![length]));
        for at in 0..length {
            assert_eq!(b.joined.letter(b.joined.place(at)), at);
            assert_eq!(b.joined.letter(b.joined.end(at)), at);
            let (one, two) = (a.places(at, at + 1)[0], b.places(at, at + 1)[0]);
            assert!((one.0 - two.0).abs() < 0.1 && (one.2 - two.2).abs() < 0.1, "{at}: {one:?} {two:?}");
            for part in [0.25, 0.75] {
                let point = (one.0 + one.2 * part, 17.0);
                assert_eq!((a.letter_at(point), a.gap_at(point)), (b.letter_at(point), b.gap_at(point)), "{at}");
            }
        }
        // Every sign has a glyph that is no box.
        drawn(&b, b.joined.letters.len());

        // Lines still end straight on the right.
        let words = "산은 산이요 물은 물이로다. ".repeat(12);
        let bonds = (0..12).flat_map(|n| [(0, 2), (3, 6), (7, 9), (10, 15)].map(|(from, to)| (from + n * 16, to + n * 16))).collect();
        let setting = Setting::new(&Text { bonds, ..text(words.trim_end()) }, 300.0, &MANNER, &BookFonts::default(), None).unwrap();
        let sides = edges(&setting);
        assert!(sides.len() > 5 && sides[..sides.len() - 1].iter().all(|(left, right)| left.abs() < 0.5 && *right > 299.0), "{sides:?}");
        gone();
    }

    #[test]
    fn pronunciations_stand_above_their_letters() {
        let ruby = |from: u32, to: u32, letters: &str| Ruby { from, to, letters: letters.encode_utf16().collect() };
        let read = |letters: &str, rubies: Vec<Ruby>| Text { rubies, ..text(letters) };
        let set = |text: &Text, width: f32| Setting::new(text, width, &MANNER, &BookFonts::default(), None).unwrap();
        let place = |setting: &Setting, at: u32| setting.places(at, at + 1)[0];
        let near = |a: f32, b: f32| (a - b).abs() < 0.3;

        // Two small letters are as wide as the one below, so nothing moves. Three may reach over what is beside it.
        let plain = set(&text("この漢の字を"), 400.0);
        for above in ["かん", "かんじ"] {
            let setting = set(&read("この漢の字を", vec![ruby(2, 3, above)]), 400.0);
            assert!((0..6).all(|at| near(place(&setting, at).0, place(&plain, at).0)), "{above}");
            let (above, line, x, y) = setting.places_above().next().unwrap();
            let (left, _, width) = place(&setting, 2);
            assert!(line == 0 && near(x + above.width / 2.0, left + width / 2.0), "{x} {} {left} {width}", above.width);
            // Between the lines: above the letters, which begin about 14 above the line that they stand on, and not over those
            // of the line before.
            let bottom = y + 10.0;
            assert!(bottom < 34.0 / 2.0 + 7.2 - 14.0 && y > -8.0, "{y}");
        }
        // Beside Chinese letters there has to be room for all of it, and the letters below stand in the middle.
        let setting = set(&read("山漢字川", vec![ruby(1, 2, "ながい"), ruby(2, 3, "みじかい")]), 400.0);
        let places: Vec<_> = (0..4).map(|at| place(&setting, at)).collect();
        let above: Vec<_> = setting.places_above().map(|(a, _, x, _)| (x, a.width)).collect();
        assert!(above[0].1 > 26.0 && above[1].1 > 35.0 && near(places[3].0, 26.0 + above[0].1 + above[1].1), "{places:?} {above:?}");
        for (at, (x, width)) in above.iter().enumerate() {
            assert!(near(places[at + 1].0, x - 1.5) && near(places[at + 1].2, width + 3.0), "{places:?} {above:?}");
        }
        // Over a long word it is spread out.
        let setting = set(&read("東京都知事選", vec![ruby(0, 6, "とちじ")]), 400.0);
        assert!(setting.above[0].width > 55.0 && near(setting.places_above().next().unwrap().2 + setting.above[0].width / 2.0, 60.0));

        // The space at the beginning of a paragraph does not count, with and without room for more.
        for above in ["かん", "ながながい"] {
            let setting = set(&Text { indent: 1.0, ..read("漢が", vec![ruby(0, 1, above)]) }, 400.0);
            let (above, _, x, _) = setting.places_above().next().unwrap();
            assert!(near(x, 20.0) && near(place(&setting, 1).0, 20.0 + above.width.max(20.0)), "{x} {}", above.width);
        }

        // The letters below stay together, and what is above them knows its line.
        let words = "あいうえおかき漢字くけこ";
        assert_eq!(set(&text(words), 160.0).lines(), [8, 4]);
        let setting = set(&read(words, vec![ruby(7, 9, "かんじ")]), 160.0);
        assert_eq!(setting.lines(), [7, 5]);
        assert_eq!(setting.places_above().map(|(_, line, ..)| line).collect::<Vec<_>>(), [1]);
        // What is wider than everything becomes smaller, and lines that lie close move apart.
        let setting = set(&read("字", vec![ruby(0, 1, &"なが".repeat(12))]), 160.0);
        assert!(setting.above[0].width <= 160.0 && setting.lines() == [1]);
        let close = Manner { spacing: 1.2, ..MANNER };
        assert_eq!((close.line_of(&text("字")), close.line_of(&read("字", vec![ruby(0, 1, "じ")])), MANNER.line_of(&read("字", vec![ruby(0, 1, "じ")]))), (24.0, 31.0, 34.0));

        // Places outside of the text, nothing at all, line breaks and other forms of a letter do no harm.
        for (letters, ruby) in [("字", ruby(0, 9, "じ")), ("字", ruby(0, 1, "")), ("字", ruby(0, 1, "\n")), ("葛\u{E0100}城", ruby(0, 4, "かつらぎし"))] {
            let setting = set(&read(letters, vec![ruby]), 160.0);
            assert_eq!(setting.lines(), [letters.encode_utf16().count() as u32], "{letters:?}");
        }
        gone();
    }

    #[test]
    fn some_languages_begin_on_the_right() {
        assert_eq!(["1. שלום", "«مرحبا»", "산 שלום", "", "(1) Title"].map(|t| is_from_right(&text(t).letters)), [true, true, false, false, false]);
        let place = |t: Text, at: u32| Setting::new(&t, 300.0, &MANNER, &BookFonts::default(), None).unwrap().places(at, at + 1)[0].0;
        let hebrew = || text("שלום עולם.");
        // The first letter stands at the right edge, and the full stop on the left of everything else.
        assert!(place(hebrew(), 0) > 270.0 && place(hebrew(), 9) < place(hebrew(), 8));
        assert!(place(Text { align: Align::Right, ..hebrew() }, 0) > 270.0);
        gone();
    }

    #[test]
    fn numbers_of_notes_stay_in_their_line() {
        let raised = Look { size: 0.65, raised: 1, link: Some(0), ..Look::PLAIN };
        let noted = Text { runs: vec![Run { from: 2, to: 4, look: raised }], ..text("낱말1)은 이렇다") };
        let setting = Setting::new(&noted, 300.0, &MANNER, &BookFonts::default(), None).unwrap();
        assert_eq!(setting.lines(), [9]);
        let place = |from, to| setting.places(from, to)[0];
        let (left, _, width) = place(2, 4);
        assert!(width > 8.0 && width < 20.0 && (place(4, 5).0 - left - width).abs() < 0.1, "{:?}", place(2, 4));
        assert_eq!(setting.letter_at((left + 3.0, 17.0)), Some(2));
        assert_eq!(setting.letter_at((left + width + 5.0, 17.0)), Some(4));
        assert_eq!((setting.letter_at((290.0, 17.0)), setting.letter_at((5.0, 50.0))), (None, None));
        // A line break in such a number must not take the whole paragraph away.
        for sign in ['\n', '\u{85}', '\u{2028}', '\u{2029}'] {
            let broken = Text { runs: vec![Run { from: 2, to: 5, look: raised }], ..text(&format!("낱말1{sign}2은 이렇다")) };
            assert_eq!(Setting::new(&broken, 300.0, &MANNER, &BookFonts::default(), None).unwrap().lines(), [4, 6], "{sign:?}");
        }
        gone();
    }

    /// The fonts that letters are really drawn with, for every place in a text.
    #[implement(IDWriteTextRenderer)]
    struct Spy(Mutex<Vec<(u32, u32, String)>>);

    impl IDWritePixelSnapping_Impl for Spy_Impl {
        fn IsPixelSnappingDisabled(&self, _: *const c_void) -> Result<BOOL> {
            Ok(true.into())
        }

        fn GetCurrentTransform(&self, _: *const c_void, transform: *mut DWRITE_MATRIX) -> Result<()> {
            unsafe { *transform = DWRITE_MATRIX { m11: 1.0, m22: 1.0, ..Default::default() } };
            Ok(())
        }

        fn GetPixelsPerDip(&self, _: *const c_void) -> Result<f32> {
            Ok(1.0)
        }
    }

    impl IDWriteTextRenderer_Impl for Spy_Impl {
        fn DrawGlyphRun(
            &self,
            _: *const c_void,
            _: f32,
            _: f32,
            _: DWRITE_MEASURING_MODE,
            run: *const DWRITE_GLYPH_RUN,
            about: *const DWRITE_GLYPH_RUN_DESCRIPTION,
            _: Ref<IUnknown>,
        ) -> Result<()> {
            unsafe {
                let names = (*run).fontFace.as_ref().unwrap().cast::<IDWriteFontFace3>()?.GetFamilyNames()?;
                let mut name = vec![0; names.GetStringLength(0)? as usize + 1];
                names.GetString(0, &mut name)?;
                // The first glyph of every font is an empty box, for letters that it does not know.
                let glyphs = std::slice::from_raw_parts((*run).glyphIndices, (*run).glyphCount as usize);
                assert!(!glyphs.contains(&0), "{:?}", (*about).textPosition);
                let from = (*about).textPosition;
                self.0.lock().unwrap().push((from, from + (*about).stringLength, String::from_utf16_lossy(&name[..name.len() - 1])));
            }
            Ok(())
        }

        fn DrawUnderline(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Ref<IUnknown>) -> Result<()> {
            Ok(())
        }

        fn DrawStrikethrough(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_STRIKETHROUGH, _: Ref<IUnknown>) -> Result<()> {
            Ok(())
        }

        fn DrawInlineObject(&self, _: *const c_void, _: f32, _: f32, _: Ref<IDWriteInlineObject>, _: BOOL, _: BOOL, _: Ref<IUnknown>) -> Result<()> {
            Ok(())
        }
    }

    /// The name of the font for each letter.
    fn drawn(setting: &Setting, letters: usize) -> Vec<String> {
        let spy: ComObject<Spy> = Spy(Mutex::default()).into();
        unsafe { setting.layout.Draw(None, &spy.to_interface::<IDWriteTextRenderer>(), 0.0, 0.0) }.unwrap();
        let mut names = vec![String::new(); letters];
        for (from, to, name) in spy.0.lock().unwrap().iter() {
            names[*from as usize..*to as usize].fill(name.clone());
        }
        names
    }

    #[test]
    fn letters_are_set_in_the_font_of_the_book() {
        let consolas = EmbeddedFont::read(&crate::gfx::tests::consolas(), usize::MAX).unwrap();
        let book = BookFonts { embedded: vec![consolas], needs_book_font: false };
        let own = Look { font: Some(0), ..Look::PLAIN };
        let manner = Manner { use_book_font: true, ..MANNER };
        let words = "Wind 740 “a”, 산山 – b.";
        let length = words.encode_utf16().count();
        let whole = Text { runs: vec![Run { from: 0, to: length as u32, look: own }], ..text(words) };
        let set = |text: &Text, manner: &Manner, book: &BookFonts| Setting::new(text, 300.0, manner, book, None).unwrap();

        // What the font does not know comes from another one, and nothing is an empty box.
        let setting = set(&whole, &manner, &book);
        let names = drawn(&setting, length);
        for (letter, name) in words.chars().zip(&names) {
            assert_eq!(name == "Consolas", !matches!(letter, '산' | '山'), "{letter:?} {name}");
        }
        assert_eq!((setting.line, setting.lines()), (34.0, vec![length as u32]));
        // Only if it is wanted. A number that leads nowhere does no harm.
        for (manner, book) in [(&MANNER, &book), (&manner, &BookFonts::default())] {
            assert!(drawn(&set(&whole, manner, book), length).iter().all(|name| name != "Consolas"));
        }

        // Next to letters of the usual font. Whatever else belongs to the look stays, and the book goes before other rules.
        let look = Look { bold: true, mono: true, size: 1.2, ..own };
        let part = Text { runs: vec![Run { from: 5, to: 8, look }], ..text(words) };
        let names = drawn(&set(&part, &manner, &book), length);
        assert!((0..length).all(|at| (names[at] == "Consolas") == (5..8).contains(&at)), "{names:?}");

        // Letters that are raised are set by themselves. In this font all of them are equally wide.
        let note = |letters: &str, manner: &Manner| {
            let raised = Look { size: 0.65, raised: 1, ..own };
            set(&Text { runs: vec![Run { from: 1, to: 3, look: raised }], ..text(&format!("산{letters}")) }, manner, &book).places(1, 3)[0].2
        };
        assert!((note("ii", &manner) - note("WW", &manner)).abs() < 0.01 && note("ii", &MANNER) * 2.0 < note("WW", &MANNER));
        gone();
    }

    #[test]
    fn languages_have_letters_of_their_own() {
        assert_eq!(["ko", "", "ja", "zh-Hant-HK", "zh", "en-GB", "한국어"].map(locale), ["ko-kr", "ko-kr", "ja-jp", "zh-tw", "zh-cn", "en-us", "ko-kr"]);
        assert!(MANNER.line(2.0) < 2.0 * MANNER.line(1.0));
        assert_eq!(Manner { scale: 1.5, ..MANNER }.line(1.01) * 1.5 % 1.0, 0.0);
    }

    fn gone() {
        crate::gfx::shutdown();
    }
}
