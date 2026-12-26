//! Dragging files into and out of windows.

use std::ffi::OsString;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{implement, Ref, Result, BOOL, HRESULT};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STGMEDIUM,
    STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{DragQueryFileW, SHCreateStdEnumFmtEtc, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

use dz_engine::streams::lock;

use crate::shell;
use crate::window::drag_event;

fn file_list() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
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

    unsafe fn respond(&self, at: Option<&POINTL>, files: Option<Vec<PathBuf>>, effect: *mut DROPEFFECT) {
        let point = at.map(|p| POINT { x: p.x, y: p.y });
        let accepted = self.usable.load(Ordering::Relaxed) && drag_event(self.hwnd(), point, files);
        if !effect.is_null() {
            *effect = if accepted { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
        }
    }
}

/// The window that something is being dragged out of, or 0. It must not be dropped back there. Other windows of this
/// program are a target like any other.
static SOURCE: AtomicIsize = AtomicIsize::new(0);

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = data.as_ref().is_some_and(|d| unsafe { d.QueryGetData(&file_list()) } == S_OK);
        self.usable.store(files && SOURCE.load(Ordering::Relaxed) != self.hwnd, Ordering::Relaxed);
        unsafe { self.respond(Some(at), None, effect) };
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { self.respond(Some(at), None, effect) };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        unsafe { self.respond(None, None, std::ptr::null_mut()) };
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe {
            match data.as_ref().and_then(|d| files_in(d)) {
                Some(files) => self.respond(Some(at), Some(files), effect),
                None => {
                    // The window must not go on waiting for something to be dropped.
                    self.respond(None, None, std::ptr::null_mut());
                    if !effect.is_null() {
                        *effect = DROPEFFECT_NONE;
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn register(hwnd: HWND) {
    let target = IDropTarget::from(Target { hwnd: hwnd.0 as isize, usable: AtomicBool::new(false) });
    let _ = unsafe { RegisterDragDrop(hwnd, &target) };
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
mod tests {
    use super::*;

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
