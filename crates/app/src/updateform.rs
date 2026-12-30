//! The dialog that looks for a new version, tells what is new and brings it here. The new version installs itself. If it is to
//! be the full one, it also brings what that takes, because only it knows which codec belongs to it.

use std::fs;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::trf;
use dz_engine::util::format_size;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

use crate::app::Go;
use crate::gfx::{Align, Rect};
use crate::mountain::emblem;
use crate::portable;
use crate::prompts::HEADING;
use crate::setup::{launch, runs_installed, VERSION};
use crate::shell;
use crate::task::{Crashed, Task};
use crate::theme::{BODY, SMALL};
use crate::ui::{Look, Ui};
use crate::update::{self, Parts, Progress, Release};
use crate::window::Waker;

enum Step {
    Start,
    Looking(Task<Result<Option<Release>, String>>),
    /// There is nothing newer.
    Latest,
    Found(Release),
    /// Ends when the new version was started.
    Loading(Release, Arc<Progress>, Task<Result<(), String>>),
    /// With what was to be downloaded, if it had come that far.
    Failed(String, Option<Release>),
}

pub struct UpdateForm {
    step: Step,
    /// Otherwise this program is only a download, which cannot be replaced.
    installed: bool,
    /// What it takes to become the full version, unless this is one.
    parts: Option<Parts>,
    /// Whether the new version is to bring that. Whoever has wanted it before and does not have it does not have to say so again.
    full: bool,
}

impl Drop for UpdateForm {
    fn drop(&mut self) {
        if let Step::Loading(_, progress, _) = &self.step {
            progress.stop.cancel();
        }
    }
}

fn answer<T>(result: Result<Result<T, String>, Crashed>) -> Result<T, String> {
    result.unwrap_or_else(|_| Err(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into()))
}

impl UpdateForm {
    pub fn new() -> UpdateForm {
        UpdateForm::at(Step::Start)
    }

    pub fn found(release: Release) -> UpdateForm {
        UpdateForm::at(Step::Found(release))
    }

    fn at(step: Step) -> UpdateForm {
        let installed = runs_installed();
        UpdateForm { step, installed, parts: Parts::missing().filter(|_| installed), full: update::wish() == Some(true) }
    }

    #[cfg(debug_assertions)]
    pub fn failed(text: &str) -> UpdateForm {
        UpdateForm::at(Step::Failed(text.into(), None))
    }

    /// As the program alone shows it after it was installed.
    #[cfg(debug_assertions)]
    pub fn sample(release: Release) -> UpdateForm {
        UpdateForm { step: Step::Found(release), installed: true, parts: Some(Parts { codec: true, font: true }), full: true }
    }

    fn load(&mut self, waker: Waker, release: Release) {
        let progress = Arc::new(Progress::default());
        let (what, tells) = (release.clone(), progress.clone());
        // Where nothing is missing, it is to stay that way.
        let full = self.full || self.parts.is_none();
        let work = move || {
            let exe = update::download(&what, &tells)?;
            let start = || {
                // The new version looks there as soon as it is in its place, however that comes about.
                update::set_wish(full);
                launch(&exe, "--update").map_err(|e| os_message(&e))
            };
            // It replaces this program, also while this one is running.
            let started = if tells.stop.is_cancelled() { Err(String::new()) } else { start() };
            // Whoever tries again gets a new one. If it is still blocked, `update::clean_up` finds it later.
            started.inspect_err(|_| drop(fs::remove_file(&exe)))
        };
        self.step = Step::Loading(release, progress, Task::start(waker, work));
    }

    /// Goes on when something has arrived.
    fn check(&mut self, ui: &mut Ui, waker: Waker) {
        let next = match &self.step {
            Step::Start => Step::Looking(Task::start(waker, update::look)),
            Step::Looking(task) => match task.poll().map(answer) {
                None => return,
                Some(Ok(None)) => Step::Latest,
                Some(Ok(Some(release))) => Step::Found(release),
                Some(Err(text)) => Step::Failed(text, None),
            },
            Step::Loading(release, _, task) => {
                match task.poll().map(answer) {
                    None => return,
                    Some(Ok(())) => return ui.s.close = true,
                    Some(Err(text)) => Step::Failed(text, Some(release.clone())),
                }
            }
            _ => return,
        };
        self.step = next;
        ui.s.animating = true;
    }

    /// `Some` closes the dialog.
    pub fn frame(&mut self, ui: &mut Ui, waker: Waker) -> Option<Option<Go>> {
        self.check(ui, waker);
        let installed = self.installed;
        let mut busy = None;
        let (title, text, yes, no) = match &self.step {
            Step::Start | Step::Looking(_) => {
                busy = Some(tr("확인하는 중…", "Checking…").to_string());
                (tr("새 버전 확인", "Check for a new version"), tr("새 버전이 있는지 보고 있습니다.", "Looking for a new version.").to_string(), "", tr("취소", "Cancel"))
            }
            Step::Latest => (tr("최신 버전입니다", "You are up to date"), tr("더 새로운 버전이 없습니다.", "There is no newer version.").to_string(), tr("닫기", "Close"), ""),
            Step::Found(release) | Step::Loading(release, ..) => {
                let notes: String = release.notes.lines().map(|l| format!("\n· {l}")).collect();
                let size = format_size(release.size as u64);
                if let Step::Loading(_, progress, _) = &self.step {
                    let done = progress.done.load(Ordering::Relaxed) * 100 / (release.size as u64).max(1);
                    busy = Some(trf!("받는 중… {}%", "Downloading… {}%", done.min(100)));
                }
                let how = if installed {
                    tr("설정은 그대로 둡니다.", "Your settings stay as they are.")
                } else if portable::is_on() {
                    tr("내려받아 이 폴더의 DobongZip.exe와 바꾸면 됩니다.", "Download it and replace DobongZip.exe in this folder.")
                } else {
                    tr("웹 브라우저로 내려받아 실행하면 됩니다.", "Download it in your browser and run it.")
                };
                let yes = if installed { tr("업데이트", "Update") } else { tr("내려받기", "Download") };
                let no = if busy.is_some() { tr("취소", "Cancel") } else { tr("나중에", "Later") };
                (tr("새 버전이 있습니다", "A new version is available"), trf!("{} 버전 ({size}) · {how}{notes}", "Version {} ({size}) · {how}{notes}", release.version), yes, no)
            }
            Step::Failed(text, release) => {
                let title = if release.is_some() { tr("바꾸지 못했습니다", "Could not update") } else { tr("확인하지 못했습니다", "Could not check") };
                (title, text.clone(), tr("다시 하기", "Try again"), tr("닫기", "Close"))
            }
        };
        const WIDTH: f32 = 440.0;
        const LINE: f32 = 21.0;
        const LINES: u32 = 12;
        let lines = ui.c.paragraph_height(WIDTH - 48.0, &text, BODY, LINE, LINES);
        let parts = self.parts.filter(|_| matches!(self.step, Step::Found(_) | Step::Loading(..)));
        let height = 20.0 + 48.0 + 14.0 + lines + if parts.is_some() { 58.0 } else { 0.0 } + 18.0 + 38.0 + 20.0;
        let failed = matches!(self.step, Step::Failed(..));
        let (mut accepted, mut declined) = (false, false);
        ui.dialog("update", WIDTH, height, |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut body = card.inset_xy(24.0, 20.0);
            let mut head = body.cut_top(48.0, 14.0);
            emblem(c, head.cut_left(48.0, 14.0));
            c.text(Rect { y: head.y + 2.0, h: 25.0, ..head }, title, HEADING, Align::Left, t.text);
            c.text(Rect { y: head.y + 27.0, h: 18.0, ..head }, &trf!("지금 {VERSION}{}", "You have {VERSION}{}", update::edition()), SMALL, Align::Left, t.dim);
            c.paragraph(body.cut_top(lines, 10.0), &text, BODY, Align::Left, if failed { t.danger } else { t.dim }, LINE, LINES);
            if let Some(parts) = parts {
                let detail = trf!("{}도 받습니다 ({})", "Adds {} ({})", parts.names(), parts.size());
                let mut full = self.full;
                ui.switch("update-full", body.cut_top(48.0, 0.0), tr("Full 버전으로 바꾸기", "Switch to the full version"), &detail, &mut full);
                // It is too late once the new version is on its way.
                if busy.is_none() {
                    self.full = full;
                }
            }

            let mut row = Rect::new(body.x, card.bottom() - 58.0, body.w, 38.0);
            if let Some(label) = &busy {
                let place = row.cut_right(ui.button_width(label, false).max(92.0), 8.0);
                c.fill(place, ui.style.control, t.raised);
                c.text(place, label, BODY.tabular(), Align::Center, t.dim);
                let spin = Rect::new(body.x, row.y, 20.0, row.h);
                ui.spinner((spin.cx(), spin.cy()), 7.5);
            } else {
                let place = row.cut_right(ui.button_width(yes, false).max(92.0), 8.0);
                accepted = ui.button("update-yes", place, None, yes, Look::Primary);
            }
            if no.is_empty() {
                declined = ui.key(VK_ESCAPE);
            } else {
                let place = row.cut_right(ui.button_width(no, false).max(76.0), 0.0);
                declined = ui.button("update-no", place, None, no, Look::Normal) || ui.key(VK_ESCAPE);
            }
            // Only now, because Enter belongs to the button that has the keyboard.
            accepted = !declined && (accepted || busy.is_none() && ui.key(VK_RETURN));
        });

        if declined {
            return Some(None);
        }
        if accepted {
            ui.s.animating = true;
            match std::mem::replace(&mut self.step, Step::Start) {
                Step::Latest => return Some(None),
                Step::Found(_) if !installed => {
                    ui.later(|_| shell::open_address(&update::page()));
                    return Some(None);
                }
                Step::Found(release) | Step::Failed(_, Some(release)) => self.load(waker, release),
                // Looks once more.
                _ => {}
            }
        }
        None
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;

    use crate::{gfx::Canvas, theme::LIGHT, ui::{Key, State}};

    /// The page of the release opens in the browser. Nothing is brought here, because there is nothing that it could take the place of.
    #[test]
    fn a_copy_that_is_not_installed_only_opens_the_page() {
        let press = |code: VIRTUAL_KEY| {
            let mut form = UpdateForm { step: Step::Found(Release::sample()), installed: false, parts: None, full: false };
            let c = Canvas::offscreen(600.0, 500.0, 1.0).unwrap();
            let mut state = State::default();
            let mut closed = false;
            for keys in [Vec::new(), vec![Key { code: code.0, ctrl: false, shift: false, alt: false, again: false }]] {
                assert!(!closed && state.later.is_empty() && matches!(form.step, Step::Found(_)));
                state.input.keys = keys;
                let mut ui = Ui::begin(&c, LIGHT, &mut state);
                let answer = form.frame(&mut ui, Waker::none());
                ui.end();
                assert!(!matches!(answer, Some(Some(_))));
                closed = answer.is_some();
            }
            assert!(!matches!(form.step, Step::Loading(..)));
            // Nobody carries this out here.
            (closed, state.later.len(), state.close)
        };
        assert_eq!((press(VK_RETURN), press(VK_ESCAPE)), ((true, 1, false), (true, 0, false)));
        assert!(update::page().starts_with("https://github.com/") && update::page().ends_with("/releases/latest"));
    }
}
