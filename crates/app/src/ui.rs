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

/// Whoever moves the mouse that far with its button down wants to move the window. Anything less is still a click.
const PULL: f32 = 6.0;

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
    /// Where the button went down on something that the window can be moved by, for as long as that may still be a click.
    grip: Option<(f32, f32)>,
    /// Asks Windows to move the window along with the mouse after this frame, until the button comes up.
    pub move_window: bool,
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

    /// Lets somebody move the window by the empty part of a page, which `touch` is about. Whatever lies on top of that has got the press
    /// itself. `is_free` says that pulling there means nothing else. A full screen is only moved by its bar, and the second click of two
    /// is not the beginning of anything.
    pub fn move_window_by(&mut self, touch: Touch, is_free: bool) {
        let is_free = is_free && !self.is_blocked() && !self.s.fullscreen;
        let mouse = self.s.input.mouse;
        if touch.pressed {
            self.s.grip = (!touch.double).then_some(mouse);
        }
        self.s.grip = self.s.grip.filter(|_| is_free && touch.held);
        if self.s.grip.is_some_and(|from| (mouse.0 - from.0).abs().max((mouse.1 - from.1).abs()) >= PULL) {
            (self.s.grip, self.s.move_window) = (None, true);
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

    /// Back to the top, for a list that is new.
    fn reset_scroll(&mut self, id: Id) {
        self.s.scrolls.remove(&id);
    }

    /// Whether the content is still on its way to where it was scrolled.
    fn is_gliding(&self, id: Id) -> bool {
        self.s.scrolls.get(&id).is_some_and(|scroll| scroll.value != scroll.target)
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
    /// What comes out beside it. An item with something in here only leads there, and is never chosen itself.
    pub children: Vec<MenuItem>,
}

impl MenuItem {
    pub fn new(id: u32, glyph: Option<char>, label: impl Into<String>) -> MenuItem {
        MenuItem { id, glyph, label: label.into(), hint: String::new(), enabled: true, checked: false, children: Vec::new() }
    }

    /// Leads to more items beside it. There is only this one step: theirs are not shown.
    pub fn submenu(id: u32, glyph: Option<char>, label: impl Into<String>, children: Vec<MenuItem>) -> MenuItem {
        let enabled = !children.is_empty();
        MenuItem { children, enabled, ..MenuItem::new(id, glyph, label) }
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

    fn is_line(&self) -> bool {
        self.id == u32::MAX
    }

    fn leads_on(&self) -> bool {
        !self.children.is_empty()
    }
}

/// How large the card with some items is, and how high they are in there.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    w: f32,
    h: f32,
    row: f32,
    line: f32,
    label_x: f32,
    /// Height of all items. They can be scrolled if that is more than there is room for.
    content: f32,
    is_cut: bool,
}

impl Shape {
    /// Between the card and its items, and between the card and the edge of the window.
    const PAD: f32 = 5.0;
    const EDGE: f32 = 6.0;
    /// Room for the sign of an item that leads on, and for the scroll bar.
    const SIGN: f32 = 20.0;
    const BAR: f32 = 14.0;

    #[inline(never)]
    fn new(ui: &Ui, items: &[MenuItem], least: f32) -> Shape {
        const LINE: f32 = 9.0;
        // Lower than this, nobody can read them.
        const LEAST_ROW: f32 = 18.0;
        let window = ui.window();
        // All of it has to fit into a low window. The lines between the items go first.
        let lines = items.iter().filter(|item| item.is_line()).count() as f32;
        let count = (items.len() as f32 - lines).max(1.0);
        let most = window.h - Shape::EDGE * 2.0;
        let room = |line: f32| (most - Shape::PAD * 2.0 - lines * line) / count;
        let line = if room(LINE) < LEAST_ROW { 0.0 } else { LINE };
        let row = room(line).clamp(LEAST_ROW, ui.style.menu_row);
        let content = (items.len() as f32 - lines) * row + lines * line;
        let is_cut = content + Shape::PAD * 2.0 > most + 0.5;

        let with_icons = items.iter().any(|i| i.glyph.is_some() || i.checked);
        let label_x = if with_icons { 40.0 } else { 14.0 };
        let widest = items.iter().map(|i| {
            let hint = if i.hint.is_empty() { 0.0 } else { ui.c.text_width(&i.hint, SMALL) + 28.0 };
            ui.c.text_width(&i.label, BODY) + hint + if i.leads_on() { Shape::SIGN } else { 0.0 }
        });
        let w = widest.fold(0.0, f32::max) + label_x + 22.0 + if is_cut { Shape::BAR } else { 0.0 };
        let w = w.ceil().max(least).min(window.w - Shape::EDGE * 2.0);
        let h = if is_cut { most.max(LEAST_ROW) } else { content + Shape::PAD * 2.0 };
        Shape { w, h, row, line, label_x, content, is_cut }
    }

    fn height_of(&self, item: &MenuItem) -> f32 {
        if item.is_line() { self.line } else { self.row }
    }

    /// Where the items begin below the first one, all of them and not only those that can be seen.
    fn top_of(&self, items: &[MenuItem], at: usize) -> f32 {
        items[..at].iter().map(|item| self.height_of(item)).sum()
    }
}

/// A card that can be seen.
#[derive(Clone, Copy, Debug)]
struct Placed {
    shape: Shape,
    card: Rect,
    /// How far its items are scrolled.
    offset: f32,
    /// It lies at the left of what it belongs to.
    is_left: bool,
}

impl Placed {
    fn view(&self) -> Rect {
        self.card.inset(Shape::PAD)
    }

    /// Where an item is that begins so far below the first one.
    fn row_from(&self, top: f32, item: &MenuItem) -> Rect {
        let view = self.view();
        let w = view.w - if self.shape.is_cut { Shape::BAR } else { 0.0 };
        Rect::new(view.x, view.y + top - self.offset, w, self.shape.height_of(item))
    }

    fn row(&self, items: &[MenuItem], at: usize) -> Rect {
        self.row_from(self.shape.top_of(items, at), &items[at])
    }

    /// All of them from top to bottom. Whoever needs more than one takes them from here, because there may be hundreds.
    fn rows<'i>(&self, items: &'i [MenuItem]) -> impl Iterator<Item = (usize, &'i MenuItem, Rect)> {
        let (place, mut top) = (*self, 0.0);
        items.iter().enumerate().map(move |(at, item)| {
            let row = place.row_from(top, item);
            top += row.h;
            (at, item, row)
        })
    }

    /// The item under the mouse, if something can be done with it.
    fn item_at(&self, items: &[MenuItem], mouse: (f32, f32)) -> Option<usize> {
        let is_there = self.view().contains(mouse);
        self.rows(items).find(|(_, item, row)| is_there && item.enabled && row.contains(mouse)).map(|(at, ..)| at)
    }

    /// Where in its row the name of an item stands, its hint, and the sign of one that leads on. None of them lies on another one. If there
    /// is not enough room, the hint gets what the name leaves, but may always have half of it.
    fn parts(&self, c: &Canvas, item: &MenuItem, row: Rect) -> (Rect, Rect, Rect) {
        const GAP: f32 = 12.0;
        let mut label = Rect::new(row.x + self.shape.label_x - 5.0, row.y, (row.w - self.shape.label_x - 6.0).max(0.0), row.h);
        let sign = if item.leads_on() { label.cut_right(10.0, Shape::SIGN - 10.0) } else { Rect { x: label.right(), w: 0.0, ..label } };
        if item.hint.is_empty() {
            return (label, Rect { x: label.right(), w: 0.0, ..label }, sign);
        }
        let left = label.w - GAP - c.text_width(&item.label, BODY).ceil();
        let hint = c.text_width(&item.hint, SMALL).ceil().min(left.max((label.w - GAP) / 2.0)).max(0.0);
        let hint = label.cut_right(hint, GAP);
        (label, hint, sign)
    }
}

/// Where a card that is `w` wide and `h` high goes next to a `row` of the `card` of a menu: to its right, or to its left if there is
/// only room there. If both sides are too narrow, it lies on top of the menu, at the side with more room. Also says whether that is the
/// left one. It never leaves the window.
fn beside(card: Rect, row: Rect, (w, h): (f32, f32), window: Rect) -> (Rect, bool) {
    // They overlap a little, so that the mouse never leaves both of them on its way.
    const LAP: f32 = 3.0;
    let (right, left) = (card.right() - LAP, card.x + LAP - w);
    let (least, most) = (window.x + Shape::EDGE, window.right() - Shape::EDGE - w);
    let has_more_at_left = card.x - window.x > window.right() - card.right();
    let is_left = right > most && (left >= least || has_more_at_left);
    let x = if is_left { left } else { right }.min(most).max(least);
    let y = (row.y - Shape::PAD).min(window.bottom() - Shape::EDGE - h).max(window.y + Shape::EDGE);
    (Rect::new(x, y, w, h), is_left)
}

/// Whether a mouse that has left an item at `from` is on its way to the `card` beside it. The way may lead across other items, as long
/// as it stays between `from` and the two corners of the card that are closer.
fn heads_for(from: (f32, f32), at: (f32, f32), card: Rect, is_left: bool) -> bool {
    // Hands are not that steady.
    const SLACK: f32 = 4.0;
    let (edge, ahead) = if is_left { (card.right(), -1.0) } else { (card.x, 1.0) };
    let (whole, gone) = ((edge - from.0) * ahead, (at.0 - from.0) * ahead);
    if whole <= 0.0 || gone < 0.0 {
        return false;
    }
    let part = (gone / whole).min(1.0);
    let between = |end: f32| from.1 + (end - from.1) * part;
    at.1 >= between(card.y.min(from.1)) - SLACK && at.1 <= between(card.bottom().max(from.1)) + SLACK
}

/// The next item that something can be done with, around the end to the first one.
fn step(items: &[MenuItem], from: Option<usize>, forward: bool) -> Option<usize> {
    let usable: Vec<usize> = (0..items.len()).filter(|i| items[*i].enabled).collect();
    let (first, last) = (*usable.first()?, *usable.last()?);
    let at = from.and_then(|from| usable.iter().position(|u| *u == from));
    Some(match (at, forward) {
        (None, true) => first,
        (None, false) => last,
        (Some(at), true) => usable[(at + 1) % usable.len()],
        (Some(at), false) => usable[(at + usable.len() - 1) % usable.len()],
    })
}

/// What has come out beside an item.
struct Sub {
    /// The item that it belongs to.
    of: usize,
    current: Option<usize>,
    /// The keyboard is in here, and not in the menu itself.
    has_keys: bool,
    /// The wheel moves its items along under the mouse.
    is_turned: bool,
    since: f64,
    /// Where it was in the last frame, and whether that is at the left of the menu.
    card: Rect,
    is_left: bool,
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
    sub: Option<Sub>,
    /// The item that the mouse has come to, and when it takes effect if the mouse stays there.
    waiting: Option<(usize, f64)>,
    /// Where the mouse was the last time on the item whose submenu is open.
    left_at: Option<(f32, f32)>,
    /// The wheel moves the items of the menu itself along under the mouse.
    is_turned: bool,
}

pub enum MenuResult {
    Open,
    Closed,
    Chosen(u32),
}

impl Menu {
    /// Seconds until a submenu comes out under the mouse, and for how long it waits for a mouse that is on its way there.
    const DELAY: f64 = 0.12;
    const GRACE: f64 = 0.3;
    /// The second click of somebody who has clicked an item twice does not count for what has come out under it.
    const TWICE: f64 = 0.4;

    /// Whether something can be chosen in here, no matter in which of the two steps.
    #[cfg(test)]
    pub fn has(&self, id: u32) -> bool {
        self.items.iter().any(|item| item.id == id || item.children.iter().any(|child| child.id == id))
    }

    /// What can be seen right after it has been opened, without the lines.
    #[cfg(test)]
    pub fn rows(&self) -> Vec<u32> {
        self.items.iter().filter(|item| !item.is_line()).map(|item| item.id).collect()
    }

    /// The same for what comes out beside one of them.
    #[cfg(test)]
    pub fn rows_of(&self, id: u32) -> Vec<u32> {
        let children = self.items.iter().filter(|item| item.id == id).flat_map(|item| &item.children);
        children.filter(|item| !item.is_line()).map(|item| item.id).collect()
    }

    pub fn at(at: (f32, f32), items: Vec<MenuItem>) -> Menu {
        Menu::below(Rect::new(at.0, at.1, 0.0, 0.0), items)
    }

    pub fn below(anchor: Rect, items: Vec<MenuItem>) -> Menu {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let key = id(("menu", COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let gap = if anchor.h > 0.0 { 5.0 } else { 0.0 };
        Menu {
            at: (anchor.x, anchor.bottom() + gap),
            above: anchor.y - gap,
            items,
            current: None,
            least: 150.0,
            key,
            fresh: true,
            last_mouse: OUTSIDE,
            sub: None,
            waiting: None,
            left_at: None,
            is_turned: false,
        }
    }

    fn sub_key(&self, of: usize) -> Id {
        id((self.key, "beside", of))
    }

    /// Lets the items beside `of` come out. Whoever uses the keyboard is in there at once.
    fn open(&mut self, ui: &mut Ui, of: usize, by_key: bool) {
        (self.current, self.waiting) = (Some(of), None);
        if self.sub.as_ref().is_none_or(|sub| sub.of != of) {
            ui.reset_motion(self.sub_key(of));
            // It may have been here before, and was left further down.
            ui.reset_scroll(self.sub_key(of));
            self.left_at = (!by_key).then_some(ui.s.input.mouse);
            self.sub = Some(Sub { of, current: None, has_keys: false, is_turned: false, since: ui.s.time, card: Rect::default(), is_left: false });
            ui.s.animating = true;
        }
        if let Some(sub) = self.sub.as_mut().filter(|_| by_key) {
            (sub.has_keys, sub.is_turned) = (true, false);
            sub.current = sub.current.or(step(&self.items[of].children, None, true));
            let current = sub.current;
            Menu::reveal(ui, self.sub_key(of), &self.items[of].children, 0.0, current);
        }
    }

    fn close_sub(&mut self, ui: &mut Ui) -> bool {
        self.waiting = None;
        let was_open = self.sub.take().is_some();
        ui.s.animating |= was_open;
        was_open
    }

    /// Scrolls to an item that the keyboard has come to.
    fn reveal(ui: &mut Ui, key: Id, items: &[MenuItem], least: f32, at: Option<usize>) {
        let shape = Shape::new(ui, items, least);
        if let Some(at) = at.filter(|_| shape.is_cut) {
            let top = shape.top_of(items, at);
            ui.show_part(key, shape.h - Shape::PAD * 2.0, top, top + shape.row);
        }
    }

    #[inline(never)]
    fn heed_keys(&mut self, ui: &mut Ui) -> Option<MenuResult> {
        if ui.key(VK_ESCAPE) && !self.close_sub(ui) {
            return Some(MenuResult::Closed);
        }
        for (key, forward) in [(VK_DOWN, true), (VK_UP, false)] {
            if !ui.key(key) {
                continue;
            }
            self.waiting = None;
            if let Some(sub) = self.sub.as_mut().filter(|sub| sub.has_keys) {
                let (of, items) = (sub.of, &self.items[sub.of].children);
                (sub.current, sub.is_turned) = (step(items, sub.current, forward), false);
                Menu::reveal(ui, self.sub_key(of), &self.items[of].children, 0.0, self.sub.as_ref().and_then(|sub| sub.current));
            } else {
                self.close_sub(ui);
                (self.current, self.is_turned) = (step(&self.items, self.current, forward), false);
                Menu::reveal(ui, self.key, &self.items, self.least, self.current);
            }
        }
        if ui.key(VK_LEFT) && self.close_sub(ui) {
            self.is_turned = false;
        }
        let (goes_in, chooses) = (ui.key(VK_RIGHT), ui.key_once(VK_RETURN) || ui.key_once(VK_SPACE));
        if !goes_in && !chooses {
            return None;
        }
        if let Some(sub) = self.sub.as_ref().filter(|sub| sub.has_keys) {
            return sub.current.filter(|_| chooses).map(|at| MenuResult::Chosen(self.items[sub.of].children[at].id));
        }
        let at = self.current?;
        if self.items[at].leads_on() {
            self.is_turned = false;
            self.open(ui, at, true);
            return None;
        }
        chooses.then(|| MenuResult::Chosen(self.items[at].id))
    }

    /// The mouse has moved to an item of the menu itself.
    fn point_at(&mut self, ui: &mut Ui, at: usize) {
        let (mouse, now) = (ui.s.input.mouse, ui.s.time);
        if let Some(sub) = &mut self.sub {
            if sub.of == at {
                (sub.has_keys, sub.current) = (false, None);
                (self.current, self.waiting, self.left_at) = (Some(at), None, Some(mouse));
                return;
            }
            if self.left_at.is_some_and(|from| heads_for(from, mouse, sub.card, sub.is_left)) {
                self.waiting = Some((at, now + Menu::GRACE));
                return;
            }
            self.close_sub(ui);
        }
        self.current = Some(at);
        if !self.items[at].leads_on() {
            self.waiting = None;
        } else if self.waiting.is_none_or(|(other, _)| other != at) {
            self.waiting = Some((at, now + Menu::DELAY));
        }
    }

    /// Lets the item that the mouse has stayed on take effect.
    fn heed_waiting(&mut self, ui: &mut Ui) {
        let Some((at, until)) = self.waiting.filter(|_| !ui.s.input.down) else { return };
        if ui.s.time < until {
            return ui.wake_in(until - ui.s.time);
        }
        if self.items[at].leads_on() {
            self.open(ui, at, false);
        } else {
            self.close_sub(ui);
            self.current = Some(at);
        }
    }

    /// Handles the wheel, and says how far the items on a card are scrolled.
    fn offset(ui: &mut Ui, key: Id, shape: &Shape, card: Rect) -> f32 {
        if shape.is_cut { ui.scroll_at(key, card.inset(Shape::PAD), shape.content) } else { 0.0 }
    }

    /// Where the menu itself is, and whether it opens downwards.
    fn place(&self, ui: &mut Ui) -> (Placed, bool) {
        let window = ui.window();
        let shape = Shape::new(ui, &self.items, self.least);
        let Shape { w, h, .. } = shape;
        let x = self.at.0.min(window.w - w - Shape::EDGE).max(Shape::EDGE);
        let down = self.at.1 + h <= window.h - Shape::EDGE || self.above - h < Shape::EDGE;
        let y = if down { self.at.1.min(window.h - h - Shape::EDGE).max(Shape::EDGE) } else { self.above - h };
        let card = Rect::new(ui.c.snap(x), ui.c.snap(y), w, h);
        let offset = Menu::offset(ui, self.key, &shape, card);
        (Placed { shape, card, offset, is_left: false }, down)
    }

    /// Where its open submenu is, if there is one.
    fn place_sub(&mut self, ui: &mut Ui, main: &Placed) -> Option<Placed> {
        let of = self.sub.as_ref()?.of;
        let shape = Shape::new(ui, &self.items[of].children, 0.0);
        let (card, is_left) = beside(main.card, main.row(&self.items, of), (shape.w, shape.h), ui.window());
        let card = Rect::new(ui.c.snap(card.x), ui.c.snap(card.y), card.w, card.h);
        let offset = Menu::offset(ui, self.sub_key(of), &shape, card);
        if let Some(sub) = &mut self.sub {
            (sub.card, sub.is_left) = (card, is_left);
        }
        Some(Placed { shape, card, offset, is_left })
    }

    pub fn frame(&mut self, ui: &mut Ui) -> MenuResult {
        ui.no_drag(ui.window());
        let is_fresh = std::mem::take(&mut self.fresh);
        if is_fresh {
            self.last_mouse = ui.s.input.mouse;
            // The click that opened the menu must neither close it again nor choose what happens to lie under the mouse.
            ui.s.input.pressed = false;
            ui.s.input.right = false;
            if std::mem::take(&mut ui.s.input.released) {
                // The end of the frame does not hear about it any more.
                ui.s.captured = None;
            }
            // A picker begins with what is chosen.
            Menu::reveal(ui, self.key, &self.items, self.least, self.current);
        }
        let mouse = ui.s.input.mouse;
        let has_moved = std::mem::replace(&mut self.last_mouse, mouse) != mouse;
        let mut result = self.heed_keys(ui).unwrap_or(MenuResult::Open);

        // The wheel belongs to the card that lies on top.
        let is_beside = self.sub.as_ref().is_some_and(|sub| sub.card.contains(mouse));
        let wheel = if is_beside { std::mem::take(&mut ui.s.input.wheel) } else { 0.0 };
        let turned = ui.s.input.wheel != 0.0;
        let (main, down) = self.place(ui);
        // The menu has taken it. As long as its items are on their way, others come under a mouse that lies still.
        let is_turned = self.is_turned || turned && ui.s.input.wheel == 0.0;
        self.is_turned = is_turned && ui.is_gliding(self.key);
        ui.s.input.wheel += wheel;
        let mut beside = self.place_sub(ui, &main);

        let sub_key = self.sub.as_ref().map(|sub| self.sub_key(sub.of));
        let [is_main_pulled, is_sub_pulled] = [Some(self.key), sub_key].map(|key| key.is_some_and(|key| ui.s.captured == Some(key ^ 0x5C)));
        let is_pulled = is_main_pulled || is_sub_pulled;
        // The same for what has come out beside it.
        let mut is_sub_moved = is_sub_pulled;
        if let Some((sub, key)) = self.sub.as_mut().zip(sub_key) {
            let is_turned = sub.is_turned || wheel != 0.0 && ui.s.input.wheel == 0.0;
            sub.is_turned = is_turned && ui.is_gliding(key);
            is_sub_moved |= is_turned;
            if is_sub_moved {
                // It may have moved out of sight. Only what is under the mouse now can be meant.
                sub.current = None;
            }
        }
        let (is_let_go, is_blocked) = (ui.s.input.is_let_go() && !is_pulled, ui.is_blocked());
        if is_turned || is_pulled {
            // Whatever the mouse was waiting for has moved away.
            self.waiting = None;
        }
        if is_turned {
            // It lies still, and is not on its way to a submenu.
            self.left_at = None;
        }
        if is_turned || is_main_pulled {
            self.close_sub(ui);
            self.current = None;
        }
        let before = self.sub.as_ref().map(|sub| sub.of);
        if let Some((sub, place)) = self.sub.as_mut().zip(beside.as_ref()).filter(|(_, place)| place.card.contains(mouse)) {
            let items = &self.items[sub.of].children;
            let at = place.item_at(items, mouse);
            if (has_moved || is_sub_moved) && !is_blocked {
                sub.has_keys = true;
                sub.current = at;
                (self.current, self.waiting) = (Some(sub.of), None);
            }
            if let Some(at) = at.filter(|_| is_let_go && (sub.current.is_some() || ui.s.time - sub.since > Menu::TWICE)) {
                result = MenuResult::Chosen(items[at].id);
            }
        } else if main.card.contains(mouse) {
            let at = main.item_at(&self.items, mouse);
            if let Some(at) = at.filter(|_| (has_moved || is_turned) && !is_blocked) {
                self.point_at(ui, at);
            }
            if let Some(at) = at.filter(|_| is_let_go) {
                if self.items[at].leads_on() {
                    self.open(ui, at, false);
                } else {
                    result = MenuResult::Chosen(self.items[at].id);
                }
            }
        } else {
            if ui.s.input.pressed || ui.s.input.right {
                result = MenuResult::Closed;
            }
            if has_moved {
                self.waiting = None;
            }
        }
        self.heed_waiting(ui);
        if self.sub.as_ref().map(|sub| sub.of) != before {
            beside = self.place_sub(ui, &main);
        }

        let shown = ui.glide_from(self.key, 0.0, 1.0, 0.13);
        let slide = (1.0 - shown) * if down { -7.0 } else { 7.0 };
        Menu::draw(ui, self.key, &self.items, &main, self.current, shown, (0.0, slide));
        if let Some((sub, place)) = self.sub.as_ref().zip(beside) {
            let key = self.sub_key(sub.of);
            let shown = ui.glide_from(key, 0.0, 1.0, 0.13);
            let slide = (1.0 - shown) * if place.is_left { 7.0 } else { -7.0 };
            Menu::draw(ui, key, &self.items[sub.of].children, &place, sub.current, shown, (slide, 0.0));
        }
        result
    }

    #[inline(never)]
    fn draw(ui: &mut Ui, key: Id, items: &[MenuItem], place: &Placed, current: Option<usize>, shown: f32, slide: (f32, f32)) {
        let (c, t, style, card, shape) = (ui.c, ui.t, ui.style, place.card, place.shape);
        // Nothing below it lights up between its rows.
        ui.touch(key, card);
        c.transformed(1.0, (0.0, 0.0), slide, || {
            style.shadow(c, card.moved(0.0, 5.0), style.menu, 18.0, 0.26 * shown);
            c.layer(card.inset(-1.0), 0.0, shown, || {
                c.fill(card, style.menu, t.popup);
                c.border(card, style.menu, t.popup_line, style.edge(c));
                if shape.is_cut {
                    ui.push_clip(place.view());
                }
                let view = place.view();
                for (i, item, row) in place.rows(items) {
                    if shape.is_cut && (row.bottom() <= view.y || row.y >= view.bottom()) {
                        continue;
                    }
                    if item.is_line() {
                        if row.h > 0.0 {
                            c.fill(Rect::new(row.x + 8.0, row.cy(), row.w - 16.0, 1.0), 0.0, t.line);
                        }
                        continue;
                    }
                    ui.touch(id((key, i)), row);
                    if current == Some(i) {
                        c.fill(row, style.item, t.hover);
                    }
                    let color = if item.enabled { t.text } else { t.faint };
                    let glyph = if item.checked { Some(icon::CHECK) } else { item.glyph };
                    if let Some(glyph) = glyph {
                        let tone = if item.checked { t.accent } else { color };
                        c.icon(Rect::new(row.x + 8.0, row.y, 18.0, row.h), glyph, 14.0, tone);
                    }
                    let (label, hint, sign) = place.parts(c, item, row);
                    if item.leads_on() {
                        c.icon(sign, icon::CHEVRON, 9.0, if current == Some(i) { t.text } else { t.dim });
                    }
                    c.text(label, &item.label, BODY, Align::Left, color);
                    c.text(hint, &item.hint, SMALL, Align::Right, t.faint);
                }
                if shape.is_cut {
                    ui.pop_clip();
                    ui.scroll_bar_at(key, place.view(), shape.content);
                }
            });
        });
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

    #[test]
    fn a_window_is_only_moved_by_pulling_at_an_empty_place() {
        let c = Canvas::offscreen(400.0, 300.0, 1.0).unwrap();
        #[derive(Clone, Copy)]
        struct Case {
            from: (f32, f32),
            double: bool,
            is_free: bool,
            fullscreen: bool,
            blocked: bool,
        }
        // Says after which of these movements the window is moved.
        let pull = |case: Case, way: &[(f32, f32)]| {
            let mut state = State { fullscreen: case.fullscreen, ..State::default() };
            state.input.mouse = case.from;
            let mut frame = |mouse: (f32, f32), pressed: bool, down: bool| {
                state.input.mouse = mouse;
                (state.input.pressed, state.input.double, state.input.down, state.input.released) = (pressed, pressed && case.double, down, !down);
                let mut ui = Ui::begin(&c, DARK, &mut state);
                let touch = ui.touch(id("page"), Rect::new(0.0, 0.0, 400.0, 300.0));
                ui.block(case.blocked);
                ui.move_window_by(touch, case.is_free);
                ui.block(false);
                ui.touch(id("button"), Rect::new(300.0, 200.0, 50.0, 50.0));
                ui.end();
                std::mem::take(&mut state.move_window)
            };
            assert!(!frame(case.from, false, false) && !frame(case.from, true, true));
            let moved: Vec<bool> = way.iter().map(|(x, y)| frame((case.from.0 + x, case.from.1 + y), false, true)).collect();
            // Nothing is left of it when the button comes up.
            assert!(!frame(OUTSIDE, false, false) && !frame(case.from, false, false));
            moved
        };
        let empty = Case { from: (100.0, 100.0), double: false, is_free: true, fullscreen: false, blocked: false };
        // A hand is never quite still during a click.
        assert_eq!(pull(empty, &[(0.0, 0.0), (5.0, -5.0), (-5.9, 5.9), (0.0, 0.0)]), [false; 4]);
        for far in [(6.0, 0.0), (-6.0, 0.0), (0.0, 6.0), (0.0, -6.0), (500.0, 90.0)] {
            // Windows is told only once.
            assert_eq!(pull(empty, &[(3.0, 3.0), far, (50.0, 50.0)]), [false, true, false], "{far:?}");
        }
        for other in [
            Case { from: (320.0, 220.0), ..empty },
            Case { double: true, ..empty },
            Case { is_free: false, ..empty },
            Case { fullscreen: true, ..empty },
            Case { blocked: true, ..empty },
        ] {
            assert_eq!(pull(other, &[(3.0, 3.0), (40.0, 40.0), (-60.0, 0.0)]), [false; 3]);
        }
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

    // ---- submenus ----

    const WINDOW: Rect = Rect::new(0.0, 0.0, 900.0, 600.0);

    #[test]
    fn a_submenu_lies_at_the_side_that_has_room() {
        let inside = |card: Rect, window: Rect| card.x >= 6.0 && card.y >= 6.0 && card.right() <= window.w - 6.0 && card.bottom() <= window.h - 6.0;
        let row = |card: Rect, at: f32| Rect::new(card.x + 5.0, card.y + 5.0 + 34.0 * at, card.w - 10.0, 34.0);
        // To the right, with its first item beside the one that it belongs to.
        let menu = Rect::new(100.0, 100.0, 250.0, 300.0);
        assert_eq!(beside(menu, row(menu, 2.0), (200.0, 150.0), WINDOW), (Rect::new(347.0, 168.0, 200.0, 150.0), false));
        // It ends where the window does, and not below that.
        assert_eq!(beside(menu, row(menu, 2.0), (200.0, 500.0), WINDOW).0.y, 94.0);
        // At the right edge, it goes to the left.
        let menu = Rect::new(600.0, 100.0, 250.0, 300.0);
        assert_eq!(beside(menu, row(menu, 0.0), (200.0, 150.0), WINDOW), (Rect::new(403.0, 100.0, 200.0, 150.0), true));
        // Exactly enough room is enough.
        let menu = Rect::new(447.0, 100.0, 250.0, 300.0);
        assert_eq!(beside(menu, row(menu, 0.0), (200.0, 150.0), WINDOW), (Rect::new(694.0, 100.0, 200.0, 150.0), false));
        assert!(beside(Rect { x: 448.0, ..menu }, row(menu, 0.0), (200.0, 150.0), WINDOW).1);

        // In the window of a song.
        let low = Rect::new(0.0, 0.0, 480.0, 156.0);
        let menu = Rect::new(274.0, 6.0, 200.0, 144.0);
        assert_eq!(beside(menu, row(menu, 1.0), (230.0, 144.0), low), (Rect::new(47.0, 6.0, 230.0, 144.0), true));
        // Neither side has enough, so the one with more room has it, and the submenu covers some of the menu.
        for (x, is_left) in [(60.0, false), (200.0, true)] {
            let menu = Rect::new(x, 6.0, 210.0, 144.0);
            let (card, left) = beside(menu, row(menu, 0.0), (300.0, 140.0), low);
            assert!(left == is_left && inside(card, low) && card.w == 300.0, "{card:?}");
        }
        // Wherever the menu is, nothing sticks out.
        for window in [WINDOW, low, Rect::new(0.0, 0.0, 380.0, 148.0)] {
            for x in (6..window.w as i32 - 206).step_by(7) {
                for h in [30.0, 90.0, window.h - 12.0] {
                    let menu = Rect::new(x as f32, 6.0, 200.0, window.h - 12.0);
                    for at in 0..4 {
                        let card = beside(menu, row(menu, at as f32), (260.0, h), window).0;
                        assert!(inside(card, window), "{window:?} {menu:?} {card:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_mouse_may_cut_the_corner_on_its_way_to_a_submenu() {
        for is_left in [false, true] {
            // The same the other way around.
            let turn = |x: f32| if is_left { 1000.0 - x } else { x };
            let card = if is_left { Rect::new(500.0, 100.0, 200.0, 300.0) } else { Rect::new(300.0, 100.0, 200.0, 300.0) };
            let goes = |from: (f32, f32), to: (f32, f32)| heads_for((turn(from.0), from.1), (turn(to.0), to.1), card, is_left);
            let from = (200.0, 120.0);
            // Straight to it, across the items below, and with a hand that shakes.
            assert!([(250.0, 120.0), (250.0, 250.0), (299.0, 390.0), (201.0, 123.0), (200.0, 117.0)].iter().all(|to| goes(from, *to)), "{is_left}");
            // Down to another item, or away from it.
            assert!(![(200.0, 150.0), (205.0, 160.0), (190.0, 120.0), (250.0, 300.0), (250.0, 90.0)].iter().any(|to| goes(from, *to)), "{is_left}");
            // It is not beside the mouse at all.
            assert!(!goes((400.0, 120.0), (410.0, 120.0)));
        }
    }

    /// A menu with "가", "나 ▸" (11, 12 and 13, of which 12 cannot be used), "다" and "라 ▸" (31 and 32).
    struct Desk {
        c: Canvas,
        state: State,
        menu: Menu,
    }

    impl Desk {
        fn new(size: (f32, f32), at: (f32, f32), style: &'static UiStyle) -> Desk {
            let children = |ids: &[u32]| ids.iter().map(|id| MenuItem::new(*id, None, "하위 항목").enabled(*id != 12)).collect();
            let items = vec![
                MenuItem::new(1, None, "가"),
                MenuItem::submenu(2, None, "나", children(&[11, 12, 13])),
                MenuItem::separator(),
                MenuItem::new(3, None, "다"),
                MenuItem::submenu(4, None, "라", children(&[31, 32])),
            ];
            Desk::with(size, at, style, items)
        }

        fn with(size: (f32, f32), at: (f32, f32), style: &'static UiStyle, items: Vec<MenuItem>) -> Desk {
            let mut desk = Desk { c: Canvas::offscreen(size.0, size.1, 1.0).unwrap(), state: State { style, ..State::default() }, menu: Menu::at(at, items) };
            desk.state.input.mouse = at;
            assert_eq!(desk.frame(), None);
            desk
        }

        /// What was chosen, or `u32::MAX` if it was closed.
        fn frame(&mut self) -> Option<u32> {
            (self.state.time, self.state.dt) = (self.state.time + 1.0 / 60.0, 1.0 / 60.0);
            self.c.begin(Color::CLEAR);
            let mut ui = Ui::begin(&self.c, DARK, &mut self.state);
            let result = self.menu.frame(&mut ui);
            ui.end();
            self.c.end(false).unwrap();
            match result {
                MenuResult::Open => None,
                MenuResult::Closed => Some(u32::MAX),
                MenuResult::Chosen(item) => Some(item),
            }
        }

        fn press(&mut self, code: VIRTUAL_KEY) -> Option<u32> {
            self.state.input.keys.push(Key { code: code.0, ctrl: false, shift: false, alt: false, again: false });
            self.frame()
        }

        fn move_to(&mut self, to: (f32, f32)) {
            self.state.input.mouse = to;
            assert_eq!(self.frame(), None);
        }

        fn wait(&mut self, seconds: f64) {
            self.state.time += seconds;
            assert_eq!(self.frame(), None);
        }

        fn click(&mut self) -> Option<u32> {
            (self.state.input.down, self.state.input.pressed) = (true, true);
            assert_eq!(self.frame(), None);
            (self.state.input.down, self.state.input.released) = (false, true);
            self.frame()
        }

        /// The card of the menu, and that of what has come out beside it.
        fn cards(&mut self) -> (Placed, Option<Placed>) {
            let mut ui = Ui::begin(&self.c, DARK, &mut self.state);
            let main = self.menu.place(&mut ui).0;
            (main, self.menu.place_sub(&mut ui, &main))
        }

        /// The middle of an item, and of one beside that.
        fn spot(&mut self, at: usize) -> (f32, f32) {
            let row = self.cards().0.row(&self.menu.items, at);
            (row.cx(), row.cy())
        }

        fn sub_spot(&mut self, at: usize) -> (f32, f32) {
            let place = self.cards().1.unwrap();
            let row = place.row(&self.menu.items[self.menu.sub.as_ref().unwrap().of].children, at);
            (row.cx(), row.cy())
        }

        /// The item that is lit, the one whose submenu is open, and the one that is lit in there.
        fn now(&self) -> (Option<usize>, Option<usize>, Option<usize>) {
            (self.menu.current, self.menu.sub.as_ref().map(|sub| sub.of), self.menu.sub.as_ref().and_then(|sub| sub.current))
        }
    }

    #[test]
    fn submenus_can_be_reached_with_the_keyboard() {
        for style in [&UiStyle::DEFAULT, &UiStyle::CLASSIC, &UiStyle::STILL] {
            let new = || Desk::new((900.0, 600.0), (100.0, 100.0), style);
            let mut desk = new();
            // There is nothing to go into yet, and nothing beside the first item.
            assert_eq!((desk.press(VK_RIGHT), desk.now()), (None, (None, None, None)));
            for (key, now) in [
                (VK_DOWN, (Some(0), None, None)),
                (VK_RIGHT, (Some(0), None, None)),
                (VK_DOWN, (Some(1), None, None)),
                (VK_RIGHT, (Some(1), Some(1), Some(0))),
                // What cannot be used is left out, and it goes around.
                (VK_DOWN, (Some(1), Some(1), Some(2))),
                (VK_DOWN, (Some(1), Some(1), Some(0))),
                (VK_UP, (Some(1), Some(1), Some(2))),
                // There is no third step.
                (VK_RIGHT, (Some(1), Some(1), Some(2))),
                (VK_LEFT, (Some(1), None, None)),
                (VK_LEFT, (Some(1), None, None)),
                // Back in the menu, past the line.
                (VK_DOWN, (Some(3), None, None)),
                (VK_DOWN, (Some(4), None, None)),
                (VK_RETURN, (Some(4), Some(4), Some(0))),
                (VK_ESCAPE, (Some(4), None, None)),
                (VK_SPACE, (Some(4), Some(4), Some(0))),
                (VK_DOWN, (Some(4), Some(4), Some(1))),
            ] {
                assert_eq!((desk.press(key), desk.now()), (None, now), "{key:?}");
                // Nothing of it changes by itself.
                desk.wait(1.0);
                assert_eq!(desk.now(), now, "{key:?}");
            }
            assert_eq!(desk.press(VK_RETURN), Some(32));
            for (keys, expected) in [(&[VK_DOWN, VK_SPACE][..], 1), (&[VK_DOWN, VK_DOWN, VK_RIGHT, VK_UP, VK_SPACE], 13), (&[VK_UP, VK_RIGHT, VK_RETURN], 31), (&[VK_UP, VK_RIGHT, VK_ESCAPE, VK_ESCAPE], u32::MAX)] {
                let mut desk = new();
                let (last, before) = keys.split_last().unwrap();
                before.iter().for_each(|key| assert_eq!(desk.press(*key), None));
                assert_eq!(desk.press(*last), Some(expected), "{keys:?}");
            }
        }
        crate::gfx::shutdown();
    }

    #[test]
    fn submenus_come_out_under_the_mouse() {
        for style in [&UiStyle::DEFAULT, &UiStyle::CLASSIC] {
            // With room at the right, and without.
            for (at, is_left) in [(100.0, false), (890.0, true)] {
                let mut desk = Desk::new((900.0, 600.0), (at, 100.0), style);
                let (second, third, last) = (desk.spot(1), desk.spot(3), desk.spot(4));
                desk.move_to(second);
                assert_eq!(desk.now(), (Some(1), None, None));
                // It asks for the frame that it needs.
                assert!(desk.state.wake_at.is_some());
                desk.wait(0.2);
                assert_eq!((desk.now(), desk.cards().1.unwrap().is_left), ((Some(1), Some(1), None), is_left));
                let card = desk.cards().1.unwrap().card;
                assert!(WINDOW.inset(6.0).contains((card.x, card.y)) && card.right() <= 894.0);

                // Across the other items into it, which takes a moment.
                let ahead = if is_left { -1.0 } else { 1.0 };
                let edge = if is_left { card.right() } else { card.x };
                desk.move_to((edge - 20.0 * ahead, second.1));
                let inside = (edge + 15.0 * ahead, desk.sub_spot(2).1);
                for part in [0.3, 0.6, 0.9] {
                    let from = (edge - 20.0 * ahead, second.1);
                    desk.move_to((from.0 + (inside.0 - from.0) * part, from.1 + (inside.1 - from.1) * part));
                    assert_eq!(desk.now().1, Some(1), "{part}");
                }
                desk.move_to(inside);
                assert_eq!(desk.now(), (Some(1), Some(1), Some(2)));
                // Whoever goes on with the keyboard is where the mouse was.
                assert_eq!((desk.press(VK_UP), desk.now()), (None, (Some(1), Some(1), Some(0))));
                // Outside of both, nothing changes.
                desk.move_to((450.0, 590.0));
                desk.wait(1.0);
                assert_eq!(desk.now(), (Some(1), Some(1), Some(0)));

                // Back to the menu, where another item is meant at once, and its submenu takes the place of this one.
                desk.move_to(second);
                desk.move_to(last);
                assert_eq!(desk.now(), (Some(4), None, None));
                desk.wait(0.2);
                assert_eq!(desk.now(), (Some(4), Some(4), None));
                desk.move_to(third);
                desk.wait(0.5);
                assert_eq!(desk.now(), (Some(3), None, None));
                assert_eq!(desk.click(), Some(3));

                // An item that leads on is not chosen itself. A second click on it means nothing either.
                let mut desk = Desk::new((900.0, 600.0), (at, 100.0), style);
                desk.move_to(second);
                assert_eq!((desk.click(), desk.now()), (None, (Some(1), Some(1), None)));
                assert_eq!((desk.click(), desk.now().1), (None, Some(1)));
                let first = desk.sub_spot(0);
                desk.move_to(first);
                assert_eq!(desk.click(), Some(11));
                // Neither is one that cannot be used.
                let second = desk.sub_spot(1);
                desk.move_to(second);
                assert_eq!(desk.click(), None);
                desk.state.input.mouse = (450.0, 590.0);
                desk.state.input.pressed = true;
                assert_eq!(desk.frame(), Some(u32::MAX));
            }
        }
        crate::gfx::shutdown();
    }

    /// Whoever stops on the way to a submenu means the item that the mouse lies on.
    #[test]
    fn a_submenu_does_not_wait_forever() {
        let mut desk = Desk::new((900.0, 600.0), (100.0, 100.0), &UiStyle::DEFAULT);
        let (second, third) = (desk.spot(1), desk.spot(3));
        desk.move_to(second);
        desk.wait(0.2);
        let edge = desk.cards().1.unwrap().card.x;
        desk.move_to((edge - 30.0, second.1));
        desk.move_to((edge - 5.0, third.1));
        assert_eq!(desk.now(), (Some(1), Some(1), None));
        assert!(desk.state.wake_at.is_some());
        desk.wait(0.4);
        assert_eq!(desk.now(), (Some(3), None, None));
        // A click does not wait at all.
        desk.move_to(second);
        desk.wait(0.2);
        desk.move_to((edge - 30.0, second.1));
        desk.move_to((edge - 5.0, third.1));
        assert_eq!(desk.click(), Some(3));
        drop(desk);
        crate::gfx::shutdown();
    }

    /// In a narrow window, it may come out right under the mouse.
    #[test]
    fn a_mouse_that_lies_still_does_not_choose_in_a_submenu() {
        let items = || vec![MenuItem::submenu(1, None, "아주 긴 이름을 가진 첫 번째 항목입니다", (10..14).map(|id| MenuItem::new(id, None, "이것도 꽤 긴 이름을 가진 하위 항목입니다")).collect())];
        let mut desk = Desk::with((340.0, 300.0), (10.0, 10.0), &UiStyle::DEFAULT, items());
        let row = desk.spot(0);
        let edge = desk.cards().0.card.right() - 12.0;
        desk.move_to((edge, row.1));
        desk.wait(0.2);
        let card = desk.cards().1.unwrap().card;
        assert!(card.contains((edge, row.1)) && card.x >= 6.0 && card.right() <= 334.0);
        desk.wait(1.0);
        assert_eq!(desk.now(), (Some(0), Some(0), None));
        assert_eq!((desk.press(VK_RIGHT), desk.now()), (None, (Some(0), Some(0), Some(0))));
        // Two clicks at once only open it. Later on, a click means what can be seen there.
        let mut desk = Desk::with((340.0, 300.0), (10.0, 10.0), &UiStyle::DEFAULT, items());
        desk.move_to((edge, row.1));
        assert_eq!([desk.click(), desk.click()], [None, None]);
        assert_eq!(desk.now(), (Some(0), Some(0), None));
        desk.wait(1.0);
        assert_eq!(desk.click(), Some(10));
        drop(desk);
        crate::gfx::shutdown();
    }

    /// Nothing ends up where nobody can get to it, in either of the designs.
    #[test]
    fn all_of_a_menu_can_be_reached_in_a_low_window() {
        let many = |ids: std::ops::Range<u32>| ids.map(|id| MenuItem::new(id, None, "항목")).collect::<Vec<_>>();
        for (style, high) in [(&UiStyle::DEFAULT, 34.0), (&UiStyle::CLASSIC, 26.0)] {
            for size in [(480.0, 156.0), (380.0, 148.0), (900.0, 600.0)] {
                let mut items = many(0..6);
                items.insert(3, MenuItem::separator());
                items.push(MenuItem::submenu(6, None, "더", many(100..140)));
                let mut desk = Desk::with(size, (size.0 - 20.0, 80.0), style, items);
                let main = desk.cards().0;
                let window = Rect::new(0.0, 0.0, size.0, size.1);
                let is_inside = |card: Rect| card.x >= 6.0 && card.y >= 6.0 && card.right() <= window.w - 6.0 && card.bottom() <= window.h - 6.0;
                assert!(is_inside(main.card) && !main.shape.is_cut, "{main:?}");
                let is_low = size.1 < 200.0;
                assert_eq!((main.shape.row, main.shape.line), if is_low { (main.shape.row.clamp(18.0, 20.0), 0.0) } else { (high, 9.0) });

                // The submenu has more than there is room for, and follows the keyboard.
                desk.press(VK_UP);
                desk.press(VK_RIGHT);
                for step in [VK_DOWN; 39] {
                    desk.press(step);
                }
                (0..60).for_each(|_| desk.wait(0.0));
                let sub = desk.cards().1.unwrap();
                assert!(is_inside(sub.card) && sub.is_left && sub.shape.is_cut, "{sub:?}");
                let last = sub.row(&desk.menu.items[7].children, 39);
                assert!(last.y >= sub.view().y - 0.5 && last.bottom() <= sub.view().bottom() + 0.5, "{last:?} {sub:?}");
                // So does a click, and the wheel leads back.
                desk.move_to((last.cx(), last.cy()));
                assert_eq!(desk.click(), Some(139));
                desk.state.input.wheel = -50.0;
                (0..90).for_each(|_| desk.wait(0.0));
                assert_eq!((desk.cards().0.offset, desk.cards().1.unwrap().offset), (0.0, 0.0));
            }
        }
        crate::gfx::shutdown();
    }

    /// In the window of a song, at the left edge and at the right one, where submenus come out to the left.
    const LOW: [((f32, f32), bool); 2] = [((10.0, 10.0), false), ((470.0, 10.0), true)];

    /// Whoever leaves a submenu at its end and comes back must not choose what nobody can see.
    #[test]
    fn a_submenu_begins_at_its_top_whenever_it_is_opened() {
        for style in [&UiStyle::DEFAULT, &UiStyle::CLASSIC] {
            for (at, is_left) in LOW {
                let children = (10..22).map(|id| MenuItem::new(id, None, "항목")).collect();
                let mut desk = Desk::with((480.0, 156.0), at, style, vec![MenuItem::submenu(1, None, "자막", children), MenuItem::new(2, None, "다른 것")]);
                let settle = |desk: &mut Desk| (0..60).for_each(|_| desk.wait(0.0));
                let is_seen = |desk: &mut Desk, at: usize| {
                    let place = desk.cards().1.unwrap();
                    let row = place.row(&desk.menu.items[0].children, at);
                    assert!(place.is_left == is_left && place.shape.is_cut, "{place:?}");
                    row.y >= place.view().y - 0.5 && row.bottom() <= place.view().bottom() + 0.5
                };
                for key in [VK_DOWN, VK_RIGHT, VK_UP] {
                    assert_eq!(desk.press(key), None);
                }
                settle(&mut desk);
                assert!(desk.now() == (Some(0), Some(0), Some(11)) && is_seen(&mut desk, 11) && !is_seen(&mut desk, 0));
                assert_eq!((desk.press(VK_LEFT), desk.press(VK_RIGHT)), (None, None));
                // At once, and not only after it has come back from there.
                assert!(desk.now() == (Some(0), Some(0), Some(0)) && is_seen(&mut desk, 0) && !is_seen(&mut desk, 11));
                assert_eq!(desk.press(VK_RETURN), Some(10));
            }
        }
        crate::gfx::shutdown();
    }

    /// Enter means what is lit, so that must be something that can be seen.
    #[test]
    fn whatever_scrolls_out_of_sight_is_not_chosen() {
        for style in [&UiStyle::DEFAULT, &UiStyle::CLASSIC] {
            for (at, is_left) in LOW {
                // The mouse lies on the first of them.
                let open = || {
                    let children = (10..30).map(|id| MenuItem::new(id, None, "항목")).collect();
                    let mut desk = Desk::with((480.0, 156.0), at, style, vec![MenuItem::submenu(1, None, "자막", children), MenuItem::new(2, None, "다른 것")]);
                    let parent = desk.spot(0);
                    desk.move_to(parent);
                    desk.wait(0.2);
                    let first = desk.sub_spot(0);
                    desk.move_to(first);
                    assert_eq!((desk.now(), desk.cards().1.unwrap().is_left), ((Some(0), Some(0), Some(0)), is_left));
                    desk
                };
                let settle = |desk: &mut Desk| (0..60).for_each(|_| desk.wait(0.0));
                let under = |desk: &mut Desk| {
                    // Nothing glides on while somebody looks.
                    desk.state.dt = 0.0;
                    let place = desk.cards().1.unwrap();
                    place.item_at(&desk.menu.items[0].children, desk.state.input.mouse)
                };
                let is_seen = |desk: &mut Desk, at: usize| {
                    let place = desk.cards().1.unwrap();
                    let row = place.row(&desk.menu.items[0].children, at);
                    row.bottom() > place.view().y && row.y < place.view().bottom()
                };

                // To the end, and something is pressed meanwhile that the menu does not know.
                let mut desk = open();
                desk.state.input.wheel = 50.0;
                desk.wait(0.0);
                assert_eq!(desk.now().2, under(&mut desk));
                assert_eq!(desk.press(VK_A), None);
                settle(&mut desk);
                let end = under(&mut desk).unwrap();
                assert!(end > 5 && desk.now() == (Some(0), Some(0), Some(end)) && is_seen(&mut desk, end) && !is_seen(&mut desk, 0));
                assert_eq!(desk.press(VK_RETURN), Some(10 + end as u32));
                // The keyboard goes on from there, and scrolls without the mouse.
                for step in 1..=3 {
                    assert_eq!((desk.press(VK_UP), desk.now().2), (None, Some(end - step)));
                }
                settle(&mut desk);
                assert!(desk.now().2 == Some(end - 3) && is_seen(&mut desk, end - 3));
                // Also if the wheel has not come to rest yet.
                desk.state.input.wheel = -50.0;
                desk.wait(0.0);
                let now = desk.now().2.unwrap();
                assert_eq!(desk.press(VK_DOWN), None);
                settle(&mut desk);
                assert!(desk.now().2 == Some(now + 1) && is_seen(&mut desk, now + 1));

                // Something that cannot be used comes under the mouse.
                let mut desk = open();
                desk.menu.items[0].children[end].enabled = false;
                desk.state.input.wheel = 50.0;
                settle(&mut desk);
                assert_eq!((desk.now(), desk.press(VK_RETURN)), ((Some(0), Some(0), None), None));

                // The mouse goes away while they are on their way.
                let mut desk = open();
                desk.state.input.wheel = 50.0;
                desk.wait(0.0);
                desk.move_to((if is_left { 2.0 } else { 478.0 }, 154.0));
                settle(&mut desk);
                // In a static design they have arrived before, so what was under it can still be seen.
                assert_eq!(desk.now(), (Some(0), Some(0), style.static_mode.then_some(end)));
                assert!(!style.static_mode || is_seen(&mut desk, end));

                // The scroll bar does the same.
                let mut desk = open();
                let view = desk.cards().1.unwrap().view();
                desk.move_to((view.right() - 5.0, view.y + 10.0));
                assert_eq!((desk.press(VK_DOWN), desk.now().2), (None, Some(0)));
                (desk.state.input.down, desk.state.input.pressed) = (true, true);
                desk.wait(0.0);
                desk.move_to((view.right() - 5.0, view.bottom() - 6.0));
                desk.wait(0.0);
                assert!(!is_seen(&mut desk, 0));
                assert_eq!((desk.now(), desk.press(VK_RETURN)), ((Some(0), Some(0), None), None));
                (desk.state.input.down, desk.state.input.released) = (false, true);
                desk.wait(0.0);
                assert_eq!(desk.press(VK_RETURN), None);

                // Neither does the menu itself choose what has gone, even when an unrelated key is pressed mid-glide.
                let items: Vec<MenuItem> = (0..20).map(|id| MenuItem::new(id, None, "항목")).collect();
                let mut desk = Desk::with((480.0, 156.0), at, style, items);
                let second = desk.spot(1);
                desk.move_to(second);
                assert_eq!(desk.now().0, Some(1));
                desk.state.input.wheel = 50.0;
                desk.wait(0.0);
                assert_eq!(desk.press(VK_A), None);
                assert_eq!(desk.press(VK_LEFT), None);
                settle(&mut desk);
                let main_end = desk.cards().0.item_at(&desk.menu.items, desk.state.input.mouse).unwrap();
                assert!(main_end > 5 && desk.now().0 == Some(main_end));
                assert_eq!(desk.press(VK_RETURN), Some(main_end as u32));

                // Scrolling the main menu onto a disabled row while a submenu is open clears both.
                let mut items: Vec<MenuItem> = (0..20).map(|id| MenuItem::new(id, None, "항목")).collect();
                items[1] = MenuItem::submenu(1, None, "항목", vec![MenuItem::new(100, None, "하위")]);
                items[main_end].enabled = false;
                let mut desk = Desk::with((480.0, 156.0), at, style, items);
                let second = desk.spot(1);
                desk.move_to(second);
                desk.wait(0.2);
                assert_eq!(desk.now().1, Some(1));
                desk.state.input.wheel = 50.0;
                settle(&mut desk);
                assert_eq!((desk.now(), desk.press(VK_RETURN)), ((None, None, None), None));
            }

            // A mouse that comes to a line, or to something that cannot be used, means neither that nor what it was on before.
            for at in [100.0, 890.0] {
                let mut desk = Desk::new((900.0, 600.0), (at, 100.0), style);
                desk.menu.items[1].children.insert(2, MenuItem::separator());
                let parent = desk.spot(1);
                desk.move_to(parent);
                desk.wait(0.2);
                for other in [1, 2] {
                    let (first, other) = (desk.sub_spot(0), desk.sub_spot(other));
                    desk.move_to(first);
                    assert_eq!(desk.now(), (Some(1), Some(1), Some(0)));
                    desk.move_to(other);
                    assert_eq!((desk.now(), desk.press(VK_RETURN)), ((Some(1), Some(1), None), None));
                }
            }
        }
        crate::gfx::shutdown();
    }

    /// The items move, and not the mouse.
    #[test]
    fn the_wheel_brings_other_items_under_a_mouse_that_waits() {
        for style in [&UiStyle::DEFAULT, &UiStyle::CLASSIC] {
            for (at, _) in LOW {
                let items = (0..20).map(|id| MenuItem::submenu(id, None, "항목", vec![MenuItem::new(100 + id, None, "하위")])).collect();
                let mut desk = Desk::with((480.0, 156.0), at, style, items);
                let under = |desk: &mut Desk| {
                    let main = desk.cards().0;
                    main.item_at(&desk.menu.items, desk.state.input.mouse)
                };
                let second = desk.spot(1);
                desk.move_to(second);
                assert!(desk.now() == (Some(1), None, None) && desk.menu.waiting.is_some_and(|(at, _)| at == 1));
                // Once while it waits for the first submenu, and back again while another one is open.
                let mut last = 1;
                for wheel in [1.0, -0.5] {
                    desk.state.input.wheel = wheel;
                    for _ in 0..90 {
                        desk.wait(0.0);
                        let now = desk.now();
                        assert!(now.1 != Some(last) && now.1.is_none_or(|of| Some(of) == now.0), "{now:?}");
                    }
                    let now = under(&mut desk);
                    assert!(now.is_some() && now != Some(last));
                    assert_eq!(desk.now(), (now, now, None));
                    last = now.unwrap();
                }
                // The keyboard moves them as well, and then the mouse does not matter.
                for _ in 0..15 {
                    desk.press(VK_DOWN);
                }
                (0..60).for_each(|_| desk.wait(0.0));
                assert_eq!(desk.now(), (Some((last + 15) % 20), None, None));
            }
        }
        crate::gfx::shutdown();
    }

    #[test]
    fn names_and_hints_never_lie_on_each_other() {
        let (name, detail) = ("아주 긴 이름을 가진 자막이라서 자리가 모자랍니다 정말로", "Movie.2024.1080p.Korean.srt");
        let items = || {
            let mut all: Vec<MenuItem> = (10..20).map(|id| MenuItem::new(id, None, name).hint(detail).checked(id == 12)).collect();
            all.push(MenuItem::new(20, None, "짧게").hint("Ctrl+G"));
            all.push(MenuItem::new(21, None, "짧게").hint(&detail.repeat(4)));
            all.push(MenuItem::new(22, None, name.repeat(4)).hint("Ctrl+Shift+Alt+PageDown"));
            all.push(MenuItem::new(23, None, name));
            all
        };
        for style in [&UiStyle::DEFAULT, &UiStyle::CLASSIC] {
            for size in [(480.0, 156.0), (380.0, 148.0), (300.0, 200.0)] {
                for (x, is_left) in [(10.0, false), (size.0 - 10.0, true)] {
                    let mut all = items();
                    all.insert(0, MenuItem::submenu(1, None, name, items()).hint(detail));
                    let mut desk = Desk::with(size, (x, 10.0), style, all);
                    desk.press(VK_DOWN);
                    desk.press(VK_RIGHT);
                    let (main, sub) = desk.cards();
                    let sub = sub.unwrap();
                    assert!(main.shape.is_cut && sub.shape.is_cut);
                    for (place, items) in [(main, &desk.menu.items), (sub, &desk.menu.items[0].children)] {
                        for (at, item, row) in place.rows(items) {
                            assert_eq!(row, place.row(items, at));
                            let (label, hint, sign) = place.parts(&desk.c, item, row);
                            let about = format!("{size:?} {is_left} {at}: {label:?} {hint:?} {sign:?}");
                            let wide = [desk.c.text_width(&item.label, BODY), desk.c.text_width(&item.hint, SMALL)];
                            assert!(label.x >= row.x && label.w >= wide[0].min(30.0) && hint.right() <= sign.x + 0.01 && sign.right() <= row.right(), "{about}");
                            if item.hint.is_empty() {
                                assert!(hint.w == 0.0, "{about}");
                                continue;
                            }
                            assert!(hint.w >= wide[1].min(30.0) && label.right() + 11.9 <= hint.x, "{about}");
                            // Nothing is cut off as long as both have room, and the name is not if the hint could make more of it.
                            assert!(label.w >= wide[0] || hint.w <= (label.w + hint.w) / 2.0 + 0.01, "{about}");
                            assert!(hint.w >= wide[1] || label.w <= wide[0].ceil().max(hint.w) + 0.01, "{about}");
                        }
                    }
                }
            }
        }
        crate::gfx::shutdown();
    }
    #[test]
    fn what_leads_on_has_a_sign_and_room_for_it() {
        let c = Canvas::offscreen(900.0, 600.0, 1.0).unwrap();
        let mut state = State::default();
        let ui = Ui::begin(&c, DARK, &mut state);
        let shape = |item: MenuItem| Shape::new(&ui, &[item], 0.0);
        let plain = || MenuItem::new(1, None, "이름이 있는 항목").hint("Ctrl+G");
        let leads = MenuItem { children: vec![plain()], ..plain() };
        assert_eq!(shape(leads).w - shape(plain()).w, Shape::SIGN);
        // Without anything to lead to, there is nothing to open.
        assert!(!MenuItem::submenu(1, None, "빈 것", Vec::new()).enabled && MenuItem::submenu(1, None, "항목", vec![plain()]).enabled);
        assert_eq!(shape(plain()).w, shape(plain().checked(true)).w - 26.0);
        drop(c);
        crate::gfx::shutdown();
    }
}
