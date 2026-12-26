//! Moving files to the recycle bin.

use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName, FILEOPERATION_FLAGS, FOFX_ADDUNDORECORD,
    FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
};
use windows_core::PCWSTR;

use crate::error::{Error, Result};
use crate::lang::tr;
use crate::trf;
use crate::{names, util};

/// Sends files to the recycle bin. Where there is none (network drives, files larger than the bin),
/// Windows itself asks before deleting for good; answering "no" counts as cancelled.
pub fn recycle(paths: &[PathBuf], owner: Option<isize>) -> Result<()> {
    let paths = paths.to_vec();
    // The shell needs a single-threaded apartment, which the calling thread may not be.
    let worker = std::thread::spawn(move || unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
        let result = delete(&paths, owner);
        if initialized {
            CoUninitialize();
        }
        result
    });
    worker.join().unwrap_or_else(|_| Err(Error::Other(tr("휴지통 처리 중 오류가 발생했습니다.", "An error occurred in the Recycle Bin.").into())))
}

unsafe fn delete(paths: &[PathBuf], owner: Option<isize>) -> Result<()> {
    let failed = |e: windows_core::Error| match Error::from_hresult(e.code()) {
        Error::Other(reason) => Error::Other(trf!("원본을 휴지통으로 보내지 못했습니다. {reason}", "Could not move the originals to the Recycle Bin. {reason}")),
        other => other,
    };
    let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL).map_err(failed)?;
    let flags = FILEOPERATION_FLAGS(
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT | FOF_NOERRORUI).0
            | (FOFX_RECYCLEONDELETE | FOFX_ADDUNDORECORD).0,
    );
    operation.SetOperationFlags(flags).map_err(failed)?;
    if let Some(owner) = owner {
        let _ = operation.SetOwnerWindow(HWND(owner as *mut _));
    }
    for path in paths {
        // The shell only knows complete paths.
        let full = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        let name = util::wide(full.as_os_str());
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None).map_err(failed)?;
        operation.DeleteItem(&item, None).map_err(failed)?;
    }
    let result = operation.PerformOperations();
    if operation.GetAnyOperationsAborted().is_ok_and(|aborted| aborted.as_bool()) {
        return Err(Error::Cancelled);
    }
    result.map_err(failed)?;
    match paths.iter().find(|p| names::exists(p)) {
        Some(left) => Err(Error::Other(trf!("원본을 휴지통으로 보내지 못했습니다.\n{}", "Could not move the originals to the Recycle Bin.\n{}", left.display()))),
        None => Ok(()),
    }
}

/// Deletes for good, without the recycle bin. What is gone already is no problem.
pub fn delete_permanently(paths: &[PathBuf]) -> Result<()> {
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    let remove = |path: &Path| {
        // A link to a folder has to be deleted like a folder, even if it leads nowhere any more.
        let is_folder = path.symlink_metadata()?.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0;
        if is_folder { util::remove_tree(path) } else { util::remove_file(path) }
    };
    paths.iter().try_for_each(|path| match remove(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound || names::exists(path) => Err(Error::io(tr("원본을 삭제하지", "delete the original"), path, &e)),
        _ => Ok(()),
    })
}
