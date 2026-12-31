//! Immediate-mode user interface: every frame the view draws its widgets and reacts to input in one go.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::edit::Edit;
use crate::gfx::{Align, Canvas, Color, Font, Rect};
use crate::style::UiStyle;
use crate::theme::{icon, Theme, BODY, SMALL, STRONG};

pub type Id = u64;

pub fn id(parts: impl Hash) -> Id {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    pub code: u16,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    /// It is being held down, so nobody has pressed it again.
    pub again: bool,
}

const OUTSIDE: (f32, f32) = (-1e4, -1e4);

/// What happened since the last frame.
pub struct Input {
    pub mouse: (f32, f32),
    pub down: bool,
    pub pressed: bool,
    pub released: bool,
    /// Nobody has let go of the button. Something else has taken the mouse away, so whatever was held is let go, but not clicked.
    pub cancelled: bool,
    pub double: bool,
    pub right: bool,
    pub middle: bool,
    pub back: bool,
    pub forward: bool,
    /// Notches; positive scrolls down.
    pub wheel: f32,
    pub keys: Vec<Key>,
    pub text: String,
    /// Unfinished syllable of the input method.
    pub composing: String,
    pub ctrl: bool,
    pub shift: bool,
    /// Caption button under the mouse, reported by the window frame.
    pub caption: Option<Caption>,
    pub caption_down: Option<Caption>,
    /// The mouse is on the title bar, which belongs to the system, so its position is not known.
    pub on_bar: bool,
    /// Files are being dragged over the window.
    pub dragging: bool,
}

impl Default for Input {
    fn default() -> Self {
        Input {
            mouse: OUTSIDE,
            down: false,
            pressed: false,
            released: false,
            cancelled: false,
            double: false,
            right: false,
            middle: false,
            back: false,
            forward: false,
            wheel: 0.0,
            keys: Vec::new(),
            text: String::new(),
            composing: String::new(),
            ctrl: false,
            shift: false,
            caption: None,
            caption_down: None,
            on_bar: false,
            dragging: false,
        }
    }
}

impl Input {
    pub fn leave(&mut self) {
        self.mouse = OUTSIDE;
    }

    /// Somebody has let go of the button, and means what lies under the mouse.
    fn is_let_go(&self) -> bool {
        self.released && !self.cancelled
    }

    /// Whether there is anything that [`Input::finish`] is going to forget.
    pub fn is_event(&self) -> bool {
        let clicked = self.pressed || self.released || self.right || self.middle || self.back || self.forward;
        clicked || self.wheel != 0.0 || !self.keys.is_empty() || !self.text.is_empty()
    }

    /// Forgets one-time events after a frame has handled them.
    pub fn finish(&mut self) {
        self.pressed = false;
        self.released = false;
        self.cancelled = false;
        self.double = false;
        self.right = false;
        self.middle = false;
        self.back = false;
        self.forward = false;
        self.wheel = 0.0;
        self.keys.clear();
        self.text.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caption {
    Minimize,
    Maximize,
    Close,
}

/// Areas of the title bar, for the system's hit testing.
#[derive(Default, Clone)]
pub struct Frame {
    pub drag: Vec<Rect>,
    pub solid: Vec<Rect>,
    pub buttons: Vec<(Caption, Rect)>,
}

impl Frame {
    /// The window can be moved from there.
    pub fn is_bar(&self, point: (f32, f32)) -> bool {
        let over = |list: &[Rect]| list.iter().any(|r| r.contains(point));
        over(&self.drag) && !over(&self.solid)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Cursor {
    #[default]
    Arrow,
    Hand,
    Text,
    Grab,
    /// Something can be made wider or narrower here.
    SizeWE,
    SizeNS,
    SizeNESW,
    SizeNWSE,
    Hidden,
}

struct Anim {
    value: f32,
    speed: f32,
    used: u64,
}

#[derive(Default)]
struct Scroll {
    /// Where the wheel wants to be, and where the content is right now.
    target: f32,
    value: f32,
    grab: Option<f32>,
    moved: f64,
}

type Later = Box<dyn FnOnce(HWND)>;

#[derive(Default)]
pub struct State {
    pub input: Input,
    pub style: &'static UiStyle,
    pub time: f64,
    pub dt: f32,
    pub active_window: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    /// Asks the window to enter or leave full screen after this frame.
    pub set_fullscreen: Option<bool>,
    /// The window stays above all others because somebody wants that.
    pub topmost: bool,
    /// Asks the window for that, or to be one of them again after this frame.
    pub set_topmost: Option<bool>,
    /// Asks the window to fill the screen for a while, or to go back to its own size.
    pub lend: Option<bool>,
    /// Asks a window that has begun small to be as large as any other from now on.
    pub grow: bool,
    /// Temporarily shrinks a normal window to a compact size (e.g. for music), restoring it when cleared.
    pub compact: Option<crate::window::Small>,
    /// How much room a small or compact window needs at the moment, if that is more than it has.
    pub stretch: Option<(f32, f32)>,
    /// Size of the monitor in pixels.
    pub monitor: (u32, u32),
    /// The window has a new size since the last frame.
    pub resized: bool,
    /// Width of a column at the right that everything else makes room for.
    pub aside: f32,
    anims: HashMap<Id, Anim>,
    scrolls: HashMap<Id, Scroll>,
    pub focus: Option<Id>,
    /// Focus was moved with the keyboard, so show where it is.
    pub focus_ring: bool,
    focus_order: Vec<Id>,
    /// The keyboard has just come somewhere, which may be in a part of a list that cannot be seen.
    focus_moved: bool,
    focus_place: Option<Rect>,
    /// Where widgets were drawn in the last frame and in this one, the topmost at the end.
    areas: Vec<(Id, Rect)>,
    new_areas: Vec<(Id, Rect)>,
    /// The topmost widget under the mouse. Only this one reacts.
    top: Option<Id>,
    captured: Option<Id>,
    clips: Vec<Rect>,
    blocked: bool,
    pub cursor: Cursor,
    pub frame: Frame,
    pub later: Vec<Later>,
    pub animating: bool,
    /// Somebody has done something in this frame that may only be seen in the next one. Usually the motion that follows takes
    /// care of that, but in a static design there is none.
    stirred: bool,
    /// Time of the next frame that is needed without any input.
    pub wake_at: Option<f64>,
    hover: Option<(Id, f64)>,
    tip: Option<(Rect, String)>,
    tip_hidden: bool,
    /// Caret of the focused text field, for placing the input method's window.
    pub caret: Option<Rect>,
    pub wants_ime: bool,
    pub close: bool,
    /// The ✕ of the window was clicked. The window closes after this frame, unless the content takes this for something else. Windows
    /// itself and Alt+F4 never come this way.
    pub close_clicked: bool,
    /// The open list of a picker, and what was chosen from it for the next frame.
    picker: Option<(Id, Menu)>,
    picked: Option<(Id, usize)>,
    frames: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Touch {
    pub hovered: bool,
    pub held: bool,
    pub clicked: bool,
    pub double: bool,
    pub right: bool,
    /// Mouse button just went down.
    pub pressed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Primary,
    Normal,
    /// For something that cannot be undone.
    Danger,
    /// Transparent until the mouse is over it.
    Quiet,
}

fn topmost(areas: &[(Id, Rect)], at: (f32, f32)) -> Option<Id> {
    areas.iter().rev().find(|(_, rect)| rect.contains(at)).map(|(id, _)| *id)
}

pub struct Ui<'a> {
    pub c: &'a Canvas,
    pub t: Theme,
    pub style: &'static UiStyle,
    pub s: &'a mut State,
}

impl<'a> Ui<'a> {
    pub fn begin(c: &'a Canvas, t: Theme, s: &'a mut State) -> Ui<'a> {
        s.animating = false;
        s.wake_at = None;
        s.aside = 0.0;
        s.cursor = Cursor::Arrow;
        s.frame = Frame::default();
        s.focus_order.clear();
        s.new_areas.clear();
        s.top = topmost(&s.areas, s.input.mouse);
        s.clips.clear();
        s.blocked = false;
        s.tip = None;
        s.caret = None;
        s.wants_ime = false;
        s.frames += 1;
        s.stirred = s.style.static_mode && s.input.is_event();
        if s.input.pressed || s.input.wheel != 0.0 || !s.input.keys.is_empty() {
            s.tip_hidden = true;
        }
        if s.input.pressed {
            s.focus_ring = false;
        }
        Ui { c, t, style: s.style, s }
    }

    /// Finishes the frame: keyboard focus, tooltips and clean-up.
    pub fn end(&mut self) {
        if let Some(key) = self.s.input.keys.iter().find(|k| k.code == VK_TAB.0 && !k.ctrl && !k.alt) {
            let order = &self.s.focus_order;
            if !order.is_empty() {
                let at = self.s.focus.and_then(|f| order.iter().position(|o| *o == f));
                let next = match (at, key.shift) {
                    (Some(i), false) => (i + 1) % order.len(),
                    (Some(i), true) => (i + order.len() - 1) % order.len(),
                    (None, false) => 0,
                    (None, true) => order.len() - 1,
                };
                self.s.focus = Some(order[next]);
                self.s.focus_ring = true;
                self.s.focus_moved = true;
                self.s.animating = true;
            }
        }
        // Whatever had the keyboard may have gone away with its page or dialog.
        if self.s.picker.is_none() && self.s.focus.is_some_and(|f| !self.s.focus_order.contains(&f)) {
            self.s.focus = None;
        }
        if let Some((rect, text)) = self.s.tip.take() {
            self.draw_tip(rect, &text);
        }
        if self.s.input.released {
            self.s.captured = None;
        }
        self.open_list();
        // Something else has come under the mouse, so it should light up.
        std::mem::swap(&mut self.s.areas, &mut self.s.new_areas);
        if topmost(&self.s.areas, self.s.input.mouse) != self.s.top {
            self.s.animating = true;
        }
        // Only once, because the input is gone by then.
        self.s.animating |= self.s.stirred;
        self.s.input.finish();
        self.s.resized = false;
        if self.s.frames.is_multiple_of(512) {
            let frames = self.s.frames;
            self.s.anims.retain(|_, a| a.used + 512 > frames);
        }
    }

    /// Draws the open list of a picker above everything else.
    fn open_list(&mut self) {
        self.s.picked = None;
        let Some((id, mut menu)) = self.s.picker.take() else { return };
        self.s.blocked = false;
        match menu.frame(self) {
            MenuResult::Open => self.s.picker = Some((id, menu)),
            MenuResult::Closed => self.s.animating = true,
            MenuResult::Chosen(at) => {
                self.s.picked = Some((id, at as usize));
                self.s.animating = true;
            }
        }
    }

    pub fn window(&self) -> Rect {
        Rect::new(0.0, 0.0, self.c.size.0, self.c.size.1)
    }

    /// What a column at the side has left of it.
    pub fn stage(&self) -> Rect {
        let window = self.window();
        Rect { w: (window.w - self.s.aside).max(0.0), ..window }
    }

    // ---- motion ----

    /// Value that glides to `target`. The first call starts there right away.
    pub fn glide(&mut self, id: Id, target: f32, seconds: f32) -> f32 {
        self.glide_from(id, target, target, seconds)
    }

    /// Like [`Ui::glide`], starting at `first` when it is new.
    pub fn glide_from(&mut self, id: Id, first: f32, target: f32, seconds: f32) -> f32 {
        if self.style.static_mode {
            return self.put(id, target);
        }
        let frames = self.s.frames;
        let anim = self.s.anims.entry(id).or_insert(Anim { value: first, speed: 0.0, used: frames });
        anim.used = frames;
        let rest = target - anim.value;
        if rest.abs() < 0.001 * target.abs().max(1.0) {
            anim.value = target;
        } else {
            anim.value += rest * (1.0 - (-self.s.dt * 4.6 / seconds.max(0.001)).exp());
            self.s.animating = true;
        }
        anim.value
    }

    /// Brings such a value to `target` at once, and asks for no other frame. It is kept up to date for whoever lets it glide again.
    pub fn put(&mut self, id: Id, target: f32) -> f32 {
        self.s.anims.insert(id, Anim { value: target, speed: 0.0, used: self.s.frames });
        target
    }

    /// Springy variant that overshoots a little.
    pub fn spring_from(&mut self, id: Id, first: f32, target: f32) -> f32 {
        if self.style.static_mode {
            return self.put(id, target);
        }
        let frames = self.s.frames;
        let anim = self.s.anims.entry(id).or_insert(Anim { value: first, speed: 0.0, used: frames });
        anim.used = frames;
        // Small steps keep the spring stable when a frame takes long.
        let mut left = self.s.dt.min(0.1);
        while left > 0.0 {
            let step = left.min(0.004);
            anim.speed += ((target - anim.value) * 420.0 - anim.speed * 26.0) * step;
            anim.value += anim.speed * step;
            left -= step;
        }
        if (target - anim.value).abs() < 0.001 && anim.speed.abs() < 0.01 {
            anim.value = target;
            anim.speed = 0.0;
        } else {
            self.s.animating = true;
        }
        anim.value
    }

    pub fn reset_motion(&mut self, id: Id) {
        self.s.anims.remove(&id);
    }

    /// Asks for another frame after some time without input.
    pub fn wake_in(&mut self, seconds: f64) {
        let at = self.s.time + seconds;
        self.s.wake_at = Some(self.s.wake_at.map_or(at, |w| w.min(at)));
    }

    // ---- input ----

    /// Makes everything drawn from here on ignore input until the returned value is restored.
    pub fn block(&mut self, blocked: bool) -> bool {
        std::mem::replace(&mut self.s.blocked, blocked)
    }

    pub fn is_blocked(&self) -> bool {
        self.s.blocked || self.s.picker.is_some()
    }

    pub fn push_clip(&mut self, rect: Rect) {
        let rect = self.s.clips.last().map_or(rect, |c| c.intersect(rect));
        self.s.clips.push(rect);
        self.c.push_clip(rect);
    }

    pub fn pop_clip(&mut self) {
        self.s.clips.pop();
        self.c.pop_clip();
    }

    pub fn is_over(&self, rect: Rect) -> bool {
        let mouse = self.s.input.mouse;
        !self.is_blocked() && rect.contains(mouse) && self.s.clips.last().is_none_or(|c| c.contains(mouse))
    }

    /// Mouse handling for one area. Whatever is drawn last lies on top and gets the click, as one would expect
    /// from looking at it.
    pub fn touch(&mut self, id: Id, rect: Rect) -> Touch {
        if !self.is_blocked() {
            let visible = self.s.clips.last().map_or(rect, |c| c.intersect(rect));
            self.s.new_areas.push((id, visible));
        }
        let over = self.is_over(rect) && self.s.top == Some(id);
        let free = self.s.captured.is_none_or(|c| c == id);
        let pressed = over && self.s.input.pressed && self.s.captured.is_none();
        if pressed {
            self.s.captured = Some(id);
        }
        let mine = self.s.captured == Some(id);
        Touch {
            hovered: over && free,
            held: mine && self.s.input.down,
            clicked: mine && over && self.s.input.is_let_go(),
            double: pressed && self.s.input.double,
            right: over && self.s.input.right,
            pressed,
        }
    }

    /// Consumes a key press.
    pub fn key(&mut self, code: VIRTUAL_KEY) -> bool {
        self.key_with(code, false, false)
    }

    pub fn key_with(&mut self, code: VIRTUAL_KEY, ctrl: bool, alt: bool) -> bool {
        self.take_key(|k| k.code == code.0 && k.ctrl == ctrl && k.alt == alt)
    }

    /// A key together with Shift. Ask for this first, because [`Ui::key`] does not care about Shift.
    pub fn key_shift(&mut self, code: VIRTUAL_KEY) -> bool {
        self.take_key(|k| k.code == code.0 && k.shift && !k.ctrl && !k.alt)
    }

    /// For something that should happen only once however long the key is held down.
    pub fn key_once(&mut self, code: VIRTUAL_KEY) -> bool {
        self.take_key(|k| k.code == code.0 && !k.ctrl && !k.alt && !k.again)
    }

    /// The same together with Ctrl.
    pub fn key_ctrl_once(&mut self, code: VIRTUAL_KEY) -> bool {
        self.take_key(|k| k.code == code.0 && k.ctrl && !k.alt && !k.again)
    }

    /// Ask for this first as well, because [`Ui::key_with`] does not care about Shift.
    pub fn key_ctrl_shift(&mut self, code: VIRTUAL_KEY) -> bool {
        self.take_key(|k| k.code == code.0 && k.ctrl && k.shift && !k.alt)
    }

    fn take_key(&mut self, wanted: impl Fn(&Key) -> bool) -> bool {
        if self.is_blocked() {
            return false;
        }
        let found = self.s.input.keys.iter().position(wanted);
        found.map(|i| self.s.input.keys.remove(i)).is_some()
    }

    /// Takes part in keyboard navigation. Returns (has focus, activated with the keyboard).
    pub fn focusable(&mut self, id: Id, rect: Rect, radius: f32) -> (bool, bool) {
        if self.is_blocked() {
            return (false, false);
        }
        self.register_focus(id, rect);
        if self.s.focus != Some(id) {
            return (false, false);
        }
        if self.s.focus_ring {
            self.c.border(rect.inset(-3.0), radius + 3.0, self.t.accent, 2.0);
        }
        (true, self.key(VK_SPACE) || self.key(VK_RETURN))
    }

    pub fn is_focused(&self, id: Id) -> bool {
        self.s.focus == Some(id)
    }

    /// Runs after the frame, when it is safe to open windows or let other programs call back.
    pub fn later(&mut self, action: impl FnOnce(HWND) + 'static) {
        self.s.later.push(Box::new(action));
    }

    // ---- basic widgets ----
    //
    // Whatever can be used as a key makes a function of its own, so those only turn it into a number.

    pub fn button(&mut self, key: impl Hash, rect: Rect, glyph: Option<char>, label: &str, look: Look) -> bool {
        self.button_at(id(key), rect, glyph, label, look, None)
    }

    pub fn button_colored(&mut self, key: impl Hash, rect: Rect, glyph: Option<char>, label: &str, look: Look, tone: Option<Color>) -> bool {
        self.button_at(id(key), rect, glyph, label, look, tone)
    }

    #[inline(never)]
    fn button_at(&mut self, id: Id, rect: Rect, glyph: Option<char>, label: &str, look: Look, tone: Option<Color>) -> bool {
        let style = self.style;
        let radius = style.control;
        let touch = self.touch(id, rect);
        let (_, by_key) = self.focusable(id, rect, radius);
        let hover = self.glide(id, touch.hovered as u8 as f32, 0.16);
        let held = self.glide(id ^ 1, (touch.held && touch.hovered) as u8 as f32, 0.10);
        if touch.hovered {
            self.s.cursor = Cursor::Hand;
        }
        let t = self.t;
        let body = rect.inset_xy(style.grow(held * 1.2), style.grow(held * 0.7));
        let color = match look {
            Look::Primary => {
                style.shadow(self.c, body.moved(0.0, 2.0), radius, 9.0, 0.16 + 0.12 * hover - 0.1 * held);
                let [from, to, flat] = [t.glow1, t.glow2, t.accent].map(|color| color.mix(Color::WHITE, 0.10 * hover));
                style.blend(self.c, body, radius, (body.x, body.y), (body.right(), body.bottom()), [from, to], flat);
                // A fine highlight along the top edge gives the button some depth.
                self.c.border(body, radius, Color::WHITE.alpha(if t.dark { 0.22 } else { 0.16 }), style.edge(self.c));
                t.on_accent
            }
            Look::Danger => {
                let red = Color::hex(0xD5402F);
                style.shadow(self.c, body.moved(0.0, 2.0), radius, 9.0, 0.14 + 0.12 * hover - 0.1 * held);
                self.c.fill(body, radius, red.mix(Color::WHITE, 0.10 * hover));
                self.c.border(body, radius, Color::WHITE.alpha(0.18), style.edge(self.c));
                Color::WHITE
            }
            Look::Normal => {
                self.c.fill(body, radius, t.raised);
                self.c.fill(body, radius, t.hover.fade(hover).mix(t.press, held));
                self.c.border(body, radius, t.raised_line, style.edge(self.c));
                t.text
            }
            Look::Quiet => {
                self.c.fill(body, radius, t.hover.fade(hover).mix(t.press, held));
                t.text.fade(0.78 + 0.22 * hover)
            }
        };
        let font = if look == Look::Quiet { BODY } else { STRONG };
        let width = self.c.text_width(label, font);
        let icon_space = match glyph {
            Some(_) if label.is_empty() => 16.0,
            Some(_) => 24.0,
            None => 0.0,
        };
        let mut inner = body.center((width + icon_space).min(body.w - 12.0), body.h);
        if let Some(glyph) = glyph {
            self.c.icon(inner.cut_left(16.0, 8.0), glyph, 15.0, tone.unwrap_or(color));
        }
        self.c.text(inner, label, font, Align::Left, color);
        touch.clicked || by_key
    }

    /// Width that fits a button with this label.
    pub fn button_width(&self, label: &str, with_icon: bool) -> f32 {
        (self.c.text_width(label, STRONG) + if with_icon { 24.0 } else { 0.0 } + 32.0).ceil()
    }

    /// Square button that only shows a symbol.
    pub fn icon_button(&mut self, key: impl Hash, rect: Rect, glyph: char, tip: &str, enabled: bool) -> bool {
        self.toggle_at(id(key), rect, glyph, tip, enabled, false)
    }

    pub fn toggle_button(&mut self, key: impl Hash, rect: Rect, glyph: char, tip: &str, enabled: bool, on: bool) -> bool {
        self.toggle_at(id(key), rect, glyph, tip, enabled, on)
    }

    #[inline(never)]
    fn toggle_at(&mut self, id: Id, rect: Rect, glyph: char, tip: &str, enabled: bool, on: bool) -> bool {
        let (t, style) = (self.t, self.style);
        if !enabled {
            self.c.icon(rect, glyph, 15.0, t.faint.fade(0.7));
            return false;
        }
        let touch = self.touch(id, rect);
        let (_, by_key) = self.focusable(id, rect, style.tool);
        let hover = self.glide(id, touch.hovered as u8 as f32, 0.16);
        let held = self.glide(id ^ 1, (touch.held && touch.hovered) as u8 as f32, 0.10);
        let lit = self.glide(id ^ 2, on as u8 as f32, 0.2);
        self.c.fill(rect, style.tool, t.tint.fade(lit));
        self.c.fill(rect, style.tool, t.hover.fade(hover).mix(t.press, held));
        self.c.icon(rect, glyph, 15.0 - style.grow(held), t.text.fade(0.75 + 0.25 * hover).mix(t.accent, lit));
        self.tip(id, rect, touch.hovered, tip);
        touch.clicked || by_key
    }

    /// Text that behaves like a link.
    pub fn link(&mut self, key: impl Hash, x: f32, y: f32, h: f32, label: &str, font: Font) -> bool {
        let id = id(key);
        let rect = Rect::new(x, y, self.c.text_width(label, font), h);
        let touch = self.touch(id, rect);
        let (_, by_key) = self.focusable(id, rect, 4.0);
        let hover = self.glide(id, touch.hovered as u8 as f32, 0.16);
        if touch.hovered {
            self.s.cursor = Cursor::Hand;
        }
        self.c.text(rect, label, font, Align::Left, self.t.accent);
        let y = rect.cy() + font.size * 0.62;
        self.c.fill(Rect::new(rect.x, y, rect.w, 1.0), 0.0, self.t.accent.fade(hover));
        touch.clicked || by_key
    }

    /// On/off switch with a label on its left. The whole row reacts.
    pub fn switch(&mut self, key: impl Hash, rect: Rect, label: &str, detail: &str, on: &mut bool) -> bool {
        self.switch_at(id(key), rect, label, detail, on)
    }

    #[inline(never)]
    fn switch_at(&mut self, id: Id, rect: Rect, label: &str, detail: &str, on: &mut bool) -> bool {
        let (t, style) = (self.t, self.style);
        let touch = self.touch(id, rect);
        let knob_area = Rect::new(rect.right() - 42.0, rect.cy() - 11.0, 42.0, 22.0);
        let (_, by_key) = self.focusable(id, knob_area, 11.0);
        let changed = touch.clicked || by_key;
        if changed {
            *on = !*on;
        }
        if touch.hovered {
            self.s.cursor = Cursor::Hand;
        }
        let lit = self.glide(id, *on as u8 as f32, 0.22);
        let hover = self.glide(id ^ 1, touch.hovered as u8 as f32, 0.16);
        self.labels(Rect { w: rect.w - 56.0, ..rect }, label, detail);
        self.c.fill(knob_area, 11.0, t.text.fade(0.10 + 0.05 * hover));
        style.blend(self.c, knob_area, 11.0, (knob_area.x, 0.0), (knob_area.right(), 0.0), [t.glow1.fade(lit), t.glow2.fade(lit)], t.accent.fade(lit));
        self.c.border(knob_area, 11.0, t.text.fade(0.28 * (1.0 - lit)), style.edge(self.c));
        let x = knob_area.x + 11.0 + 20.0 * lit;
        self.c.circle((x, knob_area.cy()), 6.5 + 1.0 * lit + style.grow(0.8 * hover), t.dim.mix(t.on_accent, lit));
        changed
    }

    /// A label with an optional smaller explanation below it.
    pub fn labels(&mut self, rect: Rect, label: &str, detail: &str) {
        if detail.is_empty() {
            self.c.text(rect, label, BODY, Align::Left, self.t.text);
        } else {
            let mut rows = rect.center(rect.w, 40.0);
            self.c.text(rows.cut_top(21.0, 0.0), label, BODY, Align::Left, self.t.text);
            self.c.text(rows, detail, SMALL, Align::Left, self.t.dim);
        }
    }

    pub fn checkbox(&mut self, key: impl Hash, rect: Rect, label: &str, on: &mut bool) -> bool {
        self.checkbox_at(id(key), rect, label, on)
    }

    #[inline(never)]
    fn checkbox_at(&mut self, id: Id, rect: Rect, label: &str, on: &mut bool) -> bool {
        let (t, style) = (self.t, self.style);
        let radius = style.mark;
        let touch = self.touch(id, rect);
        let square = Rect::new(rect.x, rect.cy() - 9.0, 18.0, 18.0);
        let (_, by_key) = self.focusable(id, square, radius);
        let changed = touch.clicked || by_key;
        if changed {
            *on = !*on;
        }
        if touch.hovered {
            self.s.cursor = Cursor::Hand;
        }
        let lit = self.glide(id, *on as u8 as f32, 0.16);
        let hover = self.glide(id ^ 1, touch.hovered as u8 as f32, 0.16);
        self.c.fill(square, radius, t.field.mix(t.hover, hover * 0.5));
        self.c.border(square, radius, t.text.fade(0.3 + 0.2 * hover), style.edge(self.c));
        style.blend(self.c, square, radius, (square.x, square.y), (square.right(), square.bottom()), [t.glow1.fade(lit), t.glow2.fade(lit)], t.accent.fade(lit));
        self.c.icon(square, icon::CHECK, 11.0, t.on_accent.fade(lit));
        self.c.text(Rect { x: rect.x + 27.0, w: rect.w - 27.0, ..rect }, label, BODY, Align::Left, t.text);
        changed
    }

    /// Row of choices with a sliding highlight.
    pub fn segments(&mut self, key: impl Hash, rect: Rect, labels: &[&str], selected: &mut usize) -> bool {
        self.segments_at(id(key), rect, labels, selected)
    }

    #[inline(never)]
    fn segments_at(&mut self, id: Id, rect: Rect, labels: &[&str], selected: &mut usize) -> bool {
        let (t, style) = (self.t, self.style);
        self.c.fill(rect, style.control, t.text.fade(0.055));
        let inner = rect.inset(3.0);
        let width = inner.w / labels.len() as f32;
        let at = self.glide(id, *selected as f32, 0.22);
        let thumb = Rect::new(inner.x + width * at, inner.y, width, inner.h);
        style.shadow(self.c, thumb.moved(0.0, 1.0), style.item, 4.0, 0.10);
        self.c.fill(thumb, style.item, if t.dark { Color::hex(0x3B4441) } else { Color::WHITE });
        let mut changed = false;
        for (i, label) in labels.iter().enumerate() {
            let cell = Rect::new(inner.x + width * i as f32, inner.y, width, inner.h);
            let cell_id = id ^ (i as u64 + 10);
            let touch = self.touch(cell_id, cell);
            let (_, by_key) = self.focusable(cell_id, cell, style.item);
            if (touch.clicked || by_key) && *selected != i {
                *selected = i;
                changed = true;
                self.s.animating = true;
            }
            if touch.hovered && *selected != i {
                self.s.cursor = Cursor::Hand;
            }
            let on = 1.0 - (at - i as f32).abs().min(1.0);
            let font = if *selected == i { STRONG } else { BODY };
            self.c.text(cell, label, font, Align::Center, t.dim.mix(t.text, on));
        }
        changed
    }

    /// Button that shows one of many alternatives and opens a list of all of them.
    pub fn picker(&mut self, key: impl Hash, rect: Rect, labels: &[&str], selected: &mut usize) -> bool {
        self.picker_at(id(key), rect, labels, selected)
    }

    #[inline(never)]
    fn picker_at(&mut self, id: Id, rect: Rect, labels: &[&str], selected: &mut usize) -> bool {
        let (t, style) = (self.t, self.style);
        let touch = self.touch(id, rect);
        let (_, by_key) = self.focusable(id, rect, style.control);
        let is_open = self.s.picker.as_ref().is_some_and(|(open, _)| *open == id);
        let hover = self.glide(id, (touch.hovered || is_open) as u8 as f32, 0.16);
        if touch.hovered {
            self.s.cursor = Cursor::Hand;
        }
        self.c.fill(rect, style.control, t.raised);
        self.c.fill(rect, style.control, t.hover.fade(hover));
        self.c.border(rect, style.control, t.raised_line.mix(t.accent, if is_open { 0.8 } else { 0.0 }), style.edge(self.c));
        let mut inner = rect.inset_xy(12.0, 0.0);
        self.c.icon(inner.cut_right(11.0, 8.0), icon::SORT_DOWN, 10.0, t.dim.mix(t.text, hover));
        self.c.text(inner, labels.get(*selected).copied().unwrap_or_default(), BODY, Align::Left, t.text);
        if touch.clicked || by_key {
            let items = labels.iter().enumerate().map(|(i, label)| MenuItem::new(i as u32, None, *label).checked(i == *selected));
            self.s.picker = Some((id, Menu { least: rect.w, current: Some(*selected), ..Menu::below(rect, items.collect()) }));
            self.s.animating = true;
        }
        let picked = self.s.picked.filter(|(whose, _)| *whose == id).map(|(_, at)| at);
        let changed = picked.is_some_and(|at| at != *selected);
        *selected = picked.unwrap_or(*selected);
        changed
    }

    /// Text field. Returns (changed, Enter pressed).
    #[allow(clippy::too_many_arguments)]
    pub fn field(&mut self, key: impl Hash, rect: Rect, edit: &mut Edit, glyph: Option<char>, hint: &str, secret: bool) -> (bool, bool) {
        self.field_at(id(key), rect, edit, glyph, hint, secret)
    }

    #[inline(never)]
    fn field_at(&mut self, id: Id, rect: Rect, edit: &mut Edit, glyph: Option<char>, hint: &str, secret: bool) -> (bool, bool) {
        let (t, style) = (self.t, self.style);
        let idle = edit.quiet && edit.is_empty() && self.s.input.composing.is_empty();
        let lit = self.glide(id, (self.is_focused(id) && !idle) as u8 as f32, 0.16);
        self.c.fill(rect, style.control, t.field);
        self.c.border(rect, style.control, t.text.fade(0.13).mix(t.accent, lit), style.edge(self.c) + 0.5 * lit);
        let mut inner = rect.inset_xy(11.0, 0.0);
        if let Some(glyph) = glyph {
            self.c.icon(inner.cut_left(15.0, 9.0), glyph, 13.5, t.dim);
        }
        if secret {
            // For the button that shows what was typed.
            inner.cut_right(28.0, 0.0);
        }
        edit.frame(self, id, rect, inner, hint, secret)
    }

    /// Turning dots for things that take a moment.
    pub fn spinner(&mut self, center: (f32, f32), radius: f32) {
        let turn = self.s.time as f32 * 5.2;
        for i in 0..8 {
            let angle = turn - i as f32 * 0.62;
            let at = (center.0 + radius * angle.cos(), center.1 + radius * angle.sin());
            self.c.circle(at, radius * (0.21 - 0.017 * i as f32), self.t.accent.fade(1.0 - i as f32 / 8.5));
        }
        self.wake_in(1.0 / 60.0);
    }

    pub fn register_focus(&mut self, id: Id, rect: Rect) {
        if self.is_blocked() {
            return;
        }
        self.s.focus_order.push(id);
        if self.s.focus == Some(id) && std::mem::take(&mut self.s.focus_moved) {
            self.s.focus_place = Some(rect);
        }
    }

    /// Lets the list that is being drawn scroll to something that has just appeared in it.
    pub fn show_place(&mut self, rect: Rect) {
        self.s.focus_place = Some(rect);
    }

    // ---- scrolling ----

    /// Handles the wheel and returns how far the content is scrolled.
    pub fn scroll(&mut self, key: impl Hash, view: Rect, content: f32) -> f32 {
        self.scroll_at(id(key), view, content)
    }

    #[inline(never)]
    fn scroll_at(&mut self, id: Id, view: Rect, content: f32) -> f32 {
        // Only what is drawn from here to the scroll bar belongs to this list.
        self.s.focus_place = None;
        let max = (content - view.h).max(0.0);
        let wheel = if self.is_over(view) { std::mem::take(&mut self.s.input.wheel) } else { 0.0 };
        self.advance(id, max, wheel)
    }

    /// The same from left to right, for a list of which a part this `wide` can be seen. The wheel does it together with Shift.
    pub fn scroll_across(&mut self, key: impl Hash, view: Rect, wide: f32, content: f32) -> f32 {
        let max = (content - wide).max(0.0);
        let turns = max > 0.0 && self.s.input.shift && self.is_over(view);
        let wheel = if turns { std::mem::take(&mut self.s.input.wheel) } else { 0.0 };
        self.advance(id(key), max, wheel)
    }

    /// Brings the content closer to where the wheel wants it to be, which is between 0 and `max`.
    fn advance(&mut self, id: Id, max: f32, wheel: f32) -> f32 {
        let (time, dt, is_static) = (self.s.time, self.s.dt, self.style.static_mode);
        let scroll = self.s.scrolls.entry(id).or_default();
        if wheel != 0.0 && max > 0.0 {
            scroll.target = (scroll.target + wheel * 92.0).clamp(0.0, max);
            scroll.moved = time;
        }
        scroll.target = scroll.target.clamp(0.0, max);
        let rest = scroll.target - scroll.value;
        if rest.abs() < 0.3 || is_static {
            scroll.value = scroll.target;
        } else {
            scroll.value += rest * (1.0 - (-dt * 22.0).exp());
            self.s.animating = true;
        }
        scroll.value = scroll.value.clamp(0.0, max);
        self.c.snap(scroll.value)
    }

    /// Scrolls just far enough to show `top..bottom` of the content.
    pub fn scroll_into_view(&mut self, key: impl Hash, view_height: f32, top: f32, bottom: f32) {
        self.show_part(id(key), view_height, top, bottom);
    }

    fn show_part(&mut self, id: Id, view_height: f32, top: f32, bottom: f32) {
        let scroll = self.s.scrolls.entry(id).or_default();
        if top < scroll.target {
            scroll.target = top;
        } else if bottom > scroll.target + view_height {
            scroll.target = bottom - view_height;
        }
        self.s.animating = true;
    }

    /// Jumps without gliding, e.g. when other content is shown.
    pub fn scroll_to(&mut self, key: impl Hash, offset: f32) {
        let scroll = self.s.scrolls.entry(id(key)).or_default();
        scroll.target = offset;
        scroll.value = offset;
    }

    /// Moves the content along without gliding. The next [`Ui::scroll`] keeps it within its bounds.
    pub fn scroll_by(&mut self, key: impl Hash, by: f32) {
        let scroll = self.s.scrolls.entry(id(key)).or_default();
        scroll.target += by;
        scroll.value += by;
    }

    pub fn scroll_offset(&self, key: impl Hash) -> f32 {
        self.s.scrolls.get(&id(key)).map_or(0.0, |s| s.target)
    }

    /// Thin scroll bar at the right edge that gets wider under the mouse, unless the design is static.
    pub fn scroll_bar(&mut self, key: impl Hash, view: Rect, content: f32) {
        self.scroll_bar_at(id(key), view, content);
    }

    #[inline(never)]
    fn scroll_bar_at(&mut self, id: Id, view: Rect, content: f32) {
        let track = Rect::new(view.right() - 14.0, view.y + 4.0, 14.0, view.h - 8.0);
        if content <= view.h + 0.5 || track.h < 1.0 {
            return;
        }
        if let Some(place) = self.s.focus_place.take() {
            let value = self.s.scrolls.get(&id).map_or(0.0, |s| s.value);
            let place = place.moved(0.0, value - view.y);
            // Together with what is written above it.
            self.show_part(id, view.h, place.y - 48.0, place.bottom() + 16.0);
        }
        let (top, length, width, color) = self.thumb(id, view, track, false, view.h, content);
        self.c.fill(Rect::new(view.right() - 4.0 - width, top, width, length), width / 2.0, color);
    }

    /// The same at the lower edge of `view`, in a strip of its own there.
    pub fn scroll_bar_across(&mut self, key: impl Hash, view: Rect, strip: Rect, content: f32) {
        let track = strip.inset_xy(4.0, 0.0);
        if content <= strip.w + 0.5 || track.w < 1.0 {
            return;
        }
        let (left, length, width, color) = self.thumb(id(key), view, track, true, strip.w, content);
        self.c.fill(Rect::new(left, strip.bottom() - 4.0 - width, length, width), width / 2.0, color);
    }

    /// Lets the mouse pull the thumb of a scroll bar. Returns where it begins, how long and how wide it is, and its color.
    fn thumb(&mut self, id: Id, view: Rect, track: Rect, is_across: bool, seen: f32, content: f32) -> (f32, f32, f32, Color) {
        let (t, is_static) = (self.t, self.style.static_mode);
        let (mouse, time) = (self.s.input.mouse, self.s.time);
        let (start, room, mouse) = if is_across { (track.x, track.w, mouse.0) } else { (track.y, track.h, mouse.1) };
        let max = content - seen;
        // However low the window is, the thumb needs some room to move in.
        let length = (room * seen / content).max(32.0_f32.min(room / 2.0));
        let value = self.s.scrolls.get(&id).map_or(0.0, |s| s.value);
        let top = start + (room - length) * value / max;
        let touch = self.touch(id ^ 0x5C, track);
        let scroll = self.s.scrolls.entry(id).or_default();
        if touch.pressed {
            // Clicking beside the thumb brings it there and starts dragging.
            let inside = mouse >= top && mouse < top + length;
            scroll.grab = Some(if inside { mouse - top } else { length / 2.0 });
        }
        if !touch.held {
            scroll.grab = None;
        }
        if let Some(grab) = scroll.grab {
            scroll.target = ((mouse - grab - start) / (room - length) * max).clamp(0.0, max);
            scroll.value = scroll.target;
            scroll.moved = time;
            // The content was drawn before.
            self.s.animating |= scroll.value != value;
        }
        let grabbed = scroll.grab.is_some();
        let recent = !is_static && time - scroll.moved < 1.2 && scroll.moved > 0.0;
        if recent {
            self.wake_in(0.3);
        }
        let wide = self.glide(id ^ 0x5D, (touch.hovered || grabbed) as u8 as f32, 0.2);
        let shown = self.glide(id ^ 0x5E, if is_static || self.is_over(view) || grabbed || recent { 1.0 } else { 0.55 }, 0.4);
        let width = if is_static { 6.0 } else { 3.0 + 4.0 * wide };
        (top, length, width, t.text.fade((0.26 + 0.2 * wide) * shown))
    }

    /// Rows that can be scrolled when there is not enough room for all of them. `draw` returns where they end. Their
    /// height comes back, because it is needed for the next frame.
    pub fn scroll_area(&mut self, key: impl Hash, view: Rect, height: f32, draw: impl FnOnce(&mut Ui, Rect) -> f32) -> f32 {
        // The number is a key itself.
        let id = id(id(key));
        let offset = self.scroll_at(id, view, height);
        self.push_clip(view);
        let end = draw(self, Rect { y: view.y - offset, h: 1e4, ..view });
        self.pop_clip();
        self.end_area(id, view, height, offset, end)
    }

    /// Everything about [`Ui::scroll_area`] that comes after its rows.
    #[inline(never)]
    fn end_area(&mut self, id: Id, view: Rect, before: f32, offset: f32, end: f32) -> f32 {
        let height = end - view.y + offset;
        self.s.animating |= (height - before).abs() > 0.5;
        // Something is hidden above or below.
        for (y, hidden) in [(view.y, offset), (view.bottom(), height - offset - view.h)] {
            if hidden > 0.5 {
                self.c.fill(Rect::new(view.x, y, view.w, 1.0 / self.c.scale), 0.0, self.t.line);
            }
        }
        self.scroll_bar_at(id, view, height);
        height
    }

    // ---- tooltips, menus, dialogs ----

    pub fn tip(&mut self, id: Id, rect: Rect, hovered: bool, text: &str) {
        if !hovered || text.is_empty() {
            if self.s.hover.is_some_and(|(h, _)| h == id) {
                self.s.hover = None;
                self.s.tip_hidden = false;
            }
            return;
        }
        let since = match self.s.hover {
            Some((h, since)) if h == id => since,
            _ => {
                self.s.tip_hidden = false;
                self.s.hover = Some((id, self.s.time));
                self.s.time
            }
        };
        if self.s.tip_hidden {
            return;
        }
        const DELAY: f64 = 0.55;
        let waited = self.s.time - since;
        if waited >= DELAY {
            self.s.tip = Some((rect, text.to_string()));
        } else {
            self.wake_in(DELAY - waited);
        }
    }

    fn draw_tip(&mut self, around: Rect, text: &str) {
        let (t, style) = (self.t, self.style);
        let window = self.window();
        let widest = text.lines().map(|l| self.c.text_width(l, SMALL)).fold(0.0, f32::max);
        let lines = text.lines().count() as f32;
        let (w, h) = (widest.ceil() + 20.0, lines * 18.0 + 12.0);
        let x = (around.cx() - w / 2.0).clamp(6.0, (window.w - w - 6.0).max(6.0));
        let below = around.bottom() + 7.0;
        let y = if below + h < window.h - 4.0 { below } else { around.y - h - 7.0 };
        let rect = Rect::new(x, y, w, h);
        style.shadow(self.c, rect.moved(0.0, 2.0), style.item, 8.0, 0.22);
        self.c.fill(rect, style.item, t.popup);
        self.c.border(rect, style.item, t.popup_line, style.edge(self.c));
        for (i, line) in text.lines().enumerate() {
            self.c.text(Rect::new(x + 10.0, y + 6.0 + 18.0 * i as f32, w - 10.0, 18.0), line, SMALL, Align::Left, t.text);
        }
    }

    /// Dims the window and shows a card in the middle that pops in.
    pub fn dialog(&mut self, key: impl Hash, width: f32, height: f32, content: impl FnOnce(&mut Ui, Rect)) {
        self.shaken_dialog(key, width, height, 0.0, content);
    }

    /// The card is `shake` to the right of its place for a moment.
    pub fn shaken_dialog(&mut self, key: impl Hash, width: f32, height: f32, shake: f32, content: impl FnOnce(&mut Ui, Rect)) {
        let mut content = Some(content);
        self.dialog_at(id(("dialog", key)), width, height, shake, &mut |ui, card| {
            if let Some(content) = content.take() {
                content(ui, card);
            }
        });
    }

    /// Calls `content` once.
    #[inline(never)]
    fn dialog_at(&mut self, id: Id, width: f32, height: f32, shake: f32, content: &mut dyn FnMut(&mut Ui, Rect)) {
        // The same question as a while ago pops in again.
        if self.s.anims.get(&id).is_some_and(|a| a.used + 1 < self.s.frames) {
            self.reset_motion(id);
            self.reset_motion(id ^ 1);
        }
        let window = self.window();
        let shown = self.glide_from(id, 0.0, 1.0, 0.2);
        let pop = self.spring_from(id ^ 1, 0.94, 1.0);
        self.c.fill(window, 0.0, Color::BLACK.alpha(if self.t.dark { 0.45 } else { 0.24 } * shown));
        let card = window.center(width.min(window.w - 24.0), height.min(window.h - 24.0));
        let card = Rect::new(self.c.snap(card.x), self.c.snap(card.y), card.w, card.h);
        self.s.frame.solid.push(window);
        let (c, t, style) = (self.c, self.t, self.style);
        c.transformed(pop, (card.cx(), card.cy()), (shake, 0.0), || {
            style.shadow(c, card.moved(0.0, 8.0), style.dialog, 26.0, 0.34 * shown);
            c.layer(card.inset(-1.0), 0.0, shown, || {
                c.fill(card, style.dialog, t.popup);
                c.border(card, style.dialog, t.popup_line, style.edge(c));
                content(self, card);
            });
        });
    }

    // ---- title bar ----

    /// Caption buttons in the upper right corner. Returns the width they take.
    pub fn caption_buttons(&mut self, height: f32, can_minimize: bool, can_maximize: bool) -> f32 {
        const WIDTH: f32 = 46.0;
        let t = self.t;
        let mut kinds = vec![Caption::Close];
        if can_maximize {
            kinds.push(Caption::Maximize);
        }
        if can_minimize {
            kinds.push(Caption::Minimize);
        }
        let mut right = self.window().right();
        for kind in &kinds {
            let rect = Rect::new(right - WIDTH, 0.0, WIDTH, height);
            right -= WIDTH;
            let hovered = self.s.input.caption == Some(*kind) && self.s.input.caption_down.is_none_or(|d| d == *kind);
            let held = self.s.input.caption_down == Some(*kind) && hovered;
            let hover = self.glide(id(("caption", *kind as u8)), hovered as u8 as f32, 0.14);
            let idle = if self.s.active_window { t.text } else { t.faint };
            let color = if *kind == Caption::Close {
                let red = Color::hex(0xD83B2D).fade(if held { 0.85 } else { 1.0 });
                self.c.fill(rect, 0.0, red.fade(hover));
                idle.mix(Color::WHITE, hover)
            } else {
                self.c.fill(rect, 0.0, if held { t.press } else { t.hover.fade(hover) });
                idle
            };
            let glyph = match kind {
                Caption::Close => icon::CLOSE,
                Caption::Maximize if self.s.maximized => icon::RESTORE,
                Caption::Maximize => icon::MAXIMIZE,
                Caption::Minimize => icon::MINIMIZE,
            };
            self.c.icon(rect, glyph, 10.0, color);
            self.s.frame.buttons.push((*kind, rect));
        }
        WIDTH * kinds.len() as f32
    }

    /// Lets the user move the window by this area, except where widgets are.
    pub fn drag_area(&mut self, rect: Rect) {
        self.s.frame.drag.push(rect);
    }

    pub fn no_drag(&mut self, rect: Rect) {
        self.s.frame.solid.push(rect);
    }
}

// ---- menus ----

pub struct MenuItem {
    pub id: u32,
    pub glyph: Option<char>,
    pub label: String,
    /// Shortcut or other detail on the right.
    pub hint: String,
    pub enabled: bool,
    pub checked: bool,
}

impl MenuItem {
    pub fn new(id: u32, glyph: Option<char>, label: impl Into<String>) -> MenuItem {
        MenuItem { id, glyph, label: label.into(), hint: String::new(), enabled: true, checked: false }
    }

    pub fn hint(mut self, hint: &str) -> Self {
        self.hint = hint.to_string();
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn separator() -> MenuItem {
        MenuItem::new(u32::MAX, None, "").enabled(false)
    }
}

/// Popup menu. The view keeps it while it is open and blocks its other widgets.
pub struct Menu {
    at: (f32, f32),
    /// Open upwards from this height when there is no room below.
    above: f32,
    items: Vec<MenuItem>,
    current: Option<usize>,
    /// It is not narrower than what it belongs to.
    least: f32,
    key: Id,
    fresh: bool,
    /// Where the mouse was in the last frame. As long as it lies still, the keyboard decides.
    last_mouse: (f32, f32),
}

pub enum MenuResult {
    Open,
    Closed,
    Chosen(u32),
}

impl Menu {
    #[cfg(test)]
    pub fn has(&self, id: u32) -> bool {
        self.items.iter().any(|item| item.id == id)
    }

    pub fn at(at: (f32, f32), items: Vec<MenuItem>) -> Menu {
        Menu::below(Rect::new(at.0, at.1, 0.0, 0.0), items)
    }

    pub fn below(anchor: Rect, items: Vec<MenuItem>) -> Menu {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let key = id(("menu", COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let gap = if anchor.h > 0.0 { 5.0 } else { 0.0 };
        Menu { at: (anchor.x, anchor.bottom() + gap), above: anchor.y - gap, items, current: None, least: 150.0, key, fresh: true, last_mouse: OUTSIDE }
    }

    pub fn frame(&mut self, ui: &mut Ui) -> MenuResult {
        const LINE: f32 = 9.0;
        let (t, style) = (ui.t, ui.style);
        let window = ui.window();
        ui.no_drag(window);
        // All of it has to fit into a low window.
        let lines = self.items.iter().filter(|i| i.id == u32::MAX).count();
        let room = (window.h - 22.0 - lines as f32 * LINE) / (self.items.len() - lines).max(1) as f32;
        let row_height = room.clamp(18.0, style.menu_row);
        let height_of = |item: &MenuItem| if item.id == u32::MAX { LINE } else { row_height };
        let with_icons = self.items.iter().any(|i| i.glyph.is_some() || i.checked);
        let label_x = if with_icons { 40.0 } else { 14.0 };
        let widest = self.items.iter().map(|i| {
            let hint = if i.hint.is_empty() { 0.0 } else { ui.c.text_width(&i.hint, SMALL) + 28.0 };
            ui.c.text_width(&i.label, BODY) + hint
        });
        let w = (widest.fold(0.0, f32::max) + label_x + 22.0).ceil().max(self.least).min(window.w - 12.0);
        let h = self.items.iter().map(height_of).sum::<f32>() + 10.0;
        let x = self.at.0.min(window.w - w - 6.0).max(6.0);
        let down = self.at.1 + h <= window.h - 6.0 || self.above - h < 6.0;
        let y = if down { self.at.1.min(window.h - h - 6.0).max(6.0) } else { self.above - h };
        let card = Rect::new(ui.c.snap(x), ui.c.snap(y), w, h);

        if std::mem::take(&mut self.fresh) {
            self.last_mouse = ui.s.input.mouse;
            // The click that opened the menu must neither close it again nor choose what happens to lie under the mouse.
            ui.s.input.pressed = false;
            ui.s.input.right = false;
            if std::mem::take(&mut ui.s.input.released) {
                // The end of the frame does not hear about it any more.
                ui.s.captured = None;
            }
        }
        let has_moved = std::mem::replace(&mut self.last_mouse, ui.s.input.mouse) != ui.s.input.mouse;
        let mut result = MenuResult::Open;
        if ui.key(VK_ESCAPE) || (ui.s.input.pressed || ui.s.input.right) && !card.contains(ui.s.input.mouse) {
            result = MenuResult::Closed;
        }
        let usable: Vec<usize> = (0..self.items.len()).filter(|i| self.items[*i].enabled).collect();
        for (key, step) in [(VK_DOWN, 1), (VK_UP, usable.len().wrapping_sub(1))] {
            if ui.key(key) && !usable.is_empty() {
                let at = self.current.and_then(|c| usable.iter().position(|u| *u == c));
                let first = if key == VK_DOWN { 0 } else { usable.len() - 1 };
                self.current = Some(usable[at.map_or(first, |a| (a + step) % usable.len())]);
            }
        }
        if ui.key(VK_RETURN) {
            if let Some(c) = self.current {
                result = MenuResult::Chosen(self.items[c].id);
            }
        }

        let shown = ui.glide_from(self.key, 0.0, 1.0, 0.13);
        let slide = (1.0 - shown) * if down { -7.0 } else { 7.0 };
        let (c, items) = (ui.c, &self.items);
        let mut current = self.current;
        c.transformed(1.0, (0.0, 0.0), (0.0, slide), || {
            style.shadow(c, card.moved(0.0, 5.0), style.menu, 18.0, 0.26 * shown);
            c.layer(card.inset(-1.0), 0.0, shown, || {
                c.fill(card, style.menu, t.popup);
                c.border(card, style.menu, t.popup_line, style.edge(c));
                let mut rows = card.inset(5.0);
                for (i, item) in items.iter().enumerate() {
                    let row = rows.cut_top(height_of(item), 0.0);
                    if item.id == u32::MAX {
                        c.fill(Rect::new(row.x + 8.0, row.cy(), row.w - 16.0, 1.0), 0.0, t.line);
                        continue;
                    }
                    let touch = ui.touch(id((self.key, i)), row);
                    if touch.hovered && has_moved && item.enabled {
                        current = Some(i);
                    }
                    if item.enabled && (touch.clicked || row.contains(ui.s.input.mouse) && ui.s.input.is_let_go()) {
                        result = MenuResult::Chosen(item.id);
                    }
                    if current == Some(i) {
                        c.fill(row, style.item, t.hover);
                    }
                    let color = if item.enabled { t.text } else { t.faint };
                    let glyph = if item.checked { Some(icon::CHECK) } else { item.glyph };
                    if let Some(glyph) = glyph {
                        let tone = if item.checked { t.accent } else { color };
                        c.icon(Rect::new(row.x + 8.0, row.y, 18.0, row.h), glyph, 14.0, tone);
                    }
                    let label = Rect::new(row.x + label_x - 5.0, row.y, row.w - label_x - 6.0, row.h);
                    c.text(label, &item.label, BODY, Align::Left, color);
                    c.text(label, &item.hint, SMALL, Align::Right, t.faint);
                }
            });
        });
        self.current = current;
        result
    }
}

// A canvas needs no window, but dialogs and menus are drawn the same way in it.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::DARK;

    /// The same values again and again, until there is nothing left to draw. Returns them after every frame.
    fn run(c: &Canvas, state: &mut State, most: usize) -> Vec<[f32; 3]> {
        let (view, mut seen) = (Rect::new(0.0, 0.0, 100.0, 100.0), Vec::new());
        while seen.len() < most {
            (state.time, state.dt) = (state.time + 1.0 / 60.0, 1.0 / 60.0);
            let mut ui = Ui::begin(c, DARK, state);
            let values = [ui.glide_from(1, 0.0, 1.0, 0.2), ui.spring_from(2, 0.0, 1.0), ui.scroll("list", view, 1000.0)];
            ui.scroll_bar("list", view, 1000.0);
            ui.end();
            seen.push(values);
            if !state.animating {
                break;
            }
        }
        seen
    }

    #[test]
    fn nothing_moves_in_a_static_design() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let mut state = State { style: &UiStyle::CLASSIC, ..State::default() };
        assert_eq!(run(&c, &mut state, 9), [[1.0, 1.0, 0.0]]);
        assert!(state.wake_at.is_none());

        // The wheel takes the list to its place at once. One more frame shows whatever else has come of that.
        (state.input.mouse, state.input.wheel) = ((50.0, 50.0), 1.0);
        let seen = run(&c, &mut state, 9);
        assert_eq!(seen, [[1.0, 1.0, 92.0]; 2]);
        assert!(state.wake_at.is_none());

        // Everything is where it belongs already when the design changes, so nothing starts to move because of it.
        state.style = &UiStyle::DEFAULT;
        let seen = run(&c, &mut state, 200);
        assert!(seen.iter().all(|values| *values == [1.0, 1.0, 92.0]), "{seen:?}");
        // From the other design something may still be on its way.
        let mut state = State::default();
        assert!(run(&c, &mut state, 2)[1][0] < 1.0);
        state.style = &UiStyle::CLASSIC;
        assert_eq!(run(&c, &mut state, 9), [[1.0, 1.0, 0.0]]);
        drop(c);
        crate::gfx::shutdown();
    }

    /// What follows from a click may be drawn before it, and no motion brings another frame.
    #[test]
    fn whatever_somebody_does_is_followed_by_one_more_frame() {
        let c = Canvas::offscreen(100.0, 100.0, 1.0).unwrap();
        let key = Key { code: VK_F2.0, ctrl: false, shift: false, alt: false, again: false };
        let events: [fn(&mut Input, Key); 6] = [
            |input, _| input.pressed = true,
            |input, _| input.released = true,
            |input, _| input.right = true,
            |input, _| input.wheel = 1.0,
            |input, key| input.keys.push(key),
            |input, _| input.text.push('가'),
        ];
        for (style, more) in [(&UiStyle::CLASSIC, true), (&UiStyle::DEFAULT, false)] {
            for event in events {
                let mut state = State { style, ..State::default() };
                event(&mut state.input, key);
                let mut frame = || {
                    Ui::begin(&c, DARK, &mut state).end();
                    state.animating
                };
                assert_eq!([frame(), frame()], [more, false]);
            }
        }
        drop(c);
        crate::gfx::shutdown();
    }

    /// In a corner of the window the menu has to move until it lies under the mouse that opened it.
    #[test]
    fn a_menu_does_not_choose_by_the_click_that_opens_it() {
        let c = Canvas::offscreen(400.0, 300.0, 1.0).unwrap();
        let mut state = State::default();
        let button = Rect::new(340.0, 100.0, 50.0, 60.0);
        let items = (0..4).map(|i| MenuItem::new(i, None, "항목")).collect();
        let mut menu = Menu::below(button, items);
        // There is no room for it above, and not enough below.
        state.input.mouse = (360.0, 158.0);
        let mut frame = |pressed, released| {
            state.input.pressed = pressed;
            state.input.released = released;
            if released && menu.fresh {
                state.captured = Some(id("button"));
            }
            let mut ui = Ui::begin(&c, DARK, &mut state);
            let result = menu.frame(&mut ui);
            ui.end();
            (match result {
                MenuResult::Open => None,
                MenuResult::Closed => Some(u32::MAX),
                MenuResult::Chosen(item) => Some(item),
            }, state.captured.is_none())
        };
        assert_eq!(frame(false, true), (None, true));
        assert_eq!(frame(false, false), (None, true));
        // The next click counts.
        assert_eq!(frame(true, false).0, None);
        assert!(matches!(frame(false, true), (Some(0..=3), true)));
        drop(c);
        crate::gfx::shutdown();
    }

    /// Another window may take the mouse away while it lies on something.
    #[test]
    fn whatever_is_taken_away_is_not_clicked() {
        let c = Canvas::offscreen(400.0, 300.0, 1.0).unwrap();
        let mut state = State::default();
        state.input.mouse = (20.0, 20.0);
        let mut frame = |pressed, released, cancelled| {
            (state.input.pressed, state.input.released, state.input.cancelled) = (pressed, released, cancelled);
            state.input.down = pressed;
            let mut ui = Ui::begin(&c, DARK, &mut state);
            let touch = ui.touch(id("button"), Rect::new(10.0, 10.0, 50.0, 50.0));
            ui.end();
            assert!(!state.input.released && !state.input.cancelled);
            (touch.held, touch.clicked, state.captured.is_some())
        };
        frame(false, false, false);
        assert_eq!(frame(true, false, false), (true, false, true));
        // Nothing holds on to it any more, and the next click counts again.
        assert_eq!(frame(false, true, true), (false, false, false));
        assert_eq!([frame(true, false, false), frame(false, true, false)], [(true, false, true), (false, true, false)]);

        // Menus also listen to a button that went down before they were there.
        let mut menu = Menu::at((10.0, 10.0), (0..3).map(|i| MenuItem::new(i, None, "항목")).collect());
        let mut choose = |released, cancelled| {
            (state.input.mouse, state.input.released, state.input.cancelled) = ((60.0, 30.0), released, cancelled);
            let mut ui = Ui::begin(&c, DARK, &mut state);
            let result = menu.frame(&mut ui);
            ui.end();
            matches!(result, MenuResult::Chosen(_))
        };
        assert_eq!([choose(false, false), choose(true, true), choose(true, false)], [false, false, true]);
        drop(c);
        crate::gfx::shutdown();
    }

    /// It may lie on something dangerous while somebody uses the arrow keys.
    #[test]
    fn a_mouse_that_lies_still_does_not_choose() {
        let c = Canvas::offscreen(400.0, 300.0, 1.0).unwrap();
        let row = UiStyle::DEFAULT.menu_row;
        let over = |i: usize| (60.0, 5.0 + 10.0 + row * (i as f32 + 0.5));
        // The mouse may have been there before the menu, or have come to the last item afterwards.
        for (comes_later, keys, expected) in [(false, &[VK_DOWN][..], 0), (false, &[VK_UP, VK_UP], 1), (true, &[VK_UP], 1), (true, &[VK_DOWN], 0), (true, &[], 2)] {
            let mut state = State::default();
            let mut menu = Menu::at((10.0, 10.0), (0..3).map(|i| MenuItem::new(i, None, "항목")).collect());
            let mut frame = |mouse, key: Option<VIRTUAL_KEY>, pressed, released| {
                (state.input.mouse, state.input.pressed, state.input.released) = (mouse, pressed, released);
                state.input.keys.extend(key.map(|key| Key { code: key.0, ctrl: false, shift: false, alt: false, again: false }));
                let mut ui = Ui::begin(&c, DARK, &mut state);
                let result = menu.frame(&mut ui);
                ui.end();
                if let MenuResult::Chosen(item) = result { Some(item) } else { None }
            };
            let still = over(2);
            for mouse in [if comes_later { over(0) } else { still }, still, still] {
                assert_eq!(frame(mouse, None, false, false), None);
            }
            for key in keys {
                assert_eq!(frame(still, Some(*key), false, false), None);
                assert_eq!(frame(still, None, false, false), None);
            }
            assert_eq!(frame(still, Some(VK_RETURN), false, false), Some(expected), "{keys:?}");
            // A click means what lies under it, wherever the keyboard is.
            assert_eq!((frame(still, None, true, false), frame(still, None, false, true)), (None, Some(2)));
            // As soon as it moves, the mouse decides again.
            frame((over(1).0 + 5.0, over(1).1), None, false, false);
            assert_eq!(frame(over(1), Some(VK_RETURN), false, false), Some(1));
        }
        drop(c);
        crate::gfx::shutdown();
    }
}
