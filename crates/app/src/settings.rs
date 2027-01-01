//! Settings. Every change applies at once.

use dz_engine::create::Kind;
use dz_engine::extract::Marks;
use dz_engine::lang::{many, named, tr, Text};
use dz_engine::trf;
use dz_engine::sevenzip::DLL_VERSION;
use dz_engine::util;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_TAB};

use crate::app::{Common, Go};
use crate::compress;
use crate::config::{self, *};
use crate::edit::Edit;
use crate::explorer;
use crate::forms::Dialog;
use crate::gfx::{Align, Canvas, Rect};
use crate::keyrows::KeyRows;
use crate::licenses::Licenses;
use crate::options::{
    self, End, Field,
    For::{All, Experts},
    Page, Picked,
};
use crate::partsform::PartsForm;
use crate::portable;
use crate::prompts::HEADING;
use crate::setup::{self, Installed, Offer, VERSION};
use crate::setupform::SetupForm;
use crate::shell::{self, ShellThread};
use crate::task::Task;
use crate::theme::{icon, BODY, STRONG};
use crate::typeface;
use crate::typeset;
use crate::ui::{id, Cursor, Ui};
use crate::update::{self, Next, Parts};
use crate::updateform::UpdateForm;
use crate::window::{self, ThemeChoice, Waker};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    General,
    Viewer,
    Comics,
    Books,
    Videos,
    Controls,
    Extracting,
    Compressing,
}

impl Tab {
    pub const ALL: [Tab; 8] = [Tab::General, Tab::Viewer, Tab::Comics, Tab::Books, Tab::Videos, Tab::Controls, Tab::Extracting, Tab::Compressing];

    fn name(self) -> &'static str {
        self.label().get()
    }

    /// How much wider a tab is than its name, in a row that is so wide. They move together in a language with long words.
    fn padding(c: &Canvas, names: [&str; Tab::ALL.len()], wide: f32) -> f32 {
        let letters: f32 = names.iter().map(|name| c.text_width(name, STRONG) + 2.0).sum();
        ((wide - letters) / names.len() as f32).min(24.0)
    }

    fn label(self) -> Text {
        match self {
            Tab::General => Text("일반", "General"),
            Tab::Viewer => Text("뷰어", "Viewer"),
            Tab::Comics => Text("만화책", "Comics"),
            Tab::Books => Text("전자책", "Books"),
            Tab::Videos => Text("동영상", "Videos"),
            Tab::Controls => Text("조작", "Controls"),
            Tab::Extracting => Text("풀기", "Extract"),
            Tab::Compressing => Text("압축", "Compress"),
        }
    }
}

/// What is not up to this dialog. Windows, other windows of the program and its older versions change it as well.
struct Known {
    installed: Option<Installed>,
    /// Whether the menu can be changed from here, see [`Installed::is_alike`].
    is_alike: bool,
    /// Whether this is the installed program. Any other copy cannot replace itself.
    is_own: bool,
    menu: bool,
    /// Programs that open archives and pictures at the moment.
    programs: String,
    passwords: usize,
    recent: usize,
    books: usize,
    films: usize,
}

impl Known {
    fn find() -> Known {
        let installed = setup::installed();
        Known {
            is_alike: installed.as_ref().is_some_and(Installed::is_alike),
            is_own: setup::runs_installed(),
            installed,
            menu: setup::has_menu(),
            // A portable copy is none of them, so it does not have to look.
            programs: if portable::is_on() { String::new() } else { programs() },
            passwords: config::passwords().len(),
            recent: config::recent().len(),
            books: config::count_books(),
            films: config::count_films(),
        }
    }
}

pub struct Settings {
    tab: Tab,
    /// `None` until somebody has looked for the first time.
    known: Option<Known>,
    /// Finds out about that, or does it once more. Whatever is changed here meanwhile counts more.
    looking: Option<Task<Known>>,
    /// Nobody has seen it yet.
    is_new: bool,
    /// The viewer and other windows change some of the settings by themselves, so they are read again whenever this
    /// window comes to the front.
    was_active: bool,
    leave_out: Edit,
    picked: Picked,
    keys: KeyRows,
    /// All options of the tab become what they were at first.
    reset: bool,
    /// From before that.
    undo: Option<Config>,
    /// Height of everything in each tab, known after the first frame.
    content: [f32; Tab::ALL.len()],
}

impl Settings {
    pub fn new(tab: Tab) -> Settings {
        Settings {
            tab,
            known: None,
            looking: None,
            is_new: true,
            was_active: false,
            leave_out: Edit::default(),
            picked: Picked::default(),
            // Whoever comes from pictures wants to see their keys.
            keys: KeyRows::new(matches!(tab, Tab::Viewer | Tab::Comics)),
            reset: false,
            undo: None,
            content: Default::default(),
        }
    }

    /// Looks at everything again when the window is seen for the first time or comes back to the front, but not as long as it
    /// only stays behind another one. True if the settings have to be read again, too.
    fn refresh(&mut self, is_active: bool, waker: Waker, find: impl FnOnce() -> Known + Send + 'static) -> bool {
        let was_active = std::mem::replace(&mut self.was_active, is_active);
        if !std::mem::take(&mut self.is_new) && (was_active || !is_active) {
            return false;
        }
        // Windows takes its time to say which program opens what.
        self.looking = Some(Task::start(waker, find));
        true
    }

    /// `Some` when it is to be closed, with something to go on with or without.
    pub fn frame(&mut self, ui: &mut Ui, common: &mut Common) -> Option<Option<Go>> {
        /// Title and tabs.
        const HEAD: f32 = 96.0;
        let find = || {
            let _com = ShellThread::new();
            Known::find()
        };
        if self.refresh(ui.s.active_window, common.waker, find) {
            common.config = Config::load();
            self.undo = None;
        }
        if let Some(found) = self.looking.as_ref().and_then(Task::poll) {
            self.looking = None;
            if let Ok(known) = found {
                self.known = Some(known);
            }
        }
        let before = common.config.clone();
        if let Some((field, folder)) = self.picked.take() {
            *field(&mut common.config) = Some(folder);
        }
        self.keys.listen(ui);
        let mut close = false;
        let mut next = None;
        ui.dialog("settings", 620.0, 640.0, |ui, card| {
            close = self.head(ui, card, card.y + HEAD, &mut common.config.expert);
            let view = Rect::new(card.x + 1.0, card.y + HEAD + 1.0, card.w - 2.0, card.h - HEAD - 3.0);
            let (tab, content) = (self.tab as usize, self.content[self.tab as usize]);
            self.content[tab] = ui.scroll_area(("settings", tab), view, content, |ui, rows| {
                let (dialog, bottom) = self.rows(ui, rows.inset_xy(23.0, 0.0), &mut common.config);
                next = dialog;
                bottom + 14.0
            });
        });
        if common.config != before {
            common.config.save(&before);
            window::set_theme(common.config.theme);
            window::set_design(common.config.design);
            if common.config.language != before.language {
                common.config.language.apply();
                // Explorer shows some of it, too.
                ui.later(|_| setup::translate());
            }
            ui.s.animating = true;
        }
        (close || next.is_some()).then(|| next.map(Go::Ask))
    }

    /// Title, the switch for experts and the tabs above `line`. True when it is to be closed.
    fn head(&mut self, ui: &mut Ui, card: Rect, line: f32, expert: &mut bool) -> bool {
        let (c, t) = (ui.c, ui.t);
        c.text(Rect::new(card.x + 24.0, card.y + 16.0, 200.0, 28.0), tr("설정", "Settings"), HEADING, Align::Left, t.text);
        let exit = Rect::new(card.right() - 46.0, card.y + 14.0, 32.0, 32.0);
        let close = ui.icon_button("close-settings", exit, icon::CANCEL, tr("닫기 (Esc)", "Close (Esc)"), true) || ui.key(VK_ESCAPE);
        options::mode(ui, Rect::new(exit.x - 190.0, card.y + 14.0, 178.0, 32.0), expert);

        let mut row = Rect::new(card.x + 12.0, line - 38.0, card.w - 24.0, 35.0);
        let mut mark = row;
        let mut chosen = self.tab;
        let padding = Tab::padding(c, Tab::ALL.map(Tab::name), row.w);
        for tab in Tab::ALL {
            let on = self.tab == tab;
            let rect = row.cut_left(c.text_width(tab.name(), STRONG) + padding, 2.0);
            let id = id(("settings-tab", tab as u8));
            let touch = ui.touch(id, rect);
            let (_, by_key) = ui.focusable(id, rect, ui.style.tool);
            let hover = ui.glide(id, touch.hovered as u8 as f32, 0.14);
            if touch.clicked || by_key {
                chosen = tab;
            }
            if touch.hovered && !on {
                ui.s.cursor = Cursor::Hand;
            }
            c.fill(rect, ui.style.tool, t.hover.fade(hover));
            c.text(rect, tab.name(), if on { STRONG } else { BODY }, Align::Center, if on { t.text } else { t.dim.mix(t.text, hover) });
            if on {
                mark = rect.inset_xy(padding / 2.0, 0.0);
            }
        }
        if ui.key_with(VK_TAB, true, false) {
            chosen = Tab::ALL[(self.tab as usize + 1) % Tab::ALL.len()];
        }
        let x = ui.glide(id("settings-mark"), mark.x - card.x, 0.2) + card.x;
        let w = ui.glide(id("settings-mark-width"), mark.w, 0.2);
        c.fill(Rect::new(card.x + 1.0, line, card.w - 2.0, 1.0 / c.scale), 0.0, t.line);
        c.fill(Rect::new(x, line - 2.0, w, 2.5), 1.25, t.accent);
        if chosen != self.tab {
            self.tab = chosen;
            self.undo = None;
            self.keys.stop();
            ui.s.animating = true;
        }
        close
    }

    /// Returns the dialog that comes next, if any, and where the rows end.
    fn rows(&mut self, ui: &mut Ui, rows: Rect, config: &mut Config) -> (Option<Dialog>, f32) {
        let before = config.clone();
        let reset = std::mem::take(&mut self.reset);
        let (mut next, mut own_end) = (None, None);
        let mut page = Page::new(ui, config, rows, self.tab.name(), reset);
        match self.tab {
            Tab::General => next = self.general(&mut page),
            Tab::Viewer => viewer(&mut page, &self.picked),
            Tab::Comics => comics(&mut page),
            Tab::Books => reader(&mut page),
            Tab::Videos => videos(&mut page, &self.picked),
            Tab::Controls => own_end = self.controls(&mut page, reset),
            Tab::Extracting => extracting(&mut page, &self.picked),
            Tab::Compressing => compressing(&mut page, &self.picked, &mut self.leave_out),
        }
        // The way back is there from the first moment on.
        let was_reset = reset && *page.config != before;
        // The controls have their way back above everything.
        let (end, bottom) = page.finish(self.tab != Tab::Controls && (self.undo.is_some() || was_reset));
        let end = end.or(own_end);
        if was_reset {
            self.undo = Some(before);
        } else if *config != before {
            // Only the last step can be taken back.
            self.undo = None;
        }
        match end {
            Some(End::ShowAll) => config.expert = true,
            Some(End::Reset) => self.reset = true,
            Some(End::Undo) => {
                if let Some(undo) = self.undo.take() {
                    *config = Config { expert: config.expert, ..undo };
                }
            }
            None => {}
        }
        ui.s.animating |= end.is_some();
        (next, bottom)
    }

    /// What the mouse and the keys do, for films or for pictures. All of it is reset together, also what only experts see, because it is a
    /// long way down to the end. Returns what was clicked for that.
    fn controls(&mut self, page: &mut Page, reset: bool) -> Option<End> {
        page.heading(tr("조작", "Controls"));
        if self.keys.choose_scope(page) {
            self.undo = None;
        }
        let (is_viewer, mut end) = (self.keys.is_viewer(), None);
        let mut table = self.keys.table(page.config);
        let count = changes_of_mouse(page.config, is_viewer) + table.count_changed();
        if reset {
            reset_mouse(page.config, is_viewer);
            self.keys.reset(page.config, &mut table);
        }
        if self.undo.is_some() || reset && count > 0 {
            if page.action(tr("처음 값으로 돌려놓았습니다", "Everything is back to its defaults"), "", tr("되돌리기", "Undo"), true) {
                self.keys.stop();
                end = Some(End::Undo);
            }
        } else if count > 0 {
            let detail = RESET_CONTROLS.get();
            if page.action(&trf!("바꾼 조작이 {count}개 있습니다", "Changed controls: {count}"), detail, tr("모두 기본값으로", "Reset all"), true) {
                end = Some(End::Reset);
            }
        }
        match is_viewer {
            true => photo_mouse(page),
            false => film_mouse(page),
        }
        self.keys.rows(page, &mut table);
        page.resets_itself();
        end
    }

    fn general(&mut self, page: &mut Page) -> Option<Dialog> {
        let mut next = None;
        page.heading(tr("모양", "Appearance"));
        let themes = [(tr("알아서", "Automatic"), ThemeChoice::System), (tr("밝게", "Light"), ThemeChoice::Light), (tr("어둡게", "Dark"), ThemeChoice::Dark)];
        page.choice(All, tr("색", "Colors"), tr("알아서: Windows 설정을 따라갑니다", "Automatic: follows Windows"), &themes, |c| &mut c.theme);
        let designs = [(tr("기본", "Default"), Design::Default), (tr("고전", "Classic"), Design::Classic)];
        page.choice(All, tr("디자인", "Design"), tr("고전: 납작하고 촘촘하며, 움직이는 효과가 없습니다", "Classic: flat and compact, without motion"), &designs, |c| &mut c.design);
        let languages = [(tr("알아서", "Automatic"), Language::System), ("한국어", Language::Korean), ("English", Language::English)];
        let detail = tr("알아서: Windows의 언어를 따라갑니다", "Automatic: follows Windows");
        // Whoever cannot read the rest of this finds it in both of them.
        page.choice(All, tr("언어 (Language)", "Language (언어)"), detail, &languages, |c| &mut c.language);
        let views = [(tr("알아서", "Automatic"), ViewMode::Auto), (tr("목록", "List"), ViewMode::List), (tr("사진", "Pictures"), ViewMode::Gallery)];
        let view_detail = if page.config.design == Design::Classic {
            tr("알아서: 고전 디자인에서는 목록으로", "Automatic: list in the classic design")
        } else {
            tr("알아서: 사진이 많으면 사진으로", "Automatic: pictures if there are many")
        };
        page.choice(All, tr("폴더 보기", "Folder view"), view_detail, &views, |c| &mut c.view);
        let tile = |n| match n {
            104 => tr("작게", "Small").to_string(),
            148 => tr("보통", "Normal").to_string(),
            200 => tr("크게", "Large").to_string(),
            280 => tr("아주 크게", "Very large").to_string(),
            other => trf!("{other}픽셀", "{other} pixels"),
        };
        page.number(Experts, tr("목록의 사진 크기", "Size of pictures in the list"), tr("Ctrl을 누르고 휠을 굴려도 바뀝니다", "You can also hold Ctrl and turn the wheel"), &[104, 148, 200, 280], tile, |c| &mut c.tile);

        let (name, is_best) = typeface::about();
        let detail = if is_best { tr("Pretendard를 쓰고 있습니다", "Pretendard is in use").to_string() } else { trf!("지금은 {name} · Pretendard를 받으면 더 보기 좋습니다", "Now {name} · Pretendard looks better") };
        if page.action(tr("화면 글꼴", "Display font"), &detail, tr("받기", "Get it"), !is_best) {
            next = Some(Dialog::Parts(PartsForm::font()));
        }

        page.heading(tr("압축하거나 풀 때", "When compressing or extracting"));
        page.switch(Experts, tr("다른 프로그램에 양보하기", "Let other programs go first"), tr("컴퓨터가 느려지지 않게, 남는 힘으로만 일합니다", "Only uses spare power, so the computer stays fast"), |c| &mut c.gentle);
        page.switch(Experts, tr("끝나면 소리로 알리기", "Play a sound when done"), tr("오래 걸리는 일을 맡겨 두었을 때 편합니다", "Handy for tasks that take a while"), |c| &mut c.sound);

        /// Instead of what is not known yet.
        const LOOKING: Text = Text("확인하는 중…", "Checking…");
        let count = |known: &Option<Known>, count: fn(&Known) -> usize| known.as_ref().map(count);
        let describe = |count: Option<usize>, some: fn(usize) -> String| match count {
            Some(0) => tr("없습니다", "None").to_string(),
            Some(count) => some(count),
            None => LOOKING.get().to_string(),
        };
        page.heading(tr("기억해 둔 것", "Remembered"));
        let passwords = count(&self.known, |k| k.passwords);
        let detail = describe(passwords, |n| trf!("{n}개 · 이 컴퓨터의 내 계정에서만 풀 수 있게 저장됩니다"; "{} · stored so that only your account on this computer can read them", many(n as u64, "password")));
        if page.action(tr("압축파일 암호", "Archive passwords"), &detail, tr("지우기", "Clear"), passwords > Some(0)) {
            config::forget_passwords();
            self.change(|k| k.passwords = 0);
        }
        let recent = count(&self.known, |k| k.recent);
        if page.action(tr("최근에 연 것", "Recently opened"), &describe(recent, |n| trf!("{n}개"; "{}", many(n as u64, "item"))), tr("지우기", "Clear"), recent > Some(0)) {
            config::clear_recent();
            self.change(|k| k.recent = 0);
        }
        let books = count(&self.known, |k| k.books);
        let detail = describe(books, |n| trf!("{n}권 · 보던 쪽과 책갈피를 기억해 두었습니다"; "{} · with pages and bookmarks", many(n as u64, "book")));
        if page.action(tr("읽던 책", "Books being read"), &detail, tr("지우기", "Clear"), books > Some(0)) {
            config::forget_books();
            self.change(|k| k.books = 0);
        }
        let films = count(&self.known, |k| k.films);
        let detail = describe(films, |n| trf!("{n}편 · 보던 곳을 기억해 두었습니다"; "{} · with the place where you stopped", many(n as u64, "video")));
        if page.action(tr("보던 동영상", "Videos being watched"), &detail, tr("지우기", "Clear"), films > Some(0)) {
            config::forget_films();
            self.change(|k| k.films = 0);
        }

        page.switch(All, tr("기록 남기지 않기", "Keep no history"), tr("최근에 연 것과 보던 곳을 더는 적어 두지 않습니다", "Stops recording what you opened and where you stopped"), |c| &mut c.no_records);

        page.heading(tr("Windows와 함께 쓰기", "Working with Windows"));
        match &mut self.known {
            _ if portable::is_on() => {
                let is_stuck = portable::current().is_some_and(|own| own.is_stuck());
                let detail = if is_stuck {
                    tr("이 폴더에 쓸 수 없어서, 바꾼 설정은 닫으면 사라집니다", "This folder is write-protected, so changes are lost on closing")
                } else {
                    tr("설정과 기록을 이 폴더의 DobongZip.ini에만 저장합니다", "Settings and history are only kept in DobongZip.ini in this folder")
                };
                page.action(tr("포터블 모드", "Portable mode"), detail, "", false);
                page.action(tr("설치 · 탐색기 메뉴 · 기본 앱", "Installation · Explorer menu · Default apps"), portable::UNAVAILABLE.get(), "", false);
            }
            None => {
                page.action(tr("설치", "Installation"), LOOKING.get(), tr("설치", "Install"), false);
            }
            Some(Known { installed: Some(there), is_alike, menu, programs, .. }) => {
                if !*is_alike {
                    let detail = trf!("{} 버전이 설치되어 있어, 설치된 도봉집에서 바꿀 수 있습니다", "Version {} is installed, so this is changed there", there.version);
                    page.action(tr("탐색기 오른쪽 클릭 메뉴", "Right-click menu in Explorer"), &detail, "", false);
                } else if page.flag(tr("탐색기 오른쪽 클릭 메뉴", "Right-click menu in Explorer"), tr("‘도봉집’ 하나에 풀기 · 열기 · 압축하기를 모아 둡니다", "One ‘DobongZip’ entry to extract, open and compress"), menu) {
                    let on = *menu;
                    self.looking = None;
                    page.ui.later(move |_| setup::set_menu(on));
                }
                if page.action(tr("기본 앱", "Default apps"), programs, tr("바꾸기", "Change"), true) {
                    page.ui.later(|_| shell::open_address("ms-settings:defaultapps?registeredAppUser=DobongZip"));
                }
                let detail = trf!("{} 버전이 이 계정에 설치되어 있습니다", "Version {} is installed for this account", there.version);
                if page.action(tr("설치", "Installation"), &detail, tr("제거", "Uninstall"), true) {
                    next = Some(Dialog::Setup(SetupForm::remove()));
                }
            }
            Some(Known { installed: None, .. }) => {
                if page.action(tr("설치", "Installation"), tr("설치하면 탐색기 메뉴와 파일 연결을 쓸 수 있습니다", "Install it to use the Explorer menu and file types"), tr("설치", "Install"), true) {
                    next = Some(Dialog::Setup(SetupForm::offer(Offer::Install)));
                }
            }
        }

        page.heading(tr("정보", "About"));
        let detail = trf!("압축 엔진 7-Zip {DLL_VERSION} (Igor Pavlov)", "Compression engine 7-Zip {DLL_VERSION} (Igor Pavlov)");
        if page.action(&trf!("도봉집 {VERSION}{}", "DobongZip {VERSION}{}", update::edition()), &detail, tr("라이선스", "Licenses"), true) {
            next = Some(Dialog::Licenses(Licenses::new()));
        }
        if let Some(parts) = Parts::missing() {
            let detail = trf!("{}을 받습니다 ({})", "Adds {} ({})", parts.names(), parts.size());
            if page.action(tr("Full 버전", "Full version"), &detail, tr("바꾸기", "Switch"), true) {
                next = Some(Dialog::Parts(PartsForm::new(Next::Full(parts))));
            }
        }
        page.switch(All, tr("새 버전 알려 주기", "Tell me about new versions"), tr("하루에 한 번, 새 버전이 나왔는지만 확인합니다", "Only checks once a day whether there is a new version"), |c| &mut c.updates);
        let detail = if !portable::is_on() && self.known.as_ref().is_none_or(|known| known.is_own) {
            tr("새 버전이 있으면 받아서 바꿉니다", "Downloads and installs a new version if there is one")
        } else {
            tr("새 버전이 있는지 확인하고, 내려받는 곳을 엽니다", "Looks for a new version and opens the download page")
        };
        if page.action(tr("업데이트", "Update"), detail, tr("확인", "Check"), true) {
            next = Some(Dialog::Update(UpdateForm::new()));
        }
        next
    }

    /// Something has been changed here, which is newer than what somebody may be finding out right now.
    fn change(&mut self, change: impl FnOnce(&mut Known)) {
        self.known.as_mut().map(change);
        self.looking = None;
    }
}

const WINDOWS: [(Text, WindowSize); 3] = [(Text("그대로", "As before"), WindowSize::AsBefore), (Text("최대화", "Maximized"), WindowSize::Maximized), (Text("전체 화면", "Full screen"), WindowSize::FullScreen)];
const CONTROLS: [(Text, Controls); 3] = [(Text("움직이면", "On movement"), Controls::Moving), (Text("가까이 가면", "Near edges"), Controls::Near), (Text("항상", "Always"), Controls::Always)];
const COUNTERS: [(Text, Counter); 3] = [(Text("잠깐", "Briefly"), Counter::Briefly), (Text("항상", "Always"), Counter::Always), (Text("숨기기", "Never"), Counter::Never)];
const AMOUNTS: [(Text, Amount); 3] = [(Text("작게", "Small"), Amount::Small), (Text("보통", "Normal"), Amount::Usual), (Text("크게", "Large"), Amount::Large)];
const NEXT_VOLUMES: [(Text, NextVolume); 3] = [(Text("물어보기", "Ask"), NextVolume::Ask), (Text("바로 열기", "Open"), NextVolume::AtOnce), (Text("열지 않기", "Do not open"), NextVolume::Never)];

/// "1.7초" or "1.7 s"
fn tenths(n: u32) -> String {
    if n.is_multiple_of(10) { seconds(n / 10) } else { trf!("{:.1}초", "{:.1} s", n as f32 / 10.0) }
}

fn seconds(n: u32) -> String {
    if n >= 60 && n.is_multiple_of(60) { trf!("{}분", "{} min", n / 60) } else { trf!("{n}초", "{n} s") }
}

// Every key can be changed, and in films it may be another one than in pictures. So these say what it does and not which one it is.
const INFO_KEY: Text = Text("‘정보 보기’를 누르면", "‘Show information’ key");
const VOLUME_BY_WHEEL: Text = Text("보다가 마우스 휠을 굴려도 바뀝니다", "You can also turn the mouse wheel while watching");
const RESET_CONTROLS: Text = Text("이쪽의 마우스와 단축키를 숨은 전문가용까지 모두 돌려놓습니다", "Resets all mouse and keyboard controls here, even hidden ones");

/// Pictures and films have this one together.
fn tab_key(page: &mut Page) {
    let ways = [(tr("두 번: 간단히 → 자세히", "Twice: brief, then all"), TabKey::Both), (tr("한 번: 바로 자세히", "Once: all details"), TabKey::Full), (tr("한 번: 간단히만", "Once: brief only"), TabKey::Brief)];
    page.choice(Experts, INFO_KEY.get(), tr("사진과 동영상의 정보를 보여 줍니다", "Shows information about pictures and videos"), &ways, |c| &mut c.tab_key);
}

fn viewer(page: &mut Page, picked: &Picked) {
    page.heading(tr("사진을 열 때", "Opening pictures"));
    page.choice(All, tr("창 크기", "Window size"), tr("그대로: 지난번에 쓰던 크기", "As before: the size it had last time"), &named(&WINDOWS), |c| &mut c.photo_window);
    let modes = [(tr("한 장씩", "Single"), PageMode::Single), (tr("책처럼", "Book"), PageMode::Comic), (tr("이어 보기", "Scrolling"), PageMode::Strip)];
    page.choice(All, tr("보는 방식", "Viewing mode"), tr("책처럼: 두 장을 나란히 놓습니다", "Book: two pictures side by side"), &modes, |c| &mut c.photos);
    let sizes = [(tr("창에 맞게", "Fit window"), PhotoSize::Window), (tr("폭에 맞게", "Fit width"), PhotoSize::Width), (tr("실제 크기", "Actual size"), PhotoSize::Actual)];
    page.choice(All, tr("사진 크기", "Picture size"), tr("처음에 보이는 크기입니다", "The size it is first shown in"), &sizes, |c| &mut c.photo_size);
    let small = [(tr("실제 크기", "Actual size"), SmallPhotos::Actual), (tr("화면 배율대로", "Screen scale"), SmallPhotos::Usual), (tr("창에 꽉 차게", "Fill window"), SmallPhotos::Fill)];
    page.choice(Experts, tr("창보다 작은 사진", "Pictures smaller than the window"), tr("얼마나 키워서 보여 줄지", "How much they are enlarged"), &small, |c| &mut c.small_photos);
    let orders = [(tr("이름", "Name"), Order::Name), (tr("최신부터", "Newest first"), Order::Newest), (tr("오래된 것부터", "Oldest first"), Order::Oldest)];
    page.choice(All, tr("순서", "Order"), tr("폴더 안의 사진을 넘기는 순서", "The order of the pictures in a folder"), &orders, |c| &mut c.order);
    page.switch(Experts, tr("확대한 채로 넘기기", "Keep zoom between pictures"), tr("다음 사진도 같은 크기로 같은 곳을 보여 줍니다", "The next picture shows the same part at the same size"), |c| &mut c.keep_zoom);
    page.switch(Experts, tr("아주 긴 그림은 이어 보기로", "Scroll through very long pictures"), tr("세로로 긴 그림이 모여 있으면 웹툰처럼 엽니다", "Many tall pictures together open like a webtoon"), |c| &mut c.long_strips);

    page.heading(tr("화면", "Screen"));
    let detail = tr("마우스를 움직일 때, 또는 위아래 끝에 가까이 갈 때", "On mouse movement or near edges");
    page.choice_of(tr("도구가 나타날 때", "Show tools"), detail, &named(&CONTROLS)[..2], &named(&CONTROLS), |c| &mut c.controls);
    page.number(Experts, tr("도구가 숨기까지", "Hide tools after"), tr("마우스가 멈춘 다음부터", "Counted from when the mouse stops"), &[10, 17, 30, 50, 100], tenths, |c| &mut c.controls_time);
    // Whoever changes this wants to see it in the design there is.
    let film: Field<bool> = if page.config.design == Design::Classic { |c| &mut c.classic_film } else { |c| &mut c.film };
    page.switch(All, tr("아래쪽 작은 사진들", "Small pictures at the bottom"), tr("보고 싶은 사진으로 바로 건너뛸 수 있습니다", "Jump straight to the picture you want"), film);
    page.choice(Experts, tr("작은 사진들의 크기", "Size of the small pictures"), "", &named(&AMOUNTS), |c| &mut c.film_size);
    page.choice(Experts, tr("쪽 번호", "Page number"), tr("도구가 숨어 있는 동안", "While the tools are hidden"), &named(&COUNTERS), |c| &mut c.counter);
    let backgrounds = [(tr("검정", "Black"), Background::Black), (tr("회색", "Gray"), Background::Gray), (tr("흰색", "White"), Background::White)];
    page.choice(All, tr("바탕색", "Background"), "", &backgrounds, |c| &mut c.background);
    page.switch(Experts, tr("투명한 곳에 바둑판무늬", "Checkerboard behind transparency"), tr("PNG처럼 투명한 그림에서 빈 곳을 알아볼 수 있습니다", "Shows where pictures such as PNG files are transparent"), |c| &mut c.checkerboard);
    let enlarged = [(tr("알아서", "Automatic"), Enlarged::Auto), (tr("부드럽게", "Smooth"), Enlarged::Smooth), (tr("픽셀 그대로", "Sharp pixels"), Enlarged::Squares)];
    page.choice(Experts, tr("확대한 모습", "Enlarged pictures"), tr("알아서: 3배부터 픽셀 그대로", "Automatic: sharp pixels from 3x"), &enlarged, |c| &mut c.enlarged);
    page.switch(Experts, tr("움직이는 그림 재생", "Play animated pictures"), tr("끄면 GIF와 WebP의 첫 장면만 보여 줍니다", "If off, only the first frame of GIF and WebP files is shown"), |c| &mut c.animate);

    page.heading(tr("동작", "Behavior"));
    page.switch(All, tr("닫기(✕)로 목록으로 돌아가기", "Close button returns to list"), tr("목록에서 연 사진·동영상·음악·책은 ✕나 Ctrl+W로 뷰어만 닫습니다", "✕ and Ctrl+W close only a viewer opened from a list, not the window"), |c| &mut c.close_viewer_only);
    tab_key(page);
    page.choice(Experts, tr("확대하는 폭", "Zoom step"), tr("한 번에 얼마나 커지고 작아질지", "How much it changes each time"), &named(&AMOUNTS), |c| &mut c.zoom_step);
    let ends = [(tr("멈추기", "Stop"), AtEnd::Stop), (tr("처음으로", "Start over"), AtEnd::Again), (tr("다음 폴더", "Next folder"), AtEnd::NextFolder)];
    page.choice(All, tr("마지막 사진 다음", "After the last picture"), tr("더 넘기려고 할 때", "When you try to go on"), &ends, |c| &mut c.at_end);
    page.switch(Experts, tr("지우기 전에 물어보기", "Ask before deleting"), tr("끄면 Del 키로 바로 휴지통에 보냅니다", "If off, the Del key moves pictures straight to the Recycle Bin"), |c| &mut c.ask_delete);

    page.heading(tr("슬라이드쇼", "Slideshow"));
    page.number(All, tr("한 장을 보여 주는 시간", "Time per picture"), tr("F5를 누르면 시작하고, Esc를 누르면 끝납니다", "F5 starts it and Esc ends it"), &[2, 3, 4, 5, 7, 10, 15, 30, 60], seconds, |c| &mut c.slide_time);
    page.switch(All, tr("순서 섞기", "Shuffle"), tr("한 장씩 볼 때, 모든 사진을 아무 순서로 한 번씩 보여 줍니다", "In single mode, shows every picture once in random order"), |c| &mut c.shuffle);

    page.heading(tr("찜하기", "Favorites"));
    page.folder(All, tr("모을 폴더", "Folder for favorites"), tr("보다가 L을 누르면 여기에 복사합니다 · 처음에 물어봅니다", "Press L to copy a picture here · you are asked the first time"), tr("찜한 사진을 모을 폴더", "Folder for favorite pictures"), picked, |c| &mut c.favorites);

    page.heading(tr("속도", "Speed"));
    let preload = [(tr("조금", "Little"), Amount::Small), (tr("보통", "Normal"), Amount::Usual), (tr("많이", "Much"), Amount::Large)];
    page.choice(Experts, tr("미리 읽어 두기", "Read ahead"), tr("많이: 빠르지만 메모리를 더 씁니다", "Much: faster, but uses more memory"), &preload, |c| &mut c.preload);
}

fn comics(page: &mut Page) {
    page.heading(tr("만화책을 열 때", "Opening comics"));
    page.choice(All, tr("창 크기", "Window size"), tr("그대로: 지난번에 쓰던 크기", "As before: the size it had last time"), &named(&WINDOWS), |c| &mut c.comic_window);
    // Two settings that are one question.
    if page.shows(All, |c| &mut c.comics) & page.shows(All, |c| &mut c.one_page) {
        let config = &mut *page.config;
        let mut pages = if config.one_page { PageMode::Single } else { config.comics };
        let all = [(tr("두 쪽씩", "Two pages"), PageMode::Comic), (tr("한 쪽씩", "One page"), PageMode::Single), (tr("웹툰처럼", "Webtoon"), PageMode::Strip)];
        if page.choose(tr("보는 방식", "Viewing mode"), tr("처음 여는 만화에 씁니다", "For comics you open for the first time"), &all, &mut pages) {
            page.config.one_page = pages == PageMode::Single;
            page.config.comics = if pages == PageMode::Strip { PageMode::Strip } else { PageMode::Comic };
        }
    }
    let ways = [(tr("왼쪽에서", "From the left"), false), (tr("오른쪽에서", "From the right"), true)];
    page.choice(All, tr("읽는 방향", "Reading direction"), tr("오른쪽에서: 일본 만화 · 시리즈마다 따로 기억합니다", "From the right: Japanese comics · kept per series"), &ways, |c| &mut c.right_to_left);
    page.switch(Experts, tr("이름으로 만화 알아보기", "Recognize comics by name"), tr("‘3권’이나 ‘12화’처럼 생긴 이름이면 만화책으로 엽니다", "Names that look like ‘Vol. 3’ or ‘Ch. 12’ are opened as comics"), |c| &mut c.recognize);
    page.switch(All, tr("표지는 혼자 두기", "Keep the cover on its own"), tr("두 쪽의 짝이 맞지 않으면 바꿔 보세요 · 책마다 따로 바꿀 수도 있습니다", "Change this if the pages do not match up · can also be set for each book"), |c| &mut c.cover_alone);

    page.heading(tr("화면", "Screen"));
    let detail = tr("가까이 가면: 위아래 끝에 가기 전에는 숨어 있습니다", "Near edges: only at top or bottom");
    page.choice_of(tr("도구가 나타날 때", "Show tools"), detail, &named(&CONTROLS)[..2], &named(&CONTROLS), |c| &mut c.comic_controls);
    page.choice(All, tr("쪽 번호", "Page number"), tr("도구가 숨어 있는 동안", "While the tools are hidden"), &named(&COUNTERS), |c| &mut c.comic_counter);

    page.heading(tr("책장", "Pages"));
    page.switch(All, tr("책장 넘기는 효과", "Page-turning effect"), tr("종이를 넘기듯이 다음 쪽으로 갑니다", "Moves on as if you turned a sheet of paper"), |c| &mut c.flip);
    let speeds = [(tr("천천히", "Slow"), Speed::Slow), (tr("보통", "Normal"), Speed::Usual), (tr("빠르게", "Fast"), Speed::Fast)];
    page.choice(Experts, tr("넘어가는 빠르기", "Turning speed"), "", &speeds, |c| &mut c.flip_speed);
    page.switch(All, tr("흰 여백 자르기", "Trim white margins"), tr("스캔한 만화의 가장자리를 잘라 내고 더 크게 봅니다", "Cuts off the edges of scanned comics to show them larger"), |c| &mut c.trim);

    page.heading(tr("또렷하게 볼 때", "Clearer view"));
    let contrasts = [(tr("약하게", "Low"), Amount::Small), (tr("보통", "Normal"), Amount::Usual), (tr("강하게", "High"), Amount::Large)];
    page.choice(All, tr("대비", "Contrast"), tr("빛바랜 책이나 스캔본을 보다가 E를 누르면 켜집니다", "For faded scans; press E to turn it on"), &contrasts, |c| &mut c.contrast);
    let sharpnesses = [(tr("안 함", "Off"), Sharpness::None), (tr("약하게", "Low"), Sharpness::Small), (tr("보통", "Normal"), Sharpness::Usual), (tr("강하게", "High"), Sharpness::Large)];
    page.choice(All, tr("선명도", "Sharpness"), tr("책마다 기억하고, 파일은 그대로 둡니다", "Per book; the file is not changed"), &sharpnesses, |c| &mut c.sharpness);

    page.heading(tr("웹툰처럼 이어 볼 때", "Scrolling like a webtoon"));
    let pixels = |n| if n == 0 { tr("없음", "None").to_string() } else { trf!("{n}픽셀", "{n} pixels") };
    page.number(Experts, tr("그림 폭", "Picture width"), tr("Ctrl을 누르고 휠을 굴려도 바뀝니다", "You can also hold Ctrl and turn the wheel"), &[480, 640, 820, 1000, 1200, 1600], pixels, |c| &mut c.strip_width);
    page.number(Experts, tr("그림 사이 간격", "Space between pictures"), "", &[0, 8, 16, 32, 64], pixels, |c| &mut c.strip_gap);

    page.heading(tr("이어 읽기", "Reading on"));
    page.switch(Experts, tr("보던 쪽 기억하기", "Remember the page"), tr("다음에 열면 그 쪽부터 이어 봅니다", "Continues from there next time"), |c| &mut c.remember_page);
    page.choice(Experts, tr("다음 권", "Next volume"), tr("마지막 쪽에서 한 번 더 넘기면", "When you go on after the last page"), &named(&NEXT_VOLUMES), |c| &mut c.next_volume);
}

fn reader(page: &mut Page) {
    page.heading(tr("전자책을 열 때", "Opening books"));
    page.choice(All, tr("창 크기", "Window size"), tr("그대로: 지난번에 쓰던 크기", "As before: the size it had last time"), &named(&WINDOWS), |c| &mut c.book_window);
    let pages = [(tr("알아서", "Automatic"), BookPages::Auto), (tr("한 쪽", "One page"), BookPages::One), (tr("두 쪽", "Two pages"), BookPages::Two)];
    page.choice(All, tr("나란히 놓는 쪽", "Pages side by side"), tr("알아서: 창이 넓으면 두 쪽", "Automatic: two if the window is wide"), &pages, |c| &mut c.book_pages);

    page.heading(tr("글자", "Text"));
    page.choice(All, tr("글꼴", "Font"), tr("책 글꼴: 책에 들어 있는 글꼴을 씁니다", "Book font: the one inside the book"), &typeset::choices(), |c| &mut c.book_font);
    let size = |n: u32| n.to_string();
    page.number(All, tr("글자 크기", "Text size"), tr("책을 보다가 +와 −를 눌러도 바뀝니다", "You can also press + and − while reading"), &[14, 16, 18, 20, 22, 24, 28, 32], size, |c| &mut c.book_size);
    let percent = |n| format!("{n}%");
    page.number(All, tr("줄 간격", "Line spacing"), "", &[130, 150, 170, 190, 210], percent, |c| &mut c.book_spacing);
    page.switch(Experts, tr("오른쪽 끝 맞추기", "Justify the right edge"), tr("끄면 줄의 길이가 조금씩 달라집니다", "If off, the lines vary a little in length"), |c| &mut c.justify);

    page.heading(tr("종이", "Paper"));
    let papers = [(tr("알아서", "Automatic"), Paper::Auto), (tr("흰색", "White"), Paper::White), (tr("미색", "Cream"), Paper::Cream), (tr("검정", "Black"), Paper::Dark)];
    page.choice(All, tr("종이 색", "Paper color"), tr("알아서: 어두운 화면에서는 종이도 어둡게", "Automatic: dark paper when the app is dark"), &papers, |c| &mut c.paper);
    let margins = [(tr("좁게", "Narrow"), Amount::Small), (tr("보통", "Normal"), Amount::Usual), (tr("넓게", "Wide"), Amount::Large)];
    page.choice(All, tr("여백", "Margins"), tr("글의 양옆에 비워 두는 곳", "Space at both sides of the text"), &margins, |c| &mut c.book_margin);
    page.switch(Experts, tr("책 이름과 쪽 번호", "Book title and page number"), tr("글의 위아래에 작게 적어 둡니다", "In small letters above and below the text"), |c| &mut c.book_notes);

    page.heading(tr("화면", "Screen"));
    let detail = tr("가까이 가면: 위아래 끝에 가기 전에는 숨어 있습니다", "Near edges: only at top or bottom");
    page.choice_of(tr("도구가 나타날 때", "Show tools"), detail, &named(&CONTROLS)[..2], &named(&CONTROLS), |c| &mut c.book_controls);

    page.heading(tr("다른 파일", "Other files"));
    page.switch(All, tr("TXT 파일도 여기서 읽기", "Read TXT files here"), tr("끄면 두 번 눌렀을 때 Windows의 기본 앱으로 엽니다", "If off, a double-click opens them in the default app"), |c| &mut c.open_texts);
    page.switch(All, tr("PDF 파일도 여기서 보기", "View PDF files here"), tr("만화책처럼 펼쳐 봅니다 · 끄면 기본 앱으로 엽니다", "Opens them like comics · if off, in the default app"), |c| &mut c.open_pdfs);

    page.heading(tr("만화책과 함께 쓰는 옵션", "Options shared with comics"));
    page.switch(All, tr("책장 넘기는 효과", "Page-turning effect"), tr("종이를 넘기듯이 다음 쪽으로 갑니다", "Moves on as if you turned a sheet of paper"), |c| &mut c.flip);
    page.switch(Experts, tr("읽던 곳 기억하기", "Remember where I stopped"), tr("다음에 열면 그 쪽부터 이어 봅니다", "Continues from there next time"), |c| &mut c.remember_page);
    page.choice(Experts, tr("다음 권", "Next volume"), tr("마지막 쪽에서 한 번 더 넘기면", "When you go on after the last page"), &named(&NEXT_VOLUMES), |c| &mut c.next_volume);
}

fn videos(page: &mut Page, picked: &Picked) {
    page.heading(tr("동영상을 열 때", "Opening videos"));
    page.switch(All, tr("동영상과 음악도 여기서 재생", "Play videos and music here"), tr("압축을 풀지 않고 재생합니다 · 끄면 기본 앱으로 엽니다", "Plays them without extracting · if off, in the default app"), |c| &mut c.open_videos);
    page.switch(All, tr("반복해서 보기", "Repeat"), tr("끝까지 보면 처음부터 다시 재생합니다", "Starts over when the video ends"), |c| &mut c.video_loop);
    page.switch(All, tr("보던 곳 기억하기", "Remember where I stopped"), tr("다음에 열면 그곳부터 이어서 재생합니다 · 1분이 넘는 동영상만", "Continues from there next time · only for videos longer than a minute"), |c| &mut c.remember_video);
    let percent = |n| format!("{n}%");
    let detail = match page.config.video_wheel {
        VideoWheel::Volume => VOLUME_BY_WHEEL.get(),
        VideoWheel::Seek => "",
    };
    page.number(All, tr("소리 크기", "Volume"), detail, &[20, 40, 60, 80, 100], percent, |c| &mut c.video_volume);

    page.heading(tr("화면", "Screen"));
    let detail = tr("가까이 가면: 위아래 끝에 가기 전에는 숨어 있습니다", "Near edges: only at top or bottom");
    page.choice_of(tr("도구가 나타날 때", "Show tools"), detail, &named(&CONTROLS)[..2], &named(&CONTROLS), |c| &mut c.video_controls);
    tab_key(page);

    page.heading(tr("자막", "Subtitles"));
    page.switch(All, tr("자막 보기", "Show subtitles"), tr("이름이 비슷한 자막 파일을 알아서 찾습니다 · 보다가 C를 눌러도 바뀝니다", "Finds subtitle files with similar names · C switches them while watching"), |c| &mut c.video_subtitles);
    page.number(All, tr("글자 크기", "Subtitle size"), tr("창의 크기에 맞춘 크기가 100%입니다", "100% is the size that suits the window"), &[60, 80, 100, 120, 140, 170, 200], percent, |c| &mut c.subtitle_size);
    page.switch(All, tr("자막 배경", "Subtitle background"), tr("자막 뒤에 어두운 상자를 깔아 줍니다", "Puts a dark box behind subtitles"), |c| &mut c.subtitle_background);

    page.heading(tr("압축파일 안의 동영상", "Videos in archives"));
    // Half of what this computer has is the most.
    let memory = util::memory().0;
    let sizes: Vec<u32> = [256, 512, 1024, 2048, 4096, 8192, 16384].into_iter().filter(|mb| (*mb as u64) << 21 <= memory).collect();
    let size = |n: u32| if n.is_multiple_of(1024) { format!("{} GB", n / 1024) } else { format!("{n} MB") };
    // This counts for each film, and what counts is how large it is when it is not packed any more.
    let detail = tr("한 편을 푼 크기가 이보다 크면 메모리 대신 디스크에 풉니다", "Videos larger than this are extracted to disk instead of memory");
    page.number(All, tr("메모리 한도", "Memory limit"), detail, &sizes, size, |c| &mut c.video_memory);

    page.heading(tr("Windows가 모르는 형식", "Formats Windows does not know"));
    if page.action("FFmpeg", tr("재생을 돕는 프로그램입니다 · 필요할 때 공식 빌드를 받습니다", "Helps with playback · downloads the official build when needed"), tr("공식 사이트", "Official site"), true) {
        page.ui.later(|_| shell::open_address(update::FFMPEG_PAGE));
    }
    page.folder(Experts, tr("FFmpeg가 있는 폴더", "FFmpeg folder"), tr("이 컴퓨터에 있으면 알아서 찾습니다", "Found by itself if it is on this computer"), tr("ffmpeg.exe가 있는 폴더", "Folder with ffmpeg.exe"), picked, |c| &mut c.ffmpeg_path);
}

/// What the mouse does while films and music are played.
fn film_mouse(page: &mut Page) {
    page.heading(tr("마우스", "Mouse"));
    let wheels = [(tr("소리 크기", "Volume"), VideoWheel::Volume), (tr("5초 이동", "Skip 5 s"), VideoWheel::Seek)];
    page.choice(All, tr("마우스 휠", "Mouse wheel"), tr("5초 이동: 위로 굴리면 앞으로, 아래로 굴리면 뒤로 갑니다", "Skip 5 s: up goes forward, down goes back"), &wheels, |c| &mut c.video_wheel);
    let plays = tr("재생 / 일시정지", "Play / Pause");
    let clicks = [(tr("안 함", "Nothing"), VideoClick::Nothing), (plays, VideoClick::PlayPause)];
    page.choice(All, tr("한 번 누르기", "Click"), tr("두 번 누르기도 쓰면, 한 번인지 잠깐 기다렸다가 반응합니다", "Waits a moment if a double-click does something too"), &clicks, |c| &mut c.video_click);
    let few = [(tr("전체 화면", "Full screen"), VideoDoubleClick::FullScreen), (plays, VideoDoubleClick::PlayPause)];
    let all = [few[0], few[1], (tr("닫기", "Close"), VideoDoubleClick::Close), (tr("안 함", "Nothing"), VideoDoubleClick::Nothing)];
    page.choice_of(tr("두 번 누르기", "Double-click"), tr("동영상을 빠르게 두 번 누르면", "When you click a video twice quickly"), &few, &all, |c| &mut c.video_double_click);
    let middle = [
        (tr("안 함", "Nothing"), VideoMiddleClick::Nothing),
        (tr("전체 화면", "Full screen"), VideoMiddleClick::FullScreen),
        (plays, VideoMiddleClick::PlayPause),
        (tr("음소거", "Mute"), VideoMiddleClick::Mute),
        (tr("닫기", "Close"), VideoMiddleClick::Close),
    ];
    page.choice(Experts, tr("휠 누르기", "Wheel click"), tr("마우스의 가운데 단추", "The middle button of the mouse"), &middle, |c| &mut c.video_middle_click);
}

/// The same for photos, comics and PDF files.
fn photo_mouse(page: &mut Page) {
    page.heading(tr("마우스", "Mouse"));
    let wheels = [(tr("사진 넘기기", "Next picture"), Wheel::Pages), (tr("확대·축소", "Zoom"), Wheel::Zoom)];
    page.choice(All, tr("마우스 휠", "Mouse wheel"), tr("Ctrl을 누르고 굴리면 반대로 합니다", "Hold Ctrl to do the opposite"), &wheels, |c| &mut c.wheel);
    let few = [(tr("확대", "Zoom"), DoubleClick::Zoom), (tr("전체 화면", "Full screen"), DoubleClick::FullScreen)];
    let all = [few[0], few[1], (tr("닫기", "Close"), DoubleClick::Close), (tr("안 함", "Nothing"), DoubleClick::Nothing)];
    page.choice_of(tr("두 번 누르기", "Double-click"), tr("사진을 빠르게 두 번 누르면", "When you click a picture twice quickly"), &few, &all, |c| &mut c.double_click);
    let middle = [(tr("안 함", "Nothing"), MiddleClick::Nothing), (tr("전체 화면", "Full screen"), MiddleClick::FullScreen), (tr("실제 크기", "Actual size"), MiddleClick::Actual), (tr("닫기", "Close"), MiddleClick::Close)];
    page.choice(Experts, tr("휠 누르기", "Wheel click"), tr("마우스의 가운데 단추", "The middle button of the mouse"), &middle, |c| &mut c.middle_click);
    page.switch(Experts, tr("양옆을 눌러 넘기기", "Click the sides to turn"), tr("사진의 왼쪽이나 오른쪽 끝을 누르면 넘어갑니다", "A click at the left or right edge of a picture moves on"), |c| &mut c.click_sides);
}

/// How many of these rows are not what they were at first, whether they are shown or not.
fn changes_of_mouse(config: &Config, is_viewer: bool) -> usize {
    let usual = Config::usual();
    let changes = if is_viewer {
        [config.wheel != usual.wheel, config.double_click != usual.double_click, config.middle_click != usual.middle_click, config.click_sides != usual.click_sides]
    } else {
        [config.video_wheel != usual.video_wheel, config.video_click != usual.video_click, config.video_double_click != usual.video_double_click, config.video_middle_click != usual.video_middle_click]
    };
    changes.into_iter().filter(|is_changed| *is_changed).count()
}

fn reset_mouse(config: &mut Config, is_viewer: bool) {
    let usual = Config::usual();
    if is_viewer {
        (config.wheel, config.double_click, config.middle_click, config.click_sides) = (usual.wheel, usual.double_click, usual.middle_click, usual.click_sides);
    } else {
        (config.video_wheel, config.video_click, config.video_double_click, config.video_middle_click) = (usual.video_wheel, usual.video_click, usual.video_double_click, usual.video_middle_click);
    }
}

pub const SAME_NAMES: [(Text, SameNames); 5] = [
    (Text("물어보기", "Ask"), SameNames::Ask),
    (Text("둘 다 남기기", "Keep both"), SameNames::KeepBoth),
    (Text("덮어쓰기", "Overwrite"), SameNames::Overwrite),
    (Text("오래된 것만 덮어쓰기", "Overwrite older only"), SameNames::OverwriteOlder),
    (Text("건너뛰기", "Skip"), SameNames::Skip),
];

fn extracting(page: &mut Page, picked: &Picked) {
    page.heading(tr("다 풀고 나서", "After extracting"));
    let after = [(tr("닫기", "Close"), After::Close), (tr("폴더 열기", "Open folder"), After::OpenFolder), (tr("그대로", "Stay"), After::Stay)];
    page.choice(All, tr("다 풀면", "When done"), tr("진행 창을 어떻게 할지", "What to do with the progress window"), &after, |c| &mut c.after);
    page.number(Experts, tr("창이 닫히기까지", "Time until it closes"), tr("마우스를 창 위로 옮기면 닫히지 않습니다", "It stays open while the mouse is over it"), &[10, 24, 50, 100, 300], tenths, |c| &mut c.after_time);
    page.choice(All, tr("풀고 삭제", "Extract and delete"), tr("압축파일을 어떻게 지울지", "How to delete the archive"), &[(tr("휴지통으로", "Recycle Bin"), false), (tr("바로 삭제", "For good"), true)], |c| &mut c.delete_for_good);

    page.heading(tr("푸는 곳", "Where to extract"));
    page.folder(Experts, tr("폴더", "Folder"), tr("압축파일이 있는 폴더", "Folder of the archive"), tr("압축을 풀 폴더", "Folder to extract to"), picked, |c| &mut c.extract_to);
    let folders = [(tr("알아서", "Automatic"), NewFolder::Smart), (tr("항상", "Always"), NewFolder::Always), (tr("안 만들기", "Never"), NewFolder::Never)];
    page.choice(Experts, tr("새 폴더 만들기", "Create a new folder"), tr("알아서: 이미 폴더에 담겨 있으면 그대로 풉니다", "Automatic: only when it is needed"), &folders, |c| &mut c.new_folder);
    page.switch(All, tr("폴더가 하나뿐이면 그대로 풀기", "Use a single folder as it is"), tr("이름이 다르더라도 폴더를 한 겹 더 만들지 않습니다", "Even if its name is different, no extra folder is put around it"), |c| &mut c.unwrap_single);
    page.choice(Experts, tr("같은 이름이 있으면", "If names already exist"), tr("새 폴더 없이 풀 때 생기는 일입니다", "Only happens without a new folder"), &named(&SAME_NAMES), |c| &mut c.same_names);

    page.heading(tr("파일", "Files"));
    page.switch(Experts, tr("쓸모없는 파일 빼기", "Leave out useless files"), tr("맥과 Windows가 남긴 __MACOSX, .DS_Store, Thumbs.db 따위", "__MACOSX, .DS_Store, Thumbs.db and the like from Macs and Windows"), |c| &mut c.without_junk);
    page.switch(Experts, tr("수정한 날짜 살리기", "Keep modified dates"), tr("끄면 모두 푼 날짜가 됩니다", "If off, files get the date of extracting"), |c| &mut c.keep_times);
    let marks = [(tr("위험한 것만", "Risky ones"), Marks::Risky), (tr("모두", "All"), Marks::All), (tr("안 함", "None"), Marks::None)];
    let detail = if page.config.marks == Marks::None {
        tr("안 함: Windows가 위험한 파일을 걸러 주지 못합니다", "None: Windows cannot screen dangerous files")
    } else {
        tr("인터넷에서 받은 파일이라고 Windows에 알립니다", "Marks files as coming from the internet")
    };
    page.choice(Experts, tr("인터넷 표시", "Internet mark"), detail, &marks, |c| &mut c.marks);
    let name = |page| match page {
        0 => tr("알아서", "Automatic").to_string(),
        other => crate::shelf::encoding(other).map_or_else(|| trf!("코드 페이지 {other}", "Code page {other}"), str::to_string),
    };
    page.number(Experts, tr("옛날 ZIP의 글자", "Letters in old ZIP files"), tr("파일 이름이 깨져 보일 때 정해 줍니다", "Set this if file names look garbled"), &[0, 932, 936, 949, 950, 65001], name, |c| &mut c.code_page);

    page.heading(tr("암호", "Passwords"));
    page.switch(Experts, tr("‘이 암호 기억하기’ 켜 두기", "Turn on ‘Remember password’"), tr("암호를 물어볼 때 미리 표시해 둡니다", "It is already checked when you are asked for a password"), |c| &mut c.remember_passwords);
}

fn compressing(page: &mut Page, picked: &Picked, leave_out: &mut Edit) {
    page.heading(tr("새 압축파일", "New archives"));
    page.choice(All, tr("형식", "Format"), tr("ZIP은 어디서나 열리고, 7z는 더 작습니다", "ZIP opens anywhere, 7z is smaller"), &[("ZIP", Kind::Zip), ("7z", Kind::SevenZip)], |c| &mut c.format);
    page.choice_of(tr("압축률", "Compression"), tr("알아서: 사진과 영상은 그대로 담습니다", "Automatic: pictures and videos are stored as they are"), &named(&compress::FEW_LEVELS), &named(&compress::LEVELS), |c| &mut c.level);
    page.folder(Experts, tr("저장할 곳", "Save in"), tr("원본이 있는 폴더", "Folder of the originals"), tr("압축파일을 저장할 폴더", "Folder for the archive"), picked, |c| &mut c.pack_to);
    page.switch(Experts, tr("이름에 날짜 붙이기", "Add the date to the name"), &trf!("‘여행’을 압축하면 ‘여행 {}’", "‘Trip’ becomes ‘Trip {}’", shell::today()), |c| &mut c.date_in_name);

    compress::method_rows(page, None);

    page.heading(tr("암호를 걸 때", "With a password"));
    compress::encryption_row(page);
    page.switch(Experts, tr("7z는 파일 이름도 숨기기", "Hide file names in 7z too"), tr("암호를 넣기 전에는 목록도 보이지 않습니다", "Not even the list is shown without the password"), |c| &mut c.hide_names);

    compress::content_rows(page, leave_out);

    page.heading(tr("만들고 나서", "Afterwards"));
    page.switch(Experts, tr("검사하기", "Check the archive"), tr("압축파일을 처음부터 끝까지 한 번 더 읽어 봅니다", "Reads the archive once more from beginning to end"), |c| &mut c.verify);
    page.switch(Experts, tr("원본 삭제 켜 두기", "Turn on deleting originals"), tr("압축 창의 ‘압축한 뒤 원본 삭제’를 미리 켜 둡니다", "‘Delete originals after compressing’ is already on in the window"), |c| &mut c.delete_sources);
    page.choice(All, tr("압축하고 삭제", "Compress and delete"), tr("원본을 어떻게 지울지", "How to delete the originals"), &[(tr("휴지통으로", "Recycle Bin"), false), (tr("바로 삭제", "For good"), true)], |c| &mut c.delete_sources_for_good);
}

/// "ZIP은 반디집, 사진은 PicView로 열립니다"
fn programs() -> String {
    let name = |extension| explorer::current_program(extension).unwrap_or_else(|| tr("정해지지 않음", "not set").into());
    trf!("지금 ZIP: {}  ·  JPG: {}", "Now ZIP: {}  ·  JPG: {}", name("zip"), name("jpg"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::shortcuts::{Action, PlayerAction, ViewerAction};

    /// A window behind another one is drawn again and again, too, for example while the mouse moves over it.
    #[test]
    fn nobody_looks_again_while_the_window_is_behind() {
        let mut settings = Settings::new(Tab::General);
        assert!(settings.known.is_none() && settings.looking.is_none());
        let looks = Arc::new(AtomicUsize::new(0));
        let mut frame = |is_active: bool| {
            let count = looks.clone();
            let is_read = settings.refresh(is_active, Waker::none(), move || {
                count.fetch_add(1, Ordering::Relaxed);
                Known { installed: None, is_alike: false, is_own: false, menu: false, programs: String::new(), passwords: 1, recent: 2, books: 3, films: 4 }
            });
            // Until it has been found, so that all of them are counted.
            while let Some(looking) = &settings.looking {
                if let Some(found) = looking.poll() {
                    (settings.known, settings.looking) = (found.ok(), None);
                }
                std::thread::yield_now();
            }
            assert_eq!(settings.known.as_ref().map(|k| k.books), Some(3));
            is_read
        };
        // It may be opened behind another window.
        assert_eq!([false, false, false].map(&mut frame), [true, false, false]);
        assert_eq!([true, true, true].map(&mut frame), [true, false, false]);
        assert_eq!([false; 100].map(&mut frame), [false; 100]);
        assert_eq!([true, true, false].map(&mut frame), [true, false, false]);
        assert_eq!(looks.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn times_are_easy_to_read() {
        assert_eq!([10, 17, 24, 100, 600].map(tenths), ["1초", "1.7초", "2.4초", "10초", "1분"]);
        assert_eq!([4, 60, 90, 600].map(seconds), ["4초", "1분", "90초", "10분"]);
    }

    /// Everything of the tab that is shown, and nothing else, can be reset and brought back.
    #[test]
    fn keyrows_and_mouse_are_reset_together() {
        let c = Canvas::offscreen(580.0, 600.0, 1.0).unwrap();
        let mut state = crate::ui::State::default();
        let mut config = Config {
            wheel: Wheel::Zoom,
            click_sides: !Config::default().click_sides,
            video_wheel: VideoWheel::Seek,
            video_middle_click: VideoMiddleClick::Mute,
            shortcuts: "player.play=K;viewer.keep=J".into(),
            ..Config::default()
        };
        let before = config.clone();
        // The row below the one that says what all of this is for.
        let style = Ui::begin(&c, crate::theme::DARK, &mut state).style;
        let button = (540.0, style.option_head + style.option_row * 1.5);
        // Comes from a film, or from pictures. Whoever sees less does not keep what is hidden.
        for (from, is_viewer, expert) in [(Tab::Videos, false, false), (Tab::Comics, true, false), (Tab::Viewer, true, true)] {
            let mut settings = Settings::new(from);
            settings.tab = Tab::Controls;
            config = Config { expert, ..before.clone() };
            let mut frame = |settings: &mut Settings, config: &mut Config, pressed, released| {
                (state.input.mouse, state.input.pressed, state.input.down, state.input.released) = (button, pressed, pressed, released);
                let mut ui = Ui::begin(&c, crate::theme::DARK, &mut state);
                let bottom = settings.rows(&mut ui, Rect::new(0.0, 0.0, 580.0, 10_000.0), config).1;
                ui.end();
                bottom
            };
            let mut click = |settings: &mut Settings, config: &mut Config| {
                for (pressed, released) in [(false, false), (true, false), (false, true), (false, false)] {
                    frame(settings, config, pressed, released);
                }
                frame(settings, config, false, false)
            };
            let wanted = match is_viewer {
                false => Config { video_wheel: VideoWheel::Volume, video_middle_click: VideoMiddleClick::Nothing, shortcuts: "viewer.keep=J".into(), ..config.clone() },
                true => Config { wheel: Wheel::Pages, click_sides: Config::default().click_sides, shortcuts: "player.play=K".into(), ..config.clone() },
            };
            let changed = config.clone();
            let high = click(&mut settings, &mut config);
            assert!(config == wanted && settings.undo.is_some(), "{from:?}");
            // The way back is where the button was, and the page has not become longer or shorter.
            assert_eq!(click(&mut settings, &mut config), high);
            assert!(config == changed && settings.undo.is_none(), "{from:?}");
        }
        drop(c);
        crate::gfx::shutdown();
    }

    #[test]
    fn help_does_not_name_keys_that_can_be_changed() {
        for Text(korean, english) in [INFO_KEY, VOLUME_BY_WHEEL, RESET_CONTROLS] {
            assert!([korean, english].iter().all(|text| !["Tab", "↑", "↓"].iter().any(|key| text.contains(key))), "{korean}");
        }
        // Whoever looks for the key finds it under this name in both lists.
        assert!([PlayerAction::Info.spec(), ViewerAction::Info.spec()].iter().all(|spec| INFO_KEY.get().contains(spec.label())));
        // A reset takes back what beginners do not see, and says so.
        assert!(RESET_CONTROLS.0.contains("숨은") && RESET_CONTROLS.1.contains("hidden"));
        // It can be read without the mouse: 620 of the dialog, without its margins and the button.
        let c = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        for (detail, button) in [(RESET_CONTROLS.0, "모두 기본값으로"), (RESET_CONTROLS.1, "Reset all")] {
            let (wide, room) = (c.text_width(detail, crate::theme::SMALL), 572.0 - c.text_width(button, STRONG) - 60.0);
            assert!(wide <= room, "{detail} {wide} {room}");
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// The dialog is as wide as it is for everybody, and nobody can scroll to a tab.
    #[test]
    fn there_is_room_for_every_tab() {
        let c = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let row = 620.0 - 24.0;
        for names in [Tab::ALL.map(|tab| tab.label().0), Tab::ALL.map(|tab| tab.label().1)] {
            let padding = Tab::padding(&c, names, row);
            let wide: f32 = names.iter().map(|name| c.text_width(name, STRONG) + padding + 2.0).sum();
            // Closer than that, it is hard to tell where one of them ends.
            assert!(wide <= row + 0.1 && padding >= 14.0, "{wide} {padding} {names:?}");
        }
        assert!(Tab::ALL.iter().enumerate().all(|(at, tab)| *tab as usize == at));
        drop(c);
        crate::gfx::shutdown();
    }
}
