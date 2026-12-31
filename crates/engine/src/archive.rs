//! Opening archives, listing their contents and running extraction passes.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::extract::Problem;
use crate::forward::{End, Forward, Measure, Packed, Report};
use crate::identity::Identity;
use crate::lang::tr;
use crate::trf;
use crate::names::{self, VolumeKind, VolumeSet};
use crate::platform;
use crate::sevenzip::*;
use crate::streams::*;
use crate::{codec, util, zipnames};

#[derive(Debug, Clone)]
pub enum Link {
    /// Target text when the format stores it as a property.
    Symbolic(Option<String>),
    /// Path of another item in the same archive.
    Hard(String),
}

#[derive(Debug, Clone)]
pub struct Item {
    /// Index inside 7-Zip's handler.
    pub index: u32,
    /// Path as stored, with `/` separators.
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub packed: Option<u64>,
    /// FILETIME ticks.
    pub modified: Option<u64>,
    pub created: Option<u64>,
    pub accessed: Option<u64>,
    pub attributes: u32,
    pub encrypted: bool,
    pub crc: Option<u32>,
    pub method: Arc<str>,
    /// Solid block; items of one block must be decompressed together.
    pub block: Option<u32>,
    pub link: Option<Link>,
}

impl Item {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// Everything known about an opened archive. Can be shared between threads.
pub struct ArchiveInfo {
    /// First volume.
    pub path: PathBuf,
    /// Every file the archive consists of.
    pub volumes: Vec<PathBuf>,
    /// Which files those were when they were opened. `None` where nobody can tell.
    pub identities: Vec<Option<Identity>>,
    /// 7-Zip's format name, e.g. "zip" or "Rar5"; "tar.gz" style for compressed tars.
    pub format: String,
    pub items: Vec<Item>,
    pub encrypted: bool,
    pub headers_encrypted: bool,
    pub solid: bool,
    /// Code page used for ZIP names that do not say how they are encoded.
    pub code_page: Option<u32>,
    pub packed_size: u64,
    pub missing_volume: Option<String>,
    pub damaged: bool,
    pub comment: String,
    /// Only the names say that the volumes belong together. One of them may be something else, or not be read at all.
    pub volumes_unsure: bool,
    /// Something follows the end of the tar, or that of the compressed file it is in, and it is more than zeros. It can be another tar, but
    /// nobody reads it, so nothing of it is in the list. For a compressed file without a tar, nobody knows before it is decompressed.
    pub has_more: bool,
    /// How far into the file 7-Zip had to look for the archive.
    search_limit: Option<u64>,
    handler: String,
    /// The volumes form one continuous stream (.001, .002, ...).
    joined: bool,
    inner: Option<Arc<Spill>>,
    streamed: Option<Streamed>,
}

/// A tar that is still in the gzip file, see [`OpenOptions::streaming`].
#[derive(Clone, Copy)]
struct Streamed {
    /// How far into the file 7-Zip had to look for the gzip archive.
    limit: Option<u64>,
    /// What the tar was like when it was listed.
    measure: Measure,
    /// The codec had nothing to complain about.
    with_codec: bool,
}

impl ArchiveInfo {
    pub fn file_name(&self) -> String {
        self.path.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    /// Folder name to extract to.
    pub fn base_name(&self) -> String {
        names::base_name(&self.file_name())
    }

    /// 7-Zip's name of the format that holds the items.
    pub fn handler_name(&self) -> &str {
        &self.handler
    }

    /// gz, xz and similar hold a single file without a folder structure of their own.
    pub fn is_single_stream(&self) -> bool {
        self.inner.is_none() && is_stream_format(&self.handler)
    }

    pub fn is_split(&self) -> bool {
        self.volumes.len() > 1
    }

    /// The volumes as they were when they were opened.
    pub fn known_volumes(&self) -> Vec<(PathBuf, Option<Identity>)> {
        self.volumes.iter().cloned().zip(self.identities.iter().copied()).collect()
    }

    /// What was wrong with the archive itself already when it was opened, whether its files are readable or not. Some of
    /// them may not even be in the list then.
    pub fn defects(&self) -> Vec<Problem> {
        let problem = |reason: String| Problem { path: self.file_name(), reason };
        match &self.missing_volume {
            Some(name) => vec![problem(trf!("분할 압축의 다음 파일이 없음: {name}", "The next volume is missing: {name}"))],
            None if self.damaged => vec![problem(tr("압축파일이 잘렸거나 손상되어 목록에 없는 파일이 더 있을 수 있음", "The archive is cut off or damaged, so there may be more files than the list shows").into())],
            None if self.has_more => vec![self.more_behind()],
            None => Vec::new(),
        }
    }

    /// What to say about [`ArchiveInfo::has_more`], or if that only turns out later, see [`crate::extract::Outcome::has_more`].
    pub fn more_behind(&self) -> Problem {
        let reason = tr("압축파일이 끝난 뒤에 다른 데이터가 더 있는데, 목록에 없고 풀 수도 없음", "More data follows after the end of the archive. It is not in the list and cannot be extracted");
        Problem { path: self.file_name(), reason: reason.into() }
    }

    pub fn unpacked_size(&self) -> u64 {
        self.items.iter().filter_map(|i| i.size).fold(0, u64::saturating_add)
    }

    /// The files of this archive only have to be put together to be one, so that a position in it leads somewhere.
    pub(crate) fn is_one_stream(&self) -> bool {
        self.streamed.is_none() && (self.inner.is_some() || self.joined || !self.is_split())
    }

    /// Opens what the items are in, or what that is compressed in, and says which file that is. There is [`Error::Changed`]
    /// if it is not the same one any more.
    pub(crate) fn open_source(&self) -> Result<(Arc<dyn ReadAt>, Option<Identity>)> {
        if let Some(spill) = &self.inner {
            return Ok((spill.clone(), None));
        }
        let paths = if self.joined { self.volumes.as_slice() } else { std::slice::from_ref(&self.path) };
        let files = Files::open(paths)?;
        let now = files.identities();
        for (path, now) in paths.iter().zip(&now) {
            let known = self.volumes.iter().position(|v| v == path).and_then(|at| self.identities[at]);
            if differs(known, *now) {
                return Err(Error::Changed);
            }
        }
        Ok((Arc::new(files), now[0]))
    }

    /// Items can be decompressed independently of each other.
    pub fn random_access(&self) -> bool {
        self.inner.is_some()
            || match self.handler.as_str() {
                // Everything before it has to be decompressed first.
                "tar" => self.streamed.is_none(),
                "zip" | "Iso" | "Udf" => true,
                "Rar" | "Rar5" => !self.solid,
                _ => false,
            }
    }

    /// Reading a single item takes no longer than it has to, because nothing else has to be decompressed before it. Unlike
    /// with [`ArchiveInfo::random_access`], that is also true of 7z archives with a block for every file.
    pub fn is_random_access_read(&self) -> bool {
        let mut blocks = HashSet::new();
        self.random_access() || self.handler == "7z" && !self.solid && self.items.iter().filter_map(|i| i.block).all(|block| blocks.insert(block))
    }

    /// The archive inside of another compression has been unpacked already. [`Archive::reopen`] uses it again, as long as
    /// somebody holds on to this.
    pub fn has_unpacked_inner(&self) -> bool {
        self.inner.is_some()
    }
}

/// Whether these are two files, as far as somebody can tell.
fn differs(known: Option<Identity>, now: Option<Identity>) -> bool {
    known.is_some() && now.is_some() && known != now
}

fn is_stream_format(handler: &str) -> bool {
    matches!(handler.to_ascii_lowercase().as_str(), "gzip" | "bzip2" | "xz" | "zstd" | "z" | "lzma" | "lzma86")
}

#[derive(Clone, Default)]
pub struct OpenOptions {
    pub password: Option<String>,
    /// Overrides the detected ZIP name encoding.
    pub code_page: Option<u32>,
    /// Takes the place of detecting it.
    pub usual_code_page: Option<u32>,
    pub control: Arc<Control>,
    /// Called with (done, total) while a compressed tar is being unpacked for listing.
    pub on_progress: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
    /// The archive is opened to go through it once, and not to look around in it. The tar in a `.tar.gz` is not kept
    /// anywhere then, unless it is a small one. It is decompressed for the list, and again for the files. That is slower as
    /// soon as somebody wants to have single files, but nothing has to be written that is not one of them. Everything else
    /// is opened as always.
    pub streaming: bool,
    /// Never unpack an inner compressed tar while listing (e.g. multi-archive search).
    pub no_unpack: bool,
    /// Optional predicate that must approve every file (first volume and any sibling volumes) before it is opened.
    pub allow_file: Option<FileFilter>,
}

pub struct Archive {
    handler: IInArchive,
    pub info: Arc<ArchiveInfo>,
    pub password: Option<String>,
    /// The password is known to be right, so unreadable data means damage.
    pub(crate) password_proven: bool,
    /// The first file as it is open here. It cannot be written to until this is dropped, but another file can take its
    /// place.
    pub(crate) identity: Option<Identity>,
    /// Where the handler reads from, if that is a tar which is being decompressed.
    stream: Option<Arc<Forward>>,
    /// The files that the archive is in, or what has been unpacked of them already.
    source: Arc<dyn ReadAt>,
}

/// Formats that would "open" ordinary programs or data files without being useful to anyone here.
const IGNORED_FORMATS: [&str; 11] =
    ["PE", "COFF", "TE", "ELF", "MachO", "Mub", "IHex", "Base64", "SWF", "SWFc", "FLV"];

/// How far into a self-extracting .exe to look for the archive.
const SFX_SEARCH_LIMIT: u64 = 8 << 20;

pub(crate) struct Opened {
    pub handler: IInArchive,
    format: String,
    limit: Option<u64>,
    state: Arc<OpenState>,
}

impl Archive {
    pub fn open(path: &Path, options: &OpenOptions) -> Result<Archive> {
        let set = VolumeSet::find(path);
        // The volumes up to the gap may be an archive of their own, and it is not the one that was meant.
        if !set.contains(path) {
            return Err(set.gap().map_or(Error::NotArchive, Error::MissingVolume));
        }
        let joined = set.kind == VolumeKind::Numbered;
        let stream_paths = if joined { set.parts.clone() } else { vec![set.first.clone()] };
        if let Some(allow) = &options.allow_file {
            if set.parts.iter().any(|p| !allow(p)) {
                return Err(Error::Cancelled);
            }
        }
        let files = Files::open(&stream_paths)?;
        let streams = files.identities();
        let identity = streams[0];
        let source: Arc<dyn ReadAt> = Arc::new(files);

        let file_name = set.first.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let inner_name = if joined { file_name.rsplit_once('.').map_or("", |(n, _)| n).to_string() } else { file_name };

        // A self-extracting archive is a program with the archive behind it.
        let may_be_zip = starts_with(&source, b"PK") || starts_with(&source, b"MZ") || inner_name.to_lowercase().ends_with(".zip");
        let directory = if may_be_zip { zipnames::Directory::read(&mut SourceReader::new(source.clone())).ok().flatten() } else { None };
        let ambiguous = directory.as_ref().map(|directory| directory.ambiguous_names()).unwrap_or_default();
        let code_page = if ambiguous.is_empty() {
            options.code_page
        } else {
            Some(options.code_page.or(options.usual_code_page).unwrap_or_else(|| zipnames::detect(&ambiguous)))
        };

        let opened = open_any(&source, &set.first, &inner_name, code_page, options).map_err(|error| {
            // A cut-off set usually means that a part is missing rather than damaged.
            match (&error, set.next_missing()) {
                (Error::Corrupt, Some(name)) if set.is_split() => Error::MissingVolume(name),
                _ => error,
            }
        })?;
        let Listing { mut items, solid, mut error_flags, comment } = read_items(&opened.handler, &opened.format, &inner_name)?;

        // These get deleted together with the archive.
        let volumes = if joined { set.parts.iter().cloned().zip(streams).collect() } else { confirmed_volumes(&opened, &set, identity) };
        let (volumes, identities): (Vec<_>, Vec<_>) = volumes.into_iter().unzip();
        let packed_size = volumes.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum();
        let headers_encrypted = opened.state.password_asked.load(Ordering::Relaxed);
        let mut format = opened.format.clone();
        let mut handler = opened.handler;
        let mut handler_name = opened.format;
        let mut search_limit = opened.limit;
        let (mut inner, mut stream, mut streamed, mut has_more) = (None, None, None, false);

        // A first volume that is complete without the others has nothing to do with them.
        let is_complete = |path: &PathBuf| {
            let first = Files::open(std::slice::from_ref(path)).ok().map(|files| Arc::new(files) as Arc<dyn ReadAt>);
            first.and_then(|first| zipnames::Directory::read(&mut SourceReader::new(first)).ok().flatten()).is_some_and(|d| d.is_exact)
        };
        let mut volumes_unsure = joined
            && set.parts.len() > 1
            && (!fills(&handler, source.size()) || handler_name == "zip" && is_complete(&set.first));

        let wrapped_tar = !options.no_unpack
            && is_stream_format(&handler_name)
            && items.len() == 1
            && (names::is_compressed_tar(&inner_name) || items[0].path.to_lowercase().ends_with(".tar"));
        if wrapped_tar {
            // Other formats take much longer to decompress than a disk needs to write what comes out.
            let unpacked = if options.streaming && !joined && handler_name == "gzip" {
                stream_tar(&source, &set.first, search_limit, options)?
            } else {
                let (spill, packed_end) = unpack_stream(&handler, items[0].index, source.size(), packed_size, options)?;
                Unpacked::kept(spill, packed_end, &source, &set.first, options)?
            };
            // Only now it is clear where the compressed data ends.
            volumes_unsure = joined && !fills(&handler, source.size());
            has_more = unpacked.has_more;
            // A mislabelled file is still useful as the plain decompressed file.
            if let Some((tar, place)) = unpacked.tar {
                match place {
                    Place::Kept(spill) => inner = Some(spill),
                    Place::Streamed(forward, measure) => {
                        streamed = Some(Streamed { limit: search_limit, measure, with_codec: forward.is_with_codec() });
                        stream = Some(forward);
                    }
                }
                let listing = read_items(&tar.handler, &tar.format, &inner_name)?;
                items = listing.items;
                error_flags |= listing.error_flags;
                handler = tar.handler;
                handler_name = tar.format;
                format = format!("tar.{}", short_name(&format));
                search_limit = None;
            }
        } else if handler_name == "tar" {
            has_more = is_followed(&source, &set.first, physical_size(&handler), &options.control)?;
        }

        let missing_volume = match (lock(&opened.state.missing).take(), items.last()) {
            (Some(name), _) if error_flags & error_flags::UNEXPECTED_END != 0 => Some(name),
            (Some(name), Some(_)) if set.is_split() && last_item_is_cut(&handler) => Some(name),
            // The last volume of a ZIP file, which has the list of all files, is there on its own.
            (name, _) if handler_name == "zip" && volumes.len() == 1 && directory.is_some_and(|d| d.disks != (0, 0)) => {
                Some(name.unwrap_or_else(|| format!("{}.z01", names::split_extension(&inner_name).0)))
            }
            _ => None,
        };
        let info = ArchiveInfo {
            path: set.first,
            volumes,
            identities,
            encrypted: headers_encrypted || items.iter().any(|i| i.encrypted),
            headers_encrypted,
            solid,
            code_page: code_page.filter(|_| !ambiguous.is_empty() && handler_name == "zip"),
            packed_size,
            missing_volume,
            damaged: error_flags & (error_flags::HEADERS_ERROR | error_flags::UNEXPECTED_END) != 0,
            comment,
            format,
            volumes_unsure,
            has_more,
            search_limit,
            handler: handler_name,
            joined,
            items,
            inner,
            streamed,
        };
        Ok(Archive { handler, info: Arc::new(info), password: options.password.clone(), password_proven: headers_encrypted, identity, stream, source })
    }

    /// Opens the same archive again without listing it, e.g. for a worker thread. The numbers of its items mean nothing in
    /// any other file, so there is [`Error::Changed`] if it is not the same one any more.
    pub fn reopen(info: &Arc<ArchiveInfo>, password: Option<String>, control: &Arc<Control>) -> Result<Archive> {
        let options = OpenOptions { password: password.clone(), control: control.clone(), ..Default::default() };
        let (source, identity) = info.open_source()?;
        let (mut stream, failure) = (None, Arc::new(Failure::default()));
        let mut inner = source.clone();
        if let Some(Streamed { limit, measure, with_codec }) = info.streamed {
            let packed = Packed { source: source.clone(), path: info.path.clone(), limit, codec: codec::get().filter(|_| with_codec) };
            let forward = Arc::new(Forward::again(packed, measure, control.clone(), failure.clone()));
            stream = Some(forward.clone());
            inner = forward;
        }
        let opened = open_format(&inner, &info.path, &info.handler, info.search_limit, info.code_page, &options);
        // 7-Zip only knows that something could not be read, and not always even that.
        let opened = failure.take().map_or(opened, Err)?;
        if let Some(stream) = &stream {
            // Almost all of it has gone by for that. Now is the time to find out that it is not the same any more. What is behind it is no
            // part of that, but there may be more by now than whoever has seen the list knows about.
            let end = stream.finish()?;
            if has_more(Some(&opened), &end, &source, &info.path, control)? != info.has_more {
                return Err(Error::Changed);
            }
        }
        for (path, now) in opened.state.volumes_in_use() {
            if info.volumes.iter().position(|v| *v == path).is_some_and(|at| differs(info.identities[at], now)) {
                return Err(Error::Changed);
            }
        }
        // Hidden names could only be read with the right password.
        Ok(Archive { handler: opened.handler, info: info.clone(), password, password_proven: info.headers_encrypted, identity, stream, source })
    }

    /// Makes sure that the path still leads to the file that is open here. Without knowing which one it is, nothing can be
    /// said, and that counts as a change.
    pub(crate) fn check_file(&self) -> Result<()> {
        let now = Identity::of(&self.info.path).map_err(|e| Error::io(tr("압축파일을 확인하지", "check the archive"), &self.info.path, &e))?;
        if self.identity == Some(now) { Ok(()) } else { Err(Error::Changed) }
    }

    /// Makes sure that the items in the open file are those of [`Archive::info`], with the same numbers. Not for archives
    /// inside of another compression.
    pub(crate) fn check_items(&self) -> Result<()> {
        let info = &self.info;
        let now = read_items(&self.handler, &info.handler, &info.file_name())?.items;
        let is_same = |a: &Item, b: &Item| {
            (a.index, a.is_dir, a.size, a.packed, a.crc, a.modified, a.encrypted) == (b.index, b.is_dir, b.size, b.packed, b.crc, b.modified, b.encrypted)
                && a.path == b.path
                && a.method == b.method
        };
        if now.len() == info.items.len() && now.iter().zip(&info.items).all(|(a, b)| is_same(a, b)) { Ok(()) } else { Err(Error::Changed) }
    }

    pub(crate) fn handler(&self) -> &IInArchive {
        &self.handler
    }

    /// What 7-Zip says about an item, also if that is nothing.
    pub(crate) fn property(&self, index: u32, id: u32) -> PropVar {
        item_property(&self.handler, index, id)
    }

    /// The list at the end of a ZIP archive as it is written, if it is there and right.
    pub(crate) fn zip_directory(&self) -> Option<zipnames::Directory> {
        zipnames::Directory::read(&mut SourceReader::new(self.source.clone())).ok().flatten().filter(|directory| directory.is_exact)
    }

    /// Runs one extraction pass. `indices` must be sorted. Nothing is read that is not needed for these items. Where an archive has only one
    /// checksum for all of them, it is not looked at, see [`Archive::run_to_end`].
    pub fn run(&self, indices: &[u32], test: bool, sink: Arc<dyn Sink>) -> Result<()> {
        self.run_until(indices, test, sink, false)
    }

    /// The same for whoever has to rely on what comes out, because it is written to the disk or because this is a test. Everything that is
    /// decompressed on the way is read to its end, whatever the items are and however much still follows them.
    pub(crate) fn run_to_end(&self, indices: &[u32], test: bool, sink: Arc<dyn Sink>) -> Result<()> {
        self.run_until(indices, test, sink, true)
    }

    fn run_until(&self, indices: &[u32], test: bool, sink: Arc<dyn Sink>, to_end: bool) -> Result<()> {
        let failure = Arc::new(Failure::default());
        let _lent = self.stream.as_ref().map(|stream| stream.lend(sink.clone(), failure.clone()));
        run(&self.handler, indices, test, sink, self.password.clone(), failure)?;
        match &self.stream {
            Some(stream) if to_end => stream.finish().map(drop),
            _ => Ok(()),
        }
    }

    /// Whether more than zeros follows where the data has ended that has just been decompressed from here with the result `DATA_AFTER_END`.
    /// That is only for formats with a single file, see [`ArchiveInfo::is_single_stream`]. If nobody can tell, something does.
    pub(crate) fn is_followed(&self, control: &Control) -> bool {
        let end = end_of_packed(&self.handler, op_result::DATA_AFTER_END, self.source.size());
        end.and_then(|end| is_followed(&self.source, &self.info.path, Some(end), control)).unwrap_or(true)
    }

    /// Only the end of all data says whether the files that came out before are right. See [`Archive::run_to_end`].
    pub(crate) fn is_streamed(&self) -> bool {
        self.stream.is_some()
    }

    /// Checks a password and keeps it for extracting if it is right.
    pub fn unlock(&mut self, password: &str, control: &Arc<Control>) -> Result<bool> {
        let right = self.check_password(password, control)?;
        if right {
            self.password = Some(password.to_string());
            self.password_proven = true;
        }
        Ok(right)
    }

    /// Tries a password on the encrypted file that is cheapest to decompress. That can still take a while.
    pub fn check_password(&self, password: &str, control: &Arc<Control>) -> Result<bool> {
        let mut block_cost: HashMap<Option<u32>, u64> = HashMap::new();
        let mut best: Option<((bool, u64), u32)> = None;
        for item in self.info.items.iter().filter(|i| !i.is_dir) {
            let size = item.size.or(item.packed).unwrap_or(u64::MAX / 4);
            // Inside a solid block everything before the item has to be decompressed first.
            let cost = if item.block.is_some() {
                let sum = block_cost.entry(item.block).or_default();
                *sum = sum.saturating_add(size);
                *sum
            } else {
                size
            };
            // An empty file says little about the password, but it is better than nothing.
            let rank = (size == 0, cost);
            if item.encrypted && best.is_none_or(|(r, _)| rank < r) {
                best = Some((rank, item.index));
            }
        }
        let Some((_, index)) = best else { return Ok(true) };
        let sink = Arc::new(PasswordProbe { control: control.clone(), failed: AtomicBool::new(false), enough: AtomicBool::new(false) });
        match run(&self.handler, &[index], true, sink.clone(), Some(password.to_string()), Arc::default()) {
            // Stopped early after plenty of data decompressed without complaint.
            Err(Error::Cancelled) if sink.enough.load(Ordering::Relaxed) && !control.is_cancelled() => Ok(true),
            Err(e) => Err(e),
            Ok(()) => Ok(!sink.failed.load(Ordering::Relaxed)),
        }
    }

    /// Decompresses items into memory and hands each one over as soon as it is complete.
    pub fn read_each(
        &self,
        indices: &[u32],
        limit: usize,
        control: Arc<Control>,
        deliver: impl Fn(u32, Option<Vec<u8>>) + Send + Sync + 'static,
    ) -> Result<()> {
        let sink = MemorySink { limit, control, deliver, buffer: Arc::new(Buffer { data: Mutex::default(), limit }) };
        self.run(indices, false, Arc::new(sink))
    }

    /// The first `count` bytes of an item or a few more, or all of it if there are not so many. Nothing after that is
    /// decompressed.
    pub fn read_start(&self, index: u32, count: usize) -> Result<Vec<u8>> {
        let sink = Arc::new(StartSink { start: Arc::new(Start { data: Mutex::default(), count }), is_bad: AtomicBool::new(false) });
        let result = self.run(&[index], false, sink.clone());
        let data = std::mem::take(&mut *lock(&sink.start.data));
        if data.len() >= count {
            return Ok(data);
        }
        result?;
        if sink.is_bad.load(Ordering::Relaxed) { Err(Error::Corrupt) } else { Ok(data) }
    }

    pub fn read(&self, index: u32, limit: usize) -> Result<Vec<u8>> {
        let result = Arc::new(Mutex::new(None));
        let slot = result.clone();
        self.read_each(&[index], limit, Arc::default(), move |_, data| *lock(&slot) = data)?;
        let data = lock(&result).take();
        data.ok_or(Error::Corrupt)
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = unsafe { self.handler.Close() };
    }
}

/// What goes wrong with the source can be put into `failure` as well, because 7-Zip would not say much about it.
pub(crate) fn run(handler: &IInArchive, indices: &[u32], test: bool, sink: Arc<dyn Sink>, password: Option<String>, failure: Arc<Failure>) -> Result<()> {
    debug_assert!(indices.is_sorted());
    let Some(last) = indices.last() else { return Ok(()) };
    // 7-Zip trusts its caller and would read beyond its list of items.
    let mut count = 0;
    let hr = unsafe { handler.GetNumberOfItems(&mut count) };
    if hr != S_OK || *last >= count {
        return Err(Error::Corrupt);
    }
    let callback = IArchiveExtractCallback::from(ExtractCallback::new(sink, password, failure.clone()));
    let hr = unsafe { handler.Extract(indices.as_ptr(), indices.len() as u32, test as i32, callback.as_raw()) };
    match failure.take() {
        Some(error) => Err(error),
        None if hr == S_OK => Ok(()),
        None => Err(Error::from_hresult(hr)),
    }
}

/// Discards data; only the verdict matters.
struct PasswordProbe {
    control: Arc<Control>,
    failed: AtomicBool,
    enough: AtomicBool,
}

impl Sink for PasswordProbe {
    fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
        Ok(None)
    }

    fn end(&self, _: u32, result: i32) -> Result<()> {
        if result != op_result::OK && result != op_result::DATA_AFTER_END {
            self.failed.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn completed(&self, bytes: u64) {
        if bytes > 64 << 20 {
            self.enough.store(true, Ordering::Relaxed);
        }
    }

    fn proceed(&self) -> bool {
        !self.enough.load(Ordering::Relaxed) && self.control.proceed()
    }
}

struct Start {
    data: Mutex<Vec<u8>>,
    count: usize,
}

impl Target for Start {
    fn write(&self, bytes: &[u8]) -> Result<()> {
        let mut data = lock(&self.data);
        data.extend_from_slice(bytes);
        // This is the only way to tell 7-Zip that there is no need for more.
        if data.len() >= self.count { Err(Error::Cancelled) } else { Ok(()) }
    }
}

struct StartSink {
    start: Arc<Start>,
    is_bad: AtomicBool,
}

impl Sink for StartSink {
    fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
        Ok(Some(self.start.clone()))
    }

    fn end(&self, _: u32, result: i32) -> Result<()> {
        self.is_bad.store(result != op_result::OK, Ordering::Relaxed);
        Ok(())
    }

    fn proceed(&self) -> bool {
        true
    }
}

struct Buffer {
    /// `None` once the item outgrew the limit.
    data: Mutex<Option<Vec<u8>>>,
    limit: usize,
}

impl Target for Buffer {
    fn write(&self, bytes: &[u8]) -> Result<()> {
        let mut data = lock(&self.data);
        if let Some(buffer) = data.as_mut() {
            if buffer.len() + bytes.len() > self.limit {
                *data = None;
            } else {
                buffer.extend_from_slice(bytes);
            }
        }
        Ok(())
    }
}

struct MemorySink<F> {
    limit: usize,
    control: Arc<Control>,
    deliver: F,
    buffer: Arc<Buffer>,
}

impl<F: Fn(u32, Option<Vec<u8>>) + Send + Sync> Sink for MemorySink<F> {
    fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
        *lock(&self.buffer.data) = Some(Vec::with_capacity(self.limit.min(64 << 10)));
        Ok(Some(self.buffer.clone()))
    }

    fn end(&self, index: u32, result: i32) -> Result<()> {
        let data = lock(&self.buffer.data).take();
        (self.deliver)(index, data.filter(|_| result == op_result::OK));
        Ok(())
    }

    fn proceed(&self) -> bool {
        self.control.proceed()
    }
}

// ---- opening ----

fn starts_with(source: &Arc<dyn ReadAt>, magic: &[u8]) -> bool {
    let mut head = vec![0; magic.len()];
    source.read_at(&mut head, 0).is_ok_and(|n| n == magic.len()) && head == magic
}

/// Tries every plausible format, best match first.
fn open_any(
    source: &Arc<dyn ReadAt>,
    path: &Path,
    name: &str,
    code_page: Option<u32>,
    options: &OpenOptions,
) -> Result<Opened> {
    let library = Library::get().map_err(Error::Other)?;
    // Enough for the ISO signature at 32 KB.
    let mut head = vec![0; 64 << 10];
    let mut filled = 0;
    while filled < head.len() {
        match source.read_at(&mut head[filled..], filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(Error::io(tr("파일을 읽지", "read the file"), path, &e)),
        }
    }
    head.truncate(filled);

    let extension = names::extension(name);
    let is_program = head.starts_with(b"MZ");
    let mut candidates: Vec<(u8, &Format, Option<u64>)> = Vec::new();
    for format in library.formats.iter().filter(|f| !IGNORED_FORMATS.contains(&f.name.as_str())) {
        let signature = format.signatures.iter().any(|s| head.get(format.signature_offset..).is_some_and(|h| h.starts_with(s)));
        let by_name = format.has_extension(&extension);
        let searchable = format.flags & FLAG_FIND_SIGNATURE != 0;
        if signature {
            candidates.push((if by_name { 0 } else { 1 }, format, Some(0)));
        } else if by_name {
            candidates.push((2, format, if searchable { Some(SFX_SEARCH_LIMIT) } else { Some(0) }));
        } else if is_program && searchable {
            candidates.push((3, format, Some(SFX_SEARCH_LIMIT)));
        }
    }
    candidates.sort_by_key(|(rank, ..)| *rank);

    let mut recognized = false;
    for (rank, format, limit) in candidates {
        recognized |= rank < 2;
        match try_open(library, source, path, format, limit, code_page, options) {
            Ok(opened) => return Ok(opened),
            Err(Error::NotArchive | Error::Corrupt) => {}
            Err(e) => return Err(e),
        }
    }
    Err(if recognized { Error::Corrupt } else { Error::NotArchive })
}

pub(crate) fn open_format(
    source: &Arc<dyn ReadAt>,
    path: &Path,
    name: &str,
    limit: Option<u64>,
    code_page: Option<u32>,
    options: &OpenOptions,
) -> Result<Opened> {
    let library = Library::get().map_err(Error::Other)?;
    let format = library.format(name).ok_or(Error::NotArchive)?;
    try_open(library, source, path, format, Some(limit.unwrap_or(0)), code_page, options)
}

fn try_open(
    library: &Library,
    source: &Arc<dyn ReadAt>,
    path: &Path,
    format: &Format,
    limit: Option<u64>,
    code_page: Option<u32>,
    options: &OpenOptions,
) -> Result<Opened> {
    let handler = library.create_in(format).map_err(Error::from_hresult)?;
    if let Some(page) = code_page {
        if let Ok(settings) = handler.cast::<ISetProperties>() {
            let name = util::wide_str("cp");
            let _ = unsafe { settings.SetProperties(&name.as_ptr(), &PropVar::from_u32(page), 1) };
        }
    }
    // Larger reads would keep Windows from reading ahead by itself, which is slower on hard disks.
    let stream = IInStream::from(InStream::new(source.clone(), 1 << 20));
    let state = Arc::new(OpenState::default());
    let callback = IArchiveOpenCallback::from(OpenCallback::new(
        path,
        source.size(),
        options.password.clone(),
        options.control.clone(),
        state.clone(),
        options.allow_file.clone(),
    ));
    let limit_used = limit;
    let limit = limit.as_ref().map_or(std::ptr::null(), |l| l as *const u64);
    let hr = unsafe { handler.Open(stream.as_raw(), limit, callback.as_raw()) };
    let flags = if hr == S_OK { archive_property(&handler, pid::ERROR_FLAGS).as_u32().unwrap_or(0) } else { 0 };

    let password_asked = state.password_asked.load(Ordering::Relaxed);
    if options.control.is_cancelled() || state.refused.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    if password_asked && (hr != S_OK || flags & error_flags::ENCRYPTED_HEADERS_ERROR != 0) {
        return Err(if options.password.is_some() { Error::WrongPassword } else { Error::PasswordRequired });
    }
    if hr == S_FALSE || flags & error_flags::IS_NOT_ARC != 0 {
        return Err(Error::Corrupt);
    }
    if hr != S_OK {
        return Err(Error::from_hresult(hr));
    }
    Ok(Opened { handler, format: format.name.clone(), limit: limit_used, state })
}

fn physical_size(handler: &IInArchive) -> Option<u64> {
    archive_property(handler, pid::PHYSICAL_SIZE).as_u64()
}

/// Where compressed data ends that has just been decompressed with this result from a file of this size.
pub(crate) fn end_of_packed(handler: &IInArchive, result: i32, size: u64) -> Result<u64> {
    match result {
        op_result::OK => Ok(size),
        // If nobody knows where, all of it could be something else.
        op_result::DATA_AFTER_END => Ok(physical_size(handler).filter(|end| *end < size).unwrap_or(0)),
        _ => Err(Error::Corrupt),
    }
}

/// Whether there is anything but zeros from here on. Many programs fill up their files with those.
fn is_followed(source: &Arc<dyn ReadAt>, path: &Path, end: Option<u64>, control: &Control) -> Result<bool> {
    let mut at = end.unwrap_or(0);
    if at >= source.size() {
        return Ok(false);
    }
    let mut buffer = util::try_vec((source.size() - at).min(1 << 20) as usize).ok_or(Error::OutOfMemory)?;
    loop {
        if !control.proceed() {
            return Err(Error::Cancelled);
        }
        let count = source.read_at(&mut buffer, at).map_err(|e| Error::io(tr("파일을 읽지", "read the file"), path, &e))?;
        if buffer[..count].iter().any(|byte| *byte != 0) {
            return Ok(true);
        }
        if count == 0 {
            return Ok(false);
        }
        at += count as u64;
    }
}

/// See [`ArchiveInfo::has_more`]. This is for a tar that has been decompressed from the source up to its `end`.
fn has_more(tar: Option<&Opened>, end: &End, source: &Arc<dyn ReadAt>, path: &Path, control: &Control) -> Result<bool> {
    let is_behind = tar.is_some_and(|tar| end.zeros_from > physical_size(&tar.handler).unwrap_or(0));
    Ok(is_behind || is_followed(source, path, Some(end.packed_end), control)?)
}

/// Whether the archive takes up everything that it was read from. If the format does not say so, it does not count.
fn fills(handler: &IInArchive, size: u64) -> bool {
    physical_size(handler) == Some(size) && archive_property(handler, pid::OFFSET).as_u64().unwrap_or(0) == 0
}

/// The files that certainly make up an archive of its own kind of volumes. Names inside of an archive can point to
/// anything that happens to be in the same folder, so 7-Zip has to have recognized the file as well.
fn confirmed_volumes(opened: &Opened, set: &VolumeSet, first: Option<Identity>) -> Vec<(PathBuf, Option<Identity>)> {
    let mut volumes = vec![(set.first.clone(), first)];
    if archive_property(&opened.handler, pid::NUM_VOLUMES).as_u32().unwrap_or(1) <= 1 {
        return volumes;
    }
    let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    for (volume, identity) in opened.state.volumes_in_use() {
        if may_be_volume(&opened.format, &set.first, &volume) && !volumes.iter().any(|(v, _)| same(v, &volume)) {
            volumes.push((volume, identity));
        }
    }
    // In the order of the set, where the file to open is not always the first.
    volumes.sort_by_key(|(volume, _)| set.parts.iter().position(|p| same(p, volume)).unwrap_or(usize::MAX));
    volumes
}

/// Some formats take a file for a volume without looking at it.
fn may_be_volume(format: &str, first: &Path, volume: &Path) -> bool {
    let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let (first, volume) = (name(first), name(volume));
    match format.to_ascii_lowercase().as_str() {
        // Next to "disk.vmdk", "disk-s001.vmdk" and "disk-flat.vmdk" hold its contents.
        "vmdk" => {
            let rest = volume.strip_prefix(names::split_extension(&first).0);
            rest.is_some_and(|rest| rest.starts_with('-') && rest.ends_with(".vmdk"))
        }
        // The disk that this one is based on. Others can be based on it as well.
        "vhd" | "vhdx" => false,
        // When "a.z01" is missing, any "a.exe" takes its place.
        "zip" => !volume.ends_with(".exe"),
        _ => true,
    }
}

fn archive_property(handler: &IInArchive, id: u32) -> PropVar {
    let mut value = PropVar::default();
    let _ = unsafe { handler.GetArchiveProperty(id, &mut value) };
    value
}

fn item_property(handler: &IInArchive, index: u32, id: u32) -> PropVar {
    let mut value = PropVar::default();
    let _ = unsafe { handler.GetProperty(index, id, &mut value) };
    value
}

fn last_item_is_cut(handler: &IInArchive) -> bool {
    let mut count = 0;
    unsafe { handler.GetNumberOfItems(&mut count) }.is_ok()
        && count > 0
        && item_property(handler, count - 1, pid::SPLIT_AFTER).as_bool()
}

struct Listing {
    items: Vec<Item>,
    solid: bool,
    error_flags: u32,
    comment: String,
}

fn read_items(handler: &IInArchive, format: &str, archive_name: &str) -> Result<Listing> {
    let mut count = 0;
    let hr = unsafe { handler.GetNumberOfItems(&mut count) };
    if hr != S_OK {
        return Err(Error::from_hresult(hr));
    }
    let mut methods: HashMap<String, Arc<str>> = HashMap::new();
    let mut items = Vec::with_capacity(count as usize);
    for index in 0..count {
        let get = |id| item_property(handler, index, id);
        if get(pid::IS_ALT_STREAM).as_bool() || get(pid::IS_AUX).as_bool() || get(pid::IS_ANTI).as_bool() {
            continue;
        }
        let attributes = get(pid::ATTRIB).as_u32().unwrap_or(0);
        let mut path = get(pid::PATH).as_string().unwrap_or_default().replace('\\', "/");
        path.truncate(path.trim_end_matches('/').len());
        if path.is_empty() {
            path = default_item_name(format, archive_name);
        }
        let method = get(pid::METHOD).as_string().unwrap_or_default();
        let method = methods.entry(method).or_insert_with_key(|m| Arc::from(m.as_str())).clone();
        items.push(Item {
            index,
            path,
            is_dir: get(pid::IS_DIR).as_bool(),
            size: get(pid::SIZE).as_u64(),
            packed: get(pid::PACK_SIZE).as_u64(),
            modified: get(pid::MTIME).as_filetime(),
            created: get(pid::CTIME).as_filetime(),
            accessed: get(pid::ATIME).as_filetime(),
            attributes,
            encrypted: get(pid::ENCRYPTED).as_bool(),
            crc: get(pid::CRC).as_u32(),
            method,
            block: get(pid::BLOCK).as_u32(),
            link: read_link(&get, attributes),
        });
    }
    Ok(Listing {
        items,
        solid: archive_property(handler, pid::SOLID).as_bool(),
        error_flags: archive_property(handler, pid::ERROR_FLAGS).as_u32().unwrap_or(0),
        comment: archive_property(handler, pid::COMMENT).as_string().unwrap_or_default(),
    })
}

fn read_link(get: &dyn Fn(u32) -> PropVar, attributes: u32) -> Option<Link> {
    if let Some(target) = get(pid::HARD_LINK).as_string().filter(|t| !t.is_empty()) {
        return Some(Link::Hard(target.replace('\\', "/")));
    }
    if let Some(target) = get(pid::SYM_LINK).as_string().filter(|t| !t.is_empty()) {
        return Some(Link::Symbolic(Some(target.replace('\\', "/"))));
    }
    const UNIX_EXTENSION: u32 = 0x8000;
    const REPARSE_POINT: u32 = 0x400;
    const S_IFLNK: u32 = 0o120000;
    if attributes & (UNIX_EXTENSION | REPARSE_POINT) == REPARSE_POINT {
        return Some(Link::Symbolic(None));
    }
    let mode = if attributes & UNIX_EXTENSION != 0 { attributes >> 16 } else { get(pid::POSIX_ATTRIB).as_u32().unwrap_or(0) };
    (mode & 0o170000 == S_IFLNK).then_some(Link::Symbolic(None))
}

/// gz and similar may not record the original name: "a.txt.gz" -> "a.txt", "b.tgz" -> "b.tar".
fn default_item_name(format: &str, archive_name: &str) -> String {
    let (stem, ext) = names::split_extension(archive_name);
    let ext = ext.trim_start_matches('.');
    let added = Library::get()
        .ok()
        .and_then(|l| l.format(format))
        .and_then(|f| f.extensions.iter().find(|(e, _)| e.eq_ignore_ascii_case(ext)))
        .map(|(_, add)| add.as_str());
    match added {
        Some(add) => format!("{stem}{add}"),
        None => archive_name.to_string() + "~",
    }
}

fn short_name(format: &str) -> &str {
    match format {
        "gzip" => "gz",
        "bzip2" => "bz2",
        "zstd" => "zst",
        other => other,
    }
}

// ---- compressed tar ----

/// Up to this size the inner tar stays in memory: a quarter of what is free, but nothing of what Windows needs.
fn spill_limit() -> usize {
    util::memory_room((util::memory().1 / 4).min(2 << 30)).max(64 << 20) as usize
}

/// Space that the temporary file leaves free. Windows needs some on the same disk.
const SPILL_RESERVE: u64 = 1 << 30;
/// The size is not known beforehand, so the free space is looked at again after this much.
const SPILL_STEP: u64 = 256 << 20;

struct SpillWriter {
    limit: usize,
    reserve: u64,
    memory: Mutex<Pieces>,
    disk: Mutex<Option<SpillFile>>,
}

struct SpillFile {
    file: File,
    size: u64,
    /// There was enough space for this size.
    checked: u64,
}

impl SpillWriter {
    fn new(limit: usize, reserve: u64) -> SpillWriter {
        SpillWriter { limit, reserve, memory: Mutex::default(), disk: Mutex::default() }
    }

    fn finish(&self) -> Spill {
        match lock(&self.disk).take() {
            Some(disk) => Spill::Disk(disk.file, disk.size),
            None => Spill::Memory(std::mem::take(&mut *lock(&self.memory))),
        }
    }
}

fn check_room(folder: &Path, needed: u64) -> Result<()> {
    match util::free_space(folder).filter(|free| *free < needed) {
        Some(free) => {
            let free = util::format_size(free);
            Err(Error::Other(trf!("먼저 임시 폴더에 풀어야 하는 압축파일인데, 디스크 공간이 부족합니다. ({free} 남음)", "This archive has to be extracted to a temporary folder first, but there is not enough disk space. ({free} free)")))
        }
        None => Ok(()),
    }
}

impl Target for SpillWriter {
    fn write(&self, data: &[u8]) -> Result<()> {
        let temp = util::temp_dir();
        let fail = |e: io::Error| Error::io(tr("임시 파일을 쓰지", "write a temporary file"), &temp, &e);
        let mut disk = lock(&self.disk);
        if disk.is_none() {
            let mut memory = lock(&self.memory);
            // The disk also has to do when Windows has no more memory to give.
            if memory.size() + data.len() <= self.limit && memory.add(data) {
                return Ok(());
            }
            // All of that is written at once.
            check_room(&temp, self.reserve.saturating_add((memory.size() + data.len()) as u64))?;
            let path = temp.join(format!("DobongZip-{}.tar", util::unique_id()));
            std::fs::create_dir_all(&temp).map_err(fail)?;
            let mut file = platform::file::create_temporary(&path).map_err(fail)?;
            memory.write_to(&mut file).map_err(fail)?;
            *disk = Some(SpillFile { file, size: memory.size() as u64, checked: 0 });
            *memory = Pieces::default();
        }
        let disk = disk.as_mut().unwrap();
        let size = disk.size + data.len() as u64;
        if size > disk.checked {
            check_room(&temp, self.reserve.saturating_add(data.len() as u64))?;
            disk.checked = size + SPILL_STEP;
        }
        disk.file.write_all(data).map_err(fail)?;
        disk.size = size;
        Ok(())
    }
}

struct SpillSink {
    writer: Arc<SpillWriter>,
    options: OpenOptions,
    packed_size: u64,
    result: AtomicU64,
}

impl Sink for SpillSink {
    fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
        Ok(Some(self.writer.clone()))
    }

    fn end(&self, _: u32, result: i32) -> Result<()> {
        self.result.store(result as u64, Ordering::Relaxed);
        Ok(())
    }

    fn completed(&self, bytes: u64) {
        if let Some(report) = &self.options.on_progress {
            report(bytes.min(self.packed_size), self.packed_size);
        }
    }

    fn proceed(&self) -> bool {
        self.options.control.proceed()
    }
}

/// Also returns where the compressed data ends in its file, which has this size.
fn unpack_stream(handler: &IInArchive, index: u32, size: u64, packed_size: u64, options: &OpenOptions) -> Result<(Spill, u64)> {
    let writer = Arc::new(SpillWriter::new(spill_limit(), SPILL_RESERVE));
    let sink = Arc::new(SpillSink {
        writer: writer.clone(),
        options: options.clone(),
        packed_size,
        result: AtomicU64::new(op_result::DATA_ERROR as u64),
    });
    run(handler, &[index], false, sink.clone(), options.password.clone(), Arc::default())?;
    let packed_end = end_of_packed(handler, sink.result.load(Ordering::Relaxed) as i32, size)?;
    Ok((writer.finish(), packed_end))
}

/// A tar up to this size stays in memory also when it is only gone through once. Reading it again would cost more than that.
const SMALL_TAR: usize = 4 << 20;

/// Where a tar is read from.
enum Place {
    Kept(Arc<Spill>),
    /// It is not kept anywhere.
    Streamed(Arc<Forward>, Measure),
}

/// What came out of a compressed file.
struct Unpacked {
    /// `None` if it is something else.
    tar: Option<(Opened, Place)>,
    /// See [`ArchiveInfo::has_more`].
    has_more: bool,
}

impl Unpacked {
    /// Looks into something that has come out of the source, where the compressed data ends at `packed_end`.
    fn kept(spill: Spill, packed_end: u64, source: &Arc<dyn ReadAt>, path: &Path, options: &OpenOptions) -> Result<Unpacked> {
        let mut has_more = is_followed(source, path, Some(packed_end), &options.control)?;
        let spill = Arc::new(spill);
        let source: Arc<dyn ReadAt> = spill.clone();
        let tar = open_tar(&source, path, options, &Failure::default())?;
        if let Some(tar) = &tar {
            has_more |= is_followed(&source, path, physical_size(&tar.handler), &options.control)?;
        }
        Ok(Unpacked { tar: tar.map(|tar| (tar, Place::Kept(spill))), has_more })
    }
}

/// `None` if it is no tar. The source puts what goes wrong into `failure`.
pub(crate) fn open_tar(source: &Arc<dyn ReadAt>, path: &Path, options: &OpenOptions, failure: &Failure) -> Result<Option<Opened>> {
    let tar = open_format(source, path, "tar", None, options.code_page, options);
    match failure.take().map_or(tar, Err) {
        Ok(tar) => Ok(Some(tar)),
        Err(Error::Corrupt | Error::NotArchive) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Lists the tar in a gzip file while that is decompressed for the first time.
fn stream_tar(source: &Arc<dyn ReadAt>, path: &Path, limit: Option<u64>, options: &OpenOptions) -> Result<Unpacked> {
    // Whoever has to begin again does not take back what is done.
    let most = AtomicU64::new(0);
    let on_progress = options.on_progress.clone();
    let report: Option<Report> = on_progress.map(|report| Arc::new(move |done, total| report(most.fetch_max(done, Ordering::Relaxed).max(done), total)) as Report);
    let list = |codec| {
        let packed = Packed { source: source.clone(), path: path.to_path_buf(), limit, codec };
        let failure = Arc::new(Failure::default());
        let forward = Arc::new(Forward::new(packed, SMALL_TAR, options.control.clone(), failure.clone(), report.clone()));
        let inner: Arc<dyn ReadAt> = forward.clone();
        let tar = open_tar(&inner, path, options, &failure)?;
        // If something is wrong with the compressed data, it is not because of the tar.
        let end = forward.finish()?;
        if let Some(pieces) = end.kept {
            return Unpacked::kept(Spill::Memory(pieces), end.packed_end, source, path, options);
        }
        let has_more = has_more(tar.as_ref(), &end, source, path, &options.control)?;
        Ok(Unpacked { tar: tar.map(|tar| (tar, Place::Streamed(forward, end.measure))), has_more })
    };
    match codec::get() {
        // 7-Zip has the last word on whatever is unusual.
        Some(codec) => match list(Some(codec)) {
            Err(Error::Corrupt) => list(None),
            result => result,
        },
        None => list(None),
    }
}

/// `Read + Seek` view of a source.
pub(crate) struct SourceReader {
    source: Arc<dyn ReadAt>,
    position: u64,
}

impl SourceReader {
    pub(crate) fn new(source: Arc<dyn ReadAt>) -> Self {
        SourceReader { source, position: 0 }
    }
}

impl Read for SourceReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.source.read_at(buffer, self.position)?;
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for SourceReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let position = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.source.size().checked_add_signed(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

#[cfg(test)]
impl Archive {
    pub(crate) fn stream(&self) -> Option<&Arc<Forward>> {
        self.stream.as_ref()
    }
}

#[cfg(test)]
impl ArchiveInfo {
    /// An archive with files of these sizes that does not exist.
    pub(crate) fn pretend(handler: &str, sizes: &[u64]) -> ArchiveInfo {
        let item = |(index, size): (usize, &u64)| Item {
            index: index as u32,
            path: format!("{index}.bin"),
            is_dir: false,
            size: Some(*size),
            packed: None,
            modified: None,
            created: None,
            accessed: None,
            attributes: 0,
            encrypted: false,
            crc: None,
            method: "".into(),
            block: None,
            link: None,
        };
        ArchiveInfo {
            path: "a.zip".into(),
            volumes: Vec::new(),
            identities: Vec::new(),
            format: handler.into(),
            items: sizes.iter().enumerate().map(item).collect(),
            encrypted: false,
            headers_encrypted: false,
            solid: false,
            code_page: None,
            packed_size: 0,
            missing_volume: None,
            damaged: false,
            comment: String::new(),
            volumes_unsure: false,
            has_more: false,
            search_limit: None,
            handler: handler.into(),
            joined: false,
            inner: None,
            streamed: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plausible_files_are_volumes() {
        for (format, first, volume, expected) in [
            ("Cab", "data1.cab", "data2.cab", true),
            ("Rar5", "a.part1.rar", "a.part2.rar", true),
            ("zip", "a.zip", "a.z01", true),
            ("zip", "a.zip", "a.EXE", false),
            ("VMDK", "Disk.vmdk", "disk-s001.vmdk", true),
            ("VMDK", "disk.vmdk", "disk2.vmdk", false),
            ("VMDK", "disk.vmdk", "report.docx", false),
            ("VHD", "child.vhd", "parent.vhd", false),
        ] {
            assert_eq!(may_be_volume(format, Path::new(first), Path::new(volume)), expected, "{first}: {volume}");
        }
    }

    #[test]
    fn spilling_leaves_room_on_the_disk() {
        let fill = |reserve| {
            let writer = SpillWriter::new(1000, reserve);
            writer.write(&[1; 700])?;
            assert!(lock(&writer.disk).is_none());
            writer.write(&[2; 700])?;
            assert!(lock(&writer.disk).is_some());
            writer.write(&[3; 700])?;
            Ok(writer.finish())
        };
        let spill: Spill = fill(0).unwrap();
        let mut start = [0; 1401];
        assert_eq!((spill.size(), spill.read_at(&mut start, 0).unwrap()), (2100, 1401));
        assert_eq!((start[0], start[699], start[700], start[1399], start[1400]), (1, 1, 2, 2, 3));
        assert!(matches!(fill(u64::MAX), Err(Error::Other(m)) if m.contains("공간이 부족")));

        // It has to fit before the first byte is written.
        let writer = SpillWriter::new(1000, u64::MAX);
        writer.write(&[1; 700]).unwrap();
        assert!(writer.write(&[2; 700]).is_err() && lock(&writer.disk).is_none() && lock(&writer.memory).size() == 700);
        assert!((64 << 20..=2 << 30).contains(&spill_limit()));
    }

    /// What 7-Zip says about its own archives.
    #[test]
    fn blocks_of_real_archives_are_told_apart() {
        use crate::create::{create, CreateOptions, Kind};
        let dir = std::env::temp_dir().join(format!("dz-blocks-{}", util::unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("{i}.txt"))).collect();
        files.iter().enumerate().for_each(|(i, file)| std::fs::write(file, i.to_string().repeat(i * 5000)).unwrap());
        for (solid, expected) in [(0, true), (u64::MAX, false)] {
            let output = dir.join(format!("{expected}.7z"));
            create(&files, &CreateOptions { solid: Some(solid), ..CreateOptions::new(output.clone(), Kind::SevenZip) }, &Arc::default()).unwrap();
            let archive = Archive::open(&output, &OpenOptions::default()).unwrap();
            assert_eq!((archive.info.is_random_access_read(), archive.info.random_access()), (expected, false));
            let last = archive.info.items.iter().find(|i| i.path == "2.txt").unwrap().index;
            assert_eq!(archive.read(last, 1 << 20).unwrap(), "2".repeat(10_000).as_bytes());
        }
        util::remove_tree(&dir).unwrap();
    }
    #[test]
    fn single_files_can_be_read_if_each_has_its_own_block() {
        let info = |handler, solid, blocks: [Option<u32>; 3]| {
            let mut info = ArchiveInfo::pretend(handler, &[1, 2, 0]);
            info.solid = solid;
            info.items.iter_mut().zip(blocks).for_each(|(item, block)| item.block = block);
            info
        };
        let own = [Some(0), Some(1), None];
        for (handler, solid, blocks, expected) in [
            ("7z", false, own, true),
            ("7z", true, own, false),
            ("7z", false, [Some(0), Some(0), None], false),
            ("Cab", false, own, false),
            ("zip", false, [None; 3], true),
            ("Rar5", true, [None; 3], false),
        ] {
            let info = info(handler, solid, blocks);
            assert_eq!(info.is_random_access_read(), expected, "{handler} {solid} {blocks:?}");
            assert!(!info.has_unpacked_inner() && (info.random_access() == (handler == "zip")));
        }
    }
}
