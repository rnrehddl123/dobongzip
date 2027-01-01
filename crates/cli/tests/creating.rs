//! dz create and dz rename.

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::Stdio;

use common::*;

#[test]
fn both_formats_hold_what_was_put_into_them() {
    let dir = TempDir::new("cli-create");
    write_source(&dir);
    for (name, more, format) in [
        ("a.zip", &[][..], "zip"), ("a.7z", &["--level", "best", "--threads", "2"], "7z"), ("store.zip", &["--level", "store"], "zip"), ("book.cbz", &[], "zip"), ("no extension", &["--format", "7z"], "7z"),
        ("fast.7z", &["--level", "fast"], "7z"),
    ] {
        let made = json(&dir.0, &[&["create", name, "src", "src/a.txt", "--verify"], more].concat());
        assert_eq!((made.flag("ok"), made.text("format"), made.number("files"), made.flag("verified")), (true, format, 4, true), "{name}: {made:?}");
        assert_eq!(made.number("packed_bytes"), fs::metadata(dir.path(name)).unwrap().len());
        assert_eq!(made.text("output"), dir.path(name).to_str().unwrap());
        assert_eq!(json(&dir.0, &["test", name]).number("intact_files"), 4);
        assert_eq!(dz(&dir.0, &["read", name, "src/docs/b.txt"]).expect(0).stdout, fs::read(dir.path("src/docs/b.txt")).unwrap(), "{name}");
    }
    assert!(json(&dir.0, &["create", "unsure.zip", "src"]).is_null("verified"));
    assert!(fs::metadata(dir.path("store.zip")).unwrap().len() > fs::metadata(dir.path("a.zip")).unwrap().len());
    let (events, summary) = dz(&dir.0, &["create", "events.zip", "src", "--verify", "--ndjson"]).expect(0).events();
    let phases: Vec<&str> = events.iter().map(|event| event.text("phase")).collect();
    assert!(phases.contains(&"create") && phases.contains(&"verify") && summary.number("files") == 3, "{phases:?}");
}

#[test]
fn nonsense_is_noticed_before_anything_is_written() {
    let dir = TempDir::new("cli-nonsense");
    write_source(&dir);
    for (args, code) in [
        (&["a.rar", "src"][..], "USAGE"), (&["a", "src"], "USAGE"), (&["a.zip", "nope"], "FILE_NOT_FOUND"), (&["a.zip", "src", "*.txt"], "FILE_NOT_FOUND"), (&["nope/a.zip", "src"], "FILE_NOT_FOUND"),
        (&["a.zip", "src", "--split", "1K"], "USAGE"), (&["a.zip", "src", "--split", "lots"], "USAGE"), (&["a.zip", "src", "--level", "9"], "USAGE"), (&["a.zip", "src", "--weak-encryption"], "USAGE"),
        (&["a.7z", "src", "--weak-encryption", "--password", "x"], "USAGE"), (&["a.zip", "src", "--password", "암호"], "INVALID_PASSWORD"), (&["src", "src/a.txt", "--format", "zip"], "DESTINATION_EXISTS"),
    ] {
        for more in [&[][..], &["--dry-run"]] {
            let value = json(&dir.0, &[&["create"], args, more].concat());
            assert_eq!(value.text("error.code"), code, "{args:?} {more:?}");
        }
    }
    assert!(dir.files().iter().all(|file| file.starts_with("src/")), "{:?}", dir.files());
    // The other format has nothing against that password.
    dz(&dir.0, &["create", "a.7z", "src", "--password", "암호"]).expect(0);
    dz(&dir.0, &["test", "a.7z", "--password", "암호"]).expect(0);
    dz(&dir.0, &["create", "weak.zip", "src", "--password", "abc", "--weak-encryption"]).expect(0);
    assert!(json(&dir.0, &["list", "weak.zip", "--files-only"]).texts("entries", "method").iter().any(|method| method.contains("ZipCrypto")));
}

#[test]
fn a_rehearsal_counts_and_writes_nothing() {
    let dir = TempDir::new("cli-create-dry");
    write_source(&dir);
    let told = json(&dir.0, &["create", "a.zip", "src", "--dry-run"]);
    assert_eq!((told.flag("dry_run"), told.number("files"), told.number("dirs"), told.flag("exists")), (true, 3, 3, false));
    assert_eq!(told.number("input_bytes"), 14 + 256 + fs::metadata(dir.path("src/docs/b.txt")).unwrap().len());
    assert!(!dir.path("a.zip").exists());
    dir.write("a.zip", "old");
    let taken = json(&dir.0, &["create", "a.zip", "src", "--dry-run"]);
    assert_eq!((taken.text("error.code"), taken.flag("exists"), taken.number("files")), ("DESTINATION_EXISTS", true, 3));
    dz(&dir.0, &["create", "a.zip", "src", "--dry-run", "--overwrite"]).expect(0);
    assert_eq!(read(dir.path("a.zip")), "old");
}

#[test]
fn volumes_are_cut_and_put_together_again() {
    let dir = TempDir::new("cli-split");
    dir.write("src/noise", noise(300_000, 5));
    for format in ["zip", "7z"] {
        let name = format!("s.{format}");
        let made = json(&dir.0, &["create", &name, "src", "--split", "100K", "--verify"]);
        assert_eq!((made.number("split_bytes"), made.number("volumes_total")), (100 << 10, 3), "{made:?}");
        let Value::Text(second) = &made.list("volumes")[1] else { panic!() };
        assert!(second.ends_with(&format!("{name}.002")) && made.text("output").ends_with(".001"));
        assert_eq!(fs::metadata(second).unwrap().len(), 100 << 10);
        assert!(dz(&dir.0, &["read", &format!("{name}.002"), "src/noise", "--max-bytes", "0"]).expect(0).stdout == noise(300_000, 5));
        // Any of the volumes is in the way.
        assert_eq!(json(&dir.0, &["create", &name, "src", "--split", "1M"]).text("error.code"), "DESTINATION_EXISTS");
    }
    // One that fits into a single volume is an archive like any other.
    let small = json(&dir.0, &["create", "small.zip", "src", "--split", "10MiB"]);
    assert!(small.text("output").ends_with("small.zip") && dir.path("small.zip").exists());
}

#[test]
fn an_old_archive_is_only_replaced_by_a_good_one() {
    let dir = TempDir::new("cli-overwrite");
    write_source(&dir);
    dir.write("a.zip", "old");
    let create = |args: &[&str]| json(&dir.0, &[&["create"], args].concat());
    assert_eq!(create(&["a.zip", "src"]).text("error.code"), "DESTINATION_EXISTS");
    assert_eq!(read(dir.path("a.zip")), "old");
    let made = create(&["a.zip", "src", "--overwrite", "--verify"]);
    assert_eq!((made.flag("replaced"), made.text("output"), made.flag("verified")), (true, dir.path("a.zip").to_str().unwrap(), true));
    dz(&dir.0, &["test", "a.zip"]).expect(0);
    assert!(!create(&["new.zip", "src", "--overwrite"]).flag("replaced"));

    // Somebody is writing to one of the files, so it cannot be read.
    let good = fs::read(dir.path("a.zip")).unwrap();
    let busy = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().write(true).share_mode(0).open(dir.path("src/a.txt")).unwrap()
    };
    let refused = create(&["a.zip", "src", "--overwrite"]);
    assert_eq!((refused.text("error.code"), refused.flag("replaced"), refused.list("failures").len()), ("PARTIAL", false, 1), "{refused:?}");
    assert!(fs::read(dir.path("a.zip")).unwrap() == good);
    // Without an old one, half of it is better than nothing, and it is said as well.
    let partial = create(&["partial.zip", "src"]);
    assert_eq!((partial.text("error.code"), partial.number("files")), ("PARTIAL", 2));
    drop(busy);
    // Links are not followed, but that is no reason to keep the old one for ever.
    dir.write("elsewhere/precious.txt", "not in there");
    junction(&dir.path("src").join("link"), &dir.path("elsewhere"));
    let linked = create(&["a.zip", "src", "--overwrite"]);
    assert_eq!((linked.text("error.code"), linked.flag("replaced"), linked.number("files")), ("PARTIAL", true, 3), "{linked:?}");
    assert_eq!(json(&dir.0, &["list", "a.zip", "--glob", "precious*"]).number("matched"), 0);
    fs::remove_dir(dir.path("src/link")).unwrap();

    // One file for many, and many for one.
    dir.write("src/noise", noise(300_000, 5));
    dir.write("s.zip", "old");
    let split = create(&["s.zip", "src", "--split", "100K", "--overwrite"]);
    assert!(split.flag("replaced") && split.number("volumes_total") == 3 && split.list("left_behind").is_empty(), "{split:?}");
    assert!(!dir.path("s.zip").exists());
    let fewer = create(&["s.zip", "src", "--split", "200K", "--overwrite", "--verify"]);
    assert_eq!((fewer.flag("replaced"), fewer.number("volumes_total")), (true, 2));
    let volumes: Vec<String> = dir.files().into_iter().filter(|name| name.starts_with("s.zip")).collect();
    assert_eq!(volumes, ["s.zip.001", "s.zip.002"]);
    dz(&dir.0, &["test", "s.zip.001"]).expect(0);

    // It would be packed into itself.
    dir.write("src/inner.zip", "old");
    for args in [&["src/inner.zip", "src", "--overwrite"][..], &["src/inner.zip", "src/inner.zip", "src/a.txt", "--overwrite"]] {
        assert_eq!(create(args).text("error.code"), "OUTPUT_INSIDE_INPUT", "{args:?}");
    }
    assert_eq!(read(dir.path("src/inner.zip")), "old");
    assert!(!dir.files().iter().any(|name| name.contains("~dz")), "{:?}", dir.files());
}

/// A name says nothing about what a file is. Whatever only looks like a volume of the old archive does not go along with it.
#[test]
fn what_is_only_called_like_a_volume_stays() {
    let dir = TempDir::new("cli-strangers");
    write_source(&dir);
    let old = RawZip::default().file("old.txt", "old").build();
    let create = |args: &[&str]| json(&dir.0, &[&["create"], args].concat());
    dir.write("a.zip", &old);
    dir.write("a.z01", "precious");
    dz(&dir.0, &["create", "a.zip", "src", "--overwrite", "--dry-run"]).expect(0);
    let made = create(&["a.zip", "src", "--overwrite", "--verify"]);
    assert!(made.flag("ok") && made.flag("replaced") && made.list("left_behind").is_empty(), "{made:?}");
    assert_eq!((read(dir.path("a.z01")), json(&dir.0, &["test", "a.zip"]).number("intact_files")), ("precious".to_string(), 3));

    // In the end, the new one is a single file, so nobody is in its way. There may be an old one or not.
    dir.write("a.zip.001", "precious as well");
    for (name, was_there) in [("a.zip", true), ("b.zip", false)] {
        dir.write("b.zip.001", "precious as well");
        let made = create(&[name, "src", "--split", "10M", "--overwrite"]);
        assert_eq!((made.flag("ok"), made.flag("replaced"), made.text("output")), (true, was_there, dir.path(name).to_str().unwrap()), "{made:?}");
        assert_eq!(read(dir.path(&format!("{name}.001"))), "precious as well");
    }
    // Another archive that is complete in itself has nothing to do with it either.
    dir.write("src/noise", noise(300_000, 5));
    create(&["c.zip", "src", "--split", "100K"]);
    dir.write("c.zip", &old);
    let volumes = || everything(&dir).into_iter().filter(|(name, _)| name.starts_with("c.zip.")).collect::<Vec<_>>();
    let before = volumes();
    let single = create(&["c.zip", "src", "--split", "10M", "--overwrite"]);
    assert!(single.flag("ok") && single.number("volumes_total") == 1 && before.len() == 3 && volumes() == before, "{single:?}");
    assert!(!dir.files().iter().any(|name| name.contains("~dz")), "{:?}", dir.files());
}

/// Before anything is moved or deleted, everything has to be clear.
#[test]
fn in_doubt_nothing_is_replaced() {
    let dir = TempDir::new("cli-doubt");
    write_source(&dir);
    dir.write("src/noise", noise(300_000, 5));
    let old = RawZip::default().file("old.txt", "old").build();
    let refused = |args: &[&str], code: &str, knows_before: bool| {
        let before = everything(&dir);
        for more in [&["--dry-run"][..], &[]] {
            let value = json(&dir.0, &[&["create"], args, &["src", "--overwrite"], more].concat());
            let expected = if knows_before || more.is_empty() { Some(&Value::Text(code.into())) } else { None };
            assert_eq!(value.get("error").map(|error| error.at("code")), expected, "{args:?} {more:?}: {value:?}");
            assert!(everything(&dir) == before, "{args:?} {more:?}: {:?}", dir.files());
        }
    };
    // Three volumes have no room next to this. How many it will be is only known at the end.
    dir.write("a.zip.001", "precious");
    refused(&["a.zip", "--split", "100K"], "DESTINATION_EXISTS", false);
    dir.write("a.zip", &old);
    refused(&["a.zip", "--split", "100K"], "DESTINATION_EXISTS", false);
    // Right behind the last volume, it would look like one more of them.
    dir.write("b.zip", &old);
    dir.write("b.zip.004", "precious");
    refused(&["b.zip", "--split", "100K"], "DESTINATION_EXISTS", false);
    // Without its first volumes, the end of an archive is no archive, and neither is half of one.
    dir.write("c.zip", "the end");
    dir.write("c.z01", "the beginning");
    refused(&["c.zip"], "NOT_CHANGEABLE", true);
    json(&dir.0, &["create", "d.zip", "src", "--split", "100K"]);
    fs::remove_file(dir.path("d.zip.002")).unwrap();
    refused(&["d.zip", "--split", "100K"], "NOT_CHANGEABLE", true);
    // The first volume is complete without the other one.
    dir.write("e.zip.001", &old);
    dir.write("e.zip.002", "precious");
    refused(&["e.zip", "--split", "100K"], "NOT_CHANGEABLE", true);
}

/// One archive in a single file, and another one in volumes. Nobody has said that both of them may go.
#[test]
fn two_archives_do_not_make_room_for_one() {
    let dir = TempDir::new("cli-two");
    write_source(&dir);
    dir.write("src/noise", noise(300_000, 5));
    dz(&dir.0, &["create", "c.zip", "src", "--split", "100K"]).expect(0);
    dir.write("c.zip", RawZip::default().file("old.txt", "old").build());
    // Each of them is complete.
    assert_eq!((json(&dir.0, &["test", "c.zip"]).number("intact_files"), json(&dir.0, &["test", "c.zip.001"]).number("intact_files")), (1, 4));
    let before = everything(&dir);
    for more in [&[][..], &["--verify"]] {
        let refused = json(&dir.0, &[&["create", "c.zip", "src", "--split", "100K", "--overwrite"], more].concat());
        assert_eq!((refused.text("error.code"), refused.number("error.exit_code")), ("DESTINATION_EXISTS", 6), "{refused:?}");
        assert!(refused.text("error.message").contains("two different archives") && refused.text("error.path").ends_with("c.zip.001"), "{refused:?}");
        // Not a single byte has changed, and nothing of the new one is left.
        assert!(everything(&dir) == before, "{:?}", dir.files());
    }
    // As soon as one of them is gone, it is clear what is meant.
    fs::remove_file(dir.path("c.zip")).unwrap();
    let made = json(&dir.0, &["create", "c.zip", "src", "--split", "100K", "--overwrite"]);
    assert!(made.flag("replaced") && made.number("volumes_total") == 3 && made.list("left_behind").is_empty(), "{made:?}");
}

/// Something has the name of a later volume, and nothing that of the first one. The archive does not get another name for that without a word.
#[test]
fn a_later_volume_is_in_the_way_as_well() {
    let dir = TempDir::new("cli-later");
    dir.write("src/noise", noise(300_000, 5));
    for (number, is_in_the_way) in [(2, true), (3, true), (4, true), (5, false)] {
        let (name, stranger) = (format!("{number}.zip"), format!("{number}.zip.{number:03}"));
        dir.write(&stranger, "precious");
        let before = everything(&dir);
        for more in [&[][..], &["--overwrite"]] {
            let made = json(&dir.0, &[&["create", &name, "src", "--split", "100K"], more].concat());
            if is_in_the_way {
                assert_eq!((made.text("error.code"), made.text("error.path")), ("DESTINATION_EXISTS", dir.path(&stranger).to_str().unwrap()), "{made:?}");
                assert!(everything(&dir) == before, "{:?}", dir.files());
            } else {
                // There is a gap in front of it, so nobody would take it for a part of the archive.
                assert!(made.flag("ok") && made.text("output").ends_with("5.zip.001") && made.flag("replaced") == more.contains(&"--overwrite"), "{made:?}");
            }
        }
        assert_eq!(read(dir.path(&stranger)), "precious");
    }
    // A single file has nothing to do with any of them.
    let single = json(&dir.0, &["create", "2.zip", "src", "--split", "10M"]);
    assert!(single.flag("ok") && single.text("output").ends_with("\\2.zip") && read(dir.path("2.zip.002")) == "precious", "{single:?}");
    assert!(!dir.files().iter().any(|name| name.contains("~dz") || name.contains(" (2)")), "{:?}", dir.files());
}

/// The new one is called like a volume of something else, so nobody can open it again. That is an answer like any other.
#[test]
fn checking_can_go_wrong_in_its_own_way() {
    let dir = TempDir::new("cli-verify");
    write_source(&dir);
    dir.write("a.zip.001", RawZip::default().file("old.txt", "old").build());
    let before = everything(&dir);
    let value = json(&dir.0, &["create", "a.zip.003", "src", "--format", "zip", "--verify"]);
    assert_eq!((value.text("error.code"), value.text("error.volume")), ("MISSING_VOLUME", "a.zip.002"), "{value:?}");
    assert!(everything(&dir) == before, "{:?}", dir.files());
}

/// These really are volumes of the same archive, so all of them go.
#[test]
fn a_split_archive_is_replaced_as_a_whole() {
    let dir = TempDir::new("cli-spanned");
    write_source(&dir);
    let [first, last] = spanned_zip();
    dir.write("a.z01", first);
    dir.write("a.zip", last);
    assert_eq!(json(&dir.0, &["test", "a.z01"]).number("intact_files"), 2);
    let told = json(&dir.0, &["create", "a.zip", "src", "--dry-run"]);
    assert_eq!(told.text("error.code"), "DESTINATION_EXISTS");
    let made = json(&dir.0, &["create", "a.zip", "src", "--overwrite"]);
    assert!(made.flag("ok") && made.flag("replaced") && made.list("left_behind").is_empty(), "{made:?}");
    let left: Vec<String> = dir.files().into_iter().filter(|name| !name.starts_with("src/")).collect();
    assert_eq!((left, json(&dir.0, &["test", "a.zip"]).number("intact_files")), (vec!["a.zip".to_string()], 3));
}

/// Ctrl+C in the middle of it. Nothing of it stays.
#[test]
fn half_an_archive_is_no_archive() {
    use windows::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    let dir = TempDir::new("cli-cancel");
    let large: Vec<u8> = noise(1 << 20, 9).iter().cycle().take(200 << 20).enumerate().map(|(at, byte)| byte ^ (at >> 20) as u8).collect();
    dir.write("large.bin", &large);
    let mut command = command(&dir.0, &["create", "a.7z", "large.bin", "--level", "best", "--threads", "1", "--ndjson"]);
    let mut child = command.creation_flags(CREATE_NEW_PROCESS_GROUP).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = Value::parse(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!((first.text("event"), first.text("phase")), ("progress", "create"));
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) }.is_err() {
        // Without a console, nobody can press anything.
        child.kill().unwrap();
        child.wait().unwrap();
        eprintln!("there is no console, so this was not tested");
        return;
    }
    let last = Value::parse(&lines.last().unwrap().unwrap()).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!((last.text("event"), last.text("error.code"), last.flag("error.retryable")), ("summary", "CANCELLED", true));
    assert_eq!(dir.files(), ["large.bin"]);
}

// ---- rename ----

#[test]
fn something_in_an_archive_gets_another_name() {
    let dir = TempDir::new("cli-rename");
    for archive in ["a.zip", "a.7z"] {
        pack(&dir, archive, &[]);
        let rename = |args: &[&str]| json(&dir.0, &[&["rename", archive], args].concat());
        let paths = || json(&dir.0, &["list", archive, "--files-only"]).texts("entries", "path");
        let before = fs::read(dir.path(archive)).unwrap();

        let told = rename(&["src/a.txt", "새 이름.txt", "--dry-run"]);
        assert_eq!((told.flag("dry_run"), told.flag("changed"), told.text("new_path")), (true, false, "src/새 이름.txt"));
        for (args, code) in [
            (["src/a.txt", "docs"], "NAME_TAKEN"), (["src/a.txt", "a/b.txt"], "INVALID_NAME"), (["src/a.txt", "a?.txt"], "INVALID_NAME"), (["src/a.txt", "con"], "INVALID_NAME"),
            (["src/nope.txt", "b.txt"], "ENTRY_NOT_FOUND"), (["src/a.txt/", "b"], "ENTRY_NOT_FOUND"),
        ] {
            for more in [&[][..], &["--dry-run"]] {
                assert_eq!(rename(&[&args[..], more].concat()).text("error.code"), code, "{archive} {args:?} {more:?}");
            }
        }
        assert!(fs::read(dir.path(archive)).unwrap() == before, "{archive}");

        let done = rename(&["src/a.txt", "새 이름.txt"]);
        assert_eq!((done.flag("changed"), done.number("entries"), done.text("old_path")), (true, 1, "src/a.txt"));
        let folder = rename(&["src/docs/", "papers"]);
        assert_eq!((folder.flag("is_dir"), folder.text("new_path"), folder.number("entries")), (true, "src/papers", 3));
        let mut files = paths();
        files.sort();
        assert_eq!(files, ["src/papers/b.txt", "src/papers/c.bin", "src/새 이름.txt"], "{archive}");
        assert_eq!(dz(&dir.0, &["read", archive, "src/새 이름.txt"]).expect(0).stdout, b"one\ntwo\nthree\n");
        dz(&dir.0, &["test", archive]).expect(0);
        // Only its capital letters, and then nothing at all.
        assert!(rename(&["src/papers", "Papers"]).flag("changed"));
        assert!(!rename(&["src/Papers", "Papers"]).flag("changed"));
    }
}

/// Whoever names the wrong file does not mean the archive next to it.
#[test]
fn only_what_was_named_is_changed() {
    let dir = TempDir::new("cli-rename-other");
    dir.write("a.zip", RawZip::default().file("old.txt", "old").build());
    dir.write("a.z01", "something else");
    let before = everything(&dir);
    for more in [&[][..], &["--dry-run"]] {
        let value = json(&dir.0, &[&["rename", "a.z01", "old.txt", "new.txt"], more].concat());
        assert_eq!((value.text("error.code"), value.number("error.exit_code")), ("NOT_ARCHIVE", 3), "{value:?}");
        assert!(value.text("error.hint").contains("a.zip"));
    }
    assert!(everything(&dir) == before);
    assert!(json(&dir.0, &["rename", "a.zip", "old.txt", "new.txt"]).flag("changed"));
}

#[test]
fn not_every_archive_can_be_changed() {
    let dir = TempDir::new("cli-fixed");
    dir.write("a.tar", [tar_entry("a.txt", b'0', "", b"abc"), vec![0; 1024]].concat());
    assert_eq!(json(&dir.0, &["rename", "a.tar", "a.txt", "b.txt"]).text("error.code"), "UNSUPPORTED_FORMAT");
    dir.write("src/noise", noise(300_000, 5));
    dz(&dir.0, &["create", "s.zip", "src", "--split", "100K"]).expect(0);
    assert_eq!(json(&dir.0, &["rename", "s.zip.001", "src/noise", "b"]).text("error.code"), "NOT_CHANGEABLE");
    let zip = dir.write("fixed.zip", RawZip::default().file("a.txt", "1").file("b.txt", "1").file("b.txt", "2").build());
    assert_eq!(json(&dir.0, &["rename", "fixed.zip", "b.txt", "c.txt"]).text("error.code"), "ENTRY_AMBIGUOUS");
    write_protect(&zip);
    assert_eq!(json(&dir.0, &["rename", "fixed.zip", "a.txt", "c.txt", "--dry-run"]).text("error.code"), "NOT_CHANGEABLE");
}
