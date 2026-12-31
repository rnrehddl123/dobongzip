//! How much is written to the disk. Everything that is written twice takes time, and wears out the drive. This file is a program
//! of its own with a single test in it, because Windows only counts for a whole program.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use common::{gzip, list_files, noise, open, run, tar_entry, TempDir};
use dz_engine::create::{create, test, CreateOptions, Kind, Level};
use dz_engine::extract::{ExtractOptions, Layout};
use dz_engine::{Archive, OpenOptions};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};

include!("common/codec.rs");

/// For whatever is not a file of somebody, such as what the test itself says.
const LITTLE: u64 = 64 << 10;

/// What this program has written to files so far, whether or not Windows has put it on the disk already.
fn written() -> u64 {
    let mut counters = IO_COUNTERS::default();
    unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut counters) }.unwrap();
    counters.WriteTransferCount
}

/// What comes out of it, and how much was written meanwhile.
fn count<T>(work: impl FnOnce() -> T) -> (T, u64) {
    let before = written();
    let result = work();
    (result, written() - before)
}

fn size_below(folder: &Path) -> u64 {
    list_files(folder).iter().map(|file| fs::metadata(folder.join(file)).unwrap().len()).sum()
}

/// Everything once, and hardly anything besides. Less than everything would mean that nobody has counted it.
fn assert_once(what: &str, written: u64, size: u64) {
    assert!((size..=size + size / 10 + LITTLE).contains(&written), "{what}: {written} bytes were written for {size}");
}

fn assert_nothing(what: &str, written: u64) {
    assert!(written <= LITTLE, "{what}: {written} bytes were written for nothing");
}

#[test]
fn nothing_is_written_twice() {
    let dir = TempDir::new("writes");
    let extract = |archive: &Archive| {
        let out = dir.path("out");
        let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&out) };
        let (outcome, written) = count(|| run(archive, &options).unwrap());
        assert!(outcome.is_complete());
        let size = size_below(&out);
        fs::remove_dir_all(&out).unwrap();
        (size, written)
    };

    // One that cannot get any smaller, one that can, and many small ones.
    let text = |lines: usize| (0..lines).map(|n| format!("{n}: 도봉산 {}\r\n", n * n % 977)).collect::<String>();
    dir.write("in/film.mp4", noise(12 << 20, 1));
    dir.write("in/log.txt", text(400_000));
    (0..200).for_each(|n| drop(dir.write(&format!("in/small/{n}.txt"), text(50 + n))));
    let size = size_below(&dir.path("in"));
    // 7z.dll is put on the disk when it is needed for the first time, and that does not count.
    let first = CreateOptions { level: Level::Fast, ..CreateOptions::new(dir.path("first.7z"), Kind::SevenZip) };
    create(&[dir.path("in/small")], &first, &Arc::default()).unwrap();

    // The codec has ways of its own, and it stays once it is there.
    for with_codec in [false, true] {
        if with_codec {
            dz_engine::codec::use_codec(dll()).unwrap();
        }
        assert_eq!(dz_engine::codec::is_loaded(), with_codec);
        for (kind, password) in [(Kind::Zip, None), (Kind::Zip, Some("secret")), (Kind::SevenZip, None), (Kind::SevenZip, Some("secret"))] {
            // How many processors there are also decides who writes a ZIP file, and everybody has to do it only once. A computer that tests
            // this on its own may only have a few of them, and the one that it was written on has many.
            let threads: &[Option<u32>] = if kind == Kind::Zip { &[None, Some(1), Some(2), Some(4)] } else { &[None] };
            for threads in threads {
                let what = |step: &str| format!("{step} {kind:?}, password {password:?}, codec {with_codec}, threads {threads:?}");
                let password = password.map(str::to_string);
                // 7-Zip takes seconds for more than that, and writes in the same way.
                let level = if kind == Kind::SevenZip { Level::Fast } else { Level::Auto };
                let options = CreateOptions { level, threads: *threads, password: password.clone(), ..CreateOptions::new(dir.path(&format!("a.{}", kind.extension())), kind) };
                let (created, written) = count(|| create(&[dir.path("in")], &options, &Arc::default()).unwrap());
                assert!(created.failures.is_empty());
                assert_once(&what("compressing"), written, fs::metadata(&created.output).unwrap().len());
                if threads.is_some() {
                    // Reading it is the same for all of them.
                    fs::remove_file(&created.output).unwrap();
                    continue;
                }

                let (archive, written) = count(|| Archive::open(&created.output, &OpenOptions { password, ..Default::default() }).unwrap());
                assert_nothing(&what("opening"), written);
                let (problems, written) = count(|| test(&archive, &Arc::default()).unwrap());
                assert!(problems.is_empty());
                assert_nothing(&what("testing"), written);

                let (extracted, written) = extract(&archive);
                assert_eq!(extracted, size);
                assert_once(&what("extracting"), written, extracted);
                drop(archive);
                fs::remove_file(&created.output).unwrap();
            }
        }
    }

    // The tar in it has to be unpacked before anybody can see what is in there. This much always stays in memory, however little
    // of that is free.
    let film = noise(24 << 20, 2);
    let path = dir.write("b.tar.gz", gzip(&[tar_entry("film.mp4", b'0', "", &film), vec![0; 1024]].concat()));
    let (archive, written) = count(|| open(&path).unwrap());
    assert!(archive.info.has_unpacked_inner());
    assert_nothing("opening tar.gz", written);
    let (extracted, written) = extract(&archive);
    assert_eq!(extracted, film.len() as u64);
    assert_once("extracting tar.gz", written, extracted);
    drop(archive);

    // Whoever only wants to have the files does not need the tar at all.
    let (archive, written) = count(|| Archive::open(&path, &OpenOptions { streaming: true, ..Default::default() }).unwrap());
    assert!(!archive.info.has_unpacked_inner());
    assert_nothing("opening tar.gz once", written);
    let (problems, written) = count(|| test(&archive, &Arc::default()).unwrap());
    assert!(problems.is_empty());
    assert_nothing("testing tar.gz once", written);
    let (extracted, written) = extract(&archive);
    assert_eq!(extracted, film.len() as u64);
    assert_once("extracting tar.gz once", written, extracted);
}
