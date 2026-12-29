//! The bytes of a film, wherever they lie. A file on the disk, or one that an archive holds as it is, can be read at any
//! position at once. Everything else is unpacked from the front to the back while the film is running already.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::Duration;

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::sevenzip::op_result;
use dz_engine::spans::Raw;
use dz_engine::streams::{lock, Files, ReadAt, Sink, Target};
use dz_engine::{util, Archive, ArchiveInfo, Control, Error, Result};

/// So much stays free, both in memory and on the disk. Windows needs some there.
const RESERVE: u64 = 1 << 30;
/// The free space is looked at again after this much, because others write as well.
const STEP: u64 = 256 << 20;
/// Memory is taken in pieces of this size. However much follows, nothing that is there already has to be moved.
const PIECE: usize = 1 << 20;

/// Something that is read while a film is running.
pub trait Source: Send + Sync {
    /// `None` as long as nobody knows.
    fn size(&self) -> Option<u64>;

    /// Fills the buffer, and waits for what is not there yet. Less than that only comes at the very end: whoever plays films
    /// takes it for the end in any case. Several may be reading. With `stop`, one of them can give up by itself.
    fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize>;
}

/// For those who wait until the end.
pub static PATIENT: AtomicBool = AtomicBool::new(false);
/// How long it takes at most until somebody who waits hears that it is not needed any more.
pub const HEARS_AFTER: Duration = Duration::from_millis(40);

/// What a reader gets that has been stopped.
pub fn stopped() -> io::Error {
    io::ErrorKind::ConnectionAborted.into()
}

pub struct MediaStream(Kind);

enum Kind {
    /// All of it is there.
    Whole { source: Arc<dyn ReadAt>, offset: u64, size: u64 },
    Unpacking(Arc<Unpacking>),
}

impl MediaStream {
    /// Others may go on writing to the file, or give it another name.
    pub fn of_file(path: &Path) -> Result<MediaStream> {
        let opened = File::open(path).and_then(Files::from_file).map_err(|e| Error::Other(os_message(&e)))?;
        let source: Arc<dyn ReadAt> = Arc::new(opened);
        let size = source.size();
        Ok(MediaStream(Kind::Whole { source, offset: 0, size }))
    }

    /// What has to be unpacked stays in memory up to a size of `limit`. Looks at the archive once more, so this belongs on a
    /// thread of its own.
    pub fn of_item(info: &Arc<ArchiveInfo>, index: u32, password: Option<String>, limit: u64) -> MediaStream {
        if let Some(Raw { source, offset, size }) = info.raw(index) {
            return MediaStream(Kind::Whole { source, offset, size });
        }
        let expected = info.items.iter().find(|i| i.index == index).and_then(|i| i.size);
        let unpacking = Arc::new(Unpacking::new(expected, room(limit, util::memory().1), crate::portable::temp()));
        let (worker, info) = (unpacking.clone(), info.clone());
        std::thread::spawn(move || worker.run(&info, index, password));
        MediaStream(Kind::Unpacking(unpacking))
    }

    /// How much of the film can be read without waiting, from its beginning.
    pub fn available(&self) -> u64 {
        match &self.0 {
            Kind::Whole { size, .. } => *size,
            Kind::Unpacking(unpacking) => unpacking.available.load(Ordering::Acquire),
        }
    }

    /// It is read right from where it lies, without anything that would compare it with a checksum.
    pub fn is_direct(&self) -> bool {
        matches!(self.0, Kind::Whole { .. })
    }

    /// What comes out of the archive goes to the disk, because it is too much for the memory. Whoever writes is not waited for.
    pub fn is_on_disk(&self) -> bool {
        match &self.0 {
            Kind::Whole { .. } => false,
            Kind::Unpacking(unpacking) => unpacking.body.try_read().is_ok_and(|body| matches!(*body, Body::Disk { .. })),
        }
    }

    /// Nothing more has to be waited for, even if it went wrong.
    pub fn is_complete(&self) -> bool {
        match &self.0 {
            Kind::Whole { .. } => true,
            Kind::Unpacking(unpacking) => lock(&unpacking.state).is_over,
        }
    }


    /// Why not everything has come out of the archive.
    pub fn failure(&self) -> Option<Error> {
        match &self.0 {
            Kind::Whole { .. } => None,
            Kind::Unpacking(unpacking) => lock(&unpacking.state).failure.clone(),
        }
    }

    /// Nobody needs it any more. Whoever is waiting for something gets an error, and nothing more is unpacked.
    pub fn close(&self) {
        if let Kind::Unpacking(unpacking) = &self.0 {
            unpacking.close();
        }
    }
}

impl Drop for MediaStream {
    fn drop(&mut self) {
        self.close();
    }
}

impl Source for MediaStream {
    fn size(&self) -> Option<u64> {
        match &self.0 {
            Kind::Whole { size, .. } => Some(*size),
            Kind::Unpacking(unpacking) => unpacking.size(),
        }
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
        match &self.0 {
            Kind::Whole { source, offset, size } => {
                let room = size.saturating_sub(at).min(buffer.len() as u64) as usize;
                fill(&mut buffer[..room], |part, done| source.read_at(part, offset + at + done))
            }
            Kind::Unpacking(unpacking) => unpacking.read_at(buffer, at, stop),
        }
    }
}

/// How much of a film really stays in memory if so much of that is `free`. With less than it takes, Windows would write to
/// the disk anyway, and everything else would get slow.
pub fn room(limit: u64, free: u64) -> u64 {
    limit.min(free.saturating_sub(RESERVE))
}

/// Reads until there is no more room, or nothing more to be read.
fn fill(buffer: &mut [u8], mut read: impl FnMut(&mut [u8], u64) -> io::Result<usize>) -> io::Result<usize> {
    let mut done = 0;
    while done < buffer.len() {
        match read(&mut buffer[done..], done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

type FreeSpace = Box<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// A film on its way out of an archive.
struct Unpacking {
    /// As the archive says.
    expected: Option<u64>,
    /// How much of it may stay in memory.
    limit: u64,
    /// Where the rest goes, and how much room there is at the moment.
    temp: PathBuf,
    free: FreeSpace,
    body: RwLock<Body>,
    available: AtomicU64,
    state: Mutex<State>,
    /// More of it is there, or nothing more will come.
    more: Condvar,
    control: Arc<Control>,
}

enum Body {
    /// Every piece but the last one is full.
    Memory(Vec<Vec<u8>>),
    /// Deleted by the system together with this program, however that ends. As soon as it gets larger than `checked`, somebody
    /// has to look again whether there is enough space.
    Disk { file: File, checked: u64 },
}

#[derive(Default)]
struct State {
    is_over: bool,
    failure: Option<Error>,
    is_closed: bool,
}

impl Unpacking {
    fn new(expected: Option<u64>, limit: u64, temp: PathBuf) -> Unpacking {
        Unpacking {
            expected,
            limit,
            temp,
            free: Box::new(util::free_space),
            body: RwLock::new(Body::Memory(Vec::new())),
            available: AtomicU64::new(0),
            state: Mutex::default(),
            more: Condvar::new(),
            control: Arc::default(),
        }
    }

    fn run(self: Arc<Self>, info: &Arc<ArchiveInfo>, index: u32, password: Option<String>) {
        let work = || {
            let sink = Arc::new(Unpacker { index, result: Mutex::new(op_result::DATA_ERROR), into: self.clone() });
            Archive::reopen(info, password, &self.control)?.run(&[index], false, sink.clone())?;
            let result = *lock(&sink.result);
            match result {
                op_result::OK => Ok(()),
                op_result::WRONG_PASSWORD => Err(Error::WrongPassword),
                _ => Err(Error::Corrupt),
            }
        };
        let result = catch_unwind(AssertUnwindSafe(work));
        self.finish(result.unwrap_or_else(|_| Err(Error::Other(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into()))));
    }

    fn finish(&self, result: Result<()>) {
        let mut state = lock(&self.state);
        (state.is_over, state.failure) = (true, result.err());
        self.more.notify_all();
    }

    fn close(&self) {
        self.control.cancel();
        lock(&self.state).is_closed = true;
        self.more.notify_all();
    }

    /// Archives may be wrong about it, but that only shows in the end.
    fn size(&self) -> Option<u64> {
        if lock(&self.state).is_over { Some(self.available.load(Ordering::Acquire)) } else { self.expected }
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
        let end = at.saturating_add(buffer.len() as u64).min(self.expected.unwrap_or(u64::MAX));
        let failure = {
            let mut state = lock(&self.state);
            while !state.is_closed && !state.is_over && self.available.load(Ordering::Acquire) < end {
                if stop.load(Ordering::Acquire) {
                    return Err(stopped());
                }
                state = self.more.wait_timeout(state, HEARS_AFTER).unwrap_or_else(PoisonError::into_inner).0;
            }
            if state.is_closed {
                return Err(stopped());
            }
            state.failure.clone()
        };
        let there = self.available.load(Ordering::Acquire).saturating_sub(at).min(buffer.len() as u64) as usize;
        if there == 0 {
            // What came before that can still be watched.
            return failure.map_or(Ok(0), |e| Err(io::Error::other(e.to_string())));
        }
        match &*self.body.read().unwrap_or_else(PoisonError::into_inner) {
            Body::Memory(pieces) => fill(&mut buffer[..there], |part, done| {
                let from = (at + done) as usize;
                let piece = &pieces[from / PIECE][from % PIECE..];
                let count = piece.len().min(part.len());
                part[..count].copy_from_slice(&piece[..count]);
                Ok(count)
            }),
            Body::Disk { file, .. } => fill(&mut buffer[..there], |part, done| file.seek_read(part, at + done)),
        }
    }

    /// Adds to what is in memory. False if the film is in a file by now, or if Windows has no more memory to give.
    fn keep(&self, mut data: &[u8]) -> bool {
        let mut body = self.body.write().unwrap_or_else(PoisonError::into_inner);
        let Body::Memory(pieces) = &mut *body else { return false };
        while !data.is_empty() {
            if pieces.last().is_none_or(|piece| piece.len() == PIECE) {
                let mut piece = Vec::new();
                if piece.try_reserve_exact(PIECE).is_err() {
                    return false;
                }
                pieces.push(piece);
            }
            let Some(piece) = pieces.last_mut() else { return false };
            let (now, later) = data.split_at(data.len().min(PIECE - piece.len()));
            piece.extend_from_slice(now);
            data = later;
        }
        true
    }

    /// Adds to the file, after everything that is still in memory has gone there. That may take a while, but only this thread
    /// ever changes the body, so that others can read from it in the meantime. Nobody looks for what is not there yet.
    fn keep_in_file(&self, data: &[u8], at: u64) -> Result<()> {
        let moved = match &*self.body.read().unwrap_or_else(PoisonError::into_inner) {
            Body::Memory(pieces) => Some(self.spill(pieces)?),
            Body::Disk { .. } => None,
        };
        if let Some(moved) = moved {
            *self.body.write().unwrap_or_else(PoisonError::into_inner) = moved;
        }
        let end = at + data.len() as u64;
        if let Body::Disk { checked, .. } = &mut *self.body.write().unwrap_or_else(PoisonError::into_inner) {
            if end > *checked {
                *checked = end + self.step(data.len() as u64)?;
            }
        }
        if let Body::Disk { file, .. } = &*self.body.read().unwrap_or_else(PoisonError::into_inner) {
            write_at(file, data, at).map_err(|e| self.failed(&e))?;
        }
        Ok(())
    }

    /// How much may follow after the next `count` bytes until somebody has to look at the free space again. That is less if
    /// there is not much of it left.
    fn step(&self, count: u64) -> Result<u64> {
        let needed = RESERVE.saturating_add(count);
        match (self.free)(&self.temp) {
            Some(free) if free < needed => Err(Error::NoSpace { needed, free }),
            Some(free) => Ok((free - needed).min(STEP)),
            None => Ok(STEP),
        }
    }

    /// Writes everything that is in memory so far into a file.
    fn spill(&self, pieces: &[Vec<u8>]) -> Result<Body> {
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        let there: u64 = pieces.iter().map(|piece| piece.len() as u64).sum();
        let size = self.expected.unwrap_or(0).max(there);
        // Better now than after minutes of watching. Others may take the space until it is needed, so that does not say
        // anything about later.
        self.step(size)?;
        let checked = there + self.step(there)?;
        let name = format!("DobongZip-{}.film", util::unique_id());
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true).share_mode(0).attributes(FILE_ATTRIBUTE_TEMPORARY).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        let write_all = |file: File| {
            for (i, piece) in pieces.iter().enumerate() {
                write_at(&file, piece, (i * PIECE) as u64)?;
            }
            Ok(file)
        };
        let file = std::fs::create_dir_all(&self.temp).and_then(|()| options.open(self.temp.join(name))).and_then(write_all).map_err(|e| self.failed(&e))?;
        Ok(Body::Disk { file, checked })
    }

    fn failed(&self, error: &io::Error) -> Error {
        Error::io(tr("임시 파일을 쓰지", "write a temporary file"), &self.temp, error)
    }
}

fn write_at(file: &File, mut data: &[u8], mut at: u64) -> io::Result<()> {
    while !data.is_empty() {
        let n = file.seek_write(data, at)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        (data, at) = (&data[n..], at + n as u64);
    }
    Ok(())
}

impl Target for Unpacking {
    fn write(&self, data: &[u8]) -> Result<()> {
        let at = self.available.load(Ordering::Acquire);
        let end = at + data.len() as u64;
        let fits = end.max(self.expected.unwrap_or(0)) <= self.limit;
        if !fits || !self.keep(data) {
            self.keep_in_file(data, at)?;
        }
        let _state = lock(&self.state);
        self.available.store(end, Ordering::Release);
        self.more.notify_all();
        Ok(())
    }
}

struct Unpacker {
    index: u32,
    result: Mutex<i32>,
    into: Arc<Unpacking>,
}

impl Sink for Unpacker {
    fn begin(&self, index: u32) -> Result<Option<Arc<dyn Target>>> {
        Ok((index == self.index).then(|| self.into.clone() as Arc<dyn Target>))
    }

    fn end(&self, index: u32, result: i32) -> Result<()> {
        if index == self.index {
            *lock(&self.result) = result;
        }
        Ok(())
    }

    fn proceed(&self) -> bool {
        self.into.control.proceed()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use dz_engine::create::{create, CreateOptions, Kind as Format, Level};
    use dz_engine::OpenOptions as Opening;

    /// A file that cannot be read from a certain place on.
    struct Torn(Files, u64);

    impl ReadAt for Torn {
        fn size(&self) -> u64 {
            self.0.size()
        }

        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            if offset >= self.1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let there = buffer.len().min((self.1 - offset) as usize);
            self.0.read_at(&mut buffer[..there], offset)
        }
    }

    impl MediaStream {
        pub fn torn(path: &Path, from: u64) -> MediaStream {
            let source: Arc<dyn ReadAt> = Arc::new(Torn(Files::from_file(File::open(path).unwrap()).unwrap(), from));
            let size = source.size();
            MediaStream(Kind::Whole { source, offset: 0, size })
        }
    }

    /// A folder that goes away with the test.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new(name: &str) -> Folder {
            let folder = std::env::temp_dir().join(format!("dz-{name}-{}", util::unique_id()));
            std::fs::create_dir_all(&folder).unwrap();
            Folder(folder)
        }

        pub fn write(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
            path
        }

        pub fn pack(&self, sources: &[PathBuf], name: &str, kind: Format, change: impl FnOnce(&mut CreateOptions)) -> PathBuf {
            let mut options = CreateOptions::new(self.0.join(name), kind);
            change(&mut options);
            create(sources, &options, &Default::default()).unwrap().output
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = util::remove_tree(&self.0);
        }
    }

    /// Can be compressed a little, so that nothing is stored as it is by itself.
    pub fn film(len: usize) -> Vec<u8> {
        let mut state = 7u32;
        let mut next = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 24) as u8 & 0x3F
        };
        (0..len).map(|_| next()).collect()
    }

    fn read(stream: &MediaStream, at: u64, count: usize) -> Vec<u8> {
        let mut buffer = vec![0; count];
        let n = stream.read_at(&mut buffer, at, &PATIENT).unwrap();
        buffer.truncate(n);
        buffer
    }

    fn is_direct(stream: &MediaStream) -> bool {
        matches!(stream.0, Kind::Whole { .. })
    }

    fn open(path: &Path, password: Option<&str>) -> Arc<ArchiveInfo> {
        Archive::open(path, &Opening { password: password.map(str::to_string), ..Default::default() }).unwrap().info.clone()
    }

    fn wait_for(what: impl Fn() -> bool) {
        let began = Instant::now();
        while !what() {
            assert!(began.elapsed() < Duration::from_secs(10), "this takes too long");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn films_are_read_however_they_are_packed() {
        let dir = Folder::new("stream");
        let film = film(3_000_000);
        let sources = [dir.write("첫 화.mp4", "something in front of it"), dir.write("둘째 화.mp4", &film)];
        let plain = |o: &mut CreateOptions| o.level = Level::Store;
        let secret = |o: &mut CreateOptions| (o.level, o.password) = (Level::Store, Some("열쇠1".replace("열쇠", "key")));
        let cases = [
            ("stored.zip", dir.pack(&sources, "stored.zip", Format::Zip, plain), None, true),
            ("cut.zip", dir.pack(&sources, "cut.zip", Format::Zip, |o| (o.level, o.volume_size) = (Level::Store, Some(1_000_000))), None, true),
            ("deflated.zip", dir.pack(&sources, "deflated.zip", Format::Zip, |o| o.level = Level::Fast), None, false),
            ("secret.zip", dir.pack(&sources, "secret.zip", Format::Zip, secret), Some("key1"), false),
            ("solid.7z", dir.pack(&sources, "solid.7z", Format::SevenZip, |o| o.level = Level::Fast), None, false),
        ];
        for (name, path, password, direct) in cases {
            let info = open(&path, password);
            let index = info.items.iter().find(|i| i.path == "둘째 화.mp4").unwrap().index;
            let stream = MediaStream::of_item(&info, index, password.map(str::to_string), 1 << 30);
            assert_eq!((is_direct(&stream), stream.size()), (direct, Some(film.len() as u64)), "{name}");
            // Films often begin with what is written at their end.
            assert_eq!(read(&stream, 2_999_000, 5000), film[2_999_000..], "{name}: the end");
            assert_eq!(read(&stream, 0, 70_000), film[..70_000], "{name}: the beginning");
            assert_eq!(read(&stream, 1_234_567, 262_144), film[1_234_567..1_234_567 + 262_144], "{name}: the middle");
            assert_eq!(read(&stream, 1_000_000, 1_900_000), film[1_000_000..2_900_000], "{name}: from one piece to another");
            assert!(read(&stream, 3_000_000, 10).is_empty() && read(&stream, u64::MAX, 10).is_empty(), "{name}: behind the end");
            wait_for(|| stream.is_complete());
            assert_eq!((stream.available(), stream.failure()), (3_000_000, None), "{name}");
        }
        let stream = MediaStream::of_file(&sources[1]).unwrap();
        assert_eq!((stream.size(), read(&stream, 1000, 1000)), (Some(3_000_000), film[1000..2000].to_vec()));
        assert!(MediaStream::of_file(&dir.0.join("없는 파일.mp4")).is_err());
    }

    #[test]
    fn the_beginning_can_be_watched_before_the_end_is_there() {
        let (film, dir) = (film(3_000_000), Folder::new("growing"));
        let size = film.len() as u64;
        let files = || std::fs::read_dir(&dir.0).unwrap().count();
        // Some archives do not say how large it is. Then it only turns out on the way that it is too large.
        for (expected, limit, at_first, at_last) in
            [(Some(size), size, 0, 0), (Some(size), size - 1, 1, 1), (None, size, 0, 0), (None, 2_000_000, 0, 1)]
        {
            let unpacking = Arc::new(Unpacking::new(expected, limit, dir.0.clone()));
            let stream = Arc::new(MediaStream(Kind::Unpacking(unpacking.clone())));
            unpacking.write(&film[..600_000]).unwrap();
            assert_eq!((stream.available(), stream.is_complete(), files()), (600_000, false, at_first));
            assert_eq!(read(&stream, 100_000, 500_000), film[100_000..600_000]);
            let (other, waiting) = (stream.clone(), Arc::new(AtomicU64::new(0)));
            let state = waiting.clone();
            let end = std::thread::spawn(move || {
                state.store(1, Ordering::SeqCst);
                let mut buffer = vec![0; 1000];
                let n = other.read_at(&mut buffer, 2_999_000, &PATIENT).unwrap();
                (n, buffer)
            });
            wait_for(|| waiting.load(Ordering::SeqCst) == 1);
            for part in film[600_000..].chunks(500_000) {
                std::thread::sleep(Duration::from_millis(5));
                assert!(!end.is_finished());
                unpacking.write(part).unwrap();
            }
            unpacking.finish(Ok(()));
            assert_eq!(end.join().unwrap(), (1000, film[2_999_000..].to_vec()));
            assert_eq!(read(&stream, 0, 4_000_000), film);
            // There is a file only if it does not fit into memory, and never longer than it is needed.
            assert_eq!(files(), at_last);
            drop((stream, unpacking));
            assert_eq!(files(), 0);
        }
    }

    #[test]
    fn the_free_space_is_looked_at_again_and_again() {
        let dir = Folder::new("space");
        let mb = 1 << 20;
        let checked = |unpacking: &Unpacking| match &*unpacking.body.read().unwrap() {
            Body::Disk { checked, .. } => *checked,
            Body::Memory(_) => 0,
        };
        // Whether or not the archive says how large the film is.
        for expected in [Some(2 << 30), None] {
            let free = Arc::new(AtomicU64::new(100 << 30));
            let (own, asked) = (free.clone(), Arc::new(AtomicU64::new(0)));
            let count = asked.clone();
            let mut unpacking = Unpacking::new(expected, if expected.is_some() { 64 * mb } else { 3 }, dir.0.clone());
            unpacking.free = Box::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                Some(own.load(Ordering::SeqCst))
            });
            unpacking.write(b"four").unwrap();
            assert_eq!(checked(&unpacking), STEP, "{expected:?}");
            // Nobody asks for every little piece.
            let before = asked.load(Ordering::SeqCst);
            unpacking.write(&[1; 1000]).unwrap();
            assert_eq!(asked.load(Ordering::SeqCst), before);
            // As if it had gone on until there. Somebody else has taken most of the space by now.
            let skip_to = |at: u64| unpacking.available.store(at, Ordering::SeqCst);
            skip_to(4 + STEP);
            free.store(RESERVE + 10 * mb, Ordering::SeqCst);
            unpacking.write(&[2; 1 << 20]).unwrap();
            assert_eq!(checked(&unpacking), 4 + STEP + 10 * mb);
            // The next piece still fits, but not without touching what has to stay free.
            skip_to(4 + STEP + 10 * mb);
            free.store(RESERVE + mb - 1, Ordering::SeqCst);
            assert_eq!(unpacking.write(&[3; 1 << 20]), Err(Error::NoSpace { needed: RESERVE + mb, free: RESERVE + mb - 1 }));
            assert_eq!(unpacking.available.load(Ordering::SeqCst), 4 + STEP + 10 * mb);
        }
        // What does not fit at all is not even begun.
        let mut unpacking = Unpacking::new(Some(5 * mb), 3, dir.0.clone());
        unpacking.free = Box::new(move |_| Some(RESERVE + 4 * mb));
        assert!(matches!(unpacking.write(b"four"), Err(Error::NoSpace { .. })));
    }

    #[test]
    fn a_film_leaves_memory_for_everything_else() {
        let gb = 1 << 30;
        assert_eq!([room(gb, 14 * gb), room(4 * gb, 3 * gb), room(gb, gb + 5), room(gb, gb / 2)], [gb, 2 * gb, 5, 0]);
    }

    #[test]
    fn nobody_waits_for_a_film_that_was_closed() {
        let unpacking = Arc::new(Unpacking::new(Some(1000), 1 << 20, std::env::temp_dir()));
        let stream = Arc::new(MediaStream(Kind::Unpacking(unpacking.clone())));
        let other = stream.clone();
        let waiting = std::thread::spawn(move || other.read_at(&mut [0; 10], 500, &PATIENT).map_err(|e| e.kind()));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!waiting.is_finished());
        // One of several can go without disturbing the others.
        assert_eq!(stream.read_at(&mut [0; 10], 500, &AtomicBool::new(true)).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        assert!(!waiting.is_finished() && !unpacking.control.is_cancelled());
        stream.close();
        assert_eq!(waiting.join().unwrap(), Err(io::ErrorKind::ConnectionAborted));
        assert!(unpacking.control.is_cancelled());

        // The same with a real archive: unpacking stops at once.
        let dir = Folder::new("closed");
        let source = dir.write("a.mp4", film(40_000_000));
        let info = open(&dir.pack(&[source], "a.7z", Format::SevenZip, |o| o.level = Level::Fast), None);
        let stream = MediaStream::of_item(&info, 0, None, 1 << 30);
        wait_for(|| stream.available() > 0);
        stream.close();
        wait_for(|| stream.is_complete());
        assert!(stream.available() < 40_000_000 && stream.failure() == Some(Error::Cancelled));
    }

    #[test]
    fn what_is_there_can_be_watched_after_an_error() {
        let film = film(1000);
        let unpacking = Arc::new(Unpacking::new(Some(5000), 1 << 20, std::env::temp_dir()));
        let stream = MediaStream(Kind::Unpacking(unpacking.clone()));
        unpacking.write(&film).unwrap();
        unpacking.finish(Err(Error::Corrupt));
        assert_eq!((stream.size(), stream.failure()), (Some(1000), Some(Error::Corrupt)));
        assert_eq!(read(&stream, 500, 4000), film[500..]);
        assert!(stream.read_at(&mut [0; 10], 1000, &PATIENT).unwrap_err().to_string().contains("손상"));

        // A wrong password shows at the latest when everything has been read.
        let dir = Folder::new("wrong");
        let source = dir.write("a.mp4", &film);
        let info = open(&dir.pack(&[source], "a.zip", Format::Zip, |o| o.password = Some("right".into())), Some("right"));
        let stream = MediaStream::of_item(&info, 0, Some("wrong".into()), 1 << 30);
        wait_for(|| stream.is_complete());
        assert_eq!(stream.failure(), Some(Error::WrongPassword));
        // Nor is there anything to be seen if the disk is full.
        let full = Unpacking::new(Some(u64::MAX / 2), 10, dir.0.clone());
        assert!(matches!(full.write(&film), Err(Error::NoSpace { .. })));
    }
}
