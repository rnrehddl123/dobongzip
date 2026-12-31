//! Things Windows itself does for us: file dialogs, opening files and folders, the clipboard.

use std::cell::Cell;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GlobalFree, E_FAIL, E_OUTOFMEMORY, FILETIME, HANDLE, HGLOBAL, HWND, SYSTEMTIME};
use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows::Win32::Storage::FileSystem::{GetLogicalDrives, FILE_FLAGS_AND_ATTRIBUTES};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::Common::{COMDLG_FILTERSPEC, ITEMIDLIST};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use dz_engine::lang::tr;
use dz_engine::{Control, Error};

use crate::decode::ImagingThread;
use crate::gfx::Pixels;
use crate::icons::FAMILIES;
use crate::loader::Detail;
use crate::reach;
use crate::session::{Session, StayAlive};
use crate::setup::PICTURES;
use crate::stills;
use crate::subtitle;
use crate::task::spawn;
use crate::tree::{AUDIOS, PAPERS, VIDEOS};

/// "*.zip;*.7z" and so on, for the file dialogs.
fn patterns(extensions: &[&str]) -> HSTRING {
    HSTRING::from(extensions.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";"))
}

pub unsafe fn path_of(item: &IShellItem) -> Option<PathBuf> {
    let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let path = name.to_string().ok().map(PathBuf::from);
    CoTaskMemFree(Some(name.0 as _));
    path
}

unsafe fn start_in(dialog: &IFileDialog, folder: Option<&Path>) {
    // Without one that does not answer, the dialog begins where Windows wants it to.
    if let Some(folder) = folder.filter(|f| reach::is_folder(f)) {
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(folder.as_os_str()), None) {
            let _ = dialog.SetFolder(&item);
        }
    }
}

/// Windows keeps a list of its own of what was picked in these dialogs. A portable copy leaves nothing on the computer.
fn recent_or_not() -> FILEOPENDIALOGOPTIONS {
    if crate::portable::is_on() || crate::config::is_secret() { FOS_DONTADDTORECENT } else { FILEOPENDIALOGOPTIONS(0) }
}

/// Lets the user choose files. Must be called outside of a frame, because the dialog runs its own message loop.
/// ours offers what this program opens itself, and only one file at a time.
pub fn pick_files(owner: HWND, title: &str, ours: bool, folder: Option<&Path>) -> Vec<PathBuf> {
    let pick = || -> windows::core::Result<Vec<PathBuf>> {
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(&HSTRING::from(title))?;
            let mut options = dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR | recent_or_not();
            if ours {
                let extensions = |books: bool| FAMILIES.iter().filter(move |f| (f.key == "book") == books).flat_map(|f| f.extensions).copied();
                // Some programs are archives that extract themselves.
                let archives: Vec<&str> = extensions(false).chain(["exe"]).collect();
                let mut pictures: Vec<&str> = PICTURES.into_iter().chain(["ico", "svg", "svgz"]).chain(crate::stills::ENDINGS).collect();
                pictures.sort_unstable();
                pictures.dedup();
                let books: Vec<&str> = extensions(true).chain(PAPERS).collect();
                let all = patterns(&[archives.as_slice(), &pictures, &books, &VIDEOS, &AUDIOS].concat());
                let (archives, pictures, books, films, songs) = (patterns(&archives), patterns(&pictures), patterns(&books), patterns(&VIDEOS), patterns(&AUDIOS));
                let all_files = HSTRING::from(tr("모든 파일", "All files"));
                let filter = |name: &HSTRING, patterns: &HSTRING| COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(patterns.as_ptr()) };
                let names = [
                    tr("압축파일, 사진, 전자책, 동영상, 음악", "Archives, pictures, books, videos, music"),
                    tr("압축파일", "Archives"),
                    tr("사진", "Pictures"),
                    tr("전자책, TXT, PDF", "E-books, TXT, PDF"),
                    tr("동영상", "Videos"),
                    tr("음악", "Music"),
                ]
                .map(HSTRING::from);
                dialog.SetFileTypes(&[
                    filter(&names[0], &all),
                    filter(&names[1], &archives),
                    filter(&names[2], &pictures),
                    filter(&names[3], &books),
                    filter(&names[4], &films),
                    filter(&names[5], &songs),
                    COMDLG_FILTERSPEC { pszName: PCWSTR(all_files.as_ptr()), pszSpec: w!("*.*") },
                ])?;
            } else {
                options |= FOS_ALLOWMULTISELECT;
            }
            dialog.SetOptions(options)?;
            start_in(&windows::core::Interface::cast(&dialog)?, folder);
            dialog.Show(Some(owner))?;
            let results = dialog.GetResults()?;
            Ok((0..results.GetCount()?).filter_map(|i| path_of(&results.GetItemAt(i).ok()?)).collect())
        }
    };
    pick().unwrap_or_default()
}

pub fn pick_subtitles(owner: HWND, folder: Option<&Path>) -> Option<PathBuf> {
    let pick = || -> windows::core::Result<Option<PathBuf>> {
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(&HSTRING::from(tr("자막 열기", "Open subtitles")))?;
            let (subtitles, all_files) = (HSTRING::from(tr("자막", "Subtitles")), HSTRING::from(tr("모든 파일", "All files")));
            let endings = patterns(&subtitle::ENDINGS);
            dialog.SetFileTypes(&[
                COMDLG_FILTERSPEC { pszName: PCWSTR(subtitles.as_ptr()), pszSpec: PCWSTR(endings.as_ptr()) },
                COMDLG_FILTERSPEC { pszName: PCWSTR(all_files.as_ptr()), pszSpec: w!("*.*") },
            ])?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR | recent_or_not())?;
            start_in(&windows::core::Interface::cast(&dialog)?, folder);
            dialog.Show(Some(owner))?;
            Ok(path_of(&dialog.GetResult()?))
        }
    };
    pick().ok().flatten()
}

pub fn pick_folder(owner: HWND, title: &str, folder: Option<&Path>) -> Option<PathBuf> {
    let pick = || -> windows::core::Result<Option<PathBuf>> {
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(&HSTRING::from(title))?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | recent_or_not())?;
            start_in(&windows::core::Interface::cast(&dialog)?, folder);
            dialog.Show(Some(owner))?;
            Ok(path_of(&dialog.GetResult()?))
        }
    };
    pick().ok().flatten()
}

/// Asks where to save a new file. Windows itself asks before an existing one is replaced.
pub fn pick_new_file(owner: HWND, title: &str, name: &str) -> Option<PathBuf> {
    let pick = || -> windows::core::Result<Option<PathBuf>> {
        unsafe {
            let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetTitle(&HSTRING::from(title))?;
            dialog.SetFileName(&HSTRING::from(name))?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT | FOS_NOCHANGEDIR | recent_or_not())?;
            dialog.Show(Some(owner))?;
            Ok(path_of(&dialog.GetResult()?))
        }
    };
    pick().ok().flatten()
}

/// Makes COM usable on a background thread, the way shell functions like it.
pub struct ShellThread(bool);

impl ShellThread {
    pub fn new() -> ShellThread {
        ShellThread(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok())
    }
}

impl Drop for ShellThread {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Opens a file with its default program. Returns a handle that ends with the program, if there is one.
/// Can take a while, so it belongs on a background thread.
pub fn open(path: &Path) -> windows::core::Result<Option<Running>> {
    let _com = ShellThread::new();
    let file = HSTRING::from(path.as_os_str());
    let folder = path.parent().map(|p| HSTRING::from(p.as_os_str())).unwrap_or_default();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: PCWSTR(folder.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info)? };
    Ok((!info.hProcess.is_invalid()).then_some(Running(info.hProcess)))
}

pub struct Running(HANDLE);

unsafe impl Send for Running {}

impl Running {
    pub fn wait(&self) {
        unsafe { WaitForSingleObject(self.0, INFINITE) };
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// For whoever has no window to say it in any more. Waits until somebody has read it.
#[cfg(not(test))]
pub fn say_alone(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND};
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(tr("도봉집", "DobongZip")), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND) };
}

/// Nobody sits in front of a test.
#[cfg(test)]
pub use tests::say_alone;

/// Opens a folder, or the folder of a file with the file selected.
pub fn show_in_explorer(path: &Path) {
    // The window that asks for this may close right away.
    let (path, alive) = (path.to_path_buf(), StayAlive::new());
    spawn(move || {
        let _alive = alive;
        let _com = ShellThread::new();
        let is_folder = path.is_dir();
        let selected = !is_folder && unsafe { with_item(&path, |item| SHOpenFolderAndSelectItems(item, None, 0)) }.is_ok();
        if !selected {
            // At least the folder, if the file cannot be pointed out.
            let folder = if is_folder { &path } else { path.parent().unwrap_or(&path) };
            let _ = unsafe { with_item(folder, |item| open_folder(item)) };
        }
    });
}

/// Explorer's own name for a file or folder. Unlike a path, it cannot be mistaken for a program with the same name.
unsafe fn with_item(path: &Path, work: impl FnOnce(*const ITEMIDLIST) -> windows::core::Result<()>) -> windows::core::Result<()> {
    let item = ILCreateFromPathW(&HSTRING::from(path.as_os_str()));
    if item.is_null() {
        return Err(E_FAIL.into());
    }
    let result = work(item);
    ILFree(Some(item));
    result
}

unsafe fn open_folder(item: *const ITEMIDLIST) -> windows::core::Result<()> {
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_IDLIST | SEE_MASK_NOASYNC,
        lpIDList: item as _,
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    ShellExecuteExW(&mut info)
}

/// Opens a settings page or web address.
pub fn open_address(address: &str) {
    let address = HSTRING::from(address);
    unsafe { ShellExecuteW(None, w!("open"), &address, None, None, SW_SHOWNORMAL) };
}

/// Global memory, as the clipboard and dragging want it. It is freed unless somebody takes it over.
pub struct Memory(HGLOBAL);

impl Memory {
    /// `fill` gets that many zeros.
    pub fn new(size: usize, fill: impl FnOnce(&mut [u8])) -> windows::core::Result<Memory> {
        unsafe {
            let memory = Memory(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)?);
            let start = GlobalLock(memory.0) as *mut u8;
            if start.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            fill(std::slice::from_raw_parts_mut(start, size));
            let _ = GlobalUnlock(memory.0);
            Ok(memory)
        }
    }

    /// The caller, or whoever it gives the memory to, frees it.
    pub fn take(mut self) -> HGLOBAL {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { GlobalFree(Some(self.0)) };
        }
    }
}

/// A list of files, as used for the clipboard and for dragging.
pub fn file_list(paths: &[PathBuf]) -> windows::core::Result<Memory> {
    // DROPFILES header followed by null-terminated paths and one more null.
    const HEADER: usize = 20;
    let units = paths.iter().flat_map(|p| p.as_os_str().encode_wide().chain(Some(0))).chain(Some(0));
    let text: Vec<u8> = units.flat_map(u16::to_le_bytes).collect();
    Memory::new(HEADER + text.len(), |all| {
        all[..4].copy_from_slice(&(HEADER as u32).to_le_bytes());
        // Unicode
        all[16..HEADER].copy_from_slice(&1u32.to_le_bytes());
        all[HEADER..].copy_from_slice(&text);
    })
}

const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;

/// Replaces the contents of the clipboard. `owner` is a window of this program.
pub fn set_clipboard(owner: Option<isize>, contents: Vec<(u32, Memory)>) -> windows::core::Result<()> {
    // Whoever has sample images drawn may have copied something for another program.
    #[cfg(debug_assertions)]
    if crate::config::is_sample() {
        return Ok(());
    }
    unsafe {
        OpenClipboard(owner.map(|o| HWND(o as _)))?;
        let _ = EmptyClipboard();
        let result = contents.into_iter().try_for_each(|(format, memory)| {
            SetClipboardData(format, Some(HANDLE(memory.0 .0)))?;
            // Only from now on it belongs to the clipboard.
            memory.take();
            Ok(())
        });
        let _ = CloseClipboard();
        result
    }
}

pub fn copy_files(owner: Option<isize>, paths: &[PathBuf]) -> windows::core::Result<()> {
    set_clipboard(owner, vec![(CF_HDROP, file_list(paths)?)])
}

/// Copies a picture both as a file, for folders and messengers, and as pixels, for image editors. Only for background
/// threads.
pub fn copy_picture(owner: Option<isize>, data: &[u8], path: Option<PathBuf>, name: &str) -> windows::core::Result<()> {
    copy_picture_with(owner, data, path, name, &Control::default(), |_| {}, set_clipboard).map_err(|e| e.unwrap_or(E_FAIL.into()))
}

/// Like [`copy_picture`], but stops before touching the clipboard or keeping its temporary file if `stop` is cancelled.
pub fn copy_picture_until(owner: Option<isize>, data: &[u8], path: Option<PathBuf>, name: &str, stop: &Control) -> Result<(), String> {
    copy_picture_with(owner, data, path, name, stop, |_| {}, set_clipboard)
        .map_err(|e| e.map_or_else(|| Error::Cancelled.to_string(), |e| e.message()))
}

#[cfg(test)]
pub(crate) fn copy_picture_test(
    owner: Option<isize>,
    data: &[u8],
    path: Option<PathBuf>,
    name: &str,
    stop: &Control,
    before_seal: impl FnOnce(&Path),
    commit: impl FnOnce(PathBuf) -> windows::core::Result<()>,
) -> Result<(), String> {
    copy_picture_with(owner, data, path, name, stop, before_seal, |_, contents| {
        let paths = unsafe { crate::dragdrop::paths_of(HDROP(contents[0].1 .0 .0)) };
        commit(paths.into_iter().next().unwrap_or_default())
    })
    .map_err(|e| e.map_or_else(|| Error::Cancelled.to_string(), |e| e.message()))
}

fn copy_picture_with(
    owner: Option<isize>,
    data: &[u8],
    path: Option<PathBuf>,
    name: &str,
    stop: &Control,
    before_seal: impl FnOnce(&Path),
    commit: impl FnOnce(Option<isize>, Vec<(u32, Memory)>) -> windows::core::Result<()>,
) -> Result<(), Option<windows::core::Error>> {
    if stop.is_cancelled() {
        return Err(None);
    }
    let (path, session) = match path {
        Some(path) => (path, None),
        None => {
            let session = Session::new().map_err(|e| Some(e.into()))?;
            let name = dz_engine::names::safe_components(name).join("_");
            let path = session.root.join(if name.is_empty() { tr("사진", "Picture") } else { &name });
            std::fs::write(&path, data).map_err(|e| Some(e.into()))?;
            (path, Some(session))
        }
    };
    if stop.is_cancelled() {
        return Err(None);
    }
    let _imaging = ImagingThread::new();
    let pixels = stills::pixels(data, name, Detail::Full).map_err(Some)?;
    let contents = vec![(CF_HDROP, file_list(std::slice::from_ref(&path)).map_err(Some)?), (CF_DIB, bitmap(&pixels).map_err(Some)?)];
    before_seal(&path);
    // From here on it is too late to cancel it.
    let _sealed = stop.seal().ok_or(None)?;
    commit(owner, contents).map_err(Some)?;
    if let Some(session) = session {
        session.keep();
    }
    Ok(())
}

/// Header and rows from bottom to top, as the clipboard wants it.
fn bitmap(pixels: &Pixels) -> windows::core::Result<Memory> {
    const HEADER: usize = size_of::<BITMAPINFOHEADER>();
    let header = BITMAPINFOHEADER {
        biSize: HEADER as u32,
        biWidth: pixels.width as i32,
        biHeight: pixels.height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biSizeImage: pixels.data.len() as u32,
        ..Default::default()
    };
    Memory::new(HEADER + pixels.data.len(), |all| {
        let (start, rows) = all.split_at_mut(HEADER);
        unsafe { (start.as_mut_ptr() as *mut BITMAPINFOHEADER).write_unaligned(header) };
        let row = pixels.width as usize * 4;
        for (target, source) in rows.chunks_exact_mut(row).zip(pixels.data.chunks_exact(row).rev()) {
            // There is no transparency in this format: put the picture on white.
            for (t, s) in target.as_chunks_mut::<4>().0.iter_mut().zip(source.as_chunks::<4>().0) {
                let white = 255 - s[3];
                *t = [s[0].saturating_add(white), s[1].saturating_add(white), s[2].saturating_add(white), 0];
            }
        }
    })
}

/// Special folder of the user, e.g. the desktop, which may have been moved to OneDrive.
pub fn known_folder(which: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let name = SHGetKnownFolderPath(which, KF_FLAG_DEFAULT, None).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as _));
        path
    }
}

pub fn desktop() -> Option<PathBuf> {
    known_folder(&FOLDERID_Desktop)
}

pub fn downloads() -> Option<PathBuf> {
    known_folder(&FOLDERID_Downloads)
}

pub fn pictures() -> Option<PathBuf> {
    known_folder(&FOLDERID_Pictures)
}

pub fn documents() -> Option<PathBuf> {
    known_folder(&FOLDERID_Documents)
}

/// "C:\", "D:\" and so on, without touching the disks.
pub fn drives() -> Vec<PathBuf> {
    let present = unsafe { GetLogicalDrives() };
    (0..26).filter(|i| present & 1 << i != 0).map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char))).collect()
}

/// Name as Explorer shows it: "다운로드" instead of "Downloads", "로컬 디스크 (C:)" for drives. May read the disk.
pub fn display_name(path: &Path) -> String {
    let own = || path.file_name().map_or_else(|| path.to_string_lossy().trim_end_matches('\\').to_string(), |n| n.to_string_lossy().into_owned());
    let mut info = SHFILEINFOW::default();
    let name = HSTRING::from(path.as_os_str());
    let size = size_of::<SHFILEINFOW>() as u32;
    let found = unsafe { SHGetFileInfoW(PCWSTR(name.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut info), size, SHGFI_DISPLAYNAME) };
    let length = info.szDisplayName.iter().position(|c| *c == 0).unwrap_or(0);
    // Explorer may hide extensions; here they matter.
    if found == 0 || length == 0 || path.is_file() {
        return own();
    }
    String::from_utf16_lossy(&info.szDisplayName[..length])
}

/// "2026-12-25 09:30" in local time.
pub fn format_time(ticks: u64) -> String {
    let file = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let known = unsafe {
        FileTimeToSystemTime(&file, &mut utc).is_ok() && SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok()
    };
    // Archives without real dates hold the beginning of some calendar.
    if !known || local.wYear < 1971 {
        return String::new();
    }
    format!("{}-{:02}-{:02} {:02}:{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
}

/// "2026-12-25"
pub fn today() -> String {
    let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{}-{:02}-{:02}", now.wYear, now.wMonth, now.wDay)
}

/// Starts the time anew after which Windows turns the screen off.
pub fn keep_screen_on() {
    use windows::Win32::System::Power::{SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
}

/// Windows neither turns the screen off nor goes to sleep as long as this is there. It belongs to the thread that made it. All
/// windows are on the same one, so it only ends with the last of them.
pub struct ScreenOn(PhantomData<*const ()>);

thread_local! {
    static SCREENS: Cell<usize> = const { Cell::new(0) };
}

impl ScreenOn {
    pub fn new() -> ScreenOn {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
        if SCREENS.replace(SCREENS.get() + 1) == 0 {
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
        }
        ScreenOn(PhantomData)
    }
}

impl Drop for ScreenOn {
    fn drop(&mut self) {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
        if SCREENS.replace(SCREENS.get() - 1) == 1 {
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use dz_engine::streams::lock;
    use std::sync::Mutex;

    pub static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub fn say_alone(text: &str) {
        lock(&SAID).push(text.into());
    }

    /// What the thread asks for comes back from the next question.
    #[test]
    fn the_screen_is_only_kept_on_for_a_while() {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED};
        let is_on = || {
            let before = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | before) };
            before.0 & ES_DISPLAY_REQUIRED.0 != 0
        };
        assert!(!is_on());
        let on = ScreenOn::new();
        assert!(is_on());
        // Another window comes and goes.
        let other = ScreenOn::new();
        drop(other);
        assert!(is_on());
        let other = ScreenOn::new();
        drop(on);
        assert!(is_on());
        drop(other);
        assert!(!is_on());
    }

    #[test]
    fn lists_of_files_come_back_unchanged() {
        use std::os::windows::ffi::OsStringExt;
        // The last name is no valid text, which file names do not have to be.
        let odd = std::ffi::OsString::from_wide(&[0x43, 0x3A, 0x5C, 0xD800, 0x2E, 0x7A]);
        let paths = [PathBuf::from(r"C:\사진, 모음\a (2).zip"), PathBuf::from(r"D:\b"), PathBuf::from(odd)];
        let list = file_list(&paths).unwrap();
        assert_eq!(unsafe { crate::dragdrop::paths_of(HDROP(list.0 .0)) }, paths);
    }

    #[test]
    fn copied_pictures_stand_on_white() {
        // Red above half transparent blue, premultiplied.
        let pixels = Pixels { width: 1, height: 2, data: vec![0, 0, 255, 255, 128, 0, 0, 128] };
        let memory = bitmap(&pixels).unwrap();
        let bytes = unsafe { std::slice::from_raw_parts(GlobalLock(memory.0) as *const u8, 48).to_vec() };
        let _ = unsafe { GlobalUnlock(memory.0) };
        assert_eq!(bytes[..12], [40, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(bytes[40..], [255, 127, 127, 0, 0, 0, 255, 0]);
    }

    #[test]
    fn cancelled_picture_copy_drops_its_temp_file_and_skips_clipboard() {
        let _imaging = ImagingThread::new();
        let png = crate::gfx::png(&Pixels { width: 2, height: 2, data: vec![255; 16] }).unwrap();
        let stop = Control::default();
        let mut called = 0usize;
        let prepared = std::cell::RefCell::new(None::<PathBuf>);
        let result = copy_picture_with(
            None,
            &png,
            None,
            "1 자르기.png",
            &stop,
            |path| {
                assert!(path.exists());
                *prepared.borrow_mut() = Some(path.to_path_buf());
                stop.cancel();
            },
            |_, _| {
                called += 1;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(called, 0);
        let temp = prepared.into_inner().expect("prepared temp file");
        assert!(!temp.exists() && !temp.parent().unwrap().exists());
    }
}
