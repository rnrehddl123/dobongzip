//! The dialog that brings here what this program can do without: the font, the codec, or all that makes it the full version.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

use dz_engine::lang::tr;
use dz_engine::trf;

use crate::app::Go;
use crate::gfx::{self, Align, Rect};
use crate::prompts::HEADING;
use crate::task::Task;
use crate::theme::BODY;
use crate::ui::{Look, Ui};
use crate::update::{self, Next, Parts, Progress};
use crate::window::Waker;

/// What it is all for.
#[derive(Clone, Copy, PartialEq)]
enum Aim {
    Font,
    /// To become the full version.
    Full,
    /// To stay the full version, after an update that needs another codec than the version before.
    Codec,
}

enum Step {
    /// Nobody has said yet that this is to be done.
    Ask,
    Start,
    Loading(Arc<Progress>, Task<Result<(), String>>),
    Failed(String),
}

pub struct PartsForm {
    aim: Aim,
    parts: Parts,
    step: Step,
}

impl Drop for PartsForm {
    fn drop(&mut self) {
        if let Step::Loading(progress, _) = &self.step {
            progress.stop.cancel();
        }
    }
}

impl PartsForm {
    pub fn font() -> PartsForm {
        PartsForm { aim: Aim::Font, parts: Parts::FONT, step: Step::Start }
    }

    /// Unless nobody has said yet that this is to be done, it begins at once.
    pub fn new(next: Next) -> PartsForm {
        let (aim, parts, step) = match next {
            Next::Ask(parts) => (Aim::Full, parts, Step::Ask),
            Next::Full(parts) => (Aim::Full, parts, Step::Start),
            Next::Codec => (Aim::Codec, Parts::CODEC, Step::Start),
        };
        PartsForm { aim, parts, step }
    }

    #[cfg(debug_assertions)]
    pub fn failed(mut self, text: &str) -> PartsForm {
        self.step = Step::Failed(text.into());
        self
    }

    /// The font alone has nothing to do with it.
    fn wants(&self, full: bool) {
        if self.aim != Aim::Font {
            update::set_wish(full);
        }
    }

    /// Goes on when something has arrived. True when everything is there.
    fn check(&mut self, ui: &mut Ui, waker: Waker) -> bool {
        let next = match &self.step {
            Step::Ask | Step::Failed(_) => return false,
            Step::Start => {
                // If this does not come to its end, somebody hears of it the next time.
                self.wants(true);
                // Something may have come before the last try went wrong, or another window was faster.
                let left = self.parts.left();
                self.parts = left.unwrap_or(self.parts);
                let progress = Arc::new(Progress::default());
                let tells = progress.clone();
                Step::Loading(progress, Task::start(waker, move || left.map_or(Ok(()), |parts| parts.bring(&tells))))
            }
            Step::Loading(_, task) => match task.poll() {
                None => return false,
                Some(Ok(Ok(()))) => return true,
                Some(Ok(Err(text))) => Step::Failed(text),
                Some(Err(_)) => Step::Failed(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into()),
            },
        };
        self.step = next;
        ui.s.animating = true;
        false
    }

    /// `Some` closes the dialog.
    pub fn frame(&mut self, ui: &mut Ui, waker: Waker) -> Option<Option<Go>> {
        if self.check(ui, waker) {
            gfx::renew_fonts();
            return Some(match self.aim {
                Aim::Font => Some(Go::Say(tr("이제 Pretendard 글꼴로 보입니다", "Now shown in the Pretendard font").into())),
                Aim::Full => Some(Go::Say(tr("이제 Full 버전입니다", "This is the full version now").into())),
                // The update was announced already, and this is a part of it.
                Aim::Codec => None,
            });
        }
        let (mut title, trouble) = match self.aim {
            Aim::Font => (tr("글꼴 받기", "Get the font"), tr("글꼴을 받지 못했습니다", "Could not download the font")),
            Aim::Full => (tr("Full 버전으로 바꾸기", "Switch to the full version"), tr("Full 버전으로 바꾸지 못했습니다", "Could not switch to the full version")),
            Aim::Codec => (tr("ZIP 가속 부품 받기", "Get the ZIP accelerator"), tr("ZIP 가속 부품을 받지 못했습니다", "Could not download the ZIP accelerator")),
        };
        let mut text = if self.aim == Aim::Font { update::about_font() } else { self.parts.about() };
        let (mut yes, mut no) = (tr("다시 하기", "Try again"), tr("닫기", "Close"));
        let mut busy = None;
        match &self.step {
            Step::Ask => {
                title = tr("Full 버전으로 바꿀까요?", "Switch to the full version?");
                (yes, no) = (tr("바꾸기", "Switch"), tr("나중에", "Later"));
            }
            Step::Start => busy = Some(0),
            Step::Loading(progress, _) => {
                let (done, whole) = (progress.done.load(Ordering::Relaxed), progress.whole.load(Ordering::Relaxed));
                busy = Some((done * 100 / whole.max(1)).min(100));
            }
            Step::Failed(why) => (title, text) = (trouble, why.clone()),
        }
        const WIDTH: f32 = 420.0;
        const LINE: f32 = 21.0;
        const LINES: u32 = 6;
        let lines = ui.c.paragraph_height(WIDTH - 48.0, &text, BODY, LINE, LINES);
        let height = 20.0 + 25.0 + 10.0 + lines + 20.0 + 38.0 + 20.0;
        let (mut go, mut close) = (false, false);
        ui.dialog("parts", WIDTH, height, |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut body = card.inset_xy(24.0, 20.0);
            c.text(body.cut_top(25.0, 10.0), title, HEADING, Align::Left, t.text);
            c.paragraph(body.cut_top(lines, 0.0), &text, BODY, Align::Left, t.dim, LINE, LINES);
            let mut row = Rect::new(body.x, card.bottom() - 58.0, body.w, 38.0);
            if let Some(percent) = busy {
                let spin = row.cut_left(20.0, 10.0);
                ui.spinner((spin.cx(), spin.cy()), 7.5);
                close = ui.button("parts-no", row.cut_right(76.0, 8.0), None, tr("취소", "Cancel"), Look::Normal);
                c.text(row, &trf!("받는 중… {percent}%", "Downloading… {percent}%"), BODY.tabular(), Align::Left, t.dim);
            } else {
                let width = ui.button_width(yes, false).max(92.0);
                go = ui.button("parts-yes", row.cut_right(width, 8.0), None, yes, Look::Primary);
                close = ui.button("parts-no", row.cut_right(76.0, 0.0), None, no, Look::Normal);
            }
            close |= ui.key(VK_ESCAPE);
            // Only now, because Enter belongs to the button that has the keyboard.
            go = !close && (go || busy.is_none() && ui.key(VK_RETURN));
        });
        if go {
            self.step = Step::Start;
            ui.s.animating = true;
        }
        // Whoever says no means it. After a failure, it is worth another try later.
        if close && !matches!(self.step, Step::Failed(_)) {
            self.wants(false);
        }
        close.then_some(None)
    }
}
