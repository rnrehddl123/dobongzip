//! Decodes pictures on background threads and keeps them on the GPU, as thumbnails or in full. Faded scans can be improved
//! on the way.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use dz_engine::streams::lock;
use dz_engine::util::cpu_count;
use dz_engine::Control;

use crate::decode::{decode, Decoded, ImagingThread};
use crate::gfx::{self, Canvas, Color, Image, Rect};
use crate::polish::{Look, Polisher};
use crate::store::Store;
use crate::window::Waker;

/// How much of a picture is needed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Detail {
    /// For thumbnails: at least this large on the shorter side. Very long pictures are cut to twice that.
    Thumb(u32),
    /// Scaled down to fit into a box.
    Fit(u32, u32),
    /// Scaled down to this width, whatever the height.
    Width(u32),
    Full,
}

pub type Key = (u32, Detail);

/// Where a loader gets its pictures from.
pub trait Source: Send + Sync {
    /// Whether [`Source::load`] would not have to wait for other pictures.
    fn is_ready(&self, _: u32) -> bool {
        true
    }

    /// Begins to make a picture ready.
    fn request(&self, _: u32) {}

    /// Blocks until the picture is there. `None` if there is none, or if `stop` was cancelled.
    fn load(&self, picture: u32, detail: Detail, stop: &Control) -> Option<Decoded>;
}

impl Source for Store {
    fn is_ready(&self, picture: u32) -> bool {
        self.is_ready(picture)
    }

    fn request(&self, picture: u32) {
        self.request(picture);
    }

    fn load(&self, picture: u32, detail: Detail, stop: &Control) -> Option<Decoded> {
        match self.pdf() {
            Some(pdf) => pdf.draw(picture, detail, stop),
            None => self.read(picture, stop).and_then(|data| decode(&data, detail).ok()),
        }
    }
}

/// A decoded picture on the GPU.
pub struct Picture {
    /// Size of the original in pixels, turned upright.
    pub width: u32,
    pub height: u32,
    /// Scaled down, so zooming in needs more detail.
    pub reduced: bool,
    /// The part inside of the margins, from 0 to 1.
    pub content: Option<Rect>,
    /// Black on nothing at all, like letters.
    pub is_ink: bool,
    frames: Vec<Frame>,
    bytes: usize,
    used: u64,
    /// The number of the look that it has, see [`Loader::improve`].
    look: u32,
}

struct Frame {
    /// Textures have a maximum size, so long comic strips consist of several.
    tiles: Vec<Tile>,
    seconds: f32,
}

struct Tile {
    image: Image,
    /// Part of the whole picture that it covers, from 0 to 1.
    area: Rect,
}

impl Picture {
    fn upload(c: &Canvas, decoded: &Decoded) -> Option<Picture> {
        let mut frames = Vec::new();
        for (pixels, seconds) in &decoded.frames {
            let (w, h) = (pixels.width as f32, pixels.height as f32);
            let mut tiles = Vec::new();
            for piece in gfx::pieces(pixels.width, pixels.height, c.largest_image()) {
                let area = Rect::new(piece.x as f32 / w, piece.y as f32 / h, piece.width as f32 / w, piece.height as f32 / h);
                tiles.push(Tile { image: c.upload_piece(pixels, piece)?, area });
            }
            if tiles.is_empty() {
                return None;
            }
            frames.push(Frame { tiles, seconds: *seconds });
        }
        let bytes = decoded.frames.iter().map(|(p, _)| p.data.len()).sum();
        let reduced = decoded.frames.first().is_some_and(|(p, _)| p.width < decoded.width || p.height < decoded.height);
        let Decoded { width, height, content, is_ink, .. } = *decoded;
        Some(Picture { width, height, reduced, content, is_ink, frames, bytes, used: 0, look: 0 })
    }

    /// Frame to show after some time, and how long it stays.
    fn frame_at(&self, time: f64) -> (usize, f64) {
        let total: f64 = self.frames.iter().map(|f| f.seconds as f64).sum();
        if self.frames.len() < 2 || total <= 0.0 {
            return (0, f64::INFINITY);
        }
        let mut rest = time % total;
        for (i, frame) in self.frames.iter().enumerate() {
            if rest < frame.seconds as f64 {
                return (i, frame.seconds as f64 - rest);
            }
            rest -= frame.seconds as f64;
        }
        (0, 0.02)
    }

    /// Draws the picture into a rectangle. Pixels become squares when they are more than `sharp` times as large as
    /// those of the screen. Returns the time until an animation continues.
    pub fn draw(&self, c: &Canvas, rect: Rect, time: f64, sharp: f32) -> f64 {
        let (at, left) = self.frame_at(time);
        for tile in &self.frames[at].tiles {
            let place = tile.place(c, rect);
            let sharp = place.w * c.scale > tile.image.width * sharp;
            c.image_part(&tile.image, place, 1.0, sharp);
        }
        left
    }

    /// Draws ink in another color.
    pub fn stamp(&self, c: &Canvas, rect: Rect, color: Color) {
        for tile in self.frames.iter().take(1).flat_map(|frame| &frame.tiles) {
            c.stamp(&tile.image, tile.place(c, rect), color);
        }
    }

    /// For thumbnails, which are a single still image.
    pub fn image(&self) -> Option<&Image> {
        self.frames.first()?.tiles.first().map(|t| &t.image)
    }

    /// A small version of the whole picture, as opposed to a cut-out of a very long one.
    pub fn preview(&self) -> Option<Preview> {
        let image = self.image()?;
        let (w, h) = (self.width as f32, self.height as f32);
        let whole = (image.width / image.height / (w / h) - 1.0).abs() < 0.04;
        whole.then(|| Preview { image: image.clone(), size: (w, h) })
    }
}

impl Tile {
    /// Where it belongs if the whole picture fills a rectangle. Whole pixels, so that no gaps appear between the tiles.
    fn place(&self, c: &Canvas, rect: Rect) -> Rect {
        let a = self.area;
        let (x0, y0) = (c.snap(rect.x + a.x * rect.w), c.snap(rect.y + a.y * rect.h));
        let (x1, y1) = (c.snap(rect.x + a.right() * rect.w), c.snap(rect.y + a.bottom() * rect.h));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

/// Stands in for a picture until it is decoded.
#[derive(Clone)]
pub struct Preview {
    pub image: Image,
    /// Size of the original.
    pub size: (f32, f32),
}

#[derive(Default)]
struct Shelf {
    /// Most important first.
    wanted: Vec<Key>,
    /// Being decoded, or waiting to be picked up by the window.
    in_work: HashSet<Key>,
    /// With the number of the look that was wanted when the work began.
    results: Vec<(Key, u32, Option<Decoded>)>,
    look: Option<Look>,
    look_number: u32,
}

struct Shared {
    source: Arc<dyn Source>,
    shelf: Mutex<Shelf>,
    wake_workers: Condvar,
    control: Arc<Control>,
    waker: Waker,
    polisher: Polisher,
    /// Some pages that show what a book is printed on.
    samples: OnceLock<Vec<u32>>,
}

pub struct Loader {
    shared: Arc<Shared>,
    /// `None` for files that Windows cannot decode.
    pictures: HashMap<Key, Option<Picture>>,
    bytes: usize,
    budget: usize,
    frame: u64,
    /// The graphics device that holds the pictures.
    generation: u64,
    look: Option<Look>,
    /// Pictures with another number are only shown until there are new ones.
    look_number: u32,
}

impl Loader {
    /// `budget` limits the graphics memory for pictures that are not visible at the moment.
    pub fn new(source: Arc<dyn Source>, threads: usize, budget: usize, waker: Waker) -> Loader {
        let (shelf, wake_workers, control) = (Mutex::default(), Condvar::new(), Arc::default());
        let shared = Arc::new(Shared { source, shelf, wake_workers, control, waker, polisher: Polisher::default(), samples: OnceLock::new() });
        for _ in 0..threads.min(cpu_count()).max(1) {
            let shared = shared.clone();
            std::thread::spawn(move || shared.work());
        }
        Loader { shared, pictures: HashMap::new(), bytes: 0, budget, frame: 0, generation: 0, look: None, look_number: 0 }
    }

    /// From now on, pictures are improved like this, or stay what they are. Those that are there already are loaded again
    /// when they are needed. `samples` are some pages of the same book, which are only asked for once.
    pub fn improve(&mut self, look: Option<Look>, samples: impl FnOnce() -> Vec<u32>) {
        if self.look == look {
            return;
        }
        self.look = look;
        self.look_number += 1;
        self.shared.samples.get_or_init(samples);
        let mut shelf = lock(&self.shared.shelf);
        (shelf.look, shelf.look_number) = (look, self.look_number);
    }

    /// Takes over finished pictures. Call once per frame before anything is drawn.
    pub fn update(&mut self, c: &Canvas) {
        self.frame += 1;
        if std::mem::replace(&mut self.generation, c.generation()) != c.generation() {
            // After a restart of the graphics driver everything has to be loaded again, also what could not be put
            // there while it was gone.
            self.pictures.retain(|_, p| p.as_ref().and_then(Picture::image).is_some_and(|i| c.owns(i)));
            self.bytes = self.pictures.values().flatten().map(|p| p.bytes).sum();
        }
        let results = {
            let mut shelf = lock(&self.shared.shelf);
            let mut results = std::mem::take(&mut shelf.results);
            for (key, ..) in &results {
                shelf.in_work.remove(key);
            }
            // Those that somebody wanted to look different by now have to be made once more.
            if results.iter().any(|(_, look, _)| *look != self.look_number) {
                self.shared.wake_workers.notify_all();
            }
            // Whoever has turned the page in the meantime can do without hundreds of megabytes for the last one.
            results.retain(|(key, look, _)| *look == self.look_number && (key.1 != Detail::Full || shelf.wanted.contains(key)));
            // Otherwise they would be decoded once more before the next list of wishes comes.
            shelf.wanted.retain(|k| !results.iter().any(|(key, ..)| key == k));
            results
        };
        for (key, look, decoded) in results {
            let mut picture = decoded.and_then(|d| Picture::upload(c, &d));
            if let Some(picture) = &mut picture {
                (picture.used, picture.look) = (self.frame, look);
                self.bytes += picture.bytes;
            }
            if let Some(Some(old)) = self.pictures.insert(key, picture) {
                self.bytes -= old.bytes;
            }
            self.forget_old(key.0);
        }

        if self.bytes > self.budget {
            self.evict();
        }
    }

    /// A picture that looks as it should is there now. The same one in other sizes must not be shown in its place, unless
    /// that size is just being made as well.
    fn forget_old(&mut self, id: u32) {
        let shelf = lock(&self.shared.shelf);
        let (bytes, look) = (&mut self.bytes, self.look_number);
        self.pictures.retain(|key, picture| {
            let is_old = key.0 == id && picture.as_ref().is_some_and(|p| p.look != look) && !shelf.wanted.contains(key);
            if is_old {
                *bytes -= picture.as_ref().map_or(0, |p| p.bytes);
            }
            !is_old
        });
    }

    fn evict(&mut self) {
        let mut by_age: Vec<(u64, Key)> = self.pictures.iter().filter_map(|(k, p)| Some((p.as_ref()?.used, *k))).collect();
        by_age.sort_unstable_by_key(|(used, _)| *used);
        for (used, key) in by_age {
            if self.bytes <= self.budget * 3 / 4 || used + 2 > self.frame {
                break;
            }
            if let Some(Some(picture)) = self.pictures.remove(&key) {
                self.bytes -= picture.bytes;
            }
        }
    }

    /// `Err` means that there will never be one, `Ok(None)` that it is on its way.
    pub fn get(&mut self, key: Key) -> Result<Option<&Picture>, ()> {
        match self.pictures.get_mut(&key) {
            Some(Some(picture)) => {
                picture.used = self.frame;
                Ok(Some(picture))
            }
            Some(None) => Err(()),
            None => Ok(None),
        }
    }

    /// The sharpest version that is there already.
    pub fn best(&mut self, id: u32) -> Option<&Picture> {
        let rank = |d: &Detail| match d {
            Detail::Full => u32::MAX,
            Detail::Fit(w, h) => *w.max(h),
            Detail::Width(w) => *w,
            Detail::Thumb(_) => 0,
        };
        let key = self
            .pictures
            .iter()
            .filter(|(k, p)| k.0 == id && p.is_some() && !matches!(k.1, Detail::Thumb(_)))
            .max_by_key(|(k, _)| rank(&k.1))
            .map(|(k, _)| *k)?;
        self.get(key).ok().flatten()
    }

    /// The largest thumbnail that is there already, whatever size was asked for.
    pub fn small(&mut self, id: u32) -> Option<&Picture> {
        let key = self
            .pictures
            .iter()
            .filter_map(|(k, p)| match k.1 {
                Detail::Thumb(side) if k.0 == id && p.is_some() => Some((side, *k)),
                _ => None,
            })
            .max_by_key(|(side, _)| *side)?
            .1;
        self.get(key).ok().flatten()
    }

    pub fn has(&self, key: Key) -> bool {
        self.pictures.get(&key).is_some_and(Option::is_some)
    }

    /// Windows cannot decode this one. If only the largest version is too much, the others will do.
    pub fn is_broken(&self, id: u32) -> bool {
        let mut versions = self.pictures.iter().filter(|(k, _)| k.0 == id).peekable();
        versions.peek().is_some() && versions.all(|(_, p)| p.is_none())
    }

    /// Tries them again: Windows may know more formats by now.
    pub fn forget_broken(&mut self) {
        self.pictures.retain(|_, p| p.is_some());
    }

    /// Takes over pictures from a loader for an older version of the same listing.
    pub fn adopt(&mut self, mut old: Loader, new_id: impl Fn(u32) -> Option<u32>) {
        self.generation = old.generation;
        for ((id, detail), picture) in old.pictures.drain() {
            if let Some(id) = new_id(id) {
                self.bytes += picture.as_ref().map_or(0, |p| p.bytes);
                self.pictures.insert((id, detail), picture.map(|p| Picture { used: 0, ..p }));
            }
        }
    }

    /// Says which pictures are needed now, most important first.
    pub fn want(&self, keys: impl Iterator<Item = Key>) {
        let is_there = |key: &Key| self.pictures.get(key).is_some_and(|p| p.as_ref().is_none_or(|p| p.look == self.look_number));
        let missing: Vec<Key> = keys.filter(|k| !is_there(k)).collect();
        let mut shelf = lock(&self.shared.shelf);
        if shelf.wanted != missing {
            shelf.wanted = missing;
            self.shared.wake_workers.notify_all();
        }
    }

    pub fn is_loading(&self) -> bool {
        let shelf = lock(&self.shared.shelf);
        !shelf.wanted.is_empty() || !shelf.in_work.is_empty()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shared.control.cancel();
        // Taking the lock makes sure that no worker is just about to go to sleep.
        drop(lock(&self.shared.shelf));
        self.shared.wake_workers.notify_all();
    }
}

impl Shared {
    /// Waits for something to do, and says how it should look. `None` when the window is gone.
    fn next(&self) -> Option<(Key, u32, Option<Look>)> {
        let mut shelf = lock(&self.shelf);
        loop {
            if self.control.is_cancelled() {
                return None;
            }
            let Shelf { wanted, in_work, look, look_number, .. } = &mut *shelf;
            let open: Vec<Key> = wanted.iter().copied().filter(|k| !in_work.contains(k)).take(256).collect();
            // In solid archives, take what has come out already before waiting for something else.
            if let Some(key) = open.iter().copied().find(|k| self.source.is_ready(k.0)) {
                in_work.insert(key);
                return Some((key, *look_number, *look));
            }
            shelf = if let Some(key) = open.first() {
                self.source.request(key.0);
                self.wake_workers.wait_timeout(shelf, Duration::from_millis(30)).unwrap_or_else(|e| e.into_inner()).0
            } else {
                self.wake_workers.wait(shelf).unwrap_or_else(|e| e.into_inner())
            };
        }
    }

    fn work(&self) {
        let _imaging = ImagingThread::new();
        while let Some((key, number, look)) = self.next() {
            let load = |id, detail| self.source.load(id, detail, &self.control);
            let finished = || {
                let mut decoded = load(key.0, key.1)?;
                if let Some(look) = look {
                    self.polisher.improve(&mut decoded, key, look, self.samples.get().map_or(&[], |s| s), load);
                }
                Some(decoded)
            };
            // A broken picture must not take the thread down with it.
            let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(finished)).ok().flatten();
            lock(&self.shelf).results.push((key, number, decoded));
            self.waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Amount, Sharpness};
    use crate::gfx::Pixels;

    /// Gray pages, of which the third one moves and the fourth one is broken.
    struct Pages;

    impl Source for Pages {
        fn load(&self, picture: u32, detail: Detail, _: &Control) -> Option<Decoded> {
            let side = if detail == Detail::Full { 200 } else { 100 };
            let data = (0..side * side).flat_map(|i| if i / side % 10 < 2 { [90, 90, 90, 255] } else { [210, 210, 210, 255] }).collect();
            let frame = (Pixels { width: side, height: side, data }, 0.1);
            let frames = vec![frame; if picture == 2 { 2 } else { 1 }];
            (picture != 3).then_some(Decoded { width: 200, height: 200, frames, content: None, is_ink: false })
        }
    }

    const FIT: Detail = Detail::Fit(100, 100);
    const CLEAR: Option<Look> = Some(Look { contrast: Amount::Usual, sharpness: Sharpness::None, is_book: true });

    /// Until everything that is wanted is there.
    fn settle(loader: &mut Loader, c: &Canvas, keys: &[Key]) {
        for _ in 0..1000 {
            loader.update(c);
            loader.want(keys.iter().copied());
            if !loader.is_loading() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("never got ready");
    }

    /// How bright the paper of a page is on the screen, in steps that nobody can see.
    fn paper(loader: &mut Loader, c: &Canvas, key: Key) -> u8 {
        c.begin(Color::BLACK);
        loader.get(key).unwrap().unwrap().draw(c, Rect::new(0.0, 0.0, 100.0, 100.0), 0.0, f32::INFINITY);
        c.end(false).unwrap();
        c.read_pixels().unwrap().data[(57 * 100 + 50) * 4] / 5 * 5
    }

    #[test]
    fn pages_are_shown_until_they_look_better() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let mut loader = Loader::new(Arc::new(Pages), 3, 64 << 20, Waker::none());
        let small = [0, 1, 2, 3].map(|id| (id, FIT));
        let all = [&[(0, Detail::Full)][..], &small].concat();
        settle(&mut loader, &c, &all);
        let bytes = loader.bytes;
        assert_eq!((paper(&mut loader, &c, (0, FIT)), paper(&mut loader, &c, (2, FIT)), loader.is_broken(3)), (210, 210, true));

        loader.improve(CLEAR, || vec![0, 1]);
        // Nothing disappears in the meantime.
        assert_eq!((paper(&mut loader, &c, (0, FIT)), paper(&mut loader, &c, (0, Detail::Full))), (210, 210));
        // Nobody needs the large one any more, so the old one must not stand in the way of the small one.
        settle(&mut loader, &c, &small);
        assert_eq!([0, 1, 2].map(|id| paper(&mut loader, &c, (id, FIT))), [255, 255, 210]);
        assert!(!loader.has((0, Detail::Full)) && loader.is_broken(3));
        assert_eq!(loader.bytes, bytes - 200 * 200 * 4);
        settle(&mut loader, &c, &all);
        assert_eq!((paper(&mut loader, &c, (0, Detail::Full)), loader.bytes), (255, bytes));

        // Back and forth, faster than anybody can work.
        for look in [None, CLEAR, None, CLEAR, None] {
            loader.improve(look, || unreachable!());
            loader.want(all.iter().copied());
        }
        settle(&mut loader, &c, &all);
        assert_eq!([(0, FIT), (0, Detail::Full), (1, FIT)].map(|key| paper(&mut loader, &c, key)), [210; 3]);
        assert_eq!(loader.bytes, bytes);
        drop((loader, c));
        gfx::shutdown();
    }
}
