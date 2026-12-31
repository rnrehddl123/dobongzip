//! Films that Windows cannot play by itself. If ffmpeg is on this computer, it turns them into something that Windows can
//! play, while they are running. This program does not bring it along: it is several times as large as everything else.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::ops::Range;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;
use dz_engine::util;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::*;

use crate::containers::{Mender, SILENCE};
use crate::loopback::Server;
use crate::portable;
use crate::stream::{stopped, Source, HEARS_AFTER};
use crate::task::spawn;
use crate::window::Waker;

const NAME: &str = "ffmpeg.exe";

/// Where it lies after this program has brought it here.
pub fn own_place() -> PathBuf {
    portable::current().map_or_else(|| util::app_data_dir().join("tools"), |own| own.root().join("tools").join("ffmpeg")).join(NAME)
}

/// The place that the user has chosen comes first.
pub fn find(chosen: Option<&Path>) -> Option<PathBuf> {
    let known = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let path = std::env::var_os("PATH").unwrap_or_default();
    places(chosen, &own_place(), &path, &known).into_iter().find(|p| p.is_file())
}

/// Wherever it may be, the best place first.
fn places(chosen: Option<&Path>, own: &Path, path: &OsStr, known: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<PathBuf> {
    let mut all = Vec::new();
    // Either the program itself or a folder with it.
    if let Some(chosen) = chosen.filter(|c| c.is_absolute()) {
        all.extend([chosen.to_path_buf(), chosen.join(NAME), chosen.join("bin").join(NAME)]);
        if chosen.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
            all.truncate(1);
        }
    }
    all.push(own.to_path_buf());
    // Never the folder that somebody happens to be in.
    all.extend(std::env::split_paths(path).filter(|folder| folder.is_absolute()).map(|folder| folder.join(NAME)));
    if let Some(local) = known("LOCALAPPDATA") {
        let winget = local.join(r"Microsoft\WinGet");
        all.push(winget.join("Links").join(NAME));
        let inside = |folder: PathBuf| std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path());
        for package in inside(winget.join("Packages")).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().contains("FFmpeg"))) {
            all.extend(inside(package).map(|version| version.join("bin").join(NAME)));
        }
    }
    if let Some(programs) = known("ProgramFiles") {
        all.extend([programs.join(r"WinGet\Links").join(NAME), programs.join(r"ffmpeg\bin").join(NAME)]);
    }
    let scoop = [known("SCOOP"), known("USERPROFILE").map(|p| p.join("scoop")), known("SCOOP_GLOBAL"), known("ProgramData").map(|p| p.join("scoop"))];
    all.extend(scoop.into_iter().flatten().map(|folder| folder.join(r"apps\ffmpeg\current\bin").join(NAME)));
    if let Some(data) = known("ProgramData") {
        all.push(data.join(r"chocolatey\bin").join(NAME));
    }
    all
}

/// What ffmpeg reads from. It never opens a file by its name: there may be another one in its place by now, and Windows goes
/// on with the one that was opened at first.
#[derive(Clone)]
pub enum Input {
    #[cfg(test)]
    File(PathBuf),
    Served(Arc<Server>),
}

impl Input {
    fn argument(&self) -> OsString {
        match self {
            // Otherwise a part of the name could be mistaken for the kind of an address.
            #[cfg(test)]
            Input::File(path) => [OsStr::new("file:"), path.as_os_str()].into_iter().collect(),
            Input::Served(server) => server.address().into(),
        }
    }

    /// Nothing that is written in a film leads to any other place than this.
    fn protocols(&self) -> &'static str {
        match self {
            #[cfg(test)]
            Input::File(_) => "file,pipe",
            Input::Served(_) => "http,tcp,pipe",
        }
    }

    /// See [`Server::failures`].
    fn failures(&self) -> u64 {
        match self {
            #[cfg(test)]
            Input::File(_) => 0,
            Input::Served(server) => server.failures(),
        }
    }
}

/// Kinds of files that are films or music. Some files are only lists of others, anywhere in the world, and are not to be followed.
pub const FILMS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,asf,flv,mpeg,mpegts,mpegvideo,ogg,h264,hevc,rm,mp3,flac,wav,ape,aac";

/// Without a window of its own, and without anything to read or to write yet.
pub fn quiet(tool: &Path) -> Command {
    let mut command = Command::new(tool);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // The film is on this computer, and nothing about it is to be written down.
    for name in ["http_proxy", "https_proxy", "all_proxy", "FFREPORT"] {
        command.env_remove(name);
    }
    command.args(["-hide_banner", "-nostdin"]);
    command
}

/// Reads the film from about `from` seconds on.
fn command(tool: &Path, input: &Input, from: f64) -> Command {
    reading(tool, input, from, &[])
}

/// The same, and `how` it is to be read.
fn reading(tool: &Path, input: &Input, from: f64, how: &[&str]) -> Command {
    let mut command = quiet(tool);
    if from > 0.0 {
        command.args(["-ss", &format!("{from:.3}")]);
    }
    command.args(how);
    command.args(["-protocol_whitelist", input.protocols(), "-format_whitelist", FILMS, "-i"]).arg(input.argument());
    command
}

/// A program that ends when nobody needs it any more, even if this one is ended by force. What is called ffmpeg may only be a
/// small program that starts the real one, so everything that it has started ends as well.
pub struct Worker {
    pub child: Child,
    /// Whatever belongs to it ends when this is closed.
    job: Job,
}

struct Job(HANDLE);

impl Drop for Job {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

unsafe impl Send for Worker {}

impl Worker {
    /// Fails if nobody could be sure that it ends.
    pub fn start(mut command: Command) -> io::Result<Worker> {
        let job = unsafe {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let job = Job(CreateJobObjectW(None, None)?);
            SetInformationJobObject(job.0, JobObjectExtendedLimitInformation, &limits as *const _ as _, size_of_val(&limits) as u32)?;
            job
        };
        let mut worker = Worker { child: command.spawn()?, job };
        let assigned = unsafe { AssignProcessToJobObject(worker.job.0, HANDLE(worker.child.as_raw_handle())) };
        // One that is over already does not have to be watched.
        if assigned.is_err() && matches!(worker.child.try_wait(), Ok(None)) {
            assigned?;
        }
        Ok(worker)
    }

    /// Together with everything that it has started, it gets no more memory than this.
    pub fn allow_memory(&self, bytes: u64) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION { JobMemoryLimit: bytes as usize, ..Default::default() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY;
        unsafe { SetInformationJobObject(self.job.0, JobObjectExtendedLimitInformation, &limits as *const _ as _, size_of_val(&limits) as u32)? };
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The others first: they may hold on to what this one was writing into.
        let _ = unsafe { TerminateJobObject(self.job.0, 1) };
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- what there is in a film ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct About {
    format: String,
    /// In seconds.
    pub duration: Option<f64>,
    /// What the clock of the film says at its beginning.
    start: f64,
    pub video: Option<Video>,
    /// The best track for sound.
    pub audio: Option<Audio>,
    /// All tracks for sound, in the order of the file. What they are called is written in `tracks`.
    pub audios: Vec<Audio>,
    pub subtitles: Vec<Embedded>,
    /// Everything that is said about each of its tracks, and their titles.
    pub tracks: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Video {
    index: u32,
    codec: String,
    /// "yuv420p10le"
    pixels: String,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Audio {
    index: u32,
    channels: u32,
}

/// Subtitles that lie in the film itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Embedded {
    /// Counts only subtitles.
    pub number: u32,
    /// Three letters, or none.
    pub language: String,
    pub title: String,
    pub is_default: bool,
}

/// A question to ffmpeg. Perhaps nobody wants to hear the answer any more before it is there.
#[derive(Default)]
pub struct Inquiry(Mutex<(bool, Option<Worker>)>);

impl Inquiry {
    /// Ends ffmpeg, now or as soon as it begins.
    pub fn stop(&self) {
        let mut state = lock(&self.0);
        state.0 = true;
        let worker = state.1.take();
        drop(state);
        drop(worker);
    }

    pub fn is_stopped(&self) -> bool {
        lock(&self.0).0
    }
}

/// Nobody has more to say about a film.
const MOST_SAID: u64 = 256 << 10;

/// Asks ffmpeg. May have to wait until enough of the film is there. `None` if that is no film, or if nobody waits any more.
pub fn inquire(tool: &Path, input: &Input, inquiry: &Inquiry) -> Option<About> {
    let mut command = command(tool, input, 0.0);
    command.stderr(Stdio::piped());
    let mut worker = Worker::start(command).ok()?;
    let complaints = worker.child.stderr.take()?;
    let mut state = lock(&inquiry.0);
    if state.0 {
        return None;
    }
    state.1 = Some(worker);
    drop(state);
    // It complains that nothing is to be done with the film, but not before it has told everything. So what it says about
    // itself in the end does not mean anything here.
    let mut said = Vec::new();
    let read = complaints.take(MOST_SAID).read_to_end(&mut said);
    let worker = lock(&inquiry.0).1.take();
    drop(worker);
    if read.is_err() || inquiry.is_stopped() {
        return None;
    }
    Some(read_about(&String::from_utf8_lossy(&said))).filter(|about| about.video.is_some() || about.audio.is_some())
}

#[cfg(test)]
pub fn look_into(tool: &Path, input: &Input) -> Option<About> {
    inquire(tool, input, &Inquiry::default())
}

fn seconds(text: &str) -> Option<f64> {
    text.trim().split(':').try_fold(0.0, |sum, part| Some(sum * 60.0 + part.parse::<f64>().ok()?))
}

fn read_about(text: &str) -> About {
    /// Letters can be read out of these, but not out of pictures.
    const LETTERS: [&str; 8] = ["subrip", "ass", "ssa", "mov_text", "webvtt", "text", "srt", "sami"];
    let mut about = About::default();
    let (mut subtitles, mut in_track, mut in_subtitle, mut has_default_audio) = (0, false, false, false);
    // How far the track is indented that was named last. Whatever belongs to it is further in.
    let mut indent = 0;
    for line in text.lines() {
        let own_indent = line.len() - line.trim_start().len();
        let line = line.trim();
        in_track &= line.is_empty() || own_indent > indent;
        in_subtitle &= in_track;
        if line.starts_with("Output #") {
            // What follows is not about the film any more.
            break;
        }
        if let Some(rest) = line.strip_prefix("Input #0, ") {
            about.format = rest.split(", from ").next().unwrap_or_default().to_string();
        } else if let Some(rest) = line.strip_prefix("Duration: ") {
            for (at, part) in rest.split(", ").enumerate() {
                if at == 0 {
                    about.duration = seconds(part).filter(|d| *d > 0.0);
                } else if let Some(start) = part.strip_prefix("start: ") {
                    about.start = start.parse().unwrap_or(0.0);
                }
            }
        } else if let Some(rest) = line.strip_prefix("Stream #0:") {
            indent = own_indent;
            // "1[0x2](kor): Audio: aac (LC), 48000 Hz (default)"
            let Some((place, what)) = rest.split_once(": ") else { continue };
            let digits = place.len() - place.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let Ok(index) = place[..digits].parse::<u32>() else { continue };
            let is_default = what.contains("(default)");
            about.tracks.push((rest.to_string(), String::new()));
            (in_track, in_subtitle) = (true, false);
            if let Some(video) = what.strip_prefix("Video: ") {
                // The cover of an album is a track with one picture.
                if about.video.is_none() && !video.contains("(attached pic)") {
                    about.video = Some(read_video(index, video));
                }
            } else if let Some(audio) = what.strip_prefix("Audio: ") {
                let own = Audio { index, channels: channels(audio) };
                about.audios.push(own);
                if about.audio.is_none() || is_default && !has_default_audio {
                    about.audio = Some(own);
                    has_default_audio |= is_default;
                }
            } else if let Some(kind) = what.strip_prefix("Subtitle: ") {
                let kind = kind.split([' ', ',']).next().unwrap_or_default();
                if LETTERS.contains(&kind) {
                    in_subtitle = true;
                    let language = place.split_once('(').and_then(|(_, l)| l.strip_suffix(')')).filter(|l| *l != "und");
                    let language = language.unwrap_or_default().to_string();
                    about.subtitles.push(Embedded { number: subtitles, language, is_default, title: String::new() });
                }
                subtitles += 1;
            }
        } else if let Some(("title", value)) = line.split_once(':').filter(|_| in_track).map(|(name, value)| (name.trim(), value.trim())) {
            if let Some((_, title)) = about.tracks.last_mut() {
                *title = value.to_string();
            }
            if let Some(subtitle) = about.subtitles.last_mut().filter(|_| in_subtitle) {
                subtitle.title = value.to_string();
            }
        }
    }
    about
}

/// "h264 (High) (avc1 / 0x31637661), yuv420p(tv, progressive), 1280x720 [SAR 1:1 DAR 16:9], 30 fps"
fn read_video(index: u32, text: &str) -> Video {
    let mut video = Video { index, codec: text.split([' ', ',']).next().unwrap_or_default().to_string(), ..Default::default() };
    // Commas in brackets do not count.
    let (mut depth, mut parts) = (0u32, vec![String::new()]);
    for letter in text.chars() {
        match letter {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => parts.push(String::new()),
            _ if depth == 0 => parts.last_mut().unwrap().push(letter),
            _ => {}
        }
    }
    for part in parts.iter().skip(1).map(|p| p.trim()) {
        let size = part.split(' ').next().unwrap_or_default().split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
        if let Some((width, height)) = size {
            (video.width, video.height) = (width, height);
            break;
        }
        if video.pixels.is_empty() {
            video.pixels = part.to_string();
        }
    }
    video
}

/// "dts (DCA) (DTS-HD MA), 48000 Hz, 5.1(side), s32p (24 bit)"
pub fn channels(text: &str) -> u32 {
    let layout = text.split(", ").skip_while(|part| !part.ends_with(" Hz")).nth(1).unwrap_or_default();
    match layout.split('(').next().unwrap_or_default() {
        "mono" => 1,
        "stereo" | "downmix" | "binaural" => 2,
        "quad" => 4,
        "hexagonal" => 6,
        "octagonal" | "cube" => 8,
        // "7.1", "5.1.4", "3 channels"
        numbers => numbers.split(['.', ' ']).map_while(|n| n.parse::<u32>().ok()).sum::<u32>().max(1),
    }
}

impl About {
    /// Whether the pictures can go into the new film as they are.
    pub fn can_be_copied(&self) -> bool {
        self.video.as_ref().is_some_and(Video::may_be_copied)
    }

    /// More than two of them come out as six. Windows does not know anything else.
    fn has_many_channels(&self) -> bool {
        self.audio.is_some_and(|audio| audio.channels > 2)
    }
}

impl Video {
    /// Windows knows what is in it, or at least may do so. Then only the box around it has to be changed.
    fn may_be_copied(&self) -> bool {
        match self.codec.as_str() {
            "h264" => matches!(self.pixels.as_str(), "yuv420p" | "yuvj420p" | "nv12"),
            "hevc" | "av1" => self.pixels.starts_with("yuv420p"),
            _ => false,
        }
    }

    /// Which of [`ON_CARD`] it is, if a graphics card may know how to unpack it. None of them does that with finer colors than
    /// these, and trying it would only take time.
    fn on_card(&self) -> Option<usize> {
        let kind = ON_CARD.iter().position(|kind| *kind == self.codec)?;
        matches!(self.pixels.as_str(), "yuv420p" | "yuv420p10le").then_some(kind)
    }

    /// Graphics cards refuse tiny films, and that says nothing about the next one.
    fn is_usual(&self) -> bool {
        self.width.min(self.height) >= 240
    }
}

// ---- turning it into something else ----

/// How the pictures get into the new film.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Copy,
    /// One of [`ENCODERS`].
    Encode(usize),
}

/// The first three need a graphics card of their maker. They are asked for good pictures instead of a fixed size.
const ENCODERS: [&[&str]; 4] = [
    &["h264_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", "21", "-b:v", "0"],
    &["h264_qsv", "-preset", "veryfast", "-global_quality", "22"],
    &["h264_amf", "-quality", "speed", "-rc", "cqp", "-qp_i", "21", "-qp_p", "23"],
    &["libx264", "-preset", "ultrafast", "-crf", "20"],
];
/// Takes the work of the processor alone, which is not up to pictures of any size.
const SOFTWARE: usize = ENCODERS.len() - 1;

/// The one that has worked last.
static GOOD: AtomicUsize = AtomicUsize::new(0);

fn ways(about: &About, may_copy: bool) -> Vec<Way> {
    let Some(video) = &about.video else { return vec![Way::Copy] };
    let good = GOOD.load(Ordering::Relaxed);
    let encoders = std::iter::once(good).chain((0..ENCODERS.len()).filter(|i| *i != good)).map(Way::Encode);
    (may_copy && video.may_be_copied()).then_some(Way::Copy).into_iter().chain(encoders).collect()
}

/// Unpacking these is so much work for the processor that the graphics card is asked first. All others are left to the processor.
const ON_CARD: [&str; 3] = ["hevc", "av1", "vp9"];
/// Those that the card of this computer has failed at. That does not have to be found out again for every jump in a film.
static REFUSED: [AtomicBool; ON_CARD.len()] = [const { AtomicBool::new(false) }; ON_CARD.len()];
/// A card that does not know a film says so for every single picture, and ffmpeg goes on until the end of the film with that. Whoever
/// has complained that much without having shown anything is not going to.
const MOST_COMPLAINTS: usize = 16 << 10;

/// Every way to go, and whether the graphics card unpacks the film. Wherever it does, the same comes once more without it.
fn attempts(ways: &[Way], may_use_card: bool) -> Vec<(Way, bool)> {
    let both = |way: &Way| [(*way, true), (*way, false)].into_iter().filter(move |(way, on_card)| !on_card || may_use_card && *way != Way::Copy);
    ways.iter().flat_map(both).collect()
}

/// Whoever wants to be in front of this place gets the film from its very beginning.
const FROM_THE_BEGINNING: f64 = 0.5;

/// Where ffmpeg has to begin, so that everything is there at `from`.
fn begins_at(about: &About, from: f64) -> f64 {
    // These files have no list of the places where pictures begin. ffmpeg takes the next one instead of the one before.
    let is_without_list = matches!(about.format.as_str(), "mpegts" | "mpeg");
    if from < FROM_THE_BEGINNING { 0.0 } else { (from - if is_without_list { 4.0 } else { 0.0 }).max(0.0) }
}

/// What comes after the film. The new one keeps the times of the old one: pictures that are
/// copied begin where they can, and that is not where the sound begins.
fn arguments(about: &About, way: Way) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    let mut add = |words: &[&str]| all.extend(words.iter().map(|w| w.to_string()));
    if let Some(video) = &about.video {
        add(&["-map", &format!("0:{}", video.index), "-c:v"]);
        match way {
            Way::Copy => add(&["copy"]),
            Way::Encode(encoder) => {
                add(ENCODERS[encoder]);
                add(&["-pix_fmt", "yuv420p", "-g", "60"]);
                // Encoders need even sizes.
                let (w, h) = (video.width, video.height);
                if encoder == SOFTWARE && w.max(h) > 1920 {
                    add(&["-vf", if w >= h { "scale=1920:-2" } else { "scale=-2:1920" }]);
                } else if w % 2 + h % 2 > 0 {
                    add(&["-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2"]);
                }
            }
        }
        // Windows only knows this name for it.
        if way == Way::Copy && video.codec == "hevc" {
            add(&["-tag:v", "hvc1"]);
        }
    }
    if let Some(audio) = about.audio {
        let (count, rate) = if about.has_many_channels() { ("6", "384k") } else { ("2", "192k") };
        // The usual way of packing it takes three times as long, and longer than everything else if pictures are only copied.
        add(&["-map", &format!("0:{}", audio.index), "-c:a", "aac", "-aac_coder", "fast", "-b:a", rate, "-ar", "48000", "-ac", count]);
    }
    add(&["-map_metadata", "-1", "-map_chapters", "-1", "-copyts", "-avoid_negative_ts", "disabled", "-use_editlist", "0"]);
    add(&["-frag_duration", "1000000", "-f", "mp4", "-movflags", "frag_keyframe+empty_moov+default_base_moof+frag_discont", "pipe:1"]);
    all
}

/// Makes the new film out of the old one.
fn making(tool: &Path, input: &Input, about: &About, from: f64, way: Way, on_card: bool) -> Command {
    let mut command = reading(tool, input, begins_at(about, from), if on_card { &["-hwaccel", "d3d11va"] } else { &[] });
    command.args(["-loglevel", "error"]).args(arguments(about, way)).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

/// The new film while it is being made. It has no size until it is complete.
pub struct Bridge(Arc<Shared>);

struct Shared {
    buffer: Mutex<Buffer>,
    /// More is there, or there is room for more.
    changed: Condvar,
    worker: Mutex<Option<Worker>>,
    /// Where in the old film somebody wants to be.
    wanted: f64,
    /// What the clock of the old film says at its beginning.
    start: f64,
    has_pictures: bool,
    silence: &'static [u8],
    waker: Waker,
}

#[derive(Default)]
struct Buffer {
    /// With where each of them begins.
    parts: VecDeque<(u64, Vec<u8>)>,
    end: u64,
    /// Everything until there has been read.
    read: u64,
    /// Everything until there may be read soon, because somebody was sent there.
    sent: u64,
    /// What has to stay until he gets there.
    stay: Option<Stay>,
    /// The same for the place where he goes as soon as he is there. Nobody looks for that before he was sent on.
    waits: Option<Range<u64>>,
    /// Who has read last.
    reader: Reader,
    mender: Mender,
    is_over: bool,
    is_closed: bool,
    /// Nobody wants to have more than what is there.
    is_enough: bool,
    /// The graphics card does not know this film.
    is_refused: bool,
    /// Nothing has come out, and this is why.
    trouble: Option<String>,
    /// How it has ended, if nobody has stopped it.
    how: Option<End>,
}

/// All that is read between one jump and the next has the same switch to stop it. This is where that switch lies.
type Reader = usize;

fn reader_of(stop: &AtomicBool) -> Reader {
    std::ptr::from_ref(stop) as Reader
}

/// Somebody was sent to another place. Others who do not know that yet may read on, and what is needed there would go away for it.
#[derive(Clone, Copy, Debug)]
struct Stay {
    from: u64,
    until: u64,
    /// Whoever has read before that is not the one who was sent.
    before: Reader,
}

impl Stay {
    /// Nobody needs it any more: he is there, or has gone so far beyond it that he will never come.
    fn is_over(&self, reader: Reader, at: u64, end: u64) -> bool {
        reader != self.before && at < self.until && end > self.from || is_too_far(self.from, end)
    }
}

/// So much is not kept for anybody.
fn is_too_far(from: u64, end: u64) -> bool {
    end > from + BEHIND + AHEAD
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// Everything until the end of the film is there.
    Whole,
    /// Something has come out, but it broke off somewhere.
    Broken,
}

impl Buffer {
    fn is_wanted_no_more(&self) -> bool {
        self.is_closed || self.is_enough
    }

    /// Somebody who waits for the beginning has to look again.
    fn has_begun(&self) -> (bool, bool) {
        (self.mender.base().is_some(), self.mender.pictures_from.is_some())
    }
}

/// Only so much is made before anybody needs it, and so much is kept for whoever wants to go back a little.
const AHEAD: u64 = 48 << 20;
const BEHIND: u64 = 16 << 20;
/// While somebody goes back, others may still read on, and more goes away for that. So much of it does no harm.
const SEEK_MARGIN: u64 = 2 << 20;
/// Times are rounded, and Windows must not look in front of a picture for that.
const A_LITTLE_LATER: f64 = 0.002;

impl Buffer {
    /// Until where everything has gone away, except for the very beginning.
    fn gone(&self) -> u64 {
        match (self.parts.front(), self.parts.get(1)) {
            (Some((at, part)), Some((next, _))) if at + (part.len() as u64) < *next => *next,
            _ => 0,
        }
    }

    /// From where on everything has to stay for those who are not there yet, if all until `end` has been read.
    fn kept_from(&self, end: u64) -> u64 {
        let waits = self.waits.as_ref().map(|waits| waits.start).filter(|from| !is_too_far(*from, end));
        self.stay.map(|stay| stay.from).into_iter().chain(waits).min().unwrap_or(u64::MAX)
    }

    /// Where the piece ends that has something for this time.
    fn piece_end(&self, time: f64) -> u64 {
        let pieces = &self.mender.pieces;
        let next = pieces.iter().rposition(|piece| piece.time <= time).map_or(0, |own| own + 1);
        pieces.get(next).map_or(self.end, |piece| piece.at)
    }

    /// Where the last piece begins from which on Windows can certainly draw what there is at `place`, see [`Buffer::reaches`].
    fn needed_from(&self, place: f64) -> u64 {
        let (mut from, mut latest) = (0, f64::MIN);
        for pair in self.mender.pieces.windows(2) {
            latest = latest.max(pair[0].time);
            if pair[0].is_key && place >= latest.max(pair[1].time) {
                from = pair[0].at;
            }
        }
        from
    }

    /// Whether Windows finds everything there that it needs for `place`, if all until `read` is read in the meantime.
    fn reaches(&self, place: f64, read: u64) -> bool {
        let pieces = &self.mender.pieces;
        let floor = self.gone().max(read.saturating_sub(BEHIND - SEEK_MARGIN));
        let first = pieces.partition_point(|piece| piece.at < floor);
        if first == 0 {
            // Nothing has gone away, and nothing will.
            return true;
        }
        // Pictures are drawn from the last one on that needs no others, which may be many pieces in front of them. Silence comes
        // before the piece that it belongs to, and times may go back a little. So the first of these pieces is left out.
        let Some(key) = pieces[first..].iter().position(|piece| piece.is_key).map(|more| first + more) else { return false };
        let Some(next) = pieces.get(key + 1) else { return false };
        place >= pieces[..=key].iter().map(|piece| piece.time).fold(next.time, f64::max)
    }
}

impl Bridge {
    /// Goes on from `from` seconds, or a little before. Without `may_copy`, pictures are always made anew.
    pub fn start(tool: &Path, input: &Input, about: &About, from: f64, may_copy: bool, waker: Waker) -> Bridge {
        let silence = SILENCE[about.has_many_channels() as usize];
        let shared = Arc::new(Shared {
            buffer: Mutex::default(),
            changed: Condvar::new(),
            worker: Mutex::default(),
            wanted: from,
            start: about.start,
            has_pictures: about.video.is_some(),
            silence,
            waker,
        });
        let (own, tool, input, about) = (shared.clone(), tool.to_path_buf(), input.clone(), about.clone());
        spawn(move || own.run(&tool, &input, &about, from, may_copy));
        Bridge(shared)
    }

    /// Where in the old film the new one begins, in seconds, and where in the new one the wanted place is. `None` as long as
    /// that is not known.
    pub fn begins(&self) -> Option<(f64, f64)> {
        let buffer = lock(&self.0.buffer);
        let begins = buffer.mender.base()? - self.0.start;
        let pictures = match buffer.mender.pictures_from {
            None if self.0.has_pictures && !buffer.is_over => return None,
            pictures => pictures.unwrap_or(0.0),
        };
        // Windows does not find a place before the first picture, and goes on to the end then. The first pictures of all are
        // there without looking for them.
        let place = (self.0.wanted - begins).max(pictures) + A_LITTLE_LATER;
        Some((begins, if place < 0.12 { 0.0 } else { place }))
    }

    /// Where in the new film `time` of the old one is, if somebody who is at `current` can go there without another beginning.
    /// Whoever hears that is taken to go there as soon as he can, see [`Bridge::gate`]. Windows gives up on the film if anything
    /// is missing on the way.
    pub fn seek_place(&self, time: f64, current: f64) -> Option<f64> {
        let mut buffer = lock(&self.0.buffer);
        if buffer.is_wanted_no_more() {
            return None;
        }
        let begins = buffer.mender.base()? - self.0.start;
        let pictures = match buffer.mender.pictures_from {
            None if self.0.has_pictures => return None,
            pictures => pictures.unwrap_or(0.0),
        };
        // The last piece may have come only halfway, or never get any further.
        let pieces = &buffer.mender.pieces;
        let last = if buffer.how == Some(End::Whole) { buffer.mender.until } else { pieces.get(pieces.len().checked_sub(2)?)?.time };
        let place = time - begins;
        if place > last {
            return None;
        }
        let place = match (place + A_LITTLE_LATER).min(last) {
            place if place >= pictures => place,
            // There is nothing before the first picture of all, and only from zero Windows finds it by itself.
            _ if self.0.wanted < FROM_THE_BEGINNING => 0.0,
            _ => return None,
        };
        // It may still be on its way to a place where nobody has read anything yet.
        let sent = buffer.sent.max(buffer.piece_end(place));
        if !buffer.reaches(place, buffer.read.max(sent).max(buffer.piece_end(current - begins))) {
            return None;
        }
        buffer.sent = sent;
        // Windows first gets to where it was sent before, if it is still on its way there. What is needed there stays as well.
        buffer.waits = Some(buffer.needed_from(place)..buffer.piece_end(place));
        Some(place)
    }

    /// Has to be asked right before the player is really sent to the last place of [`Bridge::seek_place`], with the switch of
    /// those who read until then. False if too much has been read in the meantime, and what is needed there has gone away.
    pub fn gate(&self) -> impl Fn(&AtomicBool) -> bool + 'static {
        let shared = self.0.clone();
        move |now| shared.lets_go(now)
    }

    /// Until where in the old film the new one has been made. That says nothing about how long it will be.
    pub fn made_until(&self) -> Option<f64> {
        let buffer = lock(&self.0.buffer);
        Some(buffer.mender.base()? - self.0.start + buffer.mender.until)
    }

    /// The end of the film is there, and nothing more will follow.
    pub fn is_whole(&self) -> bool {
        lock(&self.0.buffer).how == Some(End::Whole)
    }

    /// Something is there, but it ends where the film does not.
    pub fn is_broken(&self) -> bool {
        lock(&self.0.buffer).how == Some(End::Broken)
    }

    /// Nothing comes out of it, for this reason.
    pub fn trouble(&self) -> Option<String> {
        lock(&self.0.buffer).trouble.clone()
    }

    pub fn source(&self) -> Arc<dyn Source> {
        self.0.clone()
    }

    /// Ends ffmpeg. What there is already can still be read.
    pub fn stop(&self) {
        let mut buffer = lock(&self.0.buffer);
        buffer.is_enough = true;
        drop(buffer);
        self.0.changed.notify_all();
        drop(lock(&self.0.worker).take());
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        lock(&self.0.buffer).is_closed = true;
        self.0.changed.notify_all();
        drop(lock(&self.0.worker).take());
    }
}

impl Shared {
    /// See [`Bridge::gate`].
    fn lets_go(&self, now: &AtomicBool) -> bool {
        let mut buffer = lock(&self.buffer);
        let Some(waits) = buffer.waits.take() else { return true };
        if buffer.gone() > waits.start {
            return false;
        }
        // It has arrived at the place before that, or does not want to go there any more.
        buffer.stay = Some(Stay { from: waits.start, until: waits.end, before: reader_of(now) });
        true
    }

    fn run(&self, tool: &Path, input: &Input, about: &About, from: f64, may_copy: bool) {
        let (mut trouble, mut how) = (String::new(), None);
        let card = about.video.as_ref().and_then(Video::on_card);
        let may_use_card = card.is_some_and(|kind| !REFUSED[kind].load(Ordering::Relaxed));
        // The card does not know this film, or it did not work with its help in this way.
        let (mut is_refused, mut has_failed) = (false, None);
        for (way, on_card) in attempts(&ways(about, may_copy), may_use_card) {
            if on_card && is_refused {
                continue;
            }
            let failures = input.failures();
            let mut worker = match Worker::start(making(tool, input, about, from, way, on_card)) {
                Ok(worker) => worker,
                Err(e) => {
                    trouble = dz_engine::error::os_message(&e);
                    break;
                }
            };
            let (output, complaints) = (worker.child.stdout.take(), worker.child.stderr.take());
            *lock(&self.worker) = Some(worker);
            self.forget();
            if lock(&self.buffer).is_wanted_no_more() {
                // Nobody has seen it when it was looked for.
                drop(lock(&self.worker).take());
            }
            let (has_come, is_whole, said) = std::thread::scope(|scope| {
                // It would stand still if nobody listened to it.
                let listener = scope.spawn(|| self.listen(complaints, on_card));
                let (has_come, is_at_end) = output.map_or((false, false), |output| self.take(output, on_card));
                let is_whole = is_at_end && self.has_ended_well() && input.failures() == failures;
                // Has nobody to talk to any more in any case.
                drop(lock(&self.worker).take());
                (has_come, is_whole, listener.join().unwrap_or_default())
            });
            is_refused |= lock(&self.buffer).is_refused;
            if has_come {
                if !lock(&self.buffer).is_wanted_no_more() {
                    how = Some(if is_whole { End::Whole } else { End::Broken });
                }
                let (is_usual, is_broken) = (about.video.as_ref().is_some_and(Video::is_usual), how == Some(End::Broken));
                if let (Way::Encode(encoder), true) = (way, !is_broken && is_usual) {
                    GOOD.store(encoder, Ordering::Relaxed);
                }
                // It works without the card, or the card has given up in the middle. Whoever presses play goes on without it then.
                let is_to_blame = if on_card { is_broken && input.failures() == failures } else { !is_broken && (is_refused || has_failed == Some(way)) };
                if let Some(kind) = card.filter(|_| is_to_blame && is_usual) {
                    REFUSED[kind].store(true, Ordering::Relaxed);
                }
                trouble.clear();
                break;
            }
            if lock(&self.buffer).is_wanted_no_more() {
                break;
            }
            if on_card {
                has_failed = Some(way);
            }
            trouble = String::from_utf8_lossy(&said).lines().rfind(|l| !l.trim().is_empty()).unwrap_or("nothing came out of it").to_string();
        }
        let mut buffer = lock(&self.buffer);
        (buffer.is_over, buffer.how) = (true, how);
        buffer.trouble = Some(trouble).filter(|t| !t.is_empty());
        drop(buffer);
        self.changed.notify_all();
        self.waker.wake();
    }

    /// What ffmpeg says itself about how it went. Nothing more comes out of it, so it is about to end.
    fn has_ended_well(&self) -> bool {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(3) {
            let Some(status) = lock(&self.worker).as_mut().map(|worker| worker.child.try_wait()) else { return false };
            match status {
                Ok(Some(status)) => return status.success(),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => return false,
            }
        }
        false
    }

    /// Whatever an encoder has left behind that does not work.
    fn forget(&self) {
        let mut buffer = lock(&self.buffer);
        let (is_closed, is_enough) = (buffer.is_closed, buffer.is_enough);
        *buffer = Buffer { is_closed, is_enough, mender: Mender::new(self.silence), ..Default::default() };
    }

    /// Returns the beginning of what ffmpeg complains about.
    fn listen(&self, complaints: Option<ChildStderr>, on_card: bool) -> Vec<u8> {
        let (mut said, mut part, mut count) = (Vec::new(), [0; 1024], 0);
        let Some(mut complaints) = complaints else { return said };
        while let Some(n) = complaints.read(&mut part).ok().filter(|n| *n > 0) {
            let room = 4096usize.saturating_sub(said.len());
            said.extend_from_slice(&part[..n.min(room)]);
            count += n;
            if on_card && count > MOST_COMPLAINTS {
                self.give_up_on_card();
            }
        }
        said
    }

    /// Unless there is something to be seen.
    fn give_up_on_card(&self) {
        let mut buffer = lock(&self.buffer);
        if buffer.is_refused || buffer.mender.pictures_from.is_some() {
            return;
        }
        // From now on nothing is taken any more, so nobody begins with something that is about to go away.
        buffer.is_refused = true;
        drop(buffer);
        self.changed.notify_all();
        drop(lock(&self.worker).take());
    }

    /// Keeps what comes out of ffmpeg. Says whether there was a piece of a film at all, and whether it has gone on until ffmpeg
    /// had nothing more to say. A card that fails may leave nothing but the sound, and that is no film.
    fn take(&self, mut output: ChildStdout, on_card: bool) -> (bool, bool) {
        let mut part = vec![0; 128 << 10];
        let is_at_end = loop {
            let n = match output.read(&mut part) {
                Ok(0) => break true,
                Err(_) => break false,
                Ok(n) => n,
            };
            let mut buffer = lock(&self.buffer);
            let (mut out, was_begun) = (Vec::new(), buffer.has_begun());
            if buffer.is_wanted_no_more() || buffer.is_refused || !buffer.mender.feed(&part[..n], &mut out) {
                break false;
            }
            let at = buffer.end;
            buffer.end += out.len() as u64;
            if !out.is_empty() {
                buffer.parts.push_back((at, out));
            }
            if was_begun != buffer.has_begun() {
                self.waker.wake();
            }
            self.changed.notify_all();
            if on_card && buffer.end > buffer.read + AHEAD && buffer.mender.pictures_from.is_none() {
                drop(buffer);
                self.give_up_on_card();
                break false;
            }
            while buffer.end > buffer.read + AHEAD && !buffer.is_wanted_no_more() && !buffer.is_refused {
                buffer = self.changed.wait(buffer).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let (has_begun, has_pictures) = lock(&self.buffer).has_begun();
        (has_begun && (has_pictures || !on_card), is_at_end)
    }
}

impl Source for Shared {
    fn size(&self) -> Option<u64> {
        let buffer = lock(&self.buffer);
        buffer.is_over.then_some(buffer.end)
    }

    fn read_at(&self, target: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
        let mut buffer = lock(&self.buffer);
        let wanted = at.saturating_add(target.len() as u64);
        // Whoever waits for something far away must not wait forever.
        while !buffer.is_over && !buffer.is_closed && buffer.end < wanted {
            if stop.load(Ordering::Acquire) {
                return Err(stopped());
            }
            if buffer.read < at.min(buffer.end) {
                buffer.read = at.min(buffer.end);
                self.changed.notify_all();
            }
            buffer = self.changed.wait_timeout(buffer, HEARS_AFTER).unwrap_or_else(PoisonError::into_inner).0;
        }
        // Also if everything is there. Nothing may go away for somebody who does not want it any more.
        if buffer.is_closed || stop.load(Ordering::Acquire) {
            return Err(stopped());
        }
        let end = wanted.min(buffer.end);
        if at >= end {
            return Ok(0);
        }
        let first = buffer.parts.partition_point(|(from, part)| from + part.len() as u64 <= at);
        if buffer.parts.get(first).is_none_or(|(from, _)| *from > at) {
            // It was too far back.
            return Err(io::ErrorKind::NotFound.into());
        }
        let mut done = 0;
        for (from, part) in buffer.parts.range(first..) {
            let here = at + done as u64;
            if here < *from {
                // The parts between the very beginning and this one are gone.
                return Err(io::ErrorKind::NotFound.into());
            }
            let skip = (here - from) as usize;
            let n = (part.len() - skip).min((end - at) as usize - done);
            target[done..done + n].copy_from_slice(&part[skip..skip + n]);
            done += n;
            if at + done as u64 == end {
                break;
            }
        }
        buffer.reader = reader_of(stop);
        if buffer.stay.is_some_and(|stay| stay.is_over(buffer.reader, at, end)) {
            buffer.stay = None;
        }
        if end > buffer.read {
            buffer.read = end;
            let gone = end.saturating_sub(BEHIND + 1).min(buffer.kept_from(end));
            // The very beginning says what kind of film it is, and is read more than once.
            while buffer.parts.len() > 2 && buffer.parts[1].0 + (buffer.parts[1].1.len() as u64) <= gone {
                buffer.parts.remove(1);
            }
            self.changed.notify_all();
        }
        Ok(done)
    }
}

// ---- subtitles that lie in the film ----

/// How much of these subtitles is complete. An empty line lies between them, however the lines end.
fn complete(text: &[u8]) -> usize {
    let last = |empty: &[u8]| text.windows(empty.len()).rposition(|w| w == empty);
    last(b"\n\n").max(last(b"\r\n\r\n")).unwrap_or(0)
}

/// Reads them out of the film, which has to be read to its end for that. What is there already can be used.
pub struct Extraction {
    text: Arc<Mutex<(Vec<u8>, bool)>>,
    _worker: Worker,
}

impl Extraction {
    pub fn start(tool: &Path, input: &Input, number: u32, waker: Waker) -> io::Result<Extraction> {
        let mut command = command(tool, input, 0.0);
        command.args(["-loglevel", "error", "-map", &format!("0:s:{number}"), "-f", "srt", "-flush_packets", "1", "pipe:1"]);
        command.stdout(Stdio::piped());
        let mut worker = Worker::start(command)?;
        let text = Arc::<Mutex<(Vec<u8>, bool)>>::default();
        if let Some(mut output) = worker.child.stdout.take() {
            let own = text.clone();
            std::thread::spawn(move || {
                let mut part = vec![0; 16 << 10];
                // Nobody can read more than this.
                while let Some(n) = output.read(&mut part).ok().filter(|n| *n > 0 && lock(&own).0.len() < 16 << 20) {
                    lock(&own).0.extend_from_slice(&part[..n]);
                    waker.wake();
                }
                lock(&own).1 = true;
                waker.wake();
            });
        }
        Ok(Extraction { text, _worker: worker })
    }

    pub fn len(&self) -> usize {
        lock(&self.text).0.len()
    }

    pub fn is_over(&self) -> bool {
        lock(&self.text).1
    }

    /// Without what has come only halfway.
    pub fn text(&self) -> String {
        let text = lock(&self.text);
        let end = if text.1 { text.0.len() } else { complete(&text.0) };
        String::from_utf8_lossy(&text.0[..end]).into_owned()
    }
}

#[cfg(all(test, debug_assertions))]
pub mod tests {
    use super::*;

    use crate::media::tests::TINY;
    use crate::stream::PATIENT;

    /// `None` if this ffmpeg does not know how.
    pub fn made_with(tool: &Path, from: &Path, how: &[&str], to: &Path) -> Option<PathBuf> {
        let mut command = command(tool, &Input::File(from.to_path_buf()), 0.0);
        // It stops in the middle if nobody reads what it says.
        let output = command.args(how).arg(to).output().unwrap();
        output.status.success().then(|| to.to_path_buf())
    }

    /// What it says about each of these films. It only has to be started once for that.
    pub fn look_into_all(tool: &Path, films: &[PathBuf]) -> Vec<About> {
        let mut command = std::process::Command::new(tool);
        command.arg("-hide_banner");
        for film in films {
            command.arg("-i").arg(film);
        }
        let said = String::from_utf8_lossy(&command.output().unwrap().stderr).into_owned();
        let about = |number: usize| {
            let (_, own) = said.split_once(&format!("Input #{number}, ")).unwrap_or_else(|| panic!("{said}"));
            let own = own.split("\nInput #").next().unwrap();
            read_about(&format!("Input #0, {own}").replace(&format!("Stream #{number}:"), "Stream #0:"))
        };
        (0..films.len()).map(about).collect()
    }

    #[test]
    fn it_is_found_wherever_it_was_installed() {
        let dir = crate::stream::tests::Folder::new("tools");
        let at = |name: &str| dir.0.join(name);
        let known = |name: &str| ["LOCALAPPDATA", "ProgramFiles", "USERPROFILE", "ProgramData"].contains(&name).then(|| at(name));
        let path = std::env::join_paths([at("one"), PathBuf::from("."), PathBuf::from(r"relative\folder"), at("two")]).unwrap();
        let first = |chosen: Option<&Path>| places(chosen, &at("own.exe"), &path, &known).into_iter().find(|p| p.is_file());
        assert_eq!(first(None), None);
        // From the last resort to the best place.
        for name in [
            r"ProgramData\chocolatey\bin\ffmpeg.exe",
            r"USERPROFILE\scoop\apps\ffmpeg\current\bin\ffmpeg.exe",
            r"LOCALAPPDATA\Microsoft\WinGet\Packages\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe\ffmpeg-8.0-full_build\bin\ffmpeg.exe",
            r"LOCALAPPDATA\Microsoft\WinGet\Links\ffmpeg.exe",
            r"two\ffmpeg.exe",
            r"one\ffmpeg.exe",
            "own.exe",
        ] {
            dir.write(name, "");
            assert_eq!(first(None), Some(at(name)));
        }
        dir.write(r"mine\bin\ffmpeg.exe", "");
        assert_eq!(first(Some(&at("mine"))), Some(at(r"mine\bin\ffmpeg.exe")));
        assert_eq!(first(Some(&at(r"mine\bin"))), Some(at(r"mine\bin\ffmpeg.exe")));
        assert_eq!(first(Some(&at(r"mine\bin\ffmpeg.exe"))), Some(at(r"mine\bin\ffmpeg.exe")));
        // What was chosen may be gone.
        assert_eq!(first(Some(&at(r"other\ffmpeg.exe"))), Some(at("own.exe")));
        assert!(places(Some(Path::new("ffmpeg.exe")), &at("own.exe"), &path, &known).iter().all(|p| p.is_absolute()));
    }

    #[test]
    fn whatever_was_started_ends_with_the_film() {
        // One program starts another one, and both write into the same pipe. It only ends when none of them is left.
        let mut command = Command::new("cmd.exe");
        command.creation_flags(0x0800_0000).args(["/c", "ping", "-n", "60", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::piped());
        let mut worker = Worker::start(command).unwrap();
        let mut output = worker.child.stdout.take().unwrap();
        // The second one is at work.
        assert!(output.read(&mut [0; 100]).unwrap() > 0);
        let began = Instant::now();
        drop(worker);
        output.read_to_end(&mut Vec::new()).unwrap();
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    const MATROSKA: &str = r"
Input #0, matroska,webm, from 'C:\한글\subs.mkv':
  Metadata:
    title           : Stream #0:7: Video: not a stream
  Duration: 01:02:03.50, start: 0.000000, bitrate: 3024 kb/s
  Stream #0:0: Video: mjpeg (Baseline), yuvj420p(pc, bt470bg/unknown/unknown), 600x900 [SAR 1:1 DAR 2:3], 90k tbr (attached pic)
  Stream #0:1: Video: h264 (High 10), yuv420p10le(tv, bt709, progressive), 1920x1080 [SAR 1:1 DAR 16:9], 23.98 fps, 23.98 tbr, 1k tbn
    Metadata:
      title           : Main, Feature
  Stream #0:2(eng): Audio: dts (DCA) (DTS-HD MA), 48000 Hz, 5.1(side), s32p (24 bit)
  Stream #0:3(kor): Audio: ac3, 48000 Hz, stereo, fltp, 192 kb/s (default)
  Stream #0:4(eng): Subtitle: hdmv_pgs_subtitle (pgssub), 1920x1080
  Stream #0:5(kor): Subtitle: subrip (srt) (default)
    Metadata:
      title           : 한국어: 완전판
      DURATION        : 00:00:29.500000000
  Stream #0:6(und): Subtitle: ass (ssa)
At least one output file must be specified
";

    #[test]
    fn it_tells_what_there_is_in_a_film() {
        let about = read_about(MATROSKA);
        assert_eq!((about.format.as_str(), about.duration, about.start), ("matroska,webm", Some(3723.5), 0.0));
        assert_eq!(about.audio, Some(Audio { index: 3, channels: 2 }));
        // Those that are not chosen by themselves can be chosen by somebody.
        assert_eq!(about.audios, [Audio { index: 2, channels: 6 }, Audio { index: 3, channels: 2 }]);
        let chosen = About { audio: Some(about.audios[0]), ..about.clone() };
        assert!(arguments(&chosen, Way::Copy).join(" ").contains("-map 0:2 -c:a aac") && !arguments(&chosen, Way::Copy).join(" ").contains("0:3"));
        let video = about.video.clone().unwrap();
        assert_eq!((video.index, video.codec.as_str(), video.pixels.as_str(), video.width, video.height), (1, "h264", "yuv420p10le", 1920, 1080));
        assert!(!video.may_be_copied());
        let subtitle = |number, language: &str, title: &str, is_default| Embedded { number, language: language.into(), title: title.into(), is_default };
        assert_eq!(about.subtitles, [subtitle(1, "kor", "한국어: 완전판", true), subtitle(2, "", "", false)]);
        // All of them, also those that nobody can read.
        let titles: Vec<&str> = about.tracks.iter().map(|(_, title)| title.as_str()).collect();
        assert_eq!(titles, ["", "Main, Feature", "", "", "", "한국어: 완전판", ""]);
        assert_eq!(about.tracks[3].0, "3(kor): Audio: ac3, 48000 Hz, stereo, fltp, 192 kb/s (default)");

        // With numbers in brackets, a clock that does not begin at zero, and sizes in all their shapes.
        let stream = "Input #0, mpegts, from 'http://127.0.0.1:5/a/film.ts':\r\n  Duration: N/A, start: 1.445333, bitrate: N/A\r\n    Stream #0:0[0x100]: Video: h264 (High) ([27][0][0][0] / 0x001B), yuv420p(progressive), 1280x720 [SAR 1:1 DAR 16:9], 30 fps, 90k tbn, start 1.466667\r\n    Stream #0:1[0x101](und): Audio: aac (LC) ([15][0][0][0] / 0x000F), 48000 Hz, mono, fltp\r\n";
        let about = read_about(stream);
        assert_eq!((about.format.as_str(), about.duration, about.start), ("mpegts", None, 1.445333));
        assert_eq!(about.audio, Some(Audio { index: 1, channels: 1 }));
        let sounds = ["ac3, 48000 Hz, 5.1(side), fltp, 640 kb/s", "truehd (mlpa / 0x61706C6D), 48000 Hz, 7.1, s32 (24 bit)", "aac (LC), 44100 Hz, 3 channels, fltp", "wmav2 (a[1][0][0] / 0x0161), 48000 Hz, 1 channels, fltp", "none"];
        assert_eq!(sounds.map(channels), [6, 8, 3, 1, 1]);
        assert!(about.video.unwrap().may_be_copied());
        let video = read_video(0, "wmv2 (WMV2 / 0x32564D57), yuv420p, 1280x720, SAR 1:1 DAR 16:9, 30 fps");
        assert_eq!((video.codec.as_str(), video.pixels.as_str(), video.width, video.height, video.may_be_copied()), ("wmv2", "yuv420p", 1280, 720, false));
        // Files that are something else.
        assert_eq!(read_about("[in#0 @ 00] Error opening input: Invalid data found when processing input"), About::default());
    }

    #[test]
    fn odd_answers_are_read_as_well_as_possible() {
        // A bracket that was never opened does not hide everything behind it.
        let video = read_video(0, "h264) (High], yuv420p(tv), 640x360, 30 fps");
        assert_eq!((video.codec.as_str(), video.pixels.as_str(), video.width, video.height), ("h264)", "yuv420p", 640, 360));
        // Titles of other parts are not the title of the subtitles in front of them.
        let more = "\n  Chapters:\n    title : of a chapter\nOutput #0, null, to 'x':\n  Stream #0:9: Subtitle: subrip\n    Metadata:\n      title : of something new\n";
        for more in [more, "\nInput #1, srt, from 'b.srt':\n    title : of another file"] {
            let about = read_about(&format!("Input #0, matroska,webm, from 'a':\n  Stream #0:0(eng): Subtitle: ass\n    Metadata:\n      title : Signs{more}"));
            assert_eq!(about.subtitles.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Signs"], "{more}");
        }
    }

    #[test]
    fn subtitles_that_have_come_halfway_have_to_wait() {
        let unix = "1\n00:00:01,000 --> 00:00:02,000\n안녕하세요\n두 줄입니다\n\n2\n00:00:03,000 --> 00:00:04,000\nHello\n\n";
        for all in [unix.to_string(), unix.replace('\n', "\r\n")] {
            let text = Arc::new(Mutex::new((Vec::new(), false)));
            let mut command = Command::new("cmd.exe");
            command.creation_flags(0x0800_0000).args(["/c", "exit"]).stdin(Stdio::null()).stdout(Stdio::null());
            let extraction = Extraction { text: text.clone(), _worker: Worker::start(command).unwrap() };
            // However much of it has come, there are only whole ones.
            let (first, second) = (all.find("\n2").unwrap() + 1, all.len());
            for n in 0..=all.len() {
                text.lock().unwrap().0 = all.as_bytes()[..n].to_vec();
                let expected = if n < first { 0 } else if n < second { 1 } else { 2 };
                let said = extraction.text();
                assert_eq!(said.matches("-->").count(), expected, "{n}: {said:?}");
                assert!(said.contains("두 줄입니다") == (expected > 0) && said.contains("Hello") == (expected > 1), "{n}: {said:?}");
            }
            // The last one does not need an empty line behind it.
            *text.lock().unwrap() = (all.trim_end().as_bytes().to_vec(), true);
            assert_eq!(extraction.text(), all.trim_end());
        }
    }

    #[test]
    fn it_is_known_how_ffmpeg_has_ended() {
        let shared = |words: &[&str]| {
            let mut command = Command::new("cmd.exe");
            command.creation_flags(0x0800_0000).args(["/c"]).args(words).stdin(Stdio::null()).stdout(Stdio::null());
            Shared { worker: Mutex::new(Some(Worker::start(command).unwrap())), ..empty_bridge() }
        };
        assert!(shared(&["exit", "0"]).has_ended_well());
        assert!(!shared(&["exit", "3"]).has_ended_well());
        // Somebody has ended it, or it does not end at all.
        assert!(!empty_bridge().has_ended_well());
        let began = Instant::now();
        assert!(!shared(&["ping", "-n", "60", "127.0.0.1"]).has_ended_well() && began.elapsed() < Duration::from_secs(10));
    }

    /// The film as somebody reads it who cannot get at everything.
    struct Torn {
        film: Vec<u8>,
        /// From there on, nothing can be read, or somebody has to wait.
        from: u64,
        is_waiting: bool,
    }

    impl Source for Torn {
        fn size(&self) -> Option<u64> {
            Some(self.film.len() as u64)
        }

        fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
            // Small pieces, so that everything in front of it gets there.
            while at + buffer.len() as u64 > self.from {
                if at < self.from {
                    let there = (self.from - at) as usize;
                    return self.film.read_at(&mut buffer[..there], at, stop);
                }
                if !self.is_waiting {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if stop.load(Ordering::Acquire) {
                    return Err(stopped());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.film.read_at(buffer, at, stop)
        }
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn nobody_has_to_wait_for_an_answer() {
        let Some(tool) = find(None) else { return };
        let source = Arc::new(Torn { film: TINY.to_vec(), from: 0, is_waiting: true });
        let input = Input::Served(Arc::new(Server::start(source, "a.mkv").unwrap()));
        let inquiry = Arc::<Inquiry>::default();
        let (own, theirs, program) = (inquiry.clone(), input.clone(), tool.clone());
        let asking = std::thread::spawn(move || inquire(&program, &theirs, &own));
        std::thread::sleep(Duration::from_millis(700));
        assert!(!asking.is_finished());
        let began = Instant::now();
        inquiry.stop();
        assert_eq!(asking.join().unwrap(), None);
        assert!(began.elapsed() < Duration::from_secs(3), "{:?}", began.elapsed());
        // Not even begun.
        assert!(inquire(&tool, &input, &inquiry).is_none() && inquiry.is_stopped());
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_film_that_breaks_off_is_not_whole() {
        let Some(tool) = find(None) else { return };
        let dir = crate::stream::tests::Folder::new("torn");
        // The pictures come one after the other in this kind of file, and nothing that is needed lies at its end.
        let tiny = dir.write("tiny.mp4", TINY);
        let film = std::fs::read(made_with(&tool, &tiny, &["-c:v", "ffv1", "-c:a", "copy"], &dir.0.join("film.mkv")).unwrap()).unwrap();
        for is_torn in [false, true] {
            let from = if is_torn { film.len() as u64 * 2 / 3 } else { u64::MAX };
            let source = Arc::new(Torn { film: film.clone(), from, is_waiting: false });
            let input = Input::Served(Arc::new(Server::start(source, "a.mkv").unwrap()));
            let about = look_into(&tool, &input).unwrap();
            let bridge = Bridge::start(&tool, &input, &about, 0.0, false, Waker::none());
            let began = Instant::now();
            while bridge.source().size().is_none() {
                assert!(began.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!((bridge.is_whole(), bridge.is_broken(), bridge.trouble()), (!is_torn, is_torn, None));
            let until = bridge.made_until().unwrap();
            assert!(if is_torn { (1.0..2.7).contains(&until) } else { (2.8..3.2).contains(&until) }, "{is_torn}: {until}");
        }
    }

    #[test]
    fn pictures_are_only_made_anew_if_they_have_to_be() {
        let mut about = read_about(MATROSKA);
        let encoders = [Way::Encode(0), Way::Encode(1), Way::Encode(2), Way::Encode(3)];
        let is_like = |ways: Vec<Way>, all: &[Way]| ways.len() == all.len() && all.iter().all(|w| ways.contains(w));
        assert!(is_like(ways(&about, true), &encoders));
        about.video.as_mut().unwrap().pixels = "yuv420p".into();
        let all = ways(&about, true);
        assert!(all[0] == Way::Copy && is_like(all[1..].to_vec(), &encoders) && is_like(ways(&about, false), &encoders));

        let line = |about: &About, way| arguments(about, way).join(" ");
        let copy = line(&about, Way::Copy);
        let sound = "-c:a aac -aac_coder fast -b:a 192k -ar 48000 -ac 2 ";
        assert!(copy.starts_with(&format!("-map 0:1 -c:v copy -map 0:3 {sound}")), "{copy}");
        assert!(copy.ends_with("-f mp4 -movflags frag_keyframe+empty_moov+default_base_moof+frag_discont pipe:1"), "{copy}");
        assert!(line(&about, Way::Encode(0)).starts_with("-map 0:1 -c:v h264_nvenc ") && line(&about, Way::Encode(0)).contains(" -pix_fmt yuv420p "));
        assert!(!line(&about, Way::Encode(3)).contains("-vf"));
        // The processor alone does not have to work on more than it can do.
        (about.video.as_mut().unwrap().width, about.video.as_mut().unwrap().height) = (3840, 2160);
        assert!(line(&about, Way::Encode(3)).contains("-vf scale=1920:-2") && !line(&about, Way::Encode(0)).contains("-vf"));
        (about.video.as_mut().unwrap().width, about.video.as_mut().unwrap().height) = (641, 480);
        assert!(line(&about, Way::Encode(0)).contains("-vf scale=trunc"));
        // Only sound.
        (about.video, about.audio) = (None, Some(Audio { index: 0, channels: 8 }));
        let sound = "-c:a aac -aac_coder fast -b:a 384k -ar 48000 -ac 6 ";
        assert!(ways(&about, true) == [Way::Copy] && line(&about, Way::Copy).starts_with(&format!("-map 0:0 {sound}")));

        about.format = "mpegts".into();
        assert_eq!((begins_at(&about, 0.2), begins_at(&about, 2.0), begins_at(&about, 60.0)), (0.0, 0.0, 56.0));
        about.format = "matroska,webm".into();
        assert_eq!((begins_at(&about, 0.2), begins_at(&about, 60.0)), (0.0, 60.0));
    }

    fn film_of(codec: &str, pixels: &str) -> About {
        let video = Video { index: 0, codec: codec.into(), pixels: pixels.into(), width: 1920, height: 1080 };
        About { format: "matroska,webm".into(), video: Some(video), audio: Some(Audio { index: 1, channels: 2 }), ..Default::default() }
    }

    /// Unpacking what is easy, or copying it, does not need the graphics card.
    #[test]
    fn the_card_is_only_asked_where_it_is_worth_it() {
        let (first, second) = (Way::Encode(0), Way::Encode(3));
        assert_eq!(attempts(&[Way::Copy, first, second], true), [(Way::Copy, false), (first, true), (first, false), (second, true), (second, false)]);
        assert_eq!(attempts(&[Way::Copy, first, second], false), [(Way::Copy, false), (first, false), (second, false)]);
        let card = |codec: &str, pixels: &str| film_of(codec, pixels).video.unwrap().on_card().is_some();
        for codec in ["hevc", "av1", "vp9"] {
            assert_eq!(["yuv420p", "yuv420p10le", "yuv420p12le", "yuv422p", "yuv444p", ""].map(|pixels| card(codec, pixels)), [true, true, false, false, false, false], "{codec}");
        }
        for codec in ["h264", "mpeg4", "vp8", "mpeg2video", "wmv3", ""] {
            assert!(!card(codec, "yuv420p") && !card(codec, "yuv420p10le"), "{codec}");
        }

        // Word for word. Whatever says how something is read stands in front of it.
        let input = Input::File(PathBuf::from("a.mkv"));
        let words = |command: Command| command.get_args().map(|word| word.to_str().unwrap().to_string()).collect::<Vec<_>>();
        for (codec, pixels) in [("hevc", "yuv420p10le"), ("av1", "yuv420p"), ("vp9", "yuv420p"), ("h264", "yuv420p10le"), ("mpeg4", "yuv420p")] {
            let about = film_of(codec, pixels);
            let ways = ways(&about, true);
            for (at, (way, on_card)) in attempts(&ways, about.video.as_ref().unwrap().on_card().is_some()).into_iter().enumerate() {
                let own = words(making(Path::new("ffmpeg.exe"), &input, &about, 60.0, way, on_card));
                let mut expected = vec!["-hide_banner", "-nostdin", "-ss", "60.000"];
                expected.extend(on_card.then_some(["-hwaccel", "d3d11va"]).into_iter().flatten());
                expected.extend(["-protocol_whitelist", "file,pipe", "-format_whitelist", FILMS, "-i", "file:a.mkv", "-loglevel", "error"]);
                let expected: Vec<String> = expected.into_iter().map(String::from).chain(arguments(&about, way)).collect();
                assert_eq!(own, expected, "{codec} {way:?}");
                let is_hard = ON_CARD.contains(&codec);
                // Each of them comes first with the card, and right after that without it.
                let is_first = (at + ways.contains(&Way::Copy) as usize).is_multiple_of(2);
                assert_eq!(on_card, is_hard && way != Way::Copy && is_first, "{codec} {way:?} at {at}");
            }
        }
        // Nobody else who asks ffmpeg for something gets the card.
        for from in [0.0, 60.0] {
            assert!(!words(command(Path::new("ffmpeg.exe"), &input, from)).iter().any(|word| word.contains("hwaccel")));
        }
    }

    /// Something that behaves like ffmpeg on a computer whose graphics card fails like this. Every time that somebody asks for the
    /// card is written down.
    fn with_bad_card(dir: &crate::stream::tests::Folder, tool: &Path, fails: &str) -> (PathBuf, impl Fn() -> usize) {
        let tool = tool.display();
        let lines = [
            "@echo off".to_string(),
            "for %%a in (%*) do if \"%%~a\"==\"-hwaccel\" goto card".to_string(),
            format!("\"{tool}\" %*"),
            "exit /b %errorlevel%".to_string(),
            ":card".to_string(),
            "echo asked>>\"%~dp0asked.txt\"".to_string(),
            fails.replace("{tool}", &format!("\"{tool}\"")),
        ];
        let asked = dir.0.join("asked.txt");
        (dir.write("ffmpeg.cmd", lines.join("\r\n") + "\r\n"), move || std::fs::read_to_string(&asked).map_or(0, |text| text.lines().count()))
    }

    #[track_caller]
    fn until_it_is_over(bridge: &Bridge) {
        let began = Instant::now();
        while bridge.source().size().is_none() {
            assert!(began.elapsed() < Duration::from_secs(30), "it does not come to an end");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn nothing_is_lost_if_the_card_fails() {
        let _guard = lock(&CARD_TESTS);
        let saved: [bool; 3] = std::array::from_fn(|i| REFUSED[i].load(Ordering::Relaxed));
        for flag in &REFUSED {
            flag.store(false, Ordering::Relaxed);
        }
        let Some(tool) = find(None) else {
            for (i, was) in saved.into_iter().enumerate() {
                REFUSED[i].store(was, Ordering::Relaxed);
            }
            return;
        };
        const ONLY_SOUND: &str = "{tool} -hide_banner -nostdin -loglevel error -f lavfi -i sine=duration=2 -c:a aac -frag_duration 1000000 -f mp4 -movflags frag_keyframe+empty_moov+default_base_moof+frag_discont pipe:1\r\nexit /b 69";
        const COMPLAINTS: &str = ":more\r\necho Error submitting packet to decoder: Function not implemented 1>&2\r\ngoto more";
        for (name, fails) in [("nothing", "exit /b 1"), ("sound", ONLY_SOUND), ("complaints", COMPLAINTS)] {
            let dir = crate::stream::tests::Folder::new(&format!("bad-card-{name}"));
            let input = Input::File(dir.write("tiny.mp4", TINY));
            let mut about = look_into(&tool, &input).unwrap();
            // It is so small that nobody holds this against the card later.
            about.video.as_mut().unwrap().codec = "hevc".into();
            let (bad, asked) = with_bad_card(&dir, &tool, fails);
            let bridge = Bridge::start(&bad, &input, &about, 0.0, false, Waker::none());
            until_it_is_over(&bridge);
            assert!(asked() > 0, "{name}: nobody has asked for the card");
            assert_eq!((bridge.is_whole(), bridge.trouble()), (true, None), "{name}");
            assert!(lock(&bridge.0.buffer).mender.pictures_from.is_some() && (2.8..3.2).contains(&bridge.made_until().unwrap()), "{name}");
            let tracks = crate::containers::tracks(&*bridge.source()).unwrap();
            assert!(tracks.video && tracks.audio, "{name}");
            // Copying does not need it.
            let before = asked();
            about.video.as_mut().unwrap().codec = "h264".into();
            for may_copy in [true, false] {
                until_it_is_over(&Bridge::start(&bad, &input, &about, 0.0, may_copy, Waker::none()));
            }
            assert_eq!(asked(), before, "{name}");
        }
        for (i, was) in saved.into_iter().enumerate() {
            REFUSED[i].store(was, Ordering::Relaxed);
        }
    }

    /// Keeps card-refusal tests from seeing each other's shared `REFUSED` flags.
    static CARD_TESTS: Mutex<()> = Mutex::new(());

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_card_that_has_failed_is_not_asked_again() {
        let _guard = lock(&CARD_TESTS);
        let Some(tool) = find(None) else { return };
        let dir = crate::stream::tests::Folder::new("refused");
        let tiny = dir.write("tiny.mp4", TINY);
        let input = Input::File(made_with(&tool, &tiny, &["-vf", "scale=384:256", "-c:v", "mpeg4", "-c:a", "copy"], &dir.0.join("larger.mkv")).unwrap());
        let mut about = look_into(&tool, &input).unwrap();
        about.video.as_mut().unwrap().codec = "vp9".into();
        let (bad, asked) = with_bad_card(&dir, &tool, "exit /b 1");
        let kind = ON_CARD.iter().position(|kind| *kind == "vp9").unwrap();
        let was_refused = REFUSED[kind].swap(false, Ordering::Relaxed);
        let mut counts = [0; 2];
        for count in &mut counts {
            let bridge = Bridge::start(&bad, &input, &about, 0.0, false, Waker::none());
            until_it_is_over(&bridge);
            assert!(bridge.is_whole());
            *count = asked();
        }
        assert!(counts[0] > 0 && counts[1] == counts[0] && REFUSED[kind].load(Ordering::Relaxed), "{counts:?}");
        REFUSED[kind].store(was_refused, Ordering::Relaxed);
    }

    /// Only with ffmpeg on this computer. Whether the card helps depends on the card, but the film is there in any case.
    #[test]
    fn what_is_hard_to_unpack_is_made_into_a_film() {
        let _guard = lock(&CARD_TESTS);
        let saved: [bool; 3] = std::array::from_fn(|i| REFUSED[i].load(Ordering::Relaxed));
        let Some(tool) = find(None) else { return };
        let dir = crate::stream::tests::Folder::new("hard");
        let tiny = dir.write("tiny.mp4", TINY);
        let kinds: [(&str, &str, &[&str]); 4] = [
            ("hevc", "yuv420p", &["-c:v", "libx265", "-x265-params", "log-level=error"]),
            ("hevc", "yuv420p10le", &["-c:v", "libx265", "-x265-params", "log-level=error"]),
            ("av1", "yuv420p", &["-c:v", "libsvtav1", "-svtav1-params", "lp=1"]),
            ("vp9", "yuv420p", &["-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8"]),
        ];
        for (codec, pixels, how) in kinds {
            let how = [&["-vf", "scale=384:256", "-pix_fmt", pixels, "-c:a", "copy"], how].concat();
            let Some(film) = made_with(&tool, &tiny, &how, &dir.0.join(format!("{codec}-{pixels}.mkv"))) else { continue };
            let input = Input::File(film);
            let about = look_into(&tool, &input).unwrap();
            assert!(about.video.as_ref().unwrap().on_card().is_some(), "{codec} {pixels}: {about:?}");
            for from in [0.0, 1.5] {
                let bridge = Bridge::start(&tool, &input, &about, from, false, Waker::none());
                until_it_is_over(&bridge);
                assert_eq!((bridge.is_whole(), bridge.trouble()), (true, None), "{codec} {pixels} from {from}");
                let (begins, place) = bridge.begins().unwrap();
                assert!((begins + place - from).abs() < 0.25 && (2.8..3.3).contains(&bridge.made_until().unwrap()), "{codec} {pixels} from {from}: {begins} and {place}");
                assert!(lock(&bridge.0.buffer).mender.pictures_from.is_some());
            }
        }
        for (i, was) in saved.into_iter().enumerate() {
            REFUSED[i].store(was, Ordering::Relaxed);
        }
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn it_may_read_every_kind_of_film_and_music() {
        let Some(tool) = find(None) else { return };
        let dir = crate::stream::tests::Folder::new("kinds");
        let tiny = dir.write("tiny.mp4", TINY);
        let films: [(&str, &[&str]); 7] = [
            ("a.mts", &["-c", "copy"]),
            ("a.vob", &["-c:v", "mpeg2video", "-r", "25", "-c:a", "mp2", "-ar", "48000"]),
            ("a.asf", &["-c:v", "wmv2", "-c:a", "wmav2"]),
            ("a.rm", &["-c:v", "rv10", "-an"]),
            ("a.rmvb", &["-c:v", "rv20", "-an", "-f", "rm"]),
            ("a.f4v", &["-c", "copy"]),
            ("a.3g2", &["-c", "copy"]),
        ];
        let music: [(&str, &[&str]); 8] = [
            ("a.mp3", &["-c:a", "libmp3lame"]),
            ("a.m4a", &["-c:a", "copy"]),
            ("a.aac", &["-c:a", "copy"]),
            ("a.flac", &["-c:a", "flac"]),
            ("a.wav", &["-c:a", "pcm_s16le"]),
            ("a.wma", &["-c:a", "wmav2"]),
            ("a.opus", &["-c:a", "libopus"]),
            ("a.ogg", &["-c:a", "libvorbis"]),
        ];
        for (name, how) in films {
            // Not every ffmpeg can write all of them.
            let Some(path) = made_with(&tool, &tiny, how, &dir.0.join(name)) else { continue };
            assert!(look_into(&tool, &Input::File(path)).is_some_and(|about| about.video.is_some()), "{name}");
        }
        for (name, how) in music {
            let Some(path) = made_with(&tool, &tiny, &[&["-vn"], how].concat(), &dir.0.join(name)) else { continue };
            let about = look_into(&tool, &Input::File(path)).unwrap_or_else(|| panic!("{name}"));
            assert!(about.video.is_none() && about.audio.is_some(), "{name}: {about:?}");
        }
        let ape = look_into(&tool, &Input::File(dir.write("a.ape", crate::media::tests::silent_ape()))).unwrap();
        assert!(ape.audio == Some(Audio { index: 0, channels: 2 }) && (ape.duration.unwrap() - 3.0).abs() < 0.01, "{ape:?}");
        // A list of other places does not become music by its name.
        for (i, list) in ["#EXTM3U\n#EXTINF:10,\nhttp://127.0.0.1/a.mp3\n#EXT-X-ENDLIST\n", "ffconcat version 1.0\nfile 'a.mp3'\n", "[playlist]\nFile1=a.mp3\n"].iter().enumerate() {
            for ending in ["mp3", "aac", "ogg"] {
                assert_eq!(look_into(&tool, &Input::File(dir.write(&format!("{i}.{ending}"), list))), None, "{i}.{ending}");
            }
        }
    }

    fn empty_bridge() -> Shared {
        Shared {
            buffer: Mutex::default(),
            changed: Condvar::new(),
            worker: Mutex::default(),
            wanted: 0.0,
            start: 0.0,
            has_pictures: true,
            silence: SILENCE[0],
            waker: Waker::none(),
        }
    }

    #[test]
    fn what_was_read_makes_room_for_more() {
        let shared = empty_bridge();
        const PART: u64 = 1 << 20;
        for i in 0..40u64 {
            lock(&shared.buffer).parts.push_back((i * PART, vec![i as u8; PART as usize]));
            lock(&shared.buffer).end += PART;
        }
        let read = |at: u64, count: usize| {
            let mut data = vec![255; count];
            shared.read_at(&mut data, at, &PATIENT).map(|n| (n, data[0], data[n.max(1) - 1]))
        };
        assert_eq!(read(0, 100).unwrap(), (100, 0, 0));
        assert_eq!(read(5 * PART - 10, 20).unwrap(), (20, 4, 5));
        assert_eq!(read(30 * PART, 1 << 20).unwrap(), (1 << 20, 30, 30));
        // The very beginning stays, and what was read a moment ago.
        assert_eq!((read(10, 10).unwrap(), read(16 * PART, 10).unwrap()), ((10, 0, 0), (10, 16, 16)));
        assert_eq!(read(3 * PART, 10).unwrap_err().kind(), io::ErrorKind::NotFound);
        // Nobody knows the size before the end.
        assert_eq!(shared.size(), None);
        assert_eq!(shared.read_at(&mut [0; 10], 40 * PART, &AtomicBool::new(true)).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        lock(&shared.buffer).is_over = true;
        assert_eq!((shared.size(), read(40 * PART - 5, 10).unwrap().0, read(41 * PART, 10).unwrap().0), (Some(40 * PART), 5, 0));
    }

    const PART: u64 = 1 << 20;

    /// So many pieces of a megabyte and a second each, of which every `key`th can be drawn alone. The film begins at `base`.
    fn made(count: u64, key: u64, base: f64, wanted: f64) -> Bridge {
        let shared = Shared { wanted, ..empty_bridge() };
        let pieces: Vec<_> = (0..count).map(|i| (i * PART + 100, i as f64, i % key == 0)).collect();
        *lock(&shared.buffer) = Buffer {
            parts: (0..count).map(|i| (i * PART, vec![0; PART as usize])).collect(),
            end: count * PART,
            mender: crate::containers::tests::made(base, Some(0.0), &pieces, count as f64),
            ..Default::default()
        };
        Bridge(Arc::new(shared))
    }

    fn read(bridge: &Bridge, part: u64) {
        assert_eq!(read_as(bridge, part * PART, &PATIENT).unwrap(), 200);
    }

    fn read_as(bridge: &Bridge, at: u64, stop: &AtomicBool) -> io::Result<usize> {
        bridge.0.read_at(&mut [0; 200], at, stop)
    }

    /// Whether somebody gets there who is at `current`, without sending him there.
    fn reaches(bridge: &Bridge, time: f64, current: f64) -> bool {
        let state = || lock(&bridge.0.buffer);
        let sent = state().sent;
        let waits = state().waits.clone();
        let place = bridge.seek_place(time, current);
        (state().sent, state().waits) = (sent, waits);
        assert!(place.is_none_or(|place| (place - time).abs() < 0.01), "{place:?} instead of {time}");
        place.is_some()
    }

    #[test]
    fn whatever_is_there_can_be_reached_at_once() {
        // Everything but the last piece, as long as that may not be complete.
        let bridge = made(10, 1, 0.0, 0.0);
        assert_eq!([0.0, 3.5, 7.9, 8.0, 8.1, 9.5].map(|time| reaches(&bridge, time, 0.0)), [true, true, true, true, false, false]);
        lock(&bridge.0.buffer).how = Some(End::Broken);
        assert!(reaches(&bridge, 8.0, 0.0) && !reaches(&bridge, 8.1, 0.0));
        lock(&bridge.0.buffer).how = Some(End::Whole);
        assert!(reaches(&bridge, 9.5, 0.0) && reaches(&bridge, 10.0, 0.0) && !reaches(&bridge, 10.1, 0.0));
        // Nothing more is to come out of it, or nobody reads it any more.
        lock(&bridge.0.buffer).is_enough = true;
        assert!(!reaches(&bridge, 3.0, 0.0));
        (lock(&bridge.0.buffer).is_enough, lock(&bridge.0.buffer).is_closed) = (false, true);
        assert!(!reaches(&bridge, 3.0, 0.0));
        // There is hardly anything yet.
        assert!(!reaches(&made(1, 1, 0.0, 0.0), 0.0, 0.0) && Bridge(Arc::new(empty_bridge())).seek_place(0.0, 0.0).is_none());
        assert!(reaches(&made(2, 1, 0.0, 0.0), 0.0, 0.0));
    }

    #[test]
    fn nobody_is_sent_before_the_first_picture() {
        // From the middle of the film: what lies before that needs another beginning.
        let middle = made(10, 1, 60.0, 60.5);
        assert_eq!([59.0, 59.9, 60.0, 65.0].map(|time| middle.seek_place(time, 61.0).is_some()), [false, false, true, true]);
        assert!((middle.seek_place(65.0, 61.0).unwrap() - 5.0).abs() < 0.01);
        lock(&middle.0.buffer).mender.pictures_from = Some(0.4);
        assert!(middle.seek_place(60.3, 61.0).is_none() && middle.seek_place(60.4, 61.0).is_some());
        // At the beginning of the film, there is nothing else.
        let first = made(10, 1, 0.0, 0.0);
        lock(&first.0.buffer).mender.pictures_from = Some(0.4);
        assert_eq!((first.seek_place(0.0, 5.0), first.seek_place(0.3, 5.0)), (Some(0.0), Some(0.0)));
        assert!(first.seek_place(0.4, 5.0).unwrap() >= 0.4);
        // Pictures are to come, but nobody knows when.
        lock(&first.0.buffer).mender.pictures_from = None;
        assert_eq!(first.seek_place(3.0, 5.0), None);
        // The clock of the film does not begin at zero.
        let late = Shared { start: 60.0, ..empty_bridge() };
        std::mem::swap(&mut *lock(&late.buffer), &mut *lock(&made(10, 1, 60.0, 0.0).0.buffer));
        assert!((Bridge(Arc::new(late)).seek_place(5.0, 1.0).unwrap() - 5.0).abs() < 0.01);
    }

    #[test]
    fn what_has_gone_away_is_not_looked_for() {
        let bridge = made(60, 1, 0.0, 0.0);
        read(&bridge, 13);
        assert!(lock(&bridge.0.buffer).gone() == 0 && reaches(&bridge, 0.0, 13.0));
        // Nothing has gone away yet, but a little more would be enough for that.
        read(&bridge, 15);
        assert!(lock(&bridge.0.buffer).gone() == 0 && !reaches(&bridge, 0.0, 15.0) && !reaches(&bridge, 2.0, 15.0) && reaches(&bridge, 3.0, 15.0));
        // The parts until the 23rd have gone.
        read(&bridge, 40);
        assert_eq!(lock(&bridge.0.buffer).gone(), 24 * PART);
        assert_eq!([0.0, 20.0, 24.5, 27.9, 28.0, 39.0, 50.0].map(|time| reaches(&bridge, time, 40.0)), [false, false, false, false, true, true, true]);
        // The same at the end of a film that is complete.
        lock(&bridge.0.buffer).how = Some(End::Whole);
        assert!(!reaches(&bridge, 27.9, 40.0) && reaches(&bridge, 28.0, 40.0) && reaches(&bridge, 59.5, 40.0));
        // A clock that goes back a little.
        lock(&bridge.0.buffer).mender.pieces[27].time = 28.3;
        assert!(!reaches(&bridge, 28.1, 40.0) && reaches(&bridge, 28.4, 40.0));
    }

    #[test]
    fn whoever_is_still_on_his_way_counts_as_well() {
        // The film is somewhere where nobody has read anything yet.
        let bridge = made(60, 1, 0.0, 0.0);
        read(&bridge, 5);
        assert!(reaches(&bridge, 2.0, 5.0) && !reaches(&bridge, 2.0, 40.0) && reaches(&bridge, 30.0, 40.0));
        // It was sent far away, and then somewhere else before it was there. Only the last place can be seen from outside.
        assert!(bridge.seek_place(40.0, 5.0).is_some() && bridge.seek_place(30.0, 40.0).is_some());
        assert!(!reaches(&bridge, 2.0, 30.0) && reaches(&bridge, 29.0, 30.0));
        // What was refused does not count.
        let other = made(60, 1, 0.0, 0.0);
        assert!(other.seek_place(59.0, 0.0).is_none() && reaches(&other, 2.0, 5.0));
    }

    #[test]
    fn pictures_need_those_that_they_are_drawn_from() {
        // One in ten pieces can be drawn alone: 0, 10, 20, and so on.
        let bridge = made(60, 10, 0.0, 0.0);
        read(&bridge, 40);
        assert_eq!([28.0, 29.0, 30.5, 31.0, 38.0].map(|time| reaches(&bridge, time, 40.0)), [false, false, false, true, true]);
        // So far away that the one they need would have gone before they are there.
        let long = made(60, 30, 0.0, 0.0);
        assert_eq!([10.0, 25.0, 29.0, 31.0, 40.0, 50.0].map(|time| reaches(&long, time, 0.0)), [true, false, false, true, true, false]);
    }

    /// Sends somebody there at once who has read with `now` until then.
    fn send(bridge: &Bridge, time: f64, current: f64, now: &AtomicBool) -> bool {
        bridge.seek_place(time, current).is_some() && bridge.gate()(now)
    }

    /// Whether somebody is still to be sent somewhere.
    pub fn has_to_wait(bridge: &Bridge) -> bool {
        lock(&bridge.0.buffer).waits.is_some()
    }

    /// Windows goes on reading for a moment after somebody has gone elsewhere.
    #[test]
    fn what_somebody_was_sent_to_stays_until_he_is_there() {
        // One in ten pieces can be drawn alone. That of 31 seconds needs the one of 30.
        let bridge = made(60, 10, 0.0, 0.0);
        let (old, new, last) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false));
        assert!(read_as(&bridge, 40 * PART, &old).is_ok() && send(&bridge, 31.0, 40.0, &old));
        assert!(read_as(&bridge, 48 * PART, &old).is_ok());
        assert_eq!(lock(&bridge.0.buffer).gone(), 30 * PART);
        assert_eq!(read_as(&bridge, 30 * PART + 100, &new).unwrap(), 200);
        // From then on, everything is as usual.
        assert!(lock(&bridge.0.buffer).stay.is_none());
        assert!(read_as(&bridge, 48 * PART + 100, &new).is_ok());
        assert_eq!(lock(&bridge.0.buffer).gone(), 32 * PART);
        assert_eq!(read_as(&bridge, 30 * PART + 100, &new).unwrap_err().kind(), io::ErrorKind::NotFound);

        // Two places in a moment, in both orders. Windows gets to the first one before it goes to the second.
        for places in [[33.0, 21.0], [21.0, 33.0]] {
            let bridge = made(60, 10, 0.0, 0.0);
            assert!(read_as(&bridge, 30 * PART, &old).is_ok());
            assert!(send(&bridge, places[0], 30.0, &old) && bridge.seek_place(places[1], places[0]).is_some(), "{places:?}");
            assert!(read_as(&bridge, 48 * PART, &old).is_ok());
            let key = |place: f64| (place / 10.0) as u64 * 10 * PART + 100;
            assert!(read_as(&bridge, key(places[0]), &new).is_ok(), "{places:?}");
            assert!(bridge.gate()(&new) && read_as(&bridge, key(places[1]), &last).is_ok(), "{places:?}");
        }

        // Nobody ever comes. That does not fill the memory.
        let bridge = made(200, 10, 0.0, 0.0);
        assert!(read_as(&bridge, 40 * PART, &old).is_ok() && send(&bridge, 31.0, 40.0, &old));
        for part in 41..94 {
            assert!(read_as(&bridge, part * PART, &old).is_ok());
            assert_eq!(lock(&bridge.0.buffer).gone(), (part - 16).min(30) * PART);
        }
        assert!(read_as(&bridge, 95 * PART, &old).is_ok() && lock(&bridge.0.buffer).stay.is_none());
        assert_eq!(lock(&bridge.0.buffer).gone(), 79 * PART);
    }

    /// Both places need the same picture. Whoever gets to the first one does not get to the second one with that.
    #[test]
    fn the_first_of_two_does_not_take_away_what_the_second_needs() {
        let (old, first, second) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false));
        let begin = |count: u64| {
            let bridge = made(count, 10, 0.0, 0.0);
            assert!(read_as(&bridge, 40 * PART, &old).is_ok());
            // The second one has to wait until the player has arrived at the first one.
            assert!(send(&bridge, 31.0, 40.0, &old) && bridge.seek_place(32.0, 31.0).is_some());
            assert_eq!(read_as(&bridge, 30 * PART + 100, &first).unwrap(), 200);
            assert!(lock(&bridge.0.buffer).stay.is_none() && has_to_wait(&bridge));
            bridge
        };
        let gone = |bridge: &Bridge| lock(&bridge.0.buffer).gone();

        let bridge = begin(60);
        assert!(read_as(&bridge, 48 * PART, &first).is_ok());
        assert_eq!(gone(&bridge), 30 * PART);
        // It is sent on, but what was wanted for the first place still comes, also from the same piece.
        assert!(bridge.gate()(&first) && !has_to_wait(&bridge));
        assert!(read_as(&bridge, 30 * PART + 100, &first).is_ok() && read_as(&bridge, 49 * PART, &first).is_ok());
        assert_eq!(gone(&bridge), 30 * PART);
        assert_eq!(read_as(&bridge, 30 * PART + 100, &second).unwrap(), 200);
        // From then on, everything is as usual.
        assert!(lock(&bridge.0.buffer).stay.is_none() && read_as(&bridge, 50 * PART, &second).is_ok());
        assert_eq!(gone(&bridge), 34 * PART);

        // So much is read for the first one that the memory would be full. Then nobody is sent to the second one.
        let bridge = begin(200);
        for part in 41..94 {
            assert!(read_as(&bridge, part * PART, &first).is_ok());
            assert_eq!(gone(&bridge), (part - 16).min(30) * PART);
        }
        assert!(read_as(&bridge, 95 * PART, &first).is_ok());
        assert_eq!(gone(&bridge), 79 * PART);
        assert!(!bridge.gate()(&first) && bridge.seek_place(32.0, 95.0).is_none());
    }

    #[test]
    fn nothing_goes_away_for_whoever_was_stopped() {
        let bridge = made(60, 1, 0.0, 0.0);
        read(&bridge, 20);
        let state = |bridge: &Bridge| {
            let buffer = lock(&bridge.0.buffer);
            (buffer.read, buffer.parts.len(), buffer.gone(), buffer.reader)
        };
        let before = state(&bridge);
        // Everything that he asks for is there, but he has been stopped in the meantime.
        for at in [0, 20 * PART, 50 * PART, 60 * PART - 100] {
            assert_eq!(read_as(&bridge, at, &AtomicBool::new(true)).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        }
        assert_eq!(state(&bridge), before);
        read(&bridge, 50);
        assert_eq!(state(&bridge).2, 34 * PART);
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn pieces_of_a_real_film_say_what_they_need() {
        let Some(tool) = find(None) else { return };
        let dir = crate::stream::tests::Folder::new("keys");
        let tiny = dir.write("tiny.mp4", TINY);
        // One picture in three seconds, or in each second.
        for (every, keys) in [("99", 1), ("10", 3)] {
            let Some(film) = made_with(&tool, &tiny, &["-c:v", "libx264", "-g", every, "-sc_threshold", "0", "-c:a", "copy"], &dir.0.join(format!("{every}.mkv"))) else { return };
            let input = Input::File(film);
            let bridge = Bridge::start(&tool, &input, &look_into(&tool, &input).unwrap(), 0.0, true, Waker::none());
            let began = Instant::now();
            while bridge.source().size().is_none() {
                assert!(began.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
            let pieces: Vec<bool> = lock(&bridge.0.buffer).mender.pieces.iter().map(|piece| piece.is_key).collect();
            assert!(pieces.len() >= 3 && pieces[0] && pieces.iter().filter(|is_key| **is_key).count() == keys, "{every}: {pieces:?}");
        }
    }

    /// As if ffmpeg were still at work, and had only made the first three pieces so far.
    pub fn is_still_made(bridge: &Bridge) {
        let mut buffer = lock(&bridge.0.buffer);
        buffer.mender.pieces.truncate(3);
        buffer.how = None;
    }

    /// Whether somebody has ended ffmpeg.
    pub fn is_stopped(bridge: &Bridge) -> bool {
        lock(&bridge.0.buffer).is_enough
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_film_is_made_out_of_another() {
        let Some(tool) = find(None) else { return };
        let server = Arc::new(Server::start(Arc::new(TINY.to_vec()), "tiny.mp4").unwrap());
        let input = Input::Served(server);
        let about = look_into(&tool, &input).unwrap();
        let video = about.video.as_ref().unwrap();
        assert_eq!((video.width, video.height, about.audio, about.subtitles.len()), (96, 64, Some(Audio { index: 1, channels: 1 }), 0));
        assert!((about.duration.unwrap() - 3.0).abs() < 0.2 && video.may_be_copied());
        for (from, may_copy) in [(0.0, true), (1.75, true), (1.75, false)] {
            let bridge = Bridge::start(&tool, &input, &about, from, may_copy, Waker::none());
            let source = bridge.source();
            let began = Instant::now();
            while source.size().is_none() {
                assert!(began.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(bridge.trouble(), None);
            // Copied pictures begin where they can, new ones where they should. There is one at every second. The first of
            // them has to be there a little earlier, if others need it to be drawn.
            let (begins, place) = bridge.begins().unwrap();
            let expected = if from == 0.0 { 0.0 } else if may_copy { 1.0 } else { from };
            assert!((-0.25..0.05).contains(&(begins - expected)), "{begins} instead of {expected}");
            assert!((begins + place - from).abs() < 0.25, "{begins} and {place}");
            assert!(bridge.made_until().unwrap() >= begins + 0.9);
            let tracks = crate::containers::tracks(&*source).unwrap();
            assert!(tracks.video && tracks.audio);
        }
        // Nothing more comes after somebody has said so, but nobody gets an error for it.
        let bridge = Bridge::start(&tool, &input, &about, 0.0, true, Waker::none());
        bridge.stop();
        let (source, began) = (bridge.source(), Instant::now());
        while source.size().is_none() {
            assert!(began.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(source.read_at(&mut [0; 100], 0, &PATIENT).is_ok() && bridge.trouble().is_none());
        // A file on the disk, and one that is no film.
        let dir = crate::stream::tests::Folder::new("films");
        let file = Input::File(dir.write("도봉산 100%, 'a'.mp4", TINY));
        assert_eq!(look_into(&tool, &file).unwrap(), about);
        let playlist = "#EXTM3U\n#EXTINF:10,\nfile:///C:/Windows/win.ini\n#EXT-X-ENDLIST\n";
        assert_eq!(look_into(&tool, &Input::File(dir.write("list.ts", playlist))), None);
        let nothing = Bridge::start(&tool, &Input::File(dir.0.join("none.mkv")), &about, 0.0, true, Waker::none());
        let began = Instant::now();
        while nothing.trouble().is_none() {
            assert!(began.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(nothing.begins().is_none() && Extraction::start(Path::new(r"Q:\ffmpeg.exe"), &file, 0, Waker::none()).is_err());
    }
}
