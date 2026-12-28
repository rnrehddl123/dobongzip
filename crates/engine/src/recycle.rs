//! Moving files to the recycle bin.

use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::lang::tr;
use crate::platform::{self, file};
use crate::trf;
use crate::{names, util};

/// Sends files to the recycle bin. Where there is none (network drives, files larger than the bin),
/// Windows itself asks before deleting for good; answering "no" counts as cancelled.
pub fn recycle(paths: &[PathBuf], owner: Option<isize>) -> Result<()> {
    let paths = paths.to_vec();
    // The shell needs a single-threaded apartment, which the calling thread may not be.
    let worker = std::thread::spawn(move || delete(&paths, owner));
    worker.join().unwrap_or_else(|_| Err(Error::Other(tr("휴지통 처리 중 오류가 발생했습니다.", "An error occurred in the Recycle Bin.").into())))
}

fn delete(paths: &[PathBuf], owner: Option<isize>) -> Result<()> {
    let is_done = platform::recycle::recycle(paths, owner).map_err(|code| match Error::from_hresult(code) {
        Error::Other(reason) => Error::Other(trf!("원본을 휴지통으로 보내지 못했습니다. {reason}", "Could not move the originals to the Recycle Bin. {reason}")),
        other => other,
    })?;
    if !is_done {
        return Err(Error::Cancelled);
    }
    match paths.iter().find(|p| names::exists(p)) {
        Some(left) => Err(Error::Other(trf!("원본을 휴지통으로 보내지 못했습니다.\n{}", "Could not move the originals to the Recycle Bin.\n{}", left.display()))),
        None => Ok(()),
    }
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
