//! Whether a folder that was chosen some time ago can be used now. It may be on another computer, and as long as that does not answer,
//! Windows waits for it, often for half a minute. No window may stand still for that long.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;
use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;

use crate::task::try_spawn;

/// Another computer in the same house answers much faster, and nobody takes this for a program that hangs.
const PATIENCE: Duration = Duration::from_millis(400);

/// So many folders can be waited for at the same time. Nobody has that many of them.
const MOST: usize = 8;

/// Whether the folder is on another computer, or on a drive that is not there: Windows takes away the letter of a network drive that it
/// could not connect to. Asks nobody but Windows itself, so it never takes long.
pub fn is_elsewhere(path: &Path) -> bool {
    const NO_ROOT: u32 = 1;
    const REMOTE: u32 = 4;
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let root = HSTRING::from(format!(r"{}:\", letter as char));
            matches!(unsafe { GetDriveTypeW(&root) }, NO_ROOT | REMOTE)
        }
        _ => false,
    }
}

/// Whether there is such a folder. One that does not answer soon counts as none.
pub fn is_folder(path: &Path) -> bool {
    static ALL: Asked = Asked::new();
    // A disk in this computer always answers, even if it has to wake up first.
    if is_elsewhere(path) { ALL.ask(path, PATIENCE, |path| path.is_dir()) } else { path.is_dir() }
}

/// Nobody can take back what Windows was asked for, so it goes on in a thread of its own. Whoever asks for the same folder meanwhile
/// waits for the same answer. That way there is never more than one thread for a folder, however often somebody tries.
struct Asked(Mutex<Vec<Arc<Question>>>);

struct Question {
    folder: PathBuf,
    since: Instant,
    answer: Mutex<Option<bool>>,
    arrived: Condvar,
}

impl Asked {
    const fn new() -> Asked {
        Asked(Mutex::new(Vec::new()))
    }

    fn ask(&'static self, folder: &Path, patience: Duration, look: impl FnOnce(&Path) -> bool + Send + 'static) -> bool {
        let Some(question) = self.question(folder, look) else { return false };
        // Whoever comes later does not have to wait all over again.
        let left = patience.saturating_sub(question.since.elapsed());
        let (answer, _) = question.arrived.wait_timeout_while(lock(&question.answer), left, |answer| answer.is_none()).unwrap_or_else(|e| e.into_inner());
        answer.unwrap_or(false)
    }

    /// `None` if too many of them are still open.
    fn question(&'static self, folder: &Path, look: impl FnOnce(&Path) -> bool + Send + 'static) -> Option<Arc<Question>> {
        let mut open = lock(&self.0);
        if let Some(same) = open.iter().find(|question| question.folder == folder) {
            return Some(same.clone());
        }
        if open.len() >= MOST {
            return None;
        }
        let question = Arc::new(Question { folder: folder.into(), since: Instant::now(), answer: Mutex::new(None), arrived: Condvar::new() });
        let own = question.clone();
        let work = move || {
            let found = catch_unwind(AssertUnwindSafe(|| look(&own.folder))).unwrap_or(false);
            // Whoever asks from now on wants to know how it is then.
            lock(&self.0).retain(|question| !Arc::ptr_eq(question, &own));
            *lock(&own.answer) = Some(found);
            own.arrived.notify_all();
        };
        try_spawn(work).ok()?;
        open.push(question.clone());
        Some(question)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use windows::Win32::Storage::FileSystem::GetLogicalDrives;

    use crate::chan::channel;

    /// Longer than any test takes, but not forever if something is wrong.
    const LONG: Duration = Duration::from_secs(30);

    fn asked() -> &'static Asked {
        Box::leak(Box::new(Asked::new()))
    }

    #[test]
    fn folders_of_this_computer_are_just_looked_at() {
        let folder = std::env::temp_dir();
        let file = std::env::current_exe().unwrap();
        assert!(!is_elsewhere(&folder) && is_folder(&folder));
        assert!(!is_elsewhere(&file) && !is_folder(&file));
        assert!(!is_folder(&folder.join("there is no such folder")));
        let verbatim = folder.canonicalize().unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\") && !is_elsewhere(&verbatim) && is_folder(&verbatim));
        for path in ["", "a", r"a\b", r"\a", r"\\.\nul"] {
            assert!(!is_elsewhere(Path::new(path)), "{path}");
        }
    }

    /// That takes no time, because nobody asks the other computer.
    #[test]
    fn folders_of_other_computers_are_known_by_their_path() {
        let begun = Instant::now();
        for path in [r"\\nas\share", r"\\nas\share\사진\2026", "//nas/share", r"\\192.0.2.1\share\a", r"\\?\UNC\nas\share\a"] {
            assert!(is_elsewhere(Path::new(path)), "{path}");
        }
        assert!(begun.elapsed() < Duration::from_secs(2));
        // The letter of a drive that is not connected.
        let used = unsafe { GetLogicalDrives() };
        if let Some(free) = (3..26u8).find(|n| used & 1 << n == 0) {
            let path = format!(r"{}:\압축파일", (b'A' + free) as char);
            assert!(is_elsewhere(Path::new(&path)) && !is_folder(Path::new(&path)), "{path}");
        }
    }

    #[test]
    fn an_answer_in_time_counts() {
        let all = asked();
        let folder = Path::new(r"\\nas\share");
        assert!(all.ask(folder, LONG, |path| path == Path::new(r"\\nas\share")));
        assert!(!all.ask(folder, LONG, |_| false));
        assert!(!all.ask(folder, LONG, |_| panic!("on purpose")));
        // Nobody is waited for any more.
        assert!(lock(&all.0).is_empty());
    }

    #[test]
    fn whoever_does_not_answer_is_not_waited_for() {
        static THREADS: AtomicUsize = AtomicUsize::new(0);
        let all = asked();
        let folder = Path::new(r"\\nas\share");
        let (release, released) = channel::<()>();
        let begun = Instant::now();
        let slow = move |_: &Path| {
            THREADS.fetch_add(1, Ordering::Relaxed);
            let _ = released.recv_timeout(LONG);
            true
        };
        assert!(!all.ask(folder, Duration::from_millis(50), slow));
        // The next ones neither start another thread nor wait once more.
        for _ in 0..100 {
            assert!(!all.ask(folder, Duration::from_millis(50), |_| THREADS.fetch_add(1, Ordering::Relaxed) > 0));
        }
        assert!(begun.elapsed() < LONG / 2, "{:?}", begun.elapsed());
        assert_eq!((THREADS.load(Ordering::Relaxed), lock(&all.0).len()), (1, 1));
        // Others have nothing to do with it.
        assert!(all.ask(Path::new(r"\\other\share"), LONG, |_| true));

        // As soon as it answers, whoever still has patience hears of it, and the thread is gone.
        release.send(()).unwrap();
        assert!(all.ask(folder, LONG, |_| true));
        while !lock(&all.0).is_empty() {
            assert!(begun.elapsed() < LONG);
            std::thread::yield_now();
        }
        assert!(!all.ask(folder, LONG, |_| false), "that was the old answer");
    }

    #[test]
    fn threads_do_not_pile_up() {
        let all = asked();
        let releases: Vec<_> = (0..MOST)
            .map(|n| {
                let (release, released) = channel::<()>();
                assert!(!all.ask(&PathBuf::from(format!(r"\\nas\{n}")), Duration::ZERO, move |_| released.recv_timeout(LONG).is_ok()));
                release
            })
            .collect();
        assert!(!all.ask(Path::new(r"\\nas\one more"), LONG, |_| panic!("there is no room for it")));
        assert_eq!(lock(&all.0).len(), MOST);
        drop(releases);
        let begun = Instant::now();
        while !lock(&all.0).is_empty() {
            assert!(begun.elapsed() < LONG);
            std::thread::yield_now();
        }
        assert!(all.ask(Path::new(r"\\nas\one more"), LONG, |_| true));
    }

    /// Nobody has this address, so Windows waits for it as long as it does for a NAS that is switched off.
    #[test]
    #[ignore = "asks the network"]
    fn a_real_address_without_a_computer_does_not_hold_anybody_up() {
        let begun = Instant::now();
        assert!(!is_folder(Path::new(r"\\192.0.2.1\share")));
        assert!(begun.elapsed() < PATIENCE * 3, "{:?}", begun.elapsed());
    }
}
