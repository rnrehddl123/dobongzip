//! The listing page: a folder on disk or an archive, as a list or as a gallery.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dz_engine::extract::{preview, Layout};
use dz_engine::lang::{many, tr, Text};
use dz_engine::trf;
use dz_engine::util::{self, format_count, format_size, free_space};
use dz_engine::{ArchiveInfo, Item};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::{title_bar, Common, Go, Step, Then, BAR};
use crate::comic;
use crate::config::{self, Config, NewFolder, ViewMode};
use crate::content::{Column, Content, Totals};
use crate::edit::Edit;
use crate::epub::is_book_file;
use crate::forms::{Dialog, ExtractForm};
use crate::gfx::{Align, Color, Font, Rect};
use crate::icons::chip;
use crate::job::{extract_options, ExtractRequest, Request};
use crate::loader::{Detail, Loader, Preview};
use crate::paper::opens_here;
use crate::place::{Bundle, Place};
use crate::player::plays_here;
use crate::shell;
use crate::store::affordable;
use crate::stream;
use crate::task::Task;
use crate::theme::{icon, Theme, BODY, SMALL, SMALL_STRONG, TITLE};
use crate::tree::{kind_of, kind_of_file, Kind};
use crate::ui::{id, Id, Key, Look, Menu, MenuItem, MenuResult, Ui};
use crate::viewer::{Album, Begin, Origin};
use crate::window::Waker;

const HEAD: f32 = 58.0;
const FOOT: f32 = 68.0;
const ROW: f32 = 36.0;
const LABEL: f32 = 26.0;
const GAP: f32 = 12.0;

/// Even cells in one or more columns.
#[derive(Clone, Copy, Default)]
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
        let (row, column) = (i / self.columns, i % self.columns);
        Rect::new(self.pad + column as f32 * (self.w + self.gap), self.pad + row as f32 * (self.h + self.gap), self.w, self.h)
    }

    fn height(&self, count: usize) -> f32 {
        count.div_ceil(self.columns) as f32 * (self.h + self.gap) - self.gap + 2.0 * self.pad
    }

    fn visible(&self, offset: f32, height: f32, count: usize) -> std::ops::Range<usize> {
        let step = self.h + self.gap;
        let first = ((offset - self.pad) / step).floor().max(0.0) as usize * self.columns;
        let last = ((offset + height - self.pad) / step).ceil().max(0.0) as usize * self.columns;
        first.min(count)..last.min(count)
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

    fn label(self) -> &'static str {
        if self.is_at_once() { tr("바로 재생", "Play now") } else { tr("풀면서 재생", "Extract and play") }
    }

    fn tone(self, theme: &Theme) -> Color {
        if self.is_at_once() { theme.accent } else { theme.warn }
    }

    fn reason(self) -> &'static str {
        match self {
            Effort::Nothing => tr("압축하지 않고 담은 동영상입니다\n풀지 않고 바로 재생합니다", "This video is stored without compression\nIt plays at once without extracting"),
            Effort::Done => tr("압축파일을 열 때 이미 풀어 둔 동영상입니다\n더 풀지 않고 바로 재생합니다", "This video was already extracted when the archive was opened\nIt plays at once"),
            Effort::Memory => tr("풀어야 볼 수 있는 동영상입니다\n메모리에 풀면서 재생합니다", "This video has to be extracted\nIt is extracted to memory while it plays"),
            Effort::Disk => tr("풀어야 볼 수 있는 동영상입니다\n메모리에 두기에는 커서, 디스크에 잠시 풀면서 재생합니다", "This video has to be extracted\nIt is too large for memory, so it is extracted to disk for a while as it plays"),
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
    menu: Option<Menu>,
    /// Chosen for this folder; otherwise it depends on what is inside.
    gallery: Option<bool>,
    grid: Grid,
    page: usize,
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
    /// The film that the button at the bottom speaks of, for this version of the content.
    first: Option<(u64, Option<u32>)>,
    /// When the free memory was looked at, and how much there was.
    free: Option<(f64, u64)>,
    forecast: Option<Result<Forecast, Task<Forecast>>>,
}

mod command {
    pub const OPEN: u32 = 1;
    pub const LOOK: u32 = 2;
    pub const EXTRACT: u32 = 3;
    pub const EXTRACT_DELETE: u32 = 4;
    pub const EXTRACT_TO: u32 = 5;
    pub const COPY: u32 = 6;
    pub const REMOVE: u32 = 7;
    pub const COMPRESS: u32 = 8;
    pub const REVEAL: u32 = 9;
    pub const ADD: u32 = 10;
    pub const TEST: u32 = 11;
    pub const COMMENT: u32 = 12;
    pub const RELOAD: u32 = 13;
    pub const SELECT_ALL: u32 = 14;
    pub const UNLOCK: u32 = 15;
    pub const READ: u32 = 16;
    pub const ELSEWHERE: u32 = 17;
    pub const PRIVATE: u32 = 18;
    pub const WATCH: u32 = 19;
    pub const BY_NAME: u32 = 20;
    pub const BY_DATE: u32 = 21;
    pub const BY_SIZE: u32 = 22;
    /// Followed by one for each of the encodings.
    pub const ENCODING: u32 = 100;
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

impl Shelf {
    pub fn new(place: Place, folder: u32, waker: Waker) -> Shelf {
        let content = Content::new(place.tree().clone(), folder);
        let forecast = forecast(&place, waker);
        let films = films(&place);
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
            menu: None,
            gallery: None,
            grid: Grid::default(),
            page: 1,
            pressed: None,
            cells: Vec::new(),
            key: 0,
            slides: true,
            direction: 1.0,
            show_cursor: false,
            goal: None,
            released: false,
            films,
            first: None,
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
        self.pressed = None;
        self.menu = None;
        self.cells.clear();
        self.crumbs = self.way();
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
        self.films = films(&place);
        self.first = None;
        self.content.renew(tree, folder);
        self.forecast = forecast(&place, self.waker);
        self.place = place;
        self.released = false;
        self.covers.clear();
        self.pressed = None;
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
                crumbs.extend(chain.into_iter().map(|b| (b.info.file_name(), Step::Place(Place::Archive(b)))));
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
        Memory { scroll: ui.scroll_offset(self.key), selected, gallery: self.gallery, find: false }
    }

    pub fn restore(&mut self, ui: &mut Ui, memory: &Memory) {
        self.gallery = memory.gallery;
        self.content.select_names(&memory.selected);
        ui.scroll_to(self.key, memory.scroll);
        self.goal = memory.find.then_some(true);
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

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        self.thumbs.as_ref().is_some_and(Loader::is_loading) || matches!(self.forecast, Some(Err(_)))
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
            ViewMode::Auto => self.content.all.is_album() && self.bundle().is_none_or(|b| b.has_quick_pictures() && !b.is_locked()),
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
        let (t, window) = (ui.t, ui.window());
        let gallery = self.is_gallery(&common.config);
        if !ui.is_blocked() {
            self.keys(ui, &mut go);
        }
        title_bar(ui, common, &self.crumbs, &mut go);
        self.head(ui, Rect::new(20.0, BAR, window.w - 40.0, HEAD), gallery);
        let card = Rect::new(12.0, BAR + HEAD, window.w - 24.0, window.h - BAR - HEAD - FOOT);
        ui.c.fill(card, 12.0, t.card);
        ui.c.border(card, 12.0, t.card_line, 1.0);
        self.entries(ui, card, gallery, common, &mut go);
        self.foot(ui, Rect::new(20.0, window.h - FOOT, window.w - 40.0, FOOT), &common.config, &mut go);
        ui.block(blocked);
        self.menus(ui, common, &mut go);
        go
    }

    fn head(&mut self, ui: &mut Ui, mut area: Rect, gallery: bool) {
        let (c, t) = (ui.c, ui.t);
        let more = area.cut_right(36.0, 4.0).center(36.0, 34.0);
        if ui.icon_button("more", more, icon::MORE, tr("더 보기", "More"), true) {
            self.menu = Some(Menu::below(more, self.general_menu()));
        }
        let mut views = area.cut_right(72.0, 8.0).center(72.0, 34.0);
        c.fill(views, 9.0, t.text.fade(0.05));
        views = views.inset(2.0);
        if ui.toggle_button("as-list", views.cut_left(34.0, 0.0), icon::LIST, tr("목록으로 보기", "View as list"), true, !gallery) {
            self.gallery = Some(false);
        }
        if ui.toggle_button("as-gallery", views, icon::GRID, tr("사진으로 보기", "View as pictures"), true, gallery) {
            self.gallery = Some(true);
        }
        let width = (ui.window().w * 0.24).clamp(150.0, 260.0);
        let field = area.cut_right(width, 14.0).center(width, 34.0);
        let hint = if self.bundle().is_some() { tr("압축파일 안에서 찾기", "Find in archive") } else { tr("이 폴더에서 찾기", "Find in this folder") };
        let (changed, _) = ui.field("search", field, &mut self.search, Some(icon::SEARCH), hint, false);
        if changed {
            self.content.search(&self.search.text());
            ui.scroll_to(self.key, 0.0);
        }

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
            x += chip(c, x, title.cy() + 1.0, label, *glyph, text, back) + 6.0;
        }
        let mut x = rows.x;
        let summary = if self.content.is_searching() {
            trf!("찾은 항목 {}개", format_count(self.content.rows.len() as u64); "Found {}", many(self.content.rows.len() as u64, "item"))
        } else {
            describe(&self.content.all, self.bundle().is_some())
        };
        x += c.text(rows, &summary, SMALL, Align::Left, t.dim);
        if let Some(bundle) = self.bundle().filter(|_| folder == 0) {
            if let Some(code_page) = bundle.code_page.or(bundle.info.code_page) {
                let label = trf!("이름: {}", "Names: {}", encoding(code_page).unwrap_or(tr("이름 인코딩", "encoding")));
                x += c.text_width("  ·  ", SMALL);
                c.text(Rect { x: x - 12.0, w: 12.0, ..rows }, "·", SMALL, Align::Left, t.dim);
                if ui.link("encoding", x, rows.y, rows.h, &label, SMALL) {
                    let items = ENCODINGS.iter().enumerate().map(|(i, (cp, name))| {
                        MenuItem::new(command::ENCODING + i as u32, None, name.get()).checked(*cp == bundle.code_page)
                    });
                    self.menu = Some(Menu::below(Rect::new(x, rows.y, 60.0, rows.h), items.collect()));
                }
            }
        }
    }

    fn entries(&mut self, ui: &mut Ui, card: Rect, gallery: bool, common: &mut Common, go: &mut Option<Go>) {
        let (c, t) = (ui.c, ui.t);
        let mut view = card.inset(1.0);
        if !gallery && !self.content.rows.is_empty() {
            self.columns(ui, view.cut_top(33.0, 0.0));
        }
        if ui.s.input.ctrl && ui.s.input.wheel != 0.0 && gallery && ui.is_over(view) {
            let by = std::mem::take(&mut ui.s.input.wheel);
            common.config.tile = ((common.config.tile as f32 * 1.12f32.powf(-by)) as u32).clamp(88, 320);
            let tile = common.config.tile;
            Config::update(|c| c.tile = tile);
        }
        // The empty part, below everything else: clicking it clears the selection.
        let empty = ui.touch(self.key ^ 2, view);
        if empty.pressed {
            self.content.clear();
            self.search.quiet = true;
            ui.s.focus = Some(search_id());
        }
        if empty.right && self.menu.is_none() {
            let at = ui.s.input.mouse;
            self.content.clear();
            self.menu = Some(Menu::at(at, self.general_menu()));
        }
        let count = self.content.rows.len();
        self.grid = if gallery { Grid::gallery(view.w, common.config.tile as f32) } else { Grid::list(view.w) };
        self.page = view.h as usize;
        self.cells.clear();
        if count == 0 {
            self.pressed = None;
            if let Some(thumbs) = &mut self.thumbs {
                thumbs.want(std::iter::empty());
                thumbs.update(ui.c);
            }
            self.nothing(ui, view);
            return;
        }
        self.scroll_to_goal(ui);
        let height = self.grid.height(count);
        let offset = ui.scroll(self.key, view, height);
        let visible = self.grid.visible(offset, view.h, count);
        self.request_thumbs(ui, visible.clone(), gallery);

        // Slides in from the side it was entered from.
        let shown = ui.glide_from(self.key ^ 1, if self.slides { 0.0 } else { 1.0 }, 1.0, 0.2);
        ui.push_clip(view);
        let shift = (1.0 - shown) * 18.0 * self.direction;
        let mut draw = |ui: &mut Ui| {
            for i in visible.clone() {
                let cell = self.grid.cell(i).moved(view.x, view.y - offset);
                self.interact(ui, i, if gallery { cell } else { Rect { x: view.x, w: view.w - 14.0, ..cell } }, go);
                if gallery {
                    self.tile(ui, i, cell, common);
                } else {
                    self.row(ui, i, cell, common);
                }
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
        if offset + view.h < height - 1.0 {
            let shade = Rect::new(view.x, view.bottom() - 18.0, view.w - 14.0, 18.0);
            let back = if t.dark { Color::BLACK } else { Color::hex(0x7C9A90) };
            c.gradient(shade, 11.0, (0.0, shade.y), (0.0, shade.bottom()), &[(0.0, back.alpha(0.0)), (1.0, back.alpha(0.10))]);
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
    fn columns(&mut self, ui: &mut Ui, area: Rect) {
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

    fn row(&mut self, ui: &mut Ui, i: usize, rect: Rect, common: &mut Common) {
        let (c, t) = (ui.c, ui.t);
        let node_id = self.content.rows[i];
        let tree = self.content.tree.clone();
        let node = tree.get(node_id);
        self.highlight(ui, i, rect, 7.0);
        let [name, modified, size] = column_places(rect);

        let mut name = name;
        let slot = name.cut_left(26.0, 10.0);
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
                let rect = slot.center(26.0, 26.0);
                c.image_cover(&image, rect, 5.0, 1.0, shown);
                self.cells.push((node_id, rect, 5.0));
            }
            None => {
                let rect = slot.center(20.0, 20.0);
                common.icons.draw(c, &t, rect, &node.name, node.is_dir(), 1.0);
                if node.kind == Kind::Image {
                    self.cells.push((node_id, rect, 4.0));
                }
            }
        }
        let width = c.text(name, &node.name, BODY, Align::Left, t.text);
        if c.text_width(&node.name, BODY) > name.w + 0.5 {
            let over = ui.is_over(rect) && self.pressed.is_none();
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
        if let Some(ticks) = node.modified.filter(|_| modified.w > 0.0) {
            c.text(modified, &shell::format_time(ticks), SMALL.tabular(), Align::Right, t.dim);
        }
        if let Some(bytes) = node.size {
            c.text(size, &format_size(bytes), SMALL.tabular(), Align::Right, t.dim);
        }
    }

    /// Background of selected rows and of the one under the mouse.
    fn highlight(&mut self, ui: &mut Ui, i: usize, rect: Rect, radius: f32) {
        let node = self.content.rows[i];
        let t = ui.t;
        let over = ui.is_over(rect) && self.pressed.is_none_or(|(row, _)| row == i);
        let hover = ui.glide(self.key ^ id(("over", node)), over as u8 as f32, 0.12);
        if self.content.is_selected(node) {
            // Neighbouring selected rows form one block.
            ui.c.fill(rect, radius, t.tint);
        }
        ui.c.fill(rect, radius, t.hover.fade(hover));
        if self.content.cursor == Some(i) && self.show_cursor {
            ui.c.border(rect, radius, t.accent.fade(0.75), 1.0);
        }
    }

    /// How much of a thumbnail can be seen.
    fn arrival(&mut self, ui: &mut Ui, node: u32, has_come: bool) -> f32 {
        let (arrival, shown) = Arrival::next(self.arrivals.get(&node).copied(), has_come, ui.s.time, self.frames);
        self.arrivals.insert(node, arrival);
        ui.s.animating |= matches!(arrival, Arrival::Fading(_));
        shown
    }

    fn tile(&mut self, ui: &mut Ui, i: usize, rect: Rect, common: &mut Common) {
        const RADIUS: f32 = 10.0;
        let (c, t) = (ui.c, ui.t);
        let node_id = self.content.rows[i];
        let tree = self.content.tree.clone();
        let node = tree.get(node_id);
        let selected = self.content.is_selected(node_id);
        let face = Rect { h: rect.w, ..rect };
        let over = ui.is_over(rect) && self.pressed.is_none_or(|(row, _)| row == i);
        let hover = ui.glide(self.key ^ id(("over", node_id)), over as u8 as f32, 0.16);
        let lit = ui.glide(self.key ^ id(("lit", node_id)), selected as u8 as f32, 0.14);
        if lit > 0.0 {
            c.fill(rect.inset_xy(-5.0, -5.0), RADIUS + 4.0, t.tint.fade(lit));
        }

        // A picture, or a stack of them for a folder.
        let is_picture = node.kind == Kind::Image;
        let cover = if node.is_dir() { *self.covers.entry(node_id).or_insert_with(|| tree.cover(node_id)) } else { is_picture.then_some(node_id) };
        let picture = cover.and_then(|n| self.place.picture_id(n)).zip(self.thumbs.as_mut()).map(|(p, thumbs)| (thumbs.is_broken(p), p));
        let sheet = if node.is_dir() && matches!(picture, Some((false, _))) {
            for (side, top, strength) in [(16.0, 2.0, 0.10), (9.0, 6.0, 0.18)] {
                c.fill(Rect::new(face.x + side, face.y + top, face.w - 2.0 * side, 30.0), RADIUS, t.text.fade(strength));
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
                    c.shadow(sheet.moved(0.0, 3.0), RADIUS, 9.0, 0.22 * hover);
                }
                if shown < 1.0 {
                    c.fill(sheet, RADIUS, t.text.fade(0.05));
                }
                c.image_cover(&image, sheet, RADIUS, 1.0 + 0.045 * hover, shown);
                c.border(sheet, RADIUS, t.text.fade(0.08), 1.0);
                if node.is_dir() {
                    // Number of files on a dark veil.
                    let veil = Rect::new(sheet.x, sheet.bottom() - 44.0, sheet.w, 44.0);
                    let stops = [(0.0, Color::BLACK.alpha(0.0)), (1.0, Color::BLACK.alpha(0.55))];
                    c.layer(sheet, RADIUS, 1.0, || c.gradient(veil, 0.0, (0.0, veil.y), (0.0, veil.bottom()), &stops));
                    let mut line = Rect::new(sheet.x + 11.0, sheet.bottom() - 27.0, sheet.w - 22.0, 20.0);
                    c.icon(line.cut_left(14.0, 6.0), icon::FOLDER, 13.0, Color::WHITE);
                    c.text(line, &format_count(node.files as u64), SMALL_STRONG, Align::Left, Color::WHITE);
                }
            }
            None => {
                let waiting = is_picture && matches!(picture, Some((false, _)));
                c.fill(sheet, RADIUS, t.text.fade(0.045 + 0.03 * hover));
                if !waiting {
                    let side = (face.w * 0.42).min(72.0);
                    common.icons.draw(c, &t, face.center(side, side), &node.name, node.is_dir(), 1.0);
                }
            }
        }
        if is_picture {
            self.cells.push((node_id, sheet, RADIUS));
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
            c.border(sheet.inset(-1.0), RADIUS + 1.0, t.accent.fade(lit), 2.5);
            let badge = (sheet.right() - 15.0, sheet.y + 15.0);
            c.circle(badge, 9.5 * lit, t.accent);
            c.icon(Rect::new(badge.0 - 8.0, badge.1 - 8.0, 16.0, 16.0), icon::CHECK, 10.0, t.on_accent.fade(lit));
        }
        if self.content.cursor == Some(i) && self.show_cursor && !selected {
            c.border(sheet.inset(-2.0), RADIUS + 2.0, t.accent.fade(0.7), 1.0);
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
        let mut thumb = |i: usize| {
            let node = self.content.rows[i];
            let picture = match tree.get(node).kind {
                Kind::Image => Some(node),
                Kind::Folder if gallery => *self.covers.entry(node).or_insert_with(|| tree.cover(node)),
                _ => None,
            };
            Some((self.place.picture_id(picture?)?, Detail::Thumb(side)))
        };
        let seen: Vec<_> = visible.filter_map(&mut thumb).collect();
        let ahead = ahead.filter_map(&mut thumb).filter(|key| !seen.contains(key)).collect();
        let thumbs = self.thumbs.get_or_insert_with(|| loader(&self.place, self.waker));
        // In this order, so that nothing is taken over that has just been scrolled away.
        thumbs.want_near(seen, ahead, Vec::new());
        thumbs.update(ui.c);
    }

    // ---- mouse ----

    fn interact(&mut self, ui: &mut Ui, i: usize, rect: Rect, go: &mut Option<Go>) {
        let node = self.content.rows[i];
        let touch = ui.touch(self.key ^ id(("row", node)), rect);
        let (ctrl, shift, mouse) = (ui.s.input.ctrl, ui.s.input.shift, ui.s.input.mouse);
        if touch.pressed {
            ui.s.focus = Some(search_id());
            self.search.quiet = true;
            self.show_cursor = false;
            self.content.press(i, ctrl, shift);
            self.pressed = Some((i, mouse));
            if touch.double && !ctrl && !shift {
                self.pressed = None;
                *go = self.activate(node);
            }
        }
        if let Some((_, from)) = self.pressed.filter(|(row, _)| *row == i && touch.held) {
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
            (_, Kind::Video) if plays_here(&Config::load()) => return self.watch(&[node]),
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
            (Place::Archive(_), Kind::Paper | Kind::Video | Kind::Other) => Go::Fetch(vec![node], Then::Document),
        })
    }

    /// Only one thing is selected, and it is something to read here.
    fn has_chosen_book(&self, config: &Config) -> bool {
        let [node] = self.content.chosen.as_slice() else { return false };
        let node = self.content.tree.get(*node);
        node.kind == Kind::Book || opens_here(&node.name, config)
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

    /// Plays films. One stands for all around it, and several mean exactly those.
    fn watch(&self, nodes: &[u32]) -> Option<Go> {
        let tree = &self.content.tree;
        let among = |nodes: &[u32]| -> Vec<u32> { nodes.iter().copied().filter(|n| tree.get(*n).kind == Kind::Video).collect() };
        let films = among(nodes);
        if films.len() > 1 {
            return Some(Go::Watch { nodes: films, at: 0 });
        }
        let all = match &self.place {
            Place::Archive(_) => self.films.clone(),
            Place::Folder(_) => among(&self.content.rows),
        };
        let at = self.first_film(nodes).and_then(|film| all.iter().position(|n| *n == film)).unwrap_or(0);
        (!all.is_empty()).then_some(Go::Watch { nodes: all, at })
    }

    /// The one that is played first if these are chosen.
    fn first_film(&self, nodes: &[u32]) -> Option<u32> {
        let tree = &self.content.tree;
        let chosen = nodes.iter().copied().find(|n| tree.get(*n).kind == Kind::Video);
        if self.films.is_empty() {
            return chosen;
        }
        let inside = || nodes.iter().filter(|n| tree.get(**n).is_dir()).find_map(|n| tree.first_video(*n));
        // Nothing chosen at all: one from the folder that is shown.
        chosen.or_else(inside).or_else(|| tree.first_video(self.content.folder)).or_else(|| self.films.first().copied())
    }

    /// The same for what is chosen now. Looking for it takes a while in large archives, so that is not done in every frame.
    fn next_film(&mut self) -> Option<u32> {
        let version = self.content.version;
        if let Some((_, film)) = self.first.filter(|(own, _)| *own == version) {
            return film;
        }
        let film = self.first_film(&self.content.chosen);
        self.first = Some((version, film));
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

    fn keys(&mut self, ui: &mut Ui, go: &mut Option<Go>) {
        let searching = !self.search.is_empty();
        // From a button, these keys lead back to the list.
        let leads_back = |k: &Key| !k.ctrl && !k.alt && [VK_DOWN, VK_UP, VK_NEXT, VK_PRIOR].contains(&VIRTUAL_KEY(k.code));
        if ui.s.input.keys.iter().any(leads_back) {
            ui.s.focus = Some(search_id());
        }
        let free = ui.is_focused(search_id()) || ui.s.focus.is_none();
        if ui.key_with(VK_LEFT, false, true) || std::mem::take(&mut ui.s.input.back) {
            *go = Some(Go::Back);
        }
        if ui.key_with(VK_RIGHT, false, true) || std::mem::take(&mut ui.s.input.forward) {
            *go = Some(Go::Forward);
        }
        if ui.key_with(VK_UP, false, true) {
            *go = self.up();
        }
        if ui.key(VK_F5) || ui.key_with(VK_R, true, false) {
            *go = Some(Go::Reload);
        }
        if ui.key_with(VK_F, true, false) || ui.key(VK_F3) {
            ui.s.focus = Some(search_id());
            self.search.quiet = false;
        }
        if ui.key_with(VK_W, true, false) {
            ui.s.close = true;
        }
        if ui.key(VK_ESCAPE) {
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
                *go = self.command(command::REMOVE);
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
        if !self.content.chosen.is_empty() && ui.key_with(VK_C, true, false) {
            *go = self.command(command::COPY);
        }
        if ui.key(VK_RETURN) {
            *go = self.enter_pressed();
        }
    }

    fn enter_pressed(&self) -> Option<Go> {
        match self.content.chosen.as_slice() {
            [] => self.content.cursor.and_then(|c| self.activate(self.content.rows[c])),
            [one] => self.activate(*one),
            several if self.content.picked.pictures == several.len() => self.look(several),
            several if self.content.picked.videos == several.len() && plays_here(&Config::load()) => self.watch(several),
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

    fn command(&mut self, command: u32) -> Option<Go> {
        let chosen = self.content.chosen.clone();
        let jobs = |requests: Vec<ExtractRequest>| (!requests.is_empty()).then(|| Go::Jobs(requests.into_iter().map(Request::Extract).collect()));
        match (command, &self.place) {
            (command::OPEN, _) | (command::READ, Place::Folder(_)) => self.enter_pressed(),
            (command::READ, Place::Archive(_)) => Some(Go::Read(Begin::Resume)),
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
            (command::REVEAL, place) => {
                let single = chosen.first().filter(|_| chosen.len() == 1);
                let path = match (place, single) {
                    (Place::Folder(folder), Some(node)) => folder.paths(&[*node]).remove(0),
                    (place, _) => place.path().to_path_buf(),
                };
                Some(Go::Reveal(path))
            }

            (command::EXTRACT, Place::Archive(bundle)) => jobs(vec![if chosen.is_empty() { self.whole(bundle, false) } else { self.part(bundle) }]),
            (command::EXTRACT, Place::Folder(_)) => jobs(self.chosen_archives(false)),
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
                let nested = self.bundle().is_some_and(|b| b.inside.is_some());
                let can_delete = !nested && requests.iter().all(|r| r.selection.is_none());
                (!requests.is_empty()).then(|| Go::Ask(Dialog::Extract(Box::new(ExtractForm::new(requests, home, what, can_delete)))))
            }

            (_, _) if command >= command::ENCODING => ENCODINGS.get((command - command::ENCODING) as usize).map(|(cp, _)| Go::Encoding(*cp)),
            (command::UNLOCK, _) => Some(Go::Unlock(None)),
            (command::TEST, place) => Some(Go::Jobs(vec![Request::Test(place.path().to_path_buf())])),
            (command::ADD, _) => Some(Go::PickAdditions),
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
            let (is_book, is_film) = (self.has_chosen_book(&config), kind == Kind::Video && plays_here(&config));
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
        } else if picked.videos > 1 && plays_here(&Config::load()) {
            items.push(MenuItem::new(command::WATCH, Some(icon::PLAY), trf!("동영상 {}개만 재생", picked.videos; "Play only {}", many(picked.videos as u64, "video"))));
        }
        match &self.place {
            Place::Archive(bundle) => {
                items.push(MenuItem::new(command::EXTRACT, Some(icon::ZIP), tr("선택한 것만 풀기", "Extract selected")));
                items.push(MenuItem::new(command::EXTRACT_TO, Some(icon::EXPORT), tr("다른 곳에 풀기…", "Extract to…")));
                items.push(MenuItem::new(command::COPY, Some(icon::COPY), tr("복사", "Copy")).hint("Ctrl+C"));
                if bundle.can_change() {
                    items.push(MenuItem::separator());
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
                items.push(MenuItem::new(command::COPY, Some(icon::COPY), tr("복사", "Copy")).hint("Ctrl+C"));
                items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER), tr("탐색기에서 보기", "Show in Explorer")));
                items.push(MenuItem::separator());
                items.push(MenuItem::new(command::REMOVE, Some(icon::TRASH), tr("휴지통으로 보내기", "Move to Recycle Bin")).hint("Del"));
            }
        }
        items
    }

    fn general_menu(&self) -> Vec<MenuItem> {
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
                    items.push(MenuItem::new(command::COMMENT, Some(icon::INFO), tr("설명 보기", "View comment")));
                }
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
        for (command, column, label) in
            [(command::BY_NAME, Column::Name, tr("이름순", "By name")), (command::BY_DATE, Column::Modified, tr("날짜순", "By date")), (command::BY_SIZE, Column::Size, tr("크기순", "By size"))]
        {
            items.push(MenuItem::new(command, None, label).checked(self.content.column == column));
        }
        items
    }

    fn menus(&mut self, ui: &mut Ui, _: &mut Common, go: &mut Option<Go>) {
        let Some(menu) = &mut self.menu else { return };
        match menu.frame(ui) {
            MenuResult::Open => {}
            MenuResult::Closed => self.menu = None,
            MenuResult::Chosen(command) => {
                self.menu = None;
                *go = self.command(command);
            }
        }
        ui.s.animating |= self.menu.is_none();
    }

    // ---- bottom bar ----

    fn foot(&mut self, ui: &mut Ui, area: Rect, config: &Config, go: &mut Option<Go>) {
        let (c, t) = (ui.c, ui.t);
        let picked = self.content.picked;
        let some = picked.entries > 0;
        let folder_has_pictures = self.content.all.pictures > 0;
        // Whether a film has to be unpacked can be seen before somebody plays it.
        let film = if self.films.is_empty() || !plays_here(config) { None } else { self.next_film() };
        let free = film.map(|_| self.free_memory(ui.s.time));
        let effort = film.zip(free).and_then(|(film, free)| self.effort(film, config, free));
        // From right to left: command, symbol, label, whether it may shrink to its symbol.
        let mut buttons: Vec<(u32, char, &str, bool)> = Vec::new();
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
                if bundle.tree.cover(0).is_some() {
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
                if picked.videos == picked.entries && plays_here(config) {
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
                if self.content.all.videos > 0 && plays_here(config) {
                    buttons.push((command::WATCH, icon::PLAY, tr("재생", "Play"), folder_has_pictures));
                }
                buttons.push((command::COMPRESS, icon::ZIP, tr("이 폴더 압축", "Compress folder"), true));
            }
        }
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
                *go = self.command(command);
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
        let (first, second) = self.notes(some, &picked, config);
        let bad = matches!((&self.forecast, self.bundle()), (Some(Ok(f)), Some(b)) if !some && f.free.is_some_and(|free| free < b.info.unpacked_size()));
        if second.is_empty() {
            c.text(rows, &first, BODY, Align::Left, t.dim);
        } else {
            c.text(rows.cut_top(22.0, 0.0), &first, BODY, Align::Left, t.text);
            c.text(rows, &second, SMALL, Align::Left, if bad { t.danger } else { t.dim });
        }
    }

    /// What is selected and where it would go.
    fn notes(&self, some: bool, picked: &Totals, config: &Config) -> (String, String) {
        let chosen = || {
            let size = if picked.bytes > 0 { format!(" · {}", format_size(picked.bytes)) } else { String::new() };
            trf!("{}개 선택{size}", "{} selected{size}", format_count(picked.entries as u64))
        };
        match &self.place {
            Place::Folder(folder) => {
                let free = folder.free.map(|f| trf!("남은 공간 {}", "{} free", format_size(f))).unwrap_or_default();
                if some { (chosen(), free) } else { (free, String::new()) }
            }
            Place::Archive(bundle) => {
                let folder = |name: &str| trf!("‘{name}’ 폴더에 풉니다", "To folder ‘{name}’");
                let forecast = match &self.forecast {
                    Some(Ok(f)) => Some(f),
                    _ => None,
                };
                if some {
                    let as_it_is = self.content.chosen.len() == 1 || config.new_folder == NewFolder::Never;
                    let target = match &config.extract_to {
                        _ if !as_it_is => folder(&bundle.info.base_name()),
                        Some(place) => folder(&folder_name(place)),
                        None => tr("압축파일이 있는 곳에 풉니다", "To where the archive is").into(),
                    };
                    return (chosen(), target);
                }
                let Some(forecast) = forecast else { return Default::default() };
                let name = folder_name(&forecast.output);
                let first = match &forecast.place {
                    Some(place) => trf!("‘{place}’ 안에 ‘{name}’{} 풉니다", if forecast.is_file { " 파일로" } else { " 폴더로" }; "To ‘{name}’ in ‘{place}’"),
                    None if forecast.is_file => trf!("‘{name}’ 파일로 풉니다", "To file ‘{name}’"),
                    None => folder(&name),
                };
                let needed = bundle.info.unpacked_size();
                let second = match forecast.free {
                    Some(free) if free < needed => trf!("공간이 모자랍니다 · {} 필요, {} 남음", "Needs {} · only {} free", format_size(needed), format_size(free)),
                    Some(free) => trf!("풀면 {} · 남은 공간 {}", "Uses {} · {} free", format_size(needed), format_size(free)),
                    None => trf!("풀면 {}", "Uses {}", format_size(needed)),
                };
                (first, second)
            }
        }
    }
}

fn films(place: &Place) -> Vec<u32> {
    match place {
        Place::Archive(bundle) => bundle.tree.videos_below(0),
        Place::Folder(_) => Vec::new(),
    }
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
fn title_of(requests: &[ExtractRequest]) -> String {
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

/// Name, date and size in a row. Narrow windows go without the date.
fn column_places(mut row: Rect) -> [Rect; 3] {
    row = row.inset_xy(10.0, 0.0);
    let size = row.cut_right(78.0, 18.0);
    let modified = if row.w > 380.0 { row.cut_right(118.0, 18.0) } else { Rect { w: 0.0, ..row } };
    [row, modified, size]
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
fn format_label(format: &str) -> String {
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
        kind_of_file(&name, size) == Kind::Video && plays_here(config)
    };
    path.is_dir() || matches!(kind_of(&name), Kind::Image | Kind::Archive | Kind::Book) || opens_here(&name, config) || is_film()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    use dz_engine::create::{Kind as Format, Level};
    use dz_engine::{Archive, OpenOptions};

    use crate::store::Store;
    use crate::stream::tests::{film, Folder};
    use crate::tree::Tree;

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
}
