//! What the keys do while a film is played or pictures are looked at, and how somebody changes that.
//!
//! - The player and the viewer are two scopes. A key may mean something else in each of them.
//! - Every action has the keys that it always had. The first one is its own and stands in menus. The others are spare keys: they go on
//!   working when somebody gives the action another key, and give way as soon as another action wants to have them.
//! - Shift does not matter unless another action has the same key together with Shift. Ctrl and Alt always matter.
//! - Only what is different from the beginning is written down, in a single line: `player.mute=K;viewer.keep=F`.
//! - **From right to left**, the page on the left comes next. So the arrows ← and → change places for everything that turns pages
//!   ([`Habit::Turns`]), together with whatever is held down with them, and whoever bound them. All other keys keep their meaning, so a
//!   `D` for the next page is the next page in every book. Because of this an arrow that turns pages keeps the opposite one from
//!   everything that does not, see [`overlap`].

use std::fmt;
use std::marker::PhantomData;

use dz_engine::lang::{tr, Text};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::ui::{Key, Ui};

// ---- keys ----

/// A key, and what is held down with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyChord {
    pub vk: u32,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

const ESCAPE: KeyChord = plain(VK_ESCAPE);
pub const ENTER: KeyChord = plain(VK_RETURN);

/// Digits and letters have the code of their character, in the same order.
const DIGITS: &str = "0123456789";
const LETTERS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
/// From [`VK_F8`] on. The ones before it stand in [`NAMES`].
const F_KEYS: [&str; 17] = ["F8", "F9", "F10", "F11", "F12", "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24"];

/// All other keys with a name: how it is written down, and how people read it.
const NAMES: [(VIRTUAL_KEY, &str, &str); 48] = [
    (VK_SPACE, "Space", "Space"),
    (VK_RETURN, "Enter", "Enter"),
    (VK_ESCAPE, "Esc", "Esc"),
    (VK_TAB, "Tab", "Tab"),
    (VK_BACK, "Backspace", "Backspace"),
    (VK_DELETE, "Delete", "Del"),
    (VK_INSERT, "Insert", "Ins"),
    (VK_HOME, "Home", "Home"),
    (VK_END, "End", "End"),
    (VK_PRIOR, "PageUp", "PageUp"),
    (VK_NEXT, "PageDown", "PageDown"),
    (VK_LEFT, "Left", "←"),
    (VK_RIGHT, "Right", "→"),
    (VK_UP, "Up", "↑"),
    (VK_DOWN, "Down", "↓"),
    (VK_OEM_4, "[", "["),
    (VK_OEM_6, "]", "]"),
    (VK_OEM_5, "\\", "\\"),
    (VK_OEM_COMMA, ",", ","),
    (VK_OEM_PERIOD, ".", "."),
    (VK_OEM_2, "/", "/"),
    (VK_OEM_3, "`", "`"),
    (VK_OEM_7, "'", "'"),
    // These stand between the entries or between the keys, so they are written as words.
    (VK_OEM_1, "Semicolon", ";"),
    (VK_OEM_PLUS, "Plus", "+"),
    (VK_OEM_MINUS, "Minus", "−"),
    (VK_ADD, "NumPlus", "Num +"),
    (VK_SUBTRACT, "NumMinus", "Num −"),
    (VK_MULTIPLY, "NumMultiply", "Num *"),
    (VK_DIVIDE, "NumDivide", "Num /"),
    (VK_DECIMAL, "NumDecimal", "Num ."),
    (VK_NUMPAD0, "Num0", "Num 0"),
    (VK_NUMPAD1, "Num1", "Num 1"),
    (VK_NUMPAD2, "Num2", "Num 2"),
    (VK_NUMPAD3, "Num3", "Num 3"),
    (VK_NUMPAD4, "Num4", "Num 4"),
    (VK_NUMPAD5, "Num5", "Num 5"),
    (VK_NUMPAD6, "Num6", "Num 6"),
    (VK_NUMPAD7, "Num7", "Num 7"),
    (VK_NUMPAD8, "Num8", "Num 8"),
    (VK_NUMPAD9, "Num9", "Num 9"),
    (VK_F1, "F1", "F1"),
    (VK_F2, "F2", "F2"),
    (VK_F3, "F3", "F3"),
    (VK_F4, "F4", "F4"),
    (VK_F5, "F5", "F5"),
    (VK_F6, "F6", "F6"),
    (VK_F7, "F7", "F7"),
];

const fn plain(key: VIRTUAL_KEY) -> KeyChord {
    KeyChord { vk: key.0 as u32, ctrl: false, shift: false, alt: false }
}

const fn ctrl(key: VIRTUAL_KEY) -> KeyChord {
    KeyChord { ctrl: true, ..plain(key) }
}

const fn shift(key: VIRTUAL_KEY) -> KeyChord {
    KeyChord { shift: true, ..plain(key) }
}

const fn alt(key: VIRTUAL_KEY) -> KeyChord {
    KeyChord { alt: true, ..plain(key) }
}

/// The two names of a key. `None` for those that cannot be bound: what is only held down, what switches something on the keyboard or
/// changes the language, and everything that Windows or another program is asked for.
fn names(vk: u32) -> Option<(&'static str, &'static str)> {
    const F8: u32 = VK_F8.0 as u32;
    const F24: u32 = VK_F24.0 as u32;
    let one_of = |all: &'static str, at: u32| &all[at as usize..=at as usize];
    let name = match vk {
        0x30..=0x39 => one_of(DIGITS, vk - 0x30),
        0x41..=0x5A => one_of(LETTERS, vk - 0x41),
        F8..=F24 => F_KEYS[(vk - F8) as usize],
        _ => return NAMES.iter().find(|(key, ..)| key.0 as u32 == vk).map(|(_, name, label)| (*name, *label)),
    };
    Some((name, name))
}

/// The key that has one of these names, in capital letters or not.
fn key_called(name: &str) -> Option<u32> {
    let is_it = |its: &str| name.eq_ignore_ascii_case(its);
    match name.as_bytes() {
        [letter] if letter.is_ascii_alphanumeric() => Some(letter.to_ascii_uppercase() as u32),
        _ => {
            let named = NAMES.iter().find(|(_, name, label)| is_it(name) || is_it(label)).map(|(key, ..)| key.0 as u32);
            named.or_else(|| F_KEYS.iter().position(|name| is_it(name)).map(|at| VK_F8.0 as u32 + at as u32))
        }
    }
}

/// What nobody presses by itself to mean something.
fn is_modifier(vk: u32) -> bool {
    [VK_CONTROL, VK_LCONTROL, VK_RCONTROL, VK_SHIFT, VK_LSHIFT, VK_RSHIFT, VK_MENU, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN].iter().any(|key| key.0 as u32 == vk)
}

impl KeyChord {
    pub fn of(key: &Key) -> KeyChord {
        KeyChord { vk: key.code as u32, ctrl: key.ctrl, shift: key.shift, alt: key.alt }
    }

    fn is(self, key: VIRTUAL_KEY) -> bool {
        self.vk == key.0 as u32
    }

    /// "Ctrl+Shift+C". The names that people see are understood as well.
    pub fn parse(text: &str) -> Option<KeyChord> {
        let (mut rest, mut chord) = (text.trim(), KeyChord { vk: 0, ctrl: false, shift: false, alt: false });
        // The key itself may be a plus.
        while let Some((held, key)) = rest.split_once('+').filter(|(held, key)| !held.is_empty() && !key.is_empty()) {
            let held = held.trim();
            let flag = [("Ctrl", &mut chord.ctrl), ("Shift", &mut chord.shift), ("Alt", &mut chord.alt)].into_iter().find(|(name, _)| held.eq_ignore_ascii_case(name));
            *flag?.1 = true;
            rest = key.trim();
        }
        chord.vk = key_called(rest)?;
        Some(chord)
    }

    fn write(self, name: &str) -> String {
        let mut out = String::with_capacity(16);
        if self.ctrl {
            out.push_str("Ctrl+");
        }
        if self.shift {
            out.push_str("Shift+");
        }
        if self.alt {
            out.push_str("Alt+");
        }
        out.push_str(name);
        out
    }

    /// For menus, tooltips and the settings: "Ctrl+G", "←".
    pub fn hint(self) -> String {
        names(self.vk).map_or(String::new(), |(_, label)| self.write(label))
    }

    /// The same with the arrow that points the other way. All other keys stay what they are.
    pub fn mirrored(self) -> KeyChord {
        let (left, right) = (VK_LEFT.0 as u32, VK_RIGHT.0 as u32);
        KeyChord { vk: if self.vk == left { right } else if self.vk == right { left } else { self.vk }, ..self }
    }

    /// Why nothing can be bound to it.
    pub fn problem(self) -> Option<&'static str> {
        if names(self.vk).is_none() {
            return Some(tr("단축키로 쓸 수 없는 키입니다", "This key cannot be used"));
        }
        let with_alt = self.alt && [VK_F4, VK_TAB, VK_SPACE, VK_ESCAPE, VK_DELETE].iter().any(|key| self.is(*key));
        let for_windows = with_alt || self.is(VK_ESCAPE) && (self.ctrl || self.shift) || self.is(VK_F10);
        if for_windows {
            Some(tr("Windows가 쓰는 키입니다", "Windows uses this key"))
        } else if self.is(VK_TAB) && (self.ctrl || self.shift) {
            Some(tr("버튼 사이를 옮겨 다닐 때 쓰는 키입니다", "This key moves between buttons"))
        } else if self.is(VK_W) && self.ctrl && !self.alt {
            // Whoever closes the window with it does not care about Shift.
            Some(tr("창을 닫는 키입니다", "This key closes the window"))
        } else {
            None
        }
    }
}

/// As it is written down.
impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&names(self.vk).map_or(String::new(), |(name, _)| self.write(name)))
    }
}

// ---- actions ----

/// How an action listens to its keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Habit {
    /// However long the key is held down.
    Once,
    /// Again and again as long as it is held down.
    Repeats,
    /// Once, and not together with Shift either.
    Alone,
    /// Repeats, and goes on or back in a book, so ← and → change places when that is read from right to left.
    Turns,
}

pub struct Spec {
    /// As it is written down. This must never change.
    name: &'static str,
    label: Text,
    /// What it belongs to in the settings.
    pub group: Text,
    /// Its own one first, and then the spare ones.
    keys: &'static [KeyChord],
    pub habit: Habit,
}

impl Spec {
    pub fn label(&self) -> &'static str {
        self.label.get()
    }

    pub fn usual(&self) -> &'static [KeyChord] {
        self.keys
    }
}

/// One scope without generics, so the settings and the binding logic are only compiled once.
#[derive(Clone, Copy)]
pub struct Scope {
    pub name: &'static str,
    pub specs: &'static [Spec],
}

pub trait Action: Copy + PartialEq + fmt::Debug + 'static {
    const SCOPE: &'static str;
    const ALL: &'static [Self];
    const SPECS: &'static [Spec];
    const INFO: Scope = Scope { name: Self::SCOPE, specs: Self::SPECS };

    fn index(self) -> usize;

    fn spec(self) -> &'static Spec {
        &Self::SPECS[self.index()]
    }

    /// The keys that it has at first.
    fn usual(self) -> &'static [KeyChord] {
        self.spec().usual()
    }
}

macro_rules! actions {
    ($(#[$note:meta])* $type:ident, $scope:literal: $($group:expr => { $($action:ident = $name:literal, $label:expr, [$($key:expr),*], $habit:ident;)+ })+) => {
        $(#[$note])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $type {
            $($($action,)+)+
        }

        impl Action for $type {
            const SCOPE: &'static str = $scope;
            const ALL: &'static [$type] = &[$($($type::$action,)+)+];
            const SPECS: &'static [Spec] = &[$($(Spec { name: $name, label: $label, group: $group, keys: &[$($key),*], habit: Habit::$habit },)+)+];

            fn index(self) -> usize {
                self as usize
            }
        }
    };
}

actions! {
    /// Films and music. Ctrl+W is not among them, because it closes every window of the program.
    PlayerAction, "player":
    Text("재생", "Playback") => {
        PlayPause = "play", Text("재생 · 잠깐 멈추기", "Play or pause"), [plain(VK_SPACE)], Once;
        SeekBack = "back", Text("5초 뒤로", "Back 5 seconds"), [plain(VK_LEFT)], Repeats;
        SeekForward = "forward", Text("5초 앞으로", "Forward 5 seconds"), [plain(VK_RIGHT)], Repeats;
        LeapBack = "far-back", Text("30초 뒤로", "Back 30 seconds"), [shift(VK_LEFT)], Repeats;
        LeapForward = "far-forward", Text("30초 앞으로", "Forward 30 seconds"), [shift(VK_RIGHT)], Repeats;
        FrameBack = "frame-back", Text("이전 프레임", "Previous frame"), [ctrl(VK_LEFT)], Repeats;
        FrameNext = "frame-next", Text("다음 프레임", "Next frame"), [ctrl(VK_RIGHT)], Repeats;
        GoToStart = "start", Text("처음으로", "Go to the beginning"), [plain(VK_HOME)], Repeats;
        GoToTime = "time", Text("시간으로 이동", "Go to time"), [ctrl(VK_G)], Repeats;
        Loop = "loop", Text("반복 재생", "Repeat"), [plain(VK_R)], Once;
    }
    Text("파일과 챕터", "Files and chapters") => {
        PreviousFile = "previous", Text("이전 파일", "Previous file"), [plain(VK_PRIOR)], Once;
        NextFile = "next", Text("다음 파일", "Next file"), [plain(VK_NEXT)], Once;
        PreviousChapter = "chapter-back", Text("이전 챕터", "Previous chapter"), [ctrl(VK_PRIOR)], Repeats;
        NextChapter = "chapter-next", Text("다음 챕터", "Next chapter"), [ctrl(VK_NEXT)], Repeats;
    }
    Text("소리와 자막", "Sound and subtitles") => {
        VolumeUp = "louder", Text("소리 크게", "Volume up"), [plain(VK_UP)], Repeats;
        VolumeDown = "quieter", Text("소리 작게", "Volume down"), [plain(VK_DOWN)], Repeats;
        Mute = "mute", Text("소리 끄기", "Mute"), [plain(VK_M)], Once;
        AudioTrack = "audio-track", Text("다음 오디오 트랙", "Next audio track"), [plain(VK_A)], Once;
        Subtitles = "subtitles", Text("자막 보기", "Show subtitles"), [plain(VK_C)], Once;
        NextSubtitle = "subtitle-next", Text("다음 자막", "Next subtitles"), [shift(VK_C)], Repeats;
        SubtitleLater = "subtitle-later", Text("자막 0.5초 느리게", "Subtitles 0.5 s later"), [plain(VK_OEM_COMMA)], Repeats;
        SubtitleSooner = "subtitle-sooner", Text("자막 0.5초 빠르게", "Subtitles 0.5 s earlier"), [plain(VK_OEM_PERIOD)], Repeats;
    }
    Text("장면과 구간", "Frames and parts") => {
        CopyFrame = "copy", Text("현재 화면 복사", "Copy this frame"), [ctrl(VK_C)], Once;
        SaveFrame = "save", Text("현재 화면 저장", "Save this frame"), [ctrl(VK_S)], Once;
        Keep = "keep", Text("현재 화면 찜하기", "Add this frame to favorites"), [plain(VK_L)], Once;
        MarkStart = "mark-start", Text("구간 시작 지정", "Set trim start"), [plain(VK_OEM_4)], Once;
        MarkEnd = "mark-end", Text("구간 끝 지정", "Set trim end"), [plain(VK_OEM_6)], Once;
        ClearMarks = "mark-clear", Text("구간 표시 지우기", "Clear trim marks"), [plain(VK_OEM_5)], Once;
    }
    Text("화면과 창", "Screen and window") => {
        FullScreen = "fullscreen", Text("전체 화면", "Full screen"), [plain(VK_F), plain(VK_F11), plain(VK_RETURN)], Once;
        Controls = "controls", Text("가까이 가면 도구 보이기", "Show tools near the edges"), [plain(VK_H)], Once;
        Info = "info", Text("정보 보기", "Show information"), [plain(VK_TAB)], Alone;
        Pin = "pin", Text("항상 위에 고정", "Always on top"), [ctrl(VK_T)], Once;
        FileList = "list", Text("파일 목록 보기", "Show the list of files"), [plain(VK_G)], Repeats;
        Back = "leave", Text("목록으로 돌아가기", "Back to the list"), [alt(VK_LEFT)], Repeats;
        Close = "close", Text("전체 화면 끝내기 · 닫기", "Exit full screen or close"), [ESCAPE], Once;
    }
}

actions! {
    /// Photos, comics and PDF files. What can be done while a part of a picture is cut out has keys of its own, which stay as they are.
    ViewerAction, "viewer":
    Text("넘기기", "Turning pages") => {
        Next = "next", Text("다음 사진 · 쪽", "Next picture or page"), [plain(VK_RIGHT)], Turns;
        Previous = "previous", Text("이전 사진 · 쪽", "Previous picture or page"), [plain(VK_LEFT)], Turns;
        ReadOn = "read-on", Text("이어서 읽기", "Read on"), [plain(VK_SPACE), plain(VK_NEXT)], Repeats;
        ReadBack = "read-back", Text("거꾸로 읽기", "Read back"), [shift(VK_SPACE), plain(VK_PRIOR), plain(VK_BACK)], Repeats;
        ScrollDown = "down", Text("아래로 조금", "Down a little"), [plain(VK_DOWN)], Repeats;
        ScrollUp = "up", Text("위로 조금", "Up a little"), [plain(VK_UP)], Repeats;
        First = "first", Text("처음으로", "First page"), [plain(VK_HOME)], Repeats;
        Last = "last", Text("끝으로", "Last page"), [plain(VK_END)], Repeats;
        NextVolume = "volume-next", Text("다음 권", "Next volume"), [ctrl(VK_RIGHT)], Turns;
        PreviousVolume = "volume-back", Text("이전 권", "Previous volume"), [ctrl(VK_LEFT)], Turns;
        Slideshow = "slideshow", Text("슬라이드쇼", "Slideshow"), [plain(VK_F5)], Once;
    }
    Text("만화책", "Comics") => {
        BookMode = "book", Text("두 쪽씩 · 한 장씩", "Two pages or single"), [plain(VK_B)], Repeats;
        ReadingDirection = "direction", Text("오른쪽부터 읽기", "Read from the right"), [], Once;
        ShiftForward = "pair-next", Text("짝을 한 쪽 앞으로 밀기", "Shift pairs forward by one page"), [shift(VK_RIGHT)], Turns;
        ShiftBack = "pair-back", Text("짝을 한 쪽 뒤로 밀기", "Shift pairs back by one page"), [shift(VK_LEFT)], Turns;
        Trim = "trim", Text("흰 여백 자르기", "Trim white margins"), [plain(VK_T)], Repeats;
        Clear = "clear", Text("또렷하게 보기", "Clearer view"), [plain(VK_E)], Once;
    }
    Text("크기와 방향", "Size and rotation") => {
        ZoomIn = "zoom-in", Text("확대", "Zoom in"), [plain(VK_OEM_PLUS), plain(VK_ADD), ctrl(VK_OEM_PLUS), ctrl(VK_ADD)], Repeats;
        ZoomOut = "zoom-out", Text("축소", "Zoom out"), [plain(VK_OEM_MINUS), plain(VK_SUBTRACT), ctrl(VK_OEM_MINUS), ctrl(VK_SUBTRACT)], Repeats;
        ActualSize = "actual", Text("실제 크기로", "Actual size"), [plain(VK_1), plain(VK_NUMPAD1), ctrl(VK_1), ctrl(VK_NUMPAD1)], Repeats;
        Fit = "fit", Text("창에 맞추기", "Fit window"), [plain(VK_0), plain(VK_NUMPAD0), plain(VK_MULTIPLY), ctrl(VK_0), ctrl(VK_NUMPAD0), ctrl(VK_MULTIPLY)], Repeats;
        RotateRight = "rotate-right", Text("오른쪽으로 돌리기", "Rotate right"), [plain(VK_R)], Repeats;
        RotateLeft = "rotate-left", Text("왼쪽으로 돌리기", "Rotate left"), [], Repeats;
    }
    Text("사진", "Pictures") => {
        Copy = "copy", Text("복사", "Copy"), [ctrl(VK_C)], Repeats;
        Save = "save", Text("다른 이름으로 저장", "Save as"), [ctrl(VK_S)], Repeats;
        Keep = "keep", Text("찜하기", "Add to favorites"), [plain(VK_L)], Once;
        Crop = "crop", Text("영역 잘라 저장", "Crop & save"), [plain(VK_C)], Alone;
        Convert = "convert", Text("다른 형식으로 변환", "Convert to another format"), [], Once;
        Delete = "delete", Text("휴지통으로 보내기", "Move to Recycle Bin"), [plain(VK_DELETE)], Once;
    }
    Text("화면과 창", "Screen and window") => {
        FullScreen = "fullscreen", Text("전체 화면", "Full screen"), [plain(VK_F), plain(VK_F11), plain(VK_RETURN)], Once;
        Controls = "controls", Text("가까이 가면 도구 보이기", "Show tools near the edges"), [plain(VK_H)], Once;
        Info = "info", Text("정보 보기", "Show information"), [plain(VK_TAB)], Alone;
        Pin = "pin", Text("항상 위에 고정", "Always on top"), [ctrl(VK_T)], Once;
        Overview = "overview", Text("모아 보기", "Overview"), [plain(VK_G)], Repeats;
        Back = "leave", Text("목록으로 돌아가기", "Back to the list"), [alt(VK_LEFT)], Repeats;
        Close = "close", Text("전체 화면 끝내기 · 닫기", "Exit full screen or close"), [ESCAPE], Once;
    }
}

/// Whether two actions of one scope could not both have these keys. An arrow that turns pages is the other arrow from right to left, so
/// nothing that stays where it is can have either of them.
fn overlap_specs(one: &Spec, key: KeyChord, other: &Spec, its: KeyChord) -> bool {
    key == its || (one.habit == Habit::Turns) != (other.habit == Habit::Turns) && key.mirrored() == its
}

// ---- who has which key ----

/// What counts at the moment besides the keys themselves.
#[derive(Clone, Copy)]
pub struct Now<A: 'static> {
    /// The book is read from right to left.
    pub is_reversed: bool,
    /// These mean nothing at the moment. Their keys belong to whoever has them without Shift.
    pub idle: &'static [A],
    /// A button has the keyboard and needs Space and Enter itself.
    pub has_button: bool,
}

impl<A> Default for Now<A> {
    fn default() -> Self {
        Now { is_reversed: false, idle: &[], has_button: false }
    }
}

/// Whether an action can have this key at all, whoever has it now. Esc is only for those that had it at first. What is read, and what is
/// handed on when two actions change places, has to follow the same rule, or a key would be gone the next time.
fn is_allowed_for(spec: &Spec, chord: KeyChord) -> bool {
    chord.problem().is_none() && (chord != ESCAPE || spec.usual().contains(&chord))
}

/// An action that was left without any key on purpose.
const NO_KEY: &str = "None";

/// The name of an action and its key, as far as an entry has both of them.
fn read_entry(entry: &str) -> Option<(&str, &str)> {
    entry.split_once('=').map(|(name, key)| (name.trim(), key.trim())).filter(|(name, key)| !name.is_empty() && !key.is_empty())
}

fn index_called(scope: Scope, name: &str) -> Option<usize> {
    let name = name.strip_prefix(scope.name)?.strip_prefix('.')?;
    scope.specs.iter().position(|spec| spec.name == name)
}

/// Non-generic binding storage shared by [`Bindings`] and the settings UI so the implementation is only compiled once.
#[derive(Clone, Debug)]
pub struct Table {
    /// What somebody has changed. `None` stands for no key at all.
    own: Vec<(usize, Option<KeyChord>)>,
    /// What follows from that, for every action.
    keys: Vec<Vec<KeyChord>>,
}

impl Table {
    #[inline(never)]
    pub fn new(scope: Scope, source: &str) -> Table {
        let mut own: Vec<(usize, Option<KeyChord>)> = Vec::new();
        for (name, key) in source.split(';').filter_map(read_entry) {
            let Some(at) = index_called(scope, name) else { continue };
            let spec = &scope.specs[at];
            let chord = KeyChord::parse(key).filter(|chord| is_allowed_for(spec, *chord));
            if (chord.is_some() || key == NO_KEY) && chord != spec.usual().first().copied() {
                own.retain(|(other, _)| *other != at);
                own.push((at, chord));
            }
        }
        let mut table = Table { own, keys: Vec::new() };
        table.share_out(scope);
        table
    }

    #[inline(never)]
    pub fn write(&self, scope: Scope, source: &str) -> String {
        let is_strange = |entry: &&str| read_entry(entry).is_some_and(|(name, _)| index_called(scope, name).is_none());
        let mut entries: Vec<String> = source.split(';').map(str::trim).filter(is_strange).map(str::to_string).collect();
        entries.extend(self.own.iter().map(|(at, key)| format!("{}.{}={}", scope.name, scope.specs[*at].name, key.map_or(NO_KEY.to_string(), |key| key.to_string()))));
        entries.sort();
        entries.join(";")
    }

    #[inline(never)]
    fn share_out(&mut self, scope: Scope) {
        let mut taken: Vec<(usize, KeyChord)> = Vec::new();
        let is_free = |taken: &[(usize, KeyChord)], at: usize, key: KeyChord| {
            !taken.iter().any(|(other, its)| *other != at && overlap_specs(&scope.specs[at], key, &scope.specs[*other], *its))
        };
        for at in 0..scope.specs.len() {
            // Only somebody who writes the line by hand can choose a key twice. The first action gets it.
            if let Some(key) = self.own(at).flatten().filter(|key| is_free(&taken, at, *key)) {
                taken.push((at, key));
            }
        }
        self.keys = (0..scope.specs.len())
            .map(|at| {
                let first = match self.own(at) {
                    Some(None) => return Vec::new(),
                    Some(Some(key)) if taken.contains(&(at, key)) => Some(key),
                    _ => None,
                };
                let usual = scope.specs[at].keys.iter().copied().skip(first.is_some() as usize);
                let usual = usual.filter(|key| Some(*key) != first && is_free(&taken, at, *key));
                first.into_iter().chain(usual).collect()
            })
            .collect();
    }

    fn own(&self, at: usize) -> Option<Option<KeyChord>> {
        self.own.iter().find(|(other, _)| *other == at).map(|(_, key)| *key)
    }

    pub fn keys(&self, at: usize) -> &[KeyChord] {
        &self.keys[at]
    }

    pub fn is_changed(&self, at: usize) -> bool {
        self.own(at).is_some()
    }

    pub fn count_changed(&self) -> usize {
        self.own.len()
    }

    #[inline(never)]
    fn owner(&self, scope: Scope, key: &Key, is_reversed: bool, is_idle: impl Fn(usize) -> bool) -> Option<usize> {
        let pressed = KeyChord::of(key);
        // Together with anything else, Tab leads from button to button, whoever has Tab by itself.
        if pressed.is(VK_TAB) && pressed != plain(VK_TAB) {
            return None;
        }
        let has = |at: usize, needs_shift: bool| {
            let turns = is_reversed && scope.specs[at].habit == Habit::Turns;
            let chord = if turns { pressed.mirrored() } else { pressed };
            self.keys[at].contains(&KeyChord { shift: needs_shift, ..chord })
        };
        let awake = || (0..scope.specs.len()).filter(|at| !is_idle(*at));
        let loosely = || awake().find(|at| pressed.shift && scope.specs[*at].habit != Habit::Alone && has(*at, false));
        awake().find(|at| has(*at, pressed.shift)).or_else(loosely)
    }

    #[inline(never)]
    fn take_key(&self, scope: Scope, ui: &mut Ui, at: usize, is_reversed: bool, has_button: bool, is_idle: impl Fn(usize) -> bool) -> Option<KeyChord> {
        // As long as a syllable is unfinished, keys belong to the input method.
        if ui.is_blocked() || !ui.s.input.composing.is_empty() {
            return None;
        }
        let presses_button = |key: &Key| [VK_SPACE.0, VK_RETURN.0].contains(&key.code) && !key.ctrl && !key.alt;
        let means_it = |key: &Key| !(has_button && presses_button(key)) && self.owner(scope, key, is_reversed, &is_idle) == Some(at);
        let repeats = matches!(scope.specs[at].habit, Habit::Repeats | Habit::Turns);
        let keys = &mut ui.s.input.keys;
        let found = keys.iter().position(|key| means_it(key) && (repeats || !key.again)).map(|pos| KeyChord::of(&keys.remove(pos)));
        // Also while it is held down, or the keyboard would wander off to the next button.
        keys.retain(|key| key.code != VK_TAB.0 || !means_it(key));
        found
    }

    #[inline(never)]
    pub fn hint_in(&self, scope: Scope, at: usize, is_reversed: bool) -> String {
        let turns = is_reversed && scope.specs[at].habit == Habit::Turns;
        self.keys[at].first().map_or(String::new(), |key| if turns { key.mirrored() } else { *key }.hint())
    }

    #[inline(never)]
    pub fn conflicts(&self, scope: Scope, at: usize, key: KeyChord) -> Vec<usize> {
        (0..scope.specs.len())
            .filter(|other| *other != at && self.keys[*other].iter().any(|its| overlap_specs(&scope.specs[at], key, &scope.specs[*other], *its)))
            .collect()
    }

    #[inline(never)]
    pub fn assign(&mut self, scope: Scope, at: usize, key: KeyChord) {
        let mut free = self.keys[at].first().copied();
        let mut losers = self.conflicts(scope, at, key);
        losers.retain(|other| self.keys[*other].first().is_some_and(|its| overlap_specs(&scope.specs[at], key, &scope.specs[*other], *its)));
        // Whoever had exactly this key comes before the one that only had the opposite arrow.
        losers.sort_by_key(|other| self.keys[*other].first() != Some(&key));
        self.put(scope, at, Some(key));
        for other in losers {
            let instead = free.take_if(|free| is_allowed_for(&scope.specs[other], *free) && self.conflicts(scope, other, *free).is_empty());
            // Whoever has nothing of his own gets back what was there at first as soon as that is free again.
            if instead.is_some() || self.is_changed(other) {
                self.put(scope, other, instead);
            }
        }
    }

    pub fn unbind(&mut self, scope: Scope, at: usize) {
        self.put(scope, at, None);
    }

    #[inline(never)]
    fn put(&mut self, scope: Scope, at: usize, key: Option<KeyChord>) {
        self.own.retain(|(other, _)| *other != at);
        if key != scope.specs[at].keys.first().copied() {
            self.own.push((at, key));
        }
        self.share_out(scope);
    }

    pub fn reset(&mut self, scope: Scope) {
        self.own.clear();
        self.share_out(scope);
    }
}

/// The keys of one scope.
#[derive(Clone, Debug)]
pub struct Bindings<A: Action> {
    table: Table,
    _scope: PhantomData<A>,
}

impl<A: Action> Bindings<A> {
    /// Entries that make no sense leave their action as it is at first.
    pub fn new(source: &str) -> Bindings<A> {
        Bindings { table: Table::new(A::INFO, source), _scope: PhantomData }
    }

    /// All of it for the setting, with what `source` says about other scopes and about actions of later versions.
    #[cfg(test)]
    pub fn write(&self, source: &str) -> String {
        self.table.write(A::INFO, source)
    }

    /// All keys of an action, those that stand in menus first.
    #[cfg(test)]
    pub fn keys(&self, action: A) -> &[KeyChord] {
        self.table.keys(action.index())
    }

    #[cfg(test)]
    pub fn is_any_changed(&self) -> bool {
        self.table.count_changed() > 0
    }

    /// Whether somebody has changed this one action.
    #[cfg(test)]
    pub fn is_changed(&self, action: A) -> bool {
        self.table.is_changed(action.index())
    }

    // ---- listening ----

    /// The action that a key means. One with exactly this key comes before one that does not care about Shift.
    #[cfg(test)]
    fn owner(&self, key: &Key, now: &Now<A>) -> Option<A> {
        self.table.owner(A::INFO, key, now.is_reversed, |at| now.idle.contains(&A::ALL[at])).map(|at| A::ALL[at])
    }

    /// Whether somebody wants this to happen. Takes the key away, so that nobody else hears of it.
    pub fn take(&self, ui: &mut Ui, action: A, now: Now<A>) -> bool {
        self.take_key(ui, action, now).is_some()
    }

    /// The same for whoever wants to know which of the keys it was.
    pub fn take_key(&self, ui: &mut Ui, action: A, now: Now<A>) -> Option<KeyChord> {
        self.table.take_key(A::INFO, ui, action.index(), now.is_reversed, now.has_button, |at| now.idle.contains(&A::ALL[at]))
    }

    // ---- telling ----

    /// For menus. Empty if there is no key.
    pub fn hint(&self, action: A) -> String {
        self.table.hint_in(A::INFO, action.index(), false)
    }

    /// The same in a book that may be read from right to left.
    pub fn hint_in(&self, action: A, is_reversed: bool) -> String {
        self.table.hint_in(A::INFO, action.index(), is_reversed)
    }

    /// For tooltips: "Play (Space)", or only "Play" if there is no key.
    pub fn tip(&self, action: A, text: &str) -> String {
        with_key(text, &self.hint(action))
    }

    // ---- changing ----

    /// Who would lose a key if this action got it.
    #[cfg(test)]
    pub fn conflicts(&self, action: A, key: KeyChord) -> Vec<A> {
        self.table.conflicts(A::INFO, action.index(), key).into_iter().map(|at| A::ALL[at]).collect()
    }

    /// Gives a key to an action. If it was the first key of another one, that gets the key which has become free, as far as it can have it.
    /// A spare key is simply gone there.
    #[cfg(test)]
    pub fn assign(&mut self, action: A, key: KeyChord) {
        self.table.assign(A::INFO, action.index(), key);
    }

    /// Leaves an action without any key.
    #[cfg(test)]
    pub fn unbind(&mut self, action: A) {
        self.table.unbind(A::INFO, action.index());
    }

    #[cfg(test)]
    pub fn reset(&mut self) {
        self.table.reset(A::INFO);
    }
}

/// "Play (Space)"
pub fn with_key(text: &str, key: &str) -> String {
    if key.is_empty() { text.to_string() } else { format!("{text} ({key})") }
}

// ---- choosing a new key ----

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Heard {
    /// Everything stays as it is.
    Cancel,
    /// The action is to have no key.
    Clear,
    Key(KeyChord),
    Refused(&'static str),
}

/// What somebody has pressed who was asked for the new key of an action. `None` as long as only Ctrl, Shift or Alt are held down, and for
/// what belongs to an input method.
#[inline(never)]
pub fn hear_spec(keys: &[Key], spec: &Spec) -> Option<Heard> {
    let counts = |key: &&Key| !key.again && !is_modifier(key.code as u32) && key.code != VK_PROCESSKEY.0;
    let key = KeyChord::of(keys.iter().find(counts)?);
    Some(match key.problem() {
        _ if key == ESCAPE => Heard::Cancel,
        // Whatever had one of these at first can have it again.
        _ if [plain(VK_BACK), plain(VK_DELETE)].contains(&key) && !spec.keys.contains(&key) => Heard::Clear,
        Some(problem) => Heard::Refused(problem),
        None => Heard::Key(key),
    })
}

#[cfg(test)]
pub fn hear<A: Action>(keys: &[Key], action: A) -> Option<Heard> {
    hear_spec(keys, action.spec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::{Canvas, Rect};
    use crate::theme::DARK;
    use crate::ui::State;
    use PlayerAction as P;
    use ViewerAction as V;

    fn key(chord: KeyChord) -> Key {
        Key { code: chord.vk as u16, ctrl: chord.ctrl, shift: chord.shift, alt: chord.alt, again: false }
    }

    fn chord(text: &str) -> KeyChord {
        KeyChord::parse(text).unwrap_or_else(|| panic!("{text}"))
    }

    fn hints<A: Action>(bindings: &Bindings<A>, action: A) -> Vec<String> {
        bindings.keys(action).iter().map(|key| key.hint()).collect()
    }

    /// Who hears of this key.
    fn who<A: Action>(bindings: &Bindings<A>, text: &str, now: Now<A>) -> Option<A> {
        bindings.owner(&key(chord(text)), &now)
    }

    const REVERSED: Now<V> = Now { is_reversed: true, idle: &[], has_button: false };

    #[test]
    fn keys_have_names_that_come_back() {
        for (chord, name, hint) in [
            (KeyChord { shift: true, ..ctrl(VK_C) }, "Ctrl+Shift+C", "Ctrl+Shift+C"),
            (plain(VK_SPACE), "Space", "Space"),
            (ctrl(VK_LEFT), "Ctrl+Left", "Ctrl+←"),
            (plain(VK_OEM_4), "[", "["),
            (plain(VK_OEM_6), "]", "]"),
            (plain(VK_OEM_5), "\\", "\\"),
            (plain(VK_OEM_COMMA), ",", ","),
            (plain(VK_OEM_PERIOD), ".", "."),
            (ctrl(VK_PRIOR), "Ctrl+PageUp", "Ctrl+PageUp"),
            (ctrl(VK_OEM_PLUS), "Ctrl+Plus", "Ctrl++"),
            (plain(VK_OEM_1), "Semicolon", ";"),
            (plain(VK_DELETE), "Delete", "Del"),
            (alt(VK_F12), "Alt+F12", "Alt+F12"),
            (plain(VK_7), "7", "7"),
            (plain(VK_NUMPAD7), "Num7", "Num 7"),
        ] {
            assert_eq!((chord.to_string().as_str(), chord.hint().as_str()), (name, hint));
            assert_eq!([KeyChord::parse(name), KeyChord::parse(hint), KeyChord::parse(&name.to_lowercase())], [Some(chord); 3], "{name}");
        }
        for text in ["", "+", "Ctrl", "Ctrl+", "Hyper+K", "Ctrl+Ctrl", "ㅁ", "F25", "가나다", "Shift+Win"] {
            assert!(KeyChord::parse(text).is_none_or(|chord| text == "+" && chord == plain(VK_OEM_PLUS)), "{text}");
        }
        // No two keys are written in the same way, and nothing in a name ends an entry.
        let mut all: Vec<&str> = (0..=0xFF).filter_map(names).map(|(name, _)| name).collect();
        assert!(all.iter().all(|name| !name.contains([';', '=', '+', ' '])));
        let count = all.len();
        all.sort();
        all.dedup();
        assert!(all.len() == count && count > 90, "{count}");
    }

    /// Every name is found again without trying all keys, and nothing else is taken for one.
    #[test]
    fn names_are_read_as_they_are_written() {
        for (vk, (name, label)) in (0..=0xFF).filter_map(|vk| Some((vk, names(vk)?))) {
            for text in [name.to_string(), label.to_string(), name.to_lowercase(), name.to_uppercase()] {
                for (held, ctrl, shift, alt) in [("", false, false, false), ("Shift+", false, true, false), ("ctrl + ALT + ", true, false, true)] {
                    assert_eq!(KeyChord::parse(&format!(" {held}{text} ")), Some(KeyChord { vk, ctrl, shift, alt }), "{held}{text}");
                }
            }
        }
        assert_eq!(["a", "Z", "0", "9", "F1", "f7", "F8", "f10", "F24"].map(|text| chord(text).vk), [0x41, 0x5A, 0x30, 0x39, 0x70, 0x76, 0x77, 0x79, 0x87]);
        for text in ["F0", "F00", "F08", "F 8", "F8 8", "F25", "F100", "AB", "10", "é", "-", "Num", "Num10", "Ctrl+F08", "Ctrl+é", "+K"] {
            assert_eq!(KeyChord::parse(text), None, "{text}");
        }
    }

    /// Nothing may be lost that worked before keys could be chosen.
    #[test]
    fn every_key_does_what_it_always_did() {
        let player = Bindings::<P>::new("");
        for (keys, action) in [
            ("Space", P::PlayPause),
            ("Left", P::SeekBack),
            ("Right", P::SeekForward),
            ("Shift+Left", P::LeapBack),
            ("Shift+Right", P::LeapForward),
            ("Ctrl+Left", P::FrameBack),
            ("Ctrl+Right", P::FrameNext),
            ("Ctrl+Shift+Right", P::FrameNext),
            ("Home", P::GoToStart),
            ("Ctrl+G", P::GoToTime),
            ("R", P::Loop),
            ("PageUp", P::PreviousFile),
            ("PageDown", P::NextFile),
            ("Ctrl+PageUp", P::PreviousChapter),
            ("Ctrl+PageDown", P::NextChapter),
            ("Up", P::VolumeUp),
            ("Down", P::VolumeDown),
            ("M", P::Mute),
            ("Shift+M", P::Mute),
            ("A", P::AudioTrack),
            ("C", P::Subtitles),
            ("Shift+C", P::NextSubtitle),
            (",", P::SubtitleLater),
            (".", P::SubtitleSooner),
            ("Ctrl+C", P::CopyFrame),
            ("Ctrl+S", P::SaveFrame),
            ("L", P::Keep),
            ("[", P::MarkStart),
            ("]", P::MarkEnd),
            ("\\", P::ClearMarks),
            ("F", P::FullScreen),
            ("F11", P::FullScreen),
            ("Enter", P::FullScreen),
            ("H", P::Controls),
            ("Tab", P::Info),
            ("Ctrl+T", P::Pin),
            ("G", P::FileList),
            ("Alt+Left", P::Back),
            ("Esc", P::Close),
        ] {
            assert_eq!(who(&player, keys, Now::default()), Some(action), "{keys}");
        }
        let viewer = Bindings::<V>::new("");
        for (keys, action) in [
            ("Right", V::Next),
            ("Left", V::Previous),
            ("Space", V::ReadOn),
            ("PageDown", V::ReadOn),
            ("Shift+Space", V::ReadBack),
            ("PageUp", V::ReadBack),
            ("Backspace", V::ReadBack),
            ("Down", V::ScrollDown),
            ("Up", V::ScrollUp),
            ("Home", V::First),
            ("End", V::Last),
            ("Ctrl+Right", V::NextVolume),
            ("Ctrl+Left", V::PreviousVolume),
            ("F5", V::Slideshow),
            ("B", V::BookMode),
            ("Shift+Right", V::ShiftForward),
            ("Shift+Left", V::ShiftBack),
            ("T", V::Trim),
            ("E", V::Clear),
            ("Plus", V::ZoomIn),
            // On most keyboards, the plus itself needs Shift.
            ("Shift+Plus", V::ZoomIn),
            ("Ctrl+Plus", V::ZoomIn),
            ("NumPlus", V::ZoomIn),
            ("Ctrl+NumPlus", V::ZoomIn),
            ("Minus", V::ZoomOut),
            ("Ctrl+Minus", V::ZoomOut),
            ("NumMinus", V::ZoomOut),
            ("Ctrl+NumMinus", V::ZoomOut),
            ("1", V::ActualSize),
            ("Num1", V::ActualSize),
            ("Ctrl+1", V::ActualSize),
            ("Ctrl+Num1", V::ActualSize),
            ("0", V::Fit),
            ("Num0", V::Fit),
            ("NumMultiply", V::Fit),
            ("Ctrl+0", V::Fit),
            ("Ctrl+Num0", V::Fit),
            ("Ctrl+NumMultiply", V::Fit),
            ("R", V::RotateRight),
            ("Ctrl+C", V::Copy),
            ("Ctrl+Shift+C", V::Copy),
            ("Ctrl+S", V::Save),
            ("L", V::Keep),
            ("C", V::Crop),
            ("Delete", V::Delete),
            ("F", V::FullScreen),
            ("F11", V::FullScreen),
            ("Enter", V::FullScreen),
            ("H", V::Controls),
            ("Tab", V::Info),
            ("Ctrl+T", V::Pin),
            ("G", V::Overview),
            ("Alt+Left", V::Back),
            ("Esc", V::Close),
        ] {
            assert_eq!(who(&viewer, keys, Now::default()), Some(action), "{keys}");
        }
        // Whatever has had no meaning still has none.
        assert_eq!(["Shift+C", "Shift+Tab", "Ctrl+L", "Alt+F", "Ctrl+W", "K", "Alt+Right"].map(|keys| who(&viewer, keys, Now::default())), [None; 7]);
        assert_eq!(["Shift+Tab", "Ctrl+M", "Ctrl+W", "K", "Alt+Right"].map(|keys| who(&player, keys, Now::default())), [None; 5]);
    }

    fn check_usual<A: Action>() {
        let bindings = Bindings::<A>::new("");
        let mut names: Vec<_> = A::SPECS.iter().map(|spec| spec.name).collect();
        for (at, action) in A::ALL.iter().enumerate() {
            assert_eq!((action.index(), bindings.keys(*action)), (at, action.usual()));
            for key in action.usual() {
                assert!(bindings.conflicts(*action, *key).is_empty(), "{action:?} {key}");
                assert!(key.problem().is_none() && KeyChord::parse(&key.to_string()) == Some(*key), "{action:?} {key}");
            }
            let spec = action.spec();
            assert!(!spec.name.contains([';', '=', '.', ' ']) && !spec.label.1.is_empty());
        }
        names.sort();
        names.dedup();
        assert_eq!(names.len(), A::ALL.len());
        assert!(!bindings.is_any_changed() && bindings.write("").is_empty());
    }

    #[test]
    fn what_is_there_at_first_goes_together() {
        check_usual::<P>();
        check_usual::<V>();
    }

    #[test]
    fn only_what_was_changed_is_written_down() {
        let mut player = Bindings::<P>::new("");
        player.assign(P::PlayPause, chord("K"));
        player.assign(P::MarkStart, chord("Ctrl+Semicolon"));
        player.unbind(P::Mute);
        let line = player.write("");
        assert_eq!(line, "player.mark-start=Ctrl+Semicolon;player.mute=None;player.play=K");
        // The other scope keeps what it has, and so does what a later version has written there.
        let mut viewer = Bindings::<V>::new(&line);
        assert!(!viewer.is_any_changed());
        viewer.assign(V::Keep, chord("J"));
        let line = viewer.write(&format!("{line};viewer.later=Q; radio.on=X ;nonsense;=;viewer.keep=U"));
        assert_eq!(line, "player.mark-start=Ctrl+Semicolon;player.mute=None;player.play=K;radio.on=X;viewer.keep=J;viewer.later=Q");

        let player = Bindings::<P>::new(&line);
        assert_eq!((hints(&player, P::PlayPause), hints(&player, P::MarkStart), hints(&player, P::Mute)), (vec!["K".into()], vec!["Ctrl+;".into()], vec![]));
        assert!(player.is_changed(P::Mute) && !player.is_changed(P::Loop));
        assert_eq!(player.write(&line), line);
        // Back to what it was at first, by hand or all at once.
        let mut player = player;
        player.assign(P::PlayPause, chord("Space"));
        player.assign(P::Mute, chord("M"));
        assert_eq!(player.write(&line), "player.mark-start=Ctrl+Semicolon;radio.on=X;viewer.keep=J;viewer.later=Q");
        player.reset();
        assert_eq!((player.write(""), player.is_any_changed()), (String::new(), false));
    }

    #[test]
    fn nonsense_does_no_harm() {
        for line in [";;;", "player", "player.=K", "player.mute", "player.mute=", "player.mute=Hyper+K", "player.nothing=K", "viewer.mute=K", "player.mute=Alt+F4", "player.mute=Esc", "player.mute=M", "mute=K", "플레이어.소리=가", "=;=", "player.mute=Ctrl"] {
            let player = Bindings::<P>::new(line);
            assert!(!player.is_any_changed() && player.keys(P::Mute) == [plain(VK_M)], "{line}");
        }
        // A good entry counts whatever is next to it, and the last one if there are several.
        let player = Bindings::<P>::new("player.mute=Alt+Tab; player.mute = k ;player.mute=?;x");
        assert_eq!(hints(&player, P::Mute), ["K"]);
        // Written by hand, a key may be chosen twice. The other action keeps what it had.
        let player = Bindings::<P>::new("player.mute=K;player.play=K");
        assert_eq!((hints(&player, P::PlayPause), hints(&player, P::Mute)), (vec!["K".to_string()], vec!["M".to_string()]));
    }

    #[test]
    fn a_key_belongs_to_one_action_of_a_scope() {
        let mut player = Bindings::<P>::new("");
        assert!(player.conflicts(P::Mute, chord("K")).is_empty() && player.conflicts(P::Mute, chord("M")).is_empty());
        assert_eq!(player.conflicts(P::Mute, chord("Space")), [P::PlayPause]);
        // Together with Shift it is another key.
        assert!(player.conflicts(P::Mute, chord("Shift+Space")).is_empty());
        // They change places.
        player.assign(P::Mute, chord("Space"));
        assert_eq!((hints(&player, P::Mute), hints(&player, P::PlayPause)), (vec!["Space".to_string()], vec!["M".to_string()]));
        assert_eq!(player.write(""), "player.mute=Space;player.play=M");
        // And back again, after which nothing is left of it.
        player.assign(P::Mute, chord("M"));
        assert!(!player.is_any_changed(), "{player:?}");

        // The viewer does not care about any of this.
        assert!(Bindings::<V>::new("player.mute=Space;player.play=L").conflicts(V::Keep, chord("M")).is_empty());

        // Whoever has no key to give takes it away.
        player.unbind(P::Loop);
        player.assign(P::Loop, chord("H"));
        assert!(player.keys(P::Controls).is_empty() && !player.is_changed(P::Controls));
        player.assign(P::Loop, chord("R"));
        assert_eq!((hints(&player, P::Controls), player.is_any_changed()), (vec!["H".to_string()], false));
        // One that somebody had chosen does not come back.
        player.assign(P::Controls, chord("J"));
        player.unbind(P::Loop);
        player.assign(P::Loop, chord("J"));
        assert_eq!(player.write(""), "player.controls=None;player.loop=J");
    }

    #[test]
    fn spare_keys_go_on_working_until_somebody_wants_them() {
        let mut viewer = Bindings::<V>::new("");
        viewer.assign(V::FullScreen, chord("Z"));
        assert_eq!(hints(&viewer, V::FullScreen), ["Z", "F11", "Enter"]);
        assert_eq!(who(&viewer, "F", Now::default()), None);
        // It is said whose key it is, but only the spare one goes away.
        assert_eq!(viewer.conflicts(V::Keep, chord("Enter")), [V::FullScreen]);
        viewer.assign(V::Keep, chord("Enter"));
        assert_eq!((hints(&viewer, V::FullScreen), hints(&viewer, V::Keep)), (vec!["Z".to_string(), "F11".to_string()], vec!["Enter".to_string()]));
        assert_eq!(viewer.write(""), "viewer.fullscreen=Z;viewer.keep=Enter");
        // One of the spare keys can become the first one.
        viewer.assign(V::FullScreen, chord("F11"));
        assert_eq!(hints(&viewer, V::FullScreen), ["F11"]);
        // Without any key, it has no spare ones either.
        viewer.unbind(V::FullScreen);
        assert!(viewer.keys(V::FullScreen).is_empty() && viewer.write("").contains("viewer.fullscreen=None"));
        // Whoever has never had a key can have one.
        viewer.assign(V::RotateLeft, chord("Shift+R"));
        assert_eq!(["R", "Shift+R"].map(|keys| who(&viewer, keys, Now::default())), [Some(V::RotateRight), Some(V::RotateLeft)]);
        viewer.unbind(V::RotateLeft);
        assert!(!viewer.is_changed(V::RotateLeft));
    }

    #[test]
    fn arrows_change_places_from_right_to_left() {
        let usual = Bindings::<V>::new("");
        for (keys, forward, back) in [("", V::Next, V::Previous), ("Shift+", V::ShiftForward, V::ShiftBack), ("Ctrl+", V::NextVolume, V::PreviousVolume)] {
            let [left, right] = ["Left", "Right"].map(|arrow| format!("{keys}{arrow}"));
            assert_eq!([&left, &right].map(|keys| who(&usual, keys, Now::default())), [Some(back), Some(forward)]);
            assert_eq!([&left, &right].map(|keys| who(&usual, keys, REVERSED)), [Some(forward), Some(back)]);
            // Menus say what has to be pressed there.
            assert_eq!([false, true].map(|is_reversed| usual.hint_in(forward, is_reversed)), [chord(&right).hint(), chord(&left).hint()]);
        }
        // Nothing else is turned around.
        for keys in ["Alt+Left", "Space", "Shift+Space", "Up", "Home"] {
            assert_eq!(who(&usual, keys, REVERSED), who(&usual, keys, Now::default()), "{keys}");
        }

        // Other keys mean the same in every book.
        let letters = Bindings::<V>::new("viewer.next=D;viewer.previous=A");
        for now in [Now::default(), REVERSED] {
            assert_eq!(["A", "D", "Left", "Right"].map(|keys| who(&letters, keys, now)), [Some(V::Previous), Some(V::Next), None, None]);
        }
        assert_eq!(letters.hint_in(V::Next, true), "D");
        // Arrows that somebody has bound anew still follow the book.
        let swapped = Bindings::<V>::new("viewer.next=Left;viewer.previous=Right");
        assert_eq!(["Left", "Right"].map(|keys| who(&swapped, keys, Now::default())), [Some(V::Next), Some(V::Previous)]);
        assert_eq!(["Left", "Right"].map(|keys| who(&swapped, keys, REVERSED)), [Some(V::Previous), Some(V::Next)]);
        let held = Bindings::<V>::new("viewer.pair-next=Ctrl+Alt+Right");
        assert_eq!(["Ctrl+Alt+Left", "Ctrl+Alt+Right"].map(|keys| who(&held, keys, REVERSED)), [Some(V::ShiftForward), None]);
        // With only one of them, there is a way back in both directions.
        let single = Bindings::<V>::new("viewer.next=D");
        assert_eq!(["D", "Left", "Right"].map(|keys| who(&single, keys, Now::default())), [Some(V::Next), Some(V::Previous), None]);
        assert_eq!(["D", "Left", "Right"].map(|keys| who(&single, keys, REVERSED)), [Some(V::Next), None, Some(V::Previous)]);
    }

    /// Otherwise it would depend on the book what such a key does.
    #[test]
    fn an_arrow_that_turns_pages_keeps_the_opposite_one() {
        let mut viewer = Bindings::<V>::new("viewer.next=D");
        assert_eq!(viewer.conflicts(V::Slideshow, chord("Right")), [V::Previous]);
        assert!(viewer.conflicts(V::NextVolume, chord("Right")).is_empty());
        // Alt+Left leads back to the list.
        assert_eq!(viewer.conflicts(V::Next, chord("Alt+Right")), [V::Back]);
        viewer.reset();
        assert_eq!(viewer.conflicts(V::Slideshow, chord("Left")), [V::Next, V::Previous]);
        viewer.assign(V::Slideshow, chord("Left"));
        assert_eq!((hints(&viewer, V::Previous), hints(&viewer, V::Next)), (vec!["F5".to_string()], vec![]));
        for now in [Now::default(), REVERSED] {
            assert_eq!(["Left", "F5"].map(|keys| who(&viewer, keys, now)), [Some(V::Slideshow), Some(V::Previous)]);
        }
        // In the player, arrows do not turn anything.
        assert!(Bindings::<P>::new("player.forward=D").conflicts(P::Mute, chord("Right")).is_empty());
    }

    #[test]
    fn keys_without_a_meaning_belong_to_somebody_else() {
        let viewer = Bindings::<V>::new("");
        let now = Now { idle: &[V::ShiftForward, V::ShiftBack], ..Now::default() };
        assert_eq!(["Shift+Right", "Shift+Left", "Right"].map(|keys| who(&viewer, keys, now)), [Some(V::Next), Some(V::Previous), Some(V::Next)]);
        assert_eq!(who(&viewer, "Shift+Right", Now { is_reversed: true, ..now }), Some(V::Previous));
        // A letter that was chosen for them turns no page.
        assert_eq!(who(&Bindings::<V>::new("viewer.pair-next=P"), "P", now), None);
    }

    #[test]
    fn some_keys_belong_to_windows() {
        for text in ["Alt+F4", "Alt+Tab", "Alt+Space", "Alt+Esc", "Ctrl+Esc", "Ctrl+Shift+Esc", "Ctrl+Alt+Delete", "F10", "Shift+F10", "Shift+Tab", "Ctrl+Tab", "Ctrl+W"] {
            assert!(chord(text).problem().is_some(), "{text}");
            assert!(matches!(hear(&[key(chord(text))], P::Mute), Some(Heard::Refused(_))), "{text}");
        }
        for vk in [VK_CONTROL, VK_LCONTROL, VK_SHIFT, VK_RSHIFT, VK_MENU, VK_LMENU, VK_LWIN, VK_RWIN] {
            // Somebody has only begun to press something.
            assert!(plain(vk).problem().is_some() && hear(&[key(plain(vk))], P::Mute).is_none(), "{vk:?}");
        }
        for vk in [VK_SNAPSHOT, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL, VK_HANGUL, VK_HANJA, VK_APPS, VK_PACKET, VK_VOLUME_MUTE, VK_MEDIA_PLAY_PAUSE, VK_SLEEP] {
            assert!(matches!(hear(&[key(plain(vk))], P::Mute), Some(Heard::Refused(_))), "{vk:?}");
        }
        for text in ["F4", "Tab", "Space", "Ctrl+Space", "Alt+K", "Delete", "Shift+W", "F12"] {
            assert!(chord(text).problem().is_none(), "{text}");
        }
    }

    /// What closes the window does not care about Shift, so a key that has both would close it instead of doing its work.
    #[test]
    fn what_closes_the_window_cannot_be_chosen() {
        for text in ["Ctrl+W", "Ctrl+Shift+W"] {
            assert!(chord(text).problem().is_some(), "{text}");
            assert!(matches!(hear(&[key(chord(text))], V::Copy), Some(Heard::Refused(_))), "{text}");
            // Nor does it count if somebody has it already.
            let viewer = Bindings::<V>::new(&format!("viewer.copy={text}"));
            assert!(!viewer.is_any_changed() && viewer.keys(V::Copy) == V::Copy.usual(), "{text}");
            assert_eq!((who(&viewer, text, Now::default()), who(&Bindings::<P>::new(&format!("player.copy={text}")), text, Now::default())), (None, None));
        }
        for text in ["W", "Shift+W", "Alt+W", "Ctrl+Alt+W"] {
            let viewer = Bindings::<V>::new(&format!("viewer.copy={text}"));
            assert!(chord(text).problem().is_none() && viewer.keys(V::Copy) == [chord(text)], "{text}");
        }
    }

    /// The preview in the settings is made by `assign`, so that must not promise what is gone after reading it again.
    #[test]
    fn what_is_promised_is_still_there_after_reading_it_again() {
        let mut player = Bindings::<P>::new("");
        player.assign(P::Close, chord("M"));
        assert_eq!((hints(&player, P::Close), hints(&player, P::Mute)), (vec!["M".to_string()], vec![]));
        assert_eq!(player.write(""), "player.close=M");
        // Close itself can have Esc again, and then the other one gets back what it had.
        player.assign(P::Close, ESCAPE);
        assert!(!player.is_any_changed() && hints(&player, P::Mute) == ["M"]);

        /// Gives every key of the scope to every action.
        fn check<A: Action>(start: &str) {
            let before = Bindings::<A>::new(start);
            let all = || A::ALL.iter().flat_map(|action| before.keys(*action).iter().chain(action.usual()));
            for action in A::ALL {
                for key in all().filter(|key| is_allowed_for(action.spec(), **key)) {
                    let mut after = before.clone();
                    after.assign(*action, *key);
                    let line = after.write("");
                    let again = Bindings::<A>::new(&line);
                    assert_eq!(after.keys(*action).first(), Some(key), "{start} {action:?} {key}");
                    for other in A::ALL {
                        assert_eq!(after.keys(*other), again.keys(*other), "{start} {action:?} {key} {line} {other:?}");
                    }
                }
            }
        }
        check::<P>("");
        check::<P>("player.close=M;player.mute=K;player.info=None;player.fullscreen=Z");
        check::<V>("");
        check::<V>("viewer.close=Delete;viewer.delete=Tab;viewer.info=J;viewer.next=D");
    }

    #[test]
    fn a_new_key_is_heard() {
        let press = |texts: &[&str], action| hear(&texts.iter().map(|text| key(chord(text))).collect::<Vec<_>>(), action);
        assert_eq!((press(&[], V::Keep), press(&["Ctrl+K", "J"], V::Keep)), (None, Some(Heard::Key(chord("Ctrl+K")))));
        assert_eq!(press(&["Esc"], V::Keep), Some(Heard::Cancel));
        assert_eq!(["Backspace", "Delete"].map(|text| press(&[text], V::Keep)), [Some(Heard::Clear); 2]);
        // Those that had them at first can have them again, and together with something else they are like any other key.
        assert_eq!((press(&["Delete"], V::Delete), press(&["Backspace"], V::ReadBack)), (Some(Heard::Key(chord("Delete"))), Some(Heard::Key(chord("Backspace")))));
        assert_eq!(press(&["Ctrl+Delete"], V::Keep), Some(Heard::Key(chord("Ctrl+Delete"))));
        // Ctrl goes down first. Enter that is still held down from the button does not count, and neither does an input method.
        let keys = [Key { again: true, ..key(chord("Enter")) }, key(ctrl(VK_CONTROL)), key(plain(VK_PROCESSKEY)), key(chord("Ctrl+G"))];
        assert_eq!((hear(&keys[..3], V::Keep), hear(&keys, V::Keep)), (None, Some(Heard::Key(chord("Ctrl+G")))));
    }

    #[test]
    fn keys_are_taken_once_or_again_and_again() {
        let canvas = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let player = Bindings::<P>::new("player.mute=Space;player.play=K");
        // Whether it happens, and how many keys are left for others.
        let press = |keys: &[Key], action: P, now: Now<P>, change: &dyn Fn(&mut State)| {
            let mut state = State::default();
            state.input.keys = keys.to_vec();
            change(&mut state);
            let mut ui = Ui::begin(&canvas, DARK, &mut state);
            (player.take(&mut ui, action, now), state.input.keys.len())
        };
        let (none, held) = (&|_: &mut State| {}, |text: &str| Key { again: true, ..key(chord(text)) });
        assert_eq!(press(&[key(chord("K"))], P::PlayPause, Now::default(), none), (true, 0));
        assert_eq!(press(&[key(chord("K"))], P::Mute, Now::default(), none), (false, 1));
        assert_eq!(press(&[held("K")], P::PlayPause, Now::default(), none), (false, 1));
        assert_eq!(press(&[held("Left")], P::SeekBack, Now::default(), none), (true, 0));
        // Tab by itself is taken also while it is held down. Nobody wants everything to flicker, nor to lose the keyboard.
        assert_eq!(press(&[key(chord("Tab"))], P::Info, Now::default(), none), (true, 0));
        assert_eq!(press(&[held("Tab"); 3], P::Info, Now::default(), none), (false, 0));
        for other in ["Shift+Tab", "Ctrl+Tab"] {
            assert_eq!(press(&[key(chord(other))], P::Info, Now::default(), none), (false, 1));
        }
        // The button that has the keyboard needs Space itself, whatever that means otherwise.
        let now = Now { has_button: true, ..Now::default() };
        assert_eq!(press(&[key(chord("Space"))], P::Mute, now, none), (false, 1));
        assert_eq!(press(&[key(chord("K"))], P::PlayPause, now, none), (true, 0));
        // A syllable is unfinished, and the keys belong to that. What the input method has taken has no name at all.
        assert_eq!(press(&[key(chord("K"))], P::PlayPause, Now::default(), &|state| state.input.composing = "ㅏ".into()), (false, 1));
        assert!(P::ALL.iter().all(|action| !press(&[key(plain(VK_PROCESSKEY))], *action, Now::default(), none).0));
        drop(canvas);
        crate::gfx::shutdown();
    }

    /// Whoever has Tab, Shift+Tab leads back to the button before this one. Otherwise that would send a picture to the Recycle Bin.
    #[test]
    fn only_tab_by_itself_can_mean_something() {
        let canvas = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let mut viewer = Bindings::<V>::new("");
        viewer.assign(V::Delete, chord("Tab"));
        assert_eq!((hints(&viewer, V::Delete), hints(&viewer, V::Info)), (vec!["Tab".to_string()], vec!["Del".to_string()]));
        // What happens, as the viewer asks for it, how many keys are left, and which button has the keyboard afterwards.
        let press = |text: &str, again: bool| {
            let mut state = State::default();
            state.input.keys = vec![Key { again, ..key(chord(text)) }];
            let mut ui = Ui::begin(&canvas, DARK, &mut state);
            for button in [1, 2, 3] {
                ui.register_focus(button, Rect::new(0.0, 0.0, 8.0, 8.0));
            }
            let meant: Vec<V> = V::ALL.iter().copied().filter(|action| viewer.take(&mut ui, *action, Now::default())).collect();
            let left = ui.s.input.keys.len();
            ui.end();
            (meant, left, state.focus)
        };
        assert_eq!(press("Tab", false), (vec![V::Delete], 0, None));
        assert_eq!(press("Tab", true), (vec![], 0, None));
        for again in [false, true] {
            assert_eq!(press("Shift+Tab", again), (vec![], 1, Some(3)));
            assert_eq!(press("Ctrl+Tab", again), (vec![], 1, None));
        }
        // All other keys still do not care about Shift.
        assert_eq!(press("Shift+Home", false), (vec![V::First], 0, None));
        drop(canvas);
        crate::gfx::shutdown();
    }

    #[test]
    fn menus_and_tooltips_say_which_key_it_is() {
        let player = Bindings::<P>::new("player.play=Ctrl+Shift+P;player.mute=None");
        assert_eq!((player.hint(P::PlayPause), player.hint(P::Mute), player.hint(P::GoToTime)), ("Ctrl+Shift+P".into(), String::new(), "Ctrl+G".into()));
        assert_eq!((player.tip(P::PlayPause, "재생"), player.tip(P::Mute, "소리 끄기")), ("재생 (Ctrl+Shift+P)".into(), "소리 끄기".into()));
        let usual = Bindings::<V>::new("");
        let all = [V::Save, V::Delete, V::ZoomIn, V::ZoomOut, V::ActualSize, V::Info, V::Slideshow, V::RotateLeft].map(|action| usual.hint(action));
        assert_eq!(all, ["Ctrl+S", "Del", "+", "−", "1", "Tab", "F5", ""]);
    }
}
