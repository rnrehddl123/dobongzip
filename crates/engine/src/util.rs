use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{fs, io};

pub use dz_common::util::{cpu_count, fnv1a, for_each_parallel, format_count, format_size, unique_id};

pub use crate::platform::file::rename_new;
pub use crate::platform::path::{wide, wide_str};
pub use crate::platform::system::{memory, Exclusive};
pub use crate::platform::volume::{disk_info, is_remote, DiskInfo};
use crate::platform::{system, volume};

/// %LOCALAPPDATA%\DobongZip
pub fn app_data_dir() -> PathBuf {
    let named = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|p| p.is_absolute());
    named.or_else(system::local_app_data).unwrap_or_else(std::env::temp_dir).join("DobongZip")
}

/// Pictures of windows are compared with older ones, so they always show this many free bytes. 0 stands for the real number.
#[cfg(debug_assertions)]
static PRETENDED_SPACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(debug_assertions)]
pub fn pretend_free_space(bytes: u64) {
    PRETENDED_SPACE.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// Free bytes available to this user on the volume that holds `path` (or its nearest existing parent).
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(debug_assertions)]
    if let bytes @ 1.. = PRETENDED_SPACE.load(std::sync::atomic::Ordering::Relaxed) {
        return Some(bytes);
    }
    volume::free_space(path)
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

/// Whether somebody else is in the way of something. That may be over in a moment.
pub(crate) fn is_in_use(error: &io::Error) -> bool {
    const SHARING_VIOLATION: i32 = 32;
    const ACCESS_DENIED: i32 = 5;
    matches!(error.raw_os_error(), Some(SHARING_VIOLATION | ACCESS_DENIED))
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::platform::path::{long_path, plain_path};

    #[test]
    fn memory_is_only_taken_if_it_is_there() {
        assert_eq!(memory_room(0), 0);
        assert!(memory_room(u64::MAX) < memory().0);
        assert_eq!((try_vec(0), try_vec(3)), (Some(vec![]), Some(vec![0; 3])));
        assert_eq!(try_vec(isize::MAX as usize), None);
    }

    #[test]
    fn the_data_folder_is_known_without_the_variable() {
        let folder = system::local_app_data().unwrap();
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
