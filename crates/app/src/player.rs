//! Plays films, also while they are still packed. What can play them is decided in [`crate::playback`], and what there is to
//! be read in [`crate::captions`]. Here is everything that can be seen and pressed.

use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use crate::chan::{channel, Receiver, Sender};
use std::sync::Arc;

use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::names;
use dz_engine::util::format_size;
use dz_engine::Control;
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::BAR as HEAD;
use crate::captions::{Captions, Which};
use crate::chrome::{self, below_title, pill, shorten, Ending, Offer, Toast, Watch, BAR, FOOT};
use crate::config::{self, Config, Controls, VideoClick, VideoDoubleClick, VideoMiddleClick, VideoWheel};
use crate::crop::{self, CropFormat, CropSession, FilmCrop, Target};
use crate::decode::ImagingThread;
use crate::edit::Edit;
use crate::encode::{ArchiveSource, MediaSource};
use crate::facts::{self, Facts};
use crate::factsview::{self, FactsView};
use crate::filminfo::{Chapter, Movie, Track};
use crate::gfx::{self, Align, Color, Font, Pixels, Rect};
use crate::mediaform::is_too_short;
use crate::place::Place;
use crate::playback::{Finder, Need, News, Origin, Playback, Status};
use crate::prompts::HEADING;
use crate::session::{StayAlive, WindowSession};
use crate::shell::{self, ScreenOn};
use crate::shortcuts::{with_key, Bindings, KeyChord, Now, PlayerAction};
use crate::task::Task;
use crate::theme::{icon, BODY, DARK, SMALL, SMALL_STRONG, STRONG};
use crate::tree::{kind_of, kind_of_file, Kind};
use crate::ui::{id, Cursor, Look, Menu, MenuItem, MenuResult, Touch, Ui};
use crate::update::{self, Progress};
use crate::viewer::{self, title_of, Leave};
use crate::window::Waker;
use crate::{comic, ffmpeg, keep, media, subtitle};

/// Seconds that the arrow keys go, and those with Shift.
const STEP: f64 = 5.0;
const LEAP: f64 = 30.0;
/// How far Ctrl and the arrow keys go in a song. In a film, that is one picture, of which so many are taken for granted in a second if
/// nobody knows better.
const MOMENT: f64 = 0.1;
const USUAL_RATE: f64 = 30.0;
/// Percent for one notch of the wheel.
const LOUDER: i32 = 5;
const SPEEDS: [f64; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// Whoever moves the mouse that far with its button down, in pixels, does not mean a click.
const STEADY: f32 = 6.0;
/// Seconds that subtitles are moved at once.
const NUDGE: f64 = 0.5;
/// Whoever has read for so many seconds why ffmpeg did not come gets the film in another program.
const REGRET: f64 = 2.5;
/// The volume is written down when it has not changed for so many seconds.
const SETTLED: f64 = 0.6;
/// Nobody has to find a place again in a film that is shorter than this, or so close to its beginning or its end. In seconds.
const LONG: f64 = 60.0;
const EDGE: f64 = 5.0;
/// What belongs to a chapter that somebody has marked while something was happening: so many seconds before it, and after it.
const AROUND: f64 = 15.0;
/// Whoever wants to go back from a chapter that began less than so many seconds ago means the one before it.
const JUST_BEGUN: f64 = 2.0;
/// The clock may be so many seconds beside the place that it was sent to.
const BESIDE: f64 = 0.05;

/// What music is played on.
pub const DECK: Color = Color::hex(0x0E1110);
/// Width of a button among the tools of a song.
const TOOL: f32 = 34.0;
/// Height of the tools for cutting, with the space between them and what lies below. A window that is lower than `ROOM_TO_EDIT` has no
/// room for them.
const EDIT: f32 = 46.0;
const ROOM_TO_EDIT: f32 = 190.0;
/// The sign for cutting a part out of the picture, as in the viewer.
const CROP: char = '\u{E7A8}';
/// Most of the time it is over before anybody has noticed that nothing goes on.
const PATIENCE: f64 = 0.4;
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
    pub const CONVERT: u32 = 16;
    pub const CLEAR_TRIM: u32 = 17;
    pub const MARK_START: u32 = 18;
    pub const MARK_END: u32 = 19;
    pub const GO_TIME: u32 = 20;
    pub const FRAME_BACK: u32 = 21;
    pub const FRAME_NEXT: u32 = 22;
    pub const SUBTITLE_BOX: u32 = 24;
    pub const AROUND_CHAPTER: u32 = 26;
    pub const CHAPTER_BACK: u32 = 27;
    pub const CHAPTER_NEXT: u32 = 28;
    pub const COPY: u32 = 29;
    pub const SAVE: u32 = 30;
    pub const EDIT_TOOLS: u32 = 40;
    pub const CROP: u32 = 41;
    /// These only lead to others beside them, as [`SOUNDS`] does.
    pub const GO: u32 = 50;
    pub const CAPTIONS: u32 = 51;
    pub const CAPTURE: u32 = 52;
    pub const OPEN_WITH: u32 = 53;
    pub const VIEW: u32 = 54;
    /// From here on they are counted.
    pub const SPEED: u32 = 100;
    pub const SOUND: u32 = 500;
    pub const TRACK: u32 = 1000;
    pub const CHAPTER: u32 = 5000;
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
    /// The folder of that archive, or of the outermost one around it.
    home: Option<PathBuf>,
    /// Holds that archive as a file if it lies in another one, see [`Bundle::keep`](crate::place::Bundle::keep).
    keep: Option<Arc<WindowSession>>,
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
        let (archive, is_inside, home, keep) = match place {
            Place::Folder(_) => (None, false, None, None),
            Place::Archive(bundle) => (Some(bundle.info.path.clone()), bundle.inside.is_some(), Some(bundle.home()), bundle.keep()),
        };
        Films { entries: nodes.iter().filter_map(entry).collect(), archive, is_inside, home, keep }
    }

    /// All films next to this one, and its position among them. If it is music, that is all music instead.
    pub fn around(file: &Path) -> Around {
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        let folder = file.parent().unwrap_or(Path::new("."));
        let opened = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // Whoever opens it may have written the name differently than it is on the disk.
        let loosely = opened.to_lowercase();
        let kind = if kind_of(&opened) == Kind::Audio { Kind::Audio } else { Kind::Video };
        let found = std::fs::read_dir(folder)?.flatten().filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            let size = meta.len();
            // The listing of a folder does not show the others either.
            let is_shown = meta.file_attributes() & HIDDEN_OR_SYSTEM == 0 && kind_of_file(&name, size) == kind;
            // A file that was opened on purpose is played whatever its name says.
            let is_wanted = is_shown || name.to_lowercase() == loosely;
            is_wanted.then(|| Entry { origin: Origin::File(folder.join(&name)), name, size, has_checksum: false, node: None })
        });
        let mut entries: Vec<Entry> = found.collect();
        // Like in Explorer.
        entries.sort_by_cached_key(|entry| names::sort_key(&entry.name));
        let same = entries.iter().position(|entry| entry.name == opened);
        let at = same.or_else(|| entries.iter().position(|entry| entry.name.to_lowercase() == loosely)).ok_or(io::ErrorKind::NotFound)?;
        Ok((Films { entries, archive: None, is_inside: false, home: None, keep: None }, at))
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

/// What the window that converts something has to know. The part goes from `start` to `end` in seconds. Where one of them is missing,
/// it begins with the file or ends with it.
#[derive(Clone, Debug, PartialEq)]
pub struct ConvertLaunch {
    pub source: MediaSource,
    /// There are no pictures in it, whatever the file is called.
    pub is_music: bool,
    pub duration: Option<f64>,
    pub start: Option<f64>,
    pub end: Option<f64>,
    /// Only this part of the pictures.
    pub crop: Option<FilmCrop>,
}

type Copier = Arc<dyn Fn(Option<isize>, &[u8], &str) -> Result<(), String> + Send + Sync>;
type Picker = Arc<dyn Fn(HWND, &str) -> Option<PathBuf>>;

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
    /// Opens another window, outside of any frame.
    convert: Arc<dyn Fn(ConvertLaunch, Option<isize>) + Send + Sync>,
    /// Puts the file of a picture with this name into the clipboard.
    copy: Copier,
    /// Asks where a picture is to be saved, beginning with this name.
    pick: Picker,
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
            convert: Arc::new(|launch, over| {
                let kind = if launch.is_music { crate::mediaform::FormKind::Audio } else { crate::mediaform::FormKind::Video };
                let trim = (launch.start.is_some() || launch.end.is_some()).then_some((launch.start, launch.end));
                crate::mediaform::launch_played(launch.source, kind, trim, launch.crop, launch.duration, over, &Config::load());
            }),
            copy: Arc::new(|owner, data, name| shell::copy_picture(owner, data, None, name).map_err(|e| e.message())),
            pick: Arc::new(|hwnd, name| shell::pick_new_file(hwnd, tr("현재 화면 저장", "Save this frame"), name)),
        }
    }
}

/// Tests must not change the settings of whoever runs them.
fn write_down(change: impl FnOnce(&mut Config)) {
    if cfg!(not(test)) {
        Config::update(change);
    }
}

/// Whether one of them is only larger than the other. Whole numbers of pixels are never quite right.
fn is_same_shape(a: (u32, u32), b: (u32, u32)) -> bool {
    let (one, other) = (a.0 as f64 * b.1 as f64, a.1 as f64 * b.0 as f64);
    (one - other).abs() <= one.max(other) * 0.01
}

/// Seconds that Windows gives somebody for the second half of a double click.
fn double_click_time() -> f64 {
    unsafe { GetDoubleClickTime() as f64 / 1000.0 }
}

/// "1:02:03" if the `whole` film takes hours, otherwise "2:03".
pub fn clock(seconds: f64, whole: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    let (hours, minutes, rest) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 || whole >= 3600.0 { format!("{hours}:{minutes:02}:{rest:02}") } else { format!("{minutes}:{rest:02}") }
}

/// "1:23.4", which never says more than has gone by, as [`clock`] does.
fn clock_tenths(seconds: f64) -> String {
    // 0.3 is a little less than three tenths.
    let tenths = (seconds.max(0.0) * 10.0 + 1e-6) as u64;
    format!("{}.{}", clock((tenths / 10) as f64, 0.0), tenths % 10)
}

/// "1:23.433", to the nearest millisecond.
fn clock_millis(seconds: f64) -> String {
    let all = (seconds.max(0.0) * 1000.0).round() as u64;
    format!("{}.{:03}", clock((all / 1000) as f64, 0.0), all % 1000)
}

/// "0:12~0:45", or "0:01.2~0:01.5" if both are in the same second.
fn part_of(start: f64, end: f64, whole: f64) -> String {
    let (from, to) = (clock(start, whole), clock(end, whole));
    if from == to { format!("{}~{}", clock_tenths(start), clock_tenths(end)) } else { format!("{from}~{to}") }
}

/// "0.1", or "0.04" for what is shorter than that.
fn little_time(seconds: f64) -> String {
    if seconds < 0.0995 { format!("{:.2}", seconds.max(0.01)) } else { format!("{seconds:.1}") }
}

/// The other way around, in seconds: "83", "1:23.5" or "1:02:03.25". `None` if it is no time.
fn read_clock(text: &str) -> Option<f64> {
    let (whole, fraction) = text.trim().split_once('.').unwrap_or((text.trim(), ""));
    let is_number = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = whole.split(':').collect();
    if parts.len() > 3 || !is_number(fraction) || !parts.iter().all(|part| !part.is_empty() && is_number(part)) {
        return None;
    }
    let mut minutes = 0.0;
    for part in &parts[..parts.len() - 1] {
        minutes = minutes * 60.0 + part.parse::<f64>().ok()?;
    }
    // Whatever stands behind a colon has to be less than 60.
    if parts[1..].iter().any(|part| part.parse::<f64>().is_ok_and(|part| part >= 60.0)) {
        return None;
    }
    // Read at once, so that 83.4 is the same number as everywhere else.
    let seconds = format!("{}.{fraction}0", parts[parts.len() - 1]).parse::<f64>().ok()?;
    Some(minutes * 60.0 + seconds).filter(|time| time.is_finite())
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

/// What lies around a chapter, without leaving the film.
fn around(chapter: &Chapter, whole: f64) -> (f64, f64) {
    ((chapter.start - AROUND).max(0.0), (chapter.start + AROUND).min(whole))
}

fn tell_delay(delay: f64) -> String {
    match delay {
        d if d > 0.0 => trf!("자막 싱크 {d}초 느리게", "Subtitles {d} s later"),
        d if d < 0.0 => trf!("자막 싱크 {}초 빠르게", "Subtitles {} s earlier", -d),
        _ => tr("자막 싱크 원래대로", "Subtitle timing reset").to_string(),
    }
}

// ---- menus and cards ----

/// Asks for the time to go to.
struct Jump {
    edit: Edit,
    /// Where it was when somebody asked.
    now: String,
    /// Why it does not go there.
    problem: Option<String>,
    /// The key that has asked for it, if it also writes something. As long as it is held down, nothing of that is meant for the field.
    opener: Option<u32>,
    /// Something that this key has written is still to come. Windows only says so after the frame that the key itself had.
    skips_letter: bool,
}

/// Whether a key may write something. With Ctrl and Alt together, that depends on the keyboard: on a German one, they make an @ of Q.
fn writes(chord: KeyChord) -> bool {
    const SIGNS: [VIRTUAL_KEY; 12] =
        [VK_SPACE, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_PLUS, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD];
    // Digits, letters, and the numbers and signs of the number pad.
    let is_sign = matches!(chord.vk, 0x30..=0x39 | 0x41..=0x5A | 0x60..=0x6F) || SIGNS.iter().any(|key| key.0 as u32 == chord.vk);
    is_sign && chord.ctrl == chord.alt
}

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

/// The same as [`clock`], but always with two digits for the minutes, so that nothing moves.
fn deck_clock(seconds: f64, whole: f64) -> String {
    format!("{:0>5}", clock(seconds, whole))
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
        let card = area.center(width, 22.0 + 30.0 + lines.max(18.0) + source + bar + below + 22.0);
        // In a low window, the buttons at the top stay free as long as all of it can be seen.
        let card = c.snapped(Rect { y: card.y.max(HEAD + 4.0).min(area.bottom() - card.h - 4.0), ..card });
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

// ---- music ----

/// Where everything goes that is said about something that can only be heard: its name with what is known about it below, and at the
/// right the time with the whole length below.
#[derive(Debug)]
struct Deck {
    name: Rect,
    rest: Rect,
    time: Rect,
    whole: Rect,
}

impl Deck {
    const LINES: (f32, f32) = (26.0, 20.0);
    const CLOCK: Font = Font::new(24.0, 600);
    /// Height of the tools below it, with the line that shows where it is.
    const FOOT: f32 = 62.0;
    /// Height of the bar at the top in a low window.
    const HEAD: f32 = 36.0;
    /// A window that is lower than that has no room for subtitles of their own.
    const LOW: f32 = 300.0;

    /// Lines do not get any longer than this, however large the window is.
    fn column(area: Rect) -> Rect {
        area.center((area.w - 32.0).min(620.0), area.h)
    }

    /// In the middle of `room`. `clock` is how much the time needs.
    fn new(room: Rect, clock: f32) -> Deck {
        let column = Deck::column(room);
        let mut left = column.center(column.w, Deck::LINES.0 + Deck::LINES.1);
        let mut right = left.cut_right(clock, 24.0);
        let name = left.cut_top(Deck::LINES.0, 0.0);
        let time = right.cut_top(Deck::LINES.0, 0.0);
        Deck { name, rest: left, time, whole: right }
    }
}

/// What has room next to the tools of a song.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Spare {
    slider: f32,
    has_info: bool,
    /// For the name of the next song, or nothing.
    peek: f32,
}

impl Spare {
    /// `room` is what the buttons leave that are always there.
    fn new(room: f32, has_next: bool) -> Spare {
        let slider = if room >= 40.0 { room.min(64.0) } else { 0.0 };
        let left = room - slider;
        // The name of the next song says more than a button that is in the menu as well.
        let has_info = left >= if has_next { TOOL + 150.0 } else { TOOL };
        let left = left - 12.0 - if has_info { TOOL } else { 0.0 };
        Spare { slider, has_info, peek: if has_next && left >= 80.0 { left } else { 0.0 } }
    }
}

// ---- tools for cutting ----

#[derive(Clone, Copy)]
enum Sign {
    Icon(char),
    Text(&'static str),
}

impl From<char> for Sign {
    fn from(glyph: char) -> Sign {
        Sign::Icon(glyph)
    }
}

/// One of the tools that a film is cut with.
#[derive(Clone, Copy)]
struct EditTool {
    command: u32,
    sign: Sign,
    label: &'static str,
    /// The action whose key is shown in the tooltip.
    action: Option<PlayerAction>,
    is_enabled: bool,
}

/// The three groups of tools for cutting, kept on the stack so drawing them needs no heap allocation.
struct EditGroups {
    items: [EditTool; 7],
    len: usize,
}

impl EditGroups {
    fn groups(&self) -> [&[EditTool]; 3] {
        [&self.items[..2], &self.items[2..5], &self.items[5..self.len]]
    }

    fn all(&self) -> &[EditTool] {
        &self.items[..self.len]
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
    /// What the keys mean.
    shortcuts: Bindings<PlayerAction>,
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
    /// Parts of a notch that the wheel has turned, and whether they were meant to go through the film and not to change how loud it is.
    wheel: f32,
    wheel_seeks: bool,
    /// Where the button went down on the film, unless that was the second half of a double click.
    press: Option<(f32, f32)>,
    /// When a click counts, if no other one makes it a double click until then.
    click_due: Option<f64>,
    /// Where the mouse has pulled the film to, from 0 to 1, as long as it holds on to it.
    pulled: Option<f32>,
    /// The part of this film that somebody wants to have, in seconds. Never written down. If both are there, the start comes first.
    trim_start: Option<f64>,
    trim_end: Option<f64>,
    /// Somebody is choosing a part of the pictures. The film stands still meanwhile, and all that they do belongs to that.
    crop: Option<CropSession>,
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
    /// The tools for cutting are there. They stay until somebody puts them away, also for the next film.
    edits: bool,
    jump: Option<Jump>,
    /// The subtitles in the menu as it was opened. More of them may have been found since then.
    listed: Vec<Which>,
    /// The same for chapters, and the one that the menu is about.
    listed_chapters: Vec<Chapter>,
    meant: Option<Chapter>,
    /// Where the line was in the last frame that shows where the film is, if it was there.
    bar: Option<Rect>,
    /// The same for how loud it is.
    slider: Option<Rect>,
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
            shortcuts: Bindings::new(&config.shortcuts),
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
            wheel_seeks: false,
            press: None,
            click_due: None,
            pulled: None,
            trim_start: None,
            trim_end: None,
            crop: None,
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
            edits: false,
            jump: None,
            listed: Vec::new(),
            listed_chapters: Vec::new(),
            meant: None,
            bar: None,
            slider: None,
            info: FactsView::new(),
            facts: None,
            leave: None,
        };
        player.info.key = player.shortcuts.hint(PlayerAction::Info);
        player.arrive();
        player
    }

    fn entry(&self) -> &Entry {
        &self.films.entries[self.at]
    }

    pub fn title(&self) -> String {
        self.entry().name.clone()
    }

    /// Whoever listens to something does not want to read about films.
    pub fn is_music(&self) -> bool {
        kind_of(&self.entry().name) == Kind::Audio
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
        self.shortcuts = Bindings::new(&config.shortcuts);
        self.info.key = self.shortcuts.hint(PlayerAction::Info);
        ui.s.animating = true;
    }

    /// The window goes on with something else.
    pub fn remember(&mut self) {
        self.forget_click();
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
        self.config.remember_video && !self.config.is_secret() && !self.is_music()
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
        self.open_at(ui, to);
    }

    fn open_at(&mut self, ui: &mut Ui, to: usize) {
        if to >= self.films.entries.len() {
            return;
        }
        self.at = to;
        self.forget_click();
        self.stop_bringing();
        let origin = self.entry().origin.clone();
        self.playback = Playback::open(origin.clone(), self.config.video_room(), self.tools.find.clone(), self.waker);
        self.captions = Captions::find(&origin, self.waker);
        (self.pulled, self.waits_since, self.note, self.ending) = (None, None, None, None);
        // Whatever was asked for the last one and only comes now has nothing to do with this one.
        (self.is_told, self.looking, self.opening, self.picked, self.coming) = (false, None, None, channel(), None);
        (self.menu, self.facts, self.trim_start, self.trim_end) = (None, None, None, None);
        (self.jump, self.meant, self.bar, self.crop) = (None, None, None, None);
        self.listed.clear();
        self.listed_chapters.clear();
        self.arrive();
        if self.is_song() {
            // Its name is there for as long as it is played.
            ui.s.animating = true;
        } else {
            let name = shorten(&self.entry().name, 40);
            self.say(ui, &name);
        }
    }

    fn go_by(&mut self, ui: &mut Ui, forward: bool) {
        match (forward, self.at) {
            (true, at) if at + 1 < self.films.entries.len() => self.go(ui, at + 1),
            (false, at) if at > 0 => self.go(ui, at - 1),
            _ => {
                let said = match (forward, self.is_music()) {
                    (true, false) => tr("마지막 동영상입니다", "This is the last video"),
                    (false, false) => tr("첫 동영상입니다", "This is the first video"),
                    (true, true) => tr("마지막 곡입니다", "This is the last track"),
                    (false, true) => tr("첫 곡입니다", "This is the first track"),
                };
                self.say(ui, said);
            }
        }
    }

    /// It comes right out of an archive, and nobody has compared it with the checksum in there. Unpacking it does that.
    fn is_unchecked(&self) -> bool {
        self.entry().has_checksum && self.playback.is_direct()
    }

    fn is_open(&self) -> bool {
        matches!(self.playback.status(), Status::Running)
    }

    /// There is nothing to be seen, so the page is about the song. Until it is open, its name says that.
    fn is_song(&self) -> bool {
        if self.is_open() { !self.playback.has_pictures() } else { self.is_music() }
    }

    /// Nothing is behind the controls of a song that they would have to make way for.
    fn controls(&self) -> Controls {
        if self.is_song() { Controls::Always } else { self.config.video_controls }
    }

    /// Height of the bar at the top and of the tools.
    fn edges(&self, stage: Rect) -> (f32, f32) {
        let edit = self.edit_height(stage);
        match self.is_song() {
            false => (HEAD, FOOT - 18.0 + edit),
            true if stage.h < Deck::LOW => (Deck::HEAD, Deck::FOOT + edit),
            true => (HEAD, Deck::FOOT + edit),
        }
    }

    /// Height of the tools for cutting, which is nothing as long as they are not there.
    fn edit_height(&self, stage: Rect) -> f32 {
        if self.edits && self.is_open() && !self.is_cropping() && stage.h >= ROOM_TO_EDIT { EDIT } else { 0.0 }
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
            ui.s.animating = true;
            if !self.is_song() {
                let position = self.position();
                self.tell(ui, position);
            }
        }
    }

    fn step(&mut self, ui: &mut Ui, by: f64) {
        // After the end there is nothing.
        if by < 0.0 || !self.playback.is_over() {
            self.seek(ui, self.playback.time() + by);
        }
    }

    /// By one picture, or by a moment of a song.
    fn step_little(&mut self, ui: &mut Ui, forward: bool) {
        if !self.is_open() {
            return;
        }
        let is_song = self.is_song();
        if !is_song {
            self.playback.pause();
        }
        if forward && self.playback.is_over() {
            return;
        }
        self.ending = None;
        let (step, is_by_picture) = (self.little(), self.playback.knows_pictures());
        let has_moved = if is_by_picture {
            self.playback.picture_beside(forward).is_some_and(|time| self.playback.seek_exactly(time, step))
        } else {
            let last = self.playback.duration().map_or(f64::MAX, |whole| (whole - step).max(0.0));
            let from = self.playback.time();
            // Many small steps still end up at 0.3, and not a little beside it.
            let to = |time: f64| (time * 1e9).round() / 1e9;
            if forward { from < last - 1e-6 && self.playback.seek_exactly(to(from + step), step) } else { from > 0.0 && self.playback.seek_exactly(to(from.min(last) - step), step) }
        };
        let time = self.playback.time();
        let time = if is_song { clock_tenths(time) } else { clock_millis(time) };
        let sign = if forward { '+' } else { '-' };
        let text = match (has_moved, is_by_picture) {
            // That is the first one, or the last one.
            (false, _) => time,
            (true, true) => trf!("{time} ({sign}1프레임)", "{time} ({sign}1 frame)"),
            // Some pictures may be left out, or come twice, and nobody is to think that he has seen each of them.
            (true, false) => {
                let step = little_time(step);
                trf!("{time} ({sign}{step}초)", "{time} ({sign}{step} s)")
            }
        };
        self.tell(ui, text);
    }

    /// How far that is, in seconds.
    fn little(&mut self) -> f64 {
        if self.is_song() { MOMENT } else { 1.0 / self.playback.frame_rate().unwrap_or(USUAL_RATE) }
    }

    /// Asks where to go.
    fn ask_time(&mut self, ui: &mut Ui) {
        if !self.is_open() {
            return;
        }
        if self.playback.duration().is_none() {
            return self.say(ui, tr("길이를 알 수 없어 시간으로 이동할 수 없습니다", "Cannot go to a time because the length is not known"));
        }
        self.jump = Some(Jump { edit: Edit::default(), now: clock_millis(self.playback.time()), problem: None, opener: None, skips_letter: false });
        ui.s.focus = Some(id("jump-time"));
        ui.s.animating = true;
    }

    /// Goes to the time that somebody has written, or returns why that is not possible.
    fn jump_to(&mut self, ui: &mut Ui, text: &str) -> Result<(), String> {
        let whole = self.playback.duration().unwrap_or(0.0);
        let Some(time) = read_clock(text) else { return Err(tr("83, 1:23.5, 1:02:03처럼 입력해 주세요", "Enter it like 83, 1:23.5 or 1:02:03").into()) };
        if time > whole {
            return Err(trf!("0:00부터 {}까지 입력할 수 있습니다", "Enter a time from 0:00 to {}", clock_tenths(whole)));
        }
        self.ending = None;
        let frame = self.little();
        if !self.playback.seek_exactly(time, frame) {
            // As close to the end as ffmpeg gets.
            self.playback.seek(time);
        }
        let place = clock_millis(self.playback.time());
        self.say(ui, &trf!("{} 위치로 이동했습니다", "Moved to {}", place.trim_end_matches('0').trim_end_matches('.')));
        Ok(())
    }

    /// Low enough for the window of a song.
    fn show_jump(&mut self, ui: &mut Ui) {
        let Some(mut jump) = self.jump.take().filter(|_| self.is_open()) else { return };
        let whole = self.playback.duration().unwrap_or(0.0);
        if let Some(opener) = jump.opener {
            let keys = &mut ui.s.input.keys;
            if !keys.iter().all(|key| key.again && key.code as u32 == opener) {
                // What a key writes comes before any other key, so nothing that somebody writes here on purpose is ever lost. That may also
                // be the same key once more.
                (jump.opener, jump.skips_letter) = (None, false);
            } else if let Some(key) = keys.last() {
                // It is still held down. Ctrl or Alt may have been let go before it.
                jump.skips_letter = writes(KeyChord::of(key));
                keys.clear();
            }
        }
        if jump.skips_letter && !ui.s.input.text.is_empty() {
            ui.s.input.text.remove(0);
            jump.skips_letter = false;
        }
        let (mut goes, mut stops) = (false, ui.key(VK_ESCAPE));
        ui.dialog("jump", 350.0, 114.0, |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut rows = card.inset_xy(16.0, 12.0);
            let title = rows.cut_top(20.0, 8.0);
            c.text(title, tr("시간으로 이동", "Go to time"), STRONG, Align::Left, t.text);
            c.text(title, &format!("0:00 – {}", clock(whole, whole)), SMALL.tabular(), Align::Right, t.dim);
            let mut row = rows.cut_top(34.0, 6.0);
            // The keyboard gets to them in the order in which they are drawn.
            let (go, stop) = (tr("이동", "Go"), tr("취소", "Cancel"));
            let stop_place = row.cut_right(ui.button_width(stop, false), 8.0);
            let go_place = row.cut_right(ui.button_width(go, false), 8.0);
            let (changed, submitted) = ui.field("jump-time", row, &mut jump.edit, None, &jump.now, false);
            if changed {
                jump.problem = None;
            }
            goes = ui.button("jump-go", go_place, None, go, Look::Primary) || submitted;
            stops |= ui.button("jump-stop", stop_place, None, stop, Look::Normal);
            let (text, color) = match &jump.problem {
                Some(problem) => (problem.as_str(), t.danger),
                None => (tr("예: 83, 1:23.5, 1:02:03", "For example: 83, 1:23.5, 1:02:03"), t.dim),
            };
            c.text(rows, text, SMALL, Align::Left, color);
        });
        // Nothing of this is meant for the film. Tab goes from one to the next.
        ui.s.input.keys.retain(|key| key.code == VK_TAB.0);
        ui.s.input.text.clear();
        if stops {
            ui.s.animating = true;
            return;
        }
        if goes {
            ui.s.animating = true;
            match self.jump_to(ui, &jump.edit.text()) {
                Ok(()) => return,
                Err(problem) => jump.problem = Some(problem),
            }
            // Whatever is written next takes its place.
            jump.edit.select_all();
            ui.s.focus = Some(id("jump-time"));
        }
        self.jump = Some(jump);
    }

    /// "12:34 / 1:23:45"
    fn position(&self) -> String {
        match self.playback.duration() {
            Some(whole) => format!("{} / {}", clock(self.playback.time(), whole), clock(whole, whole)),
            None => clock(self.playback.time(), 0.0),
        }
    }

    // ---- a part of it ----

    /// The part begins with the picture that can be seen, or ends where the film is now. A mark on the wrong side of the new one goes away.
    fn mark(&mut self, ui: &mut Ui, is_start: bool) {
        if !self.is_open() {
            return;
        }
        let Some(whole) = self.playback.duration().filter(|whole| *whole > 0.0) else {
            return self.say(ui, tr("길이를 알 수 없어 구간을 표시할 수 없습니다", "A part cannot be marked because the length is not known"));
        };
        // In the middle of a picture, the part would only begin with the next one.
        let begin = self.playback.picture_begins().filter(|_| is_start && !self.playback.is_over());
        let at = begin.unwrap_or(self.playback.time()).clamp(0.0, whole);
        let time = clock_tenths(at);
        let text = if is_start {
            if is_too_short(at, whole) {
                return self.say(ui, tr("맨 끝은 시작으로 표시할 수 없습니다", "The very end cannot be the start"));
            }
            self.trim_start = Some(at);
            self.trim_end = self.trim_end.filter(|end| !is_too_short(at, *end));
            trf!("시작 {}", "Start {}", time)
        } else {
            if is_too_short(0.0, at) {
                return self.say(ui, tr("맨 처음은 끝으로 표시할 수 없습니다", "The very beginning cannot be the end"));
            }
            self.trim_end = Some(at);
            match self.trim_start.take_if(|start| is_too_short(*start, at)) {
                Some(_) => trf!("끝 {} · 시작 표시는 지웠습니다", "End {} · start mark cleared", time),
                None => trf!("끝 {}", "End {}", time),
            }
        };
        self.say(ui, &text);
    }

    fn marked_part(&self) -> String {
        let whole = self.playback.duration().unwrap_or(0.0);
        part_of(self.trim_start.unwrap_or(0.0), self.trim_end.unwrap_or(whole), whole)
    }

    fn is_marked(&self) -> bool {
        self.trim_start.is_some() || self.trim_end.is_some()
    }

    fn clear_trim(&mut self, ui: &mut Ui) {
        if self.is_marked() {
            (self.trim_start, self.trim_end) = (None, None);
            self.say(ui, tr("구간 표시를 지웠습니다", "Cleared trim selection"));
        }
    }

    // ---- chapters ----

    /// Those that begin before the film is over.
    fn chapters(&self) -> &[Chapter] {
        let all = self.playback.chapters();
        let whole = self.playback.duration().filter(|whole| *whole > 0.0 && self.is_open()).unwrap_or(-1.0);
        &all[..all.partition_point(|chapter| chapter.start <= whole)]
    }

    /// With a name in any case.
    fn named_chapter(&self, at: usize) -> Chapter {
        let chapter = &self.chapters()[at];
        let title = if chapter.title.is_empty() { trf!("챕터 {}", "Chapter {}", at + 1) } else { chapter.title.clone() };
        Chapter { title, ..*chapter }
    }

    /// The one that this time belongs to. There may be none before the first one.
    fn chapter_at(&self, time: f64) -> Option<usize> {
        self.chapters().partition_point(|chapter| chapter.start <= time + BESIDE).checked_sub(1)
    }

    /// The one whose pin is under the mouse, or next to it.
    fn pin_at(&self, x: f32, area: Rect) -> Option<usize> {
        const NEAR: f32 = 5.0;
        let whole = self.playback.duration()?;
        let far = |chapter: &Chapter| (area.x + area.w * (chapter.start / whole) as f32 - x).abs();
        let all = self.chapters().iter().enumerate().map(|(at, chapter)| (at, far(chapter)));
        all.filter(|(_, far)| *far <= NEAR).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(at, _)| at)
    }

    /// What is said about a place that the mouse points at, or about the chapter whose pin it is.
    fn told_at(&self, time: f64, pin: Option<usize>, whole: f64, longest: usize) -> String {
        let time = pin.map_or(time, |pin| self.chapters()[pin].start);
        match pin.or(self.chapter_at(time)) {
            Some(at) => format!("{} · {}", clock(time, whole), shorten(&self.named_chapter(at).title, longest)),
            None => clock(time, whole),
        }
    }

    /// Exactly to its beginning.
    fn go_to_chapter(&mut self, ui: &mut Ui, chapter: &Chapter) {
        if !self.is_open() {
            return;
        }
        self.ending = None;
        let frame = self.little();
        if !self.playback.seek_exactly(chapter.start, frame) {
            // As close to the end as ffmpeg gets.
            self.playback.seek(chapter.start);
        }
        let whole = self.playback.duration().unwrap_or(0.0);
        self.tell(ui, format!("{} · {}", clock(chapter.start, whole), shorten(&chapter.title, 40)));
    }

    fn go_by_chapter(&mut self, ui: &mut Ui, forward: bool) {
        if !self.is_open() {
            return;
        }
        if self.chapters().is_empty() {
            return self.say(ui, tr("챕터가 없습니다", "There are no chapters"));
        }
        let (time, now) = (self.playback.time(), self.chapter_at(self.playback.time()));
        let to = if forward {
            Some(now.map_or(0, |now| now + 1)).filter(|next| *next < self.chapters().len())
        } else {
            now.and_then(|now| if time - self.chapters()[now].start > JUST_BEGUN { Some(now) } else { now.checked_sub(1) })
        };
        match to {
            Some(at) => self.go_to_chapter(ui, &self.named_chapter(at)),
            None => self.say(ui, if forward { tr("마지막 챕터입니다", "This is the last chapter") } else { tr("첫 챕터입니다", "This is the first chapter") }),
        }
    }

    /// Marks what lies around the chapter that the menu was about.
    fn mark_around(&mut self, ui: &mut Ui) {
        let Some((chapter, whole)) = self.meant.clone().zip(self.playback.duration()).filter(|_| self.is_open()) else { return };
        let (start, end) = around(&chapter, whole);
        (self.trim_start, self.trim_end) = (Some(start), Some(end));
        self.say(ui, &trf!("구간 {} · {}", "Part {} · {}", self.marked_part(), shorten(&chapter.title, 30)));
    }

    /// What the menu of the chapter `at` says about that.
    fn around_entry(&mut self, at: usize) -> Option<MenuItem> {
        let (whole, _) = (self.playback.duration()?, self.chapters().get(at)?);
        let chapter = self.named_chapter(at);
        let (start, end) = around(&chapter, whole);
        self.meant = Some(chapter);
        let label = trf!("현재 마커 앞뒤 {}초 구간 선택", "Select {} s around this marker", AROUND);
        Some(MenuItem::new(command::AROUND_CHAPTER, None, label).hint(&part_of(start, end, whole)))
    }

    /// Short lines over the one that shows where the film is, with a dark edge because they may lie on what has been played.
    fn draw_chapters(&self, ui: &Ui, area: Rect, whole: f64, pin: Option<usize>) {
        let (c, t) = (ui.c, ui.t);
        let round = if ui.style.hairlines { 0.0 } else { 1.0 };
        let draw = |chapter: &Chapter, is_meant: bool| {
            let high = 7.0 + if is_meant { ui.style.grow(2.0) } else { 0.0 };
            let x = area.x + area.w * (chapter.start / whole) as f32;
            let line = c.snapped(Rect::new(x - 1.0, area.cy() - high / 2.0, 2.0, high));
            c.fill(line.inset(-1.0), round * 2.0, Color::BLACK.alpha(0.55));
            c.fill(line, round, if is_meant { t.accent } else { t.text.alpha(0.9) });
            x
        };
        let mut last = f32::NEG_INFINITY;
        for (at, chapter) in self.chapters().iter().enumerate() {
            if pin == Some(at) {
                continue;
            }
            let x = area.x + area.w * (chapter.start / whole) as f32;
            // Skip overlapping sub-pixel pins so even thousands of markers stay fast.
            if x - last < 2.0 {
                continue;
            }
            last = draw(chapter, false);
        }
        if let Some(chapter) = pin.and_then(|at| self.chapters().get(at)) {
            draw(chapter, true);
        }
    }

    /// What can be made into something else, whether it lies in a folder or in an archive. `None` if there is nothing to play at all.
    fn source(&self) -> Option<MediaSource> {
        match &self.entry().origin {
            Origin::File(path) => (!path.as_os_str().is_empty()).then(|| MediaSource::File(path.clone())),
            Origin::Item { info, index, password } => {
                let packed = ArchiveSource::new(info.clone(), *index, password.clone(), self.config.video_room())?;
                let folder = self.films.home.clone().unwrap_or(packed.folder);
                Some(MediaSource::Archive(ArchiveSource { folder, keep: self.films.keep.clone(), ..packed }))
            }
        }
    }

    fn can_convert(&self) -> bool {
        self.source().is_some()
    }

    fn convert(&mut self, ui: &mut Ui) {
        self.convert_part(ui, None);
    }

    /// Together with what is marked in its time, only this part of its pictures.
    fn convert_part(&mut self, ui: &mut Ui, crop: Option<FilmCrop>) {
        let Some(source) = self.source() else { return };
        self.playback.pause();
        let launch = ConvertLaunch { source, is_music: self.is_song(), duration: self.playback.duration(), start: self.trim_start, end: self.trim_end, crop };
        let open = self.tools.convert.clone();
        ui.later(move |hwnd| open(launch, (!hwnd.0.is_null()).then_some(hwnd.0 as isize)));
    }

    // ---- a part of its pictures ----

    /// Whether there is a picture of which somebody can choose a part.
    fn can_crop(&self) -> bool {
        self.is_open() && self.card().is_none() && self.can_convert() && self.playback.has_pictures() && self.playback.picture_size().is_some()
    }

    /// Lets somebody choose a part of the pictures, which then goes to the window that converts the film. The film stands still for that.
    pub(crate) fn start_crop(&mut self, ui: &mut Ui) {
        if self.is_cropping() {
            return;
        }
        let Some((w, h)) = self.shown_size().filter(|_| self.can_crop()) else {
            return self.say(ui, tr("자를 화면이 없습니다", "There is no picture to crop"));
        };
        self.playback.pause();
        if self.pulled.take().is_some() {
            self.playback.hold(false);
        }
        (self.ending, self.menu, self.jump, self.note) = (None, None, None, None);
        // No picture is made of it here, so its format means nothing.
        self.crop = Some(CropSession::new(w, h, CropFormat::Png));
        ui.s.animating = true;
    }

    pub(crate) fn is_cropping(&self) -> bool {
        self.crop.is_some()
    }

    /// How large the pictures are as they are seen. Those of ffmpeg may be smaller here than in the file, which knows better then.
    fn shown_size(&mut self) -> Option<(u32, u32)> {
        let (w, h) = self.playback.picture_size()?;
        let movie = self.playback.study();
        let own = movie.as_ref().and_then(|movie| movie.of(crate::filminfo::Kind::Video).next()).and_then(Track::upright);
        Some(own.filter(|own| is_same_shape(*own, (w, h))).unwrap_or((w, h)))
    }

    /// The selection and its tools, like those for a picture.
    fn crop_frame(&mut self, ui: &mut Ui, area: Rect) {
        let Some(mut session) = self.crop.take() else { return };
        let Some((w, h)) = self.playback.picture_size().filter(|_| self.is_open() && self.card().is_none()) else {
            // There is something else to be told.
            ui.s.animating = true;
            return;
        };
        let zoom = (area.w / w as f32).min(area.h / h as f32);
        let (picture, stage, mouse) = (area.center(w as f32 * zoom, h as f32 * zoom), ui.stage(), ui.s.input.mouse);
        let is_blocked = ui.is_blocked();
        if !is_blocked {
            ui.s.cursor = Cursor::Arrow;
        }
        let touch = ui.touch(id("crop"), Rect { y: stage.y + HEAD, h: (stage.h - HEAD).max(0.0), ..stage });
        if touch.pressed {
            session.press(mouse, picture);
        }
        // The mouse may have gone on until the button was let go.
        if touch.held || touch.clicked {
            session.drag(mouse, picture, ui.s.input.shift);
        }
        if !touch.held {
            session.release();
        }
        if touch.hovered || session.is_held() {
            ui.s.cursor = session.cursor(mouse, picture);
        }
        viewer::draw_selection(ui, &session, picture);
        let (mut converts, mut cancels) = self.crop_tools(ui, &mut session);
        cancels |= ui.key_once(VK_ESCAPE);
        converts |= ui.key_once(VK_RETURN);
        if !is_blocked {
            let input = &mut ui.s.input;
            (input.wheel, input.right, input.middle, input.back, input.forward) = (0.0, false, false, false, false);
            // The frame itself still has to hear of Tab, which goes from one of the tools to the next.
            input.keys.retain(|key| key.code == VK_TAB.0);
            input.text.clear();
        }
        if !cancels && !converts {
            self.crop = Some(session);
            return;
        }
        ui.s.animating = true;
        if !cancels {
            // All of it is no part.
            let crop = session.rect().inside().and_then(|rect| Some(FilmCrop { rect, shown: self.shown_size()? }));
            self.convert_part(ui, crop);
        }
    }

    /// The shape of the selection, and below that what becomes of it: whether it is to be converted, and whether that is over.
    fn crop_tools(&self, ui: &mut Ui, session: &mut CropSession) -> (bool, bool) {
        const ASPECT: f32 = 62.0;
        const GAP: f32 = 8.0;
        let stage = ui.stage();
        let (label, cancel) = (tr("변환 저장…", "Convert…"), tr("취소", "Cancel"));
        let (convert_width, cancel_width) = (ui.button_width(label, true), ui.button_width(cancel, false));
        let (aspects, lower) = (ASPECT * crate::crop::Aspect::ALL.len() as f32, convert_width + GAP + cancel_width);
        // In a narrow window, there is one button for all shapes.
        let is_narrow = aspects > stage.w - 30.0;
        let aspects = if is_narrow { ASPECT * 1.5 } else { aspects };
        let width = aspects.max(lower) + 14.0;
        let bar = ui.c.snapped(Rect::new(stage.cx() - width / 2.0, stage.bottom() - viewer::CROP_BAR - 14.0, width, viewer::CROP_BAR));
        chrome::tool_card(ui, bar);
        let mut rows = bar.inset(7.0);
        let upper = rows.cut_top(viewer::CROP_ROW, viewer::CROP_GAP).center(aspects, viewer::CROP_ROW);
        viewer::crop_shapes(ui, session, upper, is_narrow);
        let mut row = rows.center(lower, viewer::CROP_ROW);
        let place = row.cut_left(convert_width, GAP);
        let converts = ui.button("crop-convert", place, Some(icon::SAVE), label, Look::Primary);
        let is_over = ui.is_over(place);
        ui.tip(id("crop-convert"), place, is_over, tr("고른 부분만 변환하기 (Enter)", "Convert only the selection (Enter)"));
        let cancels = ui.button("crop-cancel", row, None, cancel, Look::Quiet);
        let is_over = ui.is_over(row);
        ui.tip(id("crop-cancel"), row, is_over, tr("자르기 끝내기 (Esc)", "Stop cropping (Esc)"));
        (converts, cancels)
    }

    /// Lies on the line that shows where the film is, and is higher than that, so that it can be told from what has been played.
    fn draw_trim(&self, ui: &Ui, area: Rect, whole: f64) {
        if !self.is_marked() {
            return;
        }
        let (c, t) = (ui.c, ui.t);
        let x = |time: f64| area.x + area.w * (time / whole).clamp(0.0, 1.0) as f32;
        let (start, end) = (x(self.trim_start.unwrap_or(0.0)), x(self.trim_end.unwrap_or(whole)));
        c.fill(Rect::new(start, area.cy() - 3.5, end - start, 7.0), 2.0, t.accent.alpha(0.34));
        for time in [self.trim_start, self.trim_end].into_iter().flatten() {
            c.fill(c.snapped(Rect::new(x(time) - 1.0, area.cy() - 5.5, 2.0, 11.0)), 0.0, t.text);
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
        if self.card().is_some() {
            return;
        }
        let count = self.playback.sounds().len();
        if count < 2 {
            return self.say(ui, tr("다른 오디오 트랙이 없습니다", "There is no other audio track"));
        }
        self.keep_place();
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
            [film] if matches!(kind_of(&film.to_string_lossy()), Kind::Video | Kind::Audio) && film.is_file() => {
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
        let glyph = if self.is_music() { icon::MUSIC } else { icon::FILM };
        let card = match need {
            Need::Everything if self.is_music() => {
                let text = tr("재생을 돕는 프로그램 FFmpeg를 받으면 여기서 바로 들을 수 있습니다. 한 번만 받으면 됩니다.", "With FFmpeg, a program that helps with playback, you can listen to it right here. It only has to be downloaded once.");
                card(glyph, tr("Windows가 모르는 형식입니다", "Windows does not know this format"), text, &[bring, elsewhere])
            }
            Need::Everything => {
                let text = tr("재생을 돕는 프로그램 FFmpeg를 받으면 여기서 바로 볼 수 있습니다. 한 번만 받으면 됩니다.", "With FFmpeg, a program that helps with playback, you can watch it right here. It only has to be downloaded once.");
                card(glyph, tr("Windows가 모르는 형식입니다", "Windows does not know this format"), text, &[bring, elsewhere])
            }
            Need::Sound => {
                let text = tr("화면은 나오지만 소리가 나지 않습니다. 재생을 돕는 프로그램 FFmpeg를 받으면 소리도 들을 수 있습니다. 한 번만 받으면 됩니다.", "There is a picture but no sound. With FFmpeg, a program that helps with playback, you can hear it too. It only has to be downloaded once.");
                card(icon::MUTED, tr("Windows가 모르는 소리 형식입니다", "Windows does not know this sound format"), text, &[bring, elsewhere, (Answer::Without, tr("소리 없이 보기", "Watch without sound"))])
            }
            Need::Wish | Need::Speed => {
                let text = tr("재생을 돕는 프로그램 FFmpeg가 이 컴퓨터에 없습니다. 받으면 FFmpeg로 다시 엽니다. 한 번만 받으면 됩니다.", "FFmpeg, a program that helps with playback, is not on this computer. Download it to open the file again with it. It only has to be downloaded once.");
                let as_it_is = if self.is_music() { tr("그대로 듣기", "Listen as it is") } else { tr("그대로 보기", "Watch as it is") };
                card(glyph, tr("FFmpeg가 없습니다", "FFmpeg is missing"), text, &[bring, elsewhere, (Answer::Without, as_it_is)])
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
                News::Helped if self.playback.need() == Need::Speed => self.say(ui, tr("더 빠르게 재생하려고 FFmpeg로 다시 열었습니다", "Opened again with FFmpeg to play it faster")),
                News::Helped if self.playback.need() == Need::Wish => self.say(ui, tr("FFmpeg로 다시 열었습니다", "Opened again with FFmpeg")),
                News::Helped if std::mem::replace(&mut self.is_told, true) => {}
                News::Helped if matches!(self.playback.need(), Need::Sound | Need::Track) => self.say(ui, tr("Windows가 모르는 소리 형식이라 FFmpeg로 재생합니다", "Windows does not know this sound format, so FFmpeg plays it")),
                News::Helped => self.say(ui, tr("Windows가 모르는 형식이라 FFmpeg로 재생합니다", "Windows does not know this format, so FFmpeg plays it")),
                News::Says(text) => self.say(ui, &text),
                News::Ended if self.config.video_loop => self.playback.play(),
                // What comes after a song can be seen all the time.
                News::Ended => self.ending = (self.at + 1 < self.films.entries.len() && !self.is_song()).then(|| Ending::new(ui, true)),
            }
        }
        self.speed = self.playback.speed();
        if let Some(found) = self.coming.as_ref().and_then(|(task, _)| task.poll()) {
            let texts = self.coming.take().map(|(_, texts)| texts).unwrap_or_default();
            if let Ok(Ok((films, at))) = found {
                self.keep_place();
                self.films = films;
                self.open_at(ui, at);
                self.bring(texts);
            } else {
                self.say(ui, tr("파일을 열지 못했습니다", "Could not open the file"));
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
        if self.is_open() {
            // The file says where its chapters are.
            self.playback.study();
        }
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
        ui.block(blocked || self.menu.is_some() || self.jump.is_some() || self.is_cropping() || flight < 1.0);
        // What is known about the film makes room while somebody chooses a part of its pictures, and comes back after that.
        self.info.begin(ui, if self.is_cropping() { 0.0 } else { flight });
        let (c, view, area) = (ui.c, ui.stage(), self.film_area(ui));
        let is_song = self.is_song();
        // Neither of them has room in a window that was opened for a song.
        ui.s.stretch = match self.info.level {
            factsview::Level::Full => Some((700.0, 400.0)),
            _ if self.card().is_some() => Some((560.0, 310.0)),
            _ => (is_song && self.edits).then_some((480.0, 156.0 + EDIT)),
        };
        if is_song {
            c.fill(ui.window(), 0.0, DECK.fade(flight));
        // It is behind the window, and can be seen where nothing is drawn.
        } else if flight >= 1.0 && self.playback.show(c, area) {
            c.fill(Rect { h: area.y - view.y, ..view }, 0.0, Color::BLACK);
            c.fill(Rect { y: area.bottom(), h: view.bottom() - area.bottom(), ..view }, 0.0, Color::BLACK);
            if self.is_cropping() {
                c.fill(Rect { w: area.x - view.x, ..view }, 0.0, Color::BLACK);
                c.fill(Rect { x: area.right(), w: view.right() - area.right(), ..view }, 0.0, Color::BLACK);
            }
        } else {
            c.fill(ui.window(), 0.0, Color::BLACK.fade(flight));
        }
        self.mouse(ui, view);
        self.keys(ui);

        let is_cropping = self.is_cropping();
        let (when, seconds) = (self.controls(), self.config.controls_time as f64 / 10.0);
        // They stay as long as the mouse holds on to one of them.
        // Nobody can cut a film with tools that go away meanwhile. What is marked can be seen on the line below them.
        let edit = self.edit_height(view);
        self.watch.keeps_foot = edit > 0.0;
        let shown = self.watch.follow(ui, when, seconds, FOOT + edit, is_cropping || self.menu.is_some() || self.jump.is_some() || self.pulled.is_some());
        // Whoever chooses a part of the pictures has other tools there.
        let (head, foot, out) = (shown.head * flight, if is_cropping { 0.0 } else { shown.foot * flight }, self.watch.out);
        if flight >= 1.0 && !is_cropping {
            // A song says them itself where they have no room.
            let has_room = !is_song || view.h >= Deck::LOW;
            if let Some(text) = self.captions.at(self.playback.time()).filter(|_| self.config.video_subtitles && self.is_open() && has_room) {
                let lift = if when == Controls::Always { 0.0 } else { (FOOT - 22.0 + edit) * foot };
                subtitle::draw(c, area, lift, &text, self.config.subtitle_size, self.config.subtitle_background);
            }
            if !is_song {
                // Whoever cuts a film looks at its pictures, and the button would lie in front of them.
                self.middle(ui, area, edit == 0.0 && if when == Controls::Near { out.foot } else { !shown.at_rest });
            }
        }
        if !is_song {
            self.draw_note(ui, view);
        } else if self.card().is_none() {
            self.deck(ui, view, flight);
        }
        if !is_cropping {
            self.show_facts(ui, flight);
        }
        // Neither of them is clickable while it fades out.
        let is_blocked = if is_cropping { blocked || self.menu.is_some() || flight < 1.0 } else { ui.is_blocked() };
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
        // Only now, because Enter belongs to the button that has the keyboard.
        self.crop_frame(ui, area);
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
        if self.is_cropping() {
            // Whoever wants to take hold of its edges has to see them.
            if area.h > 280.0 && area.w > 160.0 {
                area.cut_top(HEAD + 12.0, 0.0);
                area.cut_bottom(viewer::CROP_BAR + 32.0, 0.0);
                area = area.inset_xy(20.0, 0.0);
            }
        } else if self.controls() == Controls::Always && area.h > 320.0 {
            let (head, foot) = self.edges(area);
            area.cut_top(head, 0.0);
            area.cut_bottom(foot, 0.0);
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
        // The few lines that a film may have in its corner are on the page of a song anyway.
        if !self.info.is_needed() || self.is_song() && self.info.level == factsview::Level::Brief {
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
        if self.is_song() && !ui.s.fullscreen {
            return;
        }
        ui.s.set_fullscreen = Some(!ui.s.fullscreen);
        // From now on it is what the user wants.
        self.came_full = false;
    }

    // ---- mouse and keys ----

    fn mouse(&mut self, ui: &mut Ui, view: Rect) {
        // The name of a song begins right below the bar, which is not as high in a low window.
        let top = self.edges(view).0;
        let page = if self.is_song() { Rect { y: view.y + top, h: (view.h - top).max(0.0), ..view } } else { below_title(view) };
        let (touch, bar, slider) = (ui.touch(id("film"), page), self.bar.take(), self.slider.take());
        // Nothing else can be pulled there. Menus, questions and whoever chooses a part of the pictures block all of it.
        ui.move_window_by(touch, true);
        if ui.is_blocked() {
            return self.forget_click();
        }
        self.clicks(ui, touch);
        let wheel = std::mem::take(&mut ui.s.input.wheel);
        if wheel != 0.0 {
            // On its own line, it is always about how loud it is.
            let seeks = self.config.video_wheel == VideoWheel::Seek && !slider.is_some_and(|slider| slider.contains(ui.s.input.mouse));
            if std::mem::replace(&mut self.wheel_seeks, seeks) != seeks {
                // What is left of a notch was meant for the other one.
                self.wheel = 0.0;
            }
            // Up is louder, or forward.
            self.wheel -= wheel;
            let notches = self.wheel.trunc();
            self.wheel -= notches;
            match notches {
                0.0 => {}
                notches if seeks => self.step(ui, notches as f64 * STEP),
                notches => self.change_volume(ui, notches as i32 * LOUDER),
            }
        }
        if std::mem::take(&mut ui.s.input.back) {
            self.go_by(ui, false);
        }
        if std::mem::take(&mut ui.s.input.forward) {
            self.go_by(ui, true);
        }
        if std::mem::take(&mut ui.s.input.middle) {
            match self.config.video_middle_click {
                VideoMiddleClick::Nothing => {}
                VideoMiddleClick::FullScreen => self.toggle_fullscreen(ui),
                VideoMiddleClick::PlayPause => self.toggle(ui),
                VideoMiddleClick::Mute => self.mute(ui),
                VideoMiddleClick::Close => self.leave = Some(Leave::Back),
            }
        }
        if std::mem::take(&mut ui.s.input.right) {
            self.forget_click();
            let at = ui.s.input.mouse;
            let anchor = Rect::new(at.0, at.1, 0.0, 0.0);
            match bar.filter(|bar| bar.contains(at)).and_then(|bar| self.pin_at(at.0, bar)) {
                Some(pin) => self.open_chapters(ui, anchor, pin),
                None => self.open_menu(ui, anchor),
            }
        }
    }

    /// Whether a key has been pressed that means this. The button that has the keyboard needs Space and Enter itself.
    fn pressed(&self, ui: &mut Ui, action: PlayerAction) -> bool {
        self.pressed_key(ui, action).is_some()
    }

    /// The same for whoever wants to know which key it was.
    fn pressed_key(&self, ui: &mut Ui, action: PlayerAction) -> Option<KeyChord> {
        let now = Now { has_button: ui.s.focus.is_some(), ..Now::default() };
        self.shortcuts.take_key(ui, action, now)
    }

    /// Clicks on the film itself. If one click and two of them both mean something, the first one waits for the second one.
    fn clicks(&mut self, ui: &mut Ui, touch: Touch) {
        let (now, mouse) = (ui.s.time, ui.s.input.mouse);
        let double = match self.config.video_double_click {
            // There is no full screen for a song, so nobody has to wait for it.
            VideoDoubleClick::FullScreen if self.is_song() && !ui.s.fullscreen => VideoDoubleClick::Nothing,
            double => double,
        };
        if ui.s.input.pressed {
            let is_second = touch.double && double != VideoDoubleClick::Nothing;
            self.press = (touch.pressed && !is_second).then_some(mouse);
            // One that comes too late, or too far away, leaves the last one as it was. Anything else takes its place.
            if self.click_due.take().is_some() && self.press.is_some() {
                self.click(ui);
            }
            if is_second {
                match double {
                    VideoDoubleClick::FullScreen => self.toggle_fullscreen(ui),
                    VideoDoubleClick::PlayPause => self.toggle(ui),
                    VideoDoubleClick::Close => self.leave = Some(Leave::Back),
                    VideoDoubleClick::Nothing => {}
                }
            }
        }
        if touch.clicked {
            let is_steady = |from: (f32, f32)| (mouse.0 - from.0).abs().max((mouse.1 - from.1).abs()) < STEADY;
            if self.press.take().is_some_and(is_steady) && self.config.video_click != VideoClick::Nothing {
                let wait = if double == VideoDoubleClick::Nothing { 0.0 } else { double_click_time() };
                self.click_due = Some(now + wait);
            }
        }
        match self.click_due {
            Some(due) if due > now => ui.wake_in(due - now),
            Some(_) => {
                self.click_due = None;
                self.click(ui);
            }
            None => {}
        }
    }

    fn click(&mut self, ui: &mut Ui) {
        match self.config.video_click {
            VideoClick::Nothing => {}
            VideoClick::PlayPause => self.toggle(ui),
        }
    }

    /// Something else has come up since then, which that click was not meant for.
    fn forget_click(&mut self) {
        (self.press, self.click_due) = (None, None);
    }

    fn keys(&mut self, ui: &mut Ui) {
        use PlayerAction as Do;
        if ui.is_blocked() {
            return;
        }
        if self.pressed(ui, Do::PlayPause) {
            self.toggle(ui);
        }
        if self.pressed(ui, Do::FullScreen) {
            self.toggle_fullscreen(ui);
        }
        for (action, by) in [(Do::SeekBack, -STEP), (Do::SeekForward, STEP), (Do::LeapBack, -LEAP), (Do::LeapForward, LEAP)] {
            if self.pressed(ui, action) {
                self.step(ui, by);
            }
        }
        for (action, by) in [(Do::VolumeUp, LOUDER), (Do::VolumeDown, -LOUDER)] {
            if self.pressed(ui, action) {
                self.change_volume(ui, by);
            }
        }
        // The keyboard needs Tab to get to the buttons of a question.
        if self.card().is_none() && self.pressed(ui, Do::Info) {
            if self.is_song() {
                // The most important of it is always there.
                self.info.toggle(ui);
            } else if let Some(hint) = self.info.next(ui, self.config.tab_key) {
                self.say(ui, hint);
            }
        }
        if self.pressed(ui, Do::Mute) {
            self.mute(ui);
        }
        if self.pressed(ui, Do::GoToStart) {
            self.seek(ui, 0.0);
        }
        for (action, forward) in [(Do::PreviousFile, false), (Do::NextFile, true)] {
            if self.pressed(ui, action) {
                self.go_by(ui, forward);
            }
        }
        if self.pressed(ui, Do::NextSubtitle) {
            self.captions.choose_next();
            if self.captions.choices().is_empty() {
                self.say(ui, tr("찾은 자막이 없습니다", "No subtitles found"));
            } else {
                self.show_subtitles(true);
                self.tell_subtitles(ui);
            }
        }
        if self.pressed(ui, Do::AudioTrack) {
            self.next_sound(ui);
        }
        for (action, command) in [
            (Do::FrameBack, command::FRAME_BACK),
            (Do::FrameNext, command::FRAME_NEXT),
            (Do::PreviousChapter, command::CHAPTER_BACK),
            (Do::NextChapter, command::CHAPTER_NEXT),
            (Do::SubtitleLater, command::LATER),
            (Do::SubtitleSooner, command::SOONER),
            (Do::MarkStart, command::MARK_START),
            (Do::MarkEnd, command::MARK_END),
            (Do::ClearMarks, command::CLEAR_TRIM),
            (Do::Subtitles, command::SUBTITLES),
            (Do::Controls, command::NEAR),
            (Do::Loop, command::REPEAT),
            (Do::CopyFrame, command::COPY),
            (Do::SaveFrame, command::SAVE),
            (Do::Keep, command::KEEP),
            (Do::Pin, command::PIN),
        ] {
            if self.pressed(ui, action) {
                self.command(ui, command);
            }
        }
        if self.pressed(ui, Do::Close) {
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
        if self.pressed(ui, Do::Back) {
            self.leave = Some(Leave::Back);
        }
        if let Some(chord) = self.pressed_key(ui, Do::GoToTime) {
            self.ask_time(ui);
            if let Some(jump) = &mut self.jump {
                jump.opener = Some(chord.vk);
                // If it is here already, it goes away below with everything else.
                jump.skips_letter = writes(chord) && ui.s.input.text.is_empty();
            }
        }
        if self.pressed(ui, Do::FileList) {
            self.leave = Some(Leave::Overview);
        }
        // This one closes every window, so it is always the same.
        if ui.key_with(VK_W, true, false) {
            self.leave = Some(Leave::Window);
        }
        ui.s.input.text.clear();
    }

    // ---- menus ----

    /// As few rows as possible, with everything that belongs together behind one of them. What is done again and again to cut a film
    /// has tools of its own, see [`Player::edit_tools`].
    fn open_menu(&mut self, ui: &Ui, anchor: Rect) {
        let is_song = self.is_song();
        let mut items = vec![
            MenuItem::submenu(command::GO, Some(icon::FORWARD), tr("이동", "Go to"), self.go_entries(ui)),
            MenuItem::submenu(command::CAPTIONS, Some(icon::SUBTITLES), tr("자막", "Subtitles"), self.subtitle_entries()),
        ];
        if self.playback.sounds().len() > 1 {
            items.push(MenuItem::submenu(command::SOUNDS, Some(icon::MUSIC), tr("오디오 트랙", "Audio track"), self.sound_entries()).hint(&self.shortcuts.hint(PlayerAction::AudioTrack)));
        }
        items.push(MenuItem::separator());
        if !is_song {
            items.push(MenuItem::submenu(command::CAPTURE, Some(icon::PICTURE), tr("캡처", "Capture"), self.capture_entries()));
        }
        let can_convert = self.can_convert();
        if can_convert {
            items.push(MenuItem::new(command::EDIT_TOOLS, Some(CROP), tr("자르기 · 변환 도구", "Trim and convert tools")).checked(self.edits).enabled(self.is_open()));
        }
        if !is_song {
            items.push(MenuItem::new(command::CROP, Some(viewer::CROP), tr("화면 자르기…", "Crop…")).enabled(self.can_crop()));
        }
        let hint = if self.is_marked() { self.marked_part() } else { String::new() };
        items.push(MenuItem::new(command::CONVERT, Some(icon::SAVE), tr("변환·구간 저장…", "Convert / Trim…")).hint(&hint).enabled(can_convert));
        items.push(MenuItem::separator());
        items.push(MenuItem::submenu(command::OPEN_WITH, Some(icon::EXPORT), tr("열기", "Open"), self.open_entries()));
        if !is_song {
            // A song has a button for each of them, and its window hardly has room for another row.
            items.push(MenuItem::submenu(command::VIEW, Some(icon::EYE), tr("보기", "View"), self.view_entries(ui.s.topmost)));
        }
        items.push(self.info.entry(command::FACTS, self.config.tab_key).enabled(self.card().is_none()));
        items.push(MenuItem::new(command::SETTINGS, Some(icon::SETTINGS), tr("설정…", "Settings…")));
        self.menu = Some(Menu::below(anchor, items));
    }

    /// Everything that leads to another place in the film.
    fn go_entries(&mut self, ui: &Ui) -> Vec<MenuItem> {
        let is_open = self.is_open();
        let [back, next] = self.little_labels();
        let mut items = vec![
            MenuItem::new(command::GO_TIME, None, tr("시간으로 이동…", "Go to time…")).hint(&self.shortcuts.hint(PlayerAction::GoToTime)).enabled(is_open),
            MenuItem::new(command::FRAME_BACK, None, back).hint(&self.shortcuts.hint(PlayerAction::FrameBack)).enabled(is_open),
            MenuItem::new(command::FRAME_NEXT, None, next).hint(&self.shortcuts.hint(PlayerAction::FrameNext)).enabled(is_open),
        ];
        if !self.chapters().is_empty() {
            items.push(MenuItem::separator());
            items.extend(self.chapter_entries(ui, None));
        }
        items
    }

    /// What the smallest steps are called, back and forward.
    fn little_labels(&self) -> [&'static str; 2] {
        if self.is_song() {
            [tr("0.1초 뒤로", "Back 0.1 s"), tr("0.1초 앞으로", "Forward 0.1 s")]
        } else if !self.is_open() || self.playback.knows_pictures() {
            [tr("이전 프레임", "Previous frame"), tr("다음 프레임", "Next frame")]
        } else {
            [tr("조금 뒤로", "Back a little"), tr("조금 앞으로", "Forward a little")]
        }
    }

    /// What can be done with the picture that is there right now.
    fn capture_entries(&self) -> Vec<MenuItem> {
        let has_picture = self.is_open() && self.playback.has_pictures();
        [
            MenuItem::new(command::COPY, Some(icon::COPY), tr("현재 화면 복사", "Copy this frame")).hint(&self.shortcuts.hint(PlayerAction::CopyFrame)),
            MenuItem::new(command::SAVE, Some(icon::SAVE), tr("현재 화면 다른 이름으로 저장…", "Save this frame as…")).hint(&self.shortcuts.hint(PlayerAction::SaveFrame)),
            MenuItem::new(command::KEEP, Some(icon::HEART), tr("현재 화면 찜하기", "Add this frame to favorites")).hint(&self.shortcuts.hint(PlayerAction::Keep)),
        ]
        .into_iter()
        .map(|item| item.enabled(has_picture))
        .collect()
    }

    /// Other ways to open the film, and where it is.
    fn open_entries(&self) -> Vec<MenuItem> {
        let (is_open, is_helped) = (self.is_open(), self.playback.is_helped());
        let can_change = is_open && (!is_helped || matches!(self.playback.need(), Need::Wish | Need::Speed));
        let mut items = vec![
            MenuItem::new(command::HELP, Some(icon::REFRESH), tr("FFmpeg로 다시 열기", "Open again with FFmpeg")).checked(is_helped).enabled(can_change),
            MenuItem::new(command::ELSEWHERE, Some(icon::EXPORT), tr("기본 앱으로 열기", "Open in default app")),
        ];
        if !self.films.is_inside {
            let label = if self.films.archive.is_some() { tr("압축파일 위치 열기", "Show archive in Explorer") } else { tr("파일 위치 열기", "Show file in Explorer") };
            items.push(MenuItem::new(command::REVEAL, Some(icon::FOLDER_OPEN), label));
        }
        items
    }

    fn view_entries(&self, is_pinned: bool) -> Vec<MenuItem> {
        let is_near = self.config.video_controls == Controls::Near;
        vec![
            MenuItem::new(command::REPEAT, None, tr("반복 재생", "Repeat")).hint(&self.shortcuts.hint(PlayerAction::Loop)).checked(self.config.video_loop),
            MenuItem::new(command::NEAR, None, tr("가까이 가면 도구 보이기", "Show tools near the edges")).hint(&self.shortcuts.hint(PlayerAction::Controls)).checked(is_near),
            chrome::pin_entry(command::PIN, is_pinned).hint(&self.shortcuts.hint(PlayerAction::Pin)),
        ]
    }

    /// Two keys that belong together, as far as they are there.
    fn keys_for(&self, between: &str, actions: [PlayerAction; 2]) -> String {
        actions.map(|action| self.shortcuts.hint(action)).into_iter().filter(|key| !key.is_empty()).collect::<Vec<_>>().join(between)
    }

    fn open_speeds(&mut self, anchor: Rect) {
        let item = |(i, speed): (usize, &f64)| MenuItem::new(command::SPEED + i as u32, None, format!("{speed}x")).checked(*speed == self.speed);
        self.menu = Some(Menu::below(anchor, SPEEDS.iter().enumerate().map(item).collect()));
    }

    fn open_sounds(&mut self, anchor: Rect) {
        self.menu = Some(Menu::below(anchor, self.sound_entries()));
    }

    /// All of them, however low the window is, because there may be no key that gets to the others.
    fn sound_entries(&mut self) -> Vec<MenuItem> {
        const MOST: usize = (command::TRACK - command::SOUND) as usize;
        let (sounds, chosen) = (self.playback.sounds(), self.playback.sound());
        let item = |(at, track): (usize, &Track)| {
            // Without a language, the title is its name already.
            let title = if track.language.is_empty() { String::new() } else { shorten(&track.title, 28) };
            MenuItem::new(command::SOUND + at as u32, None, name_of_sound(at, track)).hint(&title).checked(chosen == Some(at))
        };
        sounds.iter().enumerate().take(MOST).map(item).collect()
    }

    /// What can be done with the chapter `at`, whose pin was clicked, and all others.
    fn open_chapters(&mut self, ui: &Ui, anchor: Rect, at: usize) {
        let mut items: Vec<MenuItem> = self.around_entry(at).filter(|_| self.can_convert()).into_iter().collect();
        items.extend(self.chapter_entries(ui, Some(at)));
        self.menu = Some(Menu::below(anchor, items));
    }

    /// All chapters, as far as there is room around the one `at`. Without one, it is that of the film now.
    fn chapter_entries(&mut self, ui: &Ui, at: Option<usize>) -> Vec<MenuItem> {
        let now = self.chapter_at(self.playback.time());
        let whole = self.playback.duration().unwrap_or(0.0);
        let mut items = vec![
            MenuItem::new(command::CHAPTER_BACK, None, tr("이전 챕터", "Previous chapter")).hint(&self.shortcuts.hint(PlayerAction::PreviousChapter)),
            MenuItem::new(command::CHAPTER_NEXT, None, tr("다음 챕터", "Next chapter")).hint(&self.shortcuts.hint(PlayerAction::NextChapter)),
            MenuItem::separator(),
        ];
        self.listed_chapters = (0..self.chapters().len()).map(|at| self.named_chapter(at)).collect();
        // The keys still get to those that have no room here, and so does the line.
        let room = (((ui.window().h - 60.0) / 21.0) as usize).saturating_sub(6).max(3);
        let first = at.or(now).unwrap_or(0).saturating_sub(room / 2).min(self.listed_chapters.len().saturating_sub(room));
        for (i, chapter) in self.listed_chapters.iter().enumerate().skip(first).take(room) {
            items.push(MenuItem::new(command::CHAPTER + i as u32, None, shorten(&chapter.title, 30)).hint(&clock(chapter.start, whole)).checked(now == Some(i)));
        }
        items
    }

    fn open_subtitles(&mut self, anchor: Rect) {
        self.menu = Some(Menu::below(anchor, self.subtitle_entries()));
    }

    /// Some films have dozens of them, and all of them are here, as with [`Player::sound_entries`].
    fn subtitle_entries(&mut self) -> Vec<MenuItem> {
        const MOST: usize = (command::CHAPTER - command::TRACK) as usize;
        let choices = self.captions.choices();
        let mut items = vec![MenuItem::new(command::SUBTITLES, None, tr("자막 보기", "Show subtitles")).hint(&self.shortcuts.hint(PlayerAction::Subtitles)).checked(self.config.video_subtitles), MenuItem::separator()];
        if choices.is_empty() {
            items.push(MenuItem::new(0, None, tr("찾은 자막이 없습니다", "No subtitles found")).enabled(false));
        }
        self.listed = choices.iter().map(|choice| choice.which).collect();
        for (i, choice) in choices.iter().enumerate().take(MOST) {
            let item = MenuItem::new(command::TRACK + i as u32, None, shorten(&choice.label, 30));
            items.push(item.hint(&shorten(&choice.detail, 28)).checked(choice.is_chosen));
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new(command::LATER, None, tr("0.5초 느리게", "0.5 s later")).hint(&self.shortcuts.hint(PlayerAction::SubtitleLater)).enabled(!choices.is_empty()));
        items.push(MenuItem::new(command::SOONER, None, tr("0.5초 빠르게", "0.5 s earlier")).hint(&self.shortcuts.hint(PlayerAction::SubtitleSooner)).enabled(!choices.is_empty()));
        if self.captions.delay != 0.0 {
            items.push(MenuItem::new(command::IN_TIME, None, tr("싱크 되돌리기", "Reset timing")).hint(&trf!("{:+}초", "{:+} s", self.captions.delay)));
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new(command::SUBTITLE_BOX, None, tr("자막 배경", "Subtitle background")).checked(self.config.subtitle_background));
        items.push(MenuItem::new(command::OPEN, Some(icon::FOLDER_OPEN), tr("자막 열기…", "Open subtitles…")));
        items
    }

    fn command(&mut self, ui: &mut Ui, command: u32) {
        ui.s.animating = true;
        match command {
            command::HELP => {
                let is_helped = self.playback.is_helped();
                if !is_helped {
                    self.keep_place();
                }
                self.playback.let_help(!is_helped);
                if is_helped {
                    self.say(ui, tr("FFmpeg 없이 재생합니다", "Playing without FFmpeg"));
                }
            }
            command::ELSEWHERE => self.open_elsewhere(false),
            // There is nothing to be seen in a song.
            command::COPY | command::SAVE if self.is_music() => {}
            command::COPY => self.copy_picture(ui),
            command::SAVE => self.save_picture(ui),
            command::KEEP => self.keep_picture(ui),
            command::CONVERT => self.convert(ui),
            command::CROP => self.start_crop(ui),
            command::CLEAR_TRIM => self.clear_trim(ui),
            command::MARK_START | command::MARK_END => self.mark(ui, command == command::MARK_START),
            command::GO_TIME => self.ask_time(ui),
            command::FRAME_BACK | command::FRAME_NEXT => self.step_little(ui, command == command::FRAME_NEXT),
            command::EDIT_TOOLS => self.edits = !self.edits,
            command::FACTS => self.info.toggle(ui),
            command::PIN => {
                let text = chrome::toggle_pin(ui);
                self.say(ui, text);
            }
            command::AROUND_CHAPTER => self.mark_around(ui),
            command::CHAPTER_BACK | command::CHAPTER_NEXT => self.go_by_chapter(ui, command == command::CHAPTER_NEXT),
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
            // The tools of a song never go away.
            command::NEAR if self.is_song() => {}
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
            command::SUBTITLE_BOX => {
                let shown = !self.config.subtitle_background;
                self.config.subtitle_background = shown;
                write_down(|c| c.subtitle_background = shown);
                self.say(ui, if shown { tr("자막 배경을 켰습니다", "Subtitle background on") } else { tr("자막 배경을 껐습니다", "Subtitle background off") });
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
            chapter if chapter >= command::CHAPTER => {
                if let Some(chapter) = self.listed_chapters.get((chapter - command::CHAPTER) as usize).cloned() {
                    self.go_to_chapter(ui, &chapter);
                }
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
                if self.card().is_some() {
                    return;
                }
                self.keep_place();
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

    /// What can be seen right now in its real size, together with the subtitles if they are shown, and what to call it. If there is no
    /// such picture, somebody is told why.
    fn captured_frame(&mut self, ui: &mut Ui) -> Option<(Pixels, String)> {
        if self.keeping.is_some() {
            // Nobody would hear what became of the last one, and it might still come into the clipboard after this one.
            self.say(ui, tr("이전 화면을 처리하는 중입니다", "Still saving the previous frame"));
            return None;
        }
        if self.playback.is_waiting() {
            // What can be seen is still the old place, and the time is the new one already.
            self.say(ui, tr("화면이 바뀌는 중입니다 · 잠시 뒤에 다시 해 주세요", "The picture is just changing · please try again in a moment"));
            return None;
        }
        let time = self.playback.time();
        let Some(pixels) = self.playback.picture() else {
            self.say(ui, tr("담을 화면이 아직 없습니다", "There is no frame yet"));
            return None;
        };
        let text = self.captions.at(time).filter(|_| self.config.video_subtitles).unwrap_or_default();
        match subtitle::written_on(pixels, &text, self.config.subtitle_size, self.config.subtitle_background) {
            Ok(pixels) => Some((pixels, name_of_picture(&self.entry().name, time))),
            Err(e) => {
                // Better nothing than a picture that lacks something without a word.
                self.say(ui, &trf!("화면에 자막을 넣지 못했습니다: {}", "Could not put the subtitles into the frame: {}", e.message()));
                None
            }
        }
    }

    /// Puts what can be seen right now into the clipboard.
    fn copy_picture(&mut self, ui: &mut Ui) {
        let Some((pixels, name)) = self.captured_frame(ui) else { return };
        let (copy, owner, alive) = (self.tools.copy.clone(), self.waker.owner(), StayAlive::new());
        self.keeping = Some(Task::start(self.waker, move || {
            let _alive = alive;
            let _imaging = ImagingThread::new();
            let data = gfx::png(&pixels).map_err(|e| e.message());
            // It is packed by now, and is about to be there twice again.
            drop(pixels);
            data.and_then(|data| copy(owner, &data, &name)).map_err(|e| trf!("복사하지 못했습니다: {e}", "Could not copy: {e}"))?;
            Ok(tr("현재 화면을 복사했습니다", "Copied this frame").to_string())
        }));
    }

    /// Makes a file of what can be seen right now, wherever somebody wants it. The film may go on while they think about that.
    fn save_picture(&mut self, ui: &mut Ui) {
        let Some((pixels, name)) = self.captured_frame(ui) else { return };
        let (sender, receiver) = channel::<PathBuf>();
        let alive = StayAlive::new();
        self.keeping = Some(Task::start(self.waker, move || {
            let _alive = alive;
            // Ends without an answer when the dialog is cancelled.
            let chosen = receiver.recv().map_err(|_| String::new())?;
            let _imaging = ImagingThread::new();
            // JPG or PNG, as its name says. It never replaces another file, but gets a number.
            let path = crop::save_cropped(&pixels, CropFormat::Png, &Target::At(chosen), None, &Control::default());
            let path = path.map_err(|e| trf!("저장하지 못했습니다: {e}", "Could not save: {e}"))?;
            Ok(trf!("저장했습니다: {}", "Saved: {}", shorten(&path.file_name().unwrap_or_default().to_string_lossy(), 48)))
        }));
        let pick = self.tools.pick.clone();
        ui.later(move |hwnd| {
            if let Some(chosen) = pick(hwnd, &name) {
                let _ = sender.send(chosen);
            }
        });
    }

    /// Puts what can be seen right now into the folder of favorites.
    fn keep_picture(&mut self, ui: &mut Ui) {
        let Some((pixels, name)) = self.captured_frame(ui) else { return };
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

    /// What can be said about something that is only heard, as soon as somebody has looked into it.
    fn specs(&mut self, ui: &mut Ui) -> Option<String> {
        let movie = self.playback.study();
        if !self.playback.is_studied() {
            ui.wake_in(0.3);
        }
        facts::about_sound(movie.as_deref()?, self.entry().size, self.playback.duration())
    }

    /// What is to be read below the name of a song, and whether that is only there for a moment.
    fn below_name(&mut self, ui: &mut Ui, waited: f64) -> (String, bool) {
        if let Some((text, since)) = &self.note {
            let left = 1.0 - (ui.s.time - since);
            if left > 0.0 {
                ui.wake_in(left);
                return (text.clone(), true);
            }
            self.note = None;
        }
        if let Some(text) = self.toast.read(ui) {
            return (text, true);
        }
        if let Some(part) = self.playback.unpacked().filter(|_| waited > 1.0) {
            return (format!("{} · {}%", self.unpacking(), (part * 100.0) as u32), true);
        }
        let is_low = ui.stage().h < Deck::LOW && self.config.video_subtitles;
        if let Some(text) = self.captions.at(self.playback.time()).filter(|_| is_low && self.is_open()) {
            return (text.lines().map(str::trim).collect::<Vec<_>>().join("  "), true);
        }
        (self.specs(ui).unwrap_or_default(), false)
    }

    /// Everything about a song between the bar at the top and the tools.
    fn deck(&mut self, ui: &mut Ui, view: Rect, flight: f32) {
        let (c, t) = (ui.c, ui.t);
        let waited = self.waits(ui);
        let (text, is_message) = self.below_name(ui, waited);
        let length = self.playback.duration().unwrap_or(0.0);
        // It takes as much room as it will need in the end.
        let whole = if length > 0.0 { format!("/ {}", deck_clock(length, length)) } else { String::new() };
        let clock = c.text_width(&deck_clock(length, length), Deck::CLOCK.tabular()).max(c.text_width(&whole, SMALL.tabular())).ceil() + 1.0;
        let (head, foot) = self.edges(view);
        let deck = Deck::new(Rect { y: view.y + head, h: (view.h - head - foot).max(0.0), ..view }, clock);
        c.text(c.snapped(deck.name), &self.entry().name, STRONG, Align::Left, t.text.fade(flight));
        c.text(c.snapped(deck.rest), &text, SMALL, Align::Left, if is_message { t.text } else { t.dim }.fade(flight));
        c.text(c.snapped(deck.time), &deck_clock(self.playback.time(), length), Deck::CLOCK.tabular(), Align::Right, t.text.fade(flight));
        c.text(c.snapped(deck.whole), &whole, SMALL.tabular(), Align::Right, t.dim.fade(flight));
        if waited >= PATIENCE {
            ui.spinner((deck.time.x - 12.0, deck.time.cy()), 6.0);
        }
    }

    /// Since how many seconds nothing goes on.
    fn waits(&mut self, ui: &mut Ui) -> f64 {
        let now = ui.s.time;
        self.waits_since = self.playback.is_waiting().then(|| self.waits_since.unwrap_or(now));
        let waited = self.waits_since.map_or(0.0, |since| now - since);
        if self.waits_since.is_some() && waited < PATIENCE {
            ui.wake_in(PATIENCE - waited);
        }
        waited
    }

    fn unpacking(&self) -> &'static str {
        if self.playback.is_on_disk() { tr("임시 파일에 푸는 중", "Extracting to a temporary file") } else { tr("압축을 푸는 중", "Extracting") }
    }

    /// Something that turns while nothing goes on, and a large button while the film stands still. `is_wanted` says whether
    /// anybody looks for the button.
    fn middle(&mut self, ui: &mut Ui, area: Rect, is_wanted: bool) {
        let (c, t, center) = (ui.c, ui.t, (area.cx(), area.cy()));
        let waited = self.waits(ui);
        if waited >= PATIENCE {
            c.circle(center, 30.0, BAR.alpha(0.72));
            ui.spinner(center, 13.0);
            if let Some(part) = self.playback.unpacked().filter(|_| waited > 1.0) {
                pill(ui, center.1 + 60.0, &format!("{} · {}%", self.unpacking(), (part * 100.0) as u32), chrome::ON_PICTURES, 1.0);
            }
        }

        let is_still = self.is_open() && self.playback.is_paused() && self.waits_since.is_none() && self.ending.is_none();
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
        let was_blocked = ui.block(ui.is_blocked() || self.jump.is_some());
        let edit = self.edit_height(ui.stage());
        if let (Some(ending), Some(next)) = (&mut self.ending, self.films.entries.get(self.at + 1)) {
            let offer = Offer { glyph: icon::FILM, label: tr("이어 보기", "Continue"), title: &next.name, detail: tr("다음 동영상입니다", "Next video") };
            match ending.frame(ui, ui.window().bottom() - FOOT - edit, 0.97, &offer) {
                Some(true) => self.go(ui, self.at + 1),
                Some(false) => self.ending = None,
                None => {}
            }
        }
        ui.block(was_blocked);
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
        self.show_jump(ui);
        self.info.take_back(ui, &mut self.toast);
        // Subtitles are where they would be otherwise.
        if !self.is_song() || self.card().is_some() {
            self.toast.frame_at(ui, ui.window().y + HEAD + 74.0, chrome::ON_PICTURES);
        }
    }

    // ---- controls ----

    /// Darkens the film behind the controls towards an edge of the window, or all of it where there is no film.
    fn shade(&self, ui: &Ui, area: Rect, upwards: bool, shown: f32) {
        let (dark, stops) = match (self.controls(), upwards) {
            (Controls::Always, _) => (DECK, [(0.0, 1.0), (0.5, 1.0), (1.0, 1.0)]),
            (_, true) => (Color::BLACK, [(0.0, 0.62), (0.5, 0.31), (1.0, 0.0)]),
            (_, false) => (Color::BLACK, [(0.0, 0.72), (0.5, 0.36), (1.0, 0.0)]),
        };
        let (from, to) = if upwards { (area.y, area.bottom()) } else { (area.bottom(), area.y) };
        ui.c.gradient(area, 0.0, (0.0, from), (0.0, to), &stops.map(|(at, deep)| (at, dark.alpha(deep * shown))));
    }

    /// The way back, the name of the film and the buttons of the window.
    fn head(&mut self, ui: &mut Ui, view: Rect, shown: f32, below: bool) {
        let (c, t, window) = (ui.c, ui.t, ui.window());
        let high = self.edges(view).0;
        let depth = if self.controls() == Controls::Always { high } else { 76.0 };
        self.shade(ui, Rect { h: depth, ..view }, true, shown);
        ui.drag_area(Rect { h: high, ..window });
        c.layer(Rect { h: high, ..window }, 0.0, shown, || {
            // Exactly where the listing has its arrow, unless the window is too low for a listing.
            let back = Rect::new(10.0, (high - 34.0) / 2.0, 34.0, 34.0);
            ui.no_drag(back);
            let (glyph, tip) = if below { (icon::BACK, self.shortcuts.tip(PlayerAction::Close, tr("목록으로", "Back to list"))) } else { (icon::FOLDER, self.shortcuts.tip(PlayerAction::FileList, tr("폴더에서 보기", "Show in folder"))) };
            if ui.icon_button("leave", back, glyph, &tip, true) {
                self.leave = Some(if below { Leave::Back } else { Leave::Overview });
            }
            let taken = if ui.s.fullscreen {
                let exit = Rect::new(window.right() - 92.0, 0.0, 46.0, high);
                let tip = self.shortcuts.tip(if self.came_full { PlayerAction::FullScreen } else { PlayerAction::Close }, tr("전체 화면 끝내기", "Exit full screen"));
                if ui.icon_button("exit-fullscreen", exit, icon::TO_WINDOW, &tip, true) {
                    self.toggle_fullscreen(ui);
                }
                ui.no_drag(exit);
                ui.caption_buttons(high, false, false) + 46.0
            } else {
                ui.caption_buttons(high, true, !self.is_song())
            };
            let (is_pressed, taken) = chrome::pin_button_in(ui, taken, high, &self.shortcuts.hint(PlayerAction::Pin));
            if is_pressed {
                self.command(ui, command::PIN);
            }
            // The name of a song and what is known about it are right below.
            let has_deck = self.is_song() && self.card().is_none();
            let mut details = Vec::new();
            if self.films.entries.len() > 1 {
                details.push(format!("{} / {}", self.at + 1, self.films.entries.len()));
            }
            if let Some((w, h)) = self.playback.picture_size() {
                details.push(format!("{w} × {h}"));
            }
            if self.entry().size > 0 && !has_deck {
                details.push(format_size(self.entry().size));
            }
            if let Some(archive) = &self.films.archive {
                details.push(archive.file_name().unwrap_or_default().to_string_lossy().into_owned());
            }
            // They may lie above a column at the side.
            let room = view.w - (taken - ui.s.aside).max(0.0) - 72.0;
            let mut rest = Rect::new(54.0, 0.0, room, high);
            if !has_deck {
                let width = c.text(rest, &self.entry().name, STRONG, Align::Left, t.text);
                rest.cut_left(width, 12.0);
            }
            let width = c.text(rest, &details.join("  ·  "), SMALL, Align::Left, t.dim);
            rest.cut_left(width, 0.0);
            if self.is_unchecked() && rest.w > 24.0 {
                const TIP: Text = Text("압축을 풀지 않고 바로 읽어서, 데이터가 온전한지는 확인하지 않았습니다.\n확인하려면 압축파일 목록에서 ‘이상 없는지 검사’를 고르세요.", "It is played straight from the archive, so whether the data is intact was not checked.\nTo check it, choose ‘Test for errors’ in the archive’s list.");
                let width = c.text(rest, tr("  ·  바로 재생 · 무결성 미확인", "  ·  direct playback · integrity not checked"), SMALL, Align::Left, t.dim);
                let place = Rect { y: high / 2.0 - 11.0, h: 22.0, w: width, ..rest };
                ui.no_drag(place);
                let touch = ui.touch(id("unchecked"), place);
                ui.tip(id("unchecked"), place, touch.hovered, TIP.get());
            }
        });
    }

    /// Tools, and below them the whole film as a line.
    fn lower_controls(&mut self, ui: &mut Ui, view: Rect, shown: f32) {
        let edit = self.edit_height(view);
        if self.is_song() {
            let area = Rect::new(view.x, view.bottom() - Deck::FOOT, view.w, Deck::FOOT);
            // Clicks between them do not reach the page.
            ui.touch(id("tools"), area);
            return ui.c.layer(Rect { y: area.y - 40.0 - edit, h: area.h + 40.0 + edit, ..area }, 0.0, shown, || {
                if edit > 0.0 {
                    self.edit_tools(ui, Rect { y: area.y - edit, h: edit - 6.0, ..area });
                }
                self.deck_tools(ui, area);
            });
        }
        let high = FOOT + edit;
        let area = Rect::new(view.x, view.bottom() - high, view.w, high).moved(0.0, (1.0 - shown) * 18.0);
        let is_always = self.config.video_controls == Controls::Always;
        self.shade(ui, if is_always { Rect { y: area.y + 18.0, h: high - 18.0, ..area } } else { area }, false, shown);
        ui.c.layer(Rect { h: area.h + 20.0, ..area }, 0.0, shown, || {
            let mut rows = area;
            rows.cut_bottom(22.0, 0.0);
            self.tools(ui, rows.cut_bottom(44.0, 6.0));
            if edit > 0.0 {
                self.edit_tools(ui, rows.cut_bottom(edit - 6.0, 0.0));
            }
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
        let has_more = self.films.entries.len() > 1;
        // As wide as it will get.
        let widest = self.playback.duration().map_or("0:00 / 0:00".to_string(), |whole| format!("{0} / {0}", clock(whole, whole)));
        let counter = c.text_width(&widest, SMALL_STRONG.tabular()) + 18.0;
        let steps = if has_more { S * 2.0 } else { 0.0 };
        let has_sounds = self.playback.sounds().len() > 1;
        let width = 8.0 + steps + S + counter + GAP + S + SLIDER + GAP + SPEED + S * if has_sounds { 3.0 } else { 2.0 } + GAP + S * 2.0;
        let bar = area.center(width, area.h);
        chrome::tool_card(ui, bar);
        let mut row = bar.inset(4.0);
        self.steps(ui, &mut row, S);
        c.text(row.cut_left(counter, 0.0), &self.position(), SMALL_STRONG.tabular(), Align::Center, t.text);
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        self.loudness(ui, &mut row, S, SLIDER);
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        self.speed_and_repeat(ui, &mut row, S, SPEED);
        let place = row.cut_left(S, 0.0);
        let is_read = self.config.video_subtitles && self.captions.choices().iter().any(|choice| choice.is_chosen);
        if ui.toggle_button("subtitles", place, icon::SUBTITLES, &self.shortcuts.tip(PlayerAction::Subtitles, tr("자막", "Subtitles")), true, is_read) {
            self.open_subtitles(place);
        }
        if has_sounds {
            let place = row.cut_left(S, 0.0);
            if ui.icon_button("sounds", place, icon::MUSIC, &self.shortcuts.tip(PlayerAction::AudioTrack, tr("오디오 트랙", "Audio track")), true) {
                self.open_sounds(place);
            }
        }
        chrome::tool_gap(ui, row.cut_left(GAP, 0.0));

        let (glyph, tip) = if ui.s.fullscreen { (icon::TO_WINDOW, tr("전체 화면 끝내기", "Exit full screen")) } else { (icon::FULLSCREEN, tr("전체 화면", "Full screen")) };
        if ui.icon_button("fullscreen", row.cut_left(S, 0.0), glyph, &self.shortcuts.tip(PlayerAction::FullScreen, tip), true) {
            self.toggle_fullscreen(ui);
        }
        self.more(ui, &mut row, S);
    }

    /// What there is to cut a film with, in groups.
    fn edit_entries(&self) -> EditGroups {
        let (is_open, is_marked) = (self.is_open(), self.is_marked());
        let [back, next] = self.little_labels();
        let tool = |command, sign, label, action, is_enabled| EditTool { command, sign, label, action, is_enabled };
        let convert = tool(command::CONVERT, icon::SAVE.into(), tr("변환 저장…", "Convert…"), None, self.can_convert());
        let (sixth, seventh, len) = if self.is_song() {
            (convert, convert, 6)
        } else {
            (tool(command::CROP, CROP.into(), tr("화면 자르기", "Crop picture"), None, self.can_crop()), convert, 7)
        };
        EditGroups {
            items: [
                tool(command::FRAME_BACK, icon::CHEVRON_LEFT.into(), back, Some(PlayerAction::FrameBack), is_open),
                tool(command::FRAME_NEXT, icon::CHEVRON.into(), next, Some(PlayerAction::FrameNext), is_open),
                tool(command::MARK_START, Sign::Text("["), tr("구간 시작", "Start"), Some(PlayerAction::MarkStart), is_open),
                tool(command::MARK_END, Sign::Text("]"), tr("구간 끝", "End"), Some(PlayerAction::MarkEnd), is_open),
                tool(command::CLEAR_TRIM, icon::REMOVE.into(), tr("구간 지우기", "Clear"), Some(PlayerAction::ClearMarks), is_marked),
                sixth,
                seventh,
            ],
            len,
        }
    }

    /// They stay while somebody clicks on one after the other, which a menu would not. Without enough room, there are only signs.
    #[inline(never)]
    fn edit_tools(&mut self, ui: &mut Ui, area: Rect) {
        const S: f32 = 32.0;
        const GAP: f32 = 11.0;
        let (c, t) = (ui.c, ui.t);
        let entries = self.edit_entries();
        let groups = entries.groups();
        let count = entries.len;
        let around = 8.0 + GAP * (groups.len() - 1) as f32;
        let labels: f32 = entries.all().iter().map(|tool| (c.text_width(tool.label, SMALL) + 12.0).ceil()).sum();
        let small = S * count as f32 + around;
        let has_labels = small + labels <= area.w - 24.0;
        let bar = area.center(if has_labels { small + labels } else { small }, area.h);
        chrome::tool_card(ui, bar);
        let mut row = bar.inset(4.0);
        let mut chosen = None;
        for (i, group) in groups.into_iter().enumerate() {
            if i > 0 {
                chrome::tool_gap(ui, row.cut_left(GAP, 0.0));
            }
            for tool in group {
                let label = if has_labels { (c.text_width(tool.label, SMALL) + 12.0).ceil() } else { 0.0 };
                let mut place = row.cut_left(S + label, 0.0);
                let id = id(("edit", tool.command));
                let touch = if tool.is_enabled { ui.touch(id, place) } else { Touch::default() };
                let by_key = tool.is_enabled && ui.focusable(id, place, ui.style.tool).1;
                let hover = ui.glide(id, touch.hovered as u8 as f32, 0.16);
                c.fill(place, ui.style.tool, t.hover.fade(hover).mix(t.press, (touch.held && touch.hovered) as u8 as f32));
                let tip = touch.hovered.then(|| tool.action.map(|action| self.shortcuts.tip(action, tool.label))).flatten();
                ui.tip(id, place, touch.hovered, tip.as_deref().unwrap_or(tool.label));
                let color = if tool.is_enabled { t.text.fade(0.8 + 0.2 * hover) } else { t.faint.fade(0.7) };
                let sign = place.cut_left(S, 0.0);
                match tool.sign {
                    Sign::Icon(glyph) => c.icon(sign, glyph, 14.0, color),
                    Sign::Text(text) => {
                        c.text(sign, text, STRONG, Align::Center, color);
                    }
                }
                c.text(place, tool.label, SMALL, Align::Left, color);
                if touch.clicked || by_key {
                    chosen = Some(tool.command);
                }
            }
        }
        if let Some(command) = chosen {
            self.command(ui, command);
        }
    }

    /// The whole song as a line from one side to the other, and its tools below that. They end where the lines above them do.
    fn deck_tools(&mut self, ui: &mut Ui, area: Rect) {
        const SPEED: f32 = 46.0;
        const GAP: f32 = 8.0;
        let mut rows = area;
        let line = rows.cut_top(16.0, 3.0);
        let mut row = Deck::column(rows.cut_top(TOOL, 0.0));
        // The signs begin where the letters do, not the buttons around them.
        (row.x, row.w) = (row.x - 9.0, row.w + 9.0);
        let next = self.films.entries.get(self.at + 1).map(|entry| entry.name.clone());
        let steps = if self.films.entries.len() > 1 { 3.0 } else { 1.0 };
        let spare = Spare::new(row.w - TOOL * (steps + 3.0) - SPEED - GAP * 2.0, next.is_some());

        self.steps(ui, &mut row, TOOL);
        row.cut_left(GAP, 0.0);
        self.loudness(ui, &mut row, TOOL, spare.slider);
        row.cut_left(GAP, 0.0);
        self.speed_and_repeat(ui, &mut row, TOOL, SPEED);
        if spare.has_info && ui.toggle_button("info", row.cut_left(TOOL, 0.0), icon::INFO, &self.shortcuts.tip(PlayerAction::Info, tr("자세한 정보", "All details")), true, self.info.level == factsview::Level::Full) {
            self.command(ui, command::FACTS);
        }
        self.more(ui, &mut row, TOOL);
        if let Some(next) = next.filter(|_| spare.peek > 0.0) {
            self.peek(ui, row.cut_right(spare.peek, 0.0), &next);
        }
        // The time below the mouse lies on top of everything else.
        self.seek_bar(ui, Rect::new(area.x + 16.0, line.y, area.w - 32.0, line.h));
    }

    /// Says what comes next, and goes there. It asks for that when the song is over.
    fn peek(&mut self, ui: &mut Ui, room: Rect, next: &str) {
        let text = trf!("다음: {}", "Next: {}", Path::new(next).file_stem().unwrap_or_default().to_string_lossy());
        let font = if self.playback.is_over() { SMALL_STRONG } else { SMALL };
        let mut row = room;
        let place = row.cut_right((ui.c.text_width(&text, font).ceil() + 1.0).min(room.w), 0.0);
        let touch = ui.touch(id("peek"), place);
        if touch.hovered {
            ui.s.cursor = Cursor::Hand;
        }
        ui.tip(id("peek"), place, touch.hovered, next);
        let color = match (self.playback.is_over(), touch.hovered) {
            (true, _) => ui.t.accent,
            (false, true) => ui.t.text,
            (false, false) => ui.t.dim,
        };
        ui.c.text(place, &text, font, Align::Right, color);
        if touch.clicked {
            self.go(ui, self.at + 1);
        }
    }

    // ---- tools that films and songs have in common ----

    /// To the last one and to the next one, and what starts and stops it between them.
    fn steps(&mut self, ui: &mut Ui, row: &mut Rect, side: f32) {
        let (is_open, has_more, is_music) = (self.is_open(), self.films.entries.len() > 1, self.is_music());
        if has_more {
            let tip = self.shortcuts.tip(PlayerAction::PreviousFile, if is_music { tr("이전 곡", "Previous track") } else { tr("이전 동영상", "Previous video") });
            if ui.icon_button("previous", row.cut_left(side, 0.0), icon::LAST_TRACK, &tip, self.at > 0) {
                self.go_by(ui, false);
            }
        }
        let (glyph, tip) = match (self.playback.is_over(), self.playback.is_paused()) {
            (true, _) => (icon::RETURN, tr("처음부터 다시", "Play again")),
            (false, true) => (icon::PLAY, tr("재생", "Play")),
            (false, false) => (icon::PAUSE, tr("잠깐 멈추기", "Pause")),
        };
        if ui.icon_button("play", row.cut_left(side, 0.0), glyph, &self.shortcuts.tip(PlayerAction::PlayPause, tip), is_open) {
            self.toggle(ui);
        }
        if has_more {
            let is_last = self.at + 1 == self.films.entries.len();
            let tip = self.shortcuts.tip(PlayerAction::NextFile, if is_music { tr("다음 곡", "Next track") } else { tr("다음 동영상", "Next video") });
            if ui.icon_button("next", row.cut_left(side, 0.0), icon::NEXT_TRACK, &tip, !is_last) {
                self.go_by(ui, true);
            }
        }
    }

    fn loudness(&mut self, ui: &mut Ui, row: &mut Rect, side: f32, slider: f32) {
        let is_silent = self.is_muted || self.volume == 0;
        let (glyph, tip) = if is_silent { (icon::MUTED, tr("소리 켜기", "Unmute")) } else { (icon::VOLUME, tr("소리 끄기", "Mute")) };
        if ui.icon_button("mute", row.cut_left(side, 0.0), glyph, &self.shortcuts.tip(PlayerAction::Mute, tip), true) {
            self.mute(ui);
        }
        if slider > 0.0 {
            self.volume_slider(ui, row.cut_left(slider, 0.0));
        }
    }

    fn speed_and_repeat(&mut self, ui: &mut Ui, row: &mut Rect, side: f32, speed: f32) {
        let (c, t) = (ui.c, ui.t);
        let place = row.cut_left(speed, 0.0);
        let touch = ui.touch(id("speed"), place);
        ui.tip(id("speed"), place, touch.hovered, tr("재생 속도", "Speed"));
        c.fill(place.inset_xy(2.0, 5.0), ui.style.item, if touch.hovered { t.hover } else { Color::CLEAR });
        let is_usual = self.speed == 1.0;
        c.text(place, &format!("{}x", self.speed), if is_usual { SMALL.tabular() } else { SMALL_STRONG.tabular() }, Align::Center, if is_usual { t.text } else { t.accent });
        if touch.clicked {
            self.open_speeds(place);
        }
        if ui.toggle_button("repeat", row.cut_left(side, 0.0), icon::REPEAT, &self.shortcuts.tip(PlayerAction::Loop, tr("반복 재생", "Repeat")), true, self.config.video_loop) {
            self.command(ui, command::REPEAT);
        }
    }

    fn more(&mut self, ui: &mut Ui, row: &mut Rect, side: f32) {
        let place = row.cut_left(side, 0.0);
        if ui.icon_button("more", place, icon::MORE, tr("더 보기", "More"), true) {
            self.open_menu(ui, place);
        }
    }

    fn volume_slider(&mut self, ui: &mut Ui, area: Rect) {
        let (c, t) = (ui.c, ui.t);
        self.slider = Some(area);
        let touch = ui.touch(id("volume"), area);
        if touch.hovered || touch.held {
            ui.s.cursor = Cursor::Hand;
        }
        let line = area.inset_xy(9.0, 0.0);
        if touch.held {
            let part = ((ui.s.input.mouse.0 - line.x) / line.w).clamp(0.0, 1.0);
            self.set_volume(ui, (part * 100.0).round() as i32);
        }
        let tip = touch.hovered.then(|| {
            let arrows = self.keys_for("", [PlayerAction::VolumeUp, PlayerAction::VolumeDown]);
            let keys = if arrows == "↑↓" { arrows } else { self.keys_for(" · ", [PlayerAction::VolumeUp, PlayerAction::VolumeDown]) };
            with_key(&trf!("소리 {}%", "Volume {}%", self.volume), &keys)
        });
        ui.tip(id("volume"), area, touch.hovered, tip.as_deref().unwrap_or(""));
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
        if !self.playback.is_studied() {
            // Its chapters may still come out of the archive.
            ui.wake_in(0.3);
        }
        self.bar = Some(area);
        let (mouse, is_pulled) = (ui.s.input.mouse, self.pulled.is_some());
        let part_of_pin = |player: &Player, pin: usize| (player.chapters()[pin].start / whole) as f32;
        // Whoever presses it gets to its chapter. Whoever pulls the film along gets everywhere, also right beside one.
        let pin = self.pin_at(mouse.0, area).filter(|_| is_pulled || area.contains(mouse) && !ui.is_blocked());
        let pin = pin.filter(|pin| self.pulled.is_none_or(|pulled| pulled == part_of_pin(self, *pin)));
        let longest = (area.w / 14.0).clamp(12.0, 40.0) as usize;
        let label = |part: f32| self.told_at(part as f64 * whole, pin, whole, longest);
        let to = chrome::seek_bar_until(ui, area, area.y, at, self.playback.ready(), false, label);
        let to = to.map(|part| pin.map_or(part, |pin| part_of_pin(self, pin)));
        self.draw_trim(ui, area, whole);
        self.draw_chapters(ui, area, whole, pin);
        match (to, self.pulled) {
            (Some(part), before) if before != to => {
                self.ending = None;
                self.playback.hold(true);
                match pin {
                    Some(pin) => self.go_to_chapter(ui, &self.named_chapter(pin)),
                    None => self.playback.seek(part as f64 * whole),
                }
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
    use crate::media::tests::{ready, silent_ape, tone, TINY};
    use crate::place::Bundle;
    use crate::playback::tests::{first_of_cut, number_of, numbers};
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
        Tools {
            find: Arc::new(|| None),
            bring: Arc::new(|_| Err("연결 없음".into())),
            open: Arc::new(|_| Ok(())),
            recall: Arc::new(|_| None),
            keep: Arc::new(|_, _| {}),
            convert: Arc::new(|_, _| {}),
            copy: Arc::new(|_, _, _| Ok(())),
            pick: Arc::new(|_, _| None),
        }
    }

    impl Stage {
        fn new(films: Films, at: usize, config: &Config, tools: Tools) -> Stage {
            Stage::sized((700.0, 500.0), films, at, config, tools)
        }

        fn sized(size: (f32, f32), films: Films, at: usize, config: &Config, tools: Tools) -> Stage {
            let player = Player::with(films, at, config, tools, Waker::none());
            Stage { player, canvas: Canvas::offscreen(size.0, size.1, 1.0).unwrap(), state: State::default(), began: Instant::now(), left: None }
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

        fn press_ctrl(&mut self, code: VIRTUAL_KEY) {
            self.state.input.keys.push(Key { code: code.0, ctrl: true, shift: false, alt: false, again: false });
            self.frame();
        }

        /// The keys and the letters come together.
        fn write(&mut self, text: &str) {
            self.state.input.text.push_str(text);
            self.frame();
        }

        fn toast(&self) -> &str {
            self.player.toast.says(self.state.time).unwrap_or_default()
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
        locked_films_in(path, None)
    }

    fn locked_films_in(path: &Path, password: Option<&str>) -> Films {
        let password = password.map(String::from);
        let info = Archive::open(path, &OpenOptions { password: password.clone(), ..Default::default() }).unwrap().info.clone();
        let (tree, store) = (Arc::new(Tree::build(&info)), Arc::new(Store::files(Vec::new())));
        let bundle = Bundle { info, tree: tree.clone(), store, password, code_page: None, way: Vec::new(), inside: None, book: None };
        // Never both of them, and films come first.
        let nodes = [tree.videos_below(0), tree.songs_below(0)].into_iter().find(|nodes| !nodes.is_empty()).unwrap_or_default();
        Films::of(&Place::Archive(Rc::new(bundle)), &nodes)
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

    /// Whoever goes to the next song does not want to end up in a film.
    #[test]
    fn music_and_films_are_played_apart() {
        let dir = Folder::new("apart");
        for name in ["1.mp3", "2.mp4", "3.FLAC", "4.mkv", "10.opus", "5.ape", "글.txt", "목록.m3u", "이름 없음"] {
            dir.write(name, "x");
        }
        let around = |name: &str| Films::around(&dir.0.join(name)).map(|(films, at)| (films.entries.into_iter().map(|e| e.name).collect::<Vec<_>>(), at)).unwrap();
        let (songs, films) = (["1.mp3", "3.FLAC", "5.ape", "10.opus"].map(String::from).to_vec(), ["2.mp4", "4.mkv"].map(String::from).to_vec());
        for (at, name) in ["1.mp3", "3.flac", "5.ape", "10.opus"].iter().enumerate() {
            assert_eq!(around(name), (songs.clone(), at), "{name}");
        }
        assert_eq!((around("2.mp4"), around("4.mkv")), ((films.clone(), 0), (films, 1)));
        // Something that nobody knows is taken for a film, as ever.
        assert!(!around("이름 없음").0.iter().any(|name| songs.contains(name)));
    }

    /// Also when they change while a film is open. What was chosen for the viewer does not matter here.
    #[test]
    fn chosen_shortcuts_count_in_the_player() {
        if !ready() {
            return;
        }
        let dir = Folder::new("chosen-keys");
        for name in ["1.mp4", "2.mp4"] {
            dir.write(name, "x");
        }
        let films = Films::around(&dir.0.join("1.mp4")).unwrap().0;
        let mut stage = Stage::new(films, 0, &quiet(), no_tools());
        let press = |stage: &mut Stage, code: VIRTUAL_KEY| {
            stage.state.input.keys = vec![Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }];
            stage.player.keys(&mut Ui::begin(&stage.canvas, DARK, &mut stage.state));
            (stage.player.at, stage.player.leave.take())
        };
        assert!(press(&mut stage, VK_Q) == (0, None) && press(&mut stage, VK_G) == (0, Some(Leave::Overview)));
        let chosen = Config { shortcuts: "player.list=Q;player.next=N;player.close=X;player.info=None;viewer.keep=G".into(), ..quiet() };
        stage.player.adopt(&mut Ui::begin(&stage.canvas, DARK, &mut stage.state), &chosen);
        assert_eq!((stage.player.info.key.as_str(), stage.player.shortcuts.hint(PlayerAction::FileList).as_str()), ("", "Q"));
        assert!(press(&mut stage, VK_G) == (0, None) && press(&mut stage, VK_Q) == (0, Some(Leave::Overview)));
        assert!(press(&mut stage, VK_ESCAPE) == (0, None) && press(&mut stage, VK_X) == (0, Some(Leave::Back)));
        assert!(press(&mut stage, VK_NEXT) == (0, None) && press(&mut stage, VK_N) == (1, None));
        drop(stage);
        end();
    }

    #[test]
    fn music_can_be_played_like_films() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("songs");
        for name in ["1곡.wav", "2곡.wav", "3곡.wav"] {
            dir.write(&format!("앨범/{name}"), tone(3));
        }
        let files = Films::around(&dir.0.join("앨범/1곡.wav")).unwrap().0;
        for films in [packed(&dir, "앨범"), files] {
            let mut stage = Stage::new(films, 0, &quiet(), no_tools());
            stage.until(is_playing);
            assert!(stage.player.is_music() && !stage.player.playback.has_pictures() && stage.player.card().is_none());
            // The screen may go dark, and somebody has looked into it for what stands in the middle.
            assert!(stage.player.screen.is_none());
            while !stage.player.playback.is_studied() {
            stage.player.playback.study();
            stage.frame();
        }
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            assert_eq!(stage.player.specs(&mut ui).as_deref(), Some("PCM  ·  44.1 kHz  ·  706 kbps  ·  모노"));

            stage.press(VK_SPACE);
            assert!(stage.player.playback.is_paused());
            stage.press(VK_RIGHT);
            // The time is always there, so nobody has to say it.
            assert!((stage.time() - 2.8).abs() < 0.2 && stage.note().is_empty(), "{} {}", stage.time(), stage.note());
            stage.press(VK_HOME);
            assert_eq!((stage.time(), stage.note()), (0.0, ""));
            stage.press(VK_UP);
            assert_eq!((stage.note(), stage.player.volume), ("소리 5%", 5));
            stage.press(VK_M);
            assert!(stage.player.is_muted);

            // What is known about it stands at the side, as for films, but all of it at once.
            stage.press(VK_TAB);
            assert_eq!(stage.player.info.level, factsview::Level::Full);
            stage.until(|p| p.facts.as_ref().is_some_and(|(_, known, _)| known.is_some()));
            let brief = |stage: &Stage| stage.player.facts.as_ref().unwrap().2.brief.iter().map(|line| (line.label, line.text.clone())).collect::<Vec<_>>();
            let said = brief(&stage);
            assert!(said.len() == 2 && said[0].1.starts_with("WAV  ·  0:03") && said[1].0 == "음성" && said[1].1.starts_with("PCM  ·  모노  ·  44.1 kHz"), "{said:?}");

            let toast = |stage: &Stage| stage.player.toast.says(stage.state.time).unwrap_or_default().to_string();
            stage.press(VK_PRIOR);
            assert_eq!((stage.player.title().as_str(), toast(&stage).as_str()), ("1곡.wav", "첫 곡입니다"));
            for title in ["2곡.wav", "3곡.wav", "3곡.wav"] {
                stage.press(VK_NEXT);
                assert_eq!(stage.player.title(), title);
            }
            assert_eq!(toast(&stage), "마지막 곡입니다");
            stage.press(VK_TAB);
            assert_eq!(stage.player.info.level, factsview::Level::Off);
            stage.press(VK_PRIOR);
            stage.until(is_playing);
            // The next one can be seen all the time, so nothing comes up for that in the end.
            stage.press(VK_RIGHT);
            stage.until(|p| p.playback.is_over());
            assert!(stage.player.ending.is_none() && stage.player.title() == "2곡.wav");
            stage.press(VK_R);
            stage.press(VK_SPACE);
            stage.until(is_playing);
            stage.press(VK_RIGHT);
            stage.until(|p| p.playback.time() > 2.5);
            stage.until(|p| is_playing(p) && p.playback.time() < 1.5);
            assert!(stage.player.ending.is_none() && stage.player.title() == "2곡.wav" && stage.left.is_none());
        }
        end();
    }

    /// From the smallest window there is up to a full screen.
    #[test]
    fn a_song_has_room_in_a_low_window() {
        for h in (148..=1440).step_by(4).map(|h| h as f32) {
            for w in [380.0, 500.0, 700.0, 1040.0, 2560.0] {
                let (head, foot) = (if h < Deck::LOW { Deck::HEAD } else { HEAD }, Deck::FOOT);
                let room = Rect::new(0.0, head, w, h - head - foot);
                for clock in [60.0, 110.0] {
                    let deck = Deck::new(room, clock);
                    let about = format!("{w}x{h}: {deck:?}");
                    let Deck { name, rest, time, whole } = deck;
                    assert!(name.y >= room.y && whole.bottom() <= room.bottom() && rest.bottom() == whole.bottom() && name.y == time.y, "{about}");
                    // Never on top of each other, nor any longer than somebody can read.
                    assert!(name.bottom() <= rest.y && time.bottom() <= whole.y && time.x - name.right() >= 20.0, "{about}");
                    assert!(name.x >= 16.0 && time.right() <= w - 16.0 && time.right() - name.x <= 620.0 && name.w >= 200.0 && time.w == clock, "{about}");
                    assert!((name.y + whole.bottom() - room.y - room.bottom()).abs() < 0.01 && (name.x + time.right() - w).abs() < 0.01, "{about}");
                }
            }
        }
        assert_eq!((deck_clock(84.0, 230.0), deck_clock(5.0, 0.0), deck_clock(3723.0, 7200.0)), ("01:24".into(), "00:05".into(), "1:02:03".into()));
    }

    #[test]
    fn the_name_of_the_next_song_needs_room() {
        let all = Spare { slider: 64.0, has_info: true, peek: 0.0 };
        // Nothing at all next to the buttons, then only the slider, and what comes next before what is in the menu.
        assert_eq!(Spare::new(20.0, true), Spare { slider: 0.0, has_info: false, peek: 0.0 });
        assert_eq!(Spare::new(90.0, true), Spare { has_info: false, ..all });
        assert_eq!(Spare::new(215.0, true), Spare { has_info: false, peek: 139.0, ..all });
        assert_eq!(Spare::new(330.0, true), Spare { peek: 220.0, ..all });
        assert_eq!(Spare::new(330.0, false), all);
        for room in 0..700 {
            let spare = Spare::new(room as f32, true);
            assert!(spare.slider + spare.peek + if spare.has_info { TOOL } else { 0.0 } <= room as f32, "{room}: {spare:?}");
        }
    }

    #[test]
    fn a_song_is_played_in_a_low_window() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("deck");
        let songs = ["1 노래.wav", "2 다른 노래.wav", "3 마지막 노래.wav"].map(|name| dir.write(name, tone(3)));
        // The controls are there, whatever is set for films.
        let config = Config { video_controls: Controls::Near, ..quiet() };
        for size in [(500.0, 165.0), (380.0, 148.0), (1040.0, 700.0)] {
            let mut stage = Stage::sized(size, Films::around(&songs[0]).unwrap().0, 0, &config, no_tools());
            stage.until(|p| is_playing(p) && p.playback.is_studied());
            assert!(stage.player.watch.out.head && stage.player.watch.out.foot && stage.player.controls() == Controls::Always);
            // A click on the song itself does nothing, and the buttons are right below it.
            stage.click(size.0 / 2.0, size.1 / 2.0);
            assert!(!stage.player.playback.is_paused());
            let left = (size.0 - (size.0 - 32.0_f32).min(620.0)) / 2.0 - 9.0;
            let row = size.1 - Deck::FOOT + 19.0 + TOOL / 2.0;
            stage.click(left + TOOL * 1.5, row);
            assert!(stage.player.playback.is_paused(), "{size:?}");

            // What a key does can be read below the name for a moment.
            stage.press(VK_UP);
            stage.canvas.begin(Color::CLEAR);
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            assert_eq!(stage.player.below_name(&mut ui, 0.0), ("소리 5%".to_string(), true));
            stage.player.note = None;
            assert_eq!(stage.player.below_name(&mut ui, 0.0), ("PCM  ·  44.1 kHz  ·  706 kbps  ·  모노".to_string(), false));
            ui.end();
            stage.canvas.end(false).unwrap();

            // The next one, by its name where that has room.
            let has_peek = size.0 >= 500.0;
            stage.click(size.0 - left - 9.0 - 12.0, row);
            assert_eq!(stage.player.title(), if has_peek { "2 다른 노래.wav" } else { "1 노래.wav" }, "{size:?}");
            stage.press(VK_NEXT);
            stage.press(VK_NEXT);
            stage.click(size.0 - left - 9.0 - 12.0, row);
            assert_eq!(stage.player.title(), "3 마지막 노래.wav");

            // Nothing goes wrong with a column or a menu that hardly has room, and the window is asked for more of it.
            assert_eq!(stage.state.stretch, None);
            stage.press(VK_TAB);
            for _ in 0..40 {
                stage.frame();
            }
            assert_eq!(stage.state.stretch, Some((700.0, 400.0)));
            stage.press(VK_TAB);
            for _ in 0..40 {
                stage.frame();
            }
            assert_eq!(stage.state.stretch, None);
            (stage.state.input.mouse, stage.state.input.right) = ((60.0, 80.0), true);
            stage.frame();
            assert!(stage.player.menu.is_some());
            stage.press(VK_ESCAPE);
            assert!(stage.player.menu.is_none() && stage.left.is_none());
        }
        end();
    }

    #[test]
    fn music_that_windows_does_not_know_can_be_asked_about() {
        if !ready() {
            return;
        }
        let dir = Folder::new("asked-music");
        let song = dir.write("노래.ape", silent_ape());
        let mut stage = Stage::new(Films::around(&song).unwrap().0, 0, &quiet(), no_tools());
        stage.until(|p| p.card().is_some());
        let card = stage.player.card().unwrap();
        assert!(card.glyph == icon::MUSIC && card.text.contains("들을 수 있습니다") && !card.text.contains("볼 수"), "{}", card.text);
        assert_eq!(card.buttons.iter().map(|(answer, _)| *answer).collect::<Vec<_>>(), [Answer::Bring, Answer::Elsewhere]);
        drop(stage);
        end();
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
        let none = Films { entries: Vec::new(), archive: None, is_inside: false, home: None, keep: None };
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
        assert_eq!([0.0, 0.3, 83.4, 59.99, 125.0, 3723.45, -1.0].map(clock_tenths), ["0:00.0", "0:00.3", "1:23.4", "0:59.9", "2:05.0", "1:02:03.4", "0:00.0"]);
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

    /// Somewhere on the film, where nothing else is.
    const ON_FILM: (f32, f32) = (350.0, 150.0);

    /// A film or a song that plays, and a mouse that does these things to it.
    fn with_mouse(dir: &Folder, name: &str, config: Config) -> Stage {
        let film = if name.ends_with(".wav") { dir.write(name, tone(3)) } else { dir.write(name, TINY) };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &config, no_tools());
        stage.until(is_playing);
        stage
    }

    /// The second half of a double click. Returns whether the film stood still while the button was down.
    fn click_again(stage: &mut Stage) -> bool {
        (stage.state.input.down, stage.state.input.pressed, stage.state.input.double) = (true, true, true);
        stage.frame();
        let was_still = stage.player.playback.is_paused();
        (stage.state.input.down, stage.state.input.released) = (false, true);
        stage.frame();
        was_still
    }

    /// As if nobody had done anything for so long.
    fn wait(stage: &mut Stage, seconds: f64) {
        stage.began -= Duration::from_secs_f64(seconds);
        stage.frame();
    }

    #[test]
    fn a_click_counts_at_once_if_two_of_them_mean_nothing() {
        if !ready() {
            return;
        }
        let dir = Folder::new("click-at-once");
        let config = Config { video_click: VideoClick::PlayPause, video_double_click: VideoDoubleClick::Nothing, ..quiet() };
        let mut stage = with_mouse(&dir, "1.mp4", config);
        stage.click(ON_FILM.0, ON_FILM.1);
        assert!(stage.player.playback.is_paused() && stage.player.click_due.is_none());
        // However fast the next one comes, it is another one.
        click_again(&mut stage);
        assert!(!stage.player.playback.is_paused() && stage.state.set_fullscreen.is_none());

        // Whoever pulls at the film does not click on it.
        (stage.state.input.down, stage.state.input.pressed) = (true, true);
        stage.frame();
        stage.state.input.mouse.0 += 40.0;
        stage.frame();
        (stage.state.input.down, stage.state.input.released) = (false, true);
        stage.frame();
        assert!(!stage.player.playback.is_paused() && stage.player.click_due.is_none());

        // At first, only two clicks mean something, and the second one does not even have to come up again.
        let mut stage = with_mouse(&dir, "1.mp4", quiet());
        stage.click(ON_FILM.0, ON_FILM.1);
        assert!(!stage.player.playback.is_paused() && stage.player.click_due.is_none());
        (stage.state.input.down, stage.state.input.pressed, stage.state.input.double) = (true, true, true);
        stage.frame();
        assert_eq!(stage.state.set_fullscreen, Some(true));
        drop(stage);
        end();
    }

    #[test]
    fn a_click_waits_for_the_second_one_if_both_mean_something() {
        if !ready() {
            return;
        }
        let dir = Folder::new("click-waits");
        let config = |video_double_click| Config { video_click: VideoClick::PlayPause, video_double_click, ..quiet() };
        let whole = double_click_time();
        assert!(whole > 0.0);
        let mut stage = with_mouse(&dir, "1.mp4", config(VideoDoubleClick::FullScreen));
        stage.click(ON_FILM.0, ON_FILM.1);
        assert!(!stage.player.playback.is_paused());
        // The window wakes up for it, even if the mouse lies still.
        let due = stage.player.click_due.unwrap();
        assert!(due > stage.state.time && due <= stage.state.time + whole && stage.state.wake_at.is_some_and(|at| at <= due));
        wait(&mut stage, whole);
        assert!(stage.player.playback.is_paused() && stage.player.click_due.is_none());
        wait(&mut stage, whole);
        assert!(stage.player.playback.is_paused(), "only once");
        stage.press(VK_SPACE);

        // The second one comes in time, so neither of them is a single one.
        stage.click(ON_FILM.0, ON_FILM.1);
        assert!(!click_again(&mut stage));
        assert_eq!((stage.state.set_fullscreen.take(), stage.player.click_due), (Some(true), None));
        wait(&mut stage, whole);
        assert!(!stage.player.playback.is_paused());

        // Another one that is no double click leaves the first one alone, and both of them count.
        stage.click(ON_FILM.0, ON_FILM.1);
        (stage.state.input.down, stage.state.input.pressed) = (true, true);
        stage.frame();
        assert!(stage.player.playback.is_paused());
        (stage.state.input.down, stage.state.input.released) = (false, true);
        stage.frame();
        wait(&mut stage, whole);
        assert!(!stage.player.playback.is_paused());

        // Whatever comes in between takes its place: a menu, the line below the film, and another page.
        for what in ["menu", "line", "page"] {
            stage.click(ON_FILM.0, ON_FILM.1);
            assert!(stage.player.click_due.is_some(), "{what}");
            match what {
                "menu" => drop(menu_of(&mut stage)),
                "line" => stage.click(20.0, 490.0),
                _ => stage.player.remember(),
            }
            assert!(stage.player.click_due.is_none(), "{what}");
            let was_still = stage.player.playback.is_paused();
            wait(&mut stage, whole);
            assert_eq!(stage.player.playback.is_paused(), was_still, "{what}");
        }

        for (double, still, left) in [(VideoDoubleClick::PlayPause, true, None), (VideoDoubleClick::Close, false, Some(Leave::Back))] {
            let mut stage = with_mouse(&dir, "1.mp4", config(double));
            stage.click(ON_FILM.0, ON_FILM.1);
            assert_eq!((click_again(&mut stage), &stage.left, stage.state.set_fullscreen), (still, &left, None));
            wait(&mut stage, whole);
            assert_eq!(stage.player.playback.is_paused(), still);
        }
        drop(stage);
        end();
    }

    /// There is no full screen for it, so there is nothing to wait for either.
    #[test]
    fn a_click_on_a_song_does_not_wait_for_the_full_screen() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("click-song");
        let config = Config { video_click: VideoClick::PlayPause, video_middle_click: VideoMiddleClick::FullScreen, ..quiet() };
        let mut stage = with_mouse(&dir, "1.wav", config);
        stage.click(ON_FILM.0, ON_FILM.1);
        assert!(stage.player.playback.is_paused());
        click_again(&mut stage);
        stage.state.input.middle = true;
        stage.frame();
        assert!(!stage.player.playback.is_paused() && stage.state.set_fullscreen.is_none());
        drop(stage);
        end();
    }

    #[test]
    fn the_wheel_and_its_button_do_what_is_set_for_films() {
        if !ready() {
            return;
        }
        let dir = Folder::new("film-wheel");
        let mut stage = with_mouse(&dir, "1.mp4", Config { video_volume: 1, middle_click: config::MiddleClick::Close, ..quiet() });
        stage.state.input.mouse = ON_FILM;
        // Whether it stands still, is muted, is to fill the screen, or is left.
        let press = |stage: &mut Stage, video_middle_click| {
            stage.player.config.video_middle_click = video_middle_click;
            stage.state.input.middle = true;
            stage.frame();
            (stage.player.playback.is_paused(), stage.player.is_muted, stage.state.set_fullscreen.take(), stage.left.take())
        };
        // What is set for pictures does not matter.
        assert_eq!(press(&mut stage, VideoMiddleClick::Nothing), (false, false, None, None));
        assert_eq!(press(&mut stage, VideoMiddleClick::Mute), (false, true, None, None));
        assert_eq!(press(&mut stage, VideoMiddleClick::PlayPause), (true, true, None, None));
        assert_eq!(press(&mut stage, VideoMiddleClick::FullScreen), (true, true, Some(true), None));
        assert_eq!(press(&mut stage, VideoMiddleClick::Close), (true, true, None, Some(Leave::Back)));

        // Positive is towards whoever turns it: quieter, or back.
        let turn = |stage: &mut Stage, by: f32| {
            stage.state.input.wheel = by;
            stage.frame();
        };
        stage.player.playback.seek(0.0);
        turn(&mut stage, -1.0);
        assert_eq!((stage.player.volume, stage.time()), (6, 0.0));
        turn(&mut stage, 1.0);
        assert_eq!((stage.player.volume, stage.time()), (1, 0.0));
        stage.player.config.video_wheel = VideoWheel::Seek;
        turn(&mut stage, -1.0);
        assert!((stage.time() - 2.8).abs() < 0.2 && stage.player.volume == 1, "{}", stage.time());
        turn(&mut stage, 1.0);
        assert_eq!((stage.time(), stage.player.volume), (0.0, 1));

        // On the line that shows how loud it is, the wheel still changes that.
        stage.player.config.video_controls = Controls::Always;
        stage.frame();
        let slider = stage.player.slider.unwrap();
        stage.state.input.mouse = (slider.cx(), slider.cy());
        turn(&mut stage, -1.0);
        assert_eq!((stage.time(), stage.player.volume), (0.0, 6));
        drop(stage);
        end();
    }

    /// What is left of a notch belongs to what the mouse was on.
    #[test]
    fn parts_of_a_notch_are_not_added_up_across_the_volume() {
        if !ready() {
            return;
        }
        let dir = Folder::new("wheel-parts");
        let config = Config { video_volume: 50, video_wheel: VideoWheel::Seek, video_controls: Controls::Always, ..quiet() };
        let mut stage = with_mouse(&dir, "1.mp4", config);
        stage.player.is_muted = true;
        stage.player.apply_volume();
        stage.press(VK_SPACE);
        stage.player.playback.seek(0.0);
        stage.frame();
        let slider = stage.player.slider.unwrap();
        let slider = (slider.cx(), slider.cy());
        let turn = |stage: &mut Stage, at: (f32, f32), by: f32| {
            (stage.state.input.mouse, stage.state.input.wheel) = (at, -by / 120.0);
            stage.frame();
            (stage.time(), stage.player.volume)
        };
        for places in [[slider, ON_FILM], [ON_FILM, slider]] {
            stage.player.wheel = 0.0;
            assert_eq!([turn(&mut stage, places[0], 90.0), turn(&mut stage, places[1], 30.0)], [(0.0, 50); 2]);
        }
        // All on the same one, it acts once.
        stage.player.wheel = 0.0;
        assert_eq!([(); 4].map(|()| turn(&mut stage, slider, 30.0).1), [50, 50, 50, 55]);
        let times = [(); 4].map(|()| turn(&mut stage, ON_FILM, 30.0).0);
        assert!(times[..3] == [0.0; 3] && times[3] > 2.0 && stage.player.volume == 55, "{times:?}");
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

    /// What there is to read, and the part that is marked.
    fn marked(stage: &Stage) -> (Option<&str>, Option<f64>, Option<f64>) {
        (stage.player.toast.says(stage.state.time), stage.player.trim_start, stage.player.trim_end)
    }

    fn mark_at(stage: &mut Stage, time: f64, key: VIRTUAL_KEY) {
        stage.player.playback.seek(time);
        stage.press(key);
    }

    /// What the right button opens.
    fn menu_of(stage: &mut Stage) -> Menu {
        (stage.state.input.mouse, stage.state.input.right) = ((60.0, 80.0), true);
        stage.frame();
        stage.player.menu.take().unwrap()
    }

    /// What the right button opens on the pin of a chapter.
    fn chapter_menu(stage: &mut Stage, at: usize) -> Menu {
        let ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
        stage.player.open_chapters(&ui, Rect::new(10.0, 10.0, 0.0, 0.0), at);
        stage.player.menu.take().unwrap()
    }

    fn send(stage: &mut Stage, command: u32) {
        let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
        stage.player.command(&mut ui, command);
    }

    #[test]
    fn a_part_can_be_marked_with_the_keyboard() {
        if !ready() {
            return;
        }
        let dir = Folder::new("marked");
        let film = dir.write("1.mp4", TINY);
        dir.write("2.mp4", TINY);
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
        // Nobody knows yet how long it is.
        stage.press(VK_OEM_4);
        assert!(stage.player.is_open() || !stage.player.is_marked());
        stage.until(is_playing);
        stage.press(VK_SPACE);
        (stage.player.trim_start, stage.player.trim_end) = (None, None);
        // Without any marks, there is nothing to clear.
        let before = stage.player.toast.says(stage.state.time).map(str::to_string);
        stage.press(VK_OEM_5);
        assert_eq!(marked(&stage), (before.as_deref(), None, None));

        mark_at(&mut stage, 0.5, VK_OEM_4);
        assert_eq!(marked(&stage), (Some("시작 0:00.5"), Some(0.5), None));
        mark_at(&mut stage, 1.5, VK_OEM_6);
        assert_eq!(marked(&stage), (Some("끝 0:01.5"), Some(0.5), Some(1.5)));
        mark_at(&mut stage, 1.0, VK_OEM_4);
        assert_eq!(marked(&stage), (Some("시작 0:01.0"), Some(1.0), Some(1.5)));
        // The start behind the end, and the end before the start: what was marked last counts.
        mark_at(&mut stage, 2.0, VK_OEM_4);
        assert_eq!(marked(&stage), (Some("시작 0:02.0"), Some(2.0), None));
        mark_at(&mut stage, 1.2, VK_OEM_6);
        assert_eq!(marked(&stage), (Some("끝 0:01.2 · 시작 표시는 지웠습니다"), None, Some(1.2)));
        // Both at the same place are no part at all.
        stage.press(VK_OEM_4);
        assert_eq!(marked(&stage), (Some("시작 0:01.2"), Some(1.2), None));
        stage.press(VK_OEM_6);
        assert_eq!(marked(&stage), (Some("끝 0:01.2 · 시작 표시는 지웠습니다"), None, Some(1.2)));
        // Neither is what comes before the beginning.
        mark_at(&mut stage, 0.0, VK_OEM_6);
        assert_eq!(marked(&stage), (Some("맨 처음은 끝으로 표시할 수 없습니다"), None, Some(1.2)));
        stage.press(VK_OEM_5);
        assert_eq!(marked(&stage), (Some("구간 표시를 지웠습니다"), None, None));

        // Or what comes after the end, which is a good place to stop at.
        stage.press(VK_SPACE);
        stage.press(VK_RIGHT);
        stage.until(|p| p.playback.is_over());
        stage.press(VK_OEM_4);
        assert_eq!(marked(&stage), (Some("맨 끝은 시작으로 표시할 수 없습니다"), None, None));
        stage.press(VK_OEM_6);
        let whole = stage.player.playback.duration();
        assert!(whole.is_some() && stage.player.trim_end == whole);

        // Another film has nothing to do with it, but the last one does not go away.
        stage.press(VK_NEXT);
        assert_eq!((stage.player.title().as_str(), stage.player.trim_start, stage.player.trim_end), ("2.mp4", None, None));
        stage.until(is_playing);
        mark_at(&mut stage, 0.5, VK_OEM_4);
        mark_at(&mut stage, 1.5, VK_OEM_6);
        stage.press(VK_NEXT);
        assert_eq!((stage.player.trim_start, stage.player.trim_end), (Some(0.5), Some(1.5)));
        stage.press(VK_PRIOR);
        assert_eq!((stage.player.title().as_str(), stage.player.trim_start, stage.player.trim_end), ("1.mp4", None, None));
        // The same for a film that is dropped here.
        stage.until(is_playing);
        mark_at(&mut stage, 0.5, VK_OEM_4);
        let (other, text) = (dir.write("둘/3.mp4", TINY), dir.write("둘/a.srt", "1\n00:00:00,000 --> 00:00:03,000\nHi\n"));
        assert_eq!(stage.player.take(vec![other, text]), None);
        stage.until(|p| p.title() == "3.mp4");
        assert!(!stage.player.is_marked());
        drop(stage);
        end();
    }

    #[test]
    fn times_are_read_as_they_are_written() {
        for (text, time) in [("83", 83.0), ("83.5", 83.5), (" 1:23 ", 83.0), ("1:23.5", 83.5), ("1:02:03", 3723.0), ("1:02:03.25", 3723.25), ("0", 0.0), ("0:00.0", 0.0), ("90:00", 5400.0), ("5.", 5.0)] {
            assert_eq!(read_clock(text), Some(time), "{text}");
        }
        for text in ["", " ", "abc", "-1", "1:60", "1:75:00", "1::2", ":5", "1:", ".5", "1:2:3:4", "1.5:30", "1.2.3", "1e3", "inf", "+5", "1 2"] {
            assert_eq!(read_clock(text), None, "{text}");
        }
        assert_eq!([0.1, 1.0 / 24.0, 1.0 / 30.0, 0.001, 0.0999].map(little_time), ["0.1", "0.04", "0.03", "0.01", "0.1"]);
        // Less than a second has two ends as well.
        for (start, end, whole, text) in [
            (1.2, 1.5, 90.0, "0:01.2~0:01.5"),
            (0.0, 0.1, 90.0, "0:00.0~0:00.1"),
            (1.9, 2.0, 90.0, "0:01~0:02"),
            (12.3, 45.6, 90.0, "0:12~0:45"),
            (3723.1, 3723.9, 7200.0, "1:02:03.1~1:02:03.9"),
            (61.0, 3723.9, 7200.0, "0:01:01~1:02:03"),
        ] {
            assert_eq!(part_of(start, end, whole), text);
        }
        assert_eq!([0.0, 83.4333333, 83.4666667, 59.9996, 3723.25].map(clock_millis), ["0:00.000", "1:23.433", "1:23.467", "1:00.000", "1:02:03.250"]);
    }

    #[test]
    fn a_time_can_be_written_to_go_there() {
        if !ready() {
            return;
        }
        let dir = Folder::new("written-time");
        let film = dir.write("1.mp4", TINY);
        dir.write("2.mp4", TINY);
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
        stage.press_ctrl(VK_G);
        assert!(stage.player.jump.is_none() || stage.player.is_open());
        stage.until(is_playing);
        stage.press(VK_SPACE);
        stage.player.playback.seek(1.0);
        stage.until(|p| !p.playback.is_waiting());
        stage.press_ctrl(VK_G);
        // G alone still means something else.
        assert!(stage.left.is_none());
        let jump = stage.player.jump.as_ref().unwrap();
        assert!(jump.edit.is_empty() && jump.now == "0:01.000", "{}", jump.now);

        // Nothing of what is pressed there reaches the film.
        let before = (stage.player.volume, stage.player.config.clone());
        for key in [VK_SPACE, VK_LEFT, VK_RIGHT, VK_UP, VK_OEM_4, VK_OEM_6, VK_F, VK_G, VK_M, VK_R, VK_NEXT, VK_HOME] {
            stage.press(key);
        }
        for key in [VK_LEFT, VK_RIGHT, VK_G, VK_W, VK_T] {
            stage.press_ctrl(key);
        }
        stage.state.input.wheel = 3.0;
        stage.click(350.0, 60.0);
        assert!(stage.player.playback.is_paused() && stage.time() == 1.0 && !stage.player.is_marked() && stage.left.is_none());
        assert!((stage.player.volume, stage.player.config.clone()) == before && stage.player.title() == "1.mp4" && stage.player.jump.is_some());
        assert_eq!((stage.state.set_fullscreen, stage.state.set_topmost), (None, None));

        // What makes no sense is said right there, and written anew.
        for (text, problem) in [("x[ 1", "83, 1:23.5"), ("", "83, 1:23.5"), ("1:60", "83, 1:23.5"), ("83", "0:00부터 0:03"), ("3.5", "0:00부터 0:03")] {
            if text.is_empty() {
                stage.press(VK_DELETE);
            } else {
                stage.write(text);
            }
            assert!(stage.player.jump.as_ref().unwrap().problem.is_none());
            assert_eq!(stage.player.jump.as_ref().unwrap().edit.text(), text);
            stage.press(VK_RETURN);
            let said = stage.player.jump.as_ref().unwrap().problem.clone().unwrap();
            assert!(said.contains(problem) && stage.time() == 1.0, "{text}: {said}");
        }
        stage.write("0:02.5");
        stage.press(VK_RETURN);
        assert!(stage.player.jump.is_none() && stage.time() == 2.5 && stage.player.playback.is_paused());
        assert_eq!(stage.toast(), "0:02.5 위치로 이동했습니다");
        stage.frame();
        assert!(stage.state.focus.is_none() && !stage.state.fullscreen && stage.state.set_fullscreen.is_none());
        // That is exactly where a part begins.
        stage.press(VK_OEM_4);
        assert_eq!(stage.player.trim_start, Some(2.5));

        // Esc only takes the question away, also in full screen, and the next one goes on as always.
        stage.state.fullscreen = true;
        stage.press_ctrl(VK_G);
        stage.write("1");
        stage.press(VK_ESCAPE);
        assert!(stage.player.jump.is_none() && stage.left.is_none() && stage.state.set_fullscreen.is_none() && stage.time() == 2.5);
        stage.press(VK_ESCAPE);
        assert_eq!(stage.state.set_fullscreen.take(), Some(false));
        stage.state.fullscreen = false;

        // It is there for this film only. The menu leads to it as well.
        send(&mut stage, command::GO_TIME);
        stage.frame();
        assert!(stage.player.jump.is_some());
        let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
        stage.player.go(&mut ui, 1);
        assert!(stage.player.jump.is_none() && stage.player.title() == "2.mp4");
        // The whole length leads to the last picture. A film that is running goes on from there.
        stage.until(is_playing);
        stage.press_ctrl(VK_G);
        stage.write("0:01.5");
        stage.press(VK_RETURN);
        assert!(!stage.player.playback.is_paused() && stage.time() >= 1.5);
        stage.press(VK_SPACE);
        stage.press_ctrl(VK_G);
        stage.write("3");
        stage.press(VK_RETURN);
        assert!(stage.player.jump.is_none() && (stage.time() - 2.9).abs() < 0.1 && !stage.player.playback.is_over(), "{}", stage.time());
        drop(stage);
        end();
    }

    /// Windows says in a message of its own what a key has written.
    #[test]
    fn the_key_that_asks_for_a_time_is_no_part_of_it() {
        if !ready() {
            return;
        }
        let dir = Folder::new("asked-time");
        let chosen = |key: &str| Config { shortcuts: format!("player.time={key}"), ..quiet() };
        let mut stage = Stage::new(Films::around(&dir.write("1.mp4", TINY)).unwrap().0, 0, &chosen("1"), no_tools());
        stage.until(is_playing);
        stage.press(VK_SPACE);
        let written = |stage: &Stage| stage.player.jump.as_ref().unwrap().edit.text();
        // Right after the key, or after some frames in which nothing has happened.
        for frames in [0, 3] {
            stage.press(VK_1);
            (0..frames).for_each(|_| stage.frame());
            stage.write("1");
            assert_eq!(written(&stage), "");
            stage.write("23");
            assert_eq!(written(&stage), "23");
            stage.press(VK_ESCAPE);
        }
        // Both in the same frame, after which there is nothing to wait for.
        stage.state.input.text.push('1');
        stage.press(VK_1);
        stage.write("1");
        assert_eq!(written(&stage), "1");
        stage.press(VK_ESCAPE);

        // Neither of these writes anything, so the first digit is meant.
        for key in ["Ctrl+G", "F9", ""] {
            stage.player.adopt(&mut Ui::begin(&stage.canvas, DARK, &mut stage.state), &chosen(key));
            match key {
                "Ctrl+G" => stage.press_ctrl(VK_G),
                // The digit may come without a key, for example from the keyboard on the screen.
                "F9" => stage.press(VK_F9),
                _ => {
                    send(&mut stage, command::GO_TIME);
                    stage.frame();
                }
            }
            stage.write("1");
            assert_eq!(written(&stage), "1", "{key}");
            stage.press(VK_ESCAPE);
        }
        drop(stage);
        end();
    }

    /// Nobody lets go of a key at once, and Windows repeats it together with what it writes.
    #[test]
    fn a_key_that_is_held_down_to_ask_for_a_time_writes_nothing() {
        if !ready() {
            return;
        }
        let dir = Folder::new("held-time");
        let chosen = |key: &str| Config { shortcuts: format!("player.time={key}"), ..quiet() };
        let mut stage = Stage::new(Films::around(&dir.write("1.mp4", TINY)).unwrap().0, 0, &chosen("1"), no_tools());
        stage.until(is_playing);
        stage.press(VK_SPACE);
        let written = |stage: &Stage| stage.player.jump.as_ref().unwrap().edit.text();
        // `held` is Ctrl and Alt, which are one key on many keyboards.
        let send = |stage: &mut Stage, code: VIRTUAL_KEY, held: bool, again: bool| {
            stage.state.input.keys.push(Key { code: code.0, ctrl: held, shift: false, alt: held, again });
            stage.frame();
        };

        for (key, code, held, text) in [("1", VK_1, false, "1"), ("Num1", VK_NUMPAD1, false, "1"), (".", VK_OEM_PERIOD, false, "."), ("Ctrl+Alt+Q", VK_Q, true, "@")] {
            stage.player.adopt(&mut Ui::begin(&stage.canvas, DARK, &mut stage.state), &chosen(key));
            for repeats in [0, 1, 5] {
                send(&mut stage, code, held, false);
                stage.write(text);
                for _ in 0..repeats {
                    send(&mut stage, code, held, true);
                    stage.write(text);
                }
                assert_eq!(written(&stage), "", "{key} {repeats}");
                // The same key once more is meant, and so is everything that it writes from then on.
                send(&mut stage, code, held, false);
                stage.write(text);
                assert_eq!(written(&stage), text, "{key} {repeats}");
                send(&mut stage, code, held, true);
                stage.write(text);
                assert_eq!(written(&stage), text.repeat(2), "{key} {repeats}");
                stage.press(VK_ESCAPE);
            }
            // So is what comes without any key, after the key has written its own.
            send(&mut stage, code, held, false);
            stage.write(text);
            stage.write("5");
            assert_eq!(written(&stage), "5", "{key}");
            stage.press(VK_ESCAPE);
        }

        // Whoever lets go of Ctrl and Alt first goes on with the letter alone. With Alt alone, it writes nothing that could be skipped.
        send(&mut stage, VK_Q, true, false);
        stage.write("@");
        send(&mut stage, VK_Q, false, true);
        stage.write("q");
        stage.state.input.keys.push(Key { code: VK_Q.0, ctrl: false, shift: false, alt: true, again: true });
        stage.frame();
        stage.write("5");
        assert_eq!(written(&stage), "5");
        stage.press(VK_ESCAPE);

        // Ctrl+1 held while Ctrl is released before a repeat: the repeated plain 1 writes nothing, and a fresh 2 appears.
        stage.player.adopt(&mut Ui::begin(&stage.canvas, DARK, &mut stage.state), &chosen("Ctrl+1"));
        stage.press_ctrl(VK_1);
        send(&mut stage, VK_1, false, true);
        stage.write("1");
        assert_eq!(written(&stage), "");
        send(&mut stage, VK_2, false, false);
        stage.write("2");
        assert_eq!(written(&stage), "2");
        stage.press(VK_ESCAPE);

        // Ctrl+V held into a repeat: the repeated Ctrl+V is swallowed and does not paste into the field.
        stage.player.adopt(&mut Ui::begin(&stage.canvas, DARK, &mut stage.state), &chosen("Ctrl+V"));
        stage.press_ctrl(VK_V);
        stage.state.input.keys.push(Key { code: VK_V.0, ctrl: true, shift: false, alt: false, again: true });
        stage.frame();
        assert_eq!(written(&stage), "");
        drop(stage);
        end();
    }

    #[test]
    fn a_film_can_be_watched_picture_by_picture() {
        if !ready() {
            return;
        }
        let dir = Folder::new("by-picture");
        // Ten pictures per second.
        let mut stage = Stage::new(Films::around(&dir.write("1.mp4", TINY)).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        stage.press_ctrl(VK_RIGHT);
        assert!(stage.player.playback.is_paused() && stage.note().ends_with("(+1프레임)"), "{}", stage.note());
        stage.player.playback.seek(1.0);
        stage.until(|p| !p.playback.is_waiting());
        for (key, times, time, note) in [(VK_RIGHT, 1, 1.1, "0:01.100 (+1프레임)"), (VK_RIGHT, 4, 1.5, "0:01.500 (+1프레임)"), (VK_LEFT, 3, 1.2, "0:01.200 (-1프레임)")] {
            (0..times).for_each(|_| stage.press_ctrl(key));
            assert!((stage.time() - time).abs() < 1e-6, "{} {time}", stage.time());
            assert_eq!(stage.note(), note);
        }
        // What is marked right after that is that very picture, on its way there and when it has arrived.
        stage.press(VK_OEM_4);
        (0..3).for_each(|_| stage.press_ctrl(VK_RIGHT));
        stage.until(|p| !p.playback.is_waiting());
        (0..30).for_each(|_| stage.frame());
        stage.press(VK_OEM_6);
        assert!((stage.player.trim_start.unwrap() - 1.2).abs() < 1e-6 && (stage.player.trim_end.unwrap() - 1.5).abs() < 1e-6, "{:?}", marked(&stage));
        // There is nothing before the first one, or after the last one.
        stage.press(VK_HOME);
        (0..4).for_each(|_| stage.press_ctrl(VK_LEFT));
        assert_eq!((stage.time(), stage.note()), (0.0, "0:00.000"));
        (0..40).for_each(|_| stage.press_ctrl(VK_RIGHT));
        let time = stage.time();
        assert!((time - 2.9).abs() < 0.1 && !stage.player.playback.is_over() && !stage.note().contains("프레임"), "{time} {}", stage.note());
        // Arrows alone go as far as ever.
        stage.press(VK_LEFT);
        // Its first picture comes after two tenths of a second, and Windows may say that already.
        assert!(stage.time() < 0.21 && !stage.note().contains("프레임"), "{}", stage.time());
        // Back from the end, it does not go on by itself.
        stage.press(VK_SPACE);
        stage.press(VK_RIGHT);
        stage.until(|p| p.playback.is_over());
        stage.press_ctrl(VK_RIGHT);
        assert!(stage.player.playback.is_over());
        stage.press_ctrl(VK_LEFT);
        (0..20).for_each(|_| stage.frame());
        assert!((2.6..2.95).contains(&stage.time()) && stage.player.playback.is_paused() && !stage.player.playback.is_over(), "{}", stage.time());
        drop(stage);
        end();
    }

    /// Only with ffmpeg on this computer. Where pictures are drawn from later ones, the file has a clock of its own.
    #[test]
    fn a_part_begins_with_the_picture_that_was_chosen() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("chosen");
        let tiny = dir.write("tiny.mp4", TINY);
        for (bf, sound) in [("0", &["-an"][..]), ("0", &["-map", "0:a", "-c:a", "aac"]), ("3", &["-an"]), ("3", &["-map", "0:a", "-c:a", "aac"])] {
            let numbers = numbers("30", 4);
            let how = [&["-f", "lavfi", "-i", &numbers, "-map", "1:v", "-c:v", "libx264", "-bf", bf], sound].concat();
            let film = dir.write(&format!("{bf}{}/1.mp4", sound.len()), b"");
            let Some(film) = made_with(&tool, &tiny, &[&how[..], &["-y"]].concat(), &film) else { return };
            let what = format!("-bf {bf} {sound:?}");
            let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
            stage.until(is_playing);
            stage.press(VK_SPACE);
            // Until it stands still, and for a moment longer.
            let number = |stage: &mut Stage| {
                stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
                (0..10).for_each(|_| stage.frame());
                number_of(&stage.player.playback.picture().unwrap().data, 4)
            };
            let jump = |stage: &mut Stage, text: &str| {
                stage.press_ctrl(VK_G);
                stage.write(text);
                stage.press(VK_RETURN);
                assert!(stage.player.jump.is_none(), "{what}: {text}");
            };
            // What is seen, and what the part begins with that is marked there.
            let both = |stage: &mut Stage| {
                let seen = number(stage);
                stage.press(VK_OEM_4);
                (seen, first_of_cut(&tool, &film, stage.player.trim_start.unwrap()))
            };
            jump(&mut stage, "1.0");
            assert_eq!(both(&mut stage), (30, 30), "{what}");
            for next in [31, 32] {
                stage.press_ctrl(VK_RIGHT);
                let note = stage.note().to_string();
                assert_eq!((both(&mut stage), note.ends_with("(+1프레임)")), ((next, next), true), "{what}: {note}");
            }
            stage.press_ctrl(VK_LEFT);
            assert_eq!(both(&mut stage), (31, 31), "{what}");
            // In the middle of a picture, it is still that one.
            jump(&mut stage, "2.02");
            assert_eq!(both(&mut stage), (60, 60), "{what}");
            // The last one of all, after which there is nothing.
            jump(&mut stage, "4");
            assert_eq!(number(&mut stage), 119, "{what}");
            stage.press_ctrl(VK_RIGHT);
            let note = stage.note().to_string();
            assert_eq!((number(&mut stage), note.as_str()), (119, "0:03.967"), "{what}");
            stage.press_ctrl(VK_LEFT);
            assert_eq!(number(&mut stage), 118, "{what}");
        }
        end();
    }

    /// Only with ffmpeg on this computer. Sound that begins before the first picture or goes on after the last one stays reachable.
    #[test]
    fn sound_before_or_after_pictures_can_still_be_marked() {
        use std::process::Command;
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("sound-edges");
        let make = |name: &str, args: &[&str]| {
            let out = dir.write(name, b"");
            let status = Command::new(&tool).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).arg(&out).status().ok()?;
            status.success().then_some(out)
        };
        let numbers = numbers("30", 4);
        let cut_m4a_duration = |film: &Path, start: f64| {
            let mut opts = crate::encode::EncodeOptions::new(crate::encode::Preset::AudioM4a);
            opts.trim = Some(crate::encode::Trim { start: Some(start), end: None });
            let out = crate::encode::encode(&tool, film, &opts, &dz_engine::Control::default(), &mut |_| {}).unwrap();
            let dur = crate::encode::probe_media_with(&out.path, &dz_engine::Control::default()).duration.unwrap();
            (out.path, dur)
        };
        let pcm_peak = |path: &Path| {
            let out = Command::new(&tool)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(path)
                .args(["-ac", "1", "-ar", "48000", "-f", "s16le", "pipe:1"])
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b).unsigned_abs()).max().unwrap_or(0)
        };
        let jump = |stage: &mut Stage, text: &str| {
            stage.press_ctrl(VK_G);
            stage.write(text);
            stage.press(VK_RETURN);
            assert!(stage.player.jump.is_none(), "{text}");
            stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
            (0..10).for_each(|_| stage.frame());
        };
        let play_for = |stage: &mut Stage, ms: u64| {
            let started = Instant::now();
            while started.elapsed() < Duration::from_millis(ms) {
                stage.frame();
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        for bf in ["0", "3"] {
            // 6s audio (0..6s, 880 Hz beep only around 0.95..1.05s), 4s video delayed by 1.5s (1.5..5.5s).
            let Some(late_video) = make(
                &format!("late-{bf}/1.mp4"),
                &[
                    "-f", "lavfi", "-i", "sine=r=48000:d=6:frequency=880,volume=0:enable='not(between(t,0.95,1.05))'",
                    "-itsoffset", "1.5", "-f", "lavfi", "-i", &numbers,
                    "-map", "1:v", "-map", "0:a", "-fps_mode", "passthrough",
                    "-c:v", "libx264", "-bf", bf, "-c:a", "aac",
                ],
            ) else {
                return;
            };
            // 7s audio (0..7s), 4s video (0..4s).
            let Some(long_sound) = make(
                &format!("tail-{bf}/1.mp4"),
                &[
                    "-f", "lavfi", "-i", "sine=f=440:r=48000:d=7",
                    "-f", "lavfi", "-i", &numbers,
                    "-map", "1:v", "-map", "0:a",
                    "-c:v", "libx264", "-bf", bf, "-c:a", "aac",
                ],
            ) else {
                return;
            };

            // Front audio-only intro: Ctrl+G 0.2 and normal seek(0.2) -> [ stays at 0.2s, M4A is ~5.8s.
            let mut stage = Stage::new(Films::around(&late_video).unwrap().0, 0, &quiet(), no_tools());
            stage.until(is_playing);
            stage.press(VK_SPACE);
            let seen = |stage: &mut Stage| number_of(&stage.player.playback.picture().unwrap().data, 4);
            jump(&mut stage, "0.2");
            stage.press(VK_OEM_4);
            let start = stage.player.trim_start.unwrap();
            assert!((start - 0.2).abs() < 0.05, "bf={bf} late video start was {start}");
            let (m4a, dur) = cut_m4a_duration(&late_video, start);
            assert!((dur - 5.8).abs() < 0.12 && pcm_peak(&m4a) > 1000, "bf={bf} late video M4A duration was {dur}");

            stage.player.playback.seek(0.2);
            stage.until(|p| !p.playback.is_waiting());
            (0..10).for_each(|_| stage.frame());
            stage.press(VK_OEM_4);
            let sought = stage.player.trim_start.unwrap();
            assert!((sought - 0.2).abs() < 0.15, "bf={bf} late video seek start was {sought}");

            // Playing through the intro (resume from 0.2s, Ctrl+G while playing, seek while playing) keeps advancing from 0.2s and preserves the 1s beep.
            jump(&mut stage, "0.2");
            stage.press(VK_SPACE);
            play_for(&mut stage, 300);
            stage.press(VK_OEM_4);
            stage.press(VK_SPACE);
            let resumed = stage.player.trim_start.unwrap();
            assert!((0.35..0.85).contains(&resumed), "bf={bf} resumed intro start was {resumed}");
            let (m4a, dur) = cut_m4a_duration(&late_video, resumed);
            assert!((dur - (6.0 - resumed)).abs() < 0.15 && pcm_peak(&m4a) > 1000, "bf={bf} resumed dur={dur}");

            stage.press(VK_SPACE);
            stage.press_ctrl(VK_G);
            stage.write("0.2");
            stage.press(VK_RETURN);
            play_for(&mut stage, 300);
            // Pausing after playing forward from a Ctrl+G jump must keep the advanced position (not snap back to 0.2s).
            stage.press(VK_SPACE);
            stage.press(VK_OEM_4);
            let jumped_then_paused = stage.player.trim_start.unwrap();
            assert!((0.35..0.85).contains(&jumped_then_paused), "bf={bf} playing Ctrl+G then pause start was {jumped_then_paused}");
            let (m4a, dur) = cut_m4a_duration(&late_video, jumped_then_paused);
            assert!((dur - (6.0 - jumped_then_paused)).abs() < 0.15 && pcm_peak(&m4a) > 1000, "bf={bf} playing Ctrl+G pause dur={dur}");

            stage.press(VK_SPACE);
            stage.press_ctrl(VK_G);
            stage.write("0.2");
            stage.press(VK_RETURN);
            play_for(&mut stage, 300);
            stage.press(VK_OEM_4);
            let jumped_playing = stage.player.trim_start.unwrap();
            assert!((0.35..0.85).contains(&jumped_playing), "bf={bf} playing Ctrl+G start was {jumped_playing}");
            let (m4a, dur) = cut_m4a_duration(&late_video, jumped_playing);
            assert!((dur - (6.0 - jumped_playing)).abs() < 0.15 && pcm_peak(&m4a) > 1000, "bf={bf} playing Ctrl+G dur={dur}");

            stage.player.playback.seek(0.2);
            play_for(&mut stage, 300);
            stage.press(VK_OEM_4);
            stage.press(VK_SPACE);
            let sought_playing = stage.player.trim_start.unwrap();
            assert!((0.35..0.85).contains(&sought_playing), "bf={bf} playing seek start was {sought_playing}");
            let (m4a, dur) = cut_m4a_duration(&late_video, sought_playing);
            assert!((dur - (6.0 - sought_playing)).abs() < 0.15 && pcm_peak(&m4a) > 1000, "bf={bf} playing seek dur={dur}");

            // Full 6s playback from 0.0 finishes near 6.0s (not delayed by +1.5s to 7.5s) and advances audio in real time.
            if bf == "0" {
                let mut full = Stage::new(Films::around(&late_video).unwrap().0, 0, &quiet(), no_tools());
                full.until(is_playing);
                let started = Instant::now();
                let start_t = full.time();
                while !full.player.playback.is_over() && started.elapsed() < Duration::from_secs(9) {
                    full.frame();
                    std::thread::sleep(Duration::from_millis(15));
                }
                let elapsed = started.elapsed().as_secs_f64() + start_t;
                assert!(full.player.playback.is_over() && (5.6..6.7).contains(&elapsed), "6s delayed-video playback took {elapsed:.3}s");
                drop(full);
            }
            // When delayed video outlasts shorter audio (4s audio + 0.5..4.5s video), continuous playback plays through frame 119 (~4.5s).
            if bf == "3" {
                let Some(video_longer) = make(
                    "longer-video/1.mp4",
                    &[
                        "-f", "lavfi", "-i", "sine=f=440:r=48000:d=4",
                        "-itsoffset", "0.5", "-f", "lavfi", "-i", &numbers,
                        "-map", "1:v", "-map", "0:a", "-fps_mode", "passthrough",
                        "-c:v", "libx264", "-bf", "3", "-c:a", "aac",
                    ],
                ) else {
                    return;
                };
                let mut full = Stage::new(Films::around(&video_longer).unwrap().0, 0, &quiet(), no_tools());
                full.until(is_playing);
                let started = Instant::now();
                let start_t = full.time();
                while !full.player.playback.is_over() && started.elapsed() < Duration::from_secs(8) {
                    full.frame();
                    std::thread::sleep(Duration::from_millis(15));
                }
                let elapsed = started.elapsed().as_secs_f64() + start_t;
                let last_frame = number_of(&full.player.playback.picture().unwrap().data, 4);
                assert!(full.player.playback.is_over() && (4.2..5.2).contains(&elapsed) && last_frame == 119, "video-longer ended at {elapsed:.3}s frame {last_frame}");
                drop(full);
            }

            // Once pictures begin (1.5..5.5s), both displayed frame and exact cut match at 2.5s (30), +1 (31), +2 (32), 3.5s (60), and normal seek(2.5).
            jump(&mut stage, "2.5");
            stage.press(VK_OEM_4);
            let at_25 = stage.player.trim_start.unwrap();
            assert_eq!((seen(&mut stage), first_of_cut(&tool, &late_video, at_25)), (30, 30), "bf={bf} late 2.5");
            for expected in [31, 32] {
                stage.press_ctrl(VK_RIGHT);
                stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
                (0..10).for_each(|_| stage.frame());
                stage.press(VK_OEM_4);
                let mark = stage.player.trim_start.unwrap();
                assert_eq!((seen(&mut stage), first_of_cut(&tool, &late_video, mark)), (expected, expected), "bf={bf} late step {expected}");
            }
            jump(&mut stage, "3.5");
            stage.press(VK_OEM_4);
            let at_35 = stage.player.trim_start.unwrap();
            assert_eq!((seen(&mut stage), first_of_cut(&tool, &late_video, at_35)), (60, 60), "bf={bf} late 3.5");

            stage.player.playback.seek(2.5);
            stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
            (0..10).for_each(|_| stage.frame());
            stage.press(VK_OEM_4);
            let sought_25 = stage.player.trim_start.unwrap();
            assert_eq!((seen(&mut stage), first_of_cut(&tool, &late_video, sought_25)), (30, 30), "bf={bf} late seek 2.5");
            drop(stage);

            // One-frame delayed video (-itsoffset 0.033333): displayed frame and exact cut both match 74, 75, 76.
            let Some(one_frame_late) = make(
                &format!("tiny-late-{bf}/1.mp4"),
                &[
                    "-f", "lavfi", "-i", "sine=f=440:r=48000:d=6",
                    "-itsoffset", "0.033333", "-f", "lavfi", "-i", &numbers,
                    "-map", "1:v", "-map", "0:a", "-fps_mode", "passthrough",
                    "-c:v", "libx264", "-bf", bf, "-c:a", "aac",
                ],
            ) else {
                return;
            };
            let mut stage = Stage::new(Films::around(&one_frame_late).unwrap().0, 0, &quiet(), no_tools());
            stage.until(is_playing);
            stage.press(VK_SPACE);
            jump(&mut stage, "2.5");
            stage.press(VK_OEM_4);
            let at_25 = stage.player.trim_start.unwrap();
            assert_eq!((seen(&mut stage), first_of_cut(&tool, &one_frame_late, at_25)), (74, 74), "bf={bf} 1-frame-late 2.5");
            for expected in [75, 76] {
                stage.press_ctrl(VK_RIGHT);
                stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
                (0..10).for_each(|_| stage.frame());
                stage.press(VK_OEM_4);
                let mark = stage.player.trim_start.unwrap();
                assert_eq!((seen(&mut stage), first_of_cut(&tool, &one_frame_late, mark)), (expected, expected), "bf={bf} 1-frame-late {expected}");
            }
            drop(stage);

            // Trailing audio-only tail: Ctrl+G 6 and normal seek(6.0) -> [ stays at 6.0s, M4A is ~1.0s.
            let mut stage = Stage::new(Films::around(&long_sound).unwrap().0, 0, &quiet(), no_tools());
            stage.until(is_playing);
            stage.press(VK_SPACE);
            jump(&mut stage, "6");
            stage.press(VK_OEM_4);
            let start = stage.player.trim_start.unwrap();
            assert!((start - 6.0).abs() < 0.05, "bf={bf} tail jump start was {start}");
            let (_, dur) = cut_m4a_duration(&long_sound, start);
            assert!((dur - 1.0).abs() < 0.12, "bf={bf} tail M4A duration was {dur}");

            stage.player.playback.seek(6.0);
            stage.until(|p| !p.playback.is_waiting());
            (0..10).for_each(|_| stage.frame());
            stage.press(VK_OEM_4);
            let sought = stage.player.trim_start.unwrap();
            assert!((sought - 6.0).abs() < 0.15, "bf={bf} tail seek start was {sought}");

            // Inside the video range, [ still snaps to the displayed frame (frame 30 = 1.0s).
            jump(&mut stage, "1.0");
            stage.press(VK_OEM_4);
            let inside = stage.player.trim_start.unwrap();
            assert!((inside - 1.0).abs() < 0.001 && first_of_cut(&tool, &long_sound, inside) == 30, "bf={bf} inside={inside}");
            drop(stage);
        }
        end();
    }

    /// Only with ffmpeg on this computer. Such a file does not say where its pictures are.
    #[test]
    fn little_steps_say_when_they_only_go_by_time() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("by-time");
        let film = dir.write("모음/1.mkv", b"");
        let Some(film) = made_with(&tool, &dir.write("tiny.mp4", TINY), &["-r", "25", "-c:v", "libx264", "-c:a", "aac", "-y"], &film) else { return };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        stage.press(VK_SPACE);
        stage.player.playback.seek(1.0);
        stage.until(|p| !p.playback.is_waiting());
        // What Windows says until somebody has read the file may be something else.
        while !stage.player.playback.is_studied() {
            stage.player.playback.study();
            stage.frame();
        }
        for (key, note) in [(VK_RIGHT, "0:01.040 (+0.04초)"), (VK_LEFT, "0:01.000 (-0.04초)")] {
            stage.press_ctrl(key);
            assert_eq!(stage.note(), note);
        }
        drop(stage);
        end();
    }

    #[test]
    fn a_song_goes_by_a_tenth_of_a_second() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("by-tenth");
        let mut stage = Stage::sized((480.0, 156.0), Films::around(&dir.write("노래.wav", tone(3))).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        // It goes on, unlike a film.
        stage.press_ctrl(VK_RIGHT);
        assert!(!stage.player.playback.is_paused() && stage.note().ends_with("(+0.1초)"), "{}", stage.note());
        stage.press(VK_SPACE);
        stage.player.playback.seek(1.0);
        stage.until(|p| !p.playback.is_waiting());
        for (key, times, time, note) in [(VK_RIGHT, 4, 1.4, "0:01.4 (+0.1초)"), (VK_LEFT, 1, 1.3, "0:01.3 (-0.1초)")] {
            (0..times).for_each(|_| stage.press_ctrl(key));
            assert!((stage.time() - time).abs() < 1e-6, "{}", stage.time());
            assert_eq!(stage.note(), note);
        }
        stage.press(VK_OEM_4);
        assert!((stage.player.trim_start.unwrap() - 1.3).abs() < 1e-6);
        drop(stage);
        end();
    }

    /// Where one of the tools for cutting is, which are all as wide as their signs in a window like these.
    fn tool_at(stage: &Stage, size: (f32, f32), command: u32) -> (f32, f32) {
        let entries = stage.player.edit_entries();
        let groups = entries.groups();
        let mut x = (size.0 - 32.0 * entries.len as f32 - 8.0 - 11.0 * (groups.len() - 1) as f32) / 2.0 + 4.0;
        let foot = if stage.player.is_song() { Deck::FOOT } else { 22.0 + 44.0 };
        for group in groups {
            for tool in group {
                if tool.command == command {
                    return (x + 16.0, size.1 - foot - 6.0 - 20.0);
                }
                x += 32.0;
            }
            x += 11.0;
        }
        panic!("there is no tool {command}");
    }

    /// Whoever does not know the keys finds all of it with the right button, also in the window of a song.
    #[test]
    fn the_menu_is_short_and_nothing_is_lost() {
        if !ready() {
            return;
        }
        let dir = Folder::new("short-menu");
        let film = dir.write("1.mp4", crate::filminfo::tests::with_chapters(&CHAPTERS));
        dir.write("1.srt", "1\n00:00:00,000 --> 00:00:03,000\n안녕\n");
        let mut all = vec![(film.clone(), (700.0, 500.0)), (film, (640.0, 470.0))];
        if media::has_speakers() {
            let song = dir.write("노래/노래.wav", tone(3));
            dir.write("노래/노래.srt", "1\n00:00:00,000 --> 00:00:03,000\n가사\n");
            all.extend([(480.0, 156.0), (380.0, 148.0), (1040.0, 700.0)].map(|size| (song.clone(), size)));
        }
        for (path, size) in all {
            for style in [&crate::style::UiStyle::DEFAULT, &crate::style::UiStyle::CLASSIC] {
                let mut stage = Stage::sized(size, Films::around(&path).unwrap().0, 0, &quiet(), no_tools());
                stage.state.style = style;
                stage.until(|p| is_playing(p) && p.playback.is_studied() && !p.captions.choices().is_empty());
                stage.press(VK_SPACE);
                let is_song = stage.player.is_song();
                // All that there can ever be.
                stage.player.trim_start = Some(1.0);
                stage.player.captions.delay = 0.5;
                let menu = menu_of(&mut stage);
                let rows = menu.rows();
                let expected = match is_song {
                    false => vec![command::GO, command::CAPTIONS, command::CAPTURE, command::EDIT_TOOLS, command::CROP, command::CONVERT, command::OPEN_WITH, command::VIEW, command::FACTS, command::SETTINGS],
                    true => vec![command::GO, command::CAPTIONS, command::EDIT_TOOLS, command::CONVERT, command::OPEN_WITH, command::FACTS, command::SETTINGS],
                };
                // With another audio track, there is one more.
                assert!(rows == expected && rows.len() <= 10, "{size:?} {rows:?}");
                assert_eq!(menu.rows_of(command::OPEN_WITH), [command::HELP, command::ELSEWHERE, command::REVEAL]);
                let captions = [command::SUBTITLES, command::TRACK, command::LATER, command::SOONER, command::IN_TIME, command::SUBTITLE_BOX, command::OPEN];
                assert_eq!(menu.rows_of(command::CAPTIONS), captions);
                assert_eq!(menu.rows_of(command::GO)[..3], [command::GO_TIME, command::FRAME_BACK, command::FRAME_NEXT]);
                assert_eq!(menu.rows_of(command::GO).contains(&(command::CHAPTER + 2)), !is_song);
                if !is_song {
                    assert_eq!(menu.rows_of(command::CAPTURE), [command::COPY, command::SAVE, command::KEEP]);
                    assert_eq!(menu.rows_of(command::VIEW), [command::REPEAT, command::NEAR, command::PIN]);
                }
                // These are among the tools for cutting, and the last one only belongs to a pin.
                assert!(![command::MARK_START, command::MARK_END, command::CLEAR_TRIM, command::AROUND_CHAPTER].iter().any(|id| menu.has(*id)));

                // With the keyboard, from the top: to the last item, and to one of the next step.
                let choose = |stage: &mut Stage, keys: &[VIRTUAL_KEY]| {
                    (stage.state.input.mouse, stage.state.input.right) = ((60.0, 80.0), true);
                    stage.frame();
                    keys.iter().for_each(|key| stage.press(*key));
                };
                choose(&mut stage, &[VK_UP, VK_RETURN]);
                assert_eq!(stage.left.take(), Some(Leave::Settings), "{size:?}");
                choose(&mut stage, &[VK_DOWN, VK_DOWN, VK_RIGHT, VK_UP, VK_UP, VK_RETURN]);
                assert!(stage.player.config.subtitle_background && stage.player.menu.is_none());
                choose(&mut stage, &[VK_DOWN, VK_RIGHT, VK_LEFT, VK_ESCAPE]);
                assert!(stage.player.menu.is_none() && stage.left.is_none());

                // All of the question for a time lies inside the window as well.
                stage.player.playback.seek(1.5);
                choose(&mut stage, &[VK_DOWN, VK_RIGHT, VK_RETURN]);
                assert!(stage.player.jump.is_some());
                (0..30).for_each(|_| stage.frame());
                let wide = 350.0_f32.min(size.0 - 24.0);
                let (right, top) = ((size.0 + wide) / 2.0, (size.1 - 114.0) / 2.0);
                assert!(top >= 12.0);
                stage.write("1");
                stage.click(right - 40.0, top + 12.0 + 28.0 + 17.0);
                assert!(stage.player.jump.is_none() && stage.time() == 1.5, "{size:?}");
            }
        }
        // What is still packed has the same.
        dir.write("모음/1.mp4", TINY);
        let mut stage = Stage::new(packed(&dir, "모음"), 0, &quiet(), no_tools());
        stage.until(is_playing);
        let menu = menu_of(&mut stage);
        assert_eq!([command::GO_TIME, command::CONVERT, command::EDIT_TOOLS].map(|id| menu.has(id)), [true; 3]);
        drop(stage);
        end();
    }

    /// A menu would close after every click.
    #[test]
    fn a_part_can_be_marked_with_the_mouse() {
        if !ready() {
            return;
        }
        let dir = Folder::new("edit-tools");
        let mut all = vec![(dir.write("모음/1.mp4", TINY), (700.0, 500.0))];
        if media::has_speakers() {
            let song = dir.write("노래/노래.wav", tone(3));
            all.extend([(480.0, 202.0), (400.0, 400.0)].map(|size| (song.clone(), size)));
        }
        let launched = Arc::<Mutex<Vec<ConvertLaunch>>>::default();
        for (path, size) in all {
            let own = launched.clone();
            let tools = Tools { convert: Arc::new(move |launch, _| own.lock().unwrap().push(launch)), ..no_tools() };
            let mut stage = Stage::sized(size, Films::around(&path).unwrap().0, 0, &quiet(), tools);
            stage.until(is_playing);
            stage.press(VK_SPACE);
            let is_song = stage.player.is_song();
            send(&mut stage, command::EDIT_TOOLS);
            (0..30).for_each(|_| stage.frame());
            let click = |stage: &mut Stage, command: u32| {
                let (x, y) = tool_at(stage, size, command);
                stage.click(x, y);
                assert!(stage.player.edits && stage.player.menu.is_none() && stage.state.set_fullscreen.is_none());
            };
            stage.player.playback.seek(0.5);
            click(&mut stage, command::MARK_START);
            assert_eq!((stage.toast(), stage.player.trim_start), ("시작 0:00.5", Some(0.5)), "{size:?}");
            // One click after the other, each of which counts.
            for _ in 0..3 {
                click(&mut stage, command::FRAME_NEXT);
            }
            let forward = stage.time();
            assert!((forward - 0.8).abs() < 0.02, "{size:?} {forward}");
            click(&mut stage, command::FRAME_BACK);
            assert!((stage.time() - 0.7).abs() < 0.02, "{size:?} {}", stage.time());
            stage.player.playback.seek(1.5);
            click(&mut stage, command::MARK_END);
            assert_eq!((stage.toast(), stage.player.trim_end), ("끝 0:01.5", Some(1.5)), "{size:?}");
            click(&mut stage, command::CONVERT);
            for action in std::mem::take(&mut stage.state.later) {
                action(Default::default());
            }
            let launch = launched.lock().unwrap().pop().unwrap();
            assert_eq!((launch.is_music, launch.start, launch.end), (is_song, Some(0.5), Some(1.5)));
            click(&mut stage, command::CLEAR_TRIM);
            assert!(!stage.player.is_marked());
            // Nothing is left to clear, and a click there does not reach what lies below.
            let said = stage.toast().to_string();
            click(&mut stage, command::CLEAR_TRIM);
            assert_eq!(stage.toast(), said);
            assert_eq!(stage.player.edit_entries().all().iter().any(|tool| tool.command == command::CROP), !is_song);
            if !is_song {
                click(&mut stage, command::CROP);
                assert!(stage.player.is_cropping());
                stage.press(VK_ESCAPE);
                assert!(!stage.player.is_cropping());
            }
            assert!(stage.player.playback.is_paused());
        }
        end();
    }

    /// Whoever cuts a film must not have to look for the tools again and again.
    #[test]
    fn the_tools_for_cutting_stay_while_others_go_away() {
        if !ready() {
            return;
        }
        let dir = Folder::new("edit-near");
        let film = dir.write("1.mp4", TINY);
        dir.write("2.mp4", TINY);
        for (when, style) in [(Controls::Near, &crate::style::UiStyle::DEFAULT), (Controls::Near, &crate::style::UiStyle::CLASSIC), (Controls::Moving, &crate::style::UiStyle::CLASSIC), (Controls::Always, &crate::style::UiStyle::DEFAULT)] {
            let config = Config { video_controls: when, controls_time: 1, ..quiet() };
            let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &config, no_tools());
            stage.state.style = style;
            stage.until(is_playing);
            stage.press(VK_SPACE);
            // Far away from either edge, and for longer than the tools stay.
            stage.state.input.mouse = (350.0, 200.0);
            let rest = |stage: &mut Stage| {
                let until = Instant::now() + Duration::from_millis(1100);
                while Instant::now() < until {
                    stage.frame();
                }
            };
            rest(&mut stage);
            let is_always = when == Controls::Always;
            assert_eq!((stage.player.watch.out.head, stage.player.watch.out.foot), (is_always, is_always), "{when:?}");
            let high = {
                let ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
                stage.player.film_area(&ui).h
            };
            send(&mut stage, command::EDIT_TOOLS);
            rest(&mut stage);
            assert_eq!((stage.player.watch.out.head, stage.player.watch.out.foot), (is_always, true), "{when:?}");
            // They still do something there, and the line that shows the marks is there as well.
            let (x, y) = tool_at(&stage, (700.0, 500.0), command::MARK_START);
            stage.player.playback.seek(1.0);
            stage.click(x, y);
            assert!(stage.player.trim_start == Some(1.0) && stage.player.bar.is_some(), "{when:?}");
            // They do not cover a film that always makes room for them.
            let ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            assert_eq!(high - stage.player.film_area(&ui).h, if is_always { EDIT } else { 0.0 });
            // The next film has them too, until nobody wants them any more.
            stage.state.input.mouse = (350.0, 200.0);
            stage.press(VK_NEXT);
            stage.until(is_playing);
            rest(&mut stage);
            assert!(stage.player.edits && stage.player.watch.out.foot);
            send(&mut stage, command::EDIT_TOOLS);
            rest(&mut stage);
            assert_eq!(stage.player.watch.out.foot, is_always, "{when:?}");
        }
        end();
    }

    /// The window of a song grows for them, and goes without as long as it is too low.
    #[test]
    fn the_window_of_a_song_makes_room_for_the_tools_for_cutting() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("edit-song");
        let song = dir.write("노래.wav", tone(3));
        let view = |size: (f32, f32)| Rect::new(0.0, 0.0, size.0, size.1);
        for (size, has_room) in [((480.0, 156.0), false), ((480.0, 202.0), true), ((380.0, 202.0), true)] {
            let mut stage = Stage::sized(size, Films::around(&song).unwrap().0, 0, &quiet(), no_tools());
            stage.until(is_playing);
            assert_eq!((stage.state.stretch, stage.player.edit_height(view(size))), (None, 0.0));
            send(&mut stage, command::EDIT_TOOLS);
            stage.frame();
            assert_eq!(stage.state.stretch, Some((480.0, 202.0)));
            assert_eq!(stage.player.edit_height(view(size)) > 0.0, has_room, "{size:?}");
            // Its name and the time still have their two lines.
            let (head, foot) = stage.player.edges(view(size));
            assert!(size.1 - head - foot >= Deck::LINES.0 + Deck::LINES.1, "{size:?}");
            send(&mut stage, command::EDIT_TOOLS);
            stage.frame();
            assert_eq!(stage.state.stretch, None);
        }
        end();
    }

    /// A tenth of a second is enough wherever it lies, although 0.3 - 0.2 is a little less than that.
    #[test]
    fn a_marked_part_has_at_least_a_tenth_of_a_second() {
        if !ready() {
            return;
        }
        let dir = Folder::new("shortest");
        let mut stage = Stage::new(Films::around(&dir.write("1.mp4", TINY)).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        stage.press(VK_SPACE);
        for (start, end, is_long_enough) in [(0.1, 0.2, true), (0.2, 0.3, true), (1.0, 1.05, false)] {
            stage.press(VK_OEM_5);
            mark_at(&mut stage, start, VK_OEM_4);
            mark_at(&mut stage, end, VK_OEM_6);
            let (_, first, last) = marked(&stage);
            assert_eq!((first, last), (is_long_enough.then_some(start), Some(end)), "{start} {end}");
            // The other way around, the end goes away instead.
            stage.press(VK_OEM_5);
            mark_at(&mut stage, end, VK_OEM_6);
            mark_at(&mut stage, start, VK_OEM_4);
            let (_, first, last) = marked(&stage);
            assert_eq!((first, last), (Some(start), is_long_enough.then_some(end)), "{start} {end}");
        }
        drop(stage);
        end();
    }

    /// Where the picture is while somebody chooses a part of it.
    fn cropped_picture(stage: &mut Stage) -> Rect {
        let (w, h) = stage.player.playback.picture_size().unwrap();
        let ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
        let area = stage.player.film_area(&ui);
        let zoom = (area.w / w as f32).min(area.h / h as f32);
        area.center(w as f32 * zoom, h as f32 * zoom)
    }

    fn pull(stage: &mut Stage, from: (f32, f32), to: (f32, f32)) {
        stage.state.input.mouse = from;
        stage.frame();
        (stage.state.input.down, stage.state.input.pressed) = (true, true);
        stage.frame();
        stage.state.input.mouse = to;
        stage.frame();
        (stage.state.input.down, stage.state.input.released) = (false, true);
        stage.frame();
    }

    /// Pulls at something, first as far as a hand trembles and then further. Says whether the window comes along.
    #[track_caller]
    fn moves_window(stage: &mut Stage, from: (f32, f32)) -> bool {
        pull(stage, from, (from.0 + 5.0, from.1 - 5.0));
        assert!(!std::mem::take(&mut stage.state.move_window), "a click at {from:?}");
        pull(stage, from, (from.0 + 40.0, from.1 + 6.0));
        std::mem::take(&mut stage.state.move_window)
    }

    #[test]
    fn a_film_moves_its_window_where_nothing_else_can_be_pulled() {
        if !ready() {
            return;
        }
        let dir = Folder::new("film-pull");
        let film = dir.write("1.mp4", TINY);
        // The controls stay where they are.
        let config = Config { video_controls: Controls::Always, ..quiet() };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &config, no_tools());
        stage.until(is_playing);
        let (size, empty) = ((700.0, 500.0), (150.0, 150.0));
        assert!(moves_window(&mut stage, empty));
        // Neither a double click nor a full screen has anything to do with that.
        stage.state.input.double = true;
        pull(&mut stage, empty, empty);
        assert!(!stage.state.move_window);
        stage.state.set_fullscreen = None;
        stage.state.fullscreen = true;
        assert!(!moves_window(&mut stage, empty));
        stage.state.fullscreen = false;

        // The line goes to another place in the film, and the tools are tools, also between two of them.
        stage.frame();
        let bar = stage.player.bar.unwrap();
        assert!(!moves_window(&mut stage, (bar.cx(), bar.cy())));
        send(&mut stage, command::EDIT_TOOLS);
        stage.frame();
        let (x, y) = tool_at(&stage, size, command::MARK_START);
        for x in [x, x - 16.0 - 5.0] {
            assert!(!moves_window(&mut stage, (x, y)), "{x}");
        }
        send(&mut stage, command::EDIT_TOOLS);

        // What is known about the film lies beside it.
        stage.player.info.level = factsview::Level::Full;
        for _ in 0..60 {
            stage.frame();
        }
        let aside = stage.state.aside;
        assert!(aside > 40.0 && !moves_window(&mut stage, (size.0 - aside + 20.0, 250.0)));
        stage.player.info.level = factsview::Level::Off;
        for _ in 0..60 {
            stage.frame();
        }

        // Menus and questions come first. Pressing beside them only makes them go away, however far the mouse goes then.
        stage.player.menu = Some(menu_of(&mut stage));
        pull(&mut stage, (600.0, 400.0), (540.0, 380.0));
        assert!(!stage.state.move_window);
        stage.player.menu = None;
        stage.press_ctrl(VK_G);
        assert!(stage.player.jump.is_some());
        pull(&mut stage, empty, (210.0, 170.0));
        assert!(!stage.state.move_window);
        stage.player.jump = None;
        // Whoever chooses a part of the pictures pulls at that.
        send(&mut stage, command::CROP);
        assert!(stage.player.is_cropping() && !moves_window(&mut stage, empty));
        stage.press(VK_ESCAPE);
        stage.frame();
        assert!(!stage.player.is_cropping() && moves_window(&mut stage, empty));
        drop(stage);
        end();
    }

    /// There is not much of it that could be taken, so that all of it between the bar and the tools counts.
    #[test]
    fn a_song_moves_its_little_window() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("song-pull");
        let song = dir.write("노래.wav", tone(3));
        let size = (480.0, 156.0);
        let mut stage = Stage::sized(size, Films::around(&song).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        for y in [Deck::HEAD + 2.0, 60.0, size.1 - Deck::FOOT - 2.0] {
            assert!(moves_window(&mut stage, (200.0, y)), "{y}");
        }
        assert!(!stage.player.playback.is_paused() && stage.state.set_fullscreen.is_none());
        // The bar belongs to Windows, and below the song there are its line and its tools.
        let bar = stage.player.bar.unwrap();
        for place in [(200.0, Deck::HEAD - 4.0), (bar.cx(), bar.cy()), (size.0 - 3.0, size.1 - 4.0)] {
            assert!(!moves_window(&mut stage, place), "{place:?}");
        }
        drop(stage);
        end();
    }
    #[test]
    fn a_part_of_the_pictures_can_be_chosen() {
        if !ready() {
            return;
        }
        let dir = Folder::new("film-crop");
        let film = dir.write("모음/1.mp4", TINY);
        let launched = Arc::<Mutex<Vec<ConvertLaunch>>>::default();
        let own = launched.clone();
        let tools = Tools { convert: Arc::new(move |launch, _| own.lock().unwrap().push(launch)), ..no_tools() };
        let take = |stage: &mut Stage| {
            for action in std::mem::take(&mut stage.state.later) {
                action(Default::default());
            }
            std::mem::take(&mut *launched.lock().unwrap())
        };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), tools.clone());
        stage.until(is_playing);
        assert!(menu_of(&mut stage).has(command::CROP));
        let whole = stage.player.playback.picture_size().unwrap();
        send(&mut stage, command::CROP);
        assert!(stage.player.is_cropping() && stage.player.playback.is_paused());
        // It takes a moment until it stands still.
        for _ in 0..20 {
            stage.frame();
        }
        // Everything that somebody does belongs to that now.
        let (time, volume) = (stage.time(), stage.player.volume);
        stage.state.input.wheel = 1.0;
        (stage.state.input.right, stage.state.input.forward) = (true, true);
        for key in [VK_SPACE, VK_C, VK_RIGHT, VK_F, VK_OEM_4] {
            stage.press(key);
        }
        assert!(stage.player.is_cropping() && stage.player.menu.is_none() && stage.player.playback.is_paused());
        assert_eq!((stage.time(), stage.player.volume, stage.player.trim_start, stage.state.set_fullscreen), (time, volume, None, None));
        // Esc ends nothing else than that.
        stage.press(VK_ESCAPE);
        assert!(!stage.player.is_cropping() && stage.left.is_none() && take(&mut stage).is_empty());

        // From the upper left corner of the selection to the middle of the picture.
        mark_at(&mut stage, 0.5, VK_OEM_4);
        {
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.start_crop(&mut ui);
        }
        stage.frame();
        let picture = cropped_picture(&mut stage);
        let at = |x: f32, y: f32| (picture.x + picture.w * x, picture.y + picture.h * y);
        let first = stage.player.crop.as_ref().unwrap().rect();
        pull(&mut stage, at(first.left, first.top), at(0.5, 0.5));
        stage.press(VK_RETURN);
        assert!(!stage.player.is_cropping() && stage.left.is_none());
        let done = take(&mut stage);
        let [ConvertLaunch { crop: Some(FilmCrop { rect, shown }), start, end: last, is_music, .. }] = done.as_slice() else { panic!("{done:?}") };
        assert_eq!((*shown, *start, *last, *is_music), (whole, stage.player.trim_start, None, false));
        assert!(start.is_some() && (rect.left - 0.5).abs() < 0.02 && (rect.top - 0.5).abs() < 0.02, "{rect:?}");
        assert_eq!((rect.right, rect.bottom), (first.right, first.bottom));

        // All of it is no part.
        send(&mut stage, command::CROP);
        stage.frame();
        pull(&mut stage, at(first.left, first.top), at(-0.5, -0.5));
        pull(&mut stage, at(first.right, first.bottom), at(1.5, 1.5));
        stage.press(VK_RETURN);
        let done = take(&mut stage);
        assert!(matches!(done.as_slice(), [ConvertLaunch { crop: None, .. }]), "{done:?}");
        // The other way to convert it knows nothing of a part.
        send(&mut stage, command::CONVERT);
        assert_eq!(take(&mut stage)[0].crop, None);

        // Another film has another picture.
        send(&mut stage, command::CROP);
        stage.frame();
        {
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.open_at(&mut ui, 0);
        }
        assert!(!stage.player.is_cropping());
        stage.until(is_playing);
        drop(stage);

        // There is nothing to be seen of a song, and hardly any room in a low window.
        let song = dir.write("노래/1.wav", tone(2));
        let mut stage = Stage::new(Films::around(&song).unwrap().0, 0, &quiet(), tools.clone());
        stage.until(is_playing);
        assert!(!menu_of(&mut stage).has(command::CROP));
        send(&mut stage, command::CROP);
        assert!(!stage.player.is_cropping() && stage.toast().contains("자를 화면이 없습니다"));
        drop(stage);
        let mut stage = Stage::sized((300.0, 200.0), Films::around(&film).unwrap().0, 0, &quiet(), tools);
        stage.until(is_playing);
        send(&mut stage, command::CROP);
        stage.frame();
        assert!(stage.player.is_cropping());
        stage.press(VK_ESCAPE);
        drop(stage);
        end();
    }

    #[test]
    fn a_film_is_cropped_in_all_of_the_window() {
        if !ready() {
            return;
        }
        let dir = Folder::new("film-crop-facts");
        let mut stage = Stage::new(Films::around(&dir.write("1.mp4", TINY)).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        stage.player.info.level = factsview::Level::Full;
        (0..60).for_each(|_| stage.frame());
        assert_eq!(stage.state.aside, 300.0);
        send(&mut stage, command::CROP);
        for _ in 0..20 {
            stage.frame();
            assert!(stage.player.is_cropping() && stage.state.aside == 0.0, "{}", stage.state.aside);
        }
        // The wheel over there is not meant for what cannot be seen, and the column comes back as it was.
        assert_eq!(stage.player.info.level, factsview::Level::Full);
        stage.press(VK_ESCAPE);
        stage.frame();
        assert!(!stage.player.is_cropping() && stage.left.is_none());
        assert_eq!((stage.player.info.level, stage.state.aside), (factsview::Level::Full, 300.0));
        drop(stage);
        end();
    }
    /// Windows shows a film of a phone upright, just as ffmpeg makes it: what somebody chooses here is what they get.
    #[test]
    fn films_that_lie_on_their_side_are_cropped_as_they_are_seen() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("film-crop-turned");
        let phone = crate::encode::tests::four_colors(&tool, &dir);
        let (films, at) = Films::around(&phone).unwrap();
        let mut stage = Stage::new(films, at, &quiet(), no_tools());
        // It is already known when somebody can choose something for the first time.
        stage.until(Player::can_crop);
        let (w, h) = stage.player.playback.picture_size().unwrap();
        assert!(is_same_shape((w, h), (120, 240)), "{w}×{h}");
        send(&mut stage, command::CROP);
        stage.until(|player| player.playback.is_studied() && !player.playback.is_waiting() && player.playback.picture().is_some());
        assert_eq!(stage.player.shown_size(), Some((120, 240)));
        let pixels = stage.player.playback.picture().unwrap();
        let color = |x: f32, y: f32| {
            let at = ((pixels.height as f32 * y) as usize * pixels.width as usize + (pixels.width as f32 * x) as usize) * 4;
            // Blue comes first.
            let [b, g, r] = [0, 1, 2].map(|i| pixels.data[at + i] > 128);
            (r, g, b)
        };
        assert_eq!([color(0.25, 0.25), color(0.75, 0.25), color(0.25, 0.75), color(0.75, 0.75)], [(false, true, false), (true, true, true), (true, false, false), (false, false, true)], "{w}×{h}");
        drop(stage);
        end();
    }

    /// The same goes for one in an archive, which nobody has to extract for that.
    #[test]
    fn a_film_in_a_folder_can_be_converted() {
        if !ready() {
            return;
        }
        let dir = Folder::new("to-convert");
        let film = dir.write("모음/1.mp4", TINY);
        let launched = Arc::<Mutex<Vec<ConvertLaunch>>>::default();
        let own = launched.clone();
        let tools = Tools { convert: Arc::new(move |launch, _| own.lock().unwrap().push(launch)), ..no_tools() };
        let take = |stage: &mut Stage| {
            for action in std::mem::take(&mut stage.state.later) {
                action(Default::default());
            }
            std::mem::take(&mut *launched.lock().unwrap())
        };

        dir.write("노래/1.wav", tone(2));
        let song = dir.0.join("노래/1.wav");
        let secret = dir.pack(&[dir.0.join("모음")], "비밀.zip", Format::Zip, |o| (o.level, o.password) = (Level::Store, Some("key1".into())));
        let cases = [
            (Films::around(&film).unwrap().0, Some(film), false, None),
            (packed(&dir, "모음"), None, false, None),
            (locked_films_in(&secret, Some("key1")), None, false, Some("key1")),
            (Films::around(&song).unwrap().0, Some(song), true, None),
            (packed(&dir, "노래"), None, true, None),
        ];
        for (films, file, is_music, password) in cases {
            let mut stage = Stage::new(films, 0, &quiet(), tools.clone());
            stage.until(is_playing);
            let menu = menu_of(&mut stage);
            assert_eq!([command::CONVERT, command::EDIT_TOOLS].map(|id| menu.has(id)), [true; 2]);
            assert!(stage.player.can_convert());
            send(&mut stage, command::CONVERT);
            assert!(stage.player.playback.is_paused());
            let duration = stage.player.playback.duration();
            let launched = take(&mut stage);
            let [all] = launched.as_slice() else { panic!("{launched:?}") };
            assert_eq!((all.is_music, all.duration, all.start, all.end), (is_music, duration.filter(|d| *d > 1.5), None, None));
            match (&all.source, file) {
                (MediaSource::File(path), Some(file)) => assert_eq!(*path, file),
                (MediaSource::Archive(packed), None) => {
                    let item = packed.archive.items.iter().find(|item| item.index == packed.index).unwrap();
                    assert_eq!((packed.name.as_str(), item.name(), packed.size, packed.password.as_deref()), (if is_music { "1.wav" } else { "1.mp4" }, packed.name.as_str(), item.size, password));
                    // Next to the archive, and with as much memory as the player itself has.
                    assert_eq!((&packed.folder, packed.memory_limit), (&dir.0, quiet().video_room()));
                }
                other => panic!("{other:?}"),
            }
            mark_at(&mut stage, 0.5, VK_OEM_4);
            mark_at(&mut stage, 1.5, VK_OEM_6);
            assert!(stage.player.edit_entries().all().iter().any(|tool| tool.command == command::CLEAR_TRIM && tool.is_enabled));
            // It does not go on because of that if it stands still already.
            send(&mut stage, command::CONVERT);
            assert!(stage.player.playback.is_paused());
            let (_, start, end) = marked(&stage);
            assert!(start.is_some_and(|start| (start - 0.5).abs() < 0.05) && end == Some(1.5), "{start:?} {end:?}");
            assert_eq!(take(&mut stage), [ConvertLaunch { start, end, ..all.clone() }]);
            send(&mut stage, command::CLEAR_TRIM);
            assert_eq!(marked(&stage), (Some("구간 표시를 지웠습니다"), None, None));
        }

        // Without anything to play, there is nothing to convert either.
        let none = Films { entries: Vec::new(), archive: None, is_inside: false, home: None, keep: None };
        let mut stage = Stage::new(none, 0, &quiet(), tools);
        stage.until(|p| p.card().is_some());
        assert!(!stage.player.can_convert());
        send(&mut stage, command::CONVERT);
        assert_eq!(take(&mut stage), []);
        drop(stage);
        end();
    }

    /// Something in an archive that lies in another one goes to where the outer one is, and not to where the inner one has been put for a moment.
    #[test]
    fn what_is_converted_never_goes_to_a_temporary_folder() {
        use crate::place::Inside;
        use crate::session::Session;
        let dir = Folder::new("nested-convert");
        let bundle = |path: &Path| {
            let info = Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
            Bundle { tree: Arc::new(Tree::build(&info)), info, store: Arc::new(Store::files(Vec::new())), password: None, code_page: None, way: Vec::new(), inside: None, book: None }
        };
        let outer = dir.pack(&[dir.write("a.mp4", "x")], "outer.zip", Format::Zip, |_| {});
        let inner = dir.pack(&[dir.write("temp/a.mp4", "x")], "temp/inner.zip", Format::Zip, |_| {});
        let inside = Inside { outer: Rc::new(bundle(&outer)), member: "inner.zip".into(), session: Arc::new(WindowSession::new(Session::new().unwrap())) };
        for (bundle, folder) in [(bundle(&inner), dir.0.join("temp")), (Bundle { inside: Some(Rc::new(inside)), ..bundle(&inner) }, dir.0.clone())] {
            assert_eq!(bundle.media(bundle.info.items[0].index, 1).unwrap().folder(), Some(folder.as_path()));
            let nodes = bundle.tree.videos_below(0);
            assert_eq!(Films::of(&Place::Archive(Rc::new(bundle)), &nodes).home, Some(folder));
        }
    }

    /// The window that converts it is still there when that of the player and of its archive are closed.
    #[test]
    fn an_inner_archive_stays_for_whoever_converts_a_film_in_it() {
        use crate::place::Inside;
        use crate::session::Session;
        let dir = Folder::new("nested-keep");
        let inner = dir.pack(&[dir.write("a.mp4", "x")], "inner.zip", Format::Zip, |_| {});
        let outer = dir.pack(std::slice::from_ref(&inner), "outer.zip", Format::Zip, |_| {});
        let session = Session::new().unwrap();
        let (root, unpacked) = (session.root.clone(), session.root.join("inner.zip"));
        std::fs::copy(&inner, &unpacked).unwrap();
        let bundle = |path: &Path, inside| {
            let info = Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
            Bundle { tree: Arc::new(Tree::build(&info)), info, store: Arc::new(Store::files(Vec::new())), password: None, code_page: None, way: Vec::new(), inside, book: None }
        };
        let inside = Inside { outer: Rc::new(bundle(&outer, None)), member: "inner.zip".into(), session: Arc::new(WindowSession::new(session)) };
        let nested = bundle(&unpacked, Some(Rc::new(inside)));
        let nodes = nested.tree.videos_below(0);
        let films = Films::of(&Place::Archive(Rc::new(nested)), &nodes);

        let launched = Arc::<Mutex<Vec<ConvertLaunch>>>::default();
        let own = launched.clone();
        let tools = Tools { convert: Arc::new(move |launch, _| own.lock().unwrap().push(launch)), ..no_tools() };
        let mut stage = Stage::new(films, 0, &quiet(), tools);
        send(&mut stage, command::CONVERT);
        for action in std::mem::take(&mut stage.state.later) {
            action(Default::default());
        }
        drop(stage);
        // It would be gone by now, because that happens in the background.
        std::thread::sleep(Duration::from_millis(300));
        let launch = launched.lock().unwrap().pop().unwrap();
        assert!(matches!(&launch.source, MediaSource::Archive(packed) if packed.keep.is_some() && packed.archive.path == unpacked) && unpacked.is_file());
        drop(launch);
        let since = Instant::now();
        while root.exists() {
            assert!(since.elapsed() < Duration::from_secs(10), "nobody has tidied up");
            std::thread::sleep(Duration::from_millis(10));
        }
        end();
    }

    /// What the line at the bottom looks like at that time, as red, green and blue.
    fn color_at(stage: &Stage, time: f64, y: f32, side: f32) -> [u8; 3] {
        let part = (time / stage.player.playback.duration().unwrap()) as f32;
        let pixels = stage.canvas.read_pixels().unwrap();
        let x = side + (pixels.width as f32 - side * 2.0) * part;
        let at = (y as usize * pixels.width as usize + x as usize) * 4;
        [pixels.data[at + 2], pixels.data[at + 1], pixels.data[at]]
    }

    #[test]
    fn a_marked_part_can_be_seen() {
        if !ready() {
            return;
        }
        let dir = Folder::new("seen-part");
        let mut all = vec![(dir.write("1.mp4", TINY), (700.0, 500.0))];
        if media::has_speakers() {
            let song = dir.write("노래.wav", tone(3));
            dir.write("노래.srt", "1\n00:00:00,000 --> 00:00:03,000\n가사\n");
            all.extend([(480.0, 156.0), (380.0, 148.0), (1040.0, 700.0)].map(|size| (song.clone(), size)));
        }
        let config = Config { video_controls: Controls::Always, ..quiet() };
        for (path, size) in all {
            let mut stage = Stage::sized(size, Films::around(&path).unwrap().0, 0, &config, no_tools());
            stage.until(is_playing);
            stage.press(VK_SPACE);
            stage.player.playback.seek(0.2);
            stage.until(|p| !p.playback.is_waiting());
            // Just above the line itself. The knob is far away.
            let (y, side) = if stage.player.is_song() { (size.1 - Deck::FOOT + 8.0 - 3.0, 16.0) } else { (size.1 - 10.0 - 3.0, 12.0) };
            let look = |stage: &Stage| [0.7, 1.5, 2.5].map(|time| color_at(stage, time, y, side));
            stage.frame();
            let plain = look(&stage);
            let is_changed = |stage: &Stage| {
                let now = look(stage);
                [0, 1, 2].map(|i| now[i] != plain[i])
            };
            for (start, end, changed) in [(Some(1.0), Some(2.0), [false, true, false]), (Some(1.0), None, [false, true, true]), (None, Some(2.0), [true, true, false]), (None, None, [false; 3])] {
                (stage.player.trim_start, stage.player.trim_end) = (start, end);
                stage.frame();
                assert_eq!(is_changed(&stage), changed, "{path:?} {size:?} {start:?} {end:?}");
            }
            // Whatever stands there, it is drawn.
            for (start, end) in [(Some(0.0), Some(1e9)), (Some(2.9), Some(3.0)), (Some(-1.0), None)] {
                (stage.player.trim_start, stage.player.trim_end) = (start, end);
                stage.frame();
            }
            // All of a menu is there in a low window as well.
            stage.until(|p| !p.is_song() || !p.captions.choices().is_empty());
            let menu = menu_of(&mut stage);
            assert!([command::CONVERT, command::SUBTITLES, command::FACTS, command::SETTINGS].iter().all(|id| menu.has(*id)), "{size:?}");
        }
        end();
    }

    /// Plays it until somebody has found its chapters, and stands still then.
    fn with_chapters(path: &Path, size: (f32, f32), config: &Config) -> Stage {
        let mut stage = Stage::sized(size, Films::around(path).unwrap().0, 0, config, no_tools());
        stage.until(|p| is_playing(p) && p.playback.is_studied());
        stage.press(VK_SPACE);
        stage
    }

    /// Where the line at the bottom is, and how far its ends are from those of the window.
    fn bar_of(stage: &Stage, size: (f32, f32)) -> (f32, f32) {
        if stage.player.is_song() { (size.1 - Deck::FOOT + 8.0, 16.0) } else { (size.1 - 10.0, 12.0) }
    }

    fn x_of(stage: &Stage, time: f64, width: f32, side: f32) -> f32 {
        side + (width - side * 2.0) * (time / stage.player.playback.duration().unwrap()) as f32
    }

    const CHAPTERS: [(f64, &str); 4] = [(0.5, "하나"), (1.5, "하이라이트 2"), (2.5, ""), (99.0, "밖")];

    #[test]
    fn chapters_can_be_seen_and_reached_with_the_mouse() {
        if !ready() {
            return;
        }
        let dir = Folder::new("chapter-pins");
        let film = dir.write("1.mp4", crate::filminfo::tests::with_chapters(&CHAPTERS));
        let config = Config { video_controls: Controls::Always, ..quiet() };
        let size = (700.0, 500.0);
        for style in [&crate::style::UiStyle::DEFAULT, &crate::style::UiStyle::CLASSIC] {
            let mut stage = with_chapters(&film, size, &config);
            stage.state.style = style;
            let (y, side) = bar_of(&stage, size);
            stage.player.playback.seek(0.2);
            stage.until(|p| !p.playback.is_waiting());
            (0..30).for_each(|_| stage.frame());
            // Just above the line itself, where nothing else is. The one behind the end is not there.
            let is_bright = |time: f64| color_at(&stage, time, y - 3.0, side).iter().all(|part| *part > 100);
            assert_eq!([0.5, 1.5, 2.5, 1.0, 2.0, 2.8].map(is_bright), [true, true, true, false, false, false]);

            // Right on it, or a little beside it, that is exactly where it begins.
            for (at, time) in [(1, 1.5), (0, 0.5), (1, 1.5)] {
                let x = x_of(&stage, time, size.0, side);
                stage.click(x + if at == 0 { 3.0 } else { -2.0 }, y);
                assert_eq!((stage.time(), stage.player.pulled), (time, None));
                assert!(stage.note().ends_with(&format!(" · {}", CHAPTERS[at].1)), "{}", stage.note());
            }
            // Between them, it is where the mouse is.
            let x = x_of(&stage, 1.0, size.0, side);
            stage.click(x, y);
            assert!((stage.time() - 1.0).abs() < 0.01, "{}", stage.time());
            // Whoever pulls the film away from a pin is not held back, and passes the others.
            stage.state.input.mouse = (x_of(&stage, 1.5, size.0, side), y);
            stage.frame();
            (stage.state.input.down, stage.state.input.pressed) = (true, true);
            (0..3).for_each(|_| stage.frame());
            assert_eq!(stage.time(), 1.5);
            let x = x_of(&stage, 2.5, size.0, side) - 4.0;
            stage.state.input.mouse = (x, y);
            stage.frame();
            let time = stage.time();
            assert!(time < 2.5 && time > 2.45, "{time}");
            (stage.state.input.down, stage.state.input.released) = (false, true);
            stage.frame();

            // What can be read there.
            let whole = stage.player.playback.duration().unwrap();
            let told = |time: f64, pin: Option<usize>| stage.player.told_at(time, pin, whole, 40);
            assert_eq!([told(0.3, None), told(1.2, None), told(1.48, Some(1)), told(2.9, None)], ["0:00", "0:01 · 하나", "0:01 · 하이라이트 2", "0:02 · 챕터 3"]);

            // The right button asks what to do with it, wherever the film is.
            (stage.state.input.mouse, stage.state.input.right) = ((x_of(&stage, 1.5, size.0, side), y), true);
            stage.frame();
            let menu = stage.player.menu.take().unwrap();
            let shown = [command::AROUND_CHAPTER, command::CHAPTER_BACK, command::CHAPTER_NEXT, command::CHAPTER, command::CHAPTER + 2, command::CHAPTER + 3, command::CONVERT];
            assert_eq!(shown.map(|id| menu.has(id)), [true, true, true, true, true, false, false]);
            assert_eq!(stage.player.meant.as_ref().map(|chapter| chapter.start), Some(1.5));
            // Beside the line, and between the pins, it is the usual menu.
            for at in [(x_of(&stage, 1.5, size.0, side), y - 60.0), (x_of(&stage, 1.0, size.0, side), y)] {
                (stage.state.input.mouse, stage.state.input.right) = (at, true);
                stage.frame();
                let menu = stage.player.menu.take().unwrap();
                assert!(menu.has(command::GO_TIME) && !menu.has(command::AROUND_CHAPTER) && !menu.rows().contains(&command::CHAPTER), "{at:?}");
            }
            drop(stage);
        }
        end();
    }

    #[test]
    fn chapters_can_be_reached_with_the_keyboard_and_the_menu() {
        if !ready() {
            return;
        }
        let dir = Folder::new("chapter-keys");
        let film = dir.write("1.mp4", crate::filminfo::tests::with_chapters(&CHAPTERS));
        dir.write("2.mp4", TINY);
        let mut stage = with_chapters(&film, (700.0, 500.0), &quiet());
        stage.player.playback.seek(0.0);
        for (key, time, said) in [
            (VK_NEXT, 0.5, "0:00 · 하나"),
            (VK_NEXT, 1.5, "0:01 · 하이라이트 2"),
            (VK_NEXT, 2.5, "0:02 · 챕터 3"),
            (VK_NEXT, 2.5, "마지막 챕터입니다"),
            (VK_PRIOR, 1.5, "0:01 · 하이라이트 2"),
            (VK_PRIOR, 0.5, "0:00 · 하나"),
            (VK_PRIOR, 0.5, "첫 챕터입니다"),
        ] {
            stage.press_ctrl(key);
            assert_eq!(stage.time(), time, "{said}");
            assert!(stage.note() == said || stage.toast() == said, "{said}: {} {}", stage.note(), stage.toast());
        }
        assert_eq!(stage.player.title(), "1.mp4");

        let menu = menu_of(&mut stage);
        let chapters = [command::CHAPTER_BACK, command::CHAPTER_NEXT, command::CHAPTER, command::CHAPTER + 1, command::CHAPTER + 2];
        assert_eq!(menu.rows_of(command::GO)[3..], chapters);
        // What lies around one of them is only chosen at its pin.
        assert!(!menu.has(command::AROUND_CHAPTER) && stage.player.meant.is_none());
        send(&mut stage, command::CHAPTER + 1);
        assert_eq!(stage.time(), 1.5);
        // The film is shorter than that. What was marked before does not matter.
        stage.player.trim_start = Some(1.0);
        chapter_menu(&mut stage, 1);
        send(&mut stage, command::AROUND_CHAPTER);
        let whole = stage.player.playback.duration();
        assert_eq!(marked(&stage), (Some("구간 0:00~0:03 · 하이라이트 2"), Some(0.0), whole));
        let long = |start: f64| around(&Chapter { start, title: String::new() }, 120.0);
        assert_eq!([60.0, 3.0, 118.0, 0.0].map(long), [(45.0, 75.0), (0.0, 18.0), (103.0, 120.0), (0.0, 15.0)]);

        // The next film has none, and PageDown alone still leads there.
        stage.press(VK_NEXT);
        assert!(stage.player.title() == "2.mp4" && stage.player.meant.is_none() && stage.player.listed_chapters.is_empty());
        stage.until(|p| is_playing(p) && p.playback.is_studied());
        let menu = menu_of(&mut stage);
        assert_eq!(menu.rows_of(command::GO), [command::GO_TIME, command::FRAME_BACK, command::FRAME_NEXT]);
        stage.press_ctrl(VK_NEXT);
        assert_eq!((stage.toast(), stage.player.title().as_str()), ("챕터가 없습니다", "2.mp4"));
        send(&mut stage, command::AROUND_CHAPTER);
        assert!(!stage.player.is_marked());
        drop(stage);

        // Hundreds of them do not fit, but those around the film now do. The last ones are there as well.
        let many: Vec<(f64, String)> = (0..250).map(|at| (at as f64 / 100.0, format!("{at}"))).collect();
        let film = dir.write("많음/1.mp4", crate::filminfo::tests::with_chapters(&many.iter().map(|(start, title)| (*start, title.as_str())).collect::<Vec<_>>()));
        let mut stage = with_chapters(&film, (700.0, 500.0), &quiet());
        for (at, own, other) in [(0, 0, 100), (120, 120, 0), (249, 249, 120)] {
            let menu = chapter_menu(&mut stage, at);
            assert!(menu.has(command::CHAPTER + own) && !menu.has(command::CHAPTER + other), "{at}");
        }
        drop(stage);
        end();
    }

    /// Books that somebody reads aloud have chapters, and their window is low.
    #[test]
    fn chapters_have_room_in_the_window_of_a_song() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("chapter-song");
        let mut book = crate::filminfo::tests::with_chapters(&CHAPTERS);
        // Without its pictures.
        let at = book.windows(4).position(|word| word == b"trak").unwrap();
        book[at..at + 4].copy_from_slice(b"free");
        let book = dir.write("책.m4a", book);
        for size in [(480.0, 156.0), (380.0, 148.0), (1040.0, 700.0)] {
            let mut stage = with_chapters(&book, size, &quiet());
            assert!(stage.player.is_song());
            let (y, side) = bar_of(&stage, size);
            let x = x_of(&stage, 1.5, size.0, side);
            stage.click(x, y);
            assert_eq!(stage.time(), 1.5, "{size:?}");
            let menu = menu_of(&mut stage);
            assert!(menu.rows_of(command::GO).contains(&(command::CHAPTER + 2)) && !menu.has(command::AROUND_CHAPTER), "{size:?}");
            // Its pin has the same menu as that of a film, all of which can be reached there.
            (stage.state.input.mouse, stage.state.input.right) = ((x, y), true);
            stage.frame();
            assert!(stage.player.menu.as_ref().unwrap().has(command::AROUND_CHAPTER));
            stage.press(VK_DOWN);
            stage.press(VK_RETURN);
            assert_eq!(stage.player.trim_start, Some(0.0));
        }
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

        // Dropping a shorter list (e.g. a single song + subtitle) onto a long video at a nonzero index saves the outgoing bookmark without panicking.
        let long_second = dir.0.join("films/3.mp4");
        std::fs::copy(&film, &long_second).unwrap();
        let (list, at) = Films::around(&long_second).unwrap();
        assert!(at > 0);
        let drop_places = Places::default();
        let drop_kept = drop_places.clone();
        let drop_tools = Tools { keep: Arc::new(move |_, place| drop_kept.lock().unwrap().1.push(place)), ..no_tools() };
        let mut stage = Stage::new(list, at, &quiet(), drop_tools);
        stage.until(is_playing);
        stage.player.playback.seek(18.0);
        let song = dir.write("drop/노래.wav", tone(3));
        let sub = dir.write("drop/a.srt", "1\n00:00:00,000 --> 00:00:03,000\nHi\n");
        assert_eq!(stage.player.take(vec![sub, song]), None);
        stage.until(|p| p.title() == "노래.wav");
        assert_eq!(kept(&drop_places), [Some(18)]);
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
        let menu = menu_of(&mut stage);
        assert!(menu.rows().len() == 11 && menu.rows_of(command::SOUNDS) == [command::SOUND, command::SOUND + 1]);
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

    /// Without the keys that go from one to the next, the menu is the only way to them, and the window of a song is low.
    #[test]
    fn the_last_track_can_be_reached_in_a_low_window() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("five-tracks");
        let tool = ffmpeg::find(None);
        let plain = dir.write("other/노래.wav", tone(3));
        std::fs::create_dir(dir.0.join("노래")).unwrap();
        let how = ["-map", "0:a", "-map", "0:a", "-map", "0:a", "-map", "0:a", "-map", "0:a", "-c:a", "aac"];
        let song = match &tool {
            Some(tool) => made_with(tool, &plain, &how, &dir.0.join("노래/노래.m4a")).unwrap(),
            None => dir.write("노래/노래.wav", tone(3)),
        };
        for language in ["", ".ko", ".en", ".ja", ".zh"] {
            dir.write(&format!("노래/노래{language}.srt"), "1\n00:00:00,000 --> 00:00:03,000\n가사\n");
        }
        let config = Config { shortcuts: "player.audio-track=None;player.subtitle-next=None".into(), ..quiet() };
        for style in [&crate::style::UiStyle::DEFAULT, &crate::style::UiStyle::CLASSIC] {
            let mut stage = Stage::sized((480.0, 156.0), Films::around(&song).unwrap().0, 0, &config, no_tools());
            stage.state.style = style;
            stage.until(|p| is_playing(p) && p.playback.is_studied() && p.captions.choices().len() == 5);
            assert!(stage.player.is_song());
            stage.press(VK_SPACE);
            let choose = |stage: &mut Stage, row: usize, child: usize| {
                (stage.state.input.mouse, stage.state.input.right) = ((60.0, 80.0), true);
                stage.frame();
                let keys = [vec![VK_DOWN; row + 1], vec![VK_RIGHT], vec![VK_DOWN; child], vec![VK_RETURN]].concat();
                keys.into_iter().for_each(|key| stage.press(key));
                assert!(stage.player.menu.is_none());
            };
            let menu = menu_of(&mut stage);
            let tracks = |first: u32| (first..first + 5).collect::<Vec<_>>();
            assert_eq!(menu.rows_of(command::CAPTIONS)[1..6], tracks(command::TRACK));
            // Below the one that shows them at all.
            choose(&mut stage, 1, 5);
            assert!(stage.player.captions.choices()[4].is_chosen);
            if tool.is_some() {
                assert_eq!(menu.rows_of(command::SOUNDS), tracks(command::SOUND));
                choose(&mut stage, 2, 4);
                assert_eq!(stage.player.playback.sound(), Some(4));
            }
        }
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

        assert_eq!(stage.player.take(vec![text.clone(), other]), None);
        stage.until(|p| p.title() == "2.mp4" && p.captions.choices().len() == 2 && p.captions.at(0.1).is_some());
        // What somebody has brought is shown, and not what lay next to it.
        assert_eq!(stage.player.captions.at(0.1).as_deref(), Some("Brought"));
        stage.until(is_playing);
        // A song may come with its words as well.
        let song = dir.write("넷/노래.wav", tone(3));
        assert_eq!(stage.player.take(vec![text, song]), None);
        stage.until(|p| p.title() == "노래.wav" && p.captions.choices().len() == 1);
        drop(stage);
        end();
    }

    /// With a dialog and a clipboard of its own: nobody who runs this wants to lose what they have copied.
    #[test]
    fn what_can_be_seen_is_copied_and_saved() {
        if !ready() {
            return;
        }
        let see = |data: &[u8]| {
            let _imaging = ImagingThread::new();
            crate::decode::decode_exactly(data, crate::loader::Detail::Full).unwrap().frames.swap_remove(0).0
        };
        let dir = Folder::new("captured");
        let film = dir.write("모음/영화.mp4", TINY);
        dir.write("모음/영화.srt", "1\n00:00:00,000 --> 00:00:02,000\n안녕하세요\n");
        let copied = Arc::<Mutex<Vec<(String, Vec<u8>)>>>::default();
        let (own, target) = (copied.clone(), dir.0.join("장면.jpg"));
        let chosen = target.clone();
        let copy = move |_: Option<isize>, data: &[u8], name: &str| {
            own.lock().unwrap().push((name.to_string(), data.to_vec()));
            Ok(())
        };
        let pick = move |_: HWND, name: &str| (name == "영화 00-00-01.png").then(|| chosen.clone());
        let tools = Tools { copy: Arc::new(copy), pick: Arc::new(pick), ..no_tools() };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), tools);
        stage.until(|p| is_playing(p) && p.captions.at(1.0).is_some());
        stage.press(VK_SPACE);
        stage.player.playback.seek(1.5);
        stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());

        // Whoever is still writing does not mean the film, and holding the keys down does not copy it again and again.
        stage.state.input.composing = "ㅎ".into();
        stage.press_ctrl(VK_C);
        stage.state.input.composing.clear();
        stage.state.input.keys.clear();
        assert!(stage.player.keeping.is_none());
        for has_subtitles in [true, false] {
            assert_eq!(stage.player.config.video_subtitles, has_subtitles);
            stage.press_ctrl(VK_C);
            stage.until(|p| p.keeping.is_none());
            assert_eq!(stage.toast(), "현재 화면을 복사했습니다");
            stage.press(VK_C);
        }
        let all = std::mem::take(&mut *copied.lock().unwrap());
        let plain = stage.player.playback.picture().unwrap();
        assert_eq!(all.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["영화 00-00-01.png"; 2]);
        let [with, without] = [0, 1].map(|i| see(&all[i].1));
        assert_eq!([(with.width, with.height), (without.width, without.height)], [(plain.width, plain.height); 2]);
        assert!(with.data != plain.data && without.data == plain.data);

        // What is in a file is what its name says, and the file that was there stays what it was.
        for expected in ["장면.jpg", "장면 (2).jpg"] {
            stage.press_ctrl(VK_S);
            for action in std::mem::take(&mut stage.state.later) {
                action(Default::default());
            }
            stage.until(|p| p.keeping.is_none());
            assert_eq!(stage.toast(), format!("저장했습니다: {expected}"));
            let file = std::fs::read(dir.0.join(expected)).unwrap();
            assert!(file.starts_with(&[0xFF, 0xD8]) && see(&file).width == plain.width);
        }
        // Nobody has to be told that they have cancelled it.
        stage.player.playback.seek(0.0);
        stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
        stage.player.toast = Toast::default();
        stage.press_ctrl(VK_S);
        for action in std::mem::take(&mut stage.state.later) {
            action(Default::default());
        }
        stage.until(|p| p.keeping.is_none());
        assert_eq!(stage.toast(), "");
        drop(stage);
        end();
    }

    /// The first one may take its time, and comes into the clipboard before anything else is even looked at.
    #[test]
    fn one_picture_is_captured_after_the_other() {
        if !ready() {
            return;
        }
        let dir = Folder::new("captured-twice");
        let film = dir.write("영화.mp4", TINY);
        let (sender, receiver) = channel::<()>();
        let receiver = Mutex::new(receiver);
        let copied = Arc::<Mutex<Vec<String>>>::default();
        let own = copied.clone();
        let copy = move |_: Option<isize>, _: &[u8], name: &str| {
            let _ = receiver.lock().unwrap().recv();
            own.lock().unwrap().push(name.to_string());
            Ok(())
        };
        let mut stage = Stage::new(Films::around(&film).unwrap().0, 0, &quiet(), Tools { copy: Arc::new(copy), ..no_tools() });
        stage.until(is_playing);
        stage.press(VK_SPACE);
        let go = |stage: &mut Stage, time: f64| {
            stage.player.playback.seek(time);
            stage.until(|p| !p.playback.is_waiting() && p.playback.wakes_in().is_none());
        };
        go(&mut stage, 1.5);
        send(&mut stage, command::COPY);
        assert!(stage.player.keeping.is_some());
        go(&mut stage, 0.5);
        for command in [command::COPY, command::SAVE, command::KEEP] {
            stage.player.toast = Toast::default();
            send(&mut stage, command);
            assert_eq!(stage.toast(), "이전 화면을 처리하는 중입니다");
            assert!(stage.player.keeping.is_some() && stage.state.later.is_empty() && copied.lock().unwrap().is_empty());
        }
        sender.send(()).unwrap();
        // It is still the first one that somebody hears of.
        stage.until(|p| p.keeping.is_none());
        assert_eq!((stage.toast(), copied.lock().unwrap().as_slice()), ("현재 화면을 복사했습니다", &["영화 00-00-01.png".to_string()][..]));

        // Whoever cancels the dialog can go on at once.
        send(&mut stage, command::SAVE);
        assert!(stage.player.keeping.is_some());
        for action in std::mem::take(&mut stage.state.later) {
            action(Default::default());
        }
        stage.until(|p| p.keeping.is_none());
        sender.send(()).unwrap();
        send(&mut stage, command::COPY);
        stage.until(|p| p.keeping.is_none());
        assert_eq!(copied.lock().unwrap().as_slice(), ["영화 00-00-01.png", "영화 00-00-00.png"]);
        drop(stage);
        end();
    }
    #[test]
    fn there_is_nothing_to_capture_in_a_song() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("captured-song");
        let song = dir.write("노래.wav", tone(3));
        let mut stage = Stage::new(Films::around(&song).unwrap().0, 0, &quiet(), no_tools());
        stage.until(is_playing);
        for key in [VK_C, VK_S] {
            stage.press_ctrl(key);
            assert!(stage.player.keeping.is_none() && stage.state.later.is_empty() && stage.toast().is_empty());
        }
        (stage.state.input.mouse, stage.state.input.right) = ((60.0, 80.0), true);
        stage.frame();
        let menu = stage.player.menu.as_ref().unwrap();
        assert!([command::COPY, command::SAVE, command::KEEP].into_iter().all(|command| !menu.has(command)));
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
        for command in [command::KEEP, command::COPY, command::SAVE] {
            stage.player.toast = Toast::default();
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.player.command(&mut ui, command);
            assert!(stage.player.keeping.is_none() && stage.state.later.is_empty());
            assert!(stage.toast().starts_with("화면이 바뀌는 중입니다"), "{}", stage.toast());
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
