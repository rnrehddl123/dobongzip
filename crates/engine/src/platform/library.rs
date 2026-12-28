//! Libraries that are only loaded at run time.

use std::ffi::{c_void, CStr};
use std::path::Path;
use std::ptr::NonNull;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_core::{PCSTR, PCWSTR};

use super::path::wide;

/// It stays for as long as the program runs, also when nobody has this any more.
pub struct Module(HMODULE);

impl Module {
    /// What the library itself needs is only looked for in the folder of Windows. The error is in the words of Windows.
    pub fn load(path: &Path) -> Result<Module, String> {
        let wide = wide(path.as_os_str());
        let module = unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) };
        module.map(Module).map_err(|e| e.message())
    }

    /// Where a function of the library is.
    pub fn find(&self, name: &CStr) -> Option<NonNull<c_void>> {
        let found = unsafe { GetProcAddress(self.0, PCSTR(name.as_ptr() as *const u8)) }?;
        NonNull::new(found as *mut c_void)
    }
}
