//! Makes files of another format out of files in a folder. So far these are pictures. Windows does all of the work, except that it cannot
//! write WebP and AVIF. That is left to ffmpeg, which only gets to see the pixels.
//!
//! A new file lies next to the one it comes from, or in a folder that somebody has chosen. The original is only ever read, also if it is in
//! an archive. Nothing that is there already is replaced, and nothing in here is written down anywhere.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dz_engine::error::os_message;
use dz_engine::lang::{tr, Text};
use dz_engine::{names, trf, Control};
use windows::Win32::Foundation::E_OUTOFMEMORY;

use crate::decode::{resize_pixels, tiff_pages};
use crate::ffmpeg::{self, Worker};
use crate::gfx::{self, Pixels};
use crate::imageinfo::{small, Found};
use crate::keep::Unfinished;
use crate::session::Session;
use crate::stills::{self, Help};
use crate::store::{Bytes, Store};
use crate::stream::HEARS_AFTER;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoFormat {
    Jpg,
    Png,
    /// Only with ffmpeg.
    Webp,
    /// The same.
    Avif,
}

impl PhotoFormat {
    pub const ALL: [PhotoFormat; 4] = [PhotoFormat::Jpg, PhotoFormat::Png, PhotoFormat::Webp, PhotoFormat::Avif];

    pub fn label(self) -> &'static str {
        match self {
            PhotoFormat::Jpg => "JPG",
            PhotoFormat::Png => "PNG",
            PhotoFormat::Webp => "WebP",
            PhotoFormat::Avif => "AVIF",
        }
    }

    /// Whether Windows cannot write it by itself.
    pub fn needs_ffmpeg(self) -> bool {
        matches!(self, PhotoFormat::Webp | PhotoFormat::Avif)
    }

    /// Whether it leaves something out to become smaller.
    pub fn is_lossy(self) -> bool {
        self != PhotoFormat::Png
    }

    pub fn extension(self) -> &'static str {
        match self {
            PhotoFormat::Jpg => "jpg",
            PhotoFormat::Png => "png",
            PhotoFormat::Webp => "webp",
            PhotoFormat::Avif => "avif",
        }
    }

    /// Whether a file with this name has the format already.
    pub fn is_format_of(self, name: &str) -> bool {
        let extension = names::extension(name);
        match self {
            PhotoFormat::Jpg => ["jpg", "jpeg", "jpe", "jfif"].contains(&extension.as_str()),
            PhotoFormat::Png | PhotoFormat::Webp | PhotoFormat::Avif => extension == self.extension(),
        }
    }
}

/// How little is left out. Only for formats that leave something out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PhotoQuality {
    Best,
    #[default]
    Good,
    Usual,
    Small,
}

impl PhotoQuality {
    pub const ALL: [PhotoQuality; 4] = [PhotoQuality::Best, PhotoQuality::Good, PhotoQuality::Usual, PhotoQuality::Small];

    pub fn percent(self) -> u32 {
        match self {
            PhotoQuality::Best => 95,
            PhotoQuality::Good => 90,
            PhotoQuality::Usual => 80,
            PhotoQuality::Small => 65,
        }
    }

    pub fn label(self) -> Text {
        match self {
            PhotoQuality::Best => Text("최고 (95%)", "Best (95%)"),
            PhotoQuality::Good => Text("좋게 (90%)", "Good (90%)"),
            PhotoQuality::Usual => Text("보통 (80%)", "Fair (80%)"),
            PhotoQuality::Small => Text("작게 (65%)", "Small (65%)"),
        }
    }
}

/// How many pixels are to be left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PhotoResize {
    #[default]
    Original,
    /// So much of its width and its height.
    Percent(u32),
    /// The longer side has no more than this. Smaller pictures stay as they are.
    Longest(u32),
}

impl PhotoResize {
    pub const ALL: [PhotoResize; 6] =
        [PhotoResize::Original, PhotoResize::Percent(75), PhotoResize::Percent(50), PhotoResize::Longest(2560), PhotoResize::Longest(1920), PhotoResize::Longest(1280)];

    pub fn label(self) -> String {
        match self {
            PhotoResize::Original => tr("원본", "Original").into(),
            PhotoResize::Percent(percent) => format!("{percent}%"),
            PhotoResize::Longest(longest) => format!("{longest}px"),
        }
    }

    pub fn size(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            PhotoResize::Percent(percent) if percent < 100 => scaled((width, height), percent as f64 / 100.0),
            PhotoResize::Longest(longest) if width.max(height) > longest => scaled((width, height), longest as f64 / width.max(height) as f64),
            _ => (width, height),
        }
    }
}

/// There is always something left.
fn scaled((width, height): (u32, u32), factor: f64) -> (u32, u32) {
    let side = |side: u32| ((side as f64 * factor).round() as u32).max(1);
    (side(width), side(height))
}

/// How large a file may be, in megabytes. Only for formats that leave something out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaxSize(pub Option<u32>);

impl MaxSize {
    pub const ALL: [MaxSize; 5] = [MaxSize(None), MaxSize(Some(10)), MaxSize(Some(8)), MaxSize(Some(5)), MaxSize(Some(2))];

    pub fn label(self) -> String {
        self.0.map_or_else(|| tr("제한 없음", "No limit").into(), |megabytes| format!("{megabytes} MB"))
    }

    /// Some count a million bytes as a megabyte and others a few more. Whoever sets a limit for what is sent to them, it is kept.
    pub fn bytes(self) -> Option<usize> {
        self.0.map(|megabytes| megabytes as usize * 1_000_000)
    }
}

/// What is to become of the pictures.
#[derive(Clone, Debug, PartialEq)]
pub struct PhotoPlan {
    pub format: PhotoFormat,
    pub quality: PhotoQuality,
    pub resize: PhotoResize,
    pub max_size: MaxSize,
    /// Where the new files go, unless that is next to each original.
    pub folder: Option<PathBuf>,
    /// Where ffmpeg is. Only for formats that need it.
    pub ffmpeg: Option<PathBuf>,
}

impl PhotoPlan {
    /// Nobody looks for ffmpeg here, because that may take a moment. See [`PhotoPlan::with_ffmpeg`].
    pub fn new(format: PhotoFormat) -> PhotoPlan {
        PhotoPlan { format, quality: PhotoQuality::default(), resize: PhotoResize::default(), max_size: MaxSize::default(), folder: None, ffmpeg: None }
    }

    pub fn with_ffmpeg(self, ffmpeg: Option<PathBuf>) -> PhotoPlan {
        PhotoPlan { ffmpeg, ..self }
    }

    /// Whether there is nothing to do for a file with this name. Whoever wants a smaller one gets it, also in the format that it has already.
    pub fn is_done_with(&self, name: &str) -> bool {
        let is_usual = !self.format.is_lossy() || self.quality == PhotoQuality::default() && self.max_size == MaxSize::default();
        self.format.is_format_of(name) && self.resize == PhotoResize::Original && is_usual
    }

    /// A file with these pixels that is as large as it may be. `None` if somebody has stopped it.
    fn encode(&self, pixels: &Pixels, stop: &Control) -> Result<Option<Vec<u8>>, String> {
        match self.max_size.bytes().filter(|_| self.format.is_lossy()) {
            Some(most) => self.encode_within(pixels, most, stop),
            None => self.encode_with(pixels, self.quality.percent(), stop).map(Some),
        }
    }

    /// As good as possible with no more than `most` bytes. The quality goes first, and the pixels only if that is not enough.
    fn encode_within(&self, pixels: &Pixels, most: usize, stop: &Control) -> Result<Option<Vec<u8>>, String> {
        /// Below that, everybody sees what is missing, and fewer pixels look better.
        const WORST: u32 = 45;
        /// Halving the way to it so often always ends there if nothing before it was small enough.
        const TRIES: usize = 5;
        /// What is left of each side from one attempt to the next.
        const STEP: f64 = 0.85;
        let wanted = self.quality.percent();
        let file = self.encode_with(pixels, wanted, stop)?;
        if file.len() <= most {
            return Ok(Some(file));
        }
        drop(file);
        let (mut low, mut high, mut best) = (WORST, wanted - 1, None);
        for _ in 0..TRIES {
            if low > high {
                break;
            }
            if stop.is_cancelled() {
                return Ok(None);
            }
            let percent = (low + high) / 2;
            let file = self.encode_with(pixels, percent, stop)?;
            if file.len() <= most {
                (low, best) = (percent + 1, Some(file));
            } else {
                high = percent - 1;
            }
        }
        if best.is_some() {
            return Ok(best);
        }
        let mut factor = STEP;
        loop {
            if stop.is_cancelled() {
                return Ok(None);
            }
            let (width, height) = scaled((pixels.width, pixels.height), factor);
            // Always out of the original, because every time takes away some of what is sharp.
            let file = self.encode_with(&resized(pixels, (width, height))?, WORST, stop)?;
            if file.len() <= most {
                return Ok(Some(file));
            }
            if (width, height) == (1, 1) {
                return Err(tr("고른 용량 이하로 줄일 수 없습니다.", "It cannot be made as small as that.").into());
            }
            factor *= STEP;
        }
    }

    fn encode_with(&self, pixels: &Pixels, percent: u32, stop: &Control) -> Result<Vec<u8>, String> {
        /// The format itself has room for a few more, but Windows does not write them.
        const LONGEST_JPG: u32 = 65_500;
        let (longest, quality) = (pixels.width.max(pixels.height), percent as f32 / 100.0);
        let file = match self.format {
            PhotoFormat::Jpg if longest > LONGEST_JPG => {
                return Err(tr("JPG로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for a JPG file. Try PNG instead.").into());
            }
            PhotoFormat::Webp if longest > LONGEST_WEBP => {
                return Err(tr("WebP로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for a WebP file. Try PNG instead.").into());
            }
            PhotoFormat::Webp => {
                let tool = self.ffmpeg.as_deref().ok_or(tr("WebP로 변환하려면 FFmpeg가 필요합니다.", "FFmpeg is needed to convert to WebP."))?;
                return webp(tool, pixels, quality, stop);
            }
            PhotoFormat::Avif if longest > LONGEST_AVIF => {
                return Err(tr("AVIF로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for an AVIF file. Try PNG instead.").into());
            }
            PhotoFormat::Avif => {
                let tool = self.ffmpeg.as_deref().ok_or(tr("AVIF로 변환하려면 FFmpeg가 필요합니다.", "FFmpeg is needed to convert to AVIF."))?;
                return avif(tool, pixels, quality, stop);
            }
            PhotoFormat::Jpg => gfx::jpeg(pixels, quality),
            PhotoFormat::Png => gfx::png(pixels),
        };
        file.map_err(reason_of)
    }
}

/// This is all that fits into a WebP file.
pub const LONGEST_WEBP: u32 = 16_383;

/// No decoder has to know longer ones. The format itself has room for more, but then only a few programs would show the file.
pub const LONGEST_AVIF: u32 = 16_384;

fn reason_of(e: windows::core::Error) -> String {
    if e.code() == E_OUTOFMEMORY { no_memory() } else { e.message() }
}

fn resized(pixels: &Pixels, (width, height): (u32, u32)) -> Result<Pixels, String> {
    resize_pixels(pixels, width, height).map_err(reason_of)
}

/// Where a picture comes from.
#[derive(Clone)]
pub enum ConvertInput {
    File(PathBuf),
    /// One that is no file of its own, such as those in archives. It is only read when it is its turn, and nothing is unpacked to the disk.
    Stored {
        store: Arc<Store>,
        /// Its number in there.
        id: u32,
        name: String,
        /// Where the new file goes, unless somebody has chosen another place.
        folder: PathBuf,
    },
}

impl From<PathBuf> for ConvertInput {
    fn from(path: PathBuf) -> ConvertInput {
        ConvertInput::File(path)
    }
}

impl ConvertInput {
    pub fn name(&self) -> String {
        match self {
            ConvertInput::File(path) => name_of(path),
            ConvertInput::Stored { name, .. } => name.clone(),
        }
    }

    /// What the new one is called, without its extension.
    fn stem(&self) -> String {
        let name = match self {
            ConvertInput::File(path) => name_of(path),
            // In archives there are names that Windows does not allow.
            ConvertInput::Stored { name, .. } => names::safe_components(name).join("_"),
        };
        let stem = names::split_extension(&name).0;
        if stem.is_empty() { tr("사진", "Picture").into() } else { stem.into() }
    }

    /// The new one goes there if nobody says anything else.
    pub fn folder(&self) -> &Path {
        match self {
            ConvertInput::File(path) => path.parent().unwrap_or(Path::new(".")),
            ConvertInput::Stored { folder, .. } => folder,
        }
    }

    /// All of it, and when it was changed for the last time.
    fn read(&self, stop: &Control) -> Result<(Bytes, Option<SystemTime>), String> {
        match self {
            ConvertInput::File(path) => {
                let (data, date) = read(path).map_err(|e| if e.kind() == io::ErrorKind::OutOfMemory { no_memory() } else { os_message(&e) })?;
                Ok((Arc::new(data), date))
            }
            ConvertInput::Stored { store, id, .. } => {
                let data = store.read(*id, stop).ok_or(tr("사진을 읽지 못했습니다.", "Could not read the picture."))?;
                Ok((data, store.modified(*id).and_then(time_of)))
            }
        }
    }
}

/// Windows counts tenths of a microsecond since the year 1601.
fn time_of(ticks: u64) -> Option<SystemTime> {
    const TO_1970: u64 = 116_444_736_000_000_000;
    let since = ticks.checked_sub(TO_1970)?;
    UNIX_EPOCH.checked_add(Duration::new(since / 10_000_000, (since % 10_000_000) as u32 * 100))
}

/// Lets ffmpeg make the file. It hears nothing but the size of the picture, and hands over what it has made without writing it anywhere.
/// Whoever stops it does not have to wait for its end.
pub fn webp(tool: &Path, pixels: &Pixels, quality: f32, stop: &Control) -> Result<Vec<u8>, String> {
    let failed = || tr("FFmpeg가 WebP 파일을 만들지 못했습니다.", "FFmpeg could not make the WebP file.").to_string();
    let mut command = fed_with(tool, pixels);
    command.args(["-frames:v", "1", "-c:v", "libwebp", "-quality", &format!("{:.0}", quality * 100.0), "-f", "webp", "pipe:1"]);
    let work = run(command, pixels, stop)?.ok_or_else(failed)?;
    if work.is_done && is_whole_webp(&work.output) {
        return Ok(work.output);
    }
    Err(match () {
        _ if work.said.contains("unknown encoder") => tr("이 FFmpeg에는 WebP를 만드는 기능이 없습니다.", "This FFmpeg cannot make WebP files.").into(),
        _ if work.said.contains("cannot allocate memory") => no_memory(),
        _ => failed(),
    })
}

/// The same for an AVIF file. Ffmpeg goes back and forth in that one while it writes it, which cannot be done in a pipe. So it lies in a
/// temporary folder for a moment, and goes away with it, whatever happens in here.
///
/// The encoder is always libaom, which every usual ffmpeg brings along. SVT-AV1 cannot write what is transparent, nor pictures that are
/// higher than 8704 pixels or as small as a single one, and it takes several times as much memory.
pub fn avif(tool: &Path, pixels: &Pixels, quality: f32, stop: &Control) -> Result<Vec<u8>, String> {
    /// Says how the numbers are meant. Otherwise everybody who shows the file would have to guess, and the encoder does not take the
    /// transparency at all.
    const MEANT: &str = "setparams=range=pc:color_primaries=bt709:color_trc=iec61966-2-1:colorspace=smpte170m";
    let failed = || tr("FFmpeg가 AVIF 파일을 만들지 못했습니다.", "FFmpeg could not make the AVIF file.").to_string();
    // Whoever tidies up may have taken away the folder around it just now, and does not do so twice.
    let folder = Session::new().or_else(|_| Session::new()).map_err(|e| trf!("임시 폴더를 만들지 못했습니다: {}", "Could not create a temporary folder: {}", os_message(&e)))?;
    let path = folder.root.join("picture.avif");
    // With half as many colors in both directions, like in photos, every decoder can show it. That also goes for an odd size.
    let color = format!("scale=out_color_matrix=bt601:out_range=pc:flags=bicubic+accurate_rnd+full_chroma_int,format=yuv420p,{MEANT}");
    let mut command = fed_with(tool, pixels);
    if pixels.data.as_chunks::<4>().0.iter().any(|pixel| pixel[3] < 255) {
        // What is transparent is a picture of its own, in gray.
        command.args(["-filter_complex", &format!("[0:v]split[c][t];[c]{color}[color];[t]alphaextract,format=gray,{MEANT}[alpha]"), "-map", "[color]", "-map", "[alpha]"]);
    } else {
        command.args(["-vf", &color]);
    }
    command.args(["-frames:v", "1", "-c:v", "libaom-av1", "-still-picture", "1", "-usage", "allintra", "-cpu-used", "6", "-row-mt", "1"]);
    command.args(["-crf", &crf(quality).to_string(), "-f", "avif"]).arg(&path);
    // By the time this returns, ffmpeg has ended and let go of the file.
    let work = run(command, pixels, stop)?.ok_or_else(failed)?;
    if work.is_done {
        let file = std::fs::read(&path).map_err(|e| if e.kind() == io::ErrorKind::OutOfMemory { no_memory() } else { failed() })?;
        return if is_whole_avif(&file) { Ok(file) } else { Err(failed()) };
    }
    Err(match () {
        _ if lacks_avif(&work.said) => tr("이 FFmpeg에는 AVIF를 만드는 기능(libaom-av1)이 없습니다.", "This FFmpeg cannot make AVIF files, because it lacks libaom-av1.").into(),
        _ if ["cannot allocate memory", "memory allocation error"].iter().any(|text| work.said.contains(text)) => no_memory(),
        _ => failed(),
    })
}

/// How much the encoder may leave out, from 0 for nothing to 63. In between those that are written down here, it goes evenly.
fn crf(quality: f32) -> u32 {
    const KNOWN: [(f32, f32); 6] = [(1.0, 10.0), (0.95, 18.0), (0.90, 26.0), (0.80, 34.0), (0.65, 42.0), (0.45, 54.0)];
    let part = KNOWN.windows(2).find(|part| quality >= part[1].0).unwrap_or(&KNOWN[KNOWN.len() - 2..]);
    let ((better, few), (worse, many)) = (part[0], part[1]);
    (few + (better - quality) / (better - worse) * (many - few)).round().clamp(0.0, 63.0) as u32
}

/// Whether ffmpeg has complained about something that it does not know: the encoder, the kind of file, or in a very old one what they are
/// told. `said` is in small letters.
fn lacks_avif(said: &str) -> bool {
    ["unknown encoder", "requested output format", "unrecognized option", "unable to parse \"usage\""].iter().any(|text| said.contains(text))
}

/// Ffmpeg, about to read these pixels.
fn fed_with(tool: &Path, pixels: &Pixels) -> Command {
    let mut command = ffmpeg::quiet(tool);
    command.args(["-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{}x{}", pixels.width, pixels.height), "-i", "pipe:0"]);
    command
}

/// What has come of it when ffmpeg has ended by itself.
struct Work {
    /// It has seen all of the pixels, and nothing went wrong.
    is_done: bool,
    /// What it has handed over.
    output: Vec<u8>,
    /// What it has complained about, in small letters.
    said: String,
}

/// Hands over the pixels and listens. `Ok(None)` if somebody has stopped it, or if nobody can say what went wrong. Ffmpeg is gone when this
/// returns.
fn run(mut command: Command, pixels: &Pixels, stop: &Control) -> Result<Option<Work>, String> {
    /// What it says if something goes wrong is not any longer.
    const MOST_SAID: u64 = 16 << 10;
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    std::thread::scope(|scope| {
        // It ends with this closure, whatever happens in here. Then the pipes break, and nobody waits for the threads for long.
        let mut worker = Worker::start(command).map_err(|_| tr("FFmpeg를 실행하지 못했습니다.", "Could not start FFmpeg."))?;
        let (Some(input), Some(mut output), Some(complaints)) = (worker.child.stdin.take(), worker.child.stdout.take(), worker.child.stderr.take()) else { return Ok(None) };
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
        let output = loop {
            if stop.is_cancelled() {
                return Ok(None);
            }
            match receiver.recv_timeout(HEARS_AFTER) {
                Ok(Ok(output)) => break output,
                Err(RecvTimeoutError::Timeout) => {}
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        };
        let has_ended_well = worker.child.wait().is_ok_and(|status| status.success());
        drop(worker);
        let has_seen_all = writer.join().is_ok_and(|written| written.is_ok());
        let said = String::from_utf8_lossy(&listener.join().unwrap_or_default()).to_lowercase();
        Ok(Some(Work { is_done: has_ended_well && has_seen_all, output, said }))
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

/// It consists of boxes that say how long they are. The first one names the format, and there have to be the one about the picture and the
/// one with its data. The last one ends with the file.
fn is_whole_avif(file: &[u8]) -> bool {
    let (mut rest, mut kinds) = (file, Vec::new());
    while !rest.is_empty() {
        let Some((head, _)) = rest.split_first_chunk::<8>() else { return false };
        let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if length < 8 || length > rest.len() {
            return false;
        }
        kinds.push(&rest[4..8]);
        rest = &rest[length..];
    }
    kinds.first() == Some(&&b"ftyp"[..]) && file.get(8..12) == Some(b"avif") && [b"meta", b"mdat"].iter().all(|kind| kinds.contains(&&kind[..]))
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
    /// How large the originals of the new files are, all together.
    pub source_bytes: u64,
    /// The same for the new files.
    pub output_bytes: u64,
}

/// One after the other, because a single one may need a lot of memory. Only for threads with an [`crate::decode::ImagingThread`].
pub fn convert_photos(sources: &[ConvertInput], plan: &PhotoPlan, progress: &Progress) -> ConvertOutcome {
    let mut outcome = ConvertOutcome::default();
    for source in sources {
        match convert_photo(source, plan, &progress.control) {
            (Converted::Done(path), (was, is)) => {
                outcome.converted.push(path);
                (outcome.source_bytes, outcome.output_bytes) = (outcome.source_bytes + was, outcome.output_bytes + is);
            }
            (Converted::Same, _) => outcome.skipped += 1,
            (Converted::Failed(reason), _) => outcome.failed.push((source.name(), reason)),
            (Converted::Stopped, _) => {
                outcome.was_stopped = true;
                break;
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    outcome
}

/// Also says how large the original and the new file are, if there is one.
fn convert_photo(source: &ConvertInput, plan: &PhotoPlan, stop: &Control) -> (Converted, (u64, u64)) {
    if stop.is_cancelled() {
        return (Converted::Stopped, (0, 0));
    }
    let name = source.name();
    if plan.is_done_with(&name) {
        return (Converted::Same, (0, 0));
    }
    let result = make(source, &name, plan, stop);
    // Whatever breaks off because of that is not the fault of the picture.
    match result {
        Ok(Some((path, bytes))) => (Converted::Done(path), bytes),
        Ok(None) => (Converted::Stopped, (0, 0)),
        Err(_) if stop.is_cancelled() => (Converted::Stopped, (0, 0)),
        Err(reason) => (Converted::Failed(reason), (0, 0)),
    }
}

pub fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn no_memory() -> String {
    tr("메모리가 부족합니다.", "There is not enough memory.").into()
}

/// The new file, and how large the old and the new one are.
type Made = (PathBuf, (u64, u64));

/// `Ok(None)` if somebody has stopped it.
fn make(source: &ConvertInput, name: &str, plan: &PhotoPlan, stop: &Control) -> Result<Option<Made>, String> {
    let (data, date) = source.read(stop)?;
    let mut pixels = pixels_of(&data, name, stop)?;
    let was = data.len() as u64;
    // They may take as much memory again as the pixels do.
    drop(data);
    if stop.is_cancelled() {
        return Ok(None);
    }
    let size = plan.resize.size(pixels.width, pixels.height);
    if size != (pixels.width, pixels.height) {
        pixels = resized(&pixels, size)?;
    }
    let Some(file) = plan.encode(&pixels, stop)? else { return Ok(None) };
    drop(pixels);
    if stop.is_cancelled() {
        return Ok(None);
    }
    let folder = plan.folder.as_deref().unwrap_or(source.folder());
    // It only gets its name when it is complete. Until then, it goes away with whatever goes wrong.
    let unfinished = Unfinished::write(folder, date, &file).map_err(|e| os_message(&e))?;
    if stop.is_cancelled() {
        return Ok(None);
    }
    let path = unfinished.finish(folder, &format!("{}.{}", source.stem(), plan.format.extension())).map_err(|e| e.to_string())?;
    Ok(Some((path, (was, file.len() as u64))))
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
    use dz_engine::create::Kind;
    use dz_engine::{Archive, OpenOptions};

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

    fn by(plan: &PhotoPlan, source: &Path) -> Converted {
        convert_photo(&source.to_path_buf().into(), plan, &Control::default()).0
    }

    fn to(format: PhotoFormat, source: &Path) -> Converted {
        by(&PhotoPlan::new(format), source)
    }

    fn to_webp(source: &Path, ffmpeg: Option<PathBuf>) -> Converted {
        by(&PhotoPlan::new(PhotoFormat::Webp).with_ffmpeg(ffmpeg), source)
    }

    fn to_avif(source: &Path, ffmpeg: Option<PathBuf>) -> Converted {
        by(&PhotoPlan::new(PhotoFormat::Avif).with_ffmpeg(ffmpeg), source)
    }

    /// By ffmpeg alone, whatever Windows knows. Colors are as bright as they were, also where they are transparent.
    pub fn seen_by_ffmpeg(tool: &Path, picture: &Path, (width, height): (u32, u32)) -> Pixels {
        let seen = ffmpeg::quiet(tool).args(["-loglevel", "error", "-i"]).arg(picture).args(["-frames:v", "1", "-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"]).stdout(Stdio::piped()).output().unwrap();
        assert!(seen.status.success() && seen.stdout.len() == (width * height * 4) as usize, "{picture:?}: {} bytes", seen.stdout.len());
        Pixels { width, height, data: seen.stdout }
    }

    /// A program that complains like ffmpeg does, and makes nothing.
    pub fn complaining(folder: &Folder, says: &str) -> PathBuf {
        folder.write("tools/ffmpeg.cmd", format!("@echo {says} 1>&2\r\n@exit /b 1\r\n"))
    }

    fn made(converted: Converted) -> PathBuf {
        if let Converted::Done(path) = converted { path } else { panic!("{converted:?}") }
    }

    fn inputs(paths: &[PathBuf]) -> Vec<ConvertInput> {
        paths.iter().cloned().map(ConvertInput::from).collect()
    }

    /// Nothing of this can be compressed well.
    fn noise(width: u32, height: u32) -> Pixels {
        let mut state = 7u32;
        let mut next = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 24) as u8
        };
        Pixels { width, height, data: (0..width * height).flat_map(|_| [next(), next(), next(), 255]).collect() }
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
    }

    /// Only with ffmpeg on this computer. Both ffmpeg and whoever shows pictures here see what was in the original.
    #[test]
    fn avif_keeps_what_is_transparent_in_every_size() {
        let _imaging = ImagingThread::new();
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("convert-avif");
        for (width, height) in [(64, 48), (33, 27)] {
            let png = folder.write(&format!("도봉산.{width}.png"), sample(width, height));
            let old = SystemTime::now() - Duration::from_secs(1_000_000);
            File::options().write(true).open(&png).unwrap().set_modified(old).unwrap();
            let before = std::fs::read(&png).unwrap();
            let avif = folder.0.join(format!("도봉산.{width}.avif"));
            assert_eq!(to_avif(&png, Some(tool.clone())), Converted::Done(avif.clone()));
            let data = std::fs::read(&avif).unwrap();
            assert!(&data[4..12] == b"ftypavif" && Found::read(&data).format == "AVIF");
            assert_eq!(avif.metadata().unwrap().modified().unwrap(), png.metadata().unwrap().modified().unwrap());
            let (left, right, above, below) = (width / 5, width * 4 / 5, height / 6, height * 5 / 6);
            let seen = seen_by_ffmpeg(&tool, &avif, (width, height));
            near(&seen, left, above, [0, 0, 255, 255]);
            near(&seen, left, below, [0, 0, 255, 255]);
            near(&seen, right, below, [255, 0, 0, 128]);
            assert!(seen.data[((above * width + right) * 4 + 3) as usize] < 4);
            let shown = stills::all_pixels(&data, "a.avif", &Control::default()).unwrap().unwrap();
            assert_eq!((shown.width, shown.height), (width, height));
            for (x, y, wanted) in [(left, above, [0, 0, 255, 255]), (right, above, [0; 4]), (right, below, [128, 0, 0, 128])] {
                near(&shown, x, y, wanted);
            }
            // It has this format now, the next one gets another name, and the original is what it was.
            assert_eq!(to_avif(&avif, Some(tool.clone())), Converted::Same);
            assert_eq!(to_avif(&png, Some(tool.clone())), Converted::Done(folder.0.join(format!("도봉산.{width} (2).avif"))));
            assert!(std::fs::read(&png).unwrap() == before);
        }
        assert_eq!(names_in(&folder).len(), 6);
    }

    /// Without anything transparent there is nothing in the file about that, and the colors are the same. Not one row or column gets lost.
    #[test]
    fn avif_has_the_colors_and_the_size_of_the_original() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("convert-avif-colors");
        let stop = Control::default();
        for (width, height) in [(1, 1), (2, 1), (1, 40), (7, 5), (33, 27), (130, 67)] {
            let colors = [[40, 120, 220, 255], [255; 4], [0, 0, 0, 255], [30, 200, 60, 255]];
            for color in &colors[..if width > 30 { 4 } else { 1 }] {
                let pixels = Pixels { width, height, data: color.repeat((width * height) as usize) };
                let file = avif(&tool, &pixels, 0.9, &stop).unwrap();
                assert!(!file.windows(4).any(|part| part == b"auxC"), "{width} x {height}");
                let seen = seen_by_ffmpeg(&tool, &folder.write("a.avif", &file), (width, height));
                for (x, y) in [(0, 0), (width - 1, 0), (0, height - 1), (width - 1, height - 1)] {
                    near(&seen, x, y, *color);
                }
            }
            // A single pixel that lets something through is enough.
            let mut pixels = Pixels { width, height, data: vec![255; (width * height * 4) as usize] };
            pixels.data[..4].copy_from_slice(&[100, 100, 100, 100]);
            let file = avif(&tool, &pixels, 0.9, &stop).unwrap();
            assert!(file.windows(4).any(|part| part == b"auxC"), "{width} x {height}");
            seen_by_ffmpeg(&tool, &folder.write("a.avif", &file), (width, height));
        }
    }

    /// As long as it can be, and one more.
    #[test]
    fn avif_has_its_limits() {
        let _imaging = ImagingThread::new();
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("convert-avif-long");
        for (name, (width, height)) in [("high", (4, LONGEST_AVIF)), ("wide", (LONGEST_AVIF, 4))] {
            let made = made(to_avif(&folder.write(&format!("{name}.bmp"), bitmap(width, height)), Some(tool.clone())));
            seen_by_ffmpeg(&tool, &made, (width, height));
        }
        let longer = folder.write("longer.bmp", bitmap(4, LONGEST_AVIF + 1));
        assert!(failure(to_avif(&longer, Some(tool))).starts_with("AVIF로 저장하기에는"));
        assert_eq!(names_in(&folder), ["high.avif", "high.bmp", "longer.bmp", "wide.avif", "wide.bmp"]);
    }

    #[test]
    fn without_the_right_ffmpeg_there_is_no_avif() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-no-avif");
        let png = folder.write("a.png", sample(20, 20));
        assert_eq!(failure(to_avif(&png, None)), "AVIF로 변환하려면 FFmpeg가 필요합니다.");
        assert_eq!(failure(to_avif(&png, Some(folder.0.join("gone.exe")))), "FFmpeg를 실행하지 못했습니다.");
        let other = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\where.exe");
        assert_eq!(failure(to_avif(&png, Some(other))), "FFmpeg가 AVIF 파일을 만들지 못했습니다.");
        // What different ones say that were made without it, or before there was any.
        const LACKING: &str = "이 FFmpeg에는 AVIF를 만드는 기능(libaom-av1)이 없습니다.";
        for (says, reason) in [
            ("[vost#0:0 @ 000001e7cf99ad40] Unknown encoder 'libaom-av1'", LACKING),
            ("[AVFormatContext @ 0000025] Requested output format 'avif' is not known.", LACKING),
            ("Unrecognized option 'still-picture'.", LACKING),
            ("[libaom-av1 @ 00000173] Unable to parse \"usage\" option value \"allintra\"", LACKING),
            ("Error while opening encoder: Cannot allocate memory", "메모리가 부족합니다."),
            ("Something else", "FFmpeg가 AVIF 파일을 만들지 못했습니다."),
        ] {
            assert_eq!(failure(to_avif(&png, Some(complaining(&folder, says)))), reason, "{says}");
        }
        assert_eq!(names_in(&folder), ["a.png", "tools"]);
        // The real one says the same about an encoder that it does not know.
        let Some(tool) = ffmpeg::find(None) else { return };
        let pixels = noise(16, 16);
        let mut command = fed_with(&tool, &pixels);
        command.args(["-frames:v", "1", "-c:v", "libnothing", "-f", "null", "-"]);
        let work = run(command, &pixels, &Control::default()).unwrap().unwrap();
        assert!(!work.is_done && lacks_avif(&work.said), "{}", work.said);
    }

    #[test]
    fn half_of_an_avif_file_is_none() {
        let part = |kind: &[u8; 4], body: &[u8]| [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat();
        let whole = [part(b"ftyp", b"avif\0\0\0\0avifmif1miaf"), part(b"meta", &[0; 20]), part(b"mdat", &[7; 30])].concat();
        assert!(is_whole_avif(&whole) && (0..whole.len()).all(|length| !is_whole_avif(&whole[..length])));
        let other = [part(b"ftyp", b"heic\0\0\0\0mif1heic"), part(b"meta", &[0; 20]), part(b"mdat", &[7; 30])].concat();
        assert!(!is_whole_avif(&other) && !is_whole_avif(&[whole.as_slice(), &[0; 8]].concat()));
    }

    #[test]
    fn better_avif_files_leave_out_less() {
        assert_eq!(PhotoQuality::ALL.map(|quality| crf(quality.percent() as f32 / 100.0)), [18, 26, 34, 42]);
        // Never the other way round, for whatever may be tried in between.
        assert!((0..=100).map(|percent| crf(percent as f32 / 100.0)).is_sorted_by(|a, b| a >= b));
        assert_eq!((crf(1.0), crf(0.45), crf(0.0)), (10, 54, 63));
    }

    /// Out of a folder, out of an archive, and a picture that somebody has dropped and that was never on a disk.
    #[test]
    fn avif_files_come_from_everywhere() {
        let _imaging = ImagingThread::new();
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("convert-avif-from");
        let picture = folder.write("원본/바다.png", sample(65, 41));
        let archive = folder.pack(std::slice::from_ref(&picture), "a.zip", Kind::Zip, |_| {});
        let info = Archive::open(&archive, &OpenOptions::default()).unwrap().info.clone();
        let id = info.items.iter().find(|item| item.path.ends_with(".png")).unwrap().index;
        let stored = |store: Store, id, name: &str| ConvertInput::Stored { store: Arc::new(store), id, name: name.into(), folder: folder.0.clone() };
        let sources = [
            picture.clone().into(),
            stored(Store::archive(info, None, &[id]), id, "압축.png"),
            stored(Store::memory(Arc::new(sample(65, 41)), "웹.png".into()), 0, "웹.png"),
        ];
        let into = folder.0.join("새 폴더");
        std::fs::create_dir(&into).unwrap();
        let plan = PhotoPlan { resize: PhotoResize::Percent(50), folder: Some(into.clone()), ..PhotoPlan::new(PhotoFormat::Avif).with_ffmpeg(Some(tool.clone())) };
        let outcome = convert_photos(&sources, &plan, &Progress::default());
        assert_eq!((&outcome.converted, &outcome.failed), (&["바다.avif", "압축.avif", "웹.avif"].map(|name| into.join(name)).to_vec(), &Vec::new()));
        for path in &outcome.converted {
            near(&seen_by_ffmpeg(&tool, path, (33, 21)), 5, 10, [0, 0, 255, 255]);
        }
        assert!(std::fs::read(&picture).unwrap() == sample(65, 41));
    }

    /// Whoever stops it does not wait until a large one is ready.
    #[test]
    fn large_files_can_be_stopped_in_the_middle() {
        let _imaging = ImagingThread::new();
        let Some(tool) = ffmpeg::find(None) else { return };
        let noise = |i: u32| (i.wrapping_mul(2_654_435_761) >> 13) as u8 | 1;
        let pixels = Pixels { width: 8000, height: 6000, data: (0..8000 * 6000 * 4).map(|i| if i % 4 == 3 { 255 } else { noise(i) }).collect() };
        for make in [webp, avif] {
            let (stop, since) = (Control::default(), std::time::Instant::now());
            let stopped = std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(400));
                    stop.cancel();
                    std::time::Instant::now()
                });
                make(&tool, &pixels, 0.85, &stop).is_err()
            });
            let took = since.elapsed();
            assert!(stopped && took < Duration::from_secs(3), "{took:?}");
        }
        let stopped = Control::default();
        stopped.cancel();
        let (small, plan) = (Pixels { width: 20, height: 20, data: vec![200; 20 * 20 * 4] }, PhotoPlan::new(PhotoFormat::Avif).with_ffmpeg(Some(tool)));
        assert!(plan.encode_with(&small, 90, &stopped).is_err() && plan.encode_within(&small, 1, &stopped).is_err());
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
        let outcome = convert_photos(&inputs(&sources), &PhotoPlan::new(PhotoFormat::Jpg), &progress);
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
        let outcome = convert_photos(&inputs(&sources), &PhotoPlan::new(PhotoFormat::Jpg), &stopped);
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
            convert_photos(&inputs(&sources), &PhotoPlan::new(PhotoFormat::Jpg), &progress)
        });
        let names = names_in(&folder);
        assert!(outcome.was_stopped && outcome.failed.is_empty() && (2..40).contains(&outcome.converted.len()), "{outcome:?}");
        assert!(names.len() == 40 + outcome.converted.len() && !names.iter().any(|name| name.starts_with("~dz-")), "{names:?}");
        assert!(outcome.converted.iter().all(|path| see(path).width == 900));
    }

    #[test]
    fn pictures_only_become_smaller() {
        let sizes = |width, height| PhotoResize::ALL.map(|resize| resize.size(width, height));
        assert_eq!(sizes(6000, 4000), [(6000, 4000), (4500, 3000), (3000, 2000), (2560, 1707), (1920, 1280), (1280, 853)]);
        // The longer side is what counts, also of a picture that stands upright.
        assert_eq!(sizes(3000, 4000), [(3000, 4000), (2250, 3000), (1500, 2000), (1920, 2560), (1440, 1920), (960, 1280)]);
        // Small ones do not grow, and there is always something left.
        assert_eq!(sizes(1280, 90), [(1280, 90), (960, 68), (640, 45), (1280, 90), (1280, 90), (1280, 90)]);
        assert_eq!((PhotoResize::Percent(50).size(1, 1), PhotoResize::Longest(1280).size(60_000, 3)), ((1, 1), (1280, 1)));
        assert_eq!(PhotoResize::Percent(100).size(7, 5), (7, 5));
        assert_eq!(PhotoResize::ALL.map(PhotoResize::label), ["원본", "75%", "50%", "2560px", "1920px", "1280px"]);
        assert_eq!(MaxSize::ALL.map(MaxSize::label), ["제한 없음", "10 MB", "8 MB", "5 MB", "2 MB"]);
        assert_eq!(MaxSize::ALL.map(MaxSize::bytes), [None, Some(10_000_000), Some(8_000_000), Some(5_000_000), Some(2_000_000)]);
    }

    #[test]
    fn better_files_are_larger() {
        let _imaging = ImagingThread::new();
        let (pixels, stop) = (noise(200, 150), Control::default());
        let tool = ffmpeg::find(None);
        for format in [PhotoFormat::Jpg, PhotoFormat::Webp, PhotoFormat::Avif] {
            if format.needs_ffmpeg() && tool.is_none() {
                continue;
            }
            let length = |quality| PhotoPlan { quality, ..PhotoPlan::new(format).with_ffmpeg(tool.clone()) }.encode(&pixels, &stop).unwrap().unwrap().len();
            assert!(PhotoQuality::ALL.map(length).is_sorted_by(|a, b| a > b), "{format:?}");
        }
        assert_eq!((PhotoQuality::ALL.map(PhotoQuality::percent), PhotoQuality::default()), ([95, 90, 80, 65], PhotoQuality::Good));
        // Nothing is ever left out of these.
        let png = |quality| PhotoPlan { quality, max_size: MaxSize(Some(0)), ..PhotoPlan::new(PhotoFormat::Png) }.encode(&pixels, &stop).unwrap();
        assert!(png(PhotoQuality::Best) == png(PhotoQuality::Small));
    }

    #[test]
    fn jpg_files_are_never_larger_than_wanted() {
        never_larger_than_wanted(PhotoFormat::Jpg, (900, 600));
        // Whoever stops it does not wait for the best one.
        let stopped = Control::default();
        stopped.cancel();
        assert_eq!(PhotoPlan::new(PhotoFormat::Jpg).encode_within(&noise(900, 600), 5000, &stopped), Ok(None));
    }

    #[test]
    fn webp_files_are_never_larger_than_wanted() {
        never_larger_than_wanted(PhotoFormat::Webp, (900, 600));
    }

    #[test]
    fn avif_files_are_never_larger_than_wanted() {
        never_larger_than_wanted(PhotoFormat::Avif, (450, 300));
    }

    /// The quality goes first, and then the size. Those that need ffmpeg are only made if it is there.
    fn never_larger_than_wanted(format: PhotoFormat, whole: (u32, u32)) {
        let _imaging = ImagingThread::new();
        let (pixels, stop, tool) = (noise(whole.0, whole.1), Control::default(), ffmpeg::find(None));
        if format.needs_ffmpeg() && tool.is_none() {
            return;
        }
        let plan = PhotoPlan::new(format).with_ffmpeg(tool);
        let with = |percent| plan.encode_with(&pixels, percent, &stop).unwrap().len();
        let (usual, worst) = (with(90), with(45));
        let within = |most: usize| {
            let file = plan.encode_within(&pixels, most, &stop).unwrap().unwrap();
            assert!(file.len() <= most, "{format:?}: {} of {most}", file.len());
            // Not every Windows knows AVIF files.
            (file.len(), size_of(&file).or_else(|| Found::read(&file).shown_size()).unwrap())
        };
        // Nothing has to be done for the first one. Less quality is enough for the others, and most of the room is used.
        assert_eq!(within(usual), (usual, whole));
        for most in [usual - 1, (usual + worst) / 2, worst] {
            let (length, size) = within(most);
            assert!(size == whole && length * 10 > most * 8, "{format:?}: {length} of {most}");
        }
        // Now some of the pixels have to go. It keeps its shape.
        for most in [worst - 1, worst / 3, 5000] {
            let (_, (width, height)) = within(most);
            assert!(width < whole.0 && (width as f32 / height as f32 - 1.5).abs() < 0.05, "{format:?}: {width} x {height}");
        }
        // A small one is at its last pixel sooner.
        assert_eq!(plan.encode_within(&noise(12, 8), 10, &stop).err().as_deref(), Some("고른 용량 이하로 줄일 수 없습니다."));
    }
    /// The limits that can be chosen, for a photo that has too many bytes for the last one.
    #[test]
    fn a_large_photo_fits_into_two_megabytes() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-limit");
        let source = folder.write("큰 사진.jpg", gfx::jpeg(&noise(2400, 1800), 0.95).unwrap());
        let before = std::fs::read(&source).unwrap();
        assert!(before.len() > 5_000_000, "{}", before.len());
        let plan = PhotoPlan { max_size: MaxSize(Some(2)), ..PhotoPlan::new(PhotoFormat::Jpg) };
        let outcome = convert_photos(&inputs(std::slice::from_ref(&source)), &plan, &Progress::default());
        assert_eq!((&outcome.converted, outcome.skipped), (&vec![folder.0.join("큰 사진 (2).jpg")], 0));
        assert_eq!(outcome.source_bytes, before.len() as u64);
        assert!(outcome.output_bytes <= 2_000_000 && outcome.output_bytes == outcome.converted[0].metadata().unwrap().len(), "{}", outcome.output_bytes);
        assert!(std::fs::read(&source).unwrap() == before);
    }

    /// Whoever wants a smaller JPG file of one has more in mind than its format.
    #[test]
    fn the_same_format_is_no_reason_to_leave_out_a_smaller_one() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-smaller");
        let original = gfx::jpeg(&noise(400, 200), 0.9).unwrap();
        let jpg = folder.write("a.jpg", &original);
        let usual = PhotoPlan::new(PhotoFormat::Jpg);
        assert_eq!(by(&usual, &jpg), Converted::Same);
        let half = made(by(&PhotoPlan { resize: PhotoResize::Percent(50), ..usual.clone() }, &jpg));
        assert_eq!((half.clone(), size_of(&std::fs::read(&half).unwrap())), (folder.0.join("a (2).jpg"), Some((200, 100))));
        for plan in [
            PhotoPlan { resize: PhotoResize::Longest(1920), ..usual.clone() },
            PhotoPlan { quality: PhotoQuality::Small, ..usual.clone() },
            PhotoPlan { max_size: MaxSize(Some(5)), ..usual.clone() },
        ] {
            assert_eq!(size_of(&std::fs::read(made(by(&plan, &jpg))).unwrap()), Some((400, 200)), "{plan:?}");
        }
        assert_eq!((std::fs::read(&jpg).unwrap() == original, names_in(&folder).len()), (true, 5));

        // A PNG file loses nothing, so what is chosen for the others means nothing for it.
        let png = folder.write("b.png", sample(20, 20));
        let plan = PhotoPlan { quality: PhotoQuality::Small, max_size: MaxSize(Some(2)), ..PhotoPlan::new(PhotoFormat::Png) };
        assert_eq!(by(&plan, &png), Converted::Same);
        assert_eq!(by(&PhotoPlan { resize: PhotoResize::Percent(75), ..plan }, &png), Converted::Done(folder.0.join("b (2).png")));
    }

    #[test]
    fn new_files_go_where_somebody_wants_them() {
        let _imaging = ImagingThread::new();
        let (folder, other) = (Folder::new("convert-from"), Folder::new("convert-into"));
        let sources = [folder.write("a/사진.png", sample(30, 20)), folder.write("b/사진.png", sample(30, 20))];
        let before = sources.each_ref().map(|path| std::fs::read(path).unwrap());
        let plan = PhotoPlan { folder: Some(other.0.clone()), ..PhotoPlan::new(PhotoFormat::Jpg) };
        let outcome = convert_photos(&inputs(&sources), &plan, &Progress::default());
        assert_eq!(outcome.converted, ["사진.jpg", "사진 (2).jpg"].map(|name| other.0.join(name)));
        assert_eq!((names_in(&other).len(), outcome.source_bytes), (2, before.iter().map(|data| data.len() as u64).sum()));
        assert_eq!(outcome.output_bytes, outcome.converted.iter().map(|path| path.metadata().unwrap().len()).sum());
        for (path, data) in sources.iter().zip(&before) {
            assert!(std::fs::read(path).unwrap() == *data && std::fs::read_dir(path.parent().unwrap()).unwrap().count() == 1);
        }
        // It has gone away in the meantime.
        let plan = PhotoPlan { folder: Some(other.0.join("gone")), ..plan };
        assert!(!failure(by(&plan, &sources[0])).is_empty());
    }

    /// Nothing is unpacked, and the archive is what it was.
    #[test]
    fn pictures_in_archives_become_files_of_their_own() {
        let _imaging = ImagingThread::new();
        let folder = Folder::new("convert-archive");
        let picture = folder.write("원본/도봉산.가을.png", sample(64, 48));
        let old = SystemTime::now() - Duration::from_secs(1_000_000);
        File::options().write(true).open(&picture).unwrap().set_modified(old).unwrap();
        for (name, kind) in [("a.zip", Kind::Zip), ("b.7z", Kind::SevenZip)] {
            let archive = folder.pack(std::slice::from_ref(&picture), name, kind, |_| {});
            let before = std::fs::read(&archive).unwrap();
            let info = Archive::open(&archive, &OpenOptions::default()).unwrap().info.clone();
            let id = info.items.iter().find(|item| item.path.ends_with(".png")).unwrap().index;
            let store = Arc::new(Store::archive(info, None, &[id]));
            let into = folder.0.join(kind.extension());
            std::fs::create_dir(&into).unwrap();
            let input = ConvertInput::Stored { store: store.clone(), id, name: "도봉산.가을.png".into(), folder: into.clone() };
            let plan = PhotoPlan { resize: PhotoResize::Percent(50), ..PhotoPlan::new(PhotoFormat::Jpg) };
            let outcome = convert_photos(std::slice::from_ref(&input), &plan, &Progress::default());
            assert_eq!((outcome.converted.as_slice(), &outcome.failed), (&[into.join("도봉산.가을.jpg")][..], &Vec::new()));
            let jpg = std::fs::read(&outcome.converted[0]).unwrap();
            assert_eq!((size_of(&jpg), outcome.source_bytes, outcome.output_bytes), (Some((32, 24)), picture.metadata().unwrap().len(), jpg.len() as u64));
            // It has the date of the picture. Archives do not write that down exactly.
            let date = outcome.converted[0].metadata().unwrap().modified().unwrap();
            assert!(date.duration_since(old).unwrap_or_else(|e| e.duration()) < Duration::from_secs(3), "{name}");
            assert!(std::fs::read(&archive).unwrap() == before && std::fs::read_dir(&into).unwrap().count() == 1);

            // Another folder goes before that of the archive, and names that Windows does not know are no obstacle.
            let odd = ConvertInput::Stored { store: store.clone(), id, name: "a?b:c.png".into(), folder: into.clone() };
            let elsewhere = PhotoPlan { folder: Some(folder.0.join("원본")), ..PhotoPlan::new(PhotoFormat::Jpg) };
            let odd = made(convert_photo(&odd, &elsewhere, &Control::default()).0);
            assert_eq!(odd, folder.0.join("원본/a_b_c.jpg"));
            std::fs::remove_file(odd).unwrap();
            let gone = ConvertInput::Stored { store, id: 99, name: "x.png".into(), folder: into };
            assert_eq!(failure(convert_photo(&gone, &plan, &Control::default()).0), "사진을 읽지 못했습니다.");
        }
    }

    #[test]
    fn dates_of_archives_are_those_of_files() {
        assert_eq!(time_of(116_444_736_000_000_000), Some(UNIX_EPOCH));
        assert_eq!(time_of(116_444_736_015_000_000), Some(UNIX_EPOCH + Duration::from_millis(1500)));
        assert_eq!(time_of(5), None);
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
