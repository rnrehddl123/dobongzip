//! Telling files apart by what they are, not only by what they are called. A path can lead to another file from one
//! moment to the next, and two paths can lead to the same one.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, SetFileInformationByHandle,
    BY_HANDLE_FILE_INFORMATION, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_ID_INFO,
};

use crate::lang::tr;
use crate::util;

const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_SHARE_DELETE: u32 = 4;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const DELETE: u32 = 0x1_0000;

/// The same for all names of a file, as long as it exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    volume: u64,
    number: u128,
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
        let meta = file.metadata()?;
        Ok(Identity { id: id_of(file)?, size: meta.len(), modified: meta.last_write_time() })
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
    pub fn of(path: &Path) -> io::Result<Seen> {
        Seen::of_file(&look_at(path)?)
    }

    pub fn of_file(file: &File) -> io::Result<Seen> {
        let meta = file.metadata()?;
        Ok(Seen { id: id_of(file).ok(), size: meta.len(), modified: meta.last_write_time() })
    }

    pub fn is(&self, file: &File) -> io::Result<bool> {
        let now = Seen::of_file(file)?;
        Ok(self.id == now.id && self.looks_like(&now))
    }

    /// Memory cards only keep every other second, and some only every hundredth of one.
    fn looks_like(&self, now: &Seen) -> bool {
        let is_rounded = |step: u64| now.modified.is_multiple_of(step) && self.modified.abs_diff(now.modified) < step;
        self.size == now.size && (self.modified == now.modified || is_rounded(20_000_000) || is_rounded(100_000))
    }

    /// The same file after it has got the name `path`. On memory cards that makes another one of it.
    pub fn moved_to(self, path: &Path) -> Seen {
        Seen::of(path).ok().filter(|now| self.looks_like(now)).unwrap_or(self)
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
    OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
}

/// Creates a file that nobody else can write to as long as it is open here, and that [`delete_open`] can remove.
pub(crate) fn create_own(path: &Path) -> io::Result<File> {
    const GENERIC_WRITE: u32 = 0x4000_0000;
    let open = |access| OpenOptions::new().write(true).create_new(true).access_mode(access).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(path);
    // Some folders let everybody put something in and take nothing out.
    open(GENERIC_WRITE | DELETE).or_else(|e| if e.kind() == io::ErrorKind::PermissionDenied { open(GENERIC_WRITE) } else { Err(e) })
}

/// Opens a file or folder without reading it, whoever is using it.
fn look_at(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn id_of(file: &File) -> io::Result<FileId> {
    let handle = HANDLE(file.as_raw_handle());
    let mut info = FILE_ID_INFO::default();
    let found = unsafe { GetFileInformationByHandleEx(handle, FileIdInfo, &mut info as *mut _ as *mut _, size_of_val(&info) as u32) };
    let id = if found.is_ok() {
        FileId { volume: info.VolumeSerialNumber, number: u128::from_le_bytes(info.FileId.Identifier) }
    } else {
        // Older file systems and some servers only know this one.
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(|_| io::Error::last_os_error())?;
        FileId { volume: info.dwVolumeSerialNumber as u64, number: (info.nFileIndexHigh as u128) << 32 | info.nFileIndexLow as u128 }
    };
    // That is what servers say that do not tell files apart.
    if id.number == 0 {
        return Err(io::Error::other(tr("파일을 구별할 수 없는 저장 위치", "This storage location cannot tell files apart")));
    }
    Ok(id)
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
    let is_link = match path.symlink_metadata() {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if is_link {
        // Only the link goes, not what is behind it.
        return if is_it(&look_at(path)?)? { util::remove_file(path).map(|_| true) } else { Ok(false) };
    }
    let file = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if !is_it(&file)? {
        return Ok(false);
    }
    delete_open(&file).or_else(|e| if util::clear_read_only(path) { delete_open(&file) } else { Err(e) })?;
    Ok(true)
}

/// Deletes a file by the hand that holds it, wherever it is by now.
pub(crate) fn delete_open(file: &File) -> io::Result<()> {
    // DELETE | POSIX_SEMANTICS | IGNORE_READONLY_ATTRIBUTE: the name is free at once, also while others still read.
    let modern = FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_INFO_EX_FLAGS(0x1 | 0x2 | 0x10) };
    let plain = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let handle = HANDLE(file.as_raw_handle());
    unsafe {
        if SetFileInformationByHandle(handle, FileDispositionInfoEx, &modern as *const _ as *const _, size_of_val(&modern) as u32).is_ok() {
            return Ok(());
        }
        SetFileInformationByHandle(handle, FileDispositionInfo, &plain as *const _ as *const _, size_of_val(&plain) as u32)
            .map_err(|_| io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn files_are_known_by_every_name() {
        let dir = std::env::temp_dir().join(format!("dz-identity-{}", util::unique_id()));
        fs::create_dir_all(dir.join("Sub")).unwrap();
        let (file, other) = (dir.join("Album.zip"), dir.join("Sub").join("second name.zip"));
        fs::write(&file, "one").unwrap();
        fs::hard_link(&file, &other).unwrap();
        fs::write(dir.join("x.zip"), "one").unwrap();
        let mut protected = Protected::default();
        assert!(!protected.holds(&file));
        protected.add(&file);
        assert!(protected.holds(&dir.join("sub").join("..").join("ALBUM.ZIP")) && protected.holds(&other));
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
        let mut permissions = dir.join("b.zip").metadata().unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(dir.join("b.zip"), permissions).unwrap();
        assert!(remove_same(&dir.join("b.zip"), &known).unwrap() && !dir.join("b.zip").exists());
        fs::remove_dir_all(dir).unwrap();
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
        fs::remove_dir_all(dir).unwrap();
    }
}
