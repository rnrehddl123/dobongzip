//! Joins several films into one MP4 file. ffmpeg does all of the work, and nothing in here knows anything about windows.
//!
//! The films may differ in everything: each of them is fitted into the size of the first one, and those without sound are silent for as long as
//! they take. Only if all of them are packed in exactly the same way, they can be put behind each other as they are.
//!
//! The originals are only ever read, and ffmpeg gets them from [`Server`] without hearing their names. The new file has a name that means nothing
//! until it is complete, and never takes the place of another one.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use crate::chan::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use dz_engine::error::os_message;
use dz_engine::lang::{tr, Text};
use dz_engine::streams::{open_shared, Files, ReadAt};
use dz_engine::{names, trf, util, Control, Error, Result};

use crate::containers::{boxes, bytes};
use crate::encode::{EncodeOutput, EncodeProgress, MaxHeight, Quality};
use crate::ffmpeg::{self, Input, Inquiry, Worker, FILMS};
use crate::filminfo::{self, Kind, Movie, Track};
use crate::loopback::Server;
use crate::portable;
use crate::session::Session;
use crate::stream::{stopped, Source, HEARS_AFTER};

/// All of them are open at the same time, and each needs its part of a command that Windows does not allow to be of any length.
pub const MOST_CLIPS: usize = 50;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConcatOptions {
    /// Never more than 1080 lines, and packed more tightly.
    pub is_small: bool,
    pub quality: Quality,
    /// Of films that stand upright, the width counts instead. Nothing gets larger than the first film.
    pub max_height: MaxHeight,
    /// Kilobits per second.
    pub audio_kbps: u32,
    /// Puts them behind each other as they are, if [`can_fast_copy`] says so. Otherwise it makes no difference.
    pub fast_copy: bool,
    /// `None` is the folder of the first one.
    pub output_dir: Option<PathBuf>,
}

// ---- what there is in the originals ----

/// What is known about one of the films.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConcatClip {
    pub name: String,
    pub bytes: u64,
    /// In seconds.
    pub duration: Option<f64>,
    /// The pictures. `None` if there are none.
    video: Option<Track>,
    /// The track with sound that is played by itself, and which one that is, counted from zero.
    sound: Option<Track>,
    sound_at: usize,
    /// Only of MP4 files.
    lanes: Option<Lanes>,
}

impl ConcatClip {
    fn of(movie: &Movie, name: &str, bytes: u64, lanes: Option<Lanes>) -> ConcatClip {
        let sounds: Vec<&Track> = movie.of(Kind::Sound).collect();
        let sound_at = sounds.iter().position(|track| track.is_default).unwrap_or(0);
        // Pictures that begin late count from their first one, unless there is sound before that.
        let pictures = lanes.as_ref().and_then(Lanes::pictures).map(|lane| lane.seconds).filter(|seconds| sounds.is_empty() && *seconds > 0.0);
        ConcatClip {
            name: name.to_string(),
            bytes,
            duration: movie.duration.filter(|seconds| seconds.is_finite() && *seconds > 0.0).map(|seconds| pictures.map_or(seconds, |pictures| seconds.min(pictures))),
            video: movie.of(Kind::Video).next().cloned(),
            sound: sounds.get(sound_at).map(|track| (*track).clone()),
            sound_at,
            lanes,
        }
    }

    /// As it is seen: upright, and with pixels that are square.
    pub fn size(&self) -> Option<(u32, u32)> {
        let video = self.video.as_ref()?;
        let (width, height) = video.shown.or(video.size)?;
        Some(if matches!(video.turn, 90 | 270) { (height, width) } else { (width, height) })
    }

    /// Whether it can be a part of the new film.
    pub fn is_film(&self) -> bool {
        self.size().is_some()
    }

    fn colors(&self) -> &str {
        self.video.as_ref().and_then(|video| video.colors.as_deref()).unwrap_or_default()
    }

    fn is_hdr(&self) -> bool {
        self.colors().contains("(HDR)")
    }

    #[cfg(test)]
    pub fn sample(name: &str, size: (u32, u32), duration: f64, has_sound: bool) -> ConcatClip {
        let video = Track { codec: "H.264".into(), profile: "High@L4".into(), size: Some(size), rate: Some(30.0), bits: Some(8), chroma: "4:2:0", ..Default::default() };
        let sound = Track { kind: Kind::Sound, codec: "AAC".into(), profile: "LC".into(), channels: Some(2), samples: Some(48_000), ..Default::default() };
        let lane = |kind: &[u8; 4], ticks| Lane { kind: *kind, ticks, seconds: duration, setup: vec![1, 2, 3], is_plain: true };
        let lanes = [Some(lane(b"vide", 15_360)), has_sound.then(|| lane(b"soun", 48_000))].into_iter().flatten().collect();
        ConcatClip { name: name.into(), bytes: 1000, duration: Some(duration), video: Some(video), sound: has_sound.then_some(sound), sound_at: 0, lanes: Some(Lanes(lanes)) }
    }
}

/// One track of an MP4 file, as far as another one has to be the same to come behind it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Lane {
    /// "vide", "soun"
    kind: [u8; 4],
    /// How many of them a second has.
    ticks: u32,
    seconds: f64,
    /// How the pictures are to be unpacked, which stands only once in the new file.
    setup: Vec<u8>,
    /// All of it is played from its beginning on.
    is_plain: bool,
}

/// All tracks of an MP4 file, also those that nobody sees or hears: ffmpeg finds the right ones by their numbers.
#[derive(Clone, Debug, Default, PartialEq)]
struct Lanes(Vec<Lane>);

type Place = (u64, u64);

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

/// How many ticks a second has, and how many there are, which stands behind two dates of either length.
fn clock(source: &dyn Source, (from, _): Place) -> Option<(u32, u64)> {
    let number = |at: u64| bytes(source, from + at).map(u32::from_be_bytes);
    let (ticks, length) = match bytes::<1>(source, from)? {
        [1] => (number(20)?, u64::from_be_bytes(bytes(source, from + 24)?)),
        _ => (number(12)?, number(16)? as u64),
    };
    (ticks > 0).then_some((ticks, length))
}

impl Lanes {
    /// `None` if it is no MP4 file.
    fn read(source: &dyn Source) -> Option<Lanes> {
        let moov = inner(source, (0, source.size()?), &[b"moov"])?;
        let (whole, _) = clock(source, inner(source, moov, &[b"mvhd"])?)?;
        let mut lanes = Vec::new();
        boxes(source, moov.0, moov.1, |kind, from, to| {
            if &kind == b"trak" {
                // It counts even if nothing is known about it.
                lanes.push(Lane::read(source, (from, to), whole).unwrap_or_default());
            }
            true
        });
        Some(Lanes(lanes))
    }

    fn pictures(&self) -> Option<&Lane> {
        self.0.iter().find(|lane| &lane.kind == b"vide")
    }

    fn sound(&self, at: usize) -> Option<&Lane> {
        self.0.iter().filter(|lane| &lane.kind == b"soun").nth(at)
    }
}

impl Lane {
    fn read(source: &dyn Source, track: Place, whole: u32) -> Option<Lane> {
        /// Pictures that need later ones, and sound that has to begin before it is heard, are always a little late.
        const LATE: f64 = 0.25;
        let kind = bytes(source, inner(source, track, &[b"mdia", b"hdlr"])?.0 + 8)?;
        let (ticks, length) = clock(source, inner(source, track, &[b"mdia", b"mdhd"])?)?;
        let seconds = length as f64 / ticks as f64;
        let is_plain = inner(source, track, &[b"edts", b"elst"]).is_none_or(|(from, _)| {
            let number = |at: u64| bytes(source, from + at).map(u32::from_be_bytes);
            let first = match (bytes::<1>(source, from), number(4)) {
                (Some([1]), Some(1)) => bytes(source, from + 8).map(u64::from_be_bytes).zip(bytes(source, from + 16).map(i64::from_be_bytes)),
                (Some([0]), Some(1)) => number(8).map(u64::from).zip(number(12).map(|begin| begin as i32 as i64)),
                _ => None,
            };
            first.is_some_and(|(played, begin)| {
                let (played, begin) = (played as f64 / whole as f64, begin as f64 / ticks as f64);
                (0.0..=LATE).contains(&begin) && played + LATE >= seconds
            })
        });
        let setup = if &kind == b"vide" { setup(source, track) } else { None };
        Some(Lane { kind, ticks, seconds, setup: setup.unwrap_or_default(), is_plain })
    }
}

/// Four letters that say how the pictures are packed, and everything that has to be known before the first one.
fn setup(source: &dyn Source, track: Place) -> Option<Vec<u8>> {
    /// Size and the like stand in front of it.
    const BEHIND: u64 = 78;
    const LONGEST: u64 = 64 << 10;
    let (from, to) = inner(source, track, &[b"mdia", b"minf", b"stbl", b"stsd"])?;
    // Nobody can go by the first one if there are several.
    let count = u32::from_be_bytes(bytes(source, from + 4)?);
    let mut found = None;
    boxes(source, from + 8, to, |kind, from, to| {
        boxes(source, from + BEHIND, to, |inner, from, to| {
            if matches!(&inner, b"avcC" | b"hvcC") && to - from <= LONGEST {
                let mut data = vec![0; (to - from) as usize];
                let is_there = source.read_at(&mut data, from, &AtomicBool::new(false)).is_ok_and(|n| n == data.len());
                found = is_there.then(|| [&kind[..], &data].concat());
            }
            found.is_none()
        });
        false
    });
    found.filter(|_| count == 1)
}

/// Looks into the films one after the other, and tells what it has found about each of them. Most files say enough about themselves. ffmpeg is only
/// asked about the others, if there is one. After `stop` was cancelled, nobody hears anything any more.
pub fn probe_clips(sources: &[PathBuf], tool: Option<&Path>, stop: &Control, mut found: impl FnMut(&Path, ConcatClip)) {
    for path in sources {
        let clip = Original::open(path, &Arc::default()).map(|original| original.look(tool, stop)).unwrap_or_default();
        if stop.is_cancelled() {
            return;
        }
        found(path, clip);
    }
}

/// One of the films that are joined. As long as it is open, nobody can write to it.
struct Original {
    source: Arc<Held>,
    name: String,
    bytes: u64,
    date: Option<SystemTime>,
}

struct Held {
    file: Files,
    /// Without anything to read, ffmpeg has nothing to do.
    is_paused: Arc<AtomicBool>,
    /// Something in it could not be read. ffmpeg takes that for the end.
    is_damaged: AtomicBool,
}

impl Held {
    fn of(file: File, is_paused: &Arc<AtomicBool>) -> io::Result<Held> {
        Ok(Held { file: Files::from_file(file)?, is_paused: is_paused.clone(), is_damaged: AtomicBool::new(false) })
    }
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
                Err(e) => {
                    self.is_damaged.store(true, Ordering::Release);
                    return Err(e);
                }
            }
        }
        Ok(done)
    }
}

fn not_handed_over(e: &io::Error) -> Error {
    Error::Other(trf!("FFmpeg에 파일을 넘겨주지 못했습니다: {}", "Could not hand the file over to FFmpeg: {}", os_message(e)))
}

impl Original {
    fn open(path: &Path, is_paused: &Arc<AtomicBool>) -> Result<Original> {
        let failed = |e: io::Error| Error::io(tr("파일을 열지", "open the file"), path, &e);
        let file = open_shared(path).map_err(failed)?;
        let about = file.metadata().map_err(failed)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let source = Arc::new(Held::of(file, is_paused).map_err(failed)?);
        Ok(Original { source, name, bytes: about.len(), date: about.modified().ok() })
    }

    fn look(&self, tool: Option<&Path>, stop: &Control) -> ConcatClip {
        let mut movie = Movie::read(&*self.source, u64::MAX).unwrap_or_default();
        if let Some(tool) = tool.filter(|_| !tells_enough(&movie)) {
            self.ask(&mut movie, tool, stop);
        }
        ConcatClip::of(&movie, &self.name, self.bytes, Lanes::read(&*self.source))
    }

    /// What ffmpeg says about the tracks takes the place of what is known already. It says nothing about films that lie on their side.
    fn ask(&self, movie: &mut Movie, tool: &Path, stop: &Control) {
        let Ok(server) = Server::start(self.source.clone(), &self.name) else { return };
        let Some(about) = answer(tool, &Input::Served(Arc::new(server)), stop) else { return };
        let turn = movie.of(Kind::Video).next().map_or(0, |video| video.turn);
        let mut tracks = filminfo::from_ffmpeg(&about.tracks);
        if let Some(video) = tracks.iter_mut().find(|track| track.kind == Kind::Video) {
            video.turn = turn;
        }
        movie.duration = movie.duration.or(about.duration);
        if !tracks.is_empty() {
            movie.tracks = tracks;
        }
    }
}

/// `None` as soon as somebody cancels `stop`, and then ffmpeg has ended as well.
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

/// Whether everything stands in the file itself that decides how it is joined with others.
fn tells_enough(movie: &Movie) -> bool {
    let is_clear = |track: &Track| match track.kind {
        // Fine colors may mean a brightness that has to be changed, and that may only stand in the pictures themselves.
        Kind::Video => track.size.is_some() && !track.chroma.is_empty() && track.bits.is_some_and(|bits| bits == 8 || track.colors.is_some()),
        Kind::Sound => !track.codec.is_empty(),
        Kind::Subtitles => true,
    };
    movie.of(Kind::Video).next().is_some() && movie.duration.is_some() && movie.tracks.iter().all(is_clear)
}

// ---- how it is done ----

/// Whether they can be put behind each other as they are.
pub fn can_fast_copy(clips: &[ConcatClip]) -> bool {
    why_not_fast(clips).is_none()
}

/// Why not, in a few words. What says how to unpack the pictures stands only once in the new file, so whatever is a little different would come out
/// as garbage, although nobody complains about it.
pub fn why_not_fast(clips: &[ConcatClip]) -> Option<Text> {
    const KIND: Text = Text("H.264·HEVC로 된 MP4·MOV 파일만 됩니다", "Only for MP4 and MOV files with H.264 or HEVC");
    const SIZE: Text = Text("해상도나 방향이 서로 다릅니다", "Their resolutions or orientations differ");
    const SOUND: Text = Text("소리의 형식이 서로 다릅니다", "Their sound formats differ");
    const SETUP: Text = Text("인코딩 설정이 서로 다릅니다", "Their encoder settings differ");
    let is_usual = |clip: &ConcatClip| {
        let is_seen = clip.video.as_ref().is_some_and(|video| ["H.264", "HEVC"].contains(&video.codec.as_str()) && video.bits == Some(8) && video.chroma == "4:2:0");
        let is_heard = clip.sound.as_ref().is_none_or(|sound| ["AAC", "HE-AAC", "HE-AAC v2", "MP3"].contains(&sound.codec.as_str()) && sound.profile != "xHE-AAC");
        // Films that come in pieces do not say how long their tracks are.
        let has_setup = clip.lanes.as_ref().and_then(Lanes::pictures).is_some_and(|lane| !lane.setup.is_empty() && lane.seconds > 0.0);
        is_seen && is_heard && has_setup && !clip.is_hdr()
    };
    let same = |what: &dyn Fn(&ConcatClip, &ConcatClip) -> bool| clips.windows(2).all(|pair| what(&pair[0], &pair[1]));
    let shape = |clip: &ConcatClip| clip.video.as_ref().map(|video| (video.size, video.shown, video.turn));
    let sound = |clip: &ConcatClip| clip.sound.as_ref().map(|sound| (sound.codec.clone(), sound.profile.clone(), sound.channels, sound.samples));
    // Nothing is played before its time if the tracks are the same ones, and count in the same way.
    let tracks = |clip: &ConcatClip| clip.lanes.iter().flat_map(|lanes| &lanes.0).map(|lane| (lane.kind, lane.ticks, lane.setup.clone())).collect::<Vec<_>>();
    if clips.len() < 2 || !clips.iter().all(is_usual) {
        Some(KIND)
    } else if !same(&|a, b| shape(a) == shape(b)) {
        Some(SIZE)
    } else if !same(&|a, b| sound(a) == sound(b) && a.sound_at == b.sound_at) {
        Some(SOUND)
    } else if !same(&|a, b| tracks(a) == tracks(b)) || !clips.iter().flat_map(|clip| &clip.lanes).all(|lanes| lanes.0.iter().all(|lane| lane.is_plain)) {
        Some(SETUP)
    } else {
        None
    }
}

/// Pictures per second that films usually have, and how ffmpeg gets to know them exactly.
const RATES: [(f64, &str); 9] = [
    (24_000.0 / 1001.0, "24000/1001"),
    (24.0, "24"),
    (25.0, "25"),
    (30_000.0 / 1001.0, "30000/1001"),
    (30.0, "30"),
    (48.0, "48"),
    (50.0, "50"),
    (60_000.0 / 1001.0, "60000/1001"),
    (60.0, "60"),
];

/// As many as the fastest of them has, so that nothing of it gets lost, but never more than 60. Phones have a little less than what they mean.
fn common_rate(clips: &[ConcatClip]) -> (f64, &'static str) {
    let mut rate = clips.iter().filter_map(|clip| clip.video.as_ref()?.rate).filter(|rate| rate.is_finite()).fold(0.0, f64::max);
    while rate > 60.5 {
        rate /= 2.0;
    }
    if rate < 20.0 {
        return RATES[4];
    }
    *RATES.iter().find(|(usual, _)| *usual >= rate - 0.005).unwrap_or(&RATES[RATES.len() - 1])
}

fn lines_of(height: MaxHeight) -> Option<u32> {
    match height {
        MaxHeight::Original => None,
        MaxHeight::P1080 => Some(1080),
        MaxHeight::P720 => Some(720),
        MaxHeight::P480 => Some(480),
    }
}

/// The size of the first film, unless that is more than wanted. Every second line has colors, so there must be no odd number of them.
fn common_size((width, height): (u32, u32), most: Option<u32>) -> (u32, u32) {
    let short = width.min(height);
    let most = most.unwrap_or(short).min(short);
    let fit = |side: u32| ((side as u64 * most as u64 + short as u64 / 2) / short.max(1) as u64) as u32 / 2 * 2;
    (fit(width).max(2), fit(height).max(2))
}

/// Everything that is known before the work begins.
#[derive(Debug)]
pub struct ConcatPlan<'a> {
    options: &'a ConcatOptions,
    clips: &'a [ConcatClip],
    size: (u32, u32),
    rate: (f64, &'static str),
    /// At least one of them can be heard.
    has_sound: bool,
    /// In seconds. `None` if one of them does not say how long it is.
    total: Option<f64>,
}

fn add(words: &mut Vec<String>, more: &[&str]) {
    words.extend(more.iter().map(|word| word.to_string()));
}

impl<'a> ConcatPlan<'a> {
    pub fn new(options: &'a ConcatOptions, clips: &'a [ConcatClip]) -> std::result::Result<ConcatPlan<'a>, String> {
        if clips.len() < 2 {
            return Err(tr("이어 붙일 동영상을 두 개 이상 고르세요.", "Choose at least two videos to join.").into());
        }
        if clips.len() > MOST_CLIPS {
            return Err(too_many());
        }
        if let Some(clip) = clips.iter().find(|clip| !clip.is_film()) {
            return Err(trf!("‘{}’에는 이어 붙일 화면이 없습니다. 손상되었거나 지원하지 않는 형식입니다.", "There are no pictures to join in ‘{}’. It is damaged or its format is not supported.", clip.name));
        }
        let most = lines_of(options.max_height).or(options.is_small.then_some(1080));
        Ok(ConcatPlan {
            options,
            clips,
            size: common_size(clips[0].size().unwrap_or_default(), most),
            rate: common_rate(clips),
            has_sound: clips.iter().any(|clip| clip.sound.is_some()),
            total: clips.iter().map(|clip| clip.duration).sum(),
        })
    }

    fn may_copy(&self) -> bool {
        self.options.fast_copy && can_fast_copy(self.clips)
    }

    /// How one of the films becomes like all others: first its pictures, then its sound.
    fn fitted(&self, at: usize) -> String {
        let (clip, (width, height), (rate, rate_text)) = (&self.clips[at], self.size, self.rate);
        let mut filters = Vec::new();
        // Whatever begins later stands still until then, so that the sound still belongs to it.
        let pictures = format!("fps={rate_text}:start_time=0");
        // Pictures that are left out do not have to be made smaller.
        let is_faster = clip.video.as_ref().and_then(|video| video.rate).is_some_and(|own| own > rate + 0.01);
        if is_faster {
            filters.push(pictures.clone());
        }
        // ffmpeg has put it upright before that. Without square pixels, it would be fitted into the wrong place.
        filters.push("scale=iw*sar:ih,setsar=1".to_string());
        let fit = format!("scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2");
        if clip.is_hdr() {
            filters.extend([fit, self.usual_light(clip)]);
        } else {
            // What does not say it is meant as films of its size usually are.
            let is_large = clip.size().is_some_and(|(width, height)| width.max(height) >= 1280 || width.min(height) >= 720);
            let colors = match clip.colors() {
                "BT.601" => ":in_color_matrix=bt601:out_color_matrix=bt709",
                "" if !is_large => ":in_color_matrix=bt601:out_color_matrix=bt709",
                "BT.2020" => ":in_color_matrix=bt2020:out_color_matrix=bt709",
                _ => "",
            };
            filters.push(format!("{fit}{colors}:out_range=tv"));
        }
        filters.push(format!("format=yuv420p,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black,setsar=1"));
        if !is_faster {
            filters.push(pictures);
        }
        filters.push("setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709".into());
        // A large V leaves out the covers of albums.
        let mut all = format!("[{at}:V:0]{}[v{at}];", filters.join(","));
        const LIKE_ALL: &str = "aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo";
        if self.has_sound && clip.sound.is_some() {
            all += &format!("[{at}:a:{}]aresample=48000:async=1:first_pts=0,{LIKE_ALL}[a{at}];", clip.sound_at);
        } else if self.has_sound {
            // Files may be wrong about how long they are. The filter that joins them goes on with silence until the pictures are over.
            all += &format!("anullsrc=r=48000:cl=stereo,atrim=duration=0.05,{LIKE_ALL}[a{at}];");
        }
        all
    }

    /// Makes the brightness of HDR films into what every screen can show.
    fn usual_light(&self, clip: &ConcatClip) -> String {
        let primaries = if clip.colors().starts_with("Display P3") { "smpte432" } else { "bt2020" };
        let transfer = if clip.colors().contains("PQ") { "smpte2084" } else { "arib-std-b67" };
        format!(
            "zscale=tin={transfer}:min=bt2020nc:pin={primaries}:t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,\
             zscale=t=bt709:m=bt709:r=tv,format=yuv420p,sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA,sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL"
        )
    }

    /// The filter that joins them does not go on with silence after the last one, so that has to be done behind it.
    fn ends_silent(&self) -> bool {
        self.has_sound && self.clips.last().is_some_and(|clip| clip.sound.is_none())
    }

    fn filter(&self) -> String {
        let count = self.clips.len();
        let fitted: String = (0..count).map(|at| self.fitted(at)).collect();
        let pairs: String = (0..count).map(|at| if self.has_sound { format!("[v{at}][a{at}]") } else { format!("[v{at}]") }).collect();
        let end = match (self.has_sound, self.ends_silent()) {
            (false, _) => "0[v]",
            (true, false) => "1[v][a]",
            (true, true) => "1[v][joined];[joined]apad[a]",
        };
        format!("{fitted}{pairs}concat=n={count}:v=1:a={end}")
    }

    /// What ffmpeg is told behind the originals, except for the filters and the name of the new file.
    fn words(&self, copies: bool) -> Vec<String> {
        let mut words = Vec::new();
        if copies {
            add(&mut words, &["-map", "0:V:0"]);
            if self.has_sound {
                add(&mut words, &["-map", &format!("0:a:{}", self.clips[0].sound_at)]);
            }
            add(&mut words, &["-c", "copy"]);
            if self.clips[0].video.as_ref().is_some_and(|video| video.codec == "HEVC") {
                // Apple and Windows do not play it under any other name.
                add(&mut words, &["-tag:v", "hvc1"]);
            }
        } else {
            add(&mut words, &["-map", "[v]"]);
            // From the best one to the smallest one.
            let all = if self.options.is_small { ["18", "20", "23", "26"] } else { ["16", "18", "20", "23"] };
            add(&mut words, &["-c:v", "libx264", "-preset", "fast", "-crf", all[self.options.quality as usize], "-pix_fmt", "yuv420p"]);
            if self.has_sound {
                add(&mut words, &["-map", "[a]", "-c:a", "aac", "-b:a", &format!("{}k", self.options.audio_kbps)]);
            }
            if self.ends_silent() {
                // The silence has no end of its own. Real sound may be longer than the pictures, and is never cut off.
                add(&mut words, &["-shortest"]);
            }
        }
        // The chapters and the title of the first one say nothing about the others.
        add(&mut words, &["-map_chapters", "-1", "-metadata", "title=", "-movflags", "+faststart", "-f", "mp4"]);
        words
    }

    /// Whether everything is there after the films were only put behind each other.
    fn is_whole(&self, made: &Lanes) -> bool {
        let seconds = |lane: &dyn Fn(&Lanes, usize) -> Option<f64>| self.clips.iter().map(|clip| lane(clip.lanes.as_ref()?, clip.sound_at)).sum::<Option<f64>>();
        let is_like = |wanted: Option<f64>, got: Option<&Lane>| wanted.zip(got).is_some_and(|(wanted, got)| (wanted - got.seconds).abs() <= 0.5 + wanted * 0.02);
        is_like(seconds(&|lanes, _| Some(lanes.pictures()?.seconds)), made.pictures())
            && (!self.has_sound || is_like(seconds(&|lanes, at| Some(lanes.sound(at)?.seconds)), made.sound(0)))
    }
}

pub fn too_many() -> String {
    trf!("한 번에 {MOST_CLIPS}개까지만 이어 붙일 수 있습니다. 나누어 이어 붙여 주세요.", "Up to {MOST_CLIPS} videos can be joined at once. Please join them in parts.")
}

// ---- the work ----

/// What the new file is called unless that name is taken.
pub fn output_name(first: &str) -> String {
    let stem = names::split_extension(first).0;
    trf!("{stem} 이어붙이기.mp4", "{stem} joined.mp4")
}

/// Joins them in this order. Whoever stops it with `control` gets [`Error::Cancelled`], and nothing is left of the new file then.
pub fn concat(tool: &Path, sources: &[PathBuf], options: &ConcatOptions, control: &Control, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<EncodeOutput> {
    let is_paused = Arc::<AtomicBool>::default();
    let (mut originals, mut clips) = (Vec::new(), Vec::new());
    for path in sources {
        if control.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let original = Original::open(path, &is_paused)?;
        clips.push(original.look(Some(tool), control));
        originals.push(original);
    }
    if control.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let plan = ConcatPlan::new(options, &clips).map_err(Error::Other)?;
    let folder = options.output_dir.as_deref().or(sources[0].parent()).unwrap_or(Path::new("."));
    let films = originals.iter().map(|original| (original.source.clone() as Arc<dyn Source>, original.name.clone())).collect();
    let server = Server::start_many(films).map_err(|e| not_handed_over(&e))?;
    let work = Work { tool, originals: &originals, server, plan: &plan, partial: Partial::new(folder)?, control, is_paused: &is_paused };
    let (made, was_copied) = match plan.may_copy().then(|| work.make(true, on_progress)) {
        Some(Ok(made)) => (made, true),
        Some(Err(e)) if e == Error::Cancelled || work.server.failures() > 0 => return Err(e),
        // Making them anew always works, and only takes longer.
        _ => (work.make(false, on_progress)?, false),
    };
    let Work { partial, server, .. } = work;
    drop(server);
    let bytes = partial.path.metadata().map_or(0, |about| about.len());
    let seconds = made.0.iter().map(|lane| lane.seconds).fold(0.0, f64::max);
    // From here on there is no way back, and nobody hears that it was cancelled if it is there after all.
    let _sealed = control.seal().ok_or(Error::Cancelled)?;
    let path = partial.finish(folder, &output_name(&originals[0].name), originals[0].date)?;
    Ok(EncodeOutput {
        path,
        source_bytes: originals.iter().map(|original| original.bytes).sum(),
        bytes,
        was_copied,
        keyframe_note: false,
        is_short: plan.total.is_some_and(|total| seconds < total * 0.98 - 1.0),
        note: None,
    })
}

struct Work<'a> {
    tool: &'a Path,
    originals: &'a [Original],
    // Goes before the file, whose name is only free when nobody writes to it any more.
    server: Server,
    plan: &'a ConcatPlan<'a>,
    partial: Partial,
    control: &'a Control,
    is_paused: &'a AtomicBool,
}

impl Work<'_> {
    fn make(&self, copies: bool, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<Lanes> {
        let mut clock = Clock::new(self.plan.total);
        on_progress(clock.now());
        let result = self.attempt(copies, &mut clock, on_progress);
        // ffmpeg takes it for the end of the film, and does not mind.
        if self.server.failures() > 0 && !self.control.is_cancelled() {
            let name = self.originals.iter().find(|original| original.source.is_damaged.load(Ordering::Acquire)).map_or("", |original| &original.name);
            return Err(Error::Other(trf!("원본 파일을 끝까지 읽지 못해서 이어 붙이기를 그만두었습니다.\n{name}", "Joining was stopped because an original could not be read to its end.\n{name}")));
        }
        result?;
        let file = File::open(&self.partial.path).and_then(|file| Held::of(file, &Arc::default()));
        // An empty film has a header as well.
        let made = file.ok().and_then(|file| Lanes::read(&file)).filter(|made| {
            let has_pictures = made.pictures().is_some_and(|lane| lane.seconds > 0.0);
            let has_sound = !self.plan.has_sound || made.sound(0).is_some_and(|lane| lane.seconds > 0.0);
            has_pictures && has_sound && (!copies || self.plan.is_whole(made))
        });
        let made = made.ok_or_else(|| Error::Other(tr("이어 붙인 동영상이 올바르게 만들어지지 않았습니다.", "The joined video did not come out right.").into()))?;
        on_progress(EncodeProgress { fraction: Some(1.0), remaining: Some(0.0), ..clock.now() });
        Ok(made)
    }

    fn attempt(&self, copies: bool, clock: &mut Clock, on_progress: &mut dyn FnMut(EncodeProgress)) -> Result<()> {
        let addresses = self.server.addresses();
        // Goes away when ffmpeg has ended.
        let (command, _script) = self.command(copies, &addresses)?;
        if length_of(&command) > LONGEST_COMMAND {
            return Err(Error::Other(tr("파일 경로가 너무 길어서 FFmpeg를 실행할 수 없습니다. 경로가 더 짧은 폴더에 저장해 주세요.", "FFmpeg cannot be started because a file path is too long. Please save to a folder with a shorter path.").into()));
        }
        let (is_good, said) = run(command, self.control, self.is_paused, |data| clock.feed(data, on_progress))?;
        if is_good {
            return Ok(());
        }
        let said = addresses.iter().zip(self.originals).fold(said, |said, (address, original)| said.replace(address, &original.name));
        Err(Error::Other(reason(&said)))
    }

    /// Together with the text that it reads, if there is one.
    fn command(&self, copies: bool, addresses: &[String]) -> Result<(Command, Option<Script>)> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
        let mut command = ffmpeg::quiet(self.tool);
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        // The empty file that it writes to is there already, and is ours. Otherwise it is content with a film that has nothing but a header.
        command.args(["-y", "-nostats", "-loglevel", "error", "-abort_on", "empty_output+empty_output_stream"]);
        let mut script = None;
        if copies {
            let list = script.insert(Script::list(addresses)?);
            command.args(["-protocol_whitelist", "file,http,tcp", "-format_whitelist", &format!("concat,{FILMS}"), "-f", "concat", "-safe", "0", "-i"]);
            command.arg(as_file(&list.path));
        } else {
            for address in addresses {
                // Films may change their size on the way. Beginning anew with all filters would lose what has been joined already.
                command.args(["-reinit_filter:v", "0", "-protocol_whitelist", "http,tcp", "-format_whitelist", FILMS, "-i", address]);
            }
            let filter = self.plan.filter();
            if filter.len() <= LONGEST_FILTER {
                command.args(["-filter_complex", &filter]);
            } else {
                let script = script.insert(Script::new("filter.txt", &filter)?);
                command.arg("-/filter_complex").arg(as_file(&script.path));
            }
        }
        command.args(self.plan.words(copies)).args(["-progress", "pipe:1"]).arg(as_file(&self.partial.path));
        Ok((command, script))
    }
}

/// Windows allows 32767 letters.
const LONGEST_COMMAND: usize = 32_000;

/// Longer ones go into a file. FFmpeg only reads them from there since 7.0, so older ones still get the others as they always did.
const LONGEST_FILTER: usize = 8_000;

/// Every word may get quotation marks and has a space behind it.
fn length_of(command: &Command) -> usize {
    std::iter::once(command.get_program()).chain(command.get_args()).map(|word| word.len() + 3).sum()
}

/// Otherwise a part of the name could be mistaken for the kind of an address.
fn as_file(path: &Path) -> OsString {
    [OsStr::new("file:"), path.as_os_str()].into_iter().collect()
}

/// A text that ffmpeg reads. It goes away together with its folder.
struct Script {
    path: PathBuf,
    _session: Session,
}

impl Script {
    fn new(name: &str, text: &str) -> Result<Script> {
        let failed = |e: io::Error| Error::io(tr("임시 파일을 쓰지", "write a temporary file"), &portable::temp(), &e);
        let session = Session::new().map_err(failed)?;
        let path = session.root.join(name);
        File::create_new(&path).and_then(|mut file| file.write_all(text.as_bytes())).map_err(failed)?;
        Ok(Script { path, _session: session })
    }

    /// Tells which films come behind each other, and knows nothing but their addresses.
    fn list(addresses: &[String]) -> Result<Script> {
        let lines: String = addresses.iter().map(|address| format!("file '{address}'\n")).collect();
        Script::new("films.ffconcat", &format!("ffconcat version 1.0\n{lines}"))
    }
}

/// What ffmpeg complains about first is what has gone wrong. Everything after that only follows from it.
fn reason(said: &str) -> String {
    if said.contains("No space left on device") {
        return tr("디스크 공간이 부족해서 이어 붙이지 못했습니다.", "The videos could not be joined because the disk is full.").into();
    }
    // "[libx264 @ 000001d2f765c800] width not divisible by 2"
    let plain = |line: &str| line.trim().strip_prefix('[').and_then(|rest| rest.split_once("] ")).map_or(line.trim(), |(_, rest)| rest).trim().to_string();
    match said.lines().map(plain).find(|line| !line.is_empty()) {
        Some(line) => trf!("이어 붙이지 못했습니다.\nFFmpeg: {line}", "The videos could not be joined.\nFFmpeg: {line}"),
        None => tr("이어 붙이지 못했습니다. FFmpeg가 까닭을 알려 주지 않았습니다.", "The videos could not be joined, and FFmpeg does not say why.").into(),
    }
}

/// Reads how far ffmpeg has come: lines like "out_time_us=2000000", and after each round one with "progress=".
struct Clock {
    total: Option<f64>,
    pending: Vec<u8>,
    done: f64,
    speed: Option<f64>,
}

impl Clock {
    fn new(total: Option<f64>) -> Clock {
        Clock { total, pending: Vec::new(), done: 0.0, speed: None }
    }

    fn now(&self) -> EncodeProgress {
        let (done, speed) = (self.done, self.speed);
        let remaining = self.total.zip(speed).map(|(total, speed)| (total - done).max(0.0) / speed);
        // The end is only there when the file has got its name.
        EncodeProgress { fraction: self.total.map(|total| (done / total).clamp(0.0, 0.999)), done, speed, remaining }
    }

    fn feed(&mut self, data: &[u8], on_progress: &mut dyn FnMut(EncodeProgress)) {
        self.pending.extend_from_slice(data);
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            match String::from_utf8_lossy(&line).trim().split_once('=') {
                // Nobody knows it before the first picture is there.
                Some(("out_time_us", value)) => self.done = value.parse::<i64>().map_or(self.done, |micros| (micros as f64 / 1e6).max(self.done)),
                Some(("speed", value)) => self.speed = value.trim().trim_end_matches('x').parse().ok().filter(|speed: &f64| *speed > 0.0),
                Some(("progress", _)) => on_progress(self.now()),
                _ => {}
            }
        }
    }
}

/// Lets ffmpeg work until it is over, or until somebody has stopped it. Returns whether it is content, and the beginning of what it has complained
/// about. `take` gets everything that comes out of it, and `is_paused` is set as long as somebody wants it to wait.
fn run(mut command: Command, control: &Control, is_paused: &AtomicBool, mut take: impl FnMut(&[u8])) -> Result<(bool, String)> {
    const MOST_SAID: usize = 16 << 10;
    let failed = |e: io::Error| Error::Other(trf!("FFmpeg를 실행하지 못했습니다: {}", "Could not start FFmpeg: {}", os_message(&e)));
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    std::thread::scope(|scope| {
        // Whichever way this ends, it goes away before anybody waits for those who read from it.
        let mut worker = Worker::start(command).map_err(failed)?;
        let (output, complaints) = (worker.child.stdout.take(), worker.child.stderr.take());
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
            let (mut output, mut part) = (output?, [0; 4096]);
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
        Ok((status.success(), String::from_utf8_lossy(&said).into_owned()))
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

#[cfg(test)]
pub mod tests {
    use super::*;

    use crate::stream::tests::Folder;

    fn options() -> ConcatOptions {
        ConcatOptions { audio_kbps: 192, ..Default::default() }
    }

    fn names_in(folder: &Folder) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&folder.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// A film of one color, and a tone if there is one.
    pub fn film(tool: &Path, folder: &Folder, name: &str, picture: &str, tone: Option<u32>, seconds: f64, how: &[&str]) -> PathBuf {
        let path = folder.0.join(name);
        let mut command = ffmpeg::quiet(tool);
        command.args(["-y", "-f", "lavfi", "-i", &format!("color=c={picture}:d={seconds}")]);
        if let Some(tone) = tone {
            command.args(["-f", "lavfi", "-i", &format!("sine=f={tone}:r=44100:d={seconds}"), "-c:a", "aac"]);
        }
        command.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]).args(how).arg(&path);
        assert!(command.status().unwrap().success(), "{name}");
        path
    }

    fn output_of(tool: &Path, how: &[&str], path: &Path, more: &[&str]) -> Vec<u8> {
        let mut command = ffmpeg::quiet(tool);
        command.args(["-loglevel", "error"]).args(how).arg("-i").arg(path).args(more).arg("pipe:1").stdout(Stdio::piped());
        command.output().unwrap().stdout
    }

    /// The colors at some places of the picture that is shown at this time.
    fn colors_at(tool: &Path, path: &Path, time: f64, width: usize, places: &[(usize, usize)]) -> Vec<[u8; 3]> {
        let pixels = output_of(tool, &["-ss", &time.to_string()], path, &["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24"]);
        places.iter().map(|(x, y)| (y * width + x) * 3).map(|at| [pixels[at], pixels[at + 1], pixels[at + 2]]).collect()
    }

    fn is_near(color: [u8; 3], wanted: [u8; 3]) -> bool {
        color.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 24)
    }

    /// How loud it is in each of these parts of the film.
    fn loudness(tool: &Path, path: &Path, parts: &[(f64, f64)]) -> Vec<bool> {
        let data = output_of(tool, &[], path, &["-vn", "-f", "s16le", "-ac", "1", "-ar", "8000"]);
        let samples: Vec<i16> = data.as_chunks::<2>().0.iter().map(|two| i16::from_le_bytes(*two)).collect();
        let is_loud = |from: f64, to: f64| samples[(from * 8000.0) as usize..(to * 8000.0) as usize].iter().map(|s| s.unsigned_abs()).max().unwrap() > 1000;
        parts.iter().map(|(from, to)| is_loud(*from, *to)).collect()
    }

    fn look(tool: &Path, path: &Path) -> ConcatClip {
        let mut found = None;
        probe_clips(&[path.to_path_buf()], Some(tool), &Control::default(), |_, clip| found = Some(clip));
        found.unwrap()
    }

    fn join(tool: &Path, sources: &[PathBuf], options: &ConcatOptions) -> Result<EncodeOutput> {
        concat(tool, sources, options, &Control::default(), &mut |_| {})
    }

    #[test]
    fn the_first_film_says_how_large_all_become() {
        for (size, most, expected) in [
            ((1920, 1080), None, (1920, 1080)),
            ((1920, 1080), Some(720), (1280, 720)),
            ((1080, 1920), Some(720), (720, 1280)),
            // Nothing gets larger.
            ((640, 360), Some(1080), (640, 360)),
            ((641, 361), None, (640, 360)),
            ((3840, 1600), Some(1080), (2592, 1080)),
            ((1, 1), None, (2, 2)),
        ] {
            assert_eq!(common_size(size, most), expected, "{size:?} {most:?}");
        }
        let clips = [ConcatClip::sample("a", (3840, 2160), 1.0, true), ConcatClip::sample("b", (640, 480), 1.0, true)];
        let size = |options: ConcatOptions| ConcatPlan::new(&options, &clips).unwrap().size;
        assert_eq!(size(options()), (3840, 2160));
        assert_eq!(size(ConcatOptions { is_small: true, ..options() }), (1920, 1080));
        assert_eq!(size(ConcatOptions { is_small: true, max_height: MaxHeight::P480, ..options() }), (852, 480));
        assert_eq!(ConcatPlan::new(&options(), &clips).unwrap().total, Some(2.0));
    }

    #[test]
    fn the_fastest_film_says_how_many_pictures_there_are() {
        let of = |rates: &[Option<f64>]| {
            let clips: Vec<_> = rates.iter().map(|rate| {
                let mut clip = ConcatClip::sample("a", (640, 480), 1.0, true);
                clip.video.as_mut().unwrap().rate = *rate;
                clip
            }).collect();
            common_rate(&clips).1
        };
        for (rates, expected) in [
            (&[Some(24.0), Some(30_000.0 / 1001.0)][..], "30000/1001"),
            (&[Some(23.976)], "24000/1001"),
            (&[Some(24.0)], "24"),
            (&[Some(25.0), None], "25"),
            (&[Some(29.98)], "30"),
            (&[Some(28.7)], "30000/1001"),
            (&[Some(60.0), Some(25.0)], "60"),
            (&[Some(120_000.0 / 1001.0)], "60000/1001"),
            (&[Some(240.0)], "60"),
            (&[Some(10.0)], "30"),
            (&[None, Some(f64::NAN)], "30"),
        ] {
            assert_eq!(of(rates), expected, "{rates:?}");
        }
    }

    #[test]
    fn ffmpeg_is_told_how_to_join_them() {
        let mut clips = [ConcatClip::sample("a", (1920, 1080), 2.0, true), ConcatClip::sample("b", (720, 1280), 1.5, false)];
        let chosen = options();
        let told = |options: &ConcatOptions, clips: &[ConcatClip]| {
            let plan = ConcatPlan::new(options, clips).unwrap();
            format!("{} {}", plan.filter(), plan.words(false).join(" "))
        };
        const FIT: &str = "scale=iw*sar:ih,setsar=1,scale=1920:1080:force_original_aspect_ratio=decrease:force_divisible_by=2:out_range=tv,format=yuv420p,pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black,setsar=1,fps=30:start_time=0,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709";
        const LIKE_ALL: &str = "aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo";
        let filter = format!(
            "[0:V:0]{FIT}[v0];[0:a:0]aresample=48000:async=1:first_pts=0,{LIKE_ALL}[a0];[1:V:0]{FIT}[v1];anullsrc=r=48000:cl=stereo,atrim=duration=0.05,{LIKE_ALL}[a1];[v0][a0][v1][a1]concat=n=2:v=1:a=1[v]"
        );
        let end = "-map_chapters -1 -metadata title= -movflags +faststart -f mp4";
        let made = "-map [v] -c:v libx264 -preset fast -crf 20 -pix_fmt yuv420p -map [a] -c:a aac -b:a 192k";
        assert_eq!(told(&chosen, &clips), format!("{filter}[joined];[joined]apad[a] {made} -shortest {end}"));
        // Nothing is cut off if the last one can be heard.
        clips.reverse();
        let words = told(&chosen, &clips);
        assert!(words.contains("concat=n=2:v=1:a=1[v][a] ") && !words.contains("apad") && !words.contains("-shortest"), "{words}");
        clips.reverse();
        assert_eq!(ConcatPlan::new(&chosen, &clips).unwrap().words(true).join(" "), format!("-map 0:V:0 -map 0:a:0 -c copy {end}"));

        // Nobody is to be heard.
        clips[0].sound = None;
        let words = told(&chosen, &clips);
        assert!(words.contains("[v0][v1]concat=n=2:v=1:a=0[v] ") && !words.contains("[a") && !words.contains("anullsrc") && !words.contains("aac") && !words.contains("-shortest"), "{words}");

        // Colors that mean something else are changed, and pictures that nobody needs are left out at first.
        let video = clips[1].video.as_mut().unwrap();
        (video.colors, video.rate) = (Some("BT.2020 PQ (HDR)".into()), Some(120.0));
        let small = ConcatOptions { is_small: true, quality: Quality::Small, ..options() };
        let words = told(&small, &clips);
        assert!(words.contains("[1:V:0]fps=60:start_time=0,scale=") && words.contains("zscale=tin=smpte2084") && words.contains("-crf 26"), "{words}");
        clips[1].video.as_mut().unwrap().colors = Some("BT.601".into());
        assert!(ConcatPlan::new(&small, &clips).unwrap().filter().contains("in_color_matrix=bt601"));
    }

    #[test]
    fn what_cannot_be_joined_is_refused() {
        let clip = ConcatClip::sample("a.mp4", (640, 480), 1.0, true);
        let of = |clips: &[ConcatClip]| ConcatPlan::new(&options(), clips).map(|_| ()).unwrap_err();
        assert!(of(&[]).contains("두 개 이상") && of(std::slice::from_ref(&clip)).contains("두 개 이상"));
        assert!(of(&[clip.clone(), ConcatClip { name: "노래.mp4".into(), video: None, ..clip.clone() }]).contains("노래.mp4"));
        assert!(of(&vec![clip.clone(); MOST_CLIPS + 1]).contains("50"));
        assert!(ConcatPlan::new(&options(), &vec![clip; MOST_CLIPS]).is_ok());
        assert!(join(Path::new("x"), &[r"Q:\없음.mp4".into(), r"Q:\b.mp4".into()], &options()).is_err());
        assert_eq!(output_name("여행.1.mov"), "여행.1 이어붙이기.mp4");
    }

    #[test]
    fn only_films_that_are_alike_are_put_behind_each_other() {
        let clip = ConcatClip::sample("a.mp4", (1920, 1080), 5.0, true);
        assert!(can_fast_copy(&[clip.clone(), ConcatClip { name: "b.mp4".into(), duration: Some(9.0), bytes: 5, ..clip.clone() }]));
        assert!(!can_fast_copy(std::slice::from_ref(&clip)));
        let silent = ConcatClip::sample("a.mp4", (1920, 1080), 5.0, false);
        assert!(can_fast_copy(&[silent.clone(), silent.clone()]));
        assert_eq!(why_not_fast(&[clip.clone(), silent]).unwrap().0, "소리의 형식이 서로 다릅니다");
        assert_eq!(why_not_fast(&[clip.clone(), ConcatClip::sample("a.mp4", (1280, 720), 5.0, true)]).unwrap().0, "해상도나 방향이 서로 다릅니다");
        let differs = |change: &dyn Fn(&mut ConcatClip), in_all: bool| {
            let mut other = clip.clone();
            change(&mut other);
            let first = if in_all { other.clone() } else { clip.clone() };
            why_not_fast(&[first, other]).map(|text| text.0.to_string()).unwrap_or_default()
        };
        fn video(clip: &mut ConcatClip) -> &mut Track {
            clip.video.as_mut().unwrap()
        }
        fn sound(clip: &mut ConcatClip) -> &mut Track {
            clip.sound.as_mut().unwrap()
        }
        fn lane(clip: &mut ConcatClip) -> &mut Lane {
            &mut clip.lanes.as_mut().unwrap().0[0]
        }
        // Even if all of them are the same.
        assert!(differs(&|c| video(c).codec = "VP9".into(), true).contains("H.264"));
        assert!(differs(&|c| video(c).bits = Some(10), true).contains("H.264"));
        assert!(differs(&|c| video(c).chroma = "4:4:4", true).contains("H.264"));
        assert!(differs(&|c| video(c).colors = Some("BT.2020 HLG (HDR)".into()), true).contains("H.264"));
        assert!(differs(&|c| sound(c).codec = "Opus".into(), true).contains("H.264"));
        assert!(differs(&|c| c.lanes = None, true).contains("H.264"));
        assert!(differs(&|c| lane(c).is_plain = false, true).contains("설정"));
        assert_eq!((differs(&|c| video(c).codec = "HEVC".into(), true), differs(&|c| video(c).turn = 90, true)), (String::new(), String::new()));
        // Only if they are not.
        assert!(differs(&|c| video(c).turn = 90, false).contains("방향"));
        for change in [&(|c: &mut ConcatClip| sound(c).samples = Some(44_100)) as &dyn Fn(&mut ConcatClip), &|c| sound(c).channels = Some(1), &|c| sound(c).codec = "MP3".into(), &|c| c.sound_at = 1] {
            assert!(differs(change, false).contains("소리"));
        }
        for change in [&(|c: &mut ConcatClip| lane(c).ticks = 90_000) as &dyn Fn(&mut ConcatClip), &|c| lane(c).setup.push(9), &|c| c.lanes.as_mut().unwrap().0.reverse()] {
            assert!(differs(change, false).contains("설정"));
        }
    }

    #[test]
    fn progress_goes_over_all_of_them() {
        let (mut clock, mut seen) = (Clock::new(Some(8.0)), Vec::new());
        clock.feed(b"out_time_us=N/A\nprogress=continue\nout_time_us=20000", &mut |p| seen.push((p.fraction, p.remaining)));
        clock.feed(b"00\nspeed=3.0x\nprogress=continue\nout_time_us=9000000\nprogress=end\n", &mut |p| seen.push((p.fraction, p.remaining)));
        assert_eq!(seen, [(Some(0.0), None), (Some(0.25), Some(2.0)), (Some(0.999), Some(0.0))]);
        assert_eq!(Clock::new(None).now().fraction, None);
    }

    /// Different sizes, rates, containers and tones, and one that cannot be heard.
    #[test]
    fn films_that_have_nothing_in_common_are_joined() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-mixed");
        let sources = [
            film(&tool, &folder, "가.mp4", "red:s=320x240:r=30", Some(440), 1.0, &[]),
            film(&tool, &folder, "b.mkv", "blue:s=180x320:r=25", None, 1.5, &[]),
            film(&tool, &folder, "c.ts", "lime:s=640x360:r=10", Some(880), 1.0, &["-ac", "1", "-ar", "22050"]),
        ];
        let before: Vec<_> = sources.iter().map(|path| std::fs::read(path).unwrap()).collect();
        let mut seen = Vec::new();
        let done = concat(&tool, &sources, &options(), &Control::default(), &mut |p| seen.push(p.fraction.unwrap())).unwrap();
        assert_eq!(done.path, folder.0.join("가 이어붙이기.mp4"));
        assert_eq!((done.was_copied, done.is_short, done.source_bytes), (false, false, before.iter().map(|data| data.len() as u64).sum()));
        assert_eq!(done.bytes, done.path.metadata().unwrap().len());
        assert!(seen.is_sorted() && seen.first() == Some(&0.0) && seen.last() == Some(&1.0), "{seen:?}");

        let clip = look(&tool, &done.path);
        assert_eq!((clip.size(), clip.sound.as_ref().and_then(|s| s.channels), clip.sound.as_ref().and_then(|s| s.samples)), (Some((320, 240)), Some(2), Some(48_000)));
        assert!((clip.duration.unwrap() - 3.5).abs() < 0.2, "{:?}", clip.duration);
        assert_eq!(clip.video.unwrap().rate.map(f64::round), Some(30.0));
        // The second one stands upright between two black bars, and the third one lies between two others.
        let colors = |time| colors_at(&tool, &done.path, time, 320, &[(160, 120), (10, 120), (160, 8)]);
        let (red, blue, lime, black) = ([255, 0, 0], [0, 0, 255], [0, 255, 0], [0, 0, 0]);
        for (time, expected) in [(0.5, [red, red, red]), (1.8, [blue, black, blue]), (3.0, [lime, lime, black])] {
            let seen = colors(time);
            assert!(seen.iter().zip(expected).all(|(color, wanted)| is_near(*color, wanted)), "{time}: {seen:?}");
        }
        assert_eq!(loudness(&tool, &done.path, &[(0.2, 0.8), (1.2, 2.3), (2.7, 3.3)]), [true, false, true]);

        // Nothing of that has changed the originals, and the next one gets another name.
        assert!(sources.iter().zip(before).all(|(path, data)| std::fs::read(path).unwrap() == data));
        let again = join(&tool, &sources[..2], &options()).unwrap();
        assert!(again.path != done.path && !names_in(&folder).iter().any(|name| name.starts_with("~dz-")));
        // The other way around, the upright one says how large they are.
        let other = join(&tool, &[sources[1].clone(), sources[0].clone()], &ConcatOptions { output_dir: Some(folder.0.join("없음")), ..options() });
        assert!(other.is_err());
        let place = folder.0.join("속");
        std::fs::create_dir(&place).unwrap();
        let other = join(&tool, &[sources[1].clone(), sources[0].clone()], &ConcatOptions { output_dir: Some(place.clone()), ..options() }).unwrap();
        assert_eq!((other.path, look(&tool, &place.join("b 이어붙이기.mp4")).size()), (place.join("b 이어붙이기.mp4"), Some((180, 320))));
    }

    #[test]
    fn films_without_sound_stay_silent_and_lie_as_they_are_meant() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-silent");
        let plain = film(&tool, &folder, "a.mp4", "red:s=320x180:r=30", None, 1.0, &[]);
        // It lies on its side, and has to be turned to be seen.
        let turned = folder.0.join("turned.mp4");
        assert!(ffmpeg::quiet(&tool).args(["-display_rotation", "90", "-i"]).arg(&plain).args(["-c", "copy"]).arg(&turned).status().unwrap().success());
        // Every pixel is twice as wide as it is high.
        let wide = film(&tool, &folder, "wide.mp4", "blue:s=160x180:r=30", None, 1.0, &["-vf", "setsar=2/1"]);
        assert_eq!([&plain, &turned, &wide].map(|path| look(&tool, path).size()), [Some((320, 180)), Some((180, 320)), Some((320, 180))]);
        let done = join(&tool, &[turned.clone(), wide.clone()], &options()).unwrap();
        let clip = look(&tool, &done.path);
        assert_eq!((clip.size(), clip.sound), (Some((180, 320)), None));
        let done = join(&tool, &[plain, wide], &options()).unwrap();
        // It fills all of it.
        assert!(colors_at(&tool, &done.path, 1.5, 320, &[(4, 4), (315, 175)]).iter().all(|color| is_near(*color, [0, 0, 255])));
    }

    /// What the header says about them is wrong or missing. Only the pictures themselves tell how long it has to be silent.
    #[test]
    fn silence_is_as_long_as_the_pictures() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-silence");
        let sound = film(&tool, &folder, "sound.mp4", "red:s=320x240:r=30", Some(440), 2.0, &[]);
        let late = film(&tool, &folder, "late.mp4", "blue:s=320x240:r=30", None, 2.0, &["-output_ts_offset", "5"]);
        let endless = film(&tool, &folder, "endless.mkv", "blue:s=320x240:r=30", None, 2.0, &["-live", "1"]);
        // Longer than what ffmpeg holds back of one track while it waits for another.
        let long = film(&tool, &folder, "long.mp4", "blue:s=320x240:r=30", None, 25.0, &[]);
        assert_eq!((look(&tool, &late).duration, look(&tool, &endless).duration), (Some(2.0), None));
        for (sources, seconds, parts, expected) in [
            ([&sound, &late], 4.0, [(0.2, 1.8), (2.2, 3.8)], [true, false]),
            ([&late, &sound], 4.0, [(0.2, 1.8), (2.2, 3.8)], [false, true]),
            ([&sound, &endless], 4.0, [(0.2, 1.8), (2.2, 3.8)], [true, false]),
            ([&endless, &sound], 4.0, [(0.2, 1.8), (2.2, 3.8)], [false, true]),
            ([&sound, &long], 27.0, [(0.2, 1.8), (2.2, 26.8)], [true, false]),
            ([&long, &sound], 27.0, [(0.2, 24.8), (25.2, 26.8)], [false, true]),
        ] {
            let done = join(&tool, &sources.map(PathBuf::clone), &options()).unwrap();
            let made = look(&tool, &done.path).lanes.unwrap();
            let (pictures, heard) = (made.pictures().unwrap().seconds, made.sound(0).unwrap().seconds);
            // One picture, and what AAC adds at both ends.
            assert!((pictures - seconds).abs() < 0.04 && (heard - seconds).abs() < 0.08 && !done.is_short, "{sources:?}: {pictures} {heard}");
            assert_eq!(loudness(&tool, &done.path, &parts), expected, "{sources:?}");
        }

        // Sound that goes on after the last picture is still there.
        let lasting = folder.0.join("lasting.mp4");
        let made = ffmpeg::quiet(&tool).args(["-f", "lavfi", "-i", "color=c=red:s=320x240:r=30:d=1", "-f", "lavfi", "-i", "sine=f=440:r=48000:d=2", "-pix_fmt", "yuv420p"]).arg(&lasting).status();
        assert!(made.unwrap().success());
        let done = join(&tool, &[late, lasting], &options()).unwrap();
        let heard = look(&tool, &done.path).lanes.unwrap().sound(0).unwrap().seconds;
        assert!((heard - 4.0).abs() < 0.08, "{heard}");
    }

    #[test]
    fn as_many_films_as_are_allowed_can_be_joined() {
        let folder = Folder::new("concat-many");
        let mut clip = ConcatClip::sample("a", (3840, 2160), 1.0, false);
        clip.video.as_mut().unwrap().colors = Some("BT.2020 PQ (HDR)".into());
        let mut clips = vec![clip; MOST_CLIPS];
        clips[0] = ConcatClip::sample("a", (3840, 2160), 1.0, true);
        let chosen = options();
        let plan = ConcatPlan::new(&chosen, &clips).unwrap();
        assert!(plan.filter().len() > LONGEST_COMMAND);
        let source = Arc::new(Held::of(File::open(folder.write("a.mp4", "x")).unwrap(), &Arc::default()).unwrap());
        let server = Server::start_many((0..MOST_CLIPS).map(|_| (source.clone() as Arc<dyn Source>, "a.mp4".to_string())).collect()).unwrap();
        let addresses = server.addresses();
        let (control, is_paused) = (Control::default(), AtomicBool::new(false));
        let work = Work { tool: Path::new("ffmpeg.exe"), originals: &[], server, plan: &plan, partial: Partial::new(&folder.0).unwrap(), control: &control, is_paused: &is_paused };
        let (command, script) = work.command(false, &addresses).unwrap();
        assert!(length_of(&command) < 20_000, "{}", length_of(&command));
        let path = script.as_ref().unwrap().path.clone();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), plan.filter());
        drop(script);
        assert!(!path.exists());
        drop(work);

        let Some(tool) = ffmpeg::find(None) else { return };
        let one = film(&tool, &folder, "one.mp4", "red:s=160x120:r=30", Some(440), 0.2, &[]);
        let other = film(&tool, &folder, "other.mp4", "blue:s=120x160:r=30", None, 0.2, &[]);
        let sources: Vec<PathBuf> = (0..MOST_CLIPS).map(|at| if at % 2 == 0 { one.clone() } else { other.clone() }).collect();
        let done = join(&tool, &sources, &options()).unwrap();
        let made = look(&tool, &done.path).lanes.unwrap();
        let (pictures, heard) = (made.pictures().unwrap().seconds, made.sound(0).unwrap().seconds);
        assert!((pictures - 10.0).abs() < 1.0 && (pictures - heard).abs() < 0.1, "{pictures} {heard}");
    }

    #[test]
    fn hdr_films_are_joined_with_usual_ones() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-hdr");
        let usual = film(&tool, &folder, "a.mp4", "gray:s=320x180:r=30", Some(440), 1.0, &[]);
        let how = "-vf format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc -pix_fmt yuv420p10le -c:v libx265 -tag:v hvc1 -x265-params log-level=error -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc";
        let bright = film(&tool, &folder, "b.mp4", "gray:s=320x180:r=30", None, 1.0, &how.split(' ').collect::<Vec<_>>());
        assert!(look(&tool, &bright).is_hdr());
        let done = join(&tool, &[usual, bright], &options()).unwrap();
        let clip = look(&tool, &done.path);
        assert_eq!((clip.is_hdr(), clip.video.as_ref().unwrap().bits, clip.colors()), (false, Some(8), "BT.709"));
        assert!((clip.duration.unwrap() - 2.0).abs() < 0.2);
    }

    #[test]
    fn films_that_are_alike_are_copied() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-copy");
        let sources = [
            film(&tool, &folder, "a.mp4", "red:s=320x240:r=30", Some(440), 1.0, &[]),
            film(&tool, &folder, "b.mp4", "blue:s=320x240:r=30", Some(880), 2.0, &[]),
        ];
        let clips = sources.each_ref().map(|path| look(&tool, path));
        assert_eq!(why_not_fast(&clips), None, "{clips:?}");
        // Nobody gets it without asking for it.
        assert!(!join(&tool, &sources, &options()).unwrap().was_copied);
        let fast = ConcatOptions { fast_copy: true, ..options() };
        let done = join(&tool, &sources, &fast).unwrap();
        assert!(done.was_copied && !done.is_short);
        let clip = look(&tool, &done.path);
        assert!((clip.duration.unwrap() - 3.0).abs() < 0.2, "{:?}", clip.duration);
        assert_eq!(clip.lanes.as_ref().unwrap().pictures().unwrap().setup, clips[0].lanes.as_ref().unwrap().pictures().unwrap().setup);
        for (time, wanted) in [(0.5, [255, 0, 0]), (2.0, [0, 0, 255])] {
            assert!(is_near(colors_at(&tool, &done.path, time, 320, &[(160, 120)])[0], wanted), "{time}");
        }
        assert_eq!(loudness(&tool, &done.path, &[(0.2, 0.8), (1.3, 2.7)]), [true, true]);

        // Those that lie on their side still do after that.
        let turned = [0, 1].map(|at| {
            let path = folder.0.join(format!("turned{at}.mp4"));
            assert!(ffmpeg::quiet(&tool).args(["-display_rotation", "90", "-i"]).arg(&sources[at]).args(["-c", "copy"]).arg(&path).status().unwrap().success());
            path
        });
        let done = join(&tool, &turned, &fast).unwrap();
        assert_eq!((done.was_copied, look(&tool, &done.path).size()), (true, Some((240, 320))));

        // Whatever is different is made anew, although somebody has asked for the fast way.
        let other = film(&tool, &folder, "c.mp4", "lime:s=320x240:r=30", Some(440), 1.0, &["-preset", "slow", "-profile:v", "high"]);
        assert_eq!(why_not_fast(&[clips[0].clone(), look(&tool, &other)]).unwrap().0, "인코딩 설정이 서로 다릅니다");
        assert!(!join(&tool, &[sources[0].clone(), other], &fast).unwrap().was_copied);
        assert!(!names_in(&folder).iter().any(|name| name.starts_with("~dz-")));
    }

    #[test]
    fn the_list_of_films_goes_away() {
        let list = Script::list(&["http://127.0.0.1:5/a/film.mp4".into(), "http://127.0.0.1:5/b/film.mp4".into()]).unwrap();
        let path = list.path.clone();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ffconcat version 1.0\nfile 'http://127.0.0.1:5/a/film.mp4'\nfile 'http://127.0.0.1:5/b/film.mp4'\n");
        drop(list);
        assert!(!path.exists() && !path.parent().unwrap().exists());
    }

    #[test]
    fn nothing_is_left_of_what_was_stopped_or_has_failed() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-stop");
        let long = film(&tool, &folder, "a.mp4", "red:s=1280x720:r=30", Some(440), 120.0, &[]);
        let sources = [long.clone(), long.clone()];
        let (control, mut stopped_at) = (Control::default(), None);
        let result = concat(&tool, &sources, &options(), &control, &mut |progress| {
            if progress.done > 0.0 && stopped_at.is_none() {
                assert!(names_in(&folder).iter().any(|name| name.starts_with("~dz-")));
                stopped_at = Some(Instant::now());
                control.cancel();
            }
        });
        assert_eq!(result, Err(Error::Cancelled));
        assert!(stopped_at.unwrap().elapsed() < Duration::from_secs(3) && names_in(&folder) == ["a.mp4"], "{:?}", names_in(&folder));
        // It does not even begin after that.
        assert_eq!(concat(&tool, &sources, &options(), &control, &mut |_| panic!()), Err(Error::Cancelled));

        // One that is no film, and one that says it is.
        let text = folder.write("b.mp4", "이것은 동영상이 아닙니다");
        let said = join(&tool, &[long.clone(), text], &options()).unwrap_err().to_string();
        assert!(said.contains("b.mp4"), "{said}");
        let said = join(Path::new(r"Q:\ffmpeg.exe"), &sources, &options()).unwrap_err().to_string();
        assert!(said.contains("실행하지"), "{said}");
        assert_eq!(names_in(&folder), ["a.mp4", "b.mp4"]);
    }

    #[test]
    fn a_pause_holds_it_up() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let folder = Folder::new("concat-pause");
        let source = film(&tool, &folder, "a.mp4", "red:s=320x240:r=30", Some(440), 3.0, &[]);
        let control = Control::default();
        control.set_paused(true);
        std::thread::scope(|scope| {
            let work = scope.spawn(|| concat(&tool, &[source.clone(), source.clone()], &options(), &control, &mut |_| {}));
            std::thread::sleep(Duration::from_millis(1500));
            assert!(!work.is_finished());
            control.set_paused(false);
            assert!(work.join().unwrap().is_ok());
        });
    }
}
