//! The little of CSS that matters for reading: what stands out, what is centered, indented or hidden. Colors and the height
//! of lines are up to the reader, and so are the fonts, unless a book brings its own. All lengths are in the size of normal
//! letters.

use std::collections::HashMap;
use std::sync::Arc;

use crate::sorting;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    /// As the reader likes it: straight on both sides or only on the left.
    Normal,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Inline,
    Block,
    /// In a list, with something in front.
    Item,
    None,
}

/// What stands before the items of a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    None,
    Dot,
    Number,
    /// Letters and Roman numbers, large or small.
    Letter(bool),
    Roman(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    // Handed down to everything inside.
    pub size: f32,
    pub align: Align,
    /// Of the first line. Negative if all others are indented instead.
    pub indent: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub mono: bool,
    /// A font that comes with the book: which of the families in the sheet. [`Sheet::font_of`] knows the file.
    pub font: Option<u16>,
    /// Spaces and line breaks stay as they are written.
    pub pre: bool,
    /// Lines do not end inside of it.
    pub nowrap: bool,
    /// Lines end between words, but not between the syllables of one.
    pub keep_all: bool,
    pub hidden: bool,
    pub marker: Marker,
    /// 1 for numbers of notes, -1 for those in formulas.
    pub raised: i8,
    /// The lines run from top to bottom in print. Here they do not, and what is beside them there is above and below.
    pub vertical: bool,
    // Only for the element itself.
    pub display: Display,
    /// Stands at the right edge in print, like the numbers of verses.
    pub aside: bool,
    /// Including the space inside of the border: above, right, below, left.
    pub space: [f32; 4],
    pub break_before: bool,
    pub break_after: bool,
    /// Not to be torn from what follows, like a heading.
    pub keep: bool,
    pub width: Option<Extent>,
    pub height: Option<Extent>,
    /// How far a picture stands above the line that the letters stand on, or below it.
    pub shift: Option<f32>,
}

/// How large a picture is to be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Extent {
    Ems(f32),
    /// Of the page, from 0 to 1.
    Part(f32),
}

impl Style {
    pub const PLAIN: Style = Style {
        size: 1.0,
        align: Align::Normal,
        indent: 0.0,
        bold: false,
        italic: false,
        underline: false,
        strike: false,
        mono: false,
        font: None,
        pre: false,
        nowrap: false,
        keep_all: false,
        hidden: false,
        marker: Marker::Dot,
        raised: 0,
        vertical: false,
        display: Display::Inline,
        aside: false,
        space: [0.0; 4],
        break_before: false,
        break_after: false,
        keep: false,
        width: None,
        height: None,
        shift: None,
    };

    /// What an element looks like before any rule applies to it.
    fn handed_down(&self) -> Style {
        let own = Style::PLAIN;
        Style {
            display: own.display,
            aside: false,
            space: own.space,
            break_before: false,
            break_after: false,
            keep: false,
            width: None,
            height: None,
            shift: None,
            ..*self
        }
    }
}

/// What the rules can ask an element about, and what they ask for.
#[derive(Default)]
pub struct Traits {
    pub name: String,
    pub id: String,
    pub classes: Vec<String>,
    /// There is no other element before it inside of the same one.
    pub is_first: bool,
    /// There is none with the same name.
    pub is_first_of_kind: bool,
    /// The element that has ended right before this one.
    pub before: Option<Box<Traits>>,
}

impl Traits {
    /// Whether an element has everything that is asked for here.
    fn fit(&self, element: &Traits) -> bool {
        (self.name.is_empty() || self.name == element.name)
            && (self.id.is_empty() || self.id == element.id)
            && self.is_first <= element.is_first
            && self.is_first_of_kind <= element.is_first_of_kind
            && self.classes.iter().all(|c| element.classes.contains(c))
    }
}

/// What an element that a rule asks for has to do with the one named after it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Relation {
    /// Somewhere around it, or the element itself.
    Around,
    Parent,
    /// Right before it.
    Before,
}

/// How things look without any rules. The headings are smaller than in browsers, because pages are.
const USUAL: &str = "
    html, body, div, p, h1, h2, h3, h4, h5, h6, section, article, aside, header, footer, nav, main, figure, figcaption, blockquote, ul,
    ol, dl, dt, dd, menu, pre, address, center, hr, fieldset, form, details, summary, hgroup, table, caption, tr, td, th { display: block }
    head, script, style, title, template, rp, input, select, button, textarea, audio, video, iframe { display: none }
    li { display: list-item }
    p, dl, table, pre, figure, blockquote, ul, ol, menu, fieldset { margin: 1em 0 }
    blockquote, dd { margin-left: 2em }
    blockquote { margin-right: 2em }
    ul, ol, menu { padding-left: 1.8em; list-style: disc }
    ol { list-style: decimal }
    h1, h2, h3, h4, h5, h6 { font-weight: bold; page-break-after: avoid }
    h1 { font-size: 1.6em; margin: 0.7em 0 }
    h2 { font-size: 1.4em; margin: 0.8em 0 }
    h3 { font-size: 1.2em; margin: 1em 0 }
    h4 { font-size: 1.1em; margin: 1.1em 0 }
    h5, h6 { margin: 1.2em 0 }
    b, strong, th, dt { font-weight: bold }
    i, em, cite, dfn, var { font-style: italic }
    u, ins { text-decoration: underline }
    s, strike, del { text-decoration: line-through }
    small, figcaption, caption { font-size: 0.85em }
    big { font-size: 1.2em }
    rt { font-size: 0.6em }
    sup { vertical-align: super; font-size: 0.65em }
    sub { vertical-align: sub; font-size: 0.65em }
    center, th, caption, figcaption { text-align: center }
    pre, code, kbd, samp, tt { font-family: monospace }
    pre { white-space: pre; font-size: 0.85em }
    hr { margin: 1.2em 0 }
";

/// All rules that apply to the text of one document.
pub struct Sheet {
    rules: Rules<Change>,
    /// The fonts that come with the book, by the names of their families.
    families: HashMap<String, u16>,
    /// The files of each family: the usual one, the bold one, the one in italics, and the one that is both.
    files: Vec<[Option<u16>; 4]>,
}

/// What a style sheet has besides rules that change something.
pub struct Extras {
    pub fonts: Vec<FontFace>,
    /// How many rules there are that make letters vanish.
    pub vanishing: usize,
}

/// A font that comes with a book, as "@font-face" describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct FontFace {
    /// In the form that [`family_name`] gives it.
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    /// Where it is, seen from the style sheet. What can be read best comes first, and one of them is enough.
    pub sources: Vec<String>,
}

/// Rules that ask for changes of the kind `T`. Those for text are not the same as those for drawings.
pub struct Rules<T> {
    rules: Vec<Rule<T>>,
    /// Rules by what they ask of the element itself, so that not every rule has to be looked at.
    by_id: HashMap<String, Vec<usize>>,
    by_class: HashMap<String, Vec<usize>>,
    by_name: HashMap<String, Vec<usize>>,
    for_all: Vec<usize>,
    meaning: Meaning<T>,
    /// Fonts are no rules, but they stand among them.
    fonts: Vec<FontFace>,
}

/// Says what has to be changed for a name and its value.
type Meaning<T> = fn(&str, &str, &mut dyn FnMut(T));

struct Rule<T> {
    /// The element itself comes last, those around it before.
    selector: Vec<(Traits, Relation)>,
    weight: u32,
    settings: Arc<Vec<Setting<T>>>,
}

struct Setting<T> {
    change: T,
    important: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Change {
    Size(Length),
    Align(Align),
    Indent(Length),
    Bold(bool),
    Italic(bool),
    Lines { under: bool, through: bool },
    Mono(bool),
    /// The first of these families that comes with the book.
    Family(Arc<[String]>),
    Pre(bool),
    NoWrap(bool),
    KeepAll(bool),
    Hidden(bool),
    Marker(Marker),
    Raised(i8),
    Vertical(bool),
    Display(Display),
    Aside(bool),
    Margin(usize, Length),
    Padding(usize, Length),
    BreakBefore(bool),
    BreakAfter(bool),
    Keep(bool),
    Width(Option<Length>),
    Height(Option<Length>),
    Shift(Length),
    /// The same for elements that are moved away from where they would be. All others stand somewhere else on the page.
    Move(Length),
    Movable(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Length {
    /// In the size of the letters of the element itself.
    Own(f32),
    /// In the size of normal letters.
    Normal(f32),
    /// Of what is around it.
    Part(f32),
}

/// Pages have many widths, but lengths that depend on them are small.
const USUAL_WIDTH: f32 = 30.0;

/// Whatever a book says goes before what is usual.
const OF_BOOKS: u32 = 1 << 24;

/// Nobody writes more rules than that, and every one of them has to be compared with the elements of a book.
const MOST_RULES: usize = 20_000;

/// No book needs more fonts than that either.
const MOST_FONTS: usize = 1000;

/// Rules for screens inside of rules for screens. More of them would only be there to do harm.
const DEEPEST: usize = 16;

impl Length {
    fn in_ems(self, size: f32) -> f32 {
        match self {
            Length::Own(n) => n * size,
            Length::Normal(n) => n,
            Length::Part(n) => n * USUAL_WIDTH,
        }
    }

    fn is_negative(self) -> bool {
        let (Length::Own(n) | Length::Normal(n) | Length::Part(n)) = self;
        n < 0.0
    }

    fn extent(self, size: f32) -> Extent {
        match self {
            Length::Part(n) => Extent::Part(n),
            other => Extent::Ems(other.in_ems(size)),
        }
    }
}

impl<T: Clone> Rules<T> {
    pub fn new(meaning: Meaning<T>) -> Rules<T> {
        Rules { rules: Vec::new(), by_id: HashMap::new(), by_class: HashMap::new(), by_name: HashMap::new(), for_all: Vec::new(), meaning, fonts: Vec::new() }
    }

    /// Adds the rules of a book. Later ones win over earlier ones.
    pub fn add(&mut self, css: &str) {
        self.read(&without_comments(css), OF_BOOKS, 0);
    }

    fn read(&mut self, css: &str, base: u32, depth: usize) {
        if depth >= DEEPEST {
            return;
        }
        let mut rest = css;
        while let Some(at) = rest.find(['{', ';', '}']).filter(|_| self.rules.len() < MOST_RULES) {
            let (head, after) = (rest[..at].trim(), &rest[at + 1..]);
            if !rest[at..].starts_with('{') {
                // "@import" and the like, or one bracket too many.
                rest = after;
                continue;
            }
            let end = end_of_block(after);
            let block = &after[..end];
            rest = after.get(end + 1..).unwrap_or("");
            if let Some(kind) = head.strip_prefix('@') {
                let is_here = |media: &str| matches!(media.trim(), "all" | "screen" | "only screen" | "not print" | "not speech" | "not amzn-mobi");
                if kind.strip_prefix("media").is_some_and(|all| all.split(',').any(is_here)) {
                    self.read(block, base, depth + 1);
                } else if kind.eq_ignore_ascii_case("font-face") && self.fonts.len() < MOST_FONTS {
                    self.fonts.extend(font_face(block));
                }
                continue;
            }
            let settings = Arc::new(settings(block, self.meaning));
            if settings.is_empty() {
                continue;
            }
            let room = MOST_RULES - self.rules.len();
            for selector in head.split(',').filter_map(selector).take(room) {
                self.insert(selector, base, settings.clone());
            }
        }
    }

    fn insert(&mut self, selector: Vec<(Traits, Relation)>, base: u32, settings: Arc<Vec<Setting<T>>>) {
        let count = |of: fn(&Traits) -> usize| selector.iter().map(|(wanted, _)| of(wanted)).sum::<usize>().min(255) as u32;
        let (ids, names) = (count(|t| !t.id.is_empty() as usize), count(|t| !t.name.is_empty() as usize));
        let weight = base | ids << 16 | count(|t| t.classes.len() + t.is_first as usize + t.is_first_of_kind as usize) << 8 | names;
        let index = self.rules.len();
        let own = &selector.last().unwrap().0;
        let place = if !own.id.is_empty() {
            self.by_id.entry(own.id.clone()).or_default()
        } else if let Some(class) = own.classes.first() {
            self.by_class.entry(class.clone()).or_default()
        } else if !own.name.is_empty() {
            self.by_name.entry(own.name.clone()).or_default()
        } else {
            &mut self.for_all
        };
        place.push(index);
        self.rules.push(Rule { selector, weight, settings });
    }

    /// Everything that is to be changed about the last element in `way`, which starts at the outermost one, and whether it
    /// is the book that says so. Whatever counts most comes last. `written` is what the element says about itself.
    pub fn changes(&self, way: &[Traits], written: Option<&str>) -> Vec<(T, bool)> {
        let (own, around) = way.split_last().unwrap();
        let mut found: Vec<usize> = self.for_all.clone();
        found.extend(self.by_name.get(&own.name).into_iter().flatten());
        found.extend(own.classes.iter().filter_map(|c| self.by_class.get(c)).flatten());
        found.extend(self.by_id.get(&own.id).into_iter().flatten());
        found.retain(|rule| look_for(&self.rules[*rule].selector, own, around) == Found::Yes);
        // There are never more than fit, see [`MOST_RULES`].
        let mut found: Vec<(u32, u32)> = found.into_iter().map(|rule| (self.rules[rule].weight, rule as u32)).collect();
        found.sort_unstable();
        found.dedup();
        let written = written.map(|block| settings(block, self.meaning)).unwrap_or_default();
        // Together with whether it is the book that says so.
        let of_rule = |(_, rule): &(u32, u32)| {
            let rule = &self.rules[*rule as usize];
            rule.settings.iter().map(move |s| (s, rule.weight >= OF_BOOKS))
        };
        let all = || found.iter().flat_map(of_rule).chain(written.iter().map(|s| (s, true)));
        let changes = all().filter(|(s, _)| !s.important).chain(all().filter(|(s, _)| s.important));
        changes.map(|(s, by_book)| (s.change.clone(), by_book)).collect()
    }
}

impl Default for Sheet {
    fn default() -> Sheet {
        let mut rules = Rules::new(changes);
        rules.read(USUAL, 0, 0);
        Sheet { rules, families: HashMap::new(), files: Vec::new() }
    }
}

impl Sheet {
    /// Whoever adds a style sheet has to find the files of its fonts and hand them over with [`Sheet::add_font`].
    pub fn add(&mut self, css: &str) -> Extras {
        let before = self.rules.rules.len();
        self.rules.add(css);
        let nothing = |length: &Length| matches!(length, Length::Own(n) | Length::Normal(n) | Length::Part(n) if *n == 0.0);
        let vanishes = |rule: &&Rule<Change>| rule.settings.iter().any(|s| matches!(&s.change, Change::Size(size) if nothing(size)));
        let vanishing = self.rules.rules[before..].iter().filter(vanishes).count();
        Extras { fonts: std::mem::take(&mut self.rules.fonts), vanishing }
    }

    /// From now on, `file` stands for this font. Has to be known before the first style is asked for.
    pub fn add_font(&mut self, face: &FontFace, file: u16) {
        let next = self.files.len();
        if !self.families.contains_key(&face.family) && next < MOST_FONTS {
            self.families.insert(face.family.clone(), next as u16);
            self.files.push([None; 4]);
        }
        if let Some(family) = self.families.get(&face.family) {
            // Of two that are for the same letters, the last one wins.
            self.files[*family as usize][face.bold as usize + 2 * face.italic as usize] = Some(file);
        }
    }

    /// The file with the letters for a style. If there is none that is bold or in italics, DirectWrite has to bend the usual
    /// ones.
    pub fn font_of(&self, style: &Style) -> Option<u16> {
        let files = self.files.get(style.font? as usize)?;
        let (bold, italic) = (style.bold as usize, 2 * style.italic as usize);
        [bold + italic, bold, italic, 0, 1, 2, 3].iter().find_map(|kind| files[*kind])
    }

    /// The look of the last element in `way`.
    pub fn style(&self, way: &[Traits], written: Option<&str>, parent: &Style) -> Style {
        let changes = self.rules.changes(way, written);
        let mut style = parent.handed_down();
        // Other lengths depend on the size, and the sides on how the lines run.
        for (change, _) in &changes {
            match change {
                Change::Size(Length::Own(n) | Length::Part(n)) => style.size = n * parent.size,
                Change::Size(Length::Normal(n)) => style.size = *n,
                Change::Vertical(on) => style.vertical = *on,
                _ => {}
            }
        }
        // Up in print is where the lines begin, and that is on the left here. All other sides follow.
        let turned = |side: usize, by_book: bool| if style.vertical && by_book { (side + 3) % 4 } else { side };
        // Text without a size is there for machines.
        style.hidden |= style.size < 0.05;
        style.size = style.size.clamp(0.3, 6.0);
        let (mut margin, mut padding) = ([0.0; 4], [0.0; 4]);
        let (mut moved, mut is_movable) = (None, false);
        // Less than that only corrects something.
        let raised = |by: f32| if by.abs() < 0.15 * style.size { 0 } else { by.signum() as i8 };
        for (change, by_book) in changes {
            let ems = |length: Length| length.in_ems(style.size);
            match change {
                Change::Size(_) | Change::Vertical(_) => {}
                Change::Align(align) => style.align = align,
                Change::Indent(length) => style.indent = ems(length).clamp(-10.0, 10.0),
                Change::Bold(on) => style.bold = on,
                Change::Italic(on) => style.italic = on,
                Change::Lines { under, through } => (style.underline, style.strike) = (under, through),
                Change::Mono(on) => style.mono = on,
                Change::Family(names) => style.font = names.iter().find_map(|name| self.families.get(name)).copied(),
                Change::Pre(on) => style.pre = on,
                Change::NoWrap(on) => style.nowrap = on,
                Change::KeepAll(on) => style.keep_all = on,
                Change::Hidden(on) => style.hidden = on,
                Change::Marker(marker) => style.marker = marker,
                Change::Raised(by) => style.raised = by,
                Change::Display(display) => style.display = display,
                Change::Aside(on) => style.aside = on,
                Change::Margin(side, length) => margin[turned(side, by_book)] = ems(length),
                Change::Padding(side, length) => padding[turned(side, by_book)] = ems(length).max(0.0),
                Change::BreakBefore(on) => style.break_before = on,
                Change::BreakAfter(on) => style.break_after = on,
                Change::Keep(on) => style.keep = on,
                Change::Width(length) => style.width = length.map(|l| l.extent(style.size)),
                Change::Height(length) => style.height = length.map(|l| l.extent(style.size)),
                Change::Shift(length) => (style.shift, style.raised) = (Some(ems(length)), raised(ems(length))),
                Change::Move(length) => moved = Some(raised(ems(length))),
                Change::Movable(on) => is_movable = on,
            }
        }
        style.raised = moved.filter(|_| is_movable).unwrap_or(style.raised);
        style.space = std::array::from_fn(|side| margin[side] + padding[side]);
        style
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Found {
    Yes,
    No,
    /// Not even an element further out could be the right one. Without that, long rules would take for ever.
    Never,
}

/// Whether an element and those around it are what a rule asks for.
fn look_for(selector: &[(Traits, Relation)], element: &Traits, around: &[Traits]) -> Found {
    let Some(((wanted, _), rest)) = selector.split_last() else { return Found::Yes };
    if !wanted.fit(element) {
        return Found::No;
    }
    match rest.last().map(|(_, relation)| *relation) {
        None => Found::Yes,
        Some(Relation::Parent) => around.split_last().map_or(Found::Never, |(parent, outer)| look_for(rest, parent, outer)),
        Some(Relation::Before) => element.before.as_ref().map_or(Found::No, |before| look_for(rest, before, around)),
        Some(Relation::Around) => {
            let mut outer = (0..around.len()).rev().map(|n| look_for(rest, &around[n], &around[..n]));
            outer.find(|found| *found != Found::No).unwrap_or(Found::Never)
        }
    }
}

/// The files that a style sheet wants to have read before itself.
pub fn imports(css: &str) -> Vec<String> {
    without_comments(css)
        .split(';')
        .filter_map(|part| part.trim_start().strip_prefix("@import").map(str::to_string))
        .filter_map(|part| {
            let part = part.trim_start();
            let part = part.strip_prefix("url(").unwrap_or(part).trim_start();
            let quote = part.chars().next().filter(|c| matches!(c, '"' | '\''));
            let name = match quote {
                Some(quote) => part[1..].split(quote).next(),
                None => part.split([')', ' ']).next(),
            };
            name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
        })
        .collect()
}

/// What a block after "@font-face" says. `None` if it lacks a name, or if there is no file that could be read.
fn font_face(block: &str) -> Option<FontFace> {
    let (mut family, mut bold, mut italic, mut sources) = (None, false, false, Vec::new());
    for line in split_plain(block, ';') {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        let first = value.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
        match name.trim().to_ascii_lowercase().as_str() {
            "font-family" => family = Some(family_name(value)).filter(|name| !name.is_empty()),
            // Of a font for many weights, the first number is the least of them.
            "font-weight" => bold = first == "bold" || first.parse::<u32>().is_ok_and(|weight| weight >= 600),
            "font-style" => italic = matches!(first.as_str(), "italic" | "oblique"),
            "src" => sources.extend(split_plain(value, ',').into_iter().filter_map(address)),
            _ => {}
        }
    }
    sources.retain(|source| ease(source).is_some());
    sorting::sort_by_key(&mut sources, |source| ease(source));
    family.filter(|_| !sources.is_empty()).map(|family| FontFace { family, bold, italic, sources })
}

/// How well a font can be read, going by its name. Less is better, and there is no use in trying the others.
fn ease(source: &str) -> Option<u8> {
    let path = source.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase();
    if path.is_empty() || path.starts_with("data:") {
        return None;
    }
    match path.rsplit_once('.').map(|(_, ending)| ending) {
        Some("ttf" | "otf" | "ttc" | "otc") => Some(0),
        Some("woff2") => Some(1),
        Some("woff") => Some(2),
        Some("eot" | "svg" | "svgz") => None,
        _ => Some(3),
    }
}

/// What stands in "url(…)", with or without quotes around it.
fn address(text: &str) -> Option<String> {
    let at = text.to_ascii_lowercase().find("url(")? + 4;
    let text = text[at..].trim_start();
    let address = match text.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        Some(quote) => text[1..].split(quote).next()?,
        None => text.split(')').next()?,
    };
    Some(address.trim().to_string())
}

/// The names of fonts in the order in which they are wanted.
fn families(value: &str) -> Arc<[String]> {
    split_plain(value, ',').into_iter().map(family_name).filter(|name| !name.is_empty()).collect()
}

/// Capitals, quotes and the number of spaces make no difference.
fn family_name(text: &str) -> String {
    let text = text.trim();
    let inside = ['"', '\''].iter().find_map(|quote| text.strip_prefix(*quote).map(|rest| rest.strip_suffix(*quote).unwrap_or(rest)));
    inside.unwrap_or(text).split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Cuts a text at every `sign` that is neither in quotes nor in brackets.
fn split_plain(text: &str, sign: char) -> Vec<&str> {
    let (mut parts, mut from, mut quote, mut depth) = (Vec::new(), 0, None, 0usize);
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (Some(open), _) => quote = (c != open).then_some(open),
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, _) if c == sign && depth == 0 => {
                parts.push(&text[from..at]);
                from = at + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[from..]);
    parts
}

fn without_comments(css: &str) -> String {
    let mut result = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(at) = rest.find("/*") {
        result.push_str(&rest[..at]);
        rest = rest[at + 2..].split_once("*/").map_or("", |(_, after)| after);
    }
    result.push_str(rest);
    // Left over from the days when browsers did not know style sheets.
    result.replace("<!--", "").replace("-->", "")
}

/// Where the bracket is that closes a block. There may be blocks inside.
fn end_of_block(text: &str) -> usize {
    let mut depth = 0;
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' if depth == 0 => return at,
            b'}' => depth -= 1,
            _ => {}
        }
    }
    text.len()
}

/// `None` for everything that depends on more than names, classes and what comes before the element or is around it.
fn selector(text: &str) -> Option<Vec<(Traits, Relation)>> {
    if text.contains(['[', '(', '~', '\\']) {
        return None;
    }
    let mut parts: Vec<(Traits, Relation)> = Vec::new();
    for word in text.replace('>', " > ").replace('+', " + ").split_whitespace() {
        match word {
            ">" => parts.last_mut()?.1 = Relation::Parent,
            "+" => parts.last_mut()?.1 = Relation::Before,
            word => parts.push((traits(word)?, Relation::Around)),
        }
    }
    // Something has to follow such a sign.
    let is_whole = parts.last()?.1 == Relation::Around;
    is_whole.then_some(parts)
}

/// "p.quote#first:first-child"
fn traits(text: &str) -> Option<Traits> {
    let mut result = Traits::default();
    let mut rest = text;
    while !rest.is_empty() {
        let kind = rest.chars().next().filter(|c| matches!(c, '.' | '#' | ':'));
        let word = if kind.is_some() { &rest[1..] } else { rest };
        let end = word.find(['.', '#', ':']).unwrap_or(word.len());
        let (name, after) = word.split_at(end);
        if name.is_empty() {
            return None;
        }
        match kind {
            Some('.') => result.classes.push(name.to_string()),
            Some('#') => result.id = name.to_string(),
            Some(_) => match name {
                "first-child" => result.is_first = true,
                "first-of-type" => result.is_first_of_kind = true,
                // The state of links, single letters and so on.
                _ => return None,
            },
            None if name != "*" => result.name = name.rsplit('|').next().unwrap_or_default().to_ascii_lowercase(),
            None => {}
        }
        rest = after;
    }
    Some(result)
}

fn settings<T>(block: &str, meaning: Meaning<T>) -> Vec<Setting<T>> {
    let mut all = Vec::new();
    for line in block.split(';') {
        let Some((name, value)) = line.split_once(':') else { continue };
        let (value, mark) = value.split_once('!').unwrap_or((value, ""));
        let (value, important) = (value.trim(), mark.trim().eq_ignore_ascii_case("important"));
        if ["inherit", "initial", "unset", "revert"].iter().any(|word| value.eq_ignore_ascii_case(word)) {
            continue;
        }
        let mut add = |change| all.push(Setting { change, important });
        meaning(&name.trim().to_ascii_lowercase(), value, &mut add);
    }
    all
}

fn changes(name: &str, value: &str, add: &mut dyn FnMut(Change)) {
    let value = value.to_ascii_lowercase();
    let value = value.as_str();
    let first = value.split_whitespace().next().unwrap_or_default();
    let sides = |kind: fn(usize, Length) -> Change, add: &mut dyn FnMut(Change)| {
        // Without a number, the space is shared out on both sides, and there is nothing to share here.
        let all: Vec<Length> = value.split_whitespace().map(|word| length(word).unwrap_or(Length::Normal(0.0))).collect();
        let pick = |order: [usize; 4]| order.map(|i| all[i]);
        let four = match all.len() {
            1 => pick([0, 0, 0, 0]),
            2 => pick([0, 1, 0, 1]),
            3 => pick([0, 1, 2, 1]),
            4 => pick([0, 1, 2, 3]),
            _ => return,
        };
        four.into_iter().enumerate().for_each(|(side, length)| add(kind(side, length)));
    };
    let side = |name: &str| ["top", "right", "bottom", "left"].iter().position(|s| *s == name);
    match name {
        "font-size" => {
            if let Some(size) = font_size(first) {
                add(Change::Size(size));
            }
        }
        "text-align" => match first {
            "center" | "-webkit-center" => add(Change::Align(Align::Center)),
            "right" | "end" => add(Change::Align(Align::Right)),
            "left" | "start" | "justify" => add(Change::Align(Align::Normal)),
            _ => {}
        },
        "text-indent" => {
            if let Some(length) = length(first) {
                add(Change::Indent(length));
            }
        }
        "font-weight" => match first {
            "bold" | "bolder" => add(Change::Bold(true)),
            "normal" | "lighter" => add(Change::Bold(false)),
            number => {
                if let Ok(weight) = number.parse::<u32>() {
                    add(Change::Bold(weight >= 600));
                }
            }
        },
        "font-style" => match first {
            "italic" | "oblique" => add(Change::Italic(true)),
            "normal" => add(Change::Italic(false)),
            _ => {}
        },
        "font" => {
            let mut rest = value;
            while let Some(word) = rest.split_whitespace().next() {
                rest = rest.trim_start()[word.len()..].trim_start();
                match word {
                    "bold" | "bolder" | "600" | "700" | "800" | "900" => add(Change::Bold(true)),
                    "italic" | "oblique" => add(Change::Italic(true)),
                    word if word.starts_with(|c: char| c.is_ascii_digit() || c == '.') => {
                        // The size is the last thing before the name of the font. A line height may cling to it.
                        if let Some(size) = font_size(word.split('/').next().unwrap_or(word)).filter(|s| *s != Length::Normal(0.0)) {
                            add(Change::Size(size));
                        }
                        add(Change::Family(families(rest)));
                        break;
                    }
                    _ => {}
                }
            }
        }
        "font-family" => {
            let family = value.split(',').next().unwrap_or_default();
            add(Change::Mono(["mono", "courier", "consolas", "menlo"].iter().any(|word| family.contains(word))));
            add(Change::Family(families(value)));
        }
        "text-decoration" | "text-decoration-line" => {
            add(Change::Lines { under: value.contains("underline"), through: value.contains("line-through") });
        }
        // Books come with values that only one browser has ever known. Those mean nothing.
        "white-space" => {
            let is_pre = matches!(first, "pre" | "pre-wrap" | "pre-line" | "break-spaces");
            if is_pre || matches!(first, "normal" | "nowrap") {
                add(Change::Pre(is_pre));
                add(Change::NoWrap(first == "nowrap"));
            }
        }
        "word-break" => match first {
            "keep-all" => add(Change::KeepAll(true)),
            "normal" | "break-all" | "break-word" => add(Change::KeepAll(false)),
            _ => {}
        },
        "visibility" => match first {
            "hidden" | "collapse" => add(Change::Hidden(true)),
            "visible" => add(Change::Hidden(false)),
            _ => {}
        },
        "writing-mode" | "-epub-writing-mode" | "-webkit-writing-mode" | "-ms-writing-mode" => {
            add(Change::Vertical(first.starts_with("vertical") || first.starts_with("tb")));
        }
        "float" => add(Change::Aside(first == "right")),
        "vertical-align" => match first {
            "super" | "text-top" => add(Change::Raised(1)),
            "sub" | "text-bottom" => add(Change::Raised(-1)),
            "baseline" => add(Change::Raised(0)),
            word => {
                if let Some(length @ (Length::Own(_) | Length::Normal(_))) = length(word) {
                    add(Change::Shift(length));
                }
            }
        },
        "position" => add(Change::Movable(first == "relative")),
        "top" | "bottom" => match length(first) {
            Some(Length::Own(n)) => add(Change::Move(Length::Own(if name == "top" { -n } else { n }))),
            Some(Length::Normal(n)) => add(Change::Move(Length::Normal(if name == "top" { -n } else { n }))),
            _ => {}
        },
        "list-style" | "list-style-type" => {
            let marker = value.split_whitespace().find_map(|word| {
                Some(match word {
                    "none" => Marker::None,
                    "disc" | "circle" | "square" => Marker::Dot,
                    "decimal" | "decimal-leading-zero" => Marker::Number,
                    "lower-alpha" | "lower-latin" => Marker::Letter(false),
                    "upper-alpha" | "upper-latin" => Marker::Letter(true),
                    "lower-roman" => Marker::Roman(false),
                    "upper-roman" => Marker::Roman(true),
                    _ => return None,
                })
            });
            if let Some(marker) = marker {
                add(Change::Marker(marker));
            }
        }
        "display" => add(Change::Display(match first {
            "none" => Display::None,
            "inline" | "inline-block" | "inline-flex" | "inline-grid" | "inline-table" | "ruby" | "ruby-text" | "contents" => Display::Inline,
            "list-item" => Display::Item,
            "block" | "flow-root" | "flex" | "grid" | "-webkit-box" | "-webkit-flex" => Display::Block,
            word if word.starts_with("table") => Display::Block,
            _ => return,
        })),
        "page-break-before" | "break-before" | "-webkit-column-break-before" => add(Change::BreakBefore(is_page(first))),
        "page-break-after" | "break-after" | "-webkit-column-break-after" => {
            add(Change::BreakAfter(is_page(first)));
            add(Change::Keep(first.starts_with("avoid")));
        }
        // Less than nothing means nothing, but everything that is not a length means "auto".
        "width" | "height" if length(first).is_some_and(Length::is_negative) => {}
        "width" => add(Change::Width(length(first))),
        "height" => add(Change::Height(length(first))),
        "margin" => sides(Change::Margin, add),
        "padding" => sides(Change::Padding, add),
        "margin-inline-start" => changes("margin-left", value, add),
        "padding-inline-start" => changes("padding-left", value, add),
        _ => {
            let kind: fn(usize, Length) -> Change = if name.starts_with("margin-") { Change::Margin } else { Change::Padding };
            let side = name.strip_prefix("margin-").or(name.strip_prefix("padding-")).and_then(side);
            if let Some(side) = side {
                add(kind(side, length(first).unwrap_or(Length::Normal(0.0))));
            }
        }
    }
}

fn is_page(word: &str) -> bool {
    matches!(word, "always" | "page" | "left" | "right" | "recto" | "verso" | "all")
}

fn font_size(word: &str) -> Option<Length> {
    Some(match word {
        "xx-small" => Length::Normal(0.6),
        "x-small" => Length::Normal(0.7),
        "small" => Length::Normal(0.85),
        "medium" => Length::Normal(1.0),
        "large" => Length::Normal(1.15),
        "x-large" => Length::Normal(1.4),
        "xx-large" | "xxx-large" => Length::Normal(1.8),
        "smaller" => Length::Own(0.83),
        "larger" => Length::Own(1.2),
        _ => length(word)?,
    })
}

/// The size of a picture as its tag gives it: "300", "50%".
pub fn extent(value: &str, letters: f32) -> Option<Extent> {
    length(value.trim()).filter(|l| !l.is_negative()).map(|l| l.extent(letters))
}

/// The pixels of a normal letter.
pub const PIXELS: f32 = 16.0;

/// A length in pixels, next to letters of this size. `None` if it depends on what is around.
pub fn pixels(value: &str, letters: f32) -> Option<f32> {
    match length(value.trim())? {
        Length::Own(n) => Some(n * letters),
        Length::Normal(n) => Some(n * PIXELS),
        Length::Part(_) => None,
    }
}

/// The size of letters in pixels. `around` is that of the letters around them.
pub fn letter_pixels(value: &str, around: f32) -> Option<f32> {
    Some(match font_size(&value.trim().to_ascii_lowercase())? {
        Length::Own(n) | Length::Part(n) => n * around,
        Length::Normal(n) => n * PIXELS,
    })
}

fn length(word: &str) -> Option<Length> {
    let end = word.find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-' | '+')).unwrap_or(word.len());
    let number: f32 = word[..end].parse().ok().filter(|n: &f32| n.is_finite())?;
    Some(match &word[end..] {
        "em" => Length::Own(number),
        "ex" | "ch" => Length::Own(number * 0.5),
        "rem" | "pc" => Length::Normal(number),
        "%" => Length::Part(number / 100.0),
        "px" | "" => Length::Normal(number / 16.0),
        "pt" => Length::Normal(number / 12.0),
        "in" => Length::Normal(number * 6.0),
        "cm" => Length::Normal(number * 2.36),
        "mm" => Length::Normal(number * 0.236),
        "vw" | "vh" | "vmin" | "vmax" => Length::Part(number / 100.0),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "div#a.b" and so on, from the outside to the inside. "h1+p" stands right behind another element.
    fn way(elements: &[&str]) -> Vec<Traits> {
        let one = |text: &&str| {
            let (before, own) = text.split_once('+').map_or((None, *text), |(before, own)| (Some(before), own));
            Traits { before: before.map(|b| Box::new(traits(b).unwrap())), ..traits(own).unwrap() }
        };
        elements.iter().map(one).collect()
    }

    fn styled(css: &str, elements: &[&str], written: Option<&str>) -> Style {
        let mut sheet = Sheet::default();
        sheet.add(css);
        let way = way(elements);
        (1..=way.len()).fold(Style::PLAIN, |parent, n| sheet.style(&way[..n], written.filter(|_| n == way.len()), &parent))
    }

    #[test]
    fn the_most_exact_rule_wins() {
        let css = "p { text-align: center } .right { text-align: right } #left { text-align: left } div p.x { text-indent: 2em } p { text-indent: 1em }";
        assert_eq!(styled(css, &["body", "p"], None).align, Align::Center);
        assert_eq!(styled(css, &["body", "p.right"], None).align, Align::Right);
        assert_eq!(styled(css, &["body", "p#left.right"], None).align, Align::Normal);
        assert_eq!(styled(css, &["body", "div", "p.x"], None).indent, 2.0);
        assert_eq!(styled(css, &["body", "p.x"], None).indent, 1.0);
        assert_eq!(styled(css, &["body", "p.x"], Some("text-indent: 0; color: red")).indent, 0.0);
        assert_eq!(styled("p { text-indent: 1em !important }", &["p"], Some("text-indent: 0")).indent, 1.0);
        // Even the weakest rule of a book goes before what is usual.
        assert_eq!(styled("* { margin: 0 }", &["p"], None).space, [0.0; 4]);
        assert_eq!(styled("", &["p"], None).space, [1.0, 0.0, 1.0, 0.0]);
    }

    #[test]
    fn rules_know_what_is_around() {
        let css = "p { text-indent: 1em } h1 + p, p:first-child { text-indent: 0 } body > div { margin-left: 2em } \
                   .a > p+p { text-align: center } td:first-of-type { font-weight: bold } p + p + p, > p, p + { text-align: right }";
        let style = |way: &[&str]| styled(css, way, None);
        let ways: [&[&str]; 4] = [&["body", "p"], &["body", "h1+p"], &["body", "p+p"], &["div", "p:first-child"]];
        assert_eq!(ways.map(|way| style(way).indent), [1.0, 0.0, 1.0, 0.0]);
        assert_eq!([style(&["body", "div"]).space[3], style(&["body", "div", "div"]).space[3]], [2.0, 0.0]);
        let ways: [&[&str]; 4] = [&["body", "div.a", "p+p"], &["div.a", "h1+p"], &["div", "p+p"], &["div.a", "div", "p+p"]];
        assert_eq!(ways.map(|way| style(way).align), [Align::Center, Align::Normal, Align::Normal, Align::Normal]);
        assert!(style(&["tr", "td:first-of-type"]).bold && !style(&["tr", "td"]).bold);
        // A rule that fits almost everywhere is given up in time.
        let long = format!("x {} b {{ font-style: italic }}", "div ".repeat(40));
        let way: Vec<&str> = std::iter::repeat_n("div", 140).chain(["b"]).collect();
        assert!(!styled(&long, &way, None).italic && styled(&long, &[&["x"], &way[..]].concat(), None).italic);
    }

    #[test]
    fn vertical_text_turns_the_page() {
        let css = "html { -epub-writing-mode: vertical-rl } .a { margin: 1em 2em 3em 4em } .b { writing-mode: horizontal-tb; margin-top: 1em }";
        assert_eq!(styled(css, &["html", "div.a"], None).space, [2.0, 3.0, 4.0, 1.0]);
        assert_eq!(styled(css, &["html", "div.b"], None).space, [1.0, 0.0, 0.0, 0.0]);
        // What is usual goes for all directions.
        assert_eq!(styled(css, &["html", "p"], None).space, [1.0, 0.0, 1.0, 0.0]);
    }

    #[test]
    fn unknown_values_mean_nothing() {
        assert!(styled("pre { white-space: pre-wrap; white-space: -moz-pre-wrap !important }", &["pre"], None).pre);
        assert_eq!(styled("p { display: none; display: oeb-page-head }", &["p"], None).display, Display::None);
        assert!(styled("p { font-style: italic } b { font-style: inherit }", &["p", "b"], None).italic);
        assert!(styled("@media not amzn-mobi { p { font-style: italic } } @media print, amzn-kf8 { p { font-weight: bold } }", &["p"], None).italic);
        assert!(styled("span { float: right }", &["p", "span"], None).aside && !styled("p { float: right }", &["p", "span"], None).aside);
    }

    #[test]
    fn some_words_stay_in_one_line() {
        let css = "body { word-break: keep-all } b { white-space: nowrap } .n { white-space: normal; word-break: normal } .l { white-space: pre-line } \
                   .p { white-space: pre } .a { word-break: break-all } .x { white-space: -moz-nowrap; word-break: loose }";
        let kept = |way: &[&str]| {
            let style = styled(css, way, None);
            (style.nowrap, style.keep_all, style.pre)
        };
        assert_eq!([kept(&["p"]), kept(&["body", "p"]), kept(&["body", "b", "i"])], [(false, false, false), (false, true, false), (true, true, false)]);
        // What is unknown changes nothing.
        assert_eq!([kept(&["body", "b", "i.x"]), kept(&["body", "b", "i.n"])], [(true, true, false), (false, false, false)]);
        assert_eq!([kept(&["b", "i.l"]), kept(&["b", "i.p"]), kept(&["pre", "b"])], [(false, false, true), (false, false, true), (true, false, false)]);
        assert_eq!(kept(&["body", "b.a"]), (true, false, false));
    }

    #[test]
    fn looks_are_handed_down() {
        let css = "body { font-size: 0.8em } .big { font-size: 200% } span { font-weight: bold }";
        let style = styled(css, &["body", "p.big", "span"], None);
        assert_eq!((style.size, style.bold, style.space), (1.6, true, [0.0; 4]));
        assert_eq!(styled("div { margin: 1em 2em; font-size: 2em }", &["div"], None).space, [2.0, 4.0, 2.0, 4.0]);
        assert_eq!(styled("div { margin: 1px 16px 32px } div { padding-left: 12pt }", &["div"], None).space, [0.0625, 1.0, 2.0, 2.0]);
        assert_eq!(styled("div { margin: 0 auto }", &["div"], None).space, [0.0; 4]);
        assert!(styled("span { font-size: 0 }", &["p", "span"], None).hidden);
        assert!(styled("", &["ol", "li"], None).marker == Marker::Number && styled("ol { list-style: none inside }", &["ol", "li"], None).marker == Marker::None);
    }

    #[test]
    fn fonts_are_found_in_style_sheets() {
        let fonts = |css: &str| Sheet::default().add(css).fonts;
        let face = |family: &str, sources: &[&str]| FontFace {
            family: family.into(),
            bold: false,
            italic: false,
            sources: sources.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(fonts("@font-face { font-family: 'ềểệ Ḙ'; src: url('../Fonts/ėӗ.ttf'); } body { font-family: 'ềểệ Ḙ' }"), [face("ềểệ ḙ", &["../Fonts/ėӗ.ttf"])]);
        assert_eq!(fonts("@FONT-FACE{font-family:My  Font;SRC:URL( a%20b.otf )}"), [face("my font", &["a%20b.otf"])]);
        assert_eq!(fonts("@font-face { font-family: \"A, B; C\"; src: local('x;y'), url(\"x;(1),2.woff\") format('woff') }"), [face("a, b; c", &["x;(1),2.woff"])]);
        // The way to please old browsers. Whatever can be read best goes first.
        let many = "@font-face { font-family: x; src: url('x.eot'); src: url('x.eot?#iefix') format('embedded-opentype'), url(x.woff) format('woff'), \
                    url(x.woff2), url(x.svg#x) format('svg'), url('x.TTF?v=1') format(\"truetype\"), url(x) }";
        assert_eq!(fonts(many), [face("x", &["x.TTF?v=1", "x.woff2", "x.woff", "x"])]);
        let looks = "@font-face { font-family: x; font-weight: 700; src: url(a) } @media screen { @font-face { font-family: x; font-style: oblique; src: url(b) } } \
                     @font-face { font-family: x; font-weight: 100 900; src: url(c) }";
        assert_eq!(fonts(looks).iter().map(|f| (f.bold, f.italic)).collect::<Vec<_>>(), [(true, false), (false, true), (false, false)]);
        for nothing in ["", "font-family: x", "src: url(a.ttf)", "font-family: ''; src: url(a.ttf)", "font-family: x; src: local(y)", "font-family: x; src: url()"] {
            assert_eq!(fonts(&format!("@font-face {{ {nothing} }}")), [], "{nothing}");
        }
        assert_eq!(fonts("@font-face { font-family: x; src: url(data:font/ttf;base64,AAEAAA==), url(x.eot) }"), []);
        // What is never closed ends with the sheet.
        assert_eq!(fonts("@media print { @font-face { font-family: x; src: url(a.ttf) } } @font-face { font-family: y; src: url('b.ttf"), [face("y", &["b.ttf"])]);
        assert_eq!(fonts(&"@font-face { font-family: x; src: url(a.ttf) }".repeat(MOST_FONTS + 5)).len(), MOST_FONTS);
    }

    #[test]
    fn letters_take_the_fonts_of_the_book() {
        let css = "@font-face { font-family: 'My Font'; src: url(a.ttf) } @font-face { font-family: 'My Font'; font-weight: bold; src: url(b.ttf) } \
                   @font-face { font-family: other; src: url(c.ttf) } @font-face { font-family: 'My Font'; src: url(d.ttf) } \
                   body { font-family: Batang, \"my  font\", other } .o { font-family: OTHER } .s { font-family: serif } .i { font-family: inherit } \
                   .f { font: italic 1em/1.5 'Other', serif } .n { font: 1em serif }";
        let mut sheet = Sheet::default();
        let fonts = sheet.add(css).fonts;
        (0..).zip(&fonts).for_each(|(number, face)| sheet.add_font(face, number));
        let font = |elements: &[&str]| {
            let way = way(elements);
            sheet.font_of(&(1..=way.len()).fold(Style::PLAIN, |parent, n| sheet.style(&way[..n], None, &parent)))
        };
        // The last one with the same looks wins.
        assert_eq!([font(&["body"]), font(&["body", "div", "p", "i"]), font(&["body", "p", "b"]), font(&["p"])], [Some(3), Some(3), Some(1), None]);
        assert_eq!([font(&["body", "p.o"]), font(&["body", "p.o", "b"]), font(&["body", "p.f"]), font(&["body", "p.i"])], [Some(2), Some(2), Some(2), Some(3)]);
        // Another font is wanted here, and that one does not come with the book.
        assert_eq!([font(&["body", "p.s"]), font(&["body", "p.n"]), font(&["body", "code"])], [None; 3]);
        // A sheet without fonts knows no names.
        assert_eq!(styled("body { font-family: x }", &["body"], None).font, None);
    }

    #[test]
    fn rules_that_hide_letters_are_counted() {
        let count = |css: &str| Sheet::default().add(css).vanishing;
        assert_eq!(count(&"e.x { font-size: 0%; } ".repeat(60)), 60);
        assert_eq!(count("a, b { font-size: 0 } c { font-size: 0px; font-size: 0em } d { font-size: 1% } e { margin: 0 }"), 3);
        let mut sheet = Sheet::default();
        assert_eq!([sheet.add("a { font-size: 0 }").vanishing, sheet.add("b { color: red }").vanishing], [1, 0]);
    }

    #[test]
    fn letters_and_pictures_leave_their_line() {
        let raised = |css: &str| styled(&format!("a {{ {css} }}"), &["p", "a"], None).raised;
        assert_eq!([raised("vertical-align: super"), raised("vertical-align: 0.4em"), raised("vertical-align: -3px")], [1, 1, -1]);
        // A little only corrects something, and what floats stands somewhere else.
        assert_eq!([raised("vertical-align: 0.1em"), raised("vertical-align: 10%"), raised("top: -0.5em")], [0; 3]);
        assert_eq!([raised("position: relative; top: -0.5em"), raised("bottom: -4pt; position: relative")], [1, -1]);
        // That is how the lines of a paragraph are kept apart equally, although the numbers of notes are raised.
        assert_eq!(styled("sup { vertical-align: baseline; position: relative; top: -0.4em }", &["p", "sup"], None).raised, 1);
        let shift = |value: &str| styled("p { font-size: 2em }", &["p", "img"], Some(&format!("vertical-align: {value}"))).shift;
        assert_eq!([shift("-0.5ex"), shift("4px"), shift("middle"), shift("30%")], [Some(-0.5), Some(0.25), None, None]);
        assert_eq!(styled("p { vertical-align: 1em }", &["p", "img"], None).shift, None);
    }

    #[test]
    fn odd_sheets_do_no_harm() {
        let css = "@charset 'utf-8'; @import url(a.css); /* p { display: none } */ <!-- @font-face { font-family: x; src: url(a) } \
                   @media print { p { display: none } } @media screen { p { font-style: italic } } p:first-child { display: none } } \
                   p, h1 > , a[href] { font-weight: 700 } p { text-align: ; margin } .a { ";
        let style = styled(css, &["p"], None);
        assert!(style.display == Display::Block && style.italic && style.bold);
        assert_eq!(imports("@import url('a b.css') screen; @import \"b.css\"; @import url( c.css ); p { }"), ["a b.css", "b.css", "c.css"]);
        assert_eq!(styled("p { font: italic bold 1.5em/2 serif }", &["p"], None).size, 1.5);
        assert!(styled("p { page-break-before: always } p { break-after: avoid }", &["p"], None).break_before);
        assert_eq!(styled("img { width: 50%; height: auto }", &["img"], None).width, Some(Extent::Part(0.5)));
        assert_eq!(length("1e9em"), None);
        assert_eq!(length("-.5em"), Some(Length::Own(-0.5)));
        // Nothing is smaller than nothing.
        assert_eq!(styled("img { width: 2em; width: -3em; height: -5% }", &["img"], None).width, Some(Extent::Ems(2.0)));
        assert_eq!([extent("-20", 1.0), extent("-5%", 1.0), extent("32", 1.0)], [None, None, Some(Extent::Ems(2.0))]);
    }

    #[test]
    fn rules_have_an_end() {
        // Without a limit, each of these would need a part of the stack, and running out of it ends the program.
        let nested = |depth: usize| format!("{}p {{ font-style: italic }}{}", "@media screen {".repeat(depth), "}".repeat(depth));
        let read = move || [1, DEEPEST - 1, DEEPEST, 500, 20_000].map(|depth| styled(&nested(depth), &["p"], None).italic);
        let small = std::thread::Builder::new().stack_size(256 << 10).spawn(read).unwrap();
        assert_eq!(small.join().unwrap(), [true, true, false, false, false]);
        // What comes after them still counts.
        assert!(styled(&format!("{} b {{ font-style: italic }}", nested(500)), &["b"], None).italic);

        let mut sheet = Sheet::default();
        for _ in 0..3 {
            sheet.add(&"p, b { font-weight: bold }".repeat(MOST_RULES / 3));
        }
        sheet.add(&format!("{} {{ font-weight: bold }}", vec!["p"; MOST_RULES * 2].join(",")));
        assert_eq!(sheet.rules.rules.len(), MOST_RULES);
    }
}
