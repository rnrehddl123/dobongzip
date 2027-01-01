//! Top-level windows with a frame of their own, drawn on demand.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::Rc;
use std::time::{Duration, Instant};

use dz_engine::lang::tr;
use windows::core::{w, Result, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{self, Design, WindowSize};
use crate::crash;
use crate::dragdrop::{self, Dropped};
use crate::gfx::{forget_device, Canvas, Color, Shown};
use crate::session;
use crate::style::UiStyle;
use crate::theme::{Theme, DARK, LIGHT};
use crate::ui::{Caption, Cursor, Frame, Key, State, Ui};

/// Content of a window.
pub trait View {
    fn frame(&mut self, ui: &mut Ui);

    /// The user wants to close the window. False keeps it open.
    fn closing(&mut self) -> bool {
        true
    }

    /// Something was dropped on the window.
    fn dropped(&mut self, _dropped: Dropped, _at: (f32, f32)) {}

    /// Whether dropping files makes sense right now.
    fn accepts_drop(&self) -> bool {
        false
    }

    /// Opaque background for windows that show pictures or books, instead of the translucent one, and the colors that go
    /// with it.
    fn backdrop(&self) -> Option<(Color, Theme)> {
        None
    }

    /// Files the user started to drag out: temporary paths and the work that fills them in.
    fn take_drag(&mut self) -> Option<dragdrop::Outgoing> {
        None
    }
}

pub struct Options {
    pub title: String,
    pub width: f32,
    pub height: f32,
    pub min: (f32, f32),
    pub resizable: bool,
    /// Outer position and size in pixels from last time, and whether the window was maximized.
    pub place: Option<([i32; 4], bool)>,
    pub on_place: Option<fn([i32; 4], bool)>,
    /// How large it is at first. Its place from last time stays what it is.
    pub size: WindowSize,
    /// Centered over this window instead of the screen.
    pub over: Option<isize>,
    /// It begins with less than that, because what it is opened for does not need more. Nobody writes down where it is as long as it
    /// is so small, and [`State::grow`] ends that.
    pub small: Option<Small>,
}

/// Size of the content of a window that begins small, and the least that it can have.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Small {
    pub width: f32,
    pub height: f32,
    pub min: (f32, f32),
}

/// What somebody does with the buttons of the mouse.
enum Press {
    Down { double: bool },
    Up,
    Right,
    Middle,
    Back,
    Forward,
}

enum Event {
    /// And where that was. The mouse may be somewhere else by the time that it is looked at.
    Mouse(Press, (f32, f32)),
    /// Something else has taken the mouse away while a button was down. This is no [`Press::Up`], because nobody has clicked.
    Lost,
    Key(Key),
    Text(String),
    Composing(String),
    CaptionUp(Caption),
    Dropped(Dropped, (f32, f32)),
    /// The window has another size or scale. Which one is up to [`Window::fit`].
    Resized,
    /// See [`Window::change`].
    Change(Box<dyn FnOnce(&mut State)>),
    /// Only redraw.
    Redraw,
}

/// Which of these keys were down when something happened.
#[derive(Clone, Copy)]
struct Held {
    ctrl: bool,
    shift: bool,
}

impl Held {
    fn now() -> Held {
        let is_down = |key: VIRTUAL_KEY| unsafe { GetKeyState(key.0 as i32) } < 0;
        Held { ctrl: is_down(VK_CONTROL), shift: is_down(VK_SHIFT) }
    }
}

struct Core {
    view: Box<dyn View>,
    canvas: Option<Canvas>,
    state: State,
    started: Instant,
    last: Instant,
    pace: Pace,
}

/// Whether the graphics card keeps up with what moves. If it does not, that is drawn in a simpler way until it does again.
#[derive(Debug, Default)]
struct Pace {
    is_slow: bool,
    /// How many frames in a row speak against that.
    count: u16,
    /// How many of them it takes to go back.
    patience: u16,
}

impl Pace {
    /// A frame that takes this long to draw is late on every screen.
    const LATE: Duration = Duration::from_millis(28);
    const TOO_MANY: u16 = 4;
    /// About half a second. A graphics card that is only fast enough because of the simpler way would be too slow again right
    /// after that, so it takes twice as long every time, up to four seconds.
    const PATIENCE: (u16, u16) = (30, 240);

    /// A frame that moves was drawn. `took` must not contain the wait for the screen, which only says how slow the screen is.
    fn after(&mut self, took: Duration) {
        let is_late = took >= Pace::LATE;
        self.count = if is_late != self.is_slow { self.count + 1 } else { 0 };
        if self.count >= if self.is_slow { self.patience } else { Pace::TOO_MANY } {
            if !self.is_slow {
                self.patience = (self.patience * 2).clamp(Pace::PATIENCE.0, Pace::PATIENCE.1);
            }
            (self.is_slow, self.count) = (!self.is_slow, 0);
        }
    }
}

#[derive(Clone, Copy)]
struct Stretched {
    before: RECT,
    during: RECT,
    ask: (f32, f32),
}

#[derive(Clone, Copy)]
struct Compacted {
    before: RECT,
    during: RECT,
    was_zoomed: bool,
    small: Small,
}

struct Window {
    hwnd: HWND,
    core: RefCell<Core>,
    /// What has happened and is not part of any frame yet, the oldest first. Nothing may get past it.
    events: RefCell<VecDeque<(Held, Event)>>,
    frame: RefCell<Frame>,
    cursor: Cell<Cursor>,
    options: Options,
    tracking: Cell<bool>,
    tracking_caption: Cell<bool>,
    /// The left button went down here and has not come up again.
    pressed: Cell<bool>,
    high_surrogate: Cell<u16>,
    ime_on: Cell<Option<bool>>,
    /// Style and position to return to after full screen.
    before_fullscreen: Cell<Option<(isize, WINDOWPLACEMENT)>>,
    /// Maximized only for what is shown at the moment.
    lent: Cell<bool>,
    /// Somebody wants it above all others. That ends with the window, and is written down nowhere.
    pinned: Cell<bool>,
    /// It has begun small and still is.
    small: Cell<bool>,
    /// Temporarily shrunk from a normal window (e.g. for music opened from a list).
    compacted: Cell<Option<Compacted>>,
    /// What a small window was before it was stretched, what came of that, and the last size asked for.
    stretched: Cell<Option<Stretched>>,
    grip: Grip,
    dark: Cell<Option<bool>>,
    /// What its frame was made for.
    design: Cell<Option<Design>>,
    /// Windows has destroyed it.
    gone: Cell<bool>,
}

/// Where the left button went down on the bar of a full screen, in pixels, for as long as it has hardly moved from there. A click
/// means nothing there, but whoever pulls at the bar takes the window out of full screen.
#[derive(Default)]
struct Grip(Cell<Option<POINT>>);

impl Grip {
    fn press(&self, at: POINT, is_on_bar: bool) {
        self.0.set(is_on_bar.then_some(at));
    }

    /// Says once where it was pressed, as soon as the mouse is further away from there than `slack`.
    fn pull(&self, at: POINT, slack: (i32, i32)) -> Option<POINT> {
        let from = self.0.get().filter(|from| (at.x - from.x).abs() > slack.0 || (at.y - from.y).abs() > slack.1)?;
        self.let_go();
        Some(from)
    }

    fn let_go(&self) {
        self.0.set(None);
    }
}

thread_local! {
    static WINDOWS: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
    static THEME: Cell<ThemeChoice> = const { Cell::new(ThemeChoice::System) };
    static DESIGN: Cell<Design> = const { Cell::new(Design::Default) };
    /// Somebody is only trying out the design, so it is not the one that is written down.
    static IS_TRIED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeChoice {
    System,
    Light,
    Dark,
}

/// Applies to every window from the next frame on.
pub fn set_theme(choice: ThemeChoice) {
    THEME.set(choice);
}

/// Applies to every window of this process, and those that are open change at once.
pub fn set_design(design: Design) {
    IS_TRIED.set(false);
    show_design(design);
}

/// The same for as long as nobody has decided. [`set_design`] ends it.
pub fn try_design(design: Design) {
    IS_TRIED.set(true);
    show_design(design);
}

pub fn design() -> Design {
    DESIGN.get()
}

fn show_design(design: Design) {
    if DESIGN.replace(design) != design {
        for window in WINDOWS.with_borrow(Vec::clone) {
            Window::invalidate_at(HWND(window as *mut c_void));
        }
    }
}

/// Every window may have a process of its own, so that the others only hear about it when somebody comes back to them.
fn look_up_design() {
    if let Some(design) = config::saved_design().filter(|_| !IS_TRIED.get()) {
        show_design(design);
    }
}

pub fn is_dark() -> bool {
    match THEME.get() {
        ThemeChoice::Light => false,
        ThemeChoice::Dark => true,
        ThemeChoice::System => {
            let key = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
            crate::registry::read_u32(key, "AppsUseLightTheme").unwrap_or(1) == 0
        }
    }
}

const WM_WAKE: u32 = WM_APP + 1;
const TIMER_FRAME: usize = 1;

/// Lets other threads ask a window for a new frame.
#[derive(Clone, Copy)]
pub struct Waker(isize);

impl Waker {
    pub fn new(hwnd: HWND) -> Waker {
        Waker(hwnd.0 as isize)
    }

    /// For drawing without a window.
    #[cfg(debug_assertions)]
    pub fn none() -> Waker {
        Waker(0)
    }

    pub fn wake(self) {
        if self.0 == 0 {
            return;
        }
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as *mut c_void)), WM_WAKE, WPARAM(0), LPARAM(0)) };
    }

    /// Window handle for dialogs that belong to this window.
    pub fn owner(self) -> Option<isize> {
        (self.0 != 0).then_some(self.0)
    }
}

const CLASS: PCWSTR = w!("DobongZipWindow");

/// Opens a window. `make` receives its handle, so that background work can wake it.
pub fn open(options: Options, make: impl FnOnce(Waker) -> Box<dyn View>) -> Result<HWND> {
    let (size, was_zoomed) = (options.size, options.small.is_none() && options.place.is_some_and(|p| p.1));
    let hwnd = create(options, make)?;
    unsafe {
        dragdrop::register(hwnd);
        let is_full = size == WindowSize::FullScreen;
        if let Some(window) = window_of(hwnd) {
            if is_full {
                window.set_fullscreen(true);
                if was_zoomed {
                    window.zoom_after_fullscreen(true);
                }
            }
            window.resize();
            // Not any earlier: while the frame was calculated, Windows has reported a size as if it were not maximized.
            window.lent.set(size == WindowSize::Maximized && !was_zoomed);
        }
        let zoomed = !is_full && (was_zoomed || size == WindowSize::Maximized);
        let _ = ShowWindow(hwnd, if zoomed { SW_SHOWMAXIMIZED } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(hwnd)
}

/// A window that nobody can see yet.
fn create(options: Options, make: impl FnOnce(Waker) -> Box<dyn View>) -> Result<HWND> {
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        thread_local!(static REGISTERED: Cell<bool> = const { Cell::new(false) });
        if !REGISTERED.replace(true) {
            let icon = |size: SYSTEM_METRICS_INDEX| {
                let s = GetSystemMetrics(size);
                LoadImageW(Some(instance), PCWSTR(1 as _), IMAGE_ICON, s, s, LR_SHARED).map_or(HICON::default(), |h| HICON(h.0))
            };
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                hIcon: icon(SM_CXICON),
                hIconSm: icon(SM_CXSMICON),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassExW(&class);
        }

        // Without WS_CAPTION the system does not draw its own buttons below ours.
        let mut style = WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        if options.resizable {
            style |= WS_MAXIMIZEBOX;
        }
        let rect = initial_place(&options, options.small, style);
        let over_topmost = options.over.is_some_and(|over| is_topmost(HWND(over as *mut c_void)));
        let title = HSTRING::from(options.title.as_str());
        let mut setup = Some((options, make));
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
            CLASS,
            &title,
            style,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance),
            None,
        )?;
        let (options, make) = setup.take().unwrap();
        let (now, is_small) = (Instant::now(), options.small.is_some());
        let window = Rc::new(Window {
            hwnd,
            core: RefCell::new(Core { view: make(Waker::new(hwnd)), canvas: None, state: State::default(), started: now, last: now, pace: Pace::default() }),
            events: RefCell::default(),
            frame: RefCell::default(),
            cursor: Cell::default(),
            options,
            tracking: Cell::new(false),
            tracking_caption: Cell::new(false),
            pressed: Cell::new(false),
            high_surrogate: Cell::new(0),
            ime_on: Cell::new(None),
            before_fullscreen: Cell::new(None),
            lent: Cell::new(false),
            pinned: Cell::new(false),
            small: Cell::new(is_small),
            compacted: Cell::new(None),
            stretched: Cell::new(None),
            grip: Grip::default(),
            dark: Cell::new(None),
            design: Cell::new(None),
            gone: Cell::new(false),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::into_raw(window) as isize);
        WINDOWS.with_borrow_mut(|windows| windows.push(hwnd.0 as isize));

        if let Some(window) = window_of(hwnd) {
            window.apply_frame();
        }
        // Recalculate the frame now that the window procedure knows the window.
        SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)?;
        if over_topmost {
            // Otherwise nobody would ever see it behind the one that it belongs to.
            set_topmost(hwnd, true);
        }
        Ok(hwnd)
    }
}

/// Text for the taskbar and the window switcher; the window itself does not show it.
pub fn set_title(hwnd: HWND, title: &str) {
    let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(title)) };
}

/// Keeps a window above all others, or lets it be one of them again. It stays where it is, and nobody loses the keyboard to it. The
/// dialogs that belong to it come along. False if Windows does not do it.
pub fn set_topmost(hwnd: HWND, on: bool) -> bool {
    /// When another window finds its place in the same moment, Windows says that it has done this, and has not. More than four
    /// attempts were never needed.
    const TRIES: usize = 20;
    let put = |on: bool| {
        let place = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
        unsafe { SetWindowPos(hwnd, Some(place), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) }.is_ok() && is_topmost(hwnd) == on
    };
    (0..TRIES).any(|attempt| {
        if attempt > 0 {
            // Its dialogs may be there already without it, and it does not follow them as long as they are.
            put(!on);
        }
        put(on)
    })
}

pub fn is_topmost(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    style & WS_EX_TOPMOST.0 as isize != 0
}

/// Changes the size of the content. The upper right corner stays where it is, as long as the screen has room.
pub fn set_size(hwnd: HWND, width: f32, height: f32) {
    unsafe {
        let mut old = RECT::default();
        if GetWindowRect(hwnd, &mut old).is_err() {
            return;
        }
        let dpi = GetDpiForWindow(hwnd);
        let area = work_area(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST));
        let ((frame_x, frame_y), scale) = (frame_size(dpi), dpi as f32 / 96.0);
        let w = ((width * scale) as i32 + frame_x * 2).min(area.right - area.left);
        let h = ((height * scale) as i32 + frame_y).min(area.bottom - area.top);
        let x = (old.right - w).clamp(area.left, (area.right - w).max(area.left));
        let y = old.top.clamp(area.top, (area.bottom - h).max(area.top));
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Shift+F10 is the same as the menu key. F10 alone is for the menu of the window, and so would this be if Windows got it.
fn opens_menu(key: Key) -> bool {
    key.code == VK_F10.0 && key.shift && !key.ctrl && !key.alt
}

/// What Windows adds to a window: the material behind it, its corners and the thin line around it. Neither of the last two
/// belongs on a full screen.
fn frame_for(design: Design, is_full: bool) -> (DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE, u32) {
    let material = if design == Design::Default { DWMSBT_MAINWINDOW } else { DWMSBT_NONE };
    let (corners, line) = if is_full { (DWMWCP_DONOTROUND, DWMWA_COLOR_NONE) } else { (DWMWCP_ROUND, DWMWA_COLOR_DEFAULT) };
    (material, corners, line)
}

/// What everything is drawn on, unless the content has a color of its own.
fn ground(design: Design, has_mica: bool, theme: &Theme) -> Color {
    if design == Design::Default && has_mica { Color::CLEAR } else { theme.base }
}

// Known since the settings of Windows have changed the last time.
thread_local!(static MICA: Cell<Option<bool>> = const { Cell::new(None) });

/// Mica needs Windows 11 22H2.
fn has_mica() -> bool {
    MICA.get().unwrap_or_else(|| {
        let build = crate::registry::read_machine_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber");
        let transparent = crate::registry::read_u32(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "EnableTransparency");
        let mica = build.and_then(|b| b.parse::<u32>().ok()).is_some_and(|b| b >= 22621) && transparent != Some(0);
        MICA.set(Some(mica));
        mica
    })
}

// The same.
thread_local!(static ANIMATES: Cell<Option<bool>> = const { Cell::new(None) });

/// Whether Windows itself shows animations. Some people get sick of them.
fn animates() -> bool {
    ANIMATES.get().unwrap_or_else(|| {
        let mut on = BOOL(1);
        let asked = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut BOOL as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
        let animates = asked.is_err() || on.as_bool();
        ANIMATES.set(Some(animates));
        animates
    })
}

/// What a design looks like. Nothing moves by itself if Windows does not want that, whatever the design is.
fn style_for(design: Design, animates: bool) -> &'static UiStyle {
    match design {
        _ if animates => design.style(),
        Design::Default => &UiStyle::STILL,
        Design::Classic => &UiStyle::STILL_CLASSIC,
    }
}

/// Windows 10 knows dark title bars by another number before its version 2004.
fn make_dark(set: impl Fn(DWMWINDOWATTRIBUTE) -> Result<()>) -> Result<()> {
    const BEFORE_20H1: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(19);
    set(DWMWA_USE_IMMERSIVE_DARK_MODE).or_else(|_| set(BEFORE_20H1))
}

/// Centered on the monitor with the mouse, or where the window was last time if that is still visible. A small one is in the middle
/// of the same monitor.
unsafe fn initial_place(options: &Options, small: Option<Small>, style: WINDOW_STYLE) -> RECT {
    let mut mouse = POINT::default();
    let _ = GetCursorPos(&mut mouse);
    let mut monitor = match options.over {
        Some(over) => MonitorFromWindow(HWND(over as *mut c_void), MONITOR_DEFAULTTONEAREST),
        None => MonitorFromPoint(mouse, MONITOR_DEFAULTTONEAREST),
    };
    if let Some(([x, y, w, h], _)) = options.place {
        let center = POINT { x: x + w / 2, y: y + h / 2 };
        let there = MonitorFromPoint(center, MONITOR_DEFAULTTONULL);
        if !there.is_invalid() && w > 0 && h > 0 {
            monitor = there;
            let area = work_area(monitor);
            if small.is_none() && x >= area.left - 16 && y >= area.top - 16 && x + w <= area.right + 16 && y + h <= area.bottom + 16 {
                return RECT { left: x, top: y, right: x + w, bottom: y + h };
            }
        }
    }
    let area = work_area(monitor);
    let (mut dpi, mut dpi_y) = (96, 96);
    let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    let (frame_x, frame_y) = frame_size(dpi);
    let scale = dpi as f32 / 96.0;
    let border = if (style & WS_THICKFRAME).0 != 0 { (frame_x * 2, frame_y) } else { (0, 0) };
    let (width, height) = small.map_or((options.width, options.height), |small| (small.width, small.height));
    let w = ((width * scale) as i32 + border.0).min(area.right - area.left);
    let h = ((height * scale) as i32 + border.1).min(area.bottom - area.top);
    let mut around = area;
    if let Some(over) = options.over.map(|o| HWND(o as *mut c_void)).filter(|o| !IsIconic(*o).as_bool()) {
        let _ = GetWindowRect(over, &mut around);
    }
    let x = ((around.left + around.right - w) / 2).clamp(area.left, (area.right - w).max(area.left));
    let y = ((around.top + around.bottom - h) / 2).clamp(area.top, (area.bottom - h).max(area.top));
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

unsafe fn work_area(monitor: HMONITOR) -> RECT {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(monitor, &mut info);
    info.rcWork
}

unsafe fn monitor_info(hwnd: HWND) -> MONITORINFO {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    info
}

/// The whole monitor the window is on, including the taskbar.
unsafe fn monitor_area(hwnd: HWND) -> RECT {
    monitor_info(hwnd).rcMonitor
}

/// The place of a window that Windows keeps while it is maximized does not count the taskbar when that is at the left or
/// at the top. This makes it a place on the screen.
fn on_screen(kept: RECT, monitor: RECT, work: RECT) -> RECT {
    let (x, y) = (work.left - monitor.left, work.top - monitor.top);
    RECT { left: kept.left + x, top: kept.top + y, right: kept.right + x, bottom: kept.bottom + y }
}

/// The other way around.
fn as_kept(place: RECT, monitor: RECT, work: RECT) -> RECT {
    on_screen(place, work, monitor)
}

/// Where a window of the size of `kept` goes when it is pulled out of a full screen. `grip` is where the bar was taken, counted from the
/// corner of the monitor, and `mouse` where that is by now. The bar stays in the hand: at the same height, and as far along as before.
fn under_mouse(kept: RECT, grip: POINT, mouse: POINT, monitor: RECT) -> RECT {
    let (w, h) = (kept.right - kept.left, kept.bottom - kept.top);
    let along = grip.x as f32 / (monitor.right - monitor.left).max(1) as f32;
    let left = mouse.x - ((along * w as f32) as i32).clamp(0, (w - 1).max(0));
    let top = mouse.y - grip.y.clamp(0, (h - 1).max(0));
    RECT { left, top, right: left + w, bottom: top + h }
}

/// The same for a maximized window that was taken anywhere in its content, which is `size` large. It is also held as far down as before, so
/// that its bar stays on the screen.
fn under_mouse_inside(kept: RECT, grip: POINT, mouse: POINT, size: (u32, u32)) -> RECT {
    let down = grip.y as f32 / size.1.max(1) as f32 * (kept.bottom - kept.top) as f32;
    under_mouse(kept, POINT { y: down as i32, ..grip }, mouse, RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 })
}

/// Whether the left button is down right now, and not when the message that is being handled was sent.
fn is_left_down() -> bool {
    let is_swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    let button = if is_swapped { VK_RBUTTON } else { VK_LBUTTON };
    let state = unsafe { GetAsyncKeyState(button.0 as i32) };
    state < 0
}

/// Position of the mouse in a message, in pixels of the client area.
fn mouse_in(lparam: LPARAM) -> (f32, f32) {
    (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32)
}

fn point_in(lparam: LPARAM) -> POINT {
    POINT { x: lparam.0 as i16 as i32, y: (lparam.0 >> 16) as i16 as i32 }
}

/// Thickness of the invisible resize border.
unsafe fn frame_size(dpi: u32) -> (i32, i32) {
    let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
    (GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + padding, GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + padding)
}

/// Runs until the last window is closed.
pub fn run_loop() {
    unsafe {
        let mut message = MSG::default();
        // An error is reported as -1.
        while WINDOWS.with_borrow(|windows| !windows.is_empty()) && GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Whoever holds the result may go on using it when the window is closed in the meantime, which happens while a dialog
/// or a drag handles messages of its own.
unsafe fn window_of(hwnd: HWND) -> Option<Rc<Window>> {
    let window = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Window;
    if window.is_null() {
        return None;
    }
    Rc::increment_strong_count(window);
    Some(Rc::from_raw(window))
}

/// Whether a window would take something right now. Used by the drop target.
pub fn accepts_drop(hwnd: HWND) -> bool {
    unsafe { window_of(hwnd) }.is_some_and(|window| window.accepts_drop())
}

/// Reports something that hovers over a window or was dropped on it. Used by the drop target.
pub fn drag_event(hwnd: HWND, screen: Option<POINT>, dropped: Option<Dropped>) -> bool {
    let Some(window) = (unsafe { window_of(hwnd) }) else { return false };
    let at = screen.map(|p| window.to_dips(p));
    let accepts = window.accepts_drop();
    let dragging = accepts && at.is_some() && dropped.is_none();
    // Nobody reports twice that it is gone again.
    window.change(move |state| {
        state.input.dragging = dragging;
        match at {
            Some(at) => state.input.mouse = at,
            None => state.input.leave(),
        }
    });
    if let (Some(dropped), Some(at), true) = (dropped, at, accepts) {
        window.send(Event::Dropped(dropped, at));
    }
    accepts
}

impl Window {
    fn accepts_drop(&self) -> bool {
        self.core.try_borrow().is_ok_and(|core| core.view.accepts_drop())
    }

    fn invalidate(&self) {
        Window::invalidate_at(self.hwnd);
    }

    fn invalidate_at(hwnd: HWND) {
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }

    fn scale(&self) -> f32 {
        unsafe { GetDpiForWindow(self.hwnd) as f32 / 96.0 }
    }

    fn to_dips(&self, screen: POINT) -> (f32, f32) {
        let mut p = screen;
        let _ = unsafe { ScreenToClient(self.hwnd, &mut p) };
        let scale = self.scale();
        (p.x as f32 / scale, p.y as f32 / scale)
    }

    /// Touching and other programs press buttons where the mouse has not been reported before.
    fn press(&self, press: Press, lparam: LPARAM) {
        self.send(Event::Mouse(press, self.mouse_at(lparam)));
    }

    /// Position of the mouse in a message, in DIPs.
    fn mouse_at(&self, lparam: LPARAM) -> (f32, f32) {
        let (scale, (x, y)) = (self.scale(), mouse_in(lparam));
        (x / scale, y / scale)
    }

    /// Size of the content in pixels. A minimized window has none.
    fn pixels(&self) -> Option<(u32, u32)> {
        let mut rect = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut rect) };
        (rect.right > 0 && rect.bottom > 0).then_some((rect.right as u32, rect.bottom as u32))
    }

    /// The window has another size or scale. Windows says so only once, and maybe in the middle of a frame.
    fn resize(&self) {
        if self.pixels().is_some() {
            self.send(Event::Resized);
        }
    }

    /// Makes the canvas as large as the window is right now, whatever has been reported until here. Every frame begins with that, so none
    /// can stay behind.
    fn fit(&self, core: &mut Core) {
        let (Some(size), scale) = (self.pixels(), self.scale()) else { return };
        let Some(mut canvas) = core.canvas.take_if(|canvas| !canvas.fits(size, scale)) else { return };
        core.state.resized = true;
        match canvas.resize(size.0, size.1, scale) {
            Ok(()) => core.canvas = Some(canvas),
            Err(_) => forget_device(Some(&canvas)),
        }
    }

    /// Something has happened that the next frame has to know, and that Windows does not say again. It may come from within a frame,
    /// because Windows hands over what other programs send whenever it is asked for something. Then it waits for the end of that frame, and
    /// so does whatever comes after it. The last word has whoever was the last to speak.
    fn change(&self, change: impl FnOnce(&mut State) + 'static) {
        let is_next = self.events.borrow().is_empty();
        match self.core.try_borrow_mut() {
            Ok(mut core) if is_next => change(&mut core.state),
            _ => return self.postpone(Event::Change(Box::new(change))),
        }
        self.invalidate();
    }

    /// The same, but never before the next frame begins. Nothing is drawn here, because the window may be about to go away.
    fn postpone(&self, event: Event) {
        self.queue(event);
        // Nobody asks a minimized window to paint itself.
        if unsafe { IsIconic(self.hwnd).as_bool() } {
            unsafe { SetTimer(Some(self.hwnd), TIMER_FRAME, 10, None) };
        } else {
            self.invalidate();
        }
    }

    fn queue(&self, event: Event) {
        self.events.borrow_mut().push_back((Held::now(), event));
    }

    /// Queues an event and handles everything that is waiting, one frame per event. Changes in a row share one.
    fn send(&self, event: Event) {
        self.queue(event);
        loop {
            // Called from within a frame: the outer call picks the event up.
            let Ok(mut core) = self.core.try_borrow_mut() else { return };
            let Some((held, event)) = self.events.borrow_mut().pop_front() else { break };
            let is_change = matches!(event, Event::Change(_));
            self.apply(&mut core, held, event);
            if is_change && matches!(self.events.borrow().front(), Some((_, Event::Change(_)))) {
                continue;
            }
            self.draw(&mut core);
            let later = std::mem::take(&mut core.state.later);
            let outgoing = core.view.take_drag();
            let (close, close_clicked) = (std::mem::take(&mut core.state.close), std::mem::take(&mut core.state.close_clicked));
            let (lend, fullscreen, topmost) = (core.state.lend.take(), core.state.set_fullscreen.take(), core.state.set_topmost.take());
            let (grow, compact, stretch) = (std::mem::take(&mut core.state.grow), core.state.compact.take(), core.state.stretch.take());
            let moves = std::mem::take(&mut core.state.move_window);
            drop(core);
            if grow {
                self.grow();
            }
            self.compact(compact);
            self.stretch(stretch);
            if let Some(on) = lend {
                self.lend(on);
            }
            if let Some(on) = fullscreen {
                self.set_fullscreen(on);
            }
            if let Some(on) = topmost {
                self.pin(on);
            }
            for action in later {
                action(self.hwnd);
                if self.gone.get() {
                    return;
                }
            }
            if let Some(outgoing) = outgoing {
                dragdrop::start(self.hwnd, outgoing);
                if self.gone.get() {
                    return;
                }
                self.button_lost();
            }
            if moves {
                self.move_along();
                if self.gone.get() {
                    return;
                }
            }
            if close {
                let _ = unsafe { PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            } else if close_clicked {
                self.caption_clicked(Caption::Close);
            }
        }
    }

    /// The mouse button came up somewhere else, such as at the end of a drag.
    fn button_lost(&self) {
        self.pressed.set(false);
        self.grip.let_go();
        // In a frame of its own. The mouse may come back or a button may go down again right after that, and neither belongs to it.
        self.postpone(Event::Lost);
    }

    fn apply(&self, core: &mut Core, held: Held, event: Event) {
        let input = &mut core.state.input;
        (input.ctrl, input.shift) = (held.ctrl, held.shift);
        match event {
            Event::Mouse(press, at) => {
                (input.mouse, input.on_bar) = (at, false);
                match press {
                    Press::Down { double } => (input.down, input.pressed, input.double) = (true, true, double),
                    Press::Up => (input.released, input.down) = (input.down, false),
                    Press::Right => input.right = true,
                    Press::Middle => input.middle = true,
                    Press::Back => input.back = true,
                    Press::Forward => input.forward = true,
                }
            }
            Event::Lost => {
                (input.down, input.released, input.cancelled) = (false, true, true);
                input.leave();
            }
            Event::Key(key) => input.keys.push(key),
            Event::Text(text) => {
                input.composing.clear();
                input.text.push_str(&text);
            }
            Event::Composing(text) => input.composing = text,
            Event::CaptionUp(kind) => {
                input.caption = Some(kind);
                if input.caption_down.take() == Some(kind) {
                    match kind {
                        // The content comes first, see `State::close_clicked`.
                        Caption::Close => core.state.close_clicked = true,
                        _ => self.caption_clicked(kind),
                    }
                }
            }
            Event::Dropped(dropped, at) => core.view.dropped(dropped, at),
            Event::Resized => core.state.resized = true,
            Event::Change(change) => change(&mut core.state),
            Event::Redraw => {}
        }
    }

    fn draw(&self, core: &mut Core) {
        self.fit(core);
        if core.canvas.is_none() {
            let (width, height) = self.pixels().unwrap_or((1, 1));
            match Canvas::for_window(self.hwnd, width, height, self.scale()) {
                Ok(canvas) => core.canvas = Some(canvas),
                Err(_) => {
                    forget_device(None);
                    unsafe { SetTimer(Some(self.hwnd), TIMER_FRAME, 500, None) };
                    return;
                }
            }
        }
        let now = Instant::now();
        // Until this frame begins, that is still what the last one has wanted.
        core.state.dt = step((now - core.last).as_secs_f32(), core.state.animating);
        core.last = now;
        core.state.time = (now - core.started).as_secs_f64();
        core.state.maximized = unsafe { IsZoomed(self.hwnd).as_bool() };

        core.state.fullscreen = self.before_fullscreen.get().is_some();
        // Other programs do that to windows as well. What they have done is theirs, and they may take back what was done here.
        core.state.topmost = self.pinned.get() && is_topmost(self.hwnd);
        core.state.monitor = self.monitor_size();
        let design = design();
        if self.design.get() != Some(design) {
            self.apply_frame();
        }
        core.state.style = style_for(design, animates());
        let own = core.view.backdrop();
        let theme = own.map_or(if is_dark() { DARK } else { LIGHT }, |(_, theme)| theme);
        if self.dark.replace(Some(theme.dark)) != Some(theme.dark) {
            let value = theme.dark as i32;
            let _ = make_dark(|attribute| unsafe { DwmSetWindowAttribute(self.hwnd, attribute, &value as *const i32 as _, 4) });
        }
        let canvas = core.canvas.as_ref().unwrap();
        // Until this frame begins, that is what the last one has wanted.
        canvas.set_fast_draw(core.pace.is_slow, core.state.animating);
        let begun = Instant::now();
        canvas.begin(own.map_or_else(|| ground(design, has_mica(), &theme), |(color, _)| color));
        let mut ui = Ui::begin(canvas, theme, &mut core.state);
        core.view.frame(&mut ui);
        ui.end();
        let finished = canvas.finish();
        let took = begun.elapsed().max(canvas.drawn_in());
        let (result, is_rough) = (finished.and_then(|()| canvas.show(true)), canvas.is_rough());
        if core.state.animating {
            core.pace.after(took);
        }

        *self.frame.borrow_mut() = core.state.frame.clone();
        if self.cursor.replace(core.state.cursor) != core.state.cursor {
            self.show_cursor();
        }
        self.place_ime(&core.state);
        match result {
            Ok(shown) => {
                let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_FRAME) };
                // Nothing to see in a minimized window, but progress may still have to reach the taskbar.
                let minimized = unsafe { IsIconic(self.hwnd).as_bool() };
                let least = if minimized { 250.0 } else { 10.0 };
                // What has come to rest is drawn once more, as well as possible.
                if (core.state.animating || is_rough) && shown == Shown::Visible && !minimized {
                    self.invalidate();
                } else if core.state.animating {
                    unsafe { SetTimer(Some(self.hwnd), TIMER_FRAME, 100.max(least as u32), None) };
                } else if let Some(at) = core.state.wake_at {
                    let wait = ((at - core.state.time) * 1000.0).ceil().clamp(least, 60_000.0);
                    unsafe { SetTimer(Some(self.hwnd), TIMER_FRAME, wait as u32, None) };
                }
            }
            Err(_) => {
                forget_device(core.canvas.take().as_ref());
                self.invalidate();
            }
        }
    }

    fn monitor_size(&self) -> (u32, u32) {
        let area = unsafe { monitor_area(self.hwnd) };
        ((area.right - area.left) as u32, (area.bottom - area.top) as u32)
    }

    /// Above all other windows, or among them again.
    fn pin(&self, on: bool) {
        let is_done = set_topmost(self.hwnd, on);
        self.pinned.set(on && is_done);
        self.invalidate();
    }

    fn set_fullscreen(&self, on: bool) {
        unsafe {
            if on && self.before_fullscreen.get().is_none() {
                let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(self.hwnd, &mut placement);
                let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                self.before_fullscreen.set(Some((style, placement)));
                self.apply_frame();
                // Windows adds WS_CAPTION by itself, and draws a thin line around everything that has it.
                let frame = (WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_MAXIMIZE).0 as isize;
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style & !frame | WS_POPUP.0 as isize);
                let r = monitor_area(self.hwnd);
                let flags = SWP_FRAMECHANGED | SWP_NOOWNERZORDER;
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
            } else if !on {
                let Some((style, placement)) = self.before_fullscreen.take() else { return };
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                self.apply_frame();
                let _ = SetWindowPlacement(self.hwnd, &placement);
                let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER;
                let _ = SetWindowPos(self.hwnd, None, 0, 0, 0, 0, flags);
                if self.pinned.get() && !is_topmost(self.hwnd) {
                    set_topmost(self.hwnd, true);
                }
            }
        }
    }

    /// Whether the window is maximized when it leaves full screen.
    fn zoom_after_fullscreen(&self, zoomed: bool) {
        let Some((style, mut before)) = self.before_fullscreen.get() else { return };
        let zoom = WS_MAXIMIZE.0 as isize;
        before.showCmd = if zoomed { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL }.0 as u32;
        self.before_fullscreen.set(Some((if zoomed { style | zoom } else { style & !zoom }, before)));
    }

    /// The bar of a full screen was taken at `grip`, and the mouse is at `now`. The window gets the size back that it had before it was
    /// maximized, comes under the mouse, and Windows moves it from there on like any other.
    fn pull_out(&self, grip: POINT, now: POINT) {
        let mut mouse = now;
        let _ = unsafe { ClientToScreen(self.hwnd, &mut mouse) };
        self.zoom_after_fullscreen(false);
        let Some((style, mut before)) = self.before_fullscreen.get() else { return };
        let info = unsafe { monitor_info(self.hwnd) };
        let place = under_mouse(before.rcNormalPosition, grip, mouse, info.rcMonitor);
        // So that it does not show up at its old place first.
        before.rcNormalPosition = as_kept(place, info.rcMonitor, info.rcWork);
        self.before_fullscreen.set(Some((style, before)));
        self.button_lost();
        let _ = unsafe { ReleaseCapture() };
        self.set_fullscreen(false);
        // This is what somebody wants, so nothing goes back to another size later.
        self.lent.set(false);
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, place.left, place.top, place.right - place.left, place.bottom - place.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        self.hand_over(mouse);
    }

    /// Windows moves the window from here on, as if somebody had taken it by its bar at `mouse`, which is a place on the screen. This only
    /// returns when the button comes up, and the window goes on handling messages meanwhile. So nobody may hold on to its content.
    fn hand_over(&self, mouse: POINT) {
        // Otherwise the window would stick to the mouse until the next click.
        if is_left_down() {
            let at = (mouse.x as u16 as u32 | (mouse.y as u16 as u32) << 16) as i32 as isize;
            unsafe { SendMessageW(self.hwnd, WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(at))) };
        }
    }

    /// Somebody pulls at an empty place of the content, and the window comes along. See [`Ui::move_window_by`].
    fn move_along(&self) {
        // If the button has come up since then, that is the next thing the window hears about.
        if self.before_fullscreen.get().is_some() || !is_left_down() {
            return;
        }
        // Nobody will say when it comes up, and that is no click.
        self.button_lost();
        let mut mouse = POINT::default();
        unsafe {
            let _ = ReleaseCapture();
            if GetCursorPos(&mut mouse).is_err() {
                return;
            }
            if IsZoomed(self.hwnd).as_bool() {
                self.unzoom(mouse);
            }
        }
        self.hand_over(mouse);
    }

    /// A maximized window gets the size back that it had before, and comes under the mouse.
    fn unzoom(&self, mouse: POINT) {
        let (Some(size), mut grip) = (self.pixels(), mouse) else { return };
        let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut grip);
            if GetWindowPlacement(self.hwnd, &mut placement).is_err() {
                return;
            }
            let info = monitor_info(self.hwnd);
            let place = under_mouse_inside(placement.rcNormalPosition, grip, mouse, size);
            placement.rcNormalPosition = as_kept(place, info.rcMonitor, info.rcWork);
            placement.showCmd = SW_SHOWNORMAL.0 as u32;
            let _ = SetWindowPlacement(self.hwnd, &placement);
        }
    }

    /// Fills the screen for something that needs the room, and goes back to the size it had. This is not remembered.
    fn lend(&self, on: bool) {
        let is_full = self.before_fullscreen.get().map(|(style, _)| style & WS_MAXIMIZE.0 as isize != 0);
        let zoomed = is_full.unwrap_or_else(|| unsafe { IsZoomed(self.hwnd).as_bool() });
        if unsafe { IsIconic(self.hwnd).as_bool() } || on == zoomed || !on && !self.lent.get() {
            return;
        }
        self.lent.set(on);
        if is_full.is_some() {
            self.zoom_after_fullscreen(on);
        } else {
            let _ = unsafe { ShowWindow(self.hwnd, if on { SW_MAXIMIZE } else { SW_RESTORE }) };
        }
    }

    /// Makes a window that has begun small what it would have been otherwise: where it was the last time, and as large. A full or a
    /// maximized one stays like that, and only goes back to another size later.
    fn grow(&self) {
        if !self.small.replace(false) {
            return;
        }
        let zooms = self.options.place.is_some_and(|p| p.1);
        let full = self.before_fullscreen.get();
        unsafe {
            let style = full.map_or_else(|| GetWindowLongPtrW(self.hwnd, GWL_STYLE), |(style, _)| style);
            let place = initial_place(&self.options, None, WINDOW_STYLE(style as u32));
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(MonitorFromRect(&place, MONITOR_DEFAULTTONEAREST), &mut info);
            let kept = as_kept(place, info.rcMonitor, info.rcWork);
            if let Some((style, mut before)) = full {
                before.rcNormalPosition = kept;
                self.before_fullscreen.set(Some((style, before)));
                if zooms {
                    self.zoom_after_fullscreen(true);
                }
                return;
            }
            let is_minimized = IsIconic(self.hwnd).as_bool();
            if is_minimized || IsZoomed(self.hwnd).as_bool() {
                let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(self.hwnd, &mut placement);
                placement.rcNormalPosition = kept;
                if is_minimized {
                    // It stays down there until somebody wants to see it.
                    placement.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
                    if zooms {
                        placement.flags |= WPF_RESTORETOMAXIMIZED;
                    }
                }
                let _ = SetWindowPlacement(self.hwnd, &placement);
                return;
            }
            // The first time it may come to a monitor with another scale, and then Windows changes the size once more.
            for _ in 0..2 {
                let _ = SetWindowPos(self.hwnd, None, place.left, place.top, place.right - place.left, place.bottom - place.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            if zooms {
                let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
            }
        }
    }

    /// Temporarily shrinks a normal window to a compact deck (e.g. when playing music from a folder or archive),
    /// and restores its previous size when leaving.
    fn compact(&self, wanted: Option<Small>) {
        if self.small.get() || self.before_fullscreen.get().is_some() || unsafe { IsIconic(self.hwnd).as_bool() } {
            return;
        }
        match (wanted, self.compacted.get()) {
            (Some(small), None) => unsafe {
                let was_zoomed = IsZoomed(self.hwnd).as_bool();
                let mut before = RECT::default();
                if was_zoomed {
                    let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                    let _ = GetWindowPlacement(self.hwnd, &mut placement);
                    let info = monitor_info(self.hwnd);
                    before = on_screen(placement.rcNormalPosition, info.rcMonitor, info.rcWork);
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                } else if GetWindowRect(self.hwnd, &mut before).is_err() {
                    return;
                }
                let dpi = GetDpiForWindow(self.hwnd);
                let area = work_area(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST));
                let ((frame_x, frame_y), scale) = (frame_size(dpi), dpi as f32 / 96.0);
                let w = ((small.width * scale).round() as i32 + frame_x * 2).min(area.right - area.left);
                let h = ((small.height * scale).round() as i32 + frame_y).min(area.bottom - area.top);
                // Keep the top-left corner in place (clamped on screen) so the back button stays under the cursor.
                let x = before.left.min(area.right - w).max(area.left);
                let y = before.top.min(area.bottom - h).max(area.top);
                let during = RECT { left: x, top: y, right: x + w, bottom: y + h };
                self.compacted.set(Some(Compacted { before, during, was_zoomed, small }));
                let _ = SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            },
            (None, Some(Compacted { before, during, was_zoomed, .. })) => unsafe {
                self.compacted.set(None);
                self.stretched.set(None);
                let is_zoomed = IsZoomed(self.hwnd).as_bool();
                if !was_zoomed && is_zoomed {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                }
                let mut now = RECT::default();
                let (w, h) = (before.right - before.left, before.bottom - before.top);
                let (x, y) = if !was_zoomed && !is_zoomed && GetWindowRect(self.hwnd, &mut now).is_ok() {
                    let area = work_area(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST));
                    let moved_x = before.left + (now.left - during.left);
                    let moved_y = before.top + (now.top - during.top);
                    (moved_x.min(area.right - w).max(area.left), moved_y.min(area.bottom - h).max(area.top))
                } else {
                    (before.left, before.top)
                };
                let _ = SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                if was_zoomed && !is_zoomed {
                    let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
                }
            },
            _ => {}
        }
    }

    /// Gives a small window more room for as long as something needs that, and takes it back afterwards. Whoever makes it larger or
    /// smaller by hand in the meantime wants it like that.
    fn stretch(&self, wanted: Option<(f32, f32)>) {
        let is_free = unsafe { !IsZoomed(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() } && self.before_fullscreen.get().is_none();
        let previous = self.stretched.get();
        if (!self.small.get() && self.compacted.get().is_none()) || !is_free {
            return;
        }
        if let (Some(ask), Some(last)) = (wanted, previous) {
            if ask.0 <= last.ask.0 && ask.1 <= last.ask.1 {
                return;
            }
        }
        let mut now = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut now) }.is_err() {
            return;
        }
        let size = |r: RECT| (r.right - r.left, r.bottom - r.top);
        let ((w, h), (x, y), keep) = match (wanted, previous) {
            (Some((width, height)), existing) => unsafe {
                let dpi = GetDpiForWindow(self.hwnd);
                let area = work_area(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST));
                let ((frame_x, frame_y), scale) = (frame_size(dpi), dpi as f32 / 96.0);
                let w = ((width * scale) as i32 + frame_x * 2).max(size(now).0).min((area.right - area.left).max(size(now).0));
                let h = ((height * scale) as i32 + frame_y).max(size(now).1).min((area.bottom - area.top).max(size(now).1));
                let origin = existing.map_or(now, |last| last.before);
                if existing.is_some() && (w, h) == size(now) {
                    self.stretched.set(Some(Stretched { before: origin, during: now, ask: (width, height) }));
                    return;
                }
                // It only moves as far as the screen makes it.
                ((w, h), (now.left.min(area.right - w).max(area.left.min(now.left)), now.top.min(area.bottom - h).max(area.top.min(now.top))), Some((origin, (width, height))))
            },
            // Back to where it was, or by as much as it has been moved from there.
            (None, Some(Stretched { before, during, .. })) if size(now) == size(during) => (size(before), (now.left + before.left - during.left, now.top + before.top - during.top), None),
            (None, Some(_)) => {
                self.stretched.set(None);
                return;
            }
            (None, None) => return,
        };
        self.stretched.set(keep.map(|(before, ask)| Stretched { before, during: RECT { left: x, top: y, right: x + w, bottom: y + h }, ask }));
        let _ = unsafe { SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
    }

    /// The least size of the content.
    fn least(&self) -> (f32, f32) {
        if let Some(compacted) = self.compacted.get() {
            return compacted.small.min;
        }
        self.options.small.filter(|_| self.small.get()).map_or(self.options.min, |small| small.min)
    }

    /// Tells Windows about [`frame_for`] this window as it is now.
    fn apply_frame(&self) {
        let design = design();
        self.design.set(Some(design));
        let (material, corners, line) = frame_for(design, self.before_fullscreen.get().is_some());
        let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        unsafe {
            let _ = DwmExtendFrameIntoClientArea(self.hwnd, &margins);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &material.0 as *const i32 as _, 4);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corners.0 as *const i32 as _, 4);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_BORDER_COLOR, &line as *const u32 as _, 4);
        }
    }

    fn show_cursor(&self) {
        let name = match self.cursor.get() {
            Cursor::Arrow => IDC_ARROW,
            Cursor::Hand => IDC_HAND,
            Cursor::Text => IDC_IBEAM,
            Cursor::Grab => IDC_SIZEALL,
            Cursor::SizeWE => IDC_SIZEWE,
            Cursor::SizeNS => IDC_SIZENS,
            Cursor::SizeNESW => IDC_SIZENESW,
            Cursor::SizeNWSE => IDC_SIZENWSE,
            Cursor::Hidden => {
                unsafe { SetCursor(None) };
                return;
            }
        };
        unsafe { SetCursor(LoadCursorW(None, name).ok()) };
    }

    /// Korean input only makes sense in text fields; elsewhere it would swallow shortcuts.
    fn place_ime(&self, state: &State) {
        unsafe {
            if self.ime_on.replace(Some(state.wants_ime)) != Some(state.wants_ime) {
                let _ = ImmAssociateContextEx(self.hwnd, HIMC::default(), if state.wants_ime { IACE_DEFAULT } else { 0 });
            }
            if let (true, Some(caret)) = (state.wants_ime, state.caret) {
                let context = ImmGetContext(self.hwnd);
                if !context.is_invalid() {
                    let scale = self.scale();
                    let at = POINT { x: (caret.x * scale) as i32, y: (caret.bottom() * scale) as i32 };
                    let area = RECT { left: at.x, top: (caret.y * scale) as i32, right: at.x + 2, bottom: at.y };
                    let form = CANDIDATEFORM { dwIndex: 0, dwStyle: CFS_EXCLUDE, ptCurrentPos: at, rcArea: area };
                    let _ = ImmSetCandidateWindow(context, &form);
                    let _ = ImmReleaseContext(self.hwnd, context);
                }
            }
        }
    }

    fn caption_clicked(&self, kind: Caption) {
        let command = match kind {
            Caption::Minimize => SC_MINIMIZE,
            Caption::Maximize if unsafe { IsZoomed(self.hwnd).as_bool() } => SC_RESTORE,
            Caption::Maximize => SC_MAXIMIZE,
            Caption::Close => SC_CLOSE,
        };
        let _ = unsafe { PostMessageW(Some(self.hwnd), WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0)) };
    }

    fn hit_test(&self, lparam: LPARAM) -> u32 {
        let screen = POINT { x: lparam.0 as i16 as i32, y: (lparam.0 >> 16) as i16 as i32 };
        let mut window = RECT::default();
        let _ = unsafe { GetWindowRect(self.hwnd, &mut window) };
        let zoomed = unsafe { IsZoomed(self.hwnd).as_bool() } || self.before_fullscreen.get().is_some();
        let (frame_x, frame_y) = unsafe { frame_size(GetDpiForWindow(self.hwnd)) };
        if self.options.resizable && !zoomed && screen.y < window.top + frame_y {
            return if screen.x < window.left + frame_x * 2 {
                HTTOPLEFT
            } else if screen.x >= window.right - frame_x * 2 {
                HTTOPRIGHT
            } else if screen.y < window.top + frame_y * 2 / 3 {
                HTTOP
            } else {
                HTCAPTION
            };
        }
        let point = self.to_dips(screen);
        let frame = self.frame.borrow();
        for (kind, rect) in &frame.buttons {
            if rect.contains(point) {
                return match kind {
                    Caption::Minimize => HTMINBUTTON,
                    Caption::Maximize => HTMAXBUTTON,
                    Caption::Close => HTCLOSE,
                };
            }
        }
        // Windows cannot move a full screen, so that is up to `pull_out`.
        if frame.is_bar(point) && self.before_fullscreen.get().is_none() { HTCAPTION } else { HTCLIENT }
    }

    /// Whether a full screen can be taken by its bar there, in pixels of the client area.
    fn is_grip(&self, at: POINT) -> bool {
        let scale = self.scale();
        self.before_fullscreen.get().is_some() && self.frame.borrow().is_bar((at.x as f32 / scale, at.y as f32 / scale))
    }

    fn remember_place(&self) {
        if let Some(save) = self.look_at_place() {
            save();
        }
    }

    /// Sees where the window is right now, and returns what writes that down, if anybody wants to know. That may take seconds when a
    /// portable copy lies on a slow drive, and whatever becomes of the window until then makes no difference.
    fn look_at_place(&self) -> Option<impl FnOnce()> {
        let save = self.options.on_place.filter(|_| !self.small.get())?;
        let (rect, zoomed) = if let Some(Compacted { before, was_zoomed, .. }) = self.compacted.get() {
            (before, was_zoomed)
        } else {
            let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let mut rect = RECT::default();
            unsafe {
                let zoomed = IsZoomed(self.hwnd).as_bool();
                let info = monitor_info(self.hwnd);
                if let Some((style, before)) = self.before_fullscreen.get() {
                    (on_screen(before.rcNormalPosition, info.rcMonitor, info.rcWork), style & WS_MAXIMIZE.0 as isize != 0)
                } else if zoomed || IsIconic(self.hwnd).as_bool() {
                    let _ = GetWindowPlacement(self.hwnd, &mut placement);
                    (on_screen(placement.rcNormalPosition, info.rcMonitor, info.rcWork), zoomed)
                } else {
                    let _ = GetWindowRect(self.hwnd, &mut rect);
                    (rect, zoomed)
                }
            }
        };
        let (place, zoomed) = ([rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top], zoomed && !self.lent.get());
        Some(move || save(place, zoomed))
    }

    fn composition(&self, kind: IME_COMPOSITION_STRING) -> String {
        unsafe {
            let context = ImmGetContext(self.hwnd);
            let bytes = ImmGetCompositionStringW(context, kind, None, 0).max(0) as usize;
            let mut units = vec![0u16; bytes / 2];
            if bytes > 0 {
                ImmGetCompositionStringW(context, kind, Some(units.as_mut_ptr() as _), bytes as u32);
            }
            let _ = ImmReleaseContext(self.hwnd, context);
            String::from_utf16_lossy(&units)
        }
    }
}

/// How far animations go on in a frame, in seconds. `was_moving` says whether the frame before has asked for this one.
fn step(elapsed: f32, was_moving: bool) -> f32 {
    /// Nobody could follow anything that moves so rarely, so this was a pause.
    const PAUSE: f32 = 1.0;
    if was_moving && elapsed < PAUSE {
        // Slow computers show fewer steps, but do not take longer.
        elapsed.min(0.2)
    } else {
        // After a pause, continue animations instead of jumping to their end.
        elapsed.min(1.0 / 30.0)
    }
}

/// Windows ends this program as soon as all of its windows have heard that, so whatever is half done has to be cleaned up before the
/// answer. If that takes more than a few seconds, Windows says why, and somebody can decide whether to wait.
unsafe fn finish_work(hwnd: HWND) {
    if !session::is_busy() {
        return;
    }
    let reason = tr("만들다 만 파일을 치우고 있습니다. 곧 끝납니다.", "Removing half-finished files. This will not take long.");
    let _ = ShutdownBlockReasonCreate(hwnd, &HSTRING::from(reason));
    let mut message = MSG::default();
    while session::is_busy() {
        // Whoever cleans up may have to hear something from this window before it can go on.
        MsgWaitForMultipleObjects(None, false, 20, QS_SENDMESSAGE);
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
    }
    let _ = ShutdownBlockReasonDestroy(hwnd);
}

fn caption_of(hit: usize) -> Option<Caption> {
    match hit as u32 {
        HTMINBUTTON => Some(Caption::Minimize),
        HTMAXBUTTON => Some(Caption::Maximize),
        HTCLOSE => Some(Caption::Close),
        _ => None,
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if crash::is_ending() {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    // A panic must not unwind into Windows. The window closes instead of hanging.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(hwnd, message, wparam, lparam)));
    match result {
        Ok(Some(value)) => LRESULT(value),
        Ok(None) => DefWindowProcW(hwnd, message, wparam, lparam),
        Err(_) => std::process::exit(101),
    }
}

/// `None` passes the message on to the default handling.
unsafe fn handle(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<isize> {
    let window = window_of(hwnd)?;
    match message {
        // Full screen: the client area is everything.
        WM_NCCALCSIZE if wparam.0 != 0 && window.before_fullscreen.get().is_some() => Some(0),
        WM_NCCALCSIZE if wparam.0 != 0 => {
            // Keep the invisible borders at the sides, but use the title bar's space ourselves.
            let rects = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
            let top = rects.rgrc[0].top;
            DefWindowProcW(hwnd, message, wparam, lparam);
            // A maximized window sticks out of the screen by the width of its frame.
            rects.rgrc[0].top = if IsZoomed(hwnd).as_bool() { top + frame_size(GetDpiForWindow(hwnd)).1 } else { top };
            Some(0)
        }
        WM_NCHITTEST => {
            // The borders outside of the client area are still the system's business.
            let hit = DefWindowProcW(hwnd, message, wparam, lparam).0;
            if hit != HTCLIENT as isize {
                return Some(if window.options.resizable { hit } else { HTBORDER as isize });
            }
            Some(window.hit_test(lparam) as isize)
        }
        WM_NCMOUSEMOVE => {
            let caption = caption_of(wparam.0);
            if !window.tracking_caption.replace(true) {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            let on_bar = caption.is_some() || matches!(wparam.0 as u32, HTCAPTION | HTTOP | HTTOPLEFT | HTTOPRIGHT);
            window.change(move |state| {
                state.input.leave();
                (state.input.on_bar, state.input.caption) = (on_bar, caption);
            });
            None
        }
        WM_NCMOUSELEAVE => {
            window.tracking_caption.set(false);
            window.change(|state| (state.input.on_bar, state.input.caption, state.input.caption_down) = (false, None, None));
            None
        }
        WM_NCLBUTTONDBLCLK if wparam.0 == HTCAPTION as usize && (window.small.get() || window.compacted.get().is_some()) => Some(0),
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if caption_of(wparam.0).is_some() => {
            let caption = caption_of(wparam.0);
            window.change(move |state| (state.input.caption, state.input.caption_down) = (caption, caption));
            Some(0)
        }
        WM_NCLBUTTONUP if caption_of(wparam.0).is_some() => {
            // Whether it went down there as well is known when everything before that has been looked at.
            caption_of(wparam.0).into_iter().for_each(|kind| window.send(Event::CaptionUp(kind)));
            Some(0)
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            let scale = window.scale();
            let (frame_x, frame_y) = frame_size(GetDpiForWindow(hwnd));
            let least = window.least();
            info.ptMinTrackSize.x = (least.0 * scale) as i32 + frame_x * 2;
            info.ptMinTrackSize.y = (least.1 * scale) as i32 + frame_y;
            Some(0)
        }
        WM_SIZE => {
            // Whoever makes the window smaller by hand wants it to stay like that.
            if wparam.0 == SIZE_RESTORED as usize && window.before_fullscreen.get().is_none() {
                window.lent.set(false);
            }
            window.resize();
            Some(0)
        }
        WM_EXITSIZEMOVE => {
            window.remember_place();
            None
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
            // Windows only reports a new size if it is another number of pixels.
            window.resize();
            Some(0)
        }
        WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            window.send(Event::Redraw);
            Some(0)
        }
        WM_ERASEBKGND => Some(1),
        WM_TIMER if wparam.0 == TIMER_FRAME => {
            let _ = KillTimer(Some(hwnd), TIMER_FRAME);
            if IsIconic(hwnd).as_bool() {
                window.send(Event::Redraw);
            } else {
                window.invalidate();
            }
            Some(0)
        }
        WM_WAKE => {
            window.invalidate();
            Some(0)
        }
        WM_ACTIVATE => {
            let is_active = wparam.0 & 0xFFFF != WA_INACTIVE as usize;
            window.change(move |state| state.active_window = is_active);
            if is_active {
                look_up_design();
            }
            None
        }
        WM_SETTINGCHANGE => {
            // Somebody may have turned off transparency or animations.
            MICA.set(None);
            ANIMATES.set(None);
            window.apply_frame();
            window.invalidate();
            None
        }
        WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
            window.show_cursor();
            Some(1)
        }
        WM_MOUSEMOVE => {
            if !window.tracking.replace(true) {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            let at = point_in(lparam);
            let dpi = GetDpiForWindow(hwnd);
            let slack = (GetSystemMetricsForDpi(SM_CXDRAG, dpi), GetSystemMetricsForDpi(SM_CYDRAG, dpi));
            if let Some(grip) = window.grip.pull(at, slack).filter(|_| window.pressed.get()) {
                window.pull_out(grip, at);
                return Some(0);
            }
            let at = window.mouse_at(lparam);
            window.change(move |state| (state.input.mouse, state.input.on_bar) = (at, false));
            Some(0)
        }
        WM_MOUSELEAVE => {
            window.tracking.set(false);
            window.change(|state| {
                // Something that is being pulled stays in the hand.
                if !state.input.down {
                    state.input.leave();
                }
            });
            Some(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            window.pressed.set(true);
            SetCapture(hwnd);
            // As it was drawn when somebody pressed there. The second click of two is not the beginning of anything.
            let at = point_in(lparam);
            window.grip.press(at, message == WM_LBUTTONDOWN && window.is_grip(at));
            window.press(Press::Down { double: message == WM_LBUTTONDBLCLK }, lparam);
            Some(0)
        }
        WM_LBUTTONUP => {
            // Letting go of the mouse on purpose is reported like losing it.
            window.pressed.set(false);
            window.grip.let_go();
            let _ = ReleaseCapture();
            window.press(Press::Up, lparam);
            Some(0)
        }
        WM_CAPTURECHANGED => {
            // Something else has taken the mouse away, so nobody will say when the button comes up.
            if window.pressed.get() && lparam.0 != hwnd.0 as isize {
                window.button_lost();
            }
            Some(0)
        }
        WM_RBUTTONUP => {
            window.press(Press::Right, lparam);
            Some(0)
        }
        WM_MBUTTONUP => {
            window.press(Press::Middle, lparam);
            Some(0)
        }
        WM_XBUTTONUP => {
            window.press(if (wparam.0 >> 16) as u16 == 1 { Press::Back } else { Press::Forward }, lparam);
            Some(1)
        }
        WM_MOUSEWHEEL => {
            // A fast wheel reports more often than the screen refreshes, so these add up until the next frame.
            let at = window.to_dips(POINT { x: lparam.0 as i16 as i32, y: (lparam.0 >> 16) as i16 as i32 });
            let by = (wparam.0 >> 16) as i16 as f32 / 120.0;
            window.change(move |state| (state.input.wheel, state.input.mouse) = (state.input.wheel - by, at));
            Some(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let down = |key: VIRTUAL_KEY| GetKeyState(key.0 as i32) < 0;
            const WAS_DOWN: isize = 1 << 30;
            let (ctrl, shift, alt, again) = (down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU), lparam.0 & WAS_DOWN != 0);
            let key = Key { code: wparam.0 as u16, ctrl, shift, alt, again };
            window.send(Event::Key(key));
            // Alt+F4, F10 and friends belong to the system.
            if message == WM_KEYDOWN || opens_menu(key) { Some(0) } else { None }
        }
        // Windows would look for a menu with this letter and beep because there is none. Alt+Space opens that of the window.
        WM_SYSCHAR if wparam.0 != b' ' as usize => Some(0),
        WM_CHAR => {
            let unit = wparam.0 as u16;
            if (0xD800..0xDC00).contains(&unit) {
                window.high_surrogate.set(unit);
                return Some(0);
            }
            let units = [window.high_surrogate.replace(0), unit];
            let units = if units[0] != 0 { &units[..] } else { &units[1..] };
            let text = String::from_utf16_lossy(units);
            if !text.chars().any(|c| c.is_control()) {
                window.send(Event::Text(text));
            }
            Some(0)
        }
        WM_IME_SETCONTEXT => {
            // The unfinished syllable is drawn inside the text field.
            const SHOW_COMPOSITION: isize = 0x8000_0000;
            Some(DefWindowProcW(hwnd, message, wparam, LPARAM(lparam.0 & !SHOW_COMPOSITION)).0)
        }
        WM_IME_STARTCOMPOSITION => Some(0),
        WM_IME_COMPOSITION => {
            let has = |flag: IME_COMPOSITION_STRING| lparam.0 as u32 & flag.0 != 0;
            if has(GCS_RESULTSTR) {
                window.send(Event::Text(window.composition(GCS_RESULTSTR)));
            }
            window.send(Event::Composing(if has(GCS_COMPSTR) { window.composition(GCS_COMPSTR) } else { String::new() }));
            Some(0)
        }
        WM_IME_ENDCOMPOSITION => {
            window.send(Event::Composing(String::new()));
            Some(0)
        }
        WM_CLOSE => {
            let answer = window.core.try_borrow_mut().map(|mut core| core.view.closing());
            match answer {
                Ok(true) => {
                    if let Some(save) = window.look_at_place() {
                        // Nobody has to watch the window until that is on the drive. To Windows, hiding it is a change like any other, so
                        // this comes after the look at its place.
                        let _ = ShowWindow(hwnd, SW_HIDE);
                        save();
                    }
                    let _ = DestroyWindow(hwnd);
                }
                // Something may have happened while the content was asked.
                Ok(false) => window.send(Event::Redraw),
                // Nobody has refused. The content could not be asked in the middle of a frame, so it is asked after that.
                Err(_) => window.postpone(Event::Change(Box::new(|state| state.close = true))),
            }
            Some(0)
        }
        // Nobody has refused to let Windows end, or to be logged off.
        WM_ENDSESSION if wparam.0 != 0 => {
            session::end();
            if let Ok(mut core) = window.core.try_borrow_mut() {
                core.view.closing();
            }
            window.remember_place();
            finish_work(hwnd);
            Some(0)
        }
        WM_NCDESTROY => {
            dragdrop::unregister(hwnd);
            drop(Rc::from_raw(SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *const Window));
            window.gone.set(true);
            let is_last = WINDOWS.with_borrow_mut(|windows| {
                windows.retain(|window| *window != hwnd.0 as isize);
                windows.is_empty()
            });
            if is_last {
                PostQuitMessage(0);
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::Rect;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn the_frame_goes_with_the_design() {
        assert_eq!(frame_for(Design::Default, false), (DWMSBT_MAINWINDOW, DWMWCP_ROUND, DWMWA_COLOR_DEFAULT));
        assert_eq!(frame_for(Design::Classic, false), (DWMSBT_NONE, DWMWCP_ROUND, DWMWA_COLOR_DEFAULT));
        for design in [Design::Default, Design::Classic] {
            let (_, corners, line) = frame_for(design, true);
            assert_eq!((corners, line), (DWMWCP_DONOTROUND, DWMWA_COLOR_NONE));
        }
        // Without the material there would be nothing behind the window.
        let grounds = [(Design::Default, true), (Design::Default, false), (Design::Classic, true)].map(|(design, mica)| ground(design, mica, &LIGHT));
        assert_eq!(grounds, [Color::CLEAR, LIGHT.base, LIGHT.base]);
    }

    /// Says after which frames the simpler way begins and ends.
    fn changes(pace: &mut Pace, frames: impl IntoIterator<Item = u64>) -> Vec<(usize, bool)> {
        let mut changes = Vec::new();
        for (number, took) in (1..).zip(frames) {
            let before = pace.is_slow;
            pace.after(Duration::from_millis(took));
            if pace.is_slow != before {
                changes.push((number, pace.is_slow));
            }
        }
        changes
    }

    #[test]
    fn a_slow_screen_is_no_slow_graphics_card() {
        // At 30 Hz every frame takes 33 ms, but only a few of them are for drawing.
        let mut pace = Pace::default();
        assert_eq!(changes(&mut pace, (0..1000).map(|i| 2 + i % 9)), []);
        // One that took long now and then, for example because a picture had to be uploaded, does not matter either.
        assert_eq!(changes(&mut pace, (0..1000).map(|i| if i % 5 < 3 { 40 } else { 5 })), []);
        assert_eq!(changes(&mut pace, [27; 1000]), []);
    }

    #[test]
    fn a_slow_graphics_card_gets_less_to_do_until_it_keeps_up() {
        let mut pace = Pace::default();
        assert_eq!(changes(&mut pace, [40; 4]), [(4, true)]);
        // It has to keep up for a while, without a break.
        assert_eq!(changes(&mut pace, [[5; 29].as_slice(), &[40]].concat()), []);
        assert_eq!(changes(&mut pace, [5; 100]), [(30, false)]);
        // One that only keeps up because of the simpler way does not go back and forth all the time.
        let often = |pace: &mut Pace| (changes(pace, [40; 4]), changes(pace, [5; 500]));
        for patience in [60, 120, 240, 240, 240] {
            assert_eq!(often(&mut pace), (vec![(4, true)], vec![(patience, false)]));
        }
    }

    #[test]
    fn nothing_moves_if_windows_does_not_want_that() {
        for design in [Design::Default, Design::Classic] {
            assert_eq!(style_for(design, true), design.style());
            let still = style_for(design, false);
            assert!(still.static_mode && !still.page_turns && still.grow(3.0) == 0.0);
            // Otherwise it looks the same.
            assert_eq!(UiStyle { static_mode: design.style().static_mode, page_turns: true, ..*still }, *design.style());

            let c = Canvas::offscreen(64.0, 64.0, 1.0).unwrap();
            let mut state = State::default();
            state.style = still;
            for target in [0.0, 1.0, 0.0] {
                (state.time, state.dt) = (state.time + 0.01, 0.01);
                let mut ui = Ui::begin(&c, LIGHT, &mut state);
                assert_eq!((ui.glide(7, target, 0.3), ui.spring_from(8, 0.5, target)), (target, target));
                ui.end();
                assert!(!state.animating);
            }
        }
        // It is asked for only once, until the settings have changed.
        let now = animates();
        ANIMATES.set(Some(!now));
        assert_eq!(animates(), !now);
        ANIMATES.set(None);
        assert_eq!(animates(), now);
        crate::gfx::shutdown();
    }

    #[test]
    fn older_versions_get_a_dark_title_bar_as_well() {
        let ask = |known: &[i32]| {
            let asked = RefCell::new(Vec::new());
            let good = make_dark(|attribute| {
                asked.borrow_mut().push(attribute.0);
                if known.contains(&attribute.0) { Ok(()) } else { Err(E_INVALIDARG.into()) }
            });
            (good.is_ok(), asked.take())
        };
        assert_eq!(ask(&[20]), (true, vec![20]));
        assert_eq!(ask(&[19]), (true, vec![20, 19]));
        assert_eq!(ask(&[]), (false, vec![20, 19]));
    }

    #[test]
    fn only_f10_with_shift_is_kept_from_windows() {
        let key = Key { code: VK_F10.0, ctrl: false, shift: true, alt: false, again: false };
        assert!(opens_menu(key));
        for other in [Key { shift: false, ..key }, Key { alt: true, ..key }, Key { ctrl: true, ..key }, Key { code: VK_F4.0, ..key }] {
            assert!(!opens_menu(other), "{other:?}");
        }
    }

    /// The question about the design shows it on the window behind.
    #[test]
    fn a_design_can_be_tried_out() {
        assert_eq!(design(), Design::Default);
        try_design(Design::Classic);
        assert_eq!((design(), IS_TRIED.get()), (Design::Classic, true));
        set_design(Design::Classic);
        assert_eq!((design(), IS_TRIED.get()), (Design::Classic, false));
        // Tests have nothing saved, so coming back to a window changes nothing.
        look_up_design();
        assert_eq!(design(), Design::Classic);
        set_design(Design::Default);
    }

    #[test]
    fn places_count_from_the_corner_of_the_screen() {
        let (monitor, kept) = (rect(0, 0, 1920, 1080), rect(100, 50, 900, 650));
        // The taskbar is at the bottom, at the top and at the left.
        assert_eq!(on_screen(kept, monitor, rect(0, 0, 1920, 1032)), kept);
        assert_eq!(on_screen(kept, monitor, rect(0, 48, 1920, 1080)), rect(100, 98, 900, 698));
        assert_eq!(on_screen(kept, monitor, rect(62, 0, 1920, 1080)), rect(162, 50, 962, 650));
        // On a second monitor to the left of the first one, only the taskbar makes a difference.
        let second = on_screen(rect(-1800, 50, -900, 650), rect(-1920, 0, 0, 1080), rect(-1920, 48, 0, 1080));
        assert_eq!(second, rect(-1800, 98, -900, 698));
    }

    #[test]
    fn only_pulling_at_the_bar_leaves_full_screen() {
        let (at, slack) = (|x, y| POINT { x, y }, (4, 4));
        let grip = Grip::default();
        // Nobody has pressed anything, or not on the bar.
        assert_eq!(grip.pull(at(500, 500), slack), None);
        grip.press(at(300, 20), false);
        assert_eq!(grip.pull(at(500, 500), slack), None);
        // A hand is never quite still during a click.
        grip.press(at(300, 20), true);
        assert_eq!([at(300, 20), at(304, 16), at(296, 24)].map(|now| grip.pull(now, slack)), [None; 3]);
        grip.let_go();
        assert_eq!(grip.pull(at(300, 90), slack), None);
        // In any direction, but only once.
        for now in [at(305, 20), at(295, 20), at(300, 25), at(300, -40)] {
            grip.press(at(300, 20), true);
            assert_eq!((grip.pull(now, slack), grip.pull(now, slack)), (Some(at(300, 20)), None));
        }
        // Another press elsewhere takes its place.
        grip.press(at(300, 20), true);
        grip.press(at(300, 400), false);
        assert_eq!(grip.pull(at(300, 500), slack), None);
    }

    #[test]
    fn the_bar_stays_in_the_hand() {
        let (at, monitor, kept) = (|x, y| POINT { x, y }, rect(0, 0, 2000, 1200), rect(700, 300, 1700, 900));
        // As far along as before, and at the same height. The window keeps its size.
        assert_eq!(under_mouse(kept, at(1000, 20), at(1000, 26), monitor), rect(500, 6, 1500, 606));
        assert_eq!(under_mouse(kept, at(400, 20), at(420, 20), monitor), rect(220, 0, 1220, 600));
        for (x, y) in [(0, 0), (1, 45), (999, 10), (1999, 45)] {
            let (mouse, small) = (at(x + 30, y + 200), rect(5, 5, 640, 400));
            for (kept, monitor, mouse) in [(kept, monitor, mouse), (small, monitor, mouse), (kept, rect(-2000, -300, 0, 900), at(mouse.x - 2000, mouse.y - 300))] {
                let place = under_mouse(kept, at(x, y), mouse, monitor);
                assert!((place.left..place.right).contains(&mouse.x) && mouse.y - place.top == y, "{place:?} for {mouse:?}");
                assert_eq!((place.right - place.left, place.bottom - place.top), (kept.right - kept.left, kept.bottom - kept.top));
            }
        }
        // Windows counts it from the corner beside the taskbar, wherever that is.
        for work in [rect(0, 0, 2000, 1152), rect(0, 48, 2000, 1200), rect(62, 0, 2000, 1200)] {
            assert_eq!(on_screen(as_kept(kept, monitor, work), monitor, work), kept);
        }
    }

    #[test]
    fn a_maximized_window_stays_in_the_hand_wherever_it_is_taken() {
        let (at, size) = (|x, y| POINT { x, y }, (2000, 1152));
        // From the middle it is held in the middle, and from a corner in that corner.
        let kept = rect(700, 300, 1700, 900);
        assert_eq!(under_mouse_inside(kept, at(1000, 576), at(1000, 576), size), rect(500, 276, 1500, 876));
        assert_eq!(under_mouse_inside(kept, at(0, 0), at(0, 0), size), rect(0, 0, 1000, 600));
        // All of it stays within the screen, and with that its bar. There may be a taskbar or another monitor beside it.
        for (x, y) in [(0, 0), (3, 1151), (1999, 60), (1999, 1151), (700, 800)] {
            for (kept, corner) in [(kept, (0, 0)), (kept, (-2000, 48)), (rect(5, 5, 485, 161), (62, 0)), (rect(0, 0, 2000, 1152), (0, 0))] {
                let mouse = at(x + corner.0, y + corner.1);
                let place = under_mouse_inside(kept, at(x, y), mouse, size);
                assert!((place.left..place.right).contains(&mouse.x) && (place.top..place.bottom).contains(&mouse.y), "{place:?} for {mouse:?}");
                assert!(place.left >= corner.0 && place.top >= corner.1 && place.right <= corner.0 + 2001 && place.bottom <= corner.1 + 1153, "{place:?} for {mouse:?}");
                assert_eq!((place.right - place.left, place.bottom - place.top), (kept.right - kept.left, kept.bottom - kept.top));
            }
        }
        // The mouse may be somewhere else by now, and a window without a size has no middle.
        for (grip, size) in [(at(-50, 4000), size), (at(10, 10), (0, 0))] {
            let place = under_mouse_inside(kept, grip, at(10, 10), size);
            assert!((place.left..place.right).contains(&10) && (place.top..place.bottom).contains(&10), "{place:?}");
        }
    }

    /// How many pixels a frame had, and whether that was new.
    type Seen = ((u32, u32), bool);
    type During = Box<dyn FnOnce(HWND)>;

    /// Writes that down for every frame. Something may happen while it is drawn.
    struct Witness {
        hwnd: HWND,
        seen: Rc<RefCell<Vec<Seen>>>,
        during: Rc<RefCell<Option<During>>>,
        story: Rc<Story>,
    }

    /// What else becomes of a window.
    #[derive(Default)]
    struct Story {
        /// Happens when a frame is over, and before anything that is still waiting.
        later: RefCell<Option<During>>,
        /// Every frame in which somebody did something with the mouse.
        inputs: RefCell<Vec<Did>>,
        /// How often somebody has clicked at [`BUTTON`].
        clicks: Cell<u32>,
        /// How often it was asked whether the window may close.
        closings: Cell<u32>,
        /// The answer to that.
        may_close: Cell<bool>,
        /// What was dropped, and where.
        drops: RefCell<Vec<(Dropped, (f32, f32))>>,
        /// Nothing may be dropped for now.
        refuses: Cell<bool>,
        /// How much room it needs in every frame.
        stretch: Cell<Option<(f32, f32)>>,
        /// The ✕ of the window means something else than closing it.
        keeps: Cell<bool>,
    }

    const BUTTON: Rect = Rect { x: 0.0, y: 0.0, w: 300.0, h: 300.0 };

    /// What it was, and where the mouse was then.
    type Did = (&'static str, (f32, f32));

    impl View for Witness {
        fn frame(&mut self, ui: &mut Ui) {
            ui.s.stretch = self.story.stretch.get();
            ui.s.close_clicked &= !self.story.keeps.get();
            let clicked = ui.touch(1, BUTTON).clicked;
            self.story.clicks.set(self.story.clicks.get() + clicked as u32);
            let input = &ui.s.input;
            let up = if input.cancelled { "lost" } else { "up" };
            let all = [(input.pressed, "down"), (input.released, up), (input.right, "right"), (input.middle, "middle"), (input.back, "back")];
            let did = all.into_iter().chain([(input.forward, "forward"), (input.wheel != 0.0, "wheel")]);
            self.story.inputs.borrow_mut().extend(did.filter(|(is_it, _)| *is_it).map(|(_, name)| (name, input.mouse)));
            let during = self.during.take();
            if let Some(during) = during {
                during(self.hwnd);
            }
            if let Some(later) = self.story.later.take() {
                ui.later(later);
            }
            self.seen.borrow_mut().push((ui.c.pixels_in(ui.window()), ui.s.resized));
        }

        fn closing(&mut self) -> bool {
            self.story.closings.set(self.story.closings.get() + 1);
            self.story.may_close.get()
        }

        fn accepts_drop(&self) -> bool {
            !self.story.refuses.get()
        }

        fn dropped(&mut self, dropped: Dropped, at: (f32, f32)) {
            self.story.drops.borrow_mut().push((dropped, at));
        }
    }

    /// A real window that nobody gets to see.
    struct Hidden {
        window: Rc<Window>,
        seen: Rc<RefCell<Vec<Seen>>>,
        during: Rc<RefCell<Option<During>>>,
        story: Rc<Story>,
    }

    impl Hidden {
        fn new() -> Hidden {
            Hidden::with(Hidden::options())
        }

        fn options() -> Options {
            Options {
                title: String::new(),
                width: 640.0,
                height: 400.0,
                min: (100.0, 100.0),
                resizable: true,
                place: None,
                on_place: None,
                size: WindowSize::AsBefore,
                over: None,
                small: None,
            }
        }

        fn with(options: Options) -> Hidden {
            let (seen, during, story) = (Rc::default(), Rc::default(), Rc::<Story>::default());
            let view = |waker: Waker| Witness { hwnd: HWND(waker.0 as *mut c_void), seen: Rc::clone(&seen), during: Rc::clone(&during), story: story.clone() };
            let hwnd = create(options, |waker| Box::new(view(waker))).unwrap();
            let window = unsafe { window_of(hwnd) }.unwrap();
            window.resize();
            seen.borrow_mut().clear();
            Hidden { window, seen, during, story }
        }

        /// Draws a frame, and everything that comes of it, while `during` happens.
        fn draw(&self, during: impl FnOnce(HWND) + 'static) -> Vec<Seen> {
            *self.during.borrow_mut() = Some(Box::new(during));
            self.window.send(Event::Redraw);
            self.seen.take()
        }

        /// The same if something else happens right after that frame.
        fn draw_then(&self, during: impl FnOnce(HWND) + 'static, later: impl FnOnce(HWND) + 'static) {
            *self.story.later.borrow_mut() = Some(Box::new(later));
            self.draw(during);
            assert!(self.window.events.borrow().is_empty());
        }

        fn state<T>(&self, look: impl FnOnce(&State) -> T) -> T {
            look(&self.window.core.borrow().state)
        }
    }

    /// As Windows says it, but without what Windows itself does about it, such as moving the focus of whoever sits at this computer.
    fn tell(hwnd: HWND, message: u32, wparam: usize, lparam: isize) {
        unsafe { handle(hwnd, message, WPARAM(wparam), LPARAM(lparam)) };
    }

    /// The place of the mouse in a message, in pixels.
    fn spot(x: i16, y: i16) -> isize {
        (x as u16 as u32 | (y as u16 as u32) << 16) as i32 as isize
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            self.window.core.borrow_mut().canvas = None;
            let _ = unsafe { DestroyWindow(self.window.hwnd) };
            crate::gfx::shutdown();
        }
    }

    fn make_larger(hwnd: HWND, by: i32) {
        let mut old = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut old).unwrap();
            let (w, h) = (old.right - old.left + by, old.bottom - old.top + by);
            SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap();
        }
    }

    /// Asks for it as the viewers do.
    fn pin(hidden: &Hidden, on: bool) {
        hidden.window.core.borrow_mut().state.set_topmost = Some(on);
        hidden.draw(|_| {});
        // That is what the next frame shows.
        hidden.draw(|_| {});
    }

    /// Whether that comes true. When windows of other tests or programs find their places in the same moment, Windows may leave
    /// one where it was, but not each time.
    fn comes_true(attempt: impl Fn() -> bool) -> bool {
        (0..6).any(|_| attempt())
    }

    #[test]
    fn a_pinned_window_stays_above_the_others() {
        let hidden = Hidden::new();
        let hwnd = hidden.window.hwnd;
        // What Windows says, and what the page is told in the next frame.
        let after = |what: &dyn Fn()| {
            what();
            hidden.draw(|_| {});
            (is_topmost(hwnd), hidden.state(|s| s.topmost))
        };
        // Every window begins like any other.
        assert_eq!(after(&|| {}), (false, false));
        let place = || {
            let mut rect = RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rect) }.unwrap();
            rect
        };
        let before = (place(), unsafe { GetForegroundWindow() });
        assert!(comes_true(|| after(&|| pin(&hidden, true)) == (true, true)));
        assert_eq!(hidden.state(|s| s.set_topmost), None);
        assert_eq!((place(), unsafe { GetForegroundWindow() } == hwnd), (before.0, before.1 == hwnd));

        // Full screen comes and goes, and it is still there.
        for _ in 0..2 {
            let go = |on: bool| after(&|| hidden.window.set_fullscreen(on)) == (true, true) && hidden.state(|s| s.fullscreen) == on;
            assert!(comes_true(|| go(true) && go(false)));
        }
        assert_eq!(place(), before.0);
        // It can also be taken back in full screen.
        hidden.window.set_fullscreen(true);
        assert!(comes_true(|| after(&|| pin(&hidden, false)) == (false, false)));
        assert_eq!(after(&|| hidden.window.set_fullscreen(false)), (false, false));

        // What another program does is not said to come from here.
        let change = |on: bool| {
            set_topmost(hwnd, on);
        };
        assert!(comes_true(|| after(&|| change(true)) == (true, false)));
        assert!(comes_true(|| after(&|| pin(&hidden, true)) == (true, true) && after(&|| change(false)) == (false, false)));
    }

    /// Whether `upper` comes before `lower` on the way down through all windows. Those of other programs may go away or move while
    /// somebody is on the way, so it may take more than one attempt, and none of them goes on forever.
    fn is_above(upper: HWND, lower: HWND) -> bool {
        let is_met = || {
            let below = std::iter::successors(Some(upper), |window| unsafe { GetWindow(*window, GW_HWNDNEXT) }.ok());
            below.take(10_000).any(|window| window == lower)
        };
        (0..20).any(|_| is_met())
    }

    #[test]
    fn nothing_that_belongs_to_a_pinned_window_is_lost_behind_it() {
        let hidden = Hidden::new();
        let hwnd = hidden.window.hwnd;
        // As Windows opens its dialogs, before and after that.
        let dialog = || unsafe { CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), w!(""), WS_POPUP | WS_CAPTION, 0, 0, 50, 50, Some(hwnd), None, None, None) }.unwrap();
        assert!(comes_true(|| {
            pin(&hidden, false);
            let early = dialog();
            pin(&hidden, true);
            let all = [early, dialog()];
            let are_above = all.iter().all(|dialog| is_topmost(*dialog) && is_above(*dialog, hwnd));
            all.iter().for_each(|dialog| unsafe { DestroyWindow(*dialog) }.unwrap());
            are_above
        }));
        // Windows of this program that show how something goes on are not dialogs, and only lie over it.
        let over = |over: Option<isize>| {
            let options = Options { title: String::new(), width: 300.0, height: 200.0, min: (100.0, 100.0), resizable: false, place: None, on_place: None, size: WindowSize::AsBefore, over, small: None };
            let view = |waker: Waker| Witness { hwnd: HWND(waker.0 as *mut c_void), seen: Rc::default(), during: Rc::default(), story: Rc::default() };
            let own = create(options, |waker| Box::new(view(waker))).unwrap();
            let is_so = (is_topmost(own), is_above(own, hwnd));
            unsafe { DestroyWindow(own) }.unwrap();
            is_so
        };
        assert!(comes_true(|| over(Some(hwnd.0 as isize)) == (true, true)));
        assert!(!over(None).0);
        assert!(comes_true(|| {
            pin(&hidden, false);
            !is_topmost(hwnd) && !over(Some(hwnd.0 as isize)).0
        }));
    }

    #[test]
    fn a_new_size_in_the_middle_of_a_frame_is_not_lost() {
        let hidden = Hidden::new();
        let before = hidden.window.pixels().unwrap();
        for by in [60, -90, 1] {
            let old = hidden.window.pixels().unwrap();
            // Windows calls the window from within that function, as it does when another program has changed the size.
            let seen = hidden.draw(move |hwnd| make_larger(hwnd, by));
            let new = hidden.window.pixels().unwrap();
            assert_ne!(new, old);
            assert_eq!(seen, [(old, false), (new, true)]);
        }
        // The last one counts if there are several.
        let seen = hidden.draw(|hwnd| [5, 5, 19].into_iter().for_each(|by| make_larger(hwnd, by)));
        assert_eq!(seen.last(), Some(&(before, true)));
        assert_eq!(hidden.draw(|_| {}), [(before, false)]);
        // At any other time, there is one frame for it.
        make_larger(hidden.window.hwnd, 10);
        assert_eq!(hidden.seen.take(), [(hidden.window.pixels().unwrap(), true)]);
    }

    /// What it is opened for needs little, and nobody wants all other windows to be like that afterwards.
    #[test]
    fn a_small_window_grows_and_keeps_its_place_for_itself() {
        thread_local!(static SAVED: RefCell<Vec<([i32; 4], bool)>> = const { RefCell::new(Vec::new()) });
        let small = Small { width: 300.0, height: 160.0, min: (260.0, 140.0) };
        let on_place: Option<fn([i32; 4], bool)> = Some(|rect, zoomed| SAVED.with_borrow_mut(|all| all.push((rect, zoomed))));
        // Where the other windows are, on the monitor of whoever runs this.
        let area = unsafe { work_area(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY)) };
        let usual = [area.left + 40, area.top + 30, 900, 640];
        let begin = |place| Hidden::with(Options { place, on_place, small: Some(small), min: (400.0, 300.0), ..Hidden::options() });
        let rect = |hidden: &Hidden| {
            let mut rect = RECT::default();
            unsafe { GetWindowRect(hidden.window.hwnd, &mut rect).unwrap() };
            [rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top]
        };
        let least = |hidden: &Hidden| {
            let mut info = MINMAXINFO::default();
            tell(hidden.window.hwnd, WM_GETMINMAXINFO, 0, &mut info as *mut MINMAXINFO as isize);
            (info.ptMinTrackSize.x, info.ptMinTrackSize.y)
        };
        let content = |hidden: &Hidden| {
            let ((w, h), scale) = (hidden.window.pixels().unwrap(), hidden.window.scale());
            ((w as f32 / scale).round(), (h as f32 / scale).round())
        };
        let grow = |hidden: &Hidden| {
            hidden.window.core.borrow_mut().state.grow = true;
            hidden.window.send(Event::Redraw);
        };

        let hidden = begin(Some((usual, false)));
        assert_eq!(content(&hidden), (300.0, 160.0));
        let least_before = least(&hidden);
        // Whatever somebody does with it.
        make_larger(hidden.window.hwnd, 30);
        hidden.window.remember_place();
        assert!(SAVED.take().is_empty());
        grow(&hidden);
        assert_eq!(rect(&hidden), usual);
        let least_after = least(&hidden);
        assert!(least_after.0 > least_before.0 && least_after.1 > least_before.1, "{least_before:?} {least_after:?}");
        hidden.window.remember_place();
        assert_eq!(SAVED.take(), [(usual, false)]);
        // Only once, because from then on the size belongs to the user.
        make_larger(hidden.window.hwnd, -50);
        let own = rect(&hidden);
        grow(&hidden);
        assert_eq!((rect(&hidden), own[2]), (own, 850));
        drop(hidden);

        // There has never been another window.
        let hidden = begin(None);
        assert_eq!(content(&hidden), (300.0, 160.0));

        // It has more room as long as that is needed, wherever it is moved meanwhile.
        let stretch = |wanted| {
            hidden.story.stretch.set(wanted);
            hidden.window.send(Event::Redraw);
        };
        let before = rect(&hidden);
        for _ in 0..2 {
            stretch(Some((500.0, 350.0)));
            assert_eq!(content(&hidden), (500.0, 350.0));
        }
        unsafe { SetWindowPos(hidden.window.hwnd, None, before[0] + 7, before[1] - 9, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap() };
        stretch(None);
        assert_eq!(rect(&hidden), [before[0] + 7, before[1] - 9, before[2], before[3]]);
        // Somebody has chosen another size, and that is not taken away.
        stretch(Some((500.0, 350.0)));
        make_larger(hidden.window.hwnd, 20);
        let own = rect(&hidden);
        stretch(None);
        assert_eq!(rect(&hidden), own);
        // Nothing is made smaller for it.
        stretch(Some((200.0, 100.0)));
        stretch(None);
        assert_eq!(rect(&hidden), own);
        grow(&hidden);
        assert_eq!(content(&hidden), (640.0, 400.0));
        // Any other window has the size that the user gives it.
        stretch(Some((900.0, 600.0)));
        assert_eq!(content(&hidden), (640.0, 400.0));
    }

    #[test]
    fn every_frame_is_as_large_as_the_window() {
        let hidden = Hidden::new();
        let (size, scale) = (hidden.window.pixels().unwrap(), hidden.window.scale());
        // However it came to that, and although nobody says anything about it.
        for (width, height, wrong) in [(size.0 + 400, size.1 + 200, scale), (size.0, size.1, scale * 2.0), (30, 20, scale)] {
            hidden.window.core.borrow_mut().canvas.as_mut().unwrap().resize(width, height, wrong).unwrap();
            assert_eq!(hidden.draw(|_| {}), [(size, true)]);
            assert!(hidden.window.core.borrow().canvas.as_ref().unwrap().fits(size, scale));
            assert_eq!(hidden.draw(|_| {}), [(size, false)]);
        }
    }

    #[test]
    fn what_happens_in_the_middle_of_a_frame_is_not_forgotten() {
        let hidden = Hidden::new();
        let state = |look: fn(&State) -> bool| hidden.state(look);
        hidden.window.change(|state| (state.active_window, state.input.down, state.input.dragging) = (true, true, true));
        assert!(state(|s| s.active_window && s.input.down && s.input.dragging));

        let seen = hidden.draw(|hwnd| {
            unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(WA_INACTIVE as usize)), None) };
        });
        assert_eq!((seen.len(), state(|s| s.active_window)), (2, false));
        hidden.draw(|hwnd| unsafe { window_of(hwnd) }.unwrap().button_lost());
        assert!(state(|s| !s.input.down));
        // The files were taken somewhere else.
        hidden.draw(|hwnd| assert!(!drag_event(hwnd, None, None)));
        assert!(state(|s| !s.input.dragging));
    }

    #[test]
    fn a_picture_from_a_page_gets_to_the_window() {
        use crate::dragdrop::tests::{drop_on, page, png, Offer};
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE};
        let _com = crate::shell::ShellThread::new();
        let hidden = Hidden::new();
        let at = hidden.window.to_dips(POINT { x: 5, y: 5 });
        assert_eq!(drop_on(hidden.window.hwnd, page("a.png", &png())), (DROPEFFECT_COPY, DROPEFFECT_COPY));
        let mut drops = hidden.story.drops.take();
        let Some((Dropped::Picture(name, picture), place)) = drops.pop() else { panic!() };
        assert!(name == "a.png" && *picture == png() && place == at && drops.is_empty() && hidden.state(|s| !s.input.dragging));
        // Nobody asks the window about anything else, and nothing stays behind that it would wait for.
        assert_eq!(drop_on(hidden.window.hwnd, Offer::default()), (DROPEFFECT_NONE, DROPEFFECT_NONE));
        assert!(hidden.story.drops.take().is_empty() && hidden.state(|s| !s.input.dragging));
    }

    /// It has to be let go to learn why, but nobody may believe that something was copied.
    #[test]
    fn a_picture_from_a_page_that_does_not_come_is_not_copied() {
        use crate::dragdrop::tests::{drop_on, page, Offer};
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE};
        let _com = crate::shell::ShellThread::new();
        let hidden = Hidden::new();
        for offer in [Offer { address: Some("https://example.com"), ..Default::default() }, page("a.png", b"<html>404</html>"), page("a.png", b"")] {
            assert_eq!(drop_on(hidden.window.hwnd, offer), (DROPEFFECT_COPY, DROPEFFECT_NONE));
            let drops = hidden.story.drops.take();
            assert!(matches!(drops.as_slice(), [(Dropped::Nothing(why), _)] if !why.is_empty()) && hidden.state(|s| !s.input.dragging));
        }
        // Real files are what they always were.
        let files = vec![std::path::PathBuf::from(r"C:\a.zip")];
        assert_eq!(drop_on(hidden.window.hwnd, Offer { files: Some(files.clone()), ..Default::default() }), (DROPEFFECT_COPY, DROPEFFECT_COPY));
        assert!(matches!(hidden.story.drops.take().as_slice(), [(Dropped::Files(dropped), _)] if *dropped == files));
    }

    /// What it would not take is not even read.
    #[test]
    fn nobody_reads_what_the_window_does_not_take() {
        use crate::dragdrop::tests::{drop_while, page, png};
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE};
        let _com = crate::shell::ShellThread::new();
        let hidden = Hidden::new();
        let drop_here = |meanwhile: &dyn Fn()| {
            let offer = page("a.png", &png());
            let asked = offer.asked.clone();
            let said = drop_while(hidden.window.hwnd, offer, || {
                assert!(hidden.state(|s| s.input.dragging));
                meanwhile();
            });
            assert!(hidden.state(|s| !s.input.dragging));
            let count = asked.lock().unwrap().len();
            (said, count, hidden.story.drops.take().len())
        };
        assert_eq!(drop_here(&|| {}), ((DROPEFFECT_COPY, DROPEFFECT_COPY), 3, 1));
        // A question has come up in the window in the meantime.
        assert_eq!(drop_here(&|| hidden.story.refuses.set(true)), ((DROPEFFECT_COPY, DROPEFFECT_NONE), 0, 0));
    }
    /// The first of two comes in the middle of a frame, and the other one when that is over but the first one still waits.
    #[test]
    fn the_last_word_counts() {
        let hidden = Hidden::new();
        for (first, last) in [(WA_INACTIVE, WA_ACTIVE), (WA_ACTIVE, WA_INACTIVE)] {
            // Whatever it was before.
            for before in [false, true] {
                hidden.window.change(move |state| state.active_window = before);
                hidden.draw_then(move |hwnd| tell(hwnd, WM_ACTIVATE, first as usize, 0), move |hwnd| tell(hwnd, WM_ACTIVATE, last as usize, 0));
                assert_eq!(hidden.state(|s| s.active_window), last == WA_ACTIVE, "{first} and then {last}, from {before}");
            }
        }

        // Files leave and come back.
        assert!(drag_event(hidden.window.hwnd, Some(POINT { x: 5, y: 5 }), None));
        assert!(hidden.state(|s| s.input.dragging));
        let back = POINT { x: 70, y: 90 };
        hidden.draw_then(|hwnd| assert!(!drag_event(hwnd, None, None)), move |hwnd| assert!(drag_event(hwnd, Some(back), None)));
        assert_eq!(hidden.state(|s| (s.input.dragging, s.input.mouse)), (true, hidden.window.to_dips(back)));

        // Something else takes the mouse away, and then a button goes down again. That is not let go in the same frame.
        let at = |x, y| hidden.window.mouse_at(LPARAM(spot(x, y)));
        tell(hidden.window.hwnd, WM_LBUTTONDOWN, 0, spot(20, 30));
        hidden.story.inputs.take();
        hidden.draw_then(|hwnd| tell(hwnd, WM_CAPTURECHANGED, 0, 0), |hwnd| tell(hwnd, WM_LBUTTONDOWN, 0, spot(50, 60)));
        assert_eq!(hidden.state(|s| (s.input.down, s.input.mouse)), (true, at(50, 60)));
        assert!(hidden.window.pressed.get());
        let frames = |inputs: Vec<Did>| inputs.into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(frames(hidden.story.inputs.take()), ["lost", "down"]);
        // Neither does that happen if no frame has been drawn in between.
        tell(hidden.window.hwnd, WM_CAPTURECHANGED, 0, 0);
        tell(hidden.window.hwnd, WM_LBUTTONDOWN, 0, spot(7, 8));
        assert_eq!((frames(hidden.story.inputs.take()), hidden.state(|s| s.input.down)), (vec!["lost", "down"], true));
        tell(hidden.window.hwnd, WM_LBUTTONUP, 0, spot(7, 8));
    }

    #[test]
    fn nobody_clicks_by_losing_the_mouse() {
        let hidden = Hidden::new();
        let (hwnd, clicks) = (hidden.window.hwnd, || hidden.story.clicks.take());
        let lose = |hwnd| {
            tell(hwnd, WM_LBUTTONDOWN, 0, spot(20, 30));
            tell(hwnd, WM_CAPTURECHANGED, 0, 0);
            // The mouse is still there, and has not even moved.
            tell(hwnd, WM_MOUSEMOVE, 0, spot(20, 30));
        };
        let click = || {
            tell(hwnd, WM_LBUTTONDOWN, 0, spot(20, 30));
            tell(hwnd, WM_LBUTTONUP, 0, spot(20, 30));
        };
        lose(hwnd);
        hidden.draw(|_| {});
        assert_eq!((clicks(), hidden.state(|s| (s.input.down, s.input.mouse))), (0, (false, hidden.window.mouse_at(LPARAM(spot(20, 30))))));
        // The button does come up some time, but nobody was waiting for that any more.
        tell(hwnd, WM_LBUTTONUP, 0, spot(20, 30));
        assert_eq!(clicks(), 0);
        click();
        assert_eq!(clicks(), 1);

        // All of it in the middle of a frame.
        hidden.draw(lose);
        assert_eq!(clicks(), 0);
        click();
        assert_eq!(clicks(), 1);
    }

    #[test]
    fn every_click_is_where_the_mouse_was() {
        let hidden = Hidden::new();
        let at = |x, y| hidden.window.mouse_at(LPARAM(spot(x, y)));
        hidden.draw(|hwnd| {
            tell(hwnd, WM_RBUTTONUP, 0, spot(100, 200));
            tell(hwnd, WM_MOUSEMOVE, 0, spot(1, 1));
            tell(hwnd, WM_RBUTTONUP, 0, spot(30, 40));
            tell(hwnd, WM_LBUTTONDOWN, 0, spot(50, 60));
            tell(hwnd, WM_LBUTTONUP, 0, spot(70, 80));
            tell(hwnd, WM_MBUTTONUP, 0, spot(90, 10));
            tell(hwnd, WM_XBUTTONUP, 1 << 16, spot(11, 12));
            tell(hwnd, WM_XBUTTONUP, 2 << 16, spot(13, 14));
            tell(hwnd, WM_MOUSELEAVE, 0, 0);
        });
        let clicks = [("right", at(100, 200)), ("right", at(30, 40)), ("down", at(50, 60)), ("up", at(70, 80)), ("middle", at(90, 10))];
        assert_eq!(hidden.story.inputs.take(), [clicks.as_slice(), &[("back", at(11, 12)), ("forward", at(13, 14))]].concat());
        // In the end, the mouse has left.
        assert_eq!(hidden.state(|s| s.input.mouse), State::default().input.mouse);

        // Keys count as they were at the time as well.
        let (held, window) = (Held { ctrl: true, shift: true }, &hidden.window);
        window.events.borrow_mut().push_back((held, Event::Mouse(Press::Right, at(2, 3))));
        let mut core = window.core.borrow_mut();
        let (held, event) = window.events.borrow_mut().pop_front().unwrap();
        window.apply(&mut core, held, event);
        assert_eq!((core.state.input.ctrl, core.state.input.shift, core.state.input.mouse), (true, true, at(2, 3)));
    }

    #[test]
    fn the_wheel_and_the_buttons_of_the_window_wait_for_their_turn() {
        let hidden = Hidden::new();
        let turn = |notches: i16| ((notches * 120) as u16 as usize) << 16;
        // Several notches add up, in the place of the last one.
        let place = POINT { x: 33, y: 44 };
        let frames = hidden.draw(move |hwnd| {
            tell(hwnd, WM_MOUSEWHEEL, turn(1), spot(9, 9));
            tell(hwnd, WM_MOUSEWHEEL, turn(2), spot(33, 44));
        });
        assert_eq!((frames.len(), hidden.story.inputs.take()), (2, vec![("wheel", hidden.window.to_dips(place))]));

        let posted = || {
            let mut message = MSG::default();
            let is_there = unsafe { PeekMessageW(&mut message, Some(hidden.window.hwnd), WM_SYSCOMMAND, WM_SYSCOMMAND, PM_REMOVE) };
            is_there.as_bool().then_some(message.wParam.0 as u32)
        };
        let caption = |hidden: &Hidden| hidden.state(|s| (s.input.caption, s.input.caption_down, s.input.on_bar));
        // All of a click in the middle of one frame.
        hidden.draw(|hwnd| {
            tell(hwnd, WM_NCLBUTTONDOWN, HTMINBUTTON as usize, 0);
            tell(hwnd, WM_NCLBUTTONUP, HTMINBUTTON as usize, 0);
        });
        assert_eq!((posted(), posted(), caption(&hidden)), (Some(SC_MINIMIZE), None, (Some(Caption::Minimize), None, false)));
        // It went down on another button, or the mouse was gone in between.
        hidden.draw(|hwnd| {
            tell(hwnd, WM_NCLBUTTONDOWN, HTMINBUTTON as usize, 0);
            tell(hwnd, WM_NCLBUTTONUP, HTCLOSE as usize, 0);
            tell(hwnd, WM_NCLBUTTONDOWN, HTCLOSE as usize, 0);
            tell(hwnd, WM_NCMOUSELEAVE, 0, 0);
            tell(hwnd, WM_NCLBUTTONUP, HTCLOSE as usize, 0);
            tell(hwnd, WM_NCMOUSELEAVE, 0, 0);
        });
        assert_eq!((posted(), caption(&hidden)), (None, (None, None, false)));
    }

    /// Nobody may ever be locked in, so that is only up to the content where its own button is clicked.
    #[test]
    fn only_the_button_of_the_window_can_mean_something_else() {
        let hidden = Hidden::new();
        let hwnd = hidden.window.hwnd;
        let posted = |kind: u32| {
            let mut message = MSG::default();
            let is_there = unsafe { PeekMessageW(&mut message, Some(hwnd), kind, kind, PM_REMOVE) };
            is_there.as_bool().then_some(message.wParam.0 as u32)
        };
        let click = |hit: u32| [WM_NCLBUTTONDOWN, WM_NCLBUTTONUP].into_iter().for_each(|message| tell(hwnd, message, hit as usize, 0));
        for keeps in [false, true] {
            hidden.story.keeps.set(keeps);
            click(HTCLOSE);
            assert_eq!((posted(WM_SYSCOMMAND), posted(WM_SYSCOMMAND)), ((!keeps).then_some(SC_CLOSE), None));
            // The same in the middle of a frame.
            hidden.draw(move |hwnd| [WM_NCLBUTTONDOWN, WM_NCLBUTTONUP].into_iter().for_each(|message| tell(hwnd, message, HTCLOSE as usize, 0)));
            assert_eq!((posted(WM_SYSCOMMAND), posted(WM_SYSCOMMAND)), ((!keeps).then_some(SC_CLOSE), None));
            assert!(!hidden.state(|s| s.close_clicked) && posted(WM_CLOSE).is_none());
            click(HTMINBUTTON);
            assert_eq!(posted(WM_SYSCOMMAND), Some(SC_MINIMIZE));

            // Alt+F4 and the taskbar, and the end of Windows: all of that goes on to Windows, or asks as always.
            let asked = hidden.story.closings.get();
            let is_left_to_windows = |message, wparam: u32| unsafe { handle(hwnd, message, WPARAM(wparam as usize), LPARAM(0)) }.is_none();
            assert!(is_left_to_windows(WM_SYSCOMMAND, SC_CLOSE) && is_left_to_windows(WM_QUERYENDSESSION, 0));
            tell(hwnd, WM_CLOSE, 0, 0);
            assert_eq!(hidden.story.closings.get(), asked + 1);
        }
    }

    #[test]
    fn whoever_cannot_be_asked_has_not_refused_to_close() {
        let hidden = Hidden::new();
        let posted = || {
            let mut message = MSG::default();
            unsafe { PeekMessageW(&mut message, Some(hidden.window.hwnd), WM_CLOSE, WM_CLOSE, PM_REMOVE) }.as_bool()
        };
        hidden.draw(|hwnd| tell(hwnd, WM_CLOSE, 0, 0));
        // Once more, as soon as the frame is over.
        assert_eq!((hidden.story.closings.get(), posted(), posted()), (0, true, false));
        // That is the answer, and nobody asks again.
        tell(hidden.window.hwnd, WM_CLOSE, 0, 0);
        assert_eq!((hidden.story.closings.get(), posted()), (1, false));
        hidden.draw(|_| {});
        assert_eq!((hidden.story.closings.get(), posted()), (1, false));
    }

    /// Writing that down may take seconds on a slow drive.
    #[test]
    fn nobody_sees_a_window_while_its_place_is_written_down() {
        thread_local! {
            static CLOSING: Cell<isize> = const { Cell::new(0) };
            /// Its place, whether it was maximized, and whether somebody could see it at that time.
            static SAVED: RefCell<Vec<([i32; 4], bool, bool)>> = const { RefCell::new(Vec::new()) };
        }
        let is_shown = |hwnd: HWND| unsafe { IsWindowVisible(hwnd) }.as_bool();
        let on_place: Option<fn([i32; 4], bool)> = Some(|rect, zoomed| {
            let is_shown = unsafe { IsWindowVisible(HWND(CLOSING.get() as *mut c_void)) }.as_bool();
            SAVED.with_borrow_mut(|all| all.push((rect, zoomed, is_shown)));
        });
        let area = unsafe { work_area(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY)) };
        let usual = [area.left + 40, area.top + 30, 900, 640];
        let compact = |window: &Window| window.compact(Some(Small { width: 300.0, height: 160.0, min: (260.0, 140.0) }));
        let minimize = |window: &Window| {
            let _ = unsafe { ShowWindow(window.hwnd, SW_SHOWMINNOACTIVE) };
        };
        // What becomes of the window before it is closed, and whether it is maximized the next time.
        type Before<'a> = (&'a str, &'a dyn Fn(&Window), bool);
        let all: [Before; 7] = [
            ("as it was", &|_| {}, false),
            ("minimized", &|window| minimize(window), false),
            ("full screen", &|window| window.set_fullscreen(true), false),
            ("full screen, maximized before", &|window| (window.set_fullscreen(true), window.zoom_after_fullscreen(true)).1, true),
            // Nobody has maximized it, so that is not remembered.
            ("full screen, lent", &|window| (window.set_fullscreen(true), window.lend(true)).1, false),
            ("compact", &compact, false),
            ("compact and minimized", &|window| (compact(window), minimize(window)).1, false),
        ];
        for (name, before, zoomed) in all {
            let hidden = Hidden::with(Options { place: Some((usual, false)), on_place, ..Hidden::options() });
            let hwnd = hidden.window.hwnd;
            CLOSING.set(hwnd.0 as isize);
            // To Windows it is a window that is shown, but nothing of it gets to the screen or takes the keyboard.
            let cloak = BOOL(1);
            unsafe { DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &cloak as *const BOOL as _, 4) }.unwrap();
            before(&hidden.window);
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNA) };
            assert!(is_shown(hwnd), "{name}");
            // Whoever is not ready to close stays there, and nothing is written down.
            tell(hwnd, WM_CLOSE, 0, 0);
            assert!(is_shown(hwnd) && SAVED.take().is_empty(), "{name}");

            hidden.story.may_close.set(true);
            hidden.seen.take();
            tell(hwnd, WM_CLOSE, 0, 0);
            assert_eq!(SAVED.take(), [(usual, zoomed, false)], "{name}");
            // It was asked once, and nothing has been drawn after the answer.
            assert_eq!((hidden.story.closings.get(), hidden.seen.take().len(), hidden.window.gone.get()), (2, 0, true), "{name}");
        }
    }

    #[test]
    fn animations_take_as_long_on_slow_computers() {
        for frame in [1.0 / 144.0, 1.0 / 60.0, 0.1, 0.2] {
            assert_eq!(step(frame, true), frame);
        }
        // Not everything at once, even if a frame takes very long.
        assert_eq!((step(0.25, true), step(0.6, true)), (0.2, 0.2));
        // After standing still, the time until now does not count.
        assert_eq!((step(0.1, false), step(5.0, false), step(5.0, true)), (1.0 / 30.0, 1.0 / 30.0, 1.0 / 30.0));
        assert_eq!(step(0.01, false), 0.01);
    }

    #[test]
    fn the_mouse_can_be_outside_of_the_window() {
        let at = |x: i16, y: i16| mouse_in(LPARAM((x as u16 as u32 | (y as u16 as u32) << 16) as i32 as isize));
        assert_eq!(at(300, 40), (300.0, 40.0));
        // While something is pulled out to the upper left.
        assert_eq!(at(-7, -20), (-7.0, -20.0));
    }
}
