//! The subtitles of one film: files that lie next to it, files that somebody has brought along, and those in the film itself.
//! Which of them can be seen is decided here, what they look like is not.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dz_engine::lang::{self, tr};
use dz_engine::trf;
use dz_engine::streams::lock;
use dz_engine::{names, Archive, Control, Item};

use crate::ffmpeg::{Embedded, Extraction};
use crate::playback::{Helper, Origin};
use crate::subtitle::{self, Growing, Track, LARGEST};
use crate::task::Task;
use crate::tree::{kind_of_file, Kind};
use crate::window::Waker;

/// More files than anybody needs for one film.
const MOST: usize = 24;
/// In bytes, for all subtitles of one film together.
const ROOM: usize = 64 << 20;
const TOO_LARGE: lang::Text = lang::Text("자막이 너무 커서 보여 줄 수 없습니다", "These subtitles are too large to show");
/// What comes out of a film bit by bit is not looked at any more often.
const REST: Duration = Duration::from_millis(500);

/// One language out of a file.
struct Text {
    file: String,
    track: Track,
}

/// What was read, and whether something had to stay out because there was no more room.
#[derive(Default)]
struct Found {
    texts: Vec<Text>,
    is_short: bool,
}

/// One of the subtitles. It goes on meaning the same while more of them arrive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Which {
    /// Position among the files.
    File(usize),
    /// Number in the film.
    Inside(u32),
}

/// What somebody can choose from.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub which: Which,
    pub label: String,
    /// Where it comes from.
    pub detail: String,
    pub is_chosen: bool,
}

/// What has been read so far, and what is to be shown of it.
type Read = (Growing, Option<Track>);

/// Subtitles on their way out of the film.
struct Reading {
    number: u32,
    /// Until all of them are here.
    extraction: Option<Arc<Mutex<Extraction>>>,
    /// Works on what has come so far, and says whether that is everything.
    parsing: Option<(Task<Read>, bool)>,
    growing: Growing,
    track: Option<Track>,
    /// How much of it was looked at, and when.
    seen: usize,
    since: Option<Instant>,
}

impl Reading {
    /// Takes over what has been read, and goes on with what has come since then. That happens in the background, because there
    /// may be a lot of it. Says if there is something new, and whether that was the end.
    fn go_on(&mut self, waker: Waker, language: Option<&'static str>) -> Option<bool> {
        let mut news = None;
        if let Some((result, is_all)) = self.parsing.as_ref().and_then(|(task, is_all)| Some((task.poll()?, *is_all))) {
            self.parsing = None;
            if let Ok((growing, track)) = result {
                (self.growing, self.track) = (growing, track);
            }
            if is_all {
                (self.extraction, self.growing) = (None, Growing::default());
            }
            news = Some(is_all);
        }
        let Some(extraction) = self.extraction.as_ref().filter(|_| self.parsing.is_none()) else { return news };
        // In this order, because the end may come in between.
        let (is_over, length) = {
            let extraction = lock(extraction);
            (extraction.is_over(), extraction.len())
        };
        if is_over || length > self.seen && self.since.is_none_or(|since| since.elapsed() > REST) {
            let (extraction, mut growing) = (extraction.clone(), std::mem::take(&mut self.growing));
            let read = move || {
                let text = lock(&extraction).text();
                let track = growing.read(&text, language);
                (growing, track)
            };
            self.parsing = Some((Task::start(waker, read), is_over));
            (self.seen, self.since) = (length, Some(Instant::now()));
        }
        news
    }
}

pub struct Captions {
    waker: Waker,
    /// Stops whoever is looking for them.
    control: Arc<Control>,
    finding: Option<Task<Found>>,
    bringing: Option<Task<Found>>,
    files: Vec<Text>,
    /// As soon as somebody has asked ffmpeg.
    inside: Vec<Embedded>,
    readings: Vec<Reading>,
    chosen: Option<Which>,
    by_hand: bool,
    /// Seconds that they come later than they should by themselves.
    pub delay: f64,
}

impl Captions {
    /// Looks for them in the background.
    pub fn find(origin: &Origin, waker: Waker) -> Captions {
        let control = Arc::<Control>::default();
        let (origin, own) = (origin.clone(), control.clone());
        Captions {
            waker,
            control,
            finding: Some(Task::start(waker, move || next_to(&origin, &own))),
            bringing: None,
            files: Vec::new(),
            inside: Vec::new(),
            readings: Vec::new(),
            chosen: None,
            by_hand: false,
            delay: 0.0,
        }
    }

    /// Files that somebody has chosen. They are shown as soon as they are there.
    pub fn bring(&mut self, paths: Vec<PathBuf>) {
        let read = |path: &PathBuf| {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            // "영화.en.srt"
            let language = names::split_extension(&name).0.rsplit_once('.').and_then(|(_, last)| subtitle::language(last));
            texts_in(&name, &contents(path).unwrap_or_default(), language)
        };
        self.bringing = Some(Task::start(self.waker, move || gather(paths.iter().take(MOST).map(read), ROOM)));
    }

    /// Takes over what has arrived. What lies in the film is only taken out of it if anybody wants to read, because that means
    /// reading all of it. Returns what somebody should know about.
    pub fn update(&mut self, helper: Option<&Helper>, is_shown: bool) -> Option<&'static str> {
        let mut news = None;
        if let Some(found) = self.finding.as_ref().and_then(Task::poll) {
            self.finding = None;
            let (found, is_short) = self.take_over(found.unwrap_or_default());
            if is_short {
                news = Some(if found.is_empty() { TOO_LARGE.get() } else { tr("자막이 너무 많아서 일부는 뺐습니다", "There are too many subtitles, so some were left out") });
            }
            self.choose_the_best();
        }
        if let Some(brought) = self.bringing.as_ref().and_then(Task::poll) {
            self.bringing = None;
            let (brought, is_short) = self.take_over(brought.unwrap_or_default());
            // Of several languages, the one that is wanted most.
            if let Some(best) = subtitle::best(brought.iter().map(|at| &self.files[*at].track)) {
                self.choose_by_hand(Which::File(brought[best]));
            }
            news = Some(match (brought.is_empty(), is_short) {
                (false, false) => tr("자막을 열었습니다", "Subtitles opened"),
                (false, true) => tr("자막을 열었습니다 · 너무 큰 것은 뺐습니다", "Subtitles opened · some were too large and left out"),
                (true, false) => tr("읽을 수 있는 자막이 아닙니다", "These are not subtitles that can be read"),
                (true, true) => TOO_LARGE.get(),
            });
        }
        if let Some(helper) = helper.filter(|helper| self.inside.len() != helper.about.subtitles.len()) {
            self.inside = helper.about.subtitles.clone();
            self.choose_the_best();
        }

        let Some(Which::Inside(number)) = self.chosen.filter(|_| is_shown) else { return news };
        if let (Some(helper), false) = (helper, self.readings.iter().any(|r| r.number == number)) {
            // Nobody needs the rest of the others.
            self.readings.retain(|r| r.extraction.is_none());
            match Extraction::start(&helper.tool, &helper.input, number, self.waker) {
                Ok(extraction) => self.readings.push(Reading {
                    number,
                    extraction: Some(Arc::new(Mutex::new(extraction))),
                    parsing: None,
                    growing: Growing::default(),
                    track: None,
                    seen: 0,
                    since: None,
                }),
                Err(_) => {
                    self.chosen = None;
                    return Some(tr("자막을 꺼내지 못했습니다", "Could not get the subtitles"));
                }
            }
        }
        let language = self.inside.iter().find(|e| e.number == number).and_then(|e| subtitle::language(&e.language));
        let waker = self.waker;
        let Some(reading) = self.readings.iter_mut().find(|r| r.number == number) else { return news };
        let Some(is_all) = reading.go_on(waker, language) else { return news };
        if is_all && reading.track.is_none() {
            news = Some(tr("자막을 꺼내지 못했습니다", "Could not get the subtitles"));
        }
        if self.taken() > ROOM {
            // The others can be read once more.
            self.readings.retain(|r| r.number == number);
            if self.taken() > ROOM {
                let reading = &mut self.readings[0];
                (reading.extraction, reading.parsing, reading.track) = (None, None, None);
                news = Some(TOO_LARGE.get());
            }
        }
        news
    }

    /// How much memory all of them take.
    fn taken(&self) -> usize {
        let inside = self.readings.iter().filter_map(|r| r.track.as_ref());
        self.files.iter().map(|text| &text.track).chain(inside).map(Track::size).sum()
    }

    /// Puts what was read to the other files, unless it is there already. Returns where everything is now, and whether something
    /// had to stay out.
    fn take_over(&mut self, found: Found) -> (Vec<usize>, bool) {
        let (mut places, mut is_short, mut taken, before) = (Vec::new(), found.is_short, self.taken(), self.files.len());
        for text in found.texts {
            // What came together may well be the same, under two names.
            if let Some(at) = self.files[..before].iter().position(|known| known.track == text.track) {
                places.push(at);
            } else if taken + text.track.size() > ROOM {
                is_short = true;
            } else {
                taken += text.track.size();
                places.push(self.files.len());
                self.files.push(text);
            }
        }
        (places, is_short)
    }

    /// Seconds until there may be more of them. Nobody waits for those that are not shown.
    pub fn wakes_in(&self, is_shown: bool) -> Option<f32> {
        let is_wanted = |r: &&Reading| is_shown && self.chosen == Some(Which::Inside(r.number)) && r.parsing.is_none();
        let reading = self.readings.iter().find(is_wanted)?;
        let has_more = lock(reading.extraction.as_ref()?).len() > reading.seen;
        has_more.then_some(REST.saturating_sub(reading.since?.elapsed()).as_secs_f32())
    }

    /// Those in the language of the program come first, wherever they are. Those in the film in another language are only shown to whoever chooses them.
    fn choose_the_best(&mut self) {
        if self.by_hand {
            return;
        }
        let file = subtitle::best(self.files.iter().map(|text| &text.track));
        let inside = self.inside.iter().find(|e| subtitle::language(&e.language) == Some(subtitle::own())).map(|e| Which::Inside(e.number));
        self.chosen = match file {
            Some(at) if self.files[at].track.is_own() || inside.is_none() => Some(Which::File(at)),
            _ => inside,
        };
    }

    fn choose_by_hand(&mut self, which: Which) {
        (self.chosen, self.by_hand) = (Some(which), true);
    }

    fn all(&self) -> Vec<Which> {
        (0..self.files.len()).map(Which::File).chain(self.inside.iter().map(|e| Which::Inside(e.number))).collect()
    }

    pub fn choices(&self) -> Vec<Choice> {
        let choice = |which| {
            let (label, detail) = match which {
                Which::File(at) => {
                    let Text { file, track } = &self.files[at];
                    let name = Some(track.name.as_str()).filter(|name| !name.is_empty());
                    (track.language.map(subtitle::called).or(name).unwrap_or(tr("자막", "Subtitles")).to_string(), file.clone())
                }
                Which::Inside(number) => {
                    let about = self.inside.iter().find(|e| e.number == number);
                    let title = about.map_or("", |e| e.title.as_str());
                    let language = about.map_or("", |e| subtitle::language(&e.language).map_or(e.language.as_str(), |known| subtitle::called(known)));
                    // "한국어 완전판" says it already.
                    let parts: Vec<&str> = [language, title].into_iter().skip(title.contains(language) as usize).filter(|part| !part.is_empty()).collect();
                    (if parts.is_empty() { trf!("자막 {}", "Subtitles {}", number + 1) } else { parts.join(" · ") }, tr("영상에 들어 있음", "In the video").to_string())
                }
            };
            Choice { which, label, detail, is_chosen: self.chosen == Some(which) }
        };
        self.all().into_iter().map(choice).collect()
    }

    /// One of the choices. False if it is not there any more.
    pub fn choose(&mut self, which: Which) -> bool {
        let is_there = self.all().contains(&which);
        if is_there {
            self.choose_by_hand(which);
        }
        is_there
    }

    /// The one after the one that is shown.
    pub fn choose_next(&mut self) {
        let all = self.all();
        let at = all.iter().position(|which| Some(*which) == self.chosen);
        if let Some(next) = all.get(at.map_or(0, |at| (at + 1) % all.len())) {
            self.choose_by_hand(*next);
        }
    }

    fn track(&self) -> Option<&Track> {
        match self.chosen? {
            Which::File(at) => self.files.get(at).map(|text| &text.track),
            Which::Inside(number) => self.readings.iter().find(|r| r.number == number)?.track.as_ref(),
        }
    }

    /// What is to be read at this time of the film.
    pub fn at(&self, time: f64) -> Option<Cow<'_, str>> {
        self.track()?.at(time - self.delay)
    }

    /// Seconds until something else is to be read.
    pub fn changes_in(&self, time: f64) -> Option<f64> {
        self.track()?.changes_in(time - self.delay)
    }
}

impl Drop for Captions {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

fn texts_in(name: &str, data: &[u8], language: Option<&'static str>) -> Vec<Text> {
    subtitle::read(name, data, language).into_iter().map(|track| Text { file: name.to_string(), track }).collect()
}

fn contents(path: &Path) -> Option<Vec<u8>> {
    std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= LARGEST as u64)?;
    std::fs::read(path).ok()
}

/// Reads one file after the other, as long as there is room for them.
fn gather(files: impl Iterator<Item = Vec<Text>>, mut room: usize) -> Found {
    let mut found = Found::default();
    for text in files.flatten() {
        match room.checked_sub(text.track.size()) {
            Some(left) => {
                room = left;
                found.texts.push(text);
            }
            None => found.is_short = true,
        }
    }
    found
}

/// Everything in the same folder that belongs to the film, the best first.
fn next_to(origin: &Origin, control: &Arc<Control>) -> Found {
    let film = origin.name();
    match origin {
        Origin::File(path) => {
            let folder = path.parent().unwrap_or(Path::new("."));
            let around = std::fs::read_dir(folder).into_iter().flatten().flatten();
            let around: Vec<String> = around.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
            let around: Vec<&str> = around.iter().map(String::as_str).collect();
            let found = subtitle::matching(&film, &around);
            let read = |found: &subtitle::Match| texts_in(around[found.index], &contents(&folder.join(around[found.index])).unwrap_or_default(), found.language);
            gather(found.iter().take(MOST).take_while(|_| !control.is_cancelled()).map(read), ROOM)
        }
        Origin::Item { info, index, password } => {
            let Some(path) = info.items.iter().find(|i| i.index == *index).map(|i| i.path.as_str()) else { return Found::default() };
            let folder = &path[..path.rfind('/').map_or(0, |at| at + 1)];
            let beside = |item: &Item| item.path.strip_prefix(folder).is_some_and(|name| !name.contains('/'));
            let size = |item: &Item| item.size.unwrap_or(0);
            // Other films say which subtitles are not for this one, however large they are. Only what is read has to be small.
            let is_small = |item: &Item| size(item) <= LARGEST as u64;
            let counts = |item: &&Item| !item.is_dir && (is_small(item) || kind_of_file(&item.path, size(item)) == Kind::Video);
            let around: Vec<&Item> = info.items.iter().filter(|i| counts(i) || i.index == *index).filter(|i| beside(i)).collect();
            let names: Vec<&str> = around.iter().map(|i| &i.path[folder.len()..]).collect();
            let mut found = subtitle::matching(&film, &names);
            found.retain(|found| is_small(around[found.index]));
            found.truncate(MOST);
            let (count, mut room) = (found.len(), ROOM as u64);
            found.retain(|found| room.checked_sub(size(around[found.index])).inspect(|left| room = *left).is_some());
            let mut wanted: Vec<u32> = found.iter().map(|found| around[found.index].index).collect();
            wanted.sort_unstable();
            if wanted.is_empty() {
                return Found::default();
            }
            // All of them in one go. In some archives everything before a file has to be unpacked to get at it. Not every archive
            // says how large they are.
            let (data, taken) = (Arc::<Mutex<HashMap<u32, Vec<u8>>>>::default(), Arc::<AtomicUsize>::default());
            let (own, sum) = (data.clone(), taken.clone());
            let deliver = move |index, data: Option<Vec<u8>>| {
                let data = data.filter(|data| sum.fetch_add(data.len(), Ordering::Relaxed) + data.len() <= ROOM);
                drop(data.map(|data| lock(&own).insert(index, data)));
            };
            let _ = Archive::reopen(info, password.clone(), control).and_then(|archive| archive.read_each(&wanted, LARGEST, control.clone(), deliver));
            let read = |found: &subtitle::Match| {
                let data = lock(&data).remove(&around[found.index].index);
                data.map(|data| texts_in(names[found.index], &data, found.language)).unwrap_or_default()
            };
            let mut texts = gather(found.iter().map(read), ROOM);
            texts.is_short |= found.len() < count || taken.load(Ordering::Relaxed) > ROOM;
            texts
        }
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    use dz_engine::create::{Kind as Format, Level};
    use dz_engine::OpenOptions;

    use crate::ffmpeg::{self, tests::made_with, Input};
    use crate::media::tests::TINY;
    use crate::stream::tests::Folder;

    fn srt(text: &str) -> String {
        format!("1\n00:00:00,500 --> 00:00:01,500\n{text}\n")
    }

    const SMI: &str = "<SAMI><BODY><SYNC Start=500><P Class=ENCC>two languages<P Class=KRCC>두 언어<SYNC Start=1500><P Class=ENCC>&nbsp;<P Class=KRCC>&nbsp;";

    fn read_at(captions: &Captions, time: f64) -> Option<&'static str> {
        captions.at(time).map(|text| &*text.into_owned().leak())
    }

    /// Until everything has arrived that was looked for.
    #[track_caller]
    fn wait(captions: &mut Captions, helper: Option<&Helper>) -> Option<&'static str> {
        let (began, mut trouble) = (Instant::now(), None);
        loop {
            trouble = trouble.or(captions.update(helper, true));
            let is_reading = captions.readings.iter().any(|r| r.extraction.is_some());
            if captions.finding.is_none() && captions.bringing.is_none() && !is_reading {
                return trouble;
            }
            assert!(began.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn labels(captions: &Captions) -> Vec<String> {
        captions.choices().iter().map(|c| format!("{}{} ({})", if c.is_chosen { "*" } else { "" }, c.label, c.detail)).collect()
    }

    #[test]
    fn subtitles_are_found_next_to_the_film() {
        let dir = Folder::new("captions");
        let film = dir.write("모음/1화.mp4", TINY);
        dir.write("모음/2화.mp4", TINY);
        dir.write("모음/1화.srt", srt("Somebody speaks"));
        dir.write("모음/1화.smi", SMI);
        dir.write("모음/2화.srt", srt("다른 영상"));
        dir.write("모음/안쪽/1화.srt", srt("다른 폴더"));
        let folder = film.parent().unwrap().to_path_buf();
        // The archive says for some of them what they are called, and the disk for others.
        let secret = "key1";
        let packed = [
            dir.pack(std::slice::from_ref(&folder), "stored.zip", Format::Zip, |o| o.level = Level::Store),
            dir.pack(std::slice::from_ref(&folder), "solid.7z", Format::SevenZip, |o| o.level = Level::Fast),
            dir.pack(&[folder], "secret.zip", Format::Zip, |o| o.password = Some(secret.into())),
        ];
        let packed = packed.iter().map(|path| {
            let info = Archive::open(path, &OpenOptions::default()).unwrap().info.clone();
            let index = info.items.iter().find(|i| i.path == "모음/1화.mp4").unwrap().index;
            Origin::Item { password: info.encrypted.then(|| secret.into()), info, index }
        });
        for origin in packed.chain([Origin::File(film)]) {
            let mut captions = Captions::find(&origin, Waker::none());
            assert_eq!((captions.choices(), read_at(&captions, 1.0)), (vec![], None));
            assert_eq!(wait(&mut captions, None), None);
            assert_eq!(labels(&captions), ["영어 (1화.smi)", "*한국어 (1화.smi)", "자막 (1화.srt)"]);
            assert_eq!((read_at(&captions, 0.4), read_at(&captions, 1.0), read_at(&captions, 1.6)), (None, Some("두 언어"), None));
            assert!((captions.changes_in(1.0).unwrap() - 0.5).abs() < 0.001);

            // Later than they come by themselves, and earlier.
            captions.delay = 0.5;
            assert_eq!((read_at(&captions, 0.9), read_at(&captions, 1.9)), (None, Some("두 언어")));
            captions.delay = -0.5;
            assert_eq!((read_at(&captions, 0.1), read_at(&captions, 1.1)), (Some("두 언어"), None));
            captions.delay = 0.0;
            // One after the other, and all over again.
            let mut seen = Vec::new();
            for _ in 0..4 {
                captions.choose_next();
                seen.extend(read_at(&captions, 1.0));
            }
            assert_eq!(seen, ["Somebody speaks", "two languages", "두 언어", "Somebody speaks"]);
            captions.choose(Which::File(1));
            assert!(!captions.choose(Which::File(9)) && !captions.choose(Which::Inside(1)));
            assert_eq!(read_at(&captions, 1.0), Some("두 언어"));
        }
    }

    #[test]
    fn whatever_somebody_brings_is_shown() {
        let dir = Folder::new("brought");
        let film = Origin::File(dir.write("영화.mp4", TINY));
        dir.write("영화.srt", srt("처음부터 있던 자막"));
        let mut captions = Captions::find(&film, Waker::none());
        wait(&mut captions, None);
        captions.bring(vec![dir.write("다른 곳/받은 것.EN.srt", srt("From elsewhere"))]);
        assert_eq!((wait(&mut captions, None), read_at(&captions, 1.0)), (Some("자막을 열었습니다"), Some("From elsewhere")));
        assert_eq!(labels(&captions), ["한국어 (영화.srt)", "*영어 (받은 것.EN.srt)"]);
        captions.bring(vec![dir.write("다른 곳/둘.smi", SMI)]);
        assert_eq!((wait(&mut captions, None), read_at(&captions, 1.0)), (Some("자막을 열었습니다"), Some("두 언어")));
        // The same once more does not make the list any longer.
        captions.bring(vec![dir.write("영화 사본.srt", srt("처음부터 있던 자막"))]);
        assert_eq!((wait(&mut captions, None), read_at(&captions, 1.0), captions.choices().len()), (Some("자막을 열었습니다"), Some("처음부터 있던 자막"), 4));
        // What cannot be read changes nothing.
        captions.bring(vec![dir.write("글.srt", "그냥 글입니다."), dir.0.join("없는 파일.srt")]);
        assert_eq!(wait(&mut captions, None), Some("읽을 수 있는 자막이 아닙니다"));
        assert_eq!((read_at(&captions, 1.0), captions.choices().len()), (Some("처음부터 있던 자막"), 4));

        // Everything that comes together is looked at by itself: one is there already, and the other two are not.
        let both = vec![dir.write("또/영화.srt", srt("처음부터 있던 자막")), dir.write("또/a.ja.srt", srt("おはよう")), dir.write("또/둘.smi", SMI.replace("두 언어", "다른 말"))];
        for order in [both.clone(), both.into_iter().rev().collect()] {
            captions.bring(order);
            assert_eq!(wait(&mut captions, None), Some("자막을 열었습니다"));
            assert_eq!(captions.choices().iter().filter(|c| ["a.ja.srt", "둘.smi"].contains(&c.detail.as_str())).count(), 4);
            assert_eq!(captions.choices().len(), 6);
        }

        // Somebody may bring them before anything was found.
        let mut captions = Captions::find(&film, Waker::none());
        captions.bring(vec![dir.write("먼저.srt", srt("먼저 온 자막"))]);
        wait(&mut captions, None);
        assert_eq!(read_at(&captions, 1.0), Some("먼저 온 자막"));
    }

    /// Only with ffmpeg on this computer.
    #[test]
    fn subtitles_come_out_of_the_film() {
        let Some(tool) = ffmpeg::find(None) else { return };
        let dir = Folder::new("inside");
        let (tiny, english, korean) = (dir.write("tiny.mp4", TINY), dir.write("e.srt", srt("Hello")), dir.write("k.srt", srt("안녕하세요")));
        let (english, korean) = (english.to_string_lossy().into_owned(), korean.to_string_lossy().into_owned());
        let how = ["-i", &english, "-i", &korean, "-map", "0", "-map", "1", "-map", "2", "-map", "1", "-map", "1", "-c", "copy"];
        let about = ["-metadata:s:s:0", "language=eng", "-metadata:s:s:0", "title=SDH", "-metadata:s:s:1", "language=kor", "-metadata:s:s:1", "title=한국어 완전판", "-metadata:s:s:2", "title=Signs"];
        let film = made_with(&tool, &tiny, &[&how[..], &about[..]].concat(), &dir.0.join("film/영화.mkv").tap_folder()).expect("every ffmpeg can do that");
        let input = Input::File(film.clone());
        let helper = Helper { about: ffmpeg::look_into(&tool, &input).unwrap(), tool, input };

        let mut captions = Captions::find(&Origin::File(film.clone()), Waker::none());
        assert_eq!(wait(&mut captions, None), None);
        assert!(captions.choices().is_empty());
        // Nobody wants to read anything, so nothing is taken out of it.
        assert_eq!((captions.update(Some(&helper), false), captions.readings.len()), (None, 0));
        assert_eq!(labels(&captions), ["영어 · SDH", "*한국어 완전판", "Signs", "자막 4"].map(|label| format!("{label} (영상에 들어 있음)")));
        captions.update(Some(&helper), true);
        assert_eq!((wait(&mut captions, Some(&helper)), read_at(&captions, 1.0)), (None, Some("안녕하세요")));
        captions.choose(Which::Inside(0));
        captions.update(Some(&helper), true);
        assert_eq!((wait(&mut captions, Some(&helper)), read_at(&captions, 1.0)), (None, Some("Hello")));
        // What was read once stays.
        captions.choose_next();
        assert_eq!((read_at(&captions, 1.0), captions.readings.len()), (Some("안녕하세요"), 2));

        // Whoever does not want to see them is not woken for them, even if something has come that nobody has looked at.
        let extraction = Extraction::start(&helper.tool, &helper.input, 1, Waker::none()).unwrap();
        while !extraction.is_over() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let at = captions.readings.iter().position(|r| r.number == 1).unwrap();
        let reading = &mut captions.readings[at];
        (reading.extraction, reading.track, reading.seen) = (Some(Arc::new(Mutex::new(extraction))), None, 0);
        for _ in 0..4 {
            assert_eq!((captions.update(Some(&helper), false), captions.wakes_in(false)), (None, None));
        }
        assert!(captions.wakes_in(true).is_some());
        assert_eq!((wait(&mut captions, Some(&helper)), read_at(&captions, 1.0), captions.wakes_in(true)), (None, Some("안녕하세요"), None));

        // A file next to it comes first, unless it is in another language.
        for (name, text, expected) in [("영화.en.srt", "Good morning", "안녕하세요"), ("영화.ko.srt", "좋은 아침", "좋은 아침")] {
            dir.write(&format!("film/{name}"), srt(text));
            let mut captions = Captions::find(&Origin::File(film.clone()), Waker::none());
            wait(&mut captions, None);
            captions.update(Some(&helper), true);
            wait(&mut captions, Some(&helper));
            assert_eq!(read_at(&captions, 1.0), Some(expected));
        }
    }

    /// Films say which subtitles belong to which of them, also those that are far too large to be read as subtitles.
    #[test]
    fn every_film_of_a_series_has_its_own_subtitles() {
        let dir = Folder::new("series");
        let large = |name: &str, more: usize| dir.write(name, vec![7; LARGEST + more]);
        let first = large("모음/1화.mp4", 1);
        large("모음/2화.mp4", 1);
        dir.write("모음/1화.en.srt", srt("English 1"));
        dir.write("모음/2화.ko.srt", srt("2화 전용"));
        let folder = first.parent().unwrap().to_path_buf();
        let item = |path: PathBuf, film: &str| {
            let info = Archive::open(&path, &OpenOptions::default()).unwrap().info.clone();
            let index = info.items.iter().find(|i| i.path == film).unwrap().index;
            Origin::Item { password: None, info, index }
        };
        let stored = dir.pack(std::slice::from_ref(&folder), "stored.zip", Format::Zip, |o| o.level = Level::Store);
        let solid = dir.pack(&[folder], "solid.7z", Format::SevenZip, |o| o.level = Level::Fast);
        for origin in [Origin::File(first), item(stored, "모음/1화.mp4"), item(solid, "모음/1화.mp4")] {
            let mut captions = Captions::find(&origin, Waker::none());
            wait(&mut captions, None);
            assert_eq!((labels(&captions), read_at(&captions, 1.0)), (vec!["*영어 (1화.en.srt)".to_string()], Some("English 1")));
        }

        // Without its own ones, it has none. A single film takes whatever is there.
        large("둘/1화.mp4", 1);
        large("둘/2화.mp4", 1);
        dir.write("둘/2화.srt", srt("둘째"));
        large("하나/영화.mp4", 1);
        dir.write("하나/Korean.srt", srt("하나뿐"));
        // Too large to be read.
        large("하나/영화.srt", 1);
        for (folder, film, expected) in [("둘", "1화.mp4", None), ("둘", "2화.mp4", Some("둘째")), ("하나", "영화.mp4", Some("하나뿐"))] {
            let packed = dir.pack(&[dir.0.join(folder)], &format!("{folder}-{film}.zip"), Format::Zip, |o| o.level = Level::Store);
            for origin in [Origin::File(dir.0.join(folder).join(film)), item(packed, &format!("{folder}/{film}"))] {
                let mut captions = Captions::find(&origin, Waker::none());
                wait(&mut captions, None);
                assert_eq!(read_at(&captions, 1.0), expected, "{folder}/{film}");
            }
        }
    }

    #[test]
    fn there_is_only_so_much_room_for_all_of_them() {
        let texts = |name: &str| texts_in(name, srt(&"가".repeat(1000)).as_bytes(), None);
        let one = texts("a.srt")[0].track.size();
        assert!(one > 3000 && one < 3200, "{one}");
        // The first ones that fit are taken, whatever comes in between.
        let small = || texts_in("작은.srt", srt("작은 것").as_bytes(), None);
        let found = gather([texts("1.srt"), texts("2.srt"), small()].into_iter(), one + 200);
        assert_eq!((found.texts.iter().map(|t| t.file.as_str()).collect::<Vec<_>>(), found.is_short), (vec!["1.srt", "작은.srt"], true));
        assert!(!gather([texts("1.srt"), small()].into_iter(), one + 200).is_short);
    }

    /// A menu is still open when the list gets longer.
    #[test]
    fn choices_stay_what_they_are() {
        let mut captions = Captions::find(&Origin::File(PathBuf::from("없음.mp4")), Waker::none());
        wait(&mut captions, None);
        captions.inside = vec![Embedded { number: 0, language: "jpn".into(), ..Default::default() }];
        let japanese = captions.choices()[0].which;
        let found = Found { texts: texts_in("1.en.srt", srt("Hello").as_bytes(), Some("영어")), is_short: false };
        captions.take_over(found);
        assert_eq!(captions.choices().iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["영어", "일본어"]);
        assert!(captions.choose(japanese));
        assert_eq!(captions.choices().iter().find(|c| c.is_chosen).unwrap().label, "일본어");
    }

    trait TapFolder {
        fn tap_folder(self) -> PathBuf;
    }

    impl TapFolder for PathBuf {
        /// ffmpeg does not make any folders.
        fn tap_folder(self) -> PathBuf {
            std::fs::create_dir_all(self.parent().unwrap()).unwrap();
            self
        }
    }
}
