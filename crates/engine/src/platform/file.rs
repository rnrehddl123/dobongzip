//! Opening files in ways that the standard library does not know, and what Windows can tell about an open file or do with it.
//!
//! Whatever is asked for only fails with what Windows says. Not every disk and not every server can do everything in here.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::mem::offset_of;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    ExtendedFileIdType, FileAllocationInfo, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, FileRemoteProtocolInfo,
    FileRenameInfo, FileRenameInfoEx, FileStandardInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    MoveFileExW, OpenFileById, ReOpenFile, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ALLOCATION_INFO, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_128, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_NAME_NORMALIZED, FILE_REMOTE_PROTOCOL_INFO, FILE_RENAME_INFO,
    FILE_SHARE_MODE, FILE_STANDARD_INFO, MOVE_FILE_FLAGS,
};
use windows_core::PCWSTR;

use super::path::long_path;

/// What others may do with a file while it is open here.
pub const FILE_SHARE_READ: u32 = 1;
pub const FILE_SHARE_WRITE: u32 = 2;
pub const FILE_SHARE_DELETE: u32 = 4;
/// Nobody else has to care about whoever opens a file like that.
pub const FOR_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// What it is opened for.
pub const FILE_READ_DATA: u32 = 0x1;
pub const FILE_READ_ATTRIBUTES: u32 = 0x80;
pub const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
/// Also for giving it another name.
pub const DELETE: u32 = 0x1_0000;

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Without this one, nobody can open a folder.
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

// ---- opening ----

/// For reading, as long as nobody does what they may not while it is open here.
#[inline]
pub fn open(path: &Path, share: u32) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(share).open(path)
}

/// Opens what is at the path itself, even if that is a link or a folder.
#[inline]
pub fn open_itself(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new().access_mode(access).share_mode(share).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(path)
}

/// Opens the file or folder that the path leads to.
#[inline]
pub fn open_target(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new().access_mode(access).share_mode(share).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
}

/// A new file for writing, and for whatever else is in `access`.
#[inline]
pub fn create(path: &Path, access: u32, share: u32) -> io::Result<File> {
    const GENERIC_WRITE: u32 = 0x4000_0000;
    OpenOptions::new().write(true).create_new(true).access_mode(GENERIC_WRITE | access).share_mode(share).open(path)
}

/// A new file for nobody else. It is gone as soon as it is closed, and only gets to the disk if it does not fit into the memory.
pub fn create_temporary(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .attributes(FILE_ATTRIBUTE_TEMPORARY)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)
}

/// Opens the same file or folder once more, whatever it is called by now.
pub fn reopen(file: &File, access: u32, share: u32) -> io::Result<File> {
    let flags = FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let again = unsafe { ReOpenFile(handle(file), access, FILE_SHARE_MODE(share), flags) };
    again.map(|handle| unsafe { File::from_raw_handle(handle.0) }).map_err(last_error)
}

/// Opens the file with this number, if it is on the same disk as `neighbor`.
pub fn open_by_number(neighbor: &File, number: u128, access: u32, share: u32) -> io::Result<File> {
    let number = FILE_ID_DESCRIPTOR_0 { ExtendedFileId: FILE_ID_128 { Identifier: number.to_le_bytes() } };
    let wanted = FILE_ID_DESCRIPTOR { dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32, Type: ExtendedFileIdType, Anonymous: number };
    let flags = FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let found = unsafe { OpenFileById(handle(neighbor), &wanted, access, FILE_SHARE_MODE(share), None, flags) };
    found.map(|handle| unsafe { File::from_raw_handle(handle.0) }).map_err(last_error)
}

// ---- reading and writing ----

/// Reads from this place on, and maybe less than there is room for. Where the file goes on being read otherwise is not certain after that.
#[inline]
pub fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    file.seek_read(buffer, offset)
}

/// Writes to this place, and maybe less than all of it.
#[inline]
pub fn write_at(file: &File, data: &[u8], offset: u64) -> io::Result<usize> {
    file.seek_write(data, offset)
}

/// Reserves space so large files do not fragment.
pub fn preallocate(file: &File, size: u64) -> io::Result<()> {
    set(file, FileAllocationInfo, &FILE_ALLOCATION_INFO { AllocationSize: size as i64 })
}

// ---- what is known about a file ----

/// What there is besides its length. The times are in ticks, see [`super::time`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub attributes: u32,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
}

impl Stamp {
    /// All of that is known already, so nobody has to ask Windows again.
    #[inline]
    pub fn of(meta: &Metadata) -> Stamp {
        Stamp { attributes: meta.file_attributes(), created: meta.creation_time(), accessed: meta.last_access_time(), modified: meta.last_write_time() }
    }
}

/// Changes the times and the attributes. Whatever is 0 stays as it is.
pub fn set_stamp(file: &File, created: i64, accessed: i64, modified: i64, attributes: u32) -> io::Result<()> {
    let info = FILE_BASIC_INFO { CreationTime: created, LastAccessTime: accessed, LastWriteTime: modified, ChangeTime: 0, FileAttributes: attributes };
    set(file, FileBasicInfo, &info)
}

/// The disk of a file, and its number there. The last one tells whether the number lasts: some drives only know an older kind, and with a
/// few of them, a file gets another one each time somebody opens it.
pub fn number_of(file: &File) -> io::Result<(u64, u128, bool)> {
    let mut info = FILE_ID_INFO::default();
    if get(file, FileIdInfo, &mut info).is_ok() {
        return Ok((info.VolumeSerialNumber, u128::from_le_bytes(info.FileId.Identifier), true));
    }
    // Older file systems and some servers only know this one.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle(file), &mut info) }.map_err(last_error)?;
    Ok((info.dwVolumeSerialNumber as u64, (info.nFileIndexHigh as u128) << 32 | info.nFileIndexLow as u128, false))
}

/// Where an open file is at the moment, without any links on the way there. This is how Windows writes it, see [`super::path::plain_path`].
pub fn path_of(file: &File) -> io::Result<Vec<u16>> {
    // No path is longer than that.
    let mut room = vec![0u16; 1 << 15];
    let length = unsafe { GetFinalPathNameByHandleW(handle(file), &mut room, FILE_NAME_NORMALIZED) } as usize;
    if length == 0 || length > room.len() {
        return Err(io::Error::last_os_error());
    }
    room.truncate(length);
    Ok(room)
}

/// Whether the file is on a server. Local disks do not know this question.
pub fn is_remote(file: &File) -> bool {
    get(file, FileRemoteProtocolInfo, &mut FILE_REMOTE_PROTOCOL_INFO::default()).is_ok()
}

/// Whether somebody has deleted the file, and it is only still there because somebody has it open.
pub fn is_deleted(file: &File) -> bool {
    let mut info = FILE_STANDARD_INFO::default();
    get(file, FileStandardInfo, &mut info).is_ok() && info.DeletePending != 0
}

// ---- other names, and none at all ----

/// Gives a file another name on the same disk. Unlike `fs::rename`, this never takes the place of a file that has the
/// name already.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (long_path(from)?, long_path(to)?);
    let moved = unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVE_FILE_FLAGS(0)) };
    moved.map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

/// What happens to a file that has the new name already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rename {
    /// It keeps the name, and that is an error.
    IfFree,
    /// It has to make room, unless somebody has it open.
    Replace,
    /// It has to make room, also while others are still reading it. Not every drive knows that.
    ReplaceOpen,
}

/// Gives an open file another name on the same disk, wherever it is by now.
pub fn rename(file: &File, target: &Path, how: Rename) -> io::Result<()> {
    let name = long_path(target)?;
    // The name goes on behind the end of the structure, and that one has to begin at a multiple of 8.
    let size = offset_of!(FILE_RENAME_INFO, FileName) + size_of_val(name.as_slice());
    let mut room = vec![0u64; size.div_ceil(8)];
    let info = room.as_mut_ptr() as *mut FILE_RENAME_INFO;
    let (kind, flags) = match how {
        Rename::IfFree => (FileRenameInfo, 0),
        Rename::Replace => (FileRenameInfo, 1),
        // REPLACE_IF_EXISTS | POSIX_SEMANTICS
        Rename::ReplaceOpen => (FileRenameInfoEx, 0x1 | 0x2),
    };
    unsafe {
        // Without the zero at its end.
        (*info).FileNameLength = size_of_val(&name[1..]) as u32;
        (&raw mut (*info).FileName as *mut u16).copy_from_nonoverlapping(name.as_ptr(), name.len());
        (*info).Anonymous.Flags = flags;
        SetFileInformationByHandle(handle(file), kind, info as *const _, size as u32).map_err(last_error)
    }
}

/// Deletes an open file. Its name is free as soon as everybody has closed it, and what is read-only may be an error.
pub fn delete(file: &File) -> io::Result<()> {
    set(file, FileDispositionInfo, &FILE_DISPOSITION_INFO { DeleteFile: 1 })
}

/// The same, but the name is free at once, also while others still read, and read-only files go as well. Not every drive knows that.
pub fn delete_at_once(file: &File) -> io::Result<()> {
    // DELETE | POSIX_SEMANTICS | IGNORE_READONLY_ATTRIBUTE
    set(file, FileDispositionInfoEx, &FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_INFO_EX_FLAGS(0x1 | 0x2 | 0x10) })
}

// ---- how to ask ----

#[inline]
fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

/// Has to come right after the call, before anything else can go wrong.
fn last_error(_: windows_core::Error) -> io::Error {
    io::Error::last_os_error()
}

/// `info` has to be what belongs to this kind.
#[inline]
fn set<T>(file: &File, kind: FILE_INFO_BY_HANDLE_CLASS, info: &T) -> io::Result<()> {
    unsafe { SetFileInformationByHandle(handle(file), kind, info as *const T as *const _, size_of::<T>() as u32) }.map_err(last_error)
}

/// `info` has to be what belongs to this kind.
#[inline]
fn get<T>(file: &File, kind: FILE_INFO_BY_HANDLE_CLASS, info: &mut T) -> io::Result<()> {
    unsafe { GetFileInformationByHandleEx(handle(file), kind, info as *mut T as *mut _, size_of::<T>() as u32) }.map_err(last_error)
}
