//! The program speaks two languages. This file is a program of its own, so that changing the language disturbs no other test.

use std::fs;
use std::path::{Path, PathBuf};

use dz_engine::lang::{self, many, named, tr, Text};
use dz_engine::util::format_size;
use dz_engine::{trf, Error};

/// These read Korean or are about it. What people see of them is somewhere else.
const DATA: [&str; 9] = ["comic.rs", "drawing.rs", "epub.rs", "lang.rs", "markup.rs", "novel.rs", "shots.rs", "subtitle.rs", "zipnames.rs"];

/// Texts that are the same in both languages, names of fonts, and parts that only Korean sentences need.
const ALONE: [&str; 9] =
    ["한국어", "[](){}*†‡※주", "로", "으로", " 파일로", " 폴더로", "KoPubWorld바탕체 Medium", "KoPub바탕체 Medium", "함초롬바탕"];

fn is_korean(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '가'..='힣' | 'ㄱ'..='ㆎ'))
}

/// Where the literals of a source file begin and end, without their quotes. Comments do not count.
fn literals(source: &str) -> Vec<(usize, usize)> {
    let (bytes, mut at, mut found) = (source.as_bytes(), 0, Vec::new());
    let find = |what: &str, from: usize| source[from..].find(what).map_or(source.len(), |i| from + i);
    while at < bytes.len() {
        let rest = &bytes[at..];
        let is_new_word = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        let hashes = rest.iter().skip(1).take_while(|b| **b == b'#').count();
        if rest.starts_with(b"//") {
            at = find("\n", at);
        } else if rest[0] == b'r' && is_new_word && rest.get(1 + hashes) == Some(&b'"') {
            let start = at + hashes + 2;
            let end = find(&format!("\"{}", "#".repeat(hashes)), start);
            found.push((start, end));
            at = end + 1 + hashes;
        } else if rest[0] == b'"' {
            let mut end = at + 1;
            while bytes[end] != b'"' {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            found.push((at + 1, end));
            at = end + 1;
        } else if rest[0] == b'\'' {
            // A letter, or the name of a lifetime.
            let letter = if rest.get(1) == Some(&b'\\') { 2 } else { 1 };
            let end = source[at + letter..].char_indices().nth(1).map(|(i, _)| at + letter + i);
            let end = if letter == 2 { Some(find("'", at + 3)) } else { end };
            at = end.filter(|end| bytes.get(*end) == Some(&b'\'')).map_or(at + 1, |end| end + 1);
        } else {
            at += 1;
        }
    }
    found
}

/// Parts of a source file that nobody gets to see: tests, and what only builds for developers have.
fn hidden(source: &str, literals: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for mark in ["#[cfg(test)]", "#[cfg(all(test", "#[test]", "#[cfg(debug_assertions)]"] {
        for (start, _) in source.match_indices(mark) {
            let mut depth = 0;
            let is_code = |at: usize| !literals.iter().any(|(from, to)| (*from..*to).contains(&at));
            let end = source[start + mark.len()..].char_indices().map(|(i, c)| (start + mark.len() + i, c)).find(|(at, c)| {
                match c {
                    '{' if is_code(*at) => depth += 1,
                    '}' if is_code(*at) => depth -= 1,
                    ';' if depth == 0 => return true,
                    _ => return false,
                }
                depth == 0
            });
            found.push((start, end.map_or(source.len(), |(at, _)| at)));
        }
    }
    found
}

fn sources(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()) {
        if entry.is_dir() {
            sources(&entry, found);
        } else if entry.extension().is_some_and(|e| e == "rs") {
            found.push(entry);
        }
    }
}

/// Whoever adds a text has to say it in both languages.
#[test]
fn nothing_is_only_in_korean() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    ["app/src", "cli/src", "common/src", "engine/src"].iter().for_each(|folder| sources(&crates.join(folder), &mut files));
    let (mut pairs, mut missing) = (0, Vec::new());
    for file in files.iter().filter(|f| !DATA.contains(&f.file_name().unwrap().to_str().unwrap())) {
        let source = fs::read_to_string(file).unwrap().replace("\r\n", "\n");
        let literals = literals(&source);
        let hidden = hidden(&source, &literals);
        for (start, end) in literals.iter().filter(|(start, _)| !hidden.iter().any(|(from, to)| (*from..*to).contains(start))) {
            let text = &source[*start..*end];
            if !is_korean(text) || ALONE.contains(&text) {
                continue;
            }
            let before = source[..start - 1].trim_end();
            if ["tr(", "trf!(", "Text("].iter().any(|call| before.ends_with(call)) {
                pairs += 1;
            // The name of this setting is there for those who cannot read anything else.
            } else if text != "Language (언어)" {
                missing.push(format!("{}:{}: {text}", file.display(), source[..*start].matches('\n').count() + 1));
            }
        }
    }
    assert!(missing.is_empty(), "{} texts without English:\n{}", missing.len(), missing.join("\n"));
    assert!(pairs > 1000, "{pairs}");
}

#[test]
fn both_languages_are_spoken() {
    const TABLE: [(Text, u8); 2] = [(Text("크게", "Large"), 1), (Text::same("20 MB"), 2)];
    let copied = |count: u64| trf!("{count}개 복사했습니다"; "Copied {}", many(count, "item"));
    let place = "바탕 화면";
    let all = || {
        let error = Error::io(tr("파일을 열지", "open the file"), Path::new("a.zip"), &std::io::Error::from_raw_os_error(5)).to_string();
        (tr("열기", "Open"), copied(1), copied(1234), trf!("{}: {place}", "{} at {place}", 3), named(&TABLE), format_size(1), error)
    };
    let korean = all();
    lang::set_english(true);
    let english = all();
    lang::set_english(false);
    assert_eq!((korean.0, korean.1.as_str(), korean.2.as_str(), korean.3.as_str()), ("열기", "1개 복사했습니다", "1234개 복사했습니다", "3: 바탕 화면"));
    assert_eq!((english.0, english.1.as_str(), english.2.as_str(), english.3.as_str()), ("Open", "Copied 1 item", "Copied 1,234 items", "3 at 바탕 화면"));
    assert_eq!((korean.4, english.4), ([("크게", 1), ("20 MB", 2)], [("Large", 1), ("20 MB", 2)]));
    assert_eq!((korean.5.as_str(), english.5.as_str()), ("1바이트", "1 byte"));
    assert!(korean.6.starts_with("파일을 열지 못했습니다.\na.zip\n접근이"), "{}", korean.6);
    assert!(english.6.starts_with("Could not open the file.\na.zip\nAccess was denied."), "{}", english.6);
}
