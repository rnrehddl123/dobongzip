//! What a listing shows: one folder of a tree, its order, search results and the selection.

use std::collections::HashSet;
use std::sync::Arc;

use dz_engine::names;

use crate::tree::{Kind, Matcher, Tree};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Column {
    Name,
    Modified,
    Size,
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
    pub fn renew(&mut self, tree: Arc<Tree>, folder: u32) {
        let old = std::mem::replace(&mut self.tree, tree);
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

    /// Clicking a column header. Large and new things come first, names start at A.
    pub fn sort_by(&mut self, column: Column) {
        if self.column == column {
            self.descending = !self.descending;
        } else {
            self.column = column;
            self.descending = column != Column::Name;
        }
        let at = self.cursor.and_then(|c| self.rows.get(c).copied());
        self.refresh();
        self.cursor = at.and_then(|node| self.position(node));
        self.anchor = self.cursor.unwrap_or(0);
        self.touched();
    }

    fn refresh(&mut self) {
        let matcher = Matcher::new(&self.query);
        let tree = &self.tree;
        let mut rows = if matcher.is_empty() { tree.get(self.folder).children.clone() } else { tree.search(self.folder, &matcher) };
        if !matcher.is_empty() {
            // They were found folder by folder.
            rows.sort_by_cached_key(|id| names::sort_key(&tree.get(*id).name));
        }
        // Folders stay on top. The sorts are stable, so equal entries keep the order of their names.
        let is_file = |id: &u32| !tree.get(*id).is_dir();
        let value = |id: &u32| match self.column {
            Column::Name => 0,
            Column::Modified => tree.get(*id).modified.unwrap_or(0),
            Column::Size => tree.get(*id).size.unwrap_or(0),
        };
        match (self.column, self.descending) {
            (Column::Name, false) => rows.sort_by_key(is_file),
            (Column::Name, true) => {
                rows.reverse();
                rows.sort_by_key(is_file);
            }
            (_, false) => rows.sort_by_key(|r| (is_file(r), value(r))),
            (_, true) => rows.sort_by_key(|r| (is_file(r), std::cmp::Reverse(value(r)))),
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
        c.renew(Arc::new(tree), 0);
        assert_eq!(names(&c, &c.chosen), before);
        assert_eq!((c.column, names(&c, &[c.rows[c.cursor.unwrap()]])), (Column::Size, vec!["z.jpg".to_string()]));
        c.search("2");
        c.renew(c.tree.clone(), 0);
        assert_eq!((c.is_searching(), c.rows.len()), (true, 2));
    }

    fn copy(node: &crate::tree::Node) -> crate::tree::Node {
        crate::tree::Node { name: node.name.clone(), children: node.children.clone(), ..*node }
    }
}
