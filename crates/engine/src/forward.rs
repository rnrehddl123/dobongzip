//! The tar in a `.tar.gz`, read while it is being decompressed. Nothing of it is written anywhere, and only a few pieces of it are in
//! memory at any time.
//!
//! 7-Zip goes through a tar from its beginning to its end, for the list as well as for the files. So it can read from here as if the tar
//! was there already, and everything that it knows about tars, and everything that is done with its files, stays the same. Whoever wants
//! something that has gone by already gets it as well, but then all of it is decompressed from the start again.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::archive::{end_of_packed, open_format, run, OpenOptions};
use crate::codec::Codec;
use crate::crc::Crc;
use crate::error::{Error, Result};
use crate::lang::tr;
use crate::sevenzip::op_result;
use crate::streams::{lock, Control, Failure, Pieces, ReadAt, Sink, Target};
use crate::util;

/// So much is handed over at once.
const CHUNK: usize = 256 << 10;
/// So many chunks go around between whoever decompresses and whoever reads.
const CHUNKS: usize = 6;
/// Larger reads would keep Windows from reading ahead by itself, and smaller ones make a hard disk jump more often between the archive and
/// what comes out of it.
const INPUT: usize = 1 << 20;
/// Nobody knows how long the tar is before all of it has gone by. 7-Zip counts with signs.
const UNKNOWN: u64 = i64::MAX as u64;

/// Gets (done, total) in bytes of the compressed file.
pub(crate) type Report = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// A gzip file, and how it is decompressed.
#[derive(Clone)]
pub(crate) struct Packed {
    pub source: Arc<dyn ReadAt>,
    pub path: PathBuf,
    /// See `Opened::limit` in archive.rs.
    pub limit: Option<u64>,
    /// 7-Zip does it if there is none.
    pub codec: Option<&'static Codec>,
}

struct Chunk {
    data: Vec<u8>,
    filled: usize,
}

enum Message {
    Data(Chunk),
    /// Nothing comes after this. If everything was all right, it says where the compressed data ends. Something else can follow there.
    End(Result<u64>),
}

/// Somebody who decompresses on a thread of its own. Dropping this stops it, and waits until it has let go of the file.
struct Flow {
    /// `None` only while it is being stopped.
    ends: Option<(mpsc::Receiver<Message>, mpsc::Sender<Chunk>)>,
    is_stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Flow {
    fn start(packed: Packed, report: Option<Report>) -> Result<Flow> {
        let ((full, chunks), (used, empty)) = (mpsc::channel(), mpsc::channel());
        let packed = meanwhile(packed);
        let is_stopped = Arc::new(AtomicBool::new(false));
        let outlet = Outlet { full: full.clone(), empty, made: 0, is_stopped: is_stopped.clone() };
        let work = move || {
            let (failure, mut end) = (Failure::default(), 0);
            let _ = failure.guard(|| {
                end = match packed.codec {
                    Some(codec) => unpack_with(codec, &packed, outlet, report)?,
                    None => unpack_with_7_zip(&packed, outlet, report)?,
                };
                Ok(())
            });
            // Nobody may be there any more.
            let _ = full.send(Message::End(failure.take().map_or(Ok(end), Err)));
        };
        let thread = std::thread::Builder::new().spawn(work).map_err(|_| Error::OutOfMemory)?;
        Ok(Flow { ends: Some((chunks, used)), is_stopped, thread: Some(thread) })
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.is_stopped.store(true, Ordering::Relaxed);
        // Whoever waits for one of these goes on, and finds out that it is over.
        self.ends = None;
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

/// Here the file could become another one.
#[cfg(not(test))]
fn meanwhile(packed: Packed) -> Packed {
    packed
}

/// Tests make sure that it does.
#[cfg(test)]
use tests::meanwhile;

/// Where whoever decompresses puts what comes out.
struct Outlet {
    full: mpsc::Sender<Message>,
    /// Chunks that have been read come back to be filled again.
    empty: mpsc::Receiver<Chunk>,
    made: usize,
    is_stopped: Arc<AtomicBool>,
}

impl Outlet {
    /// Waits as long as all of them are still to be read.
    fn chunk(&mut self) -> Result<Chunk> {
        if let Ok(chunk) = self.empty.try_recv() {
            return Ok(Chunk { filled: 0, ..chunk });
        }
        if self.made < CHUNKS {
            self.made += 1;
            return Ok(Chunk { data: util::try_vec(CHUNK).ok_or(Error::OutOfMemory)?, filled: 0 });
        }
        self.empty.recv().map(|chunk| Chunk { filled: 0, ..chunk }).map_err(|_| Error::Cancelled)
    }

    fn send(&self, chunk: Chunk) -> Result<()> {
        self.full.send(Message::Data(chunk)).map_err(|_| Error::Cancelled)
    }

    fn proceed(&self) -> bool {
        !self.is_stopped.load(Ordering::Relaxed)
    }
}

// ---- decompressing ----

/// Takes what 7-Zip decompresses.
struct Tap {
    outlet: Mutex<(Outlet, Option<Chunk>)>,
}

impl Target for Tap {
    fn write(&self, mut data: &[u8]) -> Result<()> {
        let (outlet, current) = &mut *lock(&self.outlet);
        while !data.is_empty() {
            let mut chunk = match current.take() {
                Some(chunk) => chunk,
                None => outlet.chunk()?,
            };
            let (now, later) = data.split_at(data.len().min(CHUNK - chunk.filled));
            chunk.data[chunk.filled..chunk.filled + now.len()].copy_from_slice(now);
            chunk.filled += now.len();
            data = later;
            if chunk.filled == CHUNK {
                outlet.send(chunk)?;
            } else {
                *current = Some(chunk);
            }
        }
        Ok(())
    }
}

struct TapSink {
    tap: Arc<Tap>,
    result: AtomicI32,
    report: Option<Report>,
    total: u64,
}

impl Sink for TapSink {
    fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
        Ok(Some(self.tap.clone()))
    }

    fn end(&self, _: u32, result: i32) -> Result<()> {
        self.result.store(result, Ordering::Relaxed);
        Ok(())
    }

    fn completed(&self, bytes: u64) {
        if let Some(report) = &self.report {
            report(bytes.min(self.total), self.total);
        }
    }

    fn proceed(&self) -> bool {
        lock(&self.tap.outlet).0.proceed()
    }
}

fn cannot_read(path: &Path, error: &io::Error) -> Error {
    Error::io(tr("파일을 읽지", "read the file"), path, error)
}

/// Remembers why something could not be read. 7-Zip only passes on a number, and not always that.
struct Watched {
    packed: Packed,
    failure: Arc<Failure>,
}

impl ReadAt for Watched {
    fn size(&self) -> u64 {
        self.packed.source.size()
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        self.packed.source.read_at(buffer, offset).inspect_err(|error| {
            let _ = self.failure.raise(cannot_read(&self.packed.path, error));
        })
    }
}

/// Returns where the compressed data ends.
fn unpack_with_7_zip(packed: &Packed, outlet: Outlet, report: Option<Report>) -> Result<u64> {
    let failure = Arc::new(Failure::default());
    let source: Arc<dyn ReadAt> = Arc::new(Watched { packed: packed.clone(), failure: failure.clone() });
    let opened = open_format(&source, &packed.path, "gzip", packed.limit, None, &OpenOptions::default());
    let opened = opened.map_err(|error| failure.take().unwrap_or(error))?;
    let tap = Arc::new(Tap { outlet: Mutex::new((outlet, None)) });
    let sink = Arc::new(TapSink { tap: tap.clone(), result: AtomicI32::new(op_result::DATA_ERROR), report, total: packed.source.size() });
    run(&opened.handler, &[0], false, sink.clone(), None, failure)?;
    let (outlet, current) = &mut *lock(&tap.outlet);
    current.take().map_or(Ok(()), |chunk| outlet.send(chunk))?;
    end_of_packed(&opened.handler, sink.result.load(Ordering::Relaxed), source.size())
}

/// Reads one piece of the compressed file after the other.
struct Input<'a> {
    packed: &'a Packed,
    data: Vec<u8>,
    /// What of it is still to be used.
    left: std::ops::Range<usize>,
    /// Where the next piece begins.
    next: u64,
    report: Option<Report>,
}

impl Input<'_> {
    /// Empty only at the end of the file.
    fn rest(&mut self) -> Result<&[u8]> {
        if self.left.is_empty() {
            if let Some(report) = &self.report {
                report(self.next, self.packed.source.size());
            }
            let read = self.packed.source.read_at(&mut self.data, self.next);
            let count = read.map_err(|e| cannot_read(&self.packed.path, &e))?;
            self.left = 0..count;
            self.next += count as u64;
        }
        Ok(&self.data[self.left.clone()])
    }

    /// How much of the file has been used.
    fn position(&self) -> u64 {
        self.next - self.left.len() as u64
    }

    fn skip(&mut self, count: usize) {
        self.left.start += count;
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        for byte in &mut bytes {
            *byte = *self.rest()?.first().ok_or(Error::Corrupt)?;
            self.skip(1);
        }
        Ok(bytes)
    }

    /// What stands before the compressed data.
    fn read_header(&mut self) -> Result<()> {
        const HAS_SUM: u8 = 1 << 1;
        const HAS_EXTRA: u8 = 1 << 2;
        const HAS_NAME: u8 = 1 << 3;
        const HAS_COMMENT: u8 = 1 << 4;
        const RESERVED: u8 = 0xE0;
        // 7-Zip takes nothing that is longer.
        const LONGEST: [(u8, usize); 2] = [(HAS_NAME, 1 << 12), (HAS_COMMENT, 1 << 16)];
        let [0x1F, 0x8B, 8, flags, _, _, _, _, _, _] = self.take::<10>()? else { return Err(Error::Corrupt) };
        if flags & RESERVED != 0 {
            return Err(Error::Corrupt);
        }
        if flags & HAS_EXTRA != 0 {
            for _ in 0..u16::from_le_bytes(self.take()?) {
                self.take::<1>()?;
            }
        }
        for (_, longest) in LONGEST.into_iter().filter(|(flag, _)| flags & flag != 0) {
            let mut length = 0;
            while self.take::<1>()? != [0] {
                length += 1;
                if length == longest {
                    return Err(Error::Corrupt);
                }
            }
        }
        if flags & HAS_SUM != 0 {
            self.take::<2>()?;
        }
        Ok(())
    }
}

/// The same with the codec. Whatever is unusual about a file is [`Error::Corrupt`], and then 7-Zip has the last word.
fn unpack_with(codec: &'static Codec, packed: &Packed, mut outlet: Outlet, report: Option<Report>) -> Result<u64> {
    let mut inflater = codec.inflater()?;
    let mut input = Input { packed, data: util::try_vec(INPUT).ok_or(Error::OutOfMemory)?, left: 0..0, next: 0, report };
    // Several of them can follow each other, and what comes out of them does as well.
    loop {
        let end = input.position();
        match input.read_header() {
            // Something else follows the last one. That is where 7-Zip ends as well.
            Err(Error::Corrupt) if end > 0 => return Ok(end),
            result => result?,
        }
        inflater.reset()?;
        let (mut crc, mut size, mut is_end) = (Crc::default(), 0u64, false);
        while !is_end {
            let mut chunk = outlet.chunk()?;
            while !is_end && chunk.filled < CHUNK {
                if !outlet.proceed() {
                    return Err(Error::Cancelled);
                }
                let step = inflater.step(input.rest()?, &mut chunk.data[chunk.filled..]).ok_or(Error::Corrupt)?;
                if !step.is_end && (step.used, step.made) == (0, 0) {
                    return Err(Error::Corrupt);
                }
                input.skip(step.used);
                chunk.filled += step.made;
                is_end = step.is_end;
            }
            crc.update(&chunk.data[..chunk.filled]);
            size += chunk.filled as u64;
            outlet.send(chunk)?;
        }
        if (u32::from_le_bytes(input.take()?), u32::from_le_bytes(input.take()?)) != (crc.value(), size as u32) {
            return Err(Error::Corrupt);
        }
        if input.rest()?.is_empty() {
            return Ok(input.position());
        }
    }
}

// ---- reading ----

/// Who wants to have it right now.
#[derive(Clone)]
struct Reader {
    /// False once nobody does any more.
    proceed: Arc<dyn Fn() -> bool + Send + Sync>,
    /// 7-Zip only hears that something went wrong. This is where it says what that was.
    failure: Arc<Failure>,
}

/// What tells a tar from another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Measure {
    size: u64,
    crc: u32,
}

/// What nobody knows before all of it has gone by.
pub(crate) struct End {
    pub measure: Measure,
    /// From here on, there are only zeros.
    pub zeros_from: u64,
    /// See [`Message::End`].
    pub packed_end: u64,
    /// The tar if it is small enough.
    pub kept: Option<Pieces>,
}

#[derive(Default)]
struct State {
    flow: Option<Flow>,
    chunk: Option<Chunk>,
    /// Where the chunk begins in the tar.
    start: u64,
    /// See [`Message::End`].
    end: Option<Result<u64>>,
    /// Of everything so far.
    crc: Crc,
    /// See [`End::zeros_from`].
    zeros_from: u64,
    /// Everything so far, as long as that is not more than what may stay in memory.
    kept: Option<Pieces>,
}

impl State {
    /// How much has gone by, together with the chunk.
    fn position(&self) -> u64 {
        self.start + self.chunk.as_ref().map_or(0, |chunk| chunk.filled as u64)
    }

    /// Stops whoever decompresses, and lets go of all memory. Whatever is wanted next is decompressed from the start again. If everything
    /// has gone by without an error, that is still known.
    fn rest(&mut self) {
        if matches!(self.end, Some(Ok(_))) {
            self.start = self.position();
            (self.flow, self.chunk) = (None, None);
        } else {
            // Another try may go better.
            *self = State::default();
        }
    }
}

pub(crate) struct Forward {
    packed: Packed,
    /// What the tar was like the first time.
    known: OnceLock<Measure>,
    /// See [`State::kept`].
    keep: usize,
    state: Mutex<State>,
    reader: Mutex<Reader>,
    /// Only for the first time that it goes by.
    report: Mutex<Option<Report>>,
    /// How often somebody else has begun to read. Whoever only wants a part of the tar never finds out whether that was right, so nothing
    /// of it may be left for the next one.
    round: AtomicU64,
}

/// As long as this is there, somebody else reads.
pub(crate) struct Lent<'a> {
    forward: &'a Forward,
    before: Reader,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        *lock(&self.forward.reader) = self.before.clone();
        // It can take a long time until somebody wants to have something again, if ever.
        lock(&self.forward.state).rest();
    }
}

impl Forward {
    /// `control` and `failure` are those of whoever opens the tar. If it turns out not to be larger than `keep`, [`Forward::finish`] hands
    /// it over.
    pub fn new(packed: Packed, keep: usize, control: Arc<Control>, failure: Arc<Failure>, report: Option<Report>) -> Forward {
        let reader = Reader { proceed: Arc::new(move || control.proceed()), failure };
        let state = State { kept: Some(Pieces::default()), ..State::default() };
        Forward { packed, known: OnceLock::new(), keep, state: Mutex::new(state), reader: Mutex::new(reader), report: Mutex::new(report), round: AtomicU64::new(0) }
    }

    /// The same for one that has gone by before, when it was like this.
    pub fn again(packed: Packed, known: Measure, control: Arc<Control>, failure: Arc<Failure>) -> Forward {
        Forward { known: known.into(), ..Forward::new(packed, 0, control, failure, None) }
    }

    /// Until the result is dropped, it is the sink that says whether to go on, and errors go to `failure`.
    pub fn lend(&self, sink: Arc<dyn Sink>, failure: Arc<Failure>) -> Lent<'_> {
        let reader = Reader { proceed: Arc::new(move || sink.proceed()), failure };
        self.round.fetch_add(1, Ordering::Relaxed);
        Lent { forward: self, before: std::mem::replace(&mut *lock(&self.reader), reader) }
    }

    /// Goes on to the end, however far that is, because only there it turns out whether everything was all right. It also has to be the same
    /// as the first time.
    pub fn finish(&self) -> Result<End> {
        let mut state = lock(&self.state);
        while self.advance(&mut state)? {}
        let Some(Ok(packed_end)) = state.end else { return Err(Error::Corrupt) };
        *lock(&self.report) = None;
        let measure = Measure { size: state.position(), crc: state.crc.value() };
        if *self.known.get_or_init(|| measure) != measure {
            return Err(Error::Changed);
        }
        state.rest();
        Ok(End { measure, zeros_from: state.zeros_from, packed_end, kept: state.kept.take() })
    }

    pub fn is_with_codec(&self) -> bool {
        self.packed.codec.is_some()
    }

    fn proceed(&self) -> Result<()> {
        let proceed = lock(&self.reader).proceed.clone();
        if proceed() { Ok(()) } else { Err(Error::Cancelled) }
    }

    /// Takes the next chunk. False if there is none.
    fn advance(&self, state: &mut State) -> Result<bool> {
        self.proceed()?;
        if let Some(end) = &state.end {
            return end.clone().map(|_| false);
        }
        if state.flow.is_none() {
            state.flow = Some(Flow::start(self.packed.clone(), lock(&self.report).clone())?);
        }
        let Some((chunks, used)) = state.flow.as_ref().and_then(|flow| flow.ends.as_ref()) else { return Ok(false) };
        let message = loop {
            // The disk can take its time.
            match chunks.recv_timeout(Duration::from_millis(100)) {
                Ok(message) => break message,
                Err(mpsc::RecvTimeoutError::Timeout) => self.proceed()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => break Message::End(Err(Error::Other(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into()))),
            }
        };
        let chunk = match message {
            Message::Data(chunk) => chunk,
            Message::End(end) => {
                state.end = Some(end.clone());
                return end.map(|_| false);
            }
        };
        let data = &chunk.data[..chunk.filled];
        state.crc.update(data);
        if let Some(last) = data.iter().rposition(|byte| *byte != 0) {
            state.zeros_from = state.position() + last as u64 + 1;
        }
        let is_kept = |kept: &mut Pieces| kept.size() + chunk.filled <= self.keep && kept.add(&chunk.data[..chunk.filled]);
        if !state.kept.as_mut().is_some_and(is_kept) {
            state.kept = None;
        }
        if let Some(old) = state.chunk.replace(chunk) {
            state.start += old.filled as u64;
            // Nobody needs it any more after the last one.
            let _ = used.send(old);
        }
        Ok(true)
    }

    fn read(&self, buffer: &mut [u8], offset: u64) -> Result<usize> {
        let mut state = lock(&self.state);
        self.proceed()?;
        if offset < state.start {
            // The old one has to stop before that.
            *state = State::default();
        }
        while offset >= state.position() {
            if !self.advance(&mut state)? {
                return Ok(0);
            }
        }
        let Some(chunk) = &state.chunk else { return Ok(0) };
        let data = &chunk.data[(offset - state.start) as usize..chunk.filled];
        let count = data.len().min(buffer.len());
        buffer[..count].copy_from_slice(&data[..count]);
        Ok(count)
    }
}

impl ReadAt for Forward {
    fn size(&self) -> u64 {
        self.known.get().map_or(UNKNOWN, |known| known.size)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        self.read(buffer, offset).map_err(|error| {
            let failure = lock(&self.reader).failure.clone();
            let _ = failure.raise(error);
            io::ErrorKind::Other.into()
        })
    }

    fn round(&self) -> u64 {
        self.round.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
impl Forward {
    /// Nobody decompresses anything, and nothing of it is in memory.
    fn is_resting(&self) -> bool {
        let state = lock(&self.state);
        state.flow.is_none() && state.chunk.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{open_tar, Archive, ArchiveInfo};
    use crate::codec::tests::{both_ways, with_codec};
    use crate::create::test;
    use crate::extract::{extract, Conflict, ExtractOptions, Layout, Outcome, Progress, Selection};
    use crate::streams::Spill;
    use std::cell::RefCell;
    use std::fs;
    use std::io::Write;
    use std::time::SystemTime;

    /// Gets the number of the start, from 1.
    type Change = Box<dyn FnMut(usize, Packed) -> Packed>;

    thread_local! {
        static CHANGE: RefCell<Option<(usize, Change)>> = const { RefCell::new(None) };
    }

    pub fn meanwhile(packed: Packed) -> Packed {
        CHANGE.with_borrow_mut(|change| match change {
            Some((count, change)) => {
                *count += 1;
                change(*count, packed)
            }
            None => packed,
        })
    }

    /// Whenever somebody begins to decompress on this thread, this is asked what is in the file by now.
    fn with_change<T>(change: impl FnMut(usize, Packed) -> Packed + 'static, work: impl FnOnce() -> T) -> T {
        /// Also after a panic.
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CHANGE.set(None);
            }
        }
        CHANGE.set(Some((0, Box::new(change))));
        let _reset = Reset;
        work()
    }

    #[derive(Clone)]
    enum Fault {
        /// Another byte is there.
        Byte,
        /// The disk cannot read it.
        Unreadable,
        /// Somebody cancels when it is read.
        Cancel(Arc<Control>),
    }

    /// A file with something wrong at one place.
    struct Faulty {
        source: Arc<dyn ReadAt>,
        at: u64,
        fault: Fault,
    }

    /// What Windows says about a bad sector.
    const UNREADABLE: i32 = 23;

    impl ReadAt for Faulty {
        fn size(&self) -> u64 {
            self.source.size()
        }

        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            let count = self.source.read_at(buffer, offset)?;
            if (offset..offset + count as u64).contains(&self.at) {
                match &self.fault {
                    Fault::Byte => buffer[(self.at - offset) as usize] ^= 0x41,
                    Fault::Unreadable => return Err(io::Error::from_raw_os_error(UNREADABLE)),
                    Fault::Cancel(control) => control.cancel(),
                }
            }
            Ok(count)
        }
    }

    /// Something is wrong there from now on.
    fn with_fault<T>(at: u64, fault: Fault, work: impl FnOnce() -> T) -> T {
        with_change(move |_, packed| Packed { source: Arc::new(Faulty { source: packed.source.clone(), at, fault: fault.clone() }), ..packed }, work)
    }

    /// Another file is there from now on.
    fn with_other<T>(data: Vec<u8>, work: impl FnOnce() -> T) -> T {
        with_change(move |_, own| Packed { source: packed(data.clone(), 0).1, ..own }, work)
    }

    /// Blocks that are stored as they are, each with a length of its own.
    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];
        for block in data.chunks(50_021) {
            out.push(0);
            out.extend((block.len() as u16).to_le_bytes());
            out.extend((!(block.len() as u16)).to_le_bytes());
            out.extend(block);
        }
        out.extend([1, 0, 0, 0xFF, 0xFF]);
        let mut crc = Crc::default();
        crc.update(data);
        out.extend(crc.value().to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out
    }

    fn numbers(count: usize) -> Vec<u8> {
        (0..count as u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect()
    }

    /// A tar with these files, or with a second name for one of them, which is what the last part is for.
    fn tar(files: &[(&str, &[u8], &str)], padding: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data, link) in files {
            let mut block = vec![0u8; 512];
            let mut put = |at: usize, text: &[u8]| block[at..at + text.len()].copy_from_slice(text);
            put(0, name.as_bytes());
            put(100, b"0000644\0");
            put(124, format!("{:011o}\0", data.len()).as_bytes());
            // In 2020.
            put(136, b"13702556400\0");
            put(148, b"        ");
            put(156, if link.is_empty() { b"0" } else { b"1" });
            put(157, link.as_bytes());
            put(257, b"ustar\x0000");
            let sum: u32 = block.iter().map(|b| *b as u32).sum();
            block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend(block);
            out.extend(*data);
            out.resize(out.len().next_multiple_of(512), 0);
        }
        out.resize(out.len() + 1024 + padding, 0);
        out
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let path = std::env::temp_dir().join(format!("dz-forward-{name}-{}", util::unique_id()));
            fs::create_dir_all(path.join("out")).unwrap();
            Folder(path)
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, data).unwrap();
            path
        }

        fn read(&self, name: &str) -> Vec<u8> {
            fs::read(self.0.join(name)).unwrap_or_default()
        }

        /// What is in the folder for whatever is extracted.
        fn out_names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.0.join("out")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }

        fn clear(&self) {
            util::remove_tree(&self.0.join("out")).unwrap();
            fs::create_dir_all(self.0.join("out")).unwrap();
        }

        fn extract(&self, archive: &Archive, conflict: Conflict, control: &Arc<Control>) -> Result<Outcome> {
            let progress = Arc::new(Progress { control: control.clone(), ..Progress::default() });
            let result = extract(archive, &ExtractOptions { conflict, layout: Layout::Flat, ..ExtractOptions::smart(&self.0.join("out")) }, &progress);
            assert!(lock(&progress.left).is_empty());
            result
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = util::remove_tree(&self.0);
        }
    }

    fn open_with(path: &Path, control: &Arc<Control>) -> Result<Archive> {
        Archive::open(path, &OpenOptions { streaming: true, control: control.clone(), ..Default::default() })
    }

    fn open(path: &Path) -> Archive {
        let archive = open_with(path, &Arc::default()).unwrap();
        assert!(archive.is_streamed());
        archive
    }

    /// A file that can be slow, and that remembers how much of it was read.
    struct Slow {
        data: Vec<u8>,
        delay: Duration,
        read: AtomicU64,
    }

    impl ReadAt for Slow {
        fn size(&self) -> u64 {
            self.data.len() as u64
        }

        fn read_at(&self, mut buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            std::thread::sleep(self.delay);
            let count = buffer.write(self.data.get(offset as usize..).unwrap_or_default())?;
            self.read.fetch_add(count as u64, Ordering::Relaxed);
            Ok(count)
        }
    }

    fn packed(data: Vec<u8>, delay: u64) -> (Packed, Arc<Slow>) {
        let source = Arc::new(Slow { data, delay: Duration::from_millis(delay), read: AtomicU64::new(0) });
        (Packed { source: source.clone(), path: "a.tar.gz".into(), limit: Some(0), codec: crate::codec::get() }, source)
    }

    fn new(packed: Packed, keep: usize) -> Forward {
        Forward::new(packed, keep, Arc::default(), Arc::default(), None)
    }

    #[test]
    fn everything_can_be_read_in_any_order() {
        both_ways(|with_codec| {
            let data = numbers(3_000_017);
            let forward = new(packed(gzip(&data), 0).0, 0);
            assert_eq!((forward.size(), forward.is_with_codec()), (UNKNOWN, with_codec));
            assert!(forward.finish().unwrap().kept.is_none() && forward.is_resting());
            assert_eq!(forward.size(), data.len() as u64);
            let mut buffer = vec![0; 100_000];
            for at in [0, 1, 262_143, 262_144, 262_100, 2_999_999, 1_000_000, 1_500_000, 0, 3_000_016, 3_000_017, 5_000_000] {
                let mut done = 0;
                while done < buffer.len() {
                    match forward.read_at(&mut buffer[done..], (at + done) as u64).unwrap() {
                        0 => break,
                        n => done += n,
                    }
                }
                let rest = data.get(at..).unwrap_or_default();
                assert!(buffer[..done] == rest[..rest.len().min(buffer.len())], "{at}");
            }
            forward.finish().unwrap();
        });
    }

    #[test]
    fn the_end_tells_what_was_there() {
        both_ways(|_| {
            let mut data = numbers(700_000);
            data[699_990] = 1;
            data[699_991..].fill(0);
            let whole = gzip(&data);
            for (limit, expected) in [(700_000, true), (699_999, false)] {
                for behind in [b"".as_slice(), b"garbage", &whole[..5], &[0; 600]] {
                    let end = new(packed([&whole, behind].concat(), 0).0, limit).finish().unwrap();
                    assert_eq!((end.zeros_from, end.packed_end, end.kept.is_some()), (699_991, whole.len() as u64, expected), "{}", behind.len());
                    if let Some(kept) = end.kept.map(Spill::Memory) {
                        let mut buffer = vec![0; data.len() + 1];
                        assert!(kept.read_at(&mut buffer, 0).unwrap() == data.len() && buffer[..data.len()] == data);
                    }
                }
            }
        });
    }

    /// Nobody can write to the file while it is open here, but not every disk tells the truth twice.
    #[test]
    fn the_second_time_has_to_be_like_the_first() {
        both_ways(|_| {
            let data = numbers(900_000);
            let good = gzip(&data);
            let known = new(packed(good.clone(), 0).0, 0).finish().unwrap().measure;
            let mut damaged = good.clone();
            damaged[good.len() - 6] ^= 1;
            // As long as the other one, and nothing is wrong with it.
            let mut other = data.clone();
            other[100] ^= 1;
            let check = |data: Vec<u8>, at| {
                let forward = Forward::again(packed(data, 0).0, known, Arc::default(), Arc::default());
                let read = forward.read_at(&mut [0; 10], at);
                (read.is_ok(), forward.finish().err())
            };
            for at in [0, 890_000] {
                assert_eq!(check(good.clone(), at), (true, None));
                assert_eq!(check(damaged.clone(), at).1, Some(Error::Corrupt));
                assert_eq!(check(gzip(&other), at), (true, Some(Error::Changed)));
                assert_eq!(check(gzip(&data[..899_999]), at), (true, Some(Error::Changed)));
            }

            // Whoever reads hears about it, every time.
            struct Nobody;
            impl Sink for Nobody {
                fn begin(&self, _: u32) -> Result<Option<Arc<dyn Target>>> {
                    Ok(None)
                }

                fn end(&self, _: u32, _: i32) -> Result<()> {
                    Ok(())
                }

                fn proceed(&self) -> bool {
                    true
                }
            }
            let forward = Forward::again(packed(damaged, 0).0, known, Arc::default(), Arc::default());
            for _ in 0..2 {
                let failure = Arc::new(Failure::default());
                let lent = forward.lend(Arc::new(Nobody), failure.clone());
                assert!(forward.read_at(&mut [0; 10], 900_000).is_err());
                drop(lent);
                assert!(failure.take() == Some(Error::Corrupt) && forward.is_resting());
            }
        });
    }

    #[test]
    fn nobody_waits_for_a_slow_disk_after_cancelling() {
        both_ways(|_| {
            let control = Arc::new(Control::default());
            let (packed, source) = packed(gzip(&numbers(20 << 20)), 400);
            let forward = Forward::new(packed, 0, control.clone(), Arc::default(), None);
            assert_eq!(forward.read(&mut [0; 10], 0), Ok(10));
            control.cancel();
            assert_eq!(forward.finish().err(), Some(Error::Cancelled));
            drop(forward);
            // It has let go of the file, long before its end.
            assert_eq!(Arc::strong_count(&source), 1);
            assert!(source.read.load(Ordering::Relaxed) < 15 << 20);
        });
    }

    /// However slow whoever reads is, hardly anything waits for it in memory.
    #[test]
    fn only_a_little_is_decompressed_ahead() {
        both_ways(|_| {
            let (packed, source) = packed(gzip(&numbers(20 << 20)), 0);
            let forward = new(packed, 0);
            assert_eq!(forward.read(&mut [0; 10], 0), Ok(10));
            std::thread::sleep(Duration::from_millis(300));
            // Also what has been read of the file for it.
            let read = source.read.load(Ordering::Relaxed);
            assert!(read <= (CHUNK * CHUNKS + 3 * INPUT) as u64, "{read}");
            assert_eq!(forward.read(&mut [0; 10], 19 << 20), Ok(10));
        });
    }

    /// Only the checksum at the very end says that a byte at the beginning is wrong, however many zeros there are in between.
    #[test]
    fn whatever_is_written_or_tested_was_read_to_the_end() {
        const MB: usize = 1 << 20;
        let dir = Folder::new("end");
        both_ways(|_| {
            let data = numbers(4 * MB + 100);
            for padding in [0, MB - 8192, MB, MB + 256 * 1024 + 8192, 5 * MB] {
                let files = [("a", data.as_slice(), "")];
                let good = gzip(&tar(&files, padding));
                let path = dir.write("a.tar.gz", &good);
                let archive = open(&path);
                assert_eq!(test(&archive, &Arc::default()), Ok(Vec::new()));

                // While it is read for the second time.
                assert_eq!(with_fault(3000, Fault::Byte, || test(&archive, &Arc::default())), Err(Error::Corrupt), "{padding}");
                let outcome = with_fault(3000, Fault::Byte, || dir.extract(&archive, Conflict::KeepBoth, &Arc::default()));
                assert!(!outcome.is_ok_and(|outcome| outcome.is_complete()), "{padding}");
                dir.clear();
                // Another one, which is all right by itself.
                let mut other = data.clone();
                other[2000] ^= 1;
                let other = gzip(&tar(&[("a", &other, "")], padding));
                assert_eq!(with_other(other.clone(), || test(&archive, &Arc::default())), Err(Error::Changed), "{padding}");
                assert_eq!(with_other(other.clone(), || dir.extract(&archive, Conflict::KeepBoth, &Arc::default())).err(), Some(Error::Changed), "{padding}");
                assert!(dir.out_names().is_empty(), "{padding}");
                // Whoever only wants a part of it does not wait for that.
                assert!(with_fault(good.len() as u64 - 6, Fault::Byte, || archive.read_start(0, 100)).is_ok_and(|start| start[..100] == data[..100]));

                // Before it is opened again. From outside, nobody can see that.
                let info = archive.info.clone();
                drop(archive);
                let time = path.metadata().unwrap().modified().unwrap();
                let mut bad = good.clone();
                bad[3000] ^= 1;
                for (bytes, expected) in [(bad, Error::Corrupt), (other, Error::Changed)] {
                    let mut file = fs::File::options().write(true).open(&path).unwrap();
                    file.write_all(&bytes).unwrap();
                    file.set_modified(time).unwrap();
                    drop(file);
                    let reopened = Archive::reopen(&info, None, &Arc::default());
                    assert_eq!(reopened.err(), Some(expected), "{padding}");
                }
            }
        });
    }

    #[test]
    fn existing_files_stay_until_everything_was_right() {
        let dir = Folder::new("replace");
        both_ways(|_| {
            let (large, film) = (numbers(2 << 20), numbers(5 << 20));
            let files = [("large", large.as_slice(), ""), ("small", b"new", ""), ("film", &film, ""), ("link", b"", "film"), ("last", b"last", "")];
            let archive = open(&dir.write("a.tar.gz", &gzip(&tar(&files, 0))));
            let prior = ["large", "link", "small"];
            let prepare = || {
                dir.clear();
                for name in prior {
                    let path = dir.write(&format!("out/{name}"), b"prior");
                    let file = fs::File::options().write(true).open(path).unwrap();
                    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();
                }
            };
            let is_as_before = || prior.iter().all(|name| dir.read(&format!("out/{name}")) == b"prior");

            for conflict in [Conflict::Overwrite, Conflict::OverwriteOlder] {
                // The first file is wrong, and that only comes out at the end.
                prepare();
                let outcome = with_fault(3000, Fault::Byte, || dir.extract(&archive, conflict, &Arc::default())).unwrap();
                assert!(!outcome.is_complete() && is_as_before(), "{outcome:?}");
                assert_eq!(dir.out_names(), ["film", "large", "last", "link", "small"]);
                assert_eq!((outcome.failures.len(), outcome.skipped.len()), (2, 1), "{outcome:?}");
                assert!(outcome.failures.iter().chain(&outcome.skipped).all(|p| p.reason.contains("바꾸지 않았음")), "{outcome:?}");

                // Neither the disk nor whoever cancels leaves anything new.
                let control = Arc::new(Control::default());
                for (fault, own) in [(Fault::Unreadable, Arc::default()), (Fault::Cancel(control.clone()), control)] {
                    prepare();
                    let is_cancelled = matches!(fault, Fault::Cancel(_));
                    let error = with_fault(6 << 20, fault, || dir.extract(&archive, conflict, &own)).err().unwrap();
                    assert!(if is_cancelled { error == Error::Cancelled } else { matches!(&error, Error::Other(why) if why.contains("a.tar.gz")) }, "{error:?}");
                    assert_eq!((is_as_before(), dir.out_names()), (true, prior.map(str::to_string).to_vec()), "{error:?}");
                }
                // The same for another file.
                let mut other = large.clone();
                other[9] ^= 1;
                let other = gzip(&tar(&[("large", &other, ""), files[1], files[2], files[3], files[4]], 0));
                assert_eq!(with_other(other, || dir.extract(&archive, conflict, &Arc::default())).err(), Some(Error::Changed));
                assert!(is_as_before() && dir.out_names() == prior);

                let outcome = dir.extract(&archive, conflict, &Arc::default()).unwrap();
                assert!(outcome.is_complete() && outcome.files == 5 && outcome.hold().is_ok(), "{outcome:?}");
                assert_eq!(dir.out_names(), ["film", "large", "last", "link", "small"]);
                assert!(dir.read("out/large") == large && dir.read("out/small") == b"new" && dir.read("out/link") == film);
            }

            // Meanwhile, somebody saves something. That is asked for right before a file is replaced.
            prepare();
            let place = dir.0.join("out/small");
            let save = move |_, packed| {
                fs::write(&place, "saved").unwrap();
                packed
            };
            let outcome = with_change(save, || dir.extract(&archive, Conflict::OverwriteOlder, &Arc::default())).unwrap();
            assert!(outcome.failures.len() == 1 && dir.read("out/small") == b"saved" && dir.read("out/large") == large, "{outcome:?}");
            assert_eq!(dir.out_names(), ["film", "large", "last", "link", "small"]);
        });
    }

    /// Whoever only looks at the beginning of a file never finds out whether it was read right. Nothing of that may get into what is written.
    #[test]
    fn what_was_only_looked_at_is_read_again() {
        let dir = Folder::new("look");
        both_ways(|_| {
            // Whatever is stored as it is begins behind both headers.
            const AT: u64 = 10 + 5 + 512;
            let archive = open(&dir.write("a.tar.gz", &gzip(&tar(&[("a", b"first", ""), ("film", &numbers(5 << 20), "")], 0))));
            let look = || with_fault(AT, Fault::Byte, || archive.read(0, 8));
            let peek = || with_fault(AT, Fault::Byte, || archive.read_start(0, 1));
            for selection in [None, Some(Selection { indices: [0].into(), base: String::new() })] {
                for conflict in [Conflict::Overwrite, Conflict::KeepBoth] {
                    let place = if conflict == Conflict::Overwrite { "out/a" } else { "out/a (2)" };
                    let extract = || {
                        dir.clear();
                        dir.write("out/a", b"prior");
                        let options = ExtractOptions { conflict, layout: Layout::Flat, selection: selection.clone(), ..ExtractOptions::smart(&dir.0.join("out")) };
                        extract(&archive, &options, &Arc::default())
                    };
                    assert_eq!(look().unwrap(), b"\x27irst");
                    let outcome = extract().unwrap();
                    assert!(outcome.is_complete() && outcome.hold().is_ok() && dir.read(place) == b"first", "{outcome:?}");
                    // More than once, and also if nobody wanted to have the rest of it.
                    assert!(look().unwrap()[0] == 0x27 && peek().unwrap()[0] == 0x27);
                    assert!(extract().unwrap().is_complete() && dir.read(place) == b"first");
                    // If it is wrong the next time as well, that is noticed, and then once more it is right.
                    assert_eq!(look().unwrap()[0], 0x27);
                    let outcome = with_fault(AT, Fault::Byte, extract);
                    assert!(!outcome.is_ok_and(|outcome| outcome.is_complete()) && dir.read("out/a") == b"prior");
                    assert!(extract().unwrap().is_complete() && dir.read(place) == b"first");
                }
            }
            assert_eq!(look().unwrap()[0], 0x27);
            assert_eq!((archive.read(0, 8).unwrap(), test(&archive, &Arc::default())), (b"first".to_vec(), Ok(Vec::new())));
        });
    }

    /// What follows the compressed data is no part of the tar, so the tar can be the same and there is more all the same.
    #[test]
    fn what_has_come_behind_the_end_is_noticed() {
        let dir = Folder::new("behind");
        both_ways(|_| {
            let whole = tar(&[("a", &numbers(5 << 20), "")], 0);
            let (first, second) = whole.split_at(3 << 20);
            let change = |path: &Path, data: &[u8]| {
                let time = path.metadata().unwrap().modified().unwrap();
                let mut file = fs::File::options().write(true).open(path).unwrap();
                file.write_all(data).unwrap();
                file.set_modified(time).unwrap();
            };
            // Also a single tar in two parts.
            for packed in [gzip(&whole), [gzip(first), gzip(second)].concat()] {
                let with = |last: u8| [&packed[..], &[0; 511], &[last]].concat();
                for (before, after) in [(0, b'x'), (b'x', 0)] {
                    let path = dir.write("a.tar.gz", &with(before));
                    let info = open(&path).info.clone();
                    assert_eq!(info.has_more, before != 0);
                    let again = || Archive::reopen(&info, None, &Arc::default());
                    assert!(test(&again().unwrap(), &Arc::default()).unwrap().len() == info.has_more as usize);
                    change(&path, &with(after));
                    assert_eq!(again().err(), Some(Error::Changed));
                    assert_eq!(open(&path).info.has_more, after != 0);
                    change(&path, &with(before));
                    assert_eq!(dir.extract(&again().unwrap(), Conflict::KeepBoth, &Arc::default()).unwrap().has_more, before != 0);
                    dir.clear();
                }
                let info = open(&dir.write("a.tar.gz", &packed)).info.clone();
                assert!(!info.has_more && Archive::reopen(&info, None, &Arc::default()).is_ok());
            }
        });
    }

    /// While everything is read, somebody can put other files where the ones were that are to be replaced.
    #[test]
    fn only_what_was_there_is_replaced() {
        let dir = Folder::new("another");
        both_ways(|_| {
            let film = numbers(5 << 20);
            let archive = open(&dir.write("a.tar.gz", &gzip(&tar(&[("a", b"fresh", ""), ("film", &film, ""), ("link", b"", "a")], 0))));
            for name in ["a", "link"] {
                for is_moved in [true, false] {
                    dir.clear();
                    dir.write("out/a", b"prior");
                    dir.write("out/link", b"prior");
                    dir.write("saved", b"saved");
                    let (saved, place) = (dir.0.join("saved"), dir.0.join("out").join(name));
                    let save = move |_, packed| {
                        if is_moved { fs::rename(&saved, &place).unwrap() } else { fs::write(&place, "saved").unwrap() }
                        packed
                    };
                    let outcome = with_change(save, || dir.extract(&archive, Conflict::Overwrite, &Arc::default())).unwrap();
                    let other = format!("{name} (2)");
                    assert!(outcome.is_complete() && outcome.files == 3 && outcome.hold().is_ok(), "{outcome:?}");
                    assert_eq!(dir.out_names(), if name == "a" { ["a", "a (2)", "film", "link"] } else { ["a", "film", "link", "link (2)"] });
                    let expected = |file: &str| if file == name { b"saved" } else { b"fresh" };
                    assert_eq!((dir.read("out/a").as_slice(), dir.read("out/link").as_slice()), (&expected("a")[..], &expected("link")[..]));
                    assert_eq!(dir.read(&format!("out/{other}")), b"fresh");
                }
            }
        });
    }

    /// There is a first reason for everything, and that is the one to tell.
    #[test]
    fn errors_stay_what_they_are() {
        let dir = Folder::new("errors");
        both_ways(|_| {
            let data = gzip(&tar(&[("a", &numbers(5 << 20), "")], 0));
            let path = dir.write("a.tar.gz", &data);
            let info = open(&path).info.clone();
            let again = |info: &Arc<ArchiveInfo>, control: &Arc<Control>| Archive::reopen(info, None, control).err();
            for at in [0, 1000, 3 << 20, data.len() as u64 - 3] {
                for work in [&|control: &Arc<Control>| again(&info, control) as Option<Error>, &|control: &Arc<Control>| open_with(&path, control).err()] as [&dyn Fn(&Arc<Control>) -> Option<Error>; 2] {
                    assert_eq!(with_fault(at, Fault::Byte, || work(&Arc::default())), Some(Error::Corrupt), "{at}");
                    let error = with_fault(at, Fault::Unreadable, || work(&Arc::default()));
                    assert_eq!(error, Some(cannot_read(&path, &io::Error::from_raw_os_error(UNREADABLE))), "{at}");
                    let control = Arc::new(Control::default());
                    assert_eq!(with_fault(at, Fault::Cancel(control.clone()), || work(&control)), Some(Error::Cancelled), "{at}");
                }
            }
            // Nothing of that was remembered.
            assert_eq!(again(&info, &Arc::default()), None);

            // What is no tar is still good for something.
            let plain = open_with(&dir.write("b.tar.gz", &gzip(&numbers(5 << 20))), &Arc::default()).unwrap();
            assert!(!plain.is_streamed() && plain.info.is_single_stream() && plain.info.items.len() == 1 && !plain.info.has_more);
        });
    }

    /// Also for a tar that has been unpacked already.
    #[test]
    fn only_something_else_is_no_tar() {
        let look = |data: Vec<u8>, fault: Option<Fault>, control: &Arc<Control>, failure: Failure| {
            let source: Arc<dyn ReadAt> = packed(data, 0).1;
            let source = fault.map_or(source.clone(), |fault| Arc::new(Faulty { source, at: 700, fault }));
            let options = OpenOptions { control: control.clone(), ..Default::default() };
            open_tar(&source, Path::new("a.tar.gz"), &options, &failure).map(|tar| tar.is_some())
        };
        let good = || tar(&[("a", b"a", "")], 0);
        let control = Arc::default();
        assert_eq!(look(good(), None, &control, Failure::default()), Ok(true));
        assert_eq!(look(numbers(5000), None, &control, Failure::default()), Ok(false));
        let unreadable = Error::Other(crate::error::os_message(&io::Error::from_raw_os_error(UNREADABLE)));
        assert_eq!(look(good(), Some(Fault::Unreadable), &control, Failure::default()), Err(unreadable));
        // Whatever 7-Zip makes of it, the source knows better.
        for data in [good(), numbers(5000)] {
            let failure = Failure::default();
            let _ = failure.raise(Error::OutOfMemory);
            assert_eq!(look(data, None, &control, failure), Err(Error::OutOfMemory));
        }
        assert_eq!(look(good(), Some(Fault::Cancel(control.clone())), &control, Failure::default()), Err(Error::Cancelled));
    }

    #[test]
    fn nobody_keeps_working_after_a_part_was_read() {
        let dir = Folder::new("rest");
        both_ways(|_| {
            let film = numbers(7 << 20);
            let archive = open(&dir.write("a.tar.gz", &gzip(&tar(&[("a", b"first", ""), ("film", &film, "")], 0))));
            let stream = archive.stream().unwrap().clone();
            assert!(stream.is_resting());
            // Whoever decompresses is the only one who has this. As soon as nobody has it any more, the thread is gone.
            let last = Arc::new(Mutex::new(std::sync::Weak::<Faulty>::new()));
            let starts = Arc::new(AtomicU64::new(0));
            let (own, count) = (last.clone(), starts.clone());
            let watch = move |_, packed: Packed| {
                let source = Arc::new(Faulty { source: packed.source.clone(), at: u64::MAX, fault: Fault::Byte });
                *lock(&own) = Arc::downgrade(&source);
                count.fetch_add(1, Ordering::Relaxed);
                Packed { source, ..packed }
            };
            with_change(watch, || {
                let is_quiet = || stream.is_resting() && lock(&last).upgrade().is_none();
                for index in [0, 1, 0] {
                    let expected = if index == 0 { b"first".as_slice() } else { &film };
                    let start = archive.read_start(index, 1).unwrap();
                    assert!(expected.starts_with(&start) && !start.is_empty() && is_quiet(), "{index}");
                }
                assert!(archive.read(1, 8 << 20).unwrap() == film && is_quiet());
                // Too much of it, a job that is cancelled, and a whole one.
                assert!(archive.read(1, 100).is_err() && is_quiet());
                let control = Arc::new(Control::default());
                control.cancel();
                assert_eq!(archive.read_each(&[0, 1], 100, control, |_, _| ()), Err(Error::Cancelled));
                assert!(is_quiet());
                assert!(test(&archive, &Arc::default()).unwrap().is_empty() && is_quiet());
                let again = Archive::reopen(&archive.info, None, &Arc::default()).unwrap();
                assert!(again.stream().unwrap().is_resting() && is_quiet());
                assert_eq!(again.read(0, 10).unwrap(), b"first");
                assert!(is_quiet());
            });
            assert!(starts.load(Ordering::Relaxed) >= 7);
        });
    }

    /// The codec gives up at the end, and 7-Zip begins again.
    #[test]
    fn progress_does_not_go_back() {
        let dir = Folder::new("progress");
        let data = gzip(&tar(&[("a", &numbers(7 << 20), "")], 0));
        let path = dir.write("a.tar.gz", &data);
        with_codec(|| {
            let steps = Arc::new(Mutex::new(Vec::new()));
            let own = steps.clone();
            let options = OpenOptions { streaming: true, on_progress: Some(Arc::new(move |done, total| lock(&own).push((done, total)))), ..Default::default() };
            let last = data.len() as u64 - 6;
            let only_once = move |start, packed: Packed| match start {
                1 => Packed { source: Arc::new(Faulty { source: packed.source.clone(), at: last, fault: Fault::Byte }), ..packed },
                _ => packed,
            };
            let archive = with_change(only_once, || Archive::open(&path, &options)).unwrap();
            assert!(!archive.stream().unwrap().is_with_codec());
            let steps = lock(&steps);
            // Both of them have reported.
            assert!(steps.len() > 10 && steps.is_sorted() && steps.iter().all(|(done, total)| done <= total && *total == data.len() as u64), "{steps:?}");
        });
    }
}
