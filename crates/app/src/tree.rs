//! The folders and files of an archive, or of one folder on disk, prepared for browsing.

use std::collections::HashMap;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::Path;

use dz_engine::{names, ArchiveInfo};

use crate::icons::FAMILIES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    Image,
    Archive,
    /// An archive as well, but one to be read.
    Book,
    /// To be read as well, but without anything inside: a text or a PDF file.
    Paper,
    /// To be watched.
    Video,
    /// To be heard. Whoever goes from one film to the next does not want to come across these, and the other way round.
    Audio,
    Program,
    Other,
}

pub struct Node {
    pub name: String,
    pub parent: u32,
    pub kind: Kind,
    /// Position in `ArchiveInfo::items`. Folders may only exist as part of other paths.
    /// On disk it numbers the files.
    pub item: Option<u32>,
    /// For folders the sum of everything inside, unless that is unknown.
    pub size: Option<u64>,
    pub modified: Option<u64>,
    pub encrypted: bool,
    /// Only its name is on this disk. Whoever reads anything of it has all of it downloaded.
    pub in_cloud: bool,
    /// Number of files below a folder.
    pub files: u32,
    /// Folders first, then files, each in Explorer's order.
    pub children: Vec<u32>,
    /// Position among its siblings in that order.
    pub rank: u32,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Folder
    }
}

/// What OneDrive and others give to files that are only downloaded when somebody reads them: `FILE_ATTRIBUTE_OFFLINE`,
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN` and `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`.
const IN_CLOUD: u32 = 0x1000 | 0x0004_0000 | 0x0040_0000;

/// Whether reading a file with these attributes would download it. That is up to somebody who opens it, and nothing to be
/// done in advance.
pub fn is_in_cloud(attributes: u32) -> bool {
    attributes & IN_CLOUD != 0
}

/// The folders below each folder, by their names.
type Folders = HashMap<u32, HashMap<String, u32>>;

/// Node 0 is the archive or folder itself.
pub struct Tree {
    pub nodes: Vec<Node>,
}

const IMAGES: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "webp", "bmp", "dib", "tif", "tiff", "avif", "heic", "heif", "hif", "jxl", "jxr", "wdp", "ico",
    "svg", "svgz", "psd", "psb", "tga", "dds", "exr", "hdr", "qoi", "jp2", "ppm", "pgm", "pbm", "xcf", "cr2", "cr3", "nef", "arw", "dng",
    "orf", "rw2", "raf",
];

/// Everything that can run something, or lead somewhere else, when it is opened.
const PROGRAMS: &[&str] = &[
    "exe", "com", "scr", "pif", "cpl", "msi", "msp", "mst", "msix", "msixbundle", "appx", "appxbundle", "appinstaller", "application",
    "appref-ms", "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "wsc", "sct", "hta", "py", "pyw", "msc", "reg", "inf",
    "chm", "hlp", "lnk", "url", "website", "scf", "library-ms", "search-ms", "searchconnector-ms", "settingcontent-ms", "theme", "themepack",
    "diagcab", "rdp", "xll", "vhd", "vhdx",
];

/// Not every one of them can be played by Windows, but something can be done about that.
/// `is_compressed` in the engine's `create.rs` knows the same ones, because there is no point in compressing them again.
pub const VIDEOS: [&str; 21] = [
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "wmv", "ts", "m2ts", "flv", "mpg", "mpeg", "3gp", "ogv", "mts", "vob", "asf", "rm", "rmvb", "f4v", "3g2",
];

/// Windows does not play the last three on every computer. All but `wav` are in `is_compressed` as well.
pub const AUDIOS: [&str; 9] = ["mp3", "m4a", "aac", "flac", "wav", "wma", "opus", "ape", "ogg"];

/// Files that are read here without being archives.
pub const PAPERS: [&str; 2] = ["txt", "pdf"];

pub fn kind_of(name: &str) -> Kind {
    let extension = names::extension(name);
    let is = |list: &[&str]| list.contains(&extension.as_str());
    if is(IMAGES) {
        Kind::Image
    } else if let Some(family) = FAMILIES.iter().find(|f| is(f.extensions)) {
        if family.key == "book" { Kind::Book } else { Kind::Archive }
    } else if is(&PAPERS) {
        Kind::Paper
    } else if is(&VIDEOS) {
        Kind::Video
    } else if is(&AUDIOS) {
        Kind::Audio
    } else if is(PROGRAMS) {
        Kind::Program
    } else {
        Kind::Other
    }
}

/// The same for a file whose size is known. Programmers have small ".ts" files that are no films.
/// `is_compressed` draws the line at the same size.
pub fn kind_of_file(name: &str, size: u64) -> Kind {
    match kind_of(name) {
        Kind::Video if size < 1 << 20 && names::extension(name) == "ts" => Kind::Other,
        kind => kind,
    }
}

impl Tree {
    pub fn build(info: &ArchiveInfo) -> Tree {
        let mut tree = Tree { nodes: vec![Tree::folder(String::new(), 0)] };
        let mut folders = Folders::new();
        for (position, item) in info.items.iter().enumerate() {
            let path: String = item.path.split('/').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/");
            if path.is_empty() {
                continue;
            }
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
            if item.is_dir {
                let node = tree.ensure(&mut folders, &path);
                let node = &mut tree.nodes[node as usize];
                node.item = Some(position as u32);
                node.modified = item.modified;
                continue;
            }
            let parent = tree.ensure(&mut folders, parent);
            tree.add(Node {
                name: name.to_string(),
                parent,
                kind: kind_of_file(name, item.size.unwrap_or(u64::MAX)),
                item: Some(position as u32),
                size: item.size,
                modified: item.modified,
                encrypted: item.encrypted,
                in_cloud: false,
                files: 0,
                children: Vec::new(),
                rank: 0,
            });
        }
        tree.sum_up();
        tree.sort();
        tree
    }

    /// The entries of a folder on disk, without looking into its subfolders.
    pub fn read_folder(path: &Path) -> io::Result<Tree> {
        const FOLDER: u32 = 0x10;
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        let mut tree = Tree { nodes: vec![Tree::folder(String::new(), 0)] };
        let mut files = 0;
        for entry in std::fs::read_dir(path)? {
            let Ok(entry) = entry else { continue };
            // On Windows this comes with the listing, without looking at the file itself.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.file_attributes() & HIDDEN_OR_SYSTEM != 0 {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let modified = Some(meta.last_write_time());
            if meta.file_attributes() & FOLDER != 0 {
                tree.add(Node { modified, size: None, ..Tree::folder(name, 0) });
            } else {
                let (kind, in_cloud) = (kind_of_file(&name, meta.len()), is_in_cloud(meta.file_attributes()));
                tree.add(Node { kind, item: Some(files), modified, size: Some(meta.len()), in_cloud, ..Tree::folder(name, 0) });
                files += 1;
            }
        }
        tree.sum_up();
        tree.sort();
        Ok(tree)
    }

    fn folder(name: String, parent: u32) -> Node {
        Node {
            name,
            parent,
            kind: Kind::Folder,
            item: None,
            size: Some(0),
            modified: None,
            encrypted: false,
            in_cloud: false,
            files: 0,
            children: Vec::new(),
            rank: 0,
        }
    }

    fn add(&mut self, node: Node) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes[node.parent as usize].children.push(id);
        self.nodes.push(node);
        id
    }

    /// Finds a folder by its path and creates it with its parents when it is new. An archive can nest them deeper than
    /// the stack would last for.
    fn ensure(&mut self, folders: &mut Folders, path: &str) -> u32 {
        path.split('/').filter(|p| !p.is_empty()).fold(0, |parent, name| {
            if let Some(id) = folders.get(&parent).and_then(|names| names.get(name)) {
                return *id;
            }
            let id = self.add(Tree::folder(name.to_string(), parent));
            folders.entry(parent).or_default().insert(name.to_string(), id);
            id
        })
    }

    fn sum_up(&mut self) {
        // Parents are always created before their children.
        for i in (1..self.nodes.len()).rev() {
            let node = &self.nodes[i];
            let (size, files, parent) = (node.size.unwrap_or(0), if node.is_dir() { node.files } else { 1 }, node.parent as usize);
            let parent = &mut self.nodes[parent];
            parent.size = Some(parent.size.unwrap_or(0).saturating_add(size));
            parent.files += files;
        }
    }

    fn sort(&mut self) {
        for i in 0..self.nodes.len() {
            let mut children = std::mem::take(&mut self.nodes[i].children);
            children.sort_by_cached_key(|c| (!self.get(*c).is_dir(), names::sort_key(&self.get(*c).name)));
            for (rank, child) in children.iter().enumerate() {
                self.nodes[*child as usize].rank = rank as u32;
            }
            self.nodes[i].children = children;
        }
    }

    pub fn get(&self, id: u32) -> &Node {
        &self.nodes[id as usize]
    }

    /// Same entries with the same sizes and dates, and none of them has been downloaded in the meantime.
    pub fn is_like(&self, other: &Tree) -> bool {
        let about = |node: &Node| (node.size, node.modified, node.kind, node.parent, node.in_cloud);
        let same = |a: &Node, b: &Node| a.name == b.name && about(a) == about(b);
        self.nodes.len() == other.nodes.len() && self.nodes.iter().zip(&other.nodes).all(|(a, b)| same(a, b))
    }

    /// Deepest folder on this path that exists.
    pub fn nearest(&self, path: &str) -> u32 {
        let mut path = path;
        loop {
            match (self.find(path), path.rsplit_once('/')) {
                (Some(folder), _) => return folder,
                (None, Some((parent, _))) => path = parent,
                (None, None) => return 0,
            }
        }
    }

    /// "photos/2024", empty for the archive itself.
    pub fn path(&self, mut id: u32) -> String {
        let mut parts = Vec::new();
        while id != 0 {
            let node = self.get(id);
            parts.push(node.name.as_str());
            id = node.parent;
        }
        parts.reverse();
        parts.join("/")
    }

    pub fn find(&self, path: &str) -> Option<u32> {
        path.split('/').filter(|p| !p.is_empty()).try_fold(0, |at, part| {
            self.get(at).children.iter().copied().find(|c| self.get(*c).is_dir() && self.get(*c).name == part)
        })
    }

    /// The node and everything below it, parents first.
    pub fn with_descendants(&self, id: u32) -> Vec<u32> {
        let mut all = vec![id];
        let mut at = 0;
        while at < all.len() {
            all.extend(&self.get(all[at]).children);
            at += 1;
        }
        all
    }

    /// All images in the order someone would page through them: folder by folder.
    pub fn images_below(&self, id: u32) -> Vec<u32> {
        self.below(id, |node| node.kind == Kind::Image)
    }

    /// All films in the order someone would watch them.
    pub fn videos_below(&self, id: u32) -> Vec<u32> {
        self.below(id, |node| node.kind == Kind::Video)
    }

    /// The same for music.
    pub fn songs_below(&self, id: u32) -> Vec<u32> {
        self.below(id, |node| node.kind == Kind::Audio)
    }

    /// Whatever is wanted below a folder, folder by folder.
    fn below(&self, id: u32, is_wanted: impl Fn(&Node) -> bool) -> Vec<u32> {
        let mut found = Vec::new();
        let mut stack = vec![id];
        while let Some(folder) = stack.pop() {
            let children = &self.get(folder).children;
            found.extend(children.iter().copied().filter(|c| is_wanted(self.get(*c))));
            stack.extend(children.iter().rev().copied().filter(|c| self.get(*c).is_dir()));
        }
        found
    }

    /// First picture inside of a folder, as its cover.
    pub fn cover(&self, folder: u32) -> Option<u32> {
        self.first(folder, Kind::Image)
    }

    /// The first one of these below a folder, without looking for all of them. It is the one that comes first when all of them
    /// are played.
    pub fn first(&self, folder: u32, kind: Kind) -> Option<u32> {
        let mut stack = vec![folder];
        while let Some(folder) = stack.pop() {
            let children = &self.get(folder).children;
            if let Some(found) = children.iter().find(|c| self.get(**c).kind == kind) {
                return Some(*found);
            }
            stack.extend(children.iter().rev().filter(|c| self.get(**c).is_dir()));
        }
        None
    }

    /// Everything below a folder whose name matches, folder by folder.
    pub fn search(&self, id: u32, matcher: &Matcher) -> Vec<u32> {
        self.below(id, |node| matcher.matches(&node.name))
    }

    /// Deepest folder that contains all of these entries.
    pub fn common_folder(&self, nodes: &[u32]) -> u32 {
        let way = |mut id: u32| {
            let mut way = vec![id];
            while id != 0 {
                id = self.get(id).parent;
                way.push(id);
            }
            way.reverse();
            way
        };
        let mut parents = nodes.iter().map(|n| self.get(*n).parent);
        let Some(first) = parents.next() else { return 0 };
        let mut common = way(first);
        let mut last = first;
        for parent in parents.filter(|p| std::mem::replace(&mut last, *p) != *p) {
            let same = common.iter().zip(way(parent)).take_while(|(a, b)| **a == *b).count();
            common.truncate(same);
        }
        common.last().copied().unwrap_or(0)
    }

    /// Positions in `ArchiveInfo::items` of some nodes and everything below them.
    pub fn items(&self, nodes: &[u32]) -> Vec<u32> {
        nodes.iter().flat_map(|n| self.with_descendants(*n)).filter_map(|n| self.get(n).item).collect()
    }
}

/// Case-insensitive search that also finds "도봉산" by its first consonants "ㄷㅂㅅ".
pub struct Matcher {
    query: String,
    initials: bool,
}

impl Matcher {
    pub fn new(query: &str) -> Matcher {
        let query = comparable(query.trim());
        let initials = !query.is_empty() && query.chars().all(|c| INITIALS.contains(&c) || c == ' ');
        Matcher { query, initials }
    }

    pub fn is_empty(&self) -> bool {
        self.query.is_empty()
    }

    pub fn matches(&self, name: &str) -> bool {
        let name = comparable(name);
        name.contains(&self.query) || self.initials && name.chars().map(initial).collect::<String>().contains(&self.query)
    }
}

/// Without what does not matter to anybody who looks for a name: which letters are capitals, and that a Mac has taken the
/// syllables apart.
fn comparable(text: &str) -> String {
    names::compose_hangul(text.to_lowercase())
}

const INITIALS: [char; 19] = ['ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ'];

fn initial(c: char) -> char {
    match c {
        '가'..='힣' => INITIALS[(c as usize - '가' as usize) / 588],
        other => other,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use dz_engine::create::{create, CreateOptions, Kind as Format};
    use dz_engine::{Archive, OpenOptions};

    #[test]
    fn folders_come_first_and_sizes_add_up() {
        let root = std::env::temp_dir().join(format!("dz-tree-{}", dz_engine::util::unique_id()));
        let source = root.join("사진");
        std::fs::create_dir_all(source.join("여름/바다")).unwrap();
        for (name, size) in [("10.jpg", 10), ("2.jpg", 2), ("여름/a.txt", 5), ("여름/바다/b.PNG", 7)] {
            std::fs::write(source.join(name), vec![1u8; size]).unwrap();
        }
        let zip = root.join("t.zip");
        create(&[source], &CreateOptions::new(zip.clone(), Format::Zip), &Default::default()).unwrap();
        let archive = Archive::open(&zip, &OpenOptions::default()).unwrap();
        let tree = Tree::build(&archive.info);

        let photos = tree.find("사진").unwrap();
        let names: Vec<_> = tree.get(photos).children.iter().map(|c| tree.get(*c).name.as_str()).collect();
        assert_eq!(names, ["여름", "2.jpg", "10.jpg"]);
        assert_eq!((tree.get(photos).size, tree.get(photos).files), (Some(24), 4));
        let summer = tree.find("사진/여름").unwrap();
        assert_eq!((tree.get(summer).size, tree.get(summer).files), (Some(12), 2));
        let images: Vec<_> = tree.images_below(0).iter().map(|i| tree.path(*i)).collect();
        assert_eq!(images, ["사진/2.jpg", "사진/10.jpg", "사진/여름/바다/b.PNG"]);
        assert_eq!(tree.with_descendants(photos).len(), 7);
        assert!(tree.find("사진/겨울").is_none());
        drop(archive);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_is_only_in_the_cloud_can_be_told_from_the_listing() {
        use windows::Win32::Storage::FileSystem::*;
        for attribute in [FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS] {
            assert!(is_in_cloud(attribute.0) && is_in_cloud((attribute | FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_REPARSE_POINT).0), "{attribute:?}");
        }
        // Those that OneDrive has already brought here, or always keeps here, are files like all others.
        let here = [FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_SPARSE_FILE];
        assert!(here.iter().all(|attributes| !is_in_cloud(attributes.0)));

        let dir = crate::stream::tests::Folder::new("cloud-tree");
        std::fs::create_dir(dir.0.join("c")).unwrap();
        let files = ["a.jpg", "b.jpg"].map(|name| dir.write(name, "x"));
        let look = || Tree::read_folder(&dir.0).unwrap();
        let in_cloud = |tree: &Tree| tree.nodes.iter().filter(|n| n.in_cloud).map(|n| n.name.clone()).collect::<Vec<_>>();
        let before = look();
        assert!(in_cloud(&before).is_empty() && before.is_like(&look()));
        put_in_cloud(&files[1]);
        let after = look();
        assert_eq!((in_cloud(&after), after.nodes.len()), (vec!["b.jpg".to_string()], before.nodes.len()));
        assert!(!before.is_like(&after));
    }

    /// Whether a file still looks like one that nobody has read.
    pub fn is_away(path: &Path) -> bool {
        is_in_cloud(path.metadata().unwrap().file_attributes())
    }

    /// What OneDrive does to a file as soon as somebody reads it.
    pub fn arrive(path: &Path) {
        use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_NORMAL};
        if is_away(path) {
            unsafe { SetFileAttributesW(&windows::core::HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_NORMAL) }.unwrap();
        }
    }

    /// Makes a file look like one that is still to be downloaded. It can be read all the same.
    pub fn put_in_cloud(path: &Path) {
        use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_OFFLINE};
        unsafe { SetFileAttributesW(&windows::core::HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_OFFLINE) }.unwrap();
    }

    /// A tree of files with these paths and sizes, as an archive may list them.
    fn tree_of(files: &[(&str, u64)]) -> Tree {
        let mut tree = Tree { nodes: vec![Tree::folder(String::new(), 0)] };
        let mut folders = Folders::new();
        for (path, size) in files {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            let parent = tree.ensure(&mut folders, parent);
            tree.add(Node { kind: kind_of(name), size: Some(*size), ..Tree::folder(name.to_string(), parent) });
        }
        tree.sum_up();
        tree.sort();
        tree
    }

    #[test]
    fn folders_can_be_nested_very_deeply() {
        let deep = "a/".repeat(5000);
        // Less room than the program itself has.
        let work = move || {
            let tree = tree_of(&[(&format!("{deep}1.jpg"), 1), (&format!("{deep}b/2.jpg"), 2), ("a/a/3.jpg", 4)]);
            assert_eq!(tree.nodes.len(), 1 + 5000 + 1 + 3);
            assert_eq!((tree.get(0).size, tree.get(0).files), (Some(7), 3));
            assert_eq!(tree.path(tree.find(&deep).unwrap()), deep.trim_end_matches('/'));
            assert_eq!(tree.images_below(0).len(), 3);
        };
        std::thread::Builder::new().stack_size(256 << 10).spawn(work).unwrap().join().unwrap();
    }

    #[test]
    fn the_first_film_of_a_folder_is_the_one_that_comes_first() {
        let tree = tree_of(&[("b/2.mp4", 1), ("b/10.mp4", 1), ("b/a/1.mkv", 1), ("b/1.mp3", 1), ("a/x/c.avi", 1), ("a/1.jpg", 1), ("c/1.txt", 1)]);
        for folder in ["", "a", "b", "b/a", "c"] {
            let folder = tree.find(folder).unwrap();
            assert_eq!(tree.first(folder, Kind::Video), tree.videos_below(folder).first().copied());
            assert_eq!(tree.first(folder, Kind::Audio), tree.songs_below(folder).first().copied());
        }
        let first = |folder: &str| tree.first(tree.find(folder).unwrap(), Kind::Video).map(|film| tree.path(film));
        assert_eq!((first("b").as_deref(), first("a").as_deref(), first("c")), (Some("b/2.mp4"), Some("a/x/c.avi"), None));
    }

    #[test]
    fn absurd_sizes_do_not_start_over() {
        let tree = tree_of(&[("a/1.bin", u64::MAX), ("a/2.bin", u64::MAX), ("3.bin", 5)]);
        assert_eq!((tree.get(0).size, tree.get(0).files), (Some(u64::MAX), 3));
        let content = crate::content::Content::new(std::sync::Arc::new(tree), 0);
        assert_eq!(content.all.bytes, u64::MAX);
    }

    #[test]
    fn programs_are_told_from_documents() {
        for name in ["setup.EXE", "a.url", "b.pdf.lnk", "c.wsf", "d.application", "e.settingcontent-ms"] {
            assert_eq!(kind_of(name), Kind::Program, "{name}");
        }
        for name in ["a.log", "c.docx", "d.mid", "e.m3u", "url", "ts"] {
            assert_eq!(kind_of(name), Kind::Other, "{name}");
        }
        assert_eq!((kind_of("a.jpg"), kind_of("b.CBZ"), kind_of("c.Epub")), (Kind::Image, Kind::Archive, Kind::Book));
        assert_eq!((kind_of("a.TXT"), kind_of("b.exe.pdf"), kind_of("c.txt.exe")), (Kind::Paper, Kind::Paper, Kind::Program));
        assert_eq!((kind_of("a.mp4"), kind_of("도봉산.MKV"), kind_of("c.mp4.exe")), (Kind::Video, Kind::Video, Kind::Program));
        assert!(VIDEOS.iter().all(|e| kind_of(&format!("a.{e}")) == Kind::Video));
        assert_eq!((kind_of_file("main.TS", (1 << 20) - 1), kind_of_file("film.ts", 1 << 20), kind_of_file("a.m2ts", 1)), (Kind::Other, Kind::Video, Kind::Video));
        assert_eq!((kind_of("a.mp3"), kind_of("도봉산.FLAC"), kind_of("c.mp3.exe")), (Kind::Audio, Kind::Audio, Kind::Program));
        assert!(AUDIOS.iter().all(|e| kind_of(&format!("a.{e}")) == Kind::Audio && !VIDEOS.contains(e)));
        // Whatever Windows opens with this program has to be known here.
        assert!(crate::setup::PICTURES.iter().all(|e| kind_of(&format!("a.{e}")) == Kind::Image));
    }

    /// What was packed once does not get any smaller. The engine has a list of its own, and knows nothing about this one.
    #[test]
    fn the_engine_knows_the_same_films_and_songs() {
        let source = include_str!("../../engine/src/create.rs");
        let own = source.split("fn is_compressed(").nth(1).unwrap().split("\n}").next().unwrap();
        for extension in VIDEOS.iter().chain(&AUDIOS) {
            // Nobody has packed what is in these.
            assert_eq!(own.contains(&format!("\"{extension}\"")), *extension != "wav", "{extension}");
        }
    }

    #[test]
    fn films_and_music_are_not_mixed() {
        let tree = tree_of(&[("a/1.mp3", 1), ("a/2.mp4", 1), ("a/3.flac", 1), ("a/4.mkv", 1), ("b/5.opus", 1)]);
        let names = |nodes: Vec<u32>| nodes.into_iter().map(|n| tree.path(n)).collect::<Vec<_>>();
        assert_eq!(names(tree.videos_below(0)), ["a/2.mp4", "a/4.mkv"]);
        assert_eq!(names(tree.songs_below(0)), ["a/1.mp3", "a/3.flac", "b/5.opus"]);
    }

    #[test]
    fn searching_by_first_consonants() {
        assert!(Matcher::new("ㄷㅂㅅ").matches("2024 도봉산 등산.jpg"));
        assert!(Matcher::new("도봉").matches("도봉산.JPG"));
        assert!(Matcher::new("jpg").matches("도봉산.JPG"));
        assert!(!Matcher::new("ㄱㄴ").matches("도봉산.jpg"));
    }

    #[test]
    fn names_from_a_mac_are_found_as_well() {
        // "도봉산 등산.JPG", "값.txt" and "도봉" the way a Mac writes them.
        let mountain = "\u{1103}\u{1169}\u{1107}\u{1169}\u{11BC}\u{1109}\u{1161}\u{11AB} \u{1103}\u{1173}\u{11BC}\u{1109}\u{1161}\u{11AB}.JPG";
        let price = "\u{1100}\u{1161}\u{11B9}.txt";
        let pasted = "\u{1103}\u{1169}\u{1107}\u{1169}\u{11BC}";
        for query in ["도봉", "봉산 등", "산.jpg", "ㄷㅂㅅ", "ㅅ ㄷㅅ", pasted] {
            assert!(Matcher::new(query).matches(mountain) && !Matcher::new(query).matches(price), "{query}");
            assert!(Matcher::new(query).matches("도봉산 등산.jpg"), "{query}");
        }
        assert!(Matcher::new("값").matches(price) && Matcher::new("ㄱ").matches(price) && !Matcher::new("가").matches(price));
        assert!(!Matcher::new("도보").matches(mountain) && !Matcher::new("ㄷㅅㅂ").matches(mountain));

        // The list still shows them as they are in the archive.
        let tree = tree_of(&[(mountain, 1), ("b/도봉산.txt", 1), (price, 1)]);
        let found: Vec<&str> = tree.search(0, &Matcher::new("도봉")).into_iter().map(|id| tree.get(id).name.as_str()).collect();
        assert_eq!(found, [mountain, "도봉산.txt"]);
    }
}