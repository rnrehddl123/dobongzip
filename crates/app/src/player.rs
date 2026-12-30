//! Plays films, also while they are still packed. What can play them is decided in [`crate::playback`], and what there is to
//! be read in [`crate::captions`]. Here is everything that can be seen and pressed.

use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::names;
use dz_engine::util::format_size;
use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::BAR as HEAD;
use crate::captions::{Captions, Which};
use crate::chrome::{self, below_title, pill, shorten, Ending, Offer, Toast, Watch, BAR, FOOT};
use crate::config::{self, Config, Controls, MiddleClick};
use crate::decode::ImagingThread;
use crate::facts::{self, Facts};
use crate::factsview::{self, FactsView};
use crate::filminfo::{Movie, Track};
use crate::gfx::{self, Align, Color, Rect};
use crate::place::Place;
use crate::playback::{Finder, Need, News, Origin, Playback, Status};
use crate::prompts::HEADING;
use crate::session::StayAlive;
use crate::shell::{self, ScreenOn};
use crate::task::Task;
use crate::theme::{icon, BODY, DARK, SMALL, SMALL_STRONG, STRONG};
use crate::tree::{kind_of, kind_of_file, Kind};
use crate::ui::{id, Cursor, Look, Menu, MenuItem, MenuResult, Ui};
use crate::update::{self, Progress};
use crate::viewer::{title_of, Leave};
use crate::window::Waker;
use crate::{comic, ffmpeg, keep, media, subtitle};

/// Seconds that the arrow keys go, and those with Shift.
const STEP: f64 = 5.0;
const LEAP: f64 = 30.0;
/// Percent for one notch of the wheel.
const LOUDER: i32 = 5;
const SPEEDS: [f64; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// Seconds that subtitles are moved at once.
const NUDGE: f64 = 0.5;
/// Whoever has read for so many seconds why ffmpeg did not come gets the film in another program.
const REGRET: f64 = 2.5;
/// The volume is written down when it has not changed for so many seconds.
const SETTLED: f64 = 0.6;
/// Nobody has to find a place again in a film that is shorter than this, or so close to its beginning or its end. In seconds.
const LONG: f64 = 60.0;
const EDGE: f64 = 5.0;

const CRASHED: Text = Text("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.");

mod command {
    pub const HELP: u32 = 1;
    pub const ELSEWHERE: u32 = 2;
    pub const KEEP: u32 = 3;
    pub const REVEAL: u32 = 4;
    pub const REPEAT: u32 = 5;
    pub const NEAR: u32 = 6;
    pub const SETTINGS: u32 = 7;
    pub const SUBTITLES: u32 = 8;
    pub const LATER: u32 = 9;
    pub const SOONER: u32 = 10;
    pub const IN_TIME: u32 = 11;
    pub const OPEN: u32 = 12;
    pub const FACTS: u32 = 13;
    pub const PIN: u32 = 14;
    pub const SOUNDS: u32 = 15;
    /// From here on they are counted.
    pub const SPEED: u32 = 100;
    pub const SOUND: u32 = 500;
    pub const TRACK: u32 = 1000;
}

// ---- what there is to watch ----

struct Entry {
    name: String,
    size: u64,
    /// The archive knows a checksum of it.
    has_checksum: bool,
    /// Where it is in the listing that it comes from.
    node: Option<u32>,
    origin: Origin,
}

/// Films to be watched one after the other.
pub struct Films {
    entries: Vec<Entry>,
    /// The archive that they are in, and whether that one lies in another archive itself.
    archive: Option<PathBuf>,
    is_inside: bool,
}

impl Films {
    /// Some films of an opened folder or archive.
    pub fn of(place: &Place, nodes: &[u32]) -> Films {
        let entry = |node: &u32| {
            let found = place.tree().get(*node);
            let origin = match place {
                Place::Folder(folder) => Origin::File(folder.path.join(&found.name)),
                Place::Archive(bundle) => {
                    Origin::Item { info: bundle.info.clone(), index: place.picture_id(*node)?, password: bundle.password.clone() }
                }
            };
            let has_checksum = match place {
                Place::Folder(_) => false,
                Place::Archive(bundle) => found.item.and_then(|at| bundle.info.items.get(at as usize)).is_some_and(|item| item.crc.is_some()),
            };
            Some(Entry { name: found.name.clone(), size: found.size.unwrap_or(0), has_checksum, node: Some(*node), origin })
        };
        let (archive, is_inside) = match place {
            Place::Folder(_) => (None, false),
            Place::Archive(bundle) => (Some(bundle.info.path.clone()), bundle.inside.is_some()),
        };
        Films { entries: nodes.iter().filter_map(entry).collect(), archive, is_inside }
    }

    /// All films next to this one, and its position among them.
    pub fn around(file: &Path) -> Around {
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        let folder = file.parent().unwrap_or(Path::new("."));
        let opened = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // Whoever opens it may have written the name differently than it is on the disk.
        let loosely = opened.to_lowercase();
        let found = std::fs::read_dir(folder)?.flatten().filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            let size = meta.len();
            // The listing of a folder does not show the others either.
            let is_shown = meta.file_attributes() & HIDDEN_OR_SYSTEM == 0 && kind_of_file(&name, size) == Kind::Video;
            // A file that was opened on purpose is played whatever its name says.
            let is_wanted = is_shown || name.to_lowercase() == loosely;
            is_wanted.then(|| Entry { origin: Origin::File(folder.join(&name)), name, size, has_checksum: false, node: None })
        });
        let mut entries: Vec<Entry> = found.collect();
        // Like in Explorer.
        entries.sort_by_cached_key(|entry| names::sort_key(&entry.name));
        let same = entries.iter().position(|entry| entry.name == opened);
        let at = same.or_else(|| entries.iter().position(|entry| entry.name.to_lowercase() == loosely)).ok_or(io::ErrorKind::NotFound)?;
        Ok((Films { entries, archive: None, is_inside: false }, at))
    }
}

/// Whether a double click plays films in this program. Some editions of Windows cannot do that.
pub fn plays_here(config: &Config) -> bool {
    config.open_videos && media::is_there()
}

/// Films that lie together, and where among them the wanted one is.
type Around = io::Result<(Films, usize)>;

/// Something that takes its time with a `T`, and may say why it did not work.
type Errand<T> = Arc<dyn Fn(&T) -> Result<(), String> + Send + Sync>;
type Outcome = Task<Result<(), String>>;

/// What reaches out of this window. Tests bring something else.
#[derive(Clone)]
struct Tools {
    find: Finder,
    bring: Errand<Progress>,
    /// In whatever Windows has for it.
    open: Errand<Path>,
    /// Where somebody has stopped watching the film with this number, and what writes that down.
    recall: Arc<dyn Fn(u64) -> Option<u32>>,
    keep: Arc<dyn Fn(u64, Option<u32>)>,
}

impl Tools {
    fn new() -> Tools {
        let open = |path: &Path| match shell::open(path) {
            Ok(_) => Ok(()),
            // Windows has asked for a program, and nobody has chosen one.
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(String::new()),
            Err(e) => Err(trf!("열지 못했습니다: {}", "Could not open it: {}", e.message())),
        };
        Tools {
            find: Arc::new(|| ffmpeg::find(Config::load().ffmpeg_path.as_deref())),
            bring: Arc::new(update::bring_ffmpeg),
            open: Arc::new(open),
            recall: Arc::new(config::film_place),
            keep: Arc::new(config::remember_film),
        }
    }
}

/// Tests must not change the settings of whoever runs them.
fn write_down(change: impl FnOnce(&mut Config)) {
    if cfg!(not(test)) {
        Config::update(change);
    }
}

/// "1:02:03" if the `whole` film takes hours, otherwise "2:03".
pub fn clock(seconds: f64, whole: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    let (hours, minutes, rest) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 || whole >= 3600.0 { format!("{hours}:{minutes:02}:{rest:02}") } else { format!("{minutes}:{rest:02}") }
}

/// What to call a picture out of a film, so that those of one film lie in their order.
fn name_of_picture(film: &str, seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    format!("{} {:02}-{:02}-{:02}.png", names::split_extension(film).0, seconds / 3600, seconds / 60 % 60, seconds % 60)
}

/// Films are remembered by a number that does not tell their name. One in an archive is found again wherever that one lies.
fn number_of(entry: &Entry) -> u64 {
    match &entry.origin {
        Origin::File(_) => comic::key_of_file(&entry.name, entry.size),
        Origin::Item { info, index, .. } => {
            let path = info.items.iter().find(|item| item.index == *index).map_or(entry.name.as_str(), |item| item.path.as_str());
            comic::key_of_file(&format!("{}|{path}", info.path.file_name().unwrap_or_default().to_string_lossy()), entry.size)
        }
    }
}

/// Where to go on with a film that was left at `time`. `None` if it might as well begin from the beginning.
fn place_to_keep(time: f64, whole: f64) -> Option<u32> {
    (time >= EDGE && time <= whole - EDGE).then_some(time as u32)
}

/// "트랙 1 · 한국어 (AAC 5.1)"
fn name_of_sound(at: usize, track: &Track) -> String {
    let name = if track.language.is_empty() { track.title.clone() } else { facts::language(&track.language) };
    let packed = [track.codec.clone(), track.channels.map(facts::channels).unwrap_or_default()];
    let packed = packed.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
    let mut all = trf!("트랙 {}", "Track {}", at + 1);
    if !name.is_empty() {
        all += &format!(" · {}", shorten(&name, 30));
    }
    if !packed.is_empty() {
        all += &format!(" ({packed})");
    }
    all
}

fn tell_delay(delay: f64) -> String {
    match delay {
        d if d > 0.0 => trf!("자막 싱크 {d}초 느리게", "Subtitles {d} s later"),
        d if d < 0.0 => trf!("자막 싱크 {}초 빠르게", "Subtitles {} s earlier", -d),
        _ => tr("자막 싱크 원래대로", "Subtitle timing reset").to_string(),
    }
}

// ---- cards ----

/// What somebody can answer to a card.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    /// Brings ffmpeg here.
    Bring,
    Elsewhere,
    /// Goes on without ffmpeg.
    Without,
    Stop,
    /// Shows where ffmpeg comes from.
    Visit,
}

/// Something that has to be said in the middle of the film.
struct Card {
    glyph: char,
    title: &'static str,
    text: String,
    /// How much has come, and out of how much.
    progress: Option<(u64, u64)>,
    /// Tells where ffmpeg comes from. Whoever does not want to get it from here can do that there.
    has_source: bool,
    /// The most important one comes first.
    buttons: Vec<(Answer, &'static str)>,
}

impl Card {
    /// It keeps nobody from leaving.
    fn frame(&self, ui: &mut Ui, area: Rect) -> Option<Answer> {
        const LINE: f32 = 21.0;
        const LINES: u32 = 6;
        const SOURCE: Text = Text("공식 출처 ffmpeg.org", "Official source: ffmpeg.org");
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let width = (area.w - 24.0).min(492.0);
        let lines = c.paragraph_height(width - 48.0 - 62.0, &self.text, BODY, LINE, LINES);
        let bar = if self.progress.is_some() { 40.0 } else { 0.0 };
        let source = if self.has_source { 28.0 } else { 0.0 };
        let below = if self.buttons.is_empty() { 0.0 } else { 56.0 };
        let card = c.snapped(area.center(width, 22.0 + 30.0 + lines.max(18.0) + source + bar + below + 22.0));
        let shown = ui.glide_from(id("card"), 0.0, 1.0, 0.18);
        // Clicks on it do not reach the film.
        ui.touch(id("card"), card);
        ui.no_drag(card);
        let mut chosen = None;
        c.layer(card.inset(-40.0), 0.0, shown, || {
            style.shadow(c, card.moved(0.0, 8.0), style.offer, 26.0, 0.5);
            c.fill(card, style.offer, BAR.alpha(0.97));
            c.border(card, style.offer, t.popup_line, style.edge(c));
            let mut body = card.inset_xy(24.0, 22.0);
            let badge = Rect { h: 48.0, ..body.cut_left(48.0, 14.0) };
            c.fill(badge, style.panel, t.tint);
            c.icon(badge, self.glyph, 22.0, t.accent);
            c.text(body.cut_top(26.0, 4.0), self.title, HEADING, Align::Left, t.text);
            c.paragraph(body.cut_top(lines, 0.0), &self.text, BODY, Align::Left, t.dim, LINE, LINES);
            let source = body.cut_top(source, 0.0);
            if let Some((done, whole)) = self.progress {
                let mut rows = body.cut_top(bar, 0.0);
                rows.cut_top(12.0, 0.0);
                let line = rows.cut_top(5.0, 5.0);
                c.fill(line, 2.5, Color::WHITE.alpha(0.12));
                let part = if whole > 0 { (done as f32 / whole as f32).min(1.0) } else { 0.0 };
                let filled = Rect { w: (line.w * part).max(5.0), ..line };
                style.blend(c, filled, 2.5, (line.x, 0.0), (line.right(), 0.0), [t.glow1, t.glow2], t.accent);
                let said = match done {
                    0 => tr("연결하는 중…", "Connecting…").to_string(),
                    done if done < whole => format!("{} / {}", format_size(done), format_size(whole)),
                    _ => tr("압축을 푸는 중…", "Unpacking…").to_string(),
                };
                c.text(rows, &said, SMALL.tabular(), Align::Left, t.dim);
            }
            let mut row = Rect::new(card.x + 24.0, card.bottom() - 58.0, card.w - 48.0, 38.0);
            for (i, (answer, label)) in self.buttons.iter().enumerate() {
                let place = row.cut_right(ui.button_width(label, false).max(76.0), 8.0);
                let look = match answer {
                    Answer::Without | Answer::Stop => Look::Normal,
                    _ if i == 0 => Look::Primary,
                    _ => Look::Normal,
                };
                if ui.button(("card", *label), place, None, label, look) {
                    chosen = Some(*answer);
                }
            }
            if self.has_source {
                let mut line = Rect { y: source.y + 8.0, h: 20.0, ..source };
                // The keyboard gets to the buttons first.
                if ui.link("source", line.x, line.y, line.h, SOURCE.get(), SMALL) {
                    chosen = Some(Answer::Visit);
                }
                line.cut_left(c.text_width(SOURCE.get(), SMALL), 8.0);
                c.text(line, &format!("·  {}", update::about_ffmpeg()), SMALL, Align::Left, t.dim);
            }
        });
        chosen
    }
}

// ---- the page ----

pub struct Player {
    films: Films,
    at: usize,
    playback: Playback,
    captions: Captions,
    tools: Tools,
    waker: Waker,
    config: Config,
    /// In percent, and since when it has been something else than what is written down.
    volume: u32,
    volume_since: Option<f64>,
    /// The number of the film, see [`number_of`], and the place that is written down for it.
    number: u64,
    kept: Option<u32>,
    /// It has begun there, and nobody has been told yet.
    resumed: Option<u32>,
    /// Where it stands still, and since when.
    still: Option<(f64, f64)>,
    /// What it was before somebody turned it down to nothing.
    audible: u32,
    is_muted: bool,
    speed: f64,
    /// Parts of a notch that the wheel has turned.
    wheel: f32,
    /// Where the mouse has pulled the film to, from 0 to 1, as long as it holds on to it.
    pulled: Option<f32>,
    /// Since when nothing goes on.
    waits_since: Option<f64>,
    /// What a key has changed, and since when that can be read.
    note: Option<(String, f64)>,
    /// Whoever watches knows that ffmpeg helps.
    is_told: bool,
    bringing: Option<(Outcome, Arc<Progress>)>,
    /// Why ffmpeg did not come, and since when that can be read.
    regret: Option<(String, f64)>,
    /// Whether ffmpeg has come in some other way. That is asked when somebody comes back to this window.
    looking: Option<Task<bool>>,
    was_active: bool,
    /// Another program takes over, and whether nothing is left to be seen here then.
    opening: Option<(Outcome, bool)>,
    keeping: Option<Task<Result<String, String>>>,
    /// Subtitles that somebody has chosen in a dialog.
    picked: (Sender<PathBuf>, Receiver<PathBuf>),
    /// Another film that was dropped here, and the subtitles that came with it.
    coming: Option<(Task<Around>, Vec<PathBuf>)>,
    screen: Option<ScreenOn>,
    opened_at: Option<f64>,
    watch: Watch,
    /// How the controls were before they only came out for a mouse that is near.
    not_near: Controls,
    /// The window was opened in full screen for this, so leaving full screen means leaving.
    pub came_full: bool,
    ending: Option<Ending>,
    toast: Toast,
    menu: Option<Menu>,
    /// The subtitles in the menu as it was opened. More of them may have been found since then.
    listed: Vec<Which>,
    /// Shows what is known about the film.
    info: FactsView,
    /// That, and what it was made from.
    facts: Option<(facts::Film, Option<Rc<Movie>>, Facts)>,
    leave: Option<Leave>,
}

impl Player {
    /// Begins with the last one if there are not so many.
    pub fn new(films: Films, at: usize, config: &Config, waker: Waker) -> Player {
        Player::with(films, at, config, Tools::new(), waker)
    }

    fn with(mut films: Films, at: usize, config: &Config, tools: Tools, waker: Waker) -> Player {
        if films.entries.is_empty() {
            // Whoever asks for nothing is told that it cannot be played.
            films.entries.push(Entry { name: String::new(), size: 0, has_checksum: false, node: None, origin: Origin::File(PathBuf::new()) });
        }
        let at = at.min(films.entries.len() - 1);
        let origin = &films.entries[at].origin;
        let mut player = Player {
            playback: Playback::open(origin.clone(), config.video_room(), tools.find.clone(), waker),
            captions: Captions::find(origin, waker),
            films,
            at,
            tools,
            waker,
            config: config.clone(),
            volume: config.video_volume,
            volume_since: None,
            number: 0,
            kept: None,
            resumed: None,
            still: None,
            audible: if config.video_volume > 0 { config.video_volume } else { Config::default().video_volume },
            is_muted: false,
            speed: 1.0,
            wheel: 0.0,
            pulled: None,
            waits_since: None,
            note: None,
            is_told: false,
            bringing: None,
            regret: None,
            looking: None,
            was_active: true,
            opening: None,
            keeping: None,
            picked: channel(),
            coming: None,
            screen: None,
            opened_at: None,
            watch: Watch::new(false),
            not_near: Controls::Moving,
            came_full: false,
            ending: None,
            toast: Toast::default(),
            menu: None,
            listed: Vec::new(),
            info: FactsView::new(),
            facts: None,
            leave: None,
        };
        player.arrive();
        player
    }

    fn entry(&self) -> &Entry {
        &self.films.entries[self.at]
    }

    pub fn title(&self) -> String {
        self.entry().name.clone()
    }

    /// The film itself, if it lies on the disk.
    pub fn path(&self) -> Option<&Path> {
        match &self.entry().origin {
            Origin::File(path) => Some(path),
            Origin::Item { .. } => None,
        }
    }

    /// Where it is in the archive that is being shown.
    pub fn node(&self) -> Option<u32> {
        self.entry().node.filter(|_| self.films.archive.is_some())
    }

    /// As if there was no ffmpeg on this computer. A part of it comes when somebody wants that, and the rest never does.
    #[cfg(debug_assertions)]
    pub fn without_ffmpeg(films: Films, at: usize, config: &Config) -> Player {
        let bring = |progress: &Progress| {
            progress.whole.store(35 << 20, Ordering::Relaxed);
            progress.done.store(12 << 20, Ordering::Relaxed);
            while !progress.stop.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(String::new())
        };
        Player::with(films, at, config, Tools { find: Arc::new(|| None), bring: Arc::new(bring), ..Tools::new() }, Waker::none())
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        let is_learning = self.info.is_needed() && !self.playback.is_studied();
        is_learning || !matches!(self.playback.status(), Status::NeedsTool(_) | Status::Failed(_)) && self.playback.is_waiting()
    }

    /// The film lies behind the window, so nothing may cover it by itself.
    pub fn backdrop(&self) -> (Color, crate::theme::Theme) {
        (Color::CLEAR, DARK)
    }

    /// Goes by other settings from now on.
    pub fn adopt(&mut self, ui: &mut Ui, config: &Config) {
        if self.config == *config {
            return;
        }
        if self.config.video_volume != config.video_volume {
            (self.volume, self.is_muted, self.volume_since) = (config.video_volume, false, None);
            self.audible = if self.volume > 0 { self.volume } else { self.audible };
            self.apply_volume();
        }
        self.config = config.clone();
        ui.s.animating = true;
    }

    /// The window goes on with something else.
    pub fn remember(&mut self) {
        self.write_volume();
        self.keep_place();
        self.playback.pause();
        self.screen = None;
    }

    fn say(&mut self, ui: &mut Ui, text: &str) {
        self.toast.say(ui, text);
    }

    /// Something that a key changes several times in a row. It does not pop up anew every time.
    fn tell(&mut self, ui: &mut Ui, text: String) {
        self.note = Some((text, ui.s.time));
        ui.s.animating = true;
    }

    // ---- what is played ----

    /// Things that a new film does not know yet.
    fn arrive(&mut self) {
        self.apply_volume();
        self.playback.set_speed(self.speed);
        if let Some(path) = self.path().filter(|_| cfg!(not(test))) {
            config::add_recent(path);
        }
        self.number = number_of(self.entry());
        self.kept = if self.remembers() { (self.tools.recall)(self.number) } else { None };
        (self.resumed, self.still) = (self.kept, None);
        if let Some(seconds) = self.kept {
            self.playback.seek(seconds as f64);
        }
    }

    fn remembers(&self) -> bool {
        self.config.remember_video && !self.config.is_secret()
    }

    /// Writes down where to go on with this film the next time, or that there is no such place.
    fn keep_place(&mut self) {
        // Whoever leaves before there is anything to be seen has not been anywhere else.
        let Some(whole) = self.playback.duration().filter(|whole| *whole >= LONG && self.is_open() && self.remembers()) else { return };
        let place = place_to_keep(self.playback.time(), whole);
        if self.kept != place {
            self.kept = place;
            (self.tools.keep)(self.number, place);
        }
    }

    /// Whoever pauses it may not come back. A place that is only passed on the way to another one does not count.
    fn keep_place_when_still(&mut self, ui: &mut Ui) {
        if !self.is_open() || !self.playback.is_paused() {
            self.still = None;
            return;
        }
        let (now, time) = (ui.s.time, self.playback.time());
        let (_, since) = *self.still.get_or_insert((time, now));
        if self.still.is_some_and(|(place, _)| place != time) {
            self.still = Some((time, now));
            ui.wake_in(SETTLED);
        } else if now - since < SETTLED {
            ui.wake_in(SETTLED - (now - since));
        } else {
            self.keep_place();
        }
    }

    /// To another film.
    fn go(&mut self, ui: &mut Ui, to: usize) {
        if to >= self.films.entries.len() {
            return;
        }
        self.keep_place();
        self.at = to;
        self.stop_bringing();
        let origin = self.entry().origin.clone();
        self.playback = Playback::open(origin.clone(), self.config.video_room(), self.tools.find.clone(), self.waker);
        self.captions = Captions::find(&origin, self.waker);
        (self.pulled, self.waits_since, self.note, self.ending) = (None, None, None, None);
        // Whatever was asked for the last one and only comes now has nothing to do with this one.
        (self.is_told, self.looking, self.opening, self.picked, self.coming) = (false, None, None, channel(), None);
        (self.menu, self.facts) = (None, None);
        self.listed.clear();
        self.arrive();
        let name = shorten(&self.entry().name, 40);
        self.say(ui, &name);
    }

    fn go_by(&mut self, ui: &mut Ui, forward: bool) {
        match (forward, self.at) {
            (true, at) if at + 1 < self.films.entries.len() => self.go(ui, at + 1),
            (false, at) if at > 0 => self.go(ui, at - 1),
            _ => self.say(ui, if forward { tr("마지막 동영상입니다", "This is the last video") } else { tr("첫 동영상입니다", "This is the first video") }),
        }
    }

    /// It comes right out of an archive, and nobody has compared it with the checksum in there. Unpacking it does that.
    fn is_unchecked(&self) -> bool {
        self.entry().has_checksum && self.playback.is_direct()
    }

    fn is_open(&self) -> bool {
        matches!(self.playback.status(), Status::Running)
    }

    fn toggle(&mut self, ui: &mut Ui) {
        self.ending = None;
        if self.playback.is_paused() {
            self.playback.play();
        } else {
            self.playback.pause();
        }
        ui.s.animating = true;
    }

    fn seek(&mut self, ui: &mut Ui, time: f64) {
        if self.is_open() {
            self.ending = None;
            self.playback.seek(time);
            let position = self.position();
            self.tell(ui, position);
        }
    }

    fn step(&mut self, ui: &mut Ui, by: f64) {
        // After the end there is nothing.
        if by < 0.0 || !self.playback.is_over() {
            self.seek(ui, self.playback.time() + by);
        }
    }

    /// "12:34 / 1:23:45"
    fn position(&self) -> String {
        match self.playback.duration() {
            Some(whole) => format!("{} / {}", clock(self.playback.time(), whole), clock(whole, whole)),
            None => clock(self.playback.time(), 0.0),
        }
    }

    // ---- how loud and how fast ----

    fn apply_volume(&mut self) {
        // Ears do not hear half as much as half as loud.
        let loudness = (self.volume as f32 / 100.0).powi(2);
        self.playback.set_volume(loudness, self.is_muted);
    }

    fn set_volume(&mut self, ui: &mut Ui, volume: i32) {
        let volume = volume.clamp(0, 100) as u32;
        if volume != self.volume {
            self.volume_since = Some(ui.s.time);
        }
        (self.volume, self.is_muted) = (volume, false);
        self.apply_volume();
        ui.s.animating = true;
    }

    fn change_volume(&mut self, ui: &mut Ui, by: i32) {
        self.set_volume(ui, self.volume as i32 + by);
        self.tell(ui, trf!("소리 {}%", "Volume {}%", self.volume));
    }

    fn mute(&mut self, ui: &mut Ui) {
        if self.volume == 0 {
            // Nothing can be heard, whether it is muted or not.
            self.set_volume(ui, self.audible as i32);
        } else {
            self.is_muted = !self.is_muted;
            self.apply_volume();
        }
        self.tell(ui, if self.is_muted { tr("소리 끔", "Muted").to_string() } else { trf!("소리 {}%", "Volume {}%", self.volume) });
    }

    fn write_volume(&mut self) {
        if self.volume_since.take().is_some() {
            // Only now, because on its way down it was almost nothing for a moment.
            self.audible = if self.volume > 0 { self.volume } else { self.audible };
            self.config.video_volume = self.volume;
            write_down(|c| c.video_volume = self.volume);
        }
    }

    // ---- tracks with sound ----

    fn tell_sound(&mut self, ui: &mut Ui) {
        let sounds = self.playback.sounds();
        if let Some((at, track)) = self.playback.sound().and_then(|at| Some((at, sounds.get(at)?))) {
            self.say(ui, &trf!("오디오 · {}", "Audio · {}", name_of_sound(at, track)));
        }
    }

    fn next_sound(&mut self, ui: &mut Ui) {
        let count = self.playback.sounds().len();
        if count < 2 {
            return self.say(ui, tr("다른 오디오 트랙이 없습니다", "There is no other audio track"));
        }
        self.playback.choose_sound(self.playback.sound().map_or(0, |at| (at + 1) % count));
        self.tell_sound(ui);
    }

    // ---- subtitles ----

    /// Files that were dropped here. Returns them if they are nothing for this page.
    pub fn take(&mut self, files: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
        let is_subtitle = |file: &&PathBuf| subtitle::is_subtitle(&file.to_string_lossy()) && !file.is_dir();
        let (texts, others): (Vec<&PathBuf>, Vec<&PathBuf>) = files.iter().partition(is_subtitle);
        if texts.is_empty() {
            return Some(files);
        }
        let texts = texts.into_iter().cloned().collect();
        match others[..] {
            [] => self.bring(texts),
            // Another film, and what belongs to it.
            [film] if kind_of(&film.to_string_lossy()) == Kind::Video && film.is_file() => {
                let film = film.clone();
                self.coming = Some((Task::start(self.waker, move || Films::around(&film)), texts));
            }
            _ => return Some(files),
        }
        None
    }

    fn bring(&mut self, files: Vec<PathBuf>) {
        self.captions.bring(files);
        self.show_subtitles(true);
    }

    fn show_subtitles(&mut self, shown: bool) {
        if self.config.video_subtitles != shown {
            self.config.video_subtitles = shown;
            write_down(|c| c.video_subtitles = shown);
        }
    }

    fn tell_subtitles(&mut self, ui: &mut Ui) {
        let chosen = self.captions.choices().into_iter().find(|choice| choice.is_chosen);
        self.say(ui, &chosen.map_or(tr("자막을 켰습니다", "Subtitles on").to_string(), |choice| trf!("자막 · {}", "Subtitles · {}", shorten(&choice.label, 30))));
    }

    fn move_subtitles(&mut self, ui: &mut Ui, delay: f64) {
        if self.captions.choices().is_empty() {
            return self.say(ui, tr("맞출 자막이 없습니다", "There are no subtitles to adjust"));
        }
        self.captions.delay = delay;
        self.tell(ui, tell_delay(delay));
    }

    // ---- ffmpeg, and other programs ----

    fn stop_bringing(&mut self) {
        if let Some((_, progress)) = self.bringing.take() {
            progress.stop.cancel();
        }
        self.regret = None;
    }

    fn look_after_help(&mut self, ui: &mut Ui) {
        let need = match self.playback.status() {
            Status::NeedsTool(need) => Some(need),
            _ => None,
        };
        if let Some(result) = self.bringing.as_ref().and_then(|(task, _)| task.poll()) {
            self.bringing = None;
            match (result.unwrap_or(Err(CRASHED.get().into())), need) {
                (Ok(()), _) => self.playback.try_again(),
                (Err(text), Some(Need::Wish | Need::Track)) => {
                    self.playback.do_without();
                    self.say(ui, text.lines().next().unwrap_or_default());
                }
                (Err(text), _) => self.regret = Some((text, ui.s.time)),
            }
        }
        if let Some((_, since)) = self.regret.as_ref().filter(|_| need.is_some()) {
            let left = REGRET - (ui.s.time - since);
            if left <= 0.0 {
                self.regret = None;
                self.open_elsewhere(true);
            } else {
                ui.wake_in(left);
            }
        }
        if self.bringing.is_some() {
            ui.wake_in(0.1);
        }
        let was_active = std::mem::replace(&mut self.was_active, ui.s.active_window);
        let is_asked = need.is_some() && self.bringing.is_none() && self.regret.is_none();
        if ui.s.active_window && !was_active && is_asked {
            let find = self.tools.find.clone();
            self.looking = Some(Task::start(self.waker, move || find().is_some()));
        }
        if let Some(found) = self.looking.as_ref().and_then(Task::poll) {
            self.looking = None;
            if found.unwrap_or(false) && is_asked {
                self.playback.try_again();
            }
        }
    }

    /// Windows knows a program for it. `leaves` says that there is nothing left to be seen here then.
    fn open_elsewhere(&mut self, leaves: bool) {
        self.playback.pause();
        let Entry { origin, node, .. } = self.entry();
        match origin {
            Origin::File(path) => {
                let (open, path) = (self.tools.open.clone(), path.clone());
                self.opening = Some((Task::start(self.waker, move || open(&path)), leaves));
            }
            // It has to come out of the archive first, which can be seen in the listing.
            Origin::Item { .. } => self.leave = node.map(Leave::Elsewhere),
        }
    }

    fn answer(&mut self, ui: &mut Ui, answer: Answer) {
        ui.s.animating = true;
        match answer {
            Answer::Bring => {
                self.regret = None;
                let (Tools { find, bring, .. }, progress) = (self.tools.clone(), Arc::<Progress>::default());
                let own = progress.clone();
                // It may have come in the meantime.
                let get = move || if find().is_some() { Ok(()) } else { bring(&own) };
                self.bringing = Some((Task::start(self.waker, get), progress));
            }
            Answer::Elsewhere => {
                self.regret = None;
                self.open_elsewhere(true);
            }
            Answer::Without => self.playback.do_without(),
            Answer::Stop => self.stop_bringing(),
            Answer::Visit => ui.later(|_| shell::open_address(update::FFMPEG_PAGE)),
        }
    }

    fn card(&self) -> Option<Card> {
        let card = |glyph, title, text: &str, buttons: &[(Answer, &'static str)]| {
            Some(Card { glyph, title, text: text.to_string(), progress: None, has_source: false, buttons: buttons.to_vec() })
        };
        if self.opening.as_ref().is_some_and(|(_, leaves)| *leaves) {
            return card(icon::EXPORT, tr("기본 앱으로 여는 중입니다", "Opening in the default app"), tr("Windows에 정해 둔 프로그램이 곧 열립니다.", "The program chosen in Windows will open shortly."), &[]);
        }
        let need = match self.playback.status() {
            Status::Failed(reason) => return card(icon::WARNING, tr("재생하지 못했습니다", "Could not play it"), reason, &[(Answer::Elsewhere, tr("기본 앱으로 열기", "Open in default app"))]),
            Status::NeedsTool(need) => need,
            _ => return None,
        };
        if let Some((_, progress)) = &self.bringing {
            let done = progress.done.load(Ordering::Relaxed);
            let card = card(icon::DOWNLOAD, tr("FFmpeg를 받는 중입니다", "Downloading FFmpeg"), tr("다 받으면 바로 재생합니다.", "It plays as soon as this is done."), &[(Answer::Stop, tr("취소", "Cancel"))])?;
            return Some(Card { progress: Some((done, progress.whole.load(Ordering::Relaxed))), ..card });
        }
        if let Some((reason, _)) = &self.regret {
            let text = trf!("{reason}\n기본 앱으로 엽니다.", "{reason}\nIt will be opened in the default app.");
            return card(icon::WARNING, tr("FFmpeg를 받지 못했습니다", "Could not download FFmpeg"), &text, &[(Answer::Elsewhere, tr("지금 열기", "Open now")), (Answer::Stop, tr("취소", "Cancel"))]);
        }
        let bring = (Answer::Bring, tr("받아서 바로 재생", "Download and play"));
        let elsewhere = (Answer::Elsewhere, tr("기본 앱으로 열기", "Open in default app"));
        let card = match need {
            Need::Everything => {
                let text = tr("재생을 돕는 프로그램 FFmpeg를 받으면 여기서 바로 볼 수 있습니다. 한 번만 받으면 됩니다.", "With FFmpeg, a program that helps with playback, you can watch it right here. It only has to be downloaded once.");
                card(icon::FILM, tr("Windows가 모르는 형식입니다", "Windows does not know this format"), text, &[bring, elsewhere])
            }
            Need::Sound => {
                let text = tr("화면은 나오지만 소리가 나지 않습니다. 재생을 돕는 프로그램 FFmpeg를 받으면 소리도 들을 수 있습니다. 한 번만 받으면 됩니다.", "There is a picture but no sound. With FFmpeg, a program that helps with playback, you can hear it too. It only has to be downloaded once.");
                card(icon::MUTED, tr("Windows가 모르는 소리 형식입니다", "Windows does not know this sound format"), text, &[bring, elsewhere, (Answer::Without, tr("소리 없이 보기", "Watch without sound"))])
            }
            Need::Wish => {
                let text = tr("재생을 돕는 프로그램 FFmpeg가 이 컴퓨터에 없습니다. 받으면 FFmpeg로 다시 엽니다. 한 번만 받으면 됩니다.", "FFmpeg, a program that helps with playback, is not on this computer. Download it to open the video again with it. It only has to be downloaded once.");
                card(icon::FILM, tr("FFmpeg가 없습니다", "FFmpeg is missing"), text, &[bring, elsewhere, (Answer::Without, tr("그대로 보기", "Watch as it is"))])
            }
            Need::Track => {
                let text = tr("고른 오디오 트랙은 Windows가 모르는 소리 형식입니다. 재생을 돕는 프로그램 FFmpeg를 받으면 들을 수 있습니다. 한 번만 받으면 됩니다.", "Windows does not know the sound format of this audio track. With FFmpeg, a program that helps with playback, you can hear it. It only has to be downloaded once.");
                card(icon::MUSIC, tr("Windows가 모르는 오디오 트랙입니다", "Windows does not know this audio track"), text, &[bring, elsewhere, (Answer::Without, tr("그대로 보기", "Watch as it is"))])
            }
        }?;
        Some(Card { has_source: true, ..card })
    }

    // ---- every frame ----

    /// `shown` says how much of the page is there already, and `below` whether there is a listing to go back to.
    pub fn frame(&mut self, ui: &mut Ui, shown: f32, below: bool) -> Option<Leave> {
        let theme = std::mem::replace(&mut ui.t, DARK);
        self.draw(ui, shown, below);
        ui.t = theme;
        self.leave.take()
    }

    /// Everything that has happened since the last frame.
    fn update(&mut self, ui: &mut Ui) {
        let now = ui.s.time;
        if self.opened_at.is_none() {
            self.opened_at = Some(now);
            self.watch.start(ui, self.config.controls_time as f64 / 10.0);
            ui.reset_motion(id("middle"));
            if config::is_private() {
                self.say(ui, chrome::PRIVATE.get());
            }
        }
        for news in self.playback.update() {
            match news {
                News::Helped if self.playback.need() == Need::Wish => self.say(ui, tr("FFmpeg로 다시 열었습니다", "Opened again with FFmpeg")),
                News::Helped if std::mem::replace(&mut self.is_told, true) => {}
                News::Helped if matches!(self.playback.need(), Need::Sound | Need::Track) => self.say(ui, tr("Windows가 모르는 소리 형식이라 FFmpeg로 재생합니다", "Windows does not know this sound format, so FFmpeg plays it")),
                News::Helped => self.say(ui, tr("Windows가 모르는 형식이라 FFmpeg로 재생합니다", "Windows does not know this format, so FFmpeg plays it")),
                News::Says(text) => self.say(ui, &text),
                News::Ended if self.config.video_loop => self.playback.play(),
                News::Ended => self.ending = (self.at + 1 < self.films.entries.len()).then(|| Ending::new(ui, true)),
            }
        }
        if let Some(found) = self.coming.as_ref().and_then(|(task, _)| task.poll()) {
            let texts = self.coming.take().map(|(_, texts)| texts).unwrap_or_default();
            if let Ok(Ok((films, at))) = found {
                self.films = films;
                self.go(ui, at);
                self.bring(texts);
            } else {
                self.say(ui, tr("동영상을 열지 못했습니다", "Could not open the video"));
            }
        }
        while let Ok(path) = self.picked.1.try_recv() {
            self.bring(vec![path]);
        }
        if let Some(text) = self.captions.update(self.playback.helper(), self.config.video_subtitles) {
            self.say(ui, text);
        }
        if let Some(result) = self.keeping.as_ref().and_then(Task::poll) {
            self.keeping = None;
            let (Ok(text) | Err(text)) = result.unwrap_or(Err(CRASHED.get().into()));
            self.say(ui, &text);
        }
        if let Some((result, leaves)) = self.opening.as_ref().and_then(|(task, leaves)| Some((task.poll()?, *leaves))) {
            self.opening = None;
            match result.unwrap_or(Err(CRASHED.get().into())) {
                Ok(()) if leaves => self.leave = Some(Leave::Back),
                Ok(()) => self.say(ui, tr("기본 앱으로 열었습니다", "Opened in the default app")),
                Err(text) => self.say(ui, &text),
            }
        }
        self.look_after_help(ui);
        if let Some(seconds) = self.resumed.take_if(|_| matches!(self.playback.status(), Status::Running)) {
            self.say(ui, &trf!("{}부터 이어서 재생", "Resumed from {}", clock(seconds as f64, 0.0)));
        }
        self.keep_place_when_still(ui);
        match self.volume_since.map(|since| SETTLED - (now - since)) {
            Some(left) if left > 0.0 => ui.wake_in(left),
            _ => self.write_volume(),
        }
        let keeps_on = self.playback.is_running() && self.playback.has_pictures();
        self.screen = keeps_on.then(|| self.screen.take().unwrap_or_else(ScreenOn::new));
    }

    fn draw(&mut self, ui: &mut Ui, flight: f32, below: bool) {
        self.update(ui);
        let blocked = ui.is_blocked();
        ui.block(blocked || self.menu.is_some() || flight < 1.0);
        self.info.begin(ui, flight);
        let (c, view, area) = (ui.c, ui.stage(), self.film_area(ui));
        // It is behind the window, and can be seen where nothing is drawn.
        if flight >= 1.0 && self.playback.show(c, area) {
            c.fill(Rect { h: area.y - view.y, ..view }, 0.0, Color::BLACK);
            c.fill(Rect { y: area.bottom(), h: view.bottom() - area.bottom(), ..view }, 0.0, Color::BLACK);
        } else {
            c.fill(ui.window(), 0.0, Color::BLACK.fade(flight));
        }
        self.mouse(ui, view);
        self.keys(ui);

        let (when, seconds) = (self.config.video_controls, self.config.controls_time as f64 / 10.0);
        // They stay as long as the mouse holds on to one of them.
        let shown = self.watch.follow(ui, when, seconds, FOOT, self.menu.is_some() || self.pulled.is_some());
        let (head, foot, out) = (shown.head * flight, shown.foot * flight, self.watch.out);
        if flight >= 1.0 {
            if let Some(text) = self.captions.at(self.playback.time()).filter(|_| self.config.video_subtitles && self.is_open()) {
                let lift = if when == Controls::Always { 0.0 } else { (FOOT - 22.0) * foot };
                subtitle::draw(c, area, lift, &text, self.config.subtitle_size);
            }
            self.middle(ui, area, if when == Controls::Near { out.foot } else { !shown.at_rest });
        }
        self.draw_note(ui, view);
        self.show_facts(ui, flight);
        // Neither of them is clickable while it fades out.
        let is_blocked = ui.is_blocked();
        if head >= 0.01 {
            ui.block(is_blocked || !out.head);
            self.head(ui, view, head, below);
        }
        if foot >= 0.01 {
            ui.block(is_blocked || !out.foot);
            self.lower_controls(ui, view, foot);
        } else if self.pulled.take().is_some() {
            self.playback.hold(false);
        }
        ui.block(is_blocked);
        match self.card().filter(|_| flight >= 1.0) {
            Some(card) => {
                if let Some(answer) = card.frame(ui, area) {
                    self.answer(ui, answer);
                }
            }
            None => ui.reset_motion(id("card")),
        }
        ui.block(blocked);
        self.overlays(ui);
        self.wake(ui, foot);
    }

    /// When there will be something new to be seen without anybody doing anything.
    fn wake(&self, ui: &mut Ui, foot: f32) {
        for seconds in [self.playback.wakes_in(), self.captions.wakes_in(self.config.video_subtitles)].into_iter().flatten() {
            ui.wake_in(seconds as f64);
        }
        if !self.playback.is_running() {
            return;
        }
        let time = self.playback.time();
        if let Some(change) = self.captions.changes_in(time).filter(|_| self.config.video_subtitles) {
            ui.wake_in((change / self.speed).max(0.01));
        }
        if foot > 0.0 {
            // The clock, and the line below it.
            let second = 1.0 - time.fract();
            let pixel = self.playback.duration().unwrap_or(f64::MAX) / (ui.window().w * ui.c.scale) as f64;
            ui.wake_in((second.min(pixel) / self.speed).max(1.0 / 30.0));
        }
    }

    /// Where the film is. Controls that never go away do not cover it.
    fn film_area(&self, ui: &Ui) -> Rect {
        let mut area = ui.stage();
        if self.config.video_controls == Controls::Always && area.h > 320.0 {
            area.cut_top(HEAD, 0.0);
            area.cut_bottom(FOOT - 18.0, 0.0);
        }
        ui.c.snapped(area)
    }

    // ---- what is known about it ----

    /// What everybody can see without looking into the file.
    fn outlines(&self) -> facts::Film {
        let entry = self.entry();
        let (place, in_archive) = match (&entry.origin, &self.films.archive) {
            (Origin::File(path), _) => (path.parent().unwrap_or(Path::new("")).to_path_buf(), false),
            // One that lies in another archive has only been put somewhere for a moment.
            (_, Some(archive)) if self.films.is_inside => (archive.file_name().unwrap_or_default().into(), true),
            (_, archive) => (archive.clone().unwrap_or_default(), true),
        };
        let player = match self.playback.status() {
            Status::Running if self.playback.is_helped() => "FFmpeg",
            Status::Running => "Windows",
            _ => "",
        };
        let choices = self.captions.choices().into_iter();
        facts::Film {
            name: entry.name.clone(),
            place,
            in_archive,
            bytes: entry.size,
            pixels: self.playback.picture_size(),
            duration: self.playback.duration(),
            player,
            beside: choices.filter(|choice| matches!(choice.which, Which::File(_))).map(|choice| (choice.label, choice.detail)).collect(),
        }
    }

    fn show_facts(&mut self, ui: &mut Ui, flight: f32) {
        if !self.info.is_needed() {
            return;
        }
        let (film, movie) = (self.outlines(), self.playback.study());
        if !self.playback.is_studied() {
            // More of it may come out of the archive while nothing else happens.
            ui.wake_in(0.3);
        }
        let is_same = |own: &Option<Rc<Movie>>| own.as_ref().map(Rc::as_ptr) == movie.as_ref().map(Rc::as_ptr);
        if !self.facts.as_ref().is_some_and(|(own, known, _)| *own == film && is_same(known)) {
            let facts = Facts::of_film(&film, movie.as_deref());
            self.facts = Some((film, movie, facts));
        }
        let Some((_, _, facts)) = &self.facts else { return };
        if let Some(copied) = self.info.frame(ui, facts, flight) {
            let text = copied.take();
            self.say(ui, &text);
        }
    }

    fn toggle_fullscreen(&mut self, ui: &mut Ui) {
        ui.s.set_fullscreen = Some(!ui.s.fullscreen);
        // From now on it is what the user wants.
        self.came_full = false;
    }

    // ---- mouse and keys ----

    fn mouse(&mut self, ui: &mut Ui, view: Rect) {
        let touch = ui.touch(id("film"), below_title(view));
        if ui.is_blocked() {
            return;
        }
        if touch.double {
            self.toggle_fullscreen(ui);
        }
        self.wheel -= std::mem::take(&mut ui.s.input.wheel);
        let notches = self.wheel.trunc();
        if notches != 0.0 {
            self.wheel -= notches;
            self.change_volume(ui, notches as i32 * LOUDER);
        }
        if std::mem::take(&mut ui.s.input.back) {
            self.go_by(ui, false);
        }
        if std::mem::take(&mut ui.s.input.forward) {
            self.go_by(ui, true);
        }
        if std::mem::take(&mut ui.s.input.middle) {
            match self.config.middle_click {
                MiddleClick::FullScreen => self.toggle_fullscreen(ui),
                MiddleClick::Close => self.leave = Some(Leave::Back),
                MiddleClick::Nothing | MiddleClick::Actual => {}
            }
        }
        if std::mem::take(&mut ui.s.input.right) {
            let at = ui.s.input.mouse;
            self.open_menu(Rect::new(at.0, at.1, 0.0, 0.0), ui.s.topmost);
        }
    }

    fn keys(&mut self, ui: &mut Ui) {
        if ui.is_blocked() {
            return;
        }
        // The button that has the keyboard needs these itself.
        let is_free = ui.s.focus.is_none();
        if is_free && ui.key_once(VK_SPACE) {
            self.toggle(ui);
        }
        if ui.key_once(VK_F) || ui.key_once(VK_F11) || is_free && ui.key_once(VK_RETURN) {
            self.toggle_fullscreen(ui);
        }
        for (key, by) in [(VK_LEFT, -1.0), (VK_RIGHT, 1.0)] {
            if ui.key_shift(key) {
                self.step(ui, by * LEAP);
            } else if ui.key(key) {
                self.step(ui, by * STEP);
            }
        }
        for (key, by) in [(VK_UP, LOUDER), (VK_DOWN, -LOUDER)] {
            if ui.key(key) {
                self.change_volume(ui, by);
            }
        }
        // The keyboard needs it to get to the buttons of a question.
        if self.card().is_none() && factsview::is_wanted(ui) {
            if let Some(hint) = self.info.next(ui, self.config.tab_key) {
                self.say(ui, hint);
            }
        }
        if ui.key_once(VK_M) {
            self.mute(ui);
        }
        if ui.key(VK_HOME) {
            self.seek(ui, 0.0);
        }
        for (key, forward) in [(VK_PRIOR, false), (VK_NEXT, true)] {
            if ui.key_once(key) {
                self.go_by(ui, forward);
            }
        }
        if ui.key_shift(VK_C) {
            self.captions.choose_next();
            if self.captions.choices().is_empty() {
                self.say(ui, tr("찾은 자막이 없습니다", "No subtitles found"));
            } else {
                self.show_subtitles(true);
                self.tell_subtitles(ui);
            }
        }
        for (key, by) in [(VK_OEM_COMMA, NUDGE), (VK_OEM_PERIOD, -NUDGE)] {
            if ui.key(key) {
                self.move_subtitles(ui, self.captions.delay + by);
            }
        }
        if ui.key_once(VK_A) {
            self.next_sound(ui);
        }
        for (key, command) in [(VK_C, command::SUBTITLES), (VK_H, command::NEAR), (VK_R, command::REPEAT), (VK_L, command::KEEP)] {
            if ui.key_once(key) {
                self.command(ui, command);
            }
        }
        if ui.key_once(VK_ESCAPE) {
            if self.ending.is_some() {
                self.ending = None;
            } else if self.bringing.is_some() || self.regret.is_some() {
                self.stop_bringing();
            } else if ui.s.fullscreen && !self.came_full {
                ui.s.set_fullscreen = Some(false);
            } else {
                self.leave = Some(Leave::Back);
            }
        }
        if ui.key_with(VK_LEFT, false, true) {
            self.leave = Some(Leave::Back);
        }
        if ui.key(VK_G) {
            self.leave = Some(Leave::Overview);
        }
        if ui.key_with(VK_W, true, false) {
            ui.s.close = true;
        }
        if chrome::wants_pin(ui) {
            self.command(ui, command::PIN);
        }
        ui.s.input.text.clear();
    }

    // ---- menus ----

    fn open_menu(&mut self, anchor: Rect, is_pinned: bool) {
        let (is_open, is_helped) = (self.is_open(), self.playback.is_helped());
        let can_change = is_open && (!is_helped || self.playback.need() == Need::Wish);
        let mut items = vec![
            MenuItem::new(command::HELP, Some(icon::REFRESH), tr("FFmpeg로 다시 열기", "Open again with FFmpeg")).checked(is_helped).enabled(can_change),
            MenuItem::new(command::ELSEWHERE, Some(icon::EXPORT), tr("기본 앱으로 열기", "Open in default app")),
            MenuItem::new(command::KEEP, Some(icon::HEART), tr("현재 화면 찜하기", "Add this frame to favorites")).hint("L").enabled(is_open && self.playback.has_pictures()),
        ];
        if !self.films.is_inside {
            let label = if self.films.archive.is_some() { tr("압축파일 위치 열기", "Show archive in Explorer") } else { tr("파일 위치 열기", "Show file in Explorer") };
            items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER_OPEN), label));
        }
        items.push(self.info.entry(command::FACTS, self.config.tab_key));
        items.push(MenuItem::separator());
        if self.playback.sounds().len() > 1 {
            items.push(MenuItem::new(command::SOUNDS, Some(icon::MUSIC), tr("오디오 트랙…", "Audio track…")).hint("A"));
        }
        items.push(MenuItem::new(command::OPEN, Some(icon::SUBTITLES), tr("자막 열기…", "Open subtitles…")));
        items.push(MenuItem::new(command::SUBTITLES, None, tr("자막 보기", "Show subtitles")).hint("C").checked(self.config.video_subtitles));
        items.push(MenuItem::new(command::REPEAT, None, tr("반복 재생", "Repeat")).hint("R").checked(self.config.video_loop));
        let is_near = self.config.video_controls == Controls::Near;
        items.push(MenuItem::new(command::NEAR, None, tr("가까이 가면 도구 보이기", "Show tools near the edges")).hint("H").checked(is_near));
        items.push(chrome::pin_entry(command::PIN, is_pinned));
        items.push(MenuItem::new(command::SETTINGS, Some(icon::SETTINGS), tr("설정…", "Settings…")));
        self.menu = Some(Menu::below(anchor, items));
    }

    fn open_speeds(&mut self, anchor: Rect) {
        let item = |(i, speed): (usize, &f64)| MenuItem::new(command::SPEED + i as u32, None, format!("{speed}x")).checked(*speed == self.speed);
        self.menu = Some(Menu::below(anchor, SPEEDS.iter().enumerate().map(item).collect()));
    }

    fn open_sounds(&mut self, ui: &Ui, anchor: Rect) {
        let (sounds, chosen) = (self.playback.sounds(), self.playback.sound());
        // A gets to those that have no room here.
        let room = ((ui.window().h - 60.0) / 21.0) as usize;
        let item = |(at, track): (usize, &Track)| {
            // Without a language, the title is its name already.
            let title = if track.language.is_empty() { String::new() } else { shorten(&track.title, 28) };
            MenuItem::new(command::SOUND + at as u32, None, name_of_sound(at, track)).hint(&title).checked(chosen == Some(at))
        };
        self.menu = Some(Menu::below(anchor, sounds.iter().enumerate().take(room.max(4)).map(item).collect()));
    }

    fn open_subtitles(&mut self, ui: &Ui, anchor: Rect) {
        let choices = self.captions.choices();
        let mut items = vec![MenuItem::new(command::SUBTITLES, None, tr("자막 보기", "Show subtitles")).hint("C").checked(self.config.video_subtitles), MenuItem::separator()];
        if choices.is_empty() {
            items.push(MenuItem::new(0, None, tr("찾은 자막이 없습니다", "No subtitles found")).enabled(false));
        }
        // Some films have dozens of them. Shift+C still gets to those that have no room here.
        let room = ((ui.window().h - 60.0) / 21.0) as usize;
        self.listed = choices.iter().map(|choice| choice.which).collect();
        for (i, choice) in choices.iter().enumerate().take(room.saturating_sub(6).max(4)) {
            let item = MenuItem::new(command::TRACK + i as u32, None, shorten(&choice.label, 30));
            items.push(item.hint(&shorten(&choice.detail, 28)).checked(choice.is_chosen));
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new(command::LATER, None, tr("0.5초 느리게", "0.5 s later")).hint(",").enabled(!choices.is_empty()));
        items.push(MenuItem::new(command::SOONER, None, tr("0.5초 빠르게", "0.5 s earlier")).hint(".").enabled(!choices.is_empty()));
        if self.captions.delay != 0.0 {
            items.push(MenuItem::new(command::IN_TIME, None, tr("싱크 되돌리기", "Reset timing")).hint(&trf!("{:+}초", "{:+} s", self.captions.delay)));
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new(command::OPEN, Some(icon::FOLDER_OPEN), tr("자막 열기…", "Open subtitles…")));
        self.menu = Some(Menu::below(anchor, items));
    }

    fn command(&mut self, ui: &mut Ui, command: u32) {
        ui.s.animating = true;
        match command {
            command::HELP => {
                let is_helped = self.playback.is_helped();
                self.playback.let_help(!is_helped);
                if is_helped {
                    self.say(ui, tr("FFmpeg 없이 재생합니다", "Playing without FFmpeg"));
                }
            }
            command::ELSEWHERE => self.open_elsewhere(false),
            command::KEEP => self.keep(ui),
            command::FACTS => self.info.toggle(ui),
            command::PIN => {
                let text = chrome::toggle_pin(ui);
                self.say(ui, text);
            }
            command::SOUNDS => {
                let at = ui.s.input.mouse;
                self.open_sounds(ui, Rect::new(at.0, at.1, 0.0, 0.0));
            }
            command::REVEAL => {
                if let Some(path) = self.path().or(self.films.archive.as_deref()) {
                    shell::show_in_explorer(path);
                }
            }
            command::REPEAT => {
                let repeats = !self.config.video_loop;
                self.config.video_loop = repeats;
                write_down(|c| c.video_loop = repeats);
                self.say(ui, if repeats { tr("끝나면 처음부터 다시 재생합니다", "Starts over when it ends") } else { tr("끝나면 멈춥니다", "Stops when it ends") });
            }
            command::NEAR => {
                let before = self.config.video_controls;
                let next = if before == Controls::Near { self.not_near } else { Controls::Near };
                if before != Controls::Near {
                    self.not_near = before;
                }
                self.config.video_controls = next;
                write_down(|c| c.video_controls = next);
                // Whoever chooses this wants to see how they go away.
                self.watch.rest(ui);
                self.say(ui, chrome::explain(next));
            }
            command::SETTINGS => {
                // The dialog begins with what is written down.
                self.write_volume();
                self.leave = Some(Leave::Settings);
            }
            command::SUBTITLES if self.config.video_subtitles => {
                self.show_subtitles(false);
                self.say(ui, tr("자막을 껐습니다", "Subtitles off"));
            }
            command::SUBTITLES => {
                self.show_subtitles(true);
                self.tell_subtitles(ui);
            }
            command::LATER => self.move_subtitles(ui, self.captions.delay + NUDGE),
            command::SOONER => self.move_subtitles(ui, self.captions.delay - NUDGE),
            command::IN_TIME => self.move_subtitles(ui, 0.0),
            command::OPEN => {
                let (sender, waker) = (self.picked.0.clone(), self.waker);
                let beside = self.path().or(self.films.archive.as_deref().filter(|_| !self.films.is_inside));
                let folder = beside.and_then(Path::parent).map(Path::to_path_buf);
                ui.later(move |hwnd| {
                    if let Some(path) = shell::pick_subtitles(hwnd, folder.as_deref()) {
                        let _ = sender.send(path);
                        waker.wake();
                    }
                });
            }
            track if track >= command::TRACK => {
                let which = self.listed.get((track - command::TRACK) as usize);
                if which.is_some_and(|which| self.captions.choose(*which)) {
                    self.show_subtitles(true);
                    self.tell_subtitles(ui);
                } else {
                    self.say(ui, tr("자막 목록이 바뀌었습니다. 다시 골라 주세요", "The list of subtitles has changed. Please choose again"));
                }
            }
            sound if sound >= command::SOUND => {
                self.playback.choose_sound((sound - command::SOUND) as usize);
                self.tell_sound(ui);
            }
            speed if speed >= command::SPEED => {
                self.speed = SPEEDS.get((speed - command::SPEED) as usize).copied().unwrap_or(1.0);
                self.playback.set_speed(self.speed);
            }
            _ => {}
        }
    }

    /// Puts what can be seen right now into the folder of favorites.
    fn keep(&mut self, ui: &mut Ui) {
        if self.playback.is_waiting() {
            // What can be seen is still the old place, and the time is the new one already.
            return self.say(ui, tr("화면이 바뀌는 중입니다 · 잠시 뒤에 다시 찜해 주세요", "The picture is just changing · please try again in a moment"));
        }
        let Some(pixels) = self.playback.picture() else { return self.say(ui, tr("찜할 화면이 아직 없습니다", "There is no frame to add yet")) };
        let name = name_of_picture(&self.entry().name, self.playback.time());
        let (sender, receiver) = channel::<PathBuf>();
        let alive = StayAlive::new();
        self.keeping = Some(Task::start(self.waker, move || {
            let _alive = alive;
            // Ends without an answer when nobody chooses a folder.
            let folder = receiver.recv().map_err(|_| String::new())?;
            let _imaging = ImagingThread::new();
            let data = gfx::png(&pixels).map_err(|e| trf!("찜하지 못했습니다: {}", "Could not add it to favorites: {}", e.message()))?;
            let is_new = keep::copy_to(&folder, &name, None, &data)?;
            let place = shorten(&title_of(&folder, false), 24);
            Ok(if is_new { trf!("찜했습니다 · {place}", "Added to favorites · {place}") } else { trf!("이미 찜한 화면입니다 · {place}", "Already in favorites · {place}") })
        }));
        // Another window may have asked for it by now.
        if let Some(folder) = Config::load().favorites {
            let _ = sender.send(folder);
        } else {
            ui.later(move |hwnd| {
                if let Some(folder) = shell::pick_folder(hwnd, tr("찜한 사진을 모을 폴더", "Folder for favorite pictures"), shell::pictures().as_deref()) {
                    write_down(|c| c.favorites = Some(folder.clone()));
                    let _ = sender.send(folder);
                }
            });
        }
    }

    // ---- in the middle, and on top of everything ----

    /// Something that turns while nothing goes on, a large button while the film stands still, and what stands for a film
    /// that can only be heard. `is_wanted` says whether anybody looks for the button.
    fn middle(&mut self, ui: &mut Ui, area: Rect, is_wanted: bool) {
        let (c, t, now) = (ui.c, ui.t, ui.s.time);
        let (center, is_open) = ((area.cx(), area.cy()), self.is_open());
        if is_open && !self.playback.has_pictures() {
            let tile = Rect::new(center.0 - 44.0, center.1 - 142.0, 88.0, 88.0);
            c.fill(tile, 22.0, Color::WHITE.alpha(0.06));
            c.icon(tile, icon::MUSIC, 36.0, t.dim);
            c.text(Rect::new(area.x + 24.0, center.1 + 48.0, area.w - 48.0, 24.0), &self.entry().name, STRONG, Align::Center, t.dim);
        }

        self.waits_since = self.playback.is_waiting().then(|| self.waits_since.unwrap_or(now));
        if let Some(waited) = self.waits_since.map(|since| now - since) {
            // Most of the time it is over before anybody has noticed.
            const PATIENCE: f64 = 0.4;
            if waited < PATIENCE {
                ui.wake_in(PATIENCE - waited);
            } else {
                c.circle(center, 30.0, BAR.alpha(0.72));
                ui.spinner(center, 13.0);
                if let Some(part) = self.playback.unpacked().filter(|_| waited > 1.0) {
                    let what = if self.playback.is_on_disk() { tr("임시 파일에 푸는 중", "Extracting to a temporary file") } else { tr("압축을 푸는 중", "Extracting") };
                    pill(ui, center.1 + 60.0, &format!("{what} · {}%", (part * 100.0) as u32), chrome::ON_PICTURES, 1.0);
                }
            }
        }

        let is_still = is_open && self.playback.is_paused() && self.waits_since.is_none() && self.ending.is_none();
        let is_out = is_still && is_wanted;
        let shown = ui.glide(id("middle"), is_out as u8 as f32, 0.16);
        if shown < 0.01 {
            return;
        }
        let blocked = ui.is_blocked();
        ui.block(blocked || !is_out);
        let button = area.center(72.0, 72.0);
        let touch = ui.touch(id("middle"), button);
        ui.block(blocked);
        if touch.hovered {
            ui.s.cursor = Cursor::Hand;
        }
        let lit = ui.glide(id("middle") ^ 1, touch.hovered as u8 as f32, 0.16);
        c.circle(center, 36.0 + ui.style.grow(1.5 * lit), BAR.alpha((0.74 + 0.16 * lit) * shown));
        c.ring(center, 36.0 + ui.style.grow(1.5 * lit), Color::WHITE.alpha(0.16 * shown), 1.0);
        c.icon(button, if self.playback.is_over() { icon::RETURN } else { icon::PLAY }, 26.0, t.text.fade(shown));
        if touch.clicked {
            self.toggle(ui);
        }
    }

    /// At the upper edge, because subtitles are at the lower one. Messages come below it.
    fn draw_note(&mut self, ui: &mut Ui, view: Rect) {
        let Some((text, since)) = &self.note else { return };
        let left = 1.0 - (ui.s.time - since);
        if left <= 0.0 {
            self.note = None;
            return;
        }
        // It fades out in the end, or is simply gone.
        let (shown, fade) = if ui.style.static_mode { (1.0, 0.0) } else { ((left as f32 * 5.0).min(1.0), 0.2) };
        pill(ui, view.y + HEAD + 30.0, text, chrome::ON_PICTURES, shown);
        ui.wake_in((left - fade).max(1.0 / 60.0));
    }

    fn overlays(&mut self, ui: &mut Ui) {
        if let (Some(ending), Some(next)) = (&mut self.ending, self.films.entries.get(self.at + 1)) {
            let offer = Offer { glyph: icon::FILM, label: tr("이어 보기", "Continue"), title: &next.name, detail: tr("다음 동영상입니다", "Next video") };
            match ending.frame(ui, ui.window().bottom() - FOOT, 0.97, &offer) {
                Some(true) => self.go(ui, self.at + 1),
                Some(false) => self.ending = None,
                None => {}
            }
        }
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
        self.info.take_back(ui, &mut self.toast);
        // Subtitles are where they would be otherwise.
        self.toast.frame_at(ui, ui.window().y + HEAD + 74.0, chrome::ON_PICTURES);
    }

    // ---- controls ----

    /// Darkens the film behind the controls towards an edge of the window, or all of it where there is no film.
    fn shade(&self, ui: &Ui, area: Rect, upwards: bool, shown: f32) {
        let (dark, stops) = match (self.config.video_controls, upwards) {
            (Controls::Always, _) => (Color::hex(0x0E1110), [(0.0, 1.0), (0.5, 1.0), (1.0, 1.0)]),
            (_, true) => (Color::BLACK, [(0.0, 0.62), (0.5, 0.31), (1.0, 0.0)]),
            (_, false) => (Color::BLACK, [(0.0, 0.72), (0.5, 0.36), (1.0, 0.0)]),
        };
        let (from, to) = if upwards { (area.y, area.bottom()) } else { (area.bottom(), area.y) };
        ui.c.gradient(area, 0.0, (0.0, from), (0.0, to), &stops.map(|(at, deep)| (at, dark.alpha(deep * shown))));
    }

    /// The way back, the name of the film and the buttons of the window.
    fn head(&mut self, ui: &mut Ui, view: Rect, shown: f32, below: bool) {
        let (c, t, window) = (ui.c, ui.t, ui.window());
        let depth = if self.config.video_controls == Controls::Always { HEAD } else { 76.0 };
        self.shade(ui, Rect { h: depth, ..view }, true, shown);
        ui.drag_area(Rect { h: HEAD, ..window });
        c.layer(Rect { h: HEAD, ..window }, 0.0, shown, || {
            // Exactly where the listing has its arrow.
            let back = Rect::new(10.0, 6.0, 34.0, 34.0);
            ui.no_drag(back);
            let (glyph, tip) = if below { (icon::BACK, tr("목록으로 (Esc)", "Back to list (Esc)")) } else { (icon::FOLDER, tr("폴더에서 보기 (G)", "Show in folder (G)")) };
            if ui.icon_button("leave", back, glyph, tip, true) {
                self.leave = Some(if below { Leave::Back } else { Leave::Overview });
            }
            let taken = if ui.s.fullscreen {
                let exit = Rect::new(window.right() - 92.0, 0.0, 46.0, HEAD);
                let tip = if self.came_full { tr("전체 화면 끝내기 (F)", "Exit full screen (F)") } else { tr("전체 화면 끝내기 (Esc)", "Exit full screen (Esc)") };
                if ui.icon_button("exit-fullscreen", exit, icon::TO_WINDOW, tip, true) {
                    self.toggle_fullscreen(ui);
                }
                ui.no_drag(exit);
                ui.caption_buttons(HEAD, false, false) + 46.0
            } else {
                ui.caption_buttons(HEAD, true, true)
            };
            let (is_pressed, taken) = chrome::pin_button(ui, taken);
            if is_pressed {
                self.command(ui, command::PIN);
            }
            let mut details = Vec::new();
            if self.films.entries.len() > 1 {
                details.push(format!("{} / {}", self.at + 1, self.films.entries.len()));
            }
            if let Some((w, h)) = self.playback.picture_size() {
                details.push(format!("{w} × {h}"));
            }
            if self.entry().size > 0 {
                details.push(format_size(self.entry().size));
            }
            if let Some(archive) = &self.films.archive {
                details.push(archive.file_name().unwrap_or_default().to_string_lossy().into_owned());
            }
            // They may lie above a column at the side.
            let room = view.w - (taken - ui.s.aside).max(0.0) - 72.0;
            let width = c.text(Rect::new(54.0, 0.0, room, HEAD), &self.entry().name, STRONG, Align::Left, t.text);
            let mut rest = Rect::new(66.0 + width, 0.0, room - width - 12.0, HEAD);
            let width = c.text(rest, &details.join("  ·  "), SMALL, Align::Left, t.dim);
            rest.cut_left(width, 0.0);
            if self.is_unchecked() && rest.w > 24.0 {
                const TIP: Text = Text("압축을 풀지 않고 바로 읽어서, 데이터가 온전한지는 확인하지 않았습니다.\n확인하려면 압축파일 목록에서 ‘이상 없는지 검사’를 고르세요.", "It is played straight from the archive, so whether the data is intact was not checked.\nTo check it, choose ‘Test for errors’ in the archive’s list.");
                let width = c.text(rest, tr("  ·  바로 재생 · 무결성 미확인", "  ·  direct playback · integrity not checked"), SMALL, Align::Left, t.dim);
                let place = Rect { y: 12.0, h: HEAD - 24.0, w: width, ..rest };
                ui.no_drag(place);
                let touch = ui.touch(id("unchecked"), place);
                ui.tip(id("unchecked"), place, touch.hovered, TIP.get());
            }
        });
    }

    /// Tools, and below them the whole film as a line.
    fn lower_controls(&mut self, ui: &mut Ui, view: Rect, shown: f32) {
        let area = Rect::new(view.x, view.bottom() - FOOT, view.w, FOOT).moved(0.0, (1.0 - shown) * 18.0);
        let is_always = self.config.video_controls == Controls::Always;
        self.shade(ui, if is_always { Rect { y: area.y + 18.0, h: FOOT - 18.0, ..area } } else { area }, false, shown);
        ui.c.layer(Rect { h: area.h + 20.0, ..area }, 0.0, shown, || {
            let mut rows = area;
            rows.cut_bottom(22.0, 0.0);
            self.tools(ui, rows.cut_bottom(44.0, 0.0));
            // Its time may lie on top of the tools.
            self.seek_bar(ui, Rect::new(area.x + 12.0, area.bottom() - 17.0, area.w - 24.0, 14.0));
        });
    }

    fn tools(&mut self, ui: &mut Ui, area: Rect) {
        const S: f32 = 36.0;
        const GAP: f32 = 13.0;
        const SLIDER: f32 = 92.0;
        const SPEED: f32 = 50.0;
        let (c, t) = (ui.c, ui.t);
        let (is_open, has_more) = (self.is_open(), self.films.entries.len() > 1);
        // As wide as it will get.
        let widest = self.playback.duration().map_or("0:00 / 0:00".to_string(), |whole| format!("{0} / {0}", clock(whole, whole)));
        let counter = c.text_width(&widest, SMALL_STRONG.tabular()) + 18.0;
        let steps = if has_more { S * 2.0 } else { 0.0 };
        let has_sounds = self.playback.sounds().len() > 1;
        let width = 8.0 + steps + S + counter + GAP + S + SLIDER + GAP + SPEED + S * if has_sounds { 3.0 } else { 2.0 } + GAP + S * 2.0;
        let bar = area.center(width, area.h);
        chrome::tool_card(ui, bar);
        let mut row = bar.inset(4.0);

        if has_more && ui.icon_button("previous", row.cut_left(S, 0.0), icon::LAST_TRACK, tr("이전 동영상 (PageUp)", "Previous video (PageUp)"), self.at > 0) {
            self.go_by(ui, false);
        }
        let (glyph, tip) = match (self.playback.is_over(), self.playback.is_paused()) {
            (true, _) => (icon::RETURN, tr("처음부터 다시 (Space)", "Play again (Space)")),
            (false, true) => (icon::PLAY, tr("재생 (Space)", "Play (Space)")),
            (false, false) => (icon::PAUSE, tr("잠깐 멈추기 (Space)", "Pause (Space)")),
        };
        if ui.icon_button("play", row.cut_left(S, 0.0), glyph, tip, is_open) {
            self.toggle(ui);
        }
        if has_more {
            let is_last = self.at + 1 == self.films.entries.len();
            if ui.icon_button("next", row.cut_left(S, 0.0), icon::NEXT_TRACK, tr("다음 동영상 (PageDown)", "Next video (PageDown)"), !is_last) {
                self.go_by(ui, true);
            }
        }
        c.text(row.cut_left(counter, 0.0), &self.position(), SMALL_STRONG.tabular(), Align::Center, t.text);
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        let is_silent = self.is_muted || self.volume == 0;
        let (glyph, tip) = if is_silent { (icon::MUTED, tr("소리 켜기 (M)", "Unmute (M)")) } else { (icon::VOLUME, tr("소리 끄기 (M)", "Mute (M)")) };
        if ui.icon_button("mute", row.cut_left(S, 0.0), glyph, tip, true) {
            self.mute(ui);
        }
        self.volume_slider(ui, row.cut_left(SLIDER, 0.0));
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        let place = row.cut_left(SPEED, 0.0);
        let touch = ui.touch(id("speed"), place);
        ui.tip(id("speed"), place, touch.hovered, tr("재생 속도", "Speed"));
        c.fill(place.inset_xy(2.0, 5.0), ui.style.item, if touch.hovered { t.hover } else { Color::CLEAR });
        let is_usual = self.speed == 1.0;
        c.text(place, &format!("{}x", self.speed), if is_usual { SMALL.tabular() } else { SMALL_STRONG.tabular() }, Align::Center, if is_usual { t.text } else { t.accent });
        if touch.clicked {
            self.open_speeds(place);
        }
        if ui.toggle_button("repeat", row.cut_left(S, 0.0), icon::REPEAT, tr("반복 재생 (R)", "Repeat (R)"), true, self.config.video_loop) {
            self.command(ui, command::REPEAT);
        }
        let place = row.cut_left(S, 0.0);
        let is_read = self.config.video_subtitles && self.captions.choices().iter().any(|choice| choice.is_chosen);
        if ui.toggle_button("subtitles", place, icon::SUBTITLES, tr("자막 (C)", "Subtitles (C)"), true, is_read) {
            self.open_subtitles(ui, place);
        }
        if has_sounds {
            let place = row.cut_left(S, 0.0);
            if ui.icon_button("sounds", place, icon::MUSIC, tr("오디오 트랙 (A)", "Audio track (A)"), true) {
                self.open_sounds(ui, place);
            }
        }
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        let (glyph, tip) = if ui.s.fullscreen { (icon::TO_WINDOW, tr("전체 화면 끝내기 (F)", "Exit full screen (F)")) } else { (icon::FULLSCREEN, tr("전체 화면 (F)", "Full screen (F)")) };
        if ui.icon_button("fullscreen", row.cut_left(S, 0.0), glyph, tip, true) {
            self.toggle_fullscreen(ui);
        }
        let place = row.cut_left(S, 0.0);
        if ui.icon_button("more", place, icon::MORE, tr("더 보기", "More"), true) {
            self.open_menu(place, ui.s.topmost);
        }
    }

    fn volume_slider(&mut self, ui: &mut Ui, area: Rect) {
        let (c, t) = (ui.c, ui.t);
        let touch = ui.touch(id("volume"), area);
        if touch.hovered || touch.held {
            ui.s.cursor = Cursor::Hand;
        }
        let line = area.inset_xy(9.0, 0.0);
        if touch.held {
            let part = ((ui.s.input.mouse.0 - line.x) / line.w).clamp(0.0, 1.0);
            self.set_volume(ui, (part * 100.0).round() as i32);
        }
        ui.tip(id("volume"), area, touch.hovered, &trf!("소리 {}% (↑↓)", "Volume {}% (↑↓)", self.volume));
        let wide = ui.glide(id("volume"), (touch.hovered || touch.held) as u8 as f32, 0.16);
        let (at, ink) = if self.is_muted { (0.0, t.dim) } else { (self.volume as f32 / 100.0, t.accent) };
        let track = Rect { y: line.cy() - 1.5, h: 3.0, ..line };
        c.fill(track, 1.5, Color::WHITE.alpha(0.18));
        c.fill(Rect { w: track.w * at, ..track }, 1.5, ink.fade(0.9));
        c.circle((track.x + track.w * at, line.cy()), 4.5 + ui.style.grow(1.5 * wide), ink);
    }

    fn seek_bar(&mut self, ui: &mut Ui, area: Rect) {
        let Some(whole) = self.playback.duration().filter(|whole| *whole > 0.0 && self.is_open()) else {
            return ui.c.fill(Rect { y: area.cy() - 1.5, h: 3.0, ..area }, 1.5, Color::WHITE.alpha(0.18));
        };
        let at = self.pulled.unwrap_or((self.playback.time() / whole).clamp(0.0, 1.0) as f32);
        let to = chrome::seek_bar_until(ui, area, area.y, at, self.playback.ready(), false, |part| clock(part as f64 * whole, whole));
        match (to, self.pulled) {
            (Some(part), before) if before != to => {
                self.ending = None;
                self.playback.hold(true);
                self.playback.seek(part as f64 * whole);
            }
            (None, Some(_)) => self.playback.hold(false),
            _ => {}
        }
        self.pulled = to;
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop_bringing();
        self.keep_place();
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    use std::rc::Rc;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use dz_engine::create::{Kind as Format, Level};
    use dz_engine::{Archive, OpenOptions};

    use crate::ffmpeg::tests::made_with;
    use crate::gfx::Canvas;
    use crate::media::tests::{ready, TINY};
    use crate::place::Bundle;
    use crate::store::Store;
    use crate::stream::tests::Folder;
    use crate::tree::Tree;
    use crate::ui::{Key, State};

    /// A player in a window that nobody sees or hears.
    struct Stage {
        player: Player,
        canvas: Canvas,
        state: State,
        began: Instant,
        left: Option<Leave>,
    }

    fn quiet() -> Config {
        Config { video_volume: 0, ..Config::default() }
    }

    /// Nothing reaches out of these tests.
    fn no_tools() -> Tools {
        Tools { find: Arc::new(|| None), bring: Arc::new(|_| Err("연결 없음".into())), open: Arc::new(|_| Ok(())), recall: Arc::new(|_| None), keep: Arc::new(|_, _| {}) }
    }

    impl Stage {
        fn new(films: Films, at: usize, config: &Config, tools: Tools) -> Stage {
            let player = Player::with(films, at, config, tools, Waker::none());
            Stage { player, canvas: Canvas::offscreen(700.0, 500.0, 1.0).unwrap(), state: State::default(), began: Instant::now(), left: None }
        }

        fn frame(&mut self) {
            (self.state.time, self.state.dt) = (self.began.elapsed().as_secs_f64(), 1.0 / 60.0);
            self.canvas.begin(Color::CLEAR);
            let mut ui = Ui::begin(&self.canvas, DARK, &mut self.state);
            let left = self.player.frame(&mut ui, 1.0, true);
            ui.end();
            self.canvas.end(false).unwrap();
            self.left = self.left.take().or(left);
            std::thread::sleep(Duration::from_millis(4));
        }

        #[track_caller]
        fn until(&mut self, what: impl Fn(&Player) -> bool) {
            let began = Instant::now();
            while !what(&self.player) {
                let (card, note) = (self.player.card().map(|c| (c.title, c.text)), &self.player.note);
                assert!(began.elapsed() < Duration::from_secs(30), "{} at {} {card:?} {note:?}", self.player.title(), self.player.position());
                self.frame();
            }
        }

        fn press_with(&mut self, code: VIRTUAL_KEY, shift: bool) {
            self.state.input.keys.push(Key { code: code.0, ctrl: false, shift, alt: false, again: false });
            self.frame();
        }

        fn press(&mut self, code: VIRTUAL_KEY) {
            self.press_with(code, false);
        }

        fn click(&mut self, x: f32, y: f32) {
            self.state.input.mouse = (x, y);
            self.frame();
            (self.state.input.down, self.state.input.pressed) = (true, true);
            self.frame();
            (self.state.input.down, self.state.input.released) = (false, true);
            self.frame();
        }

        fn time(&self) -> f64 {
            self.player.playback.time()
        }

        fn note(&self) -> &str {
            self.player.note.as_ref().map_or("", |(text, _)| text)
        }

        fn title_of_card(&self) -> &str {
            self.player.card().map_or("", |card| card.title)
        }
    }

    fn is_playing(player: &Player) -> bool {
        player.is_open() && player.playback.is_running() && !player.playback.is_waiting() && player.playback.time() > 0.1
    }

    /// Everything of a folder in an archive.
    fn packed(dir: &Folder, folder: &str) -> Films {
        films_in(&dir.pack(&[dir.0.join(folder)], &format!("{folder}.zip"), Format::Zip, |o| o.level = Level::Fast))
    }

    fn films_in(path: &Path) -> Films {
        let info = Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
        let (tree, store) = (Arc::new(Tree::build(&info)), Arc::new(Store::files(Vec::new())));
        let bundle = Bundle { info, tree: tree.clone(), store, password: None, code_page: None, way: Vec::new(), inside: None, book: None };
        Films::of(&Place::Archive(Rc::new(bundle)), &tree.videos_below(0))
    }

    /// The device of the thread has to be gone before the thread is.
    fn end() {
        media::shutdown();
        gfx::shutdown();
    }

    #[test]
    fn films_are_watched_in_their_order() {
        let dir = Folder::new("films");
        for name in ["2화.mp4", "10화.MKV", "1화.webm", "글.txt", "코드.ts", "폴더.mp4/안.mp4"] {
            dir.write(name, "x");
        }
        dir.write("방송.ts", vec![0; 1 << 20]);
        let around = |name: &str| Films::around(&dir.0.join(name)).map(|(films, at)| (films.entries.into_iter().map(|e| e.name).collect::<Vec<_>>(), at));
        // Capital letters do not matter, and neither do programs that are called like films.
        assert_eq!(around("10화.mkv").unwrap(), (["1화.webm", "2화.mp4", "10화.MKV", "방송.ts"].map(String::from).to_vec(), 2));
        // What somebody opens on purpose is a film whatever it is called.
        assert_eq!(around("코드.ts").unwrap().1, 4);
        assert_eq!(around("없음.mp4").unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn hidden_films_only_come_when_they_are_asked_for() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Folder::new("hidden");
        for name in ["1.mp4", "3.mp4"] {
            dir.write(name, "x");
        }
        const HIDDEN: u32 = 2;
        drop(std::fs::OpenOptions::new().write(true).create_new(true).attributes(HIDDEN).open(dir.0.join("2.mp4")).unwrap());
        let around = |name: &str| Films::around(&dir.0.join(name)).map(|(films, at)| (films.entries.into_iter().map(|e| e.name).collect::<Vec<_>>(), at)).unwrap();
        assert_eq!(around("1.mp4"), (["1.mp4", "3.mp4"].map(String::from).to_vec(), 0));
        assert_eq!(around("2.mp4"), (["1.mp4", "2.mp4", "3.mp4"].map(String::from).to_vec(), 1));
    }

    #[test]
    fn a_list_without_films_is_no_reason_to_crash() {
        if !ready() {
            return;
        }
        let none = Films { entries: Vec::new(), archive: None, is_inside: false };
        let mut stage = Stage::new(none, 3, &quiet(), no_tools());
        stage.until(|p| p.card().is_some());
        assert_eq!(stage.title_of_card(), "재생하지 못했습니다");
        let dir = Folder::new("fewer");
        let film = dir.write("1.mp4", TINY);
        let stage = Stage::new(Films::around(&film).unwrap().0, 7, &quiet(), no_tools());
        assert_eq!(stage.player.title(), "1.mp4");
        drop(stage);
        end();
    }

    #[test]
    fn times_and_names() {
        assert_eq!(["0:05", "1:02", "0:01:02", "1:00:00"], [clock(5.9, 60.0), clock(62.0, 3599.0), clock(62.0, 3600.0), clock(3600.0, 0.0)]);
        assert_eq!(clock(-1.0, 0.0), "0:00");
        assert_eq!(name_of_picture("영화.2024.mkv", 3723.4), "영화.2024 01-02-03.png");
        assert_eq!([0.5, -1.0, 0.0].map(tell_delay), ["자막 싱크 0.5초 느리게", "자막 싱크 1초 빠르게", "자막 싱크 원래대로"]);
    }

    #[test]
    fn everything_can_be_done_with_the_keyboard() {
        if !ready() {
            return;
        }
        let dir = Folder::new("keys");
        dir.write("모음/1화.mp4", TINY);
        dir.write("모음/2화.mp4", TINY);
        dir.write("모음/1화.srt", "1\n00:00:00,000 --> 00:00:03,000\n안녕하세요\n");
        dir.write("모음/1화.en.srt", "1\n00:00:00,000 --> 00:00:03,000\nHello\n");
        let mut stage = Stage::new(packed(&dir, "모음"), 0, &quiet(), no_tools());
        stage.until(|p| is_playing(p) && p.captions.at(0.1).is_some());
        assert_eq!((stage.player.title().as_str(), stage.player.path(), stage.player.node().is_some()), ("1화.mp4", None, true));
        assert!(stage.player.screen.is_some() && stage.player.card().is_none());

        // The screen may go dark while the film stands still.
        stage.press(VK_SPACE);
        assert!(stage.player.playback.is_paused());
        stage.frame();
        assert!(stage.player.screen.is_none());
        stage.press(VK_RIGHT);
        assert!((stage.time() - 2.8).abs() < 0.2 && stage.note().ends_with("/ 0:03"), "{} {}", stage.time(), stage.note());
        stage.press_with(VK_LEFT, true);
        assert_eq!((stage.time(), stage.note()), (0.0, "0:00 / 0:03"));

        for (key, note, volume) in [(VK_UP, "소리 5%", 5), (VK_M, "소리 끔", 5), (VK_UP, "소리 10%", 10), (VK_DOWN, "소리 5%", 5)] {
            stage.press(key);
            assert_eq!((stage.note(), stage.player.volume), (note, volume));
        }
        assert!(!stage.player.is_muted);
        // The wheel of some mice turns in small steps.
        for _ in 0..5 {
            stage.state.input.wheel = 0.4;
            stage.frame();
        }
        assert_eq!(stage.player.volume, 0);
        // At nothing, there is no sound to turn off, so it comes back as it was.
        stage.player.audible = 5;
        for (note, volume) in [("소리 5%", 5), ("소리 끔", 5), ("소리 5%", 5)] {
            stage.press(VK_M);
            assert_eq!((stage.note(), stage.player.volume), (note, volume));
        }

        let subtitles = |stage: &Stage| (stage.player.config.video_subtitles, stage.player.captions.at(0.1).map(|text| text.into_owned()));
        assert_eq!(subtitles(&stage), (true, Some("안녕하세요".into())));
        stage.press(VK_C);
        assert_eq!(subtitles(&stage), (false, Some("안녕하세요".into())));
        stage.press_with(VK_C, true);
        assert_eq!(subtitles(&stage), (true, Some("Hello".into())));
        for (key, delay) in [(VK_OEM_COMMA, 0.5), (VK_OEM_PERIOD, 0.0), (VK_OEM_PERIOD, -0.5)] {
            stage.press(key);
            assert_eq!(stage.player.captions.delay, delay);
        }

        let settings = |stage: &Stage| (stage.player.config.video_loop, stage.player.config.video_controls);
        for (key, expected) in [(VK_R, (true, Controls::Moving)), (VK_H, (true, Controls::Near)), (VK_H, (true, Controls::Moving)), (VK_R, (false, Controls::Moving))] {
            stage.press(key);
            assert_eq!(settings(&stage), expected);
        }
        stage.press(VK_F);
        assert_eq!(stage.state.set_fullscreen, Some(true));

        // To the next film and no further. What belongs to the first one stays there.
        stage.press(VK_PRIOR);
        assert_eq!(stage.player.title(), "1화.mp4");
        for _ in 0..2 {
            stage.press(VK_NEXT);
            assert_eq!((stage.player.title().as_str(), stage.player.captions.delay), ("2화.mp4", 0.0));
        }
        stage.until(is_playing);
        assert!(stage.player.captions.choices().is_empty() && stage.left.is_none());
        stage.press(VK_G);
        assert_eq!(stage.left.take(), Some(Leave::Overview));
        // Whoever leaves full screen has not left the film.
        stage.state.fullscreen = true;
        stage.press(VK_ESCAPE);
        assert_eq!((stage.state.set_fullscreen, &stage.left), (Some(false), &None));
        stage.state.fullscreen = false;
        stage.press(VK_ESCAPE);
        assert_eq!(stage.left, Some(Leave::Back));
        drop(stage);
        end();
    }

    #[test]
    fn a_film_can_stay_above_the_other_windows() {
        if !ready() {
            return;
        }
        let dir = Folder::new("pinned-film");
        let film = dir.write("1.mp4", TINY);
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        // Without Ctrl, it means nothing.
        stage.press(VK_T);
        assert_eq!(stage.state.set_topmost, None);
        for (is_pinned, text) in [(true, "항상 위에 고정됨"), (false, "고정 해제됨")] {
            stage.state.input.keys.push(Key { code: VK_T.0, ctrl: true, shift: false, alt: false, again: false });
            stage.frame();
            assert_eq!((stage.state.set_topmost.take(), stage.player.toast.says(stage.state.time)), (Some(is_pinned), Some(text)));
            // The window does that after the frame.
            stage.state.topmost = is_pinned;
        }
        drop(stage);
        end();
    }

    /// What was asked for, and what was written down.
    type Places = Arc<Mutex<(Vec<u64>, Vec<Option<u32>>)>>;

    /// Only with ffmpeg on this computer, which makes a film that is long enough.
    #[test]
    fn a_film_goes_on_where_it_was_left() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("resumed");
        let tiny = dir.write("other/tiny.mp4", TINY);
        std::fs::create_dir(dir.0.join("films")).unwrap();
        let how = ["-an", "-c:v", "libx264", "-g", "20", "-vf", "tpad=stop_mode=clone:stop_duration=67"];
        let film = made_with(&tool, &tiny, &how, &dir.0.join("films/1.mp4")).unwrap();
        dir.write("films/2.mp4", TINY);
        let open = |place: Option<u32>, config: &Config| {
            let places = Places::default();
            let (asked, kept) = (places.clone(), places.clone());
            let recall = move |film| {
                asked.lock().unwrap().0.push(film);
                place
            };
            let tools = Tools { recall: Arc::new(recall), keep: Arc::new(move |_, place| kept.lock().unwrap().1.push(place)), ..no_tools() };
            (Stage::new(Films::around(&film).unwrap().0, 0, config, tools), places)
        };
        let kept = |places: &Places| std::mem::take(&mut places.lock().unwrap().1);

        let (mut stage, places) = open(Some(31), &quiet());
        stage.until(is_playing);
        assert!((31.0..35.0).contains(&stage.time()) && stage.player.toast.says(stage.state.time) == Some("0:31부터 이어서 재생"), "{}", stage.time());
        // It is written down once when it stands still for a moment, and not on the way there.
        stage.press(VK_SPACE);
        stage.press(VK_RIGHT);
        stage.press(VK_RIGHT);
        assert!(kept(&places).is_empty());
        stage.until(|p| p.kept.is_some_and(|place| place > 40));
        (0..20).for_each(|_| stage.frame());
        let written = kept(&places);
        assert!(written.len() == 1 && (41..46).contains(&written[0].unwrap()), "{written:?}");
        // There is nothing to go on with at the beginning, or at the end.
        for (time, place) in [(2.0, None), (30.0, Some(30)), (67.0, None), (20.0, Some(20))] {
            stage.player.playback.seek(time);
            stage.player.keep_place();
            assert_eq!(kept(&places), [place], "{time}");
        }
        // The next film is too short for all of that. The place of the first one is written down on the way there.
        stage.player.playback.seek(25.0);
        stage.press(VK_NEXT);
        assert_eq!((stage.player.title().as_str(), kept(&places)), ("2.mp4", vec![Some(25)]));
        let asked = places.lock().unwrap().0.clone();
        assert!(asked.len() == 2 && asked[0] != asked[1]);
        (stage.player.resumed, stage.player.kept) = (None, None);
        stage.until(is_playing);
        drop(stage);
        assert!(kept(&places).is_empty());

        // The end of the film, and whoever closes the window in the middle of it.
        let (mut stage, places) = open(None, &quiet());
        stage.until(is_playing);
        assert!(stage.time() < 5.0);
        stage.player.playback.seek(12.0);
        drop(stage);
        assert_eq!(kept(&places), [Some(12)]);
        let (mut stage, places) = open(Some(50), &quiet());
        stage.until(is_playing);
        stage.player.playback.seek(99.0);
        stage.until(|p| p.playback.is_over() && p.kept.is_none());
        assert_eq!(kept(&places), [None]);
        drop(stage);

        // Nobody is asked where that is a secret, or not wanted, and nothing is written down.
        for config in [Config { no_records: true, ..quiet() }, Config { remember_video: false, ..quiet() }] {
            let (mut stage, places) = open(Some(31), &config);
            stage.until(is_playing);
            assert!(stage.time() < 5.0);
            stage.player.playback.seek(30.0);
            stage.press(VK_SPACE);
            stage.player.keep_place();
            drop(stage);
            assert_eq!(*places.lock().unwrap(), (Vec::new(), Vec::new()));
        }
        end();
    }

    #[test]
    fn places_and_tracks_are_told_in_a_few_words() {
        assert_eq!([4.9, 5.0, 323.7, 595.0, 595.1, 600.0].map(|time| place_to_keep(time, 600.0)), [None, Some(5), Some(323), Some(595), None, None]);
        let track = |language: &str, title: &str, codec: &str, channels| Track { language: language.into(), title: title.into(), codec: codec.into(), channels, ..Default::default() };
        let names = [track("ko", "", "AAC", Some(6)), track("en", "Commentary", "DTS", None), track("", "해설", "", Some(2)), track("", "", "", None)];
        let told: Vec<String> = names.iter().enumerate().map(|(at, track)| name_of_sound(at, track)).collect();
        assert_eq!(told, ["트랙 1 · 한국어 (AAC 5.1)", "트랙 2 · 영어 (DTS)", "트랙 3 · 해설 (스테레오)", "트랙 4"]);
    }

    /// Only with ffmpeg on this computer, which makes a film with two tracks.
    #[test]
    fn tracks_can_be_chosen_with_the_keyboard_and_the_mouse() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("film-sounds");
        let tiny = dir.write("other/tiny.mp4", TINY);
        std::fs::create_dir(dir.0.join("films")).unwrap();
        let how = ["-map", "0:v", "-map", "0:a", "-map", "0:a", "-c:v", "libx264", "-vf", "tpad=stop_mode=clone:stop_duration=17", "-c:a", "aac", "-af", "apad", "-t", "20", "-metadata:s:a:0", "language=kor", "-metadata:s:a:1", "language=eng"];
        let film = made_with(&tool, &tiny, &how, &dir.0.join("films/1.mkv")).unwrap();
        std::fs::copy(&tiny, dir.0.join("films/2.mp4")).unwrap();
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        let said = |stage: &Stage| stage.player.toast.says(stage.state.time).map(str::to_string);
        for (at, text) in [(1, "오디오 · 트랙 2 · 영어 (AAC 모노)"), (0, "오디오 · 트랙 1 · 한국어 (AAC 모노)")] {
            stage.press(VK_A);
            assert_eq!((stage.player.playback.sound(), said(&stage).as_deref()), (Some(at), Some(text)));
        }
        // The menu leads to all of them.
        let send = |stage: &mut Stage, command: u32| {
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.command(&mut ui, command);
        };
        send(&mut stage, command::SOUNDS);
        assert!(stage.player.menu.take().is_some());
        send(&mut stage, command::SOUND + 1);
        assert_eq!((stage.player.playback.sound(), said(&stage).as_deref()), (Some(1), Some("오디오 · 트랙 2 · 영어 (AAC 모노)")));
        assert!(!stage.player.playback.is_helped() && stage.player.speed == 1.0);
        // The next film has only one.
        stage.press(VK_NEXT);
        stage.until(is_playing);
        stage.press(VK_A);
        assert_eq!(said(&stage).as_deref(), Some("다른 오디오 트랙이 없습니다"));
        drop(stage);
        end();
    }

    #[test]
    fn tab_shows_what_is_known_about_a_film() {
        if !ready() {
            return;
        }
        let dir = Folder::new("film-facts");
        dir.write("모음/1화.mp4", TINY);
        dir.write("모음/2화.mkv", b"This is not a film at all. ".repeat(500));
        dir.write("모음/1화.ko.srt", "1\n00:00:00,000 --> 00:00:03,000\n안녕하세요\n");
        let mut stage = Stage::new(packed(&dir, "모음"), 0, &quiet(), no_tools());
        stage.until(|p| is_playing(p) && !p.captions.choices().is_empty());
        assert!(stage.player.facts.is_none());
        let is_told = |stage: &Stage| stage.player.toast.says(stage.state.time) == Some(factsview::MORE.get());
        stage.press(VK_TAB);
        assert!(is_told(&stage));
        stage.until(|p| p.playback.is_studied() && p.facts.as_ref().is_some_and(|(_, known, _)| known.is_some()));
        let lines = |stage: &Stage| stage.player.facts.as_ref().unwrap().2.brief.iter().map(|line| (line.label, line.text.clone())).collect::<Vec<_>>();
        let said = lines(&stage);
        assert!(said[0].1.starts_with("MP4  ·  0:03") && said[1].1.starts_with("H.264") && said[1].1.contains("96 × 64  ·  10 fps"), "{said:?}");
        assert!(said[2].0 == "음성" && said[2].1.contains("AAC LC  ·  모노  ·  16 kHz") && said[3] == ("자막", "한국어 (SRT)".to_string()), "{said:?}");
        // The film makes room for everything else that is known, and clicks over there are not meant for it.
        let settle = |stage: &mut Stage| (0..40).for_each(|_| stage.frame());
        stage.press(VK_TAB);
        assert!(!is_told(&stage));
        settle(&mut stage);
        assert_eq!(stage.state.aside, 300.0);
        let volume = stage.player.volume;
        for (x, has_menu) in [(600.0, false), (100.0, true)] {
            stage.state.input.mouse = (x, 200.0);
            (stage.state.input.right, stage.state.input.wheel) = (true, -1.0);
            stage.frame();
            assert_eq!((stage.player.menu.is_some(), stage.player.volume > volume), (has_menu, has_menu), "{x}");
        }
        stage.press(VK_ESCAPE);
        assert!(stage.player.menu.is_none() && stage.left.is_none());
        // It is still there for the next film, which nobody knows. There, the keyboard goes to the buttons of the question.
        stage.press(VK_NEXT);
        stage.until(|p| p.card().is_some() && p.playback.is_studied());
        assert_eq!(lines(&stage).iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>(), ["MKV  ·  13.2 KB"]);
        stage.press(VK_TAB);
        assert_eq!((stage.player.info.level, stage.state.focus.is_some()), (factsview::Level::Full, true));
        drop(stage);
        end();
    }

    #[test]
    fn the_end_of_a_film_leads_on() {
        if !ready() {
            return;
        }
        let dir = Folder::new("end");
        dir.write("1화.mp4", TINY);
        let last = dir.write("2화.mp4", TINY);
        let films = || Films::around(&dir.0.join("1화.mp4")).unwrap().0;
        let mut stage = Stage::new(films(), 0, &quiet(), no_tools());
        stage.until(is_playing);
        stage.press(VK_RIGHT);
        stage.until(|p| p.ending.is_some());
        assert!(stage.player.playback.is_over());
        stage.press(VK_NEXT);
        assert_eq!((stage.player.path(), stage.player.ending.is_none()), (Some(last.as_path()), true));
        // After the last one there is nothing more, but it can be watched again.
        stage.until(is_playing);
        stage.press(VK_RIGHT);
        stage.until(|p| p.playback.is_over());
        stage.frame();
        assert!(stage.player.ending.is_none());
        stage.press(VK_RIGHT);
        assert!(stage.player.playback.is_over());
        stage.press(VK_SPACE);
        stage.until(is_playing);
        assert!(stage.time() < 1.5);

        // Or it goes on for ever.
        let mut stage = Stage::new(films(), 0, &Config { video_loop: true, ..quiet() }, no_tools());
        stage.until(is_playing);
        stage.press(VK_RIGHT);
        stage.until(|p| p.playback.time() > 2.5);
        stage.until(|p| is_playing(p) && p.playback.time() < 1.5);
        assert!(stage.player.ending.is_none());
        drop(stage);
        end();
    }

    #[test]
    fn whoever_has_no_ffmpeg_is_asked() {
        if !ready() {
            return;
        }
        let dir = Folder::new("asked");
        let film = dir.write("모음/글.mkv", b"This is not a film at all. ".repeat(500));
        // The other program is told which file, and the page goes away.
        let opened = Arc::<Mutex<Vec<PathBuf>>>::default();
        let own = opened.clone();
        let open = move |path: &Path| {
            own.lock().unwrap().push(path.to_path_buf());
            Ok(())
        };
        let tools = Tools { open: Arc::new(open), ..no_tools() };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), tools);
        const QUESTION: &str = "Windows가 모르는 형식입니다";
        stage.until(|p| p.card().is_some());
        assert_eq!(stage.title_of_card(), QUESTION);
        let buttons = stage.player.card().unwrap().buttons;
        assert_eq!(buttons.iter().map(|(answer, _)| *answer).collect::<Vec<_>>(), [Answer::Bring, Answer::Elsewhere]);
        // Below the text is where ffmpeg comes from. A window would show that page now. What stands next to it leads nowhere.
        for (x, is_link) in [(230.0, true), (420.0, false)] {
            stage.click(x, 262.0);
            assert_eq!((stage.state.later.drain(..).count(), stage.title_of_card()), (is_link as usize, QUESTION));
        }

        // Nothing comes, and somebody does not want another program after all.
        let answer = |stage: &mut Stage, answer: Answer| {
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.answer(&mut ui, answer);
            stage.frame();
        };
        answer(&mut stage, Answer::Bring);
        stage.until(|p| p.regret.is_some());
        assert_eq!((stage.title_of_card(), stage.player.card().unwrap().text.as_str()), ("FFmpeg를 받지 못했습니다", "연결 없음\n기본 앱으로 엽니다."));
        stage.press(VK_ESCAPE);
        assert_eq!((stage.title_of_card(), &stage.left), (QUESTION, &None));
        assert!(opened.lock().unwrap().is_empty());
        // Or goes away to look for it elsewhere, and comes back without it.
        for is_active in [false, true] {
            stage.state.active_window = is_active;
            stage.frame();
        }
        assert!(stage.player.looking.is_some());
        stage.until(|p| p.looking.is_none());
        assert_eq!(stage.title_of_card(), QUESTION);
        // Or waits.
        answer(&mut stage, Answer::Bring);
        stage.until(|p| p.regret.is_some());
        stage.began -= Duration::from_secs(3);
        while stage.left.is_none() {
            stage.frame();
        }
        assert_eq!((stage.left.take(), opened.lock().unwrap().as_slice()), (Some(Leave::Back), &[film][..]));

        // Out of an archive it has to come out first.
        let films = packed(&dir, "모음");
        let node = films.entries[0].node.unwrap();
        let mut stage = Stage::new(films, 0, &quiet(), no_tools());
        stage.until(|p| p.card().is_some());
        answer(&mut stage, Answer::Elsewhere);
        assert_eq!(stage.left, Some(Leave::Elsewhere(node)));
        drop(stage);
        end();
    }

    #[test]
    fn what_was_asked_for_the_last_film_does_not_touch_the_next_one() {
        if !ready() {
            return;
        }
        let dir = Folder::new("late");
        let film = dir.write("1.mkv", b"This is not a film at all. ".repeat(500));
        dir.write("2.mp4", TINY);
        // Another program takes its time.
        let (sender, receiver) = channel::<()>();
        let receiver = Mutex::new(receiver);
        let done = Arc::<Mutex<bool>>::default();
        let own = done.clone();
        let open = move |_: &Path| {
            let _ = receiver.lock().unwrap().recv();
            *own.lock().unwrap() = true;
            Ok(())
        };
        let tools = Tools { open: Arc::new(open), ..no_tools() };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), tools);
        stage.until(|p| p.card().is_some());
        let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
        stage.player.answer(&mut ui, Answer::Elsewhere);
        stage.frame();
        // A dialog for subtitles is still open as well.
        let picked = stage.player.picked.0.clone();
        stage.player.is_told = true;
        stage.press(VK_NEXT);
        assert_eq!((stage.player.title().as_str(), stage.player.is_told), ("2.mp4", false));
        sender.send(()).unwrap();
        assert!(picked.send(dir.write("1.srt", "1\n00:00:00,000 --> 00:00:03,000\n하나\n")).is_err());
        while !*done.lock().unwrap() {
            stage.frame();
        }
        stage.until(is_playing);
        for _ in 0..10 {
            stage.frame();
        }
        assert!(stage.left.is_none() && stage.player.card().is_none() && stage.player.captions.choices().is_empty());
        drop(stage);
        end();
    }

    #[test]
    fn films_and_subtitles_can_be_dropped_together() {
        if !ready() {
            return;
        }
        let dir = Folder::new("dropped");
        let first = dir.write("하나/1.mp4", TINY);
        let other = dir.write("둘/2.mp4", TINY);
        dir.write("둘/2.srt", "1\n00:00:00,000 --> 00:00:03,000\n옆에 있던 것\n");
        let text = dir.write("셋/a.en.srt", "1\n00:00:00,000 --> 00:00:03,000\nBrought\n");
        std::fs::create_dir(dir.0.join("폴더.srt")).unwrap();
        let folder = dir.0.join("폴더.srt");
        let mut stage = Stage::new(Films::around(&first).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        // A folder is no subtitle whatever it is called, and everything else is not for this page.
        for others in [vec![folder.clone()], vec![folder, text.clone()], vec![other.clone()], vec![other.clone(), first, text.clone()], vec![]] {
            assert_eq!(stage.player.take(others.clone()), Some(others));
        }
        assert_eq!(stage.player.take(vec![text.clone()]), None);
        stage.until(|p| p.captions.at(0.1).is_some());
        assert_eq!(stage.player.title(), "1.mp4");

        assert_eq!(stage.player.take(vec![text, other]), None);
        stage.until(|p| p.title() == "2.mp4" && p.captions.choices().len() == 2 && p.captions.at(0.1).is_some());
        // What somebody has brought is shown, and not what lay next to it.
        assert_eq!(stage.player.captions.at(0.1).as_deref(), Some("Brought"));
        stage.until(is_playing);
        drop(stage);
        end();
    }

    /// The old picture would get the name of the new place.
    #[test]
    fn nothing_is_kept_on_the_way_to_another_place() {
        if !ready() {
            return;
        }
        let dir = Folder::new("on-the-way");
        let film = dir.write("모음/1.mp4", TINY);
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        assert!(!stage.player.is_unchecked());
        stage.press(VK_SPACE);
        stage.player.playback.hold(true);
        stage.player.playback.seek(1.8);
        assert!(stage.player.playback.is_waiting());
        for command in [command::KEEP, command::KEEP] {
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.command(&mut ui, command);
            assert!(stage.player.keeping.is_none());
        }
        drop(stage);

        // Out of an archive without unpacking it, nobody has looked at the checksum. Unpacking does that by itself.
        for (level, expected) in [(Level::Store, true), (Level::Fast, false)] {
            let path = dir.pack(&[dir.0.join("모음")], &format!("{expected}.zip"), Format::Zip, |o| o.level = level);
            let mut stage = Stage::new(films_in(&path), 0, &quiet(), no_tools());
            stage.until(is_playing);
            assert_eq!(stage.player.is_unchecked(), expected);
        }
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_film_goes_on_as_soon_as_ffmpeg_is_there() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("brought-tool");
        std::fs::create_dir(dir.0.join("모음")).unwrap();
        let tiny = dir.write("tiny.mp4", TINY);
        let film = made_with(&tool, &tiny, &["-c", "copy"], &dir.0.join("모음/영상.flv")).expect("every ffmpeg can do that");
        // It takes a while, and can be stopped.
        let (place, may_come) = (Arc::<Mutex<Option<PathBuf>>>::default(), Arc::<Mutex<bool>>::default());
        let (there, is_free, own) = (place.clone(), may_come.clone(), tool.clone());
        let bring = move |progress: &Progress| {
            progress.whole.store(100 << 20, Ordering::Relaxed);
            progress.done.store(25 << 20, Ordering::Relaxed);
            while !*is_free.lock().unwrap() {
                if progress.stop.is_cancelled() {
                    return Err("그만둠".into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            *there.lock().unwrap() = Some(own.clone());
            Ok(())
        };
        let there = place.clone();
        let find: Finder = Arc::new(move || there.lock().unwrap().clone());
        let tools = Tools { find: find.clone(), bring: Arc::new(bring), ..no_tools() };
        let mut stage = Stage::new(packed(&dir, "모음"), 0, &quiet(), tools);
        stage.until(|p| p.card().is_some());
        for is_stopped in [true, false] {
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.answer(&mut ui, Answer::Bring);
            stage.until(|p| p.card().and_then(|card| card.progress) == Some((25 << 20, 100 << 20)));
            stage.frame();
            if is_stopped {
                stage.press(VK_ESCAPE);
                assert!(stage.player.bringing.is_none() && stage.player.regret.is_none() && stage.player.card().unwrap().progress.is_none());
            }
        }
        *may_come.lock().unwrap() = true;
        stage.until(is_playing);
        assert!(stage.player.playback.is_helped() && stage.player.card().is_none() && stage.left.is_none());

        drop(stage);

        // Or it has come some other way. Then nothing has to be brought any more, neither for whoever comes back to the window
        // nor for whoever presses the button.
        for comes_back in [true, false] {
            *place.lock().unwrap() = None;
            let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), Tools { find: find.clone(), ..no_tools() });
            stage.until(|p| p.card().is_some());
            *place.lock().unwrap() = Some(tool.clone());
            if comes_back {
                stage.state.active_window = false;
                stage.frame();
                stage.state.active_window = true;
            } else {
                let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
                stage.player.answer(&mut ui, Answer::Bring);
            }
            stage.until(is_playing);
        }
        end();
    }
}
