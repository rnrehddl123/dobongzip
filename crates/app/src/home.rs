//! The start page: Dobongsan, the usual folders and what was open lately.

use std::path::{Path, PathBuf};

use windows::Win32::UI::Input::KeyboardAndMouse::*;

use dz_engine::lang::{tr, Text};

use crate::app::{title_bar, Common, Go, BAR};
use crate::config;
use crate::gfx::{Align, Color, Font, Rect};
use crate::mountain::{landscape, Scenery};
use crate::shell;
use crate::theme::{icon, Theme, BODY, SMALL, SMALL_STRONG, STRONG};
use crate::tree::{kind_of, Kind};
use crate::ui::{id, Cursor, Look, Menu, MenuItem, MenuResult, Ui};

const CARD: f32 = 62.0;
const CHIP: f32 = 32.0;
const RECENT: f32 = 46.0;

pub struct Home {
    recent: Vec<PathBuf>,
    places: Vec<(char, Text, PathBuf)>,
    drives: Vec<PathBuf>,
    scenery: Scenery,
    menu: Option<Menu>,
}

const PICK_FILES: u32 = 1;
const PICK_FOLDER: u32 = 2;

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

    pub fn frame(&mut self, ui: &mut Ui, common: &mut Common) -> Option<Go> {
        let mut go = None;
        let blocked = ui.is_blocked();
        ui.block(blocked || self.menu.is_some());
        let (c, t, window) = (ui.c, ui.t, ui.window());

        // The ranges move a little against each other when the mouse passes by.
        let mouse = ui.s.input.mouse;
        let lean = if window.contains(mouse) { mouse.0 / window.w * 2.0 - 1.0 } else { 0.0 };
        let lean = ui.glide(id("lean"), lean, 0.9);
        let top = window.h * 0.42;
        landscape(c, &t, &mut self.scenery, Rect::new(0.0, top, window.w, window.h - top), lean, 0.0);

        title_bar(ui, common, &[], &mut go);
        self.keys(ui, &mut go);

        let margin = (window.w * 0.055).clamp(26.0, 64.0);
        let mut area = Rect::new(margin, BAR, window.w - 2.0 * margin, window.h - BAR - 24.0);
        let drives = area.cut_bottom(CHIP, 12.0);
        let cards = area.cut_bottom(CARD, 22.0);
        self.drive_row(ui, drives, &mut go);
        self.place_row(ui, cards, &mut go);

        let left = (area.w * 0.55).min(area.w - 250.0);
        let gap = 28.0;
        let welcome = Rect { w: left - gap, ..area };
        self.welcome(ui, welcome, &mut go);
        let right = Rect::new(area.x + left, area.y + 14.0, area.w - left, area.h - 14.0);
        self.recent_list(ui, right, common, &mut go);

        ui.block(blocked);
        if let Some(menu) = &mut self.menu {
            match menu.frame(ui) {
                MenuResult::Open => {}
                MenuResult::Closed => self.menu = None,
                MenuResult::Chosen(command) => {
                    self.menu = None;
                    common.ask_outside(ui, move |hwnd| {
                        let sources = if command == PICK_FOLDER {
                            shell::pick_folder(hwnd, tr("압축할 폴더 고르기", "Choose a folder to compress"), None).into_iter().collect()
                        } else {
                            shell::pick_files(hwnd, tr("압축할 파일 고르기", "Choose files to compress"), false, None)
                        };
                        (!sources.is_empty()).then_some(Go::Compress(sources))
                    });
                }
            }
        }
        go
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
        if ui.key_with(VK_W, true, false) {
            ui.s.close = true;
        }
        if ui.key(VK_ESCAPE) {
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
                MenuItem::new(PICK_FILES, Some(icon::DOCUMENT), tr("파일 고르기…", "Choose files…")),
                MenuItem::new(PICK_FOLDER, Some(icon::FOLDER), tr("폴더 고르기…", "Choose folder…")),
            ];
            self.menu = Some(Menu::below(create, items));
        }
    }

    /// Cards that float above the mountains.
    fn place_row(&mut self, ui: &mut Ui, area: Rect, go: &mut Option<Go>) {
        const GAP: f32 = 12.0;
        let (c, t) = (ui.c, ui.t);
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
            let (_, by_key) = ui.focusable(id, rect, 13.0);
            let hover = ui.glide(id, touch.hovered as u8 as f32, 0.16);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            let rect = rect.moved(0.0, -2.0 * hover);
            c.shadow(rect.moved(0.0, 4.0), 13.0, 14.0, 0.13 + 0.08 * hover);
            c.fill(rect, 13.0, t.popup.alpha(if t.dark { 0.90 } else { 0.93 }));
            c.border(rect, 13.0, t.popup_line.mix(t.accent, hover * 0.6), 1.0);
            let mut row = rect.inset_xy(side, 0.0);
            let badge = row.cut_left(size, gap).center(size, size);
            c.fill(badge, 10.0, t.tint);
            c.icon(badge, *glyph, 17.0, t.accent);
            c.text(row, name.get(), STRONG, Align::Left, t.text);
            if touch.clicked || by_key {
                *go = Some(Go::Path(path.clone()));
            }
        }
    }

    fn drive_row(&mut self, ui: &mut Ui, mut area: Rect, go: &mut Option<Go>) {
        const GAP: f32 = 7.0;
        let (c, t) = (ui.c, ui.t);
        let width = ((area.w + GAP) / self.drives.len().max(1) as f32 - GAP).clamp(38.0, 58.0);
        for path in &self.drives {
            if area.w < width - 0.5 {
                break;
            }
            let label = path.to_string_lossy().trim_end_matches('\\').to_string();
            let rect = area.cut_left(width, GAP);
            let id = id(("drive", &label));
            let touch = ui.touch(id, rect);
            let (_, by_key) = ui.focusable(id, rect, 9.0);
            let hover = ui.glide(id, touch.hovered as u8 as f32, 0.16);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            c.fill(rect, 9.0, t.popup.alpha(if t.dark { 0.72 } else { 0.78 } + 0.16 * hover));
            c.border(rect, 9.0, t.popup_line.mix(t.accent, hover * 0.6), 1.0);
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
        let (c, t) = (ui.c, ui.t);
        const HEAD: f32 = 38.0;
        let shown = self.recent.len().min((((area.h - HEAD - 8.0) / RECENT).floor()).max(1.0) as usize);
        let card = Rect { h: HEAD + shown as f32 * RECENT + 8.0, ..area };
        c.fill(card, 14.0, glass(&t));
        c.border(card, 14.0, t.card_line, 1.0);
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
            let row_id = id(("recent", i));
            let remove = Rect::new(rect.right() - 36.0, rect.cy() - 14.0, 28.0, 28.0);
            let over = ui.is_over(rect);
            let touch = ui.touch(row_id, rect);
            let (_, by_key) = ui.focusable(row_id, rect, 9.0);
            let hover = ui.glide(row_id, over as u8 as f32, 0.12);
            if touch.hovered {
                ui.s.cursor = Cursor::Hand;
            }
            c.fill(rect, 9.0, t.hover.fade(hover));
            let (name, folder) = split(path);
            let mut row = rect.inset_xy(10.0, 0.0);
            let slot = row.cut_left(24.0, 12.0);
            let is_folder = !matches!(kind_of(&name), Kind::Archive | Kind::Book | Kind::Paper | Kind::Video);
            common.icons.draw(c, &t, slot.center(24.0, 24.0), &name, is_folder, 1.0);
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
        let (c, t) = (ui.c, ui.t);
        let hints = [
            (icon::TRASH, tr("풀고 삭제", "Extract and delete"), tr("다 풀리면 압축파일은 알아서 휴지통으로", "Extracted archives go to the Recycle Bin by themselves")),
            (icon::PICTURE, tr("사진과 동영상 바로 보기", "Pictures and videos at once"), tr("압축을 풀지 않고 넘겨 보고 재생합니다", "Browse and play them without extracting")),
            (icon::BOOK, tr("책 읽기", "Read books"), tr("만화책과 전자책은 열면 바로 펼쳐집니다", "Comics and e-books open right on their pages")),
            (icon::FOLDER, tr("폴더처럼 드나들기", "Browse like folders"), tr("압축 속 압축까지 그대로 열립니다", "Even archives inside archives just open")),
        ];
        let height = 66.0;
        let card = Rect { h: (hints.len() as f32 * height + 20.0).min(area.h), ..area };
        c.fill(card, 14.0, glass(&t));
        c.border(card, 14.0, t.card_line, 1.0);
        let mut rows = card.inset_xy(18.0, 10.0);
        for (glyph, title, detail) in hints {
            if rows.h < height - 1.0 {
                break;
            }
            let mut row = rows.cut_top(height, 0.0);
            let badge = row.cut_left(36.0, 14.0).center(36.0, 36.0);
            c.fill(badge, 10.0, t.tint);
            c.icon(badge, glyph, 16.0, t.accent);
            let mut lines = row.center(row.w, 40.0);
            c.text(lines.cut_top(21.0, 0.0), title, STRONG, Align::Left, t.text);
            c.text(lines, detail, SMALL, Align::Left, t.dim);
        }
    }
}
