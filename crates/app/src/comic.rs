//! Pictures that belong together as a book: recognizing comics by their names, telling books apart, and finding
//! the volume before and after.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use dz_engine::{names, util};

use crate::paper;
use crate::tree::{kind_of, Kind};
use crate::viewer::Origin;

/// Archives that never hold anything but comics.
pub fn is_comic_file(path: &Path) -> bool {
    matches!(names::extension(&name_of(path)).as_str(), "cbz" | "cbr" | "cb7" | "cbt")
}

/// Whether there is a comic in an archive or folder: because of what kind of file it is, or `by_name`. PDF files consist of
/// pages, too.
pub fn is_comic(origin: &Origin, by_name: bool) -> bool {
    // That is a single picture, and no name of anybody's file.
    if matches!(origin, Origin::Dropped(_)) {
        return false;
    }
    let path = origin.path();
    let is_certain = is_comic_file(path) || paper::is_pdf(path);
    if is_certain || !by_name {
        return is_certain;
    }
    let name = name_of(path);
    let title = if matches!(origin, Origin::Archive(_)) { names::split_extension(&name).0 } else { &name };
    let shelf = path.parent().map(name_of).unwrap_or_default();
    has_volume(title) || has_word(title) || has_word(&shelf)
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn has_word(name: &str) -> bool {
    const WORDS: [&str; 10] = ["만화", "코믹", "웹툰", "단행본", "comic", "manga", "manhwa", "webtoon", "漫画", "コミック"];
    let name = name.to_lowercase();
    WORDS.iter().any(|w| name.contains(w))
}

/// "3권", "제12화", "vol.3", "v02", "Chapter 104", "第3巻".
fn has_volume(name: &str) -> bool {
    let letters: Vec<char> = name.to_lowercase().chars().collect();
    let mut at = 0;
    while at < letters.len() {
        let length = letters[at..].iter().take_while(|c| c.is_ascii_digit()).count();
        if length == 0 {
            at += 1;
            continue;
        }
        let (start, end) = (at, at + length);
        at = end;
        let space = letters[end..].iter().take_while(|c| **c == ' ').count();
        let after = letters.get(end + space).copied();
        let ends_there = letters.get(end + space + 1).is_none_or(|c| !c.is_alphanumeric());
        match after {
            Some('권' | '巻' | '卷') => return true,
            // "2024 화성 여행" is something else.
            Some('화' | '話' | '话') if ends_there => return true,
            _ => {}
        }
        let gap = letters[..start].iter().rev().take_while(|c| matches!(c, ' ' | '.' | '_' | '-' | '#')).count();
        let word: String = letters[..start - gap].iter().rev().take_while(|c| c.is_ascii_alphabetic()).collect();
        let word: String = word.chars().rev().collect();
        match word.as_str() {
            "vol" | "volume" | "chapter" | "ch" | "ep" | "episode" => return true,
            // Phones and cameras are called v30 and c220, so only with a leading zero.
            "v" | "c" if gap == 0 && length > 1 && letters[start] == '0' => return true,
            _ => {}
        }
    }
    false
}

// ---- telling books apart ----

/// Numbers that stand for a book, so that the registry does not have to hold a list of names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keys {
    /// The same archive is recognized in another folder as well.
    pub own: u64,
    /// All volumes in one folder.
    pub series: u64,
}

pub fn keys(origin: &Origin) -> Keys {
    let path = origin.path();
    let own = match origin {
        Origin::Archive(_) => key_of_file(&name_of(path), path.metadata().map_or(0, |m| m.len())),
        Origin::Folder(_) | Origin::Dropped(_) => key_of_folder(path),
    };
    let shelf = path.parent().unwrap_or(Path::new("")).to_string_lossy().to_lowercase();
    Keys { own, series: hash(&format!("{shelf}|{}", series(&name_of(path)))) }
}

/// The number of a book without a look at the disk.
pub fn key_of_file(name: &str, size: u64) -> u64 {
    hash(&format!("{}|{size}", name.to_lowercase()))
}

pub fn key_of_folder(path: &Path) -> u64 {
    hash(&path.to_string_lossy().to_lowercase())
}

/// What is in the file of a book, see [`print_in`]. Folders are known by their place, which no two of them share.
pub fn print_of(origin: &Origin) -> Option<u64> {
    match origin {
        Origin::Archive(path) => print_in(std::fs::File::open(path).ok()?),
        Origin::Folder(_) | Origin::Dropped(_) => None,
    }
}

/// Another number for the contents of a book, because two of them may have the same name and length. Of large files, only
/// some parts are read. Archives have the list of everything in them at the beginning or at the end, with checksums. These
/// numbers are stored as well.
pub fn print_in(mut file: impl Read + Seek) -> Option<u64> {
    const SMALL: u64 = 1 << 20;
    const PART: u64 = 64 << 10;
    let length = file.seek(SeekFrom::End(0)).ok()?;
    let parts = if length <= SMALL { vec![(0, length)] } else { (0..4).map(|n| ((length - PART) / 3 * n + (length - PART) % 3 * n / 3, PART)).collect() };
    let mut data = Vec::new();
    for (start, count) in parts {
        file.seek(SeekFrom::Start(start)).ok()?;
        file.by_ref().take(count).read_to_end(&mut data).ok()?;
    }
    Some(util::fnv1a(&data))
}

/// What the names of all volumes have in common: everything before the number.
fn series(name: &str) -> String {
    let title = names::split_extension(name).0;
    let before = |at: usize| name[..at].trim_end_matches([' ', '.', '_', '-', '(', '[', '#', '제', '第']).to_lowercase();
    // Not in the extension, because there is a number in "cb7" and "7z" as well.
    let common = before(title.find(|c: char| c.is_ascii_digit()).unwrap_or(title.len()));
    if common.is_empty() { before(number_after_title(title)) } else { common }
}

/// Where the number of the volume is in a title that begins with another number, like "20세기 소년 1권" or
/// "[2024] 산행 02". 0 for "01", "1부 3화" and so on: there it comes first.
fn number_after_title(title: &str) -> usize {
    let letters: Vec<(usize, char)> = title.char_indices().collect();
    let count = |at: usize, wanted: fn(char) -> bool| letters[at..].iter().take_while(|(_, c)| wanted(*c)).count();
    let mut in_brackets = false;
    let mut at = 0;
    while at < letters.len() {
        in_brackets = match letters[at].1 {
            '[' | '(' => true,
            ']' | ')' => false,
            _ => in_brackets,
        };
        let digits = count(at, |c| c.is_ascii_digit());
        if digits == 0 || in_brackets {
            at += 1;
            continue;
        }
        // Units like "권" and "부" are short. Anything longer makes the number a part of a word.
        let word = count(at + digits, char::is_alphabetic);
        if word < 2 {
            return letters[at].0;
        }
        at += digits + word;
    }
    0
}

/// FNV-1a. The numbers are stored, so they must never change.
fn hash(text: &str) -> u64 {
    text.bytes().fold(0xCBF2_9CE4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01B3))
}

// ---- neighbours ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Volumes {
    pub before: Option<PathBuf>,
    pub after: Option<PathBuf>,
}

impl Volumes {
    /// Looks around in the folder, which may take a moment.
    pub fn find(origin: &Origin) -> Volumes {
        match origin {
            Origin::Archive(path) => Volumes::of_archive(path),
            Origin::Folder(path) => Volumes::of_folder(path),
            Origin::Dropped(_) => None,
        }
        .unwrap_or_default()
    }

    pub fn get(&self, forward: bool) -> Option<&PathBuf> {
        if forward { self.after.as_ref() } else { self.before.as_ref() }
    }

    fn of_archive(path: &Path) -> Option<Volumes> {
        // The same story is often there as a comic and as a book with text, which do not belong together.
        let own = name_of(path);
        let is_wanted = |name: &str| match kind_of(&own) {
            Kind::Book => kind_of(name) == Kind::Book,
            Kind::Paper => names::extension(name) == names::extension(&own),
            _ => kind_of(name) == Kind::Archive,
        };
        let files: Vec<PathBuf> = std::fs::read_dir(path.parent()?)
            .ok()?
            .flatten()
            .filter(|e| is_wanted(&e.file_name().to_string_lossy()) && e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .collect();
        let files = sorted(names::distinct_archives(&files));
        let at = files.iter().position(|f| is_same(f, path))?;
        let belongs = |other: &&PathBuf| {
            is_comic_file(path) && is_comic_file(other) || series(&name_of(path)) == series(&name_of(other))
        };
        let before = at.checked_sub(1).and_then(|i| files.get(i)).filter(belongs).cloned();
        Some(Volumes { before, after: files.get(at + 1).filter(belongs).cloned() })
    }

    fn of_folder(path: &Path) -> Option<Volumes> {
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        let folders = std::fs::read_dir(path.parent()?)
            .ok()?
            .flatten()
            .filter(|e| {
                use std::os::windows::fs::MetadataExt;
                e.metadata().is_ok_and(|m| m.is_dir() && m.file_attributes() & HIDDEN_OR_SYSTEM == 0)
            })
            .map(|e| e.path())
            .collect();
        let folders = sorted(folders);
        let at = folders.iter().position(|f| is_same(f, path))?;
        let has_pictures = |folder: &&PathBuf| {
            std::fs::read_dir(folder).is_ok_and(|mut list| list.any(|e| e.is_ok_and(|e| kind_of(&e.file_name().to_string_lossy()) == Kind::Image)))
        };
        // Folders with something else in between do not end the series, but do not search through half a disk either.
        const REACH: usize = 6;
        Some(Volumes {
            before: folders[..at].iter().rev().take(REACH).find(has_pictures).cloned(),
            after: folders[at + 1..].iter().take(REACH).find(has_pictures).cloned(),
        })
    }
}

fn is_same(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_by_cached_key(|p| names::sort_key(&name_of(p)));
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of 2×1 pixels in one shade of grey.
    fn picture(grey: u8) -> Vec<u8> {
        let mut data = b"BM\x3E\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x02\0\0\0\x01\0\0\0\x01\0\x18\0".to_vec();
        data.extend([0; 24]);
        data.extend([grey; 6]);
        data.extend([0; 2]);
        data
    }

    /// 7-Zip only reads RAR archives, so this one is put together by hand, with nothing compressed.
    fn rar(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let crc = |data: &[u8]| !data.iter().fold(!0u32, |sum, b| (0..8).fold(sum ^ *b as u32, |s, _| s >> 1 ^ (0xEDB8_8320 * (s & 1))));
        let block = |kind: u8, flags: u16, rest: &[u8]| {
            let mut head = vec![kind];
            head.extend(flags.to_le_bytes());
            head.extend((rest.len() as u16 + 7).to_le_bytes());
            head.extend(rest);
            let sum = crc(&head) as u16;
            [sum.to_le_bytes().to_vec(), head].concat()
        };
        let mut all = b"Rar!\x1A\x07\0".to_vec();
        all.extend(block(0x73, 0, &[0; 6]));
        for (name, data) in files {
            let mut rest = Vec::new();
            rest.extend((data.len() as u32).to_le_bytes());
            rest.extend((data.len() as u32).to_le_bytes());
            rest.push(2); // made on Windows
            rest.extend(crc(data).to_le_bytes());
            rest.extend([0x00, 0x60, 0x99, 0x59, 20, 0x30]); // 2024-12-25 12:00, needs version 2.0, stored
            rest.extend((name.len() as u16).to_le_bytes());
            rest.extend(0x20u32.to_le_bytes());
            rest.extend(name.as_bytes());
            all.extend(block(0x74, 0x8000, &rest));
            all.extend(data);
        }
        all.extend(block(0x7B, 0x4000, &[]));
        all
    }

    #[test]
    fn comics_in_rar_archives_can_be_read() {
        use crate::{decode, loader::Detail, store::Store, tree::Tree};
        use dz_engine::{create, Archive, Control, OpenOptions};

        let root = std::env::temp_dir().join(format!("dz-comic-{}", dz_engine::util::unique_id()));
        std::fs::create_dir_all(&root).unwrap();
        let pages = [("extra\\1.bmp", 110), ("10.bmp", 100), ("2.bmp", 20), ("1.bmp", 10)];
        std::fs::write(root.join("산행 1권.cbr"), rar(&pages.map(|(name, grey)| (name, picture(grey))))).unwrap();
        // Many files with this name are something else inside.
        let files = [("1.bmp", 10), ("2.bmp", 20)].map(|(name, grey)| {
            std::fs::write(root.join(name), picture(grey)).unwrap();
            root.join(name)
        });
        let kind = create::CreateOptions::new(root.join("산행 2권.cbr"), create::Kind::Zip);
        create::create(&files, &kind, &Default::default()).unwrap();

        let _imaging = decode::ImagingThread::new();
        let shades = |name: &str| -> (String, Vec<u8>) {
            let path = root.join(name);
            assert!(is_comic_file(&path) && kind_of(name) == Kind::Archive);
            let info = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
            let tree = Tree::build(&info);
            let pictures: Vec<u32> = tree.images_below(0).iter().map(|n| info.items[tree.get(*n).item.unwrap() as usize].index).collect();
            let store = Store::archive(info.clone(), None, &pictures);
            let shade = |picture: &u32| {
                let data = store.read(*picture, &Control::default()).unwrap();
                let page = decode::decode(&data, Detail::Fit(100, 100)).unwrap();
                assert_eq!((page.width, page.height), (2, 1));
                page.frames[0].0.data[0]
            };
            (info.format.clone(), pictures.iter().map(shade).collect())
        };
        assert_eq!(shades("산행 1권.cbr"), ("Rar".into(), vec![10, 20, 100, 110]));
        assert_eq!(shades("산행 2권.cbr"), ("zip".into(), vec![10, 20]));
        // One volume leads to the next, whatever is inside.
        assert_eq!(Volumes::find(&Origin::Archive(root.join("산행 1권.cbr"))).after, Some(root.join("산행 2권.cbr")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comics_are_recognized_by_name() {
        for name in [
            "산행일기 01권.zip", "산행일기 3 권 (완).7z", "제12화.zip", "웹툰 모음.zip", "Climbing vol.3.rar", "Climbing v02 (2020).zip",
            "Climbing c012.zip", "Climbing - Chapter 104.zip", "登山日記 第3巻.zip", "登山日記 12話.zip", "무엇이든.cbz", "12화 완결.zip",
        ] {
            assert!(is_comic(&Origin::Archive(Path::new(r"D:\모음").join(name)), true), "{name}");
        }
        for name in [
            "여행 사진.zip", "2024 화성 여행.zip", "LG V30 사진.zip", "2023-08-15.zip", "제3회 동창회.zip", "backup 2.zip", "IMG_2301.zip", "Archive 104.zip",
        ] {
            assert!(!is_comic(&Origin::Archive(Path::new(r"D:\모음").join(name)), true), "{name}");
        }
        let folder = |path: &str, by_name| is_comic(&Origin::Folder(path.into()), by_name);
        assert!(folder(r"D:\만화\산행일기", true) && folder(r"D:\받은 것\산행일기 12화", true));
        assert!(!folder(r"D:\사진\2026 제주도", true));
        // Whoever does not want this still reads comic files like a book.
        assert!(!folder(r"D:\만화\산행일기", false) && is_comic(&Origin::Archive(r"D:\무엇이든.cbz".into()), false));
    }

    #[test]
    fn volumes_belong_to_a_series() {
        assert_eq!(series("산행일기 01권.cbz"), "산행일기");
        assert_eq!(series("산행일기 제12화 - 정상.zip"), "산행일기");
        assert_eq!(series("[작가] Climbing v02 (2020).zip"), "[작가] climbing v");
        assert_eq!(series("단편.zip"), "단편");
        for name in ["산행.cb7", "산행 1권.cb7", "산행.7z", "산행 2권.7z", "산행 3권.zip"] {
            assert_eq!(series(name), "산행", "{name}");
        }
        for name in ["01.zip", "3화.zip", "01 - 정상 2.zip", "1부 3화.zip", "2024-05-01 산행.zip", "1일차.zip", "(1) 산행.zip"] {
            assert_eq!(series(name), "", "{name}");
        }
        assert_eq!(series("20세기 소년 1권.zip"), "20세기 소년");
        assert_eq!(series("3월의 라이온 02 (완).cbz"), "3월의 라이온");
        assert_eq!(series("[2024] 산행 03.7z"), "[2024] 산행");
        let key = |p: &str| keys(&Origin::Archive(p.into()));
        let (a, b) = (key(r"D:\만화\산행일기 01권.cbz"), key(r"D:\만화\산행일기 02권.cbz"));
        assert!(a.series == b.series && a.own != b.own);
        assert_eq!(key(r"E:\다른 곳\산행일기 01권.cbz").own, a.own);
        assert_ne!(key(r"E:\다른 곳\산행일기 01권.cbz").series, a.series);
        // These numbers are in people's registries.
        assert_eq!(hash(""), 0xCBF2_9CE4_8422_2325);
        assert_eq!(hash("a"), 0xAF63_DC4C_8601_EC8C);
    }

    #[test]
    fn what_is_in_a_book_tells_it_apart() {
        use std::io::Cursor;
        let print = |data: &[u8]| print_in(Cursor::new(data)).unwrap();
        assert_eq!(print(b"a"), hash("a"));
        // Of the same length, as two texts with the same name may be.
        assert_ne!(print("abc ".repeat(30).as_bytes()), print("하늘이땅".repeat(10).as_bytes()));
        let large: Vec<u8> = (0..3_000_001u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        for at in [0, 1_000_000, 2_000_000, large.len() - 1] {
            let mut other = large.clone();
            other[at] ^= 1;
            assert_ne!(print(&large), print(&other), "{at}");
        }
        let root = std::env::temp_dir().join(format!("dz-print-{}", util::unique_id()));
        std::fs::create_dir_all(root.join("다른 곳")).unwrap();
        let books = ["book.txt", "다른 곳/book.txt"].map(|name| root.join(name));
        books.iter().for_each(|book| std::fs::write(book, &large).unwrap());
        // The same one is known wherever it is.
        let [one, other] = books.map(|book| print_of(&Origin::Archive(book)));
        assert!(one == other && one == Some(print(&large)));
        assert!(print_of(&Origin::Folder(root.clone())).is_none() && print_of(&Origin::Archive(root.join("없는 것.zip"))).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finds_the_volumes_around() {
        let root = std::env::temp_dir().join(format!("dz-volumes-{}", dz_engine::util::unique_id()));
        for folder in ["1화", "2화", "2화 자료", "10화"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            let file = if folder.ends_with("자료") { "a.txt" } else { "1.jpg" };
            std::fs::write(root.join(folder).join(file), "x").unwrap();
        }
        for file in ["산행 1권.zip", "산행 2권.zip", "산행 10권.zip", "다른 것.zip", "a.cbz", "b.cbz", "나뉜 1.7z.001", "나뉜 1.7z.002", "나뉜 2.7z.001"] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        let names = |v: Volumes| [v.before, v.after].map(|p| p.map_or(String::new(), |p| name_of(&p)));
        let archive = |name: &str| names(Volumes::find(&Origin::Archive(root.join(name))));
        assert_eq!(archive("산행 1권.zip"), ["", "산행 2권.zip"]);
        assert_eq!(archive("산행 2권.zip"), ["산행 1권.zip", "산행 10권.zip"]);
        assert_eq!(archive("산행 10권.zip"), ["산행 2권.zip", ""]);
        assert_eq!(archive("a.cbz"), ["", "b.cbz"]);
        assert_eq!(archive("나뉜 1.7z.001"), ["", "나뉜 2.7z.001"]);
        assert_eq!(archive("없는 것.zip"), ["", ""]);
        let folder = |name: &str| names(Volumes::find(&Origin::Folder(root.join(name))));
        assert_eq!(folder("2화"), ["1화", "10화"]);
        assert_eq!(folder("1화"), ["", "2화"]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
