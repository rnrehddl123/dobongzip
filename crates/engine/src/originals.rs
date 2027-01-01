//! Deleting files that are in an archive now. Only what was really put into it goes, and only if nobody has touched it
//! since. A folder goes when it is empty, never with something in it that nobody has looked at.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::{fs, io};

use crate::error::{Error, Result};
use crate::identity::{remove_same, Identity};
use crate::lang::tr;
use crate::streams::lock;
use crate::{recycle, util};

/// The files and folders that an archive was made from.
#[derive(Debug, Clone, Default)]
pub struct Originals {
    /// What was chosen.
    pub(crate) roots: Vec<PathBuf>,
    /// As they were when they were read. `None` if nobody can tell. What nobody misses, such as "Thumbs.db", stayed out of
    /// the archive and is here all the same.
    pub(crate) files: HashMap<PathBuf, Option<Identity>>,
    pub(crate) folders: HashSet<PathBuf>,
    /// Somebody wrote to one of the files while it was being read. That may not be seen any more by now, because its time can be put
    /// back, so none of them may go, whatever they look like.
    pub(crate) has_changed: bool,
}

/// What is there now. Everything in it may go.
#[derive(Default)]
struct Found {
    files: Vec<(PathBuf, Identity)>,
    /// Parents before children, in whatever order they were chosen.
    folders: BTreeSet<PathBuf>,
}

impl Originals {
    /// Deletes all of them, or none if anything is different from when it was read: then the error is
    /// [`Error::Changed`]. If something only gets in the way while deleting, the rest stays and the error says so.
    pub fn delete(&self, for_good: bool, owner: Option<isize>) -> Result<()> {
        if self.has_changed {
            return Err(Error::Changed);
        }
        let found = self.look()?;
        let some_left = || Error::Other(tr("지우는 동안 새로 생기거나 바뀐 파일은 남겼습니다.", "Files that appeared or changed during deletion were kept.").into());
        if for_good {
            let failure = Mutex::new(None);
            util::for_each_parallel(&found.files, util::FILE_THREADS, |(path, identity)| {
                let error = match remove_same(path, identity) {
                    Ok(true) => return,
                    Ok(false) => some_left(),
                    Err(e) => Error::io(tr("원본을 삭제하지", "delete the original"), path, &e),
                };
                lock(&failure).get_or_insert(error);
            });
            let failure = lock(&failure).take();
            if let Some(error) = failure {
                return Err(error);
            }
        } else if !found.files.is_empty() {
            // One by one, because a whole folder would take along whatever has just come into it.
            recycle::recycle(&found.files.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(), owner)?;
        }
        match remove_empty(found.folders).into_iter().next() {
            None => Ok(()),
            Some((_, e)) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Err(some_left()),
            Some((folder, e)) => Err(Error::io(tr("원본을 삭제하지", "delete the original"), &folder, &e)),
        }
    }

    fn look(&self) -> Result<Found> {
        let mut found = Found::default();
        let mut seen = HashSet::new();
        let mut stack = self.roots.clone();
        while let Some(path) = stack.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let meta = match path.symlink_metadata() {
                Ok(meta) => meta,
                // Someone was faster.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io(tr("원본을 확인하지", "check the original"), &path, &e)),
            };
            if meta.file_type().is_symlink() {
                return Err(Error::Changed);
            }
            if meta.is_dir() {
                if !self.folders.contains(&path) {
                    return Err(Error::Changed);
                }
                let unreadable = |e: io::Error| Error::io(tr("원본을 확인하지", "check the original"), &path, &e);
                for entry in fs::read_dir(&path).map_err(unreadable)? {
                    stack.push(entry.map_err(unreadable)?.path());
                }
                found.folders.insert(path);
                continue;
            }
            // Whatever it is called: nobody has looked at it.
            let Some(Some(identity)) = self.files.get(&path) else { return Err(Error::Changed) };
            found.files.push((path, *identity));
        }
        let files = std::mem::take(&mut found.files);
        found.files = still_the_same(&files)?;
        Ok(found)
    }
}

/// Those that are still there. [`Error::Changed`] if one of them is not the same any more, or if nobody can tell.
fn still_the_same(files: &[(PathBuf, Identity)]) -> Result<Vec<(PathBuf, Identity)>> {
    let (gone, is_changed) = (Mutex::new(HashSet::new()), AtomicBool::new(false));
    util::for_each_parallel(files, util::FILE_THREADS, |(path, known)| match Identity::of(path) {
        Ok(now) if now == *known => {}
        // What is gone already cannot be lost.
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => {
            lock(&gone).insert(path.clone());
        }
        _ => is_changed.store(true, Ordering::Relaxed),
    });
    if is_changed.into_inner() {
        return Err(Error::Changed);
    }
    let gone = std::mem::take(&mut *lock(&gone));
    Ok(files.iter().filter(|(path, _)| !gone.contains(path)).cloned().collect())
}

/// Deletes those of the folders that are empty, or are so without the others. Parents have to come before their children. Returns what
/// stays, and why, this time with the children first. Nobody waits before all of them have been tried, and then for all of the others
/// together: there may be hundreds of them.
pub(crate) fn remove_empty(folders: impl IntoIterator<Item = PathBuf>) -> Vec<(PathBuf, io::Error)> {
    const MOST_RETRIES: u32 = 5;
    let (mut waiting, mut left) = (folders.into_iter().collect::<Vec<_>>(), Vec::new());
    waiting.reverse();
    for attempt in 0..=MOST_RETRIES {
        // Something in these may still go.
        let mut parents = HashSet::new();
        for folder in std::mem::take(&mut waiting) {
            let remove = || fs::remove_dir(&folder).or_else(|e| if util::clear_read_only(&folder) { fs::remove_dir(&folder) } else { Err(e) });
            // The last file in it may not be quite gone yet, because a virus scanner is holding on to it.
            let is_empty = || fs::read_dir(&folder).is_ok_and(|mut entries| entries.next().is_none());
            match remove() {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) if attempt < MOST_RETRIES && (parents.contains(&folder) || is_empty()) => {
                    parents.extend(folder.parent().map(Path::to_path_buf));
                    waiting.push(folder);
                }
                Err(e) => left.push((folder, e)),
            }
        }
        if waiting.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20 << attempt));
    }
    left
}

/// Deletes the files of an archive if all of them are still the ones that were opened. [`Error::Changed`] if not.
pub fn delete_same(files: &[(PathBuf, Option<Identity>)], for_good: bool, owner: Option<isize>) -> Result<()> {
    let known: Option<Vec<_>> = files.iter().map(|(path, known)| Some((path.clone(), (*known)?))).collect();
    let there = still_the_same(&known.ok_or(Error::Changed)?)?;
    if !for_good {
        // Windows would complain about those that are gone.
        return if there.is_empty() { Ok(()) } else { recycle::recycle(&there.into_iter().map(|(path, _)| path).collect::<Vec<_>>(), owner) };
    }
    for (path, known) in &there {
        match remove_same(path, known) {
            Ok(true) => {}
            Ok(false) => return Err(Error::Changed),
            Err(e) => return Err(Error::io(tr("원본을 삭제하지", "delete the original"), path, &e)),
        }
    }
    Ok(())
}

/// The same for programs without anybody who could answer, and only by way of the recycle bin, see [`recycle::recycle_only`]. Whoever hears that an
/// archive is in there wants to find all of it, so a volume that is gone already counts as a change here, and then nothing goes.
pub fn recycle_same_only(files: &[(PathBuf, Option<Identity>)]) -> Result<()> {
    let known: Option<Vec<_>> = files.iter().map(|(path, known)| Some((path.clone(), (*known)?))).collect();
    let known = known.ok_or(Error::Changed)?;
    let there = still_the_same(&known)?;
    if there.is_empty() || there.len() != known.len() { Err(Error::Changed) } else { recycle::recycle_only(&there) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    /// Somebody is looking into a hundred folders that would be empty. That takes no longer than with one.
    #[test]
    fn nobody_waits_for_one_empty_folder_after_the_other() {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let dir = std::env::temp_dir().join(format!("dz-empty-folders-{}", util::unique_id()));
        let make = || {
            let mut folders = vec![dir.join("out")];
            for number in 0..100 {
                let outer = dir.join("out").join(format!("{number:02}"));
                folders.extend([outer.clone(), outer.join("inner")]);
                fs::create_dir_all(outer.join("inner")).unwrap();
            }
            folders
        };
        // Whoever has a folder open like that does not let anybody delete it.
        let open = |folder: &PathBuf| fs::OpenOptions::new().read(true).share_mode(1).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(folder).unwrap();
        let is_inner = |folder: &&PathBuf| folder.ends_with("inner");

        let folders = make();
        let readers: Vec<fs::File> = folders.iter().filter(is_inner).map(open).collect();
        // Not everybody looks for so long. The folders around them go as well then.
        let leaves = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(readers);
        });
        assert!(remove_empty(folders).is_empty() && !dir.join("out").exists());
        leaves.join().unwrap();

        let folders = make();
        let readers: Vec<fs::File> = folders.iter().filter(is_inner).take(50).map(open).collect();
        fs::write(dir.join("out").join("77").join("theirs.txt"), "x").unwrap();
        let since = Instant::now();
        let left = remove_empty(folders.clone());
        assert!(since.elapsed() < Duration::from_secs(10), "{:?}", since.elapsed());
        // Fifty of them, those around them, one with something else in it, and the one around all of that.
        assert_eq!(left.len(), 102);
        for (at, (folder, e)) in left.iter().enumerate() {
            assert!(folder.exists() && util::is_in_use(e) == folder.ends_with("inner"), "{} {e}", folder.display());
            assert!(!left[at..].iter().skip(1).any(|(other, _)| other.starts_with(folder)), "{} comes too early", folder.display());
        }
        assert_eq!(folders.iter().filter(|folder| folder.exists()).count(), 102);
        drop(readers);
        assert_eq!(remove_empty(folders).len(), 2);
        util::remove_tree(&dir).unwrap();
    }

    #[test]
    fn a_volume_that_is_gone_does_not_keep_the_others() {
        let dir = std::env::temp_dir().join(format!("dz-gone-volume-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        for for_good in [true, false] {
            let volumes: Vec<(PathBuf, Option<Identity>)> = (1..=3)
                .map(|number| {
                    let path = dir.join(format!("a.zip.{number:03}"));
                    fs::write(&path, "x").unwrap();
                    let identity = Identity::of(&path).ok();
                    (path, identity)
                })
                .collect();
            fs::remove_file(&volumes[1].0).unwrap();
            // Nobody knows which one that was.
            let unknown = [volumes[0].clone(), (volumes[2].0.clone(), None)];
            assert_eq!(delete_same(&unknown, for_good, None), Err(Error::Changed));
            assert_eq!(delete_same(&volumes, for_good, None), Ok(()));
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
            assert_eq!(delete_same(&volumes, for_good, None), Ok(()));
        }
        fs::remove_dir(dir).unwrap();
    }

    /// Nobody should hear that an archive is in the bin if a part of it is somewhere else.
    #[test]
    fn a_volume_that_is_gone_keeps_the_others_out_of_the_bin() {
        let dir = std::env::temp_dir().join(format!("dz-strict-volume-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let volumes: Vec<(PathBuf, Option<Identity>)> = (1..=3)
            .map(|number| {
                let path = dir.join(format!("a.zip.{number:03}"));
                fs::write(&path, format!("volume {number}")).unwrap();
                let identity = Identity::of(&path).ok();
                (path, identity)
            })
            .collect();
        // Nobody knows which one that was.
        let unknown = [volumes[0].clone(), (volumes[2].0.clone(), None)];
        assert_eq!(recycle_same_only(&unknown), Err(Error::Changed));
        // Somebody has moved them elsewhere, one after the other.
        for gone in [1, 0, 2] {
            fs::rename(&volumes[gone].0, dir.join(format!("moved {gone}"))).unwrap();
            assert_eq!(recycle_same_only(&volumes), Err(Error::Changed), "{gone}");
            let mut there: Vec<String> = fs::read_dir(&dir).unwrap().map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap()).collect();
            there.sort();
            assert_eq!(there, ["volume 1", "volume 2", "volume 3"], "{gone}");
        }
        assert_eq!(recycle_same_only(&[]), Err(Error::Changed));
        util::remove_tree(&dir).unwrap();
    }
}
