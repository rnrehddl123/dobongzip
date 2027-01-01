//! What lies on top of the pages in both viewers, the one for pictures and the one for books: when the tools come out,
//! the line along the lower edge, short messages, and what comes after the last page.

use dz_engine::lang::{tr, Text};

use windows::Win32::UI::Input::KeyboardAndMouse::VK_T;

use crate::config::Controls;
use crate::gfx::{Align, Color, Rect};
use crate::shortcuts::with_key;
use crate::theme::{icon, Theme, SMALL, SMALL_STRONG, STRONG};
use crate::ui::{id, Cursor, Look, MenuItem, Ui};

/// The ground of everything that lies on top of pictures.
pub const BAR: Color = Color::hex(0x1C2220);
/// Height of the controls at the lower edge without small pictures below them.
pub const FOOT: f32 = 94.0;
/// A key that is held down or a wheel that still turns is over after this many seconds.
pub const PAUSE: f64 = 0.3;

/// The controls at the upper and at the lower edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    pub head: bool,
    pub foot: bool,
}

impl Parts {
    /// Which of them are to be seen. `near` are those that the mouse is close to, `before` those that could be seen
    /// until now.
    fn out(when: Controls, near: Parts, is_moving: bool, has_menu: bool, before: Parts) -> Parts {
        let all = |out: bool| Parts { head: out, foot: out };
        match when {
            Controls::Always => all(true),
            Controls::Moving => all(is_moving || near.head || near.foot || has_menu),
            // Whatever a menu belongs to stays while the mouse is in the menu.
            Controls::Near if has_menu => before,
            Controls::Near => near,
        }
    }
}

/// Follows the mouse, to know when the controls are wanted.
#[derive(Default)]
pub struct Watch {
    since: f64,
    awake_until: f64,
    mouse: (f32, f32),
    /// The mouse has moved at all.
    pub moved: bool,
    /// Controls that can be seen at the moment, and until when the mouse counts as close to each.
    pub out: Parts,
    /// Somebody works with the controls at the lower edge, so they stay wherever the mouse is.
    pub keeps_foot: bool,
    near_until: (f64, f64),
}

/// How much there is to see of the controls, from 0 to 1.
pub struct Shown {
    pub head: f32,
    pub foot: f32,
    /// Nobody needs them.
    pub at_rest: bool,
}

impl Watch {
    /// `moved` says whether the mouse has moved before.
    pub fn new(moved: bool) -> Watch {
        Watch { moved, ..Default::default() }
    }

    /// The viewer has just come up. At first the controls stay for a moment longer than the usual `seconds`.
    pub fn start(&mut self, ui: &mut Ui, seconds: f64) {
        self.since = ui.s.time;
        self.awake_until = ui.s.time + seconds + 0.8;
        self.mouse = ui.s.input.mouse;
        for motion in ["head", "foot"] {
            ui.reset_motion(id(motion));
        }
    }

    /// Lets them go away at once.
    pub fn rest(&mut self, ui: &Ui) {
        self.awake_until = ui.s.time;
    }

    /// `foot` is how high the controls at the lower edge are.
    pub fn follow(&mut self, ui: &mut Ui, when: Controls, seconds: f64, foot: f32, has_menu: bool) -> Shown {
        // They wait this long for a mouse that comes back.
        const LINGER: f64 = 0.4;
        let (view, time, mouse) = (ui.stage(), ui.s.time, ui.s.input.mouse);
        let on_bar = ui.s.input.on_bar || ui.s.input.caption.is_some();
        // What is there already keeps the mouse for longer than it takes to bring it out.
        let head = if self.out.head { 64.0 } else { 40.0 };
        // The buttons of the window lie above a column at the side as well.
        let on_top = on_bar || ui.window().contains(mouse) && mouse.1 < head;
        let inside = view.contains(mouse) || on_top;
        if mouse != self.mouse && inside {
            self.awake_until = self.awake_until.max(time + seconds);
            // At first it is the window that has come and not the mouse.
            self.moved |= time - self.since > 0.6;
        }
        self.mouse = mouse;

        let foot = foot * if self.out.foot { 1.0 } else { 0.62 };
        if inside && (self.moved || when != Controls::Near) {
            if on_top {
                self.near_until.0 = time + LINGER;
            } else if mouse.1 >= view.bottom() - foot {
                self.near_until.1 = time + LINGER;
            }
        }
        let near = Parts { head: time < self.near_until.0, foot: time < self.near_until.1 };
        let is_moving = time < self.awake_until;
        for until in [self.near_until.0, self.near_until.1, self.awake_until] {
            if time < until {
                ui.wake_in(until - time);
            }
        }
        self.out = Parts::out(when, near, is_moving, has_menu, self.out);
        self.out.foot |= self.keeps_foot;
        let at_rest = !is_moving && near == Parts::default() && !has_menu;
        if at_rest && ui.s.fullscreen && inside {
            ui.s.cursor = Cursor::Hidden;
        }
        Shown {
            head: ui.glide(id("head"), self.out.head as u8 as f32, 0.22),
            foot: ui.glide(id("foot"), self.out.foot as u8 as f32, 0.22),
            at_rest,
        }
    }
}

/// What to tell someone who has just chosen when the controls come out.
/// Whoever opens something in a window of its own for this reads it once.
pub const PRIVATE: Text = Text("이 창은 무엇을 열었는지 기록하지 않습니다", "This window does not record what you open");

pub fn explain(when: Controls) -> &'static str {
    match when {
        Controls::Near => tr("마우스를 위나 아래 끝으로 가져가면 도구가 나타납니다", "Move the mouse to the top or bottom edge to show the tools"),
        Controls::Moving => tr("마우스를 움직이면 도구가 나타납니다", "Move the mouse to show the tools"),
        Controls::Always => tr("도구가 항상 보입니다", "The tools are always visible"),
    }
}

fn ground(t: &Theme) -> Color {
    if t.dark { BAR } else { t.popup }
}

/// The card that tools lie on. Clicks between them do not reach the page below.
pub fn tool_card(ui: &mut Ui, bar: Rect) {
    let (c, t, style) = (ui.c, ui.t, ui.style);
    style.shadow(c, bar.moved(0.0, 3.0), style.panel, 14.0, if t.dark { 0.45 } else { 0.18 });
    c.fill(bar, style.panel, ground(&t).alpha(0.94));
    c.border(bar, style.panel, if t.dark { Color::WHITE.alpha(0.09) } else { t.popup_line }, style.edge(c));
    ui.touch(id("tools"), bar);
}

/// Space between two groups of tools, with a line in it.
pub fn tool_gap(ui: &Ui, space: Rect) {
    let color = if ui.t.dark { Color::WHITE.alpha(0.12) } else { ui.t.line };
    ui.c.fill(Rect::new(space.cx() - 0.5, space.y + 8.0, 1.0, space.h - 16.0), 0.0, color);
}

// ---- above all other windows ----

/// Ctrl+T, because T alone has a meaning of its own on some of the pages.
pub fn wants_pin(ui: &mut Ui) -> bool {
    ui.key_ctrl_once(VK_T)
}

/// Keeps the window above all others, or lets it be one of them again. Returns what there is to say about that.
pub fn toggle_pin(ui: &mut Ui) -> &'static str {
    let is_pinned = !ui.s.topmost;
    ui.s.set_topmost = Some(is_pinned);
    ui.s.animating = true;
    if is_pinned { tr("항상 위에 고정됨", "Always on top") } else { tr("고정 해제됨", "Unpinned") }
}

/// The same in the menu of a page.
pub fn pin_entry(command: u32, is_pinned: bool) -> MenuItem {
    MenuItem::new(command, Some(icon::PIN), tr("항상 위에 고정", "Always on top")).hint("Ctrl+T").checked(is_pinned)
}

/// The same next to the buttons of the window, which are `taken` wide, with the key for it. Returns whether it was pressed, and how wide
/// all of them are.
pub fn pin_button(ui: &mut Ui, taken: f32, key: &str) -> (bool, f32) {
    pin_button_in(ui, taken, 46.0, key)
}

/// The same inside a top bar of height `high`.
pub fn pin_button_in(ui: &mut Ui, taken: f32, high: f32, key: &str) -> (bool, f32) {
    let side = 34.0_f32.min(high);
    let place = Rect::new(ui.window().right() - taken - 40.0, (high - side) / 2.0, 34.0, side);
    ui.no_drag(place);
    let is_pinned = ui.s.topmost;
    let (glyph, tip) = if is_pinned { (icon::PINNED, tr("고정 해제", "Unpin")) } else { (icon::PIN, tr("항상 위에 고정", "Always on top")) };
    (ui.toggle_button("pin", place, glyph, &with_key(tip, key), true, is_pinned), taken + 40.0)
}

/// How much of a picture is hidden by the words in front of it. Letters would shine through too clearly.
pub const ON_PICTURES: f32 = 0.88;
pub const ON_LETTERS: f32 = 1.0;

/// A few words in the middle of the window.
pub fn pill(ui: &Ui, cy: f32, text: &str, dense: f32, shown: f32) {
    let width = ui.c.text_width(text, STRONG) + 32.0;
    let rect = Rect::new(ui.stage().cx() - width / 2.0, cy - 17.0, width, 34.0);
    ui.c.fill(rect, ui.style.pill, ground(&ui.t).alpha(dense * shown));
    ui.c.border(rect, ui.style.pill, ui.t.popup_line.fade(shown), ui.style.edge(ui.c));
    ui.c.text(rect, text, STRONG, Align::Center, ui.t.text.fade(shown));
}

/// A message that stays for as long as it takes to read it.
#[derive(Default)]
pub struct Toast(Option<(String, f64)>);

impl Toast {
    pub fn say(&mut self, ui: &mut Ui, text: &str) {
        // The same again does not have to pop up anew.
        if self.0.as_ref().is_none_or(|(old, _)| old != text) {
            ui.reset_motion(id("toast"));
        }
        self.0 = Some((text.to_string(), ui.s.time + 1.2 + 0.05 * text.chars().count() as f64));
        ui.s.animating = true;
    }

    /// Takes a message back before its time, if it is still the one that can be seen.
    pub fn end(&mut self, ui: &mut Ui, text: &str) {
        if let Some((_, until)) = self.0.as_mut().filter(|(said, until)| said == text && *until > ui.s.time) {
            *until = ui.s.time;
            ui.s.animating = true;
        }
    }

    /// The message itself, for a page that has a place of its own for it.
    pub fn read(&mut self, ui: &mut Ui) -> Option<String> {
        self.0.take_if(|(_, until)| *until <= ui.s.time);
        let (text, until) = self.0.as_ref()?;
        ui.wake_in(until - ui.s.time);
        Some(text.clone())
    }

    /// What there is to read at that time.
    #[cfg(test)]
    pub fn says(&self, time: f64) -> Option<&str> {
        self.0.as_ref().filter(|(_, until)| *until > time).map(|(text, _)| text.as_str())
    }

    pub fn frame(&mut self, ui: &mut Ui, dense: f32) {
        let view = ui.stage();
        self.frame_at(ui, view.cy() + view.h * 0.22, dense);
    }

    /// The same at another height, where that place is taken.
    pub fn frame_at(&mut self, ui: &mut Ui, cy: f32, dense: f32) {
        let Some((text, until)) = &self.0 else { return };
        let left = *until - ui.s.time;
        let shown = ui.glide_from(id("toast"), 0.0, (left > 0.0) as u8 as f32, 0.16);
        if left > 0.0 {
            ui.wake_in(left);
        }
        if left <= 0.0 && shown < 0.02 || text.is_empty() {
            self.0 = None;
        } else {
            pill(ui, cy, text, dense, shown);
        }
    }
}

/// A line along the lower edge, to get anywhere at once. Everything goes from 0 to 1: where it is, and where the mouse
/// has taken it, which comes back. `label` says what is there, right above the height of `above`.
pub fn seek_bar(ui: &mut Ui, area: Rect, above: f32, at: f32, reversed: bool, label: impl Fn(f32) -> String) -> Option<f32> {
    seek_bar_until(ui, area, above, at, None, reversed, label)
}

/// The same for something of which not everything may be there yet. `ready` is how far it is.
pub fn seek_bar_until(ui: &mut Ui, area: Rect, above: f32, at: f32, ready: Option<f32>, reversed: bool, label: impl Fn(f32) -> String) -> Option<f32> {
    let (c, t) = (ui.c, ui.t);
    let turn = |part: f32| if reversed { 1.0 - part } else { part };
    let touch = ui.touch(id("seek"), area);
    let under_mouse = turn(((ui.s.input.mouse.0 - area.x) / area.w.max(1.0)).clamp(0.0, 1.0));
    let active = touch.hovered || touch.held;
    if active {
        ui.s.cursor = Cursor::Hand;
    }
    let wide = ui.glide(id("seek"), active as u8 as f32, 0.16);
    let (height, knob) = if ui.style.static_mode { (4.0, 5.0) } else { (3.0 + 2.0 * wide, 3.5 + 2.5 * wide) };
    let track = Rect::new(area.x, area.cy() - height / 2.0, area.w, height);
    let ink = if t.dark { Color::WHITE } else { t.text };
    c.fill(track, height / 2.0, ink.alpha(0.18 + 0.08 * wide));
    let until = |part: f32| {
        let x = area.x + area.w * turn(part);
        if reversed { Rect { x, w: track.right() - x, ..track } } else { Rect { w: x - track.x, ..track } }
    };
    if let Some(ready) = ready {
        c.fill(until(ready), height / 2.0, ink.alpha(0.24));
    }
    let x = area.x + area.w * turn(at);
    c.fill(until(at), height / 2.0, t.accent.fade(0.9));
    c.circle((x, area.cy()), knob, t.accent);
    if active {
        let label = label(under_mouse);
        let width = c.text_width(&label, SMALL_STRONG.tabular()).max(18.0) + 16.0;
        let x = (area.x + area.w * turn(under_mouse) - width / 2.0).clamp(area.x, (area.right() - width).max(area.x));
        let bubble = Rect::new(x, above - 30.0, width, 24.0);
        ui.style.shadow(c, bubble.moved(0.0, 2.0), ui.style.tool, 8.0, if t.dark { 0.4 } else { 0.18 });
        c.fill(bubble, ui.style.tool, t.popup);
        c.text(bubble, &label, SMALL_STRONG.tabular(), Align::Center, t.text);
    }
    touch.held.then_some(under_mouse)
}

/// The last page was turned: says what comes next.
pub struct Ending {
    pub forward: bool,
    /// When the user wanted to go further the last time.
    pushed: f64,
    until: f64,
}

/// What an [`Ending`] is about.
pub struct Offer<'a> {
    pub glyph: char,
    pub label: &'a str,
    pub title: &'a str,
    pub detail: &'a str,
}

impl Ending {
    const SECONDS: f64 = 6.0;

    pub fn new(ui: &mut Ui, forward: bool) -> Ending {
        ui.reset_motion(id("ending"));
        Ending { forward, pushed: ui.s.time, until: ui.s.time + Ending::SECONDS }
    }

    /// The user wants to go further once more. True if that is on purpose: a key that is held down or a wheel that
    /// still turns must not skip into another book.
    pub fn push(&mut self, now: f64) -> bool {
        let on_purpose = now - self.pushed > PAUSE;
        self.pushed = now;
        self.until = now + Ending::SECONDS;
        on_purpose
    }

    /// Draws a card above `bottom`, which hides what is behind it as much as `dense` says. In the end it says whether
    /// the offer was taken.
    pub fn frame(&mut self, ui: &mut Ui, bottom: f32, dense: f32, offer: &Offer) -> Option<bool> {
        let (c, t, style, view) = (ui.c, ui.t, ui.style, ui.stage());
        let card = Rect::new(0.0, bottom - 100.0, (view.w - 32.0).min(520.0), 88.0);
        let card = Rect { x: c.snap(view.cx() - card.w / 2.0), ..card };
        let mut left = self.until - ui.s.time;
        if ui.is_over(card) {
            // Nothing vanishes from under the mouse.
            left = left.max(1.5);
            self.until = ui.s.time + left;
        }
        let shown = ui.glide_from(id("ending"), 0.0, (left > 0.0) as u8 as f32, 0.2);
        if left > 0.0 {
            ui.wake_in(left);
        } else if shown < 0.02 {
            return Some(false);
        }
        // Clicks on the card do not turn pages.
        ui.touch(id("ending-card"), card);
        let mut open = false;
        let card = card.moved(0.0, 12.0 * (1.0 - shown));
        c.layer(card.inset(-40.0), 0.0, shown, || {
            style.shadow(c, card.moved(0.0, 5.0), style.offer, 20.0, if t.dark { 0.5 } else { 0.22 });
            c.fill(card, style.offer, ground(&t).alpha(dense));
            c.border(card, style.offer, t.popup_line, style.edge(c));
            let mut row = card.inset_xy(16.0, 0.0);
            let badge = row.cut_left(52.0, 14.0).center(52.0, 52.0);
            c.fill(badge, style.panel, t.tint);
            c.icon(badge, offer.glyph, 24.0, t.accent);
            let width = ui.button_width(offer.label, false);
            open = ui.button("open-volume", row.cut_right(width, 14.0).center(width, 38.0), None, offer.label, Look::Primary);
            let mut lines = row.center(row.w, 44.0);
            c.text(lines.cut_top(24.0, 0.0), offer.title, STRONG, Align::Left, t.text);
            c.text(lines, offer.detail, SMALL, Align::Left, t.dim);
        });
        open.then_some(true)
    }
}

/// Cuts the middle out of long names, because volumes differ at the end.
pub fn shorten(text: &str, longest: usize) -> String {
    let letters: Vec<char> = text.chars().collect();
    if letters.len() <= longest {
        return text.to_string();
    }
    let (start, end) = (longest / 2, longest - longest / 2 - 1);
    letters[..start].iter().chain(&['…']).chain(&letters[letters.len() - end..]).collect()
}

/// Clicks close to the upper edge are meant for the title, even while it cannot be seen.
pub fn below_title(view: Rect) -> Rect {
    let top = view.y.max(56.0);
    Rect { y: top, h: (view.bottom() - top).max(0.0), ..view }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In the full screen, where Windows does not say that the mouse is on the title.
    #[test]
    fn the_buttons_of_the_window_come_out_above_a_column() {
        let c = crate::gfx::Canvas::offscreen(1200.0, 800.0, 1.0).unwrap();
        let out = |when: Controls, aside: f32, mouse: (f32, f32)| {
            let mut state = crate::ui::State::default();
            state.fullscreen = true;
            let mut watch = Watch::new(true);
            for _ in 0..3 {
                state.time += 0.1;
                state.input.mouse = mouse;
                let mut ui = Ui::begin(&c, crate::theme::DARK, &mut state);
                ui.s.aside = aside;
                watch.follow(&mut ui, when, 1.0, FOOT, false);
                ui.end();
            }
            (watch.out.head, watch.out.foot)
        };
        for (aside, mouse, near, moving) in [
            (0.0, (1180.0, 10.0), (true, false), (true, true)),
            (400.0, (1180.0, 10.0), (true, false), (true, true)),
            (400.0, (300.0, 10.0), (true, false), (true, true)),
            // Nothing else in the column brings anything out.
            (400.0, (1000.0, 400.0), (false, false), (false, false)),
            (400.0, (1000.0, 790.0), (false, false), (false, false)),
        ] {
            assert_eq!([Controls::Near, Controls::Moving].map(|when| out(when, aside, mouse)), [near, moving], "{aside} {mouse:?}");
        }
    }

    #[test]
    fn controls_come_out_when_they_are_wanted() {
        let (none, all) = (Parts::default(), Parts { head: true, foot: true });
        let (head, foot) = (Parts { head: true, foot: false }, Parts { head: false, foot: true });
        // While the mouse moves or rests on them.
        assert_eq!(Parts::out(Controls::Moving, none, true, false, none), all);
        assert_eq!(Parts::out(Controls::Moving, foot, false, false, none), all);
        assert_eq!(Parts::out(Controls::Moving, none, false, false, all), none);
        assert_eq!(Parts::out(Controls::Moving, none, false, true, none), all);
        // Each edge by itself, and nothing for a mouse that only moves over the picture.
        assert_eq!(Parts::out(Controls::Near, none, true, false, all), none);
        assert_eq!(Parts::out(Controls::Near, head, true, false, none), head);
        assert_eq!(Parts::out(Controls::Near, foot, false, false, head), foot);
        assert_eq!(Parts::out(Controls::Near, none, false, true, foot), foot);
        assert_eq!(Parts::out(Controls::Always, none, false, false, none), all);
    }

    #[test]
    fn long_names_keep_their_end() {
        assert_eq!(shorten("짧은 이름", 26), "짧은 이름");
        let short = shorten("아주 길고 긴 제목을 가진 어느 만화책 이야기 제 12권", 20);
        assert_eq!(short.chars().count(), 20);
        assert!(short.starts_with("아주 길고") && short.ends_with("제 12권"));
    }
}
