//! Drawings in SVG, as they are found in books. Windows can draw lines and areas itself, but it knows nothing of style
//! sheets, of letters and of pictures in other files. So every drawing is written anew first, in words that Windows knows.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::fmt::Write;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use dz_engine::streams::lock;
use dz_engine::Control;
use windows::core::{implement, IUnknown, Interface, Ref, Result, BOOL, HSTRING};
use windows::Win32::Foundation::{E_ABORT, E_FAIL};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows_numerics::Vector2;

use crate::decode::{self, Decoded};
use crate::gfx::{self, has_family, with_fonts, Fonts, Pixels};
use crate::inflate;
use crate::loader::Detail;
use crate::markup::{self, Element, Event, Markup, Node};
use crate::store::Bytes;
use crate::styles::{self, Rules, Traits};

pub struct Drawing(Element);

/// Longer drawings are not read.
const LARGEST: usize = 32 << 20;

// Windows draws whatever it is told, even if that takes minutes and all of the memory. These are more than any map or
// diagram needs. A drawing with more elements, paths or gradients is not drawn at all. Of everything else, only what goes
// beyond the limit is left out.

/// Elements, with those that others refer to counted every time.
const MOST_ELEMENTS: u32 = 30_000;
/// Letters that describe the paths, as they are written, and with every reference to them.
const MOST_OUTLINES: usize = 2 << 20;
const MOST_REPEATED: usize = 32 << 20;
/// How long the drawing may be in the words of Windows, and how much of that may be pictures.
const MOST_WRITTEN: usize = 16 << 20;
const MOST_EMBEDDED: usize = 12 << 20;
/// How often something is cut out, how often that may happen to the same thing, and with how many shapes at once.
const MOST_CLIPS: usize = 256;
const DEEPEST_CLIP: usize = 8;
const MOST_IN_CLIP: usize = 32;
/// The length of the paths that all of that is cut out with.
const MOST_CLIPPED: usize = 512 << 10;
/// Groups that are partly transparent. Each of them needs a picture of its own first.
const MOST_LAYERS: usize = 500;
/// Shapes that are filled with a gradient.
const MOST_GRADIENTS: usize = 4000;
/// How often all lines together may reach from corner to corner, and the same for the squares of single shapes. That is
/// about how often the lines of a shape cross each other, which is what takes the most time.
const MOST_LINES: f64 = 100_000.0;
const MOST_CROSSINGS: f64 = 1e8;
/// In a pattern of dashes, along the drawing from corner to corner, and in all lines together.
const MOST_IN_PATTERN: usize = 64;
const MOST_ACROSS: f64 = 2000.0;
const MOST_DASHES: f64 = 100_000.0;
/// Letters, and how many different pieces of text have to be traced for them.
const MOST_LETTERS: usize = 4000;
const MOST_TRACED: usize = 500;
/// Pixels of one picture, and of all together.
const LARGEST_PICTURE: u64 = 16 << 20;
const MOST_PIXELS: u64 = 32 << 20;

/// Reads the picture that a drawing refers to.
pub type Find<'a> = &'a dyn Fn(&str) -> Option<Bytes>;

/// Whether there is nothing in a drawing but pictures. Those can be shown without it.
pub fn has_only_pictures(svg: &str) -> bool {
    let mut hidden = 0;
    for event in Markup::xml(svg) {
        match event {
            // What is defined here only shows where something refers to it.
            Event::Open(tag) if matches!(tag.name.as_str(), "defs" | "clippath" | "mask" | "pattern" | "marker") => hidden += !tag.is_empty as i32,
            Event::Close(name) if matches!(name.as_str(), "defs" | "clippath" | "mask" | "pattern" | "marker") => hidden -= 1,
            Event::Open(tag) if hidden <= 0 => match tag.name.as_str() {
                "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "text" | "use" => return false,
                _ => {}
            },
            _ => {}
        }
    }
    true
}

/// Drawings come packed as well, like everything that "gzip" makes. `None` if it is damaged, or longer than any drawing.
pub fn unpacked(data: &[u8]) -> Option<Cow<'_, [u8]>> {
    if data.starts_with(&[0x1F, 0x8B]) { inflate::gzip(data, LARGEST).map(Cow::Owned) } else { Some(Cow::Borrowed(data)) }
}

/// Photos begin with something else, and it would take a while to read them as text.
fn may_be_text(data: &[u8]) -> bool {
    let is_marked = matches!(data, [0xEF, 0xBB, 0xBF, ..] | [0xFF, 0xFE, ..] | [0xFE, 0xFF, ..] | [0, b'<', ..]);
    is_marked || data.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<')
}

/// Whether the outermost element of a document is a drawing. What is inside of it is not looked at, however much that is.
pub fn is_drawing(data: &[u8]) -> bool {
    /// Nobody writes more in front of it.
    const MOST: usize = 1 << 20;
    if !may_be_text(data) {
        return false;
    }
    let text = markup::text_of(&data[..data.len().min(MOST)]);
    let first = Markup::xml(&text).find(|event| !matches!(event, Event::Text(text) if text.trim().is_empty()));
    matches!(first, Some(Event::Open(tag)) if tag.name == "svg")
}

impl Drawing {
    /// One that is a file by itself. `None` if this is something else.
    pub fn of_file(data: &[u8]) -> Option<Drawing> {
        Drawing::read(&unpacked(data)?)
    }

    /// `None` if this is something else.
    pub fn read(data: &[u8]) -> Option<Drawing> {
        if !may_be_text(data) {
            return None;
        }
        // Every element takes far more room in the memory than in its file. This many could not be drawn anyway.
        if data.len() > LARGEST || data.iter().filter(|b| **b == b'<').count() > MOST_ELEMENTS as usize * 8 {
            return None;
        }
        let document = Element::read(Markup::xml(&markup::text_of(data)));
        let first = document.nodes.into_iter().find_map(|node| if let Node::Element(element) = node { Some(element) } else { None });
        first.filter(|element| element.name == "svg").map(Drawing)
    }

    /// The size that it asks for, in pixels. Always something that a picture can have.
    pub fn size(&self) -> (f32, f32) {
        const LARGEST: f64 = 16384.0;
        let (width, height) = self.wanted_size();
        // As a whole, so that the proportions stay.
        let by = (LARGEST / width.max(height)).min(1.0);
        let length = |length: f64| (length * by).clamp(1.0, LARGEST) as f32;
        (length(width), length(height))
    }

    /// The same in whole pixels.
    pub fn whole_size(&self) -> (u32, u32) {
        let (width, height) = self.size();
        (width.round() as u32, height.round() as u32)
    }

    /// Like a picture in a file of its own, but as sharp as it can be: it fills the room that there is, and is larger than its
    /// size says where all of it is asked for. There is paper behind it, or nobody could see black lines on a dark window. It
    /// does not get to see any other files.
    pub fn show(&self, detail: Detail, stop: &Control) -> Option<Decoded> {
        const MOST_PIXELS: f64 = (32u32 << 20) as f64;
        const LONGEST: f64 = 16384.0;
        let (width, height) = self.size();
        let (w, h) = (width as f64, height as f64);
        let most = (LONGEST / w.max(h)).min((MOST_PIXELS / (w * h)).sqrt());
        let by = match detail {
            Detail::Full => most,
            Detail::Fit(right, bottom) => (right as f64 / w).min(bottom as f64 / h),
            Detail::Width(right) => right as f64 / w,
            Detail::Thumb(side) => side as f64 / w.min(h),
        };
        let by = by.min(most);
        // While it is drawn, there are two of them.
        let bytes = w * h * by * by * 8.0;
        let (promise, room, is_all) = decode::reserve(bytes as u64);
        let by = if is_all { by } else { by * (room as f64 / bytes).sqrt() };
        let whole = |length: f64| (length * by).round().clamp(1.0, LONGEST) as u32;
        let mut pixels = self.draw((whole(w), whole(h)), &|_| None, stop).ok()?;
        drop(promise);
        put_on_paper(&mut pixels);
        Some(Decoded { is_short: !is_all, is_drawing: true, ..decode::drawn(pixels, self.whole_size(), detail) })
    }

    /// The same as it is written, however large or small that may be.
    fn wanted_size(&self) -> (f64, f64) {
        /// Without a size of its own, it gets all the room that there is. This is more than any page has.
        const WIDEST: f64 = 2000.0;
        const USUAL: (f64, f64) = (300.0, 150.0);
        let given = |name: &str| self.0.get(name).and_then(|v| styles::pixels(v, styles::PIXELS)).filter(is_size).map(f64::from);
        let view = self.view().map(|[_, _, w, h]| (w as f64, h as f64));
        let (width, height) = match (given("width"), given("height"), view) {
            (Some(w), Some(h), _) => (w, h),
            (Some(w), None, Some((width, height))) => (w, w * height / width),
            (None, Some(h), Some((width, height))) => (h * width / height, h),
            (None, None, Some((width, height))) => (WIDEST, WIDEST * height / width),
            // Browsers do that as well.
            (w, h, None) => (w.unwrap_or(USUAL.0), h.unwrap_or(USUAL.1)),
        };
        if [width, height].iter().all(|length| length.is_finite() && *length > 0.0) { (width, height) } else { USUAL }
    }

    /// The part of the plane that can be seen: left, top, width and height.
    fn view(&self) -> Option<[f32; 4]> {
        <[f32; 4]>::try_from(numbers(self.0.get("viewbox")?)).ok().filter(|[_, _, w, h]| is_size(w) && is_size(h))
    }

    /// Its pixels, with nothing behind them. Once Windows has begun to draw, nothing can stop it.
    pub fn draw(&self, (width, height): (u32, u32), find: Find, stop: &Control) -> Result<Pixels> {
        let go_on = || if stop.is_cancelled() { Err(E_ABORT) } else { Ok(()) };
        go_on()?;
        let svg = self.written((width, height), find).ok_or(E_FAIL)?;
        go_on()?;
        gfx::draw_svg(svg.as_bytes(), width, height)
    }

    /// The same drawing in the words of Windows. `None` if it would take for ever to draw.
    fn written(&self, (width, height): (u32, u32), find: Find) -> Option<String> {
        let root = &self.0;
        let (w, h) = self.wanted_size();
        let [x, y, w, h] = self.view().unwrap_or([0.0, 0.0, w as f32, h as f32]);
        let mut writer = Writer::new(root, find, (w as f64).hypot(h as f64));
        let mut left = Left { elements: MOST_ELEMENTS, outlines: MOST_REPEATED, pictures: HashMap::new() };
        writer.count(root, 0, true, &mut left);
        if left.elements == 0 || left.outlines == 0 {
            return None;
        }
        writer.repeated = left.pictures;
        let _ = write!(
            writer.svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{width}" height="{height}" viewBox="{x} {y} {w} {h}""#
        );
        if let Some(value) = root.get("preserveaspectratio") {
            writer.attribute("preserveAspectRatio", value);
        }
        writer.enter(root, &Font::USUAL, |writer, font, settings| {
            writer.settings(&settings, &font, Some(root));
            writer.svg.push('>');
            root.children().for_each(|child| writer.element(child, &font));
            writer.svg.push_str("</svg>");
        });
        if writer.is_too_much() {
            return None;
        }
        let mut spent = Spent::default();
        writer.weigh(root, None, Around { is_drawn: true, is_clip: false, clips: 0, dashes: None, has_gradient: false, scale: 1.0 }, &mut spent);
        let is_fine = spent.gradients <= MOST_GRADIENTS && spent.lines <= MOST_LINES && spent.crossings <= MOST_CROSSINGS;
        is_fine.then(|| writer.without(&spent.dropped))
    }
}
fn is_size(length: &f32) -> bool {
    length.is_finite() && *length > 0.0
}

fn numbers(text: &str) -> Vec<f32> {
    words(text).filter_map(|word| word.parse().ok()).filter(|n: &f32| n.is_finite()).collect()
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c == ',' || c.is_whitespace()).filter(|word| !word.is_empty())
}

/// Fills what is empty with white, or with something dark if whatever is there is about as light as paper.
fn put_on_paper(pixels: &mut Pixels) {
    // The colors are as dark as they are transparent already, so together they say how light all of it is.
    let (mut light, mut there) = (0, 0);
    for p in pixels.data.as_chunks::<4>().0 {
        light += (p[0] as u64 * 29 + p[1] as u64 * 150 + p[2] as u64 * 77) >> 8;
        there += p[3] as u64;
    }
    if there == pixels.data.len() as u64 / 4 * 255 {
        return;
    }
    let paper = if light * 5 > there * 4 { 0x20 } else { 0xFF };
    for p in pixels.data.as_chunks_mut::<4>().0 {
        let behind = ((255 - p[3]) as u32 * paper + 127) / 255;
        *p = [p[0], p[1], p[2], 255].map(|n: u8| n.saturating_add(behind as u8));
    }
}

/// Whether there is only black on nothing at all, as if someone had written it.
pub fn is_ink(pixels: &Pixels) -> bool {
    let mut is_clear = false;
    let is_black = |p: &[u8; 4]| {
        is_clear |= p[3] == 0;
        p[..3] == [0, 0, 0]
    };
    pixels.data.as_chunks::<4>().0.iter().all(is_black) && is_clear
}

// ---- writing it anew ----

/// Attributes that Windows knows. In XML, capitals matter.
const ATTRIBUTES: [&str; 26] = [
    "id", "x", "y", "width", "height", "cx", "cy", "r", "rx", "ry", "x1", "y1", "x2", "y2", "fx", "fy", "d", "points", "offset", "transform",
    "viewBox", "preserveAspectRatio", "gradientUnits", "gradientTransform", "spreadMethod", "clipPathUnits",
];

/// The same for what may also come from a style sheet.
const SETTINGS: [&str; 20] = [
    "clip-path", "clip-rule", "color", "display", "fill", "fill-opacity", "fill-rule", "opacity", "overflow", "stop-color", "stop-opacity",
    "stroke", "stroke-dasharray", "stroke-dashoffset", "stroke-linecap", "stroke-linejoin", "stroke-miterlimit", "stroke-opacity",
    "stroke-width", "visibility",
];

/// Of both, those that are lengths and may depend on the size of the letters.
const LENGTHS: [&str; 16] = [
    "x", "y", "width", "height", "cx", "cy", "r", "rx", "ry", "x1", "y1", "x2", "y2", "fx", "fy", "stroke-width",
];

/// These do not concern Windows, but the letters.
const OF_LETTERS: [&str; 9] = [
    "font", "font-family", "font-size", "font-style", "font-weight", "letter-spacing", "text-anchor", "dominant-baseline",
    "alignment-baseline",
];

/// By their names, in small letters.
type Settings = BTreeMap<String, String>;

struct Writer<'a> {
    root: &'a Element,
    find: Find<'a>,
    rules: Rules<(String, String)>,
    by_id: HashMap<&'a str, &'a Element>,
    /// The elements around what comes next.
    way: Vec<Traits>,
    svg: String,
    /// From one corner of the drawing to the other.
    diagonal: f64,
    /// Something is longer than Windows should get to see.
    is_refused: bool,
    outlines: usize,
    letters: usize,
    traced: HashMap<Tracing, (Arc<String>, f32)>,
    /// How often the pictures are drawn, and those that came from other files.
    repeated: HashMap<*const Element, u64>,
    found: HashMap<String, Option<Image>>,
    pixels: u64,
    embedded: usize,
    // Only when everything is written it is known how often each of these counts.
    /// What the elements are cut out with, and where that is written.
    clips: HashMap<*const Element, (&'a Element, Range<usize>)>,
    /// How long the pattern of their dashes is. It is 0 if there is none.
    dashes: HashMap<*const Element, (f64, Range<usize>)>,
    /// About how long the lines of the shapes and letters are.
    lengths: HashMap<*const Element, f64>,
    /// Where groups are said to be transparent.
    layers: HashMap<*const Element, Range<usize>>,
    /// Whether an element asks for a gradient or for some other color.
    paints: HashMap<*const Element, bool>,
}

/// A piece of text and everything about its font that matters for the outlines: names, size and spacing, bold and italic.
type Tracing = (String, String, [u32; 2], [bool; 2]);

/// A picture with its size as it is stored.
type Image = ((u32, u32), Bytes);

/// How much more a drawing may hold.
struct Left {
    elements: u32,
    outlines: usize,
    /// How often each of the pictures was there.
    pictures: HashMap<*const Element, u64>,
}

/// What goes for everything inside of an element.
#[derive(Clone, Copy)]
struct Around {
    /// It can be seen, and is not only there for others to refer to it.
    is_drawn: bool,
    is_clip: bool,
    clips: usize,
    /// The element that asks for dashes, and the length of their pattern.
    dashes: Option<(*const Element, f64)>,
    has_gradient: bool,
    /// How much larger everything is drawn than it is written.
    scale: f64,
}

/// How much was needed so far.
#[derive(Default)]
struct Spent {
    clips: usize,
    clipped: usize,
    dashes: f64,
    layers: usize,
    gradients: usize,
    lines: f64,
    crossings: f64,
    /// What each clip path consists of: shapes, and the length of their paths.
    weights: HashMap<*const Element, (usize, usize)>,
    /// Places in what was written that go beyond the limits, and what is to stand there instead.
    dropped: BTreeMap<usize, (usize, &'static str)>,
}

impl<'a> Writer<'a> {
    fn new(root: &'a Element, find: Find<'a>, diagonal: f64) -> Writer<'a> {
        fn as_written(name: &str, value: &str, add: &mut dyn FnMut((String, String))) {
            add((name.to_string(), value.to_string()));
        }
        fn collect<'a>(element: &'a Element, all: &mut HashMap<&'a str, &'a Element>) {
            if let Some(id) = element.get("id") {
                all.entry(id).or_insert(element);
            }
            element.children().for_each(|child| collect(child, all));
        }
        let mut rules = Rules::new(as_written);
        root.all("style").iter().for_each(|sheet| rules.add(&sheet.text()));
        let mut by_id = HashMap::new();
        collect(root, &mut by_id);
        Writer {
            root,
            find,
            rules,
            by_id,
            way: Vec::new(),
            svg: String::new(),
            diagonal,
            is_refused: false,
            outlines: 0,
            letters: 0,
            traced: HashMap::new(),
            repeated: HashMap::new(),
            found: HashMap::new(),
            pixels: 0,
            embedded: 0,
            clips: HashMap::new(),
            dashes: HashMap::new(),
            lengths: HashMap::new(),
            layers: HashMap::new(),
            paints: HashMap::new(),
        }
    }

    fn is_too_much(&self) -> bool {
        self.is_refused || self.svg.len() > MOST_WRITTEN
    }

    /// Counts down how much is to be drawn. A few references to references to references can stand for billions.
    fn count(&self, element: &Element, references: usize, is_drawn: bool, left: &mut Left) {
        left.elements = if references > 10 { 0 } else { left.elements.saturating_sub(1) };
        left.outlines = left.outlines.saturating_sub(outline(element).map_or(0, str::len));
        if element.name == "image" {
            *left.pictures.entry(element).or_default() += is_drawn as u64;
        }
        for (next, is_referred) in self.inside(element) {
            if left.elements > 0 && left.outlines > 0 {
                self.count(next, references + is_referred as usize, is_drawn && shows(next, is_referred), left);
            }
        }
    }

    /// What is drawn as a part of an element, and whether it only refers to that.
    fn inside<'e>(&self, element: &'e Element) -> impl Iterator<Item = (&'e Element, bool)> + use<'e, 'a>
    where
        'a: 'e,
    {
        let referred = if element.name == "use" { self.referred(element) } else { None };
        element.children().map(|child| (child, false)).chain(referred.map(|(_, element)| (element, true)))
    }

    /// Goes through everything as it is drawn and finds the clips and dashes that would take too long. `referring` is the
    /// element that has led to this one, if it stands somewhere else.
    fn weigh(&self, element: &Element, referring: Option<&Element>, mut around: Around, spent: &mut Spent) {
        let own: *const Element = element;
        around.is_clip |= element.name == "clippath";
        if let Some((clip, place)) = self.clips.get(&own).filter(|(_, place)| !spent.dropped.contains_key(&place.start)) {
            let (shapes, length) = match spent.weights.get(&(*clip as *const Element)) {
                Some(weight) => *weight,
                None => {
                    let mut weight = (0, 0);
                    self.weigh_clip(clip, &mut weight);
                    spent.weights.insert(*clip, weight);
                    weight
                }
            };
            let is_heavy = spent.clips >= MOST_CLIPS || shapes > MOST_IN_CLIP || spent.clipped + length > MOST_CLIPPED;
            // What cuts something out is not cut out itself. It could be the same clip once more, and so on.
            if around.is_clip || around.is_drawn && (is_heavy || around.clips >= DEEPEST_CLIP) {
                spent.dropped.insert(place.start, (place.end, ""));
            } else if around.is_drawn {
                spent.clips += 1;
                spent.clipped += length;
                around.clips += 1;
            }
        }
        if let Some((period, _)) = self.dashes.get(&own) {
            around.dashes = (*period > 0.0).then_some((own, *period));
        }
        if let (Some((owner, period)), Some(length), true) = (around.dashes, self.lengths.get(&own), around.is_drawn) {
            let place = &self.dashes[&owner].1;
            if !spent.dropped.contains_key(&place.start) {
                let count = length / period;
                if spent.dashes + count <= MOST_DASHES {
                    spent.dashes += count;
                } else {
                    // The lines stay, but in one piece.
                    spent.dropped.insert(place.start, (place.end, SOLID));
                }
            }
        }
        if let Some(place) = self.layers.get(&own).filter(|_| around.is_drawn) {
            spent.layers += 1;
            if spent.layers > MOST_LAYERS {
                spent.dropped.insert(place.start, (place.end, ""));
            }
        }
        around.has_gradient = self.paints.get(&own).copied().unwrap_or(around.has_gradient);
        around.scale *= self.scale_of(element, referring);
        // What is far outside does not have to be drawn.
        let most = 4.0 * self.diagonal / around.scale.max(1e-9);
        if let Some(length) = self.length_of(element, &Font::USUAL, most).filter(|_| around.is_drawn) {
            let lines = length * around.scale / self.diagonal.max(1e-9);
            spent.gradients += around.has_gradient as usize;
            spent.lines += lines;
            spent.crossings += lines * lines;
        }
        for (next, is_referred) in self.inside(element) {
            self.weigh(next, is_referred.then_some(element), Around { is_drawn: around.is_drawn && shows(next, is_referred), ..around }, spent);
        }
    }

    /// How much larger the inside of an element is drawn than it is written, compared to what is around it.
    fn scale_of(&self, element: &Element, referring: Option<&Element>) -> f64 {
        let mut scale = 1.0;
        for part in element.get("transform").unwrap_or_default().split(')') {
            let Some((name, inside)) = part.split_once('(') else { continue };
            let n: Vec<f64> = numbers(inside).into_iter().map(f64::from).collect();
            scale *= match (name.trim_start_matches([',', ' ', '\t', '\r', '\n']).trim_end(), n.as_slice()) {
                ("scale", [both]) => both.abs(),
                ("scale", [x, y, ..]) => x.abs().max(y.abs()),
                ("matrix", [a, b, c, d, ..]) => a.hypot(*b).max(c.hypot(*d)),
                ("skewX" | "skewY", [angle, ..]) => 1.0 + angle.to_radians().tan().abs(),
                _ => 1.0,
            };
        }
        // The outermost one has the units of the drawing already.
        let view = element.get("viewbox").filter(|_| !std::ptr::eq(self.root, element)).map(numbers);
        if let Some([_, _, width, height]) = view.as_deref() {
            // Whoever refers to it may ask for another size.
            let asked = |name: &str| referring.and_then(|e| e.get(name)).or(element.get(name));
            let given = |name: &str| asked(name).and_then(|value| self.length(value.trim(), &Font::USUAL)).unwrap_or(self.diagonal);
            scale *= (given("width") / *width as f64).abs().max((given("height") / *height as f64).abs()).min(1e9);
        }
        if scale.is_finite() { scale } else { 1e9 }
    }

    /// Adds up the shapes in a clip path, and the length of their paths.
    fn weigh_clip(&self, element: &Element, weight: &mut (usize, usize)) {
        weight.0 += matches!(element.name.as_str(), "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "text") as usize;
        weight.1 += outline(element).map_or(0, str::len);
        for (next, _) in self.inside(element) {
            self.weigh_clip(next, weight);
        }
    }

    /// Everything that was written, except for what goes too far.
    fn without(self, dropped: &BTreeMap<usize, (usize, &str)>) -> String {
        if dropped.is_empty() {
            return self.svg;
        }
        let (mut svg, mut from) = (String::with_capacity(self.svg.len()), 0);
        for (start, (end, instead)) in dropped {
            svg.push_str(&self.svg[from..*start]);
            svg.push_str(instead);
            from = *end;
        }
        svg.push_str(&self.svg[from..]);
        svg
    }

    /// The element of this drawing that a reference leads to.
    fn referred(&self, element: &Element) -> Option<(&'a str, &'a Element)> {
        self.by_id.get_key_value(link(element)?.trim().strip_prefix('#')?).map(|(id, element)| (*id, *element))
    }

    /// The gradient that another one takes its colors from. `None` if they go on and on, maybe in a circle.
    fn next_gradient(&self, element: &Element) -> Option<&'a str> {
        const LONGEST: usize = 8;
        let next = |element: &Element| self.referred(element).filter(|(_, e)| is_gradient(e));
        let (id, mut last) = next(element)?;
        for _ in 0..LONGEST {
            match next(last) {
                Some((_, further)) => last = further,
                None => return Some(id),
            }
        }
        None
    }

    /// Finds out what an element looks like, and does something with that.
    fn enter(&mut self, element: &Element, font: &Font, work: impl FnOnce(&mut Self, Font, Settings)) {
        let value = |name: &str| element.get(name).unwrap_or_default();
        let classes = value("class").split_whitespace().map(str::to_string).collect();
        self.way.push(Traits { name: element.name.clone(), id: value("id").to_string(), classes, ..Default::default() });
        // Whatever a style sheet says goes before what stands in the tag.
        let known = |name: &str| SETTINGS.contains(&name) || OF_LETTERS.contains(&name);
        let mut settings: Settings = element.attributes.iter().filter(|(name, value)| known(name) && value.trim() != "inherit").cloned().collect();
        settings.extend(self.rules.changes(&self.way, element.get("style")).into_iter().map(|(setting, _)| setting));
        work(self, font.with(&settings), settings);
        self.way.pop();
    }

    fn element(&mut self, element: &Element, font: &Font) {
        if self.is_too_much() {
            return;
        }
        let is_symbol = element.name == "symbol";
        let name = match element.name.as_str() {
            "g" | "a" | "switch" | "text" => "g",
            "symbol" if element.get("viewbox").is_none() => "g",
            "svg" | "symbol" => "svg",
            "lineargradient" => "linearGradient",
            "radialgradient" => "radialGradient",
            "clippath" => "clipPath",
            name @ ("defs" | "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "stop" | "use" | "image") => name,
            _ => return,
        };
        self.enter(element, font, |writer, font, settings| {
            // Symbols only show where something refers to them.
            writer.svg.push_str(if is_symbol { "<defs><" } else { "<" });
            writer.svg.push_str(name);
            let is_text = element.name == "text";
            for name in ATTRIBUTES.iter().filter(|name| !is_text || matches!(**name, "id" | "transform")) {
                let Some(value) = element.get(&name.to_ascii_lowercase()) else { continue };
                if matches!(*name, "d" | "points") {
                    writer.outlines += value.len();
                    writer.is_refused |= writer.outlines > MOST_OUTLINES;
                }
                if LENGTHS.contains(name) {
                    writer.attribute(name, &without_ems(value, &font));
                } else if !writer.is_refused {
                    writer.attribute(name, value);
                }
            }
            let reference = match name {
                "use" => writer.referred(element).map(|(id, _)| id),
                "linearGradient" | "radialGradient" => writer.next_gradient(element),
                _ => None,
            };
            if let Some(id) = reference {
                writer.attribute("xlink:href", &format!("#{id}"));
            }
            if name == "image" {
                writer.picture(element);
            }
            writer.settings(&settings, &font, Some(element));
            if let Some(length) = writer.length_of(element, &font, f64::INFINITY) {
                writer.lengths.insert(element, length);
            }
            writer.svg.push('>');
            if is_text {
                writer.text(element, font);
            } else {
                element.children().for_each(|child| writer.element(child, &font));
            }
            let _ = write!(writer.svg, "</{name}>{}", if is_symbol { "</defs>" } else { "" });
        });
    }

    /// Gives back where it stands.
    fn attribute(&mut self, name: &str, value: &str) -> Range<usize> {
        let start = self.svg.len();
        let _ = write!(self.svg, " {name}=\"");
        for c in value.chars() {
            match c {
                '<' => self.svg.push_str("&lt;"),
                '&' => self.svg.push_str("&amp;"),
                '"' => self.svg.push_str("&quot;"),
                c if c.is_control() => self.svg.push(' '),
                c => self.svg.push(c),
            }
        }
        self.svg.push('"');
        start..self.svg.len()
    }

    /// Writes down what an element looks like. Letters have no `element` of their own.
    fn settings(&mut self, settings: &Settings, font: &Font, element: Option<&Element>) {
        // Nobody needs more to say what one thing looks like.
        const LONGEST: usize = 4096;
        for (name, value) in settings.iter().filter(|(name, value)| SETTINGS.contains(&name.as_str()) && value.len() <= LONGEST) {
            match name.as_str() {
                "fill" | "stroke" | "stop-color" => {
                    let (color, opacity) = self.paint(value);
                    self.attribute(name, &color);
                    if let Some(element) = element.filter(|_| name != "stop-color") {
                        *self.paints.entry(element).or_default() |= color.starts_with("url(");
                    }
                    let opacity_name = if name == "stop-color" { "stop-opacity".to_string() } else { format!("{name}-opacity") };
                    if let Some(opacity) = opacity.filter(|_| !settings.contains_key(&opacity_name)) {
                        self.attribute(&opacity_name, &opacity.to_string());
                    }
                }
                "clip-path" => {
                    let clip = reference(value).and_then(|(id, _)| self.by_id.get_key_value(id)).filter(|(_, e)| e.name == "clippath");
                    // Clip paths that are cut out themselves could lead back to where they began.
                    if let (Some((id, clip)), Some(element)) = (clip, element.filter(|e| e.name != "clippath")) {
                        let (id, clip) = (*id, *clip);
                        let place = self.attribute(name, &format!("url(#{id})"));
                        self.clips.insert(element, (clip, place));
                    }
                }
                "stroke-dasharray" => {
                    if let Some(element) = element {
                        let period = self.period(value, font);
                        let place = match period {
                            Some(_) => self.attribute(name, &without_ems(value, font)),
                            None => {
                                let start = self.svg.len();
                                self.svg.push_str(SOLID);
                                start..self.svg.len()
                            }
                        };
                        self.dashes.insert(element, (period.unwrap_or(0.0), place));
                    }
                }
                "opacity" => {
                    let place = self.attribute(name, value);
                    // Single shapes can be drawn that way at once.
                    if let Some(element) = element.filter(|e| self.length_of(e, font, 1.0).is_none() && !is_opaque(value)) {
                        self.layers.insert(element, place);
                    }
                }
                "stroke-miterlimit" => {
                    // The points of sharp corners reach as far as this allows.
                    if let Some(limit) = value.trim().parse().ok().filter(|limit: &f32| limit.is_finite()) {
                        self.attribute(name, &limit.clamp(1.0, 20.0).to_string());
                    }
                }
                "stroke-dashoffset" => {
                    if let Some(offset) = self.length(value.trim(), font) {
                        self.attribute(name, &offset.to_string());
                    }
                }
                name if LENGTHS.contains(&name) => {
                    self.attribute(name, &without_ems(value, font));
                }
                name => {
                    self.attribute(name, value);
                }
            }
        }
    }

    /// A length in the units of the drawing.
    fn length(&self, word: &str, font: &Font) -> Option<f64> {
        let part = |word: &str| word.strip_suffix('%')?.parse::<f64>().ok().map(|n| n / 100.0 * self.diagonal);
        let found = word.parse().ok().or_else(|| part(word)).or_else(|| styles::pixels(word, font.size).map(f64::from));
        found.filter(|n| n.is_finite())
    }

    /// How long a pattern of dashes is until it begins anew. `None` if it is none, or so fine that nobody could see it.
    fn period(&self, value: &str, font: &Font) -> Option<f64> {
        let mut lengths = Vec::new();
        for word in words(value) {
            lengths.push(self.length(word, font).filter(|n| *n >= 0.0 && lengths.len() < MOST_IN_PATTERN)?);
        }
        let period: f64 = lengths.iter().sum();
        // If this is no number, there are no dashes either.
        (period > 0.0 && self.diagonal / period <= MOST_ACROSS).then_some(period)
    }

    /// About how long the line around a shape is. `None` for everything that is not a shape. No part of it counts for more
    /// than `most`.
    fn length_of(&self, element: &Element, font: &Font, most: f64) -> Option<f64> {
        let get = |name: &str| element.get(name).and_then(|value| self.length(value.trim(), font)).unwrap_or(0.0);
        let round = |radius: f64| radius * std::f64::consts::TAU;
        let length = match element.name.as_str() {
            "path" => path_length(element.get("d")?, most),
            "polyline" | "polygon" => {
                let points: Vec<f64> = words(element.get("points")?).filter_map(|word| word.parse().ok()).collect();
                let points = points.as_chunks::<2>().0;
                let around = points.iter().zip(points.iter().cycle().skip(1));
                around.map(|(a, b)| (a[0] - b[0]).hypot(a[1] - b[1]).min(most)).sum()
            }
            "rect" => 2.0 * (get("width").min(most) + get("height").min(most)),
            "circle" => round(get("r").min(most)),
            "ellipse" => round(get("rx").max(get("ry")).min(most)),
            "line" => (get("x1") - get("x2")).hypot(get("y1") - get("y2")).min(most),
            _ => return None,
        };
        // If nobody can tell, it is too long.
        Some(if length.is_nan() { f64::INFINITY } else { length.abs() })
    }
    /// A color as Windows knows it, and how much of what is behind can be seen, if the color says so.
    fn paint(&self, value: &str) -> (String, Option<f32>) {
        if !value.trim_start().starts_with("url(") {
            return color(value);
        }
        let (id, instead) = reference(value).unwrap_or_default();
        match self.by_id.get(id).map(|e| e.name.as_str()) {
            Some("lineargradient" | "radialgradient") => (format!("url(#{id})"), None),
            _ if !instead.is_empty() => color(instead),
            // Windows would take black for a pattern.
            _ => ("none".into(), None),
        }
    }

    /// Only pictures that are written into the drawing itself can be drawn.
    fn picture(&mut self, element: &Element) {
        let Some(source) = link(element).map(str::trim) else { return };
        let image = |data: Bytes| Some((decode::stored_size(&data)?.0, data));
        let found = match source.strip_prefix("data:") {
            Some(written) if written.len() > MOST_EMBEDDED * 2 => None,
            Some(written) => written.split_once(";base64,").and_then(|(_, data)| image(Bytes::new(from_base64(data)))),
            // Many elements may show the same file.
            None => match self.found.get(source) {
                Some(found) => found.clone(),
                None => {
                    let found = (self.find)(source).filter(|data| base64_length(data) <= MOST_EMBEDDED).and_then(image);
                    self.found.insert(source.to_string(), found.clone());
                    found
                }
            },
        };
        let Some(((w, h), data)) = found else { return };
        let (one, times) = (w as u64 * h as u64, self.repeated.get(&(element as *const Element)).map_or(1, |n| *n).max(1));
        let (pixels, embedded) = (self.pixels.saturating_add(one.saturating_mul(times)), self.embedded + base64_length(&data));
        if one > LARGEST_PICTURE || pixels > MOST_PIXELS || embedded > MOST_EMBEDDED {
            return;
        }
        (self.pixels, self.embedded) = (pixels, embedded);
        if element.get("width").is_none() && element.get("height").is_none() {
            self.attribute("width", &w.to_string());
            self.attribute("height", &h.to_string());
        }
        // It finds out by itself what kind of picture it is.
        let _ = write!(self.svg, r#" xlink:href="data:image/png;base64,{}""#, base64(&data));
    }
}

/// Lines without any dashes. Those of what is around must not take their place.
const SOLID: &str = r#" stroke-dasharray="none""#;

/// Whether an element is seen where it stands. Some are only there for others that refer to them.
fn shows(element: &Element, is_referred: bool) -> bool {
    match element.name.as_str() {
        "symbol" => is_referred,
        "defs" | "clippath" => false,
        _ => !is_gradient(element),
    }
}

fn is_gradient(element: &Element) -> bool {
    matches!(element.name.as_str(), "lineargradient" | "radialgradient")
}

fn is_opaque(opacity: &str) -> bool {
    opacity.trim().parse().is_ok_and(|n: f32| n >= 1.0)
}

/// The points of a shape as they are written.
fn outline(element: &Element) -> Option<&str> {
    element.get("d").or(element.get("points"))
}

/// About how long the lines of a path are, rather too much than too little. Ends at the first mistake, as drawing does.
/// No line counts for more than `most`.
fn path_length(data: &str, most: f64) -> f64 {
    let bytes = data.as_bytes();
    let (mut at, mut command, mut all) = (0, 0, 0.0);
    // Where the pen is, where this part has begun, and the last point that has bent a curve.
    let (mut pen, mut start, mut bend) = ((0.0, 0.0), (0.0, 0.0), (0.0, 0.0));
    let far = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).hypot(a.1 - b.1).min(most);
    loop {
        while bytes.get(at).is_some_and(|b| b.is_ascii_whitespace() || *b == b',') {
            at += 1;
        }
        let Some(byte) = bytes.get(at) else { return all };
        if byte.is_ascii_alphabetic() {
            command = *byte;
            at += 1;
        }
        let count = match command.to_ascii_uppercase() {
            b'M' | b'L' | b'T' => 2,
            b'H' | b'V' => 1,
            b'S' | b'Q' => 4,
            b'C' => 6,
            b'A' => 7,
            b'Z' if byte.is_ascii_alphabetic() => {
                all += far(pen, start);
                (pen, bend) = (start, start);
                continue;
            }
            _ => return all,
        };
        let mut n = [0.0; 7];
        for (i, n) in n[..count].iter_mut().enumerate() {
            let is_flag = count == 7 && matches!(i, 3 | 4);
            let Some(number) = next_number(bytes, &mut at, is_flag) else { return all };
            *n = number;
        }
        let from = if command.is_ascii_lowercase() { pen } else { (0.0, 0.0) };
        let point = |i: usize| (from.0 + n[i], from.1 + n[i + 1]);
        let mirrored = (2.0 * pen.0 - bend.0, 2.0 * pen.1 - bend.1);
        // Curves are never longer than the way along the points that bend them.
        let (first, second, end) = match command.to_ascii_uppercase() {
            b'M' => {
                (pen, start, bend) = (point(0), point(0), point(0));
                // Whatever follows without a command is a line.
                command = if command == b'm' { b'l' } else { b'L' };
                continue;
            }
            b'H' => (pen, pen, (from.0 + n[0], pen.1)),
            b'V' => (pen, pen, (pen.0, from.1 + n[0])),
            b'C' => (point(0), point(2), point(4)),
            b'S' => (mirrored, point(0), point(2)),
            b'Q' => (point(0), point(0), point(2)),
            b'T' => (mirrored, mirrored, point(0)),
            b'A' => {
                let (large, small) = (n[0].abs().max(n[1].abs()), n[0].abs().min(n[1].abs()));
                let half = far(pen, point(5)) / 2.0;
                // Arcs that do not reach their end grow until they do.
                let radius = if half > small && small > 0.0 { large.max(half * large / small) } else { large };
                all += radius.min(most) * std::f64::consts::TAU;
                (pen, pen, point(5))
            }
            _ => (pen, pen, point(0)),
        };
        all += far(pen, first) + far(first, second) + far(second, end);
        (pen, bend) = (end, second);
        if matches!(command.to_ascii_uppercase(), b'H' | b'V' | b'L' | b'A') {
            bend = end;
        }
    }
}

/// Numbers may follow each other without anything in between, like "1.5.5-2". Flags only have one digit.
fn next_number(bytes: &[u8], at: &mut usize, is_flag: bool) -> Option<f64> {
    while bytes.get(*at).is_some_and(|b| b.is_ascii_whitespace() || *b == b',') {
        *at += 1;
    }
    let start = *at;
    if is_flag {
        *at += 1;
        return bytes.get(start).filter(|b| matches!(b, b'0' | b'1')).map(|b| (b - b'0') as f64);
    }
    let digits = |mut at: usize| {
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        at
    };
    let sign = |at: usize| at + bytes.get(at).is_some_and(|b| matches!(b, b'+' | b'-')) as usize;
    let mut end = digits(sign(start));
    if bytes.get(end) == Some(&b'.') {
        end = digits(end + 1);
    }
    if bytes.get(end).is_some_and(|b| b.eq_ignore_ascii_case(&b'e')) {
        let power = sign(end + 1);
        end = if digits(power) > power { digits(power) } else { end };
    }
    *at = end;
    std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok()
}

/// Where an element leads to. The prefix of that attribute can be anything.
fn link(element: &Element) -> Option<&str> {
    element.attributes.iter().find(|(name, _)| name == "href" || name.ends_with(":href")).map(|(_, value)| value.as_str())
}

/// The name in "url(#name) red", and what stands behind it.
fn reference(value: &str) -> Option<(&str, &str)> {
    let (inside, behind) = value.trim().strip_prefix("url(")?.split_once(')')?;
    Some((inside.trim().trim_matches(['"', '\'']).strip_prefix('#')?, behind.trim()))
}

/// Lengths that depend on the letters, as numbers. Windows knows all others.
fn without_ems(value: &str, font: &Font) -> String {
    let depends = |word: &str| ["em", "ex", "ch"].iter().any(|unit| word.strip_suffix(unit).is_some_and(|n| n.ends_with(|c: char| c.is_ascii_digit() || c == '.')));
    if !words(value).any(depends) {
        return value.to_string();
    }
    let length = |word: &str| styles::pixels(word, font.size).map_or(word.to_string(), |n| n.to_string());
    words(value).map(length).collect::<Vec<_>>().join(" ")
}

fn color(value: &str) -> (String, Option<f32>) {
    let value = value.trim();
    if value.eq_ignore_ascii_case("transparent") {
        return ("#000".into(), Some(0.0));
    }
    if let Some(hex) = value.strip_prefix('#').filter(|hex| matches!(hex.len(), 4 | 8) && hex.is_ascii()) {
        let (color, opacity) = hex.split_at(hex.len() / 4 * 3);
        let most = if opacity.len() == 1 { 15.0 } else { 255.0 };
        return (format!("#{color}"), u8::from_str_radix(opacity, 16).ok().map(|n| n as f32 / most));
    }
    let inside = value.split_once('(').filter(|(name, _)| ["rgb", "rgba"].iter().any(|n| name.eq_ignore_ascii_case(n))).map(|(_, inside)| inside.trim_end_matches(')'));
    let parts: Vec<&str> = inside.into_iter().flat_map(|parts| parts.split([',', ' ', '/'])).filter(|part| !part.is_empty()).collect();
    let share = |word: &str| match word.strip_suffix('%') {
        Some(number) => number.parse().ok().map(|n: f32| n / 100.0),
        None => word.parse().ok(),
    };
    match parts[..] {
        [r, g, b] => (format!("rgb({r}, {g}, {b})"), None),
        [r, g, b, opacity] => (format!("rgb({r}, {g}, {b})"), share(opacity)),
        _ => (value.to_string(), None),
    }
}

/// Whatever does not belong there is left out, such as the ends of lines.
fn from_base64(text: &str) -> Vec<u8> {
    let number = |byte: u8| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let numbers: Vec<u8> = text.bytes().filter_map(number).collect();
    let mut data = Vec::with_capacity(numbers.len() / 4 * 3 + 2);
    for four in numbers.chunks(4) {
        let bits = (0..4).fold(0, |bits, i| bits << 6 | four.get(i).copied().unwrap_or(0) as u32);
        data.extend((1..four.len()).map(|i| (bits >> (24 - 8 * i)) as u8));
    }
    data
}

fn base64_length(data: &[u8]) -> usize {
    data.len().div_ceil(3) * 4
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(base64_length(data));
    for three in data.chunks(3) {
        let bits = (0..3).fold(0, |bits, i| bits << 8 | three.get(i).copied().unwrap_or(0) as usize);
        for i in 0..4 {
            text.push(if i > three.len() { '=' } else { LETTERS[bits >> (18 - 6 * i) & 63] as char });
        }
    }
    text
}

// ---- letters ----

#[derive(Clone, Debug, PartialEq)]
struct Font {
    /// Names in the order in which they are wanted.
    family: String,
    size: f32,
    bold: bool,
    italic: bool,
    /// Between two letters.
    spacing: f32,
    /// How much of a text is in front of its place, from 0 to 1.
    anchor: f32,
    /// How far the letters are moved down, compared to their size.
    lower: f32,
}

impl Font {
    const USUAL: Font =
        Font { family: String::new(), size: styles::PIXELS, bold: false, italic: false, spacing: 0.0, anchor: 0.0, lower: 0.0 };

    fn with(&self, settings: &Settings) -> Font {
        let mut font = self.clone();
        let get = |name: &str| settings.get(name).map(|value| value.trim());
        let is_bold = |word: &str| matches!(word, "bold" | "bolder") || word.parse::<u32>().is_ok_and(|weight| weight >= 600);
        let is_italic = |word: &str| matches!(word, "italic" | "oblique");
        if let Some(all) = get("font") {
            // The size comes right before the names. The height of the lines may cling to it.
            let is_size = |word: &str| word.contains(|c: char| c.is_ascii_digit()) && word.parse::<u32>().is_err();
            let mut before = all;
            if let Some(size) = all.split_whitespace().find(|word| is_size(word)) {
                let (front, names) = all.split_once(size).unwrap_or((all, ""));
                before = front;
                font.family = names.trim().to_string();
                font.size = styles::letter_pixels(size.split('/').next().unwrap_or(size), self.size).unwrap_or(self.size);
            }
            font.bold = before.split_whitespace().any(is_bold);
            font.italic = before.split_whitespace().any(is_italic);
        }
        if let Some(size) = get("font-size").and_then(|size| styles::letter_pixels(size, self.size)) {
            font.size = size;
        }
        font.size = font.size.clamp(0.001, 1e5);
        font.family = get("font-family").map_or(font.family, str::to_string);
        font.bold = get("font-weight").map_or(font.bold, is_bold);
        font.italic = get("font-style").map_or(font.italic, is_italic);
        font.spacing = get("letter-spacing").map_or(font.spacing, |value| styles::pixels(value, font.size).unwrap_or(0.0));
        font.anchor = match get("text-anchor") {
            Some("start") => 0.0,
            Some("middle") => 0.5,
            Some("end") => 1.0,
            _ => font.anchor,
        };
        font.lower = match get("dominant-baseline").or(get("alignment-baseline")) {
            Some("middle") => 0.26,
            Some("central" | "mathematical") => 0.35,
            Some("hanging") => 0.72,
            Some("text-before-edge" | "before-edge" | "text-top") => 0.9,
            Some("text-after-edge" | "after-edge" | "ideographic" | "text-bottom") => -0.2,
            Some("auto" | "alphabetic" | "baseline") => 0.0,
            _ => font.lower,
        };
        font
    }

    /// A font that is there, and where it is.
    fn family<'f>(&self, fonts: &'f Fonts) -> (HSTRING, &'f IDWriteFontCollection) {
        const MONO: &str = "Consolas";
        const SERIF: &str = "Times New Roman";
        for name in self.family.split(',').map(|name| name.trim().trim_matches(['"', '\''])) {
            let name = match name.to_ascii_lowercase().as_str() {
                "" => continue,
                "sans-serif" | "system-ui" => break,
                "serif" | "times" => SERIF,
                "monospace" | "courier" => MONO,
                "helvetica" => "Arial",
                _ => name,
            };
            let name = HSTRING::from(name);
            if has_family(&fonts.system, windows::core::PCWSTR(name.as_ptr())) {
                return (name, &fonts.system);
            }
        }
        // It is good if it looks at least a little like that.
        let names = self.family.to_lowercase();
        let is_like = |words: &[&str]| words.iter().any(|word| names.contains(word));
        if is_like(&["mono", "courier", "typewriter"]) {
            (MONO.into(), &fonts.system)
        } else if is_like(&["times", "roman", "garamond", "georgia", "palatino", "caslon", "minion", "batang", "myeongjo", "바탕", "명조"]) {
            (SERIF.into(), &fonts.system)
        } else {
            (fonts.face.family.clone(), &fonts.face.collection)
        }
    }
}

/// Letters that look the same.
struct Part {
    font: Font,
    settings: Settings,
}

struct Letter {
    letter: char,
    part: usize,
    /// Its place, if it was given one.
    x: Option<f32>,
    y: Option<f32>,
    /// How far it is moved away from where it would be.
    aside: Option<f32>,
    down: Option<f32>,
}

impl Writer<'_> {
    /// Writes the outlines of the letters, because Windows does not know texts in drawings.
    fn text(&mut self, element: &Element, font: Font) {
        let keeps_spaces = |e: &Element| e.get("xml:space") == Some("preserve");
        let keep = keeps_spaces(element);
        let mut parts = vec![Part { font, settings: Settings::new() }];
        let mut letters = Vec::new();
        self.collect(element, &mut parts, 0, &mut letters, keep);
        self.letters += letters.len();
        // For dashes. The outline of a letter is seldom longer than that.
        let largest = parts.iter().map(|part| part.font.size).fold(0.0, f32::max);
        self.lengths.insert(element, letters.len() as f64 * largest as f64 * 12.0);
        // Spaces at the end of a line would move everything in front of them.
        let ends_line = |next: Option<&Letter>| next.is_none_or(|l| l.x.is_some() || l.y.is_some());
        let letters: Vec<&Letter> = (0..letters.len()).filter(|i| letters[*i].letter != ' ' || !ends_line(letters.get(i + 1))).map(|i| &letters[i]).collect();
        let wanted = element.get("textlength").and_then(|length| styles::pixels(length, parts[0].font.size)).filter(is_size);

        let (mut x, mut y) = (0.0, 0.0);
        let mut lines = letters.as_slice();
        while let Some(first) = lines.first() {
            // Up to the next letter with a place of its own, everything moves together.
            let end = lines.iter().skip(1).position(|l| l.x.is_some() || l.y.is_some()).map_or(lines.len(), |at| at + 1);
            let (mut line, rest) = lines.split_at(end);
            (x, y) = (first.x.unwrap_or(x), first.y.unwrap_or(y));
            let start = x;
            let mut traced = Vec::new();
            while let Some(first) = line.first() {
                let goes_on = |l: &&&Letter| l.part == first.part && l.aside.is_none() && l.down.is_none();
                let end = 1 + line[1..].iter().take_while(goes_on).count();
                (x, y) = (x + first.aside.unwrap_or(0.0), y + first.down.unwrap_or(0.0));
                let text: String = line[..end].iter().map(|l| l.letter).collect();
                if let Some((path, width)) = self.outlines(text, &parts[first.part].font) {
                    traced.push((path, x, y, first.part));
                    x += width;
                }
                line = &line[end..];
            }
            let length = x - start;
            // Programs write down how long a text was in their own font. Only if there is one line it is clear what that means.
            let by = wanted.filter(|_| lines.len() == letters.len() && rest.is_empty()).map_or(1.0, |wanted| (wanted / length.max(1e-3)).clamp(0.5, 2.0));
            let from = start - parts[first.part].font.anchor * length * by;
            for (path, x, y, part) in traced.into_iter().filter(|(path, ..)| !path.is_empty()) {
                let Part { font, settings } = &parts[part];
                let place = format!("matrix({by} 0 0 1 {} {})", from + (x - start) * by, y + font.lower * font.size);
                self.svg.push_str("<path");
                self.attribute("transform", &place);
                self.settings(settings, font, None);
                self.attribute("fill-rule", "nonzero");
                let _ = write!(self.svg, " d=\"{path}\"/>");
            }
            lines = rest;
        }
    }

    /// The outlines of a piece of text. In some drawings every letter has a place of its own, and then most of them were
    /// there before. `None` if there are too many different ones.
    fn outlines(&mut self, text: String, font: &Font) -> Option<(Arc<String>, f32)> {
        let key = (text, font.family.clone(), [font.size, font.spacing].map(f32::to_bits), [font.bold, font.italic]);
        if let Some(traced) = self.traced.get(&key) {
            return Some(traced.clone());
        }
        if self.traced.len() >= MOST_TRACED || self.is_too_much() {
            return None;
        }
        let (path, width) = outlines(&key.0, font).unwrap_or_default();
        let traced = (Arc::new(path), width);
        self.traced.insert(key, traced.clone());
        Some(traced)
    }

    /// Takes the letters out of an element and those inside of it, as many as there may be.
    fn collect(&mut self, element: &Element, parts: &mut Vec<Part>, part: usize, letters: &mut Vec<Letter>, keep: bool) {
        let start = letters.len();
        for node in &element.nodes {
            match node {
                Node::Text(text) => {
                    for letter in text.chars().map(|c| if c.is_whitespace() && c != '\u{A0}' { ' ' } else { c }) {
                        if self.letters + letters.len() >= MOST_LETTERS {
                            break;
                        }
                        if keep || letter != ' ' || letters.last().is_some_and(|l| l.letter != ' ') {
                            letters.push(Letter { letter, part, x: None, y: None, aside: None, down: None });
                        }
                    }
                }
                Node::Element(inner) if matches!(inner.name.as_str(), "tspan" | "a") => {
                    let font = parts[part].font.clone();
                    self.enter(inner, &font, |writer, font, settings| {
                        // What is around it applies here as well.
                        let mut all = parts[part].settings.clone();
                        all.extend(settings);
                        parts.push(Part { font, settings: all });
                        let own = parts.len() - 1;
                        writer.collect(inner, parts, own, letters, keep);
                    });
                }
                Node::Element(_) => {}
            }
        }
        // The first number is for the first letter, and so on. Whatever is further inside has found its place already.
        let size = parts[part].font.size;
        let mut place = |name: &str, field: fn(&mut Letter) -> &mut Option<f32>| {
            let values = words(element.get(name).unwrap_or_default()).filter_map(|word| styles::pixels(word, size));
            for (letter, value) in letters[start..].iter_mut().zip(values) {
                field(letter).get_or_insert(value);
            }
        };
        place("x", |l| &mut l.x);
        place("y", |l| &mut l.y);
        place("dx", |l| &mut l.aside);
        place("dy", |l| &mut l.down);
    }
}

/// The outlines of a line of text as the data of a path, and how long the line is. It begins at 0 and stands on 0.
fn outlines(text: &str, font: &Font) -> Result<(String, f32)> {
    with_fonts(|fonts| unsafe {
        let (family, collection) = font.family(fonts);
        let weight = if font.bold { DWRITE_FONT_WEIGHT_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
        let style = if font.italic { DWRITE_FONT_STYLE_ITALIC } else { DWRITE_FONT_STYLE_NORMAL };
        let format = fonts.factory.CreateTextFormat(&family, collection, weight, style, DWRITE_FONT_STRETCH_NORMAL, font.size, fonts.locale())?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let letters: Vec<u16> = text.encode_utf16().collect();
        let layout = fonts.factory.CreateTextLayout(&letters, &format, 1e6, 1e6)?;
        if font.spacing != 0.0 {
            let all = DWRITE_TEXT_RANGE { startPosition: 0, length: letters.len() as u32 };
            layout.cast::<IDWriteTextLayout1>()?.SetCharacterSpacing(0.0, font.spacing, 0.0, all)?;
        }
        let mut metrics = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut metrics)?;
        let path = Arc::new(Mutex::new(String::new()));
        // Drawings have units of any size.
        let digits = (3.0 - font.size.log10()).clamp(0.0, 7.0) as usize;
        let tracer: IDWriteTextRenderer = Tracer { path: path.clone(), digits }.into();
        layout.Draw(None, &tracer, 0.0, 0.0)?;
        let path = std::mem::take(&mut *lock(&path));
        Ok((path, metrics.widthIncludingTrailingWhitespace))
    })
}

/// Writes down what letters look like instead of drawing them.
#[implement(IDWriteTextRenderer)]
struct Tracer {
    path: Arc<Mutex<String>>,
    /// Behind the point.
    digits: usize,
}

impl IDWritePixelSnapping_Impl for Tracer_Impl {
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

impl IDWriteTextRenderer_Impl for Tracer_Impl {
    fn DrawGlyphRun(
        &self,
        _: *const c_void,
        x: f32,
        _: f32,
        _: DWRITE_MEASURING_MODE,
        run: *const DWRITE_GLYPH_RUN,
        _: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        unsafe {
            let run = &*run;
            let Some(face) = run.fontFace.as_ref() else { return Ok(()) };
            let sink: ID2D1SimplifiedGeometrySink = Outline { path: self.path.clone(), digits: self.digits, x }.into();
            let (advances, offsets) = (Some(run.glyphAdvances), Some(run.glyphOffsets));
            let is_from_right = run.bidiLevel % 2 == 1;
            face.GetGlyphRunOutline(run.fontEmSize, run.glyphIndices, advances, offsets, run.glyphCount, run.isSideways.as_bool(), is_from_right, &sink)
        }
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

/// Takes the lines and curves of letters that begin at `x`.
#[implement(ID2D1SimplifiedGeometrySink)]
struct Outline {
    path: Arc<Mutex<String>>,
    digits: usize,
    x: f32,
}

impl Outline {
    fn put(&self, what: char, points: &[Vector2]) {
        let (mut path, digits) = (lock(&self.path), self.digits);
        path.push(what);
        for point in points {
            let _ = write!(path, "{:.digits$} {:.digits$} ", point.x + self.x, point.y);
        }
    }
}

impl ID2D1SimplifiedGeometrySink_Impl for Outline_Impl {
    fn SetFillMode(&self, _: D2D1_FILL_MODE) {}

    fn SetSegmentFlags(&self, _: D2D1_PATH_SEGMENT) {}

    fn BeginFigure(&self, start: &Vector2, _: D2D1_FIGURE_BEGIN) {
        self.put('M', &[*start]);
    }

    fn AddLines(&self, points: *const Vector2, count: u32) {
        if count == 0 || points.is_null() {
            return;
        }
        self.put('L', unsafe { std::slice::from_raw_parts(points, count as usize) });
    }

    fn AddBeziers(&self, curves: *const D2D1_BEZIER_SEGMENT, count: u32) {
        if count == 0 || curves.is_null() {
            return;
        }
        for curve in unsafe { std::slice::from_raw_parts(curves, count as usize) } {
            self.put('C', &[curve.point1, curve.point2, curve.point3]);
        }
    }

    fn EndFigure(&self, _: D2D1_FIGURE_END) {
        self.put('Z', &[]);
    }

    fn Close(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::ImagingThread;

    fn nothing(_: &str) -> Option<Bytes> {
        None
    }

    fn read(svg: &str) -> Drawing {
        Drawing::read(svg.as_bytes()).expect(svg)
    }

    /// What Windows is told about the inside of a drawing.
    fn written(inside: &str) -> String {
        let all = read(&format!("<svg width='100' height='100'>{inside}</svg>")).written((100, 100), &nothing).unwrap();
        all.split_once('>').unwrap().1.strip_suffix("</svg>").unwrap().to_string()
    }

    /// Two pixels for each unit.
    fn drawn(inside: &str) -> Pixels {
        read(&format!("<svg viewBox='0 0 100 50'>{inside}</svg>")).draw((200, 100), &nothing, &Control::default()).unwrap()
    }

    /// The edges of what can be seen: left, top, right and bottom.
    fn edges(inside: &str) -> [f32; 4] {
        let pixels = drawn(inside);
        let mut edges = [f32::MAX, f32::MAX, 0.0, 0.0];
        for (i, _) in pixels.data.as_chunks::<4>().0.iter().enumerate().filter(|(_, p)| p[3] > 100) {
            let (x, y) = ((i % 200) as f32 / 2.0, (i / 200) as f32 / 2.0);
            edges = [edges[0].min(x), edges[1].min(y), edges[2].max(x + 0.5), edges[3].max(y + 0.5)];
        }
        edges
    }

    #[test]
    fn drawings_are_recognized() {
        let size = |data: &[u8]| Drawing::read(data).map(|d| d.size());
        let whole = "\u{FEFF}<?xml version='1.0'?>\n<!DOCTYPE svg PUBLIC 'a' 'b' [<!ENTITY x 'y'>]>\n<!-- a --><v:svg xmlns:v='x' width='40' height='30'/>";
        assert_eq!(size(whole.as_bytes()), Some((40.0, 30.0)));
        assert_eq!(size(b"\n  <SVG width=4 height=3>"), Some((4.0, 3.0)));
        // Two bytes for each letter, with a mark at the beginning or without one.
        let wide = |mark: &str, bytes: fn(u16) -> [u8; 2]| format!("{mark}<svg width='4' height='3'/>").encode_utf16().flat_map(bytes).collect::<Vec<u8>>();
        for data in [wide("", u16::to_be_bytes), wide("", u16::to_le_bytes), wide("\u{FEFF}", u16::to_be_bytes), wide("\u{FEFF}", u16::to_le_bytes)] {
            assert_eq!(size(&data), Some((4.0, 3.0)));
        }
        for other in [b"".as_slice(), b"GIF89a", b"\xFF\xD8\xFF\xE0", b"\x89PNG", b"<", b"svg", b"<html><svg/></html>", b"\xEF\xBB\xBF"] {
            assert!(size(other).is_none(), "{other:?}");
        }
        assert!(has_only_pictures("<svg><defs><path/></defs><clipPath id='a'><rect/></clipPath><g><image/></g></svg>"));
        assert!(!has_only_pictures("<defs/><image/><rect/>") && !has_only_pictures("<defs><path/></defs><use/>"));
    }

    #[test]
    fn drawings_say_how_large_they_are() {
        let size = |tag: &str| read(&format!("<svg {tag}/>")).size();
        assert_eq!(size("width='2em' height='1.5ex'"), (32.0, 12.0));
        assert_eq!(size("width='1in' height='72pt' viewBox='0 0 5 5'"), (96.0, 96.0));
        assert_eq!(size("width='50' viewBox='0 0 200 100'"), (50.0, 25.0));
        assert_eq!(size("height='50' viewBox='0,0,200,100'"), (100.0, 50.0));
        // As much as there is, whatever that may be.
        assert_eq!([size("width='100%' height='100%' viewBox='0 0 60 30'"), size("viewBox='0 0 60 30'")], [(2000.0, 1000.0); 2]);
        assert_eq!([size("width='-5' height='NaN'"), size("viewBox='0 0 0 5'"), size("")], [(300.0, 150.0); 3]);
        // Whatever the numbers are, it is a size that a picture can have, with the same proportions if possible.
        assert_eq!(size("width='32768' height='8192'"), (16384.0, 4096.0));
        for tag in [
            "width='1e30' height='1'",
            "viewBox='0 0 1e-38 1e38'",
            "viewBox='0 0 1e38 1e-38'",
            "width='1e-38' viewBox='0 0 1e38 1e-38'",
            "height='99999999999999999999999999999999999999' viewBox='0 0 1e38 1e-38'",
            "width='0.0000001' height='0.0000001'",
        ] {
            let (w, h) = size(tag);
            assert!((1.0..=16384.0).contains(&w) && (1.0..=16384.0).contains(&h), "{tag}: {w} {h}");
        }
        // What is shown of the drawing does not depend on that.
        assert!(read("<svg width='32768' height='8192'/>").written((9, 9), &nothing).unwrap().contains("viewBox=\"0 0 32768 8192\""));
    }

    #[test]
    fn only_words_that_windows_knows_are_written() {
        let css = "<style>/* a */ .a { fill: red; font-size: 10px } #b path { stroke: #123 !important }</style>";
        let tag = "<rect class='a' fill='green' width='2em' height='50%' onclick='x' stroke='inherit'/>";
        assert_eq!(written(&format!("{css}{tag}")), r#"<rect width="20" height="50%" fill="red"></rect>"#);
        let filtered = "<title>x</title><filter id='f'/><g id='b' filter='url(#f)'><a><path d='M0 0' stroke='red' style='fill: blue'/></a></g>";
        assert_eq!(written(&format!("{css}{filtered}")), r##"<g id="b"><g><path d="M0 0" fill="blue" stroke="#123"></path></g></g>"##);
        // Symbols only show where something refers to them, and nothing may refer to what is not there.
        let symbols = "<symbol id='s' viewBox='0 0 1 1'/><symbol id='t'/><use href='#s' x='1ex'/><use xlink:href='#gone'/>";
        let known = r##"<defs><svg id="s" viewBox="0 0 1 1"></svg></defs><defs><g id="t"></g></defs><use x="8" xlink:href="#s"></use><use></use>"##;
        assert_eq!(written(symbols), known);
        assert_eq!(written("<g id='a&quot;&lt;&amp;&#10;'/>"), r#"<g id="a&quot;&lt;&amp; "></g>"#);
        assert_eq!(written("<clipPath id='c'/><g clip-path='url(#c)'/><g clip-path='url(#d)'/>"), r##"<clipPath id="c"></clipPath><g clip-path="url(#c)"></g><g></g>"##);
        // Only lengths depend on the size of the letters.
        let names = "<g id='1em'><path id='2ex' d='M1em 2em' transform='1em'/><rect x='1em' stroke-width='2em' fill='1em'/></g><use href='#1em'/>";
        let same = r##"<g id="1em"><path id="2ex" d="M1em 2em" transform="1em"></path><rect x="16" fill="1em" stroke-width="32"></rect></g><use xlink:href="#1em"></use>"##;
        assert_eq!(written(names), same);
        assert_eq!(written("<rect fill='rgba(1, 2, 3, 0.5)'/>"), r#"<rect fill="rgb(1, 2, 3)" fill-opacity="0.5"></rect>"#);
    }

    #[test]
    fn colors_come_in_many_forms() {
        let drawing = read("<svg><pattern id='p'/><linearGradient id='g'/></svg>");
        let writer = Writer::new(&drawing.0, &nothing, 100.0);
        let paint = |value: &str| writer.paint(value);
        let known = |color: &str, opacity| (color.to_string(), opacity);
        assert_eq!(paint(" url(#g) red"), known("url(#g)", None));
        assert_eq!(paint("url('#p') red"), known("red", None));
        assert_eq!(paint("url(#p)"), known("none", None));
        assert_eq!(paint("url(other.svg#g)"), known("none", None));
        assert_eq!(paint("url(#gone) rgba(1, 2, 3, 50%)"), known("rgb(1, 2, 3)", Some(0.5)));
        assert_eq!(paint("rgb(1 2 3 / 0.25)"), known("rgb(1, 2, 3)", Some(0.25)));
        assert_eq!(paint("rgb(1, 2, 3)"), known("rgb(1, 2, 3)", None));
        assert_eq!([paint("RGBA(1, 2, 3, 0.5)"), paint("Rgb(1 2 3)")], [known("rgb(1, 2, 3)", Some(0.5)), known("rgb(1, 2, 3)", None)]);
        assert_eq!([paint("#ff000033"), paint("#f003")], [known("#ff0000", Some(0.2)), known("#f00", Some(0.2))]);
        assert_eq!([paint("transparent"), paint("currentColor"), paint("#123456")], [known("#000", Some(0.0)), known("currentColor", None), known("#123456", None)]);
    }

    #[test]
    fn references_have_an_end() {
        let draw = |inside: &str| read(&format!("<svg viewBox='0 0 9 9'>{inside}</svg>")).draw((9, 9), &nothing, &Control::default());
        let _thread = ImagingThread::new();
        // Ten times as much with every line. All of it together would take longer than anybody lives.
        let mut many = String::from("<path id='g0' d='M0 0h1v1z'/>");
        for i in 1..=30 {
            many += &format!("<g id='g{i}'>{}</g>", format!("<use href='#g{}'/>", i - 1).repeat(10));
        }
        let clock = std::time::Instant::now();
        assert!(draw(&many).is_err() && draw("<g id='a'><use href='#a'/></g>").is_err());
        assert!(clock.elapsed().as_secs() < 5);
        // A few are what they are for.
        assert!(draw("<path id='a' d='M0 0h1v1z'/><g id='b'><use href='#a'/><use href='#a'/></g><use href='#b'/>").is_ok());
        // Elements as deep in each other as they are read at all, and in those that refer to them.
        let group = |i: usize| {
            let inner = if i == 0 { "<path d='M0 0h9v9z'/>".to_string() } else { format!("<use href='#d{}'/>", i - 1) };
            format!("<g id='d{i}'>{}{inner}{}</g>", "<g>".repeat(180), "</g>".repeat(180))
        };
        assert!(draw(&(0..10).map(group).collect::<String>()).is_ok());
        assert!(draw(&"<g>".repeat(100_000)).is_ok());
        crate::gfx::shutdown();
    }

    /// The words that Windows gets for a drawing of 100 by 100, or nothing if it gets none.
    fn allowed(inside: &str) -> Option<String> {
        read(&format!("<svg viewBox='0 0 100 100'>{inside}</svg>")).written((100, 100), &nothing)
    }

    #[test]
    fn heavy_drawings_are_done_in_time() {
        let _thread = ImagingThread::new();
        let circles = |n: usize| "<circle cx='50' cy='50' r='40'/>".repeat(n);
        let clipped = |n: usize| "<g clip-path='url(#c)'><rect width='100' height='100'/></g>".repeat(n);
        let clip = "<clipPath id='c'><circle cx='50' cy='50' r='40'/></clipPath>";
        let scribble: String = (0..150_000u64).map(|i| format!("L{} {}", i * 7919 % 100, i * 104_729 % 100)).collect();
        let clock = std::time::Instant::now();
        for (inside, is_drawn) in [
            // Twenty thousand of these are too many elements, and fewer are too many clips.
            (format!("{clip}{}", clipped(20_000)), false),
            (format!("{clip}{}", clipped(14_000)), true),
            // The same with a few references.
            (format!("{clip}<g id='a'>{}</g>{}", clipped(100), "<use href='#a'/>".repeat(100)), true),
            (format!("<clipPath id='c'>{}</clipPath>{}", circles(5000), clipped(1000)), true),
            ("<path d='M0 0H100' stroke='red' stroke-dasharray='0.000001'/>".repeat(1000), true),
            (format!("<g stroke='red' stroke-dasharray='0.1'>{}</g>", "<path d='M0 0H100V100H0V0'/>".repeat(9000)), true),
            ("<g transform='scale(.000001)' stroke='red'><path d='M0 0H1e8' stroke-dasharray='1' stroke-width='1e6'/></g>".into(), true),
            (format!("<path d='M0 0{scribble}'/>"), false),
            (format!("<defs><path id='p' d='M0 0{}'/></defs>{}", &scribble[..9998], "<use href='#p'/>".repeat(20_000)), false),
            (format!("<g opacity='.5'>{}</g>", circles(2)).repeat(8000), true),
            (format!("<radialGradient id='g'><stop/></radialGradient><g fill='url(#g)'>{}</g>", circles(20_000)), false),
            (format!("<text y='50'>{}</text>", "산에".repeat(100_000)), true),
            (circles(25_000), true),
        ] {
            let svg = format!("<svg viewBox='0 0 100 100'>{inside}</svg>");
            assert_eq!(read(&svg).draw((300, 300), &nothing, &Control::default()).is_ok(), is_drawn, "{}", svg.chars().take(200).collect::<String>());
        }
        assert!(clock.elapsed().as_secs() < 40, "{:?}", clock.elapsed());
        // Nobody waits for a drawing that is not needed any more.
        let stop = Control::default();
        stop.cancel();
        assert_eq!(read("<svg/>").draw((9, 9), &nothing, &stop).err().map(|e| e.code()), Some(E_ABORT));
        crate::gfx::shutdown();
    }

    #[test]
    fn only_so_much_is_cut_out() {
        let count = |inside: &str| allowed(inside).unwrap().matches("clip-path=").count();
        let clip = |shapes: usize| format!("<clipPath id='c'>{}</clipPath>", "<rect width='9' height='9'/>".repeat(shapes));
        let group = "<g clip-path='url(#c)'><path/></g>";
        assert_eq!([255, 256, 257, 5000].map(|n| count(&format!("{}{}", clip(1), group.repeat(n)))), [255, 256, 256, 256]);
        // Every reference counts, and what nobody refers to does not.
        let many = |n: usize| format!("{}<defs><g id='a'>{}</g></defs>{}", clip(1), group.repeat(20), "<use href='#a'/>".repeat(n));
        assert_eq!([count(&many(0)), count(&many(12)), count(&many(13))], [20, 20, 16]);
        assert_eq!([1, 32, 33].map(|shapes| count(&format!("{}{group}", clip(shapes)))), [1, 1, 0]);
        let nested = |n: usize| count(&format!("{}{}{}", clip(1), "<g clip-path='url(#c)'>".repeat(n), "</g>".repeat(n)));
        assert_eq!([nested(8), nested(9), nested(150)], [8, 8, 8]);
        // Clips that lead back to themselves, directly or in some other way.
        for circle in [
            "<clipPath id='c' clip-path='url(#c)'><rect/></clipPath>",
            "<clipPath id='c' clip-path='url(#d)'><rect/></clipPath><clipPath id='d' clip-path='url(#c)'><rect/></clipPath>",
            "<clipPath id='c'><rect clip-path='url(#c)'/></clipPath>",
            "<clipPath id='c'><use href='#r'/></clipPath><rect id='r' clip-path='url(#c)'/>",
        ] {
            assert_eq!(count(circle), 0, "{circle}");
        }
        // Only the drawing as a whole is left.
        assert_eq!(count("<style>* { clip-path: url(#c) }</style><clipPath id='c'><rect/></clipPath>"), 1);
        assert_eq!(count(&format!("<style>.x {{ clip-path: url(#c) }}</style>{}<g class='x'/>", clip(1))), 1);
    }

    #[test]
    fn gradients_have_an_end() {
        let count = |inside: &str| written(inside).matches("href=").count();
        assert_eq!(count("<linearGradient id='a' href='#a'/>"), 0);
        assert_eq!(count("<linearGradient id='a' href='#b'/><radialGradient id='b' href='#a'/><linearGradient href='#a'/>"), 0);
        assert_eq!(count("<linearGradient id='a' href='#b'/><radialGradient id='b'/><linearGradient href='#a'/><linearGradient href='#r'/><rect id='r'/>"), 2);
        let _thread = ImagingThread::new();
        let filled = "<linearGradient id='a' href='#b'/><linearGradient id='b' href='#a'><stop stop-color='red'/></linearGradient><rect width='100' height='50' fill='url(#b)'/>";
        assert_eq!(drawn(filled).data[..4], [0, 0, 255, 255]);
        crate::gfx::shutdown();
    }

    #[test]
    fn dashes_are_not_too_fine() {
        let dashes = |inside: &str| {
            let all = allowed(inside).unwrap();
            let found = all.split("stroke-dasharray=\"").skip(1).map(|rest| rest.split('"').next().unwrap().to_string());
            found.collect::<Vec<_>>().join("|")
        };
        let pattern = |value: &str| dashes(&format!("<path d='M0 0H9' stroke-dasharray='{value}'/>"));
        // The drawing is 141 from corner to corner.
        assert_eq!(["4 2", "1em,2", "5%", "0.08", "none"].map(pattern), ["4 2", "16 2", "5%", "0.08", "none"]);
        for bad in ["0", "0 0", "0.07", "1e-30", "4 -2", "NaN", "inf", "4 x", "", &"1 ".repeat(65)] {
            assert_eq!(pattern(bad), "none", "{bad}");
        }
        assert_eq!(pattern(&"1 ".repeat(64)).split(' ').count(), 65);
        // What takes too many of them is drawn in one piece, and everything else keeps its own.
        let long = "<path d='M0 0H100V100H0V0' stroke-dasharray='.1'/>";
        assert_eq!(dashes(&format!("<path d='M0 0H9' stroke-dasharray='3'/>{}", long.repeat(30))), ["3"].into_iter().chain([".1"; 24]).chain(["none"; 6]).collect::<Vec<_>>().join("|"));
        assert_eq!(dashes(&format!("<g stroke-dasharray='1'>{}</g>", "<rect width='100' height='100'/>".repeat(300))), "none");
        assert_eq!(dashes("<g stroke-dasharray='1'><g stroke-dasharray='none'><path d='M0 0H1e9'/></g></g>"), "1|none");
        let limit = |value: &str| written(&format!("<g stroke-miterlimit='{value}'/>"));
        let wanted = |limit: &str| format!("<g stroke-miterlimit=\"{limit}\"></g>");
        assert_eq!(["4", "1e9", "0", "x"].map(limit), [wanted("4"), wanted("20"), wanted("1"), "<g></g>".into()]);

        let _thread = ImagingThread::new();
        // "none" has to win over what is around it, and to Windows it has to mean one long line.
        let red = |inside: &str| drawn(&format!("<g stroke='red' stroke-width='100' stroke-dasharray='10'>{inside}</g>")).data.as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
        assert_eq!(red("<path d='M0 0H100' stroke-dasharray='none'/>"), 200 * 100);
        assert_eq!(red("<path d='M0 0H100' stroke-dasharray='0.0001'/>"), 200 * 100);
        assert_eq!(red("<path d='M0 0H100'/>"), 100 * 100);
        crate::gfx::shutdown();
    }

    #[test]
    fn paths_are_measured() {
        let near = |data: &str, wanted: f64| assert!((path_length(data, f64::MAX) - wanted).abs() < 0.01, "{data}: {}", path_length(data, f64::MAX));
        near("M10 10h5v-5L10,5z", 5.0 + 5.0 + 5.0 + 5.0);
        // Whatever follows a move is a line.
        near("m1 1 3 4M50 50m1.5.5-1.5-.5l3e0-4", 5.0 + 1.5f64.hypot(0.5) + 5.0);
        near("M0 0C0 5 5 5 5 0S10-5 10 0", 15.0 + 15.0);
        near("M0 0Q0 5 5 5T10 10", 10.0 + 10.0);
        // Of an arc, the whole circle counts, and the line to its end. Without a radius it is only that line.
        near("M0 0a5 5 0 0110 0", 10.0 + 5.0 * std::f64::consts::TAU);
        near("M0 0a0 0 0 0110 0", 10.0);
        // Arcs that are too small grow until they reach the end.
        near("M0 0A1 1 0 1 0 10 0", 10.0 + 5.0 * std::f64::consts::TAU);
        for odd in ["", "z", "5 5", "M", "M1", "M1 1x", "M1 1L1", "M0 0A1 1 0 2 0 9 9", "M0 0H-", "M0 0H.", "가"] {
            near(odd, 0.0);
        }
        // However far one line goes, it only counts for as much as was allowed.
        assert_eq!(path_length("M0 0H1e9V5", 100.0), 105.0);
        // It is the same length, whatever the units are.
        let writer_scale = |tag: &str| {
            let drawing = read(&format!("<svg viewBox='0 0 100 100'><g {tag}/></svg>"));
            let scale = Writer::new(&drawing.0, &nothing, 141.0).scale_of(drawing.0.children().next().unwrap(), None);
            scale
        };
        assert_eq!(["", "transform='scale(2)'", "transform='translate(9) , scale(-.5, 3)'", "transform='matrix(0 2 -2 0 5 5) scale(2)'"].map(writer_scale), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(writer_scale("viewBox='0 0 1 1' width='20' height='10'"), 20.0);
        let scribble: String = (0..30_000u64).map(|i| format!("L{} {}", i * 7919 % 100, i * 104_729 % 100)).collect();
        let scaled = |by: f32| allowed(&format!("<g transform='scale({by})'><path d='M0 0{scribble}'/></g>")).is_some();
        assert_eq!([scaled(0.1), scaled(2.0)], [true, false]);
        // A map with many little signs, each of which is large where it is written.
        let sign = format!("<symbol id='s' viewBox='0 0 100 100'><path d='M0 0{}'/></symbol>", &scribble[..700]);
        let signs = |size: u32| allowed(&format!("{sign}{}", format!("<use href='#s' width='{size}' height='{size}'/>").repeat(9000))).is_some();
        assert_eq!([signs(2), signs(100)], [true, false]);
        // Lines that reach far out of the drawing are nothing special.
        assert!(allowed(&"<path d='M-1e9 5H1e9'/>".repeat(1000)).is_some());
    }

    #[test]
    fn everything_has_a_limit() {
        let path = |length: usize| format!("<path d='{}'/>", " ".repeat(length));
        assert!(allowed(&path(MOST_OUTLINES)).is_some() && allowed(&path(MOST_OUTLINES + 1)).is_none());
        assert!(allowed(&path(MOST_OUTLINES / 4).repeat(5)).is_none());
        assert!(allowed(&format!("<polygon points='{}'/>", "1 ".repeat(MOST_OUTLINES))).is_none());
        assert!(allowed(&format!("<g id='a'>{}</g>{}", path(1 << 20), "<use href='#a'/>".repeat(40))).is_none());
        assert!(allowed(&"<g/>".repeat(29_990)).is_some() && allowed(&"<g/>".repeat(30_000)).is_none());
        // Long names, and colors that are none.
        let long = "x".repeat(1 << 20);
        assert!(allowed(&format!("<g id='{long}'/>").repeat(17)).is_none());
        assert!(allowed(&format!("<style>g {{ fill: {long} }}</style>{}", "<g/>".repeat(1000))).unwrap().len() < 10_000);
        assert!(Drawing::read(&[b"<svg>".as_slice(), &vec![b' '; 32 << 20]].concat()).is_none());
        assert!(Drawing::read("<svg><a/>".repeat(200_000).as_bytes()).is_none());

        let layers = |n: usize| allowed(&"<g opacity='.5'/><g opacity='1'/>".repeat(n)).unwrap().matches("opacity=\".5\"").count();
        assert_eq!([layers(MOST_LAYERS), layers(MOST_LAYERS + 9)], [MOST_LAYERS; 2]);

        let _thread = ImagingThread::new();
        let letters = |n: usize| {
            let drawing = read(&format!("<svg viewBox='0 0 9 9'><text>{}</text></svg>", "가".repeat(n)));
            let mut writer = Writer::new(&drawing.0, &nothing, 9.0);
            writer.element(drawing.0.children().next().unwrap(), &Font::USUAL);
            (writer.letters, writer.traced.len())
        };
        assert_eq!([letters(9), letters(5000)], [(9, 1), (MOST_LETTERS, 1)]);
        // Letters in places of their own are traced once, and only so many different ones.
        let spread = |different: u32| {
            let all: String = (0..1000).map(|i| format!("<text x='{i}'>{}</text>", char::from_u32(0xAC00 + i % different).unwrap())).collect();
            allowed(&all).unwrap().matches("<path").count()
        };
        assert_eq!([spread(50), spread(1000)], [1000, MOST_TRACED]);
        crate::gfx::shutdown();
    }

    #[test]
    fn letters_stand_where_they_belong() {
        let _thread = ImagingThread::new();
        let near = |edges: [f32; 4], wanted: [f32; 4]| assert!(edges.iter().zip(wanted).all(|(a, b)| (a - b).abs() <= 1.0), "{edges:?} instead of {wanted:?}");
        near(edges("<rect x='10' y='5' width='20' height='10'/>"), [10.0, 5.0, 30.0, 15.0]);
        // An "H" of this font is 14 units wide, and 14 high. A little of the width is empty on both sides.
        let text = |tag: &str, inside: &str| edges(&format!("<g font-family=\"'Not there', Arial\" font-size='20'><text {tag}>{inside}</text></g>"));
        near(text("x='10' y='40'", "H"), [11.6, 25.7, 22.8, 40.0]);
        near(text("x='90' y='40' text-anchor='end'", "\n  H "), [77.2, 25.7, 88.4, 40.0]);
        near(text("x='50' y='40' style='text-anchor: middle'", "HH"), [37.2, 25.7, 62.8, 40.0]);
        near(text("x='50' y='20' dominant-baseline='central' text-anchor='middle'", "H"), [44.4, 12.8, 55.6, 27.2]);
        // Every letter may have a place of its own, or be moved away from it.
        near(text("x='10 80' y='40'", "HH"), [11.6, 25.7, 92.8, 40.0]);
        near(text("x='10' y='20' dy='1em'", "H"), [11.6, 25.7, 22.8, 40.0]);
        near(text("y='20'", "<tspan x='10'>H</tspan><tspan x='60' dy='20'>H</tspan>"), [11.6, 5.7, 72.8, 40.0]);
        near(text("x='10' y='40' letter-spacing='10'", "HH"), [11.6, 25.7, 47.3, 40.0]);
        near(text("x='10' y='40' textLength='43.3'", "HH"), [12.4, 25.7, 50.9, 40.0]);
        near(text("transform='translate(10 40)' style='font: bold 10px Arial'", "H"), [10.7, 32.8, 16.5, 40.0]);
        assert_eq!(edges("<text x='10' y='40'> </text><text/>"), [f32::MAX, f32::MAX, 0.0, 0.0]);

        // Letters have the colors of what is around them, unless they have their own.
        let reds = |inside: &str| drawn(inside).data.as_chunks::<4>().0.iter().filter(|p| p[3] == 255 && p[2] == 255 && p[0] == 0).count();
        assert!(reds("<g fill='#f00'><text y='40' font-size='40'>HH</text></g>") > 100);
        let one = reds("<style>.r { fill: red; font-weight: bold }</style><text y='40' font-size='40'>H<tspan class='r'>H</tspan>H</text>");
        assert!(one > 100 && one < reds("<text y='40' font-size='40' font-weight='700' fill='red'>HHH</text>"));
        crate::gfx::shutdown();
    }

    #[test]
    fn pictures_come_from_other_files() {
        for (data, text) in [("", ""), ("M", "TQ=="), ("Ma", "TWE="), ("Man", "TWFu"), ("\0\0\0\0", "AAAAAA=="), ("Many>?~ÿ", "TWFueT4/fsO/")] {
            assert_eq!((base64(data.as_bytes()).as_str(), from_base64(text)), (text, data.as_bytes().to_vec()));
        }
        assert_eq!([from_base64("T W\nE"), from_base64("T"), from_base64("=!")], [b"Ma".to_vec(), vec![], vec![]]);
        let _thread = ImagingThread::new();
        // A single red pixel, in the simplest format there is.
        let header = [58, 0, 54, 40, 1, 1, 1 | 24 << 16, 0, 4, 0, 0, 0, 0u32];
        let red: Vec<u8> = b"BM".iter().copied().chain(header.iter().flat_map(|n| n.to_le_bytes())).chain([0, 0, 255, 0]).collect();
        let written = base64(&red);
        let find = |path: &str| (path == "a.bmp").then(|| Bytes::new(red.clone()));
        let corners = |picture: &str| {
            let pixels = read(&format!("<svg viewBox='0 0 4 4'>{picture}</svg>")).draw((4, 4), &find, &Control::default()).unwrap().data;
            [pixels[..4].to_vec(), pixels[60..].to_vec()]
        };
        let (full, empty) = (vec![0, 0, 255, 255], vec![0; 4]);
        assert_eq!(corners("<image href='a.bmp' width='2' height='2'/>"), [full.clone(), empty.clone()]);
        // It has a size of its own.
        assert_eq!(corners("<image xlink:href='a.bmp' transform='scale(2)'/>"), [full.clone(), empty.clone()]);
        assert_eq!(corners(&format!("<image href='data:image/png;base64,\n{written}' width='2' height='2'/>")), [full.clone(), empty.clone()]);
        assert_eq!(corners(&format!("<image href='data:image/bmp;base64,{written}'/>")), [full, empty.clone()]);
        let none = "<image href='b.bmp' width='4' height='4'/><image width='4' height='4'/><image href='data:image/png;base64,TWFu' width='4' height='4'/>";
        assert_eq!(corners(none), [empty.clone(), empty]);

        // Pictures of which only the beginning is there. It says how large they are.
        let huge = |side: u32| [b"BM".as_slice(), &[0; 16], &side.to_le_bytes(), &side.to_le_bytes(), &[0; 100]].concat();
        let reads = std::cell::Cell::new(0);
        let find = |path: &str| {
            reads.set(reads.get() + 1);
            let (side, more) = path.split_once('+').unwrap_or((path, "0"));
            Some(Bytes::new([huge(side.parse().ok()?), vec![0; more.parse().ok()?]].concat()))
        };
        let shown = |inside: &str| {
            let all = read(&format!("<svg viewBox='0 0 4 4'>{inside}</svg>")).written((4, 4), &find).unwrap();
            all.matches("base64,").count()
        };
        let image = |name: &str| format!("<image href='{name}' width='4' height='4'/>");
        assert_eq!([shown(&image("4096")), shown(&image("4097"))], [1, 0]);
        // Two of the largest ones are as much as there may be. The file is only read once.
        reads.set(0);
        assert_eq!((shown(&image("4096").repeat(500)), shown(&image("9").repeat(500)), reads.get()), (2, 500, 2));
        let referred = |n: usize| shown(&format!("<defs><g id='a'>{}</g></defs>{}", image("2048"), "<use href='#a'/>".repeat(n)));
        assert_eq!([referred(0), referred(8), referred(9)], [1, 1, 0]);
        assert_eq!([shown(&image("9+8000000").repeat(2)), shown(&image("9+9999999"))], [1, 0]);
        crate::gfx::shutdown();
    }

    /// As they are shown by themselves.
    #[test]
    fn drawings_are_as_sharp_as_the_room_allows() {
        let _thread = ImagingThread::new();
        let shown = |svg: &str, detail| Drawing::of_file(svg.as_bytes()).unwrap().show(detail, &Control::default()).unwrap();
        let line = "<svg width='40' height='20'><rect x='19' width='2' height='20'/></svg>";
        for (detail, size) in [(Detail::Fit(1000, 1000), (1000, 500)), (Detail::Fit(20, 20), (20, 10)), (Detail::Width(400), (400, 200)), (Detail::Thumb(64), (128, 64)), (Detail::Full, (8192, 4096))] {
            let decoded = shown(line, detail);
            let pixels = &decoded.frames[0].0;
            assert_eq!((decoded.width, decoded.height, (pixels.width, pixels.height), decoded.is_drawing, decoded.is_short), (40, 20, size, true, false), "{detail:?}");
            // Black lines on white paper, with hardly anything in between however large it is.
            let row = pixels.data[..size.0 as usize * 4].as_chunks::<4>().0;
            let black = row.iter().filter(|p| **p == [0, 0, 0, 255]).count();
            assert!(row[0] == [255; 4] && black.abs_diff(size.0 as usize / 20) <= 1, "{detail:?}: {black}");
            assert!(row.iter().filter(|p| p[0] != 0 && p[0] != 255).count() <= 2);
        }
        let corner = |svg: &str| <[u8; 4]>::try_from(&shown(svg, Detail::Fit(100, 100)).frames[0].0.data[..4]).unwrap();
        // White signs could not be seen on white paper. What has a ground of its own keeps it.
        assert_eq!(corner("<svg width='40' height='20'><circle cx='20' cy='10' r='9' fill='#fff'/></svg>"), [0x20, 0x20, 0x20, 255]);
        assert_eq!(corner("<svg width='40' height='20'><rect width='40' height='20' fill='#fff'/></svg>"), [255; 4]);
        assert_eq!(corner("<svg width='40' height='20'><rect width='40' height='20' fill='#00f' fill-opacity='.5'/></svg>").map(|n| n / 5), [255 / 5, 127 / 5, 127 / 5, 255 / 5]);
        assert_eq!(corner("<svg width='40' height='20'/>"), [255; 4]);
        // Very long ones keep their proportions as far as that is possible.
        let long = shown("<svg width='10' height='20000'><rect width='10' height='20000'/></svg>", Detail::Width(1000));
        assert!(long.frames[0].0.height <= 16384 && long.frames[0].0.width < 20);

        let packed = crate::inflate::tests::gzipped(line.as_bytes());
        assert_eq!(Drawing::of_file(&packed).unwrap().show(Detail::Fit(80, 80), &Control::default()).unwrap().frames[0].0.width, 80);
        // One that unpacks to more than any drawing has is not unpacked to its end.
        assert!(Drawing::of_file(&packed[..20]).is_none() && Drawing::of_file(&crate::inflate::tests::gzipped(&vec![b' '; LARGEST + 1])).is_none());
        let stop = Control::default();
        stop.cancel();
        assert!(read(line).show(Detail::Full, &stop).is_none());
        // Nothing outside of the file is looked at.
        assert_eq!(corner("<svg width='40' height='20'><image href='C:\\Windows\\Web\\Wallpaper\\Windows\\img0.jpg' width='40' height='20'/></svg>"), [255; 4]);
        crate::gfx::shutdown();
    }

    #[test]
    fn black_lines_are_ink() {
        let _thread = ImagingThread::new();
        let is_ink = |inside: &str| super::is_ink(&drawn(inside));
        assert!(is_ink("<path d='M0 0h50v20z'/>") && is_ink("<text y='20'>x</text>"));
        assert!(!is_ink("<rect width='100' height='50' fill='white'/><path d='M0 0h50v20z'/>"));
        assert!(!is_ink("<path fill='#400' d='M0 0h50v20z'/>"));
        // Nobody writes with that much.
        assert!(!is_ink("<rect width='100' height='50'/>"));
        crate::gfx::shutdown();
    }
}
