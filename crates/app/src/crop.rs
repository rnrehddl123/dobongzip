//! Cuts a part out of a picture and makes a new file of it, or copies it. It can be turned and mirrored on the way, but this is not an
//! editor: nothing else can be done to the picture.
//!
//! The picture that it comes from is only ever read. A new file never replaces another one, and nothing in here is written down anywhere.

use std::path::{Path, PathBuf};

use dz_engine::error::os_message;
use dz_engine::lang::{tr, Text};
use dz_engine::{names, trf, Control, Error};
use windows::Win32::Foundation::E_OUTOFMEMORY;

use crate::convert::{self, name_of, PhotoFormat};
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

impl CropRect {
    /// What of it lies within the picture. `None` if that is nothing, or all of it, so that there is nothing to cut.
    pub fn inside(self) -> Option<CropRect> {
        /// Less than a tenth of a pixel, however large the picture is.
        const NOTHING: f32 = 1e-5;
        let [left, top, right, bottom] = [self.left, self.top, self.right, self.bottom].map(|part| part.clamp(0.0, 1.0));
        let is_whole = left < NOTHING && top < NOTHING && right > 1.0 - NOTHING && bottom > 1.0 - NOTHING;
        (right > left && bottom > top && !is_whole).then_some(CropRect { left, top, right, bottom })
    }
}

/// A part of the pictures of a film.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FilmCrop {
    pub rect: CropRect,
    /// How large all of a picture is as it is seen: upright, and with square pixels.
    pub shown: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropFormat {
    Jpg,
    Png,
    /// Only with ffmpeg.
    Webp,
    /// The same.
    Avif,
}

impl CropFormat {
    const ALL: [CropFormat; 4] = [CropFormat::Jpg, CropFormat::Png, CropFormat::Webp, CropFormat::Avif];

    /// Those that a file can be made of, depending on whether ffmpeg is there.
    pub fn possible(has_tool: bool) -> &'static [CropFormat] {
        if has_tool { &CropFormat::ALL } else { &[CropFormat::Jpg, CropFormat::Png] }
    }

    /// A photo stays a JPG file. Of everything else, nothing is to be lost.
    pub fn usual_for(name: &str) -> CropFormat {
        CropFormat::of(name, false).unwrap_or(CropFormat::Png)
    }

    /// What a file with this name has to hold, if it is one of those that are possible.
    fn of(name: &str, has_tool: bool) -> Option<CropFormat> {
        CropFormat::possible(has_tool).iter().copied().find(|format| format.photo().is_format_of(name))
    }

    fn photo(self) -> PhotoFormat {
        match self {
            CropFormat::Jpg => PhotoFormat::Jpg,
            CropFormat::Png => PhotoFormat::Png,
            CropFormat::Webp => PhotoFormat::Webp,
            CropFormat::Avif => PhotoFormat::Avif,
        }
    }

    pub fn label(self) -> &'static str {
        self.photo().label()
    }

    fn extension(self) -> &'static str {
        self.photo().extension()
    }

    /// A file with these pixels. In a JPG file, whatever is transparent lies on white paper. `tool` is where ffmpeg is.
    fn encode(self, pixels: &Pixels, tool: Option<&Path>, stop: &Control) -> Result<Vec<u8>, String> {
        /// The format itself has room for a few more, but Windows does not write them.
        const LONGEST_JPG: u32 = 65_500;
        let longest = pixels.width.max(pixels.height);
        let file = match self {
            CropFormat::Jpg if longest > LONGEST_JPG => {
                return Err(tr("JPG로 저장하기에는 너무 깁니다. PNG로 저장해 보세요", "It is too long for a JPG file. Try PNG instead").into());
            }
            CropFormat::Webp if longest > convert::LONGEST_WEBP => {
                return Err(tr("WebP로 저장하기에는 너무 깁니다. PNG로 저장해 보세요", "It is too long for a WebP file. Try PNG instead").into());
            }
            CropFormat::Webp => {
                let tool = tool.ok_or(tr("WebP로 저장하려면 FFmpeg가 필요합니다", "FFmpeg is needed to save as WebP"))?;
                // This is said within a line, where no other sentence ends.
                return convert::webp(tool, pixels, QUALITY, stop).map_err(|e| e.trim_end_matches('.').into());
            }
            CropFormat::Avif if longest > convert::LONGEST_AVIF => {
                return Err(tr("AVIF로 저장하기에는 너무 깁니다. PNG로 저장해 보세요", "It is too long for an AVIF file. Try PNG instead").into());
            }
            CropFormat::Avif => {
                let tool = tool.ok_or(tr("AVIF로 저장하려면 FFmpeg가 필요합니다", "FFmpeg is needed to save as AVIF"))?;
                return convert::avif(tool, pixels, QUALITY, stop).map_err(|e| e.trim_end_matches('.').into());
            }
            CropFormat::Jpg => gfx::jpeg(pixels, QUALITY),
            CropFormat::Png => gfx::png(pixels),
        };
        file.map_err(|e| if e.code() == E_OUTOFMEMORY { no_memory() } else { e.message() })
    }
}

/// How a picture is looked at: turned to the right by quarters, and after that in a mirror or not. Whatever somebody does with it, in any
/// order, comes down to one of these eight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pose {
    pub turn: u8,
    pub is_mirrored: bool,
}

impl From<u8> for Pose {
    fn from(turn: u8) -> Pose {
        Pose { turn: turn % 4, is_mirrored: false }
    }
}

impl Pose {
    /// The same for a picture that had been turned before.
    pub fn after(self, turn: u8) -> Pose {
        Pose { turn: (self.turn + turn) % 4, ..self }
    }

    /// In the mirror, everything turns the other way.
    fn turned_right(self) -> Pose {
        Pose { turn: (self.turn + if self.is_mirrored { 3 } else { 1 }) % 4, ..self }
    }

    /// Left and right change places.
    fn mirrored(self) -> Pose {
        Pose { is_mirrored: !self.is_mirrored, ..self }
    }

    /// Above and below change places, which is half a turn and then the mirror.
    fn upside_down(self) -> Pose {
        self.mirrored().after(2)
    }
}

/// Which shape a selection has to have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Aspect {
    #[default]
    Free,
    /// That of the picture itself.
    Original,
    Ratio(u8, u8),
}

impl Aspect {
    pub const ALL: [Aspect; 6] = [Aspect::Free, Aspect::Original, Aspect::Ratio(1, 1), Aspect::Ratio(4, 3), Aspect::Ratio(16, 9), Aspect::Ratio(3, 2)];

    pub fn label(self) -> String {
        match self {
            Aspect::Free => tr("자유", "Free").into(),
            Aspect::Original => tr("원본", "Original").into(),
            Aspect::Ratio(wide, high) => format!("{wide}:{high}"),
        }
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

/// What can be seen in `rect` when somebody looks at the picture like that. A number alone says how many quarter turns to the right it has
/// made. `None` if there is nothing to cut, or not enough memory.
pub fn crop_pixels(pixels: &Pixels, pose: impl Into<Pose>, rect: CropRect) -> Option<Pixels> {
    let Pose { turn, is_mirrored } = pose.into();
    let (w, h) = (pixels.width, pixels.height);
    if w == 0 || h == 0 || pixels.data.len() != w as usize * h as usize * 4 {
        return None;
    }
    let (shown_w, shown_h) = if turn & 1 == 1 { (h, w) } else { (w, h) };
    let (x, y, across, down) = pixel_rect(shown_w, shown_h, rect);
    // Before it was mirrored, it was as far away from the other side.
    let x = if is_mirrored { shown_w - x - across } else { x };    // The same place in the picture as it is in its file. Only that has to be turned.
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
    decode::turned_and_mirrored(Pixels { width, height, data }, turn, is_mirrored).ok()
}

/// The same for the file of a picture. Only for threads with a [`decode::ImagingThread`].
pub fn cut_out(data: &[u8], name: &str, pose: impl Into<Pose>, rect: CropRect) -> Result<Pixels, String> {
    if Found::read(data).frames.is_some() {
        return Err(MOVING.get().into());
    }
    match stills::all_pixels(data, name, &Control::default()) {
        Ok(Some(pixels)) => crop_pixels(&pixels, pose, rect).ok_or_else(no_memory),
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
/// even that one stays what it is which somebody has pointed at. `tool` is where ffmpeg is, if it is anywhere. Whoever cancels `stop` before
/// that gets no file. Only for threads with a [`decode::ImagingThread`].
pub fn save_cropped(pixels: &Pixels, format: CropFormat, target: &Target, tool: Option<&Path>, stop: &Control) -> Result<PathBuf, String> {
    let (path, name, format) = match target {
        Target::Beside(original) => (original, cropped_name(&name_of(original), format), format),
        // What is in a file is what its name says.
        Target::At(chosen) => match (name_of(chosen), CropFormat::of(&name_of(chosen), tool.is_some())) {
            (name, Some(own)) => (chosen, name, own),
            (name, None) => (chosen, format!("{name}.{}", format.extension()), format),
        },
    };
    let file = format.encode(pixels, tool, stop)?;
    let folder = path.parent().unwrap_or(Path::new("."));
    let unfinished = Unfinished::write(folder, None, &file).map_err(|e| os_message(&e))?;
    // From here on it is too late to cancel it.
    let _sealed = stop.seal().ok_or_else(|| Error::Cancelled.to_string())?;
    unfinished.finish(folder, &name).map_err(|e| e.to_string())
}

/// Puts it into the clipboard, both as a file and as pixels. `name` is that of the picture it comes from.
/// Whoever cancels `stop` before that leaves the clipboard untouched and keeps no temporary file.
pub fn copy_cropped(owner: Option<isize>, pixels: &Pixels, format: CropFormat, name: &str, stop: &Control) -> Result<(), String> {
    // Hardly any program takes a WebP or an AVIF file from there.
    let format = if format.photo().needs_ffmpeg() { CropFormat::Png } else { format };
    let file = format.encode(pixels, None, stop)?;
    shell::copy_picture_until(owner, &file, None, &cropped_name(name, format), stop)
}

#[cfg(test)]
pub(crate) fn copy_cropped_test(
    owner: Option<isize>,
    pixels: &Pixels,
    format: CropFormat,
    name: &str,
    stop: &Control,
    before_seal: impl FnOnce(&Path),
    commit: impl FnOnce(PathBuf) -> windows::core::Result<()>,
) -> Result<(), String> {
    let format = if format.photo().needs_ffmpeg() { CropFormat::Png } else { format };
    let file = format.encode(pixels, None, stop)?;
    shell::copy_picture_test(owner, &file, None, &cropped_name(name, format), stop, before_seal, commit)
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
    aspect: Aspect,
    /// What was done to the picture since this has begun.
    pose: Pose,
    held: Option<Held>,
}

/// A shape that has to stay as it is, for a selection within a picture of a certain size.
#[derive(Clone, Copy)]
struct Shape {
    /// Width for every pixel of the height.
    ratio: f64,
    size: (i64, i64),
}

impl Shape {
    /// The largest width that has this much room to both sides.
    fn widest(&self, room: (i64, i64)) -> f64 {
        (room.0 as f64).min(room.1 as f64 * self.ratio)
    }

    /// Width and height for something as wide as that, as far as there is room. Neither of them is shorter than what somebody can take hold
    /// of, unless the picture is.
    fn fit(&self, wide: f64, room: (i64, i64)) -> (i64, i64) {
        let least = (LEAST as i64).min(self.size.0).min(self.size.1) as f64;
        let least = least.max(least * self.ratio).min(self.widest(self.size));
        let wide = wide.min(self.widest(room)).max(least);
        let side = |length: f64, size: i64| (length.round() as i64).clamp(1, size);
        let across = side(wide, self.size.0);
        (across, side(across as f64 / self.ratio, self.size.1))
    }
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
        CropSession { format, size, edges: [x, y, size.0 - x, size.1 - y], aspect: Aspect::Free, pose: Pose::default(), held: None }
    }

    pub fn aspect(&self) -> Aspect {
        self.aspect
    }

    pub fn pose(&self) -> Pose {
        self.pose
    }

    /// The shape that a selection has to have. As long as nothing is chosen, somebody can still ask for a square.
    fn shape(&self, is_square: bool) -> Option<Shape> {
        let ratio = match self.aspect {
            Aspect::Free if !is_square => return None,
            Aspect::Free => 1.0,
            Aspect::Original => self.size.0 as f64 / self.size.1 as f64,
            Aspect::Ratio(wide, high) => wide as f64 / high as f64,
        };
        Some(Shape { ratio, size: self.size })
    }

    /// The selection takes on another shape. Its middle stays where it is, and it remains as large as it can.
    pub fn set_aspect(&mut self, aspect: Aspect) {
        self.aspect = aspect;
        self.held = None;
        let Some(shape) = self.shape(false) else { return };
        let ([left, top, right, bottom], (w, h)) = (self.edges, self.size);
        // Twice as far from the edge as the middle is.
        let (x, y) = (left + right, top + bottom);
        let area = (right - left) as f64 * (bottom - top) as f64;
        let (wide, high) = shape.fit((area * shape.ratio).sqrt(), (x.min(2 * w - x), y.min(2 * h - y)));
        let along = |middle: i64, length: i64, size: i64| ((middle - length) / 2).clamp(0, size - length);
        let (left, top) = (along(x, wide, w), along(y, high, h));
        self.edges = [left, top, left + wide, top + high];
    }

    /// The picture turns to the right, and the selection with it. It has the shape that was chosen afterwards as well.
    pub fn turn_right(&mut self) {
        let ([left, top, right, bottom], (w, h)) = (self.edges, self.size);
        (self.edges, self.size) = ([h - bottom, left, h - top, right], (h, w));
        self.pose = self.pose.turned_right();
        self.set_aspect(self.aspect);
    }

    /// Left and right change places, and so do those of the selection.
    pub fn mirror(&mut self) {
        let [left, top, right, bottom] = self.edges;
        self.edges = [self.size.0 - right, top, self.size.0 - left, bottom];
        (self.pose, self.held) = (self.pose.mirrored(), None);
    }

    /// The same for above and below.
    pub fn turn_over(&mut self) {
        let [left, top, right, bottom] = self.edges;
        self.edges = [left, self.size.1 - bottom, right, self.size.1 - top];
        (self.pose, self.held) = (self.pose.upside_down(), None);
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

    /// The mouse has gone to this point since it took hold of something. `is_square` keeps both sides equally long, unless another shape was
    /// chosen.
    pub fn drag(&mut self, point: (f32, f32), picture: Rect, is_square: bool) {
        let shape = self.shape(is_square);
        let Some(held) = self.held.as_mut().filter(|_| picture.w > 0.0 && picture.h > 0.0) else { return };
        let ((w, h), [left, top, right, bottom], from) = (self.size, held.start, held.point);
        held.has_moved |= (point.0 - from.0).abs().max((point.1 - from.1).abs()) >= STILL;
        if !held.has_moved {
            return;
        }
        let across = |by: f32| (by as f64 / picture.w as f64 * w as f64).round() as i64;
        let down = |by: f32| (by as f64 / picture.h as f64 * h as f64).round() as i64;
        let by = (across(point.0 - from.0), down(point.1 - from.1));
        let ((left, right), (top, bottom)) = match held.grip {
            Grip::Inside => {
                let (x, y) = (by.0.clamp(-left, w - right), by.1.clamp(-top, h - bottom));
                ((left + x, right + x), (top + y, bottom + y))
            }
            Grip::New => {
                let anchor = (across(from.0 - picture.x).clamp(0, w), down(from.1 - picture.y).clamp(0, h));
                let to = (across(point.0 - picture.x).clamp(0, w), down(point.1 - picture.y).clamp(0, h));
                let mut by = (to.0 - anchor.0, to.1 - anchor.1);
                if let Some(shape) = shape {
                    let room = |by: i64, anchor: i64, size: i64| if by < 0 { anchor } else { size - anchor };
                    let wide = (by.0.abs() as f64).max(by.1.abs() as f64 * shape.ratio);
                    let (wide, high) = shape.fit(wide, (room(by.0, anchor.0, w), room(by.1, anchor.1, h)));
                    by = (if by.0 < 0 { -wide } else { wide }, if by.1 < 0 { -high } else { high });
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
                if let Some(shape) = shape {
                    let (along, up) = (wide as f64, high as f64 * shape.ratio);
                    let wanted = match (across, down) {
                        (_, 0) => along,
                        (0, _) => up,
                        _ => along.max(up),
                    };
                    (wide, high) = shape.fit(wanted, (x.2, y.2));
                }
                let end_of = |which: i8, anchor: i64, length: i64, size: i64, middle: i64| match which {
                    -1 => span(anchor, -length.max(size.min(LEAST as i64)), size),
                    // It grows to both sides if nobody holds it.
                    0 if shape.is_some() => span((middle - length) / 2, length, size),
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

    /// Nobody cancels it.
    fn save_cropped(pixels: &Pixels, format: CropFormat, target: &Target, tool: Option<&Path>) -> Result<PathBuf, String> {
        super::save_cropped(pixels, format, target, tool, &Control::default())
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

    /// Whatever somebody does and in whatever order, compared with doing the same to all of the picture, step by step.
    #[test]
    fn turning_and_mirroring_go_together() {
        fn redone(pixels: &Pixels, size: (u32, u32), from: impl Fn(u32, u32) -> (u32, u32)) -> Pixels {
            let data = (0..size.1).flat_map(|y| (0..size.0).map(move |x| (x, y))).flat_map(|(x, y)| { let (x, y) = from(x, y); at(pixels, x, y) }).collect();
            Pixels { width: size.0, height: size.1, data }
        }
        let steps: [fn(&mut CropSession); 3] = [CropSession::turn_right, CropSession::mirror, CropSession::turn_over];
        let file = numbered(47, 31);
        let mut poses = std::collections::HashSet::new();
        // How it was turned in the viewer before, and then up to four steps.
        for (before, order) in (0..4u8).flat_map(|before| (0..81usize).map(move |order| (before, order))) {
            let mut seen = decode::turned(file.clone(), before).unwrap();
            let mut session = CropSession::new(seen.width, seen.height, CropFormat::Png);
            session.edges = [3, 5, 3 + 17, 5 + 11];
            let mut part = seen.crop(3, 5, 17, 11);
            for step in [1, 3, 9, 27].map(|digit| order / digit % 3) {
                steps[step](&mut session);
                for all in [&mut seen, &mut part] {
                    let (w, h) = (all.width, all.height);
                    *all = match step {
                        0 => redone(all, (h, w), |x, y| (y, h - 1 - x)),
                        1 => redone(all, (w, h), |x, y| (w - 1 - x, y)),
                        _ => redone(all, (w, h), |x, y| (x, h - 1 - y)),
                    };
                }
                let pose = session.pose().after(before);
                poses.insert((pose.turn, pose.is_mirrored));
                let whole = crop_pixels(&file, pose, WHOLE).unwrap();
                assert_eq!((whole.width, whole.height, whole.data == seen.data), (seen.width, seen.height, true), "{before} {order} {pose:?}");
                // What was selected still is.
                let cut = crop_pixels(&file, pose, session.rect()).unwrap();
                assert_eq!((cut.width, cut.height, cut.data == part.data), (part.width, part.height, true), "{before} {order} {pose:?}");
            }
        }
        assert_eq!(poses.len(), 8);
    }

    #[test]
    fn a_shape_stays_what_it_is() {
        let ratios = Aspect::ALL.map(|aspect| match aspect {
            Aspect::Free => 0.0,
            Aspect::Original => 2.0,
            Aspect::Ratio(wide, high) => wide as f64 / high as f64,
        });
        assert_eq!(Aspect::ALL.map(Aspect::label), ["자유", "원본", "1:1", "4:3", "16:9", "3:2"]);
        for (aspect, ratio) in Aspect::ALL.into_iter().zip(ratios).skip(1) {
            let has_shape = |session: &CropSession| {
                let (wide, high) = session.pixels();
                assert!((wide as f64 / ratio - high as f64).abs() <= 1.0, "{aspect:?}: {wide} x {high}");
            };
            // Around the same middle, and not much smaller than it was.
            let mut session = session();
            session.set_aspect(aspect);
            has_shape(&session);
            let [left, top, right, bottom] = session.edges;
            assert!((left + right - 1000).abs() <= 1 && (top + bottom - 500).abs() <= 1, "{aspect:?}: {:?}", session.edges);
            assert!((right - left) * (bottom - top) > 240_000, "{aspect:?}: {:?}", session.edges);
            // A new one, a corner, an edge, and the whole of it. Shift changes nothing about that.
            for (from, to) in [((5.0, 5.0), (300.0, 40.0)), ((300.0, 5.0 + 295.0 / ratio as f32), (400.0, 480.0)), ((5.0, 60.0), (120.0, 60.0)), ((250.0, 150.0), (900.0, 200.0))] {
                pull(&mut session, from, to, true);
                has_shape(&session);
            }
            // The picture has turned, but what was chosen is still what comes out. Its own shape is another one now.
            let before = session.pixels();
            session.turn_right();
            let (wide, high) = session.pixels();
            let ratio = if aspect == Aspect::Original { 0.5 } else { ratio };
            assert!((wide as f64 / ratio - high as f64).abs() <= 2.0, "{aspect:?}: {wide} x {high} after {before:?}");
        }
        let mut session = session();
        session.set_aspect(Aspect::Ratio(16, 9));
        assert_eq!(pull(&mut session, (5.0, 5.0), (325.0, 40.0), false), [5, 5, 325, 185]);
        assert_eq!(pull(&mut session, (325.0, 185.0), (5000.0, 5000.0), false), [5, 5, 885, 500]);
        // Whoever is free again keeps what there is.
        session.set_aspect(Aspect::Free);
        assert_eq!(session.edges, [5, 5, 885, 500]);
        assert_eq!(pull(&mut session, (885.0, 250.0), (400.0, 250.0), false), [5, 5, 400, 500]);
    }

    /// Whatever somebody does with the mouse and the tools.
    #[test]
    fn no_shape_leaves_the_picture() {
        let mut state = 11u32;
        let mut next = |most: u32| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 8) % most
        };
        for (w, h) in [(1, 1), (3, 900), (4, 5), (17, 13), (640, 480), (6000, 4000), (30_000, 9)] {
            let mut session = CropSession::new(w, h, CropFormat::Jpg);
            for _ in 0..4000 {
                match next(12) {
                    0 => session.turn_right(),
                    1 => session.mirror(),
                    2 => session.turn_over(),
                    3 | 4 => session.set_aspect(Aspect::ALL[next(6) as usize]),
                    _ => {
                        let mut point = || (next(900) as f32 - 100.0, next(500) as f32 - 100.0);
                        let (from, to) = (point(), point());
                        session.press(from, PICTURE);
                        session.drag(to, PICTURE, next(2) == 0);
                        session.release();
                    }
                }
                let ([left, top, right, bottom], size) = (session.edges, session.size);
                assert!(0 <= left && left < right && right <= size.0 && 0 <= top && top < bottom && bottom <= size.1, "{:?} of {size:?}", session.edges);
                assert_eq!(size, if session.pose().turn & 1 == 1 { (h as i64, w as i64) } else { (w as i64, h as i64) });
                let (wide, high) = session.pixels();
                let (_, _, cut_w, cut_h) = pixel_rect(size.0 as u32, size.1 as u32, session.rect());
                assert!((cut_w, cut_h) == (wide, high) || wide.min(high) < LEAST, "{wide} x {high}: {cut_w} x {cut_h}");
                if let (Some(Shape { ratio, .. }), true) = (session.shape(false), w.min(h) >= 480) {
                    assert!((wide as f64 / ratio - high as f64).abs() <= 1.0, "{:?}: {wide} x {high}", session.aspect());
                }
            }
        }
    }

    #[test]
    fn webp_needs_ffmpeg() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("crop-webp");
        assert_eq!((CropFormat::possible(false).len(), CropFormat::possible(true).len()), (2, 4));
        let (part, target) = (numbered(40, 30), Target::Beside(folder.0.join("a.png")));
        assert_eq!(save_cropped(&part, CropFormat::Webp, &target, None).err().as_deref(), Some("WebP로 저장하려면 FFmpeg가 필요합니다"));
        // Without it, no file is called like something that it is not.
        assert_eq!(save_cropped(&part, CropFormat::Png, &Target::At(folder.0.join("b.webp")), None), Ok(folder.0.join("b.webp.png")));
        let Some(tool) = crate::ffmpeg::find(None) else { return };
        assert_eq!(save_cropped(&part, CropFormat::Webp, &target, Some(&tool)), Ok(folder.0.join("a 자르기.webp")));
        assert_eq!(save_cropped(&part, CropFormat::Png, &Target::At(folder.0.join("b.webp")), Some(&tool)), Ok(folder.0.join("b.webp")));
        for name in ["a 자르기.webp", "b.webp"] {
            assert_eq!(decode::size_of(&std::fs::read(folder.0.join(name)).unwrap()), Some((40, 30)));
        }
        let long = Pixels { width: 4, height: 16_384, data: vec![255; 4 * 16_384 * 4] };
        assert!(CropFormat::Webp.encode(&long, Some(&tool), &Control::default()).unwrap_err().starts_with("WebP로 저장하기에는"));
    }

    #[test]
    fn avif_needs_ffmpeg_as_well() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("crop-avif");
        let original = folder.write("a.png", gfx::png(&numbered(80, 60)).unwrap());
        let before = std::fs::read(&original).unwrap();
        // An odd size, and one half of it can be seen through.
        let mut part = numbered(33, 27);
        part.data.as_chunks_mut::<4>().0.iter_mut().enumerate().filter(|(i, _)| i % 33 > 16).for_each(|(_, pixel)| pixel.copy_from_slice(&[0, 0, 128, 128]));
        let target = Target::Beside(original.clone());
        assert_eq!(save_cropped(&part, CropFormat::Avif, &target, None).err().as_deref(), Some("AVIF로 저장하려면 FFmpeg가 필요합니다"));
        assert_eq!(save_cropped(&part, CropFormat::Png, &Target::At(folder.0.join("b.avif")), None), Ok(folder.0.join("b.avif.png")));
        // One that does not know how. No sentence ends within a line.
        let other = convert::tests::complaining(&folder, "Unknown encoder 'libaom-av1'");
        assert_eq!(save_cropped(&part, CropFormat::Avif, &target, Some(&other)).err().as_deref(), Some("이 FFmpeg에는 AVIF를 만드는 기능(libaom-av1)이 없습니다"));
        assert_eq!(names_in(&folder), ["a.png", "b.avif.png", "tools"]);

        let Some(tool) = crate::ffmpeg::find(None) else { return };
        for name in ["a 자르기.avif", "a 자르기 (2).avif"] {
            assert_eq!(save_cropped(&part, CropFormat::Avif, &target, Some(&tool)), Ok(folder.0.join(name)));
        }
        // The name decides, whatever was chosen, and what is there already stays.
        assert_eq!(save_cropped(&part, CropFormat::Jpg, &Target::At(folder.0.join("c.AVIF")), Some(&tool)), Ok(folder.0.join("c.AVIF")));
        assert_eq!(save_cropped(&part, CropFormat::Avif, &Target::At(folder.0.join("c.avif")), Some(&tool)), Ok(folder.0.join("c (2).avif")));
        for name in ["a 자르기.avif", "a 자르기 (2).avif", "c.AVIF", "c (2).avif"] {
            let seen = convert::tests::seen_by_ffmpeg(&tool, &folder.0.join(name), (33, 27));
            let (whole, half) = (at(&seen, 6, 13), at(&seen, 27, 13));
            assert!(whole.iter().zip([6, 13, 7, 255]).chain(half.iter().zip([0, 0, 255, 128])).all(|(a, b)| a.abs_diff(b) < 10), "{name}: {whole:?} {half:?}");
        }
        assert!(std::fs::read(&original).unwrap() == before && !names_in(&folder).iter().any(|name| name.starts_with("~dz-")));
        let long = Pixels { width: 4, height: 16_385, data: vec![255; 4 * 16_385 * 4] };
        assert!(CropFormat::Avif.encode(&long, Some(&tool), &Control::default()).unwrap_err().starts_with("AVIF로 저장하기에는"));
    }

    /// The names of the formats are the same in both languages. Each has 58 in the bar of the viewer, less the frame around all of them and some
    /// space between two.
    #[test]
    fn all_formats_can_be_read_in_the_bar() {
        let c = gfx::Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let formats = CropFormat::possible(true);
        assert_eq!(formats.iter().map(|format| format.label()).collect::<Vec<_>>(), ["JPG", "PNG", "WebP", "AVIF"]);
        for format in formats {
            let (width, room) = (c.text_width(format.label(), crate::theme::STRONG), 58.0 - 6.0 / formats.len() as f32 - 4.0);
            assert!(width <= room, "{format:?}: {width} of {room}");
        }
        drop(c);
        gfx::shutdown();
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
            assert_eq!(save_cropped(&part, CropFormat::Png, &Target::Beside(original.clone()), None), Ok(folder.0.join(name)));
        }
        let seen = see(&folder.0.join("도봉산.가을 자르기 (3).png"));
        assert_eq!((seen.width, seen.height, seen.data == part.data), (10, 15, true));
        assert_eq!((at(&seen, 0, 0), at(&seen, 9, 14)), ([10, 0, 7, 255], [19, 14, 7, 255]));

        // Somebody points at the picture itself, or at something that no name says anything about.
        assert_eq!(save_cropped(&part, CropFormat::Jpg, &Target::At(original.clone()), None), Ok(folder.0.join("도봉산.가을 (2).png")));
        assert_eq!(save_cropped(&part, CropFormat::Png, &Target::At(folder.0.join("a.JPG")), None), Ok(folder.0.join("a.JPG")));
        assert_eq!(save_cropped(&part, CropFormat::Jpg, &Target::At(folder.0.join("v2.0")), None), Ok(folder.0.join("v2.0.jpg")));
        assert!(std::fs::read(folder.0.join("도봉산.가을 (2).png")).unwrap().starts_with(b"\x89PNG"));
        assert!(["a.JPG", "v2.0.jpg"].iter().all(|name| std::fs::read(folder.0.join(name)).unwrap().starts_with(b"\xFF\xD8\xFF")));

        assert_eq!((std::fs::read(&original).unwrap(), original.metadata().unwrap().modified().unwrap()), (before, date));
        // Nothing half done is left behind, also where nothing can be written.
        assert!(save_cropped(&part, CropFormat::Png, &Target::Beside(folder.0.join("gone/a.png")), None).is_err());
        assert!(names_in(&folder).len() == 7 && !names_in(&folder).iter().any(|name| name.starts_with("~dz-")), "{:?}", names_in(&folder));
    }

    #[test]
    fn what_was_cancelled_leaves_nothing_behind() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("crop-cancel");
        let stop = Control::default();
        stop.cancel();
        let target = Target::Beside(folder.0.join("a.png"));
        assert!(super::save_cropped(&numbered(9, 9), CropFormat::Png, &target, None, &stop).is_err() && names_in(&folder).is_empty());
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
        let seen = see(&save_cropped(&part, CropFormat::Jpg, &target, None).unwrap());
        for (y, wanted) in [(8, [0, 0, 255, 255]), (24, [255; 4]), (40, [255, 127, 127, 255])] {
            assert!(at(&seen, 8, y).iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 8), "{:?} instead of {wanted:?}", at(&seen, 8, y));
        }
        // In a PNG file it is still transparent.
        assert_eq!(at(&see(&save_cropped(&part, CropFormat::Png, &target, None).unwrap()), 8, 24), [0; 4]);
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
        assert!(CropFormat::Jpg.encode(&long, None, &Control::default()).unwrap_err().starts_with("JPG로 저장하기에는") && CropFormat::Png.encode(&long, None, &Control::default()).is_ok());
        assert!(crate::decode::tests::with_parts(0, || crop_pixels(&numbered(9, 9), 0, WHOLE)).is_none());
    }

    #[test]
    fn photos_stay_photos() {
        for (name, format) in [("a.jpg", CropFormat::Jpg), ("b.JPEG", CropFormat::Jpg), ("c.png", CropFormat::Png), ("d.webp", CropFormat::Png), ("d.avif", CropFormat::Png), ("e", CropFormat::Png)] {
            assert_eq!(CropFormat::usual_for(name), format, "{name}");
        }
        assert_eq!((cropped_name("a.b.webp", CropFormat::Png), cropped_name("a", CropFormat::Jpg)), ("a.b 자르기.png".into(), "a 자르기.jpg".into()));
    }
}
