//! Asks what films, music and moving pictures are to become: a small window of its own, because the one with the music has no room for it.
//! What is chosen goes to whoever has opened it as a [`MediaRequest`]. Nothing of that is written down anywhere.

use std::cell::RefCell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use crate::chan::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};

use dz_engine::lang::{tr, Text};
use dz_engine::names;
use dz_engine::streams::lock;
use dz_engine::trf;
use dz_engine::util::format_size;
use dz_engine::Control;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

use crate::compress::{draw_ground, TOP};
use crate::config::{Config, WindowSize};
use crate::crop::{CropRect, FilmCrop};
use crate::edit::Edit;
use crate::encode::{self, MediaSource, ProbeInfo, VideoCodec};
use crate::ffmpeg::{self, Worker};
use crate::gfx::{Align, Rect};
use crate::job::{ConvertDone, ConvertRequest, ConvertTick, Notify, Request};
use crate::jobview;
use crate::options;
use crate::playback::Finder;
use crate::prompts::HEADING;
use crate::shell;
use crate::stream::HEARS_AFTER;
use crate::task::Task;
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Cursor, Look, Ui};
use crate::update::{self, Progress};
use crate::window::{self, View, Waker};

// ---- what goes in ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormKind {
    Video,
    Audio,
    /// A GIF that moves.
    AnimatedGif,
}

/// Where a part begins and ends, in seconds. `None` is the beginning or the end of the file.
pub type Trim = (Option<f64>, Option<f64>);

#[derive(Clone, Debug)]
pub struct MediaInput {
    pub sources: Vec<MediaSource>,
    pub kind: FormKind,
    /// In seconds, for a single file.
    pub duration: Option<f64>,
    /// It is a single film whose pictures and sound can go into an MP4 file as they are.
    pub can_fast_copy: bool,
    /// What was marked in the player.
    pub initial_trim: Option<Trim>,
    /// The part of the pictures that was chosen there. Only a single film has one.
    pub initial_crop: Option<FilmCrop>,
    /// What is chosen at first, if there is such a thing for this kind. Without it, that is the usual one.
    pub initial_preset: Option<Preset>,
    /// "mp3". Without it, the name of the file has to tell.
    pub original_audio_ext: Option<String>,
}

/// What the ffmpeg on this computer can write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncoderSupport {
    pub libx264: bool,
    /// Only for those who want HEVC.
    pub libx265: bool,
    pub aac: bool,
    pub libmp3lame: bool,
    pub flac: bool,
    pub libwebp: bool,
    pub gif: bool,
    pub libopus: bool,
    /// Those of graphics cards. Nearly every ffmpeg has all of them, and only [`EncoderSupport::ask_with_gpu`] leaves no others than those that
    /// work here.
    pub h264_nvenc: bool,
    pub h264_qsv: bool,
    pub h264_amf: bool,
    pub hevc_nvenc: bool,
    pub hevc_qsv: bool,
    pub hevc_amf: bool,
}

impl EncoderSupport {
    pub const ALL: EncoderSupport = EncoderSupport {
        libx264: true,
        libx265: true,
        aac: true,
        libmp3lame: true,
        flac: true,
        libwebp: true,
        gif: true,
        libopus: true,
        h264_nvenc: true,
        h264_qsv: true,
        h264_amf: true,
        hevc_nvenc: true,
        hevc_qsv: true,
        hevc_amf: true,
    };

    /// In the order of [`encode::gpu_encoders`].
    fn on_gpu(&mut self, codec: VideoCodec) -> [&mut bool; 3] {
        match codec {
            VideoCodec::H264 => [&mut self.h264_nvenc, &mut self.h264_qsv, &mut self.h264_amf],
            VideoCodec::Hevc => [&mut self.hevc_nvenc, &mut self.hevc_qsv, &mut self.hevc_amf],
        }
    }

    /// Whether a graphics card can make this.
    fn has_gpu(mut self, codec: VideoCodec) -> bool {
        self.on_gpu(codec).into_iter().any(|is_there| *is_there)
    }

    /// Leaves only the one that `works` says for each codec, which is only asked if there are any.
    fn keep_working(&mut self, works: impl Fn(VideoCodec) -> Option<&'static str>) {
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let found = if self.has_gpu(codec) { works(codec) } else { None };
            for (is_there, name) in self.on_gpu(codec).into_iter().zip(encode::gpu_encoders(codec)) {
                *is_there &= found == Some(name);
            }
        }
    }

    /// Asks ffmpeg, which takes a moment. `None` if it does not answer, or if nobody wants to know any more. It ends at once then.
    pub fn ask_with(tool: &Path, stop: &Control) -> Option<EncoderSupport> {
        const MOST: u64 = 1 << 20;
        let mut command = ffmpeg::quiet(tool);
        command.arg("-encoders").stdout(Stdio::piped());
        if stop.is_cancelled() {
            return None;
        }
        // Whatever leads out of here ends it, and then there is nothing left to read for the other thread either.
        let mut worker = Worker::start(command).ok()?;
        let answer = worker.child.stdout.take()?;
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let mut said = Vec::new();
            let read = answer.take(MOST).read_to_end(&mut said);
            let _ = sender.send(read.map(|_| said));
        });
        let said = loop {
            match receiver.recv_timeout(HEARS_AFTER) {
                Ok(read) => break read.ok()?,
                Err(RecvTimeoutError::Timeout) if !stop.is_cancelled() => {}
                Err(_) => return None,
            }
        };
        Some(EncoderSupport::read(&String::from_utf8_lossy(&said))).filter(|found| *found != EncoderSupport::default() && !stop.is_cancelled())
    }

    /// The same for whoever may let a graphics card do the work. Each of them is tried, and a bad driver takes seconds for that.
    pub fn ask_with_gpu(tool: &Path, stop: &Control) -> Option<EncoderSupport> {
        let mut found = EncoderSupport::ask_with(tool, stop)?;
        found.keep_working(|codec| encode::working_gpu(tool, codec, stop));
        (!stop.is_cancelled()).then_some(found)
    }

    /// " V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)"
    fn read(text: &str) -> EncoderSupport {
        let mut found = EncoderSupport::default();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let (Some(flags), Some(name)) = (words.next(), words.next()) else { continue };
            if flags.len() != 6 || !flags.starts_with(['V', 'A']) {
                continue;
            }
            match name {
                "libx264" => found.libx264 = true,
                "libx265" => found.libx265 = true,
                "aac" => found.aac = true,
                "libmp3lame" => found.libmp3lame = true,
                "flac" => found.flac = true,
                "libwebp" => found.libwebp = true,
                "gif" => found.gif = true,
                "libopus" => found.libopus = true,
                "h264_nvenc" => found.h264_nvenc = true,
                "h264_qsv" => found.h264_qsv = true,
                "h264_amf" => found.h264_amf = true,
                "hevc_nvenc" => found.hevc_nvenc = true,
                "hevc_qsv" => found.hevc_qsv = true,
                "hevc_amf" => found.hevc_amf = true,
                _ => {}
            }
        }
        found
    }

    /// The encoder that is missing for this, if any.
    fn lacks(&self, preset: Preset, kind: FormKind) -> Option<&'static str> {
        let needed: &[(bool, &str)] = match preset {
            // There is nothing to be heard in a GIF.
            Preset::Mp4 | Preset::Mp4Small if kind == FormKind::AnimatedGif => &[(self.libx264, "libx264")],
            Preset::Mp4 | Preset::Mp4Small => &[(self.libx264, "libx264"), (self.aac, "aac")],
            Preset::SoundMp3 | Preset::Mp3 => &[(self.libmp3lame, "libmp3lame")],
            Preset::SoundM4a | Preset::M4a => &[(self.aac, "aac")],
            Preset::Gif => &[(self.gif, "gif")],
            Preset::WebP => &[(self.libwebp, "libwebp")],
            Preset::SoundOpus | Preset::Opus => &[(self.libopus, "libopus")],
            Preset::Flac => &[(self.flac, "flac")],
            // Every ffmpeg can do that.
            Preset::Wav => &[],
        };
        needed.iter().find(|(is_there, _)| !is_there).map(|(_, name)| *name)
    }
}

// ---- what comes out ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Mp4,
    Mp4Small,
    /// Only the sound of a film.
    SoundMp3,
    SoundM4a,
    Gif,
    WebP,
    Mp3,
    M4a,
    Flac,
    Wav,
    SoundOpus,
    Opus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Best,
    Good,
    Usual,
    Small,
}

impl Preset {
    /// The first one is the usual one.
    pub fn all(kind: FormKind) -> &'static [Preset] {
        match kind {
            FormKind::Video => &[Preset::Mp4, Preset::Mp4Small, Preset::SoundMp3, Preset::SoundM4a, Preset::SoundOpus, Preset::Gif, Preset::WebP],
            FormKind::Audio => &[Preset::Mp3, Preset::M4a, Preset::Opus, Preset::Flac, Preset::Wav],
            FormKind::AnimatedGif => &[Preset::Mp4, Preset::Mp4Small, Preset::WebP],
        }
    }

    /// How many of them stand next to each other in each row. What belongs together does, and no small screen has room for another row.
    fn rows(kind: FormKind) -> &'static [usize] {
        match kind {
            FormKind::Video => &[2, 3, 2],
            FormKind::Audio => &[3, 2],
            FormKind::AnimatedGif => &[2, 1],
        }
    }

    /// The same format as music with this ending has. MP3 for what is not written here, such as WMA and APE.
    fn like(ending: &str) -> Preset {
        match ending.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "m4a" | "m4b" | "aac" => Preset::M4a,
            "flac" => Preset::Flac,
            "wav" => Preset::Wav,
            "opus" => Preset::Opus,
            _ => Preset::Mp3,
        }
    }

    /// What it is called, and what is good about it.
    fn texts(self) -> (Text, Text) {
        const ANYWHERE: Text = Text("어디서나 재생", "Plays anywhere");
        const BETTER: Text = Text("MP3보다 좋은 소리", "Better than MP3");
        const SMALLEST: Text = Text("작아도 좋은 소리", "Good, yet small");
        match self {
            Preset::Mp4 => (Text("MP4 · 어디서나 재생", "MP4 · plays anywhere"), Text("거의 모든 기기에서 열립니다", "Opens on almost any device")),
            Preset::Mp4Small => (Text("MP4 · 작게", "MP4 · smaller"), Text("1080p까지, 용량을 줄입니다", "Up to 1080p, smaller files")),
            Preset::SoundMp3 => (Text("소리만 · MP3", "Sound · MP3"), ANYWHERE),
            Preset::SoundM4a => (Text("소리만 · M4A", "Sound · M4A"), BETTER),
            Preset::SoundOpus => (Text("소리만 · Opus", "Sound · Opus"), SMALLEST),
            Preset::Gif => (Text("움짤 (GIF)", "Animation (GIF)"), Text("60초까지, 어디에나 올라갑니다", "Up to 60 s, works anywhere")),
            Preset::WebP => (Text("움짤 (WebP)", "Animation (WebP)"), Text("60초까지, GIF보다 작습니다", "Up to 60 s, smaller than GIF")),
            Preset::Mp3 => (Text::same("MP3"), ANYWHERE),
            Preset::M4a => (Text::same("M4A"), BETTER),
            Preset::Opus => (Text::same("Opus"), SMALLEST),
            Preset::Flac => (Text::same("FLAC"), Text("소리 그대로, WAV보다 작습니다", "Lossless, smaller than WAV")),
            Preset::Wav => (Text::same("WAV"), Text("소리 그대로, 용량이 큽니다", "Lossless, large files")),
        }
    }

    fn is_film(self) -> bool {
        matches!(self, Preset::Mp4 | Preset::Mp4Small)
    }

    fn is_animation(self) -> bool {
        matches!(self, Preset::Gif | Preset::WebP)
    }

    fn is_opus(self) -> bool {
        matches!(self, Preset::SoundOpus | Preset::Opus)
    }

    /// The others that are only heard lose nothing, so there is nothing to choose.
    fn has_bitrate(self) -> bool {
        matches!(self, Preset::SoundMp3 | Preset::SoundM4a | Preset::Mp3 | Preset::M4a) || self.is_opus()
    }
}

/// What only experts get to choose.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Details {
    codec: VideoCodec,
    quality: Quality,
    max_height: Option<u32>,
    max_fps: Option<u32>,
    mute: bool,
    audio_kbps: u32,
    mono: bool,
    sample_rate: Option<u32>,
    fps: u32,
    max_width: Option<u32>,
    loop_once: bool,
    target_mb: Option<u32>,
}

impl Details {
    /// What a preset means as long as nobody has changed anything about it.
    fn of(preset: Preset) -> Details {
        let (quality, max_height) = if preset == Preset::Mp4Small { (Quality::Small, Some(1080)) } else { (Quality::Usual, None) };
        Details {
            codec: VideoCodec::H264,
            quality,
            max_height,
            max_fps: None,
            mute: false,
            // Nobody hears more than that in Opus. Films that are to be small have the same as those that are joined (see concatform.rs).
            audio_kbps: if preset.is_opus() || preset == Preset::Mp4Small { 128 } else { 192 },
            mono: false,
            sample_rate: None,
            fps: 15,
            max_width: Some(480),
            loop_once: false,
            target_mb: None,
        }
    }
}

/// Everything that is to be known for the work itself.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaRequest {
    pub sources: Vec<MediaSource>,
    pub kind: FormKind,
    /// Of the whole file, for a single one.
    pub duration: Option<f64>,
    pub preset: Preset,
    pub codec: VideoCodec,
    pub quality: Quality,
    /// 1080 for "1080p". Always `None` unless it becomes an MP4 file, like the number of pictures per second below.
    pub max_height: Option<u32>,
    pub max_fps: Option<u32>,
    /// An MP4 file without the sound of its film.
    pub mute: bool,
    /// Kilobits per second, for sound that is not stored without loss.
    pub audio_kbps: u32,
    /// One channel, and so many samples per second. Only for what is only heard.
    pub mono: bool,
    pub sample_rate: Option<u32>,
    /// `None` takes all of it. At least one end is there otherwise, and neither is beyond the file.
    pub trim: Option<Trim>,
    /// Only this part of the pictures. Always `None` for what is only heard, and never together with the next one.
    pub crop: Option<CropRect>,
    /// Cuts without encoding anything again. Only together with `trim`.
    pub fast_copy: bool,
    /// Pictures per second and largest width of a GIF or WebP file.
    pub fps: u32,
    pub max_width: Option<u32>,
    pub loop_once: bool,
    /// Lets the graphics card make an MP4 file if it can. Never together with the next one, for which only the processor is exact enough.
    pub hw_encode: bool,
    /// How many megabytes an MP4 file may have.
    pub target_mb: Option<u32>,
    /// `None` puts every new file next to its original, or next to the archive that this is in.
    pub folder: Option<PathBuf>,
    pub ffmpeg: PathBuf,
}

/// Does what was chosen. Runs in the thread of the window, outside of any frame.
pub type OnStart = Arc<dyn Fn(MediaRequest) + Send + Sync>;

// ---- times ----

/// "83", "1:23", "1:23.5" or "1:02:03" in seconds. Nothing is written for the beginning or the end, which is `Some(None)`, and `None`
/// is what makes no sense.
fn read_time(text: &str) -> Option<Option<f64>> {
    const MOST: f64 = 1e7;
    let text = text.trim();
    if text.is_empty() {
        return Some(None);
    }
    let is_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let parts: Vec<&str> = whole.split(':').collect();
    if parts.len() > 3 || !is_digits(fraction) || !parts.iter().all(|part| !part.is_empty() && is_digits(part)) {
        return None;
    }
    let mut seconds = 0.0;
    for (i, part) in parts.iter().enumerate() {
        let part: f64 = part.parse().ok()?;
        if i > 0 && part >= 60.0 {
            return None;
        }
        seconds = seconds * 60.0 + part;
    }
    seconds += format!("0.{fraction}0").parse::<f64>().ok()?;
    (seconds <= MOST).then_some(Some(seconds))
}

/// "1:02:03.4" with this many digits at the end.
fn write_time(seconds: f64, digits: u32) -> String {
    let unit = 10u64.pow(digits);
    let all = (seconds.max(0.0) * unit as f64).round() as u64;
    let (whole, rest) = (all / unit, all % unit);
    let (hours, minutes, seconds) = (whole / 3600, whole / 60 % 60, whole % 60);
    let clock = if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") };
    format!("{clock}.{rest:0width$}", width = digits as usize)
}

/// What is written into a field: as exact as the player knows it, and no longer than it has to be.
fn time_for_field(seconds: Option<f64>) -> String {
    seconds.map_or(String::new(), |s| write_time(s, 3).trim_end_matches('0').trim_end_matches('.').to_string())
}

/// The shortest part, in seconds.
const SHORTEST: f64 = 0.1;

/// Whether a part is shorter than a tenth of a second, in which there may not be a single picture. Counted in whole milliseconds, because
/// 0.3 - 0.2 is not quite 0.1.
pub fn is_too_short(start: f64, end: f64) -> bool {
    let milliseconds = ((end - start) * 1000.0).round() as i64;
    milliseconds < 100
}

/// Nobody means a part that ends before it begins.
fn in_order(trim: Trim) -> Trim {
    match trim {
        (Some(start), Some(end)) if start > end => (Some(end), Some(start)),
        trim => trim,
    }
}

/// What of a part lies within a file of this length, and always something that can be cut. Whoever has marked it may not have known how long
/// the file is, such as another program for a mark near the end. What reaches the end, or nearly does, has none of its own.
fn within(trim: Trim, duration: f64) -> Trim {
    let end_of = |end: f64| Some(end.max(0.0)).filter(|end| *end < duration - 0.001);
    let (start, end) = (trim.0.map(|start| start.clamp(0.0, duration)), trim.1.and_then(end_of));
    let stop = end.unwrap_or(duration);
    if !is_too_short(start.unwrap_or(0.0), stop) {
        return (start, end);
    }
    // The last tenth of a second before that, or the first one if there is no room in front of it.
    let start = (stop - SHORTEST).max(0.0);
    (Some(start), end.and_then(|end| end_of(end.max(start + SHORTEST))))
}

// ---- the form ----

/// The longest GIF or WebP, in seconds.
const LONGEST: f64 = 60.0;

/// Why it cannot begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Problem {
    /// There is no ffmpeg, or it has not told yet what it can do.
    NoTool,
    Asking,
    NoEncoder,
    Start,
    End,
    Order,
    Beyond,
    TooShort,
    /// An animation is made of a single film only, because nobody can choose a part of several.
    Several,
    UnknownLength,
    TooLong,
}

impl Problem {
    fn is_about_time(self) -> bool {
        matches!(self, Problem::Start | Problem::End | Problem::Order | Problem::Beyond | Problem::TooShort)
    }

    fn text(self, kind: FormKind) -> Text {
        match self {
            Problem::NoTool => Text("먼저 위에서 FFmpeg를 받아 주세요.", "Get FFmpeg above first."),
            Problem::Asking => Text("FFmpeg를 확인하는 중…", "Checking FFmpeg…"),
            Problem::NoEncoder => Text("이 컴퓨터의 FFmpeg로는 이 형식을 만들 수 없습니다.", "The FFmpeg on this computer cannot make this format."),
            Problem::Start => Text("시작 시각은 83, 1:23.5, 1:02:03처럼 적어 주세요. 비워 두면 처음부터입니다.", "Write the start like 83, 1:23.5 or 1:02:03. Empty means from the beginning."),
            Problem::End => Text("끝 시각은 83, 1:23.5, 1:02:03처럼 적어 주세요. 비워 두면 끝까지입니다.", "Write the end like 83, 1:23.5 or 1:02:03. Empty means up to the end."),
            Problem::Order => Text("끝 시각은 시작 시각보다 뒤여야 합니다.", "The end has to be later than the start."),
            Problem::Beyond => Text("시작 시각이 파일의 길이를 넘습니다.", "The start is beyond the end of the file."),
            Problem::TooShort => Text("구간이 너무 짧습니다. 0.1초 이상 골라 주세요.", "The part is too short. Choose at least 0.1 seconds."),
            Problem::Several => Text("움짤은 한 번에 동영상 하나로만 만들 수 있습니다.", "Animations can only be made from one video at a time."),
            Problem::UnknownLength => Text("파일의 길이를 알 수 없습니다. 구간에 끝 시각을 적어 주세요. 움짤은 60초까지입니다.", "The length of the file is unknown. Enter where the part ends. Animations can have up to 60 seconds."),
            // There is no part to choose.
            Problem::TooLong if kind == FormKind::AnimatedGif => Text("움짤은 60초 이하만 만들 수 있습니다. MP4로 바꿔 주세요.", "Animations can have no more than 60 seconds. Choose MP4 instead."),
            Problem::TooLong => Text("움짤은 60초 이하 구간만 만들 수 있습니다. 구간을 골라 주세요.", "Animations can have no more than 60 seconds. Choose a part of the video."),
        }
    }
}

/// Where it is after that, or why it is not there.
type Outcome = Task<Result<PathBuf, String>>;
type Bring = Arc<dyn Fn(&Progress) -> Result<(), String> + Send + Sync>;
type Ask = Arc<dyn Fn(&Path, &Control) -> Option<EncoderSupport> + Send + Sync>;

/// What there is to work with.
enum Tool {
    /// Nobody has looked for it yet.
    Unsought,
    /// The disk is asked for it, and that may be a slow one.
    Finding(Task<Option<PathBuf>>),
    /// And why it could not be brought here.
    Missing(Option<String>),
    Bringing(Outcome, Arc<Progress>),
    Asking(PathBuf, Task<Option<EncoderSupport>>),
    Ready(PathBuf, EncoderSupport),
}

/// What reaches out of the form. Tests bring something else.
#[derive(Clone)]
struct Tools {
    find: Finder,
    bring: Bring,
    ask: Ask,
}

impl Tools {
    fn new(config: &Config, kind: FormKind) -> Tools {
        let chosen = config.ffmpeg_path.clone();
        let ask = if kind == FormKind::Audio { EncoderSupport::ask_with } else { EncoderSupport::ask_with_gpu };
        Tools { find: Arc::new(move || ffmpeg::find(chosen.as_deref())), bring: Arc::new(update::bring_ffmpeg), ask: Arc::new(ask) }
    }
}

pub struct MediaForm {
    input: MediaInput,
    config: Config,
    preset: Preset,
    details: Details,
    /// Only a part of it.
    is_part: bool,
    start: Edit,
    end: Edit,
    /// What was marked in the player, and how that is written in the two fields. It is more exact than anything written there, and the picture
    /// that it begins with would be missing otherwise. So it counts as long as nobody has written anything else.
    marked: [(Option<f64>, String); 2],
    /// Only a part of the pictures. It can be taken back here, but only the player can choose another one.
    crop: Option<FilmCrop>,
    fast: bool,
    /// What makes MP4 files is the graphics card, wherever it can.
    gpu: bool,
    /// Another one than that of the originals.
    folder: Option<PathBuf>,
    /// Answer of the folder dialog, which runs outside of any frame.
    picked: Rc<RefCell<Option<PathBuf>>>,
    tools: Tools,
    tool: Tool,
    /// Looks into a single file in the background so opening this window never waits for disk or ffmpeg.
    probe: Option<Task<ProbeInfo>>,
    /// Ends whatever still looks into the file or asks ffmpeg.
    stop: Arc<Control>,
    /// Height of everything between the heading and the buttons.
    content: f32,
}

/// Whoever closes the window does not wait for ffmpeg any more.
impl Drop for MediaForm {
    fn drop(&mut self) {
        self.stop.cancel();
        self.stop_bringing();
    }
}

const WIDTH: f32 = 500.0;
/// Experts have two things to choose next to each other. All of them below each other would be too high for small screens.
const WIDE: f32 = 680.0;
const COLUMN_GAP: f32 = 20.0;
const HEAD: f32 = 74.0;
const FOOT: f32 = 66.0;
/// What is said about them stands in front of the rows.
const LABEL: f32 = 82.0;
/// The sound of a film and the limit for its size share a row, and the second one has more to say.
const SOUND_WIDTH: f32 = 250.0;
const SOUND_GAP: f32 = 14.0;
const SIZE_LABEL: f32 = 62.0;
/// In front of the text of a check box.
const MARK: f32 = 27.0;
/// For a time.
const FIELD: f32 = 92.0;
/// The card about ffmpeg.
const CARD: f32 = 108.0;
const TILE: f32 = 48.0;
const ROW: f32 = 36.0;
const CHECK: f32 = 26.0;
/// Two lines that say what is wrong.
const SAID: f32 = 36.0;
const GAP: f32 = 8.0;
const WIDE_GAP: f32 = 14.0;


const CROP: Text = Text("화면 자르기", "Crop");
const FAST: Text = Text("화질 그대로 빠르게 (앞에 몇 초가 더 들어갈 수 있습니다)", "Fast, same quality (may add a few seconds at the start)");
const ON_GPU: Text = Text("하드웨어 가속 사용 (GPU)", "Use GPU acceleration");
const ORIGINALS_STAY: Text = Text("새 파일로 저장합니다. 원본은 그대로 둡니다.", "Saved as a new file. The original stays as it is.");

impl MediaForm {
    pub fn new(input: MediaInput, config: Config) -> MediaForm {
        let tools = Tools::new(&config, input.kind);
        MediaForm::with(input, config, tools)
    }

    fn with(input: MediaInput, config: Config, tools: Tools) -> MediaForm {
        let input = MediaInput { duration: input.duration.filter(|d| d.is_finite() && *d > 0.0), initial_trim: input.initial_trim.map(in_order), ..input };
        let own_ending = || input.sources.first().map(|source| names::extension(&source.name()));
        let wanted = input.initial_preset.filter(|preset| Preset::all(input.kind).contains(preset));
        let preset = wanted.unwrap_or_else(|| match input.kind {
            // A part of a song is most likely wanted as what the song is.
            FormKind::Audio if input.initial_trim.is_some() => Preset::like(&input.original_audio_ext.clone().or_else(own_ending).unwrap_or_default()),
            kind => Preset::all(kind)[0],
        });
        let (start, end) = input.initial_trim.unwrap_or_default();
        let marked = [start, end].map(|time| (time, time_for_field(time)));
        MediaForm {
            is_part: input.initial_trim.is_some() && can_trim(&input),
            start: Edit::new(&marked[0].1),
            end: Edit::new(&marked[1].1),
            marked,
            crop: input.initial_crop.filter(|crop| input.kind == FormKind::Video && input.sources.len() == 1 && crop.rect.inside().is_some()),
            input,
            config,
            preset,
            details: Details::of(preset),
            fast: false,
            gpu: true,
            folder: None,
            picked: Rc::default(),
            tool: Tool::Unsought,
            tools,
            probe: None,
            stop: Arc::default(),
            content: 0.0,
        }
    }

    fn probe_in_background(&mut self, waker: Waker) {
        if self.input.sources.len() == 1 {
            let (source, stop) = (self.input.sources[0].clone(), self.stop.clone());
            let look = move || {
                if stop.is_cancelled() {
                    return ProbeInfo::default();
                }
                encode::probe_source_with(&source, &stop)
            };
            self.probe = Some(Task::start(waker, look));
        }
    }

    fn bring(&mut self, waker: Waker) {
        let (Tools { find, bring, .. }, progress) = (self.tools.clone(), Arc::<Progress>::default());
        let own = progress.clone();
        let get = move || {
            // It may have come in the meantime.
            if let Some(path) = find() {
                return Ok(path);
            }
            bring(&own)?;
            find().ok_or_else(|| tr("받은 FFmpeg를 찾지 못했습니다.", "The downloaded FFmpeg could not be found.").into())
        };
        self.tool = Tool::Bringing(Task::start(waker, get), progress);
    }

    /// What it can make is only known to itself.
    fn ask(&mut self, path: PathBuf, waker: Waker) {
        let (ask, own, stop) = (self.tools.ask.clone(), path.clone(), self.stop.clone());
        self.tool = Tool::Asking(path, Task::start(waker, move || ask(&own, &stop)));
    }

    fn stop_bringing(&mut self) {
        if let Tool::Bringing(_, progress) = &self.tool {
            progress.stop.cancel();
            self.tool = Tool::Missing(None);
        }
    }

    /// Goes on with what has come. True if something is different now.
    fn update(&mut self, waker: Waker) -> bool {
        let mut changed = false;
        if let Some(info) = self.probe.as_ref().and_then(Task::poll) {
            self.probe = None;
            if let Ok(info) = info {
                if self.input.duration.is_none() {
                    self.input.duration = info.duration.filter(|d| d.is_finite() && *d > 0.0);
                    self.keep_marks_within();
                }
                self.input.can_fast_copy = info.can_fast_copy;
                changed = true;
            }
        }
        match &self.tool {
            Tool::Unsought => {
                let find = self.tools.find.clone();
                self.tool = Tool::Finding(Task::start(waker, move || find()));
            }
            Tool::Finding(task) => {
                if let Some(found) = task.poll() {
                    match found.ok().flatten() {
                        Some(path) => self.ask(path, waker),
                        None => self.tool = Tool::Missing(None),
                    }
                    changed = true;
                }
            }
            Tool::Asking(path, task) => {
                if let Some(answer) = task.poll() {
                    // If it does not answer, the work itself can tell more about it than this form.
                    let support = answer.ok().flatten().unwrap_or(EncoderSupport::ALL);
                    self.tool = Tool::Ready(path.clone(), support);
                    let kind = self.input.kind;
                    let is_possible = |preset: &Preset| support.lacks(*preset, kind).is_none();
                    if !is_possible(&self.preset) {
                        if let Some(other) = Preset::all(kind).iter().find(|preset| is_possible(preset)) {
                            self.choose(*other);
                        }
                    }
                    changed = true;
                }
            }
            Tool::Bringing(task, _) => {
                if let Some(result) = task.poll() {
                    match result.unwrap_or_else(|_| Err(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into())) {
                        Ok(path) => self.ask(path, waker),
                        Err(reason) => self.tool = Tool::Missing(Some(reason)),
                    }
                    changed = true;
                }
            }
            _ => {}
        }
        changed
    }

    /// What was marked before anybody knew how long the file is may be beyond its end. Nobody has to put that right by hand, but what somebody
    /// has written here in the meantime stays as it is. Also done while all of the file is chosen, because that may change.
    fn keep_marks_within(&mut self) {
        let [(start, shown_start), (end, shown_end)] = &self.marked;
        let Some(duration) = self.input.duration else { return };
        if self.start.text() != *shown_start || self.end.text() != *shown_end {
            return;
        }
        let trim = (*start, *end);
        let (start, end) = within(trim, duration);
        if (start, end) != trim {
            self.marked = [start, end].map(|time| (time, time_for_field(time)));
            self.start.set(&self.marked[0].1);
            self.end.set(&self.marked[1].1);
        }
    }

    fn choose(&mut self, preset: Preset) {
        self.preset = preset;
        self.details = Details::of(preset);
    }

    /// Beginners get what the preset says, whatever has been chosen in the other view before. They could not see it.
    fn details(&self) -> Details {
        if !self.config.expert {
            return Details::of(self.preset);
        }
        let codec = if self.has_hevc() { self.details.codec } else { VideoCodec::H264 };
        Details { codec, ..self.details }
    }

    /// As long as ffmpeg has not told anything else.
    fn has_hevc(&self) -> bool {
        if let Tool::Ready(_, support) = &self.tool { support.libx265 } else { true }
    }

    fn lacks(&self, preset: Preset) -> Option<&'static str> {
        if let Tool::Ready(_, support) = &self.tool { support.lacks(preset, self.input.kind) } else { None }
    }

    /// The part that is wanted, or what is wrong with it. Whatever reaches the beginning or the end anyway is left out.
    fn trim(&self) -> Result<Option<Trim>, Problem> {
        if !self.is_part {
            return Ok(None);
        }
        let [marked_start, marked_end] = &self.marked;
        let time = |field: &Edit, (marked, shown): &(Option<f64>, String)| {
            let text = field.text();
            if text == *shown { Some(*marked) } else { read_time(&text) }
        };
        let start = time(&self.start, marked_start).ok_or(Problem::Start)?;
        let end = time(&self.end, marked_end).ok_or(Problem::End)?;
        let duration = self.input.duration;
        if end.is_some_and(|end| start.unwrap_or(0.0) >= end) {
            return Err(Problem::Order);
        }
        if start.zip(duration).is_some_and(|(start, duration)| start >= duration) {
            return Err(Problem::Beyond);
        }
        let trim = (start.filter(|s| *s > 0.0), end.filter(|end| duration.is_none_or(|duration| *end < duration)));
        if trim == (None, None) {
            return Ok(None);
        }
        // The file may end before the part has been long enough.
        if trim.1.or(duration).is_some_and(|end| is_too_short(trim.0.unwrap_or(0.0), end)) {
            return Err(Problem::TooShort);
        }
        Ok(Some(trim))
    }

    /// In seconds, as far as that is known.
    fn length(&self) -> Option<f64> {
        let (start, end) = self.trim().ok()?.unwrap_or_default();
        Some(end.or(self.input.duration)? - start.unwrap_or(0.0))
    }

    /// Whether the check box for cutting without encoding is there.
    fn offers_fast(&self) -> bool {
        self.may_offer_fast() && self.preset == Preset::Mp4 && self.details().codec == VideoCodec::H264 && self.why_no_fast().is_none()
    }

    /// Why nothing can be copied, although this film could be.
    fn why_no_fast(&self) -> Option<Text> {
        if self.crop.is_some() {
            Some(Text("화면을 자르려면 새로 인코딩해야 합니다", "Cropping needs encoding"))
        } else if self.details().target_mb.is_some() {
            // Nobody knows how large it would be.
            Some(Text("용량 상한을 맞추려면 새로 인코딩해야 합니다", "A max size needs encoding"))
        } else {
            None
        }
    }

    /// Whether the check box for the graphics card is there. It may say that it cannot be used just now.
    fn offers_gpu(&self) -> bool {
        self.preset.is_film() && self.has_gpu(self.details().codec)
    }

    /// With another preset or codec it might be.
    fn may_offer_gpu(&self) -> bool {
        let can_be_hevc = self.config.expert && self.has_hevc();
        self.input.kind != FormKind::Audio && (self.has_gpu(VideoCodec::H264) || can_be_hevc && self.has_gpu(VideoCodec::Hevc))
    }

    fn has_gpu(&self, codec: VideoCodec) -> bool {
        matches!(&self.tool, Tool::Ready(_, support) if support.has_gpu(codec))
    }

    /// Why the graphics card has nothing to do, although there is one.
    fn why_no_gpu(&self) -> Option<Text> {
        if self.is_fast() {
            Some(Text("그대로 복사하므로 필요 없습니다", "Not needed, nothing is encoded"))
        } else if self.details().target_mb.is_some() {
            Some(Text("용량 상한은 CPU로만 맞출 수 있습니다", "Only the CPU can meet a max size"))
        } else {
            None
        }
    }

    fn is_on_gpu(&self) -> bool {
        self.gpu && self.offers_gpu() && self.why_no_gpu().is_none()
    }

    /// Experts have the check boxes next to each other, because small screens have no room for another row.
    fn check_rows(&self) -> f32 {
        let (fast, gpu) = (self.may_offer_fast() as u8, self.may_offer_gpu() as u8);
        if self.config.expert { fast.max(gpu) as f32 } else { (fast + gpu) as f32 }
    }

    /// With another preset or codec it might be. What cannot be used anyway has no room next to the card about ffmpeg on small screens.
    fn may_offer_fast(&self) -> bool {
        self.is_part && self.input.kind == FormKind::Video && self.input.can_fast_copy && !(self.has_crop_row() && self.needs_tool())
    }

    /// Experts have it next to the length instead, because small screens have no room for another row.
    fn has_crop_row(&self) -> bool {
        self.crop.is_some() && !self.config.expert
    }

    /// How large the chosen part of the pictures becomes, before any limit for its size.
    fn cropped_size(&self) -> Option<(u32, u32)> {
        self.crop.map(|crop| encode::cropped_size(crop.shown, crop.rect, !self.preset.is_animation()))
    }

    fn is_fast(&self) -> bool {
        self.fast && self.offers_fast()
    }

    fn problem(&self) -> Option<Problem> {
        // These can be answered while ffmpeg is still on its way.
        if let Err(problem) = self.trim() {
            return Some(problem);
        }
        if self.preset.is_animation() {
            let is_gif = self.input.kind == FormKind::AnimatedGif;
            match self.length() {
                _ if self.input.sources.len() > 1 && !is_gif => return Some(Problem::Several),
                // A little more than nothing, because 143.4 - 83.4 is not quite 60, and what was marked is only shown in milliseconds.
                Some(length) if length > LONGEST + 0.0015 => return Some(Problem::TooLong),
                None if !is_gif => return Some(Problem::UnknownLength),
                _ => {}
            }
        }
        match &self.tool {
            Tool::Missing(_) | Tool::Bringing(..) => Some(Problem::NoTool),
            Tool::Unsought | Tool::Finding(_) | Tool::Asking(..) => Some(Problem::Asking),
            Tool::Ready(..) => self.lacks(self.preset).map(|_| Problem::NoEncoder),
        }
    }

    /// What is to be done. Nothing as long as something is wrong.
    pub fn request(&self) -> Option<MediaRequest> {
        let (None, Tool::Ready(ffmpeg, _), Ok(trim)) = (self.problem(), &self.tool, self.trim()) else { return None };
        if self.input.sources.is_empty() {
            return None;
        }
        let (chosen, plain) = (self.details(), Details::of(self.preset));
        let mut details = match self.preset {
            // Nobody sees what was chosen before that, and it would keep the pictures from being copied. Only the sound can be left out.
            _ if self.is_fast() => Details { mute: chosen.mute, ..plain },
            preset if preset.is_film() => Details { mono: false, sample_rate: None, ..chosen },
            preset if preset.is_animation() => Details { quality: chosen.quality, fps: chosen.fps, max_width: chosen.max_width, loop_once: chosen.loop_once, ..plain },
            // It always has the same number of samples.
            preset if preset.is_opus() => Details { audio_kbps: chosen.audio_kbps, mono: chosen.mono, ..plain },
            _ => Details { audio_kbps: chosen.audio_kbps, mono: chosen.mono, sample_rate: chosen.sample_rate, ..plain },
        };
        if self.preset == Preset::Mp4Small {
            // That is what its name promises.
            details.max_height = details.max_height.or(Some(1080));
        }
        Some(MediaRequest {
            sources: self.input.sources.clone(),
            kind: self.input.kind,
            duration: self.input.duration,
            preset: self.preset,
            codec: details.codec,
            quality: details.quality,
            max_height: details.max_height,
            max_fps: details.max_fps,
            mute: details.mute,
            audio_kbps: details.audio_kbps,
            mono: details.mono,
            sample_rate: details.sample_rate,
            trim,
            crop: self.crop.map(|crop| crop.rect).filter(|_| self.preset.is_film() || self.preset.is_animation()),
            fast_copy: self.is_fast(),
            fps: details.fps,
            max_width: details.max_width,
            loop_once: details.loop_once,
            hw_encode: self.is_on_gpu(),
            target_mb: details.target_mb,
            folder: self.folder.clone(),
            ffmpeg: ffmpeg.clone(),
        })
    }

    /// Width and height that it needs. Choosing another preset changes nothing about that, so that the buttons stay where they are.
    pub fn size(&self) -> (f32, f32) {
        let mut rows = 4.0;
        if self.needs_tool() {
            rows += CARD + WIDE_GAP;
        }
        let tiles = Preset::rows(self.input.kind).len() as f32;
        rows += tiles * TILE + (tiles - 1.0) * GAP + WIDE_GAP;
        if can_trim(&self.input) {
            rows += ROW + GAP;
            if self.is_part {
                rows += ROW + GAP;
            }
        }
        if self.has_crop_row() {
            rows += ROW + GAP;
        }
        rows += self.check_rows() * (CHECK + GAP);
        rows += self.detail_rows() * (ROW + GAP);
        rows += ROW + GAP + SAID + 4.0;
        (if self.config.expert { WIDE } else { WIDTH }, HEAD + rows + FOOT)
    }

    fn detail_rows(&self) -> f32 {
        match self.input.kind {
            // They have to get ffmpeg first, and there is no room for both on small screens.
            _ if !self.config.expert || self.needs_tool() => 0.0,
            FormKind::Audio => 2.0,
            _ => 3.0,
        }
    }

    /// Not while somebody is still looking for it. Most of the time it is there, and the window would only get higher for a moment.
    fn needs_tool(&self) -> bool {
        matches!(self.tool, Tool::Missing(_) | Tool::Bringing(..))
    }

    /// Draws the form. `Some` when the user has decided: with a request, or without after "cancel".
    pub fn body(&mut self, ui: &mut Ui, card: Rect, waker: Waker) -> Option<Option<MediaRequest>> {
        let (c, t) = (ui.c, ui.t);
        // Unlike other folders, this one is not remembered.
        if let Some(folder) = self.picked.take() {
            self.folder = Some(folder);
        }
        ui.s.animating |= self.update(waker);
        let mut head = card.inset_xy(24.0, 20.0);
        // Below the buttons of the window.
        let switch = Rect::new(head.right() - 176.0, card.y + 29.0, 176.0, 30.0);
        let before = self.config.expert;
        options::mode(ui, switch, &mut self.config.expert);
        let expert = self.config.expert;
        if expert != before {
            write_down(|c| c.expert = expert);
            ui.s.animating = true;
        }
        head.w -= switch.w + 16.0;
        let title = match self.input.kind {
            FormKind::Video => tr("동영상 변환", "Convert video"),
            FormKind::Audio => tr("음악 변환", "Convert music"),
            FormKind::AnimatedGif => tr("움직이는 GIF 변환", "Convert animated GIF"),
        };
        c.text(head.cut_top(24.0, 2.0), title, HEADING, Align::Left, t.text);
        let first = self.input.sources.first().map(MediaSource::name).unwrap_or_default();
        let count = self.input.sources.len();
        let what = if count > 1 { trf!("{first} 외 {}개", "{first} and {} more", count - 1) } else { first };
        c.text(head.cut_top(18.0, 0.0), &what, SMALL, Align::Left, t.dim);

        let view = Rect::new(card.x + 1.0, card.y + HEAD, card.w - 2.0, card.h - HEAD - FOOT);
        let mut enter = false;
        self.content = ui.scroll_area("media-rows", view, self.content, |ui, rows| {
            let mut body = rows.inset_xy(23.0, 4.0);
            enter = self.rows(ui, &mut body, waker);
            body.y + 4.0
        });

        let mut row = Rect::new(card.x + 24.0, card.bottom() - 54.0, card.w - 48.0, 38.0);
        let is_possible = self.problem().is_none();
        let (label, look) = (tr("변환하기", "Convert"), if is_possible { Look::Primary } else { Look::Normal });
        let place = row.cut_right(ui.button_width(label, false).max(92.0), 8.0);
        let go = if is_possible {
            ui.button("media-go", place, None, label, look)
        } else {
            c.fill(place, ui.style.control, t.text.fade(0.055));
            c.text(place, label, STRONG, Align::Center, t.faint);
            false
        };
        let cancel = ui.button("media-cancel", row.cut_right(76.0, 0.0), None, tr("취소", "Cancel"), Look::Normal);
        // Only now, because Enter belongs to the button that has the keyboard.
        if cancel || ui.key(VK_ESCAPE) {
            Some(None)
        } else if go || enter || ui.key(VK_RETURN) {
            self.request().map(Some)
        } else {
            None
        }
    }

    /// Everything between the heading and the buttons. True when Enter was pressed in a field.
    fn rows(&mut self, ui: &mut Ui, body: &mut Rect, waker: Waker) -> bool {
        if self.needs_tool() {
            self.tool_card(ui, body.cut_top(CARD, WIDE_GAP), waker);
        }
        self.presets(ui, body);
        // Whoever takes the crop back in this frame still sees its row until the next one.
        let has_crop_row = self.has_crop_row();
        let enter = can_trim(&self.input) && self.part(ui, body);
        if has_crop_row {
            let row = labelled(ui, body.cut_top(ROW, GAP), CROP.get());
            self.chosen_crop(ui, row, false);
        }
        self.checks(ui, body);
        let details = self.detail_rows() * (ROW + GAP);
        if details > 0.0 {
            self.detail(ui, *body);
            body.y += details;
        }
        self.place(ui, body.cut_top(ROW, GAP));
        let row = body.cut_top(SAID, 0.0);
        let (said, color) = match self.problem() {
            Some(problem @ (Problem::NoTool | Problem::Asking)) => (problem.text(self.input.kind), ui.t.dim),
            Some(problem) => (problem.text(self.input.kind), ui.t.danger),
            None => (ORIGINALS_STAY, ui.t.dim),
        };
        ui.c.paragraph(row, said.get(), SMALL, Align::Left, color, 17.0, 2);
        enter
    }

    /// Tells what ffmpeg is good for, and brings it here.
    fn tool_card(&mut self, ui: &mut Ui, card: Rect, waker: Waker) {
        const SOURCE: Text = Text("공식 출처 ffmpeg.org", "Official source: ffmpeg.org");
        let (c, t, style) = (ui.c, ui.t, ui.style);
        c.fill(card, style.panel, t.tint);
        let mut body = card.inset_xy(16.0, 13.0);
        let badge = Rect { h: 32.0, ..body.cut_left(32.0, 12.0) };
        let is_failed = matches!(&self.tool, Tool::Missing(Some(_)));
        c.icon(badge, if is_failed { icon::WARNING } else { icon::DOWNLOAD }, 20.0, if is_failed { t.warn } else { t.accent });
        if let Tool::Bringing(_, progress) = &self.tool {
            let (done, whole) = (progress.done.load(Ordering::Relaxed), progress.whole.load(Ordering::Relaxed));
            let mut row = body.cut_top(34.0, 8.0);
            let stop = ui.button("media-tool-stop", row.cut_right(76.0, 12.0), None, tr("그만두기", "Stop"), Look::Normal);
            c.text(row, tr("FFmpeg를 받는 중입니다", "Downloading FFmpeg"), STRONG, Align::Left, t.text);
            let line = body.cut_top(5.0, 7.0);
            c.fill(line, 2.5, t.text.fade(0.12));
            let part = if whole > 0 { (done as f32 / whole as f32).min(1.0) } else { 0.0 };
            let filled = Rect { w: (line.w * part).max(5.0), ..line };
            style.blend(c, filled, 2.5, (line.x, 0.0), (line.right(), 0.0), [t.glow1, t.glow2], t.accent);
            let said = match done {
                0 => tr("연결하는 중…", "Connecting…").to_string(),
                done if done < whole => format!("{} / {}", format_size(done), format_size(whole)),
                _ => tr("압축을 푸는 중…", "Unpacking…").to_string(),
            };
            c.text(body.cut_top(18.0, 0.0), &said, SMALL.tabular(), Align::Left, t.dim);
            // Nobody else tells when some more of it has come.
            ui.wake_in(0.1);
            if stop {
                self.stop_bringing();
                ui.s.animating = true;
            }
            return;
        }
        let mut upper = body.cut_top(58.0, 4.0);
        let label = if is_failed { tr("다시 받기", "Try again") } else { tr("받기", "Download") };
        let width = ui.button_width(label, true);
        let get = ui.button("media-tool", upper.cut_right(width, 12.0).center(width, 36.0), Some(icon::DOWNLOAD), label, Look::Primary);
        let (title, text) = match &self.tool {
            Tool::Missing(Some(reason)) => (tr("FFmpeg를 받지 못했습니다", "Could not download FFmpeg"), reason.as_str()),
            _ => (tr("변환하려면 FFmpeg가 필요합니다", "FFmpeg is needed to convert"), TOOL_IS.get()),
        };
        c.text(upper.cut_top(22.0, 2.0), title, STRONG, Align::Left, t.text);
        c.paragraph(upper, text, SMALL, Align::Left, t.dim, 17.0, 2);
        let mut line = body.cut_top(20.0, 0.0);
        if ui.link("media-tool-source", line.x, line.y, line.h, SOURCE.get(), SMALL) {
            ui.later(|_| shell::open_address(update::FFMPEG_PAGE));
        }
        line.cut_left(c.text_width(SOURCE.get(), SMALL), 8.0);
        c.text(line, &format!("·  {}", update::about_ffmpeg()), SMALL, Align::Left, t.dim);
        if get {
            self.bring(waker);
            ui.s.animating = true;
        }
    }

    fn presets(&mut self, ui: &mut Ui, body: &mut Rect) {
        let mut rest = Preset::all(self.input.kind);
        for count in Preset::rows(self.input.kind) {
            let (some, others) = rest.split_at(*count);
            rest = others;
            let mut row = body.cut_top(TILE, if rest.is_empty() { WIDE_GAP } else { GAP });
            let width = tile_width(row.w, *count);
            for preset in some {
                if self.tile(ui, row.cut_left(width, GAP), *preset) && self.preset != *preset {
                    self.choose(*preset);
                    ui.s.animating = true;
                }
            }
        }
    }

    /// True when it was clicked, which is only possible if ffmpeg can make it.
    fn tile(&self, ui: &mut Ui, rect: Rect, preset: Preset) -> bool {
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let own = id(("media-preset", preset as u8));
        let (title, detail) = preset.texts();
        let mut lines = rect.inset_xy(12.0, 5.0);
        if let Some(encoder) = self.lacks(preset) {
            c.border(rect, style.control, t.line, style.edge(c));
            c.text(lines.cut_top(20.0, 0.0), title.get(), STRONG, Align::Left, t.faint);
            c.text(lines, NOT_POSSIBLE.get(), SMALL, Align::Left, t.faint);
            ui.tip(own, rect, ui.is_over(rect), &trf!("이 FFmpeg에는 {encoder} 인코더가 없습니다", "This FFmpeg has no {encoder} encoder"));
            return false;
        }
        let touch = ui.touch(own, rect);
        let (_, by_key) = ui.focusable(own, rect, style.control);
        let hover = ui.glide(own, touch.hovered as u8 as f32, 0.14);
        let lit = ui.glide(own ^ 1, (self.preset == preset) as u8 as f32, 0.16);
        if touch.hovered {
            ui.s.cursor = Cursor::Hand;
        }
        c.fill(rect, style.control, t.raised.fade(1.0 - lit));
        c.fill(rect, style.control, t.tint.fade(lit));
        c.fill(rect, style.control, t.hover.fade(hover));
        c.border(rect, style.control, t.raised_line.mix(t.accent, lit), style.edge(c) + 0.5 * lit);
        c.text(lines.cut_top(20.0, 0.0), title.get(), STRONG, Align::Left, t.text);
        c.text(lines, detail.get(), SMALL, Align::Left, t.dim);
        touch.clicked || by_key
    }

    /// Which part of it is wanted. True when Enter was pressed.
    fn part(&mut self, ui: &mut Ui, body: &mut Rect) -> bool {
        let (c, t) = (ui.c, ui.t);
        let problem = self.problem();
        let mut row = labelled(ui, body.cut_top(ROW, GAP), tr("구간", "Part"));
        let mut at = self.is_part as usize;
        if ui.segments("media-part", row.cut_left(200.0, 14.0), &[tr("전체", "All of it"), tr("일부만", "Only a part")], &mut at) {
            self.is_part = at == 1;
            if self.is_part {
                ui.s.focus = Some(id("media-start"));
            }
        }
        if let Some(length) = self.length() {
            let length = write_time(length, 1);
            let color = if problem == Some(Problem::TooLong) { t.danger } else { t.dim };
            let length = trf!("길이 {length}", "Length {length}");
            c.text(row.cut_left(c.text_width(&length, BODY.tabular()).min(row.w), 20.0), &length, BODY.tabular(), Align::Left, color);
        }
        if !self.has_crop_row() {
            self.chosen_crop(ui, row, true);
        }
        if !self.is_part {
            return false;
        }
        let mut row = labelled(ui, body.cut_top(ROW, GAP), tr("시작", "Start"));
        let (_, first) = ui.field("media-start", row.cut_left(FIELD, 14.0), &mut self.start, None, tr("처음", "Beginning"), false);
        let label = tr("끝", "End");
        c.text(row.cut_left(c.text_width(label, BODY), 10.0), label, BODY, Align::Left, t.dim);
        let (_, second) = ui.field("media-end", row.cut_left(FIELD, 12.0), &mut self.end, None, tr("끝까지", "End"), false);
        // What exactly is written above the buttons.
        if self.trim().is_err_and(Problem::is_about_time) {
            c.icon(row.cut_left(15.0, 6.0), icon::WARNING, 13.0, t.danger);
            c.text(row, tr("확인해 주세요", "Please check"), SMALL, Align::Left, t.danger);
        } else {
            let short = c.text_width(KEYS.get(), SMALL) > row.w;
            c.text(row, if short { KEYS_SHORT } else { KEYS }.get(), SMALL, Align::Left, t.faint);
            ui.tip(id("media-keys"), row, ui.is_over(row), KEYS_ARE.get());
        }
        first || second
    }

    /// How large the part of the pictures is that was chosen in the player, and a button that takes all of them again. Nothing if there is none.
    fn chosen_crop(&mut self, ui: &mut Ui, mut row: Rect, is_named: bool) {
        let Some((width, height)) = self.cropped_size() else { return };
        let (c, t) = (ui.c, ui.t);
        let is_seen = self.preset.is_film() || self.preset.is_animation();
        let size = format!("{width}×{height}");
        let said = if is_named { format!("{}: {size}", CROP.get()) } else { size };
        let place = row.cut_left(c.text_width(&said, BODY.tabular()).min(row.w - 40.0), 6.0);
        c.text(place, &said, BODY.tabular(), Align::Left, if is_seen { t.text } else { t.faint });
        if !is_seen {
            ui.tip(id("media-crop"), place, ui.is_over(place), tr("소리만 저장할 때는 쓰지 않습니다", "Not used when only the sound is saved"));
        }
        if ui.icon_button("media-crop-reset", row.cut_left(34.0, 0.0), icon::CANCEL, tr("화면 전체로 되돌리기", "Use the whole picture"), true) {
            self.crop = None;
            ui.s.animating = true;
        }
    }

    /// The two ways to be faster. Their rows stay empty where a preset has nothing to do with them, so that nothing moves.
    fn checks(&mut self, ui: &mut Ui, body: &mut Rect) {
        let (has_fast, has_gpu) = (self.may_offer_fast(), self.may_offer_gpu());
        let mut row = Rect::default();
        if has_fast {
            row = body.cut_top(CHECK, GAP);
            let own = row.cut_left(MARK + ui.c.text_width(FAST.get(), BODY), COLUMN_GAP);
            if self.offers_fast() {
                ui.checkbox("media-fast", own, FAST.get(), &mut self.fast);
            } else if let Some(reason) = self.why_no_fast().filter(|_| self.preset == Preset::Mp4) {
                no_checkbox(ui, "media-fast", own, FAST, reason);
            }
        }
        if !has_gpu {
            return;
        }
        if !has_fast || !self.config.expert {
            row = body.cut_top(CHECK, GAP);
        }
        if self.offers_gpu() {
            match self.why_no_gpu() {
                Some(reason) => no_checkbox(ui, "media-gpu", row, ON_GPU, reason),
                None => _ = ui.checkbox("media-gpu", row, ON_GPU.get(), &mut self.gpu),
            }
        }
    }

    /// Rows for experts.
    fn detail(&mut self, ui: &mut Ui, mut body: Rect) {
        const QUALITIES: [Quality; 4] = [Quality::Best, Quality::Good, Quality::Usual, Quality::Small];
        const HEIGHTS: [Option<u32>; 4] = [None, Some(1080), Some(720), Some(480)];
        const MOST_FPS: [Option<u32>; 4] = [None, Some(60), Some(30), Some(24)];
        /// Of a film, which may also have none.
        const SOUNDS: [Option<u32>; 4] = [None, Some(128), Some(192), Some(320)];
        const RATES: [u32; 5] = [96, 128, 192, 256, 320];
        const SAMPLES: [Option<u32>; 3] = [None, Some(44_100), Some(48_000)];
        const SPEEDS: [u32; 5] = [10, 15, 20, 24, 30];
        const WIDTHS: [Option<u32>; 5] = [None, Some(1080), Some(720), Some(480), Some(360)];
        const MOST_SIZES: [Option<u32>; 5] = [None, Some(10), Some(25), Some(50), Some(100)];
        let (preset, is_fast, has_hevc) = (self.preset, self.is_fast(), self.has_hevc());
        let mut next = || body.cut_top(ROW, GAP);
        let details = &mut self.details;
        if is_fast {
            ui.c.text(next(), tr("화질과 해상도는 원본 그대로입니다.", "Quality and resolution stay as they are."), BODY, Align::Left, ui.t.dim);
            let row = labelled(ui, next(), SOUND.get());
            pick(ui, "media-mute", row, &texts(FAST_SOUND_NAMES), &[false, true], &mut details.mute);
            return;
        }
        if preset.is_film() {
            let [left, right] = halves(next());
            let row = labelled(ui, left, CODEC.get());
            if has_hevc {
                pick(ui, "media-codec", row, &CODEC_NAMES, &[VideoCodec::H264, VideoCodec::Hevc], &mut details.codec);
            } else {
                only_h264(ui, row);
            }
            if details.target_mb.is_some() {
                let row = labelled(ui, right, QUALITY.get());
                fixed(ui, row, BY_SIZE.get());
            } else {
                quality(ui, right, &QUALITIES, &mut details.quality);
            }
            let [left, right] = halves(next());
            let row = labelled(ui, left, RESOLUTION.get());
            // The smaller one never has more than 1080 lines, so there is nothing else to choose either.
            let from = (preset == Preset::Mp4Small) as usize;
            pick(ui, "media-height", row, &texts(HEIGHT_NAMES)[from..], &HEIGHTS[from..], &mut details.max_height);
            let row = labelled(ui, right, FPS_LIMIT.get());
            pick(ui, "media-most-fps", row, &texts(MOST_FPS_NAMES), &MOST_FPS, &mut details.max_fps);
            // There is nothing to be heard in a GIF.
            let mut last = next();
            if self.input.kind == FormKind::Video {
                let row = labelled(ui, last.cut_left(SOUND_WIDTH, SOUND_GAP), SOUND.get());
                let mut sound = (!details.mute).then_some(details.audio_kbps);
                pick(ui, "media-sound", row, &texts(SOUND_NAMES), &SOUNDS, &mut sound);
                (details.mute, details.audio_kbps) = (sound.is_none(), sound.unwrap_or(details.audio_kbps));
                ui.c.text(last.cut_left(SIZE_LABEL, 0.0), SIZE_LIMIT.get(), BODY, Align::Left, ui.t.dim);
            } else {
                last = labelled(ui, last, SIZE_LIMIT.get());
            }
            pick(ui, "media-size", last, &texts(SIZE_NAMES), &MOST_SIZES, &mut details.target_mb);
        } else if preset.is_animation() {
            let [left, right] = halves(next());
            quality(ui, left, &QUALITIES, &mut details.quality);
            let row = labelled(ui, right, LOOP.get());
            pick(ui, "media-loop", row, &texts(LOOP_NAMES), &[false, true], &mut details.loop_once);
            let row = labelled(ui, next(), SPEED.get());
            pick(ui, "media-fps", row, &["10", "15", "20", "24", "30"], &SPEEDS, &mut details.fps);
            let row = labelled(ui, next(), WIDTH_LIMIT.get());
            pick(ui, "media-width", row, &texts(WIDTH_NAMES), &WIDTHS, &mut details.max_width);
        } else {
            if preset.has_bitrate() {
                let row = labelled(ui, next(), BITRATE.get());
                pick(ui, "media-rate", row, &["96k", "128k", "192k", "256k", "320k"], &RATES, &mut details.audio_kbps);
            }
            let [left, right] = halves(next());
            let row = labelled(ui, left, CHANNELS.get());
            pick(ui, "media-channels", row, &texts(CHANNEL_NAMES), &[false, true], &mut details.mono);
            let row = labelled(ui, right, SAMPLING.get());
            if preset.is_opus() {
                fixed(ui, row, ALWAYS_48.get());
            } else {
                pick(ui, "media-samples", row, &texts(SAMPLE_NAMES), &SAMPLES, &mut details.sample_rate);
            }
        }
    }
    /// The folder that is written there. The original of a file in an archive lies in no folder that anybody could mean, so that of the archive
    /// is told by its name. `None` for the folder of the original.
    fn shown_folder(&self) -> Option<&Path> {
        let beside = || self.input.sources.first().filter(|source| matches!(source, MediaSource::Archive(_))).and_then(MediaSource::folder);
        self.folder.as_deref().or_else(beside)
    }

    /// Where the new files go.
    fn place(&mut self, ui: &mut Ui, row: Rect) {
        let mut row = labelled(ui, row, tr("저장할 곳", "Save in"));
        let label = tr("바꾸기…", "Change…");
        if ui.button("media-folder", row.cut_right(ui.button_width(label, false), 8.0), None, label, Look::Normal) {
            let beside = self.input.sources.first().and_then(MediaSource::folder).map(Path::to_path_buf);
            let (picked, folder) = (self.picked.clone(), self.folder.clone().or(beside));
            ui.later(move |hwnd| *picked.borrow_mut() = shell::pick_folder(hwnd, tr("변환한 파일을 저장할 폴더", "Folder for the converted files"), folder.as_deref()));
        }
        if self.folder.is_some() && ui.icon_button("media-folder-reset", row.cut_right(34.0, 8.0), icon::CANCEL, tr("원본과 같은 폴더로", "Same folder as the original"), true) {
            self.folder = None;
        }
        let path = self.shown_folder().map(|folder| folder.to_string_lossy().into_owned());
        ui.c.text(row, path.as_deref().unwrap_or(tr("원본과 같은 폴더", "Same folder as the original")), BODY, Align::Left, ui.t.text);
        if let Some(path) = path.filter(|path| ui.c.text_width(path, BODY) > row.w) {
            ui.tip(id("media-folder-path"), row, ui.is_over(row), &path);
        }
    }
}

const TOOL_IS: Text = Text("동영상과 음악을 바꾸는 무료 프로그램입니다. 한 번만 받으면 됩니다.", "A free program that converts videos and music. It only has to be downloaded once.");
/// How a part is found in the player, in as much room as there is behind the fields.
const KEYS: Text = Text("플레이어에서 [ ] · Ctrl+←/→ · Ctrl+G로 맞추기", "In the player: [ ] · Ctrl+←/→ · Ctrl+G");
const KEYS_SHORT: Text = Text("플레이어에선 [ ] 키", "In the player: [ ]");
const KEYS_ARE: Text = Text("플레이어에서 [와 ]로 시작과 끝을 표시할 수 있습니다. Ctrl+←/→와 Ctrl+G로 위치를 맞추세요.", "Mark the start and the end with [ and ] in the player. Ctrl+←/→ and Ctrl+G find the right place.");

const CODEC: Text = Text("코덱", "Codec");
const QUALITY: Text = Text("품질", "Quality");
const RESOLUTION: Text = Text("해상도 상한", "Resolution");
const FPS_LIMIT: Text = Text("프레임 상한", "Max fps");
const SOUND: Text = Text("소리", "Sound");
const LOOP: Text = Text("반복", "Loop");
const SPEED: Text = Text("초당 프레임", "Frames/s");
const WIDTH_LIMIT: Text = Text("가로 상한", "Width");
const BITRATE: Text = Text("음질", "Sound");
const CHANNELS: Text = Text("채널", "Channels");
const SAMPLING: Text = Text("샘플레이트", "Sampling");
const SIZE_LIMIT: Text = Text("용량 상한", "Max size");
const BY_SIZE: Text = Text("용량 상한에 맞춤", "Set by the max size");
const ALWAYS_48: Text = Text("항상 48 kHz", "Always 48 kHz");

const ORIGINAL: Text = Text("원본", "Source");
const CODEC_NAMES: [&str; 2] = ["H.264", "HEVC (H.265)"];
const QUALITY_NAMES: [Text; 4] = [Text("최고", "Best"), Text("좋게", "Good"), Text("보통", "Normal"), Text("작게", "Small")];
const HEIGHT_NAMES: [Text; 4] = [ORIGINAL, Text::same("1080p"), Text::same("720p"), Text::same("480p")];
const MOST_FPS_NAMES: [Text; 4] = [ORIGINAL, Text::same("60"), Text::same("30"), Text::same("24")];
const SOUND_NAMES: [Text; 4] = [Text("없음", "None"), Text::same("128k"), Text::same("192k"), Text::same("320k")];
const FAST_SOUND_NAMES: [Text; 2] = [Text("원본 그대로", "As it is"), Text("없음", "None")];
const WIDTH_NAMES: [Text; 5] = [ORIGINAL, Text::same("1080"), Text::same("720"), Text::same("480"), Text::same("360")];
const LOOP_NAMES: [Text; 2] = [Text("무한 반복", "Forever"), Text("1회만", "Once")];
const CHANNEL_NAMES: [Text; 2] = [ORIGINAL, Text("모노", "Mono")];
const SIZE_NAMES: [Text; 5] = [Text("제한 없음", "No limit"), Text::same("10 MB"), Text::same("25 MB"), Text::same("50 MB"), Text::same("100 MB")];
const SAMPLE_NAMES: [Text; 3] = [ORIGINAL, Text::same("44.1 kHz"), Text::same("48 kHz")];

const NOT_POSSIBLE: Text = Text("만들 수 없습니다", "Not available");

/// Only one part of a single file. A GIF is short enough as it is.
fn can_trim(input: &MediaInput) -> bool {
    input.sources.len() == 1 && input.kind != FormKind::AnimatedGif
}

/// Tests must not change the settings of whoever runs them.
fn write_down(change: impl FnOnce(&mut Config)) {
    if cfg!(not(test)) {
        Config::update(change);
    }
}

/// Writes the label of a row and returns the rest of it.
fn labelled(ui: &Ui, mut row: Rect, label: &str) -> Rect {
    ui.c.text(row.cut_left(LABEL, 0.0), label, BODY, Align::Left, ui.t.dim);
    row
}

/// Of so many in a row. One that is alone is no wider than one of two.
fn tile_width(row: f32, count: usize) -> f32 {
    let count = count.max(2) as f32;
    (row - (count - 1.0) * GAP) / count
}

fn halves(mut row: Rect) -> [Rect; 2] {
    let width = (row.w - COLUMN_GAP) / 2.0;
    [row.cut_left(width, COLUMN_GAP), row]
}

fn texts<const N: usize>(all: [Text; N]) -> [&'static str; N] {
    all.map(|text| text.get())
}

fn quality(ui: &mut Ui, row: Rect, all: &[Quality], value: &mut Quality) {
    let row = labelled(ui, row, QUALITY.get());
    pick(ui, "media-quality", row, &texts(QUALITY_NAMES), all, value);
}

/// Looks like the choice between both, but there is none.
fn only_h264(ui: &mut Ui, mut row: Rect) {
    let (c, t, style) = (ui.c, ui.t, ui.style);
    c.fill(row, style.control, t.text.fade(0.055));
    c.text(row.cut_left(row.w / 2.0, 0.0), CODEC_NAMES[0], STRONG, Align::Center, t.text);
    c.text(row, CODEC_NAMES[1], BODY, Align::Center, t.faint);
    ui.tip(id("media-codec"), row, ui.is_over(row), &trf!("이 FFmpeg에는 {} 인코더가 없습니다", "This FFmpeg has no {} encoder", "libx265"));
}

/// Where there is usually something to choose, but only this one thing is possible.
fn fixed(ui: &Ui, row: Rect, text: &str) {
    ui.c.fill(row, ui.style.control, ui.t.text.fade(0.055));
    ui.c.text(row, text, BODY, Align::Center, ui.t.dim);
}

/// A check box that cannot be used just now. The reason stands behind it if there is room, and is told to whoever points at it anyway.
fn no_checkbox(ui: &mut Ui, key: &str, mut row: Rect, label: Text, reason: Text) {
    let (c, t, style) = (ui.c, ui.t, ui.style);
    let whole = row;
    let square = Rect::new(row.x, row.cy() - 9.0, 18.0, 18.0);
    c.border(square, style.mark, t.text.fade(0.18), style.edge(c));
    row.cut_left(MARK, 0.0);
    c.text(row.cut_left(c.text_width(label.get(), BODY).min(row.w), 8.0), label.get(), BODY, Align::Left, t.faint);
    let said = format!("·  {}", reason.get());
    if c.text_width(&said, SMALL) <= row.w {
        c.text(row, &said, SMALL, Align::Left, t.dim);
    }
    ui.tip(id(key), whole, ui.is_over(whole), reason.get());
}

fn pick<T: PartialEq + Copy>(ui: &mut Ui, key: &str, row: Rect, names: &[&str], values: &[T], value: &mut T) {
    let mut at = values.iter().position(|v| v == value).unwrap_or(0);
    if ui.segments(key, row, names, &mut at) {
        *value = values[at];
    }
}

// ---- the window ----

struct ConvertWindow {
    form: MediaForm,
    size: (f32, f32),
    waker: Waker,
    on_start: OnStart,
}

impl ConvertWindow {
    fn new(form: MediaForm, waker: Waker, on_start: OnStart) -> ConvertWindow {
        ConvertWindow { size: ConvertWindow::size(&form), form, waker, on_start }
    }

    fn size(form: &MediaForm) -> (f32, f32) {
        let (width, height) = form.size();
        (width, height + TOP)
    }
}

/// Opens the convert window for these files and starts a progress window as soon as the user confirms.
/// Probes single-file metadata in the background so calling this never blocks the UI thread. `notify` hears of every file that is done.
pub fn launch<S: Into<MediaSource>>(sources: Vec<S>, kind: FormKind, initial_trim: Option<Trim>, duration: Option<f64>, over: Option<isize>, notify: Option<Notify>, config: &Config) {
    let sources = sources.into_iter().map(Into::into).collect();
    launch_input(MediaInput { sources, kind, duration, can_fast_copy: false, initial_trim, initial_crop: None, initial_preset: None, original_audio_ext: None }, over, notify, config);
}

/// The same for what somebody has open in the player, together with what they have chosen there.
pub fn launch_played(source: MediaSource, kind: FormKind, initial_trim: Option<Trim>, initial_crop: Option<FilmCrop>, duration: Option<f64>, over: Option<isize>, config: &Config) {
    launch_input(MediaInput { sources: vec![source], kind, duration, can_fast_copy: false, initial_trim, initial_crop, initial_preset: None, original_audio_ext: None }, over, None, config);
}

/// The same for a single file from the command line, where a format may be chosen already. One that this kind cannot become is left out.
pub fn launch_preset(source: MediaSource, kind: FormKind, initial_preset: Option<Preset>, initial_trim: Option<Trim>, config: &Config) {
    launch_input(MediaInput { sources: vec![source], kind, duration: None, can_fast_copy: false, initial_trim, initial_crop: None, initial_preset, original_audio_ext: None }, None, None, config);
}

fn launch_input(mut input: MediaInput, over: Option<isize>, notify: Option<Notify>, config: &Config) {
    if input.sources.is_empty() {
        return;
    }
    input.original_audio_ext = (input.kind == FormKind::Audio && input.sources.len() == 1)
        .then(|| names::extension(&input.sources[0].name()))
        .filter(|ext| !ext.is_empty());
    let on_start = starter(notify, move |requests, notify| jobview::open(requests, over, notify));
    open_with_probe(input, config.clone(), over, true, on_start);
}

/// The window begins only once, so whoever is to hear of the work goes with the first request.
fn starter(notify: Option<Notify>, open: impl Fn(Vec<Request>, Option<Notify>) + Send + Sync + 'static) -> OnStart {
    let notify = Mutex::new(notify);
    Arc::new(move |request| {
        let requests = build_requests(request);
        if !requests.is_empty() {
            let notify = lock(&notify).take();
            open(requests, notify);
        }
    })
}

/// Turns what the user chose in the window into options for [`encode::encode_source`].
pub fn to_encode_options(request: &MediaRequest) -> encode::EncodeOptions {
    let preset = match request.preset {
        Preset::Mp4 => encode::Preset::Mp4Compat,
        // Whatever the quality is, it stays the smaller one, with its limit of 1080 lines.
        Preset::Mp4Small => encode::Preset::Mp4Small,
        Preset::SoundMp3 | Preset::Mp3 => encode::Preset::AudioMp3,
        Preset::SoundM4a | Preset::M4a => encode::Preset::AudioM4a,
        Preset::Flac => encode::Preset::AudioFlac,
        Preset::Wav => encode::Preset::AudioWav,
        Preset::SoundOpus | Preset::Opus => encode::Preset::AudioOpus,
        Preset::Gif => encode::Preset::Gif,
        Preset::WebP => encode::Preset::AnimWebp,
    };
    let quality = match request.quality {
        Quality::Best => encode::Quality::Best,
        Quality::Good => encode::Quality::High,
        Quality::Usual => encode::Quality::Normal,
        Quality::Small => encode::Quality::Small,
    };
    let max_height = match request.max_height {
        Some(1080) => encode::MaxHeight::P1080,
        Some(720) => encode::MaxHeight::P720,
        Some(480) => encode::MaxHeight::P480,
        _ if request.preset == Preset::Mp4Small => encode::MaxHeight::P1080,
        _ => encode::MaxHeight::Original,
    };
    let max_fps = match request.max_fps {
        Some(60) => encode::MaxFps::F60,
        Some(30) => encode::MaxFps::F30,
        Some(24) => encode::MaxFps::F24,
        _ => encode::MaxFps::Original,
    };
    let audio_bitrate = match request.audio_kbps {
        96 => encode::AudioBitrate::K96,
        128 => encode::AudioBitrate::K128,
        256 => encode::AudioBitrate::K256,
        320 => encode::AudioBitrate::K320,
        _ => encode::AudioBitrate::K192,
    };
    let sample_rate = match request.sample_rate {
        Some(44_100) => encode::SampleRate::K44,
        Some(48_000) => encode::SampleRate::K48,
        _ => encode::SampleRate::Original,
    };
    encode::EncodeOptions {
        preset,
        codec: request.codec,
        quality,
        max_height,
        max_fps,
        mute: request.mute,
        audio_bitrate,
        channels: if request.mono { encode::AudioChannels::Mono } else { encode::AudioChannels::Original },
        sample_rate,
        trim: request.trim.map(|(start, end)| encode::Trim { start, end }),
        crop: request.crop,
        fast_copy: request.fast_copy,
        gif_fps: request.fps,
        gif_width: request.max_width.unwrap_or(0),
        loop_once: request.loop_once,
        hw_encode: request.hw_encode,
        target_mb: request.target_mb,
        output_dir: request.folder.clone(),
    }
}

fn build_requests(request: MediaRequest) -> Vec<Request> {
    let options = Arc::new(to_encode_options(&request));
    let ffmpeg = Arc::new(request.ffmpeg);
    request
        .sources
        .into_iter()
        .map(|source| {
            let (display_name, path) = (source.name(), source.path());
            let size = if let MediaSource::Archive(packed) = &source { packed.size } else { None };
            let (own_ffmpeg, own_options) = (ffmpeg.clone(), options.clone());
            let runner = Arc::new(move |control: &Control, tick: &mut dyn FnMut(ConvertTick)| {
                let output = encode::encode_source(&own_ffmpeg, &source, &own_options, control, &mut |progress| {
                    let done = (progress.done.max(0.0) * 1000.0) as u64;
                    let total = progress.fraction.filter(|f| *f > 0.0).map(|f| ((progress.done / f) * 1000.0) as u64).unwrap_or(0);
                    tick(ConvertTick { ratio: progress.fraction.unwrap_or(0.0) as f32, done, total, speed: progress.speed });
                })
                .map_err(|e| e.to_string())?;
                Ok(ConvertDone { note: note_about(&output), output: output.path, source_bytes: output.source_bytes, output_bytes: output.bytes })
            });
            Request::Convert(ConvertRequest { source: path, size, display_name, runner })
        })
        .collect()
}

/// Everything that somebody should know about a new file.
fn note_about(output: &encode::EncodeOutput) -> Option<String> {
    let early = tr("화질 그대로 빠르게 잘라 앞쪽 키프레임부터 몇 초가 더 들어갈 수 있습니다.", "Copied without re-encoding, so a few extra seconds from an earlier keyframe may be included.");
    let short = tr("원본이 손상되었을 수 있어 끝부분이 짧아졌습니다.", "The output is shorter than expected; the original file may be damaged.");
    let all = [output.keyframe_note.then_some(early), output.is_short.then_some(short), output.note.as_deref()];
    let all: Vec<&str> = all.into_iter().flatten().collect();
    (!all.is_empty()).then(|| all.join(" "))
}

fn open_with_probe(input: MediaInput, config: Config, over: Option<isize>, probe: bool, on_start: OnStart) {
    let mut form = MediaForm::new(input, config);
    let (width, height) = ConvertWindow::size(&form);
    let options = window::Options {
        title: tr("변환하기 - 도봉집", "Convert - DobongZip").into(),
        width,
        height,
        min: (440.0, 320.0),
        resizable: false,
        place: None,
        on_place: None,
        size: WindowSize::AsBefore,
        over,
        small: None,
    };
    let _ = window::open(options, move |waker| {
        if probe {
            form.probe_in_background(waker);
        }
        Box::new(ConvertWindow::new(form, waker, on_start))
    });
}

impl View for ConvertWindow {
    fn frame(&mut self, ui: &mut Ui) {
        let window = ui.window();
        draw_ground(ui);
        ui.drag_area(Rect { h: 40.0, ..window });
        ui.caption_buttons(40.0, true, false);
        if let Some(request) = self.form.body(ui, Rect { y: TOP, h: window.h - TOP, ..window }, self.waker) {
            if let Some(request) = request {
                let start = self.on_start.clone();
                ui.later(move |_| start(request));
            }
            ui.s.close = true;
        }
        let size = ConvertWindow::size(&self.form);
        if std::mem::replace(&mut self.size, size) != size {
            ui.later(move |hwnd| window::set_size(hwnd, size.0, size.1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use crate::config::Design;
    use crate::gfx::Canvas;
    use crate::theme::{Theme, DARK, LIGHT};
    use crate::ui::{Key, State};
    use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;

    const KINDS: [FormKind; 3] = [FormKind::Video, FormKind::Audio, FormKind::AnimatedGif];

    fn input(kind: FormKind) -> MediaInput {
        let name = match kind {
            FormKind::Video => "여행.mp4",
            FormKind::Audio => "노래.flac",
            FormKind::AnimatedGif => "고양이.gif",
        };
        MediaInput { sources: vec![PathBuf::from(r"C:\없는 폴더").join(name).into()], kind, duration: Some(200.0), can_fast_copy: false, initial_trim: None, initial_crop: None, initial_preset: None, original_audio_ext: None }
    }

    /// There is no graphics card that could do it.
    const NO_GPU: EncoderSupport =
        EncoderSupport { h264_nvenc: false, h264_qsv: false, h264_amf: false, hevc_nvenc: false, hevc_qsv: false, hevc_amf: false, ..EncoderSupport::ALL };

    /// Nothing reaches out of these tests.
    fn tools(support: EncoderSupport) -> Tools {
        Tools { find: Arc::new(|| Some(r"C:\tools\ffmpeg.exe".into())), bring: Arc::new(|_| Err("연결 없음".into())), ask: Arc::new(move |_, _| Some(support)) }
    }

    fn without_ffmpeg() -> Tools {
        Tools { find: Arc::new(|| None), ..tools(EncoderSupport::ALL) }
    }

    fn config(expert: bool) -> Config {
        Config { expert, ..Config::default() }
    }

    fn form_with(input: MediaInput, expert: bool, support: EncoderSupport) -> MediaForm {
        let mut form = MediaForm::with(input, config(expert), tools(support));
        until(&mut form, |form| matches!(form.tool, Tool::Ready(..)));
        form
    }

    fn form(input: MediaInput) -> MediaForm {
        form_with(input, false, EncoderSupport::ALL)
    }

    fn until(form: &mut MediaForm, is_so: impl Fn(&MediaForm) -> bool) {
        let since = Instant::now();
        while !is_so(form) {
            assert!(since.elapsed() < Duration::from_secs(20));
            form.update(Waker::none());
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// As if somebody had looked into the file in the background.
    fn learn_length(form: &mut MediaForm, duration: f64) {
        let look = move || {
            let mut info = ProbeInfo::default();
            info.duration = Some(duration);
            info
        };
        form.probe = Some(Task::start(Waker::none(), look));
        until(form, |form| form.probe.is_none());
    }

    fn part(form: &mut MediaForm, start: &str, end: &str) {
        form.is_part = true;
        form.start.set(start);
        form.end.set(end);
    }

    /// A window that nobody sees.
    struct Desk {
        c: Canvas,
        state: State,
        window: ConvertWindow,
        theme: Theme,
        started: Arc<Mutex<Vec<MediaRequest>>>,
    }

    impl Desk {
        fn new(form: MediaForm, design: Design, theme: Theme, scale: f32) -> Desk {
            window::set_design(design);
            let started = Arc::<Mutex<Vec<MediaRequest>>>::default();
            let own = started.clone();
            let window = ConvertWindow::new(form, Waker::none(), Arc::new(move |request| own.lock().unwrap().push(request)));
            let c = Canvas::offscreen(window.size.0, window.size.1, scale).unwrap();
            let mut state = State::default();
            (state.style, state.active_window) = (design.style(), true);
            Desk { c, state, window, theme, started }
        }

        fn frame(&mut self) {
            self.state.time += 1.0;
            self.state.dt = 1.0;
            self.c.begin(self.theme.base);
            let mut ui = Ui::begin(&self.c, self.theme, &mut self.state);
            self.window.frame(&mut ui);
            ui.end();
            self.c.finish().unwrap();
        }

        fn press(&mut self, code: VIRTUAL_KEY) {
            self.state.input.keys.push(Key { code: code.0, ctrl: false, shift: false, alt: false, again: false });
            self.frame();
        }

        /// What the window does after a frame.
        fn go_on(&mut self) {
            for action in std::mem::take(&mut self.state.later) {
                action(Default::default());
            }
        }

        /// Everything has exactly the room that the window has for it.
        fn check_height(&self) {
            let form = &self.window.form;
            let room = form.size().1 - HEAD - FOOT;
            assert!((form.content - room).abs() < 0.01, "{:?} {:?}: {} instead of {room}", form.input.kind, form.preset, form.content);
            // What a screen of 1080 lines has at 150%, without the taskbar.
            assert!(ConvertWindow::size(form).1 <= 720.0 - 48.0, "{:?}", ConvertWindow::size(form));
        }
    }

    #[test]
    fn every_kind_has_its_own_formats() {
        use Preset::*;
        assert_eq!(Preset::all(FormKind::Video), [Mp4, Mp4Small, SoundMp3, SoundM4a, SoundOpus, Gif, WebP]);
        assert_eq!(Preset::all(FormKind::Audio), [Mp3, M4a, Opus, Flac, Wav]);
        assert_eq!(Preset::all(FormKind::AnimatedGif), [Mp4, Mp4Small, WebP]);
        assert_eq!(KINDS.map(|kind| form(input(kind)).preset), [Mp4, Mp3, Mp4]);
        // Every one of them has its place.
        assert!(KINDS.iter().all(|kind| Preset::rows(*kind).iter().sum::<usize>() == Preset::all(*kind).len()));

        // A part of a song stays what the song is.
        let part_of = |ending: Option<&str>, name: &str| {
            let sources = vec![name.into()];
            form(MediaInput { sources, initial_trim: Some((Some(1.0), None)), original_audio_ext: ending.map(str::to_string), ..input(FormKind::Audio) }).preset
        };
        for (ending, expected) in [("mp3", Mp3), ("M4A", M4a), (".aac", M4a), ("flac", Flac), ("WAV", Wav), ("opus", Opus), (".OPUS", Opus), ("wma", Mp3), ("ape", Mp3)] {
            assert_eq!(part_of(Some(ending), "a.xyz"), expected, "{ending}");
        }
        assert_eq!(part_of(None, "a.Flac"), Flac);
        assert_eq!(form(MediaInput { original_audio_ext: Some("flac".into()), ..input(FormKind::Audio) }).preset, Mp3);
    }

    #[test]
    fn times_can_be_written_in_many_ways() {
        let good = [("83", 83.0), ("1:23", 83.0), ("1:23.5", 83.5), ("1:02:03", 3723.0), (" 0:07 ", 7.0), ("90:00", 5400.0), ("5.", 5.0), ("0", 0.0), ("1:02:03.25", 3723.25)];
        for (text, seconds) in good {
            assert_eq!(read_time(text), Some(Some(seconds)), "{text}");
        }
        assert_eq!((read_time(""), read_time("  ")), (Some(None), Some(None)));
        for wrong in ["-5", "1:-3", "1:75", "1:60:00", "1:2:3:4", ":30", "1:", "1e3", "inf", "NaN", "+3", ".", "1.2.3", "1:2.5:3", "1분", "99999999999999999999"] {
            assert_eq!(read_time(wrong), None, "{wrong}");
        }
        assert_eq!([(42.0, 1), (59.96, 1), (3723.25, 2), (0.0, 1)].map(|(s, digits)| write_time(s, digits)), ["0:42.0", "1:00.0", "1:02:03.25", "0:00.0"]);
        for (seconds, text) in [(83.0, "1:23"), (83.4, "1:23.4"), (83.4333, "1:23.433"), (3600.0, "1:00:00"), (100.0, "1:40"), (0.0, "0:00")] {
            assert_eq!(time_for_field(Some(seconds)), text);
            assert!((read_time(text).unwrap().unwrap() - seconds).abs() < 0.001);
        }
        assert_eq!(time_for_field(None), "");
    }

    #[test]
    fn a_part_is_checked_and_measured() {
        let mut form = form(input(FormKind::Video));
        assert_eq!((form.trim(), form.length(), form.is_part), (Ok(None), Some(200.0), false));
        let cases = [
            ("1:00", "1:42", Ok(Some((Some(60.0), Some(102.0)))), Some(42.0)),
            ("", "0:30", Ok(Some((None, Some(30.0)))), Some(30.0)),
            ("0", "30", Ok(Some((None, Some(30.0)))), Some(30.0)),
            ("3:00", "", Ok(Some((Some(180.0), None))), Some(20.0)),
            // It ends where the film ends.
            ("3:00", "9:00", Ok(Some((Some(180.0), None))), Some(20.0)),
            // That is all of it.
            ("", "", Ok(None), Some(200.0)),
            // A tenth of a second is enough, although 0.3 - 0.2 is a little less than that.
            ("0.1", "0.2", Ok(Some((Some(0.1), Some(0.2)))), Some(0.2 - 0.1)),
            ("0.2", "0.3", Ok(Some((Some(0.2), Some(0.3)))), Some(0.3 - 0.2)),
            ("1.0", "1.05", Err(Problem::TooShort), None),
            ("", "0.05", Err(Problem::TooShort), None),
            // The film is over before that.
            ("3:19.95", "", Err(Problem::TooShort), None),
            ("3:19.95", "9:00", Err(Problem::TooShort), None),
            ("1:42", "1:00", Err(Problem::Order), None),
            ("1:00", "1:00", Err(Problem::Order), None),
            ("", "0", Err(Problem::Order), None),
            ("3:20", "", Err(Problem::Beyond), None),
            ("-1", "", Err(Problem::Start), None),
            ("", "x", Err(Problem::End), None),
        ];
        for (start, end, trim, length) in cases {
            part(&mut form, start, end);
            assert_eq!((form.trim(), form.length()), (trim, length), "{start} {end}");
            assert_eq!(form.request().map(|r| r.trim), trim.ok(), "{start} {end}");
        }
        // What is written there does not matter any more.
        form.is_part = false;
        assert_eq!(form.request().unwrap().trim, None);

        // All of it may be as short as it is.
        form.input.duration = Some(0.05);
        part(&mut form, "", "1:00");
        assert_eq!((form.trim(), form.request().is_some()), (Ok(None), true));

        // Nobody knows where the film ends.
        form.input.duration = None;
        part(&mut form, "9:00", "");
        assert_eq!((form.request().unwrap().trim, form.length()), (Some((Some(540.0), None)), None));
    }

    #[test]
    fn what_was_marked_in_the_player_is_there_already() {
        let marked = |trim, kind| form(MediaInput { initial_trim: Some(trim), ..input(kind) });
        let form = marked((Some(83.4), Some(125.0)), FormKind::Video);
        assert_eq!((form.is_part, form.start.text(), form.end.text()), (true, "1:23.4".into(), "2:05".into()));
        assert_eq!(form.request().unwrap().trim, Some((Some(83.4), Some(125.0))));
        let form = marked((None, Some(5.0)), FormKind::Audio);
        assert_eq!((form.is_part, form.start.text(), form.end.text()), (true, String::new(), "0:05".into()));
        // There is no part of a GIF, and none of several files.
        assert!(!marked((Some(1.0), None), FormKind::AnimatedGif).is_part);
        let several = MediaInput { sources: vec!["a.mp4".into(), "b.mp4".into()], initial_trim: Some((Some(1.0), None)), ..input(FormKind::Video) };
        assert!(!super::tests::form(several).is_part);
    }

    #[test]
    fn a_format_can_be_chosen_from_outside() {
        use Preset::*;
        let chosen = |preset, kind| form(MediaInput { initial_preset: Some(preset), ..input(kind) });
        for preset in [Gif, Mp4Small, SoundM4a, SoundMp3] {
            let form = chosen(preset, FormKind::Video);
            assert_eq!((form.preset, form.details), (preset, Details::of(preset)));
        }
        // Music cannot move, and a GIF does already.
        assert_eq!((chosen(Gif, FormKind::Audio).preset, chosen(Gif, FormKind::AnimatedGif).preset), (Mp3, Mp4));
        // It counts more than what the song is.
        let song = || MediaInput { initial_trim: Some((Some(1.0), None)), original_audio_ext: Some("flac".into()), ..input(FormKind::Audio) };
        assert_eq!(form(MediaInput { initial_preset: Some(Opus), ..song() }).preset, Opus);
        assert_eq!(form(MediaInput { initial_preset: Some(Gif), ..song() }).preset, Flac);
    }

    #[test]
    fn a_part_from_the_very_beginning_is_shown() {
        let marked = |trim| form(MediaInput { initial_trim: Some(trim), ..input(FormKind::Video) });
        let form = marked((Some(0.0), Some(15.0)));
        assert_eq!((form.is_part, form.start.text(), form.end.text()), (true, "0:00".into(), "0:15".into()));
        assert_eq!(form.request().unwrap().trim, Some((None, Some(15.0))));
        // The wrong way round.
        let form = marked((Some(20.0), Some(10.0)));
        assert_eq!((form.start.text(), form.end.text()), ("0:10".into(), "0:20".into()));
        assert_eq!(form.request().unwrap().trim, Some((Some(10.0), Some(20.0))));
    }

    /// Everything that comes back can be cut, or is all of the file.
    #[test]
    fn marks_beyond_the_end_are_brought_back() {
        let near = |a: Option<f64>, b: Option<f64>| a.is_some() == b.is_some() && a.zip(b).is_none_or(|(a, b)| (a - b).abs() < 1e-9);
        let cases = [
            // The length, what was marked, what is left of it, and what is cut in the end.
            (20.0, (Some(5.0), Some(10.0)), (Some(5.0), Some(10.0)), Some((Some(5.0), Some(10.0)))),
            (20.0, (Some(5.0), None), (Some(5.0), None), Some((Some(5.0), None))),
            (20.0, (Some(5.0), Some(35.0)), (Some(5.0), None), Some((Some(5.0), None))),
            (20.0, (Some(5.0), Some(20.0)), (Some(5.0), None), Some((Some(5.0), None))),
            (20.0, (Some(5.0), Some(19.9995)), (Some(5.0), None), Some((Some(5.0), None))),
            (20.0, (None, Some(35.0)), (None, None), None),
            (20.0, (Some(0.0), Some(35.0)), (Some(0.0), None), None),
            (20.0, (Some(30.0), Some(60.0)), (Some(19.9), None), Some((Some(19.9), None))),
            (20.0, (Some(20.0), Some(20.0)), (Some(19.9), None), Some((Some(19.9), None))),
            (20.0, (Some(19.95), Some(50.0)), (Some(19.9), None), Some((Some(19.9), None))),
            (20.0, (Some(5.0), Some(5.0)), (Some(4.9), Some(5.0)), Some((Some(4.9), Some(5.0)))),
            (20.0, (Some(0.0), Some(0.0)), (Some(0.0), Some(0.1)), Some((None, Some(0.1)))),
            (20.0, (None, Some(0.05)), (Some(0.0), Some(0.1)), Some((None, Some(0.1)))),
            // There is no tenth of a second in it.
            (0.05, (Some(0.0), Some(15.0)), (Some(0.0), None), None),
            (0.05, (Some(3.0), Some(4.0)), (Some(0.0), None), None),
        ];
        for (duration, marked, left, cut) in cases {
            let mut form = form(MediaInput { duration: None, initial_trim: Some(marked), ..input(FormKind::Video) });
            learn_length(&mut form, duration);
            let now = (form.marked[0].0, form.marked[1].0);
            assert!(form.is_part && near(now.0, left.0) && near(now.1, left.1), "{duration} {marked:?}: {now:?}");
            assert_eq!((form.start.text(), form.end.text()), (time_for_field(left.0), time_for_field(left.1)), "{duration} {marked:?}");
            let trim = form.request().unwrap().trim;
            assert!(trim.is_some() == cut.is_some() && trim.zip(cut).is_none_or(|(a, b)| near(a.0, b.0) && near(a.1, b.1)), "{duration} {marked:?}: {trim:?}");
        }
    }

    #[test]
    fn what_somebody_has_written_is_not_brought_back() {
        let mut form = form(MediaInput { duration: None, initial_trim: Some((Some(30.0), Some(60.0))), ..input(FormKind::Video) });
        form.end.set("0:45");
        learn_length(&mut form, 20.0);
        assert_eq!((form.start.text(), form.end.text(), form.problem()), ("0:30".into(), "0:45".into(), Some(Problem::Beyond)));
    }

    #[test]
    fn what_was_marked_stays_exact_until_somebody_changes_it() {
        let marked = (Some(1.066666666), Some(1.966666666));
        let mut form = form(MediaInput { initial_trim: Some(marked), ..input(FormKind::Video) });
        assert_eq!((form.start.text(), form.end.text()), ("0:01.067".into(), "0:01.967".into()));
        assert_eq!(form.request().unwrap().trim, Some(marked));
        // Each of them for itself.
        form.start.set("0:01.1");
        assert_eq!(form.request().unwrap().trim, Some((Some(1.1), marked.1)));
        form.end.set("0:01.96");
        assert_eq!(form.request().unwrap().trim, Some((Some(1.1), Some(1.96))));
        form.start.set("");
        assert_eq!(form.request().unwrap().trim, Some((None, Some(1.96))));
        form.start.set("x");
        assert_eq!(form.trim(), Err(Problem::Start));
        // What is written there again is what was there.
        form.start.set("0:01.067");
        assert_eq!(form.request().unwrap().trim, Some((marked.0, Some(1.96))));

        // A minute between two pictures is no more than that, whatever a fraction of a millisecond says.
        let mut form = super::tests::form(MediaInput { initial_trim: Some((Some(1.0006), Some(61.0014))), ..input(FormKind::Video) });
        form.choose(Preset::Gif);
        assert_eq!(form.problem(), None);
    }

    /// From the player through this form to the new file: it begins with the picture that was there when somebody marked the start, and ends in
    /// front of the one that was there when they marked the end.
    #[test]
    fn a_part_begins_with_the_picture_that_was_marked() {
        use crate::encode::tests::{numbered, numbers};
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = crate::stream::tests::Folder::new("mediaform-exact");
        for (name, rate, words) in [("a", 30.0, "30"), ("b", 30_000.0 / 1001.0, "30000/1001")] {
            for between in [0, 3] {
                let film = numbered(&tool, &folder, &format!("{name}{between}.mp4"), words, 4, &format!("-c:v libx264 -bf {between}")).unwrap();
                assert_eq!(numbers(&tool, &film), (0..numbers(&tool, &film).len() as u32).collect::<Vec<_>>());
                for (first, end) in [(32, 59), (59, 92), (31, 61)] {
                    // The player counts in billionths, and Windows in ten millionths.
                    let exact = [first, end].map(|number| number as f64 / rate);
                    for [start, stop] in [exact, exact.map(|time| (time * 1e9).floor() / 1e9), exact.map(|time| (time * 1e7).round() / 1e7)] {
                        let input = MediaInput { sources: vec![film.clone().into()], duration: Some(4.0), initial_trim: Some((Some(start), Some(stop))), ..input(FormKind::Video) };
                        let options = to_encode_options(&form(input).request().unwrap());
                        let done = encode::encode(&tool, &film, &options, &Control::default(), &mut |_| {}).unwrap();
                        assert_eq!(numbers(&tool, &done.path), (first..end).collect::<Vec<u32>>(), "{words} -bf {between} {start}~{stop}");
                    }
                }
            }
        }
    }

    #[test]
    fn animations_have_no_more_than_a_minute() {
        let mut film = form(input(FormKind::Video));
        for preset in [Preset::Gif, Preset::WebP] {
            film.choose(preset);
            film.is_part = false;
            assert_eq!((film.problem(), film.request()), (Some(Problem::TooLong), None));
            for (start, end, problem) in [("1:00", "2:00", None), ("83.4", "143.4", None), ("1:00", "2:00.1", Some(Problem::TooLong)), ("2:20", "", None), ("2:19", "", Some(Problem::TooLong))] {
                part(&mut film, start, end);
                assert_eq!((film.problem(), film.request().is_some()), (problem, problem.is_none()), "{start} {end}");
            }
        }
        assert_eq!(Problem::TooLong.text(FormKind::Video).0, "움짤은 60초 이하 구간만 만들 수 있습니다. 구간을 골라 주세요.");
        // Everything else may be as long as it is.
        film.choose(Preset::Mp4);
        film.is_part = false;
        assert!(film.request().is_some());

        // As long as nobody knows how long it is, somebody has to say where it ends.
        let mut film = form(MediaInput { duration: None, ..input(FormKind::Video) });
        film.choose(Preset::Gif);
        assert_eq!(film.problem(), Some(Problem::UnknownLength));
        part(&mut film, "5", "");
        assert_eq!(film.problem(), Some(Problem::UnknownLength));
        part(&mut film, "5", "15");
        assert_eq!(film.problem(), None);

        let mut several = form(MediaInput { sources: vec!["a.mp4".into(), "b.mp4".into()], duration: None, ..input(FormKind::Video) });
        assert!(several.request().is_some());
        several.choose(Preset::Gif);
        assert_eq!(several.problem(), Some(Problem::Several));

        // A GIF is an animation already, but a part of it cannot be chosen.
        let gif = |duration| {
            let mut form = form(MediaInput { duration, ..input(FormKind::AnimatedGif) });
            form.choose(Preset::WebP);
            form.problem()
        };
        assert_eq!([None, Some(3.0), Some(61.0)].map(gif), [None, None, Some(Problem::TooLong)]);
    }

    #[test]
    fn cutting_without_encoding_is_offered_where_it_can_be_done() {
        let film = || MediaInput { can_fast_copy: true, initial_trim: Some((Some(10.0), Some(20.0))), ..input(FormKind::Video) };
        let mut film_form = form(film());
        // Being exact is the usual way.
        assert!(film_form.offers_fast() && !film_form.request().unwrap().fast_copy);
        film_form.fast = true;
        assert!(film_form.request().unwrap().fast_copy);
        for preset in &Preset::all(FormKind::Video)[1..] {
            film_form.choose(*preset);
            assert!(!film_form.offers_fast() && !film_form.request().unwrap().fast_copy, "{preset:?}");
        }
        film_form.choose(Preset::Mp4);
        film_form.is_part = false;
        assert!(!film_form.offers_fast() && !film_form.request().unwrap().fast_copy);
        // Even when the chosen part covers the whole file, checking fast copy still keeps the original pictures.
        part(&mut film_form, "", "");
        assert!(film_form.offers_fast() && film_form.request().unwrap().fast_copy);

        assert!(!form(MediaInput { can_fast_copy: false, ..film() }).offers_fast());
        assert!(!form(MediaInput { sources: vec!["a.mp4".into(), "b.mp4".into()], ..film() }).offers_fast());
        assert!(!form(MediaInput { kind: FormKind::Audio, ..film() }).offers_fast());
    }

    const MIDDLE: CropRect = CropRect { left: 0.25, top: 0.25, right: 0.75, bottom: 0.75 };
    const CHOSEN: FilmCrop = FilmCrop { rect: MIDDLE, shown: (2560, 1440) };

    #[test]
    fn a_part_of_the_pictures_comes_from_the_player() {
        let film = || MediaInput { can_fast_copy: true, initial_trim: Some((Some(10.0), Some(20.0))), initial_crop: Some(CHOSEN), ..input(FormKind::Video) };
        for expert in [false, true] {
            let mut form = form_with(film(), expert, EncoderSupport::ALL);
            form.fast = true;
            // Nothing can be copied, and whoever looks for that is told why.
            assert!(form.may_offer_fast() && !form.offers_fast() && form.why_no_fast().unwrap().1.contains("Cropping"));
            for preset in Preset::all(FormKind::Video) {
                form.choose(*preset);
                let request = form.request().unwrap();
                let expected = (preset.is_film() || preset.is_animation()).then_some(MIDDLE);
                assert_eq!((request.crop, request.fast_copy, request.trim), (expected, false, Some((Some(10.0), Some(20.0)))), "{preset:?}");
                let options = to_encode_options(&request);
                assert_eq!((options.crop, options.fast_copy), (expected, false));
                assert_eq!(form.cropped_size(), Some((1280, 720)));
            }
            // The graphics card still has something to do.
            form.choose(Preset::Mp4);
            assert!(form.is_on_gpu());
            form.crop = None;
            assert!(form.offers_fast() && form.request().is_some_and(|request| request.crop.is_none() && request.fast_copy));
        }
        // All of it is no part, and neither music nor several films have one.
        let whole = FilmCrop { rect: CropRect { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 }, ..CHOSEN };
        assert!(form(MediaInput { initial_crop: Some(whole), ..film() }).crop.is_none());
        assert!(form(MediaInput { kind: FormKind::Audio, ..film() }).crop.is_none());
        assert!(form(MediaInput { sources: vec!["a.mp4".into(), "b.mp4".into()], ..film() }).crop.is_none());
    }

    #[test]
    fn a_part_of_the_pictures_has_room_and_can_be_taken_back() {
        for (design, scale) in [(Design::Default, 1.0), (Design::Classic, 1.5)] {
            for (expert, is_part) in [(false, false), (false, true), (true, false), (true, true)] {
                let initial_trim = is_part.then_some((Some(83.4), Some(125.0)));
                let input = MediaInput { can_fast_copy: true, initial_trim, initial_crop: Some(CHOSEN), ..input(FormKind::Video) };
                let mut desk = Desk::new(form_with(input.clone(), expert, EncoderSupport::ALL), design, LIGHT, scale);
                for preset in Preset::all(FormKind::Video) {
                    desk.window.form.choose(*preset);
                    desk.frame();
                    desk.check_height();
                    assert!(desk.state.later.is_empty());
                }
                desk.state.focus = Some(id("media-crop-reset"));
                desk.press(VK_RETURN);
                assert!(desk.window.form.crop.is_none() && !desk.state.close);
                // The row of its own is gone together with it.
                desk.frame();
                desk.check_height();
                desk.window.form.choose(Preset::Mp4);
                assert_eq!(desk.window.form.request().unwrap().crop, None);

                let mut form = MediaForm::with(input, config(expert), without_ffmpeg());
                form.tool = Tool::Missing(None);
                let mut desk = Desk::new(form, design, LIGHT, scale);
                desk.frame();
                desk.check_height();
            }
        }
        // Experts have it behind the length.
        let c = Canvas::offscreen(WIDTH, 100.0, 1.0).unwrap();
        for (crop, length) in [(CROP.0, "길이 1:02:03.4"), (CROP.1, "Length 1:02:03.4")] {
            let taken = LABEL + 214.0 + c.text_width(length, BODY.tabular()) + 20.0;
            assert!(taken + c.text_width(&format!("{crop}: 7680×4320"), BODY.tabular()) + 40.0 <= WIDE - 48.0);
            assert!(c.text_width(crop, BODY) + 6.0 <= LABEL);
        }
        drop(c);
        window::set_design(Design::Default);
        crate::gfx::shutdown();
    }

    /// What was chosen before that cannot be seen any more, and would make all pictures anew.
    #[test]
    fn copying_leaves_out_what_was_chosen_before() {
        let film = MediaInput { can_fast_copy: true, initial_trim: Some((Some(1.0), Some(3.0))), ..input(FormKind::Video) };
        let mut form = form_with(film, true, EncoderSupport::ALL);
        (form.details.quality, form.details.max_height) = (Quality::Small, Some(720));
        let chosen = |form: &MediaForm| form.request().map(|r| (r.fast_copy, r.quality, r.max_height)).unwrap();
        assert_eq!(chosen(&form), (false, Quality::Small, Some(720)));
        form.fast = true;
        assert_eq!(chosen(&form), (true, Quality::Usual, None));
        assert_eq!(to_encode_options(&form.request().unwrap()).max_height, encode::MaxHeight::Original);
        // It is still there for whoever changes their mind.
        form.fast = false;
        assert_eq!(chosen(&form), (false, Quality::Small, Some(720)));
    }

    #[test]
    fn the_smaller_film_never_has_more_than_1080_lines() {
        let mut form = form_with(input(FormKind::Video), true, EncoderSupport::ALL);
        form.choose(Preset::Mp4Small);
        let qualities = [(Quality::Best, encode::Quality::Best), (Quality::Good, encode::Quality::High), (Quality::Usual, encode::Quality::Normal), (Quality::Small, encode::Quality::Small)];
        for (quality, expected) in qualities {
            for (height, lines) in [(None, encode::MaxHeight::P1080), (Some(1080), encode::MaxHeight::P1080), (Some(720), encode::MaxHeight::P720), (Some(480), encode::MaxHeight::P480)] {
                (form.details.quality, form.details.max_height) = (quality, height);
                let request = form.request().unwrap();
                assert_eq!(request.max_height, height.or(Some(1080)));
                // Also if somebody else asks for it without a limit.
                for request in [MediaRequest { max_height: height, ..request.clone() }, request] {
                    let options = to_encode_options(&request);
                    assert_eq!((options.preset, options.quality, options.max_height), (encode::Preset::Mp4Small, expected, lines), "{quality:?} {height:?}");
                }
            }
        }
        // The other one may be as large as the original.
        form.choose(Preset::Mp4);
        assert_eq!(to_encode_options(&form.request().unwrap()).max_height, encode::MaxHeight::Original);
    }

    /// Everything that experts choose gets as far as the encoder, and nothing goes where it does not belong.
    #[test]
    fn experts_get_what_they_choose() {
        let mut film = form_with(input(FormKind::Video), true, EncoderSupport::ALL);
        let everything = Details {
            codec: VideoCodec::Hevc,
            quality: Quality::Best,
            max_height: Some(480),
            max_fps: Some(24),
            mute: true,
            audio_kbps: 128,
            mono: true,
            sample_rate: Some(44_100),
            fps: 30,
            max_width: Some(1080),
            loop_once: true,
            target_mb: Some(25),
        };
        let mut options = |preset| {
            film.choose(preset);
            // A minute is the most that an animation can have.
            film.input.duration = Some(20.0);
            film.details = everything;
            to_encode_options(&film.request().unwrap())
        };
        let plain = |preset, own| {
            let mut form = form(MediaInput { duration: Some(20.0), ..input(FormKind::Video) });
            form.choose(preset);
            encode::EncodeOptions { preset: own, ..to_encode_options(&form.request().unwrap()) }
        };
        for (preset, own) in [(Preset::Mp4, encode::Preset::Mp4Compat), (Preset::Mp4Small, encode::Preset::Mp4Small)] {
            let expected = encode::EncodeOptions {
                codec: VideoCodec::Hevc,
                quality: encode::Quality::Best,
                max_height: encode::MaxHeight::P480,
                max_fps: encode::MaxFps::F24,
                mute: true,
                audio_bitrate: encode::AudioBitrate::K128,
                gif_fps: 30,
                gif_width: 1080,
                loop_once: true,
                target_mb: Some(25),
                // Only the processor can do that.
                hw_encode: false,
                ..plain(preset, own)
            };
            assert_eq!(options(preset), expected);
        }
        for (preset, own) in [(Preset::Gif, encode::Preset::Gif), (Preset::WebP, encode::Preset::AnimWebp)] {
            assert_eq!(options(preset), encode::EncodeOptions { quality: encode::Quality::Best, gif_fps: 30, gif_width: 1080, loop_once: true, ..plain(preset, own) });
        }
        for (preset, own) in [(Preset::SoundMp3, encode::Preset::AudioMp3), (Preset::SoundM4a, encode::Preset::AudioM4a)] {
            let sound = encode::EncodeOptions { channels: encode::AudioChannels::Mono, sample_rate: encode::SampleRate::K44, ..plain(preset, own) };
            assert_eq!(options(preset), encode::EncodeOptions { audio_bitrate: encode::AudioBitrate::K128, ..sound });
        }
        // Whatever was chosen, it has the only number of samples that it can have.
        let opus = options(Preset::SoundOpus);
        assert_eq!((opus.preset, opus.channels, opus.sample_rate, opus.target_mb), (encode::Preset::AudioOpus, encode::AudioChannels::Mono, encode::SampleRate::Original, None));
        let mut song = form(input(FormKind::Audio));
        song.choose(Preset::Opus);
        let opus = to_encode_options(&song.request().unwrap());
        assert_eq!((opus.preset, opus.audio_bitrate), (encode::Preset::AudioOpus, encode::AudioBitrate::K128));

        // Every number that can be chosen is known on the other side.
        let request = form(input(FormKind::Video)).request().unwrap();
        for (audio_kbps, own) in [(96, encode::AudioBitrate::K96), (128, encode::AudioBitrate::K128), (192, encode::AudioBitrate::K192), (256, encode::AudioBitrate::K256), (320, encode::AudioBitrate::K320)] {
            assert_eq!(to_encode_options(&MediaRequest { audio_kbps, ..request.clone() }).audio_bitrate, own);
        }
        for (max_fps, own) in [(None, encode::MaxFps::Original), (Some(60), encode::MaxFps::F60), (Some(30), encode::MaxFps::F30), (Some(24), encode::MaxFps::F24)] {
            assert_eq!(to_encode_options(&MediaRequest { max_fps, ..request.clone() }).max_fps, own);
        }
        for (sample_rate, own) in [(None, encode::SampleRate::Original), (Some(44_100), encode::SampleRate::K44), (Some(48_000), encode::SampleRate::K48)] {
            assert_eq!(to_encode_options(&MediaRequest { sample_rate, ..request.clone() }).sample_rate, own);
        }
    }

    #[test]
    fn hevc_is_only_there_where_it_can_be_made() {
        let film = MediaInput { can_fast_copy: true, initial_trim: Some((Some(1.0), Some(3.0))), ..input(FormKind::Video) };
        let mut form = form_with(film.clone(), true, EncoderSupport::ALL);
        (form.fast, form.details.codec) = (true, VideoCodec::Hevc);
        // Copying would not make HEVC out of it.
        let request = form.request().unwrap();
        assert!(!form.offers_fast() && !request.fast_copy && request.codec == VideoCodec::Hevc);
        // Beginners do not see it.
        form.config.expert = false;
        assert!(form.offers_fast() && form.request().unwrap().codec == VideoCodec::H264);

        let mut form = form_with(film, true, EncoderSupport { libx265: false, ..EncoderSupport::ALL });
        form.details.codec = VideoCodec::Hevc;
        assert!(form.problem().is_none() && form.offers_fast() && form.request().unwrap().codec == VideoCodec::H264);
    }

    #[test]
    fn the_graphics_card_is_used_where_it_can() {
        let film = MediaInput { can_fast_copy: true, initial_trim: Some((Some(1.0), Some(3.0))), ..input(FormKind::Video) };
        let on_gpu = |form: &MediaForm| form.request().unwrap().hw_encode;
        let mut form = form_with(film.clone(), true, EncoderSupport::ALL);
        assert!(form.offers_gpu() && on_gpu(&form) && to_encode_options(&form.request().unwrap()).hw_encode);
        form.gpu = false;
        assert!(form.offers_gpu() && !on_gpu(&form));
        form.gpu = true;
        // It has nothing to do if everything is copied, and cannot hit a size. Whoever looks is told why.
        form.fast = true;
        assert!(form.offers_gpu() && form.why_no_gpu().unwrap().1.contains("nothing is encoded") && !on_gpu(&form));
        form.fast = false;
        form.details.target_mb = Some(10);
        assert!(form.offers_gpu() && form.why_no_gpu().unwrap().1.contains("CPU") && !on_gpu(&form));
        form.details.target_mb = None;
        for preset in Preset::all(FormKind::Video) {
            form.choose(*preset);
            assert_eq!((form.offers_gpu(), form.may_offer_gpu()), (preset.is_film(), true), "{preset:?}");
        }

        // Only one of the two codecs.
        let only = EncoderSupport { hevc_amf: true, ..NO_GPU };
        let mut form = form_with(film.clone(), true, only);
        assert!(!form.offers_gpu() && form.may_offer_gpu() && !on_gpu(&form));
        form.details.codec = VideoCodec::Hevc;
        assert!(form.offers_gpu() && on_gpu(&form));
        // Beginners never get HEVC, so there is nothing to be seen of it.
        form.config.expert = false;
        assert!(!form.offers_gpu() && !form.may_offer_gpu() && !on_gpu(&form));
        let none = form_with(film, false, NO_GPU);
        assert!(!none.may_offer_gpu() && !on_gpu(&none));
        assert!(!form_with(input(FormKind::Audio), true, EncoderSupport::ALL).may_offer_gpu());

        // Most ffmpegs know all of them, whatever is in the computer.
        let mut found = EncoderSupport::ALL;
        found.keep_working(|codec| (codec == VideoCodec::H264).then_some("h264_qsv"));
        assert_eq!(found, EncoderSupport { h264_qsv: true, ..NO_GPU });
        let mut none = NO_GPU;
        none.keep_working(|_| panic!());
        assert_eq!(none, NO_GPU);
    }

    #[test]
    fn a_film_can_have_a_limit_for_its_size() {
        let film = MediaInput { can_fast_copy: true, initial_trim: Some((Some(1.0), Some(3.0))), ..input(FormKind::Video) };
        let mut form = form_with(film, true, EncoderSupport::ALL);
        assert_eq!(form.request().unwrap().target_mb, None);
        form.fast = true;
        assert!(form.request().unwrap().fast_copy);
        for most in [10, 25, 50, 100] {
            form.details.target_mb = Some(most);
            let request = form.request().unwrap();
            let options = to_encode_options(&request);
            assert_eq!((request.target_mb, request.fast_copy, request.hw_encode, options.target_mb, options.fast_copy), (Some(most), false, false, Some(most), false));
        }
        // Beginners do not see it, and nothing else than a film has it.
        form.config.expert = false;
        assert!(form.request().is_some_and(|r| r.target_mb.is_none() && r.fast_copy));
        form.config.expert = true;
        for preset in [Preset::Gif, Preset::SoundMp3, Preset::SoundOpus] {
            form.choose(preset);
            form.details.target_mb = Some(10);
            assert_eq!(form.request().unwrap().target_mb, None, "{preset:?}");
        }
    }

    #[test]
    fn everything_about_a_new_file_is_told() {
        let of = |keyframe_note, is_short, note: Option<&str>| {
            note_about(&encode::EncodeOutput { path: PathBuf::new(), source_bytes: 1, bytes: 1, was_copied: false, keyframe_note, is_short, note: note.map(String::from) })
        };
        assert_eq!(of(false, false, None), None);
        assert_eq!(of(false, false, Some("큼")).as_deref(), Some("큼"));
        let all = of(true, true, Some("큼")).unwrap();
        assert!(all.contains("키프레임") && all.contains("짧아졌습니다. 큼") && !of(false, true, None).unwrap().contains("키프레임"), "{all}");
    }

    #[test]
    fn copying_can_leave_out_the_sound() {
        let film = MediaInput { can_fast_copy: true, initial_trim: Some((Some(1.0), Some(3.0))), ..input(FormKind::Video) };
        let mut form = form_with(film, true, EncoderSupport::ALL);
        form.fast = true;
        form.details = Details { mute: true, max_fps: Some(24), audio_kbps: 128, ..form.details };
        let request = form.request().unwrap();
        assert_eq!((request.fast_copy, request.mute, request.max_fps, request.audio_kbps), (true, true, None, 192));
    }

    /// The disk is only asked in the background, and the window has its usual size meanwhile.
    #[test]
    fn nobody_waits_until_ffmpeg_is_found() {
        let (may_find, asked_by) = (Arc::<AtomicBool>::default(), Arc::<Mutex<Vec<std::thread::ThreadId>>>::default());
        let (free, seen) = (may_find.clone(), asked_by.clone());
        let find: Finder = Arc::new(move || {
            lock(&seen).push(std::thread::current().id());
            while !free.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(r"C:\tools\ffmpeg.exe".into())
        });
        let mut form = MediaForm::with(input(FormKind::Video), config(false), Tools { find, ..tools(NO_GPU) });
        let size = form.size();
        assert!(matches!(form.tool, Tool::Unsought) && lock(&asked_by).is_empty());
        until(&mut form, |_| !lock(&asked_by).is_empty());
        form.update(Waker::none());
        assert!(matches!(form.tool, Tool::Finding(_)) && *lock(&asked_by) != [std::thread::current().id()]);
        assert_eq!((form.problem(), form.needs_tool(), form.size()), (Some(Problem::Asking), false, size));
        may_find.store(true, Ordering::Relaxed);
        until(&mut form, |form| matches!(form.tool, Tool::Ready(..)));
        assert_eq!((form.problem(), form.size(), lock(&asked_by).len()), (None, size, 1));
    }

    #[test]
    fn whoever_closes_the_window_ends_what_it_was_asking() {
        // One that answers only when nobody wants to know any more.
        let (began, ended) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        let (begins, ends) = (began.clone(), ended.clone());
        let ask = move |_: &Path, stop: &Control| {
            begins.store(true, Ordering::Relaxed);
            while !stop.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            ends.store(true, Ordering::Relaxed);
            None
        };
        let mut form = MediaForm::with(input(FormKind::Video), config(false), Tools { ask: Arc::new(ask), ..tools(EncoderSupport::ALL) });
        until(&mut form, |_| began.load(Ordering::Relaxed));
        let stop = form.stop.clone();
        assert!(!stop.is_cancelled() && !ended.load(Ordering::Relaxed));
        drop(form);
        assert!(stop.is_cancelled());
        let since = Instant::now();
        while !ended.load(Ordering::Relaxed) {
            assert!(since.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }

        // A real program that takes a minute ends as well.
        let dir = crate::stream::tests::Folder::new("mediaform-slow");
        let slow = dir.write("ffmpeg.cmd", "@ping -n 60 127.0.0.1\r\n");
        let stop = Arc::<Control>::default();
        let (later, since) = (stop.clone(), Instant::now());
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            later.cancel();
        });
        assert_eq!(EncoderSupport::ask_with(&slow, &stop), None);
        let took = since.elapsed();
        assert!((Duration::from_millis(200)..Duration::from_secs(10)).contains(&took), "{took:?}");
        closing.join().unwrap();
        // It does not even begin after that.
        assert_eq!(EncoderSupport::ask_with(&slow, &stop), None);
    }

    /// Trying them may take seconds, and music has nothing for them to do.
    #[test]
    fn graphics_cards_are_only_tried_for_films() {
        for kind in KINDS {
            let dir = crate::stream::tests::Folder::new("mediaform-gpu");
            // Knows two of them, and none of them works. It writes down what it was asked.
            let tool = dir.write("ffmpeg.cmd", "@echo %* >> \"%~dp0asked.txt\"\r\n@echo  A....D flac  FLAC\r\n@echo  V....D h264_nvenc  NVENC\r\n@echo  V....D hevc_qsv  QSV\r\n@echo %* | find \"-encoders\" >nul\r\n");
            let found = (Tools::new(&config(false), kind).ask)(&tool, &Control::default()).unwrap();
            let asked = std::fs::read_to_string(dir.0.join("asked.txt")).unwrap();
            let is_film = kind != FormKind::Audio;
            assert!(found.flac && asked.contains("-encoders"));
            assert_eq!((asked.contains("h264_nvenc"), asked.contains("hevc_qsv"), asked.lines().count() > 1), (is_film, is_film, is_film), "{kind:?}: {asked}");
            assert_eq!((found.h264_nvenc, found.hevc_qsv), (!is_film, !is_film), "{kind:?}");
        }
    }

    /// The window of the work gets it, and only once.
    #[test]
    fn whoever_wants_to_hear_of_the_work_does() {
        let (heard, opened) = (Arc::<AtomicBool>::default(), Arc::<Mutex<Vec<(usize, bool)>>>::default());
        let (hears, opens) = (heard.clone(), opened.clone());
        let notify: Notify = Box::new(move |_| hears.store(true, Ordering::Relaxed));
        let start = starter(Some(notify), move |requests, notify| {
            lock(&opens).push((requests.len(), notify.is_some()));
            if let Some(notify) = notify {
                let result = Err(dz_engine::error::Error::Cancelled);
                notify(&crate::job::Report { purpose: requests[0].purpose(), archive: PathBuf::new(), result, left: Vec::new() });
            }
        });
        let request = form(input(FormKind::Video)).request().unwrap();
        // Nothing to do is no reason to let go of it.
        start(MediaRequest { sources: Vec::new(), ..request.clone() });
        assert!(lock(&opened).is_empty());
        start(request.clone());
        assert!(heard.load(Ordering::Relaxed));
        start(request);
        assert_eq!(*lock(&opened), [(1, true), (1, false)]);
    }

    #[test]
    fn beginners_get_what_the_preset_says() {
        for kind in KINDS {
            let [few, all] = [false, true].map(|expert| form_with(input(kind), expert, EncoderSupport::ALL));
            assert_eq!(all.size().1 - few.size().1, if kind == FormKind::Audio { 2.0 } else { 3.0 } * (ROW + GAP));
            assert_eq!(few.request(), all.request());
        }
        let mut form = form_with(input(FormKind::Video), true, EncoderSupport::ALL);
        let chosen = |form: &MediaForm| form.request().map(|r| (r.quality, r.max_height, r.audio_kbps, r.fps, r.max_width)).unwrap();
        form.choose(Preset::Mp4Small);
        assert_eq!(chosen(&form), (Quality::Small, Some(1080), 128, 15, Some(480)));
        form.details = Details { quality: Quality::Good, max_height: Some(720), audio_kbps: 320, fps: 20, max_width: None, ..form.details };
        assert_eq!(chosen(&form), (Quality::Good, Some(720), 320, 20, None));
        // They do not see any of that.
        form.config.expert = false;
        assert_eq!(chosen(&form), (Quality::Small, Some(1080), 128, 15, Some(480)));
        form.choose(Preset::Mp4);
        assert_eq!(chosen(&form), (Quality::Usual, None, 192, 15, Some(480)));
        // Sound has no height.
        form.config.expert = true;
        form.choose(Preset::SoundMp3);
        form.details.max_height = Some(720);
        assert_eq!(form.request().unwrap().max_height, None);

        assert_eq!(form.request().unwrap().folder, None);
        form.folder = Some(r"D:\다른 곳".into());
        assert_eq!(form.request().unwrap().folder, Some(r"D:\다른 곳".into()));
    }

    #[test]
    fn a_format_that_ffmpeg_does_not_know_cannot_be_chosen() {
        let said = " Encoders:\r\n V..... = Video\r\n A..... = Audio\r\n ------\r\n V....D gif                  GIF (Graphics Interchange Format)\r\n V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\r\n V..... hevc_qsv             HEVC (codec hevc)\r\n A..X.D opus                 Opus\r\n V....D libx264rgb           libx264 H.264 RGB (codec h264)\r\n V....D libx264              libx264 H.264 (codec h264)\r\n A....D aac                  AAC (Advanced Audio Coding)\r\n A....D flac                 FLAC\r\n S..... ass                  libmp3lame\r\n";
        let some = EncoderSupport::read(said);
        assert_eq!(some, EncoderSupport { libx265: false, libmp3lame: false, libwebp: false, libopus: false, h264_nvenc: true, hevc_qsv: true, ..NO_GPU });
        assert!(some.has_gpu(VideoCodec::H264) && some.has_gpu(VideoCodec::Hevc) && !NO_GPU.has_gpu(VideoCodec::H264));
        assert_eq!((some.lacks(Preset::Opus, FormKind::Audio), some.lacks(Preset::SoundOpus, FormKind::Video)), (Some("libopus"), Some("libopus")));
        assert!(EncoderSupport::read(" A....D libopus              libopus Opus (codec opus)\r\n").libopus);
        assert!(EncoderSupport::read(" V....D libx265              libx265 H.265 / HEVC (codec hevc)\r\n").libx265);
        assert_eq!(EncoderSupport::read("Unrecognized option 'encoders'."), EncoderSupport::default());

        // The first one that can be made is taken instead.
        let mut form = form_with(input(FormKind::Audio), false, some);
        assert_eq!((form.preset, form.lacks(Preset::Mp3)), (Preset::M4a, Some("libmp3lame")));
        form.choose(Preset::Mp3);
        assert_eq!((form.problem(), form.request()), (Some(Problem::NoEncoder), None));

        // A GIF makes no sound.
        let only = EncoderSupport { libx264: true, ..EncoderSupport::default() };
        assert_eq!((only.lacks(Preset::Mp4, FormKind::AnimatedGif), only.lacks(Preset::Mp4, FormKind::Video)), (None, Some("aac")));
        let form = form_with(input(FormKind::Audio), false, EncoderSupport::default());
        assert_eq!(form.preset, Preset::Wav);
        let form = form_with(input(FormKind::Video), false, EncoderSupport::default());
        assert_eq!((form.preset, form.problem()), (Preset::Mp4, Some(Problem::NoEncoder)));

        // The real one, if there is one.
        if let Some(tool) = ffmpeg::find(None) {
            assert!(EncoderSupport::ask_with(&tool, &Control::default()).is_some_and(|found| found.aac && found.flac && found.gif));
            let found = EncoderSupport::ask_with_gpu(&tool, &Control::default()).unwrap();
            for codec in [VideoCodec::H264, VideoCodec::Hevc] {
                assert_eq!(found.has_gpu(codec), encode::working_gpu(&tool, codec, &Control::default()).is_some());
            }
        }
    }

    #[test]
    fn ffmpeg_can_be_brought_from_here() {
        let (is_there, may_come) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        let (find, free, there) = (is_there.clone(), may_come.clone(), is_there.clone());
        let bring = move |progress: &Progress| {
            progress.whole.store(100 << 20, Ordering::Relaxed);
            progress.done.store(25 << 20, Ordering::Relaxed);
            while !free.load(Ordering::Relaxed) {
                if progress.stop.is_cancelled() {
                    return Err("그만둠".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            there.store(true, Ordering::Relaxed);
            Ok(())
        };
        let find: Finder = Arc::new(move || find.load(Ordering::Relaxed).then(|| r"C:\tools\ffmpeg.exe".into()));
        let tools = Tools { find, bring: Arc::new(bring), ..tools(EncoderSupport::ALL) };
        let mut form = MediaForm::with(input(FormKind::Video), config(false), tools);
        until(&mut form, |form| matches!(form.tool, Tool::Missing(None)));
        assert_eq!((form.problem(), form.request()), (Some(Problem::NoTool), None));
        let high = form.size().1;

        let mut desk = Desk::new(form, Design::Default, LIGHT, 1.0);
        let press = |desk: &mut Desk, button: &str| {
            desk.frame();
            desk.state.focus = Some(id(button));
            desk.press(VK_RETURN);
        };
        // Enter does not begin what cannot be done.
        desk.press(VK_RETURN);
        assert!(!desk.state.close && matches!(desk.window.form.tool, Tool::Missing(None)));
        press(&mut desk, "media-tool");
        let Tool::Bringing(_, progress) = &desk.window.form.tool else { panic!() };
        let first = progress.clone();
        let since = Instant::now();
        while first.done.load(Ordering::Relaxed) == 0 && since.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(1));
        }
        desk.frame();
        desk.check_height();
        // The bar moves on without anybody touching the mouse.
        assert!(desk.state.wake_at.is_some());
        press(&mut desk, "media-tool-stop");
        assert!(first.stop.is_cancelled() && matches!(desk.window.form.tool, Tool::Missing(None)));

        press(&mut desk, "media-tool");
        may_come.store(true, Ordering::Relaxed);
        until(&mut desk.window.form, |form| matches!(form.tool, Tool::Ready(..)));
        assert!(desk.window.form.size().1 < high && desk.window.form.problem().is_none());
        // The window gets lower together with it.
        desk.state.later.clear();
        desk.frame();
        assert_eq!(desk.state.later.len(), 1);
        desk.state.later.clear();
        desk.press(VK_RETURN);
        desk.go_on();
        assert!(desk.state.close && desk.started.lock().unwrap().len() == 1);

        // The reason is told, and it can be tried again.
        let mut form = MediaForm::with(input(FormKind::Audio), config(true), without_ffmpeg());
        form.bring(Waker::none());
        until(&mut form, |form| matches!(&form.tool, Tool::Missing(Some(reason)) if reason == "연결 없음"));
        assert!(form.needs_tool());

        // Whoever closes the window does not want it any more.
        let wait = |progress: &Progress| {
            while !progress.stop.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(String::new())
        };
        let mut form = MediaForm::with(input(FormKind::Video), config(false), Tools { bring: Arc::new(wait), ..without_ffmpeg() });
        form.bring(Waker::none());
        let Tool::Bringing(_, progress) = &form.tool else { panic!() };
        let progress = progress.clone();
        drop(form);
        assert!(progress.stop.is_cancelled());
        drop(desk);
        crate::gfx::shutdown();
    }

    #[test]
    fn the_window_hands_over_what_was_chosen() {
        let film = MediaInput { initial_trim: Some((Some(10.0), Some(20.0))), ..input(FormKind::Video) };
        let expected = form(film.clone()).request().unwrap();
        let mut desk = Desk::new(form(film.clone()), Design::Default, LIGHT, 1.0);
        desk.frame();
        // Also out of a field.
        desk.state.focus = Some(id("media-end"));
        desk.press(VK_RETURN);
        desk.go_on();
        assert!(desk.state.close);
        assert_eq!(*desk.started.lock().unwrap(), [expected]);

        let mut desk = Desk::new(form(film.clone()), Design::Default, LIGHT, 1.0);
        desk.frame();
        desk.press(VK_ESCAPE);
        desk.go_on();
        assert!(desk.state.close && desk.started.lock().unwrap().is_empty());

        let mut wrong = form(film);
        part(&mut wrong, "0:20", "0:10");
        let mut desk = Desk::new(wrong, Design::Default, LIGHT, 1.0);
        desk.frame();
        desk.press(VK_RETURN);
        assert!(!desk.state.close && desk.state.later.is_empty());
        drop(desk);
        crate::gfx::shutdown();
    }

    /// Every state in both designs, both modes and both languages, on usual and on fine screens. With a folder in DOBONGZIP_FORM_SHOTS, the
    /// pictures are kept there.
    #[test]
    fn everything_has_the_room_that_it_needs() {
        // All tests have the same language, so the other one needs a process of its own.
        const ENGLISH: &str = "DOBONGZIP_FORM_ENGLISH";
        let is_english = std::env::var_os(ENGLISH).is_some();
        let other = (!is_english).then(|| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "mediaform::tests::everything_has_the_room_that_it_needs"]).env(ENGLISH, "1").stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        });
        dz_engine::lang::set_english(is_english);
        let shots = std::env::var_os("DOBONGZIP_FORM_SHOTS").map(PathBuf::from);
        let _imaging = shots.is_some().then(crate::decode::ImagingThread::new);
        let keep = |desk: &Desk, name: String| {
            if let Some(folder) = &shots {
                let language = if is_english { "en" } else { "ko" };
                crate::gfx::encode_png(&desk.c.read_pixels().unwrap(), &folder.join(format!("{language}-{name}.png"))).unwrap();
            }
        };
        for (design, theme, scale) in [(Design::Default, LIGHT, 1.0), (Design::Default, DARK, 1.5), (Design::Classic, LIGHT, 1.25), (Design::Classic, DARK, 2.0)] {
            for (kind, expert) in KINDS.into_iter().flat_map(|kind| [(kind, false), (kind, true)]) {
                for is_part in [false, true] {
                    let initial_trim = is_part.then_some((Some(83.4), Some(125.0)));
                    let input = MediaInput { can_fast_copy: true, initial_trim, ..input(kind) };
                    let mut desk = Desk::new(form_with(input.clone(), expert, EncoderSupport::ALL), design, theme, scale);
                    for preset in Preset::all(kind) {
                        desk.window.form.choose(*preset);
                        desk.window.form.fast = !desk.window.form.fast;
                        // Nothing moves when there is a limit for the size.
                        desk.window.form.details.target_mb = Some(25);
                        desk.frame();
                        desk.check_height();
                        if expert && *preset == Preset::Mp4 {
                            keep(&desk, format!("{design:?}-{scale}-{kind:?}-{}-limit", if is_part { "part" } else { "all" }));
                        }
                        desk.window.form.details.target_mb = None;
                        desk.frame();
                        desk.check_height();
                        // It never changes its size only because of that.
                        assert!(desk.state.later.is_empty());
                        if expert || *preset == Preset::Mp4 {
                            keep(&desk, format!("{design:?}-{scale}-{kind:?}-{}-{}-{preset:?}", if expert { "expert" } else { "few" }, if is_part { "part" } else { "all" }));
                        }
                    }
                    desk.window.form.start.set("x");
                    desk.frame();
                    desk.check_height();
                    for tool in [Tool::Missing(None), Tool::Missing(Some("연결하지 못했습니다.\n나중에 다시 해 보세요.".into()))] {
                        let mut form = MediaForm::with(input.clone(), config(expert), without_ffmpeg());
                        form.tool = tool;
                        let mut desk = Desk::new(form, design, theme, scale);
                        desk.frame();
                        desk.check_height();
                    }
                    for support in [EncoderSupport::default(), NO_GPU, EncoderSupport { libx265: false, ..EncoderSupport::ALL }] {
                        let mut desk = Desk::new(form_with(input.clone(), expert, support), design, theme, scale);
                        desk.frame();
                        desk.check_height();
                        if expert && kind == FormKind::Video && support.libx264 && !support.libx265 {
                            keep(&desk, format!("{design:?}-{scale}-without-hevc-{is_part}"));
                        }
                    }
                }
            }
        }
        window::set_design(Design::Default);
        crate::gfx::shutdown();
        if let Some(other) = other {
            let output = other.wait_with_output().unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && said.contains("1 passed"), "{said}");
        }
    }

    #[test]
    fn texts_fit_in_both_languages() {
        let c = Canvas::offscreen(WIDTH, 100.0, 1.0).unwrap();
        let both = |text: Text| [text.0, text.1];
        // Whoever is no expert has less room.
        const INNER: f32 = WIDTH - 48.0;
        for kind in KINDS {
            let mut rest = Preset::all(kind);
            for count in Preset::rows(kind) {
                let (some, others) = rest.split_at(*count);
                rest = others;
                let tile = tile_width(INNER, *count) - 24.0;
                for preset in some {
                    let (title, detail) = preset.texts();
                    for (text, font) in both(title).into_iter().map(|text| (text, STRONG)).chain([detail, NOT_POSSIBLE].into_iter().flat_map(both).map(|text| (text, SMALL))) {
                        assert!(c.text_width(text, font) <= tile, "{text}: {} in {tile}", c.text_width(text, font));
                    }
                }
            }
        }
        assert!(both(FAST).iter().all(|text| c.text_width(text, BODY) <= INNER - MARK));
        // Experts have both next to each other. The reasons why there is no such choice stand behind it where it has a row for itself.
        for (fast, gpu) in both(FAST).into_iter().zip(both(ON_GPU)) {
            let widths = [fast, gpu].map(|text| MARK + c.text_width(text, BODY));
            assert!(widths[0] + COLUMN_GAP + widths[1] <= WIDE - 48.0, "{gpu}: {widths:?}");
        }
        let mut form = form_with(MediaInput { can_fast_copy: true, initial_trim: Some((Some(1.0), Some(3.0))), ..input(FormKind::Video) }, true, EncoderSupport::ALL);
        form.fast = true;
        let mut reasons = vec![form.why_no_gpu().unwrap()];
        form.details.target_mb = Some(10);
        reasons.push(form.why_no_gpu().unwrap());
        for reason in reasons {
            for (label, reason) in both(ON_GPU).into_iter().zip(both(reason)) {
                assert!(MARK + c.text_width(label, BODY) + 8.0 + c.text_width(&format!("·  {reason}"), SMALL) <= INNER, "{reason}");
            }
        }
        use Problem::*;
        for problem in [NoTool, Asking, NoEncoder, Start, End, Order, Beyond, TooShort, Several, UnknownLength, TooLong] {
            for text in KINDS.into_iter().flat_map(|kind| both(problem.text(kind))) {
                assert!(c.paragraph_height(INNER, text, SMALL, 17.0, 9) <= SAID, "{text}");
            }
        }
        // Next to the button for it, which is the widest in English.
        for text in both(TOOL_IS) {
            assert!(c.paragraph_height(INNER - 76.0 - 12.0 - 120.0, text, SMALL, 17.0, 9) <= 34.0, "{text}");
        }

        // The choices of experts. Each has some room to its left and right, also when it is written in bold.
        let wide = WIDE - 48.0;
        let (half, whole) = ((wide - COLUMN_GAP) / 2.0 - LABEL, wide - LABEL);
        let fit = |names: &[Text], room: f32| {
            for text in names.iter().copied().flat_map(both) {
                let (width, cell) = (c.text_width(text, STRONG), (room - 6.0) / names.len() as f32);
                assert!(width + 4.0 <= cell, "{text}: {width} in {cell}");
            }
        };
        for names in [&CODEC_NAMES.map(Text::same)[..], &QUALITY_NAMES, &HEIGHT_NAMES, &MOST_FPS_NAMES, &LOOP_NAMES, &CHANNEL_NAMES, &SAMPLE_NAMES] {
            fit(names, half);
        }
        for names in [&FAST_SOUND_NAMES[..], &WIDTH_NAMES, &SIZE_NAMES] {
            fit(names, whole);
        }
        // These share a row.
        fit(&SOUND_NAMES, SOUND_WIDTH - LABEL);
        fit(&SIZE_NAMES, wide - SOUND_WIDTH - SOUND_GAP - SIZE_LABEL);
        assert!(both(SIZE_LIMIT).iter().all(|text| c.text_width(text, BODY) + 6.0 <= SIZE_LABEL));
        assert!([BY_SIZE, ALWAYS_48].into_iter().flat_map(both).all(|text| c.text_width(text, BODY) + 8.0 <= half));
        for label in [CODEC, QUALITY, RESOLUTION, FPS_LIMIT, SOUND, LOOP, SPEED, WIDTH_LIMIT, BITRATE, CHANNELS, SAMPLING, SIZE_LIMIT].into_iter().flat_map(both) {
            assert!(c.text_width(label, BODY) + 6.0 <= LABEL, "{label}: {}", c.text_width(label, BODY));
        }
        // Behind the two fields for the times.
        for (from, to) in [("시작", "끝"), ("Start", "End")] {
            let taken = LABEL + FIELD + 14.0 + c.text_width(to, BODY) + 10.0 + FIELD + 12.0;
            let at = (from == "Start") as usize;
            assert!(c.text_width(both(KEYS_SHORT)[at], SMALL) <= INNER - taken, "{from}: {} in {}", c.text_width(both(KEYS_SHORT)[at], SMALL), INNER - taken);
            assert!(c.text_width(both(KEYS)[at], SMALL) <= wide - taken, "{from}: {} in {}", c.text_width(both(KEYS)[at], SMALL), wide - taken);
        }
        drop(c);
        crate::gfx::shutdown();
    }

    #[test]
    fn media_request_maps_cleanly_to_encode_options_and_runs_in_job() {
        // What somebody gets who only chooses the smaller one.
        let mut small = form(input(FormKind::Video));
        small.choose(Preset::Mp4Small);
        let opts = to_encode_options(&small.request().unwrap());
        assert_eq!((opts.preset, opts.quality, opts.max_height), (encode::Preset::Mp4Small, encode::Quality::Small, encode::MaxHeight::P1080));

        // End-to-end: MediaRequest -> build_requests -> job::Job -> encode::encode with real FFmpeg.
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = crate::stream::tests::Folder::new("mediaform-e2e");
        let clip = folder.0.join("sample.mp4");
        let status = ffmpeg::quiet(&tool)
            .args(["-f", "lavfi", "-i", "testsrc2=s=160x120:r=10:d=2", "-f", "lavfi", "-i", "sine=f=440:d=2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-y"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success());

        let request = MediaRequest {
            sources: vec![clip.clone().into()],
            kind: FormKind::Video,
            duration: Some(2.0),
            preset: Preset::SoundMp3,
            codec: VideoCodec::H264,
            quality: Quality::Usual,
            max_height: None,
            max_fps: None,
            mute: false,
            audio_kbps: 128,
            mono: false,
            sample_rate: None,
            trim: Some((Some(0.2), Some(1.4))),
            crop: None,
            fast_copy: false,
            fps: 15,
            max_width: Some(480),
            loop_once: false,
            hw_encode: false,
            target_mb: None,
            folder: Some(folder.0.clone()),
            ffmpeg: tool,
        };
        let requests = build_requests(request);
        let job = crate::job::Job::start(requests, Config::default(), Waker::none(), None);
        let since = Instant::now();
        while !job.state().finished {
            assert!(since.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(20));
        }
        let state = job.state();
        assert_eq!(state.reports.len(), 1);
        let done = state.reports[0].result.as_ref().unwrap();
        let converted = done.converted.as_ref().unwrap();
        assert!(converted.output.is_file() && converted.output.extension().and_then(|e| e.to_str()) == Some("mp3"));
        assert!(converted.source_bytes > 0 && converted.output_bytes > 0 && converted.note.is_none());
    }

    /// The whole way of a film in an archive with a password: from the window to the new file.
    #[test]
    fn a_film_in_an_archive_goes_next_to_that() {
        use crate::encode::{tests::packed, ArchiveSource};
        use dz_engine::create::{Kind as Format, Level};
        let folder = crate::stream::tests::Folder::new("mediaform-packed");
        let clip = folder.write("속/여행.mp4", "x");
        let tool = ffmpeg::find(None);
        if let Some(tool) = &tool {
            let how = ["-f", "lavfi", "-i", "testsrc2=s=160x120:r=10:d=2", "-f", "lavfi", "-i", "sine=f=440:d=2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-y"];
            assert!(ffmpeg::quiet(tool).args(how).arg(&clip).status().unwrap().success());
        }
        let path = folder.pack(&[clip.parent().unwrap().to_path_buf()], "묶음.zip", Format::Zip, |o| (o.level, o.password) = (Level::Fast, Some("key1".into())));
        let packed = packed(&path, "여행.mp4", Some("key1"));
        let source = MediaSource::Archive(packed.clone());
        let input = || MediaInput { sources: vec![source.clone()], duration: None, ..input(FormKind::Video) };

        // It says where the new file goes, and never that this is the folder of the original.
        let mut form = form(input());
        assert_eq!(form.shown_folder(), Some(folder.0.as_path()));
        assert_eq!(super::tests::form(super::tests::input(FormKind::Video)).shown_folder(), None);
        // Nested ones lie in a temporary folder, and what counts then is the one around them.
        let nested = MediaSource::Archive(ArchiveSource { folder: r"D:\영상".into(), ..packed.clone() });
        assert_eq!(super::tests::form(MediaInput { sources: vec![nested], ..input() }).shown_folder(), Some(Path::new(r"D:\영상")));
        form.folder = Some(r"E:\새 폴더".into());
        assert_eq!(form.shown_folder(), Some(Path::new(r"E:\새 폴더")));
        form.folder = None;
        // Music keeps its format here as well.
        let song = MediaSource::Archive(ArchiveSource { name: "노래.FLAC".into(), ..packed.clone() });
        assert_eq!(super::tests::form(MediaInput { sources: vec![song], initial_trim: Some((Some(1.0), None)), ..super::tests::input(FormKind::Audio) }).preset, Preset::Flac);
        let mut desk = Desk::new(MediaForm::with(input(), config(false), tools(EncoderSupport::ALL)), Design::Default, LIGHT, 1.0);
        (0..3).for_each(|_| desk.frame());
        desk.check_height();
        drop(desk);
        crate::gfx::shutdown();

        let Some(tool) = tool else { return };
        form.probe_in_background(Waker::none());
        until(&mut form, |form| form.probe.is_none());
        assert!(form.input.duration.is_some_and(|d| (d - 2.0).abs() < 0.1) && form.input.can_fast_copy);
        part(&mut form, "0.5", "1.5");
        let request = MediaRequest { ffmpeg: tool, ..form.request().unwrap() };
        assert_eq!((request.folder.as_ref(), &request.sources), (None, &vec![source]));
        let before = std::fs::read(&path).unwrap();
        let requests = build_requests(request);
        let [Request::Convert(convert)] = requests.as_slice() else { panic!() };
        assert_eq!((convert.display_name.as_str(), convert.size, &convert.source), ("여행.mp4", packed.size, &path.join("여행.mp4")));
        let job = crate::job::Job::start(requests, Config::default(), Waker::none(), None);
        let since = Instant::now();
        while !job.state().finished {
            assert!(since.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(5));
        }
        let state = job.state();
        let done = state.reports[0].result.as_ref().unwrap().converted.clone().unwrap();
        assert_eq!((state.name.as_str(), state.reports[0].name().as_str()), ("여행.mp4", "여행.mp4"));
        assert_eq!((done.output.parent(), Some(done.source_bytes)), (Some(folder.0.as_path()), packed.size));
        assert!((encode::probe_source_with(&done.output.into(), &Control::default()).duration.unwrap() - 1.0).abs() < 0.11 && std::fs::read(&path).unwrap() == before);
    }
}
