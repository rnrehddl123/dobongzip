//! Languages: which one the user speaks, how names are sorted in it, and the encodings from before Unicode.

use windows::Win32::Globalization::{
    GetUserDefaultUILanguage, IsDBCSLeadByteEx, LCMapStringEx, MultiByteToWideChar, LCMAP_SORTKEY, MB_ERR_INVALID_CHARS, MULTI_BYTE_TO_WIDE_CHAR_FLAGS,
    NORM_IGNORECASE, SORT_DIGITSASNUMBERS,
};
use windows_core::PCWSTR;

/// Whether Windows itself speaks Korean to this user. Everybody else is better served with English.
pub fn windows_is_korean() -> bool {
    const PRIMARY: u16 = 0x3FF;
    const KOREAN: u16 = 0x12;
    unsafe { GetUserDefaultUILanguage() & PRIMARY == KOREAN }
}

/// Sorting by these keys gives Explorer's order: "2.jpg" before "10.jpg".
///
/// Explorer itself compares names in pairs with `StrCmpLogicalW`, which contradicts itself as soon as there is
/// something like "②" or "²" between ordinary digits. Sorting in Rust panics then. Keys cannot contradict each other.
pub fn sort_key(name: &str) -> Vec<u8> {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let flags = LCMAP_SORTKEY | (NORM_IGNORECASE | SORT_DIGITSASNUMBERS).0;
    let map = |out: Option<&mut [u16]>| unsafe { LCMapStringEx(PCWSTR::null(), flags, &wide, out, None, None, Default::default()) };
    if wide.is_empty() {
        return Vec::new();
    }
    // Lengths are in bytes here, although the buffer is declared as UTF-16.
    let length = map(None).max(0) as usize;
    let mut key = vec![0; length];
    map(Some(&mut key));
    key.iter().flat_map(|unit| unit.to_le_bytes()).take(length).collect()
}

/// A text in this code page. `None` if it cannot be one.
pub fn decode(page: u32, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    unsafe {
        let len = MultiByteToWideChar(page, MB_ERR_INVALID_CHARS, bytes, None);
        if len <= 0 {
            return None;
        }
        let mut wide = vec![0; len as usize];
        MultiByteToWideChar(page, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide));
        String::from_utf16(&wide).ok()
    }
}

/// The same for a text that may be damaged. Something else stands in the place of what cannot be read.
pub fn decode_damaged(page: u32, bytes: &[u8]) -> String {
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let mut wide = vec![0; unsafe { MultiByteToWideChar(page, flags, bytes, None) }.max(0) as usize];
    let count = unsafe { MultiByteToWideChar(page, flags, bytes, Some(&mut wide)) }.max(0) as usize;
    String::from_utf16_lossy(&wide[..count.min(wide.len())])
}

/// Whether another byte belongs to this one in the code page.
#[inline]
pub fn is_lead_byte(page: u32, byte: u8) -> bool {
    unsafe { IsDBCSLeadByteEx(page, byte) }.is_ok()
}
