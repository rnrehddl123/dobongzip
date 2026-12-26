//! Raw bytes of the pictures in an archive or folder. Shared by the thumbnails and the viewer, so that
//! solid archives, which can only be read from front to back, are read once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use dz_engine::streams::lock;
use dz_engine::{util, Archive, ArchiveInfo, Control};

use crate::pdf::Pdf;

/// Larger files are not treated as pictures.
const LARGEST: usize = 512 << 20;

pub type Bytes = Arc<Vec<u8>>;

pub struct Store(Arc<Inner>, #[cfg(test)] std::sync::atomic::AtomicUsize);

enum Inner {
    /// Pictures are numbered by their position in this list.
    Files(Vec<PathBuf>),
    /// Pictures are numbered by their index in the archive.
    Archive(Box<Shelf>),
    /// The pages of a PDF file, which only become pictures when they are needed.
    Pages(Pdf),
}

struct Shelf {
    info: Arc<ArchiveInfo>,
    password: Option<String>,
    control: Arc<Control>,
    /// Open archives that no thread is using right now.
    idle: Mutex<Vec<Handle>>,
    /// Several threads reading at once would make a hard disk seek back and forth.
    one_reader: Option<Mutex<()>>,
    solid: Option<Solid>,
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

impl Store {
    fn new(inner: Inner) -> Store {
        Store(
            Arc::new(inner),
            #[cfg(test)]
            Default::default(),
        )
    }

    /// How many pictures have been read as a whole.
    #[cfg(test)]
    pub fn reads(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn files(files: Vec<PathBuf>) -> Store {
        Store::new(Inner::Files(files))
    }

    /// `pictures` are the item indices that may be asked for.
    pub fn archive(info: Arc<ArchiveInfo>, password: Option<String>, pictures: &[u32]) -> Store {
        let solid = (!info.random_access()).then(|| {
            let wanted: HashSet<u32> = pictures.iter().copied().collect();
            let mut blocks: HashMap<Option<u32>, Vec<u32>> = HashMap::new();
            let mut block_of = HashMap::new();
            for item in info.items.iter().filter(|i| wanted.contains(&i.index)) {
                blocks.entry(item.block).or_default().push(item.index);
                block_of.insert(item.index, item.block);
            }
            blocks.values_mut().for_each(|b| b.sort_unstable());
            Solid { blocks, block_of, state: Mutex::default(), arrived: Condvar::new(), spill: Mutex::default() }
        });
        let one_reader = util::disk_info(&info.path).rotational.then(Mutex::default);
        let shelf = Shelf { info, password, control: Arc::default(), idle: Mutex::default(), one_reader, solid };
        Store::new(Inner::Archive(Box::new(shelf)))
    }

    pub fn pages(pdf: Pdf) -> Store {
        Store::new(Inner::Pages(pdf))
    }

    /// If that is where the pictures come from.
    pub fn pdf(&self) -> Option<&Pdf> {
        if let Inner::Pages(pdf) = &*self.0 { Some(pdf) } else { None }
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
            Inner::Files(_) | Inner::Pages(_) => true,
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
                std::thread::spawn(move || {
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
            Inner::Files(_) => true,
            Inner::Archive(shelf) => shelf.solid.is_none(),
            Inner::Pages(_) => false,
        }
    }

    /// At least the first `count` bytes of a picture, if it has so many. Otherwise the same as [`Store::read`].
    pub fn read_start(&self, picture: u32, count: usize, stop: &Control) -> Option<Bytes> {
        match &*self.0 {
            Inner::Files(files) => {
                let mut data = Vec::with_capacity(count);
                File::open(files.get(picture as usize)?).ok()?.take(count as u64).read_to_end(&mut data).ok()?;
                Some(Arc::new(data))
            }
            Inner::Archive(shelf) if shelf.solid.is_none() => shelf.read_with(|archive| archive.read_start(picture, count).ok()),
            _ => self.read(picture, stop),
        }
    }

    /// Blocks until the picture is there. `None` if it cannot be read or `stop` was cancelled.
    pub fn read(&self, picture: u32, stop: &Control) -> Option<Bytes> {
        #[cfg(test)]
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match &*self.0 {
            Inner::Files(files) => {
                let path = files.get(picture as usize)?;
                if path.metadata().ok()?.len() > LARGEST as u64 {
                    return None;
                }
                std::fs::read(path).ok().map(Arc::new)
            }
            Inner::Pages(pdf) => pdf.picture(picture, stop).map(Arc::new),
            Inner::Archive(shelf) => match &shelf.solid {
                None => shelf.read_with(|archive| archive.read(picture, LARGEST).ok()),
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

impl Drop for Store {
    fn drop(&mut self) {
        if let Inner::Archive(shelf) = &*self.0 {
            shelf.control.cancel();
        }
    }
}

impl Shelf {
    fn read_with(&self, read: impl FnOnce(&Archive) -> Option<Vec<u8>>) -> Option<Bytes> {
        let _turn = self.one_reader.as_ref().map(lock);
        let idle = lock(&self.idle).pop();
        let handle = match idle {
            Some(handle) => handle,
            None => Handle(Archive::reopen(&self.info, self.password.clone(), &self.control).ok()?),
        };
        let data = read(&handle.0);
        lock(&self.idle).push(handle);
        data.map(Arc::new)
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
                let (sender, receiver) = std::sync::mpsc::sync_channel::<(u32, Option<Vec<u8>>)>(2);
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
            solid.arrived.notify_all();
        }
    }
}

impl Solid {
    fn keep(&self, picture: u32, data: Option<Vec<u8>>) {
        let memory_limit = (util::memory().0 / 16).clamp(256 << 20, 1536 << 20) as usize;
        let fits = |length: usize| {
            let mut state = lock(&self.state);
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
        self.arrived.notify_all();
    }

    fn write_out(&self, data: &[u8]) -> Option<Piece> {
        let folder = std::env::temp_dir();
        if util::free_space(&folder)? < (2 << 30) + data.len() as u64 {
            return None;
        }
        let mut spill = lock(&self.spill);
        if spill.is_none() {
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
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
                let mut data = vec![0; length];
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
        assert_eq!(*folder.read_start(3, 100, &stop).unwrap(), content(3)[..100]);
        assert!(folder.read(99, &stop).is_none() && folder.read_start(99, 100, &stop).is_none());

        for kind in [Kind::Zip, Kind::SevenZip] {
            let output = root.join(format!("a.{}", kind.extension()));
            create(&files, &CreateOptions::new(output.clone(), kind), &Default::default()).unwrap();
            let info = Archive::open(&output, &OpenOptions::default()).unwrap().info.clone();
            assert_eq!(info.random_access(), kind == Kind::Zip);
            let find = |n: usize| info.items.iter().find(|i| i.path == format!("{n:02}.jpg")).unwrap().index;
            let all: Vec<u32> = info.items.iter().map(|i| i.index).collect();
            let store = Store::archive(info.clone(), None, &all);
            for n in [11, 0, 7, 7, 3] {
                for count in [100, 1 << 20] {
                    let start = store.read_start(find(n), count, &stop).unwrap();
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
    fn overflow_goes_to_disk() {
        let solid =
            Solid { blocks: HashMap::new(), block_of: HashMap::new(), state: Mutex::default(), arrived: Condvar::new(), spill: Mutex::default() };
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
}
