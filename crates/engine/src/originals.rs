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
        found.folders.iter().rev().try_for_each(|folder| remove_empty(folder)).map_err(|(folder, e)| match e.kind() {
            io::ErrorKind::DirectoryNotEmpty => some_left(),
            _ => Error::io(tr("원본을 삭제하지", "delete the original"), &folder, &e),
        })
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
pub(crate) fn remove_empty(folder: &Path) -> std::result::Result<(), (PathBuf, io::Error)> {
    let remove = || fs::remove_dir(folder).or_else(|e| if util::clear_read_only(folder) { fs::remove_dir(folder) } else { Err(e) });
    for attempt in 0..6 {
        match remove() {
            // The last file in it may not be quite gone yet, because a virus scanner is holding on to it.
            Err(e) if attempt < 5 && fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none()) && e.kind() != io::ErrorKind::NotFound => {
                std::thread::sleep(std::time::Duration::from_millis(20 << attempt));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err((folder.to_path_buf(), e)),
            _ => break,
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
