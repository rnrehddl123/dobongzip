//! A copy of the program that keeps everything in its own folder, for example on a USB stick. It is one if there is a file called
//! `DobongZip.ini` next to it.
//!
//! What others have in the registry is in that file then (see [`crate::registry`]), and whatever would lie in the folders of
//! Windows lies next to the program. Nothing is ever put anywhere else, also if the folder is write-protected: what is changed
//! then only counts until the program ends.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use dz_engine::error::os_message;
use dz_engine::lang::Text;
use dz_engine::streams::lock;
use dz_engine::{trf, util};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE};
use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, FindNextFileW, FILE_ATTRIBUTE_DIRECTORY, WIN32_FIND_DATAW};

use crate::config::Config;
use crate::setup::is_blocked;
use crate::{registry, update};

/// Says that a copy is portable, and holds its settings.
const FILE: &str = "DobongZip.ini";

/// What is still being written, see [`Portable::write`]. If that was interrupted, nobody can tell how much of it is there: it may end
/// after any line and still look like all of the settings.
const HALFWAY: &str = ".new";

/// What has arrived on the drive completely, and only has to get the name of the file.
const READY: &str = ".ready";

/// For whatever changes something in Windows.
pub const UNAVAILABLE: Text = Text("포터블 모드에서는 쓸 수 없습니다", "Not available in portable mode");

pub struct Portable {
    root: PathBuf,
    /// What could not be written, and what was in the file at that time. It counts for as long as that is still in there.
    unsaved: Mutex<Option<(Vec<u8>, Ini)>>,
}

static OWN: OnceLock<Portable> = OnceLock::new();

/// Looks whether this copy is portable. Has to come before anything is read or written. If that cannot be found out, nothing may be:
/// whoever has a portable copy does not want anything of it on this computer.
pub fn start() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let Some(own) = exe.parent().map_or(Ok(None), Portable::open)? else { return Ok(()) };
    dz_engine::set_cache_dir(own.cache());
    dz_engine::set_bundle_dir(own.root.join(update::COMPONENTS));
    util::set_temp_dir(own.temp());
    let _ = OWN.set(own);
    Ok(())
}

/// Why the program does not start then.
pub fn undecided(error: &io::Error) -> String {
    if is_torn(error) {
        return trf!(
            "설정을 저장하다가 중단되어 {FILE} 파일이 없고, 마지막 설정이 온전히 남아 있는지 알 수 없습니다.\n원하지 않는 기록을 남기지 않도록 도봉집을 열지 않았습니다.\n\n아래 파일의 이름을 {FILE}로 바꾸고 다시 열어 주세요. 읽을 수 있는 설정은 그대로 쓰이고, 빠진 설정은 기본값이 됩니다.\n\n{}",
            "Saving the settings was interrupted: there is no {FILE}, and it is not known whether the last settings are complete.\nDobongZip did not start, so that nothing is written down that you do not want.\n\nRename the file below to {FILE} and try again. Settings that can still be read are kept, and missing ones go back to their defaults.\n\n{}",
            error
        );
    }
    trf!(
        "{FILE} 파일을 확인하지 못해서 포터블 모드인지 알 수 없습니다.\n이 컴퓨터에 기록을 남기지 않도록 도봉집을 열지 않았습니다.\n\n드라이브가 제대로 연결되어 있는지 확인하고 다시 열어 주세요.\n\n{}",
        "{FILE} could not be checked, so it is not known whether this copy is portable.\nDobongZip did not start, so that nothing is left on this computer.\n\nMake sure that the drive is connected properly and try again.\n\n{}",
        os_message(error)
    )
}

/// Windows has looked, and there is no such file. After any other error, nobody knows.
fn is_absent(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32)
}

/// What is left of the settings may not be all of them. Windows has no error for that, so it is one without a number. The name is that
/// of the file with which somebody can go on, see [`undecided`].
fn torn(name: &OsStr) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, name.to_string_lossy())
}

fn is_torn(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData && error.raw_os_error().is_none()
}

/// Whether there is a file that makes this copy a portable one. `look` says whether there is a file with its name, and `is_halfway_there`
/// whether something in the folder says that there has to be one: a new one is just taking its place, or never got there.
///
/// Only a drive that says so has no such file. One that does not answer may do so in a moment, and if it never does, nobody knows.
fn is_marked(look: impl Fn() -> io::Result<bool>, is_halfway_there: impl Fn() -> io::Result<bool>) -> io::Result<bool> {
    let mut found = Ok(false);
    for wait in [0, 5, 20, 50, 100, 200, 400] {
        std::thread::sleep(Duration::from_millis(wait));
        found = look();
        if found.as_ref().is_err_and(is_absent) {
            found = is_halfway_there();
            if !matches!(found, Ok(false)) {
                continue;
            }
            // Something may have taken its place between the two looks.
            found = look();
            if found.as_ref().is_err_and(is_absent) {
                return Ok(false);
            }
        }
        if found.is_ok() {
            break;
        }
    }
    found
}

/// How a path is written into the settings. What lies in the folder of a portable copy is found again there when the stick has
/// got another letter.
pub fn to_text(path: &Path) -> String {
    current().and_then(|own| inside(&own.root, path)).unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// What was written like that.
pub fn to_path(text: &str) -> PathBuf {
    let rest = if text == "." { Some("") } else { text.strip_prefix(r".\").or(text.strip_prefix("./")) };
    match (current(), rest) {
        (Some(own), Some("")) => own.root.clone(),
        (Some(own), Some(rest)) => own.root.join(rest),
        _ => PathBuf::from(text),
    }
}

/// A path from this folder on, like ".\tools". `None` if it leads somewhere else.
fn inside(root: &Path, path: &Path) -> Option<String> {
    // As Windows compares them.
    let is_same_text = |a: &OsStr, b: &OsStr| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    let is_same = |a: Component, b: Component| match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => match (a.kind(), b.kind()) {
            (Prefix::Disk(a) | Prefix::VerbatimDisk(a), Prefix::Disk(b) | Prefix::VerbatimDisk(b)) => a.eq_ignore_ascii_case(&b),
            (Prefix::UNC(a, c) | Prefix::VerbatimUNC(a, c), Prefix::UNC(b, d) | Prefix::VerbatimUNC(b, d)) => is_same_text(a, b) && is_same_text(c, d),
            (a, b) => a == b,
        },
        (a, b) => is_same_text(a.as_os_str(), b.as_os_str()),
    };
    let mut rest = path.components();
    if !path.is_absolute() || !root.components().all(|own| rest.next().is_some_and(|there| is_same(own, there))) {
        return None;
    }
    let rest = rest.as_path().to_str()?;
    // That may lead out of it again.
    let leads_out = rest.split(['\\', '/']).any(|part| part == "..");
    (!leads_out).then(|| if rest.is_empty() { ".".to_string() } else { format!(r".\{rest}") })
}

/// `None` for a copy like any other.
pub fn current() -> Option<&'static Portable> {
    #[cfg(test)]
    if let Some(own) = tests::OWN.get() {
        return Some(own);
    }
    OWN.get()
}

pub fn is_on() -> bool {
    current().is_some()
}

/// Where things go that are kept: %LOCALAPPDATA%\DobongZip, unless this copy is portable.
pub fn data() -> PathBuf {
    current().map_or_else(util::app_data_dir, |own| own.root.join("data"))
}

/// Where things go that are only needed for a while. A portable copy may have to make this folder first.
pub fn temp() -> PathBuf {
    current().map_or_else(std::env::temp_dir, Portable::temp)
}

/// Removes the folder for temporary files if nothing is left in it.
pub fn tidy() {
    if let Some(own) = current() {
        let _ = fs::remove_dir(own.temp());
    }
}

/// Deletes what is left of settings that were being written when the computer was switched off. If there is nothing else, it is all
/// that says that this copy is portable, and it gets its name instead.
pub fn clean_up() {
    const UNUSED: Duration = Duration::from_secs(600);
    let Some(own) = current() else { return };
    let Some(_turn) = own.turn() else { return };
    let _ = own.restore();
    if !fs::metadata(own.file()).is_ok_and(|m| m.is_file()) {
        return;
    }
    for ending in [HALFWAY, READY] {
        for path in Halfway::in_folder(&own.root, ending).into_iter().flatten().flatten() {
            let is_old = fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|m| m.elapsed().is_ok_and(|age| age > UNUSED));
            if is_old {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Whether [`Portable::write`] may have made a file with this name and ending.
fn is_halfway(name: &str, ending: &str) -> bool {
    name.strip_prefix(FILE).and_then(|rest| rest.strip_prefix('.')?.strip_suffix(ending)).is_some_and(util::is_unique_id)
}

/// Whether settings that are [`READY`] are still what [`Portable::write`] has written, as far as they tell. A drive that was pulled out
/// may have kept the length of a file and nothing of what was in it. For what is only [`HALFWAY`] there, this proves nothing.
fn is_whole(data: &[u8]) -> bool {
    data.ends_with(b"\r\n") && std::str::from_utf8(data).is_ok_and(|text| !text.contains(|c: char| c.is_ascii_control() && !"\r\n\t".contains(c)))
}

/// The files in a folder that were not given their name yet, with one of the two endings. Windows only looks for names like that, because there may be thousands
/// of others in a folder for downloads, and it is not asked for the next one before somebody wants it.
struct Halfway<'a> {
    folder: &'a Path,
    ending: &'static str,
    /// `None` when there are no more.
    search: Option<HANDLE>,
    found: WIN32_FIND_DATAW,
    /// Windows finds the first one when the search begins.
    is_first: bool,
}

impl Halfway<'_> {
    /// Fails if the folder cannot be looked through. That does not mean that there are none.
    fn in_folder<'a>(folder: &'a Path, ending: &'static str) -> io::Result<Halfway<'a>> {
        let pattern = for_windows(&folder.join(format!("{FILE}.*{ending}")));
        let mut found = WIN32_FIND_DATAW::default();
        let search = match unsafe { FindFirstFileW(PCWSTR(pattern.as_ptr()), &mut found) }.map_err(as_io) {
            Ok(search) => Some(search),
            Err(error) if is_absent(&error) || is_end(&error) => None,
            Err(error) => return Err(error),
        };
        Ok(Halfway { folder, ending, search, found, is_first: true })
    }
}

impl Iterator for Halfway<'_> {
    type Item = io::Result<PathBuf>;

    fn next(&mut self) -> Option<io::Result<PathBuf>> {
        loop {
            let search = self.search?;
            if !std::mem::take(&mut self.is_first) {
                if let Err(error) = unsafe { FindNextFileW(search, &mut self.found) }.map_err(as_io) {
                    self.close();
                    return (!is_end(&error)).then_some(Err(error));
                }
            }
            #[cfg(test)]
            tests::LOOKED_AT.set(tests::LOOKED_AT.get() + 1);
            let name = OsString::from_wide(self.found.cFileName.split(|unit| *unit == 0).next().unwrap_or_default());
            let is_folder = self.found.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            // The pattern alone is not enough, somebody may have a file of their own with a name like that.
            if !is_folder && is_halfway(&name.to_string_lossy(), self.ending) {
                return Some(Ok(self.folder.join(name)));
            }
        }
    }
}

impl Halfway<'_> {
    fn close(&mut self) {
        if let Some(search) = self.search.take() {
            let _ = unsafe { FindClose(search) };
        }
    }
}

impl Drop for Halfway<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

fn as_io(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(error.code().0 & 0xFFFF)
}

fn is_end(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_NO_MORE_FILES.0 as i32)
}

/// Ends with a zero. A long path is written in the way in which Windows takes it on every computer, like the standard library does it.
fn for_windows(path: &Path) -> Vec<u16> {
    const LONG: usize = 248;
    let text = path.as_os_str();
    let start = match text.to_string_lossy() {
        text if text.encode_utf16().count() < LONG || text.starts_with(r"\\?\") => None,
        text if text.starts_with(r"\\") => Some((r"\\?\UNC\", 2)),
        _ => Some((r"\\?\", 0)),
    };
    let (start, left_out) = start.unwrap_or_default();
    start.encode_utf16().chain(text.encode_wide().skip(left_out)).chain([0]).collect()
}
impl Portable {
    /// The copy in this folder, if it is a portable one. Fails if nobody knows, see [`is_marked`].
    fn find(folder: &Path) -> io::Result<Option<Portable>> {
        let look = || fs::metadata(folder.join(FILE)).map(|m| m.is_file());
        // The first one is enough.
        let is_there = |ending| -> io::Result<bool> { Ok(Halfway::in_folder(folder, ending)?.next().transpose()?.is_some()) };
        // In the order in which a file gets these endings, so that it is not missed if that happens between the two looks.
        let is_halfway_there = || Ok(is_there(HALFWAY)? || is_there(READY)?);
        Ok(is_marked(look, is_halfway_there)?.then(|| Portable { root: folder.to_path_buf(), unsaved: Mutex::default() }))
    }

    /// The same for starting with it. Fails as well if its settings are not to be had: they may say that nothing is to be written down.
    fn open(folder: &Path) -> io::Result<Option<Portable>> {
        let Some(own) = Portable::find(folder)? else { return Ok(None) };
        if fs::metadata(own.file()).is_err_and(|e| is_absent(&e)) {
            own.contents()?;
        }
        Ok(Some(own))
    }

    /// The folder of the program.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn temp(&self) -> PathBuf {
        self.root.join("temp")
    }

    /// For the library of the engine.
    fn cache(&self) -> PathBuf {
        self.root.join("data").join("cache")
    }

    fn file(&self) -> PathBuf {
        self.root.join(FILE)
    }

    /// Whether changes are lost when the program ends, because nothing can be written here.
    pub fn is_stuck(&self) -> bool {
        lock(&self.unsaved).is_some()
    }

    /// Everything in the file, or nothing if somebody has deleted it.
    fn bytes(&self) -> io::Result<Vec<u8>> {
        self.contents().or_else(|e| if is_absent(&e) { Ok(Vec::new()) } else { Err(e) })
    }

    /// On some drives the file is gone for a moment while another window puts a new one in its place. If that was interrupted, the
    /// settings are in the new one.
    fn contents(&self) -> io::Result<Vec<u8>> {
        let mut found = Ok(Vec::new());
        for wait in [0, 5, 20, 50] {
            std::thread::sleep(Duration::from_millis(wait));
            found = fs::read(self.file());
            if found.as_ref().is_err_and(is_absent) {
                match self.leftover() {
                    Ok(None) => {}
                    Ok(Some((_, data))) => found = Ok(data),
                    // It has just got its name. That is not the same as if there had never been one.
                    Err(error) if is_absent(&error) => found = Err(io::ErrorKind::Interrupted.into()),
                    Err(error) => found = Err(error),
                }
            }
            if found.is_ok() {
                break;
            }
        }
        found
    }

    /// The last settings that did not get their name, and where they are. They only count if there is no file with that name. Fails if
    /// they may not be complete.
    ///
    /// Anything that is only [`HALFWAY`] there is reason enough for that, whatever else there is: what is missing in it may be that
    /// nothing is to be written down. Which one is newer does not help, because the next computer may have another time.
    fn leftover(&self) -> io::Result<Option<(PathBuf, Vec<u8>)>> {
        // When it was written is a part of the name, always with the same number of digits.
        let time = |path: &PathBuf| path.file_name().and_then(|name| name.to_str()?.split('-').nth(1).map(str::to_string));
        let last = |ending| -> io::Result<Option<PathBuf>> { Ok(Halfway::in_folder(&self.root, ending)?.collect::<io::Result<Vec<_>>>()?.into_iter().max_by_key(time)) };
        // In the same order as in [`Portable::find`].
        let (halfway, ready) = (last(HALFWAY)?, last(READY)?);
        let ready = ready.map(|path| fs::read(&path).map(|data| (path, data))).transpose()?;
        let path = match (halfway, ready) {
            (None, None) => return Ok(None),
            (None, Some((path, data))) if is_whole(&data) => return Ok(Some((path, data))),
            // Whoever has to choose is better off with the one that is complete.
            (Some(_), Some((path, data))) if is_whole(&data) => path,
            (Some(path), _) | (None, Some((path, _))) => path,
        };
        Err(torn(path.file_name().unwrap_or_default()))
    }

    /// Finishes what was interrupted, if there is no file with settings. Only for whose turn it is.
    fn restore(&self) -> io::Result<()> {
        if !fs::metadata(self.file()).is_err_and(|e| is_absent(&e)) {
            return Ok(());
        }
        self.leftover()?.map_or(Ok(()), |(path, _)| self.give_name(&path))
    }
    /// The settings as they are now. `None` if they could not be read.
    pub fn read(&self) -> Option<Ini> {
        let there = self.bytes().ok()?;
        Some(self.settings(&there))
    }

    fn settings(&self, there: &[u8]) -> Ini {
        match &*lock(&self.unsaved) {
            Some((before, settings)) if before == there => settings.clone(),
            _ => Ini::parse(there),
        }
    }

    /// Changes settings. Other windows wait for their turn meanwhile, so that nothing of theirs gets lost. False if the settings
    /// could not even be read. If they only could not be written, this process goes on with them anyway.
    pub fn change(&self, change: impl FnOnce(&mut Ini)) -> bool {
        self.change_if(Self::bytes, |_| true, change)
    }

    /// The same for what is only written down as long as nobody has forbidden it. The answer to that is in the same file, and it has to
    /// be as new as what is changed. If there is no answer, nothing is written down.
    pub fn record(&self, change: impl FnOnce(&mut Ini)) -> bool {
        self.change_if(Self::contents, |settings| !Config::of(settings).no_records, change)
    }

    fn change_if(&self, read: impl Fn(&Self) -> io::Result<Vec<u8>>, may_change: impl Fn(&Ini) -> bool, change: impl FnOnce(&mut Ini)) -> bool {
        if registry::FROZEN.load(Ordering::Relaxed) {
            return false;
        }
        let Some(_turn) = self.turn() else { return false };
        // If it does not work, the settings can be read from where they are, unless they are not complete.
        let _ = self.restore();
        let Ok(there) = read(self) else { return false };
        let before = self.settings(&there);
        if !may_change(&before) {
            return false;
        }
        let mut settings = before.clone();
        change(&mut settings);
        if settings != before {
            let written = self.write(&settings.to_text());
            *lock(&self.unsaved) = written.is_err().then_some((there, settings));
        }
        true
    }

    /// Only one window at a time changes the files, until this is dropped.
    fn turn(&self) -> Option<util::Exclusive> {
        let name = format!("portable-{:x}", util::fnv1a(self.file().to_string_lossy().to_lowercase().as_bytes()));
        let since = Instant::now();
        util::Exclusive::take(&name, || since.elapsed() < Duration::from_secs(5))
    }

    /// In one step, so that there is always a whole file, whatever happens.
    fn write(&self, text: &str) -> io::Result<()> {
        let file = self.file();
        if file.metadata().is_ok_and(|m| m.permissions().readonly()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // There is always a file with that name while a new one is being written. On some drives the old one goes away before the new
        // one has its name, but that one is READY by then. That is what [`Portable::leftover`] relies on.
        if fs::metadata(&file).is_err_and(|e| is_absent(&e)) {
            if self.leftover()?.is_some() {
                // It could not get its name a moment ago, see [`Portable::restore`].
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            File::create_new(&file)?;
        }
        let ready = self.prepare(text)?;
        self.give_name(&ready).inspect_err(|_| self.discard(&ready))
    }

    /// Writes a new file next to the old one. It is only called [`READY`] when all of it is on the drive.
    fn prepare(&self, text: &str) -> io::Result<PathBuf> {
        let id = util::unique_id();
        let [new, ready] = [HALFWAY, READY].map(|ending| self.root.join(format!("{FILE}.{id}{ending}")));
        let written = File::create_new(&new).and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            // Whoever pulls out the stick a moment later finds either the old settings or the new ones.
            file.sync_all()
        });
        written.and_then(|()| rename(&new, &ready)).inspect_err(|_| self.discard(&new))?;
        Ok(ready)
    }

    /// Deletes a new file that is of no use. If the old one is gone all the same, this is all there is, and it stays.
    fn discard(&self, new: &Path) {
        if fs::metadata(self.file()).is_ok() {
            let _ = fs::remove_file(new);
        }
    }

    fn give_name(&self, new: &Path) -> io::Result<()> {
        rename(new, &self.file())
    }
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let mut done = fs::rename(from, to);
    // Another window may be reading, or a virus scanner.
    for wait in [5, 10, 20, 50, 100, 200] {
        if !done.as_ref().is_err_and(is_blocked) {
            break;
        }
        std::thread::sleep(Duration::from_millis(wait));
        done = fs::rename(from, to);
    }
    done
}

// ---- the file ----

/// Single settings are in this section, and every list has one of its own.
const MAIN: &str = "DobongZip";

/// Settings as people can read them. Whatever they have written in between stays there.
#[derive(Clone, Debug, PartialEq)]
pub struct Ini(Vec<Section>);

#[derive(Clone, Debug, Default, PartialEq)]
struct Section {
    /// Empty for what comes before the first one.
    name: String,
    lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq)]
enum Line {
    Value(String, String),
    /// A comment, an empty line, or something that means nothing.
    Other(String),
}

impl Default for Ini {
    fn default() -> Ini {
        Ini(vec![Section::default()])
    }
}

impl Section {
    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// Whoever writes a setting into an empty file may not know of sections.
    fn is_main(&self) -> bool {
        self.name.is_empty() || self.is(MAIN)
    }

    fn values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lines.iter().filter_map(|line| if let Line::Value(name, value) = line { Some((name.as_str(), value.as_str())) } else { None })
    }
}

impl Ini {
    /// Takes what can be read, whatever else is in there.
    pub fn parse(data: &[u8]) -> Ini {
        let mut ini = Ini::default();
        let mut at = 0;
        for line in decode(data).lines().map(|line| line.trim_matches(BLANK)) {
            // Nobody writes these, but they are what is left after a drive was damaged.
            if line.contains(|c: char| c.is_ascii_control() && c != '\t') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
                let name = name.trim_matches(BLANK);
                at = ini.0.iter().position(|section| section.is(name)).unwrap_or(ini.0.len());
                if at == ini.0.len() {
                    ini.0.push(Section { name: name.to_string(), lines: Vec::new() });
                }
                continue;
            }
            let value = line.split_once('=').filter(|_| !line.starts_with([';', '#', '=']));
            ini.0[at].lines.push(match value {
                Some((name, value)) => Line::Value(unescape(name.trim_matches(BLANK)), unescape(value.trim_matches(BLANK))),
                None => Line::Other(line.to_string()),
            });
        }
        // There is an empty line in front of every section anyway.
        for section in &mut ini.0 {
            let end = section.lines.iter().rposition(|line| *line != Line::Other(String::new())).map_or(0, |last| last + 1);
            section.lines.truncate(end);
        }
        ini
    }

    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for section in &self.0 {
            if !section.name.is_empty() {
                text += &format!("{}[{}]\r\n", if text.is_empty() { "" } else { "\r\n" }, section.name);
            }
            for line in &section.lines {
                match line {
                    Line::Value(name, value) => text += &format!("{}={}\r\n", escape(name).replace('=', "%3D"), escape(value)),
                    Line::Other(line) => text += &format!("{line}\r\n"),
                }
            }
        }
        text
    }

    /// A single setting.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().filter(|s| s.is_main()).flat_map(Section::values).find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| value)
    }

    pub fn set(&mut self, name: &str, value: &str) {
        let mut value = Some(value.to_string());
        self.keep_values(name, |old| value.take().map(|new| *old = new).is_some());
        let Some(value) = value else { return };
        let at = self.0.iter().position(|section| section.is(MAIN)).unwrap_or_else(|| {
            self.0.insert(1, Section { name: MAIN.to_string(), lines: Vec::new() });
            1
        });
        self.0[at].lines.push(Line::Value(name.to_string(), value));
    }

    /// Goes through all settings with this name, which are more than one only if somebody has written them there.
    fn keep_values(&mut self, name: &str, mut keep: impl FnMut(&mut String) -> bool) {
        for section in self.0.iter_mut().filter(|section| section.is_main()) {
            section.lines.retain_mut(|line| match line {
                Line::Value(n, value) if n.eq_ignore_ascii_case(name) => keep(value),
                _ => true,
            });
        }
    }

    /// In the order in which they are there. The numbers in front of them only make it an ordinary file.
    pub fn list(&self, name: &str) -> Option<Vec<String>> {
        let section = self.0.iter().find(|section| section.is(name))?;
        Some(section.values().filter(|(_, value)| !value.is_empty()).map(|(_, value)| value.to_string()).collect())
    }

    pub fn set_list(&mut self, name: &str, list: &[String]) {
        let at = self.0.iter().position(|section| section.is(name)).unwrap_or_else(|| {
            self.0.push(Section { name: name.to_string(), lines: Vec::new() });
            self.0.len() - 1
        });
        let lines = &mut self.0[at].lines;
        lines.retain(|line| matches!(line, Line::Other(_)));
        lines.extend(list.iter().enumerate().map(|(i, value)| Line::Value((i + 1).to_string(), value.clone())));
    }

    /// A single setting or a list.
    pub fn remove(&mut self, name: &str) {
        self.keep_values(name, |_| false);
        self.0.retain(|section| section.is_main() || !section.is(name));
    }
}

const BLANK: [char; 2] = [' ', '\t'];

/// Editors of older versions of Windows may have saved it in their own way.
fn decode(data: &[u8]) -> String {
    if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest.as_chunks().0.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
        return String::from_utf16_lossy(&units);
    }
    let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    // One line that cannot be read does not spoil the others.
    let lines: Vec<&str> = data.split(|byte| *byte == b'\n').filter_map(|line| std::str::from_utf8(line).ok()).collect();
    lines.join("\n")
}

/// The character that "%0A" stands for.
fn escaped(text: &str) -> Option<char> {
    let digits = text.strip_prefix('%')?.get(..2).filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))?;
    u8::from_str_radix(digits, 16).ok().filter(u8::is_ascii).map(char::from)
}

/// Paths stay as they are, because nothing in them has a meaning here. Only what would get lost is written like in an address.
fn escape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for (at, c) in value.char_indices() {
        let is_edge = at == 0 || at + c.len_utf8() == value.len();
        let is_mark = at == 0 && [';', '#', '['].contains(&c);
        if c.is_ascii_control() || is_edge && BLANK.contains(&c) || is_mark || escaped(&value[at..]).is_some() {
            text += &format!("%{:02X}", c as u32);
        } else {
            text.push(c);
        }
    }
    text
}

fn unescape(text: &str) -> String {
    let (mut value, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(c) = rest.chars().next() {
        let found = escaped(rest);
        value.push(found.unwrap_or(c));
        rest = &rest[if found.is_some() { 3 } else { c.len_utf8() }..];
    }
    value
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::os::windows::fs::OpenOptionsExt;
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

    use super::*;
    use crate::config::{self, Book, Config, Design, Reading, KEY};
    use crate::registry::Found;
    use crate::session::Session;
    use crate::{crash, ffmpeg, setup, typeface, update};

    thread_local! {
        /// The copy that a test has made for itself. All others go on as if there were none.
        pub static OWN: Cell<Option<&'static Portable>> = const { Cell::new(None) };
        /// How many files Windows has named to [`Halfway`].
        pub static LOOKED_AT: Cell<usize> = const { Cell::new(0) };
    }

    /// An empty folder with a path that is not easy, which is deleted afterwards.
    fn with_folder(work: impl FnOnce(&Path)) {
        let folder = std::env::temp_dir().join(format!("dz-portable-{}", util::unique_id())).join("내 = 도구 100%");
        fs::create_dir_all(&folder).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| work(&folder)));
        OWN.set(None);
        let _ = util::remove_tree(folder.parent().unwrap());
        result.unwrap_or_else(|e| resume_unwind(e));
    }

    /// Runs as a portable copy in a folder of its own. Neither the registry nor the folder of the tests has anything to do with it.
    pub fn with_portable(ini: &[u8], work: impl FnOnce(&'static Portable)) {
        with_folder(|folder| {
            fs::write(folder.join(FILE), ini).unwrap();
            let own: &'static Portable = Box::leak(Box::new(Portable::find(folder).unwrap().unwrap()));
            OWN.set(Some(own));
            work(own);
        });
    }

    /// Nothing can be written to it, like to a stick with a switch for that.
    fn protect(own: &Portable, on: bool) {
        set_rights(own.root(), if on { ["/deny", "*S-1-1-0:(OI)(CI)(WD,AD,WEA,WA,DC,DE)"] } else { ALLOWED });
    }

    /// Takes back what was denied.
    const ALLOWED: [&str; 2] = ["/remove:d", "*S-1-1-0"];

    fn set_rights(folder: &Path, rights: [&str; 2]) {
        let done = std::process::Command::new("icacls").arg(folder).args(rights).output().unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    const ENDINGS: [&str; 2] = [HALFWAY, READY];

    /// Settings that did not get their name, an hour ago.
    fn leave(folder: &Path, ending: &str, data: &[u8]) -> PathBuf {
        let path = folder.join(format!("{FILE}.{}{ending}", util::unique_id()));
        fs::write(&path, data).unwrap();
        File::options().write(true).open(&path).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
        // The next one is a later one.
        std::thread::sleep(Duration::from_millis(1));
        path
    }

    /// As if the program was started in this folder. It stays there until this is called again or the test is over.
    fn start_in(folder: &Path) -> &'static Portable {
        let own: &'static Portable = Box::leak(Box::new(Portable::open(folder).unwrap().expect("this is a portable copy")));
        OWN.set(Some(own));
        own
    }

    /// Until this is dropped, nobody else can read the file.
    fn hold(file: &Path) -> File {
        fs::OpenOptions::new().read(true).share_mode(0).open(file).unwrap()
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn book(own: u64, page: usize) -> Book {
        Book { own, series: 7, page, mode: config::PageMode::Comic, right_to_left: false, alone: vec![0], percent: Some(9), is_clear: false, cover: None, is_old: false, print: None }
    }

    #[test]
    fn the_file_next_to_the_program_decides() {
        with_folder(|folder| {
            let find = || Portable::find(folder).unwrap().map(|own| own.root().to_path_buf());
            assert!(find().is_none() && !is_on());
            fs::create_dir(folder.join(FILE)).unwrap();
            assert!(find().is_none(), "a folder is no file");
            fs::remove_dir(folder.join(FILE)).unwrap();
            // Nobody pays for that with waiting.
            let since = Instant::now();
            fs::write(folder.join("DobongZip.ini.mine.new"), "").unwrap();
            fs::write(folder.join("DobongZip.ini.mine.ready"), "").unwrap();
            assert!((0..5).all(|_| find().is_none()) && since.elapsed() < Duration::from_secs(2));
            // The new settings never got their name, because the stick was pulled out.
            for ending in ENDINGS {
                let halfway = leave(folder, ending, b"");
                assert_eq!(find().as_deref(), Some(folder));
                fs::remove_file(halfway).unwrap();
            }
            // An empty one is enough.
            fs::write(folder.join(FILE), "").unwrap();
            assert_eq!(find().as_deref(), Some(folder));
            // Whoever reads it at the moment does not have to share it.
            let held = hold(&folder.join(FILE));
            assert_eq!(find().as_deref(), Some(folder));
            drop(held);
            // Neither the file nor the folder is there.
            assert!(Portable::find(&folder.join("gone")).is_err_and(|e| undecided(&e).contains(FILE)));
        });
    }

    /// Otherwise a portable copy would write everything into the folders of Windows from then on.
    #[test]
    fn a_drive_that_does_not_answer_is_no_answer() {
        let error = |code: i32| Err(io::Error::from_raw_os_error(code));
        // What Windows says one time after the other, and whether there is a trace of the file.
        let decide = |answers: &[Result<bool, i32>], is_halfway_there: Result<bool, i32>| {
            let asked = Cell::new(0);
            let look = || answers[asked.replace(asked.get() + 1).min(answers.len() - 1)].or_else(error);
            let decided = is_marked(look, || is_halfway_there.or_else(error));
            (decided.map_err(|e| e.raw_os_error().unwrap()), asked.get())
        };
        const ABSENT: Result<bool, i32> = Err(2);
        assert_eq!(decide(&[Ok(true)], Ok(false)), (Ok(true), 1));
        assert_eq!(decide(&[Ok(false)], Ok(false)), (Ok(false), 1));
        assert_eq!(decide(&[ABSENT], Ok(false)), (Ok(false), 2));
        // No such path, access denied, not ready, in use, a network that is gone, and a device that does not work.
        for code in [3, 5, 21, 32, 53, 1117] {
            assert_eq!(decide(&[Err(code)], Ok(false)), (Err(code), 7));
            assert_eq!(decide(&[Err(code), Err(code), Ok(true)], Ok(false)), (Ok(true), 3));
            assert_eq!(decide(&[Err(code), ABSENT], Ok(false)), (Ok(false), 3));
            // The folder is not to be read either.
            assert_eq!(decide(&[ABSENT], Err(code)), (Err(code), 7));
        }
        // Another window is just putting a new one there.
        assert_eq!(decide(&[ABSENT, Ok(true)], Ok(false)), (Ok(true), 2));
        assert_eq!(decide(&[ABSENT, ABSENT, Ok(true)], Ok(true)), (Ok(true), 3));
        assert_eq!(decide(&[ABSENT], Ok(true)), (Ok(true), 7));
    }

    const LEFT: &[u8] = b"[DobongZip]\r\nTile=200\r\nNoRecords=1\r\n";

    /// The stick was pulled out after the old settings were gone and before the new ones had their name.
    #[test]
    fn an_interrupted_save_does_not_end_the_portable_mode() {
        let left = Config { tile: 200, no_records: true, ..Config::default() };
        with_folder(|folder| {
            leave(folder, READY, LEFT);
            start_in(folder);
            assert_eq!(Config::load(), left);
            clean_up();
            // Nothing is changed before the program ends, and then it is started again.
            for _ in 0..2 {
                assert_eq!((names(folder), fs::read(folder.join(FILE)).unwrap()), (vec![FILE.to_string()], LEFT.to_vec()));
                start_in(folder);
                assert_eq!(Config::load(), left);
                clean_up();
            }
        });
        // Something is changed right after that, or even before it.
        for is_clean in [true, false] {
            with_folder(|folder| {
                leave(folder, READY, LEFT);
                start_in(folder);
                if is_clean {
                    clean_up();
                }
                config::add_recent(Path::new(r"D:\secret.zip"));
                Config::update(|c| c.flip = false);
                assert_eq!(fs::read_to_string(folder.join(FILE)).unwrap(), "[DobongZip]\r\nTile=200\r\nNoRecords=1\r\nFlip=0\r\n");
                assert_eq!(names(folder), [FILE]);
            });
        }
        // Only the last one counts, and the others go away as soon as it has its name.
        with_folder(|folder| {
            for data in [b"[DobongZip]\r\nTi".as_slice(), b"[DobongZip]\r\nTile=90\r\n", LEFT] {
                leave(folder, READY, data);
            }
            start_in(folder);
            assert_eq!(Config::load(), left);
            clean_up();
            assert_eq!((names(folder), Config::load()), (vec![FILE.to_string()], left.clone()));
        });
        // It cannot get its name on a stick that is write-protected by now.
        with_folder(|folder| {
            let halfway = leave(folder, READY, LEFT);
            let own = start_in(folder);
            protect(own, true);
            let result = catch_unwind(AssertUnwindSafe(|| {
                clean_up();
                start_in(folder);
                assert_eq!(Config::load(), left);
                Config::update(|c| c.flip = false);
                assert_eq!(Config::load(), Config { flip: false, ..left.clone() });
                assert!(current().unwrap().is_stuck());
            }));
            protect(own, false);
            result.unwrap_or_else(|e| resume_unwind(e));
            assert_eq!((names(folder).len(), fs::read(halfway).unwrap()), (1, LEFT.to_vec()));
        });
    }

    /// Whatever they said, for example that nothing is to be written down, is not replaced by settings that do not say it.
    #[test]
    fn settings_that_are_not_complete_are_not_replaced() {
        let damaged = [b"".as_slice(), b"[DobongZip]\r\nNoReco", b"[DobongZip]\r\nTile=200", &[0; 40], b"[DobongZip]\r\n\0\0\0\0\r\n", b"Tile=200\r\n\xff\r\n"];
        // These look like all of the settings, and the last one is. Nobody knows as long as it was not said.
        let cut = [&LEFT[..13], &LEFT[..23], LEFT];
        assert!(cut.iter().all(|data| data.ends_with(b"\r\n") && is_whole(data)));
        let all = damaged.iter().flat_map(|data| ENDINGS.map(|ending| (*data, ending))).chain(cut.map(|data| (data, HALFWAY)));
        for (torn, ending) in all {
            with_folder(|folder| {
                let halfway = leave(folder, ending, torn);
                let error = Portable::open(folder).err().expect("the program does not start with that");
                assert!(undecided(&error).contains(halfway.file_name().unwrap().to_str().unwrap()), "{error}");
                // It may also happen while the program runs.
                let own: &'static Portable = Box::leak(Box::new(Portable::find(folder).unwrap().unwrap()));
                OWN.set(Some(own));
                clean_up();
                assert!(own.read().is_none() && !own.change(|ini| ini.set("Tile", "90")));
                config::add_recent(Path::new(r"D:\a.zip"));
                clean_up();
                assert_eq!((names(folder).len(), fs::read(&halfway).unwrap()), (1, torn.to_vec()));
                assert!(Portable::open(folder).is_err());
                // What the message says.
                fs::rename(&halfway, folder.join(FILE)).unwrap();
                start_in(folder);
                Config::update(|c| c.tile = 90);
                assert_eq!((Config::load().tile, names(folder)), (90, vec![FILE.to_string()]));
            });
        }
    }

    /// The settings that were complete are not lost to newer ones that may not be, and the other way round.
    #[test]
    fn nothing_is_chosen_while_one_of_them_may_not_be_complete() {
        // In the middle of a line, after one, and after the last one.
        for (cut, is_ready_older) in [(18, true), (23, true), (LEFT.len(), true), (23, false)] {
            with_folder(|folder| {
                let ready_first = is_ready_older.then(|| leave(folder, READY, LEFT));
                let halfway = leave(folder, HALFWAY, &LEFT[..cut]);
                let ready = ready_first.unwrap_or_else(|| leave(folder, READY, LEFT));
                let there = names(folder);
                // The program is started again and again, and each time it may also happen while it runs.
                for _ in 0..2 {
                    let error = Portable::open(folder).err().expect("the program does not start with that");
                    assert!(is_torn(&error) && undecided(&error).contains(ready.file_name().unwrap().to_str().unwrap()), "{error}");
                    let own: &'static Portable = Box::leak(Box::new(Portable::find(folder).unwrap().expect("this is still a portable copy")));
                    OWN.set(Some(own));
                    clean_up();
                    config::add_recent(Path::new(r"D:\secret.zip"));
                    config::remember_folder(Path::new(r"D:\"));
                    Config::update(|c| c.tile = 90);
                    assert!(own.read().is_none() && own.write("Tile=90\r\n").is_err());
                    clean_up();
                    assert_eq!((names(folder), fs::read(&ready).unwrap(), fs::read(&halfway).unwrap()), (there.clone(), LEFT.to_vec(), LEFT[..cut].to_vec()));
                }
                // What the message says.
                fs::rename(&ready, folder.join(FILE)).unwrap();
                start_in(folder);
                config::add_recent(Path::new(r"D:\secret.zip"));
                clean_up();
                assert_eq!((names(folder), fs::read(folder.join(FILE)).unwrap()), (vec![FILE.to_string()], LEFT.to_vec()));
            });
        }
    }

    /// The other tests leave files like the ones that this makes.
    #[test]
    fn new_settings_are_ready_before_they_get_their_name() {
        with_portable(b"Tile=90\r\n", |own| {
            let ready = own.prepare(std::str::from_utf8(LEFT).unwrap()).unwrap();
            let name = ready.file_name().unwrap().to_str().unwrap().to_string();
            assert!(is_halfway(&name, READY) && !is_halfway(&name, HALFWAY));
            // The old ones count until then.
            assert_eq!((names(own.root()), Config::load().tile), (vec![FILE.to_string(), name], 90));
            // The drive takes the old ones away first, and that is all it gets done.
            fs::remove_file(own.file()).unwrap();
            start_in(own.root());
            assert_eq!(Config::load(), Config { tile: 200, no_records: true, ..Config::default() });
            clean_up();
            assert_eq!((names(own.root()), fs::read(own.file()).unwrap()), (vec![FILE.to_string()], LEFT.to_vec()));
            // Somebody holds the old ones for so long that the new ones never get their name. They do not stay behind.
            let held = hold(&own.file());
            assert!(own.write("Tile=104\r\n").is_err());
            drop(held);
            assert_eq!((names(own.root()), fs::read(own.file()).unwrap()), (vec![FILE.to_string()], LEFT.to_vec()));
        });
    }

    /// Windows says that there is no such file, but not what else there is.
    #[test]
    fn a_folder_that_cannot_be_listed_is_no_answer() {
        with_folder(|folder| {
            leave(folder, READY, b"[DobongZip]\r\nNoRecords=1\r\n");
            let listed = |own: &Portable| (own.read().is_some(), own.change(|ini| ini.set("Tile", "90")));
            let own = Portable::find(folder).unwrap().unwrap();
            set_rights(folder, ["/deny", "*S-1-1-0:(RD)"]);
            let result = catch_unwind(AssertUnwindSafe(|| {
                assert!(fs::metadata(folder.join(FILE)).is_err_and(|e| is_absent(&e)), "only the list is denied");
                let code = Portable::find(folder).err().and_then(|e| e.raw_os_error());
                assert_eq!((code, listed(&own)), (Some(5), (false, false)));
            }));
            set_rights(folder, ALLOWED);
            result.unwrap_or_else(|e| resume_unwind(e));
            assert_eq!(names(folder).len(), 1);
            // Nobody has to list anything if the file is there.
            fs::write(folder.join(FILE), "").unwrap();
            set_rights(folder, ["/deny", "*S-1-1-0:(RD)"]);
            let is_found = Portable::open(folder).map(|own| own.is_some());
            set_rights(folder, ALLOWED);
            assert!(is_found.unwrap());
        });
    }

    /// The program may lie among thousands of downloads.
    #[test]
    fn only_files_with_such_a_name_are_looked_at() {
        let looked_at = |folder: &Path| {
            LOOKED_AT.set(0);
            (Portable::find(folder).unwrap().is_some(), LOOKED_AT.get())
        };
        with_folder(|folder| {
            for i in 0..300 {
                fs::write(folder.join(format!("{i}.new")), "").unwrap();
                fs::write(folder.join(format!("{i}.ready")), "").unwrap();
                fs::write(folder.join(format!("DobongZip.{i}.ini")), "").unwrap();
            }
            assert_eq!(looked_at(folder), (false, 0));
            // Those of somebody else, and a folder.
            for ending in ENDINGS {
                fs::write(folder.join(format!("DobongZip.ini.mine{ending}")), "").unwrap();
                fs::create_dir(folder.join(format!("{FILE}.{}{ending}", util::unique_id()))).unwrap();
            }
            assert_eq!(looked_at(folder), (false, 4));
            for ending in ENDINGS {
                for _ in 0..50 {
                    fs::write(folder.join(format!("{FILE}.{}{ending}", util::unique_id())), "").unwrap();
                }
                LOOKED_AT.set(0);
                assert!(Halfway::in_folder(folder, ending).unwrap().next().unwrap().is_ok());
                assert!((1..=3).contains(&LOOKED_AT.get()), "{}", LOOKED_AT.get());
                assert_eq!(Halfway::in_folder(folder, ending).unwrap().map(Result::unwrap).count(), 50);
            }
            // The file itself is found without any of that.
            fs::write(folder.join(FILE), "").unwrap();
            assert_eq!(looked_at(folder), (true, 0));
        });
        // Longer than what Windows takes as it is.
        with_folder(|folder| {
            let deep = folder.join("a".repeat(120)).join("b".repeat(120));
            fs::create_dir_all(&deep).unwrap();
            assert_eq!(looked_at(&deep), (false, 0));
            leave(&deep, READY, b"Tile=200\r\n");
            assert!(looked_at(&deep).0 && Portable::open(&deep).unwrap().is_some());
        });
        let text = |path: &str| String::from_utf16(&for_windows(Path::new(path))).unwrap();
        let long = "a".repeat(250);
        assert_eq!(text(r"C:\a"), "C:\\a\0");
        assert_eq!([text(&format!(r"C:\{long}")), text(&format!(r"\\s\t\{long}")), text(&format!(r"\\?\C:\{long}"))], [format!("\\\\?\\C:\\{long}\0"), format!("\\\\?\\UNC\\s\\t\\{long}\0"), format!("\\\\?\\C:\\{long}\0")]);
    }

    /// The stick is E: on one computer and F: on the next one.
    #[test]
    fn paths_in_the_folder_of_the_program_go_with_it() {
        let (mut moved, mut old_root) = (Vec::new(), PathBuf::new());
        with_portable(b"", |own| {
            old_root = own.root().to_path_buf();
            let chosen = Config {
                extract_to: Some(own.root().join(r"풀린 것\100%")),
                pack_to: Some(own.root().to_path_buf()),
                ffmpeg_path: Some(PathBuf::from(own.root().to_str().unwrap().to_uppercase()).join("tools")),
                favorites: Some(r"D:\찜".into()),
                last_folder: Some(own.root().with_file_name("other")),
                ..Config::default()
            };
            chosen.save(&Config::default());
            assert_eq!(Config::load(), Config { ffmpeg_path: Some(own.root().join("tools")), ..chosen });
            config::remember_folder(&own.root().join("last"));
            moved = fs::read(own.file()).unwrap();
            let text = String::from_utf8(moved.clone()).unwrap();
            for line in [r"ExtractTo=.\풀린 것\100%", "PackTo=.", r"FfmpegPath=.\tools", r"Favorites=D:\찜", r"LastFolder=.\last"] {
                assert!(text.contains(&format!("{line}\r\n")), "{line}: {text}");
            }
        });
        with_portable(&moved, |own| {
            assert_ne!(own.root(), old_root);
            let config = Config::load();
            assert_eq!((config.extract_to, config.pack_to), (Some(own.root().join(r"풀린 것\100%")), Some(own.root().to_path_buf())));
            assert_eq!((config.ffmpeg_path, config.last_folder), (Some(own.root().join("tools")), Some(own.root().join("last"))));
            assert_eq!(config.favorites, Some(r"D:\찜".into()));
        });
        // All others write them down as they are.
        assert_eq!((to_path(r".\a"), to_text(Path::new(r"C:\a"))), (r".\a".into(), r"C:\a".to_string()));
        let find = |root: &str, path: &str| inside(Path::new(root), Path::new(path));
        assert_eq!(find(r"E:\", r"e:\a\b").as_deref(), Some(r".\a\b"));
        assert_eq!(find(r"E:\도구", r"\\?\E:\도구\a").as_deref(), Some(r".\a"));
        assert_eq!(find(r"\\Server\Share\x", r"\\server\share\X\a").as_deref(), Some(r".\a"));
        assert_eq!(find(r"E:\a", r"E:\a\").as_deref(), Some("."));
        for outside in [r"F:\a\b", r"E:\ab", r"E:\", r"E:\a\..\b", r"a\b", r"\a\b", "", r"E:a"] {
            assert_eq!(find(r"E:\a", outside), None, "{outside}");
        }
    }

    #[test]
    fn every_text_comes_back_as_it_was() {
        let texts = [
            "", " ", "\t", "a", r"D:\찜 = 좋은 것\100%", " vorn und hinten ", "a=b=c", "; no comment", "# neither", "[no section]", "첫 줄\r\n둘째 줄\n", "%", "%%41", "%41", "%0A", "%4\n",
            "100%25", "%EA%B0%80", "\u{0}\u{1f}\u{7f}", "\u{85}\u{2028}\u{feff}", r"\\server\share\new\table", "日本語 🏔", "\"quoted\"", "%", "%2", "a%",
        ];
        let mut ini = Ini::default();
        for (i, text) in texts.iter().enumerate() {
            ini.set(&format!("Text{i}"), text);
        }
        let list: Vec<String> = texts.iter().filter(|t| !t.is_empty()).map(|t| t.to_string()).collect();
        ini.set_list("Recent", &list);
        let read = Ini::parse(ini.to_text().as_bytes());
        for (i, text) in texts.iter().enumerate() {
            assert_eq!(read.get(&format!("text{i}")), Some(*text), "{}", ini.to_text());
        }
        assert_eq!((read.list("Recent"), &read), (Some(list), &ini));
        // People should still be able to read it.
        assert_eq!(escape(r"D:\찜 = 좋은 것\100%"), r"D:\찜 = 좋은 것\100%");
        assert_eq!((unescape("%ea%zz%4"), unescape("a%0ab")), ("%ea%zz%4".to_string(), "a\nb".to_string()));
    }

    #[test]
    fn what_people_have_written_stays() {
        let before = "; 도봉집 포터블\r\n\r\nTheme=1\r\n\r\n[DobongZip]\r\n# mine\r\ntile = 200 \r\nTile=90\r\nwhat is this\r\n\r\n[Other]\r\na=b\r\n\r\n\r\n[recent]\r\nx=C:\\a.zip\r\n";
        let mut ini = Ini::parse(before.as_bytes());
        assert_eq!((ini.get("Theme"), ini.get("Tile"), ini.get("a"), ini.list("Recent")), (Some("1"), Some("200"), None, Some(vec![r"C:\a.zip".to_string()])));
        ini.set("Theme", "2");
        ini.set("Tile", "104");
        ini.set("Flip", "0");
        ini.set_list("Recent", &["b".into(), "c".into()]);
        let after = "; 도봉집 포터블\r\n\r\nTheme=2\r\n\r\n[DobongZip]\r\n# mine\r\ntile=104\r\nwhat is this\r\nFlip=0\r\n\r\n[Other]\r\na=b\r\n\r\n[recent]\r\n1=b\r\n2=c\r\n";
        assert_eq!(ini.to_text(), after);
        ini.remove("Recent");
        ini.remove("Theme");
        assert_eq!((ini.get("Theme"), ini.list("Recent"), ini.get("Tile")), (None, None, Some("104")));
        // The same from other editors.
        let units: Vec<u8> = "\u{feff}[DobongZip]\nLeaveOut=가".encode_utf16().flat_map(u16::to_le_bytes).collect();
        for data in [units.as_slice(), "\u{feff}[DobongZip]\nLeaveOut=가".as_bytes()] {
            assert_eq!(Ini::parse(data).get("LeaveOut"), Some("가"));
        }
    }

    #[test]
    fn a_damaged_file_does_no_harm() {
        let damaged: [&[u8]; 6] = [b"", b"[", b"\0\0\0\0\0\0", b"\xff\xfe\x41", b"=\n]\n[]\n==\n%", &[0xEA; 5000]];
        for data in damaged {
            with_portable(data, |own| {
                assert!(Config::load() == Config::default() && config::recent().is_empty(), "{data:?}");
                Config::update(|c| c.tile = 200);
                assert!(Config::load().tile == 200 && !own.is_stuck());
                assert_eq!(names(own.root()), [FILE]);
            });
        }
        // One bad line, in the encoding of an old editor or without any sense, does not spoil the others.
        with_portable(b"[DobongZip]\r\nTile=200\r\nPackTo=D:\\\xb9\xad\xc0\xbd\r\nBook\0Size=3\r\nFlip=x\r\nTheme=77\r\nPaper=2\r\n", |_| {
            assert_eq!(Config::load(), Config { tile: 200, paper: config::Paper::Cream, ..Config::default() });
        });
        // Nobody has deleted it, but it is gone.
        with_portable(b"[DobongZip]\r\nTile=200\r\n", |own| {
            fs::remove_file(own.file()).unwrap();
            assert_eq!(Config::load(), Config::default());
            Config::update(|c| c.flip = false);
            assert_eq!(fs::read_to_string(own.file()).unwrap(), "[DobongZip]\r\nFlip=0\r\n");
        });
    }

    #[test]
    fn all_settings_are_in_the_file() {
        with_portable(include_bytes!("../assets/DobongZip.ini"), |own| {
            // The file in the package only explains itself.
            assert_eq!((Config::load(), config::saved_design(), config::has_saved_design()), (Config::default(), None, false));
            let changed = config::tests::all_changed();
            changed.save(&Config::default());
            assert_eq!(Config::load(), changed);
            // Back to what they are at first.
            Config::default().save(&changed);
            assert_eq!(Config::load(), Config::default());

            config::save_design(Design::Classic);
            assert_eq!(config::saved_design(), Some(Design::Classic));
            config::save_place("Window", [-5, 10, 800, 600], true);
            assert_eq!(config::load_place("Window"), Some(([-5, 10, 800, 600], true)));
            config::remember_password("비밀 = 번호");
            assert_eq!(config::passwords(), ["비밀 = 번호"]);
            assert!(typeface::OFFERED == "FontOffered" && registry::write_u32(KEY, typeface::OFFERED, 1));

            let text = fs::read_to_string(own.file()).unwrap();
            assert!(text.starts_with(';') && text.contains("Design=1\r\n") && !text.contains("비밀"), "{text}");
            assert_eq!(names(own.root()), [FILE]);
            config::forget_passwords();
            assert!(config::passwords().is_empty());
        });
    }

    #[test]
    fn what_was_opened_is_in_the_file_unless_it_is_a_secret() {
        let paths = [r"D:\만화 = 책\1권 %41.zip", r"D:\b.zip"].map(PathBuf::from);
        let reading = |own| Reading { own, place: (1, 20), marks: vec![(0, 5)], ..Default::default() };
        let open_all = || {
            paths.iter().for_each(|path| config::add_recent(path));
            config::remember_folder(Path::new(r"D:\풀린 것"));
            config::remember_book(book(1, 5));
            config::remember_book(book(2, 6));
            config::remember_film(7, Some(323));
            config::change_reading(3, None, |_| reading(3))
        };
        with_portable(b"", |own| {
            assert_eq!(open_all(), Some(reading(3)));
            assert_eq!(config::recent(), [paths[1].clone(), paths[0].clone()]);
            assert_eq!(config::books(), [book(2, 6), book(1, 5)]);
            assert_eq!((config::reading(3, None), config::count_books()), (Some(reading(3)), 3));
            assert_eq!((config::film_place(7), config::film_place(8), config::count_films()), (Some(323), None, 1));
            assert!(fs::read_to_string(own.file()).unwrap().contains("[Films]\r\n1=7 323"));
            config::remember_film(7, None);
            assert_eq!((config::film_place(7), config::count_films()), (None, 0));
            config::remember_film(8, Some(60));
            assert_eq!(config::progress().get(&1), Some(&9));
            assert_eq!(Config::load().last_folder, Some(r"D:\풀린 것".into()));
            config::forget_recent(&paths[1]);
            assert_eq!(config::recent(), [paths[0].clone()]);
            config::clear_recent();
            config::forget_books();
            config::forget_films();
            assert!(config::recent().is_empty() && config::count_books() == 0 && config::count_films() == 0);
            assert!(!fs::read_to_string(own.file()).unwrap().contains("만화"));
        });
        with_portable(b"NoRecords=1", |own| {
            assert!(config::is_secret());
            assert_eq!(open_all(), None);
            assert_eq!(fs::read(own.file()).unwrap(), b"NoRecords=1");
        });
        // What was written down before is not told, and stays as it is.
        let before = b"NoRecords=1\r\n[Films]\r\n1=7 323\r\n";
        with_portable(before, |own| {
            config::remember_film(7, None);
            config::remember_film(8, Some(60));
            assert_eq!((config::film_place(7), fs::read(own.file()).unwrap().as_slice()), (None, &before[..]));
        });
        // Nobody knows whether this is a secret if the file is gone, and even less if it cannot be read.
        with_portable(b"NoRecords=1", |own| {
            fs::remove_file(own.file()).unwrap();
            assert!(open_all().is_none() && names(own.root()).is_empty());
        });
        with_portable(b"NoRecords=1", |own| {
            let held = hold(&own.file());
            // A look at the settings alone says that there are none.
            assert!(!config::is_secret());
            assert_eq!(open_all(), None);
            drop(held);
            assert_eq!(fs::read(own.file()).unwrap(), b"NoRecords=1");
        });
    }

    #[test]
    fn what_was_opened_is_found_again_with_another_letter() {
        let outside = PathBuf::from(r"D:\밖\b.zip");
        let (mut moved, mut old_root) = (Vec::new(), PathBuf::new());
        with_portable(b"", |own| {
            old_root = own.root().to_path_buf();
            let inside = own.root().join(r"자료\A.zip");
            for path in [&inside, &outside, own.root()] {
                config::add_recent(path);
            }
            assert_eq!(config::recent(), [own.root().to_path_buf(), outside.clone(), inside]);
            moved = fs::read(own.file()).unwrap();
            let text = String::from_utf8(moved.clone()).unwrap();
            assert!(text.contains("[Recent]\r\n1=.\r\n2=D:\\밖\\b.zip\r\n3=.\\자료\\A.zip\r\n"), "{text}");
        });
        with_portable(&moved, |own| {
            assert_ne!(own.root(), old_root);
            let inside = own.root().join(r"자료\A.zip");
            assert_eq!(config::recent(), [own.root().to_path_buf(), outside.clone(), inside.clone()]);
            // It is the same file, however it is written.
            config::add_recent(&own.root().join(r"자료\a.ZIP"));
            assert_eq!(config::recent(), [own.root().join(r"자료\a.ZIP"), own.root().to_path_buf(), outside.clone()]);
            config::forget_recent(&inside);
            assert_eq!(config::recent(), [own.root().to_path_buf(), outside.clone()]);
            // Somebody has written down the whole path.
            own.change(|ini| ini.set_list("Recent", &[inside.to_string_lossy().into_owned(), r"D:\c.zip".into()]));
            config::add_recent(&inside);
            assert_eq!(own.read().unwrap().list("Recent").unwrap(), [r".\자료\A.zip", r"D:\c.zip"]);
            own.change(|ini| ini.set_list("Recent", &[inside.to_string_lossy().into_owned(), r"D:\c.zip".into()]));
            config::forget_recent(&inside);
            config::forget_recent(Path::new(r"d:\C.zip"));
            assert!(config::recent().is_empty());
        });
    }

    /// The first look at the settings fails, and when it is time to write, everything works again.
    #[test]
    fn a_secret_stays_one_while_somebody_holds_the_file() {
        let works: [fn(); 4] = [
            || config::add_recent(Path::new(r"D:\a.zip")),
            || config::remember_book(book(1, 5)),
            || drop(config::change_reading(3, None, |_| Reading::default())),
            || config::remember_folder(Path::new(r"D:\")),
        ];
        for work in works {
            for pause in [0, 20, 40, 60, 80, 100, 150] {
                with_portable(b"NoRecords=1", |own| {
                    let held = hold(&own.file());
                    let release = std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(pause));
                        drop(held);
                    });
                    work();
                    release.join().unwrap();
                    assert_eq!(fs::read(own.file()).unwrap(), b"NoRecords=1", "{pause}");
                });
            }
        }
    }

    /// Two people share a stick, or somebody has two computers. Nobody can read what the other one has sealed.
    #[test]
    fn passwords_of_another_account_stay_as_they_are() {
        let of = |own: &Portable| own.read().unwrap().get("Passwords").map(str::to_string);
        for other in ["6f66616e6f74686572", "no hex at all", "abc", "6f66616e6f74686572,0102"] {
            with_portable(format!("[DobongZip]\r\nPasswords={other}\r\n").as_bytes(), |own| {
                assert!(config::passwords().is_empty());
                config::remember_password("one");
                config::remember_password("two");
                assert_eq!(config::passwords(), ["two", "one"]);
                let there = of(own).unwrap();
                assert!(there.ends_with(&format!(",{other}")) && there.matches(',').count() == other.matches(',').count() + 1, "{there}");
                // Only what is one's own is forgotten.
                config::forget_passwords();
                assert_eq!((config::passwords(), of(own).as_deref()), (vec![], Some(other)));
            });
        }
        with_portable(b"", |own| {
            config::remember_password("mine");
            let mine = of(own).unwrap();
            // Whoever was here last comes first.
            own.change(|ini| ini.set("Passwords", &format!("0102,{mine}")));
            assert_eq!(config::passwords(), ["mine"]);
            // As long as nobody can read it, nothing is changed.
            let held = hold(&own.file());
            config::remember_password("lost");
            config::forget_passwords();
            drop(held);
            assert_eq!(of(own), Some(format!("0102,{mine}")));
        });
    }

    /// As if several windows were open.
    #[test]
    fn windows_take_turns_with_the_file() {
        with_portable(b"", |own| {
            std::thread::scope(|scope| {
                for window in 0..6 {
                    // Each of them has a process of its own.
                    let own = Portable::find(own.root()).unwrap().unwrap();
                    scope.spawn(move || {
                        for number in 0..10 {
                            assert!(own.change(|ini| ini.set(&format!("{window}-{number}"), "x")));
                            assert!(!own.is_stuck() && own.read().is_some_and(|ini| ini.get(&format!("{window}-{number}")) == Some("x")));
                        }
                    });
                }
            });
            assert_eq!(own.read().unwrap().0.iter().flat_map(Section::values).count(), 60);
            assert_eq!(names(own.root()), [FILE]);
        });
    }

    #[test]
    fn a_protected_folder_is_no_trouble() {
        with_portable(b"[DobongZip]\r\nTile=200\r\n", |own| {
            protect(own, true);
            let result = catch_unwind(AssertUnwindSafe(|| {
                assert!(File::create_new(own.root().join("x")).is_err(), "the folder is not protected");
                assert!(Config::load().tile == 200 && !own.is_stuck());
                let begun = Instant::now();
                Config::update(|c| c.flip = false);
                config::add_recent(Path::new(r"D:\a.zip"));
                assert!(begun.elapsed() < Duration::from_secs(2), "{:?}", begun.elapsed());
                // It counts until the program ends.
                assert!(own.is_stuck() && Config::load() == Config { tile: 200, flip: false, ..Config::default() });
                assert_eq!(config::recent(), [PathBuf::from(r"D:\a.zip")]);
                assert!(Session::new().is_err() && crash::write_down("x").is_err());
                clean_up();
                tidy();
                assert_eq!(names(own.root()), [FILE]);
            }));
            protect(own, false);
            result.unwrap_or_else(|e| resume_unwind(e));
            assert_eq!(fs::read(own.file()).unwrap(), b"[DobongZip]\r\nTile=200\r\n");
            // Everything is made up for as soon as it is possible again.
            Config::update(|c| c.trim = true);
            assert!(!own.is_stuck());
            assert_eq!(Ini::parse(&fs::read(own.file()).unwrap()).get("Flip"), Some("0"));
        });
        // Only the file is protected, and somebody else changes it later.
        with_portable(b"Tile=200", |own| {
            let set = |on| {
                let mut permissions = own.file().metadata().unwrap().permissions();
                permissions.set_readonly(on);
                fs::set_permissions(own.file(), permissions).unwrap();
            };
            set(true);
            Config::update(|c| c.flip = false);
            assert!(own.is_stuck() && !Config::load().flip);
            assert_eq!(fs::read(own.file()).unwrap(), b"Tile=200");
            set(false);
            fs::write(own.file(), "Tile=104").unwrap();
            assert_eq!(Config::load(), Config { tile: 104, ..Config::default() });
        });
    }

    #[test]
    fn everything_lies_next_to_the_program() {
        let outside = [crash::log_path(), ffmpeg::own_place(), typeface::own_place(), update::codec_place(), data(), temp()];
        with_portable(b"", |own| {
            let at = |path: &str| own.root().join(path);
            assert_eq!(crash::log_path(), at(r"crash\crash.log"));
            assert_eq!(ffmpeg::own_place(), at(r"tools\ffmpeg\ffmpeg.exe"));
            assert_eq!(typeface::own_place(), at(r"data\fonts\PretendardVariable.ttf"));
            assert_eq!(update::codec_place(), at(r"components\dz-codec.dll"));
            assert_eq!((data(), temp(), own.cache()), (at("data"), at("temp"), at(r"data\cache")));
            // Asking makes nothing.
            assert_eq!(names(own.root()), [FILE]);

            crash::write_down("1\r\n").unwrap();
            assert_eq!(fs::read(at(r"crash\crash.log")).unwrap(), b"1\r\n");
            fs::create_dir_all(at(r"tools\ffmpeg")).unwrap();
            fs::write(ffmpeg::own_place(), "").unwrap();
            assert_eq!(ffmpeg::find(None), Some(at(r"tools\ffmpeg\ffmpeg.exe")));
        });
        assert_eq!([crash::log_path(), ffmpeg::own_place(), typeface::own_place(), update::codec_place(), data(), temp()], outside);
        assert!(outside[..5].iter().all(|path| path.starts_with(util::app_data_dir())));
    }

    /// It is under the GPL and does not come along. Whoever wants it gets it into this folder, and nowhere else.
    #[test]
    fn ffmpeg_is_brought_into_the_folder_of_the_program() {
        with_portable(b"", |own| {
            let source = own.root().join("ffmpeg-1.0");
            for name in ["bin/ffmpeg.exe", "LICENSE", "README.txt"] {
                fs::create_dir_all(source.join(name).parent().unwrap()).unwrap();
                fs::write(source.join(name), name).unwrap();
            }
            let packed = own.root().join("a.7z");
            let options = dz_engine::create::CreateOptions::new(packed.clone(), dz_engine::create::Kind::SevenZip);
            dz_engine::create::create(std::slice::from_ref(&source), &options, &Default::default()).unwrap();
            let data = fs::read(&packed).unwrap();
            util::remove_tree(&source).unwrap();
            fs::remove_file(packed).unwrap();

            update::install_ffmpeg(data, &Default::default()).unwrap();
            assert_eq!(names(own.root()), [FILE, "tools"]);
            assert_eq!(names(&own.root().join(r"tools\ffmpeg")), ["LICENSE.txt", "README.txt", "ffmpeg.exe"]);
            assert_eq!(ffmpeg::find(None), Some(own.root().join(r"tools\ffmpeg\ffmpeg.exe")));
        });
    }

    #[test]
    fn temporary_folders_leave_nothing_behind() {
        with_portable(b"", |own| {
            let (first, second) = (Session::new().unwrap(), Session::new().unwrap());
            assert!(first.root.starts_with(own.root().join("temp")) && first.root.is_dir());
            fs::write(first.root.join("문서.txt"), "x").unwrap();
            drop(first);
            assert!(second.root.is_dir());
            drop(second);
            assert_eq!(names(own.root()), [FILE]);
            // What another program is still reading stays, and so does what somebody else has put there.
            let kept = Session::new().unwrap();
            let root = kept.root.clone();
            kept.keep();
            tidy();
            assert!(root.is_dir());
            util::remove_tree(&own.temp()).unwrap();
            fs::create_dir_all(own.temp().join("mine")).unwrap();
            drop(Session::new().unwrap());
            assert_eq!(names(&own.temp()), ["mine"]);
        });
    }

    #[test]
    fn only_own_leftovers_are_swept_away() {
        for name in ["DobongZip.ini", "DobongZip.ini.new", "DobongZip.exe.new", "a.new", "DobongZip.ini.bak", "DobongZip.ini.1a-2.new", "DobongZip.ini.ready", "DobongZip.ini.1a-2.ready"] {
            assert!(!ENDINGS.into_iter().any(|ending| is_halfway(name, ending)), "{name}");
        }
        with_portable(b"", |own| {
            let id = util::unique_id;
            // It never downloads an update, so even the last one is from somebody else.
            let theirs = ["DobongZip.ini.mine.new", "DobongZip.ini.mine.ready", "mine.new", "mine.ready", r"components\my.new", r"data\fonts\notes.txt", r"data\update\notes.txt", r"data\update\자료\a.txt", r"tools\ffmpeg\a.new"];
            let theirs = theirs.map(String::from).into_iter().chain([format!(r"data\update\DobongZip-1.9.0-{}.exe", id())]);
            let [fresh, old] = [(); 2].map(|()| ENDINGS.map(|ending| format!("{FILE}.{}{ending}", id())));
            let kept: Vec<String> = theirs.chain(fresh.clone()).collect();
            let gone: Vec<String> = ["components", r"data\fonts", r"tools\ffmpeg"].map(|folder| format!(r"{folder}\{}.new", id())).into_iter().chain(old).collect();
            for name in kept.iter().chain(&gone) {
                let path = own.root().join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let file = File::create(path).unwrap();
                if !fresh.contains(name) {
                    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
                }
            }
            clean_up();
            update::clean_up();
            let is_there = |name: &&String| own.root().join(name).is_file();
            assert_eq!(kept.iter().filter(|name| !is_there(name)).collect::<Vec<_>>(), Vec::<&String>::new());
            assert_eq!(gone.iter().filter(is_there).collect::<Vec<_>>(), Vec::<&String>::new());
        });
    }

    /// Whatever this account has installed is none of its business, and it leaves no trace in the registry.
    #[test]
    fn windows_is_left_alone() {
        const OTHER: &str = r"Software\DobongZip-Test-Portable";
        let uninstall = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DobongZip";
        with_portable(b"", |own| {
            for key in [OTHER, uninstall, r"Software\Classes\.zip\OpenWithProgids", r"Software\RegisteredApplications"] {
                assert!(!registry::write_u32(key, "a", 1) && !registry::write_string(key, "a", "b"));
                assert!(!registry::write_strings(key, "a", &["b".into()]) && !registry::write_binary(key, "a", b"b"));
                assert_eq!((registry::read_u32(key, "a"), registry::read_string(key, "a")), (None, None));
                assert_eq!((registry::find_strings(key, "a"), registry::find_binary(key, "a")), (Found::Missing, Found::Missing));
                registry::delete_value(key, "a");
                registry::delete_empty_upwards(key);
                assert!(!registry::key_exists(key));
            }
            registry::delete_tree(KEY);
            assert_eq!(fs::read(own.file()).unwrap(), b"", "that was about something else");
            // How Windows looks is still of interest.
            assert!(registry::key_exists(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"));
            assert!(!registry::key_exists(r"Software\Classes") && !registry::key_exists(r"Software\Microsoft\Windows\CurrentVersion"));

            assert!(setup::offer().is_none() && setup::installed().is_none() && !setup::runs_installed() && !setup::has_menu());
            let wishes = setup::Wishes { menu: true, desktop: true };
            assert_eq!(setup::install(wishes), Err(UNAVAILABLE.get().to_string()));
            assert_eq!(setup::uninstall(true), Err(UNAVAILABLE.get().to_string()));
            setup::set_menu(true);
            setup::translate();
            setup::sweep(0, own.root());
            assert!(!update::is_due(&Config::default()) && update::Next::left_over().is_none());
            assert_eq!(names(own.root()), [FILE]);
        });
        assert!(!registry::key_exists(OTHER));
    }
}
