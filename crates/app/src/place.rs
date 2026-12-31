//! Places the main window can show: folders on disk and opened archives.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use dz_engine::extract::Selection;
use dz_engine::identity::Identity;
use dz_engine::lang::Text;
use dz_engine::{names, util, ArchiveInfo, Item};

use crate::encode::{ArchiveSource, MediaSource};
use crate::epub::Fault;
use crate::opening::Opened;
use crate::reader::Volume;
use crate::session::WindowSession;
use crate::shell::{self, ShellThread};
use crate::store::Store;
use crate::tree::Tree;

pub struct Folder {
    pub path: PathBuf,
    pub tree: Arc<Tree>,
    pub store: Arc<Store>,
    /// The folders on the way here, with their names as Explorer shows them.
    pub way: Vec<(String, PathBuf)>,
    pub free: Option<u64>,
}

impl Folder {
    /// May take a while on slow disks.
    pub fn read(path: &Path) -> io::Result<Folder> {
        let tree = Tree::read_folder(path)?;
        // The files are numbered in this order.
        let files = tree.nodes.iter().filter(|n| n.item.is_some()).map(|n| path.join(&n.name)).collect();
        let in_cloud = tree.nodes.iter().filter(|n| n.in_cloud).filter_map(|n| n.item).collect();
        Ok(Folder {
            path: path.to_path_buf(),
            tree: Arc::new(tree),
            store: Arc::new(Store::files_and_cloud(files, in_cloud)),
            way: way_to(path),
            free: util::free_space(path),
        })
    }

    pub fn name(&self) -> String {
        self.way.last().map(|(name, _)| name.clone()).unwrap_or_default()
    }

    pub fn paths(&self, nodes: &[u32]) -> Vec<PathBuf> {
        nodes.iter().map(|n| self.path.join(&self.tree.get(*n).name)).collect()
    }
}

/// A folder and those above it, the outermost first. Belongs on a background thread as well.
pub fn way_to(folder: &Path) -> Vec<(String, PathBuf)> {
    let _com = ShellThread::new();
    let mut way: Vec<_> =
        folder.ancestors().filter(|p| !p.as_os_str().is_empty()).map(|p| (shell::display_name(p), p.to_path_buf())).collect();
    way.reverse();
    way
}

/// An opened archive.
pub struct Bundle {
    pub info: Arc<ArchiveInfo>,
    pub tree: Arc<Tree>,
    pub store: Arc<Store>,
    pub password: Option<String>,
    /// Encoding of the names that the user chose; `None` is automatic.
    pub code_page: Option<u32>,
    pub way: Vec<(String, PathBuf)>,
    /// For archives that were found inside of other archives.
    pub inside: Option<Rc<Inside>>,
    /// If this is one, or why it cannot be read.
    pub book: Option<Result<Volume, Fault>>,
}

pub struct Inside {
    pub outer: Rc<Bundle>,
    /// Logical path of this archive inside `outer` (e.g. `"Series/Vol1/inner.zip"`).
    pub member: String,
    /// Holds the inner archive as a file, as long as anything refers to it. That may be work in another window.
    pub session: Arc<WindowSession>,
}

impl Bundle {
    pub fn new(opened: Opened, code_page: Option<u32>, inside: Option<Rc<Inside>>) -> Bundle {
        let Opened { info, tree, store, password, way, book } = opened;
        // To an archive in a temporary folder leads only the one around it.
        let way = if inside.is_some() { Vec::new() } else { way };
        Bundle { info, tree, store, password, code_page, way, inside, book }
    }

    /// The folder that things are extracted to: where the archive is, or the outermost one around it.
    pub fn home(&self) -> PathBuf {
        match &self.inside {
            Some(inside) => inside.outer.home(),
            None => self.info.path.parent().unwrap_or(Path::new(".")).to_path_buf(),
        }
    }

    /// Something in there that is to have another format. `memory_limit` is how much of it may stay in memory.
    pub fn media(&self, index: u32, memory_limit: u64) -> Option<MediaSource> {
        let packed = ArchiveSource::new(self.info.clone(), index, self.password.clone(), memory_limit)?;
        Some(MediaSource::Archive(ArchiveSource { folder: self.home(), keep: self.keep(), ..packed }))
    }

    /// Whoever still wants to read this archive after its window was closed holds on to that. Only one in a temporary folder has it.
    pub fn keep(&self) -> Option<Arc<WindowSession>> {
        self.inside.as_ref().map(|inside| inside.session.clone())
    }

    /// The list is readable, but the contents need a password that is not known yet.
    pub fn is_locked(&self) -> bool {
        self.info.encrypted && self.password.is_none()
    }

    /// Whether files can be added and removed.
    pub fn can_change(&self) -> bool {
        self.why_fixed().is_none()
    }

    /// Why files can be neither added nor removed.
    pub fn why_fixed(&self) -> Option<Text> {
        if self.inside.is_some() {
            Some(Text("다른 압축파일 안에 있어 바꿀 수 없습니다", "It is inside another archive, so it cannot be changed"))
        } else if self.info.is_split() {
            Some(Text("분할된 압축파일은 바꿀 수 없습니다", "Split archives cannot be changed"))
        } else if self.info.missing_volume.is_some() {
            Some(Text("분할된 압축파일의 일부가 없어 바꿀 수 없습니다", "A volume is missing, so the archive cannot be changed"))
        } else if self.info.damaged {
            Some(Text("손상된 압축파일은 바꿀 수 없습니다", "Damaged archives cannot be changed"))
        } else if !matches!(self.info.format.as_str(), "zip" | "7z") {
            Some(Text("ZIP과 7Z만 바꿀 수 있습니다", "Only ZIP and 7Z archives can be changed"))
        } else {
            None
        }
    }

    /// Showing single pictures does not mean reading gigabytes of other files first.
    pub fn has_quick_pictures(&self) -> bool {
        self.info.is_random_access_read() || self.info.unpacked_size() < 1 << 30
    }

    /// Entries with everything below them, for extracting. Paths start below `base`.
    pub fn selection(&self, nodes: &[u32], base: u32) -> Selection {
        let indices = self.tree.items(nodes).into_iter().map(|i| self.info.items[i as usize].index).collect();
        Selection { indices, base: self.tree.path(base) }
    }

    /// Where these entries should end up when they are extracted straight into `folder`. Where they really are is only
    /// known afterwards, see [`outputs`].
    pub fn likely_outputs(&self, folder: &Path, nodes: &[u32], base: u32) -> Vec<PathBuf> {
        let base = self.tree.path(base);
        let paths = real_ones(&self.tree, nodes).into_iter().map(|node| likely_output(&self.tree, folder, node, &base));
        paths.filter(|path| path != folder).collect()
    }
}

fn likely_output(tree: &Tree, folder: &Path, node: u32, base: &str) -> PathBuf {
    let path = tree.path(node);
    let rest = path.strip_prefix(base).unwrap_or(&path);
    names::safe_components(rest).iter().fold(folder.to_path_buf(), |p, part| p.join(part))
}

/// How many folders deep a name leads on the disk. "." and ".." lead nowhere there, and a backslash is part of the name only
/// in the archive.
fn depth(tree: &Tree, node: u32) -> usize {
    names::safe_components(&tree.get(node).name).len()
}

/// The chosen entries. Folders that do not exist on the disk, like ".", stand for what is in them.
fn real_ones(tree: &Tree, nodes: &[u32]) -> Vec<u32> {
    let mut real = Vec::new();
    let mut stack: Vec<u32> = nodes.iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        if tree.get(node).is_dir() && depth(tree, node) == 0 {
            stack.extend(tree.get(node).children.iter().rev());
        } else {
            real.push(node);
        }
    }
    real
}

/// Where these entries are after they were extracted straight into `folder`. Two of them may have had the same name for
/// Windows, so one is called something else now. Entries that did not come out are missing here. `placed` says where the
/// files are, by the numbers of their items. This is handed to other programs, so nothing outside of `folder` is ever among
/// it, and not the folder itself either.
pub fn outputs(tree: &Tree, info: &ArchiveInfo, folder: &Path, nodes: &[u32], base: u32, placed: &HashMap<u32, PathBuf>) -> Vec<PathBuf> {
    let file = |node: u32| tree.get(node).item.and_then(|item| placed.get(&info.items[item as usize].index));
    let base = tree.path(base);
    let is_inside = |path: &Path| path != folder && path.starts_with(folder);
    let mut seen = HashSet::new();
    let paths = real_ones(tree, nodes).into_iter().filter_map(|node| {
        if !tree.get(node).is_dir() {
            return file(node).filter(|path| is_inside(path)).cloned();
        }
        let likely = likely_output(tree, folder, node, &base);
        // Any file in there tells how the folder is called.
        let inside = tree.with_descendants(node).into_iter().filter(|n| !tree.get(*n).is_dir()).find_map(|n| Some((n, file(n)?)));
        let found = inside.and_then(|(inner, path)| {
            let steps = std::iter::successors(Some(inner), |n| Some(tree.get(*n).parent)).take_while(|n| *n != node).map(|n| depth(tree, n)).sum();
            path.ancestors().nth(steps).map(Path::to_path_buf)
        });
        // It may be called something else, but it is as deep as it should be. Anything above it was not chosen.
        let is_it = |path: &PathBuf| is_inside(path) && path.is_dir() && path.components().count() == likely.components().count();
        found.filter(is_it).or_else(|| Some(likely.clone()).filter(is_it))
    });
    // Folders whose names differ only in capitals are a single one now.
    paths.filter(|path| seen.insert(path.to_string_lossy().to_lowercase())).collect()
}

/// Whether an archive that was opened again still is the one that a list was made of. If not, the numbers in that list mean
/// something else now. Nobody can tell on some servers which file it is, and then the list has to do.
pub fn is_same_archive(old: &ArchiveInfo, new: &ArchiveInfo) -> bool {
    let is_same_file = |(old, new): (&Option<Identity>, &Option<Identity>)| old.is_none() || new.is_none() || old == new;
    let is_same_item = |(a, b): (&Item, &Item)| {
        (a.index, a.is_dir, a.size, a.packed, a.crc, a.modified, a.encrypted) == (b.index, b.is_dir, b.size, b.packed, b.crc, b.modified, b.encrypted)
            && a.path == b.path
    };
    old.path == new.path
        && old.volumes == new.volumes
        && old.identities.iter().zip(&new.identities).all(is_same_file)
        && old.items.len() == new.items.len()
        && old.items.iter().zip(&new.items).all(is_same_item)
}

/// The same without opening anything: whether another file lies where one of its own was.
pub fn was_replaced(info: &ArchiveInfo) -> bool {
    info.known_volumes().iter().any(|(path, known)| known.is_some_and(|known| Identity::of(path).is_ok_and(|now| now != known)))
}

#[derive(Clone)]
pub enum Place {
    Folder(Rc<Folder>),
    Archive(Rc<Bundle>),
}

impl Place {
    pub fn tree(&self) -> &Arc<Tree> {
        match self {
            Place::Folder(folder) => &folder.tree,
            Place::Archive(bundle) => &bundle.tree,
        }
    }

    pub fn store(&self) -> &Arc<Store> {
        match self {
            Place::Folder(folder) => &folder.store,
            Place::Archive(bundle) => &bundle.store,
        }
    }

    pub fn name(&self) -> String {
        match self {
            Place::Folder(folder) => folder.name(),
            Place::Archive(bundle) => bundle.info.file_name(),
        }
    }

    /// The folder itself or the archive file.
    pub fn path(&self) -> &Path {
        match self {
            Place::Folder(folder) => &folder.path,
            Place::Archive(bundle) => &bundle.info.path,
        }
    }

    pub fn is_same(&self, other: &Place) -> bool {
        match (self, other) {
            (Place::Folder(a), Place::Folder(b)) => Rc::ptr_eq(a, b),
            (Place::Archive(a), Place::Archive(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Number of a file in the store of pictures.
    pub fn picture_id(&self, node: u32) -> Option<u32> {
        let item = self.tree().get(node).item?;
        Some(match self {
            Place::Folder(_) => item,
            Place::Archive(bundle) => bundle.info.items[item as usize].index,
        })
    }
}

// The tests of jobs only exist in debug builds as well.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::job::tests::tar_entry;
    use dz_engine::extract::{extract, ExtractOptions, Layout};
    use dz_engine::{Archive, OpenOptions};
    use std::fs;

    /// What is handed to other programs are the files that somebody has chosen, whatever they are called by then.
    #[test]
    fn files_are_found_where_they_are_and_not_where_they_should_be() {
        let root = std::env::temp_dir().join(format!("dz-place-{}", util::unique_id()));
        fs::create_dir_all(&root).unwrap();
        let entries = [
            tar_entry("page.txt", b'0', "", b"A"),
            tar_entry("page.txt", b'0', "", b"B"),
            tar_entry("Note.txt", b'0', "", b"C"),
            tar_entry("note.TXT", b'0', "", b"D"),
            tar_entry("Dir/x.txt", b'0', "", b"E"),
            tar_entry("dir/y.txt", b'0', "", b"F"),
            tar_entry("link.txt", b'2', "nowhere.txt", b""),
        ];
        fs::write(root.join("a.tar"), [entries.concat(), vec![0; 1024]].concat()).unwrap();
        let archive = Archive::open(&root.join("a.tar"), &OpenOptions::default()).unwrap();
        let (info, tree) = (archive.info.clone(), Tree::build(&archive.info));
        let out = root.join("out");
        let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&out) };
        let done = extract(&archive, &options, &Default::default()).unwrap();
        // In the order of the archive.
        let node = |at: u32| (0..tree.nodes.len() as u32).find(|n| tree.get(*n).item == Some(at)).unwrap();
        let find = |nodes: &[u32]| outputs(&tree, &info, &out, nodes, 0, &done.placed);
        let texts = |nodes: &[u32]| find(nodes).iter().map(|p| fs::read_to_string(p).unwrap()).collect::<String>();
        assert_eq!((texts(&[node(0), node(1)]), texts(&[node(1), node(0)])), ("AB".to_string(), "BA".to_string()));
        assert_eq!(find(&[node(0), node(1)]).iter().map(|p| p.file_name().unwrap().to_owned()).collect::<Vec<_>>(), ["page.txt", "page (2).txt"]);
        assert_eq!(texts(&[node(2), node(3)]), "CD");
        // The link leads nowhere, so there is nothing to hand over, but a reason.
        assert_eq!((find(&[node(6)]).len(), texts(&[node(6), node(0)])), (0, "A".to_string()));
        assert_eq!(done.skipped.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["link.txt"]);
        // Two folders in the archive, one on the disk.
        let folders = [tree.find("Dir").unwrap(), tree.find("dir").unwrap()];
        let found = find(&folders);
        assert_eq!((found.len(), fs::read_dir(&found[0]).unwrap().count()), (1, 2), "{found:?}");
        drop(archive);
        fs::remove_dir_all(root).unwrap();
    }

    /// Dots and backslashes in an archive make a list deeper or flatter than what comes out of it.
    #[test]
    fn nothing_outside_of_the_temporary_folder_is_handed_over() {
        let root = std::env::temp_dir().join(format!("dz-place-out-{}", util::unique_id()));
        let session = root.join("one/two/session");
        fs::create_dir_all(&session).unwrap();
        let info = |paths: &[&str]| {
            let entries: Vec<u8> = paths.iter().flat_map(|path| tar_entry("name.txt", b'0', "", path.as_bytes())).collect();
            fs::write(root.join("a.tar"), [entries, vec![0; 1024]].concat()).unwrap();
            let mut archive = Archive::open(&root.join("a.tar"), &OpenOptions::default()).unwrap();
            // Names as other formats bring them. 7-Zip has already cleaned those of a TAR archive.
            let info = Arc::get_mut(&mut archive.info).unwrap();
            info.items.iter_mut().zip(paths).for_each(|(item, path)| item.path = path.to_string());
            archive.info.clone()
        };
        let cases: [(&str, &str, &[&str]); 7] = [
            ("foo/././bar.txt", "foo", &["foo"]),
            ("foo/././bar.txt", "foo/.", &["foo/bar.txt"]),
            ("foo/../../../bar.txt", "foo", &["foo"]),
            ("../../a/bar.txt", "..", &["a"]),
            ("../../a/bar.txt", "../../a", &["a"]),
            (r"foo/x\y/bar.txt", "foo", &["foo"]),
            (r"foo/x\y/bar.txt", r"foo/x\y", &["foo/x/y"]),
        ];
        for (path, chosen, expected) in cases {
            let info = info(&[path]);
            let tree = Tree::build(&info);
            let _ = fs::remove_dir_all(&session);
            let file = names::safe_components(path).iter().fold(session.clone(), |p, part| p.join(part));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "x").unwrap();
            let placed = HashMap::from([(info.items[0].index, file.clone())]);
            let found = outputs(&tree, &info, &session, &[tree.find(chosen).unwrap()], 0, &placed);
            let expected: Vec<PathBuf> = expected.iter().map(|p| p.split('/').fold(session.clone(), |p, part| p.join(part))).collect();
            assert_eq!(found, expected, "{chosen} of {path}");
            assert!(found.iter().all(|p| p.starts_with(&session) && *p != session));
            // A place that makes no sense is not believed.
            let placed = HashMap::from([(info.items[0].index, root.join("bar.txt"))]);
            let found = outputs(&tree, &info, &session, &[tree.find(chosen).unwrap()], 0, &placed);
            assert!(found.iter().all(|p| p.starts_with(&session) && *p != session), "{found:?}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// The list is there before the password. With it, the same archive has the same list.
    #[test]
    fn a_password_does_not_make_it_another_archive() {
        use dz_engine::create::{create, CreateOptions, Kind};
        let root = std::env::temp_dir().join(format!("dz-place-locked-{}", util::unique_id()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("a.txt");
        fs::write(&source, "text".repeat(100)).unwrap();
        for (kind, name) in [(Kind::Zip, "a.zip"), (Kind::SevenZip, "a.7z")] {
            let options = CreateOptions { password: Some("1234".into()), ..CreateOptions::new(root.join(name), kind) };
            let path = create(std::slice::from_ref(&source), &options, &Default::default()).unwrap().output;
            let open = |password: Option<&str>| {
                let options = OpenOptions { password: password.map(str::to_string), ..Default::default() };
                Archive::open(&path, &options).unwrap().info.clone()
            };
            let locked = open(None);
            assert!(locked.encrypted && is_same_archive(&locked, &open(Some("1234"))), "{name}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// What was chosen in a list only means something in the archive that the list was made of.
    #[test]
    fn an_archive_that_was_replaced_is_noticed() {
        let root = std::env::temp_dir().join(format!("dz-place-same-{}", util::unique_id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("a.tar");
        let write = |names: &[&str]| {
            let entries: Vec<u8> = names.iter().flat_map(|name| tar_entry(name, b'0', "", b"x")).collect();
            // Another file, like one that was saved by some other program.
            fs::write(root.join("new"), [entries, vec![0; 1024]].concat()).unwrap();
            fs::rename(root.join("new"), &path).unwrap();
        };
        let open = || Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
        write(&["a.txt", "b.txt"]);
        let first = open();
        assert!(is_same_archive(&first, &open()) && !was_replaced(&first));
        for names in [&["b.txt", "a.txt"][..], &["a.txt"], &["c.txt", "d.txt"], &["a.txt", "b.txt"]] {
            write(names);
            assert!(!is_same_archive(&first, &open()) && was_replaced(&first), "{names:?}");
        }
        // Where files cannot be told apart, the list decides.
        let blind = |info: Arc<ArchiveInfo>| {
            let mut info = Arc::into_inner(info).unwrap();
            info.identities.fill(None);
            info
        };
        let old = blind(open());
        assert!(is_same_archive(&old, &blind(open())) && !was_replaced(&old));
        write(&["b.txt", "a.txt"]);
        assert!(!is_same_archive(&old, &blind(open())) && !was_replaced(&old));
        // Without the file, opening it says what is wrong.
        fs::remove_file(&path).unwrap();
        assert!(!was_replaced(&first));
        fs::remove_dir_all(root).unwrap();
    }
}
