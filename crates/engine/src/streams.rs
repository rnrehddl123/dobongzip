//! Streams and callbacks that 7-Zip reads from and reports to.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};

pub use dz_common::sync::lock;

use crate::error::{Error, Result};
use crate::identity::Identity;
use crate::lang::tr;
use crate::platform::file;
use crate::sevenzip::*;

/// Pause and cancel switch shared by every worker of a job.
#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    state: Mutex<ControlState>,
    resumed: Condvar,
}

#[derive(Default)]
struct ControlState {
    paused: bool,
    /// See [`Control::seal`].
    sealed: bool,
    /// Somebody cancelled in the meantime.
    is_late: bool,
}

/// Until this is dropped, cancelling has to wait.
pub struct Sealed<'a>(&'a Control);

impl Drop for Sealed<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.sealed = false;
        if std::mem::take(&mut state.is_late) {
            self.0.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

impl Control {
    pub fn cancel(&self) {
        let mut state = lock(&self.state);
        state.paused = false;
        if state.sealed {
            state.is_late = true;
        } else {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        drop(state);
        self.resumed.notify_all();
    }

    /// For a step that cannot be taken back, such as deleting. Either the job is cancelled already, and then there is
    /// nothing, or cancelling only counts for what comes after that step.
    pub fn seal(&self) -> Option<Sealed<'_>> {
        let mut state = lock(&self.state);
        if self.is_cancelled() {
            return None;
        }
        state.sealed = true;
        Some(Sealed(self))
    }

    /// Also true if cancelling still has to wait for the current step.
    pub fn is_cancel_wanted(&self) -> bool {
        self.is_cancelled() || lock(&self.state).is_late
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        lock(&self.state).paused = paused;
        self.resumed.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        lock(&self.state).paused
    }

    /// Blocks while paused. Returns false once the job is cancelled.
    pub fn proceed(&self) -> bool {
        let mut state = lock(&self.state);
        while state.paused && !self.is_cancelled() {
            state = self.resumed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        !self.is_cancelled()
    }
}

/// Random access to the bytes of an archive.
pub trait ReadAt: Send + Sync {
    fn size(&self) -> u64;
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize>;
    /// Whatever was read while this was another number must not be used any more. Everything has to be read again then.
    fn round(&self) -> u64 {
        0
    }
}

/// One or more files read as a single stream (name.zip.001, name.zip.002, ...).
pub struct Files {
    parts: Vec<(File, u64)>,
    size: u64,
}

/// Opens for reading and refuses files another program is still writing to.
pub fn open_shared(path: &Path) -> io::Result<File> {
    file::open(path, file::FILE_SHARE_READ | file::FILE_SHARE_DELETE)
}

impl Files {
    pub fn open(paths: &[PathBuf]) -> Result<Files> {
        let mut parts = Vec::with_capacity(paths.len());
        let mut size = 0;
        for path in paths {
            let file = open_shared(path).map_err(|e| Error::io(tr("파일을 열지", "open the file"), path, &e))?;
            let length = file.metadata().map_err(|e| Error::io(tr("파일을 읽지", "read the file"), path, &e))?.len();
            parts.push((file, size));
            size += length;
        }
        Ok(Files { parts, size })
    }

    /// Which files these are. `None` where nobody can tell.
    pub fn identities(&self) -> Vec<Option<Identity>> {
        self.parts.iter().map(|(file, _)| Identity::of_file(file).ok()).collect()
    }

    /// One after the other, still open.
    pub(crate) fn files(&self) -> impl Iterator<Item = &File> {
        self.parts.iter().map(|(file, _)| file)
    }

    pub fn from_file(file: File) -> io::Result<Files> {
        let size = file.metadata()?.len();
        Ok(Files { parts: vec![(file, 0)], size })
    }
}

impl ReadAt for Files {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        let index = self.parts.partition_point(|(_, start)| *start <= offset) - 1;
        let (file, start) = &self.parts[index];
        let end = self.parts.get(index + 1).map_or(self.size, |(_, next)| *next);
        let room = buffer.len().min((end - offset) as usize);
        file::read_at(file, &mut buffer[..room], offset - start)
    }
}

/// Memory is taken in pieces of this size. However much follows, nothing that is there already has to be moved.
const PIECE: usize = 1 << 20;

/// Data that grows without anybody knowing how large it gets.
#[derive(Default)]
pub struct Pieces {
    /// Every piece but the last one is full.
    pieces: Vec<Vec<u8>>,
    size: usize,
}

impl Pieces {
    pub fn size(&self) -> usize {
        self.size
    }

    /// False if Windows has no more memory to give. Then nothing has been added.
    pub fn add(&mut self, mut data: &[u8]) -> bool {
        let missing = (self.size + data.len()).div_ceil(PIECE) - self.pieces.len();
        let mut fresh = Vec::new();
        if self.pieces.try_reserve(missing).is_err() || fresh.try_reserve_exact(missing).is_err() {
            return false;
        }
        for _ in 0..missing {
            let mut piece = Vec::new();
            if piece.try_reserve_exact(PIECE).is_err() {
                return false;
            }
            fresh.push(piece);
        }
        let mut at = self.size / PIECE;
        self.pieces.append(&mut fresh);
        self.size += data.len();
        while !data.is_empty() {
            let piece = &mut self.pieces[at];
            let (now, later) = data.split_at(data.len().min(PIECE - piece.len()));
            piece.extend_from_slice(now);
            data = later;
            at += 1;
        }
        true
    }

    pub fn write_to(&self, file: &mut impl io::Write) -> io::Result<()> {
        self.pieces.iter().try_for_each(|piece| file.write_all(piece))
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> usize {
        let mut done = 0;
        while done < buffer.len() {
            let Some(at) = offset.checked_add(done as u64).filter(|at| *at < self.size as u64) else { break };
            let piece = &self.pieces[at as usize / PIECE][at as usize % PIECE..];
            let count = piece.len().min(buffer.len() - done);
            buffer[done..done + count].copy_from_slice(&piece[..count]);
            done += count;
        }
        done
    }
}

/// Decompressed inner archive (the .tar of a .tar.gz) kept in memory or in a temporary file.
pub enum Spill {
    Memory(Pieces),
    /// Deleted by the system when the last handle closes.
    Disk(File, u64),
}

impl ReadAt for Spill {
    fn size(&self) -> u64 {
        match self {
            Spill::Memory(data) => data.size() as u64,
            Spill::Disk(_, size) => *size,
        }
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        match self {
            Spill::Memory(data) => Ok(data.read_at(buffer, offset)),
            Spill::Disk(file, _) => file::read_at(file, buffer, offset),
        }
    }
}

const MIN_AHEAD: usize = 64 << 10;

struct Cursor {
    position: u64,
    buffer: Vec<u8>,
    /// While the buffer is empty: where the last read ended.
    buffer_start: u64,
    /// Grows while access stays sequential, so header parsing does not read megabytes per seek.
    ahead: usize,
    /// When the buffer was filled, see [`ReadAt::round`].
    round: u64,
}

/// Input stream with adaptive read-ahead.
#[implement(IInStream, IStreamGetSize)]
pub struct InStream {
    source: Arc<dyn ReadAt>,
    max_ahead: usize,
    cursor: Mutex<Cursor>,
}

impl InStream {
    pub fn new(source: Arc<dyn ReadAt>, max_ahead: usize) -> InStream {
        // Nothing begins where this ends, so the first read does not count as sequential.
        let cursor = Cursor { position: 0, buffer: Vec::new(), buffer_start: u64::MAX, ahead: MIN_AHEAD, round: source.round() };
        InStream { source, max_ahead: max_ahead.max(MIN_AHEAD), cursor: Mutex::new(cursor) }
    }

    fn read(&self, out: &mut [u8]) -> io::Result<usize> {
        let mut cursor = lock(&self.cursor);
        let cursor = &mut *cursor;
        if out.is_empty() || cursor.position >= self.source.size() {
            return Ok(0);
        }
        let round = self.source.round();
        if cursor.round != round {
            cursor.round = round;
            cursor.buffer.clear();
            cursor.buffer_start = u64::MAX;
        }
        let buffer_end = cursor.buffer_start + cursor.buffer.len() as u64;
        if !(cursor.buffer_start..buffer_end).contains(&cursor.position) {
            cursor.ahead = if cursor.position == buffer_end { (cursor.ahead * 4).min(self.max_ahead) } else { MIN_AHEAD };
            if out.len() >= cursor.ahead {
                // Big enough on its own. Remember the end so the next read still counts as sequential.
                let n = self.source.read_at(out, cursor.position)?;
                cursor.position += n as u64;
                cursor.buffer.clear();
                cursor.buffer_start = cursor.position;
                return Ok(n);
            }
            let want = cursor.ahead.min((self.source.size() - cursor.position) as usize);
            cursor.buffer.resize(want, 0);
            let mut filled = 0;
            while filled < want {
                match self.source.read_at(&mut cursor.buffer[filled..], cursor.position + filled as u64) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if filled == 0 => {
                        cursor.buffer.clear();
                        return Err(e);
                    }
                    Err(_) => break,
                }
            }
            cursor.buffer.truncate(filled);
            cursor.buffer_start = cursor.position;
        }
        let at = (cursor.position - cursor.buffer_start) as usize;
        let n = out.len().min(cursor.buffer.len() - at);
        out[..n].copy_from_slice(&cursor.buffer[at..at + n]);
        cursor.position += n as u64;
        Ok(n)
    }
}

pub fn hresult_from_io(error: &io::Error) -> HRESULT {
    match error.raw_os_error() {
        Some(code) if code > 0 => HRESULT((0x8007_0000 | (code as u32 & 0xFFFF)) as i32),
        _ => E_FAIL,
    }
}

/// Keeps a panic from passing through 7-Zip, for callbacks that cannot tell the job about it.
fn shield(work: impl FnOnce() -> HRESULT) -> HRESULT {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or(E_FAIL)
}

impl ISequentialInStream_Impl for InStream_Impl {
    unsafe fn Read(&self, data: *mut c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if size == 0 {
            return S_OK;
        }
        if data.is_null() {
            return E_POINTER;
        }
        shield(|| match self.read(std::slice::from_raw_parts_mut(data as *mut u8, size as usize)) {
            Ok(n) => {
                if !processed.is_null() {
                    *processed = n as u32;
                }
                S_OK
            }
            Err(e) => hresult_from_io(&e),
        })
    }
}

impl IInStream_Impl for InStream_Impl {
    unsafe fn Seek(&self, offset: i64, origin: u32, new_pos: *mut u64) -> HRESULT {
        shield(|| {
            let mut cursor = lock(&self.cursor);
            let base = match origin {
                0 => 0,
                1 => cursor.position as i64,
                2 => self.source.size() as i64,
                _ => return E_INVALIDARG,
            };
            let Some(position) = base.checked_add(offset).filter(|p| *p >= 0) else {
                return HRESULT(0x8007_0083_u32 as i32); // ERROR_NEGATIVE_SEEK
            };
            cursor.position = position as u64;
            if !new_pos.is_null() {
                *new_pos = position as u64;
            }
            S_OK
        })
    }
}

impl IStreamGetSize_Impl for InStream_Impl {
    unsafe fn GetSize(&self, size: *mut u64) -> HRESULT {
        if size.is_null() {
            return E_POINTER;
        }
        shield(|| {
            *size = self.source.size();
            S_OK
        })
    }
}

/// Destination of one extracted file.
pub trait Target: Send + Sync {
    fn write(&self, data: &[u8]) -> Result<()>;
}

/// Receives extracted items. 7-Zip calls `begin`, writes the data, then calls `end`.
pub trait Sink: Send + Sync {
    /// `None` skips the item's data.
    fn begin(&self, index: u32) -> Result<Option<Arc<dyn Target>>>;
    /// `result` is one of [`op_result`].
    fn end(&self, index: u32, result: i32) -> Result<()>;
    fn total(&self, _bytes: u64) {}
    fn completed(&self, _bytes: u64) {}
    /// False stops the extraction.
    fn proceed(&self) -> bool;
}

/// First error raised by our side of a callback; 7-Zip only reports a bare HRESULT back.
#[derive(Default)]
pub struct Failure(Mutex<Option<Error>>);

impl Failure {
    pub fn raise(&self, error: Error) -> HRESULT {
        lock(&self.0).get_or_insert(error);
        E_ABORT
    }

    pub fn take(&self) -> Option<Error> {
        lock(&self.0).take()
    }

    /// Runs our part of a callback. A panic cannot pass through 7-Zip and would end the whole program, so it becomes
    /// an error of this job.
    pub(crate) fn guard(&self, work: impl FnOnce() -> Result<()>) -> HRESULT {
        self.guard_code(|| work().map_or_else(|e| self.raise(e), |_| S_OK))
    }

    /// The same for callbacks with more to say than whether it went well.
    pub(crate) fn guard_code(&self, work: impl FnOnce() -> HRESULT) -> HRESULT {
        catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| self.raise(Error::Other(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into())))
    }
}

#[implement(ISequentialOutStream)]
struct OutStream {
    target: Arc<dyn Target>,
    sink: Arc<dyn Sink>,
    failure: Arc<Failure>,
}

impl ISequentialOutStream_Impl for OutStream_Impl {
    unsafe fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if size > 0 && data.is_null() {
            return E_POINTER;
        }
        let result = self.failure.guard(|| {
            if !self.sink.proceed() {
                return Err(Error::Cancelled);
            }
            if size == 0 {
                return Ok(());
            }
            self.target.write(std::slice::from_raw_parts(data as *const u8, size as usize))
        });
        if result == S_OK && !processed.is_null() {
            *processed = size;
        }
        result
    }
}

struct Current {
    index: u32,
    ask_mode: i32,
}

#[implement(IArchiveExtractCallback, ICryptoGetTextPassword, IArchiveRequestMemoryUseCallback)]
pub struct ExtractCallback {
    sink: Arc<dyn Sink>,
    password: Option<String>,
    failure: Arc<Failure>,
    current: Mutex<Current>,
}

impl ExtractCallback {
    pub fn new(sink: Arc<dyn Sink>, password: Option<String>, failure: Arc<Failure>) -> Self {
        ExtractCallback { sink, password, failure, current: Mutex::new(Current { index: 0, ask_mode: ASK_EXTRACT }) }
    }
}

const ASK_SKIP: i32 = 2;

/// How large a dictionary may be. 7-Zip only asks about enormous ones. Up to half of the memory, Windows can make room by
/// itself. More has to be free already, and some always stays for everything else.
fn largest_dictionary(total: u64, free: u64) -> u64 {
    (total / 4 * 3).min(free.max(total / 2))
}

impl IProgress_Impl for ExtractCallback_Impl {
    unsafe fn SetTotal(&self, total: u64) -> HRESULT {
        self.failure.guard(|| {
            self.sink.total(total);
            Ok(())
        })
    }

    unsafe fn SetCompleted(&self, completed: *const u64) -> HRESULT {
        self.failure.guard(|| {
            if !completed.is_null() {
                self.sink.completed(*completed);
            }
            if self.sink.proceed() {
                Ok(())
            } else {
                Err(Error::Cancelled)
            }
        })
    }
}

impl IArchiveExtractCallback_Impl for ExtractCallback_Impl {
    unsafe fn GetStream(&self, index: u32, out: *mut *mut c_void, ask_mode: i32) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        *out = std::ptr::null_mut();
        *lock(&self.current) = Current { index, ask_mode };
        if ask_mode == ASK_SKIP {
            return S_OK;
        }
        self.failure.guard(|| {
            if let Some(target) = self.sink.begin(index)?.filter(|_| ask_mode == ASK_EXTRACT) {
                let stream = OutStream { target, sink: self.sink.clone(), failure: self.failure.clone() };
                *out = ISequentialOutStream::from(stream).into_raw();
            }
            Ok(())
        })
    }

    unsafe fn PrepareOperation(&self, _ask_mode: i32) -> HRESULT {
        S_OK
    }

    unsafe fn SetOperationResult(&self, result: i32) -> HRESULT {
        let (index, ask_mode) = {
            let current = lock(&self.current);
            (current.index, current.ask_mode)
        };
        if ask_mode == ASK_SKIP {
            return S_OK;
        }
        self.failure.guard(|| self.sink.end(index, result))
    }
}

impl ICryptoGetTextPassword_Impl for ExtractCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *const u16) -> HRESULT {
        match &self.password {
            Some(text) => write_password(text, password),
            None => self.failure.raise(Error::PasswordRequired),
        }
    }
}

impl IArchiveRequestMemoryUseCallback_Impl for ExtractCallback_Impl {
    unsafe fn RequestMemoryUse(
        &self,
        _flags: u32,
        _index_type: u32,
        _index: u32,
        _path: *const u16,
        required: u64,
        allowed: *mut u64,
        answer: *mut u32,
    ) -> HRESULT {
        const ALLOW: u32 = 1 << 0;
        const STOP: u32 = 1 << 1;
        if allowed.is_null() || answer.is_null() {
            return E_POINTER;
        }
        // RAR7 dictionaries can ask for tens of gigabytes.
        let (total, free) = crate::util::memory();
        if required <= largest_dictionary(total, free) {
            *allowed = (*allowed).max(required);
            *answer = ALLOW;
            S_OK
        } else {
            *answer = STOP;
            self.failure.raise(Error::OutOfMemory)
        }
    }
}

/// Predicate that must approve a file before it is opened (e.g. refusing cloud placeholders during search).
pub type FileFilter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Supplies further volumes and the password while an archive is being opened.
#[implement(IArchiveOpenCallback, IArchiveOpenVolumeCallback, ICryptoGetTextPassword)]
pub struct OpenCallback {
    path: PathBuf,
    size: u64,
    password: Option<String>,
    control: Arc<Control>,
    state: Arc<OpenState>,
    allow_file: Option<FileFilter>,
}

#[derive(Default)]
pub struct OpenState {
    pub password_asked: AtomicBool,
    /// Set when `allow_file` refused to open a sibling volume (e.g. cloud-only placeholder during search).
    pub refused: AtomicBool,
    /// Files 7-Zip asked for and got, besides the first one. The archive names them, so they can be anything.
    offered: Mutex<Vec<(PathBuf, Weak<Files>)>>,
    pub missing: Mutex<Option<String>>,
}

impl OpenState {
    /// The offered files that 7-Zip still holds on to. It lets go of those that turn out not to belong to the archive.
    /// Only means something between opening and closing the archive.
    pub fn volumes_in_use(&self) -> Vec<(PathBuf, Option<Identity>)> {
        let offered = lock(&self.offered);
        offered.iter().filter_map(|(path, file)| Some((path.clone(), file.upgrade()?.identities().remove(0)))).collect()
    }
}

impl OpenCallback {
    pub fn new(
        path: &Path,
        size: u64,
        password: Option<String>,
        control: Arc<Control>,
        state: Arc<OpenState>,
        allow_file: Option<FileFilter>,
    ) -> Self {
        OpenCallback { path: path.to_path_buf(), size, password, control, state, allow_file }
    }

    fn check(&self) -> HRESULT {
        shield(|| if self.control.proceed() { S_OK } else { E_ABORT })
    }

    /// Opens a file that the archive asks for by its name.
    fn open_sibling(&self, name: String) -> std::result::Result<IInStream, HRESULT> {
        // Only siblings of the first volume are acceptable. A colon would lead to a hidden stream of one.
        let sibling = Path::new(&name).file_name().filter(|f| f.to_str() == Some(&name) && !name.contains(':'));
        let path = self.path.with_file_name(sibling.ok_or(S_FALSE)?);
        if let Some(allow) = &self.allow_file {
            if !allow(&path) {
                self.state.refused.store(true, Ordering::Relaxed);
                return Err(E_ABORT);
            }
        }
        if !path.is_file() {
            lock(&self.state.missing).get_or_insert(name);
            return Err(S_FALSE);
        }
        let files = Arc::new(Files::open(std::slice::from_ref(&path)).map_err(|_| E_FAIL)?);
        lock(&self.state.offered).push((path, Arc::downgrade(&files)));
        Ok(InStream::new(files, 1 << 20).into())
    }
}

impl IArchiveOpenCallback_Impl for OpenCallback_Impl {
    unsafe fn SetTotal(&self, _files: *const u64, _bytes: *const u64) -> HRESULT {
        self.check()
    }

    unsafe fn SetCompleted(&self, _files: *const u64, _bytes: *const u64) -> HRESULT {
        self.check()
    }
}

impl IArchiveOpenVolumeCallback_Impl for OpenCallback_Impl {
    unsafe fn GetProperty(&self, prop: u32, value: *mut PropVar) -> HRESULT {
        shield(|| {
            let result = match prop {
                pid::NAME => PropVar::from_text(&self.path.file_name().unwrap_or_default().to_string_lossy()),
                pid::SIZE => PropVar::from_u64(self.size),
                pid::IS_DIR => PropVar::from_bool(false),
                _ => PropVar::default(),
            };
            result.write_to(value)
        })
    }

    unsafe fn GetStream(&self, name: *const u16, stream: *mut *mut c_void) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        shield(|| {
            if !self.control.proceed() {
                return E_ABORT;
            }
            match self.open_sibling(pwstr_to_string(name)) {
                Ok(file) => {
                    *stream = file.into_raw();
                    S_OK
                }
                Err(code) => code,
            }
        })
    }
}

impl ICryptoGetTextPassword_Impl for OpenCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *const u16) -> HRESULT {
        self.state.password_asked.store(true, Ordering::Relaxed);
        match &self.password {
            Some(text) => shield(|| write_password(text, password)),
            None => E_ABORT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionaries_have_to_fit_into_the_memory() {
        const GB: u64 = 1 << 30;
        for (total, free, expected) in [(8, 1, 4), (8, 5, 5), (8, 7, 6), (16, 2, 8), (64, 60, 48)] {
            assert_eq!(largest_dictionary(total * GB, free * GB), expected * GB, "{free} of {total}");
        }
    }

    #[test]
    fn pieces_are_read_across_their_borders() {
        let data: Vec<u8> = (0..PIECE * 3 + 5).map(|i| (i % 251) as u8).collect();
        let mut pieces = Pieces::default();
        assert!(pieces.add(&[]) && pieces.read_at(&mut [0; 4], 0) == 0);
        // Ends right at a border once.
        let mut rest = data.as_slice();
        for count in [7, PIECE - 7, 1, PIECE * 2, 4] {
            assert!(pieces.add(&rest[..count]));
            rest = &rest[count..];
        }
        assert!(rest.is_empty() && pieces.size() == data.len());
        assert!(pieces.pieces.len() == 4 && pieces.pieces.iter().all(|p| p.capacity() == PIECE));
        for (at, count) in [(0, data.len() + 9), (PIECE - 1, 2), (PIECE, PIECE + 1), (data.len() - 1, 5), (data.len(), 5)] {
            let mut buffer = vec![0; count];
            let n = pieces.read_at(&mut buffer, at as u64);
            assert_eq!(n, count.min(data.len() - at), "{at}");
            assert!(buffer[..n] == data[at..at + n], "{at}");
        }
        assert_eq!(pieces.read_at(&mut [0; 4], u64::MAX), 0);
        let mut written = Vec::new();
        pieces.write_to(&mut written).unwrap();
        assert!(written == data);
    }

    /// Reads through the COM interface with many sizes and seeks, and compares with the source.
    #[test]
    fn reads_match_the_source() {
        let data: Vec<u8> = (0..1_000_003u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        let mut pieces = Pieces::default();
        assert!(pieces.add(&data));
        let stream = IInStream::from(InStream::new(Arc::new(Spill::Memory(pieces)), 300 << 10));
        let mut position = 0usize;
        let mut seed = 12345u32;
        let mut next = |limit: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % limit
        };
        for round in 0..3000 {
            unsafe {
                if round % 7 == 0 {
                    position = next(data.len() as u32 + 100) as usize;
                    let mut now = 0;
                    assert!(stream.Seek(position as i64, 0, &mut now).is_ok());
                    assert_eq!(now, position as u64);
                }
                let mut buffer = vec![0u8; next(200_000) as usize + 1];
                let mut got = 0;
                assert!(stream.Read(buffer.as_mut_ptr() as _, buffer.len() as u32, &mut got).is_ok());
                let rest = data.get(position..).unwrap_or(&[]);
                assert!(got > 0 || rest.is_empty());
                assert_eq!(&buffer[..got as usize], &rest[..got as usize]);
                position += got as usize;
            }
        }
    }

    /// A panic that reached 7-Zip would end the whole program.
    #[test]
    fn panics_stay_on_our_side() {
        struct Broken;
        impl ReadAt for Broken {
            fn size(&self) -> u64 {
                100
            }

            fn read_at(&self, _: &mut [u8], _: u64) -> io::Result<usize> {
                panic!("on purpose")
            }
        }
        let stream = IInStream::from(InStream::new(Arc::new(Broken), 0));
        let (mut buffer, mut got) = ([0u8; 8], 7);
        assert_eq!(unsafe { stream.Read(buffer.as_mut_ptr() as _, 8, &mut got) }, E_FAIL);
        assert_eq!(got, 0);

        let failure = Failure::default();
        assert_eq!(failure.guard(|| panic!("on purpose")), E_ABORT);
        assert!(matches!(failure.take(), Some(Error::Other(_))));
        assert_eq!((failure.guard_code(|| S_FALSE), failure.take()), (S_FALSE, None));
    }

    #[test]
    fn archives_only_reach_their_own_siblings() {
        let dir = std::env::temp_dir().join(format!("dz-siblings-{}", crate::util::unique_id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["a.cab", "b.cab", "sub/c.cab", "b.cab:hidden"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let state = Arc::new(OpenState::default());
        let callback = OpenCallback::new(&dir.join("a.cab"), 1, None, Arc::default(), state.clone(), None);
        for name in ["b.cab:hidden", "b.cab::$DATA", "sub\\c.cab", "sub/c.cab", "..", "", "C:b.cab"] {
            assert_eq!(callback.open_sibling(name.into()).err(), Some(S_FALSE), "{name}");
        }
        assert!(lock(&state.missing).is_none());
        // What 7-Zip does not keep is not a volume.
        let stream = callback.open_sibling("b.cab".into()).unwrap();
        assert_eq!(state.volumes_in_use(), [(dir.join("b.cab"), Identity::of(&dir.join("b.cab")).ok())]);
        drop(stream);
        assert!(state.volumes_in_use().is_empty());
        assert_eq!(callback.open_sibling("gone.cab".into()).err(), Some(S_FALSE));
        assert_eq!(lock(&state.missing).as_deref(), Some("gone.cab"));

        // B2 regression: allow_file can refuse a dynamic sibling (e.g. cloud placeholder CAB volume) before opening it.
        let state2 = Arc::new(OpenState::default());
        let guarded = OpenCallback::new(&dir.join("a.cab"), 1, None, Arc::default(), state2.clone(), Some(Arc::new(|p| p.file_name().is_some_and(|n| n != "b.cab"))));
        assert_eq!(guarded.open_sibling("b.cab".into()).err(), Some(E_ABORT));
        assert!(state2.refused.load(Ordering::Relaxed) && state2.volumes_in_use().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn split_files_read_as_one() {
        let dir = std::env::temp_dir().join(format!("dz-files-{}", crate::util::unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<_> = (1..=3).map(|i| dir.join(format!("x.{i:03}"))).collect();
        for (path, text) in paths.iter().zip(["hello ", "", "world"]) {
            std::fs::write(path, text).unwrap();
        }
        let files = Files::open(&paths).unwrap();
        assert_eq!(files.size(), 11);
        let stream = InStream::new(Arc::new(files), 1 << 20);
        let mut all = Vec::new();
        let mut buffer = [0; 4];
        while let Ok(n @ 1..) = stream.read(&mut buffer) {
            all.extend_from_slice(&buffer[..n]);
        }
        assert_eq!(all, b"hello world");
        drop(stream);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paused_control_blocks_until_resumed() {
        let control = Arc::new(Control::default());
        control.set_paused(true);
        let other = control.clone();
        let waiting = std::thread::spawn(move || other.proceed());
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(!waiting.is_finished());
        control.set_paused(false);
        assert!(waiting.join().unwrap());
        control.set_paused(true);
        control.cancel();
        assert!(!control.proceed());
    }

    #[test]
    fn a_step_that_cannot_be_taken_back_is_not_cancelled_half_way() {
        let control = Control::default();
        let sealed = control.seal().unwrap();
        control.cancel();
        assert!(!control.is_cancelled() && control.is_cancel_wanted() && control.proceed());
        drop(sealed);
        assert!(control.is_cancelled() && control.seal().is_none());
        let control = Control::default();
        drop(control.seal());
        assert!(!control.is_cancel_wanted() && control.seal().is_some());
    }
}
