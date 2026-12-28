//! Questions that appear on top of a window.

use dz_engine::extract::Conflict;
use dz_engine::lang::tr;
use dz_engine::trf;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_C, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP};

use crate::config::Design;
use crate::edit::{set_clipboard, Edit};
use crate::gfx::{Align, Font, Rect};
use crate::paper;
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Id, Look, Ui};

pub const HEADING: Font = Font::new(17.0, 700);

fn fresh_key() -> Id {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    id(("prompt", COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
}

pub struct PasswordBox {
    edit: Edit,
    remember: bool,
    key: Id,
    started: bool,
    /// When the last password turned out to be wrong; shakes the card.
    wrong_since: Option<f64>,
    waiting: bool,
}

pub enum Typed {
    Password { text: String, remember: bool },
    Cancelled,
}

impl PasswordBox {
    /// `remember` is how its box is at first.
    pub fn new(remember: bool) -> PasswordBox {
        PasswordBox { edit: Edit::default(), remember, key: fresh_key(), started: false, wrong_since: None, waiting: false }
    }

    /// The password was checked and did not fit.
    pub fn wrong(&mut self, time: f64) {
        self.wrong_since = Some(time);
        self.waiting = false;
        self.edit.select_all();
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    pub fn frame(&mut self, ui: &mut Ui, name: &str) -> Option<Typed> {
        let field_id = id((self.key, "field"));
        if !std::mem::replace(&mut self.started, true) {
            ui.s.focus = Some(field_id);
        }
        let shake = self.wrong_since.filter(|_| !ui.style.static_mode).map_or(0.0, |since| {
            let t = (ui.s.time - since) as f32;
            if t < 0.45 {
                ui.s.animating = true;
            }
            (t * 46.0).sin() * 9.0 * (-t * 8.0).exp()
        });
        let mut result = None;
        let (c, t) = (ui.c, ui.t);
        ui.shaken_dialog((self.key, "card"), 400.0, 228.0, shake, |ui, card| {
            let mut body = card.inset_xy(24.0, 20.0);
            let mut head = body.cut_top(24.0, 4.0);
            c.icon(head.cut_left(18.0, 9.0), icon::LOCK, 16.0, t.accent);
            c.text(head, tr("암호가 필요합니다", "Password required"), HEADING, Align::Left, t.text);
            c.text(body.cut_top(18.0, 12.0), name, SMALL, Align::Left, t.dim);

            let row = body.cut_top(38.0, 6.0);
            let hint = if paper::is_pdf(name.as_ref()) { tr("문서를 잠글 때 정한 암호", "Password chosen when the document was locked") } else { tr("압축할 때 정한 암호", "Password chosen when it was compressed") };
            let (_, enter) = ui.field((self.key, "field"), Rect { w: row.w, ..row }, &mut self.edit, None, hint, true);
            let eye = Rect::new(row.right() - 35.0, row.y + 4.0, 30.0, 30.0);
            let glyph = if self.edit.reveal { icon::EYE_OFF } else { icon::EYE };
            let tip = if self.edit.reveal { tr("암호 가리기", "Hide password") } else { tr("암호 보기", "Show password") };
            if ui.icon_button((self.key, "eye"), eye, glyph, tip, true) {
                self.edit.reveal = !self.edit.reveal;
                ui.s.focus = Some(field_id);
            }
            let message = body.cut_top(18.0, 6.0);
            if self.waiting {
                c.text(message, tr("확인하는 중…", "Checking…"), SMALL, Align::Left, t.dim);
            } else if self.wrong_since.is_some() {
                c.text(message, tr("암호가 맞지 않습니다. 다시 입력해 주세요.", "Wrong password. Please try again."), SMALL, Align::Left, t.danger);
            }

            let mut row = Rect::new(body.x, card.bottom() - 56.0, body.w, 36.0);
            let ok = row.cut_right(92.0, 8.0);
            let cancel = row.cut_right(76.0, 12.0);
            ui.checkbox((self.key, "remember"), row, tr("이 암호 기억하기", "Remember password"), &mut self.remember);
            let submit = ui.button((self.key, "ok"), ok, None, tr("확인", "OK"), Look::Primary) || enter;
            if submit && !self.edit.is_empty() && !self.waiting {
                self.waiting = true;
                result = Some(Typed::Password { text: self.edit.text(), remember: self.remember });
            }
            if ui.button((self.key, "cancel"), cancel, None, tr("취소", "Cancel"), Look::Normal) || ui.key(VK_ESCAPE) {
                result = Some(Typed::Cancelled);
            }
        });
        result
    }
}

/// Asks what to do with files that exist already. `Some(None)` cancels.
pub fn conflict(ui: &mut Ui, count: usize, example: &str, expert: bool) -> Option<Option<Conflict>> {
    let mut result = None;
    let (c, t) = (ui.c, ui.t);
    ui.dialog("conflict", 400.0, if expert { 302.0 } else { 266.0 }, |ui, card| {
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 2.0), tr("같은 이름의 파일이 있습니다", "Files with the same name exist"), HEADING, Align::Left, t.text);
        let detail = if count > 1 { trf!("{example} 외 {}개", "{example} and {} more", count - 1) } else { example.to_string() };
        c.text(body.cut_top(20.0, 12.0), &detail, SMALL, Align::Left, t.dim);
        let choices = [
            (Conflict::KeepBoth, tr("둘 다 남기기", "Keep both"), tr("새 파일 이름 뒤에 (2)를 붙입니다", "Adds (2) to the names of the new files")),
            (Conflict::Overwrite, tr("덮어쓰기", "Overwrite"), tr("기존 파일을 새 파일로 바꿉니다", "Replaces the existing files")),
            (Conflict::OverwriteOlder, tr("오래된 것만 덮어쓰기", "Overwrite older only"), tr("더 새로운 파일은 그대로 둡니다", "Leaves files that are newer")),
            (Conflict::Skip, tr("건너뛰기", "Skip"), tr("기존 파일은 그대로 두고 나머지만 풉니다", "Keeps existing files, extracts the rest")),
        ];
        for (choice, label, detail) in choices.into_iter().filter(|c| expert || c.0 != Conflict::OverwriteOlder) {
            let row = body.cut_top(44.0, 6.0);
            if choice_row(ui, id(("conflict", choice as u8)), row, label, detail) {
                result = Some(Some(choice));
            }
        }
        if ui.key(VK_ESCAPE) {
            result = Some(None);
        }
        let close = Rect::new(card.right() - 44.0, card.y + 14.0, 30.0, 30.0);
        if ui.icon_button("conflict-close", close, icon::CANCEL, tr("취소", "Cancel"), true) {
            result = Some(None);
        }
    });
    result
}

/// Clickable row with a title and an explanation.
pub fn choice_row(ui: &mut Ui, id: Id, row: Rect, label: &str, detail: &str) -> bool {
    let (t, style) = (ui.t, ui.style);
    let touch = ui.touch(id, row);
    let (_, by_key) = ui.focusable(id, row, style.control);
    let hover = ui.glide(id, touch.hovered as u8 as f32, 0.16);
    if touch.hovered {
        ui.s.cursor = crate::ui::Cursor::Hand;
    }
    ui.c.fill(row, style.control, t.raised);
    ui.c.fill(row, style.control, t.hover.fade(hover));
    ui.c.border(row, style.control, t.raised_line.mix(t.accent, hover * 0.7), style.edge(ui.c));
    let mut inner = row.inset_xy(14.0, 0.0);
    let arrow = inner.cut_right(12.0, 8.0);
    ui.c.icon(arrow, icon::CHEVRON, 11.0, t.faint.mix(t.accent, hover));
    let width = ui.c.text_width(label, STRONG);
    ui.c.text(inner.cut_left(width, 12.0), label, STRONG, Align::Left, t.text);
    ui.c.text(inner, detail, SMALL, Align::Left, t.dim);
    touch.clicked || by_key
}

/// Asks for a design, and `chosen` is what can be seen behind the question. Returns what is chosen now, and whether it stays.
pub fn designs(ui: &mut Ui, mut chosen: Design) -> (Design, bool) {
    let mut done = false;
    let (c, t) = (ui.c, ui.t);
    ui.dialog("design", 400.0, 270.0, |ui, card| {
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 2.0), tr("디자인을 고르세요", "Choose a design"), HEADING, Align::Left, t.text);
        c.text(body.cut_top(18.0, 14.0), tr("나중에 설정에서 바꿀 수 있습니다", "You can change it later in the settings"), SMALL, Align::Left, t.dim);
        let designs = [
            (Design::Default, tr("기본", "Default"), tr("둥글고 부드럽게 움직입니다", "Rounded, with smooth motion")),
            (Design::Classic, tr("고전", "Classic"), tr("납작하고 촘촘하며, 움직이는 효과가 없습니다", "Flat and compact, without motion")),
        ];
        for (design, label, detail) in designs {
            if design_row(ui, id(("design", design as u8)), body.cut_top(56.0, 8.0), label, detail, chosen == design) {
                chosen = design;
            }
        }
        let ok = Rect::new(body.right() - 92.0, card.bottom() - 54.0, 92.0, 36.0);
        // The keys come last, because Enter belongs to whatever has the keyboard.
        done = ui.button("design-ok", ok, None, tr("확인", "OK"), Look::Primary) || ui.key(VK_ESCAPE) || ui.key(VK_RETURN);
        if ui.key(VK_UP) {
            chosen = Design::Default;
        }
        if ui.key(VK_DOWN) {
            chosen = Design::Classic;
        }
    });
    (chosen, done)
}

/// One of several things of which one is chosen, with an explanation below its name.
fn design_row(ui: &mut Ui, id: Id, row: Rect, label: &str, detail: &str, on: bool) -> bool {
    let (c, t, style) = (ui.c, ui.t, ui.style);
    let touch = ui.touch(id, row);
    let (_, by_key) = ui.focusable(id, row, style.control);
    let hover = ui.glide(id, touch.hovered as u8 as f32, 0.14);
    let lit = ui.glide(id ^ 1, on as u8 as f32, 0.16);
    if touch.hovered {
        ui.s.cursor = crate::ui::Cursor::Hand;
    }
    c.fill(row, style.control, t.raised.fade(1.0 - lit));
    c.fill(row, style.control, t.tint.fade(lit));
    c.fill(row, style.control, t.hover.fade(hover));
    c.border(row, style.control, t.raised_line.mix(t.accent, lit), style.edge(c) + 0.5 * lit);
    let mut inner = row.inset_xy(14.0, 0.0);
    c.icon(inner.cut_right(16.0, 10.0), icon::CHECK, 14.0, t.accent.fade(lit));
    ui.labels(inner, label, detail);
    touch.clicked || by_key
}

/// Message that only has to be read. True when it is done with.
pub fn notice(ui: &mut Ui, key: &str, title: &str, text: &str) -> bool {
    const LINES: u32 = 14;
    let mut done = false;
    let (c, t) = (ui.c, ui.t);
    let height = c.paragraph_height(372.0, text, BODY, 21.0, LINES);
    ui.dialog((key, title, text), 420.0, height + 124.0, |ui, card| {
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 8.0), title, HEADING, Align::Left, t.text);
        c.paragraph(Rect { h: height, ..body }, text, BODY, Align::Left, t.dim, 21.0, LINES);
        let ok = Rect::new(body.right() - 92.0, card.bottom() - 54.0, 92.0, 36.0);
        done = ui.button((key, "ok"), ok, None, tr("확인", "OK"), Look::Primary) || ui.key(VK_ESCAPE) || ui.key(VK_RETURN);
        // As with the messages of Windows. Not every path fits into this one.
        if ui.key_with(VK_C, true, false) {
            let lines = [title, ""].into_iter().chain(text.lines()).collect::<Vec<_>>();
            set_clipboard(&lines.join("\r\n").encode_utf16().collect::<Vec<_>>());
        }
    });
    done
}

/// Message with a confirming button. `Some(true)` means yes.
pub fn confirm(ui: &mut Ui, key: &str, title: &str, text: &str, yes: &str, dangerous: bool) -> Option<bool> {
    let mut result = None;
    let (c, t) = (ui.c, ui.t);
    let height = c.paragraph_height(352.0, text, BODY, 21.0, 8);
    ui.dialog((key, "confirm"), 400.0, height + 128.0, |ui, card| {
        let mut body = card.inset_xy(24.0, 20.0);
        c.text(body.cut_top(24.0, 8.0), title, HEADING, Align::Left, t.text);
        c.paragraph(body, text, BODY, Align::Left, t.dim, 21.0, 8);
        let mut row = Rect::new(body.x, card.bottom() - 56.0, body.w, 36.0);
        let width = ui.button_width(yes, false).max(92.0);
        let ok = row.cut_right(width, 8.0);
        let look = if dangerous { Look::Danger } else { Look::Primary };
        let accepted = ui.button((key, "yes"), ok, None, yes, look);
        let declined = ui.button((key, "no"), row.cut_right(76.0, 0.0), None, tr("취소", "Cancel"), Look::Normal);
        // Only now, because Enter belongs to the button that has the keyboard.
        if declined || ui.key(VK_ESCAPE) {
            result = Some(false);
        } else if accepted || ui.key(VK_RETURN) {
            result = Some(true);
        }
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::ImagingThread;
    use crate::gfx::{shutdown, Canvas, Color};
    use crate::theme::DARK;
    use crate::ui::{Key, State};
    use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;

    /// What the question says to a key while `focus` has the keyboard.
    fn answer(c: &Canvas, focus: Option<&str>, key: VIRTUAL_KEY) -> Option<bool> {
        let mut state = State::default();
        state.focus = focus.map(|button| id(("test", button)));
        state.input.keys.push(Key { code: key.0, ctrl: false, shift: false, alt: false, again: false });
        c.begin(Color::CLEAR);
        let mut ui = Ui::begin(c, DARK, &mut state);
        let result = confirm(&mut ui, "test", "삭제", "정말로 지울까요?", "지우기", true);
        ui.end();
        c.end(false).unwrap();
        result
    }

    #[test]
    fn a_design_can_be_chosen_without_the_mouse() {
        let _com = ImagingThread::new();
        let c = Canvas::offscreen(480.0, 320.0, 1.0).unwrap();
        let answer = |chosen, focus: Option<Id>, key: VIRTUAL_KEY| {
            let mut state = State::default();
            state.focus = focus;
            state.input.keys.push(Key { code: key.0, ctrl: false, shift: false, alt: false, again: false });
            c.begin(Color::CLEAR);
            let mut ui = Ui::begin(&c, DARK, &mut state);
            let result = designs(&mut ui, chosen);
            ui.end();
            c.end(false).unwrap();
            result
        };
        for chosen in [Design::Default, Design::Classic] {
            // All of these keep what can be seen.
            for key in [VK_RETURN, VK_ESCAPE] {
                assert_eq!(answer(chosen, None, key), (chosen, true));
            }
            assert_eq!((answer(chosen, None, VK_UP), answer(chosen, None, VK_DOWN)), ((Design::Default, false), (Design::Classic, false)));
            // Enter only chooses the one that has the keyboard.
            assert_eq!(answer(chosen, Some(id(("design", Design::Classic as u8))), VK_RETURN), (Design::Classic, false));
        }
        drop(c);
        shutdown();
    }

    #[test]
    fn enter_belongs_to_the_button_with_the_keyboard() {
        let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
        assert_eq!(answer(&c, None, VK_RETURN), Some(true));
        assert_eq!(answer(&c, Some("yes"), VK_RETURN), Some(true));
        assert_eq!(answer(&c, Some("no"), VK_RETURN), Some(false));
        assert_eq!(answer(&c, Some("yes"), VK_ESCAPE), Some(false));
        shutdown();
    }

    /// Everything around the card stays dark up to the edges of the window.
    #[test]
    fn only_the_card_shakes() {
        let _imaging = ImagingThread::new();
        let c = Canvas::offscreen(600.0, 400.0, 1.0).unwrap();
        let mut state = State::default();
        let mut draw = |prompt: &mut PasswordBox| {
            c.begin(Color::WHITE);
            let mut ui = Ui::begin(&c, DARK, &mut state);
            prompt.frame(&mut ui, "a.zip");
            ui.end();
            c.end(false).unwrap();
            state.time += 0.03;
            state.dt = 0.03;
            c.read_pixels().unwrap()
        };
        let mut prompt = PasswordBox::new(false);
        let mut still = draw(&mut prompt);
        for _ in 0..60 {
            still = draw(&mut prompt);
        }
        prompt.wrong(0.03 * 61.0 - 0.03);
        let shaken = draw(&mut prompt);
        let row = 200 * still.width as usize * 4;
        let edges = |p: &crate::gfx::Pixels| [&p.data[row..row + 4], &p.data[row + p.width as usize * 4 - 4..][..4]].concat();
        assert_eq!(edges(&still), edges(&shaken));
        assert_ne!(still.data[row..row + 2400], shaken.data[row..row + 2400], "nothing has moved");
        shutdown();
    }
}
