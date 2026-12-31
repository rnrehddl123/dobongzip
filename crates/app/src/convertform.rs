//! Asks for the format that some pictures are to have, how large they are to be and where they go, converts them, and says what has become of
//! them. If a format needs ffmpeg and there is none, it can be brought here without leaving the question.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dz_engine::lang::{many, tr, Text};
use dz_engine::trf;
use dz_engine::util::format_size;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

use crate::app::Go;
use crate::command::ConvertKind;
use crate::config::Config;
use crate::convert::{convert_photos, ConvertInput, ConvertOutcome, MaxSize, PhotoFormat, PhotoPlan, PhotoQuality, PhotoResize, Progress};
use crate::decode::ImagingThread;
use crate::ffmpeg;
use crate::gfx::{Align, Rect};
use crate::job::Notify;
use crate::prompts::HEADING;
use crate::session::{self, StayAlive};
use crate::task::Task;
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Look, Ui};
use crate::window::Waker;
use crate::{shell, stills, update};

/// Opens the window that converts films, music and animated pictures. Runs outside of any frame. `notify` hears of every file that is done.
pub fn open_media_convert(sources: Vec<PathBuf>, kind: ConvertKind, over: Option<isize>, notify: Option<Notify>, config: &Config) -> Result<(), String> {
    let form_kind = match kind {
        ConvertKind::Video => crate::mediaform::FormKind::Video,
        ConvertKind::Audio => crate::mediaform::FormKind::Audio,
        ConvertKind::AnimatedGif => crate::mediaform::FormKind::AnimatedGif,
        ConvertKind::Photo => return Err(tr("이 종류의 파일은 여기에서 변환할 수 없습니다.", "Files of this kind cannot be converted here.").into()),
    };
    crate::mediaform::launch(sources, form_kind, None, None, over, notify, config);
    Ok(())
}

type Bring = dyn Fn(&update::Progress) -> Result<(), String> + Send + Sync;

/// What reaches out of this window. Tests bring something else.
#[derive(Clone)]
struct Tools {
    find: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    bring: Arc<Bring>,
}

impl Default for Tools {
    fn default() -> Tools {
        Tools { find: Arc::new(|| ffmpeg::find(Config::load().ffmpeg_path.as_deref())), bring: Arc::new(update::bring_ffmpeg) }
    }
}

/// Ffmpeg on its way here, and in the end where it is.
struct Bringing(Task<Result<Option<PathBuf>, String>>, Arc<update::Progress>);

/// Nobody waits for it any more.
impl Drop for Bringing {
    fn drop(&mut self) {
        self.1.stop.cancel();
    }
}

enum Step {
    Choose,
    Working(Arc<Progress>, Task<ConvertOutcome>),
    Done(ConvertOutcome),
    /// Something that nobody has expected.
    Broken,
}

pub struct ConvertForm {
    sources: Vec<ConvertInput>,
    /// Which of [`PhotoFormat::ALL`] is chosen.
    format: usize,
    /// The same for [`PhotoQuality::ALL`], [`PhotoResize::ALL`] and [`MaxSize::ALL`].
    quality: usize,
    resize: usize,
    max_size: usize,
    /// Where the new files go, unless that is next to the originals. It is not remembered.
    folder: Option<PathBuf>,
    /// Somebody has just chosen that.
    picked: Rc<RefCell<Option<PathBuf>>>,
    step: Step,
    /// Height of everything that can be chosen.
    rows: f32,
    /// Height of the list with the reasons.
    reasons: f32,
    tools: Tools,
    /// Where ffmpeg is, or that it is nowhere. `None` until somebody chooses a format that needs it.
    ffmpeg: Option<Option<PathBuf>>,
    /// Looks for it, which may take a moment on a slow disk.
    finding: Option<Task<Option<PathBuf>>>,
    bringing: Option<Bringing>,
    /// Why it has not come.
    regret: Option<String>,
}
/// Whoever closes the window does not want the rest any more.
impl Drop for ConvertForm {
    fn drop(&mut self) {
        if let Step::Working(progress, _) = &self.step {
            progress.control.cancel();
        }
    }
}

const WIDTH: f32 = 440.0;
/// There is more to choose from than to be said afterwards.
const WIDE: f32 = 520.0;
const LINE: f32 = 20.0;
/// Something that can be chosen, and the space below it.
const ROW: f32 = 34.0;
const GAP: f32 = 8.0;
/// Width of what is written before it.
const LABEL: f32 = 96.0;
const QUALITY: Text = Text("품질", "Quality");
const SIZE: Text = Text("크기", "Size");
const MOST: Text = Text("최대 용량", "Max. file size");
const PLACE: Text = Text("저장 폴더", "Save in");
const BESIDE: Text = Text("원본과 같은 폴더", "Same folder as the original");
const CHANGE: Text = Text("바꾸기…", "Change…");
const CAMERA: Text = Text("촬영 정보와 위치 정보는 빠집니다.", "Camera details and location are not kept.");

/// What a format is good for.
fn about(format: PhotoFormat) -> Text {
    match format {
        PhotoFormat::Jpg => Text("용량이 작습니다. 투명한 곳은 흰색이 됩니다.", "Small files. Transparent areas become white."),
        PhotoFormat::Png => Text("화질이 그대로지만 용량이 커집니다.", "Keeps the quality, but the files are larger."),
        PhotoFormat::Webp => Text("용량이 작고, 투명한 곳도 그대로 둡니다.", "Small files that keep transparent areas."),
        PhotoFormat::Avif => Text("용량이 더 작고, 투명한 곳도 그대로 둡니다. 못 여는 프로그램도 있습니다.", "Even smaller. Keeps transparent areas. Not every program opens it."),
    }
}

/// What could be done with files that have the format already.
fn way_out(format: PhotoFormat) -> Text {
    match format.is_lossy() {
        true => Text("크기나 품질을 바꾸면 변환합니다.", "Choose another size or quality to convert."),
        false => Text("크기를 바꾸면 변환합니다.", "Choose another size to convert."),
    }
}

/// Writes the label of a row and lets somebody choose from the rest of it.
fn choice(ui: &mut Ui, key: &str, mut row: Rect, label: Text, names: &[String], chosen: &mut usize) {
    ui.c.text(row.cut_left(LABEL, 0.0), label.get(), BODY, Align::Left, ui.t.dim);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    ui.segments(key, row, &names, chosen);
}
/// What somebody wants who is asked for a format.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Convert,
    Close,
    /// Brings ffmpeg here.
    Bring,
    /// Not any more.
    Stop,
}

impl ConvertForm {
    pub fn new(sources: Vec<PathBuf>) -> ConvertForm {
        ConvertForm::of(sources.into_iter().map(ConvertInput::from).collect())
    }

    /// Also for pictures that are no files.
    pub fn of(sources: Vec<ConvertInput>) -> ConvertForm {
        ConvertForm::with(sources, Tools::default())
    }

    fn with(sources: Vec<ConvertInput>, tools: Tools) -> ConvertForm {
        let usual = PhotoQuality::ALL.iter().position(|quality| *quality == PhotoQuality::default()).unwrap_or(0);
        let mut form = ConvertForm {
            sources,
            format: 0,
            quality: usual,
            resize: 0,
            max_size: 0,
            folder: None,
            picked: Rc::default(),
            step: Step::Choose,
            rows: 0.0,
            reasons: 0.0,
            tools,
            ffmpeg: None,
            finding: None,
            bringing: None,
            regret: None,
        };
        // The first one that has something to do.
        let has_work = |format: &usize| form.sources.iter().any(|source| !PhotoFormat::ALL[*format].is_format_of(&source.name()));
        form.format = (0..PhotoFormat::ALL.len()).find(has_work).unwrap_or(0);
        form
    }

    #[cfg(debug_assertions)]
    pub fn done(mut self, outcome: ConvertOutcome) -> ConvertForm {
        self.step = Step::Done(outcome);
        self
    }

    /// Somebody has chosen WebP, the first one that needs it, on a computer without ffmpeg.
    #[cfg(debug_assertions)]
    pub fn lacking(mut self) -> ConvertForm {
        self.tools.find = Arc::new(|| None);
        self.ffmpeg = Some(None);
        self.format = PhotoFormat::ALL.iter().position(|format| format.needs_ffmpeg()).unwrap_or(0);
        self
    }

    /// Those of them that are files.
    #[cfg(test)]
    pub fn sources(&self) -> Vec<PathBuf> {
        self.sources.iter().filter_map(|source| if let ConvertInput::File(path) = source { Some(path.clone()) } else { None }).collect()
    }

    #[cfg(test)]
    pub fn inputs(&self) -> &[ConvertInput] {
        &self.sources
    }

    fn chosen(&self) -> PhotoFormat {
        PhotoFormat::ALL[self.format]
    }

    fn plan(&self) -> PhotoPlan {
        PhotoPlan {
            quality: PhotoQuality::ALL[self.quality],
            resize: PhotoResize::ALL[self.resize],
            max_size: MaxSize::ALL[self.max_size],
            folder: self.folder.clone(),
            ..PhotoPlan::new(self.chosen()).with_ffmpeg(self.ffmpeg.clone().flatten())
        }
    }

    /// How many of them there is nothing to do for.
    fn same(&self) -> usize {
        let plan = self.plan();
        self.sources.iter().filter(|source| plan.is_done_with(&source.name())).count()
    }

    fn what(&self) -> String {
        match self.sources.as_slice() {
            [one] => one.name(),
            all => trf!("사진 {}장", all.len(); "{}", many(all.len() as u64, "picture")),
        }
    }

    fn start(&mut self, waker: Waker) {
        let (progress, alive) = (Arc::<Progress>::default(), StayAlive::new());
        let (own, stops) = (progress.clone(), progress.clone());
        let unfinished = session::Unfinished::new(move || stops.control.cancel());
        let (plan, sources) = (self.plan(), self.sources.clone());
        // Whoever goes on with another format does not need it.
        self.bringing = None;
        let task = Task::start(waker, move || {
            // The last one here is the first one to go.
            let (_alive, _unfinished) = (alive, unfinished);
            let _imaging = ImagingThread::new();
            convert_photos(&sources, &plan, &own)
        });
        self.step = Step::Working(progress, task);
    }
    /// Goes on when the work is over. True if there is nothing to be said about it.
    fn check(&mut self, ui: &mut Ui) -> bool {
        let Step::Working(_, task) = &self.step else { return false };
        let Some(result) = task.poll() else { return false };
        ui.s.animating = true;
        self.step = result.map_or(Step::Broken, Step::Done);
        // Whoever stops it before anything has happened knows that.
        matches!(&self.step, Step::Done(outcome) if outcome.was_stopped && outcome.converted.is_empty() && outcome.failed.is_empty())
    }

    /// Nothing but ffmpeg is missing for the format that is chosen. As long as somebody looks for it, nobody knows that.
    fn is_lacking(&self) -> bool {
        self.chosen().needs_ffmpeg() && (self.ffmpeg == Some(None) || self.bringing.is_some())
    }

    fn has_tool(&self) -> bool {
        !self.chosen().needs_ffmpeg() || matches!(self.ffmpeg, Some(Some(_)))
    }

    fn bring(&mut self, waker: Waker) {
        self.regret = None;
        let (tools, progress) = (self.tools.clone(), Arc::<update::Progress>::default());
        let own = progress.clone();
        let get = move || {
            // It may have come in the meantime.
            if let Some(there) = (tools.find)() {
                return Ok(Some(there));
            }
            (tools.bring)(&own)?;
            Ok((tools.find)())
        };
        self.bringing = Some(Bringing(Task::start(waker, get), progress));
    }

    /// Looks for ffmpeg as soon as somebody needs it, but never within a frame, and goes on when it has come.
    fn look_after_ffmpeg(&mut self, ui: &mut Ui, waker: Waker) {
        if let Some(Bringing(task, _)) = &self.bringing {
            let trouble = || tr("FFmpeg를 받지 못했습니다.", "Could not download FFmpeg.").to_string();
            match task.poll() {
                None => return ui.wake_in(0.1),
                Some(Ok(Ok(found))) => {
                    self.regret = found.is_none().then(trouble);
                    self.ffmpeg = Some(found);
                    // Pictures that could not be shown for want of it are worth another try.
                    stills::helper_has_come();
                }
                Some(Ok(Err(why))) => (self.ffmpeg, self.regret) = (Some(None), Some(why)),
                Some(Err(_)) => (self.ffmpeg, self.regret) = (Some(None), Some(trouble())),
            }
            self.bringing = None;
            ui.s.animating = true;
        } else if let Some(found) = self.finding.as_ref().and_then(Task::poll) {
            self.finding = None;
            self.ffmpeg = Some(found.unwrap_or(None));
            ui.s.animating = true;
        } else if self.ffmpeg.is_none() && self.finding.is_none() && self.chosen().needs_ffmpeg() {
            let find = self.tools.find.clone();
            self.finding = Some(Task::start(waker, move || find()));
        }
    }
    /// `Some` closes it, with something to do or without.
    pub fn frame(&mut self, ui: &mut Ui, waker: Waker) -> Option<Option<Go>> {
        if self.check(ui) {
            return Some(None);
        }
        match &self.step {
            Step::Choose => {
                self.look_after_ffmpeg(ui, waker);
                match self.choose(ui)? {
                    Answer::Close => return Some(None),
                    Answer::Convert => self.start(waker),
                    Answer::Bring => self.bring(waker),
                    Answer::Stop => self.bringing = None,
                }
                ui.s.animating = true;
                None
            }
            Step::Working(progress, _) => {
                working(ui, progress, self.sources.len());
                None
            }
            Step::Done(outcome) => {
                let is_over = summary(ui, outcome, PhotoFormat::ALL[self.format], &mut self.reasons);
                // The new files are in the folder that is shown.
                is_over.then(|| (!outcome.converted.is_empty()).then_some(Go::Reload))
            }
            Step::Broken => {
                let text = tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.");
                // Some of them may be there.
                crate::prompts::notice(ui, "convert-broken", tr("변환하지 못했습니다", "Could not convert"), text).then_some(Some(Go::Reload))
            }
        }
    }

    /// Everything between the title and the buttons.
    fn height(&self) -> f32 {
        /// Room for what is said about ffmpeg if there is none.
        const HELP: f32 = 10.0 + LINE + 4.0 + 18.0;
        let rows = if self.chosen().is_lossy() { 4.0 } else { 2.0 };
        36.0 + 10.0 + LINE + 10.0 + rows * (ROW + GAP) + 2.0 * (LINE + 2.0) + if self.is_lacking() { HELP } else { 0.0 }
    }

    fn choose(&mut self, ui: &mut Ui) -> Option<Answer> {
        const HEAD: f32 = 20.0 + 24.0 + 2.0 + 18.0 + 14.0;
        const FOOT: f32 = 12.0 + 36.0 + 20.0;
        if let Some(folder) = self.picked.take() {
            self.folder = Some(folder);
        }
        let mut answer = None;
        let what = self.what();
        let chosen = self.format;
        let is_lacking = self.is_lacking();
        ui.dialog("convert", WIDE, HEAD + self.height() + FOOT, |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut body = card.inset_xy(24.0, 20.0);
            c.text(body.cut_top(24.0, 2.0), tr("다른 형식으로 변환", "Convert to another format"), HEADING, Align::Left, t.text);
            c.text(body.cut_top(18.0, 14.0), &what, SMALL, Align::Left, t.dim);
            // A low window does not have room for all of it.
            let view = Rect { h: (card.bottom() - FOOT - body.y).max(0.0), ..body };
            self.rows = ui.scroll_area("convert-rows", view, self.rows, |ui, rows| self.options(ui, rows, is_lacking));
            let mut row = Rect::new(body.x, card.bottom() - 56.0, body.w, 36.0);
            if is_lacking {
                let (wish, label, look) = match self.bringing {
                    Some(_) => (Answer::Stop, tr("받기 취소", "Stop download"), Look::Normal),
                    None => (Answer::Bring, tr("FFmpeg 받기", "Get FFmpeg"), Look::Primary),
                };
                if ui.button("convert-ffmpeg", row.cut_left(ui.button_width(label, false), 8.0), None, label, look) {
                    answer = Some(wish);
                }
            }
            // If it was chosen just now, nobody has looked for ffmpeg yet.
            let is_possible = self.same() < self.sources.len() && self.has_tool();
            let yes = tr("변환", "Convert");
            let go = ui.button("convert-yes", row.cut_right(ui.button_width(yes, false).max(92.0), 8.0), None, yes, if is_possible { Look::Primary } else { Look::Normal });
            let close = ui.button("convert-no", row.cut_right(76.0, 0.0), None, tr("취소", "Cancel"), Look::Normal) || ui.key(VK_ESCAPE);
            // Only now, because Enter belongs to the button that has the keyboard.
            if close {
                answer = Some(Answer::Close);
            } else if (go || ui.key(VK_RETURN)) && is_possible {
                answer = Some(Answer::Convert);
            }
        });
        if self.format != chosen {
            // Somebody may have installed it since the last time.
            self.ffmpeg = self.ffmpeg.take().filter(Option::is_some);
            self.regret = None;
        }
        answer
    }

    /// All that can be chosen, and what comes of it. Returns where it ends.
    fn options(&mut self, ui: &mut Ui, mut body: Rect, is_lacking: bool) -> f32 {
        let (c, t) = (ui.c, ui.t);
        ui.segments("convert-format", body.cut_top(36.0, 10.0), &PhotoFormat::ALL.map(PhotoFormat::label), &mut self.format);
        let format = self.chosen();
        c.text(body.cut_top(LINE, 10.0), about(format).get(), BODY, Align::Left, t.dim);
        if format.is_lossy() {
            choice(ui, "convert-quality", body.cut_top(ROW, GAP), QUALITY, &PhotoQuality::ALL.map(|quality| quality.label().get().to_string()), &mut self.quality);
        }
        choice(ui, "convert-size", body.cut_top(ROW, GAP), SIZE, &PhotoResize::ALL.map(PhotoResize::label), &mut self.resize);
        if format.is_lossy() {
            choice(ui, "convert-most", body.cut_top(ROW, GAP), MOST, &MaxSize::ALL.map(MaxSize::label), &mut self.max_size);
        }
        self.place(ui, body.cut_top(ROW, GAP));
        let (same, label) = (self.same(), format.label());
        let skips = match same {
            0 => tr("새 파일로 저장합니다. 원본은 그대로 둡니다.", "Makes new files. The originals stay.").to_string(),
            _ if same == self.sources.len() => trf!("이미 {label} 파일입니다. {}", "Already in {label} format. {}", way_out(format).get()),
            _ => trf!("이미 {label}인 {same}개는 건너뜁니다. 원본은 그대로 둡니다."; "Skips {} already in {label} format. The originals stay.", many(same as u64, "file")),
        };
        for text in [CAMERA.get(), &skips] {
            c.text(body.cut_top(LINE, 2.0), text, BODY, Align::Left, t.dim);
        }
        if is_lacking {
            body.cut_top(10.0, 0.0);
            self.about_ffmpeg(ui, body.cut_top(LINE + 4.0 + 18.0, 0.0));
        }
        body.y
    }

    /// Where the new files go.
    fn place(&mut self, ui: &mut Ui, mut row: Rect) {
        ui.c.text(row.cut_left(LABEL, 0.0), PLACE.get(), BODY, Align::Left, ui.t.dim);
        let usual = self.sources.first().map(|source| source.folder().to_path_buf());
        if ui.button("convert-folder", row.cut_right(ui.button_width(CHANGE.get(), false), 8.0), None, CHANGE.get(), Look::Normal) {
            let (picked, folder) = (self.picked.clone(), self.folder.clone().or(usual.clone()));
            ui.later(move |hwnd| *picked.borrow_mut() = shell::pick_folder(hwnd, tr("변환한 파일을 저장할 폴더", "Folder for the converted files"), folder.as_deref()));
        }
        // Whoever looks into an archive does not see a folder, so it is named.
        let has_files = self.sources.iter().all(|source| matches!(source, ConvertInput::File(_)));
        if self.folder.is_some() && ui.icon_button("convert-folder-reset", row.cut_right(34.0, 8.0), icon::CANCEL, tr("처음 폴더로", "Back to the first folder"), true) {
            self.folder = None;
        }
        let path = self.folder.clone().or(usual.filter(|_| !has_files)).map(|folder| folder.to_string_lossy().into_owned());
        ui.c.text(row, path.as_deref().unwrap_or(BESIDE.get()), BODY, Align::Left, ui.t.text);
        if let Some(path) = path.filter(|path| ui.c.text_width(path, BODY) > row.w) {
            ui.tip(id("convert-folder-path"), row, ui.is_over(row), &path);
        }
    }
    /// Why it is needed and where it comes from, or how much of it has come.
    fn about_ffmpeg(&self, ui: &mut Ui, mut rows: Rect) {
        const SOURCE: Text = Text("공식 출처 ffmpeg.org", "Official source: ffmpeg.org");
        let (c, t) = (ui.c, ui.t);
        let (first, mut second) = (rows.cut_top(LINE, 4.0), rows.cut_top(18.0, 0.0));
        let Some(Bringing(_, progress)) = &self.bringing else {
            let label = self.chosen().label();
            let why = trf!("{label}로 변환하려면 FFmpeg가 필요합니다. 한 번만 받으면 됩니다.", "{label} needs FFmpeg. It only has to be downloaded once.");
            // The rest of a longer one says what to do about it, and that is to try again.
            let text = self.regret.as_deref().and_then(|regret| regret.lines().next()).unwrap_or(&why);
            c.text(first, text, BODY, Align::Left, t.text);
            // Whoever does not want to get it from here can do that there.
            if ui.link("convert-source", second.x, second.y, second.h, SOURCE.get(), SMALL) {
                ui.later(|_| shell::open_address(update::FFMPEG_PAGE));
            }
            second.cut_left(c.text_width(SOURCE.get(), SMALL), 0.0);
            c.text(second, &format!("  ·  {}", update::about_ffmpeg()), SMALL, Align::Left, t.dim);
            return;
        };
        let (done, whole) = (progress.done.load(Ordering::Relaxed), progress.whole.load(Ordering::Relaxed));
        let said = match done {
            0 => tr("FFmpeg를 받는 중입니다 · 연결하는 중…", "Downloading FFmpeg · Connecting…").to_string(),
            _ if done < whole => trf!("FFmpeg를 받는 중입니다 · {} / {}", "Downloading FFmpeg · {} / {}", format_size(done), format_size(whole)),
            _ => tr("FFmpeg의 압축을 푸는 중…", "Unpacking FFmpeg…").to_string(),
        };
        c.text(first, &said, BODY.tabular(), Align::Left, t.text);
        let line = Rect { y: second.y + 6.0, h: 5.0, ..second };
        c.fill(line, 2.5, t.text.fade(0.12));
        let part = if whole > 0 { (done as f32 / whole as f32).min(1.0) } else { 0.0 };
        c.fill(Rect { w: (line.w * part).max(5.0), ..line }, 2.5, t.accent);
    }
}

/// The one that is being converted comes to its end first, so it may take a moment until this goes away.
fn working(ui: &mut Ui, progress: &Progress, count: usize) {
    ui.dialog("convert-work", WIDTH, 134.0, |ui, card| {
        let (c, t) = (ui.c, ui.t);
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 0.0), tr("변환하는 중", "Converting"), HEADING, Align::Left, t.text);
        let mut row = Rect::new(body.x, card.bottom() - 58.0, body.w, 38.0);
        let spin = row.cut_left(20.0, 10.0);
        ui.spinner((spin.cx(), spin.cy()), 7.5);
        let is_stopping = progress.control.is_cancelled();
        let stop = !is_stopping && ui.button("convert-stop", row.cut_right(76.0, 8.0), None, tr("취소", "Cancel"), Look::Normal);
        let done = progress.done.load(Ordering::Relaxed);
        let text = if is_stopping { tr("멈추는 중…", "Stopping…").to_string() } else { format!("{done} / {count}") };
        c.text(row, &text, BODY.tabular(), Align::Left, t.dim);
        if stop || ui.key(VK_ESCAPE) {
            progress.control.cancel();
            ui.s.animating = true;
        }
    });
}

/// What has become of them, apart from the reasons.
fn result_lines(outcome: &ConvertOutcome, format: PhotoFormat) -> Vec<String> {
    let label = format.label();
    let count = |count: usize| many(count as u64, "file");
    let lines = [
        (outcome.converted.len(), trf!("{label} 파일 {}개를 만들었습니다.", outcome.converted.len(); "Made {}.", many(outcome.converted.len() as u64, &format!("{label} file")))),
        (outcome.converted.len(), trf!("용량: {} → {}", "Size: {} → {}", format_size(outcome.source_bytes), format_size(outcome.output_bytes))),
        (outcome.skipped, trf!("이미 {label}인 {}개는 건너뛰었습니다.", outcome.skipped; "Skipped {} already in {label} format.", count(outcome.skipped))),
        (outcome.failed.len(), trf!("{}개는 변환하지 못했습니다.", outcome.failed.len(); "Could not convert {}.", count(outcome.failed.len()))),
    ];
    lines.into_iter().filter(|(count, _)| *count > 0).map(|(_, line)| line).collect()
}

/// True when somebody has read it.
fn summary(ui: &mut Ui, outcome: &ConvertOutcome, format: PhotoFormat, reasons: &mut f32) -> bool {
    const MOST: f32 = 190.0;
    const INNER: f32 = WIDTH - 48.0;
    let title = match outcome {
        _ if outcome.was_stopped => tr("변환을 멈췄습니다", "Stopped converting"),
        _ if outcome.failed.is_empty() => tr("변환을 마쳤습니다", "Conversion finished"),
        _ if outcome.converted.is_empty() => tr("변환하지 못했습니다", "Could not convert"),
        _ => tr("일부만 변환했습니다", "Only some were converted"),
    };
    let lines = result_lines(outcome, format);
    let height_of = |ui: &Ui, why: &str| ui.c.paragraph_height(INNER - 12.0, why, SMALL, 18.0, 4);
    // As high as the first few need. There may be thousands of them.
    let needed: f32 = outcome.failed.iter().take(6).map(|(_, why)| LINE + height_of(ui, why) + 8.0).sum();
    let list = if outcome.failed.is_empty() { 0.0 } else { needed.min(MOST) + 10.0 };
    let height = 20.0 + 24.0 + 10.0 + lines.len() as f32 * (LINE + 2.0) + list + 16.0 + 36.0 + 20.0;
    let mut is_over = false;
    ui.dialog("convert-done", WIDTH, height, |ui, card| {
        let (c, t) = (ui.c, ui.t);
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 10.0), title, HEADING, Align::Left, t.text);
        for line in &lines {
            c.text(body.cut_top(LINE, 2.0), line, BODY, Align::Left, t.dim);
        }
        if !outcome.failed.is_empty() {
            body.cut_top(8.0, 0.0);
            let view = Rect { h: (card.bottom() - 72.0 - body.y).max(0.0), ..body };
            *reasons = ui.scroll_area("convert-reasons", view, *reasons, |ui, rows| {
                let mut y = rows.y;
                for (name, why) in &outcome.failed {
                    let is_seen = |height: f32| y + height > view.y && y < view.bottom();
                    if is_seen(LINE) {
                        c.text(Rect::new(rows.x, y, INNER - 12.0, LINE), name, STRONG, Align::Left, t.text);
                    }
                    y += LINE;
                    let height = height_of(ui, why);
                    c.paragraph(Rect::new(rows.x, y, INNER - 12.0, height), why, SMALL, Align::Left, t.dim, 18.0, 4);
                    y += height + 8.0;
                }
                y
            });
        }
        let mut row = Rect::new(body.x, card.bottom() - 56.0, body.w, 36.0);
        let close = ui.button("convert-close", row.cut_right(92.0, 0.0), None, tr("닫기", "Close"), Look::Primary);
        is_over = close || ui.key(VK_ESCAPE) || ui.key(VK_RETURN);
    });
    is_over
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use crate::config::Design;
    use crate::decode::size_of;
    use crate::gfx::{self, Canvas, Color, Pixels};
    use crate::stream::tests::Folder;
    use crate::theme::LIGHT;
    use crate::ui::{Key, State};
    use windows::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_SPACE};

    struct Desk(Canvas, State, ConvertForm);

    impl Desk {
        fn new(sources: Vec<PathBuf>) -> Desk {
            Desk(Canvas::offscreen(640.0, 480.0, 1.0).unwrap(), State::default(), ConvertForm::new(sources))
        }

        fn press(&mut self, key: Option<VIRTUAL_KEY>) -> Option<Option<Go>> {
            self.1.input.keys = key.map(|key| Key { code: key.0, ctrl: false, shift: false, alt: false, again: false }).into_iter().collect();
            let mut ui = Ui::begin(&self.0, LIGHT, &mut self.1);
            let result = self.2.frame(&mut ui, Waker::none());
            ui.end();
            result
        }

        /// Until the work is over.
        fn wait(&mut self) -> Option<Option<Go>> {
            let since = Instant::now();
            while matches!(self.2.step, Step::Working(..)) && since.elapsed() < Duration::from_secs(60) {
                if let Some(result) = self.press(None) {
                    return Some(result);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        }
    }

    fn picture() -> Vec<u8> {
        let _imaging = ImagingThread::new();
        gfx::png(&Pixels { width: 40, height: 30, data: vec![255; 40 * 30 * 4] }).unwrap()
    }

    #[test]
    fn it_begins_with_a_format_that_is_another_one() {
        let format = |names: &[&str]| PhotoFormat::ALL[ConvertForm::new(names.iter().map(PathBuf::from).collect()).format];
        assert_eq!(format(&["a.png", "b.heic"]), PhotoFormat::Jpg);
        assert_eq!(format(&["a.jpg", "b.heic"]), PhotoFormat::Jpg);
        assert_eq!(format(&["a.jpg", "b.JPEG"]), PhotoFormat::Png);
    }

    #[test]
    fn it_converts_and_says_what_has_become_of_it() {
        let folder = Folder::new("convert-form");
        let sources = vec![folder.write("a.png", picture()), folder.write("b.webp", "x"), folder.write("c.jpg", "x")];
        let mut desk = Desk::new(sources.clone());
        assert!(desk.press(None).is_none() && matches!(desk.2.step, Step::Choose));
        assert!(desk.press(Some(VK_RETURN)).is_none() && matches!(desk.2.step, Step::Working(..)));
        assert!(desk.wait().is_none());
        let Step::Done(outcome) = &desk.2.step else { panic!() };
        let length = |name: &str| format_size(folder.0.join(name).metadata().unwrap().len());
        let sizes = format!("용량: {} → {}", length("a.png"), length("a.jpg"));
        assert_eq!(result_lines(outcome, PhotoFormat::Jpg), ["JPG 파일 1개를 만들었습니다.", &sizes, "이미 JPG인 1개는 건너뛰었습니다.", "1개는 변환하지 못했습니다."]);
        assert!(folder.0.join("a.jpg").is_file());
        // The list behind it has to show the new one.
        assert!(matches!(desk.press(Some(VK_RETURN)), Some(Some(Go::Reload))));

        // Whoever changes their mind has nothing new to see.
        assert!(matches!(Desk::new(sources).press(Some(VK_ESCAPE)), Some(None)));
        // Nothing to do. By key there is no way around that either.
        let mut desk = Desk::new(vec![folder.0.join("a.png")]);
        desk.2.format = 1;
        desk.press(None);
        desk.1.focus = Some(crate::ui::id("convert-yes"));
        for key in [VK_RETURN, VK_SPACE] {
            assert!(desk.press(Some(key)).is_none() && matches!(desk.2.step, Step::Choose));
        }
        drop(desk);
        gfx::shutdown();
    }

    fn look_for(desk: &mut Desk, format: PhotoFormat) {
        desk.2.format = PhotoFormat::ALL.iter().position(|other| *other == format).unwrap();
        desk.press(None);
        let since = Instant::now();
        while desk.2.finding.is_some() {
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(2));
            desk.press(None);
        }
        desk.press(None);
    }

    /// Chooses one of several by key.
    fn choose(desk: &mut Desk, row: &str, at: u64) {
        desk.1.focus = Some(id(row) ^ (10 + at));
        assert!(desk.press(Some(VK_SPACE)).is_none());
        desk.1.focus = None;
    }

    fn push(desk: &mut Desk, button: &str) -> Option<Option<Go>> {
        desk.1.focus = Some(crate::ui::id(button));
        desk.press(Some(VK_SPACE))
    }

    fn wait_for_ffmpeg(desk: &mut Desk) {
        let since = Instant::now();
        while desk.2.bringing.is_some() {
            assert!(since.elapsed() < Duration::from_secs(60));
            assert!(desk.press(None).is_none());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Nothing of this reaches the internet.
    #[test]
    fn webp_and_avif_wait_for_ffmpeg_and_bring_it() {
        [PhotoFormat::Webp, PhotoFormat::Avif].into_iter().for_each(waits_for_ffmpeg);
        gfx::shutdown();
    }

    fn waits_for_ffmpeg(format: PhotoFormat) {
        let folder = Folder::new("convert-form-waits");
        let png = folder.write("a.png", picture());
        let there = Arc::new(Mutex::new(None::<PathBuf>));
        let tries = Arc::new(AtomicUsize::new(0));
        // A real one if there is any. Otherwise nothing comes of it, but the way there is the same.
        let real = ffmpeg::find(None);
        let tool = real.clone().unwrap_or(folder.0.join("ffmpeg.exe"));
        let (seen, comes, tried) = (there.clone(), there.clone(), tries.clone());
        let bring = move |progress: &update::Progress| match tried.fetch_add(1, Ordering::Relaxed) {
            0 => Err("연결하지 못했습니다.\n나중에 다시 해 보세요.".to_string()),
            1 => {
                progress.whole.store(100, Ordering::Relaxed);
                progress.done.store(40, Ordering::Relaxed);
                while !progress.stop.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(String::new())
            }
            _ => {
                *comes.lock().unwrap() = Some(tool.clone());
                Ok(())
            }
        };
        let mut desk = Desk::new(vec![png.clone()]);
        desk.2 = ConvertForm::with(vec![png.into()], Tools { find: Arc::new(move || seen.lock().unwrap().clone()), bring: Arc::new(bring) });
        // The others do not even ask for it.
        desk.press(None);
        assert!(desk.2.ffmpeg.is_none() && !desk.2.is_lacking());

        look_for(&mut desk, format);
        assert!(desk.2.is_lacking() && desk.2.ffmpeg == Some(None));
        // There is no way around it, and nothing is loaded unless somebody asks for it.
        assert!(desk.press(Some(VK_RETURN)).is_none() && push(&mut desk, "convert-yes").is_none());
        assert!(matches!(desk.2.step, Step::Choose) && desk.2.bringing.is_none() && tries.load(Ordering::Relaxed) == 0);

        // The first try goes wrong and says why, until somebody tries again.
        assert!(push(&mut desk, "convert-ffmpeg").is_none() && desk.2.bringing.is_some());
        wait_for_ffmpeg(&mut desk);
        assert!(desk.2.regret.as_deref().unwrap().starts_with("연결하지") && desk.2.is_lacking());

        // The second one is stopped by the same button.
        push(&mut desk, "convert-ffmpeg");
        let progress = desk.2.bringing.as_ref().unwrap().1.clone();
        while progress.done.load(Ordering::Relaxed) == 0 {
            std::thread::yield_now();
        }
        // Otherwise Enter would belong to the button that stops it.
        desk.1.focus = None;
        assert!(desk.press(Some(VK_RETURN)).is_none() && matches!(desk.2.step, Step::Choose) && desk.2.bringing.is_some());
        push(&mut desk, "convert-ffmpeg");
        assert!(desk.2.bringing.is_none() && progress.stop.is_cancelled());

        push(&mut desk, "convert-ffmpeg");
        wait_for_ffmpeg(&mut desk);
        assert!(!desk.2.is_lacking() && desk.2.regret.is_none() && tries.load(Ordering::Relaxed) == 3);
        // Now it goes on in the same window.
        assert!(desk.press(Some(VK_RETURN)).is_none() && matches!(desk.2.step, Step::Working(..)));
        assert!(desk.wait().is_none());
        let Step::Done(outcome) = &desk.2.step else { panic!() };
        match real {
            Some(_) => {
                let made = folder.0.join(format!("a.{}", format.extension()));
                assert!(outcome.converted == [made.clone()] && made.is_file(), "{outcome:?}");
            }
            None => assert_eq!(outcome.failed.len(), 1),
        }
    }

    /// There is one, but it was made without what is needed for that. Whoever reads the answer knows what is wrong.
    #[test]
    fn an_ffmpeg_that_cannot_make_avif_files_is_named_as_the_reason() {
        let folder = Folder::new("convert-form-stripped");
        let png = folder.write("a.png", picture());
        let tool = crate::convert::tests::complaining(&folder, "Unknown encoder 'libaom-av1'");
        let mut desk = Desk::new(Vec::new());
        desk.2 = ConvertForm::with(vec![png.into()], Tools { find: Arc::new(move || Some(tool.clone())), bring: Arc::new(|_: &update::Progress| Ok(())) });
        look_for(&mut desk, PhotoFormat::Avif);
        assert!(!desk.2.is_lacking() && desk.2.has_tool());
        assert!(desk.press(Some(VK_RETURN)).is_none() && desk.wait().is_none());
        let Step::Done(outcome) = &desk.2.step else { panic!() };
        assert_eq!(outcome.failed, [("a.png".to_string(), "이 FFmpeg에는 AVIF를 만드는 기능(libaom-av1)이 없습니다.".to_string())]);
        assert!(outcome.converted.is_empty() && !folder.0.join("a.avif").exists());
        assert!(desk.press(None).is_none());
        gfx::shutdown();
    }

    /// Whoever closes the question or takes another format does not wait for it any more.
    #[test]
    fn nobody_brings_ffmpeg_for_nothing() {
        let folder = Folder::new("convert-form-bring");
        let png = folder.write("a.png", picture());
        let bring = |progress: &update::Progress| {
            while !progress.stop.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(String::new())
        };
        let tools = Tools { find: Arc::new(|| None), bring: Arc::new(bring) };
        for goes_on in [false, true] {
            let mut desk = Desk::new(Vec::new());
            desk.2 = ConvertForm::with(vec![png.clone().into()], tools.clone());
            look_for(&mut desk, PhotoFormat::Webp);
            push(&mut desk, "convert-ffmpeg");
            let progress = desk.2.bringing.as_ref().unwrap().1.clone();
            if goes_on {
                look_for(&mut desk, PhotoFormat::Jpg);
                // The keyboard is still where the button was.
                desk.1.focus = None;
                assert!(!progress.stop.is_cancelled());
                desk.press(Some(VK_RETURN));
                assert!(desk.wait().is_none() && folder.0.join("a.jpg").is_file());
            } else {
                assert!(matches!(desk.press(Some(VK_ESCAPE)), Some(None)));
                drop(desk);
            }
            assert!(progress.stop.is_cancelled());
        }
        gfx::shutdown();
    }

    /// A slow disk holds up nobody, and nothing is said about ffmpeg before it is clear that there is none.
    #[test]
    fn ffmpeg_is_looked_for_outside_of_the_frame() {
        let (free, asked) = (Arc::new(Mutex::new(())), Arc::new(Mutex::new(Vec::new())));
        let (waits, asks) = (free.clone(), asked.clone());
        let find = move || {
            asks.lock().unwrap().push(std::thread::current().id());
            let _free = waits.lock().unwrap();
            None
        };
        let mut desk = Desk::new(Vec::new());
        desk.2 = ConvertForm::with(vec![PathBuf::from("a.png").into()], Tools { find: Arc::new(find), bring: Arc::new(|_: &update::Progress| Ok(())) });
        let held = free.lock().unwrap();
        choose(&mut desk, "convert-format", 2);
        for _ in 0..3 {
            assert!(desk.press(Some(VK_RETURN)).is_none());
        }
        assert!(desk.2.finding.is_some() && !desk.2.is_lacking() && !desk.2.has_tool() && matches!(desk.2.step, Step::Choose));
        drop(held);
        look_for(&mut desk, PhotoFormat::Webp);
        assert!(desk.2.is_lacking() && asked.lock().unwrap().len() == 1 && asked.lock().unwrap()[0] != std::thread::current().id());
        gfx::shutdown();
    }

    /// From a JPG file to a smaller one in another folder.
    #[test]
    fn what_is_chosen_is_what_is_made() {
        let (folder, other) = (Folder::new("convert-form-small"), Folder::new("convert-form-other"));
        let data = {
            let _imaging = ImagingThread::new();
            gfx::jpeg(&Pixels { width: 400, height: 300, data: vec![200; 400 * 300 * 4] }, 0.9).unwrap()
        };
        let jpg = folder.write("a.jpg", &data);
        let mut desk = Desk::new(vec![jpg.clone()]);
        // By itself there is nothing to do.
        choose(&mut desk, "convert-format", 0);
        assert!(desk.press(Some(VK_RETURN)).is_none() && matches!(desk.2.step, Step::Choose) && desk.2.same() == 1);
        choose(&mut desk, "convert-size", 2);
        choose(&mut desk, "convert-quality", 3);
        choose(&mut desk, "convert-most", 4);
        let plan = desk.2.plan();
        assert_eq!((plan.resize, plan.quality, plan.max_size, desk.2.same()), (PhotoResize::Percent(50), PhotoQuality::Small, MaxSize(Some(2)), 0));
        // The dialog of Windows comes after the frame. This is what it leaves behind.
        push(&mut desk, "convert-folder");
        assert_eq!(desk.1.later.len(), 1);
        *desk.2.picked.borrow_mut() = Some(other.0.clone());
        desk.press(None);
        assert_eq!(desk.2.folder.as_ref(), Some(&other.0));
        desk.1.focus = None;
        assert!(desk.press(Some(VK_RETURN)).is_none() && desk.wait().is_none());
        let Step::Done(outcome) = &desk.2.step else { panic!() };
        assert_eq!((outcome.converted.as_slice(), outcome.source_bytes), (&[other.0.join("a.jpg")][..], data.len() as u64));
        assert_eq!(size_of(&std::fs::read(other.0.join("a.jpg")).unwrap()), Some((200, 150)));
        assert!(std::fs::read(&jpg).unwrap() == data && std::fs::read_dir(&folder.0).unwrap().count() == 1);

        // Whoever changes their mind gets it next to the original.
        let mut desk = Desk::new(vec![jpg]);
        *desk.2.picked.borrow_mut() = Some(other.0.clone());
        desk.press(None);
        push(&mut desk, "convert-folder-reset");
        assert!(desk.2.folder.is_none());
        gfx::shutdown();
    }

    /// In both designs, for every format, with ffmpeg and without it, and in a window that is too low for all of it.
    #[test]
    fn everything_has_its_place() {
        let tools = |there: bool| Tools { find: Arc::new(move || there.then(|| r"C:\tools\ffmpeg.exe".into())), bring: Arc::new(|_: &update::Progress| Ok(())) };
        for (design, (width, height)) in [Design::Default, Design::Classic].into_iter().flat_map(|design| [(640.0, 560.0), (620.0, 300.0)].map(|size| (design, size))) {
            for (format, has_tool) in [(PhotoFormat::Jpg, true), (PhotoFormat::Png, true), (PhotoFormat::Webp, true), (PhotoFormat::Webp, false), (PhotoFormat::Avif, true), (PhotoFormat::Avif, false)] {
                let mut desk = Desk::new(Vec::new());
                desk.0 = Canvas::offscreen(width, height, 1.0).unwrap();
                desk.1.style = design.style();
                desk.2 = ConvertForm::with(vec![PathBuf::from("a.heic").into(), PathBuf::from("b.jpg").into()], tools(has_tool));
                look_for(&mut desk, format);
                // Those frames were drawn onto nothing, which is said at the end of the next one.
                desk.0.begin(Color::BLACK);
                let _ = desk.0.end(false);
                for _ in 0..40 {
                    (desk.1.time, desk.1.dt) = (desk.1.time + 0.05, 0.05);
                    desk.0.begin(Color::BLACK);
                    desk.press(None);
                    desk.0.end(false).unwrap();
                }
                // The card is exactly as high as what is on it.
                assert!((desk.2.rows - desk.2.height()).abs() < 0.5, "{format:?}: {} instead of {}", desk.2.rows, desk.2.height());
                assert_eq!(desk.2.is_lacking(), !has_tool);
                let pixels = desk.0.read_pixels().unwrap();
                let card = |x: f32, y: f32| pixels.data[((y as u32 * pixels.width + x as u32) * 4) as usize];
                assert!(card(width / 2.0 - WIDE / 2.0 + 8.0, height / 2.0) > 200 && card(4.0, 4.0) < 60, "{format:?}");
            }
        }
        gfx::shutdown();
    }

    #[test]
    fn everything_can_be_read_in_both_languages() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let fits = |text: &str, font, room: f32| {
            let width = c.text_width(text, font);
            assert!(width <= room, "{text}: {width} of {room}");
        };
        let both = |text: Text| [text.0, text.1];
        let (whole, row) = (WIDE - 48.0, WIDE - 48.0 - LABEL);
        // The frame around them takes three on each side, and there is some space between two of them.
        let cell = |count: usize| (row - 6.0) / count as f32 - 4.0;
        for text in [QUALITY, SIZE, MOST, PLACE].into_iter().flat_map(both) {
            fits(text, BODY, LABEL - 6.0);
        }
        // These have the whole width.
        for text in PhotoFormat::ALL.map(PhotoFormat::label) {
            fits(text, STRONG, (whole - 6.0) / PhotoFormat::ALL.len() as f32 - 4.0);
        }
        for text in PhotoQuality::ALL.map(PhotoQuality::label).into_iter().flat_map(both) {
            fits(text, STRONG, cell(4));
        }
        for text in PhotoResize::ALL.map(PhotoResize::label).iter().map(String::as_str).chain(["Original"]) {
            fits(text, STRONG, cell(6));
        }
        for text in MaxSize::ALL.map(MaxSize::label).iter().map(String::as_str).chain(["No limit"]) {
            fits(text, STRONG, cell(5));
        }
        for (place, change) in both(BESIDE).into_iter().zip(both(CHANGE)) {
            fits(place, BODY, row - c.text_width(change, STRONG) - 32.0 - 8.0);
        }
        for text in PhotoFormat::ALL.map(about).into_iter().chain([CAMERA]).flat_map(both) {
            fits(text, BODY, whole);
        }
        for text in PhotoFormat::ALL.map(way_out).into_iter().flat_map(both) {
            fits(&format!("Already in WebP format. {text}"), BODY, whole);
            fits(&format!("이미 AVIF 파일입니다. {text}"), BODY, whole);
        }
        drop(c);
        gfx::shutdown();
    }

    /// By the button, and by closing the window.
    #[test]
    fn it_can_be_stopped() {
        let folder = Folder::new("convert-form-stop");
        let data = picture();
        let sources: Vec<PathBuf> = (0..300).map(|i| folder.write(&format!("{i}.png"), &data)).collect();
        let mut desk = Desk::new(sources.clone());
        desk.press(Some(VK_RETURN));
        assert!(desk.press(Some(VK_ESCAPE)).is_none());
        let closed = desk.wait();
        // Unless some of them were ready by then, there is nothing to say.
        match &desk.2.step {
            Step::Done(outcome) => assert!(outcome.was_stopped && outcome.converted.is_empty() == closed.is_some()),
            _ => panic!(),
        }

        let mut desk = Desk::new(sources);
        desk.press(Some(VK_RETURN));
        let Step::Working(progress, _) = &desk.2.step else { panic!() };
        let progress = Arc::downgrade(progress);
        drop(desk);
        // The thread has let go of it when it is over.
        let since = Instant::now();
        while progress.strong_count() > 0 {
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(2));
        }
        let names: Vec<_> = std::fs::read_dir(&folder.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(names.len() < 900 && !names.iter().any(|name| name.starts_with("~dz-")), "{}", names.len());
        gfx::shutdown();
    }
}
