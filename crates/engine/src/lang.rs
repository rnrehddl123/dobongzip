//! The language that everything is written in. The two stand next to each other wherever a text is needed, so that nobody
//! changes one of them and forgets the other. Nothing has to be looked up, and a missing translation does not get built.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Globalization::GetUserDefaultUILanguage;

use crate::util::format_count;

/// Korean until somebody says otherwise, which is what the tests rely on.
static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn is_english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// Applies to everything that is written from now on, on all threads.
pub fn set_english(on: bool) {
    ENGLISH.store(on, Ordering::Relaxed);
}

/// Whether Windows itself speaks Korean to this user. Everybody else is better served with English.
pub fn windows_is_korean() -> bool {
    const PRIMARY: u16 = 0x3FF;
    const KOREAN: u16 = 0x12;
    unsafe { GetUserDefaultUILanguage() & PRIMARY == KOREAN }
}

/// One of the two.
pub fn tr(korean: &'static str, english: &'static str) -> &'static str {
    if is_english() { english } else { korean }
}

/// Like [`tr`] for `format!`. If English needs something else to fill in, or in another order, that comes after a semicolon:
/// `trf!("{}개 복사", count; "Copied {}", many(count, "item"))`.
#[macro_export]
macro_rules! trf {
    ($korean:literal, $english:literal $(, $value:expr)* $(,)?) => {
        if $crate::lang::is_english() { format!($english $(, $value)*) } else { format!($korean $(, $value)*) }
    };
    ($korean:literal $(, $value:expr)*; $english:literal $(, $other:expr)* $(,)?) => {
        if $crate::lang::is_english() { format!($english $(, $other)*) } else { format!($korean $(, $value)*) }
    };
}

/// Both of them, for constants. Which one it is turns out when it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Text(pub &'static str, pub &'static str);

impl Text {
    /// Something that is the same everywhere.
    pub const fn same(text: &'static str) -> Text {
        Text(text, text)
    }

    pub fn get(self) -> &'static str {
        tr(self.0, self.1)
    }
}

/// A table of alternatives with the names they have right now.
pub fn named<T: Copy, const N: usize>(table: &[(Text, T); N]) -> [(&'static str, T); N] {
    table.map(|(name, value)| (name.get(), value))
}

/// "1 file", "1,234 files". Korean does not need this.
pub fn many(count: u64, one: &str) -> String {
    format!("{} {one}{}", format_count(count), if count == 1 { "" } else { "s" })
}
