//! Other names for what is in an archive already.

mod common;

use std::fs;
use std::os::windows::fs::FileTimesExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::*;
use dz_engine::create::{create, rename, rename_problem, test, CreateOptions, Entry, Kind, Level};
use dz_engine::extract::ExtractOptions;
use dz_engine::{Archive, Error, Result};

fn folder(path: &str) -> Entry {
    Entry::Folder(path.into())
}

fn file(archive: &Archive, path: &str) -> Entry {
    Entry::File(archive.info.items.iter().find(|item| !item.is_dir && item.path == path).unwrap_or_else(|| panic!("{path}")).index)
}

fn change(archive: Archive, entry: &Entry, name: &str) -> Result<()> {
    rename(archive, entry, name, &Arc::default())
}

fn paths(path: &Path) -> Vec<String> {
    open(path).unwrap().info.items.iter().map(|item| item.path.clone()).collect()
}

fn reason<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::Other(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// Everything that somebody can see of the items, without their order.
fn listing(archive: &Archive, name: impl Fn(&str) -> String) -> Vec<String> {
    let mut all: Vec<String> = (archive.info.items.iter())
        .map(|i| {
            let times = (i.modified, i.created, i.accessed);
            format!("{} {} {:?} {:?} {:x?} {times:?} {:x} {} {} {:?}", name(&i.path), i.is_dir, i.size, i.packed, i.crc, i.attributes, i.encrypted, i.method, i.link)
        })
        .collect();
    all.sort();
    all
}

/// A file with its own times, all of them long ago.
fn old(path: PathBuf, days: u64) -> PathBuf {
    let time = |hours: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_200_000_000 + days * 86_400 + hours * 3600);
    let times = fs::FileTimes::new().set_created(time(0)).set_modified(time(1)).set_accessed(time(2));
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_times(times).unwrap();
    path
}

/// The password does not matter unless the list is encrypted as well.
#[test]
fn only_the_name_changes() {
    let dir = TempDir::new("rename");
    let big = noise(300_000, 5);
    let sources = [
        old(dir.write("in/a.txt", "a".repeat(5000)), 1),
        old(dir.write("in/읽기 전용.bin", &big), 2),
        old(dir.write("in/sub/deep/c.txt", "c"), 3).ancestors().nth(2).unwrap().to_path_buf(),
        old(dir.write("in/subway.txt", ""), 4),
    ];
    dir.write("in/sub/sub/d.txt", "d".repeat(700));
    fs::create_dir(dir.path("in/sub/empty")).unwrap();
    write_protect(&sources[1]);
    let renames = [("a.txt", "가나다 😀.txt"), ("읽기 전용.bin", "b.bin"), ("subway.txt", "Subway.txt"), ("sub", "새 폴더"), ("새 폴더/sub", "Sub"), ("새 폴더/empty", "비었음"), ("새 폴더/deep/c.txt", "cc")];
    for (number, kind) in [Kind::Zip, Kind::SevenZip].into_iter().enumerate() {
        for (secret, hidden, all_times) in [(false, false, false), (false, false, true), (true, false, true), (true, true, false)] {
            if hidden && kind == Kind::Zip {
                continue;
            }
            let case = format!("{kind:?} {secret} {hidden} {all_times}");
            let options = CreateOptions {
                password: secret.then(|| "abc".to_string()),
                encrypt_names: hidden,
                all_times,
                ..CreateOptions::new(dir.path(&format!("{number}{secret}{hidden}{all_times}.{}", kind.extension())), kind)
            };
            let path = create(&sources, &options, &Arc::default()).unwrap().output;
            let open_it = || if hidden { open_with(&path, "abc") } else { open(&path) }.unwrap();
            // Something from the middle of the noise as it is in the archive, where it is encrypted with a random key.
            let written = fs::read(&path).unwrap();
            let piece = &written[150_000..150_064];
            for (from, to) in renames {
                let archive = open_it();
                let entry = if archive.info.items.iter().any(|item| item.is_dir && item.path == from) { folder(from) } else { file(&archive, from) };
                let new = from.rsplit_once('/').map_or(to.to_string(), |(parents, _)| format!("{parents}/{to}"));
                let expected = listing(&archive, |path| match path.strip_prefix(from) {
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{new}{rest}"),
                    _ => path.to_string(),
                });
                change(archive, &entry, to).unwrap_or_else(|e| panic!("{case} {from}: {e}"));
                assert_eq!(listing(&open_it(), str::to_string), expected, "{case} {from}");
                assert!(fs::read(&path).unwrap().windows(piece.len()).any(|other| other == piece), "{case} {from}");
            }
            assert_eq!(open(&path).is_err(), hidden, "{case}");
            let archive = if secret { open_with(&path, "abc") } else { open(&path) }.unwrap();
            assert_eq!(test(&archive, &Arc::default()).unwrap(), [], "{case}");
            let outcome = run(&archive, &ExtractOptions::smart(&dir.path(&format!("out {case}")))).unwrap();
            assert!(outcome.is_complete(), "{case} {outcome:?}");
            assert_eq!(list_files(&outcome.output), ["Subway.txt", "b.bin", "가나다 😀.txt", "새 폴더/Sub/d.txt", "새 폴더/deep/cc"], "{case}");
            assert!(outcome.output.join("새 폴더/비었음").is_dir(), "{case}");
            assert!(fs::read(outcome.output.join("b.bin")).unwrap() == big, "{case}");
            assert_eq!(read(outcome.output.join("가나다 😀.txt")), "a".repeat(5000), "{case}");
        }
    }
    assert!(dir.files().iter().all(|name| !name.contains("~dz")), "{:?}", dir.files());
}

#[test]
fn folders_need_no_item_of_their_own() {
    let dir = TempDir::new("rename-implicit");
    let zip = RawZip::default().file("a/b/1.txt", "1").file("a/b/c/2.txt", "2").file("A/b/3.txt", "3").file("a/bc/4.txt", "4").file("b/5.txt", "5").file("a/b.txt", "6");
    let path = dir.write("x.zip", zip.build());
    change(open(&path).unwrap(), &folder("a/b"), "가").unwrap();
    assert_eq!(paths(&path), ["a/가/1.txt", "a/가/c/2.txt", "A/b/3.txt", "a/bc/4.txt", "b/5.txt", "a/b.txt"]);
    change(open(&path).unwrap(), &folder("a"), "z").unwrap();
    assert_eq!(paths(&path), ["z/가/1.txt", "z/가/c/2.txt", "A/b/3.txt", "z/bc/4.txt", "b/5.txt", "z/b.txt"]);
    change(open(&path).unwrap(), &folder("z/가/c"), "C").unwrap();
    assert_eq!(paths(&path)[1], "z/가/C/2.txt");
    let archive = open(&path).unwrap();
    for (item, data) in archive.info.items.iter().zip(["1", "2", "3", "4", "5", "6"]) {
        assert_eq!(archive.read(item.index, 10).unwrap(), data.as_bytes(), "{}", item.path);
    }
    assert_eq!(change(archive, &folder("없음"), "x"), Err(Error::Changed));

    // Two files can have the same path. Only the chosen one gets another.
    let path = dir.write("twice.zip", RawZip::default().file("a.txt", "1").file("a.txt", "2").build());
    change(open(&path).unwrap(), &Entry::File(1), "b.txt").unwrap();
    assert_eq!(paths(&path), ["a.txt", "b.txt"]);
    assert_eq!(open(&path).unwrap().read(1, 10).unwrap(), b"2");
}

#[test]
fn names_that_do_not_fit_are_refused() {
    let dir = TempDir::new("rename-refused");
    let zip = RawZip::default().file("a/b.txt", "1").file("a/C.txt", "2").file("Folder/한글/x", "3").file("a.txt", "4").file("both", "5").file("both/y", "6");
    let path = dir.write("x.zip", zip.build());
    let before = fs::read(&path).unwrap();
    let archive = open(&path).unwrap();
    let b = file(&archive, "a/b.txt");
    let long = "가".repeat(256);
    for name in ["", " ", "\u{3000}", ".", "..", "a/b", "a\\b", "a:b", "a*", "?", "\"", "<", ">", "|", "a\n", "\0", "a.", "a ", "con", "NUL.txt", &long] {
        assert!(rename_problem(&archive.info, &b, name).is_some(), "{name:?}");
        assert!(!reason(change(open(&path).unwrap(), &b, name)).is_empty(), "{name:?}");
    }
    let taken = [(&b, "C.txt"), (&b, "c.TXT"), (&folder("a"), "folder"), (&folder("a"), "A.TXT"), (&folder("a"), "BOTH"), (&file(&archive, "a.txt"), "A"), (&file(&archive, "a.txt"), "FOLDER")];
    for (entry, name) in taken {
        assert!(rename_problem(&archive.info, entry, name).is_some_and(|text| text.0.contains("이미")), "{entry:?} {name}");
        assert!(reason(change(open(&path).unwrap(), entry, name)).contains("이미"), "{entry:?} {name}");
    }
    // A folder and a file with the same name are two different things.
    assert!(rename_problem(&archive.info, &folder("both"), "Both").is_some());
    let fine = [(&b, "a.txt"), (&b, "B.TXT"), (&b, ".gitignore"), (&b, " x"), (&folder("a"), "A"), (&folder("Folder/한글"), "folder"), (&b, &long[3..])];
    for (entry, name) in fine {
        assert_eq!(rename_problem(&archive.info, entry, name), None, "{entry:?} {name}");
    }
    // Nothing to do.
    change(archive, &b, "b.txt").unwrap();
    assert!(fs::read(&path).unwrap() == before);
    assert_eq!(dir.files(), ["x.zip"]);
}

#[test]
fn archives_that_cannot_be_changed_stay_as_they_are() {
    let dir = TempDir::new("rename-fixed");
    let source = dir.write("in/a.txt", noise(50_000, 1));
    let make = |name: &str, volume_size| create(std::slice::from_ref(&source), &CreateOptions { volume_size, level: Level::Store, ..CreateOptions::new(dir.path(name), Kind::Zip) }, &Arc::default()).unwrap().output;
    let volume = make("split.zip", Some(20_000));
    assert!(reason(change(open(&volume).unwrap(), &Entry::File(0), "b.txt")).contains("분할"));
    let protected = make("protected.zip", None);
    write_protect(&protected);
    assert!(reason(change(open(&protected).unwrap(), &Entry::File(0), "b.txt")).contains("읽기 전용"));
    let tar = dir.write("x.tar", [tar_entry("a.txt", b'0', "", b"a"), vec![0; 1024]].concat());
    assert!(reason(change(open(&tar).unwrap(), &Entry::File(0), "b.txt")).contains("ZIP"));
    // Another program was faster.
    let path = make("x.zip", None);
    let archive = open(&path).unwrap();
    let other = RawZip::default().file("a.txt", "other").build();
    fs::rename(&path, dir.path("moved.zip")).unwrap();
    fs::write(&path, &other).unwrap();
    assert_eq!(change(archive, &Entry::File(0), "b.txt"), Err(Error::Changed));
    assert_eq!(fs::read(&path).unwrap(), other);
    let progress = Arc::<dz_engine::extract::Progress>::default();
    progress.control.cancel();
    assert_eq!(rename(open(&path).unwrap(), &Entry::File(0), "b.txt", &progress), Err(Error::Cancelled));
    assert_eq!(fs::read(&path).unwrap(), other);
    assert!(dir.files().iter().all(|name| !name.contains("~dz")), "{:?}", dir.files());
}

/// The bytes of a ZIP directory entry that say more than the list here.
fn made_by_and_comment(zip: &[u8]) -> Vec<(u8, u32, Vec<u8>)> {
    let mut found = Vec::new();
    let mut at = zip.windows(4).position(|bytes| bytes == b"PK\x01\x02").unwrap();
    while zip[at..].starts_with(b"PK\x01\x02") {
        let entry = &zip[at..];
        let long = |at: usize| u16::from_le_bytes([entry[at], entry[at + 1]]) as usize;
        let comment = 46 + long(28) + long(30);
        found.push((entry[5], u32::from_le_bytes(entry[38..42].try_into().unwrap()), entry[comment..comment + long(32)].to_vec()));
        at += comment + long(32);
    }
    found
}

#[test]
fn what_other_programs_have_written_stays() {
    let dir = TempDir::new("rename-foreign");
    let script = RawEntry { made_by: 0x031E, external: 0o100755 << 16, comment: b"run me", ..RawEntry::new(b"run.sh", b"#!/bin/sh") };
    let streamed = RawEntry { sizes_behind: true, comment: b"second", ..RawEntry::new(b"streamed.txt", b"data") };
    let next = RawEntry { sizes_behind: true, ..RawEntry::new(b"next.txt", b"more") };
    let zip = RawZip::default().add(script).link("link", "run.sh").add(streamed).add(next);
    let path = dir.write("x.zip", zip.build());
    let before = made_by_and_comment(&fs::read(&path).unwrap());
    let list = listing(&open(&path).unwrap(), |path| path.chars().rev().collect());
    for name in ["run.sh", "link", "streamed.txt"] {
        let archive = open(&path).unwrap();
        let entry = file(&archive, name);
        change(archive, &entry, &name.chars().rev().collect::<String>()).unwrap();
    }
    assert_eq!(made_by_and_comment(&fs::read(&path).unwrap()), before);
    let archive = open(&path).unwrap();
    assert_eq!(listing(&archive, |path| if path == "next.txt" { "txt.txen".into() } else { path.into() }), list);
    assert_eq!(test(&archive, &Arc::default()).unwrap(), []);
    assert_eq!(archive.read(2, 10).unwrap(), b"data");
    assert_eq!(archive.read(3, 10).unwrap(), b"more");
}

/// The encryption that ZIP had first.
fn zip_crypto(password: &str, data: &[u8], check: u8) -> Vec<u8> {
    let step = |crc: u32, byte: u8| !crc32_from(!crc, byte);
    let mut keys = [0x1234_5678u32, 0x2345_6789, 0x3456_7890];
    let update = |keys: &mut [u32; 3], byte: u8| {
        keys[0] = step(keys[0], byte);
        keys[1] = keys[1].wrapping_add(keys[0] & 0xFF).wrapping_mul(134_775_813).wrapping_add(1);
        keys[2] = step(keys[2], (keys[1] >> 24) as u8);
    };
    password.bytes().for_each(|byte| update(&mut keys, byte));
    let head = [7; 11].into_iter().chain([check]);
    head.chain(data.iter().copied())
        .map(|byte| {
            let mask = (keys[2] | 2) & 0xFFFF;
            let mask = (mask.wrapping_mul(mask ^ 1) >> 8) as u8;
            update(&mut keys, byte);
            byte ^ mask
        })
        .collect()
}

/// Goes on from a finished checksum.
fn crc32_from(crc: u32, byte: u8) -> u32 {
    let mut crc = !crc ^ byte as u32;
    for _ in 0..8 {
        crc = if crc & 1 != 0 { crc >> 1 ^ 0xEDB8_8320 } else { crc >> 1 };
    }
    !crc
}

/// With the old encryption, the first bytes tell whether a password is right, and where the sizes are says what to compare them with.
#[test]
fn a_password_is_still_right_afterwards() {
    let dir = TempDir::new("rename-zipcrypto");
    let plain = b"secret";
    let before = zip_crypto("abc", plain, (crc32(plain) >> 24) as u8);
    let behind = zip_crypto("abc", plain, 0x60);
    let ordinary = RawEntry { flags: 1, plain: Some(plain), ..RawEntry::new(b"a/1.txt", &before) };
    let streamed = RawEntry { flags: 1, plain: Some(plain), sizes_behind: true, ..RawEntry::new(b"b/2.txt", &behind) };
    let path = dir.write("x.zip", RawZip::default().add(ordinary).add(streamed).file("b/3.txt", "3").build());
    let read_all = |path: &Path| {
        let archive = open_with(path, "abc").unwrap();
        assert_eq!((archive.read(0, 10).unwrap(), archive.read(1, 10).unwrap()), (plain.to_vec(), plain.to_vec()));
    };
    read_all(&path);
    let original = fs::read(&path).unwrap();
    for (entry, name) in [(Entry::File(1), "x.txt"), (folder("b"), "c")] {
        assert!(reason(change(open(&path).unwrap(), &entry, name)).contains("ZipCrypto"));
        assert!(fs::read(&path).unwrap() == original);
    }
    change(open(&path).unwrap(), &folder("a"), "c").unwrap();
    change(open(&path).unwrap(), &Entry::File(2), "4.txt").unwrap();
    assert_eq!(paths(&path), ["c/1.txt", "b/2.txt", "b/4.txt"]);
    read_all(&path);
    assert!(open_with(&path, "no").unwrap().read(0, 10).is_err());
}

/// H1 regression: renaming a ZIP item with a non-ASCII comment is refused before touching the archive so UTF-8 comments are never corrupted.
#[test]
fn non_ascii_zip_item_comments_are_not_corrupted() {
    let dir = TempDir::new("rename-utf8-comment");
    let emoji = RawEntry { flags: 0x0800, comment: "😀".as_bytes(), ..RawEntry::new("한글.txt".as_bytes(), b"hello") };
    let nested = RawEntry { flags: 0x0800, comment: "도봉산".as_bytes(), ..RawEntry::new("폴더/été.txt".as_bytes(), b"world") };
    let ascii = RawEntry { flags: 0x0800, comment: b"plain ascii", ..RawEntry::new("plain.txt".as_bytes(), b"ok") };
    let path = dir.write("x.zip", RawZip::default().add(emoji).add(nested).add(ascii).build());
    let original = fs::read(&path).unwrap();

    // Direct file rename and parent folder rename with non-ASCII item comments are both refused, leaving the archive byte-for-byte identical.
    for (entry, new_name) in [(Entry::File(0), "changed.txt"), (folder("폴더"), "renamed")] {
        let err = reason(change(open(&path).unwrap(), &entry, new_name));
        assert!(err.contains("설명") || err.contains("comment"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    // ASCII item comments still rename normally and preserve their comment bytes.
    change(open(&path).unwrap(), &Entry::File(2), "ascii.txt").unwrap();
    let comments = made_by_and_comment(&fs::read(&path).unwrap());
    assert_eq!(comments[0].2, "😀".as_bytes());
    assert_eq!(comments[1].2, "도봉산".as_bytes());
    assert_eq!(comments[2].2, b"plain ascii");
}

/// 7-Zip would only keep what is in front of the first NUL of a comment.
#[test]
fn zip_item_comments_with_a_nul_are_not_cut_off() {
    let dir = TempDir::new("rename-nul-comment");
    for (number, comment) in [&b"before\0after"[..], b"\0leading"].into_iter().enumerate() {
        let entry = RawEntry { comment, ..RawEntry::new(b"a/b.txt", b"hello") };
        let path = dir.write(&format!("{number}.zip"), RawZip::default().add(entry).build());
        let original = fs::read(&path).unwrap();
        assert_eq!(made_by_and_comment(&original)[0].2, comment);
        for (entry, name) in [(Entry::File(0), "c.txt"), (folder("a"), "c")] {
            assert!(reason(change(open(&path).unwrap(), &entry, name)).contains("설명"), "{comment:?}");
            assert!(fs::read(&path).unwrap() == original, "{comment:?}");
        }
    }
    assert_eq!(dir.files(), ["0.zip", "1.zip"]);
}
