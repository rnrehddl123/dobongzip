//! Finds out how large the pages of a comic are without decoding any of them. A wide page anywhere in front decides which
//! ones lie next to each other, so this has to be known before somebody begins to read.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;
use dz_engine::Control;

use crate::decode;
use crate::drawing::Drawing;
use crate::loader::step_back;
use crate::stills;
use crate::store::{Reach, Store};
use crate::task::spawn;
use crate::window::Waker;

/// Pictures tell their size somewhere in here, unless there is a large preview or color profile in front of it.
const START: usize = 64 << 10;

/// A picture and its size when it stands upright, or nothing if it does not tell.
type Found = (u32, Option<(u32, u32)>);

pub struct Measure {
    found: Arc<Mutex<Vec<Found>>>,
    is_over: Arc<AtomicBool>,
    stop: Arc<Control>,
}

/// Even if the work breaks off, nobody has to wait for more.
struct Finish(Arc<AtomicBool>, Waker);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.wake();
    }
}

impl Measure {
    /// `pictures` come one after the other. The window is woken as soon as the first `urgent` of them are done.
    pub fn start(store: Arc<Store>, pictures: Vec<u32>, urgent: usize, waker: Waker) -> Measure {
        let measure = Measure { found: Arc::default(), is_over: Arc::default(), stop: Arc::default() };
        let (found, stop, finish) = (measure.found.clone(), measure.stop.clone(), Finish(measure.is_over.clone(), waker));
        spawn(move || {
            let _finish = finish;
            let mut woken = Instant::now();
            for (number, picture) in pictures.into_iter().enumerate() {
                if number == urgent {
                    step_back();
                }
                if number >= urgent {
                    // The pages themselves matter more than the sizes of those far behind them.
                    store.make_way(&stop);
                }
                let size = size_in(&store, picture, &stop);
                if stop.is_cancelled() {
                    return;
                }
                lock(&found).push((picture, size));
                if number + 1 == urgent || woken.elapsed() > Duration::from_millis(150) {
                    woken = Instant::now();
                    waker.wake();
                }
            }
        });
        measure
    }

    /// Never finds anything out.
    #[cfg(test)]
    pub fn endless() -> Measure {
        Measure { found: Arc::default(), is_over: Arc::default(), stop: Arc::default() }
    }

    /// What has been found out since the last time, and whether that is all.
    pub fn take(&self) -> (Vec<Found>, bool) {
        // In this order, so that nothing can come after the end.
        let is_over = self.is_over.load(Ordering::Acquire);
        (std::mem::take(&mut *lock(&self.found)), is_over)
    }
}

impl Drop for Measure {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Nothing is downloaded for that. Whoever gets to such a picture finds out how large it is.
fn size_in(store: &Store, picture: u32, stop: &Control) -> Option<(u32, u32)> {
    let start = store.read_start(picture, START, Reach::Here, stop)?;
    let size = decode::size_of(&start).or_else(|| {
        // Only photos have so much in front of their size.
        let is_cut = start.len() >= START && start.starts_with(&[0xFF, 0xD8]) && !stop.is_cancelled();
        decode::size_of(&is_cut.then(|| store.read_from(picture, Reach::Here, stop))??)
    });
    // Windows knows nothing of these.
    let size = size.or_else(|| stills::size_at_start(&store.name(picture), &start)).or_else(|| Drawing::of_file(&start).map(|drawing| drawing.whole_size()));
    size.filter(|(w, h)| *w > 0 && *h > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dz_engine::create::{create, CreateOptions, Kind};
    use dz_engine::{util, Archive, OpenOptions};
    use std::path::PathBuf;

    fn png(w: u32, h: u32) -> Vec<u8> {
        // Only the beginning matters, and that nobody reads more of it than necessary.
        let noise = (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8);
        [b"\x89PNG\r\n\x1A\n\0\0\0\x0DIHDR".as_slice(), &w.to_be_bytes(), &h.to_be_bytes(), &[8, 2, 0, 0, 0]].concat().into_iter().chain(noise).collect()
    }

    /// With a preview in front that is larger than what is read at first.
    fn photo(w: u16, h: u16) -> Vec<u8> {
        let part = [[0xFF, 0xE2, 0xF0, 0x00].as_slice(), &[7; 0xF000 - 2]].concat();
        let size = [[0xFF, 0xC0, 0x00, 0x0B, 0x08].as_slice(), &h.to_be_bytes(), &w.to_be_bytes(), &[3]].concat();
        [[0xFF, 0xD8].as_slice(), &part, &part, &size].concat()
    }

    /// Whatever does not say its size at the beginning has to be decoded for that later on. Reading all of it now is no help.
    #[test]
    fn only_photos_are_read_to_the_end() {
        let root = std::env::temp_dir().join(format!("dz-measure-{}", util::unique_id()));
        std::fs::create_dir_all(&root).unwrap();
        let avif = [b"\0\0\0\x1Cftypavif".as_slice(), &[0; 300_000]].concat();
        let heic = [b"\0\0\0\x1CftypheicX".as_slice(), &[7; 300_000]].concat();
        // The short one has been seen completely already.
        let contents = [avif, heic, b"\xFF\xD8 broken".to_vec(), png(200, 300), photo(1700, 1200)];
        let files: Vec<PathBuf> = (0..contents.len()).map(|n| root.join(format!("{n}.avif"))).collect();
        for (file, content) in files.iter().zip(&contents) {
            std::fs::write(file, content).unwrap();
        }
        let (store, stop) = (Store::files(files), Control::default());
        for (picture, size, reads) in [(0, None, 0), (1, None, 0), (2, None, 0), (3, Some((200, 300)), 0), (4, Some((1700, 1200)), 1)] {
            let before = store.reads();
            assert_eq!((size_in(&store, picture, &stop), store.reads() - before), (size, reads), "{picture}");
        }
        stop.cancel();
        assert_eq!((size_in(&store, 4, &stop), store.reads()), (None, 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn all(store: Arc<Store>, pictures: Vec<u32>) -> Vec<Found> {
        let measure = Measure::start(store, pictures, 2, Waker::none());
        let mut all = Vec::new();
        loop {
            let (found, is_over) = measure.take();
            all.extend(found);
            if is_over {
                return all;
            }
            std::thread::yield_now();
        }
    }

    #[test]
    fn sizes_are_read_from_folders_and_archives() {
        let root = std::env::temp_dir().join(format!("dz-measure-{}", util::unique_id()));
        std::fs::create_dir_all(&root).unwrap();
        let contents = [png(200, 300), photo(1700, 1200), b"nothing of that kind".to_vec(), png(300, 200)];
        let files: Vec<PathBuf> = (0..4).map(|n| root.join(format!("{n}.jpg"))).collect();
        for (file, content) in files.iter().zip(&contents) {
            std::fs::write(file, content).unwrap();
        }
        let wanted = [(0, Some((200, 300))), (1, Some((1700, 1200))), (2, None), (3, Some((300, 200)))];
        assert_eq!(all(Arc::new(Store::files(files.clone())), vec![0, 1, 2, 3, 99]), [&wanted[..], &[(99, None)]].concat());
        for kind in [Kind::Zip, Kind::SevenZip] {
            let output = root.join(format!("a.{}", kind.extension()));
            create(&files, &CreateOptions::new(output.clone(), kind), &Default::default()).unwrap();
            let info = Archive::open(&output, &OpenOptions::default()).unwrap().info.clone();
            let numbers: Vec<u32> = (0..4).map(|n| info.items.iter().find(|i| i.path == format!("{n}.jpg")).unwrap().index).collect();
            let store = Arc::new(Store::archive(info, None, &numbers));
            let found: Vec<_> = all(store, numbers).into_iter().map(|(_, size)| size).collect();
            assert_eq!(found, wanted.map(|(_, size)| size), "{kind:?}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
