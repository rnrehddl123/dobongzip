//! The recycle bin of the shell.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use windows::Win32::Foundation::{E_ABORT, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName,
    FILEOPERATION_FLAGS, FOFX_ADDUNDORECORD, FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI,
    FOF_SILENT, FOF_WANTNUKEWARNING, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows_core::{implement, Ref, HRESULT, PCWSTR};

use super::path::wide;

/// Sends files to the recycle bin. Where there is none, Windows itself asks before deleting for good. False if somebody has said no.
///
/// The shell needs a single-threaded apartment, so this has to be called on a thread that is there for nothing else.
pub fn recycle(paths: &[PathBuf], owner: Option<isize>) -> Result<bool, HRESULT> {
    let flags = FILEOPERATION_FLAGS(
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT | FOF_NOERRORUI).0
            | (FOFX_RECYCLEONDELETE | FOFX_ADDUNDORECORD).0,
    );
    in_apartment(|| unsafe { delete(paths, flags, owner, None) })
}

/// The same for whoever cannot answer: nothing is ever asked. As soon as Windows says that a file would not get to the bin, this ends, and the
/// others stay. True only if all of them are in the bin.
///
/// Windows does not say that of a file that is larger than the whole bin. It deletes it for good, and only the false tells about it.
pub fn recycle_only(paths: &[PathBuf]) -> Result<bool, HRESULT> {
    let flags = FILEOPERATION_FLAGS(
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 | (FOFX_RECYCLEONDELETE | FOFX_EARLYFAILURE).0,
    );
    let recycled = Arc::new(AtomicUsize::new(0));
    let guard = IFileOperationProgressSink::from(Guard { recycled: recycled.clone() });
    let is_done = in_apartment(|| match unsafe { delete(paths, flags, None, Some(&guard)) } {
        // That is what the guard has said.
        Err(e) if e.code() == E_ABORT => Ok(false),
        result => result,
    })?;
    Ok(is_done && recycled.load(Ordering::Relaxed) == paths.len())
}

fn in_apartment(work: impl FnOnce() -> windows_core::Result<bool>) -> Result<bool, HRESULT> {
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        if initialized.is_err() {
            return Err(initialized);
        }
        // Everything that belongs to the shell is gone again when this comes back.
        let result = work().map_err(|e| e.code());
        // Also if the thread had been in there before (S_FALSE), because that counts as well.
        CoUninitialize();
        result
    }
}

unsafe fn delete(paths: &[PathBuf], flags: FILEOPERATION_FLAGS, owner: Option<isize>, guard: Option<&IFileOperationProgressSink>) -> windows_core::Result<bool> {
    let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
    operation.SetOperationFlags(flags)?;
    if let Some(owner) = owner {
        let _ = operation.SetOwnerWindow(HWND(owner as *mut _));
    }
    for path in paths {
        // The shell only knows complete paths.
        let full = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        let name = wide(full.as_os_str());
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None)?;
        operation.DeleteItem(&item, guard)?;
    }
    let result = operation.PerformOperations();
    // This says more than the result, which is an error as well then.
    if operation.GetAnyOperationsAborted().is_ok_and(|aborted| aborted.as_bool()) {
        return Ok(false);
    }
    result.map(|_| true)
}

/// Lets nothing happen to a file but that it goes to the bin, and counts those that are there.
#[implement(IFileOperationProgressSink, Agile = false)]
struct Guard {
    recycled: Arc<AtomicUsize>,
}

impl IFileOperationProgressSink_Impl for Guard_Impl {
    fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> windows_core::Result<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0 { Ok(()) } else { Err(E_ABORT.into()) }
    }

    fn PostDeleteItem(&self, _: u32, _: Ref<IShellItem>, result: HRESULT, in_bin: Ref<IShellItem>) -> windows_core::Result<()> {
        // Without what it is in the bin now, it is gone for good.
        if result.is_ok() && in_bin.is_some() {
            self.recycled.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    // ---- nothing of this is asked for ----

    fn StartOperations(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn FinishOperations(&self, _: HRESULT) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<IShellItem>) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreMoveItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostMoveItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<IShellItem>) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreCopyItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostCopyItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<IShellItem>) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR, _: &PCWSTR, _: u32, _: HRESULT, _: Ref<IShellItem>) -> windows_core::Result<()> {
        Ok(())
    }

    fn UpdateProgress(&self, _: u32, _: u32) -> windows_core::Result<()> {
        Ok(())
    }

    fn ResetTimer(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn PauseTimer(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn ResumeTimer(&self) -> windows_core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::COINIT_MULTITHREADED;

    /// The shell is not asked for anything where it does not work.
    #[test]
    fn nothing_happens_in_the_wrong_apartment() {
        let worker = std::thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let refused = in_apartment(|| panic!("this is no place for the shell"));
            CoUninitialize();
            // Once it is out of there, this works, and as often as somebody wants.
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let twice = [in_apartment(|| Ok(true)), in_apartment(|| Err(E_ABORT.into()))];
            CoUninitialize();
            // Nobody has left too early or stayed too long: another kind is possible again.
            let other = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoUninitialize();
            (refused, twice, other.is_ok())
        });
        assert_eq!(worker.join().unwrap(), (Err(RPC_E_CHANGED_MODE), [Ok(true), Err(E_ABORT)], true));
    }

    /// With the numbers that Windows really says: for a file that gets to the bin, and for one on a network drive or where the bin is turned off.
    #[test]
    fn the_guard_only_lets_go_what_gets_to_the_bin() {
        let recycled = Arc::new(AtomicUsize::new(0));
        let guard = IFileOperationProgressSink::from(Guard { recycled: recycled.clone() });
        unsafe {
            assert!(guard.PreDeleteItem(0x282, None).is_ok());
            for flags in [0x202, 0x2, 0] {
                assert_eq!(guard.PreDeleteItem(flags, None).unwrap_err().code(), E_ABORT, "{flags:x}");
            }
            // It went well, but there is nothing in the bin.
            guard.PostDeleteItem(0x282, None, HRESULT(0), None).unwrap();
        }
        assert_eq!(recycled.load(Ordering::Relaxed), 0);
    }
}
