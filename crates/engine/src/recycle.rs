//! Moving files to the recycle bin.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::error::{os_message, Error, Result};
use crate::extract::when_free;
use crate::identity::{remove_same, Identity};
use crate::lang::tr;
use crate::platform::{self, file};
use crate::trf;
use crate::{names, util};

/// Sends files to the recycle bin. Where there is none (network drives, files larger than the bin),
/// Windows itself asks before deleting for good; answering "no" counts as cancelled.
pub fn recycle(paths: &[PathBuf], owner: Option<isize>) -> Result<()> {
    let paths = paths.to_vec();
    apart(move || delete(&paths, owner))
}

/// The shell needs a single-threaded apartment, which the calling thread may not be.
fn apart<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let worker = std::thread::spawn(work);
    worker.join().unwrap_or_else(|_| Err(Error::Other(tr("휴지통 처리 중 오류가 발생했습니다.", "An error occurred in the Recycle Bin.").into())))
}

fn cannot(error: Error) -> Error {
    match error {
        Error::Other(reason) => Error::Other(trf!("원본을 휴지통으로 보내지 못했습니다. {reason}", "Could not move the originals to the Recycle Bin. {reason}")),
        other => other,
    }
}

fn delete(paths: &[PathBuf], owner: Option<isize>) -> Result<()> {
    let is_done = platform::recycle::recycle(paths, owner).map_err(Error::from_hresult).map_err(cannot)?;
    if !is_done {
        return Err(Error::Cancelled);
    }
    match paths.iter().find(|p| names::exists(p)) {
        Some(left) => Err(Error::Other(trf!("원본을 휴지통으로 보내지 못했습니다.\n{}", "Could not move the originals to the Recycle Bin.\n{}", left.display()))),
        None => Ok(()),
    }
}

/// For programs without anybody who could answer: Windows never asks anything, and nothing is ever deleted for good. Either all of the files go to
/// the recycle bin, or there is an error and all of them are where they were.
///
/// A file that is larger than the whole bin is deleted by Windows without a word. That is why each of them has a second name until it is certain
/// where the first one went. On disks where a file can only have one name, nothing goes at all. If this program is ended by force meanwhile, that
/// name can be the only one that is left, so it does not look like one of the files that were not finished (`~dz-….tmp`).
pub fn recycle_only(files: &[(PathBuf, Identity)]) -> Result<()> {
    recycle_with(files, |paths| apart(move || platform::recycle::recycle_only(&paths).map_err(Error::from_hresult).map_err(cannot)))
}

/// `send` says whether all of them have got there.
fn recycle_with(files: &[(PathBuf, Identity)], send: impl FnOnce(Vec<PathBuf>) -> Result<bool>) -> Result<()> {
    // Only those that were really made here, in the same order.
    let mut spares = Vec::with_capacity(files.len());
    let linked: io::Result<()> = files.iter().try_for_each(|(path, _)| {
        let spare = path.with_file_name(format!("~dz-recycle-{}.old", util::unique_id()));
        fs::hard_link(path, &spare)?;
        spares.push(spare);
        Ok(())
    });
    let sent = match linked {
        Ok(()) => send(files.iter().map(|(path, _)| path.clone()).collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::Changed),
        Err(e) => Err(Error::Other(trf!("휴지통에 들어가는지 확인할 수 없는 드라이브라서 그대로 두었습니다. {}", "On this drive, nobody can make sure that it gets to the Recycle Bin, so it was left where it is. {}", os_message(&e)))),
    };
    let is_sent = matches!(sent, Ok(true));
    let settle = |((path, identity), spare): (&(PathBuf, Identity), &PathBuf)| {
        // Nobody needs the other name if the file is in the bin now, or if it has never gone away.
        let result = if is_sent || Identity::of(path).is_ok_and(|now| now == *identity) {
            let changed = || io::Error::other(tr("그동안 바뀌었음", "it has changed in the meantime"));
            when_free(|| remove_same(spare, identity)).and_then(|is_gone| if is_gone { Ok(()) } else { Err(changed()) })
        } else {
            when_free(|| util::rename_new(spare, path))
        };
        result.err().filter(|_| names::exists(spare)).map(|e| format!("{} ({}): {}", spare.display(), path.file_name().unwrap_or_default().display(), os_message(&e)))
    };
    // All of them, whatever happens to one.
    let left: Vec<String> = files.iter().zip(&spares).filter_map(settle).collect();
    if !left.is_empty() {
        let left = left.join("\n");
        return Err(Error::Other(trf!("원본의 다른 이름이 남았습니다. 괄호 안이 원래 이름입니다.\n{left}", "Other names of the originals were left behind. The original names are in parentheses.\n{left}")));
    }
    if sent? { Ok(()) } else { Err(Error::Other(tr("Windows가 휴지통으로 보낼 수 없다고 해서 그대로 두었습니다.", "Windows cannot move it to the Recycle Bin, so it was left where it is.").into())) }
}

/// Deletes for good, without the recycle bin. What is gone already is no problem.
pub fn delete_permanently(paths: &[PathBuf]) -> Result<()> {
    let remove = |path: &Path| {
        // A link to a folder has to be deleted like a folder, even if it leads nowhere any more.
        let is_folder = file::Stamp::of(&path.symlink_metadata()?).attributes & file::FILE_ATTRIBUTE_DIRECTORY != 0;
        if is_folder { util::remove_tree(path) } else { util::remove_file(path) }
    };
    paths.iter().try_for_each(|path| match remove(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound || names::exists(path) => Err(Error::io(tr("원본을 삭제하지", "delete the original"), path, &e)),
        _ => Ok(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_all(dir: &Path) -> Vec<(PathBuf, Identity)> {
        fs::create_dir_all(dir).unwrap();
        let write = |number: u32| {
            let path = dir.join(format!("a.zip.{number:03}"));
            fs::write(&path, format!("volume {number}")).unwrap();
            let identity = Identity::of(&path).unwrap();
            (path, identity)
        };
        (1..=3).map(write).collect()
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// That is what Windows does to a file that is larger than the bin: it says that it will go there, and then it is gone.
    #[test]
    fn whatever_windows_does_nothing_is_lost() {
        let dir = std::env::temp_dir().join(format!("dz-strict-bin-{}", util::unique_id()));
        let files = write_all(&dir);
        let all = ["a.zip.001", "a.zip.002", "a.zip.003"];
        // All of them are gone, only some of them, or none. It may have been an error as well.
        for (gone, answer) in [(3, Ok(false)), (1, Ok(false)), (0, Ok(false)), (2, Err(Error::Cancelled)), (0, Err(Error::Cancelled))] {
            let result = recycle_with(&files, |paths| {
                assert_eq!(names_in(&dir).len(), 6);
                paths[..gone].iter().for_each(|path| fs::remove_file(path).unwrap());
                answer
            });
            assert!(result.is_err(), "{gone}");
            assert_eq!(names_in(&dir), all, "{gone}");
            for (number, (path, identity)) in files.iter().enumerate() {
                assert_eq!(fs::read_to_string(path).unwrap(), format!("volume {}", number + 1));
                assert_eq!(Identity::of(path).unwrap(), *identity);
            }
        }
        // Somebody else has taken the places of two that are gone. All of them are still there, and it is said where.
        let taken = recycle_with(&files, |paths| {
            for path in [&paths[0], &paths[2]] {
                fs::remove_file(path).unwrap();
                fs::write(path, "theirs").unwrap();
            }
            Ok(false)
        });
        let Err(Error::Other(message)) = taken else { panic!() };
        let names = names_in(&dir);
        assert_eq!((names.len(), &names[..3]), (5, &all.map(String::from)[..]));
        let mut spared: Vec<String> = names[3..].iter().map(|name| fs::read_to_string(dir.join(name)).unwrap()).collect();
        spared.sort();
        assert_eq!((spared, fs::read_to_string(&files[0].0).unwrap()), (vec!["volume 1".to_string(), "volume 3".into()], "theirs".into()));
        for name in &names[3..] {
            // Nobody takes this for something that can go.
            assert!(name.starts_with("~dz-recycle-") && name.ends_with(".old") && message.contains(name), "{names:?} {message}");
        }
        assert!(message.contains("(a.zip.001)") && message.contains("(a.zip.003)") && !message.contains("(a.zip.002)"), "{message}");
        names[3..].iter().for_each(|name| fs::remove_file(dir.join(name)).unwrap());

        // One of them has just gone away, so not all of them can have another name. Nobody asks Windows then.
        let files = write_all(&dir);
        fs::remove_file(&files[1].0).unwrap();
        assert_eq!(recycle_with(&files, |_| panic!("nothing should go")), Err(Error::Changed));
        assert_eq!(names_in(&dir), ["a.zip.001", "a.zip.003"]);
        // Everything went well, so the other names go as well.
        let files = write_all(&dir);
        recycle_with(&files, |paths| {
            paths.iter().for_each(|path| fs::remove_file(path).unwrap());
            Ok(true)
        })
        .unwrap();
        assert!(names_in(&dir).is_empty());
        fs::remove_dir(dir).unwrap();
    }

    /// With the real bin. Over the network there is none, and Windows would delete everything for good without asking.
    #[test]
    fn only_what_gets_to_the_bin_goes() {
        let dir = std::env::temp_dir().join(format!("dz-only-bin-{}", util::unique_id()));
        let files = write_all(&dir);
        match recycle_only(&files) {
            Ok(()) => assert!(names_in(&dir).is_empty()),
            // The servers that run the tests after every push may have no bin. Even then, nothing may be lost. Everywhere else, it has to work.
            Err(e) => {
                assert_eq!(names_in(&dir), ["a.zip.001", "a.zip.002", "a.zip.003"]);
                assert!(std::env::var_os("CI").is_some(), "{e:?}");
                eprintln!("there is no Recycle Bin here, so it was only tested that everything stays: {e:?}");
                files.iter().for_each(|(path, _)| fs::remove_file(path).unwrap());
            }
        }
        // What is not there any more cannot be moved.
        assert_eq!(recycle_only(&files), Err(Error::Changed));

        let files = write_all(&dir);
        let local = dir.to_str().unwrap();
        let shared = PathBuf::from(format!("\\\\localhost\\{}${}", &local[..1], &local[2..]));
        if shared.is_dir() {
            let far: Vec<_> = files.iter().map(|(path, _)| shared.join(path.file_name().unwrap())).map(|path| (path.clone(), Identity::of(&path).unwrap())).collect();
            let refused = recycle_only(&far);
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(names_in(&dir), ["a.zip.001", "a.zip.002", "a.zip.003"]);
            // Without the other names, nobody can promise that they stay, but it is never said that they are in the bin.
            assert_ne!(platform::recycle::recycle_only(&far.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>()), Ok(true));
        } else {
            eprintln!("nobody may use {}, so this was not tested", shared.display());
        }
        util::remove_tree(&dir).unwrap();
    }
}
