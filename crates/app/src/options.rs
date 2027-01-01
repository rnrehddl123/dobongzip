//! Rows of options, as the settings and the form for new archives show them. Beginners get the most important ones,
//! experts get them all.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use dz_engine::lang::tr;
use dz_engine::trf;

use crate::config::Config;
use crate::edit::Edit;
use crate::gfx::{Align, Rect};
use crate::shell;
use crate::theme::{icon, SMALL, SMALL_STRONG, STRONG};
use crate::ui::{id, Look, Ui};

/// Who gets to see an option.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum For {
    All,
    Experts,
}

/// One of the settings.
pub type Field<T> = fn(&mut Config) -> &mut T;

/// Folder for one of the settings. It is picked in a dialog that runs outside of any frame.
pub type Picked = Rc<RefCell<Option<(Field<Option<PathBuf>>, PathBuf)>>>;

/// What was clicked at the end of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    ShowAll,
    Reset,
    Undo,
}

/// Draws rows from top to bottom, each of them for one setting.
pub struct Page<'a, 'c> {
    pub ui: &'a mut Ui<'c>,
    pub config: &'a mut Config,
    usual: Config,
    rows: Rect,
    /// Tells rows apart that have the same name on different pages.
    scope: &'static str,
    /// Everything becomes what it was at first. For beginners, that means what they do not see.
    reset: bool,
    /// Waits for the first row below it, because there may be none.
    heading: &'static str,
    /// How many options a reset would change, and how many only experts see.
    changed: usize,
    hidden: usize,
    /// Enter was pressed in a text field.
    pub entered: bool,
}

/// The switch between the two ways to look at options.
pub fn mode(ui: &mut Ui, rect: Rect, expert: &mut bool) {
    let mut at = *expert as usize;
    if ui.segments("mode-of-options", rect, &[tr("초보용", "Basic"), tr("전문가용", "Advanced")], &mut at) {
        *expert = at == 1;
    }
}

impl<'a, 'c> Page<'a, 'c> {
    pub fn new(ui: &'a mut Ui<'c>, config: &'a mut Config, rows: Rect, scope: &'static str, reset: bool) -> Self {
        Page { ui, config, usual: Config::usual(), rows, scope, reset, heading: "", changed: 0, hidden: 0, entered: false }
    }

    pub fn heading(&mut self, text: &'static str) {
        self.heading = text;
    }

    /// Room for the next row, for whoever draws it himself.
    pub fn row(&mut self) -> Rect {
        let heading = std::mem::take(&mut self.heading);
        if !heading.is_empty() {
            let row = self.rows.cut_top(self.ui.style.option_head, 0.0);
            self.ui.c.text(Rect { y: row.y + 8.0, h: row.h - 8.0, ..row }, heading, SMALL_STRONG, Align::Left, self.ui.t.accent);
        }
        self.rows.cut_top(self.ui.style.option_row, 0.0)
    }

    /// Whether the row for a setting is to be drawn. Takes part in counting and in resetting.
    pub fn shows<T: PartialEq + Clone>(&mut self, who: For, field: Field<T>) -> bool {
        let is_hidden = who == For::Experts && !self.config.expert;
        let concerned = is_hidden || self.config.expert;
        let (usual, value) = (field(&mut self.usual), field(self.config));
        if self.reset && concerned {
            value.clone_from(usual);
        }
        self.changed += (concerned && value != usual) as usize;
        self.hidden += is_hidden as usize;
        !is_hidden
    }

    /// The label of a row. What does not fit next to it can be read at the mouse.
    pub fn explain(&mut self, row: Rect, label: &str, detail: &str) {
        self.ui.labels(row, label, detail);
        if self.ui.c.text_width(detail, SMALL) > row.w {
            let over = self.ui.is_over(row);
            self.ui.tip(id((self.scope, label, "detail")), row, over, detail);
        }
    }

    /// A row with alternatives: next to each other if they fit there, otherwise in a list.
    pub fn choose<T: PartialEq + Copy>(&mut self, label: &str, detail: &str, options: &[(&str, T)], value: &mut T) -> bool {
        let names: Vec<&str> = options.iter().map(|(name, _)| *name).collect();
        let before = options.iter().position(|(_, v)| v == value).unwrap_or(0);
        let at = self.choose_name(label, detail, &names, before);
        if at != before {
            *value = options[at].1;
        }
        at != before
    }

    /// Returns which of them is chosen now.
    fn choose_name(&mut self, label: &str, detail: &str, names: &[&str], mut at: usize) -> usize {
        let mut row = self.row();
        let widest = names.iter().map(|name| self.ui.c.text_width(name, STRONG)).fold(0.0, f32::max);
        let cell = (widest + 20.0).max(if names.len() > 3 { 78.0 } else { 100.0 });
        let all = cell * names.len() as f32 + 6.0;
        let side_by_side = names.len() <= 4 && all <= row.w * 0.6;
        let width = if side_by_side { all } else { (widest + 52.0).clamp(132.0, row.w * 0.5) };
        let control = row.cut_right(width.ceil(), 14.0).center(width.ceil(), 36.0);
        self.explain(row, label, detail);
        let key = ("option", self.scope, label);
        if side_by_side {
            self.ui.segments(key, control, names, &mut at);
        } else {
            self.ui.picker(key, control, names, &mut at);
        }
        at
    }

    pub fn choice<T: PartialEq + Copy>(&mut self, who: For, label: &str, detail: &str, options: &[(&str, T)], field: Field<T>) {
        if self.shows(who, field) {
            let mut value = *field(self.config);
            self.choose(label, detail, options, &mut value);
            *field(self.config) = value;
        }
    }

    /// Beginners get only a `few` of the alternatives, unless something else has been chosen before.
    pub fn choice_of<T: PartialEq + Copy>(&mut self, label: &str, detail: &str, few: &[(&str, T)], all: &[(&str, T)], field: Field<T>) {
        let value = *field(self.config);
        let enough = !self.config.expert && few.iter().any(|(_, v)| *v == value);
        self.choice(For::All, label, detail, if enough { few } else { all }, field);
    }

    /// A list of usual numbers. If something else has been set, it is in there as well.
    pub fn number(&mut self, who: For, label: &str, detail: &str, usual: &[u32], name: impl Fn(u32) -> String, field: Field<u32>) {
        let mut all = usual.to_vec();
        let value = *field(self.config);
        if !all.contains(&value) {
            all.push(value);
            all.sort_unstable();
        }
        let names: Vec<String> = all.iter().map(|n| name(*n)).collect();
        let options: Vec<(&str, u32)> = names.iter().map(String::as_str).zip(all).collect();
        self.choice(who, label, detail, &options, field);
    }

    /// A row with a switch that belongs to no setting, or not directly.
    pub fn flag(&mut self, label: &str, detail: &str, on: &mut bool) -> bool {
        let row = self.row();
        self.ui.switch(("option", self.scope, label), row, label, detail, on)
    }

    pub fn switch(&mut self, who: For, label: &str, detail: &str, field: Field<bool>) {
        if self.shows(who, field) {
            let mut on = *field(self.config);
            self.flag(label, detail, &mut on);
            *field(self.config) = on;
        }
    }

    /// A folder, or what is written in `none` as long as there is none.
    pub fn folder(&mut self, who: For, label: &str, none: &str, title: &'static str, picked: &Picked, field: Field<Option<PathBuf>>) {
        if !self.shows(who, field) {
            return;
        }
        let folder = field(self.config).clone();
        let mut row = self.row();
        let change = row.cut_right(72.0, 8.0).center(72.0, 34.0);
        if self.ui.button(("change", self.scope, label), change, None, tr("바꾸기", "Change"), Look::Normal) {
            let (picked, start) = (picked.clone(), folder.clone());
            self.ui.later(move |hwnd| {
                if let Some(folder) = shell::pick_folder(hwnd, title, start.as_deref()) {
                    *picked.borrow_mut() = Some((field, folder));
                }
            });
        }
        if folder.is_some() {
            let clear = row.cut_right(34.0, 8.0).center(34.0, 34.0);
            if self.ui.icon_button(("clear", self.scope, label), clear, icon::CANCEL, tr("원래대로", "Reset"), true) {
                *field(self.config) = None;
            }
        }
        let place = folder.map_or(none.to_string(), |f| f.to_string_lossy().into_owned());
        self.explain(row, label, &place);
    }

    /// `edit` has to be kept from one frame to the next.
    pub fn text(&mut self, who: For, label: &str, detail: &str, hint: &str, edit: &mut Edit, field: Field<String>) {
        if !self.shows(who, field) {
            return;
        }
        if edit.text() != *field(self.config) {
            edit.set(field(self.config));
        }
        let mut row = self.row();
        let width = (row.w * 0.5).floor();
        let area = row.cut_right(width, 14.0).center(width, 36.0);
        let (changed, entered) = self.ui.field(("option", self.scope, label), area, edit, None, hint, false);
        self.entered |= entered;
        if changed {
            *field(self.config) = edit.text();
        }
        self.explain(row, label, detail);
    }

    /// A row with a button. True when it was clicked, which is only possible if there is `some` reason for it.
    pub fn action(&mut self, label: &str, detail: &str, button: &str, some: bool) -> bool {
        let mut row = self.row();
        let width = self.ui.button_width(button, false).max(72.0);
        let area = row.cut_right(width, 14.0).center(width, 34.0);
        let clicked = some && self.ui.button(("action", self.scope, label), area, None, button, Look::Normal);
        self.explain(row, label, detail);
        clicked
    }

    /// Whoever calls this has a button of his own that brings everything back, so there is none below all options.
    pub fn resets_itself(&mut self) {
        self.changed = 0;
    }

    /// Below all options: a way to those that are missing here, and back to how it was at first. Also returns where
    /// the page ends.
    pub fn finish(mut self, can_undo: bool) -> (Option<End>, f32) {
        let (changed, hidden, expert) = (self.changed, self.hidden, self.config.expert);
        let mut end = None;
        self.heading = if changed > 0 || hidden > 0 || can_undo { tr("이 탭의 옵션", "Options on this tab") } else { "" };
        if can_undo && self.action(tr("처음 값으로 돌려놓았습니다", "Everything is back to its defaults"), "", tr("되돌리기", "Undo"), true) {
            end = Some(End::Undo);
        } else if changed > 0 && !can_undo {
            let (label, detail) = if expert {
                (trf!("바꾼 옵션이 {changed}개 있습니다", "Changed options: {changed}"), "")
            } else {
                (trf!("전문가용에서 바꾼 옵션이 {changed}개 있습니다", "Changed advanced options: {changed}"), tr("초보용에서도 그대로 쓰입니다", "They also apply in the basic view"))
            };
            if self.action(&label, detail, tr("처음 값으로", "Restore defaults"), true) {
                end = Some(End::Reset);
            }
        }
        if hidden > 0 && self.action(&trf!("옵션이 {hidden}개 더 있습니다", "More options: {hidden}"), tr("전문가용에서 모두 바꿀 수 있습니다", "The advanced view shows all of them"), tr("전문가용으로", "Show advanced"), true) {
            end = Some(End::ShowAll);
        }
        (end, self.rows.y)
    }

    /// Where the page ends without anything else.
    pub fn bottom(&self) -> f32 {
        self.rows.y
    }

    /// For beginners: how many options are set that they do not see.
    pub fn changed(&self) -> usize {
        self.changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Amount, Controls};
    use crate::gfx::Canvas;
    use crate::theme::LIGHT;
    use For::{All, Experts};

    /// Three options, one of them for everyone. Returns what is shown, and what a click at the end would do.
    fn draw(config: &mut Config, reset: bool) -> (usize, usize, usize) {
        let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
        let mut state = Default::default();
        let mut ui = Ui::begin(&c, LIGHT, &mut state);
        let mut page = Page::new(&mut ui, config, Rect::new(0.0, 0.0, 600.0, 10_000.0), "test", reset);
        page.heading("보기");
        page.switch(All, "film", "", |c| &mut c.film);
        page.heading("아무것도 없는 제목");
        page.number(Experts, "time", "", &[10, 30], |n| n.to_string(), |c| &mut c.controls_time);
        page.choice(Experts, "size", "", &[("작게", Amount::Small), ("보통", Amount::Usual)], |c| &mut c.film_size);
        let style = page.ui.style;
        let rows = (page.bottom() - style.option_head) / style.option_row;
        (rows as usize, page.changed, page.hidden)
    }

    #[test]
    fn beginners_see_less_but_learn_what_is_different() {
        let mut config = Config { controls_time: 45, film: false, controls: Controls::Near, ..Config::default() };
        // What they can see themselves does not have to be counted. A heading without rows takes no room.
        assert_eq!(draw(&mut config, false), (1, 1, 2));
        config.expert = true;
        let (rows, changed, hidden) = draw(&mut config, false);
        assert_eq!((rows, changed, hidden), (3, 2, 0));

        // A reset leaves alone what is not on this page, and what beginners can change themselves.
        config.expert = false;
        assert_eq!(draw(&mut config, true), (1, 0, 2));
        assert_eq!(config, Config { film: false, controls: Controls::Near, ..Config::default() });
        config.expert = true;
        assert_eq!(draw(&mut config, true), (3, 0, 0));
        assert_eq!(config, Config { expert: true, controls: Controls::Near, ..Config::default() });
        crate::gfx::shutdown();
    }
}
