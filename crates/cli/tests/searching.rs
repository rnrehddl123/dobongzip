//! dz search: many archives at once, and those that nobody can look into.

mod common;

use common::*;

fn write_archives(dir: &TempDir) {
    dir.write("in/1.zip", RawZip::default().file("docs/Report 2024.txt", "12345").file("b.txt", "x").build());
    dir.write("in/2.zip", RawZip::default().file("report/", "").file("report/a.txt", "x").file("report/b.txt", "x").build());
    dir.write("in/below/3.zip", RawZip::default().file("deep/report.pdf", "x").file("사진/도봉산.jpg", "x").build());
    dir.write("in/no archive.txt", "report");
    dir.write("in/10.tar.gz", gzip(&[tar_entry("report.txt", b'0', "", b"abc"), vec![0; 1024]].concat()));
    dir.write("in/broken.zip", "no archive at all");
    copy_sample(dir, "rar5-hidden-names.rar", "in/hidden.rar");
}

fn found(value: &Value) -> Vec<String> {
    let name = |archive: &str| archive.rsplit('\\').next().unwrap().to_string();
    value.list("matches").iter().map(|hit| format!("{}:{}", name(hit.text("archive")), hit.text("path"))).collect()
}

#[test]
fn names_are_found_in_all_archives_of_a_folder() {
    let dir = TempDir::new("cli-search");
    write_archives(&dir);
    let search = |args: &[&str]| json(&dir.0, &[&["search", "in"], args].concat());

    let value = search(&["REPORT"]);
    // A folder counts as well. What is in it does not have that name.
    assert_eq!(found(&value), ["1.zip:docs/Report 2024.txt", "2.zip:report"]);
    assert_eq!((value.number("matched"), value.number("archives"), value.number("archives_checked")), (2, 5, 2));
    let skipped = value.at("skipped");
    assert_eq!((skipped.number("total"), skipped.number("needs_unpacking"), skipped.number("encrypted"), skipped.number("unreadable"), skipped.number("cloud")), (3, 1, 1, 1, 0));
    let mut reasons: Vec<(String, String)> = value.texts("skipped_archives", "archive").into_iter().map(|path| path.rsplit('\\').next().unwrap().to_string()).zip(value.texts("skipped_archives", "reason")).collect();
    reasons.sort();
    let expected = [("10.tar.gz", "needs_unpacking"), ("broken.zip", "unreadable"), ("hidden.rar", "encrypted")];
    assert_eq!(reasons, expected.map(|(name, reason)| (name.to_string(), reason.to_string())));
    let first = &value.list("matches")[0];
    assert_eq!((first.number("size"), first.number("index"), first.flag("is_dir")), (5, 0, false));

    assert_eq!(found(&search(&["report", "--recursive"])).len(), 3);
    assert_eq!(found(&search(&["report", "-r", "--files-only"])), ["1.zip:docs/Report 2024.txt", "3.zip:deep/report.pdf"]);
    assert_eq!(found(&search(&["report", "--dirs-only"])), ["2.zip:report"]);
    assert_eq!(found(&search(&["Report", "--case-sensitive"])), ["1.zip:docs/Report 2024.txt"]);
    assert_eq!(found(&search(&["?.txt", "--glob"])), ["1.zip:b.txt", "2.zip:report/a.txt", "2.zip:report/b.txt"]);
    assert_eq!(found(&search(&["report/a"])), ["2.zip:report/a.txt"]);
    assert_eq!(found(&search(&["ㄷㅂㅅ", "-r"])), ["3.zip:사진/도봉산.jpg"]);
    // Not every folder has an entry of its own.
    let folder = search(&["docs"]);
    assert!(found(&folder) == ["1.zip:docs"] && folder.list("matches")[0].is_null("index"));
    let nothing = search(&["nowhere to be found"]);
    assert!(nothing.flag("ok") && nothing.number("matched") == 0);
    // With the right password, one of them has no secrets any more.
    let unlocked = search(&["a.txt", "--password", "password"]);
    assert_eq!((found(&unlocked), unlocked.number("skipped.encrypted")), (vec!["2.zip:report/a.txt".to_string(), "hidden.rar:a.txt".into()], 0));
}

#[test]
fn a_search_has_limits() {
    let dir = TempDir::new("cli-search-limits");
    for number in 0..30 {
        dir.write(&format!("in/{number}.zip"), RawZip::default().file("a 1.txt", "x").file("a 2.txt", "x").build());
    }
    let search = |args: &[&str]| json(&dir.0, &[&["search", "in", "a "], args].concat());
    let all = search(&[]);
    assert_eq!((all.number("matched"), all.number("returned"), all.flag("truncated"), all.flag("archives_truncated")), (60, 60, false, false));
    // However many threads are at it, the order is that of the names.
    let order: Vec<String> = (0..30).flat_map(|number| [1, 2].map(|file| format!("{number}.zip:a {file}.txt"))).collect();
    assert_eq!(found(&all), order);
    let some = search(&["--limit", "5"]);
    assert_eq!((some.number("matched"), some.number("returned"), some.flag("truncated"), found(&some)), (60, 5, true, order[..5].to_vec()));
    let few = search(&["--max-archives", "10"]);
    assert_eq!((few.number("matched"), few.number("archives"), few.flag("archives_truncated"), few.list("warnings").len()), (20, 10, true, 1));
    assert!(!search(&["--max-archives", "30"]).flag("archives_truncated"));
    assert_eq!(search(&["--max-archives", "0", "--limit", "0"]).number("returned"), 60);

    let (events, summary) = dz(&dir.0, &["search", "in", "a 1", "--ndjson"]).expect(0).events();
    assert!(events.len() == 30 && events.iter().all(|event| event.text("event") == "match") && summary.get("matches").is_none());
    let text = dz(&dir.0, &["search", "in", "a 1", "--limit", "3"]).expect(0);
    assert!(text.text().lines().count() == 3 && text.text().lines().all(|line| line.ends_with(": a 1.txt")) && text.stderr.contains("--limit"), "{}", text.stderr);
}

/// Whoever names a single one wants to hear what is the matter with it.
#[test]
fn a_single_archive_is_not_skipped() {
    let dir = TempDir::new("cli-search-one");
    write_archives(&dir);
    let value = json(&dir.0, &["search", "in/2.zip", "b.txt"]);
    assert_eq!((found(&value), value.number("archives_checked")), (vec!["2.zip:report/b.txt".to_string()], 1));
    for (name, code) in [("10.tar.gz", "NEEDS_UNPACKING"), ("hidden.rar", "PASSWORD_REQUIRED"), ("broken.zip", "NOT_ARCHIVE"), ("nope.zip", "FILE_NOT_FOUND"), ("no archive.txt", "NOT_ARCHIVE")] {
        assert_eq!(json(&dir.0, &["search", &format!("in/{name}"), "a"]).text("error.code"), code, "{name}");
    }
    assert_eq!(json(&dir.0, &["search", "in/hidden.rar", "a", "--password", "wrong"]).text("error.code"), "WRONG_PASSWORD");
    for part in 1..=4 {
        copy_sample(&dir, &format!("volumes.part0{part}.rar"), &format!("set/v.part0{part}.rar").replace("set/", "in/below/"));
    }
    // All volumes are one archive.
    let folder = json(&dir.0, &["search", "in/below", "*", "--glob"]);
    assert_eq!((folder.number("archives"), folder.number("archives_checked")), (2, 2));
}

/// Links are not followed, so nobody goes around in circles, and hidden folders are nobody's business.
#[test]
fn a_search_does_not_go_everywhere() {
    let dir = TempDir::new("cli-search-links");
    dir.write("in/a.zip", RawZip::default().file("a.txt", "x").build());
    dir.write("elsewhere/b.zip", RawZip::default().file("a.txt", "x").build());
    junction(&dir.path("in").join("link"), &dir.path("elsewhere"));
    junction(&dir.path("in").join("circle"), &dir.path("in"));
    dir.write("in/hidden/c.zip", RawZip::default().file("a.txt", "x").build());
    assert!(std::process::Command::new("attrib").arg("+h").arg(dir.path("in/hidden")).status().unwrap().success());
    let value = json(&dir.0, &["search", "in", "a.txt", "--recursive"]);
    assert_eq!((found(&value), value.number("archives")), (vec!["a.zip:a.txt".to_string()], 1));
    std::fs::remove_dir(dir.path("in/link")).unwrap();
    std::fs::remove_dir(dir.path("in/circle")).unwrap();
}
