//! The progress window: a climb up Dobongsan, or a plain bar in the classic design.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use dz_engine::error::Error;
use dz_engine::lang::{many, tr};
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, MB_ICONEXCLAMATION};

use crate::config::{After, Config, Design, WindowSize};
use crate::edit::set_clipboard;
use crate::gfx::{Align, Font, Rect};
use crate::job::{Answer, Encoding, Finished, Job, Notify, Original, Phase, Purpose, Question, Report, Request, State, Warning};
use crate::mountain::{emblem, Climb};
use crate::prompts::{conflict, PasswordBox, Typed};
use crate::taskbar::{call_attention, Bar, Taskbar};
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Look, Ui};
use crate::window::{self, View, Waker};
use crate::{app, shell};

const SIZE: (f32, f32) = (500.0, 330.0);
const BIG: Font = Font::new(46.0, 800).tabular();
const NAME: Font = Font::new(15.0, 650);
/// Between the edge of the window and what is in it.
const SIDE: f32 = 24.0;

/// Something that somebody has to know after the work is done.
#[derive(Clone, Debug, PartialEq)]
struct Trouble {
    /// The file alone, because the end of a long path would not fit.
    name: String,
    /// The folders around it, if there are any.
    folder: String,
    /// All of it, for copying.
    path: String,
    reason: String,
    about: About,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum About {
    /// Something went wrong.
    Problem,
    /// Nothing went wrong with this one. An original is still there, that is all.
    Original,
    /// Nor with this one. It is only somewhere else than usual.
    Place,
    /// Nor with this one. It is only not quite what somebody may expect.
    Note,
}

/// Everything that went wrong, everything that was left behind, and every original that was not deleted. New archives that should have
/// gone to the folder `away` as well.
fn troubles(reports: &[Report], away: Option<&Path>) -> Vec<Trouble> {
    let mut list = Vec::new();
    for report in reports {
        let whole = report.archive.to_string_lossy();
        let mut add = |path: &str, reason: String, about| {
            // Of the archive itself only the name is known in there.
            let path = if path == report.name() { &whole } else { path };
            let whole_name = path.trim_end_matches(['/', '\\']);
            let (folder, name) = whole_name.rsplit_once(['/', '\\']).unwrap_or(("", whole_name));
            list.push(Trouble { name: name.into(), folder: folder.into(), path: path.into(), reason, about });
        };
        match &report.result {
            Err(Error::Cancelled) => {}
            Err(e) => add(&whole, e.to_string(), About::Problem),
            Ok(done) => {
                done.problems.iter().for_each(|p| add(&p.path, p.reason.clone(), About::Problem));
                match &done.warning {
                    Some(Warning::Damaged(why)) => add(&whole, trf!("파일 {}개를 복구했습니다. {why}", format_count(done.files); "Recovered {}. {why}", many(done.files, "file")), About::Problem),
                    // Otherwise the reason is what is said about the originals.
                    Some(Warning::Unchecked) if !matches!(done.original, Original::Kept(_)) => {
                        add(&whole, tr("검사를 취소해서 만든 압축파일에 이상이 없는지는 확인하지 못했습니다.", "The check was cancelled, so it is not known whether the new archive is all right.").into(), About::Problem)
                    }
                    _ => {}
                }
                if let Original::Kept(why) = &done.original {
                    add(&whole, why.clone(), About::Original);
                }
                if let Some(away) = away.filter(|_| report.purpose == Purpose::Create) {
                    let away = away.display();
                    let reason = trf!("설정에서 정한 폴더에 연결되지 않아 여기에 저장했습니다: {away}", "Saved here, because the folder from the settings could not be reached: {away}");
                    let how = tr("설정의 ‘압축’에서 전문가용을 켜면 바꿀 수 있습니다.", "To change it, see Compress in the advanced settings.");
                    add(&done.output.to_string_lossy(), format!("{reason}\n{how}"), About::Place);
                }
                if let Some(note) = note_of(report) {
                    add(&done.output.to_string_lossy(), note.into(), About::Note);
                }
            }
        }
        report.left.iter().for_each(|p| add(&p.path, p.reason.clone(), About::Problem));
    }
    list
}

/// What has to be told about a file that was converted, although nothing went wrong.
fn note_of(report: &Report) -> Option<&str> {
    report.result.as_ref().ok()?.converted.as_ref()?.note.as_deref()
}

/// "파일 3개 · 1.2 GB → 340 MB". Only those that were converted count, or nobody could compare the two sizes.
fn converted_summary(reports: &[Report]) -> String {
    let done: Vec<_> = reports.iter().filter_map(|r| r.result.as_ref().ok()?.converted.as_ref()).collect();
    let (before, after) = done.iter().fold((0, 0), |(b, a), d| (u64::saturating_add(b, d.source_bytes), u64::saturating_add(a, d.output_bytes)));
    let sizes = format!("{} → {}", format_size(before), format_size(after));
    match (done.len(), reports.len()) {
        (0, _) => String::new(),
        (_, 1) => sizes,
        (count, _) => trf!("파일 {}개 · {sizes}", format_count(count as u64); "{} · {sizes}", many(count as u64, "file")),
    }
}

/// What became of all of it, in a few words.
fn finished_title(purpose: Purpose, reports: &[Report]) -> &'static str {
    let failed = reports.iter().any(|r| r.result.as_ref().is_err_and(|e| !matches!(e, Error::Cancelled)));
    let is_any = |what: &dyn Fn(&Finished) -> bool| reports.iter().any(|r| r.result.as_ref().is_ok_and(what));
    let problems = is_any(&|f| !f.problems.is_empty());
    let changed = is_any(&|f| f.warning == Some(Warning::Changed));
    let failed_files = is_any(&|f| f.had_failures);
    let damaged = is_any(&|f| matches!(f.warning, Some(Warning::Damaged(_))));
    let unchecked = is_any(&|f| f.warning == Some(Warning::Unchecked));
    let doubtful = is_any(&|f| f.warning == Some(Warning::Doubtful));
    let cancelled = reports.iter().any(|r| matches!(r.result, Err(Error::Cancelled)));
    let is_any_done = is_any(&|_| true);
    match purpose {
        Purpose::Extract if failed => tr("풀지 못했습니다", "Could not extract"),
        Purpose::Extract if problems => tr("일부 파일을 풀지 못했습니다", "Some files could not be extracted"),
        Purpose::Extract if damaged => tr("읽을 수 있는 것만 풀었습니다", "Extracted what could be read"),
        Purpose::Extract | Purpose::Create if cancelled => tr("취소했습니다", "Cancelled"),
        Purpose::Extract => tr("다 풀었습니다", "Extracted"),
        Purpose::Create if failed => tr("압축하지 못했습니다", "Could not compress"),
        // Everything may be in there, so nobody says that files are missing.
        Purpose::Create if doubtful => tr("압축했지만 검사에서 문제가 생겼습니다", "Compressed, but the check failed"),
        Purpose::Create if failed_files => tr("일부 파일을 넣지 못했습니다", "Some files could not be added"),
        // Files that have changed are in the list, but this may be the only place that says so.
        Purpose::Create if unchecked => tr("압축했지만 검사는 취소했습니다", "Compressed, but not checked"),
        Purpose::Create if changed => tr("압축하는 동안 바뀐 파일이 있습니다", "Some files changed while they were being compressed"),
        Purpose::Create => tr("압축했습니다", "Compressed"),
        Purpose::Test if failed || problems => tr("문제가 있습니다", "There are problems"),
        Purpose::Test => tr("이상 없습니다", "Everything is fine"),
        // Nobody knows whether those that were cancelled would have failed as well.
        Purpose::Convert if failed && (is_any_done || cancelled) => tr("일부 파일을 변환하지 못했습니다", "Some files could not be converted"),
        Purpose::Convert if failed => tr("변환하지 못했습니다", "Could not convert"),
        Purpose::Convert if cancelled => tr("취소했습니다", "Cancelled"),
        Purpose::Convert => tr("변환했습니다", "Converted"),
    }
}

/// "문제가 3건 있습니다 · 지우지 않은 원본 1건"
fn count_troubles(list: &[Trouble]) -> String {
    let of = |about| list.iter().filter(|t| t.about == about).count();
    let count = |n: usize| format_count(n as u64);
    // There are only notes about files that were converted, and their originals always stay.
    match (of(About::Problem), of(About::Note)) {
        (_, 0) => {}
        (0, n) => return trf!("안내가 {}건 있습니다", count(n); "{}", many(n as u64, "note")),
        (errors, notes) => return trf!("문제가 {}건 있습니다  ·  안내 {}건", count(errors), count(notes); "{}  ·  {}", many(errors as u64, "problem"), many(notes as u64, "note")),
    }
    match (of(About::Problem), of(About::Original)) {
        (0, n) => trf!("원본을 지우지 않은 것이 {}건 있습니다", count(n); "{} not deleted", many(n as u64, "original")),
        (n, 0) => trf!("문제가 {}건 있습니다", count(n); "{}", many(n as u64, "problem")),
        (errors, notices) => trf!("문제가 {}건 있습니다  ·  지우지 않은 원본 {}건", count(errors), count(notices); "{}  ·  {} not deleted", many(errors as u64, "problem"), many(notices as u64, "original")),
    }
}

/// Bytes per second over the last few seconds.
#[derive(Default)]
struct Speed {
    samples: VecDeque<(f64, u64)>,
}

impl Speed {
    fn update(&mut self, time: f64, done: u64) -> Option<f64> {
        // Numbers start over for the next archive.
        if self.samples.back().is_some_and(|s| s.1 > done) {
            self.samples.clear();
        }
        if self.samples.back().is_none_or(|s| time - s.0 > 0.1) {
            self.samples.push_back((time, done));
        }
        while self.samples.len() > 2 && time - self.samples[0].0 > 4.0 {
            self.samples.pop_front();
        }
        let first = self.samples.front()?;
        let span = time - first.0;
        (span > 0.7).then(|| (done - first.1) as f64 / span)
    }
}

/// How far a job has got, in numbers.
#[derive(Clone, Copy, Default)]
struct Count {
    done: u64,
    total: u64,
    files: u64,
    all_files: u64,
}

/// The same in words. What nobody knows yet is not there.
#[derive(Debug, Default, PartialEq)]
struct Numbers {
    size: String,
    speed: Option<String>,
    left: Option<String>,
    files: Option<String>,
    /// More important than how fast it goes.
    notice: Option<&'static str>,
}

impl Numbers {
    fn new(phase: Phase, is_last: bool, is_cancelling: bool, count: Count, speed: Option<f64>) -> Numbers {
        let Count { done, total, files, all_files } = count;
        let mut numbers = Numbers::default();
        if total > 0 && !matches!(phase, Phase::Opening | Phase::Waiting | Phase::Deleting) {
            numbers.size = format!("{} / {}", format_size(done.min(total)), format_size(total));
        }
        if let Some(speed) = speed.filter(|s| *s > 1024.0 && total > 0) {
            // Until the end of the whole queue only the current archive is known, so say what is certain.
            numbers.speed = Some(trf!("초당 {}", "{}/s", format_size(speed as u64)));
            numbers.left = (is_last && total > done).then(|| time_left((total - done) as f64 / speed));
        }
        if all_files > 1 && total > 0 {
            numbers.files = Some(trf!("파일 {} / {}", "File {} of {}", format_count(files), format_count(all_files)));
        }
        if phase == Phase::Deleting {
            // What is deleted does not come back half way.
            numbers.notice = Some(match (is_cancelling, is_last) {
                (true, _) => tr("이 원본까지만 지우고 멈춥니다", "Finishes deleting this original, then stops"),
                (false, false) => tr("취소하면 이 원본 다음부터 멈춥니다", "If you cancel, it stops after this original"),
                (false, true) => tr("지우기 시작하면 취소할 수 없습니다", "Deleting cannot be cancelled once it has begun"),
            });
        }
        numbers
    }

    /// Here `count` and `rate` are in parts of a file and not in bytes, so only the time that is left comes from them.
    fn converting(is_last: bool, count: Count, rate: Option<f64>, encoding: Encoding) -> Numbers {
        let mut numbers = Numbers::default();
        if encoding.source_bytes > 0 {
            numbers.size = trf!("원본 {}", "Original: {}", format_size(encoding.source_bytes));
        }
        numbers.speed = encoding.speed.filter(|s| s.is_finite() && *s > 0.0).map(|s| if s < 1.0 { format!("{s:.2}x") } else { format!("{s:.1}x") });
        if let Some(rate) = rate.filter(|r| *r > 0.0 && count.total > count.done) {
            let left = time_left((count.total - count.done) as f64 / rate);
            // How long the others take cannot be told from this one.
            numbers.left = Some(if is_last { left } else { trf!("이 파일 {left}", "This file: {left}") });
        }
        numbers
    }

    /// The most important of it in a single line.
    fn line(self) -> String {
        if let Some(notice) = self.notice {
            return notice.into();
        }
        let speed: Vec<_> = self.speed.into_iter().chain(self.left).collect();
        if speed.is_empty() { self.files.unwrap_or_default() } else { speed.join("  ·  ") }
    }
}

/// What pictures and tests show instead of a job that is really at work.
#[cfg(debug_assertions)]
#[derive(Clone, Copy)]
pub struct Pretended {
    pub phase: Phase,
    pub fraction: f32,
    pub done: u64,
    pub total: u64,
    pub files: (u64, u64),
    /// Which archive of how many, counted from zero.
    pub number: usize,
    pub count: usize,
}

#[cfg(debug_assertions)]
impl Default for Pretended {
    fn default() -> Self {
        Pretended { phase: Phase::Extracting, fraction: 0.63, done: 182 << 20, total: 2890 << 20, files: (412, 655), number: 0, count: 1 }
    }
}

pub struct JobView {
    job: Arc<Job>,
    purpose: Purpose,
    config: Config,
    /// See [`CreateRequest::away`](crate::job::CreateRequest).
    away: Option<PathBuf>,
    climb: Climb,
    shown: f32,
    speed: Speed,
    /// The last time at which the bar was on its way, for as long as nobody knows how far it is.
    moved_at: f64,
    password: Option<PasswordBox>,
    /// What somebody has to know after the work is done. Nothing is added to it any more by then.
    troubles: Rc<[Trouble]>,
    /// The path that is in the clipboard now, by its place in the list.
    copied: Option<usize>,
    finished_at: Option<f64>,
    closes_at: Option<f64>,
    /// Where the mouse was when the work ended. Moving it over the window keeps the window open.
    mouse: (f32, f32),
    taskbar: Rc<RefCell<Taskbar>>,
    #[cfg(debug_assertions)]
    pretended: Option<Pretended>,
    /// Says that what is in the first folder is in the second one.
    #[cfg(debug_assertions)]
    pretended_folder: Option<(String, String)>,
}

/// Opens a progress window and starts working.
pub fn open(requests: Vec<Request>, over: Option<isize>, notify: Option<Notify>) {
    let config = Config::load();
    let options = window::Options {
        title: tr("도봉집", "DobongZip").into(),
        width: SIZE.0,
        height: SIZE.1,
        min: SIZE,
        resizable: false,
        place: None,
        on_place: None,
        size: WindowSize::AsBefore,
        over,
        small: None,
    };
    let _ = window::open(options, |waker| Box::new(JobView::new(requests, config, waker, notify)));
}

/// "약 1분 20초 남음"
fn time_left(seconds: f64) -> String {
    let s = seconds.ceil() as u64;
    match s {
        0..=4 => tr("곧 끝납니다", "Almost done").into(),
        5..=59 => trf!("약 {s}초 남음", "About {s} s left"),
        60..=599 => trf!("약 {}분 {:02}초 남음", "About {} min {:02} s left", s / 60, s % 60 / 10 * 10),
        600..=5399 => trf!("약 {}분 남음", "About {} min left", s / 60),
        _ => trf!("약 {}시간 {}분 남음", "About {} h {} min left", s / 3600, s % 3600 / 60),
    }
}

impl JobView {
    pub fn new(requests: Vec<Request>, config: Config, waker: Waker, notify: Option<Notify>) -> JobView {
        let purpose = requests.first().map_or(Purpose::Extract, Request::purpose);
        let away = requests.iter().find_map(|request| if let Request::Create(create) = request { create.away.clone() } else { None });
        let job = Job::start(requests, config.clone(), waker, notify);
        JobView {
            job,
            purpose,
            config,
            away,
            climb: Climb::default(),
            shown: 0.0,
            speed: Speed::default(),
            moved_at: 0.0,
            password: None,
            troubles: Rc::default(),
            copied: None,
            finished_at: None,
            closes_at: None,
            mouse: (0.0, 0.0),
            taskbar: Rc::default(),
            #[cfg(debug_assertions)]
            pretended: None,
            #[cfg(debug_assertions)]
            pretended_folder: None,
        }
    }

    #[cfg(debug_assertions)]
    pub fn pretend_folder(&mut self, folder: &Path, shown: &str) {
        self.pretended_folder = Some((folder.to_string_lossy().into(), shown.into()));
    }

    #[cfg(debug_assertions)]
    pub fn pretend(&mut self, pretended: Option<Pretended>) {
        self.pretended = pretended;
        self.finished_at = None;
        self.closes_at = None;
        self.shown = 0.0;
    }

    #[cfg(debug_assertions)]
    pub fn pause(&self) {
        self.job.control().set_paused(true);
    }

    /// Nothing changes until somebody does something or the job says so by itself. Tidying up goes on in any case.
    fn stands_still(&self, asking: bool) -> bool {
        let control = self.job.control();
        (control.is_paused() || asking) && !control.is_cancel_wanted()
    }

    fn title(&self, state: &State) -> &'static str {
        let control = self.job.control();
        if !state.finished {
            if control.is_cancelled() {
                return tr("정리하는 중", "Cleaning up");
            }
            if control.is_paused() {
                return tr("잠시 멈춤", "Paused");
            }
            return match state.phase {
                Phase::Waiting => tr("차례를 기다리는 중", "Waiting for its turn"),
                Phase::Opening => tr("여는 중", "Opening"),
                Phase::Extracting => tr("압축 푸는 중", "Extracting"),
                Phase::Compressing => tr("압축하는 중", "Compressing"),
                Phase::Checking => tr("검사하는 중", "Checking"),
                Phase::Deleting => tr("원본 지우는 중", "Deleting originals"),
                Phase::Converting => tr("변환하는 중", "Converting"),
            };
        }
        finished_title(self.purpose, &state.reports)
    }

    fn outputs(state: &State) -> Vec<&Path> {
        state.reports.iter().filter_map(|r| r.result.as_ref().ok()).map(|f| f.output.as_path()).collect()
    }

    /// To be called once for every frame, because the speed comes from what was there before.
    fn numbers(&mut self, ui: &Ui, state: &State) -> Numbers {
        let progress = &self.job.progress;
        #[allow(unused_mut)]
        let mut count = Count {
            done: progress.done.load(Relaxed),
            total: progress.total.load(Relaxed),
            files: progress.files_done.load(Relaxed),
            all_files: progress.files_total.load(Relaxed),
        };
        #[cfg(debug_assertions)]
        if let Some(Pretended { done, total, files, .. }) = self.pretended {
            count = Count { done: done + (ui.s.time * 48e6) as u64, total, files: files.0, all_files: files.1 };
        }
        let control = self.job.control();
        let is_paused = control.is_paused();
        let speed = if is_paused { None } else { self.speed.update(ui.s.time, count.done) };
        let is_last = state.number + 1 == state.count;
        if state.phase == Phase::Converting {
            let encoding = Encoding { speed: state.encoding.speed.filter(|_| !is_paused), ..state.encoding };
            return Numbers::converting(is_last, count, speed, encoding);
        }
        Numbers::new(state.phase, is_last, control.is_cancel_wanted(), count, speed)
    }

    /// Stops the work for a while or for good. Returns what is left of the panel.
    fn buttons(&mut self, ui: &mut Ui, state: &State, mut panel: Rect) -> Rect {
        let control = self.job.control().clone();
        let cancelling = control.is_cancel_wanted();
        let cancel = panel.cut_right(76.0, 8.0);
        if ui.button("cancel", cancel, None, tr("취소", "Cancel"), Look::Normal) && !cancelling {
            self.job.cancel();
        }
        let pause = panel.cut_right(38.0, 14.0);
        let paused = control.is_paused();
        let (glyph, tip) = if paused { (icon::PLAY, tr("계속하기", "Continue")) } else { (icon::PAUSE, tr("잠시 멈추기", "Pause")) };
        if ui.icon_button("pause", pause, glyph, tip, !cancelling && !matches!(state.phase, Phase::Deleting | Phase::Opening)) {
            control.set_paused(!paused);
        }
        panel
    }

    fn running_panel(&mut self, ui: &mut Ui, state: &State, panel: Rect) {
        let numbers = self.numbers(ui, state);
        let panel = self.buttons(ui, state, panel);
        let mut rows = panel.center(panel.w, 42.0);
        ui.c.text(rows.cut_top(22.0, 0.0), &numbers.size, BODY.tabular(), Align::Left, ui.t.text);
        ui.c.text(rows, &numbers.line(), SMALL.tabular(), Align::Left, ui.t.dim);
    }

    fn finished_panel(&mut self, ui: &mut Ui, state: &State, mut panel: Rect, good: bool) {
        let t = ui.t;
        let outputs = JobView::outputs(state);
        let mut hold = false;
        if self.purpose == Purpose::Test || outputs.is_empty() {
            let close = panel.cut_right(86.0, 8.0);
            ui.s.close |= ui.button("close", close, None, tr("닫기", "Close"), Look::Primary);
        } else {
            let label = if matches!(self.purpose, Purpose::Create | Purpose::Convert) { tr("위치 열기", "Open location") } else { tr("폴더 열기", "Open folder") };
            let width = ui.button_width(label, true);
            if ui.button("open", panel.cut_right(width, 8.0), Some(icon::FOLDER_OPEN), label, Look::Primary) {
                // Several archives usually end up next to each other, if not in the same folder.
                let first = outputs[0];
                let target = if outputs.iter().all(|o| *o == first) { first } else { first.parent().unwrap_or(first) };
                shell::show_in_explorer(target);
                ui.s.close = true;
            }
            let picture = state.reports.iter().filter_map(|r| r.result.as_ref().ok()).find_map(|f| f.picture.as_ref());
            if let Some(picture) = picture.filter(|_| self.purpose == Purpose::Extract) {
                let width = ui.button_width(tr("사진 보기", "View pictures"), true);
                if ui.button("look", panel.cut_right(width, 8.0), Some(icon::PICTURE), tr("사진 보기", "View pictures"), Look::Normal) {
                    let picture = picture.clone();
                    ui.later(move |_| app::open(app::Start::Path(picture)));
                    ui.s.close = true;
                }
            }
        }
        let results: Vec<_> = state.reports.iter().filter_map(|r| r.result.as_ref().ok()).collect();
        let (files, bytes) = results.iter().fold((0, 0), |(f, b), r| (f + r.files, u64::saturating_add(b, r.bytes)));
        let mut rows = panel.center(panel.w, 42.0);
        // What is in a damaged archive can still be taken out of it, as far as it goes.
        let some = if self.purpose == Purpose::Test && !good { tr("읽을 수 있는 파일", "readable file") } else { tr("파일", "file") };
        let mut summary = if files > 0 { trf!("{some} {}개 · {}", format_count(files), format_size(bytes); "{} · {}", many(files, some), format_size(bytes)) } else { String::new() };
        if state.reports.len() > 1 {
            summary = trf!("압축파일 {}개", state.reports.len(); "{}", many(state.reports.len() as u64, "archive")) + if summary.is_empty() { "" } else { " · " } + &summary;
        }
        if self.purpose == Purpose::Convert {
            summary = converted_summary(&state.reports);
        }
        let originals = if self.purpose == Purpose::Create { tr("원본", "Originals") } else { tr("압축파일", "Archives") };
        let fate = match results.last().map(|r| &r.original) {
            Some(Original::Recycled) if good => trf!("{originals}은 휴지통으로 보냈습니다", "{originals} moved to the Recycle Bin"),
            Some(Original::Erased) if good => trf!("{originals}은 삭제했습니다", "{originals} deleted"),
            _ if state.seconds >= 1.0 && good => trf!("{}초 걸림", "Took {} s", state.seconds.round()),
            _ => String::new(),
        };
        // Below the mountain, it has always been where the first of two lines is.
        let place = if fate.is_empty() && window::design() == Design::Classic { panel } else { rows.cut_top(22.0, 0.0) };
        ui.c.text(place, &summary, BODY.tabular(), Align::Left, t.text);
        // "압축파일은", "원본은": the particle fits both words.
        ui.c.text(rows, &fate, SMALL, Align::Left, t.dim);

        // Moving the mouse onto the window means that the user wants to read or click something.
        let mouse = ui.s.input.mouse;
        let moved = (mouse.0 - self.mouse.0).abs() + (mouse.1 - self.mouse.1).abs() > 3.0;
        hold |= moved && ui.window().contains(mouse);
        if let Some(at) = self.closes_at {
            if hold {
                self.closes_at = Some(at.max(ui.s.time + 1.2));
            }
            let left = self.closes_at.unwrap() - ui.s.time;
            if left <= 0.0 {
                ui.s.close = true;
            } else {
                ui.wake_in(left.min(0.25));
            }
        }
    }

    /// First frame after the work ended.
    fn on_finished(&mut self, ui: &mut Ui, state: &State, good: bool) {
        self.finished_at = Some(ui.s.time);
        self.mouse = ui.s.input.mouse;
        self.troubles = troubles(&state.reports, self.away.as_deref()).into();
        #[cfg(debug_assertions)]
        if let Some((folder, shown)) = &self.pretended_folder {
            self.troubles = self.troubles.iter().map(|t| Trouble { folder: t.folder.replace(folder, shown), ..t.clone() }).collect();
        }
        // Only the user stops before the end of the queue. What went wrong until then is still worth reading.
        let stopped = state.reports.len() < state.count || matches!(state.reports.last().map(|r| &r.result), None | Some(Err(Error::Cancelled)));
        if stopped && self.troubles.is_empty() {
            ui.s.close = true;
            return;
        }
        if good && self.purpose != Purpose::Test {
            if self.config.after == After::OpenFolder {
                if let Some(output) = JobView::outputs(state).first() {
                    shell::show_in_explorer(output);
                }
            }
            if self.config.after != After::Stay {
                self.closes_at = Some(ui.s.time + self.config.after_time as f64 / 10.0);
            }
        }
        if self.config.sound {
            let _ = unsafe { MessageBeep(if good { MB_ICONASTERISK } else { MB_ICONEXCLAMATION }) };
        }
        if !ui.s.active_window && (state.seconds > 8.0 || !good) {
            ui.later(call_attention);
        }
    }

    fn questions(&mut self, ui: &mut Ui, state: &State) {
        match self.job.desk.question() {
            Some(Question::Password { wrong }) => {
                let (time, remember) = (ui.s.time, self.config.remember_passwords);
                // The last archive was done before a single frame could show it, and this one wants its own password.
                if !wrong && self.password.as_ref().is_some_and(PasswordBox::is_waiting) {
                    self.password = None;
                }
                let prompt = self.password.get_or_insert_with(|| PasswordBox::new(remember));
                // Asked again after an answer: it was wrong.
                if wrong && prompt.is_waiting() {
                    prompt.wrong(time);
                }
                if let Some(typed) = prompt.frame(ui, &state.name) {
                    match typed {
                        Typed::Password { text, remember } => self.job.desk.reply(Answer::Password { text, remember }),
                        Typed::Cancelled => self.job.cancel(),
                    }
                }
            }
            Some(Question::Conflict { count, example }) => {
                // The password was right.
                self.password = None;
                match conflict(ui, count, &example, self.config.expert) {
                    Some(Some(choice)) => self.job.desk.reply(Answer::Conflict(choice)),
                    Some(None) => self.job.cancel(),
                    None => {}
                }
            }
            // Keep the box while the password is being checked, but not for the next archive.
            None => {
                if state.phase != Phase::Opening {
                    self.password = None;
                } else if let Some(prompt) = &mut self.password {
                    if matches!(prompt.frame(ui, &state.name), Some(Typed::Cancelled)) {
                        self.job.cancel();
                    }
                }
            }
        }
    }
}

impl View for JobView {
    fn frame(&mut self, ui: &mut Ui) {
        #[allow(unused_mut)]
        let mut state = self.job.state();
        #[cfg(debug_assertions)]
        if let Some(Pretended { phase, number, count, .. }) = self.pretended {
            state.finished = false;
            (state.phase, state.number, state.count) = (phase, number, count);
        }
        let all_good = state.finished && !state.reports.is_empty() && state.reports.iter().all(Report::is_good);
        // Then the window stays until somebody has seen where the archive is, or what there is to know about a new file.
        let good = all_good && self.away.is_none() && !state.reports.iter().any(|r| note_of(r).is_some());
        if state.finished && self.finished_at.is_none() {
            self.on_finished(ui, &state, good);
        }
        let problems = if state.finished { self.troubles.clone() } else { Rc::default() };
        let question = self.job.desk.question();
        let asking = question.is_some() || self.password.is_some() && state.phase == Phase::Opening && !state.finished;
        let blocked = ui.block(asking);
        // The work needs the processor more than the climb does.
        let is_spared = ui.c.has_no_card() && !state.finished;
        let is_touched = ui.s.input.is_event();

        // The number never runs backwards, whatever the steps report.
        #[allow(unused_mut)]
        let mut fraction = if all_good { 1.0 } else { self.job.fraction() as f32 };
        #[cfg(debug_assertions)]
        if let Some(pretended) = &self.pretended {
            fraction = pretended.fraction;
        }
        self.shown = self.shown.max(fraction.min(1.0));
        // There is always some progress, so gliding there would never come to rest and draw as often as the screen can show it.
        let done = if is_spared { ui.put(id("done"), self.shown) } else { ui.glide_from(id("done"), 0.0, self.shown, if state.finished { 0.35 } else { 0.55 }) };
        let finish = if all_good && done > 0.985 { ui.spring_from(id("finish"), 0.0, 1.0) } else { 0.0 };
        // An archive that is only in another place has made it to the top all the same.
        let trouble = ui.glide(id("trouble"), (!problems.is_empty() && !all_good) as u8 as f32, 0.4);

        if window::design() == Design::Classic {
            self.classic(ui, &state, &problems, good, asking);
        } else {
            self.climbing(ui, &state, &problems, [done, finish, trouble], good, asking);
        }
        ui.block(blocked);
        if !state.finished {
            self.questions(ui, &state);
            // Smooth enough for the climb without redrawing at the full refresh rate for minutes. Numbers alone need less, and
            // none at all while they stay what they are. What somebody has just done may only be seen in the next frame.
            if !ui.style.static_mode && !is_spared {
                ui.wake_in(1.0 / 60.0);
            } else if is_touched || !self.stands_still(asking) {
                ui.wake_in(0.1);
            }
        }
        let bar = if state.finished {
            if all_good { Bar::None } else { Bar::Failed }
        } else if self.job.control().is_paused() || question.is_some() {
            Bar::Paused((self.shown * 1000.0) as u32)
        } else if self.shown <= 0.0 {
            Bar::Busy
        } else {
            Bar::Running((self.shown * 1000.0) as u32)
        };
        let taskbar = self.taskbar.clone();
        ui.later(move |hwnd| taskbar.borrow_mut().show(hwnd, bar));
    }

    fn closing(&mut self) -> bool {
        if self.job.state().finished {
            return true;
        }
        // The window stays until everything half-finished is cleaned up, then closes by itself.
        self.job.cancel();
        false
    }
}

impl JobView {
    /// `done`, `finish` and `trouble` say how far the climb is.
    fn climbing(&mut self, ui: &mut Ui, state: &State, problems: &[Trouble], [done, finish, trouble]: [f32; 3], good: bool, asking: bool) {
        let (c, t) = (ui.c, ui.t);
        let window = ui.window();
        // Landscape first; everything else lies on top of the sky.
        let land = Rect::new(0.0, 88.0, window.w, 160.0);
        // Without a pulse and without wind in the flag.
        let time = if ui.style.static_mode { 0.0 } else { ui.s.time };
        self.climb.draw(c, &t, land, done, finish, trouble, time);
        let panel = self.panel(ui, land.bottom());
        self.title_bar(ui, state, 44.0, asking);

        let width = window.w - 2.0 * SIDE;
        if problems.is_empty() {
            self.names(ui, state, 50.0);
            let percent = format!("{}", (done * 100.0).floor() as u32);
            let (x, y) = (SIDE, 92.0);
            if finish > 0.0 {
                let pop = finish.min(1.15);
                c.transformed(0.8 + 0.2 * pop, (x, y + 28.0), (0.0, 0.0), || {
                    c.text(Rect::new(x, y, 200.0, 56.0), self.verdict(), BIG, Align::Left, t.accent.fade(pop.min(1.0)));
                });
            } else {
                let w = c.text(Rect::new(x, y, 200.0, 56.0), &percent, BIG, Align::Left, t.text);
                c.text(Rect::new(x + w + 3.0, y + 17.0, 40.0, 34.0), "%", Font::new(22.0, 700), Align::Left, t.dim);
            }
        } else {
            self.trouble(ui, problems, Rect::new(SIDE, 50.0, width, land.bottom() - 58.0));
        }
        if state.finished {
            self.finished_panel(ui, state, panel, good);
        } else {
            self.running_panel(ui, state, panel);
        }
    }

    /// Flat, with a bar instead of the mountain and all the numbers there are.
    fn classic(&mut self, ui: &mut Ui, state: &State, problems: &[Trouble], good: bool, asking: bool) {
        let (c, t) = (ui.c, ui.t);
        let window = ui.window();
        let floor = window.h - 58.0;
        let panel = self.panel(ui, floor);
        self.title_bar(ui, state, app::SLIM, asking);

        let width = window.w - 2.0 * SIDE;
        let row = |y: f32, h: f32| Rect::new(SIDE, y, width, h);
        if problems.is_empty() {
            self.names(ui, state, 48.0);
            let numbers = if state.finished { Numbers::default() } else { self.numbers(ui, state) };
            let is_known = self.shown > 0.0;
            c.text(row(102.0, 22.0), &numbers.size, BODY.tabular(), Align::Left, t.text);
            if good {
                c.text(row(102.0, 22.0), self.verdict(), STRONG, Align::Right, t.accent);
            } else if is_known {
                c.text(row(102.0, 22.0), &format!("{}%", (self.shown * 100.0).floor() as u32), STRONG.tabular(), Align::Right, t.text);
            }
            self.bar(ui, row(130.0, 8.0), is_known || state.finished, !state.finished && self.stands_still(asking));
            if let Some(notice) = numbers.notice {
                c.text(row(148.0, 20.0), notice, SMALL, Align::Left, t.dim);
            } else {
                // The speed comes and goes, so it is the last one, and leaves no gap.
                for (i, text) in numbers.files.into_iter().chain(numbers.speed).enumerate() {
                    c.text(row(148.0 + 20.0 * i as f32, 20.0), &text, SMALL.tabular(), Align::Left, t.dim);
                }
                c.text(row(148.0, 20.0), &numbers.left.unwrap_or_default(), SMALL.tabular(), Align::Right, t.dim);
            }
        } else {
            self.trouble(ui, problems, row(48.0, floor - 58.0));
        }
        if state.finished {
            self.finished_panel(ui, state, panel, good);
        } else {
            self.buttons(ui, state, panel);
        }
    }

    /// As long as nobody knows how far it is, a piece of it goes from one end to the other, in steps.
    fn bar(&mut self, ui: &mut Ui, rect: Rect, is_known: bool, stands_still: bool) {
        const STEPS: u64 = 20;
        let (c, t, radius) = (ui.c, ui.t, ui.style.pill);
        let rect = Rect { y: c.snap(rect.y), ..rect };
        let color = if stands_still { t.dim } else { t.accent };
        c.fill(rect, radius, t.raised_line);
        if is_known {
            // Never narrower than its round ends.
            c.fill(Rect { w: (rect.w * self.shown).max(rect.h), ..rect }, radius, color);
            return;
        }
        if !stands_still {
            self.moved_at = ui.s.time;
        }
        let way = ((self.moved_at * 10.0) as u64 % STEPS + 1) as f32 / (STEPS + 1) as f32;
        let width = rect.w * 0.25;
        let end = rect.x + (rect.w + width) * way;
        let begin = (end - width).max(rect.x);
        c.fill(Rect { x: begin, w: end.min(rect.right()) - begin, ..rect }, radius, color);
    }

    /// The ground of the lower edge from `top` on. Returns the place for what is on it.
    fn panel(&self, ui: &Ui, top: f32) -> Rect {
        let (c, t, window) = (ui.c, ui.t, ui.window());
        let panel = Rect::new(0.0, top, window.w, window.h - top);
        c.fill(panel, 0.0, if t.dark { t.popup } else { t.popup.alpha(0.96) });
        c.fill(Rect { h: 1.0 / c.scale, ..panel }, 0.0, t.line);
        let inner = panel.inset_xy(SIDE, 0.0);
        inner.center(inner.w, 38.0)
    }

    /// Its buttons work even while something is being asked.
    fn title_bar(&self, ui: &mut Ui, state: &State, height: f32, asking: bool) {
        let (c, t) = (ui.c, ui.t);
        ui.drag_area(Rect::new(0.0, 0.0, ui.window().w, height));
        // In the classic design, everything is where the title bars of the other windows have it.
        let (left, size, gap, font, color) = if height == app::SLIM {
            (9.0, 16.0, 8.0, BODY, if ui.s.active_window { t.text } else { t.dim })
        } else {
            (16.0, 18.0, 9.0, STRONG, t.text)
        };
        emblem(c, Rect::new(left, (height - size) / 2.0, size, size));
        let heading = self.title(state);
        let x = left + size + gap;
        c.text(Rect::new(x, 0.0, 300.0, height), heading, font, Align::Left, color);
        if state.count > 1 && !state.finished {
            let x = x + c.text_width(heading, font) + 9.0;
            crate::icons::chip(ui, x, height / 2.0, &format!("{} / {}", state.number + 1, state.count), None, t.accent, t.tint);
        }
        ui.block(false);
        ui.caption_buttons(height, true, false);
        ui.block(asking);
    }

    /// The archive, and below it the file that is being worked on.
    fn names(&self, ui: &Ui, state: &State, y: f32) {
        let (c, t) = (ui.c, ui.t);
        let width = ui.window().w - 2.0 * SIDE;
        c.text(Rect::new(SIDE, y, width, 22.0), &state.name, NAME, Align::Left, t.text);
        #[allow(unused_mut)]
        let mut current = if state.finished { String::new() } else { self.job.progress.current.lock().map(|s| s.clone()).unwrap_or_default() };
        #[cfg(debug_assertions)]
        if self.pretended.is_some_and(|p| p.phase == Phase::Opening) {
            current.clear();
        }
        let below = current.rsplit(['/', '\\']).next().unwrap_or_default();
        c.text(Rect::new(SIDE, y + 22.0, width, 18.0), below, SMALL, Align::Left, t.dim);
    }

    fn verdict(&self) -> &'static str {
        if self.purpose == Purpose::Test { tr("정상", "OK") } else { tr("완료", "Done") }
    }

    /// One message in plain text, or a list when there are several.
    fn trouble(&mut self, ui: &mut Ui, problems: &[Trouble], mut area: Rect) {
        let (c, t) = (ui.c, ui.t);
        if let [one] = problems {
            let mut row = area.cut_top(22.0, 2.0);
            self.copy_button(ui, 0, one, row.cut_right(26.0, 8.0).center(26.0, 26.0));
            c.text(row, &one.name, NAME, Align::Left, t.text);
            if !one.folder.is_empty() {
                c.text(area.cut_top(18.0, 4.0), &one.folder, SMALL, Align::Left, t.faint);
            }
            c.paragraph(area, &one.reason, BODY, Align::Left, if one.about == About::Problem { t.danger } else { t.dim }, 21.0, 4);
            return;
        }
        c.text(area.cut_top(22.0, 6.0), &count_troubles(problems), NAME, Align::Left, t.text);
        const ROW: f32 = 40.0;
        c.fill(area, ui.style.control, t.popup);
        c.border(area, ui.style.control, t.popup_line, ui.style.edge(c));
        let content = problems.len() as f32 * ROW + 8.0;
        let offset = ui.scroll("problems", area, content);
        ui.push_clip(area.inset(1.0));
        let first = (offset / ROW) as usize;
        for (i, one) in problems.iter().enumerate().skip(first).take((area.h / ROW) as usize + 2) {
            let mut row = Rect::new(area.x + 12.0, area.y + 4.0 + i as f32 * ROW - offset, area.w - 30.0, ROW).inset_xy(0.0, 3.0);
            self.copy_button(ui, i, one, row.cut_right(26.0, 8.0).center(26.0, 26.0));
            let mut line = row.cut_top(18.0, 0.0);
            let width = c.text_width(&one.name, SMALL).ceil().min(line.w);
            c.text(line.cut_left(width, 10.0), &one.name, SMALL, Align::Left, t.text);
            if line.w > 40.0 {
                c.text(line, &one.folder, SMALL, Align::Left, t.faint);
            }
            let color = if one.about == About::Problem { t.danger } else { t.dim };
            c.text(row, &one.reason.replace('\n', " "), SMALL, Align::Left, color);
        }
        ui.pop_clip();
        ui.scroll_bar("problems", area, content);
    }

    /// Names are cut off where they do not fit, but the whole path has to be at hand.
    fn copy_button(&mut self, ui: &mut Ui, number: usize, trouble: &Trouble, place: Rect) {
        let is_done = self.copied == Some(number);
        let (glyph, tip) = if is_done { (icon::CHECK, tr("복사했습니다", "Copied")) } else { (icon::COPY, tr("전체 경로 복사", "Copy full path")) };
        if ui.icon_button(("copy-path", number), place, glyph, tip, true) {
            set_clipboard(&trouble.path.encode_utf16().collect::<Vec<_>>());
            self.copied = Some(number);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use dz_engine::extract::Problem;

    use crate::job::ConvertDone;
    #[cfg(debug_assertions)]
    use crate::job::{tests::{converted, converting, finish}, ConvertTick};
    #[cfg(debug_assertions)]
    use crate::{gfx::Canvas, style::UiStyle, theme::LIGHT, ui::State};

    fn report(archive: &str, problems: &[(&str, &str)], original: Original) -> Report {
        let problems = problems.iter().map(|(path, reason)| Problem { path: path.to_string(), reason: reason.to_string() }).collect();
        let done = Finished { output: PathBuf::new(), files: 1, bytes: 1, problems, had_failures: false, warning: None, original, picture: None, converted: None };
        Report { purpose: Purpose::Extract, archive: archive.into(), result: Ok(done), left: Vec::new() }
    }

    #[test]
    fn what_is_wrong_with_the_whole_archive_is_told() {
        let warned = |warning: Warning, original: Original| {
            let mut report = report(r"D:\a\b.zip", &[], original);
            report.result.as_mut().unwrap().warning = Some(warning);
            assert!(!report.is_good());
            troubles(&[report], None)
        };
        let damaged = warned(Warning::Damaged("잘림".into()), Original::Untouched);
        assert_eq!((damaged.len(), damaged[0].reason.as_str(), damaged[0].about), (1, "파일 1개를 복구했습니다. 잘림", About::Problem));
        assert_eq!(warned(Warning::Unchecked, Original::Untouched).len(), 1);
        // Once is enough.
        assert_eq!(warned(Warning::Unchecked, Original::Kept("검사를 취소해서".into())).len(), 1);

        let left = vec![Problem { path: r"D:\a\메모.txt".into(), reason: "남겼음".into() }];
        let stopped = Report { result: Err(Error::Cancelled), left, ..report("a.zip", &[], Original::Untouched) };
        let list = troubles(&[stopped], None);
        assert_eq!((list.len(), list[0].name.as_str(), list[0].folder.as_str()), (1, "메모.txt", r"D:\a"));
    }

    /// Whoever compresses without a form is told where to look, although everything went well.
    #[test]
    fn an_archive_in_another_place_is_told() {
        let away = Path::new(r"\\nas\share\압축");
        let made = |problems: &[(&str, &str)]| {
            let mut report = Report { purpose: Purpose::Create, ..report(r"C:\여행\여행.zip", problems, Original::Untouched) };
            report.result.as_mut().unwrap().output = r"C:\여행\여행 (2).zip".into();
            report
        };
        let list = troubles(&[made(&[])], Some(away));
        let [one] = list.as_slice() else { panic!("{list:?}") };
        assert_eq!((one.name.as_str(), one.folder.as_str(), one.about), ("여행 (2).zip", r"C:\여행", About::Place));
        assert!(one.reason.contains(r"\\nas\share\압축") && one.reason.contains("설정"), "{}", one.reason);
        assert!(made(&[]).is_good() && finished_title(Purpose::Create, &[made(&[])]) == "압축했습니다");
        // It is none of the problems.
        let list = troubles(&[made(&[("a.txt", "이유")])], Some(away));
        assert_eq!((list.len(), count_troubles(&list).as_str()), (2, "문제가 1건 있습니다"));
        // Nothing to look for, or nothing to tell.
        let failed = Report { result: Err(Error::OutOfMemory), ..made(&[]) };
        let stopped = Report { result: Err(Error::Cancelled), ..made(&[]) };
        assert!(troubles(&[failed], Some(away)).iter().all(|t| t.about == About::Problem));
        assert!(troubles(&[stopped], Some(away)).is_empty() && troubles(&[made(&[])], None).is_empty());
    }

    #[test]
    fn the_title_says_what_it_is_about() {
        let told = |purpose, problems: &[(&str, &str)], had_failures: bool, warning: Option<Warning>| {
            let mut report = report("a.zip", problems, Original::Untouched);
            let done = report.result.as_mut().unwrap();
            (done.had_failures, done.warning) = (had_failures, warning);
            finished_title(purpose, &[report])
        };
        let title = |purpose, problems: &[(&str, &str)], warning| told(purpose, problems, !problems.is_empty(), warning);
        let problem = [("b.txt", "이유")];
        assert_eq!((title(Purpose::Create, &[], None), title(Purpose::Create, &problem, None)), ("압축했습니다", "일부 파일을 넣지 못했습니다"));
        // Files that are in there but cannot be read again are not files that were left out.
        assert_eq!(title(Purpose::Create, &problem, Some(Warning::Doubtful)), "압축했지만 검사에서 문제가 생겼습니다");
        assert_eq!(told(Purpose::Create, &problem, false, Some(Warning::Changed)), "압축하는 동안 바뀐 파일이 있습니다");
        assert_eq!(title(Purpose::Create, &[], Some(Warning::Unchecked)), "압축했지만 검사는 취소했습니다");
        // All files are in there, and one of them has changed. Then somebody does not wait for the check.
        assert_eq!(told(Purpose::Create, &problem, false, Some(Warning::Unchecked)), "압축했지만 검사는 취소했습니다");
        assert_eq!(told(Purpose::Create, &problem, true, Some(Warning::Unchecked)), "일부 파일을 넣지 못했습니다");
        assert_eq!((title(Purpose::Extract, &problem, None), title(Purpose::Extract, &[], Some(Warning::Damaged("잘림".into())))), ("일부 파일을 풀지 못했습니다", "읽을 수 있는 것만 풀었습니다"));
        let failed = |error| [Report { result: Err(error), ..report("a.zip", &[], Original::Untouched) }];
        assert_eq!((finished_title(Purpose::Create, &failed(Error::OutOfMemory)), finished_title(Purpose::Create, &failed(Error::Cancelled))), ("압축하지 못했습니다", "취소했습니다"));
        assert_eq!((title(Purpose::Test, &[], None), title(Purpose::Test, &problem, None)), ("이상 없습니다", "문제가 있습니다"));
    }

    /// The sizes before and after, or why it did not work.
    fn conversion(name: &str, result: Result<(u64, u64), Error>, note: Option<&str>) -> Report {
        let result = result.map(|(source_bytes, output_bytes)| {
            let output = PathBuf::from(format!(r"D:\영상\{name}.mp4"));
            let converted = Some(ConvertDone { output: output.clone(), source_bytes, output_bytes, note: note.map(String::from) });
            Finished { output, bytes: output_bytes, converted, ..report("a", &[], Original::Untouched).result.unwrap() }
        });
        Report { purpose: Purpose::Convert, archive: format!(r"D:\영상\{name}.mkv").into(), result, left: Vec::new() }
    }

    #[test]
    fn converted_files_are_told_in_words() {
        let good = || conversion("a", Ok((1 << 30, 300 << 20)), None);
        let noted = || conversion("b", Ok((512 << 20, 40 << 20)), Some("2.5초 앞에서 시작합니다."));
        let failed = || conversion("c", Err(Error::Other("소리를 읽지 못했습니다.".into())), None);
        let stopped = || conversion("d", Err(Error::Cancelled), None);
        let title = |reports: &[Report]| finished_title(Purpose::Convert, reports);
        assert_eq!([title(&[good()]), title(&[good(), noted()])], ["변환했습니다"; 2]);
        assert_eq!([title(&[good(), failed()]), title(&[failed(), stopped()])], ["일부 파일을 변환하지 못했습니다"; 2]);
        assert_eq!([title(&[failed()]), title(&[failed(), failed()])], ["변환하지 못했습니다"; 2]);
        assert_eq!([title(&[stopped()]), title(&[good(), stopped()])], ["취소했습니다"; 2]);

        // What did not work does not make the sizes look better.
        assert_eq!(converted_summary(&[good()]), "1.00 GB → 300 MB");
        assert_eq!(converted_summary(&[good(), failed(), noted()]), "파일 2개 · 1.50 GB → 340 MB");
        assert_eq!(converted_summary(&[failed(), stopped()]), "");

        assert!(troubles(&[good(), stopped()], None).is_empty() && noted().is_good());
        let list = troubles(&[good(), noted(), failed()], None);
        let [note, problem] = list.as_slice() else { panic!("{list:?}") };
        assert_eq!((note.name.as_str(), note.folder.as_str(), note.reason.as_str(), note.about), ("b.mp4", r"D:\영상", "2.5초 앞에서 시작합니다.", About::Note));
        assert_eq!((problem.path.as_str(), problem.reason.as_str(), problem.about), (r"D:\영상\c.mkv", "소리를 읽지 못했습니다.", About::Problem));
        assert_eq!(count_troubles(&list), "문제가 1건 있습니다  ·  안내 1건");
        assert_eq!(count_troubles(&troubles(&[noted(), noted()], None)), "안내가 2건 있습니다");
    }

    #[test]
    fn converting_tells_how_fast_it_is() {
        let count = Count { done: 250_000, total: 1_000_000, ..Count::default() };
        let numbers = |is_last, rate, speed| Numbers::converting(is_last, count, rate, Encoding { source_bytes: 1 << 30, speed });
        let all = numbers(true, Some(25_000.0), Some(2.41));
        assert_eq!((all.size.as_str(), all.files.as_deref()), ("원본 1.00 GB", None));
        assert_eq!(all.line(), "2.4x  ·  약 30초 남음");
        assert_eq!(numbers(false, Some(25_000.0), Some(0.456)).line(), "0.46x  ·  이 파일 약 30초 남음");
        // Nobody knows yet, or it stands still.
        for (rate, speed) in [(None, None), (Some(0.0), Some(0.0)), (None, Some(f64::NAN))] {
            assert_eq!(numbers(true, rate, speed).line(), "");
        }
        assert_eq!(Numbers::converting(true, Count::default(), Some(1.0), Encoding::default()), Numbers::default());
    }

    /// In both designs, from the first frame until the window closes or waits for somebody.
    #[cfg(debug_assertions)]
    #[test]
    fn converting_can_be_watched() {
        let c = Canvas::offscreen(SIZE.0, SIZE.1, 1.0).unwrap();
        for design in [Design::Default, Design::Classic] {
            window::set_design(design);
            let mut state = State::default();
            state.style = design.style();
            let next = |view: &mut JobView, state: &mut State| {
                (state.time, state.dt) = (state.time + 0.5, 0.5);
                c.begin(LIGHT.base);
                let mut ui = Ui::begin(&c, LIGHT, state);
                view.frame(&mut ui);
                let is_closed = ui.s.close;
                ui.end();
                c.end(false).unwrap();
                (c.read_pixels().unwrap().data, is_closed)
            };
            let start = |requests| JobView::new(requests, Config::default(), Waker::none(), None);

            // Half of the first one, for as long as nobody lets it go on.
            let (go_on, wait) = std::sync::mpsc::channel::<()>();
            let wait = std::sync::Mutex::new(wait);
            let half = converting(Path::new(r"Q:\a.mkv"), move |_, tell| {
                tell(ConvertTick { ratio: 0.5, speed: Some(2.4), ..Default::default() });
                let _ = wait.lock().unwrap().recv();
                converted(r"Q:\a.mp4", 1 << 30, 300 << 20, None)
            });
            let mut view = start(vec![half, converting(Path::new(r"Q:\b.mkv"), |_, _| converted(r"Q:\b.mp4", 1 << 29, 40 << 20, None))]);
            while view.job.state().encoding.speed.is_none() {
                std::thread::yield_now();
            }
            let (first, _) = next(&mut view, &mut state);
            assert_eq!((view.title(&view.job.state()), view.shown), ("변환하는 중", 0.25));
            go_on.send(()).unwrap();
            finish(&view.job);
            let (last, is_closed) = next(&mut view, &mut state);
            assert!(first != last && !is_closed && view.troubles.is_empty() && view.closes_at.is_some());
            assert_eq!((view.title(&view.job.state()), view.shown), ("변환했습니다", 1.0));
            assert_eq!(JobView::outputs(&view.job.state()), [Path::new(r"Q:\a.mp4"), Path::new(r"Q:\b.mp4")]);

            // Whatever there is to read keeps the window open.
            for (note, reason) in [(Some("2.5초 앞에서 시작합니다."), None), (None, Some("소리를 읽지 못했습니다."))] {
                let runner = move |_: &dz_engine::Control, _: &mut dyn FnMut(ConvertTick)| match reason {
                    Some(reason) => Err(reason.to_string()),
                    None => converted(r"Q:\a.mp4", 9, 4, note),
                };
                let mut view = start(vec![converting(Path::new(r"Q:\a.mkv"), runner)]);
                finish(&view.job);
                let (_, is_closed) = next(&mut view, &mut state);
                assert!(!is_closed && view.closes_at.is_none());
                assert_eq!((view.troubles.len(), Some(view.troubles[0].reason.as_str())), (1, note.or(reason)));
            }

            // Nobody has to read that something was cancelled.
            let mut view = start(vec![converting(Path::new(r"Q:\a.mkv"), |control, _| { control.cancel(); Err("FFmpeg 종료".into()) })]);
            finish(&view.job);
            assert!(next(&mut view, &mut state).1);
        }
        window::set_design(Design::Default);
    }

    #[test]
    fn numbers_only_tell_what_is_known() {
        let count = Count { done: 100 << 20, total: 400 << 20, files: 3, all_files: 12 };
        let speed = Some((10 << 20) as f64);
        let extracting = |is_last, count, speed| Numbers::new(Phase::Extracting, is_last, false, count, speed);

        let all = extracting(true, count, speed);
        assert_eq!(all.size, format!("{} / {}", format_size(100 << 20), format_size(400 << 20)));
        assert_eq!((all.left.as_deref(), all.files.as_deref(), all.notice), (Some("약 30초 남음"), Some("파일 3 / 12"), None));
        assert_eq!(all.line(), format!("초당 {}  ·  약 30초 남음", format_size(10 << 20)));
        // What comes after this archive may take much longer.
        let more = extracting(false, count, speed);
        assert_eq!((more.speed.is_some(), more.left), (true, None));
        // A pause, or the very beginning. Then there is room for the files.
        let paused = extracting(true, count, None);
        assert_eq!((&paused.speed, &paused.left), (&None, &None));
        assert_eq!(paused.line(), "파일 3 / 12");
        // A little more may have been read than was expected, but nobody needs to see that, and no time is left.
        let over = extracting(true, Count { done: 500 << 20, ..count }, speed);
        assert_eq!((over.size, over.left), (format!("{0} / {0}", format_size(400 << 20)), None));

        // Nobody knows how much it is.
        assert_eq!(extracting(true, Count { total: 0, ..count }, speed), Numbers::default());
        for phase in [Phase::Opening, Phase::Waiting] {
            assert_eq!(Numbers::new(phase, true, false, Count::default(), None), Numbers::default());
        }
        // One file is what the name says already.
        assert_eq!(extracting(true, Count { all_files: 1, ..count }, None).files, None);
    }

    #[test]
    fn whoever_deletes_is_told_what_can_still_be_stopped() {
        let count = Count { done: 9, total: 9, files: 3, all_files: 3 };
        let deleting = |is_last, is_cancelling| {
            let numbers = Numbers::new(Phase::Deleting, is_last, is_cancelling, count, Some(1e6));
            assert!(numbers.size.is_empty());
            // It comes before everything else.
            let notice = numbers.notice.unwrap();
            assert_eq!(numbers.line(), notice);
            notice
        };
        assert_eq!(deleting(true, false), "지우기 시작하면 취소할 수 없습니다");
        assert_eq!(deleting(false, false), "취소하면 이 원본 다음부터 멈춥니다");
        assert_eq!((deleting(true, true), deleting(false, true)), ("이 원본까지만 지우고 멈춥니다", "이 원본까지만 지우고 멈춥니다"));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_job_does_not_move_if_nothing_else_does() {
        window::set_design(Design::Default);
        let c = Canvas::offscreen(SIZE.0, SIZE.1, 1.0).unwrap();
        let next = |style: &'static UiStyle| {
            let mut view = JobView::new(vec![Request::Test(r"Q:\nowhere\a.zip".into())], Config::default(), Waker::none(), None);
            view.pretend(Some(Pretended::default()));
            let mut state = State::default();
            (state.style, state.time) = (style, 1.0);
            let mut ui = Ui::begin(&c, LIGHT, &mut state);
            view.frame(&mut ui);
            ui.end();
            (state.animating, state.wake_at.map(|at| ((at - state.time) * 1000.0).round()))
        };
        // The climb goes on all the time, and otherwise only the numbers do.
        let climb = if c.has_no_card() { (false, Some(100.0)) } else { (true, Some(17.0)) };
        assert_eq!((next(&UiStyle::DEFAULT), next(&UiStyle::STILL)), (climb, (false, Some(100.0))));
    }

    /// Without a graphics card, every frame of the climb is time that the work does not get.
    #[cfg(debug_assertions)]
    #[test]
    fn the_climb_leaves_the_processor_to_the_work() {
        window::set_design(Design::Default);
        // What twenty frames of a job ask for that has got a little further before each of them, and what they ask for around a pause.
        let climb = |c: &Canvas| {
            let mut view = JobView::new(vec![Request::Test(r"Q:\nowhere\a.zip".into())], Config::default(), Waker::none(), None);
            let mut state = State::default();
            let next = |view: &mut JobView, state: &mut State| {
                (state.time, state.dt) = (state.time + 0.1, 0.1);
                let mut ui = Ui::begin(c, LIGHT, state);
                view.frame(&mut ui);
                ui.end();
                (state.animating, state.wake_at.map(|at| ((at - state.time) * 1000.0).round()))
            };
            view.pretend(Some(Pretended::default()));
            let asked: Vec<_> = (0..20)
                .map(|i| {
                    view.pretended.as_mut().unwrap().fraction = 0.3 + 0.01 * i as f32;
                    next(&mut view, &mut state)
                })
                .collect();
            // A click may only be seen in the next frame. After that, nothing changes any more.
            view.pause();
            state.input.pressed = true;
            let paused = [next(&mut view, &mut state), next(&mut view, &mut state)];
            view.job.control().set_paused(false);
            (asked, paused, next(&mut view, &mut state))
        };

        crate::gfx::go_without_card();
        let c = Canvas::offscreen(SIZE.0, SIZE.1, 1.0).unwrap();
        let slow = (false, Some(100.0));
        let (asked, paused, goes_on) = climb(&c);
        assert_eq!((asked, paused, goes_on), (vec![slow; 20], [slow, (false, None)], slow));
        drop(c);

        crate::gfx::forget_device(None);
        let c = Canvas::offscreen(SIZE.0, SIZE.1, 1.0).unwrap();
        // One that is only busy goes on as before.
        c.set_fast_draw(true, true);
        if !c.has_no_card() {
            let (asked, paused, goes_on) = climb(&c);
            assert_eq!(asked, vec![(true, Some(17.0)); 20]);
            assert!(paused.iter().chain([&goes_on]).all(|(_, wait)| *wait == Some(17.0)));
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// A window that has been left paused over night must not keep the processor busy.
    #[cfg(debug_assertions)]
    #[test]
    fn only_a_classic_job_that_moves_asks_for_another_frame() {
        let c = Canvas::offscreen(SIZE.0, SIZE.1, 1.0).unwrap();
        let start = |design: Design, pretended: Pretended| {
            window::set_design(design);
            let mut view = JobView::new(vec![Request::Test(r"Q:\nowhere\a.zip".into())], Config::default(), Waker::none(), None);
            view.pretend(Some(pretended));
            let mut state = State::default();
            state.style = design.style();
            (view, state)
        };
        // After how long the next frame comes by itself.
        let wait = |view: &mut JobView, state: &mut State| {
            state.time += 1.0;
            let mut ui = Ui::begin(&c, LIGHT, state);
            view.frame(&mut ui);
            ui.end();
            assert!(!state.animating || !state.style.static_mode);
            state.wake_at.map(|at| ((at - state.time) * 1000.0).round())
        };
        let opening = Pretended { phase: Phase::Opening, fraction: 0.0, done: 0, total: 0, files: (0, 0), ..Pretended::default() };

        for pretended in [Pretended::default(), opening] {
            let (mut view, mut state) = start(Design::Classic, pretended);
            assert_eq!(wait(&mut view, &mut state), Some(100.0));
            view.pause();
            assert_eq!(wait(&mut view, &mut state), None);
            let place = view.moved_at;
            assert_eq!(wait(&mut view, &mut state), None);
            assert_eq!(view.moved_at, place);
            view.job.control().set_paused(false);
            assert_eq!(wait(&mut view, &mut state), Some(100.0));
            // Tidying up is worth watching, even if it was paused before.
            view.pause();
            view.job.cancel();
            assert_eq!(wait(&mut view, &mut state), Some(100.0));
        }

        // Only the caret of the question blinks.
        let (mut view, mut state) = start(Design::Classic, opening);
        view.password = Some(PasswordBox::new(false));
        assert!(wait(&mut view, &mut state).is_none_or(|wait| wait > 300.0));

        // Somebody climbs a mountain there.
        let (mut view, mut state) = start(Design::Default, Pretended::default());
        let (climbing, paused) = if c.has_no_card() { (Some(100.0), None) } else { (Some(17.0), Some(17.0)) };
        assert_eq!(wait(&mut view, &mut state), climbing);
        view.pause();
        assert_eq!(wait(&mut view, &mut state), paused);
        window::set_design(Design::Default);
    }

    #[test]
    fn a_file_that_failed_is_not_counted_twice() {
        let folders = "아주 긴 이름을 가진 폴더/".repeat(20);
        let long = format!("{folders}마지막 사진.jpg");
        let kept = || Original::Kept("풀지 못한 파일이 있어서 원본을 지우지 않았습니다.".into());
        let list = troubles(&[report(r"D:\받은 파일\앨범.zip", &[(&long, "CRC 오류")], kept())], None);
        let [error, notice] = list.as_slice() else { panic!("{list:?}") };
        // The name can be seen, and nothing of the path gets lost.
        assert_eq!((error.name.as_str(), error.path.as_str(), error.about), ("마지막 사진.jpg", long.as_str(), About::Problem));
        assert_eq!(error.folder, folders.trim_end_matches('/'));
        assert_eq!((notice.name.as_str(), notice.path.as_str(), notice.about), ("앨범.zip", r"D:\받은 파일\앨범.zip", About::Original));
        assert_eq!(count_troubles(&list), "문제가 1건 있습니다  ·  지우지 않은 원본 1건");
        assert_eq!((count_troubles(&list[..1]), count_troubles(&list[1..])), ("문제가 1건 있습니다".into(), "원본을 지우지 않은 것이 1건 있습니다".into()));

        // What is wrong with the archive as a whole leads to the archive.
        let list = troubles(&[report(r"D:\a\b.tar", &[("b.tar", "잘림"), ("x/", "없음")], Original::Untouched)], None);
        assert_eq!((list[0].path.as_str(), list[1].name.as_str()), (r"D:\a\b.tar", "x"));
        let stopped = Report { result: Err(Error::Cancelled), ..report("a.zip", &[], Original::Untouched) };
        assert!(troubles(&[stopped, report("b.zip", &[], Original::Recycled)], None).is_empty());
    }
}
