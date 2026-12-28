//! The progress window: a climb up Dobongsan.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use dz_engine::error::Error;
use dz_engine::lang::{many, tr};
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, MB_ICONEXCLAMATION};

use crate::config::{After, Config, WindowSize};
use crate::edit::set_clipboard;
use crate::gfx::{Align, Font, Rect};
use crate::job::{Answer, Finished, Job, Notify, Original, Phase, Purpose, Question, Report, Request, State, Warning};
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
    /// Nothing went wrong with this one. An original is still there, that is all.
    is_notice: bool,
}

/// Everything that went wrong, everything that was left behind, and every original that was not deleted.
fn troubles(reports: &[Report]) -> Vec<Trouble> {
    let mut list = Vec::new();
    for report in reports {
        let whole = report.archive.to_string_lossy();
        let mut add = |path: &str, reason: String, is_notice| {
            // Of the archive itself only the name is known in there.
            let path = if path == report.name() { &whole } else { path };
            let whole_name = path.trim_end_matches(['/', '\\']);
            let (folder, name) = whole_name.rsplit_once(['/', '\\']).unwrap_or(("", whole_name));
            list.push(Trouble { name: name.into(), folder: folder.into(), path: path.into(), reason, is_notice });
        };
        match &report.result {
            Err(Error::Cancelled) => {}
            Err(e) => add(&whole, e.to_string(), false),
            Ok(done) => {
                done.problems.iter().for_each(|p| add(&p.path, p.reason.clone(), false));
                match &done.warning {
                    Some(Warning::Damaged(why)) => add(&whole, trf!("파일 {}개를 복구했습니다. {why}", format_count(done.files); "Recovered {}. {why}", many(done.files, "file")), false),
                    // Otherwise the reason is what is said about the originals.
                    Some(Warning::Unchecked) if !matches!(done.original, Original::Kept(_)) => {
                        add(&whole, tr("검사를 취소해서 만든 압축파일에 이상이 없는지는 확인하지 못했습니다.", "The check was cancelled, so it is not known whether the new archive is all right.").into(), false)
                    }
                    _ => {}
                }
                if let Original::Kept(why) = &done.original {
                    add(&whole, why.clone(), true);
                }
            }
        }
        report.left.iter().for_each(|p| add(&p.path, p.reason.clone(), false));
    }
    list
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
    }
}

/// "문제가 3건 있습니다 · 지우지 않은 원본 1건"
fn count_troubles(list: &[Trouble]) -> String {
    let notices = list.iter().filter(|t| t.is_notice).count();
    let count = |n: usize| format_count(n as u64);
    match (list.len() - notices, notices) {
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

pub struct JobView {
    job: Arc<Job>,
    purpose: Purpose,
    config: Config,
    climb: Climb,
    shown: f32,
    speed: Speed,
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
    /// Shows these numbers instead of the real ones: fraction, bytes done, bytes in total.
    #[cfg(debug_assertions)]
    pretended: Option<(f32, u64, u64)>,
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
        let job = Job::start(requests, config.clone(), waker, notify);
        JobView {
            job,
            purpose,
            config,
            climb: Climb::default(),
            shown: 0.0,
            speed: Speed::default(),
            password: None,
            troubles: Rc::default(),
            copied: None,
            finished_at: None,
            closes_at: None,
            mouse: (0.0, 0.0),
            taskbar: Rc::default(),
            #[cfg(debug_assertions)]
            pretended: None,
        }
    }

    #[cfg(debug_assertions)]
    pub fn pretend(&mut self, numbers: Option<(f32, u64, u64)>) {
        self.pretended = numbers;
        self.finished_at = None;
        self.closes_at = None;
        self.shown = 0.0;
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
            };
        }
        finished_title(self.purpose, &state.reports)
    }

    fn outputs(state: &State) -> Vec<&Path> {
        state.reports.iter().filter_map(|r| r.result.as_ref().ok()).map(|f| f.output.as_path()).collect()
    }

    fn running_panel(&mut self, ui: &mut Ui, state: &State, mut panel: Rect) {
        let t = ui.t;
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

        let progress = &self.job.progress;
        #[allow(unused_mut)]
        let (mut done, mut total) = (progress.done.load(Relaxed), progress.total.load(Relaxed));
        #[cfg(debug_assertions)]
        if let Some((_, some, all)) = self.pretended {
            (done, total) = (some + (ui.s.time * 48e6) as u64, all);
        }
        let (files, all) = (progress.files_done.load(Relaxed), progress.files_total.load(Relaxed));
        let speed = if paused { None } else { self.speed.update(ui.s.time, done) };
        let mut rows = panel.center(panel.w, 42.0);
        let first = if total == 0 || matches!(state.phase, Phase::Opening | Phase::Waiting | Phase::Deleting) {
            String::new()
        } else {
            format!("{} / {}", format_size(done.min(total)), format_size(total))
        };
        ui.c.text(rows.cut_top(22.0, 0.0), &first, BODY.tabular(), Align::Left, t.text);
        let mut parts = Vec::new();
        if let Some(speed) = speed.filter(|s| *s > 1024.0 && total > 0) {
            // Until the end of the whole queue only the current archive is known, so say what is certain.
            parts.push(trf!("초당 {}", "{}/s", format_size(speed as u64)));
            if state.number + 1 == state.count && total > done {
                parts.push(time_left((total - done) as f64 / speed));
            }
        }
        if state.phase == Phase::Deleting {
            // What is deleted does not come back half way.
            parts = vec![match (cancelling, state.number + 1 < state.count) {
                (true, _) => tr("이 원본까지만 지우고 멈춥니다", "Finishes deleting this original, then stops").into(),
                (false, true) => tr("취소하면 이 원본 다음부터 멈춥니다", "If you cancel, it stops after this original").into(),
                (false, false) => tr("지우기 시작하면 취소할 수 없습니다", "Deleting cannot be cancelled once it has begun").into(),
            }];
        }
        if parts.is_empty() && all > 1 && total > 0 {
            parts.push(trf!("파일 {} / {}", "File {} of {}", format_count(files), format_count(all)));
        }
        ui.c.text(rows, &parts.join("  ·  "), SMALL.tabular(), Align::Left, t.dim);
    }

    fn finished_panel(&mut self, ui: &mut Ui, state: &State, mut panel: Rect, good: bool) {
        let t = ui.t;
        let outputs = JobView::outputs(state);
        let mut hold = false;
        if self.purpose == Purpose::Test || outputs.is_empty() {
            let close = panel.cut_right(86.0, 8.0);
            ui.s.close |= ui.button("close", close, None, tr("닫기", "Close"), Look::Primary);
        } else {
            let label = if self.purpose == Purpose::Create { tr("위치 열기", "Open location") } else { tr("폴더 열기", "Open folder") };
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
        ui.c.text(rows.cut_top(22.0, 0.0), &summary, BODY.tabular(), Align::Left, t.text);
        let originals = if self.purpose == Purpose::Create { tr("원본", "Originals") } else { tr("압축파일", "Archives") };
        let fate = match results.last().map(|r| &r.original) {
            Some(Original::Recycled) if good => trf!("{originals}은 휴지통으로 보냈습니다", "{originals} moved to the Recycle Bin"),
            Some(Original::Erased) if good => trf!("{originals}은 삭제했습니다", "{originals} deleted"),
            _ if state.seconds >= 1.0 && good => trf!("{}초 걸림", "Took {} s", state.seconds.round()),
            _ => String::new(),
        };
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
        self.troubles = troubles(&state.reports).into();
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
        if self.pretended.is_some() {
            state.finished = false;
            state.phase = Phase::Extracting;
        }
        let (c, t) = (ui.c, ui.t);
        let window = ui.window();
        let good = state.finished && !state.reports.is_empty() && state.reports.iter().all(Report::is_good);
        if state.finished && self.finished_at.is_none() {
            self.on_finished(ui, &state, good);
        }
        let problems = if state.finished { self.troubles.clone() } else { Rc::default() };
        let question = self.job.desk.question();
        let asking = question.is_some() || self.password.is_some() && state.phase == Phase::Opening && !state.finished;
        let blocked = ui.block(asking);

        // The number never runs backwards, whatever the steps report.
        #[allow(unused_mut)]
        let mut fraction = if good { 1.0 } else { self.job.fraction() as f32 };
        #[cfg(debug_assertions)]
        if let Some((pretended, ..)) = self.pretended {
            fraction = pretended;
        }
        self.shown = self.shown.max(fraction.min(1.0));
        let done = ui.glide_from(id("done"), 0.0, self.shown, if state.finished { 0.35 } else { 0.55 });
        let finish = if good && done > 0.985 { ui.spring_from(id("finish"), 0.0, 1.0) } else { 0.0 };
        let trouble = ui.glide(id("trouble"), !problems.is_empty() as u8 as f32, 0.4);

        // Landscape first; everything else lies on top of the sky.
        let land = Rect::new(0.0, 88.0, window.w, 160.0);
        let time = ui.s.time;
        self.climb.draw(c, &t, land, done, finish, trouble, time);
        let panel = Rect::new(0.0, land.bottom(), window.w, window.h - land.bottom());
        c.fill(panel, 0.0, if t.dark { t.popup } else { t.popup.alpha(0.96) });
        c.fill(Rect { h: 1.0 / c.scale, ..panel }, 0.0, t.line);

        let title = Rect::new(0.0, 0.0, window.w, 44.0);
        ui.drag_area(title);
        emblem(c, Rect::new(16.0, 13.0, 18.0, 18.0));
        let heading = self.title(&state);
        c.text(Rect::new(43.0, 0.0, 300.0, 44.0), heading, STRONG, Align::Left, t.text);
        if state.count > 1 && !state.finished {
            let x = 43.0 + c.text_width(heading, STRONG) + 9.0;
            crate::icons::chip(c, x, 22.0, &format!("{} / {}", state.number + 1, state.count), None, t.accent, t.tint);
        }
        ui.block(false);
        ui.caption_buttons(44.0, true, false);
        ui.block(asking);

        let x = 24.0;
        let width = window.w - 2.0 * x;
        if problems.is_empty() {
            c.text(Rect::new(x, 50.0, width, 22.0), &state.name, NAME, Align::Left, t.text);
            let current = self.job.progress.current.lock().map(|s| s.clone()).unwrap_or_default();
            let below = if state.finished { String::new() } else { current };
            let below = below.rsplit(['/', '\\']).next().unwrap_or_default().to_string();
            c.text(Rect::new(x, 72.0, width, 18.0), &below, SMALL, Align::Left, t.dim);
            let percent = format!("{}", (done * 100.0).floor() as u32);
            let y = 92.0;
            if finish > 0.0 {
                let label = if self.purpose == Purpose::Test { tr("정상", "OK") } else { tr("완료", "Done") };
                let pop = finish.min(1.15);
                c.transformed(0.8 + 0.2 * pop, (x, y + 28.0), (0.0, 0.0), || {
                    c.text(Rect::new(x, y, 200.0, 56.0), label, BIG, Align::Left, t.accent.fade(pop.min(1.0)));
                });
            } else {
                let w = c.text(Rect::new(x, y, 200.0, 56.0), &percent, BIG, Align::Left, t.text);
                c.text(Rect::new(x + w + 3.0, y + 17.0, 40.0, 34.0), "%", Font::new(22.0, 700), Align::Left, t.dim);
            }
        } else {
            self.trouble(ui, &problems, Rect::new(x, 50.0, width, land.bottom() - 58.0));
        }

        let inner = panel.inset_xy(x, 0.0);
        let inner = inner.center(inner.w, 38.0);
        if state.finished {
            self.finished_panel(ui, &state, inner, good);
        } else {
            self.running_panel(ui, &state, inner);
        }
        ui.block(blocked);
        if !state.finished {
            self.questions(ui, &state);
            // Smooth enough for the climb without redrawing at the full refresh rate for minutes.
            ui.wake_in(1.0 / 60.0);
        }

        let bar = if state.finished {
            if good { Bar::None } else { Bar::Failed }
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
            c.paragraph(area, &one.reason, BODY, Align::Left, if one.is_notice { t.dim } else { t.danger }, 21.0, 4);
            return;
        }
        c.text(area.cut_top(22.0, 6.0), &count_troubles(problems), NAME, Align::Left, t.text);
        const ROW: f32 = 40.0;
        c.fill(area, 9.0, t.popup);
        c.border(area, 9.0, t.popup_line, 1.0);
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
            let color = if one.is_notice { t.dim } else { t.danger };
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

    use std::path::PathBuf;

    use dz_engine::extract::Problem;

    fn report(archive: &str, problems: &[(&str, &str)], original: Original) -> Report {
        let problems = problems.iter().map(|(path, reason)| Problem { path: path.to_string(), reason: reason.to_string() }).collect();
        let done = Finished { output: PathBuf::new(), files: 1, bytes: 1, problems, had_failures: false, warning: None, original, picture: None };
        Report { purpose: Purpose::Extract, archive: archive.into(), result: Ok(done), left: Vec::new() }
    }

    #[test]
    fn what_is_wrong_with_the_whole_archive_is_told() {
        let warned = |warning: Warning, original: Original| {
            let mut report = report(r"D:\a\b.zip", &[], original);
            report.result.as_mut().unwrap().warning = Some(warning);
            assert!(!report.is_good());
            troubles(&[report])
        };
        let damaged = warned(Warning::Damaged("잘림".into()), Original::Untouched);
        assert_eq!((damaged.len(), damaged[0].reason.as_str(), damaged[0].is_notice), (1, "파일 1개를 복구했습니다. 잘림", false));
        assert_eq!(warned(Warning::Unchecked, Original::Untouched).len(), 1);
        // Once is enough.
        assert_eq!(warned(Warning::Unchecked, Original::Kept("검사를 취소해서".into())).len(), 1);

        let left = vec![Problem { path: r"D:\a\메모.txt".into(), reason: "남겼음".into() }];
        let stopped = Report { result: Err(Error::Cancelled), left, ..report("a.zip", &[], Original::Untouched) };
        let list = troubles(&[stopped]);
        assert_eq!((list.len(), list[0].name.as_str(), list[0].folder.as_str()), (1, "메모.txt", r"D:\a"));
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

    #[test]
    fn a_file_that_failed_is_not_counted_twice() {
        let folders = "아주 긴 이름을 가진 폴더/".repeat(20);
        let long = format!("{folders}마지막 사진.jpg");
        let kept = || Original::Kept("풀지 못한 파일이 있어서 원본을 지우지 않았습니다.".into());
        let list = troubles(&[report(r"D:\받은 파일\앨범.zip", &[(&long, "CRC 오류")], kept())]);
        let [error, notice] = list.as_slice() else { panic!("{list:?}") };
        // The name can be seen, and nothing of the path gets lost.
        assert_eq!((error.name.as_str(), error.path.as_str(), error.is_notice), ("마지막 사진.jpg", long.as_str(), false));
        assert_eq!(error.folder, folders.trim_end_matches('/'));
        assert_eq!((notice.name.as_str(), notice.path.as_str(), notice.is_notice), ("앨범.zip", r"D:\받은 파일\앨범.zip", true));
        assert_eq!(count_troubles(&list), "문제가 1건 있습니다  ·  지우지 않은 원본 1건");
        assert_eq!((count_troubles(&list[..1]), count_troubles(&list[1..])), ("문제가 1건 있습니다".into(), "원본을 지우지 않은 것이 1건 있습니다".into()));

        // What is wrong with the archive as a whole leads to the archive.
        let list = troubles(&[report(r"D:\a\b.tar", &[("b.tar", "잘림"), ("x/", "없음")], Original::Untouched)]);
        assert_eq!((list[0].path.as_str(), list[1].name.as_str()), (r"D:\a\b.tar", "x"));
        let stopped = Report { result: Err(Error::Cancelled), ..report("a.zip", &[], Original::Untouched) };
        assert!(troubles(&[stopped, report("b.zip", &[], Original::Recycled)]).is_empty());
    }
}
