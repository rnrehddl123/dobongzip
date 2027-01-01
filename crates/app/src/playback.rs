//! One film on its way through everything that can play it. Windows tries it first. What it does not know, or plays without its
//! sound, is turned into something else by ffmpeg, if that is on this computer. If it is not, somebody has to be asked. What
//! all of this looks like is not decided here.

use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use dz_engine::lang::{tr, Text};
use dz_engine::{names, ArchiveInfo, Result};

use crate::containers::{self, Pictures, Straight, Tracks};
use crate::ffmpeg::{self, About, Bridge, Input, Inquiry};
use crate::filminfo::{self, Chapter, Kind, Movie, Track};
use crate::gfx::{Canvas, Pixels, Rect};
use crate::loopback::Server;
use crate::media::{self, Event, Film};
use crate::shell;
use crate::stream::{MediaStream, Source};
use crate::task::Task;
use crate::window::Waker;

/// Where a film lies.
#[derive(Clone)]
pub enum Origin {
    File(PathBuf),
    Item { info: Arc<ArchiveInfo>, index: u32, password: Option<String> },
}

impl Origin {
    pub fn name(&self) -> String {
        match self {
            Origin::File(path) => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            Origin::Item { info, index, .. } => {
                let item = info.items.iter().find(|i| i.index == *index);
                item.and_then(|i| i.path.rsplit('/').next()).unwrap_or_default().to_string()
            }
        }
    }

    fn open(self, limit: u64) -> Result<MediaStream> {
        match self {
            Origin::File(path) => MediaStream::of_file(&path),
            Origin::Item { info, index, password } => Ok(MediaStream::of_item(&info, index, password, limit)),
        }
    }
}

/// Looks for ffmpeg, which takes a moment.
pub type Finder = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// ffmpeg, and what it says about this film.
#[derive(Clone)]
pub struct Helper {
    pub tool: PathBuf,
    pub input: Input,
    pub about: About,
}

enum Answer {
    Yes(Box<Helper>),
    /// ffmpeg is not on this computer.
    Absent,
    /// It does not know either what this is.
    No,
    /// Nothing was heard of it.
    Silent,
}

/// What ffmpeg is needed for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Need {
    /// Windows does not play it at all.
    Everything,
    /// Without it, nothing can be heard.
    Sound,
    /// Windows plays it, but not as fast as somebody wants to hear it.
    Speed,
    /// Nothing, but somebody wants it.
    Wish,
    /// Somebody wants to hear another track, and Windows does not know how that one is packed.
    Track,
}

pub enum Status<'a> {
    /// There is nothing to be seen yet.
    Opening,
    Running,
    /// Somebody has to decide what to do without ffmpeg.
    NeedsTool(Need),
    Failed(&'a str),
}

/// What whoever watches it should hear about.
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    /// From now on, ffmpeg helps.
    Helped,
    Says(String),
    Ended,
}

enum Stage {
    Opening(Task<Result<MediaStream>>),
    /// Nobody knows how large it is. Windows has to know that, so everything has to be there first.
    Measuring,
    Direct,
    /// Waits for the answer of ffmpeg.
    Asking,
    Bridged,
    NeedsTool,
    Failed(String),
}

/// What ffmpeg is told to do. If the first one does not help, the next one may.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// Pictures stay as they are, if that is possible.
    Copy,
    Encode,
    WithoutSound,
}

/// One attempt at playing it.
struct Reel {
    /// Goes before the other one, because it reads from it.
    film: Option<Film>,
    /// Plays the original sound clock `[0, duration]` when the video track starts later than the sound (`begins > 0`).
    /// `film` is then muted and plays video shifted by `begins`, starting once `sound.time()` reaches `begins`.
    sound: Option<Film>,
    sound_loaded: bool,
    sound_ended: bool,
    film_ended: bool,
    bridge: Option<Bridge>,
    /// Where in the whole film somebody wants to be, and where the pictures begin.
    from: f64,
    begins: f64,
    video_end: f64,
    opened: Instant,
    /// Since when it is known what there is in it.
    loaded: Option<Instant>,
    is_shown: bool,
    /// It cannot go on.
    is_dead: bool,
    /// Since when it is on its way to another place.
    sought: Option<Instant>,
}

impl Reel {
    fn new(film: Option<Film>, bridge: Option<Bridge>, from: f64) -> Reel {
        let is_dead = film.is_none() && bridge.is_none();
        Reel {
            film,
            sound: None,
            sound_loaded: false,
            sound_ended: false,
            film_ended: false,
            bridge,
            from,
            begins: 0.0,
            video_end: f64::INFINITY,
            opened: Instant::now(),
            loaded: None,
            is_shown: false,
            is_dead,
            sought: None,
        }
    }

    fn listen(&mut self) -> Vec<Event> {
        let mut events = self.film.as_ref().map(Film::events).unwrap_or_default();
        for event in &events {
            match event {
                Event::Loaded => self.loaded = Some(Instant::now()),
                Event::Shown => self.is_shown = true,
                Event::Ended => self.film_ended = true,
                _ => {}
            }
        }
        if let Some(sound) = &self.sound {
            for event in sound.events() {
                match event {
                    Event::Loaded => self.sound_loaded = true,
                    Event::Ended => self.sound_ended = true,
                    Event::Failed(_) | Event::Lost => events.push(event),
                    _ => {}
                }
            }
            // When audio and video have separate clocks, playback ends only once both have finished.
            // Use the video player's own clock (not `sound.time()`, which jumps to container duration on audio EOF)
            // so video outlasting audio plays through its last frame, while audio outlasting video does not wait extra.
            events.retain(|e| *e != Event::Ended);
            let video_done = self.film_ended
                || self.film.as_ref().is_none_or(|film| self.video_end.is_finite() && self.begins + film.time() >= self.video_end - 0.005);
            if self.sound_ended && video_done {
                events.push(Event::Ended);
            }
        }
        let seeking = self.film.as_ref().is_some_and(Film::is_seeking) || self.sound.as_ref().is_some_and(Film::is_seeking);
        if !seeking {
            self.sought = None;
        }
        events
    }

    fn time(&self) -> f64 {
        if let Some(sound) = &self.sound {
            let st = sound.time();
            // If video outlasts the audio track (e.g. 4s audio + 0.5..4.5s video), follow video past audio end.
            if self.sound_ended || sound.duration().is_some_and(|d| self.begins + self.film.as_ref().map_or(0.0, Film::time) > d + 0.05) {
                return self.film.as_ref().map_or(st, |film| (self.begins + film.time()).max(0.0));
            }
            // While paused inside the active video range, follow the video clock so AAC packet boundaries (~21ms)
            // never shift a paused seek off by one video frame.
            if sound.is_paused() && st >= self.begins - 0.05 && st < self.video_end - 0.01 {
                if let Some(film) = &self.film {
                    let vt = (self.begins + film.time()).max(0.0);
                    if (vt - st).abs() < 0.25 {
                        return vt;
                    }
                }
            }
            return st.max(0.0);
        }
        self.film.as_ref().map_or(self.from, |film| (self.begins + film.time()).max(0.0))
    }

    fn has_pictures(&self) -> bool {
        self.film.as_ref().is_some_and(Film::has_pictures)
    }

    /// It can be sent to another place, and is not stuck on its way to the last one.
    fn is_free(&self) -> bool {
        !self.is_dead && self.sought.is_none_or(|sought| sought.elapsed() < SOON)
    }

    /// `place` counts from where this one begins. False if it does not go there.
    fn go(&mut self, place: f64) -> bool {
        let is_sent = self.film.as_ref().is_some_and(|film| film.seek(place));
        if is_sent {
            self.film_ended = false;
            self.sought = self.sought.or(Some(Instant::now()));
        }
        is_sent
    }

    /// `time` is on the full file clock. Keeps the separate sound clock aligned with the shifted video clock.
    fn go_direct(&mut self, time: f64) -> bool {
        let video_ok = self.film.as_ref().is_some_and(|film| film.seek((time - self.begins).max(0.0)));
        let sound_ok = self.sound.as_ref().is_none_or(|sound| sound.seek(time.max(0.0)));
        let is_sent = video_ok && sound_ok;
        if is_sent {
            (self.film_ended, self.sound_ended) = (false, false);
            self.sought = self.sought.or(Some(Instant::now()));
        }
        is_sent
    }
}

/// Whoever pulls the mouse along the film, or keeps a key pressed, wants to go to many places in a moment.
const SETTLES: Duration = Duration::from_millis(200);
/// Something that should be there any moment.
const SOON: Duration = Duration::from_millis(1500);
/// When nothing at all has been heard for so long, nothing will come any more.
const FOREVER: Duration = Duration::from_secs(20);
/// Music that has not moved for so long after its speed was changed has come to a halt.
const HALTED: Duration = Duration::from_millis(700);
/// Whatever has been running for so long was not wrong from the beginning.
const STEADY: Duration = Duration::from_secs(5);

const EMPTY: Text = Text("빈 파일입니다.", "The file is empty.");
const UNKNOWN: Text = Text("손상되었거나 재생할 수 없는 형식입니다.", "It is damaged or in a format that cannot be played.");
const SILENT: Text = Text("FFmpeg가 응답하지 않습니다.", "FFmpeg does not respond.");
const BROKEN: Text = Text("변환이 도중에 끊겼습니다. 재생을 누르면 다시 시도합니다", "Conversion was interrupted. Press play to try again");
const LOST: Text = Text("더 재생하지 못했습니다. 재생을 누르면 다시 시도합니다", "Playback stopped. Press play to try again");

/// What ffmpeg is asked about the film.
struct Question {
    answer: Task<Answer>,
    inquiry: Arc<Inquiry>,
    /// What it reads from, as soon as that is there.
    server: Arc<OnceLock<Arc<Server>>>,
    /// How much of the film had come until then, when something has come for the last time.
    progress: (u64, Instant),
}

/// Whoever knows more about a film than its file says.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Teller {
    Nobody,
    Windows,
    Ffmpeg,
}

/// What is known about the film as a file.
#[derive(Default)]
struct Study {
    /// Somebody looks into it. True if all of it was there then.
    reading: Option<(Task<Movie>, bool)>,
    own: Option<(Movie, bool)>,
    /// Together with what others say about it.
    known: Option<(Rc<Movie>, Teller)>,
}

/// Looks into the file as far as `reach`.
fn look_into(origin: &Origin, source: &dyn Source, reach: u64) -> Movie {
    let ticks = match origin {
        Origin::File(path) => path.metadata().ok().map(|about| about.last_write_time()),
        Origin::Item { info, index, .. } => info.items.iter().find(|item| item.index == *index).and_then(|item| item.modified),
    };
    Movie { modified: ticks.map(shell::format_time).unwrap_or_default(), ..Movie::read(source, reach).unwrap_or_default() }
}

pub struct Playback {
    // These read from the stream, and go first.
    /// What can be seen.
    now: Option<Reel>,
    /// What takes its place as soon as there is something to be seen.
    next: Option<Reel>,
    origin: Origin,
    waker: Waker,
    find: Finder,
    stage: Stage,
    stream: Option<Arc<MediaStream>>,
    /// The same as Windows gets it.
    straight: Option<Arc<Straight>>,
    tracks: Option<Task<Option<Tracks>>>,
    /// What there is in the file, as it says itself. That may not tell anything.
    declared: Option<Option<Tracks>>,
    /// Whether Windows plays all of that.
    is_judged: bool,
    asking: Option<Question>,
    answer: Option<Answer>,
    study: Study,
    need: Need,
    way: Way,
    /// It has worked in this way.
    has_worked: bool,
    /// Where it was before it was sent to another place.
    back: Option<f64>,
    /// Where to begin, as long as there is no film that knows.
    from: f64,
    /// How long it is, if that has only turned out while it was running.
    length: Option<f64>,
    /// Where somebody wants to go, and since when.
    wanted: Option<(f64, Instant)>,
    /// The exact place that somebody has gone to. The clock of the player may be a little beside it.
    aimed: Option<f64>,
    is_paused: bool,
    is_held: bool,
    is_over: bool,
    volume: f32,
    is_muted: bool,
    speed: f64,
    speed_before: f64,
    /// Since when it has another speed, and where it was then. See [`Playback::watch_speed`].
    hurried: Option<(Instant, f64)>,
    failures: u32,
    /// The tracks with sound as Windows counts them, and whether it can play each of them.
    by_windows: Vec<(Track, bool)>,
    /// The one that somebody wants to hear, and the one that was heard before that.
    chosen: Option<usize>,
    unchosen: Option<usize>,
}

impl Playback {
    /// A film that has to be unpacked stays in memory if it is not larger than `limit`.
    pub fn open(origin: Origin, limit: u64, find: Finder, waker: Waker) -> Playback {
        let own = origin.clone();
        Playback {
            now: None,
            next: None,
            stage: Stage::Opening(Task::start(waker, move || own.open(limit))),
            origin,
            waker,
            find,
            stream: None,
            straight: None,
            tracks: None,
            declared: None,
            is_judged: false,
            asking: None,
            answer: None,
            study: Study::default(),
            need: Need::Everything,
            way: Way::Copy,
            has_worked: false,
            back: None,
            from: 0.0,
            length: None,
            wanted: None,
            aimed: None,
            is_paused: false,
            is_held: false,
            is_over: false,
            volume: 1.0,
            is_muted: false,
            speed: 1.0,
            speed_before: 1.0,
            hurried: None,
            failures: 0,
            by_windows: Vec::new(),
            chosen: None,
            unchosen: None,
        }
    }

    // ---- what is to be known about it ----

    pub fn status(&self) -> Status<'_> {
        match &self.stage {
            Stage::Failed(reason) => Status::Failed(reason),
            Stage::NeedsTool => Status::NeedsTool(self.need),
            _ if self.now.is_none() => Status::Opening,
            _ => Status::Running,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.is_paused || self.is_over
    }

    pub fn is_over(&self) -> bool {
        self.is_over
    }

    /// Whether it really goes on at the moment.
    pub fn is_running(&self) -> bool {
        self.should_run() && self.now.as_ref().is_some_and(|now| !now.is_dead)
    }

    /// Something has to come before it can go on.
    pub fn is_waiting(&self) -> bool {
        match self.stage {
            Stage::Failed(_) | Stage::NeedsTool => false,
            _ if self.is_over => false,
            _ if self.next.is_some() || self.wanted.is_some() => true,
            _ => self.now.as_ref().is_none_or(|now| {
                if now.is_dead {
                    return false;
                }
                if let Some(sound) = &now.sound {
                    let sound_waits = sound.is_seeking() || !self.is_paused && !now.sound_ended && sound.is_waiting();
                    let video_waits = now.film.as_ref().is_some_and(|film| film.is_seeking() || !self.is_paused && !film.is_paused() && film.is_waiting());
                    return sound_waits || video_waits;
                }
                let is_waiting = |film: &Film| film.is_seeking() || !self.is_paused && film.is_waiting();
                now.film.as_ref().is_some_and(is_waiting)
            }),
        }
    }

    /// What comes out of the archive does not fit into the memory, and goes to the disk.
    pub fn is_on_disk(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| stream.is_on_disk())
    }

    /// How much has come out of the archive so far, from 0 to 1. `None` if nothing has to be waited for.
    pub fn unpacked(&self) -> Option<f32> {
        let stream = self.stream.as_ref().filter(|stream| !stream.is_complete())?;
        Some(stream.size().filter(|size| *size > 0).map_or(0.0, |size| (stream.available() as f64 / size as f64).min(1.0) as f32))
    }


    /// Whether nothing has to be unpacked at all.
    pub fn is_direct(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| stream.is_direct())
    }

    /// In seconds. Where it is on its way to, if it is.
    pub fn time(&self) -> f64 {
        let time = self.clock();
        // Whoever goes on from there picture by picture would get further away from them each time.
        self.aimed.filter(|aimed| self.is_paused && (aimed - time).abs() < BESIDE).unwrap_or(time)
    }

    fn clock(&self) -> f64 {
        if let Some((time, _)) = self.wanted {
            return time;
        }
        let duration = self.duration().unwrap_or(f64::MAX);
        match (&self.next, &self.now) {
            (Some(next), _) => next.from,
            (None, Some(_)) if self.is_over && duration < f64::MAX => duration,
            (None, Some(now)) => now.time().min(duration),
            (None, None) => self.from,
        }
    }

    /// `None` as long as nobody knows. What ffmpeg has made so far does not tell.
    pub fn duration(&self) -> Option<f64> {
        // The new films do not know how long they are.
        let direct = self.now.iter().chain(&self.next).filter(|reel| reel.bridge.is_none()).find_map(|reel| reel.film.as_ref()?.duration());
        direct.or_else(|| self.helper()?.about.duration).or(self.length)
    }

    /// Where the last sample ends that can come from ffmpeg. Films may be longer than they say, or shorter.
    fn end(&self) -> Option<f64> {
        let bridge = self.now.as_ref().and_then(|now| now.bridge.as_ref());
        let made = bridge.and_then(Bridge::made_until);
        if bridge.is_some_and(|bridge| bridge.is_whole() || bridge.is_broken()) {
            return made;
        }
        self.duration().map(|duration| made.map_or(duration, |made| made.max(duration)))
    }

    /// Until where it can go on without waiting, from 0 to 1. `None` if that is the end.
    pub fn ready(&self) -> Option<f32> {
        match self.next.as_ref().or(self.now.as_ref()).and_then(|reel| reel.bridge.as_ref()) {
            Some(bridge) => {
                let duration = self.duration().filter(|d| *d > 0.0)?;
                Some((bridge.made_until().unwrap_or(0.0) / duration).clamp(0.0, 1.0) as f32)
            }
            None => self.unpacked(),
        }
    }

    pub fn has_pictures(&self) -> bool {
        self.now.as_ref().is_some_and(Reel::has_pictures)
    }

    /// Its real size, not that of the window.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        self.now.as_ref()?.film.as_ref()?.picture_size()
    }

    pub fn picture(&self) -> Option<Pixels> {
        self.now.as_ref()?.film.as_ref()?.picture().ok()
    }

    /// There as soon as somebody has asked ffmpeg about the film.
    pub fn helper(&self) -> Option<&Helper> {
        match &self.answer {
            Some(Answer::Yes(helper)) => Some(helper),
            _ => None,
        }
    }

    /// What there is to be said about the film, as far as that is known by now. It stays the same until there is something new.
    /// Nobody looks into the file before somebody asks for it.
    pub fn study(&mut self) -> Option<Rc<Movie>> {
        let stream = self.stream.clone()?;
        let is_there = stream.is_complete();
        if let Some((movie, was_there)) = self.study.reading.as_ref().and_then(|(task, was_there)| Some((task.poll()?, *was_there))) {
            self.study = Study { own: Some((movie.unwrap_or_default(), was_there)), ..Default::default() };
        }
        let is_wanted = match &self.study.own {
            // As soon as somebody else has found out what this is, its header has come out of the archive.
            None => is_there || self.now.is_some() || self.declared.is_some(),
            // Some things stand at the end.
            Some((_, was_there)) => is_there && !was_there,
        };
        if is_wanted && self.study.reading.is_none() {
            let (origin, reach) = (self.origin.clone(), if is_there { u64::MAX } else { stream.available() });
            self.study.reading = Some((Task::start(self.waker, move || look_into(&origin, &*stream, reach)), is_there));
        }

        let (own, _) = self.study.own.as_ref()?;
        let film = self.now.as_ref().filter(|now| now.bridge.is_none() && now.loaded.is_some()).and_then(|now| now.film.as_ref());
        let teller = match (self.helper(), film) {
            (Some(_), _) => Teller::Ffmpeg,
            (None, Some(_)) => Teller::Windows,
            (None, None) => Teller::Nobody,
        };
        if self.study.known.as_ref().is_none_or(|(_, last)| *last != teller) {
            let mut movie = own.clone();
            if movie.is_poor() {
                match (self.helper(), film) {
                    (Some(Helper { about, .. }), _) => movie.complete(Movie { duration: about.duration, tracks: filminfo::from_ffmpeg(&about.tracks), ..Default::default() }),
                    (None, Some(film)) => {
                        let mut tracks = film.tracks();
                        // If nothing is said there, Windows takes 30 pictures per second for granted.
                        tracks.iter_mut().filter(|_| movie.format == "Windows Media").for_each(|track| track.rate = None);
                        movie.complete(Movie { duration: film.duration(), tracks, ..Default::default() });
                    }
                    (None, None) => {}
                }
            }
            self.study.known = Some((Rc::new(movie), teller));
        }
        self.study.known.as_ref().map(|(movie, _)| movie.clone())
    }

    /// Where its chapters begin, as the file says it, whoever plays it. There are none until [`Playback::study`] has found them.
    pub fn chapters(&self) -> &[Chapter] {
        self.study.own.as_ref().map_or(&[], |(movie, _)| &movie.chapter_list)
    }

    fn count_sounds(&self) -> usize {
        self.helper().map_or(0, |helper| helper.about.audios.len()).max(self.by_windows.len())
    }

    /// Its tracks with sound, if there is something to choose from. Only then somebody has to look into the file for them.
    pub fn sounds(&mut self) -> Vec<Track> {
        let count = self.count_sounds();
        if count < 2 {
            return Vec::new();
        }
        let sounds = |tracks: &[Track]| tracks.iter().filter(|track| track.kind == Kind::Sound).cloned().collect::<Vec<_>>();
        let own = self.study().map(|movie| sounds(&movie.tracks)).filter(|own| own.len() == count);
        let told = || self.helper().map(|helper| sounds(&filminfo::from_ffmpeg(&helper.about.tracks))).filter(|told| told.len() == count);
        own.or_else(told).unwrap_or_else(|| self.by_windows.iter().map(|(track, _)| track.clone()).collect())
    }

    /// Which of [`Playback::sounds`] can be heard, or is about to be.
    pub fn sound(&self) -> Option<usize> {
        let now = self.now.as_ref().filter(|_| self.chosen.is_none());
        match now.map(|now| (now, now.bridge.is_some())) {
            None => self.chosen,
            Some((now, false)) => now.sound.as_ref().or(now.film.as_ref())?.sound(),
            Some((_, true)) => {
                let about = &self.helper()?.about;
                about.audios.iter().position(|audio| Some(*audio) == about.audio)
            }
        }
    }

    /// How many pictures a second has, as far as that is known by now. `None` if nobody says so.
    pub fn frame_rate(&mut self) -> Option<f64> {
        let rate = |tracks: &[Track]| tracks.iter().filter(|track| track.kind == Kind::Video).find_map(|track| track.rate).filter(|rate| (1.0..=240.0).contains(rate));
        let own = self.study().and_then(|movie| rate(&movie.tracks));
        // Nobody may have looked into the file yet, but somebody plays it.
        let told = || self.helper().and_then(|helper| rate(&filminfo::from_ffmpeg(&helper.about.tracks)));
        own.or_else(told).or_else(|| rate(&self.now.as_ref()?.film.as_ref()?.tracks()))
    }

    /// When each of its pictures is shown, if the file says so. Otherwise, nobody can tell where the next one begins.
    fn pictures(&self) -> Option<&Pictures> {
        self.straight.as_ref()?.pictures().filter(|_| self.has_pictures())
    }

    /// Whether [`Playback::picture_beside`] leads from one picture to the next, and not only a little further.
    pub fn knows_pictures(&self) -> bool {
        self.pictures().is_some()
    }

    /// When the next picture begins, or the one before. `None` if there is none, or if nobody knows.
    pub fn picture_beside(&self, forward: bool) -> Option<f64> {
        self.pictures()?.beside(self.time(), forward)
    }

    /// When the picture has begun that can be seen, as far as that is known.
    pub fn picture_begins(&self) -> Option<f64> {
        Some(self.pictures()?.at(self.time())?.0)
    }

    /// Nothing more is to be found out about it.
    pub fn is_studied(&self) -> bool {
        self.study.own.as_ref().is_some_and(|(_, was_there)| *was_there) || matches!(self.stage, Stage::Failed(_)) && self.stream.is_none()
    }

    /// Whether ffmpeg is at work, or about to be.
    pub fn is_helped(&self) -> bool {
        matches!(self.stage, Stage::Bridged | Stage::Asking)
    }

    /// Why it is.
    pub fn need(&self) -> Need {
        self.need
    }

    // ---- what can be done with it ----

    pub fn pause(&mut self) {
        self.is_paused = true;
        self.run();
    }

    /// From the beginning again, if it is over.
    pub fn play(&mut self) {
        (self.is_paused, self.aimed) = (false, None);
        if self.is_over {
            self.seek(0.0);
        } else if self.now.as_ref().is_some_and(|now| now.is_dead) && self.next.is_none() {
            self.seek(self.time());
        }
        self.run();
    }

    /// Stands still as long as somebody pulls it to another place.
    pub fn hold(&mut self, is_held: bool) {
        if self.is_held != is_held {
            self.is_held = is_held;
            self.run();
        }
    }

    /// The last place to go to. At the very end, there is nothing to be seen.
    fn last_place(&self) -> f64 {
        self.duration().map_or(f64::MAX, |d| (d - if self.is_helped() { 1.0 } else { 0.2 }).max(0.0))
    }

    pub fn seek(&mut self, time: f64) {
        let time = time.max(0.0).min(self.last_place());
        self.set_out(time);
        if self.is_paused && !self.is_held {
            let at_picture = self.pictures().and_then(|pictures| pictures.at(time));
            if self.pictures().is_none() || at_picture.is_some() {
                let frame = at_picture.map_or(1.0 / 30.0, |(_, stays)| stays);
                if let Some(film) = self.now.as_ref().filter(|_| self.wanted.is_none() && self.next.is_none()).and_then(|now| now.film.as_ref()) {
                    film.expect_picture(frame);
                }
            }
        }
    }

    fn set_out(&mut self, time: f64) {
        (self.is_over, self.aimed) = (false, None);
        self.wanted = Some((time, Instant::now()));
        self.go_where_wanted();
    }

    /// Goes exactly there, also to the last moments of it. `frame` is how long a picture stays, in seconds, unless the file says more
    /// about that. False if it stays where it is, because ffmpeg cannot begin so close to the end, or Windows does not go there.
    pub fn seek_exactly(&mut self, time: f64, frame: f64) -> bool {
        let last = match (self.pictures(), self.duration()) {
            // If sound continues past the last picture (beyond AAC end padding), the whole duration stays reachable.
            (Some(pictures), Some(whole)) if self.count_sounds() > 0 && whole > pictures.end() + 0.15 => Some((whole - frame).max(pictures.last())),
            (Some(pictures), _) => Some(pictures.last()),
            (None, Some(whole)) => Some(whole - frame),
            (None, None) => None,
        };
        let time = time.min(last.unwrap_or(f64::MAX)).max(0.0);
        let at_picture = self.pictures().and_then(|pictures| pictures.at(time));
        let frame = at_picture.map_or(frame, |(_, stays)| stays);
        if self.is_paused && !self.is_over && self.aimed == Some(time) && self.now.as_ref().is_some_and(|now| !now.is_dead) {
            // It is there, or on its way. Close to the end, Windows would show another picture if it was sent there once more.
            return true;
        }
        // The times of pictures are rounded, and nobody wants to end up right before one.
        let place = if at_picture.is_some() { time + 0.0001 } else { time };
        if self.is_helped() && place > self.last_place() {
            let Some(now) = self.now.as_mut().filter(|now| self.next.is_none() && now.is_free() && now.film.is_some()) else { return false };
            // If ffmpeg was done before Windows has opened the film, Windows takes the beginning of the last piece for its end. Whoever is sent
            // further than that ends up there, and the clock would say something else than what he was told.
            let end = now.film.as_ref().and_then(Film::duration).unwrap_or(f64::MAX);
            if place - now.begins > end + 0.01 {
                return false;
            }
            let there = now.bridge.as_ref().and_then(|bridge| bridge.seek_place(place, now.time()));
            if !there.is_some_and(|there| now.go(there)) {
                return false;
            }
            (self.is_over, self.wanted, self.back) = (false, None, None);
            self.run();
        } else {
            self.set_out(place);
        }
        self.aimed = self.is_paused.then_some(time);
        if let Some(film) = self
            .now
            .as_ref()
            .filter(|_| (self.pictures().is_none() || at_picture.is_some()) && self.wanted.is_none() && self.next.is_none())
            .and_then(|now| now.film.as_ref())
        {
            film.expect_picture(frame);
        }
        true
    }

    /// From 0 to 1.
    pub fn set_volume(&mut self, volume: f32, is_muted: bool) {
        (self.volume, self.is_muted) = (volume, is_muted);
        for reel in self.now.iter().chain(&self.next) {
            if let Some(sound) = &reel.sound {
                sound.set_volume(volume, is_muted);
                if let Some(film) = &reel.film {
                    film.set_volume(0.0, true);
                }
            } else if let Some(film) = &reel.film {
                film.set_volume(volume, is_muted);
            }
        }
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn set_speed(&mut self, speed: f64) {
        let before = self.speed;
        self.speed = speed;
        for film in self.films() {
            film.set_speed(speed);
        }
        self.hurried = self.now.as_ref().filter(|now| now.bridge.is_none() && now.loaded.is_some() && !now.has_pictures()).map(|now| (Instant::now(), now.time()));
        let was_direct = matches!(self.stage, Stage::Direct);
        self.keep_up();
        if self.is_judged && (!was_direct || matches!(self.stage, Stage::Direct)) {
            self.speed_before = speed;
        } else if self.is_judged {
            self.speed_before = before;
        }
    }

    /// Where Windows cannot play music that fast, ffmpeg makes something out of it that it can.
    fn keep_up(&mut self) {
        let is_too_slow = |film: &Film| film.has_sound() && !film.has_pictures() && !film.keeps_up_with(self.speed);
        if self.is_judged && matches!(self.stage, Stage::Direct) && self.films().any(is_too_slow) {
            if matches!(self.answer, Some(Answer::Absent | Answer::Silent)) {
                self.answer = None;
            }
            self.hire(Need::Speed);
        }
    }

    /// When Windows has read some kinds of music to their end already, and somebody changes the speed then, it may come to a halt
    /// without saying so. Neither a pause nor another place gets it going again, but a new player does.
    fn watch_speed(&mut self) {
        let (Some((since, place)), Some(now)) = (self.hurried, &self.now) else { return };
        if !matches!(self.stage, Stage::Direct) || self.next.is_some() || now.is_dead {
            self.hurried = None;
        } else if !self.is_running() || now.film.as_ref().is_some_and(Film::is_seeking) || self.unpacked().is_some() {
            // It has a reason to stand still, and gets its time when that is gone.
            self.hurried = Some((Instant::now(), now.time()));
        } else if since.elapsed() >= HALTED {
            self.hurried = None;
            // Even at half the speed it would be much further by now.
            if now.time() - place < 0.1 {
                self.next = Some(self.direct(place));
                self.run();
            }
        }
    }

    /// Windows can play this one of [`Playback::sounds`].
    fn is_known(&self, at: usize) -> bool {
        self.by_windows.len() == self.count_sounds() && self.by_windows.get(at).is_some_and(|(_, is_known)| *is_known)
    }

    /// Lets another one of [`Playback::sounds`] be heard, at the same place. That is up to ffmpeg if Windows cannot do it.
    pub fn choose_sound(&mut self, at: usize) {
        let (before, is_direct) = (self.sound(), matches!(self.stage, Stage::Direct));
        // Windows may have chosen one by itself that it does not play.
        if at >= self.count_sounds() || before == Some(at) && (!is_direct || self.is_known(at)) {
            return;
        }
        if matches!(self.stage, Stage::NeedsTool) && !(self.need == Need::Track && self.is_known(at)) {
            return;
        }
        if !matches!(self.stage, Stage::Asking | Stage::NeedsTool) {
            self.unchosen = before;
        }
        self.chosen = Some(at);
        match self.stage {
            Stage::Direct if self.is_known(at) => self.tell_sound(),
            Stage::Direct => {
                if matches!(self.answer, Some(Answer::Absent | Answer::Silent)) {
                    self.answer = None;
                }
                self.hire(Need::Track);
            }
            Stage::Bridged | Stage::Asking | Stage::NeedsTool if self.need == Need::Track && self.is_known(at) => self.go_back_to_windows(self.time()),
            Stage::Bridged => {
                let from = self.time().min(self.last_place());
                if let Some(bridge) = self.now.as_ref().and_then(|now| now.bridge.as_ref()) {
                    bridge.stop();
                }
                (self.wanted, self.back, self.way) = (None, None, self.first_way());
                self.next = Some(self.bridged(from));
            }
            _ => {}
        }
        self.run();
    }

    /// Those that Windows plays by itself hear which track is wanted.
    fn tell_sound(&self) {
        let Some(at) = self.chosen else { return };
        for film in self.now.iter().chain(&self.next).filter(|reel| reel.bridge.is_none()).filter_map(|reel| reel.sound.as_ref().or(reel.film.as_ref())) {
            film.choose_sound(at);
        }
    }

    /// Without ffmpeg, only what Windows knows can be heard.
    fn choose_what_is_known(&mut self) {
        if self.chosen.is_some_and(|at| !self.is_known(at)) {
            self.chosen = self.unchosen.filter(|at| self.is_known(*at));
        }
    }

    /// Goes on in the other way at the same place.
    pub fn let_help(&mut self, with_ffmpeg: bool) {
        if with_ffmpeg && matches!(self.stage, Stage::Direct) {
            if self.count_sounds() > 1 {
                // The same one as until now, which may be another one than ffmpeg would take.
                self.chosen = self.sound();
            }
            if matches!(self.answer, Some(Answer::Absent | Answer::Silent)) {
                // It may have come in the meantime, or be in a better mood.
                self.answer = None;
            }
            self.hire(Need::Wish);
            // From the very end, ffmpeg would have nothing to show, as if it could not play the film.
            if self.time() > self.last_place() {
                self.seek(self.time());
            }
        } else if !with_ffmpeg && self.is_helped() {
            self.go_back_to_windows(self.time());
        }
        self.run();
    }

    /// ffmpeg may be there now.
    pub fn try_again(&mut self) {
        if matches!(self.stage, Stage::NeedsTool) {
            self.answer = None;
            self.hire(self.need);
        }
    }

    /// Goes on without ffmpeg, as well as that is possible.
    pub fn do_without(&mut self) {
        if matches!(self.stage, Stage::NeedsTool) && self.need != Need::Everything {
            self.stage = Stage::Direct;
            self.choose_what_is_known();
            self.run();
        }
    }

    // ---- what belongs to every frame ----

    /// Shows the film behind everything else that is drawn in this part of the window. False if there is nothing to be seen.
    pub fn show(&self, c: &Canvas, area: Rect) -> bool {
        if let Some(film) = self.next.as_ref().and_then(|next| next.film.as_ref()) {
            film.prepare(c, area);
        }
        self.now.as_ref().and_then(|now| now.film.as_ref()).is_some_and(|film| film.show(c, area))
    }

    /// The window has to be drawn again after so many seconds, even if nothing happens until then.
    pub fn wakes_in(&self) -> Option<f32> {
        let mut soonest = None::<f32>;
        let mut wake = |seconds: f32| soonest = Some(soonest.map_or(seconds, |s| s.min(seconds)));
        if self.films().any(Film::needs_frames) {
            wake(1.0 / 30.0);
        }
        if let (Some((_, since)), Stage::Direct | Stage::Bridged) = (self.wanted, &self.stage) {
            wake(SETTLES.saturating_sub(since.elapsed()).as_secs_f32().max(0.01));
        }
        if self.next.is_some() || matches!(self.stage, Stage::Measuring) {
            wake(0.1);
        }
        if let (true, Some(now)) = (self.is_running(), self.now.as_ref().filter(|now| now.bridge.is_some())) {
            // Some of them do not say when they are over.
            wake(((self.end().unwrap_or(f64::MAX) - now.time()) / self.speed).clamp(0.0, 60.0) as f32 + TOO_FAR as f32);
        }
        if let (true, Some(now)) = (self.is_running(), self.now.as_ref()) {
            if let (Some(sound), Some(film)) = (&now.sound, &now.film) {
                if !now.film_ended && film.is_paused() && sound.time() < now.begins {
                    wake(((now.begins - sound.time()) / self.speed).clamp(0.005, 1.0 / 60.0) as f32);
                } else if now.sound_ended && !now.film_ended && now.video_end.is_finite() {
                    wake(((now.video_end - (now.begins + film.time())) / self.speed).clamp(0.005, 1.0 / 30.0) as f32);
                }
            }
        }
        if self.asking.is_some() {
            wake(1.0);
        }
        if let Some((since, _)) = self.hurried.filter(|_| self.is_running()) {
            wake(HALTED.saturating_sub(since.elapsed()).as_secs_f32().max(0.01));
        }
        soonest
    }

    pub fn update(&mut self) -> Vec<News> {
        let mut news = Vec::new();
        self.begin();
        let was_judged = self.is_judged;
        self.judge();
        if self.is_judged && !was_judged {
            self.keep_up();
        }
        self.learn_length();
        self.hear_the_answer(&mut news);
        self.look_at_next(&mut news);
        self.look_at_now(&mut news);
        self.go_where_wanted();
        self.watch_speed();
        news
    }

    // ---- how it goes on ----

    fn films(&self) -> impl Iterator<Item = &Film> {
        self.now.iter().chain(&self.next).flat_map(|reel| reel.film.iter().chain(&reel.sound))
    }

    fn should_run(&self) -> bool {
        let is_going_elsewhere = self.next.is_some() || self.wanted.is_some();
        !self.is_paused && !self.is_held && !self.is_over && !is_going_elsewhere && !matches!(self.stage, Stage::NeedsTool)
    }

    fn run(&mut self) {
        let should_run = self.should_run();
        let Some(now) = &mut self.now else { return };
        if let Some(sound) = &now.sound {
            if should_run {
                if !now.sound_ended {
                    sound.play();
                }
                if let Some(film) = &now.film {
                    if !now.film_ended && !sound.is_seeking() && (now.sound_ended || sound.time() >= now.begins - 0.015) {
                        film.play();
                    } else {
                        film.pause();
                    }
                }
            } else {
                sound.pause();
                if let Some(film) = &now.film {
                    film.pause();
                }
            }
            return;
        }
        if let Some(film) = &now.film {
            if should_run {
                film.play();
            } else {
                film.pause();
            }
        }
    }

    fn fail(&mut self, reason: &str) {
        self.from = self.time();
        (self.now, self.next, self.wanted) = (None, None, None);
        self.stage = Stage::Failed(reason.to_string());
        self.close();
    }

    /// Others may still hold on to it, and wait for something.
    fn close(&self) {
        if let Some(asking) = &self.asking {
            asking.inquiry.stop();
        }
        if let Some(stream) = &self.stream {
            stream.close();
        }
    }

    fn begin(&mut self) {
        if let Stage::Opening(task) = &self.stage {
            match task.poll() {
                None => return,
                Some(Ok(Ok(stream))) => {
                    let stream = Arc::new(stream);
                    self.straight = Some(Arc::new(Straight::new(stream.clone())));
                    self.stream = Some(stream);
                    self.stage = Stage::Measuring;
                }
                Some(Ok(Err(e))) => return self.fail(&e.to_string()),
                Some(Err(_)) => return self.fail(UNKNOWN.get()),
            }
        }
        let (Stage::Measuring, Some(stream)) = (&self.stage, self.stream.clone()) else { return };
        match stream.size() {
            None => {}
            Some(0) => self.fail(&stream.failure().map_or(EMPTY.get().to_string(), |e| e.to_string())),
            Some(_) => {
                self.tracks = Some(Task::start(self.waker, move || containers::tracks(&*stream)));
                self.stage = Stage::Direct;
                self.next = Some(self.direct(self.from));
            }
        }
    }

    fn film(&self, source: Arc<dyn Source>, name: &str, from: f64) -> Option<Film> {
        let film = Film::open(source, name, from, self.waker).ok()?;
        film.set_volume(self.volume, self.is_muted);
        film.set_speed(self.speed);
        Some(film)
    }

    /// Opens a companion audio-clock player for delayed-video MP4s so sound plays at `[0, duration]` in sync.
    fn open_sound(&self, from: f64) -> Option<(Film, f64)> {
        let name = format!("film.{}", names::extension(&self.origin.name()));
        let sound = self.straight.clone().and_then(|source| self.film(source, &name, from.max(0.0)))?;
        if let Some(at) = self.chosen {
            sound.choose_sound(at);
        }
        let video_end = self.straight.as_ref().and_then(|s| s.pictures()).map_or(f64::INFINITY, Pictures::end);
        Some((sound, video_end))
    }

    fn direct(&self, from: f64) -> Reel {
        let name = format!("film.{}", names::extension(&self.origin.name()));
        let late = self.straight.as_ref().map_or(0.0, |straight| straight.late());
        let film = self.straight.clone().and_then(|source| self.film(source, &name, (from - late).max(0.0)));
        let mut reel = Reel { begins: late, ..Reel::new(film, None, from) };
        if late > 0.0 && self.by_windows.iter().any(|(_, ok)| *ok) {
            if let Some((sound, video_end)) = self.open_sound(from) {
                if let Some(film) = &reel.film {
                    film.set_volume(0.0, true);
                }
                (reel.sound, reel.video_end) = (Some(sound), video_end);
            }
        }
        reel
    }

    /// With the help of ffmpeg.
    fn bridged(&self, from: f64) -> Reel {
        let bridge = self.helper().map(|helper| {
            let mut about = helper.about.clone();
            if self.way == Way::WithoutSound {
                about.audio = None;
            } else if let Some(audio) = self.chosen.and_then(|at| about.audios.get(at)) {
                about.audio = Some(*audio);
            }
            Bridge::start(&helper.tool, &helper.input, &about, from, self.way == Way::Copy, self.waker)
        });
        Reel::new(None, bridge, from)
    }

    /// Windows says nothing if it leaves something out.
    fn judge(&mut self) {
        if self.is_judged || !matches!(self.stage, Stage::Direct) {
            return;
        }
        if self.declared.is_none() {
            self.declared = self.tracks.as_ref().and_then(Task::poll).map(|tracks| tracks.ok().flatten());
            if self.declared.flatten().is_some_and(|tracks| tracks.unsupported_audio) {
                // Most likely, ffmpeg is about to be needed, and finding out what it knows takes a while. Whether that is so only
                // shows when Windows has tried: some computers have learned more kinds of sound than others.
                self.ask();
            }
        }
        let Some(declared) = self.declared else { return };
        let Some(film) = self.next.iter().chain(&self.now).find(|reel| reel.loaded.is_some()).and_then(|reel| reel.film.as_ref()) else { return };
        let (has_pictures, has_sound) = (film.has_pictures(), film.has_sound());
        self.is_judged = true;
        // Whatever it is, Windows has found nothing in it.
        let is_empty = !has_pictures && !has_sound && media::has_speakers();
        let Some(tracks) = declared else {
            if is_empty {
                self.hire(Need::Everything);
            }
            return;
        };
        if tracks.video && !has_pictures || tracks.audio && is_empty {
            self.hire(Need::Everything);
        } else if tracks.audio && !has_sound && media::has_speakers() {
            self.hire(Need::Sound);
        } else if tracks.subtitles {
            // Only ffmpeg can get at them.
            self.ask();
        }
    }

    /// Some files do not say how long they are. Windows may have found out, and whoever has seen the end knows as well.
    fn learn_length(&mut self) {
        let Some(now) = self.now.as_ref().filter(|_| self.length.is_none()) else { return };
        self.length = match &now.bridge {
            Some(bridge) if bridge.is_whole() => bridge.made_until(),
            Some(_) => None,
            None => now.film.as_ref().and_then(Film::duration),
        };
    }

    fn hire(&mut self, need: Need) {
        (self.need, self.stage) = (need, Stage::Asking);
        (self.way, self.has_worked) = (Way::Copy, false);
        self.ask();
    }

    fn ask(&mut self) {
        let Some(stream) = self.stream.clone().filter(|_| self.answer.is_none() && self.asking.is_none()) else { return };
        let (find, name) = (self.find.clone(), self.origin.name());
        let (inquiry, server) = (Arc::<Inquiry>::default(), Arc::<OnceLock<Arc<Server>>>::default());
        let (own, place) = (inquiry.clone(), server.clone());
        let answer = Task::start(self.waker, move || {
            let Some(tool) = find() else { return Answer::Absent };
            // Always the film that was opened, also if it is a file. Another one may have taken its name by now.
            let Ok(server) = Server::start(stream, &name) else { return Answer::No };
            let input = Input::Served(place.get_or_init(|| Arc::new(server)).clone());
            ffmpeg::inquire(&tool, &input, &own).map_or(Answer::No, |about| Answer::Yes(Box::new(Helper { tool, input, about })))
        });
        self.asking = Some(Question { answer, inquiry, server, progress: (0, Instant::now()) });
    }

    /// As long as more of the film comes out of the archive, or ffmpeg reads something, the answer may still come.
    fn is_silent(&mut self) -> bool {
        let there = self.stream.as_ref().map_or(0, |stream| stream.available());
        let Some(asking) = &mut self.asking else { return false };
        let progress = there + asking.server.get().map_or(0, |server| server.served());
        if progress != asking.progress.0 {
            asking.progress = (progress, Instant::now());
        }
        asking.progress.1.elapsed() > FOREVER
    }

    fn hear_the_answer(&mut self, news: &mut Vec<News>) {
        if let Some(answer) = self.asking.as_ref().and_then(|asking| asking.answer.poll()) {
            self.asking = None;
            self.answer = Some(answer.unwrap_or(Answer::No));
        } else if self.is_silent() {
            if let Some(asking) = self.asking.take() {
                asking.inquiry.stop();
            }
            self.answer = Some(Answer::Silent);
        }
        if !matches!(self.stage, Stage::Asking) {
            return;
        }
        let is_of_use = |about: &About| match self.need {
            Need::Sound | Need::Speed => about.audio.is_some(),
            Need::Track => self.chosen.is_some_and(|at| at < about.audios.len()),
            Need::Everything | Need::Wish => true,
        };
        match &self.answer {
            None => {}
            // It plays without it as well, and nobody has asked for more than a little haste.
            Some(Answer::Absent) if self.need == Need::Speed => self.do_what_is_left(news),
            Some(Answer::Absent) => {
                self.stage = Stage::NeedsTool;
                if self.need == Need::Everything {
                    self.from = self.time();
                    (self.now, self.next) = (None, None);
                }
                self.run();
            }
            Some(Answer::Yes(helper)) if is_of_use(&helper.about) => {
                self.way = self.first_way();
                // It may have come to its end while the answer was on its way.
                let from = self.time().min(self.last_place());
                self.stage = Stage::Bridged;
                self.wanted = None;
                self.next = Some(self.bridged(from));
                self.run();
            }
            Some(_) => self.do_what_is_left(news),
        }
    }

    fn first_way(&self) -> Way {
        if self.helper().is_some_and(|helper| helper.about.can_be_copied()) { Way::Copy } else { Way::Encode }
    }

    /// ffmpeg is of no use.
    fn do_what_is_left(&mut self, news: &mut Vec<News>) {
        if self.need == Need::Everything {
            if self.has_worked && self.now.is_some() {
                // The last picture stays, and somebody may try once more from there.
                self.way = self.first_way();
                return self.stop_here(LOST.get(), news);
            }
            let unknown = if matches!(self.answer, Some(Answer::Silent)) { SILENT.get() } else { UNKNOWN.get() };
            let reason = self.stream.as_ref().and_then(|stream| stream.failure()).map_or(unknown.to_string(), |e| e.to_string());
            return self.fail(&reason);
        }
        let reason = match self.need {
            Need::Wish => tr("FFmpeg로 재생하지 못했습니다", "FFmpeg could not play it"),
            Need::Track => tr("이 오디오 트랙은 재생할 수 없습니다", "This audio track cannot be played"),
            Need::Speed => {
                self.speed = self.speed_before;
                for film in self.films() {
                    film.set_speed(self.speed);
                }
                tr("이 형식을 더 빠르게 재생하려면 FFmpeg가 필요합니다", "FFmpeg is needed to play this format faster")
            }
            Need::Everything | Need::Sound => tr("이 동영상의 소리는 재생할 수 없습니다", "The sound of this video cannot be played"),
        };
        news.push(News::Says(reason.to_string()));
        self.go_back_to_windows(self.time());
    }

    fn go_back_to_windows(&mut self, time: f64) {
        (self.stage, self.need, self.is_judged) = (Stage::Direct, Need::Everything, true);
        self.choose_what_is_known();
        // It may still be there.
        let is_direct = |reel: &Reel| reel.bridge.is_none() && !reel.is_dead;
        if self.next.as_ref().is_some_and(|next| !is_direct(next)) {
            self.next = None;
        }
        if !self.next.iter().chain(&self.now).any(is_direct) {
            self.next = Some(self.direct(time));
        }
        self.tell_sound();
        self.run();
    }

    fn look_at_next(&mut self, news: &mut Vec<News>) {
        let has_begun = |next: &Reel| {
            let bridge = next.bridge.as_ref().filter(|_| next.film.is_none())?;
            bridge.begins().map(|(begins, place)| (begins, place, bridge.source()))
        };
        let begun = self.next.as_ref().and_then(has_begun).map(|(begins, place, source)| (begins, self.film(source, "film.mp4", place)));
        let Some(next) = &mut self.next else { return };
        match begun {
            Some((begins, film)) => {
                if let (Some(film), Some(bridge)) = (&film, &next.bridge) {
                    film.ask_before_going(bridge.gate());
                }
                (next.begins, next.is_dead, next.film, next.opened) = (begins, film.is_none(), film, Instant::now());
            }
            None => next.is_dead |= next.film.is_none() && next.bridge.as_ref().is_none_or(|bridge| bridge.trouble().is_some()),
        }
        let mut needs_sound = None;
        for event in next.listen() {
            match event {
                Event::Failed(_) | Event::Lost => next.is_dead = true,
                // Every new one begins with the track that Windows would take.
                Event::Loaded if next.bridge.is_none() => {
                    let Some(film) = &next.film else { continue };
                    // Its header has been read by now.
                    let late = self.straight.as_ref().map_or(0.0, |straight| straight.late());
                    next.begins = late;
                    if self.by_windows.is_empty() {
                        self.by_windows = film.sounds();
                    }
                    if late > 0.0 && self.by_windows.iter().any(|(_, ok)| *ok) && next.sound.is_none() {
                        let from = next.from;
                        if from > 0.0 {
                            let _ = film.seek((from - late).max(0.0));
                        }
                        needs_sound = Some(from);
                    } else if let Some(at) = self.chosen {
                        film.choose_sound(at);
                    }
                }
                // Without having shown anything.
                Event::Ended if !next.is_shown && next.has_pictures() => next.is_dead = true,
                _ => {}
            }
        }
        if let Some(from) = needs_sound {
            if let Some((sound, video_end)) = self.open_sound(from) {
                if let Some(next) = &mut self.next {
                    if let Some(film) = &next.film {
                        film.set_volume(0.0, true);
                    }
                    (next.sound, next.video_end) = (Some(sound), video_end);
                }
            }
            return;
        }
        let Some(next) = &mut self.next else { return };
        let has_everything = self.stream.as_ref().is_some_and(|stream| stream.is_complete());
        next.is_dead |= next.loaded.is_none() && has_everything && next.opened.elapsed() > FOREVER;
        if next.is_dead {
            return self.next_is_dead(news);
        }

        let (Some(film), Some(loaded)) = (&next.film, next.loaded) else { return };
        if next.sound.is_some() && !next.sound_loaded {
            return;
        }
        let is_late = loaded.elapsed() > SOON;
        let is_wanted = match self.stage {
            Stage::Direct => self.is_judged || is_late,
            Stage::Bridged => true,
            // Behind the question of what to do.
            Stage::NeedsTool => film.has_pictures(),
            _ => false,
        };
        // Some films never say that there is a picture.
        if is_wanted && (next.is_shown || !film.has_pictures() || is_late && !film.is_waiting()) {
            if matches!(self.stage, Stage::Bridged) {
                if !self.has_worked {
                    news.push(News::Helped);
                }
                if !self.has_worked && self.way == Way::WithoutSound && self.helper().is_some_and(|helper| helper.about.audio.is_some()) {
                    news.push(News::Says(tr("이 동영상의 소리는 재생할 수 없습니다", "The sound of this video cannot be played").into()));
                }
                (self.has_worked, self.back) = (true, None);
            }
            self.now = self.next.take();
            self.run();
        }
    }

    fn next_is_dead(&mut self, news: &mut Vec<News>) {
        if let Some(error) = self.stream.as_ref().and_then(|stream| stream.failure()) {
            let is_first = matches!(self.stage, Stage::Direct) && self.now.is_none() && !self.is_judged;
            if is_first && self.declared.is_none() {
                // It is about to be known.
                return;
            }
            // Nobody else can read it either, unless the most important part is there, and the damage somewhere behind it.
            if !is_first || self.declared == Some(None) {
                self.next = None;
                return self.stop_here(&error.to_string(), news);
            }
        }
        let Some(from) = self.next.take().map(|next| next.from) else { return };
        if !matches!(self.stage, Stage::Bridged) {
            self.from = from;
            if self.now.as_ref().is_some_and(|now| now.is_dead) {
                self.now = None;
            }
            // While the answer is on its way, nothing is lost but the picture behind it.
            if matches!(self.stage, Stage::Direct) || self.need == Need::Sound {
                self.hire(Need::Everything);
            }
            return;
        }
        // It cannot get there, wherever that is. Only a film that was seen until its end is over.
        if let Some(back) = self.back.take().filter(|_| self.has_worked) {
            news.push(News::Says(tr("그 위치로 이동할 수 없습니다", "Cannot jump to that position").into()));
            self.next = Some(self.bridged(back));
            return;
        }
        let has_both = self.helper().is_some_and(|helper| helper.about.audio.is_some() && helper.about.video.is_some());
        self.way = match self.way {
            Way::Copy => Way::Encode,
            Way::Encode if has_both && !matches!(self.need, Need::Sound | Need::Track) => Way::WithoutSound,
            _ => return self.do_what_is_left(news),
        };
        self.next = Some(self.bridged(from));
    }

    /// Nothing more comes out of the archive, or out of ffmpeg. What was there until now can still be watched.
    fn stop_here(&mut self, reason: &str, news: &mut Vec<News>) {
        let Some(now) = &mut self.now else { return self.fail(reason) };
        // Whoever has just gone there does not find anything, and stays where he was.
        now.is_dead |= now.bridge.is_some();
        self.is_paused = true;
        news.push(News::Says(reason.to_string()));
        self.run();
    }

    fn look_at_now(&mut self, news: &mut Vec<News>) {
        let (duration, end, running) = (self.duration(), self.end(), self.should_run());
        let Some(now) = &mut self.now else { return };
        let (mut is_over, mut has_failed, mut is_lost) = (false, false, false);
        for event in now.listen() {
            is_over |= event == Event::Ended;
            is_lost |= event == Event::Lost;
            has_failed |= matches!(event, Event::Failed(_) | Event::Lost);
        }
        if running {
            if let (Some(sound), Some(film)) = (&now.sound, &now.film) {
                if !now.film_ended && film.is_paused() && !sound.is_seeking() && (now.sound_ended || sound.time() >= now.begins - 0.015) {
                    let overshoot = (sound.time() - now.begins).max(0.0);
                    if overshoot > 0.03 {
                        let _ = film.seek(overshoot);
                    }
                    film.play();
                }
            }
        }
        // It stands still already, and only stays until there is something else to be seen.
        if self.next.is_some() || self.wanted.is_some() || now.is_dead || self.is_over {
            // Whoever is about to go elsewhere does not get there in this one any more.
            now.is_dead |= has_failed;
            return;
        }
        is_over |= now.bridge.is_some() && end.is_some_and(|end| now.time() > end + TOO_FAR);
        if !is_over && !has_failed {
            return;
        }
        let failure = self.stream.as_ref().and_then(|stream| stream.failure());
        if let Some(error) = failure {
            now.is_dead = true;
            return self.stop_here(&error.to_string(), news);
        }
        // What there was of it has been played. That does not matter if only a last moment is missing.
        let is_short = |bridge: &Bridge| bridge.is_broken() && duration.is_none_or(|duration| bridge.made_until().unwrap_or(0.0) < duration - 1.0);
        if !is_lost && now.bridge.as_ref().is_some_and(is_short) {
            return self.stop_here(BROKEN.get(), news);
        }
        if is_over {
            (self.is_over, self.wanted) = (true, None);
            self.run();
            return news.push(News::Ended);
        }
        // The graphics card may have been taken away, or somebody has pulled out the headphones.
        now.is_dead = true;
        let (time, was_steady) = (now.time(), now.opened.elapsed() > STEADY);
        self.failures = if was_steady { 1 } else { self.failures + 1 };
        let is_direct = matches!(self.stage, Stage::Direct);
        if self.failures <= 3 && (was_steady || is_lost || self.failures > 1 || !is_direct) {
            self.next = Some(if is_direct { self.direct(time) } else { self.bridged(time) });
        } else if is_direct {
            self.from = time;
            self.now = None;
            self.hire(Need::Everything);
        } else {
            self.from = time;
            self.do_what_is_left(news);
        }
    }

    fn go_where_wanted(&mut self) {
        let Some((time, since)) = self.wanted else { return };
        let has_settled = since.elapsed() >= SETTLES;
        match self.stage {
            Stage::Direct => {
                let went = self.now.as_mut().filter(|now| self.next.is_none() && now.is_free()).is_some_and(|now| now.go_direct(time));
                if went {
                    self.wanted = None;
                    self.run();
                } else if has_settled {
                    // It is still on its way to a place that has to be unpacked first, and nobody wants to go there any more. Or it does
                    // not go anywhere at all.
                    self.wanted = None;
                    self.next = Some(self.direct(time));
                    self.run();
                }
            }
            Stage::Bridged => {
                if let Some(now) = self.now.as_mut().filter(|_| self.next.is_none()) {
                    let bridge = now.bridge.as_ref().filter(|_| now.is_free() && now.film.is_some());
                    if bridge.and_then(|bridge| bridge.seek_place(time, now.time())).is_some_and(|place| now.go(place)) {
                        // What ffmpeg has made already is enough.
                        (self.wanted, self.back) = (None, None);
                        return self.run();
                    }
                    self.back = Some(now.time());
                }
                self.run();
                if has_settled {
                    // Nobody needs the rest of the old one. Until now, somebody might have come back to it.
                    if let Some(bridge) = self.now.as_ref().and_then(|now| now.bridge.as_ref()) {
                        bridge.stop();
                    }
                    self.wanted = None;
                    self.next = Some(self.bridged(time));
                }
            }
            Stage::Opening(_) | Stage::Measuring => (self.from, self.wanted) = (time, None),
            // It goes there as soon as somebody plays it again.
            Stage::Asking | Stage::NeedsTool => {}
            Stage::Failed(_) => self.wanted = None,
        }
    }
}

/// The clock of some films goes on behind their end.
const TOO_FAR: f64 = 0.3;
/// So far, a player may stand beside the place that somebody has gone to exactly. Before the first picture, Windows tells the time of that
/// one, which may begin a few pictures late.
const BESIDE: f64 = 0.5;

impl Drop for Playback {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(all(test, debug_assertions))]
pub mod tests {
    use super::*;

    use std::path::Path;

    use dz_engine::create::{Kind as Format, Level};
    use dz_engine::{Archive, OpenOptions};

    use crate::ffmpeg::tests::{has_to_wait, is_still_made, is_stopped, made_with};
    use crate::gfx::{self, Color};
    use crate::media::tests::{break_down, has_told_the_end, ready, silent_ape, tell_the_end, tone, TINY};
    use crate::stream::tests::Folder;

    /// A film in front of somebody who hears everything.
    struct Show {
        playback: Playback,
        canvas: Canvas,
        news: Vec<News>,
        /// The pictures are fetched one by one, instead of coming into the window by themselves.
        is_drawn: bool,
    }

    impl Show {
        fn new(origin: Origin, tool: Option<PathBuf>, is_drawn: bool) -> Show {
            let mut playback = Playback::open(origin, 1 << 30, Arc::new(move || tool.clone()), Waker::none());
            playback.set_volume(0.0, true);
            Show { playback, canvas: Canvas::offscreen(192.0, 128.0, 1.0).unwrap(), news: Vec::new(), is_drawn }
        }

        fn status(&self) -> String {
            match self.playback.status() {
                Status::Opening => "opening".into(),
                Status::Running => "running".into(),
                Status::NeedsTool(need) => format!("needs a tool for {need:?}"),
                Status::Failed(reason) => format!("failed: {reason}"),
            }
        }

        /// What a window does all the time.
        fn frame(&mut self) {
            self.news.extend(self.playback.update());
            if self.is_drawn {
                self.canvas.begin(Color::CLEAR);
                self.playback.show(&self.canvas, self.canvas.whole());
                self.canvas.end(false).unwrap();
            } else {
                self.playback.films().for_each(|film| film.prepare(&self.canvas, self.canvas.whole()));
            }
            std::thread::sleep(Duration::from_millis(4));
        }

        #[track_caller]
        fn until(&mut self, what: impl Fn(&Playback) -> bool) {
            let began = Instant::now();
            while !what(&self.playback) {
                let place = (self.playback.time(), self.playback.duration());
                // It may take a while until ffmpeg is there if many other things are going on.
                assert!(began.elapsed() < Duration::from_secs(30), "{} at {place:?} after {:?}", self.status(), self.news);
                self.frame();
            }
        }

        fn wait(&mut self, millis: u64) {
            let began = Instant::now();
            while began.elapsed() < Duration::from_millis(millis) {
                self.frame();
            }
        }

        /// Where it stands still. The clock may go on for a moment on a computer that has a lot to do.
        #[track_caller]
        fn rests_at(&mut self) -> f64 {
            let began = Instant::now();
            loop {
                let time = self.playback.time();
                self.wait(60);
                if !self.playback.is_waiting() && self.playback.time() == time {
                    return time;
                }
                assert!(began.elapsed() < Duration::from_secs(30), "it goes on");
            }
        }

        fn has_ended(&self) -> bool {
            self.news.contains(&News::Ended)
        }
    }

    fn is_playing(playback: &Playback) -> bool {
        matches!(playback.status(), Status::Running) && playback.is_running() && !playback.is_waiting()
    }

    fn packed(dir: &Folder, name: &str, data: &[u8], level: Level) -> Origin {
        let source = dir.write(name, data);
        let path = dir.pack(&[source], &format!("{name}-{level:?}.zip"), Format::Zip, |o| o.level = level);
        let info = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
        Origin::Item { info, index: 0, password: None }
    }

    /// The device of the thread has to be gone before the thread is.
    fn end() {
        media::shutdown();
        gfx::shutdown();
    }

    #[test]
    fn a_film_is_played_while_it_is_packed() {
        if !ready() {
            return;
        }
        let dir = Folder::new("playback");
        let file = Origin::File(dir.write("그냥 파일.mp4", TINY));
        assert_eq!(file.name(), "그냥 파일.mp4");
        let packed = [packed(&dir, "하나.mp4", TINY, Level::Store), packed(&dir, "둘.mp4", TINY, Level::Fast)];
        assert_eq!(packed[0].name(), "하나.mp4");
        for (i, origin) in packed.into_iter().chain([file]).enumerate() {
            let mut show = Show::new(origin, None, i == 1);
            assert_eq!((show.status().as_str(), show.playback.time()), ("opening", 0.0));
            show.until(is_playing);
            assert!((show.playback.duration().unwrap() - 3.0).abs() < 0.2);
            show.until(|p| p.time() > 0.3);
            assert_eq!((show.playback.picture_size(), show.playback.has_pictures()), (Some((96, 64)), true));
            assert!(show.playback.picture().is_some() && show.playback.unpacked().is_none());

            // It stands still, also in another place.
            show.playback.pause();
            show.rests_at();
            assert!(!show.playback.is_running() && show.playback.is_paused());
            show.playback.seek(1.5);
            assert_eq!(show.playback.time(), 1.5);
            assert!((show.rests_at() - 1.5).abs() < 0.05 && show.playback.is_paused());
            show.playback.play();
            show.until(|p| p.time() > 1.7);
            // As long as somebody pulls it.
            show.playback.hold(true);
            show.playback.seek(1.0);
            assert!((show.rests_at() - 1.0).abs() < 0.05 && !show.playback.is_paused());
            show.playback.hold(false);
            show.playback.set_speed(2.0);
            show.playback.seek(99.0);
            show.until(Playback::is_over);
            assert!(show.has_ended() && show.playback.is_paused() && Some(show.playback.time()) == show.playback.duration());
            // And from the beginning again. Nothing is left out, however long that takes on a computer that has a lot to do.
            show.playback.set_speed(1.0);
            let began = Instant::now();
            show.playback.play();
            assert!(show.playback.time() < 0.1 && !show.playback.is_over());
            show.until(|p| p.time() > 0.2 && is_playing(p));
            let (time, passed) = (show.playback.time(), began.elapsed().as_secs_f64());
            assert!(time < passed + 0.1, "{time} after {passed}");
            assert_eq!(show.news, [News::Ended]);
        }
        end();
    }

    /// The same for music, in a file and in an archive. `is_helped` says whether ffmpeg has to help on every computer, or on none.
    #[track_caller]
    fn hear(origin: Origin, tool: Option<PathBuf>, codec: &str, is_helped: Option<bool>) {
        let name = origin.name();
        let mut show = Show::new(origin, tool, false);
        show.until(|p| is_playing(p) && p.time() > 0.2);
        assert!(!show.playback.has_pictures() && show.playback.picture_size().is_none(), "{name}");
        assert!(is_helped.is_none_or(|is_helped| show.playback.is_helped() == is_helped), "{name}: {}", show.playback.is_helped());
        let duration = show.playback.duration().unwrap();
        assert!((duration - 3.0).abs() < 0.3, "{name}: {duration}");
        let own = said(&mut show);
        assert!(own.len() == 1 && own[0].0 == codec && own[0].2.is_some(), "{name}: {own:?}");
        // To other places, and on from there until the end.
        show.playback.pause();
        for place in [1.75, 0.5] {
            show.playback.seek(place);
            assert!((show.rests_at() - place).abs() < 0.25 && show.playback.is_paused(), "{name}: {} instead of {place}", show.playback.time());
        }
        show.playback.play();
        show.until(|p| is_playing(p) && p.time() > 0.7);
        show.playback.set_speed(2.0);
        show.until(Playback::is_over);
        assert!(show.has_ended() && !show.news.iter().any(|news| matches!(news, News::Says(_))), "{name}: {:?}", show.news);
        // And once more.
        show.playback.play();
        show.until(|p| is_playing(p) && (0.1..2.0).contains(&p.time()));
    }

    #[test]
    fn music_is_heard_while_it_is_packed() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("music");
        let wave = tone(3);
        for origin in [packed(&dir, "하나.wav", &wave, Level::Fast), packed(&dir, "둘.wav", &wave, Level::Store), Origin::File(dir.write("셋.wav", &wave))] {
            hear(origin, None, "PCM", Some(false));
        }
        end();
    }

    /// Only with ffmpeg on this computer, which makes most of them.
    #[test]
    fn every_kind_of_music_is_heard() {
        let (true, true, Some(tool)) = (ready(), media::has_speakers(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("kinds-of-music");
        let wave = dir.write("wave.wav", tone(3));
        // Windows has learned all but the last ones by itself. Which of those it knows depends on what else is on the computer.
        let kinds = [
            ("a.mp3", "libmp3lame", "MP3", Some(false)),
            ("a.m4a", "aac", "AAC", Some(false)),
            ("a.aac", "aac", "AAC", Some(false)),
            ("a.flac", "flac", "FLAC", Some(false)),
            ("a.wma", "wmav2", "WMA", Some(false)),
            ("a.opus", "libopus", "Opus", None),
            ("a.ogg", "libvorbis", "Vorbis", None),
        ];
        for (i, (name, encoder, codec, is_helped)) in kinds.into_iter().enumerate() {
            let Some(path) = made_with(&tool, &wave, &["-c:a", encoder, "-ar", "48000", "-ac", "2"], &dir.0.join(name)) else { continue };
            let level = [Level::Fast, Level::Store][i % 2];
            hear(packed(&dir, &format!("묶음-{name}"), &std::fs::read(path).unwrap(), level), Some(tool.clone()), codec, is_helped);
        }
        hear(packed(&dir, "묶음.ape", &silent_ape(), Level::Fast), Some(tool), "APE", None);
        end();
    }

    /// Windows plays FLAC files at every speed, as it says, but none of them faster than usual.
    #[test]
    fn music_gets_as_fast_as_it_is_told() {
        let (true, true, Some(tool)) = (ready(), media::has_speakers(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("fast-music");
        let wave = dir.write("wave.wav", tone(12));
        let flac = made_with(&tool, &wave, &["-c:a", "flac"], &dir.0.join("a.flac")).unwrap();
        // How many seconds of it can be heard in one. Other tests may keep the computer busy at one moment, but not each time.
        let runs_at = |show: &mut Show, expected: f64| {
            let measure = |show: &mut Show| {
                let (from, began) = (show.playback.time(), Instant::now());
                show.wait(500);
                (show.playback.time() - from) / began.elapsed().as_secs_f64()
            };
            (0..5).any(|_| (measure(show) - expected).abs() < 0.2)
        };
        for path in [&wave, &flac] {
            // Either it is running already, or it is fast from the beginning, like the next song after a fast one.
            for is_late in [true, false] {
                let mut show = Show::new(Origin::File(path.clone()), Some(tool.clone()), false);
                if is_late {
                    show.until(|p| is_playing(p) && p.time() > 0.2);
                }
                show.playback.set_speed(2.0);
                show.until(|p| p.is_judged && is_playing(p) && p.asking.is_none());
                assert!(runs_at(&mut show, 2.0), "{path:?} {is_late}");
                assert!(!show.news.iter().any(|news| matches!(news, News::Says(_))), "{:?}", show.news);
                assert!(!show.playback.is_helped() || show.playback.need() == Need::Speed);
            }
        }
        // Without ffmpeg it goes on as it was, and somebody is told why. That is no question, and it is said once.
        let mut show = Show::new(Origin::File(flac), None, false);
        show.until(|p| is_playing(p) && p.time() > 0.2);
        let keeps_up = show.playback.films().all(|film| film.keeps_up_with(2.0));
        show.playback.set_speed(2.0);
        show.until(|p| is_playing(p) && matches!(p.stage, Stage::Direct) && p.asking.is_none());
        show.wait(300);
        let expected = if keeps_up { vec![] } else { vec![News::Says("이 형식을 더 빠르게 재생하려면 FFmpeg가 필요합니다".into())] };
        assert!(show.news == expected && !show.playback.is_helped() && show.playback.is_running(), "{:?}", show.news);
        // Slowly is no problem.
        show.playback.set_speed(0.5);
        assert!(matches!(show.playback.stage, Stage::Direct) && runs_at(&mut show, 0.5));
        end();
    }

    /// As if Windows had come to a halt.
    #[test]
    fn music_that_comes_to_a_halt_goes_on() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("halted");
        let mut show = Show::new(Origin::File(dir.write("a.wav", tone(5))), None, false);
        show.until(|p| is_playing(p) && p.time() > 0.3);
        let own = |show: &Show| show.playback.now.as_ref().unwrap().opened;
        let first = own(&show);
        // It is on its way, so nobody touches it.
        show.playback.set_speed(1.5);
        assert!(show.playback.hurried.is_some() && show.playback.wakes_in().unwrap() <= HALTED.as_secs_f32());
        show.until(|p| p.hurried.is_none());
        assert!(own(&show) == first && show.playback.next.is_none());
        // Whoever stands still on purpose is left alone as well, for as long as that takes.
        show.playback.pause();
        show.playback.set_speed(1.0);
        show.wait(HALTED.as_millis() as u64 + 200);
        assert!(show.playback.hurried.is_some() && own(&show) == first && show.playback.next.is_none());
        show.playback.play();
        show.until(|p| p.hurried.is_none());
        assert!(own(&show) == first && show.playback.next.is_none());
        // Now it has not got any further since then.
        let time = show.playback.time();
        show.playback.hurried = Some((Instant::now().checked_sub(HALTED).unwrap(), time + 0.05));
        show.playback.watch_speed();
        assert!(show.playback.next.is_some());
        show.until(|p| p.next.is_none() && is_playing(p) && p.time() > time + 0.3);
        assert!(own(&show) != first && show.playback.time() < time + 1.5 && show.news.is_empty(), "{:?}", show.news);
        end();
    }

    /// Without it, somebody is asked, and it plays as soon as it is there.
    #[test]
    fn music_that_windows_does_not_know_needs_ffmpeg() {
        if !ready() {
            return;
        }
        let dir = Folder::new("unknown-music");
        let mut show = Show::new(packed(&dir, "노래.ape", &silent_ape(), Level::Fast), None, false);
        show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Everything)));
        assert!(!show.playback.is_waiting() && show.news.is_empty());
        let Some(tool) = ffmpeg::find(None).filter(|_| media::has_speakers()) else { return end() };
        show.playback.find = Arc::new(move || Some(tool.clone()));
        show.playback.try_again();
        show.until(|p| is_playing(p) && p.time() > 0.2);
        assert!(show.playback.is_helped() && !show.playback.has_pictures() && show.news == [News::Helped], "{:?}", show.news);
        end();
    }

    /// How a track is packed, its size, and how fast it is.
    type Said = (String, Option<(u32, u32)>, Option<u32>);

    fn said(show: &mut Show) -> Vec<Said> {
        let (began, mut known) = (Instant::now(), None);
        while !show.playback.is_studied() || known.is_none() {
            assert!(began.elapsed() < Duration::from_secs(30), "somebody should have looked into it by now");
            show.frame();
            known = show.playback.study();
        }
        let track = |track: &filminfo::Track| (track.codec.clone(), track.size, track.rate.map(|rate| rate.round() as u32).or(track.samples));
        known.unwrap().tracks.iter().map(track).collect()
    }

    #[test]
    fn films_say_what_is_in_them_when_somebody_asks() {
        if !ready() {
            return;
        }
        let dir = Folder::new("studied");
        let pictures = |codec: &str| (codec.to_string(), Some((96, 64)), Some(10));
        let sound = |codec: &str| (codec.to_string(), None, Some(48000));
        for origin in [packed(&dir, "하나.mp4", TINY, Level::Fast), Origin::File(dir.write("tiny.mp4", TINY))] {
            let mut show = Show::new(origin, None, false);
            show.until(is_playing);
            // Nobody has looked into it for nothing.
            assert!(show.playback.study.reading.is_none() && !show.playback.is_studied());
            let first = said(&mut show);
            assert!(first == [pictures("H.264"), ("AAC".to_string(), None, Some(16000))], "{first:?}");
            let known = show.playback.study().unwrap();
            assert!(known.format == "MP4" && known.modified.starts_with("20") && Rc::ptr_eq(&known, &show.playback.study().unwrap()), "{known:?}");
        }
        // Of these files only the kind is known here. Windows knows some of them, and ffmpeg all.
        if let Some(tool) = ffmpeg::find(None) {
            let tiny = dir.write("tiny.mp4", TINY);
            let make = |name: &str, video: &str, audio: &str| made_with(&tool, &tiny, &["-c:v", video, "-c:a", audio, "-ar", "48000"], &dir.0.join(name)).expect(name);
            for (name, format, is_helped) in [("one.ts", "MPEG-TS", false), ("two.ts", "MPEG-TS", true), ("box.flv", "Flash Video", true)] {
                let mut show = Show::new(Origin::File(make(name, "copy", "aac")), Some(tool.clone()), false);
                show.until(is_playing);
                if is_helped {
                    show.playback.let_help(true);
                    show.until(|p| p.helper().is_some() && is_playing(p));
                }
                let own = said(&mut show);
                assert!(own.len() == 2 && own.contains(&pictures("H.264")) && own.contains(&sound("AAC")), "{name} {is_helped}: {own:?}");
                assert_eq!((show.playback.study().unwrap().format.as_str(), show.playback.study.known.as_ref().unwrap().1), (format, if is_helped { Teller::Ffmpeg } else { Teller::Windows }));
            }
            // This one does not say how fast it is, and what Windows says about that is wrong.
            let mut show = Show::new(Origin::File(make("old.wmv", "wmv2", "wmav2")), None, false);
            show.until(is_playing);
            let own = said(&mut show);
            assert_eq!(own, [("WMV 8".to_string(), Some((96, 64)), None), sound("WMA")]);
        }
        end();
    }

    /// It does not matter who plays the film, or whether it is still packed.
    #[test]
    fn chapters_are_known_as_soon_as_somebody_asks() {
        if !ready() {
            return;
        }
        let dir = Folder::new("chapters");
        let film = crate::filminfo::tests::with_chapters(&[(2.25, "둘"), (0.5, "하나")]);
        let chapters = [(0.5, "하나"), (2.25, "둘")].map(|(start, title)| Chapter { start, title: title.into() });
        let tool = ffmpeg::find(None);
        let mut ways = vec![(Origin::File(dir.write("film.mp4", &film)), false), (packed(&dir, "하나.mp4", &film, Level::Fast), false), (packed(&dir, "둘.mp4", &film, Level::Store), false)];
        if tool.is_some() {
            ways.push((Origin::File(dir.write("film.mp4", &film)), true));
        }
        for (origin, is_helped) in ways {
            let mut show = Show::new(origin, tool.clone(), false);
            show.until(is_playing);
            assert!(show.playback.chapters().is_empty());
            if is_helped {
                show.playback.let_help(true);
                show.until(|p| p.helper().is_some() && is_playing(p));
            }
            assert_eq!((said(&mut show).len(), show.playback.is_helped()), (2, is_helped));
            assert_eq!((show.playback.study().unwrap().chapters, show.playback.chapters()), (2, &chapters[..]));
        }
        let mut show = Show::new(Origin::File(dir.write("plain.mp4", TINY)), None, false);
        show.until(is_playing);
        said(&mut show);
        assert!(show.playback.chapters().is_empty());
        drop(show);
        end();
    }

    #[test]
    fn what_cannot_be_played_says_why() {
        if !ready() {
            return;
        }
        let dir = Folder::new("unplayable");
        let text = b"This is not a film at all. ".repeat(500);
        let mut show = Show::new(packed(&dir, "글.mp4", &text, Level::Fast), None, false);
        show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Everything)));
        assert!(!show.playback.is_waiting() && !show.playback.has_pictures());
        // There is nothing that could be watched without it.
        show.playback.do_without();
        show.wait(30);
        assert_eq!(show.status(), "needs a tool for Everything");

        let mut show = Show::new(packed(&dir, "빈 파일.mp4", b"", Level::Fast), None, false);
        show.until(|p| matches!(p.status(), Status::Failed(_)));
        assert_eq!(show.status(), format!("failed: {}", EMPTY.get()));
        let mut show = Show::new(Origin::File(dir.0.join("없는 파일.mp4")), None, false);
        show.until(|p| matches!(p.status(), Status::Failed(_)));

        // ffmpeg does not know either what this is.
        if let Some(tool) = ffmpeg::find(None) {
            let mut show = Show::new(packed(&dir, "글.mkv", &text, Level::Fast), Some(tool), false);
            show.until(|p| matches!(p.status(), Status::Failed(_)));
            assert_eq!(show.status(), format!("failed: {}", UNKNOWN.get()));
        }

        // An archive that is damaged says so, and nobody is asked to get ffmpeg for that. Whatever comes before the damage can
        // be watched, if there is anything.
        let Origin::Item { info, .. } = packed(&dir, "tiny.mp4", TINY, Level::Fast) else { unreachable!() };
        let whole = std::fs::read(&info.path).unwrap();
        for from in [60, 6000] {
            let mut data = whole.clone();
            data[from..from + 4000].fill(0x55);
            let damaged = dir.write("damaged.zip", data);
            let info = Archive::open(&damaged, &OpenOptions::default()).unwrap().info.clone();
            let mut show = Show::new(Origin::Item { info, index: 0, password: None }, None, false);
            show.until(|p| matches!(p.status(), Status::Failed(_) | Status::NeedsTool(_)) || p.is_paused());
            let said = format!("{} {:?}", show.status(), show.news);
            assert!(said.contains("손상") && said.starts_with(if from == 60 { "failed" } else { "running" }), "{from}: {said}");
            // Again and again, if somebody wants that.
            if from == 6000 {
                show.news.clear();
                show.playback.play();
                show.until(|p| p.is_paused());
                assert!(show.news.len() == 1 && show.status() == "running", "{:?}", show.news);
            }
        }
        end();
    }

    /// The film, but nobody can find out any more what is written there.
    fn without(words: &[&[u8; 4]]) -> Vec<u8> {
        let mut data = TINY.to_vec();
        for word in words {
            let at = data.windows(4).position(|w| w == *word).unwrap();
            data[at..at + 4].copy_from_slice(b"xxxx");
        }
        data
    }

    #[test]
    fn silence_is_noticed() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("silent");
        // Windows does not see what kind of track this is, but ffmpeg does. Nobody can do anything with the second one.
        let quiet = packed(&dir, "소리.mp4", &without(&[b"soun"]), Level::Store);
        let silent = packed(&dir, "무성.mp4", &without(&[b"soun", b"mp4a"]), Level::Store);
        // Which films Windows plays without their sound depends on the computer.
        let open = |origin: &Origin, tool: Option<PathBuf>| {
            let mut show = Show::new(origin.clone(), tool, false);
            show.until(|p| p.next.is_some());
            show.playback.declared = Some(Some(Tracks { video: true, audio: true, ..Default::default() }));
            show
        };
        let mut show = open(&quiet, None);
        show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Sound)) && p.has_pictures());
        // It stands behind the question, and only goes on when somebody says so.
        assert!(show.rests_at() < 0.3 && !show.playback.is_running());
        show.playback.do_without();
        show.until(|p| is_playing(p) && p.time() > 0.2);
        assert!(show.news.is_empty());

        if let Some(tool) = ffmpeg::find(None) {
            for (origin, is_helped, news) in [(&quiet, true, News::Helped), (&silent, false, News::Says("이 동영상의 소리는 재생할 수 없습니다".into()))] {
                let mut show = open(origin, Some(tool.clone()));
                show.until(|p| is_playing(p) && p.time() > 0.4);
                assert_eq!((show.playback.is_helped(), show.news.clone()), (is_helped, vec![news]));
                assert_eq!(show.playback.films().next().unwrap().has_sound(), is_helped);
            }
        }
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn ffmpeg_helps_where_windows_does_not_know() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("helped");
        let tiny = dir.write("tiny.mp4", TINY);
        // Windows does not know this kind of box, or these pictures.
        let mut films = vec![made_with(&tool, &tiny, &["-c", "copy"], &dir.0.join("box.flv")).expect("every ffmpeg can do that")];
        films.extend(made_with(&tool, &tiny, &["-pix_fmt", "yuv420p10le", "-c:v", "libx264", "-c:a", "copy"], &dir.0.join("ten.mkv")));
        for (i, path) in films.iter().enumerate() {
            let name = path.file_name().unwrap().to_string_lossy();
            let origin = packed(&dir, &name, &std::fs::read(path).unwrap(), [Level::Fast, Level::Store][i % 2]);
            // As long as it is not there, somebody has to decide.
            let place = Arc::new(std::sync::Mutex::new(None));
            let own = place.clone();
            let mut show = Show::new(origin, None, false);
            show.playback.find = Arc::new(move || own.lock().unwrap().clone());
            show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Everything)));
            *place.lock().unwrap() = Some(tool.clone());
            show.playback.try_again();
            show.until(|p| is_playing(p) && p.time() > 0.3);
            assert_eq!((show.playback.is_helped(), show.news.clone()), (true, vec![News::Helped]), "{name}");
            assert!((show.playback.duration().unwrap() - 3.0).abs() < 0.3, "{name}: {:?}", show.playback.duration());
            assert_eq!((show.playback.picture_size(), show.playback.time() < 1.5), (Some((96, 64)), true), "{name}");

            // Every place that is not there any more is another beginning for ffmpeg. The old picture stays until then.
            show.playback.pause();
            bridge(&show).stop();
            show.playback.seek(0.5);
            show.playback.seek(1.75);
            assert!(show.playback.is_waiting() && show.playback.has_pictures());
            show.until(|p| !p.is_waiting());
            assert!((show.playback.time() - 1.75).abs() < 0.25, "{name}: {}", show.playback.time());
            assert!(show.playback.is_paused() && show.playback.now.as_ref().unwrap().begins > 0.7, "{name}");
            assert!(show.playback.ready().unwrap() > 0.5);
            show.playback.set_speed(2.0);
            show.playback.play();
            show.until(Playback::is_over);
            assert!((show.playback.time() - 3.0).abs() < 0.3 && show.has_ended());
            show.playback.play();
            show.until(|p| is_playing(p) && p.time() > 0.2);
            assert!(show.playback.time() < 1.5 && show.news.len() == 2, "{name}: {:?}", show.news);
        }
        end();
    }

    /// Only with ffmpeg on this computer, which makes them.
    #[test]
    fn older_films_begin_as_well() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("older");
        let tiny = dir.write("tiny.mp4", TINY);
        for (name, pictures, sound) in [("old.avi", "mpeg4", "pcm_s16le"), ("old.wmv", "wmv2", "wmav2")] {
            let path = made_with(&tool, &tiny, &["-c:v", pictures, "-c:a", sound], &dir.0.join(name)).unwrap();
            // Windows shows the first picture of these, and waits for somebody to take it. The same goes for every other place.
            let mut show = Show::new(Origin::File(path), None, false);
            show.until(|p| is_playing(p) && p.time() > 0.2);
            show.playback.pause();
            show.playback.seek(1.5);
            show.playback.play();
            show.until(|p| is_playing(p) && p.time() > 1.7);
            show.playback.pause();
            show.playback.seek(0.5);
            show.until(|p| !p.is_waiting());
            show.wait(50);
            show.playback.play();
            show.until(|p| is_playing(p) && p.time() > 0.7);
            assert!(show.playback.time() < 1.4 && show.news.is_empty(), "{name}: {} {:?}", show.playback.time(), show.news);
        }
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn whoever_wants_ffmpeg_gets_it() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("wished");
        let origin = Origin::File(dir.write("tiny.mp4", TINY));
        // Says where it was each time, or nothing if that took too long: the film goes on until the other one is there.
        let change = || {
            let mut show = Show::new(origin.clone(), Some(tool.clone()), false);
            show.until(|p| is_playing(p) && p.time() > 0.4);
            assert!(!show.playback.is_helped());
            show.playback.let_help(true);
            assert!(show.playback.is_helped() && show.playback.need() == Need::Wish);
            show.until(|p| p.now.as_ref().is_some_and(|now| now.bridge.is_some()) && is_playing(p) || p.is_over());
            let time = Some(show.playback.time()).filter(|time| *time < 1.6)?;
            show.until(|p| p.time() > time + 0.2);
            // And back again.
            show.playback.let_help(false);
            show.until(|p| p.now.as_ref().is_some_and(|now| now.bridge.is_none()) && is_playing(p) || p.is_over());
            let after = Some(show.playback.time()).filter(|after| *after < time + 1.2)?;
            assert_eq!((show.playback.is_helped(), show.news.as_slice()), (false, &[News::Helped][..]));
            Some((time, after))
        };
        // Other tests may keep the computer busy at one moment, but not each time.
        let (time, after) = (0..5).find_map(|_| change()).expect("it always takes too long");
        assert!(time > 0.3 && after >= time, "{after} after {time}");

        // Without it, everything stays as it was after the question.
        let mut show = Show::new(origin, None, false);
        show.until(|p| is_playing(p) && p.time() > 0.2);
        show.playback.let_help(true);
        show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Wish)));
        show.playback.seek(1.0);
        show.playback.do_without();
        show.until(|p| is_playing(p) && p.time() > 1.1);
        assert!(show.playback.time() < 2.0);
        end();
    }

    /// Only with ffmpeg on this computer, which makes it. Windows plays the first two tracks of it, and not the third one.
    #[test]
    fn another_track_is_heard_at_the_same_place() {
        let (true, true, Some(tool)) = (ready(), media::has_speakers(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("sounds");
        let tiny = dir.write("tiny.mp4", TINY);
        let quiet = ["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-map", "0:v", "-map", "1:a", "-map", "1:a", "-map", "1:a", "-c:v", "libx264", "-vf", "tpad=stop_mode=clone:stop_duration=17"];
        let names = ["-metadata:s:a:0", "language=kor", "-metadata:s:a:1", "language=eng", "-metadata:s:a:2", "language=jpn", "-metadata:s:a:1", "title=Director"];
        let packed = ["-c:a:0", "aac", "-c:a:1", "aac", "-c:a:2", "libvorbis", "-t", "20"];
        let Some(path) = made_with(&tool, &tiny, &[&quiet[..], &names, &packed].concat(), &dir.0.join("three.mkv")) else { return };
        let origin = Origin::File(path);
        let own = |p: &Playback| p.now.as_ref().and_then(|now| now.film.as_ref()).and_then(Film::sound);
        let is_helped = |p: &Playback| p.now.as_ref().is_some_and(|now| now.bridge.is_some());

        let mut show = Show::new(origin.clone(), None, false);
        show.until(|p| is_playing(p) && p.time() > 0.3);
        show.until(|p| p.study.own.is_some() || p.study.reading.is_none());
        let is_told = |sounds: &[Track]| sounds.iter().map(|s| (s.language.clone(), s.codec.clone(), s.channels)).collect::<Vec<_>>();
        let sounds = show.playback.sounds();
        assert_eq!(is_told(&sounds).iter().map(|(_, codec, channels)| (codec.as_str(), *channels)).collect::<Vec<_>>(), [("AAC", Some(2)), ("AAC", Some(2)), ("Vorbis", Some(2))]);
        // As soon as somebody has looked into the file, its titles are known as well.
        said(&mut show);
        assert_eq!(show.playback.sounds().iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["", "Director", ""]);
        assert_eq!((show.playback.sound(), own(&show.playback)), (Some(0), Some(0)));

        // Windows does it by itself, while the film goes on.
        let (first, before) = (show.playback.now.as_ref().unwrap().opened, show.playback.time());
        show.playback.choose_sound(1);
        assert_eq!((show.playback.sound(), own(&show.playback), show.playback.is_paused()), (Some(1), Some(1), false));
        show.until(|p| is_playing(p) && p.time() > before + 0.3);
        assert!(show.playback.time() < before + 3.0 && show.playback.now.as_ref().unwrap().opened == first);
        // It stands still if it did so before, and going somewhere else does not change what is heard.
        show.playback.pause();
        show.playback.seek(5.0);
        show.rests_at();
        show.playback.choose_sound(0);
        assert!((show.rests_at() - 5.0).abs() < 0.1 && show.playback.is_paused() && own(&show.playback) == Some(0));
        show.playback.choose_sound(1);
        // Another film in the same place, as after the headphones were pulled out.
        show.playback.next = Some(show.playback.direct(6.0));
        show.until(|p| p.next.is_none());
        assert!((show.rests_at() - 6.0).abs() < 0.1 && own(&show.playback) == Some(1) && show.playback.now.as_ref().unwrap().opened != first);

        // What Windows does not know takes ffmpeg. Without it, everything stays as it was.
        show.playback.choose_sound(9);
        assert_eq!(show.playback.sound(), Some(1));
        show.playback.choose_sound(2);
        show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Track)));
        show.playback.do_without();
        assert_eq!((show.playback.sound(), own(&show.playback), show.playback.is_paused()), (Some(1), Some(1), true));
        assert!((show.rests_at() - 6.0).abs() < 0.1 && show.news.is_empty(), "{:?}", show.news);

        // As soon as it is there, it plays that track, and nothing else has changed.
        show.playback.find = Arc::new(move || Some(tool.clone()));
        show.playback.choose_sound(2);
        assert_eq!(show.playback.sound(), Some(2));
        show.until(|p| is_helped(p) && !p.is_waiting());
        assert!((show.rests_at() - 6.0).abs() < 0.25 && show.playback.is_paused() && show.playback.need() == Need::Track, "{}", show.playback.time());
        assert_eq!((show.playback.sound(), show.news.clone(), show.playback.sounds().len()), (Some(2), vec![News::Helped], 3));
        show.playback.play();
        show.until(|p| is_playing(p) && p.time() > 6.4);
        // And back to one that does not need it.
        show.playback.choose_sound(0);
        show.until(|p| !is_helped(p) && is_playing(p));
        assert!((6.2..9.0).contains(&show.playback.time()) && own(&show.playback) == Some(0) && !show.playback.is_helped(), "{}", show.playback.time());

        // Whoever wants ffmpeg anyway goes on with the same track there, and gets every other one from it.
        show.playback.choose_sound(1);
        show.playback.let_help(true);
        show.until(|p| is_helped(p) && is_playing(p));
        assert_eq!((show.playback.sound(), show.playback.need()), (Some(1), Need::Wish));
        let (time, last) = (show.playback.time(), show.playback.now.as_ref().unwrap().opened);
        show.news.clear();
        show.playback.choose_sound(0);
        show.until(|p| p.next.is_none() && is_playing(p));
        assert!(is_helped(&show.playback) && show.playback.now.as_ref().unwrap().opened != last && show.playback.sound() == Some(0));
        assert!((time - 0.3..time + 3.0).contains(&show.playback.time()) && show.news.is_empty(), "{} after {time}: {:?}", show.playback.time(), show.news);
        show.playback.let_help(false);
        show.until(|p| !is_helped(p) && is_playing(p));
        assert_eq!(own(&show.playback), Some(0));

        // A film with one track has nothing to choose from, and nobody looks into it for that.
        let mut show = Show::new(Origin::File(dir.write("one.mp4", TINY)), None, false);
        show.until(is_playing);
        assert!(show.playback.sounds().is_empty() && show.playback.study.reading.is_none());
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn ffmpeg_can_be_wished_for_at_the_end() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("wished-late");
        let origin = Origin::File(dir.write("tiny.mp4", TINY));
        let is_there = |p: &Playback| p.now.as_ref().is_some_and(|now| now.bridge.is_some());
        // It has been over for a while, or stands still right before that.
        for place in [None, Some(2.7)] {
            let mut show = Show::new(origin.clone(), Some(tool.clone()), false);
            show.until(is_playing);
            if let Some(place) = place {
                show.playback.pause();
                show.playback.seek(place);
                assert!(show.rests_at() > 2.5);
            } else {
                show.playback.seek(99.0);
                show.until(Playback::is_over);
            }
            show.news.clear();
            show.playback.let_help(true);
            let from = show.playback.time();
            assert!((1.8..2.2).contains(&from) && !show.playback.is_over(), "{place:?}: {from}");
            show.until(is_there);
            assert!(show.playback.is_helped() && show.news[0] == News::Helped, "{place:?}: {:?}", show.news);
            assert_eq!(show.playback.is_paused() && !show.playback.is_over(), place.is_some(), "{place:?}");
            show.playback.play();
            show.until(Playback::is_over);
            assert_eq!(show.news, [News::Helped, News::Ended], "{place:?}");
        }

        // It comes to its end while ffmpeg is still being looked for. That stays so, and it can be watched again.
        let mut show = Show::new(origin.clone(), None, false);
        let is_allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (own, found) = (is_allowed.clone(), tool.clone());
        show.playback.find = Arc::new(move || {
            while !own.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Some(found.clone())
        });
        show.until(|p| is_playing(p) && p.time() > 0.2);
        show.playback.let_help(true);
        show.until(Playback::is_over);
        is_allowed.store(true, std::sync::atomic::Ordering::Release);
        show.until(is_there);
        assert_eq!((show.news.as_slice(), show.playback.is_over()), (&[News::Ended, News::Helped][..], true));
        show.playback.play();
        show.until(|p| is_playing(p) && (0.2..1.5).contains(&p.time()));

        // If there is no ffmpeg, it goes on from there without it.
        let mut show = Show::new(origin, None, false);
        show.until(is_playing);
        show.playback.seek(99.0);
        show.until(Playback::is_over);
        show.playback.let_help(true);
        show.until(|p| matches!(p.status(), Status::NeedsTool(Need::Wish)));
        show.news.clear();
        show.playback.do_without();
        show.until(Playback::is_over);
        assert_eq!(show.news, [News::Ended]);
        end();
    }

    /// Whoever goes to another place in the very moment in which the film ends gets there.
    #[test]
    fn an_end_that_is_told_too_late_does_not_count() {
        if !ready() {
            return;
        }
        let dir = Folder::new("late-end");
        let origin = Origin::File(dir.write("tiny.mp4", TINY));
        let film = |show: &Show, what: fn(&Film) -> bool| show.playback.now.as_ref().and_then(|now| now.film.as_ref()).is_some_and(what);
        let goes_on = |show: &mut Show, from: f64, how: &str| {
            show.until(|p| p.is_over() || is_playing(p) && p.time() > from + 0.2);
            assert!(!show.playback.is_over() && show.playback.time() < from + 1.5 && show.news.is_empty(), "{how}: {} {:?}", show.playback.time(), show.news);
        };
        // It has told so, but nobody has heard it yet.
        let mut show = Show::new(origin.clone(), None, false);
        show.until(is_playing);
        show.playback.seek(2.5);
        show.until(is_playing);
        let began = Instant::now();
        while !film(&show, has_told_the_end) {
            assert!(began.elapsed() < Duration::from_secs(30), "it does not end");
            std::thread::sleep(Duration::from_millis(2));
        }
        show.playback.seek(0.5);
        goes_on(&mut show, 0.5, "before");

        // It only tells so when it is on its way already, or when it has just arrived.
        for is_there in [false, true] {
            let mut show = Show::new(origin.clone(), None, false);
            show.until(is_playing);
            show.playback.seek(0.5);
            if is_there {
                show.until(is_playing);
            }
            tell_the_end(show.playback.films().next().unwrap());
            goes_on(&mut show, 0.5, if is_there { "after" } else { "meanwhile" });
            // The real one still counts, once.
            show.playback.seek(99.0);
            show.until(Playback::is_over);
            show.wait(50);
            assert!(show.news == [News::Ended] && Some(show.playback.time()) == show.playback.duration(), "{:?}", show.news);
        }
        end();
    }

    #[test]
    fn astra_doc_unknown_length() {
        assert!(ready());
        let dir = Folder::new("review-length");
        let src = dir.write("tiny.mp4", TINY);
        let ff = ffmpeg::find(None).expect("FFmpeg 필요");
        let mut last = Vec::new();
        for live in ["0", "1"] {
            let dest = dir.0.join(format!("test-{live}.mkv"));
            let args = ["-an", "-c:v", "ffv1", "-live", live];
            let file = made_with(&ff, &src, &args, &dest).unwrap();
            let about = ffmpeg::look_into(&ff, &Input::File(file.clone())).unwrap();
            assert_eq!(about.duration.is_none(), live == "1");
            let mut show = Show::new(Origin::File(file), Some(ff.clone()), false);
            show.until(is_playing);
            show.until(|p| p.is_over());
            assert!(show.news.contains(&News::Helped));
            last.push(show.playback.now.as_ref().unwrap().time());
        }
        end();
        assert!(last.iter().all(|&t| t >= 2.8), "{last:?}");
    }

    #[test]
    fn astra_doc_switch_same_source() {
        assert!(ready());
        let dir = Folder::new("review-switch");
        let ff = ffmpeg::find(None).expect("FFmpeg 필요");
        let movie = dir.write("sample.mp4", TINY);
        let args = ["-an", "-vf", "scale=192:128", "-c:v", "libx264"];
        let other = made_with(&ff, &movie, &args, &dir.0.join("other.mp4")).unwrap();
        let mut show = Show::new(Origin::File(movie.clone()), Some(ff), false);
        show.until(|p| is_playing(p) && p.time() > 0.2);
        show.playback.pause();
        show.rests_at();
        // It may even be over by now on a computer that has a lot to do, and nothing comes after that.
        show.playback.seek(1.0);
        show.rests_at();
        let before = show.playback.picture_size();
        assert_eq!(before, Some((96, 64)));
        std::fs::rename(other, &movie).unwrap();

        show.playback.let_help(true);
        show.until(|p| !p.is_waiting() && p.now.as_ref().is_some_and(|n| n.bridge.is_some()));
        let after = show.playback.picture_size();
        assert!(show.news.contains(&News::Helped));
        show.playback.let_help(false);
        show.until(|p| !p.is_waiting() && !p.is_helped());
        let back = show.playback.picture_size();
        drop(show);
        end();
        assert_eq!((after, back), (before, before));
    }

    /// A film that only ffmpeg knows, three seconds long.
    fn strange(tool: &Path, dir: &Folder, more: &[&str]) -> PathBuf {
        let tiny = dir.write("tiny.mp4", TINY);
        made_with(tool, &tiny, &[&["-an", "-c:v", "ffv1"], more].concat(), &dir.0.join(format!("strange{}.mkv", more.concat()))).unwrap()
    }

    /// What ffmpeg has made of the film that can be seen.
    #[track_caller]
    fn bridge(show: &Show) -> &Bridge {
        show.playback.now.as_ref().and_then(|now| now.bridge.as_ref()).expect("ffmpeg should help")
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn what_ffmpeg_has_made_already_is_used_again() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("made-already");
        let mut show = Show::new(Origin::File(strange(&tool, &dir, &[])), Some(tool.clone()), false);
        show.until(|p| is_playing(p) && p.time() > 0.15 && p.now.as_ref().unwrap().bridge.as_ref().unwrap().is_whole());
        show.playback.pause();
        // Whether it is still the same one.
        let own = |show: &Show| show.playback.now.as_ref().unwrap().opened;
        let first = own(&show);
        // Forwards, backwards, to the very beginning, and to many places in a moment, of which the last one counts.
        for places in [&[1.75][..], &[0.5], &[0.0], &[1.0, 0.2, 1.9, 1.2]] {
            for place in places {
                show.playback.seek(*place);
                assert!(show.playback.wanted.is_none() && show.playback.next.is_none(), "{place}");
            }
            // ffmpeg hears that it is sent to the last one. Until then it only stands at the first one for a moment, although the clock
            // says already where it is going to be. On a computer that has a lot to do, that moment can be a long one.
            show.until(|p| p.now.as_ref().and_then(|now| now.bridge.as_ref()).is_some_and(|bridge| !has_to_wait(bridge)));
            let time = show.rests_at();
            assert!((time - places[places.len() - 1]).abs() < 0.05 && own(&show) == first, "{places:?}: {time}");
            assert!(show.playback.is_paused() && show.playback.has_pictures() && !is_stopped(bridge(&show)));
        }
        // It goes on from there until the end, and from the beginning again.
        show.playback.play();
        show.until(|p| p.time() > 1.4);
        show.until(Playback::is_over);
        show.playback.play();
        show.until(|p| is_playing(p) && p.time() > 0.2);
        assert!(show.playback.time() < 1.5 && own(&show) == first, "{}", show.playback.time());
        assert_eq!(show.news, [News::Helped, News::Ended]);
        // The same as soon as it is over, because somebody goes back a little.
        show.until(Playback::is_over);
        show.playback.seek(1.0);
        show.until(|p| is_playing(p) && p.time() > 1.1);
        assert!(show.playback.time() < 2.5 && own(&show) == first && !show.playback.is_over());

        // Whoever leaves what is there and comes back in the same moment finds ffmpeg still at work.
        show.playback.pause();
        is_still_made(bridge(&show));
        show.playback.seek(1.9);
        assert!(show.playback.wanted.is_some() && show.playback.is_waiting() && !is_stopped(bridge(&show)));
        show.playback.seek(0.5);
        assert!(show.playback.wanted.is_none() && show.playback.back.is_none() && !is_stopped(bridge(&show)));
        assert!((show.rests_at() - 0.5).abs() < 0.05 && own(&show) == first);
        // Whoever stays there gets another beginning.
        show.playback.seek(1.9);
        show.until(|p| p.next.is_some());
        assert!(is_stopped(bridge(&show)) && own(&show) == first);
        show.until(|p| !p.is_waiting());
        assert!((show.playback.time() - 1.9).abs() < 0.25 && own(&show) != first && !is_stopped(bridge(&show)), "{}", show.playback.time());
        // What came before that is not there any more.
        let second = own(&show);
        assert!(show.playback.now.as_ref().unwrap().begins > 0.7);
        show.playback.seek(0.2);
        assert!(show.playback.wanted.is_some());
        show.until(|p| !p.is_waiting());
        assert!((show.playback.time() - 0.2).abs() < 0.25 && own(&show) != second);
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn nobody_is_sent_to_what_has_gone_away() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("gone-away");
        let tiny = dir.write("tiny.mp4", TINY);
        // Forty seconds of noise, about a megabyte each. Every tenth of them has a picture that needs no others.
        let noise = "loop=loop=-1:size=30,trim=end_frame=400,setpts=N/10/TB,scale=320:240,noise=alls=100:allf=t";
        let how = ["-an", "-vf", noise, "-c:v", "libx264", "-preset", "ultrafast", "-qp", "15", "-g", "100", "-sc_threshold", "0"];
        let Some(path) = made_with(&tool, &tiny, &how, &dir.0.join("noise.flv")) else { return };
        let size = std::fs::metadata(&path).unwrap().len();
        assert!((30 << 20..46 << 20).contains(&size), "{size}");
        let mut show = Show::new(Origin::File(path), Some(tool), false);
        show.until(|p| is_playing(p) && p.now.as_ref().unwrap().bridge.as_ref().unwrap().is_whole());
        show.playback.pause();
        let own = |show: &Show| show.playback.now.as_ref().unwrap().opened;
        let first = own(&show);
        show.playback.seek(36.0);
        assert!((show.rests_at() - 36.0).abs() < 0.05 && own(&show) == first);
        // Back as far as that is possible at once, and Windows finds everything on its way.
        let mut reached = Vec::new();
        for tenths in (0..36).rev().map(|i| i * 10 + 3) {
            let place = tenths as f64 / 10.0;
            show.playback.seek(place);
            if show.playback.wanted.is_some() {
                break;
            }
            assert!((show.rests_at() - place).abs() < 0.05 && own(&show) == first && show.playback.next.is_none(), "{place}");
            reached.push(place);
        }
        // The next one is still there, but not what its pictures are drawn from. That is another beginning.
        show.until(|p| !p.is_waiting());
        assert!(own(&show) != first && reached.len() > 3 && reached[reached.len() - 1] > 30.0, "{reached:?}");
        assert_eq!(show.news, [News::Helped]);
        end();
    }

    /// What ffmpeg needs for pictures that say which one they are, 128 × 64.
    pub fn numbers(rate: &str, seconds: u32) -> String {
        format!("color=black:s=128x64:r={rate}:d={seconds},format=yuv420p,geq=lum='if(bitand(N,pow(2,floor(X/16))),235,16)':cb=128:cr=128")
    }

    /// Which one of them this is. `step` bytes belong to each point.
    pub fn number_of(data: &[u8], step: usize) -> i32 {
        (0..8).filter(|bit| data[(32 * 128 + bit * 16 + 8) * step] > 128).map(|bit| 1 << bit).sum()
    }

    /// The first picture that ffmpeg has for whoever cuts the film exactly at this time.
    pub fn first_of_cut(tool: &Path, film: &Path, from: f64) -> i32 {
        let mut command = std::process::Command::new(tool);
        command.args(["-loglevel", "error", "-ss", &format!("{from:.6}"), "-i"]).arg(film);
        let made = command.args(["-map", "0:v:0", "-frames:v", "1", "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"]).output().unwrap();
        assert_eq!(made.stdout.len(), 128 * 64, "{}", String::from_utf8_lossy(&made.stderr));
        number_of(&made.stdout, 1)
    }

    impl Show {
        /// What can be seen, once there is nothing on its way any more.
        #[track_caller]
        fn number(&mut self) -> i32 {
            self.until(|p| !p.is_waiting() && !p.films().any(Film::needs_frames));
            number_of(&self.playback.picture().unwrap().data, 4)
        }

        /// Goes to the picture beside this one.
        #[track_caller]
        fn turn(&mut self, forward: bool) -> i32 {
            let time = self.playback.picture_beside(forward).expect("there should be another one");
            assert!(self.playback.seek_exactly(time, 0.04));
            self.number()
        }
    }

    /// Only with ffmpeg on this computer. Files say in many ways when their first picture is shown, and Windows does not follow all of them.
    #[test]
    fn pictures_are_shown_when_ffmpeg_shows_them() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("clocks");
        let tiny = dir.write("tiny.mp4", TINY);
        let numbers = numbers("30", 4);
        let own = |bf: &str| {
            let how = ["-f", "lavfi", "-i", &numbers, "-map", "1:v", "-map", "0:a", "-c:v", "libx264", "-g", "30", "-bf", bf, "-c:a", "aac"];
            made_with(&tool, &tiny, &how, &dir.0.join(format!("own{bf}.mp4")))
        };
        let (Some(plain), Some(turned)) = (own("0"), own("3")) else { return };
        let text = turned.to_string_lossy().into_owned();
        let from = |film: &Path, name: &str, how: &[&str]| made_with(&tool, film, &[how, &["-c", "copy"]].concat(), &dir.0.join(name)).unwrap();
        let cut_from = |film: &Path, name: &str| {
            let out = dir.0.join(name);
            let status = std::process::Command::new(&tool)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-ss", "1.5", "-i"])
                .arg(film)
                .args(["-c", "copy"])
                .arg(&out)
                .status()
                .unwrap();
            assert!(status.success(), "{name}");
            out
        };
        let late = ["-itsoffset", "0.5", "-i", &text, "-map", "1:v"];
        let films = [
            // Begins between two pictures that can be drawn alone, with and without others that are drawn from later ones.
            (from(&turned, "cut.mp4", &["-ss", "1.5"]), true),
            (from(&plain, "plain-cut.mp4", &["-ss", "1.5"]), true),
            (cut_from(&turned, "input-cut.mp4"), true),
            // There is nothing to be seen for a while, with and without sound until then.
            (from(&turned, "late.mp4", &[&late[..], &["-map", "0:a"]].concat()), true),
            (from(&turned, "late-mute.mp4", &late), true),
            // Without such a list, and with a delay that is less than zero.
            (from(&turned, "no-list.mp4", &["-use_editlist", "0"]), true),
            (from(&turned, "no-list-mute.mp4", &["-an", "-use_editlist", "0"]), true),
            (from(&turned, "below-zero.mp4", &["-movflags", "negative_cts_offsets"]), true),
            // These come in pieces, and nobody says where the pictures are. Their clock is right nevertheless.
            (from(&turned, "pieces.mp4", &["-movflags", "frag_keyframe+delay_moov"]), false),
            (from(&turned, "pieces-no-list.mp4", &["-movflags", "frag_keyframe+empty_moov"]), false),
            // Another kind of file.
            (from(&turned, "other.mkv", &[]), false),
        ];
        // The sound-only intro of late.mp4 remains reachable when seeking before its first picture.
        let mut show = Show::new(Origin::File(films[3].0.clone()), None, false);
        show.until(is_playing);
        show.playback.pause();
        assert!(show.playback.knows_pictures());
        assert!(show.playback.seek_exactly(0.2, 1.0 / 30.0));
        assert!((show.playback.time() - 0.2).abs() < 0.05, "{}", show.playback.time());
        drop(show);
        for (path, is_known) in films {
            let mut show = Show::new(Origin::File(path.clone()), None, false);
            show.until(is_playing);
            show.playback.pause();
            assert_eq!(show.playback.knows_pictures(), is_known, "{path:?}");
            // Never at the edge of a picture, where files with rounded times may go either way. And not right behind one that can be drawn
            // alone, every second: without a list, ffmpeg itself goes to a wrong one there.
            for time in [1.51, 2.21] {
                assert!(show.playback.seek_exactly(time, 1.0 / 30.0));
                let begin = show.playback.picture_begins().unwrap_or(time - 0.02);
                assert_eq!(show.number(), first_of_cut(&tool, &path, begin), "{path:?} at {time}");
            }
            if is_known {
                let number = show.number();
                assert_eq!([show.turn(true), show.turn(true), show.turn(false), show.turn(false)], [1, 2, 1, 0].map(|more| number + more), "{path:?}");
                show.playback.seek_exactly(99.0, 1.0 / 30.0);
                assert_eq!((show.number(), show.playback.picture_beside(true)), (119, None), "{path:?}");
            }
        }
        end();
    }

    /// Only with ffmpeg on this computer. One second is fast, and the others are slow.
    #[test]
    fn pictures_that_stay_for_different_times_come_one_by_one() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("uneven");
        let tiny = dir.write("tiny.mp4", TINY);
        for bf in ["0", "3"] {
            let numbers = format!("{},select='lt(n,60)+not(mod(n,6))'", numbers("60", 5));
            let how = ["-f", "lavfi", "-i", &numbers, "-map", "1:v", "-fps_mode", "vfr", "-c:v", "libx264", "-bf", bf];
            let Some(path) = made_with(&tool, &tiny, &how, &dir.0.join(format!("{bf}.mp4"))) else { return };
            let mut show = Show::new(Origin::File(path.clone()), None, bf == "3");
            show.until(is_playing);
            show.playback.pause();
            // The numbers of the slow ones do not fit into eight bits after 255.
            for (time, there, back) in [
                (0.2, vec![12, 13, 14, 15, 16], vec![15, 14, 13, 12, 11]),
                (2.0, vec![120, 126, 132, 138], vec![132, 126, 120, 114]),
                (0.95, vec![57, 58, 59, 60, 66, 72], vec![66, 60, 59, 58]),
            ] {
                assert!(show.playback.seek_exactly(time, 0.05));
                let mut seen = vec![show.number()];
                seen.extend((1..there.len()).map(|_| show.turn(true)));
                assert_eq!(seen, there, "{bf}");
                assert_eq!(back.iter().map(|_| show.turn(false)).collect::<Vec<_>>(), back, "{bf}");
                assert_eq!(first_of_cut(&tool, &path, show.playback.time()), back[back.len() - 1], "{bf}");
            }
            show.playback.seek_exactly(99.0, 0.05);
            assert_eq!((show.number(), show.playback.picture_beside(true)), (294 % 256, None), "{bf}");
            assert!((show.playback.time() - 4.9).abs() < 0.001, "{}", show.playback.time());
        }
        end();
    }

    /// Only with ffmpeg on this computer. What it makes out of a film has the same clock.
    #[test]
    fn pictures_stay_where_they_are_when_ffmpeg_helps() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("helped-clocks");
        let tiny = dir.write("tiny.mp4", TINY);
        for bf in ["0", "3"] {
            let how = ["-f", "lavfi", "-i", &numbers("30", 4), "-map", "1:v", "-map", "0:a", "-c:v", "libx264", "-g", "30", "-bf", bf, "-c:a", "aac"];
            let Some(path) = made_with(&tool, &tiny, &how, &dir.0.join(format!("{bf}.mp4"))) else { return };
            let mut show = Show::new(Origin::File(path), Some(tool.clone()), false);
            show.until(is_playing);
            show.playback.pause();
            show.playback.seek_exactly(1.0, 0.04);
            assert_eq!(show.number(), 30);
            show.playback.let_help(true);
            show.until(|p| p.now.as_ref().is_some_and(|now| now.bridge.as_ref().is_some_and(Bridge::is_whole)) && !p.is_waiting());
            for time in [2.0, 1.5] {
                assert!(show.playback.seek_exactly(time, 0.04));
                let number = (time * 30.0) as i32;
                assert_eq!([show.number(), show.turn(true), show.turn(true), show.turn(false)], [0, 1, 2, 1].map(|more| number + more), "{bf} at {time}");
            }
        }
        end();
    }

    /// Only with ffmpeg on this computer, which makes a film whose pictures say which one they are.
    #[test]
    fn every_little_step_leads_to_the_next_picture() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("steps");
        let tiny = dir.write("tiny.mp4", TINY);
        let number = |show: &mut Show| show.number();
        for (rate, fps, is_drawn) in [("30", 30.0, false), ("30000/1001", 30000.0 / 1001.0, true), ("24000/1001", 24000.0 / 1001.0, false)] {
            let numbers = numbers(rate, 3);
            let how = ["-f", "lavfi", "-i", &numbers, "-map", "1:v", "-c:v", "libx264", "-g", "30", "-bf", "0"];
            let Some(path) = made_with(&tool, &tiny, &how, &dir.0.join(format!("{}.mp4", fps as u32))) else { continue };
            let mut show = Show::new(Origin::File(path), None, is_drawn);
            show.until(is_playing);
            show.playback.pause();
            // Known at once, although nobody has looked into the file before.
            assert!((show.playback.frame_rate().unwrap() - fps).abs() < 0.01, "{rate}: {:?}", show.playback.frame_rate());
            let (frame, last) = (1.0 / fps, (show.playback.duration().unwrap() * fps).round() as i32 - 1);
            assert!(show.playback.seek_exactly(20.0 * frame, frame));
            assert_eq!(number(&mut show), 20, "{rate}");
            for at in (21..45).chain((10..44).rev()) {
                let step = if at > number(&mut show) { frame } else { -frame };
                assert!(show.playback.seek_exactly(show.playback.time() + step, frame));
                assert_eq!(number(&mut show), at, "{rate}");
                // Nothing adds up on the way.
                assert!((show.playback.time() - at as f64 * frame).abs() < 1e-6 && show.playback.is_paused(), "{rate}: {} at {at}", show.playback.time());
            }
            // Many of them in a moment, as from a key that is held down.
            for _ in 0..15 {
                assert!(show.playback.seek_exactly(show.playback.time() + frame, frame));
                show.frame();
            }
            assert_eq!(number(&mut show), 25, "{rate}");
            // The last picture of all is no end.
            assert!(show.playback.seek_exactly(99.0, frame));
            assert_eq!(number(&mut show), last, "{rate}");
            assert!(!show.playback.is_over() && show.news.is_empty(), "{rate}: {:?}", show.news);
            show.playback.play();
            show.until(Playback::is_over);
            assert_eq!(show.news, [News::Ended], "{rate}");
        }
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn little_steps_are_possible_with_ffmpeg_as_well() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("helped-steps");
        let mut show = Show::new(Origin::File(strange(&tool, &dir, &[])), Some(tool.clone()), false);
        show.until(|p| is_playing(p) && p.now.as_ref().unwrap().bridge.as_ref().unwrap().is_whole());
        show.playback.pause();
        let frame = 1.0 / show.playback.frame_rate().unwrap();
        assert!((frame - 0.1).abs() < 0.001);
        assert!(show.playback.seek_exactly(1.0, frame));
        // Windows does not always know about the last piece, see `seek_exactly`. Then it says so, and stays where it is.
        let known = show.playback.now.as_ref().and_then(|now| now.film.as_ref()?.duration()).unwrap_or(f64::MAX);
        assert!(known > 1.9, "{known}");
        for at in 11..=25 {
            if at as f64 / 10.0 > known + 0.05 {
                let time = show.playback.time();
                assert!(!show.playback.seek_exactly(time + frame, frame), "{at} of {known}");
                assert!(show.rests_at() == time && (time - (at - 1) as f64 / 10.0).abs() < 0.001, "{time} at {at} of {known}");
                break;
            }
            assert!(show.playback.seek_exactly(show.playback.time() + frame, frame), "{at}: {:?}", show.news);
            show.rests_at();
            assert!((show.playback.time() - at as f64 / 10.0).abs() < 0.001, "{} at {at}", show.playback.time());
        }
        // Without what is there already, ffmpeg cannot begin so late, and it stays there instead of going back.
        show.playback.next = Some(Reel::new(None, None, 2.5));
        assert!(!show.playback.seek_exactly(2.6, frame));
        end();
    }

    /// Whoever wants to go somewhere gets there, also if the player has given up.
    #[test]
    fn a_player_that_does_not_go_there_is_replaced() {
        if !ready() {
            return;
        }
        let dir = Folder::new("stubborn");
        let mut films = vec![(Origin::File(dir.write("tiny.mp4", TINY)), None)];
        // With ffmpeg, only on computers that have it.
        films.extend(ffmpeg::find(None).map(|tool| (Origin::File(strange(&tool, &dir, &[])), Some(tool))));
        for (origin, tool) in films {
            let mut show = Show::new(origin, tool, false);
            show.until(|p| is_playing(p) && p.time() > 0.15);
            show.playback.pause();
            let news = show.news.clone();
            break_down(show.playback.now.as_ref().unwrap().film.as_ref().unwrap());
            show.playback.seek(1.5);
            // The place is not lost.
            assert!(show.playback.wanted.is_some() && show.playback.time() == 1.5);
            show.until(|p| p.next.is_some());
            let time = show.rests_at();
            assert!((time - 1.5).abs() < 0.25 && show.playback.has_pictures() && show.playback.is_paused(), "{time}");
            assert_eq!(show.news, news);
        }
        end();
    }

    /// As if the header of the film had said this.
    fn declares(show: &mut Show, tracks: Tracks) {
        show.until(|p| p.next.is_some());
        (show.playback.declared, show.playback.tracks) = (None, Some(Task::start(Waker::none(), move || Some(tracks))));
    }

    const FORETOLD: Tracks = Tracks { video: true, audio: true, subtitles: false, unsupported_audio: true };

    #[track_caller]
    fn until_a_question(show: &mut Show, need: Need) {
        // Nobody is asked anything else before that.
        show.until(|p| match p.status() {
            Status::NeedsTool(asked) => {
                assert_eq!(asked, need);
                true
            }
            _ => false,
        });
    }

    #[test]
    fn what_windows_does_counts_more_than_what_the_file_says() {
        if !ready() || !media::has_speakers() {
            return;
        }
        let dir = Folder::new("foretold");
        // This computer knows more than others, whether or not ffmpeg is there, and whenever that is known.
        let tools = [None].into_iter().chain(ffmpeg::find(None).map(Some));
        for (tool, is_late) in tools.flat_map(|tool| [(tool.clone(), false), (tool, true)]) {
            let mut show = Show::new(Origin::File(dir.write("tiny.mp4", TINY)), None, false);
            let is_allowed = Arc::new(std::sync::atomic::AtomicBool::new(!is_late));
            let (own, found) = (is_allowed.clone(), tool.clone());
            show.playback.find = Arc::new(move || {
                while !own.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                found.clone()
            });
            declares(&mut show, FORETOLD);
            let is_good = |p: &Playback| {
                // Not even for a moment.
                assert!(matches!(p.stage, Stage::Opening(_) | Stage::Measuring | Stage::Direct) && p.need() == Need::Everything);
                is_playing(p)
            };
            show.until(|p| is_good(p) && p.time() > 0.3);
            assert!(show.playback.is_judged && show.playback.asking.is_some() == is_late);
            is_allowed.store(true, std::sync::atomic::Ordering::Release);
            show.until(|p| is_good(p) && p.answer.is_some() && p.time() > 0.5);
            assert!(show.playback.now.as_ref().unwrap().bridge.is_none() && show.playback.films().all(Film::has_sound));
            assert!(show.playback.helper().is_some() == tool.is_some() && show.news.is_empty(), "{:?}", show.news);
        }

        // Windows shows the pictures. That is asked about once, and it goes on without sound.
        let quiet = packed(&dir, "소리.mp4", &without(&[b"soun"]), Level::Store);
        let mut show = Show::new(quiet.clone(), None, false);
        declares(&mut show, FORETOLD);
        until_a_question(&mut show, Need::Sound);
        show.until(Playback::has_pictures);
        assert!(show.rests_at() < 0.3 && !show.playback.is_running());
        show.playback.do_without();
        show.until(|p| is_playing(p) && p.time() > 0.2);
        assert!(show.playback.is_judged && !show.playback.is_helped() && show.news.is_empty(), "{:?}", show.news);

        // There are no pictures either, or nothing can be played. Then nobody is asked about the sound.
        let text = b"This is not a film at all. ".repeat(500);
        for (name, data) in [("화면.mp4", without(&[b"vide"])), ("글.mkv", text)] {
            let mut show = Show::new(packed(&dir, name, &data, Level::Store), None, false);
            declares(&mut show, FORETOLD);
            until_a_question(&mut show, Need::Everything);
            show.wait(50);
            assert!(show.status() == "needs a tool for Everything" && show.news.is_empty(), "{name}: {:?}", show.news);
        }

        if let Some(tool) = ffmpeg::find(None) {
            // It comes later, and helps right away.
            let mut show = Show::new(quiet, None, false);
            declares(&mut show, FORETOLD);
            until_a_question(&mut show, Need::Sound);
            show.playback.find = Arc::new(move || Some(tool.clone()));
            show.playback.try_again();
            show.until(|p| is_playing(p) && p.time() > 0.3);
            assert!(show.playback.is_helped() && show.playback.need() == Need::Sound && show.news == [News::Helped]);
            assert!(show.playback.films().next().unwrap().has_sound());
        }
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn sound_that_windows_does_not_know_is_left_to_ffmpeg() {
        let (true, true, Some(tool)) = (ready(), media::has_speakers(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("vorbis");
        let tiny = dir.write("tiny.mp4", TINY);
        let Some(path) = made_with(&tool, &tiny, &["-c:v", "copy", "-c:a", "libvorbis"], &dir.0.join("vorbis.mkv")) else { return };
        let origin = Origin::File(path);
        let mut show = Show::new(origin.clone(), Some(tool.clone()), false);
        show.until(|p| is_playing(p) && p.time() > 0.3);
        assert!(show.playback.declared == Some(Some(FORETOLD)) && show.playback.films().next().unwrap().has_sound());
        if !show.playback.is_helped() {
            // Somebody has taught Windows to play it, and then it does.
            assert!(show.news.is_empty(), "{:?}", show.news);
            return end();
        }
        assert_eq!(show.news, [News::Helped]);

        // Windows gives up while ffmpeg is still being looked for. Nothing is lost, whether or not it is found.
        for found in [Some(tool), None] {
            let is_allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (own, result) = (is_allowed.clone(), found.clone());
            let mut show = Show::new(origin.clone(), None, false);
            show.playback.find = Arc::new(move || {
                while !own.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result.clone()
            });
            show.until(|p| p.asking.is_some() && matches!(p.stage, Stage::Asking));
            is_allowed.store(true, std::sync::atomic::Ordering::Release);
            if found.is_some() {
                show.until(|p| is_playing(p) && p.time() > 0.3);
                assert_eq!(show.news, [News::Helped]);
            } else {
                show.until(|p| matches!(p.status(), Status::NeedsTool(_)));
                assert!(show.news.is_empty());
            }
        }
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_place_that_cannot_be_reached_is_not_the_end() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("unreachable");
        let path = strange(&tool, &dir, &[]);
        let mut show = Show::new(Origin::File(path.clone()), Some(tool.clone()), false);
        show.until(|p| is_playing(p) && p.time() > 0.15);
        show.playback.pause();
        show.rests_at();
        // Another name does not matter, not even for a film of less than five seconds.
        std::fs::rename(&path, dir.0.join("somewhere else.mkv")).unwrap();
        bridge(&show).stop();
        show.playback.seek(0.0);
        show.until(|p| !p.is_waiting());
        assert!(show.playback.time() < 0.1 && show.news == [News::Helped], "{} {:?}", show.playback.time(), show.news);

        // From now on, ffmpeg does not get anything done. It says so, stays where it was, and nothing is over.
        let set_tool = |show: &mut Show, tool: &Path| {
            let Some(Answer::Yes(helper)) = &mut show.playback.answer else { unreachable!() };
            helper.tool = tool.to_path_buf();
        };
        for to in [0.0, 1.5, 3.0] {
            show.playback.seek(1.0);
            show.until(|p| !p.is_waiting());
            show.news.clear();
            set_tool(&mut show, Path::new(r"Q:\nowhere\ffmpeg.exe"));
            // Otherwise the whole film is there already.
            bridge(&show).stop();
            show.playback.seek(to);
            show.until(|p| !p.is_waiting() && p.now.as_ref().is_some_and(|now| now.is_dead));
            assert_eq!(show.news, [News::Says("그 위치로 이동할 수 없습니다".into()), News::Says(LOST.get().into())], "{to}");
            assert!((show.playback.time() - 1.0).abs() < 0.3 && show.playback.is_paused() && !show.playback.is_over(), "{to}");
            assert!(show.playback.has_pictures() && show.status() == "running", "{to}");
            // It goes on from there as soon as ffmpeg works again.
            set_tool(&mut show, &tool);
            show.playback.play();
            show.until(is_playing);
            assert!((0.7..1.8).contains(&show.playback.time()), "{to}: {}", show.playback.time());
            show.playback.pause();
        }
        // The real end is still one, once.
        show.news.clear();
        show.playback.play();
        show.until(Playback::is_over);
        show.wait(100);
        assert_eq!(show.news, [News::Ended]);
        end();
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn a_film_that_breaks_off_is_not_over() {
        let (true, Some(tool)) = (ready(), ffmpeg::find(None)) else { return };
        let dir = Folder::new("broken");
        // Whether or not anybody knows how long it should be.
        for live in ["0", "1"] {
            let path = strange(&tool, &dir, &["-live", live]);
            let mut show = Show::new(Origin::File(path.clone()), Some(tool.clone()), false);
            show.until(|p| p.stream.is_some());
            // The disk cannot read the last third of it.
            let length = std::fs::metadata(&path).unwrap().len();
            show.playback.stream = Some(Arc::new(MediaStream::torn(&path, length * 2 / 3)));
            show.until(|p| p.is_paused());
            assert_eq!(show.news, [News::Helped, News::Says(BROKEN.get().into())], "{live}");
            let time = show.playback.time();
            let made = show.playback.now.as_ref().unwrap().bridge.as_ref().unwrap().made_until().unwrap();
            assert!(made < 2.7 && (made - 0.15..made + TOO_FAR + 0.3).contains(&time), "{live}: {time} of {made}");
            assert!(!show.playback.is_over() && show.playback.has_pictures(), "{live}");
            assert_eq!(show.playback.duration().is_some(), live == "0");
        }
        end();
    }

    #[test]
    fn nobody_waits_forever_for_ffmpeg() {
        if !ready() {
            return;
        }
        let dir = Folder::new("mute");
        let text = b"This is not a film at all. ".repeat(500);
        let mut show = Show::new(Origin::File(dir.write("글.mkv", text)), None, false);
        // Somebody who looks for it for a very long time.
        let has_come = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let own = has_come.clone();
        show.playback.find = Arc::new(move || {
            while !own.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        });
        show.until(|p| p.asking.is_some());
        let inquiry = show.playback.asking.as_ref().unwrap().inquiry.clone();
        show.wait(100);
        assert!(show.status() == "opening" && !inquiry.is_stopped() && show.playback.wakes_in().unwrap() <= 1.0);
        // As if so much time had gone by without anything new.
        let Some(long_ago) = Instant::now().checked_sub(FOREVER + SOON) else { return };
        let there = show.playback.stream.as_ref().unwrap().available();
        show.playback.asking.as_mut().unwrap().progress = (there - 1, long_ago);
        show.wait(20);
        assert_eq!(show.status(), "opening", "there was something new");
        show.playback.asking.as_mut().unwrap().progress = (there, long_ago);
        show.until(|p| matches!(p.status(), Status::Failed(_)));
        assert!(show.status() == format!("failed: {}", SILENT.get()) && inquiry.is_stopped());
        // Whoever closes the film does not leave anybody behind.
        let mut show = Show::new(Origin::File(dir.write("또.mkv", b"nothing".repeat(99))), None, false);
        let own = has_come.clone();
        show.playback.find = Arc::new(move || {
            while !own.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        });
        show.until(|p| p.asking.is_some());
        let inquiry = show.playback.asking.as_ref().unwrap().inquiry.clone();
        drop(show);
        assert!(inquiry.is_stopped());
        has_come.store(true, std::sync::atomic::Ordering::Release);
        end();
    }
}
