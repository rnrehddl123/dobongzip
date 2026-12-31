//! Colors for light and dark mode.

use crate::gfx::{Color, Font};

#[derive(Clone, Copy)]
pub struct Theme {
    pub dark: bool,
    /// What the translucent window background roughly looks like. Used where Mica is unavailable.
    pub base: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub card: Color,
    pub card_line: Color,
    pub raised: Color,
    pub raised_line: Color,
    pub hover: Color,
    pub press: Color,
    pub accent: Color,
    /// Gradient for primary buttons and progress.
    pub glow1: Color,
    pub glow2: Color,
    pub on_accent: Color,
    /// Background of selected things.
    pub tint: Color,
    pub danger: Color,
    pub warn: Color,
    pub popup: Color,
    pub popup_line: Color,
    pub line: Color,
    pub field: Color,
}

const INK: Color = Color::hex(0x13201B);
const SNOW: Color = Color::hex(0xEFF6F2);

pub const LIGHT: Theme = Theme {
    dark: false,
    base: Color::hex(0xF1F5F3),
    text: INK,
    dim: INK.alpha(0.64),
    faint: INK.alpha(0.44),
    card: Color::WHITE.alpha(0.74),
    card_line: INK.alpha(0.07),
    raised: Color::WHITE.alpha(0.92),
    raised_line: INK.alpha(0.11),
    hover: INK.alpha(0.05),
    press: INK.alpha(0.09),
    accent: Color::hex(0x0A8A66),
    glow1: Color::hex(0x10A97C),
    glow2: Color::hex(0x0B8FA6),
    on_accent: Color::WHITE,
    tint: Color::hex(0x10B084).alpha(0.13),
    danger: Color::hex(0xD2452A),
    warn: Color::hex(0xB86E00),
    popup: Color::hex(0xFCFEFD),
    popup_line: INK.alpha(0.10),
    line: INK.alpha(0.08),
    field: Color::WHITE.alpha(0.9),
};

pub const DARK: Theme = Theme {
    dark: true,
    base: Color::hex(0x191D1C),
    text: SNOW,
    dim: SNOW.alpha(0.66),
    faint: SNOW.alpha(0.42),
    card: Color::WHITE.alpha(0.045),
    card_line: Color::WHITE.alpha(0.07),
    raised: Color::WHITE.alpha(0.075),
    raised_line: Color::WHITE.alpha(0.09),
    hover: Color::WHITE.alpha(0.06),
    press: Color::WHITE.alpha(0.03),
    accent: Color::hex(0x4BE0A6),
    glow1: Color::hex(0x3EDD99),
    glow2: Color::hex(0x27B9D2),
    on_accent: Color::hex(0x04241A),
    tint: Color::hex(0x3EDD99).alpha(0.15),
    danger: Color::hex(0xFF7E61),
    warn: Color::hex(0xFFC560),
    popup: Color::hex(0x272D2B),
    popup_line: Color::WHITE.alpha(0.10),
    line: Color::WHITE.alpha(0.08),
    field: Color::BLACK.alpha(0.24),
};

pub const BODY: Font = Font::new(14.0, 450);
pub const STRONG: Font = Font::new(14.0, 650);
pub const SMALL: Font = Font::new(12.5, 450);
pub const SMALL_STRONG: Font = Font::new(12.5, 650);
pub const TITLE: Font = Font::new(20.0, 700);

/// Symbols from Segoe Fluent Icons.
pub mod icon {
    pub const BACK: char = '\u{E72B}';
    pub const FORWARD: char = '\u{E72A}';
    pub const UP: char = '\u{E74A}';
    pub const HOME: char = '\u{E80F}';
    pub const CHEVRON: char = '\u{E76C}';
    pub const CHEVRON_LEFT: char = '\u{E76B}';
    pub const SEARCH: char = '\u{E721}';
    pub const SETTINGS: char = '\u{E713}';
    pub const LIST: char = '\u{EA37}';
    pub const GRID: char = '\u{F0E2}';
    pub const TRASH: char = '\u{E74D}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const FOLDER_OPEN: char = '\u{E838}';
    pub const PICTURE: char = '\u{E8B9}';
    pub const LOCK: char = '\u{E72E}';
    pub const CLOSE: char = '\u{E8BB}';
    pub const CANCEL: char = '\u{E711}';
    pub const MINIMIZE: char = '\u{E921}';
    pub const MAXIMIZE: char = '\u{E922}';
    pub const RESTORE: char = '\u{E923}';
    pub const CHECK: char = '\u{E73E}';
    pub const WARNING: char = '\u{E7BA}';
    pub const PAUSE: char = '\u{E769}';
    pub const PLAY: char = '\u{E768}';
    pub const ZIP: char = '\u{F012}';
    pub const DOCUMENT: char = '\u{E8A5}';
    pub const COPY: char = '\u{E8C8}';
    pub const DESKTOP: char = '\u{E977}';
    pub const DOWNLOAD: char = '\u{E896}';
    pub const REFRESH: char = '\u{E72C}';
    pub const INFO: char = '\u{E946}';
    pub const SAVE: char = '\u{E74E}';
    pub const ZOOM_IN: char = '\u{E8A3}';
    pub const ZOOM_OUT: char = '\u{E71F}';
    pub const ROTATE: char = '\u{E7AD}';
    pub const FULLSCREEN: char = '\u{E740}';
    pub const TO_WINDOW: char = '\u{E73F}';
    pub const ONE_PAGE: char = '\u{E7C3}';
    pub const SCROLL: char = '\u{EC8F}';
    pub const BOOK: char = '\u{E736}';
    pub const ADD: char = '\u{E710}';
    pub const EYE: char = '\u{E7B3}';
    pub const EYE_OFF: char = '\u{ED1A}';
    pub const MORE: char = '\u{E712}';
    pub const SORT_UP: char = '\u{E70E}';
    pub const SORT_DOWN: char = '\u{E70D}';
    pub const EXPORT: char = '\u{EDE1}';
    pub const TEST: char = '\u{E9D5}';
    pub const DRIVE: char = '\u{EDA2}';
    pub const REMOVE: char = '\u{E738}';
    pub const RENAME: char = '\u{E8AC}';
    pub const LETTERS: char = '\u{E8D2}';
    pub const SMALLER: char = '\u{E8E7}';
    pub const LARGER: char = '\u{E8E8}';
    /// A ribbon. The font has nothing but a list for this, so the canvas draws it by itself.
    pub const MARK: char = '\u{F8F1}';
    pub const HEART: char = '\u{EB51}';
    pub const RETURN: char = '\u{E7A7}';
    pub const FILM: char = '\u{E714}';
    pub const VOLUME: char = '\u{E767}';
    pub const MUTED: char = '\u{E74F}';
    pub const LAST_TRACK: char = '\u{E892}';
    pub const NEXT_TRACK: char = '\u{E893}';
    pub const REPEAT: char = '\u{E8EE}';
    pub const SUBTITLES: char = '\u{E7F0}';
    pub const MUSIC: char = '\u{E8D6}';
    pub const GLOBE: char = '\u{E774}';
    pub const PIN: char = '\u{E718}';
    pub const PINNED: char = '\u{E840}';
}
