//! Temporary folders for files that other programs look at, and what has to be over before this program ends.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use dz_engine::streams::lock;
use dz_engine::util;

fn base() -> PathBuf {
    std::env::temp_dir().join("DobongZip")
}

/// Exists as long as the value does. A lock file next to it tells other instances to leave it alone.
pub struct Session {
    pub root: PathBuf,
    lock: Option<File>,
    keep: bool,
}

impl Session {
    pub fn new() -> io::Result<Session> {
        let root = base().join(util::unique_id());
        fs::create_dir_all(&root)?;
        let lock = OpenOptions::new().write(true).create(true).truncate(true).share_mode(0).open(lock_path(&root))?;
        Ok(Session { root, lock: Some(lock), keep: false })
    }

    /// Leaves the files where they are. They are removed by a later clean-up.
    pub fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.lock = None;
        if !self.keep {
            remove(&self.root);
        }
    }
}

/// For windows: removes the folder in the background, because that may take a moment.
pub struct WindowSession(Option<Session>);

impl WindowSession {
    pub fn new(session: Session) -> WindowSession {
        WindowSession(Some(session))
    }
}

impl Drop for WindowSession {
    fn drop(&mut self) {
        let (session, alive) = (self.0.take(), StayAlive::new());
        std::thread::spawn(move || {
            drop(session);
            drop(alive);
        });
    }
}

fn lock_path(root: &Path) -> PathBuf {
    root.with_extension("lock")
}

fn remove(root: &Path) {
    // Virus scanners and the program that showed the files may need a moment to let go of them.
    for wait in [0, 100, 400, 1500] {
        std::thread::sleep(Duration::from_millis(wait));
        match util::remove_tree(root) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {}
            _ => break,
        }
    }
    let _ = fs::remove_file(lock_path(root));
    let _ = fs::remove_dir(base());
}

/// A folder cannot be renamed while another program has a file in it open. Then nothing in it is deleted either.
fn remove_unused(root: &Path) {
    let doomed = root.with_extension("gone");
    if fs::rename(root, &doomed).is_ok() {
        remove(&doomed);
    }
}

/// The owner holds its lock file open without sharing it.
fn is_free(lock: &Path) -> bool {
    match OpenOptions::new().write(true).share_mode(0).open(lock) {
        Ok(_) => true,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Removes folders left behind by crashes or kept for programs that were still reading them.
pub fn clean_up_old() {
    std::thread::spawn(|| {
        clean_up_in(&base());
        let _ = fs::remove_dir(base());
    });
}

fn clean_up_in(base: &Path) {
    const PATIENCE: Duration = Duration::from_secs(3 * 60 * 60);
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let path = entry.path();
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|m| m.elapsed().is_ok_and(|age| age > PATIENCE));
        if !old {
            continue;
        }
        if path.is_dir() {
            if is_free(&lock_path(&path)) {
                remove_unused(&path);
            }
        } else if path.extension().is_some_and(|e| e == "lock") {
            // Its folder may have gone without it.
            let has_folder = path.with_extension("").exists() || path.with_extension("gone").exists();
            if !has_folder && is_free(&path) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

// ---- staying alive without windows ----

static ACTIVE: Mutex<usize> = Mutex::new(0);
static ENDED: Condvar = Condvar::new();

/// While one exists, the process stays alive after its last window was closed.
pub struct StayAlive(());

impl StayAlive {
    pub fn new() -> StayAlive {
        *ACTIVE.lock().unwrap() += 1;
        StayAlive(())
    }
}

impl Drop for StayAlive {
    fn drop(&mut self) {
        *ACTIVE.lock().unwrap() -= 1;
        ENDED.notify_all();
    }
}

pub fn wait_for_others() {
    let active = ACTIVE.lock().unwrap();
    drop(ENDED.wait_while(active, |n| *n > 0));
}

// ---- when Windows ends ----

/// Has some work stop and clean up. It may take a while until it has done so.
type Stop = Box<dyn Fn() + Send>;

/// All of the work that would leave something half done behind if this program was gone from one moment to the next.
#[derive(Default)]
struct Works {
    all: Mutex<Vec<(u64, Stop)>>,
    next: AtomicU64,
    is_ending: AtomicBool,
}

static WORKS: Works = Works { all: Mutex::new(Vec::new()), next: AtomicU64::new(0), is_ending: AtomicBool::new(false) };

/// Goes along with such work until that is over.
pub struct Unfinished<'a>(&'a Works, u64);

impl Unfinished<'static> {
    pub fn new(stop: impl Fn() + Send + 'static) -> Unfinished<'static> {
        WORKS.add(stop)
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        lock(&self.0.all).retain(|(number, _)| *number != self.1);
    }
}

impl Works {
    fn add(&self, stop: impl Fn() + Send + 'static) -> Unfinished<'_> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let mut all = lock(&self.all);
        if self.is_ending.load(Ordering::Relaxed) {
            // It has come too late.
            stop();
        }
        all.push((number, Box::new(stop)));
        Unfinished(self, number)
    }

    fn stop(&self) {
        let all = lock(&self.all);
        self.is_ending.store(true, Ordering::Relaxed);
        all.iter().for_each(|(_, stop)| stop());
    }
}

/// Windows is about to end, or somebody logs off. Everything stops, and [`is_busy`] says when it has done so.
pub fn end() {
    WORKS.stop();
}

/// Nobody can read a message any more.
pub fn is_ending() -> bool {
    WORKS.is_ending.load(Ordering::Relaxed)
}

pub fn is_busy() -> bool {
    !lock(&WORKS.all).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_do_not_outlive_their_folders() {
        let base = std::env::temp_dir().join(format!("dz-locks-{}", util::unique_id()));
        fs::create_dir_all(&base).unwrap();
        let lock = |name: &str, hours: u64| {
            let path = base.join(name);
            let file = OpenOptions::new().write(true).create(true).truncate(true).share_mode(0).open(&path).unwrap();
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(hours * 60 * 60)).unwrap();
            file
        };
        // One that is left over, one of a program that is still running, a new one, and those of folders that are there.
        drop(lock("a.lock", 5));
        let running = lock("b.lock", 5);
        drop(lock("c.lock", 1));
        drop(lock("d.lock", 5));
        drop(lock("e.lock", 5));
        drop(lock("other.txt", 5));
        fs::create_dir(base.join("d")).unwrap();
        fs::create_dir(base.join("e.gone")).unwrap();
        let names = || {
            let mut names: Vec<_> = fs::read_dir(&base).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        clean_up_in(&base);
        assert_eq!(names(), ["b.lock", "c.lock", "d", "d.lock", "e.gone", "e.lock", "other.txt"]);
        drop(running);
        clean_up_in(&base);
        assert_eq!(names(), ["c.lock", "d", "d.lock", "e.gone", "e.lock", "other.txt"]);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn everything_stops_when_windows_ends() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        let (works, stopped) = (Works::default(), Arc::<[AtomicUsize; 3]>::default());
        let add = |number: usize| {
            let stopped = stopped.clone();
            works.add(move || {
                stopped[number].fetch_add(1, Ordering::Relaxed);
            })
        };
        let count = || [0, 1, 2].map(|number| stopped[number].load(Ordering::Relaxed));
        let (first, second) = (add(0), add(1));
        assert_eq!((count(), lock(&works.all).len()), ([0, 0, 0], 2));
        // This one is over before that.
        drop(first);
        works.stop();
        assert_eq!(count(), [0, 1, 0]);
        // Whoever only begins now stops at once.
        let third = add(2);
        assert_eq!((count(), lock(&works.all).len()), ([0, 1, 1], 2));
        drop((second, third));
        assert!(lock(&works.all).is_empty());
    }

    #[test]
    fn sessions_clean_up_after_themselves() {
        let session = Session::new().unwrap();
        let root = session.root.clone();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/c.txt"), "x").unwrap();
        let mut read_only = fs::metadata(root.join("a/b/c.txt")).unwrap().permissions();
        read_only.set_readonly(true);
        fs::set_permissions(root.join("a/b/c.txt"), read_only).unwrap();
        assert!(OpenOptions::new().write(true).open(lock_path(&root)).is_err(), "the lock is not exclusive");
        drop(session);
        assert!(!root.exists() && !lock_path(&root).exists());

        let kept = Session::new().unwrap();
        let root = kept.root.clone();
        kept.keep();
        fs::write(root.join("document.txt"), "x").unwrap();
        fs::write(root.join("picture.jpg"), "x").unwrap();
        let reading = File::open(root.join("document.txt")).unwrap();
        remove_unused(&root);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2, "something was taken away from a program");
        drop(reading);
        remove_unused(&root);
        assert!(!root.exists() && !root.with_extension("gone").exists() && !lock_path(&root).exists());
    }
}
