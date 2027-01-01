//! dz extract: where everything goes, what happens to what is there already, and when the archive may be deleted.

mod common;

use std::fs;

use common::*;

fn write_archive(dir: &TempDir) {
    dir.write("a.zip", RawZip::default().file("x.txt", "new x").file("docs/y.txt", "new y").file("docs/deep/z.txt", "new z").file("Thumbs.db", "junk").build());
}

fn path(dir: &TempDir, name: &str) -> String {
    dir.path(name).to_str().unwrap().replace('/', "\\")
}

#[test]
fn everything_goes_where_it_should() {
    let dir = TempDir::new("cli-extract");
    write_archive(&dir);
    // Nothing is said, so it goes here, into a folder of its own.
    let usual = json(&dir.0, &["extract", "a.zip"]);
    assert_eq!((usual.text("output"), usual.number("files"), usual.number("bytes")), (path(&dir, "a").as_str(), 4, 19));
    assert_eq!(list_files(&dir.path("a")), ["Thumbs.db", "docs/deep/z.txt", "docs/y.txt", "x.txt"]);
    assert!(usual.is_null("archive_removed") && usual.is_null("archive_kept_reason") && dir.path("a.zip").exists());
    let extracted = usual.list("extracted");
    assert!(extracted.len() == 4 && extracted.iter().all(|file| std::path::Path::new(file.text("path")).is_file()));

    let flat = json(&dir.0, &["extract", "a.zip", "-o", "new/flat", "--layout", "flat", "--skip-junk"]);
    assert_eq!((flat.text("output"), flat.number("files")), (path(&dir, "new/flat").as_str(), 3));
    assert_eq!(list_files(&dir.path("new/flat")), ["docs/deep/z.txt", "docs/y.txt", "x.txt"]);

    // This one brings its own folder. Only "subfolder" puts another one around it.
    dir.write("own.zip", RawZip::default().file("own/1.txt", "1").file("own/2.txt", "2").build());
    assert_eq!(json(&dir.0, &["extract", "own.zip", "-o", "smart"]).text("output"), path(&dir, "smart/own"));
    assert_eq!(list_files(&dir.path("smart")), ["own/1.txt", "own/2.txt"]);
    dz(&dir.0, &["extract", "own.zip", "--output=sub", "--layout", "subfolder"]).expect(0);
    assert_eq!(list_files(&dir.path("sub")), ["own/own/1.txt", "own/own/2.txt"]);

    let (events, summary) = dz(&dir.0, &["extract", "a.zip", "-o", "events", "--ndjson"]).expect(0).events();
    let count = |name: &str| events.iter().filter(|event| event.text("event") == name).count();
    assert!(count("entry") == 4 && count("progress") >= 1 && summary.get("extracted").is_none() && summary.number("extracted_total") == 4, "{events:?}");
}

#[test]
fn only_a_part_of_it() {
    let dir = TempDir::new("cli-part");
    write_archive(&dir);
    let extract = |out: &str, args: &[&str]| {
        let value = json(&dir.0, &[&["extract", "a.zip", "--layout", "flat", "-o", out], args].concat());
        (value.number("files"), list_files(&dir.path(out)))
    };
    assert_eq!(extract("1", &["--entry", "docs/y.txt"]), (1, vec!["docs/y.txt".to_string()]));
    // A folder brings everything in it along, by either way.
    assert_eq!(extract("2", &["--entry", "DOCS"]), (2, vec!["docs/deep/z.txt".to_string(), "docs/y.txt".into()]));
    assert_eq!(extract("3", &["--glob", "deep", "--glob", "x.*"]), (2, vec!["docs/deep/z.txt".to_string(), "x.txt".into()]));
    assert_eq!(extract("4", &["--glob", "*.txt", "--entry", "Thumbs.db"]).0, 4);
    for args in [&["--entry", "nope.txt"][..], &["--glob", "*.nope"], &["--entry", "x.txt", "--entry", "nope"]] {
        let value = json(&dir.0, &[&["extract", "a.zip", "-o", "nothing"], args].concat());
        assert_eq!(value.text("error.code"), "ENTRY_NOT_FOUND", "{args:?}");
    }
    assert!(!dir.path("nothing").exists());
}

/// Whoever does not say anything never loses anything.
#[test]
fn what_is_there_stays_unless_somebody_says_otherwise() {
    let dir = TempDir::new("cli-conflict");
    write_archive(&dir);
    dir.write("out/x.txt", "old x");
    dir.write("out/mine.txt", "mine");
    let extract = |args: &[&str]| json(&dir.0, &[&["extract", "a.zip", "-o", "out", "--layout", "flat"], args].concat());
    let before = || (read(dir.path("out/x.txt")), list_files(&dir.path("out")));

    for args in [&[][..], &["--on-conflict", "fail"], &["--dry-run"]] {
        let value = extract(args);
        assert_eq!((value.text("error.code"), value.number("error.exit_code")), ("CONFLICT", 6), "{args:?}");
        assert_eq!((value.list("conflicts"), value.number("conflicts_total")), (&[Value::Text(path(&dir, "out/x.txt"))][..], 1));
        assert_eq!(before(), ("old x".to_string(), vec!["mine.txt".to_string(), "x.txt".into()]), "{args:?}");
    }
    let text = dz(&dir.0, &["extract", "a.zip", "-o", "out", "--layout", "flat"]).expect(6);
    assert!(text.stdout.is_empty() && text.stderr.contains("x.txt") && text.stderr.contains("--on-conflict"), "{}", text.stderr);

    // The one that is there is known to be there, so this is no failure.
    let skipped = extract(&["--on-conflict", "skip"]);
    assert_eq!((skipped.flag("ok"), skipped.number("files"), skipped.texts("kept", "path")), (true, 3, vec!["x.txt".to_string()]));
    assert_eq!((read(dir.path("out/x.txt")), read(dir.path("out/docs/y.txt"))), ("old x".into(), "new y".into()));
    let renamed = extract(&["--on-conflict", "rename"]);
    assert_eq!((renamed.number("files"), read(dir.path("out/x.txt")), read(dir.path("out/x (2).txt"))), (4, "old x".into(), "new x".into()));
    let replaced = extract(&["--on-conflict", "overwrite"]);
    assert_eq!((replaced.number("files"), read(dir.path("out/x.txt")), read(dir.path("out/mine.txt"))), (4, "new x".into(), "mine".into()));
}

/// The folder with the name of the archive is there from the last time.
#[test]
fn a_second_time_is_a_conflict_as_well() {
    let dir = TempDir::new("cli-again");
    write_archive(&dir);
    dir.write("own.zip", RawZip::default().file("own/1.txt", "1").build());
    dir.write("one.zip", RawZip::default().file("one.txt", "1").build());
    // The folder has an entry of its own, and only a single file is in it.
    dir.write("solo.zip", RawZip::default().file("solo/", "").file("solo/file.txt", "1").build());
    dir.write("Deep.zip", RawZip::default().file("deep/", "").file("deep/er/", "").file("deep/er/file.txt", "1").build());
    for (archive, output) in [("a.zip", "out\\a"), ("own.zip", "out\\own"), ("one.zip", "out\\one.txt"), ("solo.zip", "out\\solo"), ("Deep.zip", "out\\deep")] {
        let extract = |policy: &str, more: &[&str]| json(&dir.0, &[&["extract", archive, "-o", "out", "--on-conflict", policy], more].concat());
        assert_eq!(extract("fail", &[]).text("output"), path(&dir, output));
        let files = list_files(&dir.path("out"));
        for more in [&[][..], &["--dry-run"]] {
            let again = extract("fail", more);
            assert_eq!((again.text("error.code"), again.list("conflicts")), ("CONFLICT", &[Value::Text(path(&dir, output))][..]), "{archive}");
        }
        // These two go into the same folder, and not into one within it.
        let skipped = extract("skip", &[]);
        assert_eq!((skipped.flag("ok"), skipped.number("files")), (true, 0), "{archive}: {skipped:?}");
        let replaced = extract("overwrite", &[]);
        assert_eq!((replaced.flag("ok"), replaced.number("files") > 0), (true, true), "{archive}: {replaced:?}");
        assert_eq!(list_files(&dir.path("out")), files, "{archive}");
        let told = extract("rename", &["--dry-run"]).text("output").to_string();
        let renamed = extract("rename", &[]);
        assert!(renamed.text("output").contains(" (2)") && renamed.text("output") == told, "{archive}: {renamed:?}");
    }
}

/// A file where a folder has to be, and the other way round. Nothing can take the place of something so different.
#[test]
fn other_things_in_the_way() {
    let dir = TempDir::new("cli-way");
    write_archive(&dir);
    dir.write("out/docs", "a file");
    for policy in ["fail", "skip", "overwrite", "rename"] {
        let value = json(&dir.0, &["extract", "a.zip", "-o", "out", "--layout", "flat", "--on-conflict", policy]);
        assert_eq!((value.text("error.code"), value.list("conflicts")), ("CONFLICT", &[Value::Text(path(&dir, "out/docs"))][..]), "{policy}");
    }
    assert_eq!(dir.files(), ["a.zip", "out/docs"]);
    dir.write("other/x.txt/precious.txt", "a folder");
    for policy in ["fail", "overwrite"] {
        assert_eq!(json(&dir.0, &["extract", "a.zip", "-o", "other", "--layout", "flat", "--on-conflict", policy]).text("error.code"), "CONFLICT", "{policy}");
    }
    assert_eq!(list_files(&dir.path("other")), ["x.txt/precious.txt"]);
    // The destination itself, and what it is in.
    for output in ["a.zip", "a.zip/deeper"] {
        assert_eq!(json(&dir.0, &["extract", "a.zip", "-o", output]).text("error.code"), "CONFLICT", "{output}");
    }
}

#[test]
fn a_rehearsal_writes_nothing_and_tells_the_truth() {
    let dir = TempDir::new("cli-dry");
    write_archive(&dir);
    for args in [&[][..], &["--layout", "flat"], &["--skip-junk"], &["--glob", "docs/*"], &["--layout", "subfolder", "--entry", "x.txt"]] {
        let extract = |more: &[&str]| json(&dir.0, &[&["extract", "a.zip", "-o", "out"], args, more].concat());
        let told = extract(&["--dry-run"]);
        assert!(told.flag("dry_run") && !dir.path("out").exists() && told.number("free_bytes") > 0, "{args:?}");
        let done = extract(&[]);
        for field in ["output", "files", "bytes"] {
            assert_eq!(told.at(field), done.at(field), "{args:?} {field}");
        }
        assert!(!done.flag("dry_run"));
        fs::remove_dir_all(dir.path("out")).unwrap();
    }
    dir.write("out/x.txt", "old");
    let told = json(&dir.0, &["extract", "a.zip", "-o", "out", "--layout", "flat", "--on-conflict", "skip", "--dry-run"]);
    assert_eq!((told.number("files"), told.number("conflicts_total")), (3, 1));
    assert!(dz(&dir.0, &["extract", "a.zip", "--dry-run"]).expect(0).text().starts_with("Would extract to "));
}

/// What keeps an archive from being deleted is known before, and somebody may want to know it then.
#[test]
fn a_rehearsal_tells_whether_the_archive_would_stay() {
    let dir = TempDir::new("cli-dry-kept");
    write_archive(&dir);
    dir.write("empty.zip", RawZip::default().file("folder/", "").build());
    dir.write("full/x.txt", "old");
    let all = ["x.txt", "docs/y.txt", "docs/deep/z.txt", "Thumbs.db"];
    all.iter().for_each(|name| drop(dir.write(&format!("fuller/{name}"), "old")));
    for (archive, out, policy, code) in [
        ("a.zip", "new", "skip", None), ("a.zip", "full", "overwrite", None), ("a.zip", "full", "rename", None), ("a.zip", "full", "skip", Some("ARCHIVE_KEPT")), ("a.zip", "fuller", "skip", Some("ARCHIVE_KEPT")),
        ("empty.zip", "new", "fail", Some("ARCHIVE_KEPT")), ("a.zip", "full", "fail", Some("CONFLICT")),
    ] {
        for removal in ["--delete-archive", "--recycle-archive"] {
            let args = ["extract", archive, "-o", out, "--layout", "flat", "--on-conflict", policy, "--dry-run"];
            let told = json(&dir.0, &[&args[..], &[removal]].concat());
            assert_eq!(told.get("error").map(|error| error.text("code")), code, "{archive} {out} {policy}: {told:?}");
            assert_eq!(told.is_null("archive_kept_reason"), code != Some("ARCHIVE_KEPT"), "{told:?}");
            // Nobody has asked about the archive here.
            let plain = json(&dir.0, &args);
            assert!(plain.get("archive_kept_reason").is_none() && plain.flag("ok") == (code != Some("CONFLICT")), "{plain:?}");
        }
    }
    // The real run says the same.
    let kept = json(&dir.0, &["extract", "empty.zip", "-o", "new", "--layout", "flat", "--delete-archive"]);
    assert!(kept.text("error.code") == "ARCHIVE_KEPT" && dir.path("empty.zip").exists() && dir.path("a.zip").exists(), "{kept:?}");
}

#[test]
fn part_of_an_archive_is_damaged() {
    let dir = TempDir::new("cli-partial");
    let bad = RawEntry { bad_crc: true, ..RawEntry::new(b"bad.txt", b"something else") };
    dir.write("bad.zip", RawZip::default().file("good.txt", "fine").add(bad).build());
    let value = json(&dir.0, &["extract", "bad.zip", "-o", "out", "--delete-archive"]);
    assert_eq!((value.text("error.code"), value.number("files"), value.texts("failures", "path")), ("PARTIAL", 1, vec![path(&dir, "out/bad/bad.txt")]));
    assert_eq!(read(dir.path("out/bad/good.txt")), "fine");
    // Whatever somebody has asked for, this archive is still needed.
    assert!(value.is_null("archive_removed") && !value.text("archive_kept_reason").is_empty() && dir.path("bad.zip").exists());

    for part in 1..=3 {
        copy_sample(&dir, &format!("volumes.part0{part}.rar"), &format!("v.part0{part}.rar"));
    }
    let missing = json(&dir.0, &["extract", "v.part01.rar", "-o", "volumes"]);
    assert_eq!((missing.text("error.code"), missing.text("error.volume")), ("MISSING_VOLUME", "v.part04.rar"));
    assert!(!dir.path("volumes").exists());
    // What is there can still be saved by whoever insists.
    let saved = json(&dir.0, &["extract", "v.part01.rar", "-o", "volumes", "--glob", "*"]);
    assert!(saved.text("error.code") == "PARTIAL" && saved.number("files") > 0, "{saved:?}");
}

#[test]
fn the_archive_goes_only_when_nobody_can_miss_it() {
    let dir = TempDir::new("cli-delete");
    write_archive(&dir);
    for args in [&["--delete-archive", "--recycle-archive"][..], &["--delete-archive", "--glob", "*"], &["--recycle-archive", "--entry", "x.txt"]] {
        assert_eq!(json(&dir.0, &[&["extract", "a.zip"], args].concat()).text("error.code"), "USAGE", "{args:?}");
    }
    dz(&dir.0, &["extract", "a.zip", "-o", "out", "--delete-archive", "--dry-run"]).expect(0);
    assert!(dir.path("a.zip").exists());
    // One file stayed in there.
    dir.write("some/x.txt", "old");
    let kept = json(&dir.0, &["extract", "a.zip", "-o", "some", "--layout", "flat", "--on-conflict", "skip", "--delete-archive"]);
    assert_eq!((kept.text("error.code"), kept.number("files"), kept.number("error.exit_code")), ("ARCHIVE_KEPT", 3, 8));
    assert!(kept.is_null("archive_removed") && dir.path("a.zip").exists());

    let gone = json(&dir.0, &["extract", "a.zip", "-o", "out", "--delete-archive"]);
    assert_eq!((gone.text("archive_removed"), gone.is_null("archive_kept_reason")), ("deleted", true));
    assert!(!dir.path("a.zip").exists() && list_files(&dir.path("out")).len() == 4);

    // All of the volumes, and nothing else.
    dir.write("src/noise", noise(200_000, 3));
    dz(&dir.0, &["create", "s.zip", "src", "--split", "64K"]).expect(0);
    dir.write("s.zip.txt", "mine");
    assert!(dir.path("s.zip.004").exists());
    dz(&dir.0, &["extract", "s.zip.002", "-o", "volumes", "--delete-archive"]).expect(0);
    let left: Vec<String> = dir.files().into_iter().filter(|name| name.starts_with("s.zip")).collect();
    assert_eq!(left, ["s.zip.txt"]);
    assert!(fs::read(dir.path("volumes/s/src/noise")).unwrap() == noise(200_000, 3));
}

/// What is in a folder of junk without being any stays in the archive, so that one is still needed. The names say so already.
#[test]
fn a_rehearsal_sees_what_would_be_left_out() {
    let dir = TempDir::new("cli-dry-junk");
    for (name, other, is_left_out) in [("important", "__MACOSX/important.txt", true), ("mac", "__MACOSX/._normal.txt", false), ("thumbs", "Thumbs.db", false)] {
        let archive = format!("{name}.zip");
        dir.write(&archive, RawZip::default().file("normal.txt", "x").file(other, "y").build());
        let extract = |more: &[&str]| json(&dir.0, &[&["extract", &archive, "-o", "out", "--delete-archive"], more].concat());
        // Everything comes out without that flag.
        assert!(extract(&["--dry-run"]).flag("ok") && extract(&["--dry-run"]).get("warnings").is_none(), "{name}");
        let (told, done) = (extract(&["--skip-junk", "--dry-run"]), extract(&["--skip-junk"]));
        for value in [&told, &done] {
            assert_eq!(value.get("error").map(|error| error.text("code")), is_left_out.then_some("ARCHIVE_KEPT"), "{name}: {value:?}");
            assert_eq!((value.number("files"), value.get("warnings").is_some()), (1, is_left_out), "{name}: {value:?}");
        }
        assert_eq!(told.at("archive_kept_reason"), done.at("archive_kept_reason"), "{name}");
        assert_eq!(dir.path(&archive).exists(), is_left_out, "{name}");
    }
}

/// With the real Recycle Bin, and nobody is asked anything.
#[test]
fn the_archive_can_go_to_the_bin() {
    let dir = TempDir::new("cli-recycle");
    for is_protected in [false, true] {
        write_archive(&dir);
        if is_protected {
            write_protect(&dir.path("a.zip"));
        }
        let gone = json(&dir.0, &["extract", "a.zip", "-o", "out", "--on-conflict", "overwrite", "--recycle-archive"]);
        // The servers that run the tests after every push may have no bin. Then it stays, and everything below is still true.
        if std::env::var_os("CI").is_some() && gone.get("error").is_some() {
            eprintln!("there is no Recycle Bin here, so it was only tested that the archive stays: {gone:?}");
            assert!(gone.text("error.code") == "ARCHIVE_KEPT" && dir.path("a.zip").exists());
            break;
        }
        assert_eq!((gone.flag("ok"), gone.text("archive_removed"), gone.is_null("archive_kept_reason")), (true, "recycled", true), "{gone:?}");
        // Nothing is left of the other name that it had for a moment.
        assert_eq!(dir.files(), ["out/a/Thumbs.db", "out/a/docs/deep/z.txt", "out/a/docs/y.txt", "out/a/x.txt"]);
    }

    // Somebody is still reading it, so it cannot go. It is not lost either, and it is as it was.
    write_archive(&dir);
    write_protect(&dir.path("a.zip"));
    let busy = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(1).open(dir.path("a.zip")).unwrap()
    };
    let before = fs::read(dir.path("a.zip")).unwrap();
    let kept = json(&dir.0, &["extract", "a.zip", "-o", "again", "--recycle-archive"]);
    assert_eq!((kept.text("error.code"), kept.is_null("archive_removed")), ("ARCHIVE_KEPT", true), "{kept:?}");
    drop(busy);
    assert!(fs::metadata(dir.path("a.zip")).unwrap().permissions().readonly());
    assert!(fs::read(dir.path("a.zip")).unwrap() == before && !dir.files().iter().any(|name| name.contains("~dz")), "{:?}", dir.files());
}

/// Whoever names the wrong file does not lose the archive next to it.
#[test]
fn only_what_was_named_is_extracted_and_deleted() {
    let dir = TempDir::new("cli-other");
    write_archive(&dir);
    dir.write("a.z01", "something else");
    let before = everything(&dir);
    for more in [&["--delete-archive"][..], &["--recycle-archive"], &["--dry-run"], &[]] {
        let value = json(&dir.0, &[&["extract", "a.z01", "-o", "out"], more].concat());
        assert_eq!((value.text("error.code"), value.number("error.exit_code")), ("NOT_ARCHIVE", 3), "{more:?}: {value:?}");
        assert!(everything(&dir) == before, "{more:?}");
    }
    dz(&dir.0, &["extract", "a.zip", "-o", "out", "--delete-archive"]).expect(0);
    assert!(!dir.path("a.zip").exists() && read(dir.path("a.z01")) == "something else");

    // If it really is a volume, any of them will do.
    let [first, last] = spanned_zip();
    dir.write("b.z01", first);
    dir.write("b.zip", last);
    dz(&dir.0, &["extract", "B.Z01", "-o", "volumes", "--delete-archive"]).expect(0);
    assert!(!dir.path("b.z01").exists() && !dir.path("b.zip").exists());
    assert_eq!(list_files(&dir.path("volumes/b")), ["1.txt", "2.txt"]);
}

/// Whatever an archive says, nothing ends up outside of the folder.
#[test]
fn paths_cannot_escape() {
    let dir = TempDir::new("cli-escape");
    dir.write("evil.zip", RawZip::default().file("../../up.txt", "1").file("C:/abs.txt", "2").file("a/../../b.txt", "3").build());
    let value = json(&dir.0, &["extract", "evil.zip", "-o", "deep/out", "--layout", "flat"]);
    let root = path(&dir, "deep/out");
    assert!(value.list("extracted").iter().all(|file| file.text("path").starts_with(&root)), "{value:?}");
    assert!(dir.files().iter().all(|file| file == "evil.zip" || file.starts_with("deep/out/")), "{:?}", dir.files());
}
