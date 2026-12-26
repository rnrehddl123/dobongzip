//! The dialog that brings the font of the program here. Whoever opens it has said already that this is to be done.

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
use crate::update::{self, Progress};
use crate::window::Waker;

enum Step {
    Start,
    Loading(Arc<Progress>, Task<Result<(), String>>),
    Failed(String),
}

pub struct FontForm {
    step: Step,
}

impl Drop for FontForm {
    fn drop(&mut self) {
        if let Step::Loading(progress, _) = &self.step {
            progress.stop.cancel();
        }
    }
}

impl FontForm {
    pub fn new() -> FontForm {
        FontForm { step: Step::Start }
    }

    #[cfg(debug_assertions)]
    pub fn failed(text: &str) -> FontForm {
        FontForm { step: Step::Failed(text.into()) }
    }

    /// Goes on when something has arrived. True when everything is there.
    fn check(&mut self, ui: &mut Ui, waker: Waker) -> bool {
        let next = match &self.step {
            Step::Start => {
                let progress = Arc::new(Progress::default());
                let tells = progress.clone();
                Step::Loading(progress, Task::start(waker, move || update::bring_font(&tells)))
            }
            Step::Loading(_, task) => match task.poll() {
                None => return false,
                Some(Ok(Ok(()))) => return true,
                Some(Ok(Err(text))) => Step::Failed(text),
                Some(Err(_)) => Step::Failed(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into()),
            },
            Step::Failed(_) => return false,
        };
        self.step = next;
        ui.s.animating = true;
        false
    }

    /// `Some` closes the dialog.
    pub fn frame(&mut self, ui: &mut Ui, waker: Waker) -> Option<Option<Go>> {
        if self.check(ui, waker) {
            gfx::renew_fonts();
            return Some(Some(Go::Say(tr("이제 Pretendard 글꼴로 보입니다", "Now shown in the Pretendard font").into())));
        }
        let (title, text, busy) = match &self.step {
            Step::Failed(text) => (tr("글꼴을 받지 못했습니다", "Could not download the font"), text.clone(), None),
            Step::Start => (tr("글꼴 받기", "Get the font"), update::about_font(), Some(0)),
            Step::Loading(progress, _) => {
                let (done, whole) = (progress.done.load(Ordering::Relaxed), progress.whole.load(Ordering::Relaxed));
                (tr("글꼴 받기", "Get the font"), update::about_font(), Some((done * 100 / whole.max(1)).min(100)))
            }
        };
        const WIDTH: f32 = 400.0;
        const LINE: f32 = 21.0;
        const LINES: u32 = 6;
        let lines = ui.c.paragraph_height(WIDTH - 48.0, &text, BODY, LINE, LINES);
        let height = 20.0 + 25.0 + 10.0 + lines + 20.0 + 38.0 + 20.0;
        let (mut again, mut close) = (false, false);
        ui.dialog("font", WIDTH, height, |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut body = card.inset_xy(24.0, 20.0);
            c.text(body.cut_top(25.0, 10.0), title, HEADING, Align::Left, t.text);
            c.paragraph(body.cut_top(lines, 0.0), &text, BODY, Align::Left, t.dim, LINE, LINES);
            let mut row = Rect::new(body.x, card.bottom() - 58.0, body.w, 38.0);
            if let Some(percent) = busy {
                let spin = row.cut_left(20.0, 10.0);
                ui.spinner((spin.cx(), spin.cy()), 7.5);
                close = ui.button("font-no", row.cut_right(76.0, 8.0), None, tr("취소", "Cancel"), Look::Normal);
                c.text(row, &trf!("받는 중… {percent}%", "Downloading… {percent}%"), BODY.tabular(), Align::Left, t.dim);
            } else {
                let width = ui.button_width(tr("다시 하기", "Try again"), false).max(92.0);
                again = ui.button("font-yes", row.cut_right(width, 8.0), None, tr("다시 하기", "Try again"), Look::Primary);
                close = ui.button("font-no", row.cut_right(76.0, 0.0), None, tr("닫기", "Close"), Look::Normal);
            }
            close |= ui.key(VK_ESCAPE);
            // Only now, because Enter belongs to the button that has the keyboard.
            again = !close && (again || busy.is_none() && ui.key(VK_RETURN));
        });
        if again {
            self.step = Step::Start;
            ui.s.animating = true;
        }
        close.then_some(None)
    }
}
