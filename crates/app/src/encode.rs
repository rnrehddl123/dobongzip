//! Makes films, music and moving pictures of another format out of files in a folder or in an archive, or cuts one piece out of them. ffmpeg does
//! all of the work, and nothing in here knows anything about windows.
//!
//! The original is only ever read, and ffmpeg gets it from [`Server`] without hearing its name. A new file has a name that means nothing until it
//! is complete. Nothing that is there already is replaced, and nothing in here is written down anywhere.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use crate::chan::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::streams::{lock, open_shared, Files, ReadAt};
use dz_engine::{names, trf, util, ArchiveInfo, Control, Error, Result};

use crate::config::Config;
use crate::containers::{boxes, bytes, unevenness};
use crate::crop::CropRect;
use crate::ffmpeg::{self, Input, Inquiry, Worker, FILMS};
use crate::filminfo::{self, Kind, Movie, Track};
#[cfg(test)]
use crate::gfx::Pixels;
use crate::gifjoin::{copy, join_gifs, proceed, skip, BLOCK};
use crate::imageinfo::Found;
use crate::loopback::Server;
use crate::session::{Session, WindowSession};
use crate::store::archive_item;
use crate::stream::{stopped, MediaStream, Source, HEARS_AFTER, PATIENT};
#[cfg(test)]
use crate::tree;

// ---- where it comes from ----

/// What is made into something else.
#[derive(Clone, Debug, PartialEq)]
pub enum MediaSource {
    File(PathBuf),
    /// It is unpacked while it is read, and never has to be extracted before.
    Archive(ArchiveSource),
}

/// A file in an archive.
#[derive(Clone)]
pub struct ArchiveSource {
    pub archive: Arc<ArchiveInfo>,
    pub index: u32,
    /// Without the folders in front of it.
    pub name: String,
    /// As far as the archive knows it.
    pub size: Option<u64>,
    /// Never leaves the memory.
    pub password: Option<String>,
    /// So much of it stays in memory at most, see [`MediaStream::of_item`].
    pub memory_limit: u64,
    /// Where the new file goes if nobody says anything else. That is next to the archive, unless the archive itself lies in another one.
    pub folder: PathBuf,
    /// The archive itself lies in a temporary folder that goes away with the last one of these. Nobody has to ask it anything.
    #[allow(dead_code)]
    pub keep: Option<Arc<WindowSession>>,
}

impl ArchiveSource {
    /// `None` if there is no such file in there.
    pub fn new(archive: Arc<ArchiveInfo>, index: u32, password: Option<String>, memory_limit: u64) -> Option<ArchiveSource> {
        let item = archive_item(&archive.items, index).filter(|item| !item.is_dir)?;
        let (name, size) = (item.name().to_string(), item.size);
        let folder = archive.path.parent().map(Path::to_path_buf).unwrap_or_default();
        Some(ArchiveSource { archive, index, name, size, password, memory_limit, folder, keep: None })
    }

    fn date(&self) -> Option<SystemTime> {
        const TO_1970: u64 = 116_444_736_000_000_000;
        let since = archive_item(&self.archive.items, self.index)?.modified?.checked_sub(TO_1970)?;
        UNIX_EPOCH.checked_add(Duration::new(since / 10_000_000, (since % 10_000_000) as u32 * 100))
    }
}

/// Says nothing about the password but that there is one, because nobody knows where this is written to.
impl std::fmt::Debug for ArchiveSource {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut all = f.debug_struct("ArchiveSource");
        all.field("archive", &self.archive.path).field("index", &self.index).field("name", &self.name).field("size", &self.size);
        all.field("has_password", &self.password.is_some()).field("memory_limit", &self.memory_limit).field("folder", &self.folder).finish()
    }
}

/// The same file in the same archive as somebody has looked at it.
impl PartialEq for ArchiveSource {
    fn eq(&self, other: &ArchiveSource) -> bool {
        let rest = |own: &ArchiveSource| (own.index, own.size, own.memory_limit);
        Arc::ptr_eq(&self.archive, &other.archive) && rest(self) == rest(other) && self.name == other.name && self.password == other.password && self.folder == other.folder
    }
}

#[cfg(test)]
impl From<&str> for MediaSource {
    fn from(path: &str) -> MediaSource {
        MediaSource::File(path.into())
    }
}

impl From<PathBuf> for MediaSource {
    fn from(path: PathBuf) -> MediaSource {
        MediaSource::File(path)
    }
}

impl MediaSource {
    /// What people call it, without any folder.
    pub fn name(&self) -> String {
        match self {
            MediaSource::File(path) => path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned(),
            MediaSource::Archive(packed) => packed.name.clone(),
        }
    }

    /// Where it lies, for whoever wants to read that. A file in an archive has the name of the archive in front of its own.
    pub fn path(&self) -> PathBuf {
        match self {
            MediaSource::File(path) => path.clone(),
            MediaSource::Archive(packed) => {
                let mut path = packed.archive.path.clone().into_os_string();
                path.push("\\");
                path.push(&packed.name);
                path.into()
            }
        }
    }

    /// Where the new file goes if nobody says anything else. Never into the archive.
    pub fn folder(&self) -> Option<&Path> {
        match self {
            MediaSource::File(path) => path.parent(),
            MediaSource::Archive(packed) => Some(&packed.folder),
        }
    }
}

// ---- what somebody can choose ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
    AnimatedGif,
}

#[cfg(test)]
impl MediaKind {
    /// What a file with this name is taken for as long as nobody has looked into it. Not every GIF moves.
    pub fn of_name(name: &str) -> Option<MediaKind> {
        match tree::kind_of(name) {
            tree::Kind::Video => Some(MediaKind::Video),
            tree::Kind::Audio => Some(MediaKind::Audio),
            _ => (names::extension(name) == "gif").then_some(MediaKind::AnimatedGif),
        }
    }

    /// What can become of it. The first one is the usual choice.
    pub fn presets(self) -> &'static [Preset] {
        match self {
            MediaKind::Video => &[Preset::Mp4Compat, Preset::Mp4Small, Preset::AudioMp3, Preset::AudioM4a, Preset::AudioOpus, Preset::Gif, Preset::AnimWebp],
            MediaKind::Audio => &[Preset::AudioMp3, Preset::AudioM4a, Preset::AudioOpus, Preset::AudioFlac, Preset::AudioWav],
            MediaKind::AnimatedGif => &[Preset::Mp4Compat, Preset::Mp4Small, Preset::AnimWebp],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Mp4Compat,
    Mp4Small,
    AudioMp3,
    AudioM4a,
    AudioFlac,
    AudioWav,
    Gif,
    AnimWebp,
    AudioOpus,
}

impl Preset {
    pub fn extension(self) -> &'static str {
        match self {
            Preset::Mp4Compat | Preset::Mp4Small => "mp4",
            Preset::AudioMp3 => "mp3",
            Preset::AudioM4a => "m4a",
            Preset::AudioFlac => "flac",
            Preset::AudioWav => "wav",
            Preset::Gif => "gif",
            Preset::AnimWebp => "webp",
            Preset::AudioOpus => "opus",
        }
    }

    pub fn is_mp4(self) -> bool {
        matches!(self, Preset::Mp4Compat | Preset::Mp4Small)
    }

    pub fn is_sound(self) -> bool {
        matches!(self, Preset::AudioMp3 | Preset::AudioM4a | Preset::AudioFlac | Preset::AudioWav | Preset::AudioOpus)
    }

    /// Whether a short piece without sound comes out, which must not be longer than [`LONGEST_MOVING`].
    pub fn is_moving_picture(self) -> bool {
        matches!(self, Preset::Gif | Preset::AnimWebp)
    }
}

/// How the pictures of an MP4 file are packed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoCodec {
    #[default]
    H264,
    /// Smaller, but not everything plays it. The pictures are always made anew.
    Hevc,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    Best,
    High,
    #[default]
    Normal,
    Small,
}

/// Of films that stand upright, the width counts instead. Nothing ever gets larger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaxHeight {
    #[default]
    Original,
    P1080,
    P720,
    P480,
}

impl MaxHeight {
    fn pixels(self) -> Option<u32> {
        match self {
            MaxHeight::Original => None,
            MaxHeight::P1080 => Some(1080),
            MaxHeight::P720 => Some(720),
            MaxHeight::P480 => Some(480),
        }
    }
}

/// Pictures per second of an MP4 file. Whatever has fewer keeps them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaxFps {
    #[default]
    Original,
    F60,
    F30,
    F24,
}

impl MaxFps {
    fn pictures(self) -> Option<u32> {
        match self {
            MaxFps::Original => None,
            MaxFps::F60 => Some(60),
            MaxFps::F30 => Some(30),
            MaxFps::F24 => Some(24),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioBitrate {
    K96,
    K128,
    #[default]
    K192,
    K256,
    K320,
}

impl AudioBitrate {
    fn kilobits(self) -> u32 {
        match self {
            AudioBitrate::K96 => 96,
            AudioBitrate::K128 => 128,
            AudioBitrate::K192 => 192,
            AudioBitrate::K256 => 256,
            AudioBitrate::K320 => 320,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioChannels {
    #[default]
    Original,
    Mono,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SampleRate {
    #[default]
    Original,
    K44,
    K48,
}

impl SampleRate {
    fn hertz(self) -> Option<u32> {
        match self {
            SampleRate::Original => None,
            SampleRate::K44 => Some(44_100),
            SampleRate::K48 => Some(48_000),
        }
    }
}

/// One piece, in seconds. What is left open is the beginning or the end of the file.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Trim {
    pub start: Option<f64>,
    pub end: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EncodeOptions {
    pub preset: Preset,
    /// Of an MP4 file, like [`EncodeOptions::max_height`], [`EncodeOptions::max_fps`] and [`EncodeOptions::mute`].
    pub codec: VideoCodec,
    pub quality: Quality,
    /// [`Preset::Mp4Small`] never has more than 1080 lines.
    pub max_height: MaxHeight,
    pub max_fps: MaxFps,
    /// Leaves out the sound of a film.
    pub mute: bool,
    pub audio_bitrate: AudioBitrate,
    /// What is asked for here and in the next one is never copied unless it is like that already.
    pub channels: AudioChannels,
    /// Opus knows nothing but 48000, whatever stands here.
    pub sample_rate: SampleRate,
    pub trim: Option<Trim>,
    /// Only this part of the pictures, as they are seen: upright, and with square pixels. They are always made anew then. Means nothing for sound.
    pub crop: Option<CropRect>,
    /// Cuts without making the pictures anew, so that a few seconds more may stand at the beginning. Only counts for
    /// [`Preset::Mp4Compat`], and only if [`ProbeInfo::can_fast_copy`] says so. Otherwise the piece is cut exactly.
    pub fast_copy: bool,
    pub gif_fps: u32,
    /// In pixels, or 0 for that of the original.
    pub gif_width: u32,
    /// A moving picture stands still after the first time.
    pub loop_once: bool,
    /// Lets the graphics card pack the pictures of an MP4 file, if there is one that can. Nobody has to know whether it does: the processor does
    /// it otherwise.
    pub hw_encode: bool,
    /// An MP4 file gets no larger than so many megabytes. Only the processor hits that well enough, and it goes through the film twice.
    pub target_mb: Option<u32>,
    /// `None` is the folder of the original.
    pub output_dir: Option<PathBuf>,
}

impl EncodeOptions {
    /// What somebody gets who does not change anything.
    #[cfg(test)]
    pub fn new(preset: Preset) -> EncodeOptions {
        let is_small = preset == Preset::Mp4Small;
        EncodeOptions {
            preset,
            codec: VideoCodec::H264,
            quality: if is_small { Quality::Small } else { Quality::Normal },
            max_height: if is_small { MaxHeight::P1080 } else { MaxHeight::Original },
            max_fps: MaxFps::Original,
            mute: false,
            audio_bitrate: if is_small || preset == Preset::AudioOpus { AudioBitrate::K128 } else { AudioBitrate::K192 },
            channels: AudioChannels::Original,
            sample_rate: SampleRate::Original,
            trim: None,
            crop: None,
            fast_copy: false,
            gif_fps: 15,
            gif_width: 480,
            loop_once: false,
            // What is made on a graphics card is different on every computer.
            hw_encode: false,
            target_mb: None,
            output_dir: None,
        }
    }

    fn most_lines(&self) -> Option<u32> {
        let own = self.max_height.pixels();
        if self.preset == Preset::Mp4Small { Some(own.unwrap_or(1080)) } else { own }
    }
}

// ---- a part of the pictures ----

/// The shortest side that a part of the pictures can have. Encoders for films do not take less.
fn shortest_side(is_mp4: bool) -> u32 {
    if is_mp4 { 16 } else { 4 }
}

/// How large a part of the pictures becomes that are seen with this size. Only every second line has colors, so both sides are even.
/// [`crop_filter`] tells ffmpeg the same.
pub fn cropped_size((width, height): (u32, u32), rect: CropRect, is_mp4: bool) -> (u32, u32) {
    let side = |size: u32, from: f32, to: f32| {
        // To the nearest pixel, and then down to an even one.
        let wanted = ((to as f64 - from as f64) * size as f64 / 2.0 + 0.25).floor().max(0.0) as u32 * 2;
        wanted.max(shortest_side(is_mp4)).min(size / 2 * 2)
    };
    (side(width, rect.left, rect.right), side(height, rect.top, rect.bottom))
}

/// Cuts out that part. ffmpeg has put the pictures upright before that, and only ffmpeg knows for certain how large they are then. So it gets
/// parts of that and no pixels. What is stored narrower than it is seen becomes as wide as somebody saw it, or as high if it lay on its side.
fn crop_filter(rect: CropRect, is_mp4: bool, lies: bool) -> String {
    let least = shortest_side(is_mp4);
    let side = |whole: &str, from: f32, to: f32| format!("'min(max(floor({whole}*{:.8}/2+0.25)*2,{least}),floor({whole}/2)*2)'", to as f64 - from as f64);
    let place = |whole: &str, own: &str, from: f32| format!("'min(floor({whole}*{from:.8}/2+0.25)*2,{whole}-{own})'");
    let (width, height) = (side("iw", rect.left, rect.right), side("ih", rect.top, rect.bottom));
    let square = if lies { "iw:'max(1,round(ih/sar))'" } else { "'max(1,round(iw*sar))':ih" };
    format!("scale={square},setsar=1,crop={width}:{height}:{}:{}", place("iw", "ow", rect.left), place("ih", "oh", rect.top))
}

// ---- times ----

/// "83", "1:23.5" or "1:02:03", in seconds.
#[cfg(test)]
pub fn parse_time(text: &str) -> std::result::Result<f64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(tr("시각을 입력하세요. 예: 83, 1:23.5, 1:02:03", "Enter a time, for example 83, 1:23.5 or 1:02:03.").into());
    }
    if text.starts_with(['-', '−']) {
        return Err(trf!("시각은 0보다 작을 수 없습니다: {text}", "A time cannot be less than 0: {text}"));
    }
    let parts: Vec<&str> = text.split(':').collect();
    let is_number = |digits: &str| (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
    let mut seconds = 0.0;
    for (at, part) in parts.iter().enumerate() {
        // Only the seconds can have something behind a point.
        let (whole, rest) = part.split_once('.').filter(|_| at + 1 == parts.len()).map_or((*part, None), |(whole, rest)| (whole, Some(rest)));
        let value = part.parse::<f64>().ok().filter(|_| parts.len() <= 3 && is_number(whole) && rest.is_none_or(is_number));
        let Some(value) = value else {
            return Err(trf!("시각을 알아볼 수 없습니다: {text}\n예: 83, 1:23.5, 1:02:03", "This is not a time: {text}\nFor example: 83, 1:23.5, 1:02:03"));
        };
        if at > 0 && value >= 60.0 {
            return Err(trf!("콜론 뒤의 분과 초는 60보다 작아야 합니다: {text}", "Minutes and seconds after a colon have to be less than 60: {text}"));
        }
        seconds = seconds * 60.0 + value;
    }
    Ok(seconds)
}

/// The other way around: "0:05", "1:23.5", "1:02:03".
pub fn format_time(sec: f64) -> String {
    let all = (sec.max(0.0) * 1000.0).round() as u64;
    let (hours, minutes, seconds, rest) = (all / 3_600_000, all / 60_000 % 60, all / 1000 % 60, all % 1000);
    let whole = if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") };
    if rest > 0 { format!("{whole}.{}", format!("{rest:03}").trim_end_matches('0')) } else { whole }
}

/// "00-01-23~00-02-05". No name of a file has a colon.
pub fn format_filename_span(start: f64, end: f64) -> String {
    let clock = |sec: f64| {
        let all = sec.max(0.0) as u64;
        format!("{:02}-{:02}-{:02}", all / 3600, all / 60 % 60, all % 60)
    };
    format!("{}~{}", clock(start), clock(end))
}

/// What the new file is called unless that name is taken.
pub fn output_name(source: &str, preset: Preset, span: Option<(f64, f64)>) -> String {
    let (stem, ending) = (names::split_extension(source).0, preset.extension());
    match span {
        Some((start, end)) => format!("{stem} {}.{ending}", format_filename_span(start, end)),
        None => format!("{stem}.{ending}"),
    }
}

/// The piece that somebody wants, as it lies in the file.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Span {
    start: f64,
    /// `None` if everything until the end of the file is wanted, which nobody has to know exactly.
    end: Option<f64>,
    /// Where it ends as far as anybody knows.
    until: Option<f64>,
}

impl Span {
    fn of(trim: Option<Trim>, duration: Option<f64>) -> std::result::Result<Span, String> {
        /// In milliseconds, because 0.3 - 0.2 is less than 0.1 otherwise. Shorter than that, there may not be a single picture in it.
        const SHORTEST: i64 = 100;
        let Trim { start, end } = trim.unwrap_or_default();
        let start = start.unwrap_or(0.0);
        if !start.is_finite() || start < 0.0 || end.is_some_and(|end| !end.is_finite()) {
            return Err(tr("구간의 시각이 올바르지 않습니다.", "The times of the piece are not valid.").into());
        }
        if end.is_some_and(|end| end <= start) {
            return Err(tr("구간의 끝은 시작보다 뒤여야 합니다.", "The end of the piece has to come after its beginning.").into());
        }
        if let Some(duration) = duration.filter(|duration| start >= *duration) {
            return Err(trf!("구간의 시작이 파일의 길이({})보다 뒤입니다.", "The piece begins after the end of the file ({}).", format_time(duration)));
        }
        let end = end.filter(|end| duration.is_none_or(|duration| *end < duration));
        let span = Span { start, end, until: end.or(duration) };
        if span.is_cut() && span.length().is_some_and(|length| ((length * 1000.0).round() as i64) < SHORTEST) {
            return Err(tr("구간이 너무 짧습니다. 0.1초 이상으로 고르세요.", "The piece is too short. Choose at least 0.1 seconds.").into());
        }
        Ok(span)
    }

    fn is_cut(&self) -> bool {
        self.start > 0.0 || self.end.is_some()
    }

    fn length(&self) -> Option<f64> {
        self.until.map(|until| until - self.start)
    }
}

// ---- what this ffmpeg can make ----

/// Not everybody has one that knows everything.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoders {
    pub h264: bool,
    pub aac: bool,
    pub mp3: bool,
    pub flac: bool,
    pub wav: bool,
    pub webp: bool,
    pub gif: bool,
    pub hevc: bool,
    pub opus: bool,
    /// Those of graphics cards, in the order of [`gpu_encoders`]. They are in this ffmpeg, but there may be no such card in this computer.
    pub h264_gpu: [bool; 3],
    pub hevc_gpu: [bool; 3],
}

#[cfg(test)]
impl Encoders {
    pub fn supports(&self, preset: Preset) -> bool {
        match preset {
            Preset::Mp4Compat | Preset::Mp4Small => self.h264 && self.aac,
            Preset::AudioMp3 => self.mp3,
            Preset::AudioM4a => self.aac,
            Preset::AudioFlac => self.flac,
            Preset::AudioWav => self.wav,
            Preset::Gif => self.gif,
            Preset::AnimWebp => self.webp,
            Preset::AudioOpus => self.opus,
        }
    }

    /// Lines such as " V....D libx264              libx264 H.264 / AVC".
    fn read(said: &str) -> Encoders {
        let has = |name: &str| said.lines().any(|line| line.split_whitespace().nth(1) == Some(name));
        Encoders {
            h264: has("libx264"),
            aac: has("aac"),
            mp3: has("libmp3lame"),
            flac: has("flac"),
            wav: has("pcm_s16le"),
            webp: has("libwebp"),
            gif: has("gif"),
            hevc: has("libx265"),
            opus: has("libopus"),
            h264_gpu: gpu_encoders(VideoCodec::H264).map(has),
            hevc_gpu: gpu_encoders(VideoCodec::Hevc).map(has),
        }
    }
}

/// Starts ffmpeg once, which takes less than a tenth of a second. If it does not answer, it cannot make anything.
#[cfg(test)]
pub fn probe_encoders(tool: &Path) -> Encoders {
    let (mut command, mut said) = (ffmpeg::quiet(tool), Vec::new());
    command.arg("-encoders");
    match run(command, None, &Control::default(), &AtomicBool::new(false), |data| said.extend_from_slice(data)) {
        Ok(ended) if ended.is_good => Encoders::read(&String::from_utf8_lossy(&said)),
        _ => Encoders::default(),
    }
}

/// The encoders of graphics cards, those of NVIDIA, Intel and AMD, in the order in which they are tried.
pub fn gpu_encoders(codec: VideoCodec) -> [&'static str; 3] {
    match codec {
        VideoCodec::H264 => ["h264_nvenc", "h264_qsv", "h264_amf"],
        VideoCodec::Hevc => ["hevc_nvenc", "hevc_qsv", "hevc_amf"],
    }
}

/// The first of them that really works on this computer. Most ffmpegs know all of them whatever is in the computer, so each has to pack a few
/// small pictures. That takes about a tenth of a second for each, and only the first time.
pub fn working_gpu(tool: &Path, codec: VideoCodec, stop: &Control) -> Option<&'static str> {
    type Known = (PathBuf, VideoCodec, Option<&'static str>);
    static KNOWN: Mutex<Vec<Known>> = Mutex::new(Vec::new());
    if let Some((.., found)) = lock(&KNOWN).iter().find(|(path, of, _)| path == tool && *of == codec) {
        return *found;
    }
    let found = gpu_encoders(codec).into_iter().find(|encoder| can_pack(tool, encoder, stop));
    // Whoever was interrupted does not know.
    if !stop.is_cancelled() {
        lock(&KNOWN).push((tool.to_path_buf(), codec, found));
    }
    found
}

fn can_pack(tool: &Path, encoder: &str, stop: &Control) -> bool {
    /// A driver that does not answer by then is of no use.
    const PATIENCE: Duration = Duration::from_secs(5);
    let mut command = ffmpeg::quiet(tool);
    command.args(["-loglevel", "quiet", "-f", "lavfi", "-i", "color=s=256x256:r=25", "-frames:v", "3", "-c:v", encoder, "-pix_fmt", gpu_pixels(encoder), "-f", "null", "NUL"]);
    let (Ok(mut worker), since) = (Worker::start(command), Instant::now()) else { return false };
    while !stop.is_cancelled() && since.elapsed() < PATIENCE {
        match worker.child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            ended => return ended.is_ok_and(|status| status.is_some_and(|status| status.success())),
        }
    }
    false
}

/// The same colors in another order, because those of Intel take nothing else.
fn gpu_pixels(encoder: &str) -> &'static str {
    if encoder.ends_with("_qsv") { "nv12" } else { "yuv420p" }
}

// ---- what there is in the original ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProbeInfo {
    /// `None` if there is nothing in it that could be made into something else.
    pub kind: Option<MediaKind>,
    pub bytes: u64,
    /// In seconds.
    pub duration: Option<f64>,
    /// "H.264". `None` if there are no pictures.
    pub video_codec: Option<String>,
    /// As it is stored, which may be lying on its side.
    pub size: Option<(u32, u32)>,
    /// As it is seen: upright, and with square pixels.
    upright: Option<(u32, u32)>,
    /// It is stored on its side.
    lies: bool,
    /// Pictures per second, over the whole film.
    pub rate: Option<f64>,
    /// It is certain that all pictures are there for the same time. Otherwise there may be far more of them in some places than
    /// [`ProbeInfo::rate`] says.
    is_steady: bool,
    /// The file also says for each single picture how long it is there, and none of them stays longer than the others.
    has_no_holds: bool,
    /// For every color of a pixel.
    pub bits: Option<u32>,
    /// "4:2:0"
    pub chroma: &'static str,
    /// "AAC". `None` if there is no sound.
    pub audio_codec: Option<String>,
    /// Bits per second.
    pub audio_bitrate: Option<u64>,
    /// The whole of it can go into an MP4 file as it is, and play everywhere.
    pub can_remux_mp4: bool,
    /// A piece of it can be cut out as it is, see [`EncodeOptions::fast_copy`]. Whoever asks for that gets HEVC and AV1 as well, which do not
    /// play everywhere.
    pub can_fast_copy: bool,
    pub is_hdr: bool,
    /// Files like this have no list of the places where pictures begin, so one has to begin looking a little earlier.
    pub needs_coarse_seek: bool,
    pub is_animated_gif: bool,
    /// Its pictures play everywhere, whatever its sound is.
    has_plain_pictures: bool,
    /// Its pictures can be cut without making them anew, whatever its sound is.
    has_fast_pictures: bool,
    is_wav: bool,
    /// All tracks with sound, in the order of the file. A new film keeps every one of them.
    audio_tracks: Vec<Track>,
    /// Which of them is meant where there can be only one, counted from zero. What is said about the sound here is said about this one.
    audio_at: usize,
    audio_bits: Option<u32>,
    /// The samples are fractions, and no format for whole numbers keeps them as they are.
    is_float: bool,
    channels: Option<u32>,
    samples: Option<u32>,
    /// How ffmpeg calls the colors and the brightness of films with [`ProbeInfo::is_hdr`].
    light: (&'static str, &'static str),
}

/// Looks into a file. Most of them say enough about themselves. ffmpeg is only asked about the others, if it is there. May take a
/// moment, so this belongs on a thread of its own. After `stop` was cancelled, nothing of what it says counts.
pub fn probe_source_with(source: &MediaSource, stop: &Control) -> ProbeInfo {
    Original::of(source, stop).map(|original| original.look_with(&|| ffmpeg::find(Config::load().ffmpeg_path.as_deref()), stop)).unwrap_or_default()
}

/// The same for a file in a folder.
#[cfg(test)]
pub fn probe_media_with(path: &Path, stop: &Control) -> ProbeInfo {
    probe_source_with(&MediaSource::File(path.into()), stop)
}

impl ProbeInfo {
    fn of(movie: &Movie, name: &str) -> ProbeInfo {
        let sounds: Vec<&Track> = movie.of(Kind::Sound).collect();
        let audio_at = sounds.iter().position(|track| track.is_default).unwrap_or(0);
        let (video, audio) = (movie.of(Kind::Video).next(), sounds.get(audio_at));
        let colors = video.and_then(|track| track.colors.as_deref()).unwrap_or_default();
        let transfer = if colors.contains("PQ") { "smpte2084" } else { "arib-std-b67" };
        let is_plain = |track: &Track| track.codec == "H.264" && track.bits == Some(8) && track.chroma == "4:2:0";
        // The fifth kind of Dolby Vision (and AV1 profile 10.0) has colors that nobody understands who does not know it, and a new file does not say that it is one.
        let is_fast = |track: &Track| is_plain(track) || matches!(track.codec.as_str(), "HEVC" | "AV1") && !matches!(track.vision.as_str(), "Dolby Vision 5" | "Dolby Vision 10.0");
        // None of them gets lost, so all of them have to be like that.
        let is_heard = sounds.iter().all(|track| is_heard(track));
        let needs_coarse_seek = ["MPEG-TS", "M2TS", "MPEG-PS"].contains(&movie.format.as_str())
            || ["ts", "m2ts", "mts", "mpg", "mpeg", "vob"].contains(&names::extension(name).as_str()) && movie.format.is_empty();
        ProbeInfo {
            kind: video.map(|_| MediaKind::Video).or(audio.map(|_| MediaKind::Audio)),
            duration: movie.duration,
            video_codec: video.map(|track| track.codec.clone()),
            size: video.and_then(|track| track.size),
            upright: video.and_then(Track::upright),
            lies: video.is_some_and(Track::lies),
            rate: video.and_then(|track| track.rate),
            bits: video.and_then(|track| track.bits),
            chroma: video.map_or("", |track| track.chroma),
            audio_codec: audio.map(|track| track.codec.clone()),
            audio_bitrate: audio.and_then(|track| track.bitrate),
            can_remux_mp4: video.is_some_and(is_plain) && is_heard,
            // The sound of the others would begin long before their pictures.
            can_fast_copy: video.is_some_and(is_fast) && is_heard && !needs_coarse_seek,
            is_hdr: colors.contains("(HDR)"),
            needs_coarse_seek,
            has_plain_pictures: video.is_some_and(is_plain),
            has_fast_pictures: video.is_some_and(is_fast),
            audio_at,
            audio_bits: audio.and_then(|track| track.bits),
            channels: audio.and_then(|track| track.channels),
            samples: audio.and_then(|track| track.samples),
            light: (if colors.starts_with("Display P3") { "smpte432" } else { "bt2020" }, transfer),
            audio_tracks: sounds.into_iter().cloned().collect(),
            ..Default::default()
        }
    }

    fn of_gif(found: &Found) -> ProbeInfo {
        // Whoever has a single picture only looks as if he moved.
        let Some((frames, seconds)) = found.frames.filter(|(frames, _)| *frames > 1) else { return ProbeInfo::default() };
        ProbeInfo {
            kind: Some(MediaKind::AnimatedGif),
            duration: Some(seconds).filter(|seconds| *seconds > 0.0),
            video_codec: Some("GIF".into()),
            size: found.size(),
            upright: found.size(),
            rate: Some(frames as f64 / seconds).filter(|rate| rate.is_finite()),
            is_animated_gif: true,
            ..Default::default()
        }
    }

    fn is_aac(&self) -> bool {
        self.audio_codec.as_deref().is_some_and(|codec| ["AAC", "HE-AAC", "HE-AAC v2"].contains(&codec))
    }

    fn is_opus(&self) -> bool {
        self.audio_codec.as_deref() == Some("Opus")
    }
}

/// Whether an MP4 file with this sound plays everywhere.
fn is_heard(track: &Track) -> bool {
    ["AAC", "HE-AAC", "HE-AAC v2", "MP3"].contains(&track.codec.as_str()) && track.profile != "xHE-AAC"
}

/// How many bits the samples have, as ffmpeg says it: "flac, 44100 Hz, stereo, s32 (24 bit)". Sound that has lost something
/// already has none.
fn depth_of(line: &str) -> Option<u32> {
    let exact = line.split_once(" bit)").and_then(|(before, _)| before.rsplit('(').next()?.parse().ok());
    exact.or_else(|| {
        let mut words = line.split(", ").skip_while(|word| !word.ends_with(" Hz")).skip(2);
        match words.next()?.split(' ').next()? {
            "s32" | "s32p" => Some(32),
            "s16" | "s16p" => Some(16),
            "flt" if has_fractions(line) => Some(32),
            "dbl" if has_fractions(line) => Some(64),
            _ => None,
        }
    })
}

/// "pcm_f32le, 48000 Hz, stereo, flt". Sound that has lost something is unpacked into fractions as well, but that says nothing about it.
fn has_fractions(line: &str) -> bool {
    line.contains("Audio: pcm_f")
}

/// What stands in front of the samples of a WAV file.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Wave {
    is_float: bool,
    /// For each sample as it is stored.
    bits: u32,
    seconds: f64,
}

impl Wave {
    /// `None` if it is no WAV file, or if its samples are packed.
    fn read(source: &dyn Source) -> Option<Wave> {
        let start: [u8; 12] = bytes(source, 0)?;
        if !is_wave(&start) {
            return None;
        }
        let (mut at, mut long, mut format) = (12, None, None);
        // Some programs write a lot in front of the samples, but nobody has that many parts.
        for _ in 0..1000 {
            let head: [u8; 8] = bytes(source, at)?;
            let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
            at += 8;
            match &head[..4] {
                // Files of more than 4 GB have their real size here.
                b"ds64" => long = bytes::<16>(source, at).map(|data| u64::from_le_bytes(data[8..].try_into().unwrap_or_default())),
                b"fmt " => {
                    let data: [u8; 16] = bytes(source, at)?;
                    let number = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
                    let kind = match number(0) {
                        // The newer way to say it has the same number at the beginning of a longer one.
                        0xFFFE if length >= 40 => bytes::<2>(source, at + 24).map(u16::from_le_bytes)?,
                        kind => kind,
                    };
                    let speed = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as u64 * number(12) as u64;
                    let is_plain = matches!(kind, 1 | 3) && number(14) > 0 && speed > 0;
                    format = is_plain.then_some((kind == 3, number(14) as u32, speed));
                }
                b"data" => {
                    let (is_float, bits, speed) = format?;
                    let length = long.filter(|_| length == u32::MAX).unwrap_or(length as u64);
                    return Some(Wave { is_float, bits, seconds: length as f64 / speed as f64 });
                }
                _ => {}
            }
            at += length as u64 + length as u64 % 2;
        }
        None
    }
}

fn is_wave(start: &[u8; 12]) -> bool {
    matches!(start, [b'R', b'I' | b'F', b'F' | b'6', b'F' | b'4', _, _, _, _, b'W', b'A', b'V', b'E'])
}

/// The file that is made into something else. As long as it is open, nobody can write to it, or to the archive that it is read from.
struct Original {
    source: Arc<Held>,
    /// Windows takes it as the name of a file, whatever an archive says.
    name: String,
    bytes: u64,
    date: Option<SystemTime>,
}

struct Held {
    body: Body,
    /// Without anything to read, ffmpeg has nothing to do.
    is_paused: AtomicBool,
}

enum Body {
    File(Files),
    Packed(MediaStream),
}

impl Held {
    fn of(file: File) -> io::Result<Held> {
        Ok(Held { body: Body::File(Files::from_file(file)?), is_paused: AtomicBool::new(false) })
    }
}

impl Source for Held {
    fn size(&self) -> Option<u64> {
        match &self.body {
            Body::File(file) => Some(file.size()),
            Body::Packed(stream) => stream.size(),
        }
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
        while self.is_paused.load(Ordering::Acquire) {
            if stop.load(Ordering::Acquire) {
                return Err(stopped());
            }
            std::thread::sleep(HEARS_AFTER);
        }
        let file = match &self.body {
            Body::File(file) => file,
            Body::Packed(stream) => return stream.read_at(buffer, at, stop),
        };
        let mut done = 0;
        while done < buffer.len() {
            match file.read_at(&mut buffer[done..], at + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
}

/// What is still on its way out of an archive is only waited for until somebody cancels `stop`.
struct Awaited<'a> {
    source: &'a Held,
    stop: &'a Control,
}

/// So long, one waits before looking again whether there is more.
const NAP: Duration = Duration::from_millis(5);

impl Source for Awaited<'_> {
    fn size(&self) -> Option<u64> {
        self.source.size()
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
        if let Body::Packed(stream) = &self.source.body {
            let end = at.saturating_add(buffer.len() as u64).min(stream.size().unwrap_or(u64::MAX));
            while stream.available() < end && !stream.is_complete() {
                if self.stop.is_cancelled() {
                    return Err(stopped());
                }
                std::thread::sleep(NAP);
            }
        }
        self.source.read_at(buffer, at, stop)
    }
}

impl Original {
    fn of(source: &MediaSource, stop: &Control) -> Result<Original> {
        let packed = match source {
            MediaSource::File(path) => return Original::open(path),
            MediaSource::Archive(packed) => packed,
        };
        let stream = MediaStream::of_item(&packed.archive, packed.index, packed.password.clone(), packed.memory_limit);
        // Nobody can go to another place in a film without an end, and some archives only know it when everything is unpacked.
        let bytes = loop {
            match stream.size() {
                Some(bytes) => break bytes,
                None if stop.is_cancelled() => return Err(Error::Cancelled),
                None => std::thread::sleep(NAP),
            }
        };
        let name = Some(names::safe_components(&packed.name).join("_")).filter(|name| !name.is_empty()).unwrap_or("media".into());
        let source = Arc::new(Held { body: Body::Packed(stream), is_paused: AtomicBool::new(false) });
        Ok(Original { source, name, bytes, date: packed.date() })
    }

    /// Why not everything has come out of the archive, as far as that is known by now. What nobody has needed is only waited for with
    /// `to_the_end`.
    fn trouble(&self, to_the_end: bool, stop: &Control) -> Option<Error> {
        let Body::Packed(stream) = &self.source.body else { return None };
        // Only behind the last byte, it shows whether all of them were right.
        while !stream.is_complete() && !stop.is_cancelled() && (to_the_end || stream.available() >= self.bytes) {
            std::thread::sleep(NAP);
        }
        stream.failure()
    }

    fn open(path: &Path) -> Result<Original> {
        let failed = |e: io::Error| Error::io(tr("파일을 열지", "open the file"), path, &e);
        let file = open_shared(path).map_err(failed)?;
        let about = file.metadata().map_err(failed)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let source = Arc::new(Held::of(file).map_err(failed)?);
        Ok(Original { source, name, bytes: about.len(), date: about.modified().ok() })
    }

    fn serve(&self) -> Result<Arc<Server>> {
        let failed = |e: io::Error| Error::Other(trf!("FFmpeg에 파일을 넘겨주지 못했습니다: {}", "Could not hand the file over to FFmpeg: {}", os_message(&e)));
        Server::start(self.source.clone(), &self.name).map(Arc::new).map_err(failed)
    }

    #[cfg(test)]
    fn look(&self, find: &dyn Fn() -> Option<PathBuf>) -> ProbeInfo {
        self.look_with(find, &Control::default())
    }

    /// Whoever cancels `stop` does not have to wait for ffmpeg, and gets less than there is.
    fn look_with(&self, find: &dyn Fn() -> Option<PathBuf>, stop: &Control) -> ProbeInfo {
        let source = &Awaited { source: &self.source, stop };
        let start: [u8; 12] = bytes(source, 0).unwrap_or_default();
        let mut info = if start.starts_with(b"GIF8") {
            let mut data = util::try_vec(self.bytes as usize).unwrap_or_default();
            let count = source.read_at(&mut data, 0, &PATIENT).unwrap_or(0);
            ProbeInfo::of_gif(&Found::read(&data[..count]))
        } else {
            let mut movie = Movie::read(source, u64::MAX).unwrap_or_default();
            let floats = if tells_enough(&movie) { Vec::new() } else { self.ask(&mut movie, find, stop) };
            let info = ProbeInfo::of(&movie, &self.name);
            // There is only one number for all pictures of an AVI file. That of a Matroska file may be nothing but the average.
            // But in an AVI file, some of them may be left out, and then the one before stays for longer.
            let has_no_holds = has_steady_pictures(source).unwrap_or(false);
            ProbeInfo { is_float: floats.get(info.audio_at) == Some(&true), is_steady: movie.format == "AVI" || has_no_holds, has_no_holds, ..info }
        };
        (info.bytes, info.is_wav) = (self.bytes, is_wave(&start));
        // It says so itself, and ffmpeg does not say everything.
        if let Some(wave) = Wave::read(source) {
            (info.audio_bits, info.is_float) = (Some(wave.bits), wave.is_float);
        }
        // Nothing in an Opus file says it, but there is hardly anything else in there.
        if info.kind == Some(MediaKind::Audio) && info.is_opus() && info.audio_bitrate.is_none() {
            info.audio_bitrate = info.duration.filter(|duration| *duration > 0.0).map(|duration| (info.bytes as f64 * 8.0 / duration) as u64);
        }
        info
    }

    /// Everything that ffmpeg says about the tracks takes the place of what is known already. Returns which of the tracks with sound
    /// have fractions as their samples.
    fn ask(&self, movie: &mut Movie, find: &dyn Fn() -> Option<PathBuf>, stop: &Control) -> Vec<bool> {
        let Some((tool, server)) = find().zip(self.serve().ok()) else { return Vec::new() };
        let Some(about) = answer(&tool, &Input::Served(server), stop) else { return Vec::new() };
        let (mut tracks, mut floats) = (filminfo::from_ffmpeg(&about.tracks), Vec::new());
        let lines = about.tracks.iter().map(|(line, _)| line).filter(|line| line.contains(": Audio: "));
        for (track, line) in tracks.iter_mut().filter(|track| track.kind == Kind::Sound).zip(lines) {
            track.bits = track.bits.or_else(|| depth_of(line));
            floats.push(has_fractions(line));
        }
        movie.duration = movie.duration.or(about.duration);
        if !tracks.is_empty() {
            // Nothing in those lines says how the pictures lie.
            let turn = movie.of(Kind::Video).next().map_or(0, |video| video.turn);
            tracks.iter_mut().filter(|track| track.kind == Kind::Video).take(1).for_each(|track| track.turn = turn);
            movie.tracks = tracks;
        }
        floats
    }
}

/// What ffmpeg says about the file. `None` as soon as somebody cancels `stop`, and then ffmpeg has ended as well.
fn answer(tool: &Path, input: &Input, stop: &Control) -> Option<ffmpeg::About> {
    let (inquiry, (sender, receiver)) = (Inquiry::default(), channel());
    std::thread::scope(|scope| {
        let inquiry = &inquiry;
        scope.spawn(move || _ = sender.send(ffmpeg::inquire(tool, input, inquiry)));
        loop {
            if stop.is_cancelled() {
                inquiry.stop();
                return None;
            }
            match receiver.recv_timeout(HEARS_AFTER) {
                Ok(about) => return about,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    })
}

/// Whether everything stands in the file itself that decides how it is made into something else.
fn tells_enough(movie: &Movie) -> bool {
    let is_clear = |track: &Track| match track.kind {
        // Fine colors may mean a brightness that has to be changed, and that may only stand in the pictures themselves.
        Kind::Video => !track.chroma.is_empty() && track.bits.is_some_and(|bits| bits == 8 || track.colors.is_some()),
        // The first says 16 whatever it has, and the second does not say whether its samples are fractions.
        Kind::Sound => !["", "ALAC", "PCM"].contains(&track.codec.as_str()),
        Kind::Subtitles => true,
    };
    !movie.tracks.is_empty() && movie.duration.is_some() && movie.tracks.iter().all(is_clear)
}

// ---- how it is done ----

/// Longer ones get larger than the film that they come from.
pub const LONGEST_MOVING: f64 = 60.0;
/// So much earlier one begins to look in files without a list of places.
const COARSE: f64 = 4.0;
/// With a limit for the size, so much of it goes to pictures and sound. The rest is for what stands around them, and for not hitting it exactly.
const PACKED_PART: f64 = 0.93;
/// In kilobits per second. With less than that, nobody would recognize anything.
const LEAST_PICTURES: u32 = 100;
/// Graphics cards do not take pictures whose sides are shorter.
const LEAST_FOR_GPU: u32 = 128;

/// A million bytes each, as for photos. Windows counts a few more, but whoever sets a limit for what is sent to them may not.
fn megabytes(count: u32) -> u64 {
    count as u64 * 1_000_000
}

/// Why this cannot be made out of the file, for whoever wants to know that before it is begun.
#[cfg(test)]
pub fn why_not(options: &EncodeOptions, info: &ProbeInfo) -> Option<String> {
    Plan::new(options, info).err()
}

struct Plan<'a> {
    options: &'a EncodeOptions,
    info: &'a ProbeInfo,
    span: Span,
}

/// One way to make the new file.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Way {
    /// Nothing is packed anew.
    copies: bool,
    /// Unpacks everything in front of the piece, instead of going there at once.
    from_beginning: bool,
    /// The film has these tracks for sound, but there is nothing on them in this piece. One bit for each, the lowest for the first one.
    left_out: u64,
    /// The encoder of the graphics card that packs the pictures.
    gpu: Option<&'static str>,
    /// Which time it goes through the film, or 0 if once is enough. The third one is the second once more, and stricter.
    pass: u8,
}

/// In kilobits per second, so that a film does not get larger than somebody wants it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rates {
    pictures: u32,
    /// For each track.
    sound: u32,
}

/// A part of a moving picture, as it lies in the file.
#[derive(Clone, Debug, PartialEq)]
struct Piece {
    start: f64,
    end: Option<f64>,
    /// So many pictures come out of it, if that is certain.
    pictures: Option<usize>,
}

/// What ffmpeg is told, in front of the original and behind it.
#[derive(Debug, Default, PartialEq)]
struct Words {
    before: Vec<String>,
    after: Vec<String>,
}

fn add(words: &mut Vec<String>, more: &[&str]) {
    words.extend(more.iter().map(|word| word.to_string()));
}

/// Where a piece begins, in the microseconds that ffmpeg counts in. Never later than wanted, because the picture that begins right there would
/// be missing then. What is only a little less because of how fractions are stored does not lose a whole one.
fn beginning(seconds: f64) -> f64 {
    (seconds * 1e6 + 1e-3).floor() / 1e6
}

fn time(words: &mut Vec<String>, name: &str, seconds: Option<f64>) {
    if let Some(seconds) = seconds.filter(|seconds| *seconds > 0.0) {
        add(words, &[name, &format!("{seconds:.6}")]);
    }
}

impl<'a> Plan<'a> {
    fn new(options: &'a EncodeOptions, info: &'a ProbeInfo) -> std::result::Result<Plan<'a>, String> {
        let preset = options.preset;
        if info.kind.is_none() {
            return Err(tr("변환할 수 있는 동영상이나 음악이 아닙니다. 손상되었거나 지원하지 않는 형식입니다.", "This is no film or music that can be converted. It is damaged or its format is not supported.").into());
        }
        if preset.is_sound() && info.audio_codec.is_none() {
            return Err(tr("소리가 없는 파일입니다.", "There is no sound in this file.").into());
        }
        if !preset.is_sound() && info.video_codec.is_none() {
            return Err(tr("화면이 없는 파일입니다. 음악 형식을 고르세요.", "There are no pictures in this file. Choose a format for music.").into());
        }
        if preset == Preset::AudioFlac && info.is_float {
            return Err(tr("부동소수점 음원은 FLAC으로 무손실 저장할 수 없습니다. WAV를 선택해 주세요.", "Floating-point audio cannot be saved losslessly as FLAC. Choose WAV instead.").into());
        }
        let span = Span::of(options.trim, info.duration)?;
        if preset.is_moving_picture() {
            match span.length() {
                // Times are rounded.
                Some(length) if length <= LONGEST_MOVING + 0.05 => {}
                Some(length) => {
                    return Err(trf!("움짤은 60초까지만 만들 수 있습니다. 지금 고른 길이는 {}입니다. 구간을 더 짧게 고르세요.", "Moving pictures can have up to 60 seconds, but this would be {}. Choose a shorter piece.", format_time(length)));
                }
                None => return Err(tr("길이를 알 수 없는 파일입니다. 움짤로 만들 구간의 끝을 60초 안으로 정하세요.", "Nobody knows how long this file is. Choose where the moving picture ends, within 60 seconds.").into()),
            }
        }
        let plan = Plan { options, info, span };
        if let Some(most) = options.target_mb.filter(|_| preset.is_mp4() && !plan.may_copy()) {
            let Some(rates) = plan.rates(Way::default()) else {
                return Err(tr("길이를 알 수 없는 파일은 용량을 정해서 만들 수 없습니다. 구간의 끝을 정하거나 용량 제한을 없애 주세요.", "Nobody knows how long this file is, so its size cannot be limited. Choose where the piece ends, or choose no limit.").into());
            };
            if rates.pictures < LEAST_PICTURES {
                let length = format_time(plan.span.length().unwrap_or_default().round());
                return Err(trf!("{most} MB는 {length} 길이의 동영상에 너무 작습니다. 더 큰 용량을 고르거나 구간을 더 짧게 고르세요.", "{most} MB is too small for a film of {length}. Choose a larger size or a shorter piece."));
            }
        }
        Ok(plan)
    }

    /// How the room is shared out if there is a limit for it. `None` if there is none, or if nobody knows how long the film is.
    fn rates(&self, way: Way) -> Option<Rates> {
        let bits = megabytes(self.options.target_mb.filter(|_| self.options.preset.is_mp4())?) as f64 * 8.0 * PACKED_PART;
        let all = (bits / 1000.0 / self.span.length().filter(|length| *length > 0.0)?) as u32;
        let wanted = if self.has_sound(way) { self.options.audio_bitrate.kilobits() } else { 0 };
        let tracks = self.sounds(way).len() as u32;
        // Pictures need most of it. Sound takes no more than a quarter as long as it can do with less.
        let sound = [wanted, 128, 96, 64].into_iter().filter(|rate| *rate <= wanted).find(|rate| rate * tracks * 4 <= all).unwrap_or(wanted.min(64));
        Some(Rates { pictures: all.saturating_sub(sound * tracks).min(self.enough()), sound })
    }

    /// More kilobits than that would only fill up the room, and nobody could see them.
    fn enough(&self) -> u32 {
        /// For every pixel that is shown.
        const BITS: f64 = 0.25;
        const LEAST: f64 = 1000.0;
        let rate = self.info.rate.filter(|rate| *rate > 0.0).unwrap_or(30.0);
        let rate = self.options.max_fps.pictures().map_or(rate, |most| rate.min(most as f64));
        let by_size = self.made_size().map_or(50_000.0, |(width, height)| width as f64 * height as f64 * rate * BITS / 1000.0);
        // Even an old way to pack it does not need much more than the best one.
        let by_original = self.info.duration.filter(|duration| *duration > 0.0).map_or(f64::MAX, |duration| self.info.bytes as f64 * 8.0 / 1000.0 / duration * 2.0);
        by_size.min(if self.info.bytes > 0 { by_original } else { f64::MAX }).max(LEAST) as u32
    }

    /// The part of the pictures that is wanted, if that is not all of them.
    fn crop(&self) -> Option<CropRect> {
        self.options.crop.filter(|_| !self.options.preset.is_sound())?.inside()
    }

    fn crop_filter(&self) -> Option<String> {
        self.crop().map(|rect| crop_filter(rect, self.options.preset.is_mp4(), self.info.lies))
    }

    /// About how large the pictures of a film become.
    fn made_size(&self) -> Option<(u32, u32)> {
        let (width, height) = match self.crop() {
            Some(rect) => cropped_size(self.info.upright?, rect, self.options.preset.is_mp4()),
            None => self.info.size?,
        };
        let most = self.options.most_lines().unwrap_or(u32::MAX).min(width.min(height));
        let scaled = |side: u32| (side as u64 * most as u64 / width.min(height).max(1) as u64) as u32;
        Some((scaled(width), scaled(height)))
    }

    /// Whether the graphics card may try it. It cannot hit a size exactly enough, and does not take tiny pictures.
    fn may_use_gpu(&self) -> bool {
        let options = self.options;
        options.hw_encode && options.preset.is_mp4() && options.target_mb.is_none() && self.made_size().is_none_or(|(width, height)| width.min(height) >= LEAST_FOR_GPU)
    }

    /// Whether what is packed already can stay as it is.
    fn may_copy(&self) -> bool {
        let (options, info, is_cut) = (self.options, self.info, self.span.is_cut());
        match options.preset {
            // No part of a picture can be taken out without making it anew.
            _ if self.crop().is_some() => false,
            Preset::Mp4Compat if options.codec == VideoCodec::Hevc => false,
            // What is small enough already does not get any better. Nobody knows how large a piece of it would be.
            Preset::Mp4Compat if options.target_mb.is_some_and(|most| is_cut || info.bytes as f64 > megabytes(most) as f64 * PACKED_PART) => false,
            // Whoever wants it to be fast gets the pictures as they are, however large they are.
            Preset::Mp4Compat if is_cut => {
                let can_copy = if options.mute { info.has_fast_pictures && !info.needs_coarse_seek } else { info.can_fast_copy };
                options.fast_copy && can_copy
            }
            Preset::Mp4Compat => {
                if options.fast_copy {
                    return if options.mute { info.has_fast_pictures && !info.needs_coarse_seek } else { info.can_fast_copy };
                }
                let fits = options.most_lines().is_none_or(|most| info.size.is_some_and(|(width, height)| width.min(height) <= most));
                // Of several tracks, those that do not play everywhere are made anew beside the pictures. Nobody knows how large they get.
                let can_pack = self.keeps_all() && options.target_mb.is_none();
                let can_copy = if options.mute || can_pack { info.has_plain_pictures } else { info.can_remux_mp4 };
                fits && can_copy && self.film_pictures().is_none() && options.quality != Quality::Small
            }
            Preset::AudioMp3 => info.audio_codec.as_deref() == Some("MP3") && self.is_sound_small_enough() && self.keeps_samples(),
            Preset::AudioM4a => info.is_aac() && self.is_sound_small_enough() && self.keeps_samples(),
            // Copying goes by packets of thousands of samples, and a piece has to begin and end at the right one.
            Preset::AudioWav => !is_cut && info.is_wav && info.audio_codec.as_deref() == Some("PCM") && self.keeps_samples(),
            // The first packets behind a cut would sound wrong, because each needs those in front of it.
            Preset::AudioOpus => !is_cut && info.is_opus() && self.is_sound_small_enough() && self.keeps_samples(),
            // A piece of a FLAC file would still say how long the whole was.
            Preset::AudioFlac | Preset::Mp4Small | Preset::Gif | Preset::AnimWebp => false,
        }
    }

    /// Sound that somebody wants to be smaller has to be packed again. It never hits its bitrate exactly. If nobody knows what that is,
    /// only those who have asked for less than usual want it to be smaller.
    fn is_sound_small_enough(&self) -> bool {
        self.is_small_enough(self.info.audio_bitrate)
    }

    fn is_small_enough(&self, rate: Option<u64>) -> bool {
        let wanted = self.options.audio_bitrate.kilobits() as u64 * 1000;
        rate.map_or(!self.wants_less_sound(), |rate| rate <= wanted + wanted / 8)
    }

    fn wants_less_sound(&self) -> bool {
        // Opus needs less for the same.
        let usual = if self.options.preset == Preset::AudioOpus { AudioBitrate::K128 } else { AudioBitrate::default() };
        self.options.audio_bitrate.kilobits() < usual.kilobits()
    }

    /// The samples per second that it has to have.
    fn hertz(&self) -> Option<u32> {
        if self.options.preset == Preset::AudioOpus { Some(48_000) } else { self.options.sample_rate.hertz() }
    }

    /// Whether the sound already has the channels and the samples that somebody has asked for.
    fn keeps_samples(&self) -> bool {
        let (options, info) = (self.options, self.info);
        // Whatever an Opus file says about its samples, it always plays with the same number of them.
        let has_samples = options.preset == Preset::AudioOpus || self.hertz().is_none_or(|wanted| info.samples == Some(wanted));
        (options.channels == AudioChannels::Original || info.channels == Some(1)) && has_samples
    }

    /// A film has several tracks with sound, and the new one gets all of them.
    fn keeps_all(&self) -> bool {
        self.options.preset.is_mp4() && !self.options.mute && self.info.audio_tracks.len() > 1
    }

    /// Which tracks with sound get into the new file, in this order.
    fn sounds(&self, way: Way) -> Vec<usize> {
        let all = if self.keeps_all() { 0..self.info.audio_tracks.len() } else { self.info.audio_at..self.info.audio_at + 1 };
        let is_there = |at: &usize| *at >= u64::BITS as usize || way.left_out >> at & 1 == 0;
        all.filter(|at| self.info.audio_codec.is_some() && !self.options.mute && is_there(at)).collect()
    }

    fn has_sound(&self, way: Way) -> bool {
        !self.sounds(way).is_empty()
    }

    /// Whether one of several tracks cannot stay as it is in a film whose pictures do.
    fn has_to_pack(&self, track: &Track) -> bool {
        !self.span.is_cut() && (!is_heard(track) || self.wants_less_sound() && !self.is_small_enough(track.bitrate))
    }

    /// Whether only the sound of a film is made anew while its pictures are copied. The usual bitrate is nothing that anybody has asked for. A piece
    /// begins earlier than wanted if it is copied, and its sound has to do the same.
    fn packs_only_sound(&self, way: Way) -> bool {
        if self.keeps_all() {
            return way.copies && self.sounds(way).into_iter().any(|at| self.has_to_pack(&self.info.audio_tracks[at]));
        }
        way.copies && self.has_sound(way) && !self.span.is_cut() && self.wants_less_sound() && !self.is_sound_small_enough()
    }

    /// The filter that leaves out pictures if there are more than that. It must not make any others up, also if only ffmpeg knows how many there are.
    fn fewer_pictures(&self, most: Option<u32>) -> Option<String> {
        let most = most?;
        match self.info.rate.filter(|rate| *rate > 0.0) {
            Some(rate) => (rate > most as f64 + 0.01).then(|| format!("fps={most}")),
            None => Some(format!("fps=min(source_fps\\,{most})")),
        }
    }

    /// The same for films, whose pictures may come at any time. If it is not certain that they are all there for the same time, the average says
    /// nothing about a fast part or a piece of it. One picture is taken for each of so many parts of a second then, and slow parts stay as they are.
    fn film_pictures(&self) -> Option<String> {
        let most = self.options.max_fps.pictures()?;
        if self.info.is_steady {
            return self.fewer_pictures(Some(most));
        }
        // Matroska rounds its times to milliseconds. What only seems to be too early because of that is not left out.
        let part = |time: &str| format!("floor(({time}-start_t)*{most}+0.07)");
        Some(format!("select='isnan(prev_selected_t)+gt({},{})+gte(t-prev_selected_t,1/{most}-0.0007)'", part("t"), part("prev_selected_t")))
    }

    /// Where to begin in the original, and how much of what comes from there has to be left out.
    fn seek(&self, way: Way) -> (f64, f64) {
        let start = beginning(self.span.start);
        if way.from_beginning || self.options.preset.is_sound() && way.copies || self.info.is_animated_gif {
            // Otherwise it would begin where the pictures can. There is no such place in a GIF.
            (0.0, start)
        } else if self.info.needs_coarse_seek {
            let first = beginning((start - COARSE).max(0.0));
            (first, start - first)
        } else {
            (start, 0.0)
        }
    }

    /// Whether the place to begin was only guessed. Without a list, the last picture that can be drawn alone may lie further in front of it.
    fn is_guess(&self, way: Way) -> bool {
        self.info.needs_coarse_seek && self.seek(way).0 > 0.0
    }

    /// Whether pictures are missing that should be there.
    fn lacks_pictures(&self, made: &Made) -> bool {
        if self.options.preset.is_sound() {
            return false;
        }
        let Some(pictures) = made.pictures else { return true };
        let rate = self.info.rate.filter(|rate| *rate > 0.0).unwrap_or(10.0);
        let most = if self.options.preset.is_moving_picture() { Some(self.options.gif_fps.clamp(1, 50)) } else { self.options.max_fps.pictures() };
        let rate = most.map_or(rate, |most| rate.min(most as f64));
        // One of them may be missing at either end. Sound often goes on for a moment after the last one of the film.
        let (allowed, at_end) = (0.1 + 2.0 / rate, if self.span.end.is_none() { 1.0 } else { 0.0 });
        pictures.begins > allowed || self.span.length().is_some_and(|length| pictures.seconds < length - allowed - at_end)
    }

    fn words(&self, way: Way) -> Words {
        let (copies, (first, rest)) = (way.copies, self.seek(way));
        let length = self.span.end.map(|end| end - self.span.start);
        let (preset, mut words) = (self.options.preset, Words::default());
        time(&mut words.before, "-ss", Some(first));
        time(&mut words.after, "-ss", Some(rest));
        time(&mut words.after, "-t", length);
        let after = &mut words.after;
        if preset.is_mp4() {
            self.film(way, after);
        } else {
            self.sound(copies, after);
        }
        words
    }

    fn track(&self) -> String {
        format!("0:a:{}", self.info.audio_at)
    }

    fn film(&self, way: Way, words: &mut Vec<String>) {
        // A large V leaves out the covers of albums.
        add(words, &["-map", "0:V:0"]);
        // The first of two times is only for looking at the pictures.
        let has_sound = self.has_sound(way) && way.pass != 1;
        let rates = self.rates(way);
        let kilobits = rates.map_or(self.options.audio_bitrate.kilobits(), |rates| rates.sound);
        if has_sound && self.keeps_all() {
            self.all_tracks(way, words);
        } else if has_sound {
            add(words, &["-map", &self.track()]);
            if let Some(title) = self.info.audio_tracks.get(self.info.audio_at).map(|track| track.title.as_str()).filter(|title| !title.is_empty()) {
                add(words, &["-metadata:s:a:0", &format!("title={title}")]);
            }
        }
        if way.copies {
            if self.packs_only_sound(way) {
                add(words, &["-c:v", "copy"]);
                self.packed_film(way, self.options.audio_bitrate.kilobits(), words);
            } else {
                add(words, &["-c", "copy"]);
            }
            if self.info.video_codec.as_deref() == Some("HEVC") {
                // As below.
                add(words, &["-tag:v", "hvc1"]);
            }
            if self.span.is_cut() {
                // Fast cuts begin at an earlier keyframe, while ffmpeg shifts chapters by the requested start time.
                add(words, &["-map_chapters", "-1", "-avoid_negative_ts", "make_zero"]);
            }
        } else {
            let is_hevc = self.options.codec == VideoCodec::Hevc;
            // From the best one to the smallest one. With HEVC, a higher number looks the same.
            let all = match (is_hevc, self.options.preset == Preset::Mp4Small) {
                (false, false) => [16, 18, 20, 23],
                (false, true) => [18, 20, 23, 26],
                (true, false) => [20, 22, 24, 28],
                (true, true) => [22, 24, 26, 30],
            };
            let crf: u32 = all[self.options.quality as usize];
            if let Some(encoder) = way.gpu {
                on_gpu(encoder, crf, words);
            } else {
                add(words, &["-c:v", if is_hevc { "libx265" } else { "libx264" }, "-preset", "fast"]);
                match rates {
                    Some(Rates { pictures, .. }) => {
                        // It may be less if a small file was to be copied, and could not be.
                        let rate = format!("{}k", pictures.max(LEAST_PICTURES));
                        add(words, &["-b:v", &rate]);
                        if way.pass == 3 {
                            // No second gets more than its share, which looks a little worse.
                            add(words, &["-maxrate", &rate, "-bufsize", &rate]);
                        }
                    }
                    None => add(words, &["-crf", &crf.to_string()]),
                }
            }
            if is_hevc {
                // Apple and Windows do not play it under any other name.
                add(words, &["-tag:v", "hvc1"]);
            }
            // Some versions of the encoder for HEVC talk even if nothing is wrong. What is remembered of the first time lies in the folder in which
            // ffmpeg is started, so that no name of a folder has to be written in a way that both encoders understand.
            match way.pass {
                _ if way.gpu.is_some() => {}
                0 if is_hevc => add(words, &["-x265-params", "log-level=error"]),
                0 => {}
                pass if is_hevc => add(words, &["-x265-params", &format!("pass={pass}:stats=pass.log:log-level=error")]),
                pass => add(words, &["-pass", &pass.min(2).to_string(), "-passlogfile", "pass"]),
            }
            add(words, &["-pix_fmt", way.gpu.map_or("yuv420p", gpu_pixels), "-vf", &self.film_filter()]);
            if !self.info.is_steady && self.options.max_fps != MaxFps::Original {
                // Otherwise every picture is moved to where it would be if they were all there for the same time.
                add(words, &["-fps_mode", "vfr", "-enc_time_base", "1/90000"]);
            }
            if has_sound {
                self.packed_film(way, kilobits, words);
            }
        }
        if !has_sound {
            add(words, &["-an"]);
        }
        if way.pass == 1 {
            return add(words, &["-f", "null"]);
        }
        add(words, &["-movflags", "+faststart", "-f", "mp4"]);
    }

    /// Takes all tracks with sound, which stay what they are called.
    fn all_tracks(&self, way: Way, words: &mut Vec<String>) {
        let sounds = self.sounds(way);
        if sounds.len() == self.info.audio_tracks.len() {
            add(words, &["-map", "0:a"]);
        } else {
            sounds.iter().for_each(|at| add(words, &["-map", &format!("0:a:{at}")]));
        }
        // Everything that is said about the whole, also when it was made.
        add(words, &["-map_metadata", "0"]);
        // Matroska files often say of all tracks that they are the usual one, and some players would play all of them at once then.
        let usual = sounds.iter().position(|at| *at == self.info.audio_at).unwrap_or(0);
        for (to, at) in sounds.into_iter().enumerate() {
            add(words, &[&format!("-disposition:a:{to}"), if to == usual { "+default" } else { "-default" }]);
            // ffmpeg reads this name out of an MP4 file, but only writes it if it is called like this.
            let title = &self.info.audio_tracks[at].title;
            if !title.is_empty() {
                add(words, &[&format!("-metadata:s:a:{to}"), &format!("title={title}")]);
            }
        }
    }

    /// The sound of a film. Each of several tracks has its own channels and samples, and may stay as it is if the pictures do.
    fn packed_film(&self, way: Way, kilobits: u32, words: &mut Vec<String>) {
        if !self.keeps_all() {
            return self.packed("aac", kilobits, words);
        }
        for (to, at) in self.sounds(way).into_iter().enumerate() {
            let track = &self.info.audio_tracks[at];
            let codec = format!("-c:a:{to}");
            if way.copies && !self.has_to_pack(track) {
                add(words, &[&codec, "copy"]);
                continue;
            }
            add(words, &[&codec, "aac", &format!("-b:a:{to}"), &format!("{kilobits}k")]);
            let channels = match self.options.channels {
                AudioChannels::Mono => Some("1"),
                AudioChannels::Original => track.channels.filter(|channels| *channels > 2).map(|_| "2"),
            };
            if let Some(channels) = channels {
                add(words, &[&format!("-ac:a:{to}"), channels]);
            }
            if let Some(hertz) = self.hertz().or(track.samples.filter(|samples| *samples > 48_000).map(|_| 48_000)) {
                add(words, &[&format!("-ar:a:{to}"), &hertz.to_string()]);
            }
        }
    }

    fn film_filter(&self) -> String {
        // ffmpeg has put it upright before that. Every second line has colors, so there must be no odd number of them.
        let scale = match self.options.most_lines() {
            Some(most) => format!("scale='if(gte(iw,ih),-2,trunc(min(iw,{most})/2)*2)':'if(gte(iw,ih),trunc(min(ih,{most})/2)*2,-2)'"),
            None => "scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string(),
        };
        [self.film_pictures(), self.crop_filter(), Some(scale), self.to_usual_light()].into_iter().flatten().collect::<Vec<_>>().join(",")
    }

    /// Makes the brightness of HDR films into what every screen can show. They must not go on saying that they are something else.
    fn to_usual_light(&self) -> Option<String> {
        let (primaries, transfer) = self.info.light;
        self.info.is_hdr.then(|| {
            format!(
                "zscale=tin={transfer}:min=bt2020nc:pin={primaries}:t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,\
                 zscale=t=bt709:m=bt709:r=tv,format=yuv420p,sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA,sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL"
            )
        })
    }

    /// Sound that loses something.
    fn packed(&self, encoder: &str, kilobits: u32, words: &mut Vec<String>) {
        add(words, &["-c:a", encoder, "-b:a", &format!("{kilobits}k")]);
        self.resampled(words);
        // So many bits are meant for two channels.
        if self.options.channels == AudioChannels::Original && self.info.channels.is_some_and(|channels| channels > 2) {
            add(words, &["-ac", "2"]);
        }
        if self.hertz().is_none() && self.info.samples.is_some_and(|samples| samples > 48_000) {
            add(words, &["-ar", "48000"]);
        }
    }

    /// The channels and samples that somebody has asked for.
    fn resampled(&self, words: &mut Vec<String>) {
        if self.options.channels == AudioChannels::Mono {
            add(words, &["-ac", "1"]);
        }
        if let Some(hertz) = self.hertz() {
            add(words, &["-ar", &hertz.to_string()]);
        }
    }

    fn sound(&self, copies: bool, words: &mut Vec<String>) {
        add(words, &["-map", &self.track(), "-vn"]);
        let (bits, kilobits) = (self.info.audio_bits.unwrap_or(16), self.options.audio_bitrate.kilobits());
        match self.options.preset {
            _ if copies => add(words, &["-c:a", "copy"]),
            Preset::AudioMp3 => self.packed("libmp3lame", kilobits, words),
            Preset::AudioM4a => self.packed("aac", kilobits, words),
            Preset::AudioOpus => {
                // A single channel cannot have more, and ffmpeg would refuse to do anything at all.
                let is_wide = self.options.channels == AudioChannels::Original && self.info.channels.is_some_and(|channels| channels > 1);
                self.packed("libopus", if is_wide { kilobits } else { kilobits.min(256) }, words);
            }
            // Unless it is told all of this, it makes 24 out of 32 bits and only warns about it.
            Preset::AudioFlac if bits > 24 => add(words, &["-c:a", "flac", "-strict", "-2", "-sample_fmt", "s32", "-bits_per_raw_sample", "32"]),
            Preset::AudioFlac => add(words, &["-c:a", "flac", "-sample_fmt", if bits > 16 { "s32" } else { "s16" }]),
            _ => add(words, &["-c:a", plain_samples(self.info.is_float, bits)]),
        }
        if !copies && matches!(self.options.preset, Preset::AudioFlac | Preset::AudioWav) {
            self.resampled(words);
        }
        match self.options.preset {
            // Windows does not read the texts of the newer version.
            Preset::AudioMp3 => add(words, &["-id3v2_version", "3", "-f", "mp3"]),
            Preset::AudioM4a => add(words, &["-movflags", "+faststart", "-f", "ipod"]),
            Preset::AudioFlac => add(words, &["-f", "flac"]),
            Preset::AudioOpus => add(words, &["-f", "opus"]),
            // A longer file than 4 GB needs another header.
            _ => add(words, &["-rf64", "auto", "-f", "wav"]),
        }
    }

    /// For moving pictures, everything that is not wanted has to stay out of the filters: the one that looks for the best colors
    /// goes by all that it gets to see.
    fn moving(&self, way: Way, piece: Option<&Piece>) -> (Vec<String>, String) {
        let ((first, rest), until) = piece.map_or((self.seek(way), self.span.end), |piece| ((piece.start, 0.0), piece.end));
        let mut before = Vec::new();
        time(&mut before, "-ss", Some(first));
        time(&mut before, "-t", until.map(|end| end - first));
        let (fps, width) = (self.options.gif_fps.clamp(1, 50), self.options.gif_width);
        let is_gif = self.info.is_animated_gif;
        let scale = match width {
            0 if is_gif => None,
            0 => Some("scale='trunc(iw*sar/2)*2':'trunc(ih/2)*2':flags=lanczos,setsar=1".to_string()),
            _ if is_gif => Some(format!("scale='min(iw,{width})':-1:flags=lanczos")),
            // Nobody who shows these knows anything about pixels that are not square.
            _ => Some(format!("scale='max(2,trunc(min(iw*sar,{width})/2)*2)':'max(2,trunc(ow/dar/2)*2)':flags=lanczos,setsar=1")),
        };
        // The length above is counted from the first picture that comes, which may be later than the place that was looked for.
        let end = self.span.end.map(|end| format!(":end={:.6}", end - first)).unwrap_or_default();
        let filters = [
            (rest > 0.0).then(|| format!("trim=start={rest:.6}{end},setpts=PTS-STARTPTS")),
            // More pictures than there are would only take up room. Those of a piece are counted from where it begins, whenever its first one comes.
            self.fewer_pictures(Some(fps)).map(|filter| if piece.is_some() { format!("{filter}:start_time=0") } else { filter }),
            self.crop_filter(),
            scale,
            self.to_usual_light(),
        ];
        let filter = filters.into_iter().flatten().collect::<Vec<_>>().join(",");
        (before, if filter.is_empty() { "null".into() } else { filter })
    }

    /// Cuts a moving picture into up to so many pieces of the same length, which several ffmpegs can make at the same time. `None` if it is too
    /// short for that, or if nobody knows for certain which pictures would get into which piece.
    fn pieces(&self, way: Way, most: usize) -> Option<Vec<Piece>> {
        /// With fewer pictures, it takes longer to start another ffmpeg than to make them.
        const LEAST: usize = 12;
        let info = self.info;
        if !self.options.preset.is_moving_picture() || info.is_animated_gif || info.needs_coarse_seek || way.from_beginning {
            return None;
        }
        let fps = self.options.gif_fps.clamp(1, 50);
        let rate = info.rate.filter(|rate| *rate > 0.0)?;
        let is_thinned = self.fewer_pictures(Some(fps)).is_some();
        // Whoever begins while a picture is held does not get to see it, and the filter would fill the gap with the one that only comes after it.
        if !info.has_no_holds {
            return None;
        }
        let pace = if is_thinned { fps as f64 } else { rate };
        let all = (self.span.length()? * pace).round() as usize;
        let count = most.min(all / LEAST);
        if count < 2 {
            return None;
        }
        let each = all.div_ceil(count);
        // Never right where a picture begins, because then it would depend on how times are rounded in which piece it is.
        let early = if is_thinned { 0.1 } else { 0.5 } / rate;
        let begin = |at: usize| beginning(if at == 0 { self.span.start } else { self.span.start + (at * each) as f64 / pace - early });
        let piece = |at: usize| Piece {
            start: begin(at),
            end: if at + 1 < count { Some(begin(at + 1)) } else { self.span.end },
            pictures: is_thinned.then(|| each.min(all - at * each)),
        };
        // Rounded up, there may be nothing left for the last one.
        ((count - 1) * each < all).then(|| (0..count).map(piece).collect())
    }

    /// How many ffmpegs may work at the same time. Each of them keeps some pictures of the original and some of its own.
    fn helpers(&self, processors: usize, free: u64) -> usize {
        const MOST: usize = 8;
        /// More than these do not make it any faster. Only the best colors are so slow that it is worth more.
        const MOST_OF_GIF: usize = 4;
        let most = if self.options.preset == Preset::Gif && self.options.quality != Quality::Best { MOST_OF_GIF } else { MOST };
        let (width, height) = self.info.size.unwrap_or((3840, 2160));
        let each = (160 << 20) + width as u64 * height as u64 * 60;
        (processors / 2).min((free / 2 / each) as usize).min(most)
    }

    /// How the best colors are looked for, and how the pictures are drawn with them.
    fn colors(&self) -> (&'static str, &'static str) {
        match self.options.quality {
            // Looks smoothest, and takes the most room.
            Quality::Best => ("palettegen=max_colors=256:stats_mode=full", "paletteuse=dither=sierra2_4a:diff_mode=rectangle"),
            Quality::High => ("palettegen=max_colors=256:stats_mode=diff", "paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle"),
            Quality::Normal => ("palettegen=max_colors=192:stats_mode=diff", "paletteuse=dither=bayer:bayer_scale=2:diff_mode=rectangle"),
            // Dots of other colors take up most of the room.
            Quality::Small => ("palettegen=max_colors=64:stats_mode=diff", "paletteuse=dither=none:diff_mode=rectangle"),
        }
    }

    fn webp(&self, way: Way, piece: Option<&Piece>) -> Words {
        let (before, filter) = self.moving(way, piece);
        let quality = match self.options.quality {
            Quality::Best => "90",
            Quality::High => "82",
            Quality::Normal => "75",
            Quality::Small => "55",
        };
        // Unlike in a GIF, this is how often it is shown altogether.
        let times = if self.options.loop_once { "1" } else { "0" };
        // Only a GIF can be transparent.
        let pixels = if self.info.is_animated_gif { "yuva420p" } else { "yuv420p" };
        let mut after = Vec::new();
        add(&mut after, &["-map", "0:V:0", "-an", "-vf", &filter, "-c:v", "libwebp", "-quality", quality, "-pix_fmt", pixels, "-loop", times, "-f", "webp"]);
        Words { before, after }
    }
}

/// Files are about as large as with `crf` on the processor, and look nearly as good. Measured with NVIDIA, and close to that for the others.
fn on_gpu(encoder: &str, crf: u32, words: &mut Vec<String>) {
    let number = |more: u32| (crf + more).to_string();
    add(words, &["-c:v", encoder]);
    match encoder.rsplit('_').next() {
        Some("nvenc") => add(words, &["-preset", "p5", "-tune", "hq", "-rc", "vbr", "-cq", &number(if encoder.starts_with("h264") { 4 } else { 3 }), "-b:v", "0"]),
        Some("qsv") => add(words, &["-preset", "medium", "-global_quality", &number(3)]),
        Some("amf") => {
            add(words, &["-quality", "balanced", "-rc", "cqp", "-qp_i", &number(1), "-qp_p", &number(3)]);
            // The one for HEVC has no such pictures.
            if encoder.starts_with("h264") {
                add(words, &["-qp_b", &number(5)]);
            }
        }
        _ => {}
    }
}

/// What ffmpeg calls samples that are not packed.
fn plain_samples(is_float: bool, bits: u32) -> &'static str {
    match (is_float, bits) {
        (true, ..=32) => "pcm_f32le",
        (true, _) => "pcm_f64le",
        (false, ..=8) => "pcm_u8",
        (false, ..=16) => "pcm_s16le",
        (false, ..=24) => "pcm_s24le",
        (false, ..=32) => "pcm_s32le",
        (false, _) => "pcm_s64le",
    }
}

// ---- what has come out of it ----

/// Pictures or sound of a new file, in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Part {
    /// So much later than the file itself.
    begins: f64,
    seconds: f64,
}

/// What there really is in a new file. ffmpeg may be content with one that has nothing but a header, and with one without pictures.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Made {
    pictures: Option<Part>,
    /// Of several tracks, the one that ends last.
    sound: Option<Part>,
    /// The tracks with sound that are over before there are any pictures, as in [`Way::left_out`], but counted in the new file.
    early: u64,
}

/// One bit for each of these.
fn bits(numbers: impl Iterator<Item = usize>) -> u64 {
    numbers.filter_map(|at| 1u64.checked_shl(at as u32)).fold(0, |all, bit| all | bit)
}

type Place = (u64, u64);

impl Made {
    /// The same as [`Made::of`] if nobody cancels it.
    #[cfg(test)]
    fn read(path: &Path, preset: Preset) -> Option<Made> {
        Made::of(path, preset, &Control::default())
    }

    /// `None` if it is damaged, if there is nothing in it, or if somebody has cancelled it.
    fn of(path: &Path, preset: Preset, control: &Control) -> Option<Made> {
        let file = File::open(path).ok()?;
        let only = |seconds: f64| Some(Part { begins: 0.0, seconds });
        if preset == Preset::Gif {
            return Some(Made { pictures: only(gif_seconds(&mut BufReader::with_capacity(BLOCK, file), control).ok()??), ..Default::default() });
        }
        let source = Held::of(file).ok()?;
        Some(match preset {
            Preset::Mp4Compat | Preset::Mp4Small | Preset::AudioM4a => return in_mp4(&source),
            Preset::Gif | Preset::AnimWebp => Made { pictures: only(webp_seconds(&source)?), ..Default::default() },
            Preset::AudioMp3 => Made { sound: only(mp3_seconds(&source)?), ..Default::default() },
            Preset::AudioFlac => Made { sound: only(flac_seconds(&source)?), ..Default::default() },
            Preset::AudioOpus => Made { sound: only(opus_seconds(&source)?), ..Default::default() },
            Preset::AudioWav => Made { sound: only(Wave::read(&source)?.seconds).filter(|part| part.seconds > 0.0), ..Default::default() },
        })
    }

    fn has_what_it_needs(&self, preset: Preset) -> bool {
        if preset.is_sound() { self.sound.is_some() } else { self.pictures.is_some() }
    }

    /// How long it plays.
    fn seconds(&self) -> f64 {
        [self.pictures, self.sound].into_iter().flatten().map(|part| part.begins + part.seconds).fold(0.0, f64::max)
    }
}

/// The first box at the end of this path.
fn inner(source: &dyn Source, mut place: Place, path: &[&[u8; 4]]) -> Option<Place> {
    for name in path {
        let mut found = None;
        boxes(source, place.0, place.1, |kind, from, to| {
            found = (kind == **name).then_some((from, to));
            found.is_none()
        });
        place = found?;
    }
    Some(place)
}

/// How many ticks a second has, which stands behind two dates of either length.
fn ticks_of(source: &dyn Source, (from, _): Place) -> Option<f64> {
    let is_long = bytes::<1>(source, from)? == [1];
    let ticks = u32::from_be_bytes(bytes(source, from + if is_long { 20 } else { 12 })?);
    (ticks > 0).then_some(ticks as f64)
}

/// How the samples of a track follow each other: so many of them that take so many ticks each.
fn runs_of(source: &dyn Source, track: Place) -> Option<Vec<(u64, u64)>> {
    let (from, to) = inner(source, track, &[b"mdia", b"minf", b"stbl", b"stts"])?;
    let mut runs = util::try_vec((to - from).min(64 << 20) as usize)?;
    let count = source.read_at(&mut runs, from, &PATIENT).ok()?;
    let number = |run: &[u8; 8], at: usize| u32::from_be_bytes([run[at], run[at + 1], run[at + 2], run[at + 3]]) as u64;
    Some(runs[..count].get(8..)?.as_chunks::<8>().0.iter().map(|run| (number(run, 0), number(run, 4))).collect())
}

/// Whether all pictures of an MP4 file are there for the same time. `None` if it does not say so, also because it comes in pieces, or if not
/// everything could be read that it says about them.
fn has_steady_pictures(source: &dyn Source) -> Option<bool> {
    /// Times are often rounded to milliseconds, and are 33 and 34 of them in turn then.
    const ROUNDED: f64 = 0.00101;
    let moov = inner(source, (0, source.size()?), &[b"moov"])?;
    let (mut film, mut is_in_pieces) = (None, false);
    boxes(source, moov.0, moov.1, |kind, from, to| {
        is_in_pieces |= &kind == b"mvex";
        if &kind == b"trak" && film.is_none() {
            let is_film = inner(source, (from, to), &[b"mdia", b"hdlr"]).and_then(|(from, _)| bytes::<4>(source, from + 8)).is_some_and(|kind| &kind == b"vide");
            film = is_film.then_some((from, to));
        }
        true
    });
    let film = film.filter(|_| !is_in_pieces)?;
    let clock = ticks_of(source, inner(source, moov, &[b"mvhd"])?)? as u32;
    Some(unevenness(source, film, clock)? <= ROUNDED)
}

/// Goes by the samples of each track and not by what the header says about the whole.
fn in_mp4(source: &dyn Source) -> Option<Made> {
    let moov = inner(source, (0, source.size()?), &[b"moov"])?;
    let (clock, mut tracks, mut pictures, mut sounds) = (ticks_of(source, inner(source, moov, &[b"mvhd"])?)?, Vec::new(), None, Vec::new());
    boxes(source, moov.0, moov.1, |kind, from, to| {
        tracks.extend((&kind == b"trak").then_some((from, to)));
        true
    });
    for track in tracks {
        let Some((from, _)) = inner(source, track, &[b"mdia", b"hdlr"]) else { continue };
        let is_sound = match &bytes::<4>(source, from + 8)? {
            b"vide" => false,
            b"soun" => true,
            _ => continue,
        };
        let ticks = ticks_of(source, inner(source, track, &[b"mdia", b"mdhd"])?)?;
        let (samples, length) = runs_of(source, track)?.iter().fold((0, 0), |(samples, length), (count, each)| (samples + count, length + count * each));
        // A track that begins later has a hole at the beginning of its list.
        let hole = inner(source, track, &[b"edts", b"elst"]).and_then(|(from, _)| {
            let [version, _, _, _, _, _, _, count] = bytes(source, from)?;
            let (length, begin) = match version {
                1 => (u64::from_be_bytes(bytes(source, from + 8)?), i64::from_be_bytes(bytes(source, from + 16)?)),
                _ => (u32::from_be_bytes(bytes(source, from + 8)?) as u64, i32::from_be_bytes(bytes(source, from + 12)?) as i64),
            };
            (count > 0 && begin == -1).then_some(length as f64 / clock)
        });
        let part = (samples > 0).then(|| Part { begins: hole.unwrap_or(0.0), seconds: length as f64 / ticks });
        if is_sound {
            sounds.push(part);
        } else {
            pictures = pictures.or(part);
        }
    }
    let end = |part: &Part| part.begins + part.seconds;
    let is_early = |sound: &Option<Part>| sound.zip(pictures).is_some_and(|(sound, pictures)| end(&sound) < pictures.begins);
    let early = bits(sounds.iter().enumerate().filter(|(_, sound)| is_early(sound)).map(|(at, _)| at));
    Some(Made { pictures, sound: sounds.into_iter().flatten().max_by(|a, b| end(a).total_cmp(&end(b))), early })
}

/// ffmpeg writes a silent piece at the beginning that says how many others follow.
fn mp3_seconds(source: &dyn Source) -> Option<f64> {
    const KILOBITS: [[u64; 15]; 2] = [
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    let at = match bytes::<10>(source, 0)? {
        // Seven bits of each byte count.
        [b'I', b'D', b'3', _, _, _, a, b, c, d] => [a, b, c, d].iter().fold(0, |size, byte| size << 7 | *byte as u64 & 0x7F) + 10,
        _ => 0,
    };
    let [0xFF, second, third, fourth] = bytes(source, at)? else { return None };
    if second & 0xE6 != 0xE2 {
        return None;
    }
    let (is_first, is_mono) = (second >> 3 & 3 == 3, fourth >> 6 == 3);
    let samples = [44_100, 48_000, 32_000].get((third >> 2 & 3) as usize)? >> [2, 0, 1, 0][(second >> 3 & 3) as usize];
    let each = if is_first { 1152 } else { 576 };
    let behind = match (is_first, is_mono) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    let list = bytes::<12>(source, at + 4 + behind).filter(|list| matches!(&list[..4], b"Xing" | b"Info") && list[7] & 1 == 1);
    if let Some([.., a, b, c, d]) = list {
        let count = u32::from_be_bytes([a, b, c, d]);
        return (count > 0).then_some(count as f64 * each as f64 / samples as f64);
    }
    // All pieces are as large as the first one, or at least nobody says anything else.
    let kilobits = *KILOBITS[!is_first as usize].get((third >> 4) as usize).filter(|kilobits| **kilobits > 0)?;
    Some((source.size()? - at) as f64 / (kilobits * 125) as f64)
}

fn flac_seconds(source: &dyn Source) -> Option<f64> {
    let start: [u8; 26] = bytes(source, 0)?;
    // Only after everything is packed, ffmpeg goes back and writes here how much it was.
    let about = u64::from_be_bytes(start[18..].try_into().ok()?);
    let (rate, count) = (about >> 44, about & 0xF_FFFF_FFFF);
    (start.starts_with(b"fLaC") && rate > 0 && count > 0).then_some(count as f64 / rate as f64)
}

/// Every page of an Ogg file says how many samples there are until its end.
fn opus_seconds(source: &dyn Source) -> Option<f64> {
    /// No page is longer than half of that.
    const END: u64 = 128 << 10;
    let start: [u8; 27] = bytes(source, 0)?;
    let head: [u8; 12] = bytes(source, 27 + start[26] as u64)?;
    if !start.starts_with(b"OggS") || !head.starts_with(b"OpusHead") {
        return None;
    }
    let size = source.size()?;
    let mut end = util::try_vec(size.min(END) as usize)?;
    let count = source.read_at(&mut end, size - size.min(END), &PATIENT).ok()?;
    // One on which nothing ends has the largest number there is.
    let pages = end[..count].windows(14).filter(|page| page.starts_with(b"OggS\0"));
    let last = pages.filter_map(|page| page[6..].try_into().ok().map(u64::from_le_bytes)).rfind(|samples| *samples != u64::MAX)?;
    // What the decoder needs to begin is not heard.
    let samples = last.saturating_sub(u16::from_le_bytes([head[10], head[11]]) as u64);
    (samples > 0).then_some(samples as f64 / 48_000.0)
}

/// `None` if there is not a single picture in it.
fn gif_seconds(file: &mut BufReader<impl Read + Seek>, control: &Control) -> io::Result<Option<f64>> {
    fn take<const N: usize>(file: &mut impl Read) -> io::Result<[u8; N]> {
        let mut data = [0; N];
        file.read_exact(&mut data).map(|()| data)
    }
    // Sizes of lists of colors are powers of two.
    let colors = |flags: u8| if flags & 0x80 == 0 { 0 } else { 3 * (2 << (flags & 7)) };
    let head: [u8; 13] = take(file)?;
    if !head.starts_with(b"GIF8") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    file.seek_relative(colors(head[10]))?;
    let (mut pictures, mut seconds) = (0, 0.0);
    loop {
        proceed(control)?;
        match take::<1>(file)? {
            [0x21] => {
                if take::<1>(file)? == [0xF9] {
                    let [_, _, low, high, _] = take(file)?;
                    // Nobody shows them faster than that.
                    let time = u16::from_le_bytes([low, high]);
                    seconds += if time < 2 { 0.1 } else { time as f64 / 100.0 };
                }
                skip(file, control)?;
            }
            [0x2C] => {
                let about: [u8; 9] = take(file)?;
                file.seek_relative(colors(about[8]) + 1)?;
                skip(file, control)?;
                pictures += 1;
            }
            [0x3B] => return Ok((pictures > 0).then_some(seconds)),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

fn is_different() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// What a WebP file says about its size does not get larger than that, and nobody reads one that says so.
const MOST_OF_WEBP: u32 = u32::MAX - 9;

fn most_of_webp() -> u32 {
    #[cfg(test)]
    if let Some(most) = tests::MOST.get() {
        return most;
    }
    MOST_OF_WEBP
}

/// It would be as large if a single ffmpeg made it.
fn webp_too_large() -> Error {
    Error::Other(tr("결과 WebP 파일이 최대 크기(4GB)를 넘습니다. 크기·프레임·길이를 줄여 주세요.", "The WebP file would exceed the 4 GB limit. Try a smaller size, frame rate, or duration.").into())
}

/// Whether a WebP file has more than `most` bytes after what it says about its size, or says so.
fn is_too_large(path: &Path, most: u32) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let (size, mut start) = (file.metadata()?.len(), [0; 8]);
    if size < 8 {
        return Ok(false);
    }
    file.read_exact(&mut start)?;
    let [_, _, _, _, said @ ..] = start;
    Ok((size - 8).max(u32::from_le_bytes(said) as u64) > most as u64)
}

/// The same as [`join_gifs`] for WebP files with moving pictures, in which each picture is complete. Nothing is written that would make it say
/// that it has more than `most` bytes, and the error is [`io::ErrorKind::FileTooLarge`] then.
fn join_webps(paths: &[PathBuf], target: &mut (impl Write + Seek), most: u32, control: &Control) -> io::Result<usize> {
    proceed(control)?;
    let (mut head, mut count, mut size) = (Vec::new(), 0, 4u32);
    let mut grow = |more: u64| {
        size = u32::try_from(size as u64 + more).ok().filter(|size| *size <= most).ok_or(io::ErrorKind::FileTooLarge)?;
        io::Result::Ok(size)
    };
    target.write_all(b"RIFF\0\0\0\0WEBP")?;
    for (at, path) in paths.iter().enumerate() {
        let file = File::open(path)?;
        let (mut left, mut file) = (file.metadata()?.len(), BufReader::with_capacity(BLOCK, file));
        let mut start = [0; 12];
        file.read_exact(&mut start)?;
        if !start.starts_with(b"RIFF") || !start.ends_with(b"WEBP") {
            return Err(is_different());
        }
        left -= start.len() as u64;
        let (mut own, mut has_pictures) = (Vec::new(), false);
        while left >= 8 {
            proceed(control)?;
            let mut start = [0; 8];
            file.read_exact(&mut start)?;
            let [a, b, c, d, length @ ..] = start;
            let length = 8 + (u32::from_le_bytes(length) as u64).next_multiple_of(2);
            left = left.checked_sub(length).ok_or_else(is_different)?;
            file.seek_relative(-8)?;
            match &[a, b, c, d] {
                b"VP8X" | b"ANIM" if !has_pictures && own.len() as u64 + length <= BLOCK as u64 => _ = (&mut file).take(length).read_to_end(&mut own)?,
                b"ANMF" => {
                    // By now everything is known that has to be the same in all of them.
                    if !std::mem::replace(&mut has_pictures, true) {
                        if at == 0 {
                            grow(own.len() as u64)?;
                            target.write_all(&own)?;
                            head = std::mem::take(&mut own);
                        } else if head != own {
                            return Err(is_different());
                        }
                    }
                    grow(length)?;
                    copy(&mut file, length, target, control)?;
                    count += 1;
                }
                _ => return Err(is_different()),
            }
        }
        if !has_pictures {
            return Err(is_different());
        }
    }
    let size = grow(0)?;
    proceed(control)?;
    target.seek(io::SeekFrom::Start(4))?;
    target.write_all(&size.to_le_bytes())?;
    Ok(count)
}

/// A single picture does not say how long it is there.
fn webp_seconds(source: &dyn Source) -> Option<f64> {
    let start: [u8; 12] = bytes(source, 0)?;
    if !start.starts_with(b"RIFF") || &start[8..] != b"WEBP" {
        return None;
    }
    let (mut at, end, mut seconds) = (12, source.size()?, None);
    while at + 8 <= end {
        let [a, b, c, d, length @ ..] = bytes::<8>(source, at)?;
        match &[a, b, c, d] {
            b"ANMF" => {
                let [low, middle, high] = bytes(source, at + 8 + 12)?;
                *seconds.get_or_insert(0.0) += u32::from_le_bytes([low, middle, high, 0]) as f64 / 1000.0;
            }
            b"VP8 " | b"VP8L" => _ = seconds.get_or_insert(0.0),
            _ => {}
        }
        at += 8 + (u32::from_le_bytes(length) as u64).next_multiple_of(2);
    }
    seconds
}

// ---- the work ----

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EncodeProgress {
    /// From 0 to 1. `None` if nobody knows how long the original is.
    pub fraction: Option<f64>,
    /// So many seconds of the new file are there.
    pub done: f64,
    /// So many times as fast as it would play.
    pub speed: Option<f64>,
    /// In seconds.
    pub remaining: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EncodeOutput {
    pub path: PathBuf,
    pub source_bytes: u64,
    pub bytes: u64,
    /// Nothing was packed anew, so it is as good as the original.
    pub was_copied: bool,
    /// A piece that begins at the last place before the wanted one where pictures can begin. A few seconds more may stand there.
    pub keyframe_note: bool,
    /// A good deal is missing at the end, although ffmpeg did not complain. The original may be damaged.
    pub is_short: bool,
    /// What else there is to be said about it: it is a little larger than somebody wanted it to be.
    pub note: Option<String>,
}

/// Makes the new file. Whoever stops it with `control` gets [`Error::Cancelled`], and nothing is left of it then.
pub fn encode_source(tool: &Path, source: &MediaSource, options: &EncodeOptions, control: &Control, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<EncodeOutput> {
    encode_source_with(tool, source, options, &|| working_gpu(tool, options.codec, control), control, on_progress)
}

/// `gpu` says which encoder of the graphics card there is, and is only asked if one is wanted.
fn encode_source_with(tool: &Path, source: &MediaSource, options: &EncodeOptions, gpu: &dyn Fn() -> Option<&'static str>, control: &Control, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<EncodeOutput> {
    if control.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let original = Original::of(source, control)?;
    let info = original.look_with(&|| Some(tool.to_path_buf()), control);
    // With a wrong password, or if the archive is damaged, nobody can recognize what comes out of it.
    let trouble = original.trouble(info.kind.is_none(), control);
    if control.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if let Some(e) = trouble {
        return Err(e);
    }
    let plan = Plan::new(options, &info).map_err(Error::Other)?;
    let folder = options.output_dir.as_deref().or(source.folder()).unwrap_or(Path::new("."));
    let work = Work { tool, original: &original, server: original.serve()?, plan: &plan, partial: Partial::new(folder)?, control, dropped_sound: AtomicBool::new(false) };
    let may_copy = plan.may_copy();
    let result = match may_copy.then(|| work.make(Way { copies: true, ..Default::default() }, on_progress)) {
        Some(Ok((made, way))) => Ok((made, !plan.packs_only_sound(way))),
        Some(Err(e)) if work.is_hopeless(&e) => Err(e),
        // Some old files cannot be copied into a new one, because their pictures have no times.
        _ => work.anew(if plan.may_use_gpu() { gpu() } else { None }, on_progress).map(|(made, _)| (made, false)),
    };
    // ffmpeg takes what is missing for the end, or complains about something that only follows from it.
    if let Some(e) = original.trouble(false, control).filter(|_| !control.is_cancelled()) {
        return Err(e);
    }
    let (made, was_copied) = result?;
    let dropped_sound = work.dropped_sound.load(Ordering::Relaxed);
    let Work { partial, server, .. } = work;
    drop(server);
    let bytes = partial.path.metadata().map_or(0, |about| about.len());
    let span = plan.span.is_cut().then(|| (plan.span.start, plan.span.until.unwrap_or(plan.span.start + made.seconds())));
    // Whoever has paused it does not find a new file until it goes on.
    if !control.proceed() {
        return Err(Error::Cancelled);
    }
    // From here on there is no way back, and nobody hears that it was cancelled if it is there after all.
    let _sealed = control.seal().ok_or(Error::Cancelled)?;
    let path = partial.finish(folder, &output_name(&original.name, options.preset, span), original.date)?;
    let skipped = dropped_sound.then(|| tr("FFmpeg가 지원하지 않는 오디오 트랙을 제외하고 변환했습니다.", "Skipped audio tracks that FFmpeg cannot decode.").to_string());
    let notes: Vec<String> = [too_large(options, bytes), skipped].into_iter().flatten().collect();
    Ok(EncodeOutput {
        path,
        source_bytes: original.bytes,
        bytes,
        was_copied,
        keyframe_note: was_copied && options.preset.is_mp4() && plan.span.is_cut(),
        is_short: plan.span.length().is_some_and(|length| made.seconds() < length * 0.98 - 1.0),
        note: (!notes.is_empty()).then(|| notes.join(" ")),
    })
}

/// It hardly ever happens, and whoever has waited for the file gets it nevertheless.
fn too_large(options: &EncodeOptions, bytes: u64) -> Option<String> {
    let most = options.target_mb.filter(|most| options.preset.is_mp4() && bytes > megabytes(*most))?;
    Some(trf!("{most} MB에 맞추려고 했지만 조금 넘었습니다. 꼭 맞춰야 하면 더 작은 용량으로 다시 변환해 주세요.", "It was meant to have {most} MB at most, but is a little larger. If that matters, convert it again with a smaller size."))
}

/// The same for a file in a folder.
#[cfg(test)]
pub fn encode(tool: &Path, source: &Path, options: &EncodeOptions, control: &Control, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<EncodeOutput> {
    encode_source(tool, &MediaSource::File(source.into()), options, control, on_progress)
}

#[cfg(test)]
fn encode_with(tool: &Path, source: &Path, options: &EncodeOptions, gpu: &dyn Fn() -> Option<&'static str>, control: &Control, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<EncodeOutput> {
    encode_source_with(tool, &MediaSource::File(source.into()), options, gpu, control, on_progress)
}

struct Work<'a> {
    tool: &'a Path,
    original: &'a Original,
    // Goes before the file, whose name is only free when nobody writes to it any more.
    server: Arc<Server>,
    plan: &'a Plan<'a>,
    partial: Partial,
    control: &'a Control,
    /// At least one extra audio track had no decoder in ffmpeg and was skipped so the rest could succeed.
    dropped_sound: AtomicBool,
}

/// Why nothing has come out of it that anybody could use.
enum Trouble {
    /// There is nothing in this piece, or pictures are missing.
    Nothing,
    /// Everything is fine, except that there is nothing on these tracks with sound in this piece of the film. As in [`Made::early`].
    NoSound(u64),
    /// ffmpeg has no decoder for one of the tracks. Keeps the real error and any input stream indices ffmpeg named.
    BadSound(Error, Vec<usize>),
    Failed(Error),
}

impl From<Error> for Trouble {
    fn from(e: Error) -> Trouble {
        Trouble::Failed(e)
    }
}

impl Work<'_> {
    /// Whether it would go wrong in any other way as well.
    fn is_hopeless(&self, e: &Error) -> bool {
        *e == Error::Cancelled || *e == webp_too_large() || self.server.failures() > 0
    }

    /// Packs everything anew. Whatever the graphics card has against it, the processor does it then.
    fn anew(&self, gpu: Option<&'static str>, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<(Made, Way)> {
        if gpu.is_some() {
            match self.make(Way { gpu, ..Default::default() }, on_progress) {
                Err(e) if !self.is_hopeless(&e) => self.partial.clear(),
                result => return result,
            }
        }
        self.make(Way::default(), on_progress)
    }

    /// What has come out of it.
    fn make(&self, way: Way, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<(Made, Way)> {
        match self.with_or_without_sound(way, on_progress) {
            // It has begun behind the picture that the first ones are drawn from. That takes longer, but then nothing is missing.
            Err(e) if self.plan.is_guess(way) && !self.is_hopeless(&e) => self.with_or_without_sound(Way { from_beginning: true, ..way }, on_progress),
            result => result,
        }
    }

    fn with_or_without_sound(&self, way: Way, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<(Made, Way)> {
        self.dropped_sound.store(false, Ordering::Relaxed);
        let mut way = way;
        let made = loop {
            let made = self.once(way, on_progress);
            let Err(trouble) = made else { break made };
            let more = match &trouble {
                Trouble::NoSound(empty) => {
                    // The others stay. Every time there are fewer of them, so this ends.
                    let sounds = self.plan.sounds(way).into_iter().enumerate();
                    bits(sounds.filter(|(to, _)| *to < u64::BITS as usize && empty >> to & 1 == 1).map(|(_, at)| at))
                }
                Trouble::BadSound(_, bad_streams) if self.plan.keeps_all() => {
                    let dropped = self.undecodable_tracks(bad_streams, way);
                    if dropped != 0 {
                        self.dropped_sound.store(true, Ordering::Relaxed);
                    }
                    dropped
                }
                _ => break Err(trouble),
            };
            if more == 0 {
                break Err(trouble);
            }
            way.left_out |= more;
        };
        made.map(|made| (made, way)).map_err(|trouble| match trouble {
            Trouble::Failed(e) | Trouble::BadSound(e, _) => e,
            Trouble::Nothing | Trouble::NoSound(_) => Error::Other(tr("고른 구간에 변환할 내용이 없습니다.", "There is nothing to convert in this piece.").into()),
        })
    }

    /// Finds which non-default audio track(s) ffmpeg cannot decode, leaving every decodable track (including AC-3, DTS, FLAC, Opus) intact.
    fn undecodable_tracks(&self, bad_streams: &[usize], way: Way) -> u64 {
        let sounds = self.plan.sounds(way);
        let default = self.plan.info.audio_at;
        // First map any input stream index ffmpeg explicitly named (e.g. `[aist#0:3/apple_apac ...]`) to its audio track index.
        if !bad_streams.is_empty() {
            if let Some(about) = answer(self.tool, &Input::Served(self.server.clone()), self.control) {
                let mut found = Vec::new();
                for (at, (line, _)) in about.tracks.iter().filter(|(line, _)| line.contains(": Audio: ")).enumerate() {
                    let idx = line.split(|c: char| !c.is_ascii_digit()).next().and_then(|digits| digits.parse::<usize>().ok());
                    if idx.is_some_and(|idx| bad_streams.contains(&idx)) && at != default && sounds.contains(&at) {
                        found.push(at);
                    }
                }
                let mask = bits(found.into_iter());
                if mask != 0 {
                    return mask;
                }
            }
        }
        // Fallback when ffmpeg did not name a stream index: probe each remaining extra audio track individually so valid tracks are never dropped.
        let mut undecodable = Vec::new();
        for at in sounds {
            if at == default {
                continue;
            }
            let mut command = self.command(&[]);
            command.args(["-t", "0.05", "-map", &format!("0:a:{at}"), "-vn", "-c:a", "pcm_s16le", "-f", "null", "NUL"]);
            if let Ok(ended) = run(command, None, self.control, &self.original.source.is_paused, |_| {}) {
                if !ended.is_good && has_no_decoder(&ended.said) {
                    undecodable.push(at);
                }
            }
        }
        bits(undecodable.into_iter())
    }

    fn once(&self, way: Way, on_progress: &mut dyn FnMut(EncodeProgress)) -> std::result::Result<Made, Trouble> {
        let (plan, failures) = (self.plan, self.server.failures());
        // What is copied and left out counts for ffmpeg as if it were there.
        let mut clock = Clock::new(plan.span.length(), if way.copies { plan.seek(way).1 } else { 0.0 });
        on_progress(clock.now(0.0, None));
        let result = self.attempt(way, &mut clock, on_progress);
        // ffmpeg takes it for the end of the file, and does not mind.
        if self.server.failures() != failures && !self.control.is_cancelled() {
            return Err(Error::Other(tr("원본 파일을 끝까지 읽지 못해서 변환을 그만두었습니다.", "The conversion was stopped because the original file could not be read to its end.").into()).into());
        }
        result?;
        if plan.options.preset == Preset::AnimWebp {
            let failed = |e: io::Error| Error::Other(trf!("결과 파일을 읽지 못했습니다: {}", "Could not read the output file: {}", os_message(&e)));
            if is_too_large(&self.partial.path, most_of_webp()).map_err(failed)? {
                return Err(webp_too_large().into());
            }
        }
        let made = Made::of(&self.partial.path, plan.options.preset, self.control);
        // What has not been read to its end is not empty.
        if !self.control.proceed() {
            return Err(Error::Cancelled.into());
        }
        // An empty film has a header as well.
        let made = made.filter(|made| made.has_what_it_needs(plan.options.preset)).ok_or(Trouble::Nothing)?;
        if (plan.is_guess(way) || way.gpu.is_some()) && plan.lacks_pictures(&made) {
            return Err(Trouble::Nothing);
        }
        // The last bit of sound in front of a silent piece is copied with it, and then there would be nothing to be seen until the pictures begin.
        if way.copies && made.early != 0 {
            return Err(Trouble::NoSound(made.early));
        }
        on_progress(EncodeProgress { fraction: Some(1.0), remaining: Some(0.0), ..clock.now(made.seconds(), clock.speed) });
        Ok(made)
    }

    fn attempt(&self, way: Way, clock: &mut Clock, on_progress: &mut dyn FnMut(EncodeProgress)) -> std::result::Result<(), Trouble> {
        if self.plan.rates(way).is_some() && !way.copies {
            return self.twice(way, clock, on_progress);
        }
        if !self.plan.options.preset.is_moving_picture() {
            let words = self.plan.words(way);
            let mut command = self.command(&words.before);
            command.args(["-progress", "pipe:1"]).args(words.after).arg(self.partial.argument());
            return self.run(command, None, |data| clock.feed(data, on_progress));
        }
        let mut palette = Vec::new();
        if self.plan.options.preset == Preset::Gif {
            // Twice through the original. Going through it once would mean to keep all of its pictures in the memory.
            let ((before, filter), (look, _)) = (self.plan.moving(way, None), self.plan.colors());
            let mut command = self.command(&before);
            command.args(["-map", "0:V:0", "-an", "-vf", &format!("{filter},{look}"), "-c:v", "png", "-f", "image2pipe", "pipe:1"]);
            self.run(command, None, |data| palette.extend_from_slice(data))?;
            if palette.is_empty() {
                return Err(Trouble::Nothing);
            }
        }
        if let Some(pieces) = self.pieces(way) {
            let result = self.in_pieces(way, &pieces, &palette, clock, on_progress);
            // Whatever has come of it, nobody wants a single ffmpeg to begin anew then.
            if !self.control.proceed() {
                return Err(Error::Cancelled.into());
            }
            match result {
                Err(Trouble::Failed(e)) if self.is_hopeless(&e) => return Err(e.into()),
                // Whatever is wrong with that, a single ffmpeg may still be able to do it.
                Err(_) => {
                    #[cfg(test)]
                    tests::GAVE_UP.set(true);
                    self.partial.clear();
                }
                Ok(()) => return Ok(()),
            }
        }
        self.draw(way, None, &palette, self.partial.argument(), |data| clock.feed(data, on_progress))
    }

    /// Makes a moving picture, or one piece of it. `palette` has the colors of a GIF.
    fn draw(&self, way: Way, piece: Option<&Piece>, palette: &[u8], target: std::ffi::OsString, follow: impl FnMut(&[u8])) -> std::result::Result<(), Trouble> {
        let pictures = piece.and_then(|piece| piece.pictures).map(|count| ["-frames:v".to_string(), count.to_string()]);
        if self.plan.options.preset != Preset::Gif {
            let words = self.plan.webp(way, piece);
            let mut command = self.command(&words.before);
            command.args(["-progress", "pipe:1"]).args(words.after).args(pictures.iter().flatten()).arg(target);
            return self.run(command, None, follow);
        }
        let ((before, filter), (_, draw)) = (self.plan.moving(way, piece), self.plan.colors());
        // How often it is shown once more. Only without that number it stands still at the end.
        let again = if self.plan.options.loop_once { "-1" } else { "0" };
        let mut command = self.command(&before);
        command.args(["-protocol_whitelist", "pipe", "-f", "png_pipe", "-i", "pipe:0", "-progress", "pipe:1"]);
        command.args(["-filter_complex", &format!("[0:V:0]{filter}[s];[s][1:v]{draw}"), "-loop", again, "-f", "gif"]);
        command.args(pictures.iter().flatten()).arg(target);
        self.run(command, Some(&|input: &mut dyn Write| input.write_all(palette)), follow)
    }

    /// An archive can only be read from one place at a time, so there is nothing to win.
    fn pieces(&self, way: Way) -> Option<Vec<Piece>> {
        #[cfg(test)]
        if tests::IN_ONE_GO.get() {
            return None;
        }
        let Body::File(_) = self.original.source.body else { return None };
        self.plan.pieces(way, self.plan.helpers(util::cpu_count(), util::memory().1))
    }

    /// Neither the filter that gives a GIF its colors nor the encoder for WebP uses more than one processor. So several ffmpegs make a piece each,
    /// and then these are put behind each other without packing them once more.
    fn in_pieces(&self, way: Way, pieces: &[Piece], palette: &[u8], clock: &mut Clock, on_progress: &mut dyn FnMut(EncodeProgress)) -> std::result::Result<(), Trouble> {
        let session = Session::new().map_err(|e| Error::io(tr("임시 폴더를 만들지", "create a temporary folder"), &crate::portable::temp(), &e))?;
        let paths: Vec<PathBuf> = (0..pieces.len()).map(|at| session.root.join(format!("{at}.tmp"))).collect();
        // How many seconds of each are there, and how fast it goes on.
        let states = Mutex::new(vec![(0.0, 0.0); pieces.len()]);
        std::thread::scope(|scope| {
            let make = |at: usize| {
                let (mut own, states, path) = (Clock::new(None, 0.0), &states, &paths[at]);
                let made = self.draw(way, Some(&pieces[at]), palette, [std::ffi::OsStr::new("file:"), path.as_os_str()].into_iter().collect(), |data| {
                    own.feed(data, &mut |progress| lock(states)[at] = (progress.done, progress.speed.unwrap_or(0.0)));
                });
                lock(states)[at].1 = 0.0;
                made
            };
            let mut workers = Vec::new();
            for at in 0..pieces.len() {
                let worker = std::thread::Builder::new().spawn_scoped(scope, move || make(at));
                workers.push(worker.map_err(|e| Trouble::Failed(Error::Other(os_message(&e))))?);
            }
            while workers.iter().any(|worker| !worker.is_finished()) {
                std::thread::sleep(Duration::from_millis(30));
                let (done, speed) = lock(&states).iter().fold((0.0, 0.0), |all, state| (all.0 + state.0, all.1 + state.1));
                (clock.done, clock.speed) = (done, Some(speed).filter(|speed| *speed > 0.0).or(clock.speed));
                on_progress(clock.now(clock.done, clock.speed));
            }
            workers.into_iter().try_for_each(|worker| worker.join().unwrap_or(Err(Trouble::Nothing)))
        })?;
        let failed = |e: io::Error| Trouble::Failed(Error::io(tr("새 파일을 쓰지", "write the new file"), &self.partial.path, &e));
        let mut target = File::create(&self.partial.path).map_err(failed)?;
        #[cfg(test)]
        tests::before_join(&paths, self.control);
        let is_gif = self.plan.options.preset == Preset::Gif;
        let joined = if is_gif { join_gifs(&paths, &mut target, self.control) } else { join_webps(&paths, &mut target, most_of_webp(), self.control) };
        #[cfg(test)]
        tests::after_join(&paths, self.control);
        let count = joined.map_err(|e| if !is_gif && e.kind() == io::ErrorKind::FileTooLarge { webp_too_large().into() } else { failed(e) })?;
        // One more or less in each does not matter, because pictures may begin right where it was cut.
        let wanted = pieces.iter().map(|piece| piece.pictures).sum::<Option<usize>>();
        if wanted.is_some_and(|wanted| wanted.abs_diff(count) > pieces.len()) { Err(Trouble::Nothing) } else { Ok(()) }
    }
    /// Looks at all pictures first, and shares out the room between them when it goes through them again.
    ///
    /// With H.264, a few seconds may still get twice as large as they should, while long films hardly ever do. So what is too large is made
    /// once more without letting any second have more than its share. The encoder for HEVC is exact by itself, and would only get worse by that.
    fn twice(&self, way: Way, clock: &mut Clock, on_progress: &mut dyn FnMut(EncodeProgress)) -> std::result::Result<(), Trouble> {
        // What it remembers of them goes away with this, whichever way it ends.
        let session = Session::new().map_err(|e| Error::io(tr("임시 폴더를 만들지", "create a temporary folder"), &crate::portable::temp(), &e))?;
        #[cfg(test)]
        tests::REMEMBERED.set(Some(session.root.clone()));
        let most = megabytes(self.plan.options.target_mb.unwrap_or_default());
        // Whoever looks on never sees it go back.
        let mut last = EncodeProgress::default();
        let mut forward = |progress: EncodeProgress| {
            let is_further = progress.fraction >= last.fraction;
            last = if is_further { progress } else { EncodeProgress { speed: progress.speed, remaining: progress.remaining, ..last } };
            on_progress(last);
        };
        for pass in [1, 2, 3] {
            let is_small = || self.partial.path.metadata().is_ok_and(|about| about.len() <= most);
            if pass == 3 && (self.plan.options.codec == VideoCodec::Hevc || is_small()) {
                break;
            }
            clock.begin(pass.min(2));
            let words = self.plan.words(Way { pass, ..way });
            let mut command = self.command(&words.before);
            command.current_dir(&session.root).args(["-progress", "pipe:1"]).args(words.after);
            command.arg(if pass == 1 { "NUL".into() } else { self.partial.argument() });
            self.run(command, None, |data| clock.feed(data, &mut forward))?;
        }
        Ok(())
    }

    /// Everything until the original.
    fn command(&self, before: &[String]) -> Command {
        let mut command = ffmpeg::quiet(self.tool);
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        // The empty file that it writes to is there already, and is ours.
        command.args(["-y", "-nostats", "-loglevel", "error"]).args(NOTHING_IS_WRONG).args(before);
        let formats = if self.plan.info.is_animated_gif { format!("{FILMS},gif") } else { FILMS.to_string() };
        command.args(["-protocol_whitelist", "http,tcp,pipe", "-format_whitelist", &formats, "-i", &self.server.address()]);
        command
    }

    fn run(&self, command: Command, feed: Option<&Feed>, take: impl FnMut(&[u8])) -> std::result::Result<(), Trouble> {
        let ended = run(command, feed, self.control, &self.original.source.is_paused, take)?;
        if ended.is_good {
            return Ok(());
        }
        let failed = || Error::Other(reason(&ended.said.replace(&self.server.address(), &self.original.name)));
        Err(what_is_empty(&ended.said).unwrap_or_else(|| if has_no_decoder(&ended.said) { Trouble::BadSound(failed(), bad_input_streams(&ended.said)) } else { Trouble::Failed(failed()) }))
    }
}

fn has_no_decoder(said: &str) -> bool {
    said.contains("no decoder found") || said.contains("Decoder (codec") && said.contains("not found")
}

/// Extracts input stream indices from ffmpeg diagnostics such as `[aist#0:3/apple_apac @ ...] Decoding requested, but no decoder found`
/// or `Decoder (codec ...) not found for input stream #0:3`.
fn bad_input_streams(said: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for line in said.lines().filter(|line| has_no_decoder(line)) {
        for prefix in ["aist#0:", "input stream #0:"] {
            if let Some(rest) = line.split_once(prefix).map(|(_, rest)| rest) {
                if let Some(idx) = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|digits| digits.parse::<usize>().ok()) {
                    if !found.contains(&idx) {
                        found.push(idx);
                    }
                }
            }
        }
    }
    found
}

/// Otherwise ffmpeg is content with a file that has nothing but a header, and with a film that has lost its pictures.
const NOTHING_IS_WRONG: [&str; 2] = ["-abort_on", "empty_output+empty_output_stream"];

/// "[aost#0:1/aac @ 00000208f43ff8c0] Empty output stream". `None` if it complains about anything else before that, because then this only
/// follows from it.
fn what_is_empty(said: &str) -> Option<Trouble> {
    const EMPTY: &str = "Empty output stream";
    let lines: Vec<&str> = said.lines().filter(|line| !line.trim().is_empty()).collect();
    if !lines.first()?.contains(EMPTY) {
        return None;
    }
    // Sound always comes behind the pictures, and if it is alone, it is the first one.
    let sound_of = |line: &&str| {
        let rest = line.split_once("0:").filter(|_| line.contains(EMPTY))?.1;
        rest.split(|c: char| !c.is_ascii_digit()).next()?.parse::<usize>().ok()?.checked_sub(1)
    };
    let sounds: Option<Vec<usize>> = lines.iter().map(sound_of).collect();
    Some(sounds.map_or(Trouble::Nothing, |sounds| Trouble::NoSound(bits(sounds.into_iter()))))
}

/// What ffmpeg complains about first is what has gone wrong. Everything after that only follows from it.
fn reason(said: &str) -> String {
    if said.contains("No space left on device") {
        return tr("디스크 공간이 부족해서 변환하지 못했습니다.", "It could not be converted because the disk is full.").into();
    }
    // "[libx264 @ 000001d2f765c800] width not divisible by 2"
    let plain = |line: &str| line.trim().strip_prefix('[').and_then(|rest| rest.split_once("] ")).map_or(line.trim(), |(_, rest)| rest).trim().to_string();
    match said.lines().map(plain).find(|line| !line.is_empty()) {
        Some(line) => trf!("변환하지 못했습니다.\nFFmpeg: {line}", "It could not be converted.\nFFmpeg: {line}"),
        None => tr("변환하지 못했습니다. FFmpeg가 까닭을 알려 주지 않았습니다.", "It could not be converted, and FFmpeg does not say why.").into(),
    }
}

/// Reads how far ffmpeg has come: lines like "out_time_us=2000000", and after each round one with "progress=".
struct Clock {
    length: Option<f64>,
    /// So much of what ffmpeg counts does not get into the new file.
    skipped: f64,
    pending: Vec<u8>,
    done: f64,
    speed: Option<f64>,
    /// How often it goes through the film, and how often it has done so already.
    rounds: (f64, f64),
}

impl Clock {
    fn new(length: Option<f64>, skipped: f64) -> Clock {
        Clock { length, skipped, pending: Vec::new(), done: 0.0, speed: None, rounds: (1.0, 0.0) }
    }

    /// The first or the second of two times, each of which is half of the work.
    fn begin(&mut self, pass: u8) {
        *self = Clock { rounds: (2.0, pass as f64 - 1.0), ..Clock::new(self.length, self.skipped) };
    }

    fn now(&self, done: f64, speed: Option<f64>) -> EncodeProgress {
        let length = self.length.filter(|length| *length > 0.0);
        let (all, over) = self.rounds;
        // As if everything took half as long, so that it still ends where the film does.
        let (done, speed) = match length {
            Some(length) if all > 1.0 => ((over * length + done.min(length)) / all, speed.map(|speed| speed / all)),
            _ => (done, speed),
        };
        let remaining = length.zip(speed).map(|(length, speed)| (length - done).max(0.0) / speed);
        // The end is only there when the file has got its name.
        EncodeProgress { fraction: length.map(|length| (done / length).clamp(0.0, 0.999)), done, speed, remaining }
    }

    fn feed(&mut self, data: &[u8], on_progress: &mut dyn FnMut(EncodeProgress)) {
        self.pending.extend_from_slice(data);
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            match line.trim().split_once('=') {
                // Nobody knows it before the first picture is there.
                Some(("out_time_us", value)) => self.done = value.parse::<i64>().map_or(self.done, |micros| (micros as f64 / 1e6 - self.skipped).max(self.done)),
                Some(("speed", value)) => self.speed = value.trim().trim_end_matches('x').parse().ok().filter(|speed: &f64| *speed > 0.0),
                Some(("progress", _)) => on_progress(self.now(self.done, self.speed)),
                _ => {}
            }
        }
    }
}

/// Hands something over to ffmpeg.
type Feed<'a> = dyn Fn(&mut dyn Write) -> io::Result<()> + Sync + 'a;

struct Ended {
    is_good: bool,
    /// The beginning of what it has complained about.
    said: String,
}

/// Lets ffmpeg do something until it is over, or until somebody has stopped it. `take` gets everything that comes out of it, and `is_paused` is set as
/// long as somebody wants it to wait.
fn run(mut command: Command, feed: Option<&Feed>, control: &Control, is_paused: &AtomicBool, mut take: impl FnMut(&[u8])) -> Result<Ended> {
    const MOST_SAID: usize = 16 << 10;
    let failed = |e: io::Error| Error::Other(trf!("FFmpeg를 실행하지 못했습니다: {}", "Could not start FFmpeg: {}", os_message(&e)));
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if feed.is_some() {
        command.stdin(Stdio::piped());
    }
    std::thread::scope(|scope| {
        // Whichever way this ends, it goes away before anybody waits for those who read from it or write to it.
        let mut worker = Worker::start(command).map_err(failed)?;
        let (input, output, complaints) = (worker.child.stdin.take(), worker.child.stdout.take(), worker.child.stderr.take());
        if let Some((feed, mut input)) = feed.zip(input) {
            // Fails as soon as nobody reads it any more, and then ffmpeg says why.
            scope.spawn(move || _ = feed(&mut input));
        }
        let listener = scope.spawn(move || {
            let (mut said, mut part) = (Vec::new(), [0; 4096]);
            let Some(mut complaints) = complaints else { return said };
            // It would stand still if nobody listened to all of it.
            while let Some(n) = complaints.read(&mut part).ok().filter(|n| *n > 0) {
                said.extend_from_slice(&part[..n.min(MOST_SAID.saturating_sub(said.len()))]);
            }
            said
        });
        let (sender, receiver) = channel();
        scope.spawn(move || {
            let (mut output, mut part) = (output?, vec![0; 64 << 10]);
            while let Some(n) = output.read(&mut part).ok().filter(|n| *n > 0) {
                sender.send(part[..n].to_vec()).ok()?;
            }
            Some(())
        });
        let mut is_open = true;
        let status = loop {
            if control.is_cancelled() {
                return Err(Error::Cancelled);
            }
            is_paused.store(control.is_paused(), Ordering::Release);
            if is_open {
                match receiver.recv_timeout(HEARS_AFTER) {
                    Ok(data) => take(&data),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => is_open = false,
                }
            } else if let Some(status) = worker.child.try_wait().map_err(failed)? {
                break status;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        drop(worker);
        let said = listener.join().unwrap_or_default();
        Ok(Ended { is_good: status.success(), said: String::from_utf8_lossy(&said).into_owned() })
    })
}

/// A file without its real name. It goes away unless it has got that one.
struct Partial {
    path: PathBuf,
}

/// Somebody may still hold on to a new file for a moment: ffmpeg that has just been ended, or a virus scanner.
const HOLDS_ON: Duration = Duration::from_secs(3);

impl Partial {
    fn new(folder: &Path) -> Result<Partial> {
        let path = folder.join(format!("~dz-{}.tmp", util::unique_id()));
        File::create_new(&path).map_err(|e| Error::io(tr("이 폴더에 파일을 만들지", "create a file in this folder"), folder, &e))?;
        Ok(Partial { path })
    }

    /// Otherwise a part of the name could be mistaken for the kind of an address. ffmpeg may be started in another folder.
    fn argument(&self) -> std::ffi::OsString {
        let path = std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone());
        [std::ffi::OsStr::new("file:"), path.as_os_str()].into_iter().collect()
    }

    /// Nothing is left of what did not go well.
    fn clear(&self) {
        let _ = File::create(&self.path);
    }

    /// Gives it this name, or one with a number if there is such a file already.
    fn finish(self, folder: &Path, name: &str, date: Option<SystemTime>) -> Result<PathBuf> {
        if let Some(date) = date {
            // Better the wrong date than no film.
            let _ = File::options().write(true).open(&self.path).and_then(|file| file.set_modified(date));
        }
        let since = Instant::now();
        loop {
            let target = names::unique_path(folder, name, true)?;
            let e = match util::rename_new(&self.path, &target) {
                Ok(()) => return Ok(target),
                Err(e) => e,
            };
            // Something else was faster, and the next name is a different one. Or somebody holds on to it.
            let is_worth_it = e.kind() == io::ErrorKind::AlreadyExists || matches!(e.raw_os_error(), Some(5 | 32));
            if !is_worth_it || since.elapsed() > HOLDS_ON {
                return Err(Error::io(tr("새 파일에 이름을 붙이지", "give the new file its name"), &target, &e));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let since = Instant::now();
        while self.path.exists() && util::remove_file(&self.path).is_err() && since.elapsed() < HOLDS_ON {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

// ---- photos ----

/// A WebP file with these pixels, which stay as transparent as they are. `quality` goes from 0 to 100.
#[cfg(test)]
pub fn encode_pixels_webp(tool: &Path, pixels: &Pixels, quality: u8, control: &Control) -> std::result::Result<Vec<u8>, String> {
    /// The format has no room for more.
    const LONGEST: u32 = 16_383;
    let (width, height) = (pixels.width, pixels.height);
    if width.max(height) > LONGEST {
        return Err(tr("WebP로 저장하기에는 가로나 세로가 너무 깁니다. PNG로 변환해 보세요.", "It is too wide or too high for a WebP file. Try PNG instead.").into());
    }
    if width == 0 || height == 0 || pixels.data.len() != width as usize * height as usize * 4 {
        return Err(tr("사진을 읽지 못했습니다", "Could not read the picture").into());
    }
    let mut command = ffmpeg::quiet(tool);
    command.args(["-nostats", "-loglevel", "error"]).args(NOTHING_IS_WRONG);
    command.args(["-protocol_whitelist", "pipe", "-f", "rawvideo", "-pixel_format", "bgra"]);
    command.args(["-video_size", &format!("{width}x{height}"), "-framerate", "1", "-i", "pipe:0", "-frames:v", "1", "-c:v", "libwebp"]);
    command.args(["-quality", &quality.min(100).to_string(), "-f", "webp", "pipe:1"]);
    // Some rows at a time. All of them would need as much memory as the picture itself again.
    let feed = |input: &mut dyn Write| {
        let mut straight = Vec::new();
        for strip in pixels.data.chunks(1 << 20) {
            straight.clear();
            straight.extend_from_slice(strip);
            straighten(&mut straight);
            input.write_all(&straight)?;
        }
        Ok(())
    };
    let mut file = Vec::new();
    let ended = run(command, Some(&feed), control, &AtomicBool::new(false), |data| file.extend_from_slice(data)).map_err(|e| e.to_string())?;
    if !ended.is_good || !file.starts_with(b"RIFF") {
        return Err(reason(&ended.said));
    }
    Ok(file)
}

/// The colors are as dark as they are transparent, and no file has them like that.
#[cfg(test)]
fn straighten(pixels: &mut [u8]) {
    for p in pixels.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    use dz_engine::create::{CreateOptions, Kind as Format, Level};
    use dz_engine::{Archive, OpenOptions};

    use crate::stream::tests::Folder;

    thread_local! {
        /// Where the last film with a limit for its size has kept what it remembers of its pictures.
        pub static REMEMBERED: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        /// Moving pictures are made by a single ffmpeg.
        pub static IN_ONE_GO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Of how many pieces the last one consists.
        pub static JOINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// Something was wrong with the pieces, so a single ffmpeg had to do it after all.
        pub static GAVE_UP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// What a WebP file may say about its size, instead of [`MOST_OF_WEBP`].
        pub static MOST: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
        /// What somebody does once when all pieces are there, and nothing but joining them is left. And when that has been done as well.
        static BEFORE: std::cell::Cell<Option<Meanwhile>> = const { std::cell::Cell::new(None) };
        static AFTER: std::cell::Cell<Option<Meanwhile>> = const { std::cell::Cell::new(None) };
    }

    type Meanwhile = fn(&[PathBuf], &Control);

    pub fn before_join(paths: &[PathBuf], control: &Control) {
        JOINED.set(paths.len());
        if let Some(act) = BEFORE.take() {
            act(paths, control);
        }
    }

    pub fn after_join(paths: &[PathBuf], control: &Control) {
        if let Some(act) = AFTER.take() {
            act(paths, control);
        }
    }

    /// One of the pieces is nothing that could be joined with the others.
    fn spoil(paths: &[PathBuf], _: &Control) {
        std::fs::write(&paths[1], b"x").unwrap();
    }

    #[test]
    fn long_moving_pictures_are_cut_into_pieces() {
        let info = ProbeInfo { rate: Some(30.0), is_steady: true, has_no_holds: true, ..ProbeInfo::of(&film("H.264", 8, "AAC"), "a.mp4") };
        let of = |trim, gif_fps, info: &ProbeInfo, most| Plan::new(&EncodeOptions { trim, gif_fps, ..EncodeOptions::new(Preset::Gif) }, info).unwrap().pieces(Way::default(), most);
        let pieces = of(cut(10.0, 20.0), 15, &info, 4).unwrap();
        // Nothing is missing in between, and nothing is there twice.
        assert!(pieces.len() == 4 && pieces[0].start == 10.0 && pieces[3].end == Some(20.0) && pieces.windows(2).all(|pair| pair[0].end == Some(pair[1].start)), "{pieces:?}");
        assert_eq!(pieces.iter().map(|piece| piece.pictures.unwrap()).collect::<Vec<_>>(), [38, 38, 38, 36]);
        // None of them is left out, so nobody counts them.
        assert!(of(cut(10.0, 20.0), 30, &info, 4).unwrap().iter().all(|piece| piece.pictures.is_none()));
        // A picture may be held right where it would be cut, whether or not some of them are left out. An AVI file is steady and does not say so.
        for is_steady in [false, true] {
            let unsure = ProbeInfo { is_steady, has_no_holds: false, ..info.clone() };
            assert!([15, 30].iter().all(|fps| of(cut(10.0, 20.0), *fps, &unsure, 4).is_none()));
        }
        assert_eq!((of(cut(0.0, 1.0), 15, &info, 8), of(cut(0.0, 10.0), 15, &info, 1)), (None, None));
        assert!(of(cut(10.0, 20.0), 15, &ProbeInfo { needs_coarse_seek: true, ..info.clone() }, 4).is_none());

        let helpers = |options: EncodeOptions, size, processors, free: u64| Plan::new(&EncodeOptions { trim: cut(0.0, 9.0), ..options }, &ProbeInfo { size: Some(size), ..info.clone() }).unwrap().helpers(processors, free << 30);
        let of = |size, processors, free| helpers(EncodeOptions::new(Preset::AnimWebp), size, processors, free);
        assert_eq!([of((1920, 1080), 32, 32), of((1920, 1080), 8, 32), of((3840, 2160), 32, 4), of((3840, 2160), 32, 0)], [8, 4, 3, 0]);
        let of = |quality| helpers(EncodeOptions { quality, ..EncodeOptions::new(Preset::Gif) }, (1920, 1080), 32, 32);
        assert_eq!([of(Quality::Best), of(Quality::High), of(Quality::Small)], [8, 4, 4]);
    }

    /// The pictures of a moving picture, and how long it is.
    fn pictures_of(path: &Path, preset: Preset) -> (Vec<Vec<u8>>, f64) {
        let seconds = Made::read(path, preset).unwrap().seconds();
        let _thread = crate::decode::ImagingThread::new();
        let decoded = crate::decode::decode(&std::fs::read(path).unwrap(), crate::loader::Detail::Full).unwrap();
        (decoded.frames.into_iter().map(|(pixels, _)| pixels.data).collect(), seconds)
    }

    #[test]
    fn pieces_look_like_the_whole() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-pieces");
        let of = |name: &str, rate: &str| make(&tool, &folder, name, &format!("-f lavfi -i testsrc2=s=320x180:r={rate}:d=6 -c:v libx264 -preset ultrafast -g 50 -pix_fmt yuv420p")).unwrap();
        let films = [(of("a.mp4", "30"), None, 15, 90), (of("b.mp4", "30000/1001"), cut(1.37, 5.37), 30, 120), (of("c.mp4", "60"), cut(0.5, 5.5), 24, 120)];
        for (film, trim, gif_fps, count) in films {
            for (preset, loop_once) in [(Preset::Gif, false), (Preset::Gif, true), (Preset::AnimWebp, false)] {
                let options = EncodeOptions { trim, gif_fps, loop_once, gif_width: 160, ..EncodeOptions::new(preset) };
                let one = {
                    IN_ONE_GO.set(true);
                    let one = convert(&tool, &film, &options);
                    IN_ONE_GO.set(false);
                    one.unwrap().path
                };
                JOINED.set(0);
                let mut seen = Vec::new();
                let all = encode(&tool, &film, &options, &Control::default(), &mut |progress| seen.push(progress.fraction.unwrap())).unwrap().path;
                // A computer with very little to spare makes it in one go.
                if JOINED.get() == 0 {
                    return;
                }
                assert!(!GAVE_UP.get());
                assert!(seen.is_sorted() && seen.last() == Some(&1.0), "{seen:?}");
                let (one, all) = (pictures_of(&one, preset), pictures_of(&all, preset));
                assert!(one.0.len().abs_diff(count) <= 1 && all.0.len().abs_diff(one.0.len()) <= 1 && (one.1 - all.1).abs() < 0.1, "{} {} {} {}", one.0.len(), all.0.len(), one.1, all.1);
                let apart: Vec<f64> = one.0.iter().zip(&all.0).map(|(one, all)| difference(one, all)).collect();
                // Here and there it may be the picture next to it.
                assert!(apart.iter().all(|apart| *apart < 8.0), "{} {preset:?}: {apart:?}", film.display());
            }
        }
    }

    /// Every picture is a little brighter than the one before, and one of them is held for two thirds of a second in the middle of it all.
    #[test]
    fn what_comes_after_a_held_picture_does_not_come_too_early() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-held");
        const HELD: &str = "-f lavfi -i nullsrc=s=32x32:r=30:d=4,geq=lum='N+16':cb=128:cr=128,select='not(between(n,55,74))' -fps_mode vfr";
        let films = [("a.mkv", "-c:v ffv1"), ("b.avi", "-c:v ffv1"), ("c.mp4", "-c:v libx264 -qp 0 -pix_fmt yuv420p")].map(|(name, how)| make(&tool, &folder, name, &format!("{HELD} {how}")).unwrap());
        // It would be long enough for several pieces.
        let steady = ProbeInfo { is_steady: true, has_no_holds: true, ..info(&tool, &films[0]) };
        assert_eq!(Plan::new(&EncodeOptions::new(Preset::Gif), &steady).unwrap().pieces(Way::default(), 4).map(|pieces| pieces.len()), Some(4));
        for film in &films {
            for (preset, crop) in [(Preset::Gif, None), (Preset::Gif, Some(part(0.25, 0.25, 0.75, 0.75))), (Preset::AnimWebp, None), (Preset::AnimWebp, Some(part(0.25, 0.25, 0.75, 0.75)))] {
                let options = EncodeOptions { crop, gif_fps: 15, ..EncodeOptions::new(preset) };
                // When each of them is there, in hundredths of a second, and how bright it is.
                let shades = |path: &Path| {
                    let _thread = crate::decode::ImagingThread::new();
                    let (decoded, mut time) = (crate::decode::decode(&std::fs::read(path).unwrap(), crate::loader::Detail::Full).unwrap(), 0.0);
                    let all = decoded.frames.iter().map(|(pixels, seconds)| {
                        time += seconds;
                        ((time * 100.0).round() as u32, pixels.data[(pixels.height / 2 * pixels.width + pixels.width / 2) as usize * 4])
                    });
                    all.collect::<Vec<_>>()
                };
                IN_ONE_GO.set(true);
                let one = convert(&tool, film, &options);
                IN_ONE_GO.set(false);
                let (one, all) = (shades(&one.unwrap().path), shades(&convert(&tool, film, &options).unwrap().path));
                let what = format!("{} {preset:?} {crop:?}: {one:?} {all:?}", film.display());
                assert!(one == all, "{what}");
                // The next scene is much brighter, and begins two and a half seconds after the first picture.
                let (jump, _) = all.windows(2).map(|pair| (pair[0].0, pair[1].1.saturating_sub(pair[0].1))).max_by_key(|(_, more)| *more).unwrap();
                assert!(jump.abs_diff(253) <= 3, "{jump} {what}");
            }
        }
    }

    /// Everything until the pictures, and then these. Each has as many bytes as it says, and one more if that number is odd.
    fn webp(head: &[u8], pictures: &[Vec<u8>]) -> Vec<u8> {
        let chunk = |name: &[u8], data: &[u8]| [name, &(data.len() as u32).to_le_bytes(), data, &[0][..data.len() % 2]].concat();
        let all = [chunk(b"VP8X", head), chunk(b"ANIM", &[0; 6]), pictures.iter().flat_map(|picture| chunk(b"ANMF", picture)).collect()].concat();
        [&b"RIFF"[..], &(all.len() as u32 + 4).to_le_bytes(), b"WEBP", &all].concat()
    }

    #[test]
    fn webp_pieces_are_copied_bit_by_bit() {
        let folder = Folder::new("encode-webp");
        // Some are much larger than what is copied at a time, and some end right there.
        let picture = |length: usize| (0..length).map(|at| (at * 7 + at / 251 + length) as u8).collect::<Vec<u8>>();
        let pictures = [16, 17, 200_001, BLOCK, BLOCK - 8, 30, 400_000].map(picture);
        let (head, control) = ([2, 0, 0, 0, 9, 0, 0, 9, 0, 0], Control::default());
        let paths = [folder.write("0", webp(&head, &pictures[..3])), folder.write("1", webp(&head, &pictures[3..5])), folder.write("2", webp(&head, &pictures[5..]))];
        let whole = webp(&head, &pictures);
        let join = |paths: &[PathBuf], most: u32| {
            let mut target = io::Cursor::new(Vec::new());
            (join_webps(paths, &mut target, most, &control).ok(), target.into_inner())
        };
        assert!(join(&paths, MOST_OF_WEBP) == (Some(7), whole.clone()));
        // It may have exactly as many bytes as that. With one less, the picture that does not fit is not even begun.
        let size = whole.len() as u32 - 8;
        assert!(join(&paths, size) == (Some(7), whole.clone()));
        let (count, written) = join(&paths, size - 1);
        assert!(count.is_none() && written.len() == whole.len() - 400_008 && written[12..] == whole[12..written.len()]);
        let trouble = |paths: &[PathBuf], most: u32| join_webps(paths, &mut io::Cursor::new(Vec::new()), most, &control).unwrap_err().kind();
        assert_eq!(trouble(&paths, size - 1), io::ErrorKind::FileTooLarge);
        assert_eq!((join(&paths, 20).0, join(&paths, 20).1.len()), (None, 12));

        // What breaks off, and what is not like the first one.
        let whole = webp(&head, &pictures[..2]);
        for (name, file) in [("short", whole[..whole.len() - 1].to_vec()), ("other", webp(&[2, 0, 0, 0, 8, 0, 0, 9, 0, 0], &pictures[..2])), ("empty", webp(&head, &[])), ("still", [&b"RIFF\x0C\0\0\0WEBPVP8 "[..], &[0; 4]].concat()), ("none", Vec::new())] {
            let path = folder.write(name, file);
            assert!(![io::ErrorKind::FileTooLarge, stopped().kind()].contains(&trouble(&[paths[0].clone(), path], MOST_OF_WEBP)), "{name}");
        }
        // What stands in front of the pictures is kept in memory, so there must not be much of it, not even in many small parts.
        let heads = |count: usize| {
            let all = [&b"ANIM\x40\x9C\0\0"[..], &[0; 40_000]].concat().repeat(count);
            [&b"RIFF\0\0\0\0WEBP"[..], &all, b"ANMF\x02\0\0\0xx"].concat()
        };
        assert_eq!([1, 2].map(|count| join(&[folder.write("heads", heads(count))], MOST_OF_WEBP).0), [Some(1), None]);
        crate::gifjoin::tests::waits_and_ends(&|target, control| join_webps(&paths, target, MOST_OF_WEBP, control));
    }

    #[test]
    fn whoever_cancels_while_pieces_are_joined_does_not_wait_for_another_try() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-join-stop");
        let film = make(&tool, &folder, "a.mp4", "-f lavfi -i testsrc2=s=160x120:r=30:d=4 -c:v libx264 -preset ultrafast -pix_fmt yuv420p").unwrap();
        for preset in [Preset::Gif, Preset::AnimWebp] {
            JOINED.set(0);
            GAVE_UP.set(false);
            BEFORE.set(Some(|_, control| control.cancel()));
            let result = convert(&tool, &film, &EncodeOptions::new(preset));
            // A computer with very little to spare makes it in one go.
            if BEFORE.take().is_some() {
                return;
            }
            assert!(result == Err(Error::Cancelled) && JOINED.get() > 1 && !GAVE_UP.get(), "{preset:?}: {result:?}");
            assert_eq!(names_in(&folder), ["a.mp4"]);
        }
    }

    #[test]
    fn nobody_finds_a_new_file_that_was_paused_at_the_very_end() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-join-pause");
        let film = make(&tool, &folder, "a.mp4", "-f lavfi -i testsrc2=s=160x120:r=30:d=4 -c:v libx264 -preset ultrafast -pix_fmt yuv420p").unwrap();
        for preset in [Preset::Gif, Preset::AnimWebp] {
            // All of it is there but the name, or a single ffmpeg would have to do it after all.
            for before in [None, Some(spoil as Meanwhile)] {
                for goes_on in [true, false] {
                    let (control, what) = (Control::default(), format!("{preset:?} {} {goes_on}", before.is_some()));
                    let ended = std::thread::scope(|scope| {
                        let worker = scope.spawn(|| {
                            BEFORE.set(before);
                            AFTER.set(Some(|_, control| control.set_paused(true)));
                            let result = encode(&tool, &film, &EncodeOptions::new(preset), &control, &mut |_| {});
                            (result, GAVE_UP.get())
                        });
                        while !control.is_paused() && !worker.is_finished() {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        // A computer with very little to spare makes it in one go.
                        if !control.is_paused() {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(300));
                        let names = names_in(&folder);
                        let is_waiting = !worker.is_finished() && names.len() == 2 && names.iter().any(|name| name.starts_with("~dz-"));
                        if goes_on { control.set_paused(false) } else { control.cancel() }
                        assert!(is_waiting, "{what}: {names:?}");
                        Some(worker.join().unwrap())
                    });
                    let Some((result, gave_up)) = ended else { return };
                    if goes_on {
                        assert_eq!(gave_up, before.is_some(), "{what}");
                        std::fs::remove_file(result.unwrap().path).unwrap();
                    } else {
                        assert!(result == Err(Error::Cancelled) && !gave_up, "{what}: {result:?}");
                    }
                    assert_eq!(names_in(&folder), ["a.mp4"], "{what}");
                }
            }
        }
        crate::gifjoin::tests::stops_within_a_picture(&|file, control| gif_seconds(&mut BufReader::with_capacity(BLOCK, file), control).map(|_| ()));
    }

    #[test]
    fn a_webp_file_that_is_too_large_is_not_made_twice() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-webp-limit");
        let film = make(&tool, &folder, "a.mp4", "-f lavfi -i testsrc2=s=160x120:r=30:d=4 -c:v libx264 -preset ultrafast -pix_fmt yuv420p").unwrap();
        let run = |most: Option<u32>, before: Option<Meanwhile>| {
            JOINED.set(0);
            GAVE_UP.set(false);
            MOST.set(most);
            BEFORE.set(before);
            let result = convert(&tool, &film, &EncodeOptions::new(Preset::AnimWebp)).map(|done| {
                let file = std::fs::read(&done.path).unwrap();
                std::fs::remove_file(&done.path).unwrap();
                file
            });
            MOST.set(None);
            BEFORE.set(None);
            assert_eq!(names_in(&folder), ["a.mp4"]);
            (result, JOINED.get() > 1, GAVE_UP.get())
        };
        let too_large = Err(webp_too_large());
        for in_one_go in [false, true] {
            IN_ONE_GO.set(in_one_go);
            let (whole, was_joined, _) = run(None, None);
            // A computer with very little to spare makes it in one go anyway.
            let was_joined = was_joined && !in_one_go;
            let size = whole.as_ref().unwrap().len() as u32 - 8;
            assert!(run(Some(size), None) == (whole, was_joined, false), "{in_one_go}");
            assert!(run(Some(size - 1), None) == (too_large.clone(), was_joined, false), "{in_one_go}");
        }
        let (one, ..) = run(None, None);
        IN_ONE_GO.set(false);
        // Pieces that do not belong together are another matter. Then a single ffmpeg does it, and what it makes may be too large as well.
        let (all, was_joined, gave_up) = run(None, Some(spoil));
        if was_joined {
            assert!(gave_up && all == one);
            assert!(run(Some(one.unwrap().len() as u32 - 9), Some(spoil)) == (too_large, true, true));
        }

        // It is enough if the file says so, or if it is so large without saying it.
        let check = |said: u32, count: usize| is_too_large(&folder.write("b", [&b"RIFF"[..], &said.to_le_bytes(), &vec![0; count]].concat()), 100).unwrap();
        assert_eq!([(100, 100), (101, 100), (100, 101), (0, 101)].map(|(said, count)| check(said, count)), [false, true, true, true]);
    }

    /// In the order in which they are unpacked, all pictures follow each other at the same distance. What counts is when they are shown.
    #[test]
    fn a_gap_that_only_shows_when_pictures_are_put_into_order_is_found() {
        use crate::containers::tests::{film_of, listed, timed};
        const ONE: i32 = 1 << 16;
        let edit = |parts: &[i32]| Some(listed(b"elst", 0, parts.len() as u32 / 3, parts));
        let film = |list: Option<Vec<u8>>, offsets: &[i32]| film_of(&[timed(b"vide", list, &[120, 4], offsets)]);
        let is_steady = |film: &Vec<u8>| has_steady_pictures(film);
        // The second one waits for the two after it, and so on.
        let ordinary = [1, 4, 1, 12, 2, 0].repeat(30);
        for list in [None, edit(&[0, 4, ONE]), edit(&[2000, 4, ONE])] {
            assert_eq!(is_steady(&film(list, &ordinary)), Some(true));
        }
        // A leading empty edit delays the first picture, so piece timing can differ from a single pass.
        assert_eq!(is_steady(&film(edit(&[500, -1, ONE, 0, 4, ONE]), &ordinary)), None);
        assert_eq!(is_steady(&film(edit(&[0, 0, ONE]), &[])), Some(true));
        // Failed size probe propagates an I/O error instead of silently passing.
        assert!(is_too_large(Path::new("nonexistent-webp-size-probe.webp"), MOST_OF_WEBP).is_err());
        // One of them stays for nearly a second, and those after it make up for that little by little.
        let held: Vec<i32> = [55, 0, 25, 80].into_iter().chain((0..40).rev().flat_map(|left| [1, left * 2])).collect();
        assert_eq!(is_steady(&film(None, &held)), Some(false));
        assert_eq!(is_steady(&film(edit(&[0, 0, ONE]), &held)), Some(false));
        // Nobody sees any of that before it happens.
        assert_eq!(is_steady(&film(edit(&[2000, 0, ONE]), &held)), Some(true));
        // Two parts, between which something is left out.
        assert_eq!(is_steady(&film(edit(&[1000, 4, ONE, 1000, 300, ONE]), &ordinary)), None);
        // Tables that end too early, and one that does not have something for everybody.
        for name in [b"stts", b"ctts"] {
            let mut short = film(None, &ordinary);
            let at = short.windows(4).position(|four| four == name).unwrap() + 8;
            let count = u32::from_be_bytes(short[at..at + 4].try_into().unwrap()) + 1;
            short[at..at + 4].copy_from_slice(&count.to_be_bytes());
            assert_eq!(is_steady(&short), None);
        }
        assert_eq!(is_steady(&film(None, &[119, 0])), None);
        assert_eq!(is_steady(&film_of(&[timed(b"vide", None, &[i32::MAX, 4], &[])])), None);

        // The same with a real one: from the middle on, everything is shown two thirds of a second later.
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-gap");
        let path = make(&tool, &folder, "a.mp4", "-f lavfi -i testsrc2=s=160x120:r=30:d=4 -c:v libx264 -bf 3 -pix_fmt yuv420p").unwrap();
        let probe = |path: &Path| info(&tool, path);
        let pieces = |info: &ProbeInfo| Plan::new(&EncodeOptions::new(Preset::Gif), info).unwrap().pieces(Way::default(), 4).map(|pieces| pieces.len());
        assert!(probe(&path).has_no_holds && pieces(&probe(&path)) == Some(4));
        let mut file = std::fs::read(&path).unwrap();
        let at = file.windows(4).position(|four| four == b"ctts").unwrap() + 8;
        let number = |file: &[u8], at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        let ticks = number(&file, file.windows(4).position(|four| four == b"mdhd").unwrap() + 16);
        let count = number(&file, at) as usize;
        for run in count / 2..count {
            let place = at + 4 + run * 8 + 4;
            let later = number(&file, place) + ticks * 2 / 3;
            file[place..place + 4].copy_from_slice(&later.to_be_bytes());
        }
        let gap = folder.write("gap.mp4", file);
        assert!(!probe(&gap).has_no_holds && pieces(&probe(&gap)).is_none());
        for preset in [Preset::Gif, Preset::AnimWebp] {
            JOINED.set(0);
            assert!(convert(&tool, &gap, &EncodeOptions::new(preset)).is_ok() && JOINED.get() == 0);
        }
    }

    #[test]
    fn only_pieces_of_the_same_kind_are_joined() {
        let folder = Folder::new("encode-join");
        let gif = crate::convert::tests::gif;
        let mut other = gif(2);
        other[6] = 2;
        let paths = [("a", gif(3)), ("b", gif(2)), ("other", other), ("short", gif(2)[..40].to_vec()), ("text", b"x".to_vec())].map(|(name, data)| folder.write(name, data));
        let target = folder.0.join("new");
        let join = |files: &[usize]| join_gifs(&files.iter().map(|at| paths[*at].clone()).collect::<Vec<_>>(), &mut File::create(&target).unwrap(), &Control::default()).ok();
        assert_eq!(join(&[0, 1]), Some(5));
        assert!(std::fs::read(&target).unwrap() == gif(5));
        assert_eq!([join(&[0, 2]), join(&[0, 3]), join(&[4])], [None; 3]);
        assert!(join_webps(&paths[..1], &mut File::create(&target).unwrap(), MOST_OF_WEBP, &Control::default()).is_err());
    }

    #[test]
    fn times_are_read_as_people_write_them() {
        let good = [("83", 83.0), ("1:23", 83.0), ("1:23.5", 83.5), ("1:02:03", 3723.0), ("01:02:03.25", 3723.25), (" 0 ", 0.0), ("90:00", 5400.0), ("0.5", 0.5), ("1:5", 65.0)];
        for (text, seconds) in good {
            assert_eq!(parse_time(text), Ok(seconds), "{text}");
        }
        for (text, reason) in [("", "입력하세요"), ("-5", "0보다 작을"), ("1:-5", "알아볼"), ("1:75", "60보다"), ("1:60:00", "60보다"), ("1:2:3:4", "알아볼")] {
            assert!(parse_time(text).unwrap_err().contains(reason), "{text}");
        }
        for text in ["abc", "1:", ":5", "1.5:20", "1.", ".5", "1e3", "inf", "NaN", "+5", "1,5", "1 2", "1234567890", "٣"] {
            assert!(parse_time(text).unwrap_err().contains("알아볼"), "{text}");
        }
    }

    #[test]
    fn times_are_written_so_that_they_can_be_read_again() {
        let all = [(0.0, "0:00"), (5.0, "0:05"), (83.0, "1:23"), (83.5, "1:23.5"), (3723.25, "1:02:03.25"), (59.9996, "1:00"), (0.05, "0:00.05"), (36_000.0, "10:00:00"), (-1.0, "0:00")];
        for (seconds, text) in all {
            assert_eq!(format_time(seconds), text);
            assert!((parse_time(text).unwrap() - seconds.max(0.0)).abs() < 0.001, "{text}");
        }
    }

    #[test]
    fn new_files_say_which_piece_they_are() {
        assert_eq!(format_filename_span(83.0, 125.9), "00-01-23~00-02-05");
        assert_eq!(format_filename_span(3723.0, 360_000.0), "01-02-03~100-00-00");
        assert_eq!(output_name("도봉산.가을.mkv", Preset::Mp4Compat, None), "도봉산.가을.mp4");
        assert_eq!(output_name("노래.flac", Preset::AudioMp3, Some((83.0, 125.0))), "노래 00-01-23~00-02-05.mp3");
        assert!(names::name_problem(&output_name("a.mp4", Preset::Gif, Some((0.0, 5.0)))).is_none());
    }

    fn cut(start: impl Into<Option<f64>>, end: impl Into<Option<f64>>) -> Option<Trim> {
        Some(Trim { start: start.into(), end: end.into() })
    }

    #[test]
    fn a_piece_lies_in_its_file() {
        let of = |trim, duration| Span::of(trim, duration);
        let whole = Span { start: 0.0, end: None, until: Some(20.0) };
        for trim in [None, cut(None, None), cut(0.0, None), cut(0.0, 20.0), cut(None, 99.0)] {
            assert_eq!(of(trim, Some(20.0)), Ok(whole), "{trim:?}");
        }
        assert!(!whole.is_cut());
        let piece = of(cut(6.5, 9.5), Some(20.0)).unwrap();
        assert!(piece.is_cut() && piece.length() == Some(3.0));
        // To the end, whether or not anybody knows where that is.
        assert_eq!((of(cut(5.0, None), Some(20.0)).unwrap().length(), of(cut(5.0, None), None).unwrap().length()), (Some(15.0), None));
        // The difference of these is a little less than 0.1.
        for (start, end) in [(0.1, 0.2), (0.2, 0.3), (1.0, 1.1), (19.9, 20.0)] {
            assert!(of(cut(start, end), Some(20.0)).is_ok(), "{start} {end}");
        }
        for (start, end) in [(1.0, 1.05), (0.2, 0.29), (19.95, 20.0)] {
            assert!(of(cut(start, end), Some(20.0)).unwrap_err().contains("너무 짧"), "{start} {end}");
        }
        for (trim, reason) in [(cut(9.0, 9.0), "뒤여야"), (cut(9.0, 3.0), "뒤여야"), (cut(20.0, None), "0:20"), (cut(5.0, 5.05), "너무 짧"), (cut(f64::NAN, None), "올바르지"), (cut(-1.0, None), "올바르지")] {
            assert!(of(trim, Some(20.0)).unwrap_err().contains(reason), "{trim:?}");
        }
    }

    #[test]
    fn encoders_are_found_by_their_whole_name() {
        let said = "Encoders:\n ------\n V....D libx264rgb           libx264 H.264\n A....D aac_mf               AAC via MediaFoundation (codec aac)\n V....D libwebp_anim         libwebp\n A....D flac                 FLAC\r\n";
        assert_eq!(Encoders::read(said), Encoders { flac: true, ..Default::default() });
        let all = Encoders::read(&["libx264", "aac", "libmp3lame", "flac", "pcm_s16le", "libwebp", "gif", "libopus"].map(|name| format!(" V....D {name} x\n")).concat());
        for kind in [MediaKind::Video, MediaKind::Audio, MediaKind::AnimatedGif] {
            assert!(kind.presets().iter().all(|preset| all.supports(*preset) && !Encoders::default().supports(*preset)));
        }
        assert!(!Encoders { aac: false, ..all }.supports(Preset::Mp4Compat) && !Encoders { h264: false, ..all }.supports(Preset::Mp4Small));
        assert_eq!(probe_encoders(Path::new(r"Q:\ffmpeg.exe")), Encoders::default());
        // One of ffmpeg itself, which is not finished, has nearly the same name.
        assert!(!Encoders::read(" A..X.D opus                 Opus\n").opus);
        let cards = Encoders::read(" V....D h264_nvenc           NVIDIA\n V....D h264_amf             AMD\n V..... hevc_qsv             HEVC (Intel)\n V....D av1_nvenc            x\n V....D libx265              x\n");
        assert_eq!(cards, Encoders { hevc: true, h264_gpu: [true, false, true], hevc_gpu: [false, true, false], ..Default::default() });
        assert_eq!(working_gpu(Path::new(r"Q:\ffmpeg.exe"), VideoCodec::H264, &Control::default()), None);
    }

    #[test]
    fn the_depth_of_sound_is_read() {
        let lines = ["0: Audio: flac, 44100 Hz, mono, s32 (24 bit)", "0: Audio: pcm_s16le ([1][0][0][0] / 0x0001), 44100 Hz, 5.1(side), s16, 4 kb/s", "0: Audio: pcm_s32le, 44100 Hz, mono, s32, 1 kb/s", "0: Audio: mp3 (mp3float), 44100 Hz, mono, fltp", "nothing"];
        assert_eq!(lines.map(depth_of), [Some(24), Some(16), Some(32), None, None]);
        let floats = ["0: Audio: pcm_f32le ([3][0][0][0] / 0x0003), 48000 Hz, mono, flt, 1536 kb/s", "0: Audio: pcm_f64le, 48000 Hz, mono, dbl, 3072 kb/s"];
        assert_eq!((floats.map(depth_of), floats.map(has_fractions), lines.map(has_fractions)), ([Some(32), Some(64)], [true; 2], [false; 5]));
    }

    #[test]
    fn wav_files_say_what_their_samples_are() {
        let file = |start: &[u8; 4], format: &[u8], size: u32, front: &[u8]| {
            let mut all = [&start[..], &[0; 4], b"WAVE", front, b"fmt ", &(format.len() as u32).to_le_bytes(), format].concat();
            all.extend([&b"LIST\x03\0\0\0abc\0data"[..], &size.to_le_bytes(), &[0; 8]].concat());
            all
        };
        let format = |kind: u16, bits: u16| {
            let each = bits / 8 * 2;
            [&kind.to_le_bytes()[..], &[2, 0], &48_000u32.to_le_bytes(), &(48_000 * each as u32).to_le_bytes(), &each.to_le_bytes(), &bits.to_le_bytes()].concat()
        };
        let of = |data: Vec<u8>| Wave::read(&data);
        for (kind, bits, is_float) in [(1, 8, false), (1, 16, false), (1, 24, false), (1, 32, false), (3, 32, true), (3, 64, true)] {
            let wave = Wave { is_float, bits: bits as u32, seconds: 2.0 };
            let size = 48_000 * bits as u32 / 8 * 2 * 2;
            assert_eq!(of(file(b"RIFF", &format(kind, bits), size, b"")), Some(wave), "{kind} {bits}");
            // The same in the newer way, whose number stands further behind.
            let long = [&format(0xFFFE, bits)[..], &[22, 0, bits as u8, 0, 3, 0, 0, 0], &kind.to_le_bytes(), &[0; 14]].concat();
            assert_eq!(of(file(b"RIFF", &long, size, b"")), Some(wave), "{kind} {bits}");
            // Larger than any number with 32 bits.
            let front = [&b"ds64\x10\0\0\0"[..], &[0; 8], &(size as u64).to_le_bytes()].concat();
            assert_eq!(of(file(b"RF64", &long, u32::MAX, &front)), Some(wave), "{kind} {bits}");
        }
        assert_eq!((of(file(b"RIFF", &format(2, 4), 100, b"")), of(b"RIFF\0\0\0\0WAVE".to_vec()), of(b"RIFF\0\0\0\0AVI ".to_vec())), (None, None, None));
        assert_eq!([(false, 8), (false, 16), (false, 24), (false, 32), (true, 32), (true, 64)].map(|(is_float, bits)| plain_samples(is_float, bits)), ["pcm_u8", "pcm_s16le", "pcm_s24le", "pcm_s32le", "pcm_f32le", "pcm_f64le"]);
    }

    fn film(codec: &str, bits: u32, sound: &str) -> Movie {
        let video = Track { codec: codec.into(), bits: Some(bits), chroma: "4:2:0", size: Some((1920, 1080)), rate: Some(30.0), ..Default::default() };
        let audio = Track { kind: Kind::Sound, codec: sound.into(), channels: Some(2), samples: Some(48000), ..Default::default() };
        Movie { format: "Matroska".into(), duration: Some(100.0), tracks: vec![video, audio], ..Default::default() }
    }

    #[test]
    fn only_what_plays_everywhere_is_copied() {
        let of = |movie: &Movie| ProbeInfo::of(movie, "a.mkv");
        // Only whoever wants a piece of it fast gets HEVC and AV1 as they are. All of such a film is made into what plays everywhere.
        for (codec, bits, sound, all, piece) in [
            ("H.264", 8, "AAC", true, true),
            ("H.264", 8, "MP3", true, true),
            ("H.264", 10, "AAC", false, false),
            ("H.264", 8, "AC-3", false, false),
            ("HEVC", 8, "AAC", false, true),
            ("HEVC", 10, "AAC", false, true),
            ("HEVC", 8, "AC-3", false, false),
            ("AV1", 8, "AAC", false, true),
            ("AV1", 10, "MP3", false, true),
            ("VP9", 8, "AAC", false, false),
        ] {
            let info = of(&film(codec, bits, sound));
            assert_eq!((info.can_remux_mp4, info.can_fast_copy, info.kind), (all, piece, Some(MediaKind::Video)), "{codec} {bits} {sound}");
            let stream = ProbeInfo::of(&Movie { format: "MPEG-TS".into(), ..film(codec, bits, sound) }, "a.ts");
            assert_eq!((stream.can_remux_mp4, stream.can_fast_copy), (all, false), "{codec} {bits} {sound}");
        }
        for (vision, expected) in [("Dolby Vision 5", false), ("Dolby Vision 8.4", true)] {
            let mut movie = film("HEVC", 10, "AAC");
            movie.tracks[0].vision = vision.into();
            assert_eq!(of(&movie).can_fast_copy, expected, "{vision}");
        }
        let mut movie = film("H.264", 8, "AAC");
        movie.tracks[0].chroma = "4:4:4";
        assert!(!of(&movie).can_remux_mp4);
        movie.tracks.pop();
        movie.tracks[0].chroma = "4:2:0";
        assert!(of(&movie).can_remux_mp4 && of(&movie).audio_codec.is_none());
        // The one that is played by itself counts where there can be only one. But a film keeps all of them, so it is not enough any more that this
        // one plays everywhere: the other one would have to be copied as well.
        let mut movie = film("H.264", 8, "AC-3");
        movie.tracks.push(Track { kind: Kind::Sound, codec: "AAC".into(), is_default: true, ..Default::default() });
        let info = of(&movie);
        assert_eq!((info.audio_at, info.audio_codec.as_deref(), info.audio_tracks.len(), info.can_remux_mp4, info.can_fast_copy), (1, Some("AAC"), 2, false, false));
        movie.tracks[1].codec = "MP3".into();
        assert!(of(&movie).can_remux_mp4 && of(&movie).can_fast_copy);
        // Films without a list of places, by what is in them or else by their name.
        for (format, name, expected) in [("MPEG-TS", "a.bin", true), ("MPEG-PS", "a.mpg", true), ("", "a.vob", true), ("Matroska", "a.ts", false), ("MP4", "a.mp4", false)] {
            assert_eq!(ProbeInfo::of(&Movie { format: format.into(), ..film("H.264", 8, "AAC") }, name).needs_coarse_seek, expected, "{format} {name}");
        }
        for (colors, light) in [("BT.2020 PQ (HDR)", Some(("bt2020", "smpte2084"))), ("BT.2020 HLG (HDR)", Some(("bt2020", "arib-std-b67"))), ("Display P3 PQ (HDR)", Some(("smpte432", "smpte2084"))), ("BT.709", None), ("BT.2020", None)] {
            let mut movie = film("HEVC", 10, "AAC");
            movie.tracks[0].colors = Some(colors.into());
            let info = of(&movie);
            assert_eq!(info.is_hdr.then_some(info.light), light, "{colors}");
        }
    }

    fn line(options: &EncodeOptions, info: &ProbeInfo) -> (bool, String, String) {
        let plan = Plan::new(options, info).unwrap();
        let words = plan.words(Way { copies: plan.may_copy(), ..Default::default() });
        (plan.may_copy(), words.before.join(" "), words.after.join(" "))
    }

    /// Word for word, as it was measured with ffmpeg 9.1.
    #[test]
    fn ffmpeg_is_told_what_was_measured() {
        let info = |codec: &str, sound: &str| ProbeInfo::of(&film(codec, 8, sound), "a.mkv");
        let options = |preset, trim| EncodeOptions { trim, ..EncodeOptions::new(preset) };
        let (plain, hevc) = (info("H.264", "AAC"), info("HEVC", "AAC"));
        let said = |copies, before: &str, after: &str| (copies, before.to_string(), after.to_string());
        const EVEN: &str = "scale=trunc(iw/2)*2:trunc(ih/2)*2";

        let whole = options(Preset::Mp4Compat, None);
        assert_eq!(line(&whole, &plain), said(true, "", "-map 0:V:0 -map 0:a:0 -c copy -movflags +faststart -f mp4"));
        let anew = format!("-map 0:V:0 -map 0:a:0 -c:v libx264 -preset fast -crf 20 -pix_fmt yuv420p -vf {EVEN} -c:a aac -b:a 192k -movflags +faststart -f mp4");
        assert_eq!(line(&whole, &hevc), said(false, "", &anew));
        // Whoever wants it to be smaller does not want the same once more.
        assert!(!line(&EncodeOptions { quality: Quality::Small, ..whole.clone() }, &plain).0);
        assert!(!line(&EncodeOptions { max_height: MaxHeight::P720, ..whole.clone() }, &plain).0 && line(&EncodeOptions { max_height: MaxHeight::P1080, ..whole }, &plain).0);

        // Exactly, unless somebody would rather have it fast and the film can do that.
        let piece = options(Preset::Mp4Compat, cut(6.5, 9.5));
        assert_eq!(line(&piece, &plain), said(false, "-ss 6.500000", &format!("-t 3.000000 {anew}")));
        let fast = EncodeOptions { fast_copy: true, ..piece.clone() };
        assert_eq!(line(&fast, &plain), said(true, "-ss 6.500000", "-t 3.000000 -map 0:V:0 -map 0:a:0 -c copy -map_chapters -1 -avoid_negative_ts make_zero -movflags +faststart -f mp4"));
        // HEVC and AV1 as well, but only then, and only if nobody has asked for anything else.
        let av1 = info("AV1", "AAC");
        for (info, tag) in [(&hevc, " -tag:v hvc1"), (&av1, "")] {
            let copied = |sound: &str, end: &str| said(true, "-ss 6.500000", &format!("-t 3.000000 -map 0:V:0{sound} -c copy{tag} -map_chapters -1 -avoid_negative_ts make_zero{end} -movflags +faststart -f mp4"));
            assert!(!info.can_remux_mp4 && info.can_fast_copy);
            assert_eq!(line(&fast, info), copied(" -map 0:a:0", ""));
            assert_eq!(line(&EncodeOptions { mute: true, ..fast.clone() }, info), copied("", " -an"));
            assert_eq!(line(&options(Preset::Mp4Compat, None), info), said(false, "", &anew));
            // When fast_copy was explicitly requested for a range that covers the whole file, still copy instead of re-encoding.
            assert_eq!(line(&EncodeOptions { fast_copy: true, ..options(Preset::Mp4Compat, None) }, info), said(true, "", &format!("-map 0:V:0 -map 0:a:0 -c copy{tag} -movflags +faststart -f mp4")));
            assert_eq!(line(&piece, info), said(false, "-ss 6.500000", &format!("-t 3.000000 {anew}")));
        }
        let stream = ProbeInfo::of(&Movie { format: "MPEG-TS".into(), ..film("H.264", 8, "AAC") }, "a.ts");
        assert!(stream.can_remux_mp4 && !stream.can_fast_copy && stream.needs_coarse_seek);
        assert_eq!(line(&piece, &stream), said(false, "-ss 2.500000", &format!("-ss 4.000000 -t 3.000000 {anew}")));
        assert_eq!(line(&options(Preset::Mp4Compat, cut(3.0, None)), &stream), said(false, "", &format!("-ss 3.000000 {anew}")));
        assert_eq!(line(&fast, &stream), line(&piece, &stream));
        // The window does not show how large it may be as long as it is to be fast.
        assert!(line(&EncodeOptions { max_height: MaxHeight::P720, ..fast.clone() }, &plain).0);
        assert!(!line(&EncodeOptions { max_height: MaxHeight::P720, ..piece.clone() }, &plain).0 && !line(&EncodeOptions { preset: Preset::Mp4Small, ..fast.clone() }, &plain).0);
        // If nothing was found that way, everything is read from the beginning. And there may be no sound in this piece.
        let plan = Plan::new(&piece, &stream).unwrap();
        let (near, far) = (Way::default(), Way { from_beginning: true, ..Default::default() });
        assert_eq!((plan.is_guess(near), plan.is_guess(far), plan.words(far)), (true, false, Words { before: vec![], after: format!("-ss 6.500000 -t 3.000000 {anew}").split(' ').map(String::from).collect() }));
        assert!(!Plan::new(&piece, &plain).unwrap().is_guess(near));
        let silent = plan.words(Way { left_out: 1, ..far }).after.join(" ");
        assert!(silent.contains(" -an ") && !silent.contains("0:a:0") && !silent.contains("aac"), "{silent}");
        let made = |begins, seconds| Made { pictures: Some(Part { begins, seconds }), sound: Some(Part { begins: 0.0, seconds: 3.0 }), early: 0 };
        assert_eq!([made(0.0, 3.0), made(0.04, 2.92), made(1.0, 2.0), made(0.0, 2.0), Made { pictures: None, ..made(0.0, 0.0) }].map(|made| plan.lacks_pictures(&made)), [false, false, true, true, true]);

        let small = line(&options(Preset::Mp4Small, None), &plain);
        assert!(!small.0 && small.2.contains("-crf 26") && small.2.contains("min(ih,1080)") && small.2.contains("-b:a 128k"), "{small:?}");
        // It is a small one whatever else is said.
        assert!(line(&EncodeOptions { max_height: MaxHeight::Original, ..options(Preset::Mp4Small, None) }, &plain).2.contains("min(ih,1080)"));
        use VideoCodec::{Hevc, H264};
        for (preset, codec, all) in [
            (Preset::Mp4Compat, H264, ["16", "18", "20", "23"]),
            (Preset::Mp4Small, H264, ["18", "20", "23", "26"]),
            (Preset::Mp4Compat, Hevc, ["20", "22", "24", "28"]),
            (Preset::Mp4Small, Hevc, ["22", "24", "26", "30"]),
        ] {
            for (quality, crf) in [Quality::Best, Quality::High, Quality::Normal, Quality::Small].into_iter().zip(all) {
                let (copies, _, after) = line(&EncodeOptions { quality, codec, ..options(preset, None) }, &hevc);
                assert!(!copies && after.contains(&format!("-crf {crf} ")), "{preset:?} {codec:?} {quality:?}: {after}");
            }
        }
        // Not even what is HEVC already is copied, however fast it is to be.
        let packed = "-c:v libx265 -preset fast -crf 24 -tag:v hvc1 -x265-params log-level=error -pix_fmt yuv420p";
        for info in [&plain, &hevc] {
            for options in [options(Preset::Mp4Compat, None), fast.clone()] {
                let (copies, _, after) = line(&EncodeOptions { codec: Hevc, ..options }, info);
                assert!(!copies && after.contains(packed), "{after}");
            }
        }
        let low = line(&EncodeOptions { max_height: MaxHeight::P480, ..options(Preset::Mp4Compat, None) }, &plain);
        assert!(!low.0 && low.2.contains("min(ih,480)"));

        // Films only ever lose pictures, and are copied if they need not.
        for (rate, max_fps, filter) in [
            (Some(60.0), MaxFps::F30, Some("fps=30,")),
            (Some(30.0), MaxFps::F24, Some("fps=24,")),
            (Some(59.94), MaxFps::F60, None),
            (Some(30.0), MaxFps::F30, None),
            (Some(10.0), MaxFps::F24, None),
            (Some(240.0), MaxFps::Original, None),
            (None, MaxFps::F30, Some("fps=min(source_fps\\,30),")),
        ] {
            let info = ProbeInfo { rate, is_steady: true, ..plain.clone() };
            let film = EncodeOptions { max_fps, ..options(Preset::Mp4Compat, None) };
            assert_eq!(line(&film, &info).0, filter.is_none(), "{rate:?} {max_fps:?}");
            let anew = line(&EncodeOptions { quality: Quality::Small, ..film.clone() }, &info).2;
            assert_eq!((anew.contains("fps="), anew.contains(filter.unwrap_or("-vf scale"))), (filter.is_some(), true), "{anew}");
            // The average says nothing about how many there are in one place.
            let (copies, _, anew) = line(&film, &ProbeInfo { is_steady: false, ..info });
            let thins = anew.contains("-vf select='isnan(prev_selected_t)+gt(") && anew.contains(" -fps_mode vfr -enc_time_base 1/90000 ");
            assert_eq!((copies, thins, anew.contains("fps=")), (max_fps == MaxFps::Original, max_fps != MaxFps::Original, false), "{anew}");
        }

        // The picture at 32/30 seconds is still there, and what is a little less than 2.3 does not become less.
        for (start, end, before, after) in [(32.0 / 30.0, 59.0 / 30.0, "-ss 1.066666", "-t 0.900000 "), (2.3, 4.6, "-ss 2.300000", "-t 2.300000 "), (1.0666667, 2.0, "-ss 1.066666", "-t 0.933333 ")] {
            let (_, own_before, own_after) = line(&options(Preset::Mp4Compat, cut(start, end)), &plain);
            assert!(own_before == before && own_after.starts_with(after), "{own_before} {own_after}");
        }

        // Without its sound, a film is copied whatever that sound was.
        let odd = info("H.264", "AC-3");
        let mute = |options: &EncodeOptions| EncodeOptions { mute: true, ..options.clone() };
        let whole = options(Preset::Mp4Compat, None);
        assert_eq!(line(&mute(&whole), &odd), said(true, "", "-map 0:V:0 -c copy -an -movflags +faststart -f mp4"));
        assert_eq!(line(&mute(&fast), &odd), said(true, "-ss 6.500000", "-t 3.000000 -map 0:V:0 -c copy -map_chapters -1 -avoid_negative_ts make_zero -an -movflags +faststart -f mp4"));
        assert!(!line(&whole, &odd).0 && !line(&mute(&fast), &stream).0 && !line(&mute(&whole), &hevc).0);
        assert!(line(&mute(&whole), &hevc).2.contains(" -an ") && !line(&mute(&whole), &hevc).2.contains("aac"));
        // Whoever wants less sound does not lose anything of the pictures. The usual bitrate changes nothing.
        let loud = ProbeInfo { audio_bitrate: Some(320_000), ..plain.clone() };
        assert_eq!(line(&EncodeOptions { audio_bitrate: AudioBitrate::K128, ..whole.clone() }, &loud), said(true, "", "-map 0:V:0 -map 0:a:0 -c:v copy -c:a aac -b:a 128k -movflags +faststart -f mp4"));
        assert_eq!(line(&whole, &loud), line(&whole, &plain));
        assert!(line(&EncodeOptions { audio_bitrate: AudioBitrate::K128, ..fast.clone() }, &loud).2.contains("-c copy "));

        // Sound that is copied out of a film is looked for behind the original.
        assert_eq!(line(&options(Preset::AudioM4a, cut(6.5, 9.5)), &plain), said(true, "", "-ss 6.500000 -t 3.000000 -map 0:a:0 -vn -c:a copy -movflags +faststart -f ipod"));
        assert_eq!(line(&options(Preset::AudioMp3, cut(6.5, 9.5)), &plain), said(false, "-ss 6.500000", "-t 3.000000 -map 0:a:0 -vn -c:a libmp3lame -b:a 192k -id3v2_version 3 -f mp3"));
        let loud = ProbeInfo { channels: Some(6), samples: Some(96_000), ..hevc.clone() };
        assert!(line(&options(Preset::Mp4Compat, None), &loud).2.contains("-b:a 192k -ac 2 -ar 48000"));

        let music = |codec: &str, bits, rate| ProbeInfo { kind: Some(MediaKind::Audio), duration: Some(100.0), audio_codec: Some(codec.into()), audio_bits: bits, audio_bitrate: rate, is_wav: codec == "PCM", ..Default::default() };
        let flac = line(&options(Preset::AudioFlac, cut(6.5, 9.5)), &music("FLAC", Some(24), None));
        assert_eq!(flac, said(false, "-ss 6.500000", "-t 3.000000 -map 0:a:0 -vn -c:a flac -sample_fmt s32 -f flac"));
        assert_eq!(line(&options(Preset::AudioWav, cut(6.5, 9.5)), &music("PCM", Some(24), None)), said(false, "-ss 6.500000", "-t 3.000000 -map 0:a:0 -vn -c:a pcm_s24le -rf64 auto -f wav"));
        assert_eq!(line(&options(Preset::AudioWav, None), &music("PCM", Some(24), None)), said(true, "", "-map 0:a:0 -vn -c:a copy -rf64 auto -f wav"));
        let fine = line(&options(Preset::AudioFlac, None), &music("PCM", Some(32), None)).2;
        assert!(fine.contains("-c:a flac -strict -2 -sample_fmt s32 -bits_per_raw_sample 32 -f flac"), "{fine}");
        let float = ProbeInfo { is_float: true, ..music("PCM", Some(32), None) };
        assert!(why_not(&options(Preset::AudioFlac, None), &float).unwrap().contains("부동소수점") && line(&options(Preset::AudioWav, cut(1.0, 2.0)), &float).2.contains("pcm_f32le"));
        assert!(line(&options(Preset::AudioWav, None), &music("FLAC", Some(24), None)).2.contains("-c:a pcm_s24le") && line(&options(Preset::AudioWav, None), &music("MP3", None, None)).2.contains("-c:a pcm_s16le"));
        // Sound becomes smaller if somebody wants that, whether it is a piece or all of it, and out of a film as well.
        for (kind, preset, codec) in [(MediaKind::Audio, Preset::AudioMp3, "MP3"), (MediaKind::Video, Preset::AudioM4a, "AAC")] {
            for trim in [None, cut(1.0, 2.0)] {
                let copies = |rate, audio_bitrate| line(&EncodeOptions { audio_bitrate, ..options(preset, trim) }, &ProbeInfo { kind: Some(kind), ..music(codec, None, rate) }).0;
                use AudioBitrate::*;
                assert_eq!([K128, K192, K320].map(|wanted| copies(Some(320_000), wanted)), [false, false, true], "{codec} {trim:?}");
                assert_eq!([K128, K192, K320].map(|wanted| copies(Some(140_000), wanted)), [true; 3], "{codec} {trim:?}");
                // Nobody knows what it has.
                assert_eq!([K128, K192, K320].map(|wanted| copies(None, wanted)), [false, true, true], "{codec} {trim:?}");
            }
        }

        // Channels and samples that somebody has asked for are never copied, unless they are like that already.
        let as_it_is = |codec: &str| ProbeInfo { channels: Some(2), samples: Some(44_100), ..music(codec, Some(16), Some(128_000)) };
        for (preset, codec) in [(Preset::AudioMp3, "MP3"), (Preset::AudioM4a, "AAC"), (Preset::AudioWav, "PCM"), (Preset::AudioFlac, "FLAC")] {
            let of = |channels, sample_rate, info: &ProbeInfo| line(&EncodeOptions { channels, sample_rate, ..options(preset, None) }, info);
            let (info, may_copy) = (as_it_is(codec), preset != Preset::AudioFlac);
            let one = ProbeInfo { channels: Some(1), ..info.clone() };
            use {AudioChannels::*, SampleRate::*};
            assert_eq!([of(AudioChannels::Original, SampleRate::Original, &info).0, of(AudioChannels::Original, K44, &info).0, of(Mono, K44, &one).0], [may_copy; 3], "{codec}");
            for (channels, sample_rate, info, words) in [(Mono, SampleRate::Original, &info, " -ac 1 "), (AudioChannels::Original, K48, &info, " -ar 48000 "), (Mono, K48, &one, " -ac 1 -ar 48000 ")] {
                let (copies, _, after) = of(channels, sample_rate, info);
                assert!(!copies && after.contains(words) && !after.contains("copy"), "{codec}: {after}");
            }
            // Nobody knows what it has.
            assert!(!of(Mono, SampleRate::Original, &ProbeInfo { channels: None, ..info.clone() }).0 && !of(AudioChannels::Original, K44, &ProbeInfo { samples: None, ..info }).0);
        }
        let wide = ProbeInfo { channels: Some(6), samples: Some(96_000), ..music("FLAC", Some(24), None) };
        let after = line(&EncodeOptions { channels: AudioChannels::Mono, sample_rate: SampleRate::K44, ..options(Preset::AudioMp3, None) }, &wide).2;
        assert!(after.contains("-b:a 192k -ac 1 -ar 44100 -id3v2") && !after.contains("-ac 2"), "{after}");

        // Only films with more light than usual are made darker.
        let bright = ProbeInfo { is_hdr: true, light: ("bt2020", "smpte2084"), ..hevc.clone() };
        assert!(line(&options(Preset::Mp4Compat, None), &bright).2.contains("zscale=tin=smpte2084:min=bt2020nc:pin=bt2020:t=linear") && !anew.contains("tonemap"));
    }

    #[test]
    fn graphics_cards_are_told_what_they_understand() {
        let info = ProbeInfo::of(&film("HEVC", 8, "AAC"), "a.mkv");
        let said = |encoder, codec, preset, quality| {
            let options = EncodeOptions { codec, quality, hw_encode: true, ..EncodeOptions::new(preset) };
            Plan::new(&options, &info).unwrap().words(Way { gpu: Some(encoder), ..Default::default() }).after.join(" ")
        };
        use VideoCodec::{Hevc, H264};
        let rest = |pixels: &str| format!("-pix_fmt {pixels} -vf scale=trunc(iw/2)*2:trunc(ih/2)*2 -c:a aac -b:a 192k -movflags +faststart -f mp4");
        for (encoder, codec, how, pixels) in [
            ("h264_nvenc", H264, "-preset p5 -tune hq -rc vbr -cq 24 -b:v 0", "yuv420p"),
            ("hevc_nvenc", Hevc, "-preset p5 -tune hq -rc vbr -cq 27 -b:v 0 -tag:v hvc1", "yuv420p"),
            ("h264_qsv", H264, "-preset medium -global_quality 23", "nv12"),
            ("hevc_qsv", Hevc, "-preset medium -global_quality 27 -tag:v hvc1", "nv12"),
            ("h264_amf", H264, "-quality balanced -rc cqp -qp_i 21 -qp_p 23 -qp_b 25", "yuv420p"),
            ("hevc_amf", Hevc, "-quality balanced -rc cqp -qp_i 25 -qp_p 27 -tag:v hvc1", "yuv420p"),
        ] {
            assert_eq!(said(encoder, codec, Preset::Mp4Compat, Quality::Normal), format!("-map 0:V:0 -map 0:a:0 -c:v {encoder} {how} {}", rest(pixels)));
        }
        let numbers = [Quality::Best, Quality::High, Quality::Normal, Quality::Small].map(|quality| said("h264_nvenc", H264, Preset::Mp4Small, quality));
        assert!(numbers.iter().zip([22, 24, 27, 30]).all(|(said, number)| said.contains(&format!("-cq {number} "))), "{numbers:?}");

        // Tiny pictures stay with the processor.
        let may = |options: EncodeOptions, size| Plan::new(&options, &ProbeInfo { size, ..info.clone() }).unwrap().may_use_gpu();
        let wanted = EncodeOptions { hw_encode: true, ..EncodeOptions::new(Preset::Mp4Compat) };
        for (size, expected) in [(Some((1920, 1080)), true), (Some((128, 128)), true), (Some((1920, 126)), false), (Some((100, 1080)), false), (None, true)] {
            assert_eq!(may(wanted.clone(), size), expected, "{size:?}");
        }
        let size_of = |max_height, size| Plan::new(&EncodeOptions { max_height, ..wanted.clone() }, &ProbeInfo { size: Some(size), ..info.clone() }).unwrap().made_size();
        assert_eq!([size_of(MaxHeight::Original, (1920, 1080)), size_of(MaxHeight::P720, (1080, 1920)), size_of(MaxHeight::P1080, (640, 360))], [Some((1920, 1080)), Some((720, 1280)), Some((640, 360))]);
        assert!(!may(EncodeOptions { hw_encode: false, ..wanted.clone() }, None) && !may(EncodeOptions { target_mb: Some(100), ..wanted.clone() }, None));
        assert!(!may(EncodeOptions { preset: Preset::Gif, trim: cut(1.0, 2.0), ..wanted }, None));
    }

    const fn part(left: f32, top: f32, right: f32, bottom: f32) -> CropRect {
        CropRect { left, top, right, bottom }
    }

    #[test]
    fn a_part_of_the_pictures_has_sides_that_films_can_have() {
        for (size, rect, film, animation) in [
            ((1920, 1080), part(0.25, 0.25, 0.75, 0.75), (960, 540), (960, 540)),
            // To the nearest pixel, and then down to an even one.
            ((321, 241), part(0.1, 0.1, 0.9, 0.9), (256, 192), (256, 192)),
            ((1000, 1000), part(0.0, 0.0, 0.1009, 0.1011), (100, 100), (100, 100)),
            ((321, 241), part(0.0, 0.0, 1.0, 1.0), (320, 240), (320, 240)),
            // Encoders need more than what somebody can choose.
            ((1920, 1080), part(0.5, 0.5, 0.5005, 0.501), (16, 16), (4, 4)),
            ((1920, 1080), part(0.999, 0.0, 1.0, 1.0), (16, 1080), (4, 1080)),
            // There is no more than that.
            ((10, 7), part(0.2, 0.2, 0.3, 0.9), (10, 6), (4, 4)),
        ] {
            assert_eq!((cropped_size(size, rect, true), cropped_size(size, rect, false)), (film, animation), "{size:?} {rect:?}");
        }
        // Nothing is cut out where nothing is left, and all of it is no part.
        assert_eq!([part(0.0, 0.0, 1.0, 1.0), part(-1.0, -0.5, 2.0, 1.5), part(0.5, 0.0, 0.5, 1.0), part(1.5, 0.0, 2.0, 1.0)].map(CropRect::inside), [None; 4]);
        assert_eq!(part(-1.0, 0.5, 0.5, 2.0).inside(), Some(part(0.0, 0.5, 0.5, 1.0)));
    }

    #[test]
    fn a_part_of_the_pictures_is_always_made_anew() {
        let info = ProbeInfo::of(&film("H.264", 8, "AAC"), "a.mkv");
        let middle = Some(part(0.25, 0.25, 0.75, 0.75));
        // Without its sound, a piece takes only one step.
        let of = |preset, crop| EncodeOptions { crop, trim: cut(1.0, 3.0), mute: true, ..EncodeOptions::new(preset) };
        // All of it would be copied otherwise, and so would a piece that is to be cut fast.
        assert!(line(&EncodeOptions { trim: None, ..of(Preset::Mp4Compat, None) }, &info).0 && line(&EncodeOptions { fast_copy: true, ..of(Preset::Mp4Compat, None) }, &info).0);
        for options in [EncodeOptions { trim: None, ..of(Preset::Mp4Compat, middle) }, EncodeOptions { fast_copy: true, ..of(Preset::Mp4Compat, middle) }, EncodeOptions { fast_copy: true, mute: true, ..of(Preset::Mp4Small, middle) }] {
            assert!(!line(&options, &info).0, "{options:?}");
        }
        // It is cut out after the pictures were chosen, and before they get smaller or lose their light.
        let cuts = |least| format!("scale='max(1,round(iw*sar))':ih,setsar=1,crop='min(max(floor(iw*0.50000000/2+0.25)*2,{least}),floor(iw/2)*2)':'min(max(floor(ih*0.50000000/2+0.25)*2,{least}),floor(ih/2)*2)':'min(floor(iw*0.25000000/2+0.25)*2,iw-ow)':'min(floor(ih*0.25000000/2+0.25)*2,ih-oh)'");
        let filter = |crop, preset, info: &ProbeInfo| {
            let options = of(preset, crop);
            let plan = Plan::new(&options, info).unwrap();
            if preset.is_mp4() { plan.film_filter() } else { plan.moving(Way::default(), None).1 }
        };
        for (preset, least) in [(Preset::Mp4Compat, 16), (Preset::Mp4Small, 16), (Preset::Gif, 4), (Preset::AnimWebp, 4)] {
            for is_hdr in [false, true] {
                let info = ProbeInfo { is_hdr, ..info.clone() };
                let lying = filter(middle, preset, &ProbeInfo { lies: true, ..info.clone() });
                let [with, without] = [middle, None].map(|crop| filter(crop, preset, &info));
                let at = with.find(&cuts(least)).unwrap_or_else(|| panic!("{with}"));
                let rest = with.replacen(&format!("{},", cuts(least)), "", 1);
                assert_eq!(rest, without, "{preset:?}");
                assert_eq!(lying, with.replace("scale='max(1,round(iw*sar))':ih,", "scale=iw:'max(1,round(ih/sar))',"));
                assert!(with[at..].contains(",scale=") && !with[..at].contains("tonemap") && (preset.is_mp4() || with[..at].contains("fps=")), "{with}");
            }
        }
        // All of it is no part, and nobody sees a part of the sound.
        for (preset, crop) in [(Preset::Mp4Compat, Some(part(0.0, 0.0, 1.0, 1.0))), (Preset::AudioMp3, middle), (Preset::AudioM4a, middle)] {
            let all = EncodeOptions { trim: None, ..of(preset, crop) };
            assert_eq!(line(&all, &info), line(&EncodeOptions { crop: None, ..all.clone() }, &info), "{preset:?}");
        }
    }

    #[test]
    fn a_part_of_the_pictures_is_measured_as_it_is_seen() {
        let of = |turn, shown, options: EncodeOptions| {
            let mut movie = film("H.264", 8, "AAC");
            (movie.tracks[0].turn, movie.tracks[0].shown) = (turn, shown);
            let info = ProbeInfo::of(&movie, "a.mkv");
            let plan = Plan::new(&options, &info).unwrap();
            (plan.made_size().unwrap(), plan.may_use_gpu())
        };
        let options = |rect, max_height| EncodeOptions { crop: Some(rect), max_height, hw_encode: true, ..EncodeOptions::new(Preset::Mp4Compat) };
        let upper = part(0.0, 0.0, 1.0, 0.5);
        assert_eq!(of(0, None, options(upper, MaxHeight::Original)).0, (1920, 540));
        // A phone that was held upright, and pictures that are stored narrower than they are.
        for turn in [90, 270] {
            assert_eq!(of(turn, None, options(upper, MaxHeight::Original)).0, (1080, 960));
        }
        assert_eq!(of(180, None, options(upper, MaxHeight::Original)).0, (1920, 540));
        assert_eq!(of(0, Some((2560, 1080)), options(upper, MaxHeight::Original)).0, (2560, 540));
        assert_eq!(of(90, Some((2560, 1080)), options(upper, MaxHeight::Original)).0, (1080, 1280));
        // The limit counts for what is left.
        assert_eq!(of(0, None, options(upper, MaxHeight::P720)).0, (1920, 540));
        assert_eq!(of(0, None, options(part(0.0, 0.0, 0.5, 1.0), MaxHeight::P720)).0, (720, 810));
        // So does the least that graphics cards take.
        for (side, expected) in [(0.12, true), (0.11, false)] {
            assert_eq!(of(0, None, options(part(0.0, 0.0, 1.0, side), MaxHeight::Original)).1, expected, "{side}");
        }
    }

    /// Lime, white, red and blue from the upper left to the lower right, for whoever sees it: 120×240. It is stored on its side, and narrower.
    pub fn four_colors(tool: &Path, folder: &Folder) -> PathBuf {
        let boxes = [(90, 0, "lime"), (0, 60, "blue"), (90, 60, "white")].map(|(x, y, color)| format!("drawbox=x={x}:y={y}:w=90:h=60:c={color}:t=fill")).join(",");

        let lying = make(tool, folder, "lying.mp4", &format!("-f lavfi -i color=c=red:s=180x120:r=10:d=1,{boxes},setsar=4/3 -c:v libx264 -preset ultrafast -pix_fmt yuv420p")).unwrap();
        make(tool, folder, "phone.mp4", &format!("-display_rotation 90 -i {} -c copy", lying.display())).unwrap()
    }

    /// What is seen in the middle of the picture, and close to two of its corners: all of it has this color.
    #[track_caller]
    fn is_all(tool: &Path, path: &Path, color: [u8; 3]) {
        let picture = picture(tool, path, 0.0);
        for (x, y) in [(80, 60), (6, 6), (153, 113)] {
            let found = &picture[(y * 160 + x) * 3..][..3];
            assert!(found.iter().zip(color).all(|(a, b)| a.abs_diff(b) < 40), "{found:?} instead of {color:?} at {x} {y} in {}", path.display());
        }
    }

    /// Everything that can go wrong at once: it lies on its side, its pixels are no squares, and only a part of its time is wanted.
    #[test]
    fn a_part_of_a_phone_film_is_what_somebody_saw() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-crop");
        let phone = four_colors(&tool, &folder);
        let about = info(&tool, &phone);
        assert_eq!(about.upright, Some((120, 240)));
        let quarters = [(part(0.0, 0.0, 0.5, 0.5), [0, 255, 0]), (part(0.5, 0.0, 1.0, 0.5), [255; 3]), (part(0.0, 0.5, 0.5, 1.0), [255, 0, 0]), (part(0.5, 0.5, 1.0, 1.0), [0, 0, 255])];
        for (crop, color) in quarters {
            let options = EncodeOptions { crop: Some(crop), trim: cut(0.2, 0.6), fast_copy: true, ..EncodeOptions::new(Preset::Mp4Compat) };
            let done = convert(&tool, &phone, &options).unwrap();
            let made = info(&tool, &done.path);
            assert_eq!((done.was_copied, made.size, made.upright), (false, Some((60, 120)), Some((60, 120))));
            assert_eq!(Plan::new(&options, &about).unwrap().made_size(), made.size);
            assert!((made.duration.unwrap() - 0.4).abs() < 0.11, "{:?}", made.duration);
            is_all(&tool, &done.path, color);
        }
        let (crop, color) = quarters[3];
        let gif = convert(&tool, &phone, &EncodeOptions { crop: Some(crop), ..EncodeOptions::new(Preset::Gif) }).unwrap();
        let file = std::fs::read(&gif.path).unwrap();
        assert_eq!((&file[..4], &file[6..10]), (&b"GIF8"[..], &[60, 0, 120, 0][..]));
        is_all(&tool, &gif.path, color);
        let webp = convert(&tool, &phone, &EncodeOptions { crop: Some(crop), ..EncodeOptions::new(Preset::AnimWebp) }).unwrap();
        let file = std::fs::read(&webp.path).unwrap();
        assert_eq!((&file[12..16], &file[24..30]), (&b"VP8X"[..], &[59, 0, 0, 119, 0, 0][..]));
        // The smallest part that there is, in both codecs, and one that has to fit into a limit.
        for (codec, target_mb) in [(VideoCodec::H264, None), (VideoCodec::Hevc, None), (VideoCodec::H264, Some(1))] {
            let done = convert(&tool, &phone, &EncodeOptions { crop: Some(part(0.99, 0.99, 1.0, 1.0)), codec, target_mb, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
            assert_eq!(info(&tool, &done.path).size, Some((16, 16)), "{codec:?}");
            is_all(&tool, &done.path, color);
        }
    }

    #[test]
    fn room_is_shared_out_between_pictures_and_sound() {
        let info = ProbeInfo { bytes: 1 << 30, ..ProbeInfo::of(&film("HEVC", 8, "AAC"), "a.mkv") };
        let limited = |most| EncodeOptions { target_mb: Some(most), ..EncodeOptions::new(Preset::Mp4Compat) };
        let rates = |options: &EncodeOptions, info: &ProbeInfo| Plan::new(options, info).unwrap().rates(Way::default()).unwrap();
        // A hundred seconds. All of it together never has more than was asked for.
        for (most, pictures, sound) in [(100, 7248, 192), (25, 1668, 192), (10, 616, 128), (5, 308, 64), (3, 159, 64)] {
            let found = rates(&limited(most), &info);
            assert_eq!(found, Rates { pictures, sound }, "{most} MB");
            assert!((found.pictures + found.sound) as u64 * 1000 * 100 / 8 < megabytes(most) * 94 / 100);
        }
        // Whoever wants less sound gets that, and none needs no room.
        assert_eq!(rates(&EncodeOptions { audio_bitrate: AudioBitrate::K96, ..limited(10) }, &info), Rates { pictures: 648, sound: 96 });
        assert_eq!(rates(&EncodeOptions { mute: true, ..limited(10) }, &info), Rates { pictures: 744, sound: 0 });
        // A second does not need a hundred megabytes, and what comes out of a small file is no large one.
        assert_eq!(rates(&EncodeOptions { trim: cut(1.0, 2.0), ..limited(100) }, &info).pictures, 1920 * 1080 * 30 / 4 / 1000);
        assert_eq!(rates(&limited(100), &ProbeInfo { bytes: 25_000_000, ..info.clone() }).pictures, 4000);

        let refused = |options: &EncodeOptions, info: &ProbeInfo| why_not(options, info).unwrap_or_default();
        let long = ProbeInfo { duration: Some(7200.0), ..info.clone() };
        assert!(refused(&limited(10), &long).contains("10 MB는 2:00:00 길이") && refused(&limited(100), &long).contains("너무 작습니다"));
        assert!(refused(&EncodeOptions { trim: cut(0.0, 60.0), ..limited(10) }, &long).is_empty());
        let endless = ProbeInfo { duration: None, ..info.clone() };
        assert!(refused(&limited(10), &endless).contains("길이를 알 수 없는") && refused(&EncodeOptions { trim: cut(5.0, 9.0), ..limited(10) }, &endless).is_empty());
        // Nothing else has a limit.
        assert!(refused(&EncodeOptions { preset: Preset::AudioMp3, ..limited(1) }, &long).is_empty());

        // Who gets more than that is told so.
        assert_eq!([too_large(&limited(10), 10_000_000), too_large(&EncodeOptions { preset: Preset::Gif, ..limited(10) }, 99 << 20), too_large(&EncodeOptions::new(Preset::Mp4Compat), 99 << 20)], [None, None, None]);
        assert!(too_large(&limited(10), 10_000_001).unwrap().contains("10 MB에 맞추려고 했지만"));

        // What is small enough stays as it is. A piece is always made anew, however fast it is to be.
        let plain = ProbeInfo { bytes: 9_000_000, ..ProbeInfo::of(&film("H.264", 8, "AAC"), "a.mkv") };
        assert!(line(&limited(10), &plain).0 && !line(&limited(10), &ProbeInfo { bytes: 10_000_000, ..plain.clone() }).0);
        assert!(!line(&EncodeOptions { trim: cut(1.0, 2.0), fast_copy: true, ..limited(10) }, &plain).0);

        // Word for word, as it was measured with ffmpeg 9.1.
        let said = |codec, pass| {
            let options = EncodeOptions { codec, ..limited(10) };
            Plan::new(&options, &info).unwrap().words(Way { pass, ..Default::default() }).after.join(" ")
        };
        const EVEN: &str = "-pix_fmt yuv420p -vf scale=trunc(iw/2)*2:trunc(ih/2)*2";
        const SOUND: &str = "-c:a aac -b:a 128k -movflags +faststart -f mp4";
        assert_eq!(said(VideoCodec::H264, 1), format!("-map 0:V:0 -c:v libx264 -preset fast -b:v 616k -pass 1 -passlogfile pass {EVEN} -an -f null"));
        assert_eq!(said(VideoCodec::H264, 2), format!("-map 0:V:0 -map 0:a:0 -c:v libx264 -preset fast -b:v 616k -pass 2 -passlogfile pass {EVEN} {SOUND}"));
        assert_eq!(said(VideoCodec::H264, 3), said(VideoCodec::H264, 2).replace("-b:v 616k", "-b:v 616k -maxrate 616k -bufsize 616k"));
        let hevc = |pass| format!("-c:v libx265 -preset fast -b:v 616k -tag:v hvc1 -x265-params pass={pass}:stats=pass.log:log-level=error {EVEN}");
        assert_eq!(said(VideoCodec::Hevc, 1), format!("-map 0:V:0 {} -an -f null", hevc(1)));
        assert_eq!(said(VideoCodec::Hevc, 2), format!("-map 0:V:0 -map 0:a:0 {} {SOUND}", hevc(2)));
    }

    #[test]
    fn opus_has_its_own_samples() {
        let music = |codec: &str, channels, rate| ProbeInfo { kind: Some(MediaKind::Audio), duration: Some(100.0), audio_codec: Some(codec.into()), channels: Some(channels), samples: Some(44_100), audio_bitrate: rate, ..Default::default() };
        let of = |change: &dyn Fn(&mut EncodeOptions), info: &ProbeInfo| {
            let mut options = EncodeOptions::new(Preset::AudioOpus);
            change(&mut options);
            let (copies, _, after) = line(&options, info);
            (copies, after)
        };
        let anew = |rate: &str| (false, format!("-map 0:a:0 -vn -c:a libopus -b:a {rate} -f opus"));
        let flac = music("FLAC", 2, None);
        for sample_rate in [SampleRate::Original, SampleRate::K44, SampleRate::K48] {
            assert_eq!(of(&|options| options.sample_rate = sample_rate, &flac), anew("128k -ar 48000"));
        }
        // One channel cannot have more, and nobody knows how many there are if that is not said.
        let loud = |options: &mut EncodeOptions| options.audio_bitrate = AudioBitrate::K320;
        assert_eq!(of(&loud, &flac), anew("320k -ar 48000"));
        assert_eq!(of(&loud, &music("FLAC", 1, None)), anew("256k -ar 48000"));
        assert_eq!(of(&loud, &ProbeInfo { channels: None, ..flac.clone() }), anew("256k -ar 48000"));
        assert_eq!(of(&|options| (options.audio_bitrate, options.channels) = (AudioBitrate::K320, AudioChannels::Mono), &flac), anew("256k -ac 1 -ar 48000"));
        assert_eq!(of(&|_| {}, &ProbeInfo { channels: Some(6), samples: Some(96_000), ..flac }), anew("128k -ar 48000 -ac 2"));

        let copied = (true, "-map 0:a:0 -vn -c:a copy -f opus".to_string());
        for (rate, expected) in [(Some(96_000), true), (None, true), (Some(256_000), false)] {
            let found = of(&|options| options.sample_rate = SampleRate::K44, &music("Opus", 2, rate));
            assert_eq!(found == copied, expected, "{rate:?}: {found:?}");
        }
        let opus = music("Opus", 2, Some(96_000));
        assert!(!of(&|options| options.channels = AudioChannels::Mono, &opus).0 && !of(&|options| options.trim = cut(1.0, 2.0), &opus).0);
        assert_eq!(output_name("노래.flac", Preset::AudioOpus, None), "노래.opus");
    }

    #[test]
    fn moving_pictures_are_short() {
        let long = ProbeInfo::of(&film("H.264", 8, "AAC"), "a.mkv");
        for preset in [Preset::Gif, Preset::AnimWebp] {
            let of = |trim, info: &ProbeInfo| why_not(&EncodeOptions { trim, ..EncodeOptions::new(preset) }, info);
            assert!(of(None, &long).unwrap().contains("60초") && of(cut(10.0, 70.5), &long).unwrap().contains("1:00.5"));
            assert_eq!((of(cut(10.0, 70.0), &long), of(cut(45.0, None), &long)), (None, None));
            // Nobody knows how long it is.
            let endless = ProbeInfo { duration: None, ..long.clone() };
            assert!(of(None, &endless).unwrap().contains("길이를 알 수 없는") && of(cut(10.0, 20.0), &endless).is_none() && of(cut(0.0, 61.0), &endless).unwrap().contains("60초"));
        }
        // Films may be as long as they are.
        assert_eq!(why_not(&EncodeOptions::new(Preset::Mp4Compat), &long), None);

        let moving = |trim, info: &ProbeInfo| {
            let options = EncodeOptions { trim, ..EncodeOptions::new(Preset::Gif) };
            let (before, filter) = Plan::new(&options, info).unwrap().moving(Way::default(), None);
            (before.join(" "), filter)
        };
        let (before, filter) = moving(cut(10.0, 15.0), &long);
        assert!(before == "-ss 10.000000 -t 5.000000" && filter.starts_with("fps=15,scale=") && filter.contains("min(iw*sar,480)"), "{before} {filter}");
        let (before, filter) = moving(cut(10.0, 15.0), &ProbeInfo { needs_coarse_seek: true, ..long.clone() });
        assert!(before == "-ss 6.000000 -t 9.000000" && filter.starts_with("trim=start=4.000000:end=9.000000,setpts=PTS-STARTPTS,fps=15,"), "{before} {filter}");
        assert!(!moving(cut(0.0, 5.0), &ProbeInfo { rate: Some(10.0), ..long }).1.contains("fps="));
    }

    #[test]
    fn whatever_is_missing_is_said() {
        let silent = ProbeInfo { audio_codec: None, ..ProbeInfo::of(&film("H.264", 8, "AAC"), "a.mkv") };
        let music = ProbeInfo { kind: Some(MediaKind::Audio), audio_codec: Some("MP3".into()), ..Default::default() };
        let of = |preset, info: &ProbeInfo| why_not(&EncodeOptions::new(preset), info).unwrap_or_default();
        assert!(of(Preset::AudioMp3, &silent).contains("소리가 없는") && of(Preset::Mp4Compat, &music).contains("화면이 없는") && of(Preset::Mp4Compat, &ProbeInfo::default()).contains("변환할 수 있는"));
        assert_eq!((MediaKind::of_name("a.MKV"), MediaKind::of_name("a.flac"), MediaKind::of_name("a.gif"), MediaKind::of_name("a.png")), (Some(MediaKind::Video), Some(MediaKind::Audio), Some(MediaKind::AnimatedGif), None));
        assert!(reason("\n[libx264 @ 000001d2f765c800] width not divisible by 2 (3x3)\nConversion failed!").ends_with("FFmpeg: width not divisible by 2 (3x3)"));
        assert!(reason("av_interleaved_write_frame(): No space left on device").contains("공간") && reason(" \n").contains("까닭"));
        // Only a film without sound can do without it, and only if nothing else has gone wrong.
        let (pictures, sound) = ("[vost#0:0/libx264 @ 000001a1df8c5100] Empty output stream\n", "[aost#0:1/aac @ 00000208f43ff8c0] Empty output stream\n");
        let alone = "[aost#0:0/copy @ 000001b03b427500] Empty output stream\n[out#0/ipod @ 000001b03b4120c0] Output file is empty, nothing was encoded\n";
        let of = |said: &str| what_is_empty(said).map(|trouble| if let Trouble::NoSound(tracks) = trouble { tracks } else { 0 });
        assert_eq!([of(sound), of(pictures), of(&[pictures, sound].concat()), of(alone), of(&["[aac @ 00] Error\n", sound].concat()), of("")], [Some(1), Some(0), Some(0), Some(0), None, None]);
        // Which one of several it is.
        let [second, third, far] = ["0:2", "0:3", "0:12"].map(|number| sound.replace("0:1", number));
        assert_eq!([of(&second), of(&[&second[..], &third].concat()), of(&far), of(&[&third, pictures].concat())], [Some(0b10), Some(0b110), Some(1 << 11), Some(0)]);
    }

    /// As DobongCam records it: everything, and then what the computer and somebody in front of it have said.
    fn recorded() -> ProbeInfo {
        let mut movie = film("H.264", 8, "AAC");
        movie.tracks.truncate(1);
        for (title, channels) in [("Mix", 2), ("System", 6), ("Microphone", 1)] {
            let samples = Some(if title == "System" { 96_000 } else { 48_000 });
            movie.tracks.push(Track { kind: Kind::Sound, codec: "AAC".into(), title: title.into(), channels: Some(channels), samples, bitrate: Some(128_000), is_default: title == "Mix", ..Default::default() });
        }
        ProbeInfo::of(&movie, "a.mp4")
    }

    #[test]
    fn films_keep_all_of_their_tracks() {
        const TRACKS: &str = "-map 0:V:0 -map 0:a -map_metadata 0 -disposition:a:0 +default -metadata:s:a:0 title=Mix -disposition:a:1 -default -metadata:s:a:1 title=System -disposition:a:2 -default -metadata:s:a:2 title=Microphone";
        const END: &str = "-movflags +faststart -f mp4";
        let info = recorded();
        let options = |preset, trim| EncodeOptions { trim, ..EncodeOptions::new(preset) };
        let whole = options(Preset::Mp4Compat, None);
        assert_eq!(line(&whole, &info).2, format!("{TRACKS} -c copy {END}"));
        let fast = EncodeOptions { fast_copy: true, ..options(Preset::Mp4Compat, cut(6.5, 9.5)) };
        assert_eq!(line(&fast, &info).2, format!("-t 3.000000 {TRACKS} -c copy -map_chapters -1 -avoid_negative_ts make_zero {END}"));
        // Only what has too many channels or samples loses some of them.
        let packed = "-c:a:0 aac -b:a:0 128k -c:a:1 aac -b:a:1 128k -ac:a:1 2 -ar:a:1 48000 -c:a:2 aac -b:a:2 128k";
        let small = line(&options(Preset::Mp4Small, None), &info);
        assert!(!small.0 && small.2.starts_with(TRACKS) && small.2.ends_with(&format!(" {packed} {END}")), "{}", small.2);
        let mono = line(&EncodeOptions { channels: AudioChannels::Mono, sample_rate: SampleRate::K44, ..options(Preset::Mp4Small, None) }, &info).2;
        assert!((0..3).all(|at| mono.contains(&format!("-ac:a:{at} 1 -ar:a:{at} 44100"))), "{mono}");
        assert!(!line(&EncodeOptions { mute: true, ..whole.clone() }, &info).2.contains("0:a"));
        // Everything that can only have one gets the usual one, wherever it is.
        let mut late = info.clone();
        late.audio_at = 2;
        for (info, at) in [(&info, 0), (&late, 2)] {
            assert_eq!(line(&options(Preset::AudioM4a, None), info).2, format!("-map 0:a:{at} -vn -c:a copy -movflags +faststart -f ipod"));
            assert!(line(&options(Preset::AudioMp3, None), info).2.starts_with(&format!("-map 0:a:{at} -vn -c:a libmp3lame")));
        }
        assert!(line(&whole, &late).2.contains("-disposition:a:0 -default") && line(&whole, &late).2.contains("-disposition:a:2 +default"));

        // What does not play everywhere is made anew without touching the pictures or the other tracks. The same goes for what is too large.
        let mut odd = info.clone();
        odd.audio_tracks[1].codec = "AC-3".into();
        odd.can_remux_mp4 = false;
        odd.can_fast_copy = false;
        let some = "-c:v copy -c:a:0 copy -c:a:1 aac -b:a:1 192k -ac:a:1 2 -ar:a:1 48000 -c:a:2 copy";
        assert_eq!(line(&whole, &odd), (true, String::new(), format!("{TRACKS} {some} {END}")));
        assert!(!line(&fast, &odd).0 && !line(&EncodeOptions { target_mb: Some(100), ..whole.clone() }, &odd).0);
        let mut loud = info.clone();
        loud.audio_tracks[2].bitrate = Some(320_000);
        assert!(line(&EncodeOptions { audio_bitrate: AudioBitrate::K128, ..whole.clone() }, &loud).2.contains("-c:v copy -c:a:0 copy -c:a:1 copy -c:a:2 aac -b:a:2 128k -movflags"));

        // Those without anything in this piece are left out, and the others stay what they are.
        let plan = Plan::new(&fast, &info).unwrap();
        let of = |left_out| plan.words(Way { copies: true, left_out, ..Default::default() }).after.join(" ");
        assert!(of(0b001).contains("-map 0:V:0 -map 0:a:1 -map 0:a:2 -map_metadata 0 -disposition:a:0 +default -metadata:s:a:0 title=System -disposition:a:1 -default -metadata:s:a:1 title=Microphone -c copy"), "{}", of(1));
        assert!(of(0b111).contains("-map 0:V:0 -c copy") && of(0b111).contains(" -an "));

        // All of them together have to fit into it.
        let rates = |most, left_out| {
            let options = EncodeOptions { target_mb: Some(most), quality: Quality::Small, ..whole.clone() };
            Plan::new(&options, &info).unwrap().rates(Way { left_out, ..Default::default() }).unwrap()
        };
        for (most, left_out, pictures, sound) in [(100, 0, 6864, 192), (25, 0, 1476, 128), (10, 0, 552, 64), (10, 0b100, 616, 64), (13, 0b100, 775, 96), (10, 0b111, 744, 0), (5, 0, 180, 64)] {
            assert_eq!(rates(most, left_out), Rates { pictures, sound }, "{most} MB {left_out:b}");
        }
        assert!(why_not(&EncodeOptions { target_mb: Some(3), ..options(Preset::Mp4Small, None) }, &info).unwrap().contains("너무 작습니다"));
    }

    #[test]
    fn it_is_known_how_far_it_has_come() {
        let (mut clock, mut seen) = (Clock::new(Some(10.0), 0.0), Vec::new());
        let said = "frame=1\nout_time_us=N/A\nspeed=N/A\nprogress=continue\r\nout_time_us=2500000\nspeed=   5x\nprogress=continue\nout_time_us=-20\nspeed=0x\nprogress=continue\nout_time_us=10200000\nspeed=2.04e+03x\nprogress=end\n";
        // However it is cut on the way.
        for part in said.as_bytes().chunks(7) {
            clock.feed(part, &mut |progress| seen.push(progress));
        }
        assert_eq!(seen[0], EncodeProgress { fraction: Some(0.0), ..Default::default() });
        assert_eq!(seen[1], EncodeProgress { fraction: Some(0.25), done: 2.5, speed: Some(5.0), remaining: Some(1.5) });
        assert_eq!((seen[2].done, seen[2].speed, seen[3].fraction, seen[3].remaining, seen.len()), (2.5, None, Some(0.999), Some(0.0), 4));
        // What was left out in front of the piece does not count.
        let (mut late, mut seen) = (Clock::new(Some(3.0), 3.0), Vec::new());
        late.feed(b"out_time_us=1000000\nprogress=continue\nout_time_us=4500000\nprogress=continue\nout_time_us=6060000\nprogress=end\n", &mut |progress| seen.push((progress.done * 100.0).round()));
        assert_eq!(seen, [0.0, 150.0, 306.0]);
        // Twice through the film, each of which is half of it.
        let (mut twice, mut seen) = (Clock::new(Some(10.0), 0.0), Vec::new());
        for pass in [1, 2] {
            twice.begin(pass);
            twice.feed(b"out_time_us=5000000\nspeed=5x\nprogress=continue\nout_time_us=10000000\nspeed=5x\nprogress=end\n", &mut |progress| seen.push(progress));
        }
        assert_eq!(seen.iter().map(|progress| (progress.fraction.unwrap(), progress.done, progress.remaining.unwrap())).collect::<Vec<_>>(), [(0.25, 2.5, 3.0), (0.5, 5.0, 2.0), (0.75, 7.5, 1.0), (0.999, 10.0, 0.0)]);
        let mut endless = Clock::new(None, 0.0);
        endless.feed(b"out_time_us=1000000\nspeed=1x\nprogress=continue\n", &mut |progress| assert_eq!((progress.fraction, progress.done, progress.remaining), (None, 1.0, None)));
    }

    #[test]
    fn a_new_file_never_takes_the_place_of_another() {
        let folder = Folder::new("encode-names");
        folder.write("a.mp4", "mine");
        drop(Partial::new(&folder.0).unwrap());
        assert_eq!(names_in(&folder), ["a.mp4"]);
        let date = SystemTime::now() - Duration::from_secs(1_000_000);
        let path = Partial::new(&folder.0).unwrap().finish(&folder.0, "a.mp4", Some(date)).unwrap();
        assert!(path == folder.0.join("a (2).mp4") && path.metadata().unwrap().modified().unwrap().duration_since(date).unwrap_or_default() < Duration::from_secs(1));
        assert!(Partial::new(&folder.0).unwrap().finish(&folder.0, "a?.mp4", None).is_err() && Partial::new(&folder.0.join("none")).is_err());
        assert_eq!((names_in(&folder), std::fs::read(folder.0.join("a.mp4")).unwrap()), (vec!["a (2).mp4".to_string(), "a.mp4".into()], b"mine".to_vec()));
    }

    // ---- only with ffmpeg on this computer ----

    fn names_in(folder: &Folder) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&folder.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// `None` if this ffmpeg does not know how.
    fn make(tool: &Path, folder: &Folder, name: &str, how: &str) -> Option<PathBuf> {
        let path = folder.0.join(name);
        let output = Command::new(tool).args(["-hide_banner", "-loglevel", "error", "-y"]).args(how.split(' ')).arg(&path).output().unwrap();
        output.status.success().then_some(path)
    }

    const PICTURES: &str = "-f lavfi -i testsrc2=s=322x242:r=30:d=12";
    const SOUND: &str = "-f lavfi -i sine=frequency=440:duration=12";

    /// Twelve seconds with a place to begin every four seconds.
    fn sample(tool: &Path, folder: &Folder, name: &str) -> PathBuf {
        make(tool, folder, name, &format!("{PICTURES} {SOUND} -c:v libx264 -preset ultrafast -g 120 -sc_threshold 0 -pix_fmt yuv420p -c:a aac -ar 48000 -ac 2")).unwrap()
    }

    fn convert(tool: &Path, source: &Path, options: &EncodeOptions) -> Result<EncodeOutput> {
        encode(tool, source, options, &Control::default(), &mut |_| {})
    }

    fn info(tool: &Path, path: &Path) -> ProbeInfo {
        Original::open(path).unwrap().look(&|| Some(tool.to_path_buf()))
    }

    #[track_caller]
    fn lasts(tool: &Path, path: &Path, seconds: f64, about: f64) {
        let duration = info(tool, path).duration.unwrap();
        assert!((duration - seconds).abs() <= about, "{}: {duration} instead of {seconds}", path.display());
    }

    /// The colors of the picture at this time, as one long row of bytes.
    fn picture(tool: &Path, path: &Path, at: f64) -> Vec<u8> {
        let how = ["-hide_banner", "-loglevel", "error", "-ss", &at.to_string(), "-i"];
        Command::new(tool).args(how).arg(path).args(["-frames:v", "1", "-s", "160x120", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"]).output().unwrap().stdout
    }

    fn difference(a: &[u8], b: &[u8]) -> f64 {
        assert!(!a.is_empty() && a.len() == b.len(), "{} {}", a.len(), b.len());
        a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / a.len() as f64
    }

    #[test]
    fn films_become_mp4_files() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-mp4");
        assert!([Preset::Mp4Compat, Preset::AudioMp3, Preset::Gif, Preset::AnimWebp].iter().all(|preset| probe_encoders(&tool).supports(*preset)));
        let mkv = sample(&tool, &folder, "도봉산.mkv");
        let original = std::fs::read(&mkv).unwrap();
        // In another box, everything stays as it is.
        let mut seen = Vec::new();
        let done = encode(&tool, &mkv, &EncodeOptions::new(Preset::Mp4Compat), &Control::default(), &mut |progress| seen.push(progress)).unwrap();
        assert_eq!((done.path.clone(), done.was_copied, done.keyframe_note, done.is_short), (folder.0.join("도봉산.mp4"), true, false, false));
        assert_eq!((done.source_bytes, done.bytes), (original.len() as u64, done.path.metadata().unwrap().len()));
        assert!(seen.len() > 1 && seen.last().unwrap().fraction == Some(1.0) && seen.windows(2).all(|pair| pair[0].fraction <= pair[1].fraction), "{seen:?}");
        assert!(difference(&picture(&tool, &mkv, 5.0), &picture(&tool, &done.path, 5.0)) == 0.0);
        lasts(&tool, &done.path, 12.0, 0.1);
        // It can be played before all of it is there.
        let file = std::fs::read(&done.path).unwrap();
        let place = |name: &[u8]| file.windows(4).position(|w| w == name).unwrap();
        assert!(place(b"moov") < place(b"mdat"));

        // What does not play everywhere is made anew, and small ones are small.
        let hevc = make(&tool, &folder, "b.mkv", "-f lavfi -i testsrc2=s=2561x1441:r=10:d=1 -f lavfi -i sine=d=1 -c:v ffv1 -pix_fmt yuv420p10le -c:a ac3").unwrap();
        let done = convert(&tool, &hevc, &EncodeOptions::new(Preset::Mp4Compat)).unwrap();
        let made = info(&tool, &done.path);
        assert!(!done.was_copied && made.can_remux_mp4 && made.size == Some((2560, 1440)), "{made:?}");
        let done = convert(&tool, &hevc, &EncodeOptions::new(Preset::Mp4Small)).unwrap();
        assert_eq!((done.path.file_name().unwrap().to_str().unwrap(), info(&tool, &done.path).size), ("b (2).mp4", Some((1920, 1080))));
        // One that stands upright is as wide as others are high.
        let upright = make(&tool, &folder, "c.mkv", "-f lavfi -i testsrc2=s=1440x2560:r=5:d=1 -c:v ffv1").unwrap();
        let done = convert(&tool, &upright, &EncodeOptions { max_height: MaxHeight::P720, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
        assert_eq!((info(&tool, &done.path).size, info(&tool, &done.path).audio_codec), (Some((720, 1280)), None));
        // The originals are what they were, and nothing else has been left behind.
        assert_eq!((std::fs::read(&mkv).unwrap() == original, names_in(&folder)), (true, ["b (2).mp4", "b.mkv", "b.mp4", "c.mkv", "c.mp4", "도봉산.mkv", "도봉산.mp4"].map(String::from).to_vec()));
    }

    /// Pictures of phones lie on their side, and say how to turn them.
    #[test]
    fn films_that_lie_on_their_side_stand_upright() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-turned");
        let lying = make(&tool, &folder, "lying.mp4", "-f lavfi -i testsrc2=s=320x240:r=10:d=1 -c:v libx264 -pix_fmt yuv420p").unwrap();
        let turned = make(&tool, &folder, "phone.mp4", &format!("-display_rotation 90 -i {} -c copy", lying.display())).unwrap();
        let options = EncodeOptions { quality: Quality::Small, output_dir: Some(folder.0.join("다른 곳")), ..EncodeOptions::new(Preset::Mp4Compat) };
        std::fs::create_dir(folder.0.join("다른 곳")).unwrap();
        let done = convert(&tool, &turned, &options).unwrap();
        assert_eq!((done.path.clone(), info(&tool, &done.path).size), (folder.0.join("다른 곳").join("phone.mp4"), Some((240, 320))));
    }

    #[test]
    fn pieces_begin_where_they_should() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-pieces");
        let mkv = sample(&tool, &folder, "a.mkv");
        let options = EncodeOptions { trim: cut(6.5, 9.5), ..EncodeOptions::new(Preset::Mp4Compat) };
        let exact = convert(&tool, &mkv, &options).unwrap();
        assert_eq!((exact.path.file_name().unwrap().to_str().unwrap(), exact.was_copied, exact.keyframe_note), ("a 00-00-06~00-00-09.mp4", false, false));
        lasts(&tool, &exact.path, 3.0, 0.07);
        let wanted = picture(&tool, &mkv, 6.5);
        assert!(difference(&picture(&tool, &exact.path, 0.0), &wanted) < 4.0, "{}", difference(&picture(&tool, &exact.path, 0.0), &wanted));

        // Without making pictures anew, it begins at the fourth second.
        let fast = convert(&tool, &mkv, &EncodeOptions { fast_copy: true, ..options.clone() }).unwrap();
        assert!(fast.was_copied && fast.keyframe_note);
        lasts(&tool, &fast.path, 5.5, 0.3);
        assert!(difference(&picture(&tool, &fast.path, 0.0), &picture(&tool, &mkv, 4.0)) < 1.0);

        // Without a list of places.
        for name in ["b.ts", "b.mpg"] {
            let how = if name == "b.ts" { "-c copy" } else { "-c:v mpeg2video -q:v 2 -c:a mp2" };
            let stream = make(&tool, &folder, name, &format!("-i {} {how}", mkv.display())).unwrap();
            assert!(info(&tool, &stream).needs_coarse_seek);
            let done = convert(&tool, &stream, &options).unwrap();
            lasts(&tool, &done.path, 3.0, 0.1);
            let apart = difference(&picture(&tool, &done.path, 0.0), &wanted);
            assert!(apart < 8.0, "{name}: {apart}");
        }
        // Those are never copied in pieces, but all of one can be.
        let fast = convert(&tool, &folder.0.join("b.ts"), &EncodeOptions { fast_copy: true, ..options.clone() }).unwrap();
        assert!(!fast.was_copied && !fast.keyframe_note);
        lasts(&tool, &fast.path, 3.0, 0.1);
        let whole = convert(&tool, &folder.0.join("b.ts"), &EncodeOptions::new(Preset::Mp4Compat)).unwrap();
        assert!(whole.was_copied);
        lasts(&tool, &whole.path, 12.0, 0.1);
        // Nobody finds anything there, although ffmpeg is content with it.
        let lying = ProbeInfo { duration: None, ..info(&tool, &mkv) };
        assert!(why_not(&EncodeOptions { trim: cut(50.0, 55.0), ..options.clone() }, &lying).is_none());
        assert!(convert(&tool, &mkv, &EncodeOptions { trim: cut(50.0, 55.0), ..options }).unwrap_err().to_string().contains("0:12"));
        assert!(names_in(&folder).iter().all(|name| !name.starts_with("~dz-")));
    }

    #[test]
    fn sound_comes_out_of_films_and_music() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-sound");
        let mkv = sample(&tool, &folder, "film.mkv");
        let of = |source: &Path, preset, trim| convert(&tool, source, &EncodeOptions { trim, ..EncodeOptions::new(preset) }).unwrap();
        for (preset, codec, was_copied) in [(Preset::AudioMp3, "MP3", false), (Preset::AudioM4a, "AAC", true)] {
            for (trim, seconds) in [(None, 12.0), (cut(6.5, 9.5), 3.0)] {
                let done = of(&mkv, preset, trim);
                let made = info(&tool, &done.path);
                assert_eq!((made.kind, made.audio_codec.as_deref(), done.was_copied, done.keyframe_note), (Some(MediaKind::Audio), Some(codec), was_copied, false), "{trim:?}");
                lasts(&tool, &done.path, seconds, 0.08);
            }
        }
        // Music stays as good as it is, and says how long it is now.
        for (name, how, preset, was_copied) in [
            ("a.wav", "-c:a pcm_s24le", Preset::AudioWav, false),
            ("a.flac", "-c:a flac -sample_fmt s32", Preset::AudioFlac, false),
            ("a.mp3", "-c:a libmp3lame -b:a 128k", Preset::AudioMp3, true),
        ] {
            let source = make(&tool, &folder, name, &format!("{SOUND} {how}")).unwrap();
            let done = of(&source, preset, cut(2.0, 5.0));
            assert_eq!((done.was_copied, info(&tool, &done.path).audio_bits), (was_copied, info(&tool, &source).audio_bits), "{name}");
            lasts(&tool, &done.path, 3.0, 0.1);
        }
        assert_eq!(info(&tool, &folder.0.join("a.flac")).audio_bits, Some(24));
        let wav = of(&folder.0.join("a.flac"), Preset::AudioWav, None);
        assert!(wav.path.ends_with("a (2).wav") && info(&tool, &wav.path).audio_bits == Some(24));
        // Every sample of the piece is the one that was there.
        let samples = |path: &Path, from: &str| Command::new(&tool).args(["-loglevel", "error", "-i"]).arg(path).args(["-ss", from, "-t", "2", "-f", "s32le", "pipe:1"]).output().unwrap().stdout;
        assert!(samples(&folder.0.join("a.flac"), "2") == samples(&folder.0.join("a 00-00-02~00-00-05.flac"), "0"));
    }

    /// Every sample as it comes out of the file.
    fn samples(tool: &Path, path: &Path, format: &str) -> Vec<u8> {
        Command::new(tool).args(["-loglevel", "error", "-i"]).arg(path).args(["-map", "0:a:0", "-f", format, "pipe:1"]).output().unwrap().stdout
    }

    /// Eighteen seconds with a place to begin only every ten seconds: far more than anybody goes back to look for one.
    #[test]
    fn no_pictures_are_lost_in_front_of_a_piece() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-far");
        let how = "-f lavfi -i testsrc2=s=320x240:r=25:d=18 -f lavfi -i sine=frequency=440:duration=18 -c:v libx264 -preset ultrafast -g 250 -keyint_min 250 -sc_threshold 0 -pix_fmt yuv420p -c:a aac";
        let mkv = make(&tool, &folder, "a.mkv", how).unwrap();
        let stream = make(&tool, &folder, "b.ts", &format!("-i {} -c copy", mkv.display())).unwrap();
        assert!(info(&tool, &stream).needs_coarse_seek);
        let wanted = picture(&tool, &mkv, 6.0);
        for (preset, end) in [(Preset::Mp4Compat, 9.0), (Preset::Mp4Compat, 12.0), (Preset::Mp4Small, 9.0), (Preset::Gif, 12.0), (Preset::AnimWebp, 12.0)] {
            let (options, length) = (EncodeOptions { trim: cut(6.0, end), gif_width: 160, ..EncodeOptions::new(preset) }, end - 6.0);
            let mut seen = Vec::new();
            let done = encode(&tool, &stream, &options, &Control::default(), &mut |progress| seen.push(progress)).unwrap();
            let made = Made::read(&done.path, preset).unwrap();
            let pictures = made.pictures.unwrap();
            assert!(!done.is_short && pictures.begins < 0.1 && (pictures.seconds - length).abs() < 0.1, "{preset:?} {end}: {made:?}");
            assert_eq!(made.sound.is_some(), preset.is_mp4());
            // Nobody hears that it is done before it is.
            assert_eq!(seen.iter().filter(|progress| progress.fraction == Some(1.0)).count(), 1, "{preset:?} {end}");
            if preset != Preset::AnimWebp {
                let apart = difference(&picture(&tool, &done.path, 0.0), &wanted);
                assert!(apart < 20.0, "{preset:?} {end}: {apart}");
            }
        }
        // To the end of the file, and with sound alone.
        let rest = convert(&tool, &stream, &EncodeOptions { trim: cut(9.0, None), ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
        let pictures = Made::read(&rest.path, Preset::Mp4Compat).unwrap().pictures.unwrap();
        assert!(pictures.begins < 0.1 && (pictures.seconds - 9.0).abs() < 0.2, "{pictures:?}");
        lasts(&tool, &convert(&tool, &stream, &EncodeOptions { trim: cut(6.0, 9.0), ..EncodeOptions::new(Preset::AudioMp3) }).unwrap().path, 3.0, 0.1);
        assert!(names_in(&folder).iter().all(|name| !name.starts_with("~dz-")));
    }

    /// Only the first three of eighteen seconds have sound.
    #[test]
    fn silence_does_not_become_an_empty_file() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-silent");
        let how = "-f lavfi -i testsrc2=s=160x120:r=25:d=18 -f lavfi -i sine=frequency=440:duration=3 -c:v libx264 -preset ultrafast -g 25 -pix_fmt yuv420p";
        let mp4 = make(&tool, &folder, "aac.mp4", &format!("{how} -c:a aac")).unwrap();
        let mkv = make(&tool, &folder, "mp3.mkv", &format!("{how} -c:a libmp3lame")).unwrap();
        for source in [&mp4, &mkv] {
            for preset in [Preset::AudioM4a, Preset::AudioMp3, Preset::AudioWav, Preset::AudioFlac, Preset::AudioOpus] {
                let result = convert(&tool, source, &EncodeOptions { trim: cut(5.0, 7.0), ..EncodeOptions::new(preset) });
                assert!(result.as_ref().is_err_and(|e| e.to_string().contains("변환할 내용이 없습니다")), "{} {preset:?}: {result:?}", source.display());
                assert_eq!(names_in(&folder), ["aac.mp4", "mp3.mkv"]);
            }
        }
        // Where there is some, it still comes out as it is.
        for (source, preset) in [(&mp4, Preset::AudioM4a), (&mkv, Preset::AudioMp3)] {
            let done = convert(&tool, source, &EncodeOptions { trim: cut(1.0, 2.0), ..EncodeOptions::new(preset) }).unwrap();
            assert!(done.was_copied && (Made::read(&done.path, preset).unwrap().seconds() - 1.0).abs() < 0.06);
        }
        // The pictures of such a piece are there nevertheless.
        for (fast_copy, was_copied) in [(false, false), (true, true)] {
            let done = convert(&tool, &mp4, &EncodeOptions { trim: cut(5.0, 7.0), fast_copy, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
            let made = Made::read(&done.path, Preset::Mp4Compat).unwrap();
            assert!(done.was_copied == was_copied && made.sound.is_none() && !done.is_short && (made.seconds() - 2.0).abs() < 0.1, "{fast_copy}: {done:?} {made:?}");
        }
    }

    /// Copying goes by packets of 4096 samples, and there may be more in one of them than somebody wants to hear.
    #[test]
    fn pieces_of_wav_files_are_cut_at_the_sample() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-wav");
        let how = "-f lavfi -i aevalsrc='if(between(t,0.01,0.06),0.5*sin(2*PI*440*t),0)':s=44100:d=3 -c:a pcm_s16le";
        let source = make(&tool, &folder, "a.wav", how).unwrap();
        let all = samples(&tool, &source, "s16le");
        for (start, end, from, count) in [(0.01, 0.12, 441, 4851), (1.0, 2.0, 44_100, 44_100)] {
            let done = convert(&tool, &source, &EncodeOptions { trim: cut(start, end), ..EncodeOptions::new(Preset::AudioWav) }).unwrap();
            let piece = samples(&tool, &done.path, "s16le");
            assert_eq!((done.was_copied, done.is_short, piece.len() / 2), (false, false, count), "{start}");
            assert!(piece == all[from * 2..][..count * 2], "{start}");
            // The sound is in its first 50 ms.
            let loud = |part: &[u8]| part.as_chunks::<2>().0.iter().filter(|sample| i16::from_le_bytes(**sample).unsigned_abs() > 1000).count();
            assert_eq!(loud(&piece[..1764 * 2]) > 1500, start < 1.0, "{}", loud(&piece));
        }
        // All of it stays as it is.
        let whole = convert(&tool, &source, &EncodeOptions { output_dir: Some(folder.0.clone()), ..EncodeOptions::new(Preset::AudioWav) }).unwrap();
        assert!(whole.was_copied && samples(&tool, &whole.path, "s16le") == all);

        // Whatever its samples are, they stay that.
        for (codec, bits, is_float) in [("pcm_u8", 8, false), ("pcm_s16le", 16, false), ("pcm_s24le", 24, false), ("pcm_s32le", 32, false), ("pcm_f32le", 32, true), ("pcm_f64le", 64, true)] {
            let source = make(&tool, &folder, &format!("{codec}.wav"), &format!("-f lavfi -i aevalsrc='0.7*sin(441*t)*cos(3*t)':s=48000:d=3 -c:a {codec}")).unwrap();
            let done = convert(&tool, &source, &EncodeOptions { trim: cut(1.0, 2.0), ..EncodeOptions::new(Preset::AudioWav) }).unwrap();
            let wave = Wave::read(&Held::of(File::open(&done.path).unwrap()).unwrap()).unwrap();
            assert_eq!(wave, Wave { is_float, bits, seconds: 1.0 }, "{codec}");
            assert!(samples(&tool, &done.path, "f64le") == samples(&tool, &source, "f64le")[48_000 * 8..][..48_000 * 8], "{codec}");
        }
    }

    #[test]
    fn fine_sound_stays_as_fine_as_it_is() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-fine");
        let sound = "-f lavfi -i aevalsrc='0.7*sin(2764*t)+0.0000001*sin(77*t)':s=48000:d=3";
        let wav = make(&tool, &folder, "whole.wav", &format!("{sound} -c:a pcm_s32le")).unwrap();
        let bits_of = |path: &Path| {
            let file = std::fs::read(path).unwrap();
            (u64::from_be_bytes(file[18..26].try_into().unwrap()) >> 36 & 31) + 1
        };
        let all = samples(&tool, &wav, "s32le");
        assert!(all.as_chunks::<4>().0.iter().any(|sample| sample[0] != 0));
        let flac = convert(&tool, &wav, &EncodeOptions::new(Preset::AudioFlac)).unwrap().path;
        assert!(bits_of(&flac) == 32 && info(&tool, &flac).audio_bits == Some(32) && samples(&tool, &flac, "s32le") == all);
        let piece = convert(&tool, &flac, &EncodeOptions { trim: cut(1.0, 2.0), ..EncodeOptions::new(Preset::AudioFlac) }).unwrap().path;
        assert!(bits_of(&piece) == 32 && samples(&tool, &piece, "s32le") == all[48_000 * 4..][..48_000 * 4]);

        // Fractions do not fit into it, whatever they lie in. What has lost something already is no such case.
        for name in ["float.wav", "float.mkv", "float.mov"] {
            let float = make(&tool, &folder, name, &format!("{sound} -c:a pcm_f32le")).unwrap();
            let about = info(&tool, &float);
            assert_eq!((about.is_float, about.audio_bits), (true, Some(32)), "{name}");
            let before = names_in(&folder);
            assert!(convert(&tool, &float, &EncodeOptions::new(Preset::AudioFlac)).unwrap_err().to_string().contains("부동소수점"));
            assert_eq!(names_in(&folder), before);
            let piece = convert(&tool, &float, &EncodeOptions { trim: cut(1.0, 2.0), ..EncodeOptions::new(Preset::AudioWav) }).unwrap().path;
            assert!(info(&tool, &piece).is_float, "{name}");
            // Matroska only knows whole milliseconds, so there it may begin a few samples beside the place.
            let (piece, whole, most) = (samples(&tool, &piece, "f32le"), samples(&tool, &float, "f32le"), if name == "float.mkv" { 48 } else { 0 });
            let is_like = |from: usize| whole[from * 4..].starts_with(&piece);
            assert!((piece.len() / 4).abs_diff(48_000) <= most && (48_000 - most..=48_000 + most).any(is_like), "{name}: {}", piece.len() / 4);
        }
        let packed = make(&tool, &folder, "packed.mp3", &format!("{sound} -c:a libmp3lame")).unwrap();
        assert!(bits_of(&convert(&tool, &packed, &EncodeOptions::new(Preset::AudioFlac)).unwrap().path) == 16);
    }

    #[test]
    fn sound_is_as_small_as_somebody_wants_it() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-rate");
        let noise = "-f lavfi -i anoisesrc=r=44100:d=10:a=0.5:seed=1";
        let song = make(&tool, &folder, "a.mp3", &format!("{noise} -ac 2 -c:a libmp3lame -b:a 320k")).unwrap();
        let film = make(&tool, &folder, "b.mp4", &format!("-f lavfi -i testsrc2=s=160x120:r=10:d=10 {noise} -c:v libx264 -pix_fmt yuv420p -ac 2 -c:a aac -b:a 256k")).unwrap();
        assert!(info(&tool, &film).audio_bitrate.unwrap() > 200_000);
        for (source, preset, trim) in [(&song, Preset::AudioMp3, cut(3.0, 6.0)), (&film, Preset::AudioM4a, None), (&film, Preset::AudioM4a, cut(3.0, 6.0))] {
            for (audio_bitrate, was_copied) in [(AudioBitrate::K128, false), (AudioBitrate::K320, true)] {
                let done = convert(&tool, source, &EncodeOptions { trim, audio_bitrate, ..EncodeOptions::new(preset) }).unwrap();
                let rate = info(&tool, &done.path).audio_bitrate.unwrap();
                assert!(done.was_copied == was_copied && (rate < 145_000) != was_copied && rate > 110_000, "{preset:?} {trim:?} {audio_bitrate:?}: {rate}");
            }
        }
    }

    /// What ffmpeg says about the time does not count the last picture, and counts what is left out in front of the first one.
    #[test]
    fn only_what_is_short_is_called_short() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-length");
        let slow = make(&tool, &folder, "slow.mp4", "-f lavfi -i testsrc2=s=160x120:r=1:d=18 -c:v libx264 -pix_fmt yuv420p").unwrap();
        for preset in [Preset::Mp4Compat, Preset::Gif, Preset::AnimWebp] {
            let done = convert(&tool, &slow, &EncodeOptions { trim: cut(3.0, 11.0), ..EncodeOptions::new(preset) }).unwrap();
            let seconds = Made::read(&done.path, preset).unwrap().seconds();
            assert!(!done.is_short && (seconds - 8.0).abs() < 0.05, "{preset:?}: {seconds}");
        }
        let film = sample(&tool, &folder, "a.mkv");
        let mut seen = Vec::new();
        let done = encode(&tool, &film, &EncodeOptions { trim: cut(3.0, 6.0), ..EncodeOptions::new(Preset::AudioM4a) }, &Control::default(), &mut |progress| seen.push(progress)).unwrap();
        assert!(done.was_copied && !done.is_short && seen.iter().all(|progress| progress.done < 3.5 && progress.fraction.unwrap() <= 1.0), "{seen:?}");
        assert!((seen.last().unwrap().done - 3.0).abs() < 0.1);
        // The sound ends long before the film does.
        let early = make(&tool, &folder, "early.mp4", "-f lavfi -i testsrc2=s=160x120:r=10:d=12 -f lavfi -i sine=d=4 -c:v libx264 -pix_fmt yuv420p -c:a aac").unwrap();
        for (preset, is_short) in [(Preset::AudioMp3, true), (Preset::AudioM4a, true), (Preset::Mp4Compat, false)] {
            assert_eq!(convert(&tool, &early, &EncodeOptions { trim: cut(2.0, 10.0), ..EncodeOptions::new(preset) }).unwrap().is_short, is_short, "{preset:?}");
        }
    }

    /// The length that is found in a new file is the one that ffmpeg finds there.
    #[test]
    fn new_files_are_measured() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-measure");
        for (name, how, preset) in [
            ("a.mp3", "-c:a libmp3lame -b:a 128k", Preset::AudioMp3),
            ("mono.mp3", "-c:a libmp3lame -ar 22050 -ac 1", Preset::AudioMp3),
            ("old.mp3", "-c:a libmp3lame -b:a 128k -write_xing 0 -id3v2_version 0", Preset::AudioMp3),
            ("a.m4a", "-c:a aac", Preset::AudioM4a),
            ("a.flac", "-c:a flac", Preset::AudioFlac),
            ("a.wav", "-c:a pcm_s16le", Preset::AudioWav),
            ("a.opus", "-c:a libopus", Preset::AudioOpus),
            // All of it lies on a few long pages.
            ("low.opus", "-c:a libopus -b:a 6k -page_duration 5000000", Preset::AudioOpus),
        ] {
            let path = make(&tool, &folder, name, &format!("{SOUND} {how}")).unwrap();
            let made = Made::read(&path, preset).unwrap();
            assert!(made.has_what_it_needs(preset) && (made.seconds() - 12.0).abs() < 0.1, "{name}: {made:?}");
        }
        for (name, preset) in [("a.gif", Preset::Gif), ("a.webp", Preset::AnimWebp), ("one.gif", Preset::Gif), ("one.webp", Preset::AnimWebp)] {
            let is_one = name.starts_with("one");
            let path = make(&tool, &folder, name, &format!("-f lavfi -i testsrc2=s=64x48:r=10:d=2 {}-loop 0", if is_one { "-frames:v 1 " } else { "" })).unwrap();
            let made = Made::read(&path, preset).unwrap();
            assert!(made.has_what_it_needs(preset) && (is_one || (made.seconds() - 2.0).abs() < 0.01), "{name}: {made:?}");
        }
        // Damaged ones, and those that are something else.
        for preset in [Preset::Mp4Compat, Preset::AudioMp3, Preset::AudioM4a, Preset::AudioFlac, Preset::AudioWav, Preset::AudioOpus, Preset::Gif, Preset::AnimWebp] {
            for (name, data) in [("empty", &b""[..]), ("short", b"GIF89a"), ("other", &[7; 5000])] {
                assert_eq!(Made::read(&folder.write(name, data), preset), None, "{preset:?} {name}");
            }
        }
    }

    #[test]
    fn small_gifs_are_small() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-gifs");
        let film = make(&tool, &folder, "a.mp4", "-f lavfi -i mandelbrot=s=320x240:r=15 -t 2 -c:v libx264 -pix_fmt yuv420p").unwrap();
        let [best, sizes @ ..] = [Quality::Best, Quality::High, Quality::Normal, Quality::Small].map(|quality| {
            let done = convert(&tool, &film, &EncodeOptions { quality, ..EncodeOptions::new(Preset::Gif) }).unwrap();
            assert!((Made::read(&done.path, Preset::Gif).unwrap().seconds() - 2.0).abs() < 0.1);
            done.bytes
        });
        assert!(sizes[2] < sizes[1] && sizes[1] < sizes[0] && sizes[2] * 10 < sizes[0] * 9 && sizes[0] < best, "{best} {sizes:?}");
    }

    /// How many tracks with sound there are.
    fn sounds(tool: &Path, path: &Path) -> usize {
        let output = Command::new(tool).args(["-hide_banner", "-i"]).arg(path).output().unwrap();
        String::from_utf8_lossy(&output.stderr).lines().filter(|line| line.contains(": Audio: ")).count()
    }

    #[test]
    fn experts_get_hevc_that_plays_on_apple_devices() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-hevc");
        let film = make(&tool, &folder, "a.mp4", &format!("{PICTURES} {SOUND} -t 2 -c:v libx264 -pix_fmt yuv420p -c:a aac")).unwrap();
        if make(&tool, &folder, "try.mp4", "-f lavfi -i testsrc2=s=64x64:r=5:d=1 -c:v libx265").is_none() {
            return;
        }
        let mut sizes = Vec::new();
        for (preset, quality) in [(Preset::Mp4Compat, Quality::Best), (Preset::Mp4Compat, Quality::Normal), (Preset::Mp4Small, Quality::Small)] {
            let done = convert(&tool, &film, &EncodeOptions { codec: VideoCodec::Hevc, quality, ..EncodeOptions::new(preset) }).unwrap();
            let made = info(&tool, &done.path);
            assert_eq!((done.was_copied, made.video_codec.as_deref(), made.bits, made.chroma, made.size), (false, Some("HEVC"), Some(8), "4:2:0", Some((322, 242))), "{preset:?}");
            let file = std::fs::read(&done.path).unwrap();
            assert!(file.windows(4).any(|w| w == b"hvc1") && !file.windows(4).any(|w| w == b"hev1"));
            assert!(difference(&picture(&tool, &done.path, 1.0), &picture(&tool, &film, 1.0)) < 6.0);
            lasts(&tool, &done.path, 2.0, 0.1);
            sizes.push(done.bytes);
        }
        assert!(sizes.windows(2).all(|pair| pair[0] > pair[1]), "{sizes:?}");
        // A piece as well, although it was to be fast.
        let options = EncodeOptions { codec: VideoCodec::Hevc, trim: cut(0.5, 1.5), fast_copy: true, ..EncodeOptions::new(Preset::Mp4Compat) };
        let piece = convert(&tool, &film, &options).unwrap();
        assert!(!piece.was_copied && !piece.keyframe_note);
        lasts(&tool, &piece.path, 1.0, 0.1);
    }

    #[test]
    fn films_have_no_more_pictures_than_somebody_wants() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-fps");
        let film = |rate: u32| make(&tool, &folder, &format!("{rate}.mp4"), &format!("-f lavfi -i testsrc2=s=1280x720:r={rate}:d=2 -c:v libx264 -preset ultrafast -pix_fmt yuv420p")).unwrap();
        let (fast, slow) = (film(60), film(10));
        for (source, max_fps, expected, was_copied) in [(&fast, MaxFps::F60, 60.0, true), (&fast, MaxFps::F30, 30.0, false), (&fast, MaxFps::F24, 24.0, false), (&slow, MaxFps::F30, 10.0, true)] {
            let done = convert(&tool, source, &EncodeOptions { max_fps, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
            let rate = info(&tool, &done.path).rate.unwrap();
            assert!(done.was_copied == was_copied && (rate - expected).abs() < 0.1, "{max_fps:?}: {rate}");
            lasts(&tool, &done.path, 2.0, 0.11);
        }
        // The same when it has to be made anew, and with fewer lines.
        let done = convert(&tool, &slow, &EncodeOptions { max_fps: MaxFps::F30, max_height: MaxHeight::P480, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
        let made = info(&tool, &done.path);
        assert!(!done.was_copied && made.size == Some((854, 480)) && (made.rate.unwrap() - 10.0).abs() < 0.1, "{made:?}");

        // Also if only ffmpeg knows how many there are.
        for (source, expected) in [(&fast, 30.0), (&slow, 10.0)] {
            let options = EncodeOptions { max_fps: MaxFps::F30, ..EncodeOptions::new(Preset::Mp4Compat) };
            let (held, about) = (Original::open(source).unwrap(), ProbeInfo { rate: None, ..info(&tool, source) });
            let plan = Plan::new(&options, &about).unwrap();
            assert!(!plan.may_copy());
            let work = Work { tool: &tool, original: &held, server: held.serve().unwrap(), plan: &plan, partial: Partial::new(&folder.0).unwrap(), control: &Control::default(), dropped_sound: AtomicBool::new(false) };
            work.make(Way::default(), &mut |_| {}).unwrap();
            let rate = info(&tool, &work.partial.path).rate.unwrap();
            assert!((rate - expected).abs() < 0.1, "{rate}");
        }
    }

    /// A film whose pictures say in black and white which one they are, counted from zero before `rest` leaves out any of them. It has sound.
    pub fn numbered(tool: &Path, folder: &Folder, name: &str, rate: &str, seconds: u32, rest: &str) -> Option<PathBuf> {
        let pictures = format!("color=black:s=160x64:r={rate}:d={seconds},format=gray,geq=lum='if(mod(floor(N/pow(2,floor(X/16))),2),235,16)'");
        make(tool, folder, name, &format!("-f lavfi -i {pictures} -f lavfi -i sine=d={seconds} -pix_fmt yuv420p -c:a aac {rest}"))
    }

    /// Which pictures of such a film there are in another one that was made out of it.
    pub fn numbers(tool: &Path, path: &Path) -> Vec<u32> {
        let how = ["-map", "0:v:0", "-fps_mode", "passthrough", "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"];
        let pixels = Command::new(tool).args(["-loglevel", "error", "-i"]).arg(path).args(how).output().unwrap().stdout;
        pixels.chunks(160 * 64).map(|picture| (0..10).filter(|bit| picture[32 * 160 + bit * 16 + 8] > 128).map(|bit| 1 << bit).sum()).collect()
    }

    /// When they are shown, in seconds.
    fn times(tool: &Path, path: &Path) -> Vec<f64> {
        let how = ["-map", "0:v:0", "-fps_mode", "passthrough", "-enc_time_base", "1/90000", "-f", "framecrc", "pipe:1"];
        let said = Command::new(tool).args(["-loglevel", "error", "-i"]).arg(path).args(how).output().unwrap().stdout;
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains("#tb 0: 1/90000"), "{said}");
        said.lines().filter(|line| !line.starts_with('#')).map(|line| line.split(',').nth(2).unwrap().trim().parse::<f64>().unwrap() / 90_000.0).collect()
    }

    /// Sixty pictures in the first second and ten in each of the four after it, which are twenty on average.
    const UNSTEADY: &str = "-vf select='lt(n,60)+not(mod(n,6))' -fps_mode vfr -c:v libx264 -bf 0";

    #[test]
    fn a_fast_part_of_a_film_has_no_more_pictures_than_somebody_wants() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-unsteady");
        // The filter comes behind the one that draws the numbers.
        let source = format!("color=black:s=160x64:r=60:d=5,format=gray,geq=lum='if(mod(floor(N/pow(2,floor(X/16))),2),235,16)',{}", UNSTEADY.trim_start_matches("-vf "));
        let mp4 = make(&tool, &folder, "a.mp4", &format!("-f lavfi -i {}", source.replacen(" -fps_mode", " -pix_fmt yuv420p -fps_mode", 1))).unwrap();
        let mkv = make(&tool, &folder, "b.mkv", &format!("-i {} -c copy", mp4.display())).unwrap();
        let all: Vec<u32> = (0..60).chain((60..300).step_by(6)).collect();
        assert_eq!(numbers(&tool, &mp4), all);
        assert!(info(&tool, &mp4).rate.is_some_and(|rate| rate < 24.0) && [&mp4, &mkv].iter().all(|film| !info(&tool, film).is_steady));

        let has_hevc = make(&tool, &folder, "try.mp4", "-f lavfi -i testsrc2=s=64x64:r=5:d=1 -c:v libx265").is_some();
        for source in [&mp4, &mkv] {
            for codec in [VideoCodec::H264, VideoCodec::Hevc].into_iter().filter(|codec| has_hevc || *codec == VideoCodec::H264) {
                for trim in [cut(0.0, 1.0), None] {
                    let done = convert(&tool, source, &EncodeOptions { codec, trim, max_fps: MaxFps::F24, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
                    let (made, times) = (numbers(&tool, &done.path), times(&tool, &done.path));
                    let what = format!("{} {codec:?} {trim:?}: {made:?} {times:?}", source.display());
                    // As many as there may be, from the first one to the end of that second.
                    let fast = made.iter().filter(|number| **number < 60).count();
                    assert!(!done.was_copied && fast == 24 && made[0] == 0 && made[23] >= 57, "{what}");
                    // The slow part keeps every picture, and none is there twice.
                    let slow: Vec<u32> = if trim.is_some() { Vec::new() } else { (60..300).step_by(6).collect() };
                    assert_eq!(made[24..], slow, "{what}");
                    // Each is shown when it was shown before.
                    assert!(times.len() == made.len() && times.iter().zip(&made).all(|(time, number)| (time - *number as f64 / 60.0).abs() < 0.0015), "{what}");
                }
            }
        }
        // Whoever does not want fewer of them gets all of them as they are.
        let done = convert(&tool, &mp4, &EncodeOptions::new(Preset::Mp4Compat)).unwrap();
        assert!(done.was_copied && numbers(&tool, &done.path) == all);
    }

    #[test]
    fn only_steady_films_are_called_steady() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-steady");
        let film = |name: &str, how: &str| make(&tool, &folder, name, &format!("-f lavfi -i testsrc2=s=160x120:d=3:r={how} -pix_fmt yuv420p")).unwrap();
        for (name, how, is_steady) in [
            // Steady films that say how long each picture is there are the only ones that can be made in pieces.
            ("slow.mp4", "10 -c:v libx264", true),
            ("ntsc.mov", "30000/1001 -c:v libx264 -bf 3", true),
            // 33 and 34 milliseconds in turn.
            ("rounded.mp4", "30 -c:v libx264 -video_track_timescale 1000", true),
            ("old.avi", "25 -c:v mpeg4", true),
            ("pieces.mp4", "30 -c:v libx264 -movflags +frag_keyframe+empty_moov", false),
            ("a.mkv", "30 -c:v libx264", false),
        ] {
            let about = info(&tool, &film(name, how));
            assert_eq!((about.is_steady, about.has_no_holds), (is_steady, is_steady && name != "old.avi"), "{name}");
        }
        for (name, max_fps, was_copied) in [("slow.mp4", MaxFps::F24, true), ("rounded.mp4", MaxFps::F30, true), ("rounded.mp4", MaxFps::F24, false), ("a.mkv", MaxFps::Original, true)] {
            let done = convert(&tool, &folder.0.join(name), &EncodeOptions { max_fps, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
            assert_eq!(done.was_copied, was_copied, "{name} {max_fps:?}");
        }
        // Nobody can be sure about these, so they are made anew, but they do not lose anything although their times are rounded.
        for (name, rate, max_fps, count) in [("film.mkv", "24000/1001", MaxFps::F24, 72), ("fast.mkv", "60", MaxFps::F60, 180)] {
            let source = numbered(&tool, &folder, name, rate, 3, "-c:v libx264").unwrap();
            let done = convert(&tool, &source, &EncodeOptions { max_fps, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
            assert_eq!((done.was_copied, numbers(&tool, &done.path)), (false, (0..count).collect()), "{name}");
        }
    }

    #[test]
    fn films_can_do_without_their_sound() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-mute");
        let mkv = sample(&tool, &folder, "a.mkv");
        // Its sound could not be copied, but nobody wants that.
        let other = make(&tool, &folder, "b.mkv", &format!("-i {} -c:v copy -c:a ac3", mkv.display())).unwrap();
        assert_eq!([sounds(&tool, &mkv), sounds(&tool, &other)], [1, 1]);
        let mute = |preset| EncodeOptions { mute: true, ..EncodeOptions::new(preset) };
        for source in [&mkv, &other] {
            for (options, was_copied, seconds) in [
                (mute(Preset::Mp4Compat), true, 12.0),
                (EncodeOptions { trim: cut(6.5, 9.5), fast_copy: true, ..mute(Preset::Mp4Compat) }, true, 5.5),
                (EncodeOptions { trim: cut(6.5, 9.5), ..mute(Preset::Mp4Compat) }, false, 3.0),
                (EncodeOptions { trim: cut(6.5, 9.5), ..mute(Preset::Mp4Small) }, false, 3.0),
            ] {
                let done = convert(&tool, source, &options).unwrap();
                assert_eq!((done.was_copied, sounds(&tool, &done.path), info(&tool, &done.path).audio_codec, done.is_short), (was_copied, 0, None, false), "{options:?}");
                lasts(&tool, &done.path, seconds, 0.3);
            }
        }
        // Less sound, but the same pictures.
        let loud = make(&tool, &folder, "c.mp4", "-f lavfi -i testsrc2=s=160x120:r=10:d=5 -f lavfi -i anoisesrc=r=44100:d=5:a=0.5:seed=1 -c:v libx264 -pix_fmt yuv420p -ac 2 -c:a aac -b:a 256k").unwrap();
        let done = convert(&tool, &loud, &EncodeOptions { audio_bitrate: AudioBitrate::K128, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
        let made = info(&tool, &done.path);
        assert!(!done.was_copied && made.audio_bitrate.unwrap() < 145_000 && difference(&picture(&tool, &loud, 2.0), &picture(&tool, &done.path, 2.0)) == 0.0, "{made:?}");
    }

    /// How often it is shown stands in the file itself: nothing at all in a GIF that is shown once, and a 1 in a WebP file.
    #[test]
    fn moving_pictures_can_stand_still_at_the_end() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-loop");
        let film = make(&tool, &folder, "a.mp4", "-f lavfi -i testsrc2=s=1920x1080:r=60:d=1 -c:v libx264 -preset ultrafast -pix_fmt yuv420p").unwrap();
        let times = |path: &Path| {
            let file = std::fs::read(path).unwrap();
            let behind = |name: &[u8], skip: usize| file.windows(name.len()).position(|w| w == name).map(|at| u16::from_le_bytes([file[at + skip], file[at + skip + 1]]));
            if file.starts_with(b"GIF8") { behind(b"NETSCAPE2.0", 13) } else { behind(b"ANIM", 12) }
        };
        for (preset, loop_once, expected) in [(Preset::Gif, false, Some(0)), (Preset::Gif, true, None), (Preset::AnimWebp, false, Some(0)), (Preset::AnimWebp, true, Some(1))] {
            for (gif_fps, gif_width, height) in [(24, 360, 202), (30, 1080, 606)] {
                let done = convert(&tool, &film, &EncodeOptions { loop_once, gif_fps, gif_width, ..EncodeOptions::new(preset) }).unwrap();
                assert_eq!(times(&done.path), expected, "{preset:?} {loop_once}");
                let file = std::fs::read(&done.path).unwrap();
                let (pictures, size) = if preset == Preset::Gif {
                    let made = info(&tool, &done.path);
                    ((made.rate.unwrap() * made.duration.unwrap()).round() as usize, made.size.unwrap())
                } else {
                    // The size stands in its first part, less one.
                    let number = |at: usize| u32::from_le_bytes([file[at], file[at + 1], file[at + 2], 0]) + 1;
                    (file.windows(4).filter(|w| *w == b"ANMF").count(), (number(24), number(27)))
                };
                assert_eq!((pictures, size), (gif_fps as usize, (gif_width, height)), "{preset:?}");
                assert!((Made::read(&done.path, preset).unwrap().seconds() - 1.0).abs() < 0.05);
            }
        }
        let sizes = [Quality::Best, Quality::High, Quality::Normal, Quality::Small].map(|quality| convert(&tool, &film, &EncodeOptions { quality, ..EncodeOptions::new(Preset::AnimWebp) }).unwrap().bytes);
        assert!(sizes.windows(2).all(|pair| pair[0] > pair[1]), "{sizes:?}");
    }

    #[test]
    fn sound_has_the_channels_and_samples_that_somebody_wants() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-samples");
        let noise = "-f lavfi -i anoisesrc=r=44100:d=5:a=0.5:seed=1 -ac 2";
        for (name, how, preset) in [
            ("a.mp3", "-c:a libmp3lame -b:a 128k", Preset::AudioMp3),
            ("a.m4a", "-c:a aac -b:a 128k", Preset::AudioM4a),
            ("a.flac", "-c:a flac -sample_fmt s16", Preset::AudioFlac),
            ("a.wav", "-c:a pcm_s16le", Preset::AudioWav),
        ] {
            let source = make(&tool, &folder, name, &format!("{noise} {how}")).unwrap();
            for (channels, sample_rate, expected) in [
                (AudioChannels::Original, SampleRate::Original, (2, 44_100)),
                (AudioChannels::Original, SampleRate::K44, (2, 44_100)),
                (AudioChannels::Mono, SampleRate::Original, (1, 44_100)),
                (AudioChannels::Original, SampleRate::K48, (2, 48_000)),
                (AudioChannels::Mono, SampleRate::K48, (1, 48_000)),
            ] {
                let done = convert(&tool, &source, &EncodeOptions { channels, sample_rate, ..EncodeOptions::new(preset) }).unwrap();
                let made = info(&tool, &done.path);
                assert_eq!((made.channels, made.samples), (Some(expected.0), Some(expected.1)), "{name} {channels:?} {sample_rate:?}");
                assert_eq!(done.was_copied, expected == (2, 44_100) && preset != Preset::AudioFlac, "{name} {channels:?} {sample_rate:?}");
                assert_eq!(made.audio_bits, info(&tool, &source).audio_bits, "{name}");
                lasts(&tool, &done.path, 5.0, 0.1);
            }
        }
        // What is like that already stays as it is.
        let one = make(&tool, &folder, "one.mp3", &format!("{noise} -ac 1 -ar 48000 -c:a libmp3lame -b:a 96k")).unwrap();
        assert!(convert(&tool, &one, &EncodeOptions { channels: AudioChannels::Mono, sample_rate: SampleRate::K48, ..EncodeOptions::new(Preset::AudioMp3) }).unwrap().was_copied);

        for preset in [Preset::AudioMp3, Preset::AudioM4a] {
            for (audio_bitrate, kilobits) in [(AudioBitrate::K96, 96), (AudioBitrate::K256, 256)] {
                let done = convert(&tool, &folder.0.join("a.wav"), &EncodeOptions { audio_bitrate, ..EncodeOptions::new(preset) }).unwrap();
                let rate = info(&tool, &done.path).audio_bitrate.unwrap() / 1000;
                assert!(rate.abs_diff(kilobits) < kilobits / 8, "{preset:?} {audio_bitrate:?}: {rate}");
            }
        }
    }

    /// Nobody has to wait for an ffmpeg that does not answer.
    #[test]
    fn looking_into_a_file_can_be_stopped() {
        let folder = Folder::new("encode-ask");
        let slow = folder.write("slow.cmd", "@ping -n 8 127.0.0.1 >nul\r\n");
        // Only ffmpeg knows what is in a WAV file.
        let source = folder.write("a.wav", [&b"RIFF\0\0\0\0WAVE"[..], &[0; 100]].concat());
        let stopped = |ask: &dyn Fn(&Control)| {
            let control = Control::default();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(30));
                    control.cancel();
                });
                let began = Instant::now();
                ask(&control);
                assert!((Duration::from_millis(20)..Duration::from_millis(1500)).contains(&began.elapsed()), "{:?}", began.elapsed());
            });
        };
        stopped(&|control| assert_eq!(Original::open(&source).unwrap().look_with(&|| Some(slow.clone()), control).kind, None));
        stopped(&|control| assert_eq!(encode(&slow, &source, &EncodeOptions::new(Preset::AudioMp3), control, &mut |_| panic!()), Err(Error::Cancelled)));
        assert_eq!(names_in(&folder), ["a.wav", "slow.cmd"]);
        // Nobody holds on to the file any more.
        std::fs::remove_file(&source).unwrap();
        assert_eq!(probe_media_with(&source, &Control::default()), ProbeInfo::default());
    }

    #[test]
    fn films_and_gifs_become_moving_pictures() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-moving");
        let mkv = sample(&tool, &folder, "a.mkv");
        let options = |preset| EncodeOptions { trim: cut(6.0, 8.0), gif_width: 160, ..EncodeOptions::new(preset) };
        let gif = convert(&tool, &mkv, &options(Preset::Gif)).unwrap().path;
        let made = info(&tool, &gif);
        assert!(made.is_animated_gif && made.kind == Some(MediaKind::AnimatedGif) && made.size == Some((160, 120)) && (made.duration.unwrap() - 2.0).abs() < 0.1, "{made:?}");
        assert!((made.rate.unwrap() - 15.0).abs() < 0.6);
        assert!(difference(&picture(&tool, &gif, 0.0), &picture(&tool, &mkv, 6.0)) < 20.0);
        let webp = std::fs::read(convert(&tool, &mkv, &options(Preset::AnimWebp)).unwrap().path).unwrap();
        assert_eq!((&webp[..4], &webp[8..12], webp.windows(4).filter(|w| *w == b"ANMF").count()), (&b"RIFF"[..], &b"WEBP"[..], 30));
        // Out of a file where one has to look for the place, and out of one with pixels that are not square.
        let stream = make(&tool, &folder, "b.ts", &format!("-i {} -c copy", mkv.display())).unwrap();
        let other = convert(&tool, &stream, &options(Preset::Gif)).unwrap().path;
        lasts(&tool, &other, 2.0, 0.1);
        let apart = difference(&picture(&tool, &other, 0.0), &picture(&tool, &gif, 0.0));
        assert!(apart < 8.0, "{apart}");
        let wide = make(&tool, &folder, "wide.mkv", "-f lavfi -i testsrc2=s=720x480:r=5:d=1,setsar=32/27 -c:v ffv1").unwrap();
        assert_eq!(info(&tool, &convert(&tool, &wide, &EncodeOptions::new(Preset::Gif)).unwrap().path).size, Some((480, 270)));

        // And the other way around. Odd sizes are no trouble.
        let odd = make(&tool, &folder, "odd.gif", "-f lavfi -i testsrc2=s=101x75:r=10:d=2").unwrap();
        for preset in [Preset::Mp4Compat, Preset::Mp4Small] {
            let film = info(&tool, &convert(&tool, &odd, &EncodeOptions::new(preset)).unwrap().path);
            assert!(film.can_remux_mp4 && film.audio_codec.is_none() && film.size == Some((100, 74)) && (film.duration.unwrap() - 2.0).abs() < 0.11, "{film:?}");
        }
        let webp = std::fs::read(convert(&tool, &odd, &EncodeOptions::new(Preset::AnimWebp)).unwrap().path).unwrap();
        assert_eq!(webp.windows(4).filter(|w| *w == b"ANMF").count(), 20);
        let piece = convert(&tool, &odd, &EncodeOptions { trim: cut(0.5, 1.5), ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
        lasts(&tool, &piece.path, 1.0, 0.11);
        assert!(names_in(&folder).iter().all(|name| !name.starts_with("~dz-")));
    }

    #[test]
    fn too_long_ones_are_not_even_begun() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-long");
        let long = make(&tool, &folder, "long.mkv", "-f lavfi -i color=s=64x48:r=1:d=70 -c:v libx264").unwrap();
        for preset in [Preset::Gif, Preset::AnimWebp] {
            assert!(convert(&tool, &long, &EncodeOptions::new(preset)).unwrap_err().to_string().contains("60초"));
        }
        assert_eq!(names_in(&folder), ["long.mkv"]);
        // A picture that does not move, and what is no film at all.
        let still = make(&tool, &folder, "still.gif", "-f lavfi -i color=s=64x48 -frames:v 1").unwrap();
        for source in [still, folder.write("list.mp4", "#EXTM3U\n#EXTINF:10,\nfile:///C:/Windows/win.ini\n#EXT-X-ENDLIST\n")] {
            assert!(convert(&tool, &source, &EncodeOptions::new(Preset::Mp4Compat)).unwrap_err().to_string().contains("변환할 수 있는"));
        }
        assert!(convert(&tool, &folder.0.join("gone.mp4"), &EncodeOptions::new(Preset::Mp4Compat)).is_err());
        assert_eq!(names_in(&folder), ["list.mp4", "long.mkv", "still.gif"]);
    }

    #[test]
    fn bright_films_look_as_usual() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-hdr");
        for (name, transfer, number) in [("pq.mkv", "smpte2084", 16), ("hlg.mkv", "arib-std-b67", 18)] {
            let how = format!("-f lavfi -i testsrc2=s=160x120:r=10:d=1 -c:v libx265 -x265-params log-level=none:colorprim=9:transfer={number}:colormatrix=9 -pix_fmt yuv420p10le -color_primaries bt2020 -color_trc {transfer} -colorspace bt2020nc");
            let Some(film) = make(&tool, &folder, name, &how) else { return };
            assert!(info(&tool, &film).is_hdr, "{name}");
            for preset in [Preset::Mp4Compat, Preset::Gif] {
                let made = info(&tool, &convert(&tool, &film, &EncodeOptions::new(preset)).unwrap().path);
                assert!(!made.is_hdr && made.size == Some((160, 120)), "{name}: {made:?}");
            }
        }
    }

    #[test]
    fn sound_becomes_opus() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-opus");
        if !probe_encoders(&tool).opus {
            return;
        }
        let film = sample(&tool, &folder, "film.mkv");
        let song = make(&tool, &folder, "song.flac", "-f lavfi -i anoisesrc=r=44100:d=5:a=0.5:seed=1 -ac 2 -c:a flac").unwrap();
        let options = |change: &dyn Fn(&mut EncodeOptions)| {
            let mut options = EncodeOptions::new(Preset::AudioOpus);
            change(&mut options);
            options
        };
        for (source, trim, seconds) in [(&film, None, 12.0), (&film, cut(6.5, 9.5), 3.0), (&song, None, 5.0), (&song, cut(1.0, 2.5), 1.5)] {
            // It does not know 44100, and whoever chooses that still gets a file.
            for sample_rate in [SampleRate::Original, SampleRate::K44, SampleRate::K48] {
                let done = convert(&tool, source, &options(&|options| (options.trim, options.sample_rate) = (trim, sample_rate))).unwrap();
                let made = info(&tool, &done.path);
                assert_eq!((made.kind, made.audio_codec.as_deref(), made.samples, done.was_copied, done.is_short), (Some(MediaKind::Audio), Some("Opus"), Some(48_000), false, false));
                assert!(done.path.extension().unwrap() == "opus" && (Made::read(&done.path, Preset::AudioOpus).unwrap().seconds() - seconds).abs() < 0.03, "{trim:?}");
                lasts(&tool, &done.path, seconds, 0.05);
            }
        }
        // As much as somebody wants, and as much as a single channel can have.
        let loud = convert(&tool, &song, &options(&|options| options.audio_bitrate = AudioBitrate::K320)).unwrap();
        let one = convert(&tool, &song, &options(&|options| (options.audio_bitrate, options.channels) = (AudioBitrate::K320, AudioChannels::Mono))).unwrap();
        let (loud_info, one_info) = (info(&tool, &loud.path), info(&tool, &one.path));
        assert!(one_info.channels == Some(1) && loud_info.channels == Some(2) && loud_info.audio_bitrate.unwrap() > 250_000 && one_info.audio_bitrate.unwrap() < 290_000, "{loud_info:?} {one_info:?}");

        // What is Opus already stays as it is, unless it is too large or only a piece of it is wanted. That of a film as well.
        let small = convert(&tool, &song, &options(&|options| options.audio_bitrate = AudioBitrate::K96)).unwrap().path;
        // The names below must not have a space.
        std::fs::rename(small, folder.0.join("small.opus")).unwrap();
        let small = folder.0.join("small.opus");
        let web = make(&tool, &folder, "web.mkv", &format!("-i {} -i {} -map 0:v -map 1:a -c copy -t 4", film.display(), small.display())).unwrap();
        for (source, trim, was_copied) in [(&small, None, true), (&small, cut(1.0, 3.0), false), (&web, None, true), (&loud.path, None, false)] {
            let done = convert(&tool, source, &options(&|options| options.trim = trim)).unwrap();
            assert_eq!(done.was_copied, was_copied, "{} {trim:?}", source.display());
            assert!(!done.is_short && Made::read(&done.path, Preset::AudioOpus).is_some());
        }
        assert!(samples(&tool, &small, "s16le") == samples(&tool, &convert(&tool, &small, &options(&|_| {})).unwrap().path, "s16le"));
    }

    /// Every way through the film begins at nothing.
    fn rounds(seen: &[EncodeProgress]) -> usize {
        seen.iter().filter(|progress| progress.fraction == Some(0.0) && progress.speed.is_none()).count()
    }

    /// The encoder of the processor writes its name into the pictures.
    fn is_by_processor(path: &Path) -> bool {
        std::fs::read(path).unwrap().windows(11).any(|w| w == b"x264 - core")
    }

    #[test]
    fn the_processor_helps_when_the_graphics_card_cannot() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-fallback");
        let film = make(&tool, &folder, "a.mkv", "-f lavfi -i testsrc2=s=320x240:r=10:d=4 -f lavfi -i sine=d=4 -c:v ffv1 -c:a flac").unwrap();
        let options = EncodeOptions { hw_encode: true, ..EncodeOptions::new(Preset::Mp4Compat) };
        // There is none with such a name, one does not understand what it is told, and one makes something that is no H.264 at all.
        for broken in ["broken_nvenc", "libx264_nvenc", "h264_vaapi"] {
            let mut seen = Vec::new();
            let done = encode_with(&tool, &film, &options, &|| Some(broken), &Control::default(), &mut |progress| seen.push(progress)).unwrap();
            assert!(is_by_processor(&done.path) && done.note.is_none() && !done.is_short && !done.was_copied, "{broken}: {done:?}");
            assert!(seen.iter().filter(|progress| progress.fraction == Some(1.0)).count() == 1 && seen.last().unwrap().fraction == Some(1.0));
            lasts(&tool, &done.path, 4.0, 0.1);
        }
        let hevc = EncodeOptions { codec: VideoCodec::Hevc, ..options.clone() };
        if probe_encoders(&tool).hevc {
            let done = encode_with(&tool, &film, &hevc, &|| Some("broken_amf"), &Control::default(), &mut |_| {}).unwrap();
            assert_eq!(info(&tool, &done.path).video_codec.as_deref(), Some("HEVC"));
        }
        assert!(names_in(&folder).iter().all(|name| !name.starts_with("~dz-")));

        // This one stands for a card that does what it should, and it only has to do it once.
        let count = |source: &Path| {
            let mut seen = Vec::new();
            encode_with(&tool, source, &options, &|| Some("libx264"), &Control::default(), &mut |progress| seen.push(progress)).unwrap();
            rounds(&seen)
        };
        assert_eq!(count(&film), 1);
        // The film says that it is longer than its pictures are, and that looks as if the card had lost some.
        let early = make(&tool, &folder, "early.mkv", "-f lavfi -i testsrc2=s=320x240:r=10:d=2 -f lavfi -i sine=d=8 -c:v ffv1 -c:a flac").unwrap();
        assert_eq!(count(&early), 2);

        // Nobody asks for the card where it has nothing to do.
        let small = make(&tool, &folder, "small.mkv", "-f lavfi -i testsrc2=s=120x90:r=10:d=1 -c:v ffv1").unwrap();
        let plain = sample(&tool, &folder, "plain.mkv");
        for (source, options) in [
            (&small, options.clone()),
            (&plain, options.clone()),
            (&film, EncodeOptions { hw_encode: false, ..options.clone() }),
            (&film, EncodeOptions { target_mb: Some(10), ..options.clone() }),
            (&film, EncodeOptions { hw_encode: true, ..EncodeOptions::new(Preset::AudioMp3) }),
        ] {
            encode_with(&tool, source, &options, &|| panic!(), &Control::default(), &mut |_| {}).unwrap();
        }
        // Whoever stops it does not get it from the processor instead.
        let control = Control::default();
        let mut begun = 0;
        let stopped = encode_with(&tool, &film, &options, &|| Some("libx264"), &control, &mut |progress| {
            begun += (progress.fraction == Some(0.0) && progress.speed.is_none()) as usize;
            control.cancel();
        });
        assert_eq!((stopped, begun), (Err(Error::Cancelled), 1));
    }

    /// Twelve seconds like those of DobongCam, with a place to begin every two seconds and two chapters.
    fn recording(tool: &Path, folder: &Folder, name: &str, pictures: &str) -> Option<PathBuf> {
        let chapters = folder.write("chapters.txt", ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=5000\ntitle=One\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=5000\nEND=12000\ntitle=Two\n");
        let sounds = [440, 880, 220].map(|hertz| format!("-f lavfi -i sine=frequency={hertz}:duration=12")).join(" ");
        let names = ["Mix", "System", "Microphone"].iter().enumerate().map(|(at, name)| format!("-metadata:s:a:{at} title={name} -metadata:s:a:{at} handler_name={name}")).collect::<Vec<_>>().join(" ");
        let maps = "-map 0:v -map 1:a -map 2:a -map 3:a -map_chapters 4 -disposition:a 0 -disposition:a:0 default -ac:a:0 2 -ac:a:1 2 -ac:a:2 1";
        make(tool, folder, name, &format!("{PICTURES} {sounds} -i {} {maps} {names} {pictures} -pix_fmt yuv420p -c:a aac -ar 48000", chapters.display()))
    }

    /// The names, the channels and whether it is the usual one, of every track with sound.
    fn tracks_of(path: &Path) -> (Vec<(String, u32, bool)>, usize) {
        let movie = Movie::read(&Held::of(File::open(path).unwrap()).unwrap(), u64::MAX).unwrap();
        (movie.of(Kind::Sound).map(|track| (track.title.clone(), track.channels.unwrap(), track.is_default)).collect(), movie.chapters)
    }

    /// What ffmpeg itself says about the names, which stand in another place as well.
    fn handlers(tool: &Path, path: &Path) -> Vec<String> {
        let said = Command::new(tool).args(["-hide_banner", "-i"]).arg(path).output().unwrap().stderr;
        let said = String::from_utf8_lossy(&said).into_owned();
        let names = said.lines().filter_map(|line| line.split_once("handler_name")?.1.split_once(": ")).map(|(_, name)| name.trim().to_string());
        names.filter(|name| ["Mix", "System", "Microphone"].contains(&name.as_str())).collect()
    }

    #[test]
    fn recordings_keep_their_tracks_and_what_they_are_called() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-tracks");
        let film = recording(&tool, &folder, "a.mp4", "-c:v libx264 -preset ultrafast -g 60 -sc_threshold 0").unwrap();
        let wanted = [("Mix", 2, true), ("System", 2, false), ("Microphone", 1, false)].map(|(name, channels, is_default)| (name.to_string(), channels, is_default)).to_vec();
        assert_eq!(tracks_of(&film), (wanted.clone(), 2));
        let piece = cut(4.5, 8.5);
        for (options, was_copied, seconds, expected_chapters) in [
            (EncodeOptions::new(Preset::Mp4Compat), true, 12.0, vec![0.0, 5.0]),
            // Fast cuts drop chapters so markers never sit early by the keyframe lead-in.
            (EncodeOptions { trim: piece, fast_copy: true, ..EncodeOptions::new(Preset::Mp4Compat) }, true, 4.5, vec![]),
            (EncodeOptions { trim: piece, ..EncodeOptions::new(Preset::Mp4Compat) }, false, 4.0, vec![0.0, 0.5]),
            (EncodeOptions::new(Preset::Mp4Small), false, 12.0, vec![0.0, 5.0]),
        ] {
            let done = convert(&tool, &film, &options).unwrap();
            assert_eq!((done.was_copied, done.is_short), (was_copied, false), "{options:?}");
            assert_eq!(tracks_of(&done.path), (wanted.clone(), expected_chapters.len()), "{options:?}");
            let movie = Movie::read(&Held::of(File::open(&done.path).unwrap()).unwrap(), u64::MAX).unwrap();
            let starts: Vec<f64> = movie.chapter_list.iter().map(|ch| ch.start).collect();
            assert_eq!(starts.len(), expected_chapters.len(), "{options:?}: {starts:?}");
            for (got, want) in starts.iter().zip(&expected_chapters) {
                assert!((got - want).abs() < 0.05, "{options:?}: got {got}, expected {want}");
            }
            assert_eq!(handlers(&tool, &done.path), ["Mix", "System", "Microphone"], "{options:?}");
            lasts(&tool, &done.path, seconds, 0.15);
        }
        // Each of them is still what it was, and not three times the same.
        let small = convert(&tool, &film, &EncodeOptions { trim: cut(1.0, 3.0), ..EncodeOptions::new(Preset::Mp4Small) }).unwrap().path;
        for (at, hertz) in [(0, 440), (1, 880), (2, 220)] {
            let how = ["-map", &format!("0:a:{at}"), "-ac", "1", "-f", "s16le", "pipe:1"];
            let sound = Command::new(&tool).args(["-loglevel", "error", "-i"]).arg(&small).args(how).output().unwrap().stdout;
            let sound: Vec<i16> = sound.as_chunks::<2>().0.iter().map(|sample| i16::from_le_bytes(*sample)).collect();
            let waves = sound[24_000..72_000].windows(2).filter(|pair| pair[0] < 0 && pair[1] >= 0).count();
            assert!(waves.abs_diff(hertz) <= 2, "{at}: {waves}");
        }
        // Where there can be only one, it is the usual one.
        for preset in [Preset::AudioMp3, Preset::AudioM4a] {
            let done = convert(&tool, &film, &EncodeOptions::new(preset)).unwrap();
            assert_eq!((sounds(&tool, &done.path), info(&tool, &done.path).channels), (1, Some(2)), "{preset:?}");
            let sound = samples(&tool, &done.path, "s16le");
            let left: Vec<i16> = sound.as_chunks::<4>().0.iter().map(|both| i16::from_le_bytes([both[0], both[1]])).collect();
            let waves = left[48_000..96_000].windows(2).filter(|pair| pair[0] < 0 && pair[1] >= 0).count();
            assert!(waves.abs_diff(440) <= 2, "{preset:?}: {waves}");
        }
        assert!(names_in(&folder).iter().all(|name| !name.starts_with("~dz-")));
    }

    #[test]
    fn a_limit_counts_for_all_tracks_together() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-tracks-size");
        let noise = |seed: u32| format!("-f lavfi -i anoisesrc=d=12:r=48000:a=0.3:seed={seed}");
        let how = format!("-f lavfi -i testsrc2=s=640x360:r=30:d=12,noise=alls=20:allf=t {} {} {} -map 0 -map 1 -map 2 -map 3", noise(1), noise(2), noise(3));
        let film = make(&tool, &folder, "a.mp4", &format!("{how} -metadata:s:a:0 title=Mix -metadata:s:a:1 title=System -metadata:s:a:2 title=Microphone -ac:a:0 2 -ac:a:1 2 -ac:a:2 1 -c:v libx264 -preset ultrafast -crf 12 -pix_fmt yuv420p -c:a aac -b:a 192k")).unwrap();
        for (preset, trim, most, seconds) in [(Preset::Mp4Compat, None, 1, 12.0), (Preset::Mp4Small, None, 2, 12.0), (Preset::Mp4Small, cut(2.0, 8.0), 1, 6.0)] {
            let done = convert(&tool, &film, &EncodeOptions { trim, target_mb: Some(most), fast_copy: true, ..EncodeOptions::new(preset) }).unwrap();
            assert!(done.bytes <= megabytes(most) && done.bytes as f64 > megabytes(most) as f64 * 0.6, "{preset:?} {trim:?}: {} of {most} MB", done.bytes);
            assert_eq!((done.note, done.was_copied, done.is_short), (None, false, false));
            let names: Vec<String> = tracks_of(&done.path).0.into_iter().map(|(name, ..)| name).collect();
            assert_eq!(names, ["Mix", "System", "Microphone"]);
            lasts(&tool, &done.path, seconds, 0.1);
        }
    }

    /// Otherwise the last bit of a track that is over would be put in front of everything else, with nothing to be seen for so long.
    #[test]
    fn tracks_that_are_over_do_not_take_the_others_with_them() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-tracks-over");
        let sounds = [3, 12, 2].map(|seconds| format!("-f lavfi -i sine=duration={seconds}")).join(" ");
        let names = "-metadata:s:a:0 title=Mix -metadata:s:a:1 title=System -metadata:s:a:2 title=Microphone";
        let film = make(&tool, &folder, "a.mp4", &format!("{PICTURES} {sounds} -map 0 -map 1 -map 2 -map 3 {names} -c:v libx264 -preset ultrafast -g 30 -pix_fmt yuv420p -c:a aac")).unwrap();
        let other = make(&tool, &folder, "b.mkv", &format!("-i {} -map 0 {names} -c copy", film.display())).unwrap();
        for source in [&film, &other] {
            for fast_copy in [true, false] {
                let done = convert(&tool, source, &EncodeOptions { trim: cut(6.0, 9.0), fast_copy, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
                let made = Made::read(&done.path, Preset::Mp4Compat).unwrap();
                assert_eq!((done.was_copied, done.is_short, made.early), (fast_copy, false, 0));
                let names: Vec<_> = tracks_of(&done.path).0.into_iter().map(|(name, _, is_default)| (name, is_default)).collect();
                assert_eq!(names, [("System".to_string(), true)], "{} {fast_copy}", source.display());
                assert!(made.pictures.unwrap().begins < 0.2 && (made.seconds() - 3.0).abs() < 0.3, "{made:?}");
            }
        }
        // With nothing left, the pictures are still there.
        let silent = make(&tool, &folder, "c.mp4", &format!("-i {} -map 0:v -map 0:a:0 -map 0:a:2 -c copy", film.display())).unwrap();
        for fast_copy in [true, false] {
            let done = convert(&tool, &silent, &EncodeOptions { trim: cut(6.0, 9.0), fast_copy, ..EncodeOptions::new(Preset::Mp4Compat) }).unwrap();
            assert!(tracks_of(&done.path).0.is_empty() && done.was_copied == fast_copy && !done.is_short);
        }
    }

    /// Only one of these tracks plays everywhere, and Matroska says of both that they are the usual one.
    #[test]
    fn only_the_sound_that_has_to_be_is_made_anew() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-tracks-mixed");
        let film = make(&tool, &folder, "a.mkv", &format!("{PICTURES} {SOUND} {SOUND} -map 0 -map 1 -map 2 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a:0 aac -ac:a:0 2 -c:a:1 ac3 -ac:a:1 6 -disposition:a default")).unwrap();
        let done = convert(&tool, &film, &EncodeOptions::new(Preset::Mp4Compat)).unwrap();
        let made = info(&tool, &done.path);
        assert!(!done.was_copied && made.can_remux_mp4, "{made:?}");
        assert_eq!(made.audio_tracks.iter().map(|track| (track.channels, track.is_default)).collect::<Vec<_>>(), [(Some(2), true), (Some(2), false)]);
        assert!(difference(&picture(&tool, &film, 5.0), &picture(&tool, &done.path, 5.0)) == 0.0);
    }

    #[test]
    fn pieces_of_new_kinds_of_films_are_cut_fast() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-fast-new");
        for (name, codec, how) in [
            ("hvc1.mp4", "HEVC", "-c:v libx265 -preset ultrafast -x265-params log-level=error:keyint=60:min-keyint=60:open-gop=0 -tag:v hvc1"),
            ("hev1.mp4", "HEVC", "-c:v libx265 -preset ultrafast -x265-params log-level=error:keyint=60:min-keyint=60:open-gop=0 -tag:v hev1"),
            ("av1.mp4", "AV1", "-c:v libsvtav1 -preset 12 -g 60"),
        ] {
            // Not every ffmpeg can make these.
            let Some(film) = recording(&tool, &folder, name, how) else { continue };
            let about = info(&tool, &film);
            assert_eq!((about.video_codec.as_deref(), about.can_remux_mp4, about.can_fast_copy), (Some(codec), false, true), "{name}");
            for mute in [false, true] {
                let options = EncodeOptions { trim: cut(4.5, 8.5), fast_copy: true, mute, ..EncodeOptions::new(Preset::Mp4Compat) };
                let done = convert(&tool, &film, &options).unwrap();
                assert!(done.was_copied && done.keyframe_note && !done.is_short, "{name}: {done:?}");
                let (made, file) = (info(&tool, &done.path), std::fs::read(&done.path).unwrap());
                assert_eq!((made.video_codec.as_deref(), made.audio_tracks.len()), (Some(codec), if mute { 0 } else { 3 }), "{name}");
                assert!(!file.windows(4).any(|w| w == b"hev1") && file.windows(4).any(|w| w == b"hvc1") == (codec == "HEVC"), "{name}");
                lasts(&tool, &done.path, 4.5, 0.2);
                assert!(difference(&picture(&tool, &done.path, 0.0), &picture(&tool, &film, 4.0)) < 1.0, "{name}");
            }
            // All of it still becomes something that plays everywhere.
            let whole = convert(&tool, &film, &EncodeOptions::new(Preset::Mp4Compat)).unwrap();
            assert!(!whole.was_copied && info(&tool, &whole.path).video_codec.as_deref() == Some("H.264"), "{name}");
        }
    }

    /// Only with a graphics card that can do it.
    #[test]
    fn graphics_cards_make_the_same_films() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-gpu");
        let film = make(&tool, &folder, "a.mkv", &format!("{PICTURES} {SOUND} -t 4 -c:v ffv1 -pix_fmt yuv420p10le -c:a flac")).unwrap();
        let unsteady = numbered(&tool, &folder, "b.mkv", "60", 3, "-c:v libx264").unwrap();
        for (codec, name) in [(VideoCodec::H264, "H.264"), (VideoCodec::Hevc, "HEVC")] {
            let Some(encoder) = working_gpu(&tool, codec, &Control::default()) else { continue };
            assert!(gpu_encoders(codec).contains(&encoder) && working_gpu(&tool, codec, &Control::default()) == Some(encoder));
            let options = EncodeOptions { codec, hw_encode: true, ..EncodeOptions::new(Preset::Mp4Compat) };
            for (trim, seconds) in [(None, 4.0), (cut(1.0, 3.0), 2.0)] {
                let mut seen = Vec::new();
                let done = encode(&tool, &film, &EncodeOptions { trim, ..options.clone() }, &Control::default(), &mut |progress| seen.push(progress)).unwrap();
                let made = info(&tool, &done.path);
                assert_eq!((rounds(&seen), made.video_codec.as_deref(), made.bits, made.chroma, made.size, made.audio_codec.as_deref()), (1, Some(name), Some(8), "4:2:0", Some((322, 242)), Some("AAC")), "{encoder}");
                let file = std::fs::read(&done.path).unwrap();
                assert!(!is_by_processor(&done.path) && file.windows(4).any(|w| w == b"hvc1") == (codec == VideoCodec::Hevc));
                let apart = difference(&picture(&tool, &done.path, 0.0), &picture(&tool, &film, trim.map_or(0.0, |trim| trim.start.unwrap())));
                assert!(apart < 6.0, "{encoder}: {apart}");
                lasts(&tool, &done.path, seconds, 0.1);
            }
            // Fewer pictures, whose times are not steady. These are too small for it, so they only become larger for this.
            let wide = make(&tool, &folder, "wide.mkv", &format!("-i {} -vf scale=640:256:flags=neighbor -c:v ffv1 -c:a copy", unsteady.display())).unwrap();
            let done = convert(&tool, &wide, &EncodeOptions { max_fps: MaxFps::F24, ..options }).unwrap();
            let times = times(&tool, &done.path);
            assert!(times.len().abs_diff(72) <= 1 && times[0] < 0.001 && times.windows(2).all(|pair| pair[0] < pair[1]), "{encoder}: {times:?}");
        }
    }

    #[test]
    fn films_are_no_larger_than_somebody_wants() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-size");
        let film = make(&tool, &folder, "a.mkv", "-f lavfi -i testsrc2=s=640x360:r=30:d=12,noise=alls=20:allf=t -f lavfi -i anoisesrc=d=12:a=0.3:seed=1 -c:v libx264 -preset ultrafast -crf 12 -pix_fmt yuv420p -c:a flac").unwrap();
        assert!(film.metadata().unwrap().len() > 5 << 20);
        let has_hevc = probe_encoders(&tool).hevc;
        for codec in [VideoCodec::H264, VideoCodec::Hevc].into_iter().filter(|codec| has_hevc || *codec == VideoCodec::H264) {
            // Two seconds do not need all of it.
            for (trim, most, seconds, least) in [(None, 1, 12.0, 0.6), (cut(2.0, 8.0), 1, 6.0, 0.6), (cut(3.0, 5.0), 1, 2.0, 0.3), (None, 2, 12.0, 0.6)] {
                let options = EncodeOptions { codec, trim, target_mb: Some(most), fast_copy: true, hw_encode: true, ..EncodeOptions::new(Preset::Mp4Compat) };
                let (mut seen, mut remembered) = (Vec::new(), 0);
                let done = encode(&tool, &film, &options, &Control::default(), &mut |progress| {
                    remembered += REMEMBERED.with_borrow(|folder| folder.as_ref().and_then(|folder| folder.read_dir().ok()).map_or(0, Iterator::count));
                    seen.push(progress);
                })
                .unwrap();
                assert!(done.bytes <= megabytes(most) && done.bytes as f64 > megabytes(most) as f64 * least, "{codec:?} {trim:?}: {} of {most} MB", done.bytes);
                assert_eq!((done.note, done.was_copied, done.is_short, sounds(&tool, &done.path)), (None, false, false, 1));
                lasts(&tool, &done.path, seconds, 0.1);
                assert!(remembered > 0 && !REMEMBERED.take().unwrap().exists());
                let fractions: Vec<f64> = seen.iter().map(|progress| progress.fraction.unwrap()).collect();
                assert!(fractions.is_sorted() && fractions.iter().any(|f| (0.01..=0.5).contains(f)) && *fractions.last().unwrap() == 1.0, "{fractions:?}");
                assert!(seen.iter().all(|progress| progress.done <= seconds + 0.1));
            }
        }

        // It is far too long for that, and nothing is begun.
        let long = make(&tool, &folder, "long.mkv", "-f lavfi -i color=s=64x48:r=1:d=300 -c:v ffv1").unwrap();
        let before = names_in(&folder);
        let limited = EncodeOptions { target_mb: Some(1), ..EncodeOptions::new(Preset::Mp4Compat) };
        assert!(convert(&tool, &long, &limited).unwrap_err().to_string().contains("1 MB는 5:00 길이"));
        assert!(names_in(&folder) == before && REMEMBERED.take().is_none());

    }

    #[test]
    fn whoever_stops_or_waits_is_heard_both_times() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-size-stop");
        let film = make(&tool, &folder, "a.mkv", "-f lavfi -i testsrc2=s=1280x720:r=60:d=20 -c:v libx264 -preset ultrafast -pix_fmt yuv420p").unwrap();
        let options = EncodeOptions { target_mb: Some(5), quality: Quality::Small, ..EncodeOptions::new(Preset::Mp4Compat) };
        for from in [0.01, 0.55] {
            let control = Control::default();
            let result = encode(&tool, &film, &options, &control, &mut |progress| {
                if progress.fraction.unwrap() >= from {
                    assert!(REMEMBERED.with_borrow(|folder| folder.as_ref().unwrap().is_dir()));
                    control.cancel();
                }
            });
            assert_eq!(result, Err(Error::Cancelled));
            assert!(!REMEMBERED.take().unwrap().exists() && names_in(&folder) == ["a.mkv"]);
        }
        // Also if whoever listens breaks down.
        let broken = std::panic::catch_unwind(|| encode(&tool, &film, &options, &Control::default(), &mut |progress| assert!(progress.done == 0.0)));
        assert!(broken.is_err() && !REMEMBERED.take().unwrap().exists() && names_in(&folder) == ["a.mkv"]);

        let (control, mut waited) = (Control::default(), [false; 2]);
        std::thread::scope(|scope| {
            encode(&tool, &film, &options, &control, &mut |progress| {
                for (waited, from) in waited.iter_mut().zip([0.01, 0.55]) {
                    if !*waited && progress.fraction.unwrap() >= from {
                        *waited = true;
                        control.set_paused(true);
                        scope.spawn(|| {
                            std::thread::sleep(Duration::from_millis(300));
                            control.set_paused(false);
                        });
                    }
                }
            })
            .unwrap();
        });
        assert_eq!(waited, [true; 2]);
    }

    #[test]
    fn nothing_is_left_of_what_was_stopped() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-stop");
        let film = make(&tool, &folder, "a.mkv", "-f lavfi -i testsrc2=s=1920x1080:r=60:d=30 -c:v libx264 -preset ultrafast -pix_fmt yuv420p").unwrap();
        let options = EncodeOptions { quality: Quality::Small, ..EncodeOptions::new(Preset::Mp4Compat) };
        let control = Control::default();
        let mut stopped_at = None;
        let result = encode(&tool, &film, &options, &control, &mut |progress| {
            if progress.done > 0.0 && stopped_at.is_none() {
                assert!(names_in(&folder).iter().any(|name| name.starts_with("~dz-")));
                stopped_at = Some(Instant::now());
                control.cancel();
            }
        });
        assert_eq!(result, Err(Error::Cancelled));
        assert!(stopped_at.unwrap().elapsed() < Duration::from_secs(3) && names_in(&folder) == ["a.mkv"], "{:?}", names_in(&folder));
        assert_eq!(encode(&tool, &film, &options, &control, &mut |_| panic!()), Err(Error::Cancelled));
        // Nobody is in the way of the original any more.
        std::fs::remove_file(&film).unwrap();
    }

    /// A film that cannot be read to its end must not look like a whole one.
    #[test]
    fn half_a_film_is_no_film() {
        struct Torn(Vec<u8>);
        impl Source for Torn {
            fn size(&self) -> Option<u64> {
                Some(self.0.len() as u64)
            }
            fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
                if at + buffer.len() as u64 > self.0.len() as u64 * 2 / 3 { Err(io::ErrorKind::InvalidData.into()) } else { self.0.read_at(buffer, at, stop) }
            }
        }
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-torn");
        let film = sample(&tool, &folder, "a.mkv");
        let original = Original::open(&film).unwrap();
        let (options, info) = (EncodeOptions::new(Preset::Mp4Compat), original.look(&|| Some(tool.clone())));
        let plan = Plan::new(&options, &info).unwrap();
        let server = Arc::new(Server::start(Arc::new(Torn(std::fs::read(&film).unwrap())), "a.mkv").unwrap());
        let work = Work { tool: &tool, original: &original, server, plan: &plan, partial: Partial::new(&folder.0).unwrap(), control: &Control::default(), dropped_sound: AtomicBool::new(false) };
        assert!(work.make(Way::default(), &mut |_| {}).unwrap_err().to_string().contains("끝까지 읽지"));
        drop(work);
        assert_eq!(names_in(&folder), ["a.mkv"]);
    }

    // ---- out of archives ----

    /// The file with this name in the archive, whatever folder it is in.
    pub fn packed(path: &Path, name: &str, password: Option<&str>) -> ArchiveSource {
        let info = Archive::open(path, &OpenOptions { password: password.map(String::from), ..Default::default() }).unwrap().info.clone();
        let index = info.items.iter().find(|item| item.name() == name).unwrap().index;
        ArchiveSource::new(info, index, password.map(String::from), 1 << 30).unwrap()
    }

    fn convert_packed(tool: &Path, source: &ArchiveSource, options: &EncodeOptions) -> Result<EncodeOutput> {
        encode_source(tool, &MediaSource::Archive(source.clone()), options, &Control::default(), &mut |_| {})
    }

    /// Films and music, all of them and parts of them, just as if they lay in a folder.
    fn check_packed(name: &str, kind: Format, password: Option<&str>, is_direct: bool, change: impl FnOnce(&mut CreateOptions)) {
        let Some(tool) = ffmpeg::find(None) else { return };
        let (plain, folder) = (Folder::new("encode-plain"), Folder::new("encode-packed"));
        let film = sample(&tool, &plain, "도봉산.mkv");
        // The list of what is in it stands at its end.
        let late = make(&tool, &plain, "late.mp4", &format!("-i {} -c copy", film.display())).unwrap();
        let song = make(&tool, &plain, "노래.flac", &format!("{SOUND} -ar 44100 -ac 2")).unwrap();
        let sources = [&film, &late, &song].map(|file| folder.write(&format!("속/{}", file.file_name().unwrap().to_str().unwrap()), std::fs::read(file).unwrap()));
        let path = folder.pack(&[sources[0].parent().unwrap().to_path_buf()], name, kind, |o| {
            o.password = password.map(String::from);
            change(o);
        });
        util::remove_tree(&folder.0.join("속")).unwrap();
        let (before, date) = (std::fs::read(&path).unwrap(), path.metadata().unwrap().modified().unwrap());
        let other = folder.0.join("다른 곳");
        std::fs::create_dir(&other).unwrap();

        let of = |preset, trim, fast_copy, output_dir: Option<&PathBuf>| EncodeOptions { trim, fast_copy, output_dir: output_dir.cloned(), ..EncodeOptions::new(preset) };
        let cases = [
            (&film, of(Preset::Mp4Compat, None, false, None), 12.0),
            (&film, of(Preset::Mp4Compat, cut(6.5, 9.5), false, Some(&other)), 3.0),
            (&film, of(Preset::AudioMp3, cut(2.0, None), false, None), 10.0),
            (&film, of(Preset::Gif, cut(1.0, 2.0), false, None), 1.0),
            (&late, of(Preset::Mp4Compat, cut(6.0, 9.0), true, Some(&other)), 5.0),
            (&song, of(Preset::AudioMp3, None, false, Some(&other)), 12.0),
            (&song, of(Preset::AudioM4a, cut(3.0, 7.0), false, None), 4.0),
        ];
        let mut expected = [Vec::new(), Vec::new()];
        for (file, options, seconds) in cases {
            let source = packed(&path, file.file_name().unwrap().to_str().unwrap(), password);
            let stream = MediaStream::of_item(&source.archive, source.index, source.password.clone(), 1 << 30);
            assert_eq!(stream.is_direct(), is_direct, "{name}");
            drop(stream);
            let found = Original::of(&MediaSource::Archive(source.clone()), &Control::default()).unwrap().look(&|| Some(tool.clone()));
            let (wanted, plain) = (info(&tool, file), convert(&tool, file, &EncodeOptions { output_dir: None, ..options.clone() }).unwrap());
            assert_eq!((found.kind, found.duration, found.video_codec, found.audio_codec, found.can_fast_copy, found.bytes), (wanted.kind, wanted.duration, wanted.video_codec, wanted.audio_codec, wanted.can_fast_copy, wanted.bytes));
            let done = convert_packed(&tool, &source, &options).unwrap_or_else(|e| panic!("{name} {options:?}: {e}"));
            // The same name, the same contents, and next to the archive unless somebody has chosen another place.
            let made = done.path.file_name().unwrap().to_str().unwrap().to_string();
            assert_eq!((done.path.parent().unwrap(), Some(made.as_str())), (options.output_dir.as_deref().unwrap_or(&folder.0), plain.path.file_name().unwrap().to_str()));
            assert_eq!((done.source_bytes, done.was_copied, done.keyframe_note, done.is_short), (plain.source_bytes, plain.was_copied, plain.keyframe_note, false), "{name} {options:?}");
            assert_eq!(done.bytes, done.path.metadata().unwrap().len());
            lasts(&tool, &done.path, seconds, 0.15);
            if !options.preset.is_sound() {
                assert!(difference(&picture(&tool, &done.path, 0.5), &picture(&tool, &plain.path, 0.5)) < 1.0, "{name} {options:?}");
            }
            let old = |path: &Path| path.metadata().unwrap().modified().unwrap();
            let apart = old(&done.path).max(old(file)).duration_since(old(&done.path).min(old(file))).unwrap();
            assert!(done.path.is_file() && apart < Duration::from_secs(60), "{apart:?}");
            expected[options.output_dir.is_some() as usize].push(made);
        }
        // Nothing was written into the archive, and nothing else was left behind.
        assert!(std::fs::read(&path).unwrap() == before && path.metadata().unwrap().modified().unwrap() == date);
        expected[0].extend([name.to_string(), "다른 곳".into()]);
        expected.iter_mut().for_each(|names| names.sort());
        let there = |folder: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        assert_eq!([there(&folder.0), there(&other)], expected);
        // Nobody holds on to it any more.
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn what_a_zip_file_stores_is_converted_in_place() {
        check_packed("stored.zip", Format::Zip, None, true, |o| o.level = Level::Store);
    }

    #[test]
    fn what_a_zip_file_has_packed_is_converted_as_well() {
        check_packed("deflated.zip", Format::Zip, None, false, |o| o.level = Level::Fast);
    }

    #[test]
    fn what_a_zip_file_hides_is_converted_with_its_password() {
        check_packed("secret.zip", Format::Zip, Some("key1"), false, |o| o.level = Level::Store);
    }

    #[test]
    fn what_lies_behind_other_files_is_converted_as_well() {
        check_packed("solid.7z", Format::SevenZip, Some("key1"), false, |o| o.level = Level::Fast);
    }

    #[test]
    fn gifs_in_archives_become_films_if_they_move() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-packed-gif");
        let gifs = [("moving.gif", "-f lavfi -i testsrc2=s=101x75:r=10:d=2"), ("still.gif", "-f lavfi -i color=s=64x48 -frames:v 1")].map(|(name, how)| make(&tool, &folder, name, how).unwrap());
        for (name, level) in [("a.zip", Level::Store), ("b.zip", Level::Fast)] {
            let path = folder.pack(&gifs, name, Format::Zip, |o| o.level = level);
            let moving = packed(&path, "moving.gif", None);
            let found = probe_source_with(&MediaSource::Archive(moving.clone()), &Control::default());
            assert!(found.is_animated_gif && found.size == Some((100, 74)) && (found.duration.unwrap() - 2.0).abs() < 0.01, "{found:?}");
            let done = convert_packed(&tool, &moving, &EncodeOptions::new(Preset::Mp4Compat)).unwrap();
            lasts(&tool, &done.path, 2.0, 0.11);
            let still = packed(&path, "still.gif", None);
            assert!(convert_packed(&tool, &still, &EncodeOptions::new(Preset::Mp4Compat)).unwrap_err().to_string().contains("변환할 수 있는"));
        }
        assert_eq!(names_in(&folder), ["a.zip", "b.zip", "moving (2).mp4", "moving.gif", "moving.mp4", "still.gif"]);
    }

    /// Whoever hears of it can do something about it, instead of being told that it is no film.
    #[test]
    fn it_is_told_what_is_wrong_with_an_archive() {
        let folder = Folder::new("encode-packed-wrong");
        let data = [b"\x1A\x45\xDF\xA3", &crate::stream::tests::film(300_000)[..]].concat();
        let film = folder.write("a.mkv", &data);
        let nobody = Path::new(r"Q:\ffmpeg.exe");
        let options = EncodeOptions::new(Preset::Mp4Compat);
        let secret = folder.pack(std::slice::from_ref(&film), "secret.zip", Format::Zip, |o| o.password = Some("right".into()));
        let source = packed(&secret, "a.mkv", Some("right"));
        for (password, wanted) in [(Some("wrong"), Error::WrongPassword), (None, Error::PasswordRequired)] {
            let error = convert_packed(nobody, &ArchiveSource { password: password.map(String::from), ..source.clone() }, &options).unwrap_err();
            assert!(error == wanted || error == Error::WrongPassword, "{password:?}: {error:?}");
        }
        let mut broken = std::fs::read(folder.pack(std::slice::from_ref(&film), "good.zip", Format::Zip, |o| o.level = Level::Fast)).unwrap();
        broken[100_000] ^= 0x55;
        assert_eq!(convert_packed(nobody, &packed(&folder.write("broken.zip", broken), "a.mkv", None), &options), Err(Error::Corrupt));
        // Another archive has taken its place since somebody has looked at the list.
        let old = packed(&folder.0.join("good.zip"), "a.mkv", None);
        std::fs::rename(folder.pack(&[folder.write("b.mkv", "x")], "new.zip", Format::Zip, |_| {}), folder.0.join("good.zip")).unwrap();
        assert_eq!(convert_packed(nobody, &old, &options), Err(Error::Changed));
        assert_eq!(names_in(&folder), ["a.mkv", "b.mkv", "broken.zip", "good.zip", "secret.zip"]);
    }

    #[test]
    fn a_damaged_archive_makes_no_short_film() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-packed-torn");
        let film = sample(&tool, &folder, "a.mkv");
        let mut broken = std::fs::read(folder.pack(&[film], "a.zip", Format::Zip, |o| o.level = Level::Fast)).unwrap();
        let middle = broken.len() * 2 / 3;
        broken[middle..middle + 64].fill(0xA5);
        let path = folder.write("a.zip", broken);
        for preset in [Preset::Mp4Compat, Preset::Mp4Small, Preset::AudioMp3] {
            assert_eq!(convert_packed(&tool, &packed(&path, "a.mkv", None), &EncodeOptions::new(preset)), Err(Error::Corrupt), "{preset:?}");
        }
        assert_eq!(names_in(&folder), ["a.mkv", "a.zip"]);
    }

    /// The film only begins at the end of what has to be unpacked, and nobody has to wait for that.
    #[test]
    fn unpacking_can_be_stopped() {
        let folder = Folder::new("encode-packed-stop");
        let film = [&16u32.to_be_bytes()[..], b"ftypisom\0\0\0\0", &60_000_000u32.to_be_bytes(), b"mdat", &crate::stream::tests::film(60_000_000)].concat();
        let path = folder.pack(&[folder.write("a.mp4", film)], "a.7z", Format::SevenZip, |o| o.level = Level::Fast);
        let source = MediaSource::Archive(packed(&path, "a.mp4", None));
        for is_probe in [true, false] {
            let (control, began) = (Control::default(), Instant::now());
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(60));
                    control.cancel();
                });
                if is_probe {
                    assert_eq!(probe_source_with(&source, &control).kind, None);
                } else {
                    let result = encode_source(Path::new(r"Q:\ffmpeg.exe"), &source, &EncodeOptions::new(Preset::Mp4Compat), &control, &mut |_| panic!());
                    assert_eq!(result, Err(Error::Cancelled));
                }
            });
            assert!((Duration::from_millis(50)..Duration::from_millis(1500)).contains(&began.elapsed()), "{:?}", began.elapsed());
        }
        assert_eq!(names_in(&folder), ["a.7z", "a.mp4"]);
    }

    #[test]
    fn a_file_in_an_archive_says_where_it_goes_and_keeps_its_password() {
        let folder = Folder::new("encode-packed-names");
        let path = folder.pack(&[folder.write("속/여행.mkv", "x").parent().unwrap().to_path_buf()], "묶음.zip", Format::Zip, |o| o.password = Some("hidden1".into()));
        let packed = packed(&path, "여행.mkv", Some("hidden1"));
        let source = MediaSource::Archive(packed.clone());
        assert_eq!((source.name().as_str(), source.folder(), source.path()), ("여행.mkv", Some(folder.0.as_path()), path.join("여행.mkv")));
        assert_eq!((packed.size, packed.password.as_deref()), (Some(1), Some("hidden1")));
        assert!(!format!("{source:?}").contains("hidden1") && format!("{source:?}").contains("has_password: true"));
        assert!(source == source.clone() && source != MediaSource::File(path.clone()) && source != MediaSource::Archive(ArchiveSource { password: None, ..packed.clone() }));
        let folder_in_it = packed.archive.items.iter().find(|item| item.is_dir).map(|item| item.index);
        assert!([folder_in_it, Some(999)].into_iter().flatten().all(|index| ArchiveSource::new(packed.archive.clone(), index, None, 1).is_none()));
        // Whatever it is called in there, the new file gets a name that Windows can do something with.
        for (name, wanted) in [("가:나?.mkv", "가_나_.mkv"), (r"..\..\밖.mkv", "밖.mkv"), ("..", "media"), ("CON.mkv", "_CON.mkv")] {
            let source = MediaSource::Archive(ArchiveSource { name: name.into(), ..packed.clone() });
            assert_eq!(Original::of(&source, &Control::default()).unwrap().name, wanted);
        }
        let plain = MediaSource::from("a.mp4");
        assert_eq!((plain.name().as_str(), plain.folder(), plain.path()), ("a.mp4", Some(Path::new("")), PathBuf::from("a.mp4")));
    }

    /// Whoever has closed the window with an archive in another one still gets what they have asked for.
    #[test]
    fn an_inner_archive_stays_until_the_last_work_is_done() {
        use crate::place::{Bundle, Inside};
        use crate::store::Store;
        use std::rc::Rc;
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-nested");
        let inner = folder.pack(&[make(&tool, &folder, "a.flac", SOUND).unwrap()], "inner.zip", Format::Zip, |_| {});
        let outer = folder.pack(std::slice::from_ref(&inner), "outer.zip", Format::Zip, |_| {});
        let session = Session::new().unwrap();
        let (root, unpacked) = (session.root.clone(), session.root.join("inner.zip"));
        std::fs::copy(&inner, &unpacked).unwrap();
        let bundle = |path: &Path, inside| {
            let info = Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
            Bundle { tree: Arc::new(tree::Tree::build(&info)), info, store: Arc::new(Store::files(Vec::new())), password: None, code_page: None, way: Vec::new(), inside, book: None }
        };
        let inside = Inside { outer: Rc::new(bundle(&outer, None)), member: "inner.zip".into(), session: Arc::new(WindowSession::new(session)) };
        let nested = bundle(&unpacked, Some(Rc::new(inside)));
        let source = nested.media(nested.info.items[0].index, 1 << 30).unwrap();
        let queued = [source.clone(), source];
        drop(nested);
        // It would be gone by now, because that happens in the background.
        std::thread::sleep(Duration::from_millis(300));
        for (source, name) in queued.into_iter().zip(["a.mp3", "a (2).mp3"]) {
            let done = encode_source(&tool, &source, &EncodeOptions::new(Preset::AudioMp3), &Control::default(), &mut |_| {}).unwrap();
            assert_eq!(done.path, folder.0.join(name));
        }
        let since = Instant::now();
        while root.exists() {
            assert!(since.elapsed() < Duration::from_secs(10), "nobody has tidied up");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Somebody may choose tens of thousands of files at once. Hardly any archive leaves out a number, and then nobody has to search.
    #[test]
    fn files_in_archives_are_found_by_their_number() {
        let folder = Folder::new("encode-numbers");
        let files = ["a.mp3", "b.mp3", "c.mp3"].map(|name| folder.write(name, "x"));
        let path = folder.pack(&files, "a.zip", Format::Zip, |_| {});
        let with = |numbers: [u32; 3]| {
            let mut archive = Archive::open(&path, &OpenOptions::default()).unwrap();
            let info = Arc::get_mut(&mut archive.info).unwrap();
            info.items.iter_mut().zip(numbers).zip(["a.mp3", "b.mp3", "c.mp3"]).for_each(|((item, number), name)| (item.index, item.path) = (number, name.into()));
            archive.info.clone()
        };
        let name = |info: &Arc<ArchiveInfo>, index| ArchiveSource::new(info.clone(), index, None, 1).map(|source| source.name);
        let dense = with([0, 1, 2]);
        assert_eq!([0, 1, 2, 3].map(|index| name(&dense, index)), [Some("a.mp3".into()), Some("b.mp3".into()), Some("c.mp3".into()), None]);
        let sparse = with([1, 5, 9]);
        assert_eq!([1, 5, 9, 0, 2].map(|index| name(&sparse, index)), [Some("a.mp3".into()), Some("b.mp3".into()), Some("c.mp3".into()), None, None]);
        // Whoever went through all of them would come to the first one before.
        assert_eq!(name(&with([2, 1, 2]), 2).as_deref(), Some("c.mp3"));
    }

    #[test]
    fn whoever_waits_goes_on_later() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-pause");
        let film = make(&tool, &folder, "a.mkv", "-f lavfi -i testsrc2=s=1280x720:r=30:d=20 -c:v ffv1").unwrap();
        let (control, began) = (Control::default(), Instant::now());
        control.set_paused(true);
        let done = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_secs(1));
                control.set_paused(false);
            });
            encode(&tool, &film, &EncodeOptions::new(Preset::Mp4Small), &control, &mut |_| {}).unwrap()
        });
        assert!(began.elapsed() >= Duration::from_secs(1));
        lasts(&tool, &done.path, 20.0, 0.1);
    }

    #[test]
    fn photos_become_webp_files() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-webp");
        // Red on the left, and half of a blue on the right.
        let data: Vec<u8> = (0..65 * 33).flat_map(|i| if i % 65 < 32 { [0, 0, 255, 255] } else { [128, 0, 0, 128] }).collect();
        let pixels = Pixels { width: 65, height: 33, data };
        let webp = encode_pixels_webp(&tool, &pixels, 90, &Control::default()).unwrap();
        assert!(webp.starts_with(b"RIFF") && &webp[8..12] == b"WEBP" && u32::from_le_bytes(webp[4..8].try_into().unwrap()) as usize + 8 == webp.len());
        let path = folder.write("a.webp", &webp);
        let seen = Command::new(&tool).args(["-loglevel", "error", "-i"]).arg(&path).args(["-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"]).output().unwrap().stdout;
        let at = |x: usize| &seen[(16 * 65 + x) * 4..][..4];
        let near = |a: &[u8], b: [u8; 4]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) < 12);
        assert!(seen.len() == 65 * 33 * 4 && near(at(8), [0, 0, 255, 255]) && near(at(56), [255, 0, 0, 128]), "{:?} {:?}", at(8), at(56));

        let stopped = Control::default();
        stopped.cancel();
        assert!(encode_pixels_webp(&tool, &pixels, 90, &stopped).is_err());
        let wrong = |width, height, data| encode_pixels_webp(&tool, &Pixels { width, height, data }, 90, &Control::default()).unwrap_err();
        assert!(wrong(16_384, 1, vec![0; 16_384 * 4]).contains("WebP") && !wrong(5, 5, vec![0; 4]).is_empty());
    }

    #[test]
    fn undecodable_extra_audio_track_is_skipped() {
        assert_eq!(bad_input_streams("[aist#0:3/apple_apac @ 0x1] Decoding requested, but no decoder found for: apple_apac"), [3]);
        assert_eq!(bad_input_streams("Decoder (codec none) not found for input stream #0:2"), [2]);
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("encode-undecodable-audio");
        // Three tracks: AAC (default, "Mix"), AC-3 (decodable, "Commentary"), and a third track we relabel as APAC (undecodable, "Spatial").
        let base = make(
            &tool,
            &folder,
            "base.mp4",
            "-f lavfi -i testsrc2=s=160x120:r=10:d=2 -f lavfi -i sine=frequency=440:duration=2 -f lavfi -i sine=frequency=660:duration=2 -f lavfi -i sine=frequency=880:duration=2 \
             -map 0:v -map 1:a -map 2:a -map 3:a -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a:0 aac -c:a:1 ac3 -c:a:2 aac -ar 48000 \
             -metadata:s:a:0 title=Mix -metadata:s:a:0 handler_name=Mix -metadata:s:a:1 title=Commentary -metadata:s:a:1 handler_name=Commentary -metadata:s:a:2 title=Spatial -metadata:s:a:2 handler_name=Spatial \
             -disposition:a 0 -disposition:a:0 default",
        )
        .unwrap();
        // Relabel the second `mp4a` sample entry (track 2) to `apac`+`apvs` (like iPhone Spatial Audio), which ffmpeg cannot decode.
        let mut bytes = std::fs::read(&base).unwrap();
        let places: Vec<usize> = bytes.windows(4).enumerate().filter_map(|(i, w)| (w == b"mp4a").then_some(i)).collect();
        assert_eq!(places.len(), 2, "expected two mp4a sample entries");
        bytes[places[1]..places[1] + 4].copy_from_slice(b"apac");
        let esds = bytes[places[1]..].windows(4).position(|w| w == b"esds").expect("expected esds in second mp4a");
        bytes[places[1] + esds..places[1] + esds + 4].copy_from_slice(b"apvs");
        let spatial = folder.write("spatial.mp4", &bytes);

        let wanted_tracks = vec![("Mix".to_string(), 1, true), ("Commentary".to_string(), 1, false)];
        for (options, was_copied) in [
            // Whole-file copy keeps video, transcodes AC-3 to AAC, and skips ONLY the undecodable APAC track.
            (EncodeOptions::new(Preset::Mp4Compat), false),
            (EncodeOptions::new(Preset::Mp4Small), false),
            (EncodeOptions { target_mb: Some(1), ..EncodeOptions::new(Preset::Mp4Compat) }, false),
        ] {
            let done = convert(&tool, &spatial, &options).unwrap();
            assert_eq!((done.was_copied, sounds(&tool, &done.path)), (was_copied, 2), "{options:?}");
            assert_eq!(tracks_of(&done.path).0, wanted_tracks, "{options:?}");
            assert!(done.note.as_deref().is_some_and(|n| n.contains("오디오 트랙") || n.contains("audio tracks")), "{done:?}");
            lasts(&tool, &done.path, 2.0, 0.2);
        }
    }
}
