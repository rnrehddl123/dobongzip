//! A row of buttons with words, as programs like this one used to have. All pages of the classic design share it.

use windows::Win32::UI::Input::KeyboardAndMouse::*;

use dz_engine::lang::tr;

use crate::command::{self, Facts, Where};
use crate::gfx::{Align, Rect};
use crate::sorting;
use crate::theme::{icon, BODY};
use crate::ui::{id, Cursor, Id, Ui};

const HEIGHT: f32 = 32.0;
const GAP: f32 = 2.0;
const SYMBOL: f32 = 16.0;
/// Part of a button with the arrow that opens a menu.
const ARROW: f32 = 16.0;
const DIVIDER: f32 = 9.0;
const MORE: f32 = 32.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drop {
    None,
    /// The whole button opens a menu.
    Whole,
    /// Only the arrow does. The rest is a button like any other.
    Split,
}

#[derive(Clone, Copy, Debug)]
pub struct Tool {
    /// What a click does. It also tells the button from all others.
    pub command: u32,
    /// What the arrow opens.
    pub menu: u32,
    pub glyph: char,
    pub label: &'static str,
    /// Why it cannot be used now.
    pub why_not: Option<&'static str>,
    pub drop: Drop,
    /// Where there is not enough room for all, the highest one gives way first. 0 never goes away completely.
    pub rank: u8,
    /// A line stands before it.
    pub divider: bool,
}

pub enum Hit {
    Run(u32),
    /// Opens a menu below this place.
    Menu(u32, Rect),
    /// Opens a menu of those that had no room, by their commands. For [`Drop::Whole`] that is the menu itself.
    Rest(Rect, Vec<u32>),
}

/// What is left of a button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Full,
    /// Only the symbol.
    Small,
    Gone,
}

/// Takes words away until everything fits, and then whole buttons. For each of them come its widths with and without words, and its rank.
/// Whatever is gone can be found behind one more button, which needs room as well.
fn fit(widths: &[(f32, f32, u8)], room: f32, more: f32) -> Vec<Shape> {
    let mut shapes = vec![Shape::Full; widths.len()];
    let needed = |shapes: &[Shape]| {
        let width = |(shape, (full, small, _)): (&Shape, &(f32, f32, u8))| match shape {
            Shape::Full => *full,
            Shape::Small => *small,
            Shape::Gone => 0.0,
        };
        shapes.iter().zip(widths).map(width).sum::<f32>() + if shapes.contains(&Shape::Gone) { more } else { 0.0 }
    };
    let mut order: Vec<usize> = (0..widths.len()).collect();
    sorting::sort_by_key(&mut order, |i| std::cmp::Reverse((widths[*i].2, *i)));
    let may_go = order.iter().filter(|i| widths[**i].2 > 0);
    for (i, shape) in order.iter().map(|i| (*i, Shape::Small)).chain(may_go.map(|i| (*i, Shape::Gone))) {
        if needed(&shapes) <= room {
            break;
        }
        shapes[i] = shape;
    }
    shapes
}

/// The buttons that every page has, in the state they are in with these facts.
pub fn standard(facts: &Facts) -> [Tool; 8] {
    let tool = |command: u32, glyph, label, rank, divider| {
        let (menu, drop) = match command {
            command::EXTRACT_TO => (command::MENU_EXTRACT, Drop::Split),
            command::MENU_PACK | command::MENU_VIEW | command::MENU_ENCODING => (command, Drop::Whole),
            _ => (command, Drop::None),
        };
        Tool { command, menu, glyph, label, why_not: facts.why_not(command), drop, rank, divider }
    };
    // In a folder there is something to make an archive of already.
    let pack = if facts.at == Where::Folder { command::COMPRESS } else { command::MENU_PACK };
    [
        tool(command::OPEN_FILE, icon::FOLDER_OPEN, tr("열기", "Open"), 0, false),
        tool(command::EXTRACT_TO, icon::EXPORT, tr("풀기", "Extract"), 0, false),
        tool(pack, icon::ZIP, tr("새로 압축", "New archive"), 1, false),
        tool(command::ADD, icon::ADD, tr("추가", "Add"), 4, true),
        tool(command::REMOVE, icon::TRASH, tr("삭제", "Delete"), 3, false),
        tool(command::TEST, icon::TEST, tr("테스트", "Test"), 5, true),
        tool(command::MENU_VIEW, icon::EYE, tr("보기", "View"), 2, false),
        tool(command::MENU_ENCODING, icon::GLOBE, tr("코드페이지", "Code page"), 6, false),
    ]
}

/// The button of a command, for giving the keyboard to it.
pub fn tool_id(command: u32) -> Id {
    id(("tool", command))
}

fn more_id() -> Id {
    id("more-tools")
}

/// Whether the keyboard is at one of these buttons.
pub fn has_keyboard(ui: &Ui, tools: &[Tool]) -> bool {
    ui.is_focused(more_id()) || tools.iter().any(|tool| ui.is_focused(tool_id(tool.command)))
}

/// Draws the buttons from the left and says which one was used. The arrow keys go from one to the next, and down opens a menu.
pub fn toolbar(ui: &mut Ui, area: Rect, tools: &[Tool]) -> Option<Hit> {
    let mut row = area.center(area.w, HEIGHT);
    let widths: Vec<(f32, f32, u8)> = tools
        .iter()
        .map(|tool| {
            let small = SYMBOL + 14.0 + if tool.drop == Drop::None { 0.0 } else { ARROW } + GAP + if tool.divider { DIVIDER } else { 0.0 };
            (small + ui.c.text_width(tool.label, BODY).ceil() + 7.0, small, tool.rank)
        })
        .collect();
    let shapes = fit(&widths, row.w, MORE);

    let (mut hit, mut stops, mut rest) = (None, Vec::new(), Vec::new());
    for ((tool, shape), (full, small, _)) in tools.iter().zip(&shapes).zip(&widths) {
        if *shape == Shape::Gone {
            match tool.drop {
                Drop::None => rest.push(tool.command),
                Drop::Whole => rest.push(tool.menu),
                Drop::Split => rest.extend([tool.command, tool.menu]),
            }
            continue;
        }
        let mut rect = row.cut_left(if *shape == Shape::Full { *full } else { *small }, 0.0);
        if tool.divider {
            let line = rect.cut_left(DIVIDER, 0.0);
            ui.c.fill(Rect::new(ui.c.snap(line.x + 3.0), line.y + 5.0, 1.0 / ui.c.scale, line.h - 10.0), 0.0, ui.t.text.fade(0.16));
        }
        rect.w -= GAP;
        let id = tool_id(tool.command);
        let (runs, opens) = tool_at(ui, id, rect, tool, *shape == Shape::Full);
        if runs {
            hit = Some(Hit::Run(tool.command));
        } else if opens {
            hit = Some(Hit::Menu(tool.menu, rect));
        }
        if tool.why_not.is_none() {
            stops.push(id);
        }
    }
    if !rest.is_empty() {
        let rect = row.cut_left(MORE, 0.0);
        let tool = Tool { command: 0, menu: 0, glyph: icon::MORE, label: tr("더 보기", "More"), why_not: None, drop: Drop::None, rank: 0, divider: false };
        let by_arrow = ui.is_focused(more_id()) && ui.key(VK_DOWN);
        if tool_at(ui, more_id(), rect, &tool, false).0 || by_arrow {
            hit = Some(Hit::Rest(rect, rest));
        }
        stops.push(more_id());
    }

    if let Some(at) = ui.s.focus.and_then(|focus| stops.iter().position(|stop| *stop == focus)) {
        let last = stops.len() - 1;
        for (key, to) in [(VK_LEFT, at.saturating_sub(1)), (VK_RIGHT, (at + 1).min(last)), (VK_HOME, 0), (VK_END, last)] {
            if ui.key(key) {
                ui.s.focus = Some(stops[to]);
                ui.s.focus_ring = true;
                ui.s.animating = true;
            }
        }
    }
    hit
}

/// Whether it was used, and whether its menu is wanted.
#[inline(never)]
fn tool_at(ui: &mut Ui, id: Id, rect: Rect, tool: &Tool, with_label: bool) -> (bool, bool) {
    let (c, t, radius) = (ui.c, ui.t, ui.style.control);
    let is_split = tool.drop == Drop::Split;
    let mut face = rect;
    let arrow = if tool.drop == Drop::None { Rect::default() } else { face.cut_right(ARROW, 0.0) };
    let touch = ui.touch(id, if is_split { face } else { rect });
    let on_arrow = if is_split { ui.touch(id ^ 1, arrow) } else { Default::default() };
    let is_on = tool.why_not.is_none();
    let (mut by_key, mut opened) = (false, false);
    if is_on {
        let has_focus;
        (has_focus, by_key) = ui.focusable(id, rect, radius);
        opened = has_focus && tool.drop != Drop::None && ui.key(VK_DOWN);
        if touch.hovered || on_arrow.hovered {
            ui.s.cursor = Cursor::Hand;
            c.fill(rect, radius, t.hover);
            c.fill(if on_arrow.hovered { arrow } else if is_split { face } else { rect }, radius, if touch.held || on_arrow.held { t.press } else { t.hover });
        }
    }
    let color = if is_on { t.text } else { t.faint };
    let mut inner = Rect { x: face.x + 7.0, w: face.w - 7.0, ..face };
    c.icon(inner.cut_left(SYMBOL, 7.0), tool.glyph, 15.0, if is_on { t.accent } else { t.faint });
    if with_label {
        c.text(inner, tool.label, BODY, Align::Left, color);
    }
    if tool.drop != Drop::None {
        c.icon(arrow.moved(-2.0, 0.0), icon::SORT_DOWN, 8.0, if is_on { t.dim } else { t.faint });
    }
    let tip = match tool.why_not {
        Some(why) => format!("{}\n{why}", tool.label),
        None if with_label => String::new(),
        None => tool.label.to_string(),
    };
    ui.tip(id, rect, touch.hovered || on_arrow.hovered, &tip);
    let clicked = is_on && (touch.clicked || by_key);
    let opens = opened || is_on && on_arrow.clicked;
    if tool.drop == Drop::Whole { (false, clicked || opens) } else { (clicked, opens) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::{self, Canvas};
    use crate::style::UiStyle;
    use crate::theme::DARK;
    use crate::ui::{Key, State};

    #[test]
    fn words_give_way_before_buttons_do() {
        use Shape::*;
        // The last one goes first, the first one never.
        let widths = [(60.0, 30.0, 0), (60.0, 30.0, 1), (60.0, 30.0, 2)];
        for (room, expected) in [
            (180.0, [Full, Full, Full]),
            (179.0, [Full, Full, Small]),
            (149.0, [Full, Small, Small]),
            (119.0, [Small, Small, Small]),
            (90.0, [Small, Small, Small]),
            // The button for the rest needs room, too.
            (89.0, [Small, Small, Gone]),
            (79.0, [Small, Gone, Gone]),
            (0.0, [Small, Gone, Gone]),
        ] {
            assert_eq!(fit(&widths, room, 20.0), expected, "{room}");
        }
        // Ranks count and not the order. Of two that are equal, the one at the right goes first.
        assert_eq!(fit(&[(60.0, 30.0, 2), (60.0, 30.0, 1), (60.0, 30.0, 1)], 150.0, 20.0), [Small, Full, Full]);
        assert_eq!(fit(&[(60.0, 30.0, 1), (60.0, 30.0, 1)], 90.0, 20.0), [Full, Small]);
        assert!(fit(&[], 10.0, 20.0).is_empty());
    }

    struct Bar {
        canvas: Canvas,
        state: State,
        tools: Vec<Tool>,
        width: f32,
    }

    impl Bar {
        fn new(width: f32) -> Bar {
            let tool = |command, label, drop, rank| Tool { command, menu: command + 10, glyph: icon::ZIP, label, why_not: None, drop, rank, divider: rank == 1 };
            let tools = vec![tool(1, "열기", Drop::None, 0), tool(2, "풀기", Drop::Split, 0), tool(3, "보기", Drop::Whole, 1), tool(4, "검사", Drop::None, 2)];
            let mut state = State::default();
            state.style = &UiStyle::CLASSIC;
            Bar { canvas: Canvas::offscreen(width, 40.0, 1.0).unwrap(), state, tools, width }
        }

        fn frame(&mut self) -> Option<Hit> {
            let mut ui = Ui::begin(&self.canvas, DARK, &mut self.state);
            let hit = toolbar(&mut ui, Rect::new(0.0, 0.0, self.width, 40.0), &self.tools);
            ui.end();
            hit
        }

        fn click(&mut self, x: f32) -> Option<Hit> {
            self.state.input.mouse = (x, 20.0);
            self.frame();
            (self.state.input.down, self.state.input.pressed) = (true, true);
            self.frame();
            (self.state.input.down, self.state.input.released) = (false, true);
            self.frame()
        }

        fn key(&mut self, code: VIRTUAL_KEY) -> Option<Hit> {
            self.state.input.keys.push(Key { code: code.0, ctrl: false, shift: false, alt: false, again: false });
            self.frame()
        }
    }

    #[test]
    fn buttons_run_and_arrows_open() {
        let mut bar = Bar::new(600.0);
        let width = |bar: &Bar, label: &str| SYMBOL + 14.0 + GAP + bar.canvas.text_width(label, BODY).ceil() + 7.0;
        let first = width(&bar, "열기");
        let second = first + width(&bar, "풀기") + ARROW;
        assert!(matches!(bar.click(10.0), Some(Hit::Run(1))));
        assert!(matches!(bar.click(first + 10.0), Some(Hit::Run(2))));
        assert!(matches!(bar.click(second - GAP - 5.0), Some(Hit::Menu(12, rect)) if rect.x == first));
        // Here it makes no difference where.
        assert!(matches!(bar.click(second + DIVIDER + 10.0), Some(Hit::Menu(13, _))));

        // What cannot be used does nothing, says why, and the keyboard passes by.
        bar.tools[1].why_not = Some("압축파일을 선택하세요");
        assert!(bar.click(first + 10.0).is_none() && bar.click(second - GAP - 5.0).is_none());
        bar.state.focus = Some(tool_id(1));
        bar.key(VK_RIGHT);
        assert_eq!(bar.state.focus, Some(tool_id(3)));
        assert!(matches!(bar.key(VK_DOWN), Some(Hit::Menu(13, _))));
        assert!(bar.key(VK_LEFT).is_none() && bar.state.focus == Some(tool_id(1)));
        assert!(matches!(bar.key(VK_RETURN), Some(Hit::Run(1))));
        // At the end it stays where it is.
        bar.key(VK_LEFT);
        assert_eq!(bar.state.focus, Some(tool_id(1)));
        drop(bar);
        gfx::shutdown();
    }

    #[test]
    fn what_has_no_room_is_still_there() {
        let mut bar = Bar::new(130.0);
        bar.frame();
        bar.state.focus = Some(more_id());
        let Some(Hit::Rest(rect, rest)) = bar.key(VK_RETURN) else { panic!("nothing opens") };
        assert_eq!(rest, [13, 4]);
        assert!(rect.right() <= 130.0);
        // The arrow opens it as well.
        assert!(matches!(bar.key(VK_DOWN), Some(Hit::Rest(..))));
        drop(bar);
        gfx::shutdown();
    }
}
