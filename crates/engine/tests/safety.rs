//! Whatever happens around it, no file that somebody still needs gets lost.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::*;
use dz_engine::create::{create, modify, test, verify_and_hold, verify_created, CreateOptions, Created, Kind, Level, Modified};
use dz_engine::extract::{Conflict, ExtractOptions, Layout, Progress};
use dz_engine::identity::Protected;
use dz_engine::names::{distinct_archives, JUNK};
use dz_engine::{Archive, Error};

fn overwrite(destination: &Path, protected: Protected) -> ExtractOptions {
    ExtractOptions { layout: Layout::Flat, conflict: Conflict::Overwrite, protected, ..ExtractOptions::smart(destination) }
}

fn zip(path: PathBuf, sources: &[PathBuf]) -> Created {
    create(sources, &CreateOptions::new(path, Kind::Zip), &Arc::default()).unwrap()
}

#[test]
fn archives_that_are_still_needed_are_not_overwritten() {
    let dir = TempDir::new("protected");
    let zip = RawZip::default().file("album.zip", "inner").file("NEXT.zip", "new").file("same file.zip", "new").file("gone.zip", "new").file("a.txt", "new");
    let album = dir.write("album.zip", zip.build());
    let before = fs::read(&album).unwrap();
    let (next, gone) = (dir.write("next.zip", "next"), dir.write("gone.zip", "gone"));
    fs::hard_link(&next, dir.path("same file.zip")).unwrap();
    dir.write("a.txt", "old");
    let mut protected = Protected::default();
    // Written in another way than the archive writes it.
    protected.add(&dir.path("in").join("..").join("next.zip"));
    protected.add(&next);
    protected.add(&gone);
    // Somebody moves it to and fro.
    fs::rename(&gone, dir.path("moved.zip")).unwrap();

    let outcome = run(&open(&album).unwrap(), &overwrite(&dir.0, protected)).unwrap();
    assert!(outcome.is_complete() && outcome.files == 5, "{outcome:?}");
    assert_eq!(fs::read(&album).unwrap(), before);
    assert_eq!([read(&next), read(dir.path("same file.zip")), read(dir.path("moved.zip"))], ["next", "next", "gone"]);
    assert_eq!(read(dir.path("album (2).zip")), "inner");
    assert_eq!([read(dir.path("NEXT (2).zip")), read(dir.path("same file (2).zip")), read(dir.path("gone (2).zip"))], ["new", "new", "new"]);
    // Everything else is overwritten, just as it was asked for.
    assert!(read(dir.path("a.txt")) == "new" && !dir.path("a (2).txt").exists() && !gone.exists());
}

#[test]
fn every_item_is_found_where_it_was_put() {
    let dir = TempDir::new("placed");
    let zip = RawZip::default().file("page.txt", "A").file("page.txt", "B").file("PAGE.TXT", "C").link("lost.txt", "nowhere.txt").link("link.txt", "page.txt");
    let archive = open(&dir.write("x.zip", zip.build())).unwrap();
    dir.write("out/page.txt", "old");
    let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&dir.path("out")) };
    let outcome = run(&archive, &options).unwrap();
    let placed = |name: &str| -> Vec<Option<&PathBuf>> { archive.info.items.iter().filter(|i| i.path == name).map(|i| outcome.placed.get(&i.index)).collect() };
    let texts: Vec<String> = placed("page.txt").into_iter().chain(placed("PAGE.TXT")).map(|p| read(p.unwrap())).collect();
    assert_eq!(texts, ["A", "B", "C"]);
    assert_eq!((read(dir.path("out/page.txt")), dir.path("out").read_dir().unwrap().count()), ("old".into(), 5));
    // What did not come out is nowhere, and there is a reason for it.
    assert_eq!((placed("lost.txt"), outcome.skipped.len()), (vec![None], 1));
    assert!(placed("link.txt")[0].is_some_and(|p| p.is_file()));
}

#[test]
fn documents_in_a_junk_folder_are_not_junk() {
    let dir = TempDir::new("junk-documents");
    let extract = |name: &str, files: &[&str]| {
        let zip = files.iter().fold(RawZip::default(), |zip, file| zip.file(file, "x"));
        let options = ExtractOptions { without_junk: true, ..ExtractOptions::smart(&dir.0) };
        run(&open(&dir.write(name, zip.build())).unwrap(), &options).unwrap()
    };
    let harmless = extract("a.zip", &["a.txt", "Thumbs.db", "__MACOSX/._a.txt", "__MACOSX/sub/.DS_Store"]);
    assert!(harmless.is_complete() && harmless.files == 1, "{harmless:?}");
    let more = extract("b.zip", &["a.txt", "__MACOSX/sub/report.docx"]);
    assert!(more.left_out && !more.is_complete(), "{more:?}");
    // Not everything that is called like the files of a Mac comes from one.
    let work = extract("w.zip", &["a.txt", "._work.txt"]);
    assert!(work.left_out && work.files == 1 && !work.is_complete(), "{work:?}");
    for (name, start, expected) in [("mac", APPLE_DOUBLE, true), ("empty", b"", true), ("short", b"\0\x05", false)] {
        let source = dir.write(&format!("{name}/._a.txt"), start);
        dir.write(&format!("{name}/a.txt"), "a");
        for kind in [Kind::Zip, Kind::SevenZip] {
            let created = create(&[source.parent().unwrap().into()], &CreateOptions::new(dir.path(&format!("{name}-in.{}", kind.extension())), kind), &Arc::default()).unwrap();
            let options = ExtractOptions { without_junk: true, ..ExtractOptions::smart(&dir.path("out")) };
            let outcome = run(&open(&created.output).unwrap(), &options).unwrap();
            assert_eq!((outcome.files, outcome.is_complete()), (1, expected), "{name}: {outcome:?}");
        }
    }

    let pack = |name: &str, file: &str| {
        dir.write(&format!("{name}/a.txt"), "a");
        dir.write(&format!("{name}/{file}"), "x");
        let leave_out = JUNK.map(str::to_string).to_vec();
        create(&[dir.path(name)], &CreateOptions { leave_out, ..CreateOptions::new(dir.path(&format!("{name}.zip")), Kind::Zip) }, &Arc::default()).unwrap()
    };
    assert!(!pack("c", "Thumbs.db").left_out && !pack("d", "__MACOSX/._a.txt").left_out);
    assert!(pack("e", "__MACOSX/notes.txt").left_out && pack("f", "._draft/notes.txt").left_out);
}

/// Only what is in the archive goes, and only if it still is what went into it.
#[test]
fn originals_are_deleted_only_if_nothing_has_happened_to_them() {
    let dir = TempDir::new("originals");
    let prepare = |name: &str| {
        dir.write(&format!("{name}/a.txt"), "a");
        dir.write(&format!("{name}/sub/b.txt"), "b");
        dir.write(&format!("{name}/sub/empty.txt"), "");
        fs::create_dir_all(dir.path(&format!("{name}/nothing"))).unwrap();
        zip(dir.path(&format!("{name}.zip")), &[dir.path(name)])
    };
    let all = ["a.txt", "sub/b.txt", "sub/empty.txt"];

    let usual = prepare("usual");
    assert_eq!(verify_created(&usual, None, &Arc::default()).unwrap(), []);
    write_protect(&dir.path("usual/a.txt"));
    usual.originals.delete(true, None).unwrap();
    assert!(!dir.path("usual").exists() && usual.output.exists());
    // Once more does no harm.
    usual.originals.delete(true, None).unwrap();

    type Change<'a> = &'a dyn Fn(&Path);
    let changes: [(&str, Change); 5] = [
        ("added", &|root| fs::write(root.join("sub/new.txt"), "new").unwrap()),
        ("changed", &|root| fs::write(root.join("a.txt"), "another").unwrap()),
        ("folder", &|root| fs::create_dir(root.join("later")).unwrap()),
        ("filled", &|root| fs::write(root.join("sub/empty.txt"), "not empty").unwrap()),
        ("swapped", &|root| {
            // Length and time are the same, but it is another file.
            let time = root.join("a.txt").metadata().unwrap().modified().unwrap();
            fs::rename(root.join("a.txt"), root.with_extension("kept")).unwrap();
            fs::write(root.join("a.txt"), "z").unwrap();
            fs::File::options().write(true).open(root.join("a.txt")).unwrap().set_modified(time).unwrap();
        }),
    ];
    for (name, change) in changes {
        let created = prepare(name);
        change(&dir.path(name));
        let before = list_files(&dir.path(name));
        assert_eq!(created.originals.delete(true, None), Err(Error::Changed), "{name}");
        assert_eq!(list_files(&dir.path(name)), before, "{name}");
        assert!(all.iter().all(|file| before.contains(&file.to_string())), "{name}");
    }

    // Nobody misses what Windows leaves in every folder, but only as long as it is what was there before.
    let without_junk = |name: &str| {
        dir.write(&format!("{name}/a.txt"), "a");
        dir.write(&format!("{name}/sub/Thumbs.db"), "x");
        dir.write(&format!("{name}/._a.txt"), APPLE_DOUBLE);
        dir.write(&format!("{name}/__MACOSX/sub/._b.txt"), "x");
        let options = CreateOptions { leave_out: JUNK.map(str::to_string).to_vec(), ..CreateOptions::new(dir.path(&format!("{name}.zip")), Kind::Zip) };
        let created = create(&[dir.path(name)], &options, &Arc::default()).unwrap();
        assert!(!created.left_out && created.files == 1 && created.failures.is_empty(), "{name}: {created:?}");
        assert_eq!(verify_created(&created, None, &Arc::default()).unwrap(), []);
        created
    };
    let created = without_junk("junk");
    created.originals.delete(true, None).unwrap();
    assert!(!dir.path("junk").exists() && created.output.exists());
    // A name does not make junk out of a file that nobody has looked at.
    let later: [(&str, Change); 4] = [
        ("j1", &|root| fs::write(root.join("._work.txt"), "work").unwrap()),
        ("j2", &|root| fs::write(root.join("Thumbs.db"), "new").unwrap()),
        ("j3", &|root| fs::write(root.join("sub/Thumbs.db"), "changed").unwrap()),
        ("j4", &|root| fs::create_dir(root.join("._later")).unwrap()),
    ];
    for (name, change) in later {
        let created = without_junk(name);
        change(&dir.path(name));
        let before = list_files(&dir.path(name));
        for for_good in [true, false] {
            assert_eq!(created.originals.delete(for_good, None), Err(Error::Changed), "{name}");
        }
        assert_eq!(list_files(&dir.path(name)), before, "{name}");
    }
}

/// How the files begin that a Mac puts next to others.
const APPLE_DOUBLE: &[u8] = b"\0\x05\x16\x07\0\x02\0\0Mac OS X";

/// Nobody can say which file it is, so it is not deleted.
#[test]
fn a_folder_with_a_link_in_it_stays() {
    let dir = TempDir::new("originals-link");
    dir.write("in/a.txt", "a");
    let other = dir.write("other/precious.txt", "x");
    let created = zip(dir.path("x.zip"), &[dir.path("in")]);
    // The file has moved, and something else leads to it.
    fs::remove_file(dir.path("in/a.txt")).unwrap();
    junction(&dir.path("in").join("a.txt"), &dir.path("other"));
    for for_good in [true, false] {
        assert_eq!(created.originals.delete(for_good, None), Err(Error::Changed));
    }
    assert!(other.exists() && dir.path("in").exists());
}

/// The folder comes after the one that it is in.
#[test]
fn originals_can_be_chosen_in_any_order() {
    let dir = TempDir::new("originals-order");
    dir.write("in/sub/deep/a.txt", "a");
    dir.write("in/b.txt", "b");
    let created = zip(dir.path("x.zip"), &[dir.path("in/sub/deep"), dir.path("in/sub"), dir.path("in")]);
    created.originals.delete(true, None).unwrap();
    assert!(!dir.path("in").exists());
}

#[test]
fn what_could_not_be_read_is_not_deleted() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TempDir::new("originals-locked");
    let (locked, other) = (dir.write("in/a.txt", "a"), dir.write("in/b.txt", "b"));
    let hold = fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap();
    let created = zip(dir.path("x.zip"), &[dir.path("in")]);
    assert_eq!((created.files, created.failures.len()), (1, 1));
    drop(hold);
    assert_eq!(created.originals.delete(true, None), Err(Error::Changed));
    assert!(locked.exists() && other.exists());
}

/// Somebody else has written something with the same name in the meantime.
#[test]
fn a_new_archive_is_compared_with_what_was_put_into_it() {
    let dir = TempDir::new("verify-created");
    let sources = [dir.write("in/a.txt", "a"), dir.write("in/b.txt", "b")];
    let created = zip(dir.path("x.zip"), &sources);
    assert_eq!(verify_created(&created, None, &Arc::default()).unwrap(), []);
    let problems = |zip: RawZip| {
        fs::write(&created.output, zip.build()).unwrap();
        let mut paths: Vec<String> = verify_created(&created, None, &Arc::default()).unwrap().into_iter().map(|p| p.path).collect();
        paths.sort();
        paths
    };
    assert_eq!(problems(RawZip::default().file("a.txt", "a")), ["b.txt"]);
    assert_eq!(problems(RawZip::default().file("a.txt", "a").file("b.txt", "longer")), ["b.txt"]);
    assert_eq!(problems(RawZip::default().file("a.txt", "a").file("b.txt", "b").file("c.txt", "c")), ["c.txt"]);
}

#[test]
fn an_old_list_never_changes_an_archive() {
    let dir = TempDir::new("stale");
    let number = |archive: &Archive, name: &str| archive.info.items.iter().find(|i| i.path == name).unwrap().index;
    let names = |path: &Path| open(path).unwrap().info.items.iter().map(|i| i.path.clone()).collect::<Vec<_>>();
    let remove = |archive: Archive, number: u32| modify(archive, &[number].into(), &[], "", &[], &Arc::default());
    let two = |first: &str, second: &str| RawZip::default().file(first, first).file(second, second).build();

    // Two windows have the same archive open. One adds something, and then the other one deletes.
    let path = dir.write("docs.zip", two("a.txt", "b.txt"));
    let (one, other) = (open(&path).unwrap(), open(&path).unwrap());
    let (listed, a) = (other.info.clone(), number(&other, "a.txt"));
    assert_eq!(modify(one, &Default::default(), &[dir.write("in/c.txt", "c")], "", &[], &Arc::default()).unwrap(), Modified::default());
    let before = fs::read(&path).unwrap();
    assert_eq!(remove(other, a).err(), Some(Error::Changed));
    assert_eq!(Archive::reopen(&listed, None, &Arc::default()).err(), Some(Error::Changed));
    assert_eq!(fs::read(&path).unwrap(), before);
    // With the new list, it works.
    let now = open(&path).unwrap();
    let a = number(&now, "a.txt");
    assert_eq!((remove(now, a).unwrap(), names(&path)), (Modified::default(), vec!["b.txt".to_string(), "c.txt".into()]));

    // The same length and even the same time, but the items are the other way round.
    let (first, second) = (two("a.txt", "b.txt"), two("b.txt", "a.txt"));
    assert_eq!(first.len(), second.len());
    for replace in [true, false] {
        let path = dir.write(&format!("turned-{replace}.zip"), &first);
        let time = path.metadata().unwrap().modified().unwrap();
        let old = open(&path).unwrap();
        let listed = old.info.clone();
        let a = number(&old, "a.txt");
        // Written over the old one, or put in its place.
        drop(old);
        let new = if replace { dir.write("other.zip", &second) } else { dir.write(&format!("turned-{replace}.zip"), &second) };
        fs::File::options().write(true).open(&new).unwrap().set_modified(time).unwrap();
        if replace {
            fs::rename(&new, &path).unwrap();
        }
        let result = Archive::reopen(&listed, None, &Arc::default()).and_then(|archive| remove(archive, a));
        assert_eq!(result.err(), Some(Error::Changed), "{replace}");
        assert_eq!(fs::read(&path).unwrap(), second, "{replace}");
    }
}

#[test]
fn an_archive_that_ends_too_early_is_not_good() {
    let dir = TempDir::new("cut");
    dir.write("in/a.txt", "a");
    dir.write("in/b.txt", "b");
    bsdtar(&dir.path("in"), &["--format", "ustar", "-cf", "../whole.tar", "a.txt", "b.txt"]);
    let whole = fs::read(dir.path("whole.tar")).unwrap();
    assert_eq!(test(&open(&dir.path("whole.tar")).unwrap(), &Arc::default()).unwrap(), []);
    // The first file is complete. Of the second there is only half a header.
    let cut = open(&dir.write("cut.tar", &whole[..1024 + 256])).unwrap();
    let problems = test(&cut, &Arc::default()).unwrap();
    assert!(cut.info.damaged && problems.len() == 1 && !problems[0].reason.is_empty(), "{problems:?}");
    // What can be read still comes out.
    assert_eq!(run(&cut, &overwrite(&dir.path("out"), Protected::default())).unwrap().files, 1);

    // The last volume is not there.
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("data");
    for part in 1..=3 {
        fs::copy(data.join(format!("volumes.part0{part}.rar")), dir.path(&format!("v.part0{part}.rar"))).unwrap();
    }
    let problems = test(&open(&dir.path("v.part01.rar")).unwrap(), &Arc::default()).unwrap();
    assert!(problems.iter().any(|p| p.reason.contains("v.part04.rar")), "{problems:?}");
}

#[test]
fn long_names_get_a_number_that_fits() {
    let dir = TempDir::new("long");
    let units = |path: &Path| path.file_name().unwrap().to_string_lossy().encode_utf16().count();
    let source = [dir.write("in/a.bin", noise(300_000, 5))];
    let long = format!("{}.zip", "가".repeat(251));
    let first = zip(dir.path(&long), &source).output;
    let second = zip(dir.path(&long), &source).output;
    assert_eq!((units(&first), units(&second)), (255, 255));
    assert!(second.to_string_lossy().ends_with("가 (2).zip"), "{}", second.display());
    // The numbers of the volumes come behind that.
    for _ in 0..2 {
        let options = CreateOptions { volume_size: Some(100_000), ..CreateOptions::new(dir.path(&long), Kind::Zip) };
        let created = create(&source, &options, &Arc::default()).unwrap();
        assert!(created.volumes.len() > 2 && created.volumes.iter().all(|v| v.is_file() && units(v) <= 255), "{:?}", created.volumes);
        assert_eq!(verify_created(&created, None, &Arc::default()).unwrap(), []);
    }

    // Extracting the same names twice.
    let name = format!("{}.txt", "나".repeat(251));
    let archive = open(&dir.write("x.zip", RawZip::default().file(&name, "A").file(&name, "B").build())).unwrap();
    let outcome = run(&archive, &ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&dir.path("out")) }).unwrap();
    assert!(outcome.is_complete() && outcome.files == 2, "{outcome:?}");
    assert!(outcome.placed.values().all(|p| units(p) <= 255 && p.is_file()) && outcome.placed.len() == 2);

    // Another number would not make this one better.
    let since = std::time::Instant::now();
    let refused = create(&source, &CreateOptions::new(dir.path("what?.zip"), Kind::Zip), &Arc::default());
    assert!(refused.is_err() && since.elapsed().as_secs() < 5, "{refused:?}");
}

#[test]
fn astra_doc_replaced_zip() {
    let dir = TempDir::new("review-output");
    let src = dir.write("in/msg.txt", "ABC");
    let done = zip(dir.path("done.zip"), std::slice::from_ref(&src));
    let replacement = RawZip::default().file("msg.txt", "XYZ").build();
    let other = dir.write("other.zip", replacement);
    fs::rename(other, &done.output).unwrap();
    let check = verify_created(&done, None, &Arc::default());
    assert!(!matches!(check, Ok(ref issues) if issues.is_empty()));
}

#[test]
fn astra_doc_cancel_preserves_other_files() {
    use dz_engine::extract::{extract, Progress};
    use std::time::{Duration, Instant};

    let dir = TempDir::new("review-cancel");
    let zip = RawZip::default().file("a.txt", "A").file("b.txt", "B");
    let archive = open(&dir.write("album.zip", zip.build())).unwrap();
    let options = ExtractOptions::smart(&dir.path("out"));
    let added = dir.path("out/album/manual.txt");
    let progress = Arc::<Progress>::default();
    progress.control.set_paused(true);

    let (other, watch) = (added.clone(), progress.clone());
    let writer = std::thread::spawn(move || {
        let start = Instant::now();
        while !other.parent().unwrap().is_dir() && start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let wrote = fs::write(other, "new document");
        watch.control.cancel();
        wrote.unwrap();
    });
    let result = extract(&archive, &options, &progress);
    writer.join().unwrap();
    assert_eq!(result.unwrap_err(), Error::Cancelled);
    assert_eq!(fs::read_to_string(added).unwrap(), "new document");
}

/// The same files again, but as another archive, or another one with the same name and length.
#[test]
fn a_new_archive_stays_the_one_that_was_checked() {
    let dir = TempDir::new("verify-hold");
    let source = dir.write("in/msg.txt", "ABC");
    let create = |name: &str| zip(dir.path(name), std::slice::from_ref(&source));
    let copied = create("copied.zip");
    let copy = dir.path("copy.zip");
    fs::copy(&copied.output, &copy).unwrap();
    fs::rename(&copy, &copied.output).unwrap();
    assert_eq!(verify_created(&copied, None, &Arc::default()), Err(Error::Changed));

    let good = create("good.zip");
    let (problems, held) = verify_and_hold(&good, None, &Arc::default()).unwrap();
    assert_eq!(problems, []);
    dir.write("other.zip", "another");
    let replace = || fs::rename(dir.path("other.zip"), &good.output);
    assert!(replace().is_err() && fs::write(&good.output, "x").is_err() && fs::remove_file(&good.output).is_err());
    // Reading it is no problem.
    assert!(open(&good.output).is_ok());
    drop(held);
    replace().unwrap();

    // Another file that looks like the next volume, and one of the volumes with other contents.
    let long = dir.write("in/long.bin", noise(1000, 3));
    let options = CreateOptions { volume_size: Some(300), ..CreateOptions::new(dir.path("parts.zip"), Kind::Zip) };
    let parts = dz_engine::create::create(&[long], &options, &Arc::default()).unwrap();
    assert_eq!(verify_created(&parts, None, &Arc::default()).unwrap(), []);
    let next = dir.write(&format!("parts.zip.{:03}", parts.volumes.len() + 1), "a letter");
    assert!(!matches!(verify_created(&parts, None, &Arc::default()), Ok(problems) if problems.is_empty()));
    fs::remove_file(next).unwrap();
    let mut second = fs::read(&parts.volumes[1]).unwrap();
    second[150] ^= 1;
    fs::write(&parts.volumes[1], second).unwrap();
    assert!(!matches!(verify_created(&parts, None, &Arc::default()), Ok(problems) if problems.is_empty()));
}

/// Whatever 7-Zip does with a file, the checksum of what it has read is known in the end.
#[test]
fn every_kind_of_archive_can_be_compared_with_its_files() {
    let dir = TempDir::new("verify-kinds");
    dir.write("in/text.txt", "abcdefgh".repeat(40_000));
    dir.write("in/noise.bin", noise(3_000_000, 11));
    dir.write("in/empty.txt", "");
    dir.write("in/photo.jpg", noise(50_000, 7));
    // Programs go through a filter of their own.
    fs::copy(std::env::current_exe().unwrap(), dir.path("in/program.exe")).unwrap();
    let kinds: Vec<(Kind, Level, Option<&str>, Option<u64>)> = vec![
        (Kind::Zip, Level::Auto, None, None),
        (Kind::Zip, Level::Store, Some("secret"), None),
        (Kind::Zip, Level::Normal, Some("secret"), Some(1_000_000)),
        (Kind::SevenZip, Level::Fast, None, None),
        (Kind::SevenZip, Level::Normal, Some("secret"), Some(1_000_000)),
        (Kind::SevenZip, Level::Store, None, None),
    ];
    dz_engine::util::for_each_parallel(&kinds, 3, |(kind, level, password, volume_size)| {
        let name = format!("{level:?}-{}.{}", password.is_some(), kind.extension());
        let password = password.map(str::to_string);
        let options = CreateOptions { level: *level, password: password.clone(), volume_size: *volume_size, ..CreateOptions::new(dir.path(&name), *kind) };
        let created = create(&[dir.path("in")], &options, &Arc::default()).unwrap();
        assert_eq!(verify_created(&created, password.clone(), &Arc::default()), Ok(vec![]), "{name}");
        // Real volumes are known to belong together.
        let archive = Archive::open(&created.output, &dz_engine::OpenOptions { password, ..Default::default() }).unwrap();
        assert!(!archive.info.volumes_unsure && archive.info.volumes.len() == created.volumes.len(), "{name}");
    });
}

#[test]
fn names_like_volumes_do_not_make_an_archive() {
    let dir = TempDir::new("foreign-volumes");
    let one = |name: &str, text: &str| RawZip::default().file(name, text).build();
    dir.write("clip.zip.001", one("a.txt", "a"));
    let third = dir.write("clip.zip.003", one("c.txt", "c"));
    assert_eq!(open(&third).err(), Some(Error::MissingVolume("clip.zip.002".into())));
    assert_eq!(distinct_archives(&[third.clone(), dir.path("clip.zip.001")]), [third, dir.path("clip.zip.001")]);
    assert_eq!(open(&dir.path("clip.zip.001")).unwrap().info.items[0].path, "a.txt");

    // A complete archive with something else behind it, whatever that is.
    for (name, rest) in [("film", b"a letter to somebody".to_vec()), ("two", one("b.txt", "b")), ("zero", vec![0; 700])] {
        let first = dir.write(&format!("{name}.zip.001"), one("a.txt", "a"));
        dir.write(&format!("{name}.zip.002"), rest);
        assert!(open(&first).map_or(true, |archive| archive.info.volumes_unsure), "{name}");
    }
    // Cut into pieces, all of them belong to it. A 7z file and a TAR file say where they end as well.
    dir.write("in/a.bin", noise(5000, 1));
    bsdtar(&dir.path("in"), &["--format", "ustar", "-cf", "../a.tar", "a.bin"]);
    bsdtar(&dir.path("in"), &["--format", "ustar", "-czf", "../b.tar.gz", "a.bin"]);
    let sources = [dir.path("in")];
    create(&sources, &CreateOptions::new(dir.path("c.7z"), Kind::SevenZip), &Arc::default()).unwrap();
    zip(dir.path("d.zip"), &sources);
    for name in ["a.tar", "b.tar.gz", "c.7z", "d.zip"] {
        let whole = fs::read(dir.path(name)).unwrap();
        for (number, part) in whole.chunks(whole.len().div_ceil(3)).enumerate() {
            dir.write(&format!("{name}.{:03}", number + 1), part);
        }
        for number in 1..=3 {
            let archive = open(&dir.path(&format!("{name}.{number:03}"))).unwrap();
            assert_eq!((archive.info.volumes.len(), archive.info.volumes_unsure), (3, false), "{name}");
        }
        dir.write(&format!("{name}.004"), "a letter");
        assert!(open(&dir.path(&format!("{name}.001"))).map_or(true, |archive| archive.info.volumes_unsure), "{name}");
    }

    // A new archive does not take a name that would make another file its last volume.
    let letter = dir.write("video.zip.003", "a letter");
    let options = CreateOptions { volume_size: Some(110), level: Level::Store, ..CreateOptions::new(dir.path("video.zip"), Kind::Zip) };
    let created = create(&[dir.write("in/msg.txt", "x".repeat(17))], &options, &Arc::default()).unwrap();
    assert_eq!(created.volumes, [dir.path("video (2).zip.001"), dir.path("video (2).zip.002")]);
    assert_eq!((verify_created(&created, None, &Arc::default()).unwrap(), read(letter)), (vec![], "a letter".into()));
}

#[test]
fn files_without_a_name_are_not_forgotten() {
    let dir = TempDir::new("nameless");
    let tar = [tar_entry("./", b'5', "", b""), tar_entry("a.txt", b'0', "", b"ab"), tar_entry(".", b'0', "", b"lost"), vec![0; 1024]].concat();
    let zip = RawZip::default().file("a.txt", "ab").file(".", "lost").build();
    for (name, data) in [("x.tar", tar), ("x.zip", zip)] {
        let archive = open(&dir.write(name, data)).unwrap();
        let outcome = run(&archive, &ExtractOptions::smart(&dir.path("out"))).unwrap();
        assert_eq!((outcome.files, outcome.skipped.len(), outcome.is_complete()), (1, 1, false), "{name}: {outcome:?}");
        // Every file is somewhere, or there is a reason.
        assert_eq!(archive.info.items.iter().filter(|i| !i.is_dir).count(), outcome.placed.len() + outcome.skipped.len(), "{name}");
    }
    // The folder that everything is in needs no name.
    let whole = [tar_entry("./", b'5', "", b""), tar_entry("./a.txt", b'0', "", b"ab"), vec![0; 1024]].concat();
    assert!(smart(&dir.write("whole.tar", whole)).unwrap().is_complete());
}

#[test]
fn a_new_file_only_replaces_the_one_that_was_meant() {
    let dir = TempDir::new("replace-one");
    let added = dir.write("in/a.txt", "new");
    let edit = |name: &str, zip: RawZip| {
        let path = dir.write(name, zip.build());
        let before = fs::read(&path).unwrap();
        let result = modify(open(&path).unwrap(), &Default::default(), std::slice::from_ref(&added), "", &[], &Arc::default());
        if result.is_err() {
            assert_eq!(fs::read(&path).unwrap(), before, "{name}");
        }
        let archive = open(&path).unwrap();
        let mut items: Vec<(String, String)> =
            archive.info.items.iter().map(|i| (i.path.clone(), if i.is_dir { String::new() } else { String::from_utf8(archive.read(i.index, 100).unwrap()).unwrap() })).collect();
        items.sort();
        (result, items)
    };
    let list = |items: &[(&str, &str)]| items.iter().map(|(name, text)| (name.to_string(), text.to_string())).collect::<Vec<_>>();
    let usual = RawZip::default().file("b.txt", "b").file("a.txt", "old");
    assert_eq!(edit("usual.zip", usual), (Ok(Modified::default()), list(&[("a.txt", "new"), ("b.txt", "b")])));
    let other_case = RawZip::default().file("A.TXT", "old");
    assert_eq!(edit("case.zip", other_case), (Ok(Modified::default()), list(&[("a.txt", "new")])));
    // The other one only looks the same to Windows.
    let similar = RawZip::default().file("A.txt", "upper").file("a.txt", "lower");
    assert_eq!(edit("similar.zip", similar), (Ok(Modified::default()), list(&[("A.txt", "upper"), ("a.txt", "new")])));

    let twice = RawZip::default().file("a.txt", "one").file("a.txt", "two");
    let (result, items) = edit("twice.zip", twice);
    assert!(matches!(result, Err(Error::Other(why)) if why.contains("여럿")));
    assert_eq!(items, list(&[("a.txt", "one"), ("a.txt", "two")]));
    let neither = RawZip::default().file("A.txt", "one").file("A.TXT", "two");
    assert!(edit("neither.zip", neither).0.is_err());
    // A file in the place of a folder would hide everything in it.
    let folder = RawZip::default().file("a.txt/inside.txt", "x");
    assert!(edit("folder.zip", folder).0.is_err());
}

#[test]
fn an_archive_does_not_get_into_itself() {
    let dir = TempDir::new("itself");
    let archive = dir.write("In/Docs.zip", RawZip::default().file("a.txt", "a").build());
    dir.write("In/b.txt", "b");
    fs::hard_link(&archive, dir.path("In/second name.zip")).unwrap();
    // Written with other letters, and by way of another folder.
    let path = dir.path("in").join("..").join("IN").join("docs.ZIP");
    modify(open(&path).unwrap(), &Default::default(), &[dir.path("In")], "", &[], &Arc::default()).unwrap();
    let mut names: Vec<_> = open(&archive).unwrap().info.items.iter().map(|i| i.path.clone()).collect();
    names.sort();
    assert_eq!(names, ["In", "In/b.txt", "a.txt"]);
}

/// What came out first can be changed long before the last file is there.
#[test]
fn an_archive_is_only_deleted_if_its_files_are_still_there() {
    let dir = TempDir::new("hold");
    let zip = RawZip::default().file("000.txt", "original").file("001.txt", "original").link("link.txt", "000.txt");
    let archive = open(&dir.write("x.zip", zip.build())).unwrap();
    type Change<'a> = &'a dyn Fn(&Path);
    let changes: [(&str, Change, bool); 5] = [
        ("nothing", &|_| (), true),
        ("replaced", &|out| {
            fs::write(out.join("other"), "distinct").unwrap();
            fs::rename(out.join("other"), out.join("000.txt")).unwrap();
        }, false),
        ("written", &|out| fs::write(out.join("001.txt"), "distinct").unwrap(), false),
        ("gone", &|out| fs::remove_file(out.join("001.txt")).unwrap(), false),
        ("link", &|out| fs::write(out.join("link.txt"), "distinct").unwrap(), false),
    ];
    for layout in [Layout::Flat, Layout::Folder] {
        for (name, change, expected) in &changes {
            let options = ExtractOptions { layout, ..ExtractOptions::smart(&dir.path(&format!("{name}-{layout:?}"))) };
            let outcome = run(&archive, &options).unwrap();
            assert!(outcome.is_complete() && outcome.files == 3, "{outcome:?}");
            let out = outcome.output.clone();
            change(&out);
            let held = outcome.hold();
            assert_eq!(held.is_ok(), *expected, "{name}: {held:?}");
            match held {
                Ok(held) => {
                    let blocked = [fs::remove_file(out.join("000.txt")), fs::write(out.join("001.txt"), "x"), fs::rename(out.join("link.txt"), out.join("y"))];
                    assert!(blocked.iter().all(|result| result.is_err()));
                    drop(held);
                    fs::remove_file(out.join("000.txt")).unwrap();
                }
                Err(problems) => assert!(problems.len() == 1 && !problems[0].reason.is_empty(), "{problems:?}"),
            }
        }
    }
}

#[test]
fn links_find_the_file_with_exactly_their_name() {
    let dir = TempDir::new("links-case");
    let files = [("A.txt", "UPPER"), ("a.txt", "lower")];
    let extract = |name: &str, zip: RawZip| run(&open(&dir.write(name, zip.build())).unwrap(), &ExtractOptions::smart(&dir.path("out"))).unwrap();
    for (round, order) in [[0, 1], [1, 0]].into_iter().enumerate() {
        let zip = order.iter().fold(RawZip::default(), |zip, i| zip.file(files[*i].0, files[*i].1));
        let outcome = extract(&format!("{round}.zip"), zip.link("upper.txt", "A.txt").link("lower.txt", "a.txt"));
        assert!(outcome.is_complete() && outcome.files == 4, "{outcome:?}");
        assert_eq!((read(outcome.output.join("upper.txt")), read(outcome.output.join("lower.txt"))), ("UPPER".into(), "lower".into()));
    }
    // Windows would find it, and there is only one.
    let one = extract("one.zip", RawZip::default().file("Read.txt", "x").file("b.txt", "b").link("link.txt", "READ.TXT"));
    assert_eq!((one.is_complete(), read(one.output.join("link.txt"))), (true, "x".into()));
    // Nobody knows which one was meant.
    let several = extract("several.zip", RawZip::default().file("A.txt", "1").file("a.txt", "2").link("x/link.txt", "../a.TXT"));
    assert_eq!((several.files, several.skipped.len(), several.is_complete()), (2, 1, false), "{several:?}");
    let same = extract("same.zip", RawZip::default().file("a.txt", "1").file("a.txt", "2").link("link.txt", "a.txt"));
    assert_eq!((same.files, same.unsure.len(), same.is_complete()), (3, 1, false), "{same:?}");
    assert_eq!(read(same.output.join("link.txt")), "1");
}

#[test]
fn a_file_with_the_name_of_the_folder_stays_in_it() {
    let dir = TempDir::new("same-name");
    let mut round = 0;
    for names in [["album", "album/1.txt"], ["album/1.txt", "album"], ["ALBUM", "album/1.txt"]] {
        for unwrap_single in [false, true] {
            round += 1;
            let zip = names.iter().fold(RawZip::default(), |zip, name| zip.file(name, name));
            let archive = open(&dir.write(&format!("{round}/album.zip"), zip.build())).unwrap();
            let outcome = run(&archive, &ExtractOptions { unwrap_single, ..ExtractOptions::smart(&dir.path(&round.to_string())) }).unwrap();
            assert!(outcome.is_complete() && outcome.files == 2, "{outcome:?}");
            assert!(outcome.placed.values().all(|path| path.starts_with(&outcome.output) && path.is_file()), "{outcome:?}");
            assert_eq!(fs::read_dir(dir.path(&round.to_string())).unwrap().count(), 2, "{outcome:?}");
        }
    }
}

/// The archive is fine. It is the place that is not.
#[test]
fn files_that_cannot_be_written_do_not_make_an_archive_bad() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TempDir::new("not-written");
    // One that is read-only does not leave anything behind either.
    for external in [0, 1] {
        let zip = RawZip::default().add(RawEntry { external, ..RawEntry::new(b"a.txt", b"new") });
        let archive = open(&dir.write(&format!("{external}.zip"), zip.build())).unwrap();
        let locked = dir.write("out/a.txt", "old");
        let hold = fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap();
        let progress = Arc::<Progress>::default();
        let error = dz_engine::extract::extract(&archive, &overwrite(&dir.path("out"), Protected::default()), &progress).unwrap_err();
        assert!(matches!(&error, Error::Other(why) if why.contains("a.txt")), "{error:?}");
        drop(hold);
        assert_eq!((read(locked), dir.path("out").read_dir().unwrap().count()), ("old".into(), 1));
        assert_eq!(*progress.left.lock().unwrap(), []);
    }
}

/// Overwriting cannot be taken back, but nobody has to wonder where a file comes from.
#[test]
fn what_stays_after_cancelling_is_told() {
    let dir = TempDir::new("left");
    let old = dir.write("out/a.txt", "old");
    let data = noise(2 << 20, 9);
    let zip = RawZip::default().file("a.txt", "new").file("b.txt", "new").add(RawEntry::new(b"broken.bin", &data));
    let archive = open(&dir.write("x.zip", zip.build())).unwrap();
    let progress = Arc::<Progress>::default();
    let watch = progress.clone();
    // Cancels once the first file is in its place.
    let watcher = std::thread::spawn({
        let old = old.clone();
        move || {
            // It may never get there, and that has to end as well.
            let since = std::time::Instant::now();
            while fs::read(&old).is_ok_and(|text| text == b"old") && since.elapsed().as_secs() < 20 {
                std::hint::spin_loop();
            }
            watch.control.cancel();
        }
    });
    let result = dz_engine::extract::extract(&archive, &overwrite(&dir.path("out"), Protected::default()), &progress);
    watcher.join().unwrap();
    // It may have been too late for that.
    if let Err(error) = result {
        assert_eq!(error, Error::Cancelled);
        let left = std::mem::take(&mut *progress.left.lock().unwrap());
        assert_eq!((left.len(), Path::new(&left[0].path)), (1, old.as_path()), "{left:?}");
        assert_eq!((read(&old), dir.path("out").read_dir().unwrap().count()), ("new".into(), 1));
    }
}
