//! File name rules: safe output paths, archive base names and split-volume sets.

use std::path::{Path, PathBuf};

use windows::Win32::Globalization::{LCMapStringEx, LCMAP_SORTKEY, NORM_IGNORECASE, SORT_DIGITSASNUMBERS};
use windows_core::PCWSTR;

use crate::error::{Error, Result};
use crate::lang::tr;
use crate::trf;
use crate::streams::Control;

/// Windows allows no more UTF-16 units for the name of one file.
pub const LONGEST: usize = 255;
/// So many files with the same name mean that something else is wrong.
const MOST: u32 = 9999;

/// Splits a path stored in an archive into components that are safe to create under a folder.
/// Absolute paths, drive letters, `..`, reserved device names and illegal characters cannot escape.
pub fn safe_components(path: &str) -> Vec<String> {
    path.split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .map(safe_component)
        .collect()
}

fn safe_component(part: &str) -> String {
    let out: String = part
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\' => '_',
            c if (c as u32) < 32 => '_',
            // 7-Zip maps characters Windows forbids into this private range.
            c if (0xF000..=0xF07F).contains(&(c as u32)) => '_',
            // Direction overrides can disguise "exe" as "jpg" in Explorer.
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => '_',
            c => c,
        })
        .collect();
    // Before the rest, because the cut can bring a dot or a space to the end. It counts whole syllables, and does not go
    // through the middle of one.
    let mut out = shorten(compose_hangul(out), 240);
    // Windows silently strips trailing dots and spaces, which would make two names collide.
    let kept = out.trim_end_matches(['.', ' ']).len();
    if kept < out.len() {
        let tail = out[kept..].chars().count();
        out.truncate(kept);
        out.extend(std::iter::repeat_n('_', tail));
    }
    if is_reserved(&out) {
        out.insert(0, '_');
    }
    out
}

/// A Mac takes Korean syllables apart, and Windows shows the pieces next to each other and sees another name in them. This
/// puts them together the way it is described in section 3.12 of the Unicode standard. Normalizing everything would turn
/// some ideographs into others, so nothing else is changed.
pub fn compose_hangul(name: String) -> String {
    // Most names have none of these pieces. All of them begin with the same byte, and that is found much sooner.
    if !name.as_bytes().contains(&0xE1) || !name.contains(|c| ('\u{1100}'..='\u{11FF}').contains(&c)) {
        return name;
    }
    let mut out = String::with_capacity(name.len());
    let mut last = None;
    for c in name.chars() {
        let joined = last.and_then(|last| join_hangul(last, c));
        if joined.is_some() {
            out.pop();
        }
        let c = joined.unwrap_or(c);
        out.push(c);
        last = Some(c);
    }
    out
}

/// A consonant with the vowel after it, or a syllable that ends with a vowel with the consonant after it.
fn join_hangul(first: char, second: char) -> Option<char> {
    let (first, second) = (first as u32, second as u32);
    let code = match (first, second) {
        (0x1100..=0x1112, 0x1161..=0x1175) => 0xAC00 + ((first - 0x1100) * 21 + second - 0x1161) * 28,
        // Syllables with the same beginning follow each other, and the first of them has nothing at its end.
        (0xAC00..=0xD7A3, 0x11A8..=0x11C2) if (first - 0xAC00).is_multiple_of(28) => first + second - 0x11A8 + 1,
        _ => return None,
    };
    char::from_u32(code)
}

fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        s => {
            let mut chars = s.chars();
            let prefix: String = chars.by_ref().take(3).collect();
            (prefix == "COM" || prefix == "LPT")
                && matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³'))
                && chars.next().is_none()
        }
    }
}

/// Limits a name to `max` UTF-16 units and keeps its extension.
fn shorten(name: String, max: usize) -> String {
    if name.encode_utf16().count() <= max {
        return name;
    }
    let (stem, ext) = split_extension(&name);
    let ext = if ext.encode_utf16().count() > 20 { "" } else { ext };
    cut(stem, max - ext.encode_utf16().count()) + ext
}

/// As much of the text as fits into `room` UTF-16 units.
fn cut(stem: &str, mut room: usize) -> String {
    let mut out = String::new();
    for c in stem.chars() {
        if c.len_utf16() > room {
            break;
        }
        room -= c.len_utf16();
        out.push(c);
    }
    out
}

/// ("photo", ".jpg"); names such as ".gitignore" have no extension.
pub fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// Lower-case extension without the dot.
pub fn extension(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    split_extension(name).1.trim_start_matches('.').to_lowercase()
}

/// What Windows and macOS leave in folders for themselves. Nobody misses it anywhere else.
pub const JUNK: [&str; 5] = ["Thumbs.db", "desktop.ini", ".DS_Store", "._*", "__MACOSX"];

pub fn is_junk(name: &str) -> bool {
    JUNK.iter().any(|pattern| matches(pattern, name))
}

/// How the files begin that a Mac calls "._" and the name of another file.
pub(crate) const APPLE_DOUBLE: [u8; 4] = [0, 5, 0x16, 7];

/// Other files can be called that as well, so only their contents tell whether they are junk.
pub(crate) fn has_mac_prefix(name: &str) -> bool {
    name.starts_with("._")
}

/// Everything in there comes from a Mac.
pub(crate) fn is_mac_folder(name: &str) -> bool {
    name.eq_ignore_ascii_case("__MACOSX")
}

/// Compares a name with a pattern in which `*` stands for anything and `?` for a single character.
pub fn matches(pattern: &str, name: &str) -> bool {
    let letters = |text: &str| text.to_lowercase().chars().collect::<Vec<_>>();
    let (pattern, name) = (letters(pattern), letters(name));
    let (mut p, mut n) = (0, 0);
    // Where to go on when the rest does not fit: after the last `*`, which has to stand for one character more.
    let mut retry = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                p += 1;
                retry = Some((p, n));
            }
            Some(c) if *c == '?' || *c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((after, from)) = retry else { return false };
                retry = Some((after, from + 1));
                (p, n) = (after, from + 1);
            }
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// "name (2).txt" for the number 2, and the name itself for the number 1. What is too long loses the end of its stem, so
/// that `reserve` more units fit behind it. Folders have no extension that would have to stay.
pub fn numbered(name: &str, is_file: bool, number: u32, reserve: usize) -> String {
    let units = |text: &str| text.encode_utf16().count();
    let (stem, ext) = if is_file { split_extension(name) } else { (name, "") };
    let tail = if number > 1 { format!(" ({number}){ext}") } else { ext.to_string() };
    let room = LONGEST - reserve;
    if units(stem) + units(&tail) <= room {
        return format!("{stem}{tail}");
    }
    let ext = if units(ext) > 20 { "" } else { ext };
    let tail = if number > 1 { format!(" ({number}){ext}") } else { ext.to_string() };
    // Windows would not keep a dot or a space at the end.
    let stem = cut(stem, room - units(&tail));
    format!("{}{tail}", stem.trim_end_matches(['.', ' ']))
}

/// The first of these names that is not taken. An error is one right away: another number would not make a name valid, nor
/// open a folder that is closed.
pub fn free_name(
    name: &str,
    is_file: bool,
    reserve: usize,
    control: Option<&Control>,
    mut is_taken: impl FnMut(&str) -> Result<bool>,
) -> Result<String> {
    for number in 1..=MOST {
        if control.is_some_and(|c| c.is_cancelled()) {
            return Err(Error::Cancelled);
        }
        let name = numbered(name, is_file, number, reserve);
        if !is_taken(&name)? {
            return Ok(name);
        }
    }
    Err(Error::Other(trf!("같은 이름의 파일이 너무 많아서 새 이름을 정하지 못했습니다.\n{name}", "No new name could be found because too many files have the same name.\n{name}")))
}

/// `parent\name`, or `parent\name (2)` and so on when it already exists.
pub fn unique_path(parent: &Path, name: &str, is_file: bool) -> Result<PathBuf> {
    free_name(name, is_file, 0, None, |name| is_occupied(&parent.join(name))).map(|name| parent.join(name))
}

/// Whether something has this path already, for finding a free one. Unlike with [`exists`], a name that no file can have
/// and a folder that nobody may look into are errors.
pub fn is_occupied(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(tr("이 이름을 쓰지", "use this name"), path, &e)),
    }
}

/// Like `Path::exists`, but also true for broken links and entries we may not open. Not for names that no file can have.
pub fn exists(path: &Path) -> bool {
    match path.symlink_metadata() {
        Ok(_) => true,
        Err(e) => !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidFilename),
    }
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

// ---- archive names ----

const COMPRESSED_TAR: [&str; 8] = [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.z", ".tar.lzma", ".tar.lz4", ".tar.br"];
const SHORT_TAR: [&str; 9] = [".tgz", ".tpz", ".tbz", ".tbz2", ".txz", ".tzst", ".taz", ".tlz", ".tar"];

/// True for tar.gz and its relatives, which are unpacked in one step.
pub fn is_compressed_tar(name: &str) -> bool {
    let lower = name.to_lowercase();
    COMPRESSED_TAR.iter().any(|e| lower.ends_with(e)) || SHORT_TAR[..8].iter().any(|e| lower.ends_with(e))
}

/// Folder name for an archive: "a.zip" -> "a", "b.tar.gz" -> "b", "c.part1.rar" -> "c", "d.7z.001" -> "d".
pub fn base_name(file_name: &str) -> String {
    let mut name = file_name;
    if let Some((stem, digits)) = name.rsplit_once('.') {
        if digits.len() >= 2 && digits.bytes().all(|b| b.is_ascii_digit()) && !stem.is_empty() {
            name = stem;
        }
    }
    let lower = name.to_lowercase();
    // to_lowercase can change byte lengths for exotic letters; the suffixes are ASCII, so count from the end.
    let cut = |len: usize| name.len().checked_sub(len).filter(|i| name.is_char_boundary(*i)).map(|i| &name[..i]);
    let stem = if let Some(ext) = COMPRESSED_TAR.iter().find(|e| lower.ends_with(**e)) {
        cut(ext.len()).unwrap_or(name)
    } else if let Some((stem, _)) = rar_part(name) {
        stem
    } else {
        split_extension(name).0
    };
    let stem = safe_components(stem).join("_");
    if stem.trim().is_empty() {
        tr("압축 푼 파일", "Extracted files").to_string()
    } else {
        stem
    }
}

/// "x.part03.rar" -> ("x", "03")
fn rar_part(name: &str) -> Option<(&str, &str)> {
    let (rest, ext) = name.rsplit_once('.')?;
    let (stem, part) = rest.rsplit_once('.')?;
    let prefix = part.get(..4)?;
    let digits = part.get(4..)?;
    (ext.eq_ignore_ascii_case("rar")
        && prefix.eq_ignore_ascii_case("part")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !stem.is_empty())
    .then_some((stem, digits))
}

/// "r07" -> ('r', 2): a letter and the number of digits after it.
fn letter_and_digits(ext: &str) -> Option<(char, usize)> {
    let (letter, digits) = ext.split_at_checked(1)?;
    let is_volume = digits.len() >= 2 && digits.bytes().all(|b| b.is_ascii_digit());
    is_volume.then_some((letter.chars().next()?.to_ascii_lowercase(), digits.len()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    Single,
    /// name.zip.001, name.zip.002, ...
    Numbered,
    /// name.part1.rar, name.part2.rar, ...
    RarParts,
    /// name.rar, name.r00, name.r01, ...
    RarOld,
    /// name.z01, name.z02, ..., name.zip
    ZipSplit,
}

/// All the files that belong to one archive.
#[derive(Debug, Clone)]
pub struct VolumeSet {
    pub kind: VolumeKind,
    /// The file to open.
    pub first: PathBuf,
    /// Every existing volume in order, including `first`.
    pub parts: Vec<PathBuf>,
}

impl VolumeSet {
    /// Finds the set that `path` belongs to, whichever volume was picked.
    pub fn find(path: &Path) -> VolumeSet {
        let single = || VolumeSet { kind: VolumeKind::Single, first: path.to_path_buf(), parts: vec![path.to_path_buf()] };
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
            return single();
        };
        let sequence = |make: &dyn Fn(usize) -> String, start: usize| -> Vec<PathBuf> {
            (start..).map(|n| dir.join(make(n))).take_while(|p| p.is_file()).collect()
        };
        // Volume 10 can belong to 01 or to 1, and volume 1000 to 0001 or to 001.
        let numbered = |digits: &str, shortest: usize, make: &dyn Fn(usize, usize) -> String| -> Vec<PathBuf> {
            let shortest = if digits.starts_with('0') { digits.len() } else { shortest };
            let mut widths = (shortest..=digits.len()).rev();
            widths.find_map(|width| Some(sequence(&|n| make(n, width), 1)).filter(|p| !p.is_empty())).unwrap_or_default()
        };

        if let Some((stem, digits)) = rar_part(name) {
            let ext = &name[name.len() - 3..];
            let word = &name[stem.len() + 1..stem.len() + 5];
            let parts = numbered(digits, 1, &|n, width| format!("{stem}.{word}{n:0width$}.{ext}"));
            return match parts.first() {
                Some(first) => VolumeSet { kind: VolumeKind::RarParts, first: first.clone(), parts },
                None => single(),
            };
        }

        let Some((stem, ext)) = name.rsplit_once('.') else { return single() };
        let ext_lower = ext.to_ascii_lowercase();
        if ext.len() >= 3 && ext.bytes().all(|b| b.is_ascii_digit()) {
            let parts = numbered(ext, 3, &|n, width| format!("{stem}.{n:0width$}"));
            return match parts.first() {
                Some(first) => VolumeSet { kind: VolumeKind::Numbered, first: first.clone(), parts },
                None => single(),
            };
        }

        let volume = letter_and_digits(ext);
        // r00..r99 continue as s00..s99.
        if ext_lower == "rar" || matches!(volume, Some(('r'..='y', 2))) {
            let first = dir.join(format!("{stem}.rar"));
            let rest = sequence(&|n| format!("{stem}.{}{:02}", (b'r' + (n / 100) as u8) as char, n % 100), 0);
            if !rest.is_empty() && first.is_file() {
                let parts = std::iter::once(first.clone()).chain(rest).collect();
                return VolumeSet { kind: VolumeKind::RarOld, first, parts };
            }
        }
        if ext_lower == "zip" || matches!(volume, Some(('z', _))) {
            let first = dir.join(format!("{stem}.zip"));
            let mut parts = sequence(&|n| format!("{stem}.z{n:02}"), 1);
            if !parts.is_empty() && first.is_file() {
                parts.push(first.clone());
                return VolumeSet { kind: VolumeKind::ZipSplit, first, parts };
            }
        }
        single()
    }

    pub fn is_split(&self) -> bool {
        self.kind != VolumeKind::Single
    }

    /// False if a volume is missing somewhere before this one. The ones that were found may then be another archive.
    pub fn contains(&self, path: &Path) -> bool {
        let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
        self.parts.iter().any(|part| same(part, path))
    }

    /// Name of the first volume that is not there.
    pub fn gap(&self) -> Option<String> {
        if self.kind == VolumeKind::ZipSplit {
            let name = self.first.file_name()?.to_str()?;
            return Some(format!("{}.z{:02}", split_extension(name).0, self.parts.len()));
        }
        self.next_missing()
    }

    pub fn total_size(&self) -> u64 {
        self.parts.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum()
    }

    /// Name of the volume that should follow the last one found, for "missing volume" messages.
    pub fn next_missing(&self) -> Option<String> {
        let last = self.parts.last()?.file_name()?.to_str()?.to_string();
        match self.kind {
            VolumeKind::Numbered => {
                let (stem, ext) = last.rsplit_once('.')?;
                Some(format!("{stem}.{:0width$}", ext.parse::<u32>().ok()? + 1, width = ext.len()))
            }
            VolumeKind::RarParts => {
                let (stem, digits) = rar_part(&last)?;
                let rest = &last[stem.len() + 5 + digits.len()..];
                let word = &last[stem.len() + 1..stem.len() + 5];
                Some(format!("{stem}.{word}{:0width$}{rest}", digits.parse::<u32>().ok()? + 1, width = digits.len()))
            }
            VolumeKind::RarOld => {
                let (stem, _) = last.rsplit_once('.')?;
                let n = self.parts.len() - 1;
                Some(format!("{stem}.{}{:02}", (b'r' + (n / 100) as u8) as char, n % 100))
            }
            VolumeKind::ZipSplit | VolumeKind::Single => None,
        }
    }
}

/// Collapses a selection to one entry per archive, e.g. all parts of one split set become part 1. A part that is not
/// connected with the others stays what it is, so that opening it can say what is missing.
pub fn distinct_archives(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths
        .iter()
        .map(|p| Some(VolumeSet::find(p)).filter(|set| set.contains(p)).map_or_else(|| p.clone(), |set| set.first))
        .filter(|p| seen.insert(p.to_string_lossy().to_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_stay_inside() {
        let safe = |p: &str| safe_components(p).join("/");
        assert_eq!(safe("a/b.txt"), "a/b.txt");
        assert_eq!(safe("../../evil.exe"), "evil.exe");
        assert_eq!(safe("a/../../b"), "a/b");
        assert_eq!(safe("C:\\Windows\\x.dll"), "C_/Windows/x.dll");
        assert_eq!(safe("/etc/passwd"), "etc/passwd");
        assert_eq!(safe("\\\\server\\share\\f"), "server/share/f");
        assert_eq!(safe("a.txt:stream"), "a.txt_stream");
        assert_eq!(safe("CON"), "_CON");
        assert_eq!(safe("con.txt"), "_con.txt");
        assert_eq!(safe("COM1"), "_COM1");
        assert_eq!(safe("COM10.txt"), "COM10.txt");
        assert_eq!(safe("console.txt"), "console.txt");
        assert_eq!(safe("name. "), "name__");
        assert_eq!(safe("..."), "___");
        assert_eq!(safe("a\u{202E}gpj.exe"), "a_gpj.exe");
        assert_eq!(safe("한글 (1).txt"), "한글 (1).txt");
        assert!(safe_components("..").is_empty());
        assert!(safe_components("/").is_empty());
    }

    #[test]
    fn long_names_keep_their_extension() {
        let long = format!("{}.txt", "가".repeat(400));
        let got = safe_components(&long).remove(0);
        assert!(got.encode_utf16().count() <= 240 && got.ends_with(".txt"));
        // Without its overlong extension, this name would end in spaces, and Windows would make ".." out of it.
        let hostile = format!("..{}.{}", " ".repeat(238), "x".repeat(21));
        assert_eq!(safe_components(&hostile), ["_".repeat(240)]);
        let reserved = format!("con.{}", "x".repeat(300));
        assert_eq!(safe_components(&reserved), ["_con"]);
    }

    #[test]
    fn korean_from_a_mac_is_put_together() {
        let safe = |p: &str| safe_components(p).join("/");
        for (name, expected) in [
            ("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}.txt", "한글.txt"),
            ("\u{1102}\u{1162}\u{1109}\u{1161}\u{110C}\u{1175}\u{11AB}/\u{1100}\u{1161}.jpg", "내사진/가.jpg"),
            // The first and the last of each kind.
            ("\u{1100}\u{1161}", "\u{AC00}"),
            ("\u{1112}\u{1175}", "\u{D788}"),
            ("\u{1100}\u{1161}\u{11A8}", "\u{AC01}"),
            ("\u{1100}\u{1161}\u{11C2}", "\u{AC1B}"),
            ("\u{1112}\u{1175}\u{11C2}", "\u{D7A3}"),
            // Only the end is missing.
            ("하\u{11AB}글", "한글"),
            // There is no room for a second one, and the next syllable begins with one of its own.
            ("한\u{11AB}", "한\u{11AB}"),
            ("\u{1100}\u{1161}\u{11A8}\u{11A8}", "각\u{11A8}"),
            ("\u{1100}\u{1100}\u{1161}\u{1161}", "\u{1100}가\u{1161}"),
        ] {
            assert_eq!(safe(name), expected, "{name:?}");
        }
        for first in 0..19 {
            for vowel in 0..21 {
                for last in 0..28 {
                    let pieces = [Some(0x1100 + first), Some(0x1161 + vowel), (last > 0).then_some(0x11A7 + last)];
                    let name: String = pieces.into_iter().flatten().filter_map(char::from_u32).collect();
                    assert_eq!(safe(&name).chars().map(u32::from).collect::<Vec<_>>(), [0xAC00 + (first * 21 + vowel) * 28 + last]);
                }
            }
        }
        assert_eq!(base_name("\u{1102}\u{1162}\u{1109}\u{1161}\u{110C}\u{1175}\u{11AB}.zip"), "내사진");
    }

    #[test]
    fn nothing_but_korean_pieces_is_put_together() {
        for name in [
            "한글.txt",
            // Pieces on their own, or in an order that makes no syllable.
            "\u{1100}",
            "\u{1161}",
            "\u{11A8}",
            "\u{1161}\u{1100}",
            "\u{1100}\u{11A8}",
            "\u{1100} \u{1161}",
            "a\u{1161}\u{11A8}",
            // Letters as they are typed, also half as wide.
            "ㄱㅏ",
            "ㅋㅋㅋ",
            "\u{FFA1}\u{FFC2}",
            // Old Korean, right behind the end of what belongs together.
            "\u{1112}\u{119E}\u{11AB}",
            "\u{1113}\u{1161}",
            "\u{1100}\u{1160}",
            "\u{1100}\u{1176}",
            "가\u{11A7}",
            "가\u{11C3}",
            "\u{A960}\u{1161}",
            // Windows would make other characters out of these.
            "\u{F914}園.txt",
            "\u{F900}\u{FA0E}",
            "e\u{301}.txt",
            "か\u{3099}.txt",
            "\u{212B}",
        ] {
            assert_eq!(safe_components(name), [name], "{name:?}");
        }
        // Not even next to some.
        assert_eq!(safe_components("e\u{301}\u{F914}か\u{3099}\u{1100}\u{1161}ㅏ"), ["e\u{301}\u{F914}か\u{3099}가ㅏ"]);
    }

    #[test]
    fn korean_is_put_together_before_it_is_cut() {
        let taken_apart = |count: usize| format!("{}.txt", "\u{1112}\u{1161}\u{11AB}".repeat(count));
        assert_eq!(safe_components(&taken_apart(200)), [format!("{}.txt", "한".repeat(200))]);
        assert_eq!(safe_components(&taken_apart(236)), [format!("{}.txt", "한".repeat(236))]);
        assert_eq!(safe_components(&taken_apart(237)), [format!("{}.txt", "한".repeat(236))]);
    }

    #[test]
    fn base_names() {
        for (name, expected) in [
            ("사진.zip", "사진"),
            ("a.b.zip", "a.b"),
            ("docs.tar.gz", "docs"),
            ("docs.TAR.XZ", "docs"),
            ("docs.tgz", "docs"),
            ("movie.part1.rar", "movie"),
            ("movie.part001.RAR", "movie"),
            ("data.7z.001", "data"),
            ("data.zip.010", "data"),
            ("data.tar.gz.001", "data"),
            ("note.txt.gz", "note.txt"),
            ("noext", "noext"),
            (".zip", ".zip"),
            ("v1.2.zip", "v1.2"),
            ("archive.2024", "archive"),
        ] {
            assert_eq!(base_name(name), expected, "{name}");
        }
    }

    #[test]
    fn patterns() {
        for (pattern, name, expected) in [
            ("*.tmp", "a.TMP", true),
            ("*.tmp", "a.tmp.txt", false),
            ("*.tmp", ".tmp", true),
            ("node_modules", "Node_Modules", true),
            ("node_modules", "node_modules2", false),
            ("사진?.jpg", "사진1.jpg", true),
            ("사진?.jpg", "사진.jpg", false),
            ("*a*b*c", "xxaxxbxabxc", true),
            ("*a*b*c", "xxaxxbxabx", false),
            ("a*", "a", true),
            ("**", "", true),
            ("?", "", false),
            ("", "a", false),
        ] {
            assert_eq!(matches(pattern, name), expected, "{pattern} and {name}");
        }
        assert!(is_junk("THUMBS.DB") && is_junk("__MACOSX") && is_junk("._사진.jpg") && !is_junk("thumbs.db.zip"));
    }

    #[test]
    fn natural_order() {
        let mut names = vec!["10.jpg", "", "B1", "2.jpg", "1.jpg", "가10", "b2", "①.jpg", "가9", "a", "1 (2).jpg", "②.jpg", "m²", "m3"];
        names.sort_by_cached_key(|name| sort_key(name));
        assert_eq!(names, ["", "1 (2).jpg", "1.jpg", "2.jpg", "10.jpg", "①.jpg", "②.jpg", "a", "B1", "b2", "m3", "m²", "가9", "가10"]);
        assert_eq!(sort_key("Photo.JPG"), sort_key("photo.jpg"));
    }

    #[test]
    fn volume_sets() {
        let dir = std::env::temp_dir().join(format!("dz-volumes-{}", crate::util::unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let touch = |names: &[&str]| names.iter().for_each(|n| std::fs::write(dir.join(n), b"x").unwrap());
        let find = |name: &str| {
            let set = VolumeSet::find(&dir.join(name));
            (set.kind, set.first.file_name().unwrap().to_str().unwrap().to_string(), set.parts.len(), set.next_missing())
        };
        touch(&["n.7z.001", "n.7z.002", "n.7z.003", "p.part1.rar", "p.part2.rar", "o.rar", "o.r00", "o.r01"]);
        touch(&["z.zip", "z.z01", "z.z02", "solo.zip", "solo.rar", "lonely.7z.002"]);
        assert_eq!(find("n.7z.002"), (VolumeKind::Numbered, "n.7z.001".into(), 3, Some("n.7z.004".into())));
        assert_eq!(find("p.part2.rar"), (VolumeKind::RarParts, "p.part1.rar".into(), 2, Some("p.part3.rar".into())));
        assert_eq!(find("o.r01"), (VolumeKind::RarOld, "o.rar".into(), 3, Some("o.r02".into())));
        assert_eq!(find("o.rar").0, VolumeKind::RarOld);
        assert_eq!(find("z.z01"), (VolumeKind::ZipSplit, "z.zip".into(), 3, None));
        assert_eq!(find("solo.zip").0, VolumeKind::Single);
        assert_eq!(find("solo.rar").0, VolumeKind::Single);
        // Numbers without leading zeros, and numbers that outgrew their zeros.
        let unpadded: Vec<_> = (1..=11).map(|n| format!("u.part{n}.rar")).collect();
        let outgrown: Vec<_> = (1..=101).map(|n| format!("w.part{n:02}.rar")).collect();
        touch(&unpadded.iter().chain(&outgrown).map(String::as_str).collect::<Vec<_>>());
        assert_eq!(find("u.part10.rar"), (VolumeKind::RarParts, "u.part1.rar".into(), 11, Some("u.part12.rar".into())));
        assert_eq!(find("w.part100.rar"), (VolumeKind::RarParts, "w.part01.rar".into(), 101, Some("w.part102.rar".into())));
        assert_eq!(find("w.part07.rar").1, "w.part01.rar");
        let hundreds: Vec<_> = (0..=100).map(|n| format!("h.{}{:02}", if n < 100 { 'r' } else { 's' }, n % 100)).collect();
        touch(&hundreds.iter().map(String::as_str).chain(["h.rar", "k.zip", "k.z01", "k.001", "k.1000"]).collect::<Vec<_>>());
        assert_eq!(find("h.s00"), (VolumeKind::RarOld, "h.rar".into(), 102, Some("h.s01".into())));
        assert_eq!(find("k.z100").1, "k.zip");
        assert_eq!(find("k.1000"), (VolumeKind::Numbered, "k.001".into(), 1, Some("k.002".into())));
        // Without its first part, the file itself is all we have.
        assert_eq!(find("lonely.7z.002"), (VolumeKind::Single, "lonely.7z.002".into(), 1, None));

        let picked: Vec<_> = ["n.7z.001", "n.7z.003", "n.7z.002", "solo.zip"].iter().map(|n| dir.join(n)).collect();
        assert_eq!(distinct_archives(&picked), [dir.join("n.7z.001"), dir.join("solo.zip")]);

        // Where one is missing, those behind it have nothing to do with those before it.
        touch(&["gap.zip.001", "gap.zip.003", "gap.rar", "gap.r00", "gap.r02", "gap.z01", "gap.z03", "gap.zip"]);
        for (name, gap) in [("gap.zip.003", "gap.zip.002"), ("gap.r02", "gap.r01"), ("gap.z03", "gap.z02")] {
            let set = VolumeSet::find(&dir.join(name));
            assert_eq!((set.contains(&dir.join(name)), set.gap().as_deref()), (false, Some(gap)));
            assert!(set.contains(&set.first) && set.contains(&dir.join(name.replace('3', "1").replace("r02", "R00"))));
            assert_eq!(distinct_archives(&[dir.join(name), set.first.clone()]), [dir.join(name), set.first]);
        }

        assert_eq!(unique_path(&dir, "solo.zip", true), Ok(dir.join("solo (2).zip")));
        assert_eq!(unique_path(&dir, "solo.zip", false), Ok(dir.join("solo.zip (2)")));
        assert_eq!(unique_path(&dir, "new", false), Ok(dir.join("new")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn numbers_fit_behind_long_names() {
        let units = |name: &str| name.encode_utf16().count();
        let long = format!("{}.zip", "가".repeat(251));
        assert_eq!((numbered(&long, true, 1, 0), units(&numbered(&long, true, 12, 0))), (long.clone(), 255));
        for reserve in [0, 4, 5] {
            for number in [1, 2, 9999] {
                let name = numbered(&long, true, number, reserve);
                assert!(units(&name) <= 255 - reserve && name.ends_with(".zip") && name.contains(" (") == (number > 1), "{name}");
            }
        }
        // Half of a character is none, and a name does not end with a space.
        assert_eq!(units(&numbered(&"😀".repeat(200), true, 1, 0)), 254);
        assert_eq!(numbered(&format!("{} b", "a".repeat(254)), false, 1, 0), "a".repeat(254));
        assert_eq!((numbered("a.tar", false, 2, 0), numbered("a.tar", true, 2, 0)), ("a.tar (2)".into(), "a (2).tar".into()));

        let dir = std::env::temp_dir().join(format!("dz-long-{}", crate::util::unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&long), "x").unwrap();
        let second = unique_path(&dir, &long, true).unwrap();
        assert!(second.to_string_lossy().ends_with(" (2).zip"));
        std::fs::write(second, "x").unwrap();
        assert!(unique_path(&dir, &long, true).unwrap().to_string_lossy().ends_with(" (3).zip"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn looking_for_a_name_comes_to_an_end() {
        // No number makes these valid.
        for name in ["a?.zip", "a\u{1}.zip", "a|b"] {
            assert!(matches!(unique_path(&std::env::temp_dir(), name, true), Err(Error::Other(_))), "{name:?}");
        }
        assert!(!exists(&std::env::temp_dir().join("x".repeat(300))));
        let mut tries = 0;
        let taken = |_: &str| {
            tries += 1;
            Ok(true)
        };
        assert!(matches!(free_name("a.zip", true, 0, None, taken), Err(Error::Other(m)) if m.contains("너무 많아서")));
        assert_eq!(tries, MOST);
        let control = Control::default();
        control.cancel();
        assert_eq!(free_name("a.zip", true, 0, Some(&control), |_| Ok(false)), Err(Error::Cancelled));
        assert_eq!(free_name("a.zip", true, 0, None, |_| Err(Error::Corrupt)), Err(Error::Corrupt));
    }
}
