//! The viewer for books with text, a page of the main window. How much fits onto a page depends on the window and on the
//! letters, so the place where someone is reading is a position in the text and not the number of a page.

use std::collections::BTreeSet;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dz_engine::lang::tr;
use dz_engine::trf;
use dz_engine::util::format_count;
use dz_engine::{ArchiveInfo, Control};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::BAR as HEAD;
use crate::chrome::{self, below_title, shorten, Ending, Offer, Toast, Watch, FOOT, PAUSE};
use crate::comic::{self, Volumes};
use crate::config::{self, Amount, BookFont, BookPages, Config, Controls, NextVolume, Paper, Reading};
use crate::edit::set_clipboard;
use crate::epub::{Book, Chapter, Fault, Files, Link, Run, Spot, Text, PICTURE};
use crate::flip::{self, Flip, Scene};
use crate::gfx::{self, Align, Canvas, Color, Rect};
use crate::pages::{page_at, Finished, Form, Page, Press};
use crate::printer::{Lit, Printer};
use crate::session::{Session, WindowSession};
use crate::shell;
use crate::sidebar::{self, Choice, Sidebar, Tab};
use crate::store::{Reach, Store};
use crate::styles;
use crate::task::Task;
use crate::theme::{icon, Theme, BODY, DARK, LIGHT, SMALL, SMALL_STRONG, STRONG};
use crate::typeset::{self, Manner, Setting};
use crate::ui::{id, Cursor, Look, Menu, MenuItem, MenuResult, Ui};
use crate::viewer::{title_of, Begin, Leave, Origin};
use crate::window::{is_dark, Waker};

/// A place stays known until this many pages were turned after leaving it.
const FORGOTTEN: u32 = 3;

/// A book, and the archive that its files come from.
#[derive(Clone)]
pub struct Volume {
    pub book: Arc<Book>,
    files: Arc<Files>,
    /// A text that has come out of an archive lies in this temporary folder.
    session: Option<Arc<WindowSession>>,
    /// What was in the file when it was read, see [`comic::print_in`].
    print: Option<u64>,
}

impl Volume {
    /// Takes a moment, so this belongs on a background thread. The store has to know all files.
    pub fn read(info: &ArchiveInfo, store: &Arc<Store>) -> Result<Volume, Fault> {
        let own = store.clone();
        let paths = info.items.iter().filter(|item| !item.is_dir).map(|item| (item.path.clone(), item.index));
        let files = Files::new(paths, move |number| own.read(number, &Control::default()));
        let own = store.clone();
        let files = Arc::new(files.with_starts(move |number, count| own.read_start(number, count, Reach::Anywhere, &Control::default())));
        // Whatever is wrong with a book, its archive can be opened all the same.
        let book = catch_unwind(AssertUnwindSafe(|| Book::read(&files))).unwrap_or(Err(Fault::Empty))?;
        let print = comic::print_of(&Origin::Archive(info.path.clone()));
        Ok(Volume { book: Arc::new(book), files, session: None, print })
    }

    /// A text file, which has nothing around it.
    pub fn of_text(book: Book, print: Option<u64>, session: Option<Session>) -> Volume {
        Volume { book: Arc::new(book), files: Arc::new(Files::none()), session: session.map(|s| Arc::new(WindowSession::new(s))), print }
    }

    /// There is no archive behind it.
    pub fn is_text(&self) -> bool {
        self.files.is_empty()
    }

    pub fn is_inside(&self) -> bool {
        self.session.is_some()
    }
}

/// The colors of the paper and of everything on it. `dark` is what the rest of the program looks like.
fn look(config: &Config, dark: bool) -> Theme {
    let (ground, ink, popup, usual) = match config.paper {
        Paper::Dark => (0x151917, 0xC9CFCB, 0x272D2B, DARK),
        Paper::Auto if dark => (0x151917, 0xC9CFCB, 0x272D2B, DARK),
        Paper::Cream => (0xF6F0E2, 0x2E2A22, 0xFFFCF5, LIGHT),
        Paper::Auto | Paper::White => (0xFCFCFB, 0x1E2422, 0xFFFFFF, LIGHT),
    };
    let ink = Color::hex(ink);
    Theme { base: Color::hex(ground), text: ink, dim: ink.alpha(0.68), faint: ink.alpha(0.46), popup: Color::hex(popup), ..usual }
}

/// What the window looks like while a book is in it: the color of the paper, and everything that goes with it.
pub fn backdrop(config: &Config) -> (Color, Theme) {
    let theme = look(config, is_dark());
    (theme.base, theme)
}

/// Where the pages are in the window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Plan {
    form: Form,
    /// There is room for two of them.
    pairs: bool,
    /// Left edges of the text.
    left: [f32; 2],
    top: f32,
}

impl Plan {
    /// `needs_book_font` if the book cannot be read without its own fonts.
    fn new(view: Rect, config: &Config, needs_book_font: bool, locale: &'static str, scale: f32) -> Plan {
        let em = config.book_size as f32;
        // How long lines may become, in ems, and how much of the window stays free beside them.
        let (longest, side) = match config.book_margin {
            Amount::Small => (46.0, 28.0),
            Amount::Usual => (36.0, 48.0),
            Amount::Large => (28.0, 72.0),
        };
        let gap = (4.0 * em).clamp(56.0, 96.0);
        let one = view.w - 2.0 * side;
        let half = (one - gap) / 2.0;
        let pairs = match config.book_pages {
            BookPages::Auto => half >= 20.0 * em && view.w > view.h * 1.15,
            BookPages::One => false,
            BookPages::Two => half >= 8.0 * em,
        };
        // Whole pixels, so that letters stand the same way on both pages.
        let snap = |length: f32| (length * scale).round() / scale;
        let width = snap((if pairs { half } else { one }).min(longest * em).max(4.0 * em));
        let all = if pairs { 2.0 * width + gap } else { width };
        let (top, bottom) = (snap((view.h * 0.085).clamp(64.0, 100.0)), (view.h * 0.1).clamp(76.0, 116.0));
        let (serif, spacing) = (config.book_font == BookFont::Serif, config.book_spacing as f32 / 100.0);
        let use_book_font = config.book_font == BookFont::Book || needs_book_font;
        let manner = Manner { serif, use_book_font, em, spacing, justified: config.justify, locale, scale };
        let height = snap(view.h - top - bottom).max(manner.line(1.0));
        let left = [snap(view.cx() - all / 2.0), snap(view.cx() + gap / 2.0)];
        Plan { form: Form { manner, width, height }, pairs, left, top }
    }
}

/// Pages that are seen at the same time.
#[derive(Clone)]
struct Sheet {
    plan: Plan,
    chapter: usize,
    pages: Arc<Vec<Page>>,
    /// Which of the chapter's pages these are.
    shown: Range<usize>,
}

impl Sheet {
    /// The pages with their numbers in the chapter, and where the upper left corners of their texts are.
    fn leaves(&self) -> impl Iterator<Item = (usize, &Page, (f32, f32))> {
        self.shown.clone().zip(self.plan.left).map(|(number, x)| (number, &self.pages[number], (x, self.plan.top)))
    }

    fn holds(&self, spot: Spot) -> bool {
        spot.chapter as usize == self.chapter && self.shown.contains(&page_at(&self.pages, spot.at))
    }

    /// The beginning of its first page.
    fn start(&self) -> Spot {
        Spot { chapter: self.chapter as u32, at: self.pages[self.shown.start].at }
    }

    fn is_same(&self, other: &Sheet) -> bool {
        self.plan == other.plan && self.chapter == other.chapter && self.shown == other.shown
    }
}

/// A place that was written down, unless it is not in this book. The file may be another one by now, even if it has the
/// same name and length.
fn spot_in(book: &Book, (chapter, at): (u32, u32)) -> Option<Spot> {
    let length = book.chapters.get(chapter as usize)?.length;
    (at < length.max(1)).then_some(Spot { chapter, at })
}

/// Places that an older version has written down become those of this one.
fn bring_up(mut reading: Reading, book: &Book) -> Reading {
    if reading.is_old {
        for (chapter, at) in std::iter::once(&mut reading.place).chain(&mut reading.marks) {
            *at = book.chapters.get(*chapter as usize).map_or(*at, |c| c.place_now(*at));
        }
        reading.is_old = false;
    }
    reading
}

/// Marks that were made or taken away in this window and have not been written down yet. All others may have been changed
/// by another window that shows the same book.
#[derive(Clone, Default)]
struct Strokes {
    added: BTreeSet<Spot>,
    removed: BTreeSet<Spot>,
}

impl Strokes {
    fn add(&mut self, spot: Spot) {
        self.removed.remove(&spot);
        self.added.insert(spot);
    }

    fn remove(&mut self, spot: Spot) {
        self.added.remove(&spot);
        self.removed.insert(spot);
    }

    fn forget(&mut self, spot: Spot) {
        self.added.remove(&spot);
        self.removed.remove(&spot);
    }

    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    /// What becomes of marks that are written down by now.
    fn on(&self, marks: impl IntoIterator<Item = Spot>) -> Vec<Spot> {
        let marks: BTreeSet<Spot> = marks.into_iter().filter(|m| !self.removed.contains(m)).chain(self.added.iter().copied()).collect();
        marks.into_iter().collect()
    }
}

/// What a little number in the text stands for.
struct Note {
    spot: Spot,
    text: Text,
    /// Where the number is.
    from: Rect,
}

pub struct Reader {
    pub path: PathBuf,
    volume: Volume,
    config: Config,
    /// Stands for this book in the registry.
    own: u64,
    /// What is written there already.
    known: Option<Reading>,

    // ---- where we are ----
    /// Something on the pages that can be seen: their beginning, or what was looked for.
    place: Spot,
    /// Someone pages back into this chapter, so its last pages are wanted.
    from_end: bool,
    /// Direction of the last step, until its pages are shown.
    turned: Option<bool>,
    /// Where a link or something else has led away from, and how many pages were turned since then.
    back: Option<(Spot, u32)>,
    marks: Vec<Spot>,
    strokes: Strokes,
    /// Those that were made while nothing was to be written down. They are gone with this window, whatever is set later.
    fleeting: Strokes,
    /// Place and time of the last bookmark.
    saved: (Spot, f64),

    // ---- the pages ----
    locale: &'static str,
    plan: Plan,
    press: Press,
    /// What it was told to do.
    ordered: Option<(Form, usize)>,
    chapters: Vec<Option<Finished>>,
    /// How many pages there are before each chapter, and before the end. Empty until all of them are finished.
    before: Vec<usize>,
    printer: Printer,
    /// What is on the screen.
    shown: Option<Sheet>,
    shown_since: f64,
    flip: Option<Flip>,

    // ---- the mouse ----
    wheel: f32,
    pressed_at: (f32, f32),
    /// The place in the chapter where the button went down.
    grip: Option<u32>,
    /// Selected letters: a chapter, and two places in it.
    chosen: Option<(usize, u32, u32)>,
    /// The next click only ends the selection.
    had_chosen: bool,

    // ---- other volumes ----
    volumes: Volumes,
    finding: Option<Task<Volumes>>,
    ending: Option<Ending>,

    // ---- on top of the pages ----
    changed_at: f64,
    opened_at: Option<f64>,
    watch: Watch,
    /// How the tools came out before they waited for the mouse.
    not_near: Controls,
    /// How much of what is written above and below the text can be seen while there are no tools.
    margins: (f32, f32),
    /// Where the tools are.
    bar: Rect,
    /// The window has been brought to full screen for this, so leaving that means leaving the book.
    pub came_full: bool,
    greeting: Option<String>,
    toast: Toast,
    menu: Option<Menu>,
    sidebar: Sidebar,
    /// The card with the settings for letters and paper is open.
    dressing: bool,
    note: Option<Note>,
    leave: Option<Leave>,
    waker: Waker,
}

mod command {
    pub const MARK: u32 = 1;
    pub const COPY: u32 = 2;
    pub const CONTENTS: u32 = 3;
    pub const FIND: u32 = 4;
    pub const FLIP: u32 = 5;
    pub const NEAR: u32 = 6;
    pub const REVEAL: u32 = 7;
    pub const FILES: u32 = 8;
    pub const SETTINGS: u32 = 9;
    pub const NEXT_VOLUME: u32 = 10;
    pub const LAST_VOLUME: u32 = 11;
    pub const PIN: u32 = 12;
}

impl Reader {
    /// Goes on where reading has stopped the last time. Only whoever comes from the volume after this one begins at the
    /// end if nothing is known. `before` is the volume that was open until now.
    pub fn new(path: &Path, volume: Volume, begin: Begin, before: Option<&Reader>, config: &Config, waker: Waker) -> Reader {
        let origin = Origin::Archive(path.to_path_buf());
        let own = comic::keys(&origin).own;
        let book = volume.book.clone();
        let known = config::reading(own, volume.print).map(|k| bring_up(k, &book));
        let resumed = known.as_ref().filter(|_| config.remember_page).and_then(|k| spot_in(&book, k.place)).filter(|s| *s != Spot::default());
        let from_end = resumed.is_none() && begin == Begin::Last;
        let place = resumed.unwrap_or(if from_end { book.spot_at(1.0) } else { Spot::default() });
        let marks = Strokes::default().on(known.iter().flat_map(|k| &k.marks).filter_map(|m| spot_in(&book, *m)));
        let locale = typeset::locale(&book.language);
        let percent = (book.fraction(place) * 100.0).round().max(1.0);
        Reader {
            path: path.to_path_buf(),
            press: Press::start(book.clone(), volume.files.clone(), waker),
            printer: Printer::new(book.clone(), volume.files.clone(), waker),
            chapters: book.chapters.iter().map(|_| None).collect(),
            volume,
            config: config.clone(),
            own,
            known,
            place,
            from_end,
            turned: None,
            back: None,
            marks,
            strokes: Strokes::default(),
            fleeting: Strokes::default(),
            saved: (place, 0.0),
            locale,
            plan: Plan::new(Rect::default(), config, book.fonts.needs_book_font, locale, 1.0),
            ordered: None,
            before: Vec::new(),
            shown: None,
            shown_since: 0.0,
            flip: None,
            wheel: 0.0,
            pressed_at: (0.0, 0.0),
            grip: None,
            chosen: None,
            had_chosen: false,
            volumes: Volumes::default(),
            finding: Some(Task::start(waker, move || Volumes::find(&origin))),
            ending: None,
            changed_at: 0.0,
            opened_at: None,
            watch: Watch::new(before.is_some_and(|b| b.watch.moved)),
            not_near: Controls::Moving,
            margins: (1.0, 1.0),
            bar: Rect::default(),
            came_full: before.is_some_and(|b| b.came_full),
            greeting: if config::is_private() && begin != Begin::First && begin != Begin::Last {
                Some(chrome::PRIVATE.get().to_string())
            } else {
                resumed.map(|_| trf!("지난번에 읽던 곳부터 이어 봅니다 · {percent}%", "Continuing where you left off · {percent}%"))
            },
            toast: Toast::default(),
            menu: None,
            sidebar: Sidebar::new(),
            dressing: false,
            note: None,
            leave: None,
            waker,
        }
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        self.before.is_empty() || self.printer.is_loading() || self.finding.is_some() || self.flip.is_some() || self.sidebar.finder.is_busy()
    }

    /// What the window looks like as long as this is open.
    pub fn backdrop(&self) -> (Color, Theme) {
        backdrop(&self.config)
    }

    /// Goes by other settings from now on.
    pub fn adopt(&mut self, ui: &mut Ui, config: &Config) {
        if self.config != *config {
            self.config = config.clone();
            ui.s.animating = true;
        }
    }

    /// Keeps the place in the book for next time, and the marks.
    pub fn remember(&mut self) {
        self.saved.0 = self.place;
        let known = self.known.clone().unwrap_or(Reading { own: self.own, print: self.volume.print, ..Default::default() });
        if self.strokes.is_empty() && self.reading_on(known.clone()) == known {
            return;
        }
        let written = config::change_reading(self.own, self.volume.print, |latest| self.reading_on(latest.unwrap_or_default()));
        // Without records, or if somebody else holds them, there may be another chance.
        if let Some(reading) = written {
            self.marks = self.fleeting.on(reading.marks.iter().filter_map(|m| spot_in(&self.volume.book, *m)));
            self.strokes = Strokes::default();
            self.known = Some(reading);
        }
    }

    /// What is to be written down if this is there already.
    fn reading_on(&self, latest: Reading) -> Reading {
        let book = &self.volume.book;
        let latest = bring_up(latest, book);
        let marks = self.strokes.on(latest.marks.iter().filter_map(|m| spot_in(book, *m)));
        let marks = marks.into_iter().map(|m| (m.chapter, m.at)).collect();
        if !self.config.remember_page {
            return Reading { marks, ..latest };
        }
        // Whoever has finished a book begins at the front the next time.
        let place = if self.is_finished() { Spot::default() } else { self.place };
        let percent = config::percent_read(self.progress() * 100.0, latest.percent);
        Reading { place: (place.chapter, place.at), percent, marks, ..latest }
    }

    // ---- pages ----

    /// The pages of a chapter, if they fit into the window as it is now.
    fn pages(&self, chapter: usize) -> Option<&Arc<Vec<Page>>> {
        let finished = self.chapters.get(chapter)?.as_ref()?;
        (finished.form == self.plan.form).then_some(&finished.pages)
    }

    /// The pages that ought to be seen now. `None` until they are finished.
    fn sheet(&self) -> Option<Sheet> {
        let chapter = self.place.chapter as usize;
        let pages = self.pages(chapter).filter(|p| !p.is_empty())?.clone();
        let at = page_at(&pages, self.place.at);
        // Like in print, pages on the left always have the same half of the numbers. Pictures stand alone.
        let shown = if self.plan.pairs && self.volume.book.chapters[chapter].plate().is_none() {
            (at & !1)..((at & !1) + 2).min(pages.len())
        } else {
            at..at + 1
        };
        Some(Sheet { plan: self.plan, chapter, pages, shown })
    }

    /// There is nothing in this chapter, as far as anybody knows.
    fn is_blank(&self, chapter: usize) -> bool {
        self.volume.book.chapters[chapter].blocks.is_empty() || self.pages(chapter).is_some_and(|p| p.is_empty())
    }

    /// The closest chapter in one direction that has pages.
    fn chapter_after(&self, chapter: usize, forward: bool) -> Option<usize> {
        if forward {
            (chapter + 1..self.chapters.len()).find(|n| !self.is_blank(*n))
        } else {
            (0..chapter).rev().find(|n| !self.is_blank(*n))
        }
    }

    /// Goes to the beginning of a chapter or to its end.
    fn enter(&mut self, chapter: usize, from_end: bool) {
        let last = self.volume.book.chapters[chapter].length.saturating_sub(1);
        self.place = Spot { chapter: chapter as u32, at: if from_end { last } else { 0 } };
        self.from_end = from_end;
    }

    /// Lets the book be divided into pages that fit into the window, and takes those that are finished.
    fn arrange(&mut self, ui: &mut Ui, view: Rect) {
        let plan = Plan::new(view, &self.config, self.volume.book.fonts.needs_book_font, self.locale, ui.c.scale);
        let mut is_new = std::mem::replace(&mut self.plan, plan) != plan;
        let chapter = self.place.chapter as usize;
        let mut finished = Vec::new();
        if self.ordered != Some((plan.form, chapter)) {
            self.ordered = Some((plan.form, chapter));
            self.press.order(plan.form, chapter);
            if self.pages(chapter).is_none() {
                // Most chapters are done sooner than anyone could notice, and then nothing flickers.
                finished = self.press.wait(&plan.form, chapter, Duration::from_millis(40));
            }
        }
        finished.extend(self.press.poll());
        for new in finished {
            let old = &mut self.chapters[new.chapter];
            if old.as_ref().is_none_or(|old| old.number <= new.number) {
                *old = Some(new);
                is_new = true;
            }
        }
        if is_new {
            self.count();
        }
        if self.is_blank(chapter) {
            let next = self.chapter_after(chapter, !self.from_end).or_else(|| self.chapter_after(chapter, self.from_end));
            if let Some(next) = next {
                self.enter(next, next < chapter);
                ui.s.animating = true;
            }
        } else if self.from_end {
            if let Some(sheet) = self.sheet() {
                self.place = sheet.start();
                self.from_end = false;
            }
        }
    }

    fn count(&mut self) {
        let counts: Option<Vec<usize>> = (0..self.chapters.len()).map(|n| self.pages(n).map(|p| p.len())).collect();
        let mut all = 0;
        self.before = counts.map_or(Vec::new(), |counts| {
            let sums = counts.into_iter().map(|count| {
                all += count;
                all
            });
            std::iter::once(0).chain(sums).collect()
        });
    }

    /// The last page can be seen.
    fn is_finished(&self) -> bool {
        self.sheet().is_some_and(|s| s.shown.end == s.pages.len() && self.chapter_after(s.chapter, true).is_none())
    }

    /// How much of the book is behind us, from 0 to 1.
    fn progress(&self) -> f32 {
        if self.is_finished() { 1.0 } else { self.volume.book.fraction(self.place) }
    }

    /// On which page a place is, or how far into the book as long as nobody knows that.
    fn page_name(&self, spot: Spot) -> String {
        let chapter = spot.chapter as usize;
        match self.pages(chapter).filter(|_| !self.before.is_empty()) {
            Some(pages) => trf!("{}쪽", "Page {}", format_count((self.before[chapter] + page_at(pages, spot.at) + 1) as u64)),
            None => format!("{}%", (self.volume.book.fraction(spot) * 100.0).round()),
        }
    }

    /// "12–13 / 345"
    fn counter(&self) -> String {
        let number = |n: usize| format_count(n as u64);
        match (self.sheet(), self.before.last()) {
            (Some(sheet), Some(all)) => {
                let (first, last) = (self.before[sheet.chapter] + sheet.shown.start + 1, self.before[sheet.chapter] + sheet.shown.end);
                let shown = if last > first { format!("{}–{}", number(first), number(last)) } else { number(first) };
                format!("{shown} / {}", number(*all))
            }
            _ => format!("{}%", (self.progress() * 100.0).round()),
        }
    }

    // ---- getting around ----

    fn go(&mut self, ui: &mut Ui, to: Spot, forward: bool) {
        (self.place, self.from_end) = (to, false);
        self.moved(ui, forward);
    }

    fn moved(&mut self, ui: &mut Ui, forward: bool) {
        // Whoever still holds the button has begun to select something on other pages.
        (self.ending, self.note, self.chosen, self.grip) = (None, None, None, None);
        self.turned = Some(forward);
        self.changed_at = ui.s.time;
        ui.s.animating = true;
    }

    /// Goes to something that was chosen, and keeps a way back.
    fn jump(&mut self, ui: &mut Ui, to: Spot) {
        let is_here = self.sheet().is_some_and(|s| s.holds(to));
        // Whoever has only looked around since the last time wants to go back to where that began.
        if !is_here && self.back.is_none_or(|(_, turned)| turned > 0) {
            self.back = Some((self.place, 0));
        }
        self.go(ui, to, to > self.place);
    }

    /// Returns to the place before the last jump, if there was one.
    fn go_back(&mut self, ui: &mut Ui) -> bool {
        let Some((to, _)) = self.back.take() else { return false };
        self.go(ui, to, to > self.place);
        true
    }

    fn step(&mut self, ui: &mut Ui, forward: bool) {
        // As long as the pages are not there, nobody knows what comes next.
        let Some(sheet) = self.sheet() else { return };
        let beside = if self.plan.pairs { 2 } else { 1 };
        let next = if forward { Some(sheet.shown.end) } else { sheet.shown.start.checked_sub(beside) };
        if let Some(page) = next.and_then(|n| sheet.pages.get(n)) {
            self.place = Spot { at: page.at, ..self.place };
        } else if let Some(chapter) = self.chapter_after(sheet.chapter, forward) {
            self.enter(chapter, !forward);
        } else {
            return self.beyond(ui, forward);
        }
        self.sidebar.finder.current = None;
        self.back = self.back.map(|(spot, turned)| (spot, turned + 1)).filter(|(_, turned)| *turned < FORGOTTEN);
        self.moved(ui, forward);
    }

    fn can_step(&self, forward: bool) -> bool {
        let Some(sheet) = self.sheet() else { return true };
        let more = if forward { sheet.shown.end < sheet.pages.len() } else { sheet.shown.start > 0 };
        more || self.chapter_after(sheet.chapter, forward).is_some() || self.leads_on(forward)
    }

    /// To the beginning of the next chapter, or of this one, or of the one before.
    fn leap(&mut self, ui: &mut Ui, forward: bool) {
        let Some(sheet) = self.sheet() else { return };
        let book = &self.volume.book;
        let entries = book.contents.iter().map(|e| e.spot);
        let to = if forward {
            entries.filter(|spot| *spot > self.place && !sheet.holds(*spot)).min()
        } else {
            entries.filter(|spot| *spot < sheet.start()).max()
        };
        match to {
            Some(to) => {
                self.sidebar.finder.current = None;
                self.go(ui, to, forward);
            }
            None if book.contents.is_empty() => self.say(ui, tr("이 책에는 목차가 없습니다", "This book has no table of contents")),
            None => self.say(ui, if forward { tr("마지막 장입니다", "This is the last chapter") } else { tr("첫 장입니다", "This is the first chapter") }),
        }
    }

    fn leads_on(&self, forward: bool) -> bool {
        self.volumes.get(forward).is_some() && self.config.next_volume != NextVolume::Never
    }

    /// There are no more pages in this direction, but maybe another volume.
    fn beyond(&mut self, ui: &mut Ui, forward: bool) {
        ui.s.animating = true;
        let now = ui.s.time;
        if !self.leads_on(forward) {
            return self.say(ui, if forward { tr("마지막 쪽입니다", "This is the last page") } else { tr("첫 쪽입니다", "This is the first page") });
        }
        if self.config.next_volume == NextVolume::AtOnce && now - self.changed_at > PAUSE {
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
        self.leave = Some(Leave::Volume { path, forward });
        ui.s.animating = true;
    }

    /// Shows one of the places with the words that were looked for.
    fn visit(&mut self, ui: &mut Ui, hit: usize) {
        let finder = &mut self.sidebar.finder;
        let Some(spot) = finder.hits.get(hit).copied() else { return };
        finder.current = Some(hit);
        let text = format!("{} / {}", hit + 1, finder.hits.len());
        self.jump(ui, spot);
        self.say(ui, &text);
    }

    fn find_on(&mut self, ui: &mut Ui, forward: bool) {
        match self.sidebar.finder.step(self.place, forward) {
            Some(hit) => self.visit(ui, hit),
            None => self.sidebar.show(ui, Tab::Find),
        }
    }

    /// Marks the pages that can be seen, or takes their marks away. True if there is a mark now. With `is_secret`, that is
    /// never written down.
    fn mark(&mut self, is_secret: bool) -> Option<bool> {
        let sheet = self.sheet()?;
        let here: Vec<Spot> = self.marks.iter().copied().filter(|m| sheet.holds(*m)).collect();
        if here.is_empty() {
            self.stroke(sheet.start(), true, is_secret);
        }
        for spot in &here {
            self.stroke(*spot, false, is_secret);
        }
        Some(here.is_empty())
    }

    /// Makes a mark or takes it away.
    fn stroke(&mut self, spot: Spot, is_new: bool, is_secret: bool) {
        self.fleeting.forget(spot);
        let strokes = if is_secret { &mut self.fleeting } else { &mut self.strokes };
        if is_new {
            strokes.add(spot);
        } else {
            strokes.remove(spot);
        }
        self.marks = self.fleeting.on(self.strokes.on(std::mem::take(&mut self.marks)));
    }

    /// Another window may have changed this by now.
    fn is_secret(&self) -> bool {
        self.config.is_secret() || config::is_secret()
    }

    pub fn say(&mut self, ui: &mut Ui, text: &str) {
        self.toast.say(ui, text);
    }

    /// Changes something for this book and for all others.
    fn set(&mut self, ui: &mut Ui, change: impl Fn(&mut Config)) {
        change(&mut self.config);
        Config::update(&change);
        ui.s.animating = true;
    }

    fn resize(&mut self, ui: &mut Ui, by: i32) {
        let size = (self.config.book_size as i32 + by).clamp(12, 40) as u32;
        self.set_size(ui, size);
    }

    fn set_size(&mut self, ui: &mut Ui, size: u32) {
        if size != self.config.book_size {
            self.set(ui, |c| c.book_size = size);
        }
        self.say(ui, &trf!("글자 크기 {size}", "Text size {size}"));
    }

    fn toggle_fullscreen(&mut self, ui: &mut Ui) {
        ui.s.set_fullscreen = Some(!ui.s.fullscreen);
        // From now on it is what the user wants.
        self.came_full = false;
    }

    // ---- every frame ----

    /// `shown` is less than 1 while the book comes and goes. `below` says whether there is a listing to go back to.
    pub fn frame(&mut self, ui: &mut Ui, shown: f32, below: bool) -> Option<Leave> {
        let theme = std::mem::replace(&mut ui.t, self.backdrop().1);
        let (c, view) = (ui.c, ui.window());
        if shown < 1.0 {
            c.layer(view, 0.0, shown, || self.draw(ui, view, false, below));
        } else {
            self.draw(ui, view, true, below);
        }
        ui.t = theme;
        self.leave.take()
    }

    /// Something lies on the pages that comes first.
    fn is_covered(&self) -> bool {
        self.menu.is_some() || self.sidebar.open.is_some() || self.dressing || self.note.is_some()
    }

    fn draw(&mut self, ui: &mut Ui, view: Rect, is_there: bool, below: bool) {
        let now = ui.s.time;
        if self.opened_at.is_none() {
            (self.opened_at, self.changed_at) = (Some(now), now);
            self.watch.start(ui, self.controls_time());
            for motion in ["sidebar", "dressing"] {
                ui.reset_motion(id(motion));
            }
            if let Some(text) = self.greeting.take() {
                self.say(ui, &text);
            }
        }
        if let Some(found) = self.finding.as_ref().and_then(Task::poll) {
            self.finding = None;
            self.volumes = found.unwrap_or_default();
        }
        // Now and then, in case the computer is simply switched off.
        if self.place != self.saved.0 && now - self.saved.1 > 20.0 {
            self.saved.1 = now;
            self.remember();
        }
        self.printer.update(ui.c, ui.s.monitor);

        let blocked = ui.is_blocked();
        // Also while the contents lie open at the side.
        if is_there && self.menu.is_none() && chrome::wants_pin(ui) {
            self.command(ui, command::PIN);
        }
        ui.block(blocked || self.is_covered() || !is_there);
        self.arrange(ui, view);
        self.keys(ui);
        self.page(ui, view, is_there);
        // The buttons that have opened a card also close it.
        ui.block(blocked || self.menu.is_some() || self.note.is_some() || !is_there);
        self.chrome(ui, view, below);
        ui.block(blocked || !is_there);
        self.overlays(ui, view);
        ui.block(blocked);
    }

    /// Seconds that the tools stay after the mouse has come to rest.
    fn controls_time(&self) -> f64 {
        self.config.controls_time as f64 / 10.0
    }

    fn keys(&mut self, ui: &mut Ui) {
        if ui.is_blocked() {
            return;
        }
        let wheel = std::mem::take(&mut ui.s.input.wheel);
        // Touchpads send fractions of a notch.
        if self.wheel * wheel < 0.0 {
            self.wheel = 0.0;
        }
        self.wheel += wheel;
        while self.wheel.abs() >= 1.0 {
            let down = self.wheel > 0.0;
            self.wheel -= self.wheel.signum();
            if ui.s.input.ctrl {
                self.resize(ui, if down { -1 } else { 1 });
            } else {
                self.step(ui, down);
            }
        }

        if ui.key_with(VK_LEFT, false, true) && !self.go_back(ui) {
            self.leave = Some(Leave::Back);
        }
        if std::mem::take(&mut ui.s.input.back) && !self.go_back(ui) {
            self.step(ui, false);
        }
        if std::mem::take(&mut ui.s.input.forward) {
            self.step(ui, true);
        }
        let right = ui.key_with(VK_RIGHT, true, false);
        if right || ui.key_with(VK_LEFT, true, false) {
            self.leap(ui, right);
        }
        if ui.key_shift(VK_SPACE) || [VK_LEFT, VK_UP, VK_PRIOR, VK_BACK].iter().any(|k| ui.key(*k)) {
            self.step(ui, false);
        }
        if [VK_RIGHT, VK_DOWN, VK_NEXT, VK_SPACE].iter().any(|k| ui.key(*k)) {
            self.step(ui, true);
        }
        if ui.key(VK_HOME) {
            self.jump(ui, Spot::default());
        }
        if ui.key(VK_END) {
            self.jump(ui, self.volume.book.spot_at(1.0));
        }

        let mut pressed = |keys: &[VIRTUAL_KEY]| keys.iter().any(|k| ui.key(*k) || ui.key_with(*k, true, false));
        let (larger, smaller, usual) = (pressed(&[VK_ADD, VK_OEM_PLUS]), pressed(&[VK_SUBTRACT, VK_OEM_MINUS]), pressed(&[VK_0, VK_NUMPAD0]));
        if larger || smaller {
            self.resize(ui, if larger { 1 } else { -1 });
        } else if usual {
            self.set_size(ui, Config::default().book_size);
        }
        for (key, command) in [(VK_T, command::CONTENTS), (VK_B, command::MARK), (VK_H, command::NEAR), (VK_G, command::FILES)] {
            if ui.key_once(key) {
                self.command(ui, command);
            }
        }
        for (key, command) in [(VK_F, command::FIND), (VK_C, command::COPY)] {
            if ui.key_with(key, true, false) {
                self.command(ui, command);
            }
        }
        if ui.key_shift(VK_F3) {
            self.find_on(ui, false);
        } else if ui.key(VK_F3) {
            self.find_on(ui, true);
        }
        if ui.key_once(VK_F) || ui.key_once(VK_F11) || ui.key_once(VK_RETURN) {
            self.toggle_fullscreen(ui);
        }
        if ui.key_with(VK_W, true, false) {
            self.leave = Some(Leave::Window);
        }
        if ui.key_once(VK_ESCAPE) {
            if self.chosen.take().is_some() {
                ui.s.animating = true;
            } else if self.ending.take().is_some() || !self.sidebar.finder.hits.is_empty() {
                self.sidebar.finder.clear();
                ui.s.animating = true;
            } else if ui.s.fullscreen && !self.came_full {
                ui.s.set_fullscreen = Some(false);
            } else {
                self.leave = Some(Leave::Back);
            }
        }
        if std::mem::take(&mut ui.s.input.right) {
            let at = ui.s.input.mouse;
            self.open_menu(Rect::new(at.0, at.1, 0.0, 0.0), ui.s.topmost);
        }
        ui.s.input.text.clear();
    }

    // ---- the pages ----

    /// Draws the pages, and finds out what the mouse does to them.
    fn page(&mut self, ui: &mut Ui, view: Rect, is_there: bool) {
        let (c, t, now) = (ui.c, ui.t, ui.s.time);
        let ready = self.sheet();
        // While the window gets another size, the old pages are better than nothing.
        let Some(sheet) = ready.clone().or_else(|| self.shown.clone()) else {
            c.fill(view, 0.0, t.base);
            if self.is_blank(self.place.chapter as usize) {
                c.text(view, tr("보여 줄 수 있는 내용이 없습니다", "There is nothing to show"), BODY, Align::Center, t.dim);
            } else if now - self.changed_at > 0.3 {
                ui.spinner((view.cx(), view.cy()), 15.0);
            } else {
                ui.wake_in(0.1);
            }
            return;
        };
        if self.shown.as_ref().is_none_or(|old| !old.is_same(&sheet)) {
            let before = self.shown.replace(sheet.clone());
            // Whoever leafs through a book wants to see pages and not paper.
            let calm = now - self.shown_since > 0.26 * self.config.flip_time() && !ui.s.resized;
            self.shown_since = now;
            self.flip = match (before.filter(|b| b.plan == sheet.plan), self.turned) {
                (Some(before), Some(forward)) if self.config.flip && ui.style.page_turns && calm && is_there => self.turn_over(c, &t, view, [&before, &sheet], forward, now),
                _ => None,
            };
        }
        if ready.is_some() {
            self.turned = None;
        }
        if self.flip.as_ref().is_some_and(|f| f.is_over(now)) || ui.s.resized {
            self.flip = None;
        }
        if let Some(flip) = &self.flip {
            c.fill(view, 0.0, t.base);
            flip.draw(c, view, now);
            ui.s.animating = true;
        } else {
            self.draw_sheet(c, &t, view, &sheet);
        }
        self.want(&sheet);
        self.mouse(ui, view, &sheet);
    }

    fn turn_over(&mut self, c: &Canvas, t: &Theme, view: Rect, sheets: [&Sheet; 2], forward: bool, now: f64) -> Option<Flip> {
        let rect = c.snapped(view);
        let spine = self.plan.pairs.then(|| c.snap(view.cx()));
        let [old, new] = sheets.map(|sheet| {
            let image = c.record(rect, || self.draw_sheet(c, t, view, sheet));
            image.map(|image| Scene { image, rect, spine })
        });
        let motion = (now, flip::SECONDS * self.config.flip_time());
        Flip::new(c, &old?, &new?, forward, false, motion)?.on_paper(c, t.base)
    }

    /// Letters that do not have the color of the paper behind them.
    fn lit(&self, t: &Theme, chapter: usize) -> Vec<Lit> {
        let finder = &self.sidebar.finder;
        let is_here = |spot: &Spot| spot.chapter as usize == chapter;
        let first = finder.hits.partition_point(|h| (h.chapter as usize) < chapter);
        let yellow = Color::hex(0xFFC83D);
        let hits = finder.hits.iter().enumerate().skip(first).take_while(|(_, h)| is_here(h)).map(|(number, hit)| {
            let deep = match (finder.current == Some(number), t.dark) {
                (true, false) => 0.85,
                (true, true) => 0.5,
                (false, false) => 0.36,
                (false, true) => 0.2,
            };
            Lit { from: hit.at, to: hit.at + finder.length, color: yellow.alpha(deep) }
        });
        let chosen = self.chosen.iter().filter(|(own, ..)| *own == chapter);
        let chosen = chosen.map(|(_, a, b)| Lit { from: *a.min(b), to: *a.max(b), color: t.accent.fade(0.28) });
        hits.chain(chosen).collect()
    }

    /// Draws the paper with everything on it.
    fn draw_sheet(&mut self, c: &Canvas, t: &Theme, view: Rect, sheet: &Sheet) {
        c.fill(view, 0.0, t.base);
        let (chapter, form) = (sheet.chapter, &sheet.plan.form);
        if let Some(file) = self.volume.book.chapters[chapter].plate().map(|p| p.file) {
            // It may reach into the margins, because there is nothing to read in them.
            let area = view.inset_xy(28.0, 50.0);
            self.printer.plate(c, t, &sheet.pages[0], file, area);
        } else {
            let lit = self.lit(t, chapter);
            for (_, page, corner) in sheet.leaves() {
                self.printer.draw(c, t, form, chapter, page, corner, &lit);
            }
            if sheet.plan.pairs {
                self.draw_spine(c, t, view);
            }
            if self.config.book_notes {
                self.draw_margins(c, t, view, sheet);
            }
        }
        let is_plate = self.volume.book.chapters[chapter].plate().is_some();
        for (number, _, corner) in sheet.leaves() {
            if self.marks.iter().any(|m| m.chapter as usize == chapter && page_at(&sheet.pages, m.at) == number) {
                let right = if is_plate { view.right() - 48.0 } else { corner.0 + form.width };
                let (x, y) = (c.snap(right - 16.0), view.y);
                let ribbon = gfx::shape(|pen| pen.lines(&[(x, y), (x + 16.0, y), (x + 16.0, y + 44.0), (x + 8.0, y + 36.0), (x, y + 44.0)], true));
                c.shape(&ribbon, t.accent.fade(0.9));
            }
        }
    }

    /// Paper is not flat where it is bound.
    fn draw_spine(&self, c: &Canvas, t: &Theme, view: Rect) {
        if !self.config.flip {
            return;
        }
        let (x, reach) = (c.snap(view.cx()), 34.0);
        let deep = if t.dark { 0.3 } else { 0.075 };
        for side in [-1.0, 1.0] {
            let area = Rect::new(if side < 0.0 { x - reach } else { x }, view.y, reach, view.h);
            let stops = [(0.0, deep), (0.35, deep * 0.4), (1.0, 0.0)].map(|(at, a)| (at, Color::BLACK.alpha(a)));
            c.gradient(area, 0.0, (x, 0.0), (x + reach * side, 0.0), &stops);
        }
    }

    /// The names of the book and of the chapter above the text, and the numbers of the pages below it.
    fn draw_margins(&self, c: &Canvas, t: &Theme, view: Rect, sheet: &Sheet) {
        let book = &self.volume.book;
        let (above, below) = self.margins;
        let (form, chapter) = (&sheet.plan.form, sheet.chapter);
        let bottom = sheet.plan.top + form.height;
        for (side, (number, page, (x, top))) in sheet.leaves().enumerate() {
            let line = |y: f32| Rect::new(x, y - 10.0, form.width, 20.0);
            let entry = book.entry_at(Spot { chapter: chapter as u32, at: page.at }).map(|at| book.contents[at].title.as_str());
            let title = if sheet.plan.pairs && side == 0 && !book.title.is_empty() { Some(book.title.as_str()) } else { entry };
            // Where a chapter begins, its name is there already.
            if let Some(title) = title.filter(|_| number > 0) {
                c.text(line(top - 27.0), title, SMALL, Align::Center, t.faint.fade(above));
            }
            if let Some(before) = self.before.get(chapter) {
                let number = format_count((before + number + 1) as u64);
                c.text(line((bottom + view.bottom()) / 2.0 + 2.0), &number, SMALL.tabular(), Align::Center, t.faint.fade(below));
            }
        }
    }

    /// Has the pictures on the pages around ready.
    fn want(&self, sheet: &Sheet) {
        let (own, pages) = (sheet.chapter, &sheet.pages);
        let around = |forward: bool| self.chapter_after(own, forward).and_then(|n| Some((n, self.pages(n)?)));
        let (next, last) = (around(true), around(false));
        let here = sheet.shown.start..(sheet.shown.end + 2).min(pages.len());
        let earlier = sheet.shown.start.saturating_sub(2)..sheet.shown.start;
        let next = next.iter().flat_map(|(n, pages)| pages.iter().take(2).map(|p| (*n, p)));
        let last = last.iter().flat_map(|(n, pages)| pages.iter().rev().take(2).map(|p| (*n, p)));
        let pages = here.map(|n| (own, &pages[n])).chain(next).chain(earlier.map(|n| (own, &pages[n]))).chain(last);
        self.printer.want(sheet.plan.form.manner.em, pages);
    }

    // ---- the mouse on the pages ----

    /// Clicks turn pages and follow links, and dragging selects letters.
    fn mouse(&mut self, ui: &mut Ui, view: Rect, sheet: &Sheet) {
        let touch = ui.touch(id("page"), below_title(view));
        let (c, mouse) = (ui.c, ui.s.input.mouse);
        let found = if touch.hovered && self.flip.is_none() { self.letter_at(sheet, mouse) } else { None };
        let link = found.and_then(|(at, run)| Some((at, run?, run?.look.link?)));
        let link = link.and_then(|(at, run, number)| Some((at, run, self.volume.book.chapters[sheet.chapter].links.get(number as usize)?.clone()?)));
        if let Some((at, _, link)) = &link {
            ui.s.cursor = Cursor::Hand;
            // It is good to know where such a link leads before anything is opened.
            let address = if let Link::Outside(address) = link { shorten(address, 90) } else { String::new() };
            ui.tip(id(("link", sheet.chapter, at)), Rect::new(mouse.0, mouse.1 - 12.0, 1.0, 26.0), true, &address);
        }
        if touch.pressed {
            self.pressed_at = mouse;
            self.had_chosen = self.chosen.take().is_some();
            let is_on_text = |(_, _, (x, y)): (usize, &Page, (f32, f32))| Rect::new(x, y, sheet.plan.form.width, sheet.plan.form.height).contains(mouse);
            self.grip = if sheet.leaves().any(is_on_text) { self.gap_at(sheet, mouse) } else { None };
        }
        let is_dragged = (mouse.0 - self.pressed_at.0).abs().max((mouse.1 - self.pressed_at.1).abs()) >= 6.0;
        if touch.held && (is_dragged || self.chosen.is_some()) {
            if let (Some(from), Some(to)) = (self.grip, self.gap_at(sheet, mouse)) {
                self.chosen = (from != to).then_some((sheet.chapter, from, to));
                ui.s.cursor = Cursor::Text;
                ui.s.animating = true;
            }
        }
        if touch.clicked && !is_dragged && self.chosen.is_none() && !std::mem::take(&mut self.had_chosen) {
            match link {
                Some((at, run, link)) => self.follow(ui, sheet, at, run, link),
                None => self.step(ui, mouse.0 >= view.cx()),
            }
        }
        if touch.hovered && !touch.held && self.chosen.is_none() && self.config.book_controls != Controls::Near {
            self.side_hint(ui, c, view, sheet);
        }
    }

    /// An arrow in the margin shows that a click turns the page.
    fn side_hint(&self, ui: &mut Ui, c: &Canvas, view: Rect, sheet: &Sheet) {
        let mouse = ui.s.input.mouse.0;
        let right = mouse >= view.cx();
        let plan = &sheet.plan;
        let edge = if right { plan.left[plan.pairs as usize] + plan.form.width } else { plan.left[0] };
        let (is_outside, margin) = if right { (mouse > edge, view.right() - edge) } else { (mouse < edge, edge - view.x) };
        if is_outside && self.can_step(right) {
            ui.s.cursor = Cursor::Hand;
            let middle = margin.min(96.0) / 2.0;
            let x = if right { view.right() - middle } else { view.x + middle };
            let glyph = if right { icon::CHEVRON } else { icon::CHEVRON_LEFT };
            c.icon(Rect::new(x - 12.0, view.cy() - 12.0, 24.0, 24.0), glyph, 16.0, ui.t.faint);
        }
    }

    fn letter_at(&mut self, sheet: &Sheet, point: (f32, f32)) -> Option<(u32, Option<Run>)> {
        if self.volume.book.chapters[sheet.chapter].plate().is_some() {
            return None;
        }
        let mut leaves = sheet.leaves();
        leaves.find_map(|(_, page, corner)| self.printer.letter_at(sheet.chapter, page, corner, point))
    }

    /// The gap between two letters that is closest to a point, on the page that is closest to it.
    fn gap_at(&mut self, sheet: &Sheet, point: (f32, f32)) -> Option<u32> {
        let away = |x: f32| (x - point.0).max(point.0 - x - sheet.plan.form.width).max(0.0);
        let (_, page, corner) = sheet.leaves().min_by(|a, b| away(a.2 .0).total_cmp(&away(b.2 .0)))?;
        self.printer.gap_at(sheet.chapter, page, corner, point)
    }

    fn follow(&mut self, ui: &mut Ui, sheet: &Sheet, at: u32, run: Run, link: Link) {
        let spot = match link {
            Link::Inside(spot) => spot,
            Link::Outside(address) => return ui.later(move |_| shell::open_address(&address)),
        };
        let here = Spot { chapter: sheet.chapter as u32, at };
        // From a note back to its number is a way like any other.
        let note = Some(spot).filter(|spot| *spot > here && self.is_number(sheet.chapter, at, run)).and_then(|spot| self.note_at(spot));
        match note {
            Some(text) => {
                let mouse = ui.s.input.mouse;
                let line = sheet.plan.form.manner.line(1.0);
                self.note = Some(Note { spot, text, from: Rect::new(mouse.0, mouse.1 - line / 2.0, 1.0, line) });
                ui.reset_motion(id("note"));
                ui.s.animating = true;
            }
            None => self.jump(ui, spot),
        }
    }

    /// Whether a link is the number of a note: raised, or something like "[12]" and "*".
    fn is_number(&self, chapter: usize, at: u32, run: Run) -> bool {
        if run.look.raised > 0 {
            return true;
        }
        let chapter = &self.volume.book.chapters[chapter];
        let texts = chapter.blocks[chapter.block_at(at)].texts().take_while(|(start, _)| *start <= at).last();
        let letters = texts.map(|(_, text)| String::from_utf16_lossy(&text.letters[run.from as usize..run.to as usize])).unwrap_or_default();
        let letters = letters.trim();
        !letters.is_empty() && letters.chars().count() <= 5 && letters.chars().all(|c| c.is_numeric() || "[](){}*†‡※주".contains(c))
    }

    /// The text of a note: the paragraph that the link leads to.
    fn note_at(&self, spot: Spot) -> Option<Text> {
        const LONGEST: usize = 1500;
        let chapter = self.volume.book.chapters.get(spot.chapter as usize)?;
        let mut texts = chapter.blocks[chapter.block_at(spot.at)..].iter().flat_map(|b| b.texts()).filter(|(_, text)| !text.letters.is_empty());
        let (start, first) = texts.next()?;
        // Several notes may stand in one paragraph, each on lines of its own.
        let from = (spot.at.saturating_sub(start) as usize).min(first.letters.len());
        let line = first.letters[from..].iter().position(|unit| *unit == b'\n' as u16).filter(|_| from > 0);
        let to = line.map_or(first.letters.len(), |length| from + length);
        let mut text = first.part(from, to);
        if text.letters.len() < 8 {
            // Only the number, and the note comes below it.
            text = texts.next().map_or(text, |(_, next)| next.clone());
        }
        if text.letters.len() > LONGEST {
            // Letters that need two units must stay in one piece.
            text = text.part(0, LONGEST - (text.letters[LONGEST - 1] & 0xFC00 == 0xD800) as usize);
        }
        Some(Text { size: 1.0, indent: 0.0, align: styles::Align::Normal, marker: String::new(), ..text })
    }

    fn copy(&mut self, ui: &mut Ui) {
        let Some((chapter, a, b)) = self.chosen else {
            return self.say(ui, tr("복사할 글을 마우스로 끌어 고르세요", "Drag the mouse over the text you want to copy"));
        };
        let text = text_between(&self.volume.book.chapters[chapter], a.min(b), a.max(b));
        set_clipboard(&text.encode_utf16().collect::<Vec<_>>());
        self.say(ui, tr("복사했습니다", "Copied"));
    }

    // ---- commands ----

    fn open_menu(&mut self, anchor: Rect, is_pinned: bool) {
        let is_marked = self.sheet().is_some_and(|s| self.marks.iter().any(|m| s.holds(*m)));
        let mut items = Vec::new();
        if self.chosen.is_some() {
            items.push(MenuItem::new(command::COPY, Some(icon::COPY), tr("복사", "Copy")).hint("Ctrl+C"));
            items.push(MenuItem::separator());
        }
        items.push(MenuItem::new(command::MARK, Some(icon::MARK), if is_marked { tr("책갈피 떼기", "Remove bookmark") } else { tr("책갈피 달기", "Add bookmark") }).hint("B"));
        items.push(MenuItem::new(command::CONTENTS, Some(icon::LIST), tr("목차", "Contents")).hint("T"));
        items.push(MenuItem::new(command::FIND, Some(icon::SEARCH), tr("책에서 찾기", "Find in book")).hint("Ctrl+F"));
        let volumes = [(true, command::NEXT_VOLUME, tr("다음", "Next")), (false, command::LAST_VOLUME, tr("이전", "Previous"))];
        let volumes = volumes.iter().filter_map(|(forward, command, label)| {
            let title = shorten(&title_of(self.volumes.get(*forward)?, true), 26);
            Some(MenuItem::new(*command, Some(icon::BOOK), format!("{label}: {title}")))
        });
        let volumes: Vec<_> = volumes.collect();
        if !volumes.is_empty() {
            items.push(MenuItem::separator());
            items.extend(volumes);
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new(command::FLIP, None, tr("책장 넘기는 효과", "Page-turning effect")).checked(self.config.flip));
        items.push(MenuItem::new(command::NEAR, None, tr("가까이 가면 도구 보이기", "Show tools near the edges")).hint("H").checked(self.config.book_controls == Controls::Near));
        items.push(chrome::pin_entry(command::PIN, is_pinned));
        items.push(MenuItem::separator());
        if !self.volume.is_inside() {
            items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER_OPEN), tr("파일 위치 열기", "Show file in Explorer")));
        }
        let (glyph, label) = self.elsewhere();
        items.push(MenuItem::new(command::FILES, Some(glyph), label).hint("G"));
        items.push(MenuItem::new(command::SETTINGS, Some(icon::SETTINGS), tr("설정…", "Settings…")));
        self.menu = Some(Menu::below(anchor, items));
    }

    /// What there is besides the text itself: the files of a book, or what a text lies next to.
    fn elsewhere(&self) -> (char, &'static str) {
        match (self.volume.is_text(), self.volume.is_inside()) {
            (false, _) => (icon::ZIP, tr("책 속 파일 보기", "Show files in the book")),
            (true, false) => (icon::FOLDER, tr("폴더에서 보기", "Show in folder")),
            (true, true) => (icon::ZIP, tr("압축파일에서 보기", "Show in archive")),
        }
    }

    /// The file on the disk, if it is there on its own and not only for the moment.
    pub fn paper(&self) -> Option<&Path> {
        (self.volume.is_text() && !self.volume.is_inside()).then_some(&self.path)
    }

    fn command(&mut self, ui: &mut Ui, command: u32) {
        match command {
            command::MARK => {
                let is_secret = self.is_secret();
                if let Some(is_marked) = self.mark(is_secret) {
                    self.remember();
                    let text = match (is_marked, is_secret) {
                        (true, false) => tr("책갈피를 달았습니다", "Bookmark added"),
                        (true, true) => tr("책갈피를 달았습니다 · 기록을 남기지 않아서 책을 닫으면 사라집니다", "Bookmark added · it is lost when the book is closed, because no history is kept"),
                        (false, _) => tr("책갈피를 뗐습니다", "Bookmark removed"),
                    };
                    self.say(ui, text);
                }
            }
            command::COPY => self.copy(ui),
            command::CONTENTS => self.sidebar.toggle(ui, Tab::Contents),
            command::FIND => self.sidebar.show(ui, Tab::Find),
            command::FLIP => {
                let flip = !self.config.flip;
                self.set(ui, |c| c.flip = flip);
            }
            command::NEAR => {
                let before = self.config.book_controls;
                let next = near_or_not(before, &mut self.not_near);
                self.set(ui, |c| c.book_controls = next);
                // Whoever chooses this wants to see how they go away.
                self.watch.rest(ui);
                self.say(ui, chrome::explain(next));
            }
            command::REVEAL => shell::show_in_explorer(&self.path),
            command::FILES => self.leave = Some(Leave::Overview),
            command::SETTINGS => self.leave = Some(Leave::Settings),
            command::PIN => {
                let text = chrome::toggle_pin(ui);
                self.say(ui, text);
            }
            command::NEXT_VOLUME | command::LAST_VOLUME => self.open_volume(ui, command == command::NEXT_VOLUME),
            _ => {}
        }
        ui.s.animating = true;
    }

    // ---- on top of everything ----

    fn overlays(&mut self, ui: &mut Ui, view: Rect) {
        self.draw_ending(ui, view);
        self.draw_note(ui, view);
        if self.sidebar.open.is_some() && ui.key_with(VK_F, true, false) {
            self.sidebar.show(ui, Tab::Find);
        }
        if self.sidebar.open == Some(Tab::Find) && !self.sidebar.finder.hits.is_empty() {
            let back = ui.key_shift(VK_F3);
            if back || ui.key(VK_F3) {
                self.sidebar.close(ui);
                self.find_on(ui, !back);
            }
        }
        self.draw_sidebar(ui, view);
        self.dress(ui, view);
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
        self.toast.frame(ui, chrome::ON_LETTERS);
    }

    fn draw_ending(&mut self, ui: &mut Ui, view: Rect) {
        let Some(ending) = &self.ending else { return };
        let forward = ending.forward;
        let Some(title) = self.volumes.get(forward).map(|p| title_of(p, true)) else {
            self.ending = None;
            return;
        };
        let (label, detail) = if forward {
            (tr("이어 보기", "Continue"), tr("여기까지입니다. 한 번 더 넘기면 다음 권을 엽니다", "This is the end. Turn once more for the next volume"))
        } else {
            (tr("앞 권 보기", "Previous volume"), tr("첫 쪽입니다. 한 번 더 넘기면 앞 권을 엽니다", "This is the first page. Turn back once more for the previous volume"))
        };
        let offer = Offer { glyph: icon::BOOK, label, title: &title, detail };
        match self.ending.as_mut().and_then(|e| e.frame(ui, view.bottom() - FOOT, chrome::ON_LETTERS, &offer)) {
            Some(true) => self.open_volume(ui, forward),
            Some(false) => self.ending = None,
            None => {}
        }
    }

    fn draw_sidebar(&mut self, ui: &mut Ui, view: Rect) {
        let area = Rect::new(12.0, HEAD + 6.0, 348.0_f32.min(view.w - 24.0), (view.h - HEAD - 6.0 - 78.0).max(120.0));
        let mut sidebar = std::mem::replace(&mut self.sidebar, Sidebar::new());
        let page = |spot: Spot| self.page_name(spot);
        let about = sidebar::About { book: &self.volume.book, marks: &self.marks, here: self.place, page: &page };
        let choice = sidebar.frame(ui, area, self.bar, &about, self.waker);
        self.sidebar = sidebar;
        match choice {
            None => {}
            Some(Choice::Place(spot)) => {
                self.sidebar.close(ui);
                self.jump(ui, spot);
            }
            Some(Choice::Hit(hit)) => {
                self.sidebar.close(ui);
                self.visit(ui, hit);
            }
            Some(Choice::Forget(spot)) => {
                self.stroke(spot, false, self.is_secret());
                self.remember();
                ui.s.animating = true;
            }
        }
    }

    /// A note, right where its number is.
    fn draw_note(&mut self, ui: &mut Ui, view: Rect) {
        let Some(note) = &self.note else { return };
        let (c, t, spot) = (ui.c, ui.t, note.spot);
        let usual = self.plan.form.manner;
        let manner = Manner { em: (usual.em * 0.9).round().max(13.0), justified: false, ..usual };
        let width = 440.0_f32.min(view.w - 40.0);
        let setting = Setting::new(&note.text, width - 40.0, &manner, &self.volume.book.fonts, None);
        let Ok(setting) = setting else { return self.note = None };
        let most = ((view.h * 0.5 - 60.0) / setting.line).max(2.0) as usize;
        let count = setting.lines().len();
        let height = count.min(most) as f32 * setting.line;
        let x = (note.from.cx() - width / 2.0).clamp(20.0, (view.right() - width - 20.0).max(20.0));
        let below = note.from.bottom() + 8.0;
        let card = Rect::new(x, below, width, height + 60.0);
        let card = if card.bottom() < view.bottom() - 12.0 { card } else { Rect { y: (note.from.y - 8.0 - card.h).max(12.0), ..card } };
        let card = c.snapped(card);
        ui.touch(id("note-card"), card);
        let shown = ui.glide_from(id("note"), 0.0, 1.0, 0.13);
        ui.style.shadow(c, card.moved(0.0, 5.0), ui.style.panel, 18.0, if t.dark { 0.5 } else { 0.22 } * shown);
        let mut goes = false;
        c.layer(card.inset(-1.0), 0.0, shown, || {
            c.fill(card, ui.style.panel, t.popup);
            c.border(card, ui.style.panel, t.popup_line, ui.style.edge(c));
            let text = Rect::new(card.x + 20.0, card.y + 16.0, width - 40.0, height);
            c.clip(text.inset_xy(-8.0, 0.0), || setting.draw(c, (text.x, text.y), t.text));
            setting.draw_above(c, (text.x, text.y), t.text, 0..most as u32);
            let label = if count > most { tr("나머지는 주석이 있는 쪽에서 보기", "See the rest on the page of the note") } else { tr("주석이 있는 쪽으로 가기", "Go to the page of the note") };
            goes = ui.link("note-place", text.x, text.bottom() + 8.0, 24.0, label, SMALL);
        });
        let is_elsewhere = (ui.s.input.pressed || ui.s.input.right) && !card.contains(ui.s.input.mouse);
        if goes {
            self.jump(ui, spot);
        } else if !ui.is_blocked() && (is_elsewhere || ui.s.input.wheel != 0.0 || !ui.s.input.keys.is_empty()) {
            self.note = None;
            ui.s.input.keys.clear();
            ui.s.animating = true;
        }
    }

    /// A card with everything that has to do with how pages look. Whatever is changed can be seen at once.
    fn dress(&mut self, ui: &mut Ui, view: Rect) {
        const ROW: f32 = 44.0;
        let shown = ui.glide_from(id("dressing"), 0.0, self.dressing as u8 as f32, 0.16);
        if !self.dressing && shown < 0.01 {
            return;
        }
        let (c, t) = (ui.c, ui.t);
        let (width, height) = (356.0_f32.min(view.w - 24.0), 7.0 * ROW + 20.0);
        let x = (self.bar.right() - width).clamp(12.0, (view.right() - width - 12.0).max(12.0));
        let card = Rect::new(x, (view.bottom() - 76.0 - height).max(8.0) + 10.0 * (1.0 - shown), width, height);
        let card = c.snapped(card);
        let blocked = ui.is_blocked();
        ui.block(blocked || !self.dressing);
        ui.touch(id("dressing-card"), card);
        ui.style.shadow(c, card.moved(0.0, 5.0), ui.style.dialog, 20.0, if t.dark { 0.5 } else { 0.2 } * shown);
        let mut new = self.config.clone();
        c.layer(card.inset(-1.0), 0.0, shown, || {
            c.fill(card, ui.style.dialog, t.popup);
            c.border(card, ui.style.dialog, t.popup_line, ui.style.edge(c));
            let mut rows = card.inset_xy(18.0, 10.0);
            let mut next = |label: &str| {
                let mut row = rows.cut_top(ROW, 0.0);
                c.text(row.cut_left(78.0, 0.0), label, BODY, Align::Left, t.dim);
                row.center(row.w, 34.0)
            };
            choose(ui, "book-font", next(tr("글꼴", "Font")), &typeset::choices(), &mut new.book_font);
            let size = new.book_size.to_string();
            new.book_size = stepper(ui, "book-size", next(tr("글자 크기", "Text size")), &size, new.book_size, 1, (12, 40));
            let spacing = format!("{}%", new.book_spacing);
            new.book_spacing = stepper(ui, "book-spacing", next(tr("줄 간격", "Spacing")), &spacing, new.book_spacing, 10, (120, 240));
            choose(ui, "book-margin", next(tr("여백", "Margins")), &[(tr("좁게", "Narrow"), Amount::Small), (tr("보통", "Normal"), Amount::Usual), (tr("넓게", "Wide"), Amount::Large)], &mut new.book_margin);
            let papers = [(tr("알아서", "Auto"), Paper::Auto), (tr("흰색", "White"), Paper::White), (tr("미색", "Cream"), Paper::Cream), (tr("검정", "Black"), Paper::Dark)];
            choose(ui, "paper", next(tr("종이", "Paper")), &papers, &mut new.paper);
            choose(ui, "book-pages", next(tr("쪽", "Pages")), &[(tr("알아서", "Auto"), BookPages::Auto), (tr("한 쪽", "One"), BookPages::One), (tr("두 쪽", "Two"), BookPages::Two)], &mut new.book_pages);
            choose(ui, "justify", next(tr("오른쪽 끝", "Right edge")), &[(tr("가지런히", "Justified"), true), (tr("그대로", "Ragged"), false)], &mut new.justify);
        });
        if new != self.config {
            self.set(ui, |c| {
                (c.book_font, c.book_size, c.book_spacing, c.book_margin) = (new.book_font, new.book_size, new.book_spacing, new.book_margin);
                (c.paper, c.book_pages, c.justify) = (new.paper, new.book_pages, new.justify);
            });
        }
        let mouse = ui.s.input.mouse;
        let is_elsewhere = ui.s.input.pressed && !card.contains(mouse) && !self.bar.contains(mouse);
        if !ui.is_blocked() && (is_elsewhere || ui.key_once(VK_ESCAPE)) {
            self.dressing = false;
            ui.s.animating = true;
        }
        ui.block(blocked);
    }

    // ---- tools ----

    /// Everything that goes away when nobody needs it.
    fn chrome(&mut self, ui: &mut Ui, view: Rect, below: bool) {
        let shown = self.watch.follow(ui, self.config.book_controls, self.controls_time(), FOOT, self.is_covered());
        let out = self.watch.out;
        self.margins = (1.0 - shown.head, 1.0 - shown.foot);
        // Neither of them is clickable while it fades out.
        let blocked = ui.is_blocked();
        if shown.head >= 0.01 {
            ui.block(blocked || !out.head);
            self.head(ui, view, shown.head, below);
        }
        if shown.foot >= 0.01 {
            ui.block(blocked || !out.foot);
            self.lower_controls(ui, view, shown.foot);
        }
        ui.block(blocked);
        self.way_back(ui, view, shown.foot);
    }

    /// The way back, the name of the book and the buttons of the window.
    fn head(&mut self, ui: &mut Ui, view: Rect, shown: f32, below: bool) {
        let (c, t) = (ui.c, ui.t);
        ui.drag_area(Rect { h: HEAD, ..view });
        c.layer(Rect { h: HEAD, ..view }, 0.0, shown, || {
            // Exactly where the listing has its arrow.
            let back = Rect::new(10.0, 6.0, 34.0, 34.0);
            ui.no_drag(back);
            let (glyph, tip) = if below { (icon::BACK, tr("목록으로 (Esc)", "Back to list (Esc)").to_string()) } else { (self.elsewhere().0, format!("{} (G)", self.elsewhere().1)) };
            if ui.icon_button("leave", back, glyph, &tip, true) {
                self.leave = Some(if below { Leave::Back } else { Leave::Overview });
            }
            let taken = if ui.s.fullscreen {
                let exit = Rect::new(view.right() - 92.0, 0.0, 46.0, HEAD);
                let tip = if self.came_full { tr("전체 화면 끝내기 (F)", "Exit full screen (F)") } else { tr("전체 화면 끝내기 (Esc)", "Exit full screen (Esc)") };
                if ui.icon_button("exit-fullscreen", exit, icon::TO_WINDOW, tip, true) {
                    self.toggle_fullscreen(ui);
                }
                ui.no_drag(exit);
                ui.caption_buttons(HEAD, false, false) + 46.0
            } else {
                ui.caption_buttons(HEAD, true, true)
            };
            let (is_pressed, taken) = chrome::pin_button(ui, taken, "Ctrl+T");
            if is_pressed {
                self.command(ui, command::PIN);
            }
            let book = &self.volume.book;
            let title = self.title();
            let room = view.w - taken - 72.0;
            let width = c.text(Rect::new(54.0, 0.0, room, HEAD), &title, STRONG, Align::Left, t.text);
            c.text(Rect::new(66.0 + width, 0.0, room - width - 12.0, HEAD), &book.author, SMALL, Align::Left, t.dim);
        });
    }

    /// What the book calls itself, or else its file.
    pub fn title(&self) -> String {
        let title = self.volume.book.title.trim();
        if title.is_empty() { title_of(&self.path, true) } else { title.to_string() }
    }

    fn lower_controls(&mut self, ui: &mut Ui, view: Rect, shown: f32) {
        let area = Rect::new(view.x, view.bottom() - FOOT, view.w, FOOT).moved(0.0, (1.0 - shown) * 18.0);
        ui.c.layer(Rect { y: area.y - 20.0, h: area.h + 40.0, ..area }, 0.0, shown, || {
            let mut rows = area;
            rows.cut_bottom(22.0, 0.0);
            self.tools(ui, rows.cut_bottom(44.0, 0.0));
            self.seek_bar(ui, Rect::new(area.x + 12.0, area.bottom() - 17.0, area.w - 24.0, 14.0));
        });
    }

    fn tools(&mut self, ui: &mut Ui, area: Rect) {
        const S: f32 = 36.0;
        const GAP: f32 = 13.0;
        let (c, t) = (ui.c, ui.t);
        let position = self.counter();
        // As wide as it will ever be, or the arrows would move while someone clicks on them.
        let widest = match self.before.last().map(|all| format_count(*all as u64)) {
            Some(all) if self.plan.pairs => format!("{all}–{all} / {all}"),
            Some(all) => format!("{all} / {all}"),
            None => String::new(),
        };
        let counter = c.text_width(&widest, SMALL_STRONG.tabular()).max(44.0) + 16.0;
        let bar = area.center(8.0 + S * 10.0 + counter + GAP * 3.0, area.h);
        self.bar = bar;
        chrome::tool_card(ui, bar);
        let mut row = bar.inset(4.0);
        if ui.icon_button("previous", row.cut_left(S, 0.0), icon::CHEVRON_LEFT, tr("이전 (←)", "Previous (←)"), self.can_step(false)) {
            self.step(ui, false);
        }
        c.text(row.cut_left(counter, 0.0), &position, SMALL_STRONG.tabular(), Align::Center, t.text);
        if ui.icon_button("next", row.cut_left(S, 0.0), icon::CHEVRON, tr("다음 (→)", "Next (→)"), self.can_step(true)) {
            self.step(ui, true);
        }
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        let open = self.sidebar.open;
        if ui.toggle_button("contents", row.cut_left(S, 0.0), icon::LIST, tr("목차 (T)", "Contents (T)"), true, open == Some(Tab::Contents)) {
            self.open_card(ui, Tab::Contents);
        }
        if ui.toggle_button("find", row.cut_left(S, 0.0), icon::SEARCH, tr("책에서 찾기 (Ctrl+F)", "Find in book (Ctrl+F)"), true, open == Some(Tab::Find)) {
            self.open_card(ui, Tab::Find);
        }
        let is_marked = self.sheet().is_some_and(|s| self.marks.iter().any(|m| s.holds(*m)));
        let tip = if is_marked { tr("책갈피 떼기 (B)", "Remove bookmark (B)") } else { tr("책갈피 달기 (B)", "Add bookmark (B)") };
        if ui.toggle_button("mark", row.cut_left(S, 0.0), icon::MARK, tip, true, is_marked) {
            self.command(ui, command::MARK);
        }
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        if ui.icon_button("smaller", row.cut_left(S, 0.0), icon::SMALLER, tr("글자 작게 (−)", "Smaller text (−)"), self.config.book_size > 12) {
            self.resize(ui, -1);
        }
        if ui.icon_button("larger", row.cut_left(S, 0.0), icon::LARGER, tr("글자 크게 (+)", "Larger text (+)"), self.config.book_size < 40) {
            self.resize(ui, 1);
        }
        if ui.toggle_button("dress", row.cut_left(S, 0.0), icon::LETTERS, tr("글꼴, 줄 간격, 종이…", "Font, line spacing, paper…"), true, self.dressing) {
            self.dressing = !self.dressing;
            self.sidebar.open = None;
        }
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        let (glyph, tip) = if ui.s.fullscreen { (icon::TO_WINDOW, tr("전체 화면 끝내기 (F)", "Exit full screen (F)")) } else { (icon::FULLSCREEN, tr("전체 화면 (F)", "Full screen (F)")) };
        if ui.icon_button("fullscreen", row.cut_left(S, 0.0), glyph, tip, true) {
            self.toggle_fullscreen(ui);
        }
        let more = row.cut_left(S, 0.0);
        if ui.icon_button("more", more, icon::MORE, tr("더 보기", "More"), true) {
            self.sidebar.open = None;
            self.dressing = false;
            self.open_menu(more, ui.s.topmost);
        }
    }

    /// Only one card at a time.
    fn open_card(&mut self, ui: &mut Ui, tab: Tab) {
        self.dressing = false;
        self.sidebar.toggle(ui, tab);
    }

    fn seek_bar(&mut self, ui: &mut Ui, area: Rect) {
        let book = self.volume.book.clone();
        let label = |at: f32| {
            let spot = book.spot_at(at);
            let title = book.entry_at(spot).map(|entry| format!("  {}", shorten(&book.contents[entry].title, 28))).unwrap_or_default();
            format!("{}{title}", self.page_name(spot))
        };
        // The names of chapters are long. Above the tools, they do not hide any of them.
        if let Some(at) = chrome::seek_bar(ui, area, self.bar.y, self.progress(), false, label) {
            let to = book.spot_at(at);
            if self.sheet().is_some_and(|s| !s.holds(to)) {
                self.jump(ui, to);
                // The paper could not keep up with the mouse.
                self.turned = None;
            }
        }
    }

    /// Back to where a link, the contents or anything else has led away from.
    fn way_back(&mut self, ui: &mut Ui, view: Rect, foot: f32) {
        let Some((spot, _)) = self.back else { return };
        let page = self.page_name(spot);
        let label = trf!("{page}{} 돌아가기", if page.ends_with('%') { "로" } else { "으로" }; "Back to {}", page.to_lowercase());
        let width = ui.button_width(&label, true);
        let mut place = Rect::new(14.0, view.bottom() - 58.0, width, 34.0);
        if place.right() + 8.0 > self.bar.x {
            // The tools need the room.
            place = place.moved(0.0, -52.0 * foot);
        }
        let t = ui.t;
        ui.style.shadow(ui.c, place.moved(0.0, 2.0), ui.style.control, 8.0, if t.dark { 0.4 } else { 0.14 });
        ui.c.fill(place, ui.style.control, t.popup);
        if ui.button("way-back", place, Some(icon::RETURN), &label, Look::Normal) {
            self.go_back(ui);
        }
    }
}

/// How the tools come out after the key for that was pressed. `not_near` is what it was before they waited for the mouse,
/// and the settings may have changed that in the meantime.
fn near_or_not(before: Controls, not_near: &mut Controls) -> Controls {
    if before == Controls::Near {
        return *not_near;
    }
    *not_near = before;
    Controls::Near
}

/// A few alternatives next to each other.
fn choose<T: Copy + PartialEq>(ui: &mut Ui, key: &str, area: Rect, choices: &[(&str, T)], chosen: &mut T) {
    let labels: Vec<&str> = choices.iter().map(|(label, _)| *label).collect();
    let mut at = choices.iter().position(|(_, choice)| choice == chosen).unwrap_or(0);
    if ui.segments(key, area, &labels, &mut at) {
        *chosen = choices[at].1;
    }
}

/// A number between a button that makes it smaller and one that makes it larger.
fn stepper(ui: &mut Ui, key: &str, area: Rect, text: &str, value: u32, step: u32, (least, most): (u32, u32)) -> u32 {
    ui.c.fill(area, ui.style.control, ui.t.text.fade(0.055));
    let mut inner = area.inset(2.0);
    let (left, right) = (inner.cut_left(44.0, 0.0), inner.cut_right(44.0, 0.0));
    ui.c.text(inner, text, STRONG.tabular(), Align::Center, ui.t.text);
    let less = ui.icon_button((key, "less"), left, icon::REMOVE, "", value > least);
    let more = ui.icon_button((key, "more"), right, icon::ADD, "", value < most);
    match (less, more) {
        (true, _) => value.saturating_sub(step).max(least),
        (_, true) => (value + step).min(most),
        _ => value,
    }
}

/// The letters between two places in a chapter, with a line for every paragraph.
fn text_between(chapter: &Chapter, from: u32, to: u32) -> String {
    let mut lines = Vec::new();
    for block in &chapter.blocks {
        let cells = block.texts().filter_map(|(at, text)| {
            let (from, to) = (from.max(at), to.min(at + text.letters.len() as u32));
            let letters = text.letters.get((from - at) as usize..to.checked_sub(at)? as usize).filter(|l| !l.is_empty())?;
            // Neither pictures nor the signs that some books have between letters to hold them together are for others.
            let letters: Vec<u16> = letters.iter().copied().filter(|unit| !matches!(*unit, PICTURE | 0x2060)).collect();
            Some(String::from_utf16_lossy(&letters).replace('\n', "\r\n"))
        });
        let cells: Vec<String> = cells.collect();
        if !cells.is_empty() {
            lines.push(cells.join("\t"));
        }
    }
    lines.join("\r\n")
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::epub::tests::files;
    use crate::ui::{Key, State};

    const WIDE: (f32, f32) = (1200.0, 800.0);
    const NARROW: (f32, f32) = (640.0, 800.0);

    /// An open book in a window that exists only in memory. Its clock stands still, because after a while the place would
    /// be written down among the settings of whoever runs this.
    struct Desk {
        reader: Reader,
        canvas: Canvas,
        state: State,
    }

    impl Desk {
        fn new(chapters: &[&str], begin: Begin, size: (f32, f32)) -> Desk {
            let names: Vec<String> = (0..chapters.len()).map(|n| format!("{n:02}.html")).collect();
            // The first bytes of a picture say how large it is.
            let picture = [b"GIF89a".as_slice(), &300u16.to_le_bytes(), &400u16.to_le_bytes()].concat();
            let mut all: Vec<(&str, &[u8])> = names.iter().zip(chapters).map(|(name, body)| (name.as_str(), body.as_bytes())).collect();
            let font = gfx::tests::consolas();
            all.extend([("a.gif", picture.as_slice()), ("broken.gif", b"?".as_slice()), ("own.ttf", font.as_slice())]);
            let files = Arc::new(files(&all));
            let volume = Volume { book: Arc::new(Book::read(&files).ok().unwrap()), files, session: None, print: Some(7) };
            let reader = Reader::new(Path::new(r"Q:\nowhere\book.epub"), volume, begin, None, &Config::default(), Waker::none());
            let mut state = State::default();
            state.monitor = (1920, 1080);
            let mut desk = Desk { reader, canvas: Canvas::offscreen(size.0, size.1, 1.0).unwrap(), state };
            desk.settle();
            desk
        }

        /// Draws the window once. Gives back where the book leads.
        fn frame(&mut self) -> Option<Leave> {
            self.canvas.begin(Color::WHITE);
            let mut ui = Ui::begin(&self.canvas, LIGHT, &mut self.state);
            let leave = self.reader.frame(&mut ui, 1.0, true);
            ui.end();
            self.canvas.end(false).unwrap();
            leave
        }

        /// Until all pages are known.
        fn settle(&mut self) {
            loop {
                self.frame();
                if !self.reader.before.is_empty() && self.reader.sheet().is_some() && !self.reader.from_end {
                    return;
                }
                std::thread::yield_now();
            }
        }

        fn resize(&mut self, size: (f32, f32)) {
            self.canvas = Canvas::offscreen(size.0, size.1, 1.0).unwrap();
            self.settle();
        }

        fn key_with(&mut self, code: VIRTUAL_KEY, ctrl: bool, alt: bool) -> Option<Leave> {
            self.state.input.keys.push(Key { code: code.0, ctrl, shift: false, alt, again: false });
            self.frame()
        }

        fn key(&mut self, code: VIRTUAL_KEY) -> Option<Leave> {
            self.key_with(code, false, false)
        }

        /// Presses the mouse button at one place and lets go of it at another one.
        fn drag(&mut self, from: (f32, f32), to: (f32, f32)) {
            self.state.input.mouse = from;
            self.frame();
            (self.state.input.down, self.state.input.pressed) = (true, true);
            self.frame();
            self.state.input.mouse = to;
            self.frame();
            (self.state.input.down, self.state.input.released) = (false, true);
            self.frame();
        }

        fn click(&mut self, at: (f32, f32)) {
            self.drag(at, at);
        }

        /// The chapter, and which of its pages can be seen.
        fn shown(&self) -> (usize, Range<usize>) {
            let sheet = self.reader.sheet().unwrap();
            (sheet.chapter, sheet.shown)
        }

        /// Where a letter of this chapter is in the window.
        fn find(&mut self, at: u32) -> (f32, f32) {
            let sheet = self.reader.sheet().unwrap();
            let points = (0..200).flat_map(|y| (0..400).map(move |x| (x as f32 * 3.0, y as f32 * 4.0)));
            points.into_iter().find(|p| self.reader.letter_at(&sheet, *p).is_some_and(|(found, _)| found == at)).unwrap()
        }
    }

    /// Paragraphs of 41 letters.
    fn text(count: usize) -> String {
        "<p>산에 오르니 바람이 차다. 능선을 따라 걷다가 바위에 앉아 쉬었다고 했다.</p>".repeat(count)
    }

    fn spot(chapter: u32, at: u32) -> Spot {
        Spot { chapter, at }
    }

    #[test]
    fn pages_are_the_same_in_both_directions() {
        let (short, long) = (text(3), text(120));
        let all = ["<p><img src='a.gif'/></p>", &long, "<p> </p>", &short, "<img src='broken.gif'/>", &long];
        for size in [WIDE, NARROW] {
            let mut desk = Desk::new(&all, Begin::First, size);
            let mut walk = |key| {
                let mut seen = vec![desk.shown()];
                loop {
                    desk.key(key);
                    if desk.shown() == *seen.last().unwrap() {
                        return (seen, desk.reader.is_finished());
                    }
                    seen.push(desk.shown());
                }
            };
            let (forward, is_finished) = walk(VK_RIGHT);
            let (mut back, is_still) = walk(VK_LEFT);
            back.reverse();
            assert!(is_finished && !is_still);
            assert_eq!(forward, back);
            // Chapters without anything are left out, and of the others every page can be seen.
            let mut pages = [0; 6];
            for (chapter, shown) in &forward {
                assert_eq!(shown.start, pages[*chapter]);
                pages[*chapter] = shown.end;
            }
            let counts = [0, 1, 2, 3, 4, 5].map(|n| desk.reader.pages(n).unwrap().len());
            assert_eq!(pages, counts);
            assert!(counts[0] == 1 && counts[2] == 0 && counts[4] == 0 && counts[5] > 5, "{counts:?}");
            assert_eq!(desk.reader.plan.pairs, size == WIDE);
        }
        gfx::shutdown();
    }

    #[test]
    fn the_place_stays_when_the_pages_change() {
        let mut desk = Desk::new(&[&text(120)], Begin::First, WIDE);
        for _ in 0..3 {
            desk.key(VK_NEXT);
        }
        let (place, shown) = (desk.reader.place, desk.shown());
        assert_eq!(shown, (0, 6..8));
        desk.resize(NARROW);
        assert!(desk.reader.place == place && desk.reader.sheet().unwrap().holds(place));
        desk.reader.config.book_size = 31;
        desk.settle();
        assert!(desk.reader.place == place && desk.reader.sheet().unwrap().holds(place) && desk.shown().1.start > 9);
        // Nobody has turned a page, so in the end it is the same one again.
        desk.reader.config.book_size = Config::default().book_size;
        desk.resize(WIDE);
        assert_eq!(desk.shown(), shown);
        gfx::shutdown();
    }

    #[test]
    fn whoever_comes_from_behind_begins_at_the_end() {
        let (one, two) = (text(3), text(40));
        let desk = Desk::new(&[&one, &two, "<p> </p>"], Begin::Last, NARROW);
        let sheet = desk.reader.sheet().unwrap();
        assert!(desk.reader.is_finished() && desk.reader.place == sheet.start() && desk.reader.progress() == 1.0);
        assert_eq!((sheet.chapter, sheet.shown.end), (1, sheet.pages.len()));
        assert_eq!(Desk::new(&[&one, &two], Begin::First, NARROW).reader.place, Spot::default());
        gfx::shutdown();
    }

    #[test]
    fn links_lead_away_and_back() {
        let one = "<p>낱말<sup><a href='02.html#n1'>1</a></sup> 그리고 <a href='02.html#n2'>다른 곳</a>, <a href='https://dobong.go.kr/'>바깥</a></p>";
        let mut desk = Desk::new(&[one, &text(60), "<p id='n1'>1. 짧은 주석의 글입니다.</p><p id='n2'>둘째 글</p>"], Begin::First, WIDE);
        let place = desk.reader.place;
        // The number of a note shows it right there. Whatever comes next closes it and does nothing else.
        let number = desk.find(2);
        desk.click(number);
        assert_eq!(String::from_utf16_lossy(&desk.reader.note.as_ref().unwrap().text.letters), "1. 짧은 주석의 글입니다.");
        desk.key(VK_RIGHT);
        assert!(desk.reader.note.is_none() && desk.reader.place == place);

        let link = desk.find(8);
        desk.click(link);
        assert_eq!((desk.reader.place, desk.reader.back), (spot(2, 15), Some((place, 0))));
        desk.key_with(VK_LEFT, false, true);
        assert_eq!((desk.reader.place, desk.reader.back), (place, None));

        // On the way back to where it began, other jumps do not count, unless someone has read on in between.
        desk.click(link);
        desk.key(VK_HOME);
        desk.key(VK_END);
        assert_eq!(desk.reader.back, Some((place, 0)));
        for turned in 1..FORGOTTEN {
            desk.key(VK_LEFT);
            assert_eq!(desk.reader.back, Some((place, turned)));
        }
        desk.key(VK_LEFT);
        assert_eq!(desk.reader.back, None);

        // Addresses are opened by the browser, after the frame.
        desk.key(VK_HOME);
        let before = desk.reader.place;
        let outside = desk.find(14);
        desk.click(outside);
        assert!(desk.state.later.len() == 1 && desk.reader.place == before);
        gfx::shutdown();
    }

    #[test]
    fn numbers_of_notes_are_not_like_other_links() {
        let page = "<p>가<a href='#n'>[12]</a>나<a href='#n'>주1</a>다<a href='#n'>12쪽을 보라</a>라<a href='#n'>제2장</a>마<sup><a href='#n'>가나</a></sup></p>\
                    <p>1</p><p id='n'>아래에 있는 글</p>";
        let desk = Desk::new(&[page], Begin::First, NARROW);
        let runs = &desk.reader.volume.book.chapters[0].blocks[0].texts().next().unwrap().1.runs;
        assert_eq!(runs.iter().map(|run| desk.reader.is_number(0, run.from, *run)).collect::<Vec<_>>(), [true, true, false, false, true]);
        let note = |at| desk.reader.note_at(spot(0, at)).map(|text| String::from_utf16_lossy(&text.letters));
        let start = |block: usize| desk.reader.volume.book.chapters[0].blocks[block].at;
        // Of a paragraph with only a number, the one below it is meant.
        assert_eq!((note(start(1)), note(start(2))), (Some("아래에 있는 글".into()), Some("아래에 있는 글".into())));
        assert_eq!(desk.reader.note_at(spot(9, 0)), None);
        // Where a long one is cut, no letter is left in halves.
        for (before, length) in [("", 1500), ("가", 1499)] {
            let desk = Desk::new(&[&format!("<p>{before}{}</p>", "\u{1F600}".repeat(900))], Begin::First, NARROW);
            let letters = desk.reader.note_at(spot(0, 0)).unwrap().letters;
            assert!(letters.len() == length && String::from_utf16(&letters).is_ok());
        }
        gfx::shutdown();
    }

    #[test]
    fn the_mouse_turns_pages_and_selects_letters() {
        let mut desk = Desk::new(&[&text(120)], Begin::First, WIDE);
        let (from, to) = (desk.find(3), desk.find(45));
        desk.drag(from, to);
        let (chapter, a, b) = desk.reader.chosen.unwrap();
        assert!(chapter == 0 && (3..=4).contains(&a) && (45..=46).contains(&b), "{a} {b}");
        let copied = text_between(&desk.reader.volume.book.chapters[0], 3, 45);
        assert_eq!(copied, "오르니 바람이 차다. 능선을 따라 걷다가 바위에 앉아 쉬었다고 했다.\r\n산에 오");
        // What keeps words in one line stays here, whether it comes from the style or from the book itself.
        let bound = Desk::new(&["<p style='word-break: keep-all'>산은 <b style='white-space: nowrap'>산이요 물</b>은 물\u{2060}이다</p>"], Begin::First, NARROW);
        assert_eq!(text_between(&bound.reader.volume.book.chapters[0], 0, 99), "산은 산이요 물은 물이다");
        // The next click only ends the selection.
        desk.click((900.0, 300.0));
        assert_eq!((desk.reader.chosen, desk.shown()), (None, (0, 0..2)));
        desk.click((900.0, 300.0));
        assert_eq!(desk.shown(), (0, 2..4));
        desk.click((300.0, 300.0));
        assert_eq!(desk.shown(), (0, 0..2));
        desk.state.input.wheel = 2.0;
        desk.frame();
        assert_eq!(desk.shown(), (0, 4..6));
        // Beside the text there is nothing to select.
        desk.drag((20.0, 300.0), (20.0, 500.0));
        assert_eq!((desk.reader.chosen, desk.shown()), (None, (0, 4..6)));
        gfx::shutdown();
    }

    #[test]
    fn turning_a_page_lets_go_of_the_letters() {
        let mut desk = Desk::new(&[&text(120)], Begin::First, WIDE);
        let (from, to) = (desk.find(3), desk.find(45));
        desk.state.input.mouse = from;
        desk.frame();
        (desk.state.input.down, desk.state.input.pressed) = (true, true);
        desk.frame();
        assert!(desk.reader.grip.is_some());
        // The button is still down, but the letters under it are other ones now.
        desk.key(VK_RIGHT);
        assert_eq!((desk.shown(), desk.reader.grip), ((0, 2..4), None));
        desk.state.input.mouse = to;
        desk.frame();
        assert_eq!(desk.reader.chosen, None);
        (desk.state.input.down, desk.state.input.released) = (false, true);
        desk.frame();
        assert_eq!((desk.shown(), desk.reader.chosen), ((0, 2..4), None));
        gfx::shutdown();
    }

    #[test]
    fn the_tools_find_back_to_what_they_were() {
        let mut not_near = Controls::Moving;
        assert_eq!(near_or_not(Controls::Always, &mut not_near), Controls::Near);
        assert_eq!(near_or_not(Controls::Near, &mut not_near), Controls::Always);
        // The settings have changed it to this without the key. Pressing that again and again goes on doing something.
        assert_eq!(near_or_not(Controls::Near, &mut not_near), Controls::Always);
        assert_eq!([near_or_not(Controls::Always, &mut not_near), near_or_not(Controls::Near, &mut not_near)], [Controls::Near, Controls::Always]);
    }

    #[test]
    fn marks_belong_to_places_and_not_to_pages() {
        let mut desk = Desk::new(&[&text(120)], Begin::First, WIDE);
        for (key, count) in [(VK_RIGHT, 2), (VK_RIGHT, 2), (VK_LEFT, 1)] {
            for _ in 0..count {
                desk.key(key);
            }
            assert_eq!(desk.reader.mark(false), Some(true));
        }
        assert!(desk.reader.marks.len() == 3 && desk.reader.marks.is_sorted());
        desk.resize(NARROW);
        assert_eq!((desk.reader.mark(false), desk.reader.marks.len()), (Some(false), 2));
        desk.key(VK_HOME);
        assert_eq!((desk.reader.mark(false), desk.reader.marks[0]), (Some(true), spot(0, 0)));
        gfx::shutdown();
    }

    /// Whoever allows records again has not asked for what was done without them.
    #[test]
    fn marks_without_records_are_never_written_down() {
        let mut desk = Desk::new(&[&text(400)], Begin::First, WIDE);
        let stored = Reading { own: desk.reader.own, marks: vec![(0, 0), (0, 15000)], ..Default::default() };
        desk.reader.marks = vec![spot(0, 0), spot(0, 15000)];
        // One is taken away and another one made, but only here.
        assert_eq!(desk.reader.mark(true), Some(false));
        desk.key(VK_RIGHT);
        assert_eq!(desk.reader.mark(true), Some(true));
        let secret = desk.reader.place;
        assert_eq!(desk.reader.marks, [secret, spot(0, 15000)]);
        assert_eq!(desk.reader.reading_on(stored.clone()).marks, stored.marks);
        // From now on, everything counts again: a new one, and one on the page with the secret one.
        desk.key(VK_RIGHT);
        assert_eq!(desk.reader.mark(false), Some(true));
        let open = desk.reader.place;
        assert_eq!(desk.reader.reading_on(stored.clone()).marks, [(0, 0), (0, open.at), (0, 15000)]);
        assert_eq!(desk.reader.marks, [secret, open, spot(0, 15000)]);
        desk.key(VK_LEFT);
        assert_eq!((desk.reader.mark(false), desk.reader.mark(false)), (Some(false), Some(true)));
        assert_eq!(desk.reader.reading_on(stored).marks, [(0, 0), (0, secret.at), (0, open.at), (0, 15000)]);
        gfx::shutdown();
    }

    /// Their names and lengths are the same.
    #[test]
    fn another_book_does_not_get_the_marks() {
        use crate::novel;
        let texts = ["abc ".repeat(30), "하늘이땅".repeat(10)];
        assert_eq!(texts[0].len(), texts[1].len());
        let volume = |text: &String| Volume::of_text(novel::read(text.as_bytes()).unwrap(), comic::print_in(std::io::Cursor::new(text)), None);
        let [one, other] = [0, 1].map(|n| volume(&texts[n]));
        assert!(one.print.is_some() && one.print != other.print && one.print == volume(&texts[0]).print);
        let open = |volume| Reader::new(Path::new(r"Q:\nowhere\book.txt"), volume, Begin::First, None, &Config::default(), Waker::none());
        let (one, other) = (open(one), open(other));
        assert_eq!(one.own, other.own);
        gfx::shutdown();
    }

    /// Two windows with the same book, without the registry between them.
    #[test]
    fn marks_of_other_windows_stay() {
        let mut desk = Desk::new(&[&text(120), &text(3)], Begin::First, WIDE);
        let old = Reading { own: desk.reader.own, marks: vec![(0, 5), (0, 90)], ..Default::default() };
        let strokes = |added: &[Spot], removed: &[Spot]| Strokes { added: added.iter().copied().collect(), removed: removed.iter().copied().collect() };
        let (mut one, mut other) = (Strokes::default(), Strokes::default());
        one.add(spot(0, 40));
        one.remove(spot(0, 5));
        other.add(spot(1, 2));
        other.add(spot(1, 3));
        other.remove(spot(1, 3));
        assert_eq!((&one.added, &one.removed), (&strokes(&[spot(0, 40)], &[spot(0, 5)]).added, &strokes(&[], &[spot(0, 5)]).removed));
        // The other window still shows the mark that this one has taken away.
        for order in [[&one, &other], [&other, &one]] {
            let mut stored = old.clone();
            for window in order {
                desk.reader.strokes = window.clone();
                stored = desk.reader.reading_on(stored);
            }
            assert_eq!(stored.marks, [(0, 40), (0, 90), (1, 2)]);
            // Writing something down again changes nothing.
            desk.reader.strokes = Strokes::default();
            assert_eq!(desk.reader.reading_on(stored.clone()).marks, stored.marks);
        }

        // Turning pages is not a reason to bring marks back that are gone.
        desk.reader.marks = vec![spot(0, 5)];
        assert!(desk.reader.reading_on(Reading { own: desk.reader.own, ..Default::default() }).marks.is_empty());
        // Whoever does not want places to be kept keeps the one of the other window. A chapter that is not there is left out.
        desk.reader.config.remember_page = false;
        let latest = Reading { place: (1, 7), percent: Some(33), marks: vec![(9, 1), (0, 1)], ..old.clone() };
        assert_eq!(desk.reader.reading_on(latest.clone()), Reading { marks: vec![(0, 1)], ..latest });
        gfx::shutdown();
    }

    #[test]
    fn marks_of_older_versions_are_brought_up() {
        let mut desk = Desk::new(&["<p>가<ruby>漢字<rt>한자</rt></ruby>나다라마바사</p>"], Begin::First, WIDE);
        let now = |at| desk.reader.volume.book.chapters[0].place_now(at);
        let (mark, place) = (now(8), now(9));
        assert!(mark < 8 && place < 9);
        let old = Reading { own: 1, place: (0, 9), marks: vec![(0, 8)], percent: None, is_old: true, print: None };
        desk.reader.config.remember_page = false;
        desk.reader.strokes.add(spot(0, 0));
        let renewed = desk.reader.reading_on(old);
        assert_eq!((renewed.is_old, renewed.place, &renewed.marks[..]), (false, (0, place), &[(0, 0), (0, mark)][..]));
        gfx::shutdown();
    }

    #[test]
    fn chapters_come_one_after_the_other() {
        let chapter = |title: &str| format!("<h1>{title}</h1>{}", text(30));
        let mut desk = Desk::new(&[&text(2), &chapter("하나"), &chapter("둘")], Begin::First, NARROW);
        let mut leap = |key| {
            desk.key_with(key, true, false);
            desk.reader.place
        };
        assert_eq!([VK_RIGHT, VK_RIGHT, VK_RIGHT].map(&mut leap), [spot(1, 0), spot(2, 0), spot(2, 0)]);
        assert_eq!([VK_LEFT, VK_LEFT].map(&mut leap), [spot(1, 0), spot(1, 0)]);
        // From the middle of a chapter it goes back to its beginning.
        desk.key(VK_RIGHT);
        desk.key_with(VK_LEFT, true, false);
        assert_eq!(desk.reader.place, spot(1, 0));
        gfx::shutdown();
    }

    #[test]
    fn escape_takes_away_one_thing_after_the_other() {
        let mut desk = Desk::new(&[&text(9)], Begin::First, WIDE);
        let (from, to) = (desk.find(3), desk.find(9));
        desk.drag(from, to);
        desk.reader.sidebar.finder.hits = vec![spot(0, 3)];
        desk.key(VK_T);
        assert!(desk.reader.sidebar.open == Some(Tab::Contents) && desk.reader.chosen.is_some());
        desk.key(VK_ESCAPE);
        assert!(desk.reader.sidebar.open.is_none() && desk.reader.chosen.is_some());
        desk.key(VK_ESCAPE);
        assert!(desk.reader.chosen.is_none() && !desk.reader.sidebar.finder.hits.is_empty());
        assert!(desk.key(VK_ESCAPE).is_none() && desk.reader.sidebar.finder.hits.is_empty());
        assert!(matches!(desk.key(VK_ESCAPE), Some(Leave::Back)));
        gfx::shutdown();
    }

    /// T alone opens the contents, and Ctrl+T works with and without them.
    #[test]
    fn a_book_can_stay_above_the_other_windows() {
        let mut desk = Desk::new(&[&text(9)], Begin::First, WIDE);
        for (tab, is_pinned) in [(None, true), (Some(Tab::Contents), false), (Some(Tab::Find), true)] {
            desk.reader.sidebar.open = tab;
            desk.key_with(VK_T, true, false);
            assert_eq!((desk.state.set_topmost.take(), desk.reader.sidebar.open), (Some(is_pinned), tab));
            assert_eq!(desk.reader.toast.says(desk.state.time), Some(if is_pinned { "항상 위에 고정됨" } else { "고정 해제됨" }));
            desk.state.topmost = is_pinned;
        }
        gfx::shutdown();
    }

    #[test]
    fn everything_fits_into_a_small_window() {
        for size in [(640.0, 470.0), (200.0, 120.0)] {
            let mut desk = Desk::new(&[&text(30), "<h1>둘</h1><img src='a.gif'/><table><tr><td>가</td><td>나</td></tr></table>"], Begin::First, size);
            desk.state.input.mouse = (100.0, 100.0);
            for tab in [Tab::Contents, Tab::Marks, Tab::Find] {
                desk.reader.sidebar.open = Some(tab);
                desk.frame();
            }
            desk.key(VK_ESCAPE);
            desk.reader.dressing = true;
            desk.frame();
            desk.key(VK_ESCAPE);
            desk.reader.note = desk.reader.note_at(spot(0, 0)).map(|text| Note { spot: spot(0, 0), text, from: Rect::new(190.0, 110.0, 1.0, 20.0) });
            desk.frame();
            desk.key(VK_ESCAPE);
            desk.reader.open_menu(Rect::new(190.0, 110.0, 0.0, 0.0), false);
            desk.frame();
            desk.key(VK_ESCAPE);
            desk.key(VK_END);
            desk.settle();
            assert!(desk.reader.is_finished() && !desk.reader.is_covered());
        }
        gfx::shutdown();
    }

    #[test]
    fn some_books_are_shown_in_their_own_font() {
        let page = |text: &str| {
            let head = "<head><style>@font-face { font-family: x; src: url(own.ttf) } p { font-family: x }</style></head>";
            format!("{head}<body>{}<p>끝<a href='#n'>1)</a></p><p id='n'>1) mountain</p></body>", format!("<p>{text}</p>").repeat(30))
        };
        let uses = |desk: &Desk| desk.reader.sheet().unwrap().plan.form.manner.use_book_font;
        // Usually that is up to the reader, and choosing it divides the book anew.
        let mut desk = Desk::new(&[&page(&"little hill ".repeat(12))], Begin::First, NARROW);
        assert!(!uses(&desk));
        let count = |desk: &Desk| desk.reader.sheet().unwrap().pages.iter().flat_map(|p| &p.pieces).map(|p| p.lines).sum::<u32>();
        let before = count(&desk);
        desk.reader.config.book_font = BookFont::Book;
        desk.settle();
        assert!(uses(&desk) && count(&desk) > before);
        // Without that font, nobody could read this one. Notes are set in it as well.
        let mut desk = Desk::new(&[&page(&"\u{E001}".repeat(9))], Begin::First, NARROW);
        assert!(uses(&desk) && desk.reader.config.book_font == BookFont::Plain);
        let note = desk.reader.volume.book.chapters[0].blocks.last().unwrap().at;
        desk.reader.note = desk.reader.note_at(spot(0, note)).map(|text| Note { spot: spot(0, note), text, from: Rect::new(190.0, 110.0, 1.0, 20.0) });
        assert_eq!(desk.reader.note.as_ref().unwrap().text.runs[0].look.font, Some(0));
        desk.frame();
        assert!(desk.reader.note.is_some());
        gfx::shutdown();
    }

    #[test]
    fn two_pages_need_room() {
        let usual = Config::default();
        let plan = |w: f32, h: f32, config: &Config| Plan::new(Rect::new(0.0, 0.0, w, h), config, false, "ko-kr", 1.5);
        assert_eq!([(1200.0, 800.0), (640.0, 800.0), (1100.0, 1000.0)].map(|(w, h)| plan(w, h, &usual).pairs), [true, false, false]);
        for (w, h) in [(640.0, 470.0), (800.0, 1200.0), (1280.0, 720.0), (3840.0, 2100.0)] {
            for book_size in [12, 18, 40] {
                for book_margin in [Amount::Small, Amount::Usual, Amount::Large] {
                    for book_pages in [BookPages::Auto, BookPages::One, BookPages::Two] {
                        let plan = plan(w, h, &Config { book_size, book_margin, book_pages, ..usual.clone() });
                        let (width, [left, right]) = (plan.form.width, plan.left);
                        let end = if plan.pairs { right } else { left } + width;
                        assert!(left >= 20.0 && end <= w - 20.0 && (left - (w - end)).abs() < 1.5, "{plan:?}");
                        assert!(!plan.pairs || right - left - width >= 55.0, "{plan:?}");
                        assert!(plan.top + plan.form.height <= h - 40.0 && plan.form.height >= plan.form.manner.line(1.0) * 2.0, "{plan:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn cells_are_copied_side_by_side() {
        let page = "<p>앞 글</p><table><tr><td>가나</td><td>다</td></tr><tr><td>라</td><td><p>마</p><p>바</p></td></tr></table><p>뒤 <img src='a.gif' width='16'/> 글</p>";
        let desk = Desk::new(&[page], Begin::First, NARROW);
        let chapter = &desk.reader.volume.book.chapters[0];
        assert_eq!(text_between(chapter, 0, u32::MAX), "앞 글\r\n가나\t다\r\n라\t마\r\n바\r\n뒤  글");
        assert_eq!((text_between(chapter, 1, 4), text_between(chapter, 4, 6), text_between(chapter, 2, 2)), (" 글\r\n가".into(), "나\t다".into(), "".into()));
        gfx::shutdown();
    }
}
