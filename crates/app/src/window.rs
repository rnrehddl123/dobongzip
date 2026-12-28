//! Top-level windows with a frame of their own, drawn on demand.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use dz_engine::lang::tr;
use windows::core::{w, Result, HSTRING, PCWSTR};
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
use crate::dragdrop;
use crate::gfx::{forget_device, Canvas, Color, Rect, Shown};
use crate::session;
use crate::theme::{Theme, DARK, LIGHT};
use crate::ui::{Caption, Cursor, Frame, Key, State, Ui};

/// Content of a window.
pub trait View {
    fn frame(&mut self, ui: &mut Ui);

    /// The user wants to close the window. False keeps it open.
    fn closing(&mut self) -> bool {
        true
    }

    /// Files were dropped on the window.
    fn dropped(&mut self, _files: Vec<PathBuf>, _at: (f32, f32)) {}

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
}

enum Event {
    MouseDown { double: bool },
    MouseUp,
    Right,
    Middle,
    Back,
    Forward,
    Key(Key),
    Text(String),
    Composing(String),
    CaptionUp(Caption),
    Dropped(Vec<PathBuf>, (f32, f32)),
    /// Only redraw.
    Redraw,
}

struct Core {
    view: Box<dyn View>,
    canvas: Option<Canvas>,
    state: State,
    started: Instant,
    last: Instant,
    /// Consecutive slow animated frames on a weak integrated GPU.
    slow_frames: u8,
}

struct Window {
    hwnd: HWND,
    core: RefCell<Core>,
    /// Input that arrived while a frame was being drawn.
    events: RefCell<VecDeque<Event>>,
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
    dark: Cell<Option<bool>>,
    /// What its frame was made for.
    design: Cell<Option<Design>>,
    /// Windows has destroyed it.
    gone: Cell<bool>,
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
        let rect = initial_place(&options, style);
        let title = HSTRING::from(options.title.as_str());
        let (size, was_zoomed) = (options.size, options.place.is_some_and(|p| p.1));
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
        let now = Instant::now();
        let window = Rc::new(Window {
            hwnd,
            core: RefCell::new(Core { view: make(Waker::new(hwnd)), canvas: None, state: State::default(), started: now, last: now, slow_frames: 0 }),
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
        Ok(hwnd)
    }
}

/// Text for the taskbar and the window switcher; the window itself does not show it.
pub fn set_title(hwnd: HWND, title: &str) {
    let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(title)) };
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

/// Centered on the monitor with the mouse, or where the window was last time if that is still visible.
unsafe fn initial_place(options: &Options, style: WINDOW_STYLE) -> RECT {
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
            if x >= area.left - 16 && y >= area.top - 16 && x + w <= area.right + 16 && y + h <= area.bottom + 16 {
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
    let w = ((options.width * scale) as i32 + border.0).min(area.right - area.left);
    let h = ((options.height * scale) as i32 + border.1).min(area.bottom - area.top);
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

/// Position of the mouse in a message, in pixels of the client area.
fn mouse_in(lparam: LPARAM) -> (f32, f32) {
    (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32)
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

/// Reports files hovering over or dropped on a window. Used by the drop target.
pub fn drag_event(hwnd: HWND, screen: Option<POINT>, files: Option<Vec<PathBuf>>) -> bool {
    let Some(window) = (unsafe { window_of(hwnd) }) else { return false };
    let mut accepts = false;
    let at = screen.map(|p| window.to_dips(p));
    if let Ok(mut core) = window.core.try_borrow_mut() {
        accepts = core.view.accepts_drop();
        core.state.input.dragging = accepts && screen.is_some() && files.is_none();
        match at {
            Some(at) => core.state.input.mouse = at,
            None => core.state.input.leave(),
        }
    }
    match (files, at) {
        (Some(files), Some(at)) if accepts => window.send(Event::Dropped(files, at)),
        _ => window.invalidate(),
    }
    accepts
}

impl Window {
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
    fn mouse_at(&self, lparam: LPARAM) {
        let scale = self.scale();
        if let Ok(mut core) = self.core.try_borrow_mut() {
            let (x, y) = mouse_in(lparam);
            core.state.input.mouse = (x / scale, y / scale);
            core.state.input.on_bar = false;
        }
    }

    fn resize(&self) {
        let mut rect = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut rect) };
        if rect.right <= 0 || rect.bottom <= 0 {
            return;
        }
        if let Ok(mut core) = self.core.try_borrow_mut() {
            core.state.resized = true;
            let scale = self.scale();
            if let Some(mut canvas) = core.canvas.take() {
                match canvas.resize(rect.right as u32, rect.bottom as u32, scale) {
                    Ok(()) => core.canvas = Some(canvas),
                    Err(_) => forget_device(Some(&canvas)),
                }
            }
        }
        self.send(Event::Redraw);
    }

    /// Queues an event and handles everything that is waiting, one frame per event.
    fn send(&self, event: Event) {
        self.events.borrow_mut().push_back(event);
        loop {
            // Called from within a frame: the outer call picks the event up.
            let Ok(mut core) = self.core.try_borrow_mut() else { return };
            let Some(event) = self.events.borrow_mut().pop_front() else { break };
            self.apply(&mut core, event);
            self.draw(&mut core);
            let later = std::mem::take(&mut core.state.later);
            let outgoing = core.view.take_drag();
            let close = std::mem::take(&mut core.state.close);
            let (lend, fullscreen) = (core.state.lend.take(), core.state.set_fullscreen.take());
            drop(core);
            if let Some(on) = lend {
                self.lend(on);
            }
            if let Some(on) = fullscreen {
                self.set_fullscreen(on);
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
            if close {
                let _ = unsafe { PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
        }
    }

    /// The mouse button came up somewhere else, such as at the end of a drag.
    fn button_lost(&self) {
        self.pressed.set(false);
        if let Ok(mut core) = self.core.try_borrow_mut() {
            core.state.input.down = false;
            core.state.input.released = true;
            core.state.input.leave();
        }
        self.invalidate();
    }

    fn apply(&self, core: &mut Core, event: Event) {
        let input = &mut core.state.input;
        input.ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        input.shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
        match event {
            Event::MouseDown { double } => {
                input.down = true;
                input.pressed = true;
                input.double = double;
            }
            Event::MouseUp => {
                input.released = input.down;
                input.down = false;
            }
            Event::Right => input.right = true,
            Event::Middle => input.middle = true,
            Event::Back => input.back = true,
            Event::Forward => input.forward = true,
            Event::Key(key) => input.keys.push(key),
            Event::Text(text) => {
                input.composing.clear();
                input.text.push_str(&text);
            }
            Event::Composing(text) => input.composing = text,
            Event::CaptionUp(kind) => self.caption_clicked(kind),
            Event::Dropped(files, at) => core.view.dropped(files, at),
            Event::Redraw => {}
        }
    }

    fn draw(&self, core: &mut Core) {
        if core.canvas.is_none() {
            let mut rect = RECT::default();
            let _ = unsafe { GetClientRect(self.hwnd, &mut rect) };
            match Canvas::for_window(self.hwnd, rect.right.max(1) as u32, rect.bottom.max(1) as u32, self.scale()) {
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
        core.state.monitor = self.monitor_size();
        let design = design();
        if self.design.get() != Some(design) {
            self.apply_frame();
        }
        core.state.style = design.style();
        let own = core.view.backdrop();
        let theme = own.map_or(if is_dark() { DARK } else { LIGHT }, |(_, theme)| theme);
        if self.dark.replace(Some(theme.dark)) != Some(theme.dark) {
            let value = theme.dark as i32;
            let _ = unsafe { DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &value as *const i32 as _, 4) };
        }
        let canvas = core.canvas.as_ref().unwrap();
        let draw_start = Instant::now();
        canvas.begin(own.map_or_else(|| ground(design, has_mica(), &theme), |(color, _)| color));
        let mut ui = Ui::begin(canvas, theme, &mut core.state);
        core.view.frame(&mut ui);
        ui.end();
        let result = canvas.end(true);
        if core.state.animating && !canvas.is_software() {
            if draw_start.elapsed().as_millis() >= 28 {
                core.slow_frames = core.slow_frames.saturating_add(1);
                if core.slow_frames >= 4 {
                    canvas.set_fast_draw(true);
                }
            } else {
                core.slow_frames = 0;
            }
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
                if core.state.animating && shown == Shown::Visible && !minimized {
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
        let over = |list: &[Rect]| list.iter().any(|r| r.contains(point));
        if over(&frame.drag) && !over(&frame.solid) && self.before_fullscreen.get().is_none() {
            HTCAPTION
        } else {
            HTCLIENT
        }
    }

    fn set_caption(&self, hover: Option<Caption>, down: Option<Option<Caption>>) {
        if let Ok(mut core) = self.core.try_borrow_mut() {
            core.state.input.caption = hover;
            if let Some(down) = down {
                core.state.input.caption_down = down;
            }
        }
        self.invalidate();
    }

    fn remember_place(&self) {
        let Some(save) = self.options.on_place else { return };
        let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let mut rect = RECT::default();
        unsafe {
            let mut zoomed = IsZoomed(self.hwnd).as_bool();
            let info = monitor_info(self.hwnd);
            if let Some((style, before)) = self.before_fullscreen.get() {
                rect = on_screen(before.rcNormalPosition, info.rcMonitor, info.rcWork);
                zoomed = style & WS_MAXIMIZE.0 as isize != 0;
            } else if zoomed || IsIconic(self.hwnd).as_bool() {
                let _ = GetWindowPlacement(self.hwnd, &mut placement);
                rect = on_screen(placement.rcNormalPosition, info.rcMonitor, info.rcWork);
            } else {
                let _ = GetWindowRect(self.hwnd, &mut rect);
            }
            save([rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top], zoomed && !self.lent.get());
        }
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
            if let Ok(mut core) = window.core.try_borrow_mut() {
                core.state.input.leave();
                core.state.input.on_bar = caption.is_some() || matches!(wparam.0 as u32, HTCAPTION | HTTOP | HTTOPLEFT | HTTOPRIGHT);
            }
            window.set_caption(caption, None);
            None
        }
        WM_NCMOUSELEAVE => {
            window.tracking_caption.set(false);
            if let Ok(mut core) = window.core.try_borrow_mut() {
                core.state.input.on_bar = false;
            }
            window.set_caption(None, Some(None));
            None
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if caption_of(wparam.0).is_some() => {
            window.set_caption(caption_of(wparam.0), Some(caption_of(wparam.0)));
            Some(0)
        }
        WM_NCLBUTTONUP if caption_of(wparam.0).is_some() => {
            let up = caption_of(wparam.0);
            let down = window.core.try_borrow().ok().and_then(|c| c.state.input.caption_down);
            window.set_caption(up, Some(None));
            if let (Some(kind), true) = (up, up == down) {
                window.send(Event::CaptionUp(kind));
            }
            Some(0)
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            let scale = window.scale();
            let (frame_x, frame_y) = frame_size(GetDpiForWindow(hwnd));
            info.ptMinTrackSize.x = (window.options.min.0 * scale) as i32 + frame_x * 2;
            info.ptMinTrackSize.y = (window.options.min.1 * scale) as i32 + frame_y;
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
            if let Ok(mut core) = window.core.try_borrow_mut() {
                core.state.active_window = is_active;
            }
            if is_active {
                look_up_design();
            }
            window.invalidate();
            None
        }
        WM_SETTINGCHANGE => {
            // Somebody may have turned off transparency.
            MICA.set(None);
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
            window.mouse_at(lparam);
            window.invalidate();
            Some(0)
        }
        WM_MOUSELEAVE => {
            window.tracking.set(false);
            if let Ok(mut core) = window.core.try_borrow_mut() {
                // Something that is being pulled stays in the hand.
                if !core.state.input.down {
                    core.state.input.leave();
                }
            }
            window.invalidate();
            Some(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            window.pressed.set(true);
            SetCapture(hwnd);
            window.mouse_at(lparam);
            window.send(Event::MouseDown { double: message == WM_LBUTTONDBLCLK });
            Some(0)
        }
        WM_LBUTTONUP => {
            // Letting go of the mouse on purpose is reported like losing it.
            window.pressed.set(false);
            let _ = ReleaseCapture();
            window.mouse_at(lparam);
            window.send(Event::MouseUp);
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
            window.mouse_at(lparam);
            window.send(Event::Right);
            Some(0)
        }
        WM_MBUTTONUP => {
            window.mouse_at(lparam);
            window.send(Event::Middle);
            Some(0)
        }
        WM_XBUTTONUP => {
            window.mouse_at(lparam);
            window.send(if (wparam.0 >> 16) as u16 == 1 { Event::Back } else { Event::Forward });
            Some(1)
        }
        WM_MOUSEWHEEL => {
            // A fast wheel reports more often than the screen refreshes, so these add up until the next frame.
            let at = window.to_dips(POINT { x: lparam.0 as i16 as i32, y: (lparam.0 >> 16) as i16 as i32 });
            if let Ok(mut core) = window.core.try_borrow_mut() {
                core.state.input.wheel -= (wparam.0 >> 16) as i16 as f32 / 120.0;
                core.state.input.mouse = at;
            }
            window.invalidate();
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
            let close = window.core.try_borrow_mut().is_ok_and(|mut core| core.view.closing());
            if close {
                window.remember_place();
                let _ = DestroyWindow(hwnd);
            } else {
                window.invalidate();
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
