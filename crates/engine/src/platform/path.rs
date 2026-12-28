//! Paths and texts in the form that Windows takes and gives.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Null-terminated UTF-16.
pub fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

pub fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Without a zero at the end.
pub fn from_wide(path: &[u16]) -> PathBuf {
    OsString::from_wide(path).into()
}

/// Null-terminated, and in a form that Windows also takes when it has more than 260 characters.
pub fn long_path(path: &Path) -> io::Result<Vec<u16>> {
    let full: Vec<u16> = std::path::absolute(path)?.as_os_str().encode_wide().collect();
    let prefix = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    let mut out = if full.len() < 240 || full.starts_with(&prefix(r"\\?\")) {
        full
    } else if full.starts_with(&prefix(r"\\")) {
        [&prefix(r"\\?\UNC\"), &full[2..]].concat()
    } else {
        [prefix(r"\\?\"), full].concat()
    };
    out.push(0);
    Ok(out)
}

/// A path as Windows calls it, in the form that everybody knows.
pub fn plain_path(path: &[u16]) -> PathBuf {
    let prefix = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    let plain = match path.strip_prefix(prefix(r"\\?\UNC\").as_slice()) {
        Some(server) => [&prefix(r"\\"), server].concat(),
        None => path.strip_prefix(prefix(r"\\?\").as_slice()).unwrap_or(path).to_vec(),
    };
    from_wide(&plain)
}
