use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, MoveFileExW, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, MOVE_FILE_FLAGS, OPEN_EXISTING,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_GET_DEVICE_NUMBER,
    IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

use crate::lang::many;
use crate::trf;
use windows_core::PCWSTR;

/// Null-terminated UTF-16.
pub fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

pub fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ *b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// Unique within this machine: process id, time and a counter.
pub fn unique_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// %LOCALAPPDATA%\DobongZip
pub fn app_data_dir() -> PathBuf {
    let named = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|p| p.is_absolute());
    named.or_else(local_app_data).unwrap_or_else(std::env::temp_dir).join("DobongZip")
}

/// The same folder for programs that were started without the variable.
fn local_app_data() -> Option<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None).ok()?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.as_ptr() as *const _));
        text.ok().map(PathBuf::from)
    }
}

/// Human-readable size with three significant digits, as Explorer shows it.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return trf!("{bytes}바이트"; "{}", many(bytes, "byte"));
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    // 1023.9 KB must not round up to "1024 KB".
    if value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if value >= 99.95 {
        0
    } else if value >= 9.995 {
        1
    } else {
        2
    };
    format!("{value:.digits$} {}", UNITS[unit])
}

/// 1234567 -> "1,234,567"
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Free bytes available to this user on the volume that holds `path` (or its nearest existing parent).
pub fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.is_dir())?;
    let name = wide(existing.as_os_str());
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(name.as_ptr()), Some(&mut free), None, None).ok()? };
    Some(free)
}

/// Root folder of the volume that holds `path` (or its nearest existing parent), null-terminated.
fn volume_root(path: &Path) -> Option<Vec<u16>> {
    let name = long_path(path.ancestors().find(|p| p.exists())?).ok()?;
    let mut root = vec![0u16; name.len().max(512)];
    unsafe { GetVolumePathNameW(PCWSTR(name.as_ptr()), &mut root) }.ok()?;
    Some(root)
}

/// Whether `path` is on another computer. Where nobody can tell, it could be.
pub fn is_remote(path: &Path) -> bool {
    // UNKNOWN, NO_ROOT_DIR and REMOTE
    volume_root(path).is_none_or(|root| matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 0 | 1 | 4))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskInfo {
    /// Physical disk number, when the volume lives on a single disk.
    pub number: Option<u32>,
    /// True only for drives that report a seek penalty (spinning disks).
    pub rotational: bool,
}

/// What kind of disk holds `path`. Network shares and unknown devices count as non-rotational.
pub fn disk_info(path: &Path) -> DiskInfo {
    let unknown = DiskInfo { number: None, rotational: false };
    let Some(root) = volume_root(path) else { return unknown };
    unsafe {
        let mut volume = [0u16; 64];
        if GetVolumeNameForVolumeMountPointW(PCWSTR(root.as_ptr()), &mut volume).is_err() {
            return unknown;
        }
        // "\\?\Volume{...}\" names the root folder; without the last backslash it names the device.
        let len = volume.iter().position(|c| *c == 0).unwrap_or(0);
        if len > 0 && volume[len - 1] == b'\\' as u16 {
            volume[len - 1] = 0;
        }
        // No access rights are needed for these queries, so this works without elevation.
        let Ok(device) = CreateFileW(
            PCWSTR(volume.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) else {
            return unknown;
        };
        let info = DiskInfo { number: device_number(device), rotational: seek_penalty(device) };
        let _ = CloseHandle(device);
        info
    }
}

unsafe fn seek_penalty(device: HANDLE) -> bool {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut result = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut returned = 0;
    DeviceIoControl(
        device,
        IOCTL_STORAGE_QUERY_PROPERTY,
        Some(&query as *const _ as *const _),
        size_of_val(&query) as u32,
        Some(&mut result as *mut _ as *mut _),
        size_of_val(&result) as u32,
        Some(&mut returned),
        None,
    )
    .is_ok()
        && result.IncursSeekPenalty != 0
}

unsafe fn device_number(device: HANDLE) -> Option<u32> {
    let mut result = STORAGE_DEVICE_NUMBER::default();
    let mut returned = 0;
    DeviceIoControl(
        device,
        IOCTL_STORAGE_GET_DEVICE_NUMBER,
        None,
        0,
        Some(&mut result as *mut _ as *mut _),
        size_of_val(&result) as u32,
        Some(&mut returned),
        None,
    )
    .ok()?;
    Some(result.DeviceNumber)
}

/// (total, available) physical memory in bytes.
pub fn memory() -> (u64, u64) {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() {
        (status.ullTotalPhys, status.ullAvailPhys)
    } else {
        (4 << 30, 1 << 30)
    }
}

/// So much memory always stays free. With less than that, Windows starts writing to the disk, and everything gets slow.
const MEMORY_RESERVE: u64 = 1 << 30;

/// How much memory something may take at the moment that would like to have up to `limit`.
pub fn memory_room(limit: u64) -> u64 {
    limit.min(memory().1.saturating_sub(MEMORY_RESERVE))
}

/// `len` zeros, or `None` if Windows has no more memory to give. `vec!` would end the program then.
pub fn try_vec(len: usize) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(len).ok()?;
    data.resize(len, 0);
    Some(data)
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

/// Runs `work` for every item on up to `threads` threads. If Windows does not give any, this one does it all.
pub fn for_each_parallel<T: Sync>(items: &[T], threads: usize, work: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    let run = || {
        while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
            work(item);
        }
    };
    std::thread::scope(|scope| {
        let start = |_: &usize| std::thread::Builder::new().spawn_scoped(scope, run).is_ok();
        // One item alone is not worth a thread.
        if items.len() < 2 || (0..threads.min(items.len())).filter(start).count() == 0 {
            run();
        }
    });
}

/// Threads for creating and deleting many files. Each operation mostly waits for virus scanners and
/// other file system filters. With Bitdefender, 16 threads create files 8 times as fast as one.
pub const FILE_THREADS: usize = 16;

/// True when the file was write-protected and is not any more. Links are left alone, because it is their target that
/// would change.
pub fn clear_read_only(path: &Path) -> bool {
    let Ok(meta) = path.symlink_metadata() else { return false };
    let mut permissions = meta.permissions();
    if meta.file_type().is_symlink() || !permissions.readonly() {
        return false;
    }
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).is_ok()
}

/// Runs `delete` and once more if only the write protection was in the way. Windows 11 ignores that on NTFS, but
/// neither on USB sticks nor for folders.
fn delete_protected(path: &Path, delete: fn(&Path) -> io::Result<()>) -> io::Result<()> {
    delete(path).or_else(|e| if clear_read_only(path) { delete(path) } else { Err(e) })
}

/// Gives a file another name on the same disk. Unlike `fs::rename`, this never takes the place of a file that has the
/// name already.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (long_path(from)?, long_path(to)?);
    let moved = unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVE_FILE_FLAGS(0)) };
    moved.map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

/// Null-terminated, and in a form that Windows also takes when it has more than 260 characters.
pub(crate) fn long_path(path: &Path) -> io::Result<Vec<u16>> {
    let full: Vec<u16> = std::path::absolute(path)?.as_os_str().encode_wide().collect();
    let prefix = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    let mut out = if full.len() < 240 || full.starts_with(&prefix(r"\\?\")) {
        full
    } else if full.starts_with(&prefix(r"\\")) {
        [&prefix(r"\\?\UNC\"), &full[2..]].concat()
    } else {
        [prefix(r"\\?\"), full].concat()
    };
    out.push(0);
    Ok(out)
}

/// A path as Windows calls it, in the form that everybody knows.
pub(crate) fn plain_path(path: &[u16]) -> PathBuf {
    let prefix = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    let plain = match path.strip_prefix(prefix(r"\\?\UNC\").as_slice()) {
        Some(server) => [&prefix(r"\\"), server].concat(),
        None => path.strip_prefix(prefix(r"\\?\").as_slice()).unwrap_or(path).to_vec(),
    };
    OsString::from_wide(&plain).into()
}

/// Whether somebody else is in the way of something. That may be over in a moment.
pub(crate) fn is_in_use(error: &io::Error) -> bool {
    const SHARING_VIOLATION: i32 = 32;
    const ACCESS_DENIED: i32 = 5;
    matches!(error.raw_os_error(), Some(SHARING_VIOLATION | ACCESS_DENIED))
}

/// Something that only one thread of all programs of this user may do at a time, until this is dropped.
pub struct Exclusive(HANDLE);

impl Exclusive {
    /// Waits for the others. `None` if `proceed` says no in the meantime, or if Windows does not play along.
    pub fn take(name: &str, proceed: impl Fn() -> bool) -> Option<Exclusive> {
        let name = wide_str(&format!(r"Local\DobongZip-{name}"));
        let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()?;
        loop {
            // "Abandoned" means that the other program crashed.
            match unsafe { WaitForSingleObject(mutex, 50) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Some(Exclusive(mutex)),
                WAIT_TIMEOUT if proceed() => {}
                _ => {
                    let _ = unsafe { CloseHandle(mutex) };
                    return None;
                }
            }
        }
    }
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Deletes a file even if it is write-protected.
pub fn remove_file(path: &Path) -> io::Result<()> {
    delete_protected(path, |p| fs::remove_file(p))
}

/// Deletes a folder with everything in it. Links are removed, not followed.
pub fn remove_tree(root: &Path) -> io::Result<()> {
    if root.symlink_metadata()?.file_type().is_symlink() {
        return fs::remove_dir(root);
    }
    let mut folders = vec![root.to_path_buf()];
    let mut files = Vec::new();
    let mut at = 0;
    while at < folders.len() {
        for entry in fs::read_dir(&folders[at])? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
        at += 1;
    }
    let failure = Mutex::new(None);
    for_each_parallel(&files, FILE_THREADS, |file| {
        // A link to a folder counts as a folder for deleting.
        if let Err(e) = remove_file(file).or_else(|e| fs::remove_dir(file).map_err(|_| e)) {
            if e.kind() != io::ErrorKind::NotFound {
                *failure.lock().unwrap() = Some(e);
            }
        }
    });
    if let Some(e) = failure.into_inner().unwrap() {
        return Err(e);
    }
    folders.iter().rev().try_for_each(|folder| delete_protected(folder, |p| fs::remove_dir(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(format_size(0), "0바이트");
        assert_eq!(format_size(1023), "1023바이트");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_size(1024 * 1024 - 1), "1.00 MB");
        assert_eq!(format_size(500 * 1024 * 1024 * 1024), "500 GB");
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1234567), "1,234,567");
    }

    #[test]
    fn memory_is_only_taken_if_it_is_there() {
        assert_eq!(memory_room(0), 0);
        assert!(memory_room(u64::MAX) < memory().0);
        assert_eq!((try_vec(0), try_vec(3)), (Some(vec![]), Some(vec![0; 3])));
        assert_eq!(try_vec(isize::MAX as usize), None);
    }

    #[test]
    fn the_data_folder_is_known_without_the_variable() {
        let folder = local_app_data().unwrap();
        assert!(folder.is_absolute() && folder.is_dir(), "{folder:?}");
        assert_eq!(app_data_dir(), folder.join("DobongZip"));
    }

    #[test]
    fn this_computer_is_not_another_one() {
        let dir = std::env::temp_dir().join(format!("dz-drive-{}", unique_id()));
        // Longer than what Windows takes without further ado.
        let deep = dir.join("a".repeat(120)).join("b".repeat(120));
        fs::create_dir_all(&deep).unwrap();
        for path in [&dir, &deep, &deep.join("c").join("not there.txt")] {
            assert!(!is_remote(path) && disk_info(path) == disk_info(&dir), "{path:?}");
        }
        assert!(is_remote(Path::new("")) && disk_info(Path::new("")) == DiskInfo { number: None, rotational: false });
        remove_tree(&dir).unwrap();
    }

    #[test]
    fn a_new_name_never_takes_the_place_of_another_file() {
        let dir = std::env::temp_dir().join(format!("dz-rename-{}", unique_id()));
        let deep = dir.join("a".repeat(120)).join("b".repeat(120));
        fs::create_dir_all(&deep).unwrap();
        for folder in [&dir, &deep] {
            let (one, two) = (folder.join("one.txt"), folder.join("two.txt"));
            fs::write(&one, "1").unwrap();
            fs::write(&two, "2").unwrap();
            assert_eq!(rename_new(&one, &two).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            rename_new(&one, &folder.join("three.txt")).unwrap();
            assert_eq!((fs::read(&two).unwrap(), fs::read(folder.join("three.txt")).unwrap()), (b"2".to_vec(), b"1".to_vec()));
        }
        remove_tree(&dir).unwrap();

        for path in [r"C:\a.txt".to_string(), format!(r"C:\{}\a.txt", "b".repeat(300)), format!(r"\\server\share\{}\a.txt", "b".repeat(300))] {
            let long = long_path(Path::new(&path)).unwrap();
            assert!(long.len() < 260 || long.starts_with(&wide_str(r"\\?\")[..4]));
            assert_eq!(plain_path(&long[..long.len() - 1]), Path::new(&path));
        }
    }

    #[test]
    fn only_one_at_a_time() {
        let name = format!("test-{}", unique_id());
        let running = AtomicUsize::new(0);
        for_each_parallel(&[(); 4], 4, |_| {
            for _ in 0..20 {
                let _turn = Exclusive::take(&name, || true).unwrap();
                assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0);
                std::thread::yield_now();
                running.fetch_sub(1, Ordering::SeqCst);
            }
        });
        let _turn = Exclusive::take(&name, || true);
        std::thread::scope(|scope| assert!(scope.spawn(|| Exclusive::take(&name, || false).is_none()).join().unwrap()));
    }

    #[test]
    fn protected_files_are_deleted_and_links_are_not_followed() {
        let dir = std::env::temp_dir().join(format!("dz-remove-{}", unique_id()));
        let (tree, other) = (dir.join("tree"), dir.join("other"));
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("precious.txt"), "x").unwrap();
        let protect = |path: &Path| {
            let mut permissions = path.metadata().unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(path, permissions).unwrap();
        };
        let file = tree.join("sub").join("protected.txt");
        fs::write(&file, "x").unwrap();
        protect(&file);
        protect(&tree.join("sub"));
        // A junction needs no special rights.
        let junction = |link: &Path| {
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/j"]).arg(link).arg(&other).output().unwrap();
            assert!(made.status.success(), "{made:?}");
        };
        junction(&tree.join("link"));
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
        junction(&tree);
        remove_tree(&tree).unwrap();
        assert!(!tree.exists() && other.join("precious.txt").exists());
        remove_tree(&dir).unwrap();
    }
}
