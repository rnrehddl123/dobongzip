//! Progress on the taskbar button.

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{FlashWindowEx, FLASHWINFO, FLASHW_TIMERNOFG, FLASHW_TRAY};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bar {
    None,
    Busy,
    /// In thousandths.
    Running(u32),
    Paused(u32),
    Failed,
}

#[derive(Default)]
pub struct Taskbar {
    list: Option<ITaskbarList3>,
    last: Option<Bar>,
}

impl Taskbar {
    /// Must be called outside of a frame.
    pub fn show(&mut self, hwnd: HWND, bar: Bar) {
        if self.last.replace(bar) == Some(bar) {
            return;
        }
        unsafe {
            if self.list.is_none() {
                self.list = CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok();
                if let Some(list) = &self.list {
                    let _ = list.HrInit();
                }
            }
            let Some(list) = &self.list else { return };
            let (state, value) = match bar {
                Bar::None => (TBPF_NOPROGRESS, None),
                Bar::Busy => (TBPF_INDETERMINATE, None),
                Bar::Running(v) => (TBPF_NORMAL, Some(v)),
                Bar::Paused(v) => (TBPF_PAUSED, Some(v)),
                Bar::Failed => (TBPF_ERROR, Some(1000)),
            };
            let _ = list.SetProgressState(hwnd, state);
            if let Some(value) = value {
                let _ = list.SetProgressValue(hwnd, value as u64, 1000);
            }
        }
    }
}

/// Blinks the taskbar button until the window is looked at.
pub fn call_attention(hwnd: HWND) {
    let info = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 3,
        dwTimeout: 0,
    };
    let _ = unsafe { FlashWindowEx(&info) };
}
