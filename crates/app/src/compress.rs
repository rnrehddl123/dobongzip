//! The form for new archives: a dialog in the main window, or a small window of its own when it is opened
//! from Explorer.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use dz_engine::create::{password_problem, CreateOptions, Kind, Level, Method, PasswordProblem};
use dz_engine::lang::{many, named, tr, Text};
use dz_engine::trf;
use dz_engine::{names, util};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::config::{self, Config, Design, Solid, WindowSize};
use crate::edit::Edit;
use crate::gfx::{Align, Rect};
use crate::job::{CreateRequest, Request};
use crate::jobview;
use crate::options::{
    self, Field,
    For::{All, Experts},
    Page,
};
use crate::prompts::HEADING;
use crate::reach;
use crate::shell;
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Look, Ui};
use crate::window::{self, View, Waker};

pub const LEVELS: [(Text, Level); 6] = [
    (Text("알아서", "Automatic"), Level::Auto),
    (Text("압축 안 함", "Store only"), Level::Store),
    (Text("빠르게", "Fast"), Level::Fast),
    (Text("보통", "Normal"), Level::Normal),
    (Text("작게", "Small"), Level::High),
    (Text("가장 작게", "Smallest"), Level::Best),
];

/// Enough of them for beginners.
pub const FEW_LEVELS: [(Text, Level); 4] = [LEVELS[0], LEVELS[2], LEVELS[3], LEVELS[5]];

const SPLITS: [(Text, Option<u64>); 6] = [
    (Text("안 나눔", "No split"), None),
    (Text::same("20 MB"), Some(20 << 20)),
    (Text::same("100 MB"), Some(100 << 20)),
    (Text::same("1 GB"), Some(1 << 30)),
    // The largest file that fits on a FAT32 stick.
    (Text::same("4 GB"), Some((4 << 30) - (1 << 20))),
    (Text("직접", "Custom"), None),
];

/// Below the folder that is taken instead.
const NOT_REACHED: Text = Text(
    "설정에서 정한 폴더에 연결되지 않아, 대신 이 폴더에 저장합니다. 설정의 ‘압축’에서 전문가용을 켜면 바꿀 수 있습니다.",
    "The folder from the settings cannot be reached, so this one is used. To change it, see Compress in the advanced settings.",
);

/// Height that this takes.
const AWAY: f32 = 53.0;

/// The last one of them, with a number of its own.
const OWN_SPLIT: usize = SPLITS.len() - 1;

pub struct CompressForm {
    sources: Vec<PathBuf>,
    name: Edit,
    folder: PathBuf,
    /// Where the archive would have gone if that could be reached.
    away: Option<PathBuf>,
    /// Belongs to this form alone, until it is made the usual one.
    config: Config,
    usual: Config,
    /// That has just happened.
    saved: bool,
    split: usize,
    /// In megabytes.
    own_split: Edit,
    /// Every one of the files gets an archive of its own.
    each: bool,
    password: Edit,
    leave_out: Edit,
    delete: bool,
    /// Answer of the folder dialog, which runs outside of any frame.
    picked: Rc<RefCell<Option<PathBuf>>>,
    started: bool,
    /// Height of everything between the heading and the buttons.
    content: f32,
    /// Options that apply although beginners do not see them.
    unseen: usize,
    /// Something is wrong with the password.
    complains: bool,
}

/// Name for an archive of these files: like the only one, or like the folder they are in.
fn suggested_name(sources: &[PathBuf], config: &Config) -> String {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty());
    let suggestion = match sources {
        [one] if one.is_dir() => name(one),
        [one] => name(one).map(|n| names::split_extension(&n).0.to_string()),
        several => several.first().and_then(|f| f.parent()).and_then(name),
    };
    let name = suggestion.unwrap_or_else(|| tr("새 압축파일", "New archive").into());
    if config.date_in_name { format!("{name} {}", shell::today()) } else { name }
}

/// Where new archives go: next to the files, unless there is a place for all of them. If that one is on another computer or drive that
/// cannot be reached now, it is returned as well, because somebody has to be told.
fn usual_folder(sources: &[PathBuf], config: &Config, is_folder: impl Fn(&Path) -> bool) -> (PathBuf, Option<PathBuf>) {
    let chosen = config.pack_to.as_ref();
    if let Some(folder) = chosen.filter(|f| is_folder(f)) {
        return (folder.clone(), None);
    }
    let beside = sources.first().and_then(|s| s.parent()).map(Path::to_path_buf);
    (beside.or_else(shell::desktop).unwrap_or_default(), chosen.filter(|f| reach::is_elsewhere(f)).cloned())
}

/// Characters that Windows does not allow in file names are replaced, just like in archives.
/// Names that are too long become shorter, in front of the ending.
fn output(folder: &Path, name: &str, kind: Kind) -> Option<PathBuf> {
    let name = names::safe_components(name.trim()).join("_");
    let ending = format!(".{}", kind.extension());
    let file = if name.to_lowercase().ends_with(&ending) { name.clone() } else { format!("{name}{ending}") };
    (!name.is_empty()).then(|| folder.join(names::numbered(&file, true, 1, 0)))
}

/// Names that stay out of new archives.
pub fn left_out(config: &Config) -> Vec<String> {
    let junk = names::JUNK.iter().filter(|_| !config.pack_junk).map(|name| name.to_string());
    junk.chain(config.leave_out.split([' ', ',', ';']).filter(|name| !name.is_empty()).map(str::to_string)).collect()
}

/// What is set for new archives, in the words of the engine.
fn create_options(config: &Config, output: PathBuf, kind: Kind) -> CreateOptions {
    let known = Method::of(kind);
    let method = if kind == Kind::Zip { config.zip_method } else { config.seven_method };
    let number = |n: u32| (n > 0).then_some(n);
    let sizes = word_sizes(kind, method);
    CreateOptions {
        level: config.level,
        // The usual one is left to 7-Zip.
        method: Some(method).filter(|m| known[1..].contains(m)),
        dictionary: number(config.dictionary).map(|megabytes| (megabytes as u64) << 20),
        // The other format, or another method, may have had it in mind.
        word_size: number(config.word_size).filter(|n| (sizes[1]..=sizes[sizes.len() - 1]).contains(n)),
        solid: match config.solid {
            Solid::Auto => None,
            Solid::Files => Some(0),
            Solid::Small => Some(16 << 20),
            Solid::Medium => Some(256 << 20),
            Solid::Large => Some(4 << 30),
            Solid::Everything => Some(u64::MAX),
        },
        threads: number(config.threads),
        weak_encryption: config.weak_encryption,
        all_times: config.all_times,
        leave_out: left_out(config),
        ..CreateOptions::new(output, kind)
    }
}

/// What becomes of the originals. It is a setting, so the form has to say which way it is.
fn way_of_deleting(config: &Config) -> &'static str {
    if config.delete_sources_for_good { tr("검사 후 원본을 바로 삭제합니다", "Deletes the originals for good after checking") } else { tr("검사 후 원본을 휴지통으로 보냅니다", "Moves the originals to the Recycle Bin after checking") }
}

/// A ZIP without any questions. It never replaces the files, because nobody was asked about that either.
pub fn quick(sources: Vec<PathBuf>) -> Option<Request> {
    quick_with(sources, &Config::load(), reach::is_folder)
}

fn quick_with(sources: Vec<PathBuf>, config: &Config, is_folder: impl Fn(&Path) -> bool) -> Option<Request> {
    let (folder, away) = usual_folder(&sources, config, is_folder);
    let output = output(&folder, &suggested_name(&sources, config), Kind::Zip)?;
    let options = create_options(config, output, Kind::Zip);
    Some(Request::Create(CreateRequest { sources, options, verify: config.verify, delete_sources: false, away }))
}

// ---- rows that the settings have as well ----

/// Lengths that make sense for a method. PPMd counts the characters that it remembers, which is something else altogether.
fn word_sizes(kind: Kind, method: Method) -> &'static [u32] {
    match (method, kind) {
        (Method::Ppmd, Kind::Zip) => &[0, 4, 6, 8, 12, 16],
        (Method::Ppmd, Kind::SevenZip) => &[0, 4, 6, 8, 16, 32],
        _ => &[0, 32, 64, 128, 273],
    }
}

/// The same for the methods of both formats, or of one. If they have nothing in common, PPMd has to stand back.
fn shared_word_sizes(config: &Config, kind: Option<Kind>) -> &'static [u32] {
    let all = [(Kind::Zip, config.zip_method), (Kind::SevenZip, config.seven_method)];
    let mut some = all.into_iter().filter(|(own, method)| kind.is_none_or(|k| k == *own) && method.has_word_size()).peekable();
    let first = some.peek().copied();
    let (own, method) = some.find(|(_, method)| *method != Method::Ppmd).or(first).unwrap_or(all[0]);
    word_sizes(own, method)
}

/// After another method was chosen. A length from the one before would mean something else now.
fn forget_word_size(config: &mut Config, kind: Option<Kind>) {
    if !shared_word_sizes(config, kind).contains(&config.word_size) {
        config.word_size = 0;
    }
}

/// How files are compressed. A form for a single archive leaves out what is not for its `kind`.
pub fn method_rows(page: &mut Page, kind: Option<Kind>) {
    page.heading(tr("압축 방식", "Compression method"));
    let mut methods = Vec::new();
    let rows: [(Kind, &str, &str, Field<Method>); 2] = [
        (Kind::Zip, tr("ZIP 압축 방식", "ZIP method"), tr("Deflate가 아니면 못 여는 프로그램이 많습니다", "Many programs can only open Deflate"), |c| &mut c.zip_method),
        (Kind::SevenZip, tr("7z 압축 방식", "7z method"), tr("PPMd는 글이 많은 파일에 좋습니다", "PPMd is good for files with a lot of text"), |c| &mut c.seven_method),
    ];
    for (own, label, detail, field) in rows {
        if kind.is_none_or(|k| k == own) {
            let all: Vec<(&str, Method)> = Method::of(own).iter().map(|m| (m.name(), *m)).collect();
            let before = *field(page.config);
            page.choice(Experts, label, detail, &all, field);
            let method = *field(page.config);
            if method != before {
                forget_word_size(page.config, kind);
            }
            methods.push(method);
        }
    }
    let usual = |text: String, n: u32| if n == 0 { tr("알아서", "Automatic").to_string() } else { text };
    if methods.iter().any(|m| m.has_dictionary()) {
        // 7-Zip needs up to twelve times as much memory as that.
        let memory = util::memory().0;
        let sizes: Vec<u32> = [0, 1, 4, 16, 32, 64, 128, 256, 512, 1024].into_iter().filter(|mb| ((*mb as u64 * 12) << 20) <= memory).collect();
        let name = |n: u32| usual(if n.is_multiple_of(1024) { format!("{} GB", n / 1024) } else { format!("{n} MB") }, n);
        page.number(Experts, tr("사전 크기", "Dictionary size"), tr("클수록 작아지지만, 그 열 배쯤 되는 메모리를 씁니다", "Larger makes smaller files, but takes about ten times as much memory"), &sizes, name, |c| &mut c.dictionary);
    }
    if methods.iter().any(|m| m.has_word_size()) {
        let name = |n: u32| usual(n.to_string(), n);
        let sizes = shared_word_sizes(page.config, kind);
        page.number(Experts, tr("단어 크기", "Word size"), tr("클수록 조금 더 작아지고 느려집니다", "Larger makes files a little smaller and takes longer"), sizes, name, |c| &mut c.word_size);
    }
    if kind != Some(Kind::Zip) {
        let all = [
            (tr("알아서", "Automatic"), Solid::Auto),
            (tr("파일마다 따로", "Each file on its own"), Solid::Files),
            (tr("16 MB씩", "16 MB each"), Solid::Small),
            (tr("256 MB씩", "256 MB each"), Solid::Medium),
            (tr("4 GB씩", "4 GB each"), Solid::Large),
            (tr("전부 이어서", "All as one"), Solid::Everything),
        ];
        page.choice(Experts, tr("7z로 이어서 압축", "Solid 7z blocks"), tr("길게 이으면 작아지지만, 하나만 꺼낼 때 느립니다", "Long blocks are smaller, but taking out a single file is slow"), &all, |c| &mut c.solid);
    }
    let count = util::cpu_count() as u32;
    let some: Vec<u32> = [0].into_iter().chain((0..8).map(|n| 1 << n).filter(|n| *n < count)).collect();
    let name = |n| if n == 0 { trf!("모두 ({count}개)", "All ({count})") } else { trf!("{n}개", "{n}") };
    page.number(Experts, tr("쓰는 프로세서", "Processors to use"), tr("적게 쓰면 느리지만, 다른 일을 하기 편합니다", "Fewer are slower, but leave room for other work"), &some, name, |c| &mut c.threads);
}

/// Which files go in, and what is stored about them.
pub fn content_rows(page: &mut Page, leave_out: &mut Edit) {
    page.heading(tr("넣을 것", "What goes in"));
    if page.shows(Experts, |c| &mut c.pack_junk) {
        let mut stays_out = !page.config.pack_junk;
        page.flag(tr("쓸모없는 파일 빼기", "Leave out useless files"), tr("Windows와 맥이 남긴 Thumbs.db, desktop.ini, .DS_Store 따위", "Things like Thumbs.db, desktop.ini and .DS_Store left by Windows and Macs"), &mut stays_out);
        page.config.pack_junk = !stays_out;
    }
    page.text(Experts, tr("빼고 싶은 이름", "Names to leave out"), tr("빈칸으로 나누고, *는 아무 글자나", "Separate with spaces; * is any text"), "*.tmp node_modules", leave_out, |c| &mut c.leave_out);
    page.switch(Experts, tr("만든 날짜와 연 날짜도 넣기", "Store created and opened dates too"), tr("끄면 수정한 날짜만 넣습니다", "If off, only the modified date is stored"), |c| &mut c.all_times);
}

// ---- the form ----

impl CompressForm {
    pub fn new(sources: Vec<PathBuf>) -> CompressForm {
        CompressForm::with(sources, Config::load(), reach::is_folder)
    }

    /// As if the folder from the settings could not be reached.
    #[cfg(debug_assertions)]
    pub fn sample(sources: Vec<PathBuf>) -> CompressForm {
        CompressForm::with(sources, Config { pack_to: Some(r"\\nas\share".into()), ..Config::load() }, |_| false)
    }

    fn with(sources: Vec<PathBuf>, config: Config, is_folder: impl Fn(&Path) -> bool) -> CompressForm {
        let (folder, away) = usual_folder(&sources, &config, is_folder);
        CompressForm {
            name: Edit::new(&suggested_name(&sources, &config)),
            folder,
            away,
            sources,
            delete: config.delete_sources,
            usual: config.clone(),
            config,
            saved: false,
            split: 0,
            own_split: Edit::new("700"),
            each: false,
            password: Edit::default(),
            leave_out: Edit::default(),
            picked: Rc::default(),
            started: false,
            content: 0.0,
            unseen: 0,
            complains: false,
        }
    }

    /// Whoever has decided does not have to hear any more about the usual place.
    fn choose(&mut self, folder: PathBuf) {
        self.folder = folder;
        self.away = None;
    }

    /// Hiding names only makes sense together with a password.
    fn can_hide(&self) -> bool {
        self.config.format == Kind::SevenZip && !self.password.is_empty()
    }

    /// Width and height that it needs.
    pub fn size(&self) -> (f32, f32) {
        let more = if self.away.is_some() { AWAY } else { 0.0 };
        if self.config.expert { (560.0, 680.0) } else { (470.0, more + if self.can_hide() { 556.0 } else { 504.0 }) }
    }

    /// What is wrong with the password, if anything.
    fn complaint(&self) -> Option<&'static str> {
        Some(match password_problem(self.config.format, &self.password.text())? {
            PasswordProblem::Characters => tr("ZIP 암호에는 영문·숫자·기호만 쓸 수 있습니다. 한글 암호는 7z로 만들어 주세요.", "ZIP passwords can only have English letters, digits and symbols. Use 7z for other passwords."),
            PasswordProblem::TooLong => tr("ZIP 암호는 99자까지만 쓸 수 있습니다. 더 긴 암호는 7z로 만들어 주세요.", "ZIP passwords can have no more than 99 characters. Use 7z for longer ones."),
        })
    }

    /// `None` if the number makes no sense.
    fn volume_size(&self) -> Option<Option<u64>> {
        if self.split != OWN_SPLIT {
            return Some(SPLITS[self.split].1);
        }
        let megabytes: u64 = self.own_split.text().trim().parse().ok()?;
        (1..=1 << 20).contains(&megabytes).then_some(Some(megabytes << 20))
    }

    /// What is to be done. Nothing as long as something is wrong.
    pub fn requests(&self) -> Vec<Request> {
        let (kind, Some(volume_size), None) = (self.config.format, self.volume_size(), self.complaint()) else { return Vec::new() };
        let request = |sources: &[PathBuf], name: &str| {
            let options = CreateOptions {
                password: Some(self.password.text()).filter(|p| !p.is_empty()),
                encrypt_names: self.can_hide() && self.config.hide_names,
                volume_size,
                ..create_options(&self.config, output(&self.folder, name, kind)?, kind)
            };
            Some(Request::Create(CreateRequest { sources: sources.to_vec(), options, verify: self.config.verify, delete_sources: self.delete, away: None }))
        };
        if self.makes_several() {
            self.sources.chunks(1).filter_map(|one| request(one, &suggested_name(one, &self.config))).collect()
        } else {
            request(&self.sources, &self.name.text()).into_iter().collect()
        }
    }

    fn makes_several(&self) -> bool {
        self.each && self.sources.len() > 1
    }

    /// Draws the form. `Some` when the user has decided: with requests, or none after "cancel".
    pub fn body(&mut self, ui: &mut Ui, card: Rect) -> Option<Option<Vec<Request>>> {
        let (c, t) = (ui.c, ui.t);
        if let Some(folder) = self.picked.take() {
            config::remember_folder(&folder);
            self.choose(folder);
        }
        if !std::mem::replace(&mut self.started, true) {
            ui.s.focus = Some(id("archive-name"));
        }
        let mut head = card.inset_xy(24.0, 20.0);
        // Below the buttons of a window.
        let switch = Rect::new(head.right() - 176.0, card.y + 29.0, 176.0, 30.0);
        options::mode(ui, switch, &mut self.config.expert);
        if self.config.expert != self.usual.expert {
            let expert = self.config.expert;
            self.usual.expert = expert;
            Config::update(|c| c.expert = expert);
            ui.s.animating = true;
        }
        head.w -= switch.w + 16.0;
        c.text(head.cut_top(24.0, 2.0), tr("압축하기", "Compress"), HEADING, Align::Left, t.text);
        let first = self.sources.first().map(|s| s.file_name().unwrap_or(s.as_os_str()).to_string_lossy().into_owned()).unwrap_or_default();
        let what = if self.sources.len() > 1 { trf!("{first} 외 {}개", "{first} and {} more", self.sources.len() - 1) } else { first };
        c.text(head.cut_top(18.0, 0.0), &what, SMALL, Align::Left, t.dim);

        let view = Rect::new(card.x + 1.0, card.y + 74.0, card.w - 2.0, card.h - 74.0 - 66.0);
        let mut enter = false;
        self.content = ui.scroll_area("compress-rows", view, self.content, |ui, rows| {
            let mut body = rows.inset_xy(23.0, 4.0);
            enter = self.archive(ui, &mut body);
            let (more, bottom) = self.details(ui, body);
            enter |= more;
            bottom + 4.0
        });

        let mut row = Rect::new(card.x + 24.0, card.bottom() - 54.0, card.w - 48.0, 38.0);
        let go = ui.button("compress-go", row.cut_right(ui.button_width(tr("압축하기", "Compress"), true), 8.0), Some(icon::ZIP), tr("압축하기", "Compress"), Look::Primary);
        let cancel = ui.button("compress-cancel", row.cut_right(76.0, 14.0), None, tr("취소", "Cancel"), Look::Normal);
        let mut result = None;
        // Only now, because Enter belongs to the button that has the keyboard.
        if cancel || ui.key(VK_ESCAPE) {
            result = Some(None);
        } else if go || enter || ui.key(VK_RETURN) {
            // Not in every frame: there may be thousands of files that get an archive of their own.
            result = Some(self.requests()).filter(|requests| !requests.is_empty()).map(Some);
        }
        if self.unseen > 0 {
            c.text(row, &trf!("전문가용 옵션 {}개도 쓰입니다", self.unseen; "Also in use: {}", many(self.unseen as u64, "advanced option")), SMALL, Align::Left, t.dim);
        }
        result
    }

    /// Name, place, format and password. True when Enter was pressed.
    fn archive(&mut self, ui: &mut Ui, body: &mut Rect) -> bool {
        const LABEL: f32 = 74.0;
        let (c, t, expert) = (ui.c, ui.t, self.config.expert);
        let labelled = |body: &mut Rect, label: &str, height: f32, gap: f32| {
            let mut row = body.cut_top(height, gap);
            c.text(row.cut_left(LABEL, 0.0), label, BODY, Align::Left, t.dim);
            row
        };

        let mut row = labelled(body, tr("이름", "Name"), 38.0, 8.0);
        let ending = format!(".{}", self.config.format.extension());
        c.text(row.cut_right(38.0, 8.0), &ending, STRONG, Align::Left, t.dim);
        let mut enter = false;
        if self.makes_several() {
            c.text(row.inset_xy(11.0, 0.0), tr("원본과 같은 이름", "Same names as the originals"), BODY, Align::Left, t.faint);
        } else {
            enter = ui.field("archive-name", row, &mut self.name, None, tr("새 압축파일", "New archive"), false).1;
        }
        if self.sources.len() > 1 && (expert || self.each) {
            let row = labelled(body, "", 28.0, 8.0);
            ui.checkbox("each", row, &trf!("원본마다 따로 압축하기 (압축파일 {}개)", "Compress each one separately ({} archives)", self.sources.len()), &mut self.each);
        }

        let mut row = labelled(body, tr("저장할 곳", "Save in"), 34.0, if self.away.is_some() { 2.0 } else { 14.0 });
        let change = row.cut_right(72.0, 10.0);
        if ui.button("change-folder", change, None, tr("바꾸기", "Change"), Look::Normal) {
            let (picked, folder) = (self.picked.clone(), self.folder.clone());
            ui.later(move |hwnd| *picked.borrow_mut() = shell::pick_folder(hwnd, tr("압축파일을 저장할 폴더", "Folder for the archive"), Some(&folder)));
        }
        let path = self.folder.to_string_lossy();
        c.text(row, &path, BODY, Align::Left, t.text);
        if c.text_width(&path, BODY) > row.w {
            ui.tip(id("compress-folder"), row, ui.is_over(row), &path);
        }
        if let Some(away) = &self.away {
            let row = labelled(body, "", AWAY - 2.0, 14.0);
            c.paragraph(row, NOT_REACHED.get(), SMALL, Align::Left, t.dim, 17.0, 3);
            ui.tip(id("compress-away"), row, ui.is_over(row), &away.to_string_lossy());
        }

        let row = labelled(body, tr("형식", "Format"), 36.0, 8.0);
        let mut at = (self.config.format == Kind::SevenZip) as usize;
        if ui.segments("kind", row, &[tr("ZIP · 어디서나 열림", "ZIP · opens anywhere"), tr("7z · 더 작게", "7z · smaller")], &mut at) {
            self.config.format = if at == 1 { Kind::SevenZip } else { Kind::Zip };
            let kind = Some(self.config.format);
            forget_word_size(&mut self.config, kind);
        }
        let row = labelled(body, tr("압축률", "Level"), 36.0, 8.0);
        let few = !expert && FEW_LEVELS.iter().any(|(_, level)| *level == self.config.level);
        let levels = if few { &named(&FEW_LEVELS)[..] } else { &named(&LEVELS) };
        let names: Vec<&str> = levels.iter().map(|(name, _)| *name).collect();
        let mut at = levels.iter().position(|(_, level)| *level == self.config.level).unwrap_or(0);
        if few || expert { ui.segments("level", row, &names, &mut at) } else { ui.picker("level", row, &names, &mut at) };
        self.config.level = levels[at].1;

        let count = if expert || self.split == OWN_SPLIT { SPLITS.len() } else { OWN_SPLIT };
        let is_own = self.split == OWN_SPLIT;
        let row = labelled(body, tr("나누기", "Split"), 36.0, if is_own { 8.0 } else { 14.0 });
        let names = SPLITS.map(|(name, _)| name.get());
        if ui.segments("split", row, &names[..count], &mut self.split) && self.split == OWN_SPLIT {
            ui.s.focus = Some(id("own-split"));
        }
        if is_own {
            let mut row = labelled(body, "", 38.0, 14.0);
            enter |= ui.field("own-split", row.cut_left(96.0, 10.0), &mut self.own_split, None, "", false).1;
            let good = self.volume_size().is_some();
            let (text, color) = if good { (tr("MB씩 나눕니다", "MB per part"), t.text) } else { (tr("MB: 1이 넘는 수를 적어 주세요", "MB: enter a number above 1"), t.danger) };
            c.text(row, text, BODY, Align::Left, color);
        }

        let row = labelled(body, tr("암호", "Password"), 38.0, 4.0);
        enter |= ui.field("new-password", row, &mut self.password, None, tr("없으면 비워 두세요", "Leave empty for none"), true).1;
        let eye = Rect::new(row.right() - 35.0, row.y + 4.0, 30.0, 30.0);
        if !self.password.is_empty() {
            let (glyph, tip) = if self.password.reveal { (icon::EYE_OFF, tr("암호 가리기", "Hide password")) } else { (icon::EYE, tr("암호 보기", "Show password")) };
            if ui.icon_button("new-password-eye", eye, glyph, tip, true) {
                self.password.reveal = !self.password.reveal;
            }
        }
        let complaint = self.complaint();
        let message = body.cut_top(if complaint.is_some() { 36.0 } else { 10.0 }, 0.0);
        if let Some(complaint) = complaint {
            c.paragraph(message, complaint, SMALL, Align::Left, t.danger, 17.0, 2);
        }
        if std::mem::replace(&mut self.complains, complaint.is_some()) != complaint.is_some() {
            ui.show_place(message);
        }
        enter
    }

    /// Everything else. Returns whether Enter was pressed, and where it ends.
    fn details(&mut self, ui: &mut Ui, rows: Rect) -> (bool, f32) {
        let (kind, locked, can_hide, usual) = (self.config.format, !self.password.is_empty(), self.can_hide(), self.config == self.usual);
        let mut page = Page::new(ui, &mut self.config, rows, "compress", false);
        if can_hide {
            page.switch(All, tr("파일 이름도 숨기기", "Hide file names too"), tr("암호를 넣기 전에는 목록도 보이지 않습니다", "Not even the list is shown without the password"), |c| &mut c.hide_names);
        }
        if locked && kind == Kind::Zip {
            encryption_row(&mut page);
        }
        let delete = (tr("압축한 뒤 원본 삭제", "Delete originals after compressing"), way_of_deleting(page.config));
        if !page.config.expert {
            page.flag(delete.0, delete.1, &mut self.delete);
        }
        // Without compression there is nothing to choose here.
        if page.config.level != Level::Store {
            method_rows(&mut page, Some(kind));
        }
        content_rows(&mut page, &mut self.leave_out);
        page.heading(tr("만들고 나서", "Afterwards"));
        if self.delete && page.config.expert {
            // It is checked in any case.
            page.flag(delete.0, delete.1, &mut self.delete);
        } else {
            page.switch(Experts, tr("다 만들고 검사하기", "Check the archive when done"), tr("처음부터 끝까지 한 번 더 읽어 봅니다", "Reads it once more from beginning to end"), |c| &mut c.verify);
            if page.config.expert {
                page.flag(delete.0, delete.1, &mut self.delete);
            }
        }
        if page.config.expert {
            self.saved &= usual;
            let detail = match (usual, self.saved) {
                (false, _) => tr("이름과 암호, 나누기와 원본 삭제는 빼고 저장합니다", "Everything but name, password, splitting and deleting originals is saved"),
                (true, false) => tr("지금 기본값과 같습니다", "Same as the current defaults"),
                (true, true) => tr("저장했습니다. 다음에도 이대로 시작합니다", "Saved. It starts like this next time"),
            };
            if page.action(tr("이 옵션을 기본값으로", "Use these options as defaults"), detail, tr("저장", "Save"), !usual) {
                page.config.save(&self.usual);
                self.usual = page.config.clone();
                self.saved = true;
            }
        }
        self.unseen = if page.config.expert { 0 } else { page.changed() };
        (page.entered, page.bottom())
    }
}

/// How ZIP files with a password are encrypted.
pub fn encryption_row(page: &mut Page) {
    let both = [("AES-256", false), ("ZipCrypto", true)];
    page.choice(Experts, tr("ZIP 암호 방식", "ZIP encryption"), tr("ZipCrypto: 탐색기로도 열리지만 약합니다", "ZipCrypto: opens in Explorer too, but is weak"), &both, |c| &mut c.weak_encryption);
}

/// The form as a window of its own.
struct CompressWindow {
    form: CompressForm,
    expert: bool,
}

/// Room above the form for the buttons of the window.
pub const TOP: f32 = 12.0;

impl CompressWindow {
    /// Tall enough for everything that may appear later.
    fn size(form: &CompressForm) -> (f32, f32) {
        let more = if form.away.is_some() { AWAY } else { 0.0 };
        if form.config.expert { (560.0, 700.0 + TOP) } else { (470.0, 556.0 + more + TOP) }
    }
}

/// What a form in a window of its own is written on. The flat design has nothing behind it that could shine through.
pub fn draw_ground(ui: &Ui) {
    let alpha = if window::design() == Design::Classic { 1.0 } else if ui.t.dark { 0.9 } else { 0.8 };
    ui.c.fill(ui.window(), 0.0, ui.t.popup.alpha(alpha));
}

pub fn open(sources: Vec<PathBuf>) {
    let form = CompressForm::new(sources);
    let expert = form.config.expert;
    let (width, height) = CompressWindow::size(&form);
    let options = window::Options {
        title: tr("압축하기 - 도봉집", "Compress - DobongZip").into(),
        width,
        height,
        min: (440.0, 320.0),
        resizable: false,
        place: None,
        on_place: None,
        size: WindowSize::AsBefore,
        over: None,
        small: None,
    };
    let _ = window::open(options, |_: Waker| Box::new(CompressWindow { form, expert }));
}

impl View for CompressWindow {
    fn frame(&mut self, ui: &mut Ui) {
        let window = ui.window();
        draw_ground(ui);
        ui.drag_area(Rect { h: 40.0, ..window });
        ui.caption_buttons(40.0, true, false);
        if let Some(requests) = self.form.body(ui, Rect { y: TOP, h: window.h - TOP, ..window }) {
            if let Some(requests) = requests {
                ui.later(move |_| jobview::open(requests, None, None));
            }
            ui.s.close = true;
        }
        let expert = self.form.config.expert;
        if std::mem::replace(&mut self.expert, expert) != expert {
            let (width, height) = CompressWindow::size(&self.form);
            ui.later(move |hwnd| window::set_size(hwnd, width, height));
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn form(names: &[&str], config: Config) -> CompressForm {
        CompressForm::with(names.iter().map(|n| PathBuf::from(format!(r"C:\없는 폴더\여행\{n}"))).collect(), config, |folder| folder.is_dir())
    }

    fn created(form: &CompressForm) -> Vec<CreateRequest> {
        let only = |request| if let Request::Create(create) = request { Some(create) } else { None };
        form.requests().into_iter().filter_map(only).collect()
    }

    #[test]
    fn requests_match_the_form() {
        let mut form = form(&["a.jpg", "b.jpg"], Config::default());
        let output = |f: &CompressForm| created(f).pop().map(|c| (c.options.output, c.options.encrypt_names, c.options.volume_size));
        assert_eq!(output(&form).unwrap().0, PathBuf::from(r"C:\없는 폴더\여행\여행.zip"));
        form.name.set("사진: 2026/여름.ZIP");
        assert_eq!(output(&form).unwrap().0.file_name().unwrap().to_string_lossy().matches(['/', ':']).count(), 0);
        assert!(output(&form).unwrap().0.to_string_lossy().ends_with(".ZIP"));
        // ZIP cannot handle Korean passwords and very long ones, 7z can.
        for (password, reason) in [("x".repeat(100), "99자"), ("비밀".into(), "한글")] {
            form.password.set(&password);
            assert!(output(&form).is_none() && form.complaint().unwrap().contains(reason), "{password}");
        }
        form.config.format = Kind::SevenZip;
        form.split = 2;
        form.name.set("여름");
        assert_eq!(output(&form).unwrap(), (PathBuf::from(r"C:\없는 폴더\여행\여름.7z"), true, Some(100 << 20)));
        form.name.set("  ");
        assert!(output(&form).is_none());
    }

    #[test]
    fn archives_can_be_split_anywhere() {
        let mut form = form(&["a.iso"], Config::default());
        form.split = OWN_SPLIT;
        let mut size = |text: &str| {
            form.own_split.set(text);
            created(&form).pop().map(|c| c.options.volume_size)
        };
        assert_eq!(size(" 650 "), Some(Some(650 << 20)));
        for wrong in ["", "0", "-5", "zwei", "99999999999999999999"] {
            assert_eq!(size(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn every_file_can_get_its_own_archive() {
        let config = Config { delete_sources: true, verify: true, ..Config::default() };
        let mut form = form(&["a.jpg", "b.txt", "a.png"], config);
        form.each = true;
        // The name in the form does not matter then.
        form.name.set("");
        let all = created(&form);
        let names: Vec<_> = all.iter().map(|c| c.options.output.file_name().unwrap().to_string_lossy().into_owned()).collect();
        // The engine finds another name for the second "a.zip".
        assert_eq!(names, ["a.zip", "b.zip", "a.zip"]);
        assert!(all.iter().all(|c| c.sources.len() == 1 && c.verify && c.delete_sources));
        form.sources.truncate(1);
        assert!(created(&form).is_empty(), "a single one goes by the name in the form");
    }

    #[test]
    fn long_names_keep_their_ending() {
        let mut form = form(&["a.jpg"], Config { format: Kind::SevenZip, ..Config::default() });
        for name in ["가".repeat(400), format!("{}.7z", "가".repeat(400)), format!("{}😀.7z", "가".repeat(251))] {
            form.name.set(&name);
            let file = created(&form)[0].options.output.file_name().unwrap().to_string_lossy().into_owned();
            assert!(file.ends_with("가.7z") && (230..=255).contains(&file.encode_utf16().count()), "{file}");
        }
    }

    /// The NAS is switched off, or the notebook is somewhere else.
    #[test]
    fn a_folder_that_cannot_be_reached_is_replaced_and_told() {
        let sources = [PathBuf::from(r"C:\없는 폴더\여행\a.jpg")];
        let beside = PathBuf::from(r"C:\없는 폴더\여행");
        let to = |folder: &str| Config { pack_to: Some(folder.into()), ..Config::default() };
        let nas = PathBuf::from(r"\\nas\share\압축");
        let config = to(r"\\nas\share\압축");
        assert_eq!(usual_folder(&sources, &config, |_| true), (nas.clone(), None));
        assert_eq!(usual_folder(&sources, &config, |_| false), (beside.clone(), Some(nas.clone())));
        // One on this computer that was deleted does not come back by itself, and that has never been worth a word.
        assert_eq!(usual_folder(&sources, &to(r"C:\없는 폴더\압축"), |_| false), (beside.clone(), None));
        assert_eq!(usual_folder(&sources, &Config::default(), |_| panic!("there is nothing to look for")), (beside.clone(), None));
        // Nothing to put it next to.
        assert_eq!(usual_folder(&[], &config, |_| false), (shell::desktop().unwrap_or_default(), Some(nas.clone())));

        let mut form = CompressForm::with(sources.to_vec(), config.clone(), |_| false);
        let usual = CompressForm::with(sources.to_vec(), config.clone(), |_| true);
        assert_eq!((&form.folder, &form.away, &usual.folder, &usual.away), (&beside, &Some(nas.clone()), &nas, &None));
        assert_eq!((form.size().1, CompressWindow::size(&form).1), (usual.size().1 + AWAY, CompressWindow::size(&usual).1 + AWAY));
        // The form has said so already, and what is set stays as it is.
        let request = created(&form).pop().unwrap();
        assert_eq!((request.options.output, request.away), (beside.join("a.zip"), None));
        assert_eq!(form.config, config);
        form.choose(r"D:\다른 곳".into());
        assert_eq!((form.folder, form.away), (PathBuf::from(r"D:\다른 곳"), None));

        // Without a form, the window that shows the progress has to say it.
        let quick = |is_there: bool| {
            let Some(Request::Create(request)) = quick_with(sources.to_vec(), &config, |_| is_there) else { panic!() };
            (request.options.output, request.away)
        };
        assert_eq!((quick(true), quick(false)), ((nas.join("a.zip"), None), (beside.join("a.zip"), Some(nas.clone()))));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn the_notice_has_enough_room() {
        let c = crate::gfx::Canvas::offscreen(470.0, 600.0, 1.0).unwrap();
        for text in [NOT_REACHED.0, NOT_REACHED.1] {
            let height = c.paragraph_height(470.0 - 2.0 - 46.0 - 74.0, text, SMALL, 17.0, 9);
            assert!(height <= AWAY - 2.0, "{text}: {height}");
        }
    }

    /// Whoever wants the files to be deleted is told what that means, and extracting has nothing to do with it.
    #[test]
    fn the_form_tells_how_originals_are_deleted() {
        let text = |delete_for_good, delete_sources_for_good| way_of_deleting(&Config { delete_for_good, delete_sources_for_good, ..Config::default() });
        assert!(text(false, false).contains("휴지통") && text(true, false).contains("휴지통"));
        assert!(text(false, true).contains("바로 삭제") && text(true, true).contains("바로 삭제"));
    }

    #[test]
    fn names_can_tell_the_date() {
        let config = Config { date_in_name: true, format: Kind::SevenZip, ..Config::default() };
        let own = form(&["a.jpg"], config);
        assert_eq!(created(&own)[0].options.output, PathBuf::from(format!(r"C:\없는 폴더\여행\a {}.7z", shell::today())));
        assert_eq!(shell::today().len(), 10);
    }

    #[test]
    fn every_method_has_lengths_of_its_own() {
        for kind in [Kind::Zip, Kind::SevenZip] {
            for method in Method::of(kind) {
                let sizes = word_sizes(kind, *method);
                assert!(sizes[0] == 0 && sizes.is_sorted());
                // Every one of them reaches the engine, and none that belongs to another method.
                let sent = |word_size| {
                    let config = Config { zip_method: *method, seven_method: *method, word_size, ..Config::default() };
                    create_options(&config, PathBuf::new(), kind).word_size
                };
                assert!(sizes[1..].iter().all(|n| sent(*n) == Some(*n)), "{kind:?} {method:?}");
                let foreign = if *method == Method::Ppmd { 128 } else { 6 };
                assert_eq!((sent(foreign), sent(0)), (None, None), "{kind:?} {method:?}");
            }
        }

        let config = |zip_method, seven_method, word_size| Config { zip_method, seven_method, word_size, ..Config::default() };
        let left = |mut config: Config, kind| {
            forget_word_size(&mut config, kind);
            config.word_size
        };
        // From Deflate to PPMd and back.
        assert_eq!(left(config(Method::Ppmd, Method::Lzma2, 64), Some(Kind::Zip)), 0);
        assert_eq!(left(config(Method::Deflate, Method::Lzma2, 6), Some(Kind::Zip)), 0);
        // What both of them know stays, also when only the format is another one.
        assert_eq!(left(config(Method::Lzma, Method::Lzma2, 64), Some(Kind::SevenZip)), 64);
        assert_eq!(left(config(Method::Ppmd, Method::Ppmd, 6), Some(Kind::SevenZip)), 6);
        assert_eq!(left(config(Method::Ppmd, Method::Ppmd, 12), Some(Kind::SevenZip)), 0);
        // The settings are for both formats at once.
        assert_eq!(shared_word_sizes(&config(Method::Deflate, Method::Ppmd, 0), None), [0, 32, 64, 128, 273]);
        assert_eq!(shared_word_sizes(&config(Method::Ppmd, Method::Lzma, 0), None), [0, 32, 64, 128, 273]);
        assert_eq!(shared_word_sizes(&config(Method::Bzip2, Method::Ppmd, 0), None), [0, 4, 6, 8, 16, 32]);
        assert_eq!(shared_word_sizes(&config(Method::Ppmd, Method::Bzip2, 0), None), [0, 4, 6, 8, 12, 16]);
    }

    /// Beginners get archives like from the first version on.
    #[test]
    fn nothing_is_different_at_first() {
        for kind in [Kind::Zip, Kind::SevenZip] {
            let options = create_options(&Config::default(), PathBuf::from("a"), kind);
            assert_eq!(format!("{options:?}"), format!("{:?}", CreateOptions::new(PathBuf::from("a"), kind)));
        }
    }

    #[test]
    fn experts_decide_everything() {
        let config = Config {
            level: Level::Best,
            zip_method: Method::Bzip2,
            seven_method: Method::Ppmd,
            dictionary: 256,
            word_size: 32,
            solid: Solid::Large,
            threads: 2,
            weak_encryption: true,
            all_times: true,
            pack_junk: false,
            leave_out: "*.tmp, node_modules;x".into(),
            ..Config::default()
        };
        let zip = create_options(&config, PathBuf::new(), Kind::Zip);
        let seven = create_options(&config, PathBuf::new(), Kind::SevenZip);
        assert_eq!((zip.level, zip.method, seven.method), (Level::Best, Some(Method::Bzip2), Some(Method::Ppmd)));
        assert_eq!((zip.dictionary, zip.word_size, zip.threads), (Some(256 << 20), Some(32), Some(2)));
        assert_eq!(seven.solid, Some(4 << 30));
        assert!(zip.weak_encryption && zip.all_times);
        assert!(["Thumbs.db", "*.tmp", "node_modules", "x"].iter().all(|name| zip.leave_out.iter().any(|n| n == name)), "{:?}", zip.leave_out);
        // A method that the format does not know is as good as none.
        let odd = Config { zip_method: Method::Lzma2, ..Config::default() };
        assert_eq!(create_options(&odd, PathBuf::new(), Kind::Zip).method, None);
    }
}
