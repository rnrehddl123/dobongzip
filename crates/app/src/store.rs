//! Raw bytes of the pictures in an archive or folder. Shared by the thumbnails and the viewer, so that
//! solid archives, which can only be read from front to back, are read once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use dz_engine::streams::lock;
use dz_engine::{util, Archive, ArchiveInfo, Control};

use crate::chan::sync_channel;
use crate::pdf::Pdf;
use crate::stills::Help;
use crate::task::spawn;
use crate::tree;

/// Larger files are not treated as pictures.
const LARGEST: usize = 512 << 20;

pub type Bytes = Arc<Vec<u8>>;

/// How far somebody goes for a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// To the cloud if need be, because somebody looks at this very picture.
    Anywhere,
    /// Only to the disk. What may be useful later on is not worth a download.
    Here,
}

/// Hears of every picture that has come out of a solid archive, and says whether it wants to hear of more.
pub type Listener = Box<dyn Fn() -> bool + Send + Sync>;

/// A part of the free memory, of which one gigabyte is left to everybody else.
pub fn affordable(share: u64, least: usize, most: usize) -> usize {
    part_of(util::memory().1, share, least, most)
}

fn part_of(free: u64, share: u64, least: usize, most: usize) -> usize {
    (free.saturating_sub(1 << 30) / share).clamp(least as u64, most as u64) as usize
}

/// With what helps where Windows does not know a picture.
pub struct Store(Arc<Inner>, Help, #[cfg(test)] AtomicUsize);

enum Inner {
    /// Pictures are numbered by their position in this list. The last ones are only in the cloud so far.
    Files(Vec<PathBuf>, Option<Turn>, Mutex<HashSet<u32>>),
    /// Pictures are numbered by their index in the archive.
    Archive(Box<Shelf>),
    /// The pages of a PDF file, which only become pictures when they are needed.
    Pages(Pdf),
    /// A single picture that is in no file, and its name. Its number is 0.
    Memory(Bytes, String),
}

struct Shelf {
    info: Arc<ArchiveInfo>,
    password: Option<String>,
    control: Arc<Control>,
    /// Open archives that no thread is using right now.
    idle: Mutex<Vec<Handle>>,
    one_reader: Option<Turn>,
    solid: Option<Solid>,
}

/// Several threads reading at once would make a hard disk seek back and forth, so they take turns there.
#[derive(Default)]
struct Turn {
    reading: Mutex<()>,
    /// Whole pictures that are being read or waited for.
    pictures: AtomicUsize,
}

impl Turn {
    /// `None` for disks that do not mind.
    fn on(path: &Path) -> Option<Turn> {
        util::disk_info(path).rotational.then(Turn::default)
    }

    fn read<T>(own: Option<&Turn>, is_whole: bool, read: impl FnOnce() -> T) -> T {
        /// Also when reading breaks off.
        struct Leave<'a>(&'a AtomicUsize);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let Some(turn) = own else { return read() };
        let _leave = is_whole.then(|| {
            turn.pictures.fetch_add(1, Ordering::Relaxed);
            Leave(&turn.pictures)
        });
        let _turn = lock(&turn.reading);
        read()
    }
}

/// 7-Zip's objects may move between threads as long as only one uses them at a time.
struct Handle(Archive);
unsafe impl Send for Handle {}

struct Solid {
    /// All pictures by block, in the order they come out of the decompressor.
    blocks: HashMap<Option<u32>, Vec<u32>>,
    block_of: HashMap<u32, Option<u32>>,
    /// Also needed by the window, so nobody reads or writes files while holding it.
    state: Mutex<SolidState>,
    arrived: Condvar,
    /// Must not be called while holding the state, because they ask for it.
    listeners: Mutex<Vec<Listener>>,
    /// Pictures that do not fit into memory are in a file that vanishes with the process. The number is its length.
    spill: Mutex<Option<(Arc<File>, u64)>>,
}

#[derive(Default)]
struct SolidState {
    queue: VecDeque<Option<u32>>,
    requested: HashSet<Option<u32>>,
    reading: bool,
    found: HashMap<u32, Piece>,
    in_memory: usize,
}

#[derive(Clone)]
enum Piece {
    Memory(Bytes),
    Disk { file: Arc<File>, offset: u64, length: usize },
    Missing,
}

/// Looks up an archive item by its 7-Zip index in O(1) for the common dense order, falling back to a scan.
pub fn archive_item(items: &[dz_engine::archive::Item], index: u32) -> Option<&dz_engine::archive::Item> {
    items.get(index as usize).filter(|item| item.index == index).or_else(|| items.iter().find(|item| item.index == index))
}

impl Store {
    fn new(inner: Inner) -> Store {
        Store(
            Arc::new(inner),
            Help::default(),
            #[cfg(test)]
            Default::default(),
        )
    }

    /// How many pictures have been read as a whole. One that was left in the cloud does not count.
    #[cfg(test)]
    pub fn reads(&self) -> usize {
        self.2.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn files(files: Vec<PathBuf>) -> Store {
        Store::files_and_cloud(files, HashSet::new())
    }

    /// All of them are on the same disk, but some, by their numbers, would have to be downloaded first.
    pub fn files_and_cloud(files: Vec<PathBuf>, in_cloud: HashSet<u32>) -> Store {
        let turn = files.first().and_then(|file| Turn::on(file));
        Store::new(Inner::Files(files, turn, Mutex::new(in_cloud)))
    }

    /// Whether a picture would have to be downloaded, which only happens for somebody who wants to see that very one. It can
    /// be read like all others, and then it is here. This is what was found last, without looking anew: files may go back to the
    /// cloud at any time, which only those who read them find out.
    pub fn is_in_cloud(&self, picture: u32) -> bool {
        matches!(&*self.0, Inner::Files(_, _, in_cloud) if lock(in_cloud).contains(&picture))
    }

    /// `pictures` are the item indices that may be asked for.
    pub fn archive(info: Arc<ArchiveInfo>, password: Option<String>, pictures: &[u32]) -> Store {
        let solid = (!info.is_random_access_read()).then(|| {
            let wanted: HashSet<u32> = pictures.iter().copied().collect();
            let mut blocks: HashMap<Option<u32>, Vec<u32>> = HashMap::new();
            let mut block_of = HashMap::new();
            for item in info.items.iter().filter(|i| wanted.contains(&i.index)) {
                blocks.entry(item.block).or_default().push(item.index);
                block_of.insert(item.index, item.block);
            }
            blocks.values_mut().for_each(|b| b.sort_unstable());
            Solid::new(blocks, block_of)
        });
        let one_reader = Turn::on(&info.path);
        let shelf = Shelf { info, password, control: Arc::default(), idle: Mutex::default(), one_reader, solid };
        Store::new(Inner::Archive(Box::new(shelf)))
    }

    pub fn pages(pdf: Pdf) -> Store {
        Store::new(Inner::Pages(pdf))
    }

    pub fn memory(picture: Bytes, name: String) -> Store {
        Store::new(Inner::Memory(picture, name))
    }

    pub fn help(&self) -> &Help {
        &self.1
    }

    /// The same pictures, for which ffmpeg is where `find` says.
    #[cfg(test)]
    pub fn with_tool(mut self, find: fn() -> Option<PathBuf>) -> Store {
        self.1 = Help::new(find);
        self
    }

    /// What a picture is called, at least at its end. Pages of a PDF file have no names.
    pub fn name(&self, picture: u32) -> String {
        match &*self.0 {
            Inner::Files(files, ..) => files.get(picture as usize).and_then(|file| file.file_name()).unwrap_or_default().to_string_lossy().into_owned(),
            Inner::Archive(shelf) => archive_item(&shelf.info.items, picture).map(|item| item.path.clone()).unwrap_or_default(),
            Inner::Memory(_, name) => name.clone(),
            Inner::Pages(_) => String::new(),
        }
    }

    /// How many bytes the source file holds, when cheaply known without reading it.
    pub fn byte_size(&self, picture: u32) -> Option<u64> {
        match &*self.0 {
            Inner::Files(files, ..) => Some(files.get(picture as usize)?.metadata().ok()?.len()),
            Inner::Archive(shelf) => archive_item(&shelf.info.items, picture)?.size,
            Inner::Memory(bytes, _) => Some(bytes.len() as u64),
            Inner::Pages(_) => None,
        }
    }

    /// If that is where the pictures come from.
    pub fn pdf(&self) -> Option<&Pdf> {
        if let Inner::Pages(pdf) = &*self.0 { Some(pdf) } else { None }
    }

    /// When a picture was written, in the ticks of Windows.
    pub fn modified(&self, picture: u32) -> Option<u64> {
        match &*self.0 {
            Inner::Files(files, ..) => Some(files.get(picture as usize)?.metadata().ok()?.last_write_time()),
            Inner::Archive(shelf) => archive_item(&shelf.info.items, picture)?.modified,
            Inner::Pages(_) | Inner::Memory(..) => None,
        }
    }

    /// Closes files that are open but not in use.
    pub fn release(&self) {
        if let Inner::Archive(shelf) = &*self.0 {
            lock(&shelf.idle).clear();
        }
    }

    /// Whether [`Store::read`] would answer without waiting for other pictures to be decompressed first.
    pub fn is_ready(&self, picture: u32) -> bool {
        match &*self.0 {
            Inner::Archive(shelf) => shelf.solid.as_ref().is_none_or(|s| lock(&s.state).found.contains_key(&picture)),
            Inner::Files(..) | Inner::Pages(_) | Inner::Memory(..) => true,
        }
    }

    /// Has somebody told as soon as [`Store::is_ready`] may have another answer.
    pub fn listen(&self, listener: Listener) {
        let Inner::Archive(shelf) = &*self.0 else { return };
        if let Some(solid) = &shelf.solid {
            lock(&solid.listeners).push(listener);
        }
    }

    /// Whoever is in no hurry lets others go first who want to read whole pictures from the same hard disk.
    pub fn make_way(&self, stop: &Control) {
        let turn = match &*self.0 {
            Inner::Files(_, turn, _) => turn.as_ref(),
            Inner::Archive(shelf) => shelf.one_reader.as_ref(),
            Inner::Pages(_) | Inner::Memory(..) => None,
        };
        while turn.is_some_and(|turn| turn.pictures.load(Ordering::Relaxed) > 0) && !stop.is_cancelled() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Starts reading the part of a solid archive that holds this picture.
    pub fn request(&self, picture: u32) {
        let Inner::Archive(shelf) = &*self.0 else { return };
        let Some(solid) = &shelf.solid else { return };
        let Some(block) = solid.block_of.get(&picture) else { return };
        let mut state = lock(&solid.state);
        if state.requested.insert(*block) {
            state.queue.push_back(*block);
            if !std::mem::replace(&mut state.reading, true) {
                let inner = self.0.clone();
                spawn(move || {
                    if let Inner::Archive(shelf) = &*inner {
                        shelf.read_blocks();
                    }
                });
            }
        }
    }

    /// Reading only the beginning of a picture saves reading the rest of it.
    pub fn has_starts(&self) -> bool {
        match &*self.0 {
            Inner::Files(..) | Inner::Memory(..) => true,
            Inner::Archive(shelf) => shelf.solid.is_none(),
            Inner::Pages(_) => false,
        }
    }

    /// At least the first `count` bytes of a picture, if it has so many. Otherwise the same as [`Store::read_from`].
    pub fn read_start(&self, picture: u32, count: usize, reach: Reach, stop: &Control) -> Option<Bytes> {
        match &*self.0 {
            Inner::Files(files, turn, in_cloud) => Turn::read(turn.as_ref(), false, || {
                let (path, _) = look_at(files, in_cloud, picture, reach)?;
                let mut data = Vec::with_capacity(count);
                File::open(path).ok()?.take(count as u64).read_to_end(&mut data).ok()?;
                #[cfg(test)]
                tree::tests::arrive(path);
                Some(Arc::new(data))
            }),
            Inner::Archive(shelf) if shelf.solid.is_none() => shelf.read_with(false, |archive| archive.read_start(picture, count).ok()),
            _ => self.read_from(picture, reach, stop),
        }
    }

    /// For somebody who wants to have this very picture, wherever it is.
    pub fn read(&self, picture: u32, stop: &Control) -> Option<Bytes> {
        self.read_from(picture, Reach::Anywhere, stop)
    }

    /// Blocks until the picture is there. `None` if it cannot be read, if it is out of reach or `stop` was cancelled.
    pub fn read_from(&self, picture: u32, reach: Reach, stop: &Control) -> Option<Bytes> {
        #[cfg(test)]
        let count = || _ = self.2.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if !matches!(&*self.0, Inner::Files(..)) {
            count();
        }
        match &*self.0 {
            Inner::Files(files, turn, in_cloud) => Turn::read(turn.as_ref(), true, || {
                // Whoever has waited for a turn may not be needed any more.
                if stop.is_cancelled() {
                    return None;
                }
                let (path, size) = look_at(files, in_cloud, picture, reach)?;
                if size > LARGEST as u64 {
                    return None;
                }
                #[cfg(test)]
                count();
                let data = std::fs::read(path).ok()?;
                #[cfg(test)]
                tree::tests::arrive(path);
                lock(in_cloud).remove(&picture);
                Some(Arc::new(data))
            }),
            Inner::Pages(pdf) => pdf.picture(picture, stop).map(Arc::new),
            Inner::Memory(data, _) => (picture == 0 && !stop.is_cancelled()).then(|| data.clone()),
            Inner::Archive(shelf) => match &shelf.solid {
                None => shelf.read_with(true, |archive| archive.read(picture, LARGEST).ok()),
                Some(solid) => {
                    self.request(picture);
                    let mut state = lock(&solid.state);
                    loop {
                        if let Some(piece) = state.found.get(&picture).cloned() {
                            drop(state);
                            return piece.fetch();
                        }
                        if stop.is_cancelled() || shelf.control.is_cancelled() || !solid.block_of.contains_key(&picture) {
                            return None;
                        }
                        state = solid.arrived.wait_timeout(state, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
                    }
                }
            },
        }
    }
}

/// A file that is about to be read, and its size. Files go back to the cloud whenever somebody needs their room, also after the
/// folder was listed. So this looks anew, as late as possible.
fn look_at<'a>(files: &'a [PathBuf], in_cloud: &Mutex<HashSet<u32>>, picture: u32, reach: Reach) -> Option<(&'a Path, u64)> {
    let path = files.get(picture as usize)?;
    let about = path.metadata().ok()?;
    if reach == Reach::Here && tree::is_in_cloud(about.file_attributes()) {
        lock(in_cloud).insert(picture);
        return None;
    }
    Some((path, about.len()))
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Inner::Archive(shelf) = &*self.0 {
            shelf.control.cancel();
        }
    }
}

impl Shelf {
    fn read_with(&self, is_whole: bool, read: impl FnOnce(&Archive) -> Option<Vec<u8>>) -> Option<Bytes> {
        Turn::read(self.one_reader.as_ref(), is_whole, || {
            let idle = lock(&self.idle).pop();
            let handle = match idle {
                Some(handle) => handle,
                None => Handle(Archive::reopen(&self.info, self.password.clone(), &self.control).ok()?),
            };
            let data = read(&handle.0);
            lock(&self.idle).push(handle);
            data.map(Arc::new)
        })
    }

    /// Works through the requested blocks of a solid archive.
    fn read_blocks(&self) {
        let solid = self.solid.as_ref().unwrap();
        let archive = Archive::reopen(&self.info, self.password.clone(), &self.control).ok();
        loop {
            let block = {
                let mut state = lock(&solid.state);
                match state.queue.pop_front() {
                    Some(block) if !self.control.is_cancelled() => block,
                    _ => {
                        state.reading = false;
                        return;
                    }
                }
            };
            let pictures = &solid.blocks[&block];
            if let Some(archive) = &archive {
                // The callback must not borrow from here, so collect through a channel.
                let (sender, receiver) = sync_channel::<(u32, Option<Vec<u8>>)>(2);
                std::thread::scope(|scope| {
                    scope.spawn(|| receiver.into_iter().for_each(|(picture, data)| solid.keep(picture, data)));
                    let _ = archive.read_each(pictures, LARGEST, self.control.clone(), move |picture, data| {
                        let _ = sender.send((picture, data));
                    });
                });
            }
            // Whatever did not come out of the archive is not going to.
            let mut state = lock(&solid.state);
            for picture in pictures {
                state.found.entry(*picture).or_insert(Piece::Missing);
            }
            drop(state);
            solid.tell();
        }
    }
}

impl Solid {
    fn new(blocks: HashMap<Option<u32>, Vec<u32>>, block_of: HashMap<u32, Option<u32>>) -> Solid {
        Solid { blocks, block_of, state: Mutex::default(), arrived: Condvar::new(), listeners: Mutex::default(), spill: Mutex::default() }
    }

    /// Something has come out, or is not going to.
    fn tell(&self) {
        self.arrived.notify_all();
        lock(&self.listeners).retain(|listener| listener());
    }

    fn keep(&self, picture: u32, data: Option<Vec<u8>>) {
        let free = util::memory().1;
        let fits = |length: usize| {
            let mut state = lock(&self.state);
            // What is in there already was free before, so the limit does not shrink while it is being used.
            let memory_limit = part_of(free + state.in_memory as u64, 4, 64 << 20, 1536 << 20);
            let fits = state.in_memory + length <= memory_limit;
            state.in_memory += if fits { length } else { 0 };
            fits
        };
        let piece = match data {
            None => Piece::Missing,
            Some(data) if fits(data.len()) => Piece::Memory(Arc::new(data)),
            Some(data) => self.write_out(&data).unwrap_or(Piece::Missing),
        };
        lock(&self.state).found.insert(picture, piece);
        self.tell();
    }

    fn write_out(&self, data: &[u8]) -> Option<Piece> {
        let folder = crate::portable::temp();
        if util::free_space(&folder)? < (2 << 30) + data.len() as u64 {
            return None;
        }
        let mut spill = lock(&self.spill);
        if spill.is_none() {
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
            std::fs::create_dir_all(&folder).ok()?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .share_mode(0)
                .attributes(FILE_ATTRIBUTE_TEMPORARY)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(folder.join(format!("DobongZip-{}.pictures", util::unique_id())))
                .ok()?;
            *spill = Some((Arc::new(file), 0));
        }
        let (file, end) = spill.as_mut()?;
        let mut done = 0;
        while done < data.len() {
            match file.seek_write(&data[done..], *end + done as u64) {
                Ok(n) if n > 0 => done += n,
                _ => return None,
            }
        }
        let piece = Piece::Disk { file: file.clone(), offset: *end, length: data.len() };
        *end += data.len() as u64;
        Some(piece)
    }
}

impl Piece {
    fn fetch(self) -> Option<Bytes> {
        match self {
            Piece::Memory(data) => Some(data),
            Piece::Disk { file, offset, length } => {
                // There may not be enough memory, which would end the program with `vec!`.
                let mut data = Vec::new();
                data.try_reserve_exact(length).ok()?;
                data.resize(length, 0);
                let mut done = 0;
                while done < length {
                    match file.seek_read(&mut data[done..], offset + done as u64) {
                        Ok(n) if n > 0 => done += n,
                        _ => return None,
                    }
                }
                Some(Arc::new(data))
            }
            Piece::Missing => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dz_engine::create::{create, CreateOptions, Kind};
    use dz_engine::OpenOptions;

    /// Reads pictures out of order from every kind of source.
    #[test]
    fn reads_from_folders_and_archives() {
        let root = std::env::temp_dir().join(format!("dz-store-{}", util::unique_id()));
        let source = root.join("p");
        std::fs::create_dir_all(&source).unwrap();
        let content = |n: usize| (0..5000 + n).map(|i| (i * n % 251) as u8).collect::<Vec<u8>>();
        let files: Vec<PathBuf> = (0..12).map(|n| source.join(format!("{n:02}.jpg"))).collect();
        for (n, file) in files.iter().enumerate() {
            std::fs::write(file, content(n)).unwrap();
        }
        let stop = Control::default();
        let folder = Store::files(files.clone());
        assert_eq!(*folder.read(3, &stop).unwrap(), content(3));
        assert_eq!(*folder.read_start(3, 100, Reach::Here, &stop).unwrap(), content(3)[..100]);
        assert!(folder.read(99, &stop).is_none() && folder.read_start(99, 100, Reach::Here, &stop).is_none());

        for kind in [Kind::Zip, Kind::SevenZip] {
            let output = root.join(format!("a.{}", kind.extension()));
            create(&files, &CreateOptions::new(output.clone(), kind), &Default::default()).unwrap();
            let info = Archive::open(&output, &OpenOptions::default()).unwrap().info.clone();
            assert_eq!(info.random_access(), kind == Kind::Zip);
            let find = |n: usize| info.items.iter().find(|i| i.path == format!("{n:02}.jpg")).unwrap().index;
            let all: Vec<u32> = info.items.iter().map(|i| i.index).collect();
            let store = Store::archive(info.clone(), None, &all);
            assert_eq!(store.has_starts(), info.is_random_access_read());
            for n in [11, 0, 7, 7, 3] {
                for count in [100, 1 << 20] {
                    let start = store.read_start(find(n), count, Reach::Here, &stop).unwrap();
                    assert!(start.len() >= count.min(content(n).len()) && content(n).starts_with(&start));
                }
                assert_eq!(*store.read(find(n), &stop).unwrap(), content(n), "{kind:?} {n}");
                assert!(store.is_ready(find(n)));
            }
            assert!(store.read(9999, &stop).is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_picture_in_the_cloud_is_here_once_somebody_has_read_it() {
        let dir = crate::stream::tests::Folder::new("cloud-store");
        let files = vec![dir.write("0.jpg", "here"), dir.write("1.jpg", "far away"), dir.0.join("2.jpg")];
        let (store, stop) = (Store::files_and_cloud(files.clone(), HashSet::from([1, 2])), Control::default());
        let in_cloud = || [0, 1, 2, 99].map(|n| store.is_in_cloud(n));
        assert_eq!(in_cloud(), [false, true, true, false]);
        // Asking for it does not change anything, but reading does. One that did not arrive is still there.
        store.request(1);
        assert_eq!((store.is_ready(1), in_cloud()), (true, [false, true, true, false]));
        assert_eq!(*store.read(1, &stop).unwrap(), b"far away");
        assert!(store.read(2, &stop).is_none());
        assert_eq!(in_cloud(), [false, false, true, false]);
        assert!(!Store::files(files).is_in_cloud(1));
    }

    /// Somebody frees room on the disk while the folder is open.
    #[test]
    fn a_picture_may_go_to_the_cloud_at_any_time() {
        let dir = crate::stream::tests::Folder::new("cloud-later");
        let files = vec![dir.write("0.jpg", "here"), dir.write("1.jpg", "far away")];
        let (store, stop) = (Store::files(files.clone()), Control::default());
        let in_cloud = || [0, 1].map(|n| (store.is_in_cloud(n), tree::tests::is_away(&files[n as usize])));
        tree::tests::put_in_cloud(&files[1]);
        assert_eq!(in_cloud(), [(false, false), (false, true)]);
        // Nobody reads it in advance, neither as a whole nor its beginning.
        assert!(store.read_start(1, 3, Reach::Here, &stop).is_none());
        assert_eq!((in_cloud(), store.reads()), ([(false, false), (true, true)], 0));
        assert!(store.read_from(1, Reach::Here, &stop).is_none());
        assert_eq!((store.read_from(0, Reach::Here, &stop).unwrap().len(), store.reads()), (4, 1));
        assert_eq!(in_cloud(), [(false, false), (true, true)]);
        // Somebody looks at it, and afterwards it is like all others.
        assert_eq!((store.read(1, &stop).unwrap().len(), store.reads()), (8, 2));
        assert_eq!(in_cloud(), [(false, false); 2]);
        assert!(store.read_from(1, Reach::Here, &stop).is_some());
        // The same once more, for somebody who only needs the beginning.
        tree::tests::put_in_cloud(&files[1]);
        assert_eq!(*store.read_start(1, 3, Reach::Anywhere, &stop).unwrap(), b"far");
        assert_eq!(in_cloud(), [(false, false); 2]);
    }

    #[test]
    fn overflow_goes_to_disk() {
        let solid = Solid::new(HashMap::new(), HashMap::new());
        let first = solid.write_out(&[1; 1000]).unwrap();
        let second = solid.write_out(&[2; 500]).unwrap();
        // The window can go on while a picture comes from the disk.
        let state = lock(&solid.state);
        assert_eq!(*first.clone().fetch().unwrap(), vec![1; 1000]);
        assert_eq!(*second.fetch().unwrap(), vec![2; 500]);
        let third = solid.write_out(&[3; 10]).unwrap();
        assert_eq!(*third.fetch().unwrap(), vec![3; 10]);
        drop(state);
        // Whoever still has a piece can read it, even when the archive has been closed.
        drop(solid);
        assert_eq!(*first.fetch().unwrap(), vec![1; 1000]);
    }

    #[test]
    fn listeners_hear_of_pictures_until_they_have_enough() {
        let solid = Arc::new(Solid::new(HashMap::new(), HashMap::new()));
        let heard = Arc::new(AtomicUsize::new(0));
        let (own, state) = (heard.clone(), Arc::downgrade(&solid));
        lock(&solid.listeners).push(Box::new(move || {
            // Whoever is told looks at once whether it is there, so nothing may be locked any more.
            let found = state.upgrade().unwrap().state.try_lock().unwrap().found.len();
            own.store(found, Ordering::Relaxed);
            found < 2
        }));
        for picture in 0..3 {
            solid.keep(picture, Some(vec![7; 10]));
        }
        assert_eq!((heard.load(Ordering::Relaxed), lock(&solid.listeners).len()), (2, 0));
    }

    #[test]
    fn some_memory_is_left_to_others() {
        let mb = 1u64 << 20;
        let part = |free: u64| part_of(free * mb, 4, 64 << 20, 1536 << 20) as u64 / mb;
        assert_eq!([0, 1024, 1200, 2048, 5120, 64 << 10].map(part), [64, 64, 64, 256, 1024, 1536]);
    }

    /// Reading sizes in advance must not keep anybody from seeing a page.
    #[test]
    fn whoever_is_in_no_hurry_waits_for_whole_pictures() {
        let (turn, stop) = (Turn::default(), Control::default());
        turn.pictures.store(1, Ordering::Relaxed);
        let store = Store::new(Inner::Files(vec![PathBuf::from("nothing")], Some(turn), Mutex::default()));
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| store.make_way(&stop));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiting.is_finished());
            let Inner::Files(_, Some(turn), _) = &*store.0 else { unreachable!() };
            turn.pictures.store(0, Ordering::Relaxed);
            waiting.join().unwrap();
            // Those who read are counted, and leave when they are done.
            Turn::read(Some(turn), true, || assert_eq!(turn.pictures.load(Ordering::Relaxed), 1));
            Turn::read(Some(turn), false, || assert_eq!(turn.pictures.load(Ordering::Relaxed), 0));
        });
        assert!(store.read(0, &stop).is_none());
        store.make_way(&stop);
        // Everybody else goes on at once.
        Store::files(vec![PathBuf::new()]).make_way(&stop);
    }
}
