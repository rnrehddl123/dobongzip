//! The recycle bin of the shell.

use std::path::PathBuf;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName, FILEOPERATION_FLAGS, FOFX_ADDUNDORECORD,
    FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
};
use windows_core::{HRESULT, PCWSTR};

use super::path::wide;

/// Sends files to the recycle bin. Where there is none, Windows itself asks before deleting for good. False if somebody has said no.
///
/// The shell needs a single-threaded apartment, so this has to be called on a thread that is there for nothing else.
pub fn recycle(paths: &[PathBuf], owner: Option<isize>) -> Result<bool, HRESULT> {
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
        // Everything that belongs to the shell is gone again when this comes back.
        let result = delete(paths, owner).map_err(|e| e.code());
        if initialized {
            CoUninitialize();
        }
        result
    }
}

unsafe fn delete(paths: &[PathBuf], owner: Option<isize>) -> windows_core::Result<bool> {
    let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
    let flags = FILEOPERATION_FLAGS(
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT | FOF_NOERRORUI).0
            | (FOFX_RECYCLEONDELETE | FOFX_ADDUNDORECORD).0,
    );
    operation.SetOperationFlags(flags)?;
    if let Some(owner) = owner {
        let _ = operation.SetOwnerWindow(HWND(owner as *mut _));
    }
    for path in paths {
        // The shell only knows complete paths.
        let full = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        let name = wide(full.as_os_str());
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None)?;
        operation.DeleteItem(&item, None)?;
    }
    let result = operation.PerformOperations();
    // This says more than the result, which is an error as well then.
    if operation.GetAnyOperationsAborted().is_ok_and(|aborted| aborted.as_bool()) {
        return Ok(false);
    }
    result.map(|_| true)
}
