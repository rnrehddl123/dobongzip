//! The start page: Dobongsan, the usual folders and what was open lately. In the classic design it is a list like any other.

use std::path::{Path, PathBuf};

use windows::Win32::UI::Input::KeyboardAndMouse::*;

use dz_engine::lang::{many, tr, Text};
use dz_engine::trf;
use dz_engine::util::format_count;

use crate::app::{slim_title_bar, title_bar, Common, Go, BAR, SLIM};
use crate::command::{self, Facts};
use crate::config::{self, Design};
use crate::gfx::{Align, Color, Font, Rect};
use crate::mountain::{landscape, Scenery};
use crate::shelf::{menu_item, spaced, ADDRESS, CELL, LINE, TOOLS};
use crate::shell;
use crate::theme::{icon, Theme, BODY, SMALL, SMALL_STRONG, STRONG};
use crate::toolbar::{self, Hit};
use crate::tree::{kind_of, Kind};
use crate::ui::{id, Cursor, Id, Look, Menu, MenuItem, MenuResult, Ui};
use crate::window;

const CARD: f32 = 62.0;
const CHIP: f32 = 32.0;
const RECENT: f32 = 46.0;

pub struct Home {
    recent: Vec<PathBuf>,
    places: Vec<(char, Text, PathBuf)>,
    drives: Vec<PathBuf>,
    scenery: Scenery,
    menu: Option<Menu>,
    /// What the keyboard can reach in the bar with the folders, from left to right, as it was drawn last.
    quick: Vec<Id>,
}

/// Followed by one for each of the drives, in the menu of those that had no room.
const DRIVE: u32 = 1000;
const MORE_DRIVES: &str = "more-drives";
/// Between the buttons for folders and drives.
const BETWEEN: f32 = 2.0;
const REMOVE: f32 = 26.0;

/// Lets the mountains shine through a little.
fn glass(t: &Theme) -> Color {
    if t.dark { t.popup.alpha(0.72) } else { Color::WHITE.alpha(0.80) }
}

/// Name to show, and the folder it is in.
fn split(path: &Path) -> (String, String) {
    let whole = path.to_string_lossy().into_owned();
    match (path.file_name(), path.parent()) {
        (Some(name), Some(parent)) => (name.to_string_lossy().into_owned(), parent.to_string_lossy().into_owned()),
        _ => (whole, String::new()),
    }
}

/// Everything that has no picture in it gets the symbol of its own kind.
fn is_folder(name: &str) -> bool {
    !matches!(kind_of(name), Kind::Archive | Kind::Book | Kind::Paper | Kind::Video | Kind::Audio)
}

/// "C:". What a drive is called might be on a disk that sleeps, or at the other end of a network.
fn drive_label(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('\\').to_string()
}

fn row_id(row: usize) -> Id {
    id(("recent", row))
}

fn forget_id(row: usize) -> Id {
    id(("forget", row))
}

/// How many of the drives have room. If those are not all of them, the button for the others needs `more` as well.
fn drives_that_fit(room: f32, widths: &[f32], more: f32) -> usize {
    if widths.iter().sum::<f32>() <= room {
        return widths.len();
    }
    let mut left = room - more;
    widths
        .iter()
        .take_while(|width| {
            left -= **width;
            left >= 0.0
        })
        .count()
}

/// A path in as many lines as it takes. It is only broken between folders.
fn in_lines(path: &str, fits: impl Fn(&str) -> bool) -> String {
    let (mut lines, mut line) = (String::new(), String::new());
    for step in path.split_inclusive('\\') {
        if !line.is_empty() && !fits(&format!("{line}{step}")) {
            lines += &line;
            lines.push('\n');
            line.clear();
        }
        line += step;
    }
    lines + &line
}

impl Home {
    pub fn new() -> Home {
        let places = [
            (icon::DOWNLOAD, Text("다운로드", "Downloads"), shell::downloads()),
            (icon::DESKTOP, Text("바탕 화면", "Desktop"), shell::desktop()),
            (icon::PICTURE, Text("사진", "Pictures"), shell::pictures()),
            (icon::DOCUMENT, Text("문서", "Documents"), shell::documents()),
        ];
        Home {
            recent: config::recent(),
            places: places.into_iter().filter_map(|(glyph, name, path)| Some((glyph, name, path?))).collect(),
            drives: shell::drives(),
            scenery: Scenery::default(),
            menu: None,
            quick: Vec::new(),
        }
    }

    /// The list may have been cleared in the settings, or be a shorter one now.
    pub fn look_up_recent(&mut self) {
        self.recent = config::recent();
    }

    /// For drawing samples without showing what really was open lately.
    #[cfg(debug_assertions)]
    pub fn pretend(&mut self, recent: Vec<PathBuf>) {
        self.recent = recent;
    }

    #[cfg(debug_assertions)]
    pub fn pretend_drives(&mut self, drives: Vec<PathBuf>) {
        self.drives = drives;
    }

    pub fn frame(&mut self, ui: &mut Ui, common: &mut Common) -> Option<Go> {
        let mut go = None;
        let blocked = ui.is_blocked();
        ui.block(blocked || self.menu.is_some());
        if window::design() == Design::Classic {
            self.classic(ui, common, &mut go);
        } else {
            self.mountains(ui, common, &mut go);
        }
        ui.block(blocked);
        if let Some(menu) = &mut self.menu {
            match menu.frame(ui) {
                MenuResult::Open => {}
                MenuResult::Closed => self.menu = None,
                MenuResult::Chosen(command) => {
                    self.menu = None;
                    go = self.command(command);
                }
            }
        }
        go
    }

    fn command(&self, command: u32) -> Option<Go> {
        match command {
            command::OPEN_FILE => Some(Go::PickFile),
            command::PACK_FILES | command::PACK_FOLDER => Some(Go::PickSources { folder: command == command::PACK_FOLDER }),
            _ => self.drives.get(command.checked_sub(DRIVE)? as usize).cloned().map(Go::Path),
        }
    }

    /// The default design.
    fn mountains(&mut self, ui: &mut Ui, common: &mut Common, go: &mut Option<Go>) {
        let (c, t, window) = (ui.c, ui.t, ui.window());

        // The ranges move a little against each other when the mouse passes by.
        let mouse = ui.s.input.mouse;
        let lean = if window.contains(mouse) && !ui.style.static_mode { mouse.0 / window.w * 2.0 - 1.0 } else { 0.0 };
        let lean = ui.glide(id("lean"), lean, 0.9);
        let top = window.h * 0.42;
        landscape(c, &t, &mut self.scenery, Rect::new(0.0, top, window.w, window.h - top), lean, 0.0);

        title_bar(ui, common, &[], go);
        self.keys(ui, go);

        let margin = (window.w * 0.055).clamp(26.0, 64.0);
        let mut area = Rect::new(margin, BAR, window.w - 2.0 * margin, window.h - BAR - 24.0);
        let drives = area.cut_bottom(CHIP, 12.0);
        let cards = area.cut_bottom(CARD, 22.0);
        self.drive_row(ui, drives, go);
        self.place_row(ui, cards, go);

        let left = (area.w * 0.55).min(area.w - 250.0);
        let gap = 28.0;
        let welcome = Rect { w: left - gap, ..area };
        self.welcome(ui, welcome, go);
        let right = Rect::new(area.x + left, area.y + 14.0, area.w - left, area.h - 14.0);
        self.recent_list(ui, right, common, go);
    }

    fn keys(&self, ui: &mut Ui, go: &mut Option<Go>) {
        if ui.is_blocked() {
            return;
        }
        if ui.key_with(VK_LEFT, false, true) || std::mem::take(&mut ui.s.input.back) {
            *go = Some(Go::Back);
        }
        if ui.key_with(VK_RIGHT, false, true) || std::mem::take(&mut ui.s.input.forward) {
            *go = Some(Go::Forward);
        }
        if ui.key_with(VK_O, true, false) {
            *go = Some(Go::PickFile);
        }
        // Not while it is still held down from closing the viewer.
        if ui.key_ctrl_once(VK_W) {
            ui.s.close = true;
        }
        // Not while it is still held down from closing something else.
        if ui.key_once(VK_ESCAPE) {
            *go = Some(Go::Leave);
        }
    }

    fn welcome(&mut self, ui: &mut Ui, area: Rect, go: &mut Option<Go>) {
        let (c, t) = (ui.c, ui.t);
        let size = (area.w * 0.092).clamp(27.0, 40.0);
        let line = (size * 1.28).round();
        let needed = 2.0 * line + 12.0 + 44.0 + 20.0 + 40.0;
        let mut rows = Rect { y: area.y + ((area.h - needed) * 0.36).max(8.0), ..area };
        let font = Font::new(size, 800);
        c.text(rows.cut_top(line, 0.0), tr("풀고, 보고,", "Extract, view"), font, Align::Left, t.text);
        c.text(rows.cut_top(line, 12.0), tr("정리하고.", "and tidy up."), font, Align::Left, t.text);
        let text = tr("압축파일, 사진, 동영상, 전자책, PDF를 끌어다 놓으세요.\n풀지 않아도 안에 있는 사진과 동영상을 바로 볼 수 있습니다.", "Drop archives, media, books or PDFs here.\nSee what is inside without extracting.");
        c.paragraph(rows.cut_top(44.0, 20.0), text, BODY, Align::Left, t.dim, 22.0, 2);

        let mut buttons = rows.cut_top(40.0, 0.0);
        let open = buttons.cut_left(ui.button_width(tr("파일 열기", "Open file"), true) + 10.0, 10.0);
        if ui.button("open-file", open, Some(icon::FOLDER_OPEN), tr("파일 열기", "Open file"), Look::Primary) {
            *go = Some(Go::PickFile);
        }
        let create = buttons.cut_left(ui.button_width(tr("새로 압축", "New archive"), true) + 4.0, 0.0);
        if ui.button("new-archive", create, Some(icon::ZIP), tr("새로 압축", "New archive"), Look::Normal) {
            let items = vec![
                MenuItem::new(command::PACK_FILES, Some(icon::DOCUMENT), tr("파일 고르기…", "Choose files…")),
                MenuItem::new(command::PACK_FOLDER, Some(icon::FOLDER), tr("폴더 고르기…", "Choose folder…")),
            ];
            self.menu = Some(Menu::below(create, items));
        }
    }

    /// Cards that float above the mountains.
    fn place_row(&mut self, ui: &mut Ui, area: Rect, go: &mut Option<Go>) {
        const GAP: f32 = 12.0;
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let count = self.places.len().max(1) as f32;
        let width = (area.w - GAP * (count - 1.0)) / count;
        // Some fonts are wider than others, and the names are to be read in the smallest window as well.
        let widest = self.places.iter().map(|(_, name, _)| c.text_width(name.get(), STRONG)).fold(0.0, f32::max);
        let (side, gap, size) = match width - widest {
            room if room >= 73.0 => (12.0, 11.0, 38.0),
            room if room >= 62.0 => (8.0, 8.0, 38.0),
            _ => (6.0, 6.0, 28.0),
        };
        for (i, (glyph, name, path)) in self.places.iter().enumerate() {
            let rect = Rect::new(area.x + i as f32 * (width + GAP), area.y, width, area.h);
            let id = id(("place", i));
            let touch = ui.touch(id, rect);
            let (_, by_key) = ui.focusable(id, rect, style.panel);
            let hover = ui.glide(id, touch.hovered as u8 as f32, 0.16);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            let rect = rect.moved(0.0, -style.grow(2.0 * hover));
            style.shadow(c, rect.moved(0.0, 4.0), style.panel, 14.0, 0.13 + 0.08 * hover);
            c.fill(rect, style.panel, t.popup.alpha(if t.dark { 0.90 } else { 0.93 }));
            c.border(rect, style.panel, t.popup_line.mix(t.accent, hover * 0.6), style.edge(c));
            let mut row = rect.inset_xy(side, 0.0);
            let badge = row.cut_left(size, gap).center(size, size);
            c.fill(badge, style.tile, t.tint);
            c.icon(badge, *glyph, 17.0, t.accent);
            c.text(row, name.get(), STRONG, Align::Left, t.text);
            if touch.clicked || by_key {
                *go = Some(Go::Path(path.clone()));
            }
        }
    }

    fn drive_row(&mut self, ui: &mut Ui, mut area: Rect, go: &mut Option<Go>) {
        const GAP: f32 = 7.0;
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let width = ((area.w + GAP) / self.drives.len().max(1) as f32 - GAP).clamp(38.0, 58.0);
        for path in &self.drives {
            if area.w < width - 0.5 {
                break;
            }
            let label = drive_label(path);
            let rect = area.cut_left(width, GAP);
            let id = id(("drive", &label));
            let touch = ui.touch(id, rect);
            let (_, by_key) = ui.focusable(id, rect, style.control);
            let hover = ui.glide(id, touch.hovered as u8 as f32, 0.16);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            c.fill(rect, style.control, t.popup.alpha(if t.dark { 0.72 } else { 0.78 } + 0.16 * hover));
            c.border(rect, style.control, t.popup_line.mix(t.accent, hover * 0.6), style.edge(c));
            if width > 52.0 {
                let mut row = rect.inset_xy(10.0, 0.0);
                c.icon(row.cut_left(14.0, 6.0), icon::DRIVE, 13.0, t.dim);
                c.text(row, &label, SMALL_STRONG, Align::Left, t.text.fade(0.85));
            } else {
                c.text(rect, &label, SMALL_STRONG, Align::Center, t.text.fade(0.85));
            }
            if touch.clicked || by_key {
                *go = Some(Go::Path(path.clone()));
            }
        }
    }

    fn recent_list(&mut self, ui: &mut Ui, area: Rect, common: &mut Common, go: &mut Option<Go>) {
        if self.recent.is_empty() {
            return self.hints(ui, area);
        }
        let (c, t, style) = (ui.c, ui.t, ui.style);
        const HEAD: f32 = 38.0;
        let shown = self.recent.len().min((((area.h - HEAD - 8.0) / RECENT).floor()).max(1.0) as usize);
        let card = Rect { h: HEAD + shown as f32 * RECENT + 8.0, ..area };
        c.fill(card, style.dialog, glass(&t));
        c.border(card, style.dialog, t.card_line, style.edge(c));
        let mut rows = card.inset_xy(8.0, 0.0);
        let mut head = rows.cut_top(HEAD, 0.0).inset_xy(10.0, 0.0);
        let clear = c.text_width(tr("모두 지우기", "Clear all"), SMALL);
        let link = head.cut_right(clear, 0.0);
        if ui.link("clear-recent", link.x, link.y + 2.0, link.h, tr("모두 지우기", "Clear all"), SMALL) {
            config::clear_recent();
            self.recent.clear();
            return;
        }
        c.text(Rect { y: head.y + 2.0, ..head }, tr("최근에 연 것", "Recently opened"), SMALL_STRONG, Align::Left, t.dim);

        let mut forget = None;
        for (i, path) in self.recent.iter().enumerate().take(shown) {
            let rect = rows.cut_top(RECENT, 0.0);
            let row_id = row_id(i);
            let remove = Rect::new(rect.right() - 36.0, rect.cy() - 14.0, 28.0, 28.0);
            let over = ui.is_over(rect);
            let touch = ui.touch(row_id, rect);
            let (_, by_key) = ui.focusable(row_id, rect, style.control);
            let hover = ui.glide(row_id, over as u8 as f32, 0.12);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            c.fill(rect, style.control, t.hover.fade(hover));
            let (name, folder) = split(path);
            let mut row = rect.inset_xy(10.0, 0.0);
            let slot = row.cut_left(24.0, 12.0);
            common.icons.draw(c, &t, slot.center(24.0, 24.0), &name, is_folder(&name), 1.0);
            row.w -= 30.0 * hover;
            let mut lines = row.center(row.w, 37.0);
            c.text(lines.cut_top(19.0, 0.0), &name, BODY, Align::Left, t.text);
            c.text(lines, &folder, SMALL, Align::Left, t.faint);
            if touch.clicked || by_key {
                *go = Some(Go::Path(path.clone()));
            }
            if over && ui.icon_button(("forget", i), remove, icon::CANCEL, tr("목록에서 지우기", "Remove from list"), true) {
                forget = Some(path.clone());
            }
        }
        if let Some(path) = forget {
            config::forget_recent(&path);
            self.recent.retain(|p| *p != path);
            ui.s.animating = true;
        }
    }

    /// Before there is anything to list: what this program is good at.
    fn hints(&self, ui: &mut Ui, area: Rect) {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let hints = [
            (icon::TRASH, tr("풀고 삭제", "Extract and delete"), tr("다 풀리면 압축파일은 알아서 휴지통으로", "Extracted archives go to the Recycle Bin by themselves")),
            (icon::PICTURE, tr("사진과 동영상 바로 보기", "Pictures and videos at once"), tr("압축을 풀지 않고 넘겨 보고 재생합니다", "Browse and play them without extracting")),
            (icon::BOOK, tr("책 읽기", "Read books"), tr("만화책과 전자책은 열면 바로 펼쳐집니다", "Comics and e-books open right on their pages")),
            (icon::FOLDER, tr("폴더처럼 드나들기", "Browse like folders"), tr("압축 속 압축까지 그대로 열립니다", "Even archives inside archives just open")),
        ];
        let height = 66.0;
        let card = Rect { h: (hints.len() as f32 * height + 20.0).min(area.h), ..area };
        c.fill(card, style.dialog, glass(&t));
        c.border(card, style.dialog, t.card_line, style.edge(c));
        let mut rows = card.inset_xy(18.0, 10.0);
        for (glyph, title, detail) in hints {
            if rows.h < height - 1.0 {
                break;
            }
            let mut row = rows.cut_top(height, 0.0);
            let badge = row.cut_left(36.0, 14.0).center(36.0, 36.0);
            c.fill(badge, style.tile, t.tint);
            c.icon(badge, glyph, 16.0, t.accent);
            let mut lines = row.center(row.w, 40.0);
            c.text(lines.cut_top(21.0, 0.0), title, STRONG, Align::Left, t.text);
            c.text(lines, detail, SMALL, Align::Left, t.dim);
        }
    }
}

/// The classic design: the same bars as those of a folder, with what was open lately as the list.
impl Home {
    fn classic(&mut self, ui: &mut Ui, common: &mut Common, go: &mut Option<Go>) {
        let (c, t, window, edge) = (ui.c, ui.t, ui.window(), ui.style.edge(ui.c));
        slim_title_bar(ui, common, None, go);
        self.classic_keys(ui, go);
        let mut area = Rect::new(0.0, SLIM, window.w, window.h - SLIM);
        let tools = area.cut_top(TOOLS, 0.0);
        let quick = area.cut_top(ADDRESS, 0.0);
        let status = area.cut_bottom(LINE, 0.0);
        c.fill(area, 0.0, t.card);
        for y in [tools.y, quick.bottom(), status.y] {
            c.fill(Rect::new(0.0, c.snap(y), window.w, edge), 0.0, t.text.fade(0.14));
        }
        match toolbar::toolbar(ui, tools.inset_xy(8.0, 0.0), &toolbar::standard(&Facts::HOME)) {
            Some(Hit::Run(command)) => *go = self.command(command),
            // There is only one that opens anything here.
            Some(Hit::Menu(_, below)) => self.pack_menu(below),
            Some(Hit::Rest(below, rest)) => {
                self.menu = Some(Menu::below(below, spaced(rest.into_iter().map(|command| menu_item(&Facts::HOME, command, None, "")))));
            }
            None => {}
        }
        self.quick_bar(ui, quick.inset_xy(8.0, 3.0), common, go);
        if self.recent.is_empty() {
            self.guidance(ui, area, common.config.is_secret(), go);
        } else {
            self.table(ui, area, common, go);
        }
        self.status_bar(ui, status.inset_xy(10.0, 0.0), common.config.is_secret());
    }

    fn pack_menu(&mut self, below: Rect) {
        let item = |command, glyph, hint| menu_item(&Facts::HOME, command, Some(glyph), hint);
        self.menu = Some(Menu::below(below, vec![item(command::PACK_FILES, icon::DOCUMENT, "Ctrl+N"), item(command::PACK_FOLDER, icon::FOLDER, "")]));
    }

    /// The usual folders, and as many of the drives as there is room for.
    fn quick_bar(&mut self, ui: &mut Ui, mut row: Rect, common: &Common, go: &mut Option<Go>) {
        const ARROW: f32 = 14.0;
        let (c, t, edge) = (ui.c, ui.t, ui.style.edge(ui.c));
        let mut stops = Vec::new();
        if common.back || common.forward {
            for (key, glyph, tip, enabled) in [
                ("back", icon::BACK, tr("뒤로 (Alt+←)", "Back (Alt+←)"), common.back),
                ("forward", icon::FORWARD, tr("앞으로 (Alt+→)", "Forward (Alt+→)"), common.forward),
            ] {
                if ui.icon_button(key, row.cut_left(28.0, 1.0), glyph, tip, enabled) {
                    *go = Some(if key == "back" { Go::Back } else { Go::Forward });
                }
                if enabled {
                    stops.push(id(key));
                }
            }
            row.cut_left(5.0, 0.0);
        }
        let width = |label: &str| c.text_width(label, BODY).ceil() + 36.0;
        for (i, (glyph, name, path)) in self.places.iter().enumerate() {
            let rect = row.cut_left(width(name.get()), BETWEEN);
            stops.push(id(("place", i)));
            if flat_button(ui, id(("place", i)), rect, *glyph, name.get(), false, &path.to_string_lossy()) {
                *go = Some(Go::Path(path.clone()));
            }
        }
        if !self.drives.is_empty() {
            let line = row.cut_left(9.0, 0.0);
            c.fill(Rect::new(c.snap(line.x + 3.0), line.y + 4.0, edge, line.h - 8.0), 0.0, t.text.fade(0.16));
        }
        let labels: Vec<String> = self.drives.iter().map(|path| drive_label(path)).collect();
        let widths: Vec<f32> = labels.iter().map(|label| width(label) + BETWEEN).collect();
        let others = tr("드라이브", "Drives");
        let more = width(others) + ARROW;
        let shown = drives_that_fit(row.w + BETWEEN, &widths, more);
        for ((path, label), width) in self.drives.iter().zip(&labels).zip(&widths).take(shown) {
            let rect = row.cut_left(width - BETWEEN, BETWEEN);
            stops.push(id(("drive", label)));
            if flat_button(ui, id(("drive", label)), rect, icon::DRIVE, label, false, "") {
                *go = Some(Go::Path(path.clone()));
            }
        }
        if shown < labels.len() {
            let (key, rect) = (id(MORE_DRIVES), row.cut_left(more, 0.0));
            stops.push(key);
            let by_arrow = ui.is_focused(key) && ui.key(VK_DOWN);
            if flat_button(ui, key, rect, icon::DRIVE, others, true, "") || by_arrow {
                let items = labels.iter().enumerate().skip(shown).map(|(i, label)| MenuItem::new(DRIVE + i as u32, Some(icon::DRIVE), label));
                self.menu = Some(Menu::below(rect, items.collect()));
            }
        }
        self.quick = stops;
    }

    /// What was open lately. There are never more than a few, so all of them have room even in the smallest window.
    fn table(&mut self, ui: &mut Ui, mut area: Rect, common: &mut Common, go: &mut Option<Go>) {
        let (c, t, edge) = (ui.c, ui.t, ui.style.edge(ui.c));
        let name_width = (area.w * 0.38).max(180.0);
        let mut head = area.cut_top(LINE, 0.0);
        c.fill(head, 0.0, t.text.fade(0.035));
        c.fill(Rect::new(head.x, c.snap(head.bottom()) - edge, head.w, edge), 0.0, t.text.fade(0.14));
        c.fill(Rect::new(c.snap(area.x + name_width), head.y, edge, area.bottom() - head.y), 0.0, t.text.fade(0.08));
        c.text(head.cut_left(name_width, 0.0).inset_xy(CELL, 0.0), tr("이름", "Name"), SMALL, Align::Left, t.dim);
        let label = tr("모두 지우기", "Clear all");
        let clear = head.cut_right(c.text_width(label, SMALL).ceil() + 2.0 * CELL, 0.0).inset_xy(CELL, 0.0);
        c.text(head.inset_xy(CELL, 0.0), tr("위치", "Location"), SMALL, Align::Left, t.dim);
        if ui.link("clear-recent", clear.x, clear.y, clear.h, label, SMALL) {
            config::clear_recent();
            self.recent.clear();
            ui.s.animating = true;
            return;
        }

        let mut forget = None;
        for (i, path) in self.recent.iter().enumerate().take((area.h / LINE) as usize) {
            let rect = area.cut_top(LINE, 0.0);
            let (row_id, forget_id) = (row_id(i), forget_id(i));
            let touch = ui.touch(row_id, rect);
            // The ring around it stays within the row.
            let (has_focus, by_key) = ui.focusable(row_id, rect.inset(4.0), 0.0);
            let is_lit = ui.is_over(rect) || has_focus || ui.is_focused(forget_id);
            if is_lit {
                c.fill(rect, 0.0, t.hover);
            }
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            let (name, folder) = split(path);
            let mut row = rect;
            let mut first = row.cut_left(name_width, 0.0).inset_xy(CELL, 0.0);
            let last = row.cut_right(REMOVE, 0.0);
            let around = first;
            common.icons.draw(c, &t, first.cut_left(20.0, 7.0).center(18.0, 18.0), &name, is_folder(&name), 1.0);
            c.text(first, &name, BODY, Align::Left, t.text);
            c.text(row.inset_xy(CELL, 0.0), &folder, SMALL, Align::Left, t.dim);
            let room = ui.window().w - 40.0;
            ui.tip(row_id, around, touch.hovered, &in_lines(&path.to_string_lossy(), |line| c.text_width(line, SMALL) <= room));
            if touch.clicked || by_key {
                *go = Some(Go::Path(path.clone()));
            }
            if is_lit && ui.icon_button(("forget", i), last.center(22.0, 22.0), icon::CANCEL, tr("목록에서 지우기 (Delete)", "Remove from list (Delete)"), true) {
                forget = Some(i);
            }
        }
        if let Some(row) = forget {
            self.forget(ui, row);
        }
    }

    /// The keyboard stays at the same place in the list, where the next one is now.
    fn forget(&mut self, ui: &mut Ui, row: usize) {
        config::forget_recent(&self.recent.remove(row));
        let was_there = ui.is_focused(row_id(row)) || ui.is_focused(forget_id(row));
        let is_gone = ui.is_focused(row_id(self.recent.len()));
        if was_there || is_gone {
            let row = if was_there { row } else { self.recent.len() };
            ui.s.focus = self.recent.len().checked_sub(1).map(|last| row_id(row.min(last)));
        }
        ui.s.animating = true;
    }

    /// Before there is anything to list.
    fn guidance(&mut self, ui: &mut Ui, area: Rect, is_secret: bool, go: &mut Option<Go>) {
        let (c, t) = (ui.c, ui.t);
        let (glyph, title, detail) = if is_secret {
            (icon::EYE_OFF, tr("기록을 남기지 않는 중입니다", "No records are being kept"), tr("여기서 여는 파일은 이 목록에 남지 않습니다", "Files you open now do not appear in this list"))
        } else {
            (icon::FOLDER_OPEN, tr("최근에 연 파일이 여기에 나타납니다", "Files you open appear here"), tr("창에 끌어다 놓아도 열립니다", "You can also drop them onto this window"))
        };
        let mut rows = area.center(area.w - 40.0, 158.0);
        c.icon(rows.cut_top(36.0, 14.0), glyph, 32.0, t.faint);
        c.text(rows.cut_top(24.0, 0.0), title, STRONG, Align::Center, t.text);
        c.text(rows.cut_top(22.0, 28.0), detail, SMALL, Align::Center, t.dim);
        let labels = [tr("파일 열기", "Open file"), tr("새로 압축", "New archive")];
        let widths = labels.map(|label| ui.button_width(label, true));
        let mut buttons = rows.center(widths[0] + 8.0 + widths[1], 34.0);
        if ui.button("open-file", buttons.cut_left(widths[0], 8.0), Some(icon::FOLDER_OPEN), labels[0], Look::Primary) {
            *go = Some(Go::PickFile);
        }
        if ui.button("new-archive", buttons, Some(icon::ZIP), labels[1], Look::Normal) {
            self.pack_menu(buttons);
        }
    }

    fn status_bar(&self, ui: &mut Ui, mut row: Rect, is_secret: bool) {
        let (c, t) = (ui.c, ui.t);
        if is_secret {
            let label = tr("기록 안 함", "No records");
            c.text(row.cut_right(c.text_width(label, SMALL).ceil(), 6.0), label, SMALL, Align::Left, t.dim);
            c.icon(row.cut_right(14.0, 12.0), icon::EYE_OFF, 12.0, t.dim);
        }
        let count = self.recent.len() as u64;
        c.text(row, &trf!("최근 항목 {}개", format_count(count); "{}", many(count, "recent item")), SMALL, Align::Left, t.dim);
    }

    fn classic_keys(&mut self, ui: &mut Ui, go: &mut Option<Go>) {
        if ui.is_blocked() || !ui.s.input.composing.is_empty() {
            return;
        }
        if ui.key_with(VK_N, true, false) {
            *go = self.command(command::PACK_FILES);
        }
        let list = if self.recent.is_empty() { id("open-file") } else { row_id(0) };
        let in_tools = toolbar::has_keyboard(ui, &toolbar::standard(&Facts::HOME));
        let in_quick = self.quick.iter().position(|stop| ui.is_focused(*stop));
        let bars = [toolbar::tool_id(command::OPEN_FILE), self.quick.first().copied().unwrap_or(list), list];
        let bar = if in_tools { 0 } else if in_quick.is_some() { 1 } else { 2 };
        let mut to = None;
        if ui.key_shift(VK_F6) {
            to = Some(bars[(bar + 2) % 3]);
        } else if ui.key(VK_F6) {
            to = Some(bars[(bar + 1) % 3]);
        } else if bar < 2 && ui.key_once(VK_ESCAPE) {
            to = Some(list);
        }
        if let Some(at) = in_quick {
            let last = self.quick.len() - 1;
            for (key, next) in [(VK_LEFT, at.saturating_sub(1)), (VK_RIGHT, (at + 1).min(last)), (VK_HOME, 0), (VK_END, last)] {
                if ui.key(key) {
                    to = Some(self.quick[next]);
                }
            }
            // The last button may open a menu with it.
            if !ui.is_focused(id(MORE_DRIVES)) && ui.key(VK_DOWN) {
                to = Some(list);
            }
        }
        if bar == 2 && !self.recent.is_empty() {
            let last = self.recent.len() - 1;
            let at = (0..=last).find(|row| ui.is_focused(row_id(*row)) || ui.is_focused(forget_id(*row)));
            for (key, next) in [(VK_UP, at.map_or(0, |at| at.saturating_sub(1))), (VK_DOWN, at.map_or(0, |at| (at + 1).min(last))), (VK_HOME, 0), (VK_END, last)] {
                if ui.key(key) {
                    to = Some(row_id(next));
                }
            }
            if let Some(row) = at.filter(|_| ui.key_once(VK_DELETE)) {
                self.forget(ui, row);
            }
        }
        if to.is_some() {
            (ui.s.focus, ui.s.focus_ring, ui.s.animating) = (to, true, true);
        }
        self.keys(ui, go);
    }
}

/// A button without a ground of its own until the mouse is over it. The arrow says that it opens a menu.
fn flat_button(ui: &mut Ui, id: Id, rect: Rect, glyph: char, label: &str, has_menu: bool, tip: &str) -> bool {
    let (c, t, radius) = (ui.c, ui.t, ui.style.control);
    let touch = ui.touch(id, rect);
    let (_, by_key) = ui.focusable(id, rect, radius);
    if touch.hovered {
        ui.s.cursor = Cursor::Hand;
        c.fill(rect, radius, if touch.held { t.press } else { t.hover });
    }
    let mut row = rect.inset_xy(8.0, 0.0);
    c.icon(row.cut_left(14.0, 6.0), glyph, 13.0, t.accent);
    if has_menu {
        c.icon(row.cut_right(8.0, 0.0), icon::SORT_DOWN, 8.0, t.dim);
    }
    c.text(row, label, BODY, Align::Left, t.text);
    ui.tip(id, rect, touch.hovered, tip);
    touch.clicked || by_key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::gfx::{self, Canvas};
    use crate::theme::DARK;
    use crate::ui::{Key, State};

    #[test]
    fn as_many_drives_as_there_is_room_for() {
        let widths = [50.0; 4];
        for (room, expected) in [(500.0, 4), (200.0, 4), (199.0, 2), (180.0, 2), (179.0, 1), (130.0, 1), (129.0, 0), (80.0, 0), (0.0, 0)] {
            assert_eq!(drives_that_fit(room, &widths, 80.0), expected, "{room}");
        }
        assert_eq!((drives_that_fit(0.0, &[], 80.0), drives_that_fit(50.0, &[50.0], 80.0), drives_that_fit(49.0, &[50.0], 80.0)), (0, 1, 0));
        // None comes after one that has no room, or they would be in another order in the menu.
        assert_eq!(drives_that_fit(150.0, &[60.0, 90.0, 10.0], 80.0), 1);
    }

    #[test]
    fn a_long_path_is_broken_between_folders() {
        let lines = |path: &str, most: usize| in_lines(path, |line| line.chars().count() <= most);
        assert_eq!(lines(r"C:\사진\가을.zip", 40), r"C:\사진\가을.zip");
        assert_eq!(lines(r"C:\사진\가을.zip", 6), "C:\\사진\\\n가을.zip");
        // A name stays in one piece however long it is.
        assert_eq!(lines(r"C:\아주 긴 이름을 가진 폴더\a", 5), "C:\\\n아주 긴 이름을 가진 폴더\\\na");
        assert_eq!(lines("", 5), "");
    }

    /// A start page of the classic design that knows nothing of this computer.
    struct Page {
        home: Home,
        common: Common,
        canvas: Canvas,
        state: State,
        _com: shell::ShellThread,
    }

    impl Page {
        fn new(recent: &[&str], config: Config) -> Page {
            window::set_design(Design::Classic);
            let _com = shell::ShellThread::new();
            let mut home = Home::new();
            home.recent = recent.iter().map(PathBuf::from).collect();
            home.drives = vec![r"C:\".into(), r"D:\".into()];
            home.places = vec![(icon::DOWNLOAD, Text("다운로드", "Downloads"), r"Q:\받은 파일".into())];
            let mut state = State::default();
            state.style = Design::Classic.style();
            let mut page = Page { home, common: Common::sample(config), canvas: Canvas::offscreen(640.0, 470.0, 1.0).unwrap(), state, _com };
            page.frame();
            page
        }

        fn frame(&mut self) -> Option<Go> {
            let mut ui = Ui::begin(&self.canvas, DARK, &mut self.state);
            let go = self.home.frame(&mut ui, &mut self.common);
            ui.end();
            go
        }

        fn press(&mut self, code: VIRTUAL_KEY, ctrl: bool, shift: bool) -> Option<Go> {
            self.state.input.keys.push(Key { code: code.0, ctrl, shift, alt: false, again: false });
            self.frame()
        }

        fn key(&mut self, code: VIRTUAL_KEY) -> Option<Go> {
            self.press(code, false, false)
        }

        /// The row that has the keyboard.
        fn row(&self) -> Option<usize> {
            (0..9).find(|row| self.state.focus == Some(row_id(*row)))
        }
    }

    impl Drop for Page {
        fn drop(&mut self) {
            window::set_design(Design::Default);
        }
    }

    const RECENT_FILES: [&str; 3] = [r"Q:\a\가.zip", r"Q:\b\나.zip", r"Q:\c"];

    #[test]
    fn arrow_keys_stop_at_the_ends_of_the_table() {
        let mut page = Page::new(&RECENT_FILES, Config::default());
        assert_eq!(page.state.focus, None);
        let mut rows = |keys: &[VIRTUAL_KEY]| keys.iter().map(|key| (page.key(*key).is_none(), page.row()).1.unwrap()).collect::<Vec<_>>();
        assert_eq!(rows(&[VK_DOWN, VK_DOWN, VK_DOWN, VK_DOWN, VK_UP, VK_UP, VK_UP]), [0, 1, 2, 2, 1, 0, 0]);
        assert_eq!(rows(&[VK_END, VK_HOME, VK_END]), [2, 0, 2]);
        assert!(matches!(page.key(VK_RETURN), Some(Go::Path(path)) if path.as_os_str() == RECENT_FILES[2]));
        // From the button at the end of the row, it goes on from that row.
        page.key(VK_HOME);
        page.key(VK_TAB);
        assert_eq!(page.state.focus, Some(forget_id(0)));
        page.key(VK_DOWN);
        assert_eq!(page.row(), Some(1));
        drop(page);
        gfx::shutdown();
    }

    /// It may be held down since it has closed something else.
    #[test]
    fn holding_escape_does_not_lead_out_of_the_start_page() {
        for design in [Design::Classic, Design::Default] {
            let mut page = Page::new(&RECENT_FILES, Config::default());
            window::set_design(design);
            page.state.style = design.style();
            let mut press = |again| {
                page.state.input.keys.push(Key { code: VK_ESCAPE.0, ctrl: false, shift: false, alt: false, again });
                page.frame()
            };
            assert!(press(true).is_none() && press(true).is_none(), "{design:?}");
            assert!(matches!(press(false), Some(Go::Leave)), "{design:?}");
            drop(page);
        }
        gfx::shutdown();
    }

    #[test]
    fn whoever_forgets_the_last_row_goes_on_with_the_one_above() {
        let mut page = Page::new(&RECENT_FILES, Config::default());
        // Without a row that has the keyboard, nobody knows which one is meant.
        page.key(VK_DELETE);
        assert_eq!(page.home.recent.len(), 3);
        page.key(VK_DOWN);
        page.key(VK_DELETE);
        assert_eq!((page.home.recent.clone(), page.row()), (RECENT_FILES[1..].iter().map(PathBuf::from).collect(), Some(0)));
        page.key(VK_END);
        page.key(VK_DELETE);
        assert_eq!((page.home.recent.clone(), page.row()), (vec![PathBuf::from(RECENT_FILES[1])], Some(0)));
        page.key(VK_DELETE);
        assert!(page.home.recent.is_empty() && page.state.focus.is_none());
        page.key(VK_DELETE);
        // There are two buttons now, and the keyboard finds them.
        page.press(VK_F6, false, true);
        page.press(VK_F6, false, true);
        page.key(VK_ESCAPE);
        assert_eq!(page.state.focus, Some(id("open-file")));
        assert!(matches!(page.key(VK_RETURN), Some(Go::PickFile)));
        drop(page);
        gfx::shutdown();
    }

    #[test]
    fn what_was_open_before_is_still_there_without_records() {
        let mut page = Page::new(&RECENT_FILES, Config { no_records: true, ..Config::default() });
        assert!(page.common.config.is_secret());
        page.key(VK_DOWN);
        assert!(matches!(page.key(VK_RETURN), Some(Go::Path(path)) if path.as_os_str() == RECENT_FILES[0]));
        // It can be removed as well.
        page.key(VK_DELETE);
        assert_eq!(page.home.recent.len(), 2);
        drop(page);
        gfx::shutdown();
    }

    #[test]
    fn keys_go_from_bar_to_bar() {
        let mut page = Page::new(&RECENT_FILES, Config::default());
        let bars = [toolbar::tool_id(command::OPEN_FILE), id(("place", 0usize)), row_id(0)];
        for focus in bars {
            page.key(VK_F6);
            assert_eq!(page.state.focus, Some(focus));
        }
        for focus in [bars[1], bars[0], bars[2]] {
            page.press(VK_F6, false, true);
            assert_eq!(page.state.focus, Some(focus));
        }
        // Along the folders and drives, and down to the list.
        page.press(VK_F6, false, true);
        for (key, focus) in [(VK_RIGHT, id(("drive", "C:"))), (VK_END, id(("drive", "D:"))), (VK_RIGHT, id(("drive", "D:"))), (VK_LEFT, id(("drive", "C:"))), (VK_HOME, bars[1]), (VK_DOWN, bars[2])] {
            page.key(key);
            assert_eq!(page.state.focus, Some(focus));
        }
        // Escape leads to the list first.
        page.key(VK_F6);
        assert!(page.key(VK_ESCAPE).is_none() && page.row() == Some(0));
        assert!(matches!(page.key(VK_ESCAPE), Some(Go::Leave)));

        assert!(matches!(page.press(VK_O, true, false), Some(Go::PickFile)));
        assert!(matches!(page.press(VK_N, true, false), Some(Go::PickSources { folder: false })));
        // While a syllable is being written, keys mean something else.
        page.state.input.composing = "ㅎ".into();
        assert!(page.press(VK_O, true, false).is_none() && page.press(VK_F6, false, false).is_none() && page.row() == Some(0));
        page.state.input.composing.clear();

        // Drives without room are in a menu.
        page.home.drives = ('C'..='Z').map(|letter| format!(r"{letter}:\").into()).collect();
        page.frame();
        page.state.focus = Some(id(MORE_DRIVES));
        page.key(VK_DOWN);
        assert!(page.home.menu.is_some());
        page.key(VK_UP);
        assert!(matches!(page.key(VK_RETURN), Some(Go::Path(path)) if path.as_os_str() == r"Z:\"));
        drop(page);
        gfx::shutdown();
    }

    /// Whoever types faster than the window comes up must not bring it down.
    #[test]
    fn keys_may_come_before_the_first_frame() {
        let canvas = Canvas::offscreen(640.0, 470.0, 1.0).unwrap();
        for code in [VK_DOWN, VK_UP, VK_HOME, VK_END, VK_LEFT, VK_RIGHT, VK_DELETE, VK_ESCAPE, VK_F6, VK_RETURN] {
            for recent in [&RECENT_FILES[..], &[]] {
                let (mut home, mut state) = (Home::new(), State::default());
                home.recent = recent.iter().map(PathBuf::from).collect();
                state.input.keys = vec![Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }];
                home.classic_keys(&mut Ui::begin(&canvas, DARK, &mut state), &mut None);
            }
        }
        drop(canvas);
        gfx::shutdown();
    }
}
