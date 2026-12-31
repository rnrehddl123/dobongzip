//! Single-line text field with selection, undo, clipboard and Korean input.

use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::gfx::{Align, Rect};
use crate::shell::{self, Memory};
use crate::theme::BODY;
use crate::ui::{Cursor, Id, Ui};

#[derive(Default)]
pub struct Edit {
    /// UTF-16, because that is what DirectWrite and the input method count in.
    units: Vec<u16>,
    caret: usize,
    anchor: usize,
    scroll: f32,
    undo: Vec<(Vec<u16>, usize)>,
    redo: Vec<(Vec<u16>, usize)>,
    /// Consecutive typing is undone in one step.
    typing: bool,
    active_since: f64,
    had_focus: bool,
    /// Shows a password as readable text.
    pub reveal: bool,
    /// Waits for typing without a caret, as long as nobody has clicked it.
    pub quiet: bool,
}

impl Edit {
    pub fn new(text: &str) -> Edit {
        let mut edit = Edit::default();
        edit.set(text);
        edit
    }

    /// For a field that has the keyboard all the time.
    pub fn quiet() -> Edit {
        Edit { quiet: true, ..Default::default() }
    }

    pub fn text(&self) -> String {
        String::from_utf16_lossy(&self.units)
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    pub fn set(&mut self, text: &str) {
        self.units = text.encode_utf16().collect();
        self.caret = self.units.len();
        self.anchor = self.caret;
        self.undo.clear();
        self.redo.clear();
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.units.len();
    }

    /// Selects only the beginning, and it stays like that when the field gets the keyboard.
    pub fn select_first(&mut self, units: usize) {
        self.anchor = 0;
        self.caret = units.min(self.units.len());
        self.had_focus = true;
    }

    fn selection(&self) -> std::ops::Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    fn remember(&mut self, typing: bool) {
        if !(typing && self.typing) {
            self.undo.push((self.units.clone(), self.caret));
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        self.typing = typing;
    }

    fn replace_selection(&mut self, with: &[u16]) {
        let range = self.selection();
        self.caret = range.start + with.len();
        self.units.splice(range, with.iter().copied());
        self.anchor = self.caret;
    }

    fn insert(&mut self, text: &str, typing: bool) {
        // One line only; pasted line breaks and control characters are dropped.
        let clean: Vec<u16> = text.chars().filter(|c| !c.is_control()).collect::<String>().encode_utf16().collect();
        if !clean.is_empty() {
            self.remember(typing && self.selection().is_empty());
            self.replace_selection(&clean);
        }
    }

    fn step(&self, from: usize, forward: bool, word: bool) -> usize {
        let is_low = |i: usize| self.units.get(i).is_some_and(|u| (0xDC00..0xE000).contains(u));
        let is_word = |i: usize| self.units.get(i).is_some_and(|u| char::from_u32(*u as u32).is_none_or(|c| c.is_alphanumeric()));
        let single = |mut at: usize| {
            if forward {
                at = (at + 1).min(self.units.len());
                if is_low(at) { at + 1 } else { at }
            } else {
                at = at.saturating_sub(1);
                if at > 0 && is_low(at) { at - 1 } else { at }
            }
        };
        let mut at = single(from);
        if word {
            if forward {
                while at < self.units.len() && !(is_word(at) && !is_word(at - 1)) {
                    at = single(at);
                }
            } else {
                while at > 0 && !(is_word(at) && !is_word(at - 1)) {
                    at = single(at);
                }
            }
        }
        at
    }

    fn travel(&mut self, to: usize, extend: bool) {
        self.caret = to;
        if !extend {
            self.anchor = to;
        }
        self.typing = false;
    }

    fn erase(&mut self, forward: bool, word: bool) -> bool {
        if self.selection().is_empty() {
            let other = self.step(self.caret, forward, word);
            if other == self.caret {
                return false;
            }
            self.remember(false);
            self.anchor = other;
        } else {
            self.remember(false);
        }
        self.replace_selection(&[]);
        true
    }

    fn swap_history(&mut self, back: bool) -> bool {
        let (from, to) = if back { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        let Some((units, caret)) = from.pop() else { return false };
        to.push((std::mem::replace(&mut self.units, units), self.caret));
        self.caret = caret.min(self.units.len());
        self.anchor = self.caret;
        self.typing = false;
        true
    }

    /// Handles one key. Returns (changed, understood).
    fn key(&mut self, code: u16, ctrl: bool, shift: bool, secret: bool) -> (bool, bool) {
        match VIRTUAL_KEY(code) {
            VK_LEFT if !shift && !ctrl && !self.selection().is_empty() => self.travel(self.selection().start, false),
            VK_RIGHT if !shift && !ctrl && !self.selection().is_empty() => self.travel(self.selection().end, false),
            VK_LEFT => self.travel(self.step(self.caret, false, ctrl), shift),
            VK_RIGHT => self.travel(self.step(self.caret, true, ctrl), shift),
            VK_HOME => self.travel(0, shift),
            VK_END => self.travel(self.units.len(), shift),
            VK_BACK => return (self.erase(false, ctrl), true),
            VK_DELETE if !shift => return (self.erase(true, ctrl), true),
            VK_A if ctrl => self.select_all(),
            VK_Z if ctrl && !shift => return (self.swap_history(true), true),
            VK_Y if ctrl => return (self.swap_history(false), true),
            VK_Z if ctrl => return (self.swap_history(false), true),
            VK_V if ctrl => return (self.paste(), true),
            VK_INSERT if shift => return (self.paste(), true),
            VK_C | VK_X if ctrl => {
                let range = self.selection();
                // Like every password field: the hidden text cannot be copied out.
                if !range.is_empty() && !secret {
                    set_clipboard(&self.units[range]);
                    if code == VK_X.0 {
                        return (self.erase(true, false), true);
                    }
                }
            }
            _ => return (false, false),
        }
        (false, true)
    }

    fn paste(&mut self) -> bool {
        let Some(text) = clipboard_text() else { return false };
        let before = self.units.len();
        self.insert(&text, false);
        before != self.units.len() || !text.is_empty()
    }

    /// Reacts to input and draws the field's text into `area`.
    pub fn frame(&mut self, ui: &mut Ui, id: Id, field: Rect, area: Rect, hint: &str, secret: bool) -> (bool, bool) {
        ui.register_focus(id, field);
        let hidden = secret && !self.reveal;
        let t = ui.t;
        let touch = ui.touch(id, field);
        if touch.hovered {
            ui.s.cursor = Cursor::Text;
        }
        if touch.pressed {
            ui.s.focus = Some(id);
            self.had_focus = true;
            self.quiet = false;
        }
        let shown = |units: &[u16]| if hidden { "●".repeat(units.len()) } else { String::from_utf16_lossy(units) };

        if touch.pressed || touch.held {
            let text = shown(&self.units);
            let mut at = ui.c.caret_at(&text, BODY, ui.s.input.mouse.0 - area.x + self.scroll).min(self.units.len());
            if self.units.get(at).is_some_and(|u| (0xDC00..0xE000).contains(u)) {
                at += 1;
            }
            if touch.double {
                self.select_all();
            } else if touch.pressed || self.caret != at {
                let extend = !touch.pressed || ui.s.input.shift;
                // Holding the button after a double click keeps everything selected.
                if touch.pressed || !(self.anchor == 0 && self.caret == self.units.len() && !self.units.is_empty()) {
                    self.travel(at, extend);
                }
            }
            self.active_since = ui.s.time;
        }

        let focused = ui.is_focused(id) && !ui.is_blocked();
        if focused && !self.had_focus {
            self.select_all();
            self.active_since = ui.s.time;
        }
        self.had_focus = focused;

        let (mut changed, mut submitted) = (false, false);
        if focused {
            let mut kept = Vec::new();
            for key in std::mem::take(&mut ui.s.input.keys) {
                if key.code == VK_RETURN.0 && !key.alt {
                    submitted = true;
                    continue;
                }
                let (altered, understood) = if key.alt { (false, false) } else { self.key(key.code, key.ctrl, key.shift, hidden) };
                changed |= altered;
                if understood {
                    self.active_since = ui.s.time;
                } else {
                    kept.push(key);
                }
            }
            ui.s.input.keys = kept;
            let typed = std::mem::take(&mut ui.s.input.text);
            if !typed.is_empty() {
                self.insert(&typed, true);
                self.active_since = ui.s.time;
                changed = true;
            }
            if !ui.s.input.composing.is_empty() && !self.selection().is_empty() {
                self.erase(true, false);
                changed = true;
            }
            ui.s.wants_ime = !hidden;
        }

        let composing = if focused { ui.s.input.composing.clone() } else { String::new() };
        let mut text = shown(&self.units[..self.caret]);
        let compose_start = text.encode_utf16().count();
        text.push_str(&composing);
        let caret = text.encode_utf16().count();
        text.push_str(&shown(&self.units[self.caret..]));

        let caret_x = ui.c.caret_x(&text, BODY, caret);
        let room = area.w - 2.0;
        let full = ui.c.text_width(&text, BODY);
        self.scroll = self.scroll.min(caret_x).max(caret_x - room).min((full - room).max(0.0)).max(0.0);

        ui.push_clip(Rect::new(area.x - 1.0, field.y, area.w + 2.0, field.h));
        let x = area.x - self.scroll;
        let line = Rect::new(x, field.cy() - 10.0, 0.0, 20.0);
        if text.is_empty() {
            ui.c.text(area, hint, BODY, Align::Left, t.faint);
        }
        let selection = self.selection();
        if focused && !selection.is_empty() && composing.is_empty() {
            let (a, b) = (ui.c.caret_x(&text, BODY, selection.start), ui.c.caret_x(&text, BODY, selection.end));
            ui.c.fill(Rect::new(x + a, line.y, b - a, line.h), 3.0, t.accent.fade(0.28));
        }
        ui.c.text(Rect::new(x, area.y, full + 4.0, area.h), &text, BODY, Align::Left, t.text);
        if !composing.is_empty() {
            let a = ui.c.caret_x(&text, BODY, compose_start);
            ui.c.fill(Rect::new(x + a, line.bottom() - 1.0, caret_x - a, 1.5), 0.0, t.accent);
        }
        if focused {
            let bar = Rect::new(x + caret_x, line.y, 1.5, line.h);
            ui.s.caret = Some(bar);
            const BLINK: f64 = 0.53;
            let phase = (ui.s.time - self.active_since) / BLINK;
            if !(self.quiet && text.is_empty()) {
                if phase as i64 % 2 == 0 && ui.s.active_window {
                    ui.c.fill(bar, 0.0, t.accent);
                }
                ui.wake_in(BLINK * (1.0 - phase.fract()) + 0.01);
            }
        }
        ui.pop_clip();
        (changed, submitted)
    }
}

const CF_UNICODETEXT: u32 = 13;

fn clipboard_text() -> Option<String> {
    unsafe {
        OpenClipboard(None).ok()?;
        let text = GetClipboardData(CF_UNICODETEXT).ok().and_then(|handle| {
            let memory = HGLOBAL(handle.0);
            let data = GlobalLock(memory) as *const u16;
            if data.is_null() {
                return None;
            }
            let limit = GlobalSize(memory) / 2;
            let len = (0..limit).take_while(|i| *data.add(*i) != 0).count();
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(data, len));
            let _ = GlobalUnlock(memory);
            Some(text)
        });
        let _ = CloseClipboard();
        text
    }
}

/// False if there is not enough memory, or another program does not let go of the clipboard.
pub fn set_clipboard(units: &[u16]) -> bool {
    let text: Vec<u8> = units.iter().chain(&[0]).flat_map(|u| u.to_le_bytes()).collect();
    let memory = Memory::new(text.len(), |all| all.copy_from_slice(&text));
    memory.and_then(|m| shell::set_clipboard(None, vec![(CF_UNICODETEXT, m)])).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(edit: &mut Edit, key: VIRTUAL_KEY, ctrl: bool, shift: bool) {
        edit.key(key.0, ctrl, shift, false);
    }

    #[test]
    fn typing_moving_and_erasing() {
        let mut e = Edit::new("한글 abc");
        assert_eq!(e.caret, 6);
        press(&mut e, VK_LEFT, true, false);
        assert_eq!(e.caret, 3);
        press(&mut e, VK_BACK, false, false);
        assert_eq!(e.text(), "한글abc");
        press(&mut e, VK_HOME, false, false);
        press(&mut e, VK_RIGHT, false, true);
        e.insert("국", true);
        assert_eq!(e.text(), "국글abc");
        press(&mut e, VK_A, true, false);
        press(&mut e, VK_DELETE, false, false);
        assert!(e.is_empty());
        press(&mut e, VK_Z, true, false);
        assert_eq!(e.text(), "국글abc");
    }

    #[test]
    fn emoji_are_one_character() {
        let mut e = Edit::new("a😀b");
        press(&mut e, VK_LEFT, false, false);
        press(&mut e, VK_LEFT, false, false);
        assert_eq!(e.caret, 1);
        press(&mut e, VK_DELETE, false, false);
        assert_eq!(e.text(), "ab");
    }

    #[test]
    fn typing_is_undone_in_one_step() {
        let mut e = Edit::new("");
        for c in ["a", "b", "c"] {
            e.insert(c, true);
        }
        e.insert("줄\n바꿈\t없음", false);
        assert_eq!(e.text(), "abc줄바꿈없음");
        press(&mut e, VK_Z, true, false);
        assert_eq!(e.text(), "abc");
        press(&mut e, VK_Z, true, false);
        assert_eq!(e.text(), "");
        press(&mut e, VK_Y, true, false);
        assert_eq!(e.text(), "abc");
    }
}
