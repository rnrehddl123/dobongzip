//! Commands that only look: info, list, read and test. Also everything about passwords.

mod common;

use std::process::Stdio;
use std::time::{Duration, Instant};

use common::*;

#[test]
fn info_is_about_the_whole() {
    let dir = TempDir::new("cli-info");
    pack(&dir, "a.zip", &[]);
    let info = json(&dir.0, &["info", "a.zip"]);
    assert_eq!((info.text("format"), info.number("files"), info.number("dirs"), info.number("encrypted_files")), ("zip", 3, 3, 0));
    let size = |name: &str| std::fs::metadata(dir.path(name)).unwrap().len();
    assert_eq!(info.number("unpacked_bytes"), size("src/a.txt") + size("src/docs/b.txt") + size("src/docs/c.bin"));
    assert_eq!(info.number("packed_bytes"), size("a.zip"));
    let Value::Number(ratio) = info.at("compression_ratio") else { panic!() };
    assert!((ratio - size("a.zip") as f64 / info.number("unpacked_bytes") as f64).abs() < 0.001);
    assert!(info.flag("random_access") && !info.flag("solid") && !info.flag("encrypted") && !info.flag("split") && info.is_null("codepage") && info.is_null("missing_volume"));
    assert_eq!(info.text("archive"), dir.path("a.zip").to_str().unwrap());
    assert_eq!(info.texts("volumes", "path"), [dir.path("a.zip").to_str().unwrap()]);

    // A set of volumes, whichever of them was named.
    for part in 1..=4 {
        copy_sample(&dir, &format!("volumes.part0{part}.rar"), &format!("v.part0{part}.rar"));
    }
    let info = json(&dir.0, &["info", "v.part03.rar"]);
    assert_eq!((info.flag("split"), info.number("volumes_total"), info.flag("solid"), info.text("handler")), (true, 4, true, "Rar5"));
    assert!(info.text("archive").ends_with("v.part01.rar"));
    std::fs::remove_file(dir.path("v.part04.rar")).unwrap();
    let info = json(&dir.0, &["info", "v.part01.rar"]);
    assert_eq!((info.text("missing_volume"), info.list("defects").len()), ("v.part04.rar", 1));

    // Without a list, it has to be unpacked, but nothing of that can be seen.
    dir.write("t.tar.gz", gzip(&[tar_entry("x/a.txt", b'0', "", b"abc"), vec![0; 1024]].concat()));
    let info = json(&dir.0, &["info", "t.tar.gz"]);
    assert_eq!((info.text("format"), info.text("handler"), info.number("files")), ("tar.gz", "tar", 1));
    assert!(dz(&dir.0, &["info", "t.tar.gz"]).expect(0).text().contains("Format: tar.gz"));
}

/// Something that is only called like a volume of the archive next to it is still not that archive.
#[test]
fn another_archive_is_no_answer() {
    let dir = TempDir::new("cli-other-archive");
    dir.write("a.zip", RawZip::default().file("a.txt", "a").build());
    dir.write("a.z01", "something else");
    for args in [&["info", "a.z01"][..], &["list", "a.z01"], &["read", "a.z01", "a.txt"], &["test", "a.z01"], &["search", "a.z01", "a"]] {
        let value = json(&dir.0, args);
        assert_eq!((value.text("error.code"), value.number("error.exit_code")), ("NOT_ARCHIVE", 3), "{args:?}: {value:?}");
    }
    dz(&dir.0, &["info", "a.zip"]).expect(0);
    // However somebody writes it, it is the same file.
    let [first, last] = spanned_zip();
    dir.write("b.z01", first);
    dir.write("b.zip", last);
    for name in ["b.zip", "b.z01", "B.Z01", ".\\b.z01"] {
        assert_eq!(json(&dir.0, &["info", name]).number("volumes_total"), 2, "{name}");
        assert_eq!(json(&dir.0, &["search", name, "1.txt"]).number("matched"), 1, "{name}");
    }
}

/// The first file is an archive that is complete in itself, and next to it is something with the name of its second volume.
#[test]
fn a_second_volume_has_to_be_one() {
    let dir = TempDir::new("cli-second");
    let one = |name: &str| RawZip::default().file(name, "from the first").build();
    for (archive, rest) in [("letter.zip", b"a letter to somebody".to_vec()), ("other.zip", one("b.txt")), ("zeros.zip", vec![0; 700])] {
        let (first, second) = (format!("{archive}.001"), format!("{archive}.002"));
        dir.write(&first, one("a.txt"));
        dir.write(&second, rest);
        dir.write("out/a.txt", "mine");
        let before = everything(&dir);
        for args in [
            &["info", &second][..], &["list", &second], &["read", &second, "a.txt"], &["test", &second], &["search", &second, "a"], &["rename", &second, "a.txt", "c.txt"],
            &["extract", &second, "-o", "out", "--layout", "flat", "--on-conflict", "overwrite"], &["extract", &second, "-o", "out", "--layout", "flat", "--on-conflict", "overwrite", "--delete-archive"],
        ] {
            let value = json(&dir.0, args);
            assert_eq!((value.text("error.code"), value.number("error.exit_code")), ("NOT_ARCHIVE", 3), "{args:?}: {value:?}");
            assert!(args[0] == "search" || value.text("error.hint").contains(&first), "{value:?}");
        }
        assert!(everything(&dir) == before, "{archive}");
        // Whoever names the first one gets what is in there.
        assert_eq!(json(&dir.0, &["list", &first]).texts("entries", "path"), ["a.txt"]);
        assert_eq!(json(&dir.0, &["search", &first, "a"]).number("matched"), 1);
        assert_eq!(dz(&dir.0, &["read", &first.to_uppercase(), "a.txt"]).expect(0).stdout, b"from the first");
    }
    // If it really is a volume, any of them will do, as long as nothing else looks like the next one.
    dir.write("src/noise", noise(200_000, 3));
    dz(&dir.0, &["create", "s.zip", "src", "--split", "100K"]).expect(0);
    assert_eq!(json(&dir.0, &["list", "s.zip.002"]).number("total"), 2);
    dir.write("s.zip.003", "a letter");
    assert_eq!(json(&dir.0, &["list", "s.zip.002"]).text("error.code"), "NOT_ARCHIVE");
}

/// 7-Zip knows the list, but not how this file is compressed.
#[test]
fn some_files_cannot_be_read_by_anybody_here() {
    let dir = TempDir::new("cli-method");
    let mut zip = RawZip::default().file("a.txt", "abc").build();
    let list = 30 + 5 + 3;
    (zip[8], zip[list + 10]) = (123, 123);
    dir.write("a.zip", zip);
    let value = json(&dir.0, &["read", "a.zip", "a.txt"]);
    assert_eq!((value.text("error.code"), value.number("error.exit_code")), ("UNSUPPORTED_FORMAT", 3), "{value:?}");
}

#[test]
fn a_list_is_as_long_as_somebody_wants_it() {
    let dir = TempDir::new("cli-list");
    let mut zip = RawZip::default().file("docs/", "").file("docs/readme.MD", "12345").file("docs/deep/a.txt", "1").file("b.txt", "123");
    for number in 0..300 {
        zip = zip.file(&format!("many/{number:03}.dat"), "");
    }
    dir.write("a.zip", zip.build());
    let list = |args: &[&str]| json(&dir.0, &[&["list", "a.zip"], args].concat());
    let paths = |args: &[&str]| list(args).texts("entries", "path");

    let usual = list(&[]);
    assert_eq!((usual.number("total"), usual.number("matched"), usual.number("returned")), (304, 304, 200));
    assert_eq!((usual.flag("truncated"), usual.number("next_offset")), (true, 200));
    // Page by page, everything comes exactly once.
    let (mut all, mut offset) = (Vec::new(), 0);
    loop {
        let page = list(&["--limit", "90", "--offset", &offset.to_string()]);
        all.extend(page.texts("entries", "path"));
        if !page.flag("truncated") {
            assert!(page.is_null("next_offset"));
            break;
        }
        offset = page.number("next_offset");
    }
    assert_eq!(all, paths(&["--limit", "0"]));
    assert_eq!((all.len(), all[1].as_str()), (304, "docs/readme.MD"));
    let beyond = list(&["--offset", "9999"]);
    assert_eq!((beyond.number("returned"), beyond.number("matched"), beyond.flag("truncated")), (0, 304, false));

    assert_eq!(paths(&["--glob", "*.md"]), ["docs/readme.MD"]);
    assert_eq!(paths(&["--glob", "docs/*"]), ["docs/readme.MD", "docs/deep/a.txt"]);
    assert_eq!(paths(&["--glob", "*.txt", "--glob", "29?.dat", "--sort", "name"]).len(), 12);
    assert_eq!(paths(&["--dir", "docs"]), ["docs/readme.MD", "docs/deep/a.txt"]);
    assert_eq!(paths(&["--dir", "DOCS\\deep\\"]), ["docs/deep/a.txt"]);
    assert_eq!(list(&["--dir", "nope"]).text("error.code"), "ENTRY_NOT_FOUND");
    assert_eq!(list(&["--glob", "*.nope"]).number("matched"), 0);
    assert_eq!(paths(&["--dirs-only"]), ["docs"]);
    assert_eq!(list(&["--files-only"]).number("matched"), 303);
    assert_eq!(paths(&["--sort", "size", "--reverse", "--limit", "3"]), ["docs/readme.MD", "b.txt", "docs/deep/a.txt"]);
    assert_eq!(paths(&["--sort", "name", "--files-only", "--limit", "2"]), ["b.txt", "docs/deep/a.txt"]);

    let entry = &list(&["--glob", "b.txt"]).list("entries")[0].clone();
    assert_eq!((entry.number("size"), entry.text("crc"), entry.text("method"), entry.flag("encrypted"), entry.flag("is_dir")), (3, "884863d2", "Store", false, false));
    assert!(entry.text("modified").starts_with("2024-12-2") && entry.text("modified").ends_with("00:00Z"), "{entry:?}");
    // People hear about the rest without it being in the way of the list.
    let text = dz(&dir.0, &["list", "a.zip", "--limit", "2"]).expect(0);
    assert!(text.text().lines().count() == 2 && text.stderr.contains("304"), "{}", text.stderr);
}

/// What an archive calls its files is up to whoever has made it.
#[test]
fn names_cannot_do_any_harm() {
    let dir = TempDir::new("cli-names");
    dir.write("a.zip", RawZip::default().file("a\u{1b}[31m\u{202e}gpj.exe", "x").file("line\u{2028}end.txt", "y").build());
    let text = dz(&dir.0, &["list", "a.zip"]).expect(0);
    assert!(!text.text().contains(['\u{1b}', '\u{202e}']) && text.text().contains("\\u{1b}[31m\\u{202e}gpj.exe"), "{}", text.text());
    let run = dz(&dir.0, &["list", "a.zip", "--json"]);
    assert!(!run.text().contains(['\u{1b}', '\u{202e}', '\u{2028}']));
    assert_eq!(run.json().texts("entries", "path"), ["a\u{1b}[31m\u{202e}gpj.exe", "line\u{2028}end.txt"]);

    // "도봉.txt" as Korean programs have written it for a long time.
    let name = b"\xB5\xB5\xBA\xC0.txt";
    dir.write("old.zip", RawZip::default().add(RawEntry::new(name, b"x")).build());
    assert_eq!(json(&dir.0, &["list", "old.zip", "--codepage", "cp949"]).texts("entries", "path"), ["도봉.txt"]);
    assert_eq!(json(&dir.0, &["info", "old.zip", "--codepage", "949"]).number("codepage"), 949);
    assert_ne!(json(&dir.0, &["list", "old.zip", "--codepage", "932"]).texts("entries", "path"), ["도봉.txt"]);
    assert_eq!(dz(&dir.0, &["read", "old.zip", "도봉.txt", "--codepage", "euc-kr"]).expect(0).stdout, b"x");
}

#[test]
fn a_single_file_is_read_as_it_is() {
    let dir = TempDir::new("cli-read");
    pack(&dir, "a.zip", &[]);
    pack(&dir, "a.7z", &[]);
    for archive in ["a.zip", "a.7z"] {
        for file in ["src/a.txt", "src/docs/b.txt", "src/docs/c.bin"] {
            assert!(dz(&dir.0, &["read", archive, file]).expect(0).stdout == std::fs::read(dir.path(file)).unwrap(), "{archive} {file}");
        }
        // Not everybody types it exactly as it is.
        assert_eq!(dz(&dir.0, &["read", archive, "SRC\\a.TXT"]).expect(0).stdout, b"one\ntwo\nthree\n");
        let text = json(&dir.0, &["read", archive, "src/a.txt"]);
        assert_eq!((text.text("content"), text.text("encoding"), text.flag("truncated"), text.number("bytes_read"), text.number("size")), ("one\ntwo\nthree\n", "utf8", false, 14, 14));
        let binary = json(&dir.0, &["read", archive, "src/docs/c.bin", "--offset", "250"]);
        assert_eq!((binary.text("content"), binary.text("encoding"), binary.number("offset")), ("+vv8/f7/", "base64", 250));
    }
    let read = |args: &[&str]| json(&dir.0, &[&["read", "a.zip"], args].concat());
    assert_eq!(read(&["src/a.txt", "--encoding", "base64"]).text("content"), "b25lCnR3bwp0aHJlZQo=");
    assert!(read(&["src/docs/c.bin", "--encoding", "utf8"]).flag("lossy"));
    let lines = read(&["src/a.txt", "--head-lines", "2"]);
    assert_eq!((lines.text("content"), lines.flag("truncated"), lines.number("next_offset")), ("one\ntwo\n", true, 8));
    // A syllable has three bytes, and nobody gets a part of one.
    let cut = read(&["src/docs/b.txt", "--max-bytes", "8"]);
    assert_eq!((cut.text("content"), cut.number("bytes_read"), cut.number("next_offset"), cut.flag("truncated")), ("도봉", 6, 6, true));
    let next = read(&["src/docs/b.txt", "--max-bytes", "6", "--offset", "6"]);
    assert_eq!(next.text("content"), "산에");

    let (events, summary) = dz(&dir.0, &["read", "a.zip", "src/a.txt", "--ndjson"]).expect(0).events();
    assert_eq!((events.len(), events[0].text("event"), events[0].text("content"), summary.get("content")), (1, "content", "one\ntwo\nthree\n", None));

    assert_eq!(read(&["src/docs"]).text("error.code"), "ENTRY_IS_FOLDER");
    let missing = read(&["docs/b.md"]);
    assert_eq!((missing.text("error.code"), missing.list("error.similar")), ("ENTRY_NOT_FOUND", &[Value::Text("src/docs/b.txt".into())][..]));
    assert!(dz(&dir.0, &["read", "a.zip", "nope"]).expect(3).stdout.is_empty());
}

#[test]
fn nobody_gets_more_than_they_can_take() {
    let dir = TempDir::new("cli-large");
    let large: Vec<u8> = (0..400_000).flat_map(|i: u32| format!("{i}\n").into_bytes()).collect();
    dir.write("src/large.txt", &large);
    for archive in ["a.zip", "a.7z"] {
        dz(&dir.0, &["create", archive, "src"]).expect(0);
        // Without a word about how much it may be, nothing at all comes out, and that is an error.
        let refused = dz(&dir.0, &["read", archive, "src/large.txt"]).expect(2);
        assert!(refused.stdout.is_empty() && refused.stderr.contains("[OUTPUT_TOO_LARGE]") && refused.stderr.contains("--max-bytes"), "{}", refused.stderr);
        assert!(dz(&dir.0, &["read", archive, "src/large.txt", "--max-bytes", "0"]).expect(0).stdout == large);
        let start = dz(&dir.0, &["read", archive, "src/large.txt", "--max-bytes", "2M"]).expect(0);
        assert!(start.stdout == large[..2 << 20] && start.stderr.contains("--offset 2097152"), "{}", start.stderr);
        assert_eq!(dz(&dir.0, &["read", archive, "src/large.txt", "--head-lines", "3"]).expect(0).stdout, b"0\n1\n2\n");
        let rest = dz(&dir.0, &["read", archive, "src/large.txt", "--offset", "2600000"]).expect(0);
        assert!(rest.stdout == large[2_600_000..] && rest.stderr.is_empty());
        let value = json(&dir.0, &["read", archive, "src/large.txt"]);
        assert_eq!((value.number("bytes_read"), value.number("size"), value.flag("truncated")), (64 << 10, large.len() as u64, true));
    }
}

#[test]
fn not_everything_with_a_name_is_a_file() {
    let dir = TempDir::new("cli-odd");
    dir.write("twice.zip", RawZip::default().file("a.txt", "1").file("a.txt", "22").file("B.txt", "x").file("b.txt", "y").file("c", "file").file("c/d.txt", "z").build());
    let twice = json(&dir.0, &["read", "twice.zip", "a.txt"]);
    assert_eq!((twice.text("error.code"), twice.list("error.candidates").len()), ("ENTRY_AMBIGUOUS", 2));
    // As it is written, there is only one of these.
    assert_eq!(dz(&dir.0, &["read", "twice.zip", "B.txt"]).expect(0).stdout, b"x");
    assert_eq!(dz(&dir.0, &["read", "twice.zip", "c"]).expect(0).stdout, b"file");
    assert_eq!(json(&dir.0, &["read", "twice.zip", "c/"]).text("error.code"), "ENTRY_IS_FOLDER");

    dir.write("links.tar", [tar_entry("a.txt", b'0', "", b"abc"), tar_entry("hard", b'1', "a.txt", b""), tar_entry("soft", b'2', "a.txt", b""), vec![0; 1024]].concat());
    for (name, kind) in [("hard", "hard"), ("soft", "symbolic")] {
        let link = json(&dir.0, &["read", "links.tar", name]);
        assert_eq!((link.text("error.code"), link.text("error.link.kind"), link.text("error.link.target")), ("ENTRY_IS_LINK", kind, "a.txt"));
    }
    let list = json(&dir.0, &["list", "links.tar", "--glob", "soft"]);
    assert_eq!(list.list("entries")[0].text("link.target"), "a.txt");
    // In front of some paths, there is something that nobody types.
    dir.write("dots.tar", [tar_entry("./a/b.txt", b'0', "", b"abc"), vec![0; 1024]].concat());
    assert_eq!(dz(&dir.0, &["read", "dots.tar", "a/b.txt"]).expect(0).stdout, b"abc");

    // A tar in something else is decompressed for this, without a trace on the disk.
    dir.write("t.tar.gz", gzip(&[tar_entry("x/a.txt", b'0', "", b"abc"), vec![0; 1024]].concat()));
    assert_eq!(dz(&dir.0, &["read", "t.tar.gz", "x/a.txt"]).expect(0).stdout, b"abc");
    dir.write("single.txt.gz", gzip(b"only one"));
    assert_eq!(dz(&dir.0, &["read", "single.txt.gz", "single.txt"]).expect(0).stdout, b"only one");
}

#[test]
fn damage_is_found() {
    let dir = TempDir::new("cli-damage");
    let bad = RawEntry { bad_crc: true, ..RawEntry::new(b"bad.txt", b"something else") };
    dir.write("bad.zip", RawZip::default().file("good.txt", "fine").add(bad).build());
    let tested = json(&dir.0, &["test", "bad.zip"]);
    assert_eq!((tested.text("error.code"), tested.number("files"), tested.number("intact_files"), tested.number("defects_total")), ("DEFECTS_FOUND", 2, 1, 1));
    assert!(tested.texts("defects", "path") == ["bad.txt"] && tested.texts("defects", "reason")[0].contains("CRC"), "{tested:?}");
    let text = dz(&dir.0, &["test", "bad.zip"]).expect(8);
    assert!(text.stdout.is_empty() && text.stderr.contains("bad.txt"), "{}", text.stderr);
    // Not a single byte of it comes out as if it was right.
    let read = dz(&dir.0, &["read", "bad.zip", "bad.txt"]).expect(5);
    assert!(read.stdout.is_empty() && read.stderr.contains("[CORRUPT_ARCHIVE]"), "{}", read.stderr);
    assert_eq!(json(&dir.0, &["read", "bad.zip", "bad.txt"]).text("error.code"), "CORRUPT_ARCHIVE");
    assert_eq!(dz(&dir.0, &["read", "bad.zip", "good.txt"]).expect(0).stdout, b"fine");

    pack(&dir, "a.7z", &[]);
    let clean = json(&dir.0, &["test", "a.7z"]);
    assert_eq!((clean.number("files"), clean.number("intact_files"), clean.list("defects").len()), (3, 3, 0));
    let (events, _) = dz(&dir.0, &["test", "a.7z", "--ndjson"]).expect(0).events();
    assert!(events.iter().all(|event| event.text("event") == "progress") && events.last().unwrap().number("files_total") == 3);
    // Cut off, there is no list any more.
    let whole = std::fs::read(dir.path("a.7z")).unwrap();
    dir.write("cut.7z", &whole[..whole.len() - 20]);
    for command in ["info", "list", "test", "extract"] {
        assert_eq!(json(&dir.0, &[command, "cut.7z"]).text("error.code"), "CORRUPT_ARCHIVE", "{command}");
    }
    // The first volume of a set that is not complete.
    dz(&dir.0, &["create", "s.7z", "src/docs/c.bin", "src/noise", "--split", "64K"]).expect(3);
    dir.write("src/noise", noise(200_000, 3));
    dz(&dir.0, &["create", "s.7z", "src", "--split", "64K"]).expect(0);
    std::fs::remove_file(dir.path("s.7z.003")).unwrap();
    let missing = json(&dir.0, &["test", "s.7z.001"]);
    assert_eq!((missing.text("error.code"), missing.text("error.volume")), ("MISSING_VOLUME", "s.7z.003"));
}

// ---- passwords ----

#[test]
fn a_password_comes_from_where_somebody_wants() {
    let dir = TempDir::new("cli-password");
    write_source(&dir);
    let secret = "pa ss_w0rd!";
    Dz::new(&dir.0, &["create", "a.zip", "src", "--password-env", "SECRET"]).env("SECRET", secret).run().expect(0);
    Dz::new(&dir.0, &["create", "a.7z", "src", "--password-env", "SECRET"]).env("SECRET", secret).run().expect(0);
    dir.write("secret.txt", format!("{secret}\r\n"));
    for archive in ["a.zip", "a.7z"] {
        // The names are there for everybody.
        let info = json(&dir.0, &["info", archive]);
        assert!(info.flag("encrypted") && !info.flag("names_encrypted") && info.number("encrypted_files") == 3);
        assert_eq!(json(&dir.0, &["list", archive]).number("total"), 6);
        for args in [&["test", archive][..], &["read", archive, "src/a.txt"], &["extract", archive, "-o", "out"], &["extract", archive, "-o", "out", "--dry-run"]] {
            let missing = json(&dir.0, args);
            assert_eq!(missing.text("error.code"), "PASSWORD_REQUIRED", "{args:?}");
            assert!(missing.text("error.hint").contains("--password-env"));
            assert_eq!(json(&dir.0, &[args, &["--password", "wrong"]].concat()).text("error.code"), "WRONG_PASSWORD", "{args:?}");
        }
        assert!(!dir.path("out").exists());

        let read = |flags: &[&str]| Dz::new(&dir.0, &[&["read", archive, "src/a.txt"], flags].concat()).env("SECRET", secret);
        let runs = [
            read(&["--password", secret]), read(&["--password-env", "SECRET"]), read(&["--password-file", "secret.txt"]), read(&["--password-stdin"]).input(format!("{secret}\n").as_bytes()),
            read(&["--password-stdin"]).input(secret.as_bytes()),
        ];
        for run in runs {
            assert_eq!(run.run().expect(0).stdout, b"one\ntwo\nthree\n");
        }
    }
    // Nobody waits for something that does not come, and nobody hears what was typed in the wrong place.
    let wrong = |flags: &[&str]| json(&dir.0, &[&["test", "a.zip"], flags].concat());
    for flags in [&["--password-stdin"][..], &["--password-env", "hunter2"], &["--password", "hunter2", "--password-env", "X"], &["--password", ""]] {
        let value = wrong(flags);
        assert!(value.text("error.code") == "USAGE" && !format!("{value:?}").contains("hunter2"), "{flags:?}: {value:?}");
    }
    assert_eq!(wrong(&["--password-file", "nope.txt"]).text("error.code"), "FILE_NOT_FOUND");
}

/// Somebody at a keyboard would not know that the program is waiting for them.
#[test]
fn nobody_has_to_type_a_password() {
    let dir = TempDir::new("cli-terminal");
    pack(&dir, "a.zip", &[]);
    let Ok(keyboard) = std::fs::OpenOptions::new().read(true).write(true).open("CONIN$") else {
        eprintln!("there is no console, so this was not tested");
        return;
    };
    let mut command = command(&dir.0, &["test", "a.zip", "--password-stdin", "--json"]);
    let mut child = command.stdin(keyboard).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            panic!("it waits for somebody");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    let value = Value::parse(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    assert_eq!((out.status.code(), value.text("error.code")), (Some(2), "USAGE"), "{value:?}");
    assert!(value.text("error.hint").contains("--password-env"));
}

#[test]
fn hidden_names_need_the_password_at_once() {
    let dir = TempDir::new("cli-hidden");
    for name in ["rar5-hidden-names.rar", "rar4-hidden-names.rar"] {
        copy_sample(&dir, name, name);
        for command in ["info", "list", "test", "extract"] {
            assert_eq!(json(&dir.0, &[command, name]).text("error.code"), "PASSWORD_REQUIRED", "{command} {name}");
            assert_eq!(json(&dir.0, &[command, name, "--password", "wrong"]).text("error.code"), "WRONG_PASSWORD", "{command} {name}");
        }
        let list = json(&dir.0, &["list", name, "--password", "password"]);
        assert_eq!(list.texts("entries", "path"), ["a.txt", "b.txt", "c.txt", "d.txt"]);
        assert!(json(&dir.0, &["info", name, "--password", "password"]).flag("names_encrypted"));
        assert_eq!(json(&dir.0, &["test", name, "--password", "password"]).number("intact_files"), 4);
    }
    // Where only some of the files are encrypted, the others are there for everybody.
    copy_sample(&dir, "rar4-partly-encrypted.rar", "partly.rar");
    let list = json(&dir.0, &["list", "partly.rar"]);
    for entry in list.list("entries") {
        let run = dz(&dir.0, &["read", "partly.rar", entry.text("path")]);
        assert_eq!(run.code, if entry.flag("encrypted") { 4 } else { 0 }, "{entry:?}: {}", run.stderr);
    }
    assert!(list.list("entries").iter().any(|entry| entry.flag("encrypted")) && list.list("entries").iter().any(|entry| !entry.flag("encrypted")));
}
