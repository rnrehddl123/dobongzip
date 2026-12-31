//! Looks for a name inside of all archives in a folder. None of them is unpacked: only their lists are read, on threads of their own, and
//! what is found shows up while they are still at it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use dz_engine::lang::{many, tr, Text};
use dz_engine::names;
use dz_engine::streams::{lock, Control};
use dz_engine::trf;
use dz_engine::util::{cpu_count, disk_info, format_count, format_size, is_remote};
use dz_engine::{Archive, Error, OpenOptions};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::Go;
use crate::config::Config;
use crate::gfx::{Align, Rect};
use crate::icons::Icons;
use crate::place::Place;
use crate::shell;
use crate::theme::{icon, BODY, SMALL};
use crate::tree::{is_in_cloud, kind_of, Kind, Matcher, Tree};
use crate::ui::{id, Cursor, Id, Look, Ui};
use crate::window::Waker;

/// Nobody reads more than that, and "a" is in nearly every name.
const MOST: usize = 10_000;
/// So many seconds nothing has to be typed before the search begins.
const PAUSE: f64 = 0.25;

// ---- what is found ----

/// Something in an archive, by its path in there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    path: String,
    is_dir: bool,
}

impl Target {
    pub fn new(path: String, is_dir: bool) -> Target {
        Target { path, is_dir }
    }

    /// A file and a folder may have the same name.
    pub fn find(&self, tree: &Tree) -> Option<u32> {
        let (folder, name) = self.path.rsplit_once('/').unwrap_or(("", &self.path));
        let children = &tree.get(tree.find(folder)?).children;
        children.iter().copied().find(|child| tree.get(*child).name == name && tree.get(*child).is_dir() == self.is_dir)
    }
}

#[derive(Clone, Debug)]
struct Hit {
    archive: PathBuf,
    /// Path of the archive as seen from the folder of the search.
    label: Arc<str>,
    target: Target,
    size: Option<u64>,
    modified: Option<u64>,
}

impl Hit {
    /// The folder in the archive, and the name.
    fn parts(&self) -> (&str, &str) {
        self.target.path.rsplit_once('/').unwrap_or(("", &self.target.path))
    }

    fn open(&self) -> Go {
        Go::Found(self.archive.clone(), self.target.clone())
    }
}

/// Why nobody has looked into an archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    /// It has no list. All of it would have to be unpacked to see what is in there.
    Packed,
    Locked,
    Cloud,
    Broken,
}

const SKIPS: [(Skip, Text); 4] = [
    (Skip::Packed, Text("전체 해제 필요", "need full extraction")),
    (Skip::Locked, Text("암호화", "encrypted")),
    (Skip::Cloud, Text("클라우드", "in the cloud")),
    (Skip::Broken, Text("손상·읽기 실패", "damaged or unreadable")),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum End {
    /// It is still going on, or has not begun.
    #[default]
    Open,
    Complete,
    /// Somebody has had enough.
    Stopped,
    /// There is more than anybody could look at.
    Full,
}

#[derive(Clone, Default)]
struct Found {
    hits: Vec<Hit>,
    /// In the order of [`SKIPS`].
    skipped: [usize; 4],
    checked: usize,
    /// Grows as long as folders are still being read.
    total: usize,
    end: End,
}

impl Found {
    fn all_skipped(&self) -> usize {
        self.skipped.iter().sum()
    }

    /// "3개 건너뜀: 암호화 2 · 클라우드 1"
    fn skip_summary(&self) -> Option<String> {
        let all = self.all_skipped();
        let reasons = SKIPS.iter().zip(self.skipped).filter(|(_, count)| *count > 0).map(|((_, name), count)| format!("{} {}", name.get(), format_count(count as u64)));
        let reasons = reasons.collect::<Vec<_>>().join(" · ");
        (all > 0).then(|| trf!("압축파일 {}개 건너뜀: {}", format_count(all as u64), reasons; "Skipped {}: {}", many(all as u64, "archive"), reasons))
    }
}

// ---- the threads ----

enum News {
    /// So many more archives are there.
    More(usize),
    Checked(std::result::Result<Vec<Hit>, Skip>),
    /// Nobody is working on it any more.
    Ended,
}

/// With the generation of the search that it comes from.
type Tagged = (u64, News);

/// Ends a search, also in the middle of an archive.
#[derive(Default)]
struct Stop {
    is_set: AtomicBool,
    opening: Mutex<Vec<Arc<Control>>>,
}

impl Stop {
    fn is_set(&self) -> bool {
        self.is_set.load(Ordering::SeqCst)
    }

    fn set(&self) {
        self.is_set.store(true, Ordering::SeqCst);
        lock(&self.opening).iter().for_each(|control| control.cancel());
    }

    /// For an archive that is about to be opened. Nothing if there is no point in it any more.
    fn admit(&self) -> Option<Arc<Control>> {
        let mut opening = lock(&self.opening);
        let control = (!self.is_set()).then(Arc::<Control>::default)?;
        opening.push(control.clone());
        Some(control)
    }

    fn dismiss(&self, control: &Arc<Control>) {
        lock(&self.opening).retain(|other| !Arc::ptr_eq(other, control));
    }
}

/// A search that ends when nobody wants to know any more.
struct Running(Arc<Stop>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.set();
    }
}

/// What all threads of a search have in common. The last one of them says that it is over, however that one ends.
struct Errand {
    generation: u64,
    folder: PathBuf,
    subfolders: bool,
    matcher: Matcher,
    /// For names in old ZIP files. They have to be read as they are when the archive is opened.
    code_page: Option<u32>,
    stop: Arc<Stop>,
    news: Sender<Tagged>,
    waker: Waker,
}

impl Drop for Errand {
    fn drop(&mut self) {
        self.tell(News::Ended);
    }
}

impl Errand {
    fn tell(&self, news: News) {
        let _ = self.news.send((self.generation, news));
        self.waker.wake();
    }

    fn start(self) -> Running {
        let running = Running(self.stop.clone());
        std::thread::spawn(move || {
            let errand = Arc::new(self);
            let (queue, archives) = channel::<(PathBuf, Arc<HashMap<String, bool>>)>();
            let archives = Arc::new(Mutex::new(archives));
            for _ in 0..workers(&errand.folder) {
                let (errand, archives) = (errand.clone(), archives.clone());
                std::thread::spawn(move || loop {
                    let next = lock(&archives).recv();
                    let Ok((archive, siblings)) = next else { return };
                    if errand.stop.is_set() {
                        return;
                    }
                    if let Some(result) = errand.look_into(&archive, &siblings) {
                        errand.tell(News::Checked(result));
                    }
                });
            }
            errand.walk(&queue);
        });
        running
    }

    /// Finds the archives, those of the folder itself first.
    fn walk(&self, queue: &Sender<(PathBuf, Arc<HashMap<String, bool>>)>) {
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        let mut folders = VecDeque::from([self.folder.clone()]);
        while let Some(folder) = folders.pop_front() {
            if self.stop.is_set() {
                return;
            }
            let Ok(entries) = std::fs::read_dir(&folder) else { continue };
            let mut archives = Vec::new();
            let mut in_cloud = HashSet::new();
            let mut siblings: HashMap<String, bool> = HashMap::new();
            for entry in entries.flatten() {
                if self.stop.is_set() {
                    return;
                }
                let (Ok(meta), Ok(file_type)) = (entry.metadata(), entry.file_type()) else { continue };
                let attrs = meta.file_attributes();
                let name = entry.file_name().to_string_lossy().into_owned();
                let local_file = file_type.is_file() && !file_type.is_symlink() && !is_in_cloud(attrs);
                // Record every file's enumeration-time status (which includes RECALL_ON_OPEN) so split/dynamic siblings are checked too.
                if !file_type.is_dir() {
                    siblings.insert(name.to_lowercase(), local_file);
                }
                // Links are left out, to files as well as to folders, so nobody goes around in circles.
                if attrs & HIDDEN_OR_SYSTEM != 0 || file_type.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if file_type.is_dir() {
                    // Cloud folders are skipped so read_dir never hydrates them.
                    if self.subfolders && !is_in_cloud(attrs) {
                        folders.push_back(path);
                    }
                } else if kind_of(&name) == Kind::Archive {
                    if is_in_cloud(attrs) {
                        in_cloud.insert(path.clone());
                    }
                    archives.push(path);
                }
            }
            if self.stop.is_set() {
                return;
            }
            archives.sort_by_cached_key(|path| names::sort_key(&name_of(path)));
            // Of all volumes, only those of RAR look like archives that have nothing to do with each other. Some of them may be in the cloud
            // and others not, but they are still one archive.
            if archives.iter().any(|path| name_of(path).to_lowercase().contains(".part")) {
                archives = names::distinct_archives(&archives);
            }
            if !archives.is_empty() {
                self.tell(News::More(archives.len()));
            }
            let siblings = Arc::new(siblings);
            for archive in archives {
                if self.stop.is_set() {
                    return;
                }
                if in_cloud.contains(&archive) {
                    self.tell(News::Checked(Err(Skip::Cloud)));
                } else {
                    // If only another volume is in the cloud, that comes out before any of them is opened.
                    let _ = queue.send((archive, siblings.clone()));
                }
            }
        }
    }

    /// Reads the list of an archive, and only that. `None` if the search has ended.
    fn look_into(&self, path: &Path, siblings: &Arc<HashMap<String, bool>>) -> Option<std::result::Result<Vec<Hit>, Skip>> {
        if has_no_list(&name_of(path)) {
            return Some(Err(Skip::Packed));
        }
        let parent = path.parent().map(Path::to_path_buf);
        let cloud_blocked = Arc::new(AtomicBool::new(false));
        // Reading a single byte of a cloud file would download all of it. This is asked about every volume before any of them is opened.
        let allow_file = {
            let siblings = siblings.clone();
            let cloud_blocked = cloud_blocked.clone();
            Arc::new(move |candidate: &Path| {
                let allowed = is_confirmed_local(candidate, parent.as_deref(), &siblings, |p| p.symlink_metadata().map(|m| (m.file_type().is_file(), m.file_attributes())));
                if !allowed {
                    cloud_blocked.store(true, Ordering::SeqCst);
                }
                allowed
            })
        };
        let control = self.stop.admit()?;
        let options = OpenOptions {
            usual_code_page: self.code_page,
            control: control.clone(),
            no_unpack: true,
            allow_file: Some(allow_file),
            ..Default::default()
        };
        let opened = Archive::open(path, &options);
        self.stop.dismiss(&control);
        if self.stop.is_set() {
            return None;
        }
        Some(match opened {
            _ if cloud_blocked.load(Ordering::SeqCst) => Err(Skip::Cloud),
            Ok(archive) if archive.info.is_single_stream() => Err(Skip::Packed),
            Ok(archive) if archive.info.items.is_empty() && archive.info.damaged => Err(Skip::Broken),
            Ok(archive) => Ok(self.matches(path, &archive)),
            Err(Error::PasswordRequired | Error::WrongPassword) => Err(Skip::Locked),
            Err(_) => Err(Skip::Broken),
        })
    }

    fn matches(&self, path: &Path, archive: &Archive) -> Vec<Hit> {
        // There is no name without a path that it is in, and sorting everything takes longer than that.
        if !archive.info.items.iter().any(|item| self.matcher.matches(&item.path)) {
            return Vec::new();
        }
        if self.stop.is_set() {
            return Vec::new();
        }
        let tree = Tree::build(&archive.info);
        let label: Arc<str> = path.strip_prefix(&self.folder).unwrap_or(path).to_string_lossy().into();
        // One more than can be shown tells that there are more.
        let nodes = tree.search(0, &self.matcher).into_iter().take(MOST + 1);
        nodes
            .map(|node| {
                let entry = tree.get(node);
                Hit { archive: path.to_path_buf(), label: label.clone(), target: Target { path: tree.path(node), is_dir: entry.is_dir() }, size: entry.size, modified: entry.modified }
            })
            .collect()
    }
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// True only if `candidate` is confirmed to be a local file (never a cloud placeholder, unconfirmed metadata failure, or
/// enumeration-only `RECALL_ON_OPEN` file). Truly absent optional sibling probes (`NotFound` and not in `siblings`) return
/// `true` so 7-Zip sees `S_FALSE` instead of falsely marking the archive as cloud-skipped.
fn is_confirmed_local(
    candidate: &Path,
    parent: Option<&Path>,
    siblings: &HashMap<String, bool>,
    meta_of: impl Fn(&Path) -> std::io::Result<(bool, u32)>,
) -> bool {
    let same_dir = candidate.parent() == parent;
    let name = name_of(candidate).to_lowercase();
    let known = if same_dir { siblings.get(&name).copied() } else { None };
    if known == Some(false) {
        return false;
    }
    match meta_of(candidate) {
        Ok((_, attrs)) if is_in_cloud(attrs) => false,
        Ok((is_file, _)) if is_file => known == Some(true),
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => known.is_none(),
        Err(_) => false,
    }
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

/// Whether this can only be listed by unpacking all of it. A single compressed file has no list either.
fn has_no_list(name: &str) -> bool {
    const STREAMS: [&str; 5] = ["gz", "bz2", "xz", "zst", "z"];
    // Of several volumes, the number is not what it is.
    let name = name.strip_suffix(".001").unwrap_or(name);
    names::is_compressed_tar(name) || STREAMS.contains(&names::extension(name).as_str())
}

// ---- the page ----

/// To come back to later.
#[derive(Clone)]
pub struct Kept {
    pub query: String,
    subfolders: bool,
    found: Rc<Found>,
    chosen: Option<usize>,
    scroll: f32,
}

/// Takes the place of the list as long as somebody looks for something in the archives of a folder.
pub struct ArchiveSearch {
    folder: PathBuf,
    waker: Waker,
    is_on: bool,
    subfolders: bool,
    /// What `found` is about.
    query: String,
    /// When to begin.
    due: Option<f64>,
    /// Counts the searches. Whatever an earlier one still has to say does not matter.
    generation: u64,
    running: Option<Running>,
    news: (Sender<Tagged>, Receiver<Tagged>),
    found: Rc<Found>,
    /// The row with the keyboard.
    chosen: Option<usize>,
    /// Scroll there as soon as the layout is known.
    is_goal: bool,
    /// How many rows there is room for.
    page: usize,
    key: Id,
}

impl ArchiveSearch {
    /// Only for folders on disk. It is off until somebody turns it on.
    pub fn of(place: &Place, waker: Waker) -> Option<ArchiveSearch> {
        if let Place::Folder(folder) = place { Some(ArchiveSearch::at(folder.path.clone(), waker)) } else { None }
    }

    fn at(folder: PathBuf, waker: Waker) -> ArchiveSearch {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        ArchiveSearch {
            folder,
            waker,
            is_on: false,
            subfolders: false,
            query: String::new(),
            due: None,
            generation: 0,
            running: None,
            news: channel(),
            found: Rc::default(),
            chosen: None,
            is_goal: false,
            page: 1,
            key: id(("archive-search", COUNTER.fetch_add(1, Ordering::Relaxed))),
        }
    }

    pub fn is_on(&self) -> bool {
        self.is_on
    }

    pub fn toggle(&mut self) {
        self.is_on = !self.is_on;
    }

    /// Whether the list of the folder makes room for what was found.
    pub fn is_shown(&self) -> bool {
        self.is_on && !self.query.is_empty()
    }

    /// Number of rows, if there are any instead of those of the folder.
    pub fn count(&self) -> Option<usize> {
        self.is_shown().then_some(self.found.hits.len())
    }

    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.due.is_some() || self.running.is_some()
    }

    pub fn keep(&self, ui: &Ui) -> Option<Kept> {
        let (query, found) = (self.query.clone(), self.found.clone());
        self.is_on.then(|| Kept { query, subfolders: self.subfolders, found, chosen: self.chosen, scroll: ui.scroll_offset(self.key) })
    }

    pub fn restore(&mut self, ui: &mut Ui, kept: &Kept) {
        self.restart(None);
        (self.is_on, self.subfolders, self.query) = (true, kept.subfolders, kept.query.clone());
        if kept.found.end == End::Open {
            // It had not come to an end, so it begins anew.
            self.due = (!kept.query.is_empty()).then_some(0.0);
            return;
        }
        (self.found, self.chosen) = (kept.found.clone(), kept.chosen);
        ui.scroll_to(self.key, kept.scroll);
    }

    /// The folder was read again, so there may be other archives in it.
    pub fn renew(&mut self) {
        if !self.query.is_empty() {
            self.restart(Some(0.0));
        }
    }

    /// Ends what is going on and forgets what was found. The next search begins at `due`, if there is one.
    fn restart(&mut self, due: Option<f64>) {
        self.running = None;
        self.generation += 1;
        self.found = Rc::default();
        self.chosen = None;
        self.due = due;
    }

    /// Keeps up with what somebody types and with what the threads have to say. True if there is something new.
    fn follow(&mut self, query: &str, now: f64) -> bool {
        let query = if self.is_on { query.trim() } else { "" };
        let is_other = query != self.query;
        if is_other {
            self.query = query.to_string();
            self.restart((!query.is_empty()).then_some(now + PAUSE));
        }
        if self.due.is_some_and(|due| due <= now) {
            self.due = None;
            let code_page = Some(Config::load().code_page).filter(|page| *page != 0);
            let (matcher, stop, news) = (Matcher::new(&self.query), Arc::default(), self.news.0.clone());
            let errand = Errand { generation: self.generation, folder: self.folder.clone(), subfolders: self.subfolders, matcher, code_page, stop, news, waker: self.waker };
            self.running = Some(errand.start());
        }
        let mut is_new = is_other;
        while let Ok((generation, news)) = self.news.1.try_recv() {
            if generation == self.generation {
                self.hear(news);
                is_new = true;
            }
        }
        is_new
    }

    fn hear(&mut self, news: News) {
        let found = Rc::make_mut(&mut self.found);
        if found.end != End::Open {
            return;
        }
        match news {
            News::More(count) => found.total += count,
            News::Checked(result) => {
                found.checked += 1;
                match result {
                    Ok(hits) => found.hits.extend(hits),
                    Err(skip) => found.skipped[skip as usize] += 1,
                }
                if found.hits.len() > MOST {
                    found.hits.truncate(MOST);
                    self.finish(End::Full);
                }
            }
            News::Ended => self.finish(End::Complete),
        }
    }

    fn finish(&mut self, end: End) {
        self.running = None;
        self.due = None;
        Rc::make_mut(&mut self.found).end = end;
    }

    fn status(&self) -> String {
        let found = &*self.found;
        let (checked, total, hits) = (format_count(found.checked as u64), format_count(found.total as u64), format_count(found.hits.len() as u64));
        match found.end {
            _ if self.query.is_empty() => tr("이름을 입력하면 압축파일 안에서 찾습니다", "Type a name to find it inside the archives").into(),
            End::Open if found.total == 0 => tr("압축파일을 찾는 중…", "Looking for archives…").into(),
            End::Open => trf!("{checked} / {total} 확인 중 · {hits}개 찾음", "Checking {checked} / {total} · {hits} found"),
            End::Stopped => trf!("중단함 · {checked} / {total} 확인 · {hits}개 찾음", "Stopped at {checked} / {total} · {hits} found"),
            End::Full => trf!("처음 {hits}개만 보여 줍니다", "Showing only the first {hits}"),
            End::Complete if found.total == 0 => tr("압축파일이 없습니다", "There are no archives").into(),
            End::Complete => {
                let opened = (found.checked - found.all_skipped()) as u64;
                trf!("압축파일 {}개에서 {hits}개 찾음", format_count(opened); "Found {hits} in {}", many(opened, "archive"))
            }
        }
    }

    // ---- keyboard ----

    /// Everything that would mean the rows of the folder otherwise. `is_free` if nothing but the search field has the keyboard.
    pub fn keys(&mut self, ui: &mut Ui, is_free: bool, go: &mut Option<Go>) {
        // There is no menu for these rows.
        if ui.key_shift(VK_F10) || ui.key(VK_APPS) || !is_free {
            return;
        }
        let last = self.found.hits.len().checked_sub(1);
        let at = self.chosen;
        let mut to = None;
        for (key, by) in [(VK_DOWN, 1), (VK_NEXT, self.page as isize), (VK_UP, -1), (VK_PRIOR, -(self.page as isize))] {
            if ui.key(key) {
                to = Some(at.map_or(0, |at| at.saturating_add_signed(by)));
            }
        }
        if let Some((to, last)) = to.zip(last) {
            self.chosen = Some(to.min(last));
            self.is_goal = true;
        }
        if ui.key(VK_RETURN) {
            match self.found.hits.get(self.chosen.unwrap_or(0)) {
                Some(hit) => *go = Some(hit.open()),
                // Nobody who presses it wants to wait.
                None => self.due = self.due.map(|_| 0.0),
            }
        }
    }

    // ---- drawing ----

    /// The button beside the search field, which gives some of its room for that.
    pub fn button(&mut self, ui: &mut Ui, rect: Rect) {
        let tip = tr("압축파일 안도 찾기 (Ctrl+Shift+F)", "In archives (Ctrl+Shift+F)");
        if ui.toggle_button("in-archives", rect, icon::ZIP, tip, true, self.is_on) {
            self.toggle();
        }
    }

    /// Draws the options, and what was found below them. What is left of `view` belongs to the folder, unless this returns true. So many
    /// entries of the folder itself are called like that as well.
    pub fn frame(&mut self, ui: &mut Ui, view: &mut Rect, query: &str, nearby: usize, icons: &mut Icons, go: &mut Option<Go>) -> bool {
        let now = ui.s.time;
        if self.follow(query, now) {
            ui.s.animating = true;
        }
        if let Some(due) = self.due {
            ui.wake_in((due - now).max(0.0));
        }
        if !self.is_on {
            return false;
        }
        let is_classic = ui.style.hairlines;
        let bar = view.cut_top(if is_classic { 34.0 } else { 44.0 }, 0.0);
        self.bar(ui, bar, nearby);
        ui.c.fill(Rect::new(bar.x, bar.bottom() - 1.0, bar.w, 1.0 / ui.c.scale), 0.0, ui.t.line);
        if !self.is_shown() {
            return false;
        }
        if let Some(summary) = self.found.skip_summary() {
            let line = view.cut_bottom(if is_classic { 27.0 } else { 32.0 }, 0.0);
            ui.c.fill(Rect { h: 1.0 / ui.c.scale, ..line }, 0.0, ui.t.line);
            let mut inner = line.inset_xy(14.0, 0.0);
            ui.c.icon(inner.cut_left(14.0, 8.0), icon::WARNING, 12.0, ui.t.warn);
            ui.c.text(inner, &summary, SMALL, Align::Left, ui.t.dim);
            let id = id("skipped-archives");
            let is_over = ui.touch(id, line).hovered;
            let why = tr(
                "전체 해제 필요: tar.gz처럼 모두 풀어야 목록을 볼 수 있습니다\n암호화: 파일 목록까지 암호로 잠겨 있습니다\n클라우드: 아직 이 PC에 내려받지 않았습니다\n손상·읽기 실패: 압축파일이 깨졌거나 열 수 없습니다",
                "Need full extraction: files like tar.gz have no list to look at\nEncrypted: even the file names need a password\nIn the cloud: not downloaded to this PC yet\nDamaged or unreadable: broken, or could not be opened",
            );
            ui.tip(id, line, is_over, why);
        }
        self.rows(ui, *view, icons, go);
        true
    }

    fn bar(&mut self, ui: &mut Ui, bar: Rect, nearby: usize) {
        let mut row = bar.inset_xy(14.0, 0.0);
        let label = tr("하위 폴더 포함", "Subfolders");
        let place = row.cut_left(ui.c.text_width(label, BODY).ceil() + 29.0, 16.0);
        if ui.checkbox("in-subfolders", place, label, &mut self.subfolders) && !self.query.is_empty() {
            self.restart(Some(0.0));
            ui.s.animating = true;
        }
        let is_busy = self.is_shown() && self.found.end == End::Open;
        let mut button = |ui: &mut Ui, key: &str, glyph: char, label: &str| {
            let width = ui.button_width(label, true) - 8.0;
            ui.button(key, row.cut_right(width, 12.0).center(width, bar.h - 10.0), Some(glyph), label, Look::Normal)
        };
        if is_busy && button(ui, "stop-search", icon::CANCEL, tr("중단", "Stop")) {
            self.finish(End::Stopped);
            ui.s.animating = true;
        } else if self.is_shown() && self.found.end == End::Stopped && button(ui, "search-again", icon::REFRESH, tr("다시 찾기", "Search again")) {
            self.restart(Some(0.0));
            ui.s.animating = true;
        }
        if is_busy {
            ui.spinner((row.x + 7.0, row.cy()), 6.5);
            row.cut_left(14.0, 9.0);
        }
        // What is in the folder itself is not in this list, but nobody should believe that there is nothing.
        if self.is_shown() && nearby > 0 {
            let label = trf!("이 폴더에도 {}개", format_count(nearby as u64); "{} in this folder", format_count(nearby as u64));
            let width = ui.c.text_width(&label, SMALL).ceil();
            if row.w > width + 200.0 {
                let place = row.cut_right(width, 12.0);
                if ui.link("found-nearby", place.x, bar.y, bar.h, &label, SMALL) {
                    self.is_on = false;
                    ui.s.animating = true;
                }
            }
        }
        ui.c.text(row, &self.status(), SMALL.tabular(), Align::Left, ui.t.dim);
    }

    fn rows(&mut self, ui: &mut Ui, view: Rect, icons: &mut Icons, go: &mut Option<Go>) {
        let is_classic = ui.style.hairlines;
        let (row, pad) = if is_classic { (40.0, 0.0) } else { (48.0, 6.0) };
        let count = self.found.hits.len();
        if count == 0 {
            if self.found.end != End::Open {
                let mut area = view.center(320.0, 90.0);
                ui.c.icon(area.cut_top(44.0, 6.0), icon::SEARCH, 32.0, ui.t.faint);
                ui.c.text(area.cut_top(22.0, 0.0), tr("찾은 항목이 없습니다", "Nothing found"), BODY, Align::Center, ui.t.dim);
            }
            return;
        }
        self.page = (view.h / row).floor().max(1.0) as usize;
        let height = count as f32 * row + 2.0 * pad;
        if let Some(at) = self.chosen.filter(|_| std::mem::take(&mut self.is_goal)) {
            let top = at as f32 * row;
            ui.scroll_into_view(self.key, view.h, top, top + row + 2.0 * pad);
        }
        let offset = ui.scroll(self.key, view, height);
        let first = ((offset - pad) / row).floor().max(0.0) as usize;
        let last = (((offset + view.h - pad) / row).ceil().max(0.0) as usize).min(count);
        ui.push_clip(view);
        for i in first..last {
            let rect = Rect::new(view.x + pad, view.y + pad + i as f32 * row - offset, view.w - 14.0 - pad, row);
            self.row(ui, i, rect, icons, go);
        }
        ui.pop_clip();
        ui.scroll_bar(self.key, view, height);
    }

    /// The name, and below it where that is.
    fn row(&mut self, ui: &mut Ui, i: usize, rect: Rect, icons: &mut Icons, go: &mut Option<Go>) {
        let (c, t, is_classic) = (ui.c, ui.t, ui.style.hairlines);
        let key = self.key ^ id(("hit", i));
        let touch = ui.touch(key, rect);
        let hover = ui.glide(key, touch.hovered as u8 as f32, 0.12);
        let radius = if is_classic { 0.0 } else { ui.style.item };
        if touch.pressed {
            self.chosen = Some(i);
            ui.s.focus = Some(id("search"));
        }
        if self.chosen == Some(i) {
            c.fill(rect, radius, t.tint);
        }
        c.fill(rect, radius, t.hover.fade(hover));
        if touch.hovered {
            ui.s.cursor = Cursor::Hand;
        }

        let hit = &self.found.hits[i];
        let (folder, name) = hit.parts();
        let mut row = rect.inset_xy(if is_classic { 7.0 } else { 10.0 }, 0.0);
        let side = if is_classic { 22.0 } else { 28.0 };
        icons.draw(c, &t, row.cut_left(side, 10.0).center(side, side), name, hit.target.is_dir, 1.0);
        let size = row.cut_right(78.0, 18.0);
        if let Some(bytes) = hit.size {
            c.text(size, &format_size(bytes), SMALL.tabular(), Align::Right, t.dim);
        }
        if row.w > 380.0 {
            let modified = row.cut_right(118.0, 18.0);
            if let Some(ticks) = hit.modified {
                c.text(modified, &shell::format_time(ticks), SMALL.tabular(), Align::Right, t.dim);
            }
        }

        let mut lines = row.center(row.w, if is_classic { 34.0 } else { 38.0 });
        c.text(lines.cut_top(if is_classic { 18.0 } else { 21.0 }, 0.0), name, BODY, Align::Left, t.text);
        icons.draw(c, &t, lines.cut_left(14.0, 5.0).center(14.0, 14.0), &hit.label, false, 1.0);
        let is_cut = [(name, BODY, row.w), (&format!("{}  ›  {folder}", hit.label), SMALL, lines.w)].iter().any(|(text, font, room)| c.text_width(text, *font) > *room);
        // The archive gives way to the folder in it, but only so far.
        let (whole, inner) = (c.text_width(&hit.label, SMALL).ceil() + 1.0, if folder.is_empty() { 0.0 } else { c.text_width(folder, SMALL).ceil() + 25.0 });
        let label = lines.cut_left(whole.min((lines.w - inner).max(lines.w * 0.55)), 0.0);
        c.text(label, &hit.label, SMALL, Align::Left, t.text.fade(0.8));
        if !folder.is_empty() {
            c.text(lines.cut_left(24.0, 0.0), "›", SMALL, Align::Center, t.faint);
            c.text(lines, folder, SMALL, Align::Left, t.dim);
        }
        ui.tip(key, rect, touch.hovered && is_cut, &format!("{}\n{}", hit.label, hit.target.path));
        if touch.clicked {
            *go = Some(hit.open());
        }
    }
}

// Without a window there is nobody to wake, which only debug builds allow for.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    use dz_engine::create::Kind as Format;

    use crate::stream::tests::Folder as Temp;
    use crate::tree::tests::{is_away, put_in_cloud};

    fn search(dir: &Temp, subfolders: bool) -> ArchiveSearch {
        let mut search = ArchiveSearch::at(dir.0.clone(), Waker::none());
        assert!(!search.is_on && !search.subfolders);
        (search.is_on, search.subfolders) = (true, subfolders);
        search
    }

    /// Waits until it has found everything. The clock of the window is far ahead, so nobody waits for more letters.
    fn finish(search: &mut ArchiveSearch, query: &str) {
        let began = Instant::now();
        search.follow(query, 0.0);
        while search.found.end == End::Open {
            assert!(began.elapsed() < Duration::from_secs(30), "this takes too long");
            search.follow(query, 1e6);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Archive and path of everything that was found, in an order that does not depend on the threads.
    fn found(search: &ArchiveSearch) -> Vec<(String, String)> {
        let mut found: Vec<_> = search.found.hits.iter().map(|hit| (hit.label.to_string(), hit.target.path.clone())).collect();
        found.sort();
        found
    }

    fn pairs(all: &[(&str, &str)]) -> Vec<(String, String)> {
        all.iter().map(|(archive, path)| (archive.to_string(), path.to_string())).collect()
    }

    fn look(dir: &Temp, subfolders: bool, query: &str) -> ArchiveSearch {
        let mut search = search(dir, subfolders);
        finish(&mut search, query);
        search
    }

    /// A ZIP and a 7z file with folders in them, and some more that are of no interest.
    fn library(name: &str) -> Temp {
        let dir = Temp::new(name);
        let source = dir.0.join("원본");
        for file in ["사진/도봉산/정상.jpg", "사진/도봉산/메모.txt", "사진/바다.jpg", "도봉산 안내.pdf", "README.txt"] {
            dir.write(&format!("원본/{file}"), file);
        }
        dir.pack(&[source.join("사진"), source.join("README.txt")], "a.zip", Format::Zip, |_| {});
        dir.pack(&[source.join("사진"), source.join("도봉산 안내.pdf")], "b.7z", Format::SevenZip, |_| {});
        for number in 0..12 {
            dir.pack(&[source.join("README.txt")], &format!("other{number}.zip"), Format::Zip, |_| {});
        }
        std::fs::create_dir_all(dir.0.join("안쪽/더 안쪽")).unwrap();
        dir.pack(&[source.join("사진")], "안쪽/더 안쪽/c.zip", Format::Zip, |_| {});
        dz_engine::util::remove_tree(&source).unwrap();
        dir
    }

    #[test]
    fn names_are_found_in_all_archives_of_a_folder() {
        let dir = library("search-all");
        let search = look(&dir, false, "도봉산");
        assert_eq!(found(&search), pairs(&[("a.zip", "사진/도봉산"), ("b.7z", "도봉산 안내.pdf"), ("b.7z", "사진/도봉산")]));
        assert_eq!((search.found.end, search.found.checked, search.found.total, search.found.all_skipped()), (End::Complete, 14, 14, 0));
        assert!(search.running.is_none() && search.found.skip_summary().is_none());
        for hit in &search.found.hits {
            assert_eq!(hit.target.is_dir, hit.target.path.ends_with("도봉산"));
            assert!(hit.archive.is_file() && hit.size.is_some_and(|size| size > 0));
        }
        // Somewhere deep inside, and whatever the capitals are.
        assert_eq!(found(&look(&dir, false, "정상")), pairs(&[("a.zip", "사진/도봉산/정상.jpg"), ("b.7z", "사진/도봉산/정상.jpg")]));
        assert_eq!(look(&dir, false, "readme").found.hits.len(), 13);
        // The path is not the name.
        assert!(look(&dir, false, "사진/").found.hits.is_empty());
        // Nobody has unpacked anything next to them.
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 15);
    }

    #[test]
    fn first_consonants_and_names_from_a_mac_are_found() {
        let dir = library("search-initials");
        let all = pairs(&[("a.zip", "사진/도봉산"), ("b.7z", "도봉산 안내.pdf"), ("b.7z", "사진/도봉산")]);
        assert_eq!(found(&look(&dir, false, "ㄷㅂㅅ")), all);
        assert_eq!(found(&look(&dir, false, " ㄷㅂㅅ ㅇㄴ ")), pairs(&[("b.7z", "도봉산 안내.pdf")]));
        // The same syllables, taken apart.
        let apart = "\u{1103}\u{1169}\u{1107}\u{1169}\u{11BC}\u{1109}\u{1161}\u{11AB}";
        assert_eq!(found(&look(&dir, false, apart)), all);
    }

    #[test]
    fn subfolders_are_only_searched_if_somebody_wants_that() {
        let dir = library("search-deep");
        let mut search = search(&dir, false);
        finish(&mut search, "정상");
        assert_eq!((search.found.total, search.found.hits.len()), (14, 2));
        search.subfolders = true;
        search.restart(Some(0.0));
        finish(&mut search, "정상");
        assert_eq!(search.found.total, 15);
        assert_eq!(found(&search), pairs(&[("a.zip", "사진/도봉산/정상.jpg"), ("b.7z", "사진/도봉산/정상.jpg"), (r"안쪽\더 안쪽\c.zip", "사진/도봉산/정상.jpg")]));
    }

    #[test]
    fn a_link_does_not_lead_around_in_circles() {
        let dir = library("search-link");
        let link = dir.0.join("안쪽").join("고리");
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&dir.0).output().unwrap();
        assert!(made.status.success() && link.join("a.zip").is_file());
        assert_eq!(look(&dir, true, "정상").found.total, 15);
        std::fs::remove_dir(link).unwrap();
    }

    #[test]
    fn whatever_cannot_be_listed_is_skipped_and_counted() {
        let dir = Temp::new("search-skips");
        let file = dir.write("도봉산.txt", "x".repeat(5000));
        let pack = |name: &str, kind: Format, password: bool| {
            dir.pack(std::slice::from_ref(&file), name, kind, |o| (o.password, o.encrypt_names) = (password.then(|| "1234".into()), password && kind == Format::SevenZip))
        };
        pack("good.zip", Format::Zip, false);
        // Its names can be read all the same.
        pack("password.zip", Format::Zip, true);
        pack("locked.7z", Format::SevenZip, true);
        let tar = |name: &str| {
            let made = std::process::Command::new(r"C:\Windows\System32\tar.exe").arg("-czf").arg(dir.0.join(name)).arg("-C").arg(&dir.0).arg("도봉산.txt").status();
            assert!(made.unwrap().success());
        };
        tar("a.tar.gz");
        tar("b.tgz");
        // These are not even opened, so it does not matter what they are.
        for name in ["c.tar.xz", "d.txz", "e.tar.bz2", "f.tbz2", "g.tar.zst", "h.log.gz", "i.bz2", "j.xz", "k.zst", "l.tar.gz.001"] {
            dir.write(name, "x");
        }
        dir.write("broken.zip", "PK\u{3}\u{4} and nothing else");
        dir.write("nothing.7z", "");
        let away = pack("away.zip", Format::Zip, false);
        put_in_cloud(&away);
        // Neither of these is an archive to look into.
        dir.write("book.epub", "x");
        dir.write("도봉산.pdf", "x");

        let search = look(&dir, false, "도봉산");
        assert_eq!(found(&search), pairs(&[("good.zip", "도봉산.txt"), ("password.zip", "도봉산.txt")]));
        // Packed, locked, in the cloud, broken.
        assert_eq!((search.found.skipped, search.found.checked, search.found.total), ([12, 1, 1, 2], 18, 18));
        assert_eq!(search.found.skip_summary().unwrap(), "압축파일 16개 건너뜀: 전체 해제 필요 12 · 암호화 1 · 클라우드 1 · 손상·읽기 실패 2");
        assert!(is_away(&away), "somebody has read it");
        assert!(SKIPS.iter().enumerate().all(|(at, (skip, _))| *skip as usize == at));
    }

    /// Any volume in the cloud keeps all of them from being opened, and all of them are one archive.
    #[test]
    fn volumes_belong_together() {
        let dir = Temp::new("search-volumes");
        let file = dir.write("도봉산.bin", crate::stream::tests::film(300_000));
        dir.pack(&[file], "cut.7z", Format::SevenZip, |o| o.volume_size = Some(100_000));
        assert!(dir.0.join("cut.7z.003").is_file());
        assert_eq!(found(&look(&dir, false, "도봉산")), pairs(&[("cut.7z.001", "도봉산.bin")]));
        put_in_cloud(&dir.0.join("cut.7z.002"));
        let search = look(&dir, false, "도봉산");
        assert_eq!((search.found.skipped, search.found.total), ([0, 0, 1, 0], 1));
        assert!(is_away(&dir.0.join("cut.7z.002")));
        // Volumes of RAR all look like archives.
        for number in 1..=3 {
            dir.write(&format!("x.part{number}.rar"), "x");
        }
        assert_eq!(look(&dir, false, "도봉산").found.total, 2);
    }

    /// Whichever volumes are in the cloud, it is one archive that is skipped once, and nobody opens any of them.
    #[test]
    fn volumes_of_rar_that_are_partly_in_the_cloud_count_once() {
        for away in [&[1][..], &[2], &[3], &[1, 3], &[2, 3], &[1, 2, 3]] {
            let dir = Temp::new("search-mixed-rar");
            let volumes = [1, 2, 3].map(|number| dir.write(&format!("x.part{number}.rar"), "x"));
            away.iter().for_each(|number| put_in_cloud(&volumes[number - 1]));
            // Whoever tried to open one of these would fail, and it would count as broken.
            let _held = volumes.each_ref().map(|path| std::fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap());
            let search = look(&dir, false, "도봉산");
            assert_eq!((search.found.skipped, search.found.checked, search.found.total), ([0, 0, 1, 0], 1, 1), "{away:?}");
        }
    }

    /// Neither is it looked into, nor does it count as one in the cloud.
    #[test]
    fn a_link_to_an_archive_is_left_out() {
        let dir = Temp::new("search-file-link");
        let zip = dir.pack(&[dir.write("도봉산.txt", "x")], "a.zip", Format::Zip, |_| {});
        // Not everybody may make such links.
        if std::os::windows::fs::symlink_file(&zip, dir.0.join("link.zip")).is_ok() {
            let search = look(&dir, false, "도봉산");
            assert_eq!(found(&search), pairs(&[("a.zip", "도봉산.txt")]));
            assert_eq!((search.found.all_skipped(), search.found.total), (0, 1));
        }
    }

    /// The extension does not say so, but it is a compressed tar.
    #[test]
    fn a_tar_with_another_name_is_not_unpacked() {
        let dir = Temp::new("search-mislabelled");
        dir.write("도봉산.txt", crate::stream::tests::film(2_000_000));
        let tar = dir.0.join("a.tar.gz");
        assert!(std::process::Command::new(r"C:\Windows\System32\tar.exe").arg("-czf").arg(&tar).arg("-C").arg(&dir.0).arg("도봉산.txt").status().unwrap().success());
        let mut data = std::fs::read(&tar).unwrap();
        std::fs::remove_file(tar).unwrap();
        dir.write("a.zip", &data);
        // Another one says in its header that it is a tar, so that it would be unpacked right away.
        assert_eq!((&data[..3], data[3]), (&[0x1F, 0x8B, 8][..], 0));
        data[3] = 8;
        data.splice(10..10, *b"b.tar\0");
        dir.write("b.zip", &data);
        let search = look(&dir, false, "도봉산");
        assert_eq!((search.found.skipped, search.found.hits.len()), ([2, 0, 0, 0], 0));
    }

    #[test]
    fn another_query_ends_the_search_before_it() {
        let dir = library("search-cancel");
        let mut search = search(&dir, false);
        search.follow("도봉산", 0.0);
        // Not before somebody has stopped typing.
        assert!(search.running.is_none() && search.due.is_some());
        search.follow("도봉산", PAUSE / 2.0);
        assert!(search.running.is_none());
        search.follow("도봉산", 10.0);
        let first = search.running.as_ref().unwrap().0.clone();
        assert!(!first.is_set());
        let old = search.generation;

        search.follow("바다", 10.1);
        assert!(first.is_set() && first.admit().is_none() && search.generation != old && search.found.hits.is_empty());
        // Whatever the first one has still found does not turn up.
        let late = || Hit { archive: "z.zip".into(), label: "z.zip".into(), target: Target { path: "도봉산".into(), is_dir: false }, size: None, modified: None };
        for news in [News::More(100), News::Checked(Ok(vec![late()])), News::Checked(Err(Skip::Broken)), News::Ended] {
            search.news.0.send((old, news)).unwrap();
        }
        search.follow("바다", 10.1);
        assert_eq!((search.found.end, search.found.total, search.found.checked, search.found.hits.len()), (End::Open, 0, 0, 0));
        finish(&mut search, "바다");
        assert_eq!(found(&search), pairs(&[("a.zip", "사진/바다.jpg"), ("b.7z", "사진/바다.jpg")]));
        assert_eq!((search.found.total, search.found.all_skipped()), (14, 0));
    }

    #[test]
    fn everything_that_makes_it_pointless_ends_it() {
        let dir = library("search-ends");
        let begin = || {
            let mut search = search(&dir, false);
            search.follow("도봉산", 0.0);
            search.follow("도봉산", 10.0);
            let stop = search.running.as_ref().unwrap().0.clone();
            assert!(!stop.is_set());
            (search, stop)
        };
        let (mut stopped, stop) = begin();
        stopped.finish(End::Stopped);
        assert!(stop.is_set());
        // It stays that way, whatever is still on its way.
        let count = stopped.found.checked;
        std::thread::sleep(Duration::from_millis(100));
        stopped.follow("도봉산", 11.0);
        assert_eq!((stopped.found.end, stopped.found.checked), (End::Stopped, count));

        let (mut off, stop) = begin();
        off.toggle();
        off.follow("도봉산", 11.0);
        assert!(stop.is_set() && !off.is_shown() && !off.is_busy());
        let (mut empty, stop) = begin();
        empty.follow("  ", 11.0);
        assert!(stop.is_set() && !empty.is_shown() && !empty.is_busy());
        let (mut read_again, stop) = begin();
        read_again.renew();
        assert!(stop.is_set() && read_again.due.is_some());
        // The folder was left, or the window was closed.
        let (gone, stop) = begin();
        drop(gone);
        assert!(stop.is_set());
    }

    /// An archive that is just being opened is let go of as well.
    #[test]
    fn stopping_reaches_what_is_being_opened() {
        let stop = Stop::default();
        let (a, b) = (stop.admit().unwrap(), stop.admit().unwrap());
        stop.dismiss(&a);
        stop.set();
        assert!(!a.is_cancelled() && b.is_cancelled() && stop.admit().is_none());
    }

    #[test]
    fn there_is_an_end_to_what_can_be_shown() {
        let dir = library("search-most");
        let mut search = search(&dir, false);
        search.follow("a", 0.0);
        let hit = |i: usize| Hit { archive: "z.zip".into(), label: "z.zip".into(), target: Target { path: format!("a{i}"), is_dir: false }, size: None, modified: None };
        for _ in 0..3 {
            search.hear(News::Checked(Ok((0..MOST / 2).map(hit).collect())));
        }
        assert_eq!((search.found.end, search.found.hits.len()), (End::Full, MOST));
    }

    #[test]
    fn a_file_is_told_from_a_folder_with_its_name() {
        let dir = Temp::new("search-target");
        let zip = dir.pack(&[dir.write("가/나/다.txt", "x").parent().unwrap().parent().unwrap().to_path_buf()], "a.zip", Format::Zip, |_| {});
        let tree = Tree::build(&Archive::open(&zip, &OpenOptions::default()).unwrap().info);
        let find = |path: &str, is_dir: bool| Target { path: path.into(), is_dir }.find(&tree).map(|node| tree.path(node));
        assert_eq!(find("가/나/다.txt", false).as_deref(), Some("가/나/다.txt"));
        assert_eq!(find("가/나", true).as_deref(), Some("가/나"));
        assert_eq!(find("가", true).as_deref(), Some("가"));
        assert!(find("가/나", false).is_none() && find("다.txt", false).is_none() && find("라/마", false).is_none());
    }

    /// Enumeration-only RECALL_ON_OPEN files, metadata failures, dynamic cloud siblings, and cloud subfolders are all blocked.
    #[test]
    fn cloud_checks_block_enumeration_only_and_dynamic_siblings() {
        let parent = Path::new(r"C:\folder");
        let mut siblings = HashMap::new();
        siblings.insert("local.zip".into(), true);
        siblings.insert("recall.zip".into(), false); // e.g. RECALL_ON_OPEN only visible during FindFirstFile
        siblings.insert("disk2.cab".into(), false);
        let normal = |_: &Path| Ok((true, 0x20));
        let offline = |_: &Path| Ok((true, 0x1000));
        let denied = |_: &Path| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"));
        let missing = |_: &Path| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));

        assert!(is_confirmed_local(&parent.join("local.zip"), Some(parent), &siblings, normal));
        assert!(!is_confirmed_local(&parent.join("recall.zip"), Some(parent), &siblings, normal));
        assert!(!is_confirmed_local(&parent.join("disk2.cab"), Some(parent), &siblings, normal));
        assert!(!is_confirmed_local(&parent.join("local.zip"), Some(parent), &siblings, offline));
        assert!(!is_confirmed_local(&parent.join("local.zip"), Some(parent), &siblings, denied));
        // Unenumerated file that suddenly appears without enumeration-level confirmation is refused.
        assert!(!is_confirmed_local(&parent.join("appeared.cab"), Some(parent), &siblings, normal));
        // Non-existent optional probe (e.g. 7-Zip checking next volume) is allowed to return NotFound -> S_FALSE.
        assert!(is_confirmed_local(&parent.join("next.r00"), Some(parent), &siblings, missing));
        // Cloud subfolder is skipped during walk without enumerating its contents.
        let dir = Temp::new("search-cloud-dir");
        let sub = dir.0.join("cloud-sub");
        std::fs::create_dir(&sub).unwrap();
        dir.pack(&[dir.write("in.txt", "x")], "cloud-sub/hidden.zip", Format::Zip, |_| {});
        let wide: Vec<u16> = sub.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
        unsafe {
            use windows::Win32::Storage::FileSystem::{GetFileAttributesW, SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
            let before = GetFileAttributesW(windows::core::PCWSTR(wide.as_ptr()));
            SetFileAttributesW(windows::core::PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(before | 0x1000)).unwrap();
        }
        let search = look(&dir, true, "in");
        assert_eq!((search.found.total, search.found.hits.len()), (0, 0));
    }
}
