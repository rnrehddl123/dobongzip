//! Extracting archives to disk.
//!
//! Nothing that already exists is touched unless the caller asked to overwrite. When extraction
//! stops with an error, everything it created is removed again, except for what somebody has changed
//! since, or what has taken the place of another file. [`Progress::left`] tells about that.
//!
//! If the computer goes down meanwhile, nobody is left to remove anything. A large file only gets its
//! name when all of it is there, so that nobody takes a part of it for the whole.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::archive::{Archive, ArchiveInfo, Item, Link};
use crate::codec::{self, Codec};
use crate::crc::Crc;
use crate::error::{describe_result, os_message, Error, Result};
use crate::identity::{self, Own, Protected, Seen, Way};
use crate::lang::{tr, Text};
use crate::trf;
use crate::names::{self, safe_components, unique_path};
use crate::sevenzip::op_result;
use crate::originals::remove_empty;
use crate::platform::file::{self, Stamp};
use crate::spans::{Spot, Unpacker, ZipIndex};
use crate::streams::{lock, Control, Sink, Target};
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Into a folder named after the archive, unless the archive already brings that name itself.
    Smart,
    /// Always into a folder named after the archive.
    Folder,
    /// Straight into the destination.
    Flat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// "name (2).txt"
    KeepBoth,
    Overwrite,
    /// Only what is older than the file in the archive.
    OverwriteOlder,
    Skip,
}

/// Which files get the "downloaded from the internet" mark if the archive has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marks {
    /// Those that can run code or bring some along.
    Risky,
    All,
    None,
}

#[derive(Debug, Clone)]
pub struct Selection {
    /// Item indices as reported by [`Item::index`].
    pub indices: HashSet<u32>,
    /// Folder inside the archive whose path is removed from the output, e.g. "photos/2024".
    pub base: String,
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub destination: PathBuf,
    pub layout: Layout,
    /// Never wrap an archive that has a single top-level entry, whatever its name is.
    pub unwrap_single: bool,
    pub conflict: Conflict,
    pub selection: Option<Selection>,
    /// Leave out what Windows and macOS put into folders for themselves, see [`names::is_junk`].
    pub without_junk: bool,
    /// Set the times that the archive tells. Otherwise everything is as old as the extraction.
    pub keep_times: bool,
    pub marks: Marks,
    /// Leave out read-only flags and download marks (for folders that get deleted soon).
    pub temporary: bool,
    /// Files that nothing takes the place of, whatever `conflict` says: other archives that are still to be extracted. The
    /// archive itself is always one of them.
    pub protected: Protected,
    /// What [`check_conflicts`] has seen just now. Without it everything is looked up.
    pub known: Known,
}

impl ExtractOptions {
    pub fn smart(destination: &Path) -> Self {
        ExtractOptions {
            destination: destination.to_path_buf(),
            layout: Layout::Smart,
            unwrap_single: false,
            conflict: Conflict::KeepBoth,
            selection: None,
            without_junk: false,
            keep_times: true,
            marks: Marks::Risky,
            temporary: false,
            protected: Protected::default(),
            known: Known::default(),
        }
    }
}

/// Live numbers for the progress window.
#[derive(Default)]
pub struct Progress {
    pub control: Arc<Control>,
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub files_total: AtomicU64,
    pub files_done: AtomicU64,
    pub current: Mutex<String>,
    /// What had to be left behind when a job or one of its files was given up.
    pub left: Mutex<Vec<Problem>>,
}

impl Progress {
    pub fn fraction(&self) -> f64 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f64 / total as f64).clamp(0.0, 1.0)
    }

    /// Resets the numbers for a new job of this size.
    pub fn start(&self, bytes: u64, files: u64) {
        self.total.store(bytes, Ordering::Relaxed);
        self.files_total.store(files, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.files_done.store(0, Ordering::Relaxed);
    }

    pub fn set_current(&self, name: &str) {
        let mut current = lock(&self.current);
        current.clear();
        current.push_str(name);
    }

    /// Whoever wants to know what is left does not wait until somebody has found out: the argument is there before the lock is.
    pub(crate) fn leave(&self, mut problems: Vec<Problem>) {
        lock(&self.left).append(&mut problems);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub path: String,
    pub reason: String,
}

/// A finished file, for recognizing it later.
#[derive(Debug, Clone)]
struct Made {
    path: PathBuf,
    /// `None` if nobody could tell.
    seen: Option<Seen>,
    /// Another file was there before.
    replaced: bool,
}

/// Files that nobody can change, move or delete until this is dropped.
#[derive(Debug, Default)]
pub struct Held {
    pub(crate) files: Vec<File>,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    /// The folder or file to show in Explorer.
    pub output: PathBuf,
    /// Only the intact ones.
    pub files: u64,
    /// How much was written for those, without links. The list of an archive can say anything.
    pub bytes: u64,
    /// Files that are missing or damaged. What could be read of a damaged one is there, unless it would have
    /// replaced another file.
    pub failures: Vec<Problem>,
    /// Links that could not be turned into files.
    pub skipped: Vec<Problem>,
    /// Links that stand for one of several files with the same name, so that it may be the wrong one.
    pub unsure: Vec<Problem>,
    /// Files left out because there is one with the same name already, as [`Conflict`] asks for.
    pub kept: Vec<Problem>,
    /// Something stayed in the archive that was in a folder with the name of junk, but does not look like junk itself.
    pub left_out: bool,
    /// See [`ArchiveInfo::has_more`]. For a compressed file without a tar, that only turns out here. [`ArchiveInfo::more_behind`] says what
    /// to tell about it.
    pub has_more: bool,
    /// Where the files are that came out right, by the number of their item. The names can differ from those in the
    /// archive.
    pub placed: HashMap<u32, PathBuf>,
    made: Vec<Made>,
}

/// More open files than this would need too much memory.
const MOST_HELD: usize = 50_000;

impl Outcome {
    /// Only then is it safe to delete the archive, as long as [`Outcome::hold`] agrees and nothing is wrong with the archive itself, see
    /// [`ArchiveInfo::defects`] and [`Outcome::has_more`].
    pub fn is_complete(&self) -> bool {
        self.failures.is_empty() && self.skipped.is_empty() && self.unsure.is_empty() && self.kept.is_empty() && !self.left_out
    }

    /// Makes sure that every file is still the one that was written, and that it stays so for as long as the result
    /// lives. Otherwise it tells which ones are not.
    pub fn hold(&self) -> std::result::Result<Held, Vec<Problem>> {
        self.hold_up_to(MOST_HELD)
    }

    fn hold_up_to(&self, most: usize) -> std::result::Result<Held, Vec<Problem>> {
        // Whatever is not held could still change while the archive is being deleted.
        if self.made.len() > most {
            let most = util::format_count(most as u64);
            let reason = trf!("푼 파일이 {most}개보다 많아서, 원본을 지우는 동안 모두 그대로인지 보장할 수 없음", "There are more than {most} extracted files, too many to make sure that all of them stay as they are while the original is deleted");
            return Err(vec![Problem { path: self.output.to_string_lossy().into_owned(), reason }]);
        }
        let (files, problems) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()));
        let tell = |made: &Made, reason: &str| lock(&problems).push(Problem { path: made.path.to_string_lossy().into_owned(), reason: reason.into() });
        let failed = when_all_free(&self.made, |made| {
            match made.seen.map(|seen| seen.hold(&made.path)).transpose()? {
                Some(Some(file)) => lock(&files).push(file),
                Some(None) => tell(made, tr("푼 뒤에 다른 곳에서 바뀌었음", "Changed by something else after extracting")),
                None => tell(made, tr("푼 뒤에 바뀌었는지 확인할 수 없음", "Could not check whether it changed after extracting")),
            }
            Ok(())
        });
        for (made, e) in failed {
            match e.kind() {
                io::ErrorKind::NotFound => tell(made, tr("푼 뒤에 없어졌음", "Disappeared after extracting")),
                _ => tell(made, &os_message(&e)),
            }
        }
        let mut problems = std::mem::take(&mut *lock(&problems));
        problems.sort_by(|a, b| a.path.cmp(&b.path));
        let files = std::mem::take(&mut *lock(&files));
        if problems.is_empty() { Ok(Held { files }) } else { Err(problems) }
    }
}

/// How often something is tried again while somebody else is in the way of it. Altogether, that takes little more than a second.
const MOST_RETRIES: u32 = 6;

fn wait_after(attempt: u32) {
    std::thread::sleep(Duration::from_millis(20 << attempt));
}

/// Tries again for a moment while somebody else is using the file. Virus scanners like to look at fresh ones.
pub(crate) fn when_free<T>(work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    in_retries(MOST_RETRIES, work)
}

fn in_retries<T>(retries: u32, mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for attempt in 0..retries {
        match work() {
            Err(e) if util::is_in_use(&e) => wait_after(attempt),
            result => return result,
        }
    }
    work()
}

/// The same for many files at once. Nobody waits before all of them have been tried, and then for all of the others together. Returns
/// those that it did not work for, and why.
fn when_all_free<T: Sync>(files: &[T], work: impl Fn(&T) -> io::Result<()> + Sync) -> Vec<(&T, io::Error)> {
    let (mut waiting, mut failed) = (files.iter().collect::<Vec<_>>(), Vec::new());
    for attempt in 0..=MOST_RETRIES {
        let errors = Mutex::new(Vec::new());
        util::for_each_parallel(&waiting, util::FILE_THREADS, |file| {
            if let Err(e) = work(file) {
                lock(&errors).push((*file, e));
            }
        });
        let errors = std::mem::take(&mut *lock(&errors));
        let (in_use, others): (Vec<_>, Vec<_>) = errors.into_iter().partition(|(_, e)| util::is_in_use(e) && attempt < MOST_RETRIES);
        failed.extend(others);
        if in_use.is_empty() {
            break;
        }
        waiting = in_use.into_iter().map(|(file, _)| file).collect();
        wait_after(attempt);
    }
    failed
}

/// Deletes files from here again. Returns what stays, and why.
pub(crate) fn take_back(files: Vec<Own>) -> Vec<Problem> {
    let files: Vec<Mutex<Own>> = files.into_iter().map(Mutex::new).collect();
    let failed = when_all_free(&files, |file| lock(file).remove());
    let mut left: Vec<Problem> = failed.into_iter().map(|(file, e)| Problem { path: lock(file).place().to_string_lossy().into_owned(), reason: os_message(&e) }).collect();
    left.sort_by(|a, b| a.path.cmp(&b.path));
    left
}

struct Entry {
    index: u32,
    path: PathBuf,
    /// Write next to `path` first and swap in at the end.
    replace: bool,
    /// But only if what is there is older than this. See [`Conflict::OverwriteOlder`].
    only_over: Option<u64>,
    /// What was there when that was decided. Nobody has agreed to lose anything else. `None` if nobody has looked.
    over: Option<Seen>,
    size: Option<u64>,
    times: Times,
    attributes: u32,
    mark: bool,
}

impl Entry {
    /// Where it is written. Doing that right where another file is would also change whatever that one is linked with.
    fn first_path(&self) -> PathBuf {
        if self.replace { temporary_name(&self.path) } else { self.path.clone() }
    }
}

#[derive(Clone, Copy)]
struct Times {
    created: Option<u64>,
    accessed: Option<u64>,
    modified: Option<u64>,
}

impl Times {
    fn of(item: &Item, options: &ExtractOptions) -> Times {
        if !options.keep_times {
            return Times { created: None, accessed: None, modified: None };
        }
        Times { created: item.created, accessed: item.accessed, modified: item.modified }
    }
}

struct PendingLink {
    index: u32,
    name: String,
    path: PathBuf,
    /// These three are the same as for an [`Entry`].
    replace: bool,
    only_over: Option<u64>,
    over: Option<Seen>,
    link: Link,
}

/// Where every item goes. Built before anything is written.
struct Plan {
    output: PathBuf,
    /// New folder that belongs to this extraction alone.
    new_folder: Option<PathBuf>,
    entries: HashMap<u32, Entry>,
    /// Parents before children.
    folders: BTreeSet<PathBuf>,
    folder_times: Vec<(PathBuf, Times)>,
    links: Vec<PendingLink>,
    /// See [`Outcome::kept`].
    kept: Vec<Problem>,
    /// See [`Outcome::left_out`].
    left_out: bool,
    /// See [`Selected::doubtful`].
    doubtful: HashSet<u32>,
    /// Files that no name is left for.
    nameless: Vec<Problem>,
    bytes: u64,
    protected: Protected,
}

/// Whether something had the path of a file when somebody looked, so that [`extract`] does not have to ask for it again.
/// Whoever waits for an answer in between should throw it away: what has come since then is not replaced, but a small file
/// of that name is reported as a failure, and what has gone since then still counts as taken.
#[derive(Debug, Clone, Default)]
pub struct Known(Arc<HashMap<PathBuf, bool>>);

/// See [`check_conflicts`].
#[derive(Debug, Clone, Default)]
pub struct ConflictCheck {
    /// Files that are there already.
    pub files: Vec<PathBuf>,
    /// For [`ExtractOptions::known`].
    pub known: Known,
}

/// Files that would collide with existing ones, for asking the user up front.
pub fn find_conflicts(info: &ArchiveInfo, options: &ExtractOptions) -> Vec<PathBuf> {
    check_conflicts(info, options).files
}

/// The same, with everything that was seen on the way.
pub fn check_conflicts(info: &ArchiveInfo, options: &ExtractOptions) -> ConflictCheck {
    if options.layout != Layout::Flat {
        return ConflictCheck::default();
    }
    let mut disk = Disk::new(&options.destination, None);
    let (mut files, mut known) = (Vec::new(), HashMap::new());
    for (_, parts) in select(info, options).items.iter().filter(|(item, _)| !item.is_dir) {
        let path = parts.iter().fold(options.destination.clone(), |p, c| p.join(c));
        if known.contains_key(&path) {
            continue;
        }
        let found = disk.look_at(&path);
        // A folder with this name is no file that could be replaced. Only links have to be followed for that.
        if found.as_ref().is_some_and(|meta| if Stamp::of(meta).attributes & file::FILE_ATTRIBUTE_REPARSE_POINT != 0 { path.is_file() } else { meta.is_file() }) {
            files.push(path.clone());
        }
        known.insert(path, found.is_some());
    }
    ConflictCheck { files, known: Known(Arc::new(known)) }
}

/// Looks for files below `root`, and only asks Windows where there can be any: nothing is in a folder that is not there.
struct Disk<'a> {
    root: &'a Path,
    known: Option<&'a Known>,
    /// Whether these folders are missing.
    missing: HashMap<PathBuf, bool>,
}

impl<'a> Disk<'a> {
    fn new(root: &'a Path, known: Option<&'a Known>) -> Disk<'a> {
        Disk { root, known, missing: HashMap::new() }
    }

    /// Where nobody can tell, creating the file will say what is wrong. It never replaces anything.
    fn is_occupied(&mut self, path: &Path) -> bool {
        self.known.and_then(|known| known.0.get(path)).copied().unwrap_or_else(|| self.look_at(path).is_some())
    }

    fn look_at(&mut self, path: &Path) -> Option<fs::Metadata> {
        if path.parent().is_some_and(|folder| self.is_missing(folder)) { None } else { path.symlink_metadata().ok() }
    }

    /// Below the first folder that is missing, nothing is asked any more. If nobody can tell, it is not missing.
    fn is_missing(&mut self, folder: &Path) -> bool {
        if let Some(is_missing) = self.missing.get(folder) {
            return *is_missing;
        }
        let unknown: Vec<&Path> = folder.ancestors().take_while(|a| a.starts_with(self.root) && !self.missing.contains_key(*a)).collect();
        let mut is_missing = unknown.last().and_then(|top| self.missing.get(top.parent()?)).copied().unwrap_or(false);
        for place in unknown.into_iter().rev() {
            if is_missing {
                break;
            }
            // Without a name it is the current folder.
            is_missing = !place.as_os_str().is_empty() && matches!(names::is_occupied(place), Ok(false));
            self.missing.insert(place.to_path_buf(), is_missing);
        }
        if is_missing {
            self.missing.insert(folder.to_path_buf(), true);
        }
        is_missing
    }
}

/// Folder or file a smart extraction would create.
pub fn preview_output(info: &ArchiveInfo, options: &ExtractOptions) -> PathBuf {
    preview(info, options).0
}

/// The same, and whether that is a file. Its name may be another one than in the archive.
pub fn preview(info: &ArchiveInfo, options: &ExtractOptions) -> (PathBuf, bool) {
    let Ok(plan) = make_plan(info, options, false, None) else { return (options.destination.clone(), false) };
    let is_file = plan.entries.values().map(|entry| &entry.path).chain(plan.links.iter().map(|link| &link.path)).any(|path| *path == plan.output);
    (plan.output, is_file)
}

struct Selected<'a> {
    /// With the parts of their paths.
    items: Vec<(&'a Item, Vec<String>)>,
    /// Files whose path has no part that Windows could use, such as ".".
    nameless: Vec<&'a Item>,
    /// See [`Outcome::left_out`].
    left_out: bool,
    /// Files with the name of junk that are left out if they really are junk.
    doubtful: HashSet<u32>,
}

fn select<'a>(info: &'a ArchiveInfo, options: &ExtractOptions) -> Selected<'a> {
    let base_depth = options.selection.as_ref().map_or(0, |s| s.base.split('/').filter(|p| !p.is_empty()).count());
    let mut nameless = Vec::new();
    let mut selected: Vec<(&Item, Vec<String>)> = info
        .items
        .iter()
        .filter(|i| options.selection.as_ref().is_none_or(|s| s.indices.contains(&i.index)))
        .filter_map(|item| {
            let trimmed: String;
            let path = if base_depth == 0 {
                item.path.as_str()
            } else {
                trimmed = item.path.split('/').filter(|p| !p.is_empty()).skip(base_depth).collect::<Vec<_>>().join("/");
                &trimmed
            };
            let parts = safe_components(path);
            if parts.is_empty() && !item.is_dir {
                nameless.push(item);
            }
            (!parts.is_empty()).then_some((item, parts))
        })
        .collect();
    let is_junk = |parts: &[String]| parts.iter().any(|p| names::is_junk(p));
    let mut left_out = false;
    let mut doubtful = HashSet::new();
    // Whoever picks nothing else wants to have it.
    if options.without_junk && !selected.iter().all(|(_, parts)| is_junk(parts)) {
        // A Mac fills "__MACOSX" with nothing but "._" files. Anything else in such a folder belongs to somebody.
        left_out = selected.iter().any(|(item, parts)| is_junk(parts) && !item.is_dir && !names::is_junk(&parts[parts.len() - 1]));
        // Outside of it, a name like "._work.txt" does not say enough.
        let is_doubtful = |parts: &[String]| names::has_mac_prefix(&parts[parts.len() - 1]) && !parts.iter().any(|p| names::is_mac_folder(p));
        doubtful = selected.iter().filter(|(item, parts)| !item.is_dir && is_doubtful(parts)).map(|(item, _)| item.index).collect();
        selected.retain(|(_, parts)| !is_junk(parts));
    }
    Selected { items: selected, nameless, left_out, doubtful }
}

/// How many names are tried for one file.
const MOST_NUMBERS: u32 = 100_000;

fn make_plan(info: &ArchiveInfo, options: &ExtractOptions, mark: bool, control: Option<&Control>) -> Result<Plan> {
    let Selected { items: selected, nameless, left_out, doubtful } = select(info, options);
    let nameless = nameless.iter().map(|item| Problem {
        path: trf!("{} ({}번째 항목)", "{} (item {})", item.path, util::format_count(item.index as u64 + 1)),
        reason: tr("저장할 수 없는 이름이라서 풀지 못함", "Not extracted because no file can have this name").into(),
    });
    let destination = &options.destination;
    let mut protected = options.protected.clone();
    info.volumes.iter().for_each(|volume| protected.add(volume));
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();

    let single_root = selected.first().map(|(_, p)| p[0].clone()).filter(|r| selected.iter().all(|(_, p)| same(&p[0], r)));
    let root_is_folder = selected.iter().any(|(i, p)| p.len() > 1 || i.is_dir);
    // A file can have the same name as the folder. It would end up next to it without its only part.
    let root_is_only_folder = root_is_folder && selected.iter().all(|(i, p)| p.len() > 1 || i.is_dir);

    // `root` receives the components that are left after dropping `strip` leading ones.
    let (root, strip, new_folder, single_file) = match (options.layout, single_root) {
        (Layout::Flat, _) => (destination.clone(), 0, None, None),
        (Layout::Folder, _) => {
            let path = unique_path(destination, &info.base_name(), false)?;
            (path.clone(), 0, Some(path), None)
        }
        (Layout::Smart, single) => {
            let base = info.base_name();
            let folder = |name: &str| unique_path(destination, name, false);
            match single {
                Some(name) if root_is_only_folder && (same(&name, &base) || options.unwrap_single) => {
                    let path = folder(&name)?;
                    (path.clone(), 1, Some(path), None)
                }
                Some(name)
                    if selected.len() == 1
                        && !root_is_folder
                        && (info.is_single_stream()
                            || options.unwrap_single
                            || same(&name, &base)
                            || same(names::split_extension(&name).0, &base)) =>
                {
                    let is_taken = |name: &str| Ok(names::is_occupied(&destination.join(name))? || protected.is_place(&destination.join(name)));
                    let name = names::free_name(&name, true, 0, None, is_taken)?;
                    (destination.clone(), 0, None, Some(destination.join(name)))
                }
                _ => {
                    let path = folder(&base)?;
                    (path.clone(), 0, Some(path), None)
                }
            }
        }
    };

    let mut folders = BTreeSet::new();
    let mut folder_times = Vec::new();
    if new_folder.is_some() {
        folders.insert(root.clone());
    }
    let locate = |parts: &[String]| parts.iter().skip(strip).fold(root.clone(), |p, c| p.join(c));
    let mut add_folder = |path: &Path| {
        for ancestor in path.ancestors().take_while(|a| a.starts_with(&root) && *a != root) {
            if !folders.insert(ancestor.to_path_buf()) {
                break;
            }
        }
    };
    for (item, parts) in &selected {
        let path = locate(parts);
        if item.is_dir {
            add_folder(&path);
            if path != root {
                folder_times.push((path, Times::of(item, options)));
            }
        } else if let Some(parent) = path.parent() {
            add_folder(parent);
        }
    }

    let mut plan = Plan {
        output: PathBuf::new(),
        new_folder,
        entries: HashMap::with_capacity(selected.len()),
        folder_times,
        links: Vec::new(),
        kept: Vec::new(),
        left_out,
        doubtful,
        nameless: nameless.collect(),
        bytes: 0,
        folders: BTreeSet::new(),
        protected,
    };
    // A link turns into a copy of another file or into a second name for it. As "setup.exe" it needs the mark, even
    // if the other file is called "photo.jpg".
    let risky_link = selected.iter().any(|(item, p)| item.link.is_some() && !is_harmless(&names::extension(&p[p.len() - 1])));
    // Names are compared the way NTFS does, so "A.txt" and "a.txt" from Linux do not clash.
    let mut taken: HashSet<String> = folders.iter().map(|f| f.to_string_lossy().to_lowercase()).collect();
    // The number to go on with for each name that is taken.
    let mut numbers: HashMap<String, u32> = HashMap::new();
    let mut disk = Disk::new(destination, Some(&options.known));
    for (item, parts) in &selected {
        if item.is_dir {
            continue;
        }
        if control.is_some_and(|c| c.is_cancelled()) {
            return Err(Error::Cancelled);
        }
        let mut path = single_file.clone().unwrap_or_else(|| locate(parts));
        let key = |p: &Path| p.to_string_lossy().to_lowercase();
        let fresh = plan.new_folder.is_some();
        let on_disk = !fresh && single_file.is_none() && disk.is_occupied(&path);
        let is_input = !fresh && single_file.is_none() && (plan.protected.is_place(&path) || on_disk && plan.protected.is_file(&path));
        // Until it is written, somebody may save something there, so that has to be asked again.
        let only_over = item.modified.filter(|_| options.conflict == Conflict::OverwriteOlder);
        let overwrite = options.conflict == Conflict::Overwrite || on_disk && only_over.is_some_and(|modified| is_older(&path, modified));
        if on_disk && !overwrite && options.conflict != Conflict::KeepBoth {
            plan.kept.push(Problem { path: item.path.clone(), reason: tr("같은 이름의 파일이 이미 있음", "A file with this name already exists").into() });
            continue;
        }
        let is_replaceable = on_disk && overwrite && !is_input && path.is_file() && !taken.contains(&key(&path));
        // Without knowing what that is, nobody could tell later whether it is still the same.
        let over = if is_replaceable { Seen::at(&path).ok() } else { None };
        let replace = over.is_some();
        if !replace && (on_disk || is_input || taken.contains(&key(&path))) {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let number = numbers.entry(key(&path)).or_insert(2);
            let mut is_free = |p: &Path| !taken.contains(&key(p)) && (fresh || !disk.is_occupied(p) && !plan.protected.is_place(p));
            path = 'found: {
                for _ in 0..MOST_NUMBERS {
                    let other = path.with_file_name(names::numbered(&name, true, *number, 0));
                    *number += 1;
                    if is_free(&other) {
                        break 'found other;
                    }
                    if control.is_some_and(|c| c.is_cancelled()) {
                        return Err(Error::Cancelled);
                    }
                }
                return Err(Error::Other(trf!("같은 이름의 파일이 너무 많아서 새 이름을 정하지 못했습니다.\n{name}", "No new name could be found because too many files have the same name.\n{name}")));
            };
        }
        // Whoever moves the folder expects to have everything.
        if plan.new_folder.as_ref().is_some_and(|folder| path == *folder || !path.starts_with(folder)) {
            return Err(Error::Other(trf!("결과 폴더 밖에 저장될 파일이 있어서 풀지 않았습니다.\n{}", "Nothing was extracted because a file would end up outside of the destination folder.\n{}", item.path)));
        }
        taken.insert(key(&path));
        if let Some(link) = &item.link {
            plan.links.push(PendingLink { index: item.index, name: item.path.clone(), path, replace, only_over, over, link: link.clone() });
            continue;
        }
        let size = possible_size(info, item);
        plan.bytes = plan.bytes.saturating_add(size.unwrap_or(0));
        let harmless = !risky_link && is_harmless(&names::extension(&path.to_string_lossy()));
        plan.entries.insert(
            item.index,
            Entry {
                index: item.index,
                path,
                replace,
                only_over,
                over,
                size,
                times: Times::of(item, options),
                attributes: if options.temporary { 0 } else { item.attributes },
                mark: mark && (options.marks == Marks::All || !harmless),
            },
        );
    }
    plan.output = match (&plan.new_folder, single_file) {
        (Some(folder), _) => folder.clone(),
        (None, Some(file)) => file,
        // Flat extraction: point at the item itself when there is only one.
        (None, None) => match selected.first() {
            Some((_, parts)) if selected.iter().all(|(_, p)| p[0] == parts[0]) => {
                let first = plan.entries.values().next().filter(|_| parts.len() == 1 && plan.entries.len() == 1);
                first.map_or_else(|| destination.join(&parts[0]), |e| e.path.clone())
            }
            _ => destination.clone(),
        },
    };
    plan.folders = folders;
    Ok(plan)
}

impl Plan {
    /// Takes out what the disk could not hold even if it was empty. Everything else can still be extracted.
    fn take_too_large(&mut self, most: Option<u64>) -> Vec<Entry> {
        let Some(most) = most else { return Vec::new() };
        let too_large: Vec<Entry> = self.entries.extract_if(|_, entry| entry.size.is_some_and(|size| size > most)).map(|(_, entry)| entry).collect();
        if !too_large.is_empty() {
            self.bytes = self.entries.values().filter_map(|entry| entry.size).fold(0, u64::saturating_add);
        }
        too_large
    }
}

/// How large the file is as far as anybody knows. A gzip file says that in its last bytes, and if something else follows it, those can say
/// anything.
fn possible_size(info: &ArchiveInfo, item: &Item) -> Option<u64> {
    /// Nothing can be compressed better than that.
    const MOST: u64 = 1032;
    item.size.filter(|size| info.handler_name() != "gzip" || size / MOST <= info.packed_size)
}

/// Whether an existing file is older than the one in the archive, which is from `modified`. Some formats only count every other second.
fn is_older(path: &Path, modified: u64) -> bool {
    const TWO_SECONDS: u64 = 20_000_000;
    let existing = path.symlink_metadata().map(|m| Stamp::of(&m).modified).unwrap_or(u64::MAX);
    modified > existing.saturating_add(TWO_SECONDS)
}

/// Pictures, video, sound and text cannot run code, so they do not need the download mark. (Tables can: a CSV file may
/// bring formulas along, and Excel is only careful with marked ones.)
fn is_harmless(extension: &str) -> bool {
    matches!(
        extension,
        "jpg" | "jpeg" | "jfif" | "png" | "gif" | "webp" | "bmp" | "avif" | "heic" | "tif" | "tiff" | "psd" | "clip"
            | "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "ts" | "mp3" | "flac" | "wav" | "ogg" | "m4a" | "opus"
            | "txt" | "srt" | "smi" | "ass" | "vtt" | "nfo" | "log" | "json" | "ttf" | "otf" | "woff" | "woff2"
    )
}

/// Contents of the "downloaded from the internet" mark, if the archive carries one.
fn read_download_mark(archive: &Path) -> Option<Vec<u8>> {
    let data = fs::read(mark_of(archive)).ok().filter(|d| d.len() < 8192)?;
    let text = String::from_utf8_lossy(&data).to_lowercase();
    let zone = text.split("zoneid=").nth(1)?.trim_start().chars().next()?;
    matches!(zone, '3' | '4').then_some(data)
}

// ---- writing ----

/// Files up to this size are collected in memory and written by the pool.
const SMALL_FILE: usize = 1 << 20;
const WRITE_CHUNK: usize = 1 << 20;
/// So many chunks of a large file go around between whoever decompresses it and the thread that writes it.
const PIPE_CHUNKS: usize = 3;
/// For files that are known to be smaller, a thread of their own is not worth it.
const PIPE_FROM: u64 = 4 << 20;

/// Why an existing file is still there.
const NOT_REPLACED: Text = Text("압축파일이 손상되어 이미 있는 파일을 바꾸지 않았음", "The existing file was not replaced because the archive is damaged");

struct Task {
    index: u32,
    /// The verdict of 7-Zip. Damaged files are written as well.
    good: bool,
    data: Finished,
}

enum Finished {
    Small(Vec<u8>),
    Large(File, PathBuf, Written),
}

/// What was written into a file.
#[derive(Clone, Copy)]
struct Written {
    size: u64,
    /// Its checksum, if it is to replace another file. It is only needed if that one has to be closed before, see [`Own::prove`].
    sum: Option<u32>,
}

impl Written {
    fn of(data: &[u8], entry: &Entry) -> Written {
        let mut sum = entry.replace.then(Crc::default);
        sum.iter_mut().for_each(|sum| sum.update(data));
        Written { size: data.len() as u64, sum: sum.map(Crc::value) }
    }
}

/// A finished file that waits until it may replace another one.
struct Waiting {
    index: u32,
    own: Own,
    size: u64,
}

#[derive(Default)]
struct Queue {
    tasks: VecDeque<Task>,
    /// What the tasks and the pipes hold in memory.
    bytes: usize,
    /// The share of the pipes.
    piped: usize,
    closed: bool,
}

/// State shared by the decompression workers and the writer threads.
struct Shared {
    entries: HashMap<u32, Entry>,
    progress: Arc<Progress>,
    mark: Option<Vec<u8>>,
    queue: Mutex<Queue>,
    wake_writer: Condvar,
    wake_producer: Condvar,
    queue_limit: usize,
    /// Windows gave no thread for writing, so whoever decompresses also writes.
    no_writers: AtomicBool,
    fatal: Mutex<Option<Error>>,
    /// By item, because more than one thing can go wrong with a file.
    failures: Mutex<BTreeMap<u32, Problem>>,
    /// Complete and intact files.
    written: AtomicU64,
    /// How much is in those.
    bytes: AtomicU64,
    /// The same files by item.
    succeeded: Mutex<HashSet<u32>>,
    /// Every file and link that is there now, also the damaged ones.
    made: Mutex<HashMap<u32, Made>>,
    /// Files that will not be finished, and that could not be deleted right away.
    unfinished: Mutex<Vec<Own>>,
    /// Finished files that are to replace others. If this is there, they have to wait until everything has been read, because only then it
    /// is known whether any of it is right. See [`Shared::replace_all`].
    waiting: Option<Mutex<Vec<Waiting>>>,
    /// So many of them stay open here meanwhile. All others have to be found again after that, or they do not replace anything.
    most_held: usize,
    /// How often somebody has waited for a file in vain since that was worth it the last time.
    in_vain: AtomicU32,
    /// Of the files that are only left out if they are junk: how they begin.
    starts: HashMap<u32, Arc<FileStart>>,
    protected: Protected,
    /// Large files have their real name from the beginning. Not every server lets anybody rename them, and nobody would want to lose all of
    /// them because of that.
    names_first: bool,
    /// How large a file can get where all of them go, see [`util::max_file_size`].
    most: Option<u64>,
    /// The first file that could not be written, and why.
    write_failure: Mutex<Option<Error>>,
    /// Something could not be read.
    misread: AtomicBool,
    /// Something follows the only file. Nobody has looked yet what that is.
    is_followed: AtomicBool,
    /// Damaged files of which something is left.
    salvaged: AtomicU64,
    /// At least one encrypted file came out right.
    password_proven: AtomicBool,
    /// Encrypted data came out as garbage, which is all that some formats tell about a wrong password.
    garbled: AtomicBool,
    /// The format recognizes most wrong passwords by itself.
    checks_password: bool,
}

impl Shared {
    fn new(entries: HashMap<u32, Entry>, progress: Arc<Progress>) -> Shared {
        Shared {
            entries,
            progress,
            mark: None,
            queue: Mutex::default(),
            wake_writer: Condvar::new(),
            wake_producer: Condvar::new(),
            queue_limit: (util::memory().1 / 8).clamp(32 << 20, 256 << 20) as usize,
            no_writers: AtomicBool::new(false),
            fatal: Mutex::new(None),
            failures: Mutex::default(),
            written: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            succeeded: Mutex::default(),
            made: Mutex::default(),
            unfinished: Mutex::default(),
            waiting: None,
            most_held: MOST_HELD,
            in_vain: AtomicU32::new(0),
            starts: HashMap::new(),
            protected: Protected::default(),
            names_first: false,
            most: None,
            write_failure: Mutex::default(),
            misread: AtomicBool::new(false),
            is_followed: AtomicBool::new(false),
            salvaged: AtomicU64::new(0),
            password_proven: AtomicBool::new(false),
            garbled: AtomicBool::new(false),
            checks_password: false,
        }
    }

    /// The first error counts, except that nobody wants to hear about damage after cancelling.
    fn stop(&self, error: Error) {
        let mut fatal = lock(&self.fatal);
        if self.progress.control.is_cancelled() {
            *fatal = Some(Error::Cancelled);
        } else if fatal.is_none() {
            *fatal = Some(error);
        }
        drop(fatal);
        self.wake_producer.notify_all();
        self.wake_writer.notify_all();
    }

    fn stopped(&self) -> Option<Error> {
        lock(&self.fatal).clone()
    }

    /// Everything goes away again, so nothing may take the place of an existing file any more. After damage, what was read
    /// until then stays.
    fn is_given_up(&self) -> bool {
        self.progress.control.is_cancelled() || self.stopped().is_some_and(|e| e != Error::Corrupt)
    }

    /// The first reason explains the ones after it.
    fn fail(&self, entry: &Entry, reason: &str) {
        let path = entry.path.to_string_lossy().into_owned();
        lock(&self.failures).entry(entry.index).or_insert_with(|| Problem { path, reason: reason.to_string() });
    }

    /// The disk has room, but not for a file of this size. All others can still be extracted.
    fn too_large(&self, entry: &Entry) {
        let error = || Error::Other(trf!("FAT32 드라이브에는 4 GB 이상인 파일을 저장할 수 없습니다. exFAT나 NTFS 드라이브에 푸세요.\n{}", "A FAT32 drive cannot hold files of 4 GB or more. Extract to an exFAT or NTFS drive instead.\n{}", entry.path.display()));
        lock(&self.write_failure).get_or_insert_with(error);
        self.fail(entry, tr("FAT32 드라이브에는 4 GB 이상인 파일을 저장할 수 없음 (exFAT나 NTFS 드라이브에는 풀 수 있음)", "A FAT32 drive cannot hold files of 4 GB or more (an exFAT or NTFS drive can)"));
    }

    /// A full disk ends the job; anything else only affects this file.
    fn write_error(&self, entry: &Entry, error: &io::Error) {
        if matches!(error.raw_os_error(), Some(DISK_FULL | HANDLE_DISK_FULL)) {
            let free = util::free_space(&entry.path).unwrap_or(0);
            let done = self.progress.done.load(Ordering::Relaxed);
            let needed = self.progress.total.load(Ordering::Relaxed).saturating_sub(done).max(free + 1);
            self.stop(Error::NoSpace { needed, free });
        } else {
            lock(&self.write_failure).get_or_insert_with(|| Error::io(tr("파일을 저장하지", "save the file"), &entry.path, error));
            self.fail(entry, &os_message(error));
        }
    }

    fn push(&self, task: Task) {
        if self.no_writers.load(Ordering::Relaxed) {
            return self.save(task);
        }
        let size = task.weight();
        let mut queue = lock(&self.queue);
        while queue.bytes > 0 && queue.bytes + size > self.queue_limit && lock(&self.fatal).is_none() {
            let (next, _) = self
                .wake_producer
                .wait_timeout(queue, Duration::from_millis(100))
                .unwrap_or_else(PoisonError::into_inner);
            queue = next;
        }
        queue.bytes += size;
        queue.tasks.push_back(task);
        drop(queue);
        self.wake_writer.notify_one();
    }

    /// Takes memory for a pipe out of what the queue may have. Pipes never wait for it, and half of it is always left for
    /// the small files, so nobody can wait for somebody who is waiting as well.
    fn reserve(self: &Arc<Self>, bytes: usize) -> Option<Reserved> {
        let mut queue = lock(&self.queue);
        if queue.piped + bytes > self.queue_limit / 2 || queue.bytes + bytes > self.queue_limit {
            return None;
        }
        queue.piped += bytes;
        queue.bytes += bytes;
        Some(Reserved { shared: self.clone(), bytes })
    }

    fn writer_loop(&self) {
        loop {
            let mut queue = lock(&self.queue);
            let task = loop {
                if let Some(task) = queue.tasks.pop_front() {
                    break task;
                }
                if queue.closed {
                    return;
                }
                queue = self.wake_writer.wait(queue).unwrap_or_else(PoisonError::into_inner);
            };
            drop(queue);
            let size = task.weight();
            self.save(task);
            lock(&self.queue).bytes -= size;
            self.wake_producer.notify_all();
        }
    }

    /// Puts a finished file where it belongs.
    fn save(&self, task: Task) {
        // Everything is decompressed long before the last file is written.
        if !self.progress.control.proceed() {
            self.stop(Error::Cancelled);
        }
        let entry = &self.entries[&task.index];
        let is_given_up = self.is_given_up();
        let result = match task.data {
            Finished::Small(_) if is_given_up => Ok(()),
            Finished::Small(data) => self.create(entry, false).and_then(|(mut file, path)| match file.write_all(&data) {
                Ok(()) => self.finish(entry, file, path, Written::of(&data, entry), task.good),
                Err(e) => {
                    self.discard(file, path);
                    Err(e)
                }
            }),
            Finished::Large(file, path, written) if is_given_up => {
                if written.sum.is_some() {
                    self.throw_away(Own::keep(file, path, written.sum));
                } else {
                    self.discard(file, path);
                }
                Ok(())
            }
            Finished::Large(file, path, written) => self.finish(entry, file, path, written, task.good),
        };
        if let Err(e) = result {
            self.write_error(entry, &e);
        }
    }

    /// Creates the output file and returns the path it is written to for now. Small files are there in a moment, and there can be very many
    /// of them, so only large ones have to wait for their name.
    fn create(&self, entry: &Entry, is_large: bool) -> io::Result<(File, PathBuf)> {
        let begin = |path: PathBuf, open: fn(&Path) -> io::Result<File>| {
            identity::meanwhile(&path);
            let file = open(&path).or_else(|e| {
                // Someone may have removed an empty folder in the meantime.
                if e.kind() != io::ErrorKind::NotFound {
                    return Err(e);
                }
                fs::create_dir_all(path.parent().unwrap_or(Path::new("")))?;
                open(&path)
            })?;
            Ok((file, path))
        };
        if is_large && !entry.replace && !self.names_first {
            // Where that does not work, it is better to have it with its name from the beginning than not at all.
            if let Ok(begun) = begin(temporary_name(&entry.path), identity::create_movable) {
                return Ok(begun);
            }
        }
        begin(entry.first_path(), if entry.replace { identity::create_kept } else { identity::create_own })
    }

    /// Removes a file that will not be finished.
    fn discard(&self, file: File, path: PathBuf) {
        // As long as it is open here, nobody else can get in the way.
        if identity::delete_open(&file).is_err() {
            self.throw_away(Own::close(file, path));
        }
    }

    /// The same for one that is closed already. If somebody is using it right now, nobody waits for that before everything else is done.
    fn throw_away(&self, mut own: Own) {
        if own.remove().is_err() {
            lock(&self.unfinished).push(own);
        }
    }

    /// Removes what was still in use then. Returns what stays, and why.
    fn clear_away(&self) -> Vec<Problem> {
        let unfinished = std::mem::take(&mut *lock(&self.unfinished));
        take_back(unfinished)
    }

    fn finish(&self, entry: &Entry, file: File, path: PathBuf, written: Written, good: bool) -> io::Result<()> {
        if let Some(waiting) = self.waiting.as_ref().filter(|_| entry.replace) {
            // As long as it was not closed, nobody else can keep it from going away again.
            if lock(waiting).len() >= self.most_held && !Own::can_be_found(&file) {
                self.throw_away(Own::keep(file, path, written.sum));
                self.too_many(entry);
                self.progress.files_done.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            self.put_mark(entry, &file, &path);
            put_times(entry, &file);
            let mut own = Own::keep(file, path, written.sum);
            let mut waiting = lock(waiting);
            // Others may have finished some in the meantime.
            if waiting.len() < self.most_held || own.let_go() {
                waiting.push(Waiting { index: entry.index, own, size: written.size });
            } else {
                drop(waiting);
                self.throw_away(own);
                self.too_many(entry);
            }
        } else {
            let made = self.complete(entry, file, path, written.sum)?;
            self.count(entry, made, written.size, good);
        }
        self.progress.files_done.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// It would have to stay open until everything has been read, and there is no end to how many of them there can be.
    fn too_many(&self, entry: &Entry) {
        let most = util::format_count(self.most_held as u64);
        let reason = trf!("덮어쓸 파일이 {most}개보다 많은데, 이 드라이브에서는 그보다 많이 붙잡아 둘 수 없어서 이미 있는 파일을 바꾸지 않았음", "The existing file was not replaced because there are more than {most} files to replace, and no more can be held on to on this drive");
        lock(&self.write_failure).get_or_insert_with(|| Error::Other(reason.clone()));
        self.fail(entry, &reason);
    }

    fn count(&self, entry: &Entry, made: Made, size: u64, good: bool) {
        lock(&self.made).insert(entry.index, made);
        if good {
            self.written.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(size, Ordering::Relaxed);
            lock(&self.succeeded).insert(entry.index);
        } else {
            self.salvaged.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Puts all files that have been waiting for it in the place of the existing ones, now that everything has been read. If something was
    /// wrong with it, the existing ones stay, and the others go away again.
    fn replace_all(&self) {
        let waiting = self.waiting.as_ref().map(|waiting| std::mem::take(&mut *lock(waiting)));
        for Waiting { index, own, size } in waiting.into_iter().flatten() {
            let entry = &self.entries[&index];
            if !self.progress.control.proceed() {
                self.stop(Error::Cancelled);
            }
            if self.stopped().is_some() {
                self.throw_away(own);
                self.fail(entry, NOT_REPLACED.get());
                continue;
            }
            match self.settle(entry, own) {
                Ok(made) => self.count(entry, made, size, true),
                Err(e) => self.write_error(entry, &e),
            }
        }
    }

    /// Writing it touches the modification time, so it comes before that.
    fn put_mark(&self, entry: &Entry, file: &File, path: &Path) {
        if let (true, Some(mark)) = (entry.mark, &self.mark) {
            // If somebody has moved the file or deleted it meanwhile, there would be a second one with nothing but the mark.
            let place = if path == entry.path { Some(path.to_path_buf()) } else { identity::path_of(file).or_else(|| path.exists().then(|| path.to_path_buf())) };
            let _ = place.map(|place| fs::write(mark_of(&place), mark));
        }
    }

    /// Everything that is still to be done once the contents are there. For `sum`, see [`Written`].
    fn complete(&self, entry: &Entry, file: File, path: PathBuf, sum: Option<u32>) -> io::Result<Made> {
        let has_name = path == entry.path;
        self.put_mark(entry, &file, &path);
        let name = match has_name {
            true => Some(path.clone()),
            false if entry.replace => None,
            false => self.name(&entry.path, |name| identity::name_open(&file, name)).ok(),
        };
        // If another file had this name a moment ago, Windows has given its time of creation to this one, so all of that comes after the name.
        put_times(entry, &file);
        let Some(path) = name else {
            if entry.replace {
                return self.settle(entry, Own::keep(file, path, sum));
            }
            let mut own = Own::close(file, path);
            own.sum = sum;
            return self.settle(entry, own);
        };
        let seen = Seen::of_file(&file).ok();
        drop(file);
        Ok(Made { path, seen, replaced: false })
    }

    /// Puts a finished file in the place of an existing one, unless there is another archive of this job by now, or anything else that was
    /// not there before. Then it gets a name of its own, and so does one that is new. If neither works, it goes away again.
    fn settle(&self, entry: &Entry, mut finished: Own) -> io::Result<Made> {
        match self.place(entry, &mut finished) {
            Ok(replaced) => Ok(Made { path: finished.path, seen: finished.seen, replaced }),
            Err(e) => {
                self.throw_away(finished);
                Err(e)
            }
        }
    }

    /// Like [`when_free`]. The more often somebody has waited in vain, the sooner it is over. Otherwise, all of the waiting together could
    /// take longer than the job.
    fn when_free<T>(&self, mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        let (mut attempts, in_vain) = (0, self.in_vain.load(Ordering::Relaxed));
        let result = in_retries(MOST_RETRIES.saturating_sub(in_vain).max(1), || {
            attempts += 1;
            if self.is_given_up() { Err(io::ErrorKind::Interrupted.into()) } else { work() }
        });
        match &result {
            Ok(_) if attempts > 1 => self.in_vain.store(0, Ordering::Relaxed),
            Err(e) if util::is_in_use(e) => drop(self.in_vain.fetch_add(1, Ordering::Relaxed)),
            _ => {}
        }
        result
    }

    /// Whether it has replaced a file.
    fn place(&self, entry: &Entry, finished: &mut Own) -> io::Result<bool> {
        let result = self.place_as_it_is(entry, finished);
        // After that, others may have got at both files, so everything is looked at once more.
        if result.is_err() && !self.is_given_up() && finished.step_back() { self.place_as_it_is(entry, finished) } else { result }
    }

    fn place_as_it_is(&self, entry: &Entry, finished: &mut Own) -> io::Result<bool> {
        let path = &entry.path;
        self.when_free(|| {
            identity::meanwhile(path);
            finished.prove(|| self.progress.control.proceed() && !self.is_given_up())
        })?;
        for way in [Way::Newer, Way::Older].into_iter().filter(|_| entry.replace) {
            identity::meanwhile(path);
            let is_input = self.protected.holds(path);
            // Whatever has happened since the plan was made, or since the newer way did not work, this is the last chance to find out.
            if self.is_given_up() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if is_input {
                break;
            }
            if entry.only_over.is_some_and(|modified| !is_older(path, modified)) && !matches!(names::is_occupied(path), Ok(false)) {
                return Err(io::Error::other(tr("푸는 동안 다른 곳에서 새로 저장해서 덮어쓰지 않았음", "Not replaced because something else saved it again during extraction")));
            }
            // If it is gone, there is nothing left to replace either.
            if entry.over.is_some_and(|over| !Seen::at(path).is_ok_and(|now| over.is_still(&now))) {
                break;
            }
            // If that one is a link, only the link goes.
            util::clear_read_only(path);
            let result = finished.rename(path, Some(way));
            if result.is_ok() || way == Way::Older {
                return result.map(|_| true);
            }
        }
        self.name(path, |name| finished.rename(name, None)).map(|_| false)
    }

    /// Lets `rename` give a finished file the name of `path`, or the next one that is free. Returns which one it is.
    fn name(&self, path: &Path, mut rename: impl FnMut(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let is_taken = |name: &str| {
            let other = path.with_file_name(name);
            Ok(self.protected.is_place(&other) || names::is_occupied(&other)?)
        };
        let mut attempts = 0;
        loop {
            let free = names::free_name(&name, true, 0, Some(&self.progress.control), is_taken).map_err(|e| io::Error::other(e.to_string()))?;
            let other = path.with_file_name(free);
            let result = self.when_free(|| {
                identity::meanwhile(&other);
                rename(&other)
            });
            attempts += 1;
            match result {
                // Somebody was faster.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 10 => {}
                result => return result.map(|_| other),
            }
        }
    }

    /// Writes a file that is like the `original` at `source`, apart from its name.
    fn copy(&self, entry: Entry, source: &Path, original: &File) -> io::Result<Made> {
        let mark = self.mark.is_some() && File::open(mark_of(source)).is_ok();
        let mut source = self.when_free(|| {
            identity::meanwhile(source);
            identity::hold_found(original, source)
        })?;
        let meta = source.metadata()?;
        // A small archive can ask for many copies of a large file.
        if util::free_space(&entry.path).is_some_and(|free| free < meta.len()) {
            return Err(io::Error::from_raw_os_error(DISK_FULL));
        }
        let Stamp { attributes, created, accessed, modified } = Stamp::of(&meta);
        let times = Times { created: Some(created), accessed: Some(accessed), modified: Some(modified) };
        let entry = Entry { times, attributes, mark, ..entry };
        let is_large = meta.len() > SMALL_FILE as u64;
        let (mut file, path) = self.create(&entry, is_large)?;
        if is_large {
            let _ = file::preallocate(&file, meta.len());
        }
        match self.copy_all(&mut source, &mut file) {
            Ok(sum) => self.complete(&entry, file, path, Some(sum)),
            Err(e) => {
                self.discard(file, path);
                Err(e)
            }
        }
    }

    /// Returns the checksum of all of it.
    fn copy_all(&self, source: &mut File, file: &mut File) -> io::Result<u32> {
        let mut chunk = util::try_vec(WRITE_CHUNK).ok_or(io::ErrorKind::OutOfMemory)?;
        let mut sum = Crc::default();
        loop {
            if !self.progress.control.proceed() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match source.read(&mut chunk)? {
                0 => return Ok(sum.value()),
                count => {
                    file.write_all(&chunk[..count])?;
                    sum.update(&chunk[..count]);
                }
            }
        }
    }

    /// Where an intact file is.
    fn place_of(&self, index: u32) -> Option<PathBuf> {
        lock(&self.made).get(&index).map(|made| made.path.clone()).or_else(|| Some(self.entries.get(&index)?.path.clone()))
    }
}

impl Task {
    /// Share of the queue.
    fn weight(&self) -> usize {
        match &self.data {
            Finished::Small(data) => data.len().max(4096),
            Finished::Large(..) => 4096,
        }
    }
}

/// See [`Shared::reserve`].
struct Reserved {
    shared: Arc<Shared>,
    bytes: usize,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let mut queue = lock(&self.shared.queue);
        queue.piped -= self.bytes;
        queue.bytes -= self.bytes;
        drop(queue);
        self.shared.wake_producer.notify_all();
    }
}

struct CloseQueue<'a>(&'a Shared);

impl Drop for CloseQueue<'_> {
    fn drop(&mut self) {
        lock(&self.0.queue).closed = true;
        self.0.wake_writer.notify_all();
    }
}

/// For a file that will be at `path` once it is finished.
fn temporary_name(path: &Path) -> PathBuf {
    path.with_file_name(format!("~dz-{}.tmp", util::unique_id()))
}

/// Where a file has its "downloaded from the internet" mark.
fn mark_of(path: &Path) -> PathBuf {
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    stream.into()
}

/// In the ticks that Windows counts.
fn now() -> u64 {
    const FROM_1601_TO_1970: u64 = 116_444_736_000_000_000;
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    FROM_1601_TO_1970 + (since.as_nanos() / 100) as u64
}

fn put_times(entry: &Entry, file: &File) {
    // Left to itself, Windows would still change the other time when the file is closed.
    let modified = Some(entry.times.modified.filter(|t| (1..i64::MAX as u64).contains(t)).unwrap_or_else(now));
    apply_metadata(file, Times { modified, ..entry.times }, entry.attributes);
}

/// Best effort: a file system without these attributes still gets the data.
fn apply_metadata(file: &File, times: Times, attributes: u32) {
    // READONLY | HIDDEN | SYSTEM | ARCHIVE
    const KEEP: u32 = 0x1 | 0x2 | 0x4 | 0x20;
    let ticks = |t: Option<u64>| t.filter(|t| *t < i64::MAX as u64).unwrap_or(0) as i64;
    let _ = file::set_stamp(file, ticks(times.created), ticks(times.accessed), ticks(times.modified), attributes & KEEP);
}

/// Writes the chunks of one large file in their order while the next ones are still being decompressed.
struct Pipe {
    full: mpsc::Sender<Vec<u8>>,
    /// Chunks that have been written come back to be filled again.
    empty: mpsc::Receiver<Vec<u8>>,
    /// How many more chunks there may be.
    spare: usize,
    /// Tells whether everything was written. If not, and without an error, the job was given up.
    thread: JoinHandle<io::Result<bool>>,
    /// Comes last, because the memory has to be free before others may have it.
    _reserved: Reserved,
}

impl Pipe {
    /// `None` if there is not enough memory or no thread. Then whoever decompresses also writes.
    fn start(shared: &Arc<Shared>, file: &File, pending: &mut Vec<u8>) -> Option<Pipe> {
        if shared.no_writers.load(Ordering::Relaxed) {
            return None;
        }
        // What a small file has collected before it became a large one can take more room than a chunk.
        let reserved = shared.reserve(pending.capacity().max(WRITE_CHUNK) + (PIPE_CHUNKS - 1) * WRITE_CHUNK)?;
        pending.try_reserve_exact(WRITE_CHUNK.saturating_sub(pending.len())).ok()?;
        let second = new_chunk()?;
        // Both write to the same position, and the file is not closed before the last of them is gone.
        let own = file.try_clone().ok()?;
        let ((full, to_write), (written, empty)) = (mpsc::channel(), mpsc::channel());
        written.send(second).ok()?;
        let job = shared.clone();
        let thread = std::thread::Builder::new().spawn(move || Pipe::write_all(&job, own, to_write, written)).ok()?;
        Some(Pipe { full, empty, spare: PIPE_CHUNKS - 2, thread, _reserved: reserved })
    }

    fn write_all(shared: &Shared, mut file: File, to_write: mpsc::Receiver<Vec<u8>>, written: mpsc::Sender<Vec<u8>>) -> io::Result<bool> {
        for mut chunk in to_write {
            if shared.is_given_up() {
                return Ok(false);
            }
            file.write_all(&chunk)?;
            chunk.clear();
            // Nobody needs it any more after the last one.
            let _ = written.send(chunk);
        }
        Ok(true)
    }

    /// Hands over a full chunk for an empty one. `None` if the thread has stopped, and [`Pipe::close`] tells why.
    fn exchange(&mut self, chunk: Vec<u8>) -> Option<Vec<u8>> {
        self.full.send(chunk).ok()?;
        if let Ok(chunk) = self.empty.try_recv() {
            return Some(chunk);
        }
        if self.spare > 0 {
            self.spare -= 1;
            if let Some(chunk) = new_chunk() {
                return Some(chunk);
            }
        }
        self.empty.recv().ok()
    }

    /// Waits until the thread is done with what it has got. After that, nobody else has the file.
    fn close(self) -> io::Result<bool> {
        drop(self.full);
        let unexpected = || io::Error::other(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred."));
        self.thread.join().unwrap_or_else(|_| Err(unexpected()))
    }
}

/// `None` if Windows has no more memory to give.
fn new_chunk() -> Option<Vec<u8>> {
    let mut chunk = Vec::new();
    chunk.try_reserve_exact(WRITE_CHUNK).ok()?;
    Some(chunk)
}

/// A file that is written while it is decompressed.
struct LargeFile {
    file: File,
    path: PathBuf,
    /// Comes after everything that was written or handed over.
    pending: Vec<u8>,
    pipe: Option<Pipe>,
    /// How much there is of it so far, together with what is pending.
    length: u64,
    /// The same for [`Written::sum`].
    sum: Option<Crc>,
}

impl LargeFile {
    /// False if the job was given up in the meantime. After that or an error, the file has to be discarded.
    fn write(&mut self, shared: &Arc<Shared>, size: Option<u64>, mut data: &[u8]) -> io::Result<bool> {
        self.length += data.len() as u64;
        self.sum.iter_mut().for_each(|sum| sum.update(data));
        // Not every archive tells the right size, or any at all.
        if shared.most.is_some_and(|most| self.length > most) {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if self.pending.len() + data.len() < WRITE_CHUNK {
            self.pending.extend_from_slice(data);
            return Ok(true);
        }
        if self.pipe.is_none() && size.is_none_or(|size| size >= PIPE_FROM) {
            self.pipe = Pipe::start(shared, &self.file, &mut self.pending);
        }
        let Some(pipe) = &mut self.pipe else {
            self.file.write_all(&self.pending)?;
            self.pending.clear();
            if data.len() >= WRITE_CHUNK / 2 {
                self.file.write_all(data)?;
            } else {
                self.pending.extend_from_slice(data);
            }
            return Ok(true);
        };
        while !data.is_empty() {
            let (now, later) = data.split_at(data.len().min(WRITE_CHUNK - self.pending.len()));
            self.pending.extend_from_slice(now);
            data = later;
            if self.pending.len() == WRITE_CHUNK {
                match pipe.exchange(std::mem::take(&mut self.pending)) {
                    Some(empty) => self.pending = empty,
                    None => return self.close_pipe(),
                }
            }
        }
        Ok(true)
    }

    /// The same for what is still pending. Returns once all of it is in the file.
    fn flush(&mut self) -> io::Result<bool> {
        let pending = std::mem::take(&mut self.pending);
        match &self.pipe {
            // If the thread has stopped already, closing tells why.
            Some(pipe) => drop(pipe.full.send(pending)),
            None => self.file.write_all(&pending)?,
        }
        self.close_pipe()
    }

    fn close_pipe(&mut self) -> io::Result<bool> {
        self.pipe.take().map_or(Ok(true), Pipe::close)
    }

    /// Removes the file as soon as nobody writes to it any more. Returns what went wrong until then.
    fn discard(mut self, shared: &Shared) -> io::Result<bool> {
        self.pending = Vec::new();
        let result = self.close_pipe();
        shared.discard(self.file, self.path);
        result
    }
}

enum Output {
    Small(Vec<u8>),
    Large(LargeFile),
    /// The file could not be written; the rest of its data is dropped.
    Broken,
}

struct FileTarget {
    shared: Arc<Shared>,
    index: u32,
    output: Mutex<Output>,
}

impl Drop for FileTarget {
    /// Whatever is still here was given up by 7-Zip in the middle, without a verdict.
    fn drop(&mut self) {
        let output = self.output.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Output::Large(large) = std::mem::replace(output, Output::Broken) {
            let _ = large.discard(&self.shared);
        }
    }
}

impl FileTarget {
    fn entry(&self) -> &Entry {
        &self.shared.entries[&self.index]
    }

    fn open_large(&self, start: Vec<u8>) -> Output {
        let entry = self.entry();
        match self.shared.create(entry, true) {
            Ok((file, path)) => {
                if let Some(size) = entry.size.filter(|s| *s > start.len() as u64) {
                    let _ = file::preallocate(&file, size);
                }
                let written = Written::of(&start, entry);
                Output::Large(LargeFile { file, path, length: written.size, sum: written.sum.map(Crc::from_value), pending: start, pipe: None })
            }
            Err(e) => {
                self.shared.write_error(entry, &e);
                Output::Broken
            }
        }
    }

    /// Removes a file that will not be finished, because of what `result` says or for another reason.
    fn give_up(&self, large: LargeFile, result: io::Result<bool>) {
        // As soon as the file is gone, there is room again.
        let (length, most) = (large.length, self.shared.most);
        let free = most.and_then(|_| util::free_space(&self.entry().path));
        let closed = large.discard(&self.shared);
        match result.and_then(|is_all| Ok(is_all && closed?)) {
            Ok(true) => {}
            // Usually everybody knows already, but somebody may have cancelled just now.
            Ok(false) => self.shared.stop(Error::Cancelled),
            Err(e) if util::is_size_limit(&e, length, most, free) => self.shared.too_large(self.entry()),
            Err(e) => self.shared.write_error(self.entry(), &e),
        }
    }
}

impl Target for FileTarget {
    fn write(&self, data: &[u8]) -> Result<()> {
        let mut output = lock(&self.output);
        if let Output::Small(buffer) = &mut *output {
            if buffer.len() + data.len() <= SMALL_FILE {
                buffer.extend_from_slice(data);
                return Ok(());
            }
            let start = std::mem::take(buffer);
            *output = self.open_large(start);
        }
        let result = match &mut *output {
            Output::Large(large) => large.write(&self.shared, self.entry().size, data),
            _ => Ok(true),
        };
        if !matches!(result, Ok(true)) {
            if let Output::Large(large) = std::mem::replace(&mut *output, Output::Broken) {
                self.give_up(large, result);
            }
        }
        match self.shared.stopped() {
            Some(fatal) => Err(fatal),
            None => Ok(()),
        }
    }
}

/// The first bytes of a file that is not written.
#[derive(Default)]
struct FileStart {
    bytes: Mutex<Vec<u8>>,
    /// All of it went by without an error.
    good: AtomicBool,
}

impl FileStart {
    /// What a Mac writes next to a file on a disk that is not its own.
    fn is_junk(&self) -> bool {
        let bytes = lock(&self.bytes);
        self.good.load(Ordering::Relaxed) && (bytes.is_empty() || bytes.starts_with(&names::APPLE_DOUBLE))
    }
}

impl Target for FileStart {
    fn write(&self, data: &[u8]) -> Result<()> {
        let mut bytes = lock(&self.bytes);
        let room = names::APPLE_DOUBLE.len() - bytes.len();
        bytes.extend_from_slice(&data[..data.len().min(room)]);
        Ok(())
    }
}

/// Connects one decompression pass to the shared state.
struct DiskSink {
    shared: Arc<Shared>,
    encrypted: Arc<HashSet<u32>>,
    /// The pass covers the whole job, so 7-Zip's own total is the right one.
    whole: bool,
    completed: AtomicU64,
    current: Mutex<Option<Arc<FileTarget>>>,
}

impl Sink for DiskSink {
    fn begin(&self, index: u32) -> Result<Option<Arc<dyn Target>>> {
        *lock(&self.current) = None;
        let Some(entry) = self.shared.entries.get(&index) else {
            return Ok(self.shared.starts.get(&index).map(|start| start.clone() as Arc<dyn Target>));
        };
        if let Some(name) = entry.path.file_name() {
            self.shared.progress.set_current(&name.to_string_lossy());
        }
        let known = entry.size.unwrap_or(0) as usize;
        let target = Arc::new(FileTarget { shared: self.shared.clone(), index, output: Mutex::new(Output::Broken) });
        let output = if known > SMALL_FILE {
            target.open_large(Vec::with_capacity(WRITE_CHUNK))
        } else {
            Output::Small(Vec::with_capacity(known))
        };
        *lock(&target.output) = output;
        if let Some(fatal) = self.shared.stopped() {
            return Err(fatal);
        }
        *lock(&self.current) = Some(target.clone());
        Ok(Some(target))
    }

    fn end(&self, index: u32, result: i32) -> Result<()> {
        let good = matches!(result, op_result::OK | op_result::DATA_AFTER_END);
        if result == op_result::DATA_AFTER_END {
            self.shared.is_followed.store(true, Ordering::Relaxed);
        }
        let Some(target) = lock(&self.current).take() else {
            if let Some(start) = self.shared.starts.get(&index) {
                start.good.store(good, Ordering::Relaxed);
            }
            return Ok(());
        };
        let entry = target.entry();
        let encrypted = self.encrypted.contains(&index);
        if encrypted {
            let garbled = matches!(result, op_result::DATA_ERROR | op_result::CRC_ERROR);
            if good {
                self.shared.password_proven.store(true, Ordering::Relaxed);
            } else if garbled {
                self.shared.garbled.store(true, Ordering::Relaxed);
            }
            let wrong = result == op_result::WRONG_PASSWORD || garbled && !self.shared.checks_password;
            if wrong && !self.shared.password_proven.load(Ordering::Relaxed) {
                self.shared.stop(Error::WrongPassword);
                return Err(Error::WrongPassword);
            }
        }
        let output = std::mem::replace(&mut *lock(&target.output), Output::Broken);
        if !good {
            self.shared.misread.store(true, Ordering::Relaxed);
            self.shared.fail(entry, describe_result(result));
        }
        match output {
            // An existing file is only replaced by an intact one.
            Output::Large(large) if !good && entry.replace => target.give_up(large, Ok(true)),
            Output::Small(_) if !good && entry.replace => {}
            Output::Small(data) if good || !data.is_empty() => {
                self.shared.push(Task { index, good, data: Finished::Small(data) });
            }
            Output::Large(mut large) => match large.flush() {
                Ok(true) => {
                    let written = Written { size: large.length, sum: large.sum.map(Crc::value) };
                    self.shared.push(Task { index, good, data: Finished::Large(large.file, large.path, written) });
                }
                result => target.give_up(large, result),
            },
            Output::Small(_) | Output::Broken => {}
        }
        match self.shared.stopped() {
            Some(fatal) => Err(fatal),
            None => Ok(()),
        }
    }

    fn total(&self, bytes: u64) {
        if self.whole && bytes > 0 {
            self.shared.progress.total.store(bytes, Ordering::Relaxed);
        }
    }

    fn completed(&self, bytes: u64) {
        let before = self.completed.fetch_max(bytes, Ordering::Relaxed);
        if bytes > before {
            self.shared.progress.done.fetch_add(bytes - before, Ordering::Relaxed);
        }
    }

    fn proceed(&self) -> bool {
        self.shared.progress.control.proceed() && lock(&self.shared.fatal).is_none()
    }
}

// ---- scheduling ----

/// Splits the work into passes that can run at the same time. `total` is how many bytes come out of all of it.
fn split_work(info: &ArchiveInfo, total: u64, workers: usize, is_wanted: impl Fn(u32) -> bool) -> Vec<Vec<u32>> {
    let wanted = info.items.iter().filter(|i| is_wanted(i.index));
    if workers <= 1 {
        return vec![wanted.map(|i| i.index).collect()];
    }
    if !info.random_access() {
        // One pass per solid block; files without a block are empty.
        let mut blocks: HashMap<Option<u32>, Vec<u32>> = HashMap::new();
        for item in wanted {
            blocks.entry(item.block).or_default().push(item.index);
        }
        let mut passes: Vec<_> = blocks.into_values().collect();
        passes.sort_by_key(|p| p[0]);
        return passes;
    }
    let target = (total / (workers as u64 * 6)).clamp(4 << 20, 64 << 20);
    let mut passes = Vec::new();
    let mut pass = Vec::new();
    let mut bytes = 0u64;
    for item in wanted {
        pass.push(item.index);
        bytes = bytes.saturating_add(item.size.unwrap_or(0));
        if bytes >= target || pass.len() >= 512 {
            passes.push(std::mem::take(&mut pass));
            bytes = 0;
        }
    }
    if !pass.is_empty() {
        passes.push(pass);
    }
    passes
}

fn worker_count(info: &ArchiveInfo, plan: &Plan, destination: &Path) -> usize {
    let cpus = util::cpu_count();
    let files = plan.entries.len();
    // Several readers on one spinning disk only make it seek, and so do several large files that are written at once.
    if files < 2 || (plan.bytes < 8 << 20 && files < 200) || [&info.path, destination].iter().any(|path| util::disk_info(path).rotational) {
        return 1;
    }
    let free = util::memory().1;
    match info.handler_name() {
        "zip" => (cpus / 2).clamp(1, 12),
        "Rar" | "Rar5" if !info.solid => (cpus / 2).min(decoders_in(free, info)).clamp(1, 8),
        "7z" => {
            let blocks: HashSet<u32> =
                info.items.iter().filter(|i| plan.entries.contains_key(&i.index)).filter_map(|i| i.block).collect();
            blocks.len().min(cpus / 4).min(decoders_in(free, info)).clamp(1, 6)
        }
        _ => 1,
    }
}

/// How many decoders fit into half of the free memory. Every one of them allocates the whole dictionary.
fn decoders_in(free: u64, info: &ArchiveInfo) -> usize {
    let dictionary = info.items.iter().filter_map(|i| dictionary_size(&i.method)).max().unwrap_or(64 << 20);
    (free / 2 / dictionary.saturating_add(16 << 20)) as usize
}

/// "LZMA2:26" means 2^26 bytes, "LZMA:48m:lc3" means 48 MB, and so does "PPMD:o6:mem48m". RAR archives say "m3:22" or
/// "v6:m3:32M".
pub(crate) fn dictionary_size(method: &str) -> Option<u64> {
    let is_rar_level = |part: &str| part.len() == 2 && part.starts_with('m') && part.ends_with(|c: char| c.is_ascii_digit());
    let size_of = |coder: &str| {
        let mut parts = coder.split(':');
        let size = match parts.next()? {
            "LZMA" | "LZMA2" => parts.next()?,
            "PPMD" => parts.find_map(|part| part.strip_prefix("mem"))?,
            level if is_rar_level(level) => parts.next()?,
            version if version.starts_with('v') && parts.next().is_some_and(is_rar_level) => parts.next()?,
            _ => return None,
        };
        let digits = size.trim_end_matches(|c: char| !c.is_ascii_digit());
        let number: u64 = digits.parse().ok()?;
        // Nobody has that much memory, so what does not fit is simply as large as possible.
        Some(match size[digits.len()..].to_ascii_lowercase().as_str() {
            "" => u32::try_from(number).ok().and_then(|n| 1u64.checked_shl(n)).unwrap_or(u64::MAX),
            "b" => number,
            "k" => number.saturating_mul(1 << 10),
            "m" => number.saturating_mul(1 << 20),
            "g" => number.saturating_mul(1 << 30),
            _ => return None,
        })
    };
    method.split_whitespace().filter_map(size_of).max()
}

fn run_pass(archive: &Archive, pass: &[u32], shared: &Arc<Shared>, encrypted: &Arc<HashSet<u32>>, whole: bool) -> Result<()> {
    let sink = Arc::new(DiskSink {
        shared: shared.clone(),
        encrypted: encrypted.clone(),
        whole,
        completed: AtomicU64::new(0),
        current: Mutex::new(None),
    });
    archive.run_to_end(pass, false, sink)
}

/// Extracts the ordinary files of a ZIP archive without 7-Zip. Returns what is still to be done.
fn unpack_quickly(index: &ZipIndex, codec: Option<&'static Codec>, passes: &[Vec<u32>], workers: usize, shared: &Arc<Shared>) -> HashSet<u32> {
    let progress = &shared.progress;
    let unpack = |unpacker: &mut Unpacker, index: u32, spot: &Spot| {
        // What may be junk is not written. That is something for the other way.
        if !shared.entries.contains_key(&index) {
            return Ok(false);
        }
        let sink = DiskSink { shared: shared.clone(), encrypted: Arc::default(), whole: false, completed: AtomicU64::new(0), current: Mutex::new(None) };
        if !sink.proceed() {
            return Err(Error::Cancelled);
        }
        let Some(target) = sink.begin(index)? else { return Ok(false) };
        let mut done = 0;
        let result = unpacker.unpack(spot, |data| {
            if !sink.proceed() {
                return Err(Error::Cancelled);
            }
            target.write(data)?;
            done += data.len() as u64;
            progress.done.fetch_add(data.len() as u64, Ordering::Relaxed);
            Ok(())
        })?;
        // Where it could not be written, trying it again does not help.
        if result == op_result::OK || lock(&shared.failures).contains_key(&index) {
            sink.end(index, result)?;
            return Ok(true);
        }
        // 7-Zip begins from the start and finds out what is wrong. Until then, there must be nothing left of this.
        progress.done.fetch_sub(done, Ordering::Relaxed);
        Ok(false)
    };
    // The others stop as soon as they hear about it.
    let unpack = |unpacker: &mut Unpacker, index: u32, spot: &Spot| unpack(unpacker, index, spot).inspect_err(|error| shared.stop(error.clone()));
    index.unpack_each(codec, passes, workers, unpack).unwrap_or_else(|error| {
        shared.stop(error);
        HashSet::new()
    })
}

/// Extracts to disk. On `Err`, nothing this call created is left behind, apart from [`Progress::left`].
pub fn extract(archive: &Archive, options: &ExtractOptions, progress: &Arc<Progress>) -> Result<Outcome> {
    let info = &archive.info;
    let mark = if options.temporary || options.marks == Marks::None { None } else { read_download_mark(&info.path) };
    let mut plan = make_plan(info, options, mark.is_some(), Some(&progress.control))?;
    let most = util::max_file_size(&options.destination);
    let too_large = plan.take_too_large(most);

    if let Some(free) = util::free_space(&options.destination).filter(|free| *free < plan.bytes) {
        return Err(Error::NoSpace { needed: plan.bytes, free });
    }
    progress.start(plan.bytes, plan.entries.len() as u64);

    let created_folders = create_folders(options, &plan)?;
    let kept = std::mem::take(&mut plan.kept);
    let mut workers = worker_count(info, &plan, &options.destination);
    let mut passes = split_work(info, plan.bytes, workers, |index| plan.entries.contains_key(&index) || plan.doubtful.contains(&index));
    let codec = codec::get();
    let quick = ZipIndex::for_job(info, codec, |index| plan.entries.contains_key(&index));
    let shared = Arc::new(Shared {
        mark,
        password_proven: AtomicBool::new(archive.password_proven),
        checks_password: info.handler_name() == "zip",
        starts: plan.doubtful.iter().map(|index| (*index, Arc::default())).collect(),
        protected: std::mem::take(&mut plan.protected),
        names_first: util::is_remote(&options.destination),
        waiting: archive.is_streamed().then(Mutex::default),
        most,
        ..Shared::new(std::mem::take(&mut plan.entries), progress.clone())
    });
    too_large.iter().for_each(|entry| shared.too_large(entry));
    let encrypted: Arc<HashSet<u32>> = Arc::new(info.items.iter().filter(|i| i.encrypted).map(|i| i.index).collect());

    let next = AtomicU64::new(0);
    let work = |archive: &Archive, passes: &[Vec<u32>]| {
        let whole = passes.len() == 1 && quick.is_none();
        while let Some(pass) = passes.get(next.fetch_add(1, Ordering::Relaxed) as usize) {
            if let Err(e) = run_pass(archive, pass, &shared, &encrypted, whole) {
                shared.stop(e);
            }
            if shared.stopped().is_some() {
                return;
            }
        }
    };
    let writers = util::FILE_THREADS;
    let password = archive.password.clone();
    std::thread::scope(|scope| {
        // Lets the writers go home whatever happens from here on, even if a decompression thread panics.
        let _close = CloseQueue(&shared);
        // Short of memory, Windows may give fewer threads than that.
        let start = |_: &usize| std::thread::Builder::new().spawn_scoped(scope, || shared.writer_loop()).is_ok();
        if (0..writers).filter(start).count() == 0 {
            shared.no_writers.store(true, Ordering::Relaxed);
        }
        if let Some(index) = &quick {
            let left = unpack_quickly(index, codec, &passes, workers, &shared);
            if left.is_empty() || shared.stopped().is_some() {
                return;
            }
            let bytes = info.items.iter().filter(|i| left.contains(&i.index)).filter_map(|i| i.size).fold(0, u64::saturating_add);
            // Everybody would have to read the whole list again, and that is not worth it for a few files.
            if bytes < 8 << 20 && left.len() < 200 {
                workers = 1;
            }
            passes = split_work(info, bytes, workers, |index| left.contains(&index));
        }
        let (passes, work) = (&passes, &work);
        std::thread::scope(|scope| {
            for _ in 1..workers.min(passes.len()) {
                // The other workers carry on if this one cannot start.
                let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                    if let Ok(own) = Archive::reopen(info, password.clone(), &progress.control) {
                        work(&own, passes);
                    }
                });
            }
            work(archive, passes);
        });
    });
    shared.replace_all();

    let clean_up = |error: Error| {
        let unfinished = shared.clear_away();
        let made = std::mem::take(&mut *lock(&shared.made));
        progress.leave(remove_output(&created_folders, made.into_values().collect(), unfinished));
        Err(error)
    };
    if progress.control.is_cancelled() {
        return clean_up(Error::Cancelled);
    }
    let (written, salvaged) = (shared.written.load(Ordering::Relaxed), shared.salvaged.load(Ordering::Relaxed));
    if let Some(error) = shared.stopped() {
        // Damage found half-way still leaves everything before it usable.
        if error != Error::Corrupt || written + salvaged == 0 {
            return clean_up(error);
        }
    }
    if shared.garbled.load(Ordering::Relaxed) && !shared.password_proven.load(Ordering::Relaxed) {
        return clean_up(Error::WrongPassword);
    }

    let Links { made: linked, mut skipped, unsure } = match make_links(archive, &plan, &shared) {
        Ok(done) => done,
        Err(error) => return clean_up(error),
    };
    for (path, times) in &plan.folder_times {
        if let Ok(folder) = file::open_target(path, file::FILE_WRITE_ATTRIBUTES, file::FOR_ALL) {
            apply_metadata(&folder, *times, 0);
        }
    }
    // The format itself does not tell zeros from anything else.
    let has_more = info.has_more || info.is_single_stream() && shared.is_followed.load(Ordering::Relaxed) && archive.is_followed(&progress.control);
    if progress.control.is_cancelled() {
        return clean_up(Error::Cancelled);
    }

    let mut failures: Vec<Problem> = std::mem::take(&mut *lock(&shared.failures)).into_values().collect();
    let accounted = written + failures.len() as u64;
    let expected = (shared.entries.len() + too_large.len()) as u64;
    if accounted < expected {
        failures.push(Problem {
            path: info.file_name(),
            reason: trf!("파일 {}개를 읽지 못함 (압축파일이 손상되었거나 잘림)", util::format_count(expected - accounted); "{} could not be read (the archive is damaged or cut off)", crate::lang::many(expected - accounted, "file")),
        });
    }
    if failures.is_empty() && shared.stopped().is_some() {
        failures.push(Problem { path: info.file_name(), reason: describe_result(op_result::DATA_ERROR).into() });
    }
    if written + salvaged + linked == 0 && !failures.is_empty() {
        let only_unsupported = failures.iter().all(|f| f.reason == describe_result(op_result::UNSUPPORTED_METHOD));
        // The archive is not to blame if nothing could be written.
        let not_written = lock(&shared.write_failure).take().filter(|_| !shared.misread.load(Ordering::Relaxed) && shared.stopped().is_none());
        return clean_up(match (&info.missing_volume, not_written, only_unsupported) {
            (_, Some(error), _) => error,
            (Some(name), ..) => Error::MissingVolume(name.clone()),
            (None, _, true) => Error::Other(tr("이 압축 방식은 지원하지 않습니다.", "This compression method is not supported.").into()),
            (None, _, false) => Error::Corrupt,
        });
    }
    progress.done.store(progress.total.load(Ordering::Relaxed), Ordering::Relaxed);
    let mut placed: HashMap<u32, PathBuf> = lock(&shared.succeeded).iter().filter_map(|i| Some((*i, shared.place_of(*i)?))).collect();
    placed.extend(plan.links.iter().filter_map(|link| Some((link.index, shared.place_of(link.index)?))));
    let mut output = plan.output;
    // The only file may have got another name at the last moment.
    if let (Some(path), true) = (placed.values().next(), placed.len() == 1 && shared.entries.values().any(|e| e.path == output)) {
        output = path.clone();
    }
    skipped.append(&mut plan.nameless);
    let left_out = plan.left_out || shared.starts.values().any(|start| !start.is_junk());
    progress.leave(shared.clear_away());
    let made = std::mem::take(&mut *lock(&shared.made)).into_values().collect();
    let bytes = shared.bytes.load(Ordering::Relaxed);
    Ok(Outcome { output, files: written + linked, bytes, failures, skipped, unsure, kept, left_out, has_more, placed, made })
}

/// Creates the output folders and returns those that did not exist before.
fn create_folders(options: &ExtractOptions, plan: &Plan) -> Result<Vec<PathBuf>> {
    let mut created = Vec::new();
    let missing: Vec<_> = options.destination.ancestors().take_while(|p| !p.as_os_str().is_empty() && !p.exists()).collect();
    created.extend(missing.into_iter().rev().map(Path::to_path_buf));
    fs::create_dir_all(&options.destination).map_err(|e| Error::io(tr("폴더를 만들지", "create the folder"), &options.destination, &e))?;
    for folder in &plan.folders {
        match fs::create_dir(folder) {
            Ok(()) => created.push(folder.clone()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && folder.is_dir() && plan.new_folder.as_ref() != Some(folder) => {}
            Err(e) => {
                created.iter().rev().for_each(|f| drop(fs::remove_dir(f)));
                return Err(Error::io(tr("폴더를 만들지", "create the folder"), folder, &e));
            }
        }
    }
    Ok(created)
}

/// Takes everything back that is still as it was written. Returns what stays, and why, together with what is known to stay already.
fn remove_output(created_folders: &[PathBuf], made: Vec<Made>, known: Vec<Problem>) -> Vec<Problem> {
    let kept = Mutex::new(Vec::new());
    let failed = when_all_free(&made, |made| {
        let reason = match (made.replaced, made.seen) {
            // The one that was there before is gone already.
            (true, _) => tr("이미 있던 파일을 덮어쓴 것이라서 남겼음", "Kept because it replaced a file that was there before"),
            (false, None) => tr("푸는 동안 바뀌었는지 확인할 수 없어서 남겼음", "Kept because it could not be checked for changes during extraction"),
            (false, Some(seen)) => match seen.remove(&made.path)? {
                true => return Ok(()),
                false => tr("푸는 동안 다른 곳에서 바뀌어서 남겼음", "Kept because something else changed it during extraction"),
            },
        };
        lock(&kept).push((made.path.clone(), reason.to_string()));
        Ok(())
    });
    let mut left = std::mem::take(&mut *lock(&kept));
    left.extend(failed.into_iter().map(|(made, e)| (made.path.clone(), os_message(&e))));
    left.extend(known.into_iter().map(|problem| (problem.path.into(), problem.reason)));
    for (folder, e) in remove_empty(created_folders.iter().cloned()) {
        // What is in it says it already, unless it is not from here.
        if !left.iter().any(|(path, _)| path.starts_with(&folder)) {
            let is_filled = e.kind() == io::ErrorKind::DirectoryNotEmpty;
            left.push((folder, if is_filled { tr("다른 파일이 들어와 있어서 남겼음", "Kept because other files have been put there").into() } else { os_message(&e) }));
        }
    }
    left.sort();
    left.into_iter().map(|(path, reason)| Problem { path: path.to_string_lossy().into_owned(), reason }).collect()
}

#[derive(Debug, Default, PartialEq)]
struct Links {
    /// How many there are now.
    made: u64,
    skipped: Vec<Problem>,
    /// See [`Outcome::unsure`].
    unsure: Vec<Problem>,
}

/// Every name in an archive, for finding what links lead to.
struct Names<'a> {
    /// The items of each name in their order, with their place in it.
    exact: HashMap<String, Vec<(usize, &'a Item)>>,
    /// Names that only differ in upper and lower case.
    similar: HashMap<String, Vec<String>>,
}

enum Found {
    One(u32),
    /// One of several with exactly this name.
    OneOf(u32),
    Several,
    Nothing,
}

impl<'a> Names<'a> {
    fn of(items: &'a [Item]) -> Names<'a> {
        let mut names = Names { exact: HashMap::new(), similar: HashMap::new() };
        for (at, item) in items.iter().enumerate().filter(|(_, item)| !item.is_dir) {
            let path = clean_path(&item.path);
            let same = names.exact.entry(path.clone()).or_default();
            if same.is_empty() {
                names.similar.entry(path.to_lowercase()).or_default().push(path);
            }
            same.push((at, item));
        }
        names
    }

    /// What a link with the number `link` means. A second name stands for a file that has been there already, so the
    /// last one before it is the right one. For others the first one is as good as any.
    fn find(&self, path: &str, link: u32, is_hard: bool) -> Found {
        let path = clean_path(path);
        let same = self.exact.get(&path).or_else(|| match self.similar.get(&path.to_lowercase())?.as_slice() {
            [only] => self.exact.get(only),
            _ => None,
        });
        match same.map(|items| items.iter().filter(|(_, item)| item.index != link).collect::<Vec<_>>()).as_deref() {
            Some([]) => Found::Nothing,
            Some([(_, only)]) => Found::One(only.index),
            Some(several) => {
                let before = several.iter().rev().find(|(_, item)| is_hard && item.index < link);
                Found::OneOf(before.unwrap_or(&several[0]).1.index)
            }
            None if self.similar.contains_key(&path.to_lowercase()) => Found::Several,
            None => Found::Nothing,
        }
    }
}

/// Links are resolved to real files, because creating symbolic links needs special rights on Windows
/// and links that point outside the output folder are a classic attack.
fn make_links(archive: &Archive, plan: &Plan, shared: &Shared) -> Result<Links> {
    let mut links = Links::default();
    if plan.links.is_empty() {
        return Ok(links);
    }
    let control = &shared.progress.control;
    let names = Names::of(&archive.info.items);
    // Where a file did not come out right, an older one may still have its name.
    let mut extracted: HashMap<u32, Made> = {
        let made = lock(&shared.made);
        lock(&shared.succeeded).iter().filter_map(|index| Some((*index, made.get(index)?.clone()))).collect()
    };
    let written_targets = read_targets(archive, plan, control)?;
    for link in &plan.links {
        if !control.proceed() {
            return Err(Error::Cancelled);
        }
        let target = match &link.link {
            Link::Hard(path) => Some(path.clone()),
            Link::Symbolic(Some(target)) => resolve_link(&link.name, target),
            Link::Symbolic(None) => written_targets.get(&link.index).and_then(|target| resolve_link(&link.name, target)),
        };
        let problem = |reason: String| Problem { path: link.name.clone(), reason };
        // What it leads to may be wrong as well.
        if link.replace && shared.waiting.is_some() && shared.stopped().is_some() {
            links.skipped.push(problem(NOT_REPLACED.get().into()));
            continue;
        }
        let found = target.map_or(Found::Nothing, |target| names.find(&target, link.index, matches!(link.link, Link::Hard(_))));
        let (index, is_sure) = match found {
            Found::One(index) => (Some(index), true),
            Found::OneOf(index) => (Some(index), false),
            Found::Nothing => (None, true),
            Found::Several => {
                links.skipped.push(problem(tr("대소문자만 다른 파일이 여럿이라서 어느 파일의 링크인지 알 수 없음", "Several files differ only in upper and lower case, so it is not clear which one the link means").into()));
                continue;
            }
        };
        let source = index.and_then(|index| extracted.get(&index));
        match source.map(|source| link.place(source, shared)) {
            Some(Ok(made)) => {
                links.made += 1;
                extracted.insert(link.index, made);
                if !is_sure {
                    links.unsure.push(problem(tr("같은 이름의 파일이 여럿이라서 그중 하나를 넣었음", "Several files have the same name, so one of them was used").into()));
                }
            }
            Some(Err(_)) if control.is_cancelled() => return Err(Error::Cancelled),
            Some(Err(e)) if matches!(e.raw_os_error(), Some(DISK_FULL | HANDLE_DISK_FULL)) => {
                let needed = source.and_then(|s| s.path.metadata().ok()).map_or(0, |m| m.len());
                return Err(Error::NoSpace { needed, free: util::free_space(&link.path).unwrap_or(0) });
            }
            Some(Err(e)) => links.skipped.push(problem(os_message(&e))),
            None => links.skipped.push(problem(tr("바로가기 링크라서 풀 수 없음", "Links cannot be extracted").into())),
        }
    }
    Ok(links)
}
/// Where the links lead whose target is stored like the contents of a file. All of them are read in one go, because
/// each one could be at the end of a large solid block.
fn read_targets(archive: &Archive, plan: &Plan, control: &Arc<Control>) -> Result<HashMap<u32, String>> {
    let mut indices: Vec<u32> = plan.links.iter().filter(|l| matches!(l.link, Link::Symbolic(None))).map(|l| l.index).collect();
    indices.sort_unstable();
    let targets = Arc::new(Mutex::new(HashMap::new()));
    let found = targets.clone();
    let result = archive.read_each(&indices, 32 << 10, control.clone(), move |index, data| {
        if let Some(target) = data.and_then(|data| String::from_utf8(data).ok()) {
            lock(&found).insert(index, target);
        }
    });
    // Damage only concerns the links that could not be read.
    if control.is_cancelled() || result == Err(Error::Cancelled) {
        return Err(Error::Cancelled);
    }
    let targets = std::mem::take(&mut *lock(&targets));
    Ok(targets)
}

const HANDLE_DISK_FULL: i32 = 39;
const DISK_FULL: i32 = 112;

impl PendingLink {
    /// Makes it another name for a file that is there already, or a copy of that.
    fn place(&self, source: &Made, shared: &Shared) -> io::Result<Made> {
        let plain = Times { created: None, accessed: None, modified: None };
        let (path, replace, only_over, over) = (self.path.clone(), self.replace, self.only_over, self.over);
        let entry = Entry { index: self.index, path, replace, only_over, over, size: None, times: plain, attributes: 0, mark: false };
        let path = entry.first_path();
        let original = identity::find(&source.path, source.seen)?;
        let made = if matches!(self.link, Link::Hard(_)) && fs::hard_link(&source.path, &path).is_ok() {
            let own = Own::named(path.clone(), &original).inspect_err(|e| {
                // Nobody knows what is there now, so it stays. If that is the name of the link itself, it is told already.
                if self.replace && e.kind() != io::ErrorKind::NotFound {
                    shared.progress.leave(vec![Problem { path: path.to_string_lossy().into_owned(), reason: os_message(e) }]);
                }
            })?;
            if self.replace { shared.settle(&entry, own)? } else { Made { path: own.path, seen: own.seen, replaced: false } }
        } else {
            shared.copy(entry, &source.path, &original)?
        };
        lock(&shared.made).insert(self.index, made.clone());
        Ok(made)
    }
}

/// "./a//B.txt" is the same as "a/B.txt".
fn clean_path(path: &str) -> String {
    path.split('/').filter(|part| !matches!(*part, "" | ".")).collect::<Vec<_>>().join("/")
}

/// Path inside the archive that a relative symbolic link points to.
fn resolve_link(link: &str, target: &str) -> Option<String> {
    if target.starts_with('/') || target.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = link.split('/').filter(|part| !matches!(*part, "" | ".")).collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()?),
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::tests::both_ways;
    use crate::create::{create, CreateOptions, Kind, Level};
    use crate::identity::tests::{
        delete, disk_has, has_lasting_numbers, move_away, put_another, with_intruder, without, OneWay, FREE_NAMES, HARD_LINKS, PERMISSIONS, READ_AGAIN,
        STREAMS,
    };
    use crate::identity::Ability;
    use crate::platform::volume::tests::with_file_limit;
    use crate::spans::tests::only_7_zip;
    use std::cell::{Cell, RefCell};
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::rc::Rc;
    use std::time::Instant;

    #[test]
    fn dictionary_sizes() {
        assert_eq!(dictionary_size("LZMA2:26"), Some(64 << 20));
        assert_eq!(dictionary_size("BCJ LZMA:48m"), Some(48 << 20));
        assert_eq!(dictionary_size("LZMA2:1536k BCJ2"), Some(1536 << 10));
        assert_eq!(dictionary_size("Deflate"), None);
        // More settings may follow.
        assert_eq!(dictionary_size("LZMA:48m:lc3"), Some(48 << 20));
        assert_eq!(dictionary_size("ARM64 LZMA:24:lc0:lp2:pb0"), Some(16 << 20));
        assert_eq!(dictionary_size("PPMD:o6:mem24"), Some(16 << 20));
        assert_eq!(dictionary_size("PPMD:o32:mem192m 7zAES:19"), Some(192 << 20));
        assert_eq!(dictionary_size("LZMA2:20 PPMD:o6:mem100000b"), Some(1 << 20));
        // RAR
        for (method, expected) in [("m3:17", 128 << 10), ("m5:22 AES:19", 4 << 20), ("v6:m3:128K", 128 << 10), ("v6:m5:32M", 32 << 20), ("v7:m3:4G", 4 << 30)] {
            assert_eq!(dictionary_size(method), Some(expected), "{method}");
        }
        // Absurd numbers do not turn into small ones.
        for absurd in ["LZMA2:64", "LZMA2:4294967296", "LZMA:99999999999g", "PPMD:o6:mem99999999999999m"] {
            assert_eq!(dictionary_size(absurd), Some(u64::MAX), "{absurd}");
        }
        for unknown in ["LZMA", "LZMA:", "LZMA2:x", "LZMA:5x", "PPMD:o6", "PPMD:mem", "LZMA:\u{D55C}", "m0", "v6:m0", "v6", "v6:x3:32M"] {
            assert_eq!(dictionary_size(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn large_dictionaries_leave_room_for_fewer_decoders() {
        let mut info = ArchiveInfo::pretend("Rar5", &[1, 1]);
        // Nobody knows, so it is taken for 64 MB.
        assert_eq!((decoders_in(1600 << 20, &info), decoders_in(100 << 20, &info)), (10, 0));
        info.items[1].method = "v6:m3:1G".into();
        assert_eq!((decoders_in(8 << 30, &info), decoders_in(1 << 30, &info)), (3, 0));
    }

    /// What is not held could change, so the archive has to stay.
    #[test]
    fn too_many_files_are_not_held_in_part() {
        let dir = std::env::temp_dir().join(format!("dz-most-held-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let made = (0..3).map(|i| dir.join(format!("{i}.txt"))).map(|path| {
            fs::write(&path, "x").unwrap();
            Made { seen: Seen::of(&path).ok(), path, replaced: false }
        });
        let outcome = Outcome {
            output: dir.clone(),
            files: 3,
            bytes: 3,
            failures: Vec::new(),
            skipped: Vec::new(),
            unsure: Vec::new(),
            kept: Vec::new(),
            left_out: false,
            has_more: false,
            placed: HashMap::new(),
            made: made.collect(),
        };
        assert_eq!(outcome.hold_up_to(3).unwrap().files.len(), 3);
        let problems = outcome.hold_up_to(2).unwrap_err();
        assert!(problems.len() == 1 && problems[0].path == dir.to_string_lossy() && problems[0].reason.contains("2개보다 많아서"), "{problems:?}");
        util::remove_tree(&dir).unwrap();
    }

    /// Without a single thread for writing, nobody would ever empty the queue.
    #[test]
    fn files_are_written_without_writers() {
        let dir = std::env::temp_dir().join(format!("dz-no-writers-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let entries = (0..3).map(|i| (i, plain_entry(i, dir.join(format!("{i}.txt")), false))).collect();
        let shared = Shared { queue_limit: 1, ..Shared::new(entries, Arc::default()) };
        shared.no_writers.store(true, Ordering::Relaxed);
        for index in 0..3 {
            shared.push(Task { index, good: true, data: Finished::Small(vec![b'x'; 5000]) });
        }
        assert_eq!((fs::read_dir(&dir).unwrap().count(), lock(&shared.succeeded).len(), lock(&shared.queue).bytes), (3, 3, 0));
        util::remove_tree(&dir).unwrap();
    }

    #[test]
    fn links_cannot_leave_the_archive() {
        assert_eq!(resolve_link("a/b/link", "../c.txt").as_deref(), Some("a/c.txt"));
        assert_eq!(resolve_link("link", "real.txt").as_deref(), Some("real.txt"));
        assert_eq!(resolve_link("a/link", "../../etc/passwd"), None);
        assert_eq!(resolve_link("a/link", "/etc/passwd"), None);
        assert_eq!(resolve_link("a/link", "C:/Windows/x"), None);
        // A dot is not a folder that one could leave.
        assert_eq!(resolve_link("./link", "../x"), None);
        assert_eq!(resolve_link("./a/./link", "./b/../c.txt").as_deref(), Some("a/c.txt"));
        assert_eq!((clean_path("./A//b.TXT"), clean_path("a/b.txt")), ("A/b.TXT".into(), "a/b.txt".into()));
    }

    fn plain_entry(index: u32, path: PathBuf, replace: bool) -> Entry {
        let times = Times { created: None, accessed: None, modified: None };
        Entry { index, path, replace, only_over: None, over: None, size: None, times, attributes: 0, mark: false }
    }

    /// Finishes a file with this in it, as if it had just been written.
    fn finish(shared: &Shared, index: u32, file: File, path: PathBuf, data: &[u8]) -> io::Result<()> {
        let entry = &shared.entries[&index];
        shared.finish(entry, file, path, Written::of(data, entry), true)
    }

    /// Finished files may still wait for their turn when the job is given up.
    #[test]
    fn nothing_is_replaced_after_giving_up() {
        for (error, expected) in [(Error::Cancelled, "old"), (Error::Corrupt, "new")] {
            let dir = std::env::temp_dir().join(format!("dz-queue-{}", util::unique_id()));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("a.mp4"), "old").unwrap();
            let shared = Shared::new(HashMap::from([(0, plain_entry(0, dir.join("a.mp4"), true))]), Arc::default());
            let (mut file, path) = shared.create(&shared.entries[&0], true).unwrap();
            file.write_all(b"new").unwrap();
            let written = Written::of(b"new", &shared.entries[&0]);
            shared.push(Task { index: 0, good: true, data: Finished::Large(file, path, written) });
            shared.stop(error);
            drop(CloseQueue(&shared));
            shared.writer_loop();
            assert_eq!(fs::read(dir.join("a.mp4")).unwrap(), expected.as_bytes());
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            assert_eq!(lock(&shared.succeeded).len(), (expected == "new") as usize);
            util::remove_tree(&dir).unwrap();
        }
    }

    /// The same for small files, which wait in memory. What was fine before the damage stays.
    #[test]
    fn small_files_before_the_damage_are_written() {
        for (error, expected) in [(Error::Cancelled, 0), (Error::Corrupt, 2)] {
            let dir = std::env::temp_dir().join(format!("dz-small-{}", util::unique_id()));
            fs::create_dir_all(&dir).unwrap();
            let entries = (0..2).map(|i| (i, plain_entry(i, dir.join(format!("{i}.txt")), false))).collect();
            let shared = Shared::new(entries, Arc::default());
            for index in 0..2 {
                shared.push(Task { index, good: true, data: Finished::Small(b"fine".to_vec()) });
            }
            shared.stop(error);
            drop(CloseQueue(&shared));
            shared.writer_loop();
            assert_eq!((fs::read_dir(&dir).unwrap().count(), lock(&shared.succeeded).len()), (expected, expected));
            util::remove_tree(&dir).unwrap();
        }
    }

    /// Everything is decompressed, and only the writers still have something to do.
    #[test]
    fn writers_stop_when_somebody_cancels() {
        let dir = std::env::temp_dir().join(format!("dz-late-cancel-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let entries = (0..240).map(|i| (i, plain_entry(i, dir.join(format!("{i}.txt")), false))).collect();
        let shared = Shared::new(entries, Arc::default());
        for index in 0..240 {
            shared.push(Task { index, good: true, data: Finished::Small(b"original".to_vec()) });
        }
        drop(CloseQueue(&shared));
        // Damage that is found at the same time says nothing any more.
        shared.stop(Error::Corrupt);
        shared.progress.control.cancel();
        shared.writer_loop();
        assert_eq!((shared.stopped(), fs::read_dir(&dir).unwrap().count()), (Some(Error::Cancelled), 0));
        util::remove_tree(&dir).unwrap();
    }

    /// Only what is still as it was written goes away again.
    #[test]
    fn cleaning_up_keeps_what_others_have_changed() {
        let dir = std::env::temp_dir().join(format!("dz-clean-up-{}", util::unique_id()));
        let out = dir.join("out");
        fs::create_dir_all(out.join("sub")).unwrap();
        fs::create_dir_all(out.join("empty")).unwrap();
        fs::write(out.join("old.txt"), "old").unwrap();
        let names = ["same.txt", "replaced.txt", "edited.txt", "gone.txt", "old.txt", "sub/same.txt"];
        let entries = (0..).zip(names).map(|(i, name)| (i, plain_entry(i, out.join(name), name == "old.txt"))).collect();
        let shared = Shared::new(entries, Arc::default());
        for index in 0..names.len() as u32 {
            shared.push(Task { index, good: true, data: Finished::Small(b"original".to_vec()) });
        }
        drop(CloseQueue(&shared));
        shared.writer_loop();
        assert_eq!(lock(&shared.succeeded).len(), names.len());

        // As long as before, and even with the same time.
        let time = out.join("replaced.txt").metadata().unwrap().modified().unwrap();
        fs::write(out.join("other"), "distinct").unwrap();
        File::options().write(true).open(out.join("other")).unwrap().set_modified(time).unwrap();
        fs::rename(out.join("other"), out.join("replaced.txt")).unwrap();
        fs::write(out.join("edited.txt"), "distinct").unwrap();
        fs::remove_file(out.join("gone.txt")).unwrap();
        fs::write(out.join("sub").join("manual.txt"), "new document").unwrap();
        // This one is known to stay, so nobody else is to blame for its folder.
        fs::create_dir(out.join("unfinished")).unwrap();
        fs::write(out.join("unfinished").join("a.bin"), "part").unwrap();
        let known = vec![Problem { path: out.join("unfinished").join("a.bin").to_string_lossy().into_owned(), reason: "in use".into() }];

        let made = std::mem::take(&mut *lock(&shared.made)).into_values().collect();
        let left = remove_output(&["", "empty", "sub", "unfinished"].map(|name| out.join(name)), made, known);
        let paths: Vec<_> = left.iter().map(|p| Path::new(&p.path).strip_prefix(&out).unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(paths, ["edited.txt", "old.txt", "replaced.txt", "sub", r"unfinished\a.bin"], "{left:?}");
        util::remove_tree(&out.join("unfinished")).unwrap();
        let mut there: Vec<_> = fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        there.sort();
        assert_eq!(there, ["edited.txt", "old.txt", "replaced.txt", "sub"]);
        assert_eq!((fs::read_dir(out.join("sub")).unwrap().count(), fs::read(out.join("old.txt")).unwrap()), (1, b"original".to_vec()));
        util::remove_tree(&dir).unwrap();
    }

    /// An archive can say anything about the sizes of its files.
    #[test]
    fn absurd_sizes_do_not_start_over() {
        let info = ArchiveInfo::pretend("zip", &[u64::MAX, u64::MAX, 5, 1 << 63]);
        assert_eq!(info.unpacked_size(), u64::MAX);
        let plan = make_plan(&info, &ExtractOptions::smart(Path::new(r"Q:\nowhere")), false, None).unwrap();
        assert_eq!((plan.bytes, plan.entries.len()), (u64::MAX, 4));
        assert_eq!(split_work(&info, plan.bytes, 4, |index| plan.entries.contains_key(&index)).concat(), [0, 1, 2, 3]);
    }

    /// What comes later is not noticed, so nobody has asked for it again.
    #[test]
    fn nothing_is_looked_up_in_folders_that_are_not_there() {
        let dir = std::env::temp_dir().join(format!("dz-missing-{}", util::unique_id()));
        fs::create_dir_all(dir.join("old")).unwrap();
        fs::write(dir.join("old").join("a.txt"), "x").unwrap();
        let mut disk = Disk::new(&dir, None);
        assert!(disk.is_occupied(&dir.join("old").join("a.txt")) && !disk.is_occupied(&dir.join("old").join("b.txt")));
        assert!(!disk.is_occupied(&dir.join("new").join("sub").join("a.txt")));
        fs::create_dir_all(dir.join("new").join("other")).unwrap();
        for path in [dir.join("old").join("b.txt"), dir.join("new").join("a.txt"), dir.join("new").join("other").join("a.txt")] {
            fs::write(&path, "x").unwrap();
        }
        assert!(disk.is_occupied(&dir.join("old").join("b.txt")));
        assert!(!disk.is_occupied(&dir.join("new").join("a.txt")) && !disk.is_occupied(&dir.join("new").join("other").join("a.txt")));
        // Only the first one that is missing, and those that were asked for.
        assert_eq!(disk.missing.values().filter(|is_missing| !**is_missing).count(), 2);
        assert!(Disk::new(&dir, None).is_occupied(&dir.join("new").join("other").join("a.txt")));

        // What is known is not looked up at all.
        let known = Known(Arc::new([(dir.join("old").join("a.txt"), false), (dir.join("gone.txt"), true)].into()));
        let mut disk = Disk::new(&dir, Some(&known));
        assert!(!disk.is_occupied(&dir.join("old").join("a.txt")) && disk.is_occupied(&dir.join("gone.txt")) && disk.missing.is_empty());
        assert!(disk.is_occupied(&dir.join("old").join("b.txt")));

        // The current folder is always there, and a file in the place of a folder is not a missing one.
        assert!(!Disk::new(Path::new(""), None).is_missing(Path::new("")) && Disk::new(Path::new(""), None).is_occupied(Path::new("Cargo.toml")));
        assert!(!Disk::new(&dir, None).is_missing(&dir.join("old").join("a.txt")));
        util::remove_tree(&dir).unwrap();
    }

    /// One file and a second name for it.
    fn tar_with_link(path: &Path) {
        let header = |name: &str, kind: u8, target: &str, size: usize| {
            let mut block = vec![0u8; 512];
            let mut put = |at: usize, text: &[u8]| block[at..at + text.len()].copy_from_slice(text);
            put(0, name.as_bytes());
            put(100, b"0000644\0");
            put(124, format!("{size:011o}\0").as_bytes());
            put(136, b"00000000000\0");
            put(148, b"        ");
            put(156, &[kind]);
            put(157, target.as_bytes());
            put(257, b"ustar\x0000");
            let sum: u32 = block.iter().map(|b| *b as u32).sum();
            block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            block
        };
        let mut text = b"text".to_vec();
        text.resize(512, 0);
        fs::write(path, [header("a.txt", b'0', "", 4), text, header("b.txt", b'1', "a.txt", 0), vec![0; 1024]].concat()).unwrap();
    }

    #[test]
    fn links_are_cleaned_up_and_can_be_stopped() {
        let dir = std::env::temp_dir().join(format!("dz-make-links-{}", util::unique_id()));
        fs::create_dir_all(dir.join("out")).unwrap();
        tar_with_link(&dir.join("l.tar"));
        let archive = Archive::open(&dir.join("l.tar"), &Default::default()).unwrap();
        let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&dir.join("out")) };
        let mut plan = make_plan(&archive.info, &options, false, None).unwrap();
        fs::write(dir.join("out").join("a.txt"), "text").unwrap();
        let shared = Shared::new(std::mem::take(&mut plan.entries), Arc::default());


        // The file is there, but nobody knows whether it is the one from the archive, or that one did not come out right.
        let index = archive.info.items[0].index;
        assert_eq!(make_links(&archive, &plan, &shared).unwrap().skipped.len(), 1);
        let path = dir.join("out").join("a.txt");
        lock(&shared.made).insert(index, Made { seen: Seen::of(&path).ok(), path, replaced: false });
        assert_eq!(make_links(&archive, &plan, &shared).unwrap().skipped.len(), 1);
        lock(&shared.succeeded).insert(index);
        assert_eq!(make_links(&archive, &plan, &shared).unwrap(), Links { made: 1, ..Links::default() });
        assert_eq!(names_in(&dir.join("out")), ["a.txt", "b.txt"]);
        let made: Vec<Made> = std::mem::take(&mut *lock(&shared.made)).into_values().collect();
        assert_eq!((remove_output(&[], made, vec![]), names_in(&dir.join("out"))), (vec![], vec![]));

        shared.progress.control.cancel();
        assert_eq!(make_links(&archive, &plan, &shared), Err(Error::Cancelled));
        drop(archive);
        util::remove_tree(&dir).unwrap();
    }

    /// Not a single file is left to 7-Zip if none of them has to be decompressed.
    #[test]
    fn stored_files_are_extracted_without_the_codec() {
        use crate::create::{create, CreateOptions, Kind, Level};
        let dir = std::env::temp_dir().join(format!("dz-stored-{}", util::unique_id()));
        fs::create_dir_all(dir.join("in")).unwrap();
        let files = [("empty.txt", Vec::new()), ("large.bin", vec![7; 3 * SMALL_FILE + 5]), ("small.txt", b"abc".to_vec())];
        files.iter().for_each(|(name, data)| fs::write(dir.join("in").join(name), data).unwrap());
        let options = CreateOptions { level: Level::Store, ..CreateOptions::new(dir.join("x.zip"), Kind::Zip) };
        let created = create(&[dir.join("in")], &options, &Arc::default()).unwrap();
        let archive = Archive::open(&created.output, &Default::default()).unwrap();
        let mut plan = make_plan(&archive.info, &ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&dir.join("out")) }, false, None).unwrap();
        let passes: Vec<Vec<u32>> = archive.info.items.iter().filter(|i| !i.is_dir).map(|i| vec![i.index]).collect();
        let shared = Arc::new(Shared::new(std::mem::take(&mut plan.entries), Arc::default()));
        let index = ZipIndex::for_job(&archive.info, None, |index| shared.entries.contains_key(&index)).unwrap();
        assert_eq!(unpack_quickly(&index, None, &passes, 2, &shared), HashSet::new());
        drop(CloseQueue(&shared));
        shared.writer_loop();
        for (name, data) in &files {
            assert!(fs::read(dir.join("out").join("in").join(name)).unwrap() == *data, "{name}");
        }
        let progress = &shared.progress;
        assert_eq!((progress.done.load(Ordering::Relaxed), progress.files_done.load(Ordering::Relaxed)), (plan.bytes, 3));
        assert_eq!((shared.stopped(), lock(&shared.succeeded).len(), lock(&shared.failures).len()), (None, 3, 0));
        drop(index);
        drop(archive);
        util::remove_tree(&dir).unwrap();
    }

    /// Whoever moves an archive to where a file is about to be replaced does not lose it.
    #[test]
    fn an_input_that_comes_late_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("dz-late-{}", util::unique_id()));
        // The third time is after the newer way to replace a file has not worked.
        for time in [1, 3] {
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("next.zip"), "precious").unwrap();
            let mut shared = Shared::new(HashMap::from([(7, plain_entry(7, dir.join("a.zip"), true))]), Arc::default());
            shared.protected.add(&dir.join("next.zip"));
            let (mut file, path) = shared.create(&shared.entries[&7], true).unwrap();
            file.write_all(b"new").unwrap();
            let mut times = 0;
            let intruder = move |path: &Path| {
                times += !is_temporary(path) as u32;
                if !is_temporary(path) && times == time {
                    fs::rename(path.with_file_name("next.zip"), path).unwrap();
                }
            };
            with_intruder(intruder, || without(&[Ability::FreeNames], || finish(&shared, 7, file, path, b"new"))).unwrap();
            assert_eq!(shared.place_of(7), Some(dir.join("a (2).zip")));
            assert_eq!((fs::read(dir.join("a.zip")).unwrap(), fs::read(dir.join("a (2).zip")).unwrap()), (b"precious".to_vec(), b"new".to_vec()));
            util::remove_tree(&dir).unwrap();
        }
    }

    /// Finishes a file that is to take the place of "a.txt". The error if that does not work, what is in "a.txt" then, everything else that
    /// is there, and how much of that is told.
    fn replace_one(dir: &Path, entry: Entry, intruder: impl FnMut(&Path, &Shared) + 'static) -> (Option<io::Error>, String, Vec<String>, usize) {
        let shared = Arc::new(Shared::new(HashMap::from([(0, entry)]), Arc::default()));
        let (mut file, path) = shared.create(&shared.entries[&0], true).unwrap();
        file.write_all(b"new").unwrap();
        let (watched, mut intruder) = (shared.clone(), intruder);
        let result = with_intruder(move |path| intruder(path, &watched), || finish(&shared, 0, file, path, b"new"));
        // Then it is this one that has to stay as it is until the archive is gone.
        let made = std::mem::take(&mut *lock(&shared.made)).into_values().next();
        assert!(result.is_err() && made.is_none() || made.is_some_and(|made| made.replaced && made.seen.unwrap().hold(&made.path).unwrap().is_some()));
        let told = shared.clear_away().into_iter().map(|problem| fs::read_to_string(problem.path).unwrap()).collect::<Vec<_>>();
        let read = |name: &String| fs::read_to_string(dir.join(name)).unwrap();
        let others: Vec<String> = names_in(dir).iter().filter(|name| *name != "a.txt").map(read).collect();
        // Whatever is told has to be there.
        assert!(told.iter().all(|text| others.contains(text)), "{told:?} {others:?}");
        let text = read(&"a.txt".to_string());
        util::remove_tree(dir).unwrap();
        fs::create_dir_all(dir).unwrap();
        (result.err(), text, others, told.len())
    }

    fn is_temporary(path: &Path) -> bool {
        path.extension().is_some_and(|extension| extension == "tmp")
    }

    /// As soon as a finished file is closed, others can do something to it. Only the right one takes the place of an existing file.
    #[test]
    fn nothing_is_replaced_by_what_others_have_put_there() {
        let dir = std::env::temp_dir().join(format!("dz-settle-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        // Whether it worked, what is there then, and how much of that is told.
        let finish = |attributes: u32, intruder: fn(&Path)| {
            fs::write(dir.join("a.txt"), "old").unwrap();
            let entry = Entry { attributes, ..plain_entry(0, dir.join("a.txt"), true) };
            let (error, text, others, told) = replace_one(&dir, entry, move |path, _| if is_temporary(path) { intruder(path) });
            (error.is_none(), [vec![text], others].concat().concat(), told)
        };
        let has_free_names = disk_has(&dir, FREE_NAMES);
        for missing in [&[Ability::NameOpen][..], &[Ability::NameOpen, Ability::FreeNames], &[Ability::NameOpen, Ability::Reopen]] {
            without(missing, || {
                for attributes in [0, 1] {
                    assert_eq!(finish(attributes, |_| ()), (true, "new".into(), 0));
                    // It is found wherever it is.
                    assert_eq!(finish(attributes, |path| put_another(path, move_away)), (true, "newxxx".into(), 0));
                }
                // It is gone for good.
                assert_eq!(finish(0, |path| put_another(path, delete)), (false, if has_free_names { "oldxxx" } else { "old" }.into(), 0));
                // Nobody knows what this is now.
                assert_eq!(finish(0, |path| fs::write(path, "new and more").unwrap()), (false, "oldnew and more".into(), 1));
            });
        }

        // The old one cannot make room. Not every disk deletes a new one that is read-only.
        for missing in [&[][..], &[Ability::FreeNames], &[Ability::NameOpen]] {
            for attributes in [0, 1] {
                fs::write(dir.join("a.txt"), "old").unwrap();
                let entry = Entry { attributes, ..plain_entry(0, dir.join("a.txt"), true) };
                let shared = Shared::new(HashMap::from([(0, entry)]), Arc::default());
                let holder = OpenOptions::new().read(true).share_mode(1).open(dir.join("a.txt")).unwrap();
                without(missing, || shared.save(Task { index: 0, good: true, data: Finished::Small(b"new".to_vec()) }));
                drop(holder);
                assert_eq!((names_in(&dir), fs::read(dir.join("a.txt")).unwrap()), (vec!["a.txt".to_string()], b"old".to_vec()));
                assert_eq!((lock(&shared.failures).len(), lock(&shared.unfinished).len()), (1, 0));
            }
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Until the very end, somebody can change their mind, or save something that is newer than what is in the archive.
    #[test]
    fn what_was_there_is_looked_at_until_it_is_replaced() {
        let dir = std::env::temp_dir().join(format!("dz-until-the-end-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        // First, it is made sure that nobody else has the new file, as often as it takes, and then it takes the place of the old one.
        const OLD_DRIVE: &[Ability] = &[Ability::FreeNames];
        // Where the new one has to be closed first, all of that comes again.
        const CLOSING: &[Ability] = &[Ability::NameOpen];
        let cases = [(&[][..], 1, false, true), (&[], 2, false, true), (OLD_DRIVE, 3, false, true), (CLOSING, 4, false, true), (CLOSING, 5, false, true)];
        for (missing, cancel_at, is_read, lets_go) in cases.into_iter().chain([(CLOSING, 5, true, true), (CLOSING, 5, true, false)]) {
            fs::write(dir.join("a.txt"), "old").unwrap();
            let (mut readers, mut attempts) = (Vec::new(), 0);
            let intruder = move |path: &Path, shared: &Shared| {
                // Without anybody in the way, the second time is the end, and the third one where there is only the older way to replace it.
                if is_temporary(path) && is_read {
                    readers.push(identity::hold(path).unwrap());
                }
                attempts += !is_temporary(path) as u32;
                if attempts == cancel_at {
                    shared.progress.control.cancel();
                    readers.retain(|_| !lets_go);
                }
            };
            let result = without(missing, || replace_one(&dir, plain_entry(0, dir.join("a.txt"), true), intruder));
            let result = (result.0.unwrap().kind(), result.1, result.2, result.3);
            assert_eq!(result, (io::ErrorKind::Interrupted, "old".into(), vec![], 0), "{missing:?} {cancel_at} {is_read} {lets_go}");
        }

        // The one in the archive is from an hour ago.
        const HOUR: u64 = 36_000_000_000;
        let replace_older = |missing: &'static [Ability], time: u32, intruder: fn(&Path)| {
            fs::write(dir.join("a.txt"), "old").unwrap();
            File::options().write(true).open(dir.join("a.txt")).unwrap().set_modified(SystemTime::now() - Duration::from_secs(86_400)).unwrap();
            let entry = Entry { only_over: Some(now() - HOUR), ..plain_entry(0, dir.join("a.txt"), true) };
            let mut times = 0;
            let intruder = move |path: &Path, _: &Shared| {
                times += !is_temporary(path) as u32;
                if !is_temporary(path) && times == time {
                    intruder(path);
                }
            };
            let (error, text, others, told) = without(missing, || replace_one(&dir, entry, intruder));
            assert_eq!((others, told), (vec![], 0));
            (error.map(|e| e.to_string()), text)
        };
        for (missing, time) in [(&[][..], 1), (&[], 2), (OLD_DRIVE, 3)] {
            assert_eq!(replace_older(missing, time, |_| ()), (None, "new".into()));
            assert_eq!(replace_older(missing, time, delete), (None, "new".into()));
            let (error, text) = replace_older(missing, time, |path| fs::write(path, "my document").unwrap());
            assert!(error.unwrap().contains("새로 저장") && text == "my document", "{missing:?} {time}");
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Finishes a file for each of the entries, which are to replace others as soon as everything has been read.
    fn finish_all(shared: &Shared, data: &[u8]) {
        for index in 0..shared.entries.len() as u32 {
            let (mut file, path) = shared.create(&shared.entries[&index], true).unwrap();
            file.write_all(data).unwrap();
            finish(shared, index, file, path, data).unwrap();
        }
    }

    /// An odd one, so that the next one could come from a memory card that rounds the time.
    const SECOND: u64 = 1_699_999_999;

    /// Writes into a file, and sets its time to this second since 1970.
    fn write_at(path: &Path, text: &str, second: u64) {
        fs::write(path, text).unwrap();
        File::options().write(true).open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(second)).unwrap();
    }

    /// When somebody else has a chance to write to a finished file.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Gap {
        /// There are too many of them to hold all.
        LetGo,
        /// It has to be closed, because it does not get its name before that. This is right before it is held again.
        First,
        /// The same, but somebody is reading it by then, so nobody can hold it for a while.
        Reader,
        /// The same as the first one, but a server wanted it to be closed long before it is its turn.
        Early,
        EarlyReader,
    }

    /// Finishes a file with "fresh" in it that is to replace "a.txt". As soon as there is a chance, `intrude` does something to it, and `stop`
    /// is what happens to the job at the same time. Returns what is left in the end.
    fn disturb(dir: &Path, gap: Gap, waits: bool, intrude: impl Fn(&Path) + Clone + 'static, stop: impl Fn(&Shared) + Clone + 'static) -> (Arc<Shared>, Vec<Problem>) {
        let ticks = (SECOND + 11_644_473_600) * 10_000_000;
        let times = Times { created: None, accessed: None, modified: Some(ticks) };
        let entries = HashMap::from([(0, Entry { times, ..plain_entry(0, dir.join("a.txt"), true) })]);
        let most_held = if gap == Gap::LetGo { 0 } else { MOST_HELD };
        let shared = Arc::new(Shared { waiting: waits.then(Mutex::default), most_held, ..Shared::new(entries, Arc::default()) });
        let is_early = matches!(gap, Gap::Early | Gap::EarlyReader);
        let reader = Rc::<RefCell<Option<(File, PathBuf)>>>::default();
        let let_go = {
            let (reader, intrude) = (reader.clone(), intrude.clone());
            move || {
                let theirs = reader.borrow_mut().take();
                let is_there = theirs.is_some();
                if let Some((file, path)) = theirs {
                    drop(file);
                    intrude(&path);
                }
                is_there
            }
        };
        let intruder = {
            let (shared, reader, intrude, stop, let_go) = (shared.clone(), reader.clone(), intrude.clone(), stop.clone(), let_go.clone());
            move |path: &Path| match gap {
                Gap::LetGo => {}
                _ if !is_temporary(path) => if let_go() && !is_early {
                    stop(&shared);
                },
                _ if !path.exists() => {}
                Gap::Reader | Gap::EarlyReader => *reader.borrow_mut() = Some((identity::hold(path).unwrap(), path.to_path_buf())),
                Gap::First | Gap::Early => {
                    intrude(path);
                    if !is_early {
                        stop(&shared);
                    }
                }
            }
        };
        let left = with_intruder(intruder, || {
            let entry = &shared.entries[&0];
            let (mut file, path) = shared.create(entry, true).unwrap();
            file.write_all(b"fresh").unwrap();
            if is_early {
                put_times(entry, &file);
                let mut own = Own::close(file, path);
                own.sum = Written::of(b"fresh", entry).sum;
                lock(shared.waiting.as_ref().unwrap()).push(Waiting { index: 0, own, size: 5 });
            } else if let Err(e) = finish(&shared, 0, file, path, b"fresh") {
                shared.write_error(entry, &e);
            }
            if gap == Gap::LetGo {
                let name = names_in(dir).into_iter().find(|name| is_temporary(Path::new(name))).unwrap();
                intrude(&dir.join(name));
            }
            if is_early || gap == Gap::LetGo {
                stop(&shared);
            }
            if waits {
                shared.replace_all();
            }
            // Whoever is still reading it by now is done with it before everything is cleared away.
            let_go();
            shared.clear_away()
        });
        (shared, left)
    }

    /// What there is to test for each kind of drive, and whether it has to wait until everything has been read.
    fn gaps(has_numbers: bool) -> Vec<(&'static [Ability], Gap, bool)> {
        let mut gaps = Vec::new();
        for missing in [&[Ability::NameOpen][..], &[Ability::NameOpen, Ability::Reopen], &[Ability::NameOpen, Ability::Numbers], &[Ability::NameOpen, Ability::FreeNames]] {
            for gap in [Gap::First, Gap::Reader] {
                gaps.extend([(missing, gap, false), (missing, gap, true)]);
            }
            gaps.extend([(missing, Gap::Early, true), (missing, Gap::EarlyReader, true)]);
        }
        if has_numbers {
            gaps.push((&[], Gap::LetGo, true));
        }
        gaps
    }

    /// Somebody can write to a finished file while it is not held. From outside, that does not always show.
    #[test]
    fn what_others_have_written_does_not_replace_anything() {
        let dir = std::env::temp_dir().join(format!("dz-waiting-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "prior").unwrap();
        for (missing, gap, waits) in gaps(has_lasting_numbers(&dir.join("a.txt"))) {
            for (text, second) in [("other", SECOND), ("other", SECOND + 1), ("other", SECOND - 60), ("fresh", SECOND), ("fresh", SECOND + 1), ("", 0)] {
                let what = format!("{missing:?} {gap:?} {waits} {text} {second}");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("a.txt"), "prior").unwrap();
                let intrude = move |path: &Path| if !text.is_empty() { write_at(path, text, second) };
                let (shared, left) = without(missing, || disturb(&dir, gap, waits, intrude, |_| ()));
                let is_right = text != "other";
                assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), if is_right { "fresh" } else { "prior" }, "{what}");
                let (succeeded, failures) = (lock(&shared.succeeded).len(), lock(&shared.failures).len());
                assert_eq!((succeeded, failures, shared.bytes.load(Ordering::Relaxed)), if is_right { (1, 0, 5) } else { (0, 1, 0) }, "{what}");
                // It is theirs now, so it stays, but not without telling anybody.
                assert_eq!((left.len(), names_in(&dir).len()), if is_right { (0, 1) } else { (1, 2) }, "{what}: {left:?}");
                assert!(left.iter().all(|problem| fs::read(&problem.path).unwrap() == b"other"), "{what}: {left:?}");
                util::remove_tree(&dir).unwrap();
            }
        }
    }

    /// Somebody can also have saved something of their own in it when it is no longer wanted.
    #[test]
    fn what_others_have_written_does_not_go_away() {
        let dir = std::env::temp_dir().join(format!("dz-given-up-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "prior").unwrap();
        for (missing, gap, waits) in gaps(has_lasting_numbers(&dir.join("a.txt"))) {
            for is_cancelled in [true, false] {
                for (is_moved, change) in [(true, Some(SECOND)), (true, Some(SECOND + 1)), (true, Some(SECOND - 60)), (false, Some(SECOND)), (true, None), (false, None)] {
                    let what = format!("{missing:?} {gap:?} {waits} {is_cancelled} {is_moved} {change:?}");
                    fs::create_dir_all(&dir).unwrap();
                    fs::write(dir.join("a.txt"), "prior").unwrap();
                    let intrude = move |path: &Path| {
                        let saved = path.with_file_name("saved.txt");
                        if is_moved {
                            fs::rename(path, &saved).unwrap();
                        }
                        if let Some(second) = change {
                            write_at(if is_moved { &saved } else { path }, "other", second);
                        }
                    };
                    let stop = move |shared: &Shared| if is_cancelled { shared.progress.control.cancel() } else { shared.stop(Error::Corrupt) };
                    let (shared, left) = without(missing, || disturb(&dir, gap, waits, intrude, stop));
                    // If it was its turn already, damage somewhere else does not matter any more.
                    let is_replaced = !is_cancelled && change.is_none() && matches!(gap, Gap::First | Gap::Reader);
                    assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), if is_replaced { "fresh" } else { "prior" }, "{what}");
                    assert_eq!((lock(&shared.succeeded).len(), lock(&shared.failures).len()), if is_replaced { (1, 0) } else { (0, 1) }, "{what}");
                    // What is still the same goes away, wherever it is.
                    assert_eq!((left.len(), names_in(&dir).len()), if change.is_some() { (1, 2) } else { (0, 1) }, "{what}: {left:?}");
                    assert!(left.iter().all(|problem| fs::read(&problem.path).unwrap() == b"other" && problem.path.ends_with("saved.txt") == is_moved), "{what}: {left:?}");
                    util::remove_tree(&dir).unwrap();
                }
            }
        }
    }

    /// The same if the work was given up while a finished file was still waiting in the write queue.
    #[test]
    fn what_was_waiting_in_the_queue_does_not_go_away_either() {
        let dir = std::env::temp_dir().join(format!("dz-queued-{}", util::unique_id()));
        for is_cancelled in [true, false] {
            for (no_delete, read_only, intrude_change) in [
                (false, false, false),
                (false, true, false),
                (true, false, false),
                (true, false, true),
            ] {
                let what = format!("{is_cancelled} {no_delete} {read_only} {intrude_change}");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("a.txt"), "prior").unwrap();
                let entry = plain_entry(0, dir.join("a.txt"), true);
                let shared = Arc::new(Shared {
                    waiting: Some(Mutex::default()),
                    ..Shared::new(HashMap::from([(0, entry)]), Arc::default())
                });
                let missing: &[Ability] = if read_only { &[Ability::FreeNames] } else { &[] };
                READ_AGAIN.set(0);
                let left = without(missing, || {
                    let (mut file, path) = if no_delete {
                        let path = shared.entries[&0].first_path();
                        let file = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
                        (file, path)
                    } else {
                        shared.create(&shared.entries[&0], true).unwrap()
                    };
                    file.write_all(b"fresh").unwrap();
                    let stamp = SECOND;
                    file.set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(stamp))).unwrap();
                    if read_only {
                        let mut perms = fs::metadata(&path).unwrap().permissions();
                        perms.set_readonly(true);
                        fs::set_permissions(&path, perms).unwrap();
                    }
                    let written = Written::of(b"fresh", &shared.entries[&0]);
                    assert!(written.sum.is_some(), "{what}");
                    shared.push(Task { index: 0, data: Finished::Large(file, path.clone(), written), good: true });
                    if is_cancelled {
                        shared.progress.control.cancel();
                    } else {
                        shared.stop(Error::Changed);
                    }
                    let done = CloseQueue(&shared);
                    let run = || {
                        drop(done);
                        shared.writer_loop();
                        shared.clear_away()
                    };
                    if intrude_change {
                        let target = path.clone();
                        let mut done_once = false;
                        with_intruder(
                            move |at: &Path| {
                                if at != target || done_once {
                                    return;
                                }
                                done_once = true;
                                let saved = at.with_file_name("saved.txt");
                                fs::rename(at, &saved).unwrap();
                                write_at(&saved, "other", stamp);
                            },
                            run,
                        )
                    } else {
                        run()
                    }
                });
                assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "prior", "{what}");
                if intrude_change {
                    assert_eq!((left.len(), names_in(&dir).len()), (1, 2), "{what}: {left:?}");
                    assert!(left[0].path.ends_with("saved.txt") && fs::read(&left[0].path).unwrap() == b"other", "{what}: {left:?}");
                } else {
                    assert_eq!((left, names_in(&dir)), (vec![], vec!["a.txt".to_string()]), "{what}");
                    if !no_delete {
                        assert_eq!(READ_AGAIN.get(), 0, "{what}");
                    }
                }
                util::remove_tree(&dir).unwrap();
            }
        }
    }

    /// As long as nobody has to close it, nobody else gets at it either. So it does not have to be read again, which would take as long as
    /// writing it.
    #[test]
    fn a_file_is_not_read_again_without_a_reason() {
        let dir = std::env::temp_dir().join(format!("dz-once-{}", util::unique_id()));
        for missing in [&[][..], &[Ability::FreeNames], &[Ability::Reopen], &[Ability::Numbers]] {
            for waits in [false, true] {
                // Whether it works, it is given up before that, or somebody is using the old one.
                for end in 0..3 {
                    let what = format!("{missing:?} {waits} {end}");
                    fs::create_dir_all(&dir).unwrap();
                    fs::write(dir.join("a.txt"), "prior").unwrap();
                    let shared = Shared::new(HashMap::from([(0, plain_entry(0, dir.join("a.txt"), true))]), Arc::default());
                    let shared = Shared { waiting: waits.then(Mutex::default), ..shared };
                    let reader = (end == 2).then(|| identity::hold(&dir.join("a.txt")).unwrap());
                    READ_AGAIN.set(0);
                    without(missing, || {
                        let (mut file, path) = shared.create(&shared.entries[&0], true).unwrap();
                        file.write_all(b"fresh").unwrap();
                        let is_reachable = |path: &Path| OpenOptions::new().write(true).open(path).is_ok() || fs::rename(path, dir.join("saved.txt")).is_ok() || fs::remove_file(path).is_ok();
                        assert!(!is_reachable(&path), "{what}");
                        if end == 1 && !waits {
                            shared.progress.control.cancel();
                        }
                        let result = finish(&shared, 0, file, path.clone(), b"fresh");
                        assert_eq!(result.is_ok(), waits || end == 0, "{what}");
                        if waits {
                            assert!(path.exists() && !is_reachable(&path), "{what}");
                            if end == 1 {
                                shared.progress.control.cancel();
                            }
                            shared.replace_all();
                        }
                        assert_eq!((shared.clear_away(), READ_AGAIN.get()), (vec![], 0), "{what}");
                    });
                    drop(reader);
                    assert_eq!((names_in(&dir), fs::read(dir.join("a.txt")).unwrap()), (vec!["a.txt".to_string()], if end == 0 { b"fresh" } else { b"prior" }.to_vec()), "{what}");
                    util::remove_tree(&dir).unwrap();
                }
            }
        }
    }
    /// Where a file cannot be found again, it has to stay open, and there is a limit to that.
    #[test]
    fn no_more_files_wait_than_can_be_held() {
        let dir = std::env::temp_dir().join(format!("dz-too-many-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        for missing in [&[][..], &[Ability::Reopen], &[Ability::Numbers]] {
            let path = |index: u32| dir.join(format!("{index}.txt"));
            (0..5).for_each(|index| fs::write(path(index), "prior").unwrap());
            let is_found = missing.is_empty() && has_lasting_numbers(&path(0));
            let entries = (0..5).map(|index| (index, plain_entry(index, path(index), true))).collect();
            let shared = Shared { waiting: Some(Mutex::default()), most_held: 2, ..Shared::new(entries, Arc::default()) };
            READ_AGAIN.set(0);
            without(missing, || {
                finish_all(&shared, b"fresh");
                let (count, open) = {
                    let waiting = lock(shared.waiting.as_ref().unwrap());
                    (waiting.len(), waiting.iter().filter(|waiting| waiting.own.is_open()).count())
                };
                assert_eq!((count, open), (if is_found { 5 } else { 2 }, 2), "{missing:?}");
                // All others are gone already, so nothing is open for them either.
                assert_eq!((lock(&shared.unfinished).len(), names_in(&dir).len()), (0, 5 + count), "{missing:?}");
                shared.replace_all();
                // Only what was let go is read again.
                assert_eq!((shared.clear_away(), READ_AGAIN.get() as usize), (vec![], count - open), "{missing:?}");
                let texts: Vec<String> = (0..5).map(|index| fs::read_to_string(path(index)).unwrap()).collect();
                assert_eq!(texts, if is_found { ["fresh"; 5] } else { ["fresh", "fresh", "prior", "prior", "prior"] }, "{missing:?}");
                let failures = lock(&shared.failures);
                assert!(failures.len() == 5 - count && failures.values().all(|problem| problem.reason.contains("2개보다 많은데")), "{missing:?}: {failures:?}");
                assert_eq!((names_in(&dir).len(), shared.written.load(Ordering::Relaxed), shared.progress.files_done.load(Ordering::Relaxed)), (5, count as u64, 5), "{missing:?}");
            });
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Between the decision and the very end, something else can come to where the old file was.
    #[test]
    fn nothing_but_the_old_file_makes_room() {
        let dir = std::env::temp_dir().join(format!("dz-over-{}", util::unique_id()));
        const OLD_DRIVE: &[Ability] = &[Ability::FreeNames];
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Change {
            Nothing,
            Moved,
            Protected,
            Written,
            Rounded,
            Twin,
            Deleted,
        }
        // The third time is after the newer way to replace a file has not worked.
        const NO_NUMBERS: &[Ability] = &[Ability::Numbers];
        const NOTHING_NEW: &[Ability] = &[Ability::Numbers, Ability::FreeNames];
        const CLOSING: &[Ability] = &[Ability::NameOpen];
        let cases = [(&[][..], 1), (&[], 2), (OLD_DRIVE, 2), (OLD_DRIVE, 3), (NO_NUMBERS, 1), (NO_NUMBERS, 2), (NOTHING_NEW, 3), (CLOSING, 5)];
        let changes = [Change::Nothing, Change::Moved, Change::Protected, Change::Written, Change::Rounded, Change::Twin, Change::Deleted];
        for (missing, time) in cases {
            for change in changes {
                // An ordinary file, a second name, and a copy.
                for kind in 0..3 {
                    // A second name was never open for writing.
                    let time = if missing == CLOSING && kind == 1 { 2 } else { time };
                    let what = format!("{missing:?} {time} {change:?} {kind}");
                    fs::create_dir_all(&dir).unwrap();
                    let path = dir.join("a.txt");
                    for (name, text) in [("a.txt", "prior"), ("saved", "saved!"), ("twin", "twin!"), ("source", "fresh")] {
                        write_at(&dir.join(name), text, SECOND);
                    }
                    // Where files have numbers, even one that looks the same is known as another one. Everywhere else, the user has to get what was
                    // asked for, so there only length and time count.
                    let has_numbers = !missing.contains(&Ability::Numbers) && has_lasting_numbers(&path);
                    // Some disks only keep every other second, and on those, nobody can tell this one from the next.
                    let is_exact = path.metadata().unwrap().modified().unwrap() == SystemTime::UNIX_EPOCH + Duration::from_secs(SECOND);
                    let later = SECOND + if is_exact { 1 } else { 60 };
                    without(missing, || {
                        let entry = Entry { over: Seen::at(&path).ok(), ..plain_entry(0, path.clone(), true) };
                        assert!(entry.over.is_some());
                        let over = entry.over;
                        let mut shared = Shared::new(HashMap::from([(0, entry)]), Arc::default());
                        if change == Change::Protected {
                            shared.protected.add(&dir.join("saved"));
                        }
                        let (mut times, target) = (0, path.clone());
                        let intruder = move |path: &Path| {
                            times += (path == target) as u32;
                            if path == target && times == time {
                                match change {
                                    Change::Nothing => {}
                                    Change::Moved | Change::Protected => fs::rename(path.with_file_name("saved"), path).unwrap(),
                                    Change::Written => fs::write(path, "saved!").unwrap(),
                                    // From an odd second to the next even one, as if it had only been rounded.
                                    Change::Rounded => write_at(path, "PRIOR", later),
                                    Change::Twin => fs::rename(path.with_file_name("twin"), path).unwrap(),
                                    Change::Deleted => delete(path),
                                }
                            }
                        };
                        let source = dir.join("source");
                        let made = with_intruder(intruder, || match kind {
                            0 => {
                                let (mut file, name) = shared.create(&shared.entries[&0], true).unwrap();
                                file.write_all(b"fresh").unwrap();
                                finish(&shared, 0, file, name, b"fresh").unwrap();
                                lock(&shared.made).remove(&0).unwrap()
                            }
                            _ => {
                                let link = if kind == 1 { Link::Hard("source".into()) } else { Link::Symbolic(Some("source".into())) };
                                let link = PendingLink { index: 1, name: "a.txt".into(), path: path.clone(), replace: true, only_over: None, over, link };
                                link.place(&Made { path: source.clone(), seen: Seen::of(&source).ok(), replaced: false }, &shared).unwrap()
                            }
                        });
                        let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
                        let theirs = match change {
                            Change::Moved | Change::Protected | Change::Written => Some("saved!"),
                            Change::Rounded => Some("PRIOR"),
                            Change::Twin if has_numbers => Some("twin!"),
                            _ => None,
                        };
                        let expected = theirs.map_or(("fresh", ""), |text| (text, "fresh"));
                        assert_eq!((read("a.txt").as_str(), read("a (2).txt").as_str()), expected, "{what}");
                        let is_replaced = theirs.is_none() && change != Change::Deleted;
                        assert_eq!((made.path, made.replaced), (dir.join(if theirs.is_some() { "a (2).txt" } else { "a.txt" }), is_replaced), "{what}");
                        assert!(names_in(&dir).iter().all(|name| !name.ends_with(".tmp")) && shared.clear_away().is_empty(), "{what}");
                    });
                    util::remove_tree(&dir).unwrap();
                }
            }
        }
    }

    /// Whatever has been put behind a gzip file is where its size would be.
    #[test]
    fn a_gzip_file_cannot_hold_more_than_is_possible() {
        let plan = |handler: &str, packed_size: u64| {
            let mut info = ArchiveInfo::pretend(handler, &[1_701_273_954]);
            info.packed_size = packed_size;
            let plan = make_plan(&info, &ExtractOptions::smart(Path::new(r"Q:\nowhere")), false, None).unwrap();
            (plan.bytes, plan.entries[&0].size)
        };
        assert_eq!([plan("gzip", 30), plan("gzip", 1 << 20)], [(0, None); 2]);
        let known = (1_701_273_954, Some(1_701_273_954));
        assert_eq!([plan("gzip", 2 << 20), plan("xz", 30)], [known; 2]);
    }

    /// Nobody would look for something that was never finished.
    #[test]
    fn unfinished_files_go_away_or_are_told() {
        let dir = std::env::temp_dir().join(format!("dz-unfinished-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let shared = Shared::new(HashMap::new(), Arc::default());
        let left = || shared.clear_away().into_iter().map(|problem| PathBuf::from(problem.path)).collect::<Vec<_>>();
        // As in a folder that takes in everything and gives nothing back, it cannot be deleted by the hand that writes it.
        let begin = |name: &str| {
            let path = dir.join(name);
            let mut file = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
            file.write_all(b"mine").unwrap();
            (file, path)
        };
        let (file, path) = begin("a.tmp");
        shared.discard(file, path);
        assert_eq!((names_in(&dir), left()), (vec![], vec![]));
        // Somebody puts another one there.
        let (file, path) = begin("b.tmp");
        with_intruder(|path| put_another(path, move_away), || shared.discard(file, path));
        assert_eq!((names_in(&dir), left(), fs::read(dir.join("b.tmp")).unwrap()), (vec!["b.tmp".to_string()], vec![], b"xxxx".to_vec()));
        // Somebody reads it and does not want it to go away, wherever it is.
        let (file, path) = begin("c.tmp");
        let reader = OpenOptions::new().read(true).share_mode(3).open(&path).unwrap();
        shared.discard(file, path.clone());
        assert_eq!((names_in(&dir), left()), (vec!["b.tmp".to_string(), "c.tmp".into()], vec![path]));
        drop(reader);
        let readers = Arc::<Mutex<Vec<File>>>::default();
        let (file, path) = begin("d.tmp");
        let theirs = readers.clone();
        let intruder = move |path: &Path| {
            move_away(path);
            lock(&theirs).push(identity::hold(&path.with_file_name("moved.bin")).unwrap());
        };
        with_intruder(intruder, || shared.discard(file, path));
        let told = left();
        assert!(told.len() == 1 && told[0].is_absolute() && told[0].ends_with("moved.bin") && told[0].exists(), "{told:?}");
        // As soon as they are done with it, it goes away after all.
        let (file, path) = begin("e.tmp");
        let theirs = readers.clone();
        with_intruder(move |path| lock(&theirs).push(identity::hold(path).unwrap()), || shared.discard(file, path));
        assert!(dir.join("e.tmp").exists());
        lock(&readers).clear();
        assert_eq!((left(), dir.join("e.tmp").exists()), (vec![], false));

        // Whoever holds on to many of them does not make anybody wait for each one, neither before they are finished nor after that.
        let attempts = Rc::<Cell<u32>>::default();
        for number in 0..40 {
            let (theirs, count) = (readers.clone(), attempts.clone());
            let intruder = move |path: &Path| match is_temporary(path) {
                true => lock(&theirs).push(identity::hold(path).unwrap()),
                false => count.set(count.get() + 1),
            };
            let (file, path) = begin(&format!("{number}.tmp"));
            if number < 20 {
                with_intruder(intruder, || shared.discard(file, path));
            } else {
                assert!(with_intruder(intruder, || shared.settle(&plain_entry(number, dir.join("a.txt"), true), Own::close(file, path))).is_err());
            }
        }
        assert_eq!((attempts.get(), shared.in_vain.load(Ordering::Relaxed)), (7 + 6 + 5 + 4 + 3 + 15 * 2, 20));
        // For every one of them, this would take 50 seconds. For all of them together, it is little more than one.
        let since = Instant::now();
        assert!(left().len() == 40 && since.elapsed().as_secs() < 15, "{:?}", since.elapsed());
        lock(&readers).clear();

        // It is worth it again as soon as somebody lets go in time.
        let (file, path) = begin("f.tmp");
        let (theirs, mut attempts) = (readers.clone(), 0);
        let intruder = move |path: &Path| {
            attempts += !is_temporary(path) as u32;
            match attempts {
                0 => lock(&theirs).push(identity::hold(path).unwrap()),
                2 => lock(&theirs).clear(),
                _ => {}
            }
        };
        let made = with_intruder(intruder, || shared.settle(&plain_entry(0, dir.join("a.txt"), true), Own::close(file, path))).unwrap();
        assert_eq!((made.path, shared.in_vain.load(Ordering::Relaxed)), (dir.join("a.txt"), 0));
        util::remove_tree(&dir).unwrap();
    }

    /// Also if everything else has worked. Links are put there last, and on this thread.
    #[test]
    fn what_could_not_be_finished_is_told_in_the_end() {
        let dir = std::env::temp_dir().join(format!("dz-told-{}", util::unique_id()));
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        tar_with_link(&dir.join("l.tar"));
        let archive = Archive::open(&dir.join("l.tar"), &Default::default()).unwrap();
        let options = |conflict: Conflict| ExtractOptions { layout: Layout::Flat, conflict, ..ExtractOptions::smart(&out) };
        for conflict in [Conflict::Overwrite, Conflict::OverwriteOlder] {
            let plan = make_plan(&archive.info, &options(conflict), false, None).unwrap();
            let conditions = plan.entries.values().map(|entry| entry.only_over).chain(plan.links.iter().map(|link| link.only_over));
            let expected = archive.info.items[0].modified.filter(|_| conflict == Conflict::OverwriteOlder);
            assert!(expected.is_some() == (conflict == Conflict::OverwriteOlder) && conditions.collect::<Vec<_>>() == [expected; 2]);
        }
        for cancels in [false, true] {
            fs::write(out.join("b.txt"), "old").unwrap();
            let (progress, readers) = (Arc::<Progress>::default(), Rc::<RefCell<Vec<File>>>::default());
            let (control, theirs) = (progress.control.clone(), readers.clone());
            let intruder = move |path: &Path| if let (true, Ok(reader)) = (is_temporary(path), identity::hold(path)) {
                theirs.borrow_mut().push(reader);
                if cancels {
                    control.cancel();
                }
            };
            let result = with_intruder(intruder, || extract(&archive, &options(Conflict::Overwrite), &progress));
            assert_eq!((result.is_ok_and(|outcome| outcome.files == 1 && outcome.skipped.len() == 1), readers.borrow().len()), (!cancels, 1));
            // A second name is still the same file, and that is in use.
            let (names, left) = (names_in(&out), std::mem::take(&mut *lock(&progress.left)));
            let expected: Vec<&String> = names.iter().filter(|name| *name != "b.txt" && (cancels || *name != "a.txt")).collect();
            assert!(!expected.is_empty() && left.iter().map(|problem| problem.path.rsplit_once('\\').unwrap().1).collect::<Vec<_>>() == expected, "{names:?} {left:?}");
            assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"old");
            readers.borrow_mut().clear();
            util::remove_tree(&out).unwrap();
            fs::create_dir_all(&out).unwrap();
        }
        drop(archive);
        util::remove_tree(&dir).unwrap();
    }

    /// A link becomes a second name or a copy. Neither takes the place of what others have put there, nor is it mistaken for that.
    #[test]
    fn links_become_files_like_the_others() {
        let dir = std::env::temp_dir().join(format!("dz-links-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let (source, path) = (dir.join("a.bin"), dir.join("b.bin"));
        let data = numbers(2 * MB + 5, 7);
        let mark = b"[ZoneTransfer]\r\nZoneId=3\r\n".to_vec();
        let begin = |has_mark: bool| {
            util::remove_tree(&dir).unwrap();
            fs::create_dir_all(&dir).unwrap();
            fs::write(&source, &data).unwrap();
            let has_mark = has_mark && fs::write(mark_of(&source), &mark).is_ok();
            let file = File::options().write(true).open(&source).unwrap();
            // Some disks only count every other second.
            const YEAR_2020: u64 = 132_223_104_000_000_000;
            apply_metadata(&file, Times { created: Some(YEAR_2020), accessed: None, modified: Some(YEAR_2020 + 600_000_000) }, 0x2);
            has_mark
        };
        let shared = || Arc::new(Shared { mark: Some(mark.clone()), ..Shared::new(HashMap::new(), Arc::default()) });
        let link = |is_hard: bool, replace: bool| {
            let link = if is_hard { Link::Hard("a.bin".into()) } else { Link::Symbolic(Some("a.bin".into())) };
            PendingLink { index: 1, name: "b.bin".into(), path: path.clone(), replace, only_over: None, over: None, link }
        };
        let original = || Made { path: source.clone(), seen: Seen::of(&source).ok(), replaced: false };
        let has_hard_links = disk_has(&dir, HARD_LINKS);
        for (is_hard, replace) in [(true, false), (true, true), (false, false), (false, true)] {
            for wants_mark in [false, true] {
                let has_mark = begin(wants_mark);
                if replace {
                    fs::write(&path, "old").unwrap();
                }
                let shared = shared();
                assert_eq!(link(is_hard, replace).place(&original(), &shared).unwrap().path, path);
                assert!(fs::read(&path).unwrap() == data && names_in(&dir) == ["a.bin", "b.bin"]);
                // A new name turns on the last one of the attributes.
                let about = |path: &Path| path.metadata().map(|meta| (meta.creation_time(), meta.last_write_time(), meta.file_attributes() | 0x20)).unwrap();
                assert_eq!((about(&path), File::open(mark_of(&path)).is_ok()), (about(&source), has_mark), "{is_hard} {replace}");
                let is_one = Seen::of(&source).unwrap().is(&File::open(&path).unwrap()).unwrap();
                assert_eq!(is_one, is_hard && has_hard_links);
                let made = std::mem::take(&mut *lock(&shared.made)).into_values().next().unwrap();
                assert!(made.replaced == replace && made.seen.unwrap().hold(&path).unwrap().is_some());
            }

            // Somebody puts another one there right after it was made. Only its path leads to a second name, but the hand that has written
            // a copy knows where that is.
            begin(false);
            if replace {
                fs::write(&path, "old").unwrap();
            }
            let (shared, is_link, mut is_done) = (shared(), is_hard && has_hard_links, false);
            let intruder = move |path: &Path| {
                if !is_done && path.exists() && (is_temporary(path) || is_link && !replace) {
                    is_done = true;
                    put_another(path, if is_link { delete } else { move_away });
                }
            };
            // What replaces another file is only closed before that where nothing else works.
            let missing = if replace { &[Ability::NameOpen][..] } else { &[] };
            let result = without(missing, || with_intruder(intruder, || link(is_hard, replace).place(&original(), &shared)));
            assert_eq!(result.is_ok(), !is_link, "{is_hard} {replace}");
            let is_theirs = |name: &&String| fs::read(dir.join(name)).unwrap().iter().all(|byte| *byte == b'x');
            let (names, theirs) = (names_in(&dir), (is_link || replace) as usize);
            assert_eq!((names.len(), names.iter().filter(is_theirs).count()), (2 + (theirs == 1 && replace) as usize, theirs), "{is_hard} {replace} {names:?}");
            let expected = if !is_link { data.clone() } else if replace { b"old".to_vec() } else { vec![b'x'; data.len()] };
            assert!(fs::read(&source).unwrap() == data && fs::read(&path).unwrap() == expected, "{is_hard} {replace}");
            assert_eq!(shared.clear_away(), []);
            // What has a name that nobody would look for is told.
            let told = std::mem::take(&mut *lock(&shared.progress.left));
            assert_eq!(told.len(), (is_link && replace) as usize);
            assert!(told.iter().all(|problem| is_temporary(Path::new(&problem.path)) && Path::new(&problem.path).exists()), "{told:?}");
            if is_link {
                begin(false);
                let result = with_intruder(delete, || link(is_hard, replace).place(&original(), &shared));
                assert_eq!((result.unwrap_err().kind(), lock(&shared.progress.left).len()), (io::ErrorKind::NotFound, 0));
            }

            // Somebody has written to the original, which is still the same file. If there is another one, nothing is made of that, whatever it
            // looks like from outside.
            for is_changed in [true, false] {
                for is_late in [false, true] {
                    begin(false);
                    if replace {
                        fs::write(&path, "old").unwrap();
                    }
                    let (known, mut is_done) = (original(), false);
                    let intrude = move |path: &Path| if is_changed { fs::write(path, "changed").unwrap() } else { put_another(path, move_away) };
                    // A hard link is there before anybody could get in the way.
                    let (is_late, at) = (is_late && !is_link, source.clone());
                    if !is_late {
                        intrude(&source);
                    }
                    let intruder = move |path: &Path| {
                        if is_late && !is_done && path == at {
                            is_done = true;
                            intrude(path);
                        }
                    };
                    // While the original is open, any kind of number tells it from others.
                    let is_accepted = is_changed || !is_late && !has_lasting_numbers(&source);
                    let result = with_intruder(intruder, || link(is_hard, replace).place(&known, &shared));
                    assert_eq!(result.is_ok(), is_accepted, "{is_hard} {replace} {is_changed} {is_late}");
                    let mut expected = if is_changed { vec!["a.bin"] } else { vec!["a.bin", "moved.bin"] };
                    if is_accepted || replace {
                        expected.insert(1, "b.bin");
                    }
                    assert_eq!((names_in(&dir), lock(&shared.progress.left).len()), (expected.iter().map(|name| name.to_string()).collect(), 0));
                    if is_changed || replace && !is_accepted {
                        assert_eq!(fs::read(&path).unwrap(), if is_changed { b"changed".to_vec() } else { b"old".to_vec() });
                    }
                }
            }

            // Something has that name already, although nobody has seen it, or it is newer than what may be replaced.
            begin(false);
            fs::write(&path, "theirs").unwrap();
            let result = PendingLink { only_over: Some(1), ..link(is_hard, replace) }.place(&original(), &shared);
            if replace {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other);
            } else {
                assert!(result.unwrap().path == dir.join("b (2).bin") && fs::read(dir.join("b (2).bin")).unwrap() == data);
            }
            assert!(fs::read(&path).unwrap() == b"theirs" && names_in(&dir).len() == 3 - replace as usize);
        }

        // Whoever cancels does not wait for a large copy.
        for replace in [false, true] {
            begin(false);
            if replace {
                fs::write(&path, "old").unwrap();
            }
            let shared = shared();
            let progress = shared.progress.clone();
            let result = with_intruder(move |_| progress.control.cancel(), || link(false, replace).place(&original(), &shared));
            assert_eq!((result.unwrap_err().kind(), names_in(&dir).len()), (io::ErrorKind::Interrupted, 1 + replace as usize));
            assert!(!replace || fs::read(&path).unwrap() == b"old");
        }

        // Somebody is still writing to the original. Nobody waits for that as long as the first time over and over again.
        begin(false);
        let (shared, write) = (shared(), || File::options().append(true).open(&source).unwrap());
        let mut writer = Some(write());
        shared.in_vain.store(MOST_RETRIES, Ordering::Relaxed);
        for count in 1..=3 {
            assert!(util::is_in_use(&link(false, false).place(&original(), &shared).unwrap_err()));
            assert_eq!(shared.in_vain.load(Ordering::Relaxed), MOST_RETRIES + count);
        }
        // This time, they are done with it a moment later.
        let mut attempts = 0;
        let intruder = move |_: &Path| {
            attempts += 1;
            drop(writer.take_if(|_| attempts == 2));
        };
        let made = with_intruder(intruder, || link(false, false).place(&original(), &shared)).unwrap();
        assert!(made.path == path && shared.in_vain.load(Ordering::Relaxed) == 0);
        // Whoever cancels does not wait for them either.
        let (writer, progress) = (write(), shared.progress.clone());
        let result = with_intruder(move |_| progress.control.cancel(), || link(false, false).place(&original(), &shared));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        drop(writer);
        util::remove_tree(&dir).unwrap();
    }

    /// 7-Zip may stop in the middle of a file and never say how it went.
    #[test]
    fn files_without_a_verdict_do_not_stay() {
        let dir = std::env::temp_dir().join(format!("dz-verdict-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0.mp4"), "old").unwrap();
        let entry = |index: u32| Entry { size: Some(3 << 20), ..plain_entry(index, dir.join(format!("{index}.mp4")), index == 0) };
        let sink = DiskSink {
            shared: Arc::new(Shared::new((0..2).map(|i| (i, entry(i))).collect(), Arc::default())),
            encrypted: Arc::default(),
            whole: true,
            completed: AtomicU64::new(0),
            current: Mutex::new(None),
        };
        for index in 0..2 {
            sink.begin(index).unwrap().unwrap().write(&[1; 2 << 20]).unwrap();
        }
        drop(sink);
        let left: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["0.mp4"]);
        assert_eq!(fs::read(dir.join("0.mp4")).unwrap(), b"old");
        util::remove_tree(&dir).unwrap();
    }

    const MB: usize = 1 << 20;

    /// Every place in it looks different, so that chunks in the wrong order are noticed. Still, it can be compressed.
    fn numbers(len: usize, seed: u32) -> Vec<u8> {
        (0u32..).flat_map(|i| (i ^ seed).wrapping_mul(2654435761).to_string().into_bytes()).take(len).collect()
    }

    fn sink_of(shared: Shared) -> DiskSink {
        DiskSink { shared: Arc::new(shared), encrypted: Arc::default(), whole: true, completed: AtomicU64::new(0), current: Mutex::new(None) }
    }

    fn is_piped(sink: &DiskSink) -> bool {
        lock(&sink.current).as_ref().is_some_and(|target| matches!(&*lock(&target.output), Output::Large(large) if large.pipe.is_some()))
    }

    /// Lets the writers do what is left, and makes sure that nothing is held in memory after that.
    fn write_rest(shared: &Shared) {
        drop(CloseQueue(shared));
        shared.writer_loop();
        let queue = lock(&shared.queue);
        assert_eq!((queue.bytes, queue.piped), (0, 0));
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// A part of it would look like the whole if the computer went down in between. Whatever others do meanwhile, they keep what is theirs.
    #[test]
    fn large_files_get_their_name_at_the_end() {
        let dir = std::env::temp_dir().join(format!("dz-late-name-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.bin");
        let shared = |entry: Entry| Shared { mark: Some(b"mark".to_vec()), ..Shared::new(HashMap::from([(0, entry)]), Arc::default()) };
        let new = || Entry { mark: true, ..plain_entry(0, path.clone(), false) };
        // What is there in the end after somebody has done something to the file while it was written, and to its name right before it got that.
        let write = |shared: Shared, missing: &'static [Ability], before: &dyn Fn(&Path), at_the_end: fn(&Path)| {
            let (mut file, name) = shared.create(&shared.entries[&0], true).unwrap();
            file.write_all(b"mine").unwrap();
            assert_eq!((names_in(&dir).len(), is_temporary(&name)), (1, !shared.names_first));
            before(&name);
            let intruder = move |path: &Path| if !is_temporary(path) { at_the_end(path) };
            let result = without(missing, || with_intruder(intruder, || finish(&shared, 0, file, name, b"mine")));
            let made = lock(&shared.made).remove(&0);
            assert!(made.is_some() == result.is_ok() && shared.clear_away().is_empty());
            if let Some(made) = made {
                assert!(!made.replaced && fs::read(&made.path).unwrap() == b"mine" && made.seen.unwrap().hold(&made.path).unwrap().is_some());
                assert!(fs::read(mark_of(&made.path)).is_ok_and(|mark| mark == b"mark") || !disk_has(&dir, STREAMS));
            }
            let there: Vec<String> = names_in(&dir).iter().map(|name| format!("{name}: {}", fs::read_to_string(dir.join(name)).unwrap())).collect();
            names_in(&dir).iter().for_each(|name| fs::remove_file(dir.join(name)).unwrap());
            (result.map_err(|e| e.kind()), there.join(", "))
        };
        // Where it cannot get another name before it is closed, it gets one after that.
        for missing in [&[][..], &[Ability::NameOpen], &[Ability::NameOpen, Ability::Reopen]] {
            assert_eq!(write(shared(new()), missing, &|_| (), |_| ()), (Ok(()), "a.bin: mine".into()), "{missing:?}");
            let expected = (Ok(()), "a (2).bin: mine, a.bin: theirs".into());
            assert_eq!(write(shared(new()), missing, &|_| fs::write(&path, "theirs").unwrap(), |_| ()), expected, "{missing:?}");
            // Somebody is faster twice, and then every time.
            let is_faster = |path: &Path| if !path.ends_with("a (3).bin") { fs::write(path, "theirs").unwrap() };
            let expected = (Ok(()), "a (2).bin: theirs, a (3).bin: mine, a.bin: theirs".into());
            assert_eq!(write(shared(new()), missing, &|_| (), is_faster), expected, "{missing:?}");
            let (result, there) = write(shared(new()), missing, &|_| (), |path| fs::write(path, "theirs").unwrap());
            assert!(result == Err(io::ErrorKind::AlreadyExists) && !there.contains("mine") && there.matches("theirs").count() > 10, "{missing:?} {there}");
            // An archive that is still to be extracted has only been moved away for a moment.
            let mut protecting = shared(new());
            protecting.protected.add(&path);
            assert_eq!(write(protecting, missing, &|_| (), |_| ()), (Ok(()), "a (2).bin: mine".into()), "{missing:?}");
        }
        // It is found wherever it is, unless it is gone.
        for missing in [&[][..], &[Ability::NameOpen]] {
            assert_eq!(write(shared(new()), missing, &move_away, |_| ()), (Ok(()), "a.bin: mine".into()), "{missing:?}");
            assert_eq!(write(shared(new()), missing, &delete, |_| ()), (Err(io::ErrorKind::NotFound), String::new()), "{missing:?}");
        }
        // Nothing is left of it where nobody can say what it is called by now.
        for missing in [&[Ability::Places][..], &[Ability::Places, Ability::NameOpen]] {
            assert_eq!(write(shared(new()), missing, &|_| (), |_| ()), (Ok(()), "a.bin: mine".into()), "{missing:?}");
            assert_eq!(write(shared(new()), missing, &delete, |_| ()), (Err(io::ErrorKind::NotFound), String::new()), "{missing:?}");
        }
        // Whoever cancels at the last moment has nothing of it.
        let cancelled = shared(new());
        let control = cancelled.progress.control.clone();
        assert_eq!(write(cancelled, &[], &|_| control.cancel(), |_| ()), (Err(io::ErrorKind::Interrupted), String::new()));

        // What takes the name of a file that was there a moment ago does not take its time as well.
        const YEAR_2020: u64 = 132_223_104_000_000_000;
        let created = |path: &Path, year: u64| {
            let times = Times { created: Some(YEAR_2020 - year * 315_360_000_000_000), accessed: None, modified: None };
            apply_metadata(&File::options().write(true).open(path).unwrap(), times, 0);
        };
        fs::write(&path, "old").unwrap();
        created(&path, 5);
        fs::remove_file(&path).unwrap();
        let timed = shared(Entry { times: Times { created: Some(YEAR_2020), accessed: None, modified: Some(YEAR_2020) }, ..new() });
        let (file, name) = timed.create(&timed.entries[&0], true).unwrap();
        finish(&timed, 0, file, name, b"").unwrap();
        let meta = path.metadata().unwrap();
        assert_eq!((meta.creation_time(), meta.last_write_time()), (YEAR_2020, YEAR_2020));
        fs::remove_file(&path).unwrap();

        // On another computer, it has its name from the beginning. Small ones have it everywhere, and so do those that get no other one.
        let on_server = || Shared { names_first: true, ..shared(new()) };
        assert_eq!(write(on_server(), &[], &|_| (), |_| ()), (Ok(()), "a.bin: mine".into()));
        let small = shared(new());
        let begun = [small.create(&small.entries[&0], false), small.create(&small.entries[&0], false), on_server().create(&small.entries[&0], true)];
        assert_eq!(names_in(&dir), ["a.bin"]);
        assert_eq!(begun.map(|begun| begun.map_err(|e| e.kind()).map(|(_, name)| name)), [Ok(path.clone()), Err(io::ErrorKind::AlreadyExists), Err(io::ErrorKind::AlreadyExists)]);
        fs::remove_file(&path).unwrap();
        let in_the_way = |path: &Path| if is_temporary(path) { fs::write(path, "theirs").unwrap() };
        assert_eq!(with_intruder(in_the_way, || small.create(&small.entries[&0], true)).unwrap().1, path);
        names_in(&dir).iter().for_each(|name| fs::remove_file(dir.join(name)).unwrap());
        // Where nobody may take anything out again, the hand that has written a file can still name it.
        if disk_has(&dir, PERMISSIONS) {
            let _one_way = OneWay::new(&dir);
            let shared = shared(new());
            let (file, name) = shared.create(&shared.entries[&0], true).unwrap();
            finish(&shared, 0, file, name, b"").unwrap();
            assert_eq!((names_in(&dir), shared.place_of(0)), (vec!["a.bin".to_string()], Some(path.clone())));
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Whether the size is known or not, and whether there is a thread for writing or not, the same comes out.
    #[test]
    fn large_files_grow_out_of_small_ones() {
        let dir = std::env::temp_dir().join(format!("dz-grow-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let data = numbers(9 * MB + 77, 1);
        // Little by little, exactly in chunks, and more than all chunks together at once.
        for (len, step) in [(MB, 65_536), (MB + 1, 65_536), (3 * MB, MB), (5 * MB + 5, 99_991), (8 * MB, 65_536), (data.len(), 700_001), (data.len(), 5 * MB)] {
            for (is_known, has_room) in [(false, true), (true, true), (false, false)] {
                let mut entry = plain_entry(0, dir.join("a.bin"), false);
                entry.size = is_known.then_some(len as u64);
                let mut shared = Shared::new(HashMap::from([(0, entry)]), Arc::default());
                if !has_room {
                    shared.queue_limit = 1;
                }
                let sink = sink_of(shared);
                let target = sink.begin(0).unwrap().unwrap();
                data[..len].chunks(step).for_each(|piece| target.write(piece).unwrap());
                let is_worth_it = len > MB && !(is_known && len < PIPE_FROM as usize);
                assert_eq!(is_piped(&sink), has_room && is_worth_it, "{len} {step} {is_known}");
                // Until then, nobody could take it for the whole.
                assert!(names_in(&dir).iter().all(|name| is_temporary(Path::new(name))), "{len} {step} {is_known}");
                sink.end(0, op_result::OK).unwrap();
                write_rest(&sink.shared);
                assert!(fs::read(dir.join("a.bin")).unwrap() == data[..len], "{len} {step} {is_known} {has_room}");
                assert_eq!(sink.shared.written.load(Ordering::Relaxed), 1);
                fs::remove_file(dir.join("a.bin")).unwrap();
            }
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Whoever gets no memory for a pipe writes without one, and small files never have to wait for the large ones.
    #[test]
    fn pipes_stay_within_the_memory_of_the_queue() {
        let dir = std::env::temp_dir().join(format!("dz-pipes-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let entries = (0..6).map(|i| (i, plain_entry(i, dir.join(i.to_string()), false))).collect();
        let shared = Arc::new(Shared { queue_limit: 4 * PIPE_CHUNKS * MB, ..Shared::new(entries, Arc::default()) });
        let sinks: Vec<_> = (0..5).map(|_| DiskSink { shared: shared.clone(), ..sink_of(Shared::new(HashMap::new(), Arc::default())) }).collect();
        let data: Vec<_> = (0..5).map(|i| numbers(6 * MB + 1, i)).collect();
        let targets: Vec<_> = (0..).zip(&sinks).map(|(i, sink)| sink.begin(i).unwrap().unwrap()).collect();
        for at in (0..6 * MB).step_by(MB / 2) {
            for (target, data) in targets.iter().zip(&data) {
                target.write(&data[at..at + MB / 2]).unwrap();
            }
            let queue = lock(&shared.queue);
            assert!(queue.piped <= shared.queue_limit / 2 && queue.bytes == queue.piped);
        }
        assert_eq!(sinks.iter().map(is_piped).collect::<Vec<_>>(), [true, true, false, false, false]);
        shared.push(Task { index: 5, good: true, data: Finished::Small(vec![b'x'; MB]) });
        for (i, sink) in (0..).zip(&sinks) {
            targets[i as usize].write(&data[i as usize][6 * MB..]).unwrap();
            sink.end(i, op_result::OK).unwrap();
        }
        write_rest(&shared);
        assert!((0..5).all(|i| fs::read(dir.join(i.to_string())).unwrap() == data[i]));
        assert_eq!(lock(&shared.succeeded).len(), 6);
        util::remove_tree(&dir).unwrap();
    }

    /// However a large file ends other than well, nobody still writes to it, and only what may stay is there.
    #[test]
    fn large_files_that_are_given_up_do_not_stay() {
        let data = numbers(6 * MB + 5, 1);
        for (replace, has_room) in [(false, true), (true, true), (false, false), (true, false)] {
            for case in ["cancelled", "cancelled at the end", "stopped", "damaged", "no verdict"] {
                let dir = std::env::temp_dir().join(format!("dz-given-up-{}", util::unique_id()));
                fs::create_dir_all(&dir).unwrap();
                if replace {
                    fs::write(dir.join("a.mp4"), "old").unwrap();
                }
                let mut shared = Shared::new(HashMap::from([(0, plain_entry(0, dir.join("a.mp4"), replace))]), Arc::default());
                if !has_room {
                    shared.queue_limit = 1;
                }
                let sink = sink_of(shared);
                let shared = sink.shared.clone();
                let target = sink.begin(0).unwrap().unwrap();
                data.chunks(65_536).for_each(|piece| target.write(piece).unwrap());
                assert_eq!(is_piped(&sink), has_room);
                match case {
                    "cancelled" => {
                        shared.progress.control.cancel();
                        while has_room && target.write(&data[..65_536]).is_ok() {}
                        drop((target, sink));
                    }
                    "cancelled at the end" => {
                        shared.progress.control.cancel();
                        let ended = sink.end(0, op_result::OK);
                        assert!(!has_room || ended == Err(Error::Cancelled));
                    }
                    "stopped" => {
                        shared.stop(Error::OutOfMemory);
                        assert_eq!(target.write(&data), Err(Error::OutOfMemory));
                        assert_eq!(sink.end(0, op_result::OK), Err(Error::OutOfMemory));
                    }
                    "damaged" => sink.end(0, op_result::DATA_ERROR).unwrap(),
                    _ => drop((target, sink)),
                }
                write_rest(&shared);
                // What could be read of a damaged file stays, unless it would replace an intact one.
                let is_kept = case == "damaged" && !replace;
                assert_eq!(names_in(&dir).len(), (is_kept || replace) as usize, "{case} {replace} {has_room}");
                if is_kept || replace {
                    let expected = if is_kept { data.as_slice() } else { b"old" };
                    assert!(fs::read(dir.join("a.mp4")).unwrap() == expected, "{case} {replace} {has_room}");
                }
                assert_eq!((lock(&shared.succeeded).len(), lock(&shared.failures).len()), (0, (case == "damaged") as usize));
                util::remove_tree(&dir).unwrap();
            }
        }
    }

    /// The error can come from the thread that writes, long after the data was handed over.
    #[test]
    fn large_files_that_cannot_be_written_do_not_stay() {
        let data = numbers(6 * MB, 1);
        // With so little, the first write comes at the very end.
        for (len, has_room) in [(6 * MB, true), (6 * MB, false), (MB / 2, true), (MB / 2, false)] {
            for is_full in [true, false] {
                let dir = std::env::temp_dir().join(format!("dz-unwritable-{}", util::unique_id()));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("a.mp4"), "old").unwrap();
                let mut shared = Shared::new(HashMap::from([(0, plain_entry(0, dir.join("a.mp4"), true))]), Arc::default());
                if !has_room {
                    shared.queue_limit = 1;
                }
                let sink = sink_of(shared);
                let target = sink.begin(0).unwrap().unwrap();
                target.write(&data[..MB]).unwrap();
                target.write(&data[..MB]).unwrap();
                assert_eq!(is_piped(&sink), has_room);
                {
                    let current = lock(&sink.current).clone().unwrap();
                    let mut output = lock(&current.output);
                    let Output::Large(large) = &mut *output else { panic!("not a large file") };
                    if is_full {
                        // No disk has room for all that would come before this.
                        large.file.seek(SeekFrom::Start(1 << 43)).unwrap();
                    } else {
                        // Begins again with a file that can only be read.
                        large.close_pipe().unwrap();
                        large.file = OpenOptions::new().read(true).share_mode(7).open(&large.path).unwrap();
                    }
                }
                let written = data[..len].chunks(65_536).try_for_each(|piece| target.write(piece));
                let ended = sink.end(0, op_result::OK);
                write_rest(&sink.shared);
                if is_full {
                    assert!(matches!(written.and(ended), Err(Error::NoSpace { .. })), "{len} {has_room}");
                } else {
                    assert_eq!((written, ended), (Ok(()), Ok(())));
                    assert_eq!(lock(&sink.shared.failures).len(), 1, "{len} {has_room}");
                    assert!(lock(&sink.shared.write_failure).is_some());
                }
                assert_eq!((names_in(&dir), fs::read(dir.join("a.mp4")).unwrap()), (vec!["a.mp4".to_string()], b"old".to_vec()));
                assert!(lock(&sink.shared.succeeded).is_empty());
                util::remove_tree(&dir).unwrap();
            }
        }
    }

    /// On a memory card, a film can be too large although there is room for it. That is no reason to delete everything else again.
    #[test]
    fn files_too_large_for_the_disk_do_not_take_the_others_with_them() {
        let dir = std::env::temp_dir().join(format!("dz-too-large-{}", util::unique_id()));
        let (input, out) = (dir.join("in"), dir.join("out"));
        fs::create_dir_all(&input).unwrap();
        const MOST: usize = 5 * MB;
        // One of them is as large as it can get.
        let files = [("a.txt", 10), ("b film.txt", MOST + 1), ("c.txt", MOST), ("d.txt", 2 * MB), ("e film.txt", 2 * MOST), ("f.txt", 20)];
        let files: Vec<_> = (0..).zip(files).map(|(seed, (name, len))| (name, numbers(len, seed))).collect();
        files.iter().for_each(|(name, data)| fs::write(input.join(name), data).unwrap());
        let small: Vec<String> = files.iter().filter(|(_, data)| data.len() <= MOST).map(|(name, _)| name.to_string()).collect();
        for (kind, level) in [(Kind::Zip, Level::Store), (Kind::Zip, Level::Fast), (Kind::SevenZip, Level::Fast)] {
            let path = dir.join(format!("{level:?}.{}", kind.extension()));
            let sources: Vec<PathBuf> = files.iter().map(|(name, _)| input.join(name)).collect();
            create(&sources, &CreateOptions { level, ..CreateOptions::new(path.clone(), kind) }, &Arc::default()).unwrap();
            let check = || {
                let archive = Archive::open(&path, &Default::default()).unwrap();
                for conflict in [Conflict::KeepBoth, Conflict::Overwrite] {
                    let (options, progress) = (ExtractOptions { layout: Layout::Flat, conflict, ..ExtractOptions::smart(&out) }, Arc::<Progress>::default());
                    if conflict == Conflict::Overwrite {
                        // What is there already stays if there is nothing to replace it with.
                        fs::write(out.join("b film.txt"), "old").unwrap();
                    }
                    let outcome = with_file_limit(MOST as u64, || extract(&archive, &options, &progress)).unwrap();
                    let failed: Vec<_> = outcome.failures.iter().map(|problem| (Path::new(&problem.path).file_name().unwrap().to_str().unwrap(), problem.reason.contains("FAT32"))).collect();
                    assert_eq!((outcome.files, failed), (4, vec![("b film.txt", true), ("e film.txt", true)]), "{path:?} {conflict:?}");
                    assert!(!outcome.is_complete() && outcome.placed.len() == 4 && outcome.hold().is_ok() && lock(&progress.left).is_empty());
                    assert_eq!(progress.files_done.load(Ordering::Relaxed), progress.files_total.load(Ordering::Relaxed));
                    for (name, data) in files.iter().filter(|(_, data)| data.len() <= MOST) {
                        assert!(fs::read(out.join(name)).unwrap() == *data, "{path:?} {name}");
                    }
                    if conflict == Conflict::Overwrite {
                        assert_eq!(fs::read(out.join("b film.txt")).unwrap(), b"old");
                        fs::remove_file(out.join("b film.txt")).unwrap();
                    }
                    assert_eq!(names_in(&out), small, "{path:?} {conflict:?}");
                }
                util::remove_tree(&out).unwrap();
            };
            both_ways(|_| check());
            only_7_zip(check);

            // Where there is nothing else, it says why, and nothing is left.
            let archive = Archive::open(&path, &Default::default()).unwrap();
            let film = archive.info.items.iter().find(|item| item.path == "b film.txt").unwrap().index;
            let options = ExtractOptions { selection: Some(Selection { indices: [film].into(), base: String::new() }), ..ExtractOptions::smart(&out) };
            let error = with_file_limit(MOST as u64, || extract(&archive, &options, &Arc::default())).unwrap_err();
            assert!(matches!(&error, Error::Other(why) if why.contains("FAT32") && why.contains("b film.txt")) && !out.exists(), "{error}");
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Some formats do not tell how large a file is, or not the whole truth. Then it turns out while it is written.
    #[test]
    fn a_file_that_gets_too_large_is_the_only_one_that_fails() {
        const MOST: usize = 5 * MB;
        let data = numbers(2 * MOST, 1);
        for (size, has_room) in [(None, true), (None, false), (Some(2 * MB as u64), true), (Some(100), false)] {
            let dir = std::env::temp_dir().join(format!("dz-gets-too-large-{}", util::unique_id()));
            fs::create_dir_all(&dir).unwrap();
            let entries = (0..4).map(|i| (i, Entry { size: size.filter(|_| i == 1), ..plain_entry(i, dir.join(format!("{i}.txt")), false) })).collect();
            let mut shared = Shared { most: Some(MOST as u64), ..Shared::new(entries, Arc::default()) };
            if !has_room {
                shared.queue_limit = 1;
                shared.no_writers = AtomicBool::new(true);
            }
            let sink = sink_of(shared);
            for (index, len) in [(0, 100), (1, 2 * MOST), (2, MOST), (3, 100)] {
                let target = sink.begin(index).unwrap().unwrap();
                data[..len].chunks(65_536).for_each(|piece| target.write(piece).unwrap());
                sink.end(index, op_result::OK).unwrap();
            }
            write_rest(&sink.shared);
            assert_eq!((names_in(&dir), sink.shared.stopped()), (["0.txt", "2.txt", "3.txt"].map(String::from).to_vec(), None), "{size:?} {has_room}");
            assert!(fs::read(dir.join("2.txt")).unwrap() == data[..MOST]);
            let failures = lock(&sink.shared.failures);
            assert!(failures.len() == 1 && failures[&1].reason.contains("FAT32"), "{failures:?}");
            assert!(sink.shared.clear_away().is_empty());
            util::remove_tree(&dir).unwrap();
        }

        // From a real archive that says nothing about it.
        let dir = std::env::temp_dir().join(format!("dz-unknown-size-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("film.bin"), &data).unwrap();
        let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("tar.exe");
        assert!(std::process::Command::new(tar).current_dir(&dir).args(["--bzip2", "-cf", "x.tar.bz2", "film.bin"]).status().unwrap().success());
        let archive = Archive::open(&dir.join("x.tar.bz2"), &Default::default()).unwrap();
        let known = archive.info.items.iter().map(|item| item.size).collect::<Vec<_>>();
        let out = dir.join("out");
        let result = with_file_limit(MOST as u64, || extract(&archive, &ExtractOptions::smart(&out), &Arc::default()));
        assert!(matches!(&result, Err(Error::Other(why)) if why.contains("FAT32")) && !out.exists(), "{known:?} {result:?}");
        assert!(extract(&archive, &ExtractOptions::smart(&out), &Arc::default()).unwrap().is_complete());
        drop(archive);
        util::remove_tree(&dir).unwrap();
    }

    /// Windows calls it a full disk. That is only believed if the file is not about as large as it can get, or if there really is no room.
    #[test]
    fn what_windows_says_about_a_file_that_is_too_large_ends_nothing_else() {
        let data = numbers(6 * MB, 1);
        for has_room in [true, false] {
            for (most, is_limit) in [(Some(8 << 20), true), (Some(u32::MAX as u64), false), (None, false)] {
                let dir = std::env::temp_dir().join(format!("dz-says-full-{}", util::unique_id()));
                fs::create_dir_all(&dir).unwrap();
                let entries = (0..3).map(|i| (i, plain_entry(i, dir.join(format!("{i}.txt")), false))).collect();
                // Whoever has no room for a pipe has nobody else who writes here, so the small files must not wait for that either.
                let shared = Shared { most, no_writers: AtomicBool::new(!has_room), ..Shared::new(entries, Arc::default()) };
                let sink = sink_of(shared);
                let write = |index: u32, data: &[u8], meddle: &dyn Fn()| {
                    let target = sink.begin(index)?.unwrap();
                    data.chunks(65_536).enumerate().try_for_each(|(at, piece)| {
                        if at == 32 {
                            meddle();
                        }
                        target.write(piece)
                    })?;
                    sink.end(index, op_result::OK)
                };
                write(0, b"small", &|| ()).unwrap();
                // No disk has room for all that would come before this.
                let far_away = || {
                    let current = lock(&sink.current).clone().unwrap();
                    let mut output = lock(&current.output);
                    let Output::Large(large) = &mut *output else { panic!("not a large file") };
                    large.file.seek(SeekFrom::Start(1 << 43)).unwrap();
                };
                let result = write(1, &data, &far_away);
                if is_limit {
                    assert_eq!((result, write(2, b"small", &|| ())), (Ok(()), Ok(())));
                    write_rest(&sink.shared);
                    let failures = lock(&sink.shared.failures);
                    assert!(failures.len() == 1 && failures[&1].reason.contains("FAT32"), "{failures:?}");
                    assert_eq!((names_in(&dir), sink.shared.stopped()), (["0.txt", "2.txt"].map(String::from).to_vec(), None));
                } else {
                    assert!(matches!(result, Err(Error::NoSpace { .. })), "{most:?} {has_room} {result:?}");
                    write_rest(&sink.shared);
                    assert!(matches!(sink.shared.stopped(), Some(Error::NoSpace { .. })) && !names_in(&dir).contains(&"1.txt".to_string()));
                }
                util::remove_tree(&dir).unwrap();
            }
        }
    }

    /// From a real archive, several at once, compressed or not.
    #[test]
    fn large_files_come_out_as_they_went_in() {
        let dir = std::env::temp_dir().join(format!("dz-large-{}", util::unique_id()));
        fs::create_dir_all(dir.join("in")).unwrap();
        let sizes = [5 * MB + 123, 8 * MB, 10 * MB + 1, MB + 1, 4 * MB, 6 * MB - 1];
        let data: Vec<_> = (0..).zip(sizes).map(|(i, len)| numbers(len, i)).collect();
        let files: Vec<_> = (0..sizes.len()).map(|i| dir.join("in").join(format!("{i}.txt"))).collect();
        files.iter().zip(&data).for_each(|(file, data)| fs::write(file, data).unwrap());
        for (name, level) in [("deflated", Level::Normal), ("stored", Level::Store)] {
            for count in [1, files.len()] {
                let path = dir.join(format!("{name} {count}.zip"));
                let options = CreateOptions { level, ..CreateOptions::new(path.clone(), Kind::Zip) };
                create(&files[..count], &options, &Arc::default()).unwrap();
                both_ways(|has_codec| {
                    let archive = Archive::open(&path, &Default::default()).unwrap();
                    let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&dir.join("out")) };
                    let outcome = extract(&archive, &options, &Arc::default()).unwrap();
                    assert!(outcome.is_complete() && outcome.files == count as u64 && outcome.hold().is_ok());
                    for (i, data) in data[..count].iter().enumerate() {
                        assert!(fs::read(dir.join("out").join(format!("{i}.txt"))).unwrap() == *data, "{name} {i} {has_codec}");
                    }
                    util::remove_tree(&dir.join("out")).unwrap();
                });
            }
        }
        util::remove_tree(&dir).unwrap();
    }

    #[test]
    fn large_archives_that_are_cancelled_or_damaged_leave_what_they_should() {
        let dir = std::env::temp_dir().join(format!("dz-large-stop-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let data = numbers(24 * MB, 1);
        fs::write(dir.join("a.txt"), &data).unwrap();
        let path = dir.join("x.zip");
        create(&[dir.join("a.txt")], &CreateOptions { level: Level::Store, ..CreateOptions::new(path.clone(), Kind::Zip) }, &Arc::default()).unwrap();
        let out = dir.join("out");
        let options = |conflict| ExtractOptions { layout: Layout::Flat, conflict, ..ExtractOptions::smart(&out) };
        both_ways(|has_codec| {
            let archive = Archive::open(&path, &Default::default()).unwrap();
            let progress = Arc::<Progress>::default();
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    while progress.done.load(Ordering::Relaxed) == 0 {
                        std::thread::yield_now();
                    }
                    progress.control.cancel();
                });
                extract(&archive, &options(Conflict::KeepBoth), &progress)
            });
            assert_eq!(result.err(), Some(Error::Cancelled), "{has_codec}");
            assert!(!out.exists() && lock(&progress.left).is_empty(), "{has_codec}");
        });

        let mut bytes = fs::read(&path).unwrap();
        bytes[20 * MB] ^= 1;
        fs::write(&path, &bytes).unwrap();
        both_ways(|has_codec| {
            let archive = Archive::open(&path, &Default::default()).unwrap();
            // The only file is damaged. There is something of it, but nothing takes the place of an intact one.
            let outcome = extract(&archive, &options(Conflict::KeepBoth), &Arc::default()).unwrap();
            assert_eq!((outcome.files, outcome.failures.len()), (0, 1), "{has_codec}");
            let there = fs::read(out.join("a.txt")).unwrap();
            assert_eq!((there.len(), there.iter().zip(&data).filter(|(a, b)| a != b).count()), (data.len(), 1), "{has_codec}");
            fs::write(out.join("a.txt"), "old").unwrap();
            assert_eq!(extract(&archive, &options(Conflict::Overwrite), &Arc::default()).err(), Some(Error::Corrupt), "{has_codec}");
            assert_eq!((names_in(&out), fs::read(out.join("a.txt")).unwrap()), (vec!["a.txt".to_string()], b"old".to_vec()));
            util::remove_tree(&out).unwrap();
        });
        util::remove_tree(&dir).unwrap();
    }
}
