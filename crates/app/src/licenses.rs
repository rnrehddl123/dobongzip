//! The terms of what this program is built from. They have to come with every copy of it.

use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;

use dz_engine::lang::{tr, Text};

use crate::gfx::{Align, Rect};
use crate::prompts::HEADING;
use crate::theme::{icon, SMALL};
use crate::ui::{id, Ui};

const NOTES: Text = Text(include_str!("../assets/Notes.txt"), include_str!("../assets/Notes.en.txt"));

/// Goes with the font when it is brought here.
pub const FONT: &str = include_str!("../assets/Pretendard-License.txt");

const TEXTS: [(&str, &str); 5] = [
    ("7-Zip", include_str!("../../engine/assets/7-Zip-License.txt")),
    ("GNU LGPL", include_str!("../../engine/assets/LGPL-2.1.txt")),
    ("Pretendard", FONT),
    ("zlib-rs", include_str!("../assets/Zlib-rs-License.txt")),
    ("Rust", include_str!("../assets/Rust-License.txt")),
];

pub struct Licenses {
    at: usize,
    lines: Vec<String>,
}

#[test]
fn the_notes_name_the_right_engine() {
    let name = format!("7-Zip {} ", dz_engine::sevenzip::DLL_VERSION);
    assert!(NOTES.0.contains(&name) && NOTES.1.contains(&name));
}

/// Lines of a text; the first one is introduced by what is important about its use here.
fn lines(at: usize) -> Vec<String> {
    let notes = if at == 0 { NOTES.get() } else { "" };
    let text = TEXTS[at].1.trim_start_matches('\u{FEFF}');
    notes.lines().chain(text.lines()).map(|l| l.replace('\t', "    ")).collect()
}

impl Licenses {
    pub fn new() -> Licenses {
        Licenses { at: 0, lines: lines(0) }
    }

    /// True when it is to be closed.
    pub fn frame(&mut self, ui: &mut Ui) -> bool {
        const LINE: f32 = 18.0;
        let window = ui.window();
        let mut close = false;
        ui.dialog("licenses", 620.0_f32.min(window.w - 30.0), 560.0_f32.min(window.h - 30.0), |ui, card| {
            let (c, t) = (ui.c, ui.t);
            let mut body = card.inset_xy(24.0, 16.0);
            c.text(body.cut_top(28.0, 12.0), tr("라이선스", "Licenses"), HEADING, Align::Left, t.text);
            let exit = Rect::new(card.right() - 46.0, card.y + 14.0, 32.0, 32.0);
            close = ui.icon_button("close-licenses", exit, icon::CANCEL, tr("닫기 (Esc)", "Close (Esc)"), true) || ui.key(VK_ESCAPE);
            let names = TEXTS.map(|t| t.0);
            if ui.segments("license", body.cut_top(36.0, 12.0), &names, &mut self.at) {
                self.lines = lines(self.at);
                ui.scroll_to("license-text", 0.0);
                ui.reset_motion(id("license-text"));
            }
            c.fill(body, ui.style.control, t.raised);
            c.border(body, ui.style.control, t.raised_line, ui.style.edge(c));
            let content = self.lines.len() as f32 * LINE + 24.0;
            let offset = ui.scroll("license-text", body, content);
            ui.push_clip(body.inset(1.0));
            let first = ((offset - 12.0) / LINE).max(0.0) as usize;
            for (i, line) in self.lines.iter().enumerate().skip(first).take((body.h / LINE) as usize + 2) {
                let y = body.y + 12.0 + i as f32 * LINE - offset;
                c.text(Rect::new(body.x + 14.0, y, body.w - 34.0, LINE), line, SMALL, Align::Left, t.text.fade(0.85));
            }
            ui.pop_clip();
            ui.scroll_bar("license-text", body, content);
        });
        close
    }
}
