//! Writes new ZIP files on several processors at once. The compression itself is that of the [`crate::codec`], or of 7z.dll
//! if there is none or if the archive is to be as small as possible.
//!
//! 7-Zip compresses every file on a single processor. Here, large files are cut into pieces that become one Deflate stream
//! again, so that every program can read them. What nothing is gained from is stored as it is.
//!
//! Whoever is free takes the next piece of work, and everything gets into the archive in the order it was taken in. Nobody
//! runs far ahead of that, so there is never more than a few pieces per processor in memory. Only there, one after the other, they
//! are also encrypted: where a piece begins in its file is not known before.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::codec::{Codec, Deflater};
use crate::crc::Crc;
use crate::create::{is_compressed, Source, Sum, Taken, Watch};
use crate::error::{os_message, Error, Result};
use crate::extract::{Problem, Progress};
use crate::identity::{self, Identity};
use crate::platform::file::{self, Stamp};
use crate::platform::time;
use crate::sevenzip::*;
use crate::streams::{hresult_from_io, lock, Control, Failure};
use crate::util;
use crate::zipcrypt::Cipher;

/// Larger files are cut into pieces of this size. Looking back only 32 KB, Deflate loses next to nothing at the borders,
/// while 1 MiB keeps peak memory around 70–80 MB on high-core CPUs and improves L3 cache locality.
const CHUNK: usize = 1 << 20;
/// So far does Deflate look back. The codec can do that beyond the beginning of a piece.
const WINDOW: usize = 32 << 10;
/// So much of a file tells whether compressing it is worth it.
const SAMPLE: usize = 1 << 20;
/// The same, but taken from the beginning, the middle and the end. Together they are no more than the one above.
const PART: usize = SAMPLE / 3;
/// Smaller files are not worth asking.
const SAMPLED: usize = 256 << 10;
/// Up to this size, a disk that has to move its head reads a file at once instead of piece by piece. Then the middle and the end are
/// there without looking for them.
const AT_ONCE: u64 = 4 << 20;
// The next piece looks back into a single one, and what is taken from the beginning of a file has to be in the first one.
const _: () = assert!(CHUNK >= WINDOW && CHUNK >= PART && CHUNK >= SAMPLED);
/// The first and the last level of 7-Zip. The last one takes ten times as long or more, for whatever it gets.
const FASTEST: u32 = 1;
const SLOWEST: u32 = 9;
/// Small files are handed out together, because most of them are done in no time.
const BATCH: usize = 32;
/// So many read small files at once from a disk that has to move its head. While one waits for the disk or for a virus scanner, which looks
/// into every file as it is opened, the others get on. Large files are still read by one alone.
const HEAD_READERS: usize = 4;
/// So many read at once from another computer, however many processors there are here. This is a careful guess that has yet to be measured.
const REMOTE_READERS: usize = 4;
/// Every compressor needs a few megabytes for itself, besides the pieces that it works on.
const WORKER_MEMORY: u64 = 32 << 20;

pub(crate) struct Settings {
    /// As 7-Zip counts them. With 0, everything is stored.
    pub level: u32,
    /// Compresses instead of 7-Zip. It does not care about the word size.
    pub codec: Option<&'static Codec>,
    pub word_size: Option<u32>,
    /// Stores what is compressed already, without trying anything else.
    pub auto: bool,
    /// Tells when files were created and opened as well.
    pub all_times: bool,
    /// Encrypts all files. It has to be one without a [`crate::create::PasswordProblem`].
    pub password: Option<String>,
    pub threads: usize,
    /// The files are on a disk that has to move its head for each of them, so large ones are read one after the other.
    pub one_reader: bool,
    /// How many may read at the same time, see [`readers_for`].
    pub readers: usize,
}

/// How many may read at the same time from where the files are. If they are in several places, the slowest one decides.
pub(crate) fn readers_for(has_head: bool, is_remote: bool) -> usize {
    [(has_head, HEAD_READERS), (is_remote, REMOTE_READERS)].into_iter().filter(|(is_there, _)| *is_there).map(|(_, most)| most).min().unwrap_or(usize::MAX)
}

impl Settings {
    /// How many can work at the same time without filling the memory.
    pub fn threads_for(wanted: Option<u32>) -> usize {
        let cpus = util::cpu_count();
        let wanted = wanted.map_or(cpus, |threads| (threads as usize).min(cpus));
        wanted.min((util::memory().1 / 2 / WORKER_MEMORY) as usize).max(1)
    }

    /// Whether it makes sense to try to compress a file at all.
    pub fn is_tried(&self, name: &str, size: u64) -> bool {
        self.level > 0 && size > 0 && !(self.auto && is_compressed(name, size))
    }
}

/// Where the archive goes.
pub(crate) trait Output {
    fn write_at(&mut self, data: &[u8], position: u64) -> Result<()>;
}

#[derive(Default)]
pub(crate) struct Finished {
    /// By the position of the source.
    pub taken: HashMap<u32, Taken>,
    /// Files that could not be opened. They are not in the archive.
    pub unreadable: Vec<Problem>,
}

/// Whether the engine can do what is needed here without the codec.
pub(crate) fn is_possible() -> bool {
    Library::get().is_ok_and(|library| library.create_encoder(method_id::DEFLATE).is_ok())
}

pub(crate) fn write(sources: &[&Source], settings: &Settings, output: &mut dyn Output, progress: &Progress) -> Result<Finished> {
    let job = Job {
        sources,
        settings,
        progress,
        window: settings.threads as u64 + 2,
        feed: Mutex::default(),
        state: Mutex::default(),
        changed: Condvar::new(),
        failure: Failure::default(),
        seats: Seats::new(settings.readers),
    };
    let mut archive = Archive {
        output: Buffered { output, data: Vec::new(), start: 0 },
        sources,
        all_times: settings.all_times,
        all: Vec::new(),
        current: None,
        room: Vec::new(),
        finished: Finished::default(),
        progress,
    };
    std::thread::scope(|scope| {
        // Short of memory, Windows may give fewer threads than that.
        let start = |_: &usize| std::thread::Builder::new().spawn_scoped(scope, || job.guard(|| job.work())).is_ok();
        let started = if settings.threads > 1 { (0..settings.threads).filter(start).count() } else { 0 };
        job.guard(|| if started > 0 { job.collect(&mut archive) } else { job.work_alone(&mut archive) });
    });
    if let Some(error) = job.failure.take() {
        return Err(error);
    }
    archive.finish()
}

// ---- handing out the work ----

struct Job<'a> {
    sources: &'a [&'a Source],
    settings: &'a Settings,
    progress: &'a Progress,
    /// So many pieces of work can be on their way at once.
    window: u64,
    /// Whoever wants both this and the state takes this one first.
    feed: Mutex<Feed<'a>>,
    state: Mutex<State>,
    changed: Condvar,
    failure: Failure,
    seats: Seats,
}

/// Lets only so many read at the same time. Nobody waits for anything else while having a seat.
struct Seats {
    all: usize,
    free: Mutex<usize>,
    left: Condvar,
}

struct Seat<'a> {
    seats: &'a Seats,
    count: usize,
}

impl Seats {
    fn new(all: usize) -> Seats {
        let all = all.max(1);
        Seats { all, free: Mutex::new(all), left: Condvar::new() }
    }

    fn one(&self) -> Seat<'_> {
        self.take(1)
    }

    /// Nobody else reads until this one is given back.
    fn every(&self) -> Seat<'_> {
        self.take(self.all)
    }

    fn take(&self, count: usize) -> Seat<'_> {
        let mut free = lock(&self.free);
        while *free < count {
            free = self.left.wait(free).unwrap_or_else(PoisonError::into_inner);
        }
        *free -= count;
        Seat { seats: self, count }
    }
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        *lock(&self.seats.free) += self.count;
        self.seats.left.notify_all();
    }
}

#[derive(Default)]
struct Feed<'a> {
    /// The next source.
    at: usize,
    /// How much work has been handed out.
    handed_out: u64,
    /// The file that is being cut into pieces, and the next one of them.
    large: Option<(Arc<Large<'a>>, u64)>,
}

#[derive(Default)]
struct State {
    /// What is ready for the archive, by the number of the work. `true` if that is all of it.
    ready: HashMap<u64, (Vec<Part>, bool)>,
    /// How much work is in the archive already, or about to be.
    collected: u64,
    /// How much work there is, once that is clear.
    total: Option<u64>,
    stopped: bool,
}

/// A file that is open for reading.
struct Opened<'a> {
    index: usize,
    source: &'a Source,
    file: File,
    size: u64,
    identity: Option<Identity>,
    times: Times,
    watch: Arc<Watch>,
}

struct Large<'a> {
    opened: Opened<'a>,
    /// Whether to compress it. Whoever has the first piece finds out.
    choice: OnceLock<bool>,
    /// How the pieces end that others are waiting for, by the number of the piece. Reading that from the file once more could
    /// lead to something else if somebody is writing to it, and then nobody could unpack the next piece.
    ends: Mutex<HashMap<u64, Vec<u8>>>,
    /// All of it, if it was read at once.
    pieces: OnceLock<Vec<Arc<Vec<u8>>>>,
}

impl Large<'_> {
    fn chunks(&self) -> u64 {
        self.opened.size.div_ceil(CHUNK as u64).max(1)
    }

    fn read(&self, number: u64) -> Result<Arc<Vec<u8>>> {
        match self.pieces.get() {
            Some(pieces) => Ok(pieces[number as usize].clone()),
            None => self.opened.read(number * CHUNK as u64, CHUNK),
        }
    }

    fn read_at_once(&self) -> Result<()> {
        let pieces = (0..self.chunks()).map(|number| self.read(number)).collect::<Result<_>>()?;
        let _ = self.pieces.set(pieces);
        Ok(())
    }
}

/// Up to so many bytes from somewhere in a file, of which there are all pieces.
fn part_of(pieces: &[Arc<Vec<u8>>], offset: u64, most: usize) -> Vec<u8> {
    let (first, start) = ((offset / CHUNK as u64) as usize, (offset % CHUNK as u64) as usize);
    let mut part = Vec::with_capacity(most);
    for (i, piece) in pieces.iter().skip(first).enumerate() {
        let piece = piece.get(if i == 0 { start } else { 0 }..).unwrap_or_default();
        part.extend_from_slice(&piece[..piece.len().min(most - part.len())]);
    }
    part
}

enum Work<'a> {
    Batch(Range<usize>),
    Unreadable(Problem),
    /// With the data if it was read already while it was this one's turn.
    Chunk(Arc<Large<'a>>, u64, Option<Arc<Vec<u8>>>),
}

enum Loaded<'a> {
    Folder(usize),
    Unreadable(Problem),
    Whole(Opened<'a>, Arc<Vec<u8>>),
    /// It has grown since it was looked at first.
    Grown(Opened<'a>),
}

/// What gets into the archive, one after the other.
enum Part {
    Folder(usize),
    Unreadable(Problem),
    Begin(Entry),
    Data { data: Arc<Vec<u8>>, crc: u32, length: u64 },
    End,
}

struct Entry {
    index: usize,
    size: u64,
    identity: Option<Identity>,
    times: Times,
    watch: Arc<Watch>,
    compressed: bool,
    cipher: Option<Cipher>,
}

#[derive(Clone, Copy, Default)]
struct Times {
    created: u64,
    accessed: u64,
    modified: u64,
}

impl Opened<'_> {
    /// Less than asked for if the file has become shorter.
    fn read(&self, offset: u64, most: usize) -> Result<Arc<Vec<u8>>> {
        let wanted = self.size.saturating_sub(offset).min(most as u64) as usize;
        let mut data = util::try_vec(wanted).ok_or(Error::OutOfMemory)?;
        let mut filled = 0;
        while filled < wanted {
            match file::read_at(&self.file, &mut data[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::from_hresult(hresult_from_io(&e))),
            }
        }
        data.truncate(filled);
        // Others may be reading the rest of it. Whoever is the last one sees whatever has happened to it, and only after that the end of
        // the file gets into the archive.
        self.watch.look(&self.file);
        Ok(Arc::new(data))
    }
}

impl<'a> Job<'a> {
    /// Tells everybody if something goes wrong, so that nobody waits for what never comes.
    fn guard(&self, work: impl FnOnce() -> Result<()>) {
        if self.failure.guard(work) != S_OK {
            lock(&self.state).stopped = true;
            self.changed.notify_all();
        }
    }

    fn wait<'g>(&self, state: MutexGuard<'g, State>) -> MutexGuard<'g, State> {
        self.changed.wait(state).unwrap_or_else(PoisonError::into_inner)
    }

    fn proceed(&self) -> Result<()> {
        if self.progress.control.proceed() { Ok(()) } else { Err(Error::Cancelled) }
    }

    fn work(&self) -> Result<()> {
        let mut packer = Packer { seats: Some(&self.seats), ..Packer::new(self.settings, &self.progress.control) };
        while let Some((number, work)) = self.next()? {
            self.run(work, &mut packer, &mut |parts, is_last| Ok(self.deliver(number, parts, is_last)))?;
        }
        Ok(())
    }

    /// For a single thread, or when Windows does not give any others.
    fn work_alone(&self, archive: &mut Archive) -> Result<()> {
        let mut packer = Packer { seats: Some(&self.seats), ..Packer::new(self.settings, &self.progress.control) };
        while let Some((_, work)) = self.next()? {
            self.run(work, &mut packer, &mut |parts, _| archive.add(parts).map(|_| true))?;
            lock(&self.state).collected += 1;
        }
        Ok(())
    }

    /// Puts everything into the archive in the right order.
    fn collect(&self, archive: &mut Archive) -> Result<()> {
        loop {
            let parts = {
                let mut state = lock(&self.state);
                loop {
                    if state.stopped || state.total == Some(state.collected) {
                        return Ok(());
                    }
                    let number = state.collected;
                    if let Some((parts, is_last)) = state.ready.remove(&number) {
                        state.collected += is_last as u64;
                        break parts;
                    }
                    state = self.wait(state);
                }
            };
            self.changed.notify_all();
            self.proceed()?;
            archive.add(parts)?;
        }
    }

    /// False if there is no need to carry on.
    fn deliver(&self, number: u64, parts: Vec<Part>, is_last: bool) -> bool {
        let mut state = lock(&self.state);
        // What comes in several parts could be of any length, so it waits for its turn.
        while !state.stopped && (!is_last && state.collected != number || state.ready.contains_key(&number)) {
            state = self.wait(state);
        }
        if state.stopped {
            return false;
        }
        state.ready.insert(number, (parts, is_last));
        drop(state);
        self.changed.notify_all();
        true
    }

    /// Waits until there is room for more. `None` when everything is handed out, or if something has gone wrong.
    fn next(&self) -> Result<Option<(u64, Work<'a>)>> {
        self.proceed()?;
        let mut feed = lock(&self.feed);
        let mut state = lock(&self.state);
        while !state.stopped && feed.handed_out - state.collected >= self.window {
            state = self.wait(state);
        }
        if state.stopped {
            return Ok(None);
        }
        if feed.large.is_none() && feed.at == self.sources.len() {
            state.total = Some(feed.handed_out);
            drop(state);
            self.changed.notify_all();
            return Ok(None);
        }
        drop(state);
        let mut work = self.take(&mut feed);
        // As long as this one holds on to the feed and to every seat, nobody else reads anything.
        if let (true, Work::Chunk(large, number, data)) = (self.settings.one_reader, &mut work) {
            let _seats = self.seats.every();
            let Opened { source, size, .. } = &large.opened;
            if *number == 0 && *size <= AT_ONCE && self.settings.auto && self.settings.is_tried(&source.name, *size) {
                large.read_at_once()?;
            }
            *data = Some(large.read(*number)?);
        }
        let number = feed.handed_out;
        feed.handed_out += 1;
        Ok(Some((number, work)))
    }

    fn take(&self, feed: &mut Feed<'a>) -> Work<'a> {
        let (large, number) = match feed.large.take() {
            Some(next) => next,
            None if self.sources[feed.at].size > CHUNK as u64 => {
                feed.at += 1;
                let _seat = self.seats.one();
                match self.open(feed.at - 1) {
                    Ok(opened) => (Arc::new(Large { opened, choice: OnceLock::new(), ends: Mutex::default(), pieces: OnceLock::new() }), 0),
                    Err(problem) => return Work::Unreadable(problem),
                }
            }
            None => {
                let start = feed.at;
                let mut bytes = 0;
                while let Some(source) = self.sources.get(feed.at).filter(|_| feed.at - start < BATCH) {
                    bytes += source.size;
                    if bytes > CHUNK as u64 {
                        break;
                    }
                    feed.at += 1;
                }
                return Work::Batch(start..feed.at);
            }
        };
        if number + 1 < large.chunks() {
            feed.large = Some((large.clone(), number + 1));
        }
        Work::Chunk(large, number, None)
    }

    /// Files in use elsewhere can often still be read, so this shares as much as possible.
    fn open(&self, index: usize) -> std::result::Result<Opened<'a>, Problem> {
        let source = self.sources[index];
        let name = &source.name;
        self.progress.set_current(name.rsplit('\\').next().unwrap_or(name));
        let opened = File::open(&source.path).and_then(|file| {
            // The list of a folder can be out of date, but not this.
            let meta = file.metadata()?;
            let Stamp { created, accessed, modified, .. } = Stamp::of(&meta);
            let times = Times { created, accessed, modified };
            let opened = Opened { index, source, size: meta.len(), identity: Identity::of_known(&file, &meta).ok(), times, watch: Arc::new(Watch::new(&meta)), file };
            identity::meanwhile(&source.path);
            Ok(opened)
        });
        opened.map_err(|e| {
            self.progress.done.fetch_add(source.size, Ordering::Relaxed);
            Problem { path: source.path.to_string_lossy().into_owned(), reason: os_message(&e) }
        })
    }

    /// How a file begins in the archive. Making the keys for it takes longer than compressing a small file, so that is not left to
    /// the only one who writes.
    fn begin(&self, opened: &Opened, compressed: bool) -> Result<Part> {
        let cipher = self.settings.password.as_deref().map(Cipher::new).transpose()?;
        Ok(Part::Begin(Entry { index: opened.index, size: opened.size, identity: opened.identity, times: opened.times, watch: opened.watch.clone(), compressed, cipher }))
    }

    fn load(&self, range: Range<usize>) -> Result<Vec<Loaded<'a>>> {
        let _seat = self.seats.one();
        let load = |index: usize| {
            if self.sources[index].is_dir {
                return Ok(Loaded::Folder(index));
            }
            if self.progress.control.is_cancelled() {
                return Err(Error::Cancelled);
            }
            Ok(match self.open(index) {
                Err(problem) => Loaded::Unreadable(problem),
                Ok(opened) if opened.size > CHUNK as u64 => Loaded::Grown(opened),
                Ok(opened) => {
                    let data = opened.read(0, CHUNK)?;
                    Loaded::Whole(opened, data)
                }
            })
        };
        range.map(load).collect()
    }

    /// Hands over what comes of it in one or more steps, until `emit` says that nobody wants any more.
    fn run(&self, work: Work, packer: &mut Packer, emit: &mut dyn FnMut(Vec<Part>, bool) -> Result<bool>) -> Result<()> {
        let done = |bytes: usize| self.progress.done.fetch_add(bytes as u64, Ordering::Relaxed);
        let loaded = match work {
            Work::Batch(range) => self.load(range)?,
            Work::Unreadable(problem) => vec![Loaded::Unreadable(problem)],
            Work::Chunk(large, number, data) => {
                let data = match data {
                    Some(data) => data,
                    None => {
                        let _seat = self.seats.one();
                        large.read(number)?
                    }
                };
                if number == 0 {
                    let _ = large.choice.set(packer.is_worth_it(&large.opened, &data, large.pieces.get().map(Vec::as_slice))?);
                    self.tell();
                }
                let Some(compressed) = self.wait_for(|| large.choice.get().copied()) else { return Ok(()) };
                let is_last = number + 1 == large.chunks();
                let mut before = Vec::new();
                if compressed && self.settings.codec.is_some() {
                    // This one comes first, so that nobody has to wait for more than reading.
                    if !is_last {
                        lock(&large.ends).insert(number, end_of(&data).to_vec());
                        self.tell();
                    }
                    if number > 0 {
                        let Some(end) = self.wait_for(|| lock(&large.ends).remove(&(number - 1))) else { return Ok(()) };
                        before = end;
                    }
                }
                let mut parts = Vec::new();
                if number == 0 {
                    parts.push(self.begin(&large.opened, compressed)?);
                }
                parts.push(packer.pack_chunk(&before, &data, compressed, is_last)?);
                if is_last {
                    parts.push(Part::End);
                }
                done(data.len());
                return emit(parts, true).map(drop);
            }
        };
        let mut parts = Vec::with_capacity(loaded.len() * 3);
        for item in loaded {
            match item {
                Loaded::Folder(index) => parts.push(Part::Folder(index)),
                Loaded::Unreadable(problem) => parts.push(Part::Unreadable(problem)),
                Loaded::Whole(opened, data) => {
                    let packed = packer.pack_whole(&opened, &data)?;
                    parts.push(self.begin(&opened, packed.is_some())?);
                    parts.push(Part::Data { crc: sum_of(&data), length: data.len() as u64, data: packed.unwrap_or_else(|| data.clone()) });
                    parts.push(Part::End);
                    done(data.len());
                }
                // Nobody knows by how much, so it goes into the archive piece by piece.
                Loaded::Grown(opened) => {
                    let (mut compressed, mut before) = (true, Vec::new());
                    let count = opened.size.div_ceil(CHUNK as u64);
                    for number in 0..count {
                        self.proceed()?;
                        let data = {
                            let _seat = if self.settings.one_reader { self.seats.every() } else { self.seats.one() };
                            opened.read(number * CHUNK as u64, CHUNK)?
                        };
                        if number == 0 {
                            compressed = packer.is_worth_it(&opened, &data, None)?;
                            parts.push(self.begin(&opened, compressed)?);
                        }
                        parts.push(packer.pack_chunk(&before, &data, compressed, number + 1 == count)?);
                        before = end_of(&data).to_vec();
                        done(data.len());
                        if !emit(std::mem::take(&mut parts), false)? {
                            return Ok(());
                        }
                    }
                    parts.push(Part::End);
                }
            }
        }
        emit(parts, true).map(drop)
    }

    /// Waits for something that another one finds out, who then has to [`Job::tell`]. `None` if something has gone wrong
    /// there.
    fn wait_for<T>(&self, look: impl Fn() -> Option<T>) -> Option<T> {
        let mut state = lock(&self.state);
        loop {
            match look() {
                None if state.stopped => return None,
                None => state = self.wait(state),
                found => return found,
            }
        }
    }

    fn tell(&self) {
        // Between looking and waiting, the others must not miss this.
        drop(lock(&self.state));
        self.changed.notify_all();
    }
}

/// As much of it as the next piece can look back to.
fn end_of(data: &[u8]) -> &[u8] {
    &data[data.len().saturating_sub(WINDOW)..]
}

fn sum_of(data: &[u8]) -> u32 {
    let mut crc = Crc::default();
    crc.update(data);
    crc.value()
}

// ---- compressing ----

struct Packer<'a> {
    settings: &'a Settings,
    control: &'a Arc<Control>,
    /// Only when there is something to compress. It is used again and again.
    encoder: Option<ICompressCoder>,
    /// One at its fastest, which looks whether that one is worth its time.
    scout: Option<ICompressCoder>,
    /// The same for the codec, with room for what comes out of it.
    deflater: Option<(Deflater, Vec<u8>)>,
    /// For looking into the middle and the end of a file.
    seats: Option<&'a Seats>,
}

/// The level of the codec for one of 7-Zip. Its first one is hardly faster than the second, and what comes out of it is much
/// larger. The fifth gets about as far as the third of 7-Zip.
fn codec_level(level: u32) -> i32 {
    match level {
        0..=2 => 2,
        3..=4 => 5,
        5..=6 => 6,
        level => level.min(9) as i32,
    }
}

impl<'a> Packer<'a> {
    fn new(settings: &'a Settings, control: &'a Arc<Control>) -> Self {
        Packer { settings, control, encoder: None, scout: None, deflater: None, seats: None }
    }

    /// How large the result may be for a file of this size.
    fn limit(&self, size: usize) -> usize {
        // Saving less than two percent is not worth the time that it takes to extract that.
        if self.settings.auto && size >= SAMPLED { size - size.div_ceil(50) } else { size.saturating_sub(1) }
    }

    /// For a file that is cut into pieces, of which this is the first one. The others are only there if all of them were read at
    /// once.
    fn is_worth_it(&mut self, opened: &Opened, first: &Arc<Vec<u8>>, pieces: Option<&[Arc<Vec<u8>>]>) -> Result<bool> {
        let is_tried = self.settings.is_tried(&opened.source.name, opened.size);
        if !is_tried || !self.settings.auto {
            return Ok(is_tried);
        }
        // To look anywhere else, the disk would have to move its head there and back.
        if self.settings.one_reader && opened.size > AT_ONCE {
            let sample = first.len().min(SAMPLE);
            return Ok(sample > 0 && self.pack(&[], first, 0..sample, true, self.limit(sample))?.is_some());
        }
        self.do_parts_shrink(opened, opened.size, first, pieces)
    }

    /// `None` if the file is better stored as it is.
    fn pack_whole(&mut self, opened: &Opened, data: &Arc<Vec<u8>>) -> Result<Option<Arc<Vec<u8>>>> {
        let size = data.len();
        if !self.settings.is_tried(&opened.source.name, size as u64) || self.settings.auto && size > SAMPLE && !self.do_parts_shrink(opened, size as u64, data, None)? {
            return Ok(None);
        }
        Ok(self.pack(&[], data, 0..size, true, self.limit(size))?.map(Arc::new))
    }

    /// Tries the beginning, the middle and the end of a file that is larger than a sample. Often the beginning alone saves
    /// enough for all three of them, and then nobody has to look at the others. What is not in `first` is read, unless all pieces
    /// are there.
    fn do_parts_shrink(&mut self, opened: &Opened, size: u64, first: &Arc<Vec<u8>>, pieces: Option<&[Arc<Vec<u8>>]>) -> Result<bool> {
        let (mut total, mut saved) = (3 * PART, 0);
        let end = size.saturating_sub(PART as u64);
        for offset in [0, end / 2, end] {
            let (data, range) = if offset == 0 || offset + PART as u64 <= first.len() as u64 {
                (first.clone(), offset as usize..first.len().min(offset as usize + PART))
            } else {
                let data = match pieces {
                    Some(pieces) => Arc::new(part_of(pieces, offset, PART)),
                    None => {
                        let _seat = self.seats.map(Seats::one);
                        opened.read(offset, PART)?
                    }
                };
                let len = data.len();
                (data, 0..len)
            };
            // If the file has become shorter, what is missing does not count.
            let len = range.len();
            total -= PART - len;
            // What does not get any smaller can still be stored within the stream.
            saved += self.pack(&[], &data, range, true, len)?.map_or(0, |packed| len - packed.len());
            if saved > 0 && saved >= total - self.limit(total) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A piece of a file, and how the one before it ends. All of them but the last one end so that another one can follow.
    fn pack_chunk(&mut self, before: &[u8], data: &Arc<Vec<u8>>, compressed: bool, is_last: bool) -> Result<Part> {
        let (crc, length) = (sum_of(data), data.len() as u64);
        let packed = if compressed {
            Arc::new(self.pack(before, data, 0..data.len(), is_last, stored_size(data.len()))?.map_or_else(|| stored(data, is_last), Ok)?)
        } else {
            data.clone()
        };
        Ok(Part::Data { data: packed, crc, length })
    }

    /// This range of the data as a Deflate stream, or as a part of one that others can follow. `None` if it gets longer than
    /// `most`, or if there is nothing to gain.
    fn pack(&mut self, before: &[u8], data: &Arc<Vec<u8>>, range: Range<usize>, is_last: bool, most: usize) -> Result<Option<Vec<u8>>> {
        if let Some(codec) = self.settings.codec {
            if self.control.is_cancelled() {
                return Err(Error::Cancelled);
            }
            // If something is wrong with it, 7-Zip can still do it.
            if let Ok(packed) = self.deflate(codec, before, &data[range.clone()], is_last, most) {
                return Ok(packed);
            }
            self.deflater = None;
        }
        // What the fastest level cannot make any smaller, the slowest one hardly ever can: a film of 228 MB gets 88 bytes larger
        // this way. It only takes its time to find out.
        if self.settings.level >= SLOWEST && range.len() >= SAMPLED && self.encode(data, range.clone(), FASTEST)?.len() >= range.len() {
            return Ok(None);
        }
        let packed = self.encode(data, range, self.settings.level)?;
        let packed = if is_last { Some(packed) } else { open_end(packed) };
        Ok(packed.filter(|packed| packed.len() <= most))
    }

    fn deflate(&mut self, codec: &'static Codec, before: &[u8], data: &[u8], is_last: bool, most: usize) -> Result<Option<Vec<u8>>> {
        if self.deflater.is_none() {
            self.deflater = Some((codec.deflater(codec_level(self.settings.level))?, Vec::new()));
        }
        let (deflater, room) = self.deflater.as_mut().unwrap();
        // One byte has to be left over.
        if room.len() <= most {
            room.try_reserve_exact(most + 1 - room.len()).map_err(|_| Error::OutOfMemory)?;
            room.resize(most + 1, 0);
        }
        let Some(size) = deflater.compress(before, data, is_last, &mut room[..most + 1])? else { return Ok(None) };
        // Many of these are waiting for their turn at the same time, so they do not take more memory than they need.
        let mut packed = Vec::new();
        packed.try_reserve_exact(size).map_err(|_| Error::OutOfMemory)?;
        packed.extend_from_slice(&room[..size]);
        Ok(Some(packed))
    }

    /// This range of the data as a complete Deflate stream by 7-Zip. The level is the one that was asked for, or the fastest.
    fn encode(&mut self, data: &Arc<Vec<u8>>, range: Range<usize>, level: u32) -> Result<Vec<u8>> {
        let fail = |code: HRESULT| Error::from_hresult(code);
        let place = if level == self.settings.level { &mut self.encoder } else { &mut self.scout };
        if place.is_none() {
            let encoder = Library::get().map_err(Error::Other)?.create_encoder(method_id::DEFLATE).map_err(fail)?;
            let properties: ICompressSetCoderProperties = encoder.cast().map_err(|e| fail(e.code()))?;
            let mut ids = vec![coder_prop::LEVEL];
            let mut values = vec![PropVar::from_u32(level)];
            if let Some(word) = self.settings.word_size {
                ids.push(coder_prop::NUM_FAST_BYTES);
                values.push(PropVar::from_u32(word.clamp(3, 258)));
            }
            let code = unsafe { properties.SetCoderProperties(ids.as_ptr(), values.as_ptr(), ids.len() as u32) };
            if code != S_OK {
                return Err(fail(code));
            }
            *place = Some(encoder);
        }
        let encoder = place.as_ref().unwrap();
        let packed = Arc::new(Mutex::new(Vec::new()));
        // 7-Zip does not care how much it is told to read. It stops where the stream ends.
        let input = ISequentialInStream::from(ChunkReader { data: data.clone(), end: range.end, at: AtomicUsize::new(range.start), control: self.control.clone() });
        let output = ISequentialOutStream::from(ChunkWriter { data: packed.clone() });
        let code = unsafe { encoder.Code(input.as_raw(), output.as_raw(), std::ptr::null(), std::ptr::null(), std::ptr::null_mut()) };
        if code != S_OK {
            // What it was used for last is still in there somewhere.
            *place = None;
            return Err(if self.control.is_cancelled() { Error::Cancelled } else { fail(code) });
        }
        let packed = std::mem::take(&mut *lock(&packed));
        Ok(packed)
    }
}

/// A piece or some of it, as if there was nothing around it.
#[implement(ISequentialInStream)]
struct ChunkReader {
    data: Arc<Vec<u8>>,
    end: usize,
    at: AtomicUsize,
    control: Arc<Control>,
}

impl ISequentialInStream_Impl for ChunkReader_Impl {
    unsafe fn Read(&self, data: *mut c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if size > 0 && data.is_null() {
            return E_POINTER;
        }
        if self.control.is_cancelled() {
            return E_ABORT;
        }
        let at = self.at.load(Ordering::Relaxed);
        let rest = &self.data[at..self.end];
        let count = rest.len().min(size as usize);
        std::ptr::copy_nonoverlapping(rest.as_ptr(), data as *mut u8, count);
        self.at.store(at + count, Ordering::Relaxed);
        if !processed.is_null() {
            *processed = count as u32;
        }
        S_OK
    }
}

#[implement(ISequentialOutStream)]
struct ChunkWriter {
    data: Arc<Mutex<Vec<u8>>>,
}

impl ISequentialOutStream_Impl for ChunkWriter_Impl {
    unsafe fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if size == 0 {
            return S_OK;
        }
        if data.is_null() {
            return E_POINTER;
        }
        let mut packed = lock(&self.data);
        if packed.try_reserve(size as usize).is_err() {
            return E_OUTOFMEMORY;
        }
        packed.extend_from_slice(std::slice::from_raw_parts(data as *const u8, size as usize));
        if !processed.is_null() {
            *processed = size;
        }
        S_OK
    }
}

// ---- putting Deflate streams together ----

/// The most that a stored block can hold.
const STORED_BLOCK: usize = 0xFFFF;

fn stored_size(len: usize) -> usize {
    len + len.div_ceil(STORED_BLOCK).max(1) * 5
}

/// Data that does not get any smaller, in the form of a Deflate stream all the same. It ends at a whole byte.
fn stored(data: &[u8], is_last: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(stored_size(data.len())).map_err(|_| Error::OutOfMemory)?;
    let count = data.len().div_ceil(STORED_BLOCK).max(1);
    for number in 0..count {
        let block = &data[number * STORED_BLOCK..data.len().min((number + 1) * STORED_BLOCK)];
        let len = block.len() as u16;
        out.push((is_last && number + 1 == count) as u8);
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(block);
    }
    Ok(out)
}

/// Turns a finished Deflate stream into one that others can follow, beginning at a whole byte. `None` if it is not what it
/// should be.
fn open_end(mut stream: Vec<u8>) -> Option<Vec<u8>> {
    let (last_block, end) = last_block(&stream)?;
    // What the encoder has filled the last byte with is not needed any more.
    if end.div_ceil(8) != stream.len() {
        return None;
    }
    stream[last_block / 8] &= !(1 << (last_block % 8));
    let used = end % 8;
    if used > 0 {
        *stream.last_mut()? &= (1 << used) - 1;
    }
    // An empty stored block: three bits that are zero, whatever is missing to a whole byte, and the length twice. There is
    // no room for the three bits if only one or two are left.
    if used == 0 || used > 5 {
        stream.push(0);
    }
    stream.extend([0, 0, 0xFF, 0xFF]);
    Some(stream)
}

/// Reads bits, the lowest one of a byte first. Behind the end there are zeros.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// At least 57 of them are right.
    fn peek(&self) -> u64 {
        let rest = self.data.get(self.at / 8..).unwrap_or(&[]);
        let value = match rest.first_chunk::<8>() {
            Some(bytes) => u64::from_le_bytes(*bytes),
            None => rest.iter().rev().fold(0, |value, byte| value << 8 | *byte as u64),
        };
        value >> (self.at % 8)
    }

    fn take(&mut self, count: usize) -> usize {
        let value = self.peek() & ((1 << count) - 1);
        self.at += count;
        value as usize
    }
}

/// Finds the symbol for the next bits. An entry holds the symbol and the length of its code, or 0 if there is no such code.
struct Table {
    entries: Vec<u16>,
    mask: usize,
}

impl Table {
    fn new(lengths: &[u8]) -> Table {
        let longest = lengths.iter().copied().max().unwrap_or(0) as u32;
        let mut entries = vec![0; 1 << longest];
        let mut code = 0u32;
        for length in 1..=longest {
            code <<= 1;
            for (symbol, _) in lengths.iter().enumerate().filter(|(_, l)| **l as u32 == length) {
                // Codes are the only thing that is written with the highest bit first.
                let first = (code.reverse_bits() >> (32 - length)) as usize;
                entries.iter_mut().skip(first).step_by(1 << length).for_each(|entry| *entry = (symbol as u16) << 4 | length as u16);
                code += 1;
            }
        }
        Table { mask: entries.len() - 1, entries }
    }

    fn next(&self, bits: &mut Bits) -> Option<usize> {
        let entry = self.entries[bits.peek() as usize & self.mask] as usize;
        bits.at += entry & 15;
        (entry != 0).then_some(entry >> 4)
    }
}

/// Goes through a whole Deflate stream without unpacking anything. Tells at which bit its last block begins and where that
/// ends.
fn last_block(stream: &[u8]) -> Option<(usize, usize)> {
    const LENGTH_BITS: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    let mut bits = Bits { data: stream, at: 0 };
    loop {
        let start = bits.at;
        if start >= stream.len() * 8 {
            return None;
        }
        let is_last = bits.take(1) == 1;
        match bits.take(2) {
            0 => {
                bits.at = bits.at.next_multiple_of(8);
                let (len, check) = (bits.take(16), bits.take(16));
                if len ^ check != 0xFFFF {
                    return None;
                }
                bits.at += len * 8;
            }
            kind @ (1 | 2) => {
                let (symbols, distances) = if kind == 1 { usual_tables() } else { &read_tables(&mut bits)? };
                loop {
                    let symbol = symbols.next(&mut bits)?;
                    // Behind the end, there may be codes for ever.
                    if bits.at > stream.len() * 8 {
                        return None;
                    }
                    if symbol < 256 {
                        continue;
                    }
                    if symbol == 256 {
                        break;
                    }
                    bits.at += *LENGTH_BITS.get(symbol - 257)? as usize;
                    let distance = distances.next(&mut bits)?;
                    if distance > 29 {
                        return None;
                    }
                    bits.at += (distance / 2).saturating_sub(1);
                }
            }
            _ => return None,
        }
        if bits.at > stream.len() * 8 {
            return None;
        }
        if is_last {
            return Some((start, bits.at));
        }
    }
}

/// The codes that every program knows.
fn usual_tables() -> &'static (Table, Table) {
    static TABLES: OnceLock<(Table, Table)> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut lengths = [8; 288];
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        (Table::new(&lengths), Table::new(&[5; 30]))
    })
}

/// The codes of a block that brings its own ones.
fn read_tables(bits: &mut Bits) -> Option<(Table, Table)> {
    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let (symbols, distances, count) = (bits.take(5) + 257, bits.take(5) + 1, bits.take(4) + 4);
    let mut lengths = [0; 19];
    for at in &ORDER[..count] {
        lengths[*at] = bits.take(3) as u8;
    }
    let table = Table::new(&lengths);
    let mut lengths: Vec<u8> = Vec::with_capacity(symbols + distances);
    while lengths.len() < symbols + distances {
        let (length, count) = match table.next(bits)? {
            16 => (*lengths.last()?, 3 + bits.take(2)),
            17 => (0, 3 + bits.take(3)),
            18 => (0, 11 + bits.take(7)),
            length => (length as u8, 1),
        };
        lengths.extend(std::iter::repeat_n(length, count));
    }
    if lengths.len() != symbols + distances {
        return None;
    }
    let distances = lengths.split_off(symbols);
    Some((Table::new(&lengths), Table::new(&distances)))
}

// ---- the archive ----

/// Collects small pieces before they go to the disk.
struct Buffered<'a> {
    output: &'a mut dyn Output,
    data: Vec<u8>,
    /// Where in the archive the collected data begins.
    start: u64,
}

impl Buffered<'_> {
    const LIMIT: usize = 1 << 20;

    fn position(&self) -> u64 {
        self.start + self.data.len() as u64
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        if self.data.len() + data.len() > Self::LIMIT {
            self.flush()?;
        }
        if data.len() >= Self::LIMIT {
            self.output.write_at(data, self.start)?;
            self.start += data.len() as u64;
        } else {
            self.data.extend_from_slice(data);
        }
        Ok(())
    }

    /// Replaces something that was written before.
    fn replace(&mut self, position: u64, data: &[u8]) -> Result<()> {
        if position < self.start {
            self.flush()?;
            return self.output.write_at(data, position);
        }
        let at = (position - self.start) as usize;
        self.data[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.data.is_empty() {
            self.output.write_at(&self.data, self.start)?;
            self.start += self.data.len() as u64;
            self.data.clear();
        }
        Ok(())
    }
}

/// From here on, a number does not fit into 32 bits, or means that it is somewhere else.
const TOO_LARGE: u64 = 0xFFFF_FFFF;
/// So much is encrypted at once. It still fits into the memory of the processor.
const ENCRYPTED: usize = 64 << 10;

/// What both lists of a ZIP file tell about an item.
#[derive(Default)]
struct Record {
    index: usize,
    is_dir: bool,
    compressed: bool,
    encrypted: bool,
    crc: u32,
    packed: u64,
    size: u64,
    offset: u64,
    attributes: u32,
    times: Times,
    /// There is room for large numbers before the data.
    has_room: bool,
}

struct Archive<'a> {
    output: Buffered<'a>,
    sources: &'a [&'a Source],
    all_times: bool,
    all: Vec<Record>,
    /// The file that is being written, what is known about it, and what encrypts it.
    current: Option<(Record, Taken, Option<Cipher>)>,
    /// For what has just been encrypted.
    room: Vec<u8>,
    finished: Finished,
    progress: &'a Progress,
}

/// With slashes, and one at the end of a folder.
fn stored_name(source: &Source) -> String {
    let name = source.name.replace('\\', "/");
    if source.is_dir && !name.ends_with('/') { name + "/" } else { name }
}

/// A number as it is, or the sign that it is somewhere else.
fn short(number: u64) -> [u8; 4] {
    (number.min(TOO_LARGE) as u32).to_le_bytes()
}

impl Record {
    /// What both lists have in common, from the version to the checksum.
    fn start(&self, name: &str, is_large: bool) -> Vec<u8> {
        let version: u16 = if self.encrypted { 51 } else if is_large { 45 } else if self.is_dir || self.compressed { 20 } else { 10 };
        // Names are always written as UTF-8. Only this says so.
        let flags: u16 = if name.is_ascii() { 0 } else { 0x0800 } | self.encrypted as u16;
        let method = if self.encrypted { 99 } else { self.method() };
        // Of an encrypted file, this would tell something about what is in there.
        let crc = if self.encrypted { 0 } else { self.crc };
        let mut out = Vec::with_capacity(100 + name.len());
        for number in [version, flags, method] {
            out.extend(number.to_le_bytes());
        }
        out.extend(dos_time(self.times.modified).to_le_bytes());
        out.extend(crc.to_le_bytes());
        out
    }

    fn method(&self) -> u16 {
        if self.compressed { 8 } else { 0 }
    }

    /// Both lists also tell how a file is encrypted: with AES-256 (3) as in AE-2. The real method has its place here as well.
    fn encryption(&self) -> Vec<u8> {
        if !self.encrypted {
            return Vec::new();
        }
        let [low, high] = self.method().to_le_bytes();
        vec![0x01, 0x99, 7, 0, 2, 0, b'A', b'E', 3, low, high]
    }

    fn local(&self, name: &str) -> Vec<u8> {
        let mut out = b"PK\x03\x04".to_vec();
        out.extend(self.start(name, self.has_room));
        let (packed, size) = if self.has_room { (TOO_LARGE, TOO_LARGE) } else { (self.packed, self.size) };
        out.extend(short(packed));
        out.extend(short(size));
        let mut extra = Vec::new();
        if self.has_room {
            extra.extend([1, 0, 16, 0]);
            extra.extend(self.size.to_le_bytes());
            extra.extend(self.packed.to_le_bytes());
        }
        extra.extend(self.encryption());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend((extra.len() as u16).to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(extra);
        out
    }

    fn central(&self, name: &str) -> Vec<u8> {
        let large: Vec<u64> = [self.size, self.packed, self.offset].into_iter().filter(|n| *n >= TOO_LARGE).collect();
        let mut extra = Vec::new();
        if !large.is_empty() {
            extra.extend([1, 0, large.len() as u8 * 8, 0]);
            large.iter().for_each(|number| extra.extend(number.to_le_bytes()));
        }
        // The exact times. The other one only counts every second second.
        let times = [self.times.modified, self.times.accessed, self.times.created];
        if times != [0; 3] {
            extra.extend([0x0A, 0, 32, 0, 0, 0, 0, 0, 1, 0, 24, 0]);
            times.iter().for_each(|time| extra.extend(time.to_le_bytes()));
        }
        extra.extend(self.encryption());
        let mut out = b"PK\x01\x02".to_vec();
        out.extend([63, 0]); // the version of the format that was used for writing this, on Windows
        out.extend(self.start(name, !large.is_empty()));
        out.extend(short(self.packed));
        out.extend(short(self.size));
        out.extend((name.len() as u16).to_le_bytes());
        out.extend((extra.len() as u16).to_le_bytes());
        out.extend([0; 6]); // no comment, first disk, no internal attributes
        out.extend(self.attributes.to_le_bytes());
        out.extend(short(self.offset));
        out.extend(name.as_bytes());
        out.extend(extra);
        out
    }
}

/// Local time as DOS has kept it, which is every second second since 1980. This is how 7-Zip does it as well.
fn dos_time(modified: u64) -> u32 {
    const FIRST: u32 = 0x0021_0000;
    const LAST: u32 = 0xFF9F_BF7D;
    // Near the beginning and the end of time there is no other one than the universal one.
    let local = time::to_local(modified).filter(|local| local.abs_diff(modified) <= 1 << 41).unwrap_or(modified);
    match time::to_dos(local) {
        Some(time) => time,
        None if local >> 32 >= 0x01C0_0000 => LAST,
        None => FIRST,
    }
}

impl Archive<'_> {
    fn add(&mut self, parts: Vec<Part>) -> Result<()> {
        parts.into_iter().try_for_each(|part| self.add_part(part))
    }

    fn begin(&mut self, mut record: Record) -> Result<Record> {
        let source = self.sources[record.index];
        record.offset = self.output.position();
        record.attributes = source.attributes;
        if !self.all_times {
            (record.times.created, record.times.accessed) = (0, 0);
        }
        let name = stored_name(source);
        if name.len() > 0xFFFF {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        self.output.write(&record.local(&name))?;
        Ok(record)
    }

    fn add_part(&mut self, part: Part) -> Result<()> {
        match part {
            Part::Folder(index) => {
                let source = self.sources[index];
                let times = Times { created: source.created, accessed: source.accessed, modified: source.modified };
                let record = self.begin(Record { index, is_dir: true, times, ..Default::default() })?;
                self.all.push(record);
            }
            Part::Unreadable(problem) => self.finished.unreadable.push(problem),
            Part::Begin(Entry { index, size, identity, times, watch, compressed, cipher }) => {
                // Even if nothing at all is gained, it does not get much larger.
                let has_room = size.saturating_add(size / 1000 + 1024) >= TOO_LARGE;
                let mut record = self.begin(Record { index, compressed, encrypted: cipher.is_some(), times, has_room, ..Default::default() })?;
                if let Some(cipher) = &cipher {
                    record.packed = Cipher::OVERHEAD;
                    self.output.write(&cipher.head)?;
                }
                self.current = Some((record, Taken { size, identity, sum: Arc::default(), watch }, cipher));
            }
            Part::Data { data, crc, length } => {
                if let Some((record, _, cipher)) = &mut self.current {
                    record.crc = Crc::combine(record.crc, crc, length);
                    record.packed += data.len() as u64;
                    record.size += length;
                    let Some(cipher) = cipher else { return self.output.write(&data) };
                    self.room.resize(ENCRYPTED, 0);
                    for piece in data.chunks(ENCRYPTED) {
                        let room = &mut self.room[..piece.len()];
                        cipher.encrypt(piece, room)?;
                        self.output.write(room)?;
                    }
                }
            }
            Part::End => {
                if let Some((record, mut taken, cipher)) = self.current.take() {
                    if let Some(cipher) = cipher {
                        self.output.write(&cipher.finish()?)?;
                    }
                    // Only now all of it is known.
                    let name = stored_name(self.sources[record.index]);
                    self.output.replace(record.offset, &record.local(&name))?;
                    taken.sum = Arc::new(Mutex::new(Sum::known(record.crc, record.size)));
                    self.finished.taken.insert(record.index as u32, taken);
                    self.all.push(record);
                    self.progress.files_done.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Finished> {
        let start = self.output.position();
        for record in &self.all {
            self.output.write(&record.central(&stored_name(self.sources[record.index])))?;
        }
        let end = self.output.position();
        let (count, size) = (self.all.len() as u64, end - start);
        let mut last = Vec::new();
        if count >= 0xFFFF || size >= TOO_LARGE || start >= TOO_LARGE {
            last.extend(b"PK\x06\x06");
            last.extend(44u64.to_le_bytes());
            last.extend([45, 0, 45, 0]);
            last.extend([0; 8]); // everything is on the first disk
            for number in [count, count, size, start] {
                last.extend(number.to_le_bytes());
            }
            last.extend(b"PK\x06\x07\0\0\0\0");
            last.extend(end.to_le_bytes());
            last.extend(1u32.to_le_bytes());
        }
        last.extend(b"PK\x05\x06\0\0\0\0");
        for _ in 0..2 {
            last.extend((count.min(0xFFFF) as u16).to_le_bytes());
        }
        last.extend(short(size));
        last.extend(short(start));
        last.extend([0, 0]);
        self.output.write(&last)?;
        self.output.flush()?;
        Ok(self.finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::tests::{both_ways, with_codec};
    use crate::{Archive as Opener, OpenOptions};
    use std::fs;
    use std::os::windows::fs::FileExt;
    use std::path::{Path, PathBuf};

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let path = std::env::temp_dir().join(format!("dz-zipwrite-{name}-{}", util::unique_id()));
            fs::create_dir_all(&path).unwrap();
            Folder(path)
        }

        /// The size can be another one than that of the file, as if it had changed in the meantime.
        fn source(&self, name: &str, data: &[u8], size: u64) -> Source {
            fs::write(self.0.join(name), data).unwrap();
            source(&self.0.join(name), name, size)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = util::remove_tree(&self.0);
        }
    }

    fn source(path: &Path, name: &str, size: u64) -> Source {
        Source { path: path.into(), name: name.into(), is_dir: false, size, attributes: 0x20, created: 0, accessed: 0, modified: 0 }
    }

    impl Output for Vec<u8> {
        fn write_at(&mut self, data: &[u8], position: u64) -> Result<()> {
            let (start, end) = (position as usize, position as usize + data.len());
            self.resize(self.len().max(end), 0);
            self[start..end].copy_from_slice(data);
            Ok(())
        }
    }

    fn settings(level: u32, auto: bool, threads: usize) -> Settings {
        Settings { level, codec: crate::codec::tests::get(), word_size: None, auto, all_times: false, password: None, threads, one_reader: false, readers: 2 }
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

    /// Words in no particular order, which compress about as well as real text.
    fn text(len: usize, seed: u64) -> Vec<u8> {
        let words = ["도봉산 ", "archive ", "the ", "압축 ", "file ", "0123 ", "\r\n", "of ", "folder ", "a "];
        noise(len, seed).iter().flat_map(|b| words[*b as usize % 10].bytes().chain((b % 7 == 0).then_some(*b))).take(len).collect()
    }

    fn pack(sources: &[Source], settings: &Settings) -> (Vec<u8>, Finished) {
        let mut out = Vec::new();
        let progress = Progress::default();
        progress.start(sources.iter().map(|s| s.size).sum(), sources.len() as u64);
        let finished = write(&sources.iter().collect::<Vec<_>>(), settings, &mut out, &progress).unwrap();
        (out, finished)
    }

    const PASSWORD: &str = "p@ss word 1";

    fn open(dir: &Folder, archive: &[u8], password: Option<&str>) -> Opener {
        let path = dir.0.join(format!("{}.zip", util::unique_id()));
        fs::write(&path, archive).unwrap();
        Opener::open(&path, &OpenOptions { password: password.map(Into::into), ..Default::default() }).unwrap()
    }

    /// Lets 7-Zip and the codec read the archive and compares everything. Returns the methods.
    fn check(dir: &Folder, archive: &[u8], expected: &[(&str, &[u8])]) -> Vec<String> {
        check_with(dir, archive, None, expected)
    }

    fn check_with(dir: &Folder, archive: &[u8], password: Option<&str>, expected: &[(&str, &[u8])]) -> Vec<String> {
        let opened = open(dir, archive, password);
        assert_eq!(opened.info.items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), expected.iter().map(|(name, _)| *name).collect::<Vec<_>>());
        assert!(!opened.info.damaged);
        both_ways(|_| assert_eq!(crate::create::test(&opened, &Arc::default()), Ok(vec![])));
        for (item, (name, data)) in opened.info.items.iter().zip(expected) {
            assert!(opened.read(item.index, 1 << 30).unwrap() == *data, "{name}");
            // The checksum of an encrypted file is nobody's business.
            let crc = password.is_none().then(|| sum_of(data));
            assert_eq!((item.size, item.crc, item.encrypted), (Some(data.len() as u64), crc, password.is_some()), "{name}");
            assert_eq!(item.method.contains("AES-256"), password.is_some(), "{name}: {}", item.method);
        }
        opened.info.items.iter().map(|i| i.method.to_string()).collect()
    }

    fn encode(data: &[u8], level: u32) -> Vec<u8> {
        let (settings, control) = (settings(level, false, 1), Arc::default());
        Packer::new(&settings, &control).encode(&Arc::new(data.to_vec()), 0..data.len(), level).unwrap()
    }

    /// Has 7-Zip unpack a Deflate stream, by way of a gzip file.
    fn unpacks_to(dir: &Folder, stream: &[u8], data: &[u8]) -> bool {
        let path = dir.0.join("x.gz");
        fs::write(&path, [&[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF], stream, &sum_of(data).to_le_bytes(), &(data.len() as u32).to_le_bytes()].concat()).unwrap();
        let archive = Opener::open(&path, &OpenOptions::default()).unwrap();
        crate::create::test(&archive, &Arc::default()) == Ok(vec![]) && archive.read(0, 1 << 30).unwrap() == data
    }

    /// A stream can end at every bit of a byte, and in some of these cases there is no room for the next header.
    #[test]
    fn streams_are_put_together_at_every_bit() {
        let dir = Folder::new("bits");
        let mut seen = [[false; 8]; 3];
        let tail = text(3000, 77);
        for (round, len) in (0..).zip((1..4000).step_by(13)) {
            // Text comes with its own codes, a few letters with the usual ones, and noise is stored.
            let kind = round % 3;
            let data = match kind {
                0 => text(len + 2000, len as u64),
                1 => text(len % 60 + 1, len as u64),
                _ => [noise(len + 3000, len as u64), text(len % 90, 5)].concat(),
            };
            let stream = encode(&data, [1, 5, 9][round / 3 % 3]);
            let (_, end) = last_block(&stream).unwrap();
            if std::mem::replace(&mut seen[kind][end % 8], true) {
                continue;
            }
            let open = open_end(stream).unwrap();
            let joined = [open.as_slice(), &open, &stored(&data, false).unwrap(), &open, &encode(&tail, 5)].concat();
            assert!(unpacks_to(&dir, &joined, &[&data, &data, &data, &data, tail.as_slice()].concat()), "{len}: {}", end % 8);
        }
        assert!((0..8).all(|bit| seen.iter().any(|kind| kind[bit])), "{seen:?}");
        assert!(seen.iter().all(|kind| kind.contains(&true)), "{seen:?}");
        // Nothing at all is a stream as well.
        let nothing = open_end(encode(&[], 5)).unwrap();
        assert!(unpacks_to(&dir, &[nothing, stored(b"x", true).unwrap()].concat(), b"x"));
    }

    #[test]
    fn broken_streams_are_noticed() {
        let good = encode(&text(200_000, 3), 5);
        assert!(last_block(&good).is_some());
        for len in (0..good.len()).step_by(997) {
            assert_eq!(last_block(&good[..len]), None, "{len}");
        }
        assert_eq!(open_end([good.as_slice(), &[0]].concat()), None);
        // Whatever comes of it, it comes to an end.
        for seed in 0..500 {
            let _ = open_end(noise(300, seed * 7 + 1));
            let mut bad = good.clone();
            bad[(seed as usize * 131) % good.len()] ^= 1 << (seed % 8);
            let _ = open_end(bad);
        }
    }

    #[test]
    fn files_of_every_size_come_out_as_they_were() {
        both_ways(|is_with| {
            files_of_every_size(is_with);
            assert_eq!(crate::codec::tests::get().is_some(), is_with);
        });
    }

    fn files_of_every_size(is_with: bool) {
        let dir = Folder::new("sizes");
        let mut sizes = vec![0, 1, 65_534, 65_535, 65_536, SAMPLED, SAMPLE, SAMPLE + 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK - 1, 3 * CHUNK, 3 * CHUNK + 70_000];
        sizes.sort_unstable();
        sizes.dedup();
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for (i, size) in sizes.into_iter().enumerate() {
            files.push((format!("{size} text.txt"), text(size, i as u64 + 1)));
            files.push((format!("{size} noise.bin"), noise(size, i as u64 + 1)));
            files.push((format!("{size} 같은 것.bin"), vec![i as u8; size]));
        }
        let sources: Vec<Source> = files.iter().map(|(name, data)| dir.source(name, data, data.len() as u64)).collect();
        let expected: Vec<(&str, &[u8])> = files.iter().map(|(name, data)| (name.as_str(), data.as_slice())).collect();
        let mut results = Vec::new();
        for (threads, one_reader) in [(1, false), (3, true), (util::cpu_count().max(2), false)] {
            let (archive, finished) = pack(&sources, &Settings { one_reader, ..settings(3, true, threads) });
            assert!(finished.unreadable.is_empty() && finished.taken.len() == files.len());
            for (i, (name, data)) in files.iter().enumerate() {
                let taken = &finished.taken[&(i as u32)];
                assert_eq!((taken.size, lock(&taken.sum).of(taken.size), taken.identity), (data.len() as u64, Some(sum_of(data)), Identity::of(&dir.0.join(name)).ok()));
            }
            results.push(archive);
        }
        let is_compressed = |methods: Vec<String>| {
            for ((name, data), method) in expected.iter().zip(methods) {
                assert_eq!(method.contains("Deflate"), !name.contains("noise") && data.len() > 1, "{name}: {method}");
            }
        };
        // Without the codec it makes no difference who did what; with the codec dictionary reuse may vary bytes slightly while decoding identically.
        assert!(is_with || results[0] == results[1] && results[0] == results[2]);
        for archive in &results {
            is_compressed(check(&dir, archive, &expected));
        }
        assert!(results[0].len() < files.iter().map(|(_, data)| data.len()).sum::<usize>() * 6 / 10);

        // With a password, no two archives are the same, but what is in there is.
        for (threads, one_reader) in [(1, true), (util::cpu_count().max(2), false)] {
            let (archive, finished) = pack(&sources, &Settings { one_reader, password: Some(PASSWORD.into()), ..settings(3, true, threads) });
            is_compressed(check_with(&dir, &archive, Some(PASSWORD), &expected));
            assert!((0..).zip(&files).all(|(i, (_, data))| lock(&finished.taken[&i].sum).of(data.len() as u64) == Some(sum_of(data))));
            // Both lists tell how a file is encrypted, each of them in 11 bytes.
            assert!(is_with || archive.len() == results[0].len() + files.len() * (Cipher::OVERHEAD as usize + 2 * 11));
        }
    }

    /// Whoever has the password finds out if anything has been changed, wherever that is.
    #[test]
    fn nobody_changes_an_encrypted_file_unnoticed() {
        let dir = Folder::new("tampered");
        let files: [(&str, Vec<u8>); 2] = [("text.txt", text(CHUNK + 100_000, 5)), ("empty.txt", Vec::new())];
        let sources: Vec<Source> = files.iter().map(|(name, data)| dir.source(name, data, data.len() as u64)).collect();
        let (good, _) = pack(&sources, &Settings { password: Some(PASSWORD.into()), ..settings(3, true, 4) });
        let problems = |archive: &[u8], password: &str| {
            let problems = crate::create::test(&open(&dir, archive, Some(password)), &Arc::default());
            problems.map(|problems| problems.into_iter().map(|problem| problem.path).collect::<Vec<_>>())
        };
        assert_eq!(problems(&good, PASSWORD), Ok(vec![]));
        for password in ["p@ss word 2", "p@ss word", "P@ss word 1", " "] {
            // One in 65,536 gets past the first look. Then it is the code at the end that is wrong.
            assert_eq!(problems(&good, password), Ok(files.iter().map(|(name, _)| name.to_string()).collect()), "{password}");
        }
        let mut end = 0;
        for ((name, data), item) in files.iter().zip(&open(&dir, &good, None).info.items) {
            let start = end + 30 + name.len() + 11;
            end = start + item.packed.unwrap() as usize;
            assert!(data.is_empty() == (end - start == Cipher::OVERHEAD as usize));
            // The salt, what tells a wrong password, the data if there is any, and the code.
            for at in [start, start + 15, start + 16, start + 17, start + 18, (start + end) / 2, end - 11, end - 10, end - 1] {
                let mut bad = good.clone();
                bad[at] ^= 1;
                assert_eq!(problems(&bad, PASSWORD), Ok(vec![name.to_string()]), "{name} {}", at - start);
            }
        }
    }

    #[test]
    fn levels_and_names_decide_what_is_compressed() {
        both_ways(|_| levels_and_names());
    }

    fn levels_and_names() {
        let dir = Folder::new("levels");
        let words = text(2 * CHUNK + 1000, 9);
        // Nothing to be gained from the first piece, and nothing from the second one.
        let late = [noise(CHUNK, 1), words.clone()].concat();
        let early = [text(CHUNK, 2), noise(CHUNK + 5, 3)].concat();
        let files: [(&str, &[u8]); 5] = [("a.txt", &words), ("b.MP4", &words), ("c.jpg", &words[..5000]), ("late.bin", &late), ("early.bin", &early)];
        let sources: Vec<Source> = files.iter().map(|(name, data)| dir.source(name, data, data.len() as u64)).collect();
        let methods = |level, auto| {
            let (archive, _) = pack(&sources, &Settings { word_size: Some(64), ..settings(level, auto, 4) });
            check(&dir, &archive, &files).iter().map(|m| m.contains("Deflate")).collect::<Vec<_>>()
        };
        assert_eq!(methods(3, true), [true, false, false, true, true]);
        // Whoever chooses a level gets it for everything.
        assert_eq!(methods(9, false), [true; 5]);
        assert_eq!(methods(1, false), [true; 5]);
        assert_eq!(methods(0, false), [false; 5]);
    }

    /// The beginning of a file can be quite different from the rest of it.
    #[test]
    fn a_file_is_judged_by_more_than_its_beginning() {
        both_ways(mixed_files);
    }

    fn mixed_files(is_with: bool) {
        let dir = Folder::new("mixed");
        let (half, large) = (SAMPLE / 2, 5 * SAMPLE + 4321);
        let late = [noise(3 * half, 1), text(large - 3 * half, 2)].concat();
        // Only the end of this one is worth it, and that is not in the first piece.
        let last = [noise(2 * CHUNK, 3), text(SAMPLE, 4)].concat();
        // Small enough to be read at once, although the first piece alone does not get any smaller.
        let medium = [noise(CHUNK, 5), text(3 * CHUNK / 2, 6)].concat();
        let whole = [noise(CHUNK / 2, 5), text(CHUNK / 2, 6)].concat();
        let (random, words) = (noise(large, 7), text(large, 8));
        let (random_whole, words_whole) = (noise(CHUNK, 9), text(CHUNK, 10));
        // Each of them with whether it is compressed on a disk without a head, and on one that has to move it.
        let files: [(&str, &[u8], bool, bool); 11] = [
            ("late.bin", &late, true, false),
            ("last.bin", &last, true, true),
            ("medium.bin", &medium, true, true),
            ("random medium.bin", &random[..5 * SAMPLE / 2], false, false),
            ("whole.bin", &whole, true, true),
            ("random.bin", &random, false, false),
            ("words.bin", &words, true, true),
            ("random whole.bin", &random_whole, false, false),
            ("words whole.bin", &words_whole, true, true),
            ("grown.bin", &late, true, false),
            ("grown medium.bin", &medium, true, true),
        ];
        let size = |name: &str, data: &[u8]| if name.starts_with("grown") { 10 } else { data.len() as u64 };
        let sources: Vec<Source> = files.iter().map(|(name, data, ..)| dir.source(name, data, size(name, data))).collect();
        let expected: Vec<(&str, &[u8])> = files.iter().map(|(name, data, ..)| (*name, *data)).collect();
        for one_reader in [false, true] {
            let [alone, together] = [1, 4].map(|threads| pack(&sources, &Settings { one_reader, ..settings(3, true, threads) }).0);
            assert!(is_with || alone == together);
            for archive in [&alone, &together] {
                for ((name, _, with_ssd, with_hdd), method) in files.iter().zip(check(&dir, archive, &expected)) {
                    assert_eq!(method.contains("Deflate"), if one_reader { *with_hdd } else { *with_ssd }, "{name}, {one_reader}: {method}");
                }
            }
        }
        // It makes no difference where this one lies: what does not get any smaller is all that is left of it.
        let sizes = [false, true].map(|one_reader| pack(&sources[2..3], &Settings { one_reader, ..settings(3, true, 4) }).0.len());
        assert!(sizes[0] == sizes[1] && (CHUNK..CHUNK * 3 / 2).contains(&sizes[0]), "{sizes:?}");
    }

    #[test]
    fn parts_go_over_the_borders_of_pieces() {
        let data = noise(5 * CHUNK / 2, 1);
        let pieces: Vec<_> = data.chunks(CHUNK).map(|piece| Arc::new(piece.to_vec())).collect();
        for (offset, most) in [(0, 10), (CHUNK - 5, 10), (CHUNK, 10), (CHUNK / 2, 2 * CHUNK), (data.len() - 7, 10), (data.len(), 10), (9 * CHUNK, 10)] {
            let expected: Vec<u8> = data.iter().skip(offset).take(most).copied().collect();
            assert!(part_of(&pieces, offset as u64, most) == expected, "{offset}");
        }
        // The file has become shorter while it was read.
        let shorter = [Arc::new(vec![1; CHUNK]), Arc::new(vec![2; 9]), Arc::default()];
        assert_eq!((part_of(&shorter, CHUNK as u64 + 4, 100), part_of(&shorter, 2 * CHUNK as u64, 100)), (vec![2; 5], vec![]));
    }

    #[test]
    fn samples_are_only_read_when_they_are_needed() {
        both_ways(|_| samples_when_needed());
    }

    fn samples_when_needed() {
        let dir = Folder::new("samples");
        let size = 3 * CHUNK as u64;
        // Nothing can be read from the file if `is_closed`. Whoever tries gets an error.
        let is_worth = |size: u64, first: &[u8], rest: &[u8], is_closed: bool, one_reader: bool, pieces: Option<&[Arc<Vec<u8>>]>| {
            let source = dir.source("x.bin", &[first, rest].concat(), size);
            let file = File::options().read(!is_closed).write(is_closed).open(&source.path).unwrap();
            let watch = Arc::new(Watch::new(&file.metadata().unwrap()));
            let opened = Opened { index: 0, source: &source, file, size, identity: None, times: Times::default(), watch };
            let (settings, control) = (Settings { one_reader, ..settings(3, true, 1) }, Arc::default());
            Packer::new(&settings, &control).is_worth_it(&opened, &Arc::new(first.to_vec()), pieces)
        };
        let is_worth_it = |first: &[u8], rest: &[u8], is_closed: bool, one_reader: bool| is_worth(size, first, rest, is_closed, one_reader, None);
        let (random, words) = (noise(CHUNK, 1), text(CHUNK, 2));
        // Zeros take next to no space, so this is how much the beginning saves, in percent.
        let saving = |percent: usize| {
            let mut data = random.clone();
            data[PART - PART * percent / 100..PART].fill(0);
            data
        };
        assert_eq!(is_worth_it(&words, &[], true, false), Ok(true));
        assert_eq!(is_worth_it(&saving(8), &[], true, false), Ok(true));
        assert!(is_worth_it(&saving(4), &[], true, false).is_err());
        assert!(is_worth_it(&random, &[], true, false).is_err());
        assert_eq!(is_worth_it(&saving(4), &noise(2 * CHUNK, 3), false, false), Ok(false));
        // On a disk that has to move its head, nobody even tries, unless the file is small enough to be there already.
        let on_disk = |size: u64, first: &[u8], pieces: Option<&[Arc<Vec<u8>>]>| is_worth(size, first, &[], true, true, pieces);
        assert_eq!((on_disk(AT_ONCE + 1, &words, None), on_disk(AT_ONCE + 1, &random, None)), (Ok(true), Ok(false)));
        let [first, other, last] = [1, 11, 12].map(|seed| Arc::new(noise(CHUNK, seed)));
        let good = Arc::new(words.clone());
        assert_eq!(on_disk(size, &random, Some(&[first.clone(), other.clone(), last.clone()])), Ok(false));
        assert_eq!(on_disk(size, &random, Some(&[first.clone(), good.clone(), last])), Ok(true));
        assert_eq!(on_disk(size, &random, Some(&[first, other, good])), Ok(true));
        assert!(on_disk(size, &random, None).is_err());

        // The file has become shorter: nothing is left behind the first piece, or not all of the sample in the middle, or
        // not even a whole first piece.
        let middle = (size as usize - PART) / 2 - CHUNK;
        assert_eq!(is_worth_it(&random, &[], false, false), Ok(false));
        assert_eq!(is_worth_it(&saving(4), &[], false, false), Ok(true));
        assert_eq!(is_worth_it(&random, &[noise(middle, 4), text(PART / 2, 5)].concat(), false, false), Ok(true));
        assert_eq!(is_worth_it(&random, &noise(middle + PART / 2, 6), false, false), Ok(false));
        for len in [1, 1000, PART - 1, PART + 1] {
            assert_eq!(is_worth_it(&random[..len], &[], false, false), Ok(false), "{len}");
        }
        assert_eq!(is_worth_it(&words[..1000], &[], false, false), Ok(true));
        assert_eq!(is_worth_it(&[], &[], false, false), Ok(false));
        assert_eq!(is_worth_it(&[], &[], false, true), Ok(false));
    }

    /// Between looking at a folder and reading its files, a lot can happen.
    #[test]
    fn files_that_change_in_the_meantime_are_read_as_they_are() {
        both_ways(|_| files_that_change());
    }

    fn files_that_change() {
        let dir = Folder::new("changed");
        let (long, short) = (text(2 * CHUNK + 9, 4), b"now it is short".as_slice());
        let files: [(&str, &[u8], u64); 7] = [
            ("0.txt", b"a", 1),
            ("grown.txt", &long, 10),
            ("filled.txt", &long, 0),
            ("1.txt", b"b", 1),
            ("shrunk.txt", short, 3 * CHUNK as u64),
            ("emptied.txt", b"", 2 * CHUNK as u64),
            ("grown.jpg", &long, 10),
        ];
        let sources: Vec<Source> = files.iter().map(|(name, data, size)| dir.source(name, data, *size)).collect();
        let expected: Vec<(&str, &[u8])> = files.iter().map(|(name, data, _)| (*name, *data)).collect();
        for (threads, one_reader, password) in [(1, false, None), (1, true, Some(PASSWORD)), (8, false, Some(PASSWORD)), (8, true, None)] {
            let (archive, finished) = pack(&sources, &Settings { one_reader, password: password.map(Into::into), ..settings(5, true, threads) });
            check_with(&dir, &archive, password, &expected);
            assert!(finished.taken.values().all(|taken| lock(&taken.sum).of(taken.size).is_some()));
        }
    }

    /// It takes its time, so that is not spent on films and the like.
    #[test]
    fn the_slowest_level_leaves_alone_what_cannot_get_any_smaller() {
        let (settings, control) = (settings(SLOWEST, false, 1), Arc::default());
        let mut packer = Packer::new(&settings, &control);
        // Whether the slowest level has been asked, and how much smaller the piece has become. Without the codec, that is.
        let mut pack = |data: &[u8]| {
            packer.encoder = None;
            let Part::Data { data: packed, .. } = packer.pack_chunk(&[], &Arc::new(data.to_vec()), true, true).unwrap() else { panic!() };
            (packer.encoder.is_some(), data.len() as i64 - packed.len() as i64)
        };
        assert_eq!(pack(&noise(CHUNK, 20)), (false, CHUNK as i64 - stored_size(CHUNK) as i64));
        // A little is enough, wherever it is, and so is something that is only there twice.
        let random = noise(SAMPLED, 21);
        for at in [0, SAMPLED / 2, SAMPLED - 2000] {
            let mut data = random.clone();
            data[at..at + 2000].fill(0);
            assert!(matches!(pack(&data), (true, 1000..)), "{at}");
        }
        let mut twice = random.clone();
        twice.copy_within(100_000..110_000, 120_000);
        assert!(matches!(pack(&twice), (true, 9000..)), "{:?}", pack(&twice));
        // It costs next to nothing to try with a small one.
        assert!(pack(&random[..SAMPLED - 1]).0 && !pack(&random[..SAMPLED]).0);
    }

    /// This level is always up to 7-Zip, and what is stored and what is not lies next to each other in the same stream.
    #[test]
    fn the_slowest_level_puts_all_kinds_of_pieces_together() {
        let dir = Folder::new("slowest");
        // This level takes its time with real text, but not with what is the same again and again.
        let same: Vec<u8> = noise(1000, 31).into_iter().cycle().take(CHUNK + 1).collect();
        let mixed = [noise(CHUNK, 32), same[..CHUNK].to_vec(), noise(CHUNK, 33), noise(CHUNK / 2, 34)].concat();
        let files: [(&str, &[u8]); 8] = [
            ("under.txt", &same[..CHUNK - 1]),
            ("exactly.txt", &same[..CHUNK]),
            ("over.txt", &same),
            ("under.bin", &mixed[..CHUNK - 1]),
            ("exactly.bin", &mixed[..CHUNK]),
            ("over.bin", &mixed[..CHUNK + 1]),
            ("mixed.bin", &mixed),
            ("noise.bin", &mixed[2 * CHUNK..]),
        ];
        let sources: Vec<Source> = files.iter().map(|(name, data)| dir.source(name, data, data.len() as u64)).collect();
        let many = util::cpu_count().max(2);
        let [alone, others @ ..] = [(1, false), (1, true), (many, false), (many, true)]
            .map(|(threads, one_reader)| pack(&sources, &Settings { one_reader, ..settings(SLOWEST, false, threads) }).0);
        assert!(others.iter().all(|other| *other == alone));
        check(&dir, &alone, &files);
        // Next to nothing is left of what is the same, and all of the noise.
        let random = 3 * CHUNK + (mixed.len() - 2 * CHUNK) + (mixed.len() - CHUNK);
        assert!(alone.len() > random && alone.len() < random + CHUNK / 10, "{} {random}", alone.len());
    }

    /// What the codec makes of a piece also depends on the one before it, and whoever unpacks it needs both.
    #[test]
    fn pieces_look_back_into_the_one_before() {
        let dir = Folder::new("borders");
        // Nothing in here repeats itself but what lies right before each border, and that right behind it.
        let mut data = noise(CHUNK, 11);
        for seed in 12..14 {
            data.extend_from_within(data.len() - WINDOW + 300..);
            data.extend(noise(CHUNK + 300 - WINDOW, seed));
        }
        data.extend_from_within(data.len() - 20_000..);
        let sources = [dir.source("a.bin", &data, data.len() as u64), dir.source("grown.bin", &data, 5)];
        let pack = |threads| {
            let (archive, _) = pack(&sources, &settings(5, false, threads));
            assert_eq!(check(&dir, &archive, &[("a.bin", &data), ("grown.bin", &data)]).iter().filter(|m| m.contains("Deflate")).count(), 2);
            archive.len()
        };
        let (without, with) = (pack(4), with_codec(|| (pack(4), pack(1))));
        assert_eq!(with.0, with.1);
        // Twice, two borders with nearly 32 KB and the last one with 20,000 bytes.
        let saved = 2 * (2 * (WINDOW - 300) + 20_000);
        assert!(without - with.0 > saved * 9 / 10, "{without} {with:?} {saved}");
    }

    /// A piece can look back into one that is only stored, the last one can be shorter than what it could look back to, and all of that is
    /// encrypted as if there were no pieces.
    #[test]
    fn pieces_of_every_kind_are_one_file_again() {
        both_ways(pieces_of_every_kind);
    }

    fn pieces_of_every_kind(is_with: bool) {
        let dir = Folder::new("kinds");
        let same = |seed: u64, len: usize| noise(1000, seed).into_iter().cycle().take(len).collect::<Vec<u8>>();
        let random = noise(CHUNK, 41);
        // The third piece begins with what the second one ends with.
        let start = [&same(40, CHUNK)[..], &random, end_of(&random), &same(42, CHUNK - WINDOW)].concat();
        let files: Vec<(String, Vec<u8>)> = [0, 1, WINDOW - 1, WINDOW, WINDOW + 1, SAMPLED - 1, SAMPLED]
            .into_iter()
            .map(|more| (format!("{more:06}.bin"), [&start[..], &start[start.len() - more..]].concat()))
            .collect();
        let sources: Vec<Source> = files.iter().map(|(name, data)| dir.source(name, data, data.len() as u64)).collect();
        let expected: Vec<(&str, &[u8])> = files.iter().map(|(name, data)| (name.as_str(), data.as_slice())).collect();
        let many = util::cpu_count().max(2);
        for (level, auto) in [(3, true), (5, false), (SLOWEST, false)] {
            let make = |threads, one_reader, password: Option<&str>| {
                let (archive, finished) = pack(&sources, &Settings { one_reader, password: password.map(Into::into), ..settings(level, auto, threads) });
                for (i, (name, data)) in (0..).zip(&files) {
                    assert_eq!(lock(&finished.taken[&i].sum).of(data.len() as u64), Some(sum_of(data)), "{level} {name}");
                }
                archive
            };
            let open = make(1, false, None);
            for others in [make(many, false, None), make(many, true, None)] {
                // What the codec makes of a piece can depend on what the same thread has compressed before.
                assert!(is_with || open == others, "{level}");
                check(&dir, &others, &expected);
            }
            assert!(check(&dir, &open, &expected).iter().all(|method| method.contains("Deflate")), "{level}");
            // Only the noise is left of each of them.
            assert!(open.len() < files.len() * (CHUNK + CHUNK / 10), "{level} {}", open.len());
            for (threads, one_reader) in [(1, true), (many, false)] {
                let locked = make(threads, one_reader, Some(PASSWORD));
                assert!(is_with || locked.len() == open.len() + files.len() * (Cipher::OVERHEAD as usize + 2 * 11), "{level}");
                check_with(&dir, &locked, Some(PASSWORD), &expected);
            }
        }
    }

    #[test]
    fn only_so_many_read_at_once() {
        assert_eq!([(false, false), (true, false), (false, true)].map(|(has_head, is_remote)| readers_for(has_head, is_remote)), [usize::MAX, HEAD_READERS, REMOTE_READERS]);
        assert_eq!(readers_for(true, true), HEAD_READERS.min(REMOTE_READERS));
        for all in [0, 1, 3, usize::MAX] {
            let (seats, reading) = (Seats::new(all), AtomicUsize::new(0));
            std::thread::scope(|scope| {
                for thread in 0..12 {
                    let (seats, reading) = (&seats, &reading);
                    scope.spawn(move || {
                        for round in 0..200 {
                            let is_alone = (thread + round) % 5 == 0;
                            let _seat = if is_alone { seats.every() } else { seats.one() };
                            let now = reading.fetch_add(1, Ordering::SeqCst) + 1;
                            std::thread::yield_now();
                            assert!(now <= if is_alone { 1 } else { all.max(1) });
                            reading.fetch_sub(1, Ordering::SeqCst);
                        }
                    });
                }
            });
            assert_eq!(*lock(&seats.free), all.max(1));
        }
    }

    #[test]
    fn what_cannot_be_opened_is_missing() {
        let dir = Folder::new("missing");
        let gone = |name: &str, size| source(&dir.0.join(name), name, size);
        let sources = [gone("small", 10), dir.source("a.txt", b"a", 1), gone("large", 9 * CHUNK as u64), dir.source("b.txt", b"b", 1)];
        let (archive, finished) = pack(&sources, &settings(3, true, 4));
        check(&dir, &archive, &[("a.txt", b"a"), ("b.txt", b"b")]);
        assert_eq!(finished.unreadable.iter().map(|p| p.path.clone()).collect::<Vec<_>>(), ["small", "large"].map(|n| dir.0.join(n).to_string_lossy().into_owned()));
        let mut taken: Vec<u32> = finished.taken.into_keys().collect();
        taken.sort();
        assert_eq!(taken, [1, 3]);
    }

    /// The old list can only count up to 65,535.
    #[test]
    fn there_can_be_many_items() {
        let dir = Folder::new("many");
        for count in [0xFFFE, 0xFFFF, 70_000] {
            let sources: Vec<Source> = (0..count).map(|i| Source { is_dir: true, ..source(Path::new(""), &format!("{i}"), 0) }).collect();
            let (archive, _) = pack(&sources, &settings(3, true, 4));
            assert_eq!(archive.windows(4).any(|w| w == b"PK\x06\x06"), count >= 0xFFFF);
            let path = dir.0.join(format!("{count}.zip"));
            fs::write(&path, archive).unwrap();
            let opened = Opener::open(&path, &OpenOptions::default()).unwrap();
            assert!(opened.info.items.len() == count && opened.info.items.iter().all(|i| i.is_dir) && !opened.info.damaged);
        }
    }

    #[test]
    fn nobody_waits_for_ever() {
        both_ways(|_| everybody_stops());
    }

    fn everybody_stops() {
        struct Full(usize);
        impl Output for Full {
            fn write_at(&mut self, data: &[u8], _: u64) -> Result<()> {
                self.0 = self.0.checked_sub(data.len()).ok_or(Error::NoSpace { needed: 0, free: 0 })?;
                Ok(())
            }
        }
        struct Broken;
        impl Output for Broken {
            fn write_at(&mut self, _: &[u8], _: u64) -> Result<()> {
                panic!("on purpose")
            }
        }
        let dir = Folder::new("stopped");
        let mut sources: Vec<Source> = (0..40).map(|i| dir.source(&format!("{i}.bin"), &noise(200_000, i), 200_000)).collect();
        sources.push(dir.source("large.bin", &noise(5 * CHUNK, 5), 5 * CHUNK as u64));
        let list: Vec<&Source> = sources.iter().collect();
        for (threads, password) in [(1, None), (2, None), (16, None), (1, Some(PASSWORD)), (16, Some(PASSWORD))] {
            let settings = Settings { password: password.map(Into::into), ..settings(3, false, threads) };
            assert_eq!(write(&list, &settings, &mut Full(3 << 20), &Progress::default()).err(), Some(Error::NoSpace { needed: 0, free: 0 }));
            assert!(matches!(write(&list, &settings, &mut Broken, &Progress::default()).err(), Some(Error::Other(_))));
            // Cancelled before it begins, in the middle, and while it is paused.
            let progress = Progress::default();
            progress.control.cancel();
            assert_eq!(write(&list, &settings, &mut Vec::new(), &progress).err(), Some(Error::Cancelled));
            for is_paused in [false, true] {
                let progress = Progress::default();
                let result = std::thread::scope(|scope| {
                    scope.spawn(|| {
                        while progress.done.load(Ordering::Relaxed) < 2_000_000 {
                            std::thread::yield_now();
                        }
                        progress.control.set_paused(is_paused);
                        std::thread::sleep(std::time::Duration::from_millis(if is_paused { 50 } else { 0 }));
                        progress.control.cancel();
                    });
                    write(&list, &settings, &mut Vec::new(), &progress).map(drop)
                });
                // On a busy computer it may have been too late.
                assert!(matches!(result, Ok(()) | Err(Error::Cancelled)), "{result:?}");
            }
        }
    }

    /// Takes a while and more than 4 GB of disk space: cargo test --release -- --ignored beyond_four
    #[test]
    #[ignore]
    fn files_beyond_four_gigabytes() {
        struct Disk(File);
        impl Output for Disk {
            fn write_at(&mut self, mut data: &[u8], mut position: u64) -> Result<()> {
                while !data.is_empty() {
                    let count = self.0.seek_write(data, position).unwrap();
                    (data, position) = (&data[count..], position + count as u64);
                }
                Ok(())
            }
        }
        let dir = Folder::new("huge");
        let size = (4u64 << 30) + 12_345;
        File::create(dir.0.join("zeros.bin")).unwrap().set_len(size).unwrap();
        let huge = |name: &str| source(&dir.0.join("zeros.bin"), name, size);
        // Large once by its size, once by both sizes, and the last one by where it is.
        let sources = [huge("packed.bin"), huge("stored.mp4"), dir.source("last.txt", b"last", 4)];
        let path = dir.0.join("huge.zip");
        for password in [None, Some(PASSWORD.to_string())] {
            let mut output = Disk(File::create(&path).unwrap());
            let settings = Settings { password: password.clone(), ..settings(1, true, util::cpu_count()) };
            write(&sources.iter().collect::<Vec<_>>(), &settings, &mut output, &Progress::default()).unwrap();
            drop(output);
            let archive = Opener::open(&path, &OpenOptions { password, ..Default::default() }).unwrap();
            let sizes: Vec<_> = archive.info.items.iter().map(|i| (i.size.unwrap(), i.packed.unwrap() >= 4 << 30)).collect();
            assert_eq!(sizes, [(size, false), (size, true), (4, false)]);
            assert_eq!(crate::create::test(&archive, &Arc::default()), Ok(vec![]));
            assert_eq!(archive.read(2, 100).unwrap(), b"last");
        }
    }
}
