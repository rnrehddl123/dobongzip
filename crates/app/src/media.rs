//! Films as Windows plays them. Media Foundation takes the bytes from a [`Source`], and puts the pictures into a swap chain
//! that lies behind everything else in the window. Some editions of Windows come without it, and this program has to start
//! there as well, so nothing of it may be linked.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;
use windows::core::{implement, s, w, IUnknown, Interface, Ref, Result, BOOL, BSTR, GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, E_ABORT, E_FAIL, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, HANDLE, HMODULE, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Imaging::{GUID_WICPixelFormat32bppBGR, WICBitmapCacheOnDemand};
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Threading::SetEvent;
use windows::Win32::System::Variant::VT_CLSID;

use crate::filminfo::{self, Kind, Track};
use crate::gfx::{self, Canvas, Color, Image, Pixels, Rect};
use crate::stream::{stopped, Source};
use crate::window::Waker;

type Raw = *mut c_void;

/// The functions that are needed from the library.
struct Platform {
    new_attributes: unsafe extern "system" fn(*mut Raw, u32) -> HRESULT,
    new_manager: unsafe extern "system" fn(*mut u32, *mut Raw) -> HRESULT,
    new_result: unsafe extern "system" fn(Raw, Raw, Raw, *mut Raw) -> HRESULT,
    call_back: unsafe extern "system" fn(Raw) -> HRESULT,
    find_decoders: unsafe extern "system" fn(GUID, MFT_ENUM_FLAG, *const MFT_REGISTER_TYPE_INFO, *const MFT_REGISTER_TYPE_INFO, *mut *mut Raw, *mut u32) -> HRESULT,
}

fn platform() -> Result<&'static Platform> {
    static PLATFORM: OnceLock<Option<Platform>> = OnceLock::new();
    // What the functions look like is written down in `Platform`.
    #[allow(clippy::missing_transmute_annotations)]
    let load = || unsafe {
        let library = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        macro_rules! find {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(library, s!($name))?)
            };
        }
        let start: unsafe extern "system" fn(u32, u32) -> HRESULT = find!("MFStartup");
        let platform = Platform {
            new_attributes: find!("MFCreateAttributes"),
            new_manager: find!("MFCreateDXGIDeviceManager"),
            new_result: find!("MFCreateAsyncResult"),
            call_back: find!("MFInvokeCallback"),
            find_decoders: find!("MFTEnumEx"),
        };
        start(MF_VERSION, MFSTARTUP_FULL).is_ok().then_some(platform)
    };
    PLATFORM.get_or_init(load).as_ref().ok_or(E_NOTIMPL.into())
}

/// Whether this edition of Windows can play films at all.
pub fn is_there() -> bool {
    platform().is_ok()
}

/// Without any speakers, a film without sound says nothing about the film.
pub fn has_speakers() -> bool {
    unsafe {
        let devices: Result<IMMDeviceEnumerator> = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL);
        devices.and_then(|d| d.GetDefaultAudioEndpoint(eRender, eConsole)).is_ok()
    }
}

/// Whether Windows can unpack a kind of sound. It says nothing about a track that it does not know, and plays silence. Having something
/// for it does not mean much either: what there is for DTS only hands it on to a receiver, and nothing comes out of the speakers.
fn is_playable(codec: &str, kind: GUID) -> bool {
    const KNOWN: [&str; 9] = ["AAC", "AC-3", "ALAC", "E-AC-3", "FLAC", "MP2", "MP3", "Opus", "WMA"];
    if codec.starts_with("PCM") {
        return true;
    }
    let (Ok(platform), true) = (platform(), KNOWN.iter().any(|known| codec.starts_with(known))) else { return false };
    let wanted = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: kind };
    let (mut found, mut count) = (std::ptr::null_mut::<Raw>(), 0);
    unsafe {
        if (platform.find_decoders)(MFT_CATEGORY_AUDIO_DECODER, MFT_ENUM_FLAG_ALL, &wanted, std::ptr::null(), &mut found, &mut count).is_err() || found.is_null() {
            return false;
        }
        // Each of them has to be given back, and the list as well.
        (0..count as usize).for_each(|i| drop(IUnknown::from_raw(*found.add(i))));
        CoTaskMemFree(Some(found as *const c_void));
    }
    count > 0
}

// ---- what a film is read from ----

/// A piece that the player wants to have. It is told through `result` when it is there.
struct Wish {
    /// Address of its buffer.
    to: usize,
    count: usize,
    at: u64,
    /// Belongs to this wish. Whoever drops one without another gives it back.
    result: IMFAsyncResult,
    /// Those who wished for it do not want it any more after this is over.
    round: Arc<Round>,
}

// The result may be told from any thread.
unsafe impl Send for Wish {}

/// A [`Source`] in the shape that Windows wants.
#[implement(IMFByteStream)]
struct Bytes {
    source: Arc<dyn Source>,
    rounds: Arc<Rounds>,
    position: Arc<AtomicU64>,
    wishes: Sender<Wish>,
    /// How much was read for the wishes that have come true.
    counts: Arc<Mutex<HashMap<usize, u32>>>,
}

/// All that is read until the player goes somewhere else and forgets what it wanted before.
#[derive(Default)]
struct Round {
    /// Nobody writes into a buffer of the player any more after this is true.
    is_over: AtomicBool,
    writing: Mutex<()>,
}

impl Round {
    fn stop(&self) {
        self.is_over.store(true, Ordering::Release);
        // Whoever is in the middle of it has finished then.
        drop(lock(&self.writing));
    }

    /// Reads into memory of our own first. The player may take its buffer back while this waits.
    fn read(&self, source: &dyn Source, to: *mut u8, count: usize, at: u64) -> io::Result<u32> {
        if self.is_over.load(Ordering::Acquire) {
            return Err(stopped());
        }
        let mut data = empty(count).ok_or(io::ErrorKind::OutOfMemory)?;
        let n = source.read_at(&mut data, at, &self.is_over)?.min(count);
        let _writing = lock(&self.writing);
        if self.is_over.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if n > 0 {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), to, n) };
        }
        Ok(n as u32)
    }
}

/// The round that goes on at the moment, and whether another one may follow.
#[derive(Default)]
struct Rounds(Mutex<(Arc<Round>, bool)>);

impl Rounds {
    /// `None` after the end.
    fn now(&self) -> Option<Arc<Round>> {
        let state = lock(&self.0);
        (!state.1).then(|| state.0.clone())
    }

    /// Whatever somebody is still waiting for is not wanted any more. New wishes are.
    fn renew(&self) {
        let mut state = lock(&self.0);
        if !state.1 {
            std::mem::take(&mut state.0).stop();
        }
    }

    fn end(&self) {
        let mut state = lock(&self.0);
        state.1 = true;
        state.0.stop();
    }
}

/// So many zeros, if there is enough memory.
fn empty(count: usize) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(count).ok()?;
    data.resize(count, 0);
    Some(data)
}

impl Bytes {
    fn start(source: Arc<dyn Source>, rounds: Arc<Rounds>) -> IMFByteStream {
        let (wishes, inbox) = channel::<Wish>();
        let counts = Arc::<Mutex<HashMap<usize, u32>>>::default();
        let position = Arc::<AtomicU64>::default();
        let (from, place, done) = (source.clone(), position.clone(), counts.clone());
        // Ends together with the stream. Everybody hears of his wish once, whatever has become of it.
        std::thread::spawn(move || {
            for Wish { to, count, at, result, round } in inbox {
                let read = round.read(&*from, to as *mut u8, count, at);
                if let Some(n) = read.as_ref().ok().filter(|n| (**n as usize) < count) {
                    // Nobody knew that the end would come so soon.
                    let (expected, there) = (at.saturating_add(count as u64), at.saturating_add(*n as u64));
                    let _ = place.compare_exchange(expected, there, Ordering::SeqCst, Ordering::SeqCst);
                }
                let is_cancelled = read.is_err() && round.is_over.load(Ordering::Acquire);
                let status = if read.is_ok() { S_OK } else if is_cancelled { E_ABORT } else { E_FAIL };
                lock(&done).insert(result.as_raw() as usize, read.unwrap_or(0));
                unsafe {
                    let _ = result.SetStatus(status);
                    if let Ok(platform) = platform() {
                        let _ = (platform.call_back)(result.as_raw());
                    }
                }
            }
        });
        Bytes { source, rounds, position, wishes, counts }.into()
    }

    /// Goes on by up to `count` bytes, and returns where it was before.
    fn advance(&self, count: u32) -> u64 {
        let size = self.source.size();
        let next = |at: u64| {
            let end = at.saturating_add(count as u64);
            Some(size.map_or(end, |size| end.min(size.max(at))))
        };
        self.position.try_update(Ordering::SeqCst, Ordering::SeqCst, next).unwrap_or_else(|at| at)
    }
}

impl IMFByteStream_Impl for Bytes_Impl {
    fn GetCapabilities(&self) -> Result<u32> {
        Ok(MFBYTESTREAM_IS_READABLE | MFBYTESTREAM_IS_SEEKABLE | MFBYTESTREAM_DOES_NOT_USE_NETWORK)
    }

    fn GetLength(&self) -> Result<u64> {
        self.source.size().ok_or(MF_E_BYTESTREAM_UNKNOWN_LENGTH.into())
    }

    fn SetLength(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetCurrentPosition(&self) -> Result<u64> {
        Ok(self.position.load(Ordering::SeqCst))
    }

    fn SetCurrentPosition(&self, at: u64) -> Result<()> {
        self.position.store(at, Ordering::SeqCst);
        Ok(())
    }

    fn IsEndOfStream(&self) -> Result<BOOL> {
        Ok(self.source.size().is_some_and(|size| self.position.load(Ordering::SeqCst) >= size).into())
    }

    fn Read(&self, to: *mut u8, count: u32, done: *mut u32) -> Result<()> {
        if to.is_null() && count > 0 {
            return Err(E_POINTER.into());
        }
        let round = self.rounds.now().ok_or(E_ABORT)?;
        let at = self.position.load(Ordering::SeqCst);
        let n = round.read(&*self.source, to, count as usize, at).map_err(|_| E_FAIL)?;
        self.position.store(at.saturating_add(n as u64), Ordering::SeqCst);
        if !done.is_null() {
            unsafe { *done = n };
        }
        Ok(())
    }

    fn BeginRead(&self, to: *mut u8, count: u32, callback: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        if to.is_null() && count > 0 {
            return Err(E_POINTER.into());
        }
        let round = self.rounds.now().ok_or(E_ABORT)?;
        let (callback, state) = (callback.as_ref().map(Interface::as_raw), state.as_ref().map(Interface::as_raw));
        let (nothing, mut result) = (std::ptr::null_mut(), std::ptr::null_mut());
        let result = unsafe {
            (platform()?.new_result)(nothing, callback.unwrap_or(nothing), state.unwrap_or(nothing), &mut result).ok()?;
            IMFAsyncResult::from_raw(result)
        };
        let at = self.advance(count);
        self.wishes.send(Wish { to: to as usize, count: count as usize, at, result, round }).map_err(|_| E_FAIL.into())
    }

    fn EndRead(&self, result: Ref<IMFAsyncResult>) -> Result<u32> {
        let result = result.ok()?;
        let count = lock(&self.counts).remove(&(result.as_raw() as usize)).unwrap_or(0);
        unsafe { result.GetStatus()? };
        Ok(count)
    }

    fn Write(&self, _: *const u8, _: u32) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn BeginWrite(&self, _: *const u8, _: u32, _: Ref<IMFAsyncCallback>, _: Ref<IUnknown>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EndWrite(&self, _: Ref<IMFAsyncResult>) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn Seek(&self, origin: MFBYTESTREAM_SEEK_ORIGIN, offset: i64, flags: u32) -> Result<u64> {
        if flags & MFBYTESTREAM_SEEK_FLAG_CANCEL_PENDING_IO != 0 {
            self.rounds.renew();
        }
        let from = if origin == msoBegin { 0 } else { self.position.load(Ordering::SeqCst) };
        let at = from.saturating_add_signed(offset);
        self.position.store(at, Ordering::SeqCst);
        Ok(at)
    }

    fn Flush(&self) -> Result<()> {
        Ok(())
    }

    /// Whoever is waiting for something hears that it will not come.
    fn Close(&self) -> Result<()> {
        self.rounds.end();
        Ok(())
    }
}

// ---- what it says while it is running ----

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// It is known what there is in the film.
    Loaded,
    /// The first picture is there.
    Shown,
    /// It goes on, has to wait, or is in another place now. Only that the window has to know.
    Moved,
    Ended,
    /// Nothing can be played, or not all of it.
    Failed(HRESULT),
    /// The graphics card has been taken away, or it does not go where it was sent. Another beginning helps.
    Lost,
}

/// Where a player goes. It cannot be sent to another place before it has arrived, so that has to wait.
#[derive(Default)]
struct Course(Cell<Option<f64>>);

impl Course {
    /// Where it is sent as soon as it has arrived.
    fn next(&self) -> Option<f64> {
        self.0.get()
    }

    /// Only the last place counts. False if the player does not want to go there.
    fn go(&self, time: f64, is_seeking: bool, send: impl FnOnce(f64) -> Result<()>) -> bool {
        if is_seeking {
            self.0.set(Some(time));
            return true;
        }
        // It may have arrived without anybody having noticed. What was to come after that is out of date.
        self.0.set(None);
        send(time).is_ok()
    }

    /// Says the same after it has arrived somewhere. The place is not forgotten if the player does not want to go there.
    fn go_on(&self, is_seeking: bool, send: impl FnOnce(f64) -> Result<()>) -> bool {
        let Some(next) = self.0.get().filter(|_| !is_seeking) else { return true };
        let is_sent = send(next).is_ok();
        if is_sent {
            self.0.set(None);
        }
        is_sent
    }
}

struct Inbox {
    events: Mutex<Vec<Event>>,
    waker: Waker,
}

#[implement(IMFMediaEngineNotify)]
struct Notify(Arc<Inbox>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, first: usize, second: u32) -> Result<()> {
        let event = match MF_MEDIA_ENGINE_EVENT(event as i32) {
            MF_MEDIA_ENGINE_EVENT_NOTIFYSTABLESTATE => return unsafe { SetEvent(HANDLE(first as Raw)) },
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => Event::Loaded,
            MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY => Event::Shown,
            MF_MEDIA_ENGINE_EVENT_ENDED => Event::Ended,
            MF_MEDIA_ENGINE_EVENT_ERROR | MF_MEDIA_ENGINE_EVENT_STREAMRENDERINGERROR => Event::Failed(HRESULT(second as i32)),
            MF_MEDIA_ENGINE_EVENT_RESOURCELOST => Event::Lost,
            MF_MEDIA_ENGINE_EVENT_PLAYING
            | MF_MEDIA_ENGINE_EVENT_PAUSE
            | MF_MEDIA_ENGINE_EVENT_WAITING
            | MF_MEDIA_ENGINE_EVENT_CANPLAY
            | MF_MEDIA_ENGINE_EVENT_SEEKED
            | MF_MEDIA_ENGINE_EVENT_FORMATCHANGE
            | MF_MEDIA_ENGINE_EVENT_BUFFERINGSTARTED
            | MF_MEDIA_ENGINE_EVENT_BUFFERINGENDED
            | MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE => Event::Moved,
            _ => return Ok(()),
        };
        lock(&self.0.events).push(event);
        self.0.waker.wake();
        Ok(())
    }
}

// ---- the graphics card ----

/// Films have a device of their own: other threads work with it, and the one that draws the window does not expect that.
struct Graphics {
    device: ID3D11Device,
    manager: IMFDXGIDeviceManager,
}

thread_local! {
    static GRAPHICS: RefCell<Option<Rc<Graphics>>> = const { RefCell::new(None) };
}

impl Graphics {
    fn new() -> Result<Graphics> {
        let platform = platform()?;
        unsafe {
            let (mut device, flags) = (None, D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT);
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut device), None, None)?;
            let device: ID3D11Device = device.ok_or(E_FAIL)?;
            let _ = device.cast::<ID3D10Multithread>()?.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, std::ptr::null_mut());
            (platform.new_manager)(&mut token, &mut manager).ok()?;
            let manager = IMFDXGIDeviceManager::from_raw(manager);
            manager.ResetDevice(&device, token)?;
            Ok(Graphics { device, manager })
        }
    }

    /// The same one for one film after the other. `None` on computers whose graphics card knows nothing about films.
    fn shared() -> Option<Rc<Graphics>> {
        GRAPHICS.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_ref().is_some_and(|g| unsafe { g.device.GetDeviceRemovedReason() }.is_err()) {
                *slot = None;
            }
            if slot.is_none() {
                *slot = Graphics::new().ok().map(Rc::new);
            }
            slot.clone()
        })
    }
}

/// Has to be called before the program ends.
pub fn shutdown() {
    GRAPHICS.with(|cell| *cell.borrow_mut() = None);
}

// ---- the film itself ----

/// Pictures that are fetched one by one, where they cannot come into the window by themselves.
#[derive(Default)]
struct Fetched {
    time: Option<i64>,
    pixels: Option<Pixels>,
    image: Option<Image>,
    /// The next picture goes there again if it is as large as the last one.
    surfaces: Option<Surfaces>,
}

/// On the graphics card: what the player draws onto, and what the computer can read from.
struct Surfaces {
    size: (u32, u32),
    picture: ID3D11Texture2D,
    /// Fills `picture` with a color.
    paint: ID3D11RenderTargetView,
    copy: ID3D11Texture2D,
}

/// More bytes than any film needs for a picture, but some files say that theirs are larger.
const LARGEST_PICTURE: u64 = 512 << 20;

/// No film has more tracks that anybody would look at.
const MOST_TRACKS: u32 = 64;

/// A picture that has to come while the film stands still. See [`Film::expect_picture`].
#[derive(Clone, Copy)]
struct Expected {
    /// Where the film was sent, and how long a picture stays there.
    place: f64,
    frame: f64,
    /// Since when it is there.
    since: Option<Instant>,
    is_reminded: bool,
    /// The reminder has led to a picture that belongs there.
    has_come: bool,
    /// How often it may still be sent there again.
    tries: u8,
}

/// A picture that has not come so long after its film has arrived was forgotten.
const FORGOTTEN: Duration = Duration::from_millis(60);

/// See [`Film::ask_before_going`].
type Gate = Box<dyn Fn(&AtomicBool) -> bool>;

pub struct Film {
    engine: IMFMediaEngineEx,
    inbox: Arc<Inbox>,
    rounds: Arc<Rounds>,
    graphics: Option<Rc<Graphics>>,
    /// The pictures come into the window by themselves, through this swap chain.
    chain: Cell<Option<HANDLE>>,
    is_by_itself: Cell<bool>,
    /// The canvas that did not want to show them. Another one may do so.
    refused_by: Cell<Option<u64>>,
    /// It is known what there is in it. Before that, the player says yes to every question, and forgets what it is told.
    is_loaded: Cell<bool>,
    key: u64,
    /// How many pixels it was told to fill.
    size: Cell<(u32, u32)>,
    fetched: RefCell<Fetched>,
    /// See [`Film::nudge`].
    speck: RefCell<Option<ID3D11Texture2D>>,
    course: Course,
    /// See [`Film::ask_before_going`].
    gate: OnceCell<Gate>,
    /// When the last picture comes, as soon as it was there. Without sound, Windows sometimes says that a film is over while
    /// its clock is still a few pictures behind.
    last: Cell<Option<f64>>,
    /// Somebody has sent it to another place since it was over for the last time.
    is_sent: Cell<bool>,
    expected: Cell<Option<Expected>>,
    /// Since when it is on its way to the next picture. It must not be sent elsewhere before that is over, or it steps on from there.
    step: Cell<Option<Instant>>,
    /// Somebody looks at single pictures. At the last one of all, Windows says that the film is over, but he is still looking at it.
    is_looked_at: Cell<bool>,
}

const BLACK: MFARGB = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };

impl Film {
    /// `name` tells what kind of file it is. Begins after `from` seconds, and only when it is told to.
    pub fn open(source: Arc<dyn Source>, name: &str, from: f64, waker: Waker) -> Result<Film> {
        Film::with(Graphics::shared(), source, name, from, waker)
    }

    fn with(graphics: Option<Rc<Graphics>>, source: Arc<dyn Source>, name: &str, from: f64, waker: Waker) -> Result<Film> {
        static KEYS: AtomicU64 = AtomicU64::new(1);
        let platform = platform()?;
        let inbox = Arc::new(Inbox { events: Mutex::default(), waker });
        unsafe {
            let mut attributes = std::ptr::null_mut();
            (platform.new_attributes)(&mut attributes, 3).ok()?;
            let attributes = IMFAttributes::from_raw(attributes);
            let notify: IMFMediaEngineNotify = Notify(inbox.clone()).into();
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attributes.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
            if let Some(graphics) = &graphics {
                attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &graphics.manager)?;
            }
            let maker: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine: IMFMediaEngineEx = maker.CreateInstance(0, &attributes)?.cast()?;
            let film = Film {
                is_by_itself: Cell::new(graphics.is_some() && engine.EnableWindowlessSwapchainMode(true).is_ok()),
                engine,
                inbox,
                rounds: Arc::default(),
                graphics,
                chain: Cell::new(None),
                refused_by: Cell::new(None),
                is_loaded: Cell::new(false),
                key: KEYS.fetch_add(1, Ordering::Relaxed),
                size: Cell::default(),
                fetched: RefCell::default(),
                speck: RefCell::default(),
                course: Course::default(),
                gate: OnceCell::new(),
                last: Cell::new(None),
                is_sent: Cell::new(false),
                expected: Cell::new(None),
                step: Cell::new(None),
                is_looked_at: Cell::new(false),
            };
            film.engine.SetSourceFromByteStream(&Bytes::start(source, film.rounds.clone()), &BSTR::from(name))?;
            if from > 0.0 {
                film.engine.SetCurrentTime(from)?;
            }
            Ok(film)
        }
    }

    /// What has happened since the last time.
    pub fn events(&self) -> Vec<Event> {
        let mut events = std::mem::take(&mut *lock(&self.inbox.events));
        if events.contains(&Event::Loaded) {
            self.is_loaded.set(true);
        }
        // The news of the end may come when somebody has just sent it elsewhere. It is not at the end any more then.
        if self.is_sent.get() && (self.course.next().is_some() || self.is_seeking() || !self.is_at_end()) {
            events.retain(|event| *event != Event::Ended);
        }
        if self.is_looked_at.get() {
            events.retain(|event| *event != Event::Ended);
        }
        if events.contains(&Event::Ended) {
            self.is_sent.set(false);
            // In units of 100 nanoseconds, and before zero if there has not been any.
            self.last.set(self.tick().map(|time| time as f64 / 1e7));
        }
        // Whether or not a step has led to a picture, it is over by now.
        self.step.set(self.step.get().filter(|since| since.elapsed() < FORGOTTEN));
        if !self.course.go_on(self.is_seeking(), |time| self.send(time)) {
            events.push(Event::Lost);
        }
        self.look_for_picture();
        events
    }

    pub fn play(&self) {
        if self.is_looked_at.take() && self.is_at_end() {
            // It would begin again from the beginning, and nobody has heard that it is over.
            lock(&self.inbox.events).push(Event::Ended);
            return self.inbox.waker.wake();
        }
        if self.is_paused() {
            self.nudge();
        }
        let _ = unsafe { self.engine.Play() };
    }

    pub fn pause(&self) {
        let _ = unsafe { self.engine.Pause() };
    }

    pub fn is_paused(&self) -> bool {
        unsafe { self.engine.IsPaused() }.as_bool()
    }

    pub fn is_seeking(&self) -> bool {
        self.step.get().is_some() || unsafe { self.engine.IsSeeking() }.as_bool()
    }

    fn is_at_end(&self) -> bool {
        unsafe { self.engine.IsEnded() }.as_bool()
    }

    /// There is not enough of the film to go on.
    pub fn is_waiting(&self) -> bool {
        self.is_seeking() || unsafe { self.engine.GetReadyState() } < MF_MEDIA_ENGINE_READY_HAVE_FUTURE_DATA.0 as u16
    }

    /// In seconds, or where it is on its way to.
    pub fn time(&self) -> f64 {
        self.course.next().unwrap_or_else(|| unsafe { self.engine.GetCurrentTime() }.max(self.last.get().unwrap_or(0.0)))
    }

    /// Whoever pulls the mouse along the film wants to go to many places in a moment. It goes to the last one of them. False if
    /// it does not go anywhere any more.
    pub fn seek(&self, time: f64) -> bool {
        self.expected.set(None);
        self.is_looked_at.set(false);
        self.course.go(time, self.is_seeking(), |time| self.send(time))
    }

    /// Makes sure that the picture at the place it was just sent to can be seen there, as long as the film stands still. About one time in
    /// ten, Windows arrives and leaves the old one where it is. `frame` is how long a picture stays, in seconds.
    pub fn expect_picture(&self, frame: f64) {
        if self.is_paused() && self.has_pictures() {
            self.expected.set(Some(Expected { place: self.time(), frame, since: None, is_reminded: false, has_come: false, tries: 2 }));
            self.is_looked_at.set(true);
        }
    }

    /// Windows says once that there is a new picture. If it never does, the next step leads to the picture that it has forgotten, and the
    /// clock stays where it is.
    fn look_for_picture(&self) {
        let Some(expected) = self.expected.get().filter(|_| self.is_paused()) else { return self.expected.set(None) };
        if self.is_seeking() || self.course.next().is_some() {
            return;
        }
        if expected.is_reminded {
            self.expected.set(None);
            // Nothing comes after the last picture. The clock goes on to the end of the film then, but it can still be seen.
            if expected.has_come && self.duration().is_some_and(|end| expected.place + expected.frame * 1.25 > end) {
                return;
            }
            // The picture may have come at the same moment, or the old one was the right one. Then the step has led too far.
            if (self.time() - expected.place).abs() > expected.frame / 4.0 && self.send(expected.place).is_ok() && expected.tries > 0 {
                self.expected.set(Some(Expected { since: None, is_reminded: false, has_come: false, tries: expected.tries - 1, ..expected }));
            }
            return;
        }
        self.tick();
        // It may have come right now.
        if self.expected.get().is_none() {
            return;
        }
        let since = expected.since.unwrap_or_else(Instant::now);
        let is_reminded = since.elapsed() >= FORGOTTEN && unsafe { self.engine.FrameStep(true) }.is_ok();
        if is_reminded {
            self.step.set(Some(Instant::now()));
        }
        self.expected.set(Some(Expected { since: Some(since), is_reminded, ..expected }));
    }

    /// Hears of every answer to the question for a new picture. The old one may still be told on the way.
    fn notice_picture(&self, time: Option<i64>) {
        let Some(time) = time.filter(|time| *time >= 0) else { return };
        let is_step = self.step.take().is_some();
        let Some(expected) = self.expected.get() else { return };
        let belongs_there = (time as f64 / 1e7 - expected.place).abs() < expected.frame / 2.0;
        if is_step || expected.is_reminded {
            return self.expected.set(Some(Expected { has_come: expected.has_come || is_step && belongs_there, ..expected }));
        }
        // It is told together with the place that somebody was sent to. Only the first picture of all may come later than that.
        let is_first = expected.place < expected.frame && !self.is_seeking() && self.course.next().is_none();
        if is_first || belongs_there {
            self.expected.set(None);
        }
    }

    /// From now on, `gate` is asked right before it is really sent to another place, which may be long after somebody wanted
    /// that. It gets the switch that stops those who read until then, and says whether the film can still go there.
    pub fn ask_before_going(&self, gate: impl Fn(&AtomicBool) -> bool + 'static) {
        let _ = self.gate.set(Box::new(gate));
    }

    fn send(&self, time: f64) -> Result<()> {
        #[cfg(test)]
        if tests::STUBBORN.get() == Some(self.key) {
            return Err(windows::Win32::Foundation::E_FAIL.into());
        }
        if let Some(gate) = self.gate.get() {
            let round = self.rounds.now().ok_or(E_ABORT)?;
            if !gate(&round.is_over) {
                return Err(E_FAIL.into());
            }
        }
        unsafe { self.engine.SetCurrentTime(time)? };
        self.last.set(None);
        self.is_sent.set(true);
        Ok(())
    }

    pub fn duration(&self) -> Option<f64> {
        Some(unsafe { self.engine.GetDuration() }).filter(|d| d.is_finite() && *d > 0.0)
    }

    pub fn set_volume(&self, volume: f32, is_muted: bool) {
        unsafe {
            let _ = self.engine.SetVolume(volume.clamp(0.0, 1.0) as f64);
            let _ = self.engine.SetMuted(is_muted);
        }
    }

    pub fn set_speed(&self, speed: f64) {
        unsafe {
            // The default one counts after the next start.
            let _ = self.engine.SetDefaultPlaybackRate(speed);
            let _ = self.engine.SetPlaybackRate(speed);
        }
    }

    /// Whether Windows really plays it that fast. It takes every speed that it is told, but FLAC files never get faster.
    pub fn keeps_up_with(&self, speed: f64) -> bool {
        !self.is_loaded.get() || unsafe { self.engine.IsPlaybackRateSupported(speed) }.as_bool()
    }

    pub fn has_sound(&self) -> bool {
        self.is_loaded.get() && unsafe { self.engine.HasAudio() }.as_bool()
    }

    pub fn has_pictures(&self) -> bool {
        self.is_loaded.get() && unsafe { self.engine.HasVideo() }.as_bool()
    }

    /// What Windows says about its tracks. Their files know more than that, but there are many kinds of those.
    pub fn tracks(&self) -> Vec<Track> {
        let count = if self.is_loaded.get() { unsafe { self.engine.GetNumberOfStreams() }.unwrap_or(0) } else { 0 };
        (0..count.min(MOST_TRACKS)).filter_map(|number| self.track(number)).collect()
    }

    fn id(&self, number: u32, name: &GUID) -> Option<u128> {
        // Only then there is a place where it leads to.
        let value = unsafe { self.engine.GetStreamAttribute(number, name) }.ok().filter(|value| value.vt() == VT_CLSID)?;
        unsafe { value.Anonymous.Anonymous.Anonymous.puuid.as_ref() }.map(GUID::to_u128)
    }

    fn track(&self, number: u32) -> Option<Track> {
        let get = |name: &GUID| unsafe { self.engine.GetStreamAttribute(number, name) }.ok();
        let whole = |name: &GUID| u32::try_from(&get(name)?).ok().filter(|n| *n > 0);
        // Two numbers in one.
        let pair = |name: &GUID| {
            let both = u64::try_from(&get(name)?).ok()?;
            Some(((both >> 32) as u32, both as u32)).filter(|(a, b)| *a > 0 && *b > 0)
        };
        let id = |name: &GUID| self.id(number, name);
        let kind = match id(&MF_MT_MAJOR_TYPE)? {
            major if major == MFMediaType_Video.to_u128() => Kind::Video,
            major if major == MFMediaType_Audio.to_u128() => Kind::Sound,
            _ => return None,
        };
        let size = pair(&MF_MT_FRAME_SIZE);
        let language = get(&MF_SD_LANGUAGE).and_then(|value| BSTR::try_from(&value).ok());
        Some(Track {
            kind,
            codec: id(&MF_MT_SUBTYPE).map(|id| filminfo::by_windows(kind, id)).unwrap_or_default(),
            size,
            shown: size.zip(pair(&MF_MT_PIXEL_ASPECT_RATIO)).and_then(|(size, (across, down))| filminfo::stretched(size, across as u64, down as u64)),
            rate: pair(&MF_MT_FRAME_RATE).map(|(count, time)| count as f64 / time as f64),
            channels: whole(&MF_MT_AUDIO_NUM_CHANNELS),
            samples: whole(&MF_MT_AUDIO_SAMPLES_PER_SECOND),
            bitrate: whole(&MF_MT_AVG_BITRATE).map(u64::from).or_else(|| Some(whole(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)? as u64 * 8)),
            language: language.map(|text| text.display().to_string()).unwrap_or_default(),
            is_default: true,
            ..Default::default()
        })
    }

    /// The numbers of its tracks with sound, as Windows counts all of them.
    fn numbers_of_sounds(&self) -> Vec<u32> {
        let is_sound = |number: &u32| self.track(*number).is_some_and(|track| track.kind == Kind::Sound);
        let count = if self.is_loaded.get() { unsafe { self.engine.GetNumberOfStreams() }.unwrap_or(0) } else { 0 };
        (0..count.min(MOST_TRACKS)).filter(is_sound).collect()
    }

    /// Its tracks with sound, and whether Windows can play each of them.
    pub fn sounds(&self) -> Vec<(Track, bool)> {
        let tell = |number: &u32| {
            let track = self.track(*number)?;
            let is_known = self.id(*number, &MF_MT_SUBTYPE).is_some_and(|kind| is_playable(&track.codec, GUID::from_u128(kind)));
            Some((track, is_known))
        };
        self.numbers_of_sounds().iter().filter_map(tell).collect()
    }

    /// Which of [`Film::sounds`] can be heard.
    pub fn sound(&self) -> Option<usize> {
        self.numbers_of_sounds().iter().position(|number| unsafe { self.engine.GetStreamSelection(*number) }.is_ok_and(|is_on| is_on.as_bool()))
    }

    /// Lets another one of [`Film::sounds`] be heard, right where the film is. False if that is not possible.
    pub fn choose_sound(&self, at: usize) -> bool {
        let numbers = self.numbers_of_sounds();
        let Some(wanted) = numbers.get(at) else { return false };
        let is_told = numbers.iter().all(|number| unsafe { self.engine.SetStreamSelection(*number, number == wanted) }.is_ok());
        is_told && unsafe { self.engine.ApplyStreamSelections() }.is_ok()
    }

    /// How large the pictures are meant to be. Those of some films are stored narrower than that.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        let (mut w, mut h, mut across, mut down) = (0, 0, 0, 0);
        unsafe {
            self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)).ok()?;
            let _ = self.engine.GetVideoAspectRatio(Some(&mut across), Some(&mut down));
        }
        if w == 0 || h == 0 {
            return None;
        }
        if across > 0 && down > 0 {
            let wide = (h as u64 * across as u64 + down as u64 / 2) / down as u64;
            if wide.abs_diff(w as u64) > 1 && wide < 100_000 {
                return Some((wide as u32, h));
            }
        }
        Some((w, h))
    }

    /// Tells the player how much room there is. Its pictures only come when it knows.
    pub fn prepare(&self, c: &Canvas, area: Rect) {
        if self.is_seeking() {
            self.nudge();
        }
        let size = c.pixels_in(area);
        if self.is_by_itself.get() && self.size.get() != size && size.0 > 0 && size.1 > 0 && self.has_pictures() {
            let area = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
            if unsafe { self.engine.UpdateVideoStream(None, Some(&area), Some(&BLACK)) }.is_ok() {
                self.size.set(size);
            }
        }
    }

    /// Shows the film in a part of the window, behind what is drawn in this frame, and black around it. False if there is
    /// nothing to be seen yet.
    pub fn show(&self, c: &Canvas, area: Rect) -> bool {
        if self.refused_by.get().is_some_and(|refused_by| refused_by != c.generation()) {
            // The graphics card has been started again since then.
            self.refused_by.set(None);
            self.is_by_itself.set(true);
        }
        self.prepare(c, area);
        if !self.is_by_itself.get() {
            return self.draw(c, area);
        }
        if self.chain.get().is_none() {
            let handle = unsafe { self.engine.GetVideoSwapchainHandle() };
            self.chain.set(handle.ok().filter(|h| !h.is_invalid()));
        }
        let Some(chain) = self.chain.get() else { return false };
        if c.film(self.key, chain, area).is_err() {
            // Then they have to be fetched, beginning with this one.
            self.is_by_itself.set(false);
            self.refused_by.set(Some(c.generation()));
            return self.draw(c, area);
        }
        true
    }

    /// The slow way: every picture goes through the memory of the computer.
    fn draw(&self, c: &Canvas, area: Rect) -> bool {
        let fetched = &mut *self.fetched.borrow_mut();
        // The same time comes again until there is another picture.
        let time = unsafe { self.engine.OnVideoStreamTick() }.ok();
        self.notice_picture(time);
        if time.is_some() && time != fetched.time {
            let (width, height) = c.pixels_in(area);
            // The memory of the last one is used again. What is seen of it lies on the graphics card.
            let old = fetched.pixels.take().map(|pixels| pixels.data).unwrap_or_default();
            if let Ok(pixels) = self.picture_within(width.max(1), height.max(1), old, &mut fetched.surfaces) {
                (fetched.time, fetched.image, fetched.pixels) = (time, c.upload(&pixels), Some(pixels));
            }
        }
        if let (Some(pixels), true) = (&fetched.pixels, fetched.image.as_ref().is_none_or(|i| !c.owns(i))) {
            fetched.image = c.upload(pixels);
        }
        let Some(image) = &fetched.image else { return false };
        let zoom = (area.w / image.width).min(area.h / image.height);
        c.fill(area, 0.0, Color::BLACK);
        c.image(image, area.center(image.width * zoom, image.height * zoom), 1.0);
        true
    }

    /// Asks for the time of the picture that is there now, for others than [`Film::draw`]. The answer only comes once for each picture,
    /// so it has to hear from here that there is another one.
    fn tick(&self) -> Option<i64> {
        let time = unsafe { self.engine.OnVideoStreamTick() }.ok();
        // Before zero, there is nothing new.
        if time.is_some_and(|time| time >= 0) {
            self.fetched.borrow_mut().time = None;
        }
        self.notice_picture(time);
        time
    }

    /// Films of some kinds never arrive in another place while they stand still, and do not even begin after that, unless
    /// somebody asks for the picture there.
    fn nudge(&self) {
        const SIDE: u32 = 16;
        let Some(graphics) = &self.graphics else { return };
        let mut speck = self.speck.borrow_mut();
        if speck.is_none() {
            *speck = texture(&graphics.device, &target(SIDE, SIDE)).ok();
        }
        if let Some(speck) = &*speck {
            let area = RECT { left: 0, top: 0, right: SIDE as i32, bottom: SIDE as i32 };
            unsafe {
                self.tick();
                let _ = self.engine.TransferVideoFrame(speck, None, &area, Some(&BLACK));
            }
        }
    }

    /// Whether the window has to be drawn again soon, although nothing in it has changed: the pictures do not come into it by
    /// themselves, or it is on its way to another place.
    pub fn needs_frames(&self) -> bool {
        self.is_seeking() || self.expected.get().is_some() || !self.is_by_itself.get() && !self.is_paused()
    }

    /// The picture that can be seen at the moment.
    pub fn picture(&self) -> Result<Pixels> {
        self.tick();
        self.picture_within(u32::MAX, u32::MAX, Vec::new(), &mut None)
    }

    /// `data` is memory that nobody needs any more.
    fn picture_within(&self, most_wide: u32, most_high: u32, mut data: Vec<u8>, surfaces: &mut Option<Surfaces>) -> Result<Pixels> {
        let (w, h) = self.picture_size().ok_or(E_FAIL)?;
        let zoom = (most_wide as f64 / w as f64).min(most_high as f64 / h as f64).min(1.0);
        let (width, height) = (((w as f64 * zoom).round() as u32).max(1), ((h as f64 * zoom).round() as u32).max(1));
        let area = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        let count = bytes_of(width, height).ok_or(E_OUTOFMEMORY)?;
        data.try_reserve_exact(count.saturating_sub(data.len())).map_err(|_| E_OUTOFMEMORY)?;
        data.resize(count, 0);
        unsafe {
            match &self.graphics {
                Some(graphics) => self.copy_from_card(&graphics.device, &area, &mut data, surfaces)?,
                None => {
                    let bitmap = gfx::wic()?.CreateBitmap(width, height, &GUID_WICPixelFormat32bppBGR, WICBitmapCacheOnDemand)?;
                    self.engine.TransferVideoFrame(&bitmap, None, &area, Some(&BLACK))?;
                    bitmap.CopyPixels(std::ptr::null(), width * 4, &mut data)?;
                }
            }
        }
        for pixel in data.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        Ok(Pixels { width, height, data })
    }

    unsafe fn copy_from_card(&self, device: &ID3D11Device, area: &RECT, data: &mut [u8], surfaces: &mut Option<Surfaces>) -> Result<()> {
        let size = (area.right as u32, area.bottom as u32);
        if surfaces.as_ref().is_none_or(|s| s.size != size) {
            // First the old ones go, and then there is room for the new ones.
            *surfaces = None;
            let onto = target(size.0, size.1);
            let back = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..onto };
            let (picture, mut paint) = (texture(device, &onto)?, None);
            device.CreateRenderTargetView(&picture, None, Some(&mut paint))?;
            *surfaces = Some(Surfaces { size, picture, paint: paint.ok_or(E_FAIL)?, copy: texture(device, &back)? });
        }
        let Some(Surfaces { picture, paint, copy, .. }) = surfaces else { return Err(E_FAIL.into()) };
        let context = device.GetImmediateContext()?;
        // Without this, what comes out is now and then a picture of another film that is open at the same time.
        context.ClearRenderTargetView(&*paint, &[0.0, 0.0, 0.0, 1.0]);
        self.engine.TransferVideoFrame(&*picture, None, area, Some(&BLACK))?;
        context.CopyResource(&*copy, &*picture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&*copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let row = size.0 as usize * 4;
        for (y, line) in data.chunks_exact_mut(row).enumerate() {
            line.copy_from_slice(std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row));
        }
        context.Unmap(&*copy, 0);
        Ok(())
    }
}

/// How much memory such a picture takes. `None` if that is too much.
fn bytes_of(width: u32, height: u32) -> Option<usize> {
    (width as u64).checked_mul(height as u64)?.checked_mul(4).filter(|bytes| *bytes <= LARGEST_PICTURE).map(|bytes| bytes as usize)
}

/// Something that the player can draw a picture onto.
fn target(width: u32, height: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    }
}

fn texture(device: &ID3D11Device, how: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    unsafe { device.CreateTexture2D(how, None, Some(&mut texture))? };
    texture.ok_or(E_FAIL.into())
}

impl Drop for Film {
    fn drop(&mut self) {
        // First of all, so that nobody is waiting for more of the film.
        self.rounds.end();
        unsafe {
            let _ = self.engine.Shutdown();
            if let Some(chain) = self.chain.take() {
                let _ = CloseHandle(chain);
            }
        }
    }
}

#[cfg(all(test, debug_assertions))]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use crate::stream::MediaStream;

    /// Three seconds with sound, 96 × 64.
    pub static TINY: &[u8] = include_bytes!("../tests/tiny.mp4");

    /// So many seconds of a quiet tone, as a WAV file.
    pub fn tone(seconds: u32) -> Vec<u8> {
        const RATE: u32 = 44100;
        let samples: Vec<u8> = (0..RATE * seconds).map(|i| ((i as f32 * 0.06).sin() * 300.0) as i16).flat_map(i16::to_le_bytes).collect();
        let format = [&1u16.to_le_bytes()[..], &1u16.to_le_bytes(), &RATE.to_le_bytes(), &(RATE * 2).to_le_bytes(), &2u16.to_le_bytes(), &16u16.to_le_bytes()].concat();
        let size = |data: &[u8]| (data.len() as u32).to_le_bytes();
        let body = [&b"WAVEfmt "[..], &size(&format), &format, b"data", &size(&samples), &samples].concat();
        [&b"RIFF"[..], &size(&body), &body].concat()
    }

    /// Three seconds of silence as Monkey's Audio writes them. ffmpeg can only read these files.
    pub fn silent_ape() -> Vec<u8> {
        let numbers = |all: &[u32]| all.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<u8>>();
        let halves = |all: &[u16]| all.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<u8>>();
        // How long the parts are: this one, the next one, the list of frames, and the frames.
        let first = [&b"MAC "[..], &halves(&[3990, 0]), &numbers(&[52, 24, 4, 0, 16, 0, 0]), &[0; 16]].concat();
        // Packed normally, one frame that is not full, 16 bits, two channels.
        let second = [halves(&[2000, 0]), numbers(&[294_912, 3 * 44100, 1]), halves(&[16, 2]), numbers(&[44100])].concat();
        // Its only frame says that both channels are silent.
        [first, second, numbers(&[80]), numbers(&[0x8000_0000, 3, 0, 0]), vec![0; 16]].concat()
    }

    /// Windows has it, and it can be used from here. Some editions do not.
    pub fn ready() -> bool {
        let _ = unsafe { windows::Win32::System::Ole::OleInitialize(None) };
        is_there()
    }

    /// Waits until the film has said something, and returns all of what it has said until then.
    pub fn wait_for(film: &Film, what: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let (began, mut heard) = (Instant::now(), Vec::new());
        while !what(&heard) {
            assert!(began.elapsed() < Duration::from_secs(30), "only {heard:?}");
            std::thread::sleep(Duration::from_millis(5));
            // A window that draws them asks for the next one all the time. Without that, it stays where it is.
            if !film.is_by_itself.get() {
                let _ = unsafe { film.engine.OnVideoStreamTick() };
            } else if film.is_seeking() {
                film.nudge();
            }
            heard.extend(film.events());
        }
        heard
    }

    /// Whether it has told that it is over, and nobody has listened yet.
    pub fn has_told_the_end(film: &Film) -> bool {
        lock(&film.inbox.events).contains(&Event::Ended)
    }

    thread_local! {
        /// The film that does not go where it is sent.
        pub static STUBBORN: Cell<Option<u64>> = const { Cell::new(None) };
    }

    /// From now on, it stays where it is.
    pub fn break_down(film: &Film) {
        STUBBORN.set(Some(film.key));
    }

    /// Goes where it is sent, and gets there when somebody says so.
    #[derive(Default)]
    struct Player {
        is_seeking: Cell<bool>,
        is_broken: Cell<bool>,
        /// Where it was sent.
        places: RefCell<Vec<f64>>,
    }

    impl Player {
        fn send(&self, time: f64) -> Result<()> {
            if self.is_broken.get() {
                return Err(E_FAIL.into());
            }
            self.is_seeking.set(true);
            self.places.borrow_mut().push(time);
            Ok(())
        }

        fn arrive(&self) {
            assert!(self.is_seeking.replace(false));
        }
    }

    #[test]
    fn the_last_place_is_the_one_that_counts() {
        let (player, course) = (Player::default(), Course::default());
        let go = |time: f64| course.go(time, player.is_seeking.get(), |time| player.send(time));
        let hear = || course.go_on(player.is_seeking.get(), |time| player.send(time));
        // What somebody sees who looks at the clock, and where the player really is.
        let shown = || course.next().or(player.places.borrow().last().copied()).unwrap();
        assert!(go(1.0) && go(2.0) && go(3.0));
        assert_eq!((player.places.borrow().clone(), shown()), (vec![1.0], 3.0));
        // The news comes while it is still on its way.
        assert!(hear() && course.next() == Some(3.0));
        // It has arrived, and somebody goes elsewhere before anybody has heard of that.
        player.arrive();
        assert!(go(4.0));
        assert_eq!((player.places.borrow().clone(), course.next(), shown()), (vec![1.0, 4.0], None, 4.0));
        assert!(hear());
        player.arrive();
        assert!(hear());
        assert_eq!((player.places.borrow().clone(), shown()), (vec![1.0, 4.0], 4.0));
        // Nobody goes elsewhere, so it goes on to the last place.
        assert!(go(5.0) && go(6.0));
        player.arrive();
        assert!(hear());
        assert_eq!((player.places.borrow().clone(), course.next()), (vec![1.0, 4.0, 5.0, 6.0], None));

        // Nothing works any more. Whoever has asked for it hears of that, and where he wanted to go is still known.
        assert!(go(7.0));
        player.arrive();
        player.is_broken.set(true);
        assert!(!hear() && shown() == 7.0 && course.next() == Some(7.0));
        assert!(!go(8.0) && course.next().is_none());
    }

    /// As if the player had only got around to telling this now.
    pub fn tell_the_end(film: &Film) {
        lock(&film.inbox.events).push(Event::Ended);
    }

    fn colors(pixels: &Pixels) -> usize {
        pixels.data.as_chunks::<4>().0.iter().collect::<std::collections::HashSet<_>>().len()
    }

    #[test]
    fn a_film_is_played_out_of_memory() {
        if !ready() {
            return;
        }
        // The pictures come through the graphics card, or without its help.
        for graphics in [Graphics::shared(), None] {
            let is_fast = graphics.is_some();
            let film = Film::with(graphics, Arc::new(TINY.to_vec()), "tiny.mp4", 0.0, Waker::none()).unwrap();
            film.set_volume(0.0, true);
            film.play();
            wait_for(&film, |e| e.contains(&Event::Loaded));
            assert!(film.has_sound() && film.has_pictures());
            assert_eq!(film.picture_size(), Some((96, 64)));
            assert!((film.duration().unwrap() - 3.0).abs() < 0.2, "{:?}", film.duration());
            let c = Canvas::offscreen(192.0, 192.0, 1.0).unwrap();
            film.prepare(&c, c.whole());
            wait_for(&film, |_| film.time() > 0.3);
            let picture = film.picture().unwrap();
            assert_eq!((picture.width, picture.height), (96, 64), "{is_fast}");
            assert!(colors(&picture) > 50, "{is_fast}: {} colors", colors(&picture));

            // Into the middle of the window, and nothing but black around it.
            film.is_by_itself.set(false);
            c.begin(Color::CLEAR);
            let began = Instant::now();
            while !film.draw(&c, c.whole()) {
                assert!(began.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
            c.end(false).unwrap();
            let drawn = c.read_pixels().unwrap();
            assert_eq!((&drawn.data[..4], colors(&drawn.crop(0, 0, 192, 30))), (&[0, 0, 0, 255][..], 1));
            assert!(colors(&drawn.crop(0, 32, 192, 128)) > 50);

            film.pause();
            film.seek(1.0);
            // Only the last one counts.
            film.seek(1.5);
            film.seek(2.0);
            assert_eq!(film.time(), 2.0);
            wait_for(&film, |_| !film.is_seeking() && (film.time() - 2.0).abs() < 0.05);
            assert!(film.is_paused());
            film.set_speed(2.0);
            film.play();
            wait_for(&film, |e| e.contains(&Event::Ended));
        }
        shutdown();
        gfx::shutdown();
    }

    /// What it needs there may go away while it is still on its way to another place.
    #[test]
    fn a_film_asks_before_it_goes_on() {
        if !ready() {
            return;
        }
        let film = Film::open(Arc::new(TINY.to_vec()), "tiny.mp4", 0.0, Waker::none()).unwrap();
        film.set_volume(0.0, true);
        film.play();
        wait_for(&film, |e| e.contains(&Event::Loaded));
        film.pause();
        let asked = Rc::new(Cell::new(0));
        let count = asked.clone();
        film.ask_before_going(move |_| {
            count.set(count.get() + 1);
            count.get() == 1
        });
        assert!(film.seek(1.0) && asked.get() == 1);
        // It is refused when the film has arrived, or at once if that was so quick.
        if film.seek(2.0) {
            assert_eq!(asked.get(), 1);
            wait_for(&film, |e| e.contains(&Event::Lost));
            // Whoever begins again knows where.
            assert_eq!(film.time(), 2.0);
        }
        assert!(asked.get() >= 2 && !film.seek(0.5));
        drop(film);
        shutdown();
        gfx::shutdown();
    }

    /// Ours can be used from everywhere.
    struct Everywhere(IMFByteStream);

    unsafe impl Send for Everywhere {}
    unsafe impl Sync for Everywhere {}

    /// Notes how each wish has ended.
    #[implement(IMFAsyncCallback)]
    struct Heard {
        stream: Everywhere,
        all: Arc<Mutex<Vec<Result<u32>>>>,
    }

    impl IMFAsyncCallback_Impl for Heard_Impl {
        fn GetParameters(&self, _: *mut u32, _: *mut u32) -> Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Invoke(&self, result: Ref<IMFAsyncResult>) -> Result<()> {
            let count = unsafe { self.stream.0.EndRead(result.as_ref()) };
            lock(&self.all).push(count);
            Ok(())
        }
    }

    /// As the player asks for it, which may also be with an address that leads nowhere.
    fn wish(stream: &IMFByteStream, to: *mut u8, count: u32, heard: &IMFAsyncCallback) -> Result<()> {
        unsafe { (stream.vtable().BeginRead)(stream.as_raw(), to, count, heard.as_raw(), std::ptr::null_mut()).ok() }
    }

    fn read_now(stream: &IMFByteStream, to: *mut u8, count: u32, done: &mut u32) -> Result<()> {
        unsafe { (stream.vtable().Read)(stream.as_raw(), to, count, done).ok() }
    }

    /// Hands out what lies in front of `until`, and waits before everything else.
    struct Slow {
        until: AtomicU64,
        size: Option<u64>,
    }

    impl Source for Slow {
        fn size(&self) -> Option<u64> {
            self.size
        }

        fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
            while at + buffer.len() as u64 > self.until.load(Ordering::Acquire) {
                if stop.load(Ordering::Acquire) {
                    return Err(stopped());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let n = self.size.map_or(buffer.len(), |size| (size.saturating_sub(at) as usize).min(buffer.len()));
            buffer[..n].fill(at as u8 + 1);
            Ok(n)
        }
    }

    #[test]
    fn wishes_that_are_taken_back_do_not_come_true() {
        if !ready() {
            return;
        }
        let source = Arc::new(Slow { until: AtomicU64::new(100), size: Some(1000) });
        let stream = Bytes::start(source.clone(), Arc::default());
        let all = Arc::<Mutex<Vec<Result<u32>>>>::default();
        let heard: IMFAsyncCallback = Heard { stream: Everywhere(stream.clone()), all: all.clone() }.into();
        let hear = |count: usize| {
            let began = Instant::now();
            while lock(&all).len() < count {
                assert!(began.elapsed() < Duration::from_secs(10), "{:?}", lock(&all));
                std::thread::sleep(Duration::from_millis(2));
            }
            // Nobody hears of anything twice.
            std::thread::sleep(Duration::from_millis(60));
            let all: Vec<_> = lock(&all).drain(..).map(|r| r.map_err(|e| e.code())).collect();
            assert_eq!(all.len(), count);
            all
        };
        let mut buffers = [[0u8; 4]; 4];
        let places = buffers.each_mut().map(|b| b.as_mut_ptr());
        let cancel = MFBYTESTREAM_SEEK_FLAG_CANCEL_PENDING_IO;
        unsafe {
            // Without the flag, going somewhere else does not change anything about what was wanted before.
            stream.Seek(msoBegin, 200, 0).unwrap();
            wish(&stream, places[0], 4, &heard).unwrap();
            assert_eq!(stream.GetCurrentPosition().unwrap(), 204);
            assert_eq!(stream.Seek(msoBegin, 10, 0).unwrap(), 10);
            source.until.store(300, Ordering::Release);
            assert_eq!((hear(1), places[0].read()), (vec![Ok(4)], 201));

            // Two are taken back, and what is wanted from then on still comes, however often somebody goes somewhere else.
            stream.Seek(msoBegin, 400, 0).unwrap();
            wish(&stream, places[1], 4, &heard).unwrap();
            wish(&stream, places[2], 4, &heard).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            stream.Seek(msoBegin, 500, cancel).unwrap();
            assert_eq!(stream.Seek(msoBegin, 20, cancel).unwrap(), 20);
            wish(&stream, places[3], 4, &heard).unwrap();
            assert_eq!(hear(3), [Err(E_ABORT), Err(E_ABORT), Ok(4)]);
            source.until.store(1000, Ordering::Release);
            std::thread::sleep(Duration::from_millis(20));
            assert_eq!([places[1].read(), places[2].read(), places[3].read()], [0, 0, 21]);

            // After it was closed, nothing comes any more.
            source.until.store(600, Ordering::Release);
            stream.Seek(msoBegin, 700, 0).unwrap();
            wish(&stream, places[1], 4, &heard).unwrap();
            wish(&stream, places[2], 4, &heard).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            assert!(stream.Close().is_ok() && stream.Close().is_ok());
            source.until.store(1000, Ordering::Release);
            assert_eq!(hear(2), [Err(E_ABORT), Err(E_ABORT)]);
            assert_eq!([places[1].read(), places[2].read()], [0, 0]);
            assert_eq!(wish(&stream, places[1], 4, &heard).unwrap_err().code(), E_ABORT);
            assert!(read_now(&stream, places[1], 4, &mut 0).is_err() && lock(&all).is_empty());
        }
    }

    #[test]
    fn wishes_that_lead_nowhere_are_refused() {
        if !ready() {
            return;
        }
        let stream = Bytes::start(Arc::new(Slow { until: AtomicU64::new(u64::MAX), size: Some(10) }), Arc::default());
        let all = Arc::<Mutex<Vec<Result<u32>>>>::default();
        let heard: IMFAsyncCallback = Heard { stream: Everywhere(stream.clone()), all: all.clone() }.into();
        let (nowhere, mut buffer, mut count) = (std::ptr::null_mut(), [0u8; 8], 9);
        unsafe {
            assert_eq!(wish(&stream, nowhere, 4, &heard).unwrap_err().code(), E_POINTER);
            assert_eq!(read_now(&stream, nowhere, 4, &mut count).unwrap_err().code(), E_POINTER);
            // It has not moved for that, and nobody hears of it. To want nothing at all is no mistake.
            assert_eq!((stream.GetCurrentPosition().unwrap(), count), (0, 9));
            read_now(&stream, nowhere, 0, &mut count).unwrap();
            wish(&stream, nowhere, 0, &heard).unwrap();
            // Nothing lies behind the end, and before the beginning.
            wish(&stream, buffer.as_mut_ptr(), 8, &heard).unwrap();
            wish(&stream, buffer.as_mut_ptr(), 8, &heard).unwrap();
            assert!(stream.GetCurrentPosition().unwrap() == 10 && stream.IsEndOfStream().unwrap().as_bool());
            let began = Instant::now();
            while lock(&all).len() < 3 {
                assert!(began.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(2));
            }
            let all: Vec<u32> = lock(&all).drain(..).map(|r| r.unwrap()).collect();
            assert_eq!((count, all), (0, vec![0, 8, 2]));
            assert_eq!((stream.Seek(msoCurrent, -99, 0).unwrap(), stream.Seek(msoBegin, i64::MAX, 0).unwrap()), (0, i64::MAX as u64));
            stream.Seek(msoCurrent, i64::MAX, 0).unwrap();
            stream.Seek(msoCurrent, i64::MAX, 0).unwrap();
            assert_eq!(stream.GetCurrentPosition().unwrap(), u64::MAX);
        }
        // Pictures that would take all of the memory.
        assert_eq!((bytes_of(7680, 4320), bytes_of(65_536, 65_536), bytes_of(u32::MAX, u32::MAX)), (Some(132_710_400), None, None));
    }

    #[test]
    fn pictures_that_are_fetched_use_their_memory_again() {
        if !ready() {
            return;
        }
        let Some(graphics) = Graphics::shared() else { return };
        let film = Film::with(Some(graphics), Arc::new(TINY.to_vec()), "tiny.mp4", 0.0, Waker::none()).unwrap();
        film.set_volume(0.0, true);
        film.play();
        wait_for(&film, |e| e.contains(&Event::Loaded));
        let mut c = Canvas::offscreen(192.0, 128.0, 1.0).unwrap();
        film.prepare(&c, c.whole());
        wait_for(&film, |_| film.time() > 0.2);
        let kept = || film.fetched.borrow().surfaces.as_ref().map(|s| (s.size, s.picture.as_raw() as usize));
        let show = |c: &Canvas| {
            let (began, before) = (Instant::now(), film.fetched.borrow().time);
            while film.fetched.borrow().time == before {
                // It is so short that it may be over by now on a computer that has a lot to do.
                if film.duration().is_some_and(|end| film.time() >= end) {
                    film.seek(0.0);
                    film.play();
                }
                c.begin(Color::CLEAR);
                film.show(c, c.whole());
                c.end(false).unwrap();
                assert!(began.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // Such a canvas has no place for a film that comes by itself. The first picture is there in spite of that.
        show(&c);
        let first = kept().unwrap();
        assert!(!film.is_by_itself.get() && film.refused_by.get() == Some(c.generation()) && film.fetched.borrow().image.is_some());
        show(&c);
        assert_eq!((first.0, kept()), ((96, 64), Some(first)));
        // In a smaller window they are smaller.
        c = Canvas::offscreen(48.0, 32.0, 1.0).unwrap();
        show(&c);
        assert_eq!(kept().unwrap().0, (48, 32));
        // After the graphics card was started again, the fast way gets another chance.
        gfx::forget_device(None);
        c = Canvas::offscreen(48.0, 32.0, 1.0).unwrap();
        assert!(film.refused_by.get() != Some(c.generation()));
        show(&c);
        assert_eq!(film.refused_by.get(), Some(c.generation()));
        drop((film, c));
        shutdown();
        gfx::shutdown();
    }

    #[test]
    fn a_film_that_stands_still_shows_the_place_it_was_sent_to() {
        if !ready() {
            return;
        }
        // Such a canvas has no place for a film that comes by itself.
        let c = Canvas::offscreen(96.0, 64.0, 1.0).unwrap();
        // Says where the old picture has stayed.
        let stays_at = || {
            let film = Film::with(Graphics::shared(), Arc::new(TINY.to_vec()), "tiny.mp4", 0.0, Waker::none()).unwrap();
            film.set_volume(0.0, true);
            film.play();
            wait_for(&film, |e| e.contains(&Event::Loaded));
            film.pause();
            let shown = || film.fetched.borrow().pixels.as_ref().map(|p| p.data.clone());
            let show = || {
                c.begin(Color::CLEAR);
                film.show(&c, c.whole());
                c.end(false).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            };
            let began = Instant::now();
            while shown().is_none() {
                show();
                assert!(began.elapsed() < Duration::from_secs(10), "no picture at all");
            }
            [2.0, 0.8, 2.6].into_iter().find(|place| {
                // Until there is nothing new.
                (0..10).for_each(|_| show());
                let before = shown();
                film.seek(*place);
                // Whoever helps the film on its way is the first to hear that the picture has come.
                let mut calm = 0;
                while calm < 20 {
                    film.nudge();
                    calm = if film.is_seeking() { 0 } else { calm + 1 };
                    assert!(began.elapsed() < Duration::from_secs(20), "never arrives at {place}");
                    std::thread::sleep(Duration::from_millis(5));
                }
                show();
                shown() == before
            })
        };
        // On a computer that has a lot to do, the player of Windows itself forgets a picture now and then, but not each time.
        let places: Vec<f64> = std::iter::repeat_with(stays_at).take(4).map_while(|place| place).collect();
        assert!(places.len() < 4, "still the old picture at {places:?}");
        drop(c);
        shutdown();
        gfx::shutdown();
    }

    #[test]
    fn what_cannot_be_played_says_so() {
        if !ready() {
            return;
        }
        let film = Film::open(Arc::new(b"This is not a film at all. ".repeat(500)), "a.mp4", 0.0, Waker::none()).unwrap();
        film.play();
        let heard = wait_for(&film, |e| e.iter().any(|e| matches!(e, Event::Failed(_))));
        assert!(heard.iter().all(|e| *e != Event::Loaded), "{heard:?}");
        assert!(film.picture().is_err() && film.duration().is_none());
        drop(film);
        shutdown();
        gfx::shutdown();
    }

    #[test]
    fn closing_does_not_wait_for_the_rest_of_the_film() {
        if !ready() {
            return;
        }
        /// Has only the first half.
        struct Half(Vec<u8>);
        impl Source for Half {
            fn size(&self) -> Option<u64> {
                Some(self.0.len() as u64)
            }
            fn read_at(&self, buffer: &mut [u8], at: u64, stop: &AtomicBool) -> io::Result<usize> {
                while at as usize + buffer.len() > self.0.len() / 2 {
                    if stop.load(Ordering::Acquire) {
                        return Err(stopped());
                    }
                    std::thread::sleep(crate::stream::HEARS_AFTER);
                }
                self.0.read_at(buffer, at, stop)
            }
        }
        let source = Arc::new(Half(TINY.to_vec()));
        let close = || {
            let film = Film::open(source.clone(), "tiny.mp4", 0.0, Waker::none()).unwrap();
            film.play();
            std::thread::sleep(Duration::from_millis(150));
            let began = Instant::now();
            drop(film);
            began.elapsed()
        };
        // Other tests may keep the computer busy at one moment, but not each time.
        let mut times = vec![close()];
        while times[times.len() - 1] >= Duration::from_millis(500) {
            assert!(times.len() < 5, "{times:?}");
            times.push(close());
        }
        // Nobody holds on to what it was read from.
        let began = Instant::now();
        while Arc::strong_count(&source) > 1 {
            assert!(began.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        // What was only meant for one of several readers does not stop the others.
        let dir = crate::stream::tests::Folder::new("film");
        let stream = Arc::new(MediaStream::of_file(&dir.write("tiny.mp4", TINY)).unwrap());
        for _ in 0..2 {
            let film = Film::open(stream.clone(), "tiny.mp4", 1.0, Waker::none()).unwrap();
            film.set_volume(0.0, true);
            film.play();
            wait_for(&film, |_| film.time() >= 1.0);
        }
        shutdown();
        gfx::shutdown();
    }
}
