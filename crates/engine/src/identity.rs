//! Telling files apart by what they are, not only by what they are called. A path can lead to another file from one
//! moment to the next, and two paths can lead to the same one.

use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::crc::Crc;
use crate::lang::tr;
use crate::platform::file::{
    self, Rename, Stamp, DELETE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, FOR_ALL,
};
use crate::platform::path::plain_path;
use crate::platform::volume;
use crate::util;

/// The same for all names of a file, as long as it exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    volume: u64,
    number: u128,
    /// Some drives only know an older kind of numbers. With a few of them, a file gets another one each time somebody opens it.
    lasts: bool,
}

/// Which file it is, and whether someone has written to it since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub id: FileId,
    pub size: u64,
    pub modified: u64,
}

impl Identity {
    /// Of the file that the path leads to, also by way of a link.
    pub fn of(path: &Path) -> io::Result<Identity> {
        Identity::of_file(&look_at(path)?)
    }

    pub fn of_file(file: &File) -> io::Result<Identity> {
        Identity::of_known(file, &file.metadata()?)
    }

    /// The same for whoever has just asked that file for its length and times. On a server, every question takes its time.
    pub fn of_known(file: &File, meta: &Metadata) -> io::Result<Identity> {
        Ok(Identity { id: id_of(file)?, size: meta.len(), modified: Stamp::of(meta).modified })
    }
}

/// A file as somebody has left it, for finding out later whether it is still the same. Unlike an [`Identity`], there is
/// also one in places that do not tell files apart. Length and time have to do there.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seen {
    id: Option<FileId>,
    size: u64,
    modified: u64,
}

impl Seen {
    #[cfg(test)]
    pub fn of(path: &Path) -> io::Result<Seen> {
        Seen::of_file(&look_at(path)?)
    }

    pub fn of_file(file: &File) -> io::Result<Seen> {
        let meta = file.metadata()?;
        Ok(Seen { id: id_of(file).ok(), size: meta.len(), modified: Stamp::of(&meta).modified })
    }

    /// Of what is at the path itself, even if that is a link.
    pub fn at(path: &Path) -> io::Result<Seen> {
        Seen::of_file(&grip(path, FILE_READ_ATTRIBUTES, FOR_ALL)?)
    }

    /// Whether a file that has been there all along is still the same, so that it may be replaced as the user wants it. Nobody has closed it
    /// in between, so there is no reason for another time, not even for a rounded one. Where files have no numbers, or none that last, length
    /// and time have to do: otherwise, nothing could be replaced there at all.
    pub fn is_still(&self, now: &Seen) -> bool {
        self.number() == now.number() && (self.size, self.modified) == (now.size, now.modified)
    }

    pub fn is(&self, file: &File) -> io::Result<bool> {
        let now = Seen::of_file(file)?;
        Ok(self.id == now.id && self.looks_like(&now))
    }

    /// Whether it is the same file, even if somebody has written to it. Where files have no numbers, it has to look the same as well.
    fn is_same(&self, now: &Seen) -> bool {
        self.id == now.id && (self.id.is_some() || self.looks_like(now))
    }

    /// Its number, if that still leads to the file when nobody has it open any more.
    fn number(&self) -> Option<FileId> {
        self.id.filter(|id| id.lasts)
    }

    /// Whether it is another file for certain.
    fn is_another(&self, now: &Seen) -> bool {
        self.id.zip(now.id).is_some_and(|(known, id)| known != id && known.lasts && id.lasts)
    }

    /// Memory cards only keep every other second, some servers every single one, and others every hundredth of one.
    fn looks_like(&self, now: &Seen) -> bool {
        let is_rounded = |step: u64| now.modified.is_multiple_of(step) && self.modified.abs_diff(now.modified) < step;
        self.size == now.size && (self.modified == now.modified || [20_000_000, 10_000_000, 100_000].into_iter().any(is_rounded))
    }

    /// Like [`remove_same`].
    pub fn remove(&self, path: &Path) -> io::Result<bool> {
        remove_if(path, |file| self.is(file))
    }

    /// Opens the file so that nobody can write to it, delete it or put another one in its place until it is closed. `None`
    /// if it is not the same any more.
    pub fn hold(&self, path: &Path) -> io::Result<Option<File>> {
        let file = hold(path)?;
        Ok(self.is(&file)?.then_some(file))
    }
}

pub(crate) fn hold(path: &Path) -> io::Result<File> {
    file::open(path, FILE_SHARE_READ)
}

/// Opens a file from here that a link is to be made of, and is in nobody's way. Somebody may have written to it since it was `seen`, but it is
/// an error if there is another one by now, or a link that leads to one.
pub(crate) fn find(path: &Path, seen: Option<Seen>) -> io::Result<File> {
    let file = grip(path, FILE_READ_ATTRIBUTES, FOR_ALL)?;
    let now = Seen::of_file(&file)?;
    let is_another = file.metadata()?.file_type().is_symlink() || seen.is_some_and(|seen| seen.is_another(&now));
    if is_another { Err(replaced()) } else { Ok(file) }
}

/// Like [`hold`], but only if the path still leads to the file that [`find`] has found.
pub(crate) fn hold_found(file: &File, path: &Path) -> io::Result<File> {
    let held = hold(path)?;
    if are_same(file, &held)?.is_some() { Ok(held) } else { Err(replaced()) }
}

/// How the other one looks if both are the same file. That can only be told while both are open, because some drives give a file another
/// number each time.
fn are_same(file: &File, other: &File) -> io::Result<Option<Seen>> {
    let now = Seen::of_file(other)?;
    Ok(Seen::of_file(file)?.is_same(&now).then_some(now))
}

/// Creates a file that nobody else can write to as long as it is open here, and that [`delete_open`] can remove.
pub(crate) fn create_own(path: &Path) -> io::Result<File> {
    create_for(path, FILE_SHARE_READ | FILE_SHARE_DELETE)
}

/// The same for [`Own::keep`]: until it is closed, nobody else can move or delete it either.
pub(crate) fn create_kept(path: &Path) -> io::Result<File> {
    create_for(path, FILE_SHARE_READ)
}

fn create_for(path: &Path, share: u32) -> io::Result<File> {
    // Some folders let everybody put something in and take nothing out.
    file::create(path, DELETE, share).or_else(|e| if e.kind() == io::ErrorKind::PermissionDenied { file::create(path, 0, share) } else { Err(e) })
}

/// Like [`create_own`], but it is an error in a folder where nobody could give it another name later.
pub(crate) fn create_movable(path: &Path) -> io::Result<File> {
    file::create(path, DELETE, FILE_SHARE_READ | FILE_SHARE_DELETE)
}

/// Whether what is in a file is still what was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trust {
    /// The hand that has written it still holds it, so nobody else has had a chance to write to it.
    Written,
    /// The same, but it does not get its name by that hand. See [`Own::step_back`].
    Refused,
    /// It has been read again, and has been held ever since.
    Proven,
    /// It was closed. Even if it is held by now, somebody could have written to it before that.
    Open,
    /// Somebody else has written something else into it, so it is not from here any more.
    Lost,
}

/// A finished file from here that is still to get its real name, or to be deleted again. As soon as it is closed, others can write to it, move
/// it, delete it or put another one in its place. That is why it is found by its number from then on, or never let go where numbers do not
/// last, and it is always this very file that gets the name or goes away. Best of all is not to close it before that, see [`Own::keep`].
pub(crate) struct Own {
    pub path: PathBuf,
    /// How to recognize it. `None` if nobody can tell.
    pub seen: Option<Seen>,
    /// Leads to the file, whatever it is called by now, and is in nobody's way. `None` if its number does that, or if there is only the path.
    link: Option<File>,
    /// As long as this is there, nobody else can write to the file, move it or delete it.
    held: Option<File>,
    /// The checksum of what was written, for [`Own::prove`]. `None` if nobody has added it up.
    pub sum: Option<u32>,
    trust: Trust,
}

impl Own {
    /// Whether the number of a file leads back to it after it was closed, so that [`Own::let_go`] would work.
    pub fn can_be_found(file: &File) -> bool {
        has_way_back(Seen::of_file(file).ok())
    }

    /// Closes a file that has just been written. Some servers only get all of it then, and not every one lets anybody rename it before.
    pub fn close(file: File, path: PathBuf) -> Own {
        let mut own = Own { path, seen: Seen::of_file(&file).ok(), link: None, held: Some(file), sum: None, trust: Trust::Written };
        own.shut();
        own
    }

    /// Goes on holding a file from [`create_kept`] by the hand that has written it. No other hand could take over from that one: whoever keeps
    /// others from writing cannot open it as long as it is there, and somebody could be faster after that. So nobody has a chance to change it
    /// before it has its name, and nothing has to be read again. For `sum`, see [`Own::sum`].
    pub fn keep(file: File, path: PathBuf, sum: Option<u32>) -> Own {
        // A server may still be waiting for some of it, and then it could be too late for the file that has to make room.
        let is_there = !(file::is_remote(&file) || volume::is_remote(&path)) || file.sync_all().is_ok();
        let mut own = Own { path, seen: Seen::of_file(&file).ok(), link: None, held: Some(file), sum, trust: Trust::Written };
        if !is_there {
            own.shut();
        }
        own
    }

    /// Closes the hand that has written it, and tries to hold it by another one. In between, others can do anything to it.
    fn shut(&mut self) {
        let Some(file) = self.held.take() else { return };
        // To open it once more takes longer than anything else here, and there may be many thousands of files.
        self.link = if has_way_back(self.seen) { None } else { again(&file, &self.path, FILE_READ_ATTRIBUTES, FOR_ALL).ok() };
        self.trust = Trust::Open;
        drop(file);
        meanwhile(&self.path);
        // Somebody may be looking at it right now. Whoever needs it tries again.
        let _ = self.hold();
    }

    fn is_written(&self) -> bool {
        matches!(self.trust, Trust::Written | Trust::Refused)
    }

    /// Not every drive gives a file its name before the hand that has written it is closed. If that is why [`Own::rename`] has not worked, this
    /// closes it, and it is worth trying again after [`Own::prove`]. Otherwise it is false.
    pub fn step_back(&mut self) -> bool {
        let is_refused = self.trust == Trust::Refused;
        if is_refused {
            self.shut();
        }
        is_refused
    }

    /// For another name that Windows has just given to the `original`. An error if something else has that name by now.
    pub fn named(path: PathBuf, original: &File) -> io::Result<Own> {
        meanwhile(&path);
        let link = grip(&path, FILE_READ_ATTRIBUTES, FOR_ALL)?;
        let seen = are_same(original, &link)?.ok_or_else(another_one)?;
        Ok(Own { path, seen: Some(seen), link: Some(link), held: None, sum: None, trust: Trust::Open })
    }

    /// From here on, nobody else can do anything to it but read. It is an error if it is not the same file any more, or has another length.
    /// What else may have happened to it before, only [`Own::prove`] can tell.
    pub fn hold(&mut self) -> io::Result<&File> {
        let held = match self.held.take() {
            Some(held) => held,
            None => {
                let (file, now) = self.open()?;
                // When it was closed, a server may have set the time by its own clock.
                self.seen = Some(now);
                file
            }
        };
        self.link = None;
        Ok(self.held.insert(held))
    }

    /// Closes it until somebody wants to have it again. False if only an open hand leads back to it, and then it stays open.
    pub fn let_go(&mut self) -> bool {
        if has_way_back(self.seen) {
            (self.held, self.link) = (None, None);
            if self.trust != Trust::Lost {
                self.trust = Trust::Open;
            }
        }
        !self.is_open()
    }

    /// Whether there is anything open for it here.
    pub fn is_open(&self) -> bool {
        self.held.is_some() || self.link.is_some()
    }

    /// Makes sure that there is still in it what was written, and that it stays so. It only has to be read for that if it was closed, because
    /// length and time can look the same after somebody else has written to it. If there is something else in it, it belongs to them.
    pub fn prove(&mut self, proceed: impl Fn() -> bool) -> io::Result<()> {
        let sum = match (self.trust, self.sum) {
            (Trust::Lost, _) => return Err(another_one()),
            (Trust::Open, Some(sum)) => sum,
            _ => return self.hold().map(drop),
        };
        let path = self.path.clone();
        if sum_of(self.hold()?, &path, proceed)? != sum {
            // As soon as it is let go, maybe nothing else leads to it any more.
            self.path = self.place();
            (self.held, self.trust) = (None, Trust::Lost);
            return Err(another_one());
        }
        self.trust = Trust::Proven;
        Ok(())
    }

    fn open(&self) -> io::Result<(File, Seen)> {
        let access = DELETE | FILE_READ_ATTRIBUTES;
        let file = match &self.link {
            Some(link) => again(link, &self.path, access, FILE_SHARE_READ),
            None => self.find(access, FILE_SHARE_READ),
        };
        // Some disks let it be opened again even then.
        if self.link.iter().chain(&file).any(file::is_deleted) {
            return Err(gone());
        }
        let file = file?;
        let now = Seen::of_file(&file)?;
        // Nothing may be missing. If only the name leads to the file, it also has to be the right one.
        if self.seen.is_some_and(|seen| seen.size == now.size && (self.link.is_some() || seen.is_same(&now))) { Ok((file, now)) } else { Err(another_one()) }
    }

    /// Opens what is at its path, and if that is not the file, what is at the place that its number leads to.
    fn find(&self, access: u32, share: u32) -> io::Result<File> {
        let there = grip(&self.path, access, share);
        let Some(id) = self.seen.and_then(|seen| seen.number()) else { return there };
        let is_it = |file: &File| id_of(file).is_ok_and(|now| now == id);
        if there.as_ref().is_ok_and(is_it) {
            return there;
        }
        match place_of_number(id, &self.path).map(|place| place.map(|place| grip(&place, access, share))) {
            Ok(Some(found)) if found.as_ref().is_ok_and(is_it) || found.is_err() => found,
            Ok(None) if there.is_ok() => Err(gone()),
            _ => there,
        }
    }

    /// See [`rename_open`].
    pub fn rename(&mut self, target: &Path, way: Option<Way>) -> io::Result<()> {
        let is_written = self.is_written();
        let file = self.hold()?;
        let result = if is_written && !can(Ability::NameOpen) { Err(io::ErrorKind::Unsupported.into()) } else { rename_open(file, target, way) };
        if let Err(e) = result {
            // To close it and read it again only helps if it is not about the other file.
            let is_about_other = match way {
                Some(Way::Newer) => true,
                Some(Way::Older) => grip(target, DELETE | FILE_READ_ATTRIBUTES, 0).is_err_and(|e| util::is_in_use(&e)),
                None => e.kind() == io::ErrorKind::AlreadyExists,
            };
            if is_written && !is_about_other {
                self.trust = Trust::Refused;
            }
            return Err(e);
        }
        let file = self.hold()?;
        // On memory cards, a new name makes another file of it.
        let now = Seen::of_file(file).ok();
        self.seen = now.or(self.seen);
        self.path = target.to_path_buf();
        Ok(())
    }

    /// Deletes it again. If somebody else has done so already, that is no problem. What others have written into it stays, and so does what
    /// nobody can read: if it was closed, it is only from here for certain if there is still in it what was written.
    pub fn remove(&mut self) -> io::Result<()> {
        let path = self.path.clone();
        if self.trust == Trust::Lost {
            return Err(another_one());
        }
        match self.hold() {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        self.prove(|| true)?;
        let result = delete_protected(self.hold()?, &path);
        if result.is_err() && self.is_written() {
            // Maybe another hand may do that.
            self.shut();
            return self.remove();
        }
        result
    }

    /// Where to look for it. Somebody may have moved it.
    pub fn place(&self) -> PathBuf {
        let is_there = |hand: &&File| {
            let there = grip(&self.path, FILE_READ_ATTRIBUTES, FOR_ALL).and_then(|file| Seen::of_file(&file));
            there.is_ok_and(|there| Seen::of_file(hand).is_ok_and(|seen| seen.is_same(&there)))
        };
        let found = if self.held.is_none() && self.link.is_none() { self.find(FILE_READ_ATTRIBUTES, FOR_ALL).ok() } else { None };
        let moved = self.held.as_ref().or(self.link.as_ref()).or(found.as_ref()).filter(|hand| !is_there(hand));
        moved.and_then(path_of).unwrap_or_else(|| self.path.clone())
    }
}

/// See [`Own::can_be_found`].
fn has_way_back(seen: Option<Seen>) -> bool {
    can(Ability::Reopen) && seen.is_some_and(|seen| seen.number().is_some())
}

/// The checksum of what is in a file that is held here, from its beginning.
fn sum_of(held: &File, path: &Path, proceed: impl Fn() -> bool) -> io::Result<u32> {
    #[cfg(test)]
    tests::READ_AGAIN.set(tests::READ_AGAIN.get() + 1);
    // The hand that holds it may not read.
    let mut file = again(held, path, FILE_READ_DATA | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_DELETE)?;
    let size = held.metadata()?.len();
    let mut buffer = util::try_vec(size.clamp(1, 1 << 20) as usize).ok_or(io::ErrorKind::OutOfMemory)?;
    let mut crc = Crc::default();
    loop {
        if !proceed() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match file.read(&mut buffer)? {
            0 => return Ok(crc.value()),
            count => crc.update(&buffer[..count]),
        }
    }
}

/// In the words of Windows, because somebody may get to read it.
fn gone() -> io::Error {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND)
}

fn another_one() -> io::Error {
    io::Error::other(tr("다 쓴 뒤에 다른 곳에서 바뀌었거나 다 저장되지 않음", "Changed by something else after it was written, or not saved completely"))
}

fn replaced() -> io::Error {
    io::Error::other(tr("링크가 가리키는 파일이 푼 뒤에 다른 파일로 바뀌었음", "Something else replaced the file that the link leads to after it was extracted"))
}

/// Here somebody else could get in the way.
#[cfg(not(test))]
pub(crate) fn meanwhile(_: &Path) {}

/// What not every drive can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ability {
    /// The newer ways to rename and to delete.
    FreeNames,
    /// To rename a file that is still open from writing it.
    NameOpen,
    /// To open a file once more by the hand that holds it, or by its number.
    Reopen,
    /// To tell files apart.
    Numbers,
    /// To say what an open file is called by now.
    Places,
}

/// Whether to try it.
#[cfg(not(test))]
fn can(_: Ability) -> bool {
    true
}

/// Tests do get in the way, and they can pretend to have a drive that is not as good as the one they are on.
#[cfg(test)]
pub(crate) use tests::{can, meanwhile};

/// Opens the same file once more, whatever it is called by now. Where that does not work, only names are left: the one it had, and if that
/// does not lead to it any more, the one that Windows says it has now. Servers go by the name in any case, so both are compared.
fn again(file: &File, path: &Path, access: u32, share: u32) -> io::Result<File> {
    let is_it = |there: &File| are_same(file, there).is_ok_and(|same| same.is_some());
    let moved = || path_of(file).filter(|place| place != path).map(|place| grip(&place, access, share));
    let by_name = || {
        // Without numbers, one that looks the same could have taken its place. Otherwise it would only take longer to ask for that first.
        if id_of(file).is_err() {
            match moved() {
                Some(Ok(there)) if is_it(&there) => return Ok(there),
                Some(Err(e)) if util::is_in_use(&e) => return Err(e),
                _ => {}
            }
        }
        let there = grip(path, access, share);
        if there.as_ref().is_ok_and(is_it) { there } else { moved().unwrap_or(there) }
    };
    let other = match reopen(file, access, share) {
        Err(e) if !util::is_in_use(&e) && !file::is_deleted(file) => by_name(),
        result => result,
    }?;
    if are_same(file, &other)?.is_some() { Ok(other) } else { Err(another_one()) }
}

fn reopen(file: &File, access: u32, share: u32) -> io::Result<File> {
    if !can(Ability::Reopen) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    file::reopen(file, access, share)
}

/// Where the file with this number is by now, if it is on the same disk as the folder of the path. `None` if there is no such file any
/// more, but some servers may also say that if they cannot look for it. Nobody can rename or delete a file by a hand that has opened it
/// like that, so all it can tell is the place.
fn place_of_number(id: FileId, path: &Path) -> io::Result<Option<PathBuf>> {
    const ERROR_INVALID_PARAMETER: i32 = 87;
    if !can(Ability::Reopen) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let folder = look_at(path.parent().ok_or(io::ErrorKind::NotFound)?)?;
    match file::open_by_number(&folder, id.number, FILE_READ_ATTRIBUTES, FOR_ALL) {
        Ok(file) if file::is_deleted(&file) => Ok(None),
        Ok(file) => place_of_file(&file).map(Some),
        Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Opens what is at the path itself, even if that is a link. It stays the same file whatever `share` lets others do with its name.
fn grip(path: &Path, access: u32, share: u32) -> io::Result<File> {
    file::open_itself(path, access, share)
}

/// Opens the file or folder that the path leads to without reading it, whoever is using it.
fn look_at(path: &Path) -> io::Result<File> {
    file::open_target(path, FILE_READ_ATTRIBUTES, FOR_ALL)
}

/// Where an open file is at the moment. `None` on drives that only some programs know about.
pub(crate) fn path_of(file: &File) -> Option<PathBuf> {
    place_of_file(file).ok()
}

/// The same with the reason if there is none.
fn place_of_file(file: &File) -> io::Result<PathBuf> {
    if !can(Ability::Places) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    file::path_of(file).map(|path| plain_path(&path))
}

fn id_of(file: &File) -> io::Result<FileId> {
    let (volume, number, lasts) = file::number_of(file)?;
    // That is what servers say that do not tell files apart.
    if number == 0 || !can(Ability::Numbers) {
        return Err(io::Error::other(tr("파일을 구별할 수 없는 저장 위치", "This storage location cannot tell files apart")));
    }
    Ok(FileId { volume, number, lasts })
}

/// Files that must stay what they are while something is written next to them. Every job of many has the same ones, so
/// copies share them until one gets another file.
#[derive(Debug, Clone, Default)]
pub struct Protected(Arc<ProtectedFiles>);

#[derive(Debug, Clone, Default)]
struct ProtectedFiles {
    names: HashSet<String>,
    places: HashSet<(PathBuf, String)>,
    ids: HashSet<FileId>,
}

impl Protected {
    pub fn add(&mut self, path: &Path) {
        // An archive is usually among them already, and then there is nothing to copy.
        if let Some(place) = place_of(path).filter(|place| !self.0.places.contains(place)) {
            let files = Arc::make_mut(&mut self.0);
            files.names.insert(place.1.clone());
            files.places.insert(place);
        }
        if let Some(id) = Identity::of(path).ok().map(|i| i.id).filter(|id| !self.0.ids.contains(id)) {
            Arc::make_mut(&mut self.0).ids.insert(id);
        }
    }

    /// Whether this is where one of the files was, even if it is not there at the moment.
    pub fn is_place(&self, path: &Path) -> bool {
        // Hardly any name is among them, and only then it is worth asking for the folder.
        path.file_name().is_some_and(|name| self.0.names.contains(&name.to_string_lossy().to_lowercase()))
            && place_of(path).is_some_and(|place| self.0.places.contains(&place))
    }

    /// Whether the path leads to one of the files, whatever it is called there.
    pub fn is_file(&self, path: &Path) -> bool {
        !self.0.ids.is_empty() && Identity::of(path).is_ok_and(|i| self.0.ids.contains(&i.id))
    }

    pub fn holds(&self, path: &Path) -> bool {
        self.is_place(path) || self.is_file(path)
    }
}

/// The folder as Windows calls it, and the name in lower case.
fn place_of(path: &Path) -> Option<(PathBuf, String)> {
    let full = std::path::absolute(path).ok()?;
    let folder = full.parent()?;
    let folder = folder.canonicalize().unwrap_or_else(|_| folder.to_path_buf());
    Some((folder.to_string_lossy().to_lowercase().into(), full.file_name()?.to_string_lossy().to_lowercase()))
}

/// Deletes a file for good if it is still this one and nobody is writing to it. False if it is not. Between looking and
/// deleting, no other file can take its place. What is gone already is no problem.
pub fn remove_same(path: &Path, expected: &Identity) -> io::Result<bool> {
    remove_if(path, |file| Ok(Identity::of_file(file)? == *expected))
}

fn remove_if(path: &Path, is_it: impl Fn(&File) -> io::Result<bool>) -> io::Result<bool> {
    let file = match grip(path, DELETE | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_DELETE) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        result => result?,
    };
    // If it is a link, it is about the file behind it, but only the link goes.
    let is_right = if file.metadata()?.file_type().is_symlink() { is_it(&look_at(path)?)? } else { is_it(&file)? };
    if is_right {
        delete_protected(&file, path)?;
    }
    Ok(is_right)
}

/// Older disks do not let anybody delete a file that is read-only.
fn delete_protected(file: &File, path: &Path) -> io::Result<()> {
    delete_open(file).or_else(|e| if clear_read_only(file, path) { delete_open(file) } else { Err(e) })
}

/// Like [`util::clear_read_only`], but it is this very file, whatever is at the path by now.
fn clear_read_only(file: &File, path: &Path) -> bool {
    let attributes = file.metadata().map(|meta| Stamp::of(&meta).attributes);
    let Some(attributes) = attributes.ok().filter(|attributes| attributes & file::FILE_ATTRIBUTE_READONLY != 0) else { return false };
    let Ok(hand) = again(file, path, FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES, FOR_ALL) else { return false };
    // Zero means that nothing changes, and that is right for the times.
    let others = attributes & !file::FILE_ATTRIBUTE_READONLY;
    file::set_stamp(&hand, 0, 0, 0, if others == 0 { file::FILE_ATTRIBUTE_NORMAL } else { others }).is_ok()
}

/// How a file takes the place of another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// Others may still be reading the one that has to make room. Not every drive knows that.
    Newer,
    Older,
}

/// Gives a file another name on the same disk by the hand that holds it, wherever it is by now. Whatever has that name already only makes
/// room if there is a `way` for that, and otherwise it is an error. If one way does not work, it is up to the caller to try the other one:
/// by then, something else may have that name.
pub(crate) fn rename_open(file: &File, target: &Path, way: Option<Way>) -> io::Result<()> {
    let how = match way {
        None => Rename::IfFree,
        Some(Way::Older) => Rename::Replace,
        Some(Way::Newer) if !can(Ability::FreeNames) => return Err(io::ErrorKind::Unsupported.into()),
        Some(Way::Newer) => Rename::ReplaceOpen,
    };
    file::rename(file, target, how)
}

/// Gives a new file its name by the hand that has written it. Up to then, nobody else has had a chance to get in the way. Whatever has that
/// name already keeps it, and that is an error.
pub(crate) fn name_open(file: &File, name: &Path) -> io::Result<()> {
    if !can(Ability::NameOpen) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    rename_open(file, name, None)?;
    // Some disks even do that for a file that somebody has deleted. It goes away as soon as it is closed.
    if file::is_deleted(file) { Err(gone()) } else { Ok(()) }
}

/// Deletes a file by the hand that holds it, wherever it is by now. If somebody else has done so already, that is no problem.
pub(crate) fn delete_open(file: &File) -> io::Result<()> {
    if can(Ability::FreeNames) && file::delete_at_once(file).is_ok() {
        return Ok(());
    }
    file::delete(file).or_else(|e| if file::is_deleted(file) { Ok(()) } else { Err(e) })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use std::rc::Rc;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;

    type Intruder = Box<dyn FnMut(&Path)>;

    thread_local! {
        static INTRUDER: RefCell<Option<Intruder>> = const { RefCell::new(None) };
        static MISSING: Cell<&'static [Ability]> = const { Cell::new(&[]) };
        /// How often this thread has read a finished file again. For a large one on a slow disk, that takes as long as writing it.
        pub static READ_AGAIN: Cell<u32> = const { Cell::new(0) };
    }

    pub fn meanwhile(path: &Path) {
        INTRUDER.with_borrow_mut(|intruder| intruder.iter_mut().for_each(|intruder| intruder(path)));
    }

    pub fn can(what: Ability) -> bool {
        !MISSING.get().contains(&what)
    }

    /// Even if a test fails, the next one on this thread begins without what it has set.
    struct Reset(fn());

    impl Drop for Reset {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    /// Wherever somebody else could get in the way of this thread, `intruder` does. It gets the path that matters: that of a
    /// temporary file before it is there and when it has just been closed, and after that the one with the real name.
    pub fn with_intruder<T>(intruder: impl FnMut(&Path) + 'static, work: impl FnOnce() -> T) -> T {
        INTRUDER.set(Some(Box::new(intruder)));
        let _reset = Reset(|| INTRUDER.set(None));
        work()
    }

    /// As if everything that this thread does was on a drive that cannot do that.
    pub fn without<T>(missing: &'static [Ability], work: impl FnOnce() -> T) -> T {
        MISSING.set(missing);
        let _reset = Reset(|| MISSING.set(&[]));
        work()
    }

    pub const PERMISSIONS: u32 = 0x8;
    /// Files can have more than their contents, such as the mark of a download.
    pub const STREAMS: u32 = 0x4_0000;
    /// Names are free as soon as a file is deleted or replaced, also while others still read it.
    pub const FREE_NAMES: u32 = 0x400;
    pub const HARD_LINKS: u32 = 0x40_0000;
    const LINKS: u32 = 0x80;

    /// The tests are for every disk, but not every disk can do everything.
    pub fn disk_has(dir: &Path, what: u32) -> bool {
        let (folder, mut flags) = (look_at(dir).unwrap(), 0);
        unsafe { GetVolumeInformationByHandleW(HANDLE(folder.as_raw_handle()), None, None, None, Some(&mut flags), None) }.unwrap();
        flags & what != 0
    }

    /// Makes room for another file that has the same length and the same time, if the disk has a free name for it by then.
    pub fn put_another(path: &Path, make_room: impl Fn(&Path)) {
        let meta = path.metadata().unwrap();
        make_room(path);
        if fs::write(path, vec![b'x'; meta.len() as usize]).is_ok() {
            File::options().write(true).open(path).unwrap().set_modified(meta.modified().unwrap()).unwrap();
        }
    }

    /// Whether another file can always be told from the one that was there before.
    pub fn has_lasting_numbers(path: &Path) -> bool {
        Seen::of(path).unwrap().id.is_some_and(|id| id.lasts)
    }

    pub fn move_away(path: &Path) {
        fs::rename(path, path.with_file_name("moved.bin")).unwrap();
    }

    pub fn delete(path: &Path) {
        fs::remove_file(path).unwrap();
    }

    /// Unlike a link to a file, anybody may make one to a folder.
    fn link_folder(link: &Path, folder: &Path) {
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/j"]).arg(link).arg(folder).output().unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    pub fn protect(path: &Path) {
        let mut permissions = path.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// Everybody may put something into this folder, but nobody may take anything out or rename it.
    pub struct OneWay<'a>(&'a Path);

    impl OneWay<'_> {
        pub fn new(folder: &Path) -> OneWay<'_> {
            let one_way = OneWay(folder);
            one_way.set(&["/deny", "*S-1-1-0:(OI)(CI)(DE,DC)"]).unwrap();
            one_way
        }

        fn set(&self, how: &[&str]) -> io::Result<()> {
            let set = std::process::Command::new("icacls").arg(self.0).args(how).output()?;
            if set.status.success() { Ok(()) } else { Err(io::Error::other(format!("{set:?}"))) }
        }
    }

    impl Drop for OneWay<'_> {
        fn drop(&mut self) {
            let set = self.set(&["/reset", "/t"]);
            // Nobody would hear about the first failure if there was a second one.
            assert!(set.is_ok() || std::thread::panicking(), "{set:?}");
        }
    }

    #[test]
    fn files_are_known_by_every_name() {
        let dir = std::env::temp_dir().join(format!("dz-identity-{}", util::unique_id()));
        fs::create_dir_all(dir.join("Sub")).unwrap();
        let (file, other) = (dir.join("Album.zip"), dir.join("Sub").join("second name.zip"));
        fs::write(&file, "one").unwrap();
        let has_other = disk_has(&dir, HARD_LINKS);
        assert_eq!(fs::hard_link(&file, &other).is_ok(), has_other);
        fs::write(dir.join("x.zip"), "one").unwrap();
        let mut protected = Protected::default();
        assert!(!protected.holds(&file));
        protected.add(&file);
        assert!(protected.holds(&dir.join("sub").join("..").join("ALBUM.ZIP")) && protected.holds(&other) == has_other);
        assert!(!protected.is_place(&other) && !protected.holds(&dir.join("x.zip")) && !protected.holds(&dir.join("Sub").join("album.zip")));
        // Copies stay together as long as nothing new comes, and go their own ways after that.
        let mut copy = protected.clone();
        copy.add(&file);
        assert!(Arc::ptr_eq(&copy.0, &protected.0));
        copy.add(&dir.join("x.zip"));
        assert!(copy.holds(&dir.join("x.zip")) && copy.holds(&file) && !protected.holds(&dir.join("x.zip")));
        // Moved away for a moment. Its place is still taken, and the file is still known.
        fs::rename(&file, dir.join("moved.zip")).unwrap();
        assert!(protected.is_place(&file) && !protected.is_file(&file) && protected.is_file(&dir.join("moved.zip")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_same_file_is_removed() {
        let dir = std::env::temp_dir().join(format!("dz-remove-same-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.zip");
        fs::write(&file, "one").unwrap();
        let known = Identity::of(&file).unwrap();
        // Another file with the same name, length and time.
        let time = file.metadata().unwrap().modified().unwrap();
        fs::rename(&file, dir.join("b.zip")).unwrap();
        fs::write(&file, "two").unwrap();
        File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        assert!(!remove_same(&file, &known).unwrap() && file.exists());
        assert!(remove_same(&dir.join("gone.zip"), &known).unwrap());
        // Somebody is still writing to it.
        let writer = File::options().append(true).open(dir.join("b.zip")).unwrap();
        assert!(remove_same(&dir.join("b.zip"), &known).is_err());
        drop(writer);
        protect(&dir.join("b.zip"));
        assert!(remove_same(&dir.join("b.zip"), &known).unwrap() && !dir.join("b.zip").exists());

        // Of a link, only the link itself goes. Not everybody may make one that leads to a file.
        let known = Identity::of(&file).unwrap();
        if std::os::windows::fs::symlink_file(&file, dir.join("link.zip")).is_ok() {
            assert!(remove_same(&dir.join("link.zip"), &known).unwrap() && dir.join("link.zip").symlink_metadata().is_err() && file.exists());
        }
        if disk_has(&dir, LINKS) {
            let (folder, link) = (dir.join("folder"), dir.join("link"));
            fs::create_dir(&folder).unwrap();
            link_folder(&link, &folder);
            let is_link = |file: io::Result<File>| file.unwrap().metadata().unwrap().file_type().is_symlink();
            assert!(is_link(grip(&link, FILE_READ_ATTRIBUTES, FOR_ALL)) && !is_link(look_at(&link)));
            assert!(remove_same(&link, &Identity::of(&folder).unwrap()).unwrap() && link.symlink_metadata().is_err() && folder.exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// Whatever others do with its name, it is this file that gets another name or goes away.
    #[test]
    fn a_file_is_renamed_and_deleted_by_the_hand_that_holds_it() {
        rename_and_delete();
        without(&[Ability::FreeNames], rename_and_delete);
    }

    fn rename_and_delete() {
        let dir = std::env::temp_dir().join(format!("dz-grip-{}", util::unique_id()));
        let deep = dir.join("a".repeat(120)).join("b".repeat(120));
        fs::create_dir_all(&deep).unwrap();
        let has_free_names = can(Ability::FreeNames) && disk_has(&dir, FREE_NAMES);
        let grip = |path: &Path| grip(path, DELETE | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_DELETE);
        for folder in [&dir, &deep] {
            let write = |name: &str, text: &str| {
                fs::write(folder.join(name), text).unwrap();
                folder.join(name)
            };
            let read = |name: &str| fs::read_to_string(folder.join(name)).unwrap();
            let (path, theirs) = (write("1.tmp", "mine"), write("theirs", "theirs"));
            let file = grip(&path).unwrap();
            assert!(fs::write(&path, "x").is_err() && hold(&path).is_err());
            assert_eq!(rename_open(&file, &theirs, None).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            rename_open(&file, &folder.join("a longer name.txt"), None).unwrap();
            // Somebody moves it away and puts another one there.
            fs::rename(folder.join("a longer name.txt"), folder.join("moved")).unwrap();
            write("a longer name.txt", "new");
            rename_open(&file, &folder.join("2.txt"), None).unwrap();
            assert_eq!((read("2.txt"), read("a longer name.txt"), folder.join("moved").exists()), ("mine".into(), "new".into(), false));
            // Others may still read what has to make room, but not on every disk.
            let reader = look_at(&theirs).unwrap();
            assert!(rename_open(&file, &theirs, Some(Way::Older)).is_err());
            assert_eq!(rename_open(&file, &theirs, Some(Way::Newer)).is_ok(), has_free_names);
            drop(reader);
            // Where that does not work, it is not turned into the older way, although nobody is reading any more.
            assert_eq!(rename_open(&file, &theirs, Some(Way::Newer)).is_ok(), has_free_names);
            assert_eq!((read("theirs"), folder.join("2.txt").exists()), (if has_free_names { "mine" } else { "theirs" }.into(), !has_free_names));
            rename_open(&file, &theirs, Some(Way::Older)).unwrap();
            assert_eq!((read("theirs"), folder.join("2.txt").exists()), ("mine".into(), false));
            delete_open(&file).unwrap();
            drop(file);
            assert!(!theirs.exists() && read("a longer name.txt") == "new");

            // Somebody was faster, and maybe even puts another one there.
            let path = write("3.tmp", "mine");
            let file = grip(&path).unwrap();
            fs::remove_file(&path).unwrap();
            let is_taken = fs::write(&path, "theirs").is_ok();
            delete_open(&file).unwrap();
            drop(file);
            assert_eq!(path.exists(), is_taken);
        }
        util::remove_tree(&dir).unwrap();
    }

    /// Closes a new file, and somebody else does something right after that.
    fn finished(path: &Path, intruder: impl Fn(&Path) + 'static) -> Own {
        let mut file = create_own(path).unwrap();
        file.write_all(b"mine").unwrap();
        with_intruder(move |path| intruder(path), || Own::close(file, path.to_path_buf()))
    }

    fn set_other_time(path: &Path) {
        let before = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        File::options().write(true).open(path).unwrap().set_modified(before).unwrap();
    }

    /// As soon as a file is closed, others can do anything to it. Still, no other one is taken for it.
    #[test]
    fn a_finished_file_is_not_mistaken_for_another() {
        close_and_rename();
        without(&[Ability::FreeNames], close_and_rename);
        without(&[Ability::Numbers], close_and_rename);
        // Here, only its names lead to a file.
        without(&[Ability::Reopen], close_and_rename);
        without(&[Ability::Reopen, Ability::Numbers], close_and_rename);
    }

    fn close_and_rename() {
        let dir = std::env::temp_dir().join(format!("dz-own-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let [path, moved, target] = ["1.tmp", "moved.bin", "a.txt"].map(|name| dir.join(name));
        let read = |path: &Path| fs::read_to_string(path).ok();
        let clear = || fs::read_dir(&dir).unwrap().for_each(|entry| fs::remove_file(entry.unwrap().path()).unwrap());

        // From outside, the other one looks the same.
        let mut own = finished(&path, |path| put_another(path, move_away));
        assert_eq!((read(&path), read(&moved)), (Some("xxxx".into()), Some("mine".into())));
        own.rename(&target, None).unwrap();
        assert!(own.path == target && own.place() == target && own.seen.unwrap().is(&look_at(&target).unwrap()).unwrap());
        assert_eq!((read(&path), read(&moved), read(&target)), (Some("xxxx".into()), None, Some("mine".into())));
        own.remove().unwrap();
        drop(own);
        assert_eq!((read(&path), read(&target)), (Some("xxxx".into()), None));
        clear();

        // Nothing has taken its place, and still nobody thinks that it is gone.
        let mut own = finished(&path, move_away);
        own.remove().unwrap();
        drop(own);
        assert_eq!((read(&path), read(&moved)), (None, None));
        let reader = Rc::<RefCell<Option<File>>>::default();
        let (theirs, place) = (reader.clone(), moved.clone());
        let mut own = finished(&path, move |path| {
            move_away(path);
            *theirs.borrow_mut() = Some(hold(&place).unwrap());
        });
        // Somebody is still reading it there.
        assert!(util::is_in_use(&own.remove().unwrap_err()) && own.place().file_name() == moved.file_name());
        *reader.borrow_mut() = None;
        own.remove().unwrap();
        drop(own);
        assert_eq!((read(&path), read(&moved)), (None, None));

        // Without it, there is nothing to rename and nothing to delete.
        let mut own = finished(&path, |path| put_another(path, delete));
        assert_eq!(own.rename(&target, None).unwrap_err().kind(), io::ErrorKind::NotFound);
        own.remove().unwrap();
        let theirs = read(&path);
        drop(own);
        assert_eq!((theirs.is_some(), read(&path), read(&target)), (disk_has(&dir, FREE_NAMES), theirs, None));
        clear();

        // What is not all of it, or more, gets no name and stays.
        for text in ["min", "mine and more"] {
            let mut own = finished(&path, move |path| fs::write(path, text).unwrap());
            assert!(own.rename(&target, None).is_err() && own.remove().is_err() && own.place() == path);
            drop(own);
            assert_eq!((read(&path).as_deref(), read(&target)), (Some(text), None));
            clear();
        }

        // A server may set the time by its own clock when a file is closed. From then on, that is the right one.
        let mut own = finished(&path, set_other_time);
        assert!(own.seen.unwrap().is(&look_at(&path).unwrap()).unwrap());
        own.rename(&target, None).unwrap();
        assert!(own.seen.unwrap().is(&look_at(&target).unwrap()).unwrap());
        drop(own);
        clear();

        // From then on, there is nothing left to do for others but to read it.
        let mut own = finished(&path, |_| ());
        for target in [&target, &dir.join("b.txt")] {
            assert!(fs::write(&own.path, "x").is_err() && fs::rename(&own.path, &moved).is_err() && fs::remove_file(&own.path).is_err());
            assert_eq!(fs::read(&own.path).unwrap(), b"mine");
            own.rename(target, None).unwrap();
        }
        drop(own);
        clear();

        // Somebody is still reading, and does not want it to go away meanwhile.
        let reader = Rc::<RefCell<Option<File>>>::default();
        let theirs = reader.clone();
        let mut own = finished(&path, move |path| *theirs.borrow_mut() = Some(hold(path).unwrap()));
        let error = own.rename(&target, None).unwrap_err();
        assert!(util::is_in_use(&error) && own.remove().is_err() && path.exists());
        *reader.borrow_mut() = None;
        own.rename(&target, None).unwrap();
        own.remove().unwrap();
        drop(own);
        assert!(!path.exists() && !target.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    /// An old disk keeps what is read-only. Whoever has put another file there keeps that as it is.
    #[test]
    fn only_the_same_file_loses_its_protection() {
        let dir = std::env::temp_dir().join(format!("dz-protected-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let (path, moved) = (dir.join("1.tmp"), dir.join("moved.bin"));
        let swap = |path: &Path| {
            protect(path);
            put_another(path, move_away);
            protect(path);
        };
        for missing in [&[Ability::FreeNames][..], &[Ability::FreeNames, Ability::Reopen]] {
            without(missing, || {
                finished(&path, protect).remove().unwrap();
                assert!(!path.exists());
                let mut own = finished(&path, swap);
                own.remove().unwrap();
                assert_eq!(own.place().file_name(), moved.file_name());
                drop(own);
                assert!(!moved.exists());
                assert!(fs::read(&path).unwrap() == b"xxxx" && path.metadata().unwrap().permissions().readonly());

                // The same for what is only known by its path.
                let known = Identity::of(&path).unwrap();
                assert!(remove_same(&path, &known).unwrap() && !path.exists());
            });
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// It is only about the new name, and nothing else that has it by now is taken for the file.
    #[test]
    fn another_name_is_not_mistaken_for_another_file() {
        let dir = std::env::temp_dir().join(format!("dz-named-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        if disk_has(&dir, HARD_LINKS) {
            let [source, path, target] = ["moved.bin", "1.tmp", "a.txt"].map(|name| dir.join(name));
            let read = |path: &Path| fs::read_to_string(path).ok();
            fs::write(&source, "mine").unwrap();
            let named = |intruder: fn(&Path)| {
                fs::hard_link(&source, &path).unwrap();
                with_intruder(intruder, || Own::named(path.clone(), &find(&source, None).unwrap()))
            };
            let mut own = named(|_| ()).unwrap();
            assert!(own.seen.unwrap().is(&look_at(&source).unwrap()).unwrap());
            own.rename(&target, None).unwrap();
            assert_eq!((read(&path), read(&source), read(&target)), (None, Some("mine".into()), Some("mine".into())));
            own.remove().unwrap();
            drop(own);
            assert_eq!((read(&source), read(&target)), (Some("mine".into()), None));

            assert!(named(|path| put_another(path, delete)).is_err());
            assert_eq!((read(&path), read(&source)), (Some("xxxx".into()), Some("mine".into())));
            fs::remove_file(&path).unwrap();
            assert_eq!(named(delete).err().unwrap().kind(), io::ErrorKind::NotFound);
            // This one even leads back to it, but not everybody may make such links.
            let link = |path: &Path| {
                delete(path);
                let _ = std::os::windows::fs::symlink_file("moved.bin", path);
            };
            assert!(named(link).is_err() && read(&source).is_some());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// What a link leads to has been closed for a while, so somebody may have done anything to it.
    #[test]
    fn the_original_of_a_link_is_still_the_one_from_here() {
        let dir = std::env::temp_dir().join(format!("dz-original-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let [path, moved] = ["a.txt", "moved.bin"].map(|name| dir.join(name));
        fs::write(&path, "mine").unwrap();
        let seen = Seen::of(&path).ok();
        let found = find(&path, seen).unwrap();
        // It is in nobody's way, and it is still the same with something else in it.
        fs::write(&path, "mine and more").unwrap();
        assert!(find(&path, seen).is_ok() && fs::write(&path, "again").is_ok());
        let mut text = String::new();
        std::io::Read::read_to_string(&mut hold_found(&found, &path).unwrap(), &mut text).unwrap();
        assert_eq!(text, "again");
        // From outside, the other one looks the same.
        let (seen, is_told) = (Seen::of(&path).ok(), has_lasting_numbers(&path));
        put_another(&path, move_away);
        assert!(hold_found(&found, &path).is_err() && find(&path, seen).is_err() == is_told && find(&path, None).is_ok());
        assert!(hold_found(&found, &moved).is_ok());
        // Not every disk deletes a file completely while it is still open somewhere.
        drop(found);
        // Not even a link that leads to the right one is taken for it, but not everybody may make such links.
        fs::remove_file(&path).unwrap();
        if std::os::windows::fs::symlink_file("moved.bin", &path).is_ok() {
            assert!(find(&path, seen).is_err() && find(&path, None).is_err());
        }
        if disk_has(&dir, LINKS) {
            link_folder(&dir.join("link"), &dir);
            assert!(find(&dir.join("link"), None).is_err() && find(&dir, None).is_ok());
            fs::remove_dir(dir.join("link")).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// Nobody has it in their hands, so only its path and its number lead to it.
    #[test]
    fn a_finished_file_can_be_found_by_its_name_or_its_number() {
        let dir = std::env::temp_dir().join(format!("dz-by-name-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let [path, target, moved] = ["1.tmp", "a.txt", "moved.bin"].map(|name| dir.join(name));
        let caught = |seen: Option<Seen>| Own { path: path.clone(), seen, link: None, held: None, sum: None, trust: Trust::Open };
        fs::write(&path, "mine").unwrap();
        let seen = Seen::of(&path).unwrap();
        // Nobody could tell whether it is the one.
        assert!(caught(None).remove().is_err() && path.exists());
        put_another(&path, move_away);
        without(&[Ability::Reopen], || {
            assert!(caught(Some(seen)).rename(&target, Some(Way::Newer)).is_err() && caught(Some(seen)).remove().is_err());
            assert_eq!((fs::read(&path).unwrap(), caught(Some(seen)).place()), (b"xxxx".to_vec(), path.clone()));
        });
        if has_lasting_numbers(&path) {
            // Somebody is still reading it there.
            let reader = hold(&moved).unwrap();
            assert!(util::is_in_use(&caught(Some(seen)).remove().unwrap_err()) && caught(Some(seen)).place().ends_with("moved.bin"));
            drop(reader);
            caught(Some(seen)).rename(&target, None).unwrap();
            assert_eq!([&path, &target].map(|path| fs::read(path).unwrap()), [b"xxxx", b"mine"]);
            // It is gone, although nobody has let go of it yet. That does not depend on what is at its path.
            let reader = look_at(&target).unwrap();
            fs::remove_file(&target).unwrap();
            for is_taken in [true, false] {
                assert_eq!(path.exists(), is_taken);
                assert_eq!(caught(Some(seen)).rename(&target, None).unwrap_err().raw_os_error(), gone().raw_os_error());
                assert!(caught(Some(seen)).remove().is_ok() && caught(Some(seen)).place() == path && !target.exists());
                let _ = fs::rename(&path, &moved);
            }
            drop(reader);
            fs::rename(&moved, &path).unwrap();
        } else {
            fs::remove_file(&moved).unwrap();
        }
        let mut own = caught(Seen::of(&path).ok());
        own.rename(&target, None).unwrap();
        own.remove().unwrap();
        drop(own);
        assert!(!path.exists() && !target.exists() && caught(Some(seen)).remove().is_ok());

        // Where files have numbers, nothing else counts. Elsewhere, both have to look the same.
        let known = |number: Option<u128>, size, modified, lasts| Seen { id: number.map(|number| FileId { volume: 1, number, lasts }), size, modified };
        let at = |number, size, modified| known(number, size, modified, true);
        let day = 864_000_000_000;
        assert!(at(Some(5), 3, day).is_same(&at(Some(5), 4, 2 * day)) && at(None, 3, day).is_same(&at(None, 3, day)));
        for other in [at(Some(6), 3, day), at(None, 3, day)] {
            assert!(!at(Some(5), 3, day).is_same(&other) && !other.is_same(&at(Some(5), 3, day)));
        }
        assert!(!at(None, 3, day).is_same(&at(None, 3, 2 * day)) && !at(None, 3, day).is_same(&at(None, 4, day)));
        // Only a number that lasts says for certain that it is another one.
        assert!(at(Some(5), 3, day).is_another(&at(Some(6), 3, day)) && !at(Some(5), 3, day).is_another(&at(Some(5), 4, 2 * day)));
        for other in [known(Some(6), 4, 2 * day, false), at(None, 4, 2 * day)] {
            assert!(!known(Some(5), 3, day, false).is_another(&other) && !at(Some(5), 3, day).is_another(&other));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// Between two hands, there is always a moment for others. So there is only one, as long as the drive goes along with that.
    #[test]
    fn a_kept_file_is_in_nobody_elses_hands() {
        let dir = std::env::temp_dir().join(format!("dz-kept-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let [path, target, moved] = ["1.tmp", "a.txt", "moved.bin"].map(|name| dir.join(name));
        let keep = || {
            let mut file = create_kept(&path).unwrap();
            file.write_all(b"mine").unwrap();
            let mut crc = Crc::default();
            crc.update(b"mine");
            Own::keep(file, path.clone(), Some(crc.value()))
        };
        let is_untouched = |own: &Own| {
            let is_open_to_others = File::options().write(true).open(&own.path).is_ok() || fs::rename(&own.path, &moved).is_ok() || fs::remove_file(&own.path).is_ok();
            !is_open_to_others && fs::read(&own.path).unwrap() == b"mine"
        };
        for missing in [&[][..], &[Ability::FreeNames], &[Ability::Numbers], &[Ability::Reopen]] {
            without(missing, || {
                READ_AGAIN.set(0);
                fs::write(&target, "old").unwrap();
                let mut own = with_intruder(|path| panic!("{path:?} was closed"), keep);
                assert!(is_untouched(&own));
                own.prove(|| false).unwrap();
                // Somebody is still using the old one. To read the new one again would not change that.
                let reader = hold(&target).unwrap();
                assert!([Way::Newer, Way::Older].iter().all(|way| own.rename(&target, Some(*way)).is_err()) && !own.step_back() && is_untouched(&own));
                drop(reader);
                assert!(own.rename(&target, None).is_err() && !own.step_back());
                own.rename(&target, Some(Way::Older)).unwrap();
                assert!(is_untouched(&own) && own.seen.unwrap().is(&look_at(&target).unwrap()).unwrap());
                own.remove().unwrap();
                drop(own);
                let mut own = keep();
                own.remove().unwrap();
                drop(own);
                assert_eq!((path.exists(), target.exists(), READ_AGAIN.get()), (false, false, 0), "{missing:?}");
            });
        }

        // Where it has to be closed first, it is read again, once.
        without(&[Ability::NameOpen], || {
            READ_AGAIN.set(0);
            let mut own = keep();
            assert!(own.rename(&target, None).is_err() && own.step_back() && !own.step_back());
            own.prove(|| true).unwrap();
            own.rename(&target, None).unwrap();
            own.remove().unwrap();
            drop(own);
            assert_eq!((path.exists(), target.exists(), READ_AGAIN.get()), (false, false, 1));
        });
        fs::remove_dir_all(dir).unwrap();
    }

    /// What was there before is only replaced if it is exactly what it was. That is not about a drive that rounds the time of a new file.
    #[test]
    fn what_makes_room_has_to_be_exactly_the_same() {
        let known = |number: Option<(u128, bool)>, size, modified| Seen { id: number.map(|(number, lasts)| FileId { volume: 1, number, lasts }), size, modified };
        let second = 10_000_000;
        // With a number that lasts, all three count.
        let old = known(Some((5, true)), 3, 5 * second);
        assert!(old.is_still(&old));
        for other in [known(Some((6, true)), 3, 5 * second), known(None, 3, 5 * second), known(Some((5, true)), 4, 5 * second), known(Some((5, true)), 3, 6 * second)] {
            assert!(!old.is_still(&other) && !other.is_still(&old), "{other:?}");
        }
        assert!(old.looks_like(&known(None, 3, 6 * second)));
        // Without one, it is still replaced as the user wants it, as long as length and time are the same.
        for number in [None, Some((5, false))] {
            let old = known(number, 3, 5 * second);
            assert!(old.is_still(&old) && old.is_still(&known(Some((6, false)), 3, 5 * second)));
            assert!([(4, 5 * second), (3, 6 * second), (3, 5 * second + 1)].iter().all(|(size, modified)| !old.is_still(&known(number, *size, *modified))));
        }
    }

    #[test]
    fn what_was_seen_is_known_again() {
        let dir = std::env::temp_dir().join(format!("dz-seen-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "one").unwrap();
        let seen = Seen::of(&file).unwrap();
        // As long as somebody holds on to it, it stays what it is. Others can still read it.
        let held = seen.hold(&file).unwrap().unwrap();
        fs::write(dir.join("b.txt"), "two").unwrap();
        assert!(fs::write(&file, "two").is_err() && fs::rename(dir.join("b.txt"), &file).is_err() && fs::remove_file(&file).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"one");
        drop(held);
        fs::rename(dir.join("b.txt"), &file).unwrap();
        assert!(seen.hold(&file).unwrap().is_none() && !seen.remove(&file).unwrap() && file.exists());

        // The time as a memory card gives it back.
        let at = |modified| Seen { id: None, size: 3, modified };
        let second = 10_000_000;
        assert!(at(5 * second).looks_like(&at(4 * second)) && at(5 * second).looks_like(&at(6 * second)));
        assert!(!at(5 * second).looks_like(&at(5 * second + 1)) && !at(5 * second).looks_like(&at(8 * second)));
        // Or a server that only keeps whole ones, or hundredths.
        assert!(at(5 * second + second / 2).looks_like(&at(5 * second)) && !at(5 * second + second / 2).looks_like(&at(3 * second)));
        assert!(at(5 * second + 1_100_007).looks_like(&at(5 * second + 1_100_000)) && !at(5 * second + 1_300_007).looks_like(&at(5 * second + 1_100_000)));
        fs::remove_dir_all(dir).unwrap();
    }
}
