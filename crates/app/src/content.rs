//! What a listing shows: one folder of a tree, its order, search results and the selection.

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use dz_engine::util::format_size;
use dz_engine::{names, ArchiveInfo, Item};

use crate::tree::{Kind, Matcher, Tree};

/// The settings know them by their numbers, so a new one has to go to the end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Column {
    Name,
    Size,
    Packed,
    Ratio,
    Modified,
    Method,
    Crc,
}

impl Column {
    /// In the order of their numbers, which is also that in the list.
    pub const ALL: [Column; 7] = [Column::Name, Column::Size, Column::Packed, Column::Ratio, Column::Modified, Column::Method, Column::Crc];

    /// Large and new things come first, words start at A.
    fn starts_descending(self) -> bool {
        !matches!(self, Column::Name | Column::Method)
    }

    /// Only the classic design has a heading for it.
    pub fn is_extra(self) -> bool {
        matches!(self, Column::Packed | Column::Ratio | Column::Method | Column::Crc)
    }
}

/// How much is left of a file after compressing it. It is compared as it is, and only rounded to be shown.
#[derive(Clone, Copy, Debug)]
pub struct Ratio {
    packed: u64,
    /// Never 0.
    size: u64,
}

impl Ratio {
    pub fn of(packed: u64, size: u64) -> Option<Ratio> {
        (size > 0).then_some(Ratio { packed, size })
    }

    /// Can be more than 100.
    pub fn percent(self) -> u128 {
        (self.packed as u128 * 100 + self.size as u128 / 2) / self.size as u128
    }
}

impl Ord for Ratio {
    fn cmp(&self, other: &Ratio) -> Ordering {
        (self.packed as u128 * other.size as u128).cmp(&(other.packed as u128 * self.size as u128))
    }
}

impl PartialOrd for Ratio {
    fn partial_cmp(&self, other: &Ratio) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Ratio {
    fn eq(&self, other: &Ratio) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Ratio {}

/// What an archive says about its files beyond what is in the tree.
struct Details {
    info: Arc<ArchiveInfo>,
    /// Blocks with several files in them. Nobody has to look for them until somebody asks how large something is in there.
    shared: OnceCell<HashSet<u32>>,
}

impl Details {
    /// Nothing about folders, even if the archive has something to say.
    fn item(&self, tree: &Tree, node: u32) -> Option<&Item> {
        let node = tree.get(node);
        self.info.items.get(node.item? as usize).filter(|item| !node.is_dir() && !item.is_dir)
    }

    /// 7-Zip gives the size of a whole block to the first file in it, and none to the others. That says nothing about any of
    /// them. In a solid archive the same goes for files of which nobody knows the block. TAR does not compress anything by itself, and only
    /// gives how much room its blocks take.
    fn packed(&self, item: &Item) -> Option<u64> {
        if self.info.handler_name() == "tar" {
            return None;
        }
        let is_shared = match item.block {
            Some(block) => self.shared.get_or_init(|| shared_blocks(&self.info.items)).contains(&block),
            None => self.info.solid,
        };
        item.packed.filter(|_| !is_shared)
    }
}

fn shared_blocks(items: &[Item]) -> HashSet<u32> {
    let mut seen = HashSet::new();
    items.iter().filter(|item| !item.is_dir).filter_map(|item| item.block).filter(|block| !seen.insert(*block)).collect()
}

/// Sums over some entries, including everything inside of folders.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Totals {
    pub entries: usize,
    pub folders: usize,
    pub files: u64,
    pub bytes: u64,
    /// Pictures and archives among the entries themselves.
    pub pictures: usize,
    pub archives: usize,
    pub books: usize,
    pub videos: usize,
    pub songs: usize,
}

impl Totals {
    fn of(tree: &Tree, nodes: &[u32]) -> Totals {
        nodes.iter().fold(Totals::default(), |mut sum, id| {
            let node = tree.get(*id);
            sum.entries += 1;
            sum.bytes = sum.bytes.saturating_add(node.size.unwrap_or(0));
            if node.is_dir() {
                sum.folders += 1;
                sum.files += node.files as u64;
            } else {
                sum.files += 1;
                sum.pictures += (node.kind == Kind::Image) as usize;
                sum.archives += (node.kind == Kind::Archive) as usize;
                sum.books += matches!(node.kind, Kind::Book | Kind::Paper) as usize;
                sum.videos += (node.kind == Kind::Video) as usize;
                sum.songs += (node.kind == Kind::Audio) as usize;
            }
            sum
        })
    }

    /// Better shown as pictures than as a list.
    pub fn is_album(&self) -> bool {
        self.pictures >= 3 && self.pictures * 2 > self.entries
    }
}

pub struct Content {
    pub tree: Arc<Tree>,
    /// Belongs to the tree. Folders on disk have none.
    details: Option<Details>,
    pub folder: u32,
    /// Shown entries from top to bottom.
    pub rows: Vec<u32>,
    pub all: Totals,
    selected: HashSet<u32>,
    /// The selected entries from top to bottom.
    pub chosen: Vec<u32>,
    pub picked: Totals,
    /// Row that the keyboard is at.
    pub cursor: Option<usize>,
    anchor: usize,
    pub column: Column,
    pub descending: bool,
    query: String,
    /// Another one whenever the rows or the selection may be others.
    pub version: u64,
}

impl Content {
    pub fn new(tree: Arc<Tree>, folder: u32) -> Content {
        let mut content = Content {
            tree,
            details: None,
            folder,
            rows: Vec::new(),
            all: Totals::default(),
            selected: HashSet::new(),
            chosen: Vec::new(),
            picked: Totals::default(),
            cursor: None,
            anchor: 0,
            column: Column::Name,
            descending: false,
            query: String::new(),
            version: 0,
        };
        content.refresh();
        content
    }

    /// The archive that the tree was made of. As long as the names decide about the order, it makes no difference to that.
    pub fn with_info(mut self, info: Option<Arc<ArchiveInfo>>) -> Content {
        self.set_info(info);
        self
    }

    fn set_info(&mut self, info: Option<Arc<ArchiveInfo>>) {
        self.details = info.map(|info| Details { info, shared: OnceCell::new() });
    }

    /// Shows another folder of the same tree.
    pub fn enter(&mut self, folder: u32) {
        self.folder = folder;
        self.query.clear();
        self.clear();
        self.refresh();
    }

    pub fn search(&mut self, query: &str) {
        if query.trim() == self.query {
            return;
        }
        self.query = query.trim().to_string();
        self.clear();
        self.refresh();
        // Enter opens the first hit. It is not selected, or "extract" would mean only this one.
        self.cursor = (self.is_searching() && !self.rows.is_empty()).then_some(0);
    }

    pub fn is_searching(&self) -> bool {
        !self.query.is_empty()
    }

    /// Continues with a newer version of the same listing. Order, search and selection stay as they are.
    pub fn renew(&mut self, tree: Arc<Tree>, info: Option<Arc<ArchiveInfo>>, folder: u32) {
        let old = std::mem::replace(&mut self.tree, tree);
        self.set_info(info);
        let selected: HashSet<String> = self.chosen.iter().map(|n| old.path(*n)).collect();
        let cursor = self.cursor.and_then(|c| self.rows.get(c)).map(|n| old.path(*n));
        self.folder = folder;
        self.refresh();
        self.selected.clear();
        self.cursor = None;
        if !selected.is_empty() || cursor.is_some() {
            for (i, row) in self.rows.iter().enumerate() {
                let path = self.tree.path(*row);
                if cursor.as_ref() == Some(&path) {
                    self.cursor = Some(i);
                }
                if selected.contains(&path) {
                    self.selected.insert(*row);
                }
            }
        }
        self.anchor = self.cursor.unwrap_or(0);
        self.touched();
    }

    /// Clicking a column header.
    pub fn sort_by(&mut self, column: Column) {
        if self.column == column {
            self.descending = !self.descending;
        } else {
            self.column = column;
            self.descending = column.starts_descending();
        }
        let at = self.cursor.and_then(|c| self.rows.get(c).copied());
        self.refresh();
        self.cursor = at.and_then(|node| self.position(node));
        self.anchor = self.cursor.unwrap_or(0);
        self.touched();
    }

    /// For the default design, which could not show what the list is sorted by otherwise.
    pub fn drop_extra_order(&mut self) {
        if self.column.is_extra() {
            self.sort_by(Column::Name);
        }
    }

    // ---- what the archive says about a file ----

    fn item(&self, node: u32) -> Option<&Item> {
        self.details.as_ref()?.item(&self.tree, node)
    }

    /// Nothing for files that were compressed together with others.
    pub fn packed(&self, node: u32) -> Option<u64> {
        self.details.as_ref()?.packed(self.item(node)?)
    }

    pub fn ratio(&self, node: u32) -> Option<Ratio> {
        Ratio::of(self.packed(node)?, self.item(node)?.size?)
    }

    pub fn method(&self, node: u32) -> Option<&str> {
        self.item(node).map(|item| &*item.method).filter(|method| !method.is_empty())
    }

    pub fn crc(&self, node: u32) -> Option<u32> {
        self.item(node)?.crc
    }

    /// One of the extra columns as it is shown. Empty if there is nothing to say.
    pub fn detail(&self, node: u32, column: Column) -> String {
        let text = match column {
            Column::Packed => self.packed(node).map(format_size),
            Column::Ratio => self.ratio(node).map(|ratio| format!("{}%", ratio.percent())),
            Column::Method => self.method(node).map(str::to_string),
            Column::Crc => self.crc(node).map(|crc| format!("{crc:08X}")),
            Column::Name | Column::Size | Column::Modified => None,
        };
        text.unwrap_or_default()
    }

    fn refresh(&mut self) {
        let matcher = Matcher::new(&self.query);
        let tree = &self.tree;
        let mut rows = if matcher.is_empty() { tree.get(self.folder).children.clone() } else { tree.search(self.folder, &matcher) };
        if !matcher.is_empty() {
            // They were found folder by folder.
            rows.sort_by_cached_key(|id| names::sort_key(&tree.get(*id).name));
        }
        let descending = self.descending;
        match self.column {
            Column::Name => {
                if descending {
                    rows.reverse();
                }
                let (folders, files): (Vec<u32>, Vec<u32>) = rows.iter().partition(|id| tree.get(**id).is_dir());
                rows = [folders, files].concat();
            }
            Column::Size => arrange(tree, &mut rows, descending, |id| tree.get(id).size),
            Column::Packed => arrange(tree, &mut rows, descending, |id| self.packed(id)),
            Column::Ratio => arrange(tree, &mut rows, descending, |id| self.ratio(id)),
            Column::Modified => arrange(tree, &mut rows, descending, |id| tree.get(id).modified),
            Column::Method => arrange(tree, &mut rows, descending, |id| self.method(id)),
            Column::Crc => arrange(tree, &mut rows, descending, |id| self.crc(id).map(u64::from)),
        }
        self.all = Totals::of(tree, &rows);
        self.rows = rows;
        self.version += 1;
    }

    pub fn position(&self, node: u32) -> Option<usize> {
        self.rows.iter().position(|r| *r == node)
    }

    // ---- selection ----

    fn touched(&mut self) {
        let selected = &self.selected;
        self.chosen = if selected.is_empty() { Vec::new() } else { self.rows.iter().copied().filter(|r| selected.contains(r)).collect() };
        self.picked = Totals::of(&self.tree, &self.chosen);
        self.version += 1;
    }

    pub fn is_selected(&self, node: u32) -> bool {
        self.selected.contains(&node)
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = 0;
        self.touched();
    }

    pub fn select_all(&mut self) {
        self.selected = self.rows.iter().copied().collect();
        self.touched();
    }

    pub fn select(&mut self, nodes: &[u32]) {
        self.selected = nodes.iter().copied().collect();
        self.touched();
        self.cursor = self.chosen.first().and_then(|n| self.position(*n));
        self.anchor = self.cursor.unwrap_or(0);
    }

    /// Finds entries again after the list was read anew.
    pub fn select_names(&mut self, names: &[String]) {
        let nodes: Vec<u32> = self.rows.iter().copied().filter(|r| names.contains(&self.tree.get(*r).name)).collect();
        self.select(&nodes);
    }

    /// Goes to a row, as with the arrow keys.
    pub fn move_to(&mut self, position: usize, extend: bool) {
        let Some(last) = self.rows.len().checked_sub(1) else { return };
        let position = position.min(last);
        if extend {
            let from = self.anchor.min(last);
            self.selected = self.rows[from.min(position)..=from.max(position)].iter().copied().collect();
        } else {
            self.anchor = position;
            self.selected = HashSet::from([self.rows[position]]);
        }
        self.cursor = Some(position);
        self.touched();
    }

    /// The mouse button went down. An existing selection of several stays, because it may be about to be dragged.
    pub fn press(&mut self, position: usize, ctrl: bool, shift: bool) {
        let node = self.rows[position];
        if shift {
            self.move_to(position, true);
        } else if ctrl {
            if !self.selected.remove(&node) {
                self.selected.insert(node);
            }
            self.anchor = position;
            self.cursor = Some(position);
            self.touched();
        } else if self.selected.contains(&node) {
            self.anchor = position;
            self.cursor = Some(position);
        } else {
            self.move_to(position, false);
        }
    }

    /// The mouse button went up without any dragging.
    pub fn release(&mut self, position: usize, ctrl: bool, shift: bool) {
        if !ctrl && !shift && self.chosen.len() > 1 {
            self.move_to(position, false);
        }
    }

    /// Deepest folder that contains everything that is chosen.
    pub fn common_folder(&self) -> u32 {
        if self.chosen.is_empty() { self.folder } else { self.tree.common_folder(&self.chosen) }
    }
}

/// Puts rows in order that are in that of their names. Folders stay on top, and what has no value goes to the end in any case.
/// The sort is stable, so equal entries keep the order of their names.
fn arrange<T: Ord>(tree: &Tree, rows: &mut [u32], descending: bool, value: impl Fn(u32) -> Option<T>) {
    let mut keyed: Vec<_> = rows.iter().map(|id| (!tree.get(*id).is_dir(), value(*id), *id)).collect();
    sort_keyed(&mut keyed, descending);
    rows.iter_mut().zip(keyed).for_each(|(row, (.., id))| *row = id);
}

/// Separate from [`arrange`] so columns with the same key type share one copy of the sort code.
#[inline(never)]
fn sort_keyed<T: Ord>(keyed: &mut [(bool, Option<T>, u32)], descending: bool) {
    keyed.sort_by(|(a_is_file, a, _), (b_is_file, b, _)| {
        a_is_file.cmp(b_is_file).then_with(|| match (a, b) {
            (Some(a), Some(b)) if descending => b.cmp(a),
            (Some(a), Some(b)) => a.cmp(b),
            _ => a.is_none().cmp(&b.is_none()),
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use dz_engine::create::{create, CreateOptions, Kind as Format};
    use dz_engine::{Archive, OpenOptions};

    fn names(content: &Content, nodes: &[u32]) -> Vec<String> {
        nodes.iter().map(|n| content.tree.get(*n).name.clone()).collect()
    }

    fn sample() -> Content {
        let root = std::env::temp_dir().join(format!("dz-content-{}", dz_engine::util::unique_id()));
        for (name, size) in [("b/2.jpg", 20), ("b/10.jpg", 30), ("b/deep/2.txt", 1), ("a/x.jpg", 5), ("1.txt", 900), ("z.jpg", 40)] {
            let file = root.join("files").join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, vec![0u8; size]).unwrap();
        }
        let sources: Vec<_> = std::fs::read_dir(root.join("files")).unwrap().map(|e| e.unwrap().path()).collect();
        let zip = root.join("t.zip");
        create(&sources, &CreateOptions::new(zip.clone(), Format::Zip), &Default::default()).unwrap();
        let tree = Tree::build(&Archive::open(&zip, &OpenOptions::default()).unwrap().info);
        // The same folder read from the disk.
        let disk = Tree::read_folder(&root.join("files")).unwrap();
        let on_disk = Content::new(Arc::new(disk), 0);
        assert_eq!(names(&on_disk, &on_disk.rows), ["a", "b", "1.txt", "z.jpg"]);
        assert_eq!((on_disk.all.files, on_disk.all.bytes, on_disk.tree.get(on_disk.rows[0]).size), (2, 940, None));
        std::fs::remove_dir_all(root).unwrap();
        Content::new(Arc::new(tree), 0)
    }

    #[test]
    fn sorting_keeps_folders_on_top() {
        let mut c = sample();
        assert_eq!(names(&c, &c.rows), ["a", "b", "1.txt", "z.jpg"]);
        assert_eq!((c.all.folders, c.all.files, c.all.bytes, c.all.pictures), (2, 6, 996, 1));
        c.sort_by(Column::Name);
        assert_eq!(names(&c, &c.rows), ["b", "a", "z.jpg", "1.txt"]);
        c.sort_by(Column::Size);
        assert_eq!(names(&c, &c.rows), ["b", "a", "1.txt", "z.jpg"]);
        c.sort_by(Column::Size);
        assert_eq!(names(&c, &c.rows), ["a", "b", "z.jpg", "1.txt"]);
    }

    #[test]
    fn selecting_like_in_explorer() {
        let mut c = sample();
        c.press(1, false, false);
        assert_eq!(names(&c, &c.chosen), ["b"]);
        c.press(3, false, true);
        assert_eq!(names(&c, &c.chosen), ["b", "1.txt", "z.jpg"]);
        assert_eq!((c.picked.entries, c.picked.bytes), (3, 991));
        // Pressing on the selection keeps it for dragging; letting go reduces it.
        c.press(2, false, false);
        assert_eq!(c.chosen.len(), 3);
        c.release(2, false, false);
        assert_eq!(names(&c, &c.chosen), ["1.txt"]);
        c.press(0, true, false);
        assert_eq!(names(&c, &c.chosen), ["a", "1.txt"]);
        c.press(0, true, false);
        assert_eq!(names(&c, &c.chosen), ["1.txt"]);
        // The selection survives sorting.
        c.sort_by(Column::Size);
        assert_eq!(names(&c, &c.chosen), ["1.txt"]);
        assert_eq!(names(&c, &[c.rows[c.cursor.unwrap()]]), ["a"]);
    }

    #[test]
    fn searching_looks_into_subfolders() {
        let mut c = sample();
        c.search("2");
        assert_eq!(names(&c, &c.rows), ["2.jpg", "2.txt"]);
        assert_eq!((c.cursor, c.chosen.len()), (Some(0), 0));
        c.select_all();
        assert_eq!(c.tree.path(c.common_folder()), "b");
        c.search("jpg");
        c.select_all();
        assert_eq!((c.chosen.len(), c.common_folder()), (4, 0));
        assert_eq!(c.tree.items(&c.chosen).len(), 4);
        c.search("");
        assert_eq!((c.rows.len(), c.is_searching()), (4, false));
    }

    /// Hits from many folders are one list, and not one after the other.
    #[test]
    fn what_was_found_is_in_order() {
        let mut c = sample();
        c.search("j");
        assert_eq!(names(&c, &c.rows), ["2.jpg", "10.jpg", "x.jpg", "z.jpg"]);
        c.sort_by(Column::Name);
        assert_eq!(names(&c, &c.rows), ["z.jpg", "x.jpg", "10.jpg", "2.jpg"]);
        // Where the sizes are the same, the names decide.
        let nodes = &mut Arc::get_mut(&mut c.tree).unwrap().nodes;
        nodes.iter_mut().filter(|node| node.kind == Kind::Image).for_each(|node| node.size = Some(7));
        c.sort_by(Column::Size);
        assert_eq!(names(&c, &c.rows), ["2.jpg", "10.jpg", "x.jpg", "z.jpg"]);
        c.search("e");
        assert_eq!(names(&c, &c.rows), ["deep"]);
    }

    #[test]
    fn reading_a_listing_again_changes_nothing_else() {
        let mut c = sample();
        c.sort_by(Column::Size);
        c.press(0, false, false);
        c.press(3, true, false);
        let before = names(&c, &c.chosen);
        assert_eq!(before, ["b", "z.jpg"]);
        // A folder that was not there before moves everything.
        let mut tree = Tree { nodes: Vec::new() };
        std::mem::swap(&mut tree.nodes, &mut Arc::get_mut(&mut c.tree).unwrap().nodes);
        let old = Tree { nodes: sample().tree.nodes.iter().map(copy).collect() };
        c.tree = Arc::new(old);
        c.renew(Arc::new(tree), None, 0);
        assert_eq!(names(&c, &c.chosen), before);
        assert_eq!((c.column, names(&c, &[c.rows[c.cursor.unwrap()]])), (Column::Size, vec!["z.jpg".to_string()]));
        c.search("2");
        c.renew(c.tree.clone(), None, 0);
        assert_eq!((c.is_searching(), c.rows.len()), (true, 2));
    }

    fn copy(node: &crate::tree::Node) -> crate::tree::Node {
        crate::tree::Node { name: node.name.clone(), children: node.children.clone(), ..*node }
    }

    // ---- extra columns ----

    fn packed_sample(name: &str, kind: Format, solid: Option<u64>, files: &[(&str, usize)]) -> Arc<ArchiveInfo> {
        let root = std::env::temp_dir().join(format!("dz-details-{}", dz_engine::util::unique_id()));
        for (name, size) in files {
            let file = root.join("files").join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "도봉산".bytes().cycle().take(*size).collect::<Vec<u8>>()).unwrap();
        }
        let sources: Vec<_> = std::fs::read_dir(root.join("files")).unwrap().map(|e| e.unwrap().path()).collect();
        let path = root.join(name);
        create(&sources, &CreateOptions { solid, ..CreateOptions::new(path.clone(), kind) }, &Default::default()).unwrap();
        let info = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
        std::fs::remove_dir_all(root).unwrap();
        info
    }

    fn file(path: &str, size: u64, packed: impl Into<Option<u64>>) -> Item {
        Item {
            index: 0,
            path: path.into(),
            is_dir: false,
            size: Some(size),
            packed: packed.into(),
            modified: None,
            created: None,
            accessed: None,
            attributes: 0,
            encrypted: false,
            crc: None,
            method: "".into(),
            block: None,
            link: None,
        }
    }

    /// A list of these. Only the engine can make an archive, so one is taken and filled with something else.
    fn listing(solid: bool, items: Vec<Item>) -> Content {
        let mut info = packed_sample("a.zip", Format::Zip, None, &[("a.txt", 1)]);
        let own = Arc::get_mut(&mut info).unwrap();
        (own.solid, own.items) = (solid, items);
        own.items.iter_mut().zip(0..).for_each(|(item, index)| item.index = index);
        Content::new(Arc::new(Tree::build(&info)), 0).with_info(Some(info))
    }

    fn node(c: &Content, name: &str) -> u32 {
        (1..c.tree.nodes.len() as u32).find(|n| c.tree.get(*n).name == name).unwrap()
    }

    /// Packed size, ratio, method and CRC as they are shown.
    fn shown(c: &Content, name: &str) -> [String; 4] {
        [Column::Packed, Column::Ratio, Column::Method, Column::Crc].map(|column| c.detail(node(c, name), column))
    }

    /// The order after the first click on a heading and after the second one.
    fn orders(c: &mut Content, column: Column) -> [String; 2] {
        [(); 2].map(|_| {
            c.sort_by(column);
            names(c, &c.rows).join(" ")
        })
    }

    #[test]
    fn files_that_share_a_block_have_no_size_of_their_own() {
        let in_block = |path: &str, packed: Option<u64>, block: u32| Item { block: Some(block), method: "LZMA2:24".into(), crc: Some(0xAB), ..file(path, 100, packed) };
        // As 7-Zip tells it: all of the block belongs to its first file.
        let mut c = listing(true, vec![in_block("a", Some(90), 0), in_block("b", None, 0), in_block("c", None, 0), in_block("d", Some(40), 1), file("e", 0, 0)]);
        for name in ["a", "b", "c"] {
            assert_eq!(shown(&c, name), ["", "", "LZMA2:24", "000000AB"], "{name}");
            assert_eq!((c.packed(node(&c, name)), c.ratio(node(&c, name))), (None, None));
        }
        // This one is alone in its block, although the archive is solid. Of the empty one nobody knows the block.
        assert_eq!(shown(&c, "d"), ["40바이트", "40%", "LZMA2:24", "000000AB"]);
        assert_eq!(shown(&c, "e"), ["", "", "", ""]);
        assert_eq!(orders(&mut c, Column::Packed), ["d a b c e", "d a b c e"]);

        let c = listing(false, vec![in_block("a", Some(90), 0), in_block("b", Some(30), 1)]);
        assert_eq!((shown(&c, "a")[1].as_str(), shown(&c, "b")[1].as_str()), ("90%", "30%"));
        // A folder is no file of the block.
        let c = listing(false, vec![Item { is_dir: true, ..in_block("folder", None, 0) }, in_block("a", Some(90), 0)]);
        assert_eq!(c.packed(node(&c, "a")), Some(90));
    }

    #[test]
    fn without_blocks_nothing_is_said_about_solid_archives() {
        let items = || vec![Item { method: "m3".into(), crc: Some(1), ..file("a", 100, 50) }, file("b", 100, 60)];
        assert_eq!(shown(&listing(true, items()), "a"), ["", "", "m3", "00000001"]);
        assert_eq!(shown(&listing(false, items()), "a"), ["50바이트", "50%", "m3", "00000001"]);
    }

    /// What the engine makes of archives that really are like that.
    #[test]
    fn details_of_real_archives() {
        let files = [("a.txt", 9000), ("b.txt", 7000), ("sub/c.txt", 5000), ("empty.txt", 0)];
        let open = |name: &str, kind: Format, solid: Option<u64>| {
            let info = packed_sample(name, kind, solid, &files);
            Content::new(Arc::new(Tree::build(&info)), 0).with_info(Some(info))
        };
        let solid = open("solid.7z", Format::SevenZip, Some(u64::MAX));
        let info = &solid.details.as_ref().unwrap().info;
        assert!(info.solid && info.items.iter().any(|item| item.packed.is_some_and(|packed| packed > 0)));
        let single = open("single.7z", Format::SevenZip, Some(0));
        let zip = open("a.zip", Format::Zip, None);
        for name in ["a.txt", "b.txt", "c.txt"] {
            let at = node(&solid, name);
            assert_eq!((solid.packed(at), solid.ratio(at)), (None, None), "{name}");
            assert!(solid.method(at).is_some() && solid.crc(at).is_some());
            for c in [&single, &zip] {
                let at = node(c, name);
                assert!(c.packed(at).is_some_and(|packed| packed > 0) && c.ratio(at).unwrap().percent() < 100, "{name}");
                assert_eq!(c.crc(at), solid.crc(node(&solid, name)));
            }
        }
        for c in [&solid, &single, &zip] {
            assert_eq!(c.ratio(node(c, "empty.txt")), None);
            assert_eq!(shown(c, "sub"), ["", "", "", ""]);
        }
    }

    /// Its files have no size of their own in there, whether the whole of it was compressed afterwards or not.
    #[test]
    fn a_tar_archive_says_nothing_about_packed_sizes() {
        let dir = crate::stream::tests::Folder::new("tar-sizes");
        dir.write("a.txt", "x".repeat(9000));
        dir.write("b.txt", "x".repeat(700));
        for (name, how) in [("a.tar", "-cf"), ("a.tar.gz", "-czf")] {
            let made = std::process::Command::new(r"C:\Windows\System32\tar.exe").current_dir(&dir.0).args([how, name, "a.txt", "b.txt"]).status();
            assert!(made.unwrap().success());
            let info = Archive::open(&dir.0.join(name), &OpenOptions::default()).unwrap().info.clone();
            assert_eq!(info.handler_name(), "tar");
            let mut c = Content::new(Arc::new(Tree::build(&info)), 0).with_info(Some(info));
            for file in ["a.txt", "b.txt"] {
                assert_eq!(shown(&c, file)[..2], ["", ""], "{file} in {name}");
            }
            assert_eq!(orders(&mut c, Column::Packed), ["a.txt b.txt", "a.txt b.txt"]);
        }
        // One archive in another is a file like any other.
        let c = listing(false, vec![file("inner.tar", 100, 60)]);
        assert_eq!(shown(&c, "inner.tar")[..2], ["60바이트", "60%"]);
    }

    #[test]
    fn ratios_are_exact() {
        let ratio = |packed, size| Ratio::of(packed, size);
        assert_eq!((ratio(0, 0), ratio(5, 0), ratio(0, 5).map(Ratio::percent)), (None, None, Some(0)));
        assert_eq!([(1, 3), (2, 3), (995, 1000), (300, 200), (12, 1)].map(|(p, s)| ratio(p, s).unwrap().percent()), [33, 67, 100, 150, 1200]);
        // They look the same but are not, not even as f64.
        assert!(ratio(u64::MAX - 1, u64::MAX) < ratio(u64::MAX, u64::MAX) && ratio(1, 3) == ratio(2, 6));
        assert_eq!(ratio(u64::MAX, 1).unwrap().percent(), u64::MAX as u128 * 100);

        let mut c = listing(false, vec![file("empty", 0, 12), file("grown", 200, 300), file("close", 1000, 999), file("closer", 10_000, 9_991), file("unknown", 10, None)]);
        assert_eq!(shown(&c, "empty")[..2], ["12바이트", ""]);
        assert_eq!([shown(&c, "grown"), shown(&c, "close"), shown(&c, "closer")].map(|s| s[1].clone()), ["150%", "100%", "100%"]);
        assert_eq!(orders(&mut c, Column::Ratio), ["grown closer close empty unknown", "close closer grown empty unknown"]);
    }

    #[test]
    fn what_is_missing_stays_at_the_end() {
        let full = |path: &str, n: u64| Item { modified: Some(n), crc: Some(n as u32), method: ["Copy", "Deflate", "LZMA"][n as usize].into(), ..file(path, n + 1, (n + 1) * (n + 1)) };
        let nothing = |path: &str| Item { size: None, ..file(path, 0, None) };
        // Folders that say something about themselves are not listened to.
        let folder = |path: &str, n: u64| Item { is_dir: true, modified: None, ..full(path, n) };
        let items = || vec![folder("y", 2), folder("x", 1), nothing("d"), full("c", 1), full("b", 2), full("a", 0), nothing("0")];
        for (column, first, second) in [
            (Column::Size, "b c a", "a c b"),
            (Column::Packed, "b c a", "a c b"),
            (Column::Ratio, "b c a", "a c b"),
            (Column::Modified, "b c a", "a c b"),
            (Column::Method, "a c b", "b c a"),
            (Column::Crc, "b c a", "a c b"),
        ] {
            let mut c = listing(false, items());
            assert_eq!(orders(&mut c, column), [format!("x y {first} 0 d"), format!("x y {second} 0 d")], "{column:?}");
            assert_eq!(shown(&c, "x"), ["", "", "", ""]);
        }
        assert_eq!(orders(&mut listing(false, items()), Column::Name), ["y x d c b a 0", "x y 0 a b c d"]);
    }

    #[test]
    fn names_decide_between_equals() {
        let same = |path: &str| Item { modified: Some(7), crc: Some(7), method: "Copy".into(), ..file(path, 10, 5) };
        for column in [Column::Size, Column::Packed, Column::Ratio, Column::Modified, Column::Method, Column::Crc] {
            let mut c = listing(false, ["a10", "a2", "s/a3", "a1"].map(same).into());
            assert_eq!(orders(&mut c, column), ["s a1 a2 a10", "s a1 a2 a10"], "{column:?}");
            // Also between those that were found in several folders.
            c.search("a");
            assert_eq!(orders(&mut c, column), ["a1 a2 a3 a10", "a1 a2 a3 a10"], "{column:?}");
        }
    }

    #[test]
    fn the_default_design_gets_an_order_that_it_can_show() {
        let items = || vec![file("a", 10, 1), file("b", 10, 9), file("c", 10, 5)];
        for column in [Column::Packed, Column::Ratio, Column::Method, Column::Crc] {
            let mut c = listing(false, items());
            c.sort_by(column);
            c.sort_by(column);
            c.select(&[node(&c, "b")]);
            c.drop_extra_order();
            assert_eq!((c.column, c.descending, names(&c, &c.rows).join(" ")), (Column::Name, false, "a b c".into()), "{column:?}");
            // What is selected stays selected, and the keyboard stays there.
            assert_eq!((names(&c, &c.chosen), c.cursor), (vec!["b".to_string()], Some(1)));
        }
        for column in [Column::Name, Column::Size, Column::Modified] {
            let mut c = listing(false, items());
            c.sort_by(column);
            let before = (c.column, c.descending, c.rows.clone(), c.version);
            c.drop_extra_order();
            assert_eq!((c.column, c.descending, c.rows.clone(), c.version), before, "{column:?}");
        }
    }

    /// The numbers of files on disk are not those of an archive, and a newer archive counts instead of the old one.
    #[test]
    fn details_belong_to_the_tree() {
        let disk = Content::new(Arc::new(Tree { nodes: listing(false, vec![file("a", 10, 5)]).tree.nodes.iter().map(copy).collect() }), 0);
        assert_eq!(shown(&disk, "a"), ["", "", "", ""]);
        let mut c = listing(false, vec![file("a", 10, 5), file("b", 10, 1)]);
        c.sort_by(Column::Packed);
        let newer = listing(false, vec![file("0", 10, 3), file("a", 10, 2), file("b", 10, 4)]);
        c.renew(newer.tree.clone(), newer.details.map(|d| d.info), 0);
        assert_eq!(names(&c, &c.rows), ["b", "0", "a"]);
        c.renew(disk.tree.clone(), None, 0);
        assert_eq!((names(&c, &c.rows), c.packed(1)), (vec!["a".to_string()], None));
    }

    #[test]
    fn large_lists_are_sorted_quickly() {
        const COUNT: u64 = 100_000;
        let methods: [Arc<str>; 3] = ["Copy", "LZMA2:24", "PPMD"].map(Arc::from);
        let item = |i: u64| {
            // Something that looks random, but is always the same.
            let n = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
            let (crc, method) = (Some(n as u32), methods[n as usize % 3].clone());
            // One half has blocks of their own, the other half shares them.
            let block = Some(if i.is_multiple_of(2) { i } else { i | 7 } as u32);
            Item { crc, method, modified: Some(n), block, ..file(&format!("{i}.txt"), n % 5000, n % 3000) }
        };
        let mut c = listing(true, (0..COUNT).map(item).collect());
        for column in [Column::Size, Column::Packed, Column::Ratio, Column::Modified, Column::Method, Column::Crc] {
            for _ in 0..2 {
                let begun = std::time::Instant::now();
                c.sort_by(column);
                let took = begun.elapsed();
                println!("{column:?}, descending: {}, {took:?}", c.descending);
                // It takes some milliseconds, but nobody knows what else the computer has to do.
                assert!(took.as_secs() < 5, "{column:?} {took:?}");
                assert_eq!(c.rows.iter().collect::<HashSet<_>>().len() as u64, COUNT);
                let ratios: Vec<_> = c.rows.iter().map(|n| c.ratio(*n)).collect();
                let known = ratios.iter().take_while(|r| r.is_some()).count();
                if column == Column::Ratio {
                    assert!(ratios[known..].iter().all(Option::is_none) && known > 0 && known < ratios.len());
                    assert!(ratios[..known].is_sorted_by(|a, b| if c.descending { a >= b } else { a <= b }));
                }
            }
        }
    }
}