//! Ctrl+C. The standard library can only be ended by it, and then half of an archive would stay where it is.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dz_engine::Control;
use windows::core::BOOL;
use windows::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};

static CONTROL: OnceLock<Arc<Control>> = OnceLock::new();

/// What everything here listens to. From the first call on, Ctrl+C only cancels, so that whatever was begun is cleaned up. Before that,
/// nothing has been begun, and it ends the program as usual, for example while it waits for a password.
pub fn control() -> Arc<Control> {
    let control = CONTROL.get_or_init(Arc::default);
    let _ = unsafe { SetConsoleCtrlHandler(Some(on_event), true) };
    control.clone()
}

/// Windows calls this on a thread of its own.
unsafe extern "system" fn on_event(event: u32) -> BOOL {
    static WAS_ASKED: AtomicBool = AtomicBool::new(false);
    let Some(control) = CONTROL.get() else { return false.into() };
    // Whoever asks twice does not want to wait for anything.
    if WAS_ASKED.swap(true, Ordering::SeqCst) {
        return false.into();
    }
    control.cancel();
    if event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT {
        // The window goes away, and as soon as this returns, so does the program. Windows gives it a few seconds.
        std::thread::sleep(Duration::from_secs(10));
    }
    true.into()
}
