//! Pictures that Windows does not know: those of image editors, renderers and scanners, and those of phones and cameras if
//! something is missing in Windows. If ffmpeg is on this computer, it turns them into something that Windows can read. From
//! there on they are like all others.
//!
//! Only a few kinds are left to it. A damaged photo of a usual kind does not get any better by asking somebody else.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;
use dz_engine::{names, util, Control};
use windows::core::Result;
use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY};

use crate::chan::{channel, RecvTimeoutError};
use crate::config::Config;
use crate::decode::{decode, decode_exactly, reserve, scale_for, size_of, Decoded};
use crate::drawing::Drawing;
use crate::ffmpeg::{self, Worker, FILMS};
use crate::gfx::Pixels;
use crate::imageinfo::{self, Found};
use crate::loader::Detail;
use crate::loopback::Server;
use crate::store::Bytes;
use crate::stream::{Source, HEARS_AFTER};
use crate::task::spawn;

/// Names of the files that ffmpeg may be asked about.
pub const ENDINGS: [&str; 13] = ["psd", "tga", "exr", "hdr", "qoi", "jp2", "ppm", "pgm", "pbm", "avif", "heic", "heif", "hif"];
/// Those of them that Windows may know as well, if somebody has installed what it needs for that.
const PERHAPS_KNOWN: [&str; 4] = ["avif", "heic", "heif", "hif"];

/// Windows did not know one of those above.
static IS_LACKING: AtomicBool = AtomicBool::new(false);

/// Whether ffmpeg could help with a picture of this name.
pub fn is_helped(name: &str) -> bool {
    ENDINGS.contains(&names::extension(name).as_str())
}

/// Whether it takes a program of its own to show this one, so that nobody should ask for it in advance.
pub fn is_costly(name: &str) -> bool {
    is_helped(name) && (IS_LACKING.load(Ordering::Relaxed) || !PERHAPS_KNOWN.contains(&names::extension(name).as_str()))
}

/// How ffmpeg gets to see a picture.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    /// From the front to the back, for the decoder with this name.
    Stream(&'static str),
    /// It has to look here and there in it, like in a film.
    Boxes,
}

/// A picture that ffmpeg can read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Still {
    form: Form,
    /// How large it is when it stands upright.
    size: (u32, u32),
    /// Its numbers say how much light there is, and not how bright that looks.
    is_light: bool,
}

impl Still {
    /// What is in the file has to go with its name, and it has to say how large it is. Otherwise it is damaged.
    fn of(name: &str, data: &[u8]) -> Option<Still> {
        if !is_helped(name) {
            return None;
        }
        let found = Found::read(data);
        let form = match found.format {
            "PSD" => Form::Stream("psd"),
            "OpenEXR" => Form::Stream("exr"),
            "Radiance HDR" => Form::Stream("hdr"),
            "QOI" => Form::Stream("qoi"),
            "JPEG 2000" => Form::Stream("jpeg2000"),
            "PPM" => Form::Stream("ppm"),
            "PGM" => Form::Stream("pgm"),
            "PBM" => Form::Stream("pbm"),
            "HEIC" | "AVIF" => Form::Boxes,
            // These do not say at their beginning what they are.
            "" | "TGA" if names::extension(name) == "tga" => Form::Stream("targa"),
            _ => return None,
        };
        let size = if form == Form::Stream("targa") { imageinfo::targa_size(data)? } else { found.shown_size()? };
        Some(Still { form, size, is_light: matches!(form, Form::Stream("exr" | "hdr")) })
    }
}

/// What the beginning of a picture says about its size. Those that Windows may know are not asked here.
pub fn size_at_start(name: &str, start: &[u8]) -> Option<(u32, u32)> {
    Still::of(name, start).filter(|still| still.form != Form::Boxes).map(|still| still.size)
}

// ---- one after the other ----

/// Each of these programs takes as much of the computer as it can get.
const MOST_AT_ONCE: u32 = 2;
/// Whoever looks at a picture does not have to wait for all of the small ones.
const MOST_THUMBS: u32 = 1;
/// Large files that Windows probably does not know are read only a couple at a time for thumbnails,
/// so waiting workers do not hold gigabytes of raw inputs in memory.
const HEAVY_THUMB_BYTES: u64 = 16 << 20;
const MOST_HEAVY_THUMBS: u32 = 2;

#[derive(Default)]
struct Queue {
    /// How many are at work, and how many of those make thumbnails.
    busy: Mutex<(u32, u32)>,
    left: Condvar,
}

static QUEUE: Queue = Queue { busy: Mutex::new((0, 0)), left: Condvar::new() };
static HEAVY_THUMBS: Queue = Queue { busy: Mutex::new((0, 0)), left: Condvar::new() };

struct Turn<'a>(&'a Queue, bool);
pub struct HeavyThumb(#[expect(dead_code)] Turn<'static>);

/// Whether reading this whole thumbnail source should wait in a narrow queue first.
/// Normal JPEG/PNG/WebP/GIF thumbnails and small files never wait here.
pub fn is_heavy_thumb(name: &str, size: Option<u64>) -> bool {
    is_helped(name) && size.is_none_or(|bytes| bytes >= HEAVY_THUMB_BYTES)
}

/// Waits before reading a large fallback-format thumbnail from disk or an archive.
/// Returns `Ok(None)` immediately when no gating is needed, `Ok(Some(permit))` when admitted,
/// and `Err(())` if cancelled while waiting.
pub fn wait_heavy_thumb(name: &str, size: Option<u64>, stop: &Control) -> std::result::Result<Option<HeavyThumb>, ()> {
    if !is_heavy_thumb(name, size) {
        return Ok(None);
    }
    HEAVY_THUMBS.wait_with(MOST_HEAVY_THUMBS, false, stop).map(|turn| Some(HeavyThumb(turn))).ok_or(())
}

impl Queue {
    /// `None` if nobody needs it any more before it is its turn.
    fn wait(&self, is_thumb: bool, stop: &Control) -> Option<Turn<'_>> {
        self.wait_with(MOST_AT_ONCE, is_thumb, stop)
    }

    fn wait_with(&self, limit: u32, is_thumb: bool, stop: &Control) -> Option<Turn<'_>> {
        let mut busy = lock(&self.busy);
        loop {
            if stop.is_cancelled() {
                return None;
            }
            if busy.0 < limit && (!is_thumb || busy.1 < MOST_THUMBS) {
                *busy = (busy.0 + 1, busy.1 + is_thumb as u32);
                return Some(Turn(self, is_thumb));
            }
            busy = self.left.wait_timeout(busy, HEARS_AFTER).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut busy = lock(&self.0.busy);
        *busy = (busy.0 - 1, busy.1 - self.1 as u32);
        drop(busy);
        self.0.left.notify_all();
    }
}

// ---- the work ----

/// Nobody waits longer than this for a picture.
const PATIENCE: Duration = Duration::from_secs(120);
/// More pixels than this are not even begun. Everything below is scaled down if need be.
const MOST_PIXELS: u32 = 1 << 29;
/// What a color profile and the notes in front of the pixels may take up.
const MOST_NOTES: u64 = 32 << 20;
/// What it says about a picture comes at the beginning.
const MOST_SAID: usize = 256 << 10;

/// Takes the light in a picture for what a screen makes of it, as sRGB has it. Not every ffmpeg has the filters that are made for
/// that, but all of them can count. Colors that were made darker for being transparent are brought back before.
fn to_screen() -> String {
    const CURVE: &str = "if(lte(val,205),val*12.92,(1.055*pow(val/65535,1/2.4)-0.055)*65535)";
    format!("format=gbrapf32le,unpremultiply=inplace=1,format=gbrap16le,lutrgb=r='{CURVE}':g='{CURVE}':b='{CURVE}'")
}

/// The file as it lies in the memory.
struct Held(Bytes);

impl Source for Held {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, _: &AtomicBool) -> io::Result<usize> {
        let rest = usize::try_from(at).ok().and_then(|at| self.0.get(at..)).unwrap_or_default();
        let count = rest.len().min(buffer.len());
        buffer[..count].copy_from_slice(&rest[..count]);
        Ok(count)
    }
}

/// What ffmpeg is told. `target` is there if the picture has to become smaller.
fn arguments(still: &Still, length: usize, address: Option<String>, target: Option<(u32, u32)>) -> Vec<OsString> {
    let mut all: Vec<OsString> = Vec::new();
    let mut add = |words: &[&str]| all.extend(words.iter().map(OsString::from));
    add(&["-nostats", "-loglevel", "info", "-max_pixels", &MOST_PIXELS.to_string(), "-threads", "4"]);
    match (still.form, address) {
        // Without its length, it would take the first piece that comes through the pipe for all of it.
        (Form::Stream(decoder), _) => add(&["-protocol_whitelist", "pipe", "-f", "image2pipe", "-frame_size", &length.to_string(), "-c:v", decoder, "-i", "pipe:0"]),
        (Form::Boxes, address) => add(&["-protocol_whitelist", "http,tcp,pipe", "-format_whitelist", FILMS, "-i", &address.unwrap_or_default()]),
    }
    add(&["-frames:v", "1", "-an", "-sn", "-dn"]);
    if still.is_light {
        add(&["-vf", &to_screen()]);
    }
    if let Some((width, height)) = target {
        // Photos that consist of tiles are put together by a filter, and none of our own can follow it. This can.
        add(&["-s", &format!("{width}x{height}"), "-sws_flags", "area"]);
    }
    add(&["-pix_fmt", "rgba", "-c:v", "tiff", "-compression_algo", "raw", "-f", "image2pipe", "pipe:1"]);
    all
}

/// Whether ffmpeg has seen all of the picture. Older ones take the first tile of a photo for the photo.
fn has_seen_all(said: &str, (width, height): (u32, u32)) -> bool {
    let input = said.split("Output #").next().unwrap_or_default();
    let area = |word: &str| word.split_once('x').and_then(|(w, h)| Some(w.parse::<u64>().ok()? * h.parse::<u32>().ok()? as u64));
    let largest = input.split(|c: char| !c.is_ascii_digit() && c != 'x').filter_map(area).max();
    largest.is_some_and(|largest| largest.saturating_mul(2) >= width as u64 * height as u64)
}

/// The same picture as a file that Windows can read.
fn convert(tool: &Path, data: &Bytes, still: &Still, target: Option<(u32, u32)>, stop: &Control) -> Option<Vec<u8>> {
    let server = match still.form {
        Form::Boxes => Some(Server::start(Arc::new(Held(data.clone())), "still.heic").ok()?),
        Form::Stream(_) => None,
    };
    let mut command = ffmpeg::quiet(tool);
    command.args(arguments(still, data.len(), server.as_ref().map(Server::address), target)).stdout(Stdio::piped()).stderr(Stdio::piped());
    if server.is_none() {
        command.stdin(Stdio::piped());
    }
    let mut worker = Worker::start(command).ok()?;
    // Decoders need more than the pixels, but not everything that there is.
    worker.allow_memory((util::memory().1 / 4 * 3).max(2 << 30)).ok()?;
    let (output, complaints) = (worker.child.stdout.take()?, worker.child.stderr.take()?);
    if let Some(mut input) = worker.child.stdin.take() {
        let data = data.clone();
        // Ends as soon as nobody reads it any more.
        spawn(move || _ = input.write_all(&data));
    }
    let (tell, heard) = channel();
    spawn(move || {
        let (mut said, mut part, mut complaints) = (Vec::new(), [0; 4096], complaints);
        // It would stand still if nobody listened to all of it.
        while let Some(n) = complaints.read(&mut part).ok().filter(|n| *n > 0) {
            said.extend_from_slice(&part[..n.min(MOST_SAID.saturating_sub(said.len()))]);
        }
        let _ = tell.send(said);
    });
    let (width, height) = target.unwrap_or(still.size);
    let most = width as u64 * height as u64 * 4 + MOST_NOTES;
    let (sender, receiver) = channel();
    spawn(move || {
        let mut all = Vec::new();
        let is_whole = all.try_reserve((most - MOST_NOTES) as usize).is_ok() && output.take(most).read_to_end(&mut all).is_ok();
        let _ = sender.send(is_whole.then_some(all));
    });
    let began = Instant::now();
    let all = loop {
        // Whoever leaves here ends ffmpeg, and everybody who reads from it or writes to it.
        if stop.is_cancelled() || began.elapsed() > PATIENCE {
            return None;
        }
        match receiver.recv_timeout(HEARS_AFTER) {
            Ok(all) => break all?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    };
    drop(worker);
    let said = heard.recv().unwrap_or_default();
    (still.form != Form::Boxes || has_seen_all(&String::from_utf8_lossy(&said), still.size)).then_some(all).filter(|all| !all.is_empty())
}

/// How large the pixels have to be, or `None` if that is all of them.
fn target(size: (u32, u32), factor: f64) -> Option<(u32, u32)> {
    let scaled = |length: u32| ((length as f64 * factor).round() as u32).max(1);
    (factor < 1.0).then(|| (scaled(size.0), scaled(size.1)))
}

fn show(tool: &Path, data: &Bytes, still: &Still, detail: Detail, stop: &Control) -> Option<Decoded> {
    let _turn = QUEUE.wait(matches!(detail, Detail::Thumb(_)), stop)?;
    let (width, height) = still.size;
    // It becomes smaller before it gets here. All of a large one would not only have to fit into the memory once.
    let (factor, bytes) = (scale_for(detail, width, height), width as f64 * height as f64 * 4.0);
    let (promise, room, is_all) = reserve((bytes * factor * factor) as u64);
    let factor = if is_all { factor } else { (room as f64 / bytes).sqrt() };
    let file = convert(tool, data, still, target(still.size, factor), stop)?;
    drop(promise);
    let decoded = decode(&file, detail).ok()?;
    // Whoever has seen all of the pixels knows best how many there are.
    let (width, height) = if factor < 1.0 { (width, height) } else { (decoded.width, decoded.height) };
    Some(Decoded { width, height, is_short: decoded.is_short || !is_all, ..decoded })
}

// ---- for everybody else ----

thread_local! {
    static HELPERS: Cell<u32> = const { Cell::new(0) };
}

/// Ffmpeg has just come, so what could not be shown in the windows of this thread is worth another try.
pub fn helper_has_come() {
    HELPERS.set(HELPERS.get() + 1);
}

/// How often that was.
pub fn helpers() -> u32 {
    HELPERS.get()
}

/// Shows what Windows does not know, and remembers what is missing for that.
pub struct Help {
    find: fn() -> Option<PathBuf>,
    /// Pictures that could be shown if ffmpeg was on this computer.
    lacking: Mutex<HashSet<u32>>,
}

impl Default for Help {
    fn default() -> Help {
        Help::new(|| ffmpeg::find(Config::load().ffmpeg_path.as_deref()))
    }
}

impl Help {
    pub fn new(find: fn() -> Option<PathBuf>) -> Help {
        Help { find, lacking: Mutex::default() }
    }

    /// Nothing but ffmpeg is missing to show this one.
    pub fn is_lacking(&self, picture: u32) -> bool {
        lock(&self.lacking).contains(&picture)
    }

    pub fn has_tool(&self) -> bool {
        (self.find)().is_some()
    }

    /// For a picture that Windows has given up on.
    pub fn decode(&self, picture: u32, name: &str, data: &Bytes, detail: Detail, stop: &Control) -> Option<Decoded> {
        let still = Still::of(name, data)?;
        if still.form == Form::Boxes {
            IS_LACKING.store(true, Ordering::Relaxed);
        }
        let Some(tool) = (self.find)() else {
            lock(&self.lacking).insert(picture);
            return None;
        };
        lock(&self.lacking).remove(&picture);
        show(&tool, data, &still, detail, stop)
    }
}

/// The pixels of a picture of any kind, for somebody who takes them somewhere else. See [`decode_exactly`].
pub fn pixels(data: &[u8], name: &str, detail: Detail) -> Result<Pixels> {
    Ok(taken(data, name, detail, &Control::default())?.frames.swap_remove(0).0)
}

/// All of the pixels of a picture of any kind, or `Ok(None)` if there are so many that it would have become smaller. Whoever makes a new
/// file out of them has to know that.
pub fn all_pixels(data: &[u8], name: &str, stop: &Control) -> Result<Option<Pixels>> {
    // Most of them say so at their beginning, and then nobody has to wait for it.
    if size_of(data).is_some_and(|(width, height)| scale_for(Detail::Full, width, height) < 1.0) {
        return Ok(None);
    }
    let mut decoded = taken(data, name, Detail::Full, stop)?;
    let is_whole = has_all_pixels(&decoded);
    Ok(is_whole.then(|| decoded.frames.swap_remove(0).0))
}

/// The size is that of the upright original. Drawings have no pixels that could be missing.
fn has_all_pixels(decoded: &Decoded) -> bool {
    let pixels = &decoded.frames[0].0;
    decoded.is_drawing || (pixels.width, pixels.height) == (decoded.width, decoded.height)
}

fn taken(data: &[u8], name: &str, detail: Detail, stop: &Control) -> Result<Decoded> {
    let decoded = if let Some(drawing) = Drawing::of_file(data) {
        // Everywhere else, as large as it is only means as sharp as possible.
        let (width, height) = drawing.whole_size();
        let detail = if detail == Detail::Full { Detail::Fit(width, height) } else { detail };
        drawing.show(detail, stop)
    } else {
        match decode_exactly(data, detail) {
            Err(e) if is_helped(name) && e.code() != E_OUTOFMEMORY => Help::default().decode(0, name, &Arc::new(data.to_vec()), detail, stop).ok_or(e).map(Some)?,
            result => Some(result?),
        }
    };
    let decoded = decoded.ok_or(E_FAIL)?;
    if decoded.is_short { Err(E_OUTOFMEMORY.into()) } else { Ok(decoded) }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::process::Command;

    use dz_engine::create::{create, CreateOptions, Kind};
    use dz_engine::{Archive, OpenOptions};

    use crate::decode::tests::{bitmap, with_free};
    use crate::decode::ImagingThread;
    use crate::loader::Source as _;
    use crate::store::{Reach, Store};
    use crate::stream::tests::Folder;

    /// An uncompressed picture of one color, with blue first and the transparency last.
    pub fn targa(width: u16, height: u16, color: [u8; 4]) -> Vec<u8> {
        let mut file = vec![0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        [width, height].iter().for_each(|n| file.extend(n.to_le_bytes()));
        file.extend([32, 0x28]);
        file.extend(color.repeat(width as usize * height as usize));
        file
    }

    /// The same as Photoshop writes it, without layers. The colors come one after the other.
    fn photoshop(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        let mut file = b"8BPS\0\x01\0\0\0\0\0\0\0\x03".to_vec();
        [height, width].iter().for_each(|n| file.extend(n.to_be_bytes()));
        file.extend([0, 8, 0, 3]);
        file.extend([0; 12]);
        // A part about layers in front of the picture has to be left out.
        let at = file.len() - 4;
        file.splice(at.., [0, 0, 0, 40].into_iter().chain([7; 40]));
        file.extend([0, 0]);
        color.iter().for_each(|c| file.extend(vec![*c; (width * height) as usize]));
        file
    }

    /// `false` if this ffmpeg does not know how.
    fn make(tool: &Path, how: &[&str], to: &Path) -> bool {
        let mut command = Command::new(tool);
        command.args(["-hide_banner", "-loglevel", "error", "-y"]).args(how).arg(to);
        command.output().unwrap().status.success()
    }

    fn at(decoded: &Decoded, x: f32, y: f32) -> [u8; 4] {
        let pixels = &decoded.frames[0].0;
        let (x, y) = ((x * pixels.width as f32) as usize, (y * pixels.height as f32) as usize);
        pixels.data[(y * pixels.width as usize + x) * 4..][..4].try_into().unwrap()
    }

    fn is_near(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 5)
    }

    /// By ffmpeg, whatever Windows knows.
    fn shown(tool: &Path, name: &str, data: &[u8], detail: Detail) -> Option<Decoded> {
        let still = Still::of(name, data)?;
        show(tool, &Arc::new(data.to_vec()), &still, detail, &Control::default())
    }

    const HALF_RED: [u8; 4] = [0, 0, 255, 128];

    #[test]
    fn only_pictures_of_a_few_kinds_are_left_to_ffmpeg() {
        let targa = targa(4, 2, HALF_RED);
        assert_eq!(Still::of("a.TGA", &targa), Some(Still { form: Form::Stream("targa"), size: (4, 2), is_light: false }));
        assert_eq!(Still::of("산/a.psd", &photoshop(30, 20, [1, 2, 3])).map(|s| (s.form, s.size)), Some((Form::Stream("psd"), (30, 20))));
        // The name and what is in the file have to go together. Photos are never tried again, whatever they are called.
        let jpeg = b"\xFF\xD8\xFF\xE0 broken";
        for (name, data) in [("a.jpg", &targa[..]), ("a.png", &targa), ("a.webp", &targa), ("a.jpg", jpeg), ("a.heic", jpeg), ("a.tga", jpeg), ("a.tga", b""), ("a.psd", b"8BPS"), ("a.exr", b"nothing"), ("a", &targa)] {
            assert_eq!(Still::of(name, data), None, "{name}");
        }
        assert!(ENDINGS.iter().all(|ending| crate::tree::kind_of(&format!("a.{ending}")) == crate::tree::Kind::Image));
        assert!(["jpg", "png", "gif", "webp", "bmp", "tif", "jxl", "svg"].iter().all(|ending| !is_helped(&format!("a.{ending}")) && !is_costly(&format!("a.{ending}"))));
        assert!(is_costly("a.psd"));
    }

    #[test]
    fn a_tile_is_not_the_whole_photo() {
        let whole = "Stream group #0:0[0x31]: Tile Grid: hevc (hvc1 / 0x31637668), yuv420p, 4032x3024 (default)\n";
        let tile = "  Stream #0:0[0x1]: Video: hevc (hvc1 / 0x31637668), yuv420p(tv), 512x512, 1 fps\nOutput #0, image2pipe:\n  Stream #0:0: Video: tiff, rgba, 4032x3024\n";
        assert!(has_seen_all(whole, (4032, 3024)) && !has_seen_all(tile, (4032, 3024)) && has_seen_all(tile, (512, 510)) && !has_seen_all("", (1, 1)));
    }

    #[test]
    fn nobody_has_to_wait_in_a_line_for_nothing() {
        let (queue, stop) = (Queue::default(), Control::default());
        let thumb = queue.wait(true, &stop).unwrap();
        // One thumbnail is enough, but there is room for a picture.
        std::thread::scope(|scope| {
            let next = scope.spawn(|| queue.wait(true, &stop).is_some());
            let picture = queue.wait(false, &Control::default()).unwrap();
            std::thread::sleep(Duration::from_millis(60));
            assert!(!next.is_finished());
            stop.cancel();
            assert!(!next.join().unwrap());
            assert_eq!(*lock(&queue.busy), (2, 1));
            drop(picture);
        });
        drop(thumb);
        assert_eq!(*lock(&queue.busy), (0, 0));
    }

    /// Only with ffmpeg on this computer, like all of those that follow.
    #[test]
    fn transparent_pictures_stay_transparent() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let red = shown(&tool, "a.tga", &targa(64, 48, HALF_RED), Detail::Full).unwrap();
        assert_eq!((red.width, red.height, red.frames.len()), (64, 48, 1));
        // The colors are as dark as they are transparent from here on.
        assert!(is_near(at(&red, 0.5, 0.5), [0, 0, 128, 128]), "{:?}", at(&red, 0.5, 0.5));
        let psd = shown(&tool, "a.psd", &photoshop(300, 200, [200, 100, 50]), Detail::Full).unwrap();
        assert!((psd.width, psd.height) == (300, 200) && is_near(at(&psd, 0.9, 0.9), [50, 100, 200, 255]), "{:?}", at(&psd, 0.9, 0.9));

        let folder = Folder::new("stills-alpha");
        let source = "color=c=red@0.5:s=64x48,format=rgba";
        for (name, how) in [
            ("a.qoi", &[][..]),
            ("a.avif", &["-filter_complex", "[0:v]format=yuva444p,split[c][b];[b]alphaextract[a]", "-map", "[c]", "-map", "[a]", "-c:v", "libaom-av1", "-still-picture", "1"][..]),
        ] {
            let file = folder.0.join(name);
            if make(&tool, &[&["-f", "lavfi", "-i", source, "-frames:v", "1"], how].concat(), &file) {
                let picture = shown(&tool, name, &std::fs::read(&file).unwrap(), Detail::Full).unwrap();
                assert!(is_near(at(&picture, 0.5, 0.5), [0, 0, 128, 128]), "{name}: {:?}", at(&picture, 0.5, 0.5));
            }
        }
    }

    /// Half as much light looks a good deal brighter than half as bright.
    #[test]
    fn light_looks_as_bright_as_it_should() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let folder = Folder::new("stills-light");
        let raw = |values: &[f32]| values.iter().flat_map(|value| value.to_le_bytes().repeat(64 * 48)).collect::<Vec<u8>>();
        // Green, blue and red. What is brighter than the screen is white, and what is as dark as can be is black.
        for (name, values, wanted) in [("a.exr", [0.2158, 4.0, 0.0], [255, 128, 0, 255]), ("a.hdr", [0.2158, 0.2158, 0.5], [128, 128, 188, 255])] {
            let (from, file) = (folder.write("raw", raw(&values)), folder.0.join(name));
            assert!(make(&tool, &["-f", "rawvideo", "-pix_fmt", "gbrpf32le", "-s", "64x48", "-i", from.to_str().unwrap(), "-frames:v", "1"], &file));
            for detail in [Detail::Full, Detail::Thumb(16)] {
                let picture = shown(&tool, name, &std::fs::read(&file).unwrap(), detail).unwrap();
                assert!((picture.width, picture.height) == (64, 48) && is_near(at(&picture, 0.5, 0.5), wanted), "{name}: {:?}", at(&picture, 0.5, 0.5));
            }
        }
    }

    #[test]
    fn all_other_kinds_come_out_in_every_size() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let folder = Folder::new("stills-kinds");
        for (name, color) in [("a.qoi", true), ("a.jp2", true), ("a.ppm", true), ("a.pgm", false), ("a.pbm", false), ("a.tga", true)] {
            let file = folder.0.join(name);
            // More than fits through a pipe at once.
            assert!(make(&tool, &["-f", "lavfi", "-i", "testsrc2=s=900x600", "-frames:v", "1"], &file), "{name}");
            let data = std::fs::read(&file).unwrap();
            for (detail, size) in [(Detail::Full, (900, 600)), (Detail::Fit(300, 300), (300, 200)), (Detail::Width(450), (450, 300)), (Detail::Thumb(60), (90, 60)), (Detail::Fit(2000, 2000), (900, 600))] {
                let picture = shown(&tool, name, &data, detail).unwrap_or_else(|| panic!("{name} {detail:?}"));
                let pixels = &picture.frames[0].0;
                assert_eq!((picture.width, picture.height, (pixels.width, pixels.height), picture.is_short), (900, 600, size, false), "{name} {detail:?}");
                let is_gray = pixels.data.as_chunks::<4>().0.iter().all(|p| p[0].abs_diff(p[1]) < 3 && p[1].abs_diff(p[2]) < 3);
                assert_eq!(is_gray, !color, "{name}");
            }
            // One that breaks off says so, or shows what there is.
            let _ = shown(&tool, name, &data[..data.len() / 2], Detail::Fit(100, 100));
        }
    }

    #[test]
    fn huge_pictures_become_smaller_before_they_get_here() {
        // Whatever is asked for, no more comes through the pipe than there is room for.
        assert_eq!((target((20_000, 10_000), 0.1), target((3, 9000), 0.01), target((5, 5), 1.0)), (Some((2000, 1000)), Some((1, 90)), None));
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let data = targa(9000, 5000, [10, 200, 30, 255]);
        let small = shown(&tool, "a.tga", &data, Detail::Fit(900, 900)).unwrap();
        assert_eq!((small.width, small.height, small.frames[0].0.width, small.is_short), (9000, 5000, 900, false));
        // 180 MB of pixels, but only 128 MB are free.
        let short = with_free(0, || shown(&tool, "a.tga", &data, Detail::Full)).unwrap();
        let pixels = &short.frames[0].0;
        assert!(short.is_short && short.width == 9000 && pixels.data.len() <= 129 << 20 && pixels.data.len() > 120 << 20 && is_near(at(&short, 0.5, 0.5), [10, 200, 30, 255]));
    }

    #[test]
    fn whoever_goes_on_does_not_wait_for_ffmpeg() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let (data, stop) = (Arc::new(targa(9000, 9000, HALF_RED)), Control::default());
        let still = Still::of("a.tga", &data).unwrap();
        std::thread::scope(|scope| {
            let work = scope.spawn(|| convert(&tool, &data, &still, None, &stop).is_none());
            std::thread::sleep(Duration::from_millis(30));
            let began = Instant::now();
            stop.cancel();
            assert!(work.join().unwrap() && began.elapsed() < Duration::from_secs(3), "{:?}", began.elapsed());
        });
        assert!(convert(Path::new(r"Q:\ffmpeg.exe"), &data, &still, None, &Control::default()).is_none());
    }

    // ---- photos of phones ----

    fn part(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    /// The same with a version, and with flags that are all zero.
    fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
        part(kind, &[&[version, 0, 0, 0], body].concat())
    }

    /// What lies in a file behind the first of these names.
    fn inside<'a>(file: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        let at = file.windows(4).position(|w| w == kind).unwrap();
        let length = u32::from_be_bytes(file[at - 4..at].try_into().unwrap()) as usize;
        &file[at + 4..at - 4 + length]
    }

    fn numbers(numbers: &[u16]) -> Vec<u8> {
        numbers.iter().flat_map(|n| n.to_be_bytes()).collect()
    }

    /// A profile that says how the colors of newer screens look: Display P3, with a simple curve.
    fn wide_colors() -> Vec<u8> {
        let fixed = |value: f64| ((value * 65536.0).round() as i32).to_be_bytes();
        let place = |[x, y, z]: [f64; 3]| [&b"XYZ \0\0\0\0"[..], &fixed(x), &fixed(y), &fixed(z)].concat();
        let curve = || b"curv\0\0\0\0\0\0\0\x01\x02\x33\0\0".to_vec();
        let name = [&b"desc\0\0\0\0\0\0\0\x03P3\0"[..], &[0; 81]].concat();
        let tags: [(&[u8; 4], Vec<u8>); 9] = [
            (b"desc", name),
            (b"cprt", b"text\0\0\0\0none\0\0\0\0".to_vec()),
            (b"wtpt", place([0.9642, 1.0, 0.8249])),
            (b"rXYZ", place([0.5151, 0.2412, -0.0011])),
            (b"gXYZ", place([0.2920, 0.6922, 0.0419])),
            (b"bXYZ", place([0.1571, 0.0666, 0.7841])),
            (b"rTRC", curve()),
            (b"gTRC", curve()),
            (b"bTRC", curve()),
        ];
        let (mut list, mut body) = ((tags.len() as u32).to_be_bytes().to_vec(), Vec::new());
        for (name, data) in tags {
            let at = 128 + 4 + 9 * 12 + body.len() as u32;
            list.extend([&name[..], &at.to_be_bytes(), &(data.len() as u32).to_be_bytes()].concat());
            body.extend(data);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut head = vec![0; 128];
        head[..4].copy_from_slice(&((128 + list.len() + body.len()) as u32).to_be_bytes());
        head[8..12].copy_from_slice(&[2, 0x10, 0, 0]);
        head[12..24].copy_from_slice(b"mntrRGB XYZ ");
        head[36..40].copy_from_slice(b"acsp");
        head[68..80].copy_from_slice(&[fixed(0.9642), fixed(1.0), fixed(0.8249)].concat());
        [head, list, body].concat()
    }

    /// As phones write it: 240 x 200 pixels out of four tiles in a file of their own, with a quarter turn to the left and with a note
    /// from the camera that says the same once more. `None` if this ffmpeg does not know how to make the tiles.
    fn phone_photo(tool: &Path, folder: &Folder, colors: [&str; 4], turn: u8, profile: Option<&[u8]>) -> Option<Vec<u8>> {
        let (mut items, mut setup) = (Vec::new(), Vec::new());
        for color in colors {
            let file = folder.0.join("tile.mp4");
            let source = format!("color=c={color}:s=128x128:r=1");
            let how = ["-f", "lavfi", "-i", &source, "-frames:v", "1", "-pix_fmt", "yuv420p", "-c:v", "libx265", "-x265-params", "log-level=none:info=0", "-tag:v", "hvc1"];
            if !make(tool, &how, &file) {
                return None;
            }
            let file = std::fs::read(file).unwrap();
            setup = inside(&file, b"hvcC").to_vec();
            items.push(inside(&file, b"mdat").to_vec());
        }
        items.push([&[0, 0, 1, 1][..], &numbers(&[240, 200])].concat());
        items.push(b"\0\0\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0".to_vec());
        let size = |w: u32, h: u32| full(b"ispe", 0, &[w.to_be_bytes(), h.to_be_bytes()].concat());
        let mut properties = vec![part(b"hvcC", &setup), size(128, 128), size(240, 200), part(b"irot", &[turn])];
        properties.extend(profile.map(|profile| part(b"colr", &[b"prof", profile].concat())));
        let color: &[u8] = if profile.is_some() { &[5] } else { &[] };
        let goes_with = |item: u16, own: &[u8]| [&numbers(&[item])[..], &[(own.len() + color.len()) as u8], own, color].concat();
        let mut which = vec![0, 0, 0, 5];
        (1..=4).for_each(|tile| which.extend(goes_with(tile, &[0x81, 2])));
        which.extend(goes_with(5, &[3, 0x84]));
        let entry = |item: u16, kind: &[u8; 4], flags: u8| part(b"infe", &[&[2, 0, 0, flags][..], &numbers(&[item, 0]), kind, &[0]].concat());
        let mut entries = numbers(&[6]);
        (1..=4).for_each(|tile| entries.extend(entry(tile, b"hvc1", 1)));
        entries.extend([entry(5, b"grid", 0), entry(6, b"Exif", 1)].concat());
        let head = part(b"ftyp", b"heic\0\0\0\0mif1heic");
        let meta = |mut at: usize| {
            let mut places = [&[0x44, 0][..], &numbers(&[6])].concat();
            for (number, item) in (1..).zip(&items) {
                places.extend([numbers(&[number, 0, 1]), (at as u32).to_be_bytes().to_vec(), (item.len() as u32).to_be_bytes().to_vec()].concat());
                at += item.len();
            }
            let belongs = [part(b"dimg", &numbers(&[5, 4, 1, 2, 3, 4])), part(b"cdsc", &numbers(&[6, 1, 5]))].concat();
            let about = part(b"iprp", &[part(b"ipco", &properties.concat()), full(b"ipma", 0, &which)].concat());
            let kind = full(b"hdlr", 0, &[&[0; 4][..], b"pict", &[0; 13]].concat());
            full(b"meta", 0, &[kind, full(b"pitm", 0, &numbers(&[5])), full(b"iloc", 0, &places), full(b"iinf", 0, &entries), full(b"iref", 0, &belongs), about].concat())
        };
        let begin = head.len() + meta(0).len() + 8;
        Some([head, meta(begin), part(b"mdat", &items.concat())].concat())
    }

    #[test]
    fn photos_of_phones_are_whole_and_upright() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let folder = Folder::new("stills-phone");
        let Some(photo) = phone_photo(&tool, &folder, ["red", "lime", "blue", "white"], 3, None) else { return };
        assert_eq!(Still::of("a.HIF", &photo), Some(Still { form: Form::Boxes, size: (200, 240), is_light: false }));
        let (red, green, blue, white) = ([0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255], [255; 4]);
        for (detail, width) in [(Detail::Full, 200), (Detail::Fit(100, 100), 83), (Detail::Thumb(50), 50)] {
            let decoded = shown(&tool, "a.heic", &photo, detail).unwrap();
            assert_eq!((decoded.width, decoded.height, decoded.frames[0].0.width), (200, 240, width), "{detail:?}");
            // Turned once to the right, and not twice because of the note.
            let corners = [(0.2, 0.2), (0.8, 0.2), (0.2, 0.9), (0.8, 0.9)].map(|(x, y)| at(&decoded, x, y));
            assert!(corners.iter().zip([blue, red, white, green]).all(|(a, b)| is_near(*a, b)), "{detail:?}: {corners:?}");
        }
        assert!(shown(&tool, "a.heic", &photo[..photo.len() / 3], Detail::Full).is_none_or(|photo| photo.width == 200));
    }

    /// Without its profile, a photo would look pale.
    #[test]
    fn colors_of_photos_go_by_their_profile() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let folder = Folder::new("stills-colors");
        let colors = ["0xC08040"; 4];
        let make = |profile: Option<&[u8]>| shown(&tool, "a.heic", &phone_photo(&tool, &folder, colors, 0, profile)?, Detail::Full).map(|photo| at(&photo, 0.5, 0.5));
        let (Some(plain), Some(wide)) = (make(None), make(Some(&wide_colors()))) else { return };
        assert!(is_near(plain, [0x40, 0x80, 0xC0, 255]), "{plain:?}");
        // The same numbers mean stronger colors: more red and less blue.
        assert!(wide[2] > plain[2] + 4 && wide[0] + 4 < plain[0] && wide[3] == 255, "{plain:?} {wide:?}");
    }

    #[test]
    fn photos_in_archives_are_shown_as_well() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let _imaging = ImagingThread::new();
        let folder = Folder::new("stills-archive");
        let mut files = vec![folder.write("b.tga", targa(80, 40, [255, 0, 0, 255])), folder.write("c.svg", "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'><rect width='40' height='20' fill='#00f'/></svg>")];
        let avif = folder.0.join("a.avif");
        if make(&tool, &["-f", "lavfi", "-i", "color=c=blue:s=80x40", "-frames:v", "1", "-c:v", "libaom-av1", "-still-picture", "1"], &avif) {
            files.push(avif);
        }
        if let Some(photo) = phone_photo(&tool, &folder, ["blue"; 4], 0, None) {
            files.push(folder.write("d.heic", photo));
        }
        for kind in [Kind::Zip, Kind::SevenZip] {
            let output = folder.0.join(format!("a.{}", kind.extension()));
            create(&files, &CreateOptions::new(output.clone(), kind), &Default::default()).unwrap();
            let info = Archive::open(&output, &OpenOptions::default()).unwrap().info.clone();
            let all: Vec<u32> = info.items.iter().map(|item| item.index).collect();
            assert_eq!(all.len(), files.len());
            let store = Store::archive(info, None, &all);
            for number in all {
                let (name, stop) = (store.name(number), Control::default());
                for detail in [Detail::Fit(500, 500), Detail::Thumb(16)] {
                    let picture = store.load(number, detail, Reach::Here, &stop).unwrap_or_else(|| panic!("{name}"));
                    assert!(is_near(at(&picture, 0.5, 0.5), [255, 0, 0, 255]) && !store.help().is_lacking(number), "{name}: {:?}", at(&picture, 0.5, 0.5));
                }
                // Also if Windows knows it by itself.
                if is_helped(&name) {
                    let picture = shown(&tool, &name, &store.read(number, &stop).unwrap(), Detail::Full).unwrap();
                    assert!(is_near(at(&picture, 0.5, 0.5), [255, 0, 0, 255]), "{name}");
                }
            }
        }
    }

    #[test]
    fn it_is_known_what_ffmpeg_is_missing_for() {
        let _imaging = ImagingThread::new();
        let load_with = |find: fn() -> Option<PathBuf>, name: &str, data: &[u8]| {
            let store = Store::memory(Arc::new(data.to_vec()), name.into()).with_tool(find);
            (store.load(0, Detail::Full, Reach::Anywhere, &Control::default()).is_some(), store.help().is_lacking(0))
        };
        let load = |name: &str, data: &[u8]| load_with(|| None, name, data);
        assert_eq!(load("a.tga", &targa(4, 4, HALF_RED)), (false, true));
        assert_eq!(load("a.psd", &photoshop(4, 4, [0; 3])), (false, true));
        // Whatever is wrong with these, ffmpeg is no help. Nobody even looks whether it is there.
        for (name, data) in [("a.jpg", &b"\xFF\xD8\xFF\xE0 broken"[..]), ("a.png", b"\x89PNG broken"), ("a.heic", b"nothing"), ("a.psd", b"8BPS"), ("a.svg", b"<html>"), ("a.webp", b"RIFF")] {
            assert_eq!(load_with(|| unreachable!(), name, data), (false, false), "{name}");
        }
    }

    #[test]
    fn pixels_can_be_taken_from_every_kind() {
        let _imaging = ImagingThread::new();
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'><rect width='40' height='20' fill='#f00'/></svg>";
        let size = |pixels: Pixels| (pixels.width, pixels.height);
        assert_eq!(size(pixels(svg, "a.svg", Detail::Full).unwrap()), (40, 20));
        assert_eq!(size(pixels(svg, "a.svg", Detail::Fit(400, 400)).unwrap()), (400, 200));
        assert!(pixels(b"nothing", "a.jpg", Detail::Full).is_err() && pixels(b"nothing", "a.tga", Detail::Full).is_err());
        if ffmpeg::find(Config::load().ffmpeg_path.as_deref()).is_some() {
            assert_eq!(size(pixels(&targa(30, 10, HALF_RED), "a.tga", Detail::Full).unwrap()), (30, 10));
        }
    }

    /// Everywhere else they become smaller, and nobody minds. A file that is made of them would be a worse one.
    #[test]
    fn pictures_with_too_many_pixels_are_not_taken_for_whole() {
        let _imaging = ImagingThread::new();
        let (small, stop) = (bitmap(90, 40), Control::default());
        assert_eq!(all_pixels(&small, "a.bmp", &stop).unwrap().map(|pixels| (pixels.width, pixels.height)), Some((90, 40)));
        // Only its beginning, so it would be an error if anybody tried to decode it.
        assert!(all_pixels(&bitmap(17_000, 17_000)[..62], "a.bmp", &stop).unwrap().is_none());
        assert!(all_pixels(&small[..20], "a.bmp", &stop).is_err());
        let mut decoded = decode(&small, Detail::Full).unwrap();
        assert!(has_all_pixels(&decoded));
        decoded.width += 1;
        assert!(!has_all_pixels(&decoded));
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='1000.4' height='1.4'><rect width='40' height='20' fill='#f00'/></svg>";
        assert!(all_pixels(svg, "a.svg", &stop).unwrap().is_some());
    }

    #[test]
    fn heavy_fallback_thumbnails_wait_before_reading() {
        let stop = Control::default();
        // Normal pictures and small fallback files bypass the gate completely.
        assert!(!is_heavy_thumb("photo.jpg", Some(200 << 20)));
        assert!(!is_heavy_thumb("small.tga", Some(1 << 20)));
        assert!(is_heavy_thumb("huge.tga", Some(32 << 20)));
        assert!(is_heavy_thumb("unknown.psd", None));
        assert!(wait_heavy_thumb("photo.jpg", Some(200 << 20), &stop).unwrap().is_none());

        // Only MOST_HEAVY_THUMBS large fallback thumbnails are admitted at once, and cancelled waiters leave cleanly.
        let one = wait_heavy_thumb("a.tga", Some(64 << 20), &stop).unwrap().expect("first permit");
        let two = wait_heavy_thumb("b.psd", Some(64 << 20), &stop).unwrap().expect("second permit");
        let cancelled = Control::default();
        cancelled.cancel();
        assert!(wait_heavy_thumb("c.tga", Some(64 << 20), &cancelled).is_err());
        drop((one, two));
        assert!(wait_heavy_thumb("c.tga", Some(64 << 20), &stop).unwrap().is_some());
    }
}
