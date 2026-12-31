//! Asks in which order some films are to be joined, and what comes out of that: a small window of its own, like the one that converts films.
//! What is chosen goes to whoever has opened it as a [`JoinRequest`]. Nothing of that is written down anywhere, whatever the settings say.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use dz_engine::lang::{many, tr, Text};
use dz_engine::streams::lock;
use dz_engine::trf;
use dz_engine::util::format_size;
use dz_engine::Control;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DELETE, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP};

use crate::compress::{draw_ground, TOP};
use crate::concat::{self, can_fast_copy, probe_clips, why_not_fast, ConcatClip, ConcatOptions, MOST_CLIPS};
use crate::config::{Config, WindowSize};
use crate::encode::{format_time, MaxHeight, Quality};
use crate::ffmpeg;
use crate::gfx::{Align, Rect};
use crate::job::{ConvertDone, ConvertRequest, ConvertTick, Notify, Request};
use crate::jobview;
use crate::mediaform::EncoderSupport;
use crate::options;
use crate::playback::Finder;
use crate::prompts::HEADING;
use crate::shell;
use crate::task::Task;
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Cursor, Look, Ui};
use crate::update::{self, Progress};
use crate::window::{self, View, Waker};

/// Everything that is to be known for the work itself.
#[derive(Clone, Debug, PartialEq)]
pub struct JoinRequest {
    /// In the order in which they follow each other.
    pub sources: Vec<PathBuf>,
    pub options: ConcatOptions,
    pub ffmpeg: PathBuf,
    /// Of all of them together.
    pub bytes: u64,
}

/// Does what was chosen. Runs in the thread of the window, outside of any frame.
type OnStart = Arc<dyn Fn(JoinRequest) + Send + Sync>;

/// Why it cannot begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Problem {
    TooMany,
    /// There is no ffmpeg, or it has not told yet what it can do.
    NoTool,
    Asking,
    NoEncoder,
    /// Not all of them have been looked into.
    Looking,
    NoFilm,
}

impl Problem {
    fn text(self) -> String {
        match self {
            Problem::TooMany => return concat::too_many(),
            Problem::NoTool => tr("먼저 위에서 FFmpeg를 받아 주세요.", "Get FFmpeg above first."),
            Problem::Asking => tr("FFmpeg를 확인하는 중…", "Checking FFmpeg…"),
            Problem::NoEncoder => tr("이 컴퓨터의 FFmpeg로는 MP4를 만들 수 없습니다.", "The FFmpeg on this computer cannot make MP4 files."),
            Problem::Looking => tr("동영상을 살펴보는 중…", "Looking into the videos…"),
            Problem::NoFilm => tr("빨갛게 표시한 파일은 이어 붙일 수 없습니다. 목록에서 빼 주세요.", "The files in red cannot be joined. Please remove them from the list."),
        }
        .into()
    }

    /// Nobody has to do anything about it but wait, or it is written somewhere else already.
    fn is_calm(self) -> bool {
        matches!(self, Problem::NoTool | Problem::Asking | Problem::Looking)
    }
}

/// Where it is after that, or why it is not there.
type Outcome = Task<Result<PathBuf, String>>;
type Bring = Arc<dyn Fn(&Progress) -> Result<(), String> + Send + Sync>;
type Ask = Arc<dyn Fn(&Path, &Control) -> Option<EncoderSupport> + Send + Sync>;
/// Tells about one film after the other.
type Probe = Arc<dyn Fn(&[PathBuf], Option<&Path>, &Control, &mut dyn FnMut(&Path, ConcatClip)) + Send + Sync>;

/// What there is to work with.
enum Tool {
    /// Nobody has looked for it yet.
    Unsought,
    /// The disk is asked for it, and that may be a slow one.
    Finding(Task<Option<PathBuf>>),
    /// And why it could not be brought here.
    Missing(Option<String>),
    Bringing(Outcome, Arc<Progress>),
    Asking(PathBuf, Task<Option<EncoderSupport>>),
    Ready(PathBuf, EncoderSupport),
}

/// What reaches out of the form. Tests bring something else.
#[derive(Clone)]
struct Tools {
    find: Finder,
    bring: Bring,
    ask: Ask,
    probe: Probe,
}

impl Tools {
    fn new(config: &Config) -> Tools {
        let chosen = config.ffmpeg_path.clone();
        Tools {
            find: Arc::new(move || ffmpeg::find(chosen.as_deref())),
            bring: Arc::new(update::bring_ffmpeg),
            ask: Arc::new(EncoderSupport::ask_with),
            probe: Arc::new(|sources, tool, stop, found| probe_clips(sources, tool, stop, found)),
        }
    }
}

struct Row {
    path: PathBuf,
    name: String,
    /// `None` as long as nobody has looked into it.
    clip: Option<ConcatClip>,
    /// Ffmpeg was there when somebody has looked, so nobody will ever know more about it.
    is_certain: bool,
}

/// What somebody has found out in the meantime.
type Found = Arc<Mutex<Vec<(PathBuf, ConcatClip)>>>;

struct Probing {
    task: Task<()>,
    paths: Vec<PathBuf>,
    has_tool: bool,
}

pub struct ConcatForm {
    rows: Vec<Row>,
    selected: usize,
    /// The list has to show the selected one.
    follow: bool,
    config: Config,
    is_small: bool,
    quality: Quality,
    max_height: MaxHeight,
    fast: bool,
    /// Another one than that of the first film.
    folder: Option<PathBuf>,
    /// Answer of the folder dialog, which runs outside of any frame.
    picked: Rc<RefCell<Option<PathBuf>>>,
    tools: Tools,
    tool: Tool,
    probing: Option<Probing>,
    found: Found,
    /// Ends whatever still looks into the films or asks ffmpeg.
    stop: Arc<Control>,
    /// Height of the rows in the list.
    list: f32,
    /// Height of everything below it, which scrolls if the screen is too small.
    below: f32,
    /// Where everything between the heading and the buttons ends.
    #[cfg(test)]
    content: f32,
}

/// Whoever closes the window does not wait for ffmpeg any more.
impl Drop for ConcatForm {
    fn drop(&mut self) {
        self.stop.cancel();
        self.stop_bringing();
    }
}

const WIDTH: f32 = 500.0;
/// Experts have two things to choose next to each other.
const WIDE: f32 = 680.0;
const COLUMN_GAP: f32 = 20.0;
const HEAD: f32 = 74.0;
const FOOT: f32 = 66.0;
/// What is said about them stands in front of the rows.
const LABEL: f32 = 82.0;
/// The card about ffmpeg.
const CARD: f32 = 108.0;
const TILE: f32 = 48.0;
const ROW: f32 = 36.0;
const LINE: f32 = 34.0;
/// A check box, and what it means below it.
const CHECK: f32 = 24.0;
const MEANS: f32 = 18.0;
/// Two lines that say what is wrong.
const SAID: f32 = 36.0;
const GAP: f32 = 8.0;
const WIDE_GAP: f32 = 14.0;
/// Around the rows of the list.
const EDGE: f32 = 4.0;

/// Segoe Fluent Icons has it next to [`icon::UP`].
const DOWN: char = '\u{E74B}';

const FAST: Text = Text("화질 그대로 빠르게 (형식이 같을 때)", "Fast, same quality (when formats match)");
const FAST_IS: Text = Text("다시 인코딩하지 않고 그대로 이어 붙입니다", "Joins them as they are, without encoding them again");
const NOT_SMALL: Text = Text("작게 만들려면 다시 인코딩해야 합니다", "Smaller files have to be encoded again");
const ORIGINALS_STAY: Text = Text("새 파일로 저장합니다. 원본은 그대로 둡니다.", "Saved as a new file. The originals stay as they are.");
const TOOL_IS: Text = Text("동영상과 음악을 바꾸는 무료 프로그램입니다. 한 번만 받으면 됩니다.", "A free program that converts videos and music. It only has to be downloaded once.");
const PRESETS: [(Text, Text); 2] = [
    (Text("MP4 · 어디서나 재생", "MP4 · plays anywhere"), Text("첫 동영상의 크기에 맞춥니다", "As large as the first video")),
    (Text("MP4 · 작게", "MP4 · smaller"), Text("1080p까지, 용량을 줄입니다", "Up to 1080p, smaller files")),
];
const QUALITY: Text = Text("품질", "Quality");
const RESOLUTION: Text = Text("해상도 상한", "Resolution");
const QUALITIES: [(Text, Quality); 4] =
    [(Text("최고", "Best"), Quality::Best), (Text("좋게", "Good"), Quality::High), (Text("보통", "Normal"), Quality::Normal), (Text("작게", "Small"), Quality::Small)];
const HEIGHTS: [(Text, MaxHeight); 4] =
    [(Text("원본", "Source"), MaxHeight::Original), (Text::same("1080p"), MaxHeight::P1080), (Text::same("720p"), MaxHeight::P720), (Text::same("480p"), MaxHeight::P480)];

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

impl ConcatForm {
    pub fn new(sources: Vec<PathBuf>, config: Config) -> ConcatForm {
        let tools = Tools::new(&config);
        ConcatForm::with(sources, config, tools)
    }

    fn with(sources: Vec<PathBuf>, config: Config, tools: Tools) -> ConcatForm {
        let mut form = ConcatForm {
            rows: sources.into_iter().map(|path| Row { name: name_of(&path), path, clip: None, is_certain: false }).collect(),
            selected: 0,
            follow: false,
            config,
            is_small: false,
            quality: Quality::Normal,
            max_height: MaxHeight::Original,
            fast: false,
            folder: None,
            picked: Rc::default(),
            tools,
            tool: Tool::Unsought,
            probing: None,
            found: Found::default(),
            stop: Arc::default(),
            list: 0.0,
            below: 0.0,
            #[cfg(test)]
            content: 0.0,
        };
        form.choose(false);
        form
    }

    fn choose(&mut self, is_small: bool) {
        self.is_small = is_small;
        (self.quality, self.max_height) = if is_small { (Quality::Small, MaxHeight::P1080) } else { (Quality::Normal, MaxHeight::Original) };
    }

    // ---- ffmpeg and the films ----

    fn bring(&mut self, waker: Waker) {
        let (Tools { find, bring, .. }, progress) = (self.tools.clone(), Arc::<Progress>::default());
        let own = progress.clone();
        let get = move || {
            // It may have come in the meantime.
            if let Some(path) = find() {
                return Ok(path);
            }
            bring(&own)?;
            find().ok_or_else(|| tr("받은 FFmpeg를 찾지 못했습니다.", "The downloaded FFmpeg could not be found.").into())
        };
        self.tool = Tool::Bringing(Task::start(waker, get), progress);
    }

    /// What it can make is only known to itself.
    fn ask(&mut self, path: PathBuf, waker: Waker) {
        let (ask, own, stop) = (self.tools.ask.clone(), path.clone(), self.stop.clone());
        self.tool = Tool::Asking(path, Task::start(waker, move || ask(&own, &stop)));
    }

    fn stop_bringing(&mut self) {
        if let Tool::Bringing(_, progress) = &self.tool {
            progress.stop.cancel();
            self.tool = Tool::Missing(None);
        }
    }

    /// Goes on with what has come. True if something is different now.
    fn update(&mut self, waker: Waker) -> bool {
        let mut changed = false;
        match &self.tool {
            Tool::Unsought => {
                let find = self.tools.find.clone();
                self.tool = Tool::Finding(Task::start(waker, move || find()));
            }
            Tool::Finding(task) => {
                if let Some(found) = task.poll() {
                    match found.ok().flatten() {
                        Some(path) => self.ask(path, waker),
                        None => self.tool = Tool::Missing(None),
                    }
                    changed = true;
                }
            }
            Tool::Asking(path, task) => {
                if let Some(answer) = task.poll() {
                    // If it does not answer, the work itself can tell more about it than this form.
                    self.tool = Tool::Ready(path.clone(), answer.ok().flatten().unwrap_or(EncoderSupport::ALL));
                    changed = true;
                }
            }
            Tool::Bringing(task, _) => {
                if let Some(result) = task.poll() {
                    match result.unwrap_or_else(|_| Err(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into())) {
                        Ok(path) => self.ask(path, waker),
                        Err(reason) => self.tool = Tool::Missing(Some(reason)),
                    }
                    changed = true;
                }
            }
            Tool::Missing(_) | Tool::Ready(..) => {}
        }
        self.look(waker) || changed
    }

    /// Looks into the films in the background, one after the other. Once ffmpeg is there, it may know more about those that were looked into without it.
    fn look(&mut self, waker: Waker) -> bool {
        // First, or something could still come in between.
        let ended = self.probing.as_ref().is_some_and(|probing| probing.task.poll().is_some());
        let mut changed = ended;
        for (path, clip) in lock(&self.found).drain(..) {
            for row in self.rows.iter_mut().filter(|row| row.path == path) {
                row.clip = Some(clip.clone());
                changed = true;
            }
        }
        if let Some(Probing { paths, has_tool, .. }) = self.probing.take_if(|_| ended) {
            for row in self.rows.iter_mut().filter(|row| paths.contains(&row.path)) {
                // Whatever has gone wrong, nobody tries it forever.
                row.clip.get_or_insert_default();
                row.is_certain = has_tool;
            }
        }
        let tool = match &self.tool {
            Tool::Unsought | Tool::Finding(_) => return changed,
            Tool::Asking(path, _) | Tool::Ready(path, _) => Some(path.clone()),
            Tool::Missing(_) | Tool::Bringing(..) => None,
        };
        let paths: Vec<PathBuf> = self.rows.iter().filter(|row| row.clip.is_none() || tool.is_some() && !row.is_certain).map(|row| row.path.clone()).collect();
        if self.probing.is_none() && !paths.is_empty() {
            let (probe, own, found, stop, has_tool) = (self.tools.probe.clone(), paths.clone(), self.found.clone(), self.stop.clone(), tool.is_some());
            let work = move || {
                probe(&own, tool.as_deref(), &stop, &mut |path, clip| {
                    lock(&found).push((path.to_path_buf(), clip));
                    waker.wake();
                })
            };
            self.probing = Some(Probing { task: Task::start(waker, work), paths, has_tool });
        }
        changed
    }

    // ---- the list ----

    fn select(&mut self, at: usize) {
        self.selected = at.min(self.rows.len().saturating_sub(1));
        self.follow = true;
    }

    fn can_move(&self, up: bool) -> bool {
        if up { self.selected > 0 } else { self.selected + 1 < self.rows.len() }
    }

    /// The selected one changes places with the one next to it, and stays selected.
    fn move_selected(&mut self, up: bool) {
        if self.can_move(up) {
            let to = if up { self.selected - 1 } else { self.selected + 1 };
            self.rows.swap(self.selected, to);
            self.select(to);
        }
    }

    /// With less than two, there would be nothing to join.
    fn can_remove(&self) -> bool {
        self.rows.len() > 2
    }

    fn remove_selected(&mut self) {
        if self.can_remove() {
            self.rows.remove(self.selected);
            self.select(self.selected);
        }
    }

    /// Of all of them together. `None` as long as that is not known.
    fn total(&self) -> Option<f64> {
        self.rows.iter().map(|row| row.clip.as_ref()?.duration).sum()
    }

    fn summary(&self) -> String {
        let count = self.rows.len();
        let films = trf!("동영상 {count}개"; "{}", many(count as u64, "video"));
        match self.total() {
            Some(total) => trf!("{films} · 총 {}", "{films} · {} in total", format_time(total.round())),
            None => films,
        }
    }

    /// Nothing can be said about it that would let anybody join it.
    fn is_wrong(row: &Row) -> bool {
        row.is_certain && row.clip.as_ref().is_some_and(|clip| !clip.is_film())
    }

    // ---- what comes out ----

    /// Why they cannot be put behind each other as they are. `Some("")` as long as nobody knows.
    fn why_not_fast(&self) -> Option<&'static str> {
        let clips: Option<Vec<ConcatClip>> = self.rows.iter().map(|row| row.clip.clone()).collect();
        match clips {
            None => Some(""),
            Some(clips) if !can_fast_copy(&clips) => Some(why_not_fast(&clips).map_or("", Text::get)),
            Some(_) if self.is_small => Some(NOT_SMALL.get()),
            Some(_) => None,
        }
    }

    fn is_fast(&self) -> bool {
        self.fast && self.why_not_fast().is_none()
    }

    fn problem(&self) -> Option<Problem> {
        match &self.tool {
            _ if self.rows.len() > MOST_CLIPS => Some(Problem::TooMany),
            Tool::Missing(_) | Tool::Bringing(..) => Some(Problem::NoTool),
            Tool::Unsought | Tool::Finding(_) | Tool::Asking(..) => Some(Problem::Asking),
            Tool::Ready(_, support) if !support.libx264 || !support.aac => Some(Problem::NoEncoder),
            Tool::Ready(..) if self.rows.iter().any(ConcatForm::is_wrong) => Some(Problem::NoFilm),
            Tool::Ready(..) => (!self.rows.iter().all(|row| row.is_certain)).then_some(Problem::Looking),
        }
    }

    /// What is to be done. Nothing as long as something is wrong.
    pub fn request(&self) -> Option<JoinRequest> {
        let (None, Tool::Ready(ffmpeg, _)) = (self.problem(), &self.tool) else { return None };
        if self.rows.len() < 2 {
            return None;
        }
        // Beginners get what the preset says, whatever has been chosen in the other view before. They could not see it, and neither can anybody who
        // has chosen the fast way. If that does not work after all, the films are still made as large and as good as they are.
        let (quality, max_height) = match (self.config.expert && !self.is_fast(), self.is_small) {
            (true, _) => (self.quality, self.max_height),
            (false, true) => (Quality::Small, MaxHeight::P1080),
            (false, false) => (Quality::Normal, MaxHeight::Original),
        };
        let options = ConcatOptions { is_small: self.is_small, quality, max_height, audio_kbps: if self.is_small { 128 } else { 192 }, fast_copy: self.is_fast(), output_dir: self.folder.clone() };
        let bytes = self.rows.iter().filter_map(|row| row.clip.as_ref()).map(|clip| clip.bytes).sum();
        Some(JoinRequest { sources: self.rows.iter().map(|row| row.path.clone()).collect(), options, ffmpeg: ffmpeg.clone(), bytes })
    }

    // ---- how it looks ----

    /// Width and height that it needs. The list scrolls if it is longer than that.
    pub fn size(&self) -> (f32, f32) {
        let list = self.rows.len().clamp(2, 5) as f32 * LINE + 2.0 * EDGE;
        (if self.config.expert { WIDE } else { WIDTH }, HEAD + self.around() + list + FOOT)
    }

    /// Everything between the heading and the buttons, except for the list.
    fn around(&self) -> f32 {
        let details = if self.config.expert { ROW + GAP } else { 0.0 };
        // They have to get ffmpeg first, and there is no room for both on small screens.
        let rest = if self.needs_tool() { CARD + WIDE_GAP } else { TILE + WIDE_GAP + details + CHECK + MEANS + GAP + ROW + GAP };
        4.0 + GAP + ROW + WIDE_GAP + rest + SAID + 4.0
    }

    /// Not while somebody is still looking for it. Most of the time it is there, and the window would only get higher for a moment.
    fn needs_tool(&self) -> bool {
        matches!(self.tool, Tool::Missing(_) | Tool::Bringing(..))
    }

    /// Draws the form. `Some` when the user has decided: with a request, or without after "cancel".
    pub fn body(&mut self, ui: &mut Ui, card: Rect, waker: Waker) -> Option<Option<JoinRequest>> {
        let (c, t) = (ui.c, ui.t);
        // Unlike other folders, this one is not remembered.
        if let Some(folder) = self.picked.take() {
            self.folder = Some(folder);
        }
        ui.s.animating |= self.update(waker);
        self.keys(ui);

        let mut head = card.inset_xy(24.0, 20.0);
        // Below the buttons of the window.
        let switch = Rect::new(head.right() - 176.0, card.y + 29.0, 176.0, 30.0);
        let before = self.config.expert;
        options::mode(ui, switch, &mut self.config.expert);
        let expert = self.config.expert;
        if expert != before {
            write_down(|c| c.expert = expert);
            ui.s.animating = true;
        }
        head.w -= switch.w + 16.0;
        c.text(head.cut_top(24.0, 2.0), tr("동영상 이어 붙이기", "Join videos"), HEADING, Align::Left, t.text);
        c.text(head.cut_top(18.0, 0.0), tr("위에서부터 차례로 하나가 됩니다", "One after the other, from top to bottom"), SMALL, Align::Left, t.dim);

        let around = self.around();
        let mut body = Rect::new(card.x + 24.0, card.y + HEAD + 4.0, card.w - 48.0, card.h - HEAD - FOOT);
        let list = (body.h - around).max(LINE + 2.0 * EDGE);
        if self.needs_tool() {
            self.tool_card(ui, body.cut_top(CARD, WIDE_GAP), waker);
        }
        self.films(ui, body.cut_top(list, GAP));
        self.order(ui, body.cut_top(ROW, WIDE_GAP));
        // The list scrolls by itself, so it is not a part of this. A little more than the rows, for what is drawn around them.
        let view = Rect::new(card.x + 1.0, body.y - 4.0, card.w - 2.0, (card.bottom() - FOOT - body.y + 4.0).max(0.0));
        self.below = ui.scroll_area("concat-below", view, self.below, |ui, rows| {
            let mut body = rows.inset_xy(23.0, 4.0);
            if !self.needs_tool() {
                self.options(ui, &mut body);
            }
            let (said, color) = match self.problem() {
                Some(problem) => (problem.text(), if problem.is_calm() { t.dim } else { t.danger }),
                None => (ORIGINALS_STAY.get().to_string(), t.dim),
            };
            c.paragraph(body.cut_top(SAID, 0.0), &said, SMALL, Align::Left, color, 17.0, 2);
            #[cfg(test)]
            (self.content = body.y + 4.0 - card.y);
            body.y + 4.0
        });

        let mut row = Rect::new(card.x + 24.0, card.bottom() - 54.0, card.w - 48.0, 38.0);
        let is_possible = self.problem().is_none();
        let (label, look) = (tr("이어 붙이기", "Join"), if is_possible { Look::Primary } else { Look::Normal });
        let place = row.cut_right(ui.button_width(label, false).max(92.0), 8.0);
        let go = if is_possible {
            ui.button("concat-go", place, None, label, look)
        } else {
            c.fill(place, ui.style.control, t.text.fade(0.055));
            c.text(place, label, STRONG, Align::Center, t.faint);
            false
        };
        let cancel = ui.button("concat-cancel", row.cut_right(76.0, 0.0), None, tr("취소", "Cancel"), Look::Normal);
        // Only now, because Enter belongs to the button that has the keyboard.
        if cancel || ui.key(VK_ESCAPE) {
            Some(None)
        } else if go || ui.key(VK_RETURN) {
            self.request().map(Some)
        } else {
            None
        }
    }

    /// How they are joined, and where the new file goes.
    fn options(&mut self, ui: &mut Ui, body: &mut Rect) {
        self.presets(ui, body.cut_top(TILE, WIDE_GAP));
        if self.config.expert {
            self.detail(ui, body.cut_top(ROW, GAP));
        }
        self.fast_way(ui, body.cut_top(CHECK + MEANS, GAP));
        self.place(ui, body.cut_top(ROW, GAP));
    }

    fn keys(&mut self, ui: &mut Ui) {
        for (key, up) in [(VK_UP, true), (VK_DOWN, false)] {
            while ui.key_with(key, false, true) {
                self.move_selected(up);
            }
            while ui.key(key) {
                self.select(if up { self.selected.saturating_sub(1) } else { self.selected + 1 });
            }
        }
        if ui.key_once(VK_DELETE) {
            self.remove_selected();
        }
    }

    fn films(&mut self, ui: &mut Ui, rect: Rect) {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        c.fill(rect, style.control, t.field);
        c.border(rect, style.control, t.text.fade(0.13), style.edge(c));
        let view = rect.inset(EDGE);
        if std::mem::take(&mut self.follow) {
            let top = self.selected as f32 * LINE;
            ui.scroll_into_view(id("concat-films"), view.h, top, top + LINE);
        }
        let mut pressed = None;
        self.list = ui.scroll_area("concat-films", view, self.list, |ui, mut rows| {
            for (at, row) in self.rows.iter().enumerate() {
                let line = rows.cut_top(LINE, 0.0);
                if line.bottom() < view.y || line.y > view.bottom() {
                    continue;
                }
                let own = id(("concat-film", at));
                let touch = ui.touch(own, line);
                if touch.pressed {
                    pressed = Some(at);
                }
                let place = line.inset_xy(0.0, 1.0);
                c.fill(place, style.item, if at == self.selected { t.tint } else { t.hover.fade(touch.hovered as u8 as f32) });
                let mut inner = line.inset_xy(10.0, 0.0);
                c.text(inner.cut_left(22.0, 8.0), &(at + 1).to_string(), SMALL.tabular(), Align::Right, t.faint);
                let is_wrong = ConcatForm::is_wrong(row);
                let about = about(row);
                // Room for the scroll bar.
                inner.w -= 8.0;
                c.text(inner.cut_right(c.text_width(&about, SMALL.tabular()), 12.0), &about, SMALL.tabular(), Align::Right, if is_wrong { t.danger } else { t.dim });
                c.text(inner, &row.name, BODY, Align::Left, if is_wrong { t.danger } else { t.text });
                let is_cut = c.text_width(&row.name, BODY) > inner.w;
                ui.tip(own, line, touch.hovered && is_cut, &row.name);
            }
            rows.y
        });
        if let Some(at) = pressed {
            self.selected = at;
            ui.s.animating = true;
        }
    }

    /// What there is altogether, and buttons for the selected one.
    fn order(&mut self, ui: &mut Ui, mut row: Rect) {
        let mut button = |ui: &mut Ui, key: &str, glyph: char, tip: &str, is_possible: bool| ui.icon_button(key, row.cut_right(34.0, 4.0).center(34.0, 34.0), glyph, tip, is_possible);
        let remove = button(ui, "concat-remove", icon::CANCEL, tr("목록에서 빼기 (Del)", "Remove from the list (Del)"), self.can_remove());
        let down = button(ui, "concat-down", DOWN, tr("아래로 (Alt+↓)", "Move down (Alt+↓)"), self.can_move(false));
        let up = button(ui, "concat-up", icon::UP, tr("위로 (Alt+↑)", "Move up (Alt+↑)"), self.can_move(true));
        ui.c.text(row, &self.summary(), BODY.tabular(), Align::Left, ui.t.text);
        if up || down {
            self.move_selected(up);
        }
        if remove {
            self.remove_selected();
        }
        ui.s.animating |= up || down || remove;
    }

    fn presets(&mut self, ui: &mut Ui, mut row: Rect) {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let width = (row.w - GAP) / 2.0;
        for (is_small, (title, detail)) in [false, true].into_iter().zip(PRESETS) {
            let (rect, own) = (row.cut_left(width, GAP), id(("concat-preset", is_small)));
            let touch = ui.touch(own, rect);
            let (_, by_key) = ui.focusable(own, rect, style.control);
            let hover = ui.glide(own, touch.hovered as u8 as f32, 0.14);
            let lit = ui.glide(own ^ 1, (self.is_small == is_small) as u8 as f32, 0.16);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            c.fill(rect, style.control, t.raised.fade(1.0 - lit));
            c.fill(rect, style.control, t.tint.fade(lit));
            c.fill(rect, style.control, t.hover.fade(hover));
            c.border(rect, style.control, t.raised_line.mix(t.accent, lit), style.edge(c) + 0.5 * lit);
            let mut lines = rect.inset_xy(12.0, 5.0);
            c.text(lines.cut_top(20.0, 0.0), title.get(), STRONG, Align::Left, t.text);
            c.text(lines, detail.get(), SMALL, Align::Left, t.dim);
            if (touch.clicked || by_key) && self.is_small != is_small {
                self.choose(is_small);
                ui.s.animating = true;
            }
        }
    }

    /// For experts.
    fn detail(&mut self, ui: &mut Ui, mut row: Rect) {
        if self.is_fast() {
            ui.c.text(row, tr("화질과 해상도는 원본 그대로입니다.", "Quality and resolution stay as they are."), BODY, Align::Left, ui.t.dim);
            return;
        }
        let left = row.cut_left((row.w - COLUMN_GAP) / 2.0, COLUMN_GAP);
        let place = labelled(ui, left, QUALITY.get());
        pick(ui, "concat-quality", place, &QUALITIES, &mut self.quality);
        let place = labelled(ui, row, RESOLUTION.get());
        // The smaller one never has more than 1080 lines, so there is nothing else to choose either.
        pick(ui, "concat-height", place, &HEIGHTS[self.is_small as usize..], &mut self.max_height);
    }

    fn fast_way(&mut self, ui: &mut Ui, mut place: Rect) {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let (row, mut below) = (place.cut_top(CHECK, 0.0), place);
        let why = self.why_not_fast();
        if why.is_none() {
            ui.checkbox("concat-fast", row, FAST.get(), &mut self.fast);
        } else {
            // Looks like the real one, but nobody can check it.
            c.border(Rect::new(row.x, row.cy() - 9.0, 18.0, 18.0), style.mark, t.line, style.edge(c));
            c.text(Rect { x: row.x + 27.0, w: row.w - 27.0, ..row }, FAST.get(), BODY, Align::Left, t.faint);
        }
        below.cut_left(27.0, 0.0);
        c.text(below, why.unwrap_or(FAST_IS.get()), SMALL, Align::Left, t.dim);
    }

    /// Where the new file goes.
    fn place(&mut self, ui: &mut Ui, row: Rect) {
        let mut row = labelled(ui, row, tr("저장할 곳", "Save in"));
        let label = tr("바꾸기…", "Change…");
        if ui.button("concat-folder", row.cut_right(ui.button_width(label, false), 8.0), None, label, Look::Normal) {
            let beside = self.rows.first().and_then(|row| row.path.parent()).map(Path::to_path_buf);
            let (picked, folder) = (self.picked.clone(), self.folder.clone().or(beside));
            ui.later(move |hwnd| *picked.borrow_mut() = shell::pick_folder(hwnd, tr("이어 붙인 동영상을 저장할 폴더", "Folder for the joined video"), folder.as_deref()));
        }
        if self.folder.is_some() && ui.icon_button("concat-folder-reset", row.cut_right(34.0, 8.0), icon::CANCEL, tr("원본과 같은 폴더로", "Same folder as the original"), true) {
            self.folder = None;
        }
        let path = self.folder.as_ref().map(|folder| folder.to_string_lossy().into_owned());
        ui.c.text(row, path.as_deref().unwrap_or(tr("첫 동영상과 같은 폴더", "Same folder as the first video")), BODY, Align::Left, ui.t.text);
        if let Some(path) = path.filter(|path| ui.c.text_width(path, BODY) > row.w) {
            ui.tip(id("concat-folder-path"), row, ui.is_over(row), &path);
        }
    }

    /// Tells what ffmpeg is good for, and brings it here.
    fn tool_card(&mut self, ui: &mut Ui, card: Rect, waker: Waker) {
        const SOURCE: Text = Text("공식 출처 ffmpeg.org", "Official source: ffmpeg.org");
        let (c, t, style) = (ui.c, ui.t, ui.style);
        c.fill(card, style.panel, t.tint);
        let mut body = card.inset_xy(16.0, 13.0);
        let badge = Rect { h: 32.0, ..body.cut_left(32.0, 12.0) };
        let is_failed = matches!(&self.tool, Tool::Missing(Some(_)));
        c.icon(badge, if is_failed { icon::WARNING } else { icon::DOWNLOAD }, 20.0, if is_failed { t.warn } else { t.accent });
        if let Tool::Bringing(_, progress) = &self.tool {
            let (done, whole) = (progress.done.load(Ordering::Relaxed), progress.whole.load(Ordering::Relaxed));
            let mut row = body.cut_top(34.0, 8.0);
            let stop = ui.button("concat-tool-stop", row.cut_right(76.0, 12.0), None, tr("그만두기", "Stop"), Look::Normal);
            c.text(row, tr("FFmpeg를 받는 중입니다", "Downloading FFmpeg"), STRONG, Align::Left, t.text);
            let line = body.cut_top(5.0, 7.0);
            c.fill(line, 2.5, t.text.fade(0.12));
            let part = if whole > 0 { (done as f32 / whole as f32).min(1.0) } else { 0.0 };
            let filled = Rect { w: (line.w * part).max(5.0), ..line };
            style.blend(c, filled, 2.5, (line.x, 0.0), (line.right(), 0.0), [t.glow1, t.glow2], t.accent);
            let said = match done {
                0 => tr("연결하는 중…", "Connecting…").to_string(),
                done if done < whole => format!("{} / {}", format_size(done), format_size(whole)),
                _ => tr("압축을 푸는 중…", "Unpacking…").to_string(),
            };
            c.text(body.cut_top(18.0, 0.0), &said, SMALL.tabular(), Align::Left, t.dim);
            // Nobody else tells when some more of it has come.
            ui.wake_in(0.1);
            if stop {
                self.stop_bringing();
                ui.s.animating = true;
            }
            return;
        }
        let mut upper = body.cut_top(58.0, 4.0);
        let label = if is_failed { tr("다시 받기", "Try again") } else { tr("받기", "Download") };
        let width = ui.button_width(label, true);
        let get = ui.button("concat-tool", upper.cut_right(width, 12.0).center(width, 36.0), Some(icon::DOWNLOAD), label, Look::Primary);
        let (title, text) = match &self.tool {
            Tool::Missing(Some(reason)) => (tr("FFmpeg를 받지 못했습니다", "Could not download FFmpeg"), reason.as_str()),
            _ => (tr("이어 붙이려면 FFmpeg가 필요합니다", "FFmpeg is needed to join videos"), TOOL_IS.get()),
        };
        c.text(upper.cut_top(22.0, 2.0), title, STRONG, Align::Left, t.text);
        c.paragraph(upper, text, SMALL, Align::Left, t.dim, 17.0, 2);
        let mut line = body.cut_top(20.0, 0.0);
        if ui.link("concat-tool-source", line.x, line.y, line.h, SOURCE.get(), SMALL) {
            ui.later(|_| shell::open_address(update::FFMPEG_PAGE));
        }
        line.cut_left(c.text_width(SOURCE.get(), SMALL), 8.0);
        c.text(line, &format!("·  {}", update::about_ffmpeg()), SMALL, Align::Left, t.dim);
        if get {
            self.bring(waker);
            ui.s.animating = true;
        }
    }
}

/// "1920×1080 · 1:23"
fn about(row: &Row) -> String {
    if ConcatForm::is_wrong(row) {
        return tr("이어 붙일 수 없음", "Cannot be joined").into();
    }
    let Some(clip) = &row.clip else { return "…".into() };
    let parts = [clip.size().map(|(width, height)| format!("{width}×{height}")), clip.duration.map(|seconds| format_time(seconds.round()))];
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// Tests must not change the settings of whoever runs them.
fn write_down(change: impl FnOnce(&mut Config)) {
    if cfg!(not(test)) {
        Config::update(change);
    }
}

/// Writes the label of a row and returns the rest of it.
fn labelled(ui: &Ui, mut row: Rect, label: &str) -> Rect {
    ui.c.text(row.cut_left(LABEL, 0.0), label, BODY, Align::Left, ui.t.dim);
    row
}

fn pick<T: PartialEq + Copy>(ui: &mut Ui, key: &str, row: Rect, all: &[(Text, T)], value: &mut T) {
    let names: Vec<&str> = all.iter().map(|(name, _)| name.get()).collect();
    let mut at = all.iter().position(|(_, own)| own == value).unwrap_or(0);
    if ui.segments(key, row, &names, &mut at) {
        *value = all[at].1;
    }
}

// ---- the window ----

struct ConcatWindow {
    form: ConcatForm,
    size: (f32, f32),
    waker: Waker,
    on_start: OnStart,
}

impl ConcatWindow {
    fn new(form: ConcatForm, waker: Waker, on_start: OnStart) -> ConcatWindow {
        ConcatWindow { size: ConcatWindow::size(&form), form, waker, on_start }
    }

    fn size(form: &ConcatForm) -> (f32, f32) {
        let (width, height) = form.size();
        (width, height + TOP)
    }
}

/// Opens the window for these films, and one that shows how far the work is as soon as somebody has decided. Runs outside of any frame, and nobody has
/// to wait for a disk. `notify` hears of the new file.
pub fn launch(sources: Vec<PathBuf>, over: Option<isize>, notify: Option<Notify>, config: &Config) {
    if sources.len() < 2 {
        return;
    }
    // The window begins only once.
    let notify = Mutex::new(notify);
    let on_start: OnStart = Arc::new(move |request| {
        let notify = lock(&notify).take();
        jobview::open(vec![job_of(request)], over, notify);
    });
    let form = ConcatForm::new(sources, config.clone());
    let (width, height) = ConcatWindow::size(&form);
    let options = window::Options {
        title: tr("동영상 이어 붙이기 - 도봉집", "Join videos - DobongZip").into(),
        width,
        height,
        min: (440.0, 320.0),
        resizable: false,
        place: None,
        on_place: None,
        size: WindowSize::AsBefore,
        over,
        small: None,
    };
    let _ = window::open(options, move |waker| Box::new(ConcatWindow::new(form, waker, on_start)));
}

fn job_of(request: JoinRequest) -> Request {
    let JoinRequest { sources, options, ffmpeg, bytes } = request;
    let first = sources.first().cloned().unwrap_or_default();
    let display_name = trf!("{} 외 {}개", "{} and {} more", name_of(&first), sources.len().saturating_sub(1));

    let runner = move |control: &Control, tick: &mut dyn FnMut(ConvertTick)| {
        let output = concat::concat(&ffmpeg, &sources, &options, control, &mut |progress| {
            let milliseconds = |seconds: f64| (seconds.max(0.0) * 1000.0) as u64;
            let total = progress.fraction.filter(|f| *f > 0.0).map_or(0, |f| milliseconds(progress.done / f));
            tick(ConvertTick { ratio: progress.fraction.unwrap_or(0.0) as f32, done: milliseconds(progress.done), total, speed: progress.speed });
        })
        .map_err(|e| e.to_string())?;
        let notes = [
            (options.fast_copy && !output.was_copied).then(|| tr("그대로 이어 붙일 수 없어 다시 인코딩했습니다.", "They could not be joined as they are, so they were encoded again.")),
            output.is_short.then(|| tr("원본이 손상되었을 수 있어 끝부분이 짧아졌습니다.", "The output is shorter than expected; an original file may be damaged.")),
        ];
        let notes: Vec<&str> = notes.into_iter().flatten().collect();
        Ok(ConvertDone { output: output.path, source_bytes: output.source_bytes, output_bytes: output.bytes, note: (!notes.is_empty()).then(|| notes.join(" ")) })
    };
    Request::Convert(ConvertRequest { source: first, size: (bytes > 0).then_some(bytes), display_name, runner: Arc::new(runner) })
}

impl View for ConcatWindow {
    fn frame(&mut self, ui: &mut Ui) {
        let window = ui.window();
        draw_ground(ui);
        ui.drag_area(Rect { h: 40.0, ..window });
        ui.caption_buttons(40.0, true, false);
        if let Some(request) = self.form.body(ui, Rect { y: TOP, h: window.h - TOP, ..window }, self.waker) {
            if let Some(request) = request {
                let start = self.on_start.clone();
                ui.later(move |_| start(request));
            }
            ui.s.close = true;
        }
        let size = ConcatWindow::size(&self.form);
        if std::mem::replace(&mut self.size, size) != size {
            ui.later(move |hwnd| window::set_size(hwnd, size.0, size.1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::{Duration, Instant};

    use crate::config::Design;
    use crate::gfx::Canvas;
    use crate::theme::{Theme, DARK, LIGHT};
    use crate::ui::{Key, State};
    use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(|name| Path::new(r"C:\없는 폴더").join(name)).collect()
    }

    /// Nothing reaches out of these tests. What is called "x" is no film, and what is called "small" is smaller than all others.
    fn tools() -> Tools {
        let probe = |sources: &[PathBuf], _: Option<&Path>, _: &Control, found: &mut dyn FnMut(&Path, ConcatClip)| {
            for path in sources {
                let name = name_of(path);
                let size = if name.starts_with("small") { (640, 360) } else { (1920, 1080) };
                found(path, if name.starts_with('x') { ConcatClip::default() } else { ConcatClip::sample(&name, size, 41.6, true) });
            }
        };
        Tools {
            find: Arc::new(|| Some(r"C:\tools\ffmpeg.exe".into())),
            bring: Arc::new(|_| Err("연결 없음".into())),
            ask: Arc::new(|_, _| Some(EncoderSupport::ALL)),
            probe: Arc::new(probe),
        }
    }

    fn config(expert: bool) -> Config {
        Config { expert, ..Config::default() }
    }

    fn until(form: &mut ConcatForm, is_so: impl Fn(&ConcatForm) -> bool) {
        let since = Instant::now();
        while !is_so(form) {
            assert!(since.elapsed() < Duration::from_secs(20));
            form.update(Waker::none());
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn form_with(names: &[&str], expert: bool, tools: Tools) -> ConcatForm {
        let mut form = ConcatForm::with(paths(names), config(expert), tools);
        until(&mut form, |form| matches!(form.tool, Tool::Ready(..)) && form.rows.iter().all(|row| row.is_certain));
        form
    }

    fn form(names: &[&str]) -> ConcatForm {
        form_with(names, false, tools())
    }

    fn order(form: &ConcatForm) -> Vec<&str> {
        form.rows.iter().map(|row| row.name.as_str()).collect()
    }

    /// A window that nobody sees.
    struct Desk {
        c: Canvas,
        state: State,
        window: ConcatWindow,
        theme: Theme,
        started: Arc<Mutex<Vec<JoinRequest>>>,
    }

    impl Desk {
        fn new(form: ConcatForm, design: Design, theme: Theme, scale: f32) -> Desk {
            window::set_design(design);
            let started = Arc::<Mutex<Vec<JoinRequest>>>::default();
            let own = started.clone();
            let window = ConcatWindow::new(form, Waker::none(), Arc::new(move |request| own.lock().unwrap().push(request)));
            let c = Canvas::offscreen(window.size.0, window.size.1, scale).unwrap();
            let mut state = State::default();
            (state.style, state.active_window) = (design.style(), true);
            Desk { c, state, window, theme, started }
        }

        fn frame(&mut self) {
            self.state.time += 1.0;
            self.state.dt = 1.0;
            self.c.begin(self.theme.base);
            let mut ui = Ui::begin(&self.c, self.theme, &mut self.state);
            self.window.frame(&mut ui);
            ui.end();
            self.c.finish().unwrap();
        }

        fn press(&mut self, code: VIRTUAL_KEY, alt: bool) {
            self.state.input.keys.push(Key { code: code.0, ctrl: false, shift: false, alt, again: false });
            self.frame();
        }

        /// As if the button had the keyboard.
        fn push(&mut self, button: &str) {
            self.frame();
            self.state.focus = Some(id(button));
            self.press(VK_RETURN, false);
        }

        fn go_on(&mut self) {
            for action in std::mem::take(&mut self.state.later) {
                action(Default::default());
            }
        }

        /// Everything has exactly the room that the window has for it.
        fn check_height(&self) {
            let form = &self.window.form;
            let room = form.size().1 - FOOT;
            // The window only has whole pixels, and the list gets what is left over.
            assert!((form.content - room).abs() < 1.0, "{} instead of {room}", form.content);
            // What a screen of 1080 lines has at 150%, without the taskbar.
            assert!(ConcatWindow::size(form).1 <= 720.0 - 48.0, "{:?}", ConcatWindow::size(form));
        }
    }

    #[test]
    fn films_change_their_places() {
        let mut form = form(&["a.mp4", "b.mp4", "c.mp4"]);
        assert_eq!((form.can_move(true), form.can_move(false)), (false, true));
        form.move_selected(true);
        assert_eq!((order(&form), form.selected), (vec!["a.mp4", "b.mp4", "c.mp4"], 0));
        form.move_selected(false);
        assert_eq!((order(&form), form.selected), (vec!["b.mp4", "a.mp4", "c.mp4"], 1));
        form.move_selected(false);
        assert_eq!((order(&form), form.selected, form.can_move(false)), (vec!["b.mp4", "c.mp4", "a.mp4"], 2, false));
        // That is what is joined.
        assert_eq!(form.request().unwrap().sources, paths(&["b.mp4", "c.mp4", "a.mp4"]));
        // The last one goes, and the next one is selected. Two of them always stay.
        form.remove_selected();
        assert_eq!((order(&form), form.selected, form.can_remove()), (vec!["b.mp4", "c.mp4"], 1, false));
        form.remove_selected();
        assert_eq!(order(&form), ["b.mp4", "c.mp4"]);
    }

    #[test]
    fn keys_and_buttons_do_the_same() {
        let mut desk = Desk::new(form(&["a.mp4", "b.mp4", "c.mp4", "d.mp4"]), Design::Default, LIGHT, 1.0);
        desk.frame();
        desk.press(VK_DOWN, true);
        assert_eq!((order(&desk.window.form), desk.window.form.selected), (vec!["b.mp4", "a.mp4", "c.mp4", "d.mp4"], 1));
        desk.press(VK_DOWN, false);
        assert_eq!((order(&desk.window.form)[2], desk.window.form.selected), ("c.mp4", 2));
        desk.press(VK_UP, true);
        assert_eq!((order(&desk.window.form), desk.window.form.selected), (vec!["b.mp4", "c.mp4", "a.mp4", "d.mp4"], 1));
        desk.press(VK_UP, false);
        desk.press(VK_UP, false);
        assert_eq!(desk.window.form.selected, 0);
        desk.push("concat-down");
        desk.push("concat-down");
        desk.push("concat-up");
        assert_eq!((order(&desk.window.form), desk.window.form.selected), (vec!["c.mp4", "b.mp4", "a.mp4", "d.mp4"], 1));
        desk.push("concat-remove");
        desk.press(VK_DELETE, false);
        assert_eq!(order(&desk.window.form), ["c.mp4", "d.mp4"]);
        desk.press(VK_DELETE, false);
        desk.push("concat-remove");
        assert!(order(&desk.window.form) == ["c.mp4", "d.mp4"] && desk.started.lock().unwrap().is_empty());

        // The mouse selects one of them.
        let rect = Rect::new(24.0, TOP + HEAD + 4.0, 300.0, 0.0);
        desk.state.input.mouse = (rect.x + 60.0, rect.y + EDGE + LINE * 1.5);
        desk.frame();
        (desk.state.input.pressed, desk.state.input.down) = (true, true);
        desk.frame();
        assert_eq!(desk.window.form.selected, 1);
        drop(desk);
        crate::gfx::shutdown();
    }

    #[test]
    fn the_window_hands_over_what_was_chosen() {
        let expected = form(&["a.mp4", "b.mp4"]).request().unwrap();
        assert_eq!(expected.options, ConcatOptions { audio_kbps: 192, ..Default::default() });
        // What is known about them already is enough, although they are not even there.
        assert!(matches!(job_of(expected.clone()), Request::Convert(ConvertRequest { size: Some(2000), .. })));
        let mut desk = Desk::new(form(&["a.mp4", "b.mp4"]), Design::Default, LIGHT, 1.0);
        desk.frame();
        desk.press(VK_RETURN, false);
        desk.go_on();
        assert!(desk.state.close && *desk.started.lock().unwrap() == [expected]);
        let mut desk = Desk::new(form(&["a.mp4", "b.mp4"]), Design::Default, LIGHT, 1.0);
        desk.frame();
        desk.press(VK_ESCAPE, false);
        desk.go_on();
        assert!(desk.state.close && desk.started.lock().unwrap().is_empty());
        // Nothing begins with something that is no film.
        let mut desk = Desk::new(form(&["a.mp4", "x.mp4"]), Design::Default, LIGHT, 1.0);
        desk.frame();
        desk.press(VK_RETURN, false);
        assert!(!desk.state.close && desk.state.later.is_empty());
        drop(desk);
        crate::gfx::shutdown();
    }

    #[test]
    fn all_of_them_together_are_told() {
        let mut form = ConcatForm::with(paths(&["a.mp4", "b.mp4"]), config(false), tools());
        assert_eq!((form.summary(), form.problem(), form.request()), ("동영상 2개".into(), Some(Problem::Asking), None));
        until(&mut form, |form| form.problem().is_none());
        assert_eq!((form.summary(), about(&form.rows[0])), ("동영상 2개 · 총 1:23".into(), "1920×1080 · 0:42".into()));
        let mut form = super::tests::form(&["a.mp4", "x.mp4", "b.mp4"]);
        assert_eq!((form.summary(), about(&form.rows[1]), form.problem()), ("동영상 3개".into(), "이어 붙일 수 없음".into(), Some(Problem::NoFilm)));
        form.select(1);
        form.remove_selected();
        assert_eq!((form.problem(), form.selected), (None, 1));
        let many: Vec<String> = (0..=MOST_CLIPS).map(|at| format!("{at}.mp4")).collect();
        let form = super::tests::form(&many.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(form.problem() == Some(Problem::TooMany) && Problem::TooMany.text().contains("50"));
    }

    #[test]
    fn the_fast_way_is_only_there_where_it_can_be_gone() {
        let mut form = form_with(&["a.mp4", "b.mp4"], true, tools());
        // Nobody gets it without asking for it.
        assert!(form.why_not_fast().is_none() && !form.request().unwrap().options.fast_copy);
        form.fast = true;
        assert!(form.request().unwrap().options.fast_copy);
        // Nobody sees what was chosen before that, but it comes back.
        (form.quality, form.max_height) = (Quality::Small, MaxHeight::P480);
        let chosen = |form: &ConcatForm| form.request().map(|r| (r.options.quality, r.options.max_height)).unwrap();
        assert_eq!(chosen(&form), (Quality::Normal, MaxHeight::Original));
        form.fast = false;
        assert_eq!(chosen(&form), (Quality::Small, MaxHeight::P480));
        form.fast = true;
        form.choose(true);
        assert_eq!((form.why_not_fast(), form.request().unwrap().options.fast_copy), (Some(NOT_SMALL.get()), false));
        let mut form = form_with(&["a.mp4", "small.mp4", "b.mp4"], false, tools());
        form.fast = true;
        assert_eq!((form.why_not_fast(), form.request().unwrap().options.fast_copy), (Some("해상도나 방향이 서로 다릅니다"), false));
        form.select(1);
        form.remove_selected();
        assert!(form.request().unwrap().options.fast_copy);
    }

    #[test]
    fn beginners_get_what_the_preset_says() {
        let mut form = form_with(&["a.mp4", "b.mp4"], true, tools());
        let chosen = |form: &ConcatForm| form.request().map(|r| (r.options.is_small, r.options.quality, r.options.max_height, r.options.audio_kbps)).unwrap();
        form.choose(true);
        assert_eq!(chosen(&form), (true, Quality::Small, MaxHeight::P1080, 128));
        (form.quality, form.max_height) = (Quality::Best, MaxHeight::P480);
        assert_eq!(chosen(&form), (true, Quality::Best, MaxHeight::P480, 128));
        form.config.expert = false;
        assert_eq!(chosen(&form), (true, Quality::Small, MaxHeight::P1080, 128));
        form.choose(false);
        assert_eq!(chosen(&form), (false, Quality::Normal, MaxHeight::Original, 192));
        form.folder = Some(r"D:\다른 곳".into());
        assert_eq!(form.request().unwrap().options.output_dir, Some(r"D:\다른 곳".into()));
        let support = EncoderSupport { libx264: false, ..EncoderSupport::ALL };
        let form = form_with(&["a.mp4", "b.mp4"], false, Tools { ask: Arc::new(move |_, _| Some(support)), ..tools() });
        assert_eq!((form.problem(), form.request()), (Some(Problem::NoEncoder), None));
    }

    /// Without ffmpeg, the films are looked into as far as that goes, and once more when it is there.
    #[test]
    fn ffmpeg_can_be_brought_from_here() {
        let (is_there, probed) = (Arc::<AtomicBool>::default(), Arc::<Mutex<Vec<bool>>>::default());
        let (find, there, seen, plain) = (is_there.clone(), is_there.clone(), probed.clone(), tools().probe);
        let tools = Tools {
            find: Arc::new(move || find.load(Ordering::Relaxed).then(|| r"C:\tools\ffmpeg.exe".into())),
            bring: Arc::new(move |progress| {
                progress.whole.store(100, Ordering::Relaxed);
                there.store(true, Ordering::Relaxed);
                Ok(())
            }),
            probe: Arc::new(move |sources, tool, stop, found| {
                lock(&seen).push(tool.is_some());
                plain(sources, tool, stop, found);
            }),
            ..tools()
        };
        let mut form = ConcatForm::with(paths(&["a.mp4", "x.ts"]), config(true), tools);
        until(&mut form, |form| form.rows.iter().all(|row| row.clip.is_some()) && form.probing.is_none());
        assert!(form.needs_tool() && form.problem() == Some(Problem::NoTool) && form.request().is_none());
        // Ffmpeg may know more about it.
        assert!(!ConcatForm::is_wrong(&form.rows[1]) && *lock(&probed) == [false]);
        let high = form.size().1;
        let mut desk = Desk::new(form, Design::Default, LIGHT, 1.0);
        desk.press(VK_RETURN, false);
        assert!(!desk.state.close);
        desk.push("concat-tool");
        until(&mut desk.window.form, |form| form.rows.iter().all(|row| row.is_certain));
        assert!(*lock(&probed) == [false, true] && desk.window.form.problem() == Some(Problem::NoFilm) && desk.window.form.size().1 != high);

        // Why it did not come, and nobody wants it any more.
        let missing = || Tools { find: Arc::new(|| None), ..super::tests::tools() };
        let mut form = ConcatForm::with(paths(&["a.mp4", "b.mp4"]), config(false), missing());
        form.bring(Waker::none());
        until(&mut form, |form| matches!(&form.tool, Tool::Missing(Some(reason)) if reason == "연결 없음"));
        let wait = |progress: &Progress| {
            while !progress.stop.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(String::new())
        };
        let mut form = ConcatForm::with(paths(&["a.mp4", "b.mp4"]), config(false), Tools { bring: Arc::new(wait), ..missing() });
        form.bring(Waker::none());
        let Tool::Bringing(_, progress) = &form.tool else { panic!() };
        let progress = progress.clone();
        drop(form);
        assert!(progress.stop.is_cancelled());
        drop(desk);
        crate::gfx::shutdown();
    }

    #[test]
    fn whoever_closes_the_window_ends_what_looks_into_the_films() {
        let (began, ended) = (Arc::<AtomicUsize>::default(), Arc::<AtomicBool>::default());
        let (begins, ends) = (began.clone(), ended.clone());
        let probe = move |_: &[PathBuf], _: Option<&Path>, stop: &Control, _: &mut dyn FnMut(&Path, ConcatClip)| {
            begins.fetch_add(1, Ordering::Relaxed);
            while !stop.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            ends.store(true, Ordering::Relaxed);
        };
        let mut form = ConcatForm::with(paths(&["a.mp4", "b.mp4"]), config(false), Tools { probe: Arc::new(probe), ..tools() });
        until(&mut form, |form| began.load(Ordering::Relaxed) == 1 && matches!(form.tool, Tool::Ready(..)));
        // Nobody waits for that, but it has to be over before anything begins.
        assert_eq!(form.problem(), Some(Problem::Looking));
        drop(form);
        let since = Instant::now();
        while !ended.load(Ordering::Relaxed) {
            assert!(since.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Every state in both designs, both modes and both languages. With a folder in DOBONGZIP_FORM_SHOTS, the pictures are kept there.
    #[test]
    fn everything_has_the_room_that_it_needs() {
        // All tests have the same language, so the other one needs a process of its own.
        const ENGLISH: &str = "DOBONGZIP_FORM_ENGLISH";
        let is_english = std::env::var_os(ENGLISH).is_some();
        let other = (!is_english).then(|| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "concatform::tests::everything_has_the_room_that_it_needs"]).env(ENGLISH, "1").stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        });
        dz_engine::lang::set_english(is_english);
        let shots = std::env::var_os("DOBONGZIP_FORM_SHOTS").map(PathBuf::from);
        let _imaging = shots.is_some().then(crate::decode::ImagingThread::new);
        let keep = |desk: &Desk, name: String| {
            if let Some(folder) = &shots {
                let language = if is_english { "en" } else { "ko" };
                crate::gfx::encode_png(&desk.c.read_pixels().unwrap(), &folder.join(format!("concat-{language}-{name}.png"))).unwrap();
            }
        };
        const FEW: [&str; 2] = ["도봉산 여행.mp4", "이름이 아주 길어서 한 줄에 다 들어가지 않는 동영상 파일이라 끝이 잘려서 보이는 것.mov"];
        const MANY: [&str; 8] = ["1.mp4", "small.mp4", "x.mp4", "4.mp4", "5.mp4", "6.mp4", "7.mp4", "8.mp4"];
        for (design, theme, scale) in [(Design::Default, LIGHT, 1.0), (Design::Default, DARK, 1.5), (Design::Classic, LIGHT, 1.25), (Design::Classic, DARK, 2.0)] {
            for (names, expert) in [(&FEW[..], false), (&FEW, true), (&MANY, false), (&MANY, true)] {
                let mut desk = Desk::new(form_with(names, expert, tools()), design, theme, scale);
                desk.frame();
                desk.check_height();
                keep(&desk, format!("{design:?}-{}-{expert}", names.len()));
                for change in [|form: &mut ConcatForm| form.fast = true, |form: &mut ConcatForm| form.choose(true), |form: &mut ConcatForm| form.select(7)] {
                    change(&mut desk.window.form);
                    desk.frame();
                    desk.check_height();
                }
                // It never changes its size only because of that.
                assert!(desk.state.later.is_empty());
                for tool in [Tool::Missing(None), Tool::Missing(Some("연결하지 못했습니다.\n나중에 다시 해 보세요.".into()))] {
                    let mut form = form_with(names, expert, tools());
                    form.tool = tool;
                    let mut desk = Desk::new(form, design, theme, scale);
                    desk.frame();
                    desk.check_height();
                    keep(&desk, format!("{design:?}-{}-{expert}-missing", names.len()));
                }
            }
        }
        // Windows makes it no higher than the screen: 768 lines at 150%.
        for scale in [1.0, 1.5] {
            for names in [&FEW[..], &MANY] {
                for tool in [Some(Tool::Missing(None)), Some(Tool::Missing(Some("연결하지 못했습니다.\n나중에 다시 해 보세요.".into()))), None] {
                    let (is_missing, mut form) = (tool.is_some(), form_with(names, true, tools()));
                    if let Some(tool) = tool {
                        form.tool = tool;
                    }
                    let mut desk = Desk::new(form, Design::Default, LIGHT, scale);
                    desk.c = Canvas::offscreen(WIDE, 476.0, scale).unwrap();
                    desk.frame();
                    keep(&desk, format!("short-{scale}-{}-{is_missing}", names.len()));
                    let room = 476.0 - TOP - FOOT + 0.5;
                    if !is_missing {
                        // There is more than fits, and the wheel brings the rest of it.
                        assert!(desk.window.form.content > room);
                        desk.state.input.mouse = (WIDE / 2.0, 476.0 - FOOT - 20.0);
                        desk.state.input.wheel = 10.0;
                        (0..3).for_each(|_| desk.frame());
                        keep(&desk, format!("short-{scale}-{}-end", names.len()));
                    }
                    assert!(desk.window.form.content <= room, "{} instead of {room}", desk.window.form.content);
                }
            }
        }
        window::set_design(Design::Default);
        crate::gfx::shutdown();
        if let Some(other) = other {
            let output = other.wait_with_output().unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && said.contains("1 passed"), "{said}");
        }
    }

    #[test]
    fn texts_fit_in_both_languages() {
        let c = Canvas::offscreen(WIDTH, 100.0, 1.0).unwrap();
        let both = |text: Text| [text.0, text.1];
        const INNER: f32 = WIDTH - 48.0;
        for (title, detail) in PRESETS {
            let room = (INNER - GAP) / 2.0 - 24.0;
            assert!(both(title).iter().all(|text| c.text_width(text, STRONG) <= room), "{title:?}");
            assert!(both(detail).iter().all(|text| c.text_width(text, SMALL) <= room), "{detail:?}");
        }
        assert!(both(FAST).iter().all(|text| c.text_width(text, BODY) <= INNER - 27.0));
        let clip = |name: &str, size| ConcatClip::sample(name, size, 1.0, true);
        let reasons = [
            why_not_fast(&[ConcatClip::default(), ConcatClip::default()]),
            why_not_fast(&[clip("a", (640, 480)), clip("b", (320, 240))]),
            why_not_fast(&[clip("a", (640, 480)), ConcatClip::sample("b", (640, 480), 1.0, false)]),
        ];
        for text in reasons.into_iter().flatten().chain([FAST_IS, NOT_SMALL]).flat_map(both) {
            assert!(c.text_width(text, SMALL) <= INNER - 27.0, "{text}");
        }
        for text in both(ORIGINALS_STAY) {
            assert!(c.paragraph_height(INNER, text, SMALL, 17.0, 9) <= SAID, "{text}");
        }
        for text in both(TOOL_IS) {
            assert!(c.paragraph_height(INNER - 76.0 - 12.0 - 120.0, text, SMALL, 17.0, 9) <= 34.0, "{text}");
        }
        let half = (WIDE - 48.0 - COLUMN_GAP) / 2.0 - LABEL;
        for text in QUALITIES.map(|(name, _)| name).into_iter().chain(HEIGHTS.map(|(name, _)| name)).flat_map(both) {
            assert!(c.text_width(text, STRONG) + 4.0 <= (half - 6.0) / 4.0, "{text}");
        }
        for label in [QUALITY, RESOLUTION].into_iter().flat_map(both) {
            assert!(c.text_width(label, BODY) + 6.0 <= LABEL, "{label}");
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// One of them has changed after somebody has looked into it, so that they have to be made anew after all.
    #[test]
    fn the_fast_way_never_makes_films_smaller() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = crate::stream::tests::Folder::new("concatform-fallback");
        let make = |name: &str, how: &[&str]| crate::concat::tests::film(&tool, &folder, name, "red:s=1280x720:r=30", Some(440), 1.0, how);
        let sources = vec![make("a.mp4", &[]), make("b.mp4", &[])];
        let own = tool.clone();
        let real = Tools { find: Arc::new(move || Some(own.clone())), ..Tools::new(&config(true)) };
        let mut form = ConcatForm::with(sources.clone(), config(true), real);
        until(&mut form, |form| form.problem().is_none());
        (form.max_height, form.fast) = (MaxHeight::P480, true);
        let request = form.request().unwrap();
        assert!(request.options.fast_copy);
        make("b.mp4", &["-preset", "slow", "-profile:v", "high"]);
        let done = concat::concat(&tool, &sources, &request.options, &Control::default(), &mut |_| {}).unwrap();
        assert!(!done.was_copied);
        let mut size = None;
        probe_clips(&[done.path], Some(&tool), &Control::default(), |_, clip| size = clip.size());
        assert_eq!(size, Some((1280, 720)));
    }

    /// From the form through the job to the new file.
    #[test]
    fn films_are_joined_in_the_order_of_the_list() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = crate::stream::tests::Folder::new("concatform-e2e");
        let make = |name: &str, picture: &str, tone, seconds| crate::concat::tests::film(&tool, &folder, name, picture, tone, seconds, &[]);
        let sources = vec![make("a.mp4", "red:s=320x240:r=30", Some(440), 1.0), make("b.mkv", "blue:s=160x240:r=25", None, 2.0)];
        let own = tool.clone();
        let real = Tools { find: Arc::new(move || Some(own.clone())), ..Tools::new(&config(false)) };
        let mut form = ConcatForm::with(sources.clone(), config(false), real);
        until(&mut form, |form| form.problem().is_none());
        assert_eq!((form.summary(), form.why_not_fast().is_some()), ("동영상 2개 · 총 0:03".into(), true));
        form.move_selected(false);
        let request = form.request().unwrap();
        assert_eq!(request.sources, [sources[1].clone(), sources[0].clone()]);
        let job = crate::job::Job::start(vec![job_of(request)], Config::default(), Waker::none(), None);
        let since = Instant::now();
        while !job.state().finished {
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(20));
        }
        let state = job.state();
        let done = state.reports[0].result.as_ref().unwrap().converted.clone().unwrap();
        assert_eq!((done.output.clone(), done.note), (folder.0.join("b 이어붙이기.mp4"), None));
        assert!(done.output.is_file() && sources.iter().all(|path| path.is_file()));
        assert_eq!(done.source_bytes, sources.iter().map(|path| path.metadata().unwrap().len()).sum::<u64>());
    }
}
