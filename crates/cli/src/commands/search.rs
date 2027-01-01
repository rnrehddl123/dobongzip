//! `dz search`: names inside of all archives in a folder. Only their lists are read, and nothing that would have to be unpacked or downloaded
//! for that. The program with windows has the same search (`archivesearch.rs`), and the rules about what is left out come from there.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::Metadata;
use std::io;
use std::os::windows::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;

use dz_engine::lang::{many, tr, Text};
use dz_engine::names::{self, sort_key};
use dz_engine::util::{cpu_count, disk_info, format_count, is_remote};
use dz_engine::{trf, Archive, ArchiveInfo, Control, Error, Item, OpenOptions};

use super::limit;
use crate::args::Args;
use crate::failure::{self, add_capped, Failure};
use crate::json::{printable, Fields, Json};
use crate::output::{Mode, Output, Reply};
use crate::paths::{comparable, iso_time, Pattern};
use crate::{console, fields, opening};

/// Files with these extensions are looked into.
const EXTENSIONS: [&str; 27] = [
    "zip", "zipx", "7z", "001", "rar", "tar", "gz", "tgz", "bz2", "tbz", "tbz2", "xz", "txz", "zst", "tzst", "z", "cbz", "cbr", "cb7", "cbt", "iso", "wim", "lzh", "lha", "cab", "arj", "jar",
];

/// Why nobody has looked into an archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    /// It has no list. All of it would have to be unpacked to see what is in there.
    Packed,
    Locked,
    Cloud,
    Broken,
}

impl Skip {
    const ALL: [(Skip, &'static str, Text); 4] = [
        (Skip::Packed, "needs_unpacking", Text("전체 해제 필요", "need full extraction")),
        (Skip::Locked, "encrypted", Text("암호화", "encrypted")),
        (Skip::Cloud, "cloud", Text("클라우드", "in the cloud")),
        (Skip::Broken, "unreadable", Text("손상·읽기 실패", "damaged or unreadable")),
    ];

    fn name(self) -> &'static str {
        Skip::ALL[self as usize].1
    }
}

/// What is looked for.
struct Query {
    what: What,
    wants_files: bool,
    wants_folders: bool,
    /// More than this are only counted.
    limit: usize,
}

enum What {
    Glob(Pattern),
    Part {
        text: String,
        is_path: bool,
        is_exact: bool,
        /// "ㄷㅂㅅ" stands for everything whose syllables begin like that.
        is_initials: bool,
    },
}

const INITIALS: [char; 19] = ['ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ'];

fn initial(c: char) -> char {
    match c {
        '가'..='힣' => INITIALS[(c as usize - '가' as usize) / 588],
        other => other,
    }
}

impl What {
    fn new(text: &str, is_glob: bool, is_exact: bool) -> What {
        if is_glob {
            return What::Glob(Pattern::new(text, is_exact));
        }
        let text = text.replace('\\', "/");
        let text = if is_exact { names::compose_hangul(text) } else { comparable(&text) };
        What::Part { is_path: text.contains('/'), is_exact, is_initials: text.chars().all(|c| INITIALS.contains(&c) || c == ' '), text }
    }

    fn fits(&self, path: &str) -> bool {
        match self {
            What::Glob(pattern) => pattern.fits(path),
            What::Part { text, is_path, is_exact, is_initials } => {
                let path = if *is_path { path } else { path.rsplit('/').next().unwrap_or(path) };
                let path = if *is_exact { names::compose_hangul(path.to_string()) } else { comparable(path) };
                path.contains(text.as_str()) || *is_initials && path.chars().map(initial).collect::<String>().contains(text.as_str())
            }
        }
    }
}

/// Something that fits.
struct Hit {
    path: String,
    /// Not every folder has an entry of its own.
    index: Option<u32>,
    is_dir: bool,
    size: Option<u64>,
    modified: Option<u64>,
}

/// From one archive: the first ones, and how many there are altogether.
type Hits = (Vec<Hit>, usize);

impl Query {
    fn search(&self, info: &ArchiveInfo) -> Hits {
        let (mut hits, mut count) = (Vec::new(), 0);
        let mut add = |path: &str, is_dir: bool, item: Option<&Item>| {
            if (if is_dir { self.wants_folders } else { self.wants_files }) && self.what.fits(path) {
                count += 1;
                if count <= self.limit {
                    hits.push(Hit { path: path.to_string(), index: item.map(|item| item.index), is_dir, size: item.and_then(|item| item.size).filter(|_| !is_dir), modified: item.and_then(|item| item.modified) });
                }
            }
        };
        let plain = |item: &'_ Item| item.path.trim_end_matches('/').len();
        let own: HashMap<&str, &Item> = info.items.iter().filter(|item| item.is_dir && self.wants_folders).map(|item| (&item.path[..plain(item)], item)).collect();
        let mut seen: HashSet<&str> = HashSet::new();
        for item in &info.items {
            let path = &item.path[..plain(item)];
            if self.wants_folders {
                // Folders come right before the first thing that is in them.
                for (at, _) in path.match_indices('/').filter(|(at, _)| *at > 0) {
                    if seen.insert(&path[..at]) {
                        add(&path[..at], true, own.get(&path[..at]).copied());
                    }
                }
                if item.is_dir && !path.is_empty() && seen.insert(path) {
                    add(path, true, Some(item));
                }
            }
            if !item.is_dir {
                add(path, false, Some(item));
            }
        }
        (hits, count)
    }
}

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    args.forbid_both("--files-only", "--dirs-only")?;
    let password = opening::password(args)?;
    let root = opening::absolute(args.place_path(0))?;
    let pattern = args.place(1);
    let most = limit(args, "--limit");
    let query = Query { what: What::new(&pattern, args.has("--glob"), args.has("--case-sensitive")), wants_files: !args.has("--dirs-only"), wants_folders: !args.has("--files-only"), limit: most };
    // Not what a link leads to. Asking that could download it.
    let meta = root.symlink_metadata().map_err(|e| Failure::io(tr("찾을 곳을 열지", "open the place to search"), &root, &e))?;
    let control = console::control();
    let mut report = Report { most, output, matches: Vec::new(), matched: 0, returned: 0, checked: 0, skipped: [0; 4], skipped_archives: Vec::new() };

    let (found, is_more, unreadable_folders) = if meta.is_dir() || meta.file_type().is_symlink_dir() {
        let walked = walk(&root, args.has("--recursive"), limit(args, "--max-archives"), &control)?;
        look_into_all(&root, &walked.archives, &query, password, &control, |archive, result| report.add(archive, result))?;
        (walked.archives.len(), walked.is_more, walked.unreadable)
    } else {
        // Whoever names a single archive wants to hear why it does not work.
        report.add(&root, Ok(look_into_one(&root, &query, password, &control)?));
        (1, false, 0)
    };
    let Report { matches, matched, returned, checked, skipped, skipped_archives, .. } = report;
    let all_skipped: usize = skipped.iter().sum();

    let summary = trf!("압축파일 {}개에서 {}개 찾음", format_count(checked as u64), format_count(matched as u64); "{} in {}", many(matched as u64, "match").replace("matchs", "matches"), many(checked as u64, "archive"));
    output.note(&summary);
    if all_skipped > 0 {
        let reasons: Vec<String> = Skip::ALL.iter().zip(skipped).filter(|(_, count)| *count > 0).map(|((_, _, about), count)| format!("{} {}", about.get(), format_count(count as u64))).collect();
        let reasons = reasons.join(", ");
        output.note(&trf!("건너뛴 압축파일 {}개: {reasons}", format_count(all_skipped as u64); "{} left out: {reasons}", many(all_skipped as u64, "archive")));
    }
    if returned < matched {
        output.note(&trf!("처음 {}개만 썼습니다. --limit으로 늘릴 수 있습니다.", format_count(returned as u64); "Only the first {} are shown. Use --limit to see more.", format_count(returned as u64)));
    }
    if is_more {
        output.warn(trf!("압축파일이 더 있지만 {}개까지만 봤습니다. --max-archives로 늘릴 수 있습니다.", format_count(found as u64); "There are more archives, but only {} were looked at. Use --max-archives to raise that.", format_count(found as u64)));
    }

    let mut counts: Fields = vec![("total", all_skipped.into())];
    counts.extend(Skip::ALL.iter().zip(skipped).map(|((_, name, _), count)| (*name, count.into())));
    let mut fields = fields! {
        "path" => &root,
        "pattern" => pattern,
        "archives" => found,
        "archives_checked" => checked,
        "archives_truncated" => is_more,
        "matched" => matched,
        "returned" => returned,
        "truncated" => returned < matched,
        "skipped" => counts,
    };
    let skip = |(archive, why): &(PathBuf, Skip)| fields! { "archive" => archive, "reason" => why.name() }.into();
    add_capped(&mut fields, ["skipped_archives", "skipped_archives_total", "skipped_archives_truncated"], skipped_archives.iter().map(skip));
    fields.push(("unreadable_folders", unreadable_folders.into()));
    if output.mode == Mode::Json {
        fields.push(("matches", matches.into()));
    }
    Ok(fields.into())
}

/// Writes down what comes in, one archive after the other.
struct Report<'a> {
    most: usize,
    output: &'a Output,
    matches: Vec<Json>,
    matched: usize,
    returned: usize,
    checked: usize,
    /// In the order of [`Skip::ALL`].
    skipped: [usize; 4],
    skipped_archives: Vec<(PathBuf, Skip)>,
}

impl Report<'_> {
    fn add(&mut self, archive: &Path, result: Result<Hits, Skip>) {
        let (hits, count) = match result {
            Ok(found) => found,
            Err(why) => {
                self.skipped[why as usize] += 1;
                self.output.event("skip", fields! { "archive" => archive, "reason" => why.name() });
                self.skipped_archives.push((archive.to_path_buf(), why));
                return;
            }
        };
        self.checked += 1;
        self.matched += count;
        let room = self.most - self.returned;
        for hit in hits.into_iter().take(room) {
            self.returned += 1;
            let fields = || fields! { "archive" => archive, "path" => hit.path.as_str(), "index" => hit.index, "is_dir" => hit.is_dir, "size" => hit.size, "modified" => hit.modified.map(iso_time) };
            match self.output.mode {
                Mode::Text => {
                    self.output.line(&format!("{}: {}{}", printable(&archive.to_string_lossy()), printable(&hit.path), if hit.is_dir { "/" } else { "" }));
                }
                Mode::Json => self.matches.push(fields().into()),
                Mode::Ndjson => {
                    self.output.event("match", fields());
                }
            }
        }
    }
}

// ---- finding archives ----

/// The names of all files in a folder, and whether each of them is on this computer.
type Siblings = HashMap<String, bool>;

struct Candidate {
    path: PathBuf,
    siblings: Arc<Siblings>,
    is_in_cloud: bool,
}

#[derive(Default)]
struct Walked {
    archives: Vec<Candidate>,
    /// Not all of them are in the list.
    is_more: bool,
    unreadable: usize,
}

/// The attributes of files that are only downloaded as soon as somebody reads them.
fn is_cloud(attributes: u32) -> bool {
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    attributes & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// What is in a folder, as Windows lists it.
fn read_folder(folder: &Path) -> io::Result<Vec<(PathBuf, String, Metadata)>> {
    let entries = std::fs::read_dir(folder)?.flatten();
    Ok(entries.filter_map(|entry| Some((entry.path(), entry.file_name().to_string_lossy().into_owned(), entry.metadata().ok()?))).collect())
}

fn is_local(meta: &Metadata) -> bool {
    meta.file_type().is_file() && !is_cloud(meta.file_attributes())
}

/// Finds the archives, those of the folder itself first. The order is the same every time.
fn walk(root: &Path, is_deep: bool, most: usize, control: &Control) -> Result<Walked, Failure> {
    const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
    let mut walked = Walked::default();
    let mut folders = VecDeque::from([root.to_path_buf()]);
    while let Some(folder) = folders.pop_front() {
        if control.is_cancelled() {
            return Err(Error::Cancelled.into());
        }
        let entries = match read_folder(&folder) {
            Ok(entries) => entries,
            Err(e) if folder == root => return Err(Failure::io(tr("폴더를 읽지", "read the folder"), root, &e)),
            Err(_) => {
                walked.unreadable += 1;
                continue;
            }
        };
        let siblings: Siblings = entries.iter().filter(|(_, _, meta)| !meta.is_dir()).map(|(_, name, meta)| (name.to_lowercase(), is_local(meta))).collect();
        // Links are left out, to files as well as to folders, so nobody goes around in circles.
        let visible = entries.iter().filter(|(_, _, meta)| meta.file_attributes() & HIDDEN_OR_SYSTEM == 0 && !meta.file_type().is_symlink());
        let (mut below, others): (Vec<_>, Vec<_>) = visible.partition(|(_, _, meta)| meta.is_dir());
        if is_deep {
            // Looking into a folder that is only in the cloud would download its list.
            below.retain(|(_, _, meta)| !is_cloud(meta.file_attributes()));
            below.sort_by_cached_key(|(_, name, _)| sort_key(name));
            folders.extend(below.into_iter().map(|(path, _, _)| path.clone()));
        }
        let mut archives: Vec<PathBuf> = others.into_iter().filter(|(_, name, _)| EXTENSIONS.contains(&names::extension(name).as_str())).map(|(path, _, _)| path.clone()).collect();
        archives.sort_by_cached_key(|path| sort_key(&name_of(path)));
        // Of all volumes, only those of RAR look like archives that have nothing to do with each other.
        if archives.iter().any(|path| name_of(path).to_lowercase().contains(".part")) {
            archives = names::distinct_archives(&archives);
        }
        let siblings = Arc::new(siblings);
        for path in archives {
            if walked.archives.len() == most {
                walked.is_more = true;
                return Ok(walked);
            }
            let is_in_cloud = siblings.get(&name_of(&path).to_lowercase()) == Some(&false);
            walked.archives.push(Candidate { path, siblings: siblings.clone(), is_in_cloud });
        }
    }
    Ok(walked)
}

// ---- looking into them ----

/// Whether this can only be listed by unpacking all of it. A single compressed file has no list either.
fn has_no_list(name: &str) -> bool {
    const STREAMS: [&str; 5] = ["gz", "bz2", "xz", "zst", "z"];
    // Of several volumes, the number is not what it is.
    let name = name.strip_suffix(".001").unwrap_or(name);
    names::is_compressed_tar(name) || STREAMS.contains(&names::extension(name).as_str())
}

/// How many archives are read at once. A disk that has to move its head gets slower with every one of them.
fn workers(folder: &Path) -> usize {
    if disk_info(folder).rotational {
        1
    } else if is_remote(folder) {
        2
    } else {
        cpu_count().clamp(2, 4)
    }
}

/// Several at once, but they are told about in the order of the list.
fn look_into_all(root: &Path, archives: &[Candidate], query: &Query, password: Option<String>, control: &Arc<Control>, mut tell: impl FnMut(&Path, Result<Hits, Skip>)) -> Result<(), Failure> {
    let next = AtomicUsize::new(0);
    let (sender, results) = channel();
    std::thread::scope(|scope| {
        for _ in 0..workers(root).min(archives.len()) {
            let (next, sender, password) = (&next, sender.clone(), password.clone());
            scope.spawn(move || {
                while let Some((at, archive)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|at| Some((at, archives.get(at)?))) {
                    if control.is_cancelled() {
                        return;
                    }
                    let result = look_into(archive, query, password.clone(), control).map_err(|(why, _)| why);
                    if sender.send((at, result)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(sender);
        let (mut waiting, mut at) = (BTreeMap::new(), 0);
        for (number, result) in results {
            waiting.insert(number, result);
            while let Some(result) = waiting.remove(&at) {
                tell(&archives[at].path, result);
                at += 1;
            }
        }
    });
    if control.is_cancelled() { Err(Error::Cancelled.into()) } else { Ok(()) }
}

/// Reads the list of an archive, and only that. If that does not work, there is also what the engine has to say about it.
fn look_into(archive: &Candidate, query: &Query, password: Option<String>, control: &Arc<Control>) -> Result<Hits, (Skip, Option<Error>)> {
    let path = &archive.path;
    if archive.is_in_cloud {
        return Err((Skip::Cloud, None));
    }
    if has_no_list(&name_of(path)) {
        return Err((Skip::Packed, None));
    }
    // Reading a single byte of a cloud file would download all of it. This is asked about every volume before any of them is opened.
    let is_blocked = Arc::new(AtomicBool::new(false));
    let allow_file = {
        let (siblings, folder, is_blocked) = (archive.siblings.clone(), path.parent().map(Path::to_path_buf), is_blocked.clone());
        Arc::new(move |file: &Path| {
            let is_allowed = may_be_opened(file, folder.as_deref(), &siblings);
            is_blocked.fetch_or(!is_allowed, Ordering::SeqCst);
            is_allowed
        })
    };
    let options = OpenOptions { password, control: control.clone(), no_unpack: true, allow_file: Some(allow_file), ..Default::default() };
    let opened = Archive::open(path, &options);
    match opened {
        _ if is_blocked.load(Ordering::SeqCst) => Err((Skip::Cloud, None)),
        // Nobody has named the archive that this only looks like a volume of.
        Ok(archive) if !opening::belongs(&archive.info, path) => Err((Skip::Broken, Some(Error::NotArchive))),
        Ok(archive) if archive.info.is_single_stream() => Err((Skip::Packed, None)),
        Ok(archive) if archive.info.items.is_empty() && archive.info.damaged => Err((Skip::Broken, Some(Error::Corrupt))),
        Ok(archive) => Ok(query.search(&archive.info)),
        Err(e @ (Error::PasswordRequired | Error::WrongPassword)) => Err((Skip::Locked, Some(e))),
        Err(e) => Err((Skip::Broken, Some(e))),
    }
}

/// Whether nothing has to be downloaded for this file. Some only say so in the list of their folder (`known`), and others only when they are
/// asked themselves. A volume that is not there at all does no harm.
fn is_confirmed_local(known: Option<bool>, now: io::Result<bool>) -> bool {
    match now {
        Ok(is_local) => is_local && known == Some(true),
        Err(e) => e.kind() == io::ErrorKind::NotFound && known.is_none(),
    }
}

/// Whether this file can be opened without downloading anything. What the list of its folder says comes first, because asking the file itself can
/// be too much already.
fn may_be_opened(file: &Path, folder: Option<&Path>, siblings: &Siblings) -> bool {
    let known = if file.parent() == folder { siblings.get(&name_of(file).to_lowercase()).copied() } else { None };
    known != Some(false) && is_confirmed_local(known, file.symlink_metadata().map(|meta| is_local(&meta)))
}

fn look_into_one(path: &Path, query: &Query, password: Option<String>, control: &Arc<Control>) -> Result<Hits, Failure> {
    let folder = path.parent().unwrap_or(path);
    let entries = read_folder(folder).map_err(|e| Failure::io(tr("폴더를 읽지", "read the folder"), folder, &e))?;
    // What it leads to can be anywhere, and nobody can tell without opening it.
    if entries.iter().any(|(_, name, meta)| meta.file_type().is_symlink() && name.to_lowercase() == name_of(path).to_lowercase()) {
        let message = tr("링크가 가리키는 파일이 이 PC에 있는지 알 수 없습니다.", "Nobody can tell whether the file that this link leads to is on this computer.");
        return Err(Failure::new(failure::IN_CLOUD, message).hint(tr("링크가 가리키는 파일을 지정하세요.", "Name the file that it leads to.")).with("path", path));
    }
    let siblings: Siblings = entries.iter().filter(|(_, _, meta)| !meta.is_dir()).map(|(_, name, meta)| (name.to_lowercase(), is_local(meta))).collect();
    look_into_listed(path, siblings, query, password, control)
}

/// The same for whoever knows what else is in the folder.
fn look_into_listed(path: &Path, siblings: Siblings, query: &Query, password: Option<String>, control: &Arc<Control>) -> Result<Hits, Failure> {
    let is_in_cloud = !may_be_opened(path, path.parent(), &siblings);
    if !is_in_cloud {
        opening::existing_file(path)?;
    }
    look_into(&Candidate { path: path.to_path_buf(), siblings: Arc::new(siblings), is_in_cloud }, query, password, control).map_err(|(why, error)| {
        let failure = match (why, error) {
            (_, Some(error)) => error.into(),
            (Skip::Packed, _) => Failure::new(failure::NEEDS_UNPACKING, tr("전부 풀어야 목록을 볼 수 있는 압축파일입니다.", "This archive has to be decompressed completely before its list can be read."))
                .hint(tr("dz list --glob을 쓰면 풀어서 찾습니다.", "dz list --glob does that and finds names as well.")),
            _ => Failure::new(failure::IN_CLOUD, tr("클라우드에만 있는 파일입니다.", "This file is only in the cloud.")).hint(tr("먼저 내려받으세요.", "Download it first.")),
        };
        failure.with("path", path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_like_in_the_window() {
        let fits = |pattern: &str, is_glob: bool, is_exact: bool, path: &str| What::new(pattern, is_glob, is_exact).fits(path);
        assert!(fits("READ", false, false, "a/readme.md") && !fits("READ", false, true, "a/readme.md") && fits("read", false, true, "a/readme.md"));
        // Folders above it only count with a "/".
        assert!(!fits("docs", false, false, "docs/a.txt") && fits("docs/", false, false, "docs/a.txt") && fits("docs\\a", false, false, "docs/a.txt"));
        assert!(fits("ㄷㅂㅅ", false, false, "사진/도봉산.jpg") && !fits("ㄷㅂㅅ", false, false, "사진/북한산.jpg"));
        assert!(fits("*.jpg", true, false, "사진/도봉산.JPG") && !fits("*.jpg", true, true, "사진/도봉산.JPG") && !fits("*.jpg", false, false, "a.jpg"));
    }

    #[test]
    fn nothing_is_downloaded_by_accident() {
        let missing = || Err(io::Error::from(io::ErrorKind::NotFound));
        assert!(is_confirmed_local(Some(true), Ok(true)) && is_confirmed_local(None, missing()));
        // The list of the folder says something else, it is not in there, it has just gone away, or nobody can tell.
        for (known, now) in [(Some(false), Ok(true)), (Some(true), Ok(false)), (None, Ok(true)), (Some(true), missing()), (None, Err(io::ErrorKind::PermissionDenied.into()))] {
            assert!(!is_confirmed_local(known, now), "{known:?}");
        }
        assert!(is_cloud(0x40_0020) && is_cloud(0x1000) && is_cloud(0x4_0000) && !is_cloud(0x20) && !is_cloud(0x400));
    }

    /// Only the list of the folder says that this one is in the cloud. Nobody opens it then, not even to see whether that works.
    #[test]
    fn a_single_file_in_the_cloud_is_left_alone() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("dz-cli-cloud-{}", dz_engine::util::unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Cloud.zip");
        std::fs::write(&path, "no archive").unwrap();
        let query = Query { what: What::new("a", false, false), wants_files: true, wants_folders: true, limit: 1 };
        let search = |siblings: Siblings| look_into_listed(&path, siblings, &query, None, &Arc::default()).err().map(|failure| failure.code);
        let listed = |is_local: bool| Siblings::from([("cloud.zip".to_string(), is_local)]);
        {
            // Whoever tries to open it gets an error of another kind.
            let _held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
            assert_eq!(search(listed(true)), Some(failure::FILE_IN_USE));
            assert_eq!(search(listed(false)), Some(failure::IN_CLOUD));
            // It was not in the list at all.
            assert_eq!(search(Siblings::new()), Some(failure::IN_CLOUD));
        }
        assert_eq!(search(listed(true)), Some(failure::NOT_ARCHIVE));
        // A link is refused before anybody asks where it leads. Making one is not allowed to everybody.
        let link = dir.join("link.zip");
        if std::os::windows::fs::symlink_file(&path, &link).is_ok() {
            assert_eq!(look_into_one(&link, &query, None, &Arc::default()).err().map(|failure| failure.code), Some(failure::IN_CLOUD));
        }
        assert_eq!(look_into_one(&dir.join("gone.zip"), &query, None, &Arc::default()).err().map(|failure| failure.code), Some(failure::FILE_NOT_FOUND));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn some_have_no_list() {
        for name in ["a.tar.gz", "A.TGZ", "a.txt.gz", "a.tar.xz.001", "a.zst"] {
            assert!(has_no_list(name), "{name}");
        }
        for name in ["a.zip", "a.tar", "a.7z.001", "a.part1.rar", "gz"] {
            assert!(!has_no_list(name), "{name}");
        }
        assert!(Skip::ALL.iter().enumerate().all(|(at, (skip, name, _))| *skip as usize == at && skip.name() == *name));
    }
}
