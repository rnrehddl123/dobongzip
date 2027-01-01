//! The main window: ways between folders, archives and pictures, and everything that happens on top of them.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dz_engine::create::{free_name_in, modify, rename, Entry, Modified};
use dz_engine::error::{os_message, Error, Result};
use dz_engine::extract::{extract, ExtractOptions, Layout, Problem, Progress, Selection};
use dz_engine::lang::{many, tr, Text};
use dz_engine::trf;
use dz_engine::streams::lock;
use dz_engine::{recycle, Archive, ArchiveInfo, Control};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_W};

use crate::archivesearch::Target;
use crate::chrome;
use crate::comic;
use crate::command::ConvertKind;
use crate::compress::{left_out, CompressForm};
use crate::concatform;
use crate::config::{self, Config, Design, WindowSize};
use crate::convert;
use crate::convert::ConvertInput;
use crate::convertform::{self, ConvertForm};
use crate::dragdrop::{Dropped, Outgoing, Prepare};
use crate::encode::MediaSource;
use crate::epub::{is_book_file, Fault};
use crate::forms::Dialog;
use crate::gfx::{Align, Color, Rect};
use crate::home::Home;
use crate::icons::Icons;
use crate::imageinfo;
use crate::job::{Notify, Original, Purpose, Report, Request};
use crate::jobview;
use crate::media;
use crate::mediaform::{self, FormKind};
use crate::mountain::emblem;
use crate::opening::Opening;
use crate::paper::{self, Paper, Reading};
use crate::partsform::PartsForm;
use crate::place::{is_same_archive, outputs, Bundle, Folder, Inside, Place};
use crate::player::{Films, Player};
use crate::portable;
use crate::reach;
use crate::reader::{self, Reader, Volume};
use crate::session::{self, Session, StayAlive, Unfinished, WindowSession};
use crate::store::{Bytes, Reach, Store};
use crate::settings::Tab;
use crate::setup::{self, Offer};
use crate::setupform::SetupForm;
use crate::shelf::{is_ours, Memory, Shelf};
use crate::shell;
use crate::start;
use crate::task::{Crashed, Task};
use crate::theme::{icon, Theme, BODY, DARK, SMALL, STRONG, TITLE};
use crate::tree::{kind_of, kind_of_file, Kind, Tree};
use crate::typeface;
use crate::ui::{id, Look, Ui};
use crate::update::{self, Next, Release};
use crate::updateform::UpdateForm;
use crate::viewer::{self, Album, Begin, Flight, Leave, Origin, Show};
use crate::window::{self, Small, View, Waker};

/// How long the viewer takes to come and to go.
const SECONDS: f64 = 0.30;

/// Height of the title bar.
pub const BAR: f32 = 46.0;
/// The same in the classic design.
pub const SLIM: f32 = 34.0;

/// What all pages share.
pub struct Common {
    pub waker: Waker,
    pub config: Config,
    pub icons: Icons,
    /// Whether the arrows in the title bar lead anywhere.
    pub back: bool,
    pub forward: bool,
    outbox: Sender<Go>,
}

impl Common {
    /// Runs a dialog of Windows after this frame and continues with its result.
    pub fn ask_outside(&self, ui: &mut Ui, dialog: impl FnOnce(HWND) -> Option<Go> + 'static) {
        let (outbox, waker) = (self.outbox.clone(), self.waker);
        ui.later(move |hwnd| {
            if let Some(go) = dialog(hwnd) {
                let _ = outbox.send(go);
                waker.wake();
            }
        });
    }
}

/// Exact target path + kind of an archive entry after renaming it to `name`, so reloading selects only that node even in search results.
fn renamed_target(info: &dz_engine::ArchiveInfo, entry: &dz_engine::create::Entry, name: &str) -> Option<crate::archivesearch::Target> {
    let (old_path, is_dir) = match entry {
        dz_engine::create::Entry::File(index) => {
            let item = info.items.iter().find(|item| item.index == *index)?;
            (item.path.as_str(), item.is_dir)
        }
        dz_engine::create::Entry::Folder(path) => (path.as_str(), true),
    };
    let trimmed = old_path.trim_matches('/');
    let new_path = match trimmed.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => format!("{parent}/{name}"),
        _ => name.to_string(),
    };
    Some(crate::archivesearch::Target::new(new_path, is_dir))
}

#[cfg(test)]
impl Common {
    /// For a page without a window around it. What it asks for from Windows does not get anywhere.
    pub fn sample(config: Config) -> Common {
        Common { waker: Waker::none(), config, icons: Icons::new(Waker::none()), back: false, forward: false, outbox: channel().0 }
    }
}

/// Part of the path in the title bar.
#[derive(Clone)]
pub enum Step {
    Home,
    Path(PathBuf),
    Place(Place, u32),
    Inside(u32),
}

/// What to do with entries that were taken out of an archive.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Then {
    Document,
    Program,
    Archive,
    /// A text or a PDF file, which is read here.
    Paper,
    Clipboard,
}

/// Everything a page can ask the window to do.
pub enum Go {
    Home,
    Back,
    Forward,
    /// Back, or close the window if there is nothing to go back to.
    Leave,
    /// File or folder on disk.
    Path(PathBuf),
    /// An archive on disk, and something in it to go to.
    Found(PathBuf, Target),
    Place(Place, u32),
    /// Folder of the archive that is being shown.
    Inside(u32),
    /// Pictures of the current place; none means all of them.
    Look { nodes: Vec<u32>, begin: Begin },
    /// Films of the current place, and which of them to begin with.
    Watch { nodes: Vec<u32>, at: usize },
    /// The current place is a book, made of text or of pictures.
    Read(Begin),
    CloseViewer,
    Reload,
    Encoding(Option<u32>),
    /// Asks for the password and then continues.
    Unlock(Option<Box<Go>>),
    Fetch(Vec<u32>, Then),
    Drag(Vec<u32>),
    Add(Vec<PathBuf>),
    /// The same for a picture without a file: what it is called and what is in it.
    AddPicture(String, Bytes),
    Remove(Vec<u32>),
    /// Another name for something in the archive.
    Rename(Entry, String),
    Jobs(Vec<Request>),
    Compress(Vec<PathBuf>),
    /// Films, music or animated pictures in a folder are to have another format.
    ConvertMedia(Vec<PathBuf>, ConvertKind),
    /// The same for GIF files, which are only pictures unless they move. Nobody has looked into them yet.
    ConvertCheckGif(Vec<PathBuf>),
    /// Films in a folder are to become a single one, in this order.
    ConcatVideos(Vec<PathBuf>),
    /// The same for files of the archive that is being shown, whatever kind they are of. They do not have to be extracted for that.
    ConvertEntries(Vec<u32>, ConvertKind),
    CopyFiles(Vec<PathBuf>),
    Recycle(Vec<PathBuf>),
    Launch(PathBuf),
    /// Opens something in a window of its own that keeps no record of it.
    Private(PathBuf),
    Reveal(PathBuf),
    PickFile,
    PickAdditions,
    /// Asks for files, or for a folder, to make a new archive of.
    PickSources { folder: bool },
    Ask(Dialog),
    /// Tells something in passing.
    Say(String),
}

impl Go {
    /// Leads straight past the listing.
    fn is_for_viewer(&self) -> bool {
        matches!(self, Go::Look { .. } | Go::Watch { .. } | Go::Read(_))
    }

    /// Speaks of entries in the list by their numbers, or of the folder that is shown. In another list these are others.
    fn is_about_the_list(&self) -> bool {
        match self {
            Go::Look { nodes, .. } => !nodes.is_empty(),
            Go::Watch { .. } | Go::ConvertEntries(..) | Go::Fetch(..) | Go::Drag(_) | Go::Remove(_) | Go::Rename(..) | Go::Add(_) | Go::AddPicture(..) => true,
            Go::Unlock(then) => then.as_ref().is_some_and(|go| go.is_about_the_list()),
            _ => false,
        }
    }
}

impl From<Step> for Go {
    fn from(step: Step) -> Go {
        match step {
            Step::Home => Go::Home,
            Step::Path(path) => Go::Path(path),
            Step::Place(place, folder) => Go::Place(place, folder),
            Step::Inside(folder) => Go::Inside(folder),
        }
    }
}

/// Something the user was looking at.
#[derive(Clone, Default)]
struct Spot {
    /// `None` is the start page.
    place: Option<Place>,
    folder: u32,
    memory: Memory,
}

/// What a path on disk turned out to be.
enum Found {
    Folder(Folder),
    Pictures(Album, usize),
    Films(Films, usize),
    Paper(PathBuf),
    Archive(PathBuf),
}

const NO_FILMS: Text = Text("이 Windows에는 동영상과 음악을 재생하는 기능이 없습니다.\nWindows 설정의 선택적 기능에서 ‘미디어 기능 팩’을 설치하면 재생할 수 있습니다.", "This copy of Windows cannot play videos or music.\nInstall the ‘Media Feature Pack’ under optional features in Windows Settings to play them.");

fn find(path: &Path, config: &Config) -> std::result::Result<Found, String> {
    let failed = |e: std::io::Error| format!("{}\n{}", path.display(), os_message(&e));
    let there = std::fs::metadata(path).map_err(failed)?;
    if there.is_dir() {
        return Folder::read(path).map(Found::Folder).map_err(failed);
    }
    match kind_of_file(&path.to_string_lossy(), there.len()) {
        Kind::Image => Album::around(path, config).map(|(album, start)| Found::Pictures(album, start)).map_err(failed),
        Kind::Video | Kind::Audio if !media::is_there() => Err(NO_FILMS.get().into()),
        Kind::Video | Kind::Audio => Films::around(path).map(|(films, at)| Found::Films(films, at)).map_err(failed),
        Kind::Paper => Ok(Found::Paper(path.to_path_buf())),
        _ => Ok(Found::Archive(path.to_path_buf())),
    }
}

enum Coming {
    Path(Task<std::result::Result<Found, String>>),
    Archive(Box<Opening>),
    Paper(Box<Paper>),
}

/// What happens to the current page when a place has been loaded.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum How {
    /// It goes into the history.
    #[default]
    Visit,
    /// It has become meaningless.
    Replace,
    /// It shows an older version of the same place.
    Update,
    /// The same, but nobody asked for it, so errors do not matter.
    Quietly,
}

#[derive(Default)]
struct Arrival {
    how: How,
    memory: Memory,
    code_page: Option<u32>,
    inside: Option<Rc<Inside>>,
    /// How to continue there.
    then: Option<Go>,
    /// What to go to in the archive. It is not opened to be read then.
    target: Option<Target>,
}

struct Loading {
    what: Coming,
    arrival: Arrival,
    since: f64,
}

/// What came out of an archive for something else than extracting it.
struct Fetched {
    /// A file to go on with in this window, and its logical path inside the outer archive.
    inner: Option<(Session, PathBuf, String)>,
    /// Links that lead nowhere, and why nothing came of them.
    missing: Vec<Problem>,
}

/// How a drag has ended.
#[derive(Default)]
struct Ending {
    is_over: AtomicBool,
    trouble: Mutex<Option<String>>,
    /// The archive is not the one any more that the list is of.
    has_changed: AtomicBool,
}

enum Doing {
    Fetch(Task<Result<Fetched>>, Then),
    /// With what to say when it is done.
    Change(Task<Result<Modified>>, String),
    Recycle(Task<Result<()>>, usize),
    Drag(Arc<Ending>),
    /// Whether any of these GIF files moves.
    CheckGif(Task<bool>, Gifs),
}

/// Files that are either pictures or something like films.
enum Gifs {
    Files(Vec<PathBuf>),
    /// Those of an archive, as both of them.
    Packed(Vec<ConvertInput>, Vec<MediaSource>),
}

/// Work that belongs to this window and is shown at its lower edge.
struct Work {
    label: &'static str,
    progress: Arc<Progress>,
    doing: Doing,
    since: f64,
}

struct Toast {
    text: String,
    action: Option<(String, Go)>,
    /// This is a question, and a second button says no to it. It stays until somebody has answered.
    no: Option<&'static str>,
    until: f64,
}

/// What dropped files are meant for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Zone {
    Open,
    Add,
}

/// What the window starts with.
pub enum Start {
    Home,
    Path(PathBuf),
    /// Pictures right away, also those of an archive or folder.
    Look(PathBuf),
    Settings,
    Install,
    Welcome,
    /// Replaces the installed version, which has asked already.
    Update,
    Updated,
    Uninstall,
}

impl Start {
    /// The viewer comes up without anything before it.
    fn is_for_pictures(&self) -> bool {
        match self {
            Start::Path(path) => kind_of(&path.to_string_lossy()) == Kind::Image || comic::is_comic_file(path) || paper::is_pdf(path),
            Start::Look(_) => true,
            _ => false,
        }
    }

    fn book(&self) -> Option<&Path> {
        let (Start::Path(path) | Start::Look(path)) = self else { return None };
        Some(path.as_path()).filter(|p| is_book_file(p) || paper::is_text(p))
    }

    /// The colors of the viewer, if that is what comes up.
    fn ground(&self, config: &Config) -> Option<(Color, Theme)> {
        match self {
            _ if self.book().is_some() => Some(reader::backdrop(config)),
            Start::Path(path) | Start::Look(path) if kind_of(&path.to_string_lossy()) == Kind::Video => Some((Color::BLACK, DARK)),
            Start::Path(path) | Start::Look(path) if kind_of(&path.to_string_lossy()) == Kind::Audio => Some((crate::player::DECK, DARK)),
            _ => self.is_for_pictures().then(|| (viewer::backdrop(config), DARK)),
        }
    }

    /// Whoever begins with this may be asked for a design first. Nobody is kept from a picture, a book or a film, and nothing is
    /// asked by a window that leaves no records.
    fn asks_design(&self, config: &Config, has_chosen: bool) -> bool {
        let is_calm = match self {
            Start::Home => true,
            Start::Path(_) => self.ground(config).is_none(),
            _ => false,
        };
        is_calm && !has_chosen && !config.is_secret()
    }

    fn window_size(&self, config: &Config) -> WindowSize {
        let (Start::Path(path) | Start::Look(path)) = self else { return WindowSize::AsBefore };
        if self.book().is_some() {
            return config.book_window;
        }
        if !self.is_for_pictures() {
            return WindowSize::AsBefore;
        }
        if config.photo_window == config.comic_window {
            // Without a look at the disk.
            return config.photo_window;
        }
        let is_picture = kind_of(&path.to_string_lossy()) == Kind::Image;
        let origin = match path.parent() {
            Some(folder) if is_picture => Origin::Folder(folder.to_path_buf()),
            // There is not even a window yet.
            _ if reach::is_folder(path) => Origin::Folder(path.clone()),
            _ => Origin::Archive(path.clone()),
        };
        size_for(&origin, config)
    }

    /// Without a look at the disk either. If it is no song after all, the window grows.
    fn small(&self) -> Option<Small> {
        matches!(self, Start::Path(path) if kind_of(&path.to_string_lossy()) == Kind::Audio).then_some(FOR_MUSIC)
    }
}

/// Whoever opens a song wants to hear it, and that does not take a large window.
const FOR_MUSIC: Small = Small { width: 480.0, height: 156.0, min: (380.0, 148.0) };

/// How large the window is for the pictures of one place.
fn size_for(origin: &Origin, config: &Config) -> WindowSize {
    if viewer::is_book(origin, config) { config.comic_window } else { config.photo_window }
}

/// What lies above the pages of the window.
enum Front {
    Show(Box<Show>),
    Reader(Box<Reader>),
    Player(Box<Player>),
}

impl Front {
    #[cfg(debug_assertions)]
    fn is_loading(&self) -> bool {
        match self {
            Front::Show(show) => show.is_loading(),
            Front::Reader(reader) => reader.is_loading(),
            Front::Player(player) => player.is_loading(),
        }
    }

    /// Keeps the place for next time.
    fn remember(&mut self) {
        match self {
            Front::Show(show) => show.remember(),
            Front::Reader(reader) => reader.remember(),
            Front::Player(player) => player.remember(),
        }
    }

    /// Files were deleted, so listings are out of date.
    fn has_changed(&self) -> bool {
        matches!(self, Front::Show(show) if show.changed)
    }

    /// The text, PDF file or film that is open, if it lies in a folder of its own accord.
    fn paper(&self) -> Option<&Path> {
        match self {
            Front::Show(show) => show.paper(),
            Front::Reader(reader) => reader.paper(),
            Front::Player(player) => player.path(),
        }
    }

    fn came_full(&self) -> bool {
        match self {
            Front::Show(show) => show.came_full,
            Front::Reader(reader) => reader.came_full,
            Front::Player(player) => player.came_full,
        }
    }

    fn backdrop(&self) -> (Color, Theme) {
        match self {
            Front::Show(show) => (show.backdrop(), DARK),
            Front::Reader(reader) => reader.backdrop(),
            Front::Player(player) => player.backdrop(),
        }
    }

    fn adopt(&mut self, ui: &mut Ui, config: &Config) {
        match self {
            Front::Show(show) => show.adopt(ui, config),
            Front::Reader(reader) => reader.adopt(ui, config),
            Front::Player(player) => player.adopt(ui, config),
        }
    }

    fn title(&self) -> Option<String> {
        match self {
            Front::Show(show) => show.album.origin.path().file_name().map(|n| n.to_string_lossy().into_owned()),
            Front::Reader(reader) => Some(reader.title()),
            Front::Player(player) => Some(player.title()),
        }
    }
}

/// Fails with the reason, for the user.
fn open_book(bundle: &Bundle) -> std::result::Result<Reading, &'static str> {
    match &bundle.book {
        Some(Ok(volume)) => Ok(match volume.book.only_pictures() {
            Some(pictures) => Reading::Pictures(Album::of_book(bundle, &pictures, volume.book.right_to_left)),
            None => Reading::Text(volume.clone()),
        }),
        Some(Err(Fault::Protected)) => Err(tr("복사 방지(DRM)가 걸려 있어서 이 책을 산 곳의 앱에서만 읽을 수 있습니다.", "This book is copy-protected (DRM) and can only be read in the app of the shop it came from.")),
        Some(Err(Fault::Empty)) | None => Err(tr("읽을 수 있는 내용을 찾지 못했습니다.\n파일이 망가졌거나 전자책이 아닐 수 있습니다.", "Nothing readable was found.\nThe file may be damaged, or it may not be a book.")),
    }
}

pub struct App {
    common: Common,
    inbox: Receiver<Go>,
    reports: (Sender<Report>, Receiver<Report>),
    /// The start page. Missing as long as a window that was opened for something shows nothing yet.
    home: Option<Home>,
    /// Lies above the start page.
    shelf: Option<Box<Shelf>>,
    /// Lies above both.
    front: Option<Front>,
    /// The viewer is coming (true) or going. With the time it started, after its first frame.
    flight: Option<(Option<f64>, bool)>,
    /// When the viewer was closed, or when somebody has pressed Escape once more right after that.
    left_at: Option<f64>,
    /// Nobody has asked for the page below the viewer, so the way back skips it.
    passing: bool,
    before: Vec<Spot>,
    after: Vec<Spot>,
    loading: Option<Loading>,
    work: Option<Work>,
    /// The renamed target in the archive. Selected again afterwards by exact path and kind.
    renamed: Option<crate::archivesearch::Target>,
    launching: Vec<Task<Option<String>>>,
    /// The installed program is starting in place of this one, or this says why not.
    replacement: Option<Task<Option<String>>>,
    dialog: Option<Dialog>,
    /// What has gone wrong while somebody was still busy with another dialog.
    unread: VecDeque<Dialog>,
    toast: Option<Toast>,
    /// This window has looked for a new version, or it was not the time to do so.
    has_looked: bool,
    /// What is still missing of the full version that somebody wanted, as soon as this window has looked. Something else may come
    /// in between, and then the question comes back.
    left_over: Option<Option<Next>>,
    /// The better font is to be offered. The same is true for that.
    offers_font: Option<bool>,
    /// Nobody has chosen a design yet. The question waits until there is something behind it to try it out on.
    asks_design: bool,
    news: Option<Task<std::result::Result<Option<Release>, String>>>,
    /// Waits until the viewer is closed.
    next: Option<(PathBuf, Arrival)>,
    /// Names of what the running jobs have produced in this folder.
    produced: Vec<String>,
    dropped: Option<(Dropped, (f32, f32))>,
    outgoing: Option<Outgoing>,
    start: Option<Start>,
    /// What the window looks like until there is something in it. One that was opened for a picture does not begin with a
    /// bright surface.
    ground: Option<(Color, Theme)>,
    /// The folder may have changed.
    stale: bool,
    /// Work in this window has changed something while something else was being opened, so it is read again after that.
    outdated: bool,
    /// What a job has produced meanwhile is to be selected then, but only once. After that, somebody may select something else.
    selects_produced: bool,
    was_active: bool,
    title: String,
}

pub fn open(start: Start) {
    let config = Config::load();
    let options = window::Options {
        title: tr("도봉집", "DobongZip").into(),
        width: 1040.0,
        height: 700.0,
        min: (640.0, 470.0),
        resizable: true,
        place: config::load_place("Window"),
        on_place: Some(|rect, zoomed| config::save_place("Window", rect, zoomed)),
        size: start.window_size(&config),
        over: None,
        small: start.small(),
    };
    let _ = window::open(options, |waker| Box::new(App::new(start, config, waker)));
}

impl App {
    pub fn new(start: Start, config: Config, waker: Waker) -> App {
        let (outbox, inbox) = channel();
        let ground = start.ground(&config);
        let home = (!matches!(start, Start::Path(_) | Start::Look(_))).then(Home::new);
        App {
            common: Common { waker, config, icons: Icons::new(waker), back: false, forward: false, outbox },
            inbox,
            reports: channel(),
            home,
            shelf: None,
            front: None,
            flight: None,
            left_at: None,
            passing: false,
            before: Vec::new(),
            after: Vec::new(),
            loading: None,
            work: None,
            renamed: None,
            launching: Vec::new(),
            replacement: None,
            dialog: None,
            unread: VecDeque::new(),
            toast: None,
            has_looked: false,
            left_over: None,
            offers_font: None,
            asks_design: false,
            news: None,
            next: None,
            produced: Vec::new(),
            dropped: None,
            outgoing: None,
            start: Some(start),
            ground,
            stale: false,
            outdated: false,
            selects_produced: false,
            was_active: true,
            title: String::new(),
        }
    }

    /// Nothing is on its way any more. For drawing samples.
    #[cfg(debug_assertions)]
    pub fn is_calm(&self) -> bool {
        self.flight.is_none() && !self.is_loading()
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        let busy = self.start.is_some() || self.replacement.is_some() || self.loading.is_some() || self.work.is_some();
        // What nobody sees does not go on.
        let covered = self.front.is_some();
        busy
            || self.shelf.as_ref().is_some_and(|s| !covered && s.is_loading())
            || self.front.as_ref().is_some_and(Front::is_loading)
            || self.common.icons.is_loading()
    }

    #[cfg(debug_assertions)]
    pub fn pretend_drives(&mut self, drives: Vec<PathBuf>) {
        if let Some(home) = &mut self.home {
            home.pretend_drives(drives);
        }
    }

    #[cfg(debug_assertions)]
    pub fn show_pictures(&mut self) {
        if let Some(shelf) = &mut self.shelf {
            shelf.show_pictures();
        }
    }

    #[cfg(debug_assertions)]
    pub fn middle_of_tile(&self, number: usize) -> Option<(f32, f32)> {
        self.shelf.as_ref()?.middle_of_tile(number)
    }

    #[cfg(debug_assertions)]
    pub fn pretend_recent(&mut self, recent: Vec<PathBuf>) {
        if let Some(home) = &mut self.home {
            home.pretend(recent);
        }
    }

    /// Asks about the font in the next frame, whether it is there or not.
    #[cfg(debug_assertions)]
    pub fn pretend_no_font(&mut self) {
        self.offers_font = Some(true);
    }

    #[cfg(debug_assertions)]
    pub fn ask(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
    }

    /// There is a page to return to from the viewer.
    fn has_page(&self) -> bool {
        self.shelf.is_some() || self.home.is_some()
    }

    /// The viewer has a page that it can go back to.
    fn has_way_back(&self) -> bool {
        if self.passing { !self.before.is_empty() } else { self.has_page() }
    }

    /// The ✕ of the window and Ctrl+W mean only the viewer, because somebody has set that.
    fn closes_viewer_only(&self) -> bool {
        self.common.config.close_viewer_only && self.front.is_some() && self.has_way_back()
    }

    /// There is more in the window than music, or about to be. A window that was only opened for that is too small then.
    fn needs_room(&self) -> bool {
        let is_more = match &self.front {
            Some(Front::Player(player)) => !player.is_music(),
            Some(_) => true,
            None => false,
        };
        // An archive may ask for its password.
        let is_coming = self.loading.as_ref().is_some_and(|loading| !matches!(loading.what, Coming::Path(_)));
        is_more || is_coming || self.dialog.is_some() || self.has_page()
    }

    fn say(&mut self, ui: &mut Ui, text: impl Into<String>, action: Option<(String, Go)>) {
        let seconds = if action.is_some() { 7.0 } else { 2.4 };
        self.toast = Some(Toast { text: text.into(), action, no: None, until: ui.s.time + seconds });
        ui.reset_motion(id("message"));
        ui.s.animating = true;
    }

    fn fail(&mut self, title: &str, text: &str) {
        // Whatever is there already stays. A message may not come again, and a form may have something written in it.
        self.unread.push_back(Dialog::notice(title, text));
        self.show_unread();
        self.ground = None;
        // Something has to be there below the message.
        if !self.has_page() && self.front.is_none() {
            self.home = Some(Home::new());
        }
    }

    fn show_unread(&mut self) {
        if self.dialog.is_none() {
            self.dialog = self.unread.pop_front();
        }
    }

    // ---- going places ----

    fn here(&self, ui: &Ui) -> Option<Spot> {
        match &self.shelf {
            Some(s) => Some(Spot { place: Some(s.place.clone()), folder: s.content.folder, memory: s.memory(ui) }),
            None => self.home.is_some().then(Spot::default),
        }
    }

    fn visit(&mut self, ui: &mut Ui, spot: Spot) {
        if let Some(here) = self.here(ui) {
            self.before.push(here);
        }
        if self.before.len() > 100 {
            self.before.remove(0);
        }
        self.after.clear();
        self.arrive(ui, spot);
    }

    /// Shows a place that is loaded already.
    fn arrive(&mut self, ui: &mut Ui, spot: Spot) {
        ui.s.focus = None;
        ui.s.animating = true;
        self.ground = None;
        let Some(place) = spot.place else {
            self.shelf = None;
            self.home = Some(Home::new());
            return;
        };
        self.home = None;
        match self.shelf.as_mut().filter(|s| s.place.is_same(&place)) {
            Some(shelf) => shelf.enter(spot.folder),
            None => {
                self.produced.clear();
                (self.outdated, self.selects_produced) = (false, false);
                self.shelf = Some(Box::new(Shelf::new(place, spot.folder, self.common.waker)));
            }
        }
        if let Some(shelf) = &mut self.shelf {
            shelf.restore(ui, &spot.memory);
        }
    }

    fn travel(&mut self, ui: &mut Ui, back: bool) {
        let here = self.here(ui);
        let (from, to) = if back { (&mut self.before, &mut self.after) } else { (&mut self.after, &mut self.before) };
        let Some(spot) = from.pop() else { return };
        to.extend(here);
        self.arrive(ui, spot);
        if let Some(shelf) = self.shelf.as_mut().filter(|_| back) {
            shelf.came_back();
        }
        self.stale = true;
    }

    fn load(&mut self, ui: &Ui, what: Coming, arrival: Arrival) {
        self.loading = Some(Loading { what, arrival, since: ui.s.time });
    }

    fn open_path(&mut self, ui: &Ui, path: PathBuf, arrival: Arrival) {
        let config = self.common.config.clone();
        let task = Task::start(self.common.waker, move || find(&path, &config));
        self.load(ui, Coming::Path(task), arrival);
    }

    /// Reads the current place again after work in this window. Somebody may have opened something else in the meantime, be typing the
    /// password for it, or have dropped something, and that goes first.
    fn renew(&mut self, ui: &Ui) {
        self.outdated = self.dropped.is_some() || self.loading.as_ref().is_some_and(|l| l.arrival.how != How::Quietly);
        if self.outdated {
            return;
        }
        match self.shelf.as_ref().map(|s| s.place.clone()) {
            Some(Place::Folder(folder)) if std::mem::take(&mut self.selects_produced) => self.show_produced(ui, &folder.path),
            _ => self.reload(ui, How::Update),
        }
    }

    /// Reads the current folder again, and selects in it what the running jobs have produced.
    fn show_produced(&mut self, ui: &Ui, folder: &Path) {
        let memory = Memory { selected: self.produced.clone(), ..Default::default() };
        self.open_path(ui, folder.to_path_buf(), Arrival { how: How::Update, memory, ..Default::default() });
    }

    /// Reads the current place again. What is selected stays that.
    fn reload(&mut self, ui: &Ui, how: How) {
        match self.shelf.as_ref().map(|s| s.place.clone()) {
            Some(Place::Folder(folder)) => self.open_path(ui, folder.path.clone(), Arrival { how, ..Default::default() }),
            Some(Place::Archive(bundle)) if how != How::Quietly => self.reopen(ui, bundle.code_page, false, None),
            _ => {}
        }
    }

    /// Opens the current archive anew: with other names, with its password or after changes.
    fn reopen(&mut self, ui: &Ui, code_page: Option<u32>, unlock: bool, then: Option<Go>) {
        let Some(Place::Archive(bundle)) = self.shelf.as_ref().map(|s| s.place.clone()) else { return };
        let opening = Opening::start(&bundle.info.path, code_page, bundle.password.clone(), unlock, self.common.waker);
        let arrival = Arrival { how: How::Update, code_page, inside: bundle.inside.clone(), then, ..Default::default() };
        self.load(ui, Coming::Archive(Box::new(opening)), arrival);
    }

    fn loaded(&mut self, ui: &mut Ui, place: Place, mut arrival: Arrival) {
        if let (How::Replace, Some(Go::Look { begin, .. } | Go::Read(begin))) = (arrival.how, &arrival.then) {
            return self.next_volume(ui, place, *begin);
        }
        let looks = arrival.then.as_ref().is_some_and(Go::is_for_viewer);
        let arrives = matches!(arrival.how, How::Visit | How::Replace);
        if arrives && (looks || arrival.then.is_none()) {
            // Something else was dropped onto the viewer.
            self.drop_front();
        }
        let tree = place.tree().clone();
        match (&mut self.shelf, arrival.how) {
            (Some(shelf), How::Update | How::Quietly) => {
                let old = shelf.place.clone();
                if arrival.how == How::Quietly && old.tree().is_like(&tree) {
                    return;
                }
                if is_out_of_date(&old, &place, &mut arrival.then, &mut self.dialog) {
                    let text = tr("그동안 다른 곳에서 바뀌어서 목록을 새로 읽었습니다.\n확인하고 다시 고르세요.", "Something else changed it in the meantime, so the list was read again.\nPlease check it and choose again.");
                    self.dialog = Some(Dialog::notice(tr("압축파일이 바뀌었습니다", "The archive has changed"), text));
                }
                let same_folder = |folder: u32| tree.nearest(&old.tree().path(folder));
                // Other stops in the same place continue with the new version as well.
                for spot in self.before.iter_mut().chain(&mut self.after) {
                    if spot.place.as_ref().is_some_and(|p| p.is_same(&old)) {
                        spot.folder = same_folder(spot.folder);
                        spot.place = Some(place.clone());
                    }
                }
                let folder = same_folder(shelf.content.folder);
                shelf.refresh(place, folder);
                if let Some(target) = arrival.target {
                    if let Some(node) = target.find(&tree) {
                        shelf.reveal_if_shown(node);
                    }
                } else if !arrival.memory.selected.is_empty() {
                    shelf.point_out(&arrival.memory.selected);
                }
                ui.s.animating = true;
            }
            (_, how) => {
                let target = arrival.target.and_then(|target| target.find(&tree));
                let spot = Spot { place: Some(place), folder: target.map_or(0, |node| tree.get(node).parent), memory: arrival.memory };
                if how == How::Replace {
                    self.arrive(ui, spot);
                } else {
                    self.visit(ui, spot);
                }
                if let Some((shelf, node)) = self.shelf.as_mut().zip(target) {
                    shelf.reveal(node);
                }
            }
        }
        if let Some(go) = arrival.then {
            self.perform(ui, go);
        }
        if arrives && looks && self.front.is_some() {
            self.passing = true;
            self.flight = None;
        }
    }

    fn begin(&mut self, ui: &mut Ui, start: Start) {
        /// Several folders may be opened at once, and one question is enough for all of them.
        static HAS_ASKED: AtomicBool = AtomicBool::new(false);
        if start.asks_design(&self.common.config, config::has_saved_design()) {
            self.asks_design = !HAS_ASKED.swap(true, Ordering::Relaxed);
        }
        match start {
            Start::Home => {
                // Samples and trial runs are not to be installed.
                if let Some(offer) = setup::offer().filter(|_| cfg!(not(debug_assertions))) {
                    self.dialog = Some(Dialog::Setup(SetupForm::offer(offer)));
                }
            }
            Start::Settings => self.dialog = Some(Dialog::settings(Tab::General)),
            // A portable copy has nothing to do with an installed one.
            Start::Install | Start::Update | Start::Updated | Start::Welcome | Start::Uninstall if portable::is_on() => {
                self.dialog = Some(Dialog::notice(tr("포터블 모드", "Portable mode"), portable::UNAVAILABLE.get()));
            }
            Start::Install => self.dialog = Some(Dialog::Setup(SetupForm::offer(setup::offer().unwrap_or(Offer::Install)))),
            Start::Update => match (setup::offer(), setup::installed()) {
                (Some(offer), _) => self.dialog = Some(Dialog::Setup(SetupForm::at_once(offer))),
                // Another window was faster. This program is only a download and must not be what the user goes on with.
                (None, Some(there)) => {
                    // A virus scanner may have a look at it first.
                    self.replacement = Some(Task::start(self.common.waker, move || {
                        let error = setup::launch(&there.exe, "--updated").err()?;
                        Some(trf!("{} 버전이 이미 설치되어 있습니다. 시작 메뉴에서 열어 주세요.\n{}", "Version {} is already installed. Open it from the Start menu.\n{}", there.version, os_message(&error)))
                    }));
                }
                // It was removed in the meantime.
                (None, None) => self.dialog = Some(Dialog::Setup(SetupForm::offer(Offer::Install))),
            },
            Start::Updated => {
                self.say(ui, trf!("{} 버전으로 바꿨습니다", "Updated to version {}", setup::VERSION), None);
                if let Some(next) = Next::after_update() {
                    self.dialog = Some(Dialog::Parts(PartsForm::new(next)));
                    // The font is a part of that, so nobody has to be asked whether to get it.
                    self.ask_no_more();
                }
            }
            Start::Welcome => self.dialog = Some(Dialog::Setup(SetupForm::welcome())),
            Start::Uninstall => self.dialog = Some(Dialog::Setup(SetupForm::remove())),
            Start::Path(path) => self.open_path(ui, path, Arrival::default()),
            Start::Look(path) => {
                let then = reads(&path).unwrap_or(Go::Look { nodes: Vec::new(), begin: Begin::Resume });
                self.open_path(ui, path, Arrival { then: Some(then), ..Default::default() });
            }
        }
    }

    /// Everything that arrived from elsewhere since the last frame.
    fn receive(&mut self, ui: &mut Ui) {
        if let Some(start) = self.start.take() {
            self.begin(ui, start);
        }
        while let Ok(go) = self.inbox.try_recv() {
            self.perform(ui, go);
        }
        while let Ok(report) = self.reports.1.try_recv() {
            self.reported(ui, report);
        }
        if self.dropped.is_some() {
            // The window stands still while a picture comes in. Work that has ended meanwhile does not keep it out any more.
            self.supervise(ui);
        }
        if let Some((dropped, at)) = self.dropped.take() {
            self.take_drop(ui, dropped, at);
        }
        for i in (0..self.launching.len()).rev() {
            if let Some(result) = self.launching[i].poll() {
                self.launching.remove(i);
                if let Ok(Some(text)) = result {
                    self.fail(tr("열지 못했습니다", "Could not open it"), &text);
                }
            }
        }
        if let Some(result) = self.replacement.as_ref().and_then(Task::poll) {
            self.replacement = None;
            match result.unwrap_or_else(|_| Some(tr("이미 설치되어 있습니다. 시작 메뉴에서 열어 주세요.", "It is already installed. Open it from the Start menu.").into())) {
                Some(text) => self.dialog = Some(Dialog::notice(tr("바꿀 것이 없습니다", "Nothing to update"), &text)),
                None => ui.s.close = true,
            }
        }
        if self.front.is_none() {
            if let Some((path, arrival)) = self.next.take() {
                self.open_path(ui, path, arrival);
            }
        }
        // Other programs may have changed the folder while this window was in the background.
        self.stale |= ui.s.active_window && !self.was_active;
        self.was_active = ui.s.active_window;
        if self.outdated && self.loading.is_none() && self.work.is_none() {
            self.renew(ui);
        }
        if self.stale && self.loading.is_none() && self.front.is_none() {
            self.stale = false;
            if let Some(shelf) = &mut self.shelf {
                // Another window may have been read in.
                shelf.look_up_progress();
            }
            self.reload(ui, How::Quietly);
        }

        let Some(Loading { what: Coming::Path(task), .. }) = &self.loading else { return };
        let Some(found) = task.poll() else { return };
        let Loading { mut arrival, .. } = self.loading.take().unwrap();
        match found.unwrap_or_else(|_| Err(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into())) {
            Ok(Found::Folder(folder)) => self.loaded(ui, Place::Folder(Rc::new(folder)), arrival),
            Ok(Found::Pictures(album, start)) => self.look(ui, album, Begin::At(start)),
            Ok(Found::Films(films, at)) => self.watch(ui, films, at),
            Ok(Found::Paper(path)) => self.load(ui, Coming::Paper(Box::new(Paper::start(&path, None, self.common.waker))), arrival),
            Ok(Found::Archive(path)) => {
                if arrival.how == How::Visit && arrival.then.is_none() && arrival.target.is_none() {
                    arrival.then = reads(&path);
                }
                let looks = arrival.then.as_ref().is_some_and(Go::is_for_viewer);
                let opening = Opening::start(&path, None, None, looks, self.common.waker);
                self.load(ui, Coming::Archive(Box::new(opening)), arrival);
            }
            Err(_) if arrival.how == How::Quietly => {}
            Err(text) => self.fail(tr("열지 못했습니다", "Could not open it"), &text),
        }
    }

    /// Asks whether something is to be brought here.
    fn offer(&mut self, ui: &mut Ui, text: String, form: PartsForm) {
        self.say(ui, text, Some((tr("받기", "Get it").into(), Go::Ask(Dialog::Parts(form)))));
        if let Some(toast) = &mut self.toast {
            (toast.no, toast.until) = (Some(tr("괜찮아요", "No thanks")), f64::INFINITY);
        }
    }

    /// Somebody knows by now what could be brought here, and has said yes or no to it. If the question is still there, it goes.
    fn ask_no_more(&mut self) {
        (self.left_over, self.offers_font) = (Some(None), Some(false));
        self.toast.take_if(|toast| toast.no.is_some());
    }

    /// Another window has got an answer to the question for a design, which may have a process of its own. So this one does not ask any
    /// more, and does not wait for an answer that would take the place of the other one. Returns whether the question has just gone away.
    fn heed_answer(&mut self, saved: Option<Design>) -> bool {
        let is_open = matches!(self.dialog, Some(Dialog::Design));
        let Some(design) = saved.filter(|_| is_open || self.asks_design) else { return false };
        self.asks_design = false;
        self.dialog.take_if(|_| is_open);
        // Also if somebody was just trying out another one.
        window::set_design(design);
        is_open
    }

    /// Asks for a design as soon as there is a page behind the question. If something else has come up, it is left for next time.
    fn ask_design(&mut self, has_chosen: bool) {
        self.asks_design &= !has_chosen;
        if !self.asks_design || self.loading.is_some() {
            return;
        }
        let is_busy = self.dialog.is_some() || self.front.is_some() || self.work.is_some();
        if is_busy || self.has_page() {
            self.asks_design = false;
        }
        if !is_busy && self.has_page() {
            self.dialog = Some(Dialog::Design);
        }
    }

    /// Another window may have changed the design, or somebody is trying one out.
    fn follow_design(&mut self) {
        let design = window::design();
        if self.common.config.design != design {
            self.common.config.design = design;
            if let Some(Front::Show(show)) = &mut self.front {
                show.follow_design(design);
            }
        }
    }

    /// Tells about a new version while nothing else is going on. Whoever looks at pictures is left alone.
    fn look_for_news(&mut self, ui: &mut Ui) {
        if self.front.is_some() || !self.has_page() || self.loading.is_some() || self.work.is_some() || self.dialog.is_some() || self.toast.is_some() {
            return;
        }
        if let Some(next) = *self.left_over.get_or_insert_with(Next::left_over) {
            return self.offer(ui, next.reminder(), PartsForm::new(next));
        }
        // This is what everything was designed with.
        if *self.offers_font.get_or_insert_with(typeface::is_to_be_offered) {
            let text = trf!("Pretendard 글꼴을 받으면 더 보기 좋습니다 ({})", "Get the Pretendard font for a better look ({})", update::font_size());
            return self.offer(ui, text, PartsForm::font());
        }
        if !std::mem::replace(&mut self.has_looked, true) && update::is_due(&self.common.config) {
            self.news = Some(Task::start(self.common.waker, update::look));
        }
        let Some(found) = self.news.as_ref().and_then(Task::poll) else { return };
        self.news = None;
        // Nobody has asked, so nobody hears about what goes wrong. It is tried again with the next window then.
        let Ok(Ok(found)) = found else { return };
        update::is_done();
        if let Some(release) = found {
            let text = trf!("도봉집 {} 버전이 나왔습니다", "DobongZip {} is available", release.version);
            self.say(ui, text, Some((tr("보기", "View").into(), Go::Ask(Dialog::Update(UpdateForm::found(release))))));
            // It comes only once a day, so there is time to read it.
            if let Some(toast) = &mut self.toast {
                toast.until += 13.0;
            }
        }
    }

    /// Shows password prompts and takes over the archive once it is open.
    fn opening_frame(&mut self, ui: &mut Ui) {
        let Some(Loading { what: Coming::Archive(opening), .. }) = &mut self.loading else { return };
        let Some(result) = opening.frame(ui) else { return };
        let path = opening.path.clone();
        let Loading { arrival, .. } = self.loading.take().unwrap();
        ui.s.animating = true;
        match result {
            Ok(opened) => {
                if arrival.inside.is_none() {
                    config::add_recent(&path);
                }
                let bundle = Bundle::new(opened, arrival.code_page, arrival.inside.clone());
                self.loaded(ui, Place::Archive(Rc::new(bundle)), arrival);
            }
            Err(Error::Cancelled) => self.give_up(ui),
            Err(e) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                self.fail(tr("열지 못했습니다", "Could not open it"), &format!("{name}\n{e}"));
            }
        }
    }

    /// The same for a text or a PDF file, which only ever lies above another page.
    fn paper_frame(&mut self, ui: &mut Ui) {
        let Some(Loading { what: Coming::Paper(paper), .. }) = &mut self.loading else { return };
        let Some(result) = paper.frame(ui) else { return };
        let (path, is_inside) = (paper.path.clone(), paper.is_inside);
        let Loading { arrival, .. } = self.loading.take().unwrap();
        ui.s.animating = true;
        let begin = match arrival.then {
            Some(Go::Look { begin, .. } | Go::Read(begin)) => begin,
            _ => Begin::Resume,
        };
        match result {
            Ok(reading) => {
                if !is_inside {
                    config::add_recent(&path);
                }
                match reading {
                    Reading::Pictures(album) => self.look(ui, album, begin),
                    Reading::Text(volume) => self.read(ui, &path, volume, begin),
                }
            }
            Err(Error::Cancelled) => self.give_up(ui),
            Err(e) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                self.fail(tr("열지 못했습니다", "Could not open it"), &format!("{name}\n{e}"));
            }
        }
    }

    /// The user does not want to wait or does not know the password.
    fn give_up(&mut self, ui: &mut Ui) {
        self.loading = None;
        // The window was opened for exactly this.
        ui.s.close |= !self.has_page() && self.front.is_none();
        ui.s.animating = true;
    }

    // ---- the viewer ----

    fn look(&mut self, ui: &mut Ui, album: Album, begin: Begin) {
        if album.entries.is_empty() {
            return;
        }
        if let Origin::Folder(folder) = &album.origin {
            config::add_recent(folder);
        }
        self.common.config = Config::load();
        let (is_first, came_full) = (self.front.is_none(), self.front.as_ref().is_some_and(Front::came_full));
        let manner = match self.front.take() {
            Some(Front::Show(finished)) if is_volume(begin) => {
                self.flight = None;
                self.stale |= finished.changed;
                Some(finished.into_manner(ui))
            }
            other => {
                self.front = other;
                self.make_way(is_volume(begin));
                None
            }
        };
        let config = &self.common.config;
        let mut show = Box::new(Show::new(album, begin, manner, config, self.common.waker));
        show.came_full |= came_full;
        if is_first {
            let size = if show.album.is_book { config.comic_window } else { size_for(&show.album.origin, config) };
            show.came_full |= make_room(ui, size);
        }
        if let Some(shelf) = &mut self.shelf {
            let node = shelf.node_of(&show.album, show.current());
            if let Some(preview) = node.and_then(|n| shelf.preview_of(n)) {
                show.start_with(preview);
            }
        }
        self.put_in_front(ui, Front::Show(show));
    }

    /// Opens a book with text.
    fn read(&mut self, ui: &mut Ui, path: &Path, volume: Volume, begin: Begin) {
        self.common.config = Config::load();
        let (is_first, came_full) = (self.front.is_none(), self.front.as_ref().is_some_and(Front::came_full));
        let before = match &self.front {
            Some(Front::Reader(reader)) if is_volume(begin) => Some(&**reader),
            _ => None,
        };
        let mut reader = Box::new(Reader::new(path, volume, begin, before, &self.common.config, self.common.waker));
        reader.came_full |= came_full;
        self.make_way(is_volume(begin));
        if is_first {
            reader.came_full |= make_room(ui, self.common.config.book_window);
        }
        self.put_in_front(ui, Front::Reader(reader));
    }

    /// Plays films. The window stays as large as it is.
    fn watch(&mut self, ui: &mut Ui, films: Films, at: usize) {
        self.common.config = Config::load();
        let came_full = self.front.as_ref().is_some_and(Front::came_full);
        self.make_way(false);
        let mut player = Box::new(Player::new(films, at, &self.common.config, self.common.waker));
        player.came_full = came_full;
        self.put_in_front(ui, Front::Player(player));
    }

    fn put_in_front(&mut self, ui: &mut Ui, front: Front) {
        self.front = Some(front);
        self.left_at = None;
        self.toast = None;
        self.ground = None;
        ui.s.focus = None;
        ui.s.animating = true;
    }

    /// Goes on with the pictures or the text of another place while the viewer stays open.
    fn next_volume(&mut self, ui: &mut Ui, place: Place, begin: Begin) {
        let next = match &place {
            Place::Archive(bundle) if bundle.book.is_some() => open_book(bundle),
            _ => Ok(Reading::Pictures(Album::all(&place, &self.common.config))),
        };
        let next = match next {
            Err(why) => return self.fail(tr("책을 열지 못했습니다", "Could not open the book"), why),
            Ok(next) => next,
        };
        if let (Some(Front::Show(show)), Reading::Pictures(album)) = (&mut self.front, &next) {
            if album.entries.is_empty() {
                return show.say(ui, tr("볼 수 있는 사진이 없습니다", "There are no pictures to show"));
            }
        }
        let path = place.path().to_path_buf();
        // Where there was no page below, there still is none.
        if self.has_page() {
            self.arrive(ui, Spot { place: Some(place), ..Default::default() });
        }
        match next {
            Reading::Pictures(album) => self.look(ui, album, begin),
            Reading::Text(volume) => self.read(ui, &path, volume, begin),
        }
    }

    /// Closes the viewer at once, because something else takes its place.
    fn drop_front(&mut self) {
        if let Some(mut front) = self.front.take() {
            front.remember();
            self.stale |= front.has_changed();
        }
        self.flight = None;
        self.passing = false;
    }

    /// The same, for something that comes into the viewer next.
    fn make_way(&mut self, is_volume: bool) {
        let (goes_on, passing) = (is_volume && self.front.is_some(), self.passing);
        self.drop_front();
        if goes_on {
            self.passing = passing;
        } else {
            // Straight from Explorer there is no page that it could come out of.
            self.flight = self.has_page().then_some((None, true));
        }
    }

    fn leave_viewer(&mut self, ui: &mut Ui, leave: Leave) {
        let leave = match leave {
            Leave::Window if !self.closes_viewer_only() => return ui.s.close = true,
            Leave::Window => Leave::Back,
            leave => leave,
        };
        if leave == Leave::Settings {
            let tab = match &self.front {
                Some(Front::Reader(_)) => Tab::Books,
                Some(Front::Player(_)) => Tab::Videos,
                Some(Front::Show(show)) if show.is_book() => Tab::Comics,
                _ => Tab::Viewer,
            };
            return self.dialog = Some(Dialog::settings(tab));
        }
        if leave == Leave::Convert {
            return self.convert_shown(ui);
        }
        if let Leave::Elsewhere(node) = leave {
            let place = self.shelf.as_ref().map(|s| s.place.clone());
            let node = self.film_in_list().filter(|own| *own == node);
            self.leave_viewer(ui, Leave::Back);
            match (place, node) {
                (Some(Place::Archive(bundle)), Some(node)) => self.fetch(ui, &bundle, vec![node], Then::Document),
                (Some(Place::Archive(_)), None) => self.fail(tr("꺼내지 못했습니다", "Could not take it out"), &Error::Changed.to_string()),
                _ => {}
            }
            return;
        }
        if let Leave::Volume { path, forward } = leave {
            let begin = if forward { Begin::First } else { Begin::Last };
            let then = Some(if is_book_file(&path) { Go::Read(begin) } else { Go::Look { nodes: Vec::new(), begin } });
            return self.open_path(ui, path, Arrival { how: How::Replace, then, ..Default::default() });
        }
        if let Some(front) = &mut self.front {
            front.remember();
        }
        if std::mem::take(&mut self.passing) && leave == Leave::Back {
            if self.before.is_empty() {
                ui.s.close = true;
                return;
            }
            let read = self.shelf.as_ref().map(|s| s.place.path().to_path_buf());
            self.travel(ui, true);
            if let (Some(shelf), Some(read)) = (&mut self.shelf, read) {
                // Maybe not the volume that was opened, but one that came after it.
                if read.parent() == Some(shelf.place.path()) {
                    shelf.point_out(&[read.file_name().unwrap_or_default().to_string_lossy().into_owned()]);
                }
                shelf.appear_at_once();
            }
            return self.close_viewer(ui);
        }
        if let Some(paper) = self.front.as_ref().and_then(Front::paper).map(Path::to_path_buf) {
            let name = paper.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let folder = paper.parent().unwrap_or(Path::new(".")).to_path_buf();
            if let Some(shelf) = self.shelf.as_mut().filter(|s| s.place.path() == folder) {
                // Maybe not the volume that was opened, but one that came after it.
                shelf.point_out(&[name]);
            } else if leave == Leave::Overview {
                // Comes back here once the folder is there.
                let memory = Memory { selected: vec![name], find: true, ..Default::default() };
                return self.open_path(ui, folder, Arrival { memory, then: Some(Go::CloseViewer), ..Default::default() });
            }
        }
        let (album, film) = match &self.front {
            Some(Front::Show(show)) => (Some((&show.album, show.current())), None),
            Some(Front::Player(_)) => (None, self.film_in_list()),
            Some(Front::Reader(_)) => (None, None),
            None => return,
        };
        let shelf = self.shelf.as_ref();
        let node = shelf.and_then(|shelf| film.or_else(|| album.and_then(|(album, picture)| shelf.node_of(album, picture))));
        if let Some(node) = node {
            // Go to where the picture is, so that it can shrink back into its thumbnail.
            let shelf = self.shelf.as_ref().unwrap();
            if shelf.content.position(node).is_none() {
                let place = shelf.place.clone();
                let folder = place.tree().get(node).parent;
                self.visit(ui, Spot { place: Some(place), folder, memory: Memory::default() });
            }
            let shelf = self.shelf.as_mut().unwrap();
            shelf.appear_at_once();
            shelf.reveal(node);
            if leave == Leave::Overview && film.is_none() {
                shelf.show_pictures();
            }
        } else if let (Leave::Overview, Some(Origin::Folder(folder))) = (leave, album.map(|(album, _)| &album.origin)) {
            // Comes back here once the folder is there.
            let memory = Memory { gallery: Some(true), ..Default::default() };
            let arrival = Arrival { memory, then: Some(Go::CloseViewer), ..Default::default() };
            return self.open_path(ui, folder.clone(), arrival);
        } else if !self.has_page() {
            ui.s.close = true;
            return;
        }
        self.close_viewer(ui);
    }

    /// Asks what the picture in the viewer is to become. The viewer stays where it is.
    fn convert_shown(&mut self, ui: &mut Ui) {
        let Some(Front::Show(show)) = &mut self.front else { return };
        let Some(mut input) = show.to_convert() else { return };
        let mut moving = None;
        match &mut input {
            ConvertInput::File(path) if dz_engine::names::extension(&path.to_string_lossy()) == "gif" => {
                if self.work.is_some() {
                    // What the window itself says is hidden behind the pictures.
                    return show.say(ui, tr("하던 작업이 끝나면 다시 해 주세요", "Please try again when the current task is done"));
                }
                let paths = vec![path.clone()];
                return self.perform(ui, Go::ConvertCheckGif(paths));
            }
            ConvertInput::File(_) => {}
            ConvertInput::Stored { folder, id, name, .. } => {
                // An archive that was found in another one lies in a temporary folder, which is gone soon.
                let shown = self.shelf.as_ref().and_then(|shelf| if let Place::Archive(bundle) = &shelf.place { Some(bundle) } else { None });
                if let Some(bundle) = shown.filter(|bundle| bundle.info.path == show.album.origin.path()) {
                    *folder = bundle.home();
                    let is_gif = dz_engine::names::extension(name) == "gif";
                    moving = bundle.media(*id, self.common.config.video_room()).filter(|_| is_gif);
                }
            }
        }
        if let Some(source) = moving {
            if self.work.is_some() {
                return show.say(ui, tr("하던 작업이 끝나면 다시 해 주세요", "Please try again when the current task is done"));
            }
            return self.check_packed(ui, vec![input], vec![source]);
        }
        self.dialog = Some(Dialog::Convert(Box::new(ConvertForm::of(vec![input]))));
    }

    /// The film that is running, as an entry of the list below. The list may have been read anew since it began.
    fn film_in_list(&self) -> Option<u32> {
        let (Some(Front::Player(player)), Some(shelf)) = (&self.front, &self.shelf) else { return None };
        player.node().filter(|node| is_called(&shelf.content.tree, *node, &player.title()))
    }

    fn close_viewer(&mut self, ui: &mut Ui) {
        if let Some(shelf) = &mut self.shelf {
            shelf.look_up_progress();
        }
        if ui.s.fullscreen {
            ui.s.set_fullscreen = Some(false);
        }
        if ui.s.topmost {
            ui.s.set_topmost = Some(false);
        }
        ui.s.lend = Some(false);
        self.flight = Some((None, false));
        self.left_at = Some(ui.s.time);
        ui.s.animating = true;
    }

    /// Escape closes the viewer, but on the page below it takes back what is chosen and then closes the window. Whoever presses it several
    /// times in a row wants to get out of the viewer, also where that is gone at once instead of taking a moment. The same goes for Ctrl+W
    /// and the ✕ of the window if they only close the viewer.
    fn heed_escape(&mut self, ui: &mut Ui) {
        let now = ui.s.time;
        self.left_at = self.left_at.filter(|left| now - left < SECONDS);
        if self.left_at.is_none() {
            return;
        }
        let viewer_only = self.common.config.close_viewer_only;
        let clicked = viewer_only && std::mem::take(&mut ui.s.close_clicked);
        let keys = &mut ui.s.input.keys;
        let count = keys.len();
        keys.retain(|key| key.code != VK_ESCAPE.0 && !(viewer_only && key.code == VK_W.0 && key.ctrl && !key.alt));
        if keys.len() < count || clicked {
            self.left_at = Some(now);
        }
    }

    /// How much of the viewer is there, from 0 to 1.
    fn advance_flight(&mut self, ui: &mut Ui) -> f32 {
        let Some((start, coming)) = &mut self.flight else { return 1.0 };
        let coming = *coming;
        let start = *start.get_or_insert(ui.s.time);
        // Even then there is one more frame, because the colors of the window follow only after it.
        let passed = if ui.style.static_mode { 1.0 } else { ((ui.s.time - start) / SECONDS).clamp(0.0, 1.0) as f32 };
        let eased = 1.0 - (1.0 - passed).powi(3);
        ui.s.animating = true;
        if passed >= 1.0 {
            self.flight = None;
            if !coming {
                self.stale |= self.front.take().is_some_and(|f| f.has_changed());
                if let Some(toast) = &mut self.toast {
                    toast.until = toast.until.max(ui.s.time + 4.0);
                }
                return 0.0;
            }
        }
        if coming {
            eased
        } else {
            1.0 - eased
        }
    }

    // ---- actions ----

    fn perform(&mut self, ui: &mut Ui, go: Go) {
        let waker = self.common.waker;
        let place = self.shelf.as_ref().map(|s| s.place.clone());
        match go {
            Go::Home => self.visit(ui, Spot::default()),
            Go::Back => self.travel(ui, true),
            Go::Forward => self.travel(ui, false),
            Go::Leave if self.before.is_empty() => ui.s.close = true,
            Go::Leave => self.travel(ui, true),
            Go::Path(path) => self.open_path(ui, path, Arrival::default()),
            Go::Found(path, target) => self.open_path(ui, path, Arrival { target: Some(target), ..Default::default() }),
            Go::Place(place, folder) => self.visit(ui, Spot { place: Some(place), folder, ..Default::default() }),
            Go::Inside(folder) => self.visit(ui, Spot { place, folder, memory: Memory::default() }),
            Go::CloseViewer => self.leave_viewer(ui, Leave::Back),
            // Nobody sees the list below the viewer. It is read when that is closed.
            Go::Reload if self.front.is_some() => self.stale = true,
            Go::Reload => self.reload(ui, How::Update),
            Go::Encoding(code_page) => self.reopen(ui, code_page, false, None),
            Go::Unlock(then) => {
                if let Some(Place::Archive(bundle)) = place {
                    self.reopen(ui, bundle.code_page, true, then.map(|t| *t));
                }
            }
            Go::Ask(dialog) => {
                // Also when it comes from the settings, while the question at the lower edge is still waiting for an answer.
                if matches!(dialog, Dialog::Parts(_)) {
                    self.ask_no_more();
                }
                self.dialog = Some(dialog);
            }
            Go::Say(text) => self.say(ui, text, None),

            Go::Look { nodes, begin } => {
                let Some(place) = place else { return };
                let album = if nodes.is_empty() { Album::all(&place, &self.common.config) } else { Album::of(&place, &nodes) };
                if album.entries.is_empty() {
                    return self.say(ui, tr("볼 수 있는 사진이 없습니다", "There are no pictures to show"), None);
                }
                if matches!(&place, Place::Archive(bundle) if bundle.is_locked()) {
                    return self.perform(ui, Go::Unlock(Some(Box::new(Go::Look { nodes, begin }))));
                }
                self.look(ui, album, begin);
            }
            Go::Watch { nodes, at } => {
                let Some(place) = place else { return };
                if !media::is_there() {
                    return self.fail(tr("열지 못했습니다", "Could not open it"), NO_FILMS.get());
                }
                let Some((nodes, at)) = films_among(place.tree(), &nodes, at) else {
                    return self.say(ui, tr("재생할 수 있는 동영상이나 음악이 없습니다", "There are no videos or music to play"), None);
                };
                if matches!(&place, Place::Archive(bundle) if bundle.is_locked()) {
                    return self.perform(ui, Go::Unlock(Some(Box::new(Go::Watch { nodes, at }))));
                }
                self.watch(ui, Films::of(&place, &nodes), at);
            }
            Go::Read(begin) => {
                let Some(Place::Archive(bundle)) = place else { return };
                if bundle.is_locked() {
                    return self.perform(ui, Go::Unlock(Some(Box::new(Go::Read(begin)))));
                }
                match open_book(&bundle) {
                    Ok(Reading::Pictures(album)) => self.look(ui, album, begin),
                    Ok(Reading::Text(volume)) => self.read(ui, &bundle.info.path, volume, begin),
                    Err(why) => self.fail(tr("책을 열지 못했습니다", "Could not open the book"), why),
                }
            }

            Go::Fetch(nodes, then) => match place {
                Some(Place::Archive(bundle)) if bundle.is_locked() => {
                    self.perform(ui, Go::Unlock(Some(Box::new(Go::Fetch(nodes, then)))));
                }
                Some(Place::Archive(bundle)) => self.fetch(ui, &bundle, nodes, then),
                _ => {}
            },
            Go::Drag(nodes) => self.drag(ui, nodes),
            Go::Add(_) | Go::AddPicture(..) | Go::Remove(_) | Go::Rename(..) => self.change(ui, go),

            Go::Jobs(requests) => {
                let notify = self.listen();
                ui.later(move |_| jobview::open(requests, waker.owner(), Some(notify)));
            }
            Go::Compress(sources) => self.dialog = Some(Dialog::Compress(Box::new(CompressForm::new(sources)))),
            Go::ConvertMedia(paths, kind) => {
                // It gets a window of its own, and those are only opened after the frame.
                let (config, notify) = (self.common.config.clone(), self.listen());
                self.common.ask_outside(ui, move |hwnd| {
                    let over = (!hwnd.0.is_null()).then_some(hwnd.0 as isize);
                    let failed = convertform::open_media_convert(paths, kind, over, Some(notify), &config).err()?;
                    Some(Go::Ask(Dialog::notice(tr("변환하지 못했습니다", "Could not convert"), &failed)))
                });
            }
            Go::ConcatVideos(paths) => {
                // Like the window that converts them. It writes nothing down, so there is nothing to keep secret.
                let (config, notify) = (self.common.config.clone(), self.listen());
                ui.later(move |hwnd| concatform::launch(paths, (!hwnd.0.is_null()).then_some(hwnd.0 as isize), Some(notify), &config));
            }
            Go::ConvertCheckGif(paths) => {
                if self.is_busy(ui) {
                    return;
                }
                let own = paths.clone();
                let task = Task::start(waker, move || convert::are_animated_gifs(&own));
                self.work(ui, tr("파일을 확인하는 중", "Checking files"), Arc::default(), Doing::CheckGif(task, Gifs::Files(paths)));
            }
            Go::ConvertEntries(nodes, kind) => {
                let Some(place @ Place::Archive(bundle)) = &place else { return };
                if bundle.is_locked() {
                    return self.perform(ui, Go::Unlock(Some(Box::new(Go::ConvertEntries(nodes, kind)))));
                }
                let limit = self.common.config.video_room();
                let sources = || -> Vec<MediaSource> { nodes.iter().filter_map(|node| bundle.media(place.picture_id(*node)?, limit)).collect() };
                if kind != ConvertKind::Photo {
                    let sources = sources();
                    if !sources.is_empty() {
                        self.convert_media(ui, sources, kind);
                    }
                    return;
                }
                let folder = bundle.home();
                let picture = |node: &u32| {
                    let (id, name) = (place.picture_id(*node)?, place.tree().get(*node).name.clone());
                    Some(ConvertInput::Stored { store: bundle.store.clone(), id, name, folder: folder.clone() })
                };
                let pictures: Vec<ConvertInput> = nodes.iter().filter_map(picture).collect();
                if pictures.is_empty() {
                    return;
                }
                // Only GIF files may turn out to be films.
                if nodes.iter().all(|node| dz_engine::names::extension(&place.tree().get(*node).name) == "gif") {
                    if !self.is_busy(ui) {
                        let sources = sources();
                        self.check_packed(ui, pictures, sources);
                    }
                } else {
                    self.dialog = Some(Dialog::Convert(Box::new(ConvertForm::of(pictures))));
                }
            }
            Go::CopyFiles(paths) => {
                let count = paths.len();
                ui.later(move |_| {
                    let _ = shell::copy_files(waker.owner(), &paths);
                });
                self.say(ui, trf!("{count}개 복사했습니다"; "Copied {}", many(count as u64, "item")), None);
            }
            Go::Recycle(paths) => {
                if self.is_busy(ui) {
                    return;
                }
                let (count, alive) = (paths.len(), StayAlive::new());
                let task = Task::start(waker, move || {
                    let _alive = alive;
                    recycle::recycle(&paths, waker.owner())
                });
                self.work(ui, tr("휴지통으로 보내는 중", "Moving to the Recycle Bin"), Arc::default(), Doing::Recycle(task, count));
            }
            Go::Launch(path) => self.launching.push(Task::start(waker, move || match shell::open(&path) {
                Err(e) if e.code() != ERROR_CANCELLED.to_hresult() => {
                    Some(format!("{}\n{}", path.file_name().unwrap_or_default().to_string_lossy(), e.message()))
                }
                _ => None,
            })),
            Go::Private(path) => {
                // Another process, because this one goes on writing down what it opens.
                let started = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg(start::PRIVATE).arg(path).spawn());
                if let Err(e) = started {
                    self.fail(tr("열지 못했습니다", "Could not open it"), &os_message(&e));
                }
            }
            Go::Reveal(path) => shell::show_in_explorer(&path),
            Go::PickFile => self.common.ask_outside(ui, |hwnd| shell::pick_files(hwnd, tr("열기", "Open"), true, None).pop().map(Go::Path)),
            Go::PickAdditions => self.common.ask_outside(ui, |hwnd| {
                let files = shell::pick_files(hwnd, tr("압축파일에 넣을 파일 고르기", "Choose files to add to the archive"), false, None);
                (!files.is_empty()).then_some(Go::Add(files))
            }),
            Go::PickSources { folder } => self.common.ask_outside(ui, move |hwnd| {
                let sources: Vec<PathBuf> = if folder {
                    shell::pick_folder(hwnd, tr("압축할 폴더 고르기", "Choose a folder to compress"), None).into_iter().collect()
                } else {
                    shell::pick_files(hwnd, tr("압축할 파일 고르기", "Choose files to compress"), false, None)
                };
                (!sources.is_empty()).then_some(Go::Compress(sources))
            }),
        }
    }

    /// Asks what films, music or animated pictures out of an archive are to become. That gets a window of its own, which is only opened after the
    /// frame.
    fn convert_media(&mut self, ui: &mut Ui, sources: Vec<MediaSource>, kind: ConvertKind) {
        let kind = match kind {
            ConvertKind::Audio => FormKind::Audio,
            ConvertKind::AnimatedGif => FormKind::AnimatedGif,
            ConvertKind::Video | ConvertKind::Photo => FormKind::Video,
        };
        let (config, notify) = (self.common.config.clone(), self.listen());
        self.common.ask_outside(ui, move |hwnd| {
            mediaform::launch(sources, kind, None, None, (!hwnd.0.is_null()).then_some(hwnd.0 as isize), Some(notify), &config);
            None
        });
    }

    /// Finds out whether any of these GIF files in an archive moves.
    fn check_packed(&mut self, ui: &Ui, pictures: Vec<ConvertInput>, sources: Vec<MediaSource>) {
        /// Whoever has chosen thousands of them does not want to wait for an answer.
        const FEW: usize = 32;
        let progress = Arc::<Progress>::default();
        let (own, first) = (progress.clone(), pictures.iter().take(FEW).filter_map(stored).collect::<Vec<_>>());
        let task = Task::start(self.common.waker, move || first.iter().any(|(store, id)| is_moving(store, *id, &own.control)));
        self.work(ui, tr("파일을 확인하는 중", "Checking files"), progress, Doing::CheckGif(task, Gifs::Packed(pictures, sources)));
    }

    /// What a job in another window tells this one with, see [`App::reported`]. Only what comes out of that job is selected from now on.
    fn listen(&mut self) -> Notify {
        self.produced.clear();
        let (reports, waker) = (self.reports.0.clone(), self.common.waker);
        Box::new(move |report: &Report| {
            let _ = reports.send(report.clone());
            waker.wake();
        })
    }

    fn work(&mut self, ui: &Ui, label: &'static str, progress: Arc<Progress>, doing: Doing) {
        self.toast = None;
        self.work = Some(Work { label, progress, doing, since: ui.s.time });
    }

    /// Only one thing at a time; says so if there is something already.
    fn is_busy(&mut self, ui: &mut Ui) -> bool {
        let busy = self.work.is_some();
        if busy {
            self.say(ui, tr("하던 작업이 끝나면 다시 해 주세요", "Please try again when the current task is done"), None);
        }
        busy
    }

    fn fetch(&mut self, ui: &mut Ui, bundle: &Rc<Bundle>, nodes: Vec<u32>, then: Then) {
        if self.is_busy(ui) {
            return;
        }
        let waker = self.common.waker;
        // A program may need the files around it.
        let whole = then == Then::Program;
        let base = if whole { 0 } else { bundle.tree.common_folder(&nodes) };
        let selection = (!whole).then(|| bundle.selection(&nodes, base));
        let (info, tree, password) = (bundle.info.clone(), bundle.tree.clone(), bundle.password.clone());
        let (progress, alive) = (Arc::<Progress>::default(), StayAlive::new());
        let own = progress.clone();
        let task = Task::start(waker, move || {
            let _alive = alive;
            let session = Session::new().map_err(|e| Error::io(tr("임시 폴더를 만들지", "create a temporary folder"), &portable::temp(), &e))?;
            let (mut paths, missing) = pull(&info, &tree, password, selection, &session.root, &nodes, base, &own)?;
            match then {
                Then::Archive | Then::Paper => {
                    let member = nodes.first().map(|id| tree.path(*id)).unwrap_or_default();
                    return Ok(Fetched { inner: Some((session, paths.remove(0), member)), missing: Vec::new() });
                }
                Then::Clipboard => {
                    shell::copy_files(waker.owner(), &paths).map_err(|e| Error::Other(trf!("복사하지 못했습니다. {}", "Could not copy. {}", e.message())))?;
                    session.keep();
                    return Ok(Fetched { inner: None, missing });
                }
                Then::Document | Then::Program => launch(session, &paths[0], then == Then::Document)?,
            }
            Ok(Fetched { inner: None, missing: Vec::new() })
        });
        self.work(ui, tr("꺼내는 중", "Taking files out"), progress, Doing::Fetch(task, then));
    }

    fn drag(&mut self, ui: &mut Ui, nodes: Vec<u32>) {
        match self.shelf.as_ref().map(|s| s.place.clone()) {
            Some(Place::Folder(folder)) => {
                let paths = folder.paths(&nodes);
                self.outgoing = Some(Outgoing { paths, prepare: None, may_move: true });
                self.stale = true;
            }
            Some(Place::Archive(bundle)) if bundle.is_locked() => self.perform(ui, Go::Unlock(None)),
            Some(Place::Archive(bundle)) => {
                if self.is_busy(ui) {
                    return;
                }
                let Ok(session) = Session::new() else { return };
                let base = bundle.tree.common_folder(&nodes);
                let paths = bundle.likely_outputs(&session.root, &nodes, base);
                let (info, tree, password, selection) =
                    (bundle.info.clone(), bundle.tree.clone(), bundle.password.clone(), bundle.selection(&nodes, base));
                let (progress, ending) = (Arc::<Progress>::default(), Arc::<Ending>::default());
                self.work(ui, tr("꺼내는 중", "Taking files out"), progress.clone(), Doing::Drag(ending.clone()));
                let done = Over(ending, self.common.waker);
                let prepare: Prepare = Box::new(move || {
                    let done = done;
                    let (paths, trouble) = match pull(&info, &tree, password, Some(selection), &session.root, &nodes, base, &progress) {
                        Ok((paths, missing)) => {
                            // The target may read the files long after the drop.
                            session.keep();
                            (Some(paths), tell_missing(&missing))
                        }
                        Err(Error::Cancelled) => (None, None),
                        Err(e) => {
                            done.0.has_changed.store(e == Error::Changed, Ordering::Relaxed);
                            (None, Some(e.to_string()))
                        }
                    };
                    *lock(&done.0.trouble) = trouble;
                    paths
                });
                self.outgoing = Some(Outgoing { paths, prepare: Some(prepare), may_move: false });
            }
            None => {}
        }
    }

    /// Adds files or a picture to the archive, removes entries, or gives one of them another name.
    fn change(&mut self, ui: &mut Ui, go: Go) {
        let Some(shelf) = &self.shelf else { return };
        let Place::Archive(bundle) = shelf.place.clone() else { return };
        let folder = bundle.tree.path(shelf.content.folder);
        if !bundle.can_change() {
            let why = tr("ZIP과 7z 파일에만 넣거나 뺄 수 있습니다.\n나뉜 파일과 다른 압축파일 안에 든 파일도 바꿀 수 없습니다.", "Only ZIP and 7z files can be changed.\nSplit archives and archives inside other archives cannot be changed either.");
            return self.fail(tr("바꿀 수 없는 압축파일입니다", "This archive cannot be changed"), why);
        }
        // Nobody types a password only to hear that afterwards.
        if self.is_busy(ui) {
            return;
        }
        if bundle.is_locked() {
            // New files must get the same password as the others.
            return self.perform(ui, Go::Unlock(Some(Box::new(go))));
        }
        if let Some(shelf) = &mut self.shelf {
            shelf.release();
        }
        let (mut gone, mut add, mut picture, mut new_name) = (HashSet::new(), Vec::new(), None, None);
        let adding = |count: usize| (tr("넣는 중", "Adding"), trf!("{count}개 넣었습니다"; "Added {}", many(count as u64, "item")));
        let (label, done) = match go {
            Go::Remove(nodes) => {
                gone = bundle.selection(&nodes, 0).indices;
                (tr("빼는 중", "Removing"), trf!("{}개 삭제했습니다", nodes.len(); "Deleted {}", many(nodes.len() as u64, "item")))
            }
            Go::Add(files) => {
                add = files;
                adding(add.len())
            }
            Go::AddPicture(name, contents) => {
                // It needs a file until it is in there, but not any sooner than now.
                picture = Some((name, contents, Session::new()));
                adding(1)
            }
            Go::Rename(entry, name) => {
                new_name = Some((entry, name));
                (tr("이름 바꾸는 중", "Renaming"), tr("이름을 바꿨습니다", "Renamed").to_string())
            }
            _ => return,
        };
        self.renamed = new_name.as_ref().and_then(|(entry, name)| renamed_target(&bundle.info, entry, name));
        let (progress, alive) = (Arc::<Progress>::default(), StayAlive::new());
        let (own, info, password, leave_out) = (progress.clone(), bundle.info.clone(), bundle.password.clone(), left_out(&self.common.config));
        let control = progress.control.clone();
        let unfinished = Unfinished::new(move || control.cancel());
        let task = Task::start(self.common.waker, move || {
            // The file of the picture goes away when this is over, whatever comes of it, and before anybody hears of it.
            let (_alive, _unfinished, picture, mut lent) = (alive, unfinished, picture, None);
            let archive = Archive::reopen(&info, password, &own.control)?;
            if let Some((entry, name)) = new_name {
                return rename(archive, &entry, &name, &own).map(|()| Modified::default());
            }
            if let Some((name, contents, session)) = picture {
                let session = lent.insert(session.map_err(|e| Error::io(tr("임시 폴더를 만들지", "create a temporary folder"), &portable::temp(), &e))?);
                // Half of the pictures in the web have the same name, and nobody has chosen a file to be replaced.
                let path = session.root.join(free_name_in(&archive.info, &folder, &name)?);
                if own.control.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                std::fs::write(&path, &*contents).map_err(|e| Error::io(tr("임시 파일을 쓰지", "write a temporary file"), &path, &e))?;
                add.push(path);
            }
            modify(archive, &gone, &add, &folder, &leave_out, &own)
        });
        self.work(ui, label, progress, Doing::Change(task, done));
    }

    /// Looks after the work of this window.
    fn supervise(&mut self, ui: &mut Ui) {
        let Some(work) = &self.work else { return };
        match &work.doing {
            Doing::Fetch(task, then) => {
                let Some(result) = task.poll() else { return };
                let then = *then;
                self.work = None;
                match outcome(result) {
                    Ok(Fetched { inner: Some((session, path, _)), .. }) if then == Then::Paper => {
                        let paper = Paper::start(&path, Some(session), self.common.waker);
                        self.load(ui, Coming::Paper(Box::new(paper)), Arrival::default());
                    }
                    Ok(Fetched { inner: Some((session, path, member)), .. }) => self.open_inner(ui, session, path, member),
                    Ok(Fetched { missing, .. }) if then == Then::Clipboard => match tell_missing(&missing) {
                        Some(text) => self.fail(tr("나머지만 복사했습니다", "Copied only the rest"), &text),
                        None => self.say(ui, tr("복사했습니다. 원하는 곳에 붙여 넣으세요", "Copied. Paste it wherever you like"), None),
                    },
                    Ok(_) | Err(Error::Cancelled) => {}
                    Err(e) => {
                        self.fail(tr("꺼내지 못했습니다", "Could not take it out"), &e.to_string());
                        if e == Error::Changed {
                            // The list is that of a file that is not there any more.
                            self.renew(ui);
                        }
                    }
                }
            }
            Doing::Change(task, done) => {
                let Some(result) = task.poll() else { return };
                let (result, done, progress) = (outcome(result), done.clone(), work.progress.clone());
                self.work = None;
                let renamed = self.renamed.take().filter(|_| result.is_ok());
                match trouble_with(&result, &progress) {
                    Some((title, text)) => self.fail(title, &text),
                    None if result.is_ok() => self.say(ui, done, None),
                    None => {}
                }
                self.renew(ui);
                // Unless something else goes first.
                if let (Some(target), false, Some(loading)) = (renamed, self.outdated, &mut self.loading) {
                    loading.arrival.target = Some(target);
                }
            }
            Doing::Recycle(task, count) => {
                let Some(result) = task.poll() else { return };
                let count = *count;
                self.work = None;
                match outcome(result) {
                    Ok(()) => self.say(ui, trf!("{count}개를 휴지통으로 보냈습니다"; "Moved {} to the Recycle Bin", many(count as u64, "item")), None),
                    Err(Error::Cancelled) => {}
                    Err(e) => self.fail(tr("삭제하지 못했습니다", "Could not delete"), &e.to_string()),
                }
                self.renew(ui);
            }
            Doing::Drag(ending) => {
                if ending.is_over.load(Ordering::Acquire) {
                    let (trouble, has_changed) = (lock(&ending.trouble).take(), ending.has_changed.load(Ordering::Relaxed));
                    self.work = None;
                    if let Some(text) = trouble {
                        self.fail(tr("꺼내지 못한 파일이 있습니다", "Some files could not be taken out"), &text);
                    }
                    if has_changed {
                        self.renew(ui);
                    }
                }
            }
            // Nobody has to wait for a slow disk after giving up, because nothing is changed there.
            Doing::CheckGif(..) if work.progress.control.is_cancelled() => self.work = None,
            // The question does not take the place of another one.
            Doing::CheckGif(..) if self.dialog.is_some() => {}
            Doing::CheckGif(task, _) => {
                let Some(result) = task.poll() else { return };
                let Some(Work { doing: Doing::CheckGif(_, gifs), .. }) = self.work.take() else { return };
                // If nobody could find out, they are pictures like all others.
                match (gifs, result.unwrap_or(false)) {
                    (Gifs::Files(paths), true) => self.perform(ui, Go::ConvertMedia(paths, ConvertKind::AnimatedGif)),
                    (Gifs::Files(paths), false) => self.dialog = Some(Dialog::Convert(Box::new(ConvertForm::new(paths)))),
                    (Gifs::Packed(_, sources), true) => self.convert_media(ui, sources, ConvertKind::AnimatedGif),
                    (Gifs::Packed(pictures, _), false) => self.dialog = Some(Dialog::Convert(Box::new(ConvertForm::of(pictures)))),
                }
                ui.s.animating = true;
            }
        }
    }

    /// An archive inside of the current one.
    fn open_inner(&mut self, ui: &mut Ui, session: Session, path: PathBuf, member: String) {
        let Some(Place::Archive(outer)) = self.shelf.as_ref().map(|s| s.place.clone()) else { return };
        let then = reads(&path);
        let opening = Opening::start(&path, None, outer.password.clone(), then.is_some(), self.common.waker);
        let inside = Some(Rc::new(Inside { outer, member, session: Arc::new(WindowSession::new(session)) }));
        self.load(ui, Coming::Archive(Box::new(opening)), Arrival { inside, then, ..Default::default() });
    }

    /// A job in another window has finished with one archive.
    fn reported(&mut self, ui: &mut Ui, report: Report) {
        let is_shown = |shelf: &Shelf| matches!(&shelf.place, Place::Archive(bundle) if bundle.info.path == report.archive);
        if matches!(report.result, Err(Error::Changed)) && self.front.is_none() && self.loading.is_none() && self.shelf.as_deref().is_some_and(is_shown) {
            // The other window has said so. This one still has the list from before.
            return self.reload(ui, How::Update);
        }
        let Ok(done) = &report.result else { return };
        if report.purpose == Purpose::Test {
            return;
        }
        let output = done.output.clone();
        let name = output.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let gone = report.purpose == Purpose::Extract && matches!(done.original, Original::Recycled | Original::Erased);
        if gone {
            config::forget_recent(&report.archive);
            let is_it = |s: &Spot| matches!(&s.place, Some(Place::Archive(b)) if b.info.path == report.archive);
            self.before.retain(|s| !is_it(s));
            self.after.retain(|s| !is_it(s));
        }
        match self.shelf.as_ref().map(|s| s.place.clone()) {
            Some(Place::Archive(bundle)) if gone && bundle.info.path == report.archive => {
                // The archive is history, so continue with what came out of it.
                let inside = output.is_dir();
                let folder = if inside { output } else { output.parent().unwrap_or(Path::new(".")).to_path_buf() };
                let selected = if inside { Vec::new() } else { vec![name] };
                let memory = Memory { selected, find: true, ..Default::default() };
                self.next = Some((folder, Arrival { how: How::Replace, memory, ..Default::default() }));
                ui.s.animating = true;
            }
            Some(Place::Folder(folder)) if output.parent() == Some(&folder.path) || folder.path == output => {
                self.produced.push(name);
                if self.dropped.is_some() || self.loading.as_ref().is_some_and(|l| l.arrival.how != How::Quietly) {
                    (self.outdated, self.selects_produced) = (true, true);
                } else {
                    self.selects_produced = false;
                    self.show_produced(ui, &folder.path);
                }
            }
            _ => {
                let text = match report.purpose {
                    Purpose::Create => trf!("‘{name}’ 파일을 만들었습니다", "Created ‘{name}’"),
                    Purpose::Convert => trf!("‘{name}’ 파일을 변환했습니다", "Converted ‘{name}’"),
                    _ => trf!("‘{name}’에 풀었습니다", "Extracted to ‘{name}’"),
                };
                self.say(ui, text, Some((tr("열어 보기", "Open").into(), Go::Path(output))));
            }
        }
    }

    // ---- dropping files ----

    fn zones(&self, window: Rect) -> Vec<(Zone, Rect)> {
        let area = window.inset(14.0);
        let changeable = matches!(self.shelf.as_ref().map(|s| &s.place), Some(Place::Archive(b)) if b.can_change());
        if !changeable || self.front.is_some() {
            return vec![(Zone::Open, area)];
        }
        let half = (area.w - 12.0) / 2.0;
        vec![(Zone::Add, Rect { w: half, ..area }), (Zone::Open, Rect { x: area.x + half + 12.0, w: half, ..area })]
    }

    fn take_drop(&mut self, ui: &mut Ui, dropped: Dropped, at: (f32, f32)) {
        let mut files = match dropped {
            Dropped::Files(files) => files,
            Dropped::Picture(name, contents) if self.zone_at(ui, at) == Zone::Add => return self.perform(ui, Go::AddPicture(name, contents)),
            // It is only shown, and stays in the memory.
            Dropped::Picture(name, contents) => return self.look(ui, Album::of_dropped(name, contents), Begin::At(0)),
            Dropped::Nothing(why) => return self.fail(tr("사진을 받지 못했습니다", "Could not get a picture"), &why),
        };
        if let Some(Front::Player(player)) = &mut self.front {
            match player.take(files) {
                Some(others) => files = others,
                None => return,
            }
        }
        let zone = self.zone_at(ui, at);
        let archives = files.iter().all(|f| kind_of(&f.to_string_lossy()) == Kind::Archive && !f.is_dir());
        let go = match files.as_slice() {
            [] => return,
            _ if zone == Zone::Add => Go::Add(files),
            [one] if is_ours(one, &Config::load()) => Go::Path(one.clone()),
            _ if archives => Go::Ask(Dialog::Archives(files)),
            _ => Go::Compress(files),
        };
        self.perform(ui, go);
    }

    fn zone_at(&self, ui: &Ui, at: (f32, f32)) -> Zone {
        self.zones(ui.window()).into_iter().find(|(_, rect)| rect.contains(at)).map_or(Zone::Open, |(zone, _)| zone)
    }

    fn draw_zones(&self, ui: &mut Ui) {
        let window = ui.window();
        let shown = ui.glide(id("drop"), ui.s.input.dragging as u8 as f32, 0.14);
        if shown < 0.01 {
            return;
        }
        let (c, t, style) = (ui.c, ui.t, ui.style);
        c.fill(window, 0.0, t.base.alpha(shown));
        let is_film = matches!(self.front, Some(Front::Player(_)));
        for (zone, rect) in self.zones(window) {
            let over = rect.contains(ui.s.input.mouse);
            let lit = ui.glide(id(("zone", zone as u8)), over as u8 as f32, 0.14);
            c.fill(rect, style.offer, t.tint.fade(shown * (0.35 + 0.65 * lit)));
            c.border(rect, style.offer, t.accent.fade(shown * (0.30 + 0.70 * lit)), 2.0);
            let (glyph, title, detail) = match zone {
                Zone::Add => (icon::ADD, tr("이 압축파일에 넣기", "Add to this archive"), tr("지금 보고 있는 폴더에 들어갑니다", "Goes into the folder you are looking at")),
                Zone::Open if is_film => (icon::FOLDER_OPEN, tr("열기", "Open"), tr("자막은 이 동영상에 보이고, 다른 파일은 새로 엽니다. 동영상과 자막을 함께 놓아도 됩니다", "Subtitles are shown with this video, and other files are opened. You can drop a video together with its subtitles")),
                Zone::Open => (icon::FOLDER_OPEN, tr("열기", "Open"), tr("압축파일·사진·동영상·음악·전자책·PDF·폴더는 열고, 다른 파일은 압축합니다", "Archives, pictures, videos, music, books, PDFs and folders are opened. Other files are compressed")),
            };
            let width = rect.w - 28.0;
            let height = 84.0 + c.paragraph_height(width, detail, SMALL, 18.0, 2);
            let mut rows = rect.center(width, height).moved(0.0, style.grow(6.0 * (1.0 - lit)));
            c.icon(rows.cut_top(46.0, 8.0), glyph, 34.0, t.accent.fade(shown));
            c.text(rows.cut_top(28.0, 2.0), title, TITLE, Align::Center, t.text.fade(shown));
            c.paragraph(rows, detail, SMALL, Align::Center, t.dim.fade(shown), 18.0, 2);
        }
    }

    // ---- small things on top ----

    /// Progress and messages at the lower edge. Returns the action of a message.
    fn pills(&mut self, ui: &mut Ui) -> Option<Go> {
        const H: f32 = 42.0;
        let (c, t, style, window) = (ui.c, ui.t, ui.style, ui.window());
        // The bar at the lower edge is not as high in the classic design.
        let is_low = self.has_page() && self.common.config.design == Design::Classic;
        let mut bottom = window.bottom() - if is_low { 38.0 } else { 80.0 };
        let mut go = None;
        // The folders of the start page must not be covered for as long as it takes somebody to answer. In the classic design they are at
        // the top.
        if !is_low && self.shelf.is_none() && self.toast.as_ref().is_some_and(|t| t.no.is_some()) {
            bottom -= 62.0;
        }
        let card = |bottom: f32, width: f32, shown: f32| {
            let rect = Rect::new(c.snap(window.cx() - width / 2.0), bottom - H + 10.0 * (1.0 - shown), width, H);
            style.shadow(c, rect.moved(0.0, 4.0), style.panel, 16.0, 0.26 * shown);
            c.fill(rect, style.panel, t.popup.fade(shown));
            c.border(rect, style.panel, t.popup_line.fade(shown), style.edge(c));
            rect
        };
        if let Some(work) = &self.work {
            // Short work is over before anyone could read about it.
            const PATIENCE: f64 = 0.35;
            let passed = ui.s.time - work.since;
            let done = work.progress.fraction();
            if passed < PATIENCE {
                ui.wake_in(PATIENCE - passed);
            } else if !matches!(work.doing, Doing::Drag(..)) || done > 0.0 {
                let label = if done > 0.0 { format!("{}… {}%", work.label, (done * 100.0) as u32) } else { format!("{}…", work.label) };
                let can_stop = !matches!(work.doing, Doing::Recycle(..));
                let width = c.text_width(&label, BODY.tabular()).ceil() + 62.0 + if can_stop { 58.0 } else { 0.0 };
                let rect = card(bottom, width, 1.0);
                ui.no_drag(rect);
                let mut row = Rect { x: rect.x + 16.0, w: rect.w - 24.0, ..rect };
                let spin = row.cut_left(18.0, 11.0);
                ui.spinner((spin.cx(), spin.cy()), 7.5);
                if can_stop {
                    let stop = row.cut_right(52.0, 6.0);
                    if ui.button("stop", stop.center(52.0, 28.0), None, tr("취소", "Cancel"), Look::Quiet) {
                        work.progress.control.cancel();
                    }
                }
                c.text(row, &label, BODY.tabular(), Align::Left, t.text);
                bottom -= H + 8.0;
            }
        }
        if let Some(toast) = &mut self.toast {
            let left = toast.until - ui.s.time;
            let shown = ui.glide_from(id("message"), 0.0, (left > 0.0) as u8 as f32, 0.16);
            let button = toast.action.as_ref().map_or(0.0, |(label, _)| c.text_width(label, STRONG).ceil() + 26.0);
            let gap = if button > 0.0 { 16.0 } else { 0.0 };
            let refusal = toast.no.map_or(0.0, |label| c.text_width(label, STRONG).ceil() + 26.0);
            let mut answered = false;
            let width = (c.text_width(&toast.text, BODY).ceil() + 36.0 + gap + button + refusal).min(window.w - 40.0);
            let rect = card(bottom, width, shown);
            ui.no_drag(rect);
            let mut row = Rect { x: rect.x + 18.0, w: rect.w - if button > 0.0 { 25.0 } else { 34.0 }, ..rect };
            if let Some((label, _)) = &toast.action {
                let mut place = row.cut_right(button + refusal, gap);
                if let Some(no) = toast.no {
                    answered = ui.button("toast-no", place.cut_right(refusal, 0.0).center(refusal, 29.0), None, no, Look::Quiet);
                }
                if ui.button("toast-action", place.center(button, 29.0), None, label, Look::Primary) {
                    go = toast.action.take().map(|(_, go)| go);
                }
            }
            c.text(row, &toast.text, BODY, Align::Left, t.text.fade(shown));
            if left > 0.0 && left.is_finite() {
                ui.wake_in(left);
            }
            if left <= 0.0 && shown < 0.02 || go.is_some() || answered {
                self.toast = None;
                ui.reset_motion(id("message"));
                // Something else may have waited for it to go, and where nothing moves, nobody else asks for the frame in which that comes.
                ui.s.animating = true;
            }
            if answered {
                self.ask_no_more();
            }
        }
        go
    }

    /// Something takes longer than a blink: say so and offer to stop.
    fn draw_loading(&mut self, ui: &mut Ui) {
        const PATIENCE: f64 = 0.25;
        let Some(loading) = self.loading.as_ref().filter(|l| l.arrival.how != How::Quietly) else { return };
        let fraction = match &loading.what {
            Coming::Archive(opening) if opening.is_asking() => return,
            Coming::Paper(paper) if paper.is_asking() => return,
            Coming::Archive(opening) => opening.fraction(),
            Coming::Path(_) | Coming::Paper(_) => 0.0,
        };
        let passed = ui.s.time - loading.since;
        let mut stop = ui.key(VK_ESCAPE);
        if passed < PATIENCE {
            ui.wake_in(PATIENCE - passed);
        } else {
            let (c, t, style) = (ui.c, ui.t, ui.style);
            let label = if fraction > 0.0 { trf!("여는 중… {}%", "Opening… {}%", (fraction * 100.0) as u32) } else { tr("여는 중…", "Opening…").to_string() };
            let card = ui.window().center(168.0, 142.0);
            let shown = ui.glide_from(id(("loading", loading.since.to_bits())), 0.0, 1.0, 0.15);
            c.layer(card.inset(-40.0), 0.0, shown, || {
                style.shadow(c, card.moved(0.0, 6.0), style.dialog, 22.0, 0.26);
                c.fill(card, style.dialog, t.popup);
                c.border(card, style.dialog, t.popup_line, style.edge(c));
                ui.spinner((card.cx(), card.y + 38.0), 13.0);
                c.text(Rect::new(card.x, card.y + 62.0, card.w, 22.0), &label, BODY.tabular(), Align::Center, t.dim);
                stop |= ui.button("stop-loading", Rect::new(card.cx() - 36.0, card.y + 96.0, 72.0, 32.0), None, tr("취소", "Cancel"), Look::Normal);
            });
        }
        if stop {
            self.give_up(ui);
        }
    }

    fn keep_title(&mut self, ui: &mut Ui) {
        let name = match (&self.front, &self.shelf) {
            (Some(front), _) => front.title(),
            (None, Some(shelf)) => Some(shelf.place.name()),
            (None, None) => None,
        };
        let title = window_title(name.as_deref());
        if self.title != title {
            self.title.clone_from(&title);
            ui.later(move |hwnd| window::set_title(hwnd, &title));
        }
    }
}

/// Whether something that was to come next, or that is being asked about, meant entries of a list that is another one now.
/// It does not happen then: a number in the old list could be anything in the new one.
fn is_out_of_date(old: &Place, new: &Place, then: &mut Option<Go>, dialog: &mut Option<Dialog>) -> bool {
    let (Place::Archive(old), Place::Archive(new)) = (old, new) else { return false };
    if is_same_archive(&old.info, &new.info) {
        return false;
    }
    let was_next = then.take_if(|go| go.is_about_the_list()).is_some();
    let is_about_the_list = |dialog: &mut Dialog| match dialog {
        Dialog::Confirm { go, .. } => go.as_ref().is_some_and(|go| go.is_about_the_list()),
        Dialog::Rename(_) => true,
        _ => false,
    };
    let was_asked = dialog.take_if(is_about_the_list).is_some();
    was_next || was_asked
}

/// Those of the entries that are really there and are files, and which of them to begin with. `None` if there are none.
fn films_among(tree: &Tree, nodes: &[u32], at: usize) -> Option<(Vec<u32>, usize)> {
    let is_file = |node: &u32| tree.nodes.get(*node as usize).is_some_and(|n| !n.is_dir());
    let films: Vec<u32> = nodes.iter().copied().filter(is_file).collect();
    let at = nodes.get(at).and_then(|wanted| films.iter().position(|film| film == wanted)).unwrap_or(0);
    (!films.is_empty()).then_some((films, at))
}

fn is_called(tree: &Tree, node: u32, name: &str) -> bool {
    tree.nodes.get(node as usize).is_some_and(|n| n.name == name)
}

/// Comics and books are opened to be read, not to look at the list of files in them.
fn reads(archive: &Path) -> Option<Go> {
    if is_book_file(archive) {
        return Some(Go::Read(Begin::Resume));
    }
    comic::is_comic_file(archive).then_some(Go::Look { nodes: Vec::new(), begin: Begin::Resume })
}

/// The viewer goes on with the volume after the one that is open, or before it.
fn is_volume(begin: Begin) -> bool {
    matches!(begin, Begin::First | Begin::Last)
}

/// Gives the window the size that is set for what comes into it. It may have been opened for something else than what
/// was found in the file. True if it fills the screen now.
fn make_room(ui: &mut Ui, size: WindowSize) -> bool {
    let is_full = size == WindowSize::FullScreen;
    if !is_full {
        ui.s.lend = Some(size == WindowSize::Maximized);
    }
    if is_full || ui.s.fullscreen {
        ui.s.set_fullscreen = Some(is_full);
    }
    is_full
}

/// Sets the flag when the drag is over, however it ends.
struct Over(Arc<Ending>, Waker);

impl Drop for Over {
    fn drop(&mut self) {
        self.0.is_over.store(true, Ordering::Release);
        self.1.wake();
    }
}

/// Extracts straight into a folder. Anything that goes wrong is an error, except for links that lead nowhere or not clearly: those are
/// returned with the reasons, next to where the chosen entries really are. At least one of them is there.
#[allow(clippy::too_many_arguments)]
fn pull(
    info: &Arc<ArchiveInfo>,
    tree: &Tree,
    password: Option<String>,
    selection: Option<Selection>,
    folder: &Path,
    nodes: &[u32],
    base: u32,
    progress: &Arc<Progress>,
) -> Result<(Vec<PathBuf>, Vec<Problem>)> {
    let archive = Archive::reopen(info, password, &progress.control)?;
    let options = ExtractOptions { layout: Layout::Flat, selection, ..ExtractOptions::smart(folder) };
    let done = extract(&archive, &options, progress)?;
    if let Some(p) = done.failures.first() {
        return Err(Error::Other(format!("{}\n{}", p.path, p.reason)));
    }
    let paths = outputs(tree, info, folder, nodes, base, &done.placed);
    let missing = [done.skipped, done.unsure].concat();
    if paths.is_empty() {
        return Err(Error::Other(tell_missing(&missing).unwrap_or_else(|| tr("꺼낼 수 있는 파일이 없습니다.", "There are no files that can be taken out.").into())));
    }
    Ok((paths, missing))
}

/// The first one with its reason, and how many more there are.
fn tell_missing(missing: &[Problem]) -> Option<String> {
    let first = missing.first()?;
    let more = if missing.len() > 1 { trf!("\n이런 파일이 {}개 더 있습니다.", "\nAnd {} more like it.", missing.len() - 1) } else { String::new() };
    Some(format!("{}\n{}{more}", first.path, first.reason))
}

fn outcome<T>(result: std::result::Result<Result<T>, Crashed>) -> Result<T> {
    result.unwrap_or_else(|_| Err(Error::Other(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into())))
}

/// Title and text of what has to be said about a change to an archive. Whoever has cancelled it only has to hear what could not be
/// deleted again.
fn trouble_with(result: &Result<Modified>, progress: &Progress) -> Option<(&'static str, String)> {
    const CHANGED: Text = Text("압축하는 동안 바뀐 파일이 있습니다", "Some files changed while they were being compressed");
    const LEFT: Text = Text("지우지 못한 임시 파일이 있습니다", "A temporary file could not be deleted");
    let left = tell_missing(&lock(&progress.left));
    match result {
        Ok(done) => match (tell_missing(&done.failures), tell_missing(&done.changed)) {
            (None, changed) => changed.map(|changed| (CHANGED.get(), changed)),
            (Some(failed), changed) => {
                let changed = changed.map_or(String::new(), |changed| format!("\n\n{}.\n{changed}", CHANGED.get()));
                Some((tr("일부 파일을 넣지 못했습니다", "Some files could not be added"), format!("{failed}{changed}")))
            }
        },
        Err(Error::Cancelled) => left.map(|left| (LEFT.get(), left)),
        Err(e) => {
            let (title, reason) = (tr("압축파일을 바꾸지 못했습니다", "Could not change the archive"), e.to_string());
            // The reason may begin with the same words.
            let reason = reason.strip_prefix(&format!("{title}.\n")).unwrap_or(&reason);
            let left = left.map_or(String::new(), |left| format!("\n\n{}.\n{left}", LEFT.get()));
            Some((title, format!("{reason}{left}")))
        }
    }
}

/// A change that is still going on, and what is to be known about it.
type Change = (Task<Result<Modified>>, Arc<Progress>);

/// The window goes, and with it the place where it would say what went wrong. That is what nobody has read yet, and what comes of a change
/// that is not over.
fn tell_later(unread: Vec<(String, String)>, change: Option<Change>) {
    let say = |title: &str, text: &str| {
        if !session::is_ending() {
            shell::say_alone(&format!("{title}\n\n{text}"));
        }
    };
    let alive = StayAlive::new();
    std::thread::spawn(move || {
        let _alive = alive;
        unread.iter().for_each(|(title, text)| say(title, text));
        if let Some((task, progress)) = change {
            if let Some((title, text)) = trouble_with(&outcome(task.wait()), &progress) {
                say(title, &text);
            }
        }
    });
}

fn stored(picture: &ConvertInput) -> Option<(Arc<Store>, u32)> {
    if let ConvertInput::Stored { store, id, .. } = picture { Some((store.clone(), *id)) } else { None }
}

/// The same as [`convert::is_animated_gif`] for something that is no file of its own.
fn is_moving(store: &Store, id: u32, stop: &Control) -> bool {
    const MOST: usize = 16 << 20;
    let mut wanted = 256 << 10;
    loop {
        let Some(data) = store.read_start(id, wanted, Reach::Anywhere, stop).filter(|data| data.starts_with(b"GIF8")) else { return false };
        if imageinfo::Found::read(&data).frames.is_some() {
            return true;
        }
        if data.len() < wanted || wanted >= MOST {
            return false;
        }
        wanted *= 4;
    }
}

/// Opens a file from a temporary folder, which goes away with the program that shows the file.
fn launch(session: Session, file: &Path, protect: bool) -> Result<()> {
    if protect {
        // Changes would be lost, so let the other program say that this is a copy.
        if let Ok(mut permissions) = file.metadata().map(|m| m.permissions()) {
            permissions.set_readonly(true);
            let _ = std::fs::set_permissions(file, permissions);
        }
    }
    let begun = Instant::now();
    match shell::open(file) {
        Ok(Some(running)) => {
            std::thread::spawn(move || {
                running.wait();
                // Many programs hand the file to a window that is open already and end at once.
                if begun.elapsed() < Duration::from_secs(10) {
                    session.keep();
                }
            });
        }
        Ok(None) => session.keep(),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => {}
        Err(e) => return Err(Error::Other(trf!("파일을 열지 못했습니다. {}", "Could not open the file. {}", e.message()))),
    }
    Ok(())
}

/// What the window is called with this open in it.
fn window_title(name: Option<&str>) -> String {
    let own = if config::is_private() { tr("도봉집 (기록 안 함)", "DobongZip (no history)") } else { tr("도봉집", "DobongZip") };
    name.map_or(own.to_string(), |n| format!("{n} - {own}"))
}

/// Settings, and a sign if nothing is recorded, at the right end of a title bar.
fn title_tools(ui: &mut Ui, common: &Common, row: &mut Rect, go: &mut Option<Go>) {
    let settings = row.cut_right(36.0, 10.0);
    ui.no_drag(settings);
    if ui.icon_button("settings", settings, icon::SETTINGS, tr("설정", "Settings"), true) {
        *go = Some(Go::Ask(Dialog::settings(Tab::General)));
    }
    if common.config.is_secret() {
        let sign = row.cut_right(24.0, 2.0);
        ui.no_drag(sign);
        ui.c.icon(sign, icon::EYE_OFF, 14.0, ui.t.dim);
        let tip = if config::is_private() { chrome::PRIVATE.get() } else { tr("무엇을 열었는지 기록하지 않습니다 (설정)", "What you open is not recorded (Settings)") };
        ui.tip(id("no-records"), sign, ui.is_over(sign), tip);
    }
}

/// Title bar of the classic design: [`SLIM`] high, with what is open in it, settings and the buttons of the window.
pub fn slim_title_bar(ui: &mut Ui, common: &Common, name: Option<&str>, go: &mut Option<Go>) {
    let (c, t, window) = (ui.c, ui.t, ui.window());
    ui.drag_area(Rect { h: SLIM, ..window });
    let taken = ui.caption_buttons(SLIM, true, true);
    let mut row = Rect::new(9.0, 3.0, window.w - taken - 13.0, SLIM - 6.0);
    title_tools(ui, common, &mut row, go);
    emblem(c, row.cut_left(16.0, 8.0).center(16.0, 16.0));
    c.text(row, &window_title(name), BODY, Align::Left, if ui.s.active_window { t.text } else { t.dim });
}

/// Title bar with arrows, the way to the current place, settings and the buttons of the window.
pub fn title_bar(ui: &mut Ui, common: &Common, crumbs: &[(String, Step)], go: &mut Option<Go>) {
    let (c, t, window) = (ui.c, ui.t, ui.window());
    ui.drag_area(Rect { h: BAR, ..window });
    let taken = ui.caption_buttons(BAR, true, true);
    let mut row = Rect::new(10.0, 6.0, window.w - taken - 16.0, 34.0);
    title_tools(ui, common, &mut row, go);
    if crumbs.is_empty() && !common.back && !common.forward {
        emblem(c, Rect::new(18.0, 13.0, 20.0, 20.0));
        c.text(Rect::new(47.0, 6.0, 200.0, 34.0), tr("도봉집", "DobongZip"), STRONG, Align::Left, t.text);
        return;
    }
    let arrows = [("back", icon::BACK, tr("뒤로 (Alt+←)", "Back (Alt+←)"), common.back), ("forward", icon::FORWARD, tr("앞으로 (Alt+→)", "Forward (Alt+→)"), common.forward)];
    for (key, glyph, tip, enabled) in arrows {
        let rect = row.cut_left(34.0, 1.0);
        ui.no_drag(rect);
        if ui.icon_button(key, rect, glyph, tip, enabled) {
            *go = Some(if key == "back" { Go::Back } else { Go::Forward });
        }
    }
    row.cut_left(5.0, 0.0);
    let home = row.cut_left(34.0, 0.0);
    if crumbs.is_empty() {
        emblem(c, home.center(20.0, 20.0));
        c.text(Rect { x: row.x + 4.0, ..row }, tr("도봉집", "DobongZip"), STRONG, Align::Left, t.text);
        return;
    }
    ui.no_drag(home);
    let touch = ui.touch(id("home"), home);
    let hover = ui.glide(id("home"), touch.hovered as u8 as f32, 0.14);
    c.fill(home, ui.style.tool, t.hover.fade(hover));
    emblem(c, home.center(20.0, 20.0));
    ui.tip(id("home"), home, touch.hovered, tr("처음 화면", "Home"));
    if touch.clicked {
        *go = Some(Go::Home);
    }
    crumb_row(ui, row, crumbs, go);
}

/// The way to the current place. Each step leads there.
pub fn crumb_row(ui: &mut Ui, mut row: Rect, crumbs: &[(String, Step)], go: &mut Option<Go>) {
    let (c, t) = (ui.c, ui.t);
    let Some(last) = crumbs.len().checked_sub(1) else { return };
    // As many steps as fit, counted from the end. The first one is the start page.
    const ARROW: f32 = 15.0;
    let width = |i: usize| c.text_width(&crumbs[i].0, if i == last { STRONG } else { BODY }).min(280.0).ceil() + 15.0;
    let mut first = last;
    let mut room = row.w - ARROW - width(last);
    while first > 1 {
        let more = width(first - 1) + ARROW + if first > 2 { 28.0 + ARROW } else { 0.0 };
        if room < more {
            break;
        }
        first -= 1;
        room -= width(first) + ARROW;
    }
    let arrow = |row: &mut Rect| c.icon(row.cut_left(ARROW, 0.0), icon::CHEVRON, 8.5, t.faint);
    if first > 1 {
        arrow(&mut row);
        let dots = row.cut_left(28.0, 0.0);
        ui.no_drag(dots);
        if ui.icon_button("more-crumbs", dots, icon::MORE, &crumbs[first - 1].0, true) {
            *go = Some(crumbs[first - 1].1.clone().into());
        }
    }
    for (i, (label, step)) in crumbs.iter().enumerate().skip(first) {
        arrow(&mut row);
        let rect = row.cut_left(width(i).min(row.w), 0.0);
        if i == last {
            c.text(rect.inset_xy(7.0, 0.0), label, STRONG, Align::Left, t.text);
            continue;
        }
        let id = id(("crumb", i));
        ui.no_drag(rect);
        let touch = ui.touch(id, rect);
        let hover = ui.glide(id, touch.hovered as u8 as f32, 0.14);
        c.fill(rect.inset_xy(0.0, 2.0), ui.style.item, t.hover.fade(hover));
        c.text(rect.inset_xy(7.0, 0.0), label, BODY, Align::Left, t.dim.mix(t.text, hover));
        if touch.clicked {
            *go = Some(step.clone().into());
        }
    }
}

impl View for App {
    fn frame(&mut self, ui: &mut Ui) {
        self.heed_escape(ui);
        self.receive(ui);
        // Before anything is done with a click on the question. This is asked again and again, but only until somebody has answered.
        let is_waiting = self.asks_design || matches!(self.dialog, Some(Dialog::Design));
        let is_answered = is_waiting && self.heed_answer(config::saved_design());
        if is_answered {
            ui.s.focus = None;
            ui.s.animating = true;
        }
        self.follow_design();
        self.supervise(ui);
        if self.asks_design {
            self.ask_design(config::has_saved_design());
        }
        self.look_for_news(ui);
        self.common.back = !self.before.is_empty();
        self.common.forward = !self.after.is_empty();
        let shown = self.advance_flight(ui);
        let covered = self.front.is_some() && shown >= 1.0;
        let waiting = self.loading.as_ref().is_some_and(|l| l.arrival.how != How::Quietly);
        // A click that was meant for the question does not go to what was below it.
        let modal = self.dialog.is_some() || waiting || is_answered;
        let mut go = None;

        ui.block(modal || self.front.is_some());
        if !covered {
            match (&mut self.shelf, &mut self.home) {
                (Some(shelf), _) => go = shelf.frame(ui, &mut self.common),
                (None, Some(home)) => go = home.frame(ui, &mut self.common),
                (None, None) => {
                    ui.drag_area(Rect { h: BAR, ..ui.window() });
                    let in_window = !ui.s.fullscreen;
                    ui.caption_buttons(BAR, in_window, in_window);
                }
            }
        } else if let Some(shelf) = &mut self.shelf {
            // What lies above needs the disk, the processor and the memory for itself.
            shelf.rest();
        }
        ui.block(modal);
        let below = self.has_way_back();
        let leave = match &mut self.front {
            Some(Front::Show(show)) => {
                let shelf = self.shelf.as_ref().filter(|_| shown < 1.0);
                let cell = shelf.and_then(|s| s.cell_of(s.node_of(&show.album, show.current())?));
                show.frame(ui, Flight { shown, cell }, below)
            }
            Some(Front::Reader(reader)) => reader.frame(ui, shown, below),
            Some(Front::Player(player)) => player.frame(ui, shown, below),
            None => {
                go = self.pills(ui).or(go);
                None
            }
        };
        if let Some(leave) = leave {
            self.leave_viewer(ui, leave);
        }
        // Whatever waits for an answer has nothing to do with the viewer, so then the window closes as always.
        if ui.s.close_clicked && !modal && self.closes_viewer_only() {
            ui.s.close_clicked = false;
            // It may be on its way out already.
            if !matches!(self.flight, Some((_, false))) {
                self.leave_viewer(ui, Leave::Back);
            }
        }
        ui.block(false);
        self.draw_zones(ui);
        self.draw_loading(ui);
        self.opening_frame(ui);
        self.paper_frame(ui);
        if let Some(dialog) = &mut self.dialog {
            let result = dialog.frame(ui, &mut self.common);
            if let (Dialog::Settings(_), Some(front)) = (&*dialog, &mut self.front) {
                // What is being changed can be seen right behind it.
                front.adopt(ui, &self.common.config);
            }
            if let Some(result) = result {
                if let Some(Dialog::Settings(_)) = self.dialog.take() {
                    // Records may have been cleared there.
                    if let Some(shelf) = &mut self.shelf {
                        shelf.look_ahead();
                        shelf.look_up_progress();
                    }
                    if let Some(home) = &mut self.home {
                        home.look_up_recent();
                    }
                }
                ui.s.focus = None;
                go = result;
                ui.s.animating = true;
            }
        }
        if let Some(go) = go {
            self.perform(ui, go);
            ui.s.animating = true;
        }
        self.show_unread();
        if self.front.is_none() && self.loading.is_none() && self.start.is_none() {
            // Only pictures and books fill the screen.
            if ui.s.fullscreen {
                ui.s.set_fullscreen = Some(false);
            }
            // The same goes for staying above all other windows.
            if ui.s.topmost {
                ui.s.set_topmost = Some(false);
            }
            ui.s.lend = Some(false);
        }
        ui.s.grow = self.needs_room();
        let is_compact_music = matches!(&self.front, Some(Front::Player(player)) if player.is_music())
            && self.dialog.is_none()
            && self.work.is_none()
            && self.loading.is_none();
        if is_compact_music && ui.s.fullscreen {
            ui.s.set_fullscreen = Some(false);
        }
        ui.s.compact = is_compact_music.then_some(FOR_MUSIC);
        self.keep_title(ui);
    }

    fn closing(&mut self) -> bool {
        // An archive is only replaced once its new version is complete, so stopping halfway is safe.
        let change = self.work.take().and_then(|work| {
            work.progress.control.cancel();
            if let Doing::Change(task, _) = work.doing { Some((task, work.progress)) } else { None }
        });
        let notice = |dialog| if let Dialog::Notice { title, text } = dialog { Some((title, text)) } else { None };
        let unread: Vec<_> = self.unread.drain(..).filter_map(notice).collect();
        if change.is_some() || !unread.is_empty() {
            // Large blocks of a 7z take seconds to stop, and nobody should have to watch that.
            tell_later(unread, change);
        }
        if let Some(front) = &mut self.front {
            front.remember();
        }
        if matches!(self.dialog, Some(Dialog::Design)) {
            // Nobody has decided, so other windows go back to what they were.
            window::set_design(Config::load().design);
        }
        true
    }

    fn accepts_drop(&self) -> bool {
        self.dialog.is_none() && self.loading.is_none()
    }

    fn dropped(&mut self, dropped: Dropped, at: (f32, f32)) {
        self.dropped = Some((dropped, at));
    }

    fn backdrop(&self) -> Option<(Color, Theme)> {
        match &self.front {
            Some(front) if self.flight.is_none() => Some(front.backdrop()),
            _ => self.ground.filter(|_| !self.has_page()),
        }
    }

    fn take_drag(&mut self) -> Option<Outgoing> {
        self.outgoing.take()
    }
}

// Without a window there is nobody to wake, which only debug builds allow for.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::gfx::{self, Canvas};
    use crate::renameform::RenameForm;
    use crate::shell::tests::SAID;
    use crate::store::Store;
    use crate::stream::tests::Folder as Temp;
    use crate::style::UiStyle;
    use crate::ui::{Key, State};
    use dz_engine::create::Kind as Format;
    use dz_engine::OpenOptions;

    fn open_place(path: &Path) -> Place {
        let info = Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
        let (tree, store) = (Arc::new(Tree::build(&info)), Arc::new(Store::files(Vec::new())));
        Place::Archive(Rc::new(Bundle { info, tree, store, password: None, code_page: None, way: Vec::new(), inside: None, book: None }))
    }

    /// Everything that comes after the password was asked for, or after a question about it.
    #[test]
    fn nothing_is_done_with_entries_of_an_archive_that_was_replaced() {
        let dir = Temp::new("replaced");
        let pack = |names: &[&str], archive: &str| {
            let files: Vec<PathBuf> = names.iter().map(|name| dir.write(name, "x")).collect();
            dir.pack(&files, archive, Format::Zip, |_| {})
        };
        let path = pack(&["a.mp4", "b.mp4"], "x.zip");
        let old = open_place(&path);
        let film = || Go::Watch { nodes: vec![1], at: 0 };
        let all = || -> Vec<Go> {
            vec![
                Go::Remove(vec![1]),
                Go::Rename(Entry::File(1), "c".into()),
                Go::Fetch(vec![1], Then::Document),
                Go::ConvertEntries(vec![1], ConvertKind::Video),
                Go::Look { nodes: vec![1], begin: Begin::At(0) },
                film(),
                Go::Add(vec![PathBuf::from("c")]),
                Go::AddPicture("c.png".into(), Arc::default()),
                Go::Unlock(Some(Box::new(film()))),
            ]
        };
        // The same archive, opened again with its password.
        for go in all() {
            let (mut then, mut dialog) = (Some(go), Some(Dialog::confirm("", "", "", true, film())));
            assert!(!is_out_of_date(&old, &open_place(&path), &mut then, &mut dialog));
            assert!(then.is_some() && dialog.is_some());
        }
        std::fs::rename(pack(&["c.mp4", "d.mp4"], "y.zip"), &path).unwrap();
        let new = open_place(&path);
        for go in all() {
            let (mut then, mut dialog) = (Some(go), None);
            assert!(is_out_of_date(&old, &new, &mut then, &mut dialog) && then.is_none());
        }
        let (mut then, mut dialog) = (None, Some(Dialog::confirm("", "", "", true, Go::Remove(vec![1]))));
        assert!(is_out_of_date(&old, &new, &mut then, &mut dialog) && dialog.is_none());
        let Place::Archive(bundle) = &old else { panic!() };
        dialog = Some(Dialog::Rename(Box::new(RenameForm::new(bundle, 1))));
        assert!(is_out_of_date(&old, &new, &mut then, &mut dialog) && dialog.is_none());
        // What means all of it, or something else, goes on.
        let others = [Go::Look { nodes: Vec::new(), begin: Begin::Resume }, Go::Read(Begin::Resume), Go::Reload, Go::Unlock(None)];
        for go in others {
            let (mut then, mut dialog) = (Some(go), Some(Dialog::notice("", "")));
            assert!(!is_out_of_date(&old, &new, &mut then, &mut dialog));
            assert!(then.is_some() && dialog.is_some());
        }
    }

    #[test]
    fn only_films_that_are_there_are_played() {
        let dir = Temp::new("among");
        let files = [dir.write("모음/a.mp4", "x"), dir.write("모음/b.mp4", "x")];
        let place = open_place(&dir.pack(&[files[0].parent().unwrap().to_path_buf()], "x.zip", Format::Zip, |_| {}));
        let tree = place.tree();
        let films = tree.videos_below(0);
        let (folder, [a, b]) = (tree.find("모음").unwrap(), [films[0], films[1]]);
        assert_eq!(films_among(tree, &films, 1), Some((films.clone(), 1)));
        // It stays the same film when others are missing, and never leads past the end.
        assert_eq!(films_among(tree, &[999, folder, a, b], 3), Some((films.clone(), 1)));
        assert_eq!(films_among(tree, &films, 7), Some((films.clone(), 0)));
        assert_eq!(films_among(tree, &[999, b], 0), Some((vec![b], 0)));
        for nodes in [&[][..], &[999], &[folder]] {
            assert_eq!(films_among(tree, nodes, 0), None);
        }
        assert!(is_called(tree, a, "a.mp4") && !is_called(tree, b, "a.mp4") && !is_called(tree, 999, "a.mp4"));
    }

    #[test]
    fn the_design_is_asked_for_once_and_only_where_it_does_not_disturb() {
        let path = |name: &str| Start::Path(PathBuf::from(format!(r"Q:\nowhere\{name}")));
        let config = Config::default();
        for start in [Start::Home, path("folder"), path("a.zip"), path("a.7z")] {
            assert!(start.asks_design(&config, false) && !start.asks_design(&config, true));
            // Nothing is written down there, so the answer would be lost.
            assert!(!start.asks_design(&Config { no_records: true, ..config.clone() }, false));
            // Tests and samples are never asked.
            assert!(!start.asks_design(&config, config::has_saved_design()));
        }
        let others = ["a.jpg", "a.cbz", "a.pdf", "a.epub", "a.txt", "a.mp4", "a.mp3"].map(path).into_iter();
        let places = [Start::Look("a.zip".into()), Start::Settings, Start::Install, Start::Welcome, Start::Update, Start::Updated, Start::Uninstall];
        assert!(others.chain(places).all(|start| !start.asks_design(&config, false)));

        // What a window that has just come up does with that.
        let app = |prepare: fn(&mut App)| {
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            app.asks_design = true;
            prepare(&mut app);
            app.ask_design(false);
            app
        };
        let is_asked = |app: &App| matches!(app.dialog, Some(Dialog::Design));
        let mut plain = app(|_| {});
        assert!(is_asked(&plain) && !plain.asks_design);
        plain.dialog = None;
        plain.ask_design(false);
        assert!(!is_asked(&plain));
        // There is nothing behind it yet.
        let mut early = app(|app| app.home = None);
        assert!(!is_asked(&early) && early.asks_design);
        early.home = Some(Home::new());
        early.ask_design(false);
        assert!(is_asked(&early));
        // Another window has got the answer in the meantime.
        let mut late = app(|app| app.home = None);
        late.home = Some(Home::new());
        late.ask_design(true);
        assert!(!is_asked(&late) && !late.asks_design);
        // Something else has come first, so it does not come after that either.
        let mut busy = app(|app| app.dialog = Some(Dialog::notice("", "")));
        busy.dialog = None;
        busy.ask_design(false);
        assert!(!is_asked(&busy) && !busy.asks_design);
    }

    #[test]
    fn only_music_gets_by_with_a_small_window() {
        let dir = Temp::new("small");
        let song = dir.write("노래/1.mp3", "x");
        let film = dir.write("노래/2.mp4", "x");
        assert_eq!(Start::Path(song.clone()).small(), Some(FOR_MUSIC));
        for start in [Start::Home, Start::Settings, Start::Path(film.clone()), Start::Path("a.zip".into()), Start::Look(song.clone())] {
            assert_eq!(start.small(), None);
        }

        let mut app = App::new(Start::Path(song.clone()), Config::default(), Waker::none());
        // Nothing is there yet, and it does not jump before the song comes.
        assert!(!app.needs_room());
        let player = |path: &Path| {
            let (films, at) = Films::around(path).unwrap();
            Some(Front::Player(Box::new(Player::new(films, at, &Config { video_volume: 0, ..Config::default() }, Waker::none()))))
        };
        app.front = player(&song);
        assert!(!app.needs_room());
        // Settings have no room in there, and neither has a film or a folder.
        app.dialog = Some(Dialog::settings(Tab::Videos));
        assert!(app.needs_room());
        app.dialog = None;
        app.front = player(&film);
        assert!(app.needs_room());
        app.front = player(&song);
        app.home = Some(Home::new());
        assert!(app.needs_room());
        app.front = None;
        crate::media::shutdown();
        crate::gfx::shutdown();
    }

    #[test]
    fn an_answer_in_another_window_is_enough() {
        let app = |asks_design: bool, dialog: Option<Dialog>| {
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            (app.asks_design, app.dialog) = (asks_design, dialog);
            app
        };
        // Somebody tries out one design here and decides for the other one there.
        for (tried, saved) in [(Design::Classic, Design::Default), (Design::Default, Design::Classic)] {
            let mut open = app(false, Some(Dialog::Design));
            window::try_design(tried);
            assert!(!open.heed_answer(None) && matches!(open.dialog, Some(Dialog::Design)) && window::design() == tried);
            assert!(open.heed_answer(Some(saved)) && open.dialog.is_none());
            open.follow_design();
            assert_eq!((window::design(), open.common.config.design), (saved, saved));
            // Nothing is left of the question.
            open.ask_design(false);
            assert!(open.dialog.is_none() && !open.heed_answer(Some(tried)) && window::design() == saved);
        }
        // It was about to come up, but something else is there.
        let mut soon = app(true, Some(Dialog::notice("", "")));
        window::set_design(Design::Default);
        assert!(!soon.heed_answer(Some(Design::Classic)) && matches!(soon.dialog, Some(Dialog::Notice { .. })));
        assert!(!soon.asks_design && window::design() == Design::Classic);
        window::set_design(Design::Default);
    }

    #[test]
    fn a_window_follows_the_design() {
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        window::try_design(Design::Classic);
        app.follow_design();
        assert_eq!(app.common.config, Config { design: Design::Classic, ..Config::default() });
        window::set_design(Design::Default);
        app.follow_design();
        assert_eq!(app.common.config, Config::default());
    }

    /// No frame is drawn for nothing: neither with the start page alone nor with the question on top of it.
    #[test]
    fn a_static_window_comes_to_rest_at_once() {
        let _com = shell::ShellThread::new();
        let c = Canvas::offscreen(1040.0, 700.0, 1.0).unwrap();
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        // This test is not to look for a new version.
        (app.start, app.has_looked) = (None, true);
        app.ask_no_more();
        let mut state = State::default();
        (state.style, state.active_window, state.input.mouse) = (Design::Classic.style(), true, (300.0, 640.0));
        for dialog in [None, Some(Dialog::Design)] {
            app.dialog = dialog;
            let mut frames = 0;
            loop {
                (state.time, state.dt) = (state.time + 1.0 / 60.0, 1.0 / 60.0);
                c.begin(Color::BLACK);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                app.frame(&mut ui);
                ui.end();
                c.end(false).unwrap();
                frames += 1;
                if !state.animating {
                    break;
                }
                assert!(frames < 4, "still moving");
            }
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// Nobody has to move the mouse for that, also if nothing else moves.
    #[test]
    fn what_waits_for_a_message_comes_as_soon_as_it_is_gone() {
        let _com = shell::ShellThread::new();
        let c = Canvas::offscreen(1040.0, 700.0, 1.0).unwrap();
        for style in [&UiStyle::STILL, &UiStyle::STILL_CLASSIC] {
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            // This test is not to look for a new version.
            (app.start, app.has_looked) = (None, true);
            app.ask_no_more();
            let mut state = State::default();
            (state.style, state.active_window, state.time) = (style, true, 5.0);
            // Draws a frame at that time, and says whether the next one comes by itself: at once, or later.
            let mut frame = |app: &mut App, time: f64| {
                (state.time, state.dt) = (time, 1.0 / 60.0);
                c.begin(Color::BLACK);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                app.frame(&mut ui);
                ui.end();
                c.end(false).unwrap();
                (state.animating, state.wake_at)
            };
            let text = |app: &App| app.toast.as_ref().map(|toast| toast.text.clone());
            while frame(&mut app, 5.0).0 {}

            app.toast = Some(Toast { text: "deleted".into(), action: None, no: None, until: 8.0 });
            app.offers_font = Some(true);
            assert_eq!(frame(&mut app, 6.0), (false, Some(8.0)));
            assert_eq!(text(&app).as_deref(), Some("deleted"));
            // That is over, and there is one more frame.
            assert!(frame(&mut app, 8.0).0 && app.toast.is_none());
            // What has waited is there, and after that everything is at rest again.
            assert!(frame(&mut app, 8.01).0 && text(&app).is_some_and(|text| text.contains("Pretendard")));
            assert_eq!(frame(&mut app, 8.02), (false, None));

            // If nothing has waited, it is only that one.
            app.ask_no_more();
            app.toast = Some(Toast { text: "deleted".into(), action: None, no: None, until: 9.0 });
            assert!(frame(&mut app, 9.0).0 && app.toast.is_none());
            assert_eq!(frame(&mut app, 9.01), (false, None));
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// The viewer goes away in a single frame, but nothing else of what comes with that is left out.
    #[test]
    fn the_viewer_comes_and_goes_at_once_in_a_static_design() {
        let _com = shell::ShellThread::new();
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();

        for (style, is_static) in [(Design::Classic.style(), true), (Design::Default.style(), false)] {
            let album = Album { store: Arc::new(Store::files(Vec::new())), entries: vec![viewer::Entry { id: 0, name: "1.png".into(), size: 0 }], origin: Origin::Folder(r"Q:\nowhere".into()), whole: true, is_book: false, right_to_left: false };
            let mut show = Show::new(album, Begin::First, None, &Config::default(), Waker::none());
            show.changed = true;
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            let mut state = State::default();
            (state.style, state.time) = (style, 5.0);
            (app.front, app.flight) = (Some(Front::Show(Box::new(show))), Some((None, true)));
            let shown = app.advance_flight(&mut Ui::begin(&c, DARK, &mut state));
            // The colors of the window follow in the frame after that.
            assert_eq!((shown, app.flight.is_none(), state.animating), if is_static { (1.0, true, true) } else { (0.0, false, true) });

            app.flight = Some((None, false));
            app.toast = Some(Toast { text: "deleted".into(), action: None, no: None, until: 6.0 });
            let shown = app.advance_flight(&mut Ui::begin(&c, DARK, &mut state));
            assert_eq!((shown, app.front.is_none(), app.stale), if is_static { (0.0, true, true) } else { (1.0, false, false) });
            if !is_static {
                state.time += 1.0;
                assert_eq!(app.advance_flight(&mut Ui::begin(&c, DARK, &mut state)), 0.0);
            }
            assert!(state.animating && app.stale && app.front.is_none() && app.flight.is_none());
            // There is time to read what has been said meanwhile.
            assert_eq!(app.toast.unwrap().until, state.time + 4.0);
            // Nothing goes on after that.
            app.toast = None;
            assert_eq!(app.advance_flight(&mut Ui::begin(&c, DARK, &mut state)), 1.0);
            assert!(!state.animating);
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// From typing a name to the entry in its archive, and back to what was found.
    #[test]
    fn what_was_found_in_an_archive_is_gone_to() {
        // Windows leaves keys of its own in the registry when somebody opens a folder. Another test would take them for ours.
        crate::setup::tests::with_own_registry(|_| {
            let _com = shell::ShellThread::new();
            crate::portable::tests::with_portable(b"", |own| {
                let c = Canvas::offscreen(1040.0, 700.0, 1.0).unwrap();
                let dir = Temp::new("found");
                let source = dir.0.join("원본");
                for file in ["사진/산/정상.jpg", "사진/산/메모.txt", "다른/정상.jpg", "정상/메모.txt", "정상.jpg/x.txt"] {
                    dir.write(&format!("원본/{file}"), "x");
                }
                // Many more in the same folder, so that somebody has to scroll there.
                (0..60).for_each(|i| drop(dir.write(&format!("원본/사진/산/가 {i:02}.txt"), "x")));
                dir.pack(&["사진", "다른", "정상", "정상.jpg"].map(|name| source.join(name)), "a.zip", Format::Zip, |_| {});
                dir.pack(&[dir.write("원본/쪽.png", "x")], "b.cbz", Format::Zip, |_| {});
                dz_engine::util::remove_tree(&source).unwrap();

                struct Desk<'a>(App, State, &'a Canvas);
                impl Desk<'_> {
                    fn frame(&mut self) {
                        (self.1.time, self.1.dt) = (self.1.time + 0.02, 0.02);
                        self.2.begin(Color::BLACK);
                        let mut ui = Ui::begin(self.2, DARK, &mut self.1);
                        self.0.frame(&mut ui);
                        ui.end();
                        self.2.end(false).unwrap();
                    }

                    fn settle(&mut self) {
                        let began = Instant::now();
                        let is_busy = |app: &App| app.start.is_some() || app.loading.is_some() || app.shelf.as_ref().is_none_or(|shelf| shelf.is_loading());
                        self.frame();
                        self.frame();
                        while is_busy(&self.0) {
                            assert!(began.elapsed() < Duration::from_secs(30), "this takes too long");
                            std::thread::sleep(Duration::from_millis(1));
                            self.frame();
                        }
                        self.frame();
                    }

                    fn key(&mut self, code: u16, ctrl: bool, shift: bool, alt: bool) {
                        self.1.input.keys.push(Key { code, ctrl, shift, alt, again: false });
                        self.frame();
                    }

                    fn search(&mut self, text: &str) {
                        self.key(VK_ESCAPE.0, false, false, false);
                        self.1.input.text = text.into();
                        self.settle();
                    }
                }
                const F: u16 = b'F' as u16;
                const DOWN: u16 = 0x28;
                const ENTER: u16 = 0x0D;
                const LEFT: u16 = 0x25;

                let mut app = App::new(Start::Path(dir.0.clone()), Config::default(), Waker::none());
                app.has_looked = true;
                app.ask_no_more();
                let mut state = State::default();
                (state.active_window, state.time) = (true, 5.0);
                let mut desk = Desk(app, state, &c);
                desk.settle();
                // Nobody has chosen a design yet.
                desk.0.dialog = None;
                desk.key(F, true, true, false);
                desk.1.input.text = "정상".into();
                desk.settle();
                // Looking for something is not opening it.
                let is_recent = |name: &str| String::from_utf8_lossy(&std::fs::read(own.root().join("DobongZip.ini")).unwrap()).contains(name);
                assert!(!is_recent("a.zip") && !is_recent("b.cbz"));

                let shown = |desk: &Desk| {
                    let shelf = desk.0.shelf.as_ref().unwrap();
                    let tree = shelf.place.tree();
                    let row = shelf.content.cursor.map(|row| shelf.content.rows[row]);
                    assert_eq!(shelf.content.chosen, row.into_iter().collect::<Vec<_>>());
                    (tree.path(shelf.content.folder), row.map(|node| (tree.path(node), tree.get(node).is_dir())))
                };
                // Folder by folder: this is how they are found. The folder that is called like a picture is not taken for one.
                let expected = [("", "정상", true), ("", "정상.jpg", true), ("다른", "다른/정상.jpg", false), ("사진/산", "사진/산/정상.jpg", false)];
                for (i, (folder, path, is_dir)) in expected.into_iter().enumerate() {
                    desk.key(DOWN, false, false, false);
                    desk.key(ENTER, false, false, false);
                    desk.settle();
                    assert!(matches!(desk.0.shelf.as_ref().unwrap().place, Place::Archive(_)) && desk.0.front.is_none(), "{i}");
                    assert_eq!(shown(&desk), (folder.to_string(), Some((path.to_string(), is_dir))), "{i}");
                    // It can be seen.
                    let ui = Ui::begin(&c, DARK, &mut desk.1);
                    let scroll = desk.0.shelf.as_ref().unwrap().memory(&ui).scroll;
                    assert_eq!(scroll > 0.0, folder == "사진/산", "{scroll}");
                    // Back at what was found, where the next one is one further down.
                    desk.key(LEFT, false, false, true);
                    desk.settle();
                    let ui = Ui::begin(&c, DARK, &mut desk.1);
                    let shelf = desk.0.shelf.as_ref().unwrap();
                    assert!(matches!(shelf.place, Place::Folder(_)) && shelf.memory(&ui).kept.unwrap().query == "정상");
                }
                assert!(is_recent("a.zip"));

                // A comic is opened to be read, but not if somebody wants to go to something in it.
                desk.search("쪽");
                desk.key(ENTER, false, false, false);
                desk.settle();
                assert!(desk.0.front.is_none());
                assert_eq!(shown(&desk), (String::new(), Some(("쪽.png".to_string(), false))));
                drop(desk);
                drop(c);
                gfx::shutdown();
            });
        });
    }
    /// The list and the start page close the window with the same key. In a static design the viewer is gone in the next frame, so what
    /// was still meant for it came to them.
    #[test]
    fn escape_leads_out_of_the_viewer_and_not_out_of_the_window() {
        let _com = shell::ShellThread::new();
        let c = Canvas::offscreen(1040.0, 700.0, 1.0).unwrap();
        let dir = Temp::new("escape");
        let picture = gfx::png(&gfx::Pixels { width: 4, height: 3, data: vec![0x80; 4 * 3 * 4] }).unwrap();
        let file = dir.write("1.png", picture);
        let config = Config { no_records: true, ..Config::default() };

        struct Desk<'a>(App, State, &'a Canvas);
        impl Desk<'_> {
            fn frame(&mut self, seconds: f64) {
                (self.1.time, self.1.dt) = (self.1.time + seconds, seconds as f32);
                self.2.begin(Color::BLACK);
                let mut ui = Ui::begin(self.2, DARK, &mut self.1);
                self.0.frame(&mut ui);
                ui.end();
                self.2.end(false).unwrap();
            }

            fn wait(&mut self, seconds: f64) {
                (0..(seconds * 50.0).round() as u32).for_each(|_| self.frame(0.02));
            }

            fn escape(&mut self, again: bool) {
                self.1.input.keys.push(Key { code: VK_ESCAPE.0, ctrl: false, shift: false, alt: false, again });
                self.frame(0.01);
            }
        }

        let styles = [(Design::Classic, &UiStyle::CLASSIC), (Design::Default, &UiStyle::DEFAULT), (Design::Default, &UiStyle::STILL), (Design::Classic, &UiStyle::STILL_CLASSIC)];
        for ((design, style), has_list) in styles.into_iter().flat_map(|style| [(style, true), (style, false)]) {
            window::set_design(design);
            let desk = || {
                let mut app = App::new(Start::Home, config.clone(), Waker::none());
                (app.start, app.has_looked) = (None, true);
                app.ask_no_more();
                if has_list {
                    let place = Place::Folder(Rc::new(Folder::read(&dir.0).unwrap()));
                    (app.home, app.shelf) = (None, Some(Box::new(Shelf::new(place, 0, Waker::none()))));
                }
                let (album, start) = Album::around(&file, &config).unwrap();
                app.front = Some(Front::Show(Box::new(Show::new(album, Begin::At(start), None, &config, Waker::none()))));
                let mut state = State::default();
                (state.style, state.active_window, state.time) = (style, true, 5.0);
                let mut desk = Desk(app, state, &c);
                desk.wait(0.2);
                desk
            };
            let chosen = |desk: &Desk| desk.0.shelf.as_ref().map_or(0, |shelf| shelf.content.chosen.len());
            let name = format!("{design:?}, static: {}, list: {has_list}", style.static_mode);

            // Pressed once.
            let mut once = desk();
            once.escape(false);
            once.wait(1.0);
            assert!(once.0.front.is_none() && !once.1.close && chosen(&once) == has_list as usize, "{name}");
            // After that it means what it always does on that page.
            if has_list {
                once.escape(false);
                assert!(!once.1.close && chosen(&once) == 0, "{name}");
                once.wait(0.02);
            }
            once.escape(false);
            assert!(once.1.close, "{name}");

            // Held down for two seconds. Windows repeats it after a quarter of a second at the earliest.
            let mut held = desk();
            held.escape(false);
            held.wait(0.24);
            for _ in 0..60 {
                held.escape(true);
                held.wait(0.02);
            }
            assert!(held.0.front.is_none() && !held.1.close && chosen(&held) == has_list as usize, "{name}");

            // Pressed again and again, also for longer than the viewer takes to go.
            let mut often = desk();
            for _ in 0..8 {
                often.escape(false);
                often.wait(0.14);
            }
            assert!(often.0.front.is_none() && !often.1.close && chosen(&often) == has_list as usize, "{name}");
        }
        window::set_design(Design::Default);
        drop(c);
        gfx::shutdown();
    }

    /// The ✕ of the window and Ctrl+W, in every viewer. Without a page to go back to, they close the window whatever is set.
    #[test]
    fn closing_leads_back_to_the_list_if_somebody_wants_that() {
        let _com = shell::ShellThread::new();
        crate::portable::tests::with_portable(b"", |own| {
            let c = Canvas::offscreen(1040.0, 700.0, 1.0).unwrap();
            let folder = own.root().join("모음");
            std::fs::create_dir(&folder).unwrap();
            let picture = gfx::png(&gfx::Pixels { width: 4, height: 3, data: vec![0x80; 4 * 3 * 4] }).unwrap();
            let [picture, song, text] = [("1.png", &picture[..]), ("2.mp3", b"x"), ("3.txt", b"abc")].map(|(name, data)| {
                std::fs::write(folder.join(name), data).unwrap();
                folder.join(name)
            });

            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Way {
                Button,
                Key,
            }
            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Page {
                Nothing,
                List,
                Home,
                /// Nobody has asked for the list, and there is nothing before it.
                Passing,
                /// The same with the start page before it.
                PassingHome,
            }
            struct Desk<'a>(App, State, &'a Canvas);
            impl Desk<'_> {
                fn wait(&mut self, seconds: f64) {
                    for _ in 0..(seconds * 50.0).round() as u32 {
                        (self.1.time, self.1.dt) = (self.1.time + 0.02, 0.02);
                        self.2.begin(Color::BLACK);
                        let mut ui = Ui::begin(self.2, DARK, &mut self.1);
                        self.0.frame(&mut ui);
                        ui.end();
                        self.2.end(false).unwrap();
                    }
                }

                /// Whether the window closes because of that.
                fn close(&mut self, way: Way, again: bool) -> bool {
                    match way {
                        Way::Button => self.1.close_clicked = true,
                        Way::Key => self.1.input.keys.push(Key { code: VK_W.0, ctrl: true, shift: false, alt: false, again }),
                    }
                    self.wait(0.02);
                    // Nobody else says so, or the window would ask itself twice.
                    let closes = [std::mem::take(&mut self.1.close_clicked), std::mem::take(&mut self.1.close)];
                    assert!(closes == [false; 2] || closes == [way == Way::Button, way == Way::Key]);
                    closes != [false; 2]
                }
            }

            let desk = |file: &Path, close_viewer_only: bool, page: Page, style: &'static UiStyle| {
                let config = Config { close_viewer_only, no_records: true, video_volume: 0, ..Config::default() };
                let mut app = App::new(Start::Home, config.clone(), Waker::none());
                (app.start, app.has_looked, app.home) = (None, true, None);
                app.ask_no_more();
                match page {
                    Page::Nothing => {}
                    Page::Home => app.home = Some(Home::new()),
                    _ => app.shelf = Some(Box::new(Shelf::new(Place::Folder(Rc::new(Folder::read(&folder).unwrap())), 0, Waker::none()))),
                }
                app.passing = matches!(page, Page::Passing | Page::PassingHome);
                app.before.extend((page == Page::PassingHome).then(Spot::default));
                app.front = Some(if file == picture {
                    let (album, start) = Album::around(file, &config).unwrap();
                    Front::Show(Box::new(Show::new(album, Begin::At(start), None, &config, Waker::none())))
                } else if file == song {
                    let (films, at) = Films::around(file).unwrap();
                    Front::Player(Box::new(Player::new(films, at, &config, Waker::none())))
                } else {
                    let volume = Volume::of_text(crate::novel::read(b"abc").unwrap(), None, None);
                    Front::Reader(Box::new(Reader::new(file, volume, Begin::First, None, &config, Waker::none())))
                });
                let mut state = State::default();
                (state.style, state.active_window, state.time) = (style, true, 5.0);
                let mut desk = Desk(app, state, &c);
                desk.wait(0.1);
                desk
            };

            for file in [&picture, &song, &text] {
                for way in [Way::Button, Way::Key] {
                    let name = format!("{way:?}, {}", file.display());
                    // As it has always been.
                    for page in [Page::Nothing, Page::List, Page::Home, Page::Passing, Page::PassingHome] {
                        let mut desk = desk(file, false, page, &UiStyle::DEFAULT);
                        assert!(desk.close(way, false) && desk.0.front.is_some() && desk.0.flight.is_none(), "{name}, {page:?}");
                    }
                    for page in [Page::Nothing, Page::Passing] {
                        let mut desk = desk(file, true, page, &UiStyle::DEFAULT);
                        assert!(desk.close(way, false) && desk.0.front.is_some(), "{name}, {page:?}");
                    }
                    for (page, style) in [Page::List, Page::Home, Page::PassingHome].into_iter().flat_map(|page| [(page, &UiStyle::DEFAULT), (page, &UiStyle::STILL)]) {
                        let name = format!("{name}, {page:?}, static: {}", style.static_mode);
                        let mut desk = desk(file, true, page, style);
                        assert!(!desk.close(way, false), "{name}");
                        // Whoever does it twice in a row, or holds the key down, does not mean the page either.
                        desk.wait(0.1);
                        assert!(!desk.close(way, false), "{name}");
                        desk.wait(0.6);
                        assert!(way == Way::Button || !desk.close(way, true), "{name}");
                        assert!(desk.0.front.is_none() && desk.0.has_page() && desk.0.home.is_some() == (page != Page::List), "{name}");
                        // There it means the window again.
                        assert!(desk.close(way, false), "{name}");
                    }
                }
                // A question comes first. Its window closes as always.
                let mut asked = desk(file, true, Page::List, &UiStyle::DEFAULT);
                asked.0.dialog = Some(Dialog::notice("", ""));
                assert!(asked.close(Way::Button, false) && asked.0.front.is_some() && asked.0.flight.is_none());
                // Everybody else who closes the window does not get to the list, whatever is set.
                asked.0.dialog = None;
                assert!(asked.0.closing() && asked.0.front.is_some() && asked.0.flight.is_none());
            }
            drop(c);
            crate::media::shutdown();
            gfx::shutdown();
        });
    }

    /// Whoever pins a picture wants to see it next to something else, and not the list that it came from.
    #[test]
    fn only_what_is_shown_stays_above_the_other_windows() {
        let _com = shell::ShellThread::new();
        let c = Canvas::offscreen(1040.0, 700.0, 1.0).unwrap();
        let config = Config { no_records: true, ..Config::default() };
        let mut app = App::new(Start::Home, config.clone(), Waker::none());
        (app.start, app.has_looked) = (None, true);
        app.ask_no_more();
        let picture = gfx::png(&gfx::Pixels { width: 4, height: 3, data: vec![0x80; 4 * 3 * 4] }).unwrap();
        app.front = Some(Front::Show(Box::new(Show::new(Album::of_dropped("a.png".into(), Arc::new(picture)), Begin::At(0), None, &config, Waker::none()))));
        let mut state = State::default();
        (state.active_window, state.topmost, state.time) = (true, true, 5.0);
        let mut frame = |app: &mut App, key: Option<u16>| {
            state.input.keys.extend(key.map(|code| Key { code, ctrl: false, shift: false, alt: false, again: false }));
            (state.time, state.dt) = (state.time + 0.5, 0.5);
            c.begin(Color::BLACK);
            let mut ui = Ui::begin(&c, DARK, &mut state);
            app.frame(&mut ui);
            ui.end();
            c.end(false).unwrap();
            state.topmost = state.set_topmost.take().unwrap_or(state.topmost);
            state.topmost
        };
        assert!(frame(&mut app, None) && frame(&mut app, None));
        // It begins to go away, and is one of many windows already.
        assert!(!frame(&mut app, Some(VK_ESCAPE.0)));
        drop(c);
        gfx::shutdown();
    }

    /// It is on no disk, so nothing may lead there afterwards, and nothing of anybody can get lost with it.
    #[test]
    fn a_picture_from_a_page_is_only_a_guest() {
        use crate::dragdrop::tests::{page, png, received, Offer};
        let _com = shell::ShellThread::new();
        crate::portable::tests::with_portable(b"", |own| {
            let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            (app.start, app.has_looked) = (None, true);
            app.ask_no_more();
            let mut state = State::default();
            // Lets go of something, and returns the place and the name of what the viewer shows after that.
            let mut drop_here = |app: &mut App, dropped: Dropped| {
                app.dropped(dropped, (50.0, 50.0));
                until(|| {
                    (state.time, state.dt) = (state.time + 0.02, 0.02);
                    c.begin(Color::BLACK);
                    let mut ui = Ui::begin(&c, DARK, &mut state);
                    app.frame(&mut ui);
                    ui.end();
                    c.end(false).unwrap();
                    app.dropped.is_none() && app.loading.is_none()
                });
                let Some(Front::Show(show)) = &app.front else { panic!("no picture is shown") };
                assert_eq!(show.album.entries.len(), 1);
                (show.album.origin.path().to_path_buf(), show.album.entries[0].name.clone())
            };
            let nowhere = PathBuf::from("끌어 온 사진");

            let first = drop_here(&mut app, received(page("a.png", &png())));
            assert_eq!(first, (nowhere.clone(), "a.png".into()));
            let second = drop_here(&mut app, received(page("b.png", &png())));
            assert_eq!(second, (nowhere, "b.png".into()));
            assert!(config::recent().is_empty());

            // An address does not take away what is there.
            assert_eq!(drop_here(&mut app, received(Offer { address: Some("https://example.com"), ..Default::default() })), second);
            assert!(matches!(app.dialog.take(), Some(Dialog::Notice { .. })));

            // Somebody's own pictures are found again as always.
            let theirs = own.root().join("사진");
            std::fs::create_dir(&theirs).unwrap();
            std::fs::write(theirs.join("c.png"), png()).unwrap();
            assert_eq!(drop_here(&mut app, Dropped::Files(vec![theirs.join("c.png")])), (theirs.clone(), "c.png".into()));
            assert_eq!(config::recent(), [theirs]);
            // Nothing was written anywhere else than that.
            assert!(!crate::portable::temp().exists());
            drop(app);
            drop(c);
            gfx::shutdown();
        });
    }

    /// Only there does it need a file, which is gone again as soon as it is in there. What was in the archive before stays.
    #[test]
    fn a_picture_from_a_page_can_go_into_an_archive() {
        use crate::dragdrop::tests::{page, png, received};
        use dz_engine::create::{create, CreateOptions};
        let _com = shell::ShellThread::new();
        crate::portable::tests::with_portable(b"", |own| {
            // Another thread reads the passwords that are known on this computer, and this is certainly none of them.
            let secret = dz_engine::util::unique_id();
            let text = own.root().join("a.txt");
            std::fs::write(&text, "a").unwrap();
            let pack = |name: &str, password: Option<String>| {
                let options = CreateOptions { password, ..CreateOptions::new(own.root().join(name), Format::Zip) };
                create(std::slice::from_ref(&text), &options, &Default::default()).unwrap().output
            };
            let (archive, locked) = (pack("a.zip", None), pack("b.zip", Some(secret.clone())));
            // The names in an archive, and what is in them.
            let contents = |path: &Path| {
                let read = Archive::open(path, &OpenOptions { password: Some(secret.clone()), ..Default::default() }).unwrap();
                let mut all: Vec<_> = read.info.items.iter().map(|item| (item.path.clone(), read.read(item.index, 1 << 20).unwrap())).collect();
                all.sort();
                all
            };
            let all = |pictures: &[(&str, Vec<u8>)]| [&[("a.txt", b"a".to_vec())], pictures].concat().into_iter().map(|(name, data)| (name.to_string(), data)).collect::<Vec<_>>();
            // The folder for all of them may stay, because whoever cleans up on another thread does not know of the copy of this test.
            let is_clean = || match std::fs::read_dir(crate::portable::temp().join("DobongZip")) {
                Ok(mut files) => files.next().is_none(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            };
            let other = gfx::png(&gfx::Pixels { width: 5, height: 5, data: vec![0x40; 5 * 5 * 4] }).unwrap().to_vec();

            let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            (app.start, app.has_looked) = (None, true);
            app.ask_no_more();
            let mut state = State::default();
            let mut go_on = |app: &mut App, is_there: &dyn Fn(&App) -> bool| {
                until(|| {
                    (state.time, state.dt) = (state.time + 0.02, 0.02);
                    c.begin(Color::BLACK);
                    let mut ui = Ui::begin(&c, DARK, &mut state);
                    app.frame(&mut ui);
                    ui.end();
                    c.end(false).unwrap();
                    app.dropped.is_none() && is_there(app)
                });
                assert!(app.dialog.is_none());
            };
            let is_quiet = |app: &App| app.loading.is_none() && app.work.is_none() && !app.outdated;
            let (left, right) = ((50.0, 50.0), (550.0, 50.0));

            app.dropped(Dropped::Files(vec![archive.clone()]), left);
            go_on(&mut app, &is_quiet);
            assert!(app.shelf.is_some() && app.front.is_none());
            // To the right it is only shown.
            app.dropped(received(page("b.png", &png())), right);
            go_on(&mut app, &is_quiet);
            assert!(app.front.is_some() && contents(&archive) == all(&[]) && !crate::portable::temp().exists());
            app.front = None;

            // Another one with the same name does not take the place of the first one.
            app.dropped(received(page("산.png", &png())), left);
            go_on(&mut app, &is_quiet);
            assert!(app.front.is_none() && is_clean() && contents(&archive) == all(&[("산.png", png())]));
            app.dropped(received(page("산.PNG", &other)), left);
            go_on(&mut app, &is_quiet);
            let both = all(&[("산 (2).PNG", other.clone()), ("산.png", png())]);
            assert!(is_clean() && contents(&archive) == both);

            // Something else that this window does until somebody ends it.
            let begin = |app: &mut App| {
                let (end, wait) = crate::chan::channel::<()>();
                let task = Task::start(Waker::none(), move || {
                    let _ = wait.recv();
                    Err(Error::Cancelled)
                });
                app.work = Some(Work { label: "", progress: Arc::default(), doing: Doing::Change(task, "done".into()), since: 0.0 });
                end
            };
            // Meanwhile it is left at that, and nobody is asked for a password either.
            for path in [&archive, &locked] {
                app.dropped(Dropped::Files(vec![path.clone()]), right);
                go_on(&mut app, &is_quiet);
                let end = begin(&mut app);
                app.toast = None;
                app.dropped(received(page("c.png", &png())), left);
                go_on(&mut app, &|_| true);
                assert!(app.work.is_some() && app.loading.is_none() && app.toast.is_some() && is_clean());
                drop(end);
                go_on(&mut app, &is_quiet);
            }
            assert!(is_clean() && contents(&archive) == both && contents(&locked) == all(&[]));

            // There is no file yet while a password is needed, and none after somebody has given up.
            let is_asked = |app: &App| matches!(&app.loading, Some(Loading { what: Coming::Archive(opening), .. }) if opening.is_asking());
            for knows_it in [false, true] {
                // Other work has just ended, but no frame has been drawn since.
                let ending = Ending { is_over: true.into(), has_changed: true.into(), ..Default::default() };
                app.work = Some(Work { label: "", progress: Arc::default(), doing: Doing::Drag(Arc::new(ending)), since: 0.0 });
                app.dropped(received(page("산.png", &png())), left);
                go_on(&mut app, &is_asked);
                assert!(is_clean() && contents(&locked) == all(&[]));
                // Other work that is over now does not take the question away. The list is only read again after that.
                drop(begin(&mut app));
                go_on(&mut app, &|app| app.work.is_none());
                assert!(is_asked(&app) && app.outdated);
                let Some(Loading { what: Coming::Archive(opening), .. }) = &app.loading else { panic!() };
                if knows_it {
                    opening.answer(&secret);
                } else {
                    opening.cancel();
                }
                go_on(&mut app, &is_quiet);
                let right = if knows_it { all(&[("산.png", png())]) } else { all(&[]) };
                assert!(is_clean() && contents(&locked) == right, "{knows_it}");
            }
            // It is as secret as everything else in there.
            assert!(Archive::open(&locked, &OpenOptions::default()).unwrap().info.items.iter().all(|item| item.encrypted));
            drop(app);
            drop(c);
            gfx::shutdown();
        });
    }

    /// The list is read again after that, still shows the same folder, and what has another name is selected in it.
    #[test]
    fn what_has_a_new_name_is_selected_again() {
        // Opening an archive is written down, and other tests look at everything in the registry of this process meanwhile.
        crate::setup::tests::with_own_registry(|_| {
            let _com = shell::ShellThread::new();
            crate::portable::tests::with_portable(b"", |_| {
                let dir = Temp::new("app-rename");
                let files = [dir.write("모음/a.txt", "a"), dir.write("모음/b.txt", "b"), dir.write("모음/속/c.txt", "c")];
                let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
                for (archive, kind) in [("x.zip", Format::Zip), ("x.7z", Format::SevenZip)] {
                    let path = dir.pack(&[files[0].parent().unwrap().to_path_buf()], archive, kind, |_| {});
                    let mut app = App::new(Start::Home, Config::default(), Waker::none());
                    (app.start, app.has_looked) = (None, true);
                    app.ask_no_more();
                    let mut state = State::default();
                    // Does something and waits until nothing is on its way any more. Returns whether a toast appeared during the work.
                    let mut perform = |app: &mut App, go: Go| -> bool {
                        let mut go = Some(go);
                        let mut saw_toast = false;
                        until(|| {
                            (state.time, state.dt) = (state.time + 0.02, 0.02);
                            c.begin(Color::BLACK);
                            let mut ui = Ui::begin(&c, DARK, &mut state);
                            if let Some(go) = go.take() {
                                app.perform(&mut ui, go);
                            }
                            app.frame(&mut ui);
                            saw_toast |= app.toast.is_some();
                            ui.end();
                            c.end(false).unwrap();
                            app.loading.is_none() && app.work.is_none() && !app.outdated
                        });
                        saw_toast
                    };
                    perform(&mut app, Go::Path(path.clone()));
                    let folder = app.shelf.as_ref().unwrap().place.tree().find("모음").unwrap();
                    perform(&mut app, Go::Inside(folder));
                    let shown = |app: &App| {
                        let content = &app.shelf.as_ref().unwrap().content;
                        (content.tree.path(content.folder), content.chosen.iter().map(|node| content.tree.path(*node)).collect::<Vec<_>>())
                    };
                    let a = open_place(&path);
                    let Place::Archive(bundle) = &a else { panic!() };
                    let a = bundle.info.items.iter().find(|item| item.path == "모음/a.txt").unwrap().index;
                    for (entry, name) in [(Entry::File(a), "z.txt"), (Entry::Folder("모음/속".into()), "새 폴더")] {
                        let saw_toast = perform(&mut app, Go::Rename(entry, name.into()));
                        assert_eq!(
                            (app.dialog.is_none(), saw_toast),
                            (true, true),
                            "rename failed or toast missed for {archive} ({name}): dialog={}",
                            app.dialog.is_some()
                        );
                        assert_eq!(shown(&app), ("모음".to_string(), vec![format!("모음/{name}")]), "{archive}");
                    }
                    let tree = open_place(&path).tree().clone();
                    assert!(["모음/z.txt", "모음/b.txt", "모음/새 폴더/c.txt"].iter().all(|path| (0..tree.nodes.len() as u32).any(|node| tree.path(node) == *path)));
                    // Somebody else was faster with that name.
                    let before = std::fs::read(&path).unwrap();
                    perform(&mut app, Go::Rename(Entry::Folder("모음/새 폴더".into()), "B.TXT".into()));
                    assert!(matches!(&app.dialog, Some(Dialog::Notice { text, .. }) if text.contains("이미")) && app.renamed.is_none());
                    assert!(std::fs::read(&path).unwrap() == before);
                    assert_eq!(shown(&app), ("모음".to_string(), vec!["모음/새 폴더".to_string()]), "{archive}");
                }

                // M1 regression: renaming A/a.txt -> b.txt during search must select ONLY A/b.txt (never B/b.txt),
                // and renaming it out of the search filter must not select any unrelated entry.
                let a_file = dir.write("검색/A/a.txt", "a");
                let _b_file = dir.write("검색/B/b.txt", "b");
                let search_zip = dir.pack(&[a_file.parent().unwrap().parent().unwrap().to_path_buf()], "search-rename.zip", Format::Zip, |_| {});
                let mut app = App::new(Start::Home, Config::default(), Waker::none());
                (app.start, app.has_looked) = (None, true);
                app.ask_no_more();
                let mut state = State::default();
                let mut perform = |app: &mut App, go: Go| {
                    let mut go = Some(go);
                    until(|| {
                        (state.time, state.dt) = (state.time + 0.02, 0.02);
                        c.begin(Color::BLACK);
                        let mut ui = Ui::begin(&c, DARK, &mut state);
                        if let Some(go) = go.take() {
                            app.perform(&mut ui, go);
                        }
                        app.frame(&mut ui);
                        ui.end();
                        c.end(false).unwrap();
                        app.loading.is_none() && app.work.is_none() && !app.outdated
                    });
                };
                perform(&mut app, Go::Path(search_zip.clone()));
                app.shelf.as_mut().unwrap().content.search(".txt");
                let place = open_place(&search_zip);
                let Place::Archive(bundle) = &place else { panic!() };
                let a_idx = bundle.info.items.iter().find(|item| item.path == "검색/A/a.txt").unwrap().index;
                perform(&mut app, Go::Rename(Entry::File(a_idx), "b.txt".into()));
                let chosen: Vec<_> = {
                    let content = &app.shelf.as_ref().unwrap().content;
                    content.chosen.iter().map(|node| content.tree.path(*node)).collect()
                };
                assert_eq!(chosen, vec!["검색/A/b.txt".to_string()]);
                // Now rename it out of the ".txt" search filter -> nothing should be selected.
                let place2 = open_place(&search_zip);
                let Place::Archive(bundle2) = &place2 else { panic!() };
                let ab_idx = bundle2.info.items.iter().find(|item| item.path == "검색/A/b.txt").unwrap().index;
                perform(&mut app, Go::Rename(Entry::File(ab_idx), "c.log".into()));
                assert!(app.shelf.as_ref().unwrap().content.chosen.is_empty());

                drop(c);
                gfx::shutdown();
            });
        });
    }

    /// Draws frames until nothing is on its way any more.
    fn settle(app: &mut App, state: &mut State, c: &Canvas) {
        until(|| {
            (state.time, state.dt) = (state.time + 0.02, 0.02);
            c.begin(Color::BLACK);
            let mut ui = Ui::begin(c, DARK, state);
            app.frame(&mut ui);
            ui.end();
            c.end(false).unwrap();
            app.loading.is_none() && app.work.is_none() && !app.outdated
        });
    }

    /// The window for those that move is opened by an action after the frame, which does not run in here.
    #[test]
    fn gif_files_are_looked_into_outside_of_the_frame() {
        use crate::convert::tests::gif;
        let _com = shell::ShellThread::new();
        let dir = Temp::new("app-gif");
        let (moving, still) = (dir.write("moving.gif", gif(2)), dir.write("still.gif", gif(1)));
        let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        (app.start, app.has_looked) = (None, true);
        app.ask_no_more();
        let mut state = State::default();
        let ask = |app: &mut App, state: &mut State, paths: &[&PathBuf]| {
            state.later.clear();
            app.perform(&mut Ui::begin(&c, DARK, state), Go::ConvertCheckGif(paths.iter().map(|path| path.to_path_buf()).collect()));
        };

        // The window gets its title after the first frame.
        settle(&mut app, &mut state, &c);
        ask(&mut app, &mut state, &[&still]);
        // Whatever the disk says, nothing comes of it before another frame.
        assert!(app.work.is_some() && app.dialog.is_none() && state.later.is_empty());
        settle(&mut app, &mut state, &c);
        assert!(matches!(app.dialog.take(), Some(Dialog::Convert(form)) if form.sources() == [still.clone()]) && state.later.is_empty());

        ask(&mut app, &mut state, &[&still, &moving]);
        settle(&mut app, &mut state, &c);
        assert_eq!((app.dialog.is_none(), state.later.len()), (true, 1));

        // Whoever does not want to wait any more is not asked, and what is there already stays there.
        ask(&mut app, &mut state, &[&still]);
        app.work.as_ref().unwrap().progress.control.cancel();
        settle(&mut app, &mut state, &c);
        assert!(app.dialog.is_none() && state.later.is_empty());
        ask(&mut app, &mut state, &[&still]);
        app.dialog = Some(Dialog::notice("", ""));
        app.supervise(&mut Ui::begin(&c, DARK, &mut state));
        assert!(app.work.is_some() && matches!(app.dialog.take(), Some(Dialog::Notice { .. })));
        settle(&mut app, &mut state, &c);
        assert!(matches!(app.dialog, Some(Dialog::Convert(_))));
        drop(app);
        drop(c);
        gfx::shutdown();
    }

    /// Nothing has to be extracted for it. Only GIF files are looked into, because nobody else can say whether they move.
    #[test]
    fn files_in_an_archive_are_converted_out_of_it() {
        use crate::convert::tests::gif;
        let _com = shell::ShellThread::new();
        let dir = Temp::new("app-convert-packed");
        let files = [("a.png", vec![1]), ("b.jpg", vec![2]), ("c.mp4", vec![3]), ("d.mp3", vec![4]), ("still.gif", gif(1)), ("moving.gif", gif(2)), ("wrong.gif", vec![5])].map(|(name, data)| dir.write(name, data));
        let zip = dir.pack(&files, "a.zip", Format::Zip, |_| {});
        let secret = dir.pack(&files, "b.zip", Format::Zip, |o| o.password = Some("abc".into()));
        let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        (app.start, app.has_looked) = (None, true);
        app.ask_no_more();
        let mut state = State::default();
        settle(&mut app, &mut state, &c);
        let show = |app: &mut App, path: &Path, password: Option<&str>| {
            let password = password.map(String::from);
            let info = Archive::open(path, &OpenOptions { password: password.clone(), ..Default::default() }).unwrap().info.clone();
            let all: Vec<u32> = info.items.iter().map(|item| item.index).collect();
            let store = Arc::new(Store::archive(info.clone(), password.clone(), &all));
            let bundle = Bundle { tree: Arc::new(Tree::build(&info)), info, store, password, code_page: None, way: Vec::new(), inside: None, book: None };
            app.shelf = Some(Box::new(Shelf::new(Place::Archive(Rc::new(bundle)), 0, Waker::none())));
        };
        let ask = |app: &mut App, state: &mut State, names: &[&str], kind: ConvertKind| {
            state.later.clear();
            let tree = app.shelf.as_ref().unwrap().content.tree.clone();
            let nodes = names.iter().map(|name| *tree.get(0).children.iter().find(|node| tree.get(**node).name == *name).unwrap()).collect();
            app.perform(&mut Ui::begin(&c, DARK, state), Go::ConvertEntries(nodes, kind));
        };
        let photos = |app: &mut App| -> Vec<String> {
            let Some(Dialog::Convert(form)) = app.dialog.take() else { return Vec::new() };
            assert!(form.sources().is_empty() && form.inputs().iter().all(|input| input.folder() == dir.0));
            form.inputs().iter().map(|input| input.name().to_string()).collect()
        };
        for (path, password) in [(&zip, None), (&secret, Some("abc"))] {
            show(&mut app, path, password);
            // The title of the window follows after the frame as well.
            settle(&mut app, &mut state, &c);
            ask(&mut app, &mut state, &["a.png", "b.jpg", "still.gif"], ConvertKind::Photo);
            assert_eq!((photos(&mut app), app.work.is_none(), state.later.len()), (vec!["a.png".into(), "b.jpg".into(), "still.gif".into()], true, 0));
            // The window for these is opened by an action after the frame, which does not run in here.
            for (names, kind) in [(&["c.mp4"], ConvertKind::Video), (&["d.mp3"], ConvertKind::Audio)] {
                ask(&mut app, &mut state, names, kind);
                assert_eq!((app.dialog.is_none(), app.work.is_none(), state.later.len()), (true, true, 1));
            }
            ask(&mut app, &mut state, &["still.gif", "wrong.gif"], ConvertKind::Photo);
            assert!(app.work.is_some() && app.dialog.is_none() && state.later.is_empty());
            settle(&mut app, &mut state, &c);
            assert_eq!((photos(&mut app).len(), state.later.len()), (2, 0));
            ask(&mut app, &mut state, &["still.gif", "moving.gif"], ConvertKind::Photo);
            settle(&mut app, &mut state, &c);
            assert_eq!((app.dialog.is_none(), state.later.len()), (true, 1));
        }
        // The viewer has the same one in front of it, and stays there.
        let Place::Archive(bundle) = app.shelf.as_ref().unwrap().place.clone() else { panic!() };
        for (name, moves) in [("moving.gif", true), ("still.gif", false)] {
            let id = bundle.info.items.iter().find(|item| item.path == name).unwrap().index;
            let entries = vec![viewer::Entry { id, name: name.into(), size: 0 }];
            let album = Album { store: bundle.store.clone(), entries, origin: Origin::Archive(secret.clone()), whole: true, is_book: false, right_to_left: false };
            (app.front, app.flight) = (Some(Front::Show(Box::new(Show::new(album, Begin::First, None, &Config::default(), Waker::none())))), None);
            settle(&mut app, &mut state, &c);
            state.later.clear();
            app.leave_viewer(&mut Ui::begin(&c, DARK, &mut state), Leave::Convert);
            settle(&mut app, &mut state, &c);
            assert_eq!((app.front.is_some(), state.later.len(), photos(&mut app).len()), (true, moves as usize, !moves as usize), "{name}");
        }
        app.front = None;
        // Nobody has said the password yet, so that comes first.
        show(&mut app, &secret, None);
        for (name, kind) in [("a.png", ConvertKind::Photo), ("c.mp4", ConvertKind::Video)] {
            ask(&mut app, &mut state, &[name], kind);
            assert!(app.loading.take().is_some() && app.dialog.is_none() && app.work.is_none() && state.later.is_empty(), "{name}");
        }
        drop(app);
        drop(c);
        gfx::shutdown();
    }

    /// Whoever converts the picture that they are looking at goes on looking at it.
    #[test]
    fn the_viewer_stays_while_its_picture_is_converted() {
        use crate::convert::tests::gif;
        use crate::place::Inside;
        use crate::session::WindowSession;
        let _com = shell::ShellThread::new();
        let dir = Temp::new("app-convert-shown");
        let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        (app.start, app.has_looked) = (None, true);
        app.ask_no_more();
        let mut state = State::default();
        settle(&mut app, &mut state, &c);
        let look = |app: &mut App, origin: Origin, name: &str| {
            let store = Arc::new(Store::files(vec![dir.0.join(name)]));
            let album = Album { store, entries: vec![viewer::Entry { id: 0, name: name.into(), size: 0 }], origin, whole: true, is_book: false, right_to_left: false };
            (app.front, app.flight) = (Some(Front::Show(Box::new(Show::new(album, Begin::First, None, &Config::default(), Waker::none())))), None);
        };
        let convert = |app: &mut App, state: &mut State| {
            state.later.clear();
            app.leave_viewer(&mut Ui::begin(&c, DARK, state), Leave::Convert);
        };

        let photo = dir.write("a.png", "x");
        look(&mut app, Origin::Folder(dir.0.clone()), "a.png");
        convert(&mut app, &mut state);
        assert!(app.front.is_some() && matches!(app.dialog.take(), Some(Dialog::Convert(form)) if form.sources() == [photo]));
        // The new file is in the list as soon as somebody sees that.
        app.stale = false;
        app.perform(&mut Ui::begin(&c, DARK, &mut state), Go::Reload);
        assert!(app.stale && app.loading.is_none() && app.front.is_some());

        // Whether a GIF file moves is found out first.
        let still = dir.write("still.gif", gif(1));
        look(&mut app, Origin::Folder(dir.0.clone()), "still.gif");
        convert(&mut app, &mut state);
        assert!(app.work.is_some() && app.dialog.is_none());
        settle(&mut app, &mut state, &c);
        assert!(app.front.is_some() && matches!(app.dialog.take(), Some(Dialog::Convert(form)) if form.sources() == [still]));
        dir.write("moving.gif", gif(2));
        look(&mut app, Origin::Folder(dir.0.clone()), "moving.gif");
        convert(&mut app, &mut state);
        settle(&mut app, &mut state, &c);
        assert_eq!((app.front.is_some(), app.dialog.is_none(), state.later.len()), (true, true, 1));

        // Pictures in an archive go next to it. One in a temporary folder is not a place for anything, but the one around it is.
        let (outer, inner) = (dir.pack(&[dir.0.join("a.png")], "outer.zip", Format::Zip, |_| {}), dir.write("temp/b.png", "x"));
        let inner = dir.pack(&[inner], "temp/inner.zip", Format::Zip, |_| {});
        let bundle = |path: &Path| if let Place::Archive(bundle) = open_place(path) { Rc::try_unwrap(bundle).ok().unwrap() } else { panic!() };
        let nested = Bundle { inside: Some(Rc::new(Inside { outer: Rc::new(bundle(&outer)), member: "inner.zip".into(), session: Arc::new(WindowSession::new(Session::new().unwrap())) })), ..bundle(&inner) };
        for (bundle, folder) in [(bundle(&inner), dir.0.join("temp")), (nested, dir.0.clone())] {
            app.shelf = Some(Box::new(Shelf::new(Place::Archive(Rc::new(bundle)), 0, Waker::none())));
            look(&mut app, Origin::Archive(inner.clone()), "b.png");
            convert(&mut app, &mut state);
            let Some(Dialog::Convert(form)) = app.dialog.take() else { panic!() };
            assert_eq!((form.sources().len(), form.inputs()[0].name().as_str(), form.inputs()[0].folder()), (0, "b.png", folder.as_path()));
        }
        drop(app);
        drop(c);
        gfx::shutdown();
    }

    /// Next to the original, the list shows the new file. Anywhere else, there is a way to it.
    #[test]
    fn a_converted_file_is_told_to_the_window_that_it_came_from() {
        use crate::job::tests::converted;
        use crate::job::Finished;
        // Opening a folder is written down, and other tests look at everything in the registry of this process meanwhile.
        crate::setup::tests::with_own_registry(|_| {
            let _com = shell::ShellThread::new();
            crate::portable::tests::with_portable(b"", |_| {
                let dir = Temp::new("app-converted");
                let source = dir.write("영상/a.mkv", "x");
                let folder = source.parent().unwrap().to_path_buf();
                let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
                let mut app = App::new(Start::Home, Config::default(), Waker::none());
                (app.start, app.has_looked) = (None, true);
                app.ask_no_more();
                let mut state = State::default();
                app.perform(&mut Ui::begin(&c, DARK, &mut state), Go::Path(folder.clone()));
                settle(&mut app, &mut state, &c);
                let report = |output: &Path| {
                    let about = converted(&output.to_string_lossy(), 1, 1, None).unwrap();
                    let done = Finished {
                        output: output.to_path_buf(),
                        files: 1,
                        bytes: 1,
                        problems: Vec::new(),
                        had_failures: false,
                        warning: None,
                        original: Original::Untouched,
                        picture: None,
                        converted: Some(about),
                    };
                    Report { purpose: Purpose::Convert, archive: source.clone(), result: Ok(done), left: Vec::new() }
                };
                let shown = |app: &App| {
                    let shelf = app.shelf.as_ref().unwrap();
                    let mut names: Vec<_> = shelf.content.chosen.iter().map(|node| shelf.content.tree.path(*node)).collect();
                    names.sort();
                    (shelf.place.path().to_path_buf(), names)
                };

                // What came out of something else before is not selected together with it.
                app.produced = vec!["a.mkv".into()];
                let notify = app.listen();
                let mut wanted = Vec::new();
                for name in ["a.mp4", "b.mp4"] {
                    notify(&report(&dir.write(&format!("영상/{name}"), "x")));
                    settle(&mut app, &mut state, &c);
                    wanted.push(name.to_string());
                    assert_eq!((shown(&app), app.toast.is_none()), ((folder.clone(), wanted.clone()), true));
                }

                let other = dir.write("다른 곳/c.mp4", "x");
                notify(&report(&other));
                settle(&mut app, &mut state, &c);
                let toast = app.toast.as_ref().unwrap();
                assert_eq!(toast.text, "‘c.mp4’ 파일을 변환했습니다");
                assert!(matches!(&toast.action, Some((label, Go::Path(path))) if label == "열어 보기" && *path == other));
                assert_eq!(shown(&app), (folder, wanted));
                drop(app);
                drop(c);
                gfx::shutdown();
            });
        });
    }

    /// What comes out of a job while a password is asked for is selected after that, but only once.
    #[test]
    fn a_new_file_is_only_selected_until_somebody_selects_another() {
        use crate::job::tests::converted;
        use crate::job::Finished;
        crate::setup::tests::with_own_registry(|_| {
            let _com = shell::ShellThread::new();
            crate::portable::tests::with_portable(b"", |_| {
                let dir = Temp::new("app-produced");
                let source = dir.write("영상/a.mkv", "x");
                let folder = source.parent().unwrap().to_path_buf();
                let secret = dz_engine::util::unique_id();
                let locked = dir.pack(std::slice::from_ref(&source), "영상/locked.7z", Format::SevenZip, |o| (o.password, o.encrypt_names) = (Some(secret), true));
                let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
                let mut app = App::new(Start::Home, Config::default(), Waker::none());
                (app.start, app.has_looked) = (None, true);
                app.ask_no_more();
                let mut state = State::default();
                app.perform(&mut Ui::begin(&c, DARK, &mut state), Go::Path(folder.clone()));
                settle(&mut app, &mut state, &c);
                let frame = |app: &mut App, state: &mut State| {
                    (state.time, state.dt) = (state.time + 0.02, 0.02);
                    c.begin(Color::BLACK);
                    let mut ui = Ui::begin(&c, DARK, state);
                    app.frame(&mut ui);
                    ui.end();
                    c.end(false).unwrap();
                };
                let report = |name: &str| {
                    let output = dir.write(&format!("영상/{name}"), "x");
                    let about = converted(&output.to_string_lossy(), 1, 1, None).unwrap();
                    let done = Finished { output, files: 1, bytes: 1, problems: Vec::new(), had_failures: false, warning: None, original: Original::Untouched, picture: None, converted: Some(about) };
                    Report { purpose: Purpose::Convert, archive: source.clone(), result: Ok(done), left: Vec::new() }
                };
                let chosen = |app: &App| {
                    let shelf = app.shelf.as_ref().unwrap();
                    assert_eq!(shelf.place.path(), folder);
                    let mut names: Vec<_> = shelf.content.chosen.iter().map(|node| shelf.content.tree.path(*node)).collect();
                    names.sort();
                    names
                };
                let is_asking = |app: &App| matches!(&app.loading, Some(Loading { what: Coming::Archive(opening), .. }) if opening.is_asking());

                let notify = app.listen();
                app.perform(&mut Ui::begin(&c, DARK, &mut state), Go::Path(locked));
                until(|| {
                    frame(&mut app, &mut state);
                    is_asking(&app)
                });
                notify(&report("a.mp4"));
                for _ in 0..10 {
                    frame(&mut app, &mut state);
                }
                assert!(is_asking(&app) && app.outdated);
                let Some(Loading { what: Coming::Archive(opening), .. }) = &app.loading else { panic!() };
                opening.cancel();
                settle(&mut app, &mut state, &c);
                assert_eq!(chosen(&app), ["a.mp4"]);

                // F5 shows what is new, and leaves the selection alone.
                for round in ["new.txt", "newer.txt"] {
                    app.shelf.as_mut().unwrap().content.select_names(&["a.mkv".into()]);
                    dir.write(&format!("영상/{round}"), "x");
                    app.perform(&mut Ui::begin(&c, DARK, &mut state), Go::Reload);
                    settle(&mut app, &mut state, &c);
                    assert_eq!(chosen(&app), ["a.mkv"]);
                    assert!(app.shelf.as_ref().unwrap().content.tree.nodes.iter().any(|node| node.name == round));
                }
                // The same goes for other work of this window.
                app.renew(&Ui::begin(&c, DARK, &mut state));
                settle(&mut app, &mut state, &c);
                assert_eq!(chosen(&app), ["a.mkv"]);

                // The next file of the same job is selected together with the first one.
                notify(&report("b.mp4"));
                settle(&mut app, &mut state, &c);
                assert_eq!(chosen(&app), ["a.mp4", "b.mp4"]);
                drop(app);
                drop(c);
                gfx::shutdown();
            });
        });
    }

    /// Waits for something that is on its way, but not forever.
    fn until(mut is_there: impl FnMut() -> bool) {
        let since = Instant::now();
        while !is_there() {
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::yield_now();
        }
    }

    /// The archive cannot be changed, and after that it cannot even be opened again.
    #[test]
    fn one_failure_does_not_hide_another() {
        let _com = shell::ShellThread::new();
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        let text = |app: &App| if let Some(Dialog::Notice { text, .. }) = &app.dialog { text.clone() } else { String::new() };
        app.fail("title", "first");
        app.fail("title", "second");
        app.show_unread();
        assert_eq!(text(&app), "first");
        for expected in ["second", ""] {
            app.dialog = None;
            app.show_unread();
            assert_eq!(text(&app), expected);
        }
        // Somebody is just doing something else. That does not go away because of it.
        app.dialog = Some(Dialog::settings(Tab::General));
        app.fail("title", "third");
        app.show_unread();
        assert!(matches!(app.dialog, Some(Dialog::Settings(_))));
        app.dialog = None;
        app.show_unread();
        assert_eq!(text(&app), "third");
    }

    /// Nobody would look for it, least of all somebody who has just cancelled.
    #[test]
    fn what_stays_of_a_change_is_told() {
        let _com = shell::ShellThread::new();
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let told = |result: Result<Modified>, left: usize| {
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            let progress = Arc::<Progress>::default();
            lock(&progress.left).extend(vec![Problem { path: r"C:\~dz-1.tmp".into(), reason: "held".into() }; left]);
            app.work = Some(Work { label: "", progress, doing: Doing::Change(Task::start(Waker::none(), || result), "done".into()), since: 0.0 });
            let mut state = State::default();
            until(|| {
                app.supervise(&mut Ui::begin(&c, DARK, &mut state));
                app.work.is_none()
            });
            let Some(Dialog::Notice { title, text }) = app.dialog else { return (String::new(), app.toast.map_or(String::new(), |toast| toast.text)) };
            (title, text)
        };
        assert_eq!(told(Ok(Modified::default()), 0), (String::new(), "done".into()));
        assert_eq!(told(Err(Error::Cancelled), 0), Default::default());
        let (failed, reason) = told(Err(Error::Changed), 0);
        assert_eq!(reason, Error::Changed.to_string());
        let (stays, what) = told(Err(Error::Cancelled), 1);
        assert_eq!(what, "C:\\~dz-1.tmp\nheld");
        let several = told(Err(Error::Cancelled), 3).1;
        assert!(several.starts_with(&format!("{what}\n")) && several.contains('2'), "{several}");
        assert_eq!(told(Err(Error::Changed), 1), (failed.clone(), format!("{reason}\n\n{stays}.\n{what}")));
        // Nobody has to read the same thing twice.
        let denied = Error::io("압축파일을 바꾸지", Path::new(r"C:\a.zip"), &std::io::Error::from_raw_os_error(5));
        let (title, reason) = told(Err(denied), 0);
        assert!(title == failed && reason.starts_with("C:\\a.zip\n"), "{title} {reason}");
        let failures = vec![Problem { path: "a.txt".into(), reason: "locked".into() }];
        assert_eq!(told(Ok(Modified { failures, changed: Vec::new() }), 0).1, "a.txt\nlocked");
    }

    #[test]
    fn files_that_failed_and_files_that_changed_are_told_apart() {
        // The reasons do not matter for that.
        let list = |names: &[&str]| -> Vec<Problem> { names.iter().map(|name| Problem { path: name.to_string(), reason: "이유".into() }).collect() };
        let told = |failures: &[&str], changed: &[&str]| trouble_with(&Ok(Modified { failures: list(failures), changed: list(changed) }), &Progress::default());
        let (failed, changed) = ("일부 파일을 넣지 못했습니다", "압축하는 동안 바뀐 파일이 있습니다");
        assert_eq!(told(&[], &[]), None);
        assert_eq!(told(&["a"], &[]), Some((failed, "a\n이유".into())));
        assert_eq!(told(&[], &["b"]), Some((changed, "b\n이유".into())));
        assert_eq!(told(&["a"], &["b"]), Some((failed, format!("a\n이유\n\n{changed}.\nb\n이유"))));
        // Each of them is counted on its own.
        let both = "a\n이유\n이런 파일이 1개 더 있습니다.\n\n압축하는 동안 바뀐 파일이 있습니다.\nb\n이유\n이런 파일이 2개 더 있습니다.";
        assert_eq!(told(&["a", "x"], &["b", "y", "z"]), Some((failed, both.into())));
    }

    /// Nobody has to wait for a change to stop before the window goes, but what is left of it is still told.
    #[test]
    fn a_change_can_speak_without_its_window() {
        let _com = shell::ShellThread::new();
        for left in [vec![], vec![Problem { path: r"C:\~dz-1.tmp".into(), reason: "held".into() }]] {
            let (progress, (end, wait)) = (Arc::<Progress>::default(), channel::<Vec<Problem>>());
            let own = progress.clone();
            let task = Task::start(Waker::none(), move || {
                lock(&own.left).extend(wait.recv().unwrap());
                Err(Error::Cancelled)
            });
            let mut app = App::new(Start::Home, Config::default(), Waker::none());
            app.work = Some(Work { label: "", progress: progress.clone(), doing: Doing::Change(task, "done".into()), since: 0.0 });
            assert!(app.closing() && progress.control.is_cancelled());
            drop(app);
            // It is not over yet, so nobody can know.
            assert!(lock(&SAID).is_empty());
            end.send(left.clone()).unwrap();
            until(|| Arc::strong_count(&progress) == 1);
            let said = std::mem::take(&mut *lock(&SAID));
            assert!(said.len() == left.len() && said.iter().all(|text| text.ends_with("\n\nC:\\~dz-1.tmp\nheld")), "{said:?}");
        }

        // Something has gone wrong while the settings were open, and then the window is closed.
        let mut app = App::new(Start::Home, Config::default(), Waker::none());
        app.dialog = Some(Dialog::settings(Tab::General));
        app.fail("title", "first");
        app.fail("title", "second");
        assert!(lock(&SAID).is_empty() && app.closing() && app.unread.is_empty());
        until(|| lock(&SAID).len() == 2);
        assert_eq!(std::mem::take(&mut *lock(&SAID)), ["title\n\nfirst", "title\n\nsecond"]);
    }
}
