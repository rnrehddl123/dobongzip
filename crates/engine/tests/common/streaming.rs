// What is the same whether a `.tar.gz` is unpacked before anybody looks into it, or decompressed while its files are written. This
// belongs to `streaming.rs` and `streaming_codec.rs`, which say with what it is decompressed. For that there have to be two programs,
// because the codec stays once it is there.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{bsdtar, gzip, is_marked, list_files, long_tar_entry, mark_as_download, noise, pax_record, run, tar_entry, LongName, TempDir};
use dz_engine::create::{test, test_and_count};
use dz_engine::extract::{extract, Conflict, ExtractOptions, Layout, Marks, Outcome, Progress, Selection};
use dz_engine::identity::Identity;
use dz_engine::streams::{Sink, Target};
use dz_engine::{Archive, Control, Error, OpenOptions, Result};

/// Temporary files would show up here.
fn begin() -> &'static Path {
    static TEMP: OnceLock<PathBuf> = OnceLock::new();
    TEMP.get_or_init(|| {
        choose_codec();
        let folder = std::env::temp_dir().join(format!("dz-test-spill-{}", dz_engine::util::unique_id()));
        dz_engine::util::set_temp_dir(folder.clone());
        folder
    })
}

/// More than what stays in memory in any case.
fn film() -> &'static [u8] {
    static FILM: OnceLock<Vec<u8>> = OnceLock::new();
    FILM.get_or_init(|| noise(5 << 20, 7))
}

fn stream(path: &Path) -> Result<Archive> {
    begin();
    Archive::open(path, &OpenOptions { streaming: true, ..Default::default() })
}

fn keep(path: &Path) -> Result<Archive> {
    begin();
    Archive::open(path, &OpenOptions::default())
}

/// The header again with something else in it.
fn change(mut entry: Vec<u8>, parts: &[(usize, &[u8])]) -> Vec<u8> {
    parts.iter().for_each(|(at, data)| entry[*at..at + data.len()].copy_from_slice(data));
    entry[148..156].fill(b' ');
    let sum: u32 = entry[..512].iter().map(|b| *b as u32).sum();
    entry[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    entry
}

fn file(name: &str, data: impl AsRef<[u8]>) -> Vec<u8> {
    // In 2020.
    change(tar_entry(name, b'0', "", data.as_ref()), &[(136, b"13702556400\0")])
}

fn tar(entries: &[Vec<u8>]) -> Vec<u8> {
    [entries.concat(), vec![0; 1024]].concat()
}

/// Everything that is known about an archive.
fn describe(archive: &Archive) -> String {
    let i = &archive.info;
    let items: String = i.items.iter().map(|item| format!("{item:?}\n")).collect();
    let defects = i.defects();
    format!(
        "{} {} {:?} {:?} {} {} {} {} {:?} {} {:?} {} {} {} {defects:?}\n{items}",
        i.format, i.handler_name(), i.volumes, i.identities, i.encrypted, i.headers_encrypted, i.solid, i.packed_size, i.missing_volume, i.damaged,
        i.comment, i.volumes_unsure, i.has_more, i.is_single_stream(),
    )
}

/// Tells contents apart.
fn sum(data: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    format!("{} {:016x}", data.len(), hasher.finish())
}

/// Everything in a folder, with whatever can be told about it.
fn look_at(folder: &Path) -> BTreeMap<String, String> {
    let mut seen = BTreeMap::new();
    let mut identities = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    while let Some(next) = folders.pop() {
        let mut paths: Vec<_> = fs::read_dir(next).into_iter().flatten().map(|entry| entry.unwrap().path()).collect();
        paths.sort();
        for path in paths {
            let meta = path.symlink_metadata().unwrap();
            // What the archive does not say is as old as the file.
            let modified = meta.modified().ok().filter(|time| *time < hour_ago);
            let content = if meta.is_file() {
                let data = fs::read(&path).unwrap();
                // Links to each other are the same file.
                let identity = Identity::of(&path).unwrap();
                let at = identities.iter().position(|known| *known == identity).unwrap_or(identities.len());
                identities.push(identity);
                format!("{} {at}", sum(&data))
            } else {
                format!("{:?}", fs::read_link(&path).ok())
            };
            let name = path.strip_prefix(folder).unwrap().to_string_lossy().into_owned();
            seen.insert(name, format!("{:x} {modified:?} {} {content}", meta.file_attributes(), is_marked(&path)));
            if meta.is_dir() {
                folders.push(path);
            }
        }
    }
    seen
}

fn tell(outcome: Result<Outcome>, folder: &Path) -> String {
    let text = match outcome {
        Ok(o) => {
            let placed: BTreeMap<_, _> = o.placed.iter().collect();
            format!("{:?} {} {} {:?} {:?} {:?} {:?} {} {placed:?}", o.output, o.files, o.bytes, o.failures, o.skipped, o.unsure, o.kept, o.left_out)
        }
        Err(error) => format!("{error:?}"),
    };
    // Also where it stands in a message.
    let escaped = folder.to_string_lossy().replace('\\', "\\\\");
    text.replace(&escaped, "OUT").replace(&*folder.to_string_lossy(), "OUT")
}

/// Does everything in both ways and returns the files, or `None` if the archive cannot be opened.
fn compare(what: &str, path: &Path, prepare: impl Fn(&Path), options: impl Fn(&Archive, ExtractOptions) -> ExtractOptions) -> Option<BTreeMap<String, String>> {
    let work = path.parent().unwrap().join("work");
    let results = [keep(path), stream(path)].map(|archive| {
        let archive = match archive {
            Ok(archive) => archive,
            Err(error) => return Err(error),
        };
        let problems = format!("{:?}", test(&archive, &Arc::default()));
        // Another folder with the same name. Nothing may land next to it.
        let out = work.join("a/b");
        fs::create_dir_all(&out).unwrap();
        prepare(&out);
        let outcome = tell(run(&archive, &options(&archive, ExtractOptions { marks: Marks::All, ..ExtractOptions::smart(&out) })), &out);
        let seen = look_at(&work);
        dz_engine::util::remove_tree(&work).unwrap();
        Ok((describe(&archive), problems, outcome, seen))
    });
    match results {
        [Ok(kept), Ok(streamed)] => {
            assert_eq!(kept.0, streamed.0, "{what}");
            assert_eq!(kept.1, streamed.1, "{what}");
            assert_eq!(kept.2, streamed.2, "{what}");
            assert_eq!(kept.3, streamed.3, "{what}");
            Some(streamed.3)
        }
        [Err(kept), Err(streamed)] => {
            assert_eq!(kept, streamed, "{what}");
            None
        }
        [kept, streamed] => panic!("{what}: {:?} and {:?}", kept.err(), streamed.err()),
    }
}

fn same(what: &str, path: &Path) -> Option<BTreeMap<String, String>> {
    compare(what, path, |_| (), |_, options| options)
}

fn assert_streamed(path: &Path) {
    let archive = stream(path).unwrap();
    assert!(!archive.info.has_unpacked_inner() && archive.info.format == "tar.gz" && !archive.info.is_random_access_read(), "{}", path.display());
    assert!(keep(path).unwrap().info.has_unpacked_inner());
}

/// A folder with all sorts of names, times and contents, for bsdtar. What has Korean names is in `korean_tar`.
fn write_files(dir: &TempDir) {
    dir.write("in/film.mp4", film());
    let text: String = (0..200_000u64).map(|n| format!("{n}: 도봉산 {}\r\n", n * n % 977)).collect();
    dir.write("in/log.txt", text);
    dir.write("in/empty file.txt", "");
    dir.write("in/a folder/report (final).hwp", "내용");
    dir.write(&format!("in/{}/{}/{}.txt", "a".repeat(40), "b".repeat(90), "c".repeat(60)), "long");
    (0..50).for_each(|n| drop(dir.write(&format!("in/small/{n}.txt"), n.to_string().repeat(n * 40))));
    fs::create_dir_all(dir.path("in/empty")).unwrap();
    for (n, name) in ["film.mp4", "log.txt", "small/7.txt", "a folder/report (final).hwp"].iter().enumerate() {
        let time = UNIX_EPOCH + Duration::from_secs(1_500_000_000 + n as u64 * 1_000_001);
        fs::File::options().write(true).open(dir.path("in").join(name)).unwrap().set_modified(time).unwrap();
    }
    common::write_protect(&dir.path("in/small/8.txt"));
}

/// The files with Korean names in `korean_tar`, and what is in them.
fn korean_files() -> [(String, Vec<u8>); 4] {
    let long = format!("in/{}/{}/{}.txt", "가".repeat(40), "b".repeat(90), "c".repeat(60));
    [("in/빈 파일.txt".into(), Vec::new()), ("in/한글 폴더/보고서 (최종).hwp".into(), "내용".into()), (long, b"long".to_vec()), ("in/영상.mp4".into(), film().to_vec())]
}

/// bsdtar can only write such names in a Korean Windows, so this is made by hand. Without a way, they are in the header itself, as far
/// as there is room for them.
fn korean_tar(way: Option<LongName>) -> Vec<u8> {
    let entry = |(name, data): &(String, Vec<u8>)| match way {
        Some(way) => Some(long_tar_entry(way, name, &file("cut-off", data))),
        None => (name.len() <= 100).then(|| file(name, data)),
    };
    let folders = ["in/", "in/한글 폴더/", "in/빈 폴더/"].map(|name| tar_entry(name, b'5', "", b""));
    let entries: Vec<_> = folders.into_iter().chain(korean_files().iter().filter_map(entry)).chain([file("in/끝.txt", "the end")]).collect();
    gzip(&tar(&entries))
}

#[test]
fn korean_names_come_out_the_same() {
    let dir = TempDir::new("stream-korean");
    for way in [Some(LongName::Pax), Some(LongName::Gnu), None] {
        let what = format!("{way:?}");
        let path = dir.write("korean.tar.gz", korean_tar(way));
        assert_streamed(&path);
        let seen = same(&what, &path).unwrap();
        for (name, data) in korean_files().iter().filter(|(name, _)| way.is_some() || name.len() <= 100) {
            let end = name.trim_start_matches("in/").replace('/', "\\");
            let found = seen.iter().find(|(path, _)| path.ends_with(&end)).unwrap_or_else(|| panic!("{what}: {name} in {seen:?}"));
            assert!(found.1.contains(&sum(data)), "{what}: {found:?}");
        }
        assert!(seen.keys().any(|path| path.ends_with("빈 폴더")) && seen.keys().any(|path| path.ends_with("끝.txt")), "{what}: {seen:?}");
    }
}

#[test]
fn archives_of_another_program_come_out_the_same() {
    let dir = TempDir::new("stream-tar");
    write_files(&dir);
    for format in ["pax", "gnutar", "ustar"] {
        let name = format!("{format}.tar.gz");
        // The old format has no room for the long name.
        let mut args = vec!["-czf", &name, "--format", format];
        args.extend(if format == "ustar" { ["in/film.mp4", "in/log.txt", "in/small"].as_slice() } else { &["in"] });
        bsdtar(&dir.0, &args);
        let path = dir.path(&name);
        assert_streamed(&path);
        let seen = same(format, &path).unwrap();
        for name in ["film.mp4", "log.txt", "small\\7.txt"] {
            let found = seen.iter().find(|(path, _)| path.ends_with(name)).unwrap_or_else(|| panic!("{format}: {name} in {seen:?}"));
            let original = fs::read(dir.path("in").join(name)).unwrap();
            assert!(found.1.contains(&sum(&original)), "{format}: {found:?}");
        }
    }
    // The other name for it.
    fs::rename(dir.path("pax.tar.gz"), dir.path("pax.tgz")).unwrap();
    assert_streamed(&dir.path("pax.tgz"));
    mark_as_download(&dir.path("pax.tgz"));
    let seen = same("tgz", &dir.path("pax.tgz")).unwrap();
    assert!(seen.iter().any(|(name, about)| name.ends_with("log.txt") && about.contains(" true ")));
}

/// One of everything that a tar can have in it, whether it is meant well or not.
fn strange_entries() -> Vec<Vec<u8>> {
    let long = format!("long/{}/{}.txt", "d".repeat(120), "e".repeat(100));
    // 512 bytes at 1024 and as many at the very end, with holes before them.
    let sparse = change(
        tar_entry("sparse.bin", b'S', "", &[[b'x'; 512], [b'y'; 512]].concat()),
        &[(257, b"ustar  \0"), (386, b"00000002000\0"), (398, b"00000001000\0"), (410, b"00000007000\0"), (422, b"00000001000\0"), (483, b"00000010000\0")],
    );
    vec![
        tar_entry("folder/", b'5', "", b""),
        file("folder/a.txt", "first"),
        tar_entry("folder/symbolic.txt", b'2', "a.txt", b""),
        tar_entry("folder/hard.txt", b'1', "folder/a.txt", b""),
        tar_entry("folder/later.txt", b'2', "../behind.txt", b""),
        tar_entry("folder/nowhere.txt", b'2', "missing.txt", b""),
        tar_entry("folder/outside.txt", b'2', "../../../../secret.txt", b""),
        tar_entry("folder/system.txt", b'1', "C:/Windows/win.ini", b""),
        file("../up.txt", "up"),
        file("folder/../../../up.txt", "further up"),
        file("C:/drive.txt", "drive"),
        file("/root.txt", "root"),
        file("//server/share/remote.txt", "remote"),
        file("folder/stream.txt:hidden", "hidden"),
        file("CON", "device"),
        file("folder/dot. ", "dot"),
        file("folder/a?b*c.txt", "wild"),
        file("Same.txt", "one"),
        file("same.TXT", "two"),
        file("same.TXT", "three"),
        // As a Mac writes it.
        file("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}.txt", "hangul"),
        tar_entry("././@LongLink", b'L', "", format!("{long}\0").as_bytes()),
        file("cut-off", "GNU"),
        tar_entry("././@LongLink", b'K', "", format!("{long}\0").as_bytes()),
        tar_entry("to-long.txt", b'2', "cut-off", b""),
        tar_entry("pax", b'x', "", (pax_record(&format!("path=pax/{}.txt", "한".repeat(60))) + &pax_record("mtime=1600000000.25")).as_bytes()),
        file("other", "PAX"),
        tar_entry("global", b'g', "", pax_record("comment=nothing").as_bytes()),
        sparse,
        tar_entry("fifo", b'6', "", b""),
        file("empty.txt", ""),
    ]
}

#[test]
fn strange_entries_come_out_the_same() {
    let dir = TempDir::new("stream-strange");
    let (large, behind) = (file("film.mp4", film()), file("behind.txt", "behind"));
    for (what, before) in [("large file first", true), ("large file last", false)] {
        let mut entries = strange_entries();
        entries.push(behind.clone());
        entries.insert(if before { 0 } else { entries.len() }, large.clone());
        entries.push(tar_entry("again.mp4", b'1', "film.mp4", b""));
        let path = dir.write("strange.tar.gz", gzip(&tar(&entries)));
        assert_streamed(&path);
        let seen = same(what, &path).unwrap();
        // Everything stays in the folder of its own.
        let own = "a\\b\\strange";
        assert!(seen.keys().all(|name| ["a", "a\\b"].contains(&name.as_str()) || name.starts_with(own)), "{what}: {seen:#?}");
        for name in ["folder\\symbolic.txt", "folder\\hard.txt", "한글.txt", "sparse.bin", "again.mp4"] {
            assert!(seen.contains_key(&format!("{own}\\{name}")), "{what}: {name} in {seen:#?}");
        }
        assert!(seen.keys().any(|name| name.contains(&"한".repeat(60))) && seen.keys().any(|name| name.contains(&"e".repeat(100))), "{what}: {seen:#?}");
        for layout in [Layout::Flat, Layout::Folder] {
            let seen = compare(what, &path, |_| (), |_, options| ExtractOptions { layout, keep_times: false, ..options }).unwrap();
            assert!(seen.keys().all(|name| name == "a" || name.starts_with("a\\b")), "{what}: {seen:#?}");
        }
    }
}

#[test]
fn files_that_are_there_already_are_treated_the_same() {
    let dir = TempDir::new("stream-conflicts");
    let entries = [file("old.txt", "new"), file("film.mp4", film()), file("young.txt", "new"), file("sub/deep.txt", "new"), file("other.txt", "new")];
    let path = dir.write("a.tar.gz", gzip(&tar(&entries)));
    assert_streamed(&path);
    let prepare = |out: &Path| {
        fs::create_dir_all(out.join("sub")).unwrap();
        for (name, age) in [("old.txt", 1_000_000_000), ("young.txt", 1_700_000_000), ("film.mp4", 1_000_000_000), ("sub/deep.txt", 1_700_000_000)] {
            fs::write(out.join(name), "mine").unwrap();
            fs::File::options().write(true).open(out.join(name)).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(age)).unwrap();
        }
        common::write_protect(&out.join("old.txt"));
    };
    let mine = sum(b"mine");
    for (conflict, files, untouched) in [(Conflict::KeepBoth, 9, 4), (Conflict::Overwrite, 5, 0), (Conflict::OverwriteOlder, 5, 2), (Conflict::Skip, 5, 4)] {
        let what = format!("{conflict:?}");
        let seen = compare(&what, &path, prepare, |_, options| ExtractOptions { layout: Layout::Flat, conflict, ..options }).unwrap();
        // Besides two folders on the way there, and one inside.
        assert_eq!((seen.len() - 3, seen.values().filter(|about| about.contains(&mine)).count()), (files, untouched), "{what}: {seen:#?}");
    }
}

#[test]
fn single_files_can_be_chosen() {
    let dir = TempDir::new("stream-selection");
    let entries = [file("x/first.txt", "1"), file("x/film.mp4", film()), file("x/middle.txt", "2"), file("y/film.mp4", noise(3 << 20, 9)), file("x/last.txt", "3")];
    let path = dir.write("a.tar.gz", gzip(&tar(&entries)));
    assert_streamed(&path);
    for wanted in [["x/first.txt"].as_slice(), &["x/middle.txt"], &["x/last.txt"], &["x/first.txt", "x/last.txt"], &["x/film.mp4", "x/middle.txt"]] {
        let choose = |archive: &Archive, options: ExtractOptions| {
            let indices = archive.info.items.iter().filter(|item| wanted.contains(&item.path.as_str())).map(|item| item.index).collect();
            ExtractOptions { selection: Some(Selection { indices, base: "x".into() }), layout: Layout::Flat, ..options }
        };
        let seen = compare(&format!("{wanted:?}"), &path, |_| (), choose).unwrap();
        assert_eq!(seen.len(), 2 + wanted.len(), "{wanted:?}");
    }
    // In any order, also backwards and more than once. Another one works as well as the first one.
    let archive = stream(&path).unwrap();
    let again = Archive::reopen(&archive.info, None, &Arc::default()).unwrap();
    for archive in [&archive, &again] {
        for (index, expected) in [(4, b"3"), (0, b"1"), (2, b"2"), (2, b"2"), (4, b"3")] {
            assert_eq!(archive.read(index, 10).unwrap(), expected, "{index}");
        }
        assert!(archive.read(1, 6 << 20).unwrap() == film());
        assert_eq!(archive.read_start(1, 10).unwrap()[..10], film()[..10]);
        assert!(test(archive, &Arc::default()).unwrap().is_empty());
    }
}

#[test]
fn damage_is_found_in_the_same_places() {
    let dir = TempDir::new("stream-damage");
    write_files(&dir);
    bsdtar(&dir.0, &["-czf", "a.tar.gz", "in"]);
    let path = dir.path("damaged.tar.gz");
    for (from, good) in [("bsdtar", fs::read(dir.path("a.tar.gz")).unwrap()), ("korean", korean_tar(Some(LongName::Pax)))] {
        let len = good.len();
        for at in [0, 2, 3, 12, 5000, len / 3, len / 2, len - 100, len - 7, len - 2] {
            let mut bad = good.clone();
            bad[at] ^= 0xE1;
            fs::write(&path, bad).unwrap();
            assert!(same(&format!("{from}, byte {at}"), &path).is_none(), "{from}, byte {at}");
        }
        for rest in [0, 1, 10, 11, 5000, len / 2, len - 9, len - 8, len - 1] {
            fs::write(&path, &good[..rest]).unwrap();
            assert!(same(&format!("{from}, only {rest}"), &path).is_none(), "{from}, only {rest}");
        }
    }
    assert!(list_files(&dir.0).iter().all(|name| name.starts_with("in/") || name.ends_with(".tar.gz")));
}

#[test]
fn unusual_gzip_files_are_read_the_same() {
    let dir = TempDir::new("stream-gzip");
    let tar = tar(&[file("a.txt", "a"), file("film.mp4", film()), file("z.txt", "z")]);
    let (first, second) = tar.split_at(3 << 20);
    let plain = gzip(&tar);
    let header = |flags: u8, more: &[u8]| [&[0x1F, 0x8B, 8, flags, 1, 2, 3, 4, 0, 3], more, &plain[10..]].concat();
    let all = header(0x1C, b"\x05\0extraname.tar\0a comment\0");
    // One stored block without anything, and nothing to sum up.
    let empty = [&plain[..10], &[1, 0, 0, 0xFF, 0xFF], &[0; 8]].concat();
    let cases: [(&str, Vec<u8>, bool); 12] = [
        ("several in a row", [gzip(first), empty.clone(), gzip(second)].concat(), true),
        ("the second one is damaged", [gzip(first), { let mut bad = gzip(second); *bad.last_mut().unwrap() ^= 1; bad }].concat(), false),
        ("something else behind it", [&plain, b"something else".as_slice()].concat(), true),
        ("zeros behind it", [plain.clone(), vec![0; 10_000]].concat(), true),
        ("half a header behind it", [&plain, &plain[..5]].concat(), true),
        ("everything in the header", all, true),
        ("an unknown flag", header(0x20, b""), false),
        ("a name without end", header(0x08, &vec![b'a'; 5000]), false),
        ("a long name", header(0x08, &[vec![b'a'; 4000], vec![0]].concat()), true),
        ("no more than a header", plain[..10].to_vec(), false),
        ("another method", { let mut bad = plain.clone(); bad[2] = 7; bad }, false),
        ("nothing in it", empty, false),
    ];
    for (what, data, _) in &cases {
        same(what, &dir.write("a.tar.gz", data));
    }
    // Those with a tar that 7-Zip can read have to be streamed all the same.
    for (what, data, is_good) in cases {
        let path = dir.write("a.tar.gz", data);
        if is_good {
            assert!(stream(&path).is_ok_and(|archive| !archive.info.has_unpacked_inner() && archive.info.items.len() == 3), "{what}");
        }
    }
}

#[test]
fn unusual_tars_are_read_the_same() {
    let dir = TempDir::new("stream-tars");
    let large = file("film.mp4", film());
    let whole = tar(&[file("a.txt", "a"), large.clone(), file("z.txt", "zzz")]);
    let len = whole.len();
    let mut broken = whole.clone();
    broken[1024 + large.len() + 20] ^= 0x55;
    let cases: [(&str, Vec<u8>); 13] = [
        ("cut in the large file", whole[..3 << 20 | 5].to_vec()),
        ("cut in a header", whole[..len - 1024 - 1000].to_vec()),
        ("cut in the last file", whole[..len - 1024 - 510].to_vec()),
        ("cut behind the last file", whole[..len - 1024 - 509].to_vec()),
        ("without an end", whole[..len - 1024].to_vec()),
        ("with half an end", whole[..len - 512].to_vec()),
        ("with much behind it", [whole.clone(), vec![0; 3 << 20]].concat()),
        ("with something behind it", [whole.clone(), noise(3 << 20, 5)].concat()),
        ("with another one behind it", [&whole[..], &whole].concat()),
        ("with a broken header", broken),
        ("with a file that is not all there", [large.clone(), change(tar_entry("huge.bin", b'0', "", b"little"), &[(124, b"10000000000\0")])].concat()),
        ("no tar at all", noise(6 << 20, 3)),
        ("nothing but zeros", vec![0; 6 << 20]),
    ];
    for (what, data) in cases {
        same(what, &dir.write("a.tar.gz", gzip(&data)));
    }
}

/// Both ways could be wrong together, so this says what is right.
#[test]
fn what_follows_the_end_is_not_passed_over() {
    let dir = TempDir::new("stream-more");
    let small = noise(2 << 20, 3);
    let (first, second) = (tar(&[file("b", film())]), tar(&[file("a", &small)]));
    let whole = tar(&[file("b", film()), file("a", &small)]);
    let (start, rest) = whole.split_at(512 + film().len());
    let one = gzip(&whole);
    let cases: [(&str, Vec<u8>, &[&str], bool); 11] = [
        ("two tars", [gzip(&first), gzip(&second)].concat(), &["b"], true),
        ("two tars in one gzip file", gzip(&[&first[..], &second].concat()), &["b"], true),
        ("one tar in two parts", [gzip(start), gzip(rest)].concat(), &["a", "b"], false),
        ("garbage behind it", [&one[..], b"garbage"].concat(), &["a", "b"], true),
        ("a header that is cut off", [&one[..], &one[..5]].concat(), &["a", "b"], true),
        ("one byte behind it", [&one[..], b"x"].concat(), &["a", "b"], true),
        ("zeros behind it", [&one[..], &[0; 3 << 20]].concat(), &["a", "b"], false),
        ("zeros and garbage behind it", [&one[..], &[0; 3 << 20], b"x"].concat(), &["a", "b"], true),
        ("long padding", gzip(&[&whole[..], &[0; 3 << 20]].concat()), &["a", "b"], false),
        ("garbage behind long padding", gzip(&[&whole[..], &[0; 3 << 20], b"x"].concat()), &["a", "b"], true),
        ("nothing special", one.clone(), &["a", "b"], false),
    ];
    let check = |what: &str, archive: &Archive, names: &[&str], has_more: bool| {
        assert_eq!((archive.info.has_more, archive.info.items.len()), (has_more, names.len()), "{what}");
        let problems = test(archive, &Arc::default()).unwrap();
        assert_eq!(problems.len(), has_more as usize, "{what}: {problems:?}");
        assert!(problems.iter().all(|problem| problem.reason.contains("다른 데이터가 더")), "{what}: {problems:?}");
        let out = dir.path("out");
        assert!(run(archive, &ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(&out) }).unwrap().is_complete(), "{what}");
        assert_eq!(list_files(&out), names, "{what}");
        assert!(fs::read(out.join("b")).unwrap() == film() && (names.len() < 2 || fs::read(out.join("a")).unwrap() == small), "{what}");
        fs::remove_dir_all(&out).unwrap();
    };
    for (what, data, names, has_more) in cases {
        let path = dir.write("a.tar.gz", data);
        for archive in [stream(&path).unwrap(), keep(&path).unwrap()] {
            check(what, &archive, names, has_more);
            check(what, &Archive::reopen(&archive.info, None, &Arc::default()).unwrap(), names, has_more);
        }
    }
    // A small one stays in memory in any case.
    let path = dir.write("small.tar.gz", [gzip(&tar(&[file("a", "a")])), gzip(&tar(&[file("b", "b")]))].concat());
    assert!(stream(&path).unwrap().info.has_more && keep(&path).unwrap().info.has_more);
    // The same without any compression, and with another one.
    let path = dir.write("a.tar", [&first[..], &second].concat());
    check("plain tar", &keep(&path).unwrap(), &["b"], true);
    let path = dir.write("b.tar", &whole);
    check("good plain tar", &keep(&path).unwrap(), &["a", "b"], false);
    bsdtar(&dir.0, &["-cjf", "c.tar.bz2", "b.tar"]);
    let mut other = fs::read(dir.path("c.tar.bz2")).unwrap();
    assert!(!stream(&dir.path("c.tar.bz2")).unwrap().info.has_more);
    other.extend(b"garbage");
    assert!(stream(&dir.write("c.tar.bz2", other)).unwrap().info.has_more);
}

/// The same for a file that is no archive in itself. Nobody knows before it is decompressed what follows it.
#[test]
fn what_follows_a_single_file_is_told() {
    let dir = TempDir::new("stream-single");
    // The larger one is written while it is decompressed.
    for data in [b"abc".to_vec(), noise(3 << 20, 8)] {
        let one = gzip(&data);
        let (start, rest) = data.split_at(data.len() / 2);
        let cases: [(&str, Vec<u8>, bool); 8] = [
            ("nothing behind it", one.clone(), false),
            ("garbage behind it", [&one[..], b"garbage"].concat(), true),
            ("zeros behind it", [&one[..], &[0; 512]].concat(), false),
            ("many zeros behind it", [&one[..], &[0; 3 << 20]].concat(), false),
            ("a header that is cut off", [&one[..], &one[..7]].concat(), true),
            ("zeros and one byte behind it", [&one[..], &[0; 3 << 20], b"x"].concat(), true),
            ("two parts", [gzip(start), gzip(rest)].concat(), false),
            ("two parts and garbage behind them", [gzip(start), gzip(rest), b"garbage".to_vec()].concat(), true),
        ];
        for (what, packed, has_more) in cases {
            // Under the other name, it has to be unpacked before anybody knows that there is no tar in it.
            for name in ["one.gz", "one.tar.gz"] {
                let what = format!("{what}, {name}, {}", data.len());
                let path = dir.write(name, &packed);
                let first = stream(&path).unwrap();
                let again = Archive::reopen(&first.info, None, &Arc::default()).unwrap();
                for archive in [first, again, keep(&path).unwrap()] {
                    assert!(archive.info.is_single_stream(), "{what}");
                    let tested = test_and_count(&archive, &Arc::default()).unwrap();
                    assert_eq!((tested.problems.len(), tested.files, tested.bytes), (has_more as usize, 1, data.len() as u64), "{what}: {tested:?}");
                    assert!(tested.problems.iter().all(|problem| problem.reason.contains("다른 데이터가 더") && problem.path == name), "{what}: {tested:?}");
                    let out = dir.path("out");
                    let outcome = run(&archive, &ExtractOptions::smart(&out)).unwrap();
                    assert_eq!((outcome.has_more, outcome.files, outcome.bytes, outcome.is_complete()), (has_more, 1, data.len() as u64, true), "{what}: {outcome:?}");
                    assert!(fs::read(&outcome.output).unwrap() == data, "{what}");
                    fs::remove_dir_all(&out).unwrap();
                }
            }
        }
    }
    // Other formats have an end as well.
    dir.write("two.txt", "two");
    for (option, extension) in [("-cjf", "bz2"), ("-cJf", "xz"), ("--zstd", "zst")] {
        let args = if option == "--zstd" { vec![option, "--format=raw", "-cf", "two", "two.txt"] } else { vec![option, "two", "--format=raw", "two.txt"] };
        bsdtar(&dir.0, &args);
        let good = fs::read(dir.path("two")).unwrap();
        for (behind, has_more) in [(b"".as_slice(), false), (b"garbage", true)] {
            let archive = keep(&dir.write(&format!("two.txt.{extension}"), [&good[..], behind].concat()));
            // Some of them do not even open then.
            let Ok(archive) = archive else {
                assert!(has_more, "{extension}");
                continue;
            };
            let out = dir.path("out");
            let outcome = run(&archive, &ExtractOptions::smart(&out));
            let is_told = outcome.as_ref().map_or(true, |outcome| outcome.has_more || !outcome.is_complete());
            assert_eq!(is_told, has_more, "{extension}: {outcome:?}");
            assert_eq!(!test(&archive, &Arc::default()).is_ok_and(|problems| problems.is_empty()), has_more, "{extension}");
            let _ = fs::remove_dir_all(&out);
        }
    }
}

#[test]
fn progress_only_goes_up() {
    let dir = TempDir::new("stream-steps");
    let good = gzip(&tar(&[file("film.mp4", film()), file("more.mp4", noise(3 << 20, 4))]));
    for behind in [b"".as_slice(), b"garbage", &good[..5], &[0; 2 << 20]] {
        let path = dir.write("a.tar.gz", [&good, behind].concat());
        let steps = Arc::new(Mutex::new(Vec::new()));
        let own = steps.clone();
        begin();
        let options = OpenOptions { streaming: true, on_progress: Some(Arc::new(move |done, total| own.lock().unwrap().push((done, total)))), ..Default::default() };
        let archive = Archive::open(&path, &options).unwrap();
        assert_eq!(archive.info.has_more, (1..100).contains(&behind.len()));
        let steps = steps.lock().unwrap();
        assert!(steps.len() > 2 && steps.is_sorted() && steps.last().unwrap().0 > good.len() as u64 / 2, "{}: {steps:?}", behind.len());
    }
}

/// Whatever is not made for this works like before.
#[test]
fn everything_else_is_unpacked_as_always() {
    let dir = TempDir::new("stream-other");
    write_files(&dir);
    for (option, extension) in [("-cjf", "bz2"), ("-cJf", "xz"), ("--zstd", "zst")] {
        let name = format!("a.tar.{extension}");
        let args = if option == "--zstd" { vec![option, "-cf", &name, "in/film.mp4", "in/small"] } else { vec![option, &name, "in/film.mp4", "in/small"] };
        bsdtar(&dir.0, &args);
        assert!(stream(&dir.path(&name)).unwrap().info.has_unpacked_inner(), "{name}");
        same(&name, &dir.path(&name)).unwrap();
    }
    let data = gzip(&tar(&[file("a.txt", "a"), file("film.mp4", film())]));
    for (n, part) in data.chunks(data.len() / 2 + 1).enumerate() {
        dir.write(&format!("b.tar.gz.00{}", n + 1), part);
    }
    let path = dir.path("b.tar.gz.001");
    assert!(stream(&path).unwrap().info.has_unpacked_inner());
    same("volumes", &path).unwrap();
    // There is no need to read a small one twice.
    let path = dir.write("small.tar.gz", gzip(&tar(&strange_entries())));
    let archive = stream(&path).unwrap();
    assert!(archive.info.has_unpacked_inner());
    let again = Archive::reopen(&archive.info, None, &Arc::default()).unwrap();
    assert!(again.info.has_unpacked_inner());
    same("small", &path).unwrap();
}

/// Takes everything, and stops after so many bytes.
struct Stopping {
    left: AtomicU64,
    ended: Mutex<Vec<(u32, i32)>>,
}

struct Counter(Arc<Stopping>);

impl Target for Counter {
    fn write(&self, data: &[u8]) -> Result<()> {
        let left = self.0.left.load(Ordering::Relaxed);
        self.0.left.store(left.saturating_sub(data.len() as u64), Ordering::Relaxed);
        Ok(())
    }
}

struct StoppingSink(Arc<Stopping>);

impl Sink for StoppingSink {
    fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
        Ok(Some(Arc::new(Counter(self.0.clone()))))
    }

    fn end(&self, index: u32, result: i32) -> Result<()> {
        self.0.ended.lock().unwrap().push((index, result));
        Ok(())
    }

    fn proceed(&self) -> bool {
        self.0.left.load(Ordering::Relaxed) > 0
    }
}

#[test]
fn it_can_be_stopped_and_paused() {
    let dir = TempDir::new("stream-stop");
    let path = dir.write("a.tar.gz", gzip(&tar(&[file("a.txt", "a"), file("film.mp4", film()), file("z.txt", "z")])));
    let open = |control: &Arc<Control>, on_progress: Arc<dyn Fn(u64, u64) + Send + Sync>| {
        begin();
        Archive::open(&path, &OpenOptions { streaming: true, control: control.clone(), on_progress: Some(on_progress), ..Default::default() })
    };
    // While it is listed.
    let control = Arc::new(Control::default());
    let own = control.clone();
    assert_eq!(open(&control, Arc::new(move |_, _| own.cancel())).err(), Some(Error::Cancelled));
    // The progress is that of the compressed file, and gets to its end.
    let steps = Arc::new(Mutex::new(Vec::new()));
    let own = steps.clone();
    let archive = open(&Arc::default(), Arc::new(move |done, total| own.lock().unwrap().push((done, total)))).unwrap();
    let size = fs::metadata(&path).unwrap().len();
    let seen = steps.lock().unwrap().clone();
    assert!(seen.len() > 2 && seen.is_sorted() && seen.iter().all(|(done, total)| done <= total && *total == size), "{seen:?}");
    assert!(seen.last().unwrap().0 > size / 2);

    // Half-way through the files. Then everything is there again.
    let sink = |left| Arc::new(Stopping { left: AtomicU64::new(left), ended: Mutex::default() });
    for left in [1, 3 << 20] {
        assert_eq!(archive.run(&[0, 1, 2], false, Arc::new(StoppingSink(sink(left)))), Err(Error::Cancelled));
    }
    let all = sink(u64::MAX);
    archive.run(&[0, 1, 2], false, Arc::new(StoppingSink(all.clone()))).unwrap();
    assert_eq!(*all.ended.lock().unwrap(), [(0, 0), (1, 0), (2, 0)]);
    // Nobody is told about the second time.
    assert_eq!(steps.lock().unwrap().len(), seen.len());

    for cancel in [true, false] {
        let out = dir.path(&format!("out-{cancel}"));
        let progress = Arc::new(Progress::default());
        progress.control.set_paused(true);
        // The archive has to stay on its own thread.
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                let done = progress.files_done.load(Ordering::Relaxed);
                if cancel {
                    progress.control.cancel();
                } else {
                    progress.control.set_paused(false);
                }
                assert_eq!(done, 0);
            });
            extract(&archive, &ExtractOptions::smart(&out), &progress)
        });
        if cancel {
            assert!(matches!(result, Err(Error::Cancelled)) && !out.exists());
        } else {
            assert!(result.unwrap().is_complete() && fs::read(out.join("a/film.mp4")).unwrap() == film());
        }
    }
}

#[test]
fn nothing_is_left_behind() {
    let dir = TempDir::new("stream-traces");
    let path = dir.write("a.tar.gz", gzip(&tar(&[file("a.txt", "a"), file("film.mp4", film())])));
    let is_free = || fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&path).is_ok();
    let archive = stream(&path).unwrap();
    // Until everything is done, nobody else can write to it.
    assert!(!is_free());
    let info = archive.info.clone();
    assert!(run(&archive, &ExtractOptions::smart(&dir.path("out"))).unwrap().is_complete());
    // Also after something that has been read only in part.
    assert_eq!(archive.read_start(1, 10).unwrap()[..10], film()[..10]);
    drop(archive);
    assert!(is_free());
    drop(Archive::reopen(&info, None, &Arc::default()).unwrap());
    assert!(is_free() && !begin().exists());

    // The numbers of the files mean nothing in another one.
    let other = dir.write("b.tar.gz", fs::read(&path).unwrap());
    fs::remove_file(&path).unwrap();
    fs::rename(other, &path).unwrap();
    assert_eq!(Archive::reopen(&info, None, &Arc::default()).err(), Some(Error::Changed));
}
