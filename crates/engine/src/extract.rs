//! Extracting archives to disk.
//!
//! Nothing that already exists is touched unless the caller asked to overwrite. When extraction
//! stops with an error, everything it created is removed again, except for what somebody has changed
//! since, or what has taken the place of another file. [`Progress::left`] tells about that.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FileAllocationInfo, FileBasicInfo, SetFileInformationByHandle, FILE_ALLOCATION_INFO, FILE_BASIC_INFO,
};

use crate::archive::{Archive, ArchiveInfo, Item, Link};
use crate::codec::{self, Codec};
use crate::error::{describe_result, os_message, Error, Result};
use crate::identity::{self, Identity, Protected, Seen};
use crate::lang::tr;
use crate::trf;
use crate::names::{self, safe_components, unique_path};
use crate::sevenzip::op_result;
use crate::originals::remove_empty;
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
    /// What an extraction had to leave behind when it was given up.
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
    /// Where the files are that came out right, by the number of their item. The names can differ from those in the
    /// archive.
    pub placed: HashMap<u32, PathBuf>,
    made: Vec<Made>,
}

/// More open files than this would need too much memory.
const MOST_HELD: usize = 50_000;

impl Outcome {
    /// Only then is it safe to delete the archive, as long as [`Outcome::hold`] agrees.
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
        util::for_each_parallel(&self.made, util::FILE_THREADS, |made| {
            let reason = match made.seen.map(|seen| when_free(|| seen.hold(&made.path))) {
                Some(Ok(Some(file))) => {
                    lock(&files).push(file);
                    return;
                }
                Some(Err(e)) if e.kind() == io::ErrorKind::NotFound => tr("푼 뒤에 없어졌음", "Disappeared after extracting").into(),
                Some(Err(e)) => os_message(&e),
                Some(Ok(None)) => tr("푼 뒤에 다른 곳에서 바뀌었음", "Changed by something else after extracting").into(),
                None => tr("푼 뒤에 바뀌었는지 확인할 수 없음", "Could not check whether it changed after extracting").into(),
            };
            lock(&problems).push(Problem { path: made.path.to_string_lossy().into_owned(), reason });
        });
        let mut problems = std::mem::take(&mut *lock(&problems));
        problems.sort_by(|a, b| a.path.cmp(&b.path));
        let files = std::mem::take(&mut *lock(&files));
        if problems.is_empty() { Ok(Held { files }) } else { Err(problems) }
    }
}

/// Tries again for a moment while somebody else is using the file. Virus scanners like to look at fresh ones.
pub(crate) fn when_free<T>(work: impl Fn() -> io::Result<T>) -> io::Result<T> {
    const SHARING_VIOLATION: i32 = 32;
    const ACCESS_DENIED: i32 = 5;
    for attempt in 0..6 {
        match work() {
            Err(e) if matches!(e.raw_os_error(), Some(SHARING_VIOLATION | ACCESS_DENIED)) => std::thread::sleep(Duration::from_millis(20 << attempt)),
            result => return result,
        }
    }
    work()
}

struct Entry {
    index: u32,
    path: PathBuf,
    /// Write next to `path` first and swap in at the end.
    replace: bool,
    size: Option<u64>,
    times: Times,
    attributes: u32,
    mark: bool,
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
    replace: bool,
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
/// Whoever waits for an answer in between should throw it away: what has come since then is not replaced, but reported as
/// a failure, and what has gone since then still counts as taken.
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
        if found.as_ref().is_some_and(|meta| if meta.file_attributes() & REPARSE_POINT != 0 { path.is_file() } else { meta.is_file() }) {
            files.push(path.clone());
        }
        known.insert(path, found.is_some());
    }
    ConflictCheck { files, known: Known(Arc::new(known)) }
}

const REPARSE_POINT: u32 = 0x400;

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
        let mut replace = false;
        let key = |p: &Path| p.to_string_lossy().to_lowercase();
        let fresh = plan.new_folder.is_some();
        let on_disk = !fresh && single_file.is_none() && disk.is_occupied(&path);
        let is_input = !fresh && single_file.is_none() && (plan.protected.is_place(&path) || on_disk && plan.protected.is_file(&path));
        let overwrite = match options.conflict {
            Conflict::Overwrite => true,
            Conflict::OverwriteOlder => on_disk && is_older(&path, item),
            Conflict::KeepBoth | Conflict::Skip => false,
        };
        if on_disk && !overwrite && options.conflict != Conflict::KeepBoth {
            plan.kept.push(Problem { path: item.path.clone(), reason: tr("같은 이름의 파일이 이미 있음", "A file with this name already exists").into() });
            continue;
        }
        if on_disk && overwrite && !is_input && path.is_file() && !taken.contains(&key(&path)) {
            replace = true;
        } else if on_disk || is_input || taken.contains(&key(&path)) {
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
            plan.links.push(PendingLink { index: item.index, name: item.path.clone(), path, replace, link: link.clone() });
            continue;
        }
        plan.bytes = plan.bytes.saturating_add(item.size.unwrap_or(0));
        let harmless = !risky_link && is_harmless(&names::extension(&path.to_string_lossy()));
        plan.entries.insert(
            item.index,
            Entry {
                index: item.index,
                path,
                replace,
                size: item.size,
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

/// Whether an existing file is older than the one in the archive. Some formats only count every other second.
fn is_older(path: &Path, item: &Item) -> bool {
    const TWO_SECONDS: u64 = 20_000_000;
    let existing = path.symlink_metadata().map(|m| m.last_write_time()).unwrap_or(u64::MAX);
    item.modified.is_some_and(|modified| modified > existing.saturating_add(TWO_SECONDS))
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
    let mut stream = archive.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    let data = fs::read(stream).ok().filter(|d| d.len() < 8192)?;
    let text = String::from_utf8_lossy(&data).to_lowercase();
    let zone = text.split("zoneid=").nth(1)?.trim_start().chars().next()?;
    matches!(zone, '3' | '4').then_some(data)
}

// ---- writing ----

/// Files up to this size are collected in memory and written by the pool.
const SMALL_FILE: usize = 1 << 20;
const WRITE_CHUNK: usize = 1 << 20;

struct Task {
    index: u32,
    /// The verdict of 7-Zip. Damaged files are written as well.
    good: bool,
    data: Finished,
}

enum Finished {
    Small(Vec<u8>),
    Large(File, PathBuf),
}

#[derive(Default)]
struct Queue {
    tasks: VecDeque<Task>,
    bytes: usize,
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
    /// The same files by item.
    succeeded: Mutex<HashSet<u32>>,
    /// Every file and link that is there now, also the damaged ones.
    made: Mutex<HashMap<u32, Made>>,
    /// Of the files that are only left out if they are junk: how they begin.
    starts: HashMap<u32, Arc<FileStart>>,
    protected: Protected,
    /// The first file that could not be written, and why.
    write_failure: Mutex<Option<Error>>,
    /// Something could not be read.
    misread: AtomicBool,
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
            succeeded: Mutex::default(),
            made: Mutex::default(),
            starts: HashMap::new(),
            protected: Protected::default(),
            write_failure: Mutex::default(),
            misread: AtomicBool::new(false),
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

    /// The first reason explains the ones after it.
    fn fail(&self, entry: &Entry, reason: &str) {
        let path = entry.path.to_string_lossy().into_owned();
        lock(&self.failures).entry(entry.index).or_insert_with(|| Problem { path, reason: reason.to_string() });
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
        // Everything goes away again, so nothing may take the place of an existing file any more. After damage, what
        // was read until then stays.
        let is_given_up = self.stopped().is_some_and(|e| e != Error::Corrupt);
        let result = match task.data {
            Finished::Small(_) if is_given_up => Ok(()),
            Finished::Small(data) => self.create(entry).and_then(|(mut file, path)| match file.write_all(&data) {
                Ok(()) => self.finish(entry, file, &path, task.good),
                Err(e) => {
                    discard(file, &path);
                    Err(e)
                }
            }),
            Finished::Large(file, path) if is_given_up => {
                discard(file, &path);
                Ok(())
            }
            Finished::Large(file, path) => self.finish(entry, file, &path, task.good),
        };
        if let Err(e) = result {
            self.write_error(entry, &e);
        }
    }

    /// Creates the output file and returns the path it is written to for now.
    fn create(&self, entry: &Entry) -> io::Result<(File, PathBuf)> {
        let path = if entry.replace { temporary_name(&entry.path) } else { entry.path.clone() };
        let open = || identity::create_own(&path);
        let file = open().or_else(|e| {
            // Someone may have removed an empty folder in the meantime.
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e);
            }
            fs::create_dir_all(path.parent().unwrap_or(Path::new("")))?;
            open()
        })?;
        Ok((file, path))
    }

    fn finish(&self, entry: &Entry, file: File, path: &Path, good: bool) -> io::Result<()> {
        // Writing the mark touches the modification time, so it comes first.
        if let (true, Some(mark)) = (entry.mark, &self.mark) {
            let mut stream = path.as_os_str().to_os_string();
            stream.push(":Zone.Identifier");
            let _ = fs::write(stream, mark);
        }
        // Left to itself, Windows would still change the time when the file is closed.
        let modified = Some(entry.times.modified.filter(|t| (1..i64::MAX as u64).contains(t)).unwrap_or_else(now));
        apply_metadata(&file, Times { modified, ..entry.times }, entry.attributes);
        let seen = Seen::of_file(&file).ok();
        drop(file);
        let made = Made { path: path.to_path_buf(), seen, replaced: false };
        let made = if entry.replace { self.settle(made, &entry.path)? } else { made };
        lock(&self.made).insert(entry.index, made);
        if good {
            self.written.fetch_add(1, Ordering::Relaxed);
            lock(&self.succeeded).insert(entry.index);
        } else {
            self.salvaged.fetch_add(1, Ordering::Relaxed);
        }
        self.progress.files_done.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Puts a finished file in the place of an existing one, unless that has turned out to be another archive of this job
    /// in the meantime. Then it gets a name of its own.
    fn settle(&self, finished: Made, path: &Path) -> io::Result<Made> {
        let moved = |to: PathBuf, replaced| Made { seen: finished.seen.map(|seen| seen.moved_to(&to)), path: to, replaced };
        let finished = finished.path.as_path();
        if !self.protected.holds(path) {
            return swap_in(finished, path).map(|_| moved(path.to_path_buf(), true));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let control = &self.progress.control;
        let is_taken = |name: &str| {
            let other = path.with_file_name(name);
            Ok(self.protected.is_place(&other) || names::is_occupied(&other)?)
        };
        let placed = names::free_name(&name, true, 0, Some(control), is_taken).map_err(|e| io::Error::other(e.to_string())).and_then(|name| {
            let other = path.with_file_name(name);
            util::rename_new(finished, &other).map(|_| other)
        });
        placed.map(|other| moved(other, false)).inspect_err(|_| drop(util::remove_file(finished)))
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

struct CloseQueue<'a>(&'a Shared);

impl Drop for CloseQueue<'_> {
    fn drop(&mut self) {
        lock(&self.0.queue).closed = true;
        self.0.wake_writer.notify_all();
    }
}

/// For a file that will take the place of `path` once it is finished.
fn temporary_name(path: &Path) -> PathBuf {
    path.with_file_name(format!("~dz-{}.tmp", util::unique_id()))
}

/// Puts a finished file in the place of an existing one. If that one is a link, only the link goes.
fn swap_in(finished: &Path, path: &Path) -> io::Result<()> {
    util::clear_read_only(path);
    fs::rename(finished, path).inspect_err(|_| drop(util::remove_file(finished)))
}

/// Removes a file that will not be finished, but nothing that has come to its place in the meantime.
fn discard(file: File, path: &Path) {
    if identity::delete_open(&file).is_err() {
        let id = Identity::of_file(&file).map(|i| i.id);
        drop(file);
        if matches!((Identity::of(path), id), (Ok(now), Ok(id)) if now.id == id) {
            let _ = util::remove_file(path);
        }
    }
}

/// In the ticks that Windows counts.
fn now() -> u64 {
    const FROM_1601_TO_1970: u64 = 116_444_736_000_000_000;
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    FROM_1601_TO_1970 + (since.as_nanos() / 100) as u64
}

/// Best effort: a file system without these attributes still gets the data.
fn apply_metadata(file: &File, times: Times, attributes: u32) {
    // READONLY | HIDDEN | SYSTEM | ARCHIVE
    const KEEP: u32 = 0x1 | 0x2 | 0x4 | 0x20;
    let ticks = |t: Option<u64>| t.filter(|t| *t < i64::MAX as u64).unwrap_or(0) as i64;
    let info = FILE_BASIC_INFO {
        CreationTime: ticks(times.created),
        LastAccessTime: ticks(times.accessed),
        LastWriteTime: ticks(times.modified),
        ChangeTime: 0,
        FileAttributes: attributes & KEEP, // zero leaves attributes unchanged
    };
    unsafe {
        let _ = SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileBasicInfo,
            &info as *const _ as *const _,
            size_of_val(&info) as u32,
        );
    }
}

/// Reserves space so large files do not fragment.
fn preallocate(file: &File, size: u64) {
    let info = FILE_ALLOCATION_INFO { AllocationSize: size as i64 };
    unsafe {
        let _ = SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileAllocationInfo,
            &info as *const _ as *const _,
            size_of_val(&info) as u32,
        );
    }
}

enum Output {
    Small(Vec<u8>),
    Large { file: File, path: PathBuf, pending: Vec<u8> },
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
        if let Output::Large { file, path, .. } = std::mem::replace(output, Output::Broken) {
            discard(file, &path);
        }
    }
}

impl FileTarget {
    fn entry(&self) -> &Entry {
        &self.shared.entries[&self.index]
    }

    fn open_large(&self, start: Vec<u8>) -> Output {
        let entry = self.entry();
        match self.shared.create(entry) {
            Ok((file, path)) => {
                if let Some(size) = entry.size.filter(|s| *s > start.len() as u64) {
                    preallocate(&file, size);
                }
                Output::Large { file, path, pending: start }
            }
            Err(e) => {
                self.shared.write_error(entry, &e);
                Output::Broken
            }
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
        let mut error = None;
        if let Output::Large { file, pending, .. } = &mut *output {
            let mut step = || -> io::Result<()> {
                if pending.len() + data.len() < WRITE_CHUNK {
                    pending.extend_from_slice(data);
                    return Ok(());
                }
                file.write_all(pending)?;
                pending.clear();
                if data.len() >= WRITE_CHUNK / 2 {
                    file.write_all(data)
                } else {
                    pending.extend_from_slice(data);
                    Ok(())
                }
            };
            error = step().err();
        }
        if let Some(e) = error {
            if let Output::Large { file, path, .. } = std::mem::replace(&mut *output, Output::Broken) {
                discard(file, &path);
            }
            self.shared.write_error(self.entry(), &e);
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
            Output::Large { file, path, .. } if !good && entry.replace => discard(file, &path),
            Output::Small(_) if !good && entry.replace => {}
            Output::Small(data) if good || !data.is_empty() => {
                self.shared.push(Task { index, good, data: Finished::Small(data) });
            }
            Output::Large { mut file, path, pending } => match file.write_all(&pending) {
                Ok(()) => self.shared.push(Task { index, good, data: Finished::Large(file, path) }),
                Err(e) => {
                    discard(file, &path);
                    self.shared.write_error(entry, &e);
                }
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
    archive.run(pass, false, sink)
}

/// Extracts the ordinary files of a ZIP archive without 7-Zip. Returns what is still to be done.
fn unpack_quickly(index: &ZipIndex, codec: &'static Codec, passes: &[Vec<u32>], workers: usize, shared: &Arc<Shared>) -> HashSet<u32> {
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

    if let Some(free) = util::free_space(&options.destination).filter(|free| *free < plan.bytes) {
        return Err(Error::NoSpace { needed: plan.bytes, free });
    }
    progress.start(plan.bytes, plan.entries.len() as u64);

    let created_folders = create_folders(options, &plan)?;
    let kept = std::mem::take(&mut plan.kept);
    let mut workers = worker_count(info, &plan, &options.destination);
    let mut passes = split_work(info, plan.bytes, workers, |index| plan.entries.contains_key(&index) || plan.doubtful.contains(&index));
    let quick = codec::get().and_then(|codec| Some((codec, ZipIndex::of(info)?)));
    let shared = Arc::new(Shared {
        mark,
        password_proven: AtomicBool::new(archive.password_proven),
        checks_password: info.handler_name() == "zip",
        starts: plan.doubtful.iter().map(|index| (*index, Arc::default())).collect(),
        protected: std::mem::take(&mut plan.protected),
        ..Shared::new(std::mem::take(&mut plan.entries), progress.clone())
    });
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
        if let Some((codec, index)) = &quick {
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

    let clean_up = |error: Error| {
        let made = std::mem::take(&mut *lock(&shared.made));
        lock(&progress.left).extend(remove_output(&created_folders, made.into_values().collect()));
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
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        if let Ok(folder) = OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path) {
            apply_metadata(&folder, *times, 0);
        }
    }
    if progress.control.is_cancelled() {
        return clean_up(Error::Cancelled);
    }

    let mut failures: Vec<Problem> = std::mem::take(&mut *lock(&shared.failures)).into_values().collect();
    let accounted = written + failures.len() as u64;
    let expected = shared.entries.len() as u64;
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
    let made = std::mem::take(&mut *lock(&shared.made)).into_values().collect();
    Ok(Outcome { output, files: written + linked, bytes: plan.bytes, failures, skipped, unsure, kept, left_out, placed, made })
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

/// Takes everything back that is still as it was written. Returns what stays, and why.
fn remove_output(created_folders: &[PathBuf], made: Vec<Made>) -> Vec<Problem> {
    let left = Mutex::new(Vec::new());
    util::for_each_parallel(&made, util::FILE_THREADS, |made| {
        let reason = match (made.replaced, made.seen) {
            // The one that was there before is gone already.
            (true, _) => tr("이미 있던 파일을 덮어쓴 것이라서 남겼음", "Kept because it replaced a file that was there before").into(),
            (false, None) => tr("푸는 동안 바뀌었는지 확인할 수 없어서 남겼음", "Kept because it could not be checked for changes during extraction").into(),
            (false, Some(seen)) => match when_free(|| seen.remove(&made.path)) {
                Ok(true) => return,
                Ok(false) => tr("푸는 동안 다른 곳에서 바뀌어서 남겼음", "Kept because something else changed it during extraction").into(),
                Err(e) => os_message(&e),
            },
        };
        lock(&left).push((made.path.clone(), reason));
    });
    let mut left = std::mem::take(&mut *lock(&left));
    for folder in created_folders.iter().rev() {
        if let Err((_, e)) = remove_empty(folder) {
            // What is in it says it already, unless it is not from here.
            if !left.iter().any(|(path, _)| path.starts_with(folder)) {
                let is_filled = e.kind() == io::ErrorKind::DirectoryNotEmpty;
                left.push((folder.clone(), if is_filled { tr("다른 파일이 들어와 있어서 남겼음", "Kept because other files have been put there").into() } else { os_message(&e) }));
            }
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
    let mut extracted: HashMap<u32, PathBuf> = lock(&shared.succeeded).iter().filter_map(|index| Some((*index, shared.place_of(*index)?))).collect();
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
        let source = index.and_then(|index| extracted.get(&index)).filter(|s| s.is_file());
        match source.map(|source| link.place(source, shared)) {
            Some(Ok(path)) => {
                links.made += 1;
                extracted.insert(link.index, path);
                if !is_sure {
                    links.unsure.push(problem(tr("같은 이름의 파일이 여럿이라서 그중 하나를 넣었음", "Several files have the same name, so one of them was used").into()));
                }
            }
            Some(Err(e)) if matches!(e.raw_os_error(), Some(DISK_FULL | HANDLE_DISK_FULL)) => {
                let needed = source.and_then(|s| s.metadata().ok()).map_or(0, |m| m.len());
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
    /// Returns where it is now.
    fn place(&self, source: &Path, shared: &Shared) -> io::Result<PathBuf> {
        // Writing straight to an existing name would change whatever it is linked with.
        let path = if self.replace { temporary_name(&self.path) } else { self.path.clone() };
        let hard = matches!(self.link, Link::Hard(_));
        if !(hard && fs::hard_link(source, &path).is_ok()) {
            // A small archive can ask for many copies of a large file.
            let size = source.metadata()?.len();
            if util::free_space(&path).is_some_and(|free| free < size) {
                return Err(io::Error::from_raw_os_error(DISK_FULL));
            }
            // Copying would write over whatever has come there since the plan was made.
            let copy = temporary_name(&self.path);
            let copied = fs::copy(source, &copy).and_then(|_| util::rename_new(&copy, &path));
            copied.inspect_err(|_| drop(util::remove_file(&copy)))?;
        }
        let made = Made { seen: Seen::of(&path).ok(), path, replaced: false };
        let made = if self.replace { shared.settle(made, &self.path)? } else { made };
        let path = made.path.clone();
        lock(&shared.made).insert(self.index, made);
        Ok(path)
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
        Entry { index, path, replace, size: None, times, attributes: 0, mark: false }
    }

    /// Finished files may still wait for their turn when the job is given up.
    #[test]
    fn nothing_is_replaced_after_giving_up() {
        for (error, expected) in [(Error::Cancelled, "old"), (Error::Corrupt, "new")] {
            let dir = std::env::temp_dir().join(format!("dz-queue-{}", util::unique_id()));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("a.mp4"), "old").unwrap();
            let shared = Shared::new(HashMap::from([(0, plain_entry(0, dir.join("a.mp4"), true))]), Arc::default());
            let (mut file, path) = shared.create(&shared.entries[&0]).unwrap();
            file.write_all(b"new").unwrap();
            shared.push(Task { index: 0, good: true, data: Finished::Large(file, path) });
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

        let made = std::mem::take(&mut *lock(&shared.made)).into_values().collect();
        let left = remove_output(&[out.clone(), out.join("empty"), out.join("sub")], made);
        let paths: Vec<_> = left.iter().map(|p| Path::new(&p.path).strip_prefix(&out).unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(paths, ["edited.txt", "old.txt", "replaced.txt", "sub"], "{left:?}");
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


        // The file is there, but nobody knows whether it is the one from the archive.
        assert_eq!(make_links(&archive, &plan, &shared).unwrap().skipped.len(), 1);
        lock(&shared.succeeded).insert(archive.info.items[0].index);
        assert_eq!(make_links(&archive, &plan, &shared).unwrap(), Links { made: 1, ..Links::default() });
        let made: Vec<Made> = std::mem::take(&mut *lock(&shared.made)).into_values().collect();
        assert_eq!(made.iter().map(|m| m.path.clone()).collect::<Vec<_>>(), [dir.join("out").join("b.txt")]);
        assert_eq!(remove_output(&[], made), []);
        assert!(!dir.join("out").join("b.txt").exists());

        shared.progress.control.cancel();
        assert_eq!(make_links(&archive, &plan, &shared), Err(Error::Cancelled));
        assert!(!dir.join("out").join("b.txt").exists());
        drop(archive);
        util::remove_tree(&dir).unwrap();
    }

    /// Whoever moves an archive to where a file is about to be replaced does not lose it.
    #[test]
    fn an_input_that_comes_late_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("dz-late-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("next.zip"), "precious").unwrap();
        let mut shared = Shared::new(HashMap::from([(7, plain_entry(7, dir.join("a.zip"), true))]), Arc::default());
        shared.protected.add(&dir.join("next.zip"));
        let (mut file, path) = shared.create(&shared.entries[&7]).unwrap();
        file.write_all(b"new").unwrap();
        fs::rename(dir.join("next.zip"), dir.join("a.zip")).unwrap();
        shared.finish(&shared.entries[&7], file, &path, true).unwrap();
        assert_eq!(shared.place_of(7), Some(dir.join("a (2).zip")));
        assert_eq!((fs::read(dir.join("a.zip")).unwrap(), fs::read(dir.join("a (2).zip")).unwrap()), (b"precious".to_vec(), b"new".to_vec()));
        util::remove_tree(&dir).unwrap();
    }

    /// 7-Zip may stop in the middle of a file and never say how it went.
    #[test]
    fn files_without_a_verdict_do_not_stay() {
        let dir = std::env::temp_dir().join(format!("dz-verdict-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0.mp4"), "old").unwrap();
        let entry = |index: u32| Entry {
            index,
            path: dir.join(format!("{index}.mp4")),
            replace: index == 0,
            size: Some(3 << 20),
            times: Times { created: None, accessed: None, modified: None },
            attributes: 0,
            mark: false,
        };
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
}
