//! The listing page: a folder on disk or an archive, as a list or as a gallery.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dz_engine::extract::{preview, Layout};
use dz_engine::lang::{many, tr, Text};
use dz_engine::trf;
use dz_engine::util::{self, format_count, format_size, free_space};
use dz_engine::{ArchiveInfo, Item};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::{crumb_row, slim_title_bar, title_bar, Common, Go, Step, Then, BAR, SLIM};
use crate::archivesearch::{ArchiveSearch, Kept};
use crate::columns::{self, is_hidden, own_columns, Resizing};
use crate::comic;
use crate::command::{self, ConvertKind, Facts, Where};
use crate::config::{self, Config, Design, NewFolder, ViewMode};
use crate::content::{Column, Content, Totals};
use crate::convertform::ConvertForm;
use crate::edit::Edit;
use crate::epub::is_book_file;
use crate::factsview::Copied;
use crate::forms::{Dialog, ExtractForm};
use crate::gfx::{Align, Color, Font, Rect};
use crate::icons::chip;
use crate::infoform::InfoForm;
use crate::job::{extract_options, ExtractRequest, Request};
use crate::loader::{Detail, Loader, Preview};
use crate::marquee::{self, Marquee, Patch};
use crate::media;
use crate::paper::opens_here;
use crate::place::{Bundle, Place};
use crate::player::plays_here;
use crate::renameform::RenameForm;
use crate::shell;
use crate::stills;
use crate::store::affordable;
use crate::stream;
use crate::task::Task;
use crate::theme::{icon, Theme, BODY, SMALL, SMALL_STRONG, TITLE};
use crate::toolbar::{self, Hit};
use crate::tree::{kind_of, kind_of_file, Kind};
use crate::ui::{id, Cursor, Id, Key, Look, Menu, MenuItem, MenuResult, Ui};
use crate::viewer::{Album, Begin, Origin};
use crate::window::Waker;

const HEAD: f32 = 58.0;
const FOOT: f32 = 68.0;
const ROW: f32 = 36.0;
const LABEL: f32 = 26.0;
const GAP: f32 = 12.0;

// The classic design has its bars above each other, below the title.
pub const TOOLS: f32 = 40.0;
pub const ADDRESS: f32 = 32.0;
/// Rows of the list, the headings above them and the line at the lower edge.
pub const LINE: f32 = 26.0;
/// Room for the scroll bar.
const BAR_WIDTH: f32 = 14.0;

/// Even cells in one or more columns.
#[derive(Clone, Copy, Default, Debug)]
struct Grid {
    columns: usize,
    w: f32,
    h: f32,
    gap: f32,
    pad: f32,
}

impl Grid {
    fn list(width: f32) -> Grid {
        Grid { columns: 1, w: width - 12.0, h: ROW, gap: 0.0, pad: 6.0 }
    }

    fn classic(width: f32) -> Grid {
        Grid { columns: 1, w: width, h: LINE, gap: 0.0, pad: 0.0 }
    }

    fn gallery(width: f32, tile: f32) -> Grid {
        const PAD: f32 = 16.0;
        let room = width - 2.0 * PAD;
        let columns = ((room + GAP) / (tile + GAP)).floor().max(1.0);
        // The tiles grow a little to fill the whole width.
        let w = (room + GAP) / columns - GAP;
        Grid { columns: columns as usize, w, h: w + LABEL, gap: GAP, pad: PAD }
    }

    /// Relative to the beginning of the content.
    fn cell(&self, i: usize) -> Rect {
        // Until something has been drawn there are no columns, but keys may ask already.
        let columns = self.columns.max(1);
        let (row, column) = (i / columns, i % columns);
        Rect::new(self.pad + column as f32 * (self.w + self.gap), self.pad + row as f32 * (self.h + self.gap), self.w, self.h)
    }

    fn height(&self, count: usize) -> f32 {
        count.div_ceil(self.columns.max(1)) as f32 * (self.h + self.gap) - self.gap + 2.0 * self.pad
    }

    fn visible(&self, offset: f32, height: f32, count: usize) -> std::ops::Range<usize> {
        let step = self.h + self.gap;
        let first = ((offset - self.pad) / step).floor().max(0.0) as usize * self.columns;
        let last = ((offset + height - self.pad) / step).ceil().max(0.0) as usize * self.columns;
        first.min(count)..last.min(count)
    }

    /// The cells that a box in the content touches. There may be nothing in the last ones.
    fn touched(&self, area: Rect, count: usize) -> Patch {
        let along = |low: f32, high: f32, size: f32, count: usize| {
            let step = size + self.gap;
            let first = ((low - self.pad) / step).floor();
            // It may begin in the gap behind that one.
            let first = if low - self.pad >= first * step + size { first + 1.0 } else { first };
            let first = (first.max(0.0) as usize).min(count);
            let end = ((high - self.pad) / step).floor() + 1.0;
            first..(end.max(0.0) as usize).clamp(first, count)
        };
        let columns = self.columns.max(1);
        Patch { rows: along(area.y, area.bottom(), self.h, count.div_ceil(columns)), columns: along(area.x, area.right(), self.w, columns) }
    }
}

/// Holds on to a row while everything around it gets another size, because the design changes.
#[derive(Clone, Copy, Debug)]
pub struct Anchor {
    row: usize,
    /// How far it is from the upper edge. Negative if it is not all there.
    above: f32,
    grid: Grid,
    design: Design,
}

impl Anchor {
    /// How far to scroll in another grid. As many rows as before stay above it, as long as it can still be seen then.
    fn offset(&self, grid: &Grid, height: f32) -> f32 {
        let above = self.above * (grid.h + grid.gap) / (self.grid.h + self.grid.gap).max(1.0);
        let lowest = (height - grid.h - 2.0 * grid.pad).max(0.0);
        (grid.cell(self.row).y - grid.pad - above.min(lowest)).max(0.0)
    }
}

/// What extracting the whole archive leads to.
struct Forecast {
    output: PathBuf,
    is_file: bool,
    /// Name of the folder that everything goes to, if there is one.
    place: Option<String>,
    free: Option<u64>,
}

/// What it takes to watch a film out of an archive.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Effort {
    /// Nothing. It lies in there as it is.
    Nothing,
    /// Nothing any more. All of the archive had to be unpacked to see what is in there.
    Done,
    /// It is unpacked while it is running, and stays in memory.
    Memory,
    /// The same, but it is too large for that, so it goes into a file for a while.
    Disk,
}

impl Effort {
    /// With this much room in memory.
    fn of(film: &Item, info: &ArchiveInfo, room: u64) -> Effort {
        match info.seems_raw(film) {
            true if info.format == info.handler_name() => Effort::Nothing,
            true => Effort::Done,
            false if film.size.is_some_and(|size| size > room) => Effort::Disk,
            false => Effort::Memory,
        }
    }

    fn is_at_once(self) -> bool {
        matches!(self, Effort::Nothing | Effort::Done)
    }

    fn words(self) -> Text {
        if self.is_at_once() { Text("바로 재생", "Play now") } else { Text("풀면서 재생", "Extract and play") }
    }

    fn label(self) -> &'static str {
        self.words().get()
    }

    fn tone(self, theme: &Theme) -> Color {
        if self.is_at_once() { theme.accent } else { theme.warn }
    }

    fn reason(self) -> &'static str {
        match self {
            Effort::Nothing => tr("압축하지 않고 담은 파일입니다\n풀지 않고 바로 재생합니다", "This file is stored without compression\nIt plays at once without extracting"),
            Effort::Done => tr("압축파일을 열 때 이미 풀어 둔 파일입니다\n더 풀지 않고 바로 재생합니다", "This file was already extracted when the archive was opened\nIt plays at once"),
            Effort::Memory => tr("풀어야 재생할 수 있는 파일입니다\n메모리에 풀면서 재생합니다", "This file has to be extracted\nIt is extracted to memory while it plays"),
            Effort::Disk => tr("풀어야 재생할 수 있는 파일입니다\n메모리에 두기에는 커서, 디스크에 잠시 풀면서 재생합니다", "This file has to be extracted\nIt is too large for memory, so it is extracted to disk for a while as it plays"),
        }
    }
}

/// How far a thumbnail has come.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Arrival {
    /// Its place has been empty since this time, and still was in the frame with this number.
    Awaited(f64, u64),
    /// Somebody has seen that it was not there, so it comes gently, from this time on.
    Fading(f64),
    /// Once it has been shown, it is simply there, however often the list is scrolled back and forth.
    There,
}

impl Arrival {
    /// What becomes of it in the next frame, and how much of the picture can be seen then.
    fn next(before: Option<Arrival>, has_come: bool, now: f64, frame: u64) -> (Arrival, f32) {
        /// Nobody notices an empty place that is filled sooner.
        const NOTICED: f64 = 0.1;
        const SECONDS: f64 = 0.08;
        match (before, has_come) {
            (Some(Arrival::Awaited(since, last)), false) if last + 1 >= frame => (Arrival::Awaited(since, frame), 0.0),
            (Some(Arrival::There | Arrival::Fading(_)), false) => (Arrival::There, 0.0),
            (_, false) => (Arrival::Awaited(now, frame), 0.0),
            (Some(Arrival::Awaited(since, last)), true) if last + 1 >= frame && now - since > NOTICED => (Arrival::Fading(now), 0.0),
            (Some(Arrival::Fading(since)), true) if now - since < SECONDS => (Arrival::Fading(since), ((now - since) / SECONDS) as f32),
            (_, true) => (Arrival::There, 1.0),
        }
    }
}

/// What to come back to later.
#[derive(Clone, Default)]
pub struct Memory {
    pub scroll: f32,
    pub selected: Vec<String>,
    pub gallery: Option<bool>,
    /// Scrolls to what is selected instead.
    pub find: bool,
    /// Takes the place of `scroll` if the design is another one by then.
    pub anchor: Option<Anchor>,
    /// A search in the archives of the folder.
    pub kept: Option<Kept>,
}

pub struct Shelf {
    pub place: Place,
    pub content: Content,
    waker: Waker,
    crumbs: Vec<(String, Step)>,
    thumbs: Option<Loader>,
    /// How the thumbnails of this folder have come, by entry.
    arrivals: HashMap<u32, Arrival>,
    /// Counts the frames of this page.
    frames: u64,
    /// Something else covers all of it, so no thumbnails are made.
    rests: bool,
    /// First picture of folders.
    covers: HashMap<u32, Option<u32>>,
    /// How much of every book was read, whether it is here or not.
    progress: HashMap<u64, u8>,
    search: Edit,
    /// Looks into the archives as well, if this is a folder on disk.
    in_archives: Option<ArchiveSearch>,
    menu: Option<Menu>,
    /// Chosen for this folder; otherwise it depends on what is inside.
    gallery: Option<bool>,
    grid: Grid,
    page: usize,
    /// Where the rows are.
    view: Rect,
    /// Columns of the classic design, by their place in a row.
    columns: Vec<(Column, Rect)>,
    /// The one that somebody is making wider or narrower.
    resizing: Option<Resizing>,
    /// Where the content begins, which is outside of `view` once it is scrolled.
    origin: (f32, f32),
    /// The box that somebody draws to select what is in it.
    marquee: Option<Marquee>,
    /// The design of the last frame of this folder, and what to hold on to when it changes.
    design: Option<Design>,
    anchor: Option<Anchor>,
    /// The button of the toolbar that a menu belongs to.
    below: Rect,
    /// Row and mouse position where the button went down.
    pressed: Option<(usize, (f32, f32))>,
    /// Pictures on the screen, with the corner radius of their thumbnails.
    cells: Vec<(u32, Rect, f32)>,
    /// New for every folder that is shown.
    key: Id,
    /// Slides in, as opposed to having been there all along.
    slides: bool,
    /// 1 when going deeper, -1 when coming back.
    direction: f32,
    show_cursor: bool,
    /// Scroll to the cursor as soon as the layout is known; true jumps there.
    goal: Option<bool>,
    /// The archive is being replaced, so do not read from it.
    released: bool,
    /// All films of an archive in their order. Those of a folder on disk are in its rows already.
    films: Vec<u32>,
    /// The same for music.
    songs: Vec<u32>,
    /// Whether there is any picture in the archive. Looking for one takes a while in large archives.
    has_pictures: bool,
    /// The film that the button at the bottom speaks of, for this version of the content.
    first: Cell<Option<(u64, Option<u32>)>>,
    /// When the free memory was looked at, and how much there was.
    free: Option<(f64, u64)>,
    forecast: Option<Result<Forecast, Task<Forecast>>>,
}

/// How names in old ZIP files may be encoded.
const ENCODINGS: [(Option<u32>, Text); 6] = [
    (None, Text("자동으로 알아내기", "Detect automatically")),
    (Some(949), Text("한국어", "Korean")),
    (Some(932), Text("일본어", "Japanese")),
    (Some(936), Text("중국어 간체", "Chinese (Simplified)")),
    (Some(950), Text("중국어 번체", "Chinese (Traditional)")),
    (Some(65001), Text::same("UTF-8")),
];

pub fn encoding(code_page: u32) -> Option<&'static str> {
    ENCODINGS.iter().find(|(own, _)| *own == Some(code_page)).map(|(_, name)| name.get())
}

/// Search field; it has the keyboard whenever nothing else does.
fn search_id() -> Id {
    id("search")
}

/// Button at the end of the path in the classic design. The keyboard goes there instead of into the path, which cannot be typed.
const COPY_PATH: &str = "copy-path";

impl Shelf {
    pub fn new(place: Place, folder: u32, waker: Waker) -> Shelf {
        let content = Content::new(place.tree().clone(), folder).with_info(info(&place));
        let forecast = forecast(&place, waker);
        let (films, songs) = films_and_songs(&place);
        let has_pictures = place.tree().cover(0).is_some();
        let mut shelf = Shelf {
            place,
            content,
            waker,
            crumbs: Vec::new(),
            thumbs: None,
            arrivals: HashMap::new(),
            frames: 0,
            rests: false,
            covers: HashMap::new(),
            progress: config::progress(),
            search: Edit::quiet(),
            in_archives: None,
            menu: None,
            gallery: None,
            grid: Grid::default(),
            page: 1,
            view: Rect::default(),
            columns: Vec::new(),
            resizing: None,
            origin: (0.0, 0.0),
            marquee: None,
            design: None,
            anchor: None,
            below: Rect::default(),
            pressed: None,
            cells: Vec::new(),
            key: 0,
            slides: true,
            direction: 1.0,
            show_cursor: false,
            goal: None,
            released: false,
            films,
            songs,
            has_pictures,
            first: Cell::new(None),
            free: None,
            forecast,
        };
        shelf.arrived();
        shelf
    }

    /// Shows another folder of the same archive.
    pub fn enter(&mut self, folder: u32) {
        let deeper = |mut at: u32| loop {
            if at == self.content.folder {
                return true;
            }
            if at == 0 {
                return false;
            }
            at = self.content.tree.get(at).parent;
        };
        self.direction = if deeper(folder) { 1.0 } else { -1.0 };
        self.content.enter(folder);
        self.search.set("");
        self.search.quiet = true;
        self.gallery = None;
        self.arrived();
    }

    pub fn came_back(&mut self) {
        self.direction = -1.0;
    }

    fn arrived(&mut self) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.key = id(("shelf", COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        self.slides = true;
        self.arrivals.clear();
        self.goal = None;
        self.design = None;
        self.anchor = None;
        self.pressed = None;
        self.marquee = None;
        self.menu = None;
        self.cells.clear();
        self.crumbs = self.way();
        self.in_archives = ArchiveSearch::of(&self.place, self.waker);
    }

    /// Continues with a newer version of the same place, as if nothing had happened.
    pub fn refresh(&mut self, place: Place, folder: u32) {
        let (old, tree) = (self.content.tree.clone(), place.tree().clone());
        if let Some(thumbs) = self.thumbs.take() {
            // Files may have other numbers now. Those that are still the same keep their thumbnails.
            let pictures = |t: &crate::tree::Tree| -> Vec<u32> { (1..t.nodes.len() as u32).filter(|n| t.get(*n).kind == Kind::Image).collect() };
            let now: HashMap<String, u32> = pictures(&tree).into_iter().map(|n| (tree.path(n), n)).collect();
            let ids: HashMap<u32, u32> = pictures(&old)
                .into_iter()
                .filter_map(|n| {
                    let (before, after) = (old.get(n), *now.get(&old.path(n))?);
                    let same = before.size == tree.get(after).size && before.modified == tree.get(after).modified;
                    self.place.picture_id(n).zip(place.picture_id(after)).filter(|_| same)
                })
                .collect();
            let mut fresh = loader(&place, self.waker);
            fresh.adopt(thumbs, |id| ids.get(&id).copied());
            self.thumbs = Some(fresh);
        }
        self.arrivals.clear();
        self.rests = false;
        (self.films, self.songs) = films_and_songs(&place);
        self.has_pictures = tree.cover(0).is_some();
        self.first.set(None);
        self.content.renew(tree, info(&place), folder);
        self.forecast = forecast(&place, self.waker);
        self.place = place;
        self.in_archives.iter_mut().for_each(ArchiveSearch::renew);
        self.released = false;
        self.covers.clear();
        self.pressed = None;
        self.marquee = None;
        self.menu = None;
        self.cells.clear();
        self.crumbs = self.way();
    }

    fn way(&self) -> Vec<(String, Step)> {
        let on_disk = |way: &[(String, PathBuf)]| way.iter().map(|(n, p)| (n.clone(), Step::Path(p.clone()))).collect::<Vec<_>>();
        let mut crumbs = vec![(String::new(), Step::Home)];
        match &self.place {
            Place::Folder(folder) => crumbs.extend(on_disk(&folder.way)),
            Place::Archive(bundle) => {
                let mut chain = vec![bundle.clone()];
                while let Some(inside) = chain.last().and_then(|b| b.inside.clone()) {
                    chain.push(inside.outer.clone());
                }
                chain.reverse();
                crumbs.extend(on_disk(&chain[0].way));
                let own = chain.pop();
                for (i, b) in chain.iter().enumerate() {
                    crumbs.push((b.info.file_name(), Step::Place(Place::Archive(b.clone()), 0)));
                    // Intermediate directories inside `b` leading to the next nested archive.
                    let next = chain.get(i + 1).or(own.as_ref());
                    if let Some(member) = next.and_then(|n| n.inside.as_ref()).map(|ins| ins.member.as_str()) {
                        let mut parts: Vec<&str> = member.split('/').filter(|p| !p.is_empty()).collect();
                        if !parts.is_empty() {
                            parts.pop();
                        }
                        let mut at = 0u32;
                        for part in parts {
                            if let Some(child) = b.tree.get(at).children.iter().copied().find(|c| b.tree.get(*c).is_dir() && b.tree.get(*c).name == part) {
                                at = child;
                                crumbs.push((part.to_string(), Step::Place(Place::Archive(b.clone()), at)));
                            }
                        }
                    }
                }
                crumbs.extend(own.map(|b| (b.info.file_name(), Step::Inside(0))));
                let mut folders = Vec::new();
                let mut at = self.content.folder;
                while at != 0 {
                    folders.push((bundle.tree.get(at).name.clone(), Step::Inside(at)));
                    at = bundle.tree.get(at).parent;
                }
                crumbs.extend(folders.into_iter().rev());
            }
        }
        crumbs
    }

    pub fn memory(&self, ui: &Ui) -> Memory {
        let selected = self.content.chosen.iter().map(|n| self.content.tree.get(*n).name.clone()).collect();
        let anchor = self.design.and_then(|design| self.hold(ui, design));
        let kept = self.in_archives.as_ref().and_then(|search| search.keep(ui));
        Memory { scroll: ui.scroll_offset(self.key), selected, gallery: self.gallery, find: false, anchor, kept }
    }

    /// Where the list is at the moment, by the row that somebody looks at: the one with the keyboard, or else the first one.
    fn hold(&self, ui: &Ui, design: Design) -> Option<Anchor> {
        let (grid, height) = (self.grid, self.view.h);
        let last = self.content.rows.len().checked_sub(1).filter(|_| grid.columns > 0)?;
        let offset = ui.scroll_offset(self.key);
        let is_seen = |row: &usize| grid.cell(*row).y >= offset && grid.cell(*row).bottom() <= offset + height;
        let row = self.content.cursor.filter(is_seen).unwrap_or(grid.visible(offset, height, last + 1).start.min(last));
        Some(Anchor { row, above: grid.cell(row).y - grid.pad - offset, grid, design })
    }

    /// Notices that the design is another one than before, so that the same rows stay in sight.
    fn follow(&mut self, ui: &mut Ui, design: Design) {
        self.anchor = match self.design.replace(design) {
            Some(before) if before != design => self.hold(ui, before),
            Some(_) => return,
            None => self.anchor.filter(|anchor| anchor.design != design),
        };
        if design == Design::Classic || !self.content.column.is_extra() {
            return;
        }
        // All rows are somewhere else now. Only the one with the keyboard is worth following.
        self.content.drop_extra_order();
        match (self.content.cursor, &mut self.anchor) {
            (Some(cursor), anchor) => {
                if let Some(anchor) = anchor {
                    anchor.row = cursor;
                }
                self.goal = Some(true);
            }
            (None, anchor) => {
                *anchor = None;
                ui.scroll_to(self.key, 0.0);
            }
        }
    }

    pub fn restore(&mut self, ui: &mut Ui, memory: &Memory) {
        self.gallery = memory.gallery;
        self.content.select_names(&memory.selected);
        ui.scroll_to(self.key, memory.scroll);
        self.anchor = memory.anchor;
        self.goal = memory.find.then_some(true);
        if let Some((search, kept)) = self.in_archives.as_mut().zip(memory.kept.as_ref()) {
            self.search.set(&kept.query);
            self.content.search(&kept.query);
            search.restore(ui, kept);
        }
    }

    /// Selects entries by name, e.g. ones that have just appeared.
    pub fn point_out(&mut self, names: &[String]) {
        self.content.select_names(names);
        self.goal = Some(false);
    }

    /// Selects an entry and makes sure that it is visible.
    pub fn reveal(&mut self, node: u32) {
        self.content.select(&[node]);
        self.goal = Some(true);
    }

    /// Selects an entry only if it is in the current view (e.g. matches the active search filter).
    pub fn reveal_if_shown(&mut self, node: u32) {
        if self.content.position(node).is_some() {
            self.reveal(node);
        } else {
            self.content.clear();
        }
    }

    /// Settings have changed, and maybe where things are extracted to.
    pub fn look_ahead(&mut self) {
        self.forecast = forecast(&self.place, self.waker);
    }

    /// Something may have been read since the last time.
    pub fn look_up_progress(&mut self) {
        self.progress = config::progress();
    }

    /// How much of this has been read, in percent. Nothing is opened for it, so it goes by what is in the list.
    fn percent_read(&self, node: u32) -> Option<u8> {
        if self.progress.is_empty() {
            return None;
        }
        let node = self.content.tree.get(node);
        let key = match (&self.place, node.kind) {
            (_, Kind::Archive | Kind::Book | Kind::Paper) => comic::key_of_file(&node.name, node.size?),
            (Place::Folder(folder), Kind::Folder) => comic::key_of_folder(&folder.path.join(&node.name)),
            _ => return None,
        };
        self.progress.get(&key).copied()
    }

    /// Shows thumbnails instead of the list.
    pub fn show_pictures(&mut self) {
        self.gallery = Some(true);
    }

    /// No sliding in: something else covers the page at the moment.
    pub fn appear_at_once(&mut self) {
        self.slides = false;
    }

    fn scroll_to_goal(&mut self, ui: &mut Ui) {
        let Some(at_once) = self.goal.take() else { return };
        let Some(cursor) = self.content.cursor else { return };
        let height = self.page as f32;
        let cell = self.grid.cell(cursor);
        ui.scroll_into_view(self.key, height, (cell.y - self.grid.pad).max(0.0), cell.bottom() + self.grid.pad);
        if at_once {
            let target = ui.scroll_offset(self.key);
            ui.scroll_to(self.key, target);
        }
    }

    /// Entry that stands for a picture of the viewer, in whatever folder it is.
    pub fn node_of(&self, album: &Album, picture: u32) -> Option<u32> {
        let mut nodes = 1..self.content.tree.nodes.len() as u32;
        if Arc::ptr_eq(self.place.store(), &album.store) {
            return nodes.find(|n| self.place.picture_id(*n) == Some(picture));
        }
        // The same folder, but read at another time.
        let (Place::Folder(folder), Origin::Folder(origin)) = (&self.place, &album.origin) else { return None };
        let entry = album.entries.iter().find(|e| e.id == picture).filter(|_| folder.path == *origin)?;
        nodes.find(|n| self.content.tree.get(*n).name == entry.name)
    }

    /// Place and corner radius of a thumbnail in the last frame.
    pub fn cell_of(&self, node: u32) -> Option<(Rect, f32)> {
        self.cells.iter().find(|(n, ..)| *n == node).map(|(_, rect, radius)| (*rect, *radius))
    }

    /// Small version of a picture to begin with.
    pub fn preview_of(&mut self, node: u32) -> Option<Preview> {
        let picture = self.place.picture_id(node)?;
        self.thumbs.as_mut()?.small(picture)?.preview()
    }

    /// The middle of one of the pictures that can be seen. For drawing samples.
    #[cfg(debug_assertions)]
    pub fn middle_of_tile(&self, number: usize) -> Option<(f32, f32)> {
        self.cells.get(number).map(|(_, rect, _)| (rect.cx(), rect.cy()))
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        self.thumbs.as_ref().is_some_and(Loader::is_loading) || matches!(self.forecast, Some(Err(_))) || self.in_archives.as_ref().is_some_and(ArchiveSearch::is_busy)
    }

    /// Lets go of an archive that is about to be replaced, until the new version is there.
    pub fn release(&mut self) {
        self.released = true;
        if let Some(thumbs) = &self.thumbs {
            thumbs.want(std::iter::empty());
        }
        self.place.store().release();
    }

    /// To be called instead of [`Shelf::frame`] while something else covers all of it.
    pub fn rest(&mut self) {
        if !std::mem::replace(&mut self.rests, true) {
            if let Some(thumbs) = &mut self.thumbs {
                // Those that were seen last stay, because they are what one comes back to.
                thumbs.pause(room_for_thumbs() / 4);
            }
        }
    }

    fn bundle(&self) -> Option<&Bundle> {
        match &self.place {
            Place::Archive(bundle) => Some(bundle),
            Place::Folder(_) => None,
        }
    }

    fn is_gallery(&self, config: &Config) -> bool {
        self.gallery.unwrap_or(match config.view {
            // The classic design shows a list until somebody wants something else.
            ViewMode::Auto => config.design == Design::Default && self.content.all.is_album() && self.bundle().is_none_or(|b| b.has_quick_pictures() && !b.is_locked()),
            ViewMode::List => false,
            ViewMode::Gallery => true,
        })
    }

    // ---- drawing ----

    pub fn frame(&mut self, ui: &mut Ui, common: &mut Common) -> Option<Go> {
        let mut go = None;
        self.rests = false;
        self.frames += 1;
        if let Some(Err(task)) = &self.forecast {
            match task.poll() {
                Some(Ok(forecast)) => self.forecast = Some(Ok(forecast)),
                Some(Err(_)) => self.forecast = None,
                None => {}
            }
        }
        let blocked = ui.is_blocked();
        ui.block(blocked || self.menu.is_some());
        if ui.s.focus.is_none() && !ui.is_blocked() {
            ui.s.focus = Some(search_id());
        }
        self.follow(ui, common.config.design);
        let gallery = self.is_gallery(&common.config);
        if !ui.is_blocked() {
            self.keys(ui, &common.config, &mut go);
        }
        if common.config.design == Design::Classic {
            self.classic(ui, common, gallery, &mut go);
        } else {
            self.cards(ui, common, gallery, &mut go);
        }
        ui.block(blocked);
        self.menus(ui, common, &mut go);
        go
    }

    /// The default design.
    fn cards(&mut self, ui: &mut Ui, common: &mut Common, gallery: bool, go: &mut Option<Go>) {
        let (t, style, window) = (ui.t, ui.style, ui.window());
        title_bar(ui, common, &self.crumbs, go);
        self.head(ui, Rect::new(20.0, BAR, window.w - 40.0, HEAD), gallery);
        let card = Rect::new(12.0, BAR + HEAD, window.w - 24.0, window.h - BAR - HEAD - FOOT);
        ui.c.fill(card, style.card, t.card);
        ui.c.border(card, style.card, t.card_line, style.edge(ui.c));
        self.entries(ui, card, gallery, common, go);
        self.foot(ui, Rect::new(20.0, window.h - FOOT, window.w - 40.0, FOOT), &common.config, go);
    }

    /// The classic design: everything in rows from edge to edge.
    fn classic(&mut self, ui: &mut Ui, common: &mut Common, gallery: bool, go: &mut Option<Go>) {
        let (c, t, window, edge) = (ui.c, ui.t, ui.window(), ui.style.edge(ui.c));
        slim_title_bar(ui, common, Some(&self.place.name()), go);
        let mut area = Rect::new(0.0, SLIM, window.w, window.h - SLIM);
        let tools = area.cut_top(TOOLS, 0.0);
        let address = area.cut_top(ADDRESS, 0.0);
        let status = area.cut_bottom(LINE, 0.0);
        c.fill(area, 0.0, t.card);
        for y in [tools.y, address.bottom(), status.y] {
            c.fill(Rect::new(0.0, c.snap(y), window.w, edge), 0.0, t.text.fade(0.14));
        }
        self.tools(ui, tools.inset_xy(8.0, 0.0), &common.config, go);
        self.address(ui, address.inset_xy(8.0, 3.0), common, gallery, go);
        self.entries(ui, area, gallery, common, go);
        self.status_bar(ui, status.inset_xy(10.0, 0.0), &common.config);
    }

    fn tools(&mut self, ui: &mut Ui, area: Rect, config: &Config, go: &mut Option<Go>) {
        let facts = self.facts(config);
        match toolbar::toolbar(ui, area, &toolbar::standard(&facts)) {
            Some(Hit::Run(command)) => *go = self.command(command, config),
            Some(Hit::Menu(menu, below)) => {
                self.below = below;
                *go = self.command(menu, config);
            }
            Some(Hit::Rest(below, rest)) => {
                self.below = below;
                self.menu = Some(Menu::below(below, spaced(rest.into_iter().map(|command| menu_item(&facts, command, None, "")))));
            }
            None => {}
        }
    }

    /// Where this is, and ways to somewhere else.
    fn address(&mut self, ui: &mut Ui, mut row: Rect, common: &Common, gallery: bool, go: &mut Option<Go>) {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        const SIDE: f32 = 28.0;
        for (key, glyph, tip, enabled) in [
            ("back", icon::BACK, tr("뒤로 (Alt+←)", "Back (Alt+←)"), common.back),
            ("forward", icon::FORWARD, tr("앞으로 (Alt+→)", "Forward (Alt+→)"), common.forward),
            ("up", icon::UP, tr("위로 (Alt+↑)", "Up (Alt+↑)"), true),
            ("home", icon::HOME, tr("처음 화면", "Home"), true),
            ("reload", icon::REFRESH, tr("새로 고침 (F5)", "Refresh (F5)"), true),
        ] {
            if ui.icon_button(key, row.cut_left(SIDE, 1.0), glyph, tip, enabled) {
                *go = match key {
                    "back" => Some(Go::Back),
                    "forward" => Some(Go::Forward),
                    "up" => self.up(),
                    "home" => Some(Go::Home),
                    _ => Some(Go::Reload),
                };
            }
        }
        row.cut_left(5.0, 0.0);
        let width = (ui.window().w * 0.22).clamp(140.0, 240.0);
        let field = row.cut_right(width + self.in_archives.as_ref().map_or(0.0, |_| SIDE + 2.0), 8.0);
        self.search_field(ui, field);
        let mut views = row.cut_right(2.0 * SIDE + 1.0, 8.0);
        if ui.toggle_button("as-list", views.cut_left(SIDE, 1.0), icon::LIST, tr("목록으로 보기", "View as list"), true, !gallery) {
            self.gallery = Some(false);
        }
        if ui.toggle_button("as-gallery", views, icon::GRID, tr("사진으로 보기", "View as pictures"), true, gallery) {
            self.gallery = Some(true);
        }
        c.fill(row, style.control, t.field);
        c.border(row, style.control, t.text.fade(0.13), style.edge(c));
        let copy = row.cut_right(SIDE, 0.0);
        if ui.icon_button(COPY_PATH, copy.inset(2.0), icon::COPY, tr("경로 복사 (Ctrl+L을 누르고 Enter)", "Copy path (Ctrl+L, then Enter)"), true) {
            *go = self.command(command::COPY_PATH, &common.config);
        }
        crumb_row(ui, row, &self.crumbs, go);
    }

    /// What is worth knowing about all of this, the most important things first.
    fn status(&self, config: &Config, theme: &Theme) -> Vec<(String, Color)> {
        let (picked, dim) = (&self.content.picked, theme.dim);
        let some = picked.entries > 0;
        let mut parts = Vec::new();
        if let Place::Archive(bundle) = &self.place {
            if let Some(missing) = &bundle.info.missing_volume {
                parts.push((trf!("{missing} 없음", "{missing} is missing"), theme.danger));
            } else if bundle.info.damaged {
                parts.push((tr("손상됨", "Damaged").to_string(), theme.danger));
            }
            if bundle.is_locked() {
                parts.push((tr("잠김", "Locked").to_string(), theme.warn));
            }
            let needed = if some { Some(picked.bytes) } else { bundle.tree.get(0).size };
            let free = if let Some(Ok(forecast)) = &self.forecast { forecast.free } else { None };
            if let Some((needed, free)) = needed.zip(free).filter(|(needed, free)| free < needed) {
                parts.push((trf!("공간이 모자랍니다 · {} 필요, {} 남음", "Needs {} · only {} free", format_size(needed), format_size(free)), theme.danger));
            }
        }
        if some {
            parts.push((self.selection(), theme.text));
        }
        let place = match &self.place {
            Place::Folder(folder) => folder.free.map(|free| trf!("남은 공간 {}", "{} free", format_size(free))),
            Place::Archive(bundle) => self.destination(bundle, some, config),
        };
        let place = place.map(|place| (place, dim));
        let mut totals = vec![(self.summary(), dim)];
        if let Place::Archive(bundle) = &self.place {
            totals.push((format_label(&bundle.info.format), dim));
            if bundle.info.is_split() {
                totals.push((trf!("{}개로 분할", "Split into {}", bundle.info.volumes.len()), dim));
            }
            if let Some(name) = bundle.code_page.or(bundle.info.code_page).and_then(encoding) {
                totals.push((trf!("이름: {name}", "Names: {name}"), dim));
            }
        }
        parts.into_iter().chain(place).chain(totals).filter(|(text, _)| !text.is_empty()).collect()
    }

    fn status_bar(&self, ui: &mut Ui, mut row: Rect, config: &Config) {
        const BETWEEN: f32 = 10.0;
        let (c, t, edge) = (ui.c, ui.t, ui.style.edge(ui.c));
        let mut parts = self.status(config, &t);
        let width = |parts: &[(String, Color)]| parts.iter().map(|(text, _)| c.text_width(text, SMALL).ceil() + 2.0 * BETWEEN + 1.0).sum::<f32>() - 2.0 * BETWEEN;
        while parts.len() > 1 && width(&parts) > row.w {
            parts.pop();
        }
        for (i, (text, color)) in parts.iter().enumerate() {
            if i > 0 {
                let line = row.cut_left(1.0, BETWEEN);
                c.fill(Rect::new(c.snap(line.x), line.y + 6.0, edge, line.h - 12.0), 0.0, t.text.fade(0.2));
            }
            let place = row.cut_left(c.text_width(text, SMALL).ceil(), BETWEEN);
            c.text(place, text, SMALL, Align::Left, *color);
        }
    }

    /// How much was found, or everything that is there.
    fn summary(&self) -> String {
        if let Some(count) = self.in_archives.as_ref().and_then(ArchiveSearch::count) {
            trf!("압축파일 안에서 {}개", format_count(count as u64); "{} in archives", many(count as u64, "item"))
        } else if self.content.is_searching() {
            trf!("찾은 항목 {}개", format_count(self.content.rows.len() as u64); "Found {}", many(self.content.rows.len() as u64, "item"))
        } else {
            describe(&self.content.all, self.bundle().is_some())
        }
    }

    fn search_field(&mut self, ui: &mut Ui, mut field: Rect) {
        if let Some(search) = &mut self.in_archives {
            let (side, gap) = if ui.style.hairlines { (28.0, 2.0) } else { (34.0, 4.0) };
            search.button(ui, field.cut_right(side, gap));
        }
        let hint = if self.bundle().is_some() || self.in_archives.as_ref().is_some_and(ArchiveSearch::is_on) { tr("압축파일 안에서 찾기", "Find in archive") } else { tr("이 폴더에서 찾기", "Find in this folder") };
        let (changed, _) = ui.field("search", field, &mut self.search, Some(icon::SEARCH), hint, false);
        if changed {
            self.marquee = None;
            self.content.search(&self.search.text());
            ui.scroll_to(self.key, 0.0);
        }
    }

    fn head(&mut self, ui: &mut Ui, mut area: Rect, gallery: bool) {
        let (c, t) = (ui.c, ui.t);
        let more = area.cut_right(36.0, 4.0).center(36.0, 34.0);
        if ui.icon_button("more", more, icon::MORE, tr("더 보기", "More"), true) {
            self.menu = Some(Menu::below(more, self.general_menu(Design::Default)));
        }
        let mut views = area.cut_right(72.0, 8.0).center(72.0, 34.0);
        c.fill(views, ui.style.control, t.text.fade(0.05));
        views = views.inset(2.0);
        if ui.toggle_button("as-list", views.cut_left(34.0, 0.0), icon::LIST, tr("목록으로 보기", "View as list"), true, !gallery) {
            self.gallery = Some(false);
        }
        if ui.toggle_button("as-gallery", views, icon::GRID, tr("사진으로 보기", "View as pictures"), true, gallery) {
            self.gallery = Some(true);
        }
        let width = (ui.window().w * 0.24).clamp(150.0, 260.0);
        let width = width + self.in_archives.as_ref().map_or(0.0, |_| 38.0);
        let field = area.cut_right(width, 14.0).center(width, 34.0);
        self.search_field(ui, field);

        // Name and what is inside.
        let folder = self.content.folder;
        let name = if folder == 0 { self.place.name() } else { self.content.tree.get(folder).name.clone() };
        let mut rows = area.center(area.w, 46.0);
        let title = rows.cut_top(26.0, 1.0);
        let mut chips: Vec<(String, Option<char>, bool)> = Vec::new();
        if let Some(bundle) = self.bundle().filter(|_| folder == 0) {
            chips.push((format_label(&bundle.info.format), None, false));
            if bundle.info.encrypted {
                chips.push((if bundle.is_locked() { tr("잠김", "Locked") } else { tr("암호", "Password") }.into(), Some(icon::LOCK), false));
            }
            if bundle.info.is_split() {
                chips.push((trf!("{}개로 분할", "Split into {}", bundle.info.volumes.len()), None, false));
            }
            if let Some(missing) = &bundle.info.missing_volume {
                chips.push((trf!("{missing} 없음", "{missing} is missing"), Some(icon::WARNING), true));
            } else if bundle.info.damaged {
                chips.push((tr("손상됨", "Damaged").into(), Some(icon::WARNING), true));
            }
        }
        const CHIP: Font = Font::new(11.0, 700);
        let space: f32 = chips.iter().map(|(l, g, _)| c.text_width(l, CHIP) + 14.0 + if g.is_some() { 15.0 } else { 0.0 } + 6.0).sum();
        let shown = c.text(Rect { w: (title.w - space - 8.0).max(60.0), ..title }, &name, TITLE, Align::Left, t.text);
        let mut x = title.x + shown + 11.0;
        for (label, glyph, bad) in &chips {
            let (text, back) = if *bad { (t.danger, t.danger.fade(0.13)) } else { (t.accent, t.tint) };
            x += chip(ui, x, title.cy() + 1.0, label, *glyph, text, back) + 6.0;
        }
        let mut x = rows.x;
        x += c.text(rows, &self.summary(), SMALL, Align::Left, t.dim);
        if let Some(bundle) = self.bundle().filter(|_| folder == 0) {
            if let Some(code_page) = bundle.code_page.or(bundle.info.code_page) {
                let label = trf!("이름: {}", "Names: {}", encoding(code_page).unwrap_or(tr("이름 인코딩", "encoding")));
                x += c.text_width("  ·  ", SMALL);
                c.text(Rect { x: x - 12.0, w: 12.0, ..rows }, "·", SMALL, Align::Left, t.dim);
                if ui.link("encoding", x, rows.y, rows.h, &label, SMALL) {
                    self.menu = Some(Menu::below(Rect::new(x, rows.y, 60.0, rows.h), encodings(bundle.code_page)));
                }
            }
        }
    }

    fn entries(&mut self, ui: &mut Ui, card: Rect, gallery: bool, common: &mut Common, go: &mut Option<Go>) {
        let (c, t) = (ui.c, ui.t);
        let design = common.config.design;
        let is_classic = design == Design::Classic;
        let mut view = if is_classic { card } else { card.inset(1.0) };
        let nearby = self.content.rows.len();
        if self.in_archives.as_mut().is_some_and(|search| search.frame(ui, &mut view, &self.search.text(), nearby, &mut common.icons, go)) {
            self.step_aside(ui);
            return;
        }
        // How wide the rows are, and how far they are scrolled to the side.
        let (mut wide, mut across) = (view.w, 0.0);
        if !gallery && !self.content.rows.is_empty() {
            if is_classic {
                self.resize(ui, &mut common.config);
                (wide, across) = self.classic_columns(ui, &mut view, &common.config);
                self.classic_headings(ui, view.cut_top(LINE, 0.0), view.bottom(), across, &mut common.config);
            } else {
                self.headings(ui, view.cut_top(33.0, 0.0));
            }
        }
        if ui.s.input.ctrl && ui.s.input.wheel != 0.0 && gallery && ui.is_over(view) {
            let by = std::mem::take(&mut ui.s.input.wheel);
            common.config.tile = ((common.config.tile as f32 * 1.12f32.powf(-by)) as u32).clamp(88, 320);
            let tile = common.config.tile;
            Config::update(|c| c.tile = tile);
        }
        // The empty part, below everything else: clicking it clears the selection.
        let empty = ui.touch(self.key ^ 2, view);
        let (ctrl, shift, mouse) = (ui.s.input.ctrl, ui.s.input.shift, ui.s.input.mouse);
        let before = empty.pressed.then(|| self.content.chosen.clone());
        if empty.pressed {
            // With one of these keys, a box adds to what is selected.
            if !ctrl && !shift {
                self.content.clear();
            }
            self.search.quiet = true;
            ui.s.focus = Some(search_id());
        }
        if empty.right && self.menu.is_none() {
            let at = ui.s.input.mouse;
            self.content.clear();
            self.menu = Some(Menu::at(at, self.general_menu(design)));
        }
        let count = self.content.rows.len();
        self.grid = match (gallery, design) {
            (true, _) => Grid::gallery(view.w, common.config.tile as f32),
            (false, Design::Default) => Grid::list(view.w),
            (false, Design::Classic) => Grid::classic(wide),
        };
        self.page = view.h as usize;
        self.view = view;
        self.cells.clear();
        if count == 0 {
            self.pressed = None;
            self.marquee = None;
            if let Some(thumbs) = &mut self.thumbs {
                thumbs.want(std::iter::empty());
                thumbs.update(ui.c);
            }
            self.nothing(ui, view);
            return;
        }
        if let Some(anchor) = self.anchor.take() {
            ui.scroll_to(self.key, anchor.offset(&self.grid, view.h));
        }
        self.scroll_to_goal(ui);
        let height = self.grid.height(count);
        self.pull_along(ui, self.key, mouse.1, (view.y, view.bottom()), height - view.h);
        let offset = ui.scroll(self.key, view, height);
        let visible = self.grid.visible(offset, view.h, count);
        self.origin = (view.x - across, view.y - offset);
        if let Some(before) = before {
            self.marquee = Some(Marquee::new(mouse, self.in_content(mouse), before, ctrl, shift));
        }
        self.draw_marquee(ui);
        self.request_thumbs(ui, visible.clone(), gallery);

        // Slides in from the side it was entered from.
        let shown = ui.glide_from(self.key ^ 1, if self.slides { 0.0 } else { 1.0 }, 1.0, 0.2);
        ui.push_clip(view);
        let shift = (1.0 - shown) * 18.0 * self.direction;
        let mut draw = |ui: &mut Ui| {
            for i in visible.clone() {
                let cell = self.grid.cell(i).moved(view.x, view.y - offset);
                let row = Rect { x: view.x, w: wide.min(view.w - BAR_WIDTH), ..cell };
                // Files are dragged by their names, and a box begins anywhere else.
                if gallery {
                    self.interact(ui, i, cell, cell.right(), go);
                    self.tile(ui, i, cell, common);
                } else if is_classic {
                    self.interact(ui, i, row, view.x - across + self.columns[0].1.right(), go);
                    self.classic_row(ui, i, Rect { w: wide.min(view.w), ..cell }, across, common);
                } else {
                    self.interact(ui, i, row, column_places(cell)[0].right(), go);
                    self.row(ui, i, cell, common);
                }
            }
            if let Some(marquee) = self.marquee.as_ref().filter(|marquee| marquee.is_drawn()) {
                let area = marquee.area().moved(self.origin.0, self.origin.1);
                c.fill(area, 0.0, t.accent.fade(0.16));
                c.border(area, 0.0, t.accent, 1.0 / c.scale);
            }
        };
        if shown < 1.0 {
            c.transformed(1.0, (0.0, 0.0), (shift, 0.0), || c.layer(view, 0.0, shown, || draw(ui)));
        } else {
            draw(ui);
        }
        ui.pop_clip();
        // The row may have been scrolled away before the button went up.
        if !ui.s.input.down {
            self.pressed = None;
        }
        ui.scroll_bar(self.key, view, height);

        // Rows fade out at the lower edge as long as there is more.
        if ui.style.gradients && offset + view.h < height - 1.0 {
            let shade = Rect::new(view.x, view.bottom() - 18.0, view.w - 14.0, 18.0);
            let back = if t.dark { Color::BLACK } else { Color::hex(0x7C9A90) };
            c.gradient(shade, ui.style.card - 1.0, (0.0, shade.y), (0.0, shade.bottom()), &[(0.0, back.alpha(0.0)), (1.0, back.alpha(0.10))]);
        }
    }

    // ---- a box around several entries ----

    /// A place in the window, by where it is in the content.
    fn in_content(&self, at: (f32, f32)) -> (f32, f32) {
        (at.0 - self.origin.0, at.1 - self.origin.1)
    }

    /// Something follows the mouse at the moment, so nothing else lights up.
    fn is_busy(&self) -> bool {
        self.resizing.is_some() || self.marquee.as_ref().is_some_and(Marquee::is_drawn)
    }

    /// Scrolls while a box is drawn and the mouse is at one of these edges, or beyond it. The mouse may lie still there, so this goes on
    /// until there is nothing more to see.
    fn pull_along(&self, ui: &mut Ui, key: Id, mouse: f32, (low, high): (f32, f32), most: f32) {
        if self.marquee.as_ref().is_some_and(Marquee::is_drawn) && ui.s.input.down {
            let from = ui.scroll_offset(key);
            let to = (from + marquee::pull(mouse, low, high, ui.s.dt)).clamp(0.0, most.max(0.0));
            if to != from {
                ui.scroll_by(key, to - from);
                ui.s.animating = true;
            }
        }
    }

    /// Selects what the box touches now that everything has its place in this frame.
    fn draw_marquee(&mut self, ui: &Ui) {
        let Some(mut marquee) = self.marquee.take() else { return };
        let (view, input) = (self.view, &ui.s.input);
        // Where the mouse is after something else has taken it away means nothing, so whatever is selected by then stays.
        if input.cancelled || ui.is_blocked() || !(input.down || input.released) {
            return;
        }
        let mouse = input.mouse;
        if marquee.follow(mouse) {
            self.pressed = None;
            self.show_cursor = false;
            // Not even a row that begins right below the lower edge can be seen.
            marquee.reach(self.in_content((mouse.0.clamp(view.x, view.right()), mouse.1.min(view.bottom() - 1.0).max(view.y))));
            let patch = self.grid.touched(marquee.area(), self.content.rows.len());
            if let Some(nodes) = marquee.select(patch, self.grid.columns, &self.content.rows) {
                self.content.select(&nodes);
            }
        }
        if ui.s.input.down {
            self.marquee = Some(marquee);
        }
    }

    /// Something else takes the place of the rows. What cannot be seen is neither selected nor made ready.
    fn step_aside(&mut self, ui: &Ui) {
        self.pressed = None;
        self.marquee = None;
        self.resizing = None;
        self.cells.clear();
        if !self.content.chosen.is_empty() {
            self.content.clear();
        }
        if let Some(thumbs) = &mut self.thumbs {
            thumbs.want(std::iter::empty());
            thumbs.update(ui.c);
        }
    }

    fn nothing(&self, ui: &mut Ui, view: Rect) {
        let (c, t) = (ui.c, ui.t);
        let mut area = view.center(320.0, 90.0);
        let (glyph, text) =
            if self.content.is_searching() { (icon::SEARCH, tr("찾은 항목이 없습니다", "Nothing found")) } else { (icon::FOLDER_OPEN, tr("비어 있습니다", "Nothing here")) };
        c.icon(area.cut_top(44.0, 6.0), glyph, 32.0, t.faint);
        c.text(area.cut_top(22.0, 0.0), text, BODY, Align::Center, t.dim);
    }

    /// Headings that sort the list.
    fn headings(&mut self, ui: &mut Ui, area: Rect) {
        let t = ui.t;
        let [name, modified, size] = column_places(area.inset_xy(6.0, 0.0));
        let columns = [(Column::Name, name, tr("이름", "Name")), (Column::Modified, modified, tr("수정한 날짜", "Modified")), (Column::Size, size, tr("크기", "Size"))];
        for (column, rect, label) in columns {
            if rect.w <= 0.0 {
                continue;
            }
            let id = id(("column", column as u8));
            let touch = ui.touch(id, rect);
            let hover = ui.glide(id, touch.hovered as u8 as f32, 0.14);
            let current = self.content.column == column;
            let color = if current { t.text } else { t.dim }.mix(t.text, hover);
            let font = if current { SMALL_STRONG } else { SMALL };
            let width = ui.c.text_width(label, font);
            let x = if column == Column::Name { rect.x } else { rect.right() - width };
            ui.c.text(Rect::new(x, rect.y, width + 2.0, rect.h), label, font, Align::Left, color);
            if current {
                let glyph = if self.content.descending { icon::SORT_DOWN } else { icon::SORT_UP };
                let at = if column == Column::Name { x + width + 5.0 } else { x - 15.0 };
                ui.c.icon(Rect::new(at, rect.y, 10.0, rect.h), glyph, 8.0, t.accent);
            }
            if touch.clicked {
                self.content.sort_by(column);
            }
        }
        ui.c.fill(Rect::new(area.x + 12.0, area.bottom() - 1.0, area.w - 24.0, 1.0 / ui.c.scale), 0.0, t.line);
    }

    /// Gives the columns their places. If there is no room for all of them, the list gets a scroll bar at the lower edge of `area`.
    /// Returns how wide its rows are, and how far they are scrolled to the side.
    fn classic_columns(&mut self, ui: &mut Ui, area: &mut Rect, config: &Config) -> (f32, f32) {
        let room = (area.w - BAR_WIDTH).max(0.0);
        let shown: Vec<Column> = own_columns(self.bundle().is_some()).filter(|column| !is_hidden(*column, config)).collect();
        self.columns = columns::lay_out(room, &shown, &config.column_widths);
        let (total, key) = (columns::total(&self.columns), id((self.key, "across")));
        // The edge of a column stays at the mouse, even if there is less to scroll now.
        let wide = if self.resizing.is_some() { total.max(room + ui.scroll_offset(key)) } else { total };
        self.pull_along(ui, key, ui.s.input.mouse.0, (area.x, area.x + room), wide - room);
        let across = ui.scroll_across(key, *area, room, wide);
        if wide > room + 0.5 {
            let strip = area.cut_bottom(BAR_WIDTH, 0.0);
            ui.scroll_bar_across(key, *area, Rect { w: room, ..strip }, wide);
        }
        // Rows go on below the other scroll bar, unless there is an empty place on the right of them.
        (if total < room - 0.5 { total } else { total.max(area.w) }, across)
    }

    /// The same for the classic design, where lines between the columns go on down to `bottom`.
    fn classic_headings(&mut self, ui: &mut Ui, area: Rect, bottom: f32, across: f32, config: &mut Config) {
        let (c, t, edge) = (ui.c, ui.t, ui.style.edge(ui.c));
        let end = area.right() - BAR_WIDTH;
        // Below all others, for what is left at the end of the row.
        let mut asks = ui.touch(id("headings"), area).right;
        c.fill(area, 0.0, t.text.fade(0.035));
        c.fill(Rect::new(area.x, c.snap(area.bottom()) - edge, area.w, edge), 0.0, t.text.fade(0.14));
        ui.push_clip(Rect { h: bottom - area.y, ..area });
        let line = |x: f32| {
            if x <= end {
                c.fill(Rect::new(c.snap(x), area.y, edge, bottom - area.y), 0.0, t.text.fade(0.08));
            }
        };
        for (column, place) in self.columns.clone() {
            let rect = place.moved(area.x - across, area.y);
            let id = id(("column", column as u8));
            let touch = ui.touch(id, rect);
            asks |= touch.right;
            if touch.hovered {
                c.fill(rect, 0.0, t.hover);
            }
            if column != Column::Name {
                line(rect.x);
            }
            let is_current = self.content.column == column;
            let font = if is_current { SMALL_STRONG } else { SMALL };
            let label = heading(column);
            let mut inner = rect.inset_xy(CELL, 0.0);
            let width = c.text_width(label, font);
            if is_right(column) {
                inner = Rect { x: (inner.right() - width).max(inner.x), ..inner };
            }
            c.text(Rect { w: (width + 2.0).min(rect.right() - inner.x), ..inner }, label, font, Align::Left, if is_current || touch.hovered { t.text } else { t.dim });
            if is_current {
                let glyph = if self.content.descending { icon::SORT_DOWN } else { icon::SORT_UP };
                let x = if is_right(column) { inner.x - 14.0 } else { inner.x + width + 5.0 };
                if x >= rect.x && x + 10.0 <= rect.right() {
                    c.icon(Rect::new(x, rect.y, 10.0, rect.h), glyph, 8.0, t.accent);
                }
            }
            if touch.clicked {
                self.content.sort_by(column);
            }
        }
        // Where the window ends anyway, nobody needs a line.
        let last = area.x - across + columns::total(&self.columns);
        if (last - end).abs() > 0.5 {
            line(last);
        }
        for (column, place) in self.columns.clone() {
            asks |= self.divider(ui, column, place.moved(area.x - across, area.y), config);
        }
        ui.pop_clip();
        if asks && self.menu.is_none() {
            self.menu = Some(Menu::at(ui.s.input.mouse, self.column_menu(config)));
        }
    }

    /// The right edge of a heading, which can be pulled. A double click makes its column as wide as usual again. True if somebody wants to
    /// have the menu there.
    fn divider(&mut self, ui: &mut Ui, column: Column, rect: Rect, config: &mut Config) -> bool {
        const REACH: f32 = 4.0;
        let touch = ui.touch(id(("divider", column as u8)), Rect::new(rect.right() - REACH, rect.y, 2.0 * REACH, rect.h));
        if touch.hovered || touch.held {
            ui.s.cursor = Cursor::SizeWE;
            ui.c.fill(Rect::new(ui.c.snap(rect.right()) - 1.0, rect.y, 2.0, rect.h), 0.0, ui.t.accent);
        }
        if touch.double {
            if config.column_widths.0[column as usize] != 0 {
                config.column_widths.0[column as usize] = 0;
                config::save_column_widths(&[(column as usize, 0)]);
            }
        } else if touch.pressed && ui.s.input.down {
            self.resizing = Some(Resizing { column, from: ui.s.input.mouse.0, width: rect.w, name: self.columns[0].1.w, before: config.column_widths });
        }
        touch.right
    }

    /// Keeps the edge of a column at the mouse until somebody lets go of it.
    fn resize(&mut self, ui: &Ui, config: &mut Config) {
        let Some(resizing) = &self.resizing else { return };
        let input = &ui.s.input;
        // Where the mouse is after something else has taken it away means nothing, and neither does a place outside of everything.
        if !input.cancelled && (input.down || input.released) && input.mouse.0 > -5000.0 {
            config.column_widths = resizing.widths(input.mouse.0);
        }
        if !input.down {
            if config.column_widths != resizing.before {
                let changed: Vec<(usize, u16)> = config
                    .column_widths
                    .0
                    .iter()
                    .enumerate()
                    .filter(|&(i, &width)| resizing.before.0[i] != width)
                    .map(|(i, &width)| (i, width))
                    .collect();
                config::save_column_widths(&changed);
            }
            self.resizing = None;
        }
    }

    /// Which columns there are, for the right mouse button on their headings.
    fn column_menu(&self, config: &Config) -> Vec<MenuItem> {
        let columns = || own_columns(self.bundle().is_some());
        let mut items: Vec<MenuItem> = columns()
            .map(|column| MenuItem::new(command::COLUMN + column as u32, None, heading(column)).checked(!is_hidden(column, config)).enabled(column != Column::Name))
            .collect();
        let is_changed = columns().any(|column| is_hidden(column, config) || config.column_widths.0[column as usize] != 0);
        items.extend([MenuItem::separator(), MenuItem::new(command::RESET_COLUMNS, None, tr("기본값으로 되돌리기", "Reset columns")).enabled(is_changed)]);
        items
    }

    /// What was chosen there. In a folder, whatever only an archive has stays as it is.
    fn change_columns(&mut self, command: u32, config: &mut Config) {
        if command == command::RESET_COLUMNS {
            let mut reset = Vec::new();
            for column in own_columns(self.bundle().is_some()) {
                config.hidden_columns &= !(1 << column as u32);
                config.column_widths.0[column as usize] = 0;
                reset.push(column as usize);
            }
            config::reset_columns(&reset);
            return;
        }
        for column in own_columns(self.bundle().is_some()).skip(1) {
            if command == command::COLUMN + column as u32 {
                let bit = 1 << column as u32;
                config.hidden_columns ^= bit;
                let hidden = is_hidden(column, config);
                if hidden && self.content.column == column {
                    // Nobody could see any more what the list is sorted by.
                    self.content.sort_by(Column::Name);
                }
                config::save_column_hidden(bit, hidden);
            }
        }
    }

    fn classic_row(&mut self, ui: &mut Ui, i: usize, rect: Rect, across: f32, common: &mut Common) {
        let (c, t) = (ui.c, ui.t);
        let node_id = self.content.rows[i];
        self.highlight(ui, i, rect, 0.0);
        let seen = Rect { w: self.view.w - BAR_WIDTH, ..rect };
        let is_cut = columns::total(&self.columns) > seen.w + 0.5;
        if is_cut {
            ui.push_clip(seen);
        }
        for (column, place) in self.columns.clone() {
            let place = place.moved(rect.x - across, rect.y);
            if place.right() <= seen.x || place.x >= seen.right() {
                continue;
            }
            let cell = place.inset_xy(CELL, 0.0);
            let node = self.content.tree.get(node_id);
            let text = match column {
                Column::Name => {
                    self.name_cell(ui, node_id, rect, cell, NameSizes { slot: 20.0, gap: 7.0, picture: 20.0, symbol: 18.0 }, common);
                    continue;
                }
                Column::Size => node.size.map(format_size).unwrap_or_default(),
                Column::Modified => node.modified.map(shell::format_time).unwrap_or_default(),
                _ => self.content.detail(node_id, column),
            };
            c.text(cell, &text, SMALL.tabular(), if is_right(column) { Align::Right } else { Align::Left }, t.dim);
        }
        if is_cut {
            ui.pop_clip();
        }
    }

    fn row(&mut self, ui: &mut Ui, i: usize, rect: Rect, common: &mut Common) {
        let (c, t) = (ui.c, ui.t);
        let node_id = self.content.rows[i];
        self.highlight(ui, i, rect, ui.style.item);
        let [name, modified, size] = column_places(rect);
        self.name_cell(ui, node_id, rect, name, NameSizes { slot: 26.0, gap: 10.0, picture: 26.0, symbol: 20.0 }, common);
        let node = self.content.tree.get(node_id);
        if let Some(ticks) = node.modified.filter(|_| modified.w > 0.0) {
            c.text(modified, &shell::format_time(ticks), SMALL.tabular(), Align::Right, t.dim);
        }
        if let Some(bytes) = node.size {
            c.text(size, &format_size(bytes), SMALL.tabular(), Align::Right, t.dim);
        }
    }

    /// Symbol or picture, name, and what else there is to say about it, in a row that takes up `rect`.
    fn name_cell(&mut self, ui: &mut Ui, node_id: u32, rect: Rect, mut name: Rect, sizes: NameSizes, common: &mut Common) {
        let (c, t) = (ui.c, ui.t);
        let tree = self.content.tree.clone();
        let node = tree.get(node_id);
        let slot = name.cut_left(sizes.slot, sizes.gap);
        if let Some(percent) = self.percent_read(node_id).filter(|_| name.w > 160.0) {
            let read = name.cut_right(48.0, 10.0);
            let (text, color) = if percent == 100 { (tr("다 읽음", "Read").to_string(), t.dim) } else { (format!("{percent}%"), t.accent) };
            c.text(read, &text, SMALL_STRONG.tabular(), Align::Right, color);
        }
        let thumb = self.thumbs.as_mut().filter(|_| node.kind == Kind::Image).zip(self.place.picture_id(node_id));
        let picture = thumb.and_then(|(thumbs, picture)| thumbs.small(picture)).and_then(|p| p.image()).cloned();
        let shown = if node.kind == Kind::Image { self.arrival(ui, node_id, picture.is_some()) } else { 1.0 };
        match picture {
            Some(image) => {
                let rect = slot.center(sizes.picture, sizes.picture);
                c.image_cover(&image, rect, ui.style.mark, 1.0, shown);
                self.cells.push((node_id, rect, ui.style.mark));
            }
            None => {
                let rect = slot.center(sizes.symbol, sizes.symbol);
                common.icons.draw(c, &t, rect, &node.name, node.is_dir(), 1.0);
                if node.kind == Kind::Image {
                    self.cells.push((node_id, rect, 4.0));
                }
            }
        }
        let width = c.text(name, &node.name, BODY, Align::Left, t.text);
        if c.text_width(&node.name, BODY) > name.w + 0.5 {
            let over = ui.is_over(rect) && self.pressed.is_none() && !self.is_busy();
            ui.tip(self.key ^ id(("tip", node_id)), name, over, &node.name);
        }
        let mut rest = Rect { x: name.x + width + 9.0, w: (name.w - width - 9.0).max(0.0), ..name };
        if node.encrypted && rest.w > 16.0 {
            c.icon(rest.cut_left(11.0, 7.0), icon::LOCK, 10.5, t.faint);
        }
        if self.content.is_searching() && rest.w > 40.0 {
            let place = tree.path(node.parent);
            c.text(rest, &place.replace('/', " › "), SMALL, Align::Left, t.faint);
        }
    }

    /// Background of selected rows and of the one under the mouse.
    fn highlight(&mut self, ui: &mut Ui, i: usize, rect: Rect, radius: f32) {
        let node = self.content.rows[i];
        let t = ui.t;
        let over = ui.is_over(rect) && !self.is_busy() && self.pressed.is_none_or(|(row, _)| row == i);
        let hover = ui.glide(self.key ^ id(("over", node)), over as u8 as f32, 0.12);
        if self.content.is_selected(node) {
            // Neighbouring selected rows form one block.
            ui.c.fill(rect, radius, t.tint);
        }
        ui.c.fill(rect, radius, t.hover.fade(hover));
        if self.content.cursor == Some(i) && self.show_cursor {
            ui.c.border(rect, radius, t.accent.fade(0.75), ui.style.edge(ui.c));
        }
    }

    /// How much of a thumbnail can be seen.
    fn arrival(&mut self, ui: &mut Ui, node: u32, has_come: bool) -> f32 {
        if ui.style.static_mode && has_come {
            self.arrivals.insert(node, Arrival::There);
            return 1.0;
        }
        let (arrival, shown) = Arrival::next(self.arrivals.get(&node).copied(), has_come, ui.s.time, self.frames);
        self.arrivals.insert(node, arrival);
        ui.s.animating |= matches!(arrival, Arrival::Fading(_));
        shown
    }

    fn tile(&mut self, ui: &mut Ui, i: usize, rect: Rect, common: &mut Common) {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let radius = style.tile;
        let node_id = self.content.rows[i];
        let tree = self.content.tree.clone();
        let node = tree.get(node_id);
        let selected = self.content.is_selected(node_id);
        let face = Rect { h: rect.w, ..rect };
        let over = ui.is_over(rect) && !self.is_busy() && self.pressed.is_none_or(|(row, _)| row == i);
        let hover = ui.glide(self.key ^ id(("over", node_id)), over as u8 as f32, 0.16);
        let lit = ui.glide(self.key ^ id(("lit", node_id)), selected as u8 as f32, 0.14);
        if lit > 0.0 {
            c.fill(rect.inset_xy(-5.0, -5.0), radius + 4.0, t.tint.fade(lit));
        }

        // A picture, or a stack of them for a folder.
        let is_picture = node.kind == Kind::Image;
        let cover = if node.is_dir() { *self.covers.entry(node_id).or_insert_with(|| tree.cover(node_id)) } else { is_picture.then_some(node_id) };
        let picture = cover.and_then(|n| self.place.picture_id(n)).zip(self.thumbs.as_mut()).map(|(p, thumbs)| (thumbs.is_broken(p), p));
        let sheet = if node.is_dir() && matches!(picture, Some((false, _))) {
            for (side, top, strength) in [(16.0, 2.0, 0.10), (9.0, 6.0, 0.18)] {
                c.fill(Rect::new(face.x + side, face.y + top, face.w - 2.0 * side, 30.0), radius, t.text.fade(strength));
            }
            Rect::new(face.x, face.y + 11.0, face.w, face.h - 11.0)
        } else {
            face
        };
        let image = picture.filter(|(broken, _)| !broken).and_then(|(_, p)| self.thumbs.as_mut()?.small(p)?.image()).cloned();
        let image_shown = image.is_some();
        let shown = if cover.is_some() { self.arrival(ui, node_id, image_shown) } else { 1.0 };
        match image {
            Some(image) => {
                if hover > 0.0 {
                    style.shadow(c, sheet.moved(0.0, 3.0), radius, 9.0, 0.22 * hover);
                }
                if shown < 1.0 {
                    c.fill(sheet, radius, t.text.fade(0.05));
                }
                c.image_cover(&image, sheet, radius, 1.0 + style.grow(0.045 * hover), shown);
                c.border(sheet, radius, t.text.fade(0.08), style.edge(c));
                if node.is_dir() {
                    // Number of files on a dark veil.
                    let veil = Rect::new(sheet.x, sheet.bottom() - 44.0, sheet.w, 44.0);
                    let stops = [(0.0, Color::BLACK.alpha(0.0)), (1.0, Color::BLACK.alpha(0.55))];
                    c.layer(sheet, radius, 1.0, || c.gradient(veil, 0.0, (0.0, veil.y), (0.0, veil.bottom()), &stops));
                    let mut line = Rect::new(sheet.x + 11.0, sheet.bottom() - 27.0, sheet.w - 22.0, 20.0);
                    c.icon(line.cut_left(14.0, 6.0), icon::FOLDER, 13.0, Color::WHITE);
                    c.text(line, &format_count(node.files as u64), SMALL_STRONG, Align::Left, Color::WHITE);
                }
            }
            None => {
                // Nobody loads what is only in the cloud.
                let waiting = is_picture && picture.is_some_and(|(broken, p)| !broken && !self.place.store().is_in_cloud(p));
                c.fill(sheet, radius, t.text.fade(0.045 + 0.03 * hover));
                if !waiting {
                    let side = (face.w * 0.42).min(72.0);
                    common.icons.draw(c, &t, face.center(side, side), &node.name, node.is_dir(), 1.0);
                }
            }
        }
        if is_picture {
            self.cells.push((node_id, sheet, radius));
        }
        if let Some(percent) = self.percent_read(node_id) {
            // Below the number of files on folders, and visible on pictures of any color.
            let bar = Rect::new(sheet.x + 10.0, sheet.bottom() - 9.0, sheet.w - 20.0, 4.0);
            let back = if image_shown { Color::BLACK.alpha(0.45) } else { t.text.fade(0.13) };
            c.fill(bar, 2.0, back);
            c.fill(Rect { w: (bar.w * percent as f32 / 100.0).max(4.0), ..bar }, 2.0, t.accent);
        }
        if node.encrypted && self.bundle().is_some_and(Bundle::is_locked) {
            c.icon(Rect::new(face.right() - 24.0, face.y + 7.0, 16.0, 16.0), icon::LOCK, 12.0, t.dim);
        }
        if lit > 0.0 {
            c.border(sheet.inset(-1.0), radius + 1.0, t.accent.fade(lit), 2.5);
            let badge = (sheet.right() - 15.0, sheet.y + 15.0);
            c.circle(badge, 9.5 * lit, t.accent);
            c.icon(Rect::new(badge.0 - 8.0, badge.1 - 8.0, 16.0, 16.0), icon::CHECK, 10.0, t.on_accent.fade(lit));
        }
        if self.content.cursor == Some(i) && self.show_cursor && !selected {
            c.border(sheet.inset(-2.0), radius + 2.0, t.accent.fade(0.7), style.edge(c));
        }
        let label = Rect::new(rect.x + 2.0, face.bottom() + 5.0, rect.w - 4.0, LABEL - 6.0);
        c.text(label, &node.name, SMALL, Align::Center, t.text.fade(0.82 + 0.18 * lit.max(hover)));
        if c.text_width(&node.name, SMALL) > label.w + 0.5 {
            ui.tip(self.key ^ id(("tip", node_id)), rect, over && self.pressed.is_none(), &node.name);
        }
    }

    fn request_thumbs(&mut self, ui: &Ui, visible: std::ops::Range<usize>, gallery: bool) {
        let locked = self.bundle().is_some_and(Bundle::is_locked);
        let quick = gallery || self.bundle().is_none_or(Bundle::has_quick_pictures);
        let has_pictures = self.content.all.pictures > 0 || gallery;
        if locked || !quick || !has_pictures || self.released {
            // Those that are there already stay.
            if let Some(thumbs) = &mut self.thumbs {
                thumbs.update(ui.c);
            }
            return;
        }
        // Steps of 64 pixels, so that resizing the window does not load everything again.
        let side = if gallery { ((self.grid.w * ui.c.scale / 64.0).ceil() * 64.0) as u32 } else { 64 };
        let tree = &self.content.tree;
        let count = self.content.rows.len();
        let ahead = (visible.end..(visible.end + visible.len()).min(count)).chain((visible.start.saturating_sub(visible.len())..visible.start).rev());
        let mut thumb = |i: usize, is_seen: bool| {
            let node = self.content.rows[i];
            let picture = match tree.get(node).kind {
                Kind::Image => Some(node),
                Kind::Folder if gallery => *self.covers.entry(node).or_insert_with(|| tree.cover(node)),
                _ => None,
            };
            // What takes a program of its own is only made for somebody who looks at it.
            let picture = picture.filter(|node| is_seen || !stills::is_costly(&tree.get(*node).name))?;
            let picture = self.place.picture_id(picture)?;
            (!self.place.store().is_in_cloud(picture)).then_some((picture, Detail::Thumb(side)))
        };
        let seen: Vec<_> = visible.filter_map(|i| thumb(i, true)).collect();
        let ahead = ahead.filter_map(|i| thumb(i, false)).filter(|key| !seen.contains(key)).collect();
        let thumbs = self.thumbs.get_or_insert_with(|| loader(&self.place, self.waker));
        // In this order, so that nothing is taken over that has just been scrolled away.
        thumbs.want_near(seen, ahead, Vec::new());
        thumbs.update(ui.c);
    }

    // ---- mouse ----

    /// Pulling an entry drags its files if that begins on the left of `grip`, and draws a box otherwise.
    fn interact(&mut self, ui: &mut Ui, i: usize, rect: Rect, grip: f32, go: &mut Option<Go>) {
        let node = self.content.rows[i];
        let touch = ui.touch(self.key ^ id(("row", node)), rect);
        let (ctrl, shift, mouse) = (ui.s.input.ctrl, ui.s.input.shift, ui.s.input.mouse);
        if touch.pressed {
            ui.s.focus = Some(search_id());
            self.search.quiet = true;
            self.show_cursor = false;
            let was_here = self.content.cursor == Some(i);
            self.marquee = (mouse.0 >= grip).then(|| Marquee::new(mouse, self.in_content(mouse), self.content.chosen.clone(), ctrl, shift));
            self.content.press(i, ctrl, shift);
            self.pressed = Some((i, mouse));
            // The first of two clicks may have been meant for the page before this one.
            if touch.double && was_here && !ctrl && !shift {
                (self.pressed, self.marquee) = (None, None);
                *go = self.activate(node);
            }
        }
        if let Some((_, from)) = self.pressed.filter(|(row, _)| *row == i && touch.held && self.marquee.is_none()) {
            if (mouse.0 - from.0).abs() + (mouse.1 - from.1).abs() > 7.0 && self.content.is_selected(node) {
                self.pressed = None;
                *go = Some(Go::Drag(self.content.chosen.clone()));
            }
        }
        if ui.s.input.released && self.pressed.is_some_and(|(row, _)| row == i) {
            self.pressed = None;
            if touch.clicked {
                self.content.release(i, ctrl, shift);
            }
        }
        if touch.right {
            ui.s.input.right = false;
            if !self.content.is_selected(node) {
                self.content.move_to(i, false);
            }
            self.menu = Some(Menu::at(mouse, self.entry_menu()));
        }
    }

    /// Double click or Enter.
    fn activate(&self, node: u32) -> Option<Go> {
        let entry = self.content.tree.get(node);
        Some(match (&self.place, entry.kind) {
            (_, Kind::Image) => return self.look(&[node]),
            (_, Kind::Video | Kind::Audio) if plays_here(&Config::load()) => return self.watch(&[node]),
            (Place::Folder(folder), Kind::Folder | Kind::Archive | Kind::Book) => Go::Path(folder.path.join(&entry.name)),
            (Place::Folder(folder), Kind::Paper) if opens_here(&entry.name, &Config::load()) => Go::Path(folder.path.join(&entry.name)),
            (Place::Folder(folder), _) => Go::Launch(folder.path.join(&entry.name)),
            (Place::Archive(_), Kind::Folder) => Go::Inside(node),
            (Place::Archive(_), Kind::Archive | Kind::Book) => Go::Fetch(vec![node], Then::Archive),
            (Place::Archive(_), Kind::Program) => Go::Ask(Dialog::confirm(
                tr("프로그램을 실행할까요?", "Run this program?"),
                &trf!(
                    "{}\n같이 들어 있는 파일이 필요할 수 있어서 압축파일 전체를 임시 폴더에 풀고 실행합니다.", "{}\nIt may need the files that come with it, so the whole archive is extracted to a temporary folder first.",
                    entry.name
                ),
                tr("실행", "Run"),
                false,
                Go::Fetch(vec![node], Then::Program),
            )),
            (Place::Archive(_), Kind::Paper) if opens_here(&entry.name, &Config::load()) => Go::Fetch(vec![node], Then::Paper),
            (Place::Archive(_), Kind::Paper | Kind::Video | Kind::Audio | Kind::Other) => Go::Fetch(vec![node], Then::Document),
        })
    }

    /// Only one thing is selected, and it is something to read here.
    fn has_chosen_book(&self, config: &Config) -> bool {
        let [node] = self.content.chosen.as_slice() else { return false };
        let node = self.content.tree.get(*node);
        // A folder may be called "manual.pdf" as well.
        node.kind == Kind::Book || node.kind == Kind::Paper && opens_here(&node.name, config)
    }

    /// Opens the viewer. One picture stands for all around it; several mean exactly those.
    fn look(&self, nodes: &[u32]) -> Option<Go> {
        let tree = &self.content.tree;
        let pictures: Vec<u32> = nodes.iter().copied().filter(|n| tree.get(*n).kind == Kind::Image).collect();
        if pictures.len() > 1 {
            return Some(Go::Look { nodes: pictures, begin: Begin::At(0) });
        }
        let all: Vec<u32> = match &self.place {
            // Chapters of a comic are folders, so read on into the next one.
            Place::Archive(_) => tree.images_below(0),
            Place::Folder(_) => self.content.rows.iter().copied().filter(|n| tree.get(*n).kind == Kind::Image).collect(),
        };
        let inside = self.content.folder;
        let first = pictures
            .first()
            .copied()
            .or_else(|| nodes.first().and_then(|n| tree.cover(*n)))
            .or_else(|| tree.cover(inside).filter(|_| inside != 0));
        // Nothing chosen at all: a book goes on where it was closed.
        let begin = first.and_then(|f| all.iter().position(|n| *n == f)).map_or(Begin::Resume, Begin::At);
        (!all.is_empty()).then_some(Go::Look { nodes: all, begin })
    }

    /// Plays films or music, but never one after the other. One stands for all of its kind around it, and several mean exactly those.
    fn watch(&self, nodes: &[u32]) -> Option<Go> {
        let tree = &self.content.tree;
        let first = self.first_film(nodes);
        // Without any choice in a folder on disk, films come first.
        let kind = first.map_or(if self.content.all.videos > 0 { Kind::Video } else { Kind::Audio }, |first| tree.get(first).kind);
        let among = |nodes: &[u32]| -> Vec<u32> { nodes.iter().copied().filter(|n| tree.get(*n).kind == kind).collect() };
        let films = among(nodes);
        if films.len() > 1 {
            return Some(Go::Watch { nodes: films, at: 0 });
        }
        let all = match &self.place {
            Place::Archive(_) if kind == Kind::Video => self.films.clone(),
            Place::Archive(_) => self.songs.clone(),
            Place::Folder(_) => among(&self.content.rows),
        };
        let at = first.and_then(|film| all.iter().position(|n| *n == film)).unwrap_or(0);
        (!all.is_empty()).then_some(Go::Watch { nodes: all, at })
    }

    /// The film or the piece of music that is played first if these are chosen.
    fn first_film(&self, nodes: &[u32]) -> Option<u32> {
        let tree = &self.content.tree;
        let chosen = nodes.iter().copied().find(|n| is_played(tree.get(*n).kind));
        if self.films.is_empty() && self.songs.is_empty() {
            return chosen;
        }
        // Wherever there are both, films come first.
        let below = |folder: u32| tree.first(folder, Kind::Video).or_else(|| tree.first(folder, Kind::Audio));
        let inside = || nodes.iter().copied().filter(|n| tree.get(*n).is_dir()).find_map(below);
        // Nothing chosen at all: one from the folder that is shown. If there is none in it, nobody expects one from somewhere else.
        chosen.or_else(inside).or_else(|| below(self.content.folder))
    }

    /// The same for what is chosen now. Looking for it takes a while in large archives, so that is not done in every frame.
    fn next_film(&self) -> Option<u32> {
        let version = self.content.version;
        if let Some((_, film)) = self.first.get().filter(|(own, _)| *own == version) {
            return film;
        }
        let film = self.first_film(&self.content.chosen);
        self.first.set(Some((version, film)));
        film
    }

    /// Free memory, as it was at most a second ago.
    fn free_memory(&mut self, now: f64) -> u64 {
        let known = self.free.filter(|(then, _)| (0.0..1.0).contains(&(now - then)));
        let (then, free) = known.unwrap_or_else(|| (now, util::memory().1));
        self.free = Some((then, free));
        free
    }

    /// With this much free memory. `None` for what is not in an archive.
    fn effort(&self, film: u32, config: &Config, free: u64) -> Option<Effort> {
        let bundle = self.bundle()?;
        let item = &bundle.info.items[self.content.tree.get(film).item? as usize];
        Some(Effort::of(item, &bundle.info, stream::room(config.video_room(), free)))
    }

    // ---- keyboard ----

    fn keys(&mut self, ui: &mut Ui, config: &Config, go: &mut Option<Go>) {
        if std::mem::take(&mut ui.s.input.back) {
            *go = Some(Go::Back);
        }
        if std::mem::take(&mut ui.s.input.forward) {
            *go = Some(Go::Forward);
        }
        if !ui.s.input.composing.is_empty() {
            // Until a syllable is finished, all keys belong to it.
            return;
        }
        if self.marquee.as_ref().is_some_and(Marquee::is_drawn) && ui.key_once(VK_ESCAPE) {
            // As if nobody had begun with it.
            let before = self.marquee.take().map_or(Vec::new(), |marquee| marquee.before);
            self.content.select(&before);
        }
        let searching = !self.search.is_empty();
        let is_classic = config.design == Design::Classic;
        let in_tools = is_classic && toolbar::has_keyboard(ui, &toolbar::standard(&self.facts(config)));
        // From a button, these keys lead back to the list. In the toolbar, one of them opens a menu.
        let leads_back = |k: &Key| !(in_tools && k.code == VK_DOWN.0) && !k.ctrl && !k.alt && [VK_DOWN, VK_UP, VK_NEXT, VK_PRIOR].contains(&VIRTUAL_KEY(k.code));
        if ui.s.input.keys.iter().any(leads_back) {
            ui.s.focus = Some(search_id());
        }
        let free = ui.is_focused(search_id()) || ui.s.focus.is_none();
        if ui.key_with(VK_LEFT, false, true) {
            *go = Some(Go::Back);
        }
        if ui.key_with(VK_RIGHT, false, true) {
            *go = Some(Go::Forward);
        }
        if ui.key_with(VK_UP, false, true) {
            *go = self.up();
        }
        if ui.key(VK_F5) || ui.key_with(VK_R, true, false) {
            *go = Some(Go::Reload);
        }
        if let Some(search) = &mut self.in_archives {
            if ui.key_ctrl_shift(VK_F) {
                search.toggle();
                self.search.quiet = false;
                ui.s.focus = Some(search_id());
            }
            if search.is_shown() {
                search.keys(ui, free, go);
            }
        }
        if ui.key_with(VK_F, true, false) || ui.key(VK_F3) {
            ui.s.focus = Some(search_id());
            self.search.quiet = false;
        }
        // Not while it is still held down from closing the viewer.
        if ui.key_ctrl_once(VK_W) {
            ui.s.close = true;
        }
        if ui.key_with(VK_RETURN, false, true) {
            *go = self.command(command::ARCHIVE_INFO, config);
        }
        if ui.key_with(VK_O, true, false) {
            *go = self.command(command::OPEN_FILE, config);
        }
        if ui.key_with(VK_N, true, false) {
            *go = self.command(if self.bundle().is_some() { command::PACK_FILES } else { command::COMPRESS }, config);
        }
        if ui.key_shift(VK_F10) || ui.key(VK_APPS) {
            self.menu_by_key(ui, config);
        }
        if is_classic {
            self.move_between_bars(ui, in_tools);
            if ui.is_focused(id(COPY_PATH)) && ui.key_with(VK_C, true, false) {
                *go = self.command(command::COPY_PATH, config);
            }
            if !free && ui.key_once(VK_ESCAPE) {
                ui.s.focus = Some(search_id());
            }
        }
        // Not while it is still held down from closing something else, because in the end it closes the window.
        if ui.key_once(VK_ESCAPE) {
            if searching || !self.search.quiet {
                self.search.set("");
                self.search.quiet = true;
                self.content.search("");
            } else if !self.content.chosen.is_empty() {
                self.content.clear();
            } else {
                *go = Some(Go::Leave);
            }
        }
        if !free {
            return;
        }

        // The search field has the keyboard, but as long as it is empty these keys belong to the list.
        let count = self.content.rows.len();
        let columns = self.grid.columns.max(1);
        let page = (self.page as f32 / (self.grid.h + self.grid.gap).max(1.0)).floor().max(1.0) as usize * columns;
        let at = self.content.cursor;
        let mut to = None;
        let forward = |by: usize| Some(at.map_or(0, |a| (a + by).min(count.saturating_sub(1))));
        let backward = |by: usize| Some(at.map_or(0, |a| a.saturating_sub(by)));
        let shift = ui.s.input.shift;
        if ui.key(VK_DOWN) {
            // In the last row but one, go to the end instead of nowhere.
            to = if at.is_some_and(|a| a + columns >= count && a / columns == (count.max(1) - 1) / columns) { at } else { forward(columns) };
        }
        if ui.key(VK_UP) {
            to = if at.is_some_and(|a| a < columns) { at } else { backward(columns) };
        }
        if ui.key(VK_NEXT) {
            to = forward(page);
        }
        if ui.key(VK_PRIOR) {
            to = backward(page);
        }
        if !searching {
            if ui.key(VK_HOME) {
                to = Some(0);
            }
            if ui.key(VK_END) {
                to = Some(count.saturating_sub(1));
            }
            if columns > 1 && ui.key(VK_RIGHT) {
                to = forward(1);
            }
            if columns > 1 && ui.key(VK_LEFT) {
                to = backward(1);
            }
            if ui.key(VK_BACK) {
                *go = self.up();
            }
            if ui.key_with(VK_A, true, false) {
                self.content.select_all();
            }
            if ui.key(VK_DELETE) {
                *go = self.command(command::REMOVE, config);
            }
            // The space bar looks at a picture or opens a file, but does not start a search for " ".
            if ui.s.input.text == " " {
                ui.s.input.text.clear();
                *go = self.enter_pressed();
            }
        }
        if let Some(to) = to.filter(|_| count > 0) {
            self.search.quiet = true;
            self.show_cursor = true;
            self.content.move_to(to, shift);
            self.goal = Some(false);
        }
        if ui.key(VK_F2) {
            *go = self.command(command::RENAME, config);
        }
        if !self.content.chosen.is_empty() && ui.key_with(VK_C, true, false) {
            *go = self.command(command::COPY, config);
        }
        if ui.key(VK_RETURN) {
            *go = self.enter_pressed();
        }
    }

    /// From the toolbar to the path, to the list and around again.
    fn move_between_bars(&self, ui: &mut Ui, in_tools: bool) {
        let bars = [toolbar::tool_id(command::OPEN_FILE), id(COPY_PATH), search_id()];
        let at = match ui.s.focus {
            _ if in_tools => 0,
            Some(focus) if focus != search_id() => 1,
            _ => 2,
        };
        let to = if ui.key_shift(VK_F6) {
            Some((at + 2) % 3)
        } else if ui.key(VK_F6) {
            Some((at + 1) % 3)
        } else {
            (ui.key_with(VK_L, true, false) || ui.key_with(VK_D, false, true)).then_some(1)
        };
        if let Some(to) = to {
            ui.s.focus = Some(bars[to]);
            ui.s.focus_ring = true;
        }
    }

    /// What the right mouse button would open at the row with the keyboard.
    fn menu_by_key(&mut self, ui: &Ui, config: &Config) {
        let row = self.content.cursor.filter(|row| *row < self.content.rows.len());
        if let Some(row) = row.filter(|row| !self.content.is_selected(self.content.rows[*row])) {
            self.content.move_to(row, false);
        }
        let corner = Rect::new(self.view.x + 8.0, self.view.y + 8.0, 0.0, 0.0);
        // Before anything was drawn, no row has a place.
        let cell = row.filter(|_| self.grid.columns > 0).map(|row| self.grid.cell(row).moved(self.view.x, self.view.y - ui.scroll_offset(self.key)));
        let seen = cell.filter(|cell| cell.y >= self.view.y && cell.bottom() <= self.view.bottom() + 1.0);
        self.menu = Some(if self.content.chosen.is_empty() {
            Menu::below(corner, self.general_menu(config.design))
        } else {
            Menu::below(seen.map_or(corner, |cell| Rect { x: cell.x + 30.0, ..cell }), self.entry_menu())
        });
    }

    fn enter_pressed(&self) -> Option<Go> {
        match self.content.chosen.as_slice() {
            [] => self.content.cursor.and_then(|c| self.activate(self.content.rows[c])),
            [one] => self.activate(*one),
            several if self.content.picked.pictures == several.len() => self.look(several),
            several if is_only_media(&self.content.picked) && plays_here(&Config::load()) => self.watch(several),
            _ => None,
        }
    }

    /// One level up, or out of the archive into the folder it is in.
    fn up(&self) -> Option<Go> {
        let crumb = self.crumbs.len().checked_sub(2).map(|i| &self.crumbs[i])?;
        Some(crumb.1.clone().into())
    }

    // ---- actions ----

    fn whole(&self, bundle: &Bundle, delete: bool) -> ExtractRequest {
        ExtractRequest {
            destination: bundle.inside.is_some().then(|| target(bundle, &Config::load())),
            // What was unpacked to show it does not have to be unpacked again. The job knows when it has to be the same one.
            seen: Some(bundle.info.clone()),
            code_page: bundle.code_page,
            password: bundle.password.clone(),
            ..ExtractRequest::new(bundle.info.path.clone(), delete)
        }
    }

    /// Extracts only what is selected: one thing as it is, several into a folder of their own.
    fn part(&self, bundle: &Bundle) -> ExtractRequest {
        let nodes = &self.content.chosen;
        ExtractRequest {
            layout: (nodes.len() == 1).then_some(Layout::Flat),
            destination: Some(target(bundle, &Config::load())),
            selection: Some(bundle.selection(nodes, self.content.common_folder())),
            ..self.whole(bundle, false)
        }
    }

    /// Requests for the archives that are selected in a folder.
    fn chosen_archives(&self, delete: bool) -> Vec<ExtractRequest> {
        let Place::Folder(folder) = &self.place else { return Vec::new() };
        let nodes: Vec<u32> = self.content.chosen.iter().copied().filter(|n| self.content.tree.get(*n).kind == Kind::Archive).collect();
        dz_engine::names::distinct_archives(&folder.paths(&nodes)).into_iter().map(|p| ExtractRequest::new(p, delete)).collect()
    }

    /// What decides about the commands at the moment.
    fn facts(&self, config: &Config) -> Facts {
        let picked = &self.content.picked;
        let some = picked.entries > 0;
        let films = |are_there: bool| match () {
            _ if !are_there => Err(command::NO_FILM),
            _ if !config.open_videos => Err(Text("설정에서 동영상과 음악 재생을 꺼 두었습니다", "Playing videos and music is turned off in Settings")),
            _ if !media::is_there() => Err(Text("Windows에 ‘미디어 기능 팩’이 없습니다", "Windows has no ‘Media Feature Pack’")),
            _ => Ok(Text("재생", "Play")),
        };
        let one = if let [node] = self.content.chosen.as_slice() { Some(self.content.tree.get(*node)) } else { None };
        let is_film = one.is_some_and(|node| is_played(node.kind) && plays_here(config));
        let is_paper = one.is_some_and(|node| node.kind == Kind::Paper && opens_here(&node.name, config));
        let facts = Facts { chosen: self.content.chosen.len(), convert_kind: convertible_kind(picked), elsewhere: is_film || is_paper, ..Facts::FOLDER };
        match &self.place {
            Place::Folder(_) => Facts {
                archives_only: picked.archives > 0 && picked.archives == picked.entries,
                pictures: if some { picked.pictures } else { self.content.all.pictures } > 0,
                films: films(has_media(if some { picked } else { &self.content.all })),
                reads: self.has_chosen_book(config),
                private: one.is_some_and(|node| is_film || matches!(node.kind, Kind::Folder | Kind::Archive | Kind::Image)) && !config.is_secret()
                    || self.has_chosen_book(config) && !config.is_secret(),
                ..facts
            },
            Place::Archive(bundle) => {
                let book = is_book_file(&bundle.info.path);
                Facts {
                    at: Where::Archive,
                    nested: bundle.inside.is_some(),
                    book,
                    fixed: bundle.why_fixed(),
                    locked: bundle.is_locked(),
                    comment: !bundle.info.comment.trim().is_empty(),
                    encoding: bundle.code_page.or(bundle.info.code_page).is_some(),
                    pictures: self.has_pictures,
                    // Those of other folders in there are not what somebody sees.
                    films: films(self.next_film().is_some()),
                    reads: book || self.has_chosen_book(config),
                    ..facts
                }
            }
        }
    }

    /// Whether the archives may go away once everything in them was extracted. Otherwise nobody is asked about it either.
    fn may_delete(&self, config: &Config) -> bool {
        let is_whole = self.bundle().is_none() || self.content.chosen.is_empty();
        is_whole && self.facts(config).why_not(command::EXTRACT_DELETE).is_none()
    }

    /// Does nothing if the button or menu should not have offered it.
    fn command(&mut self, command: u32, config: &Config) -> Option<Go> {
        if self.facts(config).why_not(command).is_some() {
            return None;
        }
        if matches!(command, command::MENU_EXTRACT | command::MENU_PACK | command::MENU_VIEW | command::MENU_ENCODING) {
            self.menu = Some(Menu::below(self.below, self.tool_menu(command, config)));
            return None;
        }
        let chosen = self.content.chosen.clone();
        let jobs = |requests: Vec<ExtractRequest>| (!requests.is_empty()).then(|| Go::Jobs(requests.into_iter().map(Request::Extract).collect()));
        match (command, &self.place) {
            (command::READ, Place::Archive(bundle)) if is_book_file(&bundle.info.path) => Some(Go::Read(Begin::Resume)),
            (command::OPEN | command::READ, _) => self.enter_pressed(),
            (command::OPEN_FILE, _) => Some(Go::PickFile),
            (command::PACK_FILES | command::PACK_FOLDER, _) => Some(Go::PickSources { folder: command == command::PACK_FOLDER }),
            (command::AS_LIST | command::AS_GALLERY, _) => {
                self.gallery = Some(command == command::AS_GALLERY);
                None
            }
            (command::COPY_PATH, _) => Some(Go::Say(Copied { what: tr("경로", "Path").into(), text: self.full_path() }.take())),
            (command::LOOK, _) => self.look(&chosen),
            (command::WATCH, _) => self.watch(&chosen),
            (command::SELECT_ALL, _) => {
                self.content.select_all();
                None
            }
            (command::RELOAD, _) => Some(Go::Reload),
            (command::BY_NAME, _) => {
                self.content.sort_by(Column::Name);
                None
            }
            (command::BY_DATE, _) => {
                self.content.sort_by(Column::Modified);
                None
            }
            (command::BY_SIZE, _) => {
                self.content.sort_by(Column::Size);
                None
            }
            // Only the classic design has these.
            (command::BY_PACKED, _) => {
                self.content.sort_by(Column::Packed);
                None
            }
            (command::BY_RATIO, _) => {
                self.content.sort_by(Column::Ratio);
                None
            }
            (command::BY_METHOD, _) => {
                self.content.sort_by(Column::Method);
                None
            }
            (command::BY_CRC, _) => {
                self.content.sort_by(Column::Crc);
                None
            }
            (command::REVEAL, place) => {
                let single = chosen.first().filter(|_| chosen.len() == 1);
                let path = match (place, single) {
                    (Place::Folder(folder), Some(node)) => folder.paths(&[*node]).remove(0),
                    (place, _) => place.path().to_path_buf(),
                };
                Some(Go::Reveal(path))
            }

            (command::EXTRACT, Place::Archive(bundle)) => jobs(vec![if chosen.is_empty() { self.whole(bundle, false) } else { self.part(bundle) }]),
            (command::EXTRACT_ALL, Place::Archive(bundle)) => jobs(vec![self.whole(bundle, false)]),
            (command::EXTRACT | command::EXTRACT_ALL, Place::Folder(_)) => jobs(self.chosen_archives(false)),
            (command::EXTRACT_DELETE, Place::Archive(bundle)) if bundle.inside.is_none() => jobs(vec![self.whole(bundle, true)]),
            (command::EXTRACT_DELETE, Place::Folder(_)) => jobs(self.chosen_archives(true)),
            (command::EXTRACT_TO, place) => {
                let (requests, home, what) = match place {
                    Place::Archive(bundle) if chosen.is_empty() => (vec![self.whole(bundle, false)], bundle.home(), bundle.info.file_name()),
                    Place::Archive(bundle) => (vec![self.part(bundle)], bundle.home(), trf!("선택한 항목 {}개", chosen.len(); "{}", many(chosen.len() as u64, "selected item"))),
                    Place::Folder(folder) => {
                        let requests = self.chosen_archives(false);
                        let what = title_of(&requests);
                        (requests, folder.path.clone(), what)
                    }
                };
                // The archive only goes away together with everything in it.
                let can_delete = self.may_delete(config) && requests.iter().all(|r| r.selection.is_none());
                (!requests.is_empty()).then(|| Go::Ask(Dialog::Extract(Box::new(ExtractForm::new(requests, home, what, can_delete)))))
            }

            (_, _) if command >= command::ENCODING => ENCODINGS.get((command - command::ENCODING) as usize).map(|(cp, _)| Go::Encoding(*cp)),
            (command::UNLOCK, _) => Some(Go::Unlock(None)),
            (command::TEST, place) => Some(Go::Jobs(vec![Request::Test(place.path().to_path_buf())])),
            (command::ADD, _) => Some(Go::PickAdditions),
            (command::ARCHIVE_INFO, Place::Archive(bundle)) => Some(Go::Ask(Dialog::Info(Box::new(InfoForm::new(bundle, path_of(bundle)))))),
            (command::COMMENT, Place::Archive(bundle)) => Some(Go::Ask(Dialog::notice(tr("압축파일 설명", "Archive comment"), &bundle.info.comment))),
            (command::COMPRESS, Place::Folder(folder)) => {
                let sources = if chosen.is_empty() { vec![folder.path.clone()] } else { folder.paths(&chosen) };
                Some(Go::Compress(sources))
            }

            _ if chosen.is_empty() => None,
            (command::ELSEWHERE, Place::Folder(folder)) => Some(Go::Launch(folder.paths(&chosen).remove(0))),
            (command::ELSEWHERE, Place::Archive(_)) => Some(Go::Fetch(chosen, Then::Document)),
            (command::PRIVATE, Place::Folder(folder)) => Some(Go::Private(folder.paths(&chosen).remove(0))),
            (command::COPY, Place::Archive(_)) => Some(Go::Fetch(chosen, Then::Clipboard)),
            (command::COPY, Place::Folder(folder)) => Some(Go::CopyFiles(folder.paths(&chosen))),
            (command::REMOVE, Place::Folder(folder)) => Some(Go::Recycle(folder.paths(&chosen))),
            (command::CONVERT, Place::Folder(folder)) => convertible_kind(&self.content.picked).map(|kind| convert(folder.paths(&chosen), kind)),
            (command::CONCAT, Place::Folder(folder)) => can_join(&self.content.picked).then(|| Go::ConcatVideos(folder.paths(&chosen))),
            (command::CONVERT, Place::Archive(_)) => convertible_kind(&self.content.picked).map(|kind| Go::ConvertEntries(chosen, kind)),
            (command::RENAME, Place::Archive(bundle)) => Some(Go::Ask(Dialog::Rename(Box::new(RenameForm::new(bundle, chosen[0]))))),
            (command::REMOVE, Place::Archive(bundle)) if bundle.can_change() => {
                let name = &self.content.tree.get(chosen[0]).name;
                let what = if chosen.len() == 1 { format!("‘{name}’") } else { trf!("‘{name}’ 외 {}개", "‘{name}’ and {} more", chosen.len() - 1) };
                let text = trf!("{what}\n압축파일에서 빼면 되돌릴 수 없습니다.", "{what}\nThis cannot be undone.");
                Some(Go::Ask(Dialog::confirm(tr("압축파일에서 삭제할까요?", "Delete from the archive?"), &text, tr("삭제", "Delete"), true, Go::Remove(chosen))))
            }
            _ => None,
        }
    }

    fn entry_menu(&self) -> Vec<MenuItem> {
        let picked = &self.content.picked;
        let one = self.content.chosen.len() == 1;
        let archives_only = picked.archives > 0 && picked.archives == picked.entries;
        let mut items = Vec::new();
        if one {
            let config = Config::load();
            let node = self.content.chosen[0];
            let kind = self.content.tree.get(node).kind;
            let (is_book, is_film) = (self.has_chosen_book(&config), is_played(kind) && plays_here(&config));
            let (glyph, label) = match (picked.pictures, is_book) {
                (1, _) => (icon::PICTURE, tr("크게 보기", "View large")),
                (_, true) => (icon::BOOK, tr("읽기", "Read")),
                _ if is_film => (icon::PLAY, self.effort(node, &config, util::memory().1).map_or(tr("재생", "Play"), Effort::label)),
                _ => (icon::FOLDER_OPEN, tr("열기", "Open")),
            };
            items.push(MenuItem::new(command::OPEN, Some(glyph), label).hint("Enter"));
            if is_book && kind == Kind::Paper || is_film {
                items.push(MenuItem::new(command::ELSEWHERE, Some(icon::DOCUMENT), tr("기본 앱으로 열기", "Open in default app")));
            }
            let opens = is_book || is_film || matches!(kind, Kind::Folder | Kind::Archive | Kind::Image);
            if opens && matches!(self.place, Place::Folder(_)) && !config.is_secret() {
                items.push(MenuItem::new(command::PRIVATE, Some(icon::EYE_OFF), tr("기록 없이 새 창에서 열기", "Open in new window without history")));
            }
        } else if picked.pictures > 1 {
            items.push(MenuItem::new(command::LOOK, Some(icon::PICTURE), trf!("사진 {}장만 보기", picked.pictures; "View only {}", many(picked.pictures as u64, "picture"))));
        } else if picked.videos + picked.songs > 1 && plays_here(&Config::load()) {
            // The first one that is chosen says which of them are played.
            let is_music = self.first_film(&self.content.chosen).is_some_and(|first| self.content.tree.get(first).kind == Kind::Audio);
            let label = match (is_music, if is_music { picked.songs } else { picked.videos }) {
                // One stands for all around it.
                (_, 1) => tr("재생", "Play").to_string(),
                (true, count) => trf!("음악 {count}곡만 재생"; "Play only {}", many(count as u64, "song")),
                (false, count) => trf!("동영상 {count}개만 재생"; "Play only {}", many(count as u64, "video")),
            };
            items.push(MenuItem::new(command::WATCH, Some(icon::PLAY), label));
        }
        let convert = convertible_kind(picked).map(|kind| {
            let glyph = match kind {
                ConvertKind::Photo => icon::PICTURE,
                ConvertKind::Video | ConvertKind::AnimatedGif => icon::FILM,
                ConvertKind::Audio => icon::MUSIC,
            };
            MenuItem::new(command::CONVERT, Some(glyph), tr("다른 형식으로 변환…", "Convert to another format…"))
        });
        match &self.place {
            Place::Archive(bundle) => {
                items.push(MenuItem::new(command::EXTRACT, Some(icon::ZIP), tr("선택한 것만 풀기", "Extract selected")));
                items.push(MenuItem::new(command::EXTRACT_TO, Some(icon::EXPORT), tr("다른 곳에 풀기…", "Extract to…")));
                items.extend(convert);
                items.push(MenuItem::new(command::COPY, Some(icon::COPY), tr("복사", "Copy")).hint("Ctrl+C"));
                if bundle.can_change() {
                    items.push(MenuItem::separator());
                    if one && !bundle.is_locked() {
                        items.push(MenuItem::new(command::RENAME, Some(icon::RENAME), tr("이름 바꾸기", "Rename")).hint("F2"));
                    }
                    items.push(MenuItem::new(command::REMOVE, Some(icon::TRASH), tr("압축파일에서 삭제", "Delete from archive")).hint("Del"));
                }
            }
            Place::Folder(_) => {
                if archives_only {
                    items.push(MenuItem::new(command::EXTRACT, Some(icon::ZIP), tr("알아서 풀기", "Extract")));
                    items.push(MenuItem::new(command::EXTRACT_DELETE, Some(icon::TRASH), tr("풀고 삭제", "Extract and delete")));
                    items.push(MenuItem::new(command::EXTRACT_TO, Some(icon::EXPORT), tr("다른 곳에 풀기…", "Extract to…")));
                    items.push(MenuItem::separator());
                }
                items.push(MenuItem::new(command::COMPRESS, Some(icon::ADD), tr("압축하기…", "Compress…")));
                items.extend(convert);
                if can_join(picked) {
                    items.push(MenuItem::new(command::CONCAT, Some(icon::ADD), tr("동영상 이어 붙이기…", "Join videos…")));
                }
                items.push(MenuItem::new(command::COPY, Some(icon::COPY), tr("복사", "Copy")).hint("Ctrl+C"));
                items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER), tr("탐색기에서 보기", "Show in Explorer")));
                items.push(MenuItem::separator());
                items.push(MenuItem::new(command::REMOVE, Some(icon::TRASH), tr("휴지통으로 보내기", "Move to Recycle Bin")).hint("Del"));
            }
        }
        items
    }

    /// The path in full: where the outermost archive is, those inside of it, and the folders in there.
    fn full_path(&self) -> String {
        let Place::Archive(bundle) = &self.place else { return self.place.path().to_string_lossy().into_owned() };
        let mut parts = Vec::new();
        let mut at = self.content.folder;
        while at != 0 {
            let folder = self.content.tree.get(at);
            parts.push(folder.name.clone());
            at = folder.parent;
        }
        parts.push(path_of(bundle));
        parts.reverse();
        parts.join("\\")
    }

    /// What a button of the toolbar opens.
    fn tool_menu(&self, menu: u32, config: &Config) -> Vec<MenuItem> {
        let mut facts = self.facts(config);
        let in_archive = facts.at == Where::Archive;
        match menu {
            command::MENU_EXTRACT => {
                let all = menu_item(&facts, command::EXTRACT_ALL, Some(icon::ZIP), "");
                // Without anything chosen, the same command would mean all of it.
                let chosen = menu_item(&facts, command::EXTRACT, Some(icon::EXPORT), if facts.chosen > 0 { "" } else { tr("풀 항목을 선택하세요", "Select what to extract") });
                let chosen = in_archive.then(|| chosen.enabled(facts.chosen > 0));
                let delete = menu_item(&facts, command::EXTRACT_DELETE, Some(icon::TRASH), "");
                spaced(std::iter::once(all).chain(chosen).chain([delete]))
            }
            command::MENU_PACK => vec![menu_item(&facts, command::PACK_FILES, Some(icon::DOCUMENT), "Ctrl+N"), menu_item(&facts, command::PACK_FOLDER, Some(icon::FOLDER), "")],
            command::MENU_ENCODING => encodings(self.bundle().and_then(|bundle| bundle.code_page)),
            _ => {
                if let (Ok(_), true) = (facts.films, in_archive) {
                    let effort = self.next_film().and_then(|film| self.effort(film, config, util::memory().1));
                    facts.films = effort.map_or(facts.films, |effort| Ok(effort.words()));
                }
                let gallery = self.is_gallery(config);
                let mut items = vec![menu_item(&facts, command::AS_LIST, None, "").checked(!gallery), menu_item(&facts, command::AS_GALLERY, None, "").checked(gallery)];
                items.push(MenuItem::separator());
                items.extend(self.orders(in_archive));
                items.push(MenuItem::separator());
                items.push(menu_item(&facts, command::LOOK, Some(icon::PICTURE), ""));
                items.push(menu_item(&facts, command::READ, Some(icon::BOOK), ""));
                items.push(menu_item(&facts, command::WATCH, Some(icon::PLAY), ""));
                items.push(menu_item(&facts, command::ELSEWHERE, Some(icon::DOCUMENT), ""));
                if in_archive {
                    items.push(MenuItem::separator());
                    items.push(menu_item(&facts, command::UNLOCK, Some(icon::LOCK), ""));
                    items.push(menu_item(&facts, command::COMMENT, Some(icon::DOCUMENT), ""));
                    items.push(menu_item(&facts, command::ARCHIVE_INFO, Some(icon::INFO), "Alt+Enter"));
                } else {
                    items.push(menu_item(&facts, command::PRIVATE, Some(icon::EYE_OFF), ""));
                    items.push(MenuItem::separator());
                }
                items.push(menu_item(&facts, command::REVEAL, Some(icon::FOLDER), ""));
                items.push(menu_item(&facts, command::SELECT_ALL, None, "Ctrl+A"));
                items
            }
        }
    }

    /// What the list can be sorted by.
    fn orders(&self, with_extra: bool) -> impl Iterator<Item = MenuItem> + use<> {
        const ORDERS: [(u32, Column, Text); 7] = [
            (command::BY_NAME, Column::Name, Text("이름순", "By name")),
            (command::BY_DATE, Column::Modified, Text("날짜순", "By date")),
            (command::BY_SIZE, Column::Size, Text("크기순", "By size")),
            (command::BY_PACKED, Column::Packed, Text("압축 크기순", "By packed size")),
            (command::BY_RATIO, Column::Ratio, Text("압축률순", "By ratio")),
            (command::BY_METHOD, Column::Method, Text("압축 방식순", "By method")),
            (command::BY_CRC, Column::Crc, Text("CRC순", "By CRC")),
        ];
        let current = self.content.column;
        ORDERS.into_iter().filter(move |(_, column, _)| with_extra || !column.is_extra()).map(move |(command, column, label)| MenuItem::new(command, None, label.get()).checked(current == column))
    }

    fn general_menu(&self, design: Design) -> Vec<MenuItem> {
        let mut items = Vec::new();
        match &self.place {
            Place::Archive(bundle) => {
                if bundle.is_locked() {
                    items.push(MenuItem::new(command::UNLOCK, Some(icon::LOCK), tr("암호 입력…", "Enter password…")));
                }
                if bundle.can_change() {
                    items.push(MenuItem::new(command::ADD, Some(icon::ADD), tr("파일 추가…", "Add files…")));
                }
                items.push(MenuItem::new(command::TEST, Some(icon::TEST), tr("이상 없는지 검사", "Test for errors")));
                if !bundle.info.comment.trim().is_empty() {
                    items.push(MenuItem::new(command::COMMENT, Some(icon::DOCUMENT), tr("설명 보기", "View comment")));
                }
                items.push(MenuItem::new(command::ARCHIVE_INFO, Some(icon::INFO), tr("압축파일 정보", "Archive info")).hint("Alt+Enter"));
                if bundle.inside.is_none() {
                    items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER), tr("탐색기에서 보기", "Show in Explorer")));
                }
            }
            Place::Folder(_) => {
                items.push(MenuItem::new(command::COMPRESS, Some(icon::ADD), tr("이 폴더 압축하기…", "Compress this folder…")));
                items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER), tr("탐색기에서 보기", "Show in Explorer")));
                items.push(MenuItem::new(command::RELOAD, Some(icon::REFRESH), tr("새로 고침", "Refresh")).hint("F5"));
            }
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new(command::SELECT_ALL, None, tr("모두 선택", "Select all")).hint("Ctrl+A"));
        items.push(MenuItem::separator());
        items.extend(self.orders(design == Design::Classic && self.bundle().is_some()));
        items
    }

    fn menus(&mut self, ui: &mut Ui, common: &mut Common, go: &mut Option<Go>) {
        let Some(menu) = &mut self.menu else { return };
        match menu.frame(ui) {
            MenuResult::Open => {}
            MenuResult::Closed => self.menu = None,
            MenuResult::Chosen(command @ command::COLUMN..=command::RESET_COLUMNS) => {
                self.menu = None;
                self.change_columns(command, &mut common.config);
            }
            MenuResult::Chosen(command) => {
                self.menu = None;
                // The menu may have been made with settings of another window. The design is the one that can be seen.
                *go = self.command(command, &Config { design: common.config.design, ..Config::load() });
            }
        }
        ui.s.animating |= self.menu.is_none();
    }

    // ---- bottom bar ----

    fn foot(&mut self, ui: &mut Ui, area: Rect, config: &Config, go: &mut Option<Go>) {
        let (c, t) = (ui.c, ui.t);
        let picked = self.content.picked;
        let some = picked.entries > 0;
        // Whether a film has to be unpacked can be seen before somebody plays it.
        let film = if self.films.is_empty() && self.songs.is_empty() || !plays_here(config) { None } else { self.next_film() };
        let free = film.map(|_| self.free_memory(ui.s.time));
        let effort = film.zip(free).and_then(|(film, free)| self.effort(film, config, free));
        let buttons = self.foot_buttons(config, effort);
        let width = |ui: &Ui, label: &str, small: bool| if small { 40.0 } else { ui.button_width(label, true) };
        let mut shrunk = 0;
        loop {
            let mut left = shrunk;
            let total: f32 = buttons
                .iter()
                .map(|(_, _, label, may)| {
                    let small = *may && left > 0;
                    left -= small as usize;
                    width(ui, label, small) + 8.0
                })
                .sum();
            if area.w - total > 190.0 || shrunk > buttons.len() {
                break;
            }
            shrunk += 1;
        }
        let mut row = area.center(area.w, 38.0);
        let mut left = shrunk;
        for (i, (command, glyph, label, may)) in buttons.into_iter().enumerate() {
            let small = may && left > 0;
            left -= small as usize;
            let rect = row.cut_right(width(ui, label, small), 8.0);
            let look = if i == 0 { Look::Primary } else { Look::Normal };
            let effort = effort.filter(|_| command == command::WATCH);
            if ui.button_colored(("foot", command), rect, Some(glyph), if small { "" } else { label }, look, effort.map(|e| e.tone(&t))) {
                *go = self.command(command, config);
            }
            let tip = match effort {
                Some(effort) if small => format!("{label}\n{}", effort.reason()),
                Some(effort) => effort.reason().to_string(),
                None if small => label.to_string(),
                None => String::new(),
            };
            ui.tip(id(("foot-tip", command)), rect, ui.is_over(rect), &tip);
        }

        let mut rows = row.center(row.w, 42.0);
        let (first, second) = self.notes(some, config);
        let bad = matches!((&self.forecast, self.bundle()), (Some(Ok(f)), Some(b)) if !some && f.free.is_some_and(|free| free < b.info.unpacked_size()));
        if second.is_empty() {
            c.text(rows, &first, BODY, Align::Left, t.dim);
        } else {
            c.text(rows.cut_top(22.0, 0.0), &first, BODY, Align::Left, t.text);
            c.text(rows, &second, SMALL, Align::Left, if bad { t.danger } else { t.dim });
        }
    }

    /// From right to left: command, symbol, label, whether it may shrink to its symbol. `effort` is that of the film to play.
    fn foot_buttons(&self, config: &Config, effort: Option<Effort>) -> Vec<(u32, char, &'static str, bool)> {
        let picked = &self.content.picked;
        let some = picked.entries > 0;
        let folder_has_pictures = self.content.all.pictures > 0;
        let mut buttons = Vec::new();
        match &self.place {
            Place::Archive(bundle) => {
                let is_book = is_book_file(&bundle.info.path);
                if is_book {
                    buttons.push((command::READ, icon::BOOK, tr("읽기", "Read"), false));
                }
                buttons.push((command::EXTRACT, icon::ZIP, if some { tr("선택한 것만 풀기", "Extract selected") } else { tr("알아서 풀기", "Extract") }, false));
                buttons.push((command::EXTRACT_TO, icon::EXPORT, tr("다른 곳에 풀기", "Extract to"), true));
                if bundle.inside.is_none() && !is_book {
                    buttons.push((command::EXTRACT_DELETE, icon::TRASH, if some { tr("전부 풀고 삭제", "Extract all and delete") } else { tr("풀고 삭제", "Extract and delete") }, false));
                }
                if let Some(effort) = effort {
                    buttons.push((command::WATCH, icon::PLAY, effort.label(), true));
                }
                if self.has_pictures {
                    buttons.push((command::LOOK, icon::PICTURE, tr("사진 보기", "View pictures"), true));
                }
            }
            Place::Folder(_) if some && picked.archives == picked.entries => {
                buttons.push((command::EXTRACT, icon::ZIP, tr("알아서 풀기", "Extract"), false));
                buttons.push((command::EXTRACT_TO, icon::EXPORT, tr("다른 곳에 풀기", "Extract to"), true));
                buttons.push((command::EXTRACT_DELETE, icon::TRASH, tr("풀고 삭제", "Extract and delete"), false));
            }
            Place::Folder(_) if some => {
                if self.has_chosen_book(config) {
                    buttons.push((command::READ, icon::BOOK, tr("읽기", "Read"), false));
                }
                if is_only_media(picked) && plays_here(config) {
                    buttons.push((command::WATCH, icon::PLAY, tr("재생", "Play"), false));
                }
                buttons.push((command::COMPRESS, icon::ZIP, tr("압축하기", "Compress"), false));
                if picked.pictures > 0 {
                    buttons.push((command::LOOK, icon::PICTURE, tr("사진 보기", "View pictures"), true));
                }
                buttons.push((command::REMOVE, icon::TRASH, tr("휴지통으로", "Recycle Bin"), true));
            }
            Place::Folder(_) => {
                if folder_has_pictures {
                    buttons.push((command::LOOK, icon::PICTURE, tr("사진 보기", "View pictures"), false));
                }
                if has_media(&self.content.all) && plays_here(config) {
                    buttons.push((command::WATCH, icon::PLAY, tr("재생", "Play"), folder_has_pictures));
                }
                buttons.push((command::COMPRESS, icon::ZIP, tr("이 폴더 압축", "Compress folder"), true));
            }
        }
        buttons
    }

    /// "3개 선택 · 14.8 MB"
    fn selection(&self) -> String {
        let picked = &self.content.picked;
        let size = if picked.bytes > 0 { format!(" · {}", format_size(picked.bytes)) } else { String::new() };
        trf!("{}개 선택{size}", "{} selected{size}", format_count(picked.entries as u64))
    }

    /// Where the archive would be extracted to, or what is selected in it. `None` as long as nobody knows.
    fn destination(&self, bundle: &Bundle, some: bool, config: &Config) -> Option<String> {
        let folder = |name: &str| trf!("‘{name}’ 폴더에 풉니다", "To folder ‘{name}’");
        if some {
            let as_it_is = self.content.chosen.len() == 1 || config.new_folder == NewFolder::Never;
            return Some(match &config.extract_to {
                _ if !as_it_is => folder(&bundle.info.base_name()),
                Some(place) => folder(&folder_name(place)),
                None => tr("압축파일이 있는 곳에 풉니다", "To where the archive is").into(),
            });
        }
        let Some(Ok(forecast)) = &self.forecast else { return None };
        let name = folder_name(&forecast.output);
        Some(match &forecast.place {
            Some(place) => trf!("‘{place}’ 안에 ‘{name}’{} 풉니다", if forecast.is_file { " 파일로" } else { " 폴더로" }; "To ‘{name}’ in ‘{place}’"),
            None if forecast.is_file => trf!("‘{name}’ 파일로 풉니다", "To file ‘{name}’"),
            None => folder(&name),
        })
    }

    /// What is selected and where it would go.
    fn notes(&self, some: bool, config: &Config) -> (String, String) {
        match &self.place {
            Place::Folder(folder) => {
                let free = folder.free.map(|f| trf!("남은 공간 {}", "{} free", format_size(f))).unwrap_or_default();
                if some { (self.selection(), free) } else { (free, String::new()) }
            }
            Place::Archive(bundle) => {
                let place = self.destination(bundle, some, config).unwrap_or_default();
                if some {
                    return (self.selection(), place);
                }
                let Some(Ok(forecast)) = &self.forecast else { return Default::default() };
                let needed = bundle.info.unpacked_size();
                let second = match forecast.free {
                    Some(free) if free < needed => trf!("공간이 모자랍니다 · {} 필요, {} 남음", "Needs {} · only {} free", format_size(needed), format_size(free)),
                    Some(free) => trf!("풀면 {} · 남은 공간 {}", "Uses {} · {} free", format_size(needed), format_size(free)),
                    None => trf!("풀면 {}", "Uses {}", format_size(needed)),
                };
                (place, second)
            }
        }
    }
}

fn info(place: &Place) -> Option<Arc<ArchiveInfo>> {
    match place {
        Place::Archive(bundle) => Some(bundle.info.clone()),
        Place::Folder(_) => None,
    }
}

fn films_and_songs(place: &Place) -> (Vec<u32>, Vec<u32>) {
    match place {
        Place::Archive(bundle) => (bundle.tree.videos_below(0), bundle.tree.songs_below(0)),
        Place::Folder(_) => Default::default(),
    }
}

/// Whether the player is there for it.
fn is_played(kind: Kind) -> bool {
    matches!(kind, Kind::Video | Kind::Audio)
}

fn has_media(sum: &Totals) -> bool {
    sum.videos + sum.songs > 0
}

/// What all of them are, if it is the same and can become another format. This is asked in every frame, so it goes by their names alone. See
/// [`convert`] for animated pictures.
fn convertible_kind(sum: &Totals) -> Option<ConvertKind> {
    match sum.entries {
        0 => None,
        all if sum.pictures == all => Some(ConvertKind::Photo),
        all if sum.videos == all => Some(ConvertKind::Video),
        all if sum.songs == all => Some(ConvertKind::Audio),
        _ => None,
    }
}

/// Whether there are several films and nothing else, which can become a single one.
fn can_join(sum: &Totals) -> bool {
    sum.entries > 1 && convertible_kind(sum) == Some(ConvertKind::Video)
}

/// Goes by the names alone as well. Only GIF files may move, and [`Go::ConvertCheckGif`] looks into them without holding up the window.
fn convert(files: Vec<PathBuf>, kind: ConvertKind) -> Go {
    let is_gif = |path: &PathBuf| path.extension().is_some_and(|ending| ending.eq_ignore_ascii_case("gif"));
    match kind {
        ConvertKind::Photo if files.iter().all(is_gif) => Go::ConvertCheckGif(files),
        ConvertKind::Photo => Go::Ask(Dialog::Convert(Box::new(ConvertForm::new(files)))),
        ConvertKind::Video | ConvertKind::Audio | ConvertKind::AnimatedGif => Go::ConvertMedia(files, kind),
    }
}

/// Films or music, and nothing else. Those two are not played together either.
fn is_only_media(sum: &Totals) -> bool {
    sum.entries > 0 && (sum.videos == sum.entries || sum.songs == sum.entries)
}

fn loader(place: &Place, waker: Waker) -> Loader {
    // One processor is left to the window. More threads than that only get in the way of each other on slow disks.
    let threads = util::cpu_count().saturating_sub(1).clamp(1, 8);
    Loader::new(place.store().clone(), threads, room_for_thumbs(), waker)
}

/// How much graphics memory thumbnails may take up. Small computers have no other memory than the usual one for that.
fn room_for_thumbs() -> usize {
    affordable(16, 64 << 20, 192 << 20)
}

/// Where an archive is extracted to without asking.
fn target(bundle: &Bundle, config: &Config) -> PathBuf {
    config.extract_to.clone().unwrap_or_else(|| bundle.home())
}

/// What is about to be extracted. Other files may be chosen as well, even before the archive.
pub fn title_of(requests: &[ExtractRequest]) -> String {
    match requests {
        [one] => one.archive.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        _ => trf!("압축파일 {}개", requests.len(); "{}", many(requests.len() as u64, "archive")),
    }
}

/// "D:\" has no name of its own.
fn folder_name(folder: &Path) -> String {
    folder.file_name().unwrap_or(folder.as_os_str()).to_string_lossy().into_owned()
}

/// Works out in the background where an archive would be extracted to.
fn forecast(place: &Place, waker: Waker) -> Option<Result<Forecast, Task<Forecast>>> {
    let Place::Archive(bundle) = place else { return None };
    let (info, config) = (bundle.info.clone(), Config::load());
    let target = target(bundle, &config);
    Some(Err(Task::start(waker, move || foresee(&info, &config, &target))))
}

fn foresee(info: &ArchiveInfo, config: &Config, target: &Path) -> Forecast {
    let (output, is_file) = preview(info, &extract_options(config, target));
    let place = config.extract_to.as_ref().filter(|_| output != target).map(|f| folder_name(f));
    Forecast { output, is_file, place, free: free_space(target) }
}

/// Where an archive is: the outermost one, and those inside of it. An inner archive lies in a temporary folder, which is nobody's business.
fn path_of(bundle: &Bundle) -> String {
    let (mut own, mut parts) = (bundle, Vec::new());
    while let Some(inside) = &own.inside {
        parts.push(if inside.member.is_empty() { own.info.file_name() } else { inside.member.replace('/', "\\") });
        own = &inside.outer;
    }
    parts.push(own.info.path.to_string_lossy().into_owned());
    parts.reverse();
    parts.join("\\")
}

/// Name, date and size in a row. Narrow windows go without the date.
fn column_places(mut row: Rect) -> [Rect; 3] {
    row = row.inset_xy(10.0, 0.0);
    let size = row.cut_right(78.0, 18.0);
    let modified = if row.w > 380.0 { row.cut_right(118.0, 18.0) } else { Rect { w: 0.0, ..row } };
    [row, modified, size]
}

/// Puts a line above everything dangerous.
pub fn spaced(items: impl Iterator<Item = MenuItem>) -> Vec<MenuItem> {
    items.flat_map(|item| command::is_dangerous(item.id).then(MenuItem::separator).into_iter().chain([item])).collect()
}

/// Room at both sides of a column in the classic design.
pub const CELL: f32 = 7.0;

/// How large things at the beginning of a row are.
struct NameSizes {
    slot: f32,
    gap: f32,
    picture: f32,
    symbol: f32,
}

fn heading(column: Column) -> &'static str {
    match column {
        Column::Name => tr("이름", "Name"),
        Column::Size => tr("크기", "Size"),
        Column::Packed => tr("압축 크기", "Packed"),
        Column::Ratio => tr("압축률", "Ratio"),
        Column::Modified => tr("수정한 날짜", "Modified"),
        Column::Method => tr("압축 방식", "Method"),
        Column::Crc => "CRC",
    }
}

/// Numbers stand below each other.
fn is_right(column: Column) -> bool {
    matches!(column, Column::Size | Column::Packed | Column::Ratio | Column::Crc)
}

fn encodings(current: Option<u32>) -> Vec<MenuItem> {
    ENCODINGS.iter().enumerate().map(|(i, (code_page, name))| MenuItem::new(command::ENCODING + i as u32, None, name.get()).checked(*code_page == current)).collect()
}

/// A command as the menus of the classic design show it. What cannot be used says why where the shortcut would be.
pub fn menu_item(facts: &Facts, command: u32, glyph: Option<char>, hint: &str) -> MenuItem {
    let why = facts.why_not(command);
    MenuItem::new(command, glyph, facts.label(command)).hint(why.unwrap_or(hint)).enabled(why.is_none())
}

/// "폴더 2개 · 파일 35개 · 14.8 MB"
fn describe(all: &Totals, deep: bool) -> String {
    let own_files = all.entries - all.folders;
    let files = if deep { all.files } else { own_files as u64 };
    let mut parts = Vec::new();
    if all.folders > 0 {
        parts.push(trf!("폴더 {}개", format_count(all.folders as u64); "{}", many(all.folders as u64, "folder")));
    }
    if all.pictures > 0 && all.pictures == own_files && all.folders == 0 {
        parts.push(trf!("사진 {}장", format_count(all.pictures as u64); "{}", many(all.pictures as u64, "picture")));
    } else if files > 0 {
        parts.push(trf!("파일 {}개", format_count(files); "{}", many(files, "file")));
    }
    if all.bytes > 0 {
        parts.push(format_size(all.bytes));
    }
    parts.join("  ·  ")
}

/// "ZIP", "TAR.GZ", "RAR"
pub fn format_label(format: &str) -> String {
    match format {
        "Rar5" => "RAR".into(),
        "zstd" => "ZST".into(),
        "gzip" => "GZ".into(),
        "bzip2" => "BZ2".into(),
        other => other.to_uppercase(),
    }
}

/// Whether a file on disk is something this program opens itself.
pub fn is_ours(path: &Path, config: &Config) -> bool {
    let name = path.to_string_lossy();
    let is_film = || {
        let size = path.metadata().map_or(0, |m| m.len());
        is_played(kind_of_file(&name, size)) && plays_here(config)
    };
    path.is_dir() || matches!(kind_of(&name), Kind::Image | Kind::Archive | Kind::Book) || opens_here(&name, config) || is_film()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::rc::Rc;

    use crate::columns::{usual_width, LEAST_NAME};
    use crate::config::ColumnWidths;
    use crate::convert::tests::gif;

    use dz_engine::create::{Entry, Kind as Format, Level};
    use dz_engine::{Archive, OpenOptions};

    use crate::gfx::{self, Canvas};
    use crate::place::Inside;
    use crate::session::{Session, WindowSession};
    use crate::store::Store;
    use crate::stream::tests::{film, Folder};
    use crate::style::UiStyle;
    use crate::theme::DARK;
    use crate::tree::Tree;
    use crate::ui::State;

    fn open(path: &Path) -> Arc<ArchiveInfo> {
        Archive::open(path, &OpenOptions::default()).unwrap().info.clone()
    }

    #[test]
    fn thumbnails_only_fade_in_where_somebody_has_waited() {
        // Whether it is there, by time and number of the frame.
        let follow = |frames: &[(bool, f64, u64)]| {
            let mut arrival = None;
            let shown = |(has_come, now, frame): &(bool, f64, u64)| {
                let (next, shown) = Arrival::next(arrival, *has_come, *now, *frame);
                arrival = Some(next);
                shown
            };
            frames.iter().map(shown).collect::<Vec<_>>()
        };
        // It was there from the beginning, or came at once.
        assert_eq!(follow(&[(true, 0.0, 1)]), [1.0]);
        assert_eq!(follow(&[(false, 0.0, 1), (true, 0.05, 2)]), [0.0, 1.0]);
        // Nothing moves while the window waits, so there may be a long time between two frames.
        let shown = follow(&[(false, 0.0, 1), (true, 3.0, 2), (true, 3.04, 3), (true, 3.1, 4)]);
        assert!(shown[..2] == [0.0, 0.0] && (shown[2] - 0.5).abs() < 0.01 && shown[3] == 1.0, "{shown:?}");
        // An empty place that was scrolled away in the meantime has not been looked at.
        assert_eq!(follow(&[(false, 0.0, 1), (true, 3.0, 9)]), [0.0, 1.0]);
        // Whoever has seen it once does not see it come again, even if it had to be loaded anew.
        assert_eq!(follow(&[(true, 0.0, 1), (true, 90.0, 5000), (false, 91.0, 5001), (true, 95.0, 5002)]), [1.0, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn it_shows_whether_a_film_has_to_be_unpacked() {
        let dir = Folder::new("effort");
        let film = dir.write("영화.mp4", film(100_000));
        let pack = |name, kind, level| open(&dir.pack(std::slice::from_ref(&film), name, kind, |o| o.level = level));
        let effort = |info: &ArchiveInfo, room| Effort::of(&info.items[0], info, room);
        // That needs no memory at all.
        assert_eq!(effort(&pack("stored.zip", Format::Zip, Level::Store), 0), Effort::Nothing);
        let deflated = pack("deflated.zip", Format::Zip, Level::Fast);
        assert_eq!([100_000, 99_999].map(|room| effort(&deflated, room)), [Effort::Memory, Effort::Disk]);
        // Only 7-Zip knows where something is in there, even if it is not compressed.
        assert_eq!(effort(&pack("stored.7z", Format::SevenZip, Level::Store), 1 << 30), Effort::Memory);
        let tar = |name: &str, how: &str| {
            let made = std::process::Command::new(r"C:\Windows\System32\tar.exe").current_dir(&dir.0).args([how, name, "영화.mp4"]).status();
            assert!(made.unwrap().success());
            effort(&open(&dir.0.join(name)), 0)
        };
        assert_eq!([tar("films.tar", "-cf"), tar("films.tar.gz", "-czf")], [Effort::Nothing, Effort::Done]);

        let labels = [Effort::Nothing, Effort::Done, Effort::Memory, Effort::Disk].map(Effort::label);
        assert_eq!(labels, ["바로 재생", "바로 재생", "풀면서 재생", "풀면서 재생"]);
    }

    #[test]
    fn the_button_speaks_of_the_film_that_is_played_first() {
        let dir = Folder::new("first");
        for name in ["모음/1부/가.mp4", "모음/2부/나.mp4", "모음/2부/다.mp4", "모음/3부/속/라.mp4", "모음/글.txt"] {
            dir.write(name, "x");
        }
        let info = open(&dir.pack(&[dir.0.join("모음")], "모음.zip", Format::Zip, |_| {}));
        let (tree, store) = (Arc::new(Tree::build(&info)), Arc::new(Store::files(Vec::new())));
        let bundle = Bundle { info, tree: tree.clone(), store, password: None, code_page: None, way: Vec::new(), inside: None, book: None };
        let place = Place::Archive(Rc::new(bundle));
        let node = |path: &str| (0..tree.nodes.len() as u32).find(|n| tree.path(*n) == path).unwrap();
        let cases = [
            ("", &[][..], "모음/1부/가.mp4", 3),
            ("모음/2부", &[], "모음/2부/나.mp4", 3),
            ("모음", &["모음/글.txt"], "모음/1부/가.mp4", 3),
            ("모음", &["모음/글.txt", "모음/2부/다.mp4"], "모음/2부/다.mp4", 3),
            ("모음", &["모음/2부/다.mp4", "모음/1부/가.mp4"], "모음/2부/다.mp4", 2),
            // A folder stands for what is in it, however deep that is.
            ("모음", &["모음/2부"], "모음/2부/나.mp4", 3),
            ("모음", &["모음/3부"], "모음/3부/속/라.mp4", 3),
            ("모음/3부", &[], "모음/3부/속/라.mp4", 3),
            ("모음", &["모음/2부", "모음/1부/가.mp4"], "모음/1부/가.mp4", 3),
        ]
        .map(|(folder, chosen, first, count)| (folder, chosen, first, if count == 3 { 4 } else { count }));
        for (folder, chosen, first, count) in cases {
            let shelf = Shelf::new(place.clone(), node(folder), Waker::none());
            let chosen: Vec<u32> = chosen.iter().map(|path| node(path)).collect();
            let Some(Go::Watch { nodes, at }) = shelf.watch(&chosen) else { panic!("nothing is played for {chosen:?}") };
            assert_eq!((nodes.len(), tree.path(nodes[at]).as_str()), (count, first));
            assert_eq!(shelf.first_film(&chosen), Some(nodes[at]));
        }

        // The button does not go on speaking of another one.
        let mut shelf = Shelf::new(place, 0, Waker::none());
        let mut next = |change: &dyn Fn(&mut Content)| {
            change(&mut shelf.content);
            let film = shelf.next_film();
            assert_eq!(film, shelf.first_film(&shelf.content.chosen));
            tree.path(film.unwrap())
        };
        assert_eq!(next(&|_| ()), "모음/1부/가.mp4");
        assert_eq!(next(&|c| c.enter(node("모음"))), "모음/1부/가.mp4");
        assert_eq!(next(&|c| c.select(&[node("모음/2부")])), "모음/2부/나.mp4");
        assert_eq!(next(&|c| c.clear()), "모음/1부/가.mp4");
        assert_eq!(next(&|c| c.enter(node("모음/3부"))), "모음/3부/속/라.mp4");
    }

    /// In a folder on disk nobody has looked into the other folders, so it starts with the first film in the list.
    #[test]
    fn films_of_a_folder_are_played_without_choosing_one() {
        let dir = Folder::new("folder-films");
        for name in ["b.mp4", "a.mkv", "c.txt", "0/d.mp4"] {
            dir.write(name, "x");
        }
        let shelf = Shelf::new(Place::Folder(Rc::new(crate::place::Folder::read(&dir.0).unwrap())), 0, Waker::none());
        assert_eq!(shelf.content.all.videos, 2);
        let name = |node: u32| shelf.content.tree.get(node).name.as_str();
        for chosen in [&[][..], &["0"], &["c.txt"]] {
            let chosen: Vec<u32> = shelf.content.rows.iter().copied().filter(|n| chosen.contains(&name(*n))).collect();
            let Some(Go::Watch { nodes, at }) = shelf.watch(&chosen) else { panic!("nothing is played") };
            assert_eq!((nodes.len(), name(nodes[at])), (2, "a.mkv"));
            assert_eq!(shelf.first_film(&chosen), None);
        }
    }

    /// Whoever goes to the next one gets one of the same kind.
    #[test]
    fn films_and_music_are_never_played_together() {
        let dir = Folder::new("mixed");
        for name in ["모음/1.mp3", "모음/2.mp4", "모음/3.flac", "모음/4.mkv", "모음/글.txt", "모음/앨범/5.opus"] {
            dir.write(name, "x");
        }
        let zip = dir.pack(&[dir.0.join("모음")], "모음.zip", Format::Zip, |_| {});
        let config = Config::default();
        let (films, songs) = (vec!["2.mp4", "4.mkv"], vec!["1.mp3", "3.flac"]);
        for is_packed in [false, true] {
            let mut shelf = if is_packed { archive(&zip) } else { Shelf::new(Place::Folder(Rc::new(crate::place::Folder::read(&dir.0.join("모음")).unwrap())), 0, Waker::none()) };
            if is_packed {
                shelf.enter(shelf.content.tree.find("모음").unwrap());
            }
            // Chapters and albums of an archive lie in several folders.
            let all_songs = if is_packed { vec!["1.mp3", "3.flac", "5.opus"] } else { songs.clone() };
            let cases = [
                (vec![], films.clone(), "2.mp4"),
                (vec!["4.mkv"], films.clone(), "4.mkv"),
                (vec!["3.flac"], all_songs.clone(), "3.flac"),
                (songs.clone(), songs.clone(), "1.mp3"),
                (vec!["1.mp3", "2.mp4", "3.flac"], songs.clone(), "1.mp3"),
            ];
            for (chosen, expected, first) in cases {
                choose(&mut shelf, &chosen);
                let Some(Go::Watch { nodes, at }) = shelf.watch(&shelf.content.chosen) else { panic!("nothing is played for {chosen:?}") };
                let name = |node: u32| shelf.content.tree.get(node).name.as_str();
                assert_eq!((nodes.iter().map(|n| name(*n)).collect::<Vec<_>>(), name(nodes[at])), (expected, first), "{is_packed} {chosen:?}");
                assert_eq!(shelf.facts(&config).films.is_ok(), media::is_there());
            }
            // Several at once with Enter, but only if they belong together.
            for (chosen, plays) in [(songs.clone(), true), (films.clone(), true), (vec!["1.mp3", "2.mp4"], false)] {
                choose(&mut shelf, &chosen);
                assert_eq!(is_only_media(&shelf.content.picked), plays, "{chosen:?}");
            }
        }
        // Where there is nothing but music, it is played without choosing any.
        let mut shelf = archive(&zip);
        shelf.enter(shelf.content.tree.find("모음/앨범").unwrap());
        let Some(Go::Watch { nodes, at }) = shelf.watch(&[]) else { panic!("nothing is played") };
        assert_eq!((nodes.len(), shelf.content.tree.get(nodes[at]).name.as_str()), (3, "5.opus"));
        assert_eq!(is_ours(&dir.0.join("모음/1.mp3"), &config), media::is_there());
        assert!(!is_ours(&dir.0.join("모음/1.mp3"), &Config { open_videos: false, ..config }));
    }

    #[test]
    fn it_foretells_a_file_with_another_name() {
        let dir = Folder::new("forecast");
        let text = dir.write("in/report.txt", "x");
        let one = open(&dir.pack(std::slice::from_ref(&text), "report.zip", Format::Zip, |_| {}));
        let two = open(&dir.pack(&[text, dir.write("in/b.txt", "x")], "two.zip", Format::Zip, |_| {}));
        let look = |info: &ArchiveInfo| {
            let forecast = foresee(info, &Config::default(), &dir.0);
            (folder_name(&forecast.output), forecast.is_file)
        };
        assert_eq!((look(&one), look(&two)), (("report.txt".into(), true), ("two".into(), false)));
        dir.write("report.txt", "old");
        assert_eq!(look(&one), ("report (2).txt".into(), true));
    }

    #[test]
    fn the_title_names_the_archive() {
        let request = |name: &str| ExtractRequest::new(Path::new(r"Q:\폴더").join(name), false);
        assert_eq!(title_of(&[request("사진.zip")]), "사진.zip");
        assert_eq!(title_of(&[request("a.zip"), request("b.7z")]), "압축파일 2개");
    }

    // ---- commands, columns and the two designs ----

    fn folder(dir: &Folder) -> Shelf {
        Shelf::new(Place::Folder(Rc::new(crate::place::Folder::read(&dir.0).unwrap())), 0, Waker::none())
    }

    pub fn bundle(path: &Path, inside: Option<Rc<Inside>>) -> Rc<Bundle> {
        let info = open(path);
        let (tree, store) = (Arc::new(Tree::build(&info)), Arc::new(Store::files(Vec::new())));
        Rc::new(Bundle { info, tree, store, password: None, code_page: None, way: Vec::new(), inside, book: None })
    }

    fn archive(path: &Path) -> Shelf {
        Shelf::new(Place::Archive(bundle(path, None)), 0, Waker::none())
    }

    /// Selects entries of the folder that is shown.
    fn choose(shelf: &mut Shelf, names: &[&str]) {
        let nodes: Vec<u32> = shelf.content.rows.iter().copied().filter(|n| names.contains(&shelf.content.tree.get(*n).name.as_str())).collect();
        assert_eq!(nodes.len(), names.len(), "{names:?}");
        shelf.content.select(&nodes);
    }

    /// The default design hides what cannot be used, so the guard behind the buttons must never refuse one that is there.
    #[test]
    fn everything_the_default_design_offers_can_be_used() {
        let dir = Folder::new("offers");
        let files: Vec<PathBuf> = ["a.jpg", "b.jpg", "c.mp4", "d.mp4", "k.mp3", "l.flac", "e.txt", "f.epub", "g.bin", "속/h.jpg"].map(|name| dir.write(name, "x")).into();
        let zip = dir.pack(&files, "a.zip", Format::Zip, |_| {});
        let plain = dir.pack(&files[8..9], "b.7z", Format::SevenZip, |_| {});
        let split = dir.pack(&[dir.write("큰 것.bin", film(300_000))], "c.zip", Format::Zip, |o| (o.level, o.volume_size) = (Level::Store, Some(100_000)));
        let book = dir.0.join("d.epub");
        std::fs::copy(&zip, &book).unwrap();
        let inner = bundle(&zip, Some(Rc::new(Inside { outer: bundle(&plain, None), member: "a.zip".into(), session: Arc::new(WindowSession::new(Session::new().unwrap())) })));
        let config = Config { no_records: false, ..Config::load() };
        let mut shelves = vec![folder(&dir), archive(&zip), archive(&plain), archive(&split), archive(&book), Shelf::new(Place::Archive(inner), 0, Waker::none())];
        let mut seen = 0;
        for shelf in &mut shelves {
            let names: Vec<String> = shelf.content.rows.iter().map(|n| shelf.content.tree.get(*n).name.clone()).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let of = |end: &str| names.iter().copied().filter(|name| name.ends_with(end)).collect::<Vec<_>>();
            let mut choices = vec![Vec::new(), names.clone(), of(".jpg"), of(".mp4"), of(".zip"), [of(".jpg"), of(".mp4")].concat(), [of(".mp4"), of(".mp3"), of(".flac")].concat(), [of(".mp3"), of(".flac")].concat()];
            choices.extend(names.iter().map(|name| vec![*name]));
            for chosen in choices {
                choose(shelf, &chosen);
                let effort = (!shelf.films.is_empty() && plays_here(&config)).then_some(Effort::Memory);
                let mut commands: Vec<u32> = shelf.foot_buttons(&config, effort).iter().map(|button| button.0).collect();
                let menus = [shelf.general_menu(Design::Default), if chosen.is_empty() { Vec::new() } else { shelf.entry_menu() }];
                commands.extend(menus.iter().flatten().map(|item| item.id).filter(|command| *command != MenuItem::separator().id));
                let facts = shelf.facts(&config);
                for command in commands {
                    assert_eq!(facts.why_not(command), None, "{command} for {chosen:?} in {}", shelf.place.name());
                    seen += 1;
                }
            }
        }
        assert!(seen > 300, "{seen}");
    }

    /// By key and by menu, for a file and for a folder.
    #[test]
    fn one_entry_of_an_archive_can_get_another_name() {
        let dir = Folder::new("shelf-rename");
        let files = [dir.write("a.txt", "x"), dir.write("b.txt", "x"), dir.write("속/c.txt", "x").parent().unwrap().to_path_buf()];
        let zip = dir.pack(&files, "a.zip", Format::Zip, |_| {});
        let secret = dir.pack(&files, "b.zip", Format::Zip, |o| o.password = Some("abc".into()));
        let config = Config::default();
        let (canvas, mut state) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default());
        let mut press = |shelf: &mut Shelf| {
            state.focus = Some(search_id());
            state.input.keys = vec![Key { code: VK_F2.0, ctrl: false, shift: false, alt: false, again: false }];
            let mut go = None;
            shelf.keys(&mut Ui::begin(&canvas, DARK, &mut state), &config, &mut go);
            go
        };
        let is_offered = |shelf: &Shelf| shelf.entry_menu().iter().any(|item| item.id == command::RENAME);
        let mut shelf = archive(&zip);
        let a = open(&zip).items.iter().find(|item| item.path == "a.txt").unwrap().index;
        for (name, entry) in [("a.txt", Entry::File(a)), ("속", Entry::Folder("속".into()))] {
            choose(&mut shelf, &[name]);
            assert!(is_offered(&shelf));
            for go in [press(&mut shelf), shelf.command(command::RENAME, &config)] {
                assert!(matches!(go, Some(Go::Ask(Dialog::Rename(form))) if form.has(&entry, name)), "{name}");
            }
        }
        for (shelf, names) in [(&mut shelf, &[][..]), (&mut archive(&zip), &["a.txt", "b.txt"]), (&mut archive(&secret), &["a.txt"]), (&mut folder(&dir), &["a.txt"])] {
            choose(shelf, names);
            assert!(press(shelf).is_none() && (names.is_empty() || !is_offered(shelf)), "{names:?}");
        }
    }

    /// Nobody has to extract them for that. Only the window looks into the archive, because it may take a while.
    #[test]
    fn files_of_one_kind_in_an_archive_can_become_another_format() {
        let dir = Folder::new("shelf-convert-packed");
        let files = ["a.jpg", "b.heic", "c.txt", "d.mp4", "e.mkv", "f.mp3", "g.flac", "속/e.png", "h.gif", "안.zip"].map(|name| dir.write(name, "x"));
        let files: Vec<PathBuf> = files.into_iter().map(|file| if file.parent() == Some(&dir.0) { file } else { file.parent().unwrap().into() }).collect();
        let secret = |o: &mut dz_engine::create::CreateOptions| o.password = Some("abc".into());
        let config = Config::default();
        for zip in [dir.pack(&files, "a.zip", Format::Zip, |_| {}), dir.pack(&files, "a.7z", Format::SevenZip, |_| {}), dir.pack(&files, "b.zip", Format::Zip, secret)] {
            let mut shelf = archive(&zip);
            for (names, kind, glyph) in [
                (&["a.jpg"][..], Some(ConvertKind::Photo), icon::PICTURE),
                (&["a.jpg", "b.heic"], Some(ConvertKind::Photo), icon::PICTURE),
                // Nobody knows by the name whether it moves.
                (&["h.gif"], Some(ConvertKind::Photo), icon::PICTURE),
                (&["d.mp4", "e.mkv"], Some(ConvertKind::Video), icon::FILM),
                (&["f.mp3"], Some(ConvertKind::Audio), icon::MUSIC),
                (&["f.mp3", "g.flac"], Some(ConvertKind::Audio), icon::MUSIC),
                (&[], None, icon::FILM),
                (&["c.txt"], None, icon::FILM),
                (&["속"], None, icon::FILM),
                (&["안.zip"], None, icon::FILM),
                (&["a.jpg", "d.mp4"], None, icon::FILM),
                (&["d.mp4", "f.mp3"], None, icon::FILM),
                (&["d.mp4", "속"], None, icon::FILM),
            ] {
                choose(&mut shelf, names);
                let offered = if names.is_empty() { None } else { shelf.entry_menu().into_iter().find(|item| item.id == command::CONVERT) };
                assert_eq!(offered.map(|item| item.glyph), kind.map(|_| Some(glyph)), "{names:?}");
                assert_eq!(shelf.facts(&config).why_not(command::CONVERT).is_none(), kind.is_some(), "{names:?}");
                match shelf.command(command::CONVERT, &config) {
                    Some(Go::ConvertEntries(nodes, found)) => assert_eq!((nodes, Some(found)), (shelf.content.chosen.clone(), kind), "{names:?}"),
                    other => assert!(other.is_none() && kind.is_none(), "{names:?}"),
                }
            }
        }
    }

    #[test]
    fn files_of_one_kind_in_a_folder_can_become_another_format() {
        let dir = Folder::new("shelf-convert");
        let files = ["a.jpg", "b.heic", "c.txt", "d.mp4", "e.mkv", "f.mp3", "g.flac", "속/e.png"].map(|name| dir.write(name, "x"));
        dir.write("still.gif", gif(1));
        dir.write("moving.GIF", gif(2));
        // Only its name says so.
        dir.write("wrong.gif", "x");
        dir.pack(&files, "a.zip", Format::Zip, |_| {});
        let config = Config::default();
        /// What opens. GIF files are only looked into after that.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Way {
            Photos,
            Media(ConvertKind),
            Gifs,
        }
        // For which files, and with which picture in the menu.
        type Opened = Option<(Way, Vec<PathBuf>, Option<char>)>;
        let look = |shelf: &mut Shelf, names: &[&str]| -> Opened {
            choose(shelf, names);
            let glyph = if names.is_empty() { None } else { shelf.entry_menu().into_iter().find(|item| item.id == command::CONVERT).map(|item| item.glyph) };
            let opened = match shelf.command(command::CONVERT, &config) {
                Some(Go::Ask(Dialog::Convert(form))) => Some((Way::Photos, form.sources().to_vec())),
                Some(Go::ConvertMedia(files, kind)) => Some((Way::Media(kind), files)),
                Some(Go::ConvertCheckGif(files)) => Some((Way::Gifs, files)),
                Some(_) => panic!("{names:?}"),
                None => None,
            };
            assert_eq!((glyph.is_some(), shelf.facts(&config).why_not(command::CONVERT).is_none()), (opened.is_some(), opened.is_some()), "{names:?}");
            opened.map(|(kind, files)| (kind, files, glyph.flatten()))
        };
        let mut shelf = folder(&dir);
        for (names, kind, glyph) in [
            (&["a.jpg"][..], Way::Photos, icon::PICTURE),
            (&["a.jpg", "b.heic"], Way::Photos, icon::PICTURE),
            (&["d.mp4"], Way::Media(ConvertKind::Video), icon::FILM),
            (&["d.mp4", "e.mkv"], Way::Media(ConvertKind::Video), icon::FILM),
            (&["f.mp3"], Way::Media(ConvertKind::Audio), icon::MUSIC),
            (&["f.mp3", "g.flac"], Way::Media(ConvertKind::Audio), icon::MUSIC),
            // Nobody has looked into them yet, whatever is in there.
            (&["moving.GIF"], Way::Gifs, icon::PICTURE),
            (&["moving.GIF", "still.gif"], Way::Gifs, icon::PICTURE),
            (&["still.gif"], Way::Gifs, icon::PICTURE),
            (&["still.gif", "wrong.gif"], Way::Gifs, icon::PICTURE),
            (&["moving.GIF", "a.jpg"], Way::Photos, icon::PICTURE),
        ] {
            let (opened, mut files, seen) = look(&mut shelf, names).unwrap_or_else(|| panic!("{names:?}"));
            files.sort();
            let mut wanted: Vec<PathBuf> = names.iter().map(|name| dir.0.join(name)).collect();
            wanted.sort();
            assert_eq!((opened, files, seen), (kind, wanted, Some(glyph)), "{names:?}");
        }
        for others in [
            &[][..], &["c.txt"], &["속"], &["a.zip"], &["a.jpg", "c.txt"], &["a.jpg", "속"], &["a.jpg", "a.zip"], &["a.jpg", "d.mp4"], &["d.mp4", "f.mp3"], &["moving.GIF", "d.mp4"],
            &["d.mp4", "속"], &["f.mp3", "c.txt"],
        ] {
            assert_eq!(look(&mut shelf, others), None, "{others:?}");
        }
    }

    #[test]
    fn several_films_in_a_folder_can_be_joined() {
        let dir = Folder::new("shelf-join");
        let files = ["a.jpg", "b.mp4", "c.mkv", "d.mov", "e.mp3", "f.mp3", "속/g.mp4"].map(|name| dir.write(name, "x"));
        let zip = dir.pack(&files, "a.zip", Format::Zip, |_| {});
        let config = Config::default();
        let look = |shelf: &mut Shelf, names: &[&str]| {
            choose(shelf, names);
            let menu: Vec<u32> = if names.is_empty() { Vec::new() } else { shelf.entry_menu().iter().map(|item| item.id).collect() };
            // Right below the other one.
            let is_offered = menu.iter().position(|id| *id == command::CONCAT).inspect(|at| assert_eq!(menu[at - 1], command::CONVERT)).is_some();
            let opened = match shelf.command(command::CONCAT, &config) {
                Some(Go::ConcatVideos(files)) => Some(files),
                Some(_) => panic!("{names:?}"),
                None => None,
            };
            assert_eq!((is_offered, shelf.facts(&config).why_not(command::CONCAT).is_none()), (opened.is_some(), opened.is_some()), "{names:?}");
            opened
        };
        let mut shelf = folder(&dir);
        for names in [&["b.mp4", "c.mkv"][..], &["b.mp4", "c.mkv", "d.mov"]] {
            // In the order in which they are shown.
            assert_eq!(look(&mut shelf, names), Some(names.iter().map(|name| dir.0.join(name)).collect()));
        }
        for others in [&[][..], &["b.mp4"], &["a.jpg", "b.mp4"], &["a.jpg", "b.mp4", "c.mkv"], &["b.mp4", "e.mp3"], &["e.mp3", "f.mp3"], &["b.mp4", "c.mkv", "속"], &["b.mp4", "a.zip"]] {
            assert_eq!(look(&mut shelf, others), None, "{others:?}");
        }
        assert_eq!(look(&mut archive(&zip), &["b.mp4", "c.mkv"]), None);
    }

    #[test]
    fn the_guard_stops_what_is_not_offered() {
        let dir = Folder::new("guard");
        let zip = dir.pack(&[dir.write("a.txt", "x")], "a.zip", Format::Zip, |_| {});
        let config = Config::default();
        let mut shelf = archive(&zip);
        for command in [command::REMOVE, command::COPY, command::LOOK, command::WATCH, command::READ, command::UNLOCK, command::COMMENT, command::COMPRESS, command::ENCODING, command::MENU_ENCODING] {
            assert!(shelf.command(command, &config).is_none() && shelf.menu.is_none(), "{command}");
        }
        assert!(matches!(shelf.command(command::OPEN_FILE, &config), Some(Go::PickFile)));
        assert!(matches!(shelf.command(command::PACK_FOLDER, &config), Some(Go::PickSources { folder: true })));
        choose(&mut shelf, &["a.txt"]);
        assert!(matches!(shelf.command(command::REMOVE, &config), Some(Go::Ask(_))));
        // All of it, whatever is selected.
        for (command, is_part) in [(command::EXTRACT, true), (command::EXTRACT_ALL, false)] {
            let Some(Go::Jobs(jobs)) = shelf.command(command, &config) else { panic!("nothing is extracted") };
            assert!(matches!(jobs.as_slice(), [Request::Extract(request)] if request.selection.is_some() == is_part));
        }
        let mut shelf = folder(&dir);
        choose(&mut shelf, &["a.txt", "a.zip"]);
        assert!(shelf.command(command::EXTRACT_DELETE, &config).is_none() && shelf.command(command::ARCHIVE_INFO, &config).is_none());
        choose(&mut shelf, &["a.zip"]);
        assert!(matches!(shelf.command(command::EXTRACT_DELETE, &config), Some(Go::Jobs(jobs)) if jobs.len() == 1));
    }

    /// Whether the question where to extract to also asks about deleting the archive. That is seen by what the keyboard can reach.
    fn asks_about_deleting(shelf: &mut Shelf, config: &Config) -> bool {
        let Some(Go::Ask(mut dialog)) = shelf.command(command::EXTRACT_TO, config) else { panic!("nobody is asked where to extract to") };
        assert!(matches!(dialog, Dialog::Extract(_)));
        let (canvas, mut state, mut common) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default(), Common::sample(config.clone()));
        let mut reaches = |key: &str| {
            state.focus = Some(id(key));
            let mut ui = Ui::begin(&canvas, DARK, &mut state);
            assert!(dialog.frame(&mut ui, &mut common).is_none());
            ui.end();
            state.focus.is_some()
        };
        assert!(reaches("new-folder"));
        reaches("then-delete")
    }

    #[test]
    fn a_book_is_never_deleted_after_it_was_extracted() {
        let dir = Folder::new("may-delete");
        let zip = dir.pack(&[dir.write("a.txt", "x"), dir.write("b.txt", "x")], "a.zip", Format::Zip, |_| {});
        let book = dir.0.join("b.epub");
        std::fs::copy(&zip, &book).unwrap();
        let config = Config::default();
        assert!(asks_about_deleting(&mut archive(&zip), &config));
        // Nothing is selected, so all of the book is extracted.
        let mut shelf = archive(&book);
        assert!(shelf.content.chosen.is_empty() && !shelf.may_delete(&config));
        assert!(!asks_about_deleting(&mut shelf, &config));
        // The rest of it would be lost.
        for path in [&zip, &book] {
            let mut shelf = archive(path);
            choose(&mut shelf, &["a.txt"]);
            assert!(!asks_about_deleting(&mut shelf, &config), "{path:?}");
        }
        // It is only a copy of what is in the other one.
        let inside = Inside { outer: bundle(&zip, None), member: "a.zip".into(), session: Arc::new(WindowSession::new(Session::new().unwrap())) };
        assert!(!asks_about_deleting(&mut Shelf::new(Place::Archive(bundle(&zip, Some(Rc::new(inside)))), 0, Waker::none()), &config));
        let mut shelf = folder(&dir);
        choose(&mut shelf, &["a.zip"]);
        assert!(asks_about_deleting(&mut shelf, &config));
    }

    /// Looking through a folder must not download everything in it.
    #[test]
    fn pictures_in_the_cloud_have_no_thumbnails_until_somebody_opens_them() {
        let _imaging = crate::decode::ImagingThread::new();
        // The second time, it only goes there when the folder is open already.
        for is_late in [false, true] {
            let dir = Folder::new("shelf-cloud");
            let picture = gfx::png(&gfx::Pixels { width: 40, height: 30, data: vec![0x80; 40 * 30 * 4] }).unwrap();
            for name in ["a.png", "b.png", "c.png"] {
                dir.write(name, &picture);
            }
            let put_in_cloud = || crate::tree::tests::put_in_cloud(&dir.0.join("b.png"));
            if !is_late {
                put_in_cloud();
            }
            let mut shelf = folder(&dir);
            shelf.grid.w = 128.0;
            let store = shelf.place.store().clone();
            let id = |shelf: &Shelf, name: &str| shelf.place.picture_id(shelf.content.rows.iter().copied().find(|n| shelf.content.tree.get(*n).name == name).unwrap()).unwrap();
            let [a, b, c] = ["a.png", "b.png", "c.png"].map(|name| id(&shelf, name));
            assert_eq!(store.is_in_cloud(b), !is_late);
            put_in_cloud();
            let (canvas, mut state) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default());
            let mut look = |shelf: &mut Shelf, visible: std::ops::Range<usize>, wanted: &[u32]| {
                for _ in 0..1000 {
                    canvas.begin(Color::BLACK);
                    let mut ui = Ui::begin(&canvas, DARK, &mut state);
                    shelf.request_thumbs(&ui, visible.clone(), true);
                    ui.end();
                    canvas.end(false).unwrap();
                    let thumbs = shelf.thumbs.as_mut().unwrap();
                    if !thumbs.is_loading() && wanted.iter().all(|id| thumbs.small(*id).is_some()) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                [a, b, c].map(|id| shelf.thumbs.as_mut().unwrap().small(id).is_some())
            };
            // The last one is loaded in advance, and then all of them can be seen.
            assert_eq!((look(&mut shelf, 0..2, &[a, c]), store.is_in_cloud(b), store.reads()), ([true, false, true], true, 2));
            assert_eq!((look(&mut shelf, 0..3, &[a, c]), store.is_in_cloud(b), store.reads()), ([true, false, true], true, 2));
            assert!(crate::tree::tests::is_away(&dir.0.join("b.png")));
            // Once somebody has opened it, it is like all others.
            assert_eq!(*store.read(b, &Default::default()).unwrap(), picture);
            assert_eq!((look(&mut shelf, 0..3, &[a, b, c]), store.is_in_cloud(b)), ([true; 3], false));
        }
    }

    #[test]
    fn a_folder_with_the_name_of_a_book_cannot_be_read() {
        let dir = Folder::new("manual");
        for name in ["manual.pdf/a.bin", "manual.txt/a.bin", "real.pdf", "real.txt", "real.epub"] {
            dir.write(name, "x");
        }
        let config = Config::default();
        let mut shelf = folder(&dir);
        for (name, reads) in [("manual.pdf", false), ("manual.txt", false), ("real.pdf", true), ("real.txt", true), ("real.epub", true)] {
            choose(&mut shelf, &[name]);
            assert_eq!(shelf.facts(&config).why_not(command::READ).is_none(), reads, "{name}");
            assert_eq!(shelf.foot_buttons(&config, None).iter().any(|button| button.0 == command::READ), reads, "{name}");
        }
        choose(&mut shelf, &["manual.pdf"]);
        assert!(shelf.command(command::READ, &config).is_none());
    }

    #[test]
    fn menus_of_the_toolbar_say_what_is_missing() {
        let dir = Folder::new("tool-menus");
        let zip = dir.pack(&[dir.write("a.txt", "x")], "a.zip", Format::Zip, |_| {});
        let book = dir.0.join("b.epub");
        std::fs::copy(&zip, &book).unwrap();
        let config = Config { design: Design::Classic, ..Config::default() };
        let items = |shelf: &mut Shelf, menu| shelf.tool_menu(menu, &config).into_iter().map(|item| (item.id, item.enabled, item.hint)).collect::<Vec<_>>();
        let line = || (u32::MAX, false, String::new());
        let mut shelf = archive(&zip);
        let extract = |chosen: bool, why: &str| {
            let missing = if chosen { "" } else { "풀 항목을 선택하세요" };
            vec![(command::EXTRACT_ALL, true, String::new()), (command::EXTRACT, chosen, missing.into()), line(), (command::EXTRACT_DELETE, why.is_empty(), why.into())]
        };
        assert_eq!(items(&mut shelf, command::MENU_EXTRACT), extract(false, ""));
        choose(&mut shelf, &["a.txt"]);
        assert_eq!(items(&mut shelf, command::MENU_EXTRACT), extract(true, ""));
        assert_eq!(items(&mut archive(&book), command::MENU_EXTRACT), extract(false, "전자책에는 쓸 수 없습니다"));
        let mut shelf = folder(&dir);
        choose(&mut shelf, &["a.zip"]);
        assert_eq!(items(&mut shelf, command::MENU_EXTRACT).iter().map(|item| item.0).collect::<Vec<_>>(), [command::EXTRACT_ALL, u32::MAX, command::EXTRACT_DELETE]);
        // Only an archive can be sorted by what only an archive has.
        let orders = |shelf: &Shelf, design| shelf.general_menu(design).iter().filter(|item| (command::BY_NAME..=command::BY_CRC).contains(&item.id)).count();
        assert_eq!([Design::Default, Design::Classic].map(|design| (orders(&shelf, design), orders(&archive(&zip), design))), [(3, 3), (3, 7)]);
    }

    /// A window with the classic list in it.
    struct Desk {
        canvas: Canvas,
        state: State,
        common: Common,
        shelf: Shelf,
    }

    impl Desk {
        fn new(shelf: Shelf, width: f32) -> Desk {
            let config = Config { design: Design::Classic, view: ViewMode::List, ..Config::default() };
            let mut desk = Desk { canvas: Canvas::offscreen(width, 500.0, 1.0).unwrap(), state: State::default(), common: Common::sample(config), shelf };
            desk.state.style = &UiStyle::CLASSIC;
            desk.at(-1e4);
            desk
        }

        fn frame(&mut self) -> Option<Go> {
            self.canvas.begin(Color::BLACK);
            let mut ui = Ui::begin(&self.canvas, DARK, &mut self.state);
            let go = self.shelf.frame(&mut ui, &mut self.common);
            ui.end();
            self.canvas.end(false).unwrap();
            go
        }

        /// Moves the mouse along the headings.
        fn at(&mut self, x: f32) {
            self.state.input.mouse = (x, SLIM + TOOLS + ADDRESS + LINE / 2.0);
            // Only the second one knows what lies on top there.
            self.frame();
            self.frame();
        }

        fn button(&mut self, down: bool, double: bool) {
            let input = &mut self.state.input;
            (input.down, input.pressed, input.released, input.double) = (down, down, !down, double);
            self.frame();
        }

        fn double_click(&mut self) {
            self.button(true, true);
            assert!(self.shelf.resizing.is_none());
            self.button(false, false);
            self.frame();
        }

        fn mouse(&mut self, at: (f32, f32)) {
            self.state.input.mouse = at;
            self.frame();
            self.frame();
        }

        /// Presses the button at one place and goes to another one with it. Returns what comes of that.
        fn pull(&mut self, from: (f32, f32), to: (f32, f32)) -> Option<Go> {
            self.mouse(from);
            self.button(true, false);
            self.state.input.mouse = to;
            let go = self.frame();
            self.frame();
            go
        }

        /// How far the list is scrolled to the side, and down.
        fn across(&self) -> f32 {
            self.shelf.view.x - self.shelf.origin.0
        }

        fn down(&self) -> f32 {
            self.shelf.view.y - self.shelf.origin.1
        }

        /// The middle of a row in the window.
        fn row(&self, i: usize) -> f32 {
            self.shelf.grid.cell(i).cy() + self.shelf.origin.1
        }

        /// The numbers of the rows that are selected.
        fn chosen(&self) -> Vec<usize> {
            self.shelf.content.chosen.iter().map(|node| self.shelf.content.position(*node).unwrap()).collect()
        }

        fn drag(&mut self, from: f32, to: f32) {
            self.at(from);
            self.button(true, false);
            self.at(to);
            self.button(false, false);
        }

        fn place(&self, column: Column) -> Rect {
            self.shelf.columns.iter().find(|(own, _)| *own == column).unwrap().1
        }

        fn names(&self) -> Vec<Column> {
            self.shelf.columns.iter().map(|(column, _)| *column).collect()
        }

        /// Chooses something from the menu of the headings, the way `menus` does it.
        fn change(&mut self, command: u32) {
            self.shelf.change_columns(command, &mut self.common.config);
            self.frame();
        }
    }

    #[test]
    fn columns_follow_the_mouse() {
        use Column::*;
        let dir = Folder::new("column-widths");
        let zip = dir.pack(&[dir.write("a.txt", "x"), dir.write("b.txt", "xx")], "a.zip", Format::Zip, |_| {});
        let mut desk = Desk::new(archive(&zip), 1040.0);
        let [name, ratio, method, crc] = [Name, Ratio, Method, Crc].map(|column| desk.place(column));
        // The last one has an edge as well.
        for (x, cursor) in [(name.right(), Cursor::SizeWE), (method.right() + 3.0, Cursor::SizeWE), (method.right() - 30.0, Cursor::Arrow), (crc.right(), Cursor::SizeWE)] {
            desk.at(x);
            assert_eq!(desk.state.cursor, cursor, "{x}");
        }

        // The edge is as far from the mouse as it was. Whatever is on its right moves along, and nothing else changes.
        desk.drag(method.right() + 3.0, method.right() + 43.0);
        assert_eq!((desk.place(Method), desk.place(Ratio)), (Rect { w: 144.0, ..method }, ratio));
        assert_eq!(desk.place(Crc), crc.moved(40.0, 0.0));
        assert_eq!(desk.common.config.column_widths.0, [name.w as u16, 0, 0, 0, 0, 144, 0]);
        assert_eq!((desk.shelf.content.column, desk.shelf.resizing.is_none()), (Name, true));
        // Moving the mouse does nothing any more. As wide as usual is not written down.
        desk.at(300.0);
        assert_eq!(desk.place(Method).w, 144.0);
        desk.drag(method.right() + 40.0, method.right());
        assert_eq!(desk.common.config.column_widths.0, [name.w as u16, 0, 0, 0, 0, 0, 0]);

        // However far it is pulled, something is left of it.
        desk.drag(method.right(), 5.0);
        assert_eq!((desk.place(Method).w, desk.place(Crc).x), (48.0, method.x + 48.0));
        desk.drag(method.x + 48.0, 3000.0);
        assert_eq!((desk.place(Method).w, desk.place(Name), desk.names().len()), (600.0, name, 7));

        // A double click undoes it, and does not take hold of anything. The name fills the window again.
        desk.at(name.right());
        desk.double_click();
        assert_eq!((desk.common.config.column_widths.0, desk.place(Name).w), ([0, 0, 0, 0, 0, 600, 0], LEAST_NAME));
        desk.shelf.key ^= 1 << 40;
        desk.common.config.column_widths = ColumnWidths([200, 0, 0, 0, 0, 144, 0]);
        desk.frame();
        desk.at(desk.place(Method).right());
        desk.double_click();
        assert_eq!(desk.common.config.column_widths.0, [200, 0, 0, 0, 0, 0, 0]);
        desk.at(200.0);
        desk.double_click();
        assert_eq!((desk.place(Name), desk.common.config.column_widths), (name, ColumnWidths::default()));

        // The name is like all others.
        desk.drag(name.right(), 300.0);
        assert_eq!((desk.place(Name).w, desk.place(Size).x, desk.common.config.column_widths.0), (300.0, 300.0, [300, 0, 0, 0, 0, 0, 0]));
        desk.drag(300.0, 2.0);
        assert_eq!(desk.place(Name).w, 110.0);
        desk.common.config.column_widths = ColumnWidths::default();
        desk.frame();

        // Something else has taken the mouse away. It stays where it was last, and a click alone changes nothing.
        desk.at(method.right());
        desk.button(true, false);
        desk.at(method.right() + 20.0);
        (desk.state.input.mouse.0, desk.state.input.cancelled) = (0.0, true);
        desk.button(false, false);
        assert_eq!((desk.place(Method).w, desk.shelf.resizing.is_none()), (124.0, true));
        let before = desk.common.config.column_widths;
        desk.drag(method.right() + 18.0, method.right() + 18.0);
        assert_eq!(desk.common.config.column_widths, before);
        // The heading itself still sorts.
        desk.drag(method.x + 40.0, method.x + 40.0);
        assert_eq!(desk.shelf.content.column, Method);
        drop(desk);
        gfx::shutdown();
    }

    #[test]
    fn a_wide_list_scrolls_to_the_side() {
        use Column::*;
        let dir = Folder::new("column-scroll");
        let files: Vec<PathBuf> = (0..40).map(|i| dir.write(&format!("in/{i:02}.txt"), "x")).collect();
        let mut desk = Desk::new(archive(&dir.pack(&files, "a.zip", Format::Zip, |_| {})), 640.0);
        // Nothing goes away in a narrow window, and the bar takes nothing from the last row.
        const ROOM: f32 = 640.0 - BAR_WIDTH;
        let most = columns::total(&desk.shelf.columns) - ROOM;
        assert_eq!((desk.names().len(), most), (7, 98.0));
        let high = 500.0 - SLIM - TOOLS - ADDRESS - 2.0 * LINE;
        assert_eq!((desk.shelf.view.h, desk.across()), (high - BAR_WIDTH, 0.0));

        // The wheel does it with Shift, over the headings as well, and not at the same time as it scrolls down.
        let turn = |desk: &mut Desk, notches: f32, shift: bool| {
            (desk.state.input.wheel, desk.state.input.shift) = (notches, shift);
            desk.frame();
            desk.state.input.shift = false;
            (desk.across(), desk.down())
        };
        desk.at(300.0);
        assert_eq!([turn(&mut desk, 1.0, true), turn(&mut desk, 1.0, true)], [(92.0, 0.0), (98.0, 0.0)]);
        desk.mouse((300.0, 300.0));
        assert_eq!([turn(&mut desk, 1.0, false), turn(&mut desk, -9.0, true)], [(98.0, 92.0), (0.0, 92.0)]);

        // Pulling the thumb brings it to the other end. Edges are where they can be seen.
        let bar = desk.shelf.view.bottom() + BAR_WIDTH / 2.0;
        desk.mouse((300.0, bar));
        desk.button(true, false);
        desk.mouse((900.0, bar));
        desk.button(false, false);
        assert_eq!(desk.across(), most);
        let method = desk.place(Method).right() - most;
        desk.at(method);
        assert_eq!(desk.state.cursor, Cursor::SizeWE);
        // While the last column gets narrower, its edge stays at the mouse. After that there is less to scroll.
        desk.at(ROOM);
        desk.button(true, false);
        desk.at(ROOM - 20.0);
        assert_eq!((desk.place(Crc).right() - desk.across(), desk.across()), (ROOM - 20.0, most));
        desk.button(false, false);
        assert_eq!((desk.place(Crc).w, desk.across()), (62.0, most - 20.0));

        // As soon as everything fits, there is neither a bar nor anything to scroll.
        desk.canvas = Canvas::offscreen(1040.0, 500.0, 1.0).unwrap();
        desk.frame();
        assert_eq!((desk.across(), desk.shelf.view.h), (0.0, high));
        // What is on the right of all columns is no part of a row.
        let end = columns::total(&desk.shelf.columns);
        for (x, chosen) in [(end - 5.0, 1), (end + 5.0, 0)] {
            desk.mouse((x, 300.0));
            desk.button(true, false);
            desk.button(false, false);
            assert_eq!(desk.shelf.content.chosen.len(), chosen);
        }
        drop(desk);
        gfx::shutdown();
    }

    // ---- a box around several entries ----

    #[test]
    fn a_box_touches_cells_but_no_gaps() {
        let list = Grid::classic(600.0);
        let touched = |grid: &Grid, (ax, ay): (f32, f32), (bx, by): (f32, f32), count| {
            let patch = grid.touched(Rect::new(ax, ay, bx - ax, by - ay), count);
            (patch.rows, patch.columns)
        };
        assert_eq!(touched(&list, (300.0, 30.0), (300.0, 30.0), 9), (1..2, 0..1));
        assert_eq!(touched(&list, (300.0, 25.9), (310.0, 52.0), 9), (0..3, 0..1));
        assert_eq!(touched(&list, (300.0, -50.0), (310.0, 9000.0), 9), (0..9, 0..1));
        assert!(touched(&list, (300.0, 9.0 * LINE), (310.0, 900.0), 9).0.is_empty());
        assert!(touched(&list, (600.0, 0.0), (700.0, 900.0), 9).1.is_empty());
        let tiles = Grid::gallery(640.0, 140.0);
        assert_eq!(tiles.columns, 4);
        // By the cells themselves, because this must not depend on how they are found.
        for (i, from) in [(5.0, 5.0), (170.0, 40.0), (163.0, 190.0), (320.0, 181.0), (900.0, 900.0)].into_iter().enumerate() {
            for to in [(0.0, 0.0), (1.0, 170.0), (150.0, 7.0), (460.0, 400.0)] {
                let to = (from.0 + to.0, from.1 + to.1);
                let area = Rect::new(from.0, from.1, to.0 - from.0, to.1 - from.1);
                let is_touched = |cell: Rect| area.x < cell.right() && area.right() >= cell.x && area.y < cell.bottom() && area.bottom() >= cell.y;
                let expected: Vec<usize> = (0..10).filter(|i| is_touched(tiles.cell(*i))).collect();
                let (rows, columns) = touched(&tiles, from, to, 10);
                let found: Vec<usize> = rows.flat_map(|row| columns.clone().map(move |column| row * 4 + column)).filter(|i| *i < 10).collect();
                assert_eq!(found, expected, "{i} {to:?}");
            }
        }
        assert!(Grid::default().touched(Rect::default(), 0).rows.is_empty());
    }

    /// A list of 40 files in one of the designs, and where names and dates are in it.
    fn listed(name: &str, design: Design) -> (Folder, Desk, f32, f32) {
        let dir = Folder::new(name);
        (0..40).for_each(|i| drop(dir.write(&format!("{i:02}.txt"), "x")));
        let mut desk = Desk::new(folder(&dir), 640.0);
        desk.canvas = Canvas::offscreen(640.0, 800.0, 1.0).unwrap();
        desk.common.config.design = design;
        desk.state.style = if design == Design::Classic { &UiStyle::CLASSIC } else { &UiStyle::STILL };
        (desk.state.dt, desk.state.time) = (0.05, 1.0);
        desk.frame();
        let date = if design == Design::Classic { desk.place(Column::Modified).cx() } else { column_places(desk.shelf.grid.cell(0).moved(desk.shelf.view.x, 0.0))[1].cx() };
        (dir, desk, 100.0, date)
    }

    #[test]
    fn a_box_selects_rows() {
        for design in [Design::Default, Design::Classic] {
            let (_dir, mut desk, name, date) = listed("marquee-rows", design);
            // Names are what files are dragged by.
            assert!(matches!(desk.pull((name, desk.row(2)), (name + 30.0, desk.row(5))), Some(Go::Drag(nodes)) if nodes.len() == 1), "{design:?}");
            desk.button(false, false);
            assert!(desk.pull((date, desk.row(2)), (date - 90.0, desk.row(5))).is_none());
            assert_eq!(desk.chosen(), [2, 3, 4, 5], "{design:?}");
            // It gets smaller again as well.
            desk.mouse((date, desk.row(3)));
            assert_eq!(desk.chosen(), [2, 3]);
            desk.mouse((date, desk.row(5)));
            desk.button(false, false);
            assert!(desk.shelf.marquee.is_none() && desk.chosen() == [2, 3, 4, 5]);
            desk.mouse((date, desk.row(8)));
            assert_eq!(desk.chosen(), [2, 3, 4, 5]);

            // What was selected before the button went down counts, and not what the click itself does.
            for (ctrl, shift, expected) in [(true, false, vec![2, 3, 6, 7]), (false, true, vec![2, 3, 6, 7, 8, 9]), (false, false, vec![8, 9])] {
                (desk.state.input.ctrl, desk.state.input.shift) = (ctrl, shift);
                let from = if ctrl { 4 } else { 8 };
                assert!(desk.pull((date, desk.row(from)), (date, desk.row(if ctrl { 7 } else { 9 }))).is_none());
                desk.button(false, false);
                assert_eq!(desk.chosen(), expected, "{design:?} {ctrl} {shift}");
            }
            (desk.state.input.ctrl, desk.state.input.shift) = (false, false);

            // A click is still one, and a double click opens the file.
            desk.pull((date, desk.row(3)), (date + 2.0, desk.row(3) + 2.0));
            desk.button(false, false);
            assert_eq!(desk.chosen(), [3]);

            // Escape brings back what was there, and the button means nothing until it goes down again.
            desk.pull((date, desk.row(5)), (date, desk.row(7)));
            assert_eq!(desk.chosen(), [5, 6, 7]);
            desk.state.input.keys = vec![Key { code: VK_ESCAPE.0, ctrl: false, shift: false, alt: false, again: false }];
            assert!(desk.frame().is_none() && desk.shelf.marquee.is_none());
            assert_eq!(desk.chosen(), [3]);
            desk.mouse((date, desk.row(9)));
            desk.button(false, false);
            assert_eq!(desk.chosen(), [3]);

            // Something else has taken the mouse away.
            desk.pull((date, desk.row(5)), (date, desk.row(7)));
            (desk.state.input.mouse, desk.state.input.cancelled) = ((-1e4, -1e4), true);
            desk.button(false, false);
            assert!(desk.shelf.marquee.is_none() && desk.chosen() == [5, 6, 7]);
            drop(desk);
        }
        gfx::shutdown();
    }

    #[test]
    fn a_box_grows_while_the_list_scrolls() {
        for design in [Design::Default, Design::Classic] {
            let (_dir, mut desk, _, date) = listed("marquee-scroll", design);
            let first = desk.row(2);
            desk.pull((date, first), (date, 5000.0));
            let mut frames = 0;
            while desk.state.animating && frames < 1000 {
                desk.frame();
                frames += 1;
            }
            // It stops by itself at the end, although the mouse is still there.
            let most = desk.shelf.grid.height(40) - desk.shelf.view.h;
            assert!((3..1000).contains(&frames) && (desk.down() - most).abs() < 0.5, "{frames}");
            assert_eq!(desk.chosen(), (2..40).collect::<Vec<_>>(), "{design:?}");
            // The first row is out of sight, but the box still begins there.
            assert!(desk.row(2) < 0.0);
            desk.mouse((date, desk.row(35)));
            assert_eq!(desk.chosen(), (2..=35).collect::<Vec<_>>());
            // The wheel scrolls it as well.
            (desk.state.input.mouse, desk.state.input.wheel) = ((date, 250.0), -100.0);
            desk.frame();
            desk.frame();
            assert_eq!(desk.down(), 0.0);
            let below = (0..40).rfind(|i| desk.shelf.grid.cell(*i).y + desk.shelf.origin.1 <= 250.0).unwrap();
            assert_eq!(desk.chosen(), (2..=below).collect::<Vec<_>>(), "{design:?}");
            desk.button(false, false);
            drop(desk);
        }
        gfx::shutdown();
    }

    #[test]
    fn a_box_begins_in_empty_places() {
        for (design, view) in [(Design::Default, ViewMode::List), (Design::Classic, ViewMode::List), (Design::Default, ViewMode::Gallery), (Design::Classic, ViewMode::Gallery)] {
            let dir = Folder::new("marquee-empty");
            (0..3).for_each(|i| drop(dir.write(&format!("{i}.txt"), "x")));
            let mut desk = Desk::new(folder(&dir), 640.0);
            (desk.common.config.design, desk.common.config.view) = (design, view);
            desk.state.style = if design == Design::Classic { &UiStyle::CLASSIC } else { &UiStyle::STILL };
            desk.frame();
            let place = |desk: &Desk, i: usize| desk.shelf.grid.cell(i).moved(desk.shelf.origin.0, desk.shelf.origin.1);
            let (first, last) = (place(&desk, 0), place(&desk, 2));
            let below = (last.cx(), last.bottom() + 30.0);
            desk.pull(below, (last.cx() - 20.0, last.cy()));
            assert_eq!(desk.chosen(), [2], "{design:?} {view:?}");
            desk.mouse((first.x + 5.0, first.cy()));
            assert_eq!(desk.chosen(), [0, 1, 2], "{design:?} {view:?}");
            desk.button(false, false);
            assert_eq!(desk.chosen(), [0, 1, 2]);

            // With Ctrl, a click there leaves everything as it is. Without, nothing is selected after that.
            for (ctrl, expected) in [(true, vec![0, 1, 2]), (false, vec![])] {
                desk.state.input.ctrl = ctrl;
                desk.pull(below, (below.0 + 1.0, below.1));
                desk.button(false, false);
                assert_eq!(desk.chosen(), expected, "{design:?} {view:?}");
            }
            if view == ViewMode::Gallery {
                // Between two tiles, and on one of them.
                desk.pull((first.right() + 6.0, first.cy()), (first.right() + 30.0, first.cy()));
                assert_eq!(desk.chosen(), [1]);
                desk.button(false, false);
                assert!(matches!(desk.pull((first.cx(), first.cy()), (first.cx() + 30.0, first.cy())), Some(Go::Drag(_))));
                desk.button(false, false);
            }
            drop(desk);
        }
        gfx::shutdown();
    }

    #[test]
    fn a_box_goes_along_to_the_side() {
        let dir = Folder::new("marquee-across");
        let files: Vec<PathBuf> = (0..5).map(|i| dir.write(&format!("in/{i}.txt"), "x")).collect();
        let mut desk = Desk::new(archive(&dir.pack(&files, "a.zip", Format::Zip, |_| {})), 400.0);
        desk.state.dt = 0.05;
        desk.frame();
        let most = columns::total(&desk.shelf.columns) - (400.0 - BAR_WIDTH);
        let from = desk.place(Column::Size).cx();
        desk.pull((from, desk.row(1)), (900.0, desk.row(3)));
        for _ in 0..200 {
            desk.frame();
        }
        let area = desk.shelf.marquee.as_ref().unwrap().area();
        assert_eq!((desk.across(), area.x, area.right()), (most, from, 400.0 + most));
        assert!(!desk.state.animating && desk.chosen() == [1, 2, 3]);
        desk.button(false, false);
        // The name is somewhere else now, so there a box begins as well.
        assert!(desk.pull((100.0, desk.row(0)), (100.0, desk.row(1))).is_none());
        assert_eq!(desk.chosen(), [0, 1]);
        drop(desk);
        gfx::shutdown();
    }
    #[test]
    fn columns_can_be_hidden() {
        use Column::*;
        let dir = Folder::new("column-menu");
        let zip = dir.pack(&[dir.write("a.txt", "x"), dir.write("b.txt", "xx")], "a.zip", Format::Zip, |_| {});
        let mut desk = Desk::new(archive(&zip), 1040.0);
        let of = |column: Column| command::COLUMN + column as u32;
        let entries = |desk: &Desk| desk.shelf.column_menu(&desk.common.config).into_iter().map(|item| (item.id, item.checked, item.enabled)).collect::<Vec<_>>();
        let line = (u32::MAX, false, false);
        let mut all: Vec<_> = Column::ALL.map(|column| (of(column), true, column != Name)).into();
        all.extend([line, (command::RESET_COLUMNS, false, false)]);
        assert_eq!(entries(&desk), all);
        // On a heading, on an edge, and where there is none of them.
        for x in [desk.place(Size).x + 20.0, desk.place(Size).x, 1036.0] {
            desk.at(x);
            desk.state.input.right = true;
            desk.frame();
            assert!(desk.shelf.menu.take().is_some_and(|menu| menu.has(of(Crc)) && menu.has(command::RESET_COLUMNS)), "{x}");
            desk.state.input.right = false;
        }

        desk.shelf.content.sort_by(Crc);
        desk.change(of(Method));
        assert_eq!((desk.shelf.content.column, desk.names()), (Crc, vec![Name, Size, Packed, Ratio, Modified, Crc]));
        // What cannot be seen any more is not what the list is sorted by.
        desk.change(of(Crc));
        assert_eq!((desk.shelf.content.column, desk.names()), (Name, vec![Name, Size, Packed, Ratio, Modified]));
        desk.change(of(Name));
        assert_eq!(desk.names()[0], Name);
        desk.change(of(Method));
        assert_eq!(desk.names(), [Name, Size, Packed, Ratio, Modified, Method]);
        desk.common.config.column_widths = ColumnWidths([300, 100, 70, 0, 0, 0, 0]);
        desk.change(of(Modified));

        // A folder has its own part of all that, and leaves the rest alone.
        desk.shelf = folder(&dir);
        desk.frame();
        assert_eq!((desk.names(), desk.place(Size).w, desk.place(Name).w), (vec![Name, Size], 100.0, 300.0));
        assert_eq!(entries(&desk), [(of(Name), true, false), (of(Size), true, true), (of(Modified), false, true), line, (command::RESET_COLUMNS, false, true)]);
        desk.change(of(Crc));
        desk.change(command::RESET_COLUMNS);
        assert_eq!((desk.names(), desk.place(Size).w), (vec![Name, Size, Modified], usual_width(Size)));
        assert!(!entries(&desk).last().unwrap().2);
        assert_eq!((desk.common.config.column_widths.0, desk.common.config.hidden_columns), ([0, 0, 70, 0, 0, 0, 0], 1 << Crc as u32));
        // The name alone is worth it.
        desk.common.config.column_widths = ColumnWidths([300, 0, 70, 0, 0, 0, 0]);
        assert!(entries(&desk).last().unwrap().2);
        desk.shelf = archive(&zip);
        desk.change(command::RESET_COLUMNS);
        assert_eq!((desk.common.config.column_widths, desk.common.config.hidden_columns, desk.names().len()), (ColumnWidths::default(), 0, 7));
        drop(desk);
        gfx::shutdown();
    }

    /// Among nothing but pictures, the menu once offered to play a film that was somewhere else in the archive.
    #[test]
    fn nothing_is_played_where_there_are_only_pictures() {
        let dir = Folder::new("only-pictures");
        for name in ["모음/사진/a.jpg", "모음/사진/b.jpg", "모음/영화/c.mp4"] {
            dir.write(name, "x");
        }
        let mut shelf = archive(&dir.pack(&[dir.0.join("모음")], "모음.zip", Format::Zip, |_| {}));
        let config = Config { design: Design::Classic, ..Config::default() };
        let inner = |shelf: &Shelf, name: &str| (0..shelf.content.tree.nodes.len() as u32).find(|n| shelf.content.tree.get(*n).name == name).unwrap();
        let offers = |shelf: &Shelf| shelf.tool_menu(command::MENU_VIEW, &config).into_iter().find(|item| item.id == command::WATCH).unwrap();
        let there = plays_here(&config);
        for (name, has_film) in [("모음", true), ("사진", false), ("영화", true)] {
            shelf.enter(inner(&shelf, name));
            let item = offers(&shelf);
            assert_eq!((item.enabled, shelf.next_film().is_some()), (has_film && there, has_film), "{name}");
            assert!(has_film || item.hint == command::NO_FILM.get(), "{}", item.hint);
        }
        shelf.enter(inner(&shelf, "사진"));
        choose(&mut shelf, &["a.jpg"]);
        assert!(!offers(&shelf).enabled && shelf.command(command::WATCH, &config).is_none());
        // Whatever is selected counts, wherever that is.
        shelf.enter(inner(&shelf, "모음"));
        choose(&mut shelf, &["영화"]);
        assert_eq!(offers(&shelf).enabled, there);
    }

    #[test]
    fn an_archive_tells_about_itself_in_both_designs() {
        let dir = Folder::new("info-command");
        let zip = dir.pack(&[dir.write("a.txt", "x")], "a.zip", Format::Zip, |_| {});
        let (canvas, mut state) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default());
        for design in [Design::Default, Design::Classic] {
            let config = Config { design, ..Config::default() };
            let mut press = |shelf: &mut Shelf| {
                state.focus = Some(search_id());
                state.input.keys = vec![Key { code: VK_RETURN.0, ctrl: false, shift: false, alt: true, again: false }];
                let mut go = None;
                shelf.keys(&mut Ui::begin(&canvas, DARK, &mut state), &config, &mut go);
                go
            };
            let (mut inside, mut outside) = (archive(&zip), folder(&dir));
            assert!(matches!(press(&mut inside), Some(Go::Ask(Dialog::Info(_)))), "{design:?}");
            // It is about the archive, whatever is selected, and that is not opened.
            choose(&mut inside, &["a.txt"]);
            assert!(matches!(press(&mut inside), Some(Go::Ask(Dialog::Info(_)))), "{design:?}");
            choose(&mut outside, &["a.zip"]);
            assert!(press(&mut outside).is_none(), "{design:?}");
            let has = |items: Vec<MenuItem>| items.iter().any(|item| item.id == command::ARCHIVE_INFO && item.enabled);
            assert_eq!([&inside, &outside].map(|shelf| has(shelf.general_menu(design))), [true, false]);
            assert_eq!([&inside, &outside].map(|shelf| has(shelf.tool_menu(command::MENU_VIEW, &config))), [true, false]);
        }
        drop(canvas);
        gfx::shutdown();
    }

    #[test]
    fn pictures_are_only_shown_as_a_list_by_themselves_in_the_classic_design() {
        let dir = Folder::new("album");
        ["a.jpg", "b.jpg", "c.jpg", "d.jpg"].iter().for_each(|name| drop(dir.write(name, "x")));
        let mut shelf = folder(&dir);
        let gallery = |shelf: &Shelf, design| [ViewMode::Auto, ViewMode::List, ViewMode::Gallery].map(|view| shelf.is_gallery(&Config { design, view, ..Config::default() }));
        assert_eq!(gallery(&shelf, Design::Default), [true, false, true]);
        assert_eq!(gallery(&shelf, Design::Classic), [false, false, true]);
        // Whoever has chosen something for this folder gets that in both.
        for wanted in [true, false] {
            shelf.gallery = Some(wanted);
            assert_eq!([Design::Default, Design::Classic].map(|design| gallery(&shelf, design)), [[wanted; 3]; 2]);
        }
    }

    const HEIGHT: f32 = 540.0;

    /// Does what a frame would do about the place in the list, and returns how far it is scrolled then.
    fn lay_out(shelf: &mut Shelf, state: &mut State, canvas: &Canvas, design: Design) -> f32 {
        let mut ui = Ui::begin(canvas, DARK, state);
        shelf.follow(&mut ui, design);
        shelf.grid = if design == Design::Classic { Grid::classic(640.0) } else { Grid::list(640.0) };
        (shelf.view, shelf.page) = (Rect::new(0.0, 100.0, 640.0, HEIGHT), HEIGHT as usize);
        if let Some(anchor) = shelf.anchor.take() {
            ui.scroll_to(shelf.key, anchor.offset(&shelf.grid, HEIGHT));
        }
        shelf.scroll_to_goal(&mut ui);
        let height = shelf.grid.height(shelf.content.rows.len());
        let offset = ui.scroll(shelf.key, shelf.view, height);
        ui.end();
        offset
    }

    #[test]
    fn the_same_rows_stay_in_sight_when_the_design_changes() {
        let dir = Folder::new("anchor");
        let files: Vec<PathBuf> = (0..200).map(|i| dir.write(&format!("in/{i:03}.txt"), "x")).collect();
        let mut shelf = archive(&dir.pack(&files, "a.zip", Format::Zip, |_| {}));
        let (canvas, mut state) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default());
        state.style = &UiStyle::CLASSIC;
        let (default, classic) = (Design::Default, Design::Classic);
        assert_eq!([default, classic, default].map(|design| lay_out(&mut shelf, &mut state, &canvas, design)), [0.0; 3]);
        let at = |shelf: &Shelf, state: &mut State, offset: f32| Ui::begin(&canvas, DARK, state).scroll_to(shelf.key, offset);
        // Nothing is selected, so it goes by the first row, of which a part may be hidden.
        for offset in [36.0 * 50.0, 36.0 * 50.0 + 18.0, 36.0 * 70.0 + 35.0] {
            at(&shelf, &mut state, offset);
            assert_eq!(lay_out(&mut shelf, &mut state, &canvas, default), offset);
            let small = lay_out(&mut shelf, &mut state, &canvas, classic);
            assert!((small - offset / 36.0 * 26.0).abs() < 1.0, "{small} for {offset}");
            assert!((lay_out(&mut shelf, &mut state, &canvas, default) - offset).abs() < 1.5, "{offset}");
        }
        // The row with the keyboard stays where it can be seen, even if it was at the lower edge.
        lay_out(&mut shelf, &mut state, &canvas, classic);
        at(&shelf, &mut state, 26.0 * 100.0);
        shelf.content.move_to(119, false);
        lay_out(&mut shelf, &mut state, &canvas, classic);
        let offset = lay_out(&mut shelf, &mut state, &canvas, default);
        let cell = shelf.grid.cell(119);
        assert!(cell.y >= offset && cell.bottom() <= offset + HEIGHT, "{offset}");

        // An order that the default design cannot show is dropped, and the selected file is found again.
        lay_out(&mut shelf, &mut state, &canvas, classic);
        shelf.content.sort_by(Column::Crc);
        let node = shelf.content.chosen[0];
        let offset = lay_out(&mut shelf, &mut state, &canvas, default);
        assert_eq!((shelf.content.column, shelf.content.cursor.map(|c| shelf.content.rows[c])), (Column::Name, Some(node)));
        let cell = shelf.grid.cell(shelf.content.cursor.unwrap());
        assert!(cell.y >= offset && cell.bottom() <= offset + HEIGHT, "{offset}");
        lay_out(&mut shelf, &mut state, &canvas, classic);
        shelf.content.clear();
        shelf.content.sort_by(Column::Ratio);
        at(&shelf, &mut state, 1000.0);
        assert_eq!(lay_out(&mut shelf, &mut state, &canvas, default), 0.0);

        // Coming back to a page. In the same design it is exactly where it was.
        at(&shelf, &mut state, 1234.0);
        let memory = shelf.memory(&Ui::begin(&canvas, DARK, &mut state));
        for (design, expected) in [(default, 1234.0), (classic, 1234.0 / 36.0 * 26.0)] {
            shelf.enter(0);
            shelf.restore(&mut Ui::begin(&canvas, DARK, &mut state), &memory);
            assert!((lay_out(&mut shelf, &mut state, &canvas, design) - expected).abs() < 1.0, "{design:?}");
        }
        drop(canvas);
        gfx::shutdown();
    }

    /// What lies in a temporary folder is not a path that anybody could use.
    #[test]
    fn the_path_of_an_inner_archive_leads_through_the_outer_one() {
        let dir = Folder::new("full-path");
        let inner = dir.pack(&[dir.write("in/속/글.txt", "x").parent().unwrap().to_path_buf()], "안쪽.zip", Format::Zip, |_| {});
        let nested_dir = dir.0.join("nest/Series/Vol1");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::copy(&inner, nested_dir.join("안쪽.zip")).unwrap();
        let outer = dir.pack(&[dir.0.join("nest/Series")], "바깥.zip", Format::Zip, |_| {});
        let outer_bundle = bundle(&outer, None);
        let session = Arc::new(WindowSession::new(Session::new().unwrap()));
        let mut shelf = Shelf::new(Place::Archive(bundle(&inner, Some(Rc::new(Inside { outer: outer_bundle.clone(), member: "Series/Vol1/안쪽.zip".into(), session })))), 0, Waker::none());
        let path = |end: &str| format!("{}\\{end}", dir.0.display());
        assert_eq!(shelf.full_path(), path(r"바깥.zip\Series\Vol1\안쪽.zip"));
        let labels: Vec<&str> = shelf.crumbs.iter().map(|(label, _)| label.as_str()).collect();
        assert!(labels.ends_with(&["바깥.zip", "Series", "Vol1", "안쪽.zip"]), "{labels:?}");
        shelf.enter(shelf.content.tree.find("속").unwrap());
        assert_eq!(shelf.full_path(), path(r"바깥.zip\Series\Vol1\안쪽.zip\속"));
        assert_eq!(archive(&outer).full_path(), path("바깥.zip"));
        assert_eq!(folder(&dir).full_path(), dir.0.display().to_string());
    }

    /// Whoever types faster than the window comes up must not bring it down.
    #[test]
    fn keys_may_come_before_the_first_frame() {
        let dir = Folder::new("early-keys");
        let zip = dir.pack(&[dir.write("a.txt", "x"), dir.write("b.txt", "x")], "a.zip", Format::Zip, |_| {});
        let canvas = Canvas::offscreen(640.0, 700.0, 1.0).unwrap();
        for design in [Design::Default, Design::Classic] {
            for code in [VK_DOWN, VK_UP, VK_NEXT, VK_PRIOR, VK_HOME, VK_END, VK_LEFT, VK_RIGHT, VK_RETURN, VK_SPACE, VK_DELETE, VK_BACK, VK_ESCAPE, VK_F6, VK_F10, VK_APPS, VK_A, VK_C, VK_L, VK_N, VK_O] {
                for (ctrl, shift, cursor) in [(false, false, None), (false, false, Some(1)), (false, true, Some(1)), (true, false, Some(1))] {
                    let (mut shelf, mut state) = (archive(&zip), State::default());
                    assert_eq!(shelf.grid.columns, 0);
                    shelf.content.cursor = cursor;
                    state.input.keys = vec![Key { code: code.0, ctrl, shift, alt: false, again: false }];
                    let mut ui = Ui::begin(&canvas, DARK, &mut state);
                    shelf.keys(&mut ui, &Config { design, ..Config::default() }, &mut None);
                    shelf.memory(&ui);
                }
            }
        }
        assert_eq!((Grid::default().cell(3).x, Grid::default().height(3), Grid::default().visible(0.0, 0.0, 3)), (0.0, 0.0, 0..0));
        drop(canvas);
        gfx::shutdown();
    }

    /// Both designs make room for what is in the archives of a folder, and a click leads there.
    #[test]
    fn the_archives_of_a_folder_are_searched_in_both_designs() {
        // Windows leaves keys of its own in the registry when somebody opens a folder. Another test would take them for ours.
        crate::setup::tests::with_own_registry(|_| {
            let dir = Folder::new("in-archives");
            let zip = dir.pack(&[dir.write("속/도봉산.txt", "x").parent().unwrap().to_path_buf()], "a.zip", Format::Zip, |_| {});
            dir.write("b.tar.gz", "x");
            let press = |desk: &mut Desk, code: VIRTUAL_KEY, both: bool| {
                desk.state.input.keys.push(Key { code: code.0, ctrl: both, shift: both, alt: false, again: false });
                desk.frame()
            };
            let designs = [(Design::Classic, &UiStyle::CLASSIC, SLIM + TOOLS + ADDRESS + 34.0), (Design::Default, &UiStyle::DEFAULT, BAR + HEAD + 1.0 + 44.0 + 6.0)];
            for ((design, style, top), width) in designs.into_iter().flat_map(|design| [(design, 1040.0), (design, 640.0)]) {
                let mut desk = Desk::new(folder(&dir), width);
                (desk.common.config.design, desk.state.style) = (design, style);
                choose(&mut desk.shelf, &["a.zip"]);
                press(&mut desk, VK_F, true);
                // As long as nothing is typed, the folder is there as always.
                assert!(desk.shelf.in_archives.as_ref().unwrap().is_on() && desk.shelf.content.chosen.len() == 1, "{design:?}");
                desk.state.input.text = "ㄷㅂㅅ".into();
                desk.frame();
                let mut frames = 0;
                while desk.shelf.is_loading() {
                    assert!(frames < 5000, "this takes too long");
                    (frames, desk.state.time) = (frames + 1, desk.state.time + 0.1);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    desk.frame();
                }
                assert_eq!((desk.shelf.in_archives.as_ref().unwrap().count(), desk.shelf.summary().as_str()), (Some(1), "압축파일 안에서 1개"), "{design:?}");
                // Nothing is selected that nobody can see, and no key brings that about.
                press(&mut desk, VK_APPS, false);
                assert!(desk.shelf.content.chosen.is_empty() && desk.shelf.menu.is_none(), "{design:?}");

                desk.state.input.mouse = (300.0, top + 20.0);
                desk.frame();
                desk.frame();
                desk.button(true, false);
                (desk.state.input.down, desk.state.input.pressed, desk.state.input.released) = (false, false, true);
                assert!(matches!(desk.frame(), Some(Go::Found(path, _)) if path == zip), "{design:?}, {width}");
                assert!(matches!(press(&mut desk, VK_RETURN, false), Some(Go::Found(path, _)) if path == zip), "{design:?}");

                assert!(press(&mut desk, VK_ESCAPE, false).is_none());
                desk.frame();
                assert!(desk.shelf.in_archives.as_ref().unwrap().count().is_none() && desk.shelf.content.rows.len() == 3, "{design:?}");
                press(&mut desk, VK_F, true);
                assert!(!desk.shelf.in_archives.as_ref().unwrap().is_on());
            }
            // An archive is searched all the way down anyway.
            assert!(archive(&zip).in_archives.is_none());
            gfx::shutdown();
        });
    }

    /// What was found opens with one click. Whoever clicks twice does not mean the row that is there by then.
    #[test]
    fn both_clicks_of_a_double_click_belong_to_the_same_row() {
        // Windows leaves keys of its own in the registry when somebody opens a folder. Another test would take them for ours.
        crate::setup::tests::with_own_registry(|_| {
            let dir = Folder::new("two-clicks");
            dir.pack(&[dir.write("a.txt", "x")], "a.zip", Format::Zip, |_| {});
            let mut desk = Desk::new(folder(&dir), 640.0);
            desk.state.input.mouse = (100.0, SLIM + TOOLS + ADDRESS + LINE * 2.5);
            desk.frame();
            desk.frame();
            let mut press = |double: bool| {
                let input = &mut desk.state.input;
                (input.down, input.pressed, input.double) = (true, true, double);
                let go = desk.frame();
                desk.button(false, false);
                go.is_some()
            };
            assert!(!press(true) && press(true));
            gfx::shutdown();
        });
    }
    /// It may be held down since it has closed something else.
    #[test]
    fn holding_escape_does_not_lead_out_of_the_list() {
        let dir = Folder::new("held-escape");
        dir.write("a.txt", "x");
        let (canvas, mut state) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default());
        for design in [Design::Default, Design::Classic] {
            let mut shelf = folder(&dir);
            let mut press = |shelf: &mut Shelf, again: bool| {
                state.focus = Some(search_id());
                state.input.keys = vec![Key { code: VK_ESCAPE.0, ctrl: false, shift: false, alt: false, again }];
                let mut go = None;
                shelf.keys(&mut Ui::begin(&canvas, DARK, &mut state), &Config { design, ..Config::default() }, &mut go);
                go
            };
            choose(&mut shelf, &["a.txt"]);
            assert!(press(&mut shelf, true).is_none() && shelf.content.chosen.len() == 1, "{design:?}");
            assert!(press(&mut shelf, false).is_none() && shelf.content.chosen.is_empty(), "{design:?}");
            assert!(press(&mut shelf, true).is_none(), "{design:?}");
            assert!(matches!(press(&mut shelf, false), Some(Go::Leave)), "{design:?}");
        }
        drop(canvas);
        gfx::shutdown();
    }

    #[test]
    fn keys_reach_everything_that_buttons_do() {
        let dir = Folder::new("shelf-keys");
        let zip = dir.pack(&[dir.write("a.txt", "x"), dir.write("b.txt", "x")], "a.zip", Format::Zip, |_| {});
        let (canvas, mut state) = (Canvas::offscreen(640.0, 700.0, 1.0).unwrap(), State::default());
        let mut press = |shelf: &mut Shelf, design: Design, focus: Id, composing: &str, (code, ctrl, shift, alt): (VIRTUAL_KEY, bool, bool, bool)| {
            state.focus = Some(focus);
            state.input.composing = composing.into();
            state.input.keys = vec![Key { code: code.0, ctrl, shift, alt, again: false }];
            let mut go = None;
            shelf.menu = None;
            shelf.keys(&mut Ui::begin(&canvas, DARK, &mut state), &Config { design, ..Config::default() }, &mut go);
            state.input.keys.clear();
            (go, state.focus)
        };
        let plain = |code| (code, false, false, false);
        let ctrl = |code| (code, true, false, false);
        let list = search_id();
        for design in [Design::Default, Design::Classic] {
            let mut shelf = archive(&zip);
            assert!(matches!(press(&mut shelf, design, list, "", ctrl(VK_O)).0, Some(Go::PickFile)));
            // Also from a button.
            assert!(matches!(press(&mut shelf, design, 7, "", ctrl(VK_N)).0, Some(Go::PickSources { folder: false })));
            assert!(matches!(press(&mut folder(&dir), design, list, "", ctrl(VK_N)).0, Some(Go::Compress(_))));
            // While a syllable is being written, keys mean something else.
            assert!(press(&mut shelf, design, list, "ㅎ", ctrl(VK_O)).0.is_none());
            for key in [plain(VK_APPS), (VK_F10, false, true, false)] {
                shelf.content.clear();
                press(&mut shelf, design, list, "", key);
                assert!(shelf.menu.is_some() && shelf.content.chosen.is_empty());
                shelf.content.cursor = Some(1);
                press(&mut shelf, design, list, "", key);
                assert!(shelf.menu.is_some());
                assert_eq!(shelf.content.chosen, [shelf.content.rows[1]]);
            }
            // F10 alone is not that key.
            press(&mut shelf, design, list, "", plain(VK_F10));
            assert!(shelf.menu.is_none());
        }

        let mut shelf = archive(&zip);
        let (tools, path) = (toolbar::tool_id(command::OPEN_FILE), id(COPY_PATH));
        let mut goes = |design, from, key| press(&mut shelf, design, from, "", key).1.unwrap();
        for (from, next) in [(tools, path), (path, list), (list, tools)] {
            assert_eq!(goes(Design::Classic, from, plain(VK_F6)), next);
            assert_eq!(goes(Design::Classic, next, (VK_F6, false, true, false)), from);
            assert_eq!(goes(Design::Default, list, plain(VK_F6)), list);
        }
        for key in [ctrl(VK_L), (VK_D, false, false, true)] {
            assert_eq!([goes(Design::Classic, list, key), goes(Design::Default, list, key)], [path, list]);
        }
        // Down opens a menu of the toolbar, and leads to the list from anywhere else.
        assert_eq!([tools, path].map(|from| goes(Design::Classic, from, plain(VK_DOWN))), [tools, list]);
        assert_eq!([tools, path].map(|from| goes(Design::Classic, from, plain(VK_ESCAPE))), [list, list]);
        drop(canvas);
        gfx::shutdown();
    }
}
