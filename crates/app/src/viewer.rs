//! The picture viewer, a page of the main window. Reads straight from archives, without extracting anything
//! to the disk. Shows photos one by one, comics like a book, and web comics as one long strip.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};
use dz_engine::{names, recycle, Control};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows_numerics::Matrix4x4;

use crate::app::BAR as HEAD;
use crate::chan::channel;
use crate::chrome::{self, below_title, pill, shorten, Ending, Offer, Toast, Watch, BAR, FOOT, PAUSE};
use crate::codec::{self, Missing};
use crate::comic::{self, Keys, Volumes};
use crate::config::{
    self, Amount, AtEnd, Background, Book, Config, Controls, Counter, Design, DoubleClick, MiddleClick, NextVolume, Order, PageMode, PhotoSize, SmallPhotos, Wheel,
};
use crate::convert::ConvertInput;
use crate::crop::{self, Aspect, CropFormat, CropSession, Grip, Target};
use crate::deck::Deck;
use crate::decode::ImagingThread;
use crate::facts::{self, Facts};
#[cfg(test)]
use crate::factsview;
use crate::factsview::FactsView;
use crate::flip::{self, Flip, Scene};
use crate::gfx::{Align, Canvas, Color, Image, Pixels, Rect};
use crate::loader::{Detail, Loader, Picture, Preview};
use crate::measure::Measure;
use crate::pairs::{self, Pairs, Shift};
use crate::pdf::Pdf;
use crate::place::{Bundle, Place};
use crate::session::StayAlive;
use crate::shortcuts::{with_key, Action, Bindings, KeyChord, Now, ViewerAction};
use crate::store::{affordable, Bytes, Reach, Store};
use crate::task::Task;
use crate::theme::{icon, BODY, DARK, LIGHT, SMALL, SMALL_STRONG, STRONG};
use crate::tree::{is_in_cloud, kind_of, Kind};
use crate::ui::{id, Cursor, Look, Menu, MenuItem, MenuResult, Ui};
use crate::update::{self, Progress};
use crate::window::Waker;
use crate::{ffmpeg, keep, polish, prompts, shell, sorting, stills};

const THUMB_GAP: f32 = 6.0;
const WHOLE: Rect = Rect::new(0.0, 0.0, 1.0, 1.0);
/// How many pages that stand alone are written down for one book.
const MOST_ALONE: usize = 200;
/// Number of an entry that stands for no picture at all.
const NOTHING: u32 = u32::MAX;
/// The symbol for cutting something out.
pub const CROP: char = '\u{E7A8}';
/// The symbols for changing left and right, and above and below.
const MIRROR: char = '\u{E8AB}';
const TURN_OVER: char = '\u{E8CB}';
/// Height of a row of the tools below a picture of which a part is chosen, the space between the two of them, and all of it.
pub const CROP_ROW: f32 = 34.0;
pub const CROP_GAP: f32 = 6.0;
pub const CROP_BAR: f32 = 7.0 + CROP_ROW + CROP_GAP + CROP_ROW + 7.0;

/// What lies behind the pictures.
pub fn backdrop(config: &Config) -> Color {
    match config.background {
        Background::Black => Color::hex(0x0E1110),
        Background::Gray => Color::hex(0x4A4F4D),
        Background::White => Color::WHITE,
    }
}

/// Whether something is opened like a book: a comic, or what was read like one before.
pub fn is_book(origin: &Origin, config: &Config) -> bool {
    comic::is_comic(origin, config.recognize) || config.remember_page && {
        let (own, books) = (comic::keys(origin).own, config::books());
        // Only if there is a reason to look into the file.
        let is_known = books.iter().any(|b| b.own == own);
        is_known && config::find_book(&books, own, comic::print_of(origin)).is_some_and(|b| b.mode != PageMode::Single)
    }
}

/// The pages of a book are in the order of their names, whatever is set for photos.
fn order_in(origin: &Origin, config: &Config) -> Order {
    if config.order == Order::Name || is_book(origin, config) { Order::Name } else { config.order }
}

/// Puts entries in order that are sorted by their names already.
fn arrange<T>(entries: &mut [T], order: Order, date: impl Fn(&T) -> u64) {
    let newest = match order {
        Order::Name => return,
        Order::Newest => true,
        Order::Oldest => false,
    };
    sorting::sort_by_key(entries, |e| {
        let value = date(e);
        if newest { u64::MAX - value } else { value }
    });
}

pub struct Entry {
    /// Number in the store.
    pub id: u32,
    pub name: String,
    pub size: u64,
}

#[derive(Clone)]
pub enum Origin {
    Folder(PathBuf),
    Archive(PathBuf),
    /// Somebody has dropped a picture here that is on no disk. This leads nowhere and is only what the window is called.
    Dropped(PathBuf),
}

impl Origin {
    pub fn path(&self) -> &Path {
        match self {
            Origin::Folder(path) | Origin::Archive(path) | Origin::Dropped(path) => path,
        }
    }

    /// Without the extension.
    fn title(&self) -> String {
        title_of(self.path(), matches!(self, Origin::Archive(_)))
    }
}

pub fn title_of(path: &Path, is_file: bool) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
    if is_file { names::base_name(&name) } else { name.into_owned() }
}

/// Pictures to page through.
pub struct Album {
    pub store: Arc<Store>,
    pub entries: Vec<Entry>,
    pub origin: Origin,
    /// All there are, in their natural order. Only then a page number says something.
    pub whole: bool,
    /// The pages of an electronic book, which is like a comic then.
    pub is_book: bool,
    /// The book itself says that it is read this way.
    pub right_to_left: bool,
}

impl Album {
    /// Some pictures of an opened folder or archive.
    pub fn of(place: &Place, nodes: &[u32]) -> Album {
        let tree = place.tree();
        let one_folder = nodes.windows(2).all(|n| tree.get(n[0]).parent == tree.get(n[1]).parent);
        let entries = nodes.iter().filter_map(|node| {
            let name = if one_folder { tree.get(*node).name.clone() } else { tree.path(*node) };
            Some(Entry { id: place.picture_id(*node)?, name, size: tree.get(*node).size.unwrap_or(0) })
        });
        let whole = nodes == tree.images_below(0);
        Album { entries: entries.collect(), store: place.store().clone(), origin: Album::origin(place), whole, is_book: false, right_to_left: false }
    }

    /// The pages of an electronic book that consists of pictures, in the order in which they are read.
    pub fn of_book(bundle: &Bundle, pictures: &[u32], right_to_left: bool) -> Album {
        let items: HashMap<u32, _> = bundle.info.items.iter().map(|item| (item.index, item)).collect();
        let entries = pictures.iter().filter_map(|number| {
            let item = items.get(number)?;
            let name = item.path.rsplit('/').next().unwrap_or_default().to_string();
            Some(Entry { id: *number, name, size: item.size.unwrap_or(0) })
        });
        let origin = Origin::Archive(bundle.info.path.clone());
        Album { entries: entries.collect(), store: bundle.store.clone(), origin, whole: true, is_book: true, right_to_left }
    }

    /// The pages of a PDF file.
    pub fn of_pdf(path: &Path, pdf: Pdf) -> Album {
        let (title, count) = (title_of(path, true), pdf.sizes().len());
        // They need names in case somebody wants to keep one.
        let digits = count.to_string().len();
        let entries = (0..count).map(|n| Entry { id: n as u32, name: format!("{title} {:0digits$}.png", n + 1), size: 0 }).collect();
        let origin = Origin::Archive(path.to_path_buf());
        Album { store: Arc::new(Store::pages(pdf)), entries, origin, whole: true, is_book: true, right_to_left: false }
    }

    /// A picture that came without a file. There is nothing else to page to, and nothing is written anywhere for it.
    pub fn of_dropped(name: String, picture: Bytes) -> Album {
        let entries = vec![Entry { id: 0, name: name.clone(), size: picture.len() as u64 }];
        let origin = Origin::Dropped(tr("끌어 온 사진", "Dropped picture").into());
        Album { store: Arc::new(Store::memory(picture, name)), entries, origin, whole: true, is_book: false, right_to_left: false }
    }

    /// All pictures of an opened folder or archive.
    pub fn all(place: &Place, config: &Config) -> Album {
        let tree = place.tree();
        let mut nodes = tree.images_below(0);
        arrange(&mut nodes, order_in(&Album::origin(place), config), |n| tree.get(*n).modified.unwrap_or(0));
        Album::of(place, &nodes)
    }

    fn origin(place: &Place) -> Origin {
        match place {
            Place::Folder(folder) => Origin::Folder(folder.path.clone()),
            Place::Archive(bundle) => Origin::Archive(bundle.info.path.clone()),
        }
    }

    /// All pictures next to this one, and its position among them.
    pub fn around(file: &Path, config: &Config) -> std::io::Result<(Album, usize)> {
        use std::os::windows::fs::MetadataExt;
        let folder = file.parent().unwrap_or(Path::new("."));
        let origin = Origin::Folder(folder.to_path_buf());
        let opened = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // Whoever opens it may have written the name differently than it is on the disk.
        let loosely = opened.to_lowercase();
        let mut found: Vec<(String, u64, bool, u64)> = std::fs::read_dir(folder)?
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                // A file that was opened on purpose is shown whatever its name says.
                let wanted = kind_of(&name) == Kind::Image || name.to_lowercase() == loosely;
                let meta = entry.metadata().ok().filter(|m| wanted && m.is_file())?;
                Some((name, meta.len(), is_in_cloud(meta.file_attributes()), meta.last_write_time()))
            })
            .collect();
        // Like in Explorer.
        found.sort_by_cached_key(|(name, ..)| names::sort_key(name));
        let order = order_in(&origin, config);
        arrange(&mut found, order, |(.., date)| *date);
        let same = found.iter().position(|(name, ..)| *name == opened);
        let start = same.or_else(|| found.iter().position(|(name, ..)| name.to_lowercase() == loosely)).ok_or(std::io::ErrorKind::NotFound)?;
        let in_cloud = (0..).zip(&found).filter(|(_, (_, _, in_cloud, _))| *in_cloud).map(|(i, _)| i).collect();
        let store = Arc::new(Store::files_and_cloud(found.iter().map(|(name, ..)| folder.join(name)).collect(), in_cloud));
        let entries = found.into_iter().enumerate().map(|(i, (name, size, ..))| Entry { id: i as u32, name, size }).collect();
        Ok((Album { store, entries, origin, whole: order == Order::Name, is_book: false, right_to_left: false }, start))
    }
}

/// Which picture to begin with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Begin {
    At(usize),
    /// Where reading stopped last time.
    Resume,
    First,
    Last,
}

/// How the viewer comes out of a thumbnail and goes back into it.
#[derive(Clone, Copy)]
pub struct Flight {
    /// 0 is the thumbnail, 1 the finished viewer.
    pub shown: f32,
    /// Place and corner radius of the thumbnail, if it is visible.
    pub cell: Option<(Rect, f32)>,
}

impl Flight {
    fn is_over(&self) -> bool {
        self.shown >= 1.0
    }

    /// Where to draw something that ends up at `placed`, and the area it is cut to on the way. `page` is the part
    /// of it that the thumbnail shows.
    fn path(&self, placed: Rect, page: Rect, view: Rect) -> (Rect, Option<(Rect, f32)>) {
        let Some((cell, radius)) = self.cell.filter(|_| !self.is_over() && page.w > 0.0 && page.h > 0.0) else {
            return (placed, None);
        };
        let mix = |a: Rect, b: Rect| {
            let m = |a: f32, b: f32| a + (b - a) * self.shown;
            Rect::new(m(a.x, b.x), m(a.y, b.y), m(a.w, b.w), m(a.h, b.h))
        };
        let cover = (cell.w / page.w).max(cell.h / page.h);
        let small = cell.center(page.w * cover, page.h * cover);
        let small = Rect::new(small.x - (page.x - placed.x) * cover, small.y - (page.y - placed.y) * cover, placed.w * cover, placed.h * cover);
        // The cut opens faster than the picture grows, so that all of it is there early.
        let window = mix(cell, Rect::new(view.x.min(placed.x), view.y.min(placed.y), placed.w.max(view.w), placed.h.max(view.h)));
        (mix(small, placed), Some((window, radius * (1.0 - self.shown))))
    }
}

/// What the viewer leaves for.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Leave {
    /// Whatever was there before.
    Back,
    /// The whole window closes, or the same as [`Leave::Back`] if somebody has set that.
    Window,
    /// All pictures at a glance.
    Overview,
    /// The book after this one, or before it.
    Volume { path: PathBuf, forward: bool },
    /// The program that Windows has for this entry of the listing.
    Elsewhere(u32),
    /// Not at all, but the user wants to change something.
    Settings,
    /// Not at all either. The picture is to be converted, see [`Show::to_convert`].
    Convert,
}

/// How a book is being read, for the next one to go on like that.
pub struct Manner {
    mode: PageMode,
    right_to_left: bool,
    is_clear: bool,
    cover: Option<bool>,
    /// What is on the screen until the new pages are there.
    last: Option<Scene>,
    forward: bool,
    moved: bool,
    came_full: bool,
    slides: Option<Slides>,
}

/// Pictures that change by themselves.
#[derive(Clone, Copy)]
struct Slides {
    since: f64,
    /// Fills the screen only for this.
    full: bool,
    /// When the screen was kept from going dark the last time.
    kept_on: f64,
}

/// What an album is opened with, after everything that is known about it.
struct Plan {
    keys: Keys,
    print: Option<u64>,
    at: usize,
    mode: PageMode,
    /// The user has chosen this mode, now or some time before.
    is_certain: bool,
    right_to_left: bool,
    is_clear: bool,
    alone: BTreeSet<usize>,
    /// Those of them that an older version may have taken for wide ones.
    doubtful: BTreeSet<usize>,
    cover: Option<bool>,
    is_known: bool,
    percent: Option<u8>,
    greeting: Option<String>,
}

impl Plan {
    fn new(album: &Album, begin: Begin, is_comic: bool, manner: Option<&Manner>, books: &[Book], config: &Config) -> Plan {
        let (keys, print) = (comic::keys(&album.origin), comic::print_of(&album.origin));
        let known = config::find_book(books, keys.own, print).filter(|_| album.whole);
        let related = known.or_else(|| books.iter().find(|b| b.series == keys.series));
        let last = album.entries.len() - 1;
        let at = match begin {
            Begin::At(position) => position.min(last),
            Begin::Resume => known.map_or(0, |b| b.page.min(last)),
            Begin::First => 0,
            Begin::Last => last,
        };
        // The rest of a series is read like the volume before.
        let usual = config.right_to_left || album.right_to_left;
        let (mode, is_certain, right_to_left) = match (manner, related) {
            (Some(m), _) => (m.mode, true, m.right_to_left),
            (None, Some(b)) => (b.mode, true, b.right_to_left),
            (None, None) if is_comic => (config.comics, false, usual),
            // One picture alone has nothing to lie next to.
            (None, None) if last == 0 => (PageMode::Single, false, usual),
            (None, None) => (config.photos, false, usual),
        };
        let is_clear = manner.map(|m| m.is_clear).or(related.map(|b| b.is_clear)).unwrap_or(false);
        let greeting = if begin == Begin::Resume && at > 0 {
            Some(trf!("지난번에 보던 {}쪽부터 이어 봅니다", "Continuing from page {}", at + 1))
        } else if is_comic && mode == PageMode::Comic && !is_certain && last > 0 {
            let is_pdf = album.store.pdf().is_some();
            Some(if is_pdf { tr("책처럼 펼쳤습니다 · 한 쪽씩 보려면 B", "Opened like a book · press B for single pages") } else { tr("만화책으로 펼쳤습니다 · 사진처럼 보려면 B", "Opened as a comic · press B to view as pictures") }.to_string())
        } else {
            None
        };
        // Volumes of a series are scanned in the same way. What was only wide in one of them says nothing about the others.
        let cover = known.map_or_else(|| manner.and_then(|m| m.cover).or(related.and_then(|b| b.cover)), |b| b.cover);
        let has_cover = cover.unwrap_or(usual_cover(is_comic, config));
        let alone = known.map_or(BTreeSet::from_iter(has_cover.then_some(0)), |b| b.alone.iter().copied().collect());
        let doubtful = known.filter(|b| b.is_old).map(|b| b.alone.iter().copied().filter(|p| *p > 0).collect()).unwrap_or_default();
        let (is_known, percent) = (known.is_some(), known.and_then(|b| b.percent));
        Plan { keys, print, at, mode, is_certain, right_to_left, is_clear, alone, doubtful, cover, is_known, percent, greeting }
    }
}

/// Whether the first page stands alone as long as nobody has said anything about this book. Photos have no cover, unless
/// someone reads them like a book on purpose.
fn usual_cover(is_comic: bool, config: &Config) -> bool {
    config.cover_alone && (is_comic || config.photos != PageMode::Comic)
}

/// Zoom and position of the picture. Scales are screen pixels per picture pixel.
#[derive(Clone, Copy)]
struct Camera {
    scale: f32,
    target: f32,
    /// Always as large as the window allows.
    fit: bool,
    /// Still as large as pictures are at first, which may be something else.
    fresh: bool,
    /// This point of the picture (in its pixels) stays at this point of the window.
    image: (f32, f32),
    screen: (f32, f32),
}

impl Camera {
    fn new() -> Camera {
        Camera { scale: 0.0, target: 1.0, fit: true, fresh: true, image: (0.0, 0.0), screen: (0.0, 0.0) }
    }

    /// Where the sheet is drawn. Never leaves empty space at one side while the other is cut off.
    fn place(&self, view: Rect, sheet: (f32, f32), dips: f32) -> Rect {
        let k = self.scale / dips;
        let (w, h) = (sheet.0 * k, sheet.1 * k);
        let along = |size: f32, start: f32, length: f32, screen: f32, image: f32| {
            if size <= length + 0.5 { start + (length - size) / 2.0 } else { (screen - image * k).clamp(start + length - size, start) }
        };
        Rect::new(
            along(w, view.x, view.w, self.screen.0, self.image.0),
            along(h, view.y, view.h, self.screen.1, self.image.1),
            w,
            h,
        )
    }

    fn hold(&mut self, point: (f32, f32), placed: Rect, dips: f32) {
        let k = (self.scale / dips).max(1e-6);
        self.screen = point;
        self.image = ((point.0 - placed.x) / k, (point.1 - placed.y) / k);
    }
}

/// How the next page is enlarged at first.
struct Enlargement {
    /// Compared with the size at which all of it can be seen.
    level: f32,
    /// This point of the page lies at this point of the window. Both are from 0 to 1.
    page: (f32, f32),
    window: (f32, f32),
}

/// Someone goes on turning the wheel at the edge of an enlarged picture.
struct Push {
    down: bool,
    since: f64,
    notches: f32,
}

impl Push {
    /// More of a push than what is left of the turn that has led to the edge.
    fn is_meant(&self, now: f64) -> bool {
        self.notches >= 3.0 && now - self.since >= 0.3
    }
}

/// Zoom steps from the toolbar, applied where the picture's place is known.
#[derive(Clone, Copy)]
enum Zoom {
    In,
    Out,
    Actual,
    Fit,
}

/// A picture that has been drawn in full, and not only a small version of it.
struct Drawn {
    id: u32,
    /// Its own pixels, before it is turned here.
    size: (u32, u32),
    /// It is an animation, whether that runs or not.
    moves: bool,
}

#[cfg(test)]
type CopyHook = Arc<dyn Fn(&Pixels, CropFormat, &str, &Control) -> Result<(), String> + Send + Sync>;

/// A part of the picture is being chosen. Nothing else can be done until that is over.
struct Cropping {
    /// The picture, which is always the current one.
    id: u32,
    session: CropSession,
    /// How it was looked at before.
    before: Camera,
    /// Where ffmpeg is, for formats that need it. Nobody has to wait until it is found.
    tool: Option<PathBuf>,
    finding: Option<Task<Option<PathBuf>>>,
    /// Tells in the end how it went. It is over when that went well.
    task: Option<Task<Result<String, String>>>,
    /// Ends that work when somebody ends the cropping.
    stop: Arc<Control>,
    #[cfg(test)]
    copy_hook: Option<CopyHook>,
}

/// What somebody wants to do with the part.
#[derive(Clone, Copy, PartialEq)]
enum CropChoice {
    Copy,
    Save,
    Cancel,
}

/// Continuous vertical scrolling: position inside the topmost visible picture.
#[derive(Default)]
struct Strip {
    offset: f32,
    /// Distance that is still to be scrolled smoothly.
    rest: f32,
    /// Stays at the end of the last picture until all of them have their real heights.
    from_end: bool,
    /// Nothing more comes above or below.
    at_start: bool,
    at_end: bool,
    /// Since when one of them is true.
    edge: f64,
}

/// A page on the screen.
struct Leaf {
    position: usize,
    /// What is left of it without the margins, from 0 to 1.
    part: Rect,
    x: f32,
    w: f32,
}

/// Pages next to each other, measured in pixels of the tallest one.
struct Sheet {
    leaves: Vec<Leaf>,
    w: f32,
    h: f32,
    /// Where the book is bound, if it lies open.
    spine: Option<f32>,
}

pub struct Show {
    pub album: Album,
    config: Config,
    at: usize,
    mode: PageMode,
    /// Whether the user chose the mode; otherwise it follows the shape of the pictures.
    mode_chosen: bool,
    strip_width: f32,
    pictures: Loader,
    thumbs: Loader,
    /// Small version of the first picture, from the listing it was opened in.
    preview: Option<(u32, Preview)>,
    /// Size of the originals, as far as known.
    sizes: HashMap<u32, (f32, f32)>,
    /// Quarter turns to the right.
    turns: HashMap<u32, u8>,
    /// What would have to be installed for pictures that cannot be shown.
    missing: HashMap<u32, Option<Missing>>,
    /// Ffmpeg is on its way, for pictures that nothing else is missing for.
    bringing: Option<Bringing>,
    /// Why it did not come.
    regret: Option<String>,
    /// Tests bring something else.
    bring: fn(&Progress) -> Result<(), String>,
    was_active: bool,
    /// What the keys mean.
    shortcuts: Bindings<ViewerAction>,

    // ---- reading like a book ----
    /// What it is known by, from when it was opened. There may be another file in its place by now.
    keys: Keys,
    print: Option<u64>,
    /// Says so in its name.
    is_comic: bool,
    /// Has a bookmark already.
    is_known: bool,
    /// How much of it was read before.
    percent: Option<u8>,
    right_to_left: bool,
    /// Faded pages are made easier to read. That goes for photos, too.
    is_clear: bool,
    /// There is room for two pages.
    pairs: bool,
    /// Pages that never have another one next to them, such as the cover.
    alone: BTreeSet<usize>,
    /// Another one, but only as long as somebody looks at the page behind it: a wide one was found further in front, and
    /// that page must not move to another place now.
    prop: Option<usize>,
    /// What an older version has kept apart, until it is clear how wide it really is.
    doubtful: BTreeSet<usize>,
    /// Whether the first page has to stand alone, if the user has said so for this book or for the one before it.
    cover: Option<bool>,
    /// Looks how wide the pages are.
    measure: Option<Measure>,
    measured: bool,
    /// Those that do not tell. They have to be decoded.
    silent: HashSet<u32>,
    /// Some sizes have become known, so that pages may have other ones next to them.
    has_news: bool,
    /// The parts of pages inside of their margins.
    contents: HashMap<u32, Rect>,
    /// Direction of the last step, until its pages are shown.
    turned: Option<bool>,
    flip: Option<Flip>,
    /// From the book before this one.
    last: Option<Scene>,
    volumes: Volumes,
    finding: Option<Task<Volumes>>,
    ending: Option<Ending>,
    /// Page and time of the last bookmark.
    saved: (usize, f64),
    /// Reading all pages once to learn their size does not take long.
    is_handy: bool,
    film_shown: bool,

    camera: Camera,
    zoom: Option<Zoom>,
    /// Scale at which everything fits into the window.
    fitted: f32,
    entry: Option<Enlargement>,
    /// Someone scrolls backwards, so the last picture is entered at its lower end.
    from_below: bool,
    /// Distance that an enlarged picture is still to be moved up.
    rest: f32,
    /// Where the picture was drawn last.
    placed: Rect,
    drawn: Option<Drawn>,
    crop: Option<Cropping>,
    /// Last mouse position while the picture is being dragged.
    dragged: Option<(f32, f32)>,
    pressed_at: (f32, f32),
    wheel: f32,
    wheeled_at: f64,
    push: Option<Push>,
    strip: Strip,
    /// What was on the screen last, shown until the next picture is ready.
    held: Vec<usize>,
    held_since: f64,
    /// From when on that moves. Until other pages take its place, it does not begin anew, even if somebody has gone on already.
    moves_since: f64,
    backwards: bool,
    changed_at: f64,
    opened_at: Option<f64>,
    watch: Watch,
    /// How the tools came out before they waited for the mouse, for photos and for books.
    not_near: [Controls; 2],
    /// The window has been brought to full screen for this, so leaving that means leaving the viewer.
    pub came_full: bool,
    slides: Option<Slides>,
    /// In which order they come, unless it is that of the names.
    deck: Option<Deck>,
    /// Squares that are seen through transparent pictures.
    board: Option<Image>,
    greeting: Option<String>,
    toast: Toast,
    menu: Option<Menu>,
    /// Number of the picture that is to be deleted, as long as the user is asked about it.
    deleting: Option<u32>,
    /// Files were deleted, so listings are out of date.
    pub changed: bool,
    /// What is known about the pictures, and how much of that is shown.
    info: FactsView,
    reader: facts::Reader,
    facts: Option<(Seen, Facts)>,
    /// The picture that is looked at, and since when.
    looked_at: (u32, f64),
    /// Tells in the end how it went.
    task: Option<Task<Result<String, String>>>,
    /// The same for a picture on its way to the recycle bin, with its number. Others may be shown in the meantime.
    recycling: Option<(Task<Result<String, String>>, u32)>,
    leave: Option<Leave>,
    waker: Waker,
}

const CRASHED: Text = Text("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.");

/// Whoever leaves does not need it any more.
struct Bringing(Task<Result<(), String>>, Arc<Progress>);

impl Drop for Bringing {
    fn drop(&mut self) {
        self.1.stop.cancel();
    }
}

/// A picture, whether somebody has looked into its file, and its size as far as that is known.
type Seen = (u32, bool, Option<(u32, u32)>);

mod command {
    pub const SAVE: u32 = 1;
    pub const COPY: u32 = 2;
    pub const REVEAL: u32 = 3;
    pub const DELETE: u32 = 4;
    pub const RIGHT_TO_LEFT: u32 = 5;
    pub const TURN: u32 = 6;
    pub const SHIFT: u32 = 7;
    pub const TRIM: u32 = 8;
    pub const ONE_PAGE: u32 = 9;
    pub const FLIP: u32 = 10;
    pub const NEXT_VOLUME: u32 = 11;
    pub const LAST_VOLUME: u32 = 12;
    pub const NEAR: u32 = 13;
    pub const SLIDES: u32 = 14;
    pub const SETTINGS: u32 = 15;
    pub const KEEP: u32 = 16;
    pub const DESKTOP: u32 = 17;
    pub const SHUFFLE: u32 = 18;
    pub const CLEAR: u32 = 19;
    pub const COVER: u32 = 20;
    pub const FACTS: u32 = 21;
    pub const PIN: u32 = 22;
    pub const CROP: u32 = 23;
    pub const CONVERT: u32 = 24;
    /// Only leads to others beside it.
    pub const COMIC: u32 = 40;
}

impl Show {
    /// The album must not be empty. `manner` comes from the volume that has just been finished.
    pub fn new(album: Album, begin: Begin, manner: Option<Manner>, config: &Config, waker: Waker) -> Show {
        let is_comic = album.is_book || comic::is_comic(&album.origin, config.recognize);
        let books = if config.remember_page { config::books() } else { Vec::new() };
        let plan = Plan::new(&album, begin, is_comic, manner.as_ref(), &books, config);
        let origin = album.origin.clone();
        let (moved, came_full, slides) = manner.as_ref().map_or((false, false, None), |m| (m.moved, m.came_full, m.slides));
        let (turned, last) = manner.map_or((None, None), |m| (Some(m.forward), m.last));
        let budget = match config.preload {
            Amount::Small => 320,
            Amount::Usual => 640,
            Amount::Large => 1280,
        };
        // Small computers have no other memory than the usual one for pictures.
        let (budget, small) = (affordable(3, 96 << 20, budget << 20), affordable(16, 32 << 20, 96 << 20));
        let strip = Strip { from_end: begin == Begin::Last, ..Default::default() };
        // Everybody knows how large the pages of a PDF file are, without drawing any of them.
        let pages = album.store.pdf().map_or(&[][..], Pdf::sizes);
        let sizes = pages.iter().enumerate().map(|(n, (w, h))| (n as u32, (*w as f32, *h as f32))).collect();
        let is_handy = album.entries.len() <= 3000 && album.entries.iter().map(|e| e.size).fold(0, u64::saturating_add) < 1536 << 20;
        let reader = facts::Reader::new(album.store.clone(), waker);
        let mut show = Show {
            keys: plan.keys,
            print: plan.print,
            at: plan.at,
            preview: None,
            pictures: Loader::new(album.store.clone(), 4, budget, waker),
            thumbs: Loader::new(album.store.clone(), 3, small, waker),
            album,
            mode: plan.mode,
            mode_chosen: plan.is_certain,
            strip_width: config.strip_width as f32,
            config: config.clone(),
            shortcuts: Bindings::new(&config.shortcuts),
            sizes,
            turns: HashMap::new(),
            missing: HashMap::new(),
            bringing: None,
            regret: None,
            bring: update::bring_ffmpeg,
            was_active: true,
            is_comic,
            is_known: plan.is_known,
            percent: plan.percent,
            right_to_left: plan.right_to_left,
            is_clear: plan.is_clear,
            pairs: false,
            alone: plan.alone,
            prop: None,
            doubtful: plan.doubtful,
            cover: plan.cover,
            measure: None,
            measured: false,
            silent: HashSet::new(),
            has_news: true,
            contents: HashMap::new(),
            turned,
            flip: None,
            last,
            volumes: Volumes::default(),
            finding: Some(Task::start(waker, move || Volumes::find(&origin))),
            ending: None,
            saved: (plan.at, 0.0),
            is_handy,
            film_shown: false,
            camera: Camera::new(),
            zoom: None,
            fitted: 1.0,
            entry: None,
            from_below: false,
            rest: 0.0,
            placed: Rect::default(),
            drawn: None,
            crop: None,
            dragged: None,
            pressed_at: (0.0, 0.0),
            wheel: 0.0,
            wheeled_at: 0.0,
            push: None,
            strip,
            held: Vec::new(),
            held_since: 0.0,
            moves_since: 0.0,
            backwards: begin == Begin::Last,
            changed_at: 0.0,
            opened_at: None,
            watch: Watch::new(moved),
            not_near: [Controls::Moving; 2],
            came_full,
            slides,
            deck: None,
            board: None,
            greeting: if config::is_private() && !matches!(begin, Begin::First | Begin::Last) { Some(chrome::PRIVATE.get().to_string()) } else { plan.greeting },
            toast: Toast::default(),
            menu: None,
            deleting: None,
            changed: false,
            info: FactsView::new(),
            reader,
            facts: None,
            looked_at: (NOTHING, 0.0),
            task: None,
            recycling: None,
            leave: None,
            waker,
        };
        show.info.key = show.shortcuts.hint(ViewerAction::Info);
        show.polish();
        show
    }

    /// Has the pictures improved as it is wanted now. What a book is printed on is found out from the pages around the
    /// first one that is looked at, but its cover says nothing about that.
    fn polish(&mut self) {
        let look = polish::Look { contrast: self.config.contrast, sharpness: self.config.sharpness, is_book: self.is_comic || self.is_known };
        let (at, entries) = (self.at.max(1) as isize, &self.album.entries);
        let samples = || [0, 1, 2, 4, 6, -1, -3].iter().filter(|d| at + **d > 0).filter_map(|d| Some(entries.get((at + d) as usize)?.id)).take(5).collect();
        self.pictures.improve(self.is_clear.then_some(look), samples);
    }

    /// Number of the current picture in the store.
    pub fn current(&self) -> u32 {
        self.id(self.at)
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        self.pictures.is_loading() || self.thumbs.is_loading() || self.pairs && self.measure.is_some() || self.finding.is_some() || self.flip.is_some() || self.reader.is_reading()
    }

    /// A small version of the first picture, until it is there.
    pub fn start_with(&mut self, preview: Preview) {
        self.preview = Some((self.current(), preview));
    }

    /// Ends this show for the next volume.
    pub fn into_manner(mut self, ui: &Ui) -> Manner {
        self.remember();
        let shown = std::mem::take(&mut self.held);
        let last = if self.mode == PageMode::Comic && self.camera.fit { self.scene(ui, &shown) } else { None };
        Manner {
            mode: self.mode,
            right_to_left: self.right_to_left,
            is_clear: self.is_clear,
            cover: self.cover,
            last,
            forward: !self.backwards,
            moved: self.watch.moved,
            came_full: self.came_full,
            slides: self.slides,
        }
    }

    pub fn backdrop(&self) -> Color {
        backdrop(&self.config)
    }

    /// Goes by other settings from now on. How this album was opened stays as it is.
    pub fn adopt(&mut self, ui: &mut Ui, config: &Config) {
        if self.config == *config {
            return;
        }
        let had_room = self.controls() == Controls::Always;
        let old = std::mem::replace(&mut self.config, config.clone());
        self.shortcuts = Bindings::new(&config.shortcuts);
        self.info.key = self.shortcuts.hint(ViewerAction::Info);
        if old.right_to_left != config.right_to_left {
            self.right_to_left = config.right_to_left;
        }
        if old.strip_width != config.strip_width {
            self.strip_width = config.strip_width as f32;
        }
        let cover = usual_cover(self.is_comic, config);
        // Whoever has moved some pages by hand has found the right pairs already.
        let was_moved = self.alone.iter().any(|p| *p > 0 && *p < self.album.entries.len() && self.size(*p).is_some() && !self.is_wide(*p));
        if usual_cover(self.is_comic, &old) != cover && self.cover.is_none() && !was_moved {
            if cover {
                self.alone.insert(0);
            } else {
                self.alone.remove(&0);
            }
            self.pair_anew(self.at);
        }
        let shape = |c: &Config| (c.photo_size, c.small_photos, c.trim, c.one_page, c.right_to_left);
        if shape(&old) != shape(config) || had_room != (self.controls() == Controls::Always) {
            self.start_over();
        }
        self.polish();
        ui.s.animating = true;
    }

    pub fn follow_design(&mut self, design: Design) {
        self.config.design = design;
    }

    /// Keeps the place in the book for next time.
    pub fn remember(&mut self) {
        if let Some(book) = self.bookmark() {
            config::remember_book(book);
        }
        self.saved.0 = self.at;
    }

    fn bookmark(&self) -> Option<Book> {
        let is_book = self.is_book() || self.is_comic || self.is_known;
        let last = self.album.entries.len() - 1;
        if !is_book || !self.config.remember_page || !self.album.whole || last < 2 {
            return None;
        }
        // Whoever has finished a book begins at the front the next time.
        let finished = if self.mode == PageMode::Strip { self.strip.at_end } else { self.spread(self.at).contains(&last) };
        // With the wide pages, the others are paired right at once, before any of them has been read again. If there are too
        // many of them, those that somebody has moved come first, because nothing else would bring them back.
        let mut alone: Vec<usize> = (0..=last).filter(|p| self.alone.contains(p) || self.is_wide(*p)).collect();
        sorting::sort_by_key(&mut alone, |p| (self.is_wide(*p), self.size(*p).is_none()));
        alone.truncate(MOST_ALONE);
        alone.sort_unstable();
        let read = match self.at {
            _ if finished => 100.0,
            0 => 0.0,
            at => (*self.spread(at).last().unwrap_or(&at) as f32 / last as f32 * 100.0).clamp(1.0, 99.0),
        };
        Some(Book {
            own: self.keys.own,
            series: self.keys.series,
            page: if finished { 0 } else { self.at },
            mode: self.mode,
            right_to_left: self.right_to_left,
            alone,
            percent: config::percent_read(read, self.percent),
            is_clear: self.is_clear,
            cover: self.cover,
            is_old: false,
            print: self.print,
        })
    }

    /// Pages follow each other like in a book, and after the last one comes another volume. Photos are none, even if
    /// they lie next to each other because that is set for all of them.
    pub fn is_book(&self) -> bool {
        self.mode != PageMode::Single && (self.is_comic || self.is_known || self.mode != self.config.photos)
    }

    fn id(&self, position: usize) -> u32 {
        self.album.entries[position].id
    }

    fn turn(&self, position: usize) -> u8 {
        if self.mode != PageMode::Single {
            return 0;
        }
        let id = self.id(position);
        let turn = self.turns.get(&id).copied().unwrap_or(0);
        // Whoever cuts something out of it may have turned it only for that.
        self.crop.as_ref().filter(|crop| crop.id == id).map_or(turn, |crop| crop.session.pose().after(turn).turn)
    }

    /// Somebody looks at the current picture in a mirror, to cut something out of it like that.
    fn is_mirrored(&self) -> bool {
        self.crop.as_ref().is_some_and(|crop| crop.id == self.current() && crop.session.pose().is_mirrored)
    }

    /// Size as shown, after turning.
    fn size(&self, position: usize) -> Option<(f32, f32)> {
        let (w, h) = *self.sizes.get(&self.id(position))?;
        Some(if self.turn(position) & 1 == 1 { (h, w) } else { (w, h) })
    }

    fn is_wide(&self, position: usize) -> bool {
        self.size(position).is_some_and(pairs::is_wide)
    }

    fn learn_size(&mut self, id: u32, size: (f32, f32)) {
        if self.sizes.insert(id, size) != Some(size) {
            self.has_news = true;
        }
    }

    /// Reading goes from right to left.
    fn is_reversed(&self) -> bool {
        self.right_to_left && self.mode == PageMode::Comic
    }

    /// What the keys depend on. Only pairs can be shifted, so without any, Shift does not matter.
    fn now(&self) -> Now<ViewerAction> {
        let idle: &[_] = if self.pairs { &[] } else { &[ViewerAction::ShiftForward, ViewerAction::ShiftBack] };
        Now { is_reversed: self.is_reversed(), idle, has_button: false }
    }

    /// Whether a key has been pressed that means this. Arrows are turned around already in a book that is read from right to left.
    fn pressed(&self, ui: &mut Ui, action: ViewerAction) -> bool {
        self.shortcuts.take(ui, action, self.now())
    }

    fn cuts_margins(&self) -> bool {
        self.config.trim && self.mode == PageMode::Comic
    }

    /// Positions of the pictures shown together. Covers and wide pictures stand alone.
    fn spread(&self, at: usize) -> Vec<usize> {
        let is_wide = |p: usize| self.prop == Some(p) || self.is_wide(p);
        let pairs = Pairs { count: self.album.entries.len(), alone: &self.alone, is_wide: &is_wide };
        (at..at + if self.pairs { pairs.len_at(at) } else { 1 }).collect()
    }

    /// Start of the spread that contains a picture. Counting from the front makes sure that pages are paired the
    /// same way in both directions.
    fn start_of(&self, position: usize) -> usize {
        if !self.pairs {
            return position;
        }
        let is_wide = |p: usize| self.prop == Some(p) || self.is_wide(p);
        Pairs { count: self.album.entries.len(), alone: &self.alone, is_wide: &is_wide }.start_of(position)
    }

    /// Shows this page with whatever lies next to it by now.
    fn pair_anew(&mut self, position: usize) {
        self.prop = None;
        self.start_over();
        self.at = self.start_of(position);
    }

    /// Finds out how wide the pages are as soon as that matters, beginning with those that decide what lies next to the
    /// current one.
    fn measure(&mut self) {
        if self.pairs && self.measure.is_none() && !self.measured {
            let near = (self.at + 5).min(self.album.entries.len());
            let store = &self.album.store;
            // Without a way to read only their beginnings, all of the pages would have to be read.
            let is_worth_it = store.has_starts() || self.is_handy;
            // Nobody waits for those that would have to be downloaded. They tell their size when somebody gets there.
            self.silent.extend(self.album.entries.iter().map(|e| e.id).filter(|id| store.is_in_cloud(*id)));
            let unknown = |e: &&Entry| !self.sizes.contains_key(&e.id) && !store.is_in_cloud(e.id);
            let pages: Vec<u32> = self.album.entries.iter().filter(unknown).map(|e| e.id).filter(|_| is_worth_it).collect();
            let urgent = self.album.entries[..near].iter().filter(unknown).count();
            self.measured = pages.is_empty();
            self.measure = (!self.measured).then(|| Measure::start(store.clone(), pages, urgent, self.waker));
        }
        let Some((found, is_over)) = self.measure.as_ref().map(Measure::take) else { return };
        for (id, size) in found {
            match size {
                Some((w, h)) if !self.sizes.contains_key(&id) => self.learn_size(id, (w as f32, h as f32)),
                Some(_) => {}
                None => _ = self.silent.insert(id),
            }
        }
        if is_over {
            (self.measure, self.measured) = (None, true);
        }
    }

    /// Nothing that is still to be found out can move the current pages.
    fn knows_pairs(&self) -> bool {
        let near = (self.at + 5).min(self.album.entries.len());
        !self.pairs || self.measured || self.album.entries[..near].iter().all(|e| self.sizes.contains_key(&e.id) || self.silent.contains(&e.id))
    }

    /// Wide pages change which other ones lie next to each other as soon as they are found. `anew` if the window has room for
    /// two pages now, or no longer has.
    fn settle_pairs(&mut self, anew: bool) {
        let is_shown = self.held.contains(&self.at);
        if !anew && !self.has_news && is_shown {
            return;
        }
        self.has_news = false;
        let clear: Vec<(usize, (f32, f32))> = self.doubtful.iter().filter_map(|p| Some((*p, self.size(*p)?))).collect();
        for (page, (w, h)) in clear {
            self.doubtful.remove(&page);
            if w > h && !pairs::is_wide((w, h)) {
                self.alone.remove(&page);
            }
        }
        self.prop = None;
        let start = self.start_of(self.at);
        if start == self.at {
            return;
        }
        if anew || !is_shown {
            self.at = start;
        } else {
            // Somebody is reading it. The page before stands alone until then, so that none of them is left out.
            self.prop = Some(start);
        }
    }

    fn go(&mut self, ui: &mut Ui, to: usize) {
        let to = self.start_of(to.min(self.album.entries.len() - 1));
        self.ending = None;
        self.from_below = false;
        if to != self.at {
            self.backwards = to < self.at;
            self.turned = Some(!self.backwards);
            let (last, next) = (self.current(), self.id(to));
            if let Some(deck) = &mut self.deck {
                deck.bring(last, next);
            }
            self.at = to;
            self.changed_at = ui.s.time;
            self.strip = Strip::default();
            ui.s.animating = true;
        }
    }

    fn step(&mut self, ui: &mut Ui, forward: bool) {
        // Counted from what is on the screen, so that no page is ever left out, even if a wide one that was not
        // known before changes the pairs.
        let to = match &self.deck {
            Some(deck) => deck.next(self.current(), forward).and_then(|id| self.position_of(id)),
            None if forward => Some(self.at + self.spread(self.at).len()),
            None => self.at.checked_sub(1),
        };
        match to.filter(|to| *to < self.album.entries.len()) {
            Some(to) => self.go(ui, to),
            None => self.beyond(ui, forward),
        }
    }

    /// Whether there is something to go on with after the last page, or before the first one.
    fn leads_on(&self, forward: bool) -> bool {
        let has_volume = self.volumes.get(forward).is_some();
        match self.config.at_end {
            _ if self.is_book() => has_volume && self.config.next_volume != NextVolume::Never,
            AtEnd::Stop => false,
            AtEnd::Again => self.album.entries.len() > 1,
            AtEnd::NextFolder => has_volume,
        }
    }

    /// There is no other page in this direction, but maybe another volume.
    fn beyond(&mut self, ui: &mut Ui, forward: bool) {
        ui.s.animating = true;
        let now = ui.s.time;
        if self.deck.is_some() && self.config.at_end == AtEnd::Again && self.album.entries.len() > 1 {
            if !forward {
                return self.say(ui, tr("첫 사진입니다", "This is the first picture"));
            }
            // All of them have been there, so they come once more in another order.
            self.shuffle();
            return self.step(ui, true);
        }
        if !self.leads_on(forward) {
            let text = match (self.is_book(), forward) {
                (false, true) => tr("마지막 사진입니다", "This is the last picture"),
                (false, false) => tr("첫 사진입니다", "This is the first picture"),
                (true, true) => tr("마지막 쪽입니다", "This is the last page"),
                (true, false) => tr("첫 쪽입니다", "This is the first page"),
            };
            return self.say(ui, text);
        }
        let arrived = if self.mode == PageMode::Strip { self.strip.edge } else { self.changed_at };
        if !self.is_book() && self.config.at_end == AtEnd::Again {
            // A wheel that still turns stops at the edge of a strip first.
            if self.mode != PageMode::Strip || now - arrived > PAUSE {
                self.go(ui, if forward { 0 } else { self.album.entries.len() - 1 });
                (self.backwards, self.turned) = (!forward, Some(forward));
                self.strip = Strip { from_end: !forward, ..Default::default() };
            }
            return;
        }
        if self.is_book() && self.config.next_volume == NextVolume::AtOnce && now - arrived > PAUSE {
            return self.open_volume(ui, forward);
        }
        match &mut self.ending {
            Some(ending) if ending.forward == forward => {
                if ending.push(now) {
                    self.open_volume(ui, forward);
                }
            }
            _ => self.ending = Some(Ending::new(ui, forward)),
        }
    }

    fn open_volume(&mut self, ui: &mut Ui, forward: bool) {
        let Some(path) = self.volumes.get(forward).cloned() else { return };
        self.ending = None;
        self.backwards = !forward;
        self.leave = Some(Leave::Volume { path, forward });
        ui.s.animating = true;
    }

    pub fn say(&mut self, ui: &mut Ui, text: &str) {
        self.toast.say(ui, text);
    }

    fn set_mode(&mut self, ui: &mut Ui, mode: PageMode) {
        self.mode_chosen = true;
        if self.mode == mode {
            return;
        }
        if self.is_comic && mode != PageMode::Single {
            self.config.comics = mode;
            Config::update(|c| c.comics = mode);
        }
        self.change_mode(ui, mode);
    }

    fn change_mode(&mut self, ui: &mut Ui, mode: PageMode) {
        self.mode = mode;
        self.pairs = false;
        self.start_over();
        self.strip = Strip::default();
        self.ending = None;
        ui.s.animating = true;
    }

    /// The current pages have to be arranged anew.
    fn start_over(&mut self) {
        self.camera = Camera::new();
        self.held.clear();
        self.flip = None;
        self.turned = None;
        self.entry = None;
        self.rest = 0.0;
    }

    /// `below` says whether there is a listing to go back to.
    pub fn frame(&mut self, ui: &mut Ui, flight: Flight, below: bool) -> Option<Leave> {
        let theme = std::mem::replace(&mut ui.t, DARK);
        self.draw(ui, flight, below);
        ui.t = theme;
        self.leave.take()
    }

    fn draw(&mut self, ui: &mut Ui, flight: Flight, below: bool) {
        let now = ui.s.time;
        if self.opened_at.is_none() {
            self.opened_at = Some(now);
            self.changed_at = now;
            self.watch.start(ui, self.controls_time());
            for motion in ["film", "sides"] {
                ui.reset_motion(id(motion));
            }
            if let Some(text) = self.greeting.take() {
                self.say(ui, &text);
            }
        }
        // Whoever comes back may have installed what was missing.
        if ui.s.active_window && !self.was_active {
            self.pictures.forget_broken();
            self.thumbs.forget_broken();
            self.missing.clear();
        }
        self.was_active = ui.s.active_window;
        self.look_after_help(ui);
        self.pictures.update(ui.c);
        self.thumbs.update(ui.c);
        if let Some(found) = self.finding.as_ref().and_then(Task::poll) {
            self.finding = None;
            self.volumes = found.unwrap_or_default();
        }
        if let Some(result) = self.task.as_ref().and_then(Task::poll) {
            self.task = None;
            let (Ok(text) | Err(text)) = result.unwrap_or(Err(CRASHED.get().into()));
            // Whoever has cancelled it knows that.
            if !text.is_empty() {
                self.say(ui, &text);
            }
        }
        if let Some((result, id)) = self.recycling.as_ref().and_then(|(task, id)| Some((task.poll()?, *id))) {
            self.recycling = None;
            let result = result.unwrap_or(Err(CRASHED.get().into()));
            if result.is_ok() {
                self.forget(ui, id);
            }
            let (Ok(text) | Err(text)) = result;
            self.say(ui, &text);
        }
        // Now and then, in case the computer is simply switched off.
        if self.at != self.saved.0 && now - self.saved.1 > 20.0 {
            self.saved.1 = now;
            self.remember();
        }

        let blocked = ui.is_blocked();
        self.settle_crop();
        ui.block(blocked || self.menu.is_some() || self.deleting.is_some() || self.crop.is_some() || !flight.is_over());
        ui.c.fill(ui.window(), 0.0, self.backdrop().fade(flight.shown));
        self.info.begin(ui, flight.shown);
        let view = ui.stage();
        self.prepare_board(ui.c);
        self.book_keys(ui);
        self.run_slides(ui);
        if self.config.background == Background::White {
            ui.t = LIGHT;
        }
        let area = self.page_area(ui);
        if self.mode == PageMode::Strip {
            let c = ui.c;
            c.layer(area, 0.0, flight.shown, || self.strip_frame(ui, area));
        } else {
            self.page_frame(ui, area, flight);
        }
        ui.t = DARK;
        self.want_thumbs(ui, view);
        self.show_facts(ui, flight.shown);
        self.common_keys(ui);
        self.chrome(ui, view, flight.shown, below);
        ui.block(blocked || !flight.is_over());
        self.crop_frame(ui);
        ui.block(blocked);
        self.overlays(ui);
    }

    /// When the controls come out. Books have a setting of their own.
    fn controls(&self) -> Controls {
        if self.is_book() { self.config.comic_controls } else { self.config.controls }
    }

    /// Seconds that the controls stay after the mouse has come to rest.
    fn controls_time(&self) -> f64 {
        self.config.controls_time as f64 / 10.0
    }

    /// Side of the small pictures along the lower edge.
    fn thumb(&self) -> f32 {
        match self.config.film_size {
            Amount::Small => 40.0,
            Amount::Usual => 52.0,
            Amount::Large => 80.0,
        }
    }

    fn thumb_detail(&self, c: &Canvas) -> Detail {
        Detail::Thumb((self.thumb() * 1.12 * c.scale).ceil() as u32)
    }

    /// Whether there are small pictures along the lower edge. In the classic design, photos have a setting of their own.
    fn has_film(&self) -> bool {
        if self.config.design == Design::Classic && !self.is_book() { self.config.classic_film } else { self.config.film }
    }

    /// Height of the controls at the lower edge.
    fn foot(&self) -> f32 {
        if self.has_film() { FOOT + self.thumb() } else { FOOT }
    }

    /// Where the pages are. Controls that never go away do not cover them.
    fn page_area(&self, ui: &Ui) -> Rect {
        let mut area = ui.stage();
        if self.crop.is_some() {
            // Every edge of the picture has to be within reach, also with something to hold beside it.
            if area.h > 280.0 && area.w > 160.0 {
                area.cut_top(HEAD + 12.0, 0.0);
                area.cut_bottom(CROP_BAR + 32.0, 0.0);
                area = area.inset_xy(20.0, 0.0);
            }
            return area;
        }
        if self.controls() == Controls::Always && area.h > 320.0 {
            area.cut_top(HEAD, 0.0);
            area.cut_bottom(self.foot() - 18.0, 0.0);
        }
        area
    }

    /// Where a click at the side turns to the next page.
    fn side(&self, view: Rect, right: bool) -> Rect {
        let reach = (view.w * 0.16).min(150.0);
        Rect::new(if right { view.right() - reach } else { view.x }, view.y + 60.0, reach, (view.h - 60.0 - self.foot()).max(0.0))
    }

    /// For transparent pictures.
    fn prepare_board(&mut self, c: &Canvas) {
        const COUNT: u32 = 32;
        if !self.config.checkerboard || self.board.as_ref().is_some_and(|b| c.owns(b)) {
            return;
        }
        let square = (9.0 * c.scale).round() as u32;
        let side = square * COUNT;
        let shade = |i: u32| if (i % side / square + i / side / square).is_multiple_of(2) { 0xFF } else { 0xD2 };
        let data = (0..side * side).flat_map(|i| [shade(i), shade(i), shade(i), 0xFF]).collect();
        self.board = c.upload(&Pixels { width: side, height: side, data });
    }

    fn draw_board(&self, ui: &Ui, area: Rect) {
        let Some(board) = self.board.as_ref().filter(|_| self.config.checkerboard) else { return };
        let (c, view) = (ui.c, ui.stage());
        let (w, h) = (board.width / c.scale, board.height / c.scale);
        c.push_clip(area.intersect(view));
        // The squares lie still while the picture moves over them.
        for row in 0..(view.h / h).ceil() as u32 {
            for column in 0..(view.w / w).ceil() as u32 {
                c.image_part(board, Rect::new(column as f32 * w, row as f32 * h, w, h), 1.0, true);
            }
        }
        c.pop_clip();
    }

    fn toggle_fullscreen(&mut self, ui: &mut Ui) {
        ui.s.set_fullscreen = Some(!ui.s.fullscreen);
        // From now on it is what the user wants.
        self.came_full = false;
        if let Some(slides) = &mut self.slides {
            slides.full = false;
        }
    }

    // ---- changing by itself ----

    fn toggle_slides(&mut self, ui: &mut Ui) {
        if self.slides.is_some() {
            return self.end_slides(ui);
        }
        let full = !ui.s.fullscreen;
        if full {
            ui.s.set_fullscreen = Some(true);
        }
        self.slides = Some(Slides { since: ui.s.time, full, kept_on: 0.0 });
        self.watch.rest(ui);
        let what = match self.mode {
            PageMode::Strip => tr("한 화면", "screen"),
            PageMode::Single if self.config.shuffle => tr("섞어서 한 장", "random picture"),
            _ => tr("한 장", "picture"),
        };
        self.say(ui, &trf!("슬라이드쇼 · {what}에 {}초 · 끝내려면 Esc", self.config.slide_time; "Slideshow · {} s per {what} · press Esc to stop", self.config.slide_time));
    }

    fn end_slides(&mut self, ui: &mut Ui) {
        if self.slides.take().is_some_and(|s| s.full) {
            ui.s.set_fullscreen = Some(false);
        }
        ui.s.animating = true;
    }

    /// Only photos one by one. Pages have an order for a reason.
    fn shuffle(&mut self) {
        self.deck = Some(Deck::new(self.current(), self.album.entries.iter().map(|e| e.id)));
    }

    fn run_slides(&mut self, ui: &mut Ui) {
        let shuffled = self.config.shuffle && self.mode == PageMode::Single && self.slides.is_some();
        if !shuffled {
            self.deck = None;
        } else if self.deck.is_none() {
            self.shuffle();
        }
        let Some(slides) = &mut self.slides else { return };
        let now = ui.s.time;
        if ui.is_blocked() {
            slides.since = now;
            return;
        }
        if now - slides.kept_on > 20.0 {
            slides.kept_on = now;
            crate::shell::keep_screen_on();
        }
        let (seconds, since) = (self.config.slide_time as f64, slides.since.max(self.held_since));
        let is_last = if self.mode == PageMode::Strip {
            if !self.strip.at_end {
                // One window full of pictures passes in this time.
                self.strip.offset += ui.window().h * ui.s.dt / seconds as f32;
                ui.s.animating = true;
                return;
            }
            // What has come last stays as long as everything else.
            let waited = now - slides.since.max(self.strip.edge);
            if waited < seconds {
                return ui.wake_in((seconds - waited).min(20.0));
            }
            true
        } else {
            let shown = self.spread(self.at);
            if self.held != shown {
                // It counts from when it can be seen.
                return ui.wake_in(0.1);
            }
            if now - since < seconds {
                return ui.wake_in((seconds - (now - since)).min(20.0));
            }
            match &self.deck {
                Some(deck) => deck.next(self.current(), true).is_none(),
                None => self.at + shown.len() >= self.album.entries.len(),
            }
        };
        if !is_last {
            self.step(ui, true);
        } else if !self.leads_on(true) {
            self.end_slides(ui);
            self.say(ui, tr("마지막 사진까지 모두 보았습니다", "That was the last picture"));
        } else if !self.is_book() && self.config.at_end == AtEnd::Again {
            self.beyond(ui, true);
        } else if self.leave.is_none() {
            self.open_volume(ui, true);
        }
    }

    // ---- one or two pictures ----

    /// A small version of a picture, if there is one.
    fn preview(&mut self, ui: &Ui, id: u32) -> Option<Preview> {
        if let Some((_, preview)) = self.preview.as_ref().filter(|(i, p)| *i == id && ui.c.owns(&p.image)) {
            return Some(preview.clone());
        }
        self.thumbs.get((id, self.thumb_detail(ui.c))).ok()??.preview()
    }

    /// How large pictures are decoded.
    fn detail(&self, ui: &Ui) -> Detail {
        let (w, h) = ui.s.monitor;
        // Without margins a page is shown larger.
        if self.cuts_margins() { Detail::Fit(w * 5 / 4, h * 5 / 4) } else { Detail::Fit(w, h) }
    }

    /// Takes a look at everything that has been loaded around the current picture.
    fn learn(&mut self, ui: &Ui, fit: Detail) {
        for position in self.neighbours() {
            let id = self.id(position);
            // Only what is drawn has to stay, so nothing is held on to here.
            match self.pictures.peek((id, fit)) {
                Ok(Some(picture)) => {
                    let (size, content) = ((picture.width as f32, picture.height as f32), picture.content);
                    self.learn_size(id, size);
                    if let Some(content) = content {
                        self.contents.insert(id, content);
                    }
                }
                Ok(None) => {
                    let first = self.preview.as_ref().filter(|(i, p)| *i == id && ui.c.owns(&p.image)).map(|(_, p)| p.size);
                    let small = || self.thumbs.peek((id, self.thumb_detail(ui.c))).ok()??.preview().map(|p| p.size);
                    if let Some(size) = first.or_else(small) {
                        self.learn_size(id, size);
                    }
                }
                // Something has to stand in its place.
                Err(()) => {
                    self.sizes.entry(id).or_insert((700.0, 1000.0));
                }
            }
        }
    }

    /// Adapts the view to the shape of the pictures, as long as the user has not chosen one. True if it changed.
    fn judge(&mut self, ui: &mut Ui) -> bool {
        if self.mode_chosen || !self.config.long_strips {
            return false;
        }
        let near = self.neighbours();
        let sizes: Vec<_> = near.iter().filter_map(|p| self.sizes.get(&self.id(*p)).copied()).collect();
        // Comic strips are unreadable when squeezed into the window. A single long screenshot among photos is none.
        let tall = sizes.iter().filter(|(w, h)| *h > w * 3.0).count();
        if self.album.entries.len() > 1 && sizes.len() >= near.len().min(3) && tall * 2 > sizes.len() {
            self.mode_chosen = true;
            self.change_mode(ui, PageMode::Strip);
            self.say(ui, tr("세로로 긴 그림이라 이어 보기로 열었습니다", "These are tall pictures, so they are shown for scrolling"));
            return true;
        }

        // Changing the view later would be confusing.
        self.mode_chosen = !self.held.is_empty() && ui.s.time - self.opened_at.unwrap_or(0.0) > 1.0;
        false
    }

    fn page_frame(&mut self, ui: &mut Ui, view: Rect, flight: Flight) {
        let pairs = self.mode == PageMode::Comic && !self.config.one_page && view.w >= view.h * 1.1;
        let changed = std::mem::replace(&mut self.pairs, pairs) != pairs;
        let fit = self.detail(ui);
        self.learn(ui, fit);
        if self.judge(ui) {
            return;
        }
        self.measure();
        self.settle_pairs(changed);

        let current = self.spread(self.at);
        let broken = current.iter().all(|p| self.pictures.is_broken(self.id(*p)));
        let is_ready = |s: &Show, list: &[usize]| {
            list.iter().all(|p| {
                let id = s.id(*p);
                s.sizes.contains_key(&id) && (!s.cuts_margins() || s.pictures.has((id, fit)) || s.pictures.is_broken(id))
            })
        };
        let waited = ui.s.time - self.changed_at;
        // Only what would be shown for the first time waits for its neighbours, and not for long.
        let patience = if self.preview.is_some() { 0.3 } else { 1.0 };
        let is_settled = self.held == current || waited > patience || self.knows_pairs();
        let ready = is_settled && is_ready(self, &current);
        if !ready && !broken {
            // The old picture stays for a moment instead of flashing an empty window.
            ui.wake_in(0.05);
        }
        let is_late = is_settled && waited > 0.35 && self.last.is_none();
        let shown = if ready || broken || is_late { current.clone() } else { self.held.clone() };
        if shown == current && self.held != current {
            self.turn_over(ui, view, flight, &current);
        }

        if broken && shown == current {
            self.placed = Rect::default();
            let touch = ui.touch(id("sheet"), below_title(view));
            ui.move_window_by(touch, true);
            self.draw_broken(ui, view, self.at);
        } else if shown.is_empty() || !shown.iter().all(|p| self.sizes.contains_key(&self.id(*p))) {
            self.placed = Rect::default();
            let touch = ui.touch(id("sheet"), below_title(view));
            ui.move_window_by(touch, true);
            if let Some(scene) = &self.last {
                scene.draw(ui.c);
            }
            if waited > if self.last.is_some() { 0.8 } else { 0.12 } {
                ui.spinner((view.cx(), view.cy()), 15.0);
            }
        } else {
            self.draw_sheet(ui, view, &shown, fit, flight);
        }

        let mut near = self.neighbours();
        // The next ones are worth it even if they take a program of their own, but not all of them.
        let mut costly = 0;
        near.retain(|p| {
            let is_costly = !current.contains(p) && stills::is_costly(&self.album.entries[*p].name);
            costly += is_costly as u32;
            !current.contains(p) && (!is_costly || costly <= 2)
        });
        let ids: Vec<u32> = current.iter().map(|p| self.id(*p)).collect();
        let sharp = if self.needs_full(&current, fit) { ids.as_slice() } else { &[] };
        let urgent = sharp.iter().map(|id| (*id, Detail::Full)).chain(ids.iter().map(|id| (*id, fit))).collect();
        let near = near.into_iter().map(|p| self.id(p)).filter(|id| !self.album.store.is_in_cloud(*id)).map(|id| (id, fit)).collect();
        // Of all others the first moment is enough until somebody gets there. The old ones go on as long as they can still be seen.
        let moving = match self.config.animate {
            true if shown == current => ids,
            true => shown.iter().map(|p| self.id(*p)).chain(ids).collect(),
            false => Vec::new(),
        };
        self.pictures.want_near(urgent, near, moving);

        self.page_input(ui, view);
    }

    /// Positions worth having ready, most likely needed first.
    fn neighbours(&self) -> Vec<usize> {
        let last = self.album.entries.len() as isize - 1;
        let reach: &[isize] = match (self.mode, self.backwards) {
            (PageMode::Comic, false) => &[0, 1, 2, 3, -1, -2, 4, 5, 6, 7, -3, -4, 8, 9],
            (PageMode::Comic, true) => &[0, 1, -1, -2, -3, -4, 2, 3, -5, -6, 4, 5, -7, -8],
            (_, false) => &[0, 1, -1, 2, 3, -2, 4, 5, 6, -3, 7, 8],
            (_, true) => &[0, -1, 1, -2, -3, 2, -4, -5, -6, 3, -7, -8],
        };
        let count = match (self.config.preload, self.mode) {
            (Amount::Small, PageMode::Comic) => 4,
            (Amount::Small, _) => 2,
            (Amount::Usual, PageMode::Comic) => 8,
            (Amount::Usual, _) => 7,
            (Amount::Large, _) => reach.len(),
        };
        if let Some(deck) = &self.deck {
            return deck.around(self.current()).into_iter().take(count).filter_map(|id| self.position_of(id)).collect();
        }
        let reach = &reach[..count];
        reach.iter().map(|d| self.at as isize + d).filter(|p| (0..=last).contains(p)).map(|p| p as usize).collect()
    }

    /// Thumbnails for the strip along the bottom. Of a book all of them, because a wide page anywhere before the
    /// current one decides which pages lie next to each other.
    fn want_thumbs(&mut self, ui: &Ui, view: Rect) {
        let (count, detail) = (self.album.entries.len(), self.thumb_detail(ui.c));
        let mut wanted = Vec::new();
        if self.film_shown {
            let reach = (view.w / (self.thumb() + THUMB_GAP)) as usize + 4;
            wanted.extend(self.at.saturating_sub(reach)..(self.at + reach).min(count));
            // What takes a program of its own is not made before it can be seen.
            wanted.retain(|p| p.abs_diff(self.at) <= reach / 2 + 1 || !stills::is_costly(&self.album.entries[*p].name));
            sorting::sort_by_key(&mut wanted, |p| p.abs_diff(self.at));
        }
        if self.pairs && self.is_handy && self.measured {
            // Only what does not tell its size is left by now. What is about to be read comes first.
            let idle = !self.pictures.is_loading();
            for position in 0..count {
                let id = self.id(position);
                if self.sizes.contains_key(&id) {
                    continue;
                }
                match self.thumbs.peek((id, detail)) {
                    Ok(Some(picture)) => {
                        let size = (picture.width as f32, picture.height as f32);
                        self.learn_size(id, size);
                    }
                    Ok(None) if idle && !stills::is_costly(&self.album.entries[position].name) => wanted.push(position),
                    _ => {}
                }
            }
        }
        self.thumbs.want(wanted.into_iter().map(|p| self.id(p)).filter(|id| !self.album.store.is_in_cloud(*id)).map(|id| (id, detail)));
    }

    /// The scaled-down version is not sharp enough for the current zoom.
    fn needs_full(&self, shown: &[usize], fit: Detail) -> bool {
        let Detail::Fit(w, h) = fit else { return false };
        let scale = self.camera.target;
        shown.iter().any(|p| {
            let id = self.id(*p);
            // An animation is on its way as large as it is. A drawing can always be had sharper.
            let is_whole = |picture: &Picture| !picture.reduced && !picture.is_drawing || self.config.animate && picture.is_stopped;
            matches!(self.pictures.peek((id, fit)), Ok(Some(picture)) if !is_whole(picture) && {
                let reduced_to = (w as f32 / picture.width as f32).min(h as f32 / picture.height as f32);
                scale > reduced_to * 1.04
            })
        })
    }

    /// Arranges pages next to each other. `None` while their size is unknown.
    fn sheet(&self, shown: &[usize]) -> Option<Sheet> {
        let sizes: Vec<(f32, f32)> = shown.iter().map(|p| self.size(*p)).collect::<Option<_>>()?;
        let mut parts = vec![WHOLE; shown.len()];
        if self.cuts_margins() {
            let contents: Vec<Option<Rect>> = shown.iter().map(|p| self.contents.get(&self.id(*p)).copied()).collect();
            if contents.iter().any(Option::is_some) {
                // The same height for both, so that one is not enlarged more than the other.
                let top = contents.iter().flatten().map(|r| r.y).fold(1.0, f32::min);
                let bottom = contents.iter().flatten().map(|r| r.bottom()).fold(0.0, f32::max);
                for (part, content) in parts.iter_mut().zip(contents) {
                    let (x, w) = content.map_or((0.0, 1.0), |r| (r.x, r.w));
                    *part = Rect::new(x, top, w, bottom - top);
                }
            }
        }
        let cut: Vec<(f32, f32)> = sizes.iter().zip(&parts).map(|(s, p)| (s.0 * p.w, s.1 * p.h)).collect();
        let h = cut.iter().map(|s| s.1).fold(0.0, f32::max);
        let mut order: Vec<usize> = (0..shown.len()).collect();
        if self.is_reversed() {
            order.reverse();
        }
        let (mut leaves, mut w) = (Vec::new(), 0.0);
        for i in order {
            let width = cut[i].0 * h / cut[i].1;
            leaves.push(Leaf { position: shown[i], part: parts[i], x: w, w: width });
            w += width;
        }
        let spine = match leaves.as_slice() {
            [_, right] => Some(right.x),
            // Two pages that were scanned together.
            [leaf] if self.pairs && self.is_wide(leaf.position) => Some(w / 2.0),
            _ => None,
        };
        Some(Sheet { leaves, w, h, spine })
    }

    /// Scale at which a sheet fills the window.
    fn fit_scale(&self, view: Rect, sheet: &Sheet, dips: f32) -> f32 {
        (view.w * dips / sheet.w).min(view.h * dips / sheet.h).min(self.largest_scale(dips))
    }

    /// How far small pictures are enlarged without anyone asking for it. Books fill the window.
    fn largest_scale(&self, dips: f32) -> f32 {
        match (self.mode, self.config.small_photos) {
            // Otherwise there would be no room for the mouse on a small one.
            _ if self.crop.is_some() => 8.0,
            (PageMode::Comic, _) => 8.0,
            (_, SmallPhotos::Actual) => 1.0,
            (_, SmallPhotos::Usual) => dips.max(1.0),
            (_, SmallPhotos::Fill) => 32.0,
        }
    }

    /// How large a photo is at first, if that is not as large as the window allows.
    fn first_scale(&self, view: Rect, sheet: &Sheet, dips: f32) -> Option<f32> {
        if self.mode != PageMode::Single {
            return None;
        }
        let fit = self.fit_scale(view, sheet, dips);
        let wide = (view.w * dips / sheet.w).min(self.largest_scale(dips));
        let first = match self.config.photo_size {
            PhotoSize::Actual => 1.0,
            PhotoSize::Width => wide,
            // Long screenshots would only be a thread in the window.
            PhotoSize::Window if sheet.h > sheet.w * 3.0 => wide.min(dips.max(1.0)),
            PhotoSize::Window => fit,
        };
        Some(first).filter(|first| (first / fit - 1.0).abs() > 0.001)
    }

    /// The wheel makes pictures larger and smaller, instead of going to others.
    fn wheel_zooms(&self, ui: &Ui) -> bool {
        ui.s.input.ctrl != (self.mode == PageMode::Single && self.config.wheel == Wheel::Zoom)
    }

    /// Draws pages into their place. Returns the time until an animation goes on.
    fn draw_pages(&mut self, ui: &Ui, sheet: &Sheet, placed: Rect, fit: Detail, time: f64) -> f64 {
        let (c, t) = (ui.c, ui.t);
        let k = placed.w / sheet.w;
        let (animate, sharp) = (self.config.animate, self.config.sharp_from());
        let time = if animate { time } else { 0.0 };
        let mut wait = f64::INFINITY;
        for leaf in &sheet.leaves {
            let (left, right) = (c.snap(placed.x + leaf.x * k), c.snap(placed.x + (leaf.x + leaf.w) * k));
            let area = Rect::new(left, placed.y, right - left, placed.h);
            let id = self.id(leaf.position);
            if self.pictures.is_broken(id) {
                c.fill(area, 0.0, t.text.fade(0.05));
                let is_lacking = self.album.store.help().is_lacking(id);
                let reason = if is_lacking { tr("FFmpeg가 있어야 볼 수 있습니다", "FFmpeg is needed to show this") } else { tr("볼 수 없는 사진입니다", "This picture cannot be shown") };
                c.text(area, reason, BODY, Align::Center, t.dim);
                continue;
            }
            let turn = self.turn(leaf.position);
            let key = self.pictures.sharper(id, fit);
            // With its margins, the picture is larger than the place for the page.
            let part = leaf.part;
            let whole = Rect::new(area.x - part.x * area.w / part.w, area.y - part.y * area.h / part.h, area.w / part.w, area.h / part.h);
            let upright = if turn & 1 == 1 { whole.center(whole.h, whole.w) } else { whole };
            // Blurred is better than nothing until the picture is there.
            let preview = if self.pictures.has(key) { None } else { self.preview(ui, id) };
            if preview.is_some() || self.pictures.has(key) {
                self.draw_board(ui, area);
            }
            if part != WHOLE {
                c.push_clip(area);
            }
            c.turned(turn, (whole.cx(), whole.cy()), || {
                if let Some(preview) = &preview {
                    c.image_part(&preview.image, upright, 1.0, false);
                } else if let Ok(Some(picture)) = self.pictures.get(key) {
                    let left = picture.draw(c, upright, time, sharp);
                    self.drawn = Some(Drawn { id, size: (picture.width, picture.height), moves: left.is_finite() || picture.is_stopped });
                    wait = if animate { wait.min(left) } else { wait };
                }
            });
            if part != WHOLE {
                c.pop_clip();
            }
        }
        // Paper is not flat where it is bound.
        if let (true, [_, right]) = (self.config.flip, sheet.leaves.as_slice()) {
            let (x, reach) = (c.snap(placed.x + right.x * k), placed.w * 0.02);
            for (side, deep) in [(-1.0, 0.20), (1.0, 0.26)] {
                let area = Rect::new(if side < 0.0 { x - reach } else { x }, placed.y, reach, placed.h);
                let stops = [(0.0, deep), (0.4, deep * 0.36), (1.0, 0.0)].map(|(at, a)| (at, Color::BLACK.alpha(a)));
                c.gradient(area, 0.0, (x, 0.0), (x + reach * side, 0.0), &stops);
            }
        }
        wait
    }

    /// Records pages as they lie in the window when nothing is enlarged.
    fn scene(&mut self, ui: &Ui, shown: &[usize]) -> Option<Scene> {
        let sheet = self.sheet(shown).filter(|_| !shown.is_empty())?;
        let (c, view) = (ui.c, self.page_area(ui));
        let camera = Camera { scale: self.fit_scale(view, &sheet, c.scale), ..Camera::new() };
        let rect = c.snapped(camera.place(view, (sheet.w, sheet.h), c.scale));
        let fit = self.detail(ui);
        let image = c.record(rect, || {
            self.draw_pages(ui, &sheet, rect, fit, 0.0);
        })?;
        Some(Scene { image, rect, spine: sheet.spine.map(|x| c.snap(rect.x + x * rect.w / sheet.w)) })
    }

    /// Other pages than before are ready to be shown.
    fn turn_over(&mut self, ui: &mut Ui, view: Rect, flight: Flight, current: &[usize]) {
        let before = std::mem::replace(&mut self.held, current.to_vec());
        let (turned, last, now) = (self.turned.take(), self.last.take(), ui.s.time);
        // Whoever browses quickly wants to see pages and not paper.
        let calm = now - self.held_since > 0.26 * self.config.flip_time() && !ui.s.resized;
        (self.held_since, self.moves_since) = (now, self.changed_at);
        self.flip = None;
        let level = self.camera.target / self.fitted.max(1e-6);
        if let (PageMode::Comic, Some(forward)) = (self.mode, turned) {
            if !self.camera.fit {
                // The next page is enlarged like this one. It begins where reading begins, or where it ends when going
                // back.
                let left = forward != self.right_to_left;
                let corner = (if left { 0.0 } else { 1.0 }, if forward { 0.0 } else { 1.0 });
                self.entry = Some(Enlargement { level, page: corner, window: corner });
            } else if self.config.flip && ui.style.page_turns && calm && flight.is_over() && view.w > 0.0 {
                let old = last.or_else(|| self.scene(ui, &before));
                let new = self.scene(ui, current);
                if let (Some(old), Some(new)) = (old, new) {
                    let motion = (now, flip::SECONDS * self.config.flip_time());
                    self.flip = Flip::new(ui.c, &old, &new, forward, self.right_to_left, motion);
                }
            }
        }
        let was_enlarged = !self.camera.fit && !self.camera.fresh && self.placed.w > 0.0;
        if self.mode == PageMode::Single && self.config.keep_zoom && was_enlarged {
            // The same part of the next picture, to compare them.
            let part = ((view.cx() - self.placed.x) / self.placed.w, (view.cy() - self.placed.y) / self.placed.h);
            self.entry = Some(Enlargement { level, page: part, window: (0.5, 0.5) });
        }
        self.camera = Camera::new();
        (self.rest, self.push) = (0.0, None);
    }

    fn draw_sheet(&mut self, ui: &mut Ui, view: Rect, shown: &[usize], fit: Detail, flight: Flight) {
        let Some(sheet) = self.sheet(shown) else { return };
        let dips = ui.c.scale;
        let is_comic = self.mode == PageMode::Comic;
        let fit_scale = self.fit_scale(view, &sheet, dips);
        let first_scale = self.first_scale(view, &sheet, dips);
        let wheel_zooms = self.wheel_zooms(ui);
        let now = self.now();
        let (wheel_step, key_step) = match self.config.zoom_step {
            Amount::Small => (1.1f32, 1.1),
            Amount::Usual => (1.22, 1.25),
            Amount::Large => (1.5, 1.6),
        };
        let mouse = ui.s.input.mouse;
        let sides = [false, true].map(|right| self.config.click_sides && !is_comic && self.side(ui.stage(), right).contains(mouse));
        self.fitted = fit_scale;
        let camera = &mut self.camera;
        if let Some(entry) = self.entry.take() {
            camera.fit = false;
            camera.fresh = false;
            camera.target = (fit_scale * entry.level).clamp(fit_scale.min(1.0), 32.0);
            camera.scale = camera.target;
            camera.image = (sheet.w * entry.page.0, sheet.h * entry.page.1);
            camera.screen = (view.x + view.w * entry.window.0, view.y + view.h * entry.window.1);
        }
        if camera.fresh {
            let was_fit = std::mem::replace(&mut camera.fit, first_scale.is_none());
            camera.target = first_scale.unwrap_or(fit_scale);
            if was_fit && !camera.fit {
                // Whatever is read begins at the top. Of a large photo, the middle can be seen.
                let is_read = self.config.photo_size != PhotoSize::Actual || sheet.h > sheet.w * 3.0;
                let part = if !is_read { 0.5 } else if self.from_below { 1.0 } else { 0.0 };
                camera.image = (sheet.w / 2.0, sheet.h * part);
                camera.screen = (view.cx(), view.y + view.h * part);
            }
        } else if camera.fit {
            camera.target = fit_scale;
        }
        let settled = (camera.scale / camera.target).ln().abs() < 0.002;
        // Resizing the window and turning pages happen without a zoom effect.
        if camera.scale == 0.0 || settled || ui.style.static_mode || (camera.fit || camera.fresh) && ui.s.resized {
            camera.scale = camera.target;
        } else {
            let part = 1.0 - (-ui.s.dt * 18.0).exp();
            camera.scale *= (camera.target / camera.scale).powf(part);
            ui.s.animating = true;
        }
        let mut placed = camera.place(view, (sheet.w, sheet.h), dips);
        if camera.scale == camera.target {
            placed = ui.c.snapped(placed);
        }

        // Zooming with the wheel keeps the point under the mouse where it is.
        let zoom = |camera: &mut Camera, target: f32, point: (f32, f32)| {
            let smallest = fit_scale.min(1.0);
            camera.hold(point, placed, dips);
            camera.target = target.clamp(smallest, 32.0);
            camera.fit = camera.target <= fit_scale * 1.01 && camera.target >= fit_scale * 0.99;
            camera.fresh = false;
        };
        let center = (view.cx(), view.cy());
        if wheel_zooms && ui.s.input.wheel != 0.0 && !ui.is_blocked() {
            let factor = wheel_step.powf(-std::mem::take(&mut ui.s.input.wheel));
            zoom(camera, camera.target * factor, mouse);
        }
        let mut pressed = |action| self.shortcuts.take(ui, action, now);
        let step = if pressed(ViewerAction::ZoomIn) {
            Some(Zoom::In)
        } else if pressed(ViewerAction::ZoomOut) {
            Some(Zoom::Out)
        } else if pressed(ViewerAction::ActualSize) {
            Some(Zoom::Actual)
        } else if pressed(ViewerAction::Fit) {
            Some(Zoom::Fit)
        } else {
            self.zoom.take()
        };
        match step {
            Some(Zoom::In) => zoom(camera, camera.target * key_step, center),
            Some(Zoom::Out) => zoom(camera, camera.target / key_step, center),
            Some(Zoom::Actual) => zoom(camera, 1.0, center),
            Some(Zoom::Fit) => zoom(camera, fit_scale, center),
            None => {}
        }
        if self.rest != 0.0 {
            let part = if self.rest.abs() < 0.5 || ui.style.static_mode { self.rest } else { self.rest * (1.0 - (-ui.s.dt * 16.0).exp()) };
            self.rest -= part;
            camera.hold(center, placed, dips);
            camera.screen.1 -= part;
            ui.s.animating = true;
        }

        let touch = ui.touch(id("sheet"), below_title(view));
        let mut toggles_fullscreen = false;
        if touch.double && !is_comic && sides == [false, false] {
            match self.config.double_click {
                DoubleClick::Zoom => {
                    // Back and forth between all of it and what can be seen of it at first.
                    let large = first_scale.filter(|s| *s > fit_scale).unwrap_or(if fit_scale < 0.98 { 1.0 } else { fit_scale * 2.0 });
                    zoom(camera, if camera.fit { large } else { fit_scale }, mouse);
                }
                DoubleClick::FullScreen => toggles_fullscreen = true,
                DoubleClick::Close => self.leave = Some(Leave::Back),
                DoubleClick::Nothing => {}
            }
        }
        let movable = placed.w > view.w + 1.0 || placed.h > view.h + 1.0;
        if touch.pressed {
            self.pressed_at = mouse;
            self.dragged = (movable && (is_comic || !touch.double)).then_some(mouse);
        }
        if !touch.held {
            self.dragged = None;
        }
        if let Some(from) = self.dragged.filter(|from| *from != mouse) {
            // Starting over from the current place each time leaves no dead zone at the edges.
            camera.hold(from, placed, dips);
            camera.screen = mouse;
            self.dragged = Some(mouse);
            ui.s.animating = true;
        }
        // All of it can be seen, so there is nothing to look for by pulling at it.
        ui.move_window_by(touch, !movable);
        if movable && touch.hovered {
            ui.s.cursor = if self.dragged.is_some() { Cursor::Grab } else { Cursor::Hand };
        }
        self.placed = placed;
        // In a book, a click turns the page on that side. Photos may have places for that.
        let moved = (mouse.0 - self.pressed_at.0).abs().max((mouse.1 - self.pressed_at.1).abs());
        let click = (touch.clicked && moved < 6.0 && (is_comic || sides != [false, false])).then_some(mouse.0 >= view.cx());
        if toggles_fullscreen {
            self.toggle_fullscreen(ui);
        }

        if self.flip.as_ref().is_some_and(|f| f.is_over(ui.s.time)) || !self.camera.fit || ui.s.resized {
            self.flip = None;
        }
        if let Some(flip) = &self.flip {
            flip.draw(ui.c, view, ui.s.time);
            ui.s.animating = true;
        } else {
            let k = placed.w / sheet.w;
            let page = sheet.leaves.iter().find(|l| l.position == self.at);
            let page = page.map_or(placed, |l| Rect::new(placed.x + l.x * k, placed.y, l.w * k, placed.h));
            let (placed, cut) = flight.path(placed, page, view);
            let time = ui.s.time - self.moves_since.min(ui.s.time);
            let c = ui.c;
            let mut wait = f64::INFINITY;
            let is_mirrored = self.is_mirrored();
            let draw = || wait = self.draw_pages(ui, &sheet, placed, fit, time);
            match cut {
                _ if is_mirrored => {
                    let place = c.snapped(placed);
                    if let Some(image) = c.record(place, draw) {
                        let mirror = Matrix4x4 { m11: -1.0, m22: 1.0, m33: 1.0, m41: place.right(), m42: place.y, m44: 1.0, ..Default::default() };
                        c.clip(view, || c.image_in_space(&image, (0.0, image.width), (place.w, place.h), &mirror, 1.0));
                    }
                }
                Some((window, radius)) => c.layer(window, radius, 1.0, draw),
                None if !flight.is_over() => c.layer(view, 0.0, flight.shown, draw),
                None => c.clip(view, draw),
            }
            if wait.is_finite() {
                ui.wake_in(wait);
            }
        }
        if let Some(right) = click {
            self.step(ui, right != self.is_reversed());
        }
    }

    /// Whether an enlarged picture goes on below or above the window.
    fn has_room(&self, view: Rect, down: bool) -> bool {
        !self.camera.fit && if down { self.placed.bottom() > view.bottom() + 1.0 } else { self.placed.y < view.y - 1.0 }
    }

    /// Goes on reading: further down on an enlarged page, otherwise to the next one.
    fn read_on(&mut self, ui: &mut Ui, view: Rect, forward: bool, by: f32) {
        if self.has_room(view, forward) {
            self.rest = if forward { by } else { -by };
            ui.s.animating = true;
        } else {
            self.scroll_on(ui, forward);
        }
    }

    /// To the next page as if all of them were lying below each other.
    fn scroll_on(&mut self, ui: &mut Ui, forward: bool) {
        self.push = None;
        self.step(ui, forward);
        self.from_below = !forward;
    }

    /// The wheel is turned at the edge of an enlarged picture. Goes on after a pause or a good push, so that pages are not
    /// turned by accident.
    fn push_on(&mut self, ui: &mut Ui, wheel: f32, paused: bool) {
        // The next one is not there yet. It would be left out.
        if !self.held.contains(&self.at) {
            return;
        }
        let (down, now) = (wheel > 0.0, ui.s.time);
        // Touchpads send fractions of a notch, and go on doing so for a while after the fingers have left them.
        let notches = if wheel.fract() == 0.0 { wheel.abs() } else { 0.0 };
        let push = self.push.take().filter(|push| push.down == down && notches > 0.0).unwrap_or(Push { down, since: now, notches: 0.0 });
        let push = Push { notches: push.notches + notches, ..push };
        if paused || push.is_meant(now) {
            self.scroll_on(ui, down);
        } else {
            self.push = Some(push);
        }
    }

    fn page_input(&mut self, ui: &mut Ui, view: Rect) {
        if ui.is_blocked() {
            return;
        }
        let wheel = std::mem::take(&mut ui.s.input.wheel);
        if wheel != 0.0 && !self.wheel_zooms(ui) {
            let paused = ui.s.time - std::mem::replace(&mut self.wheeled_at, ui.s.time) > 0.2;
            let down = wheel > 0.0;
            // Whoever has enlarged a photo by hand wants to look around in it, unless it is only read from top to bottom.
            let turns = self.mode == PageMode::Comic || self.camera.fresh || self.config.keep_zoom || self.placed.w <= view.w + 1.0;
            if self.camera.fit || turns && self.placed.h <= view.h + 1.0 {
                // Touchpads send fractions of a notch.
                if self.wheel * wheel < 0.0 {
                    self.wheel = 0.0;
                }
                self.wheel += wheel;
                while self.wheel.abs() >= 1.0 {
                    let forward = self.wheel > 0.0;
                    self.wheel -= self.wheel.signum();
                    self.scroll_on(ui, forward);
                }
            } else if !turns || self.has_room(view, down) {
                // Turning back takes effect at once.
                if self.rest * wheel < 0.0 {
                    self.rest = 0.0;
                }
                self.rest += wheel * 120.0;
                self.push = None;
                ui.s.animating = true;
            } else {
                self.push_on(ui, wheel, paused);
            }
        }
        let on = self.pressed(ui, ViewerAction::ReadOn);
        if on || self.pressed(ui, ViewerAction::ReadBack) {
            self.read_on(ui, view, on, view.h * 0.86);
        }
        let down = self.pressed(ui, ViewerAction::ScrollDown);
        if down || self.pressed(ui, ViewerAction::ScrollUp) {
            self.read_on(ui, view, down, 140.0);
        }
        let forward = self.pressed(ui, ViewerAction::Next);
        if forward || self.pressed(ui, ViewerAction::Previous) {
            self.step(ui, forward);
        }
        if std::mem::take(&mut ui.s.input.forward) {
            self.step(ui, true);
        }
        if std::mem::take(&mut ui.s.input.back) {
            self.step(ui, false);
        }
        for (action, quarters) in [(ViewerAction::RotateRight, 1), (ViewerAction::RotateLeft, 3)] {
            if self.mode == PageMode::Single && self.pressed(ui, action) {
                self.turn_picture(ui, quarters);
            }
        }
    }

    /// By so many quarters to the right.
    fn turn_picture(&mut self, ui: &mut Ui, quarters: u8) {
        let id = self.id(self.at);
        let turn = self.turns.entry(id).or_default();
        *turn = (*turn + quarters) % 4;
        self.camera = Camera::new();
        ui.s.animating = true;
    }

    /// Stands in for a picture that Windows cannot decode: says why, and what can be done about it.
    fn draw_broken(&mut self, ui: &mut Ui, area: Rect, position: usize) {
        const STORE: Text = Text("Microsoft Store에서 받기", "Get it from Microsoft Store");
        const OTHER: Text = Text("기본 앱으로 열기", "Open in default app");
        let (id, name) = (self.id(position), self.album.entries[position].name.clone());
        // The last picture was deleted, and the viewer is about to close.
        if id == NOTHING {
            return;
        }
        let missing = *self.missing.entry(id).or_insert_with(|| codec::missing(&name));
        if self.album.store.help().is_lacking(id) {
            return self.offer_help(ui, area, position, missing);
        }
        let reason = match missing {
            Some(m) if m.is_certain => trf!("{} 설치가 필요한 형식입니다", "This format needs {}", m.title),
            Some(m) => trf!("{} 설치가 필요한 형식입니다. 이미 있다면 파일이 손상된 것 같습니다", "This format needs {}. If you have it already, the file is probably damaged", m.title),
            None => tr("손상되었거나 알 수 없는 형식이라 볼 수 없습니다", "It is damaged or in an unknown format and cannot be shown").to_string(),
        };
        let (c, t) = (ui.c, ui.t);
        let mut rows = area.center(area.w.min(620.0), 142.0);
        c.icon(rows.cut_top(40.0, 8.0), icon::PICTURE, 34.0, t.faint);
        c.text(rows.cut_top(22.0, 2.0), &name, STRONG, Align::Center, t.text);
        c.text(rows.cut_top(20.0, 14.0), &reason, BODY, Align::Center, t.dim);
        let (store, other) = (ui.button_width(STORE.get(), false), ui.button_width(OTHER.get(), false));
        let mut row = rows.center(if missing.is_some() { store + 8.0 + other } else { other }, 36.0);
        if let Some(missing) = missing {
            if ui.button(("store", position), row.cut_left(store, 8.0), None, STORE.get(), Look::Primary) {
                ui.later(move |_| shell::open_address(&missing.address()));
            }
        }
        if ui.button(("other-app", position), row, None, OTHER.get(), Look::Normal) {
            self.open_elsewhere(position);
        }
    }

    /// The same if ffmpeg could show it. Nothing is downloaded before somebody asks for it.
    fn offer_help(&mut self, ui: &mut Ui, area: Rect, position: usize, missing: Option<Missing>) {
        #[derive(Clone, Copy, PartialEq)]
        enum Answer {
            Bring,
            Store,
            Elsewhere,
            Stop,
        }
        const SOURCE: Text = Text("공식 출처 ffmpeg.org", "Official source: ffmpeg.org");
        let (c, t) = (ui.c, ui.t);
        let mut rows = area.center(area.w.min(620.0), 174.0);
        let progress = self.bringing.as_ref().map(|Bringing(_, progress)| (progress.done.load(Ordering::Relaxed), progress.whole.load(Ordering::Relaxed)));
        let reason = match (progress, &self.regret) {
            (Some((0, _)), _) => tr("FFmpeg를 받는 중입니다 · 연결하는 중…", "Downloading FFmpeg · Connecting…").to_string(),
            (Some((done, whole)), _) if done < whole => trf!("FFmpeg를 받는 중입니다 · {} / {}", "Downloading FFmpeg · {} / {}", format_size(done), format_size(whole)),
            (Some(_), _) => tr("FFmpeg의 압축을 푸는 중…", "Unpacking FFmpeg…").to_string(),
            (None, Some(regret)) => regret.clone(),
            (None, None) => tr("FFmpeg가 있으면 볼 수 있는 형식입니다. 한 번만 받으면 됩니다", "FFmpeg can show this format. It only has to be downloaded once").to_string(),
        };
        c.icon(rows.cut_top(40.0, 8.0), if progress.is_some() { icon::DOWNLOAD } else { icon::PICTURE }, 34.0, t.faint);
        c.text(rows.cut_top(22.0, 2.0), &self.album.entries[position].name, STRONG, Align::Center, t.text);
        c.text(rows.cut_top(20.0, 14.0), &reason, BODY, Align::Center, t.dim);

        let mut answers = vec![(Answer::Elsewhere, tr("기본 앱으로 열기", "Open in default app"))];
        if progress.is_some() {
            answers.insert(0, (Answer::Stop, tr("취소", "Cancel")));
        } else {
            if missing.is_some() {
                answers.insert(0, (Answer::Store, tr("Microsoft Store에서 받기", "Get it from Microsoft Store")));
            }
            answers.insert(0, (Answer::Bring, tr("받아서 바로 보기", "Download and view")));
        }
        let width = |ui: &Ui, answers: &[(Answer, &str)]| answers.iter().map(|(_, label)| ui.button_width(label, false) + 8.0).sum::<f32>() - 8.0;
        // The strip may be narrow. What is most important comes first.
        while answers.len() > 1 && width(ui, &answers) > rows.w {
            answers.pop();
        }
        let mut row = rows.cut_top(36.0, 12.0);
        row = row.center(width(ui, &answers), row.h);
        let mut chosen = None;
        for (answer, label) in answers {
            let look = if answer == Answer::Bring { Look::Primary } else { Look::Normal };
            if ui.button(("help", position, label), row.cut_left(ui.button_width(label, false), 8.0), None, label, look) {
                chosen = Some(answer);
            }
        }
        if let Some((done, whole)) = progress {
            let line = rows.center(rows.w.min(280.0), 5.0);
            c.fill(line, 2.5, t.text.fade(0.12));
            let part = if whole > 0 { (done as f32 / whole as f32).min(1.0) } else { 0.0 };
            c.fill(Rect { w: (line.w * part).max(5.0), ..line }, 2.5, t.accent);
        } else {
            // Whoever does not want to get it from here can do that there.
            let (source, about) = (SOURCE.get(), format!("  ·  {}", update::about_ffmpeg()));
            let (first, second) = (c.text_width(source, SMALL), c.text_width(&about, SMALL));
            let mut line = rows.center((first + second).min(rows.w), 20.0);
            if ui.link(("help-source", position), line.x, line.y, line.h, source, SMALL) {
                ui.later(|_| shell::open_address(update::FFMPEG_PAGE));
            }
            line.cut_left(first, 0.0);
            c.text(line, &about, SMALL, Align::Left, t.dim);
        }
        match chosen {
            Some(Answer::Bring) => self.bring_help(),
            Some(Answer::Store) => {
                if let Some(missing) = missing {
                    ui.later(move |_| shell::open_address(&missing.address()));
                }
            }
            Some(Answer::Elsewhere) => self.open_elsewhere(position),
            Some(Answer::Stop) => self.bringing = None,
            None => return,
        }
        ui.s.animating = true;
    }

    fn bring_help(&mut self) {
        self.regret = None;
        let (bring, store, progress) = (self.bring, self.album.store.clone(), Arc::<Progress>::default());
        let own = progress.clone();
        // It may have come in the meantime.
        let get = move || if store.help().has_tool() { Ok(()) } else { bring(&own) };
        self.bringing = Some(Bringing(Task::start(self.waker, get), progress));
    }

    /// As soon as it is there, the pictures are tried again.
    fn look_after_help(&mut self, ui: &mut Ui) {
        let Some(Bringing(task, _)) = &self.bringing else { return };
        match task.poll() {
            None => return ui.wake_in(0.1),
            Some(Ok(Ok(()))) => stills::helper_has_come(),
            Some(Ok(Err(reason))) => self.regret = Some(reason.lines().next().unwrap_or_default().to_string()),
            Some(Err(_)) => self.regret = Some(tr("FFmpeg를 받지 못했습니다", "Could not download FFmpeg").into()),
        }
        self.bringing = None;
        ui.s.animating = true;
    }

    // ---- continuous scrolling ----

    fn strip_frame(&mut self, ui: &mut Ui, view: Rect) {
        let c = ui.c;
        let width = self.strip_width.min(view.w).max(160.0);
        // Steps of 128 pixels, so that resizing does not decode everything again and again.
        let detail = Detail::Width(((width * c.scale / 128.0).ceil() * 128.0) as u32);
        let last = self.album.entries.len() - 1;
        let gap = c.snap(self.config.strip_gap as f32);
        let ahead = match self.config.preload {
            Amount::Small => 1,
            Amount::Usual => 2,
            Amount::Large => 6,
        };
        for position in self.at.saturating_sub(2)..=(self.at + 4 + ahead).min(last) {
            let id = self.id(position);
            // Without holding on to them. Long strips are so large that those further away have to make room.
            if let Ok(Some(p)) = self.pictures.peek((id, detail)) {
                self.sizes.insert(id, (p.width as f32, p.height as f32));
            }
        }
        let height = |s: &Show, position: usize| match s.sizes.get(&s.id(position)) {
            _ if s.pictures.is_broken(s.id(position)) => c.snap(240.0),
            Some((w, h)) => c.snap(width * h / w),
            // Unknown pictures are assumed to look like the one before.
            None => width * 1.4,
        };
        // From the beginning of one picture to that of the next.
        let step = |s: &Show, position: usize| height(s, position) + if position < last { gap } else { 0.0 };

        if !ui.is_blocked() {
            let wheel = std::mem::take(&mut ui.s.input.wheel);
            let mut by = 0.0;
            if ui.s.input.ctrl && wheel != 0.0 {
                self.widen(ui, 1.12f32.powf(-wheel), view);
            } else {
                by += wheel * 170.0;
            }
            let page = view.h * 0.88;
            let keys = [(ViewerAction::ScrollDown, 130.0), (ViewerAction::ScrollUp, -130.0), (ViewerAction::ReadOn, page), (ViewerAction::ReadBack, -page)];
            by += keys.iter().filter(|(action, _)| self.pressed(ui, *action)).map(|(_, by)| by).sum::<f32>();
            if by > 0.0 && self.strip.at_end || by < 0.0 && self.strip.at_start {
                self.beyond(ui, by > 0.0);
            } else if by != 0.0 {
                if self.strip.rest * by < 0.0 {
                    self.strip.rest = 0.0;
                }
                self.strip.rest += by;
                self.strip.from_end = false;
                self.ending = None;
            }
            for (action, factor) in [(ViewerAction::ZoomIn, 1.15), (ViewerAction::ZoomOut, 1.0 / 1.15)] {
                // Together with Ctrl, the usual keys have never done anything to a strip.
                let is_meant = |key: KeyChord| !key.ctrl || !action.usual().contains(&KeyChord { shift: false, ..key });
                if self.shortcuts.take_key(ui, action, self.now()).is_some_and(is_meant) {
                    self.widen(ui, factor, view);
                }
            }
            if self.pressed(ui, ViewerAction::Next) || std::mem::take(&mut ui.s.input.forward) {
                self.jump(ui, true);
            }
            if self.pressed(ui, ViewerAction::Previous) || std::mem::take(&mut ui.s.input.back) {
                self.jump(ui, false);
            }
        }
        if self.strip.rest.abs() > 0.4 {
            let part = if ui.style.static_mode { self.strip.rest } else { self.strip.rest * (1.0 - (-ui.s.dt * 15.0).exp()) };
            self.strip.offset += part;
            self.strip.rest -= part;
            ui.s.animating = true;
        } else {
            self.strip.rest = 0.0;
        }
        // Dragging works like on a phone.
        let touch = ui.touch(id("sheet"), below_title(view));
        let mouse = ui.s.input.mouse;
        if touch.pressed {
            self.dragged = Some(mouse);
            self.strip.from_end = false;
        }
        if touch.double && matches!(self.config.double_click, DoubleClick::FullScreen | DoubleClick::Close) {
            // The window is about to change under the mouse.
            self.dragged = None;
            match self.config.double_click {
                DoubleClick::FullScreen => self.toggle_fullscreen(ui),
                _ => self.leave = Some(Leave::Back),
            }
        }
        if !touch.held {
            self.dragged = None;
        }
        // Unless all of it can be seen at once. Then the window comes along instead.
        let fits = self.strip.at_start && self.strip.at_end;
        if let Some(from) = self.dragged {
            if !fits {
                self.strip.offset -= mouse.1 - from.1;
                self.strip.rest = 0.0;
            }
            self.dragged = Some(mouse);
        }
        ui.move_window_by(touch, fits);

        if self.strip.from_end {
            (self.at, self.strip.offset) = (last, height(self, last));
        }
        // Normalize to the picture at the top edge.
        while self.strip.offset < 0.0 && self.at > 0 {
            self.at -= 1;
            self.strip.offset += step(self, self.at);
        }
        while self.at < last && self.strip.offset >= step(self, self.at) {
            self.strip.offset -= step(self, self.at);
            self.at += 1;
        }
        // The end of the last picture stops at the bottom of the window.
        let mut below = -self.strip.offset;
        for position in self.at..=last {
            below += step(self, position);
            if below > view.h {
                break;
            }
        }
        if below < view.h {
            self.strip.offset -= view.h - below;
            while self.strip.offset < 0.0 && self.at > 0 {
                self.at -= 1;
                self.strip.offset += step(self, self.at);
            }
            self.strip.rest = self.strip.rest.min(0.0);
        }
        let was_at_edge = (self.strip.at_start, self.strip.at_end);
        self.strip.at_end = below <= view.h + 1.0;
        if self.at == 0 && self.strip.offset < 0.0 {
            self.strip.offset = 0.0;
            self.strip.rest = self.strip.rest.max(0.0);
        }
        self.strip.at_start = self.at == 0 && self.strip.offset < 1.0;
        if self.strip.at_start && !was_at_edge.0 || self.strip.at_end && !was_at_edge.1 {
            self.strip.edge = ui.s.time;
        }
        let is_known = |p: usize| self.sizes.contains_key(&self.id(p)) || self.pictures.is_broken(self.id(p));
        self.strip.from_end &= !(self.at..=last).all(is_known);

        let x = c.snap(view.cx() - width / 2.0);
        let mut y = view.y - c.snap(self.strip.offset);
        let mut position = self.at;
        let mut wait = f64::INFINITY;
        let (animate, sharp) = (self.config.animate, self.config.sharp_from());
        while position <= last && y < view.bottom() {
            let area = Rect::new(x, y, width, height(self, position));
            let id = self.id(position);
            let failed = self.pictures.peek((id, detail)).is_err();
            if self.config.checkerboard && self.pictures.best(id).is_some() {
                self.draw_board(ui, area);
            }
            match self.pictures.best(id) {
                Some(picture) => {
                    // Many low pictures fit into a window, more than were looked at above.
                    if let std::collections::hash_map::Entry::Vacant(unknown) = self.sizes.entry(id) {
                        unknown.insert((picture.width as f32, picture.height as f32));
                        ui.s.animating = true;
                    }
                    let left = picture.draw(c, area, if animate { ui.s.time } else { 0.0 }, sharp);
                    wait = if animate { wait.min(left) } else { wait };
                }
                None if failed => {
                    c.fill(area, 0.0, ui.t.text.fade(0.03));
                    self.draw_broken(ui, area, position);
                }
                None => ui.spinner((area.cx(), (area.y.max(view.y) + area.bottom().min(view.bottom())) / 2.0), 13.0),
            }
            y += step(self, position);
            position += 1;
        }
        if wait.is_finite() {
            ui.wake_in(wait);
        }
        let near = (position..=(position + ahead).min(last)).chain((self.at.saturating_sub(2)..self.at).rev());
        let seen: Vec<u32> = (self.at..position).map(|p| self.id(p)).collect();
        let near = near.map(|p| self.id(p)).filter(|id| !self.album.store.is_in_cloud(*id)).map(|id| (id, detail)).collect();
        self.pictures.want_near(seen.iter().map(|id| (*id, detail)).collect(), near, if animate { seen } else { Vec::new() });
    }

    /// To the beginning of the next or the previous picture of the strip.
    fn jump(&mut self, ui: &mut Ui, forward: bool) {
        if forward && self.strip.at_end || !forward && self.strip.at_start {
            return self.beyond(ui, forward);
        }
        self.at = match forward {
            true => (self.at + 1).min(self.album.entries.len() - 1),
            false if self.strip.offset > 4.0 => self.at,
            false => self.at.saturating_sub(1),
        };
        self.strip = Strip::default();
        self.ending = None;
        ui.s.animating = true;
    }

    fn widen(&mut self, ui: &mut Ui, factor: f32, view: Rect) {
        let before = self.strip_width.min(view.w);
        self.strip_width = (before * factor).clamp(240.0, 2400.0);
        self.strip.offset *= self.strip_width.min(view.w) / before;
        self.config.strip_width = self.strip_width as u32;
        Config::update(|c| c.strip_width = self.strip_width as u32);
        ui.s.animating = true;
    }

    // ---- commands ----

    /// Keys for reading.
    fn book_keys(&mut self, ui: &mut Ui) {
        if ui.is_blocked() {
            return;
        }
        // Without any pairs, nobody has these keys.
        let forward = self.pressed(ui, ViewerAction::ShiftForward);
        if forward || self.pressed(ui, ViewerAction::ShiftBack) {
            self.shift_pairs(ui, forward);
        }
        let forward = self.pressed(ui, ViewerAction::NextVolume);
        if forward || self.pressed(ui, ViewerAction::PreviousVolume) {
            if self.volumes.get(forward).is_some() {
                self.open_volume(ui, forward);
            } else if self.finding.is_none() {
                self.say(ui, if forward { tr("이 폴더에는 다음 권이 없습니다", "There is no next volume in this folder") } else { tr("이 폴더에는 이전 권이 없습니다", "There is no previous volume in this folder") });
            }
        }
        if self.pressed(ui, ViewerAction::BookMode) {
            let comic = self.mode == PageMode::Comic;
            self.set_mode(ui, if comic { PageMode::Single } else { PageMode::Comic });
            self.say(ui, if comic { tr("사진처럼 한 장씩 봅니다", "Showing single pictures") } else { tr("만화책처럼 봅니다", "Showing it like a comic") });
        }
        for (action, command) in [(ViewerAction::Trim, command::TRIM), (ViewerAction::ReadingDirection, command::RIGHT_TO_LEFT)] {
            if self.mode == PageMode::Comic && self.pressed(ui, action) {
                self.command(ui, command);
            }
        }
    }

    /// Moves the border between the pairs by one page, and shows the new pair.
    fn shift_pairs(&mut self, ui: &mut Ui, forward: bool) {
        // What was kept apart the last time may be wide, as long as nobody has seen it.
        let is_wide = |p: usize| self.is_wide(p) || p > 0 && p < self.album.entries.len() && self.alone.contains(&p) && self.size(p).is_none();
        let mut alone = self.alone.clone();
        alone.extend(self.prop);
        let outcome = pairs::shift(self.album.entries.len(), &mut alone, &is_wide, self.at, forward);
        let (page, text) = match outcome {
            Shift::Pair(start) => (start, trf!("{}쪽과 {}쪽을 나란히 놓았습니다", "Pages {} and {} are side by side", format_count(start as u64 + 1), format_count(start as u64 + 2))),
            Shift::Cover => (0, tr("표지를 혼자 두었습니다", "The cover is on its own").to_string()),
            Shift::Wide => return self.say(ui, tr("가로로 넓은 쪽이라 혼자 보여 줍니다", "This page is wide, so it is shown on its own")),
            Shift::BesideWide => return self.say(ui, tr("옆 쪽이 가로로 넓어서 짝지을 수 없습니다", "The page next to it is wide, so they cannot be paired")),
            Shift::Nothing => return self.say(ui, tr("짝지을 쪽이 없습니다", "There is no page to pair it with")),
        };
        let cover = alone.contains(&0);
        if cover != self.alone.contains(&0) && !self.is_wide(0) {
            self.cover = Some(cover);
        }
        self.alone = alone;
        self.pair_anew(page);
        self.changed_at = ui.s.time;
        self.say(ui, &text);
    }

    /// Whether the first page has the empty side of a book next to it. The user goes on seeing the page where they are.
    fn toggle_cover(&mut self, ui: &mut Ui) {
        let here = self.at;
        let is_alone = !self.alone.contains(&0);
        let mut alone = self.alone.clone();
        if is_alone {
            alone.insert(0);
        } else {
            alone.remove(&0);
        }
        if !self.is_wide(0) {
            // Otherwise the cover could stay alone, because nothing could lie next to it, or there could be two single pages
            // in a row further back. What was kept apart the last time may be wide, as long as nobody has seen it.
            let is_wide = |p: usize| self.is_wide(p) || p > 0 && self.alone.contains(&p) && self.size(p).is_none();
            pairs::heal_after(self.album.entries.len(), &mut alone, &is_wide, is_alone as usize);
        }
        self.alone = alone;
        self.cover = Some(is_alone);
        self.pair_anew(here);
        self.changed_at = ui.s.time;
        self.say(ui, match is_alone {
            true => tr("표지를 혼자 두었습니다", "The cover is on its own"),
            false if self.is_wide(0) => tr("표지가 가로로 넓어서 그래도 혼자 보여 줍니다", "The cover is wide, so it is still shown on its own"),
            false => tr("표지도 다음 쪽과 나란히 놓았습니다", "The cover is now next to the following page"),
        });
    }

    fn common_keys(&mut self, ui: &mut Ui) {
        if ui.is_blocked() {
            return;
        }
        // In a strip, the very top and the very end are meant, even within the same picture.
        if self.pressed(ui, ViewerAction::First) {
            self.go(ui, 0);
            self.strip = Strip::default();
            ui.s.animating = true;
        }
        if self.pressed(ui, ViewerAction::Last) {
            self.go(ui, self.album.entries.len() - 1);
            self.strip = Strip { from_end: true, ..Default::default() };
            ui.s.animating = true;
        }
        if self.pressed(ui, ViewerAction::FullScreen) {
            self.toggle_fullscreen(ui);
        }
        if self.pressed(ui, ViewerAction::Info) {
            if let Some(hint) = self.info.next(ui, self.config.tab_key) {
                self.say(ui, hint);
            }
        }
        if self.pressed(ui, ViewerAction::Close) {
            if self.ending.is_some() {
                self.ending = None;
            } else if self.slides.is_some() {
                self.end_slides(ui);
            } else if ui.s.fullscreen && !self.came_full {
                ui.s.set_fullscreen = Some(false);
            } else {
                self.leave = Some(Leave::Back);
            }
        }
        if self.pressed(ui, ViewerAction::Back) {
            self.leave = Some(Leave::Back);
        }
        if !self.is_dropped() && self.pressed(ui, ViewerAction::Overview) {
            self.leave = Some(Leave::Overview);
        }
        // This one closes every window, so it is always the same.
        if ui.key_with(VK_W, true, false) {
            self.leave = Some(Leave::Window);
        }
        for (action, command) in [
            (ViewerAction::Slideshow, command::SLIDES),
            (ViewerAction::Controls, command::NEAR),
            (ViewerAction::Clear, command::CLEAR),
            (ViewerAction::Pin, command::PIN),
            (ViewerAction::Copy, command::COPY),
            (ViewerAction::Crop, command::CROP),
            (ViewerAction::Convert, command::CONVERT),
            (ViewerAction::Save, command::SAVE),
            (ViewerAction::Delete, command::DELETE),
            (ViewerAction::Keep, command::KEEP),
        ] {
            if self.pressed(ui, action) {
                self.command(ui, command);
            }
        }
        if std::mem::take(&mut ui.s.input.middle) {
            match self.config.middle_click {
                MiddleClick::Nothing => {}
                MiddleClick::FullScreen => self.toggle_fullscreen(ui),
                MiddleClick::Actual if self.mode == PageMode::Strip => {}
                MiddleClick::Actual => {
                    self.zoom = Some(if self.camera.fit { Zoom::Actual } else { Zoom::Fit });
                    ui.s.animating = true;
                }
                MiddleClick::Close => self.leave = Some(Leave::Back),
            }
        }
        if std::mem::take(&mut ui.s.input.right) {
            let at = ui.s.input.mouse;
            self.open_menu(Rect::new(at.0, at.1, 0.0, 0.0), ui.s.topmost);
        }
        ui.s.input.text.clear();
    }

    fn path(&self, position: usize) -> Option<PathBuf> {
        match (&self.album.origin, &self.album.entries[position]) {
            // Without a name, that would be the folder itself.
            (_, entry) if entry.id == NOTHING => None,
            (Origin::Folder(folder), entry) => Some(folder.join(&entry.name)),
            (Origin::Archive(_) | Origin::Dropped(_), _) => None,
        }
    }

    /// There is no place that it comes from, neither to show nor to go back to.
    fn is_dropped(&self) -> bool {
        matches!(self.album.origin, Origin::Dropped(_))
    }

    /// The PDF file, if there is one on the disk and not only for the moment.
    pub fn paper(&self) -> Option<&Path> {
        self.album.store.pdf().filter(|pdf| !pdf.is_inside()).map(|_| self.album.origin.path())
    }

    /// Where all of this comes from, for the way out: other pictures, or what a PDF file lies next to.
    fn elsewhere(&self) -> (char, String) {
        let tip = |action, text| self.shortcuts.tip(action, text);
        match self.album.store.pdf() {
            None if self.is_dropped() => (icon::CANCEL, tip(ViewerAction::Close, tr("닫기", "Close"))),
            None => (icon::GRID, tip(ViewerAction::Overview, tr("모아 보기", "Overview"))),
            Some(pdf) if pdf.is_inside() => (icon::ZIP, tip(ViewerAction::Overview, tr("압축파일에서 보기", "Show in archive"))),
            Some(_) => (icon::FOLDER, tip(ViewerAction::Overview, tr("폴더에서 보기", "Show in folder"))),
        }
    }

    fn open_menu(&mut self, anchor: Rect, is_pinned: bool) {
        let in_folder = matches!(self.album.origin, Origin::Folder(_));
        let pdf = self.album.store.pdf();
        let key = |action| self.shortcuts.hint_in(action, self.is_reversed());
        let mut items = vec![
            MenuItem::new(command::SAVE, Some(icon::SAVE), tr("다른 이름으로 저장…", "Save as…")).hint(&key(ViewerAction::Save)),
            MenuItem::new(command::COPY, Some(icon::COPY), tr("복사", "Copy")).hint(&key(ViewerAction::Copy)),
            MenuItem::new(command::KEEP, Some(icon::HEART), tr("찜하기", "Add to favorites")).hint(&key(ViewerAction::Keep)),
        ];
        if self.mode == PageMode::Single {
            items.push(MenuItem::new(command::TURN, Some(icon::ROTATE), tr("오른쪽으로 돌리기", "Rotate right")).hint(&key(ViewerAction::RotateRight)));
            if pdf.is_none() {
                // What cannot be done says why.
                let problem = self.crop_problem();
                items.push(MenuItem::new(command::CROP, Some(CROP), tr("영역 잘라 저장…", "Crop & save…")).hint(problem.unwrap_or(&key(ViewerAction::Crop))).enabled(problem.is_none()));
                items.push(MenuItem::new(command::DESKTOP, Some(icon::DESKTOP), tr("배경화면으로 쓰기", "Set as wallpaper")));
            }
        }
        if pdf.is_none() {
            let problem = self.convert_problem();
            items.push(MenuItem::new(command::CONVERT, Some(icon::PICTURE), tr("다른 형식으로 변환…", "Convert to another format…")).hint(problem.unwrap_or(&key(ViewerAction::Convert))).enabled(problem.is_none()));
        }
        items.push(self.info.entry(command::FACTS, self.config.tab_key));
        if !pdf.is_some_and(Pdf::is_inside) && !self.is_dropped() {
            let label = if in_folder || pdf.is_some() { tr("파일 위치 열기", "Show file in Explorer") } else { tr("압축파일 위치 열기", "Show archive in Explorer") };
            items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER_OPEN), label));
        }
        if in_folder {
            items.push(MenuItem::new(command::DELETE, Some(icon::TRASH), tr("휴지통으로 보내기", "Move to Recycle Bin")).hint(&key(ViewerAction::Delete)));
        }
        items.push(MenuItem::separator());
        if self.mode == PageMode::Comic {
            items.push(MenuItem::submenu(command::COMIC, Some(icon::BOOK), tr("만화", "Comic"), self.comic_entries()));
        }
        let volumes = [(true, command::NEXT_VOLUME, tr("다음", "Next")), (false, command::LAST_VOLUME, tr("이전", "Previous"))];
        let volumes = volumes.iter().filter_map(|(forward, command, label)| {
            let title = shorten(&self.volume_title(*forward)?, 26);
            let hint = key(if *forward { ViewerAction::NextVolume } else { ViewerAction::PreviousVolume });
            Some(MenuItem::new(*command, None, format!("{label}: {title}")).hint(&hint))
        });
        items.extend(volumes);
        // Nothing may have come since the last line.
        if items.last().is_some_and(|item| item.id != u32::MAX) {
            items.push(MenuItem::separator());
        }
        if self.album.entries.len() > 1 {
            items.push(MenuItem::new(command::SLIDES, Some(icon::PLAY), tr("슬라이드쇼", "Slideshow")).hint(&key(ViewerAction::Slideshow)).checked(self.slides.is_some()));
            if self.mode == PageMode::Single {
                items.push(MenuItem::new(command::SHUFFLE, None, tr("슬라이드쇼 순서 섞기", "Shuffle slideshow")).checked(self.config.shuffle));
            }
        }
        items.push(MenuItem::new(command::CLEAR, None, tr("또렷하게 보기", "Clearer view")).hint(&key(ViewerAction::Clear)).checked(self.is_clear));
        let is_near = self.controls() == Controls::Near;
        items.push(MenuItem::new(command::NEAR, None, tr("가까이 가면 도구 보이기", "Show tools near the edges")).hint(&key(ViewerAction::Controls)).checked(is_near));
        items.push(chrome::pin_entry(command::PIN, is_pinned).hint(&key(ViewerAction::Pin)));
        items.push(MenuItem::new(command::SETTINGS, Some(icon::SETTINGS), tr("설정…", "Settings…")));
        self.menu = Some(Menu::below(anchor, items));
    }

    /// How the pages of a comic lie, and what happens to them.
    fn comic_entries(&self) -> Vec<MenuItem> {
        let key = |action| self.shortcuts.hint_in(action, self.is_reversed());
        let mut items = vec![MenuItem::new(command::RIGHT_TO_LEFT, None, tr("오른쪽부터 읽기 (일본 만화)", "Read from the right (Japanese comics)")).hint(&key(ViewerAction::ReadingDirection)).checked(self.right_to_left)];
        if self.pairs {
            items.push(MenuItem::new(command::SHIFT, None, tr("한 쪽 밀어 짝 맞추기", "Shift by one page to match pairs")).hint(&key(ViewerAction::ShiftForward)));
            items.push(MenuItem::new(command::COVER, None, tr("표지는 혼자 두기", "Keep the cover on its own")).checked(self.alone.contains(&0)));
        }
        items.push(MenuItem::new(command::TRIM, None, tr("흰 여백 자르기", "Trim white margins")).hint(&key(ViewerAction::Trim)).checked(self.config.trim));
        items.push(MenuItem::new(command::ONE_PAGE, None, tr("한 쪽씩만 보기", "Single pages only")).checked(self.config.one_page));
        items.push(MenuItem::new(command::FLIP, None, tr("책장 넘기는 효과", "Page-turning effect")).checked(self.config.flip));
        items
    }

    fn volume_title(&self, forward: bool) -> Option<String> {
        let is_file = matches!(self.album.origin, Origin::Archive(_));
        self.volumes.get(forward).map(|p| title_of(p, is_file))
    }

    fn command(&mut self, ui: &mut Ui, command: u32) {
        let entry = &self.album.entries[self.at];
        let name = entry.name.rsplit('/').next().unwrap_or(&entry.name).to_string();
        let (store, id, waker) = (self.album.store.clone(), entry.id, self.waker);
        match command {
            command::SAVE => {
                let (sender, receiver) = channel();
                let alive = StayAlive::new();
                let task = Task::start(waker, move || {
                    let _alive = alive;
                    // Ends without an answer when the dialog is cancelled.
                    let target: PathBuf = receiver.recv().map_err(|_| String::new())?;
                    let data = store.read(id, &Control::default()).ok_or(tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
                    std::fs::write(&target, &*data).map_err(|e| dz_engine::error::os_message(&e))?;
                    Ok(tr("저장했습니다", "Saved").to_string())
                });
                self.task = Some(task);
                ui.later(move |hwnd| {
                    if let Some(target) = shell::pick_new_file(hwnd, tr("사진 저장", "Save picture"), &name) {
                        let _ = sender.send(target);
                    }
                });
            }
            command::COPY => {
                let path = self.path(self.at);
                let task = Task::start(waker, move || {
                    let data = store.read(id, &Control::default()).ok_or(tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
                    shell::copy_picture(waker.owner(), &data, path, &name).map_err(|e| trf!("복사하지 못했습니다: {}", "Could not copy: {}", e.message()))?;
                    Ok(tr("복사했습니다", "Copied").to_string())
                });
                self.task = Some(task);
            }
            command::KEEP => {
                let (sender, receiver) = channel();
                let (path, alive) = (self.path(self.at), StayAlive::new());
                self.task = Some(Task::start(waker, move || {
                    let _alive = alive;
                    // Ends without an answer when nobody chooses a folder.
                    let folder: PathBuf = receiver.recv().map_err(|_| String::new())?;
                    // Before the picture, so that a new one does not get the date of the old one along with it.
                    let date = path.and_then(|p| p.metadata().ok()?.modified().ok());
                    let data = store.read(id, &Control::default()).ok_or(tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
                    let is_new = keep::copy_to(&folder, &name, date, &data)?;
                    let place = shorten(&title_of(&folder, false), 24);
                    Ok(if is_new { trf!("찜했습니다 · {place}", "Added to favorites · {place}") } else { trf!("이미 찜한 사진입니다 · {place}", "Already in favorites · {place}") })
                }));
                // Another window may have asked for it by now.
                if let Some(folder) = Config::load().favorites {
                    let _ = sender.send(folder);
                } else {
                    ui.later(move |hwnd| {
                        if let Some(folder) = shell::pick_folder(hwnd, tr("찜한 사진을 모을 폴더", "Folder for favorite pictures"), shell::pictures().as_deref()) {
                            Config::update(|c| c.favorites = Some(folder.clone()));
                            let _ = sender.send(folder);
                        }
                    });
                }
            }
            command::DESKTOP => {
                let (quarters, (w, h), alive) = (self.turn(self.at), ui.s.monitor, StayAlive::new());
                self.task = Some(Task::start(waker, move || {
                    let _alive = alive;
                    let data = store.read(id, &Control::default()).ok_or(tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
                    // Windows cuts off what does not fit, so the shorter side has to be long enough.
                    keep::put_on_desktop(&data, &name, quarters, w.max(h) * 2)?;
                    Ok(tr("배경화면으로 바꿨습니다", "Set as wallpaper").to_string())
                }));
            }
            command::REVEAL => match (&self.album.origin, self.path(self.at)) {
                (_, Some(path)) => shell::show_in_explorer(&path),
                (Origin::Archive(path), None) | (Origin::Folder(path), None) => shell::show_in_explorer(path),
                (Origin::Dropped(_), None) => {}
            },
            command::DELETE if self.path(self.at).is_none() => {}
            // One after the other. It only takes a moment.
            command::DELETE if self.recycling.is_some() => self.say(ui, tr("앞의 사진을 아직 지우고 있습니다", "The previous picture is still being deleted")),
            command::DELETE if self.config.ask_delete => self.deleting = Some(id),
            command::DELETE => self.recycle(id),
            command::TURN => self.turn_picture(ui, 1),
            command::CROP => self.start_crop(ui),
            command::CONVERT => match self.convert_problem() {
                Some(problem) => self.say(ui, problem),
                None => self.leave = Some(Leave::Convert),
            },
            command::RIGHT_TO_LEFT => {
                self.right_to_left = !self.right_to_left;
                self.config.right_to_left = self.right_to_left;
                Config::update(|c| c.right_to_left = self.right_to_left);
                self.start_over();
                self.say(ui, if self.right_to_left { tr("오른쪽에서 왼쪽으로 읽습니다", "Reading from right to left") } else { tr("왼쪽에서 오른쪽으로 읽습니다", "Reading from left to right") });
            }
            command::SHIFT => self.shift_pairs(ui, true),
            command::COVER => self.toggle_cover(ui),
            command::TRIM => {
                self.config.trim = !self.config.trim;
                Config::update(|c| c.trim = self.config.trim);
                self.start_over();
                self.say(ui, if self.config.trim { tr("여백을 잘라 크게 봅니다", "Margins are trimmed for a larger view") } else { tr("여백까지 모두 봅니다", "Showing the whole page with margins") });
            }
            command::ONE_PAGE => {
                self.config.one_page = !self.config.one_page;
                Config::update(|c| c.one_page = self.config.one_page);
                self.start_over();
            }
            command::FLIP => {
                self.config.flip = !self.config.flip;
                Config::update(|c| c.flip = self.config.flip);
            }
            command::NEAR => {
                let (is_book, next) = (self.is_book(), self.other_controls());
                let set = |c: &mut Config| *if is_book { &mut c.comic_controls } else { &mut c.controls } = next;
                set(&mut self.config);
                Config::update(set);
                // Whoever chooses this wants to see how they go away.
                self.watch.rest(ui);
                self.say(ui, chrome::explain(next));
            }
            command::CLEAR => {
                self.is_clear = !self.is_clear;
                self.polish();
                self.say(ui, if self.is_clear { tr("또렷하게 봅니다 · 파일은 바뀌지 않습니다", "Clearer view · the file is not changed") } else { tr("있는 그대로 봅니다", "Showing it as it is") });
            }
            command::SLIDES => self.toggle_slides(ui),
            command::SHUFFLE => {
                self.config.shuffle = !self.config.shuffle;
                Config::update(|c| c.shuffle = self.config.shuffle);
                self.say(ui, if self.config.shuffle { tr("슬라이드쇼를 섞어서 보여 줍니다", "The slideshow is shuffled") } else { tr("슬라이드쇼를 차례대로 보여 줍니다", "The slideshow runs in order") });
            }
            command::FACTS => self.info.toggle(ui),
            command::PIN => {
                let text = chrome::toggle_pin(ui);
                self.say(ui, text);
            }
            command::SETTINGS => self.leave = Some(Leave::Settings),
            command::NEXT_VOLUME | command::LAST_VOLUME => self.open_volume(ui, command == command::NEXT_VOLUME),
            _ => {}
        }
        ui.s.animating = true;
    }

    /// Near if they were not, otherwise what they were before that.
    fn other_controls(&mut self) -> Controls {
        let (before, not_near) = (self.controls(), &mut self.not_near[self.is_book() as usize]);
        if before == Controls::Near {
            return *not_near;
        }
        *not_near = before;
        Controls::Near
    }

    fn open_elsewhere(&mut self, position: usize) {
        let path = self.path(position);
        let entry = &self.album.entries[position];
        let (store, id, name) = (self.album.store.clone(), entry.id, entry.name.rsplit('/').next().unwrap_or_default().to_string());
        self.task = Some(Task::start(self.waker, move || {
            let failed = |e: windows::core::Error| trf!("열지 못했습니다: {}", "Could not open it: {}", e.message());
            if let Some(path) = path {
                shell::open(&path).map_err(failed)?;
                return Ok(tr("기본 앱으로 열었습니다", "Opened in the default app").to_string());
            }
            let data = store.read(id, &Control::default()).ok_or(tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
            let session = crate::session::Session::new().map_err(|e| e.to_string())?;
            let file = session.root.join(names::safe_components(&name).join("_"));
            std::fs::write(&file, &*data).map_err(|e| e.to_string())?;
            shell::open(&file).map_err(failed)?;
            session.keep();
            Ok(tr("기본 앱으로 열었습니다", "Opened in the default app").to_string())
        }));
    }

    fn position_of(&self, id: u32) -> Option<usize> {
        self.album.entries.iter().position(|entry| entry.id == id)
    }

    fn recycle(&mut self, id: u32) {
        let path = self.position_of(id).and_then(|position| self.path(position));
        let Some(path) = path.filter(|_| self.recycling.is_none()) else { return };
        let owner = self.waker.owner();
        let work = move || match recycle::recycle(&[path], owner) {
            Ok(()) => Ok(tr("휴지통으로 보냈습니다", "Moved to the Recycle Bin").to_string()),
            Err(e) => Err(e.to_string()),
        };
        self.recycling = Some((Task::start(self.waker, work), id));
    }

    /// Goes on without a picture whose file was deleted. The user may be looking at another one by now.
    fn forget(&mut self, ui: &mut Ui, id: u32) {
        self.changed = true;
        let Some(gone) = self.position_of(id) else { return };
        // Of a book, all pages after it may have other ones next to them now.
        let is_shown = gone == self.at || self.held.contains(&gone) || self.pairs;
        // In a random order, the one that is next is somewhere else.
        let next = self.deck.as_ref().filter(|_| gone == self.at).and_then(|d| d.next(id, true).or(d.next(id, false)));
        if let Some(deck) = &mut self.deck {
            deck.remove(id);
        }
        self.album.entries.remove(gone);
        // Everything after it moves up.
        let moved = |position: usize| position - (position > gone) as usize;
        for pages in [&mut self.alone, &mut self.doubtful] {
            *pages = pages.iter().filter(|p| **p != gone).map(|p| moved(*p)).collect();
        }
        self.prop = None;
        self.has_news = true;
        ui.s.animating = true;
        if self.album.entries.is_empty() {
            self.leave = Some(Leave::Back);
            // Nothing below may look at an empty album.
            self.album.entries.push(Entry { id: NOTHING, name: String::new(), size: 0 });
        }
        self.at = next.and_then(|id| self.position_of(id)).unwrap_or(moved(self.at).min(self.album.entries.len() - 1));
        if is_shown {
            self.at = self.start_of(self.at);
            self.start_over();
        } else {
            self.held.iter_mut().for_each(|p| *p = moved(*p));
        }
    }

    // ---- what is known about it ----

    /// What everybody can see without looking into the file.
    fn outlines(&self, position: usize) -> facts::Picture {
        let (entry, path) = (&self.album.entries[position], self.album.origin.path());
        match self.album.store.pdf() {
            // Its pages are no files, but all of them together are one.
            Some(pdf) => {
                let is_there = !pdf.is_inside();
                facts::Picture {
                    name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    place: path.parent().filter(|_| is_there).unwrap_or(Path::new("")).to_path_buf(),
                    bytes: path.metadata().map_or(0, |about| about.len()),
                    ..Default::default()
                }
            }
            None => {
                let in_archive = matches!(self.album.origin, Origin::Archive(_));
                let place = if self.is_dropped() { PathBuf::new() } else { path.to_path_buf() };
                facts::Picture { name: entry.name.clone(), place, in_archive, bytes: entry.size, pixels: self.pixels(entry.id) }
            }
        }
    }

    fn pixels(&self, id: u32) -> Option<(u32, u32)> {
        // Something else stands in the place of those that cannot be shown.
        self.sizes.get(&id).filter(|_| !self.pictures.is_broken(id)).map(|(w, h)| (*w as u32, *h as u32))
    }

    fn show_facts(&mut self, ui: &mut Ui, flight: f32) {
        let (id, now) = (self.current(), ui.s.time);
        if !self.info.is_needed() || id == NOTHING {
            // Whoever wants to know something again may have gone on to another picture by then.
            self.facts = None;
            self.reader.try_again();
            return;
        }
        if self.looked_at.0 != id {
            self.looked_at = (id, now);
        }
        let waited = now - self.looked_at.1;
        let is_file = self.album.store.pdf().is_none();
        // Whoever runs past many pictures does not want to know anything about most of them.
        const PASSING: f64 = 0.06;
        if !is_file {
        } else if waited >= PASSING || self.facts.is_none() {
            let is_here = |p: usize| p == self.at || !self.album.store.is_in_cloud(self.id(p));
            let near = [self.at, self.at + 1, self.at.wrapping_sub(1)].into_iter().filter(|p| *p < self.album.entries.len() && is_here(*p));
            let wishes: Vec<_> = near.map(|p| facts::Wish { id: self.id(p), bytes: self.album.entries[p].size, path: self.path(p), reach: if p == self.at { Reach::Anywhere } else { Reach::Here } }).collect();
            self.reader.want(&wishes);
        } else {
            ui.wake_in(PASSING - waited);
        }
        let known = self.reader.get(id);
        let seen = (id, known.is_some(), self.pixels(id));
        if self.facts.as_ref().is_none_or(|(own, _)| *own != seen) {
            // What was said about the last picture stays for a moment, as that picture itself does.
            if is_file && known.is_none() && waited < 0.4 && self.facts.is_some() {
                ui.wake_in(0.05);
            } else {
                self.facts = Some((seen, Facts::of_picture(&self.outlines(self.at), known)));
            }
        }
        let Some((_, facts)) = &self.facts else { return };
        if let Some(copied) = self.info.frame(ui, facts, flight) {
            let text = copied.take();
            self.say(ui, &text);
        }
    }

    // ---- another format ----

    /// Why no file of another format can be made of the current picture.
    fn convert_problem(&self) -> Option<&'static str> {
        let (id, is_file) = (self.current(), self.path(self.at).is_some());
        let moves = self.drawn.as_ref().is_some_and(|drawn| drawn.id == id && drawn.moves);
        let is_gif = names::extension(&self.album.entries[self.at].name) == "gif";
        if self.album.store.pdf().is_some() {
            Some(tr("PDF는 변환할 수 없습니다", "PDF pages cannot be converted"))
        } else if self.pictures.is_broken(id) || id == NOTHING {
            Some(tr("볼 수 없는 사진입니다", "This picture cannot be shown"))
        } else if moves && !is_gif {
            Some(tr("움직이는 그림은 변환할 수 없습니다", "Animated pictures cannot be converted"))
        } else if moves && !is_file {
            // What converts them needs a file.
            Some(tr("움직이는 그림은 파일로 저장한 뒤에 변환할 수 있습니다", "Save the animation as a file to convert it"))
        } else {
            None
        }
    }

    /// The current picture, for somebody who wants to have it in another format. One that is in an archive becomes a file next to that, and
    /// one that was dropped here goes to the desktop, unless they want it anywhere else.
    pub fn to_convert(&self) -> Option<ConvertInput> {
        if self.convert_problem().is_some() {
            return None;
        }
        if let Some(path) = self.path(self.at) {
            return Some(ConvertInput::File(path));
        }
        let folder = match &self.album.origin {
            Origin::Dropped(_) => shell::desktop().or_else(shell::pictures)?,
            Origin::Archive(path) | Origin::Folder(path) => path.parent()?.to_path_buf(),
        };
        let entry = &self.album.entries[self.at];
        let name = entry.name.rsplit('/').next().unwrap_or(&entry.name).to_string();
        Some(ConvertInput::Stored { store: self.album.store.clone(), id: entry.id, name, folder })
    }

    // ---- cutting out a part ----

    /// Why no part of the current picture can be cut out.
    fn crop_problem(&self) -> Option<&'static str> {
        let id = self.current();
        let drawn = self.drawn.as_ref().filter(|drawn| drawn.id == id && self.held == [self.at]);
        if self.album.store.pdf().is_some() {
            Some(tr("PDF는 잘라 낼 수 없습니다", "PDF pages cannot be cropped"))
        } else if self.mode != PageMode::Single {
            Some(tr("한 장씩 볼 때만 잘라 낼 수 있습니다", "Cropping works in single picture view"))
        } else if self.pictures.is_broken(id) || id == NOTHING {
            Some(tr("볼 수 없는 사진입니다", "This picture cannot be shown"))
        } else if drawn.is_some_and(|drawn| drawn.moves) {
            Some(crop::MOVING.get())
        } else if drawn.is_none() {
            Some(tr("사진을 아직 불러오는 중입니다", "The picture is still loading"))
        } else {
            None
        }
    }

    fn start_crop(&mut self, ui: &mut Ui) {
        if self.crop.is_some() {
            return;
        }
        if let Some(problem) = self.crop_problem() {
            return self.say(ui, problem);
        }
        let Some(Drawn { id, size: (w, h), .. }) = self.drawn else { return };
        if self.slides.is_some() {
            self.end_slides(ui);
        }
        let (w, h) = if self.turn(self.at) & 1 == 1 { (h, w) } else { (w, h) };
        let session = CropSession::new(w, h, CropFormat::usual_for(&self.album.entries[self.at].name));
        let chosen = self.config.ffmpeg_path.clone();
        let finding = Some(Task::start(self.waker, move || ffmpeg::find(chosen.as_deref())));
        self.crop = Some(Cropping {
            id,
            session,
            before: self.camera,
            tool: None,
            finding,
            task: None,
            stop: Arc::default(),
            #[cfg(test)]
            copy_hook: None,
        });
        (self.rest, self.push, self.dragged, self.ending, self.zoom) = (0.0, None, None, None, None);
        // Nothing found out about its neighbours may show it in another way now.
        self.mode_chosen = true;
        ui.s.animating = true;
    }

    /// All of the picture can be seen as long as a part of it is chosen. If another one has taken its place, that is over.
    fn settle_crop(&mut self) {
        let Some(crop) = &self.crop else { return };
        if crop.id != self.current() || self.mode != PageMode::Single || self.pictures.is_broken(crop.id) {
            // Whatever is still being saved says so in the end.
            self.task = self.crop.take().and_then(|crop| crop.task).or(self.task.take());
            return;
        }
        (self.camera.fit, self.camera.fresh) = (true, false);
    }

    /// Everything is as it was before.
    fn end_crop(&mut self, ui: &mut Ui, crop: Cropping) {
        self.camera = Camera { scale: self.camera.scale, ..crop.before };
        if crop.task.is_some() {
            self.task = crop.task;
        }
        ui.s.animating = true;
    }

    /// The selection and its tools. All that somebody does belongs to them.
    fn crop_frame(&mut self, ui: &mut Ui) {
        let Some(mut crop) = self.crop.take() else { return };
        if let Some(found) = crop.finding.as_ref().and_then(Task::poll) {
            (crop.finding, crop.tool) = (None, found.unwrap_or(None));
        }
        if let Some(result) = crop.task.as_ref().and_then(Task::poll) {
            crop.task = None;
            let result = result.unwrap_or(Err(CRASHED.get().into()));
            let is_done = result.is_ok();
            let (Ok(text) | Err(text)) = result;
            // Whoever has closed the dialog knows that.
            if !text.is_empty() {
                self.say(ui, &text);
            }
            if is_done {
                return self.end_crop(ui, crop);
            }
        }
        let (picture, stage, mouse) = (self.placed, ui.stage(), ui.s.input.mouse);
        let is_blocked = ui.is_blocked();
        if !is_blocked {
            ui.s.cursor = Cursor::Arrow;
        }
        if picture.w > 0.0 && picture.h > 0.0 {
            let touch = ui.touch(id("crop"), Rect { y: stage.y + HEAD, h: (stage.h - HEAD).max(0.0), ..stage });
            if touch.pressed && crop.task.is_none() {
                crop.session.press(mouse, picture);
            }
            // The mouse may have gone on until the button was let go.
            if touch.held || touch.clicked {
                crop.session.drag(mouse, picture, ui.s.input.shift);
            }
            if !touch.held {
                crop.session.release();
            }
            if (touch.hovered || crop.session.is_held()) && crop.task.is_none() {
                ui.s.cursor = crop.session.cursor(mouse, picture);
            }
            draw_selection(ui, &crop.session, picture);
        }
        let pose = crop.session.pose();
        let mut choice = self.crop_tools(ui, &mut crop);
        if crop.session.pose() != pose {
            // It has another place in the window now, and is there at once.
            self.camera = Camera::new();
            ui.s.animating = true;
        }
        if ui.key_once(VK_ESCAPE) {
            choice = Some(CropChoice::Cancel);
        } else if ui.key_once(VK_RETURN) || ui.key_ctrl_once(VK_S) {
            choice = choice.or(Some(CropChoice::Save));
        } else if ui.key_ctrl_once(VK_C) {
            choice = choice.or(Some(CropChoice::Copy));
        }
        if !is_blocked {
            let input = &mut ui.s.input;
            (input.wheel, input.right, input.middle, input.back, input.forward) = (0.0, false, false, false, false);
            // The frame itself still has to hear of Tab, which goes from one of the tools to the next.
            input.keys.retain(|key| key.code == VK_TAB.0);
            input.text.clear();
        }
        match choice {
            Some(CropChoice::Cancel) => {
                crop.stop.cancel();
                return self.end_crop(ui, crop);
            }
            Some(choice) if crop.task.is_none() => {
                crop.task = Some(self.cut_out(ui, &crop, choice == CropChoice::Save));
                ui.s.animating = true;
            }
            _ => {}
        }
        self.crop = Some(crop);
    }

    /// The tools below the picture: the shape of the selection and how the picture lies above, and what becomes of it below.
    fn crop_tools(&self, ui: &mut Ui, crop: &mut Cropping) -> Option<CropChoice> {
        /// Width of one shape and of one format.
        const ASPECT: f32 = 62.0;
        const FORMAT: f32 = 58.0;
        const ICON: f32 = 36.0;
        const GAP: f32 = 8.0;
        let stage = ui.stage();
        let formats = CropFormat::possible(crop.tool.is_some());
        let formats_width = FORMAT * formats.len() as f32;
        let (copy, save, cancel) = (tr("복사", "Copy"), tr("저장", "Save"), tr("취소", "Cancel"));
        let widths = |ui: &Ui, copy: &str, save: &str| (ui.button_width(copy, true), ui.button_width(save, true), ui.button_width(cancel, false));
        let whole = |(copy, save, cancel): (f32, f32, f32)| formats_width + copy + save + cancel + 3.0 * GAP;
        let (aspects, turns) = (ASPECT * Aspect::ALL.len() as f32, 2.0 * GAP + 3.0 * ICON);
        // In a narrow window, the symbols have to do, and there is one button for all shapes.
        let is_narrow = (aspects + turns).max(whole(widths(ui, copy, save))) > stage.w - 30.0;
        let (copy, save) = if is_narrow { ("", "") } else { (copy, save) };
        let aspects = if is_narrow { ASPECT * 1.5 } else { aspects };
        let (copy_width, save_width, cancel_width) = widths(ui, copy, save);
        let lower_width = whole((copy_width, save_width, cancel_width));
        let width = (aspects + turns).max(lower_width) + 14.0;
        let bar = ui.c.snapped(Rect::new(stage.cx() - width / 2.0, stage.bottom() - CROP_BAR - 14.0, width, CROP_BAR));
        chrome::tool_card(ui, bar);
        let mut rows = bar.inset(7.0);
        let mut choice = None;
        let mut row;
        if crop.task.is_some() {
            row = rows.center(rows.w, CROP_ROW);
        } else {
            let upper = rows.cut_top(CROP_ROW, CROP_GAP);
            let mut upper = upper.center(aspects + turns, CROP_ROW);
            crop_shapes(ui, &mut crop.session, upper.cut_left(aspects, 2.0 * GAP), is_narrow);
            for (key, glyph, tip, change) in [
                ("crop-turn", icon::ROTATE, tr("오른쪽으로 90° 돌리기", "Rotate right by 90°"), CropSession::turn_right as fn(&mut CropSession)),
                ("crop-mirror", MIRROR, tr("좌우 뒤집기", "Flip horizontally"), CropSession::mirror),
                ("crop-turn-over", TURN_OVER, tr("상하 뒤집기", "Flip vertically"), CropSession::turn_over),
            ] {
                if ui.icon_button(key, upper.cut_left(ICON, 0.0).center(CROP_ROW, CROP_ROW), glyph, tip, true) {
                    change(&mut crop.session);
                    ui.s.animating = true;
                }
            }
            row = rows.center(lower_width, CROP_ROW);
        }
        let end = row.cut_right(cancel_width, GAP);
        if crop.task.is_some() {
            let turning = row.cut_left(34.0, 4.0);
            ui.spinner((turning.cx(), turning.cy()), 8.0);
            ui.c.text(row, tr("처리하는 중…", "Working…"), BODY, Align::Left, ui.t.dim);
        } else {
            let mut at = formats.iter().position(|format| *format == crop.session.format).unwrap_or(0);
            let labels: Vec<&str> = formats.iter().map(|format| format.label()).collect();
            if ui.segments("crop-format", row.cut_left(formats_width, GAP), &labels, &mut at) {
                crop.session.format = formats[at];
            }
            for (key, width, glyph, label, tip, look, own) in [
                ("crop-copy", copy_width, icon::COPY, copy, tr("잘라서 복사 (Ctrl+C)", "Copy the selection (Ctrl+C)"), Look::Normal, CropChoice::Copy),
                ("crop-save", save_width, icon::SAVE, save, tr("새 파일로 저장 (Enter)", "Save as a new file (Enter)"), Look::Primary, CropChoice::Save),
            ] {
                let place = row.cut_left(width, GAP);
                if ui.button(key, place, Some(glyph), label, look) {
                    choice = Some(own);
                }
                let is_over = ui.is_over(place);
                ui.tip(id(key), place, is_over, tip);
            }
        }
        if ui.button("crop-cancel", end, None, cancel, Look::Quiet) {
            choice = Some(CropChoice::Cancel);
        }
        let is_over = ui.is_over(end);
        ui.tip(id("crop-cancel"), end, is_over, tr("자르기 끝내기 (Esc)", "Stop cropping (Esc)"));
        choice
    }

    /// Makes a file of the selection, or copies it. A picture in a folder gets the new one next to it. For all others, somebody has to
    /// say where it goes.
    fn cut_out(&mut self, ui: &mut Ui, crop: &Cropping, saves: bool) -> Task<Result<String, String>> {
        let entry = &self.album.entries[self.at];
        let name = entry.name.rsplit('/').next().unwrap_or(&entry.name).to_string();
        let (store, id, waker, session) = (self.album.store.clone(), entry.id, self.waker, &crop.session);
        // It may have been turned before, and [`Show::crop`] is empty as long as its frame is drawn.
        let pose = session.pose().after(self.turn(self.at));
        let (rect, format, tool, stop, alive) = (session.rect(), session.format, crop.tool.clone(), crop.stop.clone(), StayAlive::new());
        #[cfg(test)]
        let copy_hook = crop.copy_hook.clone();
        let (sender, receiver) = channel();
        if saves {
            if let Some(path) = self.path(self.at) {
                // The listing does not know of the new one.
                self.changed = true;
                let _ = sender.send(Target::Beside(path));
            } else {
                let wanted = crop::cropped_name(&name, format);
                ui.later(move |hwnd| {
                    if let Some(chosen) = shell::pick_new_file(hwnd, tr("잘라 낸 사진 저장", "Save cropped picture"), &wanted) {
                        let _ = sender.send(Target::At(chosen));
                    }
                });
            }
        }
        let work = move |stop: &Control| -> Result<String, String> {
            // Ends without an answer when the dialog is cancelled.
            let target = if saves { Some(receiver.recv().map_err(|_| String::new())?) } else { None };
            let _imaging = ImagingThread::new();
            let data = store.read(id, stop).ok_or(tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
            let pixels = crop::cut_out(&data, &name, pose, rect)?;
            drop(data);
            match target {
                Some(target) => {
                    let path = crop::save_cropped(&pixels, format, &target, tool.as_deref(), stop).map_err(|e| trf!("저장하지 못했습니다: {e}", "Could not save: {e}"))?;
                    Ok(trf!("잘라 저장했습니다: {}", "Cropped and saved: {}", shorten(&path.file_name().unwrap_or_default().to_string_lossy(), 48)))
                }
                None if stop.is_cancelled() => Err(String::new()),
                None => {
                    #[cfg(test)]
                    let copied = match &copy_hook {
                        Some(hook) => hook(&pixels, format, &name, stop),
                        None => crop::copy_cropped(waker.owner(), &pixels, format, &name, stop),
                    };
                    #[cfg(not(test))]
                    let copied = crop::copy_cropped(waker.owner(), &pixels, format, &name, stop);
                    copied.map_err(|e| trf!("복사하지 못했습니다: {e}", "Could not copy: {e}"))?;
                    Ok(tr("잘라 낸 사진을 복사했습니다", "Copied the cropped picture").to_string())
                }
            }
        };
        Task::start(waker, move || {
            let _alive = alive;
            // Nobody has to be told why there is nothing after they have cancelled it.
            work(&stop).map_err(|why| if stop.is_cancelled() { String::new() } else { why })
        })
    }

    // ---- on top of everything ----

    fn overlays(&mut self, ui: &mut Ui) {
        self.draw_ending(ui);
        if let Some(menu) = &mut self.menu {
            match menu.frame(ui) {
                MenuResult::Open => {}
                MenuResult::Closed => self.menu = None,
                MenuResult::Chosen(command) => {
                    self.menu = None;
                    self.command(ui, command);
                }
            }
        }
        // It may be gone already.
        self.deleting = self.deleting.filter(|id| self.position_of(*id).is_some());
        if let Some((id, position)) = self.deleting.and_then(|id| Some((id, self.position_of(id)?))) {
            let name = &self.album.entries[position].name;
            let text = trf!("{name}\n휴지통으로 보낼까요?", "{name}\nMove it to the Recycle Bin?");
            if let Some(yes) = prompts::confirm(ui, "delete-picture", tr("사진 삭제", "Delete picture"), &text, tr("휴지통으로 보내기", "Move to Recycle Bin"), false) {
                self.deleting = None;
                if yes {
                    self.recycle(id);
                }
            }
        }
        self.info.take_back(ui, &mut self.toast);
        self.toast.frame(ui, chrome::ON_PICTURES);
    }

    /// At the end of a book: what comes next, and a way to go there.
    fn draw_ending(&mut self, ui: &mut Ui) {
        let Some(ending) = &self.ending else { return };
        let forward = ending.forward;
        let Some(title) = self.volume_title(forward) else {
            self.ending = None;
            return;
        };
        let (glyph, label, detail) = match (self.is_book(), forward) {
            (true, true) => (icon::BOOK, tr("이어 보기", "Continue"), tr("여기까지입니다. 한 번 더 넘기면 다음 권을 엽니다", "This is the end. Turn once more for the next volume")),
            (true, false) => (icon::BOOK, tr("앞 권 보기", "Previous volume"), tr("첫 쪽입니다. 한 번 더 넘기면 앞 권을 엽니다", "This is the first page. Turn back once more for the previous volume")),
            (false, true) => (icon::PICTURE, tr("이어 보기", "Continue"), tr("마지막 사진입니다. 한 번 더 넘기면 여기로 넘어갑니다", "This is the last picture. Go on once more to come here")),
            (false, false) => (icon::PICTURE, tr("앞으로 가기", "Go back"), tr("첫 사진입니다. 한 번 더 넘기면 여기로 넘어갑니다", "This is the first picture. Go back once more to come here")),
        };
        let bottom = ui.window().bottom() - self.foot();
        match self.ending.as_mut().and_then(|e| e.frame(ui, bottom, 0.97, &Offer { glyph, label, title: &title, detail })) {
            Some(true) => self.open_volume(ui, forward),
            Some(false) => self.ending = None,
            None => {}
        }
    }

    // ---- controls ----

    /// "12–13 / 180"
    fn counter(&self) -> String {
        let count = format_count(self.album.entries.len() as u64);
        let first = format_count(self.at as u64 + 1);
        match self.spread(self.at).as_slice() {
            [_, second] => format!("{first}–{} / {count}", format_count(*second as u64 + 1)),
            _ => format!("{first} / {count}"),
        }
    }

    /// Everything that lies on top of the picture and goes away when nobody needs it.
    fn chrome(&mut self, ui: &mut Ui, view: Rect, flight: f32, below: bool) {
        let (when, seconds, height) = (self.controls(), self.controls_time(), self.foot());
        let shown = self.watch.follow(ui, when, seconds, height, self.menu.is_some());
        // Whoever chooses a part of the picture has other tools there, and does not go anywhere else.
        let is_cropping = self.crop.is_some();
        let foot = if is_cropping { 0.0 } else { shown.foot };
        let (head, foot, at_rest, out) = (shown.head * flight, foot * flight, shown.at_rest, self.watch.out);
        let (time, opened) = (ui.s.time, self.opened_at.unwrap_or(0.0));

        // Paging with the keyboard: say where we are without covering the picture.
        let position = self.counter();
        let since = time - self.changed_at;
        let is_new = since < 1.0 && self.changed_at > opened && self.mode != PageMode::Strip;
        // It fades out in the end, or is simply gone.
        let fade = if ui.style.static_mode { 0.0 } else { 0.2 };
        let said = match if self.is_book() { self.config.comic_counter } else { self.config.counter } {
            _ if is_cropping => 0.0,
            Counter::Always => 1.0,
            Counter::Briefly if is_new && !out.foot && fade == 0.0 => 1.0,
            Counter::Briefly if is_new && !out.foot => ((1.0 - since) as f32 * 5.0).min(1.0),
            _ => 0.0,
        };
        if said * (1.0 - foot) * flight > 0.01 {
            pill(ui, view.bottom() - 40.0, &position, chrome::ON_PICTURES, said * (1.0 - foot) * flight);
        }
        if is_new {
            ui.wake_in((1.0 - fade - since).max(1.0 / 60.0));
        }
        if self.mode == PageMode::Comic || self.mode == PageMode::Single && self.config.click_sides {
            // The shape of the mouse has to do when nothing is to lie on the page.
            let shown = !at_rest && !is_cropping && self.controls() != Controls::Near;
            let shown = ui.glide(id("sides"), shown as u8 as f32, 0.22) * flight;
            self.side_hints(ui, view, shown);
        }

        self.film_shown = foot >= 0.01 && self.has_film();
        // Neither of them is clickable while it fades out.
        let blocked = ui.is_blocked();
        if head >= 0.01 {
            ui.block(blocked || !out.head);
            self.head(ui, view, head, below);
        }
        if foot >= 0.01 {
            ui.block(blocked || !out.foot);
            self.lower_controls(ui, view, foot, &position);
        }
        ui.block(blocked);
    }

    /// Darkens the picture behind the controls towards an edge of the window, or all of it where there is no picture.
    fn shade(&self, ui: &Ui, area: Rect, upwards: bool, shown: f32) {
        let stops = match self.config.background {
            _ if self.controls() == Controls::Always => [(0.0, 1.0), (0.5, 1.0), (1.0, 1.0)],
            Background::White => [(0.0, 0.80), (0.5, 0.62), (1.0, 0.0)],
            _ if upwards => [(0.0, 0.62), (0.5, 0.31), (1.0, 0.0)],
            _ => [(0.0, 0.72), (0.5, 0.36), (1.0, 0.0)],
        };
        let (from, to) = if upwards { (area.y, area.bottom()) } else { (area.bottom(), area.y) };
        let dark = if self.controls() == Controls::Always { Color::hex(0x0E1110) } else { Color::BLACK };
        ui.c.gradient(area, 0.0, (0.0, from), (0.0, to), &stops.map(|(at, deep)| (at, dark.alpha(deep * shown))));
    }

    /// The way back, the name of the picture and the buttons of the window.
    fn head(&mut self, ui: &mut Ui, view: Rect, shown: f32, below: bool) {
        let (c, t, window) = (ui.c, ui.t, ui.window());
        let depth = match self.config.background {
            _ if self.controls() == Controls::Always => HEAD,
            Background::White => 96.0,
            _ => 76.0,
        };
        self.shade(ui, Rect { h: depth, ..view }, true, shown);
        ui.drag_area(Rect { h: HEAD, ..window });
        c.layer(Rect { h: HEAD, ..window }, 0.0, shown, || {
            // Exactly where the listing has its arrow.
            let back = Rect::new(10.0, 6.0, 34.0, 34.0);
            ui.no_drag(back);
            let (glyph, tip) = if below { (icon::BACK, self.shortcuts.tip(ViewerAction::Close, tr("목록으로", "Back to list"))) } else { self.elsewhere() };
            if ui.icon_button("leave", back, glyph, &tip, true) {
                self.leave = Some(if below || self.is_dropped() { Leave::Back } else { Leave::Overview });
            }
            let taken = if ui.s.fullscreen {
                let exit = Rect::new(window.right() - 92.0, 0.0, 46.0, HEAD);
                let tip = self.shortcuts.tip(if self.came_full { ViewerAction::FullScreen } else { ViewerAction::Close }, tr("전체 화면 끝내기", "Exit full screen"));
                if ui.icon_button("exit-fullscreen", exit, icon::TO_WINDOW, &tip, true) {
                    self.toggle_fullscreen(ui);
                }
                ui.no_drag(exit);
                ui.caption_buttons(HEAD, false, false) + 46.0
            } else {
                ui.caption_buttons(HEAD, true, true)
            };
            let (is_pressed, taken) = chrome::pin_button(ui, taken, &self.shortcuts.hint(ViewerAction::Pin));
            if is_pressed {
                self.command(ui, command::PIN);
            }
            let entry = &self.album.entries[self.at];
            // A book has a title; its pages are only numbers.
            let is_pdf = self.album.store.pdf().is_some();
            let is_book = self.mode != PageMode::Single || is_pdf;
            let mut details = Vec::new();
            // Those of a PDF file have neither names nor pixels.
            if is_book && !is_pdf {
                details.push(entry.name.clone());
            }
            if let Some((w, h)) = self.sizes.get(&entry.id).filter(|_| !is_pdf && !self.pictures.is_broken(entry.id)) {
                details.push(format!("{w} × {h}"));
            }
            if entry.size > 0 {
                details.push(format_size(entry.size));
            }
            if let (Origin::Archive(path), false) = (&self.album.origin, is_book) {
                details.push(path.file_name().unwrap_or_default().to_string_lossy().into_owned());
            }
            let title = if is_book { self.album.origin.title() } else { entry.name.clone() };
            // They may lie above a column at the side.
            let room = view.w - (taken - ui.s.aside).max(0.0) - 72.0;
            let width = c.text(Rect::new(54.0, 0.0, room, HEAD), &title, STRONG, Align::Left, t.text);
            c.text(Rect::new(66.0 + width, 0.0, room - width - 12.0, HEAD), &details.join("  ·  "), SMALL, Align::Left, t.dim);
        });
    }

    /// Tools, and below them all pictures as small ones or as a line.
    fn lower_controls(&mut self, ui: &mut Ui, view: Rect, shown: f32, position: &str) {
        let (c, height, thumb) = (ui.c, self.foot(), self.thumb());
        let area = Rect::new(view.x, view.bottom() - height, view.w, height);
        let area = area.moved(0.0, (1.0 - shown) * 18.0);
        let shade = if self.controls() == Controls::Always { Rect { y: area.y + 18.0, h: height - 18.0, ..area } } else { area };
        self.shade(ui, shade, false, shown);
        c.layer(Rect { h: area.h + 20.0, ..area }, 0.0, shown, || {
            let mut rows = area;
            if self.has_film() {
                self.film(ui, Rect::new(area.x, area.bottom() - thumb - 14.0, area.w, thumb));
            }
            rows.cut_bottom(if self.has_film() { thumb + 24.0 } else { 22.0 }, 0.0);
            self.tools(ui, rows.cut_bottom(44.0, 0.0), position);
            if !self.has_film() && self.album.entries.len() > 1 {
                // Its number may lie on top of the tools.
                self.seek_bar(ui, Rect::new(area.x + 12.0, area.bottom() - 17.0, area.w - 24.0, 14.0));
            }
        });
    }

    /// Arrows at the sides show that a click turns the page.
    fn side_hints(&mut self, ui: &mut Ui, view: Rect, shown: f32) {
        let mouse = ui.s.input.mouse;
        for right in [false, true] {
            let over = self.side(view, right).contains(mouse) && !ui.is_blocked() && self.can_step(right != self.is_reversed());
            let lit = ui.glide(id(("side", right)), over as u8 as f32, 0.16) * shown;
            if over {
                ui.s.cursor = if ui.s.cursor == Cursor::Hidden { Cursor::Hidden } else { Cursor::Hand };
            }
            if lit > 0.01 {
                let at = (if right { view.right() - 34.0 } else { view.x + 34.0 }, view.cy());
                ui.c.circle(at, 21.0, BAR.alpha(0.72 * lit));
                ui.c.ring(at, 21.0, Color::WHITE.alpha(0.14 * lit), 1.0);
                let area = Rect::new(at.0 - 21.0, at.1 - 21.0, 42.0, 42.0);
                ui.c.icon(area, if right { icon::CHEVRON } else { icon::CHEVRON_LEFT }, 15.0, ui.t.text.fade(lit));
            }
        }
    }

    /// Whether there is anything in this direction.
    fn can_step(&self, forward: bool) -> bool {
        let more = if forward { self.at + self.spread(self.at).len() < self.album.entries.len() } else { self.at > 0 };
        more || self.leads_on(forward)
    }

    fn tools(&mut self, ui: &mut Ui, area: Rect, position: &str) {
        let (c, t) = (ui.c, ui.t);
        const S: f32 = 36.0;
        let counter = c.text_width(position, SMALL_STRONG.tabular()).max(44.0) + 16.0;
        let percent = 54.0;
        let gap = 13.0;
        let extra = if self.mode == PageMode::Strip { 0.0 } else { 1.0 };
        let width = 8.0 + S * 2.0 + counter + gap + S * 2.0 + percent + gap + S * 3.0 + gap + S * (2.0 + extra);
        let bar = area.center(width, area.h);
        chrome::tool_card(ui, bar);
        let mut row = bar.inset(4.0);

        let reversed = self.is_reversed();
        let step = |s: &mut Show, ui: &mut Ui, forward: bool| if s.mode == PageMode::Strip { s.jump(ui, forward) } else { s.step(ui, forward) };
        let tips = [(ViewerAction::Previous, tr("이전", "Previous")), (ViewerAction::Next, tr("다음", "Next"))];
        let [previous, next] = tips.map(|(action, text)| with_key(text, &self.shortcuts.hint_in(action, reversed)));
        let (left, right) = if reversed { (next, previous) } else { (previous, next) };
        if ui.icon_button("previous", row.cut_left(S, 0.0), icon::CHEVRON_LEFT, &left, self.can_step(reversed)) {
            step(self, ui, reversed);
        }
        c.text(row.cut_left(counter, 0.0), position, SMALL_STRONG.tabular(), Align::Center, t.text);
        if ui.icon_button("next", row.cut_left(S, 0.0), icon::CHEVRON, &right, self.can_step(!reversed)) {
            step(self, ui, !reversed);
        }
        chrome::tool_gap(ui, row.cut_left(gap, 0.0));

        let strip = self.mode == PageMode::Strip;
        let view = ui.stage();
        let zoom_out = ui.icon_button("zoom-out", row.cut_left(S, 0.0), icon::ZOOM_OUT, &self.shortcuts.tip(ViewerAction::ZoomOut, tr("축소", "Zoom out")), true);
        let label = if strip {
            format!("{}%", (self.strip_width.min(view.w) / view.w * 100.0).round())
        } else {
            format!("{}%", (self.camera.target * 100.0).round())
        };
        let reset = row.cut_left(percent, 0.0);
        let touch = ui.touch(id("percent"), reset);
        let (action, tip) = if self.camera.fit { (ViewerAction::ActualSize, tr("실제 크기로", "Actual size")) } else { (ViewerAction::Fit, tr("창에 맞추기", "Fit window")) };
        ui.tip(id("percent"), reset, touch.hovered && !strip, &self.shortcuts.tip(action, tip));
        c.fill(reset.inset_xy(2.0, 5.0), ui.style.item, if touch.hovered && !strip { t.hover } else { Color::CLEAR });
        c.text(reset, &label, SMALL.tabular(), Align::Center, t.text);
        let zoom_in = ui.icon_button("zoom-in", row.cut_left(S, 0.0), icon::ZOOM_IN, &self.shortcuts.tip(ViewerAction::ZoomIn, tr("확대", "Zoom in")), true);
        if strip && (zoom_in || zoom_out) {
            self.widen(ui, if zoom_in { 1.15 } else { 1.0 / 1.15 }, view);
        } else if zoom_in || zoom_out || touch.clicked && !strip {
            self.zoom = Some(match () {
                _ if zoom_in => Zoom::In,
                _ if zoom_out => Zoom::Out,
                _ if self.camera.fit => Zoom::Actual,
                _ => Zoom::Fit,
            });
            ui.s.animating = true;
        }
        chrome::tool_gap(ui, row.cut_left(gap, 0.0));

        let comic = self.shortcuts.tip(ViewerAction::BookMode, tr("만화책", "Comic"));
        let modes = [
            (PageMode::Single, icon::ONE_PAGE, tr("한 장씩", "Single")),
            (PageMode::Comic, icon::BOOK, comic.as_str()),
            (PageMode::Strip, icon::SCROLL, tr("이어 보기 (웹툰)", "Scrolling (webtoon)")),
        ];
        for (mode, glyph, tip) in modes {
            if ui.toggle_button(("mode", mode as u8), row.cut_left(S, 0.0), glyph, tip, true, self.mode == mode) {
                self.set_mode(ui, mode);
            }
        }
        chrome::tool_gap(ui, row.cut_left(gap, 0.0));

        match self.mode {
            PageMode::Single => {
                if ui.icon_button("turn", row.cut_left(S, 0.0), icon::ROTATE, &self.shortcuts.tip(ViewerAction::RotateRight, tr("돌리기", "Rotate")), true) {
                    self.turn_picture(ui, 1);
                }
            }
            PageMode::Comic => {
                let tip = self.shortcuts.tip(ViewerAction::ReadingDirection, tr("오른쪽부터 읽기 (일본 만화)", "Read from the right (Japanese comics)"));
                if ui.toggle_button("direction", row.cut_left(S, 0.0), icon::BACK, &tip, true, self.right_to_left) {
                    self.command(ui, command::RIGHT_TO_LEFT);
                }
            }
            PageMode::Strip => {}
        }
        let (glyph, tip) = if ui.s.fullscreen { (icon::TO_WINDOW, tr("전체 화면 끝내기", "Exit full screen")) } else { (icon::FULLSCREEN, tr("전체 화면", "Full screen")) };
        if ui.icon_button("fullscreen", row.cut_left(S, 0.0), glyph, &self.shortcuts.tip(ViewerAction::FullScreen, tip), true) {
            self.toggle_fullscreen(ui);
        }
        let more = row.cut_left(S, 0.0);
        if ui.icon_button("more", more, icon::MORE, tr("더 보기", "More"), true) {
            self.open_menu(more, ui.s.topmost);
        }
    }

    /// Thumbnails along the bottom, with the current picture in the middle.
    fn film(&mut self, ui: &mut Ui, area: Rect) {
        let (c, t) = (ui.c, ui.t);
        let count = self.album.entries.len();
        let reversed = self.is_reversed();
        // Like the pages, the thumbnails may run from right to left.
        let slot = |position: usize| if reversed { count - 1 - position } else { position };
        let side = self.thumb();
        let step = side + THUMB_GAP;
        let whole = count as f32 * step - THUMB_GAP;
        let detail = self.thumb_detail(c);
        let shown = self.spread(self.at);
        let middle = shown.iter().map(|p| slot(*p) as f32).sum::<f32>() / shown.len() as f32;
        let center = ui.glide(id(("film", reversed)), middle, 0.28);
        // Few pictures stay centered as a group instead of moving around.
        let fits = whole <= area.w - 24.0;
        let left = if fits {
            area.cx() - whole / 2.0
        } else {
            (area.cx() - side / 2.0 - center * step).clamp(area.right() - 12.0 - whole, area.x + 12.0)
        };
        let first = (((area.x - left) / step).floor().max(0.0)) as usize;
        let last = (((area.right() - left) / step).ceil().max(0.0) as usize).min(count);
        for at in first..last {
            let position = slot(at);
            let current = shown.contains(&position);
            let near = ui.glide(id(("film", position)), current as u8 as f32, 0.2);
            let cell = Rect::new(left + at as f32 * step, area.y, side, side).inset(-ui.style.grow(3.0 * near));
            let touch = ui.touch(id(("film", position)), cell);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            let lit = if touch.hovered { 1.0 } else { 0.62 + 0.38 * near };
            c.fill(cell, ui.style.item, Color::WHITE.alpha(0.07));
            let entry = self.id(position);
            if let Ok(Some(picture)) = self.thumbs.get((entry, detail)) {
                let size = (picture.width as f32, picture.height as f32);
                if let Some(image) = picture.image() {
                    c.image_cover(image, cell, ui.style.item, 1.0, lit);
                }
                if !self.sizes.contains_key(&entry) {
                    self.learn_size(entry, size);
                }
            }
            if near > 0.01 {
                c.border(cell.inset(-1.5), ui.style.item + 1.5, t.accent.fade(near), 2.0);
            }
            if touch.clicked {
                self.go(ui, position);
            }
        }
        if !fits {
            self.seek_bar(ui, Rect::new(area.x + 12.0, area.bottom() + 2.0, area.w - 24.0, 12.0));
        }
    }

    /// A line along the lower edge, to get to any page of a long book at once.
    fn seek_bar(&mut self, ui: &mut Ui, area: Rect) {
        let last = (self.album.entries.len() - 1) as f32;
        let page = |at: f32| (at * last).round() as usize;
        let to = chrome::seek_bar(ui, area, area.y, self.at as f32 / last, self.is_reversed(), |at| format_count(page(at) as u64 + 1));
        if let Some(to) = to {
            self.go(ui, page(to));
        }
    }
}

/// All shapes that a selection can have. If there is no room for them, a button goes from one to the next.
pub fn crop_shapes(ui: &mut Ui, session: &mut CropSession, area: Rect, is_narrow: bool) {
    let labels = Aspect::ALL.map(Aspect::label);
    let mut at = Aspect::ALL.iter().position(|aspect| *aspect == session.aspect()).unwrap_or(0);
    let has_changed = if is_narrow {
        let is_next = ui.button("crop-next-aspect", area, None, &labels[at], Look::Normal);
        let is_over = ui.is_over(area);
        ui.tip(id("crop-next-aspect"), area, is_over, tr("비율 바꾸기", "Change the shape"));
        at = (at + is_next as usize) % labels.len();
        is_next
    } else {
        ui.segments("crop-aspect", area, &labels.each_ref().map(String::as_str), &mut at)
    };
    if has_changed {
        session.set_aspect(Aspect::ALL[at]);
        ui.s.animating = true;
    }
}

/// Darkens everything around the selection, and shows where it can be held and how large it is.
pub fn draw_selection(ui: &Ui, session: &CropSession, picture: Rect) {
    const HANDLE: f32 = 10.0;
    let (c, hair) = (ui.c, 1.0 / ui.c.scale);
    let (picture, area) = (c.snapped(picture), c.snapped(session.place(picture)));
    c.push_clip(ui.stage());
    let dark = Color::BLACK.alpha(0.58);
    for part in [
        Rect { h: area.y - picture.y, ..picture },
        Rect { y: area.bottom(), h: picture.bottom() - area.bottom(), ..picture },
        Rect { x: picture.x, w: area.x - picture.x, ..area },
        Rect { x: area.right(), w: picture.right() - area.right(), ..area },
    ] {
        c.fill(part, 0.0, dark);
    }
    // Lines at the thirds, as long as they do not get in the way.
    if area.w.min(area.h) >= 48.0 {
        let faint = Color::WHITE.alpha(0.26);
        for third in [1.0 / 3.0, 2.0 / 3.0] {
            c.fill(Rect { x: c.snap(area.x + area.w * third), w: hair, ..area }, 0.0, faint);
            c.fill(Rect { y: c.snap(area.y + area.h * third), h: hair, ..area }, 0.0, faint);
        }
    }
    c.border(area, 0.0, Color::WHITE.alpha(0.95), hair);
    for (grip, (x, y)) in session.handles(picture) {
        let has_room = match grip {
            Grip::Edge(0, _) => area.w >= HANDLE * 4.0,
            Grip::Edge(_, 0) => area.h >= HANDLE * 4.0,
            _ => true,
        };
        if has_room {
            let handle = Rect::new(x - HANDLE / 2.0, y - HANDLE / 2.0, HANDLE, HANDLE);
            c.fill(handle.inset(-1.0), 3.0, Color::BLACK.alpha(0.45));
            c.fill(handle, 2.0, Color::WHITE);
        }
    }
    let (w, h) = session.pixels();
    let (text, font) = (format!("{w} × {h}"), SMALL_STRONG.tabular());
    let size = (c.text_width(&text, font) + 18.0, 24.0);
    // Above the selection, or inside of it where the title begins.
    let above = area.y - size.1 - 10.0;
    let y = if above >= ui.stage().y + HEAD { above } else { area.y + 10.0 };
    let x = area.x.min(ui.stage().right() - size.0 - 6.0).max(ui.stage().x + 6.0);
    let badge = Rect::new(if y > area.y { x + 10.0 } else { x }, y, size.0, size.1);
    c.fill(badge, ui.style.tool, BAR.alpha(0.9));
    c.text(badge, &text, font, Align::Center, ui.t.text);
    c.pop_clip();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zooming_keeps_the_point_under_the_mouse() {
        let view = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let sheet = (4000.0, 3000.0);
        let mut camera = Camera::new();
        camera.scale = 0.5;
        let before = camera.place(view, sheet, 1.0);
        assert_eq!((before.w, before.h), (2000.0, 1500.0));
        let mouse = (300.0, 200.0);
        let point = |r: Rect| ((mouse.0 - r.x) / r.w, (mouse.1 - r.y) / r.h);
        let mark = point(before);
        camera.hold(mouse, before, 1.0);
        camera.scale = 1.0;
        let after = camera.place(view, sheet, 1.0);
        assert!((point(after).0 - mark.0).abs() < 1e-3 && (point(after).1 - mark.1).abs() < 1e-3);
        // Dragging far away stops at the edges.
        camera.screen = (5000.0, -9000.0);
        let edge = camera.place(view, sheet, 1.0);
        assert_eq!((edge.x, edge.bottom()), (0.0, 800.0));
        // Smaller than the window: centered.
        camera.scale = 0.1;
        let small = camera.place(view, sheet, 1.0);
        assert_eq!((small.cx(), small.cy()), (500.0, 400.0));
    }

    #[test]
    fn grows_out_of_the_thumbnail() {
        let view = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let placed = Rect::new(0.0, 100.0, 1000.0, 600.0);
        let cell = Rect::new(200.0, 300.0, 90.0, 90.0);
        let at = |shown, page| Flight { shown, cell: Some((cell, 8.0)) }.path(placed, page, view);
        // First the picture covers its square, in the end it is where the camera wants it.
        let (picture, cut) = at(0.0, placed);
        assert_eq!((picture.h, picture.cx(), picture.cy()), (90.0, cell.cx(), cell.cy()));
        assert!((picture.w - 150.0).abs() < 0.01);
        assert_eq!(cut, Some((cell, 8.0)));
        assert_eq!(at(1.0, placed), (placed, None));
        assert_eq!(Flight { shown: 0.3, cell: None }.path(placed, placed, view), (placed, None));
        // Of two pages, the one from the thumbnail is in the square.
        let right = Rect { x: 500.0, w: 500.0, ..placed };
        let (both, _) = at(0.0, right);
        assert!((both.x + both.w * 0.75 - cell.cx()).abs() < 0.01 && (both.w / 2.0 - 90.0).abs() < 0.01);
    }

    fn album(name: &str) -> Album {
        let store = Arc::new(Store::files(vec![PathBuf::new(); 9]));
        let entries = (0..9).map(|i| Entry { id: i, name: i.to_string(), size: 0 }).collect();
        let origin = Origin::Folder(PathBuf::from(r"Q:\nowhere").join(name));
        Album { store, entries, origin, whole: true, is_book: false, right_to_left: false }
    }

    /// Nothing is offered that would need a file or a folder. What makes a file of its own works as always.
    #[test]
    fn a_dropped_picture_leads_nowhere() {
        let mut show = Show::new(Album::of_dropped("a.png".into(), Arc::new(vec![1, 2, 3])), Begin::At(0), None, &Config::default(), Waker::none());
        show.open_menu(Rect::default(), false);
        let menu = show.menu.take().unwrap();
        assert!([command::SAVE, command::COPY, command::KEEP, command::DESKTOP, command::CONVERT].into_iter().all(|command| menu.has(command)));
        assert!(!menu.has(command::REVEAL) && !menu.has(command::DELETE));
        assert!(show.path(0).is_none() && show.paper().is_none() && show.bookmark().is_none());
        assert_eq!(show.outlines(0).place, PathBuf::new());
        let read = |picture| show.album.store.read(picture, &Control::default());
        assert_eq!((read(0).unwrap().as_slice(), read(1)), (&[1, 2, 3][..], None));

        // There is no overview, and the button leads back to where the picture was dropped.
        assert_eq!(show.elsewhere().0, icon::CANCEL);
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        for (code, leave) in [(VK_G, None), (VK_ESCAPE, Some(Leave::Back))] {
            state.input.keys = vec![crate::ui::Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }];
            show.leave = None;
            show.common_keys(&mut Ui::begin(&c, DARK, &mut state));
            assert!(show.leave == leave, "{}", code.0);
        }
        assert!(!crate::comic::is_comic(&Origin::Dropped("3권.cbz".into()), true));
    }

    /// What belongs to comics lies behind one item, and nowhere else.
    #[test]
    fn comics_have_a_menu_of_their_own() {
        let menu = |mode: PageMode, pairs: bool| {
            let mut show = comic();
            (show.mode, show.pairs) = (mode, pairs);
            show.open_menu(Rect::default(), false);
            show.menu.take().unwrap()
        };
        let all = [command::RIGHT_TO_LEFT, command::SHIFT, command::COVER, command::TRIM, command::ONE_PAGE, command::FLIP];
        let paired = menu(PageMode::Comic, true);
        assert_eq!(paired.rows_of(command::COMIC), all);
        assert!(!paired.rows().iter().any(|id| all.contains(id)));
        assert_eq!(menu(PageMode::Comic, false).rows_of(command::COMIC), [command::RIGHT_TO_LEFT, command::TRIM, command::ONE_PAGE, command::FLIP]);
        let single = menu(PageMode::Single, false);
        assert!(!single.has(command::COMIC) && !all.iter().any(|id| single.has(*id)) && single.has(command::CLEAR));
    }

    /// Nine pages, of which the sixth is a double page.
    fn comic() -> Show {
        let mut show = Show::new(album("comic"), Begin::First, None, &Config::default(), Waker::none());
        show.mode = PageMode::Comic;
        show.pairs = true;
        for i in 0..9 {
            show.sizes.insert(i, if i == 5 { (300.0, 200.0) } else { (200.0, 300.0) });
        }
        show
    }

    /// Where paging leads to, starting at a page.
    fn walk(show: &mut Show, from: usize, forward: bool) -> Vec<usize> {
        let c = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let mut state = Default::default();
        let mut ui = Ui::begin(&c, DARK, &mut state);
        show.at = from;
        let mut seen = vec![from];
        for _ in 0..20 {
            show.step(&mut ui, forward);
            if show.at == *seen.last().unwrap() {
                break;
            }
            seen.push(show.at);
        }
        seen
    }

    #[test]
    fn pairs_are_the_same_in_both_directions() {
        let mut show = comic();
        assert_eq!(walk(&mut show, 0, true), [0, 1, 3, 5, 6, 8]);
        assert_eq!(walk(&mut show, 8, false), [8, 6, 5, 3, 1, 0]);
        assert_eq!(show.start_of(7), 6);
        // No cover, and one more page that stands alone.
        show.alone = BTreeSet::from([2]);
        assert_eq!(walk(&mut show, 0, true), [0, 2, 3, 5, 6, 8]);
        // A page that turns out to be wide while reading backwards must not make another one disappear.
        show.alone = BTreeSet::from([0]);
        show.sizes.insert(7, (300.0, 200.0));
        assert_eq!(walk(&mut show, 7, false), [7, 6, 5, 3, 1, 0]);
        show.pairs = false;
        assert_eq!(walk(&mut show, 0, true).len(), 9);
        crate::gfx::shutdown();
    }

    /// Draws the pages like the window does, some time after the last time.
    fn look(show: &mut Show, state: &mut crate::ui::State, seconds: f64) -> Vec<usize> {
        let c = Canvas::offscreen(1200.0, 800.0, 1.0).unwrap();
        state.time += seconds;
        c.begin(Color::BLACK);
        let mut ui = Ui::begin(&c, DARK, state);
        show.page_frame(&mut ui, Rect::new(0.0, 0.0, 1200.0, 800.0), Flight { shown: 1.0, cell: None });
        ui.end();
        c.end(false).unwrap();
        show.held.clone()
    }

    /// The pages are known already, so nothing has to be measured.
    fn still_comic() -> (Show, crate::ui::State) {
        let mut show = comic();
        (show.measured, show.mode_chosen, show.config.flip) = (true, true, false);
        (show, crate::ui::State::default())
    }

    #[test]
    fn nearly_square_pages_are_not_wide() {
        let mut show = comic();
        show.sizes.insert(2, (300.0, 290.0));
        show.sizes.insert(5, (300.0, 280.0));
        assert_eq!(walk(&mut show, 0, true), [0, 1, 3, 5, 7]);
        // What looks like two pages is bound in the middle, and nothing else.
        assert_eq!((show.sheet(&[5]).unwrap().spine, show.bookmark().unwrap().alone), (None, vec![0]));
        // An older version has kept both of them apart.
        let (mut show, mut state) = still_comic();
        show.sizes.insert(2, (300.0, 290.0));
        (show.alone, show.doubtful) = (BTreeSet::from([0, 2, 5, 7]), BTreeSet::from([2, 5, 7]));
        assert_eq!(look(&mut show, &mut state, 0.0), [0]);
        assert_eq!((&show.alone, show.doubtful.len()), (&BTreeSet::from([0, 5, 7]), 0));
        crate::gfx::shutdown();
    }

    /// Whoever is reading must not see the page jump, however late a wide one is found.
    #[test]
    fn wide_pages_that_are_found_late_move_nothing_that_can_be_seen() {
        let (mut show, mut state) = still_comic();
        show.alone.clear();
        show.sizes.insert(5, (200.0, 300.0));
        show.at = 6;
        assert_eq!(look(&mut show, &mut state, 0.0), [6, 7]);
        for seconds in [1.0, 5.0] {
            show.learn_size(2, (300.0, 200.0));
            assert_eq!(look(&mut show, &mut state, seconds), [6, 7]);
            assert_eq!((show.at, show.start_of(show.at)), (6, 6));
            // No page is left out on the way back, and further in front everything is as it should be.
            assert_eq!(walk(&mut show, 6, false), [6, 5, 3, 2, 0]);
            show.learn_size(2, (200.0, 300.0));
            show.at = 6;
            assert_eq!(look(&mut show, &mut state, 0.0), [6, 7]);
            assert_eq!(show.prop, None);
        }
        // Somewhere else nothing of it is left.
        show.learn_size(2, (300.0, 200.0));
        look(&mut show, &mut state, 0.1);
        assert_eq!(show.prop, Some(5));
        show.at = 4;
        assert_eq!((look(&mut show, &mut state, 0.1), show.prop), (vec![3, 4], None));
        assert_eq!(walk(&mut show, 3, true), [3, 5, 7]);
        crate::gfx::shutdown();
    }

    #[test]
    fn the_first_look_waits_for_the_pages_in_front() {
        let (mut show, mut state) = still_comic();
        (show.measured, show.measure) = (false, Some(Measure::start(show.album.store.clone(), Vec::new(), 0, Waker::none())));
        (show.at, show.pairs) = (4, true);
        // Nothing is going to come, but the page in front may still be a wide one.
        show.sizes.remove(&2);
        assert!(!show.knows_pairs());
        show.silent.insert(2);
        assert!(show.knows_pairs());
        show.silent.clear();
        let begin = |show: &mut Show, state: &mut crate::ui::State| {
            show.measured = false;
            show.measure = Some(Measure::endless());
            look(show, state, 0.0)
        };
        assert!(begin(&mut show, &mut state).is_empty());
        show.learn_size(2, (300.0, 200.0));
        assert_eq!(look(&mut show, &mut state, 0.01), [3, 4]);
        // Somebody waits, but not forever.
        show.sizes.remove(&2);
        show.held.clear();
        show.changed_at = state.time;
        assert!(look(&mut show, &mut state, 0.5).is_empty());
        assert!(!look(&mut show, &mut state, 0.6).is_empty());
        crate::gfx::shutdown();
    }

    #[test]
    fn a_shift_shows_the_pages_that_belong_together() {
        let keys = |show: &mut Show, code: VIRTUAL_KEY| {
            let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
            let mut state = crate::ui::State::default();
            state.input.keys.push(crate::ui::Key { code: code.0, ctrl: false, shift: true, alt: false, again: false });
            show.book_keys(&mut Ui::begin(&c, DARK, &mut state));
            show.spread(show.at)
        };
        // Pages 1 and 2 belong to others.
        let mut show = comic();
        show.at = 1;
        assert_eq!(keys(&mut show, VK_RIGHT), [2, 3]);
        assert_eq!((show.alone.len(), show.cover), (0, Some(false)));
        assert_eq!(keys(&mut show, VK_LEFT), [1, 2]);
        assert_eq!((&show.alone, show.cover), (&BTreeSet::from([0]), Some(true)));
        assert_eq!(keys(&mut show, VK_LEFT), [0, 1]);
        assert_eq!(keys(&mut show, VK_LEFT), [0]);
        // From right to left, the page on the left comes next.
        show.right_to_left = true;
        show.at = 1;
        assert_eq!(keys(&mut show, VK_LEFT), [2, 3]);
        assert_eq!(keys(&mut show, VK_RIGHT), [1, 2]);
        // A wide page stays where it is, and so does everything else.
        let before = show.alone.clone();
        show.at = 5;
        assert_eq!((keys(&mut show, VK_LEFT), &show.alone), (vec![5], &before));
        assert_eq!((keys(&mut show, VK_RIGHT), &show.alone), (vec![5], &before));
        crate::gfx::shutdown();
    }

    /// What was chosen in the settings counts from the next frame on, and the keys from before mean nothing any more.
    #[test]
    fn chosen_shortcuts_count_at_once() {
        let (c, view) = (Canvas::offscreen(800.0, 600.0, 1.0).unwrap(), Rect::new(0.0, 0.0, 800.0, 600.0));
        let mut state = crate::ui::State::default();
        let mut press = |show: &mut Show, code: VIRTUAL_KEY| {
            state.input.keys = vec![crate::ui::Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }];
            let mut ui = Ui::begin(&c, DARK, &mut state);
            show.book_keys(&mut ui);
            show.page_input(&mut ui, view);
            show.common_keys(&mut ui);
            (show.at, show.turns.get(&show.id(show.at)).copied(), show.leave.take().is_some())
        };
        let mut show = comic();
        show.mode = PageMode::Single;
        show.pairs = false;
        assert_eq!((press(&mut show, VK_RIGHT).0, press(&mut show, VK_LEFT).0, press(&mut show, VK_D).0), (1, 0, 0));
        let chosen = Config { shortcuts: "viewer.next=D;viewer.rotate-left=Q;viewer.close=X;viewer.info=I;player.play=A".into(), ..show.config.clone() };
        with_ui(|ui| show.adopt(ui, &chosen));
        assert_eq!((show.info.key.as_str(), show.elsewhere().1.contains("(G)")), ("I", true));
        assert_eq!((press(&mut show, VK_D).0, press(&mut show, VK_RIGHT).0, press(&mut show, VK_A).0), (1, 1, 1));
        // A quarter to the left is three to the right.
        assert_eq!((press(&mut show, VK_Q).1, press(&mut show, VK_R).1), (Some(3), Some(0)));
        assert_eq!((press(&mut show, VK_ESCAPE).2, press(&mut show, VK_X).2), (false, true));
        drop(c);
        crate::gfx::shutdown();
    }

    #[test]
    fn the_cover_can_be_put_next_to_the_first_page() {
        let mut show = comic();
        show.at = 6;
        with_ui(|ui| show.command(ui, command::COVER));
        // Nothing further back has changed, because of the wide page.
        assert_eq!((show.at, show.cover, show.spread(0)), (6, Some(false), vec![0, 1]));
        let book = show.bookmark().unwrap();
        assert_eq!((&book.alone[..], book.cover), (&[5][..], Some(false)));
        show.at = 2;
        with_ui(|ui| show.command(ui, command::COVER));
        assert_eq!((show.spread(show.at), show.cover), (vec![1, 2], Some(true)));

        // The next volume is opened in the same way, whether this one is still open or not.
        let books = [Book { cover: Some(false), ..book.clone() }];
        let open = |name: &str, manner: Option<&Manner>, books: &[Book]| Plan::new(&album(name), Begin::First, true, manner, books, &Config::default());
        assert!(open("comic 2", None, &books).alone.is_empty() && open("comic 2", None, &books).cover == Some(false));
        assert_eq!(open("another", None, &books).alone.len(), 1);
        with_ui(|ui| show.command(ui, command::COVER));
        let manner = with_ui(|ui| {
            show.config.remember_page = false;
            show.into_manner(ui)
        });
        assert!(open("comic 2", Some(&manner), &[]).alone.is_empty());
        // Someone may have said otherwise about the next one.
        let other = Book { own: comic::keys(&album("comic 2").origin).own, alone: vec![0], cover: Some(true), ..book.clone() };
        assert_eq!(open("comic 2", Some(&manner), std::slice::from_ref(&other)).alone.len(), 1);
        // A first page that was only wide says nothing about the next volume.
        let wide = Book { alone: vec![0, 5], cover: None, ..book };
        assert_eq!(open("comic 2", None, &[wide]).cover, None);
    }

    #[test]
    fn a_cover_leaves_no_two_single_pages_behind() {
        for (before, after) in [(vec![4], vec![0]), (vec![0, 5], vec![]), (vec![0, 1], vec![])] {
            let mut show = comic();
            show.sizes.extend((0..9).map(|i| (i, (200.0, 300.0))));
            show.alone = before.iter().copied().collect();
            with_ui(|ui| show.command(ui, command::COVER));
            assert_eq!(show.alone, BTreeSet::from_iter(after), "{before:?}");
        }
    }
    /// Wide pages are found again by themselves, but not what somebody has done.
    #[test]
    fn moved_pages_are_kept_however_many_wide_ones_there_are() {
        for wide in [198, 199, 200, 201, 224] {
            let mut long = album("comic");
            long.store = Arc::new(Store::files(vec![PathBuf::new(); 230]));
            long.entries = (0..230).map(|i| Entry { id: i, name: i.to_string(), size: 0 }).collect();
            let mut show = Show::new(long, Begin::First, None, &Config::default(), Waker::none());
            (show.mode, show.pairs, show.right_to_left, show.at) = (PageMode::Comic, true, true, 3);
            for i in 0..230 {
                show.sizes.insert(i, if (1..=wide).contains(&i) { (300.0, 200.0) } else { (200.0, 300.0) });
            }
            show.alone = BTreeSet::from([0, 226]);
            let book = show.bookmark().unwrap();
            assert!(book.alone.len() <= MOST_ALONE && book.alone.is_sorted() && book.right_to_left, "{wide}");
            assert!(book.alone.starts_with(&[0, 1, 2]) && book.alone.ends_with(&[226]), "{wide}");
            assert_eq!(Book::clone(&book).alone.len(), (wide as usize + 2).min(MOST_ALONE));
        }
    }

    /// A small picture along the bottom may be the first one to say how wide its page is.
    #[test]
    fn pages_are_paired_anew_when_a_size_is_found() {
        let (mut show, mut state) = still_comic();
        show.alone.clear();
        show.sizes.remove(&2);
        look(&mut show, &mut state, 0.0);
        assert!(!show.has_news);
        show.learn_size(2, (300.0, 200.0));
        assert!(show.has_news);
        look(&mut show, &mut state, 0.1);
        assert_eq!((show.has_news, show.start_of(4)), (false, 3));
        crate::gfx::shutdown();
    }

    /// Two books with the same name and length: what is known about one of them says nothing about where to begin the other.
    #[test]
    fn another_book_begins_at_the_front() {
        let folder = std::env::temp_dir().join(format!("dz-books-{}", dz_engine::util::unique_id()));
        let paths = ["a", "b"].map(|name| folder.join(name).join("산행 1권.cbz"));
        for (path, content) in paths.iter().zip(["one", "two"]) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let of = |path: &PathBuf| Album { origin: Origin::Archive(path.clone()), ..album("") };
        let mut show = Show::new(of(&paths[0]), Begin::First, None, &Config::default(), Waker::none());
        (show.mode, show.at) = (PageMode::Comic, 4);
        // Somebody puts another file there while it is open.
        std::fs::write(&paths[0], "something else").unwrap();
        let book = show.bookmark().unwrap();
        std::fs::write(&paths[0], "one").unwrap();
        let begin = |path: &PathBuf, books: &[Book]| Plan::new(&of(path), Begin::Resume, true, None, books, &Config::default());
        let books = [book];
        assert_eq!(paths.each_ref().map(|path| (begin(path, &books).at, begin(path, &books).is_known)), [(4, true), (0, false)]);
        // Older versions did not know the difference.
        let old = [Book { print: None, ..books[0].clone() }];
        assert_eq!(paths.each_ref().map(|path| begin(path, &old).at), [4, 4]);
        std::fs::remove_dir_all(folder).unwrap();
        crate::gfx::shutdown();
    }

    #[test]
    fn a_new_setting_reaches_the_open_comic() {
        let without = Config { cover_alone: false, ..Config::default() };
        let mut show = comic();
        show.at = 1;
        with_ui(|ui| show.adopt(ui, &without));
        assert_eq!((show.at, show.spread(show.at)), (0, vec![0, 1]));
        with_ui(|ui| show.adopt(ui, &Config::default()));
        assert_eq!(show.spread(0), [0]);
        // Not if somebody has found the right pairs already.
        for (alone, cover) in [(vec![0, 3], None), (vec![0], Some(true))] {
            let mut show = comic();
            (show.alone, show.cover) = (alone.iter().copied().collect(), cover);
            with_ui(|ui| show.adopt(ui, &without));
            assert_eq!(show.alone.iter().copied().collect::<Vec<_>>(), alone);
        }
    }

    #[test]
    fn pages_lie_in_reading_order() {
        let mut show = comic();
        let order = |s: &Show, shown: &[usize]| s.sheet(shown).unwrap().leaves.iter().map(|l| l.position).collect::<Vec<_>>();
        assert_eq!(order(&show, &[1, 2]), [1, 2]);
        show.right_to_left = true;
        assert_eq!(order(&show, &[1, 2]), [2, 1]);
        // Photos do not care about the direction of comics.
        show.mode = PageMode::Single;
        assert!(!show.is_reversed());
        show.mode = PageMode::Comic;

        // Pages of different sizes get the same height, and the double page is bound in the middle.
        show.sizes.insert(1, (400.0, 600.0));
        let sheet = show.sheet(&[1, 2]).unwrap();
        assert_eq!((sheet.w, sheet.h, sheet.spine), (800.0, 600.0, Some(400.0)));
        assert_eq!(show.sheet(&[5]).unwrap().spine, Some(150.0));
        assert_eq!(show.sheet(&[3]).unwrap().spine, None);

        // Both pages are cut to the same height, but each has its own sides.
        show.config.trim = true;
        show.contents.insert(3, Rect::new(0.1, 0.1, 0.8, 0.8));
        show.contents.insert(4, Rect::new(0.0, 0.05, 0.9, 0.9));
        let sheet = show.sheet(&[3, 4]).unwrap();
        let part = |i: usize| sheet.leaves.iter().find(|l| l.position == i).unwrap().part;
        assert_eq!((part(3).x, part(3).w, part(4).x, part(4).w), (0.1, 0.8, 0.0, 0.9));
        assert!(part(3).y == 0.05 && part(3).h == part(4).h && (part(3).h - 0.9).abs() < 1e-5);
    }

    #[test]
    fn books_are_opened_where_reading_stopped() {
        let mut show = comic();
        show.at = 6;
        let book = show.bookmark().unwrap();
        // The wide page is kept, so that the right pairs are known next time.
        assert_eq!((book.page, book.mode, &book.alone[..]), (6, PageMode::Comic, &[0, 5][..]));
        assert_eq!(book.percent, Some(87));
        show.at = 8;
        assert_eq!((show.bookmark().unwrap().page, show.bookmark().unwrap().percent), (0, Some(100)));
        // Whoever only looks at the cover has not read anything, but may have done so before.
        show.at = 0;
        assert_eq!(show.bookmark().unwrap().percent, None);
        show.percent = Some(100);
        assert_eq!(show.bookmark().unwrap().percent, Some(100));
        // Who makes the pages of one volume clearer wants that for the next one as well.
        assert!(!show.bookmark().unwrap().is_clear);
        with_ui(|ui| show.command(ui, command::CLEAR));
        let clear = [show.bookmark().unwrap()];
        let is_clear = |name: &str, books: &[Book]| Plan::new(&album(name), Begin::Resume, true, None, books, &Config::default()).is_clear;
        assert!(clear[0].is_clear && is_clear("comic", &clear) && is_clear("comic 2", &clear));
        assert!(!is_clear("comic", &[Book { is_clear: false, ..clear[0].clone() }]) && !is_clear("photos", &clear));
        with_ui(|ui| show.command(ui, command::CLEAR));
        assert!(!show.is_clear);
        // Photos leave no traces.
        let mut photos = Show::new(album("photos"), Begin::First, None, &Config::default(), Waker::none());
        photos.mode = PageMode::Single;
        photos.is_known = false;
        assert_eq!(photos.bookmark(), None);

        let config = Config { right_to_left: true, ..Config::default() };
        let plan = |album: &Album, begin, books: &[Book]| Plan::new(album, begin, comic::is_comic(&album.origin, true), None, books, &config);
        let (same, books) = (album("comic"), [Book { right_to_left: false, ..book }]);
        let resumed = plan(&same, Begin::Resume, &books);
        assert!((resumed.at, resumed.mode, resumed.right_to_left, resumed.is_certain) == (6, PageMode::Comic, false, true));
        assert!(resumed.alone == BTreeSet::from([0, 5]) && resumed.greeting.unwrap().contains("7쪽"));
        assert_eq!(plan(&same, Begin::At(3), &books).at, 3);
        // A page number means nothing among some chosen pictures.
        assert_eq!(plan(&Album { whole: false, ..album("comic") }, Begin::Resume, &books).at, 0);

        // Another volume of the same series, a new comic, and photos.
        let series = plan(&album("comic 2"), Begin::Resume, &books);
        assert!((series.at, series.mode, series.right_to_left) == (0, PageMode::Comic, false) && series.greeting.is_none());
        let new = plan(&album("새 책 3권"), Begin::Resume, &books);
        assert!((new.mode, new.right_to_left, new.is_certain) == (PageMode::Comic, true, false) && new.greeting.is_some());
        // Nobody has to be told how to leave a book that consists of one page.
        let mut sheet = album("새 책 4권");
        sheet.entries.truncate(1);
        assert!(plan(&sheet, Begin::Resume, &[]).greeting.is_none());
        // Some electronic books know themselves how they are read.
        let from_right = Album { is_book: true, right_to_left: true, ..album("책") };
        let known = Plan::new(&from_right, Begin::Resume, true, None, &[], &Config::default());
        assert!(known.right_to_left && !Plan::new(&album("책"), Begin::Resume, true, None, &[], &Config::default()).right_to_left);
        assert!(plan(&album("photos"), Begin::Resume, &books).mode == PageMode::Single);
    }

    fn photos(config: &Config) -> Show {
        let mut show = Show::new(album("photos"), Begin::First, None, config, Waker::none());
        show.mode = PageMode::Single;
        for i in 0..9 {
            show.sizes.insert(i, (4000.0, 3000.0));
        }
        show
    }

    #[test]
    fn what_comes_after_the_last_photo_can_be_set() {
        let ends = |at_end, from, forward| {
            let mut show = photos(&Config { at_end, ..Config::default() });
            show.volumes.after = Some(r"Q:\nowhere\later".into());
            let mut seen = walk(&mut show, from, forward);
            seen.truncate(4);
            (seen, show.ending.is_some())
        };
        assert_eq!(ends(AtEnd::Stop, 7, true), (vec![7, 8], false));
        assert_eq!(ends(AtEnd::Again, 7, true), (vec![7, 8, 0, 1], false));
        assert_eq!(ends(AtEnd::Again, 1, false), (vec![1, 0, 8, 7], false));
        // It asks before it goes on, and there is nothing before the first one.
        assert_eq!(ends(AtEnd::NextFolder, 7, true), (vec![7, 8], true));
        assert_eq!(ends(AtEnd::NextFolder, 1, false), (vec![1, 0], false));

        // Books go by their own setting.
        let mut book = comic();
        book.is_comic = true;
        book.config.at_end = AtEnd::Again;
        assert_eq!(walk(&mut book, 6, true), [6, 8]);
        assert!(!book.leads_on(true));
        book.volumes.after = Some(r"Q:\nowhere\later".into());
        assert!(book.leads_on(true) && !book.leads_on(false));
        book.config.next_volume = NextVolume::Never;
        assert!(!book.leads_on(true));
        crate::gfx::shutdown();
    }

    #[test]
    fn photos_have_a_setting_of_their_own_for_the_small_pictures_in_the_classic_design() {
        for (film, classic_film) in [(true, false), (false, true)] {
            for (design, of_photos) in [(Design::Default, film), (Design::Classic, classic_film)] {
                let config = Config { design, film, classic_film, ..Config::default() };
                let mut photo = photos(&config);
                assert!(!photo.is_book());
                assert_eq!((photo.has_film(), photo.foot() > FOOT), (of_photos, of_photos), "{design:?}");
                // Comics are the same in both of them.
                let mut book = comic();
                (book.is_comic, book.config) = (true, config);
                assert!(book.is_book());
                assert_eq!((book.has_film(), book.foot() > FOOT), (film, film), "{design:?}");
                // Another design is chosen while the picture is open.
                photo.follow_design(Design::Default);
                assert_eq!(photo.has_film(), film);
            }
        }
        crate::gfx::shutdown();
    }

    #[test]
    fn a_shuffled_show_leaves_nothing_out() {
        let c = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        // Shows every picture for its time and returns them, until the show ends or has gone on for long enough.
        let run = |config: Config, mode: PageMode| {
            let mut show = photos(&Config { slide_time: 1, ..config });
            (show.at, show.mode) = (4, mode);
            show.slides = Some(Slides { since: 0.0, full: false, kept_on: f64::INFINITY });
            let (mut state, mut seen) = (crate::ui::State::default(), vec![show.current()]);
            for round in 1..=30 {
                (show.held, show.held_since, state.time) = (vec![show.at], 0.0, round as f64 * 10.0);
                show.run_slides(&mut Ui::begin(&c, DARK, &mut state));
                if show.slides.is_none() {
                    break;
                }
                if show.current() != *seen.last().unwrap() {
                    seen.push(show.current());
                }
            }
            (show, seen)
        };
        let shuffled = Config { shuffle: true, ..Config::default() };
        let (show, mut seen) = run(shuffled.clone(), PageMode::Single);
        assert!(show.slides.is_none() && seen[0] == 4, "{seen:?}");
        seen.sort_unstable();
        assert_eq!(seen, (0..9).collect::<Vec<_>>());
        // In the order of their names from where it was started, which is also how pages come.
        assert_eq!(run(Config::default(), PageMode::Single).1, [4, 5, 6, 7, 8]);
        assert_eq!(run(shuffled.clone(), PageMode::Comic).1, [4, 5, 6, 7, 8]);
        // Without an end, all of them come before any of them does again.
        let (mut show, seen) = run(Config { at_end: AtEnd::Again, ..shuffled }, PageMode::Single);
        assert!(show.slides.is_some() && seen.len() == 31);
        assert_eq!(seen[..9].iter().collect::<BTreeSet<_>>().len(), 9);

        // The arrows go through the same order, and a deleted picture is followed by the one that would have come.
        let mut state = crate::ui::State::default();
        let mut ui = Ui::begin(&c, DARK, &mut state);
        show.deck = None;
        show.run_slides(&mut ui);
        let first = show.current();
        show.step(&mut ui, true);
        let second = show.current();
        show.step(&mut ui, true);
        let third = show.current();
        assert_eq!(show.neighbours()[0], show.at);
        show.step(&mut ui, false);
        assert_eq!(show.current(), second);
        show.forget(&mut ui, second);
        assert_eq!(show.current(), third);
        show.step(&mut ui, false);
        assert_eq!(show.current(), first);
        // When it is over, the next picture is the neighbour again.
        show.end_slides(&mut ui);
        show.run_slides(&mut ui);
        assert!(show.deck.is_none());
        drop((show, c));
        crate::gfx::shutdown();
    }

    #[test]
    fn photos_are_opened_as_set() {
        let open = |name: &str, count, config: &Config| {
            let mut album = album(name);
            album.entries.truncate(count);
            let plan = Plan::new(&album, Begin::Resume, comic::is_comic(&album.origin, config.recognize), None, &[], config);
            (plan.mode, plan.alone.len(), plan.greeting.is_some())
        };
        let config = |photos| Config { photos, ..Config::default() };
        assert_eq!(open("photos", 9, &config(PageMode::Single)), (PageMode::Single, 1, false));
        assert_eq!(open("photos", 9, &config(PageMode::Strip)), (PageMode::Strip, 1, false));
        // Photos that are shown in pairs have no cover.
        assert_eq!(open("photos", 9, &config(PageMode::Comic)), (PageMode::Comic, 0, false));
        assert_eq!(open("photos", 1, &config(PageMode::Comic)).0, PageMode::Single);
        // Comics have a setting of their own, and are photos for whoever does not want them to be recognized.
        assert_eq!(open("comic 1", 9, &config(PageMode::Strip)), (PageMode::Comic, 1, true));
        assert_eq!(open("comic 1", 9, &Config { cover_alone: false, ..Config::default() }).1, 0);
        assert_eq!(open("comic 1", 9, &Config { recognize: false, ..Config::default() }).0, PageMode::Single);
    }

    #[test]
    fn photos_begin_at_the_size_that_was_set() {
        let view = Rect::new(0.0, 0.0, 1000.0, 500.0);
        // A large photo, a small one, and a long screenshot. `None` is as large as the window allows.
        let first = |photo_size, small_photos| {
            let mut show = photos(&Config { photo_size, small_photos, ..Config::default() });
            show.sizes.extend([(1, (200.0, 100.0)), (2, (500.0, 5000.0))]);
            [0, 1, 2].map(|p| show.first_scale(view, &show.sheet(&[p]).unwrap(), 1.0))
        };
        assert_eq!(first(PhotoSize::Window, SmallPhotos::Usual), [None, None, Some(1.0)]);
        assert_eq!(first(PhotoSize::Window, SmallPhotos::Fill), [None, None, Some(1.0)]);
        assert_eq!(first(PhotoSize::Width, SmallPhotos::Usual), [Some(0.25), None, Some(1.0)]);
        assert_eq!(first(PhotoSize::Width, SmallPhotos::Fill), [Some(0.25), None, Some(2.0)]);
        assert_eq!(first(PhotoSize::Actual, SmallPhotos::Fill), [Some(1.0); 3]);
        // Books fill the window.
        let mut book = comic();
        book.config.photo_size = PhotoSize::Actual;
        assert_eq!(book.first_scale(view, &book.sheet(&[1, 2]).unwrap(), 1.0), None);
    }

    #[test]
    fn the_wheel_and_its_button_do_what_was_set() {
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let view = Rect::new(0.0, 0.0, 800.0, 600.0);
        // How much a photo is enlarged after two notches upwards, and which one can be seen then.
        let roll = |config: Config, ctrl| {
            let mut show = photos(&config);
            show.at = 4;
            let mut state = crate::ui::State::default();
            for wheel in [0.0, -2.0] {
                (state.input.mouse, state.input.wheel, state.input.ctrl) = ((400.0, 300.0), wheel, ctrl);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                show.draw_sheet(&mut ui, view, &[4], Detail::Fit(800, 600), Flight { shown: 1.0, cell: None });
                show.page_input(&mut ui, view);
                ui.end();
            }
            ((show.camera.target / show.fitted * 100.0).round(), show.at)
        };
        let config = |wheel| Config { wheel, ..Config::default() };
        assert_eq!((roll(config(Wheel::Pages), false), roll(config(Wheel::Pages), true)), ((100.0, 2), (149.0, 4)));
        assert_eq!((roll(config(Wheel::Zoom), false), roll(config(Wheel::Zoom), true)), ((149.0, 4), (100.0, 2)));
        assert_eq!(roll(Config { zoom_step: Amount::Large, ..config(Wheel::Zoom) }, false), (225.0, 4));

        let press = |middle_click| {
            let mut show = photos(&Config { middle_click, ..Config::default() });
            let mut state = crate::ui::State::default();
            state.input.middle = true;
            show.common_keys(&mut Ui::begin(&c, DARK, &mut state));
            (state.set_fullscreen, show.leave.is_some(), show.zoom.is_some())
        };
        assert_eq!(press(MiddleClick::Nothing), (None, false, false));
        assert_eq!(press(MiddleClick::FullScreen), (Some(true), false, false));
        assert_eq!(press(MiddleClick::Actual), (None, false, true));
        assert_eq!(press(MiddleClick::Close), (None, true, false));
        drop(c);
        crate::gfx::shutdown();
    }

    /// T alone cuts the margins of a comic, and Ctrl+T does not, whatever is shown.
    #[test]
    fn a_window_can_stay_above_the_others() {
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        for mut show in [photos(&Config::default()), comic()] {
            let mut state = crate::ui::State::default();
            let trim = show.config.trim;
            for (again, expected, said) in [(false, Some(true), Some("항상 위에 고정됨")), (true, None, Some("항상 위에 고정됨")), (false, Some(false), Some("고정 해제됨"))] {
                state.input.keys.push(crate::ui::Key { code: VK_T.0, ctrl: true, shift: false, alt: false, again });
                let mut ui = Ui::begin(&c, DARK, &mut state);
                show.book_keys(&mut ui);
                show.common_keys(&mut ui);
                ui.end();
                assert_eq!((state.set_topmost, show.toast.says(state.time)), (expected, said));
                // As the window does it.
                state.topmost = state.set_topmost.take().unwrap_or(state.topmost);
            }
            assert_eq!(show.config.trim, trim);
            show.open_menu(Rect::default(), true);
            assert!(show.menu.take().unwrap().has(command::PIN));
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// Turns the wheel by so many notches, some time after the last time. Returns the picture that comes then.
    fn turn_wheel(show: &mut Show, state: &mut crate::ui::State, notches: f32, seconds: f64) -> usize {
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let (view, flight) = (Rect::new(0.0, 0.0, 800.0, 600.0), Flight { shown: 1.0, cell: None });
        (state.time, state.dt, state.input.wheel) = (state.time + seconds, seconds as f32, notches);
        let mut ui = Ui::begin(&c, DARK, state);
        let shown = [show.at];
        if show.held != shown {
            show.turn_over(&mut ui, view, flight, &shown);
        }
        show.draw_sheet(&mut ui, view, &shown, Detail::Fit(800, 600), flight);
        show.page_input(&mut ui, view);
        ui.end();
        show.at
    }

    #[test]
    fn the_wheel_goes_on_from_long_pictures() {
        const TICK: f64 = 0.05;
        let begin = |size: (f32, f32)| {
            let (mut show, mut state) = (photos(&Config::default()), crate::ui::State::default());
            (show.at, show.sizes) = (4, (0..9).map(|i| (i, size)).collect());
            turn_wheel(&mut show, &mut state, 0.0, 1.0);
            (show, state)
        };
        // How often the wheel has to be turned until another picture comes.
        let until = |show: &mut Show, state: &mut crate::ui::State, notches: f32, seconds: f64| {
            let from = show.at;
            (1..=200).find(|_| turn_wheel(show, state, notches, seconds) != from)
        };
        let to_edge = |show: &mut Show, state: &mut crate::ui::State| {
            while show.has_room(Rect::new(0.0, 0.0, 800.0, 600.0), true) {
                assert_eq!(turn_wheel(show, state, 1.0, TICK), 4);
            }
        };

        // 2400 pixels are 20 notches. Whoever just goes on turning gets to the next one, and to the one after it.
        let (mut show, mut state) = begin((500.0, 3000.0));
        for next in [5, 6] {
            let turns = until(&mut show, &mut state, 1.0, TICK);
            assert!(turns.is_some_and(|n| (24..34).contains(&n)), "{turns:?}");
            turn_wheel(&mut show, &mut state, 0.0, TICK);
            assert_eq!((show.at, show.placed.y), (next, 0.0));
        }
        // The same way back, where they begin at their ends.
        turn_wheel(&mut show, &mut state, 1.0, 1.0);
        let turns = until(&mut show, &mut state, -1.0, TICK);
        assert!(turns.is_some_and(|n| n < 14), "{turns:?}");
        turn_wheel(&mut show, &mut state, 0.0, TICK);
        assert_eq!((show.at, show.placed.bottom()), (5, 600.0));
        assert!(until(&mut show, &mut state, -1.0, TICK).is_some_and(|n| (24..34).contains(&n)) && show.at == 4);

        // What is left of a turn does not lead on, and neither does turning to and fro.
        let (mut show, mut state) = begin((500.0, 3000.0));
        to_edge(&mut show, &mut state);
        for _ in 0..5 {
            assert_eq!(turn_wheel(&mut show, &mut state, 2.0, TICK), 4);
        }
        turn_wheel(&mut show, &mut state, -1.0, TICK);
        to_edge(&mut show, &mut state);
        assert_eq!([2.0, 2.0, 2.0].map(|n| turn_wheel(&mut show, &mut state, n, TICK)), [4; 3]);
        // After a pause, one notch is enough.
        turn_wheel(&mut show, &mut state, 0.0, 0.3);
        assert_eq!(turn_wheel(&mut show, &mut state, 1.0, 0.0), 5);
        // Touchpads go on by themselves for a while.
        let (mut show, mut state) = begin((500.0, 3000.0));
        to_edge(&mut show, &mut state);
        assert_eq!(until(&mut show, &mut state, 0.25, 0.02), None);
        assert_eq!(turn_wheel(&mut show, &mut state, 0.25, 0.3), 5);

        // A long picture that was enlarged by hand is read like that as well, but not one that is wider than the window.
        let enlarged = |zoom| {
            let (mut show, mut state) = begin((1080.0, 2340.0));
            show.zoom = Some(zoom);
            turn_wheel(&mut show, &mut state, 0.0, TICK);
            show.zoom = Some(zoom);
            for _ in 0..40 {
                turn_wheel(&mut show, &mut state, 0.0, TICK);
            }
            assert!(!show.camera.fit && show.placed.h > 700.0);
            (until(&mut show, &mut state, 1.0, TICK).is_some(), show.at)
        };
        assert_eq!((enlarged(Zoom::In), enlarged(Zoom::Actual)), ((true, 5), (false, 4)));

        // One that is still on its way is not left out.
        let (mut show, _) = begin((500.0, 3000.0));
        show.at = 5;
        with_ui(|ui| show.push_on(ui, 3.0, true));
        assert_eq!((show.at, show.held.as_slice()), (5, &[4][..]));
    }

    /// The keys, the column at the side, and what is read in the background.
    #[test]
    fn tab_shows_what_is_known_about_a_picture() {
        let _imaging = crate::decode::ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-facts");
        let picture = |width: u32, height: u32| crate::gfx::png(&Pixels { width, height, data: vec![0x80; (width * height * 4) as usize] }).unwrap();
        let files = vec![folder.write("1.png", picture(40, 30)), folder.write("2.png", picture(600, 200)), folder.write("3.png", b"no picture at all")];
        folder.write("1.txt", crate::recipe::tests::WEBUI);
        let entries = files.iter().enumerate().map(|(i, path)| Entry { id: i as u32, name: format!("{}.png", i + 1), size: path.metadata().unwrap().len() }).collect();
        let album = Album { store: Arc::new(Store::files(files)), entries, origin: Origin::Folder(folder.0.clone()), whole: true, is_book: false, right_to_left: false };
        let mut show = Show::new(album, Begin::First, None, &Config::default(), Waker::none());
        let c = Canvas::offscreen(1200.0, 800.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        // Until nothing moves any more. Returns the width of the column.
        let mut press = |show: &mut Show, code: Option<VIRTUAL_KEY>, wheel: f32| {
            state.input.keys = code.map(|code| crate::ui::Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }).into_iter().collect();
            (state.input.mouse, state.input.wheel) = ((1000.0, 400.0), wheel);
            for _ in 0..500 {
                (state.time, state.dt) = (state.time + 0.03, 0.03);
                c.begin(Color::BLACK);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                show.frame(&mut ui, Flight { shown: 1.0, cell: None }, false);
                ui.end();
                c.end(false).unwrap();
                state.input.wheel = 0.0;
                // Nobody is told to press Tab once more for what is there already.
                assert!(show.info.level == factsview::Level::Brief || show.toast.says(state.time) != Some(factsview::MORE.get()));
                let is_there = show.held == [show.at] && (!show.info.is_needed() || show.reader.get(show.current()).is_some());
                if is_there && !show.reader.is_reading() && !state.animating && state.time - show.changed_at > 0.5 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            state.aside
        };
        let said = |show: &Show| {
            let (_, facts) = show.facts.as_ref().unwrap();
            (facts.name.clone(), facts.brief[0].text.clone(), facts.sections[0].title.clone())
        };
        // Nobody looks into the files before somebody wants to know.
        assert_eq!((press(&mut show, None, 0.0), show.facts.is_none(), show.reader.get(0).is_none()), (0.0, true, true));
        assert_eq!((press(&mut show, Some(VK_TAB), 0.0), show.info.level), (0.0, factsview::Level::Brief));
        let bytes = |i: usize| dz_engine::util::format_size(show.album.entries[i].size);
        let lines = [format!("PNG  ·  40 × 30  ·  {}", bytes(0)), format!("PNG  ·  600 × 200 (0.1 MP)  ·  {}", bytes(1)), format!("PNG  ·  {}", bytes(2))];
        assert_eq!(said(&show), ("1.png".into(), lines[0].clone(), "생성 정보".into()));
        // The wheel turns the pages, until there is something else below the mouse.
        assert_eq!((press(&mut show, None, 1.0), show.at, said(&show)), (0.0, 1, ("2.png".into(), lines[1].clone(), "파일".into())));
        assert_eq!((press(&mut show, Some(VK_TAB), 0.0), show.info.level), (400.0, factsview::Level::Full));
        assert_eq!((press(&mut show, None, 1.0), show.at), (400.0, 1));
        // Of one that cannot be shown, at least the file is known.
        assert_eq!((press(&mut show, Some(VK_RIGHT), 0.0), show.at, said(&show)), (400.0, 2, ("3.png".into(), lines[2].clone(), "파일".into())));
        // Nothing is left of that for a picture that somebody looks at later.
        assert_eq!((press(&mut show, Some(VK_TAB), 0.0), show.info.level, show.facts.is_none()), (0.0, factsview::Level::Off, true));
        // The way from the menu.
        show.open_menu(Rect::new(0.0, 0.0, 1.0, 1.0), false);
        assert!(show.menu.take().is_some());
        with_ui(|ui| show.command(ui, command::FACTS));
        assert_eq!((press(&mut show, None, 0.0), show.info.level), (400.0, factsview::Level::Full));
    }

    /// Nothing is downloaded unasked, and as soon as ffmpeg is there, the picture is as well.
    #[test]
    fn whoever_has_no_ffmpeg_is_asked_only_where_it_helps() {
        use std::sync::atomic::{AtomicBool, AtomicU32};
        static IS_THERE: AtomicBool = AtomicBool::new(false);
        static ASKED: AtomicU32 = AtomicU32::new(0);
        fn find() -> Option<PathBuf> {
            crate::ffmpeg::find(None).filter(|_| IS_THERE.load(Ordering::Relaxed))
        }
        fn bring(progress: &Progress) -> Result<(), String> {
            match ASKED.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    progress.whole.store(100, Ordering::Relaxed);
                    progress.done.store(25, Ordering::Relaxed);
                    while !progress.stop.is_cancelled() {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    ASKED.fetch_add(10, Ordering::Relaxed);
                    Err("취소".into())
                }
                11 => Err("연결 없음\n다시 해 보세요".into()),
                _ => {
                    IS_THERE.store(true, Ordering::Relaxed);
                    Ok(())
                }
            }
        }
        let _imaging = crate::decode::ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-help");
        let files = vec![folder.write("1.tga", crate::stills::tests::targa(40, 30, [0, 0, 255, 255])), folder.write("2.jpg", b"\xFF\xD8\xFF\xE0 broken")];
        let entries = files.iter().enumerate().map(|(i, path)| Entry { id: i as u32, name: path.file_name().unwrap().to_string_lossy().into_owned(), size: 9 }).collect();
        let store = Arc::new(Store::files(files).with_tool(find));
        let album = Album { store: store.clone(), entries, origin: Origin::Folder(folder.0.clone()), whole: true, is_book: false, right_to_left: false };
        let mut show = Show::new(album, Begin::First, None, &Config::default(), Waker::none());
        show.bring = bring;
        let c = Canvas::offscreen(900.0, 600.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        let mut until = |show: &mut Show, what: &dyn Fn(&Show) -> bool| {
            // Those who load pictures let everybody else go first, which can take a while on a computer that has a lot to do.
            let began = std::time::Instant::now();
            while began.elapsed().as_secs() < 60 {
                (state.time, state.dt) = (state.time + 0.03, 0.03);
                c.begin(Color::BLACK);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                show.frame(&mut ui, Flight { shown: 1.0, cell: None }, false);
                ui.end();
                c.end(false).unwrap();
                if what(show) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("it never came to that");
        };
        until(&mut show, &|show| show.pictures.is_broken(0) && show.pictures.is_broken(1));
        assert_eq!((store.help().is_lacking(0), store.help().is_lacking(1), show.bringing.is_none(), ASKED.load(Ordering::Relaxed)), (true, false, true, 0));
        // Somebody asks for it, and then does not want it any more.
        show.bring_help();
        until(&mut show, &|show| show.bringing.as_ref().is_some_and(|Bringing(_, progress)| progress.done.load(Ordering::Relaxed) == 25));
        show.bringing = None;
        until(&mut show, &|_| ASKED.load(Ordering::Relaxed) == 11);
        show.bring_help();
        until(&mut show, &|show| show.bringing.is_none());
        assert_eq!(show.regret.as_deref(), Some("연결 없음"));
        assert!(show.pictures.is_broken(0));
        show.bring_help();
        until(&mut show, &|show| show.bringing.is_none());
        assert!(show.regret.is_none());
        if crate::ffmpeg::find(None).is_some() {
            until(&mut show, &|show| show.pixels(0) == Some((40, 30)) && show.pictures.is_broken(1));
            assert!(!store.help().is_lacking(0) && !store.help().is_lacking(1));
        }
    }

    /// OneDrive would download all of them, one after the other, for somebody who looks at a single one.
    #[test]
    fn only_the_picture_that_was_opened_comes_out_of_the_cloud() {
        let _imaging = crate::decode::ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-cloud");
        let picture = crate::gfx::png(&Pixels { width: 40, height: 60, data: vec![0x80; 40 * 60 * 4] }).unwrap();
        let files: Vec<PathBuf> = (0..12).map(|i| folder.write(&format!("{i:02}.png"), &picture)).collect();
        // Somebody may also need room on the disk when the folder is open already.
        for (mode, is_late) in [PageMode::Single, PageMode::Comic, PageMode::Strip].into_iter().flat_map(|mode| [(mode, false), (mode, true)]) {
            // The first two are here.
            let put_in_cloud = || files[2..].iter().for_each(|file| crate::tree::tests::put_in_cloud(file));
            files.iter().for_each(|file| crate::tree::tests::arrive(file));
            if !is_late {
                put_in_cloud();
            }
            let config = Config { preload: Amount::Large, ..Config::default() };
            let (album, start) = Album::around(&files[4], &config).unwrap();
            assert_eq!(album.store.is_in_cloud(2), !is_late);
            put_in_cloud();
            let mut show = Show::new(album, Begin::At(start), None, &config, Waker::none());
            (show.mode, show.mode_chosen, show.film_shown) = (mode, true, true);
            (show.info.level, show.strip_width) = (factsview::Level::Full, 400.0);
            let c = Canvas::offscreen(1000.0, 500.0, 1.0).unwrap();
            let mut state = crate::ui::State::default();
            // Long enough for everything that is wanted to be read.
            let mut look = |show: &mut Show| {
                let mut quiet = 0;
                for _ in 0..1000 {
                    (state.time, state.dt) = (state.time + 0.03, 0.03);
                    c.begin(Color::BLACK);
                    let mut ui = Ui::begin(&c, DARK, &mut state);
                    show.frame(&mut ui, Flight { shown: 1.0, cell: None }, false);
                    show.film_shown = true;
                    ui.end();
                    c.end(false).unwrap();
                    let is_busy = show.pictures.is_loading() || show.thumbs.is_loading() || show.reader.is_reading() || show.measure.is_some();
                    quiet = if is_busy || !show.sizes.contains_key(&show.current()) { 0 } else { quiet + 1 };
                    if quiet > 20 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                assert!(quiet > 20 && !show.pictures.is_broken(show.current()), "{mode:?} {is_late}");
                (0..12).filter(|i| !crate::tree::tests::is_away(&files[*i as usize])).collect::<Vec<u32>>()
            };
            // In a comic the page next to it can be seen as well, and in a strip whatever fits into the window.
            let seen = look(&mut show);
            let expected: &[u32] = match mode {
                PageMode::Comic => &[0, 1, 3, 4],
                _ => &[0, 1, 4],
            };
            assert_eq!(seen, expected, "{mode:?} {is_late}");
            // Whoever goes on gets the next one.
            let next = show.position_of(5).unwrap();
            with_ui(|ui| show.go(ui, next));
            let seen = look(&mut show);
            assert!(seen.contains(&5) && !seen.contains(&2) && !seen.contains(&7), "{mode:?} {is_late} {seen:?}");
        }
    }

    /// Somebody has no connection, and looks at a picture that would have to be downloaded.
    #[test]
    fn a_picture_that_does_not_arrive_is_asked_for_once() {
        use std::os::windows::fs::OpenOptionsExt;
        let _imaging = crate::decode::ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-offline");
        let picture = crate::gfx::png(&Pixels { width: 40, height: 60, data: vec![0x80; 40 * 60 * 4] }).unwrap();
        let files: Vec<PathBuf> = (0..3).map(|i| folder.write(&format!("{i}.png"), &picture)).collect();
        crate::tree::tests::put_in_cloud(&files[1]);
        let _locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&files[1]).unwrap();
        let (album, start) = Album::around(&files[1], &Config::default()).unwrap();
        assert!(album.store.is_in_cloud(1));
        let store = album.store.clone();
        let mut show = Show::new(album, Begin::At(start), None, &Config::default(), Waker::none());
        let c = Canvas::offscreen(1000.0, 500.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        // Until nothing is read any more. Returns how many files have been read so far.
        let mut look = |show: &mut Show, level: factsview::Level| {
            show.info.level = level;
            let mut quiet = 0;
            for _ in 0..3000 {
                (state.time, state.dt) = (state.time + 0.03, 0.03);
                c.begin(Color::BLACK);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                show.frame(&mut ui, Flight { shown: 1.0, cell: None }, false);
                ui.end();
                c.end(false).unwrap();
                let is_busy = show.pictures.is_loading() || show.thumbs.is_loading() || show.reader.is_reading() || show.measure.is_some();
                quiet = if is_busy { 0 } else { quiet + 1 };
                if quiet > 50 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(quiet > 50, "it never comes to an end after {} files", store.reads());
            store.reads()
        };
        let before = look(&mut show, factsview::Level::Off);
        // Those next to it are read as well, each of them once, and what can be seen from outside is said about it.
        assert_eq!(look(&mut show, factsview::Level::Full), before + 3);
        assert_eq!([0, 1, 2].map(|id| show.reader.get(id).is_some()), [true, false, true]);
        assert_eq!(show.facts.as_ref().map(|(_, facts)| facts.name.as_str()), Some("1.png"));
        assert_eq!(look(&mut show, factsview::Level::Full), before + 3);
        // Whoever closes the column and opens it again wants to know whether it is there by now.
        assert_eq!(look(&mut show, factsview::Level::Off), before + 3);
        assert_eq!(look(&mut show, factsview::Level::Full), before + 4);
    }

    /// Hands over a frame, in which nothing is drawn.
    fn with_ui<T>(work: impl FnOnce(&mut Ui) -> T) -> T {
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        let result = work(&mut Ui::begin(&c, DARK, &mut state));
        drop(c);
        crate::gfx::shutdown();
        result
    }

    #[test]
    fn a_deleted_picture_is_the_one_that_goes() {
        // Which picture is shown afterwards, how many there are, and which stand alone.
        let forget = |at: usize, id: u32| {
            let mut show = photos(&Config::default());
            (show.at, show.held, show.alone) = (at, vec![at], BTreeSet::from([0, 3, 5, 8]));
            show.camera.scale = 7.0;
            with_ui(|ui| show.forget(ui, id));
            assert!(show.changed && show.position_of(id).is_none());
            // Whoever looks at another picture does not notice anything.
            assert_eq!((show.held.clone(), show.camera.scale == 7.0), if at == id as usize { (vec![], false) } else { (vec![show.at], true) });
            (show.current(), show.album.entries.len(), show.alone.into_iter().collect::<Vec<_>>())
        };
        // The user has gone on, or back, while the third one was on its way to the recycle bin.
        assert_eq!(forget(6, 3), (6, 8, vec![0, 4, 7]));
        assert_eq!(forget(1, 3), (1, 8, vec![0, 4, 7]));
        // Still there: the next one follows, or the one before if it was the last.
        assert_eq!(forget(3, 3), (4, 8, vec![0, 4, 7]));
        assert_eq!(forget(8, 8), (7, 8, vec![0, 3, 5]));
        assert_eq!(forget(8, 4), (8, 8, vec![0, 3, 4, 7]));

        // Pages are paired anew.
        let mut book = comic();
        (book.at, book.held) = (6, vec![6, 7]);
        with_ui(|ui| book.forget(ui, 2));
        assert_eq!((book.current(), book.held.len()), (6, 0));
        assert_eq!(book.at, book.start_of(book.at));
    }

    #[test]
    fn nothing_is_deleted_after_the_last_picture() {
        let mut show = photos(&Config { ask_delete: false, ..Config::default() });
        show.album.entries.truncate(1);
        assert!(show.path(0).is_some());
        with_ui(|ui| {
            // Somebody asks once more while it is still being deleted.
            show.deleting = Some(0);
            show.forget(ui, 0);
            assert!(show.leave == Some(Leave::Back) && show.current() == NOTHING);
            // The name of nothing in a folder is that of the folder.
            assert_eq!(show.path(0), None);
            show.command(ui, command::DELETE);
            show.recycle(NOTHING);
            assert!(show.recycling.is_none());
            show.overlays(ui);
            assert_eq!(show.deleting, None);
        });
    }

    /// Copying, saving and opening elsewhere have nothing to do with a picture that is being deleted.
    #[test]
    fn deleting_is_not_forgotten_over_something_else() {
        let mut show = photos(&Config::default());
        show.at = 2;
        show.recycling = Some((Task::start(Waker::none(), || Ok(String::new())), 2));
        show.task = Some(Task::start(Waker::none(), || Ok(String::new())));
        show.at = 5;
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        for _ in 0..500 {
            let mut ui = Ui::begin(&c, DARK, &mut state);
            c.begin(Color::BLACK);
            show.draw(&mut ui, Flight { shown: 1.0, cell: None }, true);
            ui.end();
            c.end(false).unwrap();
            if show.recycling.is_none() && show.task.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(show.recycling.is_none() && show.task.is_none());
        assert_eq!((show.album.entries.len(), show.current(), show.position_of(2)), (8, 5, None));
        drop(c);
        crate::gfx::shutdown();
    }

    #[test]
    fn controls_go_back_to_what_they_were() {
        let mut show = photos(&Config { controls: Controls::Always, ..Config::default() });
        show.config.controls = show.other_controls();
        assert_eq!(show.config.controls, Controls::Near);
        show.config.controls = show.other_controls();
        assert_eq!(show.config.controls, Controls::Always);
        // Somebody chooses "near" in the settings instead.
        show.config.controls = Controls::Near;
        assert_eq!(show.other_controls(), Controls::Always);
        assert_eq!(show.other_controls(), Controls::Always);
    }

    #[test]
    fn a_strip_ends_no_sooner_than_a_photo() {
        let mut show = photos(&Config { slide_time: 4, ..Config::default() });
        show.mode = PageMode::Strip;
        (show.strip.at_end, show.strip.edge) = (true, 10.0);
        show.slides = Some(Slides { since: 3.0, full: false, kept_on: f64::INFINITY });
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let mut runs_at = |time: f64| {
            let mut state = crate::ui::State::default();
            state.time = time;
            show.run_slides(&mut Ui::begin(&c, DARK, &mut state));
            (show.slides.is_some(), state.wake_at)
        };
        assert_eq!((runs_at(10.0), runs_at(13.0)), ((true, Some(14.0)), (true, Some(14.0))));
        assert!(!runs_at(14.0).0);
        drop(c);
        crate::gfx::shutdown();
    }

    #[test]
    fn enlarged_pages_stay_within_the_limits() {
        let view = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut show = photos(&Config::default());
        show.sizes.insert(1, (8.0, 6.0));
        for (level, wanted) in [(1e9, 32.0), (1e-9, 1.0), (4.0, 4.0)] {
            show.entry = Some(Enlargement { level, page: (0.0, 0.0), window: (0.0, 0.0) });
            with_ui(|ui| show.draw_sheet(ui, view, &[1], Detail::Fit(800, 600), Flight { shown: 1.0, cell: None }));
            assert_eq!(show.camera.target, wanted, "{level}");
        }
    }

    /// More low pictures fit into the window than are looked at in advance.
    #[test]
    fn a_strip_learns_the_size_of_everything_in_it() {
        let _imaging = crate::decode::ImagingThread::new();
        let folder = std::env::temp_dir().join(format!("dz-strip-{}", dz_engine::util::unique_id()));
        std::fs::create_dir_all(&folder).unwrap();
        let paths: Vec<_> = (0..20).map(|i| folder.join(format!("{i:02}.png"))).collect();
        for path in &paths {
            crate::gfx::encode_png(&Pixels { width: 200, height: 10, data: vec![255; 200 * 10 * 4] }, path).unwrap();
        }
        let entries = (0..20).map(|i| Entry { id: i, name: format!("{i:02}.png"), size: 0 }).collect();
        let origin = Origin::Folder(folder.clone());
        let album = Album { store: Arc::new(Store::files(paths)), entries, origin, whole: false, is_book: false, right_to_left: false };
        let mut show = Show::new(album, Begin::First, None, &Config::default(), Waker::none());
        show.mode = PageMode::Strip;
        let c = Canvas::offscreen(800.0, 600.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        for _ in 0..500 {
            c.begin(Color::BLACK);
            show.pictures.update(&c);
            let mut ui = Ui::begin(&c, DARK, &mut state);
            show.strip_frame(&mut ui, Rect::new(0.0, 0.0, 800.0, 600.0));
            ui.end();
            c.end(false).unwrap();
            // Every one of them is 40 high.
            if (0..15).all(|i| show.sizes.contains_key(&i)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!((0..15).all(|i| show.sizes.get(&i) == Some(&(200.0, 10.0))), "{:?}", show.sizes);
        drop((show, c));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn photos_follow_the_order_that_was_set() {
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!("dz-order-{}", dz_engine::util::unique_id()));
        // The number above may look like that of a chapter, and then this would be a comic.
        let folder = root.join("사진");
        std::fs::create_dir_all(&folder).unwrap();
        for (name, age) in [("10.jpg", 2), ("2.jpg", 1), ("3.jpg", 3), ("notes.txt", 0)] {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(3600 * age)).unwrap();
        }
        let around = |order| {
            let (album, start) = Album::around(&folder.join("2.jpg"), &Config { order, ..Config::default() }).unwrap();
            let names: Vec<_> = album.entries.iter().map(|e| e.name.trim_end_matches(".jpg").to_string()).collect();
            // The numbers in the store go with the names.
            assert!(album.entries.iter().enumerate().all(|(i, e)| e.id == i as u32));
            (names.join(" "), start, album.whole)
        };
        assert_eq!(around(Order::Name), ("2 3 10".to_string(), 0, true));
        assert_eq!(around(Order::Newest), ("2 10 3".to_string(), 0, false));
        assert_eq!(around(Order::Oldest), ("3 10 2".to_string(), 2, false));
        // Windows does not care how a name is written, and neither does this.
        for (written, start) in [("3.JPG", 1), ("Notes.TXT", 3), ("2.jpg", 0)] {
            let (album, at) = Album::around(&folder.join(written), &Config::default()).unwrap();
            assert_eq!((at, album.entries[at].name.as_str()), (start, written.to_lowercase().as_str()));
        }
        assert!(Album::around(&folder.join("4.jpg"), &Config::default()).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A window with an album in it, for somebody who cuts something out.
    struct Table {
        c: Canvas,
        state: crate::ui::State,
        show: Show,
    }

    impl Table {
        fn new(album: Album, mode: PageMode) -> Table {
            let mut show = Show::new(album, Begin::First, None, &Config::default(), Waker::none());
            (show.mode, show.mode_chosen, show.config.at_end) = (mode, true, AtEnd::Stop);
            Table { c: Canvas::offscreen(1000.0, 700.0, 1.0).unwrap(), state: crate::ui::State::default(), show }
        }

        fn of_files(folder: &crate::stream::tests::Folder, files: Vec<PathBuf>, mode: PageMode) -> Table {
            let name = |path: &PathBuf| path.file_name().unwrap().to_string_lossy().into_owned();
            let entries = files.iter().enumerate().map(|(i, path)| Entry { id: i as u32, name: name(path), size: 9 }).collect();
            let album = Album { store: Arc::new(Store::files(files)), entries, origin: Origin::Folder(folder.0.clone()), whole: true, is_book: false, right_to_left: false };
            Table::new(album, mode)
        }

        fn frame(&mut self) -> Option<Leave> {
            (self.state.time, self.state.dt) = (self.state.time + 0.03, 0.03);
            self.c.begin(Color::BLACK);
            let mut ui = Ui::begin(&self.c, DARK, &mut self.state);
            let leave = self.show.frame(&mut ui, Flight { shown: 1.0, cell: None }, false);
            ui.end();
            self.c.end(false).unwrap();
            leave
        }

        fn until(&mut self, what: impl Fn(&Show) -> bool) {
            let began = std::time::Instant::now();
            while !what(&self.show) {
                assert!(began.elapsed().as_secs() < 60, "it never came to that");
                self.frame();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }

        /// Until the zoom has come to rest.
        fn settle(&mut self) {
            (0..60).for_each(|_| _ = self.frame());
        }

        fn press(&mut self, code: VIRTUAL_KEY, ctrl: bool, shift: bool) -> Option<Leave> {
            self.state.input.keys.push(crate::ui::Key { code: code.0, ctrl, shift, alt: false, again: false });
            self.frame()
        }

        fn drag(&mut self, from: (f32, f32), to: (f32, f32)) {
            self.state.input.mouse = from;
            // Only what was under the mouse before can be held.
            self.frame();
            (self.state.input.pressed, self.state.input.down) = (true, true);
            self.frame();
            self.state.input.mouse = to;
            self.frame();
            (self.state.input.released, self.state.input.down) = (true, false);
            self.frame();
        }

        fn said(&self) -> Option<&str> {
            self.show.toast.says(self.state.time)
        }

        fn selected(&self) -> (u32, u32) {
            self.show.crop.as_ref().unwrap().session.pixels()
        }
    }

    /// The first picture moves, and is too large to be unpacked at once. The second one takes as long as somebody wants.
    struct Late {
        moving: Vec<u8>,
        is_there: std::sync::atomic::AtomicBool,
    }

    impl crate::loader::Source for Late {
        fn load(&self, picture: u32, _: Detail, _: Reach, stop: &Control) -> Option<crate::decode::Decoded> {
            if picture == 0 {
                return crate::decode::tests::decode_animation(&self.moving, 4 * 2 * 4 * 8);
            }
            while !self.is_there.load(Ordering::SeqCst) {
                if stop.is_cancelled() {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let _thread = ImagingThread::new();
            crate::decode::decode(&flag(4, 2), Detail::Full).ok()
        }
    }

    #[test]
    fn what_moves_goes_on_until_the_next_picture_is_there() {
        let _imaging = ImagingThread::new();
        let mut album = album("late");
        album.entries.truncate(2);
        let late = Arc::new(Late { moving: crate::decode::tests::long_gif(200), is_there: false.into() });
        let mut table = Table::new(album, PageMode::Single);
        table.show.pictures = Loader::new(late.clone(), 2, 64 << 20, Waker::none());
        // It is red at first, and with every frame another eighth of it gets green.
        let green = |table: &Table| {
            let data = table.c.read_pixels().unwrap().data;
            let count = |color: [u8; 3]| data.as_chunks::<4>().0.iter().filter(|pixel| pixel.iter().zip(color).all(|(own, color)| own.abs_diff(color) < 50)).count() as f64;
            let (red, green) = (count([0, 0, 255]), count([0, 255, 0]));
            green / (red + green).max(1.0)
        };
        let advance = |table: &mut Table| {
            let began = std::time::Instant::now();
            while green(table) < 0.3 {
                assert!(began.elapsed().as_secs() < 60, "it does not move");
                table.frame();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        advance(&mut table);

        let mut before = green(&table);
        let mut stays = |table: &mut Table, at: usize| {
            let now = green(table);
            assert!(table.show.at == at && table.show.held == [0] && now >= before, "{now} {before}");
            before = now;
        };
        for (key, at) in [(VK_RIGHT, 1), (VK_LEFT, 0), (VK_RIGHT, 1)] {
            table.press(key, false, false);
            stays(&mut table, at);
            for _ in 0..6 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                table.frame();
                stays(&mut table, at);
            }
        }
        // It gives way to the next one, and begins anew for whoever comes back to it.
        late.is_there.store(true, Ordering::SeqCst);
        table.until(|show| show.held == [1] && show.drawn.as_ref().is_some_and(|drawn| drawn.id == 1));
        assert_eq!((green(&table), table.show.moves_since), (0.0, table.show.changed_at));
        table.press(VK_LEFT, false, false);
        table.frame();
        assert!(table.show.held == [0] && green(&table) < 0.2);
        advance(&mut table);
        drop(table);
        crate::gfx::shutdown();
    }

    /// Red on the left, blue on the right.
    fn flag(width: u32, height: u32) -> Vec<u8> {
        let data = (0..width * height).flat_map(|i| if i % width * 2 < width { [0, 0, 255, 255] } else { [255, 0, 0, 255] }).collect();
        crate::gfx::png(&Pixels { width, height, data }).unwrap()
    }

    #[test]
    fn a_part_of_a_photo_becomes_a_new_file() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop");
        let original = flag(400, 200);
        let files = vec![folder.write("1.png", &original), folder.write("2.png", flag(300, 300))];
        let mut table = Table::of_files(&folder, files, PageMode::Single);
        // Nothing can be cut out of what is not there yet.
        table.show.command(&mut Ui::begin(&table.c, DARK, &mut table.state), command::CROP);
        assert!(table.show.crop.is_none() && table.said() == Some("사진을 아직 불러오는 중입니다"));
        table.until(|show| show.crop_problem().is_none());
        // Ctrl+C has a meaning of its own, and Shift+C has none.
        table.press(VK_C, false, true);
        assert!(table.show.crop.is_none() && table.show.task.is_none());

        // It is turned once, so that the red is above.
        table.press(VK_R, false, false);
        let zoom = table.show.camera.fit;
        table.press(VK_C, false, false);
        table.settle();
        assert_eq!(table.selected(), (160, 320));
        let picture = table.show.placed;
        // All of it is within reach.
        assert!(picture.y > HEAD && picture.bottom() < 700.0 - CROP_BAR && picture.h > 500.0, "{picture:?}");

        // Neither the wheel nor the arrows nor any other key lead away from it, and dragging moves nothing but the selection.
        for code in [VK_RIGHT, VK_SPACE, VK_END, VK_R, VK_B, VK_G, VK_F, VK_DELETE, VK_F5] {
            assert_eq!(table.press(code, false, false), None);
        }
        (table.state.input.wheel, table.state.input.right, table.state.input.middle, table.state.input.forward) = (3.0, true, true, true);
        assert_eq!(table.press(VK_W, true, false), None);
        assert!(table.show.at == 0 && table.show.menu.is_none() && table.show.deleting.is_none() && table.state.set_fullscreen.is_none() && table.show.slides.is_none());
        assert_eq!((table.show.mode == PageMode::Single, table.show.turn(0), table.selected()), (true, 1, (160, 320)));

        // The upper left quarter, which is all red.
        let at = |x: f32, y: f32| (picture.x + picture.w * x, picture.y + picture.h * y);
        table.drag((picture.x - 30.0, picture.y - 4.0), at(0.5, 0.25));
        assert_eq!((table.selected(), table.show.placed), ((100, 100), picture));
        table.press(VK_RETURN, false, false);
        assert!(table.state.set_fullscreen.is_none());
        table.until(|show| show.crop.is_none());
        let made = folder.0.join("1 자르기.png");
        assert_eq!(table.said(), Some("잘라 저장했습니다: 1 자르기.png"));
        let part = crate::decode::decode_exactly(&std::fs::read(&made).unwrap(), Detail::Full).unwrap().frames.swap_remove(0).0;
        assert_eq!((part.width, part.height), (100, 100));
        assert!(part.data.as_chunks::<4>().0.iter().all(|pixel| *pixel == [0, 0, 255, 255]));
        // The photo is what it was, and it is looked at as before.
        assert_eq!(std::fs::read(folder.0.join("1.png")).unwrap(), original);
        assert_eq!((std::fs::read_dir(&folder.0).unwrap().count(), table.show.changed, table.show.camera.fit), (3, true, zoom));
        assert_eq!(table.press(VK_RIGHT, false, false), None);
        assert_eq!(table.show.at, 1);
    }

    /// Pulls at the middle of the page, or beside it. Says whether the window comes along.
    #[track_caller]
    fn moves_window(table: &mut Table, from: (f32, f32)) -> bool {
        table.drag(from, (from.0 + 5.0, from.1 - 5.0));
        assert!(!std::mem::take(&mut table.state.move_window), "a click at {from:?}");
        table.drag(from, (from.0 - 40.0, from.1 - 30.0));
        std::mem::take(&mut table.state.move_window)
    }

    #[test]
    fn a_photo_moves_its_window_unless_it_can_be_moved_itself() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-pull");
        let files = vec![folder.write("1.png", flag(400, 200)), folder.write("2.png", flag(300, 300)), folder.write("3.png", "x")];
        let mut table = Table::of_files(&folder, files, PageMode::Single);
        let (middle, beside) = ((500.0, 350.0), (300.0, 120.0));
        table.until(|show| show.crop_problem().is_none());
        table.settle();
        assert!(moves_window(&mut table, middle) && moves_window(&mut table, beside));
        // A full screen stays where it is.
        table.state.fullscreen = true;
        assert!(!moves_window(&mut table, middle));
        table.state.fullscreen = false;

        // Larger than at first, but all of it can still be seen.
        table.show.zoom = Some(Zoom::In);
        table.settle();
        assert!(!table.show.camera.fit && moves_window(&mut table, middle));
        // From here on, the picture is what moves.
        while table.show.placed.w <= 1001.0 {
            table.show.zoom = Some(Zoom::In);
            table.settle();
        }
        let before = table.show.placed;
        assert!(!moves_window(&mut table, middle));
        assert!(table.show.placed.x < before.x - 30.0, "{before:?} {:?}", table.show.placed);
        table.show.zoom = Some(Zoom::Fit);
        table.settle();
        assert!(moves_window(&mut table, middle));

        // Two clicks still enlarge it, and a click at the side still turns the page. Pulling there does not.
        table.state.input.double = true;
        table.drag(middle, middle);
        assert!(!table.state.move_window);
        table.show.config.click_sides = true;
        table.show.zoom = Some(Zoom::Fit);
        table.settle();
        let side = (950.0, 350.0);
        table.drag(side, (910.0, 350.0));
        assert_eq!((std::mem::take(&mut table.state.move_window), table.show.at), (true, 0));
        table.drag(side, (947.0, 352.0));
        assert_eq!((table.state.move_window, table.show.at), (false, 1));
        // The small pictures and the tools at the lower edge are in front of it.
        table.until(|show| show.crop_problem().is_none() && show.film_shown);
        assert!(!moves_window(&mut table, (500.0, 700.0 - 40.0)));
        table.show.go(&mut Ui::begin(&table.c, DARK, &mut table.state), 1);

        // Menus come first. Pressing beside one only makes it go away. Whoever cuts something out pulls at that.
        table.show.open_menu(Rect::new(20.0, 80.0, 0.0, 0.0), false);
        table.drag((800.0, 300.0), (740.0, 280.0));
        assert!(!table.state.move_window);
        table.show.menu = None;
        table.until(|show| show.crop_problem().is_none());
        table.press(VK_C, false, false);
        table.settle();
        assert!(table.show.crop.is_some() && !moves_window(&mut table, middle) && !moves_window(&mut table, beside));
        table.press(VK_ESCAPE, false, false);
        table.settle();
        assert!(table.show.crop.is_none() && moves_window(&mut table, middle));

        // There is nothing to be seen of the last one, but a window around it all the same.
        table.show.go(&mut Ui::begin(&table.c, DARK, &mut table.state), 2);
        table.until(|show| show.pictures.is_broken(2));
        table.settle();
        assert!(moves_window(&mut table, beside));
    }

    #[test]
    fn a_book_moves_its_window_and_a_strip_only_if_nothing_is_left_to_scroll() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-pull-book");
        let middle = (500.0, 300.0);
        let files = vec![folder.write("1.png", flag(200, 300)), folder.write("2.png", flag(200, 300)), folder.write("3.png", flag(200, 300))];
        let mut table = Table::of_files(&folder, files.clone(), PageMode::Comic);
        table.until(|show| show.placed.w > 0.0 && show.crop_problem() != Some(tr("사진을 아직 불러오는 중입니다", "The picture is still loading")));
        table.settle();
        // The first movement is so small that it turns the page.
        assert!(moves_window(&mut table, middle));
        assert_eq!(table.show.at, 1);
        table.settle();
        table.drag(middle, (540.0, 300.0));
        assert_eq!((std::mem::take(&mut table.state.move_window), table.show.at), (true, 1));

        // Strips are pulled along as on a phone.
        let mut table = Table::of_files(&folder, files, PageMode::Strip);
        table.until(|show| (0..3).all(|id| show.sizes.contains_key(&id)));
        table.settle();
        table.drag(middle, (500.0, 250.0));
        assert_eq!((table.state.move_window, table.show.strip.offset), (false, 50.0));
        // Also at their upper end, where they cannot go any further.
        for _ in 0..2 {
            table.drag(middle, (500.0, 400.0));
            assert_eq!((table.state.move_window, table.show.strip.offset), (false, 0.0));
        }

        let low = vec![folder.write("low/1.png", flag(400, 100))];
        let mut table = Table::of_files(&folder, low, PageMode::Strip);
        table.until(|show| show.strip.at_start && show.strip.at_end);
        for way in [60.0, -60.0] {
            table.drag(middle, (500.0, 300.0 + way));
            assert_eq!((std::mem::take(&mut table.state.move_window), table.show.strip.offset), (true, 0.0));
        }
        assert!(moves_window(&mut table, middle));
        table.state.fullscreen = true;
        assert!(!moves_window(&mut table, middle));
    }
    #[test]
    fn escape_ends_only_the_cropping() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop-escape");
        let mut table = Table::of_files(&folder, vec![folder.write("1.jpg", crate::gfx::jpeg(&Pixels { width: 90, height: 60, data: vec![200; 90 * 60 * 4] }, 0.9).unwrap())], PageMode::Single);
        table.until(|show| show.crop_problem().is_none());
        // Somebody has enlarged it, and wants to go on from there.
        table.show.zoom = Some(Zoom::In);
        table.settle();
        let (target, fit) = (table.show.camera.target, table.show.camera.fit);
        table.press(VK_C, false, false);
        table.settle();
        assert!(table.show.camera.fit && table.show.crop.as_ref().unwrap().session.format == CropFormat::Jpg);
        assert_eq!(table.press(VK_ESCAPE, false, false), None);
        table.settle();
        assert!(table.show.crop.is_none());
        assert_eq!((table.show.camera.target, table.show.camera.fit), (target, fit));
        assert_eq!((std::fs::read_dir(&folder.0).unwrap().count(), table.show.changed), (1, false));
        // The next one is meant for the viewer.
        assert_eq!(table.press(VK_ESCAPE, false, false), Some(Leave::Back));
    }

    /// What goes wrong is said, and the selection is still there for another attempt.
    #[test]
    fn a_failure_loses_no_selection() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop-failure");
        let mut table = Table::of_files(&folder, vec![folder.write("1.png", flag(90, 60))], PageMode::Single);
        table.until(|show| show.crop_problem().is_none());
        table.press(VK_C, false, false);
        std::fs::remove_file(folder.0.join("1.png")).unwrap();
        table.press(VK_RETURN, false, false);
        table.until(|show| show.crop.as_ref().unwrap().task.is_none());
        assert_eq!((table.said(), table.selected()), (Some("사진을 읽지 못했습니다"), (72, 48)));
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 0);
    }

    #[test]
    fn a_picture_without_a_folder_asks_where_it_goes() {
        let _imaging = ImagingThread::new();
        let mut table = Table::new(Album::of_dropped("a.png".into(), Arc::new(flag(80, 40))), PageMode::Single);
        table.until(|show| show.crop_problem().is_none());
        table.press(VK_C, false, false);
        table.press(VK_RETURN, false, false);
        assert_eq!((table.state.later.len(), table.show.changed), (1, false));
        // Somebody closes the dialog, and has said everything with that.
        table.state.later.clear();
        table.until(|show| show.crop.as_ref().unwrap().task.is_none());
        assert_eq!((table.said(), table.selected()), (None, (64, 32)));
    }

    #[test]
    fn only_single_still_pictures_are_cut() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop-not");
        let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xFF\0\0\0\xFF\0".to_vec();
        (0..2).for_each(|_| gif.extend(b"\x21\xF9\x04\x04\x14\0\0\0\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0"));
        gif.push(0x3B);
        let files = [folder.write("1.png", flag(60, 90)), folder.write("2.gif", gif), folder.write("3.png", b"no picture at all")];
        let paper = folder.write("4.pdf", crate::pdf::tests::document(&[(200, 300)]));
        let of_pdf = Table::new(Album::of_pdf(&paper, Pdf::open(&paper, None, &mut None).unwrap()), PageMode::Single);
        let of = |file: usize, mode| Table::of_files(&folder, vec![files[file].clone()], mode);
        for (mut table, why, in_menu) in [
            (of(0, PageMode::Comic), "한 장씩 볼 때만 잘라 낼 수 있습니다", false),
            (of(0, PageMode::Strip), "한 장씩 볼 때만 잘라 낼 수 있습니다", false),
            (of(1, PageMode::Single), "움직이는 그림은 잘라 낼 수 없습니다", true),
            (of(2, PageMode::Single), "볼 수 없는 사진입니다", true),
            (of_pdf, "PDF는 잘라 낼 수 없습니다", false),
        ] {
            table.until(|show| show.crop_problem() == Some(why));
            table.press(VK_C, false, false);
            assert!(table.show.crop.is_none() && table.said() == Some(why), "{why}");
            table.show.open_menu(Rect::default(), false);
            assert_eq!(table.show.menu.take().unwrap().has(command::CROP), in_menu, "{why}");
        }
    }

    /// The preview, the size of the selection and the new file all say the same.
    #[test]
    fn a_picture_can_be_turned_and_mirrored_to_be_cut() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop-mirror");
        let original = flag(400, 200);
        let mut table = Table::of_files(&folder, vec![folder.write("1.png", &original)], PageMode::Single);
        table.until(|show| show.crop_problem().is_none());
        table.press(VK_C, false, false);
        table.settle();
        let push = |table: &mut Table, button: &str| {
            table.state.focus = Some(id(button));
            table.press(VK_SPACE, false, false);
            table.state.focus = None;
            table.settle();
        };
        // The color in the middle of each side: left, right, above and below.
        let seen = |table: &Table| {
            let (picture, pixels) = (table.show.placed, table.c.read_pixels().unwrap());
            [(0.3, 0.45), (0.7, 0.45), (0.45, 0.3), (0.45, 0.7)].map(|(x, y)| {
                let (x, y) = ((picture.x + picture.w * x) as u32, (picture.y + picture.h * y) as u32);
                let pixel = &pixels.data[((y * pixels.width + x) * 4) as usize..][..4];
                if pixel[2] > 200 && pixel[0] < 50 {
                    return 'r';
                } else if pixel[0] > 200 && pixel[2] < 50 {
                    return 'b';
                }
                // Says more than that it is another color.
                eprintln!("{pixel:?} at {x} {y} of {picture:?}, still loading: {}", table.show.pictures.is_loading());
                '?'
            })
        };
        assert_eq!((seen(&table), table.selected()), (['r', 'b', 'r', 'r'], (320, 160)));
        push(&mut table, "crop-mirror");
        assert_eq!((seen(&table), table.selected()), (['b', 'r', 'b', 'b'], (320, 160)));
        // To the right from there, so that the blue half is above. Changing above and below brings the red one there.
        push(&mut table, "crop-turn");
        assert_eq!((seen(&table)[2..].to_vec(), table.selected()), (vec!['b', 'r'], (160, 320)));
        assert!(table.show.placed.h > table.show.placed.w * 1.9);
        push(&mut table, "crop-turn-over");
        assert_eq!(seen(&table)[2..], ['r', 'b']);
        // The turn that somebody had before is still there after all of this, and only for this picture.
        assert_eq!((table.show.turn(0), table.show.turns.len()), (table.show.crop.as_ref().unwrap().session.pose().turn, 0));

        // A shape is chosen in the same way, and dragging keeps it.
        table.state.focus = Some(id("crop-aspect") ^ (10 + 2));
        table.press(VK_SPACE, false, false);
        table.state.focus = None;
        assert_eq!(table.show.crop.as_ref().unwrap().session.aspect(), Aspect::Ratio(1, 1));
        let picture = table.show.placed;
        table.drag((picture.x - 30.0, picture.y - 4.0), (picture.x + picture.w * 0.5, picture.y + 3.0));
        assert_eq!(table.selected(), (100, 100));
        table.press(VK_RETURN, false, false);
        table.until(|show| show.crop.is_none());
        let part = crate::decode::decode_exactly(&std::fs::read(folder.0.join("1 자르기.png")).unwrap(), Detail::Full).unwrap().frames.swap_remove(0).0;
        assert_eq!((part.width, part.height), (100, 100));
        assert!(part.data.as_chunks::<4>().0.iter().all(|pixel| *pixel == [0, 0, 255, 255]));
        // Everything lies as before.
        table.settle();
        assert_eq!((seen(&table), table.show.turn(0)), (['r', 'b', 'r', 'r'], 0));
        assert!(std::fs::read(folder.0.join("1.png")).unwrap() == original);
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_part_can_be_a_webp_file_if_ffmpeg_is_there() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop-webp");
        let mut table = Table::of_files(&folder, vec![folder.write("1.png", flag(100, 60))], PageMode::Single);
        table.until(|show| show.crop_problem().is_none());
        table.press(VK_C, false, false);
        table.until(|show| show.crop.as_ref().unwrap().finding.is_none());
        let has_tool = ffmpeg::find(None).is_some();
        assert_eq!(table.show.crop.as_ref().unwrap().tool.is_some(), has_tool);
        table.frame();
        table.state.focus = Some(id("crop-format") ^ (10 + 2));
        table.press(VK_SPACE, false, false);
        table.state.focus = None;
        assert_eq!(table.show.crop.as_ref().unwrap().session.format == CropFormat::Webp, has_tool);
        if has_tool {
            table.press(VK_RETURN, false, false);
            table.until(|show| show.crop.is_none());
            assert_eq!(table.said(), Some("잘라 저장했습니다: 1 자르기.webp"));
            assert_eq!(crate::decode::size_of(&std::fs::read(folder.0.join("1 자르기.webp")).unwrap()), Some((80, 48)));
        }
    }

    /// An AVIF file takes a while, and whoever does not want to wait for it does not get it later either.
    #[test]
    fn whoever_cancels_while_it_is_saved_gets_no_file() {
        let _imaging = ImagingThread::new();
        for cancels in [true, false] {
            let folder = crate::stream::tests::Folder::new("viewer-crop-cancel");
            // Stands in for ffmpeg: says that it has begun, and is only done when it may be. The last word is where the file goes.
            folder.write("tools/made.avif", b"\0\0\0\x0Cftypavif\0\0\0\x08meta\0\0\0\x08mdat");
            let slow = "@echo off\r\necho x > \"%~dp0began\"\r\n:wait\r\nif not exist \"%~dp0go\" (ping -n 1 127.0.0.1 >nul & goto wait)\r\nfor %%a in (%*) do set last=%%~a\r\ncopy /y \"%~dp0made.avif\" \"%last%\" >nul\r\n";
            let tool = folder.write("tools/ffmpeg.cmd", slow);
            let mut table = Table::of_files(&folder, vec![folder.write("1.png", flag(20, 10))], PageMode::Single);
            table.until(|show| show.crop_problem().is_none());
            table.press(VK_C, false, false);
            table.until(|show| show.crop.as_ref().unwrap().finding.is_none());
            let crop = table.show.crop.as_mut().unwrap();
            (crop.tool, crop.session.format) = (Some(tool), CropFormat::Avif);
            table.press(VK_RETURN, false, false);
            let began = folder.0.join("tools/began");
            table.until(|_| began.exists());
            if cancels {
                assert_eq!(table.press(VK_ESCAPE, false, false), None);
                assert!(table.show.crop.is_none() && table.show.task.is_some());
            }
            folder.write("tools/go", "x");
            table.until(|show| show.crop.is_none() && show.task.is_none());
            assert_eq!(table.said(), (!cancels).then_some("잘라 저장했습니다: 1 자르기.avif"));
            assert_eq!((folder.0.join("1 자르기.avif").exists(), std::fs::read_dir(&folder.0).unwrap().count()), (!cancels, 3 - cancels as usize));
        }
    }

    /// Cancelling while a cropped picture is being copied leaves the clipboard untouched and keeps no temporary file.
    #[test]
    fn whoever_cancels_while_it_is_copied_gets_no_clipboard_write() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let _imaging = ImagingThread::new();
        for cancels in [true, false] {
            let folder = crate::stream::tests::Folder::new("viewer-crop-copy-cancel");
            let mut table = Table::of_files(&folder, vec![folder.write("1.png", flag(20, 10))], PageMode::Single);
            table.until(|show| show.crop_problem().is_none());
            table.press(VK_C, false, false);
            table.until(|show| show.crop.as_ref().unwrap().finding.is_none());
            let (ready, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            let (calls, prepared, kept) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(std::sync::Mutex::new(None::<PathBuf>)),
                Arc::new(std::sync::Mutex::new(None::<PathBuf>)),
            );
            let (r1, r2, c1, p1, k1) = (ready.clone(), release.clone(), calls.clone(), prepared.clone(), kept.clone());
            table.show.crop.as_mut().unwrap().copy_hook = Some(Arc::new(move |pixels, format, name, stop| {
                let (r1, r2, c1, p1, k1) = (r1.clone(), r2.clone(), c1.clone(), p1.clone(), k1.clone());
                crop::copy_cropped_test(
                    None,
                    pixels,
                    format,
                    name,
                    stop,
                    move |path| {
                        assert!(path.exists());
                        *p1.lock().unwrap() = Some(path.to_path_buf());
                        r1.store(true, Ordering::Release);
                        while !r2.load(Ordering::Acquire) {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    },
                    move |path| {
                        c1.fetch_add(1, Ordering::SeqCst);
                        *k1.lock().unwrap() = Some(path);
                        Ok(())
                    },
                )
            }));
            table.press(VK_C, true, false);
            table.until(|_| ready.load(Ordering::Acquire));
            if cancels {
                assert_eq!(table.press(VK_ESCAPE, false, false), None);
                assert!(table.show.crop.is_none() && table.show.task.is_some());
            }
            release.store(true, Ordering::Release);
            table.until(|show| show.crop.is_none() && show.task.is_none());
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(!cancels));
            assert_eq!(table.said(), (!cancels).then_some("잘라 낸 사진을 복사했습니다"));
            let temp = prepared.lock().unwrap().take().expect("prepared temp file");
            let written = kept.lock().unwrap().take();
            if cancels {
                assert!(written.is_none() && !temp.exists() && !temp.parent().unwrap().exists());
            } else {
                let path = written.expect("committed path");
                assert_eq!(path, temp);
                assert!(path.exists());
                if let Some(root) = path.parent() {
                    let _ = std::fs::remove_dir_all(root);
                }
            }
        }
    }

    /// Whatever is shown can become a file of another format, wherever it comes from. Only pages of PDF files are no pictures.
    #[test]
    fn pictures_from_everywhere_can_be_converted() {
        use crate::convert::{convert_photos, tests::gif, PhotoFormat, PhotoPlan};
        use dz_engine::{create::Kind as Format, Archive, OpenOptions};
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-convert");
        let in_menu = |table: &mut Table| {
            table.show.open_menu(Rect::default(), false);
            let has_it = table.show.menu.take().unwrap().has(command::CONVERT);
            table.show.command(&mut Ui::begin(&table.c, DARK, &mut table.state), command::CONVERT);
            (has_it, table.show.leave.take() == Some(Leave::Convert), table.show.convert_problem())
        };

        let file = folder.write("1.png", flag(60, 40));
        let mut table = Table::of_files(&folder, vec![file.clone()], PageMode::Single);
        assert_eq!(in_menu(&mut table), (true, true, None));
        assert!(matches!(table.show.to_convert(), Some(ConvertInput::File(path)) if path == file));
        // In every way to look at it.
        table.show.mode = PageMode::Strip;
        assert_eq!(in_menu(&mut table), (true, true, None));

        // Next to the archive, without unpacking anything.
        let archive = folder.pack(&[folder.write("in/여름/바다.png", flag(60, 40)).parent().unwrap().to_path_buf()], "앨범.zip", Format::Zip, |_| {});
        let before = std::fs::read(&archive).unwrap();
        let info = Archive::open(&archive, &OpenOptions::default()).unwrap().info.clone();
        let picture = info.items.iter().find(|item| item.path.ends_with(".png")).unwrap().index;
        let entries = vec![Entry { id: picture, name: "여름/바다.png".into(), size: 9 }];
        let album = Album { store: Arc::new(Store::archive(info, None, &[picture])), entries, origin: Origin::Archive(archive.clone()), whole: true, is_book: false, right_to_left: false };
        let mut table = Table::new(album, PageMode::Single);
        assert_eq!(in_menu(&mut table), (true, true, None));
        let input = table.show.to_convert().unwrap();
        assert_eq!((input.name().as_str(), input.folder()), ("바다.png", folder.0.as_path()));
        let outcome = convert_photos(&[input], &PhotoPlan::new(PhotoFormat::Jpg), &Default::default());
        assert_eq!((outcome.converted, outcome.failed), (vec![folder.0.join("바다.jpg")], Vec::new()));
        assert!(std::fs::read(&archive).unwrap() == before);

        // It was never on a disk, so it goes to where everybody finds it.
        let mut table = Table::new(Album::of_dropped("웹.png".into(), Arc::new(flag(60, 40))), PageMode::Single);
        assert_eq!(in_menu(&mut table), (true, true, None));
        let input = table.show.to_convert().unwrap();
        assert_eq!((input.name(), Some(input.folder().to_path_buf())), ("웹.png".into(), shell::desktop()));

        // What moves is converted by somebody else, who needs a file.
        let mut table = Table::of_files(&folder, vec![folder.write("2.gif", gif(2))], PageMode::Single);
        table.until(|show| show.drawn.as_ref().is_some_and(|drawn| drawn.moves));
        assert_eq!(in_menu(&mut table), (true, true, None));
        let mut table = Table::new(Album::of_dropped("a.gif".into(), Arc::new(gif(2))), PageMode::Single);
        table.until(|show| show.drawn.as_ref().is_some_and(|drawn| drawn.moves));
        let why = "움직이는 그림은 파일로 저장한 뒤에 변환할 수 있습니다";
        assert_eq!(in_menu(&mut table), (true, false, Some(why)));
        assert!(table.said() == Some(why) && table.show.to_convert().is_none());

        let mut table = Table::of_files(&folder, vec![folder.write("3.png", "no picture at all")], PageMode::Single);
        table.until(|show| show.convert_problem().is_some());
        assert_eq!(in_menu(&mut table), (true, false, Some("볼 수 없는 사진입니다")));
        let paper = folder.write("4.pdf", crate::pdf::tests::document(&[(200, 300)]));
        let mut table = Table::new(Album::of_pdf(&paper, Pdf::open(&paper, None, &mut None).unwrap()), PageMode::Single);
        assert_eq!(in_menu(&mut table), (false, false, Some("PDF는 변환할 수 없습니다")));
        assert!(table.show.to_convert().is_none());
    }

    /// Everything around the selection is darker than it was, and nothing within it.
    #[test]
    fn a_selection_can_be_seen() {
        let _imaging = ImagingThread::new();
        let folder = crate::stream::tests::Folder::new("viewer-crop-look");
        let gray = crate::gfx::png(&Pixels { width: 800, height: 600, data: [128, 128, 128, 255].repeat(800 * 600) }).unwrap();
        let mut table = Table::of_files(&folder, vec![folder.write("1.png", gray)], PageMode::Single);
        table.until(|show| show.crop_problem().is_none());
        table.press(VK_C, false, false);
        table.settle();
        let picture = table.show.placed;
        let pixels = table.c.read_pixels().unwrap();
        let shade = |x: f32, y: f32| {
            let (x, y) = ((picture.x + picture.w * x) as u32, (picture.y + picture.h * y) as u32);
            pixels.data[((y * pixels.width + x) * 4) as usize]
        };
        assert_eq!([(0.2, 0.2), (0.45, 0.55), (0.8, 0.8)].map(|(x, y)| shade(x, y)), [128; 3]);
        for (x, y) in [(0.5, 0.03), (0.5, 0.97), (0.03, 0.5), (0.97, 0.5), (0.03, 0.97)] {
            assert!((48..60).contains(&shade(x, y)), "{x} {y}: {}", shade(x, y));
        }
        // One of the thirds.
        let third = picture.x + picture.w * (0.1 + 0.8 / 3.0);
        let line = (third as u32 - 2..third as u32 + 3).map(|x| pixels.data[(((picture.cy() + 40.0) as u32 * pixels.width + x) * 4) as usize]);
        assert!(line.max().is_some_and(|line| (150..170).contains(&line)));
        // Another picture has come in the meantime.
        with_ui(|ui| table.show.forget(ui, 0));
        table.frame();
        assert!(table.show.crop.is_none());
        // Neither a small nor a very small window is a problem.
        for (w, h) in [(420.0, 300.0), (120.0, 90.0)] {
            let mut table = Table::of_files(&folder, vec![folder.0.join("1.png")], PageMode::Single);
            table.c = Canvas::offscreen(w, h, 1.5).unwrap();
            table.until(|show| show.crop_problem().is_none());
            table.press(VK_C, false, false);
            table.settle();
            assert!(table.show.crop.is_some() && table.show.placed.w > 0.0);
        }
    }

    #[test]
    fn books_have_controls_of_their_own() {
        let config = Config { controls: Controls::Always, comic_controls: Controls::Near, ..Config::default() };
        let mut show = photos(&config);
        assert_eq!(show.controls(), Controls::Always);
        show.mode = PageMode::Comic;
        assert_eq!(show.controls(), Controls::Near);
        // Photos that always lie next to each other are still photos.
        show.config.photos = PageMode::Comic;
        assert_eq!(show.controls(), Controls::Always);
    }
}
