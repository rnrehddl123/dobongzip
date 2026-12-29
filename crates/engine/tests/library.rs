//! What can be done without 7z.dll. This is a program of its own, because the library is chosen once for all tests in it.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use common::{bsdtar, read, TempDir};
use dz_engine::create::{create, CreateOptions, Kind, Level, Method};
use dz_engine::Error;

include!("common/codec.rs");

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
    dir.write("in/읽어보기.txt", &words);
    dir.write("in/sub/empty.txt", "");
    let make = |from: &str, level, method| create(&[dir.path(from)], &CreateOptions { level, method, ..CreateOptions::new(dir.path("x.zip"), Kind::Zip) }, &Arc::default());
    // Whoever needs it is told that it is not there, before anything is written.
    let needs_it = |level, method| {
        let refused = make("in", level, method);
        assert!(matches!(&refused, Err(Error::Other(why)) if why.contains("7z.dll")), "{level:?} {method:?}: {refused:?}");
        assert_eq!(dir.files(), ["in/sub/empty.txt", "in/읽어보기.txt"]);
    };
    let does_without = |level, method| {
        let created = make("in", level, method).unwrap();
        assert_eq!((created.files, created.failures.len()), (2, 0), "{level:?} {method:?}");
        assert_eq!(fs::metadata(dir.path("x.zip")).unwrap().len() < words.len() as u64, level != Level::Store, "{level:?} {method:?}");
        fs::create_dir(dir.path("out")).unwrap();
        bsdtar(&dir.0, &["-xf", "x.zip", "-C", "out"]);
        assert!(read(dir.path("out/in/읽어보기.txt")) == words && read(dir.path("out/in/sub/empty.txt")).is_empty(), "{level:?} {method:?}");
        fs::remove_dir_all(dir.path("out")).unwrap();
        fs::remove_file(dir.path("x.zip")).unwrap();
    };

    for level in [Level::Auto, Level::Fast, Level::Normal, Level::High, Level::Best] {
        needs_it(level, None);
    }
    // Another method may still be in the settings. Nothing is compressed here, so it does not matter.
    for method in [None, Some(Method::Deflate), Some(Method::Lzma)] {
        does_without(Level::Store, method);
    }
    // Nobody has to wait for that until all folders have been looked through.
    assert!(matches!(make("there is no such folder", Level::Normal, None), Err(Error::Other(why)) if why.contains("7z.dll")));

    // With the codec, only what 7-Zip does better is left for it.
    dz_engine::codec::use_codec(dll()).unwrap();
    for level in [Level::Store, Level::Auto, Level::Fast, Level::Normal, Level::High] {
        does_without(level, None);
    }
    needs_it(Level::Best, None);
    needs_it(Level::Normal, Some(Method::Lzma));

    // As soon as it is there, it is used, however often it could not be loaded before.
    fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("7z.dll"), &library).unwrap();
    does_without(Level::Best, None);
}
