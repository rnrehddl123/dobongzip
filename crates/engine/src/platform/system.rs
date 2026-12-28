//! The computer, the user, and other programs.

use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
use windows_core::PCWSTR;

use super::path::wide_str;

/// %LOCALAPPDATA%, also for programs that were started without the variable.
pub fn local_app_data() -> Option<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None).ok()?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.as_ptr() as *const _));
        text.ok().map(PathBuf::from)
    }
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
