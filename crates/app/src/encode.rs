//! Makes films, music and moving pictures of another format out of files in a folder, or cuts one piece out of them. ffmpeg does all of
//! the work, and nothing in here knows anything about windows.
//!
//! The original is only ever read, and ffmpeg gets it from [`Server`] without hearing its name. A new file has a name that means nothing until it
//! is complete. Nothing that is there already is replaced, and nothing in here is written down anywhere.

// Whoever asks for this lies in other files, and not everything in here has to be asked for.
#![allow(dead_code)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::streams::{open_shared, Files, ReadAt};
use dz_engine::{names, trf, util, Control, Error, Result};

use crate::config::Config;
use crate::containers::bytes;
use crate::ffmpeg::{self, Input, Inquiry, Worker, FILMS};
use crate::filminfo::{self, Kind, Movie, Track};
use crate::gfx::Pixels;
use crate::imageinfo::Found;
use crate::loopback::Server;
use crate::stream::{stopped, Source, HEARS_AFTER, PATIENT};
use crate::tree;

// ---- what somebody can choose ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
    AnimatedGif,
}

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
            MediaKind::Video => &[Preset::Mp4Compat, Preset::Mp4Small, Preset::AudioMp3, Preset::AudioM4a, Preset::Gif, Preset::AnimWebp],
            MediaKind::Audio => &[Preset::AudioMp3, Preset::AudioM4a, Preset::AudioFlac, Preset::AudioWav],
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
}

impl Preset {
    /// Out of music, sound is all that can come.
    pub fn label(self, from: MediaKind) -> &'static str {
        let is_music = from == MediaKind::Audio;
        match self {
            Preset::Mp4Compat => tr("MP4 · 어디서나 재생", "MP4 · plays everywhere"),
            Preset::Mp4Small => tr("MP4 · 작게", "MP4 · small"),
            Preset::AudioMp3 if is_music => "MP3",
            Preset::AudioM4a if is_music => "M4A",
            Preset::AudioMp3 => tr("소리만 꺼내기 · MP3", "Only the sound · MP3"),
            Preset::AudioM4a => tr("소리만 꺼내기 · M4A", "Only the sound · M4A"),
            Preset::AudioFlac => "FLAC",
            Preset::AudioWav => "WAV",
            Preset::Gif => tr("움짤 · GIF", "Moving picture · GIF"),
            Preset::AnimWebp => tr("움짤 · WebP", "Moving picture · WebP"),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Preset::Mp4Compat | Preset::Mp4Small => "mp4",
            Preset::AudioMp3 => "mp3",
            Preset::AudioM4a => "m4a",
            Preset::AudioFlac => "flac",
            Preset::AudioWav => "wav",
            Preset::Gif => "gif",
            Preset::AnimWebp => "webp",
        }
    }

    pub fn is_mp4(self) -> bool {
        matches!(self, Preset::Mp4Compat | Preset::Mp4Small)
    }

    pub fn is_sound(self) -> bool {
        matches!(self, Preset::AudioMp3 | Preset::AudioM4a | Preset::AudioFlac | Preset::AudioWav)
    }

    /// Whether a short piece without sound comes out, which must not be longer than [`LONGEST_MOVING`].
    pub fn is_moving_picture(self) -> bool {
        matches!(self, Preset::Gif | Preset::AnimWebp)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    High,
    #[default]
    Normal,
    Small,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::High, Quality::Normal, Quality::Small];

    pub fn label(self) -> &'static str {
        match self {
            Quality::High => tr("좋게", "Better"),
            Quality::Normal => tr("보통", "Normal"),
            Quality::Small => tr("작게", "Smaller"),
        }
    }
}

/// Of films that stand upright, the width counts instead. Nothing ever gets larger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaxHeight {
    #[default]
    Original,
    P1080,
    P720,
}

impl MaxHeight {
    pub const ALL: [MaxHeight; 3] = [MaxHeight::Original, MaxHeight::P1080, MaxHeight::P720];

    pub fn label(self) -> &'static str {
        match self {
            MaxHeight::Original => tr("원본 그대로", "As it is"),
            MaxHeight::P1080 => "1080p",
            MaxHeight::P720 => "720p",
        }
    }

    fn pixels(self) -> Option<u32> {
        match self {
            MaxHeight::Original => None,
            MaxHeight::P1080 => Some(1080),
            MaxHeight::P720 => Some(720),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioBitrate {
    K128,
    #[default]
    K192,
    K320,
}

impl AudioBitrate {
    pub const ALL: [AudioBitrate; 3] = [AudioBitrate::K128, AudioBitrate::K192, AudioBitrate::K320];

    pub fn label(self) -> &'static str {
        match self {
            AudioBitrate::K128 => "128 kbps",
            AudioBitrate::K192 => "192 kbps",
            AudioBitrate::K320 => "320 kbps",
        }
    }

    fn kilobits(self) -> u32 {
        match self {
            AudioBitrate::K128 => 128,
            AudioBitrate::K192 => 192,
            AudioBitrate::K320 => 320,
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
    pub quality: Quality,
    /// [`Preset::Mp4Small`] never has more than 1080 lines.
    pub max_height: MaxHeight,
    pub audio_bitrate: AudioBitrate,
    pub trim: Option<Trim>,
    /// Cuts without making the pictures anew, so that a few seconds more may stand at the beginning. Only counts for
    /// [`Preset::Mp4Compat`], and only if [`ProbeInfo::can_fast_copy`] says so. Otherwise the piece is cut exactly.
    pub fast_copy: bool,
    pub gif_fps: u32,
    /// In pixels, or 0 for that of the original.
    pub gif_width: u32,
    /// `None` is the folder of the original.
    pub output_dir: Option<PathBuf>,
}

impl EncodeOptions {
    /// What somebody gets who does not change anything.
    pub fn new(preset: Preset) -> EncodeOptions {
        let is_small = preset == Preset::Mp4Small;
        EncodeOptions {
            preset,
            quality: Quality::Normal,
            max_height: if is_small { MaxHeight::P1080 } else { MaxHeight::Original },
            audio_bitrate: if is_small { AudioBitrate::K128 } else { AudioBitrate::K192 },
            trim: None,
            fast_copy: false,
            gif_fps: 15,
            gif_width: 480,
            output_dir: None,
        }
    }

    fn most_lines(&self) -> Option<u32> {
        let own = self.max_height.pixels();
        if self.preset == Preset::Mp4Small { Some(own.unwrap_or(1080)) } else { own }
    }
}

// ---- times ----

/// "83", "1:23.5" or "1:02:03", in seconds.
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
        /// Shorter than that, there may not be a single picture in it.
        const SHORTEST: f64 = 0.1;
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
        if span.is_cut() && span.length().is_some_and(|length| length < SHORTEST) {
            return Err(tr("구간이 너무 짧습니다. 0.1초보다 길게 고르세요.", "The piece is too short. Choose more than 0.1 seconds.").into());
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoders {
    pub h264: bool,
    pub aac: bool,
    pub mp3: bool,
    pub flac: bool,
    pub wav: bool,
    pub webp: bool,
    pub gif: bool,
}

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
        }
    }

    /// Lines such as " V....D libx264              libx264 H.264 / AVC".
    fn read(said: &str) -> Encoders {
        let has = |name: &str| said.lines().any(|line| line.split_whitespace().nth(1) == Some(name));
        Encoders { h264: has("libx264"), aac: has("aac"), mp3: has("libmp3lame"), flac: has("flac"), wav: has("pcm_s16le"), webp: has("libwebp"), gif: has("gif") }
    }
}

/// Starts ffmpeg once, which takes less than a tenth of a second. If it does not answer, it cannot make anything.
pub fn probe_encoders(tool: &Path) -> Encoders {
    let (mut command, mut said) = (ffmpeg::quiet(tool), Vec::new());
    command.arg("-encoders");
    match run(command, None, &Control::default(), &AtomicBool::new(false), |data| said.extend_from_slice(data)) {
        Ok(ended) if ended.is_good => Encoders::read(&String::from_utf8_lossy(&said)),
        _ => Encoders::default(),
    }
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
    /// Pictures per second.
    pub rate: Option<f64>,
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
    /// The same for a piece of it, see [`EncodeOptions::fast_copy`].
    pub can_fast_copy: bool,
    pub is_hdr: bool,
    /// Files like this have no list of the places where pictures begin, so one has to begin looking a little earlier.
    pub needs_coarse_seek: bool,
    pub is_animated_gif: bool,
    is_wav: bool,
    /// Which of its tracks with sound is meant, counted from zero.
    audio_at: usize,
    audio_bits: Option<u32>,
    channels: Option<u32>,
    samples: Option<u32>,
    /// How ffmpeg calls the colors and the brightness of films with [`ProbeInfo::is_hdr`].
    light: (&'static str, &'static str),
}

/// Looks into a file. Most of them say enough about themselves. ffmpeg is only asked about the others, if it is there. May take a
/// moment, so this belongs on a thread of its own.
pub fn probe_media(path: &Path) -> ProbeInfo {
    Original::open(path).map(|original| original.look(&|| ffmpeg::find(Config::load().ffmpeg_path.as_deref()))).unwrap_or_default()
}

impl ProbeInfo {
    fn of(movie: &Movie, name: &str) -> ProbeInfo {
        let sounds: Vec<&Track> = movie.of(Kind::Sound).collect();
        let audio_at = sounds.iter().position(|track| track.is_default).unwrap_or(0);
        let (video, audio) = (movie.of(Kind::Video).next(), sounds.get(audio_at));
        let colors = video.and_then(|track| track.colors.as_deref()).unwrap_or_default();
        let transfer = if colors.contains("PQ") { "smpte2084" } else { "arib-std-b67" };
        let is_plain = |track: &Track| track.codec == "H.264" && track.bits == Some(8) && track.chroma == "4:2:0";
        let is_heard = |track: &&Track| ["AAC", "HE-AAC", "HE-AAC v2", "MP3"].contains(&track.codec.as_str()) && track.profile != "xHE-AAC";
        let can_copy = video.is_some_and(is_plain) && audio.is_none_or(is_heard);
        let needs_coarse_seek = ["MPEG-TS", "M2TS", "MPEG-PS"].contains(&movie.format.as_str())
            || ["ts", "m2ts", "mts", "mpg", "mpeg", "vob"].contains(&names::extension(name).as_str()) && movie.format.is_empty();
        ProbeInfo {
            kind: video.map(|_| MediaKind::Video).or(audio.map(|_| MediaKind::Audio)),
            duration: movie.duration,
            video_codec: video.map(|track| track.codec.clone()),
            size: video.and_then(|track| track.size),
            rate: video.and_then(|track| track.rate),
            bits: video.and_then(|track| track.bits),
            chroma: video.map_or("", |track| track.chroma),
            audio_codec: audio.map(|track| track.codec.clone()),
            audio_bitrate: audio.and_then(|track| track.bitrate),
            can_remux_mp4: can_copy,
            // The sound of the others would begin long before their pictures.
            can_fast_copy: can_copy && !needs_coarse_seek,
            is_hdr: colors.contains("(HDR)"),
            needs_coarse_seek,
            audio_at,
            audio_bits: audio.and_then(|track| track.bits),
            channels: audio.and_then(|track| track.channels),
            samples: audio.and_then(|track| track.samples),
            light: (if colors.starts_with("Display P3") { "smpte432" } else { "bt2020" }, transfer),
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
            rate: Some(frames as f64 / seconds).filter(|rate| rate.is_finite()),
            is_animated_gif: true,
            ..Default::default()
        }
    }

    fn is_aac(&self) -> bool {
        self.audio_codec.as_deref().is_some_and(|codec| ["AAC", "HE-AAC", "HE-AAC v2"].contains(&codec))
    }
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
            _ => None,
        }
    })
}

/// The file that is made into something else. As long as it is open, nobody can write to it.
struct Original {
    source: Arc<Held>,
    name: String,
    bytes: u64,
    date: Option<SystemTime>,
}

struct Held {
    file: Files,
    /// Without anything to read, ffmpeg has nothing to do.
    is_paused: AtomicBool,
}

impl Source for Held {
    fn size(&self) -> Option<u64> {
        Some(self.file.size())
    }

    fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
        while self.is_paused.load(Ordering::Acquire) {
            if stop.load(Ordering::Acquire) {
                return Err(stopped());
            }
            std::thread::sleep(HEARS_AFTER);
        }
        let mut done = 0;
        while done < buffer.len() {
            match self.file.read_at(&mut buffer[done..], at + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
}

impl Original {
    fn open(path: &Path) -> Result<Original> {
        let failed = |e: io::Error| Error::io(tr("파일을 열지", "open the file"), path, &e);
        let file = open_shared(path).map_err(failed)?;
        let about = file.metadata().map_err(failed)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let source = Arc::new(Held { file: Files::from_file(file).map_err(failed)?, is_paused: AtomicBool::new(false) });
        Ok(Original { source, name, bytes: about.len(), date: about.modified().ok() })
    }

    fn serve(&self) -> Result<Arc<Server>> {
        let failed = |e: io::Error| Error::Other(trf!("FFmpeg에 파일을 넘겨주지 못했습니다: {}", "Could not hand the file over to FFmpeg: {}", os_message(&e)));
        Server::start(self.source.clone(), &self.name).map(Arc::new).map_err(failed)
    }

    fn look(&self, find: &dyn Fn() -> Option<PathBuf>) -> ProbeInfo {
        let source = &*self.source;
        let start: [u8; 12] = bytes(source, 0).unwrap_or_default();
        let info = if start.starts_with(b"GIF8") {
            let mut data = util::try_vec(self.bytes as usize).unwrap_or_default();
            let count = source.read_at(&mut data, 0, &PATIENT).unwrap_or(0);
            ProbeInfo::of_gif(&Found::read(&data[..count]))
        } else {
            let mut movie = Movie::read(source, u64::MAX).unwrap_or_default();
            if !tells_enough(&movie) {
                self.ask(&mut movie, find);
            }
            ProbeInfo::of(&movie, &self.name)
        };
        ProbeInfo { bytes: self.bytes, is_wav: matches!(&start, [b'R', b'I' | b'F', b'F' | b'6', b'F' | b'4', _, _, _, _, b'W', b'A', b'V', b'E']), ..info }
    }

    /// Everything that ffmpeg says about the tracks takes the place of what is known already.
    fn ask(&self, movie: &mut Movie, find: &dyn Fn() -> Option<PathBuf>) {
        let Some((tool, server)) = find().zip(self.serve().ok()) else { return };
        let Some(about) = ffmpeg::inquire(&tool, &Input::Served(server), &Inquiry::default()) else { return };
        let mut tracks = filminfo::from_ffmpeg(&about.tracks);
        let lines = about.tracks.iter().map(|(line, _)| line).filter(|line| line.contains(": Audio: "));
        for (track, line) in tracks.iter_mut().filter(|track| track.kind == Kind::Sound).zip(lines) {
            track.bits = track.bits.or_else(|| depth_of(line));
        }
        movie.duration = movie.duration.or(about.duration);
        if !tracks.is_empty() {
            movie.tracks = tracks;
        }
    }
}

/// Whether everything stands in the file itself that decides how it is made into something else.
fn tells_enough(movie: &Movie) -> bool {
    let is_clear = |track: &Track| match track.kind {
        // Fine colors may mean a brightness that has to be changed, and that may only stand in the pictures themselves.
        Kind::Video => !track.chroma.is_empty() && track.bits.is_some_and(|bits| bits == 8 || track.colors.is_some()),
        // These say 16 whatever they have.
        Kind::Sound => !track.codec.is_empty() && track.codec != "ALAC",
        Kind::Subtitles => true,
    };
    !movie.tracks.is_empty() && movie.duration.is_some() && movie.tracks.iter().all(is_clear)
}

// ---- how it is done ----

/// Longer ones get larger than the film that they come from.
pub const LONGEST_MOVING: f64 = 60.0;
/// So much earlier one begins to look in files without a list of places.
const COARSE: f64 = 4.0;

/// Why this cannot be made out of the file, for whoever wants to know that before it is begun.
pub fn why_not(options: &EncodeOptions, info: &ProbeInfo) -> Option<String> {
    Plan::new(options, info).err()
}

struct Plan<'a> {
    options: &'a EncodeOptions,
    info: &'a ProbeInfo,
    span: Span,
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

fn time(words: &mut Vec<String>, name: &str, seconds: Option<f64>) {
    if let Some(seconds) = seconds.filter(|seconds| *seconds > 0.0) {
        add(words, &[name, &format!("{seconds:.3}")]);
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
        Ok(Plan { options, info, span })
    }

    /// Whether what is packed already can stay as it is.
    fn may_copy(&self) -> bool {
        let (options, info, is_cut) = (self.options, self.info, self.span.is_cut());
        // Music that somebody wants to be smaller has to be packed again. A piece of it is only cut.
        let is_small_enough = || is_cut || info.kind != Some(MediaKind::Audio) || info.audio_bitrate.is_none_or(|rate| rate <= options.audio_bitrate.kilobits() as u64 * 1100);
        match options.preset {
            Preset::Mp4Compat => {
                let fits = options.most_lines().is_none_or(|most| info.size.is_some_and(|(width, height)| width.min(height) <= most));
                fits && if is_cut { options.fast_copy && info.can_fast_copy } else { info.can_remux_mp4 && options.quality != Quality::Small }
            }
            Preset::AudioMp3 => info.audio_codec.as_deref() == Some("MP3") && is_small_enough(),
            Preset::AudioM4a => info.is_aac() && is_small_enough(),
            Preset::AudioWav => info.is_wav && info.audio_codec.as_deref() == Some("PCM"),
            // A piece of a FLAC file would still say how long the whole was.
            Preset::AudioFlac | Preset::Mp4Small | Preset::Gif | Preset::AnimWebp => false,
        }
    }

    /// Where to begin in the original, and how much of what comes from there has to be left out.
    fn seek(&self, copies: bool) -> (f64, f64) {
        let start = self.span.start;
        if self.options.preset.is_sound() && copies || self.info.is_animated_gif {
            // Otherwise it would begin where the pictures can. There is no such place in a GIF.
            (0.0, start)
        } else if self.info.needs_coarse_seek {
            let first = (start - COARSE).max(0.0);
            (first, start - first)
        } else {
            (start, 0.0)
        }
    }

    fn words(&self, copies: bool) -> Words {
        let (first, rest) = self.seek(copies);
        let length = self.span.end.map(|end| end - self.span.start);
        let (preset, mut words) = (self.options.preset, Words::default());
        time(&mut words.before, "-ss", Some(first));
        time(&mut words.after, "-ss", Some(rest));
        time(&mut words.after, "-t", length);
        let after = &mut words.after;
        if preset.is_mp4() {
            self.film(copies, after);
        } else {
            self.sound(copies, after);
        }
        words
    }

    fn track(&self) -> String {
        format!("0:a:{}", self.info.audio_at)
    }

    fn film(&self, copies: bool, words: &mut Vec<String>) {
        // A large V leaves out the covers of albums.
        add(words, &["-map", "0:V:0"]);
        let has_sound = self.info.audio_codec.is_some();
        if has_sound {
            add(words, &["-map", &self.track()]);
        }
        if copies {
            add(words, &["-c", "copy"]);
            if self.span.is_cut() {
                add(words, &["-avoid_negative_ts", "make_zero"]);
            }
        } else {
            let crf = match (self.options.preset == Preset::Mp4Small, self.options.quality) {
                (false, Quality::High) => "18",
                (false, Quality::Normal) => "20",
                (false, Quality::Small) => "23",
                (true, Quality::High) => "23",
                (true, Quality::Normal) => "26",
                (true, Quality::Small) => "29",
            };
            add(words, &["-c:v", "libx264", "-preset", "fast", "-crf", crf, "-pix_fmt", "yuv420p", "-vf", &self.film_filter()]);
            if has_sound {
                self.packed("aac", words);
            }
        }
        if !has_sound {
            add(words, &["-an"]);
        }
        add(words, &["-movflags", "+faststart", "-f", "mp4"]);
    }

    fn film_filter(&self) -> String {
        // ffmpeg has put it upright before that. Every second line has colors, so there must be no odd number of them.
        let scale = match self.options.most_lines() {
            Some(most) => format!("scale='if(gte(iw,ih),-2,trunc(min(iw,{most})/2)*2)':'if(gte(iw,ih),trunc(min(ih,{most})/2)*2,-2)'"),
            None => "scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string(),
        };
        [Some(scale), self.to_usual_light()].into_iter().flatten().collect::<Vec<_>>().join(",")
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
    fn packed(&self, encoder: &str, words: &mut Vec<String>) {
        add(words, &["-c:a", encoder, "-b:a", &format!("{}k", self.options.audio_bitrate.kilobits())]);
        // So many bits are meant for two channels.
        if self.info.channels.is_some_and(|channels| channels > 2) {
            add(words, &["-ac", "2"]);
        }
        if self.info.samples.is_some_and(|samples| samples > 48_000) {
            add(words, &["-ar", "48000"]);
        }
    }

    fn sound(&self, copies: bool, words: &mut Vec<String>) {
        add(words, &["-map", &self.track(), "-vn"]);
        let bits = self.info.audio_bits.unwrap_or(16);
        match self.options.preset {
            _ if copies => add(words, &["-c:a", "copy"]),
            Preset::AudioMp3 => self.packed("libmp3lame", words),
            Preset::AudioM4a => self.packed("aac", words),
            Preset::AudioFlac => add(words, &["-c:a", "flac", "-sample_fmt", if bits > 16 { "s32" } else { "s16" }]),
            _ => add(words, &["-c:a", if bits > 24 { "pcm_s32le" } else if bits > 16 { "pcm_s24le" } else { "pcm_s16le" }]),
        }
        match self.options.preset {
            // Windows does not read the texts of the newer version.
            Preset::AudioMp3 => add(words, &["-id3v2_version", "3", "-f", "mp3"]),
            Preset::AudioM4a => add(words, &["-movflags", "+faststart", "-f", "ipod"]),
            Preset::AudioFlac => add(words, &["-f", "flac"]),
            // A longer file than 4 GB needs another header.
            _ => add(words, &["-rf64", "auto", "-f", "wav"]),
        }
    }

    /// For moving pictures, everything that is not wanted has to stay out of the filters: the one that looks for the best colors
    /// goes by all that it gets to see.
    fn moving(&self) -> (Vec<String>, String) {
        let (first, rest) = self.seek(false);
        let mut before = Vec::new();
        time(&mut before, "-ss", Some(first));
        time(&mut before, "-t", self.span.end.map(|end| end - first));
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
        let end = self.span.end.map(|end| format!(":end={:.3}", end - first)).unwrap_or_default();
        let filters = [
            (rest > 0.0).then(|| format!("trim=start={rest:.3}{end},setpts=PTS-STARTPTS")),
            // More pictures than there are would only take up room.
            self.info.rate.is_none_or(|rate| rate > fps as f64 + 0.01).then(|| format!("fps={fps}")),
            scale,
            self.to_usual_light(),
        ];
        let filter = filters.into_iter().flatten().collect::<Vec<_>>().join(",");
        (before, if filter.is_empty() { "null".into() } else { filter })
    }

    fn webp(&self) -> Words {
        let (before, filter) = self.moving();
        let quality = match self.options.quality {
            Quality::High => "85",
            Quality::Normal => "75",
            Quality::Small => "60",
        };
        // Only a GIF can be transparent.
        let pixels = if self.info.is_animated_gif { "yuva420p" } else { "yuv420p" };
        let mut after = Vec::new();
        add(&mut after, &["-map", "0:V:0", "-an", "-vf", &filter, "-c:v", "libwebp", "-quality", quality, "-pix_fmt", pixels, "-loop", "0", "-f", "webp"]);
        Words { before, after }
    }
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
}

/// Makes the new file. Whoever stops it with `control` gets [`Error::Cancelled`], and nothing is left of it then.
pub fn encode(tool: &Path, source: &Path, options: &EncodeOptions, control: &Control, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<EncodeOutput> {
    if control.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let original = Original::open(source)?;
    let info = original.look(&|| Some(tool.to_path_buf()));
    let plan = Plan::new(options, &info).map_err(Error::Other)?;
    let folder = options.output_dir.as_deref().or(source.parent()).unwrap_or(Path::new("."));
    let work = Work { tool, original: &original, server: original.serve()?, plan: &plan, partial: Partial::new(folder)?, control };
    let may_copy = plan.may_copy();
    let (until, was_copied) = match may_copy.then(|| work.make(true, on_progress)) {
        Some(Ok(until)) => (until, true),
        Some(Err(e)) if e == Error::Cancelled || work.server.failures() > 0 => return Err(e),
        // Some old files cannot be copied into a new one, because their pictures have no times.
        _ => (work.make(false, on_progress)?, false),
    };
    let Work { partial, server, .. } = work;
    drop(server);
    let bytes = partial.path.metadata().map_or(0, |about| about.len());
    let span = plan.span.is_cut().then(|| (plan.span.start, plan.span.until.unwrap_or(plan.span.start + until)));
    // From here on there is no way back, and nobody hears that it was cancelled if it is there after all.
    let _sealed = control.seal().ok_or(Error::Cancelled)?;
    let path = partial.finish(folder, &output_name(&original.name, options.preset, span), original.date)?;
    Ok(EncodeOutput {
        path,
        source_bytes: original.bytes,
        bytes,
        was_copied,
        keyframe_note: was_copied && options.preset.is_mp4() && plan.span.is_cut(),
        is_short: plan.span.length().is_some_and(|length| until < length * 0.98 - 1.0),
    })
}

struct Work<'a> {
    tool: &'a Path,
    original: &'a Original,
    // Goes before the file, whose name is only free when nobody writes to it any more.
    server: Arc<Server>,
    plan: &'a Plan<'a>,
    partial: Partial,
    control: &'a Control,
}

impl Work<'_> {
    /// How many seconds have come out of it.
    fn make(&self, copies: bool, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<f64> {
        let failures = self.server.failures();
        let mut clock = Clock::new(self.plan.span.length());
        on_progress(clock.now(0.0, None));
        let result = self.attempt(copies, &mut clock, on_progress);
        // ffmpeg takes it for the end of the file, and does not mind.
        if self.server.failures() != failures && !self.control.is_cancelled() {
            return Err(Error::Other(tr("원본 파일을 끝까지 읽지 못해서 변환을 그만두었습니다.", "The conversion was stopped because the original file could not be read to its end.").into()));
        }
        result?;
        // An empty film has a header as well.
        if self.partial.path.metadata().map_or(0, |about| about.len()) == 0 || clock.done <= 0.0 {
            return Err(Error::Other(tr("고른 구간에 변환할 내용이 없습니다.", "There is nothing to convert in this piece.").into()));
        }
        on_progress(EncodeProgress { fraction: Some(1.0), remaining: Some(0.0), ..clock.now(clock.done, clock.speed) });
        Ok(clock.done)
    }

    fn attempt(&self, copies: bool, clock: &mut Clock, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<()> {
        let mut follow = |data: &[u8]| clock.feed(data, on_progress);
        match self.plan.options.preset {
            Preset::Gif => {
                // Twice through the original. Going through it once would mean to keep all of its pictures in the memory.
                let ((before, filter), mut palette) = (self.plan.moving(), Vec::new());
                let mut command = self.command(&before);
                command.args(["-map", "0:V:0", "-an", "-vf", &format!("{filter},palettegen=stats_mode=diff"), "-c:v", "png", "-f", "image2pipe", "pipe:1"]);
                self.run(command, None, |data| palette.extend_from_slice(data))?;
                if palette.is_empty() {
                    // Said above, as nothing has come out of it.
                    return Ok(());
                }
                let mut command = self.command(&before);
                command.args(["-protocol_whitelist", "pipe", "-f", "png_pipe", "-i", "pipe:0", "-progress", "pipe:1"]);
                command.args(["-filter_complex", &format!("[0:V:0]{filter}[s];[s][1:v]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle"), "-loop", "0", "-f", "gif"]);
                command.arg(self.partial.argument());
                self.run(command, Some(&|input: &mut dyn Write| input.write_all(&palette)), &mut follow)
            }
            preset => {
                let words = if preset == Preset::AnimWebp { self.plan.webp() } else { self.plan.words(copies) };
                let mut command = self.command(&words.before);
                command.args(["-progress", "pipe:1"]).args(words.after).arg(self.partial.argument());
                self.run(command, None, &mut follow)
            }
        }
    }

    /// Everything until the original.
    fn command(&self, before: &[String]) -> Command {
        let mut command = ffmpeg::quiet(self.tool);
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        // The empty file that it writes to is there already, and is ours.
        command.args(["-y", "-nostats", "-loglevel", "error"]).args(before);
        let formats = if self.plan.info.is_animated_gif { format!("{FILMS},gif") } else { FILMS.to_string() };
        command.args(["-protocol_whitelist", "http,tcp,pipe", "-format_whitelist", &formats, "-i", &self.server.address()]);
        command
    }

    fn run(&self, command: Command, feed: Option<&Feed>, take: impl FnMut(&[u8])) -> Result<()> {
        let ended = run(command, feed, self.control, &self.original.source.is_paused, take)?;
        if ended.is_good { Ok(()) } else { Err(Error::Other(reason(&ended.said.replace(&self.server.address(), &self.original.name)))) }
    }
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
    pending: Vec<u8>,
    done: f64,
    speed: Option<f64>,
}

impl Clock {
    fn new(length: Option<f64>) -> Clock {
        Clock { length, pending: Vec::new(), done: 0.0, speed: None }
    }

    fn now(&self, done: f64, speed: Option<f64>) -> EncodeProgress {
        let length = self.length.filter(|length| *length > 0.0);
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
                Some(("out_time_us", value)) => self.done = value.parse::<i64>().map_or(self.done, |micros| (micros as f64 / 1e6).max(self.done)),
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

    /// Otherwise a part of the name could be mistaken for the kind of an address.
    fn argument(&self) -> std::ffi::OsString {
        [std::ffi::OsStr::new("file:"), self.path.as_os_str()].into_iter().collect()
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
    command.args(["-nostats", "-loglevel", "error", "-protocol_whitelist", "pipe", "-f", "rawvideo", "-pixel_format", "bgra"]);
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
mod tests {
    use super::*;

    use crate::stream::tests::Folder;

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
        for (trim, reason) in [(cut(9.0, 9.0), "뒤여야"), (cut(9.0, 3.0), "뒤여야"), (cut(20.0, None), "0:20"), (cut(5.0, 5.05), "너무 짧"), (cut(f64::NAN, None), "올바르지"), (cut(-1.0, None), "올바르지")] {
            assert!(of(trim, Some(20.0)).unwrap_err().contains(reason), "{trim:?}");
        }
    }

    #[test]
    fn encoders_are_found_by_their_whole_name() {
        let said = "Encoders:\n ------\n V....D libx264rgb           libx264 H.264\n A....D aac_mf               AAC via MediaFoundation (codec aac)\n V....D libwebp_anim         libwebp\n A....D flac                 FLAC\r\n";
        assert_eq!(Encoders::read(said), Encoders { flac: true, ..Default::default() });
        let all = Encoders::read(&["libx264", "aac", "libmp3lame", "flac", "pcm_s16le", "libwebp", "gif"].map(|name| format!(" V....D {name} x\n")).concat());
        for kind in [MediaKind::Video, MediaKind::Audio, MediaKind::AnimatedGif] {
            assert!(kind.presets().iter().all(|preset| all.supports(*preset) && !Encoders::default().supports(*preset)));
        }
        assert!(!Encoders { aac: false, ..all }.supports(Preset::Mp4Compat) && !Encoders { h264: false, ..all }.supports(Preset::Mp4Small));
        assert_eq!(probe_encoders(Path::new(r"Q:\ffmpeg.exe")), Encoders::default());
    }

    #[test]
    fn the_depth_of_sound_is_read() {
        let lines = ["0: Audio: flac, 44100 Hz, mono, s32 (24 bit)", "0: Audio: pcm_s16le ([1][0][0][0] / 0x0001), 44100 Hz, 5.1(side), s16, 4 kb/s", "0: Audio: pcm_s32le, 44100 Hz, mono, s32, 1 kb/s", "0: Audio: mp3 (mp3float), 44100 Hz, mono, fltp", "nothing"];
        assert_eq!(lines.map(depth_of), [Some(24), Some(16), Some(32), None, None]);
    }

    fn film(codec: &str, bits: u32, sound: &str) -> Movie {
        let video = Track { codec: codec.into(), bits: Some(bits), chroma: "4:2:0", size: Some((1920, 1080)), rate: Some(30.0), ..Default::default() };
        let audio = Track { kind: Kind::Sound, codec: sound.into(), channels: Some(2), samples: Some(48000), ..Default::default() };
        Movie { format: "Matroska".into(), duration: Some(100.0), tracks: vec![video, audio], ..Default::default() }
    }

    #[test]
    fn only_what_plays_everywhere_is_copied() {
        let of = |movie: &Movie| ProbeInfo::of(movie, "a.mkv");
        for (codec, bits, sound, expected) in [("H.264", 8, "AAC", true), ("H.264", 8, "MP3", true), ("H.264", 10, "AAC", false), ("H.264", 8, "AC-3", false), ("HEVC", 8, "AAC", false), ("AV1", 8, "AAC", false)] {
            let info = of(&film(codec, bits, sound));
            assert_eq!((info.can_remux_mp4, info.can_fast_copy, info.kind), (expected, expected, Some(MediaKind::Video)), "{codec} {bits} {sound}");
        }
        let mut movie = film("H.264", 8, "AAC");
        movie.tracks[0].chroma = "4:4:4";
        assert!(!of(&movie).can_remux_mp4);
        movie.tracks.pop();
        movie.tracks[0].chroma = "4:2:0";
        assert!(of(&movie).can_remux_mp4 && of(&movie).audio_codec.is_none());
        // The one that is played by itself counts.
        let mut movie = film("H.264", 8, "AC-3");
        movie.tracks.push(Track { kind: Kind::Sound, codec: "AAC".into(), is_default: true, ..Default::default() });
        assert_eq!((of(&movie).audio_at, of(&movie).can_remux_mp4), (1, true));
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
        let words = plan.words(plan.may_copy());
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
        assert_eq!(line(&piece, &plain), said(false, "-ss 6.500", &format!("-t 3.000 {anew}")));
        let fast = EncodeOptions { fast_copy: true, ..piece.clone() };
        assert_eq!(line(&fast, &plain), said(true, "-ss 6.500", "-t 3.000 -map 0:V:0 -map 0:a:0 -c copy -avoid_negative_ts make_zero -movflags +faststart -f mp4"));
        assert_eq!(line(&fast, &hevc), said(false, "-ss 6.500", &format!("-t 3.000 {anew}")));
        let stream = ProbeInfo::of(&Movie { format: "MPEG-TS".into(), ..film("H.264", 8, "AAC") }, "a.ts");
        assert!(stream.can_remux_mp4 && !stream.can_fast_copy && stream.needs_coarse_seek);
        assert_eq!(line(&piece, &stream), said(false, "-ss 2.500", &format!("-ss 4.000 -t 3.000 {anew}")));
        assert_eq!(line(&options(Preset::Mp4Compat, cut(3.0, None)), &stream), said(false, "", &format!("-ss 3.000 {anew}")));
        assert_eq!(line(&fast, &stream), line(&piece, &stream));

        let small = line(&options(Preset::Mp4Small, None), &plain);
        assert!(!small.0 && small.2.contains("-crf 26") && small.2.contains("min(ih,1080)") && small.2.contains("-b:a 128k"), "{small:?}");
        // It is a small one whatever else is said.
        assert!(line(&EncodeOptions { max_height: MaxHeight::Original, ..options(Preset::Mp4Small, None) }, &plain).2.contains("min(ih,1080)"));

        // Sound that is copied out of a film is looked for behind the original.
        assert_eq!(line(&options(Preset::AudioM4a, cut(6.5, 9.5)), &plain), said(true, "", "-ss 6.500 -t 3.000 -map 0:a:0 -vn -c:a copy -movflags +faststart -f ipod"));
        assert_eq!(line(&options(Preset::AudioMp3, cut(6.5, 9.5)), &plain), said(false, "-ss 6.500", "-t 3.000 -map 0:a:0 -vn -c:a libmp3lame -b:a 192k -id3v2_version 3 -f mp3"));
        let loud = ProbeInfo { channels: Some(6), samples: Some(96_000), ..hevc.clone() };
        assert!(line(&options(Preset::Mp4Compat, None), &loud).2.contains("-b:a 192k -ac 2 -ar 48000"));

        let music = |codec: &str, bits, rate| ProbeInfo { kind: Some(MediaKind::Audio), duration: Some(100.0), audio_codec: Some(codec.into()), audio_bits: bits, audio_bitrate: rate, is_wav: codec == "PCM", ..Default::default() };
        let flac = line(&options(Preset::AudioFlac, cut(6.5, 9.5)), &music("FLAC", Some(24), None));
        assert_eq!(flac, said(false, "-ss 6.500", "-t 3.000 -map 0:a:0 -vn -c:a flac -sample_fmt s32 -f flac"));
        assert_eq!(line(&options(Preset::AudioWav, cut(6.5, 9.5)), &music("PCM", Some(24), None)).2, "-ss 6.500 -t 3.000 -map 0:a:0 -vn -c:a copy -rf64 auto -f wav");
        assert!(line(&options(Preset::AudioWav, None), &music("FLAC", Some(24), None)).2.contains("-c:a pcm_s24le") && line(&options(Preset::AudioWav, None), &music("MP3", None, None)).2.contains("-c:a pcm_s16le"));
        // A piece of a song is only cut. All of it becomes smaller if somebody wants that.
        let rich = music("MP3", None, Some(320_000));
        assert!(line(&options(Preset::AudioMp3, cut(1.0, 2.0)), &rich).0 && !line(&options(Preset::AudioMp3, None), &rich).0);
        assert!(line(&EncodeOptions { audio_bitrate: AudioBitrate::K320, ..options(Preset::AudioMp3, None) }, &rich).0);

        // Only films with more light than usual are made darker.
        let bright = ProbeInfo { is_hdr: true, light: ("bt2020", "smpte2084"), ..hevc.clone() };
        assert!(line(&options(Preset::Mp4Compat, None), &bright).2.contains("zscale=tin=smpte2084:min=bt2020nc:pin=bt2020:t=linear") && !anew.contains("tonemap"));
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
            let (before, filter) = Plan::new(&options, info).unwrap().moving();
            (before.join(" "), filter)
        };
        let (before, filter) = moving(cut(10.0, 15.0), &long);
        assert!(before == "-ss 10.000 -t 5.000" && filter.starts_with("fps=15,scale=") && filter.contains("min(iw*sar,480)"), "{before} {filter}");
        let (before, filter) = moving(cut(10.0, 15.0), &ProbeInfo { needs_coarse_seek: true, ..long.clone() });
        assert!(before == "-ss 6.000 -t 9.000" && filter.starts_with("trim=start=4.000:end=9.000,setpts=PTS-STARTPTS,fps=15,"), "{before} {filter}");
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
    }

    #[test]
    fn it_is_known_how_far_it_has_come() {
        let (mut clock, mut seen) = (Clock::new(Some(10.0)), Vec::new());
        let said = "frame=1\nout_time_us=N/A\nspeed=N/A\nprogress=continue\r\nout_time_us=2500000\nspeed=   5x\nprogress=continue\nout_time_us=-20\nspeed=0x\nprogress=continue\nout_time_us=10200000\nspeed=2.04e+03x\nprogress=end\n";
        // However it is cut on the way.
        for part in said.as_bytes().chunks(7) {
            clock.feed(part, &mut |progress| seen.push(progress));
        }
        assert_eq!(seen[0], EncodeProgress { fraction: Some(0.0), ..Default::default() });
        assert_eq!(seen[1], EncodeProgress { fraction: Some(0.25), done: 2.5, speed: Some(5.0), remaining: Some(1.5) });
        assert_eq!((seen[2].done, seen[2].speed, seen[3].fraction, seen[3].remaining, seen.len()), (2.5, None, Some(0.999), Some(0.0), 4));
        let mut endless = Clock::new(None);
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
            ("a.wav", "-c:a pcm_s24le", Preset::AudioWav, true),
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
        let work = Work { tool: &tool, original: &original, server, plan: &plan, partial: Partial::new(&folder.0).unwrap(), control: &Control::default() };
        assert!(work.make(false, &mut |_| {}).unwrap_err().to_string().contains("끝까지 읽지"));
        drop(work);
        assert_eq!(names_in(&folder), ["a.mkv"]);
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
}
