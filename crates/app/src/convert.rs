//! Makes files of another format out of files in a folder. So far these are pictures, and Windows does all of the work.
//!
//! A new file lies next to the one it comes from, which is only ever read. Nothing that is there already is replaced, and nothing in here is
//! written down anywhere.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::{names, Control};
use windows::Win32::Foundation::E_OUTOFMEMORY;

use crate::decode::tiff_pages;
use crate::gfx::{self, Pixels};
use crate::imageinfo::Found;
use crate::keep::Unfinished;
use crate::stills::{self, Help};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoFormat {
    Jpg,
    Png,
}

impl PhotoFormat {
    pub const ALL: [PhotoFormat; 2] = [PhotoFormat::Jpg, PhotoFormat::Png];

    pub fn label(self) -> &'static str {
        match self {
            PhotoFormat::Jpg => "JPG",
            PhotoFormat::Png => "PNG",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            PhotoFormat::Jpg => "jpg",
            PhotoFormat::Png => "png",
        }
    }

    /// Whether a file with this name has the format already.
    pub fn is_format_of(self, name: &str) -> bool {
        let extension = names::extension(name);
        match self {
            PhotoFormat::Jpg => ["jpg", "jpeg", "jpe", "jfif"].contains(&extension.as_str()),
            PhotoFormat::Png => extension == "png",
        }
    }
}

/// What is to become of the pictures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhotoPlan {
    pub format: PhotoFormat,
    /// From 0 to 1. Only for formats that leave something out.
    pub quality: f32,
}

impl PhotoPlan {
    pub fn new(format: PhotoFormat) -> PhotoPlan {
        PhotoPlan { format, quality: 0.9 }
    }

    fn encode(&self, pixels: &Pixels) -> Result<Vec<u8>, String> {
        /// The format itself has room for a few more, but Windows does not write them.
        const LONGEST_JPG: u32 = 65_500;
        if self.format == PhotoFormat::Jpg && pixels.width.max(pixels.height) > LONGEST_JPG {
            return Err(tr("JPG로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for a JPG file. Try PNG instead.").into());
        }
        let file = match self.format {
            PhotoFormat::Jpg => gfx::jpeg(pixels, self.quality),
            PhotoFormat::Png => gfx::png(pixels),
        };
        file.map_err(|e| if e.code() == E_OUTOFMEMORY { no_memory() } else { e.message() })
    }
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
    let file = plan.encode(&pixels)?;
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
mod tests {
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
    fn gif(frames: usize) -> Vec<u8> {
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
