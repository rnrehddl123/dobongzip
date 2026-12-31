//! Makes files of another format out of files in a folder. So far these are pictures. Windows does all of the work, except that it cannot
//! write WebP. That is left to ffmpeg, which only gets to see the pixels.
//!
//! A new file lies next to the one it comes from, which is only ever read. Nothing that is there already is replaced, and nothing in here is
//! written down anywhere.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::SystemTime;

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::{names, Control};
use windows::Win32::Foundation::E_OUTOFMEMORY;

use crate::decode::tiff_pages;
use crate::ffmpeg::{self, Worker};
use crate::gfx::{self, Pixels};
use crate::imageinfo::{small, Found};
use crate::keep::Unfinished;
use crate::stills::{self, Help};
use crate::stream::HEARS_AFTER;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoFormat {
    Jpg,
    Png,
    /// Only with ffmpeg.
    Webp,
}

impl PhotoFormat {
    pub const ALL: [PhotoFormat; 3] = [PhotoFormat::Jpg, PhotoFormat::Png, PhotoFormat::Webp];

    pub fn label(self) -> &'static str {
        match self {
            PhotoFormat::Jpg => "JPG",
            PhotoFormat::Png => "PNG",
            PhotoFormat::Webp => "WebP",
        }
    }

    /// Whether Windows cannot write it by itself.
    pub fn needs_ffmpeg(self) -> bool {
        self == PhotoFormat::Webp
    }

    fn extension(self) -> &'static str {
        match self {
            PhotoFormat::Jpg => "jpg",
            PhotoFormat::Png => "png",
            PhotoFormat::Webp => "webp",
        }
    }

    /// Whether a file with this name has the format already.
    pub fn is_format_of(self, name: &str) -> bool {
        let extension = names::extension(name);
        match self {
            PhotoFormat::Jpg => ["jpg", "jpeg", "jpe", "jfif"].contains(&extension.as_str()),
            PhotoFormat::Png | PhotoFormat::Webp => extension == self.extension(),
        }
    }
}

/// What is to become of the pictures.
#[derive(Clone, Debug, PartialEq)]
pub struct PhotoPlan {
    pub format: PhotoFormat,
    /// From 0 to 1. Only for formats that leave something out.
    pub quality: f32,
    /// Where ffmpeg is. Only for formats that need it.
    pub ffmpeg: Option<PathBuf>,
}

impl PhotoPlan {
    /// With the ffmpeg that is found without asking the settings. See [`PhotoPlan::with_ffmpeg`] for another one.
    pub fn new(format: PhotoFormat) -> PhotoPlan {
        let quality = if format == PhotoFormat::Webp { 0.85 } else { 0.9 };
        PhotoPlan { format, quality, ffmpeg: format.needs_ffmpeg().then(|| ffmpeg::find(None)).flatten() }
    }

    pub fn with_ffmpeg(self, ffmpeg: Option<PathBuf>) -> PhotoPlan {
        PhotoPlan { ffmpeg, ..self }
    }

    fn encode(&self, pixels: &Pixels, stop: &Control) -> Result<Vec<u8>, String> {
        /// The format itself has room for a few more, but Windows does not write them.
        const LONGEST_JPG: u32 = 65_500;
        /// This is all that fits into the format.
        const LONGEST_WEBP: u32 = 16_383;
        let longest = pixels.width.max(pixels.height);
        let file = match self.format {
            PhotoFormat::Jpg if longest > LONGEST_JPG => {
                return Err(tr("JPG로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for a JPG file. Try PNG instead.").into());
            }
            PhotoFormat::Webp if longest > LONGEST_WEBP => {
                return Err(tr("WebP로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for a WebP file. Try PNG instead.").into());
            }
            PhotoFormat::Webp => {
                let tool = self.ffmpeg.as_deref().ok_or(tr("WebP로 변환하려면 FFmpeg가 필요합니다.", "FFmpeg is needed to convert to WebP."))?;
                return webp(tool, pixels, self.quality, stop);
            }
            PhotoFormat::Jpg => gfx::jpeg(pixels, self.quality),
            PhotoFormat::Png => gfx::png(pixels),
        };
        file.map_err(|e| if e.code() == E_OUTOFMEMORY { no_memory() } else { e.message() })
    }
}

/// Lets ffmpeg make the file. It hears nothing but the size of the picture, and hands over what it has made without writing it anywhere.
/// Whoever stops it does not have to wait for its end.
fn webp(tool: &Path, pixels: &Pixels, quality: f32, stop: &Control) -> Result<Vec<u8>, String> {
    /// What it says if something goes wrong is not any longer.
    const MOST_SAID: u64 = 16 << 10;
    let failed = || tr("FFmpeg가 WebP 파일을 만들지 못했습니다.", "FFmpeg could not make the WebP file.").to_string();
    let mut command = ffmpeg::quiet(tool);
    command.args(["-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{}x{}", pixels.width, pixels.height), "-i", "pipe:0"]);
    command.args(["-frames:v", "1", "-c:v", "libwebp", "-quality", &format!("{:.0}", quality * 100.0), "-f", "webp", "pipe:1"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    std::thread::scope(|scope| {
        // It ends with this closure, whatever happens in here. Then the pipes break, and nobody waits for the threads for long.
        let mut worker = Worker::start(command).map_err(|_| tr("FFmpeg를 실행하지 못했습니다.", "Could not start FFmpeg."))?;
        let (Some(input), Some(mut output), Some(complaints)) = (worker.child.stdin.take(), worker.child.stdout.take(), worker.child.stderr.take()) else { return Err(failed()) };
        let writer = scope.spawn(move || write_straight(input, pixels));
        let listener = scope.spawn(move || {
            let (mut said, mut complaints) = (Vec::new(), complaints);
            let _ = complaints.by_ref().take(MOST_SAID).read_to_end(&mut said);
            // It would stand still if nobody listened to the rest.
            let _ = io::copy(&mut complaints, &mut io::sink());
            said
        });
        let (sender, receiver) = channel();
        scope.spawn(move || {
            let mut file = Vec::new();
            let _ = sender.send(output.read_to_end(&mut file).map(|_| file));
        });
        let file = loop {
            if stop.is_cancelled() {
                return Err(failed());
            }
            match receiver.recv_timeout(HEARS_AFTER) {
                Ok(file) => break file.map_err(|_| failed())?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(failed()),
            }
        };
        let has_ended_well = worker.child.wait().is_ok_and(|status| status.success());
        drop(worker);
        let has_seen_all = writer.join().is_ok_and(|written| written.is_ok());
        if has_ended_well && has_seen_all && is_whole_webp(&file) {
            return Ok(file);
        }
        let said = String::from_utf8_lossy(&listener.join().unwrap_or_default()).to_lowercase();
        Err(match () {
            _ if said.contains("unknown encoder") => tr("이 FFmpeg에는 WebP를 만드는 기능이 없습니다.", "This FFmpeg cannot make WebP files.").into(),
            _ if said.contains("cannot allocate memory") => no_memory(),
            _ => failed(),
        })
    })
}

/// Here, colors are darker the more transparent they are. In files they are not, so that is taken back on the way.
fn write_straight(mut to: impl Write, pixels: &Pixels) -> io::Result<()> {
    /// A multiple of the four bytes that a pixel has.
    const PART: usize = 256 << 10;
    let mut part = Vec::with_capacity(PART);
    for piece in pixels.data.chunks(PART) {
        part.clear();
        part.extend_from_slice(piece);
        for pixel in part.as_chunks_mut::<4>().0 {
            let alpha = pixel[3] as u32;
            if (1..255).contains(&alpha) {
                pixel[..3].iter_mut().for_each(|color| *color = ((*color as u32 * 255 + alpha / 2) / alpha).min(255) as u8);
            }
        }
        to.write_all(&part)?;
    }
    Ok(())
}

/// It says at its beginning how long it is.
fn is_whole_webp(file: &[u8]) -> bool {
    file.starts_with(b"RIFF") && file.get(8..12) == Some(b"WEBP") && small(file, 4, 4).is_some_and(|length| length + 8 == file.len())
}

/// Whether there is more than one picture in a GIF file. It is read, but only as far as the second one, so this is nothing for every frame.
pub fn is_animated_gif(path: &Path) -> bool {
    /// If the second one is not over by then, nobody finds out here. Whoever converts the file reads all of it and does.
    const MOST: usize = 16 << 20;
    let Ok(file) = File::open(path) else { return false };
    let (mut data, mut wanted) = (Vec::new(), 256 << 10);
    loop {
        if (&file).take((wanted - data.len()) as u64).read_to_end(&mut data).is_err() {
            return false;
        }
        // Many files of other kinds are called like that.
        if !data.starts_with(b"GIF8") {
            return false;
        }
        if Found::read(&data).frames.is_some() {
            return true;
        }
        if data.len() < wanted || wanted >= MOST {
            return false;
        }
        wanted *= 4;
    }
}

/// Whether all of these are GIF files by their names and one of the first few is animated.
pub fn are_animated_gifs(paths: &[PathBuf]) -> bool {
    /// Whoever has chosen thousands of them does not want to wait for an answer.
    const FEW: usize = 32;
    paths.iter().all(|path| names::extension(&path.to_string_lossy()) == "gif") && paths.iter().take(FEW).any(|path| is_animated_gif(path))
}

/// What has become of one file.
#[derive(Clone, Debug, PartialEq)]
pub enum Converted {
    /// Where the new one is.
    Done(PathBuf),
    /// It has this format already.
    Same,
    /// With the reason.
    Failed(String),
    /// Somebody has stopped it, and nothing is left of it.
    Stopped,
}

/// How far the work has come, and how to stop it.
#[derive(Default)]
pub struct Progress {
    pub control: Control,
    pub done: AtomicUsize,
}

/// What has become of all of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConvertOutcome {
    /// The new files.
    pub converted: Vec<PathBuf>,
    /// How many had the format already.
    pub skipped: usize,
    /// Names with reasons.
    pub failed: Vec<(String, String)>,
    /// Somebody has stopped it before all of them had their turn.
    pub was_stopped: bool,
}

/// One after the other, because a single one may need a lot of memory. Only for threads with an [`crate::decode::ImagingThread`].
pub fn convert_photos(sources: &[PathBuf], plan: &PhotoPlan, progress: &Progress) -> ConvertOutcome {
    let mut outcome = ConvertOutcome::default();
    for source in sources {
        match convert_photo(source, plan, &progress.control) {
            Converted::Done(path) => outcome.converted.push(path),
            Converted::Same => outcome.skipped += 1,
            Converted::Failed(reason) => outcome.failed.push((name_of(source), reason)),
            Converted::Stopped => {
                outcome.was_stopped = true;
                break;
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    outcome
}

pub fn convert_photo(source: &Path, plan: &PhotoPlan, stop: &Control) -> Converted {
    if stop.is_cancelled() {
        return Converted::Stopped;
    }
    let name = name_of(source);
    if plan.format.is_format_of(&name) {
        return Converted::Same;
    }
    let result = make(source, &name, plan, stop);
    // Whatever breaks off because of that is not the fault of the picture.
    match result {
        Ok(Some(path)) => Converted::Done(path),
        Ok(None) => Converted::Stopped,
        Err(_) if stop.is_cancelled() => Converted::Stopped,
        Err(reason) => Converted::Failed(reason),
    }
}

pub fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn no_memory() -> String {
    tr("메모리가 부족합니다.", "There is not enough memory.").into()
}

/// `Ok(None)` if somebody has stopped it.
fn make(source: &Path, name: &str, plan: &PhotoPlan, stop: &Control) -> Result<Option<PathBuf>, String> {
    let (data, date) = read(source).map_err(|e| if e.kind() == io::ErrorKind::OutOfMemory { no_memory() } else { os_message(&e) })?;
    let pixels = pixels_of(&data, name, stop)?;
    // They may take as much memory again as the pixels do.
    drop(data);
    if stop.is_cancelled() {
        return Ok(None);
    }
    let file = plan.encode(&pixels, stop)?;
    drop(pixels);
    if stop.is_cancelled() {
        return Ok(None);
    }
    let folder = source.parent().unwrap_or(Path::new("."));
    // It only gets its name when it is complete. Until then, it goes away with whatever goes wrong.
    let unfinished = Unfinished::write(folder, date, &file).map_err(|e| os_message(&e))?;
    if stop.is_cancelled() {
        return Ok(None);
    }
    let name = format!("{}.{}", names::split_extension(name).0, plan.format.extension());
    unfinished.finish(folder, &name).map(Some).map_err(|e| e.to_string())
}

/// All of a file, and when it was changed for the last time.
fn read(source: &Path) -> io::Result<(Vec<u8>, Option<SystemTime>)> {
    let mut file = File::open(source)?;
    let about = file.metadata()?;
    let mut data = Vec::new();
    data.try_reserve_exact(usize::try_from(about.len()).unwrap_or(usize::MAX))?;
    file.read_to_end(&mut data)?;
    Ok((data, about.modified().ok()))
}

/// Nothing may be missing from the picture without anybody knowing, or the original might be deleted afterwards.
fn pixels_of(data: &[u8], name: &str, stop: &Control) -> Result<Pixels, String> {
    if let Some(reason) = why_not_one(data, name) {
        return Err(reason.into());
    }
    match stills::all_pixels(data, name, stop) {
        Ok(Some(pixels)) => Ok(pixels),
        Ok(None) => Err(tr("사진이 너무 커서 원래 크기 그대로 변환할 수 없습니다.", "The picture is too large to be converted at its full size.").into()),
        Err(e) if e.code() == E_OUTOFMEMORY => Err(no_memory()),
        Err(_) if stills::is_helped(name) && !Help::default().has_tool() => {
            Err(tr("이 컴퓨터의 Windows가 읽지 못하는 형식입니다. FFmpeg가 있어야 변환할 수 있습니다.", "Windows cannot read this format on this computer. FFmpeg is needed to convert it.").into())
        }
        Err(_) => Err(tr("사진을 읽지 못했습니다. 손상되었거나 지원하지 않는 형식입니다.", "Could not read the picture. It is damaged or its format is not supported.").into()),
    }
}

/// Why a single picture would not be all that is in the file. This is found out before anything is decoded. Photos of phones may have
/// something next to the picture as well, but nobody would miss that.
fn why_not_one(data: &[u8], name: &str) -> Option<&'static str> {
    /// Without the part of Windows that knows these, it takes the small preview in them for the photo.
    const CAMERAS: [&str; 6] = ["cr2", "nef", "arw", "dng", "orf", "rw2"];
    if Found::read(data).frames.is_some() {
        return Some(tr("움직이는 그림은 변환할 수 없습니다.", "Animated pictures cannot be converted."));
    }
    let pages = tiff_pages(data)?;
    if CAMERAS.contains(&names::extension(name).as_str()) {
        return Some(tr("이 컴퓨터의 Windows가 이 카메라의 원본 사진을 읽지 못합니다.", "Windows cannot read raw photos of this camera on this computer."));
    }
    (pages > 1).then(|| tr("여러 쪽으로 된 그림은 변환할 수 없습니다.", "Pictures with several pages cannot be converted."))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::Duration;

    use crate::decode::tests::bitmap;
    use crate::decode::{decode_exactly, size_of, ImagingThread};
    use crate::loader::Detail;
    use crate::stream::tests::Folder;

    /// Red on the left. On the right there is nothing at all, and half of a blue below that.
    fn sample(width: u32, height: u32) -> Vec<u8> {
        let pixel = |i: u32| match (i % width * 2 < width, i / width * 2 < height) {
            (true, _) => [0, 0, 255, 255],
            (_, true) => [0; 4],
            (_, false) => [128, 0, 0, 128],
        };
        gfx::png(&Pixels { width, height, data: (0..width * height).flat_map(pixel).collect() }).unwrap()
    }

    fn see(path: &Path) -> Pixels {
        decode_exactly(&std::fs::read(path).unwrap(), Detail::Full).unwrap().frames.swap_remove(0).0
    }

    fn near(pixels: &Pixels, x: u32, y: u32, wanted: [u8; 4]) {
        let at = &pixels.data[((y * pixels.width + x) * 4) as usize..][..4];
        assert!(at.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 8), "{at:?} instead of {wanted:?}");
    }

    fn names_in(folder: &Folder) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&folder.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn to(format: PhotoFormat, source: &Path) -> Converted {
        convert_photo(source, &PhotoPlan::new(format), &Control::default())
    }

    fn to_webp(source: &Path, ffmpeg: Option<PathBuf>) -> Converted {
        convert_photo(source, &PhotoPlan::new(PhotoFormat::Webp).with_ffmpeg(ffmpeg), &Control::default())
    }

    fn failure(converted: Converted) -> String {
        if let Converted::Failed(reason) = converted { reason } else { panic!("{converted:?}") }
    }

    /// A picture in gray with 8 x 8 pixels on each of its pages.
    fn tiff(pages: u32) -> Vec<u8> {
        const LENGTH: u32 = 2 + 9 * 12 + 4;
        let mut file = b"II*\0\x08\0\0\0".to_vec();
        let pixels = 8 + pages * LENGTH;
        for page in 1..=pages {
            file.extend([9, 0]);
            for (tag, value) in [(256u16, 8u32), (257, 8), (258, 8), (259, 1), (262, 1), (273, pixels), (277, 1), (278, 8), (279, 64)] {
                file.extend([&tag.to_le_bytes()[..], &[4, 0, 1, 0, 0, 0], &value.to_le_bytes()].concat());
            }
            file.extend((if page < pages { 8 + page * LENGTH } else { 0 }).to_le_bytes());
        }
        file.extend([90; 64]);
        file
    }

    /// One pixel that changes its color as many times as asked for.
    pub fn gif(frames: usize) -> Vec<u8> {
        let mut file = b"GIF89a\x01\0\x01\0\x80\0\0\xFF\0\0\0\xFF\0".to_vec();
        (0..frames).for_each(|_| file.extend(b"\x21\xF9\x04\x04\x14\0\0\0\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0"));
        file.push(0x3B);
        file
    }

    #[test]
    fn transparent_pictures_lie_on_white_paper() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-jpg");
        let (png, original) = (folder.0.join("도봉산.가을.PNG"), sample(64, 48));
        std::fs::write(&png, &original).unwrap();
        let old = SystemTime::now() - Duration::from_secs(1_000_000);
        File::options().write(true).open(&png).unwrap().set_modified(old).unwrap();
        let date = png.metadata().unwrap().modified().unwrap();

        let jpg = folder.0.join("도봉산.가을.jpg");
        assert_eq!(to(PhotoFormat::Jpg, &png), Converted::Done(jpg.clone()));
        let data = std::fs::read(&jpg).unwrap();
        assert!(data.starts_with(b"\xFF\xD8\xFF") && data.ends_with(b"\xFF\xD9"));
        assert_eq!((size_of(&data), jpg.metadata().unwrap().modified().unwrap()), (Some((64, 48)), date));
        let seen = see(&jpg);
        near(&seen, 10, 24, [0, 0, 255, 255]);
        near(&seen, 54, 8, [255; 4]);
        near(&seen, 54, 40, [255, 127, 127, 255]);
        // The original is what it was, and nothing else has been left behind.
        assert_eq!((std::fs::read(&png).unwrap(), png.metadata().unwrap().modified().unwrap()), (original, date));
        assert_eq!(names_in(&folder), ["도봉산.가을.PNG", "도봉산.가을.jpg"]);
    }

    #[test]
    fn a_png_has_the_very_same_pixels() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-png");
        let pixels = Pixels { width: 50, height: 30, data: (0..50 * 30).flat_map(|i| [i as u8, 90, (i / 9) as u8, 255]).collect() };
        let jpg = folder.write("a.jpeg", gfx::jpeg(&pixels, 0.9).unwrap());
        let png = folder.0.join("a.png");
        assert_eq!(to(PhotoFormat::Png, &jpg), Converted::Done(png.clone()));
        let data = std::fs::read(&png).unwrap();
        assert!(data.starts_with(b"\x89PNG\r\n\x1A\n") && size_of(&data) == Some((50, 30)));
        assert!(see(&png).data == see(&jpg).data);
    }

    #[test]
    fn nothing_is_converted_twice_or_replaced() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-names");
        let png = folder.write("photo.png", sample(20, 20));
        let taken = folder.write("photo.jpg", "mine");
        for name in ["photo.jpg", "a.JPEG", "b.jfif", "c.jpe"] {
            assert_eq!(to(PhotoFormat::Jpg, &folder.0.join(name)), Converted::Same, "{name}");
        }
        assert_eq!(to(PhotoFormat::Png, &png), Converted::Same);
        for number in [2, 3] {
            assert_eq!(to(PhotoFormat::Jpg, &png), Converted::Done(folder.0.join(format!("photo ({number}).jpg"))));
        }
        assert_eq!(std::fs::read(taken).unwrap(), b"mine");
        assert_eq!(names_in(&folder), ["photo (2).jpg", "photo (3).jpg", "photo.jpg", "photo.png"]);
    }

    #[test]
    fn what_is_more_than_one_picture_stays_as_it_is() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-several");
        let write = |name: &str, data: Vec<u8>| folder.write(name, data);
        for format in PhotoFormat::ALL {
            // The last one breaks off in the middle, which does not make it a still picture.
            for data in [gif(2), gif(3)[..80].to_vec()] {
                assert_eq!(failure(to(format, &write("moving.gif", data))), "움직이는 그림은 변환할 수 없습니다.");
            }
            assert_eq!(failure(to(format, &write("pages.tif", tiff(2)))), "여러 쪽으로 된 그림은 변환할 수 없습니다.");
            assert_eq!(failure(to(format, &write("camera.NEF", tiff(1)))), "이 컴퓨터의 Windows가 이 카메라의 원본 사진을 읽지 못합니다.");
        }
        assert_eq!(names_in(&folder), ["camera.NEF", "moving.gif", "pages.tif"]);
        for (name, data) in [("still.gif", gif(1)), ("page.tif", tiff(1))] {
            assert!(matches!(to(PhotoFormat::Png, &write(name, data)), Converted::Done(_)), "{name}");
        }
    }

    #[test]
    fn whatever_cannot_be_converted_has_a_reason() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-reasons");
        // Only the beginning of the first one, which is enough to know how large it is.
        let large = folder.write("large.bmp", &bitmap(17_000, 17_000)[..62]);
        let (long, broken) = (folder.write("long.bmp", bitmap(4, 65_501)), folder.write("broken.webp", "nothing"));
        let before = names_in(&folder);
        assert!(failure(to(PhotoFormat::Png, &large)).starts_with("사진이 너무 커서"));
        assert!(failure(to(PhotoFormat::Jpg, &long)).starts_with("JPG로 저장하기에는"));
        assert!(failure(to(PhotoFormat::Jpg, &broken)).starts_with("사진을 읽지 못했습니다"));
        assert!(!failure(to(PhotoFormat::Jpg, &folder.0.join("gone.png"))).is_empty());
        assert_eq!(names_in(&folder), before);
        // As long as a JPEG can be.
        let longest = folder.write("longest.bmp", bitmap(4, 65_500));
        let jpg = match to(PhotoFormat::Jpg, &longest) {
            Converted::Done(jpg) => jpg,
            other => panic!("{other:?}"),
        };
        assert_eq!(size_of(&std::fs::read(jpg).unwrap()), Some((4, 65_500)));
        assert!(matches!(to(PhotoFormat::Png, &long), Converted::Done(_)));
    }

    /// Windows does not know this one. Without ffmpeg on this computer, that is what is said.
    #[test]
    fn ffmpeg_helps_if_it_is_there() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-ffmpeg");
        let tga = folder.write("a.tga", crate::stills::tests::targa(64, 48, [0, 0, 255, 128]));
        match to(PhotoFormat::Jpg, &tga) {
            Converted::Done(jpg) => near(&see(&jpg), 30, 20, [127, 127, 255, 255]),
            other => assert!(!Help::default().has_tool() && failure(other).contains("FFmpeg")),
        }
    }

    #[test]
    fn colors_are_as_bright_in_files_as_they_were() {
        let write = |data: Vec<u8>| {
            let mut file = Vec::new();
            write_straight(&mut file, &Pixels { width: data.len() as u32 / 4, height: 1, data }).unwrap();
            file
        };
        assert_eq!(write(vec![128, 0, 64, 128, 9, 8, 7, 255, 0, 0, 0, 0, 1, 0, 0, 1]), [255, 0, 128, 128, 9, 8, 7, 255, 0, 0, 0, 0, 255, 0, 0, 1]);
        // More than goes into one part.
        let long = write([100, 0, 0, 100].repeat(200_000));
        assert!(long.len() == 800_000 && long.chunks(4).all(|pixel| pixel == [255, 0, 0, 100]));
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn webp_keeps_what_is_transparent() {
        let _imaging = ImagingThread::new();
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("convert-webp");
        let png = folder.write("도봉산.가을.png", sample(64, 48));
        let old = SystemTime::now() - Duration::from_secs(1_000_000);
        File::options().write(true).open(&png).unwrap().set_modified(old).unwrap();
        let webp = folder.0.join("도봉산.가을.webp");
        assert_eq!(to_webp(&png, Some(tool.clone())), Converted::Done(webp.clone()));
        let data = std::fs::read(&webp).unwrap();
        assert!(data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" && is_whole_webp(&data) && !is_whole_webp(&data[..data.len() - 1]));
        assert_eq!((size_of(&data), webp.metadata().unwrap().modified().unwrap()), (Some((64, 48)), png.metadata().unwrap().modified().unwrap()));
        let seen = see(&webp);
        for (x, y, wanted) in [(10, 24, [0, 0, 255, 255]), (54, 8, [0; 4]), (54, 40, [128, 0, 0, 128])] {
            near(&seen, x, y, wanted);
        }
        // It has this format now, and the next one gets another name.
        assert_eq!(to_webp(&webp, Some(tool.clone())), Converted::Same);
        assert_eq!(to_webp(&png, Some(tool.clone())), Converted::Done(folder.0.join("도봉산.가을 (2).webp")));

        // As long as it can be, and one more.
        let (longest, longer) = (folder.write("a.bmp", bitmap(4, 16_383)), folder.write("b.bmp", bitmap(4, 16_384)));
        assert!(matches!(to_webp(&longest, Some(tool.clone())), Converted::Done(_)));
        assert!(failure(to_webp(&longer, Some(tool))).starts_with("WebP로 저장하기에는"));
        assert_eq!(names_in(&folder), ["a.bmp", "a.webp", "b.bmp", "도봉산.가을 (2).webp", "도봉산.가을.png", "도봉산.가을.webp"]);
    }

    #[test]
    fn without_ffmpeg_there_is_no_webp() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-no-webp");
        let png = folder.write("a.png", sample(20, 20));
        assert_eq!(failure(to_webp(&png, None)), "WebP로 변환하려면 FFmpeg가 필요합니다.");
        assert_eq!(failure(to_webp(&png, Some(folder.0.join("gone.exe")))), "FFmpeg를 실행하지 못했습니다.");
        // Something else that is called like that. It ends without having made anything.
        let other = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\where.exe");
        assert_eq!(failure(to_webp(&png, Some(other))), "FFmpeg가 WebP 파일을 만들지 못했습니다.");
        assert_eq!(names_in(&folder), ["a.png"]);
        // The others do not look for it.
        assert!([PhotoFormat::Jpg, PhotoFormat::Png].iter().all(|format| PhotoPlan::new(*format).ffmpeg.is_none()));
    }

    /// Whoever stops it does not wait until a large one is ready.
    #[test]
    fn webp_can_be_stopped_in_the_middle() {
        let _imaging = ImagingThread::new();
        let Some(tool) = ffmpeg::find(None) else { return };
        let noise = |i: u32| (i.wrapping_mul(2_654_435_761) >> 13) as u8 | 1;
        let pixels = Pixels { width: 8000, height: 6000, data: (0..8000 * 6000 * 4).map(|i| if i % 4 == 3 { 255 } else { noise(i) }).collect() };
        let (stop, since) = (Control::default(), std::time::Instant::now());
        let stopped = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(400));
                stop.cancel();
                std::time::Instant::now()
            });
            webp(&tool, &pixels, 0.85, &stop).is_err()
        });
        let took = since.elapsed();
        assert!(stopped && took < Duration::from_secs(3), "{took:?}");
    }

    #[test]
    fn animated_pictures_are_told_from_still_ones() {
        let folder = Folder::new("convert-gif");
        let (still, moving) = (folder.write("still.gif", gif(1)), folder.write("moving.GIF", gif(2)));
        assert!(!is_animated_gif(&still) && is_animated_gif(&moving) && !is_animated_gif(&folder.0.join("gone.gif")));
        assert!(!is_animated_gif(&folder.write("text.gif", "x")) && !is_animated_gif(&folder.write("empty.gif", "")));
        // The second picture comes after much else, which is more than what is read at first.
        let mut long = gif(1);
        long.pop();
        (0..200).for_each(|_| {
            long.extend(b"\x21\xFE");
            (0..10).for_each(|_| long.extend([&[255][..], &[b'a'; 255]].concat()));
            long.push(0);
        });
        assert!(long.len() > 256 << 10 && !is_animated_gif(&folder.write("long.gif", &long)));
        long.extend(&gif(2)[19..]);
        assert!(is_animated_gif(&folder.write("late.gif", &long)));

        let photo = folder.write("a.png", sample(4, 4));
        let are = |paths: &[&PathBuf]| are_animated_gifs(&paths.iter().map(|path| path.to_path_buf()).collect::<Vec<_>>());
        assert!(are(&[&moving]) && are(&[&still, &moving]));
        assert!(!are(&[]) && !are(&[&still]) && !are(&[&moving, &photo]) && !are(&[&photo]));
    }

    #[test]
    fn all_of_them_have_their_turn() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-all");
        let sources = [folder.write("a.png", sample(9, 9)), folder.write("b.jpg", "x"), folder.write("c.webp", "x"), folder.write("d.bmp", bitmap(9, 9))];
        let progress = Progress::default();
        let outcome = convert_photos(&sources, &PhotoPlan::new(PhotoFormat::Jpg), &progress);
        assert_eq!((outcome.converted, outcome.skipped, outcome.was_stopped), (vec![folder.0.join("a.jpg"), folder.0.join("d.jpg")], 1, false));
        assert_eq!((outcome.failed.len(), outcome.failed[0].0.as_str(), progress.done.into_inner()), (1, "c.webp", 4));
    }

    #[test]
    fn nothing_is_left_of_what_was_stopped() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-stop");
        let sources: Vec<PathBuf> = (0..40).map(|i| folder.write(&format!("{i:02}.png"), sample(900, 700))).collect();
        let stopped = Progress::default();
        stopped.control.cancel();
        let outcome = convert_photos(&sources, &PhotoPlan::new(PhotoFormat::Jpg), &stopped);
        assert_eq!((outcome, names_in(&folder).len()), (ConvertOutcome { was_stopped: true, ..Default::default() }, 40));

        // In the middle of the work, wherever that may be.
        let progress = Progress::default();
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                while progress.done.load(Ordering::Relaxed) < 2 {
                    std::thread::yield_now();
                }
                progress.control.cancel();
            });
            convert_photos(&sources, &PhotoPlan::new(PhotoFormat::Jpg), &progress)
        });
        let names = names_in(&folder);
        assert!(outcome.was_stopped && outcome.failed.is_empty() && (2..40).contains(&outcome.converted.len()), "{outcome:?}");
        assert!(names.len() == 40 + outcome.converted.len() && !names.iter().any(|name| name.starts_with("~dz-")), "{names:?}");
        assert!(outcome.converted.iter().all(|path| see(path).width == 900));
    }

    /// Somebody else has written half of a file, or it could not get its name.
    #[test]
    fn a_file_without_a_name_goes_away() {
        let folder = Folder::new("convert-unfinished");
        drop(Unfinished::write(&folder.0, None, b"x").unwrap());
        assert!(names_in(&folder).is_empty());
        assert!(Unfinished::write(&folder.0, None, b"x").unwrap().finish(&folder.0, "a?.jpg").is_err());
        assert!(names_in(&folder).is_empty());
    }
}
