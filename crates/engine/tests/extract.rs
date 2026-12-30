mod common;

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use common::*;
use dz_engine::create::{create, free_name_in, modify, password_problem, test, verify, CreateOptions, Kind, Level, Method, Modified, PasswordProblem};
use dz_engine::util::for_each_parallel;
use dz_engine::extract::{check_conflicts, extract, find_conflicts, preview_output, Conflict, ExtractOptions, Layout, Marks, Progress, Selection};
use dz_engine::identity::Protected;
use dz_engine::recycle::{delete_permanently, recycle};
use dz_engine::{Archive, Control, Error, OpenOptions};

fn flat(destination: &Path, conflict: Conflict) -> ExtractOptions {
    ExtractOptions { layout: Layout::Flat, conflict, ..ExtractOptions::smart(destination) }
}

#[test]
fn smart_folder_rules() {
    // name, entries, folder exists already, expected output, expected file inside
    let cases: &[(&str, &[&str], bool, &str, &str)] = &[
        ("사진", &["사진/payload.txt"], false, "사진", "payload.txt"),
        ("자료", &["자료/payload.txt"], true, "자료 (2)", "payload.txt"),
        ("다른폴더", &["another/payload.txt"], false, "다른폴더", "another/payload.txt"),
        ("여러항목", &["여러항목/payload.txt", "extra.txt"], false, "여러항목", "여러항목/payload.txt"),
        ("Repeated", &["repeated/Repeated/payload.txt"], false, "repeated", "Repeated/payload.txt"),
        ("하나", &["읽어보기.txt"], false, "하나", "읽어보기.txt"),
        ("영상", &["영상.mp4"], false, "영상.mp4", ""),
        ("v1.2", &["v1.2/a.txt"], false, "v1.2", "a.txt"),
    ];
    let dir = TempDir::new("layout");
    for (name, entries, collision, expected, inside) in cases {
        let archive = dir.path(&format!("{name}.zip"));
        let zip = entries.iter().fold(RawZip::default(), |z, e| z.file(e, &format!("data of {e}")));
        fs::write(&archive, zip.build()).unwrap();
        if *collision {
            dir.write(&format!("{name}/keep.txt"), "keep");
        }
        let preview = preview_output(&open(&archive).unwrap().info, &ExtractOptions::smart(&dir.0));
        let outcome = smart(&archive).unwrap();
        assert!(outcome.is_complete(), "{name}: {outcome:?}");
        assert_eq!(outcome.output, dir.path(expected), "{name}");
        assert_eq!(preview, outcome.output, "{name}: preview");
        let file = if inside.is_empty() { outcome.output.clone() } else { outcome.output.join(inside) };
        assert_eq!(read(file), format!("data of {}", entries[0]), "{name}");
        if *collision {
            assert_eq!(read(dir.path(&format!("{name}/keep.txt"))), "keep");
            assert_eq!(list_files(&dir.path(name)), ["keep.txt"]);
        }
    }
}

#[test]
fn unwrap_single_uses_the_only_folder_as_is() {
    let dir = TempDir::new("unwrap");
    let archive = dir.write("다운로드123.zip", RawZip::default().file("앨범/1.txt", "1").file("앨범/2.txt", "2").build());
    let options = ExtractOptions { unwrap_single: true, ..ExtractOptions::smart(&dir.0) };
    let outcome = run(&open(&archive).unwrap(), &options).unwrap();
    assert_eq!(outcome.output, dir.path("앨범"));
    assert_eq!(list_files(&outcome.output), ["1.txt", "2.txt"]);
}

#[test]
fn unknown_items_are_refused() {
    let dir = TempDir::new("unknown");
    fs::write(dir.path("a.zip"), RawZip::default().file("a.txt", "text").build()).unwrap();
    let archive = open(&dir.path("a.zip")).unwrap();
    assert_eq!(archive.read(0, 1 << 20).unwrap(), b"text");
    assert_eq!(archive.read(9999, 1 << 20).unwrap_err(), Error::Corrupt);
}

#[test]
fn a_folder_for_every_archive() {
    let dir = TempDir::new("folder");
    let archive = open(&dir.write("앨범.zip", RawZip::default().file("앨범/1.txt", "1").build())).unwrap();
    let options = ExtractOptions { layout: Layout::Folder, ..ExtractOptions::smart(&dir.0) };
    for name in ["앨범", "앨범 (2)"] {
        assert_eq!(preview_output(&archive.info, &options), dir.path(name));
        assert_eq!(find_conflicts(&archive.info, &options), [] as [std::path::PathBuf; 0]);
        assert_eq!(run(&archive, &options).unwrap().output, dir.path(name));
        assert_eq!(list_files(&dir.path(name)), ["앨범/1.txt"]);
    }
}

#[test]
fn junk_stays_in_the_archive() {
    let dir = TempDir::new("junk");
    let zip = RawZip::default().file("사진/1.jpg", "1").file("사진/.DS_Store", "x").file("사진/Thumbs.db", "x");
    let archive = open(&dir.write("mac.zip", zip.file("__MACOSX/사진/._1.jpg", "x").build())).unwrap();
    let options = ExtractOptions { without_junk: true, unwrap_single: true, ..ExtractOptions::smart(&dir.0) };
    let outcome = run(&archive, &options).unwrap();
    // Without the folder of the Mac there is only one, and nothing is missing.
    assert_eq!(outcome.output, dir.path("사진"));
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(list_files(&outcome.output), ["1.jpg"]);
    assert_eq!(list_files(&smart(&dir.path("mac.zip")).unwrap().output).len(), 4);
    // Asking for nothing else is a clear wish.
    let indices = archive.info.items.iter().filter(|i| i.path.ends_with("Thumbs.db")).map(|i| i.index).collect();
    let picked = ExtractOptions { selection: Some(Selection { indices, base: "사진".into() }), ..flat(&dir.path("out"), Conflict::KeepBoth) };
    run(&archive, &ExtractOptions { without_junk: true, ..picked }).unwrap();
    assert_eq!(list_files(&dir.path("out")), ["Thumbs.db"]);
}

#[test]
fn hostile_paths_stay_inside() {
    let dir = TempDir::new("hostile");
    let zip = RawZip::default()
        .file("../../escape.txt", "a")
        .file("/abs.txt", "b")
        .file("C:\\Windows\\Temp\\dz-evil.txt", "c")
        .file("ok/../../up.txt", "d")
        .file("con.txt", "e")
        .file("trail. ", "f")
        .file("ads.txt:hidden", "g")
        .file("a?b*c.txt", "h");
    let archive = dir.write("sub/x.zip", zip.build());
    let outcome = smart(&archive).unwrap();
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(outcome.output, dir.path("sub/x"));
    let mut expected = vec![
        "C_/Windows/Temp/dz-evil.txt",
        "_con.txt",
        "a_b_c.txt",
        "abs.txt",
        "ads.txt_hidden",
        "escape.txt",
        "ok/up.txt",
        "trail__",
    ];
    expected.sort();
    assert_eq!(list_files(&outcome.output), expected);
    // Nothing appeared next to or above the output folder.
    assert_eq!(dir.files().len(), expected.len() + 1);
    assert!(!Path::new("C:\\Windows\\Temp\\dz-evil.txt").exists());
}

#[test]
fn equal_names_are_kept_apart() {
    let dir = TempDir::new("dup");
    let archive = dir.write("d.zip", RawZip::default().file("a.txt", "1").file("A.TXT", "2").file("a.txt", "3").build());
    let outcome = smart(&archive).unwrap();
    assert!(outcome.is_complete());
    assert_eq!(list_files(&outcome.output), ["A (2).TXT", "a (3).txt", "a.txt"]);
    assert_eq!(read(outcome.output.join("a.txt")), "1");
    assert_eq!(read(outcome.output.join("a (3).txt")), "3");
    // Two files need a folder, even if Windows sees one name.
    let archive = dir.write("b.zip", RawZip::default().file("b.txt", "1").file("B.TXT", "2").build());
    let outcome = smart(&archive).unwrap();
    assert_eq!(outcome.output, dir.path("b"));
    assert_eq!(list_files(&outcome.output), ["B (2).TXT", "b.txt"]);
}

#[test]
fn a_panic_on_our_side_only_ends_the_job() {
    let dir = TempDir::new("panic");
    let archive = open(&dir.write("a.zip", RawZip::default().file("a.txt", "text").build())).unwrap();
    let result = archive.read_each(&[0], 1 << 20, Arc::default(), |_, _| panic!("on purpose"));
    assert!(matches!(result, Err(Error::Other(_))), "{result:?}");
    assert_eq!(archive.read(0, 1 << 20).unwrap(), b"text");
}

#[test]
fn conflicts_with_existing_files() {
    let dir = TempDir::new("conflict");
    let archive = dir.write("in/c.zip", RawZip::default().file("a.txt", "new").file("b/c.txt", "new").file("d.txt", "new").build());
    for (policy, expected_a, extra) in [
        (Conflict::KeepBoth, "old", vec!["a (2).txt", "b/c (2).txt"]),
        (Conflict::Overwrite, "new", vec![]),
        (Conflict::Skip, "old", vec![]),
    ] {
        let out = dir.path(&format!("{policy:?}"));
        fs::create_dir_all(out.join("b")).unwrap();
        fs::write(out.join("a.txt"), "old").unwrap();
        fs::write(out.join("b/c.txt"), "old").unwrap();
        let options = flat(&out, policy);
        let archive = open(&archive).unwrap();
        assert_eq!(find_conflicts(&archive.info, &options), [out.join("a.txt"), out.join("b").join("c.txt")]);
        let outcome = run(&archive, &options).unwrap();
        assert_eq!(read(out.join("a.txt")), expected_a, "{policy:?}");
        assert_eq!(read(out.join("b/c.txt")), expected_a, "{policy:?}");
        assert_eq!(read(out.join("d.txt")), "new");
        let mut names = vec!["a.txt", "b/c.txt", "d.txt"];
        names.extend(extra);
        names.sort();
        assert_eq!(list_files(&out), names, "{policy:?}");
        // Skipped files mean the archive still holds something the disk does not.
        assert_eq!(outcome.is_complete(), policy != Conflict::Skip);
    }
}

/// There is nothing in it that could be in the way, but everything else still counts.
#[test]
fn a_new_folder_gets_every_file_under_its_own_name() {
    let dir = TempDir::new("flat-new");
    let zip = RawZip::default().file("a.txt", "1").file("A.TXT", "2").file("sub/deep/b.txt", "3").file("sub/deep/B.txt", "4").file("next.zip", "5").file("sub", "6");
    let archive = open(&dir.write("in/c.zip", zip.build())).unwrap();
    for (policy, known) in [Conflict::KeepBoth, Conflict::Overwrite, Conflict::OverwriteOlder, Conflict::Skip].into_iter().flat_map(|p| [(p, false), (p, true)]) {
        let out = dir.path(&format!("{policy:?}-{known}")).join("one").join("two");
        // An archive that is still to come, although it is not there at the moment.
        let mut protected = Protected::default();
        protected.add(&out.join("next.zip"));
        let mut options = ExtractOptions { protected, ..flat(&out, policy) };
        let check = check_conflicts(&archive.info, &options);
        assert!(check.files.is_empty() && find_conflicts(&archive.info, &options).is_empty());
        if known {
            options.known = check.known;
        }
        let outcome = run(&archive, &options).unwrap();
        assert!(outcome.is_complete() && outcome.files == 6, "{policy:?}: {outcome:?}");
        assert_eq!(list_files(&out), ["A (2).TXT", "a.txt", "next (2).zip", "sub (2)", "sub/deep/B (2).txt", "sub/deep/b.txt"], "{policy:?}");
        assert_eq!([read(out.join("a.txt")), read(out.join("sub/deep/B (2).txt")), read(out.join("next (2).zip"))], ["1", "4", "5"]);
    }
}

/// Whether somebody has looked before or not, the same comes out of it.
#[test]
fn what_is_known_already_changes_nothing() {
    let dir = TempDir::new("known");
    let names = ["older.txt", "newer.txt", "free.txt", "folder.txt", "link.txt", "next.zip", "same file.zip", "old/a.txt", "old/b.txt", "old/new/c.txt", "new/d.txt", "new/D.TXT", "new/deep/e.txt"];
    let zip = names.iter().fold(RawZip::default(), |zip, name| zip.file(name, "new"));
    // The same name twice, a number that is taken, and links.
    let zip = zip.file("older.txt", "again").link("second.txt", "free.txt").link("third.txt", "free.txt");
    let archive = open(&dir.write("in/c.zip", zip.build())).unwrap();
    for policy in [Conflict::KeepBoth, Conflict::Overwrite, Conflict::OverwriteOlder, Conflict::Skip] {
        let results = [false, true].map(|reuse| {
            let name = format!("{policy:?}-{reuse}");
            let out = dir.path(&name);
            for file in ["older.txt", "older (2).txt", "newer.txt", "next.zip", "old/a.txt", "folder.txt/x.txt", "second.txt"] {
                dir.write(&format!("{name}/{file}"), "old");
            }
            // Everything in the archive is from 2024.
            let file = fs::File::options().write(true).open(out.join("older.txt")).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(86400)).unwrap();
            drop(file);
            fs::hard_link(out.join("next.zip"), out.join("same file.zip")).unwrap();
            // It leads nowhere, but the name is taken.
            junction(&out.join("link.txt"), &out.join("nowhere"));
            let mut protected = Protected::default();
            protected.add(&out.join("next.zip"));
            let mut options = ExtractOptions { protected, ..flat(&out, policy) };
            let check = check_conflicts(&archive.info, &options);
            assert_eq!(check.files, ["older.txt", "newer.txt", "next.zip", "same file.zip", "old/a.txt", "second.txt"].map(|name| name.split('/').fold(out.clone(), |p, c| p.join(c))));
            assert_eq!(find_conflicts(&archive.info, &options), check.files);
            if reuse {
                options.known = check.known;
            }
            let outcome = run(&archive, &options).unwrap();
            assert_eq!([read(out.join("next.zip")), read(out.join("same file.zip")), read(out.join("folder.txt/x.txt"))], ["old", "old", "old"], "{policy:?}");
            assert!(outcome.failures.is_empty() && outcome.skipped.is_empty(), "{outcome:?}");
            let files: Vec<_> = list_files(&out).into_iter().map(|name| (fs::read_to_string(out.join(&name)).ok(), name)).collect();
            let mut placed: Vec<_> = outcome.placed.iter().map(|(index, path)| (*index, path.strip_prefix(&out).unwrap().to_path_buf())).collect();
            placed.sort();
            (files, placed, outcome.kept, outcome.files)
        });
        assert_eq!(results[0], results[1], "{policy:?}");
        let text = |name: &str| results[1].0.iter().find(|(_, other)| other == name).and_then(|(text, _)| text.as_deref());
        let (older, newer, numbered) = match policy {
            Conflict::KeepBoth => ("old", "old", Some("new")),
            Conflict::Overwrite => ("new", "new", None),
            Conflict::OverwriteOlder => ("new", "old", None),
            Conflict::Skip => ("old", "old", None),
        };
        assert_eq!((text("older.txt"), text("newer.txt"), text("newer (2).txt")), (Some(older), Some(newer), numbered), "{policy:?}");
        assert_eq!((text("older (2).txt"), text("new/D (2).TXT"), text("new/deep/e.txt")), (Some("old"), Some("new"), Some("new")), "{policy:?}");
    }
}

/// Files can come at any moment. Whoever was told that a name is free still does not write over one.
#[test]
fn a_file_that_nobody_knew_of_stays() {
    let dir = TempDir::new("late");
    let archive = open(&dir.write("in/c.zip", RawZip::default().file("a.txt", "new").file("sub/b.txt", "new").link("link.txt", "a.txt").file("c.txt", "new").build())).unwrap();
    let only = open(&dir.write("in/d.zip", RawZip::default().file("sub/b.txt", "new").build())).unwrap();
    for policy in [Conflict::KeepBoth, Conflict::Overwrite, Conflict::OverwriteOlder, Conflict::Skip] {
        // With a folder that was there before, and with one that was not.
        for exists in [true, false] {
            let name = format!("{policy:?}-{exists}");
            let out = dir.path(&name);
            if exists {
                fs::create_dir_all(&out).unwrap();
            }
            let check = check_conflicts(&archive.info, &flat(&out, policy));
            assert!(check.files.is_empty());
            for file in ["sub/b.txt", "link.txt"] {
                dir.write(&format!("{name}/{file}"), "precious");
            }
            let options = ExtractOptions { known: check.known, ..flat(&out, policy) };
            let outcome = run(&archive, &options).unwrap();
            assert_eq!((outcome.files, outcome.failures.len(), outcome.skipped.len()), (2, 1, 1), "{outcome:?}");
            assert!(outcome.failures[0].path.ends_with("b.txt") && !outcome.is_complete());
            assert_eq!(["a.txt", "c.txt", "link.txt", "sub/b.txt"].map(|file| read(out.join(file))), ["new", "new", "precious", "precious"]);
            assert_eq!(list_files(&out).len(), 4);
            // Nothing else came out of it, so it counts as given up. That does not take away what others have made.
            assert!(run(&only, &options).is_err());
            assert_eq!((read(out.join("sub/b.txt")), list_files(&out).len()), ("precious".into(), 4));
        }
    }
}

#[test]
fn only_older_files_are_overwritten() {
    let dir = TempDir::new("older");
    // Everything in it is from 2024.
    let archive = open(&dir.write("in/c.zip", RawZip::default().file("a.txt", "new").file("b.txt", "new").file("c.txt", "new").build())).unwrap();
    let out = dir.path("out");
    for (name, days) in [("a.txt", 20_000), ("b.txt", 20_500)] {
        let file = fs::File::create(dir.write(&format!("out/{name}"), "old")).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(days * 86400)).unwrap();
        drop(file);
    }
    let stated = |name: &str| fs::metadata(out.join(name)).unwrap().modified().unwrap();
    let before = stated("b.txt");
    let outcome = run(&archive, &flat(&out, Conflict::OverwriteOlder)).unwrap();
    assert_eq!((read(out.join("a.txt")), read(out.join("c.txt"))), ("new".into(), "new".into()));
    assert_eq!((outcome.kept.len(), outcome.skipped.len(), stated("b.txt")), (1, 0, before));
    assert_eq!(list_files(&out), ["a.txt", "b.txt", "c.txt"]);

    // The dates are set unless someone does not want them.
    let year = |file: &Path| fs::metadata(file).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 31_556_952 + 1970;
    assert_eq!(year(&out.join("c.txt")), 2024);
    let today = ExtractOptions { keep_times: false, ..flat(&dir.path("today"), Conflict::KeepBoth) };
    run(&archive, &today).unwrap();
    assert!(year(&dir.path("today/c.txt")) > 2024);
}

#[test]
fn a_damaged_file_never_replaces_a_good_one() {
    let dir = TempDir::new("overwrite-bad");
    let bad = RawEntry { bad_crc: true, ..RawEntry::new(b"a.txt", b"garbage") };
    let archive = dir.write("in/c.zip", RawZip::default().add(bad).file("b.txt", "fine").build());
    let out = dir.path("out");
    dir.write("out/a.txt", "precious");
    let outcome = run(&open(&archive).unwrap(), &flat(&out, Conflict::Overwrite)).unwrap();
    assert_eq!(outcome.failures.len(), 1);
    assert_eq!(read(out.join("a.txt")), "precious");
    assert_eq!(list_files(&out), ["a.txt", "b.txt"]);
}

#[test]
fn damage_is_reported_and_leaves_no_debris() {
    let dir = TempDir::new("damage");
    // One bad file among good ones: keep the good ones, but report it.
    let bad = RawEntry { bad_crc: true, ..RawEntry::new(b"bad.txt", b"x") };
    let partly = dir.write("partly.zip", RawZip::default().file("good.txt", "ok").add(bad).build());
    let outcome = smart(&partly).unwrap();
    assert!(!outcome.is_complete());
    assert_eq!((outcome.files, outcome.failures.len()), (1, 1));
    assert!(outcome.failures[0].path.ends_with("bad.txt") && outcome.failures[0].reason.contains("손상"));
    assert_eq!(read(outcome.output.join("good.txt")), "ok");
    // What is left of a damaged film can still be watched. It just does not count as a file that came out right.
    for (name, size) in [("small", 5000), ("large", 3 << 20)] {
        let data = noise(size, 1);
        let bad = RawEntry { bad_crc: true, ..RawEntry::new(b"film.mp4", &data) };
        let outcome = smart(&dir.write(&format!("{name}.zip"), RawZip::default().add(bad).build())).unwrap();
        assert_eq!((outcome.files, outcome.failures.len()), (0, 1), "{name}: {outcome:?}");
        assert!(fs::read(outcome.output.join("film.mp4")).unwrap() == data, "{name}");
    }

    // Not an archive at all, and one that lost its second half.
    let text = dir.write("text.zip", "This is an invalid archive.");
    assert_eq!(smart(&text).unwrap_err(), Error::NotArchive);
    let whole = RawZip::default().file("big.bin", &"x".repeat(100_000)).build();
    let cut = dir.write("cut.zip", &whole[..50_000]);
    let cut_result = smart(&cut);
    assert!(cut_result.is_err() || !cut_result.as_ref().unwrap().is_complete(), "{cut_result:?}");
    let only_bad = RawEntry { bad_crc: true, ..RawEntry::new(b"bad.txt", b"") };
    let hopeless = dir.write("hopeless.zip", RawZip::default().add(only_bad).build());
    assert_eq!(smart(&hopeless).unwrap_err(), Error::Corrupt);
    assert!(!dir.path("hopeless").exists());
    assert_eq!(smart(&dir.write("note.txt", "hello")).unwrap_err(), Error::NotArchive);
}

#[test]
fn foreign_file_names() {
    let dir = TempDir::new("names");
    // "日本語.txt" in Shift JIS and "한글.txt" in CP949, neither marked.
    let japanese = dir.write("jp.zip", RawZip::default().add(RawEntry::new(b"\x93\xFA\x96{\x8C\xEA\x82\xCC\x83t\x83@\x83C\x83\x8B.txt", b"jp")).build());
    let korean = dir.write("kr.zip", RawZip::default().add(RawEntry::new(b"\xC7\xD1\xB1\xDB.txt", b"kr")).build());
    let archive = open(&japanese).unwrap();
    assert_eq!(archive.info.code_page, Some(932));
    assert_eq!(archive.info.items[0].path, "日本語のファイル.txt");
    assert_eq!(list_files(&run(&archive, &ExtractOptions::smart(&dir.0)).unwrap().output), ["日本語のファイル.txt"]);
    let archive = open(&korean).unwrap();
    assert_eq!((archive.info.code_page, archive.info.items[0].path.as_str()), (Some(949), "한글.txt"));
    // The choice can be overridden, and marked names offer no choice.
    let forced = Archive::open(&japanese, &OpenOptions { code_page: Some(949), ..Default::default() }).unwrap();
    assert_ne!(forced.info.items[0].path, "日本語のファイル.txt");
    let marked = dir.write("utf8.zip", RawZip::default().file("한글.txt", "").build());
    assert_eq!(open(&marked).unwrap().info.code_page, None);

    // One that is set for all archives takes the place of guessing, but not of a choice.
    let names_in = |path: &Path, code_page| {
        let options = OpenOptions { code_page, usual_code_page: Some(949), ..Default::default() };
        let archive = Archive::open(path, &options).unwrap();
        (archive.info.code_page, archive.info.items[0].path.clone())
    };
    assert_eq!(names_in(&japanese, None).0, Some(949));
    assert_eq!(names_in(&japanese, Some(932)), (Some(932), "日本語のファイル.txt".to_string()));
    assert_eq!(names_in(&marked, None), (None, "한글.txt".to_string()));
}

#[test]
fn foreign_names_are_found_in_unusual_archives() {
    let dir = TempDir::new("odd-zip");
    let plain = || RawZip::default().add(RawEntry::new(b"\xC7\xD1\xB1\xDB.txt", b"kr")).build();
    let size = plain().len();
    // A comment with the signature that marks the end of an archive.
    let comment = b"PK\x05\x06 is not the end, but only something that looks like it";
    let mut commented = plain();
    commented[size - 2..].copy_from_slice(&(comment.len() as u16).to_le_bytes());
    commented.extend(comment);
    // An archive behind a program.
    let program = [b"MZ".as_slice(), &[0; 700], &plain()].concat();
    // Something between the list of files and the end.
    let mut padded = plain();
    padded.splice(size - 22..size - 22, [0; 10]);
    for (name, data) in [("comment.zip", commented), ("program.exe", program), ("padded.zip", padded)] {
        let archive = open(&dir.write(name, data)).unwrap();
        assert_eq!((archive.info.code_page, archive.info.items[0].path.as_str()), (Some(949), "한글.txt"), "{name}");
        assert_eq!(archive.read(0, 100).unwrap(), b"kr", "{name}");
    }
}

#[test]
fn compressed_tars_unpack_in_one_step() {
    let dir = TempDir::new("tar");
    dir.write("src/docs/payload.txt", "한글 내용");
    dir.write("src/docs/sub/two.txt", "2");
    for (name, option) in [("pack.tar.gz", "-z"), ("pack2.tgz", "-z"), ("pack3.tar.xz", "-J"), ("pack4.tar.bz2", "-j"), ("pack5.tar.zst", "--zstd"), ("pack6.tar", "")] {
        let mut args = vec!["-cf", name, "-C", "src", "docs"];
        if !option.is_empty() {
            args.insert(0, option);
        }
        bsdtar(&dir.0, &args);
        let outcome = smart(&dir.path(name)).unwrap();
        let base = name.split('.').next().unwrap();
        assert_eq!(outcome.output, dir.path(base), "{name}");
        assert!(outcome.is_complete(), "{name}: {outcome:?}");
        assert_eq!(list_files(&outcome.output), ["docs/payload.txt", "docs/sub/two.txt"], "{name}");
        assert_eq!(read(outcome.output.join("docs/payload.txt")), "한글 내용", "{name}");
    }
}

#[test]
fn single_compressed_file_goes_next_to_the_archive() {
    let dir = TempDir::new("gz");
    dir.write("note.txt", "original");
    let archive = dir.write("note.txt.gz", gzip(b"from gzip"));
    let outcome = smart(&archive).unwrap();
    assert_eq!(outcome.output, dir.path("note (2).txt"));
    assert_eq!(read(&outcome.output), "from gzip");
    assert_eq!(read(dir.path("note.txt")), "original");
    assert!(outcome.is_complete());

    // Named like a tarball but holding something else: deliver the decompressed file.
    let mislabeled = dir.path("fake.tar.gz");
    fs::copy(&archive, &mislabeled).unwrap();
    let outcome = smart(&mislabeled).unwrap();
    assert_eq!(read(outcome.output), "from gzip");
}

#[test]
fn links_become_real_files_and_cannot_escape() {
    let dir = TempDir::new("links");
    let zip = RawZip::default()
        .file("l/real.txt", "content")
        .link("l/good.txt", "real.txt")
        .link("l/evil", "../../../../Windows/win.ini");
    let archive = dir.write("l.zip", zip.build());
    let outcome = smart(&archive).unwrap();
    assert_eq!(read(outcome.output.join("good.txt")), "content");
    assert_eq!(list_files(&outcome.output), ["good.txt", "real.txt"]);
    assert_eq!(outcome.skipped.len(), 1);
    assert!(!outcome.is_complete());
}

#[test]
fn a_link_replaces_a_name_and_not_what_is_behind_it() {
    let dir = TempDir::new("link-over");
    let archive = dir.write("l.zip", RawZip::default().file("real.txt", "content").link("good.txt", "real.txt").build());
    // The existing file has a second name somewhere else.
    let precious = dir.write("elsewhere/precious.txt", "precious");
    fs::create_dir_all(dir.path("out")).unwrap();
    fs::hard_link(&precious, dir.path("out/good.txt")).unwrap();
    let outcome = run(&open(&archive).unwrap(), &flat(&dir.path("out"), Conflict::Overwrite)).unwrap();
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!((read(dir.path("out/good.txt")), read(precious)), ("content".into(), "precious".into()));
    assert_eq!(list_files(&dir.path("out")), ["good.txt", "real.txt"]);
}

/// Unix programs often write "./" in front of every name, and into the links as well.
#[test]
fn links_are_found_however_they_are_written() {
    let dir = TempDir::new("dot-links");
    let photo = dir.write("in/photo.jpg", "photo");
    fs::create_dir_all(dir.path("in/sub")).unwrap();
    fs::hard_link(&photo, dir.path("in/second.jpg")).unwrap();
    fs::hard_link(&photo, dir.path("in/sub/third.jpg")).unwrap();
    bsdtar(&dir.0, &["-cf", "dots.tar", "-C", "in", "."]);
    let archive = open(&dir.path("dots.tar")).unwrap();
    assert_eq!(archive.info.items.iter().filter(|i| i.link.is_some()).count(), 2);
    let outcome = run(&archive, &ExtractOptions::smart(&dir.0)).unwrap();
    assert!(outcome.is_complete() && outcome.files == 3, "{outcome:?}");
    for name in ["photo.jpg", "second.jpg", "sub/third.jpg"] {
        assert_eq!(read(outcome.output.join(name)), "photo", "{name}");
    }

    // The same with symbolic links, of which one leads to another.
    let zip = RawZip::default().link("./b/two", "./one").file("./a/real.txt", "real").link("./b/one", "../a/./real.txt");
    let zip = zip.link("./c", "b/one").link("./d", "../a/real.txt");
    let outcome = smart(&dir.write("dots.zip", zip.build())).unwrap();
    // "two" comes before the link that it needs, and "d" leaves the archive.
    assert_eq!(outcome.skipped.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["./b/two", "./d"], "{outcome:?}");
    assert_eq!((read(outcome.output.join("b/one")), read(outcome.output.join("c"))), ("real".into(), "real".into()));
}

#[test]
fn links_to_damaged_files_are_not_made() {
    let dir = TempDir::new("damaged-link");
    let bad = RawEntry { bad_crc: true, ..RawEntry::new(b"real.txt", b"garbage") };
    let zip = RawZip::default().add(bad).file("fine.txt", "fine").link("link.txt", "real.txt").link("good.txt", "fine.txt");
    let archive = open(&dir.write("l.zip", zip.build())).unwrap();
    // An older file still has the name that the link leads to. It has nothing to do with the archive.
    dir.write("out/real.txt", "older");
    dir.write("out/link.txt", "precious");
    let outcome = run(&archive, &flat(&dir.path("out"), Conflict::Overwrite)).unwrap();
    assert_eq!((outcome.files, outcome.failures.len(), outcome.skipped.len(), outcome.kept.len()), (2, 1, 1, 0), "{outcome:?}");
    assert_eq!(outcome.skipped[0].path, "link.txt");
    assert_eq!((read(dir.path("out/real.txt")), read(dir.path("out/link.txt"))), ("older".into(), "precious".into()));
    assert_eq!(read(dir.path("out/good.txt")), "fine");
    // What is left of a damaged file in a folder of its own is not worth a copy either.
    let outcome = run(&archive, &ExtractOptions::smart(&dir.0)).unwrap();
    assert_eq!(list_files(&outcome.output), ["fine.txt", "good.txt", "real.txt"]);
}

macro_rules! round_trips {
    ($($test:ident: $name:literal, $kind:expr, $password:expr, $encrypt_names:literal, $volume_size:expr;)*) => {$(
        #[test]
        fn $test() {
            round_trip($name, $kind, $password, $encrypt_names, $volume_size);
        }
    )*};
}

round_trips! {
    round_trip_zip: "plain.zip", Kind::Zip, None, false, None;
    round_trip_7z: "plain.7z", Kind::SevenZip, None, false, None;
    round_trip_zip_password: "secret.zip", Kind::Zip, Some("p@ss word 1"), false, None;
    round_trip_7z_password: "secret.7z", Kind::SevenZip, Some("p@ss word 1"), false, None;
    round_trip_7z_hidden_names: "hidden.7z", Kind::SevenZip, Some("한글암호"), true, None;
    round_trip_zip_volumes: "split.zip", Kind::Zip, None, false, Some(1_000_000);
    round_trip_7z_volumes: "split.7z", Kind::SevenZip, Some("p@ss word 1"), true, Some(1_000_000);
}

fn round_trip(name: &str, kind: Kind, password: Option<&str>, encrypt_names: bool, volume_size: Option<u64>) {
    let dir = TempDir::new("round");
    let big = noise(3_000_000, 7);
    dir.write("in/폴더/큰 파일.bin", &big);
    dir.write("in/폴더/빈 파일.txt", "");
    dir.write("in/읽어보기.txt", "안녕하세요".repeat(1000));
    fs::create_dir_all(dir.path("in/빈 폴더")).unwrap();
    {
        let options = CreateOptions {
            password: password.map(str::to_string),
            encrypt_names,
            volume_size,
            ..CreateOptions::new(dir.path(name), kind)
        };
        let created = create(&[dir.path("in")], &options, &Arc::default()).unwrap();
        assert!(created.failures.is_empty(), "{name}: {:?}", created.failures);
        assert_eq!(created.files, 3, "{name}");
        assert_eq!(created.volumes.len(), if volume_size.is_some() { 4 } else { 1 }, "{name}");
        assert_eq!(verify(&created.output, options.password.clone(), &Arc::default()).unwrap(), [], "{name}");

        let archive = match (password, encrypt_names) {
            (Some(p), true) => {
                assert_eq!(open(&created.output).err(), Some(Error::PasswordRequired), "{name}");
                assert_eq!(open_with(&created.output, "wrong").err(), Some(Error::WrongPassword), "{name}");
                open_with(&created.output, p).unwrap()
            }
            (Some(p), false) => {
                let listed = open(&created.output).unwrap();
                assert!(listed.info.encrypted && !listed.info.headers_encrypted);
                assert!(!listed.check_password("wrong", &Arc::default()).unwrap(), "{name}");
                assert!(listed.check_password(p, &Arc::default()).unwrap(), "{name}");
                // Without a password nothing may be written.
                let target = dir.path("no-password");
                fs::create_dir_all(&target).unwrap();
                assert_eq!(run(&listed, &ExtractOptions::smart(&target)).unwrap_err(), Error::PasswordRequired);
                let wrong = open_with(&created.output, "wrong").unwrap();
                assert_eq!(run(&wrong, &ExtractOptions::smart(&target)).unwrap_err(), Error::WrongPassword, "{name}");
                assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "{name}");
                open_with(&created.output, p).unwrap()
            }
            _ => open(&created.output).unwrap(),
        };
        assert_eq!(archive.info.volumes.len(), created.volumes.len(), "{name}");
        let out = dir.path(&format!("out-{name}"));
        let outcome = run(&archive, &ExtractOptions::smart(&out)).unwrap();
        assert!(outcome.is_complete(), "{name}: {outcome:?}");
        let root = outcome.output.join("in");
        assert_eq!(list_files(&root), ["읽어보기.txt", "폴더/빈 파일.txt", "폴더/큰 파일.bin"], "{name}");
        assert!(root.join("빈 폴더").is_dir(), "{name}");
        assert_eq!(fs::read(root.join("폴더/큰 파일.bin")).unwrap(), big, "{name}");
        let modified = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        let difference = modified(&root.join("읽어보기.txt")).duration_since(modified(&dir.path("in/읽어보기.txt")));
        assert!(difference.unwrap_or_else(|e| e.duration()).as_secs() <= 2, "{name}: modification time");
    }
    // No temporary files stay behind.
    assert!(dir.files().iter().all(|f| !f.contains("~dz")), "{:?}", dir.files());
}

/// Every method with settings of its own, read back from what 7-Zip has written into the archive.
#[test]
fn archives_are_packed_as_asked() {
    let dir = TempDir::new("methods");
    // Repeats itself, but only after more than the smaller dictionary.
    let part = noise(1_500_000, 5);
    dir.write("in/a.bin", [part.as_slice(), &part].concat());
    dir.write("in/b.txt", "안녕하세요".repeat(3000));
    let sources = [dir.path("in/a.bin"), dir.path("in/b.txt")];
    let make = |change: &dyn Fn(&mut CreateOptions), kind: Kind| {
        let output = dir.path(&format!("{}.{}", dz_engine::util::unique_id(), kind.extension()));
        let mut options = CreateOptions { level: Level::Normal, ..CreateOptions::new(output, kind) };
        change(&mut options);
        let created = create(&sources, &options, &Arc::default()).unwrap();
        assert_eq!(verify(&created.output, options.password.clone(), &Arc::default()).unwrap(), [], "{options:?}");
        let archive = open(&created.output).unwrap();
        let methods: Vec<String> = archive.info.items.iter().map(|i| i.method.to_string()).collect();
        let blocks = archive.info.items.iter().filter_map(|i| i.block).collect::<std::collections::HashSet<_>>().len();
        let created_known = archive.info.items.iter().all(|i| i.created.is_some());
        drop(archive);
        let size = fs::metadata(&created.output).unwrap().len();
        fs::remove_file(created.output).unwrap();
        (methods.join(" | "), blocks, created_known, size)
    };
    let all: Vec<(Kind, Method)> = [Kind::Zip, Kind::SevenZip].iter().flat_map(|k| Method::of(*k).iter().map(|m| (*k, *m))).collect();
    for_each_parallel(&all, 6, |(kind, method)| {
        let (kind, is_usual) = (*kind, *method == Method::of(*kind)[0]);
        let (methods, ..) = make(&|o| o.method = Some(*method), kind);
        assert!(methods.to_lowercase().contains(&method.name().to_lowercase()), "{method:?} in {kind:?}: {methods}");
        // Whatever the number is, 7-Zip has to accept it.
        for (dictionary, word_size) in [(1, 1), (100 << 20, 9999)] {
            make(&|o| (o.method, o.dictionary, o.word_size, o.threads) = (Some(*method), Some(dictionary), Some(word_size), Some(2)), kind);
        }
        if is_usual {
            assert_eq!(make(&|_| {}, kind).0, methods);
            assert!(make(&|o| o.all_times = true, kind).2, "{kind:?}");
            // Storing is storing, whatever else was chosen before.
            let (stored, _, _, size) = make(&|o| (o.level, o.method, o.dictionary) = (Level::Store, Some(Method::Lzma), Some(1 << 20)), kind);
            assert!(size > 3_000_000 && !stored.contains("LZMA"), "{stored}");
        }
    });

    // The dictionary decides whether the repetition is found.
    let (small, blocks, _, large_file) = make(&|o| o.dictionary = Some(1 << 20), Kind::SevenZip);
    let (_, _, _, small_file) = make(&|o| o.dictionary = Some(4 << 20), Kind::SevenZip);
    assert!(small.contains("LZMA2:20") && large_file > 2_900_000 && small_file < 1_600_000, "{small}: {large_file} and {small_file}");
    assert_eq!(blocks, 1);
    assert_eq!(make(&|o| o.solid = Some(0), Kind::SevenZip).1, 2);
    assert_eq!(make(&|o| o.solid = Some(u64::MAX), Kind::SevenZip).1, 1);

    let locked = |weak| make(&|o| (o.password, o.weak_encryption) = (Some("abc".into()), weak), Kind::Zip).0;
    assert!(locked(true).contains("ZipCrypto") && locked(false).contains("AES-256"), "{} and {}", locked(true), locked(false));
}

#[test]
fn some_files_stay_out() {
    let dir = TempDir::new("leave-out");
    for name in ["a.txt", "Thumbs.db", "note.tmp", "sub/b.txt", "sub/cache.tmp", "node_modules/c.txt", "node_modules/d/e.txt"] {
        dir.write(&format!("in/{name}"), "x");
    }
    let pack = |sources: &[&str], patterns: &[&str]| {
        let sources: Vec<_> = sources.iter().map(|s| dir.path(s)).collect();
        let leave_out = patterns.iter().map(|p| p.to_string()).collect();
        let created = create(&sources, &CreateOptions { leave_out, ..CreateOptions::new(dir.path("o.zip"), Kind::Zip) }, &Arc::default()).unwrap();
        let mut names: Vec<_> = open(&created.output).unwrap().info.items.iter().filter(|i| !i.is_dir).map(|i| i.path.clone()).collect();
        fs::remove_file(created.output).unwrap();
        names.sort();
        assert_eq!(created.files, names.len() as u64);
        (names.join(" "), created.left_out)
    };
    // Nobody has to know about what Windows leaves behind. Everything else must not get lost with the originals.
    assert_eq!(pack(&["in"], &["thumbs.db"]), ("in/a.txt in/node_modules/c.txt in/node_modules/d/e.txt in/note.tmp in/sub/b.txt in/sub/cache.tmp".into(), false));
    assert_eq!(pack(&["in"], &["thumbs.db", "*.tmp", "node_modules"]), ("in/a.txt in/sub/b.txt".into(), true));
    assert_eq!(pack(&["in/a.txt", "in/note.tmp"], &["*.tmp"]), ("a.txt".into(), true));
    assert_eq!(pack(&["in/note.tmp", "in/node_modules"], &["*.tmp", "node*"]), ("node_modules/c.txt node_modules/d/e.txt note.tmp".into(), false));
}

#[test]
fn zip_passwords_must_be_ascii() {
    let longest = "x".repeat(99);
    assert_eq!([password_problem(Kind::Zip, "p@ss word 1"), password_problem(Kind::Zip, &longest)], [None; 2]);
    assert_eq!(password_problem(Kind::Zip, &format!("{longest}x")), Some(PasswordProblem::TooLong));
    // Together these letters have more than 99 bytes, but that is not what is wrong with them.
    for password in ["한글", &"한글".repeat(20), "tab\t"] {
        assert_eq!(password_problem(Kind::Zip, password), Some(PasswordProblem::Characters), "{password}");
        assert_eq!(password_problem(Kind::SevenZip, password), None, "{password}");
    }
}

/// Up to its end and beyond, 7-Zip sees it the same way.
#[test]
fn long_passwords_are_used_as_they_are() {
    let dir = TempDir::new("long-password");
    dir.write("in/a.txt", "secret");
    let pack = |name: &str, kind: Kind, weak_encryption: bool, password: &str| {
        create(&[dir.path("in/a.txt")], &CreateOptions { password: Some(password.into()), weak_encryption, ..CreateOptions::new(dir.path(name), kind) }, &Arc::default())
    };
    let (longest, longer) = ("x".repeat(99), "x".repeat(150));
    for (name, kind, weak, password) in [("aes.zip", Kind::Zip, false, &longest), ("weak.zip", Kind::Zip, true, &longest), ("long.7z", Kind::SevenZip, false, &longer)] {
        let created = pack(name, kind, weak, password).unwrap();
        assert_eq!(verify(&created.output, Some(password.clone()), &Arc::default()), Ok(vec![]), "{name}");
        // Not only the beginning of it counts.
        assert!(!open(&created.output).unwrap().check_password(&password[1..], &Arc::default()).unwrap(), "{name}");
    }
    let before = dir.files();
    for (weak, len) in [(false, 100), (true, 100), (false, 150), (true, 150)] {
        let refused = pack("no.zip", Kind::Zip, weak, &longer[..len]);
        assert!(matches!(&refused, Err(Error::Other(why)) if why.contains("99")), "{len}: {refused:?}");
    }
    assert_eq!(dir.files(), before);
}

#[test]
fn passwords_of_empty_files_are_checked() {
    let dir = TempDir::new("empty-secret");
    let options = CreateOptions { password: Some("right".into()), ..CreateOptions::new(dir.path("e.zip"), Kind::Zip) };
    create(&[dir.write("in/empty.txt", "")], &options, &Arc::default()).unwrap();
    let archive = open(&dir.path("e.zip")).unwrap();
    assert!(archive.info.items[0].encrypted);
    assert!(archive.check_password("right", &Arc::default()).unwrap());
    assert!(!archive.check_password("wrong", &Arc::default()).unwrap());
}

#[test]
fn checking_a_password_can_be_given_up() {
    let dir = TempDir::new("check-cancel");
    dir.write("in/a.bin", noise(3_000_000, 4));
    for kind in [Kind::Zip, Kind::SevenZip] {
        let output = dir.path(&format!("c.{}", kind.extension()));
        let options = CreateOptions { password: Some("right".into()), ..CreateOptions::new(output, kind) };
        let mut archive = open(&create(&[dir.path("in/a.bin")], &options, &Arc::default()).unwrap().output).unwrap();
        let control = Arc::new(Control::default());
        control.cancel();
        assert_eq!(archive.check_password("right", &control), Err(Error::Cancelled), "{kind:?}");
        assert_eq!(archive.unlock("right", &control), Err(Error::Cancelled), "{kind:?}");
        assert_eq!(archive.password, None);
        assert_eq!(archive.unlock("right", &Arc::default()), Ok(true), "{kind:?}");
    }
}

#[test]
fn hidden_names_prove_the_password_in_every_worker() {
    let dir = TempDir::new("reopen");
    dir.write("in/a.bin", noise(200_000, 1));
    let options = CreateOptions { password: Some("right".into()), encrypt_names: true, level: Level::Store, ..CreateOptions::new(dir.path("p.7z"), Kind::SevenZip) };
    create(&[dir.path("in/a.bin")], &options, &Arc::default()).unwrap();
    let mut bytes = fs::read(dir.path("p.7z")).unwrap();
    bytes[100_000] ^= 1;
    fs::write(dir.path("p.7z"), bytes).unwrap();
    let archive = open_with(&dir.path("p.7z"), "right").unwrap();
    let again = Archive::reopen(&archive.info, archive.password.clone(), &Arc::default()).unwrap();
    for archive in [archive, again] {
        let outcome = run(&archive, &ExtractOptions::smart(&dir.path("out"))).unwrap();
        assert!(outcome.failures[0].reason.contains("손상"), "{outcome:?}");
    }
}

#[test]
fn a_cut_tar_is_noticed_inside_of_its_compression() {
    let dir = TempDir::new("cut-tar");
    dir.write("in/a.txt", "a");
    dir.write("in/b.txt", "b");
    bsdtar(&dir.0, &["-cf", "whole.tar", "-C", "in", "a.txt", "b.txt"]);
    let whole = fs::read(dir.path("whole.tar")).unwrap();
    assert!(!open(&dir.write("whole.tar.gz", gzip(&whole))).unwrap().info.damaged);
    // The first file is complete. Of the second there is only half a header. The compression itself is in order.
    let cut = open(&dir.write("cut.tar.gz", gzip(&whole[..1024 + 256]))).unwrap();
    assert_eq!((cut.info.format.as_str(), cut.info.items.len(), cut.info.damaged), ("tar.gz", 1, true));
}

#[test]
fn damage_is_not_mistaken_for_a_wrong_password() {
    let dir = TempDir::new("proven");
    dir.write("in/a.bin", noise(200_000, 1));
    dir.write("in/b.txt", "small");
    let options = CreateOptions { password: Some("right".into()), ..CreateOptions::new(dir.path("p.zip"), Kind::Zip) };
    create(&[dir.path("in/a.bin"), dir.path("in/b.txt")], &options, &Arc::default()).unwrap();
    let mut bytes = fs::read(dir.path("p.zip")).unwrap();
    bytes[100_000] ^= 1;
    fs::write(dir.path("p.zip"), bytes).unwrap();

    let mut archive = open(&dir.path("p.zip")).unwrap();
    assert!(!archive.unlock("wrong", &Arc::default()).unwrap());
    assert!(archive.unlock("right", &Arc::default()).unwrap());
    let outcome = run(&archive, &ExtractOptions::smart(&dir.0)).unwrap();
    assert_eq!(outcome.failures.len(), 1, "{outcome:?}");
    assert!(outcome.failures[0].path.ends_with("a.bin") && outcome.failures[0].reason.contains("손상"));
    assert_eq!(read(outcome.output.join("b.txt")), "small");
}

#[test]
fn new_archives_never_replace_existing_files() {
    let dir = TempDir::new("free-name");
    dir.write("a.txt", noise(5000, 1));
    dir.write("a.zip", "precious");
    dir.write("b.zip.001", "precious");
    // Later volumes of something that is still being downloaded.
    dir.write("c.zip.003", "precious");
    let sources = [dir.path("a.txt")];
    let created = create(&sources, &CreateOptions::new(dir.path("a.zip"), Kind::Zip), &Arc::default()).unwrap();
    assert_eq!(created.output, dir.path("a (2).zip"));
    let split = CreateOptions { volume_size: Some(2000), ..CreateOptions::new(dir.path("b.zip"), Kind::Zip) };
    let created = create(&sources, &split, &Arc::default()).unwrap();
    assert_eq!(created.output, dir.path("b (2).zip.001"));
    // One volume is enough here, so the result is an ordinary file.
    let roomy = CreateOptions { volume_size: Some(1 << 20), ..split };
    assert_eq!(create(&sources, &roomy, &Arc::default()).unwrap().output, dir.path("b (3).zip"));
    let split = CreateOptions { volume_size: Some(2000), ..CreateOptions::new(dir.path("c.zip"), Kind::Zip) };
    assert_eq!(create(&sources, &split, &Arc::default()).unwrap().output, dir.path("c (2).zip.001"));
    for name in ["a.zip", "b.zip.001", "c.zip.003"] {
        assert_eq!(read(dir.path(name)), "precious", "{name}");
    }
}

#[test]
fn a_file_named_like_the_new_archive_is_not_left_out() {
    let dir = TempDir::new("same-name");
    dir.write("in/a.txt", "a");
    let older = dir.write("in/new.zip", "precious");
    // Both in the folder that is compressed and as one of the files themselves.
    for (sources, inside) in [(vec![dir.path("in")], "in/new.zip"), (vec![dir.path("in/a.txt"), older.clone()], "new.zip")] {
        let created = create(&sources, &CreateOptions::new(older.clone(), Kind::Zip), &Arc::default()).unwrap();
        assert_eq!((&created.output, created.files), (&dir.path("in/new (2).zip"), 2));
        assert!(created.failures.is_empty() && !created.left_out);
        let archive = open(&created.output).unwrap();
        let item = archive.info.items.iter().find(|i| i.path == inside).unwrap();
        assert_eq!(archive.read(item.index, 100).unwrap(), b"precious");
        drop(archive);
        fs::remove_file(created.output).unwrap();
    }
    // An archive still cannot be put into itself.
    let path = create(&[dir.path("in/a.txt")], &CreateOptions::new(dir.path("in/self.zip"), Kind::Zip), &Arc::default()).unwrap().output;
    assert_eq!(modify(open(&path).unwrap(), &Default::default(), &[dir.path("in")], "", &[], &Arc::default()).unwrap(), Modified::default());
    assert!(open(&path).unwrap().info.items.iter().all(|i| !i.path.contains("self.zip")));
}

#[test]
fn missing_volumes_are_named() {
    let dir = TempDir::new("missing");
    dir.write("in/a.bin", noise(2_500_000, 3));
    let options = CreateOptions { volume_size: Some(1_000_000), ..CreateOptions::new(dir.path("s.7z"), Kind::SevenZip) };
    let created = create(&[dir.path("in")], &options, &Arc::default()).unwrap();
    assert_eq!(created.volumes.len(), 3);
    fs::remove_file(&created.volumes[2]).unwrap();
    assert_eq!(open(&created.output).err(), Some(Error::MissingVolume("s.7z.003".into())));
    // Opening a later part finds the first one.
    let options = CreateOptions { volume_size: Some(1_000_000), ..CreateOptions::new(dir.path("t.zip"), Kind::Zip) };
    let created = create(&[dir.path("in")], &options, &Arc::default()).unwrap();
    assert_eq!(open(&created.volumes[1]).unwrap().info.path, created.volumes[0]);
}

#[test]
fn cancelling_removes_the_new_folder() {
    cancelling_removes_everything(Layout::Smart);
}

#[test]
fn cancelling_removes_the_new_files() {
    cancelling_removes_everything(Layout::Flat);
}

fn cancelling_removes_everything(layout: Layout) {
    let dir = TempDir::new("cancel");
    for i in 0..40 {
        let file = dir.write(&format!("in/{i}.bin"), noise(1_500_000, i));
        if i % 3 == 0 {
            write_protect(&file);
        }
    }
    let options = CreateOptions { level: Level::Store, ..CreateOptions::new(dir.path("c.zip"), Kind::Zip) };
    create(&[dir.path("in")], &options, &Arc::default()).unwrap();
    fs::remove_dir_all(dir.path("in")).unwrap();
    {
        let archive = open(&dir.path("c.zip")).unwrap();
        let options = ExtractOptions { layout, ..ExtractOptions::smart(&dir.path("out")) };
        // On a busy computer everything may be extracted before the other thread gets its turn.
        let cancelled = (0..20).any(|_| {
            let progress = Arc::new(Progress::default());
            let watcher = progress.clone();
            let canceller = std::thread::spawn(move || {
                while watcher.done.load(Ordering::Relaxed) < 10_000_000 {
                    std::thread::yield_now();
                }
                watcher.control.cancel();
            });
            let result = extract(&archive, &options, &progress);
            canceller.join().unwrap();
            let was_late = result.map(|_| fs::remove_dir_all(dir.path("out")).unwrap());
            assert!(matches!(was_late, Ok(()) | Err(Error::Cancelled)), "{layout:?}: {was_late:?}");
            was_late.is_err()
        });
        assert!(cancelled, "{layout:?}");
        assert_eq!(dir.files(), ["c.zip"], "{layout:?}");
        assert!(!dir.path("out").exists(), "{layout:?}");
    }
    let progress = Arc::new(Progress::default());
    progress.control.cancel();
    dir.write("in/x.txt", "x");
    let options = CreateOptions::new(dir.path("never.zip"), Kind::Zip);
    assert_eq!(create(&[dir.path("in")], &options, &progress).unwrap_err(), Error::Cancelled);
    assert!(!dir.path("never.zip").exists());
}

#[test]
fn many_files_in_parallel() {
    let dir = TempDir::new("many");
    let content = |i: usize| format!("file {i} ").repeat(i % 400 + 1);
    let small: Vec<usize> = (0..1600).collect();
    for_each_parallel(&small, 16, |i| drop(dir.write(&format!("in/d{}/f{i}.txt", i % 37), content(*i))));
    for size in 1..=5 {
        dir.write(&format!("in/big{size}.bin"), noise(size * 1_700_000, size as u64));
    }
    for_each_parallel(&[("m.zip", Kind::Zip), ("m.7z", Kind::SevenZip)], 2, |(name, kind)| {
        create(&[dir.path("in")], &CreateOptions::new(dir.path(name), *kind), &Arc::default()).unwrap();
        let progress = Arc::new(Progress::default());
        let archive = open(&dir.path(name)).unwrap();
        let out = dir.path(&format!("out-{name}"));
        let outcome = extract(&archive, &ExtractOptions::smart(&out), &progress).unwrap();
        assert!(outcome.is_complete(), "{name}: {:?}", outcome.failures);
        assert_eq!(outcome.files, 1605, "{name}");
        assert_eq!(progress.files_done.load(Ordering::Relaxed), 1605);
        assert_eq!(progress.fraction(), 1.0);
        let root = outcome.output.join("in");
        for_each_parallel(&small, 16, |i| {
            assert_eq!(read(root.join(format!("d{}/f{i}.txt", i % 37))), content(*i), "{name}: {i}");
        });
        for size in 1..=5 {
            assert_eq!(fs::read(root.join(format!("big{size}.bin"))).unwrap(), noise(size * 1_700_000, size as u64));
        }
    });
}

#[test]
fn selected_items_only() {
    let dir = TempDir::new("select");
    let archive = dir.write("s.zip", RawZip::default().file("p/q/1.txt", "1").file("p/q/r/2.txt", "2").file("p/other.txt", "3").build());
    let archive = open(&archive).unwrap();
    let indices = archive.info.items.iter().filter(|i| i.path.starts_with("p/q")).map(|i| i.index).collect();
    let options = ExtractOptions {
        selection: Some(Selection { indices, base: "p/q".into() }),
        ..flat(&dir.path("out"), Conflict::KeepBoth)
    };
    let outcome = run(&archive, &options).unwrap();
    assert_eq!(list_files(&dir.path("out")), ["1.txt", "r/2.txt"]);
    assert_eq!(outcome.files, 2);
}

#[test]
fn very_long_paths() {
    let dir = TempDir::new("long");
    let name = format!("{}/{}/{}.txt", "가".repeat(100), "b".repeat(120), "c".repeat(120));
    let archive = dir.write("long.zip", RawZip::default().file(&name, "deep").build());
    let outcome = smart(&archive).unwrap();
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(list_files(&outcome.output), [name.as_str()]);
}

#[test]
fn download_mark_follows_programs_but_not_pictures() {
    let dir = TempDir::new("mark");
    let zip = RawZip::default().file("setup.exe", "MZ").file("photo.jpg", "jpg").file("table.csv", "=1+1");
    let archive = dir.write("web.zip", zip.link("cover.jpg", "photo.jpg").build());
    mark_as_download(&archive);
    let outcome = smart(&archive).unwrap();
    let marked = |name: &str| is_marked(&outcome.output.join(name));
    assert!(marked("setup.exe") && marked("table.csv"));
    assert!(!marked("photo.jpg") && !marked("cover.jpg"));
    for (marks, expected) in [(Marks::All, true), (Marks::None, false)] {
        let options = ExtractOptions { marks, ..ExtractOptions::smart(&dir.path(&format!("{marks:?}"))) };
        let output = run(&open(&archive).unwrap(), &options).unwrap().output;
        assert!(["setup.exe", "photo.jpg"].iter().all(|name| is_marked(&output.join(name)) == expected), "{marks:?}");
    }
}

#[test]
fn a_link_does_not_get_rid_of_the_download_mark() {
    let dir = TempDir::new("mark-link");
    let copy = dir.write("copy.zip", RawZip::default().file("photo.jpg", "MZ").link("setup.exe", "photo.jpg").build());
    let photo = dir.write("in/photo.jpg", "MZ");
    fs::hard_link(&photo, dir.path("in/setup.exe")).unwrap();
    bsdtar(&dir.0, &["-cf", "second-name.tar", "-C", "in", "photo.jpg", "setup.exe"]);
    for archive in [copy, dir.path("second-name.tar")] {
        mark_as_download(&archive);
        let archive = open(&archive).unwrap();
        assert!(archive.info.items.iter().any(|i| i.link.is_some()));
        let outcome = run(&archive, &ExtractOptions::smart(&dir.0)).unwrap();
        assert!(outcome.is_complete(), "{outcome:?}");
        assert_eq!(read(outcome.output.join("setup.exe")), "MZ");
        assert!(is_marked(&outcome.output.join("setup.exe")), "{outcome:?}");
    }
}

#[test]
fn archives_can_be_changed() {
    let dir = TempDir::new("modify");
    dir.write("in/a.txt", "a");
    dir.write("in/b.txt", "b");
    dir.write("in/sub/c.txt", "c");
    let sources = [dir.path("in/a.txt"), dir.path("in/b.txt"), dir.path("in/sub")];
    for (name, kind) in [("m.zip", Kind::Zip), ("m.7z", Kind::SevenZip)] {
        let path = dir.path(name);
        create(&sources, &CreateOptions::new(path.clone(), kind), &Arc::default()).unwrap();
        let archive = open(&path).unwrap();
        let remove = archive.info.items.iter().filter(|i| i.path == "a.txt").map(|i| i.index).collect();
        let new = dir.write("new/b.txt", "newer b");
        let extra = dir.write("new/d.txt", "d");
        assert_eq!(modify(archive, &remove, &[new], "", &[], &Arc::default()).unwrap(), Modified::default());
        assert_eq!(modify(open(&path).unwrap(), &Default::default(), &[extra], "sub", &[], &Arc::default()).unwrap(), Modified::default());

        let archive = open(&path).unwrap();
        assert_eq!(test(&archive, &Arc::default()).unwrap(), []);
        let out = run(&archive, &ExtractOptions::smart(&dir.path(&format!("out-{name}")))).unwrap().output;
        assert_eq!(list_files(&out), ["b.txt", "sub/c.txt", "sub/d.txt"], "{name}");
        assert_eq!(read(out.join("b.txt")), "newer b", "{name}");
    }
}

#[test]
fn changing_goes_right_in_unusual_cases() {
    let dir = TempDir::new("modify-odd");
    let make = |name: &str, password: Option<&str>| {
        let sources = [dir.write("in/a.txt", "a"), dir.write("in/sub/c.txt", "c").parent().unwrap().to_path_buf()];
        let options = CreateOptions { password: password.map(str::to_string), ..CreateOptions::new(dir.path(name), Kind::Zip) };
        create(&sources, &options, &Arc::default()).unwrap().output
    };
    let names = |path: &Path| open(path).unwrap().info.items.iter().filter(|i| !i.is_dir).map(|i| i.path.clone()).collect::<Vec<_>>();
    let new = dir.write("new/c.txt", "newer");
    let nothing = Default::default();

    // The folder may be written like "sub/", and the file in it is still replaced.
    let path = make("slash.zip", None);
    assert_eq!(modify(open(&path).unwrap(), &nothing, std::slice::from_ref(&new), "/sub/", &[], &Arc::default()).unwrap(), Modified::default());
    assert_eq!(names(&path), ["a.txt", "sub/c.txt"]);

    // Someone still reads the old version, for instance to draw thumbnails.
    let reader = open(&path).unwrap();
    let remove = |path: &Path| open(path).unwrap().info.items.iter().filter(|i| i.path == "a.txt").map(|i| i.index).collect();
    assert_eq!(modify(open(&path).unwrap(), &remove(&path), &[], "", &[], &Arc::default()).unwrap(), Modified::default());
    assert_eq!(names(&path), ["sub/c.txt"]);
    let old = reader.info.items.iter().find(|i| i.path == "a.txt").unwrap().index;
    assert_eq!(reader.read(old, 100).unwrap(), b"a");
    drop(reader);

    // Other programs allow passwords that cannot be used for new files. Deleting needs no password at all.
    let path = make("secret.zip", Some("abc"));
    assert_eq!(modify(open_with(&path, "한글암호").unwrap(), &remove(&path), &[], "", &[], &Arc::default()).unwrap(), Modified::default());
    assert_eq!(names(&path), ["sub/c.txt"]);
    let refused = modify(open_with(&path, "한글암호").unwrap(), &nothing, std::slice::from_ref(&new), "", &[], &Arc::default());
    assert!(matches!(refused, Err(Error::Other(m)) if m.contains("영문")));

    // A write-protected archive stays as it is.
    let path = make("protected.zip", None);
    write_protect(&path);
    let before = fs::read(&path).unwrap();
    let refused = modify(open(&path).unwrap(), &nothing, &[new], "", &[], &Arc::default());
    assert!(matches!(refused, Err(Error::Other(m)) if m.contains("읽기 전용")));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(dir.files().iter().all(|f| !f.contains("~dz")), "{:?}", dir.files());
}

/// Otherwise neither the old file nor the new one would be in the archive.
#[test]
fn an_unreadable_file_does_not_replace_the_one_in_the_archive() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TempDir::new("modify-locked");
    let sources = [dir.write("in/a.txt", "a"), dir.write("in/b.txt", "old b")];
    let (b, c, d) = (dir.write("new/B.txt", "new b"), dir.write("new/c.txt", "c"), dir.write("new/d.txt", "d"));
    let hold = |path: &Path| fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap();
    for kind in [Kind::Zip, Kind::SevenZip] {
        let path = create(&sources, &CreateOptions::new(dir.path(&format!("m.{}", kind.extension())), kind), &Arc::default()).unwrap().output;
        let before = fs::read(&path).unwrap();
        let locked = hold(&b);
        let refused = modify(open(&path).unwrap(), &Default::default(), &[b.clone(), c.clone()], "", &[], &Arc::default());
        assert!(matches!(&refused, Err(Error::Other(m)) if m.contains("B.txt")), "{refused:?}");
        assert!(fs::read(&path).unwrap() == before, "{kind:?}");
        drop(locked);
        // A file that replaces nothing is only reported.
        let _locked = hold(&d);
        let Modified { failures, changed } = modify(open(&path).unwrap(), &Default::default(), &[b.clone(), d.clone()], "", &[], &Arc::default()).unwrap();
        assert!(failures.len() == 1 && failures[0].path.ends_with("d.txt") && changed.is_empty(), "{failures:?} {changed:?}");
        let archive = open(&path).unwrap();
        let names: Vec<_> = archive.info.items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(names, ["a.txt", "B.txt"], "{kind:?}");
    }
    assert!(dir.files().iter().all(|f| !f.contains("~dz")), "{:?}", dir.files());
}

#[test]
fn links_are_left_out_and_not_counted() {
    let dir = TempDir::new("source-link");
    dir.write("in/a.txt", "a");
    let other = dir.write("elsewhere/b.txt", "b");
    let link = dir.path("in").join("link");
    // Only some computers allow links to files. A junction to a folder works everywhere.
    if std::os::windows::fs::symlink_file(&other, &link).is_err() {
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/j"]).arg(&link).arg(dir.path("elsewhere")).output();
        assert!(made.unwrap().status.success());
    }
    let created = create(&[dir.path("in")], &CreateOptions::new(dir.path("l.zip"), Kind::Zip), &Arc::default()).unwrap();
    assert_eq!((created.files, created.failures.len()), (1, 1), "{created:?}");
}

#[test]
fn deleting_for_good() {
    let dir = TempDir::new("delete");
    let (file, inner) = (dir.write("a.txt", "a"), dir.write("folder/sub/b.txt", "b"));
    write_protect(&file);
    write_protect(&inner);
    write_protect(&dir.path("folder/sub"));
    delete_permanently(&[file.clone(), dir.path("folder")]).unwrap();
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    // What is gone already needs no deleting. The recycle bin cannot have it any more, though.
    let other = dir.write("b.txt", "b");
    delete_permanently(&[file.clone(), other]).unwrap();
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    assert!(recycle(&[file], None).is_err());
}

#[test]
fn links_to_folders_are_deleted_without_the_folder() {
    let dir = TempDir::new("delete-link");
    dir.write("precious/a.txt", "a");
    fs::create_dir_all(dir.path("gone")).unwrap();
    for (link, folder) in [("one", "precious"), ("two", "gone")] {
        junction(&dir.path(link), &dir.path(folder));
    }
    fs::remove_dir(dir.path("gone")).unwrap();
    // This one leads nowhere any more, so it does not even look like a folder.
    assert!(!dir.path("two").is_dir());
    delete_permanently(&[dir.path("one"), dir.path("two")]).unwrap();
    assert!(["one", "two"].iter().all(|link| dir.path(link).symlink_metadata().is_err()));
    assert_eq!(dir.files(), ["precious/a.txt"]);
}

/// The volumes get deleted together with the archive, so an archive must not be able to name just any file.
#[test]
fn archives_cannot_claim_unrelated_files() {
    let dir = TempDir::new("claim");
    let cab = |number, previous, next| RawCab { set: 7, number, previous, next }.build("a.txt", b"text");
    dir.write("precious.txt", "precious");
    dir.write("other.cab", RawCab { set: 8, number: 1, previous: None, next: None }.build("b.txt", b"other"));
    for (name, previous, next) in [
        ("next.cab", None, Some("precious.txt")),
        ("previous.cab", Some("precious.txt"), None),
        ("both.cab", Some("precious.txt"), Some("precious.txt")),
        ("stream.cab", None, Some("precious.txt:hidden")),
        // A cabinet as well, but one of another set.
        ("foreign.cab", None, Some("other.cab")),
    ] {
        let path = dir.write(name, cab(0, previous, next));
        let archive = open(&path).unwrap();
        assert_eq!(archive.info.volumes, [path], "{name}");
        // Exactly the case in which the archive would be deleted.
        let outcome = run(&archive, &ExtractOptions::smart(&dir.path("out"))).unwrap();
        assert!(outcome.is_complete() && outcome.files == 1, "{name}: {outcome:?}");
    }

    // Real volumes are still found, but not what the last one of them claims.
    let first = dir.write("set1.cab", cab(0, None, Some("set2.cab")));
    let second = dir.write("set2.cab", cab(1, Some("set1.cab"), Some("precious.txt")));
    assert_eq!(open(&first).unwrap().info.volumes, [first, second]);

    // A virtual disk describes in plain text which files it consists of, and nobody looks into them.
    let extents = "RW 1 FLAT \"precious.txt\" 0\nRW 1 FLAT \"disk-flat.vmdk\" 0\n";
    let text = format!("# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\ncreateType=\"twoGbMaxExtentFlat\"\n\n# Extent description\n{extents}");
    dir.write("disk-flat.vmdk", [0; 512]);
    let disk = dir.write("disk.vmdk", text);
    assert_eq!(open(&disk).unwrap().info.volumes, [disk, dir.path("disk-flat.vmdk")]);
}

/// Files that are only called like volumes of an archive do not belong to it.
#[test]
fn names_alone_do_not_make_volumes() {
    let dir = TempDir::new("no-volumes");
    let archive = dir.write("a.zip", RawZip::default().file("a.txt", "a").build());
    dir.write("a.z01", "something else");
    assert_eq!(open(&archive).unwrap().info.volumes, [archive]);
}

#[test]
fn unreadable_sources_are_reported() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TempDir::new("locked");
    dir.write("in/ok.txt", "ok");
    let locked = dir.write("in/locked.txt", "locked");
    let _hold = fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap();
    for kind in [Kind::Zip, Kind::SevenZip] {
        let options = CreateOptions::new(dir.path(&format!("l.{}", kind.extension())), kind);
        let created = create(&[dir.path("in")], &options, &Arc::default()).unwrap();
        assert_eq!(created.failures.len(), 1, "{kind:?}");
        assert_eq!(created.files, 1, "{kind:?}");
        assert!(created.failures[0].path.ends_with("locked.txt"));
        let names: Vec<_> = open(&created.output).unwrap().info.items.iter().filter(|i| !i.is_dir).map(|i| i.path.clone()).collect();
        assert_eq!(names, ["in/ok.txt"]);
    }
}

/// The name as a Mac writes it, with every syllable taken apart.
fn as_on_a_mac(name: &str) -> String {
    let pieces = |c: char| match c as u32 {
        code @ 0xAC00..=0xD7A3 => {
            let (syllable, last) = ((code - 0xAC00) / 28, (code - 0xAC00) % 28);
            [Some(0x1100 + syllable / 21), Some(0x1161 + syllable % 21), (last > 0).then_some(0x11A7 + last)]
        }
        code => [Some(code), None, None],
    };
    name.chars().flat_map(pieces).flatten().filter_map(char::from_u32).collect()
}

#[test]
fn folders_from_a_mac_are_not_put_into_themselves() {
    assert_eq!(as_on_a_mac("한가.txt"), "\u{1112}\u{1161}\u{11AB}\u{1100}\u{1161}.txt");
    let dir = TempDir::new("mac-folder");
    let mac = |name: &str| as_on_a_mac(name);
    let inside = [mac("내사진/바다.jpg"), mac("내사진/여름/산.jpg")];
    // One that was packed on a Mac, one that somebody added a file to on Windows, and one that is itself called like that.
    let zip = || inside.iter().fold(RawZip::default(), |zip, name| zip.file(name, "data"));
    for (at, (name, zip, extra)) in [("내사진.zip".to_string(), zip(), None), ("내사진.zip".to_string(), zip().file("내사진/강.jpg", "data"), Some("강.jpg")), (mac("내사진.zip"), zip(), None)].into_iter().enumerate() {
        let archive = open(&dir.write(&format!("{at}/{name}"), zip.build())).unwrap();
        // The list keeps the names as they are.
        assert_eq!(archive.info.items[0].path, inside[0]);
        let options = ExtractOptions::smart(&dir.path(&at.to_string()));
        let expected = dir.path(&at.to_string()).join("내사진");
        assert_eq!(preview_output(&archive.info, &options), expected);
        let outcome = run(&archive, &options).unwrap();
        assert!(outcome.is_complete(), "{outcome:?}");
        assert_eq!(outcome.output, expected);
        let files: Vec<_> = extra.into_iter().chain(["바다.jpg", "여름/산.jpg"]).collect();
        assert_eq!(list_files(&outcome.output), files);
    }
}

#[test]
fn names_from_a_mac_and_from_windows_are_kept_apart() {
    let dir = TempDir::new("mac-twice");
    let mac = as_on_a_mac("한글.txt");
    for (name, first, second) in [("a.zip", mac.as_str(), "한글.txt"), ("b.zip", "한글.txt", mac.as_str())] {
        let archive = dir.write(name, RawZip::default().file(first, "1").file(second, "2").build());
        let outcome = smart(&archive).unwrap();
        assert!(outcome.is_complete() && outcome.files == 2, "{outcome:?}");
        assert_eq!(list_files(&outcome.output), ["한글 (2).txt", "한글.txt"]);
        assert_eq!((read(outcome.output.join("한글.txt")), read(outcome.output.join("한글 (2).txt"))), ("1".into(), "2".into()));
    }
    // A link still finds the one that it means.
    let zip = RawZip::default().file("한글.txt", "windows").file(&mac, "mac").link("link.txt", &mac);
    let outcome = smart(&dir.write("c.zip", zip.build())).unwrap();
    assert_eq!(read(outcome.output.join("link.txt")), "mac", "{outcome:?}");
}

#[test]
fn names_from_a_mac_meet_existing_files() {
    let dir = TempDir::new("mac-conflict");
    let archive = open(&dir.write("in/c.zip", RawZip::default().file(&as_on_a_mac("폴더/한글.txt"), "new").build())).unwrap();
    for (policy, expected, names) in [
        (Conflict::KeepBoth, "old", &["폴더/한글 (2).txt", "폴더/한글.txt"][..]),
        (Conflict::Overwrite, "new", &["폴더/한글.txt"]),
        (Conflict::Skip, "old", &["폴더/한글.txt"]),
    ] {
        let out = dir.path(&format!("{policy:?}"));
        let existing = dir.write(&format!("{policy:?}/폴더/한글.txt"), "old");
        let options = flat(&out, policy);
        assert_eq!(find_conflicts(&archive.info, &options).len(), 1, "{policy:?}");
        let outcome = run(&archive, &options).unwrap();
        assert_eq!((read(existing).as_str(), list_files(&out)), (expected, names.iter().map(|n| n.to_string()).collect()), "{policy:?}");
        assert_eq!((outcome.is_complete(), outcome.kept.len()), (policy != Conflict::Skip, (policy == Conflict::Skip) as usize));
        if policy == Conflict::KeepBoth {
            assert_eq!(read(out.join("폴더/한글 (2).txt")), "new");
        }
    }
}

/// Only what comes out of an archive gets other names, not what goes into one.
#[test]
fn archives_keep_names_as_they_are() {
    let dir = TempDir::new("mac-create");
    let (folder, file, added) = (as_on_a_mac("사진"), as_on_a_mac("바다.txt"), as_on_a_mac("산.txt"));
    dir.write(&format!("in/{folder}/{file}"), "1");
    let (new, same) = (dir.write(&format!("new/{added}"), "2"), dir.write("new/바다.txt", "3"));
    for (name, kind) in [("m.zip", Kind::Zip), ("m.7z", Kind::SevenZip)] {
        let path = dir.path(name);
        create(&[dir.path("in").join(&folder)], &CreateOptions::new(path.clone(), kind), &Arc::default()).unwrap();
        let names = || {
            let mut names: Vec<_> = open(&path).unwrap().info.items.iter().filter(|i| !i.is_dir).map(|i| i.path.clone()).collect();
            names.sort();
            names
        };
        assert_eq!(names(), [format!("{folder}/{file}")], "{name}");
        assert_eq!(modify(open(&path).unwrap(), &Default::default(), &[new.clone(), same.clone()], &folder, &[], &Arc::default()).unwrap(), Modified::default());
        let mut expected = vec![format!("{folder}/{file}"), format!("{folder}/{added}"), format!("{folder}/바다.txt")];
        expected.sort();
        assert_eq!(names(), expected, "{name}");
    }
}

/// Whoever does not want to replace anything gets another name.
#[test]
fn a_free_name_takes_nobodys_place() {
    let dir = TempDir::new("free-name");
    for file in ["그림.png", "그림 (2).png", "Sub/A.PNG", "sub/b.png/inner.txt", "subway/c.png", "none"] {
        dir.write(&format!("in/{file}"), file);
    }
    for (name, kind) in [("a.zip", Kind::Zip), ("a.7z", Kind::SevenZip)] {
        let path = dir.path(name);
        create(&["그림.png", "그림 (2).png", "Sub", "subway", "none"].map(|file| dir.path("in").join(file)), &CreateOptions::new(path.clone(), kind), &Arc::default()).unwrap();
        let info = open(&path).unwrap().info.clone();
        let free = |folder: &str, name: &str| free_name_in(&info, folder, name).unwrap();
        assert_eq!([free("", "그림.png"), free("", "a.png"), free("", "NONE")], ["그림 (3).png", "a.png", "NONE (2)"], "{name}");
        // Folders have names as well, and Windows does not care about capitals.
        assert_eq!([free("", "SUB"), free("Sub", "a.png"), free("/sub/", "B.png")], ["SUB (2)", "a (2).png", "B (2).png"], "{name}");
        assert_eq!([free("Sub", "c.png"), free("Sub", "그림.png"), free("nowhere", "a.png")], ["c.png", "그림.png", "a.png"], "{name}");
    }
}

/// Some programs change a name and leave the copy of the old one behind.
#[test]
fn copies_of_names_only_count_if_they_belong_to_them() {
    let dir = TempDir::new("unicode-path");
    let name = b"\xC7\xD1\xB1\xDB.txt";
    let copy = |of: &[u8], text: &str| {
        let data = [&[1][..], &crc32(of).to_le_bytes(), text.as_bytes()].concat();
        [&0x7075u16.to_le_bytes()[..], &(data.len() as u16).to_le_bytes(), &data].concat()
    };
    let (good, stale) = (copy(name, "사본.txt"), copy(b"old.txt", "old.txt"));
    for (at, (extra, page, expected)) in [
        (good.clone(), None, "사본.txt"),
        (stale.clone(), Some(949), "한글.txt"),
        ([&good[..], &stale].concat(), None, "사본.txt"),
        ([&stale[..], &good].concat(), Some(949), "한글.txt"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut zip = RawZip::default().add(RawEntry::new(name, b"kr")).build();
        // The only entry of the list is right before the end record, which has to know how long it is now.
        let end = zip.len() - 22;
        let entry = end - 46 - name.len();
        zip[entry + 30] = extra.len() as u8;
        zip[end + 12] += extra.len() as u8;
        zip.splice(end..end, extra);
        let archive = open(&dir.write(&format!("{at}.zip"), zip)).unwrap();
        assert_eq!((archive.info.code_page, archive.info.items[0].path.as_str()), (page, expected), "{at}");
        assert_eq!(archive.read(0, 100).unwrap(), b"kr");
    }
}
