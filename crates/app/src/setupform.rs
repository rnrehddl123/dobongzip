//! The dialog that installs, updates or removes the program.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dz_engine::error::os_message;
use dz_engine::lang::tr;
use dz_engine::trf;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

use crate::app::Go;
use crate::gfx::{Align, Rect};
use crate::mountain::emblem;
use crate::prompts::HEADING;
use crate::session::StayAlive;
use crate::setup::{self, Offer, Wishes, VERSION};
use crate::shell;
use crate::task::Task;
use crate::theme::{BODY, SMALL};
use crate::ui::{Look, Ui};
use crate::window::Waker;

#[derive(Clone, PartialEq)]
enum Step {
    Install,
    Update { from: String },
    /// Said by the installed program.
    Welcome,
    Remove,
    Removed,
}

/// Whether the installed program has been started, which it is not after removing it.
type Work = Task<Result<bool, String>>;

/// Tells the work when the dialog has gone away with its window.
#[derive(Default)]
struct Closed(Arc<AtomicBool>);

impl Drop for Closed {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub struct SetupForm {
    step: Step,
    wishes: Wishes,
    everything: bool,
    /// The answer is known already.
    at_once: bool,
    work: Option<Work>,
    closed: Closed,
    error: Option<String>,
}

impl SetupForm {
    fn new(step: Step) -> SetupForm {
        SetupForm { step, wishes: Wishes::current(), everything: true, at_once: false, work: None, closed: Closed::default(), error: None }
    }

    pub fn offer(offer: Offer) -> SetupForm {
        SetupForm::new(match offer {
            Offer::Install => Step::Install,
            Offer::Update { from } => Step::Update { from },
        })
    }

    /// The user has just said in the old version that this one is to replace it.
    pub fn at_once(offer: Offer) -> SetupForm {
        SetupForm { at_once: matches!(offer, Offer::Update { .. }), ..SetupForm::offer(offer) }
    }

    pub fn welcome() -> SetupForm {
        SetupForm::new(Step::Welcome)
    }

    pub fn remove() -> SetupForm {
        SetupForm::new(Step::Remove)
    }

    fn start(&mut self, waker: Waker) {
        let (wishes, everything, removes) = (self.wishes, self.everything, self.step == Step::Remove);
        self.error = None;
        let (alive, closed) = (StayAlive::new(), self.closed.0.clone());
        let greeting = if self.step == Step::Install { "--welcome" } else { "--updated" };
        self.work = Some(Task::start(waker, move || {
            // Closing the window does not stop this halfway.
            let _alive = alive;
            if removes {
                return setup::uninstall(everything).map(|()| false);
            }
            let exe = setup::install(wishes)?;
            // The installed program takes over, unless nobody looks any more.
            if !closed.load(Ordering::Relaxed) {
                setup::launch(&exe, greeting).map_err(|e| trf!("설치했지만 열지 못했습니다. 시작 메뉴에서 열어 주세요.\n{}", "Installed, but could not be opened. Open it from the Start menu.\n{}", os_message(&e)))?;
            }
            Ok(true)
        }));
    }

    /// Looks whether the work is done.
    fn check(&mut self, ui: &mut Ui) {
        let Some(result) = self.work.as_ref().and_then(Task::poll) else { return };
        self.work = None;
        ui.s.animating = true;
        match result.unwrap_or_else(|_| Err(tr("예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred.").into())) {
            Ok(false) => self.step = Step::Removed,
            Ok(true) => ui.s.close = true,
            Err(text) => self.error = Some(text),
        }
    }

    /// `Some` closes the dialog.
    pub fn frame(&mut self, ui: &mut Ui, waker: Waker) -> Option<Option<Go>> {
        if std::mem::take(&mut self.at_once) {
            self.start(waker);
        }
        self.check(ui);
        let text = match &self.step {
            Step::Install => tr("이 계정에만 설치하고, 관리자 권한은 쓰지 않습니다.\n설치하지 않고 이 파일 그대로 써도 됩니다.", "Installs for this account only and needs no administrator rights.\nYou can also use this file as it is without installing.").to_string(),
            Step::Update { from } => trf!("{from} 버전이 설치되어 있습니다. {VERSION} 버전으로 바꿉니다.\n설정은 그대로 둡니다.", "Version {from} is installed. It will be replaced by version {VERSION}.\nYour settings stay as they are."),
            Step::Welcome => tr("압축파일이나 사진을 더블클릭했을 때 도봉집으로 열려면 기본 앱으로 정해 주세요. \
                Windows 설정이 열리면 .zip, .jpg처럼 원하는 종류를 누르고 도봉집을 고르면 됩니다.", "To open archives and pictures in DobongZip with a double-click, make it the default app. When Windows Settings opens, click the types you want, such as .zip or .jpg, and choose DobongZip.")
                .to_string(),
            Step::Remove => tr("탐색기 메뉴와 파일 연결도 함께 사라집니다.\n풀어 둔 파일이나 압축파일은 건드리지 않습니다.", "The Explorer menu and the file types go away as well.\nExtracted files and archives are not touched.").to_string(),
            Step::Removed => tr("아직 쓰고 있는 프로그램 파일은 다음에 Windows에 로그인할 때 지워집니다.", "Program files that are still in use are deleted the next time you sign in to Windows.").to_string(),
        };
        let (title, yes, no) = match self.step {
            Step::Install => (tr("도봉집을 설치할까요?", "Install DobongZip?"), tr("설치", "Install"), tr("그냥 쓰기", "Just use it")),
            Step::Update { .. } => (tr("새 버전으로 바꿀까요?", "Update to the new version?"), tr("바꾸기", "Update"), tr("나중에", "Later")),
            Step::Welcome => (tr("설치했습니다", "Installed"), tr("기본 앱 정하기", "Choose default apps"), tr("나중에", "Later")),
            Step::Remove => (tr("도봉집을 제거할까요?", "Uninstall DobongZip?"), tr("제거", "Uninstall"), tr("취소", "Cancel")),
            Step::Removed => (tr("제거했습니다", "Uninstalled"), tr("닫기", "Close"), ""),
        };
        const WIDTH: f32 = 440.0;
        const LINE: f32 = 21.0;
        let switches = match self.step {
            Step::Install => 2.0,
            Step::Remove => 1.0,
            _ => 0.0,
        };
        let inner = WIDTH - 48.0;
        let shown = self.error.clone().unwrap_or(text);
        let lines = ui.c.paragraph_height(inner, &shown, BODY, LINE, 6);
        let height = 20.0 + 48.0 + 14.0 + lines + if switches > 0.0 { 10.0 + switches * 48.0 } else { 0.0 } + 18.0 + 38.0 + 20.0;

        let working = self.work.is_some();
        let (mut accepted, mut declined) = (false, false);
        ui.dialog("setup", WIDTH, height, |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut body = card.inset_xy(24.0, 20.0);
            let mut head = body.cut_top(48.0, 14.0);
            emblem(c, head.cut_left(48.0, 14.0));
            c.text(Rect { y: head.y + 2.0, h: 25.0, ..head }, title, HEADING, Align::Left, t.text);
            c.text(Rect { y: head.y + 27.0, h: 18.0, ..head }, &format!("DobongZip {VERSION}"), SMALL, Align::Left, t.dim);
            let color = if self.error.is_some() { t.danger } else { t.dim };
            c.paragraph(body.cut_top(lines, 10.0), &shown, BODY, Align::Left, color, LINE, 6);
            match self.step {
                Step::Install => {
                    ui.switch("setup-menu", body.cut_top(48.0, 0.0), tr("오른쪽 클릭 메뉴에 넣기", "Add to the right-click menu"), tr("‘도봉집’ 하나에 풀기 · 열기 · 압축하기를 모아 둡니다", "One ‘DobongZip’ entry to extract, open and compress"), &mut self.wishes.menu);
                    ui.switch("setup-desktop", body.cut_top(48.0, 0.0), tr("바탕 화면에 아이콘 만들기", "Create a desktop icon"), tr("시작 메뉴에는 항상 들어갑니다", "It is always in the Start menu"), &mut self.wishes.desktop);
                }
                Step::Remove => {
                    ui.switch("setup-everything", body.cut_top(48.0, 0.0), tr("설정도 지우기", "Delete settings too"), tr("기억해 둔 암호와 읽던 쪽까지 모두 지웁니다", "Includes remembered passwords and pages"), &mut self.everything);
                }
                _ => {}
            }

            let mut row = Rect::new(body.x, card.bottom() - 58.0, body.w, 38.0);
            let label = match self.step {
                _ if !working => yes,
                Step::Remove => tr("제거하는 중…", "Uninstalling…"),
                _ => tr("설치하는 중…", "Installing…"),
            };
            let look = if self.step == Step::Remove { Look::Danger } else { Look::Primary };
            let ok = row.cut_right(ui.button_width(label, false).max(92.0), 8.0);
            if working {
                c.fill(ok, ui.style.control, t.raised);
                c.text(ok, label, BODY, Align::Center, t.dim);
                ui.spinner((ok.x - 18.0, ok.cy()), 7.5);
                return;
            }
            accepted = ui.button("setup-yes", ok, None, label, look);
            if !no.is_empty() {
                let cancel = row.cut_right(ui.button_width(no, false).max(76.0), 0.0);
                declined = ui.button("setup-no", cancel, None, no, Look::Normal) || ui.key(VK_ESCAPE);
            }
            // Only now, because Enter belongs to the button that has the keyboard.
            accepted = !declined && (accepted || ui.key(VK_RETURN));
        });

        if accepted {
            match self.step {
                Step::Install | Step::Update { .. } | Step::Remove => self.start(waker),
                Step::Welcome => {
                    ui.later(|_| shell::open_address("ms-settings:defaultapps?registeredAppUser=DobongZip"));
                    return Some(None);
                }
                Step::Removed => ui.s.close = true,
            }
        }
        if declined {
            if self.step == Step::Install {
                setup::decline();
            }
            return Some(None);
        }
        None
    }
}
