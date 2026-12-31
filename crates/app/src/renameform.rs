//! Asks for another name for something in an archive.

use std::sync::Arc;

use dz_engine::create::{rename_problem, Entry};
use dz_engine::lang::{tr, Text};
use dz_engine::{names, ArchiveInfo};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;

use crate::app::Go;
use crate::edit::Edit;
use crate::gfx::{Align, Rect};
use crate::place::Bundle;
use crate::prompts::HEADING;
use crate::theme::SMALL;
use crate::ui::{id, Look, Ui};

const FIELD: &str = "rename-field";

pub struct RenameForm {
    info: Arc<ArchiveInfo>,
    entry: Entry,
    /// What it is called now.
    old: String,
    edit: Edit,
    is_new: bool,
    /// What is wrong with the name in the field.
    problem: Option<Text>,
}

/// How much of a name is likely to be replaced, in UTF-16 units: a file remains what it is, and a folder has no extension.
fn stem(name: &str, is_dir: bool) -> usize {
    let stem = if is_dir { name } else { names::split_extension(name).0 };
    stem.encode_utf16().count()
}

impl RenameForm {
    /// `node` is an entry in the tree of the archive.
    pub fn new(bundle: &Bundle, node: u32) -> RenameForm {
        let (info, it) = (bundle.info.clone(), bundle.tree.get(node));
        let item = it.item.filter(|_| !it.is_dir()).map(|position| info.items[position as usize].index);
        let entry = item.map_or_else(|| Entry::Folder(bundle.tree.path(node)), Entry::File);
        let mut edit = Edit::new(&it.name);
        edit.select_first(stem(&it.name, it.is_dir()));
        RenameForm { info, entry, old: it.name.clone(), edit, is_new: true, problem: None }
    }

    /// What is to be done, if the name is another one and possible.
    fn go(&self) -> Option<Go> {
        let name = self.edit.text();
        (self.problem.is_none() && name != self.old).then(|| Go::Rename(self.entry.clone(), name))
    }

    /// Another name has been written.
    fn look(&mut self) {
        const SAME: Text = Text("지금 이름과 같습니다", "This is the name it has now");
        let name = self.edit.text();
        self.problem = if name == self.old { Some(SAME) } else { rename_problem(&self.info, &self.entry, &name) };
    }

    /// `Some` closes it, with something to do or without.
    pub fn frame(&mut self, ui: &mut Ui) -> Option<Option<Go>> {
        if std::mem::take(&mut self.is_new) {
            ui.s.focus = Some(id(FIELD));
        }
        let mut result = None;
        let (c, t) = (ui.c, ui.t);
        ui.dialog("rename", 440.0, 204.0, |ui, card| {
            let mut body = card.inset_xy(24.0, 20.0);
            c.text(body.cut_top(24.0, 2.0), tr("이름 바꾸기", "Rename"), HEADING, Align::Left, t.text);
            c.text(body.cut_top(18.0, 12.0), &self.old, SMALL, Align::Left, t.dim);
            let (changed, enter) = ui.field(FIELD, body.cut_top(38.0, 6.0), &mut self.edit, None, tr("새 이름", "New name"), false);
            if changed {
                self.look();
            }
            if let Some(problem) = self.problem {
                c.text(body.cut_top(18.0, 0.0), problem.get(), SMALL, Align::Left, t.danger);
            }
            let mut row = Rect::new(body.x, card.bottom() - 54.0, body.w, 36.0);
            let go = self.go();
            let look = if go.is_some() { Look::Primary } else { Look::Normal };
            if (ui.button("rename-ok", row.cut_right(92.0, 8.0), None, tr("바꾸기", "Rename"), look) || enter) && go.is_some() {
                result = Some(go);
            }
            if ui.button("rename-cancel", row.cut_right(76.0, 0.0), None, tr("취소", "Cancel"), Look::Normal) || ui.key(VK_ESCAPE) {
                result = Some(None);
            }
        });
        result
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::gfx::Canvas;
    use crate::theme::LIGHT;
    use crate::ui::{Key, State};
    use windows::Win32::UI::Input::KeyboardAndMouse::*;

    impl RenameForm {
        pub fn has(&self, entry: &Entry, name: &str) -> bool {
            self.entry == *entry && self.edit.text() == name
        }
    }

    #[test]
    fn a_file_remains_what_it_is() {
        for (name, is_dir, selected) in [
            ("a.txt", false, "a"),
            ("보고서.최종.docx", false, "보고서.최종"),
            ("😀.txt", false, "😀"),
            (".gitignore", false, ".gitignore"),
            ("README", false, "README"),
            ("v1.2", true, "v1.2"),
        ] {
            assert_eq!(stem(name, is_dir), selected.encode_utf16().count(), "{name}");
        }
    }

    /// Somebody types a name and presses a key.
    #[test]
    fn only_names_that_are_possible_are_accepted() {
        let dir = crate::stream::tests::Folder::new("rename-form");
        let files = [dir.write("a.txt", "x"), dir.write("b.txt", "x"), dir.write("속/c.txt", "x").parent().unwrap().to_path_buf()];
        let path = dir.pack(&files, "a.zip", dz_engine::create::Kind::Zip, |_| {});
        let bundle = crate::shelf::tests::bundle(&path, None);
        let node = |name: &str| (0..bundle.tree.nodes.len() as u32).find(|node| bundle.tree.path(*node) == name).unwrap();
        let c = Canvas::offscreen(640.0, 480.0, 1.0).unwrap();
        // What is typed over the part that is selected at first, and what comes of it. `None` if the question stays.
        let answer = |name: &str, typed: &str, key: VIRTUAL_KEY| {
            let mut form = RenameForm::new(&bundle, node(name));
            let mut state = State::default();
            let mut result = None;
            for (text, keys) in [("", Vec::new()), (typed, Vec::new()), ("", vec![Key { code: key.0, ctrl: false, shift: false, alt: false, again: false }])] {
                (state.input.text, state.input.keys) = (text.into(), keys);
                let mut ui = Ui::begin(&c, LIGHT, &mut state);
                let now = form.frame(&mut ui);
                ui.end();
                assert!(result.is_none());
                result = now;
            }
            let go = result.map(|go| go.map(|go| if let Go::Rename(entry, name) = go { (entry, name) } else { panic!() }));
            (go, form.problem.is_some())
        };
        let file = |name: &str| Entry::File(bundle.info.items.iter().find(|item| item.path == name).unwrap().index);
        assert_eq!(answer("a.txt", "새 이름", VK_RETURN), (Some(Some((file("a.txt"), "새 이름.txt".into()))), false));
        assert_eq!(answer("a.txt", "A", VK_RETURN), (Some(Some((file("a.txt"), "A.txt".into()))), false));
        assert_eq!(answer("속", "a", VK_RETURN), (Some(Some((Entry::Folder("속".into()), "a".into()))), false));
        // Nothing has been changed, or it is back to what it was.
        assert_eq!(answer("a.txt", "", VK_RETURN), (None, false));
        assert_eq!(answer("a.txt", "a", VK_RETURN), (None, true));
        for (name, typed) in [("a.txt", "B"), ("a.txt", "a/b"), ("a.txt", "?"), ("속", " "), ("속", "a."), ("속", "A.TXT")] {
            assert_eq!(answer(name, typed, VK_RETURN), (None, true), "{typed}");
        }
        assert_eq!(answer("a.txt", "new", VK_ESCAPE), (Some(None), false));
        crate::gfx::shutdown();
    }
}