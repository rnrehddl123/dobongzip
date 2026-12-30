//! What can be done without 7z.dll. This is a program of its own, because the library is chosen once for all tests in it.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use common::{bsdtar, crc32, open, read, TempDir};
use dz_engine::create::{create, CreateOptions, Kind, Level, Method};
use dz_engine::Error;

include!("common/codec.rs");

/// Whatever the headers of a ZIP file say about the file `name`, looked up without any help. Its name has to be marked as UTF-8 in both
/// places, or it is something else in a Windows of another language.
fn assert_has(zip: &[u8], name: &str, data: &[u8], what: &str) {
    let u16_at = |at: usize| u16::from_le_bytes([zip[at], zip[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes([zip[at], zip[at + 1], zip[at + 2], zip[at + 3]]);
    // The signature, and how far behind it the flags and the name are.
    for (signature, flags, len, text) in [(b"PK\x03\x04", 6, 26, 30), (b"PK\x01\x02", 8, 28, 46)] {
        let found = zip.windows(4).enumerate().filter(|(_, bytes)| bytes == signature).map(|(at, _)| at);
        let own: Vec<usize> = found.filter(|at| u16_at(at + len) as usize == name.len() && zip[at + text..].starts_with(name.as_bytes())).collect();
        assert!(own.len() == 1 && u16_at(own[0] + flags) & 0x800 != 0, "{what}: {name} at {own:?}");
        if signature == b"PK\x01\x02" {
            assert_eq!((u32_at(own[0] + 16), u32_at(own[0] + 24) as usize), (crc32(data), data.len()), "{what}: {name}");
        }
    }
}

/// Loading the library takes time, so nobody does it for nothing. All of this is one test, because the codec stays once it is
/// there.
#[test]
fn nobody_loads_the_library_for_nothing() {
    let dir = TempDir::new("no-library");
    // Nobody can delete it while it is loaded, so in the end it stays there until the next time.
    let library = Path::new(env!("CARGO_TARGET_TMPDIR")).join("late-7z.dll");
    let _ = fs::remove_file(&library);
    assert!(!library.exists());
    dz_engine::use_library(library.clone());
    let words = "안녕하세요, 도봉집입니다.\r\n".repeat(20_000);
    dir.write("in/readme.txt", &words);
    dir.write("in/sub/empty.txt", "");
    dir.write("한글/읽어보기.txt", &words);
    dir.write("한글/하위/빈 파일.txt", "");
    // Apart from the Korean names, because bsdtar has to work in there.
    fs::create_dir(dir.path("out")).unwrap();
    let make = |from: &str, level, method| create(&[dir.path(from)], &CreateOptions { level, method, ..CreateOptions::new(dir.path("out/x.zip"), Kind::Zip) }, &Arc::default());
    // Whoever needs it is told that it is not there, before anything is written.
    let needs_it = |level, method| {
        for from in ["in", "한글"] {
            let refused = make(from, level, method);
            assert!(matches!(&refused, Err(Error::Other(why)) if why.contains("7z.dll")), "{level:?} {method:?}: {refused:?}");
        }
        assert_eq!(dir.files(), ["in/readme.txt", "in/sub/empty.txt", "한글/읽어보기.txt", "한글/하위/빈 파일.txt"]);
    };
    // Returns the one with Korean names. Nothing but the library can read that in every Windows, so it has to wait until that is there.
    let does_without = |level, method| {
        let pack = |from: &str| {
            let created = make(from, level, method).unwrap();
            assert_eq!((created.files, created.failures.len()), (2, 0), "{level:?} {method:?}");
            let zip = fs::read(dir.path("out/x.zip")).unwrap();
            assert_eq!(zip.len() < words.len(), level != Level::Store, "{level:?} {method:?}");
            zip
        };
        pack("in");
        bsdtar(&dir.path("out"), &["-xf", "x.zip"]);
        assert!(read(dir.path("out/in/readme.txt")) == words && read(dir.path("out/in/sub/empty.txt")).is_empty(), "{level:?} {method:?}");
        fs::remove_dir_all(dir.path("out/in")).unwrap();
        fs::remove_file(dir.path("out/x.zip")).unwrap();
        let korean = pack("한글");
        fs::remove_file(dir.path("out/x.zip")).unwrap();
        let what = format!("{level:?} {method:?}");
        assert_has(&korean, "한글/읽어보기.txt", words.as_bytes(), &what);
        assert_has(&korean, "한글/하위/빈 파일.txt", b"", &what);
        (what, korean)
    };
    let mut archives = Vec::new();

    for level in [Level::Auto, Level::Fast, Level::Normal, Level::High, Level::Best] {
        needs_it(level, None);
    }
    // Another method may still be in the settings. Nothing is compressed here, so it does not matter.
    for method in [None, Some(Method::Deflate), Some(Method::Lzma)] {
        archives.push(does_without(Level::Store, method));
    }
    // Nobody has to wait for that until all folders have been looked through.
    assert!(matches!(make("there is no such folder", Level::Normal, None), Err(Error::Other(why)) if why.contains("7z.dll")));

    // With the codec, only what 7-Zip does better is left for it.
    dz_engine::codec::use_codec(dll()).unwrap();
    for level in [Level::Store, Level::Auto, Level::Fast, Level::Normal, Level::High] {
        archives.push(does_without(level, None));
    }
    needs_it(Level::Best, None);
    needs_it(Level::Normal, Some(Method::Lzma));

    // As soon as it is there, it is used, however often it could not be loaded before.
    fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("7z.dll"), &library).unwrap();
    archives.push(does_without(Level::Best, None));
    assert_eq!(archives.len(), 9);
    for (what, zip) in archives {
        let archive = open(&dir.write("korean.zip", zip)).unwrap();
        let read = |name: &str| {
            let item = archive.info.items.iter().find(|item| item.path.replace('\\', "/") == name).unwrap_or_else(|| panic!("{what}: {name}"));
            archive.read(item.index, 2 << 20).unwrap()
        };
        assert!(read("한글/읽어보기.txt") == words.as_bytes() && read("한글/하위/빈 파일.txt").is_empty(), "{what}");
    }
}
