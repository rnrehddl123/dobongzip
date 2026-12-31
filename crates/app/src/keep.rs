//! Pictures that somebody likes: copies of them in a folder of their own, or on the desktop.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::trf;
use dz_engine::{names, util, Error};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper};

use crate::decode::{turned, ImagingThread};
use crate::gfx;
use crate::loader::Detail;
use crate::portable;
use crate::shell::ShellThread;
use crate::stills;

/// Puts a picture into the folder, next to whatever is there. `date` is that of the file it comes from, if there is one.
/// What has been seen is what is kept, whatever has become of that file by now. False if the folder has this picture
/// already, whatever it is called there.
pub fn copy_to(folder: &Path, name: &str, date: Option<SystemTime>, data: &[u8]) -> Result<bool, String> {
    let failed = |e: io::Error| trf!("찜 폴더에 담지 못했습니다: {}", "Could not add it to the favorites folder: {}", os_message(&e));
    fs::create_dir_all(folder).map_err(failed)?;
    let name = names::safe_components(name).join("_");
    let name = if name.is_empty() { tr("사진", "Picture") } else { &name };
    // Somebody may press the key twice, or in two windows. Without a turn, the worst that can happen is a second copy.
    let since = Instant::now();
    let _turn = util::Exclusive::take(&lock_name(folder), || since.elapsed() < Duration::from_secs(20));
    let mut written: Option<Unfinished> = None;
    loop {
        if has(folder, data).map_err(failed)? {
            return Ok(false);
        }
        // It only gets its name when it is complete, and never that of a file that has come there in the meantime.
        let unfinished = match written.take() {
            Some(unfinished) => unfinished,
            None => Unfinished::write(folder, date, data).map_err(failed)?,
        };
        let unfinished = written.insert(unfinished);
        // There may be another picture with the same name, which happens all the time with "01.jpg".
        let target = names::unique_path(folder, name, true).map_err(|e| trf!("찜 폴더에 담지 못했습니다: {e}", "Could not add it to the favorites folder: {e}"))?;
        match util::rename_new(&unfinished.0, &target) {
            Ok(()) => return Ok(true),
            // Something else was faster. The next name is a different one.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && since.elapsed() < Duration::from_secs(30) => {}
            Err(e) => return Err(failed(e)),
        }
    }
}

/// The same for everybody who puts something into this folder.
fn lock_name(folder: &Path) -> String {
    let folder = std::path::absolute(folder).unwrap_or(folder.to_path_buf());
    let text = folder.to_string_lossy().to_lowercase();
    format!("keep-{:x}", util::fnv1a(text.trim_end_matches('\\').as_bytes()))
}

/// A file without its real name. It goes away unless it has got that one.
pub struct Unfinished(PathBuf);

impl Unfinished {
    pub fn write(folder: &Path, date: Option<SystemTime>, data: &[u8]) -> io::Result<Unfinished> {
        let path = folder.join(format!("~dz-{}.tmp", util::unique_id()));
        let mut file = fs::File::create_new(&path)?;
        let unfinished = Unfinished(path);
        file.write_all(data)?;
        if let Some(date) = date {
            // Better the wrong date than no picture.
            let _ = file.set_modified(date);
        }
        Ok(unfinished)
    }

    /// Gives it this name, or one with a number if there is such a file already. That one stays as it is, also if it has only just come.
    pub fn finish(self, folder: &Path, name: &str) -> dz_engine::Result<PathBuf> {
        let since = Instant::now();
        loop {
            let target = names::unique_path(folder, name, true)?;
            match util::rename_new(&self.0, &target) {
                Ok(()) => return Ok(target),
                // Something else was faster. The next name is a different one.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && since.elapsed() < Duration::from_secs(30) => {}
                Err(e) => return Err(Error::Other(os_message(&e))),
            }
        }
    }

    fn is_one(name: &str) -> bool {
        name.starts_with("~dz-") && name.ends_with(".tmp")
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = util::remove_file(&self.0);
        }
    }
}

/// Whether one of the files there has the same contents. Only those of the same size are read.
fn has(folder: &Path, data: &[u8]) -> io::Result<bool> {
    for entry in fs::read_dir(folder)? {
        // On Windows this comes with the listing, without looking at the file itself.
        let Some(entry) = entry.ok().filter(|e| e.metadata().is_ok_and(|m| m.is_file() && m.len() == data.len() as u64)) else { continue };
        // Nobody knows whether that one is ever going to be finished.
        if Unfinished::is_one(&entry.file_name().to_string_lossy()) {
            continue;
        }
        if fs::read(entry.path()).is_ok_and(|there| there == data) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Makes a picture the background of the desktop. `name` is that of its file, `quarters` says how often it was turned to the right, and `side` how
/// many pixels are enough. Only for background threads.
pub fn put_on_desktop(data: &[u8], name: &str, quarters: u8, side: u32) -> Result<(), String> {
    let folder = portable::data().join("wallpaper");
    let file = prepare(&folder, data, name, quarters, side)?;
    let set = || -> windows::core::Result<()> {
        let _com = ShellThread::new();
        unsafe {
            let desktop: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL)?;
            desktop.SetWallpaper(PCWSTR::null(), &HSTRING::from(file.as_os_str()))
        }
    };
    let result = set();
    forget_backgrounds(&folder, |path| (path == file) == result.is_err());
    result.map_err(|e| trf!("배경화면을 바꾸지 못했습니다: {}", "Could not change the wallpaper: {}", e.message()))
}

/// Of the new one and the ones before it, only what the desktop shows is of any use. Other files in this folder are not from here.
fn forget_backgrounds(folder: &Path, is_useless: impl Fn(&Path) -> bool) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let is_own = entry.file_name().to_string_lossy().strip_suffix(".png").is_some_and(util::is_unique_id);
        if is_own && is_useless(&entry.path()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Windows does not know every kind of picture as a background, and nothing about how somebody has turned it here. So it
/// gets a new file, which also has to have a new name: Windows would not look into the same one again.
fn prepare(folder: &Path, data: &[u8], name: &str, quarters: u8, side: u32) -> Result<PathBuf, String> {
    let _imaging = ImagingThread::new();
    let picture = stills::pixels(data, name, Detail::Fit(side, side)).map_err(|_| tr("사진을 읽지 못했습니다", "Could not read the picture"))?;
    let png = turned(picture, quarters).and_then(|picture| gfx::png(&picture)).map_err(|e| e.message())?;
    let file = folder.join(format!("{}.png", util::unique_id()));
    fs::create_dir_all(folder).and_then(|()| fs::write(&file, png)).map_err(|e| os_message(&e))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::tests::{bitmap, with_free, with_parts};
    use crate::decode::{decode, size_of};
    use crate::gfx::Pixels;

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("dz-keep-{}", util::unique_id()))
    }

    #[test]
    fn liked_pictures_are_kept_once() {
        let folder = temp();
        let kept = folder.join("찜/여기");
        fs::create_dir_all(&folder).unwrap();
        let original = folder.join("a.jpg");
        fs::write(&original, "one").unwrap();
        let old = SystemTime::now() - Duration::from_secs(1_000_000);
        fs::File::options().write(true).open(&original).unwrap().set_modified(old).unwrap();
        let date = fs::metadata(&original).unwrap().modified().ok();

        let keep = |name: &str, date: Option<SystemTime>, data: &str| copy_to(&kept, name, date, data.as_bytes());
        // Somebody changes the file after it has been read.
        fs::write(&original, "later").unwrap();
        assert_eq!(keep("a.jpg", date, "one"), Ok(true));
        assert_eq!((fs::metadata(kept.join("a.jpg")).unwrap().modified().ok(), fs::read(kept.join("a.jpg")).unwrap()), (date, b"one".to_vec()));
        assert_eq!(keep("a.jpg", date, "one"), Ok(false));
        // Out of archives, with the same name, and from folders inside of them.
        assert_eq!((keep("a.jpg", None, "two"), keep("a.jpg", None, "two"), keep("a.jpg", None, "one")), (Ok(true), Ok(false), Ok(false)));
        assert_eq!(keep("../b:c.png", None, "three"), Ok(true));
        let mut names: Vec<_> = fs::read_dir(&kept).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["a (2).jpg", "a.jpg", "b_c.png"]);
        assert_eq!(fs::read(kept.join("a (2).jpg")).unwrap(), b"two");

        // Where nothing can be put, there is a reason for it and nothing half done.
        assert!(copy_to(&original, "x.jpg", None, b"x").is_err());
        assert_eq!((fs::read(&original).unwrap(), fs::read_dir(&kept).unwrap().count()), (b"later".to_vec(), 3));
        fs::remove_dir_all(folder).unwrap();
    }

    /// As if the key had been pressed many times, in several windows.
    #[test]
    fn pictures_that_come_at_the_same_time_are_kept_once() {
        let folder = temp();
        fs::create_dir_all(&folder).unwrap();
        // Left behind by a program that was ended while it was writing.
        fs::write(folder.join("~dz-1-2-3.tmp"), "1111").unwrap();
        assert_eq!(lock_name(&folder), lock_name(Path::new(&format!("{}\\", folder.to_string_lossy().to_uppercase()))));
        let results: Vec<(usize, Result<bool, String>)> = std::thread::scope(|scope| {
            let keep = |n: usize| copy_to(&folder, "01.jpg", None, [b"1111", b"2222"][n % 2]);
            let threads: Vec<_> = (0..12).map(|n| scope.spawn(move || (n, keep(n)))).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        for picture in [0, 1] {
            let new = results.iter().filter(|(n, result)| n % 2 == picture && *result == Ok(true)).count();
            assert_eq!(new, 1, "{results:?}");
        }
        assert!(results.iter().all(|(_, result)| result.is_ok()));
        let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["01 (2).jpg", "01.jpg", "~dz-1-2-3.tmp"]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_same_picture_is_kept_once_whatever_it_is_called() {
        let folder = temp();
        let keep = |name: &str, data: &str| copy_to(&folder, name, None, data.as_bytes());
        let count = || fs::read_dir(&folder).unwrap().count();
        assert_eq!((keep("a.jpg", "same"), keep("b.jpg", "same"), count()), (Ok(true), Ok(false), 1));
        assert_eq!((keep("a.jpg", "diff"), count()), (Ok(true), 2));
        assert_eq!((keep("c.jpg", "diff"), count()), (Ok(false), 2));
        fs::remove_dir_all(folder).unwrap();
    }

    /// There is a next number for every name, but not a next name for every number.
    #[test]
    fn names_that_are_too_long_come_to_an_end() {
        let folder = temp();
        let long = format!("{}.jpg", "가".repeat(400));
        for data in ["one", "two", "three"] {
            assert_eq!(copy_to(&folder, &long, None, data.as_bytes()), Ok(true));
        }
        let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert!(names.len() == 3 && names.iter().all(|n| n.ends_with(".jpg") && n.chars().count() <= 255), "{names:?}");
        assert!(names.iter().any(|n| n.ends_with(" (3).jpg")));
        fs::remove_dir_all(folder).unwrap();
    }

    /// Only the file. Nobody wants a test to change the desktop.
    #[test]
    fn backgrounds_are_as_they_were_seen() {
        let folder = temp();
        // Red beside blue, twice as wide as high.
        let pixels = Pixels { width: 2, height: 1, data: vec![0, 0, 255, 255, 255, 0, 0, 255] };
        let png = {
            let _imaging = ImagingThread::new();
            gfx::png(&pixels).unwrap()
        };
        let seen = |quarters| {
            let file = prepare(&folder, &png, "a.png", quarters, 4000).unwrap();
            let _imaging = ImagingThread::new();
            let picture = decode(&fs::read(file).unwrap(), Detail::Full).unwrap().frames.swap_remove(0).0;
            (picture.width, picture.height, picture.data[2] == 255)
        };
        assert_eq!([0, 1, 2, 3].map(seen), [(2, 1, true), (1, 2, true), (2, 1, false), (1, 2, false)]);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 4);
        assert!(prepare(&folder, b"no picture", "a.png", 0, 4000).is_err());
        // Nobody would ever know that there was not enough memory for more of it.
        let large = with_free(0, || prepare(&folder, &bitmap(6100, 6000), "a.bmp", 1, 7680)).unwrap();
        assert_eq!(size_of(&fs::read(&large).unwrap()), Some((6000, 6100)));
        // All but the last one go away, and nothing that somebody else has put there.
        fs::write(folder.join("mine.png"), "x").unwrap();
        forget_backgrounds(&folder, |path| path != large);
        assert!(fs::read_dir(&folder).unwrap().count() == 2 && large.is_file() && folder.join("mine.png").is_file());
        fs::remove_dir_all(folder).unwrap();
    }

    /// Whoever just takes the memory ends the whole program if there is none.
    #[test]
    fn without_enough_memory_there_is_a_reason_and_no_background() {
        let folder = temp();
        let made = |parts| with_parts(parts, || prepare(&folder, &bitmap(90, 40), "a.bmp", 1, 4000));
        // For the picture, for the one that is turned, for some rows of it, and for the file.
        for parts in 0..4 {
            assert!(made(parts).is_err_and(|reason| !reason.is_empty()) && !folder.exists(), "{parts}");
        }
        assert_eq!(size_of(&fs::read(made(4).unwrap()).unwrap()), Some((40, 90)));
        fs::remove_dir_all(folder).unwrap();
    }
}
