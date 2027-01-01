//! Finding entries of an archive by what somebody has typed, and what there is to say about an entry.

use std::collections::BTreeSet;

use dz_engine::archive::Link;
use dz_engine::lang::tr;
use dz_engine::names::compose_hangul;
use dz_engine::{trf, ArchiveInfo, Item};

use crate::failure::{self, Failure};
use crate::fields;
use crate::json::{Fields, Json};

/// Without what makes no difference for Windows: which letters are capitals, and that a Mac has taken the syllables apart.
pub fn comparable(text: &str) -> String {
    compose_hangul(text.to_lowercase())
}

/// The names that a path is made of. In front of some, there is a "./" that nobody types.
pub fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty() && *part != ".")
}

// ---- patterns ----

/// `*` stands for anything, also for a `/`, and `?` for a single character.
#[derive(Clone, Debug)]
pub struct Pattern {
    letters: Vec<char>,
    /// It is about the whole path and not only about the name.
    is_path: bool,
    is_exact: bool,
}

impl Pattern {
    pub fn new(text: &str, is_exact: bool) -> Pattern {
        let text = text.replace('\\', "/");
        let letters = if is_exact { compose_hangul(text.clone()) } else { comparable(&text) };
        Pattern { letters: letters.trim_end_matches('/').chars().collect(), is_path: text.trim_end_matches('/').contains('/'), is_exact }
    }

    pub fn fits(&self, path: &str) -> bool {
        let path = path.trim_end_matches('/');
        let text = if self.is_path { path } else { path.rsplit('/').next().unwrap_or(path) };
        let text = if self.is_exact { compose_hangul(text.to_string()) } else { comparable(text) };
        fits(&self.letters, &text.chars().collect::<Vec<_>>())
    }
}

/// Like `names::matches` of the engine, which always takes capital letters for small ones.
fn fits(pattern: &[char], name: &[char]) -> bool {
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

// ---- entries ----

/// What a path in an archive leads to.
#[derive(Debug, Default)]
pub struct Found<'a> {
    /// There can be several files with the same path.
    pub files: Vec<&'a Item>,
    /// Folders with this path, as it is written in the archive. Not every folder has an entry of its own.
    pub folders: BTreeSet<String>,
    /// Those folders and everything in them.
    pub inside: Vec<&'a Item>,
}

/// The path as it is written comes first, and then how Windows would look at it. Something is always found if there is no error.
pub fn find<'a>(info: &'a ArchiveInfo, path: &str) -> Result<Found<'a>, Failure> {
    let wanted = path.replace('\\', "/");
    let exact: Vec<&str> = parts(&wanted).collect();
    let loose: Vec<String> = exact.iter().map(|part| comparable(part)).collect();
    if exact.is_empty() {
        return Err(Failure::usage(trf!("압축파일 안의 경로가 아닙니다: {path}", "This is no path in an archive: {path}")));
    }
    let collect = |is_same: &dyn Fn(usize, &str) -> bool| {
        let mut found = Found::default();
        for item in &info.items {
            let mut own = parts(&item.path);
            if !(0..exact.len()).all(|at| own.next().is_some_and(|part| is_same(at, part))) {
                continue;
            }
            if own.next().is_none() && !item.is_dir {
                found.files.push(item);
            } else {
                found.folders.insert(beginning(&item.path, exact.len()));
                found.inside.push(item);
            }
        }
        // Whoever writes a "/" at the end means a folder.
        if wanted.ends_with('/') {
            found.files.clear();
        }
        (!found.files.is_empty() || !found.folders.is_empty()).then_some(found)
    };
    collect(&|at, part| part == exact[at]).or_else(|| collect(&|at, part| comparable(part) == loose[at])).ok_or_else(|| {
        let similar = similar(info, &loose[loose.len() - 1]);
        let failure = Failure::new(failure::ENTRY_NOT_FOUND, trf!("압축파일 안에 없습니다: {path}", "The archive has no such entry: {path}"));
        let hint = match similar.first() {
            Some(first) => trf!("혹시 {first} 인가요?", "Did you mean {first}?"),
            None => tr("dz list로 경로를 볼 수 있습니다.", "Run dz list to see all paths.").to_string(),
        };
        failure.hint(hint).with("entry", path).with("similar", similar.into_iter().map(Json::from).collect::<Vec<_>>())
    })
}

/// So much of a path as belongs to the first names in it, without changing how it is written.
fn beginning(path: &str, count: usize) -> String {
    let mut left = count;
    let mut end = 0;
    for part in path.split('/') {
        end += part.len() + 1;
        left -= (!part.is_empty() && part != ".") as usize;
        if left == 0 {
            break;
        }
    }
    path[..(end - 1).min(path.len())].to_string()
}

/// A few paths that somebody may have meant.
fn similar(info: &ArchiveInfo, name: &str) -> Vec<String> {
    const MOST: usize = 5;
    let stem_of = |name: &str| name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_string();
    let stem = stem_of(name);
    let called = |is_it: &dyn Fn(&str) -> bool| -> Vec<String> {
        info.items.iter().filter(|item| is_it(&comparable(parts(&item.path).last().unwrap_or_default()))).map(|item| item.path.clone()).take(MOST).collect()
    };
    let mut found = called(&|other| other == name);
    if found.is_empty() {
        found = called(&|other| other.contains(name));
    }
    if found.is_empty() {
        found = called(&|other| stem_of(other) == stem);
    }
    if found.is_empty() && !stem.is_empty() {
        found = called(&|other| other.contains(&stem));
    }
    found
}

pub fn ambiguous(path: &str, paths: Vec<Json>, hint: &str) -> Failure {
    let count = paths.len() as u64;
    let message = trf!("{path}에 맞는 항목이 {}개입니다.", dz_engine::util::format_count(count); "{path} could be any of {}.", dz_engine::lang::many(count, "entry").replace("entrys", "entries"));
    Failure::new(failure::ENTRY_AMBIGUOUS, message).hint(hint).with("candidates", paths.into_iter().take(20).collect::<Vec<_>>())
}

// ---- telling about them ----

/// The number of its item is there to tell two files with the same path apart.
pub fn entry_json(item: &Item) -> Fields {
    let mut fields = fields! {
        "index" => item.index,
        "path" => item.path.as_str(),
        "is_dir" => item.is_dir,
        "size" => item.size.filter(|_| !item.is_dir),
        "packed" => item.packed.filter(|_| !item.is_dir),
        "modified" => item.modified.map(iso_time),
        "crc" => item.crc.map(|crc| format!("{crc:08x}")),
        "method" => &*item.method,
        "encrypted" => item.encrypted,
    };
    if let Some(link) = &item.link {
        fields.push(("link", link_json(link)));
    }
    fields
}

pub fn link_json(link: &Link) -> Json {
    let (kind, target) = match link {
        Link::Symbolic(target) => ("symbolic", target.as_deref()),
        Link::Hard(target) => ("hard", Some(target.as_str())),
    };
    fields! { "kind" => kind, "target" => target }.into()
}

/// "2024-05-01T09:30:00Z" for the time of a file as Windows counts it: in steps of 100 ns from the year 1601 on.
pub fn iso_time(time: u64) -> String {
    let seconds = time / 10_000_000;
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // The days are counted from the 1st of March in the year 0 on, so that the leap day is the last one of its year.
    let days = days + 584_694;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = era * 400 + year_of_era + (month <= 2) as u64;
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_is_about_the_name_or_about_the_path() {
        let fits = |pattern: &str, path: &str| Pattern::new(pattern, false).fits(path);
        assert!(fits("*.RS", "src/main.rs") && fits("main.?s", "src/main.rs") && fits("src/*.rs", "src/deep/er/main.rs") && fits("src\\*", "src/a"));
        assert!(!fits("*.rs", "main.rs.txt") && !fits("src/*.rs", "lib/main.rs") && !fits("src", "src/main.rs") && !fits("main", "main.rs"));
        // With a "/" at the end, it still is only a name.
        assert!(fits("docs/", "a/docs") && fits("*", "a/b") && fits("도봉*", "a/\u{1103}\u{1169}\u{1107}\u{1169}\u{11bc}산.jpg"));
        let exact = Pattern::new("*.RS", true);
        assert!(exact.fits("a/B.RS") && !exact.fits("a/b.rs"));
    }

    #[test]
    fn the_beginning_of_a_path_stays_as_it_is_written() {
        for (path, count, expected) in [("a/b/c", 1, "a"), ("a/b/c", 2, "a/b"), ("./a//b/c", 2, "./a//b"), ("/a/b", 1, "/a"), ("a/", 1, "a"), ("a", 1, "a")] {
            assert_eq!(beginning(path, count), expected, "{path}");
        }
    }

    #[test]
    fn times_are_written_as_everybody_reads_them() {
        for (seconds, expected) in [
            (0, "1601-01-01T00:00:00Z"), (11_644_473_600, "1970-01-01T00:00:00Z"), (11_644_473_600 + 951_782_399, "2000-02-28T23:59:59Z"), (11_644_473_600 + 951_782_400, "2000-02-29T00:00:00Z"),
            (11_644_473_600 + 1_798_761_599, "2026-12-31T23:59:59Z"), (11_644_473_600 + 4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(iso_time(seconds * 10_000_000 + 9), expected);
        }
        // Whatever an archive says, it only has to end.
        assert!(iso_time(u64::MAX).ends_with('Z'));
    }
}
