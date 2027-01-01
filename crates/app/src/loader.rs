//! Decodes pictures on background threads and keeps them on the GPU, as thumbnails or in full. Faded scans can be improved
//! on the way.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;
use dz_engine::util::cpu_count;
use dz_engine::Control;
use windows::Win32::Foundation::E_OUTOFMEMORY;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

use crate::chan::{Receiver, TryRecvError};
use crate::decode::{decode, decode_still, Decoded, ImagingThread, Reel};
use crate::drawing::Drawing;
use crate::gfx::{self, Canvas, Color, Image, Pixels, Rect};
use crate::polish::{Look, Polisher};
use crate::sorting;
use crate::stills;
use crate::store::{Bytes, Listener, Reach, Store};
use crate::task::spawn;
use crate::window::Waker;

/// Handing pictures over to the graphics card holds up the window, so the rest waits for the next frame after that.
const PATIENCE: Duration = Duration::from_millis(3);
/// No more pictures are decoded while so many bytes of them wait for the window.
const MOST_WAITING: usize = 64 << 20;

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

    /// Has somebody told as soon as another picture is ready.
    fn listen(&self, _: Listener) {}

    /// Whether a picture was found to be out of [`Reach::Here`]. That does not mean that anything is wrong with it.
    fn is_away(&self, _: u32) -> bool {
        false
    }

    /// Blocks until the picture is there. `None` if there is none, if it is out of reach, or if `stop` was cancelled.
    fn load(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<Decoded>;

    /// The same, but of what moves only the beginning. Also says whether it would move.
    fn load_still(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<(Decoded, bool)> {
        let mut decoded = self.load(picture, detail, reach, stop)?;
        let would_move = decoded.frames.len() > 1 || decoded.reel.is_some();
        decoded.frames.truncate(1);
        decoded.reel = None;
        Some((decoded, would_move))
    }
}

impl Source for Store {
    fn is_ready(&self, picture: u32) -> bool {
        self.is_ready(picture)
    }

    fn request(&self, picture: u32) {
        self.request(picture);
    }

    fn is_away(&self, picture: u32) -> bool {
        self.is_in_cloud(picture)
    }

    fn load(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<Decoded> {
        match self.pdf() {
            Some(pdf) => pdf.draw(picture, detail, stop),
            None => {
                let _heavy = if matches!(detail, Detail::Thumb(_)) {
                    let name = self.name(picture);
                    if crate::stills::is_helped(&name) {
                        crate::stills::wait_heavy_thumb(&name, self.byte_size(picture), stop).ok()?
                    } else {
                        None
                    }
                } else {
                    None
                };
                show(self, picture, &self.read_from(picture, reach, stop)?, detail, stop, decode)
            }
        }
    }

    fn listen(&self, listener: Listener) {
        self.listen(listener);
    }

    fn load_still(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<(Decoded, bool)> {
        if self.pdf().is_some() {
            return Some((self.load(picture, detail, reach, stop)?, false));
        }
        let _heavy = if matches!(detail, Detail::Thumb(_)) {
            let name = self.name(picture);
            if crate::stills::is_helped(&name) {
                crate::stills::wait_heavy_thumb(&name, self.byte_size(picture), stop).ok()?
            } else {
                None
            }
        } else {
            None
        };
        let data = self.read_from(picture, reach, stop)?;
        let would_move = moves(&data);
        let decoded = show(self, picture, &data, detail, stop, if would_move { decode_still } else { decode })?;
        Some((decoded, would_move))
    }
}

/// Windows comes first. It knows nothing of drawings, and with some others there may be somebody else who can help. Those that
/// are only too large for the memory do not get any smaller by that.
fn show(store: &Store, picture: u32, data: &Bytes, detail: Detail, stop: &Control, decode: fn(&[u8], Detail) -> windows::core::Result<Decoded>) -> Option<Decoded> {
    if let Some(drawing) = Drawing::of_file(data) {
        return drawing.show(detail, stop);
    }
    match decode(data, detail) {
        Ok(decoded) => Some(decoded),
        Err(e) if e.code() == E_OUTOFMEMORY => None,
        Err(_) => store.help().decode(picture, &store.name(picture), data, detail, stop),
    }
}

/// Whether a file holds an animation, without decoding any of it.
fn moves(data: &[u8]) -> bool {
    match data {
        [b'R', b'I', b'F', b'F', ..] => data.get(12..16) == Some(b"VP8X") && data.get(20).is_some_and(|flags| flags & 2 != 0),
        [b'G', b'I', b'F', b'8', ..] => has_second_frame(data).unwrap_or(false),
        _ => false,
    }
}

/// `None` if a GIF ends before that is clear.
fn has_second_frame(data: &[u8]) -> Option<bool> {
    let byte = |at: usize| data.get(at).map(|b| *b as usize);
    // Colors may follow, two of them at least.
    let colors = |flags: usize| if flags & 0x80 != 0 { 3 << ((flags & 7) + 1) } else { 0 };
    let mut at = 13 + colors(byte(10)?);
    let mut frames = 0;
    loop {
        match byte(at)? {
            0x21 => at += 2,
            0x2C if frames == 1 => return Some(true),
            0x2C => {
                frames += 1;
                at += 11 + colors(byte(at + 9)?);
            }
            _ => return Some(false),
        }
        // Everything else comes in blocks with their length in front. An empty one is the last.
        while byte(at)? != 0 {
            at += 1 + byte(at)?;
        }
        at += 1;
    }
}

/// The window and whatever else the user does go first.
pub fn step_back() {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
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
    /// It would move, but only its beginning was asked for.
    pub is_stopped: bool,
    /// Lines and areas, which can be had in more detail than their size says.
    pub is_drawing: bool,
    /// With more memory it would have become larger.
    is_short: bool,
    frames: Vec<Frame>,
    /// Shows the rest of an animation that is too large, of which `frames` only has the first.
    show: Option<RefCell<Show>>,
    /// All that it takes up as long as it stands still.
    bytes: usize,
    /// So many of these are no pixels, but the file that `show` unpacks.
    packed: usize,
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

impl Frame {
    fn upload(c: &Canvas, pixels: &Pixels, seconds: f32) -> Option<Frame> {
        let (w, h) = (pixels.width as f32, pixels.height as f32);
        let mut tiles = Vec::new();
        for piece in gfx::pieces(pixels.width, pixels.height, c.largest_image()) {
            let area = Rect::new(piece.x as f32 / w, piece.y as f32 / h, piece.width as f32 / w, piece.height as f32 / h);
            tiles.push(Tile { image: c.upload_piece(pixels, piece)?, area });
        }
        (!tiles.is_empty()).then_some(Frame { tiles, seconds })
    }
}

/// An animation whose frames come while it is shown. There is never more than one of them on the graphics card.
struct Show {
    reel: Reel,
    /// `None` until somebody looks at it.
    coming: Option<Receiver<(Pixels, f32)>>,
    /// What is shown now. `None` stands for the first frame of the picture.
    frame: Option<Frame>,
    /// When the next one is due, and when somebody has last looked.
    until: f64,
    seen: f64,
}

impl Show {
    fn new(reel: Reel) -> Show {
        Show { reel, coming: None, frame: None, until: 0.0, seen: 0.0 }
    }

    /// Goes on to the frame that belongs to this time. Returns how long it stays.
    fn go_on(&mut self, c: &Canvas, time: f64) -> f64 {
        /// If a frame is not ready, somebody looks for it again after that.
        const SOON: f64 = 0.01;
        /// Whoever is later than that does not hurry after it, but goes on from here.
        const LATE: f64 = 0.25;
        /// Nothing more comes of it, so it stands still.
        const NEVER: f64 = 60.0;
        if time < self.seen || self.coming.is_none() {
            // Somebody has come back to it, and sees it from its beginning.
            let until = if time > LATE { time } else { 0.0 };
            *self = Show { coming: Some(self.reel.play()), until, ..Show::new(self.reel.clone()) };
        }
        self.seen = time;
        let mut newest = None;
        let left = loop {
            if time < self.until {
                break self.until - time;
            }
            let (pixels, seconds) = match self.coming.as_ref().map_or(Err(TryRecvError::Disconnected), Receiver::try_recv) {
                Ok(frame) => frame,
                Err(TryRecvError::Empty) => break SOON,
                Err(TryRecvError::Disconnected) => break NEVER,
            };
            self.until = if time - self.until > LATE { time } else { self.until } + seconds as f64;
            newest = Some((pixels, seconds));
        };
        if let Some(frame) = newest.and_then(|(pixels, seconds)| Frame::upload(c, &pixels, seconds)) {
            self.frame = Some(frame);
        }
        left
    }
}

fn bytes_of(decoded: &Decoded) -> usize {
    decoded.frames.iter().map(|(p, _)| p.data.len()).sum::<usize>() + decoded.reel.as_ref().map_or(0, Reel::bytes)
}

impl Picture {
    fn upload(c: &Canvas, decoded: &Decoded) -> Option<Picture> {
        let mut frames = Vec::new();
        for (pixels, seconds) in &decoded.frames {
            frames.push(Frame::upload(c, pixels, *seconds)?);
        }
        let (bytes, packed) = (bytes_of(decoded), decoded.reel.as_ref().map_or(0, Reel::bytes));
        let reduced = decoded.frames.first().is_some_and(|(p, _)| p.width < decoded.width || p.height < decoded.height);
        let Decoded { width, height, content, is_ink, is_short, is_drawing, .. } = *decoded;
        let show = decoded.reel.clone().map(|reel| RefCell::new(Show::new(reel)));
        Some(Picture { width, height, reduced, content, is_ink, is_stopped: false, is_drawing, is_short, frames, show, bytes, packed, used: 0, look: 0 })
    }

    /// How many there really are, whatever was asked for.
    fn pixels(&self) -> usize {
        (self.bytes - self.packed) / 4 / self.frames.len().max(1)
    }

    /// Only the first frame stays. The thread that makes the others ends, and with it goes everything that it has made so far.
    fn stop(&self) {
        if let Some(mut show) = self.show.as_ref().map(RefCell::borrow_mut).filter(|show| show.coming.is_some()) {
            *show = Show::new(show.reel.clone());
        }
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
        let Some(show) = &self.show else {
            let (at, left) = self.frame_at(time);
            self.draw_frame(c, &self.frames[at], rect, sharp);
            return left;
        };
        // Whoever only wants to see its beginning, like somebody who turns a page, does not disturb it.
        let mut show = show.borrow_mut();
        let left = if time > 0.0 { show.go_on(c, time) } else { 0.0 };
        self.draw_frame(c, show.frame.as_ref().filter(|_| time > 0.0).unwrap_or(&self.frames[0]), rect, sharp);
        left
    }

    fn draw_frame(&self, c: &Canvas, frame: &Frame, rect: Rect, sharp: f32) {
        for tile in &frame.tiles {
            let place = tile.place(c, rect);
            // Those of a smaller version are not the ones that somebody wants to see, and a drawing has none at all.
            let sharp = !self.reduced && !self.is_drawing && place.w * c.scale > tile.image.width * sharp;
            c.image_part(&tile.image, place, 1.0, sharp);
        }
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

/// Something that is missing.
#[derive(Clone, Copy, PartialEq)]
struct Wanted {
    key: Key,
    may_move: bool,
    reach: Reach,
}

#[derive(Default)]
struct Shelf {
    /// Most important first.
    wanted: Vec<Wanted>,
    /// Being decoded, or waiting to be picked up by the window.
    in_work: HashSet<Key>,
    /// Ends the work on those that are still being decoded.
    running: HashMap<Key, Arc<Control>>,
    results: Vec<Done>,
    /// Bytes of the results.
    waiting: usize,
    look: Option<Look>,
    look_number: u32,
}

/// What a worker has made.
struct Done {
    key: Key,
    /// The number of the look that was wanted when the work began.
    look: u32,
    decoded: Option<Decoded>,
    is_stopped: bool,
    bytes: usize,
}

impl Shelf {
    fn wants(&self, key: &Key) -> bool {
        self.wanted.iter().any(|wanted| wanted.key == *key)
    }

    /// Whoever has scrolled on or turned the page in the meantime can do without it. That something is broken is worth
    /// knowing all the same.
    fn is_in_vain(&self, done: &Done) -> bool {
        let is_for_now = matches!(done.key.1, Detail::Full) || matches!(done.key.1, Detail::Thumb(_)) && done.decoded.is_some();
        is_for_now && !self.wants(&done.key)
    }
}

/// What the window would like to have, whether it is there already or not.
#[derive(Default)]
struct Wish {
    /// Can be seen, so it is needed whatever it takes.
    urgent: Vec<Key>,
    /// As much of this as there is room for, most important first.
    ahead: Vec<Key>,
    /// Pictures that may move. `None` stands for all of them.
    moving: Option<Vec<u32>>,
    /// There was no room for these after all. Without this they would be loaded again and again.
    refused: HashSet<Key>,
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
    /// So many bytes may wait for the window.
    most_waiting: usize,
}

pub struct Loader {
    shared: Arc<Shared>,
    /// `None` for files that Windows cannot decode.
    pictures: HashMap<Key, Option<Picture>>,
    /// In which details there is something about a picture, so that nobody has to look through all of them.
    details: HashMap<u32, Vec<Detail>>,
    /// How large still pictures have turned out to be, also those that are gone.
    sizes: HashMap<Key, usize>,
    /// Those with a [`Show`], of which there are only a few.
    reels: Vec<Key>,
    /// Some of them may be smaller than they should be.
    has_short: bool,
    bytes: usize,
    budget: usize,
    frame: u64,
    /// The graphics device that holds the pictures.
    generation: u64,
    look: Option<Look>,
    /// Pictures with another number are only shown until there are new ones.
    look_number: u32,
    wish: RefCell<Wish>,
    /// See [`stills::helpers`].
    helpers: u32,
}

impl Loader {
    /// `budget` limits the graphics memory for pictures that are not visible at the moment.
    pub fn new(source: Arc<dyn Source>, threads: usize, budget: usize, waker: Waker) -> Loader {
        let shared = Arc::new(Shared {
            source,
            shelf: Mutex::default(),
            wake_workers: Condvar::new(),
            control: Arc::default(),
            waker,
            polisher: Polisher::default(),
            samples: OnceLock::new(),
            most_waiting: (budget / 2).min(MOST_WAITING),
        });
        let listening = Arc::downgrade(&shared);
        shared.source.listen(Box::new(move || {
            let Some(shared) = listening.upgrade() else { return false };
            shared.wake();
            true
        }));
        for _ in 0..threads.min(cpu_count()).max(1) {
            let shared = shared.clone();
            spawn(move || shared.work());
        }
        Loader {
            shared,
            pictures: HashMap::new(),
            details: HashMap::new(),
            sizes: HashMap::new(),
            reels: Vec::new(),
            has_short: false,
            bytes: 0,
            budget,
            frame: 0,
            generation: 0,
            look: None,
            look_number: 0,
            wish: RefCell::default(),
            helpers: stills::helpers(),
        }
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

    fn put(&mut self, key: Key, picture: Option<Picture>) {
        self.take(&key);
        if let Some(picture) = &picture {
            self.bytes += picture.bytes;
            self.has_short |= picture.is_short;
            // What moves would be much smaller if it did not.
            if picture.frames.len() == 1 {
                self.sizes.insert(key, picture.bytes - picture.packed);
            }
            if picture.show.is_some() {
                self.reels.push(key);
            }
        }
        self.details.entry(key.0).or_default().push(key.1);
        self.pictures.insert(key, picture);
    }

    fn take(&mut self, key: &Key) -> Option<Option<Picture>> {
        let picture = self.pictures.remove(key)?;
        self.bytes -= picture.as_ref().map_or(0, |p| p.bytes);
        self.reels.retain(|reel| reel != key);
        if let Some(details) = self.details.get_mut(&key.0) {
            details.retain(|detail| *detail != key.1);
            if details.is_empty() {
                self.details.remove(&key.0);
            }
        }
        Some(picture)
    }

    /// Those animations stand still from now on, and begin anew for whoever comes back to them.
    fn stop(&self, is_over: impl Fn(&Key, &Picture) -> bool) {
        let shown = self.reels.iter().filter_map(|key| Some((key, self.pictures.get(key)?.as_ref()?)));
        shown.filter(|(key, picture)| is_over(key, picture)).for_each(|(_, picture)| picture.stop());
    }

    /// Lets go of everything that `keep` does not want.
    fn retain(&mut self, keep: impl Fn(&Option<Picture>) -> bool) {
        let gone: Vec<Key> = self.pictures.iter().filter(|(_, p)| !keep(p)).map(|(k, _)| *k).collect();
        for key in gone {
            self.take(&key);
        }
    }

    /// All there is about one picture.
    fn versions(&self, id: u32) -> impl Iterator<Item = (Key, &Option<Picture>)> {
        let details = self.details.get(&id).map_or(&[][..], Vec::as_slice);
        details.iter().filter_map(move |detail| Some(((id, *detail), self.pictures.get(&(id, *detail))?)))
    }

    /// Takes over finished pictures. Call once per frame before anything is drawn, if possible after [`Loader::want`].
    pub fn update(&mut self, c: &Canvas) {
        self.frame += 1;
        // Also if the same picture is there in another size by now.
        self.stop(|_, picture| picture.used + 2 <= self.frame);
        let mut has_changed = false;
        if std::mem::replace(&mut self.helpers, stills::helpers()) != self.helpers {
            self.forget_broken();
            has_changed = true;
        }
        if std::mem::replace(&mut self.generation, c.generation()) != c.generation() {
            // After a restart of the graphics driver everything has to be loaded again, also what could not be put
            // there while it was gone.
            self.retain(|p| p.as_ref().and_then(Picture::image).is_some_and(|i| c.owns(i)));
            has_changed = true;
        }
        let (results, _in_vain) = {
            let mut shelf = lock(&self.shared.shelf);
            let was_full = std::mem::take(&mut shelf.waiting) >= self.shared.most_waiting;
            let results = std::mem::take(&mut shelf.results);
            // Those that somebody wanted to look different by now have to be made once more.
            let is_late = |done: &Done| done.look != self.look_number;
            if was_full || results.iter().any(is_late) {
                self.shared.wake_workers.notify_all();
            }
            let has_no_room = |done: &Done| !shelf.wants(&done.key) && self.bytes + done.bytes > self.budget;
            let (in_vain, mut results): (Vec<Done>, Vec<Done>) =
                results.into_iter().partition(|done| is_late(done) || shelf.is_in_vain(done) || has_no_room(done));
            results.sort_by_cached_key(|done| shelf.wanted.iter().position(|wanted| wanted.key == done.key).unwrap_or(usize::MAX));
            for done in &in_vain {
                shelf.in_work.remove(&done.key);
            }
            (results, in_vain)
        };
        if !results.is_empty() {
            self.take_over(c, results);
            has_changed = true;
        }
        if self.has_short {
            self.forget_short();
        }
        if self.bytes > self.budget {
            self.evict();
        }
        // There may be room for others now, or less than it seemed.
        if has_changed {
            self.refill();
        }
    }

    /// Puts pictures on the GPU as long as nobody notices.
    fn take_over(&mut self, c: &Canvas, results: Vec<Done>) {
        let begin = Instant::now();
        let mut finished = Vec::new();
        let mut results = results.into_iter();
        for Done { key, look, decoded, is_stopped, .. } in results.by_ref() {
            let picture = decoded.and_then(|d| Picture::upload(c, &d));
            // Nobody has seen it yet, so if there is no room for it after all, it may go at once.
            let used = self.frame.saturating_sub(2);
            self.put(key, picture.map(|p| Picture { used, look, is_stopped, ..p }));
            self.forget_old(key.0);
            finished.push(key);
            if begin.elapsed() >= PATIENCE {
                break;
            }
        }
        let mut rest: Vec<Done> = results.collect();
        let is_over = rest.is_empty();
        let mut shelf = lock(&self.shared.shelf);
        for key in &finished {
            shelf.in_work.remove(key);
        }
        // Otherwise they would be decoded once more before the next list of wishes comes.
        shelf.wanted.retain(|wanted| !finished.contains(&wanted.key));
        shelf.waiting += rest.iter().map(|done| done.bytes).sum::<usize>();
        rest.append(&mut shelf.results);
        shelf.results = rest;
        drop(shelf);
        if !is_over {
            self.shared.waker.wake();
        }
    }

    /// A picture that looks as it should is there now. The same one in other sizes must not be shown in its place, unless
    /// that size is just being made as well.
    fn forget_old(&mut self, id: u32) {
        let is_old = |p: &Option<Picture>| p.as_ref().is_some_and(|p| p.look != self.look_number);
        let mut old: Vec<Key> = self.versions(id).filter(|(_, p)| is_old(p)).map(|(key, _)| key).collect();
        if !old.is_empty() {
            let shelf = lock(&self.shared.shelf);
            old.retain(|key| !shelf.wants(key));
        }
        for key in old {
            self.take(&key);
        }
    }

    /// By the time somebody comes back to a picture that had to become smaller, there may be more memory. So it only stays
    /// as long as it can be seen or is about to be.
    fn forget_short(&mut self) {
        let wish = self.wish.borrow();
        let is_wished = |key: &Key| wish.urgent.contains(key) || wish.ahead.contains(key);
        let is_short = |p: &Option<Picture>| p.as_ref().is_some_and(|p| p.is_short);
        let short: Vec<Key> = self.pictures.iter().filter(|(_, p)| is_short(p)).map(|(key, _)| *key).collect();
        let is_hidden = |key: &Key| matches!(self.pictures.get(key), Some(Some(p)) if p.used + 2 <= self.frame);
        let (gone, kept): (Vec<Key>, Vec<Key>) = short.into_iter().partition(|key| is_hidden(key) && !is_wished(key));
        drop(wish);
        self.has_short = !kept.is_empty();
        for key in gone {
            self.take(&key);
        }
    }

    /// Makes room. What nobody asks for goes first, and then what is least likely to be needed soon.
    fn evict(&mut self) {
        let mut wish = self.wish.take();
        let wished: HashSet<Key> = wish.urgent.iter().chain(&wish.ahead).copied().collect();
        self.evict_oldest(self.budget * 3 / 4, &|key, used, frame| !wished.contains(key) && used + 2 <= frame);
        for key in wish.ahead.iter().rev() {
            if self.bytes <= self.budget {
                break;
            }
            let is_hidden = matches!(self.pictures.get(key), Some(Some(p)) if p.used + 2 <= self.frame);
            if is_hidden && !wish.urgent.contains(key) {
                self.take(key);
                wish.refused.insert(*key);
            }
        }
        self.wish.replace(wish);
    }

    fn evict_oldest(&mut self, most: usize, may_go: &dyn Fn(&Key, u64, u64) -> bool) {
        let mut by_age: Vec<(u64, Key)> = self.pictures.iter().filter_map(|(k, p)| Some((p.as_ref()?.used, *k))).collect();
        by_age.retain(|(used, key)| may_go(key, *used, self.frame));
        sorting::sort_by_key(&mut by_age, |(used, _)| *used);
        for (_, key) in by_age {
            if self.bytes <= most {
                break;
            }
            self.take(&key);
        }
    }

    /// Lets go of the oldest pictures until the others take up no more than this.
    pub fn trim(&mut self, budget: usize) {
        self.evict_oldest(budget, &|_, _, _| true);
    }

    /// Nobody can see any of it for a while. Goes on with the next [`Loader::want`].
    pub fn pause(&mut self, budget: usize) {
        self.want(std::iter::empty());
        self.stop(|_, _| true);
        let results = {
            let mut shelf = lock(&self.shared.shelf);
            let results = std::mem::take(&mut shelf.results);
            for done in &results {
                shelf.in_work.remove(&done.key);
            }
            shelf.waiting = 0;
            results
        };
        drop(results);
        self.trim(budget);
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

    /// The same for somebody who does not draw it, so it may still go away if there is no room.
    pub fn peek(&self, key: Key) -> Result<Option<&Picture>, ()> {
        match self.pictures.get(&key) {
            Some(Some(picture)) => Ok(Some(picture)),
            Some(None) => Err(()),
            None => Ok(None),
        }
    }

    /// The sharpest version that is there already. With little memory, that is not always the one that was to be the
    /// largest.
    pub fn best(&mut self, id: u32) -> Option<&Picture> {
        let rank = |d: &Detail| match d {
            Detail::Full => u32::MAX,
            Detail::Fit(w, h) => *w.max(h),
            Detail::Width(w) => *w,
            Detail::Thumb(_) => 0,
        };
        let there = self.versions(id).filter(|(key, _)| !matches!(key.1, Detail::Thumb(_)));
        let there = there.filter_map(|(key, p)| Some((p.as_ref()?.pixels(), rank(&key.1), key)));
        let key = there.max_by_key(|(pixels, rank, _)| (*pixels, *rank))?.2;
        self.get(key).ok().flatten()
    }

    /// The picture in this detail, or all of it if that is there and at least as sharp.
    pub fn sharper(&self, id: u32, detail: Detail) -> Key {
        let pixels = |detail| self.pictures.get(&(id, detail)).and_then(Option::as_ref).map_or(0, Picture::pixels);
        let is_better = self.has((id, Detail::Full)) && pixels(Detail::Full) >= pixels(detail);
        (id, if is_better { Detail::Full } else { detail })
    }

    /// The largest thumbnail that is there already, whatever size was asked for.
    pub fn small(&mut self, id: u32) -> Option<&Picture> {
        let side = |(key, picture): (Key, &Option<Picture>)| match key.1 {
            Detail::Thumb(side) if picture.is_some() => Some(side),
            _ => None,
        };
        let side = self.versions(id).filter_map(side).max()?;
        self.get((id, Detail::Thumb(side))).ok().flatten()
    }

    pub fn has(&self, key: Key) -> bool {
        self.pictures.get(&key).is_some_and(Option::is_some)
    }

    /// Windows cannot decode this one. If only the largest version is too much, the others will do.
    pub fn is_broken(&self, id: u32) -> bool {
        let mut versions = self.versions(id).peekable();
        versions.peek().is_some() && versions.all(|(_, p)| p.is_none())
    }

    /// Tries them again: Windows may know more formats by now.
    pub fn forget_broken(&mut self) {
        self.retain(Option::is_some);
    }

    /// Takes over pictures from a loader for an older version of the same listing.
    pub fn adopt(&mut self, mut old: Loader, new_id: impl Fn(u32) -> Option<u32>) {
        self.generation = old.generation;
        for ((id, detail), picture) in old.pictures.drain() {
            if let Some(id) = new_id(id) {
                self.put((id, detail), picture.map(|p| Picture { used: 0, ..p }));
            }
        }
    }

    /// Says which pictures are needed now, most important first.
    pub fn want(&self, keys: impl Iterator<Item = Key>) {
        self.wish(keys.collect(), Vec::new(), None);
    }

    /// The same if some of them are only needed later, for which there may not be room enough. No picture may be in both
    /// lists. Only those in `moving` move, of all others the beginning will do. What is needed later is not downloaded, and
    /// neither is anything for a thumbnail.
    pub fn want_near(&self, urgent: Vec<Key>, ahead: Vec<Key>, moving: Vec<u32>) {
        self.wish(urgent, ahead, Some(moving));
    }

    fn wish(&self, urgent: Vec<Key>, ahead: Vec<Key>, moving: Option<Vec<u32>>) {
        let mut wish = self.wish.borrow_mut();
        if (&wish.urgent, &wish.ahead, &wish.moving) != (&urgent, &ahead, &moving) {
            // There may not be another frame for a long time, so they end right here.
            self.stop(|key, _| moving.as_ref().is_some_and(|moving| !moving.contains(&key.0)));
            *wish = Wish { urgent, ahead, moving, refused: HashSet::new() };
        }
        drop(wish);
        self.refill();
    }

    /// Has the workers make what is missing, as far as there is room for it.
    fn refill(&self) {
        let wish = self.wish.borrow();
        let may_move = |key: &Key| wish.moving.as_ref().is_none_or(|moving| moving.contains(&key.0));
        let is_right = |key: &Key, p: &Picture| p.look == self.look_number && !(p.is_stopped && may_move(key));
        let is_there = |key: &Key| self.pictures.get(key).is_some_and(|p| p.as_ref().is_none_or(|p| is_right(key, p)));
        // Pictures of the same place are of similar size.
        let usual = self.bytes.checked_div(self.pictures.values().flatten().count()).unwrap_or(self.budget / 8);
        let size = |key: &Key| match self.pictures.get(key) {
            Some(picture) => picture.as_ref().map_or(0, |p| p.bytes),
            None => self.sizes.get(key).copied().unwrap_or(usual),
        };
        let mut used: usize = wish.urgent.iter().map(size).sum();
        let has_room = |key: &&Key| {
            used += size(key);
            used <= self.budget
        };
        let ahead = wish.ahead.iter().take_while(has_room).filter(|key| !wish.refused.contains(key));
        let shown = wish.urgent.iter().map(|key| (key, if matches!(key.1, Detail::Thumb(_)) { Reach::Here } else { Reach::Anywhere }));
        let all = shown.chain(ahead.map(|key| (key, Reach::Here)));
        let missing: Vec<Wanted> = all.filter(|(key, _)| !is_there(key)).map(|(key, reach)| Wanted { key: *key, may_move: may_move(key), reach }).collect();
        let mut shelf = lock(&self.shared.shelf);
        if shelf.wanted != missing {
            shelf.wanted = missing;
            // Some take a program of their own, and others are waiting for it. Whoever has scrolled on needs it for something else.
            shelf.running.iter().filter(|(key, _)| !shelf.wants(key)).for_each(|(_, stop)| stop.cancel());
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
        lock(&self.shared.shelf).running.values().for_each(|stop| stop.cancel());
        self.shared.wake();
    }
}

/// Something to do for a worker.
struct Order {
    wanted: Wanted,
    look: Option<Look>,
    look_number: u32,
    /// Nobody needs it any more, or the window is gone.
    stop: Arc<Control>,
}

impl Shared {
    fn wake(&self) {
        // Taking the lock makes sure that no worker is just about to go to sleep.
        drop(lock(&self.shelf));
        self.wake_workers.notify_all();
    }

    /// Waits for something to do. `None` when the window is gone.
    fn next(&self) -> Option<Order> {
        let mut shelf = lock(&self.shelf);
        loop {
            if self.control.is_cancelled() {
                return None;
            }
            let Shelf { wanted, in_work, running, waiting, look, look_number, .. } = &mut *shelf;
            let is_full = *waiting >= self.most_waiting;
            let open: Vec<Wanted> = wanted.iter().copied().filter(|wanted| !is_full && !in_work.contains(&wanted.key)).take(256).collect();
            // In solid archives, take what has come out already before waiting for something else.
            if let Some(wanted) = open.iter().copied().find(|wanted| self.source.is_ready(wanted.key.0)) {
                in_work.insert(wanted.key);
                let stop = Arc::<Control>::default();
                running.insert(wanted.key, stop.clone());
                return Some(Order { wanted, look: *look, look_number: *look_number, stop });
            }
            shelf = if let Some(wanted) = open.first() {
                self.source.request(wanted.key.0);
                // The source tells when there is something. This is only for those that do not.
                self.wake_workers.wait_timeout(shelf, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0
            } else {
                self.wake_workers.wait(shelf).unwrap_or_else(|e| e.into_inner())
            };
        }
    }

    fn work(&self) {
        step_back();
        let _imaging = ImagingThread::new();
        while let Some(Order { wanted: Wanted { key, may_move, reach }, look, look_number, stop }) = self.next() {
            let finished = || {
                // Thumbnails never move.
                let (mut decoded, is_stopped) = match may_move || matches!(key.1, Detail::Thumb(_)) {
                    true => (self.source.load(key.0, key.1, reach, &stop)?, false),
                    false => self.source.load_still(key.0, key.1, reach, &stop)?,
                };
                // It has to look the same when it begins to move.
                if let Some(look) = look.filter(|_| !is_stopped) {
                    // Nobody has asked for the other pages.
                    let load = |id, detail| self.source.load(id, detail, Reach::Here, &self.control);
                    self.polisher.improve(&mut decoded, key, look, self.samples.get().map_or(&[], |s| s), load);
                }
                Some((decoded, is_stopped))
            };
            // A broken picture must not take the thread down with it.
            let (decoded, is_stopped) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(finished)).ok().flatten().unzip();
            {
                let mut shelf = lock(&self.shelf);
                shelf.running.remove(&key);
                if decoded.is_none() && stop.is_cancelled() {
                    // Nothing is wrong with it. If somebody has come back in the meantime, it begins anew.
                    shelf.in_work.remove(&key);
                    continue;
                }
            }
            if decoded.is_none() && reach == Reach::Here && self.source.is_away(key.0) {
                let mut shelf = lock(&self.shelf);
                shelf.in_work.remove(&key);
                // It is not broken. Somebody may have got there by now, for whom it is worth a download.
                shelf.wanted.retain(|wanted| wanted.key != key || wanted.reach == Reach::Anywhere);
                drop(shelf);
                self.waker.wake();
                continue;
            }
            let bytes = decoded.as_ref().map_or(0, bytes_of);
            let done = Done { key, look: look_number, decoded, is_stopped: is_stopped.unwrap_or(false), bytes };
            let mut shelf = lock(&self.shelf);
            if shelf.is_in_vain(&done) {
                shelf.in_work.remove(&key);
                continue;
            }
            shelf.waiting += bytes;
            shelf.results.push(done);
            drop(shelf);
            self.waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Amount, Sharpness};

    /// Gray pages, of which the third one moves and the fourth one is broken.
    struct Pages;

    impl Source for Pages {
        fn load(&self, picture: u32, detail: Detail, _: Reach, _: &Control) -> Option<Decoded> {
            let side = if detail == Detail::Full { 200 } else { 100 };
            let data = (0..side * side).flat_map(|i| if i / side % 10 < 2 { [90, 90, 90, 255] } else { [210, 210, 210, 255] }).collect();
            let frame = (Pixels { width: side, height: side, data }, 0.1);
            let frames = vec![frame; if picture == 2 { 2 } else { 1 }];
            (picture != 3).then_some(Decoded { width: 200, height: 200, frames, content: None, is_ink: false, is_short: false, is_drawing: false, reel: None })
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

    /// Whatever the window does in between, the bookkeeping has to agree with what is really there.
    fn check(loader: &Loader) {
        let there = loader.pictures.values().flatten().map(|p| p.bytes).sum::<usize>();
        let listed: usize = loader.details.values().map(Vec::len).sum();
        assert_eq!((loader.bytes, listed), (there, loader.pictures.len()));
        assert!(loader.pictures.keys().all(|(id, detail)| loader.details[id].contains(detail)));
        let reels: HashSet<Key> = loader.pictures.iter().filter(|(_, p)| p.as_ref().is_some_and(|p| p.show.is_some())).map(|(key, _)| *key).collect();
        assert!(reels.len() == loader.reels.len() && loader.reels.iter().all(|key| reels.contains(key)));
    }

    const SMALL: usize = 100 * 100 * 4;

    #[test]
    fn only_as_much_is_loaded_ahead_as_there_is_room_for() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        // Three pictures and a half.
        let mut loader = Loader::new(Arc::new(Pages), 3, SMALL * 7 / 2, Waker::none());
        let ahead: Vec<Key> = (11..30).map(|id| (id, FIT)).collect();
        for frame in 0..400 {
            loader.want_near(vec![(10, FIT)], ahead.clone(), Vec::new());
            loader.update(&c);
            // Looking at them does not keep them.
            assert!(ahead.iter().all(|key| loader.peek(*key).is_ok()));
            check(&loader);
            if frame > 100 && !loader.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // It comes to rest, instead of loading the same ones again and again.
        assert!(!loader.is_loading());
        assert!(loader.bytes <= loader.budget && loader.has((10, FIT)) && loader.has((11, FIT)) && !loader.has((29, FIT)));

        // What can be seen is there however little room there is.
        let seen: Vec<Key> = (40..50).map(|id| (id, FIT)).collect();
        for _ in 0..400 {
            loader.want_near(seen.clone(), ahead.clone(), Vec::new());
            loader.update(&c);
            if !loader.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(seen.iter().all(|key| loader.has(*key)));
        check(&loader);

        loader.pause(SMALL * 2);
        assert!(loader.bytes <= SMALL * 2 && lock(&loader.shared.shelf).wanted.is_empty());
        check(&loader);
        drop((loader, c));
        gfx::shutdown();
    }

    #[test]
    fn only_what_is_looked_at_moves() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let mut loader = Loader::new(Arc::new(Pages), 2, 64 << 20, Waker::none());
        let mut settle = |moving: &[u32]| {
            for _ in 0..1000 {
                loader.want_near(vec![(1, FIT)], vec![(2, FIT)], moving.to_vec());
                loader.update(&c);
                if !loader.is_loading() {
                    let picture = loader.peek((2, FIT)).unwrap().unwrap();
                    return (picture.is_stopped, picture.frames.len());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("never got ready");
        };
        assert_eq!(settle(&[]), (true, 1));
        assert_eq!(settle(&[2]), (false, 2));
        check(&loader);
        drop((loader, c));
        gfx::shutdown();
    }

    #[test]
    fn large_animations_move_as_well() {
        let _imaging = ImagingThread::new();
        let c = Canvas::offscreen(40.0, 20.0, 1.0).unwrap();
        let file = crate::decode::tests::long_gif(9);
        let picture = |most| Picture::upload(&c, &crate::decode::tests::decode_animation(&file, most).unwrap()).unwrap();
        let (whole, part) = (picture(1 << 20), picture(4 * 2 * 4 * 8));
        assert!(whole.show.is_none() && part.show.is_some() && !part.reduced);
        // The file counts as well, but it does not make the picture any sharper.
        assert_eq!((part.bytes, part.pixels(), whole.pixels()), (32 + file.len(), 8, 8));
        let look = |picture: &Picture, time: f64| {
            c.begin(Color::BLACK);
            let left = picture.draw(&c, Rect::new(0.0, 0.0, 40.0, 20.0), time, 1.0);
            c.end(false).unwrap();
            (c.read_pixels().unwrap().data, left)
        };
        // Until it has caught up with the time, as the window does it.
        let settle = |time: f64| {
            for _ in 0..1000 {
                look(&part, time);
                if part.show.as_ref().unwrap().borrow().until > time {
                    return look(&part, time).0;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("never got ready");
        };
        // Twice through all of it, and then from the beginning.
        let times = (0..50).map(|i| 0.01 + i as f64 * 0.025);
        for time in times.chain([0.01, 0.21]) {
            assert!(settle(time) == look(&whole, time).0, "{time}");
        }
        // Its beginning can be had at any time.
        assert!(look(&part, 0.0).0 == look(&whole, 0.0).0 && settle(0.26) == look(&whole, 0.26).0);
        drop((whole, part, c));
        gfx::shutdown();
    }

    /// Animations that are all too large to be unpacked at once.
    struct Reels(Vec<u8>);

    impl Source for Reels {
        fn load(&self, _: u32, _: Detail, _: Reach, _: &Control) -> Option<Decoded> {
            crate::decode::tests::decode_animation(&self.0, 4 * 2 * 4 * 8)
        }
    }

    #[test]
    fn animations_that_nobody_looks_at_any_more_end() {
        let c = Canvas::offscreen(40.0, 20.0, 1.0).unwrap();
        let file = crate::decode::tests::long_gif(200);
        let size = 32 + file.len();
        let mut loader = Loader::new(Arc::new(Reels(file)), 2, 64 << 20, Waker::none());
        let mut time = 1.0;
        // What the window does for each frame: it draws some of them, and then says what it wants.
        let mut frame = |loader: &mut Loader, drawn: &[Key], moving: &[u32]| {
            time += 0.02;
            loader.update(&c);
            c.begin(Color::BLACK);
            for key in drawn {
                if let Ok(Some(picture)) = loader.get(*key) {
                    picture.draw(&c, Rect::new(0.0, 0.0, 40.0, 20.0), if moving.is_empty() { 0.0 } else { time }, 1.0);
                }
            }
            c.end(false).unwrap();
            loader.want_near(drawn.to_vec(), (0..3).map(|id| (id, FIT)).filter(|key| !drawn.contains(key)).collect(), moving.to_vec());
            check(loader);
        };
        fn show<T>(loader: &Loader, key: Key, look: impl FnOnce(&Show) -> T) -> T {
            look(&loader.peek(key).unwrap().unwrap().show.as_ref().unwrap().borrow())
        }
        let is_shown = |loader: &Loader, key: Key| matches!(loader.peek(key), Ok(Some(p)) if p.show.as_ref().is_some_and(|show| show.borrow().frame.is_some()));
        let wait = |what: &mut dyn FnMut() -> bool| assert!((0..2000).any(|_| what() || { std::thread::sleep(Duration::from_millis(2)); false }));
        // Nothing but the first frame is left, and the thread has gone as well.
        let has_ended = |loader: &Loader, key: Key| {
            assert!(show(loader, key, |show| show.coming.is_none() && show.frame.is_none()) && loader.peek(key).unwrap().unwrap().frames.len() == 1);
            wait(&mut || show(loader, key, |show| !show.reel.is_playing()));
        };
        let [a, b] = [(0, FIT), (1, FIT)];

        wait(&mut || { frame(&mut loader, &[a], &[0]); is_shown(&loader, a) });
        // By now there are as many as may wait, and the next one.
        std::thread::sleep(Duration::from_millis(50));
        assert!(show(&loader, a, |show| show.reel.is_playing()));
        // Somebody turns the page, and there need not be another frame after that.
        frame(&mut loader, &[b], &[1]);
        has_ended(&loader, a);
        // It can still be seen at once.
        wait(&mut || { frame(&mut loader, &[b], &[1]); is_shown(&loader, b) });
        assert!(loader.has(a));
        // Nothing moves any more.
        frame(&mut loader, &[b], &[]);
        has_ended(&loader, b);

        // Two pages next to each other, of which only one goes away.
        wait(&mut || { frame(&mut loader, &[a, b], &[0, 1]); is_shown(&loader, a) && is_shown(&loader, b) });
        assert!([a, b].iter().all(|key| show(&loader, *key, |show| show.reel.is_playing())));
        frame(&mut loader, &[b], &[1]);
        has_ended(&loader, a);
        assert!(is_shown(&loader, b) && show(&loader, b, |show| show.reel.is_playing()));

        // The window has another size, so it is the same picture in another version that moves.
        let other = (1, Detail::Fit(50, 50));
        wait(&mut || { frame(&mut loader, &[other], &[1]); is_shown(&loader, other) });
        frame(&mut loader, &[other], &[1]);
        has_ended(&loader, b);
        assert!(show(&loader, other, |show| show.reel.is_playing()));
        // All of them were looked at, so each has its file. The third one is only a picture.
        assert_eq!(loader.bytes, size * 3 + 32);
        loader.pause(64 << 20);
        has_ended(&loader, other);
        drop((loader, c));
        gfx::shutdown();
    }

    /// Pages of which the second one has gone to the cloud, and what was asked for.
    #[derive(Default)]
    struct Distant(Mutex<Vec<(u32, Reach)>>);

    impl Source for Distant {
        fn is_away(&self, picture: u32) -> bool {
            picture == 1
        }

        fn load(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<Decoded> {
            lock(&self.0).push((picture, reach));
            (picture != 1 || reach == Reach::Anywhere).then(|| Pages.load(picture, detail, reach, stop))?
        }
    }

    #[test]
    fn only_what_is_shown_is_worth_a_download() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let source = Arc::new(Distant::default());
        let mut loader = Loader::new(source.clone(), 1, 64 << 20, Waker::none());
        let mut look = |urgent: &[Key], ahead: &[Key]| {
            for _ in 0..1000 {
                loader.update(&c);
                loader.want_near(urgent.to_vec(), ahead.to_vec(), Vec::new());
                // What stays away is asked for again and again here. The window does not do that.
                if urgent.iter().chain(ahead).all(|key| loader.has(*key) || key.0 == 1 && lock(&source.0).iter().any(|(id, _)| *id == 1)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            check(&loader);
            // It is not there, and nothing is wrong with it either.
            let is_there = (loader.has((1, FIT)), loader.is_broken(1));
            (is_there, std::mem::take(&mut *lock(&source.0)).into_iter().filter(|(id, _)| *id == 1).any(|(_, reach)| reach == Reach::Anywhere))
        };
        const SMALL: Detail = Detail::Thumb(50);
        assert_eq!(look(&[(0, FIT)], &[(1, FIT), (2, FIT)]), ((false, false), false));
        // A thumbnail can be seen, but it is only a thumbnail.
        assert_eq!(look(&[(0, SMALL), (1, SMALL)], &[]), ((false, false), false));
        for _ in 0..1000 {
            if look(&[(1, FIT)], &[(0, FIT)]).0 == (true, false) {
                break;
            }
        }
        assert_eq!(look(&[(1, FIT)], &[(0, FIT)]).0, (true, false));
        drop((loader, c));
        gfx::shutdown();
    }

    /// Pictures that come out one after the other, like those of a solid archive.
    #[derive(Default)]
    struct Coming {
        listener: Mutex<Option<Listener>>,
        is_there: std::sync::atomic::AtomicBool,
    }

    impl Source for Coming {
        fn is_ready(&self, _: u32) -> bool {
            self.is_there.load(std::sync::atomic::Ordering::Acquire)
        }

        fn listen(&self, listener: Listener) {
            *lock(&self.listener) = Some(listener);
        }

        fn load(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<Decoded> {
            Pages.load(picture, detail, reach, stop)
        }
    }

    #[test]
    fn workers_begin_as_soon_as_a_picture_has_come_out() {
        let source = Arc::new(Coming::default());
        let loader = Loader::new(source.clone(), 2, 64 << 20, Waker::none());
        let tell = || lock(&source.listener).as_ref().unwrap()();
        let mut waits = Vec::new();
        for id in 0..5 {
            source.is_there.store(false, std::sync::atomic::Ordering::Release);
            loader.want(std::iter::once((id, FIT)));
            // They have looked for it in vain by now, and wait.
            std::thread::sleep(Duration::from_millis(40));
            assert!(lock(&loader.shared.shelf).results.len() == id as usize);
            source.is_there.store(true, std::sync::atomic::Ordering::Release);
            let begin = Instant::now();
            assert!(tell());
            while lock(&loader.shared.shelf).results.len() <= id as usize {
                assert!(begin.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(1));
            }
            waits.push(begin.elapsed());
        }
        // If nobody listened, they would only look again after half a second.
        waits.sort();
        assert!(waits[2] < Duration::from_millis(200), "{waits:?}");
        // The archive may still be read when the window is gone.
        drop(loader);
        let gone = (0..1000).any(|_| !tell() || { std::thread::sleep(Duration::from_millis(5)); false });
        assert!(gone);
    }

    /// Pages in full, for which there is only enough memory every now and then.
    #[derive(Default)]
    struct Tight {
        has_room: std::sync::atomic::AtomicBool,
        /// How often they were loaded in full.
        count: std::sync::atomic::AtomicUsize,
    }

    impl Source for Tight {
        fn load(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<Decoded> {
            let mut decoded = Pages.load(picture, detail, reach, stop)?;
            if detail == Detail::Full {
                self.count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if !self.has_room.load(std::sync::atomic::Ordering::Relaxed) {
                    let side = 60;
                    decoded.frames[0].0 = Pixels { width: side, height: side, data: [90, 90, 90, 255].repeat((side * side) as usize) };
                    decoded.is_short = true;
                }
            }
            Some(decoded)
        }
    }

    #[test]
    fn what_became_too_small_is_loaded_again_when_somebody_comes_back() {
        const FULL: Detail = Detail::Full;
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let source = Arc::new(Tight::default());
        let count = || source.count.load(std::sync::atomic::Ordering::Relaxed);
        let mut loader = Loader::new(source.clone(), 2, 64 << 20, Waker::none());
        // Some frames in which these are wanted, and the first of them is drawn. The others may be needed soon.
        let mut show_near = |keys: &[Key], ahead: &[Key]| {
            settle(&mut loader, &c, &[keys, ahead].concat());
            for _ in 0..5 {
                loader.update(&c);
                loader.want_near(keys.to_vec(), ahead.to_vec(), Vec::new());
                assert!(loader.get(keys[0]).unwrap().is_some() && !loader.is_loading());
            }
            check(&loader);
            let full = loader.peek((0, FULL)).ok().flatten().map(|p| (p.pixels(), p.reduced));
            (full, loader.sharper(0, FIT).1, loader.best(0).unwrap().pixels())
        };
        // As long as anybody looks at it, it stays, and the small one is the better one.
        assert_eq!(show_near(&[(0, FULL), (0, FIT)], &[]), (Some((3600, true)), FIT, 10_000));
        source.has_room.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!((show_near(&[(0, FULL), (0, FIT)], &[]).0, count()), (Some((3600, true)), 1));
        // So it does as long as somebody may come back to it soon, although nobody can see it.
        assert_eq!((show_near(&[(1, FIT)], &[(0, FIT), (0, FULL)]).0, count()), (Some((3600, true)), 1));
        // It goes as soon as nobody asks for it or draws it any more, and is loaded again for whoever comes back.
        let mut show = |keys: &[Key]| show_near(keys, &[]);
        assert_eq!((show(&[(0, FIT)]).0, count()), (None, 1));
        assert_eq!((show(&[(0, FULL), (0, FIT)]), count()), ((Some((40_000, false)), FULL, 40_000), 2));
        // This one is as large as it can be, so nobody has to load it once more.
        show(&[(1, FIT)]);
        assert_eq!((show(&[(0, FULL), (0, FIT)]), count()), ((Some((40_000, false)), FULL, 40_000), 2));
        drop((loader, c));
        gfx::shutdown();
    }

    /// The pixels of the original may be shown as squares, but not those of a smaller version of it.
    #[test]
    fn only_real_pixels_become_squares() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        // Two columns, one black and one white, and how many different shades there are on the screen.
        let shades_of = |width: u32, sharp: f32, is_drawing: bool| {
            let pixels = Pixels { width: 2, height: 1, data: vec![0, 0, 0, 255, 255, 255, 255, 255] };
            let decoded = Decoded { width, height: width / 2, frames: vec![(pixels, 0.0)], content: None, is_ink: false, is_short: width > 2, is_drawing, reel: None };
            c.begin(Color::BLACK);
            Picture::upload(&c, &decoded).unwrap().draw(&c, Rect::new(0.0, 0.0, 100.0, 50.0), 0.0, sharp);
            c.end(false).unwrap();
            let all: HashSet<u8> = c.read_pixels().unwrap().data[25 * 400..26 * 400].as_chunks::<4>().0.iter().map(|p| p[0]).collect();
            all.len()
        };
        let shades = |width: u32, sharp: f32| shades_of(width, sharp, false);
        // A drawing has no pixels of its own.
        assert!(shades_of(2, 3.0, true) > 2);
        assert_eq!(shades(2, 3.0), 2);
        assert!(shades(2, f32::INFINITY) > 2 && shades(3, 3.0) > 2 && shades(50, 3.0) > 2);
        drop(c);
        gfx::shutdown();
    }

    #[test]
    fn small_ones_that_nobody_wants_any_more_are_dropped() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let mut loader = Loader::new(Arc::new(Pages), 2, 64 << 20, Waker::none());
        let done = |id: u32, detail| {
            let decoded = Pages.load(id, detail, Reach::Here, &Control::default());
            Done { key: (id, detail), look: 0, bytes: decoded.as_ref().map_or(0, bytes_of), decoded, is_stopped: false }
        };
        {
            // As if they had come out just before the list was scrolled on.
            let mut shelf = lock(&loader.shared.shelf);
            shelf.results = vec![done(0, Detail::Thumb(100)), done(3, Detail::Thumb(100)), done(1, FIT), done(1, Detail::Full)];
            shelf.waiting = shelf.results.iter().map(|d| d.bytes).sum();
            shelf.in_work = shelf.results.iter().map(|d| d.key).collect();
        }
        for _ in 0..4 {
            loader.update(&c);
        }
        assert!(loader.small(0).is_none() && loader.has((1, FIT)) && !loader.has((1, Detail::Full)));
        // That one is broken, and still will be when somebody comes back.
        assert!(loader.is_broken(3) && !loader.is_loading());
        assert_eq!(lock(&loader.shared.shelf).waiting, 0);
        check(&loader);
        drop((loader, c));
        gfx::shutdown();
    }

    /// Pictures that take for ever, except for the last ones, and how many of them were given up.
    #[derive(Default)]
    struct Slow(std::sync::atomic::AtomicUsize);

    impl Source for Slow {
        fn load(&self, picture: u32, detail: Detail, reach: Reach, stop: &Control) -> Option<Decoded> {
            if picture >= 100 {
                return Pages.load(picture, detail, reach, stop);
            }
            while !stop.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        }
    }

    #[test]
    fn work_ends_as_soon_as_somebody_has_scrolled_on() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let source = Arc::new(Slow::default());
        let given_up = || source.0.load(std::sync::atomic::Ordering::Relaxed);
        let mut loader = Loader::new(source.clone(), 2, 64 << 20, Waker::none());
        let small = |id: u32| (id, Detail::Thumb(64));
        let in_work = |loader: &Loader| lock(&loader.shared.shelf).running.len();
        let wait = |what: &dyn Fn() -> bool| (0..2000).any(|_| what() || { std::thread::sleep(Duration::from_millis(1)); false });
        loader.want([1, 2, 3].map(small).into_iter());
        assert!(wait(&|| in_work(&loader) == 2) && given_up() == 0);
        // One of them can still be seen, so only the other one makes room.
        loader.want([small(100), small(2)].into_iter());
        assert!(wait(&|| given_up() == 1 && lock(&loader.shared.shelf).results.len() == 1));
        loader.update(&c);
        // Nothing is wrong with what was given up.
        assert!(loader.has(small(100)) && !loader.is_broken(1) && loader.is_loading());
        loader.want([small(1), small(2)].into_iter());
        assert!(wait(&|| in_work(&loader) == 2));
        drop(loader);
        assert!(wait(&|| given_up() == 3));
        drop(c);
        gfx::shutdown();
    }

    #[test]
    fn animations_are_recognized_by_their_beginning() {
        let frame = [0x2C, 0, 0, 0, 0, 4, 0, 2, 0, 0, 2, 3, 0x84, 0x6F, 0x05, 0];
        let note = [0x21, 0xF9, 4, 0x04, 20, 0, 0, 0];
        let head = [b"GIF89a".as_slice(), &[4, 0, 2, 0, 0x80, 0, 0, 255, 0, 0, 0, 255, 0]].concat();
        let gif = |parts: &[&[u8]]| [&head[..], &parts.concat(), &[0x3B]].concat();
        assert!(!moves(&gif(&[&note, &frame])) && moves(&gif(&[&note, &frame, &note, &frame])));
        // A frame with colors of its own.
        let mut colorful = frame.to_vec();
        colorful[9] = 0x80;
        colorful.splice(10..10, [0x2C; 6]);
        assert!(!moves(&gif(&[&colorful])) && moves(&gif(&[&colorful, &frame])));
        let webp = |kind: &[u8], flags: u8| [b"RIFF\0\0\0\0WEBP", kind, &[10, 0, 0, 0, flags, 0, 0, 0]].concat();
        assert!(moves(&webp(b"VP8X", 2)) && !moves(&webp(b"VP8X", 16)) && !moves(&webp(b"VP8 ", 2)));
        // Files may end anywhere.
        let whole = gif(&[&note, &frame, &note, &frame]);
        assert!((0..whole.len() - 24).all(|length| !moves(&whole[..length])) && !moves(b"") && !moves(b"RIFF"));
    }
}
