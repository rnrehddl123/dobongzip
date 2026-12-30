//! Files that are not compressed are read right from the archive. What is found there has to be the file, and nothing else.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use common::*;
use dz_engine::create::{create, CreateOptions, Kind, Level};
use dz_engine::spans::Raw;
use dz_engine::Archive;

fn number_of(archive: &Archive, name: &str) -> u32 {
    archive.info.items.iter().find(|i| i.name() == name).unwrap_or_else(|| panic!("{name} is not in the archive")).index
}

/// All of it, in pieces that end somewhere in the middle of a volume.
fn contents(raw: &Raw) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer = [0; 70_001];
    while (out.len() as u64) < raw.size {
        let room = buffer.len().min((raw.size - out.len() as u64) as usize);
        let n = raw.source.read_at(&mut buffer[..room], raw.offset + out.len() as u64).unwrap();
        assert!(n > 0, "the archive ends before the file does");
        out.extend(&buffer[..n]);
    }
    out
}

/// Whoever only looks at the list is told the same.
fn assert_list_agrees(archive: &Archive) {
    for item in &archive.info.items {
        let is_raw = archive.info.raw_span(item.index).is_some();
        assert_eq!(archive.info.seems_raw(item), is_raw, "{}: {} {:?}", archive.info.path.display(), item.path, item.method);
    }
}

fn packed(dir: &TempDir, name: &str, options: impl FnOnce(&mut CreateOptions)) -> std::path::PathBuf {
    let mut settings = CreateOptions { level: Level::Store, ..CreateOptions::new(dir.path(name), Kind::Zip) };
    options(&mut settings);
    create(&[dir.path("in")], &settings, &Arc::default()).unwrap().output
}

#[test]
fn stored_files_are_read_right_from_the_archive() {
    let dir = TempDir::new("spans");
    let film = noise(300_000, 3);
    dir.write("in/하위/영상.mp4", &film);
    dir.write("in/다른 것.txt", "안녕하세요".repeat(500));
    dir.write("in/빈 파일.mp4", "");

    let archive = open(&packed(&dir, "stored.zip", |_| {})).unwrap();
    let index = number_of(&archive, "영상.mp4");
    let (offset, size) = archive.info.raw_span(index).unwrap();
    assert!(size == 300_000 && offset > 30);
    let bytes = fs::read(&archive.info.path).unwrap();
    assert_eq!(&bytes[offset as usize..][..film.len()], film);
    assert_eq!(contents(&archive.info.raw(index).unwrap()), film);
    assert_eq!(contents(&archive.info.raw(number_of(&archive, "다른 것.txt")).unwrap()), "안녕하세요".repeat(500).as_bytes());
    // There is nothing to be read, and nothing of that number.
    assert_eq!((archive.info.raw_span(number_of(&archive, "빈 파일.mp4")), archive.info.raw_span(9999)), (None, None));
    assert_list_agrees(&archive);

    // Cut into three files, one of which begins within the film.
    let first = packed(&dir, "cut.zip", |o| o.volume_size = Some(120_000));
    let archive = open(&first).unwrap();
    assert!(archive.info.volumes.len() == 3 && first.to_string_lossy().ends_with(".001"));
    assert_eq!(contents(&archive.info.raw(number_of(&archive, "영상.mp4")).unwrap()), film);
    assert_list_agrees(&archive);

    // What is compressed or encrypted has to go through 7-Zip.
    let texts = |options: &dyn Fn(&mut CreateOptions), password: Option<&str>| {
        let path = packed(&dir, "other.zip", |o| options(o));
        let archive = password.map_or_else(|| open(&path), |p| open_with(&path, p)).unwrap();
        let span = archive.info.raw_span(number_of(&archive, "다른 것.txt"));
        assert_list_agrees(&archive);
        drop(archive);
        fs::remove_file(path).unwrap();
        span
    };
    assert_eq!(texts(&|o| o.level = Level::Normal, None), None);
    assert_eq!(texts(&|o| o.password = Some("abc".into()), Some("abc")), None);
    assert_eq!(texts(&|o| (o.password, o.weak_encryption) = (Some("abc".into()), true), Some("abc")), None);
    assert!(texts(&|_| {}, None).is_some());
    let solid = packed(&dir, "solid.7z", |o| o.kind = Kind::SevenZip);
    let archive = open(&solid).unwrap();
    assert_eq!(archive.info.raw_span(number_of(&archive, "영상.mp4")), None);
    assert_list_agrees(&archive);
}

#[test]
fn unusual_archives_do_not_mislead() {
    let dir = TempDir::new("odd-spans");
    let plain = || RawZip::default().file("a.txt", "before").file("film.mp4", "moving pictures").build();
    let read = |path: &Path| {
        let archive = open(path).unwrap();
        let index = number_of(&archive, "film.mp4");
        assert_eq!(archive.read(index, 100).unwrap(), b"moving pictures", "{}", path.display());
        archive.info.raw(index).map(|raw| contents(&raw))
    };
    let found = || Some(b"moving pictures".to_vec());
    assert_eq!(read(&dir.write("plain.zip", plain())), found());
    // Everything lies further back than the archive says.
    let program = [b"MZ".as_slice(), &[0; 700], &plain()].concat();
    assert_eq!(read(&dir.write("program.exe", program)), found());
    // Some programs note how hard they have tried to compress a file, even if nothing came of it.
    for flags in [0x0802, 0x0804, 0x0806] {
        let tried = RawZip::default().file("a.txt", "before").add(RawEntry { flags, ..RawEntry::new(b"film.mp4", b"moving pictures") });
        assert_eq!(read(&dir.write("tried.zip", tried.build())), found(), "{flags:x}");
    }
    // Only one of the two places says that it is not compressed.
    let mut doubtful = plain();
    let header = doubtful.windows(4).enumerate().filter(|(_, w)| w == b"PK\x03\x04").nth(1).unwrap().0;
    doubtful[header + 8] = 8;
    let archive = open(&dir.write("doubtful.zip", doubtful)).unwrap();
    assert_eq!(archive.info.raw_span(1), None);
    // The archive ends within the file.
    let mut short = plain();
    let directory = short.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let second = directory + 46 + 5;
    for at in [second + 20, second + 24] {
        short[at..at + 4].copy_from_slice(&5000u32.to_le_bytes());
    }
    if let Ok(archive) = open(&dir.write("short.zip", short)) {
        assert!(archive.info.items.iter().all(|i| i.size != Some(5000) || archive.info.raw_span(i.index).is_none()));
    }
    // Another file has taken the place of the archive.
    let path = dir.write("changing.zip", plain());
    let archive = open(&path).unwrap();
    assert!(archive.info.raw_span(1).is_some());
    fs::rename(&path, dir.path("moved.zip")).unwrap();
    dir.write("changing.zip", plain());
    assert_eq!(archive.info.raw_span(1), None);
}

/// Sizes and positions of large archives are written in another place, whether they are large or not.
#[test]
fn large_archives_are_understood() {
    let dir = TempDir::new("zip64");
    let (name, data) = (b"film.mp4", b"moving pictures");
    let (size, crc) = (data.len() as u64, crc32(data).to_le_bytes());
    let unknown = [0xFF; 4];
    let shared = |extra: u16| [&45u16.to_le_bytes()[..], &[0, 0, 0, 0, 0, 0x60, 0x99, 0x59], &crc, &unknown, &unknown, &8u16.to_le_bytes(), &extra.to_le_bytes()].concat();
    let sizes = [size.to_le_bytes(), size.to_le_bytes()].concat();
    let mut zip = vec![0; 0];
    // Something else comes first, so that the position is not zero.
    let first = RawZip::default().file("a.txt", "before").build();
    let first_data = first.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let first_entry = first[first_data..first.len() - 22].to_vec();
    zip.extend(&first[..first_data]);
    let start = zip.len() as u64;
    zip.extend([b"PK\x03\x04", &shared(20)[..], name, &[1, 0, 16, 0], &sizes, data].concat());
    let directory = zip.len() as u64;
    zip.extend(&first_entry);
    zip.extend([b"PK\x01\x02", &45u16.to_le_bytes()[..], &shared(28), &[0; 6], &[0; 4], &unknown, name, &[1, 0, 24, 0], &sizes, &start.to_le_bytes()].concat());
    let end = zip.len() as u64;
    let number = |n: u64| n.to_le_bytes();
    zip.extend([b"PK\x06\x06", &number(44)[..], &[45, 0, 45, 0], &[0; 8], &number(2), &number(2), &number(end - directory), &number(directory)].concat());
    zip.extend([b"PK\x06\x07", &[0; 4][..], &number(end), &[1, 0, 0, 0]].concat());
    zip.extend([b"PK\x05\x06\0\0\0\0", &[0xFF; 12][..], &[0; 2]].concat());

    let archive = open(&dir.write("large.zip", zip)).unwrap();
    let index = number_of(&archive, "film.mp4");
    assert_eq!(archive.read(index, 100).unwrap(), data);
    assert_eq!(contents(&archive.info.raw(index).unwrap()), data);
    assert_eq!(contents(&archive.info.raw(number_of(&archive, "a.txt")).unwrap()), b"before");
}

#[test]
fn files_in_tar_archives_are_read_where_they_are() {
    let dir = TempDir::new("tar-spans");
    let film = noise(200_000, 5);
    let long = format!("src/{}/a film with quite a long name.mp4", "deep folder ".repeat(12).trim_end());
    dir.write(&long, &film);
    dir.write("src/a.txt", "x".repeat(511));
    dir.write("src/b.txt", "y".repeat(512));
    dir.write("src/c/end.mp4", "the last one");
    for (name, option) in [("plain.tar", ""), ("ustar.tar", "--format=ustar"), ("gnu.tar", "--format=gnutar"), ("pax.tar", "--format=pax"), ("small.tar.gz", "-z"), ("small.tar.xz", "-J")] {
        // The old format has no place for the long name.
        let names: &[&str] = if name == "ustar.tar" { &["a.txt", "b.txt", "c"] } else { &["."] };
        let mut args = vec!["-cf", name, "-C", "src"];
        args.extend(names);
        if !option.is_empty() {
            args.insert(0, option);
        }
        bsdtar(&dir.0, &args);
        let archive = open(&dir.path(name)).unwrap();
        let files: Vec<_> = archive.info.items.iter().filter(|i| !i.is_dir).collect();
        assert_eq!(files.len(), if name == "ustar.tar" { 3 } else { 4 }, "{name}");
        for item in files {
            let raw = archive.info.raw(item.index).unwrap_or_else(|| panic!("{name}: {}", item.path));
            assert_eq!(contents(&raw), archive.read(item.index, 1 << 20).unwrap(), "{name}: {}", item.path);
        }
        for folder in archive.info.items.iter().filter(|i| i.is_dir) {
            assert_eq!(archive.info.raw_span(folder.index), None, "{name}");
        }
        assert_list_agrees(&archive);
    }

    // One wrong letter in a header, and nobody knows any more where the next file begins.
    let mut damaged = fs::read(dir.path("ustar.tar")).unwrap();
    let whole = open(&dir.path("ustar.tar")).unwrap();
    assert!(whole.info.raw_span(number_of(&whole, "end.mp4")).is_some());
    damaged[3] ^= 1;
    if let Ok(archive) = open(&dir.write("damaged.tar", damaged)) {
        assert!(archive.info.items.iter().all(|i| archive.info.raw_span(i.index).is_none()));
    }
}

/// bsdtar can only write such names in a Korean Windows, so these are made by hand.
#[test]
fn korean_names_in_tar_archives_change_nothing() {
    let dir = TempDir::new("tar-spans-korean");
    let film = noise(200_000, 5);
    let long = format!("{}/아주 긴 이름의 영상.mp4", "깊은 폴더".repeat(12));
    let end = || vec![0; 1024];
    for way in [LongName::Pax, LongName::Gnu] {
        let long_one = long_tar_entry(way, &long, &tar_entry("cut-off", b'0', "", &film));
        let entries = [tar_entry("a.txt", b'0', "", &[b'x'; 511]), long_one, tar_entry("다/", b'5', "", b""), tar_entry("다/끝.mp4", b'0', "", b"the last one"), end()];
        let archive = open(&dir.write(&format!("{way:?}.tar"), entries.concat())).unwrap();
        let files: Vec<_> = archive.info.items.iter().filter(|i| !i.is_dir).collect();
        assert_eq!(files.iter().map(|i| i.path.replace('\\', "/")).collect::<Vec<_>>(), ["a.txt", &long, "다/끝.mp4"], "{way:?}");
        for (item, data) in files.iter().zip([&[b'x'; 511], &film[..], b"the last one"]) {
            assert_eq!(contents(&archive.info.raw(item.index).unwrap()), data, "{way:?}: {}", item.path);
            assert_eq!(archive.read(item.index, 1 << 20).unwrap(), data, "{way:?}: {}", item.path);
        }
        assert_list_agrees(&archive);
    }
    // "끝.mp4" as the old format has it from a Korean Windows. What it is called depends on who reads it, but not what is in it.
    let old = [tar_entry(b"\xB3\xA1.mp4", b'0', "", &film), tar_entry("b.txt", b'0', "", b"behind it"), end()].concat();
    let archive = open(&dir.write("old.tar", old)).unwrap();
    assert_eq!(archive.info.items.len(), 2);
    for (item, data) in archive.info.items.iter().zip([&film[..], b"behind it"]) {
        assert_eq!(contents(&archive.info.raw(item.index).unwrap()), data);
        assert_eq!(archive.read(item.index, 1 << 20).unwrap(), data);
    }
    assert_list_agrees(&archive);
}

/// The list of all files is in the last volume, and it is the only one that is there.
#[test]
fn volumes_that_are_missing_are_not_read_from() {
    let dir = TempDir::new("spans-missing");
    let mut data = RawZip::default().file("a.mp4", &"a".repeat(500)).file("b.mp4", &"b".repeat(500)).build();
    let end = data.len() - 22;
    // This is the second volume, and the list begins in it.
    data[end + 4] = 1;
    data[end + 6] = 1;
    if let Ok(archive) = open(&dir.write("a.zip", data)) {
        assert_eq!(archive.info.missing_volume.as_deref(), Some("a.z01"));
        for item in &archive.info.items {
            assert!(!archive.info.seems_raw(item) && archive.info.raw(item.index).is_none(), "{}", item.path);
        }
        assert!(!archive.info.defects().is_empty());
    }
}

/// What comes between the list and its end can be just as long as what the list says about the first file.
#[test]
fn a_gap_behind_the_list_does_not_mix_up_the_files() {
    let dir = TempDir::new("spans-gap");
    let whole = RawZip::default().file("a.mp4", &"a".repeat(500)).file("b.mp4", &"b".repeat(500)).build();
    for gap in [0, 51, 102] {
        let end = whole.len() - 22;
        let data = [&whole[..end], &vec![0; gap], &whole[end..]].concat();
        let Ok(archive) = open(&dir.write(&format!("{gap}.zip"), data)) else { continue };
        for (name, text) in [("a.mp4", "a"), ("b.mp4", "b")] {
            let Some(raw) = archive.info.raw(number_of(&archive, name)) else { continue };
            assert_eq!(contents(&raw), text.repeat(500).as_bytes(), "{gap}: {name}");
        }
        assert_eq!(archive.info.raw(0).is_some(), archive.info.raw(1).is_some());
    }
}

/// Workers open an archive once more, wherever in the file it was found the first time.
#[test]
fn archives_behind_a_program_can_be_opened_again() {
    let dir = TempDir::new("spans-reopen");
    dir.write("in/a.txt", "a".repeat(500));
    let mut opened = 0;
    for kind in [Kind::Zip, Kind::SevenZip] {
        let archive = fs::read(packed(&dir, &format!("plain.{}", kind.extension()), |options| options.kind = kind)).unwrap();
        for extension in ["exe", "sfx", kind.extension()] {
            let path = dir.write(&format!("x.{extension}"), [b"MZ".as_slice(), &vec![7; 3000], &archive].concat());
            let Ok(first) = open(&path) else { continue };
            opened += 1;
            let again = Archive::reopen(&first.info, None, &Arc::default()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(again.read(number_of(&first, "a.txt"), 1000).unwrap(), "a".repeat(500).as_bytes());
        }
    }
    assert!(opened >= 4, "{opened}");
}
