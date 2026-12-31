//! Work that runs behind a progress window: extracting, compressing, testing, viewing and converting.

use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use dz_engine::archive::{Archive, OpenOptions};
use dz_engine::create::{create, test_and_count, verify_and_hold, Changed, CreateOptions, Tested};
use dz_engine::error::{Error, Result};
use dz_engine::extract::{check_conflicts, extract, Conflict, ExtractOptions, Layout, Problem, Progress, Selection};
use dz_engine::identity::{FileId, Identity, Protected};
use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::names::VolumeSet;
use dz_engine::originals;
use dz_engine::streams::lock;
use dz_engine::{util, ArchiveInfo, Control};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, ReleaseMutex, SetPriorityClass, WaitForSingleObject, BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
};

use crate::config::{Config, NewFolder, SameNames};
use crate::opening::{open_with, Desk, Passwords};
use crate::place;
use crate::session::Unfinished;
use crate::task::spawn;
use crate::tree::{kind_of, Kind};
use crate::window::Waker;

#[derive(Clone)]
pub struct ExtractRequest {
    pub archive: PathBuf,
    /// `None` leaves this to the settings, and the same is true for the next three.
    pub destination: Option<PathBuf>,
    pub layout: Option<Layout>,
    pub same_names: Option<SameNames>,
    pub without_junk: Option<bool>,
    pub selection: Option<Selection>,
    /// The list that this was decided with. What was unpacked for it does not have to be unpacked again. If there is another
    /// archive under the same name by now, see [`ExtractRequest::is_bound`].
    pub seen: Option<Arc<ArchiveInfo>>,
    pub code_page: Option<u32>,
    pub password: Option<String>,
    pub delete: bool,
}

impl ExtractRequest {
    pub fn new(archive: PathBuf, delete: bool) -> ExtractRequest {
        ExtractRequest {
            archive,
            destination: None,
            layout: None,
            same_names: None,
            without_junk: None,
            selection: None,
            seen: None,
            code_page: None,
            password: None,
            delete,
        }
    }

    /// Whether nothing but the archive in `seen` will do: the numbers in `selection` would mean something else in another one,
    /// and nobody has agreed to delete that. Whoever only extracts all of it gets what is there by then.
    fn is_bound(&self) -> bool {
        self.delete || self.selection.is_some()
    }
}

/// What is set for extracting, in the words of the engine.
pub fn extract_options(config: &Config, destination: &Path) -> ExtractOptions {
    ExtractOptions {
        layout: match config.new_folder {
            NewFolder::Smart => Layout::Smart,
            NewFolder::Always => Layout::Folder,
            NewFolder::Never => Layout::Flat,
        },
        unwrap_single: config.unwrap_single,
        conflict: match config.same_names {
            // Without an answer nothing gets lost.
            SameNames::Ask | SameNames::KeepBoth => Conflict::KeepBoth,
            SameNames::Overwrite => Conflict::Overwrite,
            SameNames::OverwriteOlder => Conflict::OverwriteOlder,
            SameNames::Skip => Conflict::Skip,
        },
        without_junk: config.without_junk,
        keep_times: config.keep_times,
        marks: config.marks,
        ..ExtractOptions::smart(destination)
    }
}

pub struct CreateRequest {
    pub sources: Vec<PathBuf>,
    pub options: CreateOptions,
    /// Reads the archive once more. That happens in any case before something is deleted.
    pub verify: bool,
    pub delete_sources: bool,
    /// The folder from the settings, if it could not be reached and nobody has been told yet that the archive goes somewhere else.
    pub away: Option<PathBuf>,
}

/// How far a file has been converted.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConvertTick {
    /// From 0 to 1.
    pub ratio: f32,
    /// The same as a number of whatever is easy to count, such as bytes or microseconds. It only counts as long as `ratio` is 0.
    pub done: u64,
    pub total: u64,
    /// How many seconds of a film or of music are done in one second.
    pub speed: Option<f64>,
}

impl ConvertTick {
    fn fraction(&self) -> f64 {
        let counted = if self.total > 0 { self.done as f64 / self.total as f64 } else { 0.0 };
        if self.ratio > 0.0 { self.ratio as f64 } else { counted }.min(1.0)
    }
}

#[derive(Clone, Debug)]
pub struct ConvertDone {
    pub output: PathBuf,
    pub source_bytes: u64,
    pub output_bytes: u64,
    /// What somebody has to know about the new file although nothing went wrong, such as that it begins a little earlier.
    pub note: Option<String>,
}

/// Does the work for one file, and leaves nothing behind unless it succeeds. It has to stop as soon as the control says so, and whatever
/// it returns as an error then does not matter. While the job is paused, the call that tells how far it is does not return.
pub type ConvertRunner = Arc<dyn Fn(&Control, &mut dyn FnMut(ConvertTick)) -> std::result::Result<ConvertDone, String> + Send + Sync>;

pub struct ConvertRequest {
    /// Is only read. The name of a file in an archive stands behind that of the archive, so there is no such path on the disk.
    pub source: PathBuf,
    /// Of a file in an archive, as far as that knows it. All others are asked themselves.
    pub size: Option<u64>,
    pub display_name: String,
    pub runner: ConvertRunner,
}

impl ConvertRequest {
    fn bytes(&self) -> u64 {
        self.size.unwrap_or_else(|| size_of(&self.source))
    }
}

pub enum Request {
    Extract(ExtractRequest),
    Create(CreateRequest),
    Test(PathBuf),
    Convert(ConvertRequest),
}

impl Request {
    pub fn purpose(&self) -> Purpose {
        match self {
            Request::Extract(_) => Purpose::Extract,
            Request::Create(_) => Purpose::Create,
            Request::Test(_) => Purpose::Test,
            Request::Convert(_) => Purpose::Convert,
        }
    }

    /// What the window calls it.
    fn name(&self) -> String {
        match self {
            Request::Convert(c) => c.display_name.clone(),
            _ => file_name(self.path()),
        }
    }

    fn path(&self) -> &Path {
        match self {
            Request::Extract(e) => &e.archive,
            Request::Create(c) => &c.options.output,
            Request::Test(p) => p,
            Request::Convert(c) => &c.source,
        }
    }

    /// Share of the whole queue, so that one large archive among small ones moves the display accordingly.
    fn weight(&self) -> f64 {
        match self {
            Request::Create(_) => 1.0,
            Request::Convert(c) => c.bytes().max(64 << 10) as f64,
            _ => VolumeSet::find(self.path()).total_size().max(64 << 10) as f64,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Another window is using the same hard disk.
    Waiting,
    Opening,
    Extracting,
    Compressing,
    Checking,
    Deleting,
    Converting,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Question {
    Password { wrong: bool },
    /// Number of files that exist already, and one of them.
    Conflict { count: usize, example: String },
}

pub enum Answer {
    Password { text: String, remember: bool },
    Conflict(Conflict),
}

/// What happened to the archive (or the compressed originals).
#[derive(Clone, Debug, PartialEq)]
pub enum Original {
    Untouched,
    Recycled,
    Erased,
    /// It should have been deleted, but was not, or not all of it. This says so, and why.
    Kept(String),
}

/// `why` ends in the middle of the sentence.
fn kept(why: &str) -> Original {
    Original::Kept(trf!("{why} 원본을 지우지 않았습니다.", "Nothing was deleted because {why}."))
}

/// Something about the whole archive that does not concern a single file.
#[derive(Clone, Debug, PartialEq)]
pub enum Warning {
    /// More files may have been in there than those that are in the list. This says why.
    Damaged(String),
    /// Somebody did not want to wait until the new archive was read back.
    Unchecked,
    /// Reading the new archive back showed errors, or it could not be read. What they are is among the problems.
    Doubtful,
    /// All files were added, but some of them changed while they were being read.
    Changed,
}

#[derive(Clone, Debug)]
pub struct Finished {
    pub output: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub problems: Vec<Problem>,
    /// Some files did not come out or are not in the archive. Those that only changed while they were being read do not count.
    pub had_failures: bool,
    /// Is there whether something should be deleted or not.
    pub warning: Option<Warning>,
    pub original: Original,
    /// First picture in the output, for the viewer.
    pub picture: Option<PathBuf>,
    /// Only for a file that was converted. Its new size is in `bytes` as well.
    pub converted: Option<ConvertDone>,
}

/// What reading the new archive `name` back means: the problems that somebody has to know of, a warning about the whole, and why
/// the originals have to stay.
fn judge(found: std::result::Result<&[Problem], &Error>, name: &str) -> (Vec<Problem>, Option<Warning>, Option<String>) {
    let tell = |path: &str, reason: &str| Problem { path: path.into(), reason: trf!("압축한 뒤 검사해 보니: {reason}", "Check after compressing: {reason}") };
    match found {
        Ok([]) => (Vec::new(), None, None),
        Ok(bad) => {
            let why = tr("만든 압축파일을 다시 읽어 보니 오류가 있어서", "reading the new archive again showed errors");
            (bad.iter().map(|p| tell(&p.path, &p.reason)).collect(), Some(Warning::Doubtful), Some(why.into()))
        }
        Err(Error::Cancelled) => (Vec::new(), Some(Warning::Unchecked), Some(tr("검사를 취소해서", "the check was cancelled").into())),
        Err(e) => (vec![tell(name, &e.to_string())], Some(Warning::Doubtful), Some(tr("만든 압축파일을 검사하지 못해서", "the new archive could not be checked").into())),
    }
}

/// Those of the files that were written to while they were being read that nobody has heard of. Reading the archive back may have found
/// some of them already. `bad` is what it has found, and there everything is called what it is called in the archive.
fn tell_changed(bad: &[Problem], changed: &[Changed]) -> Vec<Problem> {
    let told: HashSet<&str> = bad.iter().map(|problem| problem.path.as_str()).collect();
    changed.iter().filter(|file| !told.contains(file.entry.as_str())).map(|file| file.problem.clone()).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Purpose {
    Extract,
    Create,
    Test,
    Convert,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub purpose: Purpose,
    pub archive: PathBuf,
    pub result: Result<Finished>,
    /// What stays of it although it was given up.
    pub left: Vec<Problem>,
}

impl Report {
    pub fn name(&self) -> String {
        self.archive.file_name().unwrap_or(self.archive.as_os_str()).to_string_lossy().into_owned()
    }

    pub fn is_good(&self) -> bool {
        self.result.as_ref().is_ok_and(|f| f.problems.is_empty() && f.warning.is_none() && !matches!(f.original, Original::Kept(_)))
    }
}

/// The file that is being converted.
#[derive(Clone, Copy, Debug, Default)]
pub struct Encoding {
    /// 0 if nobody knows.
    pub source_bytes: u64,
    /// See [`ConvertTick::speed`].
    pub speed: Option<f64>,
}

#[derive(Clone)]
pub struct State {
    pub name: String,
    pub phase: Phase,
    pub encoding: Encoding,
    /// Counted from zero.
    pub number: usize,
    pub count: usize,
    /// Part of the whole queue that the current step covers.
    share: (f64, f64),
    /// Shared, because a window asks for the state with every frame, and there can be thousands of problems in there.
    pub reports: Arc<Vec<Report>>,
    pub finished: bool,
    pub seconds: f64,
}

pub type Notify = Box<dyn Fn(&Report) + Send>;

/// The archives of the whole queue as they were when it began. Nothing that comes out of one of them may take the place of
/// another one, and a file that has come there in the meantime is not what somebody has chosen.
struct Inputs {
    protected: Protected,
    /// For every request. `None` if nobody can tell.
    ids: Vec<Option<FileId>>,
}

impl Inputs {
    fn of(requests: &[Request]) -> Inputs {
        let mut inputs = Inputs { protected: Protected::default(), ids: Vec::new() };
        for request in requests {
            let id = match request {
                // Nothing is ever replaced or deleted when a file is converted.
                Request::Create(_) | Request::Convert(_) => None,
                Request::Extract(_) | Request::Test(_) => {
                    VolumeSet::find(request.path()).parts.iter().chain([&request.path().to_path_buf()]).for_each(|part| inputs.protected.add(part));
                    Identity::of(request.path()).ok().map(|identity| identity.id)
                }
            };
            inputs.ids.push(id);
        }
        inputs
    }

    fn check(&self, number: usize, path: &Path) -> Result<()> {
        let is_other = self.ids[number].is_some_and(|id| Identity::of(path).is_ok_and(|now| now.id != id));
        if is_other { Err(Error::Other(tr("작업을 시작한 뒤에 다른 파일로 바뀌어서 열지 않았습니다. 확인하고 다시 시도하세요.", "It was replaced by another file after the task had started, so it was not opened. Please check it and try again.").into())) } else { Ok(()) }
    }
}

pub struct Job {
    pub progress: Arc<Progress>,
    state: Mutex<State>,
    pub desk: Desk<Question, Answer>,
    waker: Waker,
    config: Config,
}

impl Job {
    /// Starts working right away. `notify` is called on the worker thread after every request.
    pub fn start(requests: Vec<Request>, config: Config, waker: Waker, notify: Option<Notify>) -> Arc<Job> {
        let name = requests.first().map(Request::name).unwrap_or_default();
        let phase = match requests.first() {
            Some(Request::Create(_)) => Phase::Compressing,
            Some(Request::Convert(_)) => Phase::Converting,
            _ => Phase::Opening,
        };
        let job = Arc::new(Job {
            progress: Arc::default(),
            state: Mutex::new(State {
                name,
                phase,
                encoding: Encoding::default(),
                number: 0,
                count: requests.len(),
                share: (0.0, 0.0),
                reports: Arc::default(),
                finished: false,
                seconds: 0.0,
            }),
            desk: Desk::new(waker),
            waker,
            config,
        });
        let (own, half_done) = (job.clone(), job.clone());
        let unfinished = Unfinished::new(move || half_done.cancel());
        spawn(move || {
            let _unfinished = unfinished;
            let _gentle = own.config.gentle.then(Gentle::new);
            let begun = Instant::now();
            own.work(requests, notify);
            own.change(|s| {
                s.finished = true;
                s.seconds = begun.elapsed().as_secs_f64();
            });
        });
        job
    }

    /// Cheap enough for every frame, however much there is to report.
    pub fn state(&self) -> State {
        lock(&self.state).clone()
    }

    /// 0 to 1 for the whole queue.
    pub fn fraction(&self) -> f64 {
        let (from, to) = lock(&self.state).share;
        from + (to - from) * self.progress.fraction()
    }

    pub fn control(&self) -> &Arc<Control> {
        &self.progress.control
    }

    pub fn cancel(&self) {
        self.control().cancel();
        self.desk.close();
    }

    /// The window asks for the state with every frame and waits for this, so nothing in here may ask a disk for anything.
    fn change(&self, edit: impl FnOnce(&mut State)) {
        #[cfg(test)]
        IS_CHANGING.set(true);
        edit(&mut lock(&self.state));
        #[cfg(test)]
        IS_CHANGING.set(false);
        self.waker.wake();
    }

    fn phase(&self, phase: Phase) {
        self.change(|s| s.phase = phase);
    }

    fn work(&self, requests: Vec<Request>, notify: Option<Notify>) {
        let weights: Vec<f64> = requests.iter().map(Request::weight).collect();
        let total: f64 = weights.iter().sum();
        let mut passed = 0.0;
        let mut passwords = Passwords::default();
        let inputs = Inputs::of(&requests);
        for (number, (request, weight)) in requests.iter().zip(&weights).enumerate() {
            let share = (passed / total, (passed + weight) / total);
            passed += weight;
            self.progress.start(0, 0);
            self.progress.set_current("");
            self.change(|s| {
                s.number = number;
                s.name = request.name();
                s.share = share;
            });
            // A crash in one archive must not leave the window waiting forever.
            let result = catch_unwind(AssertUnwindSafe(|| self.perform(number, request, share, &mut passwords, &inputs)))
                .unwrap_or_else(|_| {
                    let why = match request {
                        Request::Convert(_) => tr("예상하지 못한 오류가 발생했습니다. 원본은 그대로 두었습니다.", "An unexpected error occurred. The original was left as it is."),
                        _ => tr("예상하지 못한 오류가 발생했습니다. 압축파일은 그대로 두었습니다.", "An unexpected error occurred. The archive was left as it is."),
                    };
                    Err(Error::Other(why.into()))
                });
            let cancelled = matches!(result, Err(Error::Cancelled));
            let left = std::mem::take(&mut *lock(&self.progress.left));
            let report = Report { purpose: request.purpose(), archive: request.path().to_path_buf(), result, left };
            if let Some(notify) = &notify {
                notify(&report);
            }
            self.change(|s| Arc::make_mut(&mut s.reports).push(report));
            if cancelled || self.control().is_cancelled() {
                break;
            }
        }
    }

    fn perform(&self, number: usize, request: &Request, share: (f64, f64), passwords: &mut Passwords, inputs: &Inputs) -> Result<Finished> {
        match request {
            Request::Extract(request) => self.extract(request, passwords, inputs, number),
            Request::Create(request) => self.create(request, share),
            Request::Convert(request) => self.convert(request),
            Request::Test(path) => {
                let _turn = self.wait_for_disks(&[path])?;
                inputs.check(number, path)?;
                let archive = self.open(path, None, None, passwords, |i| i.encrypted)?;
                self.phase(Phase::Checking);
                // Only what can be read is counted. The rest is among the problems.
                let Tested { problems, files, bytes } = test_and_count(&archive, &self.progress)?;
                Ok(Finished {
                    output: path.clone(),
                    files,
                    bytes,
                    had_failures: !problems.is_empty(),
                    problems,
                    // That is among the problems already.
                    warning: None,
                    original: Original::Untouched,
                    picture: None,
                    converted: None,
                })
            }
        }
    }

    fn extract(&self, request: &ExtractRequest, passwords: &mut Passwords, inputs: &Inputs, number: usize) -> Result<Finished> {
        let home = request.archive.parent().unwrap_or(Path::new(".")).to_path_buf();
        let destination = request.destination.clone().or_else(|| self.config.extract_to.clone()).unwrap_or(home);
        let _turn = self.wait_for_disks(&[&request.archive, &destination])?;

        self.phase(Phase::Opening);
        inputs.check(number, &request.archive)?;
        let bound = request.seen.as_deref().filter(|_| request.is_bound());
        // Before anybody is asked for the password of another archive.
        if bound.is_some_and(place::was_replaced) {
            return Err(Error::Changed);
        }
        let selected = |info: &ArchiveInfo| match &request.selection {
            Some(s) => info.items.iter().any(|i| i.encrypted && s.indices.contains(&i.index)),
            None => info.encrypted,
        };
        // The same names have to come out of it as in that list.
        let code_page = request.code_page.or(bound.and_then(|seen| seen.code_page));
        // What was unpacked for the list says nothing about the file as it is now, not even if it looks the same from outside. Something may
        // have been added behind the end since then, so whoever wants to delete it has to read it again.
        let seen_before = request.seen.as_ref().filter(|_| !request.delete);
        let archive = match seen_before.and_then(|seen| self.unpacked_before(request, seen)) {
            Some(archive) => archive,
            None => self.open(&request.archive, code_page, request.password.as_deref(), passwords, selected)?,
        };
        if bound.is_some_and(|seen| !place::is_same_archive(seen, &archive.info)) {
            return Err(Error::Changed);
        }
        // What was decided for this archive comes before the settings.
        let config = Config {
            same_names: request.same_names.unwrap_or(self.config.same_names),
            without_junk: request.without_junk.unwrap_or(self.config.without_junk),
            ..self.config.clone()
        };
        let mut options = ExtractOptions { selection: request.selection.clone(), ..extract_options(&config, &destination) };
        options.layout = request.layout.unwrap_or(options.layout);
        options.protected = inputs.protected.clone();
        if config.same_names == SameNames::Ask {
            let check = check_conflicts(&archive.info, &options);
            match check.files.first() {
                // It goes on right away, so nobody has to look for the same files again.
                None => options.known = check.known,
                // Until somebody answers, files can come and go. What counts is what is there after that.
                Some(first) => match self.desk.ask(Question::Conflict { count: check.files.len(), example: file_name(first) }) {
                    Some(Answer::Conflict(choice)) => options.conflict = choice,
                    _ => return Err(Error::Cancelled),
                },
            }
        }
        self.phase(Phase::Extracting);
        let outcome = extract(&archive, &options, &self.progress)?;
        let info = archive.info.clone();
        drop(archive);
        // Existing files that were kept are no problem, because the user asked for exactly that.
        let mut problems = [outcome.failures.as_slice(), &outcome.skipped, &outcome.unsure].concat();

        let original = if !request.delete {
            Original::Untouched
        } else if request.selection.is_some() {
            kept(tr("일부 파일만 풀어서", "only some of the files were extracted"))
        } else if !outcome.failures.is_empty() {
            kept(tr("풀지 못한 파일이 있어서", "some files could not be extracted"))
        } else if outcome.left_out {
            kept(tr("빼고 푼 폴더에 다른 파일이 들어 있어서", "other files are in a folder that was left out"))
        } else if !outcome.is_complete() {
            kept(tr("풀지 않은 파일이 있어서", "some files were not extracted"))
        } else if outcome.files == 0 {
            kept(tr("압축파일이 비어 있어서", "the archive is empty"))
        } else if info.damaged || info.missing_volume.is_some() {
            // Everything that is listed came out, but more may have been in there.
            kept(tr("압축파일이 손상되어 있어서", "the archive is damaged"))
        } else if outcome.has_more {
            // Nobody can say what it is. It may be another archive with more files.
            kept(tr("압축파일 끝에 풀지 않은 데이터가 더 있어서", "more data that was not extracted follows after the end of the archive"))
        } else if info.volumes_unsure {
            kept(tr("분할 파일이 모두 이 압축파일의 것인지 확실하지 않아서", "it is not certain that all volumes belong to this archive"))
        } else {
            // Until the archive is gone, what came out of it has to stay as it is.
            match outcome.hold() {
                Ok(_held) => {
                    let for_good = self.config.delete_for_good;
                    self.delete(for_good, tr("압축을 푸는 동안 압축파일이 바뀌어서", "the archive changed while it was being extracted"), |owner| originals::delete_same(&info.known_volumes(), for_good, owner))
                }
                Err(changed) => {
                    let too_many = outcome.files > 50_000 && changed.len() == 1 && changed[0].path == outcome.output.to_string_lossy();
                    problems.extend(changed);
                    if too_many {
                        kept(tr("푼 파일이 너무 많아 모두 확인할 수 없어서", "there are too many extracted files to check them all"))
                    } else {
                        kept(tr("풀어 놓은 파일이 그동안 바뀌어서", "the extracted files have changed in the meantime"))
                    }
                }
            }
        };
        let picture = first_picture(&outcome.output, outcome.placed.values());
        let defect = info.defects().into_iter().next().or_else(|| outcome.has_more.then(|| info.more_behind()));
        let warning = defect.map(|defect| Warning::Damaged(defect.reason));
        Ok(Finished { output: outcome.output, files: outcome.files, bytes: outcome.bytes, problems, had_failures: !outcome.failures.is_empty(), warning, original, picture, converted: None })
    }

    /// `changed` is the reason if something is not any more what it was when it was read.
    fn delete(&self, for_good: bool, changed: &str, delete: impl FnOnce(Option<isize>) -> Result<()>) -> Original {
        // Whoever cancels before this keeps the originals. Whoever does it later only stops what comes after them.
        let Some(_sealed) = self.control().seal() else { return kept(tr("취소해서", "the task was cancelled")) };
        self.phase(Phase::Deleting);
        match delete(self.waker.owner()) {
            Ok(()) if for_good => Original::Erased,
            Ok(()) => Original::Recycled,
            Err(Error::Cancelled) => kept(tr("삭제를 취소해서", "deleting was cancelled")),
            Err(Error::Changed) => kept(changed),
            Err(e) => Original::Kept(trf!("원본을 다 지우지는 못했습니다. {e}", "Not everything could be deleted. {e}")),
        }
    }

    fn create(&self, request: &CreateRequest, share: (f64, f64)) -> Result<Finished> {
        let sources: Vec<&Path> = request.sources.iter().map(PathBuf::as_path).chain(request.options.output.parent()).collect();
        let _turn = self.wait_for_disks(&sources)?;
        // Reading the finished archive back takes a fraction of the time that compressing took.
        let middle = share.0 + (share.1 - share.0) * if request.verify || request.delete_sources { 0.8 } else { 1.0 };
        self.change(|s| {
            s.phase = Phase::Compressing;
            s.share = (share.0, middle);
        });
        let created = create(&request.sources, &request.options, &self.progress)?;
        self.change(|s| s.name = file_name(&created.output));
        let bytes = created.volumes.iter().filter_map(|v| v.metadata().ok()).map(|m| m.len()).fold(0, u64::saturating_add);

        let had_failures = !created.failures.is_empty();
        let mut problems = created.failures.clone();
        const CHANGED: Text = Text("압축하는 동안 원본이 바뀌어서", "the originals changed while they were being compressed");
        // Why the originals have to stay.
        let mut doubt = if had_failures {
            Some(tr("넣지 못한 파일이 있어서", "some files could not be added").to_string())
        } else if !created.changed.is_empty() {
            // By now, they may look as if nothing had happened.
            Some(CHANGED.get().to_string())
        } else if created.left_out {
            Some(tr("빼고 압축한 파일이 있어서", "some files were left out").to_string())
        } else if request.delete_sources && is_any_within(&created.volumes, &request.sources) {
            // It would be deleted together with them.
            Some(tr("압축파일이 원본 폴더 안에 있어서", "the archive is inside the original folder").to_string())
        } else {
            None
        };
        let mut warning = None;
        // As long as this is there, the archive stays as it was when it was checked.
        let mut held = None;
        let mut untold = tell_changed(&[], &created.changed);
        if request.verify || request.delete_sources && doubt.is_none() {
            self.progress.start(0, 0);
            self.change(|s| {
                s.phase = Phase::Checking;
                s.share = (middle, share.1);
            });
            let found = verify_and_hold(&created, request.options.password.clone(), &self.progress);
            let (bad, about, why) = judge(found.as_ref().map(|(bad, _)| bad.as_slice()), &file_name(&created.output));
            problems.extend(bad);
            warning = about;
            doubt = doubt.or(why);
            if let Ok((bad, _)) = &found {
                untold = tell_changed(bad, &created.changed);
            }
            held = found.ok().filter(|(bad, _)| bad.is_empty()).map(|(_, hold)| hold);
        }
        problems.extend(untold);
        if warning.is_none() && !had_failures && !created.changed.is_empty() {
            warning = Some(Warning::Changed);
        }
        let original = match doubt {
            _ if !request.delete_sources => Original::Untouched,
            Some(why) => kept(&why),
            None => {
                let for_good = self.config.delete_sources_for_good;
                self.delete(for_good, CHANGED.get(), |owner| created.originals.delete(for_good, owner))
            }
        };
        drop(held);
        Ok(Finished { output: created.output, files: created.files, bytes, problems, had_failures, warning, original, picture: None, converted: None })
    }

    /// The processor is what this waits for, not the disk, so it does not take turns with the others. Whatever is set, other programs go
    /// first, because this can take hours. Programs that are started by the runner are as gentle as this one.
    fn convert(&self, request: &ConvertRequest) -> Result<Finished> {
        /// Parts of a file, to count how many are done.
        const WHOLE: u64 = 1_000_000;
        let _gentle = Gentle::new();
        self.progress.start(WHOLE, 0);
        // A network or a cloud may take its time to answer.
        let source_bytes = request.bytes();
        self.change(|s| {
            s.phase = Phase::Converting;
            s.encoding = Encoding { source_bytes, speed: None };
        });
        if !self.control().proceed() {
            return Err(Error::Cancelled);
        }
        let mut tell = |tick: ConvertTick| {
            self.progress.done.store((tick.fraction() * WHOLE as f64) as u64, std::sync::atomic::Ordering::Relaxed);
            // The window looks for itself often enough.
            lock(&self.state).encoding.speed = tick.speed;
            self.control().proceed();
        };
        match (request.runner)(self.control(), &mut tell) {
            // It may have been cancelled a moment too late, and then the new file is there.
            Ok(done) => {
                self.progress.done.store(WHOLE, std::sync::atomic::Ordering::Relaxed);
                Ok(Finished {
                    output: done.output.clone(),
                    files: 1,
                    bytes: done.output_bytes,
                    problems: Vec::new(),
                    had_failures: false,
                    warning: None,
                    original: Original::Untouched,
                    picture: None,
                    converted: Some(done),
                })
            }
            Err(_) if self.control().is_cancelled() => Err(Error::Cancelled),
            Err(reason) => Err(Error::Other(reason)),
        }
    }

    /// A compressed tar had to be unpacked before anybody could see what is in it. As long as its files are certainly the
    /// same ones, that does not have to be done again. `None` if it has to be opened like any other archive.
    fn unpacked_before(&self, request: &ExtractRequest, seen: &Arc<ArchiveInfo>) -> Option<Archive> {
        if !seen.has_unpacked_inner() || seen.encrypted || seen.path != request.archive {
            return None;
        }
        // Stricter than `place::was_replaced`: nobody would notice here that a file is gone or cannot be told apart.
        let is_same = seen.known_volumes().iter().all(|(path, known)| known.is_some_and(|known| Identity::of(path).is_ok_and(|now| now == known)));
        // A volume that was missing may have come in the meantime, and then there is more to extract.
        let has_other_volumes = || VolumeSet::find(&seen.path).parts != seen.volumes;
        if !is_same || !request.is_bound() && has_other_volumes() {
            return None;
        }
        Archive::reopen(seen, request.password.clone(), self.control()).ok()
    }

    /// Opens an archive and makes sure that a needed password is right.
    fn open(
        &self,
        path: &Path,
        code_page: Option<u32>,
        password: Option<&str>,
        passwords: &mut Passwords,
        needs_password: impl Fn(&ArchiveInfo) -> bool,
    ) -> Result<Archive> {
        let progress = self.progress.clone();
        let options = OpenOptions {
            code_page,
            usual_code_page: Some(self.config.code_page).filter(|page| *page != 0),
            control: self.control().clone(),
            on_progress: Some(Arc::new(move |done, total| {
                use std::sync::atomic::Ordering::Relaxed;
                progress.total.store(total.max(1) * 3, Relaxed);
                progress.done.store(done, Relaxed);
            })),
            streaming: true,
            ..Default::default()
        };
        let archive = open_with(path, &options, password, passwords, &needs_password, &mut |wrong| {
            match self.desk.ask(Question::Password { wrong }) {
                Some(Answer::Password { text, remember }) => Some((text, remember)),
                _ => None,
            }
        });
        self.progress.start(0, 0);
        archive
    }

    /// Two jobs on one spinning disk would slow each other down to a crawl, so they take turns.
    fn wait_for_disks(&self, paths: &[&Path]) -> Result<Vec<Turn>> {
        let mut disks: Vec<u32> = places(paths).iter().map(|p| util::disk_info(p)).filter(|d| d.rotational).filter_map(|d| d.number).collect();
        // Always in the same order, so that two jobs cannot wait for each other.
        disks.sort_unstable();
        disks.dedup();
        let mut turns = Vec::new();
        for disk in disks {
            let Some(mut turn) = Turn::new(disk) else { continue };
            if !turn.wait(0) {
                self.phase(Phase::Waiting);
                while !turn.wait(100) {
                    if self.control().is_cancelled() {
                        return Err(Error::Cancelled);
                    }
                }
            }
            turns.push(turn);
        }
        Ok(turns)
    }
}

/// Where to ask for the disk of all these paths. Asking takes a while, and thousands of files in one folder are on one disk.
/// Links may lead to another one, so they are asked themselves.
fn places<'a>(paths: &[&'a Path]) -> HashSet<&'a Path> {
    let place = |path: &'a Path| match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => path.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(path),
        _ => path,
    };
    paths.iter().map(|path| place(path)).collect()
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

#[cfg(test)]
thread_local! {
    /// This thread holds the state that the window waits for.
    static IS_CHANGING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 0 if nobody knows. Asks the disk, which nobody may do while the window waits for the state.
fn size_of(path: &Path) -> u64 {
    #[cfg(test)]
    assert!(!IS_CHANGING.get(), "the window has to wait for the disk");
    path.metadata().map_or(0, |meta| meta.len())
}

/// The names on the way to a file or folder. However the path is written, they are the same: with other letters, as a short
/// name or by way of a link.
fn way(path: &Path) -> Vec<String> {
    // What cannot be opened can at least be compared by its name.
    let full = path.canonicalize().or_else(|_| std::path::absolute(path)).unwrap_or_else(|_| path.to_path_buf());
    let text = full.to_string_lossy().to_lowercase();
    let text = match text.strip_prefix(r"\\?\unc\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_string(),
    };
    text.split(['\\', '/']).filter(|part| !part.is_empty()).map(str::to_string).collect()
}

/// Whether one of the paths is one of these folders or files, or lies somewhere in it. Windows is asked once for each of them.
fn is_any_within(paths: &[PathBuf], folders: &[PathBuf]) -> bool {
    let paths: Vec<_> = paths.iter().map(|path| way(path)).collect();
    folders.iter().any(|folder| {
        let folder = way(folder);
        paths.iter().any(|path| path.starts_with(&folder))
    })
}

/// The picture that someone would look at first, out of the files that were just extracted: those of a folder come before
/// those in the folders below it. The disk does not have to be searched for that.
fn first_picture<'a>(output: &Path, files: impl Iterator<Item = &'a PathBuf>) -> Option<PathBuf> {
    let place = |file: &Path| -> Vec<(bool, Vec<u8>)> {
        let inside = file.strip_prefix(output).unwrap_or(file);
        let count = inside.components().count();
        inside.components().enumerate().map(|(at, part)| (at + 1 < count, dz_engine::names::sort_key(&part.as_os_str().to_string_lossy()))).collect()
    };
    files.filter(|file| kind_of(&file_name(file)) == Kind::Image).min_by_key(|file| place(file)).cloned()
}

/// As long as one of these exists, other programs go first.
struct Gentle;

static GENTLE: Mutex<usize> = Mutex::new(0);

impl Gentle {
    fn new() -> Gentle {
        Gentle::count(|n| n + 1);
        Gentle
    }

    fn count(change: impl FnOnce(usize) -> usize) {
        let mut count = lock(&GENTLE);
        *count = change(*count);
        let class = if *count > 0 { BELOW_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
        let _ = unsafe { SetPriorityClass(GetCurrentProcess(), class) };
    }
}

impl Drop for Gentle {
    fn drop(&mut self) {
        Gentle::count(|n| n - 1);
    }
}

/// Right to use a hard disk, shared by all DobongZip processes.
struct Turn {
    mutex: HANDLE,
    owned: bool,
}

impl Turn {
    fn new(disk: u32) -> Option<Turn> {
        let name = HSTRING::from(format!("Local\\DobongZip-disk-{disk}"));
        let mutex = unsafe { CreateMutexW(None, false, &name) }.ok()?;
        Some(Turn { mutex, owned: false })
    }

    fn wait(&mut self, milliseconds: u32) -> bool {
        // "Abandoned" means that the other process crashed; the disk is free then as well.
        self.owned = matches!(unsafe { WaitForSingleObject(self.mutex, milliseconds) }, WAIT_OBJECT_0 | WAIT_ABANDONED);
        self.owned
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        unsafe {
            if self.owned {
                let _ = ReleaseMutex(self.mutex);
            }
            let _ = CloseHandle(self.mutex);
        }
    }
}

// Without a window there is nobody to wake, which only debug builds allow for.
#[cfg(all(test, debug_assertions))]
pub mod tests {
    use super::*;
    use dz_engine::create::{test, Kind as Format};
    use std::fs;

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Folder {
            let root = std::env::temp_dir().join(format!("dz-job-{}", util::unique_id()));
            fs::create_dir_all(&root).unwrap();
            Folder(root)
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.0.join(name)).unwrap_or_default()
        }

        fn names(&self, folder: &str) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.0.join(folder)).unwrap().map(|e| file_name(&e.unwrap().path())).collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn first_report(job: &Job) -> Report {
        job.state().reports[0].clone()
    }

    /// Does the work, giving this answer to every question.
    fn run(request: Request, config: &Config, answer: Option<Conflict>) -> (Finished, usize) {
        let job = Job::start(vec![request], config.clone(), Waker::none(), None);
        let mut questions = 0;
        while !job.state().finished {
            if job.desk.question().is_some() {
                questions += 1;
                job.desk.reply(Answer::Conflict(answer.unwrap()));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        (first_report(&job).result.unwrap(), questions)
    }

    #[test]
    fn nothing_is_different_at_first() {
        let (options, usual) = (extract_options(&Config::default(), Path::new("a")), ExtractOptions::smart(Path::new("a")));
        assert_eq!(format!("{options:?}"), format!("{usual:?}"));
    }

    #[test]
    fn originals_stay_when_the_archive_does_not_hold_all_of_them() {
        let dir = Folder::new();
        dir.write("일/a.txt", "a");
        dir.write("일/b.tmp", "b");
        let config = Config { delete_sources_for_good: true, ..Config::default() };
        let create = |name: &str, leave_out: &[&str]| {
            let leave_out = leave_out.iter().map(|n| n.to_string()).collect();
            let options = CreateOptions { leave_out, ..CreateOptions::new(dir.0.join(name), Format::Zip) };
            run(Request::Create(CreateRequest { sources: vec![dir.0.join("일")], options, verify: true, delete_sources: true, away: None }), &config, None).0
        };
        let first = create("a.zip", &["*.tmp"]);
        assert!(matches!(first.original, Original::Kept(_)) && first.problems.is_empty(), "{first:?}");
        assert_eq!((first.files, dir.names("일").len()), (1, 2));
        // Nobody misses these.
        let second = create("b.zip", &["Thumbs.db"]);
        assert_eq!((second.files, &second.original), (2, &Original::Erased));
        assert_eq!(dir.names("."), ["a.zip", "b.zip"]);
    }

    #[test]
    fn a_new_archive_is_not_deleted_with_its_originals() {
        let dir = Folder::new();
        let config = Config { delete_sources_for_good: true, ..Config::default() };
        let create = |output: &str, volume_size| {
            let options = CreateOptions { volume_size, ..CreateOptions::new(dir.0.join(output), Format::Zip) };
            // The folder may be written differently.
            let sources = vec![dir.0.join("Album")];
            run(Request::Create(CreateRequest { sources, options, verify: false, delete_sources: true, away: None }), &config, None).0
        };
        dir.write("album/a.txt", "a");
        dir.write("album/sub/b.txt", "b");
        for (output, volume_size) in [("album/album.zip", None), ("ALBUM/sub/x.zip", None), ("album/parts.zip", Some(100))] {
            let done = create(output, volume_size);
            assert!(matches!(&done.original, Original::Kept(why) if why.contains("원본 폴더 안")), "{done:?}");
            assert!(done.problems.is_empty() && done.output.exists(), "{done:?}");
            assert_eq!((dir.read("album/a.txt"), dir.read("album/sub/b.txt")), ("a".into(), "b".into()));
        }
        // Next to the folder is fine, even with a similar name.
        let done = create("album.zip", None);
        assert_eq!((&done.original, dir.names(".")), (&Original::Erased, vec!["album.zip".to_string()]));
    }

    #[test]
    fn paths_are_compared_like_windows_does() {
        let dir = Folder::new();
        let is_within = |path: &Path, folder: &Path| is_any_within(&[path.to_path_buf()], &[folder.to_path_buf()]);
        let file = dir.write("Album/Sub/a.txt", "a");
        let album = dir.0.join("album");
        let verbatim = PathBuf::from(format!(r"\\?\{}", album.display()));
        for folder in [&album, &verbatim, &album.join("sub"), &album.join("sub").join("..").join("SUB"), &file] {
            assert!(is_within(&file, folder), "{}", folder.display());
        }
        dir.write("Album 2/a.txt", "a");
        for other in ["Album 2", "Alb", "Album/Sub/a", "Album/a.txt"] {
            assert!(!is_within(&file, &dir.0.join(other)), "{other}");
        }
        assert!(!is_within(&album, &file));
        // Nothing of this exists.
        assert!(is_within(Path::new(r"\\?\Q:\A\b.zip"), Path::new(r"q:\a\")) && !is_within(Path::new(r"Q:\ab.zip"), Path::new(r"Q:\a")));
    }

    #[test]
    fn an_archive_stays_when_only_a_part_was_extracted() {
        let dir = Folder::new();
        let sources = vec![dir.write("a.txt", "a"), dir.write("b.txt", "b")];
        let archive = dir.0.join("c.zip");
        let options = CreateOptions::new(archive.clone(), Format::Zip);
        run(Request::Create(CreateRequest { sources, options, verify: false, delete_sources: false, away: None }), &Config::default(), None);
        let config = Config { delete_for_good: true, ..Config::default() };
        let extract = |selection| {
            let request = ExtractRequest { selection, destination: Some(dir.0.join("out")), ..ExtractRequest::new(archive.clone(), true) };
            run(Request::Extract(request), &config, None).0
        };
        let part = extract(Some(Selection { indices: [0].into(), base: String::new() }));
        assert_eq!((part.files, part.problems.len()), (1, 0));
        assert!(matches!(&part.original, Original::Kept(why) if why.contains("일부")) && archive.exists(), "{part:?}");
        let whole = extract(None);
        assert_eq!((whole.files, whole.original, archive.exists()), (2, Original::Erased, false));
    }

    /// The numbers of a selection only mean something in the archive that they were chosen in.
    #[test]
    fn a_selection_is_not_used_on_another_archive() {
        let dir = Folder::new();
        let path = pack(&dir, &[dir.write("in/a.txt", "a"), dir.write("in/b.txt", "b")], "x.zip");
        let seen = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
        let extract = |selection: Option<Selection>, delete: bool| {
            let destination = Some(dir.0.join("out"));
            let request = ExtractRequest { selection, seen: Some(seen.clone()), destination, ..ExtractRequest::new(path.clone(), delete) };
            let config = Config { delete_for_good: true, ..Config::default() };
            let job = Job::start(vec![Request::Extract(request)], config, Waker::none(), None);
            while !job.state().finished {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            first_report(&job).result
        };
        let second = || Some(Selection { indices: [1].into(), base: String::new() });
        assert_eq!(extract(second(), false).unwrap().files, 1);
        fs::remove_dir_all(dir.0.join("out")).unwrap();
        // Another program saved another one under the same name.
        let other = pack(&dir, &[dir.write("in/c.txt", "c"), dir.write("in/d.txt", "d")], "y.zip");
        fs::rename(other, &path).unwrap();
        for (selection, delete) in [(second(), false), (None, true)] {
            let result = extract(selection, delete);
            assert!(matches!(result, Err(Error::Changed)), "{result:?}");
            assert!(!dir.0.join("out").exists() && path.exists());
        }
    }

    /// "a.tar.gz" without anything being really compressed.
    fn gzip(data: &[u8]) -> Vec<u8> {
        let crc = data.iter().fold(!0u32, |crc, byte| (0..8).fold(crc ^ *byte as u32, |crc, _| crc >> 1 ^ if crc & 1 != 0 { 0xEDB8_8320 } else { 0 }));
        let mut packed = vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];
        let mut parts = data.chunks(0xFFFF).peekable();
        while let Some(part) = parts.next() {
            packed.push(parts.peek().is_none() as u8);
            packed.extend((part.len() as u16).to_le_bytes());
            packed.extend((!(part.len() as u16)).to_le_bytes());
            packed.extend(part);
        }
        packed.extend((!crc).to_le_bytes());
        packed.extend((data.len() as u32).to_le_bytes());
        packed
    }

    #[test]
    fn a_compressed_tar_is_unpacked_only_once() {
        let dir = Folder::new();
        let tar = |text: &str| gzip(&[tar_entry("a.txt", b'0', "", text.as_bytes()), tar_entry("in/b.txt", b'0', "", b"b"), vec![0; 1024]].concat());
        let path = dir.0.join("x.tar.gz");
        fs::write(&path, tar("first")).unwrap();
        let look = |path: &Path| Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
        let seen = look(&path);
        assert!(seen.has_unpacked_inner());
        let idle = Job::start(Vec::new(), Config::default(), Waker::none(), None);
        let request = |delete| ExtractRequest { seen: Some(seen.clone()), destination: Some(dir.0.join("out")), ..ExtractRequest::new(path.clone(), delete) };
        let reused = |seen: &Arc<ArchiveInfo>, path: &Path| idle.unpacked_before(&ExtractRequest::new(path.to_path_buf(), false), seen).map(|archive| archive.info.clone());
        assert!(reused(&seen, &path).is_some_and(|info| Arc::ptr_eq(&info, &seen)));
        // Others are opened as always, and so is this one under another name.
        let zip = pack(&dir, &[dir.write("in/a.txt", "a")], "x.zip");
        assert!(reused(&look(&zip), &zip).is_none() && reused(&seen, &zip).is_none());

        let config = Config { delete_for_good: true, ..Config::default() };
        let (done, _) = run(Request::Extract(request(false)), &config, None);
        assert_eq!((done.files, done.problems.len(), done.original, path.exists()), (2, 0, Original::Untouched, true));
        assert_eq!(dir.read("out/x/a.txt"), "first");
        fs::remove_dir_all(dir.0.join("out")).unwrap();

        // Another one under the same name is neither extracted nor deleted, and nothing comes out of one that is gone.
        let kept = dir.0.join("kept.tar.gz");
        fs::rename(&path, &kept).unwrap();
        assert!(reused(&seen, &path).is_none());
        fs::write(&path, tar("other")).unwrap();
        assert!(reused(&seen, &path).is_none());
        let job = Job::start(vec![Request::Extract(request(true))], config.clone(), Waker::none(), None);
        while !job.state().finished {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(matches!(first_report(&job).result, Err(Error::Changed)) && path.exists() && !dir.0.join("out").exists());

        // The right one goes after it was extracted.
        fs::remove_file(&path).unwrap();
        fs::rename(&kept, &path).unwrap();
        let (done, _) = run(Request::Extract(request(true)), &config, None);
        assert_eq!((done.files, done.original, path.exists()), (2, Original::Erased, false));
    }

    /// Extracting all of an archive that is being looked at.
    #[test]
    fn what_was_unpacked_for_the_list_is_extracted_unless_there_is_something_new() {
        let dir = Folder::new();
        let tar = |text: &str| gzip(&[tar_entry("a.txt", b'0', "", text.as_bytes()), vec![0; 1024]].concat());
        let look = |path: &Path| Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
        let extract = |seen: &Arc<ArchiveInfo>, selection: Option<Selection>, delete: bool| {
            let _ = fs::remove_dir_all(dir.0.join("out"));
            let request = ExtractRequest { selection, seen: Some(seen.clone()), destination: Some(dir.0.join("out")), ..ExtractRequest::new(seen.path.clone(), delete) };
            let job = Job::start(vec![Request::Extract(request)], Config { delete_for_good: true, ..Config::default() }, Waker::none(), None);
            while !job.state().finished {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            first_report(&job).result
        };
        let path = dir.0.join("x.tar.gz");
        fs::write(&path, tar("first")).unwrap();
        let seen = look(&path);

        // Nobody can see from outside that something else is in there now, so the old text can only come from memory.
        let time = path.metadata().unwrap().modified().unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::os::windows::fs::FileExt::seek_write(&file, &tar("other"), 0).unwrap();
        file.set_modified(time).unwrap();
        drop(file);
        assert_eq!((extract(&seen, None, false).unwrap().files, dir.read("out/x/a.txt").as_str()), (1, "first"));

        // Another one under the same name is as good, but only for whoever wants all of it and keeps it.
        let new = dir.0.join("new");
        fs::write(&new, tar("something new")).unwrap();
        fs::rename(&new, &path).unwrap();
        let done = extract(&seen, None, false).unwrap();
        assert_eq!((done.files, done.original, dir.read("out/x/a.txt").as_str()), (1, Original::Untouched, "something new"));
        for (selection, delete) in [(None, true), (Some(Selection { indices: [0].into(), base: String::new() }), false)] {
            let result = extract(&seen, selection, delete);
            assert!(matches!(result, Err(Error::Changed)), "{result:?}");
            assert!(path.exists() && !dir.0.join("out").exists());
        }

        // The rest of a split one has come after somebody looked at it.
        let whole = tar(&"text ".repeat(1000));
        let (first, second) = (dir.0.join("y.tar.gz.001"), dir.0.join("y.tar.gz.002"));
        fs::write(&first, &whole).unwrap();
        let seen = look(&first);
        let idle = Job::start(Vec::new(), Config::default(), Waker::none(), None);
        let reused = |delete| idle.unpacked_before(&ExtractRequest::new(first.clone(), delete), &seen).is_some();
        assert!(seen.has_unpacked_inner() && reused(false) && reused(true));
        fs::write(&second, "x").unwrap();
        assert!(!reused(false) && reused(true));
    }

    #[test]
    fn the_first_picture_is_the_one_that_someone_would_see_first() {
        let first = |output: &str, files: &[&str]| {
            let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            first_picture(Path::new(output), files.iter()).map(|found| found.to_string_lossy().into_owned())
        };
        // Files before folders, and numbers in their order.
        assert_eq!(first(r"C:\o", &[r"C:\o\a\1.jpg", r"C:\o\10.jpg", r"C:\o\2.jpg", r"C:\o\1.txt"]).as_deref(), Some(r"C:\o\2.jpg"));
        assert_eq!(first(r"C:\o", &[r"C:\o\b\1.jpg", r"C:\o\a\c\1.jpg", r"C:\o\a\d\0.jpg"]).as_deref(), Some(r"C:\o\a\c\1.jpg"));
        assert_eq!(first(r"C:\o\1.png", &[r"C:\o\1.png"]).as_deref(), Some(r"C:\o\1.png"));
        assert_eq!(first(r"C:\o", &[r"C:\o\1.txt"]), None);
    }

    #[test]
    fn a_disk_is_asked_for_once() {
        let dir = Folder::new();
        let files: Vec<PathBuf> = (0..50).map(|n| dir.write(&format!("in/{n}.txt"), "x")).collect();
        let (folder, missing) = (dir.0.join("in"), dir.0.join("nowhere/x"));
        let mut paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        assert_eq!(places(&paths), [folder.as_path()].into());
        paths.extend([folder.as_path(), missing.as_path(), dir.0.as_path()]);
        assert_eq!(places(&paths), [folder.as_path(), &missing, &dir.0].into());
        assert_eq!(places(&[Path::new("nowhere.txt")]), [Path::new("nowhere.txt")].into());
    }

    /// One file or link in a tar, with 512 bytes for the header and as many as needed for the contents.
    pub fn tar_entry(name: &str, kind: u8, target: &str, data: &[u8]) -> Vec<u8> {
        let mut block = vec![0u8; 512];
        let mut put = |at: usize, text: &[u8]| block[at..at + text.len()].copy_from_slice(text);
        put(0, name.as_bytes());
        put(100, b"0000644\0");
        put(124, format!("{:011o}\0", data.len()).as_bytes());
        put(136, b"00000000000\0");
        put(148, b"        ");
        put(156, &[kind]);
        put(157, target.as_bytes());
        put(257, b"ustar\x0000");
        let sum: u32 = block.iter().map(|b| *b as u32).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        block.extend(data);
        block.resize(block.len().next_multiple_of(512), 0);
        block
    }

    /// All that can still be seen in it comes out without any problem, and yet it is not everything.
    #[test]
    fn a_damaged_archive_is_never_deleted() {
        let dir = Folder::new();
        let whole = [tar_entry("a.txt", b'0', "", b"a"), tar_entry("b.txt", b'0', "", b"b"), vec![0; 1024]].concat();
        let config = Config { delete_for_good: true, ..Config::default() };
        let extract = |name: &str, data: &[u8]| {
            let archive = dir.0.join(name);
            fs::write(&archive, data).unwrap();
            let request = ExtractRequest { destination: Some(dir.0.join("out")), ..ExtractRequest::new(archive.clone(), true) };
            (run(Request::Extract(request), &config, None).0, archive.exists())
        };
        // The first file is complete. Of the second there is only half a header.
        let (cut, exists) = extract("cut.tar", &whole[..1024 + 256]);
        assert_eq!((cut.files, cut.problems.len(), exists), (1, 0, true), "{cut:?}");
        assert!(matches!(&cut.original, Original::Kept(why) if why.contains("손상")), "{cut:?}");
        // The warning does not depend on whether it should be deleted.
        let keep = |name: &str, data: &[u8]| {
            fs::write(dir.0.join(name), data).unwrap();
            run(Request::Extract(ExtractRequest { destination: Some(dir.0.join("out")), ..ExtractRequest::new(dir.0.join(name), false) }), &config, None).0
        };
        let damaged = keep("cut.tar", &whole[..1024 + 256]);
        assert!(matches!(&damaged.warning, Some(Warning::Damaged(why)) if why.contains("손상")) && damaged.warning == cut.warning, "{damaged:?}");
        assert_eq!((damaged.files, damaged.original), (1, Original::Untouched));
        assert_eq!(keep("whole.tar", &whole).warning, None);
        let (good, exists) = extract("good.tar", &whole);
        assert_eq!((good.files, good.original, exists), (2, Original::Erased, false));
    }

    /// Puts this into a file from this place on, and nobody can see that from outside.
    fn change_secretly(path: &Path, at: usize, data: &[u8]) {
        let before = Identity::of(path).unwrap();
        let time = path.metadata().unwrap().modified().unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        assert_eq!(std::os::windows::fs::FileExt::seek_write(&file, data, at as u64).unwrap(), data.len());
        file.set_modified(time).unwrap();
        drop(file);
        assert_eq!(Identity::of(path).unwrap(), before);
    }

    /// Since somebody has looked at the list, something can have come behind the end of the archive.
    #[test]
    fn what_was_seen_before_says_nothing_about_deleting() {
        let dir = Folder::new();
        let (large, config) = (vec![b'a'; 5 << 20], Config { delete_for_good: true, ..Config::default() });
        let path = dir.0.join("x.tar.gz");
        let extract = |seen: &Arc<ArchiveInfo>, delete: bool| {
            let _ = fs::remove_dir_all(dir.0.join("out"));
            let request = ExtractRequest { seen: Some(seen.clone()), destination: Some(dir.0.join("out")), ..ExtractRequest::new(path.clone(), delete) };
            run(Request::Extract(request), &config, None).0
        };
        // A small one stays in memory while it is extracted, and a large one does not.
        for data in [&large[..100], &large] {
            let whole = [tar_entry("a", b'0', "", data), vec![0; 1024]].concat();
            let (one, two) = (gzip(&whole), gzip(&[tar_entry("b", b'0', "", b"b"), vec![0; 1024]].concat()));
            let parts = [gzip(&whole[..1000]), gzip(&whole[1000..])].concat();
            fs::write(&path, [&one[..], &vec![0; two.len()]].concat()).unwrap();
            let seen = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
            assert!(seen.has_unpacked_inner() && !seen.has_more);
            change_secretly(&path, one.len(), &two);
            let packed = fs::read(&path).unwrap();
            let done = extract(&seen, true);
            assert!(matches!(&done.original, Original::Kept(why) if why.contains("데이터가 더")), "{done:?}");
            assert!(matches!(&done.warning, Some(Warning::Damaged(why)) if why.contains("데이터가 더")), "{done:?}");
            assert_eq!((done.files, done.problems.len(), dir.names("out/x")), (1, 0, vec!["a".to_string()]), "{done:?}");
            assert!(fs::read(&path).unwrap() == packed && fs::read(dir.0.join("out/x/a")).unwrap() == *data);
            // Whoever keeps it does not have to wait for all of that again.
            assert_eq!(extract(&seen, false).original, Original::Untouched);

            // The same for something else in the list. The numbers would mean something else then.
            let other = gzip(&[tar_entry("c", b'0', "", data), vec![0; 1024]].concat());
            assert_eq!(other.len(), one.len());
            change_secretly(&path, 0, &other);
            let request = ExtractRequest { seen: Some(seen.clone()), destination: Some(dir.0.join("out")), ..ExtractRequest::new(path.clone(), true) };
            let job = Job::start(vec![Request::Extract(request)], config.clone(), Waker::none(), None);
            while !job.state().finished {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(matches!(first_report(&job).result, Err(Error::Changed)) && path.exists());

            // Nothing has happened to these.
            for good in [[&one[..], &[0; 512]].concat(), parts] {
                fs::write(&path, good).unwrap();
                let seen = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
                let done = extract(&seen, true);
                assert_eq!((done.files, &done.original, &done.warning, path.exists()), (1, &Original::Erased, &None, false), "{done:?}");
                assert!(fs::read(dir.0.join("out/x/a")).unwrap() == *data);
            }
        }
    }

    /// Nobody knows what follows a compressed file before it has been decompressed.
    #[test]
    fn a_single_file_with_something_behind_its_end_is_never_deleted() {
        let dir = Folder::new();
        let config = Config { delete_for_good: true, ..Config::default() };
        let (one, path) = (gzip(b"abc"), dir.0.join("one.gz"));
        let cases: [(&str, Vec<u8>, bool); 5] = [
            ("nothing", one.clone(), false),
            ("garbage", [&one[..], b"garbage"].concat(), true),
            ("zeros", [&one[..], &[0; 512]].concat(), false),
            ("a header that is cut off", [&one[..], &one[..7]].concat(), true),
            ("another part", [gzip(b"a"), gzip(b"bc")].concat(), false),
        ];
        for (what, packed, has_more) in cases {
            for was_seen in [false, true] {
                fs::write(&path, &packed).unwrap();
                let tested = run(Request::Test(path.clone()), &config, None).0;
                assert_eq!((tested.problems.len(), tested.had_failures, tested.files, tested.bytes), (has_more as usize, has_more, 1, 3), "{what}: {tested:?}");
                let seen = was_seen.then(|| Archive::open(&path, &OpenOptions::default()).unwrap().info.clone());
                let request = ExtractRequest { seen, destination: Some(dir.0.join("out")), ..ExtractRequest::new(path.clone(), true) };
                let done = run(Request::Extract(request), &config, None).0;
                assert_eq!((done.files, done.bytes, done.problems.len(), done.had_failures), (1, 3, 0, false), "{what}: {done:?}");
                assert_eq!((fs::read(&done.output).unwrap(), dir.names("out").len()), (b"abc".to_vec(), 1), "{what}: {done:?}");
                assert_eq!(done.warning.is_some(), has_more, "{what}: {done:?}");
                if has_more {
                    assert!(matches!(&done.original, Original::Kept(why) if why.contains("데이터가 더")), "{what}: {done:?}");
                    assert_eq!(fs::read(&path).unwrap(), packed, "{what}");
                } else {
                    assert_eq!((&done.original, path.exists()), (&Original::Erased, false), "{what}: {done:?}");
                }
                fs::remove_dir_all(dir.0.join("out")).unwrap();
            }
        }
    }

    /// Another archive can follow the one that everybody sees. Whether it was looked at before or not, it does not go away with that.
    #[test]
    fn an_archive_with_something_behind_its_end_is_never_deleted() {
        let dir = Folder::new();
        let (large, small) = (vec![b'b'; 5 << 20], vec![b'a'; 2 << 20]);
        let tar = |files: &[(&str, &[u8])]| {
            let entries: Vec<u8> = files.iter().flat_map(|(name, data)| tar_entry(name, b'0', "", data)).collect();
            [entries, vec![0; 1024]].concat()
        };
        let whole = tar(&[("b", &large), ("a", &small)]);
        let (start, rest) = whole.split_at(512 + large.len());
        let one = gzip(&whole);
        let cases: [(&str, Vec<u8>, &[&str], bool); 6] = [
            ("two tars", [gzip(&tar(&[("b", &large)])), gzip(&tar(&[("a", &small)]))].concat(), &["b"], true),
            ("one tar in two parts", [gzip(start), gzip(rest)].concat(), &["a", "b"], false),
            ("garbage behind it", [&one[..], b"garbage"].concat(), &["a", "b"], true),
            ("a header that is cut off", [&one[..], &one[..7]].concat(), &["a", "b"], true),
            ("zeros behind it", [&one[..], &[0; 5000]].concat(), &["a", "b"], false),
            ("nothing behind it", one.clone(), &["a", "b"], false),
        ];
        let config = Config { delete_for_good: true, ..Config::default() };
        let path = dir.0.join("x.tar.gz");
        for (what, data, names, has_more) in cases {
            for was_seen in [false, true] {
                let what = format!("{what}, seen before: {was_seen}");
                fs::write(&path, &data).unwrap();
                let tested = run(Request::Test(path.clone()), &config, None).0;
                assert_eq!((tested.had_failures, tested.problems.len(), tested.files), (has_more, has_more as usize, names.len() as u64), "{what}: {tested:?}");
                let seen = was_seen.then(|| Archive::open(&path, &OpenOptions::default()).unwrap().info.clone());
                assert!(seen.as_ref().is_none_or(|seen| seen.has_unpacked_inner()));
                let request = ExtractRequest { seen, destination: Some(dir.0.join("out")), ..ExtractRequest::new(path.clone(), true) };
                let done = run(Request::Extract(request), &config, None).0;
                assert_eq!((done.files, done.problems.len(), dir.names("out/x").as_slice()), (names.len() as u64, 0, names.iter().map(|name| name.to_string()).collect::<Vec<_>>().as_slice()), "{what}: {done:?}");
                assert!(fs::read(dir.0.join("out/x/b")).unwrap() == large && (names.len() < 2 || fs::read(dir.0.join("out/x/a")).unwrap() == small), "{what}");
                assert_eq!((path.exists(), done.warning.is_some()), (has_more, has_more), "{what}: {done:?}");
                match &done.original {
                    Original::Kept(why) => assert!(has_more && why.contains("데이터가 더"), "{what}: {why}"),
                    original => assert!(!has_more && *original == Original::Erased, "{what}: {original:?}"),
                }
                fs::remove_dir_all(dir.0.join("out")).unwrap();
            }
        }
    }

    /// Only existing files are left out on purpose. Links that lead nowhere are a problem, whatever is set.
    #[test]
    fn broken_links_are_reported_even_when_existing_files_are_skipped() {
        let dir = Folder::new();
        let tar = |name: &str, link: &str| {
            let path = dir.0.join(name);
            let data = [tar_entry("a.txt", b'0', "", b"new"), tar_entry("link.txt", b'2', link, b""), vec![0; 1024]].concat();
            fs::write(&path, data).unwrap();
            path
        };
        dir.write("out/a.txt", "old");
        let config = Config { new_folder: NewFolder::Never, delete_for_good: true, ..Config::default() };
        for same_names in [SameNames::Skip, SameNames::OverwriteOlder] {
            let request = ExtractRequest {
                destination: Some(dir.0.join("out")),
                same_names: Some(same_names),
                ..ExtractRequest::new(tar("broken.tar", "nowhere.txt"), true)
            };
            let done = run(Request::Extract(request), &config, None).0;
            assert_eq!(done.problems.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["link.txt"], "{done:?}");
            assert!(matches!(done.original, Original::Kept(_)), "{done:?}");
            assert_eq!((dir.names("out"), dir.read("out/a.txt")), (vec!["a.txt".to_string()], "old".into()));
        }
    }

    #[test]
    fn settings_decide_how_archives_are_extracted() {
        let dir = Folder::new();
        let sources = vec![dir.write("일/a.txt", "new"), dir.write("일/b.txt", "b"), dir.write("일/Thumbs.db", "x")];
        let archive = dir.0.join("일.zip");
        let options = CreateOptions::new(archive.clone(), Format::Zip);
        run(Request::Create(CreateRequest { sources, options, verify: false, delete_sources: false, away: None }), &Config::default(), None);
        dir.write("모음/a.txt", "old");

        let config = Config {
            extract_to: Some(dir.0.join("모음")),
            new_folder: NewFolder::Never,
            same_names: SameNames::Skip,
            without_junk: true,
            gentle: true,
            ..Config::default()
        };
        let extract = |same_names, config: &Config, answer| {
            run(Request::Extract(ExtractRequest { same_names, ..ExtractRequest::new(archive.clone(), true) }), config, answer)
        };
        let (skipped, questions) = extract(None, &config, None);
        // The archive stays, because it holds something that is nowhere else.
        assert!(matches!(skipped.original, Original::Kept(_)) && skipped.problems.is_empty(), "{skipped:?}");
        assert_eq!((questions, dir.names("모음"), dir.read("모음/a.txt")), (0, vec!["a.txt".into(), "b.txt".into()], "old".into()));

        // What was decided for this archive counts more than what is usual.
        let keep = Config { delete_for_good: true, ..config };
        let (both, questions) = extract(Some(SameNames::Ask), &keep, Some(Conflict::KeepBoth));
        assert_eq!((questions, both.original, both.files), (1, Original::Erased, 2));
        assert_eq!(dir.names("모음"), ["a (2).txt", "a.txt", "b (2).txt", "b.txt"]);
        assert_eq!((dir.read("모음/a (2).txt"), archive.exists()), ("new".into(), false));
    }

    #[test]
    fn review_guard_flat_overwrite_keeps_its_own_input() {
        let dir = Folder::new();
        let pack = |source: PathBuf, name: &str| {
            let options = CreateOptions::new(dir.0.join(name), Format::Zip);
            create(&[source], &options, &Arc::default()).unwrap().output
        };
        let inner = pack(dir.write("in/note.txt", "abc"), "in/album.zip");
        let outer = pack(inner.clone(), "album.zip");
        let before = fs::read(&outer).unwrap();
        let cfg = Config { same_names: SameNames::Overwrite, ..Config::default() };
        let req = ExtractRequest { layout: Some(Layout::Flat), ..ExtractRequest::new(outer.clone(), false) };
        let (done, _) = run(Request::Extract(req), &cfg, None);
        assert!(done.problems.is_empty());
        assert_ne!(done.output, outer);
        assert_eq!(fs::read(outer).unwrap(), before);
        assert_eq!(fs::read(done.output).unwrap(), fs::read(inner).unwrap());
    }

    /// Does all of them one after the other. `meanwhile` happens while the question about names that exist is open.
    fn run_all(requests: Vec<Request>, config: &Config, meanwhile: &dyn Fn()) -> Vec<Finished> {
        let job = Job::start(requests, config.clone(), Waker::none(), None);
        while !job.state().finished {
            if job.desk.question().is_some() {
                meanwhile();
                job.desk.reply(Answer::Conflict(Conflict::Overwrite));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        job.state().reports.iter().map(|report| report.result.clone().unwrap()).collect()
    }

    fn pack(dir: &Folder, sources: &[PathBuf], name: &str) -> PathBuf {
        create(sources, &CreateOptions::new(dir.0.join(name), Format::Zip), &Arc::default()).unwrap().output
    }

    #[test]
    fn an_archive_does_not_overwrite_the_ones_after_it() {
        let dir = Folder::new();
        let second = pack(&dir, &[dir.write("in/second.txt", "second")], "second.zip");
        // Another name for the third one.
        let third = pack(&dir, &[dir.write("in/third.txt", "third")], "third.zip");
        fs::hard_link(&third, dir.0.join("또 다른 이름.zip")).unwrap();
        let first = pack(&dir, &[dir.write("in/second.zip", "x"), dir.write("in/또 다른 이름.zip", "y")], "first.zip");
        let before = [&second, &third].map(|path| fs::read(path).unwrap());
        let config = Config { same_names: SameNames::Overwrite, delete_for_good: true, ..Config::default() };
        let extract = |path: &PathBuf| Request::Extract(ExtractRequest { layout: Some(Layout::Flat), ..ExtractRequest::new(path.clone(), false) });
        let done = run_all(vec![extract(&first), extract(&second), extract(&third)], &config, &|| ());
        assert!(done.iter().all(|d| d.problems.is_empty()), "{done:?}");
        assert_eq!([&second, &third].map(|path| fs::read(path).unwrap()), before);
        assert_eq!((dir.read("second.txt"), dir.read("third.txt")), ("second".into(), "third".into()));
        assert_eq!((dir.read("second (2).zip"), dir.read("또 다른 이름 (2).zip")), ("x".into(), "y".into()));
    }

    /// There is a lot of time for that while a question is waiting for its answer.
    #[test]
    fn a_file_that_came_in_place_of_the_archive_stays() {
        let dir = Folder::new();
        let archive = pack(&dir, &[dir.write("in/a.txt", "new")], "x.zip");
        dir.write("a.txt", "old");
        let config = Config { same_names: SameNames::Ask, delete_for_good: true, ..Config::default() };
        let request = || Request::Extract(ExtractRequest { layout: Some(Layout::Flat), ..ExtractRequest::new(archive.clone(), true) });
        let done = run_all(vec![request()], &config, &|| {
            fs::rename(&archive, dir.0.join("moved.zip")).unwrap();
            fs::write(&archive, "something else").unwrap();
        });
        assert!(matches!(&done[0].original, Original::Kept(why) if why.contains("바뀌어서")), "{done:?}");
        assert_eq!((fs::read_to_string(&archive).unwrap(), dir.0.join("moved.zip").exists(), dir.read("a.txt")), ("something else".into(), true, "new".into()));

        // If nothing happens, it is deleted.
        fs::rename(dir.0.join("moved.zip"), &archive).unwrap();
        assert_eq!((run_all(vec![request()], &config, &|| ())[0].original.clone(), archive.exists()), (Original::Erased, false));
    }

    /// Nobody is asked about folders, and what is not there yet does not have to be looked up twice.
    #[test]
    fn without_a_question_everything_gets_a_name_of_its_own() {
        let dir = Folder::new();
        let archive = pack(&dir, &[dir.write("in/a.txt", "a"), dir.write("in/b.txt", "b"), dir.write("in/sub/c.txt", "c")], "x.zip");
        let archive = [archive, pack(&dir, &[dir.0.join("in/sub")], "y.zip")];
        dir.write("there/a.txt/x.txt", "old");
        let config = Config { same_names: SameNames::Ask, new_folder: NewFolder::Never, ..Config::default() };
        let extract = |archive: &PathBuf, folder: &str, answer| {
            let request = ExtractRequest { destination: Some(dir.0.join(folder)), ..ExtractRequest::new(archive.clone(), false) };
            run(Request::Extract(request), &config, answer)
        };
        for (folder, names) in [("there", ["a (2).txt", "a.txt", "b.txt", "c.txt"].as_slice()), ("not/there", &["a.txt", "b.txt", "c.txt"])] {
            let (done, questions) = extract(&archive[0], folder, None);
            assert_eq!((done.files, done.problems.len(), questions, dir.names(folder)), (3, 0, 0, names.iter().map(|n| n.to_string()).collect()), "{done:?}");
            // The folder is there by now, but not the one in it.
            let (done, questions) = extract(&archive[1], folder, None);
            assert_eq!((done.files, done.problems.len(), questions, dir.read(&format!("{folder}/sub/c.txt"))), (1, 0, 0, "c".into()), "{done:?}");
            // Now it is.
            let (done, questions) = extract(&archive[1], folder, Some(Conflict::KeepBoth));
            assert_eq!((done.files, questions, dir.names(&format!("{folder}/sub"))), (1, 1, vec!["c (2).txt".into(), "c.txt".into()]), "{done:?}");
        }
        assert_eq!((dir.read("there/a.txt/x.txt"), dir.read("there/a (2).txt")), ("old".into(), "a".into()));
    }

    #[test]
    fn what_changes_during_the_question_counts() {
        let dir = Folder::new();
        let archive = pack(&dir, &[dir.write("in/a.txt", "new"), dir.write("in/b.txt", "new"), dir.write("in/c.txt", "new")], "x.zip");
        dir.write("out/a.txt", "old");
        dir.write("out/b.txt", "old");
        let config = Config { same_names: SameNames::Ask, new_folder: NewFolder::Never, ..Config::default() };
        let request = ExtractRequest { destination: Some(dir.0.join("out")), ..ExtractRequest::new(archive, false) };
        let done = run_all(vec![Request::Extract(request)], &config, &|| {
            let _ = fs::remove_file(dir.0.join("out/a.txt"));
            dir.write("out/c.txt", "late");
        });
        // One has gone and another one has come. The answer is for all that are there.
        assert!(done[0].problems.is_empty() && done[0].files == 3, "{done:?}");
        assert_eq!((dir.names("out"), ["a", "b", "c"].map(|name| dir.read(&format!("out/{name}.txt")))), (vec!["a.txt".into(), "b.txt".into(), "c.txt".into()], ["new", "new", "new"].map(String::from)));
    }

    /// An archive that was exchanged for another one before its turn came is not opened.
    #[test]
    fn a_queue_only_takes_what_was_put_into_it() {
        let dir = Folder::new();
        let first = pack(&dir, &[dir.write("in/a.txt", "a")], "first.zip");
        let second = pack(&dir, &[dir.write("in/b.txt", "b")], "second.zip");
        let inputs = Inputs::of(&[Request::Test(first.clone()), Request::Test(second.clone())]);
        assert!(inputs.check(0, &first).is_ok() && inputs.check(1, &second).is_ok());
        fs::rename(&second, dir.0.join("moved.zip")).unwrap();
        fs::copy(&first, &second).unwrap();
        assert!(inputs.check(0, &first).is_ok() && inputs.check(1, &second).is_err());
    }

    /// Everything has been read long before everything is written.
    #[test]
    fn whoever_cancels_keeps_the_archive() {
        let dir = Folder::new();
        let sources: Vec<PathBuf> = (0..240).map(|n| dir.write(&format!("in/{n:03}.txt"), "original")).collect();
        let archive = pack(&dir, &sources, "x.zip");
        let config = Config { delete_for_good: true, ..Config::default() };
        for round in 0..12u64 {
            let request = ExtractRequest { destination: Some(dir.0.join("out")), ..ExtractRequest::new(archive.clone(), true) };
            let job = Job::start(vec![Request::Extract(request)], config.clone(), Waker::none(), None);
            // Each time a little later.
            while !job.state().finished && job.progress.files_done.load(std::sync::atomic::Ordering::Relaxed) < round * 15 {
                std::hint::spin_loop();
            }
            job.cancel();
            let was_late = !job.control().is_cancelled() || job.state().phase == Phase::Deleting;
            while !job.state().finished {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            match first_report(&job) {
                Report { result: Err(Error::Cancelled), left, .. } => assert!(left.is_empty() && archive.exists() && !dir.0.join("out").exists(), "{left:?}"),
                Report { result: Ok(done), .. } if matches!(done.original, Original::Kept(_)) => {
                    assert!(archive.exists() && done.files == 240, "{done:?}");
                    fs::remove_dir_all(dir.0.join("out")).unwrap();
                }
                // It was being deleted already, and that is what the window said.
                report => {
                    assert!(was_late && report.is_good(), "{report:?}");
                    return;
                }
            }
        }
    }

    #[test]
    fn nothing_is_deleted_after_cancelling() {
        let job = |cancel: bool| {
            let job = Job::start(Vec::new(), Config::default(), Waker::none(), None);
            if cancel {
                job.cancel();
            }
            job
        };
        let deleted = std::cell::Cell::new(0);
        let delete = |job: &Job| {
            job.delete(true, "바뀌어서", |_| {
                deleted.set(deleted.get() + 1);
                // Too late for this one, and it does not stop half way.
                job.cancel();
                assert!(!job.control().is_cancelled() && job.control().is_cancel_wanted());
                Ok(())
            })
        };
        assert!(matches!(delete(&job(true)), Original::Kept(why) if why.contains("취소해서")) && deleted.get() == 0);
        let running = job(false);
        assert_eq!((delete(&running), deleted.get()), (Original::Erased, 1));
        // From now on it counts.
        assert!(running.control().is_cancelled() && matches!(delete(&running), Original::Kept(_)) && deleted.get() == 1);
    }

    #[test]
    fn parts_that_do_not_belong_to_an_archive_stay() {
        let dir = Folder::new();
        let config = Config { delete_for_good: true, ..Config::default() };
        let extract = |path: PathBuf| {
            let request = ExtractRequest { destination: Some(dir.0.join("out")), ..ExtractRequest::new(path, true) };
            let job = Job::start(vec![Request::Extract(request)], config.clone(), Waker::none(), None);
            while !job.state().finished {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            first_report(&job).result
        };
        let zip = |text: &str| fs::read(pack(&dir, &[dir.write(&format!("in/{text}.txt"), text)], &format!("{text}.zip"))).unwrap();
        // Two archives of their own, with a gap between them.
        for (name, text) in [("clip.zip.001", "one"), ("clip.zip.003", "three")] {
            fs::write(dir.0.join(name), zip(text)).unwrap();
        }
        assert_eq!(extract(dir.0.join("clip.zip.003")).unwrap_err(), Error::MissingVolume("clip.zip.002".into()));
        assert!(dir.0.join("clip.zip.001").exists() && dir.0.join("clip.zip.003").exists() && !dir.0.join("out").exists());

        fs::write(dir.0.join("film.zip.001"), zip("film")).unwrap();
        dir.write("film.zip.002", "a letter to somebody");
        let done = extract(dir.0.join("film.zip.001")).unwrap();
        assert!(matches!(&done.original, Original::Kept(why) if why.contains("분할")) && done.files == 1, "{done:?}");
        assert!(dir.0.join("film.zip.001").exists() && dir.0.join("film.zip.002").exists());

        // Real volumes go together, whichever of them was picked.
        let sources = [dir.write("in/long.txt", &"abc".repeat(200))];
        let options = CreateOptions { volume_size: Some(300), level: dz_engine::create::Level::Store, ..CreateOptions::new(dir.0.join("whole.zip"), Format::Zip) };
        let volumes = create(&sources, &options, &Arc::default()).unwrap().volumes;
        let done = extract(volumes[1].clone()).unwrap();
        assert!(volumes.len() > 2 && done.original == Original::Erased && volumes.iter().all(|v| !v.exists()), "{done:?}");
    }

    #[test]
    fn what_reading_an_archive_back_means() {
        let (bad, broken) = (vec![Problem { path: "a/b.txt".into(), reason: "CRC 오류".into() }], Error::Other("못 읽음".into()));
        assert_eq!(judge(Ok(&[]), "x.zip"), (vec![], None, None));
        let (problems, warning, why) = judge(Ok(&bad), "x.zip");
        assert_eq!((problems[0].path.as_str(), problems[0].reason.as_str(), problems.len()), ("a/b.txt", "압축한 뒤 검사해 보니: CRC 오류", 1));
        assert!(warning == Some(Warning::Doubtful) && why.unwrap().contains("오류가 있어서"));
        // There is no single file to blame.
        let (problems, warning, why) = judge(Err(&broken), "x.zip");
        assert_eq!((problems[0].path.as_str(), problems[0].reason.as_str(), problems.len()), ("x.zip", "압축한 뒤 검사해 보니: 못 읽음", 1));
        assert!(warning == Some(Warning::Doubtful) && why.unwrap().contains("검사하지 못해서"));
        let (problems, warning, why) = judge(Err(&Error::Cancelled), "x.zip");
        assert!(problems.is_empty() && warning == Some(Warning::Unchecked) && why.unwrap().contains("취소해서"));
    }

    #[test]
    fn a_file_that_changed_is_told_once() {
        let problem = |path: &str| Problem { path: path.into(), reason: "이유".into() };
        let untold = |bad: &[&str], changed: &[(&str, &str)]| {
            let bad: Vec<Problem> = bad.iter().map(|path| problem(path)).collect();
            let changed: Vec<Changed> = changed.iter().map(|(entry, path)| Changed { entry: entry.to_string(), problem: problem(path) }).collect();
            tell_changed(&bad, &changed).into_iter().map(|p| p.path).collect::<Vec<_>>()
        };
        assert_eq!(untold(&[], &[("in/a.txt", r"C:\in\a.txt")]), [r"C:\in\a.txt"]);
        assert_eq!(untold(&["in/a.txt"], &[("in/a.txt", r"C:\in\a.txt"), ("in/b.txt", r"C:\in\b.txt")]), [r"C:\in\b.txt"]);
        // Only the whole path counts.
        assert_eq!(untold(&["a.txt"], &[("aa.txt", r"C:\aa.txt"), ("in/a.txt", r"C:\in\a.txt")]), [r"C:\aa.txt", r"C:\in\a.txt"]);
        // Two files with the same name from different folders.
        let twins = [("a (2).txt", r"C:\A\a.txt"), ("a.txt", r"C:\B\a.txt")];
        assert_eq!(untold(&["a (2).txt"], &twins), [r"C:\B\a.txt"]);
        assert_eq!(untold(&["a.txt"], &twins), [r"C:\A\a.txt"]);
        assert!(untold(&["a (2).txt", "a.txt"], &twins).is_empty());
    }

    /// Somebody writes to a file in the middle of the work. As long as it is not deleted, there is no other harm in that.
    #[test]
    fn whoever_made_an_archive_hears_which_files_have_changed() {
        const SIZE: u64 = 128 << 20;
        let dir = Folder::new();
        let source = dir.write(r"in\film.bin", "");
        let config = Config { delete_sources_for_good: true, ..Config::default() };
        let changed = |shrinks: bool, verify: bool, delete_sources: bool| {
            fs::File::create(&source).unwrap().set_len(SIZE).unwrap();
            let time = source.metadata().unwrap().modified().unwrap();
            let options = CreateOptions { level: dz_engine::create::Level::Store, threads: Some(2), ..CreateOptions::new(dir.0.join("x.zip"), Format::Zip) };
            let request = CreateRequest { sources: vec![dir.0.join("in")], options, verify, delete_sources, away: None };
            let job = Job::start(vec![Request::Create(request)], config.clone(), Waker::none(), None);
            let done = || job.progress.done.load(std::sync::atomic::Ordering::Relaxed);
            while done() == 0 && !job.state().finished {
                std::hint::spin_loop();
            }
            job.control().set_paused(true);
            // Nobody runs more than a few pieces ahead of what is counted.
            let is_early = job.state().phase == Phase::Compressing && (1..SIZE / 2).contains(&done());
            if is_early {
                let file = fs::File::options().write(true).open(&source).unwrap();
                if shrinks { file.set_len(SIZE - 1).unwrap() } else { file.set_modified(std::time::UNIX_EPOCH).unwrap() }
            }
            job.control().set_paused(false);
            while !job.state().finished {
                if is_early && delete_sources && !shrinks && job.state().phase != Phase::Compressing {
                    // As if nothing had happened.
                    fs::File::options().write(true).open(&source).unwrap().set_modified(time).unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let done = first_report(&job).result.unwrap();
            fs::remove_file(&done.output).unwrap();
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            is_early.then_some(done)
        };
        for (shrinks, verify, delete_sources) in [(false, false, false), (true, false, false), (false, true, false), (true, true, false), (false, true, true), (true, false, true)] {
            let done = (0..30).find_map(|_| changed(shrinks, verify, delete_sources)).expect("too late every time");
            assert!(!done.had_failures);
            // Reading it back only notices what is missing. Nobody does that if the originals stay anyway and nobody has asked for it.
            let is_noticed = shrinks && verify;
            let path = if is_noticed { "in/film.bin" } else { source.to_str().unwrap() };
            let told: Vec<(&str, bool)> = done.problems.iter().map(|p| (p.path.as_str(), p.reason.ends_with("압축하는 동안 파일이 바뀜"))).collect();
            assert_eq!((told, done.files), (vec![(path, true)], 1), "{shrinks} {verify}");
            assert_eq!(done.warning, Some(if is_noticed { Warning::Doubtful } else { Warning::Changed }), "{shrinks} {verify}");
            assert_eq!(matches!(&done.original, Original::Kept(why) if why.contains("압축하는 동안 원본이 바뀌어서")), delete_sources, "{done:?}");
            assert!(source.exists());
        }
    }

    #[test]
    fn a_new_archive_that_was_not_checked_says_so() {
        let dir = Folder::new();
        let source = dir.write("in/a.bin", "");
        fs::File::options().write(true).open(&source).unwrap().set_len(16 << 20).unwrap();
        let config = Config { delete_sources_for_good: true, ..Config::default() };
        // Somebody cancels as soon as the archive is there. Now and then it has been checked by then.
        let cancelled = |delete_sources: bool| {
            let options = CreateOptions { level: dz_engine::create::Level::Store, ..CreateOptions::new(dir.0.join("x.zip"), Format::Zip) };
            let request = CreateRequest { sources: vec![source.clone()], options, verify: true, delete_sources, away: None };
            let job = Job::start(Vec::new(), config.clone(), Waker::none(), None);
            let done = std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !matches!(job.state().phase, Phase::Checking | Phase::Deleting) {
                        std::hint::spin_loop();
                    }
                    job.cancel();
                });
                job.create(&request, (0.0, 1.0)).unwrap()
            });
            fs::remove_file(&done.output).unwrap();
            if done.original == Original::Erased {
                fs::File::create(&source).unwrap().set_len(16 << 20).unwrap();
            }
            done
        };
        for delete_sources in [false, true] {
            let done = (0..30).map(|_| cancelled(delete_sources)).find(|done| done.warning.is_some()).expect("too late every time");
            assert_eq!((&done.warning, source.exists()), (&Some(Warning::Unchecked), true));
            assert_eq!(matches!(&done.original, Original::Kept(why) if why.contains("취소해서")), delete_sources, "{done:?}");
            let report = Report { purpose: Purpose::Create, archive: done.output.clone(), result: Ok(done), left: Vec::new() };
            assert!(!report.is_good());
        }
    }
    #[test]
    fn review_guard_excluded_subfolder_keeps_source_documents() {
        let dir = Folder::new();
        let notes = dir.write("project/._draft/notes.txt", "draft");
        dir.write("project/final.txt", "final");
        let cfg = Config { delete_sources_for_good: true, pack_junk: false, ..Config::default() };
        let options = CreateOptions {
            leave_out: crate::compress::left_out(&cfg),
            ..CreateOptions::new(dir.0.join("project.zip"), Format::Zip)
        };
        let request = CreateRequest {
            sources: vec![dir.0.join("project")], options, verify: true, delete_sources: true, away: None,
        };
        let (done, _) = run(Request::Create(request), &cfg, None);
        assert!(matches!(done.original, Original::Kept(_)), "{done:?}");
        assert_eq!(fs::read_to_string(notes).unwrap(), "draft");
    }

    #[test]
    fn review_guard_stale_selection_cannot_drop_a_new_entry() {
        use dz_engine::create::modify;
        let dir = Folder::new();
        let options = CreateOptions::new(dir.0.join("docs.zip"), Format::Zip);
        let sources = [dir.write("a.txt", "a"), dir.write("b.txt", "b")];
        let path = create(&sources, &options, &Arc::default()).unwrap().output;
        let open = || Archive::open(&path, &OpenOptions::default()).unwrap();
        let old = open().info.clone();
        let id = old.items.iter().find(|i| i.path == "a.txt").unwrap().index;
        let reopen = || Archive::reopen(&old, None, &Arc::default());
        let add = [dir.write("c.txt", "c")];
        let added = modify(reopen().unwrap(), &Default::default(), &add, "", &[], &Arc::default());
        assert_eq!(added, Ok(Default::default()));
        assert!(open().info.items.iter().any(|i| i.path == "c.txt"));
        let before = fs::read(&path).unwrap();
        let result = reopen().and_then(|zip| modify(zip, &[id].into(), &[], "", &[], &Arc::default()));
        assert!(open().info.items.iter().any(|i| i.path == "c.txt"), "{result:?}");
        assert!(result.is_err(), "{result:?}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn review_guard_test_reports_a_truncated_tar_header() {
        let dir = Folder::new();
        let tar = [
            tar_entry("a.txt", b'0', "", b"a"),
            tar_entry("b.txt", b'0', "", b"b"),
            vec![0; 1024],
        ].concat();
        let path = dir.0.join("cut.tar");
        fs::write(&path, &tar[..1280]).unwrap();
        let archive = Archive::open(&path, &OpenOptions::default()).unwrap();
        assert!(archive.info.damaged);
        assert!(!matches!(test(&archive, &Arc::default()), Ok(issues) if issues.is_empty()));
    }

    /// A file that is converted by whatever `runner` does.
    pub fn converting(source: &Path, runner: impl Fn(&Control, &mut dyn FnMut(ConvertTick)) -> std::result::Result<ConvertDone, String> + Send + Sync + 'static) -> Request {
        Request::Convert(ConvertRequest { source: source.to_path_buf(), size: None, display_name: file_name(source), runner: Arc::new(runner) })
    }

    /// Says that there is a new file, without making one.
    pub fn converted(output: &str, source_bytes: u64, output_bytes: u64, note: Option<&str>) -> std::result::Result<ConvertDone, String> {
        Ok(ConvertDone { output: output.into(), source_bytes, output_bytes, note: note.map(String::from) })
    }

    pub fn finish(job: &Job) -> Vec<Report> {
        let begun = Instant::now();
        while !job.state().finished {
            assert!(begun.elapsed().as_secs() < 30, "it does not come to an end");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        job.state().reports.to_vec()
    }

    fn convert_all(requests: Vec<Request>) -> (Arc<Job>, Vec<Report>) {
        let job = Job::start(requests, Config::default(), Waker::none(), None);
        let reports = finish(&job);
        (job, reports)
    }

    #[test]
    fn a_converted_file_says_what_has_become_of_it() {
        use windows::Win32::System::Threading::GetPriorityClass;
        let dir = Folder::new();
        let source = dir.write("여행.mkv", "0123456789");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (notes, output) = (seen.clone(), dir.0.join("여행.mp4"));
        let path = output.clone();
        let request = ConvertRequest {
            source: source.clone(),
            size: None,
            display_name: "여행 (구간)".into(),
            runner: Arc::new(move |control, tell| {
                assert!(!control.is_cancelled());
                tell(ConvertTick { ratio: 0.5, speed: Some(2.4), ..Default::default() });
                lock(&notes).push(unsafe { GetPriorityClass(GetCurrentProcess()) });
                fs::write(&path, "0123").unwrap();
                Ok(ConvertDone { output: path.clone(), source_bytes: 10, output_bytes: 4, note: Some("앞에서 시작".into()) })
            }),
        };
        let (job, reports) = convert_all(vec![Request::Convert(request)]);
        let [report] = reports.as_slice() else { panic!("{reports:?}") };
        assert!(report.is_good() && report.purpose == Purpose::Convert && report.archive == source, "{report:?}");
        let done = report.result.as_ref().unwrap();
        assert_eq!((&done.output, done.files, done.bytes, &done.original), (&output, 1, 4, &Original::Untouched));
        let about = done.converted.as_ref().unwrap();
        assert_eq!((&about.output, about.source_bytes, about.output_bytes, about.note.as_deref()), (&output, 10, 4, Some("앞에서 시작")));
        // Whatever is set, other programs go first.
        assert_eq!(*lock(&seen), [BELOW_NORMAL_PRIORITY_CLASS.0]);
        let state = job.state();
        assert_eq!((state.name.as_str(), state.phase, state.encoding.source_bytes, state.encoding.speed), ("여행 (구간)", Phase::Converting, 10, Some(2.4)));
        assert_eq!((job.fraction(), dir.read("여행.mkv").as_str()), (1.0, "0123456789"));
    }

    #[test]
    fn a_file_in_an_archive_counts_for_as_much_as_it_is_itself() {
        let dir = Folder::new();
        let archive = dir.write("묶음.zip", &"x".repeat(1 << 20));
        let large = |size| ConvertRequest { source: archive.join("여행.mkv"), size, display_name: "여행.mkv".into(), runner: Arc::new(|_, _| converted("여행.mp4", 5 << 20, 1, None)) };
        assert_eq!([Some(5 << 20), None].map(|size| Request::Convert(large(size)).weight()), [(5 << 20) as f64, (64 << 10) as f64]);
        let (job, reports) = convert_all(vec![Request::Convert(large(Some(5 << 20)))]);
        assert_eq!((job.state().name.as_str(), job.state().encoding.source_bytes), ("여행.mkv", 5 << 20));
        // Whoever hears of it does not take it for something that has happened to the archive.
        assert_eq!((reports[0].name().as_str(), reports[0].archive == archive, reports[0].is_good()), ("여행.mkv", false, true));
    }

    #[test]
    fn files_are_converted_one_after_the_other() {
        let dir = Folder::new();
        let sources = ["a.avi", "b.avi", "c.avi", "d.avi"].map(|name| dir.write(name, "x"));
        let requests = vec![
            converting(&sources[0], |_, _| converted("a.mp4", 700, 100, None)),
            converting(&sources[1], |_, _| Err("코덱을 알 수 없습니다.".into())),
            // Not even this one is in the way of the others.
            converting(&sources[2], |_, _| panic!("a crash that belongs to the test")),
            converting(&sources[3], |_, _| converted("d.mp4", 300, 50, Some("안내"))),
        ];
        let (told, heard) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let tell = told.clone();
        let job = Job::start(requests, Config::default(), Waker::none(), Some(Box::new(move |report| lock(&tell).push(report.name()))));
        lock(&heard).extend(finish(&job));
        assert_eq!(*lock(&told), ["a.avi", "b.avi", "c.avi", "d.avi"]);
        let reports = lock(&heard);
        let sizes: Vec<_> = reports.iter().map(|r| r.result.as_ref().ok().and_then(|f| f.converted.as_ref()).map(|c| (c.source_bytes, c.output_bytes))).collect();
        assert_eq!(sizes, [Some((700, 100)), None, None, Some((300, 50))]);
        assert_eq!(reports[1].result.as_ref().unwrap_err(), &Error::Other("코덱을 알 수 없습니다.".into()));
        assert!(matches!(&reports[2].result, Err(Error::Other(why)) if why.contains("원본은 그대로")), "{:?}", reports[2]);
        let state = job.state();
        assert_eq!((state.number, state.count, state.name.as_str()), (3, 4, "d.avi"));
    }

    #[test]
    fn converting_can_be_paused_and_cancelled() {
        let dir = Folder::new();
        let sources = ["a.avi", "b.avi", "c.avi"].map(|name| dir.write(name, "x"));
        let endless = |control: &Control, tell: &mut dyn FnMut(ConvertTick)| {
            let mut done = 0;
            while !control.is_cancelled() {
                done += 1;
                tell(ConvertTick { done, total: 1 << 40, ..Default::default() });
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err("FFmpeg 종료".into())
        };
        let requests = vec![converting(&sources[0], |_, _| converted("a.mp4", 1, 1, None)), converting(&sources[1], endless), converting(&sources[2], |_, _| panic!("too late"))];
        let job = Job::start(requests, Config::default(), Waker::none(), None);
        while job.state().number == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        job.control().set_paused(true);
        // Cancelling does not wait until somebody goes on with it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!job.state().finished);
        job.cancel();
        let reports = finish(&job);
        // Whatever breaks off because of that is not the fault of the file, and the last one has never begun.
        assert!(matches!(reports.as_slice(), [Report { result: Ok(_), .. }, Report { result: Err(Error::Cancelled), .. }]), "{reports:?}");

        // Paused before anything has happened, and then given up.
        let job = Job::start(Vec::new(), Config::default(), Waker::none(), None);
        job.cancel();
        let Request::Convert(request) = converting(&sources[0], |_, _| panic!("too late")) else { unreachable!() };
        assert!(matches!(job.convert(&request), Err(Error::Cancelled)));
        // One that was finished all the same is there, so nobody says that it is not.
        let Request::Convert(request) = converting(&sources[0], |control, _| { control.cancel(); converted("a.mp4", 1, 1, None) }) else { unreachable!() };
        assert!(Job::start(Vec::new(), Config::default(), Waker::none(), None).convert(&request).is_ok());
    }

    /// Asking for the size in there would make [`size_of`] panic, and then the job fails.
    #[test]
    fn the_window_never_waits_for_the_size_of_a_file() {
        let dir = Folder::new();
        let sources = ["a.avi", "b.avi"].map(|name| dir.write(name, "0123456789"));
        let requests = sources.iter().map(|source| converting(source, |_, _| converted("a.mp4", 10, 1, None))).collect();
        let (job, reports) = convert_all(requests);
        assert!(reports.len() == 2 && reports.iter().all(Report::is_good), "{reports:?}");
        assert_eq!(job.state().encoding.source_bytes, 10);
        // The guard itself does what it is there for.
        let asks_inside = catch_unwind(AssertUnwindSafe(|| job.change(|s| s.encoding.source_bytes = size_of(&sources[0]))));
        IS_CHANGING.set(false);
        assert!(asks_inside.is_err());
    }

    #[test]
    fn a_tick_may_say_anything() {
        let tick = |ratio, done, total| ConvertTick { ratio, done, total, speed: None }.fraction();
        assert_eq!([tick(0.25, 9, 10), tick(0.0, 9, 10), tick(0.0, 9, 0), tick(7.0, 0, 0), tick(-1.0, 0, 0), tick(f32::NAN, 1, 2), tick(0.0, 3, 2)], [0.25, 0.9, 0.0, 1.0, 0.0, 0.5, 1.0]);
    }

    #[test]
    fn other_programs_may_go_first() {
        use windows::Win32::System::Threading::GetPriorityClass;
        let now = || unsafe { GetPriorityClass(GetCurrentProcess()) };
        let (one, two) = (Gentle::new(), Gentle::new());
        drop(one);
        assert_eq!(now(), BELOW_NORMAL_PRIORITY_CLASS.0);
        drop(two);
        // Another test may be doing its work gently at the same moment.
        let is_usual = || now() == NORMAL_PRIORITY_CLASS.0;
        assert!((0..500).any(|_| is_usual() || { std::thread::sleep(std::time::Duration::from_millis(10)); false }));
    }
}
