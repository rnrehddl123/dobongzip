//! Creating archives and changing existing ones.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use windows_core::{implement, Interface, HRESULT};

use crate::archive::{Archive, Item, OpenOptions as ArchiveOptions};
use crate::crc::Crc;
use crate::error::{os_message, Error, Result};
use crate::extract::{when_free, Held, Problem, Progress};
use crate::identity::{self, Identity, Protected, Seen};
use crate::lang::tr;
use crate::trf;
use crate::names;
use crate::originals::Originals;
use crate::sevenzip::*;
use crate::streams::{hresult_from_io, lock, Failure, Files, InStream, ReadAt, Sink, Target};
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    SevenZip,
}

impl Kind {
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Zip => "zip",
            Kind::SevenZip => "7z",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Stores photos, videos and other already compressed data as is.
    Auto,
    Store,
    Fast,
    Normal,
    High,
    Best,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Deflate,
    Deflate64,
    Bzip2,
    Lzma,
    Lzma2,
    Ppmd,
}

impl Method {
    /// What a format can hold. The first is the usual one, which every other program understands as well.
    pub fn of(kind: Kind) -> &'static [Method] {
        match kind {
            Kind::Zip => &[Method::Deflate, Method::Deflate64, Method::Bzip2, Method::Lzma, Method::Ppmd],
            Kind::SevenZip => &[Method::Lzma2, Method::Lzma, Method::Ppmd, Method::Bzip2],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Method::Deflate => "Deflate",
            Method::Deflate64 => "Deflate64",
            Method::Bzip2 => "BZip2",
            Method::Lzma => "LZMA",
            Method::Lzma2 => "LZMA2",
            Method::Ppmd => "PPMd",
        }
    }

    /// The others always look back over the same short distance.
    pub fn has_dictionary(self) -> bool {
        matches!(self, Method::Lzma | Method::Lzma2 | Method::Ppmd)
    }

    pub fn has_word_size(self) -> bool {
        self != Method::Bzip2
    }
}

#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub output: PathBuf,
    pub kind: Kind,
    pub level: Level,
    /// `None` takes the usual one. For this and the next four, that leaves the choice to 7-Zip.
    pub method: Option<Method>,
    /// In bytes: how far back LZMA looks for repetitions, or the memory that PPMd works with.
    pub dictionary: Option<u64>,
    /// How long the repetitions are that are looked for, or how many characters PPMd remembers.
    pub word_size: Option<u32>,
    /// 7z only: how many bytes are compressed as one piece. With 0, every file is on its own.
    pub solid: Option<u64>,
    pub threads: Option<u32>,
    /// ZIP only: the old encryption. The Windows Explorer can open it, and so can anyone with some patience.
    pub weak_encryption: bool,
    /// Store when files were created and opened as well, not only when they were changed.
    pub all_times: bool,
    /// Files and folders with such names stay out, see [`names::matches`].
    pub leave_out: Vec<String>,
    pub password: Option<String>,
    /// 7z only: hide the file list as well.
    pub encrypt_names: bool,
    pub volume_size: Option<u64>,
}

impl CreateOptions {
    pub fn new(output: PathBuf, kind: Kind) -> Self {
        CreateOptions {
            output,
            kind,
            level: Level::Auto,
            method: None,
            dictionary: None,
            word_size: None,
            solid: None,
            threads: None,
            weak_encryption: false,
            all_times: false,
            leave_out: Vec::new(),
            password: None,
            encrypt_names: false,
            volume_size: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Created {
    /// The archive, or its first volume.
    pub output: PathBuf,
    pub volumes: Vec<PathBuf>,
    pub files: u64,
    /// Files that could not be read and are missing from the archive.
    pub failures: Vec<Problem>,
    /// Something stayed out because of its name, and it was more than what Windows leaves everywhere.
    pub left_out: bool,
    /// The volumes as they were when they were finished. `None` where nobody can tell.
    seen: Vec<Option<Seen>>,
    /// What has to be in the archive now.
    contents: Vec<Content>,
    /// For deleting what is in the archive now.
    pub originals: Originals,
}

#[derive(Debug, Clone)]
struct Content {
    /// Path in the archive, with `/` separators.
    path: String,
    is_dir: bool,
    size: u64,
    /// Of what 7-Zip has read. `None` if it did not read everything.
    crc: Option<u32>,
}

/// The ZIP format defines no encoding for passwords, so 7-Zip accepts plain ASCII only.
pub fn password_is_valid(kind: Kind, password: &str) -> bool {
    match kind {
        Kind::Zip => password.len() <= 99 && password.bytes().all(|b| (0x20..0x7F).contains(&b)),
        Kind::SevenZip => true,
    }
}

/// Something to put into an archive.
struct Source {
    path: PathBuf,
    /// Name inside the archive, with backslashes.
    name: String,
    is_dir: bool,
    size: u64,
    attributes: u32,
    created: u64,
    accessed: u64,
    modified: u64,
}

#[derive(Default)]
struct Scan {
    found: Vec<Source>,
    failures: Vec<Problem>,
    /// See [`Created::left_out`].
    left_out: bool,
    /// What stayed out and is nothing but junk.
    junk: Junk,
}

/// Files that nobody would miss, as they are now, and the folders that hold nothing else.
#[derive(Default)]
struct Junk {
    files: Vec<(PathBuf, Option<Identity>)>,
    folders: Vec<PathBuf>,
}

/// An archive that must not get into itself, by whatever name.
struct Itself {
    place: Protected,
    size: u64,
}

impl Itself {
    fn is(&self, path: &Path, meta: &fs::Metadata) -> bool {
        // Hardly any file is as long, and only then it is worth opening it.
        self.place.is_place(path) || meta.is_file() && meta.len() == self.size && self.place.is_file(path)
    }
}

/// `exclude` stays out without a word.
fn scan(sources: &[PathBuf], prefix: &str, exclude: Option<&Itself>, leave_out: &[String]) -> Scan {
    let Scan { mut found, mut failures, mut left_out, mut junk } = Scan::default();
    let mut roots = HashSet::new();
    let mut stack = Vec::new();
    let is_unwanted = |name: Option<&OsStr>| {
        let name = name.unwrap_or_default().to_string_lossy();
        leave_out.iter().any(|pattern| names::matches(pattern, &name))
    };
    // Whoever picks nothing but such files wants to have them.
    let wants_all = sources.iter().all(|s| is_unwanted(s.file_name()));
    let mut stays_out = |path: &Path| {
        let unwanted = is_unwanted(path.file_name());
        if unwanted {
            match junk_in(path) {
                Some(mut more) => {
                    junk.files.append(&mut more.files);
                    junk.folders.append(&mut more.folders);
                }
                None => left_out = true,
            }
        }
        unwanted
    };
    for path in sources.iter().rev() {
        if !wants_all && stays_out(path) {
            continue;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        // "D:\" has no name of its own.
        let name = name.unwrap_or_else(|| path.to_string_lossy().replace([':', '\\', '/'], ""));
        let (stem, ext) = if path.is_dir() { (name.as_str(), "") } else { names::split_extension(&name) };
        // Files with equal names from different folders.
        let unique = std::iter::once(name.clone())
            .chain((2..).map(|n| format!("{stem} ({n}){ext}")))
            .find(|n| roots.insert(n.to_lowercase()))
            .unwrap();
        stack.push((path.clone(), format!("{prefix}{unique}")));
    }
    while let Some((path, name)) = stack.pop() {
        let mut fail = |e: &io::Error| {
            failures.push(Problem { path: path.to_string_lossy().into_owned(), reason: os_message(e) });
        };
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                fail(&e);
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            // Following links could loop forever or pull in unrelated folders.
            fail(&io::Error::other(tr("바로가기 링크는 넣지 않음", "Links are not added")));
            continue;
        }
        if exclude.is_some_and(|archive| archive.is(&path, &meta)) {
            continue;
        }
        if meta.is_dir() {
            match fs::read_dir(&path) {
                Ok(entries) => {
                    let (mut children, errors) = split_results(entries.map(|e| e.map(|e| e.file_name())));
                    // What cannot be listed is missing as well.
                    errors.iter().for_each(fail);
                    children.retain(|name| !stays_out(&path.join(name)));
                    // The last one comes off the stack first.
                    children.sort_by_cached_key(|name| Reverse(names::sort_key(&name.to_string_lossy())));
                    for child in children {
                        stack.push((path.join(&child), format!("{name}\\{}", child.to_string_lossy())));
                    }
                }
                Err(e) => fail(&e),
            }
        }
        found.push(Source {
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            attributes: meta.file_attributes(),
            created: meta.creation_time(),
            accessed: meta.last_access_time(),
            modified: meta.last_write_time(),
            path,
            name,
        });
    }
    Scan { found, failures, left_out, junk }
}

fn split_results(entries: impl Iterator<Item = io::Result<OsString>>) -> (Vec<OsString>, Vec<io::Error>) {
    let (mut names, mut errors) = (Vec::new(), Vec::new());
    for entry in entries {
        match entry {
            Ok(name) => names.push(name),
            Err(e) => errors.push(e),
        }
    }
    (names, errors)
}

/// This file or folder with everything in it, if nobody would miss any of it. A folder may be called like junk and hold
/// documents all the same, and so may a file.
fn junk_in(path: &Path) -> Option<Junk> {
    let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let is_junk = |path: &Path, in_mac_folder: bool| {
        let name = name(path);
        names::is_junk(&name) && (in_mac_folder || !names::has_mac_prefix(&name) || is_from_mac(path))
    };
    if !names::is_junk(&name(path)) {
        return None;
    }
    let mut junk = Junk::default();
    let mut stack = vec![(path.to_path_buf(), false)];
    while let Some((path, in_mac_folder)) = stack.pop() {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                let is_mac_folder = in_mac_folder || names::is_mac_folder(&name(&path));
                for entry in fs::read_dir(&path).ok()? {
                    stack.push((entry.ok()?.path(), is_mac_folder));
                }
                junk.folders.push(path);
            }
            Ok(meta) if meta.is_file() && is_junk(&path, in_mac_folder) => {
                let identity = Identity::of(&path).ok();
                junk.files.push((path, identity));
            }
            _ => return None,
        }
    }
    Some(junk)
}

/// Whether this really is what a Mac writes next to another file.
fn is_from_mac(path: &Path) -> bool {
    let mut start = Vec::new();
    let read = File::open(path).and_then(|file| file.take(names::APPLE_DOUBLE.len() as u64).read_to_end(&mut start));
    read.is_ok() && (start.is_empty() || start == names::APPLE_DOUBLE)
}
/// Compressing these again costs time and saves next to nothing.
fn is_compressed(extension: &str) -> bool {
    matches!(
        extension,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "heic" | "mp4" | "mkv" | "mov" | "webm" | "wmv" | "avi" | "m4v"
            | "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "zip" | "7z" | "rar" | "gz" | "xz" | "zst" | "bz2" | "cab"
            | "docx" | "xlsx" | "pptx" | "epub" | "apk" | "jar" | "cbz" | "cbr" | "hwpx"
    )
}

fn compression_level(level: Level, kind: Kind, sources: &[Source]) -> u32 {
    match level {
        Level::Store => 0,
        Level::Fast => 1,
        Level::Normal => 5,
        Level::High => 7,
        Level::Best => 9,
        Level::Auto => {
            let sum = |sizes: &mut dyn Iterator<Item = u64>| sizes.fold(0, u64::saturating_add);
            let total = sum(&mut sources.iter().map(|s| s.size));
            let packed = sum(&mut sources.iter().filter(|s| is_compressed(&names::extension(&s.name))).map(|s| s.size));
            match kind {
                _ if total > 0 && packed as f64 / total as f64 > 0.8 => 0,
                // Deflate gains little from the slow levels.
                Kind::Zip => 3,
                Kind::SevenZip => 5,
            }
        }
    }
}

fn configure(handler: &impl Interface, options: &CreateOptions, level: u32) -> Result<()> {
    if options.password.as_ref().is_some_and(|p| !password_is_valid(options.kind, p)) {
        return Err(Error::Other(tr("ZIP 암호에는 영문·숫자·기호만 쓸 수 있습니다.", "ZIP passwords can only have English letters, digits and symbols.").into()));
    }
    let settings: ISetProperties = handler.cast().map_err(|e| Error::from_hresult(e.code()))?;
    let mut list = vec![("x", PropVar::from_u32(level))];
    match options.kind {
        Kind::Zip => {
            list.push(("cu", PropVar::from_bool(true))); // names in UTF-8, marked as such
            if options.password.is_some() {
                list.push(("em", PropVar::from_text(if options.weak_encryption { "ZipCrypto" } else { "AES256" })));
            }
        }
        Kind::SevenZip => {
            if options.password.is_some() && options.encrypt_names {
                list.push(("he", PropVar::from_bool(true)));
            }
            if let Some(bytes) = options.solid {
                list.push(("s", in_bytes(bytes)));
            }
        }
    }
    if let Some(threads) = options.threads {
        list.push(("mt", PropVar::from_u32(threads.max(1))));
    }
    if options.all_times {
        list.extend(["tc", "ta"].map(|name| (name, PropVar::from_bool(true))));
    }
    // Naming a method would turn "store" into the fastest level of that method.
    if level > 0 {
        list.extend(method_settings(options));
    }
    let names: Vec<Vec<u16>> = list.iter().map(|(n, _)| util::wide_str(n)).collect();
    let names: Vec<*const u16> = names.iter().map(|n| n.as_ptr()).collect();
    let values: Vec<PropVar> = list.into_iter().map(|(_, v)| v).collect();
    let hr = unsafe { settings.SetProperties(names.as_ptr(), values.as_ptr(), values.len() as u32) };
    if hr == S_OK {
        Ok(())
    } else {
        Err(Error::from_hresult(hr))
    }
}

/// A size as 7-Zip reads it.
fn in_bytes(bytes: u64) -> PropVar {
    PropVar::from_text(&format!("{bytes}b"))
}

/// The names are those of the 7-Zip File Manager. In a 7z file, the 0 stands for the first of several methods.
fn method_settings(options: &CreateOptions) -> Vec<(&'static str, PropVar)> {
    let is_zip = options.kind == Kind::Zip;
    let method = options.method.unwrap_or(Method::of(options.kind)[0]);
    let mut list = Vec::new();
    let dictionary = options.dictionary.filter(|_| method.has_dictionary());
    let word_size = options.word_size.filter(|_| method.has_word_size());
    if options.method.is_some() || dictionary.is_some() || word_size.is_some() {
        list.push((if is_zip { "m" } else { "0" }, PropVar::from_text(method.name())));
    }
    if let Some(bytes) = dictionary {
        list.push(match method {
            // 7-Zip refuses numbers beyond these limits.
            Method::Ppmd => (if is_zip { "mem" } else { "0mem" }, in_bytes(bytes.clamp(1 << 20, if is_zip { 256 << 20 } else { 1 << 30 }))),
            _ => (if is_zip { "d" } else { "0d" }, in_bytes(bytes.clamp(64 << 10, 2 << 30))),
        });
    }
    if let Some(word) = word_size {
        let (least, most) = match method {
            Method::Ppmd if is_zip => (2, 16),
            Method::Ppmd => (2, 32),
            Method::Deflate => (3, 258),
            Method::Deflate64 => (3, 257),
            _ => (5, 273),
        };
        let name = match (method, is_zip) {
            (Method::Ppmd, true) => "o",
            (Method::Ppmd, false) => "0o",
            (_, true) => "fb",
            (_, false) => "0fb",
        };
        list.push((name, PropVar::from_u32(word.clamp(least, most))));
    }
    list
}

pub fn create(sources: &[PathBuf], options: &CreateOptions, progress: &Arc<Progress>) -> Result<Created> {
    let library = Library::get().map_err(Error::Other)?;
    let format = library.format(options.kind.extension()).ok_or(Error::NotArchive)?;
    let handler = library.create_out(format).map_err(Error::from_hresult)?;
    // A file that already has the name of the new archive is one like any other: the archive gets another name.
    let Scan { found, mut failures, left_out: by_name, junk } = scan(sources, "", None, &options.leave_out);
    if found.is_empty() {
        return Err(Error::Other(failures.first().map_or(tr("압축할 파일이 없습니다.", "There are no files to compress.").into(), |f| f.reason.clone())));
    }
    configure(&handler, options, compression_level(options.level, options.kind, &found))?;
    // Better now than after an hour of work.
    find_name(options, 1, progress)?;

    let files = found.iter().filter(|s| !s.is_dir).count();
    let changes = Arc::new(found.into_iter().map(Change::Add).collect::<Vec<_>>());
    // Links and unreadable folders. They are not among the files.
    let left_out = failures.len();
    let Written { mut volumes, mut seen, taken } = write_archive(&handler, changes.clone(), options, progress, &mut failures)?;
    // The first volume can turn out to be the only one.
    if options.volume_size.is_some() && volumes.len() == 1 {
        let plain = volumes[0].with_extension("");
        if util::rename_new(&volumes[0], &plain).is_ok() {
            seen[0] = seen[0].map(|seen| seen.moved_to(&plain));
            volumes[0] = plain;
        }
    }
    let files = files.saturating_sub(failures.len() - left_out) as u64;
    let (contents, mut originals) = account_for(sources, &changes, &taken, &failures);
    originals.files.extend(junk.files);
    originals.folders.extend(junk.folders);
    Ok(Created { output: volumes[0].clone(), volumes, files, failures, left_out: by_name, seen, contents, originals })
}

/// What went into the archive, and from where.
fn account_for(sources: &[PathBuf], changes: &[Change], taken: &HashMap<u32, Taken>, failures: &[Problem]) -> (Vec<Content>, Originals) {
    let mut contents = Vec::with_capacity(changes.len());
    let mut originals = Originals { roots: sources.to_vec(), ..Default::default() };
    let failed: HashSet<&str> = failures.iter().map(|f| f.path.as_str()).collect();
    for (index, change) in (0..).zip(changes) {
        let Change::Add(source) = change else { continue };
        let path = source.name.replace('\\', "/");
        if source.is_dir {
            contents.push(Content { path, is_dir: true, size: 0, crc: None });
            originals.folders.insert(source.path.clone());
            continue;
        }
        if failed.contains(source.path.to_string_lossy().as_ref()) {
            continue;
        }
        let (size, crc, identity) = match taken.get(&index) {
            Some(taken) => (taken.size, lock(&taken.sum).of(taken.size), taken.identity),
            // Nobody asks for the contents of an empty file.
            None => {
                let identity = Identity::of(&source.path).ok().filter(|i| (i.size, i.modified) == (0, source.modified));
                (source.size, (source.size == 0).then_some(Crc::default().value()), identity)
            }
        };
        contents.push(Content { path, is_dir: false, size, crc });
        originals.files.insert(source.path.clone(), identity);
    }
    (contents, originals)
}

/// Reads a finished archive back completely. Used before deleting the originals.
pub fn verify(path: &Path, password: Option<String>, progress: &Arc<Progress>) -> Result<Vec<Problem>> {
    let options = ArchiveOptions { password, control: progress.control.clone(), ..Default::default() };
    let archive = Archive::open(path, &options)?;
    test(&archive, progress)
}

/// Length and checksum, as far as it is known.
type Measure = (u64, Option<u32>);

/// Like [`verify_and_hold`], for whoever does not need the files to stay as they are.
pub fn verify_created(created: &Created, password: Option<String>, progress: &Arc<Progress>) -> Result<Vec<Problem>> {
    verify_and_hold(created, password, progress).map(|(problems, _)| problems)
}

/// Like [`verify`], and makes sure that everything is in there that was meant to be, with the same contents. From then on,
/// nobody can change or replace the archive until the result is dropped. If it is another one by now and there is
/// nothing else to say about that, the error is [`Error::Changed`].
pub fn verify_and_hold(created: &Created, password: Option<String>, progress: &Arc<Progress>) -> Result<(Vec<Problem>, Held)> {
    let mut held = Held::default();
    let mut is_same = true;
    for (volume, seen) in created.volumes.iter().zip(&created.seen) {
        let unreadable = |e: io::Error| Error::io(tr("압축파일을 확인하지", "check the archive"), volume, &e);
        let file = when_free(|| identity::hold(volume)).map_err(unreadable)?;
        is_same &= match seen {
            Some(seen) => seen.is(&file).map_err(unreadable)?,
            None => false,
        };
        held.files.push(file);
    }
    let options = ArchiveOptions { password, control: progress.control.clone(), ..Default::default() };
    let archive = Archive::open(&created.output, &options)?;
    let sums = Arc::new(Mutex::new(HashMap::new()));
    let mut problems = run_test(&archive, progress, Some(sums.clone()))?;
    let sums = std::mem::take(&mut *lock(&sums));

    let mut there: HashMap<(&str, bool), Vec<Measure>> = HashMap::new();
    for item in &archive.info.items {
        let contents = if item.is_dir { (0, None) } else { sums.get(&item.index).map_or((item.size.unwrap_or(0), None), |(size, crc)| (*size, Some(*crc))) };
        there.entry((item.path.as_str(), item.is_dir)).or_default().push(contents);
    }
    for content in &created.contents {
        let same_name = there.get_mut(&(content.path.as_str(), content.is_dir)).filter(|list| !list.is_empty());
        let reason = match same_name {
            Some(list) => {
                let wanted = (content.size, content.crc);
                let is_wanted = |found: &Measure| *found == wanted && (content.is_dir || content.crc.is_some());
                match list.iter().position(is_wanted) {
                    Some(at) => {
                        list.swap_remove(at);
                        continue;
                    }
                    None if list.swap_remove(0).0 != content.size => tr("압축하는 동안 파일이 바뀜", "The file changed while it was being compressed"),
                    None => tr("압축파일에 들어 있는 내용이 원본과 다름", "The content in the archive differs from the original"),
                }
            }
            None => tr("압축파일에 들어 있지 않음", "Not in the archive"),
        };
        problems.push(Problem { path: content.path.clone(), reason: reason.into() });
    }
    let more = there.into_iter().flat_map(|((path, _), rest)| rest.into_iter().map(move |_| path));
    problems.extend(more.map(|path| Problem { path: path.to_string(), reason: tr("넣지 않은 항목이 들어 있음", "The archive contains an item that was not added").into() }));
    // Another file whose name goes on where this archive ends would be deleted and moved along with it.
    let key = |path: &Path| path.to_string_lossy().to_lowercase();
    if problems.is_empty() && !archive.info.volumes.iter().map(|v| key(v)).eq(created.volumes.iter().map(|v| key(v))) {
        let other = archive.info.volumes.iter().find(|v| !created.volumes.iter().any(|c| key(c) == key(v))).unwrap_or(&created.output);
        problems.push(Problem { path: other.to_string_lossy().into_owned(), reason: tr("만든 파일과 다시 읽은 분할 파일의 목록이 다름", "The volumes found when reading the archive again are not the ones that were created").into() });
    }
    if problems.is_empty() && !is_same { Err(Error::Changed) } else { Ok((problems, held)) }
}
/// Decompresses everything without writing it and lists damaged files, and what is wrong with the archive as a whole.
pub fn test(archive: &Archive, progress: &Arc<Progress>) -> Result<Vec<Problem>> {
    run_test(archive, progress, None)
}

/// Length and checksum of what really came out, by the number of the item.
type Sums = Arc<Mutex<HashMap<u32, (u64, u32)>>>;

fn run_test(archive: &Archive, progress: &Arc<Progress>, sums: Option<Sums>) -> Result<Vec<Problem>> {
    let indices: Vec<u32> = archive.info.items.iter().filter(|i| !i.is_dir).map(|i| i.index).collect();
    progress.start(archive.info.unpacked_size(), indices.len() as u64);

    let sink = Arc::new(TestSink {
        progress: progress.clone(),
        names: archive.info.items.iter().map(|i| (i.index, i.path.clone())).collect(),
        problems: Mutex::default(),
        sums,
        current: Mutex::default(),
    });
    // When only testing, 7-Zip keeps the contents to itself.
    archive.run(&indices, sink.sums.is_none(), sink.clone())?;
    // What came out right of a list that ends too early does not make the archive a good one.
    let mut problems = archive.info.defects();
    problems.append(&mut lock(&sink.problems));
    Ok(problems)
}

struct TestSink {
    progress: Arc<Progress>,
    names: std::collections::HashMap<u32, String>,
    problems: Mutex<Vec<Problem>>,
    sums: Option<Sums>,
    current: Mutex<Option<Arc<Summing>>>,
}

/// Adds up a file and forgets it.
#[derive(Default)]
struct Summing(Mutex<(u64, Crc)>);

impl Target for Summing {
    fn write(&self, data: &[u8]) -> Result<()> {
        let mut sum = lock(&self.0);
        sum.0 += data.len() as u64;
        sum.1.update(data);
        Ok(())
    }
}

impl Sink for TestSink {
    fn begin(&self, index: u32) -> Result<Option<Arc<dyn Target>>> {
        if let Some(name) = self.names.get(&index) {
            self.progress.set_current(name.rsplit('/').next().unwrap_or(name));
        }
        let target = self.sums.as_ref().map(|_| Arc::new(Summing::default()));
        *lock(&self.current) = target.clone();
        Ok(target.map(|target| target as Arc<dyn Target>))
    }

    fn end(&self, index: u32, result: i32) -> Result<()> {
        if let (Some(sums), Some(sum)) = (&self.sums, lock(&self.current).take()) {
            let (size, crc) = *lock(&sum.0);
            lock(sums).insert(index, (size, crc.value()));
        }
        if result != op_result::OK {
            let path = self.names.get(&index).cloned().unwrap_or_default();
            lock(&self.problems).push(Problem { path, reason: crate::error::describe_result(result).into() });
        }
        self.progress.files_done.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn total(&self, bytes: u64) {
        self.progress.total.store(bytes, Ordering::Relaxed);
    }

    fn completed(&self, bytes: u64) {
        self.progress.done.store(bytes, Ordering::Relaxed);
    }

    fn proceed(&self) -> bool {
        self.progress.control.proceed()
    }
}

/// Adds files to and removes items from an existing archive. The original is only replaced once the
/// new version is complete, and not at all if a file cannot be read that should replace one in the archive.
/// `leave_out` is the same as for new archives.
///
/// The numbers in `remove` belong to the list in [`Archive::info`]. If the file is another one by now or has other items,
/// it stays as it is, and the error is [`Error::Changed`].
pub fn modify(
    archive: Archive,
    remove: &HashSet<u32>,
    add: &[PathBuf],
    folder: &str,
    leave_out: &[String],
    progress: &Arc<Progress>,
) -> Result<Vec<Problem>> {
    let info = archive.info.clone();
    let kind = match info.format.as_str() {
        "zip" => Kind::Zip,
        "7z" => Kind::SevenZip,
        _ => return Err(Error::Other(tr("ZIP과 7z 파일만 수정할 수 있습니다.", "Only ZIP and 7z files can be changed.").into())),
    };
    if info.is_split() {
        return Err(Error::Other(tr("분할 압축파일은 수정할 수 없습니다.", "Split archives cannot be changed.").into()));
    }
    // Otherwise this would only turn out at the very end.
    if info.path.metadata().is_ok_and(|m| m.permissions().readonly()) {
        return Err(Error::Other(tr("읽기 전용 파일입니다. 파일 속성에서 '읽기 전용'을 풀고 다시 시도하세요.", "The file is read-only. Turn off ‘Read-only’ in its properties and try again.").into()));
    }
    // Two windows that change the same archive take turns. The second one then finds out that its list is out of date.
    let place = info.path.canonicalize().unwrap_or_else(|_| info.path.clone()).to_string_lossy().to_lowercase();
    let turn = util::Exclusive::take(&format!("edit-{:x}", util::fnv1a(place.as_bytes())), || progress.control.proceed());
    let Some(_turn) = turn else {
        return Err(if progress.control.is_cancelled() { Error::Cancelled } else { Error::Other(tr("압축파일을 바꿀 차례를 얻지 못했습니다.", "The archive is busy, so it could not be changed.").into()) });
    };
    archive.check_file()?;
    archive.check_items()?;
    let folder = folder.trim_matches('/');
    let prefix = if folder.is_empty() { String::new() } else { format!("{}\\", folder.replace('/', "\\")) };
    let mut itself = Itself { place: Protected::default(), size: info.packed_size };
    itself.place.add(&info.path);
    let Scan { found, mut failures, .. } = scan(add, &prefix, Some(&itself), leave_out);
    // A new file replaces the one with the same name.
    let staying: Vec<&Item> = info.items.iter().filter(|i| !remove.contains(&i.index)).collect();
    let (replaced, replacements) = find_replaced(&staying, &found)?;
    let mut changes: Vec<Change> = staying.iter().filter(|i| !replaced.contains(&i.index)).map(|i| Change::Keep(i.index)).collect();
    let options = CreateOptions {
        // What stays in a ZIP is copied as it is. Only new files need the password.
        password: archive.password.clone().filter(|_| kind == Kind::SevenZip || !found.is_empty()),
        encrypt_names: info.headers_encrypted,
        ..CreateOptions::new(info.path.clone(), kind)
    };
    let handler: IOutArchive = archive.handler().cast().map_err(|e| Error::from_hresult(e.code()))?;
    configure(&handler, &options, compression_level(Level::Auto, kind, &found))?;
    changes.extend(found.into_iter().map(Change::Add));

    let temporary = info.path.with_file_name(format!("~dz-{}.tmp", util::unique_id()));
    let options = CreateOptions { output: temporary.clone(), ..options };
    let temporary = write_archive(&handler, Arc::new(changes), &options, progress, &mut failures)?.volumes.remove(0);
    drop(handler);
    let give_up = |error: Error| {
        let _ = fs::remove_file(&temporary);
        Err(error)
    };
    // Neither the old file nor the new one would be in there.
    if let Some(lost) = failures.iter().find(|f| replacements.contains(&f.path)) {
        return give_up(Error::Other(trf!("새 파일을 읽지 못해서 압축파일을 바꾸지 않았습니다.\n{}\n{}", "A new file could not be read, so the archive was not changed.\n{}\n{}", lost.path, lost.reason)));
    }
    // As long as it is open here, nobody can write to the old file. All that can have happened is that another file is
    // there now.
    if let Err(error) = archive.check_file() {
        return give_up(error);
    }
    let mut result = fs::rename(&temporary, &info.path);
    if result.is_err() {
        // Not every file system lets go of the name of a file that is still open.
        let known = archive.identity;
        drop(archive);
        if Identity::of(&info.path).ok() != known {
            return give_up(Error::Changed);
        }
        result = fs::rename(&temporary, &info.path);
    }
    match result {
        Ok(()) => Ok(failures),
        Err(e) => give_up(Error::io(tr("압축파일을 바꾸지", "change the archive"), &info.path, &e)),
    }
}

/// Which items the new files take the place of, and the paths of the files that do so. Nothing may get lost that nobody has
/// chosen, so there is an error if that is not clear.
fn find_replaced(present: &[&Item], found: &[Source]) -> Result<(HashSet<u32>, HashSet<String>)> {
    let refuse = |why: &str, path: &str| Err(Error::Other(trf!("{why} 압축파일을 바꾸지 않았습니다.\n{path}", "{why} The archive was not changed.\n{path}")));
    let mut by_name: HashMap<String, Vec<&Item>> = HashMap::new();
    // Not every folder has an item of its own.
    let mut folders: HashSet<String> = HashSet::new();
    for item in present {
        let path = item.path.to_lowercase();
        let mut parent = path.as_str();
        while let Some((folder, _)) = parent.rsplit_once('/') {
            if !folders.insert(folder.to_string()) {
                break;
            }
            parent = folder;
        }
        by_name.entry(path).or_default().push(item);
    }
    let (mut replaced, mut replacements) = (HashSet::new(), HashSet::new());
    for source in found {
        let name = source.name.replace('\\', "/");
        let key = name.to_lowercase();
        let same: &[&Item] = by_name.get(&key).map_or(&[], Vec::as_slice);
        let file_above = key.match_indices('/').any(|(at, _)| by_name.get(&key[..at]).is_some_and(|items| items.iter().any(|i| !i.is_dir)));
        if same.iter().any(|item| item.is_dir != source.is_dir) || !source.is_dir && folders.contains(&key) || file_above {
            return refuse(tr("이름이 같은 파일과 폴더가 있어서", "A file and a folder have the same name."), &name);
        }
        let exact: Vec<&Item> = same.iter().copied().filter(|item| item.path == name).collect();
        match (same, exact.as_slice()) {
            ([], _) => continue,
            // It makes no difference how often a folder is in the list.
            _ if source.is_dir => replaced.extend(same.iter().map(|item| item.index)),
            ([only], _) | (_, [only]) => drop(replaced.insert(only.index)),
            _ => return refuse(tr("이름이 같은 항목이 여럿이라서 어느 것을 바꿀지 알 수 없습니다.", "Several items have the same name, so it is not clear which one to replace."), &name),
        }
        replacements.insert(source.path.to_string_lossy().into_owned());
    }
    Ok((replaced, replacements))
}

enum Change {
    Keep(u32),
    Add(Source),
}

struct Written {
    volumes: Vec<PathBuf>,
    /// See [`Created::seen`].
    seen: Vec<Option<Seen>>,
    /// By the position of the change.
    taken: HashMap<u32, Taken>,
}

/// A file as it was when 7-Zip began to read it.
struct Taken {
    size: u64,
    identity: Option<Identity>,
    sum: Arc<Mutex<Sum>>,
}

/// The checksum of the beginning of a file, as far as it has been read. It does not matter whether some of it is read
/// more than once.
#[derive(Default)]
struct Sum {
    crc: Crc,
    length: u64,
}

impl Sum {
    fn add(&mut self, data: &[u8], offset: u64) {
        let known = self.length.checked_sub(offset).and_then(|known| usize::try_from(known).ok());
        if let Some(new) = known.and_then(|known| data.get(known..)) {
            self.crc.update(new);
            self.length += new.len() as u64;
        }
    }

    /// Of a whole file of this size.
    fn of(&self, size: u64) -> Option<u32> {
        (self.length == size).then(|| self.crc.value())
    }
}

/// A file that adds up what is read from it.
struct Summed {
    files: Files,
    sum: Arc<Mutex<Sum>>,
}

impl ReadAt for Summed {
    fn size(&self) -> u64 {
        self.files.size()
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        let count = self.files.read_at(buffer, offset)?;
        lock(&self.sum).add(&buffer[..count], offset);
        Ok(count)
    }
}

/// Runs the update and moves the result to its final name. Leaves nothing behind on failure.
fn write_archive(
    handler: &IOutArchive,
    changes: Arc<Vec<Change>>,
    options: &CreateOptions,
    progress: &Arc<Progress>,
    failures: &mut Vec<Problem>,
) -> Result<Written> {
    let folder = options.output.parent().unwrap_or(Path::new("")).to_path_buf();
    let total = changes.iter().map(|c| if let Change::Add(s) = c { s.size } else { 0 }).fold(0, u64::saturating_add);
    let files = changes.iter().filter(|c| matches!(c, Change::Add(s) if !s.is_dir)).count();
    progress.start(total, files as u64);

    let base = folder.join(format!("~dz-{}", util::unique_id()));
    let count = changes.len() as u32;
    let failure = Arc::new(Failure::default());
    let unreadable = Arc::new(Mutex::new(Vec::new()));
    let taken = Arc::new(Mutex::new(HashMap::new()));
    let output = Arc::new(Mutex::new(Volumes {
        base,
        limit: options.volume_size.filter(|s| *s > 0),
        parts: Vec::new(),
        position: 0,
        size: 0,
    }));
    let discard = |error: Error| {
        let mut volumes = lock(&output);
        let paths: Vec<_> = volumes.parts.drain(..).map(|(_, path)| path).collect();
        paths.iter().for_each(|p| drop(fs::remove_file(p)));
        Err(error)
    };
    let hr = {
        let stream = IOutStream::from(ArchiveStream { volumes: output.clone(), failure: failure.clone() });
        let callback = IArchiveUpdateCallback::from(UpdateCallback {
            changes,
            password: options.password.clone(),
            progress: progress.clone(),
            failure: failure.clone(),
            unreadable: unreadable.clone(),
            taken: taken.clone(),
        });
        unsafe { handler.UpdateItems(stream.as_raw(), count, callback.as_raw()) }
    };
    if let Some(error) = failure.take() {
        return discard(error);
    }
    if hr != S_OK {
        return discard(match Error::from_hresult(hr) {
            Error::OutOfMemory => Error::Other(tr("메모리가 부족해서 압축하지 못했습니다. 사전 크기를 줄이거나 압축률을 낮춰 보세요.", "There was not enough memory to compress. Try a smaller dictionary or a lower compression level.").into()),
            error => error,
        });
    }
    failures.append(&mut lock(&unreadable));

    let written = std::mem::take(&mut lock(&output).parts);
    let mut seen = Vec::with_capacity(written.len());
    let mut paths = Vec::with_capacity(written.len());
    for (file, path) in written {
        // Left to itself, Windows would still change the time when the file is closed.
        let _ = file.set_modified(SystemTime::now());
        seen.push(Seen::of_file(&file).ok());
        paths.push(path);
    }
    let volumes = if options.volume_size.is_some() { paths.len() } else { 0 };
    let clean_up = |error: Error| {
        paths.iter().for_each(|p| drop(fs::remove_file(p)));
        Err(error)
    };
    for attempt in 0.. {
        let name = match find_name(options, volumes, progress) {
            Ok(name) => name,
            Err(error) => return clean_up(error),
        };
        let targets: Vec<PathBuf> = match volumes {
            0 => vec![folder.join(name)],
            _ => (0..volumes).map(|i| folder.join(volume_name(&name, i))).collect(),
        };
        let Some((done, e)) = paths.iter().zip(&targets).enumerate().find_map(|(i, (path, target))| Some((i, util::rename_new(path, target).err()?))) else {
            let taken = std::mem::take(&mut *lock(&taken));
            let seen = seen.iter().zip(&targets).map(|(seen, target)| seen.map(|seen| seen.moved_to(target))).collect();
            return Ok(Written { volumes: targets, seen, taken });
        };
        for (path, target) in paths.iter().zip(&targets).take(done) {
            let _ = util::rename_new(target, path);
        }
        // Someone has taken the name just now. The next one may still be free.
        if e.kind() != io::ErrorKind::AlreadyExists || attempt == 9 {
            return clean_up(Error::io(tr("압축파일을 저장하지", "save the archive"), &targets[done], &e));
        }
    }
    unreachable!()
}

fn volume_name(name: &str, index: usize) -> String {
    format!("{name}.{:03}", index + 1)
}

/// The name of the output or "name (2)" and so on, whichever does not replace an existing file, not even with one of its
/// volumes. A file that would look like the volume after the last one is in the way as well. There is always enough room
/// for the numbers behind it.
fn find_name(options: &CreateOptions, volumes: usize, progress: &Progress) -> Result<String> {
    let folder = options.output.parent().unwrap_or(Path::new(""));
    let name = options.output.file_name().unwrap_or_default().to_string_lossy();
    let volumes = if options.volume_size.is_some() { volumes } else { 0 };
    let volumes = if volumes > 0 { volumes + 1 } else { 0 };
    let reserve = if volumes > 0 { volume_name("", volumes - 1).len() } else { 0 };
    names::free_name(&name, true, reserve, Some(&progress.control), |name| {
        let numbered = (0..volumes).map(|i| volume_name(name, i));
        for name in std::iter::once(name.to_string()).chain(numbered) {
            if names::is_occupied(&folder.join(name))? {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// The archive being written, cut into volumes when asked to.
struct Volumes {
    base: PathBuf,
    limit: Option<u64>,
    parts: Vec<(File, PathBuf)>,
    position: u64,
    size: u64,
}

impl Volumes {
    fn part(&mut self, index: usize) -> io::Result<&File> {
        while self.parts.len() <= index {
            // Not every path is valid Unicode.
            let mut path = self.base.clone().into_os_string();
            path.push(format!(".{}.tmp", self.parts.len() + 1));
            let path = PathBuf::from(path);
            let file = identity::create_own(&path)?;
            self.parts.push((file, path));
        }
        Ok(&self.parts[index].0)
    }

    fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        // Whatever lies between must not be missing from the volumes before this one.
        if !data.is_empty() && self.limit.is_some() && self.position > self.size {
            self.set_size(self.position)?;
        }
        while !data.is_empty() {
            let limit = self.limit.unwrap_or(u64::MAX);
            let index = (self.position / limit) as usize;
            let offset = self.position % limit;
            let room = (limit - offset).min(data.len() as u64) as usize;
            let written = self.part(index)?.seek_write(&data[..room], offset)?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.position += written as u64;
            self.size = self.size.max(self.position);
            data = &data[written..];
        }
        Ok(())
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        let limit = self.limit.unwrap_or(u64::MAX);
        let last = (size.saturating_sub(1) / limit) as usize;
        for before in 0..last {
            self.part(before)?.set_len(limit)?;
        }
        self.part(last)?.set_len(size - last as u64 * limit)?;
        while self.parts.len() > last + 1 {
            if let Some((file, path)) = self.parts.pop() {
                drop(file);
                fs::remove_file(path)?;
            }
        }
        self.size = size;
        Ok(())
    }
}

#[implement(IOutStream)]
struct ArchiveStream {
    volumes: Arc<Mutex<Volumes>>,
    failure: Arc<Failure>,
}

impl ArchiveStream {
    fn report(&self, error: io::Error) -> HRESULT {
        let volumes = lock(&self.volumes);
        let error = match Error::io(tr("압축파일을 쓰지", "write the archive"), &volumes.base, &error) {
            Error::NoSpace { .. } => Error::NoSpace { needed: 0, free: 0 },
            _ => Error::Other(trf!("압축파일을 쓰지 못했습니다.\n{}", "Could not write the archive.\n{}", os_message(&error))),
        };
        self.failure.raise(error)
    }
}

impl ISequentialOutStream_Impl for ArchiveStream_Impl {
    unsafe fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if size > 0 && data.is_null() {
            return E_POINTER;
        }
        if !processed.is_null() {
            *processed = 0;
        }
        if size == 0 {
            return S_OK;
        }
        self.failure.guard_code(|| {
            let result = lock(&self.volumes).write(std::slice::from_raw_parts(data as *const u8, size as usize));
            if result.is_ok() && !processed.is_null() {
                *processed = size;
            }
            result.map_or_else(|e| self.report(e), |_| S_OK)
        })
    }
}

impl IOutStream_Impl for ArchiveStream_Impl {
    unsafe fn Seek(&self, offset: i64, origin: u32, new_pos: *mut u64) -> HRESULT {
        self.failure.guard_code(|| {
            let mut volumes = lock(&self.volumes);
            let base = match origin {
                0 => 0,
                1 => volumes.position as i64,
                2 => volumes.size as i64,
                _ => return E_INVALIDARG,
            };
            let Some(position) = base.checked_add(offset).filter(|p| *p >= 0) else { return E_INVALIDARG };
            volumes.position = position as u64;
            if !new_pos.is_null() {
                *new_pos = position as u64;
            }
            S_OK
        })
    }

    unsafe fn SetSize(&self, size: u64) -> HRESULT {
        self.failure.guard_code(|| {
            let result = lock(&self.volumes).set_size(size);
            result.map_or_else(|e| self.report(e), |_| S_OK)
        })
    }
}

#[implement(IArchiveUpdateCallback, ICryptoGetTextPassword, ICryptoGetTextPassword2)]
struct UpdateCallback {
    changes: Arc<Vec<Change>>,
    password: Option<String>,
    progress: Arc<Progress>,
    failure: Arc<Failure>,
    unreadable: Arc<Mutex<Vec<Problem>>>,
    taken: Arc<Mutex<HashMap<u32, Taken>>>,
}

impl IProgress_Impl for UpdateCallback_Impl {
    unsafe fn SetTotal(&self, total: u64) -> HRESULT {
        self.failure.guard(|| {
            self.progress.total.store(total, Ordering::Relaxed);
            Ok(())
        })
    }

    unsafe fn SetCompleted(&self, completed: *const u64) -> HRESULT {
        self.failure.guard(|| {
            if !completed.is_null() {
                self.progress.done.store(*completed, Ordering::Relaxed);
            }
            if self.progress.control.proceed() {
                Ok(())
            } else {
                Err(Error::Cancelled)
            }
        })
    }
}

impl IArchiveUpdateCallback_Impl for UpdateCallback_Impl {
    unsafe fn GetUpdateItemInfo(&self, index: u32, new_data: *mut i32, new_props: *mut i32, in_archive: *mut u32) -> HRESULT {
        self.failure.guard_code(|| {
            let Some(change) = self.changes.get(index as usize) else { return E_INVALIDARG };
            let (new, source) = match change {
                Change::Keep(index) => (0, *index),
                Change::Add(_) => (1, u32::MAX),
            };
            for target in [new_data, new_props] {
                if !target.is_null() {
                    *target = new;
                }
            }
            if !in_archive.is_null() {
                *in_archive = source;
            }
            S_OK
        })
    }

    unsafe fn GetProperty(&self, index: u32, prop: u32, value: *mut PropVar) -> HRESULT {
        self.failure.guard_code(|| {
            let result = match (self.changes.get(index as usize), prop) {
                (Some(Change::Add(source)), pid::PATH) => PropVar::from_text(&source.name),
                (Some(Change::Add(source)), pid::IS_DIR) => PropVar::from_bool(source.is_dir),
                (Some(Change::Add(source)), pid::SIZE) => PropVar::from_u64(source.size),
                (Some(Change::Add(source)), pid::ATTRIB) => PropVar::from_u32(source.attributes),
                (Some(Change::Add(source)), pid::CTIME) => PropVar::from_filetime(source.created),
                (Some(Change::Add(source)), pid::ATIME) => PropVar::from_filetime(source.accessed),
                (Some(Change::Add(source)), pid::MTIME) => PropVar::from_filetime(source.modified),
                (_, pid::IS_ANTI) => PropVar::from_bool(false),
                _ => PropVar::default(),
            };
            result.write_to(value)
        })
    }

    unsafe fn GetStream(&self, index: u32, stream: *mut *mut c_void) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        self.failure.guard_code(|| {
            if !self.progress.control.proceed() {
                return self.failure.raise(Error::Cancelled);
            }
            let Some(Change::Add(source)) = self.changes.get(index as usize) else { return E_INVALIDARG };
            if source.is_dir {
                return S_OK;
            }
            self.progress.set_current(source.name.rsplit('\\').next().unwrap_or(&source.name));
            // Files in use elsewhere can often still be read, so share as much as possible.
            match File::open(&source.path) {
                Ok(file) => {
                    let files = Files::from_file(file);
                    match files {
                        Ok(files) => {
                            let sum = Arc::<Mutex<Sum>>::default();
                            let taken = Taken { size: files.size(), identity: files.identities().remove(0), sum: sum.clone() };
                            lock(&self.taken).insert(index, taken);
                            *stream = IInStream::from(InStream::new(Arc::new(Summed { files, sum }), 4 << 20)).into_raw();
                            S_OK
                        }
                        Err(e) => hresult_from_io(&e),
                    }
                }
                Err(e) => {
                    let path = source.path.to_string_lossy().into_owned();
                    lock(&self.unreadable).push(Problem { path, reason: os_message(&e) });
                    S_FALSE // leaves this file out and carries on
                }
            }
        })
    }

    unsafe fn SetOperationResult(&self, _result: i32) -> HRESULT {
        self.failure.guard(|| {
            self.progress.files_done.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }
}

impl ICryptoGetTextPassword_Impl for UpdateCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *const u16) -> HRESULT {
        match &self.password {
            Some(text) => self.failure.guard_code(|| write_password(text, password)),
            None => self.failure.raise(Error::PasswordRequired),
        }
    }
}

impl ICryptoGetTextPassword2_Impl for UpdateCallback_Impl {
    unsafe fn CryptoGetTextPassword2(&self, defined: *mut i32, password: *mut *const u16) -> HRESULT {
        if defined.is_null() {
            return E_POINTER;
        }
        self.failure.guard_code(|| {
            *defined = self.password.is_some() as i32;
            write_password(self.password.as_deref().unwrap_or(""), password)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volumes(limit: u64) -> (PathBuf, Volumes) {
        let dir = std::env::temp_dir().join(format!("dz-parts-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        (dir.clone(), Volumes { base: dir.join("x"), limit: Some(limit), parts: Vec::new(), position: 0, size: 0 })
    }

    #[test]
    fn volumes_before_the_last_one_are_always_full() {
        let lengths = |volumes: &Volumes| volumes.parts.iter().map(|(file, _)| file.metadata().unwrap().len()).collect::<Vec<_>>();
        let (dir, mut parts) = volumes(100);
        parts.write(b"abc").unwrap();
        parts.set_size(250).unwrap();
        assert_eq!(lengths(&parts), [100, 100, 50]);
        parts.set_size(200).unwrap();
        assert_eq!(lengths(&parts), [100, 100]);
        // Writing far behind the end leaves nothing out either.
        parts.position = 430;
        parts.write(b"abc").unwrap();
        assert_eq!((lengths(&parts), parts.size), (vec![100, 100, 100, 100, 33], 433));
        parts.set_size(0).unwrap();
        assert_eq!(lengths(&parts), [0]);
        drop(parts);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sums_do_not_depend_on_how_a_file_is_read() {
        let data: Vec<u8> = (0..200u8).collect();
        let mut whole = Crc::default();
        whole.update(&data);
        let mut sum = Sum::default();
        for range in [0..50, 0..20, 30..90, 90..90, 60..200] {
            assert_eq!(sum.of(200), None);
            sum.add(&data[range.clone()], range.start as u64);
        }
        sum.add(&data, 0);
        assert_eq!((sum.of(200), sum.of(199)), (Some(whole.value()), None));
        // A part that nobody has read.
        let mut sum = Sum::default();
        sum.add(&data[..50], 0);
        sum.add(&data[60..], 60);
        assert_eq!(sum.of(200), None);
    }
}
