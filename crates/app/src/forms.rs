//! Dialogs on top of the main window.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use dz_engine::extract::Layout;
use dz_engine::lang::{many, named, tr};
use dz_engine::trf;
use dz_engine::names;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::{Common, Go};
use crate::compress::{draw_ground, CompressForm, TOP};
use crate::config::{self, Config, NewFolder, WindowSize};
use crate::convertform::ConvertForm;
use crate::gfx::{Align, Rect};
use crate::infoform::InfoForm;
use crate::job::{extract_options, ExtractRequest, Request};
use crate::licenses::Licenses;
use crate::options::{For::Experts, Page};
use crate::partsform::PartsForm;
use crate::renameform::RenameForm;
use crate::prompts::{choice_row, confirm, designs, notice, HEADING};
use crate::settings::{Settings, Tab, SAME_NAMES};
use crate::setupform::SetupForm;
use crate::shelf::title_of;
use crate::theme::{icon, SMALL, STRONG};
use crate::tree::{kind_of, Kind};
use crate::ui::{id, Cursor, Id, Look, Ui};
use crate::updateform::UpdateForm;
use crate::window::{self, View, Waker};
use crate::{jobview, shell};

pub enum Dialog {
    Notice { title: String, text: String },
    Confirm { title: String, text: String, yes: String, dangerous: bool, go: Option<Box<Go>> },
    Extract(Box<ExtractForm>),
    /// Several archives were dropped at once.
    Archives(Vec<PathBuf>),
    Compress(Box<CompressForm>),
    Settings(Box<Settings>),
    Setup(SetupForm),
    Update(UpdateForm),
    Parts(PartsForm),
    Licenses(Licenses),
    /// What is known about an archive.
    Info(Box<InfoForm>),
    /// Another name for something in an archive.
    Rename(Box<RenameForm>),
    /// Another format for some files in a folder.
    Convert(Box<ConvertForm>),
    /// Comes once, as long as nobody has chosen one.
    Design,
}

impl Dialog {
    pub fn notice(title: &str, text: &str) -> Dialog {
        Dialog::Notice { title: title.into(), text: text.into() }
    }

    pub fn confirm(title: &str, text: &str, yes: &str, dangerous: bool, go: Go) -> Dialog {
        Dialog::Confirm { title: title.into(), text: text.into(), yes: yes.into(), dangerous, go: Some(Box::new(go)) }
    }

    pub fn settings(tab: Tab) -> Dialog {
        Dialog::Settings(Box::new(Settings::new(tab)))
    }

    /// `Some` closes the dialog, with something to do next or without.
    pub fn frame(&mut self, ui: &mut Ui, common: &mut Common) -> Option<Option<Go>> {
        match self {
            Dialog::Notice { title, text } => notice(ui, "notice", title, text).then_some(None),
            Dialog::Confirm { title, text, yes, dangerous, go } => {
                let answer = confirm(ui, "confirm", title, text, yes, *dangerous)?;
                Some(go.take().filter(|_| answer).map(|go| *go))
            }
            Dialog::Extract(form) => {
                let mut result = None;
                let (width, height) = form.size();
                ui.dialog("extract-to", width, height, |ui, card| result = form.body(ui, card));
                result
            }
            Dialog::Archives(files) => archives(ui, files),
            Dialog::Compress(form) => {
                let mut result = None;
                let (width, height) = form.size();
                ui.dialog("compress", width, height, |ui, card| result = form.body(ui, card));
                result.map(|requests| requests.map(Go::Jobs))
            }
            Dialog::Settings(settings) => settings.frame(ui, common),
            Dialog::Setup(form) => form.frame(ui, common.waker),
            Dialog::Update(form) => form.frame(ui, common.waker),
            Dialog::Parts(form) => form.frame(ui, common.waker),
            Dialog::Licenses(licenses) => licenses.frame(ui).then_some(None),
            Dialog::Info(form) => form.frame(ui).then_some(None),
            Dialog::Rename(form) => form.frame(ui),
            Dialog::Convert(form) => form.frame(ui, common.waker),
            Dialog::Design => {
                let (chosen, done) = designs(ui, common.config.design);
                if chosen != common.config.design {
                    // The window behind it shows what that means.
                    common.config.design = chosen;
                    window::try_design(chosen);
                    ui.s.animating = true;
                }
                if done {
                    config::save_design(chosen);
                    window::set_design(chosen);
                }
                done.then_some(None)
            }
        }
    }
}

fn close_button(ui: &mut Ui, card: Rect) -> bool {
    let rect = Rect::new(card.right() - 44.0, card.y + 14.0, 30.0, 30.0);
    ui.icon_button("close-dialog", rect, icon::CANCEL, tr("닫기", "Close"), true) || ui.key(VK_ESCAPE)
}

fn archives(ui: &mut Ui, files: &[PathBuf]) -> Option<Option<Go>> {
    let mut result = None;
    ui.dialog("archives", 420.0, 252.0, |ui, card| {
        let (c, t) = (ui.c, ui.t);
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 2.0), &trf!("압축파일 {}개", files.len(); "{}", many(files.len() as u64, "archive")), HEADING, Align::Left, t.text);
        let first = files[0].file_name().unwrap_or_default().to_string_lossy();
        c.text(body.cut_top(18.0, 14.0), &trf!("{first} 외 {}개", "{first} and {} more", files.len() - 1), SMALL, Align::Left, t.dim);
        let extract = |delete: bool| {
            Go::Jobs(names::distinct_archives(files).into_iter().map(|p| Request::Extract(ExtractRequest::new(p, delete))).collect())
        };
        if choice_row(ui, id("extract-all"), body.cut_top(46.0, 7.0), tr("모두 알아서 풀기", "Extract all"), tr("각각 제자리에 풉니다", "Each one where it is")) {
            result = Some(Some(extract(false)));
        }
        if choice_row(ui, id("extract-all-delete"), body.cut_top(46.0, 7.0), tr("모두 풀고 삭제", "Extract all and delete"), tr("다 풀린 압축파일은 지웁니다", "Only if all went well")) {
            result = Some(Some(extract(true)));
        }
        if choice_row(ui, id("compress-all"), body.cut_top(46.0, 0.0), tr("하나로 압축하기", "Compress into one"), "") {
            result = Some(Some(Go::Compress(files.to_vec())));
        }
        if close_button(ui, card) {
            result = Some(None);
        }
    });
    result
}

/// Asks where to extract to.
pub struct ExtractForm {
    requests: Vec<ExtractRequest>,
    what: String,
    can_delete: bool,
    places: Vec<(char, String, PathBuf)>,
    at: usize,
    picked: Rc<RefCell<Option<PathBuf>>>,
    new_folder: bool,
    delete: bool,
    /// What is changed here applies only this time.
    config: Config,
    /// Height of everything between the heading and the buttons.
    content: f32,
}

impl ExtractForm {
    /// `home` is the folder that the archive is in.
    pub fn new(requests: Vec<ExtractRequest>, home: PathBuf, what: String, can_delete: bool) -> ExtractForm {
        ExtractForm::with(requests, home, what, can_delete, Config::load())
    }

    fn with(requests: Vec<ExtractRequest>, home: PathBuf, what: String, can_delete: bool, config: Config) -> ExtractForm {
        let usual = extract_options(&config, &home).layout;
        let mut form = ExtractForm {
            new_folder: requests.iter().any(|r| r.layout.unwrap_or(usual) != Layout::Flat),
            requests,
            what,
            can_delete,
            places: Vec::new(),
            at: 0,
            picked: Rc::default(),
            delete: false,
            config,
            content: 0.0,
        };
        form.offer(icon::ZIP, tr("압축파일이 있는 폴더", "Folder of the archive"), Some(home));
        form.offer(icon::FOLDER, "", form.config.extract_to.clone());
        form.offer(icon::DESKTOP, tr("바탕 화면", "Desktop"), shell::desktop());
        form.offer(icon::DOWNLOAD, tr("다운로드", "Downloads"), shell::downloads());
        form.offer(icon::FOLDER, "", form.config.last_folder.clone());
        form
    }

    /// Adds a folder unless it is there already. Returns its row.
    fn offer(&mut self, glyph: char, label: &str, path: Option<PathBuf>) -> usize {
        let Some(path) = path else { return 0 };
        if let Some(known) = self.places.iter().position(|(_, _, p)| *p == path) {
            return known;
        }
        let own = |p: &Path| p.file_name().map_or_else(|| p.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        let label = if label.is_empty() { own(&path) } else { label.to_string() };
        self.places.push((glyph, label, path));
        self.places.len() - 1
    }

    fn requests(&self) -> Vec<ExtractRequest> {
        let folder = if self.config.new_folder == NewFolder::Always { Layout::Folder } else { Layout::Smart };
        let decided = |r: &ExtractRequest| ExtractRequest {
            destination: Some(self.places[self.at].2.clone()),
            layout: Some(if self.new_folder { folder } else { Layout::Flat }),
            same_names: Some(self.config.same_names),
            without_junk: Some(self.config.without_junk),
            delete: self.delete && self.can_delete,
            ..r.clone()
        };
        self.requests.iter().map(decided).collect()
    }

    fn start(&self) -> Go {
        Go::Jobs(self.requests().into_iter().map(Request::Extract).collect())
    }

    const PLACE: f32 = 42.0;
    const SWITCH: f32 = 46.0;

    /// With room for everything in it. Another folder makes it higher.
    fn size(&mut self) -> (f32, f32) {
        if let Some(folder) = self.picked.take() {
            config::remember_folder(&folder);
            self.at = self.offer(icon::FOLDER, "", Some(folder));
        }
        let switches = Self::SWITCH * if self.can_delete { 2.0 } else { 1.0 } + if self.config.expert { 104.0 } else { 0.0 };
        (460.0, 72.0 + (self.places.len() + 1) as f32 * (Self::PLACE + 5.0) + 15.0 + switches + 66.0)
    }

    /// `Some` when it is over, with what is to be done or without.
    fn body(&mut self, ui: &mut Ui, card: Rect) -> Option<Option<Go>> {
        const PLACE: f32 = ExtractForm::PLACE;
        const SWITCH: f32 = ExtractForm::SWITCH;
        let mut result = None;
        let (c, t) = (ui.c, ui.t);
        let mut head = card.inset_xy(24.0, 20.0);
        c.text(head.cut_top(24.0, 2.0), tr("어디에 풀까요?", "Where should it be extracted?"), HEADING, Align::Left, t.text);
        c.text(head.cut_top(18.0, 0.0), &self.what, SMALL, Align::Left, t.dim);
        let view = Rect::new(card.x + 1.0, card.y + 72.0, card.w - 2.0, card.h - 72.0 - 66.0);
        self.content = ui.scroll_area("extract-rows", view, self.content, |ui, rows| {
            let mut body = rows.inset_xy(23.0, 4.0);
            for i in 0..self.places.len() {
                let (glyph, label, path) = &self.places[i];
                let row = body.cut_top(PLACE, 5.0);
                let (clicked, double) = place_row(ui, id(("target", i)), row, *glyph, label, &path.to_string_lossy(), self.at == i);
                if clicked {
                    self.at = i;
                }
                if double {
                    result = Some(Some(self.start()));
                }
            }
            let (pick, _) = place_row(ui, id("other-target"), body.cut_top(PLACE, 12.0), icon::MORE, tr("다른 폴더 고르기…", "Choose another folder…"), "", false);
            if pick {
                let (picked, folder) = (self.picked.clone(), self.places[self.at].2.clone());
                ui.later(move |hwnd| *picked.borrow_mut() = shell::pick_folder(hwnd, tr("어디에 풀까요?", "Where should it be extracted?"), Some(&folder)));
            }
            let row = body.cut_top(SWITCH, 0.0);
            ui.switch("new-folder", row, tr("새 폴더를 만들어 풀기", "Extract into a new folder"), tr("압축파일 이름으로 폴더를 만듭니다", "The folder is named after the archive"), &mut self.new_folder);
            if self.can_delete {
                let row = body.cut_top(SWITCH, 0.0);
                ui.switch("then-delete", row, tr("다 풀리면 압축파일 삭제", "Delete the archive afterwards"), tr("하나라도 문제가 있으면 지우지 않습니다", "It is kept if anything goes wrong"), &mut self.delete);
            }
            let mut page = Page::new(ui, &mut self.config, body, "extract", false);
            page.choice(Experts, tr("같은 이름이 있으면", "If names already exist"), tr("새 폴더 없이 풀 때", "Only without a new folder"), &named(&SAME_NAMES), |c| &mut c.same_names);
            page.switch(Experts, tr("쓸모없는 파일 빼기", "Leave out useless files"), tr("__MACOSX, .DS_Store, Thumbs.db 따위", "Things like __MACOSX, .DS_Store and Thumbs.db"), |c| &mut c.without_junk);
            page.bottom() + 4.0
        });

        let mut row = Rect::new(card.x + 24.0, card.bottom() - 54.0, card.w - 48.0, 38.0);
        let label = if self.delete && self.can_delete { tr("풀고 삭제", "Extract and delete") } else { tr("여기에 풀기", "Extract here") };
        let go = ui.button("extract-go", row.cut_right(ui.button_width(label, true), 8.0), Some(icon::ZIP), label, Look::Primary);
        let cancel = ui.button("extract-cancel", row.cut_right(76.0, 0.0), None, tr("취소", "Cancel"), Look::Normal);
        // Only now, because Enter belongs to the button that has the keyboard.
        if cancel || ui.key(VK_ESCAPE) {
            result = Some(None);
        } else if go || ui.key(VK_RETURN) {
            result = Some(Some(self.start()));
        }
        if ui.key(VK_DOWN) {
            self.at = (self.at + 1).min(self.places.len() - 1);
        }
        if ui.key(VK_UP) {
            self.at = self.at.saturating_sub(1);
        }
        result
    }
}

/// The question as a window of its own.
struct ExtractWindow {
    form: ExtractForm,
    size: (f32, f32),
}

impl ExtractWindow {
    /// `None` if there is nothing to extract.
    fn new(archives: Vec<PathBuf>, config: Config) -> Option<ExtractWindow> {
        let home = archives.first()?.parent().unwrap_or(Path::new(".")).to_path_buf();
        // Whoever deletes a book after extracting it has lost it.
        let can_delete = !archives.iter().any(|archive| kind_of(&archive.to_string_lossy()) == Kind::Book);
        let requests: Vec<_> = archives.into_iter().map(|archive| ExtractRequest::new(archive, false)).collect();
        let what = title_of(&requests);
        let mut form = ExtractForm::with(requests, home, what, can_delete, config);
        let (width, height) = form.size();
        Some(ExtractWindow { form, size: (width, height + TOP) })
    }
}

/// Asks where to extract these archives to. Everything else happens in the window with the progress.
pub fn open_extract(archives: Vec<PathBuf>) {
    let Some(content) = ExtractWindow::new(archives, Config::load()) else { return };
    let options = window::Options {
        title: tr("다른 곳에 풀기 - 도봉집", "Extract to - DobongZip").into(),
        width: content.size.0,
        height: content.size.1,
        min: (400.0, 320.0),
        resizable: false,
        place: None,
        on_place: None,
        size: WindowSize::AsBefore,
        over: None,
        small: None,
    };
    let _ = window::open(options, |_: Waker| Box::new(content));
}

impl View for ExtractWindow {
    fn frame(&mut self, ui: &mut Ui) {
        let window = ui.window();
        draw_ground(ui);
        ui.drag_area(Rect { h: 40.0, ..window });
        ui.caption_buttons(40.0, true, false);
        let (width, height) = self.form.size();
        if std::mem::replace(&mut self.size, (width, height + TOP)) != self.size {
            let (width, height) = self.size;
            ui.later(move |hwnd| window::set_size(hwnd, width, height));
        }
        if let Some(go) = self.form.body(ui, Rect { y: TOP, h: window.h - TOP, ..window }) {
            if let Some(Go::Jobs(requests)) = go {
                ui.later(move |_| jobview::open(requests, None, None));
            }
            ui.s.close = true;
        }
    }
}

/// One of several places to choose from. Returns (clicked, clicked twice).
fn place_row(ui: &mut Ui, id: Id, row: Rect, glyph: char, label: &str, detail: &str, on: bool) -> (bool, bool) {
    let (c, t, style) = (ui.c, ui.t, ui.style);
    let touch = ui.touch(id, row);
    let (_, by_key) = ui.focusable(id, row, style.control);
    let hover = ui.glide(id, touch.hovered as u8 as f32, 0.14);
    let lit = ui.glide(id ^ 1, on as u8 as f32, 0.16);
    if touch.hovered {
        ui.s.cursor = Cursor::Hand;
    }
    c.fill(row, style.control, t.raised.fade(1.0 - lit));
    c.fill(row, style.control, t.tint.fade(lit));
    c.fill(row, style.control, t.hover.fade(hover));
    c.border(row, style.control, t.raised_line.mix(t.accent, lit), style.edge(c) + 0.5 * lit);
    let mut inner = row.inset_xy(13.0, 0.0);
    c.icon(inner.cut_left(16.0, 11.0), glyph, 15.0, t.dim.mix(t.accent, lit));
    let width = c.text(inner, label, STRONG, Align::Left, t.text);
    let rest = Rect { x: inner.x + width + 12.0, w: (inner.w - width - 12.0).max(0.0), ..inner };
    if rest.w > 40.0 {
        c.text(rest, detail, SMALL, Align::Right, t.dim);
    }
    (touch.clicked || by_key, touch.double)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SameNames;

    #[test]
    fn a_decision_comes_before_the_settings() {
        let home = PathBuf::from(r"C:\없는 폴더\받은 것");
        let config = Config {
            new_folder: NewFolder::Always,
            same_names: SameNames::Skip,
            extract_to: Some(r"D:\풀린 것".into()),
            without_junk: true,
            ..Config::default()
        };
        let request = ExtractRequest::new(home.join("a.zip"), false);
        let mut form = ExtractForm::with(vec![request.clone()], home.clone(), String::new(), true, config.clone());
        let first = form.requests().remove(0);
        // Whoever opens the form does not want the usual folder, so another one is chosen at first.
        assert_eq!((first.destination, first.layout, first.delete), (Some(home.clone()), Some(Layout::Folder), false));
        assert_eq!((first.same_names, first.without_junk), (Some(SameNames::Skip), Some(true)));

        (form.at, form.new_folder, form.delete) = (1, false, true);
        form.config.same_names = SameNames::Overwrite;
        let second = form.requests().remove(0);
        assert_eq!((second.destination, second.layout, second.delete), (Some(r"D:\풀린 것".into()), Some(Layout::Flat), true));
        assert_eq!(second.same_names, Some(SameNames::Overwrite));

        // A single file out of an archive needs no folder, unless somebody wants one.
        let one = ExtractRequest { layout: Some(Layout::Flat), ..request };
        let form = ExtractForm::with(vec![one], home, String::new(), true, Config::default());
        assert!(!form.new_folder);
    }

    /// Explorer hands over whatever is selected, and there is no other window around it.
    #[test]
    fn the_question_can_be_a_window_of_its_own() {
        use crate::{gfx::Canvas, theme::LIGHT, ui::{Key, State}};
        let folder = PathBuf::from(r"C:\없는 폴더\받은 것");
        let open = |names: &[&str]| ExtractWindow::new(names.iter().map(|name| folder.join(name)).collect(), Config::default());
        assert!(open(&[]).is_none());
        let what = |names: &[&str]| open(names).map(|window| (window.form.what.clone(), window.form.can_delete)).unwrap();
        assert_eq!((what(&["a.zip"]), what(&["a.zip", "b.7z"])), (("a.zip".into(), true), ("압축파일 2개".into(), true)));
        assert_eq!((what(&["a.epub"]), what(&["알 수 없음.pak"]).1), (("a.epub".into(), false), true));

        // Whether it closes, and how many jobs begin then.
        let press = |code: VIRTUAL_KEY| {
            let mut content = open(&["a.zip", "b.7z"]).unwrap();
            let c = Canvas::offscreen(content.size.0, content.size.1, 1.0).unwrap();
            let mut state = State::default();
            for keys in [Vec::new(), vec![Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }]] {
                assert!(!state.close && state.later.is_empty());
                state.input.keys = keys;
                let mut ui = Ui::begin(&c, LIGHT, &mut state);
                content.frame(&mut ui);
                ui.end();
            }
            (state.close, state.later.len())
        };
        assert_eq!([VK_RETURN, VK_ESCAPE, VK_DOWN].map(press), [(true, 1), (true, 0), (false, 0)]);
        // All of them go to the folder that was chosen.
        let mut window = open(&["a.zip", "b.7z"]).unwrap();
        window.form.at = window.form.offer(icon::FOLDER, "", Some(r"D:\다른 곳".into()));
        let requests = window.form.requests();
        assert!(requests.len() == 2 && requests.iter().all(|r| r.destination == Some(r"D:\다른 곳".into()) && !r.delete));
        crate::gfx::shutdown();
    }
}
