//! Turning image files into pixels with the Windows Imaging Component.

use std::alloc::{alloc_zeroed, Layout};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use dz_engine::streams::lock;
use dz_engine::util;
use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::chan::{sync_channel, Receiver, Sender};
use crate::gfx::{self, wic, Pixels, Rect};
use crate::loader::Detail;
use crate::sorting;
use crate::task::try_spawn;

/// Pictures with more pixels are scaled down. Four times that is what the pixels need in memory.
const LARGEST: u64 = 256 << 20;

/// How many bytes the pixels of a single picture may take up if this much memory is free.
fn most_bytes(free: u64) -> u64 {
    // They are there twice on their way to the graphics card, and the decoder needs some memory as well. With four gigabytes
    // there is no need to save any more, and the least of it is still enough for every screen.
    (free.saturating_sub(1 << 30) / 3).clamp(128 << 20, LARGEST * 4)
}

/// Memory for pixels. Several threads ask for it at the same time, and they must not all count on the same part.
struct Room {
    free: fn() -> u64,
    /// What somebody is about to fill with pixels. Until then, Windows still says that it is free.
    promised: Mutex<u64>,
}

/// Keeps some of the memory for one picture until its pixels are there.
pub struct Promise<'a> {
    room: &'a Room,
    bytes: u64,
}

impl Room {
    const fn new(free: fn() -> u64) -> Room {
        Room { free, promised: Mutex::new(0) }
    }

    /// As much of that as there is room for.
    fn promise(&self, wanted: u64) -> Promise<'_> {
        let mut promised = lock(&self.promised);
        let bytes = wanted.min(most_bytes((self.free)().saturating_sub(*promised)));
        *promised += bytes;
        Promise { room: self, bytes }
    }
}

impl Drop for Promise<'_> {
    fn drop(&mut self) {
        *lock(&self.room.promised) -= self.bytes;
    }
}

static MEMORY: Room = Room::new(free_memory);
/// Whatever is really there. See [`decode_exactly`].
static ANY: Room = Room::new(|| u64::MAX);

#[cfg(not(test))]
fn free_memory() -> u64 {
    util::memory().1
}

#[cfg(not(test))]
fn is_used_up() -> bool {
    false
}

/// Tests can say how much there is, and when it is used up.
#[cfg(test)]
use tests::{free_memory, is_used_up};

pub struct Decoded {
    /// Size of the original, turned upright.
    pub width: u32,
    pub height: u32,
    /// Animations have several, each with the seconds it is shown.
    pub frames: Vec<(Pixels, f32)>,
    /// The part inside of the margins, from 0 to 1. `None` for blank pages and where nobody asks for it.
    pub content: Option<Rect>,
    /// Black on nothing at all, like letters. Only books ask for that.
    pub is_ink: bool,
    /// Smaller than it was asked for, because there was not enough memory at that moment.
    pub is_short: bool,
    /// It consists of lines and areas, so it is just as sharp with any number of pixels, also with more than its size says.
    pub is_drawing: bool,
    /// All of its frames together are too large, so there is only the first one. The others come one after the other while it is shown.
    pub reel: Option<Reel>,
}

/// Lets a background thread decode pictures. It must have no other use for COM.
pub struct ImagingThread(bool);

impl ImagingThread {
    pub fn new() -> ImagingThread {
        ImagingThread(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ImagingThread {
    fn drop(&mut self) {
        // The thread's own objects have to go first.
        gfx::shutdown();
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// With little memory left, large pictures become smaller than that.
pub fn decode(data: &[u8], detail: Detail) -> Result<Decoded> {
    decode_mode(data, detail, true, &MEMORY)
}

/// As many pixels as asked for, up to [`LARGEST`], for somebody who takes them somewhere else, where nobody would know that there
/// should have been more of them. If there is not enough memory, that is an error.
pub fn decode_exactly(data: &[u8], detail: Detail) -> Result<Decoded> {
    decode_mode(data, detail, true, &ANY)
}

/// How many pages a TIFF file has, or `None` if Windows does not take it for one. Nothing is decoded for that.
pub fn tiff_pages(data: &[u8]) -> Option<u32> {
    unsafe {
        let wic = wic().ok()?;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(data).ok()?;
        let decoder = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        let is_tiff = decoder.GetContainerFormat().is_ok_and(|format| format == GUID_ContainerFormatTiff);
        decoder.GetFrameCount().ok().filter(|_| is_tiff)
    }
}

/// Only the first picture of an animation, in no more detail than asked for. For those that nobody is looking at yet: all
/// of the others together may need hundreds of megabytes. Everything else is the same as with [`decode`].
pub fn decode_still(data: &[u8], detail: Detail) -> Result<Decoded> {
    decode_mode(data, detail, false, &MEMORY)
}

/// Memory for pixels that somebody else is about to make, or as much of it as there is. That says `true` if it is all.
pub fn reserve(wanted: u64) -> (Promise<'static>, u64, bool) {
    let promise = MEMORY.promise(wanted);
    let bytes = promise.bytes;
    (promise, bytes, bytes == wanted)
}

/// How much smaller a picture has to become for this. No picture gets larger than it is.
pub fn scale_for(detail: Detail, width: u32, height: u32) -> f64 {
    let most = (LARGEST as f64 / (width as f64 * height as f64).max(1.0)).sqrt().min(1.0);
    let factor = match detail {
        Detail::Full => most,
        Detail::Thumb(side) => side as f64 / width.min(height).max(1) as f64,
        Detail::Fit(w, h) => (w as f64 / width.max(1) as f64).min(h as f64 / height.max(1) as f64),
        Detail::Width(w) => w as f64 / width.max(1) as f64,
    };
    factor.min(most)
}

#[allow(non_upper_case_globals)]
fn decode_mode(data: &[u8], detail: Detail, animate: bool, room: &Room) -> Result<Decoded> {
    unsafe {
        let wic = wic()?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromMemory(data)?;
        let decoder = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let moves = !matches!(detail, Detail::Thumb(_)) && decoder.GetFrameCount()? > 1;
        let format = decoder.GetContainerFormat()?;
        let animation = match format {
            GUID_ContainerFormatGif | GUID_ContainerFormatWebp if moves && animate => animation(&wic, &decoder, data, most_frames(util::memory().1)),
            _ => None,
        };
        // Animations have no margins, so a picture that stands in for one must not have any either.
        let stands_in = !animate && moves && matches!(format, GUID_ContainerFormatGif | GUID_ContainerFormatWebp);
        if let Some(animation) = animation {
            return Ok(animation);
        }
        let frame = largest_frame(&decoder)?;
        let turn = orientation(&frame);
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        let (width, height) = if is_sideways(turn) { (height, width) } else { (width, height) };
        let (factor, bytes) = (scale_for(detail, width, height), width as f64 * height as f64 * 4.0);
        let wanted = (bytes * factor * factor) as u64;
        let promise = room.promise(wanted);
        let is_short = promise.bytes < wanted;
        let factor = if is_short { (promise.bytes as f64 / bytes).sqrt() } else { factor };
        let mut pixels = scaled(&wic, &frame, factor, turn)?;
        drop(promise);
        let mut content = None;
        match detail {
            Detail::Thumb(side) => pixels = shortened(pixels, side),
            // The margins are only looked up in the version that fits into the window.
            Detail::Fit(..) if !stands_in => content = without_margins(&pixels),
            Detail::Fit(..) | Detail::Width(_) | Detail::Full => {}
        }
        Ok(Decoded { width, height, frames: vec![(pixels, 0.0)], content, is_ink: false, is_short, is_drawing: false, reel: None })
    }
}

/// The same for something that was drawn in exactly this detail, instead of being read from a file. `size` is that of the
/// original.
pub fn drawn(pixels: Pixels, size: (u32, u32), detail: Detail) -> Decoded {
    let (pixels, content) = match detail {
        Detail::Thumb(side) => (shortened(pixels, side), None),
        Detail::Fit(..) => {
            let content = without_margins(&pixels);
            (pixels, content)
        }
        Detail::Width(_) | Detail::Full => (pixels, None),
    };
    Decoded { width: size.0, height: size.1, frames: vec![(pixels, 0.0)], content, is_ink: false, is_short: false, is_drawing: false, reel: None }
}

/// The same picture after some quarter turns to the right.
pub fn turned(pixels: Pixels, quarters: u8) -> Result<Pixels> {
    turned_and_mirrored(pixels, quarters, false)
}

/// The same, with left and right changed after it was turned if somebody wants that.
pub fn turned_and_mirrored(pixels: Pixels, quarters: u8, is_mirrored: bool) -> Result<Pixels> {
    let turn = if is_mirrored { [2, 5, 4, 7] } else { [UPRIGHT, 6, 3, 8] }[quarters as usize % 4];
    if turn == UPRIGHT {
        return Ok(pixels);
    }
    let (width, height) = (pixels.width, pixels.height);
    let mut data = zeroed(pixels.data.len()).ok_or(E_OUTOFMEMORY)?;
    put_upright(&pixels.data, 0, (width as usize, height as usize), turn, &mut data);
    let (width, height) = if is_sideways(turn) { (height, width) } else { (width, height) };
    Ok(Pixels { width, height, data })
}

/// The same picture with fewer pixels, or with more of them. Every new one is made of all that it stands for, so that thin lines do not get
/// lost.
pub fn resize_pixels(pixels: &Pixels, width: u32, height: u32) -> Result<Pixels> {
    let row = pixels.width.checked_mul(4).filter(|row| *row > 0 && pixels.data.len() == *row as usize * pixels.height as usize).ok_or(E_FAIL)?;
    unsafe {
        let wic = wic()?;
        let source = wic.CreateBitmapFromMemory(pixels.width, pixels.height, &GUID_WICPixelFormat32bppPBGRA, row, &pixels.data)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&source, width.max(1), height.max(1), WICBitmapInterpolationModeFant)?;
        copy(&scaler.cast()?, UPRIGHT)
    }
}
/// Icons hold the same picture in several sizes; other files start with their main picture.
unsafe fn largest_frame(decoder: &IWICBitmapDecoder) -> Result<IWICBitmapFrameDecode> {
    let first = decoder.GetFrame(0)?;
    if decoder.GetContainerFormat()? != GUID_ContainerFormatIco {
        return Ok(first);
    }
    let area = |frame: &IWICBitmapFrameDecode| {
        let (mut w, mut h) = (0, 0);
        let _ = frame.GetSize(&mut w, &mut h);
        w as u64 * h as u64
    };
    let frames = (0..decoder.GetFrameCount()?).filter_map(|i| decoder.GetFrame(i).ok());
    Ok(frames.max_by_key(area).unwrap_or(first))
}

/// Scales, converts the colors to sRGB and turns the picture upright.
unsafe fn scaled(wic: &IWICImagingFactory, frame: &IWICBitmapFrameDecode, factor: f64, turn: u32) -> Result<Pixels> {
    let mut source: IWICBitmapSource = frame.cast()?;
    if factor < 1.0 {
        let (mut width, mut height) = (0, 0);
        source.GetSize(&mut width, &mut height)?;
        let size = |v: u32| ((v as f64 * factor).round() as u32).max(1);
        // The JPEG decoder does most of the scaling itself, which is much faster than decoding everything.
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&source, size(width), size(height), WICBitmapInterpolationModeFant)?;
        source = scaler.cast()?;
    }
    if let Ok(Some(converted)) = to_srgb(wic, frame, &source) {
        source = converted;
    }
    let converter = wic.CreateFormatConverter()?;
    converter.Initialize(&source, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
    copy(&converter.cast()?, turn)
}

/// Large pictures are friendlier to the memory in strips. This is how many rows one of them has. Turning goes by blocks,
/// so there are only whole ones then.
fn strip_rows(row: u32, height: u32, turn: u32) -> u32 {
    let rows = ((4 << 20) / row).max(1);
    let rows = if turn == UPRIGHT { rows } else { rows.next_multiple_of(BLOCK as u32) };
    rows.min(height)
}

/// Reads all pixels and turns them upright.
unsafe fn copy(source: &IWICBitmapSource, turn: u32) -> Result<Pixels> {
    let (mut width, mut height) = (0, 0);
    source.GetSize(&mut width, &mut height)?;
    // Everything that is scaled stays below that. What remains are animations with nonsense in them.
    if width as u64 * height as u64 > LARGEST * 2 {
        return Err(E_OUTOFMEMORY.into());
    }
    let row = width.checked_mul(4).filter(|row| *row > 0 && height > 0).ok_or(E_FAIL)?;
    let mut data = zeroed(row as usize * height as usize).ok_or(E_OUTOFMEMORY)?;
    let rows = strip_rows(row, height, turn);
    let read = |top: u32, strip: &mut [u8]| {
        let area = WICRect { X: 0, Y: top as i32, Width: width as i32, Height: (strip.len() / row as usize) as i32 };
        source.CopyPixels(&area, row, strip)
    };
    if turn == UPRIGHT {
        for (i, strip) in data.chunks_mut(rows as usize * row as usize).enumerate() {
            read(i as u32 * rows, strip)?;
        }
        return Ok(Pixels { width, height, data });
    }
    // The rotator of Windows would need all of the picture twice.
    let mut strip = zeroed(row as usize * rows as usize).ok_or(E_OUTOFMEMORY)?;
    for top in (0..height).step_by(rows as usize) {
        let strip = &mut strip[..row as usize * rows.min(height - top) as usize];
        read(top, strip)?;
        put_upright(strip, top as usize, (width as usize, height as usize), turn, &mut data);
    }
    let (width, height) = if is_sideways(turn) { (height, width) } else { (width, height) };
    Ok(Pixels { width, height, data })
}

/// The lowest bits of the pixels, one column after the other. Nobody can see them, so some programs hide something there.
pub struct LowestBits<'a> {
    frame: IWICBitmapFrameDecode,
    size: (usize, usize),
    /// Only the transparency counts if there is any, and all three colors otherwise.
    pub is_transparent: bool,
    _data: PhantomData<&'a [u8]>,
}

impl LowestBits<'_> {
    #[allow(non_upper_case_globals)]
    pub fn of(data: &[u8]) -> Result<LowestBits<'_>> {
        unsafe {
            let wic = wic()?;
            let stream = wic.CreateStream()?;
            stream.InitializeFromMemory(data)?;
            let frame = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?.GetFrame(0)?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height)?;
            let is_transparent = match frame.GetPixelFormat()? {
                GUID_WICPixelFormat32bppBGRA => true,
                GUID_WICPixelFormat24bppBGR => false,
                // Whatever has to be converted first may not be the same any more.
                _ => return Err(E_FAIL.into()),
            };
            Ok(LowestBits { frame, size: (width as usize, height as usize), is_transparent, _data: PhantomData })
        }
    }

    /// So many bytes of them. `None` if there are not that many.
    pub fn read(&self, count: usize) -> Option<Vec<u8>> {
        let ((width, height), (bytes, each)) = (self.size, if self.is_transparent { (4, 1) } else { (3, 3) });
        let pixels = count.checked_mul(8)?.div_ceil(each);
        let (columns, rows) = (pixels.div_ceil(height.max(1)), pixels.min(height));
        if columns > width {
            return None;
        }
        let row = columns * bytes;
        let mut data = zeroed(row * rows)?;
        let area = WICRect { X: 0, Y: 0, Width: columns as i32, Height: rows as i32 };
        unsafe { self.frame.CopyPixels(&area, row as u32, &mut data) }.ok()?;
        let bit = |at: usize| {
            let (pixel, color) = (at / each, at % each);
            // Red is the first one, but lies behind the others.
            let place = if self.is_transparent { 3 } else { 2 - color };
            data[pixel % height * row + pixel / height * bytes + place] & 1
        };
        Some((0..count).map(|at| (0..8).fold(0, |byte, i| byte << 1 | bit(at * 8 + i))).collect())
    }
}

/// Like `vec![0; size]`, which would end the program if there is not enough memory.
pub fn zeroed(size: usize) -> Option<Vec<u8>> {
    let layout = Layout::array::<u8>(size).ok().filter(|_| size > 0 && !is_used_up())?;
    unsafe {
        let start = alloc_zeroed(layout);
        (!start.is_null()).then(|| Vec::from_raw_parts(start, size, size))
    }
}

/// Photos from phones and cameras often use a wider color space. `None` if nothing needs to be done.
#[allow(non_upper_case_globals)]
unsafe fn to_srgb(wic: &IWICImagingFactory, frame: &IWICBitmapFrameDecode, source: &IWICBitmapSource) -> Result<Option<IWICBitmapSource>> {
    let mut count = 0;
    frame.GetColorContexts(&mut [], &mut count)?;
    if count == 0 {
        return Ok(None);
    }
    let mut contexts: Vec<Option<IWICColorContext>> = (0..count).map(|_| wic.CreateColorContext().ok()).collect();
    frame.GetColorContexts(&mut contexts, &mut count)?;
    let mut chosen = None;
    for context in contexts.into_iter().flatten() {
        match context.GetType()? {
            WICColorContextProfile => {
                let mut size = 0;
                let _ = context.GetProfileBytes(&mut [], &mut size);
                let mut profile = vec![0u8; size as usize];
                context.GetProfileBytes(&mut profile, &mut size)?;
                if describes_srgb(&profile) {
                    return Ok(None);
                }
                chosen = Some(context);
                break;
            }
            // 2 is Adobe RGB, everything else means sRGB or "look elsewhere".
            WICColorContextExifColorSpace if context.GetExifColorSpace()? == 2 => chosen = Some(context),
            _ => {}
        }
    }
    let Some(context) = chosen else { return Ok(None) };
    let srgb = wic.CreateColorContext()?;
    srgb.InitializeFromExifColorSpace(1)?;
    let transform = wic.CreateColorTransformer()?;
    transform.Initialize(source, &context, &srgb, &GUID_WICPixelFormat32bppBGRA)?;
    Ok(Some(transform.cast()?))
}

/// The profile's description contains its name in ASCII or UTF-16.
fn describes_srgb(profile: &[u8]) -> bool {
    let wide: Vec<u8> = b"sRGB".iter().flat_map(|c| [0, *c]).collect();
    let has = |needle: &[u8]| profile.windows(needle.len()).take(4096).any(|w| w == needle);
    has(b"sRGB") || has(&wide)
}

// ---- orientation ----

/// The numbers for this are those of the Exif standard, from 1 to 8.
const UPRIGHT: u32 = 1;

/// Pictures are turned in small blocks, because every step to another row is a long way in the memory.
const BLOCK: usize = 32;

/// Photos from phones are stored sideways with a note on how to turn them.
unsafe fn orientation(frame: &IWICBitmapFrameDecode) -> u32 {
    let note = frame.GetMetadataQueryReader().ok().and_then(|r| number(&r, w!("System.Photo.Orientation")));
    note.filter(|n| (1..=8).contains(n)).unwrap_or(UPRIGHT)
}

fn is_sideways(turn: u32) -> bool {
    turn >= 5
}

/// Copies some rows of a stored picture to where they belong in the upright one. `top` is the number of the first row,
/// `w` and `h` are the size of the whole picture as it is stored.
fn put_upright(rows: &[u8], top: usize, (w, h): (usize, usize), turn: u32, target: &mut [u8]) {
    let (right, bottom) = (w as isize - 1, h as isize - 1);
    let place = |x: isize, y: isize| {
        let (x, y) = match turn {
            2 => (right - x, y),
            3 => (right - x, bottom - y),
            4 => (x, bottom - y),
            5 => (y, x),
            6 => (bottom - y, x),
            7 => (bottom - y, right - x),
            8 => (y, right - x),
            _ => (x, y),
        };
        y * if is_sideways(turn) { h as isize } else { w as isize } + x
    };
    let (aside, down) = (place(1, 0) - place(0, 0), place(0, 1) - place(0, 0));
    let target = target.as_chunks_mut::<4>().0;
    for (n, block) in rows.as_chunks::<4>().0.chunks(BLOCK * w).enumerate() {
        for x in (0..w).step_by(BLOCK) {
            let mut start = place(x as isize, (top + n * BLOCK) as isize);
            for row in block.chunks(w) {
                let mut at = start;
                for pixel in &row[x..(x + BLOCK).min(w)] {
                    target[at as usize] = *pixel;
                    at += aside;
                }
                start += down;
            }
        }
    }
}

unsafe fn number(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u32> {
    let mut value = Default::default();
    reader.GetMetadataByName(name, &mut value).ok()?;
    u32::try_from(&value).ok()
}

/// The size that a picture gives at its beginning, turned upright, without decoding any of it. Only the kinds that books
/// are made with.
pub fn size_of(data: &[u8]) -> Option<(u32, u32)> {
    stored_size(data).map(|((width, height), turn)| if is_sideways(turn) { (height, width) } else { (width, height) })
}

/// The same as it is stored, and how it has to be turned.
pub fn stored_size(data: &[u8]) -> Option<((u32, u32), u32)> {
    let mut turn = None;
    let bytes = |at: usize, count: usize| data.get(at..at + count);
    // Numbers with the smallest or the largest byte first.
    let small = |at: usize, count: usize| Some(bytes(at, count)?.iter().rev().fold(0u32, |n, b| n << 8 | *b as u32));
    let large = |at: usize, count: usize| Some(bytes(at, count)?.iter().fold(0u32, |n, b| n << 8 | *b as u32));
    let (width, height) = match data {
        [0x89, b'P', b'N', b'G', ..] => (large(16, 4)?, large(20, 4)?),
        [b'G', b'I', b'F', b'8', ..] => (small(6, 2)?, small(8, 2)?),
        [b'B', b'M', ..] => (small(18, 4)?, (small(22, 4)? as i32).unsigned_abs()),
        [b'R', b'I', b'F', b'F', ..] => match bytes(12, 4)? {
            b"VP8X" => (small(24, 3)? + 1, small(27, 3)? + 1),
            b"VP8 " => (small(26, 2)? & 0x3FFF, small(28, 2)? & 0x3FFF),
            b"VP8L" => {
                let both = small(21, 4)?;
                ((both & 0x3FFF) + 1, (both >> 14 & 0x3FFF) + 1)
            }
            _ => return None,
        },
        [0xFF, 0xD8, ..] => {
            let mut at = 2;
            loop {
                match large(at, 2)? {
                    // Any number of these may stand between two parts.
                    0xFFFF => at += 1,
                    // Nothing belongs to these, not even a length.
                    0xFF01 | 0xFFD0..=0xFFD9 => at += 2,
                    0xFFC4 | 0xFFC8 | 0xFFCC => at += 2 + large(at + 2, 2)? as usize,
                    0xFFC0..=0xFFCF => break (large(at + 7, 2)?, large(at + 5, 2)?),
                    marker @ 0xFF02..=0xFFFE => {
                        let length = large(at + 2, 2)? as usize;
                        if marker == 0xFFE1 && turn.is_none() {
                            turn = bytes(at + 4, length.saturating_sub(2)).and_then(exif_turn);
                        }
                        at += 2 + length;
                    }
                    _ => return None,
                }
            }
        }
        _ => return None,
    };
    Some(((width, height), turn.unwrap_or(UPRIGHT))).filter(|((w, h), _)| *w > 0 && *h > 0)
}

/// The note on how to turn a photo, from the part of a JPEG that cameras write for that.
fn exif_turn(part: &[u8]) -> Option<u32> {
    let notes = part.strip_prefix(b"Exif\0\0")?;
    let starts_small = match notes.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let number = |at: usize, count: usize| {
        let bytes = notes.get(at..at + count)?.iter();
        let add = |n: usize, b: &u8| n << 8 | *b as usize;
        Some(if starts_small { bytes.rev().fold(0, add) } else { bytes.fold(0, add) })
    };
    let list = number(4, 4)?;
    let note = (0..number(list, 2)?).map(|n| list + 2 + n * 12).find(|at| number(*at, 2) == Some(0x0112))?;
    // It has to be a single number with two bytes.
    let turn = number(note + 8, 2).filter(|_| number(note + 2, 2) == Some(3))? as u32;
    (1..=8).contains(&turn).then_some(turn)
}

/// Thumbnails of panoramas and comic strips only keep a part.
fn shortened(pixels: Pixels, side: u32) -> Pixels {
    let longest = side.min(pixels.width).min(pixels.height).max(1) * 2;
    if pixels.width.max(pixels.height) <= longest + 2 {
        return pixels;
    }
    let (w, h) = (pixels.width.min(longest), pixels.height.min(longest));
    // Comic strips say more with their beginning.
    pixels.crop((pixels.width - w) / 2, (pixels.height - h) / 8, w, h)
}

// ---- margins ----

/// Finds the blank margins of a scanned page, whatever the color of its paper is. Returns the rest, or `None` if
/// the page is blank altogether.
fn without_margins(pixels: &Pixels) -> Option<Rect> {
    /// More than this is not a margin but part of the composition.
    const LARGEST: f32 = 0.14;
    const WHOLE: Rect = Rect::new(0.0, 0.0, 1.0, 1.0);
    let (w, h) = (pixels.width as usize, pixels.height as usize);
    if w < 100 || h < 100 {
        return Some(WHOLE);
    }
    let light = |x: usize, y: usize| {
        let p = &pixels.data[(y * w + x) * 4..][..3];
        (p[0] as i32 * 29 + p[1] as i32 * 150 + p[2] as i32 * 77) >> 8
    };
    // A few hundred points say enough about a line.
    let points = |from: usize, to: usize| (from..to).step_by(((to - from) / 500).max(1));
    // `line` returns the brightness along the n-th line from the edge.
    let margin = |lines: usize, line: &dyn Fn(usize) -> Vec<i32>| -> f32 {
        let mut sample = line(lines / 80);
        sorting::sort_by_key(&mut sample, |light| *light);
        let paper = sample[sample.len() / 2];
        // How much of a line is printed on.
        let ink = |n: usize| {
            let line = line(n);
            line.iter().filter(|l| (**l - paper).abs() > 26).count() as f32 / line.len() as f32
        };
        // Dust and compression leave a few traces.
        const BLANK: f32 = 0.005;
        let limit = (lines as f32 * LARGEST) as usize;
        // Scanners like to leave a dark edge.
        let Some(mut at) = (0..=lines / 120).find(|n| ink(*n) <= BLANK) else { return 0.0 };
        loop {
            let Some(printed) = (at..limit).find(|n| ink(*n) > BLANK) else { return LARGEST };
            // A small mark with nothing around it is only the page number. Thin strokes in it look blank.
            let is_clear = |from: usize| (from..from + lines / 80).all(|n| ink(n) <= BLANK);
            let thickness = (1..=lines / 22).find(|n| is_clear(printed + n));
            match thickness.filter(|t| (printed..printed + t).all(|n| ink(n) < 0.08)) {
                Some(thickness) => at = printed + thickness,
                None => return printed as f32 / lines as f32,
            }
        }
    };
    let row = |y: usize| points(0, w).map(|x| light(x, y)).collect::<Vec<_>>();
    let top = margin(h, &|n| row(n));
    let bottom = margin(h, &|n| row(h - 1 - n));
    // Page numbers in the corners do not matter for the sides.
    let (y0, y1) = ((top * h as f32) as usize, h - (bottom * h as f32) as usize);
    let column = |x: usize| points(y0, y1).map(|y| light(x, y)).collect::<Vec<_>>();
    let left = margin(w, &|n| column(n));
    let right = margin(w, &|n| column(w - 1 - n));
    if [top, bottom, left, right].iter().all(|m| *m > LARGEST - 0.01) {
        return None;
    }
    // Some air makes it look like a page still.
    let [top, bottom, left, right] = [top, bottom, left, right].map(|m| (m - 0.008).max(0.0));
    Some(Rect::new(left, top, 1.0 - left - right, 1.0 - top - bottom))
}

// ---- animations ----

/// How many bytes all frames together may take up if this much memory is free. Otherwise there is only a still picture.
fn most_frames(free: u64) -> usize {
    // The rest of the computer needs some as well, and there may be several animations at once.
    (free.saturating_sub(1 << 30) / 4).clamp(64 << 20, 768 << 20) as usize
}

fn is_too_large(width: u32, height: u32, count: u32, most: usize) -> bool {
    // These numbers come out of the file and may be anything.
    width as u128 * height as u128 * count as u128 * 4 > most as u128
}

/// Counts what the frames take up, because each of them may be larger than the first one.
fn add_frame(used: &mut usize, frame: usize, most: usize) -> Result<()> {
    *used = used.saturating_add(frame);
    if *used > most { Err(E_OUTOFMEMORY.into()) } else { Ok(()) }
}

/// A copy, if there is enough memory for it.
fn copied(data: &[u8]) -> Result<Vec<u8>> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(data.len()).map_err(|_| E_OUTOFMEMORY)?;
    copy.extend_from_slice(data);
    Ok(copy)
}

/// The frames of an animation, one after the other and each of them complete.
struct Frames<'a> {
    wic: &'a IWICImagingFactory,
    decoder: &'a IWICBitmapDecoder,
    is_gif: bool,
    width: u32,
    height: u32,
    count: u32,
    next: u32,
    /// What can be seen of a GIF so far, because each frame only says what is different. Windows does that itself for the others.
    screen: Vec<u8>,
}

impl<'a> Frames<'a> {
    unsafe fn of(wic: &'a IWICImagingFactory, decoder: &'a IWICBitmapDecoder) -> Result<Frames<'a>> {
        let is_gif = decoder.GetContainerFormat()? == GUID_ContainerFormatGif;
        let (mut width, mut height) = (0, 0);
        decoder.GetFrame(0)?.GetSize(&mut width, &mut height)?;
        if is_gif {
            let whole = decoder.GetMetadataQueryReader()?;
            width = number(&whole, w!("/logscrdesc/Width")).filter(|w| *w > 0).unwrap_or(width);
            height = number(&whole, w!("/logscrdesc/Height")).filter(|h| *h > 0).unwrap_or(height);
        }
        Ok(Frames { wic, decoder, is_gif, width, height, count: decoder.GetFrameCount()?, next: 0, screen: Vec::new() })
    }

    /// The next one and the seconds it is shown, which takes up no more than `room`. `None` after the last one.
    unsafe fn next(&mut self, room: usize) -> Result<Option<(Pixels, f32)>> {
        if self.next >= self.count {
            return Ok(None);
        }
        let frame = self.decoder.GetFrame(self.next)?;
        self.next += 1;
        if self.is_gif { self.next_of_gif(&frame, room) } else { self.next_of_webp(&frame, room) }.map(Some)
    }

    unsafe fn next_of_webp(&self, frame: &IWICBitmapFrameDecode, room: usize) -> Result<(Pixels, f32)> {
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        // Before there are any pixels.
        add_frame(&mut 0, (width as usize).saturating_mul(height as usize).saturating_mul(4), room)?;
        let delay = frame.GetMetadataQueryReader().ok().and_then(|r| number(&r, w!("/ANMF/FrameDuration"))).unwrap_or(0);
        // Like browsers do it.
        let seconds = if delay <= 10 { 0.1 } else { delay as f32 / 1000.0 };
        Ok((scaled(self.wic, frame, 1.0, UPRIGHT)?, seconds))
    }

    /// A frame may say that it is far larger than the picture. All of it is unpacked before what lies outside is cut off.
    unsafe fn next_of_gif(&mut self, frame: &IWICBitmapFrameDecode, room: usize) -> Result<(Pixels, f32)> {
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        add_frame(&mut 0, (width as usize).saturating_mul(height as usize).saturating_mul(4), room)?;
        let (width, height) = (self.width, self.height);
        let row = width as usize * 4;
        if self.screen.is_empty() {
            self.screen = zeroed(row * height as usize).ok_or(E_OUTOFMEMORY)?;
        }
        let about = frame.GetMetadataQueryReader()?;
        let get = |name| number(&about, name).unwrap_or(0);
        let (left, top) = (get(w!("/imgdesc/Left")) as usize, get(w!("/imgdesc/Top")) as usize);
        let converter = self.wic.CreateFormatConverter()?;
        converter.Initialize(frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let part = copy(&converter.cast()?, UPRIGHT)?;

        let screen = &mut self.screen;
        let disposal = get(w!("/grctlext/Disposal"));
        let before = if disposal == 3 { Some(copied(screen)?) } else { None };
        let columns = (part.width as usize).min((width as usize).saturating_sub(left));
        let rows = (part.height as usize).min((height as usize).saturating_sub(top));
        // A frame may say that it lies outside of the picture.
        let rows = if columns > 0 { rows } else { 0 };
        for y in 0..rows {
            let target = &mut screen[(top + y) * row + left * 4..][..columns * 4];
            let source = &part.data[y * part.width as usize * 4..][..columns * 4];
            for (t, s) in target.as_chunks_mut::<4>().0.iter_mut().zip(source.as_chunks::<4>().0) {
                // GIF pixels are either opaque or fully transparent.
                if s[3] != 0 {
                    *t = *s;
                }
            }
        }
        // Browsers treat very short delays as "not set".
        let delay = get(w!("/grctlext/Delay"));
        let seconds = if delay <= 1 { 0.1 } else { delay as f32 / 100.0 };
        let shown = Pixels { width, height, data: copied(screen)? };
        match (disposal, before) {
            (2, _) => {
                for y in 0..rows {
                    screen[(top + y) * row + left * 4..][..columns * 4].fill(0);
                }
            }
            (3, Some(before)) => *screen = before,
            _ => {}
        }
        Ok((shown, seconds))
    }
}

/// All frames, or only the first one and a [`Reel`] if there is no room for all of them. `None` if it is damaged, or if even a few frames
/// are too large. Then there is only a still picture.
unsafe fn animation(wic: &IWICImagingFactory, decoder: &IWICBitmapDecoder, data: &[u8], most: usize) -> Option<Decoded> {
    let mut all = Frames::of(wic, decoder).ok()?;
    let (width, height, count) = (all.width, all.height, all.count);
    let decoded = |frames, reel| Decoded { width, height, frames, content: None, is_ink: false, is_short: false, is_drawing: false, reel };
    if !is_too_large(width, height, count, most) {
        let (mut frames, mut used) = (Vec::with_capacity(count as usize), 0);
        while let Some((pixels, seconds)) = all.next(most - used).ok()? {
            add_frame(&mut used, pixels.data.len(), most).ok()?;
            frames.push((pixels, seconds));
        }
        return Some(decoded(frames, None));
    }
    // Those that wait, the one that is being made, and what can be seen so far.
    if is_too_large(width, height, AHEAD as u32 + 2, most) {
        return None;
    }
    let first = all.next(most).ok()??;
    Some(decoded(vec![first], Some(Reel(Arc::new(copied(data).ok()?)))))
}

/// So many frames are ready before they are needed.
const AHEAD: usize = 3;

/// The file of an animation that is unpacked while it is shown.
#[derive(Clone)]
pub struct Reel(Arc<Vec<u8>>);

impl Reel {
    /// How large the file is, which stays in memory as long as this does.
    pub fn bytes(&self) -> usize {
        self.0.len()
    }

    /// Whether a thread still unpacks it, or waits until somebody takes what it has unpacked.
    #[cfg(test)]
    pub fn is_playing(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }

    /// Begins with the first frame, and again after the last one. It waits as long as nobody takes them, and ends with the receiver.
    pub fn play(&self) -> Receiver<(Pixels, f32)> {
        let (sender, receiver) = sync_channel(AHEAD);
        let data = self.0.clone();
        // Without a thread it stands still.
        let _ = try_spawn(move || {
            let _imaging = ImagingThread::new();
            while unsafe { play_once(&data, &sender) }.is_some_and(|count| count > 0) {}
        });
        receiver
    }
}

/// How many frames there were until the end, or until one that is damaged. `None` if nobody wants them any more.
unsafe fn play_once(data: &[u8], sender: &Sender<(Pixels, f32)>) -> Option<u32> {
    let open = || {
        let wic = wic()?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromMemory(data)?;
        let decoder = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        Result::Ok((wic, decoder))
    };
    let Ok((wic, decoder)) = open() else { return Some(0) };
    let Ok(mut frames) = Frames::of(&wic, &decoder) else { return Some(0) };
    // Nobody has looked at the others before, and each of them may say that it is larger.
    let room = frames.width as usize * frames.height as usize * 4;
    // What comes out of a GIF is never larger than that, only what is cut off before. There is room for as many as wait, see [`animation`].
    let room = if frames.is_gif { room * (AHEAD + 2) } else { room };
    let mut count = 0;
    while let Ok(Some(frame)) = frames.next(room) {
        sender.send(frame).ok()?;
        count += 1;
    }
    Some(count)
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread::LocalKey;

    thread_local! {
        static FREE: Cell<Option<u64>> = const { Cell::new(None) };
        static PARTS: Cell<Option<u64>> = const { Cell::new(None) };
    }

    pub(super) fn free_memory() -> u64 {
        FREE.get().unwrap_or_else(|| util::memory().1)
    }

    pub(super) fn is_used_up() -> bool {
        let parts = PARTS.get();
        PARTS.set(parts.map(|parts| parts.saturating_sub(1)));
        parts == Some(0)
    }

    /// As if there was only so much memory left, for everything that is decoded on this very thread.
    pub(crate) fn with_free<T>(bytes: u64, work: impl FnOnce() -> T) -> T {
        with(&FREE, bytes, work)
    }

    /// As if nobody got any memory on this very thread after [`zeroed`] has given some this many times.
    pub(crate) fn with_parts<T>(count: u64, work: impl FnOnce() -> T) -> T {
        with(&PARTS, count, work)
    }

    fn with<T>(which: &'static LocalKey<Cell<Option<u64>>>, value: u64, work: impl FnOnce() -> T) -> T {
        /// Also after a panic, because the thread may go on with another test.
        struct Reset(&'static LocalKey<Cell<Option<u64>>>);
        impl Drop for Reset {
            fn drop(&mut self) {
                self.0.set(None);
            }
        }
        let _reset = Reset(which);
        which.set(Some(value));
        work()
    }

    fn setup() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    /// Two frames: the whole 4×2 area in red, then one green pixel at (2, 1) on top of it.
    const GIF: &[u8] = &[
        b'G', b'I', b'F', b'8', b'9', b'a', 4, 0, 2, 0, 0x80, 0, 0, 255, 0, 0, 0, 255, 0, // header with two colors
        0x21, 0xF9, 4, 0x04, 20, 0, 0, 0, // shown for 0.2 s, stays
        0x2C, 0, 0, 0, 0, 4, 0, 2, 0, 0, 2, 3, 0x84, 0x6F, 0x05, 0, // 8 × color 0
        0x21, 0xF9, 4, 0x04, 5, 0, 0, 0, //
        0x2C, 2, 0, 1, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0, // 1 × color 1
        0x3B,
    ];

    #[test]
    fn animations_build_on_earlier_frames() {
        setup();
        let decoded = decode(GIF, Detail::Fit(100, 100)).unwrap();
        assert_eq!((decoded.width, decoded.height, decoded.frames.len()), (4, 2, 2));
        let pixel = |frame: usize, x: usize, y: usize| decoded.frames[frame].0.data[(y * 4 + x) * 4..][..4].to_vec();
        assert_eq!(pixel(0, 2, 1), [0, 0, 255, 255]);
        assert_eq!(pixel(1, 2, 1), [0, 255, 0, 255]);
        assert_eq!(pixel(1, 1, 1), [0, 0, 255, 255]);
        assert_eq!((decoded.frames[0].1, decoded.frames[1].1), (0.2, 0.05));
    }

    /// The same as [`decode`], if there is only so much room for all frames.
    pub(crate) fn decode_animation(data: &[u8], most: usize) -> Option<Decoded> {
        unsafe {
            let wic = wic().unwrap();
            let stream = wic.CreateStream().unwrap();
            stream.InitializeFromMemory(data).unwrap();
            let decoder = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).unwrap();
            animation(&wic, &decoder, data, most)
        }
    }

    /// As many frames as somebody likes, each of which has one more green pixel in an area of 4 × 2.
    pub(crate) fn long_gif(count: u16) -> Vec<u8> {
        let mut file = GIF[..GIF.len() - 1].to_vec();
        for i in 2..count {
            file.extend([0x21, 0xF9, 4, 0x04, 5, 0, 0, 0, 0x2C, (i % 4) as u8, 0, (i / 4 % 2) as u8, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0]);
        }
        file.push(0x3B);
        file
    }

    #[test]
    fn large_animations_come_one_frame_after_the_other() {
        setup();
        const FRAME: usize = 4 * 2 * 4;
        let file = long_gif(9);
        let whole = decode_animation(&file, FRAME * 9).unwrap();
        assert!(whole.frames.len() == 9 && whole.reel.is_none());
        let part = decode_animation(&file, FRAME * 9 - 1).unwrap();
        assert!(part.frames.len() == 1 && (part.width, part.height) == (4, 2) && part.frames[0].0.data == whole.frames[0].0.data);
        // It begins anew behind the last one.
        let coming = part.reel.unwrap().play();
        for (pixels, seconds) in whole.frames.iter().cycle().take(25) {
            let (own, time) = coming.recv().unwrap();
            assert!(own.data == pixels.data && time == *seconds);
        }
        // Not even a few of them.
        assert!(decode_animation(&file, FRAME * 5 - 1).is_none());

        // What is damaged goes on as far as it is good, and never turns in circles without showing anything.
        assert_eq!(Reel(Arc::new(b"GIF89a".to_vec())).play().recv().err().map(|_| ()), Some(()));
    }

    #[test]
    fn frames_that_are_far_too_large_are_not_even_unpacked() {
        setup();
        const FRAME: usize = 4 * 2 * 4;
        // The second frame of several says that it has so many pixels.
        let sized = |width: u16, height: u16| {
            let mut file = long_gif(9);
            let second = GIF.len() - 1 - 15;
            assert_eq!(file[second], 0x2C);
            file[second + 5..second + 7].copy_from_slice(&width.to_le_bytes());
            file[second + 7..second + 9].copy_from_slice(&height.to_le_bytes());
            file
        };
        let large = sized(3000, 2000);
        // With room for it, it is cut off as ever.
        let whole = decode_animation(&large, 3000 * 2000 * 4 + FRAME * 9).unwrap();
        assert!(whole.frames.len() == 9 && whole.frames.iter().all(|(pixels, _)| pixels.data.len() == FRAME));
        assert!(decode_animation(&large, 3000 * 2000 * 4).is_none());
        // While it is shown, only what comes before that can be seen, again and again. A little too large does no harm.
        for (file, count) in [(large, 1), (sized(8, 4), 9)] {
            let coming = decode_animation(&file, FRAME * 8).unwrap().reel.unwrap().play();
            let seen: Vec<_> = (0..count * 2).map(|_| coming.recv().unwrap()).collect();
            assert!(seen[..count].iter().zip(&seen[count..]).all(|(a, b)| a.0.data == b.0.data && a.1 == b.1));
            assert!(seen[..count].iter().zip(&whole.frames).all(|(a, b)| a.1 == b.1) && seen[0].0.data == whole.frames[0].0.data);
        }
    }

    #[test]
    fn a_still_picture_is_the_first_of_an_animation() {
        setup();
        for detail in [Detail::Full, Detail::Fit(100, 100), Detail::Width(100), Detail::Thumb(100)] {
            let still = decode_still(GIF, detail).unwrap();
            assert_eq!((still.width, still.height, still.frames.len(), still.content), (4, 2, 1, None), "{detail:?}");
            // The green pixel only comes with the second one.
            assert_eq!(still.frames[0].0.data, [0, 0, 255, 255].repeat(8));
        }
        // It is as small as wanted, unlike the animation.
        let sizes = [decode_still, decode].map(|decode| decode(GIF, Detail::Fit(2, 2)).unwrap().frames.iter().map(|(p, _)| p.width).collect::<Vec<_>>());
        assert_eq!(sizes, [vec![2], vec![4, 4]]);
        assert!(decode_still(b"not a picture", Detail::Full).is_err());
    }

    #[test]
    fn animations_leave_memory_to_others() {
        const GB: u64 = 1 << 30;
        assert_eq!([0, GB, 2 * GB, 3 * GB, 4 * GB, 64 * GB].map(|free| most_frames(free) >> 20), [64, 64, 256, 512, 768, 768]);
    }

    const GB: u64 = 1 << 30;

    #[test]
    fn large_pictures_leave_memory_to_others() {
        // From four gigabytes on it is what it has always been.
        assert_eq!([0, GB, 2 * GB, 3 * GB, 4 * GB, 64 * GB].map(|free| most_bytes(free) >> 20), [128, 128, 341, 682, 1024, 1024]);
        // Enough for the largest screens there are, and for comic strips.
        assert!(most_bytes(0) >= 7680 * 4320 * 4 && most_bytes(0) >= 800 * 40_000 * 4);

        // Whoever comes later does not count on what the others are about to fill.
        let room = Room::new(|| 5 * GB);
        let first = room.promise(3 * GB);
        let second = room.promise(GB / 2);
        let third = room.promise(GB);
        assert_eq!([&first, &second, &third].map(|p| p.bytes >> 20), [1024, 512, 853]);
        drop((first, second));
        assert_eq!((room.promise(GB).bytes, room.promise(5).bytes), (GB, 5));
        drop(third);
        assert_eq!(*lock(&room.promised), 0);
    }

    #[test]
    fn with_enough_memory_only_the_largest_pictures_become_smaller() {
        for (width, height) in [(400, 200), (6000, 4000), (800, 60_000), (16_384, 16_384), (30_000, 20_000), (65_535, 65_535)] {
            let area = width as f64 * height as f64;
            let full = scale_for(Detail::Full, width, height);
            assert_eq!(full == 1.0, area <= LARGEST as f64);
            assert!((area * full * full).min(LARGEST as f64) >= area.min(LARGEST as f64) * 0.999);
            // Whatever is asked for, there is room for all of it.
            for detail in [Detail::Full, Detail::Fit(1920, 1080), Detail::Width(1600), Detail::Thumb(300)] {
                let scale = scale_for(detail, width, height);
                let wanted = (area * 4.0 * scale * scale) as u64;
                assert!(scale <= full && Room::new(|| 4 * GB).promise(wanted).bytes == wanted, "{detail:?} of {width} x {height}");
            }
        }
    }

    /// Black and white, in a file with a single bit for every pixel.
    pub(crate) fn bitmap(width: u32, height: u32) -> Vec<u8> {
        let row = width.div_ceil(32) * 4;
        let mut file = b"BM\0\0\0\0\0\0\0\0\x3E\0\0\0\x28\0\0\0".to_vec();
        [width, height, 1 | 1 << 16, 0, row * height, 2835, 2835, 2, 2, 0, 0x00FF_FFFF].iter().for_each(|n| file.extend(n.to_le_bytes()));
        file.resize(file.len() + (row * height) as usize, 0xF0);
        file
    }

    #[test]
    fn with_little_memory_large_pictures_become_smaller() {
        let _thread = ImagingThread::new();
        let (large, small) = (bitmap(9000, 4000), bitmap(90, 40));
        let size = |data: &[u8], detail, free| {
            let room = Room::new(free);
            let decoded = decode_mode(data, detail, true, &room).unwrap();
            assert_eq!(*lock(&room.promised), 0);
            assert_eq!((decoded.width, decoded.height), if data.len() == large.len() { (9000, 4000) } else { (90, 40) });
            (decoded.frames[0].0.width, decoded.frames[0].0.height, decoded.is_short)
        };
        // With 144 MB, this one is a little too large for what is left.
        let (width, height, is_short) = size(&large, Detail::Full, || GB);
        assert!(is_short && (width * height * 4).abs_diff(128 << 20) < 100_000 && (width as f32 / height as f32 - 2.25).abs() < 0.001);
        assert_eq!(size(&large, Detail::Full, || 2 * GB), (9000, 4000, false));
        // Nobody notices anything as long as nothing large is needed.
        assert_eq!(size(&large, Detail::Fit(900, 900), || 0), (900, 400, false));
        assert_eq!(size(&small, Detail::Full, || 0), (90, 40, false));
        // Whoever takes it somewhere else gets all of it, or nothing.
        let widths = with_free(0, || (decode(&large, Detail::Full).unwrap().frames[0].0.width, decode_exactly(&large, Detail::Full).unwrap().frames[0].0.width));
        assert!(widths.0 < 9000 && widths.1 == 9000, "{widths:?}");
    }

    /// Windows makes something of most broken files. This one says how large it is, and then there are no pixels.
    #[test]
    fn what_fails_does_not_keep_its_memory() {
        let _thread = ImagingThread::new();
        let mut tiff = b"II*\0\x08\0\0\0\x09\0".to_vec();
        // Width, height, bits, no compression, black is zero, where the pixels are, one color, rows, bytes.
        for (tag, value) in [(256u16, 300u32), (257, 200), (258, 8), (259, 1), (262, 1), (273, 122), (277, 1), (278, 200), (279, 60_000)] {
            tiff.extend([&tag.to_le_bytes()[..], &[4, 0, 1, 0, 0, 0], &value.to_le_bytes()].concat());
        }
        tiff.extend([0; 4]);
        let whole = [&tiff[..], &[90; 60_000]].concat();
        static ASKED: AtomicU32 = AtomicU32::new(0);
        let room = Room::new(|| {
            ASKED.fetch_add(1, Ordering::Relaxed);
            GB
        });
        for (detail, asked) in [(Detail::Full, 2), (Detail::Fit(100, 100), 4)] {
            assert!(decode_mode(&whole, detail, true, &room).is_ok() && decode_mode(&tiff, detail, true, &room).is_err(), "{detail:?}");
            assert_eq!((ASKED.load(Ordering::Relaxed), *lock(&room.promised)), (asked, 0), "{detail:?}");
        }
    }

    /// Frames may claim to lie anywhere, also beside and below the picture.
    #[test]
    fn frames_outside_of_the_picture_do_no_harm() {
        setup();
        // Left and top of the second frame, and how it goes away.
        let decoded = |left: u16, top: u16, disposal: u8| {
            let mut gif = GIF.to_vec();
            let second = GIF.len() - 1 - 15 - 8;
            assert_eq!((gif[second], gif[second + 8]), (0x21, 0x2C));
            gif[second + 3] = disposal << 2;
            gif[second + 9..second + 11].copy_from_slice(&left.to_le_bytes());
            gif[second + 11..second + 13].copy_from_slice(&top.to_le_bytes());
            decode(&gif, Detail::Full)
        };
        for disposal in 0..=3 {
            for (left, top) in [(4, 0), (4, 1), (5, 1), (u16::MAX, 1), (0, 2), (u16::MAX, u16::MAX)] {
                // Windows may refuse such a file, but nothing may break.
                if let Ok(decoded) = decoded(left, top, disposal) {
                    let last = &decoded.frames.last().unwrap().0;
                    assert_eq!(last.data.len(), (last.width * last.height * 4) as usize);
                }
            }
        }
        assert_eq!(decoded(2, 1, 1).unwrap().frames.len(), 2);
    }

    #[test]
    fn strips_are_small_and_made_of_whole_blocks() {
        // 20000 x 14000, stored upright and sideways.
        assert_eq!((strip_rows(80_000, 14_000, UPRIGHT), strip_rows(80_000, 14_000, 6)), (52, 64));
        // Rows that are longer than a strip should be, low pictures, and small ones.
        assert_eq!((strip_rows(5 << 20, 100, UPRIGHT), strip_rows(5 << 20, 100, 6)), (1, 32));
        assert_eq!((strip_rows(5 << 20, 7, 6), strip_rows(400, 7, UPRIGHT), strip_rows(400, 7, 3)), (7, 7, 7));
        for turn in 1..=8 {
            for row in [4, 400, 80_000, 4 << 20, u32::MAX - 3] {
                let rows = strip_rows(row, 1_000_000, turn);
                assert!(rows > 0 && (turn == UPRIGHT || rows.is_multiple_of(BLOCK as u32)));
                assert!(rows as u64 * row as u64 <= (4 << 20) + row as u64 * BLOCK as u64);
            }
        }
    }

    /// Large enough for several strips.
    #[test]
    fn strips_fit_together() {
        setup();
        let (w, h) = (3000u32, 1100u32);
        let stored: Vec<u8> = (0..w * h).flat_map(|i| [i as u8, (i >> 8) as u8, (i >> 16) as u8, 255]).collect();
        let bitmap = unsafe { wic().unwrap().CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, w * 4, &stored) }.unwrap();
        for turn in 1..=8 {
            assert!(strip_rows(w * 4, h, turn) < h);
            let mut expected = vec![0; stored.len()];
            put_upright(&stored, 0, (w as usize, h as usize), turn, &mut expected);
            assert!(unsafe { copy(&bitmap.cast().unwrap(), turn) }.unwrap().data == expected, "{turn}");
        }
    }

    #[test]
    fn margins_are_found() {
        let page = |paper: u8, ink: u8, (x0, y0, x1, y1): (u32, u32, u32, u32)| {
            let (width, height) = (400, 600);
            let mut data = vec![paper; (width * height * 4) as usize];
            for (i, p) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (i as u32 % width, i as u32 / width);
                let inside = (x0..x1).contains(&x) && (y0..y1).contains(&y) && (x / 5 + y / 5) % 2 == 0;
                // A dark line from the scanner at the left, and a page number below with strokes like those of a 3.
                let number = (370..380).contains(&x) && (582..595).contains(&y) && (x == 379 || (y - 582) % 6 < 2);
                if inside || x < 2 || number {
                    p.fill(ink);
                }
            }
            Pixels { width, height, data }
        };
        let near = |r: Option<Rect>, x: f32, y: f32, right: f32, bottom: f32| {
            let r = r.unwrap();
            let close = |a: f32, b: f32| (a - b).abs() < 0.012;
            assert!(close(r.x, x) && close(r.y, y) && close(r.right(), right) && close(r.bottom(), bottom), "{r:?}");
        };
        near(without_margins(&page(250, 20, (40, 30, 360, 570))), 0.1, 0.05, 0.9, 0.95);
        // Black margins, too. Wide ones are cut only in part.
        near(without_margins(&page(8, 220, (40, 200, 360, 570))), 0.1, 0.14, 0.9, 0.95);
        // Nothing to cut.
        near(without_margins(&page(250, 20, (0, 0, 400, 600))), 0.0, 0.0, 1.0, 1.0);
        // A note at the edge is more than a page number.
        let mut noted = page(250, 20, (40, 30, 360, 570));
        noted.data[580 * 400 * 4 + 100 * 4..][..200 * 4].fill(20);
        assert!(without_margins(&noted).unwrap().bottom() > 0.95);
        assert!(without_margins(&Pixels { width: 400, height: 600, data: vec![255; 400 * 600 * 4] }).is_none());
    }

    #[test]
    fn scales_to_what_is_needed() {
        setup();
        let folder = std::env::temp_dir().join(format!("dz-decode-{}", dz_engine::util::unique_id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("a.png");
        let data = (0..400 * 200).flat_map(|i| [(i % 400 / 2) as u8, 0, 0, 255]).collect();
        crate::gfx::encode_png(&Pixels { width: 400, height: 200, data }, &file).unwrap();
        let png = std::fs::read(&file).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
        let size = |detail| {
            let d = decode(&png, detail).unwrap();
            assert_eq!((d.width, d.height), (400, 200));
            (d.frames[0].0.width, d.frames[0].0.height)
        };
        assert_eq!(size(Detail::Full), (400, 200));
        assert_eq!(size(Detail::Fit(100, 100)), (100, 50));
        assert_eq!(size(Detail::Fit(1000, 1000)), (400, 200));
        assert_eq!(size(Detail::Width(200)), (200, 100));
        assert_eq!(size(Detail::Thumb(50)), (100, 50));
        assert_eq!(size(Detail::Thumb(500)), (400, 200));
        let strip = shortened(Pixels { width: 10, height: 100, data: vec![0; 4000] }, 10);
        assert_eq!((strip.width, strip.height), (10, 20));
        assert!(decode(b"not a picture", Detail::Full).is_err());
    }

    #[test]
    fn pictures_say_how_large_they_are() {
        assert_eq!(size_of(GIF), Some((4, 2)));
        assert_eq!(size_of(b"\x89PNG\r\n\x1A\n\0\0\0\x0DIHDR\0\0\x01\x90\0\0\0\xC8\x08\x02"), Some((400, 200)));
        // Two parts with something else before the one with the size, which comes with a filling byte.
        assert_eq!(size_of(b"\xFF\xD8\xFF\xE0\0\x04ab\xFF\xC4\0\x03a\xFF\xFF\xC2\0\x0B\x08\x01\x2C\x02\x58\x03"), Some((600, 300)));
        assert_eq!(size_of(b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0\0\0\0\0\x8F\x01\0\xC7\0\0"), Some((400, 200)));
        assert_eq!(size_of(b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9D\x01\x2A\x90\x01\xC8\0"), Some((400, 200)));
        assert_eq!(size_of(b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2F\x8F\xC1\x31\0"), Some((400, 200)));
        assert_eq!(size_of(b"BM\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x02\0\0\0\xFF\xFF\xFF\xFF"), Some((2, 1)));
        // Some parts have no length. What looks like one here would lead behind the end.
        assert_eq!(size_of(b"\xFF\xD8\xFF\x01\xFF\xD0\xFF\xD7\xFF\xD8\xFF\xE0\0\x04ab\xFF\xC0\0\x0B\x08\x01\x2C\x02\x58\x03"), Some((600, 300)));
        for nothing in [b"".as_slice(), b"\xFF\xD8", b"\xFF\xD8\xFF\xD9", b"GIF89a\0\0\0\0", b"<svg>", b"\x89PNG"] {
            assert_eq!(size_of(nothing), None);
        }
    }

    /// The part of a JPEG in which a camera says how to turn it, with something else before that.
    fn camera_note(turn: u8, starts_small: bool) -> Vec<u8> {
        let two = |n: u16| if starts_small { n.to_le_bytes() } else { n.to_be_bytes() };
        let four = |n: u32| if starts_small { n.to_le_bytes() } else { n.to_be_bytes() };
        let mut notes = if starts_small { b"II*\0".to_vec() } else { b"MM\0*".to_vec() };
        notes.extend(four(8));
        notes.extend(two(2));
        for (name, value) in [(0x0106, 2), (0x0112, turn as u16)] {
            notes.extend([two(name), two(3)].concat());
            notes.extend(four(1));
            notes.extend([two(value), two(0)].concat());
        }
        notes.extend(four(0));
        [b"\xFF\xE1".as_slice(), &(notes.len() as u16 + 8).to_be_bytes(), b"Exif\0\0", &notes].concat()
    }

    #[test]
    fn sizes_are_those_of_the_upright_photo() {
        let _thread = ImagingThread::new();
        let file = std::env::temp_dir().join(format!("dz-turned-{}.jpg", dz_engine::util::unique_id()));
        unsafe {
            let wic = wic().unwrap();
            let stream = wic.CreateStream().unwrap();
            stream.InitializeFromFilename(&windows::core::HSTRING::from(file.as_os_str()), windows::Win32::Foundation::GENERIC_WRITE.0).unwrap();
            let encoder = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).unwrap();
            encoder.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut()).unwrap();
            let frame = frame.unwrap();
            frame.Initialize(None).unwrap();
            frame.SetSize(40, 24).unwrap();
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut format).unwrap();
            frame.WritePixels(24, 120, &[90; 40 * 24 * 3]).unwrap();
            frame.Commit().unwrap();
            encoder.Commit().unwrap();
        }
        let plain = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(size_of(&plain), Some((40, 24)));
        for starts_small in [true, false] {
            for turn in 0..=9 {
                let photo = [&plain[..2], &camera_note(turn, starts_small), &plain[2..]].concat();
                // Whatever is said at the beginning has to be what comes out in the end.
                let decoded = decode(&photo, Detail::Full).unwrap();
                let wanted = if (5..=8).contains(&turn) { (24, 40) } else { (40, 24) };
                assert_eq!((size_of(&photo), decoded.width, decoded.height), (Some(wanted), wanted.0, wanted.1), "{turn}");
                assert_eq!(stored_size(&photo).unwrap().0, (40, 24));
            }
        }
        // Notes that lead nowhere mean nothing.
        let note = camera_note(6, true);
        for length in 0..note.len() - 4 {
            assert!(exif_turn(&note[4..4 + length]).is_none_or(|turn| turn == 6));
        }
        let mut lost = note[4..].to_vec();
        lost[10..14].fill(0xFF);
        assert_eq!(exif_turn(&lost), None);
    }

    /// Every way to turn a picture and to look at it in a mirror, for one that has a letter in it: an L.
    #[test]
    fn a_mirror_comes_after_turning() {
        let letter = |rows: &[&str]| {
            let data = rows.iter().flat_map(|row| row.bytes()).flat_map(|b| if b == b'#' { [0, 0, 0, 255] } else { [255; 4] }).collect();
            Pixels { width: rows[0].len() as u32, height: rows.len() as u32, data }
        };
        let picture = letter(&["#.", "#.", "##"]);
        for (quarters, plain, mirrored) in [
            (0, &["#.", "#.", "##"][..], &[".#", ".#", "##"][..]),
            (1, &["###", "#.."], &["###", "..#"]),
            (2, &["##", ".#", ".#"], &["##", "#.", "#."]),
            (3, &["..#", "###"], &["#..", "###"]),
        ] {
            for (is_mirrored, wanted) in [(false, letter(plain)), (true, letter(mirrored))] {
                let seen = turned_and_mirrored(picture.clone(), quarters, is_mirrored).unwrap();
                assert_eq!((seen.width, seen.height, seen.data == wanted.data), (wanted.width, wanted.height, true), "{quarters} {is_mirrored}");
            }
        }
    }

    #[test]
    fn fewer_pixels_are_made_of_all_of_them() {
        let _thread = ImagingThread::new();
        // Lines that are one pixel wide are gray afterwards, and do not disappear. What is transparent stays so.
        let lines = Pixels { width: 400, height: 200, data: (0..400 * 200).flat_map(|i| if i % 400 >= 200 { [0; 4] } else if i % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }).collect() };
        let small = resize_pixels(&lines, 100, 50).unwrap();
        assert_eq!((small.width, small.height, small.data.len()), (100, 50, 100 * 50 * 4));
        let at = |x: usize, y: usize| &small.data[(y * 100 + x) * 4..][..4];
        assert!(at(20, 25)[..3].iter().all(|shade| (110..146).contains(shade)) && at(20, 25)[3] == 255, "{:?}", at(20, 25));
        assert_eq!(at(80, 25), [0; 4]);
        // Nothing is ever less than a pixel, and what makes no sense is refused.
        let least = resize_pixels(&lines, 0, 0).unwrap();
        assert_eq!((least.width, least.height), (1, 1));
        assert!(resize_pixels(&Pixels { width: 9, height: 9, data: vec![0; 9] }, 3, 3).is_err() && resize_pixels(&Pixels { width: 0, height: 0, data: Vec::new() }, 3, 3).is_err());
    }
    /// Compared with the rotator of Windows, which mirrors first and turns then.
    #[test]
    fn pictures_are_turned_upright() {
        setup();
        let mirrored = |turn: WICBitmapTransformOptions| WICBitmapTransformOptions(turn.0 | WICBitmapTransformFlipHorizontal.0);
        let turns = [
            WICBitmapTransformRotate0,
            WICBitmapTransformFlipHorizontal,
            WICBitmapTransformRotate180,
            WICBitmapTransformFlipVertical,
            mirrored(WICBitmapTransformRotate270),
            WICBitmapTransformRotate90,
            mirrored(WICBitmapTransformRotate90),
            WICBitmapTransformRotate270,
        ];
        for (w, h) in [(70u32, 45u32), (32, 64), (1, 40), (40, 1), (1, 1)] {
            let stored: Vec<u8> = (0..w * h).flat_map(|i| [i as u8, (i >> 8) as u8, 7, 255]).collect();
            for (turn, options) in (1..).zip(turns) {
                let (width, height) = if is_sideways(turn) { (h, w) } else { (w, h) };
                let mut expected = vec![0; stored.len()];
                unsafe {
                    let wic = wic().unwrap();
                    let bitmap = wic.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, w * 4, &stored).unwrap();
                    let rotator = wic.CreateBitmapFlipRotator().unwrap();
                    rotator.Initialize(&bitmap, options).unwrap();
                    rotator.CopyPixels(std::ptr::null(), width * 4, &mut expected).unwrap();
                    let all = copy(&bitmap.cast().unwrap(), turn).unwrap();
                    assert_eq!((all.width, all.height), (width, height));
                    assert!(all.data == expected, "{turn} of {w} x {h}");
                }
                // The same in several parts.
                let mut parts = vec![0; stored.len()];
                for (i, rows) in stored.chunks(w as usize * 4 * 37).enumerate() {
                    put_upright(rows, i * 37, (w as usize, h as usize), turn, &mut parts);
                }
                assert!(parts == expected, "{turn} of {w} x {h} in parts");
            }
        }
    }

    #[test]
    fn numbers_from_files_may_be_anything() {
        const MOST: usize = 768 << 20;
        assert!(!is_too_large(1000, 1000, 100, MOST));
        assert!(is_too_large(1000, 1000, 400, MOST));
        // With 64 bits this would come out as zero.
        assert!(is_too_large(1 << 24, 1 << 24, 1 << 14, MOST) && is_too_large(u32::MAX, u32::MAX, u32::MAX, MOST));
        let mut used = 0;
        assert!((0..3).all(|_| add_frame(&mut used, 256 << 20, MOST).is_ok()) && add_frame(&mut used, 4, MOST).is_err());
        assert!(add_frame(&mut 5, usize::MAX, MOST).is_err());
        assert_eq!(copied(&[1, 2]).unwrap(), [1, 2]);
        assert_eq!(zeroed(3).unwrap(), [0; 3]);
        assert!(zeroed(0).is_none() && zeroed(usize::MAX).is_none() && zeroed(isize::MAX as usize).is_none());
    }
}
