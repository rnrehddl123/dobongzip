//! Dragging files into and out of windows, and pictures out of browsers.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{implement, Ref, Result, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, IStream, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STGMEDIUM,
    STGMEDIUM_0, STREAM_SEEK_SET, TYMED, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{
    DragQueryFileW, SHCreateStdEnumFmtEtc, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_INETURLW, FD_ATTRIBUTES, FD_FILESIZE,
    FILEGROUPDESCRIPTORW, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use dz_engine::lang::{tr, Text};
use dz_engine::names;
use dz_engine::streams::lock;

use crate::facts;
use crate::session;
use crate::shell;
use crate::store::Bytes;
use crate::tree::{kind_of, Kind};
use crate::window::{accepts_drop, drag_event};

/// `index` is -1 for all that there is, or else the number of a file.
fn wanted(format: u16, index: i32, how: TYMED) -> FORMATETC {
    FORMATETC { cfFormat: format, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: index, tymed: how.0 as u32 }
}

fn file_list() -> FORMATETC {
    wanted(CF_HDROP.0, -1, TYMED_HGLOBAL)
}

/// Paths in a list of dropped or copied files.
pub unsafe fn paths_of(list: HDROP) -> Vec<PathBuf> {
    let count = DragQueryFileW(list, u32::MAX, None);
    (0..count)
        .map(|i| {
            let mut buffer = vec![0u16; DragQueryFileW(list, i, None) as usize + 1];
            let len = DragQueryFileW(list, i, Some(&mut buffer)) as usize;
            PathBuf::from(OsString::from_wide(&buffer[..len]))
        })
        .collect()
}

/// What another program offers may be anything, also after it has said that these are files.
unsafe fn files_in(data: &IDataObject) -> Option<Vec<PathBuf>> {
    let mut medium = data.GetData(&file_list()).ok()?;
    let is_list = medium.tymed == TYMED_HGLOBAL.0 as u32 && !medium.u.hGlobal.is_invalid();
    let files = is_list.then(|| paths_of(HDROP(medium.u.hGlobal.0)));
    ReleaseStgMedium(&mut medium);
    files.filter(|f| !f.is_empty())
}

// ---- pictures without a file ----

// A browser hands over what is in a picture, and what a file with it should be called. The address comes along with that, and it is
// all there is if the page has only let go of a link. Nothing is ever downloaded from there.

/// What was let go over a window.
pub enum Dropped {
    Files(Vec<PathBuf>),
    /// What a picture is called and what is in it. It has no file of its own, and none is made for it here.
    Picture(String, Bytes),
    /// There is no picture that could be shown, and this is why.
    Nothing(String),
}

/// Nobody drags larger pictures out of a page.
const LARGEST: usize = 256 << 20;
/// How long a picture may go on coming in parts. The window stands still meanwhile. The clock can only be looked at between one part and
/// the next: while the other program does not answer, be it for the first part or a later one, nothing here keeps that from taking longer.
const PATIENCE: Duration = Duration::from_secs(20);

const ONLY_ADDRESS: Text = Text("사진 대신 주소만 넘어왔습니다.\n사진을 저장한 뒤에 열어 주세요.", "Only an address was handed over, and no picture.\nPlease save the picture first and then open it.");
const NO_PICTURE: Text = Text("볼 수 있는 사진이 아닙니다.", "This is not a picture that can be shown.");
const NOT_RECEIVED: Text = Text("사진을 끝까지 받지 못했습니다.\n사진을 저장한 뒤에 열어 주세요.", "The picture did not arrive completely.\nPlease save it first and then open it.");
const TOO_LARGE: Text = Text("사진이 너무 큽니다.\n사진을 저장한 뒤에 열어 주세요.", "The picture is too large.\nPlease save it first and then open it.");

/// These formats have only a name, and Windows gives them a number.
fn named(name: PCWSTR, index: i32, how: TYMED) -> FORMATETC {
    wanted(unsafe { RegisterClipboardFormatW(name) } as u16, index, how)
}

fn address() -> FORMATETC {
    named(CFSTR_INETURLW, -1, TYMED_HGLOBAL)
}

unsafe fn has(data: &IDataObject, format: &FORMATETC) -> bool {
    data.QueryGetData(format) == S_OK
}

/// What another program has handed over. It goes back to where it came from in the end.
struct Medium(STGMEDIUM);

impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

impl Medium {
    unsafe fn get(data: &IDataObject, format: &FORMATETC) -> Option<Medium> {
        data.GetData(format).ok().map(Medium)
    }

    /// What describes something else is small and lies in memory. The rest of it is of no interest.
    unsafe fn start(&self) -> Option<Vec<u8>> {
        (self.0.tymed == TYMED_HGLOBAL.0 as u32).then(|| read_memory(self.0.u.hGlobal, 64 << 10))?.ok()
    }

    /// All of a file, but only if there are not more than `most` bytes, nor less than somebody has `said`.
    unsafe fn contents(&self, said: Option<usize>, most: usize) -> Received {
        let contents = match TYMED(self.0.tymed as i32) {
            TYMED_HGLOBAL => {
                let memory = self.0.u.hGlobal;
                // It may be larger than what was put into it.
                let size = said.unwrap_or_else(|| GlobalSize(memory));
                if size > most {
                    return Err(TOO_LARGE);
                }
                read_memory(memory, size)?
            }
            // It ends where the file does, and the size may only have been a guess.
            TYMED_ISTREAM => read_stream((*self.0.u.pstm).as_ref().ok_or(NOT_RECEIVED)?, most)?,
            _ => return Err(NOT_RECEIVED),
        };
        if contents.len() < said.unwrap_or(0) { Err(NOT_RECEIVED) } else { Ok(contents) }
    }
}

/// What is in something, or why not.
type Received = std::result::Result<Vec<u8>, Text>;

/// Appends a part, but not beyond `most` bytes. There is never room for more than that either, and without enough memory it is too large.
fn append(data: &mut Vec<u8>, part: &[u8], most: usize) -> std::result::Result<(), Text> {
    if part.len() > most - data.len() {
        return Err(TOO_LARGE);
    }
    let needed = data.len() + part.len();
    if needed > data.capacity() {
        let room = data.capacity().saturating_mul(2).clamp(needed, most);
        data.try_reserve_exact(room - data.len()).map_err(|_| TOO_LARGE)?;
    }
    data.extend_from_slice(part);
    Ok(())
}

/// The beginning of a piece of memory, up to `most` bytes.
unsafe fn read_memory(memory: HGLOBAL, most: usize) -> Received {
    if memory.is_invalid() {
        return Err(NOT_RECEIVED);
    }
    let start = GlobalLock(memory) as *const u8;
    if start.is_null() {
        return Err(NOT_RECEIVED);
    }
    let mut data = Vec::new();
    let result = append(&mut data, std::slice::from_raw_parts(start, GlobalSize(memory).min(most)), most);
    let _ = GlobalUnlock(memory);
    result.map(|_| data)
}

unsafe fn read_stream(stream: &IStream, most: usize) -> Received {
    // Whoever has just written it may have left it at its end. Some cannot go back, but they have not been anywhere yet.
    let _ = stream.Seek(0, STREAM_SEEK_SET, None);
    read_parts(most, |part| {
        let mut count = 0;
        stream.Read(part.as_mut_ptr() as _, part.len() as u32, Some(&mut count)).ok().ok()?;
        Some(count as usize)
    })
}

/// Everything until nothing more comes. `next` puts the next part where it is told to and says how large it is, or gives up.
fn read_parts(most: usize, mut next: impl FnMut(&mut [u8]) -> Option<usize>) -> Received {
    let (since, mut data, mut part) = (Instant::now(), Vec::new(), vec![0u8; 64 << 10]);
    loop {
        let count = next(&mut part).ok_or(NOT_RECEIVED)?;
        // Nobody waits for a picture while Windows ends.
        if session::is_ending() {
            return Err(NOT_RECEIVED);
        }
        if count == 0 {
            return Ok(data);
        }
        append(&mut data, part.get(..count).ok_or(NOT_RECEIVED)?, most)?;
        if since.elapsed() > PATIENCE {
            return Err(NOT_RECEIVED);
        }
    }
}

/// Text with two bytes for each letter, up to the first zero.
fn text_in(units: impl Iterator<Item = u16>) -> String {
    String::from_utf16_lossy(&units.take_while(|unit| *unit != 0).collect::<Vec<_>>())
}

/// Something from the web, and not a shortcut to a file on this computer.
unsafe fn is_from_page(data: &IDataObject) -> bool {
    let address = Medium::get(data, &address()).and_then(|medium| medium.start()).unwrap_or_default();
    let address = text_in(address.as_chunks::<2>().0.iter().map(|unit| u16::from_le_bytes(*unit))).to_ascii_lowercase();
    !address.is_empty() && !address.starts_with("file:")
}

/// A file that another program only makes when it is asked for it.
struct Promised {
    name: String,
    /// If the other program has said it.
    size: Option<u64>,
}

/// The only file that is promised. If there are several, or if it is a folder, that is something else than a picture out of a page.
unsafe fn promised_in(data: &IDataObject) -> Option<Promised> {
    let list = Medium::get(data, &named(CFSTR_FILEDESCRIPTORW, -1, TYMED_HGLOBAL))?.start()?;
    if list.len() < size_of::<FILEGROUPDESCRIPTORW>() {
        return None;
    }
    let list = (list.as_ptr() as *const FILEGROUPDESCRIPTORW).read_unaligned();
    let (count, [file]) = (list.cItems, list.fgd);
    let name = file.cFileName;
    let size = (file.nFileSizeHigh as u64) << 32 | file.nFileSizeLow as u64;
    // Chromium does not say it at all.
    let is_known = file.dwFlags & FD_FILESIZE.0 as u32 != 0 && size > 0;
    let is_folder = file.dwFlags & FD_ATTRIBUTES.0 as u32 != 0 && file.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    (count == 1 && !is_folder).then(|| Promised { name: text_in(name.into_iter()), size: is_known.then_some(size) })
}

/// Links come as small files that lead to them.
fn is_link(name: &str) -> bool {
    names::extension(name) == "url"
}

/// Without an ending, only what is in it can tell.
fn may_be_picture(name: &str) -> bool {
    kind_of(name) == Kind::Image || names::extension(name).is_empty()
}

fn is_same_folder(one: &Path, other: &Path) -> bool {
    // With other letters or as a short name it is still the same. What cannot be opened can at least be compared by its name.
    let way = |folder: &Path| {
        let full = folder.canonicalize().or_else(|_| std::path::absolute(folder)).unwrap_or_else(|_| folder.to_path_buf());
        PathBuf::from(full.to_string_lossy().to_lowercase())
    };
    way(one) == way(other)
}

/// Whether it lies where Firefox writes a picture to: right in the folder that all programs share.
fn is_in_shared_folder(file: &Path) -> bool {
    file.parent().is_some_and(|folder| is_same_folder(folder, &std::env::temp_dir())) && !file.is_dir()
}

/// A picture, with a name that goes with what is in it. Otherwise the reason, for the user.
fn picture_of(name: &str, contents: Vec<u8>) -> std::result::Result<Dropped, Text> {
    if contents.is_empty() {
        return Err(NOT_RECEIVED);
    }
    let name = names::safe_components(name).pop().unwrap_or_else(|| tr("사진", "Picture").to_string());
    let name = facts::rightly_named(&name, &contents).ok_or(NO_PICTURE)?;
    Ok(Dropped::Picture(name, Arc::new(contents)))
}

unsafe fn promised_picture(data: &IDataObject, file: &Promised) -> std::result::Result<Dropped, Text> {
    // Then it is not even asked for.
    if file.size.is_some_and(|size| size > LARGEST as u64) {
        return Err(TOO_LARGE);
    }
    let medium = Medium::get(data, &named(CFSTR_FILECONTENTS, 0, TYMED(TYMED_ISTREAM.0 | TYMED_HGLOBAL.0))).ok_or(NOT_RECEIVED)?;
    picture_of(&file.name, medium.contents(file.size.map(|size| size as usize), LARGEST)?)
}

/// The browser may delete the file at any time, so nothing but what is in it now is of use.
fn written_picture(path: &Path) -> std::result::Result<Dropped, Text> {
    let mut file = File::open(path).map_err(|_| NOT_RECEIVED)?;
    if file.metadata().is_ok_and(|about| about.len() > LARGEST as u64) {
        return Err(TOO_LARGE);
    }
    // It may still be growing.
    let contents = read_parts(LARGEST, |part| file.read(part).ok())?;
    picture_of(&path.file_name().unwrap_or_default().to_string_lossy(), contents)
}

/// Whether there may be something in it for us. Nothing large is read for that. It does not matter whether a page only wants it to be moved
/// or linked to: nothing happens to it there, whatever becomes of it here.
unsafe fn is_welcome(data: &IDataObject) -> bool {
    // An address alone is no use, but whoever drops it learns why.
    has(data, &file_list()) || has(data, &address()) || promised_in(data).is_some_and(|file| may_be_picture(&file.name))
}

/// What somebody offers, apart from what is in a promised file. Making it may take the other program a while, so it is asked only once,
/// and not for what is of no use here.
struct Offered {
    is_from_page: bool,
    files: Option<Vec<PathBuf>>,
    promised: Option<Promised>,
}

impl Offered {
    unsafe fn by(data: &IDataObject) -> Offered {
        let is_from_page = is_from_page(data);
        // Real files come first. Firefox has written a picture to a file as well, but into the folder that all programs share, where the
        // viewer would page on to whatever else is there.
        let mut files = if is_from_page { None } else { files_in(data) };
        let promised = if files.is_none() { promised_in(data) } else { None };
        // If the page has promised something itself, it is that or nothing.
        if is_from_page && promised.as_ref().is_none_or(|file| is_link(&file.name)) {
            files = files_in(data);
        }
        Offered { is_from_page, files, promised }
    }
}

/// Takes the files out of what is offered, or gets the picture.
unsafe fn dropped_in(data: &IDataObject, offered: &mut Offered) -> Dropped {
    let result = match (offered.files.take(), &offered.promised) {
        (Some(files), _) => match files.as_slice() {
            [one] if offered.is_from_page && may_be_picture(&one.to_string_lossy()) && is_in_shared_folder(one) => written_picture(one),
            _ => Ok(Dropped::Files(files)),
        },
        (None, Some(file)) if !is_link(&file.name) => promised_picture(data, file),
        _ => Err(ONLY_ADDRESS),
    };
    result.unwrap_or_else(|why| Dropped::Nothing(why.get().to_string()))
}

/// Says what has come, for the console. Every browser has its own ways, and only a person can drag something out of one. What it is
/// called and where it comes from is nobody's business, and nothing is asked for again.
#[cfg(debug_assertions)]
unsafe fn describe(data: &IDataObject, offered: &Offered, dropped: &Dropped) -> String {
    let ending = |name: &str| match names::extension(name) {
        ending if ending.is_empty() => "no ending".to_string(),
        // Anything else may be the rest of a title.
        ending if kind_of(name) != Kind::Other => format!(".{ending}"),
        _ => "some other ending".to_string(),
    };
    let result = match dropped {
        Dropped::Files(files) => format!("{} files, the first with {}", files.len(), ending(&files[0].to_string_lossy())),
        Dropped::Picture(name, contents) => format!("a picture with {} bytes and {}", contents.len(), ending(name)),
        Dropped::Nothing(why) => format!("nothing: {why}"),
    };
    let promised = offered.promised.as_ref().map_or("nothing".to_string(), |file| {
        let size = file.size.map_or("an unknown size".to_string(), |size| format!("{size} bytes"));
        format!("a file with {size} and {}", ending(&file.name))
    });
    format!("dropped {result}\n  promised: {promised}, from a page: {}\n  {}", offered.is_from_page, formats_in(data).join(", "))
}

#[cfg(debug_assertions)]
unsafe fn formats_in(data: &IDataObject) -> Vec<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::DataExchange::GetClipboardFormatNameW;
    let mut formats = Vec::new();
    if let Ok(all) = data.EnumFormatEtc(DATADIR_GET.0 as u32) {
        let mut one = [FORMATETC::default()];
        while formats.len() < 100 && all.Next(&mut one, None) == S_OK {
            // Whoever asks for the formats has to free what belongs to them.
            CoTaskMemFree(Some(std::mem::replace(&mut one[0].ptd, std::ptr::null_mut()) as _));
            let mut name = [0u16; 100];
            let length = GetClipboardFormatNameW(one[0].cfFormat as u32, &mut name) as usize;
            formats.push(if length > 0 { String::from_utf16_lossy(&name[..length]) } else { format!("#{}", one[0].cfFormat) });
        }
    }
    formats
}

// ---- dropping on our windows ----

// Other programs call these objects while something is dragged. "Not agile" makes the calls arrive on the thread of
// the window; otherwise they would come on any thread.
#[implement(IDropTarget, Agile = false)]
struct Target {
    hwnd: isize,
    usable: AtomicBool,
}

impl Target {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as _)
    }

    /// While something hovers over the window.
    unsafe fn hover(&self, at: &POINTL, effect: *mut DROPEFFECT) {
        answer(effect, self.usable.load(Ordering::Relaxed) && drag_event(self.hwnd(), Some(point(at)), None));
    }

    /// It is not there any more, and the window must not go on waiting for it. Returns whether it was of any use.
    fn end(&self) -> bool {
        let was_usable = self.usable.swap(false, Ordering::Relaxed);
        if was_usable {
            drag_event(self.hwnd(), None, None);
        }
        was_usable
    }
}

fn point(at: &POINTL) -> POINT {
    POINT { x: at.x, y: at.y }
}

/// Tells whoever drags something what becomes of it here.
unsafe fn answer(effect: *mut DROPEFFECT, is_copied: bool) {
    if !effect.is_null() {
        *effect = if is_copied { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
    }
}

/// The window that something is being dragged out of, or 0. It must not be dropped back there. Other windows of this
/// program are a target like any other.
static SOURCE: AtomicIsize = AtomicIsize::new(0);

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let is_own = SOURCE.load(Ordering::Relaxed) == self.hwnd;
        unsafe {
            self.usable.store(!is_own && data.as_ref().is_some_and(|data| is_welcome(data)), Ordering::Relaxed);
            self.hover(at, effect);
        }
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { self.hover(at, effect) };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.end();
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let was_usable = self.end();
        unsafe {
            // The window may have something else to do by now, and then nothing is read that it would not take.
            let Some(data) = data.as_ref().filter(|_| was_usable && accepts_drop(self.hwnd())) else {
                answer(effect, false);
                return Ok(());
            };
            let mut offered = Offered::by(data);
            let dropped = dropped_in(data, &mut offered);
            #[cfg(debug_assertions)]
            eprintln!("{}", describe(data, &offered, &dropped));
            // The window says why nothing came, but whoever has offered it must not believe that it was copied.
            let is_something = !matches!(dropped, Dropped::Nothing(_));
            answer(effect, drag_event(self.hwnd(), Some(point(at)), Some(dropped)) && is_something);
        }
        Ok(())
    }
}

fn target(hwnd: HWND) -> IDropTarget {
    Target { hwnd: hwnd.0 as isize, usable: AtomicBool::new(false) }.into()
}

pub fn register(hwnd: HWND) {
    let _ = unsafe { RegisterDragDrop(hwnd, &target(hwnd)) };
}

pub fn unregister(hwnd: HWND) {
    let _ = unsafe { RevokeDragDrop(hwnd) };
}

// ---- dragging out ----

/// Returns the files as they are called in the end, or nothing if there is nothing to hand over.
pub type Prepare = Box<dyn FnOnce() -> Option<Vec<PathBuf>> + Send>;

pub struct Outgoing {
    /// Files that will exist once `prepare` has succeeded, more or less with these names.
    pub paths: Vec<PathBuf>,
    /// Runs when the user lets go over a target, before the target sees the files. Without it they are there already.
    pub prepare: Option<Prepare>,
    /// The target may move the files instead of copying them. It does that by itself; nothing is deleted here.
    pub may_move: bool,
}

#[implement(IDataObject, Agile = false)]
struct Data {
    paths: Arc<Mutex<Vec<PathBuf>>>,
}

unsafe fn wants_files(format: *const FORMATETC) -> bool {
    format.as_ref().is_some_and(|f| f.cfFormat == CF_HDROP.0 && f.tymed & TYMED_HGLOBAL.0 as u32 != 0 && f.dwAspect == DVASPECT_CONTENT.0)
}

impl IDataObject_Impl for Data_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        unsafe {
            if !wants_files(format) {
                return Err(DV_E_FORMATETC.into());
            }
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: shell::file_list(&lock(&self.paths))?.take() },
                pUnkForRelease: ManuallyDrop::new(None),
            })
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        if unsafe { wants_files(format) } {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe { (*out).ptd = std::ptr::null_mut() };
        }
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction == DATADIR_GET.0 as u32 {
            unsafe { SHCreateStdEnumFmtEtc(&[file_list()]) }
        } else {
            Err(E_NOTIMPL.into())
        }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IDropSource, Agile = false)]
struct Source {
    prepare: Mutex<Option<Prepare>>,
    /// The same as in [`Data`].
    paths: Arc<Mutex<Vec<PathBuf>>>,
    failed: AtomicBool,
    /// The window it came from.
    window: isize,
    /// What the target said last that it would do.
    effect: AtomicU32,
}

impl Source {
    fn new(hwnd: HWND, prepare: Option<Prepare>, paths: Arc<Mutex<Vec<PathBuf>>>) -> Source {
        let window = hwnd.0 as isize;
        Source { prepare: Mutex::new(prepare), paths, failed: AtomicBool::new(false), window, effect: AtomicU32::new(DROPEFFECT_NONE.0) }
    }
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || self.failed.load(Ordering::Relaxed) {
            return DRAGDROP_S_CANCEL;
        }
        if keys.0 & MK_LBUTTON.0 != 0 {
            return S_OK;
        }
        // Released over the window it came from, or where nobody wants it: do not extract anything.
        let mut at = POINT::default();
        let own = unsafe { GetCursorPos(&mut at).is_ok() && GetAncestor(WindowFromPoint(at), GA_ROOT).0 as isize == self.window };
        if own || self.effect.load(Ordering::Relaxed) & !DROPEFFECT_SCROLL.0 == DROPEFFECT_NONE.0 {
            return DRAGDROP_S_CANCEL;
        }
        let prepare = lock(&self.prepare).take();
        if let Some(prepare) = prepare {
            let Some(paths) = run_while_pumping(prepare).filter(|paths| !paths.is_empty()) else {
                self.failed.store(true, Ordering::Relaxed);
                return DRAGDROP_S_CANCEL;
            };
            *lock(&self.paths) = paths;
        }
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.effect.store(effect.0, Ordering::Relaxed);
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Runs work on another thread while this one keeps its windows alive.
fn run_while_pumping(work: Prepare) -> Option<Vec<PathBuf>> {
    let worker = std::thread::spawn(work);
    while !worker.is_finished() {
        unsafe {
            MsgWaitForMultipleObjectsEx(None, 15, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    PostQuitMessage(message.wParam.0 as i32);
                    return None;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    worker.join().unwrap_or_default()
}

/// As long as it exists, a window is the source of a drag.
struct Dragging;

impl Dragging {
    /// Files may take their time to come out after they were dropped, and the windows go on working meanwhile. Another
    /// drag has to wait until then.
    fn from(hwnd: HWND) -> Option<Dragging> {
        SOURCE.compare_exchange(0, hwnd.0 as isize, Ordering::Relaxed, Ordering::Relaxed).is_ok().then(|| Dragging)
    }
}

impl Drop for Dragging {
    fn drop(&mut self) {
        SOURCE.store(0, Ordering::Relaxed);
    }
}

/// Runs the drag until the user drops the files or gives up.
pub fn start(hwnd: HWND, outgoing: Outgoing) {
    let Some(_dragging) = Dragging::from(hwnd) else { return };
    let paths = Arc::new(Mutex::new(outgoing.paths));
    let data = IDataObject::from(Data { paths: paths.clone() });
    let source = IDropSource::from(Source::new(hwnd, outgoing.prepare, paths));
    let allowed = if outgoing.may_move { DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK } else { DROPEFFECT_COPY };
    let mut effect = DROPEFFECT_NONE;
    let _ = unsafe { DoDragDrop(&data, &source, allowed, &mut effect) };
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::decode::ImagingThread;
    use crate::gfx;
    use dz_engine::util::unique_id;
    use windows::Win32::System::Com::{CoTaskMemAlloc, IEnumFORMATETC_Impl, STREAM_SEEK_END};
    use windows::Win32::UI::Shell::SHCreateMemStream;

    /// What a browser or Explorer hands over. Whatever is `None` is not offered.
    #[derive(Default)]
    #[implement(IDataObject, Agile = false)]
    pub struct Offer {
        pub files: Option<Vec<PathBuf>>,
        pub address: Option<&'static str>,
        /// The list of files that are none yet.
        pub list: Option<Vec<u8>>,
        /// What is in the first of them, and whether it comes as a stream.
        pub contents: Option<(Vec<u8>, bool)>,
        /// How many bytes there are behind that if it comes in memory.
        pub behind: usize,
        /// What it says that it has. Nothing else here goes by that.
        pub formats: Vec<u16>,
        /// Where the memory is that came along with them.
        pub lent: Arc<Mutex<Vec<usize>>>,
        /// The formats that somebody has really got, or tried to, one after the other.
        pub asked: Arc<Mutex<Vec<u16>>>,
    }

    /// As many files as somebody says, but only one name.
    pub fn list(count: u32, name: &str) -> Option<Vec<u8>> {
        const NAME: usize = 4 + 72;
        let mut list = vec![0; size_of::<FILEGROUPDESCRIPTORW>()];
        list[..4].copy_from_slice(&count.to_le_bytes());
        for (at, unit) in name.encode_utf16().take(260).enumerate() {
            list[NAME + at * 2..][..2].copy_from_slice(&unit.to_le_bytes());
        }
        Some(list)
    }

    /// A folder that is none yet.
    fn folder_list(name: &str) -> Option<Vec<u8>> {
        const ATTRIBUTES: usize = 4 + 36;
        let mut list = list(1, name)?;
        list[4..8].copy_from_slice(&(FD_ATTRIBUTES.0 as u32).to_le_bytes());
        list[ATTRIBUTES..][..4].copy_from_slice(&FILE_ATTRIBUTE_DIRECTORY.0.to_le_bytes());
        Some(list)
    }

    /// One file, and how large somebody says that it is.
    fn sized_list(name: &str, size: u64) -> Option<Vec<u8>> {
        const SIZE: usize = 4 + 64;
        let mut list = list(1, name)?;
        list[4..8].copy_from_slice(&(FD_FILESIZE.0 as u32).to_le_bytes());
        list[SIZE..][..4].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
        list[SIZE + 4..][..4].copy_from_slice(&(size as u32).to_le_bytes());
        Some(list)
    }

    /// The way a picture comes out of a page.
    pub fn page(name: &str, contents: &[u8]) -> Offer {
        Offer { address: Some("https://example.com/a"), list: list(1, name), contents: Some((contents.to_vec(), true)), ..Default::default() }
    }

    /// For threads that can make pictures.
    pub fn png() -> Vec<u8> {
        gfx::png(&gfx::Pixels { width: 4, height: 3, data: vec![0x80; 4 * 3 * 4] }).unwrap().to_vec()
    }

    impl Offer {
        fn give(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
            let format = unsafe { format.read() };
            let memory = |data: &[u8]| shell::Memory::new(data.len(), |all| all.copy_from_slice(data)).map(shell::Memory::take);
            let is = |other: FORMATETC| format.cfFormat == other.cfFormat && format.lindex == other.lindex && format.tymed & other.tymed != 0;
            let nothing = || windows::core::Error::from(DV_E_FORMATETC);
            let in_memory = if is(file_list()) {
                shell::file_list(self.files.as_ref().ok_or_else(nothing)?)?.take()
            } else if is(address()) {
                let text = self.address.ok_or_else(nothing)?;
                memory(&text.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect::<Vec<_>>())?
            } else if is(named(CFSTR_FILEDESCRIPTORW, -1, TYMED_HGLOBAL)) {
                memory(self.list.as_ref().ok_or_else(nothing)?)?
            } else if is(named(CFSTR_FILECONTENTS, 0, TYMED(TYMED_ISTREAM.0 | TYMED_HGLOBAL.0))) {
                let (data, is_stream) = self.contents.as_ref().ok_or_else(nothing)?;
                if *is_stream {
                    let stream = unsafe { SHCreateMemStream(Some(data)) };
                    // That is where it stands after somebody has written it.
                    unsafe { stream.as_ref().unwrap().Seek(0, STREAM_SEEK_END, None)? };
                    let u = STGMEDIUM_0 { pstm: ManuallyDrop::new(stream) };
                    return Ok(STGMEDIUM { tymed: TYMED_ISTREAM.0 as u32, u, pUnkForRelease: ManuallyDrop::new(None) });
                }
                memory(&[&data[..], &vec![0xEE; self.behind]].concat())?
            } else {
                return Err(nothing());
            };
            Ok(STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: in_memory }, pUnkForRelease: ManuallyDrop::new(None) })
        }
    }

    impl IDataObject_Impl for Offer_Impl {
        fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
            lock(&self.asked).push(unsafe { (*format).cfFormat });
            self.give(format)
        }

        fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
            self.give(format).map(Medium).map_or_else(|e| e.code(), |_| S_OK)
        }

        fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
            E_NOTIMPL
        }

        fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn EnumFormatEtc(&self, _: u32) -> Result<IEnumFORMATETC> {
            Ok(Formats { left: Mutex::new(self.formats.clone()), lent: self.lent.clone() }.into())
        }

        fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }

        fn DUnadvise(&self, _: u32) -> Result<()> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }

        fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }
    }

    /// Every format brings memory along that whoever asks has to free.
    #[implement(IEnumFORMATETC, Agile = false)]
    struct Formats {
        left: Mutex<Vec<u16>>,
        lent: Arc<Mutex<Vec<usize>>>,
    }

    /// Nothing else is as large as that.
    const LENT: usize = 54_321;

    impl IEnumFORMATETC_Impl for Formats_Impl {
        fn Next(&self, _: u32, out: *mut FORMATETC, _: *mut u32) -> HRESULT {
            let Some(format) = lock(&self.left).pop() else { return S_FALSE };
            unsafe {
                let ptd = CoTaskMemAlloc(LENT);
                lock(&self.lent).push(ptd as usize);
                out.write(FORMATETC { ptd: ptd as _, ..wanted(format, -1, TYMED_HGLOBAL) });
            }
            S_OK
        }

        fn Skip(&self, _: u32) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Reset(&self) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Clone(&self) -> Result<IEnumFORMATETC> {
            Err(E_NOTIMPL.into())
        }
    }

    /// Hovers over a window and then lets go. Returns what the window said to the one and to the other.
    pub fn drop_on(hwnd: HWND, offer: Offer) -> (DROPEFFECT, DROPEFFECT) {
        drop_while(hwnd, offer, || {})
    }

    /// The same if something happens before somebody lets go.
    pub fn drop_while(hwnd: HWND, offer: Offer, meanwhile: impl FnOnce()) -> (DROPEFFECT, DROPEFFECT) {
        let (target, data, at) = (target(hwnd), IDataObject::from(offer), POINTL { x: 5, y: 5 });
        let [mut enter, mut over, mut end, mut again] = [DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK; 4];
        unsafe {
            target.DragEnter(&data, MK_LBUTTON, at, &mut enter).unwrap();
            target.DragOver(MK_LBUTTON, at, &mut over).unwrap();
            assert_eq!(enter, over);
            meanwhile();
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), at, &mut end).unwrap();
            // Whoever comes without having entered gets nothing.
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), at, &mut again).unwrap();
        }
        assert_eq!(again, DROPEFFECT_NONE);
        (over, end)
    }

    /// What a window gets to see of it.
    pub fn received(offer: Offer) -> Dropped {
        let data = offer.into();
        unsafe { dropped_in(&data, &mut Offered::by(&data)) }
    }

    /// The name of a picture and what is in it, some files, or why there is nothing.
    #[derive(Debug, PartialEq)]
    enum Got {
        Picture(String, Vec<u8>),
        Files(Vec<PathBuf>),
        Nothing(String),
    }

    fn take(offer: Offer) -> Got {
        match received(offer) {
            Dropped::Files(files) => Got::Files(files),
            Dropped::Nothing(why) => Got::Nothing(why),
            Dropped::Picture(name, contents) => Got::Picture(name, contents.to_vec()),
        }
    }

    #[test]
    fn pictures_come_out_of_a_page() {
        let _imaging = ImagingThread::new();
        let png = png();
        let got = |name: &str| Got::Picture(name.to_string(), png.clone());
        assert_eq!(take(page("도봉산.png", &png)), got("도봉산.png"));
        assert_eq!(take(Offer { contents: Some((png.clone(), false)), ..page("a.png", &png) }), got("a.png"));
        // From a program that does not know any address.
        assert_eq!(take(Offer { address: None, ..page("a.png", &png) }), got("a.png"));
        assert_eq!(take(Offer { address: None, ..page("download", &png) }), got("download.png"));
        // The page may say anything about it, and even a name that leads somewhere else.
        let names = [("a.jpg", "a.png"), ("a.PNG", "a.PNG"), ("a", "a.png"), ("image.png?width=5", "image.png_width=5.png"), (r"..\..\a.exe", "a.exe.png"), ("con.png", "_con.png"), ("..", "사진.png"), ("", "사진.png")];
        for (said, right) in names {
            assert_eq!(take(page(said, &png)), got(right), "{said}");
        }
        // Even if it does not end anywhere.
        let Got::Picture(name, _) = take(page(&"가".repeat(300), &png)) else { panic!() };
        assert!(name.starts_with("가가") && name.ends_with("가.png"));
    }

    #[test]
    fn whoever_drops_no_picture_learns_why() {
        let _imaging = ImagingThread::new();
        let link = || Offer { contents: Some((b"[InternetShortcut]\r\nURL=https://example.com\r\n".to_vec(), true)), ..page("도봉구.URL", b"") };
        assert_eq!(take(link()), nothing(ONLY_ADDRESS));
        assert_eq!(take(Offer { list: None, contents: None, ..link() }), nothing(ONLY_ADDRESS));
        assert_eq!(take(page("a.png", b"<html>404</html>")), nothing(NO_PICTURE));
        for contents in [None, Some((Vec::new(), true))] {
            assert_eq!(take(Offer { contents, ..page("a.png", b"") }), nothing(NOT_RECEIVED));
        }
        // Lists that say something else than what is in them.
        for list in [list(0, "a.png"), list(2, "a.png"), list(u32::MAX, "a.png"), Some(vec![1, 0, 0, 0]), Some(Vec::new())] {
            assert_eq!(take(Offer { list, ..page("", &png()) }), nothing(ONLY_ADDRESS));
        }
    }

    #[test]
    fn real_files_stay_what_they_are() {
        let _imaging = ImagingThread::new();
        let files = || Some(vec![PathBuf::from(r"C:\a.png")]);
        let got = || Got::Files(files().unwrap());
        // Explorer offers what is in them as well, and shortcuts to pages also have an address.
        assert_eq!(take(Offer { files: files(), address: None, ..page("a.png", &png()) }), got());
        assert_eq!(take(Offer { files: files(), address: Some("file:///C:/a.png"), ..page("a.png", &png()) }), got());
        assert_eq!(take(Offer { files: files(), ..page("a.url", b"[InternetShortcut]") }), got());
        assert_eq!(take(Offer { files: files(), ..Default::default() }), got());
        // Firefox has put a picture among the files of all other programs.
        assert_eq!(take(Offer { files: files(), ..page("a.png", &png()) }), Got::Picture("a.png".into(), png()));
    }

    /// A file in the folder that all programs share, under a name that nobody else has there. It is gone in the end.
    struct Shared(PathBuf);

    impl Shared {
        fn new(ending: &str, contents: &[u8]) -> Shared {
            let file = Shared(std::env::temp_dir().join(format!("dz-dragdrop-{}{ending}", unique_id())));
            std::fs::write(&file.0, contents).unwrap();
            file
        }

        fn name(&self) -> String {
            self.0.file_name().unwrap().to_str().unwrap().to_string()
        }
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            let _ = if self.0.is_dir() { std::fs::remove_dir_all(&self.0) } else { std::fs::remove_file(&self.0) };
        }
    }

    fn nothing(why: Text) -> Got {
        Got::Nothing(why.get().to_string())
    }

    #[test]
    fn a_promised_picture_comes_or_nothing_does() {
        let _imaging = ImagingThread::new();
        let shared = Shared::new(".png", &png());
        for file in [PathBuf::from(r"C:\a.png"), shared.0.clone()] {
            let offer = |offer: Offer| Offer { files: Some(vec![file.clone()]), ..offer };
            assert_eq!(take(offer(Offer { contents: None, ..page("a.png", b"") })), nothing(NOT_RECEIVED));
            assert_eq!(take(offer(page("a.png", b""))), nothing(NOT_RECEIVED));
            assert_eq!(take(offer(page("a.png", b"<html>404</html>"))), nothing(NO_PICTURE));
            assert_eq!(take(offer(Offer { list: sized_list("a.png", 1 << 32), ..page("", &png()) })), nothing(TOO_LARGE));
        }
    }

    #[test]
    fn what_a_browser_has_written_is_only_a_picture() {
        let _imaging = ImagingThread::new();
        let png = png();
        let from_page = |file: &Path| Offer { files: Some(vec![file.to_path_buf()]), address: Some("https://example.com/a"), ..Default::default() };
        let shared = Shared::new(".png", &png);
        let got = || Got::Picture(shared.name(), png.clone());
        assert_eq!(take(from_page(&shared.0)), got());
        // Something else is promised, or too much.
        assert_eq!(take(Offer { files: Some(vec![shared.0.clone()]), ..page("a.url", b"[InternetShortcut]") }), got());
        assert_eq!(take(Offer { list: list(2, "a.png"), ..from_page(&shared.0) }), got());
        // Windows does not care how the folder is written.
        let other = PathBuf::from(std::env::temp_dir().to_string_lossy().to_uppercase()).join(shared.name());
        assert_eq!(take(from_page(&other)), got());

        let wrong = Shared::new(".jpg", &png);
        assert_eq!(take(from_page(&wrong.0)), Got::Picture(wrong.name().replace(".jpg", ".png"), png.clone()));
        assert_eq!(take(from_page(&Shared::new(".png", b"<html>404</html>").0)), nothing(NO_PICTURE));
        assert_eq!(take(from_page(&Shared::new(".png", b"").0)), nothing(NOT_RECEIVED));
        let gone = Shared::new(".png", b"").0.clone();
        assert!(!gone.exists());
        assert_eq!(take(from_page(&gone)), nothing(NOT_RECEIVED));
        let large = Shared::new(".png", &png);
        File::options().write(true).open(&large.0).unwrap().set_len(LARGEST as u64 + 1).unwrap();
        assert_eq!(take(from_page(&large.0)), nothing(TOO_LARGE));
    }

    #[test]
    fn other_files_in_the_shared_folder_stay_files() {
        let _imaging = ImagingThread::new();
        let (one, two, link) = (Shared::new(".png", &png()), Shared::new(".png", &png()), Shared::new(".url", b"[InternetShortcut]"));
        let folder = Shared(std::env::temp_dir().join(format!("dz-dragdrop-{}", unique_id())));
        let inner = folder.0.join("a.png");
        std::fs::create_dir(&folder.0).unwrap();
        std::fs::write(&inner, png()).unwrap();
        let from_page = Some("https://example.com/a");
        let offers = [
            // No page has anything to do with it.
            (None, vec![one.0.clone()]),
            (Some("file:///C:/a.png"), vec![one.0.clone()]),
            (from_page, vec![one.0.clone(), two.0.clone()]),
            (from_page, vec![link.0.clone()]),
            (from_page, vec![folder.0.clone()]),
            (from_page, vec![inner]),
            // A browser may also hand over what it has downloaded, and that is not always a picture.
            (from_page, vec![Shared::new(".zip", b"PK").0.clone()]),
            (from_page, vec![Shared::new(".php", &png()).0.clone()]),
        ];
        for (address, files) in offers {
            assert_eq!(take(Offer { files: Some(files.clone()), address, ..Default::default() }), Got::Files(files));
        }
    }

    #[test]
    fn a_folder_is_the_same_however_it_is_written() {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::GetShortPathNameW;
        let folder = Shared(std::env::temp_dir().join(format!("dz-dragdrop-long name {}", unique_id())));
        std::fs::create_dir(&folder.0).unwrap();
        let wide: Vec<u16> = folder.0.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut short = [0u16; 500];
        // On some drives there are no short names, and then it is the long one.
        let length = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut short)) } as usize;
        assert!(length > 0 && length < short.len());
        let text = folder.0.to_str().unwrap();
        let others = [PathBuf::from(OsString::from_wide(&short[..length])), text.to_uppercase().into(), format!(r"{text}\").into(), format!(r"{text}\.\..\{}", folder.name()).into()];
        for other in others {
            assert!(is_same_folder(&folder.0, &other), "{}", other.display());
        }
        assert!(!is_same_folder(&folder.0, &std::env::temp_dir()));
        // Also if there is no such folder.
        let missing = format!(r"C:\dz-dragdrop-{}", unique_id());
        assert!(is_same_folder(missing.as_ref(), format!(r"{}\", missing.to_uppercase()).as_ref()));
        assert!(!is_same_folder(missing.as_ref(), format!(r"{missing}\a").as_ref()));
    }

    #[test]
    fn a_picture_is_as_large_as_somebody_says() {
        let _imaging = ImagingThread::new();
        let png = png();
        let size = png.len() as u64;
        let offer = |said: u64, is_stream: bool, behind: usize| Offer { list: sized_list("a.png", said), contents: Some((png.clone(), is_stream)), behind, ..page("", b"") };
        let got = || Got::Picture("a.png".into(), png.clone());
        // Whatever else is in the memory does not belong to it.
        assert_eq!(take(offer(size, false, 13)), got());
        assert_eq!(take(offer(size, false, 0)), got());
        assert_eq!(take(offer(size + 1000, false, 0)), nothing(NOT_RECEIVED));
        // A stream knows better where it ends, unless it breaks off.
        assert_eq!(take(offer(size, true, 0)), got());
        assert_eq!(take(offer(size - 1, true, 0)), got());
        assert_eq!(take(offer(size + 1, true, 0)), nothing(NOT_RECEIVED));
        for is_stream in [true, false] {
            // Nobody knows it, or nobody says that it is one.
            assert_eq!(take(offer(0, is_stream, 0)), got());
            let mut list = sized_list("a.png", 1 << 40).unwrap();
            list[4..8].fill(0);
            assert_eq!(take(Offer { list: Some(list), ..offer(0, is_stream, 0) }), got());
            // As much as that could come, but it does not.
            assert_eq!(take(offer(LARGEST as u64, is_stream, 0)), nothing(NOT_RECEIVED));
        }
    }

    #[test]
    fn what_is_said_to_be_too_large_is_not_even_asked_for() {
        let _imaging = ImagingThread::new();
        let contents = named(CFSTR_FILECONTENTS, 0, TYMED_ISTREAM).cfFormat;
        for (size, why, is_asked) in [(LARGEST as u64 + 1, TOO_LARGE, false), (1 << 32, TOO_LARGE, false), (LARGEST as u64, NOT_RECEIVED, true)] {
            let offer = Offer { list: sized_list("a.png", size), ..page("", &png()) };
            let asked = offer.asked.clone();
            assert_eq!(take(offer), nothing(why));
            assert_eq!(lock(&asked).contains(&contents), is_asked, "{size}");
        }
    }

    /// Everything from the first moment over a window to the end, also what is said on the console about it.
    #[test]
    fn nobody_is_asked_twice() {
        let _imaging = ImagingThread::new();
        let [address, list, contents] = [address(), named(CFSTR_FILEDESCRIPTORW, -1, TYMED_HGLOBAL), named(CFSTR_FILECONTENTS, 0, TYMED_ISTREAM)].map(|format| format.cfFormat);
        let files = CF_HDROP.0;
        let real = || Some(vec![PathBuf::from(r"C:\a.png")]);
        let offers = [
            (page("a.png", &png()), vec![address, list, contents]),
            (Offer { files: real(), ..page("a.png", &png()) }, vec![address, list, contents]),
            (Offer { files: real(), ..page("a.url", b"") }, vec![address, list, files]),
            (Offer { files: real(), address: None, ..page("a.png", &png()) }, vec![address, files]),
        ];
        for (offer, right) in offers {
            let (asked, data) = (offer.asked.clone(), IDataObject::from(offer));
            unsafe {
                assert!(is_welcome(&data));
                let mut offered = Offered::by(&data);
                let dropped = dropped_in(&data, &mut offered);
                #[cfg(debug_assertions)]
                describe(&data, &offered, &dropped);
                drop(dropped);
            }
            assert_eq!(*lock(&asked), right);
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn the_console_gives_nothing_away() {
        let _imaging = ImagingThread::new();
        let shared = Shared::new(".png", &png());
        let size = png().len();
        let real = || Some(vec![PathBuf::from(r"C:\secret\secret.png")]);
        let address = Some("https://example.com/secret");
        let offers = [
            (Offer { list: sized_list("secret.jpg", size as u64), address, ..page("", &png()) }, vec![format!("a picture with {size} bytes and .png"), format!("a file with {size} bytes and .jpg"), "from a page: true".into()]),
            (Offer { address, ..page("a.secret title", b"<html>") }, vec![format!("nothing: {}", NO_PICTURE.get()), "an unknown size and some other ending".into()]),
            // Short enough for an ending, but it is none that anybody knows.
            (Offer { address, ..page("a.secre", b"<html>") }, vec!["an unknown size and some other ending".into()]),
            (Offer { files: real(), ..Default::default() }, vec!["1 files, the first with .png".into(), "promised: nothing, from a page: false".into()]),
            (Offer { files: Some(vec![shared.0.clone()]), address, ..Default::default() }, vec![format!("a picture with {size} bytes and .png"), "promised: nothing, from a page: true".into()]),
            (Offer { address, ..Default::default() }, vec![format!("nothing: {}", ONLY_ADDRESS.get())]),
        ];
        for (offer, right) in offers {
            let formats = vec![CF_HDROP.0, named(CFSTR_FILECONTENTS, 0, TYMED_ISTREAM).cfFormat];
            let offer = Offer { formats, ..offer };
            let (asked, lent) = (offer.asked.clone(), offer.lent.clone());
            let data = IDataObject::from(offer);
            let (text, before) = unsafe {
                let mut offered = Offered::by(&data);
                let dropped = dropped_in(&data, &mut offered);
                let before = lock(&asked).len();
                (describe(&data, &offered, &dropped), before)
            };
            for part in right.iter().map(String::as_str).chain(["FileContents, #15"]) {
                assert!(text.contains(part), "{part:?} is not in {text}");
            }
            for part in ["secre", "example", "dz-dragdrop", r":\"] {
                assert!(!text.contains(part), "{part:?} is in {text}");
            }
            assert_eq!(lock(&asked).len(), before);
            // Somebody else may have got the same place by now, but hardly for as much.
            let memory = unsafe { windows::Win32::System::Com::CoGetMalloc(1).unwrap() };
            let is_there = |place: &usize| unsafe { memory.DidAlloc(Some(*place as _)) == 1 && memory.GetSize(Some(*place as _)) == LENT };
            // It would be noticed if one of them was still there.
            let kept = unsafe { CoTaskMemAlloc(LENT) } as usize;
            assert!(is_there(&kept));
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(kept as _)) };
            let lent = lock(&lent);
            assert!(lent.len() == 2 && !lent.iter().any(is_there));
        }
    }

    #[test]
    fn nothing_is_welcome_that_would_be_of_no_use() {
        let is_welcome = |offer: Offer| unsafe { is_welcome(&offer.into()) };
        assert!(is_welcome(page("a.png", b"")) && is_welcome(Offer { address: Some("https://a"), ..Default::default() }));
        assert!(is_welcome(Offer { address: None, ..page("a.png", b"") }) && is_welcome(Offer { files: Some(vec!["a".into()]), ..Default::default() }));
        assert!(!is_welcome(Offer::default()) && !is_welcome(Offer { address: None, ..page("a.docx", b"") }));
        assert!(!is_welcome(Offer { list: list(2, "a.png"), ..Default::default() }));
        // Only a name without any ending says nothing about what is in it.
        for (name, right) in [("download", true), ("", true), (".png", true), ("a.JPG", true), ("a.url", false), ("a.zip", false), ("a.exe", false)] {
            assert_eq!(is_welcome(Offer { address: None, ..page(name, b"") }), right, "{name}");
        }
        assert!(!is_welcome(Offer { list: list(2, "download"), ..Default::default() }));
        // Folders in an archive or on a phone have no files on this disk either.
        assert!(!is_welcome(Offer { list: folder_list("download"), ..Default::default() }));
    }

    /// Much more than anybody waits for does not get into the memory, and there is not even room for it.
    #[test]
    fn what_is_too_large_does_not_come_in() {
        const SIZE: usize = 1 << 20;
        for is_stream in [true, false] {
            let data = IDataObject::from(Offer { contents: Some((vec![7; SIZE], is_stream)), ..Default::default() });
            let read = |said, most| unsafe {
                let format = named(CFSTR_FILECONTENTS, 0, TYMED(TYMED_ISTREAM.0 | TYMED_HGLOBAL.0));
                Medium::get(&data, &format).unwrap().contents(said, most).map(|contents| (contents.len(), contents.capacity())).map_err(|why| why.get())
            };
            assert_eq!(read(None, SIZE), Ok((SIZE, SIZE)));
            for most in [0, 1000, 64 << 10, SIZE - 1] {
                assert_eq!(read(None, most), Err(TOO_LARGE.get()), "{most}");
            }
            assert_eq!(read(Some(SIZE + 1), SIZE * 2), Err(NOT_RECEIVED.get()));
        }
    }

    /// However large the parts are.
    #[test]
    fn there_is_never_room_for_too_much() {
        for step in [1, 7, 1000, 4096, 64 << 10] {
            let most = 100_000;
            let mut data = Vec::new();
            while append(&mut data, &vec![7; step], most).is_ok() {
                assert!(data.capacity() <= most, "{step}");
            }
            assert_eq!(data.len(), most / step * step);
            assert!(data.capacity() <= most && data.iter().all(|byte| *byte == 7));
        }
        // A source that says that it has put more there than there is room for, one that gives up, and one that never ends.
        assert_eq!(read_parts(LARGEST, |part| Some(part.len() + 1)).map_err(|why| why.get()), Err(NOT_RECEIVED.get()));
        assert_eq!(read_parts(LARGEST, |_| None).map_err(|why| why.get()), Err(NOT_RECEIVED.get()));
        assert_eq!(read_parts(1 << 20, |part| Some(part.len())).map_err(|why| why.get()), Err(TOO_LARGE.get()));
    }

    /// Without any window: the way a target answers is told directly.
    #[test]
    fn nothing_is_extracted_for_a_target_that_does_not_want_it() {
        let nowhere = HWND(-1isize as _);
        // Returns what comes of letting go, and whether anything was extracted.
        let release = |effects: &[DROPEFFECT]| {
            let has_run = Arc::new(AtomicBool::new(false));
            let own = has_run.clone();
            let prepare: Prepare = Box::new(move || {
                own.store(true, Ordering::Relaxed);
                Some(vec![PathBuf::from(r"C:\b.txt")])
            });
            let paths = Arc::new(Mutex::new(vec![PathBuf::from(r"C:\a.txt")]));
            let source = IDropSource::from(Source::new(nowhere, Some(prepare), paths.clone()));
            let answer = unsafe {
                assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), S_OK);
                for effect in effects {
                    assert_eq!(source.GiveFeedback(*effect), DRAGDROP_S_USEDEFAULTCURSORS);
                }
                source.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0))
            };
            let name = lock(&paths)[0].to_string_lossy().into_owned();
            (answer, has_run.load(Ordering::Relaxed), name)
        };
        let kept = (DRAGDROP_S_CANCEL, false, r"C:\a.txt".to_string());
        for effects in [&[][..], &[DROPEFFECT_NONE], &[DROPEFFECT_COPY, DROPEFFECT_NONE], &[DROPEFFECT_SCROLL]] {
            assert_eq!(release(effects), kept, "{effects:?}");
        }
        for effects in [&[DROPEFFECT_COPY][..], &[DROPEFFECT_NONE, DROPEFFECT_COPY | DROPEFFECT_SCROLL]] {
            assert_eq!(release(effects), (DRAGDROP_S_DROP, true, r"C:\b.txt".to_string()), "{effects:?}");
        }
    }

    #[test]
    fn only_one_thing_is_dragged_at_a_time() {
        let (one, two) = (HWND(1 as _), HWND(2 as _));
        let first = Dragging::from(one).unwrap();
        assert_eq!(SOURCE.load(Ordering::Relaxed), 1);
        assert!(Dragging::from(two).is_none() && Dragging::from(one).is_none());
        // The one that did not begin has not ended the other one.
        assert_eq!(SOURCE.load(Ordering::Relaxed), 1);
        drop(first);
        assert!(Dragging::from(two).is_some());
        assert_eq!(SOURCE.load(Ordering::Relaxed), 0);
    }
}
