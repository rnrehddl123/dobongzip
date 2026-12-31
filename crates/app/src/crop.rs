//! Cuts a part out of a picture and makes a new file of it, or copies it. This is not an editor: nothing else can be done to the picture.
//!
//! The picture that it comes from is only ever read. A new file never replaces another one, and nothing in here is written down anywhere.

use std::path::{Path, PathBuf};

use dz_engine::error::os_message;
use dz_engine::lang::{tr, Text};
use dz_engine::{names, trf, Control};
use windows::Win32::Foundation::E_OUTOFMEMORY;

use crate::convert::{name_of, PhotoFormat};
use crate::decode;
use crate::gfx::{self, Pixels, Rect};
use crate::imageinfo::Found;
use crate::keep::Unfinished;
use crate::ui::Cursor;
use crate::{shell, stills};

/// Nobody can want less than this many pixels in either direction, unless the picture itself has no more.
const LEAST: u32 = 4;
/// How close to an edge the mouse has to be to take hold of it.
const REACH: f32 = 10.0;
/// Whoever moves the mouse less than this has only clicked, and keeps the selection.
const STILL: f32 = 4.0;
/// Hardly anybody sees a difference to the original.
const QUALITY: f32 = 0.92;

pub const MOVING: Text = Text("움직이는 그림은 잘라 낼 수 없습니다", "Animated pictures cannot be cropped");

/// A part of a picture as it is seen on the screen, after it was turned. Everything is from 0 to 1, and there is always something between
/// two edges.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CropRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropFormat {
    Jpg,
    Png,
}

impl CropFormat {
    pub const ALL: [CropFormat; 2] = [CropFormat::Jpg, CropFormat::Png];

    /// A photo stays a JPG file. Of everything else, nothing is to be lost.
    pub fn usual_for(name: &str) -> CropFormat {
        CropFormat::of(name).unwrap_or(CropFormat::Png)
    }

    /// What a file with this name has to hold, if it is one of them.
    fn of(name: &str) -> Option<CropFormat> {
        CropFormat::ALL.into_iter().find(|format| match format {
            CropFormat::Jpg => PhotoFormat::Jpg.is_format_of(name),
            CropFormat::Png => PhotoFormat::Png.is_format_of(name),
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            CropFormat::Jpg => "JPG",
            CropFormat::Png => "PNG",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            CropFormat::Jpg => "jpg",
            CropFormat::Png => "png",
        }
    }

    /// A file with these pixels. In a JPG file, whatever is transparent lies on white paper.
    fn encode(self, pixels: &Pixels) -> Result<Vec<u8>, String> {
        /// The format itself has room for a few more, but Windows does not write them.
        const LONGEST_JPG: u32 = 65_500;
        if self == CropFormat::Jpg && pixels.width.max(pixels.height) > LONGEST_JPG {
            return Err(tr("JPG로 저장하기에는 너무 깁니다. PNG로 저장해 보세요", "It is too long for a JPG file. Try PNG instead").into());
        }
        let file = match self {
            CropFormat::Jpg => gfx::jpeg(pixels, QUALITY),
            CropFormat::Png => gfx::png(pixels),
        };
        file.map_err(|e| if e.code() == E_OUTOFMEMORY { no_memory() } else { e.message() })
    }
}

fn no_memory() -> String {
    tr("메모리가 부족합니다", "There is not enough memory").into()
}

// ---- pixels ----

/// The pixels that belong to a part of a picture that is shown with this size: left, top, width and height.
pub fn pixel_rect(shown_w: u32, shown_h: u32, rect: CropRect) -> (u32, u32, u32, u32) {
    let along = |size: u32, from: f32, to: f32| {
        let at = |part: f32| (part.clamp(0.0, 1.0) as f64 * size as f64).round() as u32;
        let least = size.min(LEAST);
        let start = at(from).min(size - least);
        (start, at(to).clamp(start + least, size) - start)
    };
    let ((x, w), (y, h)) = (along(shown_w, rect.left, rect.right), along(shown_h, rect.top, rect.bottom));
    (x, y, w, h)
}

/// What can be seen in `rect` after the picture has made `turn` quarter turns to the right. `None` if there is nothing to cut, or not
/// enough memory.
pub fn crop_pixels(pixels: &Pixels, turn: u8, rect: CropRect) -> Option<Pixels> {
    let (w, h) = (pixels.width, pixels.height);
    if w == 0 || h == 0 || pixels.data.len() != w as usize * h as usize * 4 {
        return None;
    }
    let (shown_w, shown_h) = if turn & 1 == 1 { (h, w) } else { (w, h) };
    let (x, y, across, down) = pixel_rect(shown_w, shown_h, rect);
    // The same place in the picture as it is in its file. Only that has to be turned.
    let (left, top, width, height) = match turn % 4 {
        0 => (x, y, across, down),
        1 => (y, h - x - across, down, across),
        2 => (w - x - across, h - y - down, across, down),
        _ => (w - y - down, x, down, across),
    };
    let (row, own_row) = (w as usize * 4, width as usize * 4);
    let mut data = decode::zeroed(own_row * height as usize)?;
    let rows = pixels.data.chunks_exact(row).skip(top as usize);
    for (target, source) in data.chunks_exact_mut(own_row).zip(rows) {
        target.copy_from_slice(&source[left as usize * 4..][..own_row]);
    }
    decode::turned(Pixels { width, height, data }, turn).ok()
}

/// The same for the file of a picture. Only for threads with a [`decode::ImagingThread`].
pub fn cut_out(data: &[u8], name: &str, turn: u8, rect: CropRect) -> Result<Pixels, String> {
    if Found::read(data).frames.is_some() {
        return Err(MOVING.get().into());
    }
    match stills::all_pixels(data, name, &Control::default()) {
        Ok(Some(pixels)) => crop_pixels(&pixels, turn, rect).ok_or_else(no_memory),
        Ok(None) => Err(tr("사진이 너무 커서 원래 크기 그대로 잘라 낼 수 없습니다", "The picture is too large to be cropped at its full size").into()),
        Err(e) if e.code() == E_OUTOFMEMORY => Err(no_memory()),
        Err(_) => Err(tr("사진을 읽지 못했습니다", "Could not read the picture").into()),
    }
}

// ---- files ----

/// Where the new file is to be.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// Next to this picture, with a name that says what it is.
    Beside(PathBuf),
    /// Somebody has chosen this very name.
    At(PathBuf),
}

/// What a part of a picture is called.
pub fn cropped_name(name: &str, format: CropFormat) -> String {
    let stem = names::split_extension(name).0;
    trf!("{stem} 자르기.{}", "{stem} cropped.{}", format.extension())
}

/// Writes a new file and says where it is. It only gets its name when it is complete, and another number if there is such a file already:
/// even that one stays what it is which somebody has pointed at. Only for threads with a [`decode::ImagingThread`].
pub fn save_cropped(pixels: &Pixels, format: CropFormat, target: &Target) -> Result<PathBuf, String> {
    let (path, name, format) = match target {
        Target::Beside(original) => (original, cropped_name(&name_of(original), format), format),
        // What is in a file is what its name says.
        Target::At(chosen) => match (name_of(chosen), CropFormat::of(&name_of(chosen))) {
            (name, Some(own)) => (chosen, name, own),
            (name, None) => (chosen, format!("{name}.{}", format.extension()), format),
        },
    };
    let file = format.encode(pixels)?;
    let folder = path.parent().unwrap_or(Path::new("."));
    let unfinished = Unfinished::write(folder, None, &file).map_err(|e| os_message(&e))?;
    unfinished.finish(folder, &name).map_err(|e| e.to_string())
}

/// Puts it into the clipboard, both as a file and as pixels. `name` is that of the picture it comes from.
pub fn copy_cropped(owner: Option<isize>, pixels: &Pixels, format: CropFormat, name: &str) -> Result<(), String> {
    let file = format.encode(pixels)?;
    shell::copy_picture(owner, &file, None, &cropped_name(name, format)).map_err(|e| e.message())
}

// ---- the selection ----

/// What the mouse takes hold of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grip {
    /// An edge or a corner: -1 is left or above, 1 is right or below, and 0 is neither.
    Edge(i8, i8),
    /// All of the selection.
    Inside,
    /// Another selection begins here.
    New,
}

/// What is held at the moment. Everything is reckoned from where it began, so that nothing drifts away.
struct Held {
    grip: Grip,
    point: (f32, f32),
    start: [i64; 4],
    /// Further than somebody does who has only clicked.
    has_moved: bool,
}

/// Somebody is choosing a part of a picture. Places of the mouse come together with the place of the picture, which may be anywhere.
pub struct CropSession {
    pub format: CropFormat,
    /// Of the picture as it is shown, in its own pixels.
    size: (i64, i64),
    /// Left, top, right and bottom in whole pixels, so that a square really is one.
    edges: [i64; 4],
    held: Option<Held>,
}

/// From where to where, for something that goes `by` pixels from `anchor`. It has the least length there may be and stays inside.
fn span(anchor: i64, by: i64, size: i64) -> (i64, i64) {
    let length = by.abs().max(size.min(LEAST as i64)).min(size);
    let start = if by < 0 { anchor - length } else { anchor };
    let start = start.clamp(0, size - length);
    (start, start + length)
}

impl CropSession {
    /// `shown_w` and `shown_h` are the pixels of the picture after it was turned. Most of it is selected at first, with enough left
    /// around it to begin anew.
    pub fn new(shown_w: u32, shown_h: u32, format: CropFormat) -> CropSession {
        let size = (shown_w.max(1) as i64, shown_h.max(1) as i64);
        let margin = |size: i64| (size / 10).min((size - LEAST as i64).max(0) / 2);
        let (x, y) = (margin(size.0), margin(size.1));
        CropSession { format, size, edges: [x, y, size.0 - x, size.1 - y], held: None }
    }

    pub fn rect(&self) -> CropRect {
        let [left, top, right, bottom] = self.edges;
        let part = |at: i64, size: i64| (at as f64 / size as f64) as f32;
        CropRect { left: part(left, self.size.0), top: part(top, self.size.1), right: part(right, self.size.0), bottom: part(bottom, self.size.1) }
    }

    /// How many pixels are selected.
    pub fn pixels(&self) -> (u32, u32) {
        let [left, top, right, bottom] = self.edges;
        ((right - left) as u32, (bottom - top) as u32)
    }

    /// Where the selection is on a picture that lies there.
    pub fn place(&self, picture: Rect) -> Rect {
        let rect = self.rect();
        Rect::new(
            picture.x + rect.left * picture.w,
            picture.y + rect.top * picture.h,
            (rect.right - rect.left) * picture.w,
            (rect.bottom - rect.top) * picture.h,
        )
    }

    /// The corners and the middles of the edges.
    pub fn handles(&self, picture: Rect) -> [(Grip, (f32, f32)); 8] {
        let area = self.place(picture);
        [(-1, -1), (0, -1), (1, -1), (1, 0), (1, 1), (0, 1), (-1, 1), (-1, 0)]
            .map(|(h, v)| (Grip::Edge(h, v), (area.cx() + h as f32 * area.w / 2.0, area.cy() + v as f32 * area.h / 2.0)))
    }

    /// What lies under the mouse. An edge can be held anywhere, and not only at its handle.
    pub fn grip_at(&self, point: (f32, f32), picture: Rect) -> Grip {
        let area = self.place(picture);
        let side = |at: f32, start: f32, length: f32| {
            // However small the selection is, there is something left between its edges to move it.
            let inwards = REACH.min(length / 4.0);
            match at - start {
                d if d < -REACH || d > length + REACH => None,
                d if d <= inwards => Some(-1),
                d if d >= length - inwards => Some(1),
                _ => Some(0),
            }
        };
        match (side(point.0, area.x, area.w), side(point.1, area.y, area.h)) {
            (Some(0), Some(0)) => Grip::Inside,
            (Some(h), Some(v)) => Grip::Edge(h, v),
            _ => Grip::New,
        }
    }

    /// There are no slanted arrows and none that go up and down, so the one for all directions stands in for them.
    pub fn cursor(&self, point: (f32, f32), picture: Rect) -> Cursor {
        match self.held.as_ref().map_or_else(|| self.grip_at(point, picture), |held| held.grip) {
            Grip::Edge(_, 0) => Cursor::SizeWE,
            Grip::Edge(0, _) => Cursor::SizeNS,
            Grip::Edge(dx, dy) if dx == dy => Cursor::SizeNWSE,
            Grip::Edge(..) => Cursor::SizeNESW,
            Grip::Inside => Cursor::Grab,
            Grip::New => Cursor::Arrow,
        }
    }

    pub fn is_held(&self) -> bool {
        self.held.is_some()
    }

    pub fn press(&mut self, point: (f32, f32), picture: Rect) {
        self.held = Some(Held { grip: self.grip_at(point, picture), point, start: self.edges, has_moved: false });
    }

    pub fn release(&mut self) {
        self.held = None;
    }

    /// The mouse has gone to this point since it took hold of something. `is_square` keeps both sides equally long.
    pub fn drag(&mut self, point: (f32, f32), picture: Rect, is_square: bool) {
        let Some(held) = self.held.as_mut().filter(|_| picture.w > 0.0 && picture.h > 0.0) else { return };
        let ((w, h), [left, top, right, bottom], from) = (self.size, held.start, held.point);
        held.has_moved |= (point.0 - from.0).abs().max((point.1 - from.1).abs()) >= STILL;
        if !held.has_moved {
            return;
        }
        let across = |by: f32| (by as f64 / picture.w as f64 * w as f64).round() as i64;
        let down = |by: f32| (by as f64 / picture.h as f64 * h as f64).round() as i64;
        let by = (across(point.0 - from.0), down(point.1 - from.1));
        let least = (LEAST as i64).min(w).min(h);
        let ((left, right), (top, bottom)) = match held.grip {
            Grip::Inside => {
                let (x, y) = (by.0.clamp(-left, w - right), by.1.clamp(-top, h - bottom));
                ((left + x, right + x), (top + y, bottom + y))
            }
            Grip::New => {
                let anchor = (across(from.0 - picture.x).clamp(0, w), down(from.1 - picture.y).clamp(0, h));
                let to = (across(point.0 - picture.x).clamp(0, w), down(point.1 - picture.y).clamp(0, h));
                let mut by = (to.0 - anchor.0, to.1 - anchor.1);
                if is_square {
                    let room = |by: i64, anchor: i64, size: i64| if by < 0 { anchor } else { size - anchor };
                    let side = by.0.abs().max(by.1.abs()).min(room(by.0, anchor.0, w)).min(room(by.1, anchor.1, h)).max(least);
                    by = (if by.0 < 0 { -side } else { side }, if by.1 < 0 { -side } else { side });
                }
                (span(anchor.0, by.0, w), span(anchor.1, by.1, h))
            }
            Grip::Edge(across, down) => {
                // The other edge stays where it is. This one does not get past it, nor out of the picture.
                let pull = |which: i8, by: i64, start: i64, end: i64, size: i64| match which {
                    -1 => (end, start - end + by, end),
                    1 => (start, end - start + by, size - start),
                    _ => (start, end - start, size),
                };
                let (x, y) = (pull(across, by.0, left, right, w), pull(down, by.1, top, bottom, h));
                let length = |which: i8, (_, by, room): (i64, i64, i64)| (if which < 0 { -by } else { by }).min(room);
                let (mut wide, mut high) = (length(across, x), length(down, y));
                if is_square {
                    let side = match (across, down) {
                        (_, 0) => wide,
                        (0, _) => high,
                        _ => wide.max(high),
                    };
                    (wide, high) = (side.min(x.2).min(y.2).max(least), side.min(x.2).min(y.2).max(least));
                }
                let end_of = |which: i8, anchor: i64, length: i64, size: i64, middle: i64| match which {
                    -1 => span(anchor, -length.max(size.min(LEAST as i64)), size),
                    // It grows to both sides if nobody holds it.
                    0 if is_square => span((middle - length) / 2, length, size),
                    _ => span(anchor, length.max(size.min(LEAST as i64)), size),
                };
                (end_of(across, x.0, wide, w, left + right), end_of(down, y.0, high, h, top + bottom))
            }
        };
        self.edges = [left, top, right, bottom];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::decode::{decode_exactly, ImagingThread};
    use crate::loader::Detail;
    use crate::stream::tests::Folder;

    const WHOLE: CropRect = CropRect { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 };
    /// A picture of 1000 x 500 pixels that is shown at half its size.
    const PICTURE: Rect = Rect::new(100.0, 50.0, 500.0, 250.0);

    /// Every pixel says where it is.
    fn numbered(width: u32, height: u32) -> Pixels {
        Pixels { width, height, data: (0..height).flat_map(|y| (0..width).flat_map(move |x| [x as u8, y as u8, 7, 255])).collect() }
    }

    fn at(pixels: &Pixels, x: u32, y: u32) -> [u8; 4] {
        pixels.data[((y * pixels.width + x) * 4) as usize..][..4].try_into().unwrap()
    }

    fn see(path: &Path) -> Pixels {
        decode_exactly(&std::fs::read(path).unwrap(), Detail::Full).unwrap().frames.swap_remove(0).0
    }

    fn names_in(folder: &Folder) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&folder.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn session() -> CropSession {
        CropSession::new(1000, 500, CropFormat::Png)
    }

    /// Holds a point of the picture, both in its pixels, and brings it to another one.
    fn pull(session: &mut CropSession, from: (f32, f32), to: (f32, f32), is_square: bool) -> [i64; 4] {
        let on_screen = |(x, y): (f32, f32)| (PICTURE.x + x / 2.0, PICTURE.y + y / 2.0);
        session.press(on_screen(from), PICTURE);
        session.drag(on_screen(to), PICTURE, is_square);
        session.release();
        session.edges
    }

    /// The first one is what somebody sees, a red block in a blue picture. How it lies in the file depends on the turn.
    #[test]
    fn what_was_seen_is_what_is_cut_out() {
        const RED: [u8; 4] = [0, 0, 255, 255];
        const BLUE: [u8; 4] = [255, 0, 0, 255];
        let (w, h) = (60, 40);
        let block = |x: u32, y: u32| (12..30).contains(&x) && (4..14).contains(&y);
        let seen = Pixels { width: w, height: h, data: (0..w * h).flat_map(|i| if block(i % w, i / w) { RED } else { BLUE }).collect() };
        let rect = CropRect { left: 12.0 / 60.0, top: 4.0 / 40.0, right: 30.0 / 60.0, bottom: 14.0 / 40.0 };
        for turn in 0..4 {
            let file = decode::turned(seen.clone(), (4 - turn) % 4).unwrap();
            assert_eq!((file.width, file.height), if turn & 1 == 1 { (40, 60) } else { (60, 40) });
            let part = crop_pixels(&file, turn, rect).unwrap();
            assert_eq!((part.width, part.height), (18, 10), "{turn}");
            assert!(part.data.as_chunks::<4>().0.iter().all(|pixel| *pixel == RED), "{turn}");
            // One more to each side, and there is a blue frame around it.
            let rect = CropRect { left: 11.0 / 60.0, top: 3.0 / 40.0, right: 31.0 / 60.0, bottom: 15.0 / 40.0 };
            let part = crop_pixels(&file, turn, rect).unwrap();
            assert_eq!((part.width, part.height), (20, 12));
            for (x, y) in (0..20).flat_map(|x| (0..12).map(move |y| (x, y))) {
                let is_frame = x == 0 || y == 0 || x == 19 || y == 11;
                assert_eq!(at(&part, x, y), if is_frame { BLUE } else { RED }, "{turn}: {x} {y}");
            }
        }
    }

    /// Two ways to the same place: turning all of it first, and turning only what was cut out.
    #[test]
    fn no_pixel_is_in_another_place() {
        let picture = numbered(23, 17);
        for turn in 0..8 {
            let turned = decode::turned(picture.clone(), turn).unwrap();
            for rect in [WHOLE, CropRect { left: 0.13, top: 0.4, right: 0.77, bottom: 0.9 }, CropRect { left: 0.95, top: 0.0, right: 1.0, bottom: 0.1 }] {
                let (x, y, w, h) = pixel_rect(turned.width, turned.height, rect);
                let (part, expected) = (crop_pixels(&picture, turn, rect).unwrap(), turned.crop(x, y, w, h));
                assert_eq!((part.width, part.height, part.data == expected.data), (w, h, true), "{turn} {rect:?}");
            }
        }
    }

    #[test]
    fn there_is_always_something_left() {
        let rect = |left, top, right, bottom| CropRect { left, top, right, bottom };
        assert_eq!(pixel_rect(1000, 500, WHOLE), (0, 0, 1000, 500));
        assert_eq!(pixel_rect(1000, 500, rect(0.1, 0.2, 0.5, 0.4)), (100, 100, 400, 100));
        // Hardly anything, at the beginning, in the middle and at the end.
        assert_eq!(pixel_rect(1000, 500, rect(0.0, 0.5, 0.0001, 0.5001)), (0, 250, 4, 4));
        assert_eq!(pixel_rect(1000, 500, rect(0.9999, 0.9999, 1.0, 1.0)), (996, 496, 4, 4));
        // A picture that is smaller than that is what it is.
        assert_eq!((pixel_rect(3, 1, rect(0.4, 0.4, 0.5, 0.5)), pixel_rect(0, 0, WHOLE)), ((0, 0, 3, 1), (0, 0, 0, 0)));
        assert_eq!(pixel_rect(10, 10, rect(f32::NAN, -5.0, 9.0, f32::NAN)), (0, 0, 10, 4));

        assert!(crop_pixels(&Pixels { width: 0, height: 0, data: Vec::new() }, 0, WHOLE).is_none());
        assert!(crop_pixels(&Pixels { width: 9, height: 9, data: vec![0; 9] }, 0, WHOLE).is_none());
        let tiny = crop_pixels(&numbered(3, 2), 1, rect(0.9, 0.9, 1.0, 1.0)).unwrap();
        assert_eq!((tiny.width, tiny.height), (2, 3));
    }

    #[test]
    fn every_handle_pulls_its_own_edges() {
        assert_eq!((session().edges, session().pixels()), ([100, 50, 900, 450], (800, 400)));
        let handles = session().handles(PICTURE).map(|(grip, _)| grip);
        for (grip, expected) in handles.into_iter().zip([
            [140, 70, 900, 450],
            [100, 70, 900, 450],
            [100, 70, 940, 450],
            [100, 50, 940, 450],
            [100, 50, 940, 470],
            [100, 50, 900, 470],
            [140, 50, 900, 470],
            [140, 50, 900, 450],
        ]) {
            let mut session = session();
            let (_, from) = session.handles(PICTURE).into_iter().find(|(own, _)| *own == grip).unwrap();
            assert_eq!(session.grip_at(from, PICTURE), grip);
            session.press(from, PICTURE);
            // On the way there, it does not matter where else the mouse has been.
            session.drag((-1e4, 1e4), PICTURE, false);
            session.drag((from.0 + 20.0, from.1 + 10.0), PICTURE, false);
            assert_eq!(session.edges, expected, "{grip:?}");
        }
    }

    #[test]
    fn edges_stay_inside_and_apart() {
        // Far out of the picture, and far past the other edge.
        assert_eq!(pull(&mut session(), (900.0, 450.0), (5000.0, 5000.0), false), [100, 50, 1000, 500]);
        assert_eq!(pull(&mut session(), (900.0, 450.0), (-5000.0, -5000.0), false), [100, 50, 104, 54]);
        assert_eq!(pull(&mut session(), (100.0, 50.0), (-5000.0, -5000.0), false), [0, 0, 900, 450]);
        assert_eq!(pull(&mut session(), (100.0, 50.0), (5000.0, 5000.0), false), [896, 446, 900, 450]);
        // The whole of it keeps its size.
        assert_eq!(pull(&mut session(), (500.0, 250.0), (530.0, 240.0), false), [130, 40, 930, 440]);
        assert_eq!(pull(&mut session(), (500.0, 250.0), (-900.0, 900.0), true), [0, 100, 800, 500]);
    }

    #[test]
    fn another_selection_begins_outside() {
        let mut session = session();
        // Somebody only clicks there.
        assert_eq!(pull(&mut session, (20.0, 20.0), (24.0, 22.0), false), [100, 50, 900, 450]);
        assert_eq!(pull(&mut session, (20.0, 20.0), (60.0, 300.0), false), [20, 20, 60, 300]);
        // Back to where it began from, in the other direction, and from outside of the picture.
        assert_eq!(pull(&mut session, (800.0, 400.0), (300.0, 100.0), false), [300, 100, 800, 400]);
        assert_eq!(pull(&mut session, (-90.0, -40.0), (200.0, 90.0), false), [0, 0, 200, 90]);
        assert_eq!(pull(&mut session, (990.0, 490.0), (2000.0, 490.0), false), [990, 490, 1000, 494]);
        assert_eq!(pull(&mut session, (500.0, 499.0), (600.0, 499.0), false), [500, 496, 600, 500]);
    }

    #[test]
    fn shift_makes_a_square() {
        // A new one, as large as its longer side or as there is room for.
        assert_eq!(pull(&mut session(), (20.0, 20.0), (220.0, 120.0), true), [20, 20, 220, 220]);
        assert_eq!(pull(&mut session(), (950.0, 480.0), (650.0, 400.0), true), [650, 180, 950, 480]);
        assert_eq!(pull(&mut session(), (20.0, 20.0), (990.0, 120.0), true), [20, 20, 500, 500]);
        // At a corner, the one across from it stays.
        assert_eq!(pull(&mut session(), (900.0, 450.0), (300.0, 250.0), true), [100, 50, 300, 250]);
        assert_eq!(pull(&mut session(), (100.0, 50.0), (700.0, 400.0), true), [700, 250, 900, 450]);
        assert_eq!(pull(&mut session(), (900.0, 450.0), (5000.0, 5000.0), true), [100, 50, 550, 500]);
        // At an edge, it grows to both sides of the middle.
        assert_eq!(pull(&mut session(), (900.0, 250.0), (400.0, 250.0), true), [100, 100, 400, 400]);
        assert_eq!(pull(&mut session(), (500.0, 450.0), (500.0, 250.0), true), [400, 50, 600, 250]);
        // The key may come and go while the mouse is held.
        let mut session = session();
        session.press((110.0, 60.0), PICTURE);
        for (is_square, expected) in [(false, [20, 20, 220, 120]), (true, [20, 20, 220, 220]), (false, [20, 20, 220, 120])] {
            session.drag((210.0, 110.0), PICTURE, is_square);
            assert_eq!(session.edges, expected);
        }
        // What was a square stays one in the file.
        let (x, y, w, h) = pixel_rect(997, 331, { let mut s = CropSession::new(997, 331, CropFormat::Png); s.press((101.0, 51.0), PICTURE); s.drag((203.0, 77.0), PICTURE, true); s.rect() });
        assert!(w == h && w > 100 && x + w <= 997 && y + h <= 331, "{x} {y} {w} {h}");
    }

    /// Whatever somebody does with the mouse, and however small the picture is.
    #[test]
    fn a_selection_is_always_a_part_of_the_picture() {
        let mut state = 7u32;
        let mut next = |most: u32| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 8) % most
        };
        for (w, h) in [(1, 1), (3, 900), (4, 5), (5, 4), (17, 13), (6000, 4000), (30_000, 9)] {
            let mut session = CropSession::new(w, h, CropFormat::Jpg);
            for _ in 0..4000 {
                let mut point = || (next(900) as f32 - 100.0, next(500) as f32 - 100.0);
                let (from, to) = (point(), point());
                let is_square = next(2) == 0;
                session.press(from, PICTURE);
                let grip = session.held.as_ref().unwrap().grip;
                session.drag(to, PICTURE, is_square);
                session.release();
                let (rect, (wide, high)) = (session.rect(), session.pixels());
                assert!(0.0 <= rect.left && rect.left < rect.right && rect.right <= 1.0, "{rect:?}");
                assert!(0.0 <= rect.top && rect.top < rect.bottom && rect.bottom <= 1.0, "{rect:?}");
                assert!(wide >= w.min(4) && high >= h.min(4), "{wide} {high}");
                // What is written on it is what comes out.
                let (_, _, cut_w, cut_h) = pixel_rect(w, h, rect);
                assert_eq!((cut_w, cut_h), (wide, high));
                let has_moved = (to.0 - from.0).abs().max((to.1 - from.1).abs()) >= STILL;
                if is_square && has_moved && grip != Grip::Inside && w.min(h) >= 4 {
                    assert_eq!(wide, high, "{grip:?} {w} {h}");
                }
            }
        }
    }

    #[test]
    fn the_mouse_says_what_it_would_hold() {
        let mut session = session();
        for (point, grip, cursor) in [
            ((150.0, 75.0), Grip::Edge(-1, -1), Cursor::SizeNWSE),
            ((155.0, 200.0), Grip::Edge(-1, 0), Cursor::SizeWE),
            ((545.0, 200.0), Grip::Edge(1, 0), Cursor::SizeWE),
            ((350.0, 70.0), Grip::Edge(0, -1), Cursor::SizeNS),
            ((350.0, 170.0), Grip::Inside, Cursor::Grab),
            ((110.0, 170.0), Grip::New, Cursor::Arrow),
        ] {
            assert_eq!((session.grip_at(point, PICTURE), session.cursor(point, PICTURE)), (grip, cursor), "{point:?}");
        }
        // It stays the same as long as something is held, wherever the mouse goes.
        session.press((155.0, 200.0), PICTURE);
        assert!(session.is_held() && session.cursor((350.0, 170.0), PICTURE) == Cursor::SizeWE);
        session.release();
        // A very small one can still be moved.
        pull(&mut session, (20.0, 20.0), (40.0, 40.0), false);
        assert_eq!(session.grip_at((115.0, 65.0), PICTURE), Grip::Inside);
    }

    #[test]
    fn a_new_file_replaces_nothing() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("crop-save");
        let original = folder.write("도봉산.가을.png", gfx::png(&numbered(40, 30)).unwrap());
        let before = std::fs::read(&original).unwrap();
        let date = original.metadata().unwrap().modified().unwrap();
        let rect = CropRect { left: 0.25, top: 0.0, right: 0.5, bottom: 0.5 };
        let part = cut_out(&before, "도봉산.가을.png", 0, rect).unwrap();
        for name in ["도봉산.가을 자르기.png", "도봉산.가을 자르기 (2).png", "도봉산.가을 자르기 (3).png"] {
            assert_eq!(save_cropped(&part, CropFormat::Png, &Target::Beside(original.clone())), Ok(folder.0.join(name)));
        }
        let seen = see(&folder.0.join("도봉산.가을 자르기 (3).png"));
        assert_eq!((seen.width, seen.height, seen.data == part.data), (10, 15, true));
        assert_eq!((at(&seen, 0, 0), at(&seen, 9, 14)), ([10, 0, 7, 255], [19, 14, 7, 255]));

        // Somebody points at the picture itself, or at something that no name says anything about.
        assert_eq!(save_cropped(&part, CropFormat::Jpg, &Target::At(original.clone())), Ok(folder.0.join("도봉산.가을 (2).png")));
        assert_eq!(save_cropped(&part, CropFormat::Png, &Target::At(folder.0.join("a.JPG"))), Ok(folder.0.join("a.JPG")));
        assert_eq!(save_cropped(&part, CropFormat::Jpg, &Target::At(folder.0.join("v2.0"))), Ok(folder.0.join("v2.0.jpg")));
        assert!(std::fs::read(folder.0.join("도봉산.가을 (2).png")).unwrap().starts_with(b"\x89PNG"));
        assert!(["a.JPG", "v2.0.jpg"].iter().all(|name| std::fs::read(folder.0.join(name)).unwrap().starts_with(b"\xFF\xD8\xFF")));

        assert_eq!((std::fs::read(&original).unwrap(), original.metadata().unwrap().modified().unwrap()), (before, date));
        // Nothing half done is left behind, also where nothing can be written.
        assert!(save_cropped(&part, CropFormat::Png, &Target::Beside(folder.0.join("gone/a.png"))).is_err());
        assert!(names_in(&folder).len() == 7 && !names_in(&folder).iter().any(|name| name.starts_with("~dz-")), "{:?}", names_in(&folder));
    }

    #[test]
    fn transparent_parts_lie_on_white_paper() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("crop-white");
        // Red, nothing at all, and half of a blue, each of them 16 wide.
        let pixel = |i: u32| [[0, 0, 255, 255], [0; 4], [128, 0, 0, 128]][(i % 48 / 16) as usize];
        let png = gfx::png(&Pixels { width: 48, height: 16, data: (0..48 * 16).flat_map(pixel).collect() }).unwrap();
        // Turned to the right, the red is above.
        let part = cut_out(&png, "a.png", 1, WHOLE).unwrap();
        assert_eq!((part.width, part.height), (16, 48));
        let target = Target::Beside(folder.0.join("a.png"));
        let seen = see(&save_cropped(&part, CropFormat::Jpg, &target).unwrap());
        for (y, wanted) in [(8, [0, 0, 255, 255]), (24, [255; 4]), (40, [255, 127, 127, 255])] {
            assert!(at(&seen, 8, y).iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 8), "{:?} instead of {wanted:?}", at(&seen, 8, y));
        }
        // In a PNG file it is still transparent.
        assert_eq!(at(&see(&save_cropped(&part, CropFormat::Png, &target).unwrap()), 8, 24), [0; 4]);
        assert_eq!(names_in(&folder), ["a 자르기.jpg", "a 자르기.png"]);
    }

    #[test]
    fn whatever_cannot_be_cut_has_a_reason() {
        let _imaging = ImagingThread::new();
        let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xFF\0\0\0\xFF\0".to_vec();
        (0..2).for_each(|_| gif.extend(b"\x21\xF9\x04\x04\x14\0\0\0\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0"));
        gif.push(0x3B);
        assert_eq!(cut_out(&gif, "a.gif", 0, WHOLE).err().as_deref(), Some(MOVING.get()));
        assert_eq!(cut_out(b"nothing", "a.png", 0, WHOLE).err().as_deref(), Some("사진을 읽지 못했습니다"));
        let long = Pixels { width: 4, height: 65_501, data: vec![255; 4 * 65_501 * 4] };
        assert!(CropFormat::Jpg.encode(&long).unwrap_err().starts_with("JPG로 저장하기에는") && CropFormat::Png.encode(&long).is_ok());
        assert!(crate::decode::tests::with_parts(0, || crop_pixels(&numbered(9, 9), 0, WHOLE)).is_none());
    }

    #[test]
    fn photos_stay_photos() {
        for (name, format) in [("a.jpg", CropFormat::Jpg), ("b.JPEG", CropFormat::Jpg), ("c.png", CropFormat::Png), ("d.webp", CropFormat::Png), ("e", CropFormat::Png)] {
            assert_eq!(CropFormat::usual_for(name), format, "{name}");
        }
        assert_eq!((cropped_name("a.b.webp", CropFormat::Png), cropped_name("a", CropFormat::Jpg)), ("a.b 자르기.png".into(), "a 자르기.jpg".into()));
    }
}
