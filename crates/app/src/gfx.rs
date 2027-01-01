//! Direct2D surface with a small text engine. All coordinates are in DIPs.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::mem::ManuallyDrop;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dz_engine::lang::is_english;

use windows::core::{implement, s, w, IUnknown, Interface, Result, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY, GENERIC_WRITE, HANDLE, HMODULE, HWND};
use windows::Win32::Globalization::GetUserDefaultLocaleName;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, IAgileObject, IAgileObject_Impl, CLSCTX_INPROC_SERVER, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
use windows::Win32::System::Com::StructuredStorage::PROPBAG2;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WinRT::Pdf::{IPdfRendererNative, PDF_RENDER_PARAMS};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows_numerics::{Matrix3x2, Matrix4x4, Vector2};

use crate::decode;
use crate::theme::icon;
use crate::typeface::{self, Typeface};

// ---- geometry and color ----

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn cx(self) -> f32 {
        self.x + self.w / 2.0
    }

    pub fn cy(self) -> f32 {
        self.y + self.h / 2.0
    }

    pub fn inset(self, d: f32) -> Rect {
        self.inset_xy(d, d)
    }

    pub fn inset_xy(self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, (self.w - 2.0 * dx).max(0.0), (self.h - 2.0 * dy).max(0.0))
    }

    pub fn moved(self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }

    /// A box of the given size in the middle.
    pub fn center(self, w: f32, h: f32) -> Rect {
        Rect::new(self.x + (self.w - w) / 2.0, self.y + (self.h - h) / 2.0, w, h)
    }

    pub fn contains(self, p: (f32, f32)) -> bool {
        p.0 >= self.x && p.0 < self.right() && p.1 >= self.y && p.1 < self.bottom()
    }

    pub fn intersect(self, other: Rect) -> Rect {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        Rect::new(x, y, (self.right().min(other.right()) - x).max(0.0), (self.bottom().min(other.bottom()) - y).max(0.0))
    }

    /// Removes a strip and returns it. The gap stays unused.
    pub fn cut_left(&mut self, w: f32, gap: f32) -> Rect {
        let part = Rect::new(self.x, self.y, w.min(self.w), self.h);
        self.x += w + gap;
        self.w = (self.w - w - gap).max(0.0);
        part
    }

    pub fn cut_right(&mut self, w: f32, gap: f32) -> Rect {
        let part = Rect::new(self.right() - w.min(self.w), self.y, w.min(self.w), self.h);
        self.w = (self.w - w - gap).max(0.0);
        part
    }

    pub fn cut_top(&mut self, h: f32, gap: f32) -> Rect {
        let part = Rect::new(self.x, self.y, self.w, h.min(self.h));
        self.y += h + gap;
        self.h = (self.h - h - gap).max(0.0);
        part
    }

    pub fn cut_bottom(&mut self, h: f32, gap: f32) -> Rect {
        let part = Rect::new(self.x, self.bottom() - h.min(self.h), self.w, h.min(self.h));
        self.h = (self.h - h - gap).max(0.0);
        part
    }

    fn d2d(self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.right(), bottom: self.bottom() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const CLEAR: Color = Color { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
    pub const WHITE: Color = Color::hex(0xFFFFFF);
    pub const BLACK: Color = Color::hex(0x000000);

    pub const fn hex(rgb: u32) -> Color {
        Color {
            r: (rgb >> 16 & 0xFF) as f32 / 255.0,
            g: (rgb >> 8 & 0xFF) as f32 / 255.0,
            b: (rgb & 0xFF) as f32 / 255.0,
            a: 1.0,
        }
    }

    pub const fn alpha(self, a: f32) -> Color {
        Color { a, ..self }
    }

    /// Multiplies the opacity.
    pub fn fade(self, by: f32) -> Color {
        Color { a: self.a * by, ..self }
    }

    pub fn mix(self, other: Color, t: f32) -> Color {
        let t = t.clamp(0.0, 1.0);
        let m = |a: f32, b: f32| a + (b - a) * t;
        // Interpolate premultiplied so that fading from transparent does not turn gray.
        let a = m(self.a, other.a);
        if a <= 0.0 {
            return Color { a: 0.0, ..other };
        }
        Color {
            r: m(self.r * self.a, other.r * other.a) / a,
            g: m(self.g * self.a, other.g * other.a) / a,
            b: m(self.b * self.a, other.b * other.a) / a,
            a,
        }
    }

    fn d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F { r: self.r, g: self.g, b: self.b, a: self.a }
    }
}

// ---- text styles ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub size: f32,
    pub weight: u16,
    /// Digits of equal width, for numbers that change or line up in columns.
    pub tabular: bool,
    pub icon: bool,
}

impl Font {
    pub const fn new(size: f32, weight: u16) -> Font {
        Font { size, weight, tabular: false, icon: false }
    }

    pub const fn tabular(self) -> Font {
        Font { tabular: true, ..self }
    }

    pub const fn icon(size: f32) -> Font {
        Font { size, weight: 400, tabular: false, icon: true }
    }
}

struct CachedText {
    layout: IDWriteTextLayout,
    width: f32,
    height: f32,
    used: Cell<u64>,
}

pub struct Fonts {
    pub factory: IDWriteFactory5,
    /// What everything is written in.
    pub face: Typeface,
    pub system: IDWriteFontCollection,
    icon_family: PCWSTR,
    /// Symbols that are drawn, because that font does not have them.
    drawn: Vec<char>,
    tabular: IDWriteTypography,
    /// What [`locale_for`] says for a Korean window, and for an English one.
    locales: [HSTRING; 2],
}

/// Symbols that not every version of Windows 10 has in its font. Microsoft does not list them for it.
const RARE: [char; 2] = [icon::ZIP, icon::EYE_OFF];

/// The language that Windows chooses fonts and shapes of letters for. Chinese, Japanese and Korean share many of them, but do not
/// write them in the same way. Whoever has set none of these, but reads Korean here, wants the Korean ones.
fn locale_for(user: &str, is_english: bool) -> &str {
    let is_asian = ["ko", "ja", "zh"].contains(&user.split('-').next().unwrap_or_default().to_lowercase().as_str());
    match (is_asian, is_english) {
        (true, _) => user,
        (false, true) if !user.is_empty() => user,
        (false, true) => "en-us",
        (false, false) => "ko-kr",
    }
}

fn user_locale() -> String {
    // LOCALE_NAME_MAX_LENGTH
    let mut name = [0; 85];
    let length = unsafe { GetUserDefaultLocaleName(&mut name) };
    // The end is counted as well, and nothing is 0.
    String::from_utf16_lossy(&name[..(length.max(1) - 1) as usize])
}

/// Missing from the bindings.
const DXGI_STATUS_OCCLUDED: windows::core::HRESULT = windows::core::HRESULT(0x087A_0001);

/// Goes up when there is another font to write with, because what was measured with the last one is wrong then.
static FACES: AtomicU32 = AtomicU32::new(0);

/// Writes with the best font that is there by now. Windows do so from their next frame on. Threads that divide a book go on with
/// the font they have begun with.
pub fn renew_fonts() {
    typeface::forget();
    let _ = with_shared(|shared| {
        shared.fonts = OnceCell::new();
        Ok(())
    });
    FACES.fetch_add(1, Ordering::Relaxed);
}

impl Fonts {
    fn new() -> Result<Fonts> {
        unsafe {
            // All threads get the same one.
            let factory: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut system = None;
            factory.cast::<IDWriteFactory>()?.GetSystemFontCollection(&mut system, false)?;
            let system = system.ok_or(E_FAIL)?;
            let face = typeface::current(&system);
            // Windows 10 has the same symbols in an older font.
            let icon_family = if has_family(&system, w!("Segoe Fluent Icons")) { w!("Segoe Fluent Icons") } else { w!("Segoe MDL2 Assets") };
            let tabular = factory.CreateTypography()?;
            tabular.AddFontFeature(DWRITE_FONT_FEATURE { nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, parameter: 1 })?;
            let drawn = RARE.into_iter().filter(|glyph| !has_glyph(&system, icon_family, *glyph)).collect();
            let user = user_locale();
            let locales = [false, true].map(|is_english| locale_for(&user, is_english).into());
            Ok(Fonts { factory, face, system, icon_family, drawn, tabular, locales })
        }
    }

    /// For everything that does not say itself which language it is in.
    pub fn locale(&self) -> &HSTRING {
        &self.locales[is_english() as usize]
    }

    fn layout(&self, text: &str, font: Font, max_width: f32, lines: Lines) -> Result<CachedText> {
        unsafe {
            let (family, collection) = if font.icon { (self.icon_family, None) } else { (PCWSTR(self.face.family.as_ptr()), Some(&self.face.collection)) };
            let format = self.factory.CreateTextFormat(
                family,
                collection,
                DWRITE_FONT_WEIGHT(font.weight as i32),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font.size,
                self.locale(),
            )?;
            format.SetWordWrapping(match lines {
                Lines::One => DWRITE_WORD_WRAPPING_NO_WRAP,
                Lines::Wrap(..) => DWRITE_WORD_WRAPPING_EMERGENCY_BREAK,
            })?;
            let mut max_height = f32::MAX;
            if let Lines::Wrap(spacing, count, align) = lines {
                format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, spacing, spacing * 0.75)?;
                format.SetTextAlignment(match align {
                    Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                    Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                    Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
                })?;
                max_height = spacing * count as f32 + 0.5;
            }
            if max_width.is_finite() {
                let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                format.SetTrimming(&trimming, &self.factory.CreateEllipsisTrimmingSign(&format)?)?;
            }
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            if matches!(lines, Lines::Wrap(..)) {
                wide = between_words(text, max_width, &|text| self.measure(text, font)).encode_utf16().collect();
            }
            let create = |wide: &[u16]| -> Result<IDWriteTextLayout> {
                let layout = self.factory.CreateTextLayout(wide, &format, max_width.min(1e6), max_height.min(1e6))?;
                if font.tabular {
                    layout.SetTypography(&self.tabular, DWRITE_TEXT_RANGE { startPosition: 0, length: wide.len() as u32 })?;
                }
                Ok(layout)
            };
            let mut layout = create(&wide)?;
            if let Lines::Wrap(_, most, _) = lines {
                // Only a line that goes on ends with "…", so the last one takes along what has no room below it.
                let all = lines_of(&layout)?;
                if let Some((last, before)) = all.get(..most as usize).filter(|shown| shown.len() < all.len()).and_then(<[_]>::split_last) {
                    let end = before.iter().map(|line| line.length).sum::<u32>() + last.length - last.newlineLength;
                    wide[end as usize..].iter_mut().filter(|unit| [10, 13].contains(*unit)).for_each(|unit| *unit = 32);
                    layout = create(&wide)?;
                }
            }
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            Ok(CachedText {
                layout,
                width: metrics.widthIncludingTrailingWhitespace,
                height: metrics.height.min(max_height),
                used: Cell::new(0),
            })
        }
    }

    /// Where every UTF-16 unit of a text begins that only has the line breaks somebody has written, where the last one ends, and how
    /// wide all of it is.
    fn measure(&self, text: &str, font: Font) -> (Vec<f64>, f32) {
        let Ok(text) = self.layout(text, font, f32::INFINITY, Lines::One) else { return Default::default() };
        let mut count = 0;
        // Says that there is not enough room, and how much it takes.
        let _ = unsafe { text.layout.GetClusterMetrics(None, &mut count) };
        let mut clusters = vec![DWRITE_CLUSTER_METRICS::default(); count as usize];
        if unsafe { text.layout.GetClusterMetrics(Some(&mut clusters), &mut count) }.is_err() {
            return Default::default();
        }
        let (mut edges, mut x) = (Vec::with_capacity(clusters.len() + 1), 0.0);
        for cluster in &clusters {
            edges.extend((0..cluster.length).map(|_| x));
            x += cluster.width as f64;
        }
        edges.push(x);
        (edges, text.width)
    }
}

fn lines_of(layout: &IDWriteTextLayout) -> Result<Vec<DWRITE_LINE_METRICS>> {
    let mut count = 0;
    // Says that there is not enough room, and how much it takes.
    let _ = unsafe { layout.GetLineMetrics(None, &mut count) };
    let mut lines = vec![DWRITE_LINE_METRICS::default(); count as usize];
    unsafe { layout.GetLineMetrics(Some(&mut lines), &mut count)? };
    Ok(lines)
}

pub fn has_family(collection: &IDWriteFontCollection, name: PCWSTR) -> bool {
    let (mut index, mut found) = (0, Default::default());
    unsafe { collection.FindFamilyName(name, &mut index, &mut found) }.is_ok() && found.as_bool()
}

fn has_glyph(collection: &IDWriteFontCollection, family: PCWSTR, glyph: char) -> bool {
    let (mut index, mut found) = (0, Default::default());
    unsafe {
        let mut look = || {
            collection.FindFamilyName(family, &mut index, &mut found)?;
            let font = collection.GetFontFamily(index)?.GetFirstMatchingFont(DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)?;
            font.HasCharacter(glyph as u32)
        };
        look().is_ok_and(|has| has.as_bool())
    }
}

/// A font that comes with a book, or the one that was brought here for the program. It is the only one in its collection, so nothing on this computer can be mistaken for it.
///
/// All threads that divide the book use the same one. They may: collections never change, and DirectWrite allows any thread
/// to use them, which is why the bindings declare them as `Send` and `Sync`.
pub struct EmbeddedFont {
    pub collection: IDWriteFontCollection,
    /// What DirectWrite calls it. That comes from the file, and style sheets often have another name for it.
    pub family: HSTRING,
    /// How many bytes it takes up in memory.
    pub size: usize,
    /// Goes last, because the collection reads the font through it.
    _loader: OwnLoader,
}

/// Loaders keep the contents of their fonts until they are unregistered, even if nobody uses those any more. With one for
/// every font, closing a book gives its memory back.
struct OwnLoader(IDWriteFactory5, IDWriteInMemoryFontFileLoader);

impl Drop for OwnLoader {
    fn drop(&mut self) {
        let _ = unsafe { self.0.UnregisterFontFileLoader(&self.1) };
    }
}

/// Keeps the contents of a font for as long as DirectWrite needs them. Without an owner, it would make a copy.
#[implement(IAgileObject)]
struct FontData(#[allow(dead_code)] Arc<Vec<u8>>);

impl IAgileObject_Impl for FontData_Impl {}

impl EmbeddedFont {
    /// The contents of a font without what it was packed in for the web, if it can be used.
    pub fn unpack(data: &Arc<Vec<u8>>, most: usize) -> Result<Arc<Vec<u8>>> {
        let data = unsafe { unpacked(&DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?, data, most)? };
        EmbeddedFont::read(&data, most).map(|_| data)
    }

    /// Reads TrueType and OpenType, and both kinds of files that pack them for the web. `most` is how large it may be,
    /// packed or not. Needs neither COM nor the fonts of this thread.
    pub fn read(data: &Arc<Vec<u8>>, most: usize) -> Result<EmbeddedFont> {
        unsafe {
            // All threads get the same one.
            let factory: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let data = unpacked(&factory, data, most)?;
            let (start, size) = (data.as_ptr(), data.len());
            let loader = factory.CreateInMemoryFontFileLoader()?;
            factory.RegisterFontFileLoader(&loader)?;
            let loader = OwnLoader(factory, loader);
            let factory = &loader.0;
            let owner: IAgileObject = FontData(data).into();
            let file = loader.1.CreateInMemoryFontFileReference(factory, start as _, size as u32, &owner)?;
            let builder = factory.CreateFontSetBuilder()?;
            builder.AddFontFile(&file)?;
            let collection: IDWriteFontCollection = factory.CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?.cast()?;
            if collection.GetFontFamilyCount() == 0 {
                return Err(E_FAIL.into());
            }
            let names = collection.GetFontFamily(0)?.GetFamilyNames()?;
            let mut name = vec![0; names.GetStringLength(0)? as usize + 1];
            names.GetString(0, &mut name)?;
            name.pop();
            Ok(EmbeddedFont { collection, family: HSTRING::from_wide(&name), size, _loader: loader })
        }
    }
}

/// The contents of a font without what it was packed in for the web.
unsafe fn unpacked(factory: &IDWriteFactory5, data: &Arc<Vec<u8>>, most: usize) -> Result<Arc<Vec<u8>>> {
    // Even an empty one has a longer beginning.
    if data.len() < 12 || data.len() > most.min(u32::MAX as usize) {
        return Err(E_FAIL.into());
    }
    let kind = factory.AnalyzeContainerType(data.as_ptr() as _, data.len() as u32);
    if kind == DWRITE_CONTAINER_TYPE_UNKNOWN {
        return Ok(data.clone());
    }
    // Both kinds say in the same place how large they are going to be, so that not everything has to be unpacked.
    let announced = data.get(16..20).and_then(|size| size.try_into().ok()).map(u32::from_be_bytes);
    if announced.is_none_or(|size| size as usize > most) {
        return Err(E_FAIL.into());
    }
    let stream = factory.UnpackFontFile(kind, data.as_ptr() as _, data.len() as u32)?;
    let size = stream.GetFileSize()?;
    if size == 0 || size > most as u64 {
        return Err(E_FAIL.into());
    }
    let (mut start, mut context) = (std::ptr::null_mut(), std::ptr::null_mut());
    stream.ReadFileFragment(&mut start, 0, size, &mut context)?;
    let font = std::slice::from_raw_parts(start as *const u8, size as usize).to_vec();
    stream.ReleaseFileFragment(context);
    Ok(Arc::new(font))
}

/// Lends the fonts of this thread. It must not be asked for them again in the meantime.
pub fn with_fonts<T>(work: impl FnOnce(&Fonts) -> Result<T>) -> Result<T> {
    with_shared(|shared| work(shared.fonts()?))
}

/// DirectWrite begins a new line after each of these.
const BREAKS: [char; 7] = ['\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'];

/// Puts line breaks where a word does not fit any more. DirectWrite itself would also break Korean words apart, and
/// still does that with words that are longer than a line. `measure` is [`Fonts::measure`].
fn between_words(text: &str, max: f32, measure: &dyn Fn(&str) -> (Vec<f64>, f32)) -> String {
    if !text.contains(' ') {
        return text.to_string();
    }
    // Everything is measured at once. Doing so again with every word takes long.
    let edges = measure(text).0;
    let x = |unit: usize| edges.get(unit).or(edges.last()).copied().unwrap_or(0.0);
    let is_too_long = |line: &str, first: usize, end: usize| {
        let rest = max as f64 - (x(end) - x(first));
        // The sum may be a little more or less than what DirectWrite gets for this line alone, and tabs depend on where it begins.
        if rest.abs() < 0.1 || line.contains('\t') { measure(line).1 > max } else { rest < 0.0 }
    };
    let mut result = String::with_capacity(text.len() + 8);
    // Where the next word begins, in bytes and in units.
    let (mut at, mut unit) = (0, 0);
    for paragraph in text.split_inclusive(BREAKS) {
        let (mut line, mut first) = (at..at, unit);
        for word in paragraph.split(' ') {
            let (end, next) = (at + word.len(), unit + word.encode_utf16().count());
            if line.is_empty() {
                (line, first) = (at..end, unit);
            } else if is_too_long(&text[line.start..end], first, next) {
                result.push_str(&text[line]);
                result.push('\n');
                (line, first) = (at..end, unit);
            } else {
                line.end = end;
            }
            (at, unit) = (end + 1, next + 1);
        }
        result.push_str(&text[line]);
        // Nothing comes after the last word.
        (at, unit) = (at - 1, unit - 1);
    }
    result
}

#[derive(Clone, Copy, PartialEq)]
enum Lines {
    One,
    /// Line height, maximum number of lines, alignment.
    Wrap(f32, u32, Align),
}

impl Lines {
    /// What a text is remembered by.
    fn key(self, text: &str, font: Font, max_width: f32) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        (font.size.to_bits(), font.weight, font.tabular, font.icon, max_width.to_bits()).hash(&mut hasher);
        if let Lines::Wrap(height, count, align) = self {
            (height.to_bits(), count, align as u8).hash(&mut hasher);
        }
        FACES.load(Ordering::Relaxed).hash(&mut hasher);
        hasher.finish()
    }
}

// ---- device ----

/// GPU objects shared by all windows.
struct Gpu {
    device: ID2D1Device,
    dxgi_device: IDXGIDevice1,
    dxgi_factory: IDXGIFactory2,
    dcomp: IDCompositionDevice,
    /// There is no graphics card, so the processor has to draw everything.
    is_software: bool,
    /// Changes when the graphics driver restarts and every bitmap is lost.
    generation: u64,
    /// Draws the pages of PDF files.
    pages: OnceCell<IPdfRendererNative>,
}

/// What a chain of pictures has to be, to be drawn on.
const DRAWN_ON: D2D1_BITMAP_OPTIONS = D2D1_BITMAP_OPTIONS(D2D1_BITMAP_OPTIONS_TARGET.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0);

impl Gpu {
    /// Pictures that take each other's place in a window.
    fn new_chain(&self, width: u32, height: u32) -> Result<IDXGISwapChain1> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            ..Default::default()
        };
        unsafe { self.dxgi_factory.CreateSwapChainForComposition(&self.dxgi_device, &desc, None) }
    }

    /// A few black pixels.
    fn new_darkness(&self) -> Result<IDXGISwapChain1> {
        let chain = self.new_chain(8, 8)?;
        unsafe {
            let dc = self.device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTarget(&dc.CreateBitmapFromDxgiSurface(&chain.GetBuffer::<IDXGISurface>(0)?, Some(&bitmap_properties(DRAWN_ON, 1.0)))?);
            dc.BeginDraw();
            dc.Clear(Some(&Color::BLACK.d2d()));
            dc.EndDraw(None, None)?;
            chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(chain)
    }
}

struct Shared {
    factory: ID2D1Factory1,
    /// Not every thread that draws writes something as well.
    fonts: OnceCell<Fonts>,
    gpu: Option<Rc<Gpu>>,
    generation: u64,
}

impl Shared {
    fn fonts(&self) -> Result<&Fonts> {
        if let Some(fonts) = self.fonts.get() {
            return Ok(fonts);
        }
        let fonts = Fonts::new()?;
        Ok(self.fonts.get_or_init(|| fonts))
    }
}

thread_local! {
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

fn with_shared<T>(work: impl FnOnce(&mut Shared) -> Result<T>) -> Result<T> {
    SHARED.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
            *slot = Some(Shared { factory, fonts: OnceCell::new(), gpu: None, generation: 0 });
        }
        work(slot.as_mut().unwrap())
    })
}

/// Microsoft Basic Render Driver on Windows 10 without a GPU driver can report `Flags == 0`, so check its PCI ID as well.
fn is_software_adapter(about: &DXGI_ADAPTER_DESC1) -> bool {
    about.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || (about.VendorId, about.DeviceId) == (0x1414, 0x8c)
}

/// The first of these drivers that works, and whether it leaves all of the work to the processor.
unsafe fn new_device(drivers: &[D3D_DRIVER_TYPE]) -> Result<(IDXGIDevice1, bool)> {
    let mut d3d: Option<ID3D11Device> = None;
    let mut is_software = false;
    for driver in drivers {
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if D3D11CreateDevice(None, *driver, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut d3d), None, None).is_ok() {
            is_software = *driver == D3D_DRIVER_TYPE_WARP;
            break;
        }
    }
    let device: IDXGIDevice1 = d3d.ok_or(E_FAIL)?.cast()?;
    // Without a driver for the graphics card, Windows offers the same renderer as if it were hardware.
    let about = device.GetAdapter().and_then(|adapter| adapter.cast::<IDXGIAdapter1>()?.GetDesc1());
    is_software |= about.is_ok_and(|about| is_software_adapter(&about));
    Ok((device, is_software))
}

fn gpu() -> Result<Rc<Gpu>> {
    gpu_by(&[D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP])
}

/// The one that this thread has already, or else a new one by the first of these drivers that works.
fn gpu_by(drivers: &[D3D_DRIVER_TYPE]) -> Result<Rc<Gpu>> {
    with_shared(|shared| {
        if let Some(gpu) = &shared.gpu {
            return Ok(gpu.clone());
        }
        unsafe {
            let (dxgi_device, is_software) = new_device(drivers)?;
            dxgi_device.SetMaximumFrameLatency(1)?;
            let dxgi_factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
            let device = shared.factory.CreateDevice(&dxgi_device)?;
            let dcomp = DCompositionCreateDevice(&dxgi_device)?;
            shared.generation += 1;
            let gpu = Rc::new(Gpu { device, dxgi_device, dxgi_factory, dcomp, is_software, generation: shared.generation, pages: OnceCell::new() });
            shared.gpu = Some(gpu.clone());
            Ok(gpu)
        }
    })
}

/// Drops the device after the driver reported it as lost. Windows then create new canvases. Another window may have
/// noticed before and have a new device already, so say which canvas does not work any more, if there is one.
pub fn forget_device(lost: Option<&Canvas>) {
    let _ = with_shared(|shared| {
        if lost.is_none_or(|canvas| shared.gpu.as_ref().is_some_and(|gpu| Rc::ptr_eq(gpu, &canvas.gpu))) {
            shared.gpu = None;
        }
        Ok(())
    });
}

/// From here on, this thread draws as if the computer had no graphics card.
#[cfg(test)]
pub fn go_without_card() {
    forget_device(None);
    assert!(gpu_by(&[D3D_DRIVER_TYPE_WARP]).unwrap().is_software);
}

/// Releases everything while the graphics libraries are still loaded. Leaving it to the end of the process crashes them.
pub fn shutdown() {
    SHARED.with(|cell| *cell.borrow_mut() = None);
    WIC.with(|cell| *cell.borrow_mut() = None);
}

/// A vector shape. Independent of the device, so it can be kept.
#[derive(Clone)]
pub struct Shape(ID2D1PathGeometry1);

/// Builds a closed or open shape from figures.
pub fn shape(build: impl FnOnce(&Pen)) -> Shape {
    let made = with_shared(|shared| unsafe {
        let geometry = shared.factory.CreatePathGeometry()?;
        let sink = geometry.Open()?;
        build(&Pen(sink.cast()?));
        sink.Close()?;
        Ok(Shape(geometry))
    });
    made.expect("path geometry")
}

pub struct Pen(ID2D1SimplifiedGeometrySink);

impl Pen {
    /// Straight lines through the points.
    pub fn lines(&self, points: &[(f32, f32)], closed: bool) {
        let points: Vec<Vector2> = points.iter().map(|p| Vector2 { x: p.0, y: p.1 }).collect();
        let Some((first, rest)) = points.split_first() else { return };
        unsafe {
            self.0.BeginFigure(*first, if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
            self.0.AddLines(rest);
            self.0.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
        }
    }
}

/// Pixels of an image on the GPU.
#[derive(Clone)]
pub struct Image {
    bitmap: ID2D1Bitmap1,
    pub width: f32,
    pub height: f32,
    generation: u64,
}

/// Decoded image, premultiplied BGRA.
#[derive(Clone)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Pixels {
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Pixels {
        let row = self.width as usize * 4;
        let data = (y as usize..(y + height) as usize)
            .flat_map(|line| self.data[line * row + x as usize * 4..][..width as usize * 4].iter().copied())
            .collect();
        Pixels { width, height, data }
    }
}

/// A part of some pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Cuts a picture into pieces no larger than `largest` on either side. A graphics card that has just been lost says
/// that it can hold nothing at all, and then there are none.
pub fn pieces(width: u32, height: u32, largest: u32) -> Vec<Piece> {
    if largest == 0 {
        return Vec::new();
    }
    let starts = |length: u32| (0..length).step_by(largest as usize);
    starts(height)
        .flat_map(|y| starts(width).map(move |x| Piece { x, y, width: largest.min(width - x), height: largest.min(height - y) }))
        .collect()
}

enum Surface {
    Window(Layers),
    Offscreen(ID2D1Bitmap1),
}

/// A window has two layers: a film, if there is one, and in front of it everything that is drawn here.
struct Layers {
    swap: IDXGISwapChain1,
    /// Shows what comes out of a player.
    film: IDCompositionVisual,
    /// Black behind it. When the window changes its size, the film follows a little later. Without this, one could see what
    /// Windows has drawn there: buttons of its own, for example.
    ground: IDCompositionVisual,
    /// Which film that is, or 0, where it lies in pixels, and whether somebody has asked for it in this frame.
    shown: Cell<u64>,
    place: Cell<(f32, f32)>,
    asked: Cell<bool>,
    /// Not every graphics card can say how long it takes.
    stopwatch: Option<Box<Stopwatch>>,
    _target: IDCompositionTarget,
}

/// How long the graphics card draws. The processor only tells it what to do and does not notice, except that it has to wait
/// longer for the screen then, and that takes long on a slow screen as well.
struct Stopwatch {
    context: ID3D11DeviceContext,
    /// The answers come a little later, so there are several of them on their way.
    rounds: [Round; 4],
    next: Cell<usize>,
    last: Cell<Duration>,
}

struct Round {
    /// How fast the clock runs, and whether it can be trusted.
    clock: ID3D11Query,
    start: ID3D11Query,
    end: ID3D11Query,
    is_running: Cell<bool>,
    is_asked: Cell<bool>,
}

impl Stopwatch {
    fn new(device: &IDXGIDevice1) -> Result<Stopwatch> {
        let device: ID3D11Device = device.cast()?;
        let query = |kind| {
            let mut query = None;
            unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 }, Some(&mut query))? };
            query.ok_or(windows::core::Error::from(E_FAIL))
        };
        let round = || -> Result<Round> {
            let [clock, start, end] = [query(D3D11_QUERY_TIMESTAMP_DISJOINT)?, query(D3D11_QUERY_TIMESTAMP)?, query(D3D11_QUERY_TIMESTAMP)?];
            Ok(Round { clock, start, end, is_running: Cell::new(false), is_asked: Cell::new(false) })
        };
        let rounds = [round()?, round()?, round()?, round()?];
        Ok(Stopwatch { context: unsafe { device.GetImmediateContext()? }, rounds, next: Cell::new(0), last: Cell::default() })
    }

    fn start(&self) {
        self.look();
        let round = &self.rounds[self.next.get()];
        // The graphics card is that far behind. This frame is not needed to know that it is slow.
        if !round.is_asked.get() {
            unsafe {
                self.context.Begin(&round.clock);
                self.context.End(&round.start);
            }
            round.is_running.set(true);
        }
    }

    fn stop(&self) {
        let round = &self.rounds[self.next.get()];
        if round.is_running.replace(false) {
            unsafe {
                self.context.End(&round.end);
                self.context.End(&round.clock);
            }
            round.is_asked.set(true);
            self.next.set((self.next.get() + 1) % self.rounds.len());
        }
    }

    /// Takes the answers that are there by now, the oldest first, without waiting for any.
    fn look(&self) {
        for step in 0..self.rounds.len() {
            let round = &self.rounds[(self.next.get() + step) % self.rounds.len()];
            if !round.is_asked.get() {
                continue;
            }
            let (mut clock, mut start, mut end) = (D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default(), 0u64, 0u64);
            // Not being there yet is no error, but then nothing is written.
            let good = unsafe {
                self.context.GetData(&round.clock, Some(&mut clock as *mut _ as _), size_of_val(&clock) as u32, 0).is_ok()
                    && self.context.GetData(&round.start, Some(&mut start as *mut _ as _), 8, 0).is_ok()
                    && self.context.GetData(&round.end, Some(&mut end as *mut _ as _), 8, 0).is_ok()
            };
            if good && (clock.Frequency == 0 || start == 0 || end == 0) {
                return;
            }
            round.is_asked.set(false);
            if good && !clock.Disjoint.as_bool() {
                self.last.set(Duration::from_secs_f64(end.saturating_sub(start) as f64 / clock.Frequency as f64));
            }
        }
    }
}

pub struct Canvas {
    gpu: Rc<Gpu>,
    dc: ID2D1DeviceContext,
    brush: ID2D1SolidColorBrush,
    surface: Surface,
    round: ID2D1StrokeStyle1,
    pub scale: f32,
    /// Size in DIPs.
    pub size: (f32, f32),
    pixels: (u32, u32),
    texts: RefCell<HashMap<u64, Rc<CachedText>>>,
    shadows: RefCell<HashMap<(u32, u32), Image>>,
    glows: RefCell<HashMap<u32, Image>>,
    frame: Cell<u64>,
    /// True when consecutive animated frames are too slow for high-quality cubic scaling (e.g. old integrated GPUs).
    fast_draw: Cell<bool>,
    /// This frame is one of many, and nobody looks at it for long.
    moves: Cell<bool>,
}

fn bitmap_properties(options: D2D1_BITMAP_OPTIONS, scale: f32) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        bitmapOptions: options,
        colorContext: ManuallyDrop::new(None),
    }
}

impl Canvas {
    pub fn for_window(hwnd: HWND, width: u32, height: u32, scale: f32) -> Result<Canvas> {
        let gpu = gpu()?;
        unsafe {
            let swap = gpu.new_chain(width, height)?;
            let target = gpu.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let new = || gpu.dcomp.CreateVisual();
            let (root, ground, film, front) = (new()?, new()?, new()?, new()?);
            front.SetContent(&swap)?;
            // It has few pixels, and none of its edges may lie in the window.
            const WIDE: f32 = 4096.0;
            ground.SetTransform2(&Matrix3x2 { m11: WIDE, m22: WIDE, m31: -WIDE, m32: -WIDE, ..Default::default() })?;
            root.AddVisual(&ground, true, None)?;
            root.AddVisual(&film, true, &ground)?;
            root.AddVisual(&front, true, &film)?;
            target.SetRoot(&root)?;
            gpu.dcomp.Commit()?;
            let stopwatch = if gpu.is_software { None } else { Stopwatch::new(&gpu.dxgi_device).ok().map(Box::new) };
            let layers = Layers { swap, film, ground, shown: Cell::new(0), place: Cell::default(), asked: Cell::new(false), stopwatch, _target: target };
            let canvas = Canvas::new(gpu, Surface::Window(layers), width, height, scale)?;
            canvas.attach()?;
            Ok(canvas)
        }
    }

    /// Draws into memory, for screenshots, icons and pictures out of a film.
    pub fn offscreen(width: f32, height: f32, scale: f32) -> Result<Canvas> {
        let gpu = gpu()?;
        let (w, h) = ((width * scale).round() as u32, (height * scale).round() as u32);
        unsafe {
            let dc = gpu.device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let bitmap =
                dc.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET, scale))?;
            let canvas = Canvas::new(gpu, Surface::Offscreen(bitmap.clone()), w, h, scale)?;
            canvas.dc.SetTarget(&bitmap);
            Ok(canvas)
        }
    }

    fn new(gpu: Rc<Gpu>, surface: Surface, width: u32, height: u32, scale: f32) -> Result<Canvas> {
        unsafe {
            let dc = gpu.device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetDpi(96.0 * scale, 96.0 * scale);
            // Subpixel text needs an opaque background, which a translucent window does not have.
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = dc.CreateSolidColorBrush(&Color::BLACK.d2d(), None)?;
            let round = with_shared(|shared| {
                // Better no window than one with nothing to read in it.
                shared.fonts()?;
                let properties = D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    ..Default::default()
                };
                shared.factory.CreateStrokeStyle(&properties, None)
            })?;
            Ok(Canvas {
                gpu,
                dc,
                brush,
                surface,
                round,
                scale,
                size: (width as f32 / scale, height as f32 / scale),
                pixels: (width, height),
                texts: RefCell::default(),
                shadows: RefCell::default(),
                glows: RefCell::default(),
                frame: Cell::new(1),
                fast_draw: Cell::new(false),
                moves: Cell::new(false),
            })
        }
    }

    fn attach(&self) -> Result<()> {
        if let Surface::Window(Layers { swap, .. }) = &self.surface {
            unsafe {
                let buffer: IDXGISurface = swap.GetBuffer(0)?;
                let bitmap = self.dc.CreateBitmapFromDxgiSurface(&buffer, Some(&bitmap_properties(DRAWN_ON, self.scale)))?;
                self.dc.SetTarget(&bitmap);
            }
        }
        Ok(())
    }

    pub fn resize(&mut self, width: u32, height: u32, scale: f32) -> Result<()> {
        if let Surface::Window(Layers { swap, .. }) = &self.surface {
            unsafe {
                self.dc.SetTarget(None);
                swap.ResizeBuffers(0, width.max(1), height.max(1), DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                self.dc.SetDpi(96.0 * scale, 96.0 * scale);
            }
        }
        if scale != self.scale {
            self.shadows.borrow_mut().clear();
        }
        self.scale = scale;
        self.size = (width as f32 / scale, height as f32 / scale);
        self.pixels = (width, height);
        self.attach()
    }

    /// Whether it has this many pixels and this scale already.
    pub fn fits(&self, (width, height): (u32, u32), scale: f32) -> bool {
        (self.pixels, self.scale) == ((width, height), scale)
    }

    fn stopwatch(&self) -> Option<&Stopwatch> {
        if let Surface::Window(layers) = &self.surface { layers.stopwatch.as_deref() } else { None }
    }

    /// How long the graphics card has taken for one of the last frames, not counting any wait for the screen.
    pub fn drawn_in(&self) -> Duration {
        self.stopwatch().map_or(Duration::ZERO, |stopwatch| stopwatch.last.get())
    }

    pub fn begin(&self, background: Color) {
        unsafe {
            self.dc.BeginDraw();
            self.dc.Clear(Some(&Color { r: background.r * background.a, g: background.g * background.a, b: background.b * background.a, a: background.a }.d2d()));
        }
        if let Some(stopwatch) = self.stopwatch() {
            // The graphics card itself waits until the screen has let go of what is drawn on now. That is over once it is cleared.
            let _ = unsafe { self.dc.Flush(None, None) };
            stopwatch.start();
        }
    }

    /// Finishes the frame and shows it. An error means the device is gone.
    pub fn end(&self, wait: bool) -> Result<Shown> {
        self.finish()?;
        self.show(wait)
    }

    /// Everything has been drawn. Nobody has waited for the screen until here.
    pub fn finish(&self) -> Result<()> {
        unsafe { self.dc.EndDraw(None, None)? };
        if let Some(stopwatch) = self.stopwatch() {
            stopwatch.stop();
        }
        self.forget_old_texts();
        Ok(())
    }

    /// Shows what was finished, and may wait until the screen has done so.
    pub fn show(&self, wait: bool) -> Result<Shown> {
        if let Surface::Window(Layers { swap, film, ground, shown, asked, .. }) = &self.surface {
            if !asked.replace(false) && shown.replace(0) != 0 {
                unsafe {
                    film.SetContent(None)?;
                    ground.SetContent(None)?;
                    self.gpu.dcomp.Commit()?;
                }
            }
            let result = unsafe { swap.Present(wait as u32, DXGI_PRESENT(0)) };
            result.ok()?;
            if result == DXGI_STATUS_OCCLUDED {
                return Ok(Shown::Hidden);
            }
        }
        Ok(Shown::Visible)
    }

    /// Shows the pictures that a player puts into a swap chain of its own, behind everything that is drawn here. They can be
    /// seen wherever this frame stays empty. Like anything else, a film has to be there in every frame. Each one needs a `key`
    /// of its own, because handles are used again. `area` has the size that the player was told, see [`Canvas::pixels_in`].
    pub fn film(&self, key: u64, handle: HANDLE, area: Rect) -> Result<()> {
        let Surface::Window(Layers { film, ground, shown, place, asked, .. }) = &self.surface else { return Err(E_FAIL.into()) };
        let at = ((area.x * self.scale).round(), (area.y * self.scale).round());
        if shown.get() != key || place.get() != at {
            unsafe {
                if shown.get() != key {
                    film.SetContent(&self.gpu.dcomp.CreateSurfaceFromHandle(handle)?)?;
                }
                if shown.get() == 0 {
                    ground.SetContent(&self.gpu.new_darkness()?)?;
                }
                film.SetOffsetX2(at.0)?;
                film.SetOffsetY2(at.1)?;
                self.gpu.dcomp.Commit()?;
            }
            shown.set(key);
            place.set(at);
        }
        asked.set(true);
        Ok(())
    }

    /// Everything that is drawn on.
    #[cfg(test)]
    pub fn whole(&self) -> Rect {
        Rect::new(0.0, 0.0, self.size.0, self.size.1)
    }

    /// How many pixels there are in an area, next to each other and below each other.
    pub fn pixels_in(&self, area: Rect) -> (u32, u32) {
        let across = |from: f32, to: f32| ((to * self.scale).round() - (from * self.scale).round()).max(0.0) as u32;
        (across(area.x, area.right()), across(area.y, area.bottom()))
    }

    fn forget_old_texts(&self) {
        let frame = self.frame.get();
        self.frame.set(frame + 1);
        if frame.is_multiple_of(240) {
            self.texts.borrow_mut().retain(|_, t| t.used.get() + 240 > frame);
        }
    }

    /// Reads back an offscreen canvas as premultiplied BGRA.
    pub fn read_pixels(&self) -> Result<Pixels> {
        let Surface::Offscreen(bitmap) = &self.surface else { return Err(E_FAIL.into()) };
        let size = unsafe { bitmap.GetPixelSize() };
        // First of all, because without enough memory for it the rest is of no use.
        let mut data = room_for(size.width, size.height)?;
        read_rows(&self.dc, bitmap, self.scale, |row| data.extend_from_slice(row))?;
        Ok(Pixels { width: size.width, height: size.height, data })
    }

    // ---- drawing ----

    /// Aligns a coordinate with the device pixels.
    pub fn snap(&self, v: f32) -> f32 {
        (v * self.scale).round() / self.scale
    }

    pub fn snapped(&self, r: Rect) -> Rect {
        let (x, y) = (self.snap(r.x), self.snap(r.y));
        Rect::new(x, y, self.snap(r.right()) - x, self.snap(r.bottom()) - y)
    }

    fn solid(&self, color: Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&color.d2d()) };
        &self.brush
    }

    pub fn fill(&self, rect: Rect, radius: f32, color: Color) {
        if color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let rect = self.snapped(rect).d2d();
        unsafe {
            if radius <= 0.0 {
                self.dc.FillRectangle(&rect, self.solid(color));
            } else {
                self.dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }, self.solid(color));
            }
        }
    }

    /// Border inside the rectangle, one device pixel wide by default.
    pub fn border(&self, rect: Rect, radius: f32, color: Color, width: f32) {
        if color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let width = (width * self.scale).round().max(1.0) / self.scale;
        let rect = self.snapped(rect).inset(width / 2.0).d2d();
        let radius = (radius - width / 2.0).max(0.0);
        unsafe {
            self.dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }, self.solid(color), width, None);
        }
    }

    fn gradient_brush(&self, from: (f32, f32), to: (f32, f32), stops: &[(f32, Color)]) -> Result<ID2D1LinearGradientBrush> {
        let stops: Vec<_> = stops.iter().map(|(position, color)| D2D1_GRADIENT_STOP { position: *position, color: color.d2d() }).collect();
        let points = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: Vector2 { x: from.0, y: from.1 },
            endPoint: Vector2 { x: to.0, y: to.1 },
        };
        unsafe {
            let target: ID2D1RenderTarget = self.dc.cast()?;
            let collection = target.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
            target.CreateLinearGradientBrush(&points, None, &collection)
        }
    }

    pub fn gradient(&self, rect: Rect, radius: f32, from: (f32, f32), to: (f32, f32), stops: &[(f32, Color)]) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        if let Ok(brush) = self.gradient_brush(from, to, stops) {
            let rect = self.snapped(rect).d2d();
            unsafe { self.dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }, &brush) };
        }
    }

    /// Light around a point.
    pub fn glow(&self, center: (f32, f32), radius: f32, color: Color) {
        if radius * self.scale > 48.0 {
            return self.wide_glow(center, radius, color);
        }
        let stops = [
            D2D1_GRADIENT_STOP { position: 0.0, color: color.d2d() },
            D2D1_GRADIENT_STOP { position: 0.5, color: color.fade(0.35).d2d() },
            D2D1_GRADIENT_STOP { position: 1.0, color: color.alpha(0.0).d2d() },
        ];
        let center = Vector2 { x: center.0, y: center.1 };
        let properties = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
            center,
            gradientOriginOffset: Vector2::default(),
            radiusX: radius,
            radiusY: radius,
        };
        unsafe {
            let Ok(target) = self.dc.cast::<ID2D1RenderTarget>() else { return };
            let Ok(collection) = target.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) else { return };
            if let Ok(brush) = target.CreateRadialGradientBrush(&properties, None, &collection) {
                self.dc.FillEllipse(&D2D1_ELLIPSE { point: center, radiusX: radius, radiusY: radius }, &brush);
            }
        }
    }

    /// A plain gradient this large and faint would show as rings, so a little noise hides the steps.
    fn wide_glow(&self, center: (f32, f32), radius: f32, color: Color) {
        // A few sizes are enough for all.
        let size = (radius * 2.0 * self.scale / 64.0).ceil() as u32 * 64;
        let known = self.glows.borrow().get(&size).cloned();
        let image = match known {
            Some(image) => image,
            None => {
                let Some(image) = self.upload(&glow_pixels(size)) else { return };
                let mut glows = self.glows.borrow_mut();
                if glows.len() > 6 {
                    glows.clear();
                }
                glows.insert(size, image.clone());
                image
            }
        };
        let rect = Rect::new(center.0 - radius, center.1 - radius, radius * 2.0, radius * 2.0).d2d();
        unsafe {
            self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            self.dc.FillOpacityMask(&image.bitmap, self.solid(color), Some(&rect), None);
            self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn circle(&self, center: (f32, f32), radius: f32, color: Color) {
        let ellipse = D2D1_ELLIPSE { point: Vector2 { x: center.0, y: center.1 }, radiusX: radius, radiusY: radius };
        unsafe { self.dc.FillEllipse(&ellipse, self.solid(color)) };
    }

    pub fn ring(&self, center: (f32, f32), radius: f32, color: Color, width: f32) {
        let ellipse = D2D1_ELLIPSE { point: Vector2 { x: center.0, y: center.1 }, radiusX: radius, radiusY: radius };
        unsafe { self.dc.DrawEllipse(&ellipse, self.solid(color), width, None) };
    }

    pub fn line(&self, from: (f32, f32), to: (f32, f32), color: Color, width: f32) {
        let (a, b) = (Vector2 { x: from.0, y: from.1 }, Vector2 { x: to.0, y: to.1 });
        unsafe { self.dc.DrawLine(a, b, self.solid(color), width, &self.round) };
    }

    pub fn shape(&self, shape: &Shape, color: Color) {
        unsafe { self.dc.FillGeometry(&shape.0, self.solid(color), None) };
    }

    pub fn shape_gradient(&self, shape: &Shape, from: (f32, f32), to: (f32, f32), stops: &[(f32, Color)]) {
        if let Ok(brush) = self.gradient_brush(from, to, stops) {
            unsafe { self.dc.FillGeometry(&shape.0, &brush, None) };
        }
    }

    pub fn outline(&self, shape: &Shape, color: Color, width: f32) {
        unsafe { self.dc.DrawGeometry(&shape.0, self.solid(color), width, &self.round) };
    }

    /// Runs `draw` with everything outside of `rect` cut off.
    pub fn clip(&self, rect: Rect, draw: impl FnOnce()) {
        unsafe { self.dc.PushAxisAlignedClip(&self.snapped(rect).d2d(), D2D1_ANTIALIAS_MODE_ALIASED) };
        draw();
        unsafe { self.dc.PopAxisAlignedClip() };
    }

    pub fn push_clip(&self, rect: Rect) {
        unsafe { self.dc.PushAxisAlignedClip(&self.snapped(rect).d2d(), D2D1_ANTIALIAS_MODE_ALIASED) };
    }

    pub fn pop_clip(&self) {
        unsafe { self.dc.PopAxisAlignedClip() };
    }

    /// Runs `draw` as one translucent layer cut to a rounded rectangle.
    pub fn layer(&self, rect: Rect, radius: f32, opacity: f32, draw: impl FnOnce()) {
        let rect = self.snapped(rect);
        let mask = if radius > 0.0 {
            let rounded = D2D1_ROUNDED_RECT { rect: rect.d2d(), radiusX: radius, radiusY: radius };
            with_shared(|s| unsafe { s.factory.CreateRoundedRectangleGeometry(&rounded) }).ok().and_then(|g| g.cast::<ID2D1Geometry>().ok())
        } else {
            None
        };
        let mut parameters = D2D1_LAYER_PARAMETERS1 {
            contentBounds: rect.d2d(),
            geometricMask: ManuallyDrop::new(mask),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity,
            opacityBrush: ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS1_NONE,
        };
        unsafe {
            self.dc.PushLayer(&parameters, None);
            draw();
            self.dc.PopLayer();
            ManuallyDrop::drop(&mut parameters.geometricMask);
        }
    }

    /// Runs `draw` scaled around a point and then moved.
    pub fn transformed(&self, scale: f32, around: (f32, f32), offset: (f32, f32), draw: impl FnOnce()) {
        let mut before = Matrix3x2::default();
        unsafe {
            self.dc.GetTransform(&mut before);
            let matrix = Matrix3x2 {
                m11: scale,
                m12: 0.0,
                m21: 0.0,
                m22: scale,
                m31: around.0 * (1.0 - scale) + offset.0,
                m32: around.1 * (1.0 - scale) + offset.1,
            };
            self.dc.SetTransform(&(matrix * before));
        }
        draw();
        unsafe { self.dc.SetTransform(&before) };
    }

    /// Runs `draw` turned to the right by quarters around a point.
    pub fn turned(&self, quarters: u8, around: (f32, f32), draw: impl FnOnce()) {
        if quarters.is_multiple_of(4) {
            return draw();
        }
        let (sin, cos) = [(0.0, 1.0), (1.0, 0.0), (0.0, -1.0), (-1.0, 0.0)][quarters as usize % 4];
        let mut before = Matrix3x2::default();
        unsafe {
            self.dc.GetTransform(&mut before);
            let matrix = Matrix3x2 {
                m11: cos,
                m12: sin,
                m21: -sin,
                m22: cos,
                m31: around.0 - around.0 * cos + around.1 * sin,
                m32: around.1 - around.0 * sin - around.1 * cos,
            };
            self.dc.SetTransform(&(matrix * before));
        }
        draw();
        unsafe { self.dc.SetTransform(&before) };
    }

    // ---- images ----

    /// Whether the processor has to draw everything, because there is no graphics card that could, or a slow integrated
    /// GPU cannot keep up with expensive effects. Whatever moves should be simpler then.
    pub fn is_software(&self) -> bool {
        self.gpu.is_software || self.fast_draw.get()
    }

    /// Whether there is no graphics card at all, so that every frame takes time away from whatever else the processor does. A
    /// graphics card that is slow for a while does not count, unlike for [`Canvas::is_software`].
    pub fn has_no_card(&self) -> bool {
        self.gpu.is_software
    }

    /// Switches to simpler scaling for frames that move when consecutive ones cannot keep up on a slow GPU.
    pub fn set_fast_draw(&self, fast: bool, moves: bool) {
        self.fast_draw.set(fast);
        self.moves.set(moves);
    }

    /// Whether this frame does not look as good as it could, because it is only one of many. The last one of them must not stay.
    pub fn is_rough(&self) -> bool {
        !self.gpu.is_software && self.fast_draw.get() && self.moves.get()
    }

    /// How pictures are scaled on the screen. For the processor, the best way takes about ten times as long. A graphics card has
    /// the time for it as soon as nothing moves, however slow it is.
    fn smooth(&self) -> D2D1_INTERPOLATION_MODE {
        if self.gpu.is_software || self.is_rough() { D2D1_INTERPOLATION_MODE_LINEAR } else { D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC }
    }

    /// Longest side of a bitmap that the graphics card can hold.
    pub fn largest_image(&self) -> u32 {
        unsafe { self.dc.GetMaximumBitmapSize() }
    }

    /// Draws into a rectangle that is already aligned with the pixels. `sharp` shows enlarged pixels as squares.
    pub fn image_part(&self, image: &Image, rect: Rect, opacity: f32, sharp: bool) {
        if self.owns(image) {
            let mode = if sharp { D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { self.smooth() };
            unsafe { self.dc.DrawBitmap(&image.bitmap, Some(&rect.d2d()), opacity, mode, None, None) };
        }
    }

    /// Fills everything with a color that is not empty in the image. The rectangle has to be aligned with the pixels.
    pub fn stamp(&self, image: &Image, rect: Rect, color: Color) {
        if self.owns(image) {
            self.hard_edged(|| unsafe { self.dc.FillOpacityMask(&image.bitmap, self.solid(color), Some(&rect.d2d()), None) });
        }
    }

    /// Draws some columns of an image, not aligned with the pixels, for things that move.
    pub fn image_columns(&self, image: &Image, columns: (f32, f32), rect: Rect, opacity: f32) {
        if self.owns(image) {
            let source = D2D_RECT_F { left: columns.0, top: 0.0, right: columns.1, bottom: image.height };
            unsafe { self.dc.DrawBitmap(&image.bitmap, Some(&rect.d2d()), opacity, D2D1_INTERPOLATION_MODE_LINEAR, Some(&source), None) };
        }
    }

    /// Draws some columns of an image as a flat strip that stands in space. `place` turns positions on the strip,
    /// which has the given size, into positions in the window.
    pub fn image_in_space(&self, image: &Image, columns: (f32, f32), size: (f32, f32), place: &Matrix4x4, opacity: f32) {
        if self.owns(image) && opacity > 0.0 {
            let target = D2D_RECT_F { left: 0.0, top: 0.0, right: size.0, bottom: size.1 };
            let source = D2D_RECT_F { left: columns.0, top: 0.0, right: columns.1, bottom: image.height };
            unsafe {
                self.dc.DrawBitmap(&image.bitmap, Some(&target), opacity, D2D1_INTERPOLATION_MODE_LINEAR, Some(&source), Some(place));
            }
        }
    }

    /// Runs `draw` without smoothing edges, so that shapes next to each other have no pixels in common.
    pub fn hard_edged(&self, draw: impl FnOnce()) {
        unsafe { self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED) };
        draw();
        unsafe { self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
    }

    /// An image of what `draw` puts into `rect`, which has to be aligned with the pixels. Nothing may be cut off or
    /// drawn as a layer at the time.
    pub fn record(&self, rect: Rect, draw: impl FnOnce()) -> Option<Image> {
        let size = D2D_SIZE_U { width: (rect.w * self.scale).round() as u32, height: (rect.h * self.scale).round() as u32 };
        if size.width == 0 || size.height == 0 || size.width.max(size.height) > self.largest_image() {
            return None;
        }
        let mut before = Matrix3x2::default();
        unsafe {
            let bitmap = self.dc.CreateBitmap(size, None, 0, &bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET, 1.0)).ok()?;
            let target = self.dc.GetTarget().ok()?;
            self.dc.GetTransform(&mut before);
            self.dc.SetTarget(&bitmap);
            self.dc.SetTransform(&Matrix3x2 { m31: -rect.x, m32: -rect.y, ..Matrix3x2::identity() });
            self.dc.Clear(None);
            draw();
            self.dc.SetTarget(&target);
            self.dc.SetTransform(&before);
            Some(Image { bitmap, width: size.width as f32, height: size.height as f32, generation: self.gpu.generation })
        }
    }

    pub fn upload(&self, pixels: &Pixels) -> Option<Image> {
        self.upload_piece(pixels, Piece { x: 0, y: 0, width: pixels.width, height: pixels.height })
    }

    /// Takes a piece straight out of a large picture, without copying it first.
    pub fn upload_piece(&self, pixels: &Pixels, piece: Piece) -> Option<Image> {
        let Piece { x, y, width, height } = piece;
        let row = pixels.width.checked_mul(4)?;
        let is_inside = x.checked_add(width)? <= pixels.width && y.checked_add(height)? <= pixels.height;
        if !is_inside || width == 0 || height == 0 || pixels.data.len() < row as usize * pixels.height as usize {
            return None;
        }
        let start = &pixels.data[y as usize * row as usize + x as usize * 4..];
        let properties = bitmap_properties(D2D1_BITMAP_OPTIONS_NONE, 1.0);
        // The rows of the piece lie as far apart as those of the whole picture.
        let bitmap = unsafe { self.dc.CreateBitmap(D2D_SIZE_U { width, height }, Some(start.as_ptr() as _), row, &properties) }.ok()?;
        Some(Image { bitmap, width: width as f32, height: height as f32, generation: self.gpu.generation })
    }

    /// Changes when the graphics device was replaced and every image is lost.
    pub fn generation(&self) -> u64 {
        self.gpu.generation
    }

    /// False after the graphics device was replaced; the image must then be uploaded again.
    pub fn owns(&self, image: &Image) -> bool {
        image.generation == self.gpu.generation
    }

    pub fn image(&self, image: &Image, rect: Rect, opacity: f32) {
        if self.owns(image) {
            let rect = self.snapped(rect).d2d();
            unsafe { self.dc.DrawBitmap(&image.bitmap, Some(&rect), opacity, self.smooth(), None, None) };
        }
    }

    /// Fills a rounded rectangle with the middle part of an image. `zoom` 1 just covers it.
    pub fn image_cover(&self, image: &Image, rect: Rect, radius: f32, zoom: f32, opacity: f32) {
        if !self.owns(image) {
            return;
        }
        let rect = self.snapped(rect);
        let scale = (rect.w / image.width).max(rect.h / image.height) * zoom;
        let properties = D2D1_BITMAP_BRUSH_PROPERTIES1 {
            extendModeX: D2D1_EXTEND_MODE_CLAMP,
            extendModeY: D2D1_EXTEND_MODE_CLAMP,
            interpolationMode: self.smooth(),
        };
        let placement = D2D1_BRUSH_PROPERTIES {
            opacity,
            transform: Matrix3x2 {
                m11: scale,
                m12: 0.0,
                m21: 0.0,
                m22: scale,
                m31: rect.cx() - image.width * scale / 2.0,
                m32: rect.cy() - image.height * scale / 2.0,
            },
        };
        unsafe {
            if let Ok(brush) = self.dc.CreateBitmapBrush(&image.bitmap, Some(&properties), Some(&placement)) {
                let rounded = D2D1_ROUNDED_RECT { rect: rect.d2d(), radiusX: radius, radiusY: radius };
                self.dc.FillRoundedRectangle(&rounded, &brush);
            }
        }
    }

    /// Soft black shadow around a rounded rectangle.
    pub fn shadow(&self, rect: Rect, radius: f32, blur: f32, opacity: f32) {
        let px = |v: f32| (v * self.scale).round();
        let (corner, spread) = (px(radius).max(1.0), px(blur).max(1.0));
        let key = (corner as u32, spread as u32);
        let cached = self.shadows.borrow().get(&key).cloned();
        let image = match cached {
            Some(image) => image,
            None => {
                let Some(image) = self.upload(&shadow_pixels(corner as usize, spread as usize)) else { return };
                self.shadows.borrow_mut().insert(key, image.clone());
                image
            }
        };
        // Nine-patch: corners stay as they are, the middle row and column are stretched.
        let edge = corner + spread * 2.0;
        let rect = self.snapped(rect);
        let outer = rect.inset(-spread / self.scale);
        let e = (edge / self.scale).min(outer.w / 2.0).min(outer.h / 2.0);
        let xs = [outer.x, outer.x + e, outer.right() - e, outer.right()];
        let ys = [outer.y, outer.y + e, outer.bottom() - e, outer.bottom()];
        let src = [0.0, edge, edge + 1.0, image.width];
        for row in 0..3 {
            for column in 0..3 {
                let target = D2D_RECT_F { left: xs[column], top: ys[row], right: xs[column + 1], bottom: ys[row + 1] };
                let source = D2D_RECT_F { left: src[column], top: src[row], right: src[column + 1], bottom: src[row + 1] };
                if target.right > target.left && target.bottom > target.top {
                    unsafe {
                        self.dc.DrawBitmap(&image.bitmap, Some(&target), opacity, D2D1_INTERPOLATION_MODE_LINEAR, Some(&source), None);
                    }
                }
            }
        }
    }

    // ---- text ----

    fn cached(&self, text: &str, font: Font, max_width: f32, lines: Lines) -> Option<Rc<CachedText>> {
        let key = lines.key(text, font, max_width);
        self.known(key).or_else(|| {
            let entry = Rc::new(with_shared(|s| s.fonts()?.layout(text, font, max_width, lines)).ok()?);
            entry.used.set(self.frame.get());
            self.texts.borrow_mut().insert(key, entry.clone());
            Some(entry)
        })
    }

    /// One that somebody has asked for a short time ago.
    fn known(&self, key: u64) -> Option<Rc<CachedText>> {
        let entry = self.texts.borrow().get(&key).cloned()?;
        entry.used.set(self.frame.get());
        Some(entry)
    }

    pub fn text_width(&self, text: &str, font: Font) -> f32 {
        self.cached(text, font, f32::INFINITY, Lines::One).map_or(0.0, |t| t.width)
    }

    /// One line, vertically centered, cut off with "…" when too long. Returns the drawn width.
    pub fn text(&self, rect: Rect, text: &str, font: Font, align: Align, color: Color) -> f32 {
        if text.is_empty() || rect.w <= 0.0 {
            return 0.0;
        }
        let Some(mut entry) = self.cached(text, font, f32::INFINITY, Lines::One) else { return 0.0 };
        if entry.width > rect.w + 0.5 {
            match self.cached(text, font, rect.w.floor(), Lines::One) {
                Some(shorter) => entry = shorter,
                None => return 0.0,
            }
        }
        let x = match align {
            Align::Left => rect.x,
            Align::Center => rect.x + (rect.w - entry.width).max(0.0) / 2.0,
            Align::Right => rect.right() - entry.width.min(rect.w),
        };
        self.draw_layout(&entry.layout, (x, rect.y + (rect.h - entry.height) / 2.0), color);
        entry.width.min(rect.w)
    }

    /// Wrapped text from the top. Returns its height.
    #[allow(clippy::too_many_arguments)]
    pub fn paragraph(&self, rect: Rect, text: &str, font: Font, align: Align, color: Color, line: f32, max_lines: u32) -> f32 {
        let Some(entry) = self.cached(text, font, rect.w.max(1.0).floor(), Lines::Wrap(line, max_lines, align)) else { return 0.0 };
        if color.a > 0.0 {
            self.draw_layout(&entry.layout, (rect.x, rect.y), color);
        }
        entry.height
    }

    pub fn paragraph_height(&self, width: f32, text: &str, font: Font, line: f32, max_lines: u32) -> f32 {
        self.paragraph(Rect::new(0.0, 0.0, width, 0.0), text, font, Align::Left, Color::CLEAR, line, max_lines)
    }

    /// What [`Canvas::paragraph_height`] can say at once, because it has been asked before.
    pub fn known_height(&self, width: f32, text: &str, font: Font, line: f32, max_lines: u32) -> Option<f32> {
        self.known(Lines::Wrap(line, max_lines, Align::Left).key(text, font, width.max(1.0).floor())).map(|entry| entry.height)
    }

    pub fn icon(&self, rect: Rect, glyph: char, size: f32, color: Color) {
        if glyph == icon::MARK {
            return self.ribbon(rect, size, color);
        }
        if RARE.contains(&glyph) && with_shared(|shared| Ok(shared.fonts()?.drawn.contains(&glyph))).unwrap_or(false) {
            return self.rare_icon(rect, glyph, size, color);
        }
        let mut buffer = [0; 4];
        self.text(rect, glyph.encode_utf8(&mut buffer), Font::icon(size), Align::Center, color);
    }

    /// Drawn with lines as thin as those of the other icons.
    fn ribbon(&self, rect: Rect, size: f32, color: Color) {
        let (w, h, line) = (size * 0.62, size * 0.86, size * 0.066);
        let (x, y) = (self.snap(rect.cx() - w / 2.0) + line / 2.0, self.snap(rect.cy() - h / 2.0) + line / 2.0);
        let ribbon = shape(|pen| pen.lines(&[(x, y), (x + w, y), (x + w, y + h), (x + w / 2.0, y + h - w * 0.48), (x, y + h)], true));
        self.outline(&ribbon, color, line);
    }

    /// One of [`RARE`], with lines as thin as those of the font.
    fn rare_icon(&self, rect: Rect, glyph: char, size: f32, color: Color) {
        let line = size * 0.066;
        let (w, h) = (size * 0.92, size * 0.74);
        let (x, y) = (self.snap(rect.cx() - w / 2.0) + line / 2.0, self.snap(rect.cy() - h / 2.0) + line / 2.0);
        if glyph == icon::EYE_OFF {
            // The eye itself is in every version.
            self.icon(rect, icon::EYE, size, color);
            return self.line((x + w * 0.14, y - h * 0.08), (x + w * 0.86, y + h * 1.08), color, line * 1.3);
        }
        // A folder with a zipper.
        let top = y + h * 0.18;
        let folder = shape(|pen| pen.lines(&[(x, y), (x + w * 0.34, y), (x + w * 0.46, top), (x + w, top), (x + w, y + h), (x, y + h)], true));
        self.outline(&folder, color, line);
        let (middle, tooth) = (x + w * 0.72, w * 0.09);
        for i in 0..3 {
            let (side, down) = (if i % 2 == 0 { -tooth } else { tooth }, top + h * (0.12 + 0.13 * i as f32));
            self.line((middle, down), (middle + side, down), color, line);
        }
        let pull = Rect::new(middle - tooth, top + h * 0.5, tooth * 2.0, h * 0.18);
        self.outline(&shape(|pen| pen.lines(&[(pull.x, pull.y), (pull.right(), pull.y), (pull.right(), pull.bottom()), (pull.x, pull.bottom())], true)), color, line);
    }

    /// A color of its own for parts of a layout.
    pub fn brush(&self, color: Color) -> Option<ID2D1SolidColorBrush> {
        unsafe { self.dc.CreateSolidColorBrush(&color.d2d(), None) }.ok()
    }

    pub fn draw_layout(&self, layout: &IDWriteTextLayout, at: (f32, f32), color: Color) {
        let origin = Vector2 { x: self.snap(at.0), y: self.snap(at.1) };
        unsafe { self.dc.DrawTextLayout(origin, layout, self.solid(color), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT) };
    }

    /// X position of the gap before UTF-16 position `at`.
    pub fn caret_x(&self, text: &str, font: Font, at: usize) -> f32 {
        let Some(entry) = self.cached(text, font, f32::INFINITY, Lines::One) else { return 0.0 };
        let (mut x, mut y, mut metrics) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
        let _ = unsafe { entry.layout.HitTestTextPosition(at as u32, false, &mut x, &mut y, &mut metrics) };
        x
    }

    /// UTF-16 position closest to `x`.
    pub fn caret_at(&self, text: &str, font: Font, x: f32) -> usize {
        let Some(entry) = self.cached(text, font, f32::INFINITY, Lines::One) else { return 0 };
        let (mut trailing, mut inside, mut metrics) = Default::default();
        let _ = unsafe { entry.layout.HitTestPoint(x, 0.0, &mut trailing, &mut inside, &mut metrics) };
        let metrics: DWRITE_HIT_TEST_METRICS = metrics;
        metrics.textPosition as usize + if trailing.as_bool() { metrics.length as usize } else { 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Visible,
    /// The window is covered or minimized, so presenting does not wait for the screen.
    Hidden,
}

/// Round spot of light as an opacity mask.
fn glow_pixels(size: u32) -> Pixels {
    let half = size as f32 / 2.0;
    let mut noise = 0x9E37_79B9u32;
    let mut data = vec![0u8; (size * size * 4) as usize];
    for (i, pixel) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = ((i as u32 % size) as f32 + 0.5 - half, (i as u32 / size) as f32 + 0.5 - half);
        let t = (x * x + y * y).sqrt() / half;
        if t < 1.0 {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let level = 255.0 * (1.0 - t).powi(2) * (1.0 + 0.6 * t);
            // The mask is drawn with a third of its strength or less, so the noise has to be stronger than one step.
            let shake = (noise as f32 / u32::MAX as f32 - 0.5) * 3.2 * level.min(1.0);
            pixel.fill((level + shake).round().clamp(0.0, 255.0) as u8);
        }
    }
    Pixels { width: size, height: size, data }
}

/// Blurred rounded square with one stretchable pixel in the middle.
fn shadow_pixels(corner: usize, spread: usize) -> Pixels {
    let edge = corner + spread * 2;
    let size = edge * 2 + 1;
    let (lo, hi) = (spread as f32, (size - spread) as f32);
    let radius = corner as f32;
    let mut alpha = vec![0.0f32; size * size];
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            // Distance outside of the rounded square.
            let dx = (lo + radius - px).max(px - (hi - radius)).max(0.0);
            let dy = (lo + radius - py).max(py - (hi - radius)).max(0.0);
            alpha[y * size + x] = (radius - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
        }
    }
    let sigma = spread as f32 / 2.6;
    let kernel: Vec<f32> = (0..=spread * 2).map(|i| (-((i as f32 - spread as f32).powi(2)) / (2.0 * sigma * sigma)).exp()).collect();
    let sum: f32 = kernel.iter().sum();
    for horizontal in [true, false] {
        let source = alpha.clone();
        for y in 0..size {
            for x in 0..size {
                let mut value = 0.0;
                for (i, weight) in kernel.iter().enumerate() {
                    let shift = i as isize - spread as isize;
                    let (sx, sy) = if horizontal { (x as isize + shift, y as isize) } else { (x as isize, y as isize + shift) };
                    if (0..size as isize).contains(&sx) && (0..size as isize).contains(&sy) {
                        value += weight * source[sy as usize * size + sx as usize];
                    }
                }
                alpha[y * size + x] = value / sum;
            }
        }
    }
    let data = alpha.iter().flat_map(|a| [0, 0, 0, (a * 255.0).round() as u8]).collect();
    Pixels { width: size as u32, height: size as u32, data }
}

// ---- image files ----

thread_local! {
    static WIC: RefCell<Option<IWICImagingFactory>> = const { RefCell::new(None) };
}

/// Imaging factory of this thread. COM must be initialized.
pub fn wic() -> Result<IWICImagingFactory> {
    WIC.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? });
        }
        Ok(slot.clone().unwrap())
    })
}

/// Pixels of a Windows icon handle.
pub fn icon_pixels(icon: windows::Win32::UI::WindowsAndMessaging::HICON) -> Result<Pixels> {
    unsafe {
        let wic = wic()?;
        let converter = wic.CreateFormatConverter()?;
        let icon = wic.CreateBitmapFromHICON(icon)?;
        converter.Initialize(&icon, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut width, mut height) = (0, 0);
        converter.GetSize(&mut width, &mut height)?;
        let mut data = vec![0; width as usize * height as usize * 4];
        converter.CopyPixels(std::ptr::null(), width * 4, &mut data)?;
        Ok(Pixels { width, height, data })
    }
}

/// Pixels of a drawing in SVG, as large as asked for. COM must be initialized.
pub fn draw_svg(svg: &[u8], width: u32, height: u32) -> Result<Pixels> {
    let wic = wic()?;
    with_shared(|shared| unsafe {
        let bitmap = wic.CreateBitmap(width, height, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let properties = D2D1_RENDER_TARGET_PROPERTIES { dpiX: 96.0, dpiY: 96.0, ..Default::default() };
        let target: ID2D1DeviceContext5 = shared.factory.CreateWicBitmapRenderTarget(&bitmap, &properties)?.cast()?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromMemory(svg)?;
        let document = target.CreateSvgDocument(&stream, D2D_SIZE_F { width: width as f32, height: height as f32 })?;
        target.BeginDraw();
        target.Clear(None);
        target.DrawSvgDocument(&document);
        target.EndDraw(None, None)?;
        let mut data = vec![0; width as usize * height as usize * 4];
        bitmap.CopyPixels(std::ptr::null(), width * 4, &mut data)?;
        Ok(Pixels { width, height, data })
    })
}

#[cfg(test)]
thread_local! {
    /// As if there was no memory left for anything that [`Canvas::read_pixels`] brings back on this very thread.
    pub static NO_ROOM: Cell<bool> = const { Cell::new(false) };
}

/// Empty, with room for all pixels of a picture. `Vec::with_capacity` would end the program if there is not enough memory.
fn room_for(width: u32, height: u32) -> Result<Vec<u8>> {
    #[cfg(test)]
    if NO_ROOM.get() {
        return Err(E_OUTOFMEMORY.into());
    }
    let count = (width as usize).checked_mul(4).and_then(|row| row.checked_mul(height as usize)).ok_or(E_OUTOFMEMORY)?;
    let mut data = Vec::new();
    data.try_reserve_exact(count).map_err(|_| E_OUTOFMEMORY)?;
    Ok(data)
}

/// Brings the rows of a picture back from the graphics card, from top to bottom.
fn read_rows(dc: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, scale: f32, mut take: impl FnMut(&[u8])) -> Result<()> {
    unsafe {
        let size = bitmap.GetPixelSize();
        let options = D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
        let copy = dc.CreateBitmap(size, None, 0, &bitmap_properties(options, scale))?;
        copy.CopyFromBitmap(None, bitmap, None)?;
        let mapped = copy.Map(D2D1_MAP_OPTIONS_READ)?;
        for y in 0..size.height as usize {
            take(std::slice::from_raw_parts(mapped.bits.add(y * mapped.pitch as usize), size.width as usize * 4));
        }
        copy.Unmap()
    }
}

/// The part of Windows that draws PDF files. It is looked up only now, because this program has to start without it, too.
fn page_renderer(device: &IDXGIDevice1) -> Result<IPdfRendererNative> {
    type Create = unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut std::ffi::c_void) -> windows::core::HRESULT;
    // It stays loaded, so once is enough for all threads and graphics cards.
    static CREATE: OnceLock<Create> = OnceLock::new();
    unsafe {
        let create = match CREATE.get() {
            Some(create) => *create,
            None => {
                let library = LoadLibraryExW(w!("windows.data.pdf.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
                let found: Create = std::mem::transmute(GetProcAddress(library, s!("PdfCreateRenderer")).ok_or(E_FAIL)?);
                *CREATE.get_or_init(|| found)
            }
        };
        let mut renderer = std::ptr::null_mut();
        create(device.cast::<IDXGIDevice>()?.as_raw(), &mut renderer).ok()?;
        if renderer.is_null() {
            return Err(E_FAIL.into());
        }
        Ok(IPdfRendererNative::from_raw(renderer))
    }
}

/// Draws a page of a PDF file onto white paper, with exactly this many pixels.
pub fn draw_page(page: &IUnknown, width: u32, height: u32) -> Result<Pixels> {
    /// Graphics cards have a limit for the size of pictures, and not all of them have much memory. Larger pages come in
    /// several pieces.
    const LARGEST: u32 = 4096;
    // First of all, because without enough memory for it the rest is of no use.
    let row = width as usize * 4;
    let mut data = row.checked_mul(height as usize).and_then(decode::zeroed).ok_or(E_OUTOFMEMORY)?;
    let gpu = gpu()?;
    let renderer = match gpu.pages.get() {
        Some(renderer) => renderer,
        None => {
            let renderer = page_renderer(&gpu.dxgi_device)?;
            gpu.pages.get_or_init(|| renderer)
        }
    };
    unsafe {
        let dc = gpu.device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let white = Color::WHITE.d2d();
        let how = PDF_RENDER_PARAMS { DestinationWidth: width, DestinationHeight: height, BackgroundColor: D2D_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, IgnoreHighContrast: 1, ..Default::default() };
        for piece in pieces(width, height, LARGEST) {
            let size = D2D_SIZE_U { width: piece.width, height: piece.height };
            let bitmap = dc.CreateBitmap(size, None, 0, &bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET, 1.0))?;
            dc.SetTarget(&bitmap);
            dc.BeginDraw();
            dc.Clear(Some(&white));
            dc.SetTransform(&Matrix3x2::translation(-(piece.x as f32), -(piece.y as f32)));
            let drawn = renderer.RenderPageToDeviceContext(page, &dc, Some(&how));
            dc.EndDraw(None, None)?;
            dc.SetTarget(None);
            drawn?;
            let mut at = piece.y as usize * row + piece.x as usize * 4;
            read_rows(&dc, &bitmap, 1.0, |pixels| {
                data[at..at + pixels.len()].copy_from_slice(pixels);
                at += row;
            })?;
        }
    }
    Ok(Pixels { width, height, data })
}

/// A PNG file with these pixels. COM must be initialized.
pub fn png(pixels: &Pixels) -> Result<Vec<u8>> {
    encoded(&GUID_ContainerFormatPng, |encoder| unsafe { write_frame(encoder, pixels) })
}

/// The same as a JPEG file, where nothing can be transparent: whatever is lies on white paper. `quality` goes from 0 to 1.
pub fn jpeg(pixels: &Pixels, quality: f32) -> Result<Vec<u8>> {
    encoded(&GUID_ContainerFormatJpeg, |encoder| unsafe { write_flat_frame(encoder, pixels, quality) })
}

/// A file of this kind in the memory.
fn encoded(format: &GUID, write: impl FnOnce(&IWICBitmapEncoder) -> Result<()>) -> Result<Vec<u8>> {
    unsafe {
        let stream = SHCreateMemStream(None).ok_or(E_FAIL)?;
        let wic = wic()?;
        let encoder = wic.CreateEncoder(format, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        write(&encoder)?;
        let mut about = STATSTG::default();
        stream.Stat(&mut about, STATFLAG_NONAME)?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut data = decode::zeroed(about.cbSize as usize).ok_or(E_OUTOFMEMORY)?;
        let mut read = 0;
        stream.Read(data.as_mut_ptr() as _, data.len() as u32, Some(&mut read)).ok()?;
        data.truncate(read as usize);
        Ok(data)
    }
}

/// Writes straight-alpha PNG.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub fn encode_png(pixels: &Pixels, path: &Path) -> Result<()> {
    unsafe {
        let wic = wic()?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        write_frame(&encoder, pixels)
    }
}

/// The only picture of a new file.
unsafe fn write_frame(encoder: &IWICBitmapEncoder, pixels: &Pixels) -> Result<()> {
    let mut frame = None;
    encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
    let frame = frame.ok_or(E_FAIL)?;
    frame.Initialize(None)?;
    frame.SetSize(pixels.width, pixels.height)?;
    let mut format = GUID_WICPixelFormat32bppBGRA;
    frame.SetPixelFormat(&mut format)?;
    // Some rows at a time. All of them would need as much memory as the picture itself again.
    let row = pixels.width as usize * 4;
    let rows = ((1 << 20) / row.max(1)).clamp(1, pixels.height.max(1) as usize);
    let mut straight = decode::zeroed(rows * row).ok_or(E_OUTOFMEMORY)?;
    for strip in pixels.data.chunks(rows * row) {
        let straight = &mut straight[..strip.len()];
        straight.copy_from_slice(strip);
        for p in straight.as_chunks_mut::<4>().0 {
            let a = p[3] as u32;
            if a > 0 && a < 255 {
                for c in &mut p[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        frame.WritePixels((strip.len() / row) as u32, row as u32, straight)?;
    }
    frame.Commit()?;
    encoder.Commit()
}

/// The only picture of a new JPEG file.
unsafe fn write_flat_frame(encoder: &IWICBitmapEncoder, pixels: &Pixels, quality: f32) -> Result<()> {
    let (mut frame, mut options) = (None, None);
    encoder.CreateNewFrame(&mut frame, &mut options)?;
    let (frame, options) = (frame.ok_or(E_FAIL)?, options.ok_or(E_FAIL)?);
    let mut name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
    let option = PROPBAG2 { pstrName: PWSTR(name.as_mut_ptr()), ..Default::default() };
    options.Write(1, &option, &VARIANT::from(quality.clamp(0.0, 1.0)))?;
    frame.Initialize(&options)?;
    frame.SetSize(pixels.width, pixels.height)?;
    let mut format = GUID_WICPixelFormat24bppBGR;
    frame.SetPixelFormat(&mut format)?;
    if format != GUID_WICPixelFormat24bppBGR {
        return Err(E_FAIL.into());
    }
    // Some rows at a time, as above.
    let (row, flat_row) = (pixels.width as usize * 4, pixels.width as usize * 3);
    let rows = ((1 << 20) / row.max(1)).clamp(1, pixels.height.max(1) as usize);
    let mut flat = decode::zeroed(rows * flat_row).ok_or(E_OUTOFMEMORY)?;
    for strip in pixels.data.chunks(rows * row) {
        let flat = &mut flat[..strip.len() / 4 * 3];
        for (to, from) in flat.as_chunks_mut::<3>().0.iter_mut().zip(strip.as_chunks::<4>().0) {
            // The colors are as dark as they are transparent already, so only the paper is missing.
            let paper = 255 - from[3];
            *to = [from[0], from[1], from[2]].map(|c| c.saturating_add(paper));
        }
        frame.WritePixels((strip.len() / row) as u32, flat_row as u32, flat)?;
    }
    frame.Commit()?;
    encoder.Commit()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn a_picture_that_has_no_room_is_an_error() {
        let data = room_for(1921, 1081).unwrap();
        assert!(data.is_empty() && data.capacity() >= 1921 * 1081 * 4);
        // More bytes than can be counted, and more than any computer has.
        for (width, height) in [(u32::MAX, u32::MAX), (u32::MAX, 1 << 20)] {
            assert_eq!(room_for(width, height).unwrap_err().code(), E_OUTOFMEMORY, "{width}x{height}");
        }
    }

    /// A font that is part of every Windows. It knows no Korean.
    pub fn consolas() -> Arc<Vec<u8>> {
        let folder = std::env::var_os("SystemRoot").unwrap();
        Arc::new(std::fs::read(Path::new(&folder).join(r"Fonts\consola.ttf")).unwrap())
    }

    /// Packs a font for the web, without making anything smaller.
    pub fn woff(font: &[u8]) -> Vec<u8> {
        let short = |at: usize| u16::from_be_bytes([font[at], font[at + 1]]);
        let long = |at: usize| u32::from_be_bytes(font[at..at + 4].try_into().unwrap());
        let count = short(4) as usize;
        let (mut list, mut tables) = (Vec::new(), Vec::new());
        // Signed fonts have their signature at the end, and that one does not have to be there.
        let entries: Vec<usize> = (0..count).map(|i| 12 + i * 16).filter(|at| &font[*at..at + 4] != b"DSIG").collect();
        for at in &entries {
            let (offset, length) = (long(at + 8), long(at + 12));
            let place = 44 + entries.len() * 20 + tables.len();
            list.extend_from_slice(&font[*at..at + 4]);
            for number in [place as u32, length, length, long(at + 4)] {
                list.extend_from_slice(&number.to_be_bytes());
            }
            tables.extend_from_slice(&font[offset as usize..(offset + length) as usize]);
            tables.resize(tables.len().next_multiple_of(4), 0);
        }
        let whole = 12 + entries.len() * 16 + tables.len();
        let mut all = b"wOFF".to_vec();
        all.extend_from_slice(&font[..4]);
        all.extend_from_slice(&((44 + list.len() + tables.len()) as u32).to_be_bytes());
        all.extend_from_slice(&(entries.len() as u16).to_be_bytes());
        all.extend_from_slice(&[0, 0]);
        all.extend_from_slice(&(whole as u32).to_be_bytes());
        all.resize(44, 0);
        [all, list, tables].concat()
    }

    #[test]
    fn books_bring_their_fonts() {
        const MOST: usize = 32 << 20;
        let font = consolas();
        let read = EmbeddedFont::read(&font, MOST).unwrap();
        assert_eq!((read.family.to_string_lossy(), read.size), ("Consolas".into(), font.len()));
        assert!(has_family(&read.collection, PCWSTR(read.family.as_ptr())));
        let packed = Arc::new(woff(&font));
        assert_eq!(&packed[..4], b"wOFF");
        let unpacked = EmbeddedFont::read(&packed, MOST).unwrap();
        assert!(unpacked.family == read.family && unpacked.size > font.len() / 2);

        // Whatever is wrong with a font, there is only none.
        let mut huge = packed.to_vec();
        huge[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        let odd = [Vec::new(), b"x".to_vec(), vec![0; 5000], b"<html>nothing here</html>".to_vec(), b"wOFF".to_vec(), b"wOF2 and nothing else in it".to_vec()];
        let cut = [font[..font.len() / 3].to_vec(), font[..300].to_vec(), packed[..packed.len() / 2].to_vec(), huge];
        for (number, data) in odd.into_iter().chain(cut).enumerate() {
            assert!(EmbeddedFont::read(&Arc::new(data), MOST).is_err(), "{number}");
        }
        assert!(EmbeddedFont::read(&font, font.len() - 1).is_err() && EmbeddedFont::read(&packed, font.len() / 2).is_err());
    }

    #[test]
    fn fonts_go_away_with_their_book() {
        let font = consolas();
        let read = EmbeddedFont::read(&font, usize::MAX).unwrap();
        with_fonts(|fonts| unsafe {
            let (weight, style, stretch) = (DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL);
            let format = fonts.factory.CreateTextFormat(&read.family, &read.collection, weight, style, stretch, 20.0, w!("ko-kr"))?;
            fonts.factory.CreateTextLayout(&[65, 66], &format, 100.0, 100.0)?.GetMetrics(&mut DWRITE_TEXT_METRICS::default())
        })
        .unwrap();
        // Nobody makes a copy, and nobody holds on to it.
        assert_eq!(Arc::strong_count(&font), 2);
        drop(read);
        assert_eq!(Arc::strong_count(&font), 1);
        shutdown();
    }

    /// Every PDF file and every book has a thread of its own, and each of them would keep seven megabytes until the end if the
    /// font is not one of Windows.
    #[test]
    fn all_threads_share_the_font_of_the_program() {
        let look = || {
            let found = with_fonts(|fonts| {
                assert!(has_family(&fonts.face.collection, PCWSTR(fonts.face.family.as_ptr())));
                Ok(fonts.face.collection.as_raw() as usize)
            });
            shutdown();
            found.unwrap()
        };
        let here = look();
        let there: Vec<usize> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(look)).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        assert_eq!(there, [here; 8]);
    }

    /// They are written a few rows at a time.
    #[test]
    fn pictures_in_files_are_complete() {
        let _imaging = decode::ImagingThread::new();
        let pixel = |i: u32| {
            let alpha = i % 256;
            // No color is brighter than that.
            [i / 256 % (alpha + 1), i / 7 % (alpha + 1), i / 3 % (alpha + 1), alpha].map(|n| n as u8)
        };
        let (width, height) = (701, 1013);
        let pixels = Pixels { width, height, data: (0..width * height).flat_map(pixel).collect() };
        let see = |file: Vec<u8>| decode::decode_exactly(&file, crate::loader::Detail::Full).unwrap().frames.swap_remove(0).0;
        let seen = see(png(&pixels).unwrap());
        assert!((seen.width, seen.height) == (width, height) && seen.data == pixels.data);
        // A JPEG is never quite the same, and this one is mostly noise. Without the paper, it would be dark.
        let (seen, light) = (see(jpeg(&pixels, 1.0).unwrap()), |data: &[u8]| data.iter().map(|b| *b as u64).sum::<u64>() / data.len() as u64);
        let flat: Vec<u8> = pixels.data.as_chunks::<4>().0.iter().flat_map(|p| [255 - p[3] + p[0], 255 - p[3] + p[1], 255 - p[3] + p[2], 255]).collect();
        assert!((seen.width, seen.height) == (width, height) && light(&seen.data).abs_diff(light(&flat)) <= 2, "{} {}", light(&seen.data), light(&flat));
    }

    #[test]
    fn better_photos_take_more_room() {
        let _imaging = decode::ImagingThread::new();
        let pixels = Pixels { width: 320, height: 200, data: (0..320u32 * 200).flat_map(|i| [(i * 7) as u8, (i / 320) as u8, (i % 320) as u8, 255]).collect() };
        let [poor, usual, best] = [0.3, 0.9, 1.0].map(|quality| jpeg(&pixels, quality).unwrap().len());
        assert!(poor < usual && usual < best, "{poor} {usual} {best}");
    }

    #[test]
    fn fonts_are_only_there_for_those_who_write() {
        let has_fonts = || with_shared(|shared| Ok(shared.fonts.get().is_some())).unwrap();
        shape(|pen| pen.lines(&[(0.0, 0.0), (1.0, 1.0)], false));
        assert!(gpu().is_ok() && !has_fonts());
        with_fonts(|_| Ok(())).unwrap();
        assert!(has_fonts());
        shutdown();
    }

    #[test]
    fn the_processor_draws_in_a_simpler_way() {
        assert!(unsafe { new_device(&[D3D_DRIVER_TYPE_WARP]) }.unwrap().1);
        let c = Canvas::offscreen(40.0, 40.0, 1.0).unwrap();
        assert_eq!(c.smooth() == D2D1_INTERPOLATION_MODE_LINEAR, c.is_software());
        // Every way of drawing a picture has to accept that.
        let image = c.upload(&Pixels { width: 80, height: 80, data: vec![255; 80 * 80 * 4] }).unwrap();
        let ways: [fn(&Canvas, &Image); 3] =
            [|c, i| c.image(i, c.whole(), 1.0), |c, i| c.image_part(i, c.whole(), 1.0, false), |c, i| c.image_cover(i, c.whole(), 0.0, 1.0, 1.0)];
        for draw in ways {
            c.begin(Color::BLACK);
            draw(&c, &image);
            c.end(false).unwrap();
            assert_eq!(c.read_pixels().unwrap().data[(20 * 40 + 20) * 4..][..4], [255; 4]);
        }
        drop((image, c));
        shutdown();
    }

    /// Whoever looks at a picture for a while wants to see all of it, however slow the graphics card is.
    #[test]
    fn only_what_moves_is_drawn_in_a_simpler_way() {
        let c = Canvas::offscreen(40.0, 40.0, 1.0).unwrap();
        for (fast, moves) in [(false, false), (false, true), (true, false), (true, true)] {
            c.set_fast_draw(fast, moves);
            let is_simple = c.smooth() == D2D1_INTERPOLATION_MODE_LINEAR;
            assert_eq!((is_simple, c.is_rough()), if c.gpu.is_software { (true, false) } else { (fast && moves, fast && moves) });
            // A page that is about to be turned has not moved yet.
            assert_eq!(c.is_software(), c.gpu.is_software || fast);
        }
        drop(c);
        shutdown();
    }

    #[test]
    fn a_slow_graphics_card_is_still_one() {
        go_without_card();
        let c = Canvas::offscreen(40.0, 40.0, 1.0).unwrap();
        assert!(c.has_no_card() && c.is_software());
        drop(c);
        // The next one is what this computer really has.
        forget_device(None);
        let c = Canvas::offscreen(40.0, 40.0, 1.0).unwrap();
        let has_no_card = c.has_no_card();
        c.set_fast_draw(true, true);
        assert_eq!((c.has_no_card(), c.is_software()), (has_no_card, true));
        drop(c);
        shutdown();
    }

    #[test]
    fn letters_are_those_of_the_reader() {
        // Whoever has set a language that shares its letters with others gets those of that one.
        for user in ["ko-KR", "ja-JP", "zh-TW", "zh-Hans-CN", "ko", "JA-jp"] {
            assert_eq!([false, true].map(|is_english| locale_for(user, is_english)), [user, user]);
        }
        assert_eq!(["en-US", "de-DE", "kok-IN", ""].map(|user| locale_for(user, false)), ["ko-kr"; 4]);
        assert_eq!(["en-US", "de-DE", "kok-IN", ""].map(|user| locale_for(user, true)), ["en-US", "de-DE", "kok-IN", "en-us"]);
        // What Windows says is a name and nothing else.
        let user = user_locale();
        assert!(user.len() >= 2 && user.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)), "{user:?}");
        with_fonts(|fonts| {
            assert_eq!(fonts.locale().to_string_lossy(), locale_for(&user, false));
            Ok(())
        })
        .unwrap();
        shutdown();
    }

    /// An empty box would stand in their place.
    #[test]
    fn symbols_that_the_font_does_not_have_are_drawn() {
        with_fonts(|fonts| {
            // The other ones are in every version, but nobody can write symbols with a font for letters.
            assert!(has_glyph(&fonts.system, w!("Consolas"), 'a') && RARE.iter().all(|glyph| !has_glyph(&fonts.system, w!("Consolas"), *glyph)));
            assert!(!has_glyph(&fonts.system, w!("There is no such font"), 'a'));
            assert!(has_glyph(&fonts.system, fonts.icon_family, icon::EYE));
            // Windows 11 shows its own.
            assert!(!has_family(&fonts.system, w!("Segoe Fluent Icons")) || fonts.drawn.is_empty(), "{:?}", fonts.drawn);
            Ok(())
        })
        .unwrap();
        let look = |draw: &dyn Fn(&Canvas, Rect)| {
            let c = Canvas::offscreen(40.0, 40.0, 2.0).unwrap();
            c.begin(Color::CLEAR);
            draw(&c, Rect::new(12.0, 12.0, 16.0, 16.0));
            c.end(false).unwrap();
            c.read_pixels().unwrap()
        };
        let plain = look(&|c, rect| c.icon(rect, icon::EYE, 16.0, Color::WHITE));
        for glyph in RARE {
            let pixels = look(&|c, rect| c.rare_icon(rect, glyph, 16.0, Color::WHITE));
            let ink = |inside: bool| {
                let is_inside = |i: usize| (22..58).contains(&(i % 80)) && (22..58).contains(&(i / 80));
                pixels.data.iter().skip(3).step_by(4).enumerate().filter(|(i, alpha)| **alpha > 60 && is_inside(*i) == inside).count()
            };
            // Something can be seen, it is no black box, and it does not stick out.
            assert!((60..500).contains(&ink(true)) && ink(false) == 0, "{glyph:?} {} {}", ink(true), ink(false));
            assert!(pixels.data != plain.data);
        }
        shutdown();
    }

    #[test]
    fn large_pictures_are_cut_into_pieces() {
        let piece = |x, y, width, height| Piece { x, y, width, height };
        assert_eq!(pieces(300, 200, 300), [piece(0, 0, 300, 200)]);
        assert_eq!(pieces(301, 500, 300), [piece(0, 0, 300, 300), piece(300, 0, 1, 300), piece(0, 300, 300, 200), piece(300, 300, 1, 200)]);
        assert_eq!(pieces(300, 200, 0), []);
        assert_eq!(pieces(0, 200, 300), []);
    }

    /// Nobody would know that there is more otherwise.
    #[test]
    fn paragraphs_that_are_cut_off_say_so() {
        let ends = |text: &str, most: u32| {
            with_fonts(|fonts| {
                let text = fonts.layout(text, crate::theme::SMALL, 120.0, Lines::Wrap(18.0, most, Align::Left))?;
                let lines = lines_of(&text.layout)?;
                Ok((lines.iter().map(|line| line.isTrimmed.as_bool()).collect::<Vec<_>>(), text.height))
            })
            .unwrap()
        };
        let words = "도봉산 자락에서 찍은 사진을 모두 모아 둔 곳입니다 ".repeat(4);
        let (lines, height) = ends(&words, 3);
        assert!(lines.len() >= 3 && lines[2] && !lines[0] && !lines[1], "{lines:?}");
        assert!((54.0..=54.5).contains(&height), "{height}");
        // Also where somebody has begun a new line, and after a word that is longer than one.
        assert!(ends(&format!("하나\n둘\n셋\n{words}"), 3).0[2]);
        assert!(ends(&format!("{}\n둘\n셋\n{words}", "가".repeat(20)), 3).0[2]);
        // Whatever has room stays as it is.
        assert_eq!(ends("하나\n둘\n셋", 3), (vec![false; 3], 54.0));
        assert_eq!(ends("하나\n둘\n셋\n넷", 3).0, [false; 3]);
        assert_eq!(ends("하나", 1), (vec![false], 18.0));
        shutdown();
    }

    #[test]
    fn lines_break_between_words() {
        // Every letter is as wide as another.
        let measure = |text: &str| {
            let count = text.encode_utf16().count();
            ((0..=count).map(|unit| unit as f64).collect(), count as f32)
        };
        let wrap = |text: &str, width: f32| between_words(text, width, &measure);
        assert_eq!(wrap("압축파일을 기본 앱으로 정해 주세요", 11.0), "압축파일을 기본\n앱으로 정해 주세요");
        assert_eq!(wrap("하나\n둘 셋", 3.0), "하나\n둘 셋");
        assert_eq!(wrap("아주긴한낱말입니다 끝", 4.0), "아주긴한낱말입니다\n끝");
        assert_eq!(wrap("", 4.0), "");
        assert_eq!(wrap("😀😀 하나 둘\r\n셋 넷 다섯", 7.0), "😀😀 하나\n둘\r\n셋 넷 다섯");
    }

    /// Every line is as long as it can be, though all of them are measured together.
    #[test]
    fn lines_take_as_many_words_as_there_is_room_for() {
        let font = crate::theme::SMALL;
        let words = "도봉산 자락에서 masterpiece, best quality, (red_eyes:1.2) 찍은 사진을 AVAST\tTo a I 모아 둔 곳입니다 <lora:add_detail:0.8>, 日本語 😀 ";
        let text = [words.repeat(3), words.repeat(20), "마지막".into()].join("\n");
        with_fonts(|fonts| {
            for max in [40.0, 97.0, 180.0, 364.0, 900.0] {
                let wrapped = between_words(&text, max, &|text| fonts.measure(text, font));
                assert_eq!(wrapped.replace('\n', " "), text.replace('\n', " "), "{max}");
                let lines: Vec<&str> = wrapped.split('\n').collect();
                for two in lines.windows(2) {
                    let (line, longer) = (two[0], format!("{} {}", two[0], two[1].split(' ').next().unwrap()));
                    assert!(!line.contains(' ') || fonts.measure(line, font).1 <= max, "{max}: {line}");
                    // Unless somebody has begun a new line there.
                    assert!(fonts.measure(&longer, font).1 > max || text.contains(&format!("{line}\n")), "{max}: {longer}");
                }
            }
            Ok(())
        })
        .unwrap();
        shutdown();
    }

    #[test]
    fn basic_render_driver_without_flag_is_still_software() {
        let basic = DXGI_ADAPTER_DESC1 { VendorId: 0x1414, DeviceId: 0x8c, Flags: 0, ..Default::default() };
        let flagged = DXGI_ADAPTER_DESC1 { Flags: DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, ..Default::default() };
        let hardware = DXGI_ADAPTER_DESC1 { VendorId: 0x10de, DeviceId: 0x2704, Flags: 0, ..Default::default() };
        assert!(is_software_adapter(&basic));
        assert!(is_software_adapter(&flagged));
        assert!(!is_software_adapter(&hardware));
    }
}
