//! Times, in the ticks that Windows counts: 100 nanoseconds each, since 1601.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;

// Declared here, because that takes no further part of the "windows" crate.
windows_core::link!("kernel32.dll" "system" fn FileTimeToDosDateTime(time: *const FILETIME, date: *mut u16, clock: *mut u16) -> windows_core::BOOL);

fn split(time: u64) -> FILETIME {
    FILETIME { dwLowDateTime: time as u32, dwHighDateTime: (time >> 32) as u32 }
}

/// What the clock on the wall shows at that time. `None` if Windows cannot tell.
pub fn to_local(time: u64) -> Option<u64> {
    let mut local = FILETIME::default();
    unsafe { FileTimeToLocalFileTime(&split(time), &mut local) }.ok()?;
    Some((local.dwHighDateTime as u64) << 32 | local.dwLowDateTime as u64)
}

/// The date and the time as DOS has kept them, without changing the time zone. `None` if it did not know that time yet, or not any more.
pub fn to_dos(time: u64) -> Option<u32> {
    let (mut date, mut clock) = (0, 0);
    let is_known = unsafe { FileTimeToDosDateTime(&split(time), &mut date, &mut clock) }.as_bool();
    is_known.then_some((date as u32) << 16 | clock as u32)
}
