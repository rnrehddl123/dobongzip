//! The keys of the player and of the viewer in the settings: which of them does what, and how somebody chooses another one.

use dz_engine::lang::tr;
use dz_engine::trf;

use crate::config::Config;
use crate::gfx::{Align, Rect};
use crate::options::Page;
use crate::shortcuts::{hear_spec, Action, Habit, Heard, KeyChord, PlayerAction, Scope, Table, ViewerAction, ENTER};
use crate::theme::{icon, STRONG};
use crate::ui::{id, Cursor, Key, Look, Ui};

/// The same place for every key, whether it can be reset or not.
const RESET: f32 = 34.0;

/// Waits for the new key of an action.
#[derive(Default)]
struct Asked {
    /// Which action it is, in the scope that is shown.
    at: usize,
    /// What has been pressed since the last frame.
    keys: Vec<Key>,
    /// Why the last key could not be taken.
    problem: Option<&'static str>,
    /// A key that somebody else has. Whether that is fine has to be said first.
    wish: Option<KeyChord>,
    /// The question about it has just appeared and may be out of sight.
    is_new: bool,
}

pub struct KeyRows {
    is_viewer: bool,
    asked: Option<Asked>,
}

impl KeyRows {
    pub fn new(is_viewer: bool) -> KeyRows {
        KeyRows { is_viewer, asked: None }
    }

    /// Nobody waits for a key any more.
    pub fn stop(&mut self) {
        self.asked = None;
    }

    /// Before the dialog looks at the keys, so that Esc does not close it and Tab does not lead anywhere as long as a new key is awaited.
    pub fn listen(&mut self, ui: &mut Ui) {
        if !ui.s.active_window {
            self.stop();
        }
        if let Some(asked) = &mut self.asked {
            asked.keys.append(&mut ui.s.input.keys);
            ui.s.input.text.clear();
        }
    }

    pub fn is_viewer(&self) -> bool {
        self.is_viewer
    }

    /// Films or pictures, for everything below. True if that is another one now.
    pub fn choose_scope(&mut self, page: &mut Page) -> bool {
        let scopes = [(tr("동영상 · 음악", "Videos · Music"), false), (tr("사진 · 만화", "Photos · Comics"), true)];
        let is_new = page.choose(tr("어디에서", "Where"), tr("마우스와 단축키를 따로 정합니다", "Each has its own mouse and keys"), &scopes, &mut self.is_viewer);
        if is_new {
            self.stop();
        }
        is_new
    }

    fn active_scope(&self) -> Scope {
        if self.is_viewer { ViewerAction::INFO } else { PlayerAction::INFO }
    }

    /// Who has which key in the scope. It is read once in a frame, after the scope has been chosen, and everything below shares it.
    pub fn table(&self, config: &Config) -> Table {
        Table::new(self.active_scope(), &config.shortcuts)
    }

    /// Every action of the scope gets back the key that it had at first.
    pub fn reset(&mut self, config: &mut Config, table: &mut Table) {
        self.stop();
        let scope = self.active_scope();
        table.reset(scope);
        config.shortcuts = table.write(scope, &config.shortcuts);
    }

    pub fn rows(&mut self, page: &mut Page, table: &mut Table) {
        // A list of alternatives has been opened above, and that wants to have the keys.
        if page.ui.is_blocked() {
            self.stop();
        }
        page.heading(tr("단축키", "Shortcuts"));
        page.action(tr("단축키 바꾸기", "Changing a shortcut"), tr("오른쪽의 키를 누른 다음, 새 키를 누르세요", "Click a key on the right, then press the new one"), "", false);
        self.scope(self.active_scope(), page, table);
    }

    #[inline(never)]
    fn scope(&mut self, scope: Scope, page: &mut Page, table: &mut Table) {
        let mut is_changed = self.answer(scope, table);
        let mut group = "";
        for (at, spec) in scope.specs.iter().enumerate() {
            let name = spec.group.get();
            if name != std::mem::replace(&mut group, name) {
                page.heading(name);
            }
            is_changed |= self.row(scope, page, table, at);
        }
        // Whoever only looks at this changes nothing, not even entries that make no sense.
        if is_changed {
            page.config.shortcuts = table.write(scope, &page.config.shortcuts);
            page.ui.s.animating = true;
        }
    }

    /// What follows from the keys that were pressed. True if an action has another key now.
    fn answer(&mut self, scope: Scope, table: &mut Table) -> bool {
        let Some(asked) = &mut self.asked else { return false };
        let (keys, at) = (std::mem::take(&mut asked.keys), asked.at);
        match hear_spec(&keys, &scope.specs[at]) {
            None => false,
            Some(Heard::Cancel) => {
                self.asked = None;
                false
            }
            Some(Heard::Clear) => {
                table.unbind(scope, at);
                self.asked = None;
                true
            }
            Some(Heard::Refused(problem)) => {
                (asked.problem, asked.wish) = (Some(problem), None);
                false
            }
            Some(Heard::Key(key)) => match asked.wish {
                Some(wish) if key == ENTER => self.give(scope, table, at, wish),
                _ => self.want(scope, table, at, key),
            },
        }
    }

    fn give(&mut self, scope: Scope, table: &mut Table, at: usize, key: KeyChord) -> bool {
        table.assign(scope, at, key);
        self.asked = None;
        true
    }

    /// Gives a key to an action, unless it has to be taken away from another one. Then that is asked first.
    fn want(&mut self, scope: Scope, table: &mut Table, at: usize, key: KeyChord) -> bool {
        if table.conflicts(scope, at, key).is_empty() {
            return self.give(scope, table, at, key);
        }
        self.asked = Some(Asked { at, wish: Some(key), is_new: true, ..Asked::default() });
        false
    }

    /// An action with its key. True if something has another key now.
    #[inline(never)]
    fn row(&mut self, scope: Scope, page: &mut Page, table: &mut Table, at: usize) -> bool {
        let spec = &scope.specs[at];
        let mut row = page.row();
        let reset = row.cut_right(RESET, 6.0).center(RESET, RESET);
        let Some(asked) = self.asked.as_ref().filter(|asked| asked.at == at) else {
            let hint = table.hint_in(scope, at, false);
            let label = if hint.is_empty() { tr("없음", "None") } else { &hint };
            let width = page.ui.button_width(label, false).max(72.0);
            let place = row.cut_right(width, 14.0).center(width, RESET);
            let look = if hint.is_empty() { Look::Quiet } else { Look::Normal };
            if page.ui.button(("key", scope.name, at), place, None, label, look) {
                self.asked = Some(Asked { at, ..Asked::default() });
                page.ui.s.animating = true;
            }
            page.explain(row, spec.label(), &about(table, scope, at));
            if table.is_changed(at) && page.ui.icon_button(("reset-key", scope.name, at), reset, icon::RETURN, tr("처음 키로", "Back to the default"), true) {
                page.ui.s.animating = true;
                return match spec.usual().first() {
                    Some(key) => self.want(scope, table, at, *key),
                    None => {
                        table.unbind(scope, at);
                        self.asked = None;
                        true
                    }
                };
            }
            return false;
        };

        let (wish, is_new) = (asked.wish, asked.is_new);
        let detail = asked.problem.unwrap_or(tr("Esc: 그만두기 · Backspace: 키 없애기", "Esc cancels · Backspace removes the key"));
        let label = wish.map_or(tr("키를 누르세요…", "Press a key…").to_string(), KeyChord::hint);
        let width = page.ui.button_width(&label, false).max(72.0);
        let place = row.cut_right(width, 14.0).center(width, RESET);
        let mut stops = recorder(page.ui, id(("key", scope.name, at)), place, &label);
        page.explain(row, spec.label(), detail);
        let mut is_given = false;
        if let Some(key) = wish {
            let losers = table.conflicts(scope, at, key);
            let names: Vec<String> = losers.iter().map(|other| format!("‘{}’", scope.specs[*other].label())).collect();
            // How it would look like afterwards.
            let mut after = table.clone();
            after.assign(scope, at, key);
            let keys: Vec<String> = losers.iter().flat_map(|other| after.keys(*other)).map(|key| key.hint()).collect();
            let keys = if keys.is_empty() { tr("없음", "none").to_string() } else { keys.join(", ") };
            let mut row = page.row();
            if is_new {
                page.ui.show_place(row);
            }
            row.cut_right(RESET, 6.0);
            let [cancel, swap] = [tr("취소", "Cancel"), tr("바꾸기", "Swap")].map(|label| {
                let width = page.ui.button_width(label, false).max(64.0);
                (row.cut_right(width, 8.0).center(width, RESET), label)
            });
            stops |= page.ui.button("keep-key", cancel.0, None, cancel.1, Look::Normal);
            is_given = page.ui.button("swap-key", swap.0, None, swap.1, Look::Primary);
            let label = trf!("이미 쓰는 키: {}", "In use: {}", names.join(", "));
            page.explain(row, &label, &trf!("바꾸면 그쪽 키: {keys}", "Its keys after swapping: {keys}"));
        }
        if let (true, Some(key)) = (is_given, wish) {
            return self.give(scope, table, at, key);
        }
        if stops {
            self.asked = None;
            page.ui.s.animating = true;
        } else if let Some(asked) = &mut self.asked {
            asked.is_new = false;
        }
        false
    }
}

/// What there is to know about the keys of an action besides the first one.
fn about(table: &Table, scope: Scope, at: usize) -> String {
    let keys = table.keys(at);
    let spare: Vec<String> = keys.iter().skip(1).map(|key| key.hint()).collect();
    if !spare.is_empty() {
        trf!("이 키로도 됩니다: {}", "Also: {}", spare.join(", "))
    } else if scope.specs[at].habit == Habit::Turns && keys.iter().any(|key| key.mirrored() != *key) {
        tr("오른쪽부터 읽을 때는 반대쪽 화살표", "The other arrow when reading from the right").to_string()
    } else {
        String::new()
    }
}

/// Where the key was, as long as a new one is awaited. It keeps the keyboard. True if it was clicked, which means no.
fn recorder(ui: &mut Ui, id: u64, place: Rect, label: &str) -> bool {
    let (t, radius) = (ui.t, ui.style.control);
    let touch = ui.touch(id, place);
    ui.register_focus(id, place);
    if touch.hovered {
        ui.s.cursor = Cursor::Hand;
    }
    ui.c.fill(place, radius, t.tint);
    ui.c.border(place, radius, t.accent, 1.5);
    ui.c.text(place, label, STRONG, Align::Center, t.accent);
    touch.clicked
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;

    use super::*;
    use crate::gfx::Canvas;
    use crate::theme::{DARK, LIGHT};
    use crate::ui::State;

    /// The list as the dialog shows it, without the dialog, which would write the settings down.
    struct TableView {
        c: Canvas,
        state: State,
        rows: KeyRows,
        config: Config,
    }

    impl TableView {
        fn new(is_viewer: bool, shortcuts: &str) -> TableView {
            let config = Config { shortcuts: shortcuts.into(), ..Config::default() };
            let mut state = State::default();
            state.active_window = true;
            TableView { c: Canvas::offscreen(580.0, 600.0, 1.0).unwrap(), state, rows: KeyRows::new(is_viewer), config }
        }

        /// One frame with these keys. Returns how many of them are left for the dialog, and how high the list is.
        fn press(&mut self, keys: &[(VIRTUAL_KEY, bool)]) -> (usize, f32) {
            self.state.input.keys = keys.iter().map(|(key, ctrl)| Key { code: key.0, ctrl: *ctrl, shift: false, alt: false, again: false }).collect();
            let mut ui = Ui::begin(&self.c, if self.rows.is_viewer { DARK } else { LIGHT }, &mut self.state);
            self.rows.listen(&mut ui);
            let left = ui.s.input.keys.len();
            let mut page = Page::new(&mut ui, &mut self.config, Rect::new(0.0, 0.0, 580.0, 10_000.0), "test", false);
            let mut table = self.rows.table(page.config);
            self.rows.rows(&mut page, &mut table);
            // What the next frame reads is what this one has shown.
            let again = self.rows.table(page.config);
            assert!((0..self.rows.active_scope().specs.len()).all(|at| table.keys(at) == again.keys(at)), "{}", page.config.shortcuts);
            let bottom = page.bottom();
            ui.end();
            (left, bottom)
        }

        /// Asks for the new key of an action, presses it, and returns what is written down.
        fn choose(&mut self, at: usize, key: VIRTUAL_KEY, ctrl: bool) -> &str {
            self.rows.asked = Some(Asked { at, ..Asked::default() });
            assert_eq!(self.press(&[(key, ctrl)]).0, 0);
            &self.config.shortcuts
        }
    }

    #[test]
    fn a_key_is_chosen_by_pressing_it() {
        let mut table = TableView::new(false, "player.mute=nonsense;viewer.keep=J");
        // Only looking changes nothing, and the dialog gets its keys.
        assert_eq!(table.press(&[(VK_ESCAPE, false), (VK_K, false)]).0, 2);
        assert_eq!(table.config.shortcuts, "player.mute=nonsense;viewer.keep=J");
        assert_eq!(table.choose(PlayerAction::PlayPause as usize, VK_K, false), "player.play=K;viewer.keep=J");
        assert!(table.rows.asked.is_none());
        // Esc leaves everything as it is, and the dialog does not hear of it.
        assert_eq!(table.choose(PlayerAction::PlayPause as usize, VK_ESCAPE, false), "player.play=K;viewer.keep=J");
        assert!(table.rows.asked.is_none());
        // What belongs to somebody else is refused, and the next key counts.
        table.choose(PlayerAction::Mute as usize, VK_W, true);
        assert!(table.rows.asked.as_ref().is_some_and(|asked| asked.problem.is_some()));
        table.press(&[(VK_J, true)]);
        assert_eq!(table.config.shortcuts, "player.mute=Ctrl+J;player.play=K;viewer.keep=J");
        assert_eq!(table.choose(PlayerAction::Mute as usize, VK_BACK, false), "player.mute=None;player.play=K;viewer.keep=J");
        drop(table);
        crate::gfx::shutdown();
    }

    #[test]
    fn a_key_of_another_action_is_only_taken_when_somebody_agrees() {
        let mut table = TableView::new(true, "");
        let keep = ViewerAction::Keep as usize;
        let usual = table.press(&[]).1;
        table.choose(keep, VK_F5, false);
        assert!(table.config.shortcuts.is_empty() && table.rows.asked.as_ref().is_some_and(|asked| asked.wish.is_some()));
        // The question has a row of its own.
        assert!(table.press(&[]).1 > usual);
        table.press(&[(VK_ESCAPE, false)]);
        assert!(table.rows.asked.is_none() && table.config.shortcuts.is_empty());
        // Another key is another try, and Enter says yes.
        table.choose(keep, VK_F5, false);
        table.press(&[(VK_E, false)]);
        table.press(&[(VK_RETURN, false)]);
        assert_eq!(table.config.shortcuts, "viewer.clear=L;viewer.keep=E");
        // Whoever goes elsewhere does not want it any more.
        table.choose(keep, VK_F5, false);
        table.state.active_window = false;
        assert_eq!(table.press(&[(VK_RETURN, false)]).0, 1);
        assert!(table.rows.asked.is_none());
        drop(table);
        crate::gfx::shutdown();
    }

    /// Esc only belongs to what closes the window, so whoever had the key before has none.
    #[test]
    fn nobody_is_promised_a_key_that_is_gone_afterwards() {
        let mut table = TableView::new(false, "");
        table.choose(PlayerAction::Close as usize, VK_M, false);
        assert!(table.config.shortcuts.is_empty() && table.rows.asked.as_ref().is_some_and(|asked| asked.wish.is_some()));
        table.press(&[(VK_RETURN, false)]);
        assert_eq!(table.config.shortcuts, "player.close=M");
        assert!(table.rows.table(&table.config).keys(PlayerAction::Mute as usize).is_empty());
        drop(table);
        crate::gfx::shutdown();
    }

    /// Everything that can be clicked is clicked as somebody would do it.
    #[test]
    fn the_mouse_gets_to_everything() {
        let mut table = TableView::new(false, "player.play=K;player.mute=Space;viewer.keep=J");
        let row = table.state_row();
        // Below two headings and what to do. The key is at the right, next to what resets it.
        let first = table.head() + row * 1.5;
        table.click(520.0, first);
        assert!(table.rows.asked.as_ref().is_some_and(|asked| asked.at == 0));
        table.click(520.0, first);
        assert!(table.rows.asked.is_none(), "a second click means no");
        // The usual key belongs to another action by now, so that is a question.
        table.click(563.0, first);
        assert_eq!(table.rows.asked.as_ref().and_then(|asked| asked.wish).map(KeyChord::hint).as_deref(), Some("Space"));
        table.press(&[(VK_RETURN, false)]);
        assert_eq!(table.config.shortcuts, "player.mute=K;viewer.keep=J");
        drop(table);
        crate::gfx::shutdown();
    }

    impl TableView {
        fn state_row(&mut self) -> f32 {
            Ui::begin(&self.c, DARK, &mut self.state).style.option_row
        }

        /// Two headings, the one above everything and that of the first group.
        fn head(&mut self) -> f32 {
            Ui::begin(&self.c, DARK, &mut self.state).style.option_head * 2.0
        }

        fn click(&mut self, x: f32, y: f32) {
            self.state.input.mouse = (x, y);
            self.press(&[]);
            (self.state.input.pressed, self.state.input.down) = (true, true);
            self.press(&[]);
            (self.state.input.pressed, self.state.input.down, self.state.input.released) = (false, false, true);
            self.press(&[]);
            self.state.input.released = false;
            self.press(&[]);
        }
    }
}
