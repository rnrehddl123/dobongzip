//! Creating archives and changing existing ones.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsStr};
use std::fs::{self, File};
use std::io::{self, Read};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::archive::{Archive, ArchiveInfo, Item, OpenOptions as ArchiveOptions};
use crate::codec::{self, Codec};
use crate::crc::Crc;
use crate::error::{os_message, Error, Result};
use crate::extract::{take_back, when_free, Held, Problem, Progress};
use crate::identity::{self, Identity, Own, Protected, Seen, Way};
use crate::lang::{tr, Text};
use crate::trf;
use crate::names;
use crate::originals::Originals;
use crate::platform::file::{self, Stamp};
use crate::sevenzip::*;
use crate::spans::{Spot, Unpacker, ZipIndex};
use crate::streams::{hresult_from_io, lock, open_shared, Failure, Files, InStream, ReadAt, Sink, Target};
use crate::util;
use crate::zipwrite;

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
    /// Files that somebody has written to while they were being read. They are in the archive and count as such, but maybe not all of
    /// them, or with something old next to something new.
    pub changed: Vec<Changed>,
    /// Something stayed out because of its name, and it was more than what Windows leaves everywhere.
    pub left_out: bool,
    /// The volumes as they were when they were finished. `None` where nobody can tell.
    seen: Vec<Option<Seen>>,
    /// What has to be in the archive now.
    contents: Vec<Content>,
    /// For deleting what is in the archive now.
    pub originals: Originals,
}

/// A file that somebody has written to while it was being read.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    /// What it is called in the archive, with `/` separators. That can be another name: of two files called "a.txt", one becomes "a (2).txt".
    pub entry: String,
    /// With the path that it was read from.
    pub problem: Problem,
}

/// What has to be said about an archive after [`modify`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Modified {
    /// Files that could not be read and are not in there.
    pub failures: Vec<Problem>,
    /// Files that are in there, but were written to at the same time, see [`Created::changed`].
    pub changed: Vec<Problem>,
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

pub const CHANGED: Text = Text("압축하는 동안 파일이 바뀜", "The file changed while it was being compressed");

/// Why a password cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordProblem {
    /// There is more in it than English letters, digits and symbols.
    Characters,
    /// More than 99 characters.
    TooLong,
}

/// What is wrong with a password for such an archive, if anything. The ZIP format defines no encoding for passwords, so 7-Zip
/// accepts plain ASCII only, and not too much of it.
pub fn password_problem(kind: Kind, password: &str) -> Option<PasswordProblem> {
    let is_plain = password.bytes().all(|b| (0x20..0x7F).contains(&b));
    match kind {
        Kind::SevenZip => None,
        // Only then every byte is a character.
        Kind::Zip if is_plain => (password.len() > 99).then_some(PasswordProblem::TooLong),
        Kind::Zip => Some(PasswordProblem::Characters),
    }
}

/// Something to put into an archive.
pub(crate) struct Source {
    pub path: PathBuf,
    /// Name inside the archive, with backslashes.
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub attributes: u32,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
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

/// `exclude` stays out without a word. With `quick`, length and times of a file are those that the list of its folder
/// tells. They can be out of date if somebody still writes to the file or has done so by another of its names, so this is
/// only for whoever asks again after opening it.
fn scan(sources: &[PathBuf], prefix: &str, exclude: Option<&Itself>, leave_out: &[String], quick: bool) -> Scan {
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
        stack.push((path.clone(), format!("{prefix}{unique}"), None));
    }
    while let Some((path, name, known)) = stack.pop() {
        let mut fail = |e: &io::Error| {
            failures.push(Problem { path: path.to_string_lossy().into_owned(), reason: os_message(e) });
        };
        let meta = match known.map_or_else(|| fs::symlink_metadata(&path), Ok) {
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
                    let (mut children, errors) = split_results(entries.map(|e| e.map(|e| (e.file_name(), if quick { listed(&e) } else { None }))));
                    // What cannot be listed is missing as well.
                    errors.iter().for_each(fail);
                    children.retain(|(name, _)| !stays_out(&path.join(name)));
                    // The last one comes off the stack first.
                    children.sort_by_cached_key(|(name, _)| Reverse(names::sort_key(&name.to_string_lossy())));
                    for (child, known) in children {
                        stack.push((path.join(&child), format!("{name}\\{}", child.to_string_lossy()), known));
                    }
                }
                Err(e) => fail(&e),
            }
        }
        let stamp = Stamp::of(&meta);
        found.push(Source {
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            attributes: stamp.attributes,
            created: stamp.created,
            accessed: stamp.accessed,
            modified: stamp.modified,
            path,
            name,
        });
    }
    Scan { found, failures, left_out, junk }
}

fn split_results<T>(entries: impl Iterator<Item = io::Result<T>>) -> (Vec<T>, Vec<io::Error>) {
    let (mut good, mut errors) = (Vec::new(), Vec::new());
    for entry in entries {
        match entry {
            Ok(entry) => good.push(entry),
            Err(e) => errors.push(e),
        }
    }
    (good, errors)
}

/// What the list of a folder tells about an ordinary file. Asking for every single file takes much longer. An empty file
/// may be one that somebody is still writing to, and what is behind a link or in the cloud is not in the list.
fn listed(entry: &fs::DirEntry) -> Option<fs::Metadata> {
    entry.metadata().ok().filter(|meta| meta.is_file() && meta.len() > 0 && Stamp::of(meta).attributes & file::FILE_ATTRIBUTE_REPARSE_POINT == 0)
}

/// This file or folder with everything in it, if nobody would miss any of it. A folder may be called like junk and hold
/// documents all the same, and so may a file.
fn junk_in(path: &Path) -> Option<Junk> {
    let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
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
            Ok(meta) if meta.is_file() && names::is_junk(&name(&path)) => {
                let identity = if in_mac_folder || !names::has_mac_prefix(&name(&path)) {
                    Identity::of(&path).ok()
                } else {
                    // Nobody can write to it between looking into it and finding out which one it is.
                    let file = open_shared(&path).ok().filter(is_from_mac)?;
                    identity::meanwhile(&path);
                    Identity::of_file(&file).ok()
                };
                junk.files.push((path, identity));
            }
            _ => return None,
        }
    }
    Some(junk)
}

/// Whether this really is what a Mac writes next to another file.
fn is_from_mac(file: &File) -> bool {
    let mut start = Vec::new();
    let read = file.take(names::APPLE_DOUBLE.len() as u64).read_to_end(&mut start);
    read.is_ok() && (start.is_empty() || start == names::APPLE_DOUBLE)
}

/// Compressing these again costs time and saves next to nothing.
pub(crate) fn is_compressed(name: &str, size: u64) -> bool {
    let extension = names::extension(name);
    // Programmers have files with the same extension, but no large ones.
    if extension == "ts" {
        return size >= 1 << 20;
    }
    matches!(
        extension.as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "heic" | "heif" | "hif" | "jxl" | "jp2" | "qoi"
            | "mp4" | "mkv" | "mov" | "webm" | "wmv" | "avi" | "m4v"
            | "m2ts" | "mts" | "flv" | "f4v" | "mpg" | "mpeg" | "vob" | "3gp" | "3g2" | "ogv" | "asf" | "rm" | "rmvb"
            | "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wma" | "ape"
            | "zip" | "7z" | "rar" | "gz" | "xz" | "zst" | "bz2" | "cab"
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
            let packed = sum(&mut sources.iter().filter(|s| is_compressed(&s.name, s.size)).map(|s| s.size));
            match kind {
                _ if total > 0 && packed as f64 / total as f64 > 0.8 => 0,
                // Deflate gains little from the slow levels.
                Kind::Zip => 3,
                Kind::SevenZip => 5,
            }
        }
    }
}

fn check_password(options: &CreateOptions) -> Result<()> {
    let Some(problem) = options.password.as_ref().and_then(|p| password_problem(options.kind, p)) else { return Ok(()) };
    let reason = match problem {
        PasswordProblem::Characters => tr("ZIP 암호에는 영문·숫자·기호만 쓸 수 있습니다.", "ZIP passwords can only have English letters, digits and symbols."),
        PasswordProblem::TooLong => tr("ZIP 암호는 99자까지만 쓸 수 있습니다.", "ZIP passwords can have no more than 99 characters."),
    };
    Err(Error::Other(reason.into()))
}

fn configure(handler: &impl Interface, options: &CreateOptions, level: u32) -> Result<()> {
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
    // It then takes fewer threads if there is not enough memory for all of them. Whoever chooses their number gets it.
    let is_limited = options.kind == Kind::SevenZip && options.threads.is_none();
    if is_limited {
        let (total, free) = util::memory();
        list.push(("memuse", in_bytes(memory_limit(total, free))));
    }
    // Naming a method would turn "store" into the fastest level of that method.
    if level > 0 {
        list.extend(method_settings(options));
    }
    let mut hr = set_properties(&settings, &list);
    if hr != S_OK && is_limited {
        // An older library does not know this one.
        list.retain(|(name, _)| *name != "memuse");
        hr = set_properties(&settings, &list);
    }
    if hr == S_OK {
        Ok(())
    } else {
        Err(Error::from_hresult(hr))
    }
}

/// These take the place of whatever was set before.
fn set_properties(settings: &ISetProperties, list: &[(&str, PropVar)]) -> HRESULT {
    let names: Vec<Vec<u16>> = list.iter().map(|(name, _)| util::wide_str(name)).collect();
    let names: Vec<*const u16> = names.iter().map(|n| n.as_ptr()).collect();
    // 7-Zip only looks at them, so nobody frees these copies.
    let values: Vec<ManuallyDrop<PropVar>> = list.iter().map(|(_, value)| ManuallyDrop::new(unsafe { std::ptr::read(value) })).collect();
    unsafe { settings.SetProperties(names.as_ptr(), values.as_ptr() as *const PropVar, values.len() as u32) }
}

/// How much memory 7-Zip may take. By itself, it goes by what is built in and not by what is free. That is never exceeded
/// here either.
fn memory_limit(total: u64, free: u64) -> u64 {
    free.saturating_sub(1 << 30).max(256 << 20).min(total / 5 * 4)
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

/// How the contents of an archive get into it.
enum Writer {
    SevenZip(IOutArchive),
    /// See [`zipwrite`].
    Own(zipwrite::Settings),
}

/// What the writer for ordinary ZIP files needs. `None` leaves the archive to 7-Zip. With a password, that is still to be decided when it
/// is clear what gets into the archive, see [`is_encrypted_here`].
fn own_settings(sources: &[PathBuf], options: &CreateOptions) -> Option<zipwrite::Settings> {
    // If nothing is compressed, it does not matter which method somebody has chosen for that.
    let is_deflate = options.level == Level::Store || matches!(options.method, None | Some(Method::Deflate));
    // 7-Zip is as fast at encrypting what is only stored, and nobody needs the old encryption to be any faster.
    let is_open = options.password.is_none() || options.level != Level::Store && !options.weak_encryption;
    let is_usual = options.kind == Kind::Zip && is_open && is_deflate;
    // The codec does not let anybody choose how long the repetitions are that it looks for. With its highest level, archives
    // are a few percent larger than with that of 7-Zip, and often even larger than with its own seventh one.
    let codec = codec::get().filter(|_| options.word_size.is_none() && options.level != Level::Best);
    // Without the codec, 7-Zip has to compress. For storing, nobody is needed.
    let needs_library = codec.is_none() && options.level != Level::Store;
    if !is_usual || needs_library && !zipwrite::is_possible() {
        return None;
    }
    // A file that is named without its folder has an empty one.
    let folders: HashSet<&Path> = sources.iter().map(|source| source.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(source)).collect();
    let one_reader = folders.iter().any(|folder| util::disk_info(folder).rotational);
    Some(zipwrite::Settings {
        // Every file is judged on its own, so it does not matter what the others are.
        level: compression_level(options.level, Kind::Zip, &[]),
        codec,
        word_size: options.word_size,
        auto: options.level == Level::Auto,
        all_times: options.all_times,
        password: options.password.clone(),
        threads: zipwrite::Settings::threads_for(options.threads),
        one_reader,
        readers: zipwrite::readers_for(one_reader, folders.iter().any(|folder| util::is_remote(folder))),
    })
}

/// The largest file has to be larger than this, or there is not enough to gain from it. It has been measured, and has nothing to do with
/// the size of the pieces that [`zipwrite`] cuts files into.
const ENCRYPT_MIN_LARGEST: u64 = 4 << 20;

/// Whether files that have to be compressed are also encrypted here, and not by 7-Zip. There, a single processor compresses the largest one,
/// and everybody waits for that. Here, all of them share it. But then everything is encrypted one after the other, and Windows takes longer
/// than 7-Zip for the keys of every file.
///
/// With the codec active (`settings.codec`), Deflate itself is much faster (roughly 1.5× at Auto and 4× at Normal+), so our parallel writer
/// also beats 7-Zip on multi-file compressible sets (e.g. 8 × 8.4 MB logs, 59 programs) as long as per-file key overhead does not dominate.
///
/// 7-Zip has one level for the whole archive. As soon as that is not "store", it also compresses films and photos, writes what comes of a
/// large one to the disk, sees that nothing was gained, and writes the same file once more as it is. That takes time with any number of
/// processors, and up to twice the writing. Here, everything is written once.
fn is_encrypted_here(found: &[Source], settings: &zipwrite::Settings) -> bool {
    /// Making the keys of another file takes about as long as compressing so much. With two processors, that is about even.
    const KEYS: u64 = 128 << 10;
    /// More of them than this hardly gain anything, because of what is done one after the other.
    const MOST: usize = 8;
    /// So much compressed for nothing outweighs the keys of one file. Measured with 1, 2, 4 and 24 threads: time alone would be even at
    /// about twice as much, but this also spares the disk.
    const WASTED: u64 = KEYS / 4;
    if settings.auto && compression_level(Level::Auto, Kind::Zip, found) == 0 {
        // If nearly everything is compressed already, 7-Zip only stores it, and nobody is faster at encrypting that.
        return false;
    }
    let files = found.iter().filter(|s| !s.is_dir);
    let wasted = files.clone().filter(|s| is_compressed(&s.name, s.size)).fold(0u64, |acc, s| acc.saturating_add(s.size));
    if wasted > files.clone().count() as u64 * WASTED {
        return true;
    }
    if settings.threads <= 1 {
        return false;
    }
    let all = files.fold(0u64, |acc, s| acc.saturating_add(s.size.saturating_add(KEYS)));
    if settings.codec.is_some() {
        let (mut slow, mut slow_count, mut largest_slow) = (0u64, 0usize, 0u64);
        for s in found.iter().filter(|s| !s.is_dir && s.size > 0 && !is_compressed(&s.name, s.size)) {
            slow = slow.saturating_add(s.size);
            slow_count += 1;
            largest_slow = largest_slow.max(s.size);
        }
        if slow_count == 0 {
            return false;
        }
        let wait = largest_slow.max(slow / settings.threads.min(slow_count) as u64);
        let cap = settings.threads.min(MOST) as u128;
        let (num, den): (u128, u128) = if settings.level >= 5 { (4, 1) } else { (3, 2) };
        return (wait as u128) * num * cap > (all as u128) * den;
    }
    let most = if settings.level >= 5 { 16 } else { MOST };
    let largest = found.iter().filter(|s| settings.is_tried(&s.name, s.size)).map(|s| s.size).max().unwrap_or(0);
    largest > ENCRYPT_MIN_LARGEST && largest.saturating_mul(settings.threads.min(most) as u64) > all
}

pub fn create(sources: &[PathBuf], options: &CreateOptions, progress: &Arc<Progress>) -> Result<Created> {
    let own = own_settings(sources, options);
    create_with(sources, options, own, progress)
}

fn create_with(sources: &[PathBuf], options: &CreateOptions, own: Option<zipwrite::Settings>, progress: &Arc<Progress>) -> Result<Created> {
    check_password(options)?;
    // Everything that is not encrypted, and that nobody has left to 7-Zip.
    let is_own = own.as_ref().is_some_and(|settings| settings.password.is_none());
    if !is_own {
        // Whoever cannot do without it hears that before all folders have been looked through.
        Library::get().map_err(Error::Other)?;
    }
    // A file that already has the name of the new archive is one like any other: the archive gets another name. Only the writer from
    // here asks again after opening a file, so nothing that could be out of date may get to 7-Zip.
    let Scan { found, mut failures, left_out: by_name, junk } = scan(sources, "", None, &options.leave_out, is_own);
    if found.is_empty() {
        return Err(Error::Other(failures.first().map_or(tr("압축할 파일이 없습니다.", "There are no files to compress.").into(), |f| f.reason.clone())));
    }
    let level = compression_level(options.level, options.kind, &found);
    let writer = match own.filter(|settings| is_own || is_encrypted_here(&found, settings)) {
        Some(settings) => Writer::Own(settings),
        None => {
            let library = Library::get().map_err(Error::Other)?;
            let format = library.format(options.kind.extension()).ok_or(Error::NotArchive)?;
            let handler = library.create_out(format).map_err(Error::from_hresult)?;
            configure(&handler, options, level)?;
            Writer::SevenZip(handler)
        }
    };
    // Better now than after an hour of work.
    find_name(options, 1, progress)?;
    // What is only stored takes at least as much room in the archive.
    let is_stored = |source: &&Source| match &writer {
        Writer::SevenZip(_) => level == 0,
        Writer::Own(settings) => !settings.is_tried(&source.name, source.size),
    };
    let stored = found.iter().filter(|source| !source.is_dir).filter(is_stored).map(|source| source.size).fold(0, u64::saturating_add);
    let first_volume = options.volume_size.filter(|size| *size > 0).map_or(stored, |size| size.min(stored));
    if util::max_file_size(&options.output).is_some_and(|most| first_volume > most) {
        return Err(too_large());
    }

    let files = found.iter().filter(|s| !s.is_dir).count();
    let changes = Arc::new(found.into_iter().map(Change::Add).collect::<Vec<_>>());
    // Links and unreadable folders. They are not among the files.
    let left_out = failures.len();
    let Written { parts, taken } = write_archive(&writer, changes.clone(), options, progress, &mut failures)?;
    let mut pieces: Vec<Own> = parts.into_iter().map(finish).collect();
    if let Err(error) = name_all(&mut pieces, options, progress) {
        progress.leave(take_back(pieces));
        return Err(error);
    }
    let (volumes, seen): (Vec<_>, Vec<_>) = pieces.into_iter().map(|piece| (piece.path, piece.seen)).unzip();
    let files = files.saturating_sub(failures.len() - left_out) as u64;
    let changed = changed_files(&changes, &taken);
    let (contents, mut originals) = account_for(sources, &changes, &taken, &failures);
    originals.files.extend(junk.files);
    originals.folders.extend(junk.folders);
    Ok(Created { output: volumes[0].clone(), volumes, files, failures, changed, left_out: by_name, seen, contents, originals })
}

/// What went into the archive, and from where.
fn account_for(sources: &[PathBuf], changes: &[Change], taken: &HashMap<u32, Taken>, failures: &[Problem]) -> (Vec<Content>, Originals) {
    let mut contents = Vec::with_capacity(changes.len());
    let mut originals = Originals { roots: sources.to_vec(), has_changed: taken.values().any(Taken::has_changed), ..Default::default() };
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
            // Its length and what it is have been asked for one after the other. If it has grown in between, the archive ends
            // before what was added.
            Some(taken) => (taken.size, lock(&taken.sum).of(taken.size), taken.identity.filter(|file| file.size == taken.size)),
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

/// Those of the new files that were not left alone while they were being read.
fn changed_files(changes: &[Change], taken: &HashMap<u32, Taken>) -> Vec<Changed> {
    let is_changed = |index: &u32| taken.get(index).is_some_and(Taken::has_changed);
    let added = (0..).zip(changes).filter_map(|(index, change)| if let Change::Add(source) = change { Some((index, source)) } else { None });
    let tell = |source: &Source| Changed { entry: source.name.replace('\\', "/"), problem: Problem { path: source.path.to_string_lossy().into_owned(), reason: CHANGED.get().into() } };
    added.filter(|(index, _)| is_changed(index)).map(|(_, source)| tell(source)).collect()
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
    let mut problems = run_test(&archive, progress, Some(sums.clone()))?.problems;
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
                    None if list.swap_remove(0).0 != content.size => CHANGED.get(),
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
    test_and_count(archive, progress).map(|tested| tested.problems)
}

/// What [`test_and_count`] has found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tested {
    pub problems: Vec<Problem>,
    /// Only the intact ones.
    pub files: u64,
    /// How much came out of those. Some lists cannot say that.
    pub bytes: u64,
}

/// The same as [`test`], for whoever also wants to know how much could be read.
pub fn test_and_count(archive: &Archive, progress: &Arc<Progress>) -> Result<Tested> {
    run_test(archive, progress, None)
}

/// Length and checksum of what really came out, by the number of the item.
type Sums = Arc<Mutex<HashMap<u32, (u64, u32)>>>;

fn run_test(archive: &Archive, progress: &Arc<Progress>, sums: Option<Sums>) -> Result<Tested> {
    let info = &archive.info;
    // The end of a gzip file only says how long the last part is, if it is the end.
    let sums = sums.or_else(|| info.is_single_stream().then(Sums::default));
    let mut files: Vec<&Item> = info.items.iter().filter(|i| !i.is_dir).collect();
    progress.start(info.unpacked_size(), files.len() as u64);

    let mut workers = test_workers(info, &files);
    let mut passes = test_passes(info, &files, workers);
    let codec = codec::get();
    let quick = ZipIndex::for_job(info, codec, |_| true);
    let shared = Arc::new(TestShared {
        progress: progress.clone(),
        names: info.items.iter().map(|i| (i.index, i.path.clone())).collect(),
        problems: Mutex::default(),
        sums,
        fatal: Mutex::default(),
        whole: passes.len() == 1 && quick.is_none(),
        is_single_stream: info.is_single_stream(),
        is_followed: AtomicBool::new(false),
    });
    if let Some(index) = &quick {
        let left = test_quickly(index, codec, &passes, workers, &shared)?;
        files.retain(|item| left.contains(&item.index));
        workers = test_workers(info, &files);
        passes = test_passes(info, &files, workers);
    }
    let next = AtomicUsize::new(0);
    let work = |archive: &Archive| {
        while let Some(pass) = passes.get(next.fetch_add(1, Ordering::Relaxed)) {
            let sink = Arc::new(TestSink { shared: shared.clone(), completed: AtomicU64::new(0), current: Mutex::default() });
            // When only testing, 7-Zip keeps the contents to itself.
            if let Err(error) = archive.run_to_end(pass, shared.sums.is_none(), sink) {
                // The others only stop because of this one.
                lock(&shared.fatal).get_or_insert(error);
            }
            if lock(&shared.fatal).is_some() {
                return;
            }
        }
    };
    let password = archive.password.clone();
    std::thread::scope(|scope| {
        for _ in 1..workers.min(passes.len()) {
            // This one gets through everything alone if none of the others can start.
            let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                if let Ok(own) = Archive::reopen(info, password.clone(), &progress.control) {
                    work(&own);
                }
            });
        }
        work(archive);
    });
    if let Some(error) = lock(&shared.fatal).take() {
        return Err(error);
    }
    // What came out right of a list that ends too early does not make the archive a good one.
    let mut problems = info.defects();
    // Many programs fill up their files with zeros. Those are no problem.
    if !info.has_more && shared.is_followed.load(Ordering::Relaxed) && archive.is_followed(&progress.control) {
        // Nobody has looked to the end then.
        if progress.control.is_cancelled() {
            return Err(Error::Cancelled);
        }
        problems.push(info.more_behind());
    }
    let mut found = std::mem::take(&mut *lock(&shared.problems));
    found.sort_by_key(|(index, _)| *index);
    let bad: HashSet<u32> = found.iter().map(|(index, _)| *index).collect();
    problems.extend(found.into_iter().map(|(_, problem)| problem));
    let sums = shared.sums.as_ref().map(|sums| lock(sums));
    let size = |item: &Item| sums.as_ref().and_then(|sums| Some(sums.get(&item.index)?.0)).or(item.size).unwrap_or(0);
    let (mut files, mut bytes) = (0, 0u64);
    for item in info.items.iter().filter(|item| !item.is_dir && !bad.contains(&item.index)) {
        files += 1;
        bytes = bytes.saturating_add(size(item));
    }
    Ok(Tested { problems, files, bytes })
}

/// Tests the ordinary files of a ZIP archive without 7-Zip. Returns those that somebody still has to look at.
fn test_quickly(index: &ZipIndex, codec: Option<&'static Codec>, passes: &[Vec<u32>], workers: usize, shared: &TestShared) -> Result<HashSet<u32>> {
    let progress = &shared.progress;
    index.unpack_each(codec, passes, workers, |unpacker: &mut Unpacker, index: u32, spot: &Spot| {
        let proceed = || if progress.control.proceed() { Ok(()) } else { Err(Error::Cancelled) };
        proceed()?;
        shared.show(index);
        let mut done = 0;
        let result = unpacker.unpack(spot, |data| {
            done += data.len() as u64;
            progress.done.fetch_add(data.len() as u64, Ordering::Relaxed);
            proceed()
        })?;
        // Only 7-Zip says what is wrong with a file, and how much of it can be read all the same.
        if result != op_result::OK {
            progress.done.fetch_sub(done, Ordering::Relaxed);
            return Ok(false);
        }
        if let Some(sums) = &shared.sums {
            lock(sums).insert(index, spot.measure());
        }
        progress.files_done.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    })
}

/// How many can read an archive at the same time.
fn test_workers(info: &ArchiveInfo, files: &[&Item]) -> usize {
    let bytes = files.iter().filter_map(|i| i.size).fold(0, u64::saturating_add);
    let (cpus, handler) = (util::cpu_count(), info.handler_name());
    let most = match handler {
        "zip" => (cpus / 2).min(12),
        "Rar" | "Rar5" if !info.solid => (cpus / 2).min(8),
        // 7-Zip uses more than one thread for each block already.
        "7z" => (cpus / 4).min(6),
        _ => 1,
    };
    // Several readers on one spinning disk only make it seek.
    if most < 2 || files.len() < 2 || (bytes < 8 << 20 && files.len() < 200) || util::disk_info(&info.path).rotational {
        return 1;
    }
    // Everyone needs a whole dictionary.
    let unknown = if handler == "zip" { 0 } else { 64 << 20 };
    let dictionary = files.iter().filter_map(|i| crate::extract::dictionary_size(&i.method)).max().unwrap_or(unknown);
    let by_memory = util::memory().1 / 2 / dictionary.saturating_add(16 << 20);
    most.min(by_memory as usize).max(1)
}

/// Splits the files into passes that can run at the same time.
fn test_passes(info: &ArchiveInfo, files: &[&Item], workers: usize) -> Vec<Vec<u32>> {
    if workers <= 1 {
        return vec![files.iter().map(|i| i.index).collect()];
    }
    let mut passes: Vec<Vec<u32>> = Vec::new();
    if !info.random_access() {
        // What is in one block has to stay together. Files without one are empty.
        let mut blocks: HashMap<Option<u32>, usize> = HashMap::new();
        for item in files {
            let at = *blocks.entry(item.block).or_insert(passes.len());
            if at == passes.len() {
                passes.push(Vec::new());
            }
            passes[at].push(item.index);
        }
        return passes;
    }
    let bytes = files.iter().filter_map(|i| i.size).fold(0, u64::saturating_add);
    let target = (bytes / (workers as u64 * 6)).clamp(4 << 20, 64 << 20);
    let mut room = 0;
    for item in files {
        if room == 0 || passes.last().is_none_or(|pass| pass.len() >= 512) {
            passes.push(Vec::new());
            room = target;
        }
        passes.last_mut().unwrap().push(item.index);
        room = room.saturating_sub(item.size.unwrap_or(0));
    }
    passes
}

struct TestShared {
    progress: Arc<Progress>,
    names: HashMap<u32, String>,
    /// By the number of the item.
    problems: Mutex<Vec<(u32, Problem)>>,
    sums: Option<Sums>,
    /// What has stopped everybody.
    fatal: Mutex<Option<Error>>,
    /// There is only one pass, so 7-Zip's own total is the right one.
    whole: bool,
    /// See [`ArchiveInfo::is_single_stream`].
    is_single_stream: bool,
    /// Something follows the only file. Nobody has looked yet what that is.
    is_followed: AtomicBool,
}

impl TestShared {
    /// Tells everybody who watches which file it is about.
    fn show(&self, index: u32) {
        if let Some(name) = self.names.get(&index) {
            self.progress.set_current(name.rsplit('/').next().unwrap_or(name));
        }
    }
}

/// Connects one pass to what they all share.
struct TestSink {
    shared: Arc<TestShared>,
    completed: AtomicU64,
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
        self.shared.show(index);
        let target = self.shared.sums.as_ref().map(|_| Arc::new(Summing::default()));
        *lock(&self.current) = target.clone();
        Ok(target.map(|target| target as Arc<dyn Target>))
    }

    fn end(&self, index: u32, result: i32) -> Result<()> {
        if let (Some(sums), Some(sum)) = (&self.shared.sums, lock(&self.current).take()) {
            let (size, crc) = *lock(&sum.0);
            lock(sums).insert(index, (size, crc.value()));
        }
        if result == op_result::DATA_AFTER_END && self.shared.is_single_stream {
            self.shared.is_followed.store(true, Ordering::Relaxed);
        } else if result != op_result::OK {
            let path = self.shared.names.get(&index).cloned().unwrap_or_default();
            lock(&self.shared.problems).push((index, Problem { path, reason: crate::error::describe_result(result).into() }));
        }
        self.shared.progress.files_done.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn total(&self, bytes: u64) {
        if self.shared.whole {
            self.shared.progress.total.store(bytes, Ordering::Relaxed);
        }
    }

    fn completed(&self, bytes: u64) {
        let before = self.completed.fetch_max(bytes, Ordering::Relaxed);
        self.shared.progress.done.fetch_add(bytes.saturating_sub(before), Ordering::Relaxed);
    }

    fn proceed(&self) -> bool {
        self.shared.progress.control.proceed() && lock(&self.shared.fatal).is_none()
    }
}
/// Adds files to and removes items from an existing archive. The original is only replaced once the
/// new version is complete, and not at all if a file that should replace one in the archive cannot be read or is written to
/// at the same time. `leave_out` is the same as for new archives.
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
) -> Result<Modified> {
    let info = archive.info.clone();
    let (kind, _turn) = begin_change(&archive, progress)?;
    let folder = folder.trim_matches('/');
    let prefix = if folder.is_empty() { String::new() } else { format!("{}\\", folder.replace('/', "\\")) };
    let mut itself = Itself { place: Protected::default(), size: info.packed_size };
    itself.place.add(&info.path);
    let Scan { found, mut failures, .. } = scan(add, &prefix, Some(&itself), leave_out, false);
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
    check_password(&options)?;
    let handler: IOutArchive = archive.handler().cast().map_err(|e| Error::from_hresult(e.code()))?;
    configure(&handler, &options, compression_level(Level::Auto, kind, &found))?;
    changes.extend(found.into_iter().map(Change::Add));

    let writer = Writer::SevenZip(handler);
    let changes = Arc::new(changes);
    let Written { parts, taken } = write_archive(&writer, changes.clone(), &options, progress, &mut failures)?;
    drop(writer);
    let changed: Vec<Problem> = changed_files(&changes, &taken).into_iter().map(|file| file.problem).collect();
    let is_replacement = |file: &&Problem| replacements.contains(&file.path);
    let refusal = if let Some(lost) = failures.iter().find(is_replacement) {
        // Neither the old file nor the new one would be in there.
        Some(trf!("새 파일을 읽지 못해서 압축파일을 바꾸지 않았습니다.\n{}\n{}", "A new file could not be read, so the archive was not changed.\n{}\n{}", lost.path, lost.reason))
    } else {
        // The old file is whole, and nobody knows that of the new one.
        changed.iter().find(is_replacement).map(|file| trf!("압축하는 동안 새 파일이 바뀌어서 압축파일을 바꾸지 않았습니다.\n{}", "A new file changed while it was being compressed, so the archive was not changed.\n{}", file.path))
    };
    if let Some(reason) = refusal {
        discard(parts, progress);
        return Err(Error::Other(reason));
    }
    finish_change(archive, parts, progress)?;
    Ok(Modified { failures, changed })
}

/// Makes sure that an archive can be changed and still is the one that its list was made of. Nobody else from here changes it until the
/// result is dropped.
fn begin_change(archive: &Archive, progress: &Progress) -> Result<(Kind, util::Exclusive)> {
    let info = &archive.info;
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
    let Some(turn) = turn else {
        return Err(if progress.control.is_cancelled() { Error::Cancelled } else { Error::Other(tr("압축파일을 바꿀 차례를 얻지 못했습니다.", "The archive is busy, so it could not be changed.").into()) });
    };
    archive.check_file()?;
    archive.check_items()?;
    Ok((kind, turn))
}

/// Puts what has been written for an archive in its place.
fn finish_change(archive: Archive, mut parts: Vec<(File, PathBuf)>, progress: &Progress) -> Result<()> {
    // Nobody waits until all of it is on the disk. For a large archive, that takes several times as long as everything else, and it would
    // only help if the power fails in the next few seconds.
    let mut new = finish(parts.remove(0));
    if let Err(error) = replace_archive(archive, &mut new, progress) {
        progress.leave(take_back(vec![new]));
        return Err(error);
    }
    Ok(())
}

/// Something in an archive that can get another name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// By the number of its item. Several files can have the same path.
    File(u32),
    /// By its path with `/` separators, because not every folder has an item of its own.
    Folder(String),
}

/// What belongs to an [`Entry`].
struct Named<'a> {
    /// The folders that it is in.
    parents: Vec<&'a str>,
    name: &'a str,
    /// The file, or the folder with everything in it.
    items: Vec<&'a Item>,
}

fn parts_of(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

impl<'a> Named<'a> {
    /// `None` if there is no such thing in the archive.
    fn find(info: &'a ArchiveInfo, entry: &'a Entry) -> Option<Named<'a>> {
        let (path, items) = match entry {
            Entry::File(index) => {
                let item = info.items.iter().find(|item| item.index == *index && !item.is_dir)?;
                (item.path.as_str(), vec![item])
            }
            Entry::Folder(path) => {
                let is_inside = |item: &&Item| {
                    let mut parts = parts_of(&item.path);
                    // A file can have the same name as the folder, and it is not a part of it.
                    parts_of(path).all(|part| parts.next() == Some(part)) && (item.is_dir || parts.next().is_some())
                };
                (path.as_str(), info.items.iter().filter(is_inside).collect())
            }
        };
        let mut parents: Vec<&str> = parts_of(path).collect();
        let name = parents.pop().filter(|_| !items.is_empty())?;
        Some(Named { parents, name, items })
    }

    /// Whether something else in the same folder is called that already. For Windows, capital letters make no difference.
    fn is_taken(&self, info: &ArchiveInfo, name: &str) -> bool {
        // Those from a Mac may be written in another way.
        let key = |name: &str| names::compose_hangul(name.to_string()).to_lowercase();
        let own: HashSet<u32> = self.items.iter().map(|item| item.index).collect();
        let (parents, name): (Vec<String>, String) = (self.parents.iter().map(|part| key(part)).collect(), key(name));
        info.items.iter().filter(|item| !own.contains(&item.index)).any(|item| {
            let mut parts = parts_of(&item.path);
            let is_near = parents.iter().zip(&self.parents).all(|(key_of_it, part)| parts.next().is_some_and(|other| other == *part || key(other) == *key_of_it));
            is_near && parts.next().is_some_and(|other| key(other) == name)
        })
    }

    /// The path of one of its items, with backslashes, as soon as this one has another name. The rest is written as before.
    fn renamed(&self, path: &str, name: &str) -> String {
        let mut depth = 0;
        let part = |part| {
            depth += !str::is_empty(part) as usize;
            if !part.is_empty() && depth == self.parents.len() + 1 { name } else { part }
        };
        path.split('/').map(part).collect::<Vec<_>>().join("\\")
    }
}

/// Why something in an archive cannot be called `name`. It may differ from the old name only in its capital letters.
pub fn rename_problem(info: &ArchiveInfo, entry: &Entry, name: &str) -> Option<Text> {
    const TAKEN: Text = Text("같은 이름의 항목이 이미 있습니다", "Something else already has this name");
    names::name_problem(name).or_else(|| Named::find(info, entry).is_some_and(|named| named.is_taken(info, name)).then_some(TAKEN))
}

/// Gives a file or a folder in an archive another name. Nothing is compressed again, and everything else that is known about it stays.
/// The original is only replaced once the new version is complete, with the same precautions as in [`modify`].
pub fn rename(archive: Archive, entry: &Entry, name: &str, progress: &Arc<Progress>) -> Result<()> {
    let info = archive.info.clone();
    if let Some(why) = rename_problem(&info, entry, name) {
        return Err(Error::Other(format!("{}.\n{name}", why.get())));
    }
    if info.damaged || info.missing_volume.is_some() {
        return Err(Error::Other(tr("손상된 압축파일은 수정할 수 없습니다.", "Damaged archives cannot be changed.").into()));
    }
    let (kind, _turn) = begin_change(&archive, progress)?;
    let named = Named::find(&info, entry).ok_or(Error::Changed)?;
    if named.name == name {
        return Ok(());
    }
    if kind == Kind::Zip && loses_password_check(&archive, &named.items) {
        return Err(Error::Other(tr("다른 프로그램이 옛 방식(ZipCrypto)으로 암호화한 파일이라 이름을 바꾸면 암호를 확인할 수 없게 됩니다. 압축파일을 바꾸지 않았습니다.", "Another program has encrypted this with the old method (ZipCrypto) in a way that its password could not be checked any more under another name. The archive was not changed.").into()));
    }
    if kind == Kind::Zip && loses_non_ascii_comment(&archive, &named.items) {
        return Err(Error::Other(tr("이 ZIP 항목의 설명에 한글, 이모지나 특수 문자가 들어 있어 이름을 바꾸면 설명이 깨집니다. 압축파일을 바꾸지 않았습니다.", "This ZIP item has a comment with non-ASCII or special characters that would be corrupted when renaming it. The archive was not changed.").into()));
    }
    let mut renamed: HashMap<u32, Renamed> = named.items.iter().map(|item| (item.index, Renamed::new(&archive, item, named.renamed(&item.path, name)))).collect();
    let options = CreateOptions {
        // Nothing gets encrypted but the list.
        password: archive.password.clone().filter(|_| info.headers_encrypted),
        encrypt_names: info.headers_encrypted,
        // A 7z file keeps those that it has by itself.
        all_times: kind == Kind::Zip && named.items.iter().any(|item| item.created.or(item.accessed).is_some()),
        ..CreateOptions::new(info.path.clone(), kind)
    };
    let handler: IOutArchive = archive.handler().cast().map_err(|e| Error::from_hresult(e.code()))?;
    configure(&handler, &options, compression_level(Level::Auto, kind, &[]))?;
    // Not everything that 7-Zip counts is in the list, and that has to stay as well.
    let mut count = 0;
    let hr = unsafe { archive.handler().GetNumberOfItems(&mut count) };
    if hr != S_OK {
        return Err(Error::from_hresult(hr));
    }
    let changes = (0..count).map(|index| renamed.remove(&index).map_or(Change::Keep(index), Change::Rename)).collect();
    let writer = Writer::SevenZip(handler);
    let Written { parts, .. } = write_archive(&writer, Arc::new(changes), &options, progress, &mut Vec::new())?;
    drop(writer);
    finish_change(archive, parts, progress)
}

/// 7-Zip writes the length and the checksum of a renamed file in front of it, and no longer behind it. With the old encryption, that also
/// says what a password is checked against: the checksum, or otherwise the time. So it would refuse the right one from then on.
fn loses_password_check(archive: &Archive, items: &[&Item]) -> bool {
    const ENCRYPTED: u16 = 1;
    const SIZES_BEHIND: u16 = 1 << 3;
    if !items.iter().any(|item| item.encrypted && !item.method.contains("AES")) {
        return false;
    }
    // If nobody can tell, it is better to leave it alone.
    let Some(directory) = archive.zip_directory() else { return true };
    let flags: Vec<u16> = directory.entries().map(|entry| entry.flags).collect();
    let is_affected = |item: &&Item| item.encrypted && !item.method.contains("AES") && flags.get(item.index as usize).is_none_or(|flags| flags & (ENCRYPTED | SIZES_BEHIND) == ENCRYPTED | SIZES_BEHIND);
    items.iter().any(is_affected)
}

/// 7-Zip drops the UTF-8 flag when rewriting a ZIP item whose new name is ASCII, corrupting non-ASCII item comments
/// (emojis turn into underscores, accented letters lose diacritics, Korean turns into the system code page). Any comment ends for it at
/// the first NUL.
fn loses_non_ascii_comment(archive: &Archive, items: &[&Item]) -> bool {
    let raw_comments: Option<Vec<bool>> = archive.zip_directory().map(|dir| dir.entries().map(|entry| entry.comment.iter().any(|b| *b == 0 || !b.is_ascii())).collect());
    items.iter().any(|item| {
        if let Some(comments) = &raw_comments {
            if let Some(&is_lost) = comments.get(item.index as usize) {
                return is_lost;
            }
        }
        archive.property(item.index, pid::COMMENT).as_string().is_some_and(|text| !text.is_ascii() || text.contains('\0'))
    })
}

/// Puts the new version in the place of the old one.
fn replace_archive(old: Archive, new: &mut Own, progress: &Progress) -> Result<()> {
    let path = old.info.path.clone();
    let failed = |e: io::Error| Error::io(tr("압축파일을 바꾸지", "change the archive"), &path, &e);
    when_free(|| new.hold().map(drop)).map_err(failed)?;
    identity::meanwhile(&path);
    // From here on, it is too late for cancelling.
    let _sealed = progress.control.seal().ok_or(Error::Cancelled)?;
    // As long as it is open here, nobody can write to the old file. All that can have happened is that another file is
    // there now, so this comes last. Windows cannot replace a file only if it is the right one. To move the old one out of the
    // way before that would leave no room for doubt, but also no archive at all if the power fails right then.
    old.check_file()?;
    if new.rename(&path, Some(Way::Newer)).is_ok() {
        return Ok(());
    }
    // Not every file system lets go of the name of a file that is still open. After that, it has to be the right one once more.
    let known = old.identity;
    drop(old);
    identity::meanwhile(&path);
    if Identity::of(&path).ok() != known {
        return Err(Error::Changed);
    }
    new.rename(&path, Some(Way::Older)).map_err(failed)
}

/// What a new file can be called in a folder of the archive without taking the place of anything there: `name`, or `name (2)` and so on.
pub fn free_name_in(info: &ArchiveInfo, folder: &str, name: &str) -> Result<String> {
    let folder = folder.trim_matches('/').to_lowercase();
    let taken: HashSet<String> = info
        .items
        .iter()
        .filter_map(|item| {
            let path = item.path.to_lowercase();
            let inside = if folder.is_empty() { &path } else { path.strip_prefix(&folder)?.strip_prefix('/')? };
            // Not every folder has an item of its own, but then there is something in it.
            inside.split('/').next().map(str::to_string)
        })
        .collect();
    names::free_name(name, true, 0, None, |name| Ok(taken.contains(&name.to_lowercase())))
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
    Rename(Renamed),
    Add(Source),
}

/// An item with another path. 7-Zip takes over the data, but asks for everything else again. Whatever it does not hear is gone.
struct Renamed {
    index: u32,
    /// With backslashes.
    path: String,
    is_dir: bool,
    attributes: Option<u32>,
    created: Option<u64>,
    accessed: Option<u64>,
    modified: Option<u64>,
    comment: Option<String>,
}

impl Renamed {
    fn new(archive: &Archive, item: &Item, path: String) -> Renamed {
        Renamed {
            index: item.index,
            path,
            is_dir: item.is_dir,
            // The list does not tell none from zero.
            attributes: archive.property(item.index, pid::ATTRIB).as_u32(),
            created: item.created,
            accessed: item.accessed,
            modified: item.modified,
            comment: archive.property(item.index, pid::COMMENT).as_string().filter(|text| !text.is_empty()),
        }
    }

    fn property(&self, id: u32) -> PropVar {
        let time = |time: Option<u64>| time.map(PropVar::from_filetime);
        let value = match id {
            pid::PATH => Some(PropVar::from_text(&self.path)),
            pid::IS_DIR => Some(PropVar::from_bool(self.is_dir)),
            pid::ATTRIB => self.attributes.map(PropVar::from_u32),
            pid::CTIME => time(self.created),
            pid::ATIME => time(self.accessed),
            pid::MTIME => time(self.modified),
            pid::COMMENT => self.comment.as_deref().map(PropVar::from_text),
            pid::IS_ANTI => Some(PropVar::from_bool(false)),
            _ => None,
        };
        value.unwrap_or_default()
    }
}

struct Written {
    /// The archive or its volumes, still without their real names. As long as they are open, nobody else can get in the way.
    parts: Vec<(File, PathBuf)>,
    /// By the position of the change.
    taken: HashMap<u32, Taken>,
}

/// A file as it was when somebody began to read it for the archive.
pub(crate) struct Taken {
    pub size: u64,
    pub identity: Option<Identity>,
    pub sum: Arc<Mutex<Sum>>,
    pub watch: Arc<Watch>,
}

impl Taken {
    /// Whether somebody has written to it before all of it was read.
    fn has_changed(&self) -> bool {
        let is_short = lock(&self.sum).of(self.size).is_none();
        is_short || self.identity.is_some_and(|file| file.size != self.size) || self.watch.has_changed()
    }
}

/// Notices if somebody writes to a file that is open for reading. Its length alone does not tell if as much is there as before.
/// Windows may only set the time when the other one closes the file, so whoever still holds on to it then can go unnoticed.
pub(crate) struct Watch {
    /// Length and time.
    before: (u64, u64),
    has_changed: AtomicBool,
}

impl Watch {
    /// With what is known about the file before anything of it is read.
    pub fn new(meta: &fs::Metadata) -> Watch {
        Watch { before: (meta.len(), Stamp::of(meta).modified), has_changed: AtomicBool::new(false) }
    }

    /// To be called after reading. It does not matter who else is still reading, as long as everybody does so.
    pub fn look(&self, file: &File) {
        if file.metadata().is_ok_and(|now| (now.len(), Stamp::of(&now).modified) != self.before) {
            self.has_changed.store(true, Ordering::Relaxed);
        }
    }

    fn has_changed(&self) -> bool {
        self.has_changed.load(Ordering::Relaxed)
    }
}

/// The checksum of the beginning of a file, as far as it has been read. It does not matter whether some of it is read
/// more than once.
#[derive(Default)]
pub(crate) struct Sum {
    crc: Crc,
    length: u64,
}

impl Sum {
    pub fn known(crc: u32, length: u64) -> Sum {
        Sum { crc: Crc::from_value(crc), length }
    }

    fn add(&mut self, data: &[u8], offset: u64) {
        let known = self.length.checked_sub(offset).and_then(|known| usize::try_from(known).ok());
        if let Some(new) = known.and_then(|known| data.get(known..)) {
            self.crc.update(new);
            self.length += new.len() as u64;
        }
    }

    /// Of a whole file of this size.
    pub fn of(&self, size: u64) -> Option<u32> {
        (self.length == size).then(|| self.crc.value())
    }
}

/// A file that adds up what is read from it.
struct Summed {
    files: Files,
    sum: Arc<Mutex<Sum>>,
    watch: Arc<Watch>,
}

/// 7-Zip lets go of it when it has read everything.
impl Drop for Summed {
    fn drop(&mut self) {
        self.files.files().for_each(|file| self.watch.look(file));
    }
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

/// Has 7-Zip write the archive.
fn update(handler: &IOutArchive, changes: Arc<Vec<Change>>, options: &CreateOptions, progress: &Arc<Progress>, output: &Arc<Mutex<Volumes>>) -> Result<zipwrite::Finished> {
    let count = changes.len() as u32;
    let failure = Arc::new(Failure::default());
    let unreadable = Arc::new(Mutex::new(Vec::new()));
    let taken = Arc::new(Mutex::new(HashMap::new()));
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
        return Err(error);
    }
    if hr != S_OK {
        return Err(Error::from_hresult(hr));
    }
    let (taken, unreadable) = (std::mem::take(&mut *lock(&taken)), std::mem::take(&mut *lock(&unreadable)));
    Ok(zipwrite::Finished { taken, unreadable })
}

/// Closes a complete file of an archive.
fn finish((file, path): (File, PathBuf)) -> Own {
    // Left to itself, Windows would still change the time when the file is closed.
    let _ = file.set_modified(SystemTime::now());
    Own::close(file, path)
}

/// Removes files of an archive that will not be complete. As long as they are open, nobody else can get in the way.
fn discard(parts: Vec<(File, PathBuf)>, progress: &Progress) {
    let stubborn = parts.into_iter().filter(|(file, _)| identity::delete_open(file).is_err()).map(finish).collect();
    progress.leave(take_back(stubborn));
}

/// Gives the files of a new archive their names. If that does not work with one of them, those before it have theirs already.
fn name_all(pieces: &mut [Own], options: &CreateOptions, progress: &Progress) -> Result<()> {
    let folder = options.output.parent().unwrap_or(Path::new(""));
    // The first volume can turn out to be the only one. Then this is an archive like any other.
    let is_split = pieces.len() > 1;
    let mut attempts = 0;
    'names: loop {
        let name = find_name(options, pieces.len(), progress)?;
        attempts += 1;
        for (index, piece) in pieces.iter_mut().enumerate() {
            let target = folder.join(if is_split { volume_name(&name, index) } else { name.clone() });
            let named = when_free(|| {
                identity::meanwhile(&target);
                // Also while somebody else is still looking at one of them.
                if progress.control.is_cancelled() { Err(io::ErrorKind::Interrupted.into()) } else { piece.rename(&target, None) }
            });
            match named {
                Ok(()) => {}
                Err(_) if progress.control.is_cancelled() => return Err(Error::Cancelled),
                // Someone has taken the name just now. The next one may still be free, and it is for all of them again.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 10 => continue 'names,
                Err(e) => return Err(Error::io(tr("압축파일을 저장하지", "save the archive"), &target, &e)),
            }
        }
        return Ok(());
    }
}

/// Writes the archive into files that do not have their real names yet. If that fails, nothing of them is left behind but what
/// is in [`Progress::left`] then.
fn write_archive(
    writer: &Writer,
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
    // The folder has no name if the archive was named without one.
    let most = util::max_file_size(&base);
    let output = Arc::new(Mutex::new(Volumes {
        base,
        limit: options.volume_size.filter(|s| *s > 0),
        most,
        parts: Vec::new(),
        position: 0,
        size: 0,
    }));
    let result = match writer {
        Writer::SevenZip(handler) => update(handler, changes, options, progress, &output),
        Writer::Own(settings) => {
            // The position in the list stays the same, because everything in a new archive is new.
            let sources: Vec<&Source> = changes.iter().filter_map(|c| if let Change::Add(source) = c { Some(source) } else { None }).collect();
            zipwrite::write(&sources, settings, &mut &*output, progress)
        }
    };
    let parts = std::mem::take(&mut lock(&output).parts);
    match result {
        Ok(zipwrite::Finished { taken, mut unreadable }) => {
            failures.append(&mut unreadable);
            Ok(Written { parts, taken })
        }
        Err(error) => {
            discard(parts, progress);
            Err(match error {
                Error::OutOfMemory => Error::Other(tr("메모리가 부족해서 압축하지 못했습니다. 사전 크기를 줄이거나 압축률을 낮춰 보세요.", "There was not enough memory to compress. Try a smaller dictionary or a lower compression level.").into()),
                error => error,
            })
        }
    }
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
    /// How large a file can get on this disk, see [`util::max_file_size`].
    most: Option<u64>,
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
            identity::meanwhile(&path);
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
            let end = offset + room as u64;
            self.check_length(end)?;
            let written = file::write_at(self.part(index)?, &data[..room], offset).map_err(|e| self.explain(e, end))?;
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
        let rest = size - last as u64 * limit;
        let longest = if last > 0 { limit } else { rest };
        self.check_length(longest)?;
        for before in 0..last {
            self.part(before)?.set_len(limit).map_err(|e| self.explain(e, limit))?;
        }
        self.part(last)?.set_len(rest).map_err(|e| self.explain(e, rest))?;
        while let Some((file, _)) = self.parts.last().filter(|_| self.parts.len() > last + 1) {
            // What cannot be deleted stays in the list, so that nobody forgets about it.
            identity::delete_open(file)?;
            self.parts.pop();
        }
        self.size = size;
        Ok(())
    }

    /// Whether the disk can hold a file of this length, however much room there is.
    fn check_length(&self, length: u64) -> io::Result<()> {
        if self.most.is_some_and(|most| length > most) { Err(io::ErrorKind::FileTooLarge.into()) } else { Ok(()) }
    }

    /// Tells a file that was going to be too long from a disk that is full.
    fn explain(&self, error: io::Error, length: u64) -> io::Error {
        if util::is_size_limit(&error, length, self.most, util::free_space(&self.base)) { io::ErrorKind::FileTooLarge.into() } else { error }
    }
}

fn too_large() -> Error {
    Error::Other(tr("FAT32 드라이브에는 4 GB 이상인 파일을 만들 수 없습니다. 4 GB보다 작게 나누어 압축하거나, exFAT나 NTFS 드라이브에 저장하세요.", "A FAT32 drive cannot hold files of 4 GB or more. Split the archive into volumes smaller than that, or save it to an exFAT or NTFS drive.").into())
}

fn cannot_write(volumes: &Volumes, error: &io::Error) -> Error {
    if volumes.most.is_some() && error.kind() == io::ErrorKind::FileTooLarge {
        return too_large();
    }
    match Error::io(tr("압축파일을 쓰지", "write the archive"), &volumes.base, error) {
        Error::NoSpace { .. } => Error::NoSpace { needed: 0, free: 0 },
        _ => Error::Other(trf!("압축파일을 쓰지 못했습니다.\n{}", "Could not write the archive.\n{}", os_message(error))),
    }
}

impl zipwrite::Output for &Mutex<Volumes> {
    fn write_at(&mut self, data: &[u8], position: u64) -> Result<()> {
        let mut volumes = lock(self);
        volumes.position = position;
        volumes.write(data).map_err(|e| cannot_write(&volumes, &e))
    }
}

#[implement(IOutStream)]
struct ArchiveStream {
    volumes: Arc<Mutex<Volumes>>,
    failure: Arc<Failure>,
}

impl ArchiveStream {
    fn report(&self, error: io::Error) -> HRESULT {
        let error = cannot_write(&lock(&self.volumes), &error);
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
            let (data, props, source) = match change {
                Change::Keep(index) => (0, 0, *index),
                Change::Rename(item) => (0, 1, item.index),
                Change::Add(_) => (1, 1, u32::MAX),
            };
            for (target, is_new) in [(new_data, data), (new_props, props)] {
                if !target.is_null() {
                    *target = is_new;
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
                (Some(Change::Rename(item)), _) => item.property(prop),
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
                    let files = file.metadata().and_then(|meta| Ok((Watch::new(&meta), Files::from_file(file)?)));
                    match files {
                        Ok((watch, files)) => {
                            let (sum, watch) = (Arc::<Mutex<Sum>>::default(), Arc::new(watch));
                            let taken = Taken { size: files.size(), identity: files.identities().remove(0), sum: sum.clone(), watch: watch.clone() };
                            lock(&self.taken).insert(index, taken);
                            identity::meanwhile(&source.path);
                            *stream = IInStream::from(InStream::new(Arc::new(Summed { files, sum, watch }), 4 << 20)).into_raw();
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
    use crate::codec::tests::{both_ways, with_codec};
    use crate::identity::tests::{delete, disk_has, move_away, put_another, with_intruder, without, OneWay, PERMISSIONS};
    use crate::identity::Ability;
    use crate::platform::volume::tests::with_file_limit;
    use crate::spans::tests::only_7_zip;
    use std::cell::{Cell, RefCell};
    use std::os::windows::fs::{FileExt, MetadataExt};
    use std::os::windows::io::AsRawHandle;
    use std::rc::Rc;
    use std::time::Instant;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::LockFile;

    fn problems_of(archive: &Archive, progress: &Arc<Progress>, sums: Option<Sums>) -> Result<Vec<Problem>> {
        run_test(archive, progress, sums).map(|tested| tested.problems)
    }

    fn volumes(limit: u64) -> (PathBuf, Volumes) {
        let dir = std::env::temp_dir().join(format!("dz-parts-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        (dir.clone(), Volumes { base: dir.join("x"), limit: Some(limit), most: None, parts: Vec::new(), position: 0, size: 0 })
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
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // One that cannot be deleted is still there, and somebody has to know about it.
        parts.set_size(150).unwrap();
        let (file, path) = parts.parts.pop().unwrap();
        drop(file);
        parts.parts.push((File::options().write(true).open(&path).unwrap(), path));
        assert!(parts.set_size(50).is_err() && parts.parts.len() == 2);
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

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let path = std::env::temp_dir().join(format!("dz-{name}-{}", util::unique_id()));
            fs::create_dir_all(&path).unwrap();
            Folder(path)
        }

        fn write(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = util::remove_tree(&self.0);
        }
    }

    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()
        };
        (0..len.div_ceil(8)).flat_map(|_| next()).take(len).collect()
    }

    /// Everything that somebody can see of an archive.
    fn listing(path: &Path) -> Vec<String> {
        let archive = Archive::open(path, &ArchiveOptions::default()).unwrap();
        let show = |i: &Item| format!("{} {} {:?} {:?} {:?} {:?} {:?} {:x} {} {}", i.path, i.is_dir, i.size, i.crc, i.modified, i.created, i.accessed, i.attributes, i.encrypted, i.method);
        archive.info.items.iter().map(show).collect()
    }

    #[test]
    fn both_writers_make_the_same_archive() {
        both_ways(|_| compare_writers());
    }

    fn compare_writers() {
        let dir = Folder::new("both-writers");
        dir.write("in/한글 폴더/문서.txt", "안녕하세요 ".repeat(9000));
        dir.write("in/plain.txt", "abc");
        dir.write("in/empty.txt", "");
        dir.write("in/large.bin", [noise(5_000_000, 3), vec![b'x'; 5_000_000]].concat());
        fs::create_dir_all(dir.0.join("in/nothing in here")).unwrap();
        let old = fs::File::options().write(true).open(dir.write("in/old.txt", "old")).unwrap();
        old.set_modified(SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(9 * 365 * 86_400)).unwrap();
        drop(old);
        let mut permissions = fs::metadata(dir.0.join("in/plain.txt")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(dir.0.join("in/plain.txt"), permissions).unwrap();
        let sources = [dir.0.join("in")];
        let volumes = Some(3_000_000);
        for (level, all_times, volume_size, password) in [
            (Level::Store, false, None, None),
            (Level::Store, true, volumes, None),
            (Level::Auto, true, None, None),
            (Level::Auto, false, volumes, None),
            (Level::Best, false, None, None),
            (Level::Auto, false, None, Some("p@ss word 1")),
            (Level::Fast, true, volumes, Some("p@ss word 1")),
            (Level::Best, false, volumes, Some("p@ss word 1")),
        ] {
            let password = password.map(str::to_string);
            let make = |name: &str, own: bool| {
                let output = dir.0.join(format!("{name}-{level:?}-{all_times}-{}.zip", password.is_some()));
                let options = CreateOptions { level, all_times, volume_size, password: password.clone(), ..CreateOptions::new(output, Kind::Zip) };
                // Also if this computer has a single processor.
                let settings = own_settings(&sources, &options).filter(|_| own).map(|settings| zipwrite::Settings { threads: 4, ..settings });
                assert_eq!(settings.is_some(), own);
                assert!(settings.as_ref().is_none_or(|settings| password.is_none() || is_encrypted_here(&scan(&sources, "", None, &[], false).found, settings)));
                let created = create_with(&sources, &options, settings, &Arc::default()).unwrap();
                assert_eq!((created.files, created.failures.len()), (5, 0));
                assert_eq!(verify_created(&created, password.clone(), &Arc::default()), Ok(vec![]), "{level:?} {own}");
                created.volumes
            };
            let (ours, theirs) = (make("own", true), make("7zip", false));
            assert_eq!(listing(&ours[0]), listing(&theirs[0]), "{level:?} {all_times}");
            if level == Level::Store {
                let read = |volumes: &[PathBuf]| volumes.iter().map(|path| fs::read(path).unwrap()).collect::<Vec<_>>();
                assert!(read(&ours) == read(&theirs) && ours.len() == if volume_size.is_some() { 4 } else { 1 }, "{all_times}");
            }
        }
    }

    /// The archive without what is encrypted, because that is different every time.
    fn without_secrets(archive: &[u8]) -> Vec<u8> {
        let number = |at: usize, len: usize| archive[at..at + len].iter().rev().fold(0, |sum, byte| sum << 8 | *byte as usize);
        let mut rest = archive.to_vec();
        let mut at = number(archive.len() - 6, 4);
        while archive[at..].starts_with(b"PK\x01\x02") {
            let start = number(at + 42, 4);
            let start = start + 30 + number(start + 26, 2) + number(start + 28, 2);
            rest[start..start + number(at + 20, 4)].fill(0);
            at += 46 + number(at + 28, 2) + number(at + 30, 2) + number(at + 32, 2);
        }
        rest
    }

    /// Down to the last byte of every header, it is what 7-Zip makes of the same files.
    #[test]
    fn encrypted_files_are_described_as_7_zip_does_it() {
        let dir = Folder::new("described");
        dir.write("in/한글 폴더/문서.txt", "안녕하세요 ".repeat(9000));
        dir.write("in/empty.txt", "");
        dir.write("in/large.bin", noise(5_000_000, 3));
        let sources = [dir.0.join("in")];
        for all_times in [false, true] {
            let password = Some("p@ss word 1".to_string());
            let open = CreateOptions { level: Level::Store, all_times, ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
            let settings = zipwrite::Settings { password: password.clone(), ..own_settings(&sources, &open).unwrap() };
            let created = create(&sources, &CreateOptions { password, ..open }, &Arc::default()).unwrap();
            let found = scan(&sources, "", None, &[], false).found;
            let mut ours = Vec::new();
            zipwrite::write(&found.iter().collect::<Vec<_>>(), &settings, &mut ours, &Progress::default()).unwrap();
            let theirs = fs::read(created.output).unwrap();
            assert!(ours != theirs && without_secrets(&ours) == without_secrets(&theirs), "{all_times}");
        }
    }

    #[test]
    fn large_files_are_encrypted_here() {
        const KB: u64 = 1 << 10;
        const MB: u64 = 1 << 20;
        both_ways(|is_with| {
            let is_here = |threads: usize, files: &[(&str, u64, usize)]| {
                let file = |name: &str, size: u64| Source { path: PathBuf::new(), name: name.into(), is_dir: false, size, attributes: 0x20, created: 0, accessed: 0, modified: 0 };
                let mut found: Vec<Source> = files.iter().flat_map(|(name, size, count)| (0..*count).map(|_| file(name, *size))).collect();
                // It does not matter how many of these there are.
                found.extend((0..1000).map(|i| Source { is_dir: true, ..file(&i.to_string(), 0) }));
                let options = CreateOptions { password: Some("a".into()), ..CreateOptions::new(PathBuf::from("x.zip"), Kind::Zip) };
                is_encrypted_here(&found, &zipwrite::Settings { threads, ..own_settings(&[], &options).unwrap() })
            };
            // Each of them has been measured with both writers, on two processors and on 24.
            for (files, with_two, with_many) in [
                (&[("a.txt", 64 * MB, 1)][..], true, true),
                (&[("a.txt", 16 * MB, 1)], true, true),
                (&[("a.txt", 12 * MB, 3)], is_with, true),
                (&[("a.txt", 16 * MB, 1), ("b.txt", 4 * KB, 512)], false, true),
                (&[("a.txt", 16 * MB, 1), ("b.txt", 4 * MB, 16)], is_with, true),
                (&[("a.txt", 64 * MB, 1), ("b.txt", 4 * MB, 48)], is_with, true),
                (&[("a.txt", 64 * MB, 1), ("b.txt", 4 * KB, 2048)], false, true),
                // Nothing but small ones.
                (&[("a.txt", 3 * KB, 4000)], false, false),
                (&[("a.txt", 4 * MB, 1)], is_with, is_with),
                // Nobody compresses these, so nobody has to wait for that.
                (&[("a.mp4", 2048 * MB, 1)], false, false),
                (&[("a.txt", 16 * MB, 1), ("b.jpg", 4 * MB, 128)], false, false),
                (&[], false, false),
            ] {
                assert_eq!([1, 2, 24].map(|threads| is_here(threads, files)), [false, with_two, with_many], "{is_with} {files:?}");
            }
        });
    }

    /// Exact boundary checks for both the codec-active rule and the 7-Zip-deflate fallback rule.
    #[test]
    fn where_the_border_of_encrypting_here_is() {
        const KB: u64 = 1 << 10;
        const MB: u64 = 1 << 20;
        /// What every file counts for on top of its size.
        const KEYS: u64 = 128 * KB;
        both_ways(|is_with| {
            let is_here = |level: Level, threads: usize, sizes: &[(&str, u64, usize)]| {
                let file = |name: &str, size: u64| Source { path: PathBuf::new(), name: name.into(), is_dir: false, size, attributes: 0x20, created: 0, accessed: 0, modified: 0 };
                let found: Vec<Source> = sizes.iter().flat_map(|(name, size, count)| (0..*count).map(|_| file(name, *size))).collect();
                let options = CreateOptions { level, password: Some("a".into()), ..CreateOptions::new(PathBuf::from("x.zip"), Kind::Zip) };
                let settings = own_settings(&[], &options).unwrap();
                assert_eq!(settings.codec.is_some(), is_with && level != Level::Best);
                is_encrypted_here(&found, &zipwrite::Settings { threads, ..settings })
            };
            for level in [Level::Auto, Level::Normal, Level::Best] {
                let uses_codec = is_with && level != Level::Best;
                assert!(!is_here(level, 1, &[("a.txt", 256 * MB, 1)]));
                if !uses_codec {
                    let most_cap = if level == Level::Auto { 8 } else { 16 };
                    for threads in [2, 4, 8, 24] {
                        let single = |size| is_here(level, threads, &[("a.txt", size, 1)]);
                        assert_eq!([ENCRYPT_MIN_LARGEST - 1, ENCRYPT_MIN_LARGEST, ENCRYPT_MIN_LARGEST + 1].map(single), [false, false, true], "{level:?} {threads}");
                        let most = threads.min(most_cap);
                        for size in [5 * MB, 100 * MB, 10 << 30] {
                            assert_eq!([most - 1, most].map(|count| is_here(level, threads, &[("a.txt", size, count)])), [true, false], "{level:?} {threads} {size}");
                        }
                        let (count, last) = (most - 1, 16 * MB - most as u64 * KEYS);
                        let with_others = |last: u64| is_here(level, threads, &[("a.txt", 16 * MB, count), ("b.txt", last, 1)]);
                        assert_eq!([last - 1, last, last + 1].map(with_others), [true, false, false], "{level:?} {threads}");
                    }
                    // Small files stay with 7-Zip.
                    for (size, count) in [(3 * KB, 4000), (13 * KB / 2, 4000)] {
                        assert_eq!([2, 8, 24].map(|threads| is_here(level, threads, &[("a.txt", size, count)])), [false; 3], "{level:?} {size}");
                    }
                    // At Normal/Best on 24 threads, 8 logs now use our parallel writer even without codec.
                    let logs_24 = level != Level::Auto;
                    assert_eq!([2, 8, 24].map(|threads| is_here(level, threads, &[("a.txt", 8_388_651, 8)])), [false, false, logs_24], "{level:?}");
                } else {
                    // With codec active: 8 logs and 59 programs (with a 5 MB binary) use our parallel writer on 2, 8, 24 threads.
                    assert_eq!([2, 8, 24].map(|threads| is_here(level, threads, &[("a.log", 8_388_651, 8)])), [true; 3], "{level:?} logs");
                    assert_eq!([2, 8, 24].map(|threads| is_here(level, threads, &[("a.dll", 600 * KB, 58), ("big.dll", 5 * MB, 1)])), [true; 3], "{level:?} programs");
                    // 4,000 small/backup files stay with 7-Zip.
                    for (size, count) in [(3 * KB, 4000), (13 * KB / 2, 4000)] {
                        assert_eq!([2, 8, 24].map(|threads| is_here(level, threads, &[("a.txt", size, count)])), [false; 3], "{level:?} {size}");
                    }
                }
            }
            // 7-Zip only stores these at Auto. With a level of its own, it would compress them for nothing and write large ones twice, and it
            // does the same at Auto if there is enough else.
            for threads in [1, 2, 4, 24] {
                for files in [("a.mp4", 256 * MB, 1), ("a.jpg", MB, 110)] {
                    assert_eq!([Level::Auto, Level::Normal, Level::Best].map(|level| is_here(level, threads, &[files])), [false, true, true], "{threads} {files:?}");
                }
                // This is what is in tests\writes.rs, and photos between many small files, which only take their time for the keys.
                let mixed = [("film.mp4", 12 * MB, 1), ("log.txt", 9 * MB, 1), ("a.txt", 3 * KB, 200)];
                assert!(is_here(Level::Auto, threads, &mixed) && is_here(Level::Normal, threads, &mixed), "{threads}");
                assert!(!is_here(Level::Auto, threads, &[("a.jpg", 100 * KB, 300), ("a.txt", 13 * KB, 1000)]), "{threads}");
            }
        });
    }

    /// What is in the volumes, one after the other. All of them but the last one have to be full.
    fn join(volumes: &[PathBuf], limit: u64) -> Vec<u8> {
        let parts: Vec<Vec<u8>> = volumes.iter().map(|path| fs::read(path).unwrap()).collect();
        let (last, others) = parts.split_last().unwrap();
        assert!(others.iter().all(|part| part.len() as u64 == limit) && (1..=limit).contains(&(last.len() as u64)), "{limit}");
        parts.concat()
    }

    /// Wherever the borders are, it is the same archive.
    #[test]
    fn volumes_are_an_archive_in_pieces() {
        both_ways(|_| cut_into_volumes());
    }

    fn cut_into_volumes() {
        let dir = Folder::new("volumes");
        dir.write("small/문서.txt", "안녕하세요 ".repeat(30));
        dir.write("small/empty.txt", "");
        // These are written piece by piece, before all of their headers is known.
        dir.write("large/a.txt", "some words that repeat themselves ".repeat(200_000));
        dir.write("large/b.jpg", noise(9_000_000, 3));
        dir.write("large/c.txt", "abc");
        let make = |name: &str, level: Level, volume_size: Option<u64>| {
            let options = CreateOptions { level, volume_size, ..CreateOptions::new(dir.0.join(format!("{}.zip", util::unique_id())), Kind::Zip) };
            assert!(own_settings(&[dir.0.join(name)], &options).is_some());
            let created = create(&[dir.0.join(name)], &options, &Arc::default()).unwrap();
            assert_eq!(verify_created(&created, None, &Arc::default()), Ok(vec![]), "{name} {level:?} {volume_size:?}");
            created
        };
        const PIECE: u64 = 4 << 20;
        for (name, level, limits) in [
            // With a single byte in every volume, there is a border everywhere.
            ("small", Level::Auto, vec![1, 2, 31, 200]),
            ("large", Level::Store, vec![1_000_000, PIECE]),
            ("large", Level::Auto, vec![1_000_000, PIECE - 1, PIECE, PIECE + 1]),
        ] {
            let whole = fs::read(make(name, level, None).output).unwrap();
            let len = whole.len() as u64;
            for limit in limits.into_iter().chain([len - 23, len - 22, len - 1]) {
                let created = make(name, level, Some(limit));
                assert!(created.volumes.len() as u64 == len.div_ceil(limit) && created.output == created.volumes[0]);
                assert!(created.volumes.iter().enumerate().all(|(i, path)| path.to_string_lossy().ends_with(&volume_name(".zip", i))));
                assert!(join(&created.volumes, limit) == whole, "{name} {level:?} {limit}");
            }
            // One is enough, so it is an archive like any other.
            for limit in [len, len + 1, u64::MAX] {
                let created = make(name, level, Some(limit));
                assert!(created.volumes == [created.output.clone()] && created.output.extension().unwrap() == "zip");
                assert!(join(&created.volumes, limit) == whole, "{name} {level:?} {limit}");
            }
        }
    }

    /// The header of a large file is on the disk already when the rest of it becomes known, and it can be in two volumes.
    #[test]
    fn a_border_can_go_through_a_header() {
        let dir = Folder::new("borders");
        dir.write("in/1.bin", noise(400_000, 1));
        dir.write("in/2.bin", noise((1 << 20) + 5, 2));
        let make = |volume_size: Option<u64>| {
            let options = CreateOptions { level: Level::Store, volume_size, ..CreateOptions::new(dir.0.join(format!("{}.zip", util::unique_id())), Kind::Zip) };
            create(&[dir.0.join("in")], &options, &Arc::default()).unwrap()
        };
        let created = make(None);
        assert_eq!(verify_created(&created, None, &Arc::default()), Ok(vec![]));
        let (whole, name) = (fs::read(created.output).unwrap(), b"in/2.bin");
        let start = whole.windows(name.len()).position(|w| w == name).unwrap() - 30;
        assert!(whole[start..].starts_with(b"PK\x03\x04"));
        for limit in start..=start + 30 + name.len() {
            let created = make(Some(limit as u64));
            assert!(created.volumes.len() == 4 && join(&created.volumes, limit as u64) == whole, "{}", limit - start);
        }
    }

    /// An archive with so many items ends with numbers that do not fit into the old list, and they can be in two volumes.
    #[test]
    fn a_border_can_go_through_the_end_of_a_large_archive() {
        let dir = Folder::new("many-volumes");
        let folder = |i: u32| Source { path: PathBuf::new(), name: i.to_string(), is_dir: true, size: 0, attributes: 0x10, created: 0, accessed: 0, modified: 0 };
        let sources: Vec<Source> = (0..0xFFFF).map(folder).collect();
        let (sources, settings) = (sources.iter().collect::<Vec<_>>(), own_settings(&[], &CreateOptions { level: Level::Store, ..CreateOptions::new(PathBuf::from("x.zip"), Kind::Zip) }).unwrap());
        let write = |name: &str, limit: Option<u64>| {
            let volumes = Mutex::new(Volumes { base: dir.0.join(name), limit, most: None, parts: Vec::new(), position: 0, size: 0 });
            zipwrite::write(&sources, &settings, &mut &volumes, &Progress::default()).unwrap();
            let parts = std::mem::take(&mut lock(&volumes).parts);
            let rename = |(i, (file, path)): (usize, (File, PathBuf))| {
                drop(file);
                let target = dir.0.join(volume_name(&format!("{name}.zip"), i));
                fs::rename(path, &target).unwrap();
                target
            };
            parts.into_iter().enumerate().map(rename).collect::<Vec<_>>()
        };
        let whole = fs::read(&write("whole", None)[0]).unwrap();
        // The old end takes 22 bytes, where to find the new one 20 more, and the new one itself another 56.
        assert!(whole[whole.len() - 98..].starts_with(b"PK\x06\x06") && whole[whole.len() - 42..].starts_with(b"PK\x06\x07"));
        for behind in [99, 98, 97, 50, 42, 41, 30, 22, 21, 1] {
            let limit = whole.len() as u64 - behind;
            let volumes = write(&behind.to_string(), Some(limit));
            assert!(volumes.len() == 2 && join(&volumes, limit) == whole, "{behind}");
            let archive = Archive::open(&volumes[0], &ArchiveOptions::default()).unwrap();
            assert!(archive.info.items.len() == 0xFFFF && !archive.info.damaged, "{behind}");
        }
    }

    /// Whether this is the temporary file of the volume with this number, and it has just been closed.
    fn is_finished(path: &Path, number: usize) -> bool {
        path.to_string_lossy().ends_with(&format!(".{number}.tmp")) && path.exists()
    }

    impl Folder {
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    /// Whatever puts an end to it, the folder is as it was, however many volumes there are already.
    #[test]
    fn nothing_is_left_of_volumes_that_were_given_up() {
        let dir = Folder::new("given-up");
        let [good, bad] = ["good.bin", "bad.bin"].map(|name| dir.0.join(name));
        for path in [&good, &bad] {
            File::create(path).unwrap().set_len(40 << 20).unwrap();
        }
        // Nobody can read the end of this one (past 38 MiB, so it always stops before the last volume).
        let holder = File::open(&bad).unwrap();
        unsafe { LockFile(HANDLE(holder.as_raw_handle()), 38 << 20, 0, 2 << 20, 0) }.unwrap();
        // The last one is left to 7-Zip.
        for (threads, password) in [(1, None), (4, None), (1, Some("secret"))] {
            let options = CreateOptions { level: Level::Store, volume_size: Some(1 << 20), threads: Some(threads), password: password.map(Into::into), ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
            assert_eq!(own_settings(&[], &options).is_some(), password.is_none());
            for source in [&good, &bad] {
                let (progress, count) = (Arc::<Progress>::default(), Rc::<Cell<u32>>::default());
                let (control, made, is_good) = (progress.control.clone(), count.clone(), source == &good);
                let intruder = move |_: &Path| {
                    made.set(made.get() + 1);
                    if is_good && made.get() == 4 {
                        control.cancel();
                    }
                };
                let error = with_intruder(intruder, || create(std::slice::from_ref(source), &options, &progress)).err().unwrap();
                // Whoever has cancelled does not wait until everything is written.
                let is_early = (4..if is_good { 10 } else { 41 }).contains(&count.get());
                assert!((error == Error::Cancelled) == is_good && is_early, "{threads} {password:?} {error} {}", count.get());
                assert_eq!((dir.names(), lock(&progress.left).as_slice()), (vec!["bad.bin".to_string(), "good.bin".into()], &[][..]), "{threads} {password:?}");
            }
        }
    }

    /// An archive can be too large for a memory card, however much room there is. Saying that the disk is full would not help anybody.
    #[test]
    fn archives_too_large_for_the_disk_say_what_to_do() {
        const MOST: u64 = 3 << 20;
        let dir = Folder::new("too-large");
        let data = noise(MOST as usize, 3);
        let (film, letters) = (dir.write("film.mp4", &data), dir.write("letters.dat", &data));
        let zeros = dir.write("zeros.dat", vec![0; 2 * MOST as usize]);
        let before = dir.names();
        // Whether anything was written before that.
        let refuse = |source: &PathBuf, options: &CreateOptions| {
            let (progress, count) = (Arc::<Progress>::default(), Rc::<Cell<u32>>::default());
            let made = count.clone();
            let intruder = move |path: &Path| made.set(made.get() + path.to_string_lossy().ends_with(".tmp") as u32);
            let error = with_file_limit(MOST, || with_intruder(intruder, || create(std::slice::from_ref(source), options, &progress))).unwrap_err();
            assert!(matches!(&error, Error::Other(why) if why.contains("FAT32") && why.contains("나누어")), "{options:?} {error}");
            assert_eq!((dir.names(), lock(&progress.left).len()), (before.clone(), 0), "{options:?}");
            count.get() > 0
        };
        let accept = |source: &PathBuf, options: &CreateOptions| {
            let created = with_file_limit(MOST, || create(std::slice::from_ref(source), options, &Arc::default())).unwrap();
            assert_eq!(verify_created(&created, options.password.clone(), &Arc::default()), Ok(vec![]));
            assert!(created.volumes.iter().all(|volume| volume.metadata().unwrap().len() <= MOST));
            created.volumes.iter().for_each(|volume| fs::remove_file(volume).unwrap());
            created.volumes.len()
        };
        both_ways(|has_codec| {
            // The codec is only for one of them.
            for kind in [Kind::Zip, Kind::SevenZip].into_iter().filter(|kind| !has_codec || *kind == Kind::Zip) {
                for password in [None, Some("secret".to_string())] {
                    let options = |level: Level, volume_size: Option<u64>| CreateOptions { level, volume_size, password: password.clone(), ..CreateOptions::new(dir.0.join("x"), kind) };
                    // The contents alone would just fit, so it only turns out in the end.
                    assert!(refuse(&letters, &options(Level::Store, None)));
                    // What does not get any smaller has to be tried first.
                    assert!(refuse(&letters, &options(Level::Normal, None)), "{kind:?} {password:?} {has_codec}");
                    assert_eq!(accept(&zeros, &options(Level::Normal, None)), 1);
                    // Volumes help, but not if they are too large as well.
                    assert_eq!(accept(&zeros, &options(Level::Store, Some(1 << 20))), 7);
                    assert_eq!(accept(&zeros, &options(Level::Store, Some(MOST))), 3);
                    assert_eq!(accept(&zeros, &options(Level::Normal, Some(10 * MOST))), 1);
                    // Here it is clear before anything is written.
                    assert!(!refuse(&zeros, &options(Level::Store, None)) && !refuse(&zeros, &options(Level::Store, Some(MOST + 1))));
                }
            }
        });
        // Nobody compresses a film either.
        let film = |size: u64| {
            File::options().write(true).open(&film).unwrap().set_len(size).unwrap();
            [Kind::Zip, Kind::SevenZip].map(|kind| refuse(&film, &CreateOptions::new(dir.0.join("x"), kind)))
        };
        assert_eq!((film(MOST), film(MOST + 1)), ([true; 2], [false; 2]));

        // Nobody has to say which folder is meant. That of the tests can be on any disk, and it stays as it is.
        for (kind, source, is_late) in [(Kind::Zip, &letters, true), (Kind::SevenZip, &letters, true), (Kind::Zip, &zeros, false), (Kind::SevenZip, &zeros, false)] {
            let output = PathBuf::from(format!("dz-relative-{}.{}", util::unique_id(), kind.extension()));
            let options = CreateOptions { level: Level::Store, ..CreateOptions::new(output.clone(), kind) };
            assert_eq!((refuse(source, &options), output.exists()), (is_late, false), "{kind:?}");
        }

        // An archive that would get too large stays as it was.
        let path = create(std::slice::from_ref(&zeros), &CreateOptions::new(dir.0.join("old.zip"), Kind::Zip), &Arc::default()).unwrap().output;
        let (old, names) = (fs::read(&path).unwrap(), dir.names());
        let archive = Archive::open(&path, &ArchiveOptions::default()).unwrap();
        let result = with_file_limit(MOST, || modify(archive, &HashSet::new(), std::slice::from_ref(&letters), "", &[], &Arc::default()));
        assert!(result.is_err_and(|e| e.to_string().contains("FAT32")) && fs::read(&path).unwrap() == old && dir.names() == names);
    }

    /// Windows does not say that a file is too large. It is only taken for that if there is nothing else that it could be.
    #[test]
    fn a_full_disk_is_still_called_that() {
        const FAT32: u64 = u32::MAX as u64;
        let (dir, mut parts) = volumes(100);
        let mut say = |most: Option<u64>, code: i32, length: u64| {
            parts.most = most;
            let error = parts.explain(io::Error::from_raw_os_error(code), length);
            cannot_write(&parts, &error)
        };
        for code in [112, 87] {
            assert_eq!(say(Some(FAT32), code, FAT32 - 5), too_large(), "{code}");
        }
        for (most, length) in [(Some(FAT32), 1 << 30), (None, FAT32 + 1), (None, 5)] {
            assert_eq!(say(most, 112, length), Error::NoSpace { needed: 0, free: 0 }, "{most:?} {length}");
            assert!(matches!(say(most, 87, length), Error::Other(why) if !why.contains("FAT32")), "{most:?} {length}");
        }
        drop(parts);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Somebody else has the same idea for a name at the same time, or does something to the volumes.
    #[test]
    fn nobody_takes_what_others_have_put_there() {
        let dir = Folder::new("intruder");
        let source = dir.write("in.bin", noise(350_000, 3));
        let options = CreateOptions { level: Level::Store, volume_size: Some(100_000), ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
        // The result, what there is of theirs, and what else. After that, only the source is left.
        let run = |intruder: fn(&Path)| {
            let progress = Arc::<Progress>::default();
            let created = with_intruder(intruder, || create(std::slice::from_ref(&source), &options, &progress));
            assert_eq!(*lock(&progress.left), []);
            if let Ok(created) = &created {
                assert_eq!(verify_created(created, None, &Arc::default()), Ok(vec![]));
            }
            let is_theirs = |name: &String| fs::read(dir.0.join(name)).unwrap().iter().all(|byte| *byte == b'x');
            let (theirs, others): (Vec<String>, Vec<String>) = dir.names().into_iter().filter(|name| name != "in.bin").partition(is_theirs);
            theirs.iter().chain(&others).for_each(|name| fs::remove_file(dir.0.join(name)).unwrap());
            (created.map(drop), theirs, others)
        };
        let volumes = |name: &str| (0..4).map(|i| volume_name(name, i)).collect::<Vec<_>>();

        // As soon as a volume has its name, it has to stay there until all of them have theirs.
        let calm = run(|path| {
            let first = path.with_file_name("x.zip.001");
            if path != first && path.extension().is_some_and(|extension| extension != "tmp") {
                assert!(fs::rename(&first, first.with_extension("away")).is_err() && fs::remove_file(&first).is_err() && fs::write(&first, "xxx").is_err());
            }
        });
        assert_eq!(calm, (Ok(()), vec![], volumes("x.zip")));
        // Right before the second one gets its name, somebody takes that. All of them get the next one, also the first.
        let taken = run(|path| if path.ends_with("x.zip.002") { fs::write(path, "xxx").unwrap() });
        assert_eq!(taken, (Ok(()), vec!["x.zip.002".to_string()], volumes("x (2).zip")));

        // Before it has its name, others can do more to it. It is found wherever it is.
        let (result, theirs, others) = run(|path| if is_finished(path, 2) { put_another(path, move_away) });
        assert_eq!((result, theirs.len(), others), (Ok(()), 1, volumes("x.zip")));
        assert!(theirs[0].ends_with(".2.tmp"), "{theirs:?}");
        // This time, it is gone for good. The first one has its name already.
        let (result, theirs, others) = run(|path| if is_finished(path, 2) { put_another(path, delete) });
        assert!(result.is_err_and(|error| error.to_string().contains("x.zip.002")));
        assert!(theirs.iter().all(|name| name.ends_with(".2.tmp")) && others.is_empty(), "{theirs:?} {others:?}");
    }

    /// Between one volume and the next, there is a chance to say no.
    #[test]
    fn names_are_given_until_somebody_cancels() {
        let dir = Folder::new("cancelled-names");
        let source = dir.write("in.bin", noise(350_000, 3));
        for volume_size in [None, Some(100_000)] {
            let options = CreateOptions { level: Level::Store, volume_size, ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
            let progress = Arc::<Progress>::default();
            let (control, last) = (progress.control.clone(), dir.0.join(if volume_size.is_some() { "x.zip.004" } else { "x.zip" }));
            let result = with_intruder(move |path| if path == last { control.cancel() }, || create(std::slice::from_ref(&source), &options, &progress));
            assert_eq!((result.err(), dir.names(), lock(&progress.left).len()), (Some(Error::Cancelled), vec!["in.bin".to_string()], 0));

            // Also while somebody else is still looking at the last one.
            let progress = Arc::<Progress>::default();
            let (count, name) = if volume_size.is_some() { (4, "x.zip.004") } else { (1, "x.zip") };
            let (control, last) = (progress.control.clone(), dir.0.join(name));
            let (mut readers, mut attempts) = (Vec::new(), 0);
            let intruder = move |path: &Path| {
                if is_finished(path, count) {
                    readers.push(identity::hold(path).unwrap());
                }
                attempts += (path == last) as u32;
                if attempts == 2 {
                    control.cancel();
                    readers.clear();
                }
            };
            let result = with_intruder(intruder, || create(std::slice::from_ref(&source), &options, &progress));
            assert_eq!((result.err(), dir.names(), lock(&progress.left).len()), (Some(Error::Cancelled), vec!["in.bin".to_string()], 0));
        }
    }

    #[test]
    fn what_stays_of_an_archive_is_no_secret() {
        let dir = Folder::new("one-way");
        if !disk_has(&dir.0, PERMISSIONS) {
            return;
        }
        let source = dir.write("in.bin", noise(350_000, 3));
        let sources = std::slice::from_ref(&source);
        let archive = create(sources, &CreateOptions::new(dir.0.join("old.zip"), Kind::Zip), &Arc::default()).unwrap().output;
        let old = fs::read(&archive).unwrap();
        let _one_way = OneWay::new(&dir.0);
        let check = |count: usize, job: &dyn Fn(&Arc<Progress>) -> Result<()>| {
            let (known, progress, begin) = (dir.names(), Arc::<Progress>::default(), Instant::now());
            let error = job(&progress).unwrap_err();
            let mut left: Vec<String> = lock(&progress.left).iter().map(|problem| problem.path.rsplit_once('\\').unwrap().1.to_string()).collect();
            left.sort();
            let new: Vec<String> = dir.names().into_iter().filter(|name| !known.contains(name)).collect();
            assert!(error != Error::Cancelled && left.len() == count && left == new, "{error} {left:?} {new:?}");
            // Nobody waits for every single one. For all of the volumes, that would be 22 seconds.
            assert!(begin.elapsed().as_secs() < 20, "{:?}", begin.elapsed());
        };
        let options = CreateOptions { level: Level::Store, volume_size: Some(20_000), ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
        check(18, &|progress| create(sources, &options, progress).map(drop));
        check(1, &|progress| modify(Archive::open(&archive, &ArchiveOptions::default())?, &HashSet::new(), sources, "again", &[], progress).map(drop));
        assert!(fs::read(&archive).unwrap() == old);
    }

    /// Right before the new version takes the place of the old one, somebody changes their mind, or something else is there.
    #[test]
    fn a_change_that_comes_too_late_changes_nothing() {
        let dir = Folder::new("late-change");
        let source = dir.write("in.bin", noise(350_000, 3));
        let path = create(std::slice::from_ref(&source), &CreateOptions::new(dir.0.join("x.zip"), Kind::Zip), &Arc::default()).unwrap().output;
        let old = fs::read(&path).unwrap();
        // Not every drive replaces an archive that is still open, so there is a second time.
        const OLD_DRIVE: &[Ability] = &[Ability::FreeNames];
        let change = |missing: &'static [Ability], time: u32, intruder: fn(&Path, &Progress)| {
            let progress = Arc::<Progress>::default();
            let (watched, at, mut times) = (progress.clone(), path.clone(), 0);
            let intruder = move |name: &Path| {
                times += (name == at) as u32;
                if name == at && times == time {
                    intruder(name, &watched);
                }
            };
            let archive = Archive::open(&path, &ArchiveOptions::default()).unwrap();
            let change = || modify(archive, &HashSet::new(), std::slice::from_ref(&source), "again", &[], &progress);
            let result = with_intruder(intruder, || without(missing, change));
            assert_eq!(*lock(&progress.left), []);
            (result, dir.names())
        };
        let both = ["in.bin", "x.zip"].map(str::to_string).to_vec();
        assert_eq!(change(&[], 1, |_, progress| progress.control.cancel()), (Err(Error::Cancelled), both.clone()));
        assert!(fs::read(&path).unwrap() == old);
        for (missing, time) in [(&[][..], 1), (OLD_DRIVE, 1), (OLD_DRIVE, 2)] {
            // From outside, the other one looks the same.
            let others = ["in.bin", "moved.bin", "x.zip"].map(str::to_string).to_vec();
            assert_eq!(change(missing, time, |path, _| put_another(path, move_away)), (Err(Error::Changed), others), "{missing:?} {time}");
            assert!(fs::read(&path).unwrap().iter().all(|byte| *byte == b'x') && fs::read(dir.0.join("moved.bin")).unwrap() == old);
            fs::rename(dir.0.join("moved.bin"), &path).unwrap();
        }
        assert_eq!(change(&[], 1, |_, _| ()), (Ok(Modified::default()), both.clone()));
        // The second time, it is too late to cancel.
        assert_eq!(change(OLD_DRIVE, 2, |_, progress| progress.control.cancel()), (Ok(Modified::default()), both));
        assert_eq!(listing(&path).len(), 2);
    }

    /// The same goes for another name.
    #[test]
    fn a_name_that_comes_too_late_changes_nothing() {
        let dir = Folder::new("late-rename");
        let source = dir.write("in.bin", noise(50_000, 3));
        for kind in [Kind::Zip, Kind::SevenZip] {
            let path = create(std::slice::from_ref(&source), &CreateOptions::new(dir.0.join("x"), kind), &Arc::default()).unwrap().output;
            let old = fs::read(&path).unwrap();
            let change = |intruder: fn(&Path, &Progress)| {
                let progress = Arc::<Progress>::default();
                let (watched, at) = (progress.clone(), path.clone());
                let archive = Archive::open(&path, &ArchiveOptions::default()).unwrap();
                let intruder = move |name: &Path| if name == at { intruder(name, &watched) };
                let result = with_intruder(intruder, || rename(archive, &Entry::File(0), "new.bin", &progress));
                assert_eq!(*lock(&progress.left), []);
                (result, dir.names())
            };
            let both = ["in.bin", "x"].map(str::to_string).to_vec();
            assert_eq!(change(|_, progress| progress.control.cancel()), (Err(Error::Cancelled), both.clone()));
            assert!(fs::read(&path).unwrap() == old);
            let others = ["in.bin", "moved.bin", "x"].map(str::to_string).to_vec();
            assert_eq!(change(|path, _| put_another(path, move_away)), (Err(Error::Changed), others));
            assert!(fs::read(&path).unwrap().iter().all(|byte| *byte == b'x') && fs::read(dir.0.join("moved.bin")).unwrap() == old);
            fs::rename(dir.0.join("moved.bin"), &path).unwrap();
            assert_eq!(change(|_, _| ()), (Ok(()), both));
            assert!(listing(&path)[0].starts_with("new.bin "));
            fs::remove_file(&path).unwrap();
        }
    }

    /// What was empty when somebody looked into it can be a document a moment later.
    #[test]
    fn nothing_is_junk_because_of_what_it_was_before() {
        let dir = Folder::new("new-junk");
        let path = dir.write("._draft.txt", "");
        let look = |intruder: fn(&Path) -> io::Result<()>| {
            let tried = Rc::<RefCell<Vec<io::Result<()>>>>::default();
            let result = tried.clone();
            let junk = with_intruder(move |path| result.borrow_mut().push(intruder(path)), || junk_in(&path)).unwrap();
            let tried: Vec<bool> = tried.borrow().iter().map(|result| result.is_ok()).collect();
            (junk.files[0].1.unwrap(), tried)
        };
        // Right after that, nobody can write to it. Whoever puts another one there keeps that.
        let (empty, tried) = look(|path| fs::write(path, "my text"));
        assert_eq!((empty.size, tried, path.metadata().unwrap().len()), (0, vec![false], 0));
        let (moved, tried) = look(|path| fs::rename(path, path.with_file_name("moved.txt")).and_then(|()| fs::write(path, "my text")));
        assert_eq!((moved, tried), (empty, vec![true]));
        assert!(!identity::remove_same(&path, &moved).unwrap() && fs::read(&path).unwrap() == b"my text");
        fs::write(&path, [&names::APPLE_DOUBLE[..], b"and more"].concat()).unwrap();
        assert!(junk_in(&path).is_some());
        // Somebody is still writing to it.
        let writer = File::options().append(true).open(&path).unwrap();
        assert!(junk_in(&path).is_none());
        drop(writer);
        fs::write(&path, "my text").unwrap();
        assert!(junk_in(&path).is_none());
    }

    /// Somebody adds to a file just when it is about to be read, so the archive ends before that.
    #[test]
    fn what_was_added_to_a_file_is_not_deleted() {
        let dir = Folder::new("grown");
        let data = b"the first line, and the second line";
        let path = dir.write("log.txt", data);
        let sources = [path.clone()];
        let changes: Vec<Change> = scan(&sources, "", None, &[], false).found.into_iter().map(Change::Add).collect();
        for read in [data.len() - 1, data.len()] {
            let mut crc = Crc::default();
            crc.update(&data[..read]);
            let taken = Taken { size: read as u64, identity: Identity::of(&path).ok(), sum: Arc::new(Mutex::new(Sum::known(crc.value(), read as u64))), watch: Arc::new(Watch::new(&path.metadata().unwrap())) };
            assert_eq!(taken.has_changed(), read < data.len());
            let (contents, originals) = account_for(&sources, &changes, &HashMap::from([(0, taken)]), &[]);
            // Whatever has been read is in there, and nothing is wrong with that.
            assert_eq!((contents[0].size, contents[0].crc), (read as u64, Some(crc.value())));
            let is_all = read == data.len();
            assert_eq!((originals.delete(true, None), path.exists()), (if is_all { Ok(()) } else { Err(Error::Changed) }, !is_all));
        }
    }

    /// What somebody does to a file that is open for reading.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Touch {
        Shorten,
        Extend,
        /// Its length stays the same.
        Overwrite,
        Nothing,
    }

    const TOUCHES: [Touch; 4] = [Touch::Shorten, Touch::Extend, Touch::Overwrite, Touch::Nothing];

    impl Touch {
        fn apply(self, path: &Path) {
            let file = File::options().write(true).open(path).unwrap();
            let len = file.metadata().unwrap().len();
            match self {
                Touch::Shorten => file.set_len(len / 2).unwrap(),
                Touch::Extend => assert_eq!(file.seek_write(b"more", len).unwrap(), 4),
                Touch::Overwrite => assert_eq!(file.seek_write(b"other", len - 5).unwrap(), 5),
                Touch::Nothing => {}
            }
        }
    }

    /// Somebody writes to a file as soon as it is open here, and nothing else happens to the others.
    fn with_touch<T>(touch: Touch, path: &Path, work: impl FnOnce() -> T) -> T {
        let (path, count) = (path.to_path_buf(), Rc::<Cell<u32>>::default());
        let own = count.clone();
        let intruder = move |at: &Path| {
            if at == path {
                own.set(own.get() + 1);
                touch.apply(at);
            }
        };
        let result = with_intruder(intruder, work);
        assert_eq!(count.get(), 1, "{touch:?}");
        result
    }

    /// A file from an hour ago, so that whoever writes to it now changes its time for certain.
    fn write_old(dir: &Folder, name: &str, data: &[u8]) -> PathBuf {
        let path = dir.write(name, data);
        let time = SystemTime::now() - std::time::Duration::from_secs(3600);
        File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        path
    }

    fn told(entry: &str, path: &Path) -> Changed {
        Changed { entry: entry.into(), problem: Problem { path: path.to_string_lossy().into_owned(), reason: CHANGED.get().into() } }
    }

    /// Whoever writes the archive, it says which files have changed. They still count, and nobody deletes them.
    #[test]
    fn files_that_change_while_they_are_read_are_told() {
        let dir = Folder::new("changing");
        // One that is read at once, and one in several pieces.
        for size in [300_000, 5_000_000] {
            for (kind, level, password, is_own) in [
                (Kind::Zip, Level::Store, None, true),
                (Kind::Zip, Level::Normal, None, true),
                (Kind::Zip, Level::Store, Some("secret"), false),
                (Kind::SevenZip, Level::Store, None, false),
                (Kind::SevenZip, Level::Fast, None, false),
            ] {
                for touch in TOUCHES {
                    let name = format!("{size} {kind:?} {level:?} {password:?} {touch:?}");
                    let path = write_old(&dir, "in\\film.bin", &noise(size, 3));
                    let calm = write_old(&dir, "in/calm.txt", b"nobody writes to this one");
                    write_old(&dir, "in/empty.txt", b"");
                    let password = password.map(str::to_string);
                    // The intruder only knows this thread.
                    let options = CreateOptions { level, threads: Some(1), password: password.clone(), ..CreateOptions::new(dir.0.join(format!("x.{}", kind.extension())), kind) };
                    let sources = [dir.0.join("in")];
                    assert_eq!(own_settings(&sources, &options).is_some(), is_own, "{name}");
                    let created = with_touch(touch, &path, || create(&sources, &options, &Arc::default())).unwrap();

                    let is_calm = touch == Touch::Nothing;
                    let expected = if is_calm { vec![] } else { vec![told("in/film.bin", &path)] };
                    assert_eq!((created.changed.as_slice(), created.files, created.failures.as_slice()), (expected.as_slice(), 3, &[][..]), "{name}");
                    // Only what is missing can be seen in the archive.
                    let problems = verify_created(&created, password, &Arc::default()).unwrap();
                    assert_eq!(problems.len(), (touch == Touch::Shorten) as usize, "{name}: {problems:?}");
                    let deleted = created.originals.delete(true, None);
                    assert_eq!((deleted, path.exists(), calm.exists()), (if is_calm { Ok(()) } else { Err(Error::Changed) }, !is_calm, !is_calm), "{name}");
                    created.volumes.iter().for_each(|volume| fs::remove_file(volume).unwrap());
                }
            }
        }
    }

    /// Several threads read the pieces of a large file, and somebody writes to it when a part of the archive is there already.
    #[test]
    fn a_change_in_the_middle_of_a_file_is_told() {
        let dir = Folder::new("changing-middle");
        for threads in [1, 4] {
            for touch in TOUCHES {
                let path = write_old(&dir, "film.bin", &noise(40_000_000, 3));
                let options = CreateOptions { level: Level::Store, threads: Some(threads), volume_size: Some(4 << 20), ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
                let (at, mut times) = (path.clone(), 0);
                let intruder = move |name: &Path| {
                    times += name.extension().is_some_and(|extension| extension == "tmp") as u32;
                    if times == 2 {
                        times += 1;
                        touch.apply(&at);
                    }
                };
                let created = with_intruder(intruder, || create(std::slice::from_ref(&path), &options, &Arc::default())).unwrap();
                assert_eq!((created.changed.len(), created.files, created.failures.len()), ((touch != Touch::Nothing) as usize, 1, 0), "{threads} {touch:?}");
                created.volumes.iter().for_each(|volume| fs::remove_file(volume).unwrap());
            }
        }
    }

    /// Somebody writes to a file that is just being read, and puts its time back after that. From outside, it is the same as before.
    #[test]
    fn a_change_counts_even_if_the_time_is_put_back() {
        let dir = Folder::new("time-put-back");
        for (kind, password, volume_size) in [(Kind::Zip, None, Some(4 << 20)), (Kind::Zip, Some("secret"), None), (Kind::SevenZip, None, None)] {
            let name = format!("{kind:?} {password:?}");
            let path = write_old(&dir, "film.bin", &noise(20_000_000, 3));
            let calm = write_old(&dir, "calm.txt", b"nobody writes to this one");
            let (known, time) = (Identity::of(&path).unwrap(), path.metadata().unwrap().modified().unwrap());
            let options = CreateOptions { level: Level::Store, threads: Some(1), password: password.map(str::to_string), volume_size, ..CreateOptions::new(dir.0.join("x.new"), kind) };
            let (at, steps) = (path.clone(), Rc::<Cell<u32>>::default());
            let own = steps.clone();
            let intruder = move |name: &Path| {
                // In the middle of the file where the volumes tell how far it has got, and otherwise before the first byte of it.
                let is_open = if volume_size.is_some() { name.to_string_lossy().ends_with(".2.tmp") } else { name == at };
                let is_read = name != at && name.extension().is_none_or(|extension| extension != "tmp");
                if own.get() == 0 && is_open {
                    Touch::Overwrite.apply(&at);
                    own.set(1);
                } else if own.get() == 1 && is_read {
                    // The archive is just getting its name.
                    File::options().write(true).open(&at).unwrap().set_modified(time).unwrap();
                    own.set(2);
                }
            };
            let created = with_intruder(intruder, || create(&[path.clone(), calm.clone()], &options, &Arc::default())).unwrap();
            assert_eq!((steps.get(), Identity::of(&path).unwrap() == known), (2, true), "{name}");
            assert!(fs::read(&path).unwrap() != noise(20_000_000, 3), "{name}");

            assert_eq!(created.changed, [told("film.bin", &path)], "{name}");
            for for_good in [true, false] {
                assert_eq!(created.originals.delete(for_good, None), Err(Error::Changed), "{name}");
            }
            assert!(path.exists() && calm.exists(), "{name}");
            created.volumes.iter().for_each(|volume| fs::remove_file(volume).unwrap());
        }
    }

    /// One of them gets another name in the archive. Whichever has changed, nobody takes it for the other one.
    #[test]
    fn a_changed_file_is_known_by_its_name_in_the_archive() {
        let dir = Folder::new("changed-twin");
        for (kind, level, number, entry) in [(Kind::Zip, Level::Store, 0, "a (2).txt"), (Kind::Zip, Level::Store, 1, "a.txt"), (Kind::SevenZip, Level::Fast, 0, "a (2).txt")] {
            let twins = [write_old(&dir, "1/a.txt", &noise(300_000, 3)), write_old(&dir, "2/a.txt", &noise(300_000, 5))];
            let options = CreateOptions { level, threads: Some(1), ..CreateOptions::new(dir.0.join("x.new"), kind) };
            let created = with_touch(Touch::Shorten, &twins[number], || create(&twins, &options, &Arc::default())).unwrap();
            assert_eq!(created.changed, [told(entry, &twins[number])], "{kind:?}");
            // Whoever reads the archive back calls it the same.
            let problems = verify_created(&created, None, &Arc::default()).unwrap();
            assert_eq!(problems.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), [entry], "{kind:?}");
            fs::remove_file(created.output).unwrap();
        }
    }

    /// The same when files are added to an archive. One that would replace something in there leaves everything as it was.
    #[test]
    fn files_that_change_while_they_are_added_are_told() {
        let dir = Folder::new("changing-added");
        for kind in [Kind::Zip, Kind::SevenZip] {
            for touch in TOUCHES {
                let name = format!("{kind:?} {touch:?}");
                // Nobody compresses this one, so it is read by the thread that the intruder knows.
                let path = write_old(&dir, "film.mp4", &noise(5_000_000, 3));
                let archive = create(&[path.clone(), write_old(&dir, "kept.txt", b"kept")], &CreateOptions::new(dir.0.join(format!("x.{}", kind.extension())), kind), &Arc::default()).unwrap().output;
                for folder in ["", "new"] {
                    let path = write_old(&dir, "film.mp4", &noise(5_000_000, 5));
                    let (calm, gone) = (write_old(&dir, "calm.txt", b"calm"), write_old(&dir, "locked.txt", b"locked"));
                    // What cannot be read comes first.
                    let _holder = std::os::windows::fs::OpenOptionsExt::share_mode(File::options().read(true), 0).open(&gone).unwrap();
                    let old = Archive::open(&archive, &ArchiveOptions::default()).unwrap();
                    let (before, names, progress) = (fs::read(&archive).unwrap(), dir.names(), Arc::<Progress>::default());
                    let result = with_touch(touch, &path, || modify(old, &HashSet::new(), &[path.clone(), calm, gone.clone()], folder, &[], &progress));
                    assert_eq!((dir.names(), lock(&progress.left).len()), (names, 0), "{name} {folder}");
                    if touch != Touch::Nothing && folder.is_empty() {
                        let Err(Error::Other(reason)) = result else { panic!("{name}: {result:?}") };
                        assert!(reason.starts_with("압축하는 동안 새 파일이 바뀌어서") && reason.ends_with(path.to_str().unwrap()), "{name}: {reason}");
                        assert!(fs::read(&archive).unwrap() == before, "{name}");
                        continue;
                    }
                    let Modified { failures, changed } = result.unwrap();
                    assert_eq!(failures.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), [gone.to_str().unwrap()], "{name} {folder}");
                    let expected = if touch == Touch::Nothing { vec![] } else { vec![told("", &path).problem] };
                    assert_eq!(changed, expected, "{name} {folder}");
                }
                let changed = Archive::open(&archive, &ArchiveOptions::default()).unwrap();
                let is_calm = touch == Touch::Nothing;
                assert_eq!(changed.info.items.iter().filter(|i| !i.is_dir).count(), if is_calm { 5 } else { 4 }, "{name}");
                assert_eq!(test(&changed, &Arc::default()), Ok(vec![]), "{name}");
                // The one from before is still whole.
                let film = changed.info.items.iter().find(|i| i.path == "film.mp4").unwrap().index;
                assert!(changed.read(film, 5_000_000).unwrap() == noise(5_000_000, if is_calm { 5 } else { 3 }), "{name}");
                drop(changed);
                fs::remove_file(archive).unwrap();
            }
        }
    }

    /// Takes a while and more than 8 GB of disk space: cargo test --release -- --ignored beyond_four
    #[test]
    #[ignore]
    fn volumes_beyond_four_gigabytes() {
        let dir = Folder::new("huge-volumes");
        let size = (4u64 << 30) + 12_345;
        dir.write("in/z.txt", "last");
        File::create(dir.0.join("in/film.mp4")).unwrap().set_len(size).unwrap();
        // The borders go through the header of the last file, which is behind the first four gigabytes, and through the end.
        let film = 30 + "in/".len() as u64 + 30 + "in/film.mp4".len() as u64 + 20 + size;
        for limit in [1 << 30, film + 10, film + 100] {
            let options = CreateOptions { volume_size: Some(limit), ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
            assert!(own_settings(&[dir.0.join("in")], &options).is_some());
            let created = create(&[dir.0.join("in")], &options, &Arc::default()).unwrap();
            assert_eq!(created.volumes.len(), if limit == 1 << 30 { 5 } else { 2 });
            assert_eq!(verify_created(&created, None, &Arc::default()), Ok(vec![]));
            let archive = Archive::open(&created.output, &ArchiveOptions::default()).unwrap();
            assert_eq!(only_7_zip(|| problems_of(&archive, &Arc::default(), None)), Ok(vec![]));
            let files: Vec<&Item> = archive.info.items.iter().filter(|i| !i.is_dir).collect();
            assert_eq!(files.iter().map(|i| (i.size, i.packed)).collect::<Vec<_>>(), [(Some(size), Some(size)), (Some(4), Some(4))]);
            assert_eq!(archive.read(files[1].index, 100).unwrap(), b"last");
            drop(archive);
            created.volumes.iter().for_each(|path| fs::remove_file(path).unwrap());
        }
    }

    #[test]
    fn only_ordinary_zip_files_are_written_here() {
        let own = |change: &dyn Fn(&mut CreateOptions)| {
            let mut options = CreateOptions::new(PathBuf::from("x.zip"), Kind::Zip);
            change(&mut options);
            own_settings(&[], &options)
        };
        assert!(own(&|_| ()).is_some_and(|s| s.auto && s.level == 3) && own(&|o| o.method = Some(Method::Deflate)).is_some());
        assert!(own(&|o| o.level = Level::Best).is_some_and(|s| !s.auto && s.level == 9) && own(&|o| o.threads = Some(1)).is_some_and(|s| s.threads == 1));
        assert!(own(&|o| o.kind = Kind::SevenZip).is_none() && own(&|o| o.volume_size = Some(1 << 20)).is_some());
        assert!(own(&|o| o.method = Some(Method::Lzma)).is_none());
        // Without compressing anything, the method does not matter.
        assert!(own(&|o| (o.level, o.method) = (Level::Store, Some(Method::Lzma))).is_some_and(|s| s.level == 0));

        // With a password, that is only so if there is something to compress. The old encryption is always left to 7-Zip.
        let locked = |change: &dyn Fn(&mut CreateOptions)| {
            own(&|o| {
                o.password = Some("a".into());
                change(o);
            })
        };
        assert!(locked(&|_| ()).is_some_and(|s| s.password.as_deref() == Some("a")) && locked(&|o| o.volume_size = Some(1 << 20)).is_some());
        assert!(locked(&|o| o.level = Level::Best).is_some() && locked(&|o| o.level = Level::Store).is_none());
        assert!(locked(&|o| o.weak_encryption = true).is_none() && locked(&|o| o.method = Some(Method::Bzip2)).is_none());

        // The codec does everything but what 7-Zip does better.
        let with = |change: &dyn Fn(&mut CreateOptions)| with_codec(|| own(change).unwrap().codec.is_some());
        for level in [Level::Auto, Level::Store, Level::Fast, Level::Normal, Level::High] {
            assert!(with(&|o| o.level = level), "{level:?}");
        }
        assert!(!with(&|o| o.level = Level::Best) && !with(&|o| o.word_size = Some(64)));
    }

    #[test]
    fn the_smallest_archive_does_not_depend_on_the_codec() {
        let dir = Folder::new("smallest");
        // One that is cut into pieces, one that is not, and one that cannot get any smaller.
        let lines = |count: u32| (0..count).map(|i| format!("{} {:x} some line\r\n", i % 977, i.wrapping_mul(2_654_435_761) >> 12)).collect::<String>();
        dir.write("in/large.txt", lines(250_000));
        dir.write("in/small.txt", lines(20_000));
        dir.write("in/noise.jpg", noise(300_000, 7));
        let make = |name: &str, level: Level| {
            let options = CreateOptions { level, ..CreateOptions::new(dir.0.join(name), Kind::Zip) };
            let created = create(&[dir.0.join("in")], &options, &Arc::default()).unwrap();
            assert_eq!(verify_created(&created, None, &Arc::default()), Ok(vec![]), "{name}");
            fs::read(created.output).unwrap()
        };
        let (smallest, small) = with_codec(|| (make("with.zip", Level::Best), make("small.zip", Level::High)));
        assert!(smallest == make("without.zip", Level::Best));
        assert!(smallest.len() < small.len(), "{} {}", smallest.len(), small.len());
    }

    #[test]
    fn some_files_are_compressed_already() {
        for (name, size, expected) in [("a.JPG", 1, true), ("b\\clip.m2ts", 1, true), ("c.3gp", 1, true), ("c.txt", 1 << 30, false), ("main.ts", 5000, false), ("film.ts", 1 << 20, true), ("ts", 1 << 30, false), ("a.HIF", 1, true), ("a.heif", 1, true), ("a.jxl", 1, true), ("a.jp2", 1, true), ("a.qoi", 1, true), ("a.tga", 1, false), ("a.svg", 1, false)] {
            assert_eq!(is_compressed(name, size), expected, "{name}");
        }
        for extension in ["mts", "vob", "asf", "rm", "rmvb", "f4v", "3g2", "mp3", "m4a", "aac", "flac", "opus", "ogg", "wma", "ape"] {
            assert!(is_compressed(&format!("a.{extension}"), 1), "{extension}");
        }
        // Nothing has been done about the size of these.
        assert!(!is_compressed("a.wav", 1 << 30));
    }

    #[test]
    fn memory_is_left_for_others() {
        const GB: u64 = 1 << 30;
        assert_eq!(memory_limit(4 * GB, 3 * GB), 2 * GB);
        assert_eq!(memory_limit(4 * GB, GB / 2), 256 << 20);
        // Never more than 7-Zip would take by itself.
        assert_eq!(memory_limit(10 * GB, 10 * GB), 8 * GB);
        // 7-Zip knows what this means.
        let library = Library::get().unwrap();
        let handler = library.create_out(library.format("7z").unwrap()).unwrap();
        let settings: ISetProperties = handler.cast().unwrap();
        assert_eq!(set_properties(&settings, &[("x", PropVar::from_u32(5)), ("memuse", in_bytes(256 << 20))]), S_OK);
        assert_ne!(set_properties(&settings, &[("memuse", PropVar::from_text("much"))]), S_OK);
        assert_ne!(set_properties(&settings, &[("nonsense", in_bytes(1))]), S_OK);
    }

    #[test]
    fn a_quick_look_finds_the_same() {
        let dir = Folder::new("quick-scan");
        for name in ["in/b/2.txt", "in/b/10.txt", "in/a.txt", "in/Thumbs.db", "in/c/d/e.txt"] {
            dir.write(name, name);
        }
        dir.write("in/empty.txt", "");
        let look = |quick: bool| {
            let scan = scan(&[dir.0.join("in")], "", None, &["thumbs.db".into()], quick);
            assert!(scan.failures.is_empty() && !scan.left_out && scan.junk.files.len() == 1);
            scan.found.into_iter().map(|s| (s.path, s.name, s.is_dir, s.size, s.attributes, s.created, s.modified)).collect::<Vec<_>>()
        };
        assert_eq!((look(true).len(), look(true)), (9, look(false)));
    }

    /// Somebody has written to the file by another of its names, which the list of the folder does not know about.
    #[test]
    fn old_lists_do_no_harm() {
        let dir = Folder::new("hard-link");
        let first = dir.write("in/first.txt", "short");
        fs::create_dir_all(dir.0.join("elsewhere")).unwrap();
        fs::hard_link(&first, dir.0.join("elsewhere/second.txt")).unwrap();
        let data = "longer ".repeat(1_000_000);
        dir.write("elsewhere/second.txt", &data);
        let created = create(&[dir.0.join("in")], &CreateOptions::new(dir.0.join("x.zip"), Kind::Zip), &Arc::default()).unwrap();
        assert_eq!(verify_created(&created, None, &Arc::default()), Ok(vec![]));
        let archive = Archive::open(&created.output, &ArchiveOptions::default()).unwrap();
        let item = archive.info.items.iter().find(|i| !i.is_dir).unwrap();
        let meta = first.symlink_metadata().unwrap();
        assert_eq!((item.size, item.modified), (Some(data.len() as u64), Some(meta.last_write_time())));
        drop(archive);
        created.originals.delete(true, None).unwrap();
        assert!(!first.exists());
    }

    #[test]
    fn dictionaries_are_recognized() {
        for (method, expected) in [
            ("LZMA2:26", Some(64 << 20)),
            ("BCJ2 LZMA:48m:lc3", Some(48 << 20)),
            ("PPMD:o6:mem24", Some(16 << 20)),
            ("PPMD:o32:mem192m 7zAES:19", Some(192 << 20)),
            ("LZMA2:1536k", Some(1536 << 10)),
            ("v6:m3:32M", Some(32 << 20)),
            ("m3:22", Some(4 << 20)),
            ("LZMA2:99", Some(u64::MAX)),
            ("Copy", None),
            ("Deflate", None),
            ("", None),
        ] {
            assert_eq!(crate::extract::dictionary_size(method), expected, "{method}");
        }
    }

    /// Whoever looks at an archive, and however many at once, it is the same that is wrong with it.
    #[test]
    fn testing_together_finds_the_same_as_alone() {
        both_ways(|_| test_together());
    }

    /// Whoever writes an archive and whoever checks it, they agree on what is in there.
    #[test]
    fn archives_are_checked_the_same_with_and_without_the_codec() {
        let dir = Folder::new("check-both");
        dir.write("in/large.txt", "some words that repeat themselves ".repeat(400_000));
        dir.write("in/noise.bin", noise(5_000_000, 5));
        dir.write("in/empty.txt", "");
        for i in 0..250 {
            dir.write(&format!("in/sub/{i}.txt"), format!("{i} ").repeat(i));
        }
        let make = |name: &str| create(&[dir.0.join("in")], &CreateOptions::new(dir.0.join(name), Kind::Zip), &Arc::default()).unwrap();
        for created in [make("without.zip"), with_codec(|| make("with.zip"))] {
            let archive = Archive::open(&created.output, &ArchiveOptions::default()).unwrap();
            let sums = || {
                let sums = Sums::default();
                assert_eq!(problems_of(&archive, &Arc::default(), Some(sums.clone())), Ok(vec![]));
                let sums = std::mem::take(&mut *lock(&sums));
                sums
            };
            let theirs = only_7_zip(sums);
            assert!(theirs.len() == 253 && theirs == sums() && theirs == with_codec(sums));
            drop(archive);
            both_ways(|_| {
                let progress = Arc::<Progress>::default();
                let (problems, held) = verify_and_hold(&created, None, &progress).unwrap();
                assert_eq!((problems, held.files.len(), progress.fraction()), (vec![], 1, 1.0));
                assert_eq!(progress.files_done.load(Ordering::Relaxed), 253);
                assert!(fs::write(&created.output, "x").is_err());
            });
            // Something else than what went in, although the archive as such is fine.
            let mut other = created.clone();
            let content = other.contents.iter_mut().find(|c| c.path == "in/large.txt").unwrap();
            content.crc = content.crc.map(|crc| crc ^ 1);
            both_ways(|_| assert_eq!(verify_created(&other, None, &Arc::default()).unwrap().len(), 1));
        }
    }

    /// Not a single file is left to 7-Zip if none of them has to be decompressed.
    #[test]
    fn stored_files_are_tested_without_the_codec() {
        let dir = Folder::new("test-stored");
        dir.write("in/large.bin", noise(3_000_000, 5));
        dir.write("in/empty.txt", "");
        dir.write("in/sub/small.txt", "abc");
        let options = CreateOptions { level: Level::Store, ..CreateOptions::new(dir.0.join("x.zip"), Kind::Zip) };
        let created = create(&[dir.0.join("in")], &options, &Arc::default()).unwrap();
        let archive = Archive::open(&created.output, &ArchiveOptions::default()).unwrap();
        let info = &archive.info;
        let passes: Vec<Vec<u32>> = info.items.iter().filter(|i| !i.is_dir).map(|i| vec![i.index]).collect();
        let sums = Sums::default();
        let shared = TestShared {
            progress: Arc::default(),
            names: HashMap::new(),
            problems: Mutex::default(),
            sums: Some(sums.clone()),
            fatal: Mutex::default(),
            whole: false,
            is_single_stream: false,
            is_followed: AtomicBool::new(false),
        };
        let index = ZipIndex::for_job(info, None, |_| true).unwrap();
        assert_eq!(test_quickly(&index, None, &passes, 2, &shared), Ok(HashSet::new()));
        let progress = &shared.progress;
        assert_eq!((progress.done.load(Ordering::Relaxed), progress.files_done.load(Ordering::Relaxed)), (3_000_003, 3));
        let theirs = Sums::default();
        assert_eq!(only_7_zip(|| problems_of(&archive, &Arc::default(), Some(theirs.clone()))), Ok(vec![]));
        assert_eq!(*lock(&sums), *lock(&theirs));
    }

    fn test_together() {
        let dir = Folder::new("test-together");
        let files: Vec<usize> = (0..300).collect();
        util::for_each_parallel(&files, 8, |i| drop(dir.write(&format!("in/{i:03}.bin"), noise(40_000, *i as u64 + 1))));
        for (kind, solid) in [(Kind::Zip, None), (Kind::SevenZip, Some(1 << 20)), (Kind::SevenZip, Some(0))] {
            let options = CreateOptions { level: Level::Store, solid, ..CreateOptions::new(dir.0.join(format!("x.{}", kind.extension())), kind) };
            let created = create(&[dir.0.join("in")], &options, &Arc::default()).unwrap();
            let progress = Arc::<Progress>::default();
            assert_eq!(verify_created(&created, None, &progress), Ok(vec![]));
            assert_eq!((progress.files_done.load(Ordering::Relaxed), progress.fraction()), (300, 1.0), "{kind:?}");

            let mut bytes = fs::read(&created.output).unwrap();
            for at in [1_000_000, 5_000_000, 9_000_000] {
                bytes[at] ^= 1;
            }
            fs::remove_file(&created.output).unwrap();
            let path = dir.write(&format!("bad.{}", kind.extension()), bytes);
            let archive = Archive::open(&path, &ArchiveOptions::default()).unwrap();
            let items: Vec<&Item> = archive.info.items.iter().filter(|i| !i.is_dir).collect();
            for workers in [1, 2, 7] {
                let mut all = test_passes(&archive.info, &items, workers).concat();
                all.sort();
                assert_eq!(all, items.iter().map(|i| i.index).collect::<Vec<_>>());
            }
            if util::cpu_count() >= 8 && kind == Kind::Zip && !util::disk_info(&path).rotational {
                assert!(test_workers(&archive.info, &items) > 1);
            }
            for sums in [None, Some(Sums::default())] {
                let problems = problems_of(&archive, &Arc::default(), sums.clone()).unwrap();
                assert!(problems.len() == 3 && problems.is_sorted_by_key(|p| p.path.clone()), "{kind:?}: {problems:?}");
                assert!(sums.is_none_or(|sums| lock(&sums).len() == 300));
            }
            let stopped = Arc::<Progress>::default();
            stopped.control.cancel();
            assert_eq!(problems_of(&archive, &stopped, None), Err(Error::Cancelled));
        }
    }
}
