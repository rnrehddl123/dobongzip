//! Writes down what happened when something goes wrong, so that it can be passed on.

use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use dz_engine::lang::tr;
use dz_engine::trf;
use dz_engine::util::app_data_dir;
use windows::core::HSTRING;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND};

use crate::portable;

pub fn log_path() -> PathBuf {
    portable::current().map_or_else(app_data_dir, |own| own.root().join("crash")).join("crash.log")
}

/// The message about the end is on the screen. It keeps the windows running, which stopped in the middle of something.
static ENDING: AtomicBool = AtomicBool::new(false);

pub fn is_ending() -> bool {
    ENDING.load(Ordering::Relaxed)
}

/// Date, version, thread, message and place in the code. Nothing about the user's files is added, but the message may
/// quote a name.
fn describe(info: &PanicHookInfo) -> String {
    let now = unsafe { GetLocalTime() };
    let thread = std::thread::current().name().unwrap_or("worker").to_string();
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}  {}  {thread}  {}\r\n",
        now.wYear,
        now.wMonth,
        now.wDay,
        now.wHour,
        now.wMinute,
        now.wSecond,
        env!("CARGO_PKG_VERSION"),
        info.to_string().replace('\n', " ")
    )
}

pub fn write_down(line: &str) -> std::io::Result<()> {
    let path = log_path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    // Old entries are of no use to anyone.
    if path.metadata().is_ok_and(|m| m.len() > 256 << 10) {
        std::fs::remove_file(&path)?;
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())
}

/// Whether somebody sits in front of it. The uninstaller runs like this, also for other programs, and a message that
/// nobody sees would keep them waiting forever.
fn is_silent(arguments: &[String]) -> bool {
    let Some(first) = arguments.first().map(|a| a.to_lowercase()) else { return false };
    first == "--sweep" || first == "--uninstall" && arguments.iter().any(|a| a == "--quiet")
}

fn runs_silently() -> bool {
    is_silent(&std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>())
}

/// Ends the program before it has begun with anything, and says why.
pub fn give_up(reason: &str) -> ! {
    if cfg!(debug_assertions) {
        eprintln!("{reason}");
    } else if !runs_silently() {
        unsafe { MessageBoxW(None, &HSTRING::from(reason), &HSTRING::from(tr("도봉집", "DobongZip")), MB_OK | MB_ICONERROR | MB_SETFOREGROUND) };
    }
    std::process::exit(1)
}

/// Must be called before anything else.
pub fn watch() {
    let is_silent = runs_silently();
    // While developing, a console is there to read the message.
    let is_trial = cfg!(debug_assertions);
    std::panic::set_hook(Box::new(move |info| {
        if is_trial {
            eprintln!("{info}");
        } else {
            let _ = write_down(&describe(info));
        }
        // Background work catches its own panics and says so in the window that waits for it. Without the main
        // thread there is no window.
        if std::thread::current().name() == Some("main") {
            // The message keeps this thread running, so that something may go wrong once more.
            if ENDING.swap(true, Ordering::Relaxed) {
                std::process::exit(101);
            }
            if !is_trial && !is_silent {
                let text = HSTRING::from(trf!("문제가 생겨서 도봉집을 닫습니다.\n\n무슨 일이었는지는 여기에 적어 두었습니다.\n{}", "DobongZip has to close because of a problem.\n\nWhat happened was written down here.\n{}", log_path().display()));
                unsafe { MessageBoxW(None, &text, &HSTRING::from(tr("도봉집", "DobongZip")), MB_OK | MB_ICONERROR | MB_SETFOREGROUND) };
            }
            std::process::exit(101);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_for_people() {
        let silent = |line: &[&str]| is_silent(&line.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert!(silent(&["--sweep", "12", r"C:\x"]) && silent(&["--uninstall", "--quiet"]) && silent(&["--Uninstall", "--quiet"]));
        assert!(!silent(&[]) && !silent(&["--uninstall"]) && !silent(&["--install"]));
        // Files can have any name.
        assert!(!silent(&["open", "--quiet"]) && !silent(&["a", "--sweep"]));
    }
}
