//! Shows what is known about a picture or a film right on top of it: a few lines in the corner, or a column at the side with
//! everything, where a click on something copies it.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::util::format_count;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_TAB;

use crate::app::BAR as HEAD;
use crate::chrome::{Toast, BAR};
use crate::config::TabKey;
use crate::edit;
use crate::facts::{Fact, Facts, Section};
use crate::gfx::{Align, Color, Rect};
use crate::theme::{icon, SMALL, SMALL_STRONG, STRONG};
use crate::ui::{id, Cursor, MenuItem, Ui};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Level {
    #[default]
    Off,
    Brief,
    Full,
}

/// How much was wanted last. The next picture or film that is opened begins like that, until the program ends.
static LAST: AtomicU8 = AtomicU8::new(0);
/// Somebody has been told that there is more of it.
static IS_EXPLAINED: AtomicBool = AtomicBool::new(false);
/// What they are told. It is only true as long as there are just the few lines.
pub const MORE: Text = Text("Tab을 한 번 더 누르면 모두 보고 복사할 수 있습니다", "Press Tab again to see and copy everything");

/// Something that is to be copied.
#[derive(Clone, Debug, PartialEq)]
pub struct Copied {
    pub what: String,
    pub text: String,
}

impl Copied {
    /// Puts it into the clipboard, and tells how that went.
    pub fn take(self) -> String {
        if copy(&self.text) { trf!("복사했습니다 · {}", "Copied · {}", self.what) } else { tr("복사하지 못했습니다. 다시 해 보세요", "Could not copy. Please try again").to_string() }
    }
}

/// Puts a text into the clipboard. False if that did not work.
pub fn copy(text: &str) -> bool {
    // A zero would be the end of it, and other programs of Windows expect both signs at the end of a line.
    let text = text.replace('\0', " ").replace("\r\n", "\n").replace('\n', "\r\n");
    edit::set_clipboard(&text.encode_utf16().collect::<Vec<_>>())
}

pub struct FactsView {
    pub level: Level,
    /// How far the column has come out, from 0 to 1.
    shown: f32,
    /// How much room it had in the last frame.
    aside: f32,
    /// Height of everything in it.
    height: f32,
    /// The wheel was turned over the column, so nothing else must hear of it.
    wheel: f32,
    /// [`PATIENCE`], except in a test.
    patience: Duration,
}

/// Height of a line, and of a row with a single one.
const LINE: f32 = 18.0;
const ROW: f32 = 26.0;
/// From the edge of the column to what is written in it.
const EDGE: f32 = 18.0;
/// The button at the end of every row.
const BUTTON: f32 = 24.0;
/// Of longer texts only the beginning is shown. They are copied as a whole.
const LONGEST: usize = 2400;
const LONGEST_RAW: usize = 700;
/// So much time of a frame goes into texts that nobody can see yet. The rest of them has to wait for the next one. Whatever a picture
/// usually brings along takes a few milliseconds.
const PATIENCE: Duration = Duration::from_millis(40);
/// No other names are looked at to find out how wide they are.
const MOST_NAMES: usize = 200;

/// Tab by itself. Together with Shift it goes on leading the keyboard from one button to the next.
pub fn is_wanted(ui: &mut Ui) -> bool {
    if ui.s.input.shift {
        return false;
    }
    let is_pressed = ui.key_once(VK_TAB);
    // Also while it is held down, or the keyboard would wander off.
    while ui.key(VK_TAB) {}
    is_pressed
}

/// The beginning of a text, and how long it really is.
pub fn beginning(text: &str, longest: usize) -> String {
    match text.char_indices().nth(longest) {
        None => text.to_string(),
        Some((end, _)) => format!("{}…\n{}", &text[..end], trf!("(모두 {}자)", "({} characters in all)", format_count(text.chars().count() as u64))),
    }
}

impl FactsView {
    pub fn new() -> FactsView {
        let level = match LAST.load(Ordering::Relaxed) {
            // Tests do not wait for each other.
            _ if cfg!(test) => Level::Off,
            1 => Level::Brief,
            2 => Level::Full,
            _ => Level::Off,
        };
        FactsView { level, shown: 0.0, aside: 0.0, height: 0.0, wheel: 0.0, patience: PATIENCE }
    }

    pub fn set(&mut self, ui: &mut Ui, level: Level) {
        self.level = level;
        LAST.store(level as u8, Ordering::Relaxed);
        ui.s.animating = true;
    }

    /// What Tab does. If there is more to come, it says so the first time.
    pub fn next(&mut self, ui: &mut Ui, way: TabKey) -> Option<&'static str> {
        let next = match (way, self.level) {
            // Everything goes away again, however it got here.
            (_, Level::Full) => Level::Off,
            (TabKey::Both | TabKey::Brief, Level::Off) => Level::Brief,
            (TabKey::Both, Level::Brief) => Level::Full,
            (TabKey::Brief, Level::Brief) => Level::Off,
            (TabKey::Full, _) => Level::Full,
        };
        self.set(ui, next);
        // Tests do not wait for each other.
        let is_new = way == TabKey::Both && next == Level::Brief && (cfg!(test) || !IS_EXPLAINED.swap(true, Ordering::Relaxed));
        is_new.then(|| MORE.get())
    }

    /// Takes [`MORE`] back once it is no longer true. Whoever still followed it would close everything again.
    pub fn take_back(&self, ui: &mut Ui, toast: &mut Toast) {
        if self.level != Level::Brief {
            toast.end(ui, MORE.get());
        }
    }

    /// What stands in the menu. It leads to everything, even where Tab does not.
    pub fn entry(&self, command: u32, way: TabKey) -> MenuItem {
        let item = MenuItem::new(command, Some(icon::INFO), tr("자세한 정보", "All details")).checked(self.level == Level::Full);
        if way == TabKey::Brief { item } else { item.hint("Tab") }
    }

    /// For the menu: everything or nothing.
    pub fn toggle(&mut self, ui: &mut Ui) {
        self.set(ui, if self.level == Level::Full { Level::Off } else { Level::Full });
    }

    fn width(window: f32) -> f32 {
        // A narrow window has no room for anything beside it.
        if window < 480.0 { window } else { (window * 0.42).clamp(300.0, 400.0) }
    }

    /// Comes first in every frame. From then on the column has its room, and [`Ui::stage`] is what is left for everything else.
    pub fn begin(&mut self, ui: &mut Ui, flight: f32) {
        self.shown = ui.glide(id("facts-column"), (self.level == Level::Full) as u8 as f32, 0.26) * flight;
        let window = ui.window().w;
        let width = FactsView::width(window);
        // It lies on top of the picture if only a sliver would be left of that.
        let aside = if window - width < 300.0 { 0.0 } else { ui.c.snap(width * self.shown) };
        if std::mem::replace(&mut self.aside, aside) != aside {
            // The picture keeps up with it, instead of following with an effect of its own.
            ui.s.resized = true;
        }
        ui.s.aside = aside;
        self.wheel = 0.0;
        if self.shown > 0.0 && ui.is_over(self.column(ui)) {
            // What somebody does over there is not meant for the picture.
            self.wheel = std::mem::take(&mut ui.s.input.wheel);
            (ui.s.input.right, ui.s.input.middle) = (false, false);
        }
    }

    fn column(&self, ui: &Ui) -> Rect {
        let window = ui.window();
        let width = FactsView::width(window.w);
        Rect { x: window.right() - ui.c.snap(width * self.shown), w: width, ..window }
    }

    /// Whether anything of it can be seen, or is about to be.
    pub fn is_needed(&self) -> bool {
        self.level != Level::Off || self.shown > 0.0
    }

    /// Draws it on top of the picture, but below the title and the tools. Says what the user wants to have copied.
    pub fn frame(&mut self, ui: &mut Ui, facts: &Facts, flight: f32) -> Option<Copied> {
        let brief = ui.glide(id("facts-brief"), (self.level == Level::Brief) as u8 as f32, 0.16) * flight;
        if brief > 0.01 {
            draw_brief(ui, facts, brief);
        }
        if self.shown > 0.0 { self.draw_column(ui, facts) } else { None }
    }

    fn draw_column(&mut self, ui: &mut Ui, facts: &Facts) -> Option<Copied> {
        let (c, t, column) = (ui.c, ui.t, self.column(ui));
        // Nothing below it gets any clicks.
        ui.touch(id("facts-column"), column);
        c.fill(column, 0.0, BAR);
        c.fill(Rect { w: 1.0 / c.scale, ..column }, 0.0, Color::WHITE.alpha(0.12));

        let mut copied = None;
        let head = Rect { h: HEAD, ..column };
        ui.drag_area(head);
        let mut row = Rect::new(head.x + 8.0, head.y + 6.0, head.w - 16.0, 34.0);
        let close = row.cut_left(34.0, 4.0);
        ui.no_drag(close);
        if ui.icon_button("facts-close", close, icon::CHEVRON, tr("정보 닫기 (Tab)", "Close (Tab)"), true) {
            self.set(ui, Level::Off);
        }
        let title = tr("정보", "Info");
        c.text(row.cut_left(c.text_width(title, STRONG).ceil(), 8.0), title, STRONG, Align::Left, t.text);
        let all = row.cut_left(34.0, 0.0);
        ui.no_drag(all);
        let tip = if facts.sections.iter().any(|section| section.is_raw) { tr("모두 복사 (원본 데이터는 빼고)", "Copy everything except the raw data") } else { tr("모두 복사", "Copy everything") };
        if ui.icon_button("facts-all", all, icon::COPY, tip, true) {
            copied = Some(Copied { what: title.to_string(), text: facts.text() });
        }

        ui.s.input.wheel = std::mem::take(&mut self.wheel);
        let (mut view, patience) = (column, self.patience);
        view.cut_top(HEAD, 0.0);
        self.height = ui.scroll_area("facts", view, self.height, |ui, area| {
            let area = Rect::new(area.x + EDGE, area.y + 4.0, area.w - EDGE * 2.0, 0.0);
            let mut rows = Rows { ui, view, area, copied: &mut copied, spent: Duration::ZERO, patience };
            for (number, section) in facts.sections.iter().enumerate() {
                rows.section(number, section);
            }
            rows.hint();
            rows.area.y + 20.0
        });
        // Whatever is left of it does not go to the picture either.
        ui.s.input.wheel = 0.0;
        copied
    }
}

/// Rows below each other. `area` begins where the next one comes.
struct Rows<'a, 'b> {
    ui: &'a mut Ui<'b>,
    view: Rect,
    area: Rect,
    copied: &'a mut Option<Copied>,
    /// How long it has taken to measure those that cannot be seen, and how long it may.
    spent: Duration,
    patience: Duration,
}

impl Rows<'_, '_> {
    fn take(&mut self, height: f32, gap: f32) -> Rect {
        let row = Rect { h: height, ..self.area };
        self.area.y += height + gap;
        row
    }

    fn is_visible(&self, row: Rect) -> bool {
        row.bottom() > self.view.y && row.y < self.view.bottom()
    }

    /// How high a text gets that begins here. If there are very many of them, those that cannot be seen are taken for a single line
    /// until their turn comes, or the window would stand still.
    fn height(&mut self, width: f32, text: &str, most: u32) -> f32 {
        let c = self.ui.c;
        if let Some(height) = c.known_height(width, text, SMALL, LINE, most) {
            return height;
        }
        let is_visible = self.is_visible(Rect { h: LINE, ..self.area });
        if !is_visible && self.spent > self.patience {
            self.ui.s.animating = true;
            return LINE;
        }
        let began = Instant::now();
        let height = c.paragraph_height(width, text, SMALL, LINE, most);
        if !is_visible {
            self.spent += began.elapsed();
        }
        height
    }

    fn copy(&mut self, what: &str, text: String) {
        *self.copied = Some(Copied { what: what.to_string(), text });
    }

    fn section(&mut self, number: usize, section: &Section) {
        let (c, t) = (self.ui.c, self.ui.t);
        let mut head = self.take(32.0, 2.0);
        let button = head.cut_right(32.0, 0.0).moved(8.0, 0.0);
        let tip = trf!("‘{}’ 모두 복사", "Copy all of “{}”", section.title);
        if self.ui.icon_button(("facts-section", number), button, icon::COPY, &tip, true) {
            self.copy(&section.title, section.text());
        }
        c.text(head, &section.title, SMALL_STRONG, Align::Left, t.accent);
        // All values of a section begin at the same place.
        let names = section.facts.iter().filter(|fact| !fact.is_text).take(MOST_NAMES).map(|fact| c.text_width(&fact.name, SMALL)).fold(56.0, f32::max);
        let names = names.min(self.area.w * 0.4).ceil();
        for (i, fact) in section.facts.iter().enumerate() {
            if fact.is_text {
                self.text((number, i), fact, if section.is_raw { LONGEST_RAW } else { LONGEST });
            } else {
                self.fact((number, i), fact, names);
            }
        }
        self.area.y += 16.0;
    }

    /// A name with its value beside it, and a button at the end. The whole row does what the button does.
    fn fact(&mut self, place: (usize, usize), fact: &Fact, names: f32) {
        let (c, t) = (self.ui.c, self.ui.t);
        let value = beginning(&fact.value, LONGEST_RAW);
        let room = self.area.w - names - 14.0 - BUTTON;
        let height = self.height(room, &value, 12).max(self.height(names, &fact.name, 3));
        let row = self.take(height.max(LINE) + ROW - LINE, 0.0);
        if !self.is_visible(row) {
            return;
        }
        let area = row.inset_xy(-8.0, 0.0);
        // Below the buttons of its section and of longer texts.
        let button = Rect::new(row.right() - 8.0 - BUTTON / 2.0, row.y + 1.0, BUTTON, BUTTON);
        let (own, other) = (id(("fact", place)), id(("fact-copy", place)));
        let (touch, on_button) = (self.ui.touch(own, area), self.ui.touch(other, button));
        if touch.hovered || on_button.hovered {
            self.ui.s.cursor = Cursor::Hand;
        }
        let lit = self.ui.glide(own, (touch.hovered || on_button.hovered) as u8 as f32, 0.12);
        let near = self.ui.glide(other, on_button.hovered as u8 as f32, 0.12);
        c.fill(area, self.ui.style.item, t.hover.fade(lit));
        c.fill(button, self.ui.style.item, t.hover.fade(near));
        // There is one in every row, so they keep quiet until somebody comes.
        c.icon(button, icon::COPY, 13.0, t.text.fade(0.42 + 0.38 * lit + 0.2 * near));
        self.ui.tip(other, button, on_button.hovered, &trf!("‘{}’ 복사", "Copy “{}”", fact.name));
        if touch.clicked || on_button.clicked {
            self.copy(&fact.name, fact.value.clone());
        }
        let inner = row.inset_xy(0.0, (ROW - LINE) / 2.0);
        c.paragraph(Rect { w: names, ..inner }, &fact.name, SMALL, Align::Left, t.dim, LINE, 3);
        c.paragraph(Rect { x: inner.x + names + 14.0, w: room, ..inner }, &value, SMALL, Align::Left, t.text, LINE, 12);
    }

    /// A long text in a frame of its own.
    fn text(&mut self, place: (usize, usize), fact: &Fact, longest: usize) {
        let (c, t) = (self.ui.c, self.ui.t);
        let mut head = self.take(28.0, 2.0);
        let button = head.cut_right(28.0, 0.0).moved(6.0, 0.0);
        let tip = trf!("‘{}’ 복사", "Copy “{}”", fact.name);
        if self.ui.icon_button(("facts-text", place), button, icon::COPY, &tip, true) {
            self.copy(&fact.name, fact.value.clone());
        }
        c.text(head, &fact.name, SMALL, Align::Left, t.dim);
        let text = beginning(&fact.value, longest);
        let height = self.height(self.area.w - 20.0, &text, 200);
        let frame = self.take(height + 16.0, 8.0);
        if !self.is_visible(frame) {
            return;
        }
        c.fill(frame, self.ui.style.tool, t.field);
        if self.touch(place, frame) {
            self.copy(&fact.name, fact.value.clone());
        }
        c.border(frame, self.ui.style.tool, t.card_line, self.ui.style.edge(c));
        c.paragraph(frame.inset_xy(10.0, 8.0), &text, SMALL, Align::Left, t.text, LINE, 200);
    }

    /// Lights up under the mouse. True if somebody clicks on it.
    fn touch(&mut self, place: (usize, usize), area: Rect) -> bool {
        let (ui, id) = (&mut *self.ui, id(("fact", place)));
        let touch = ui.touch(id, area);
        let lit = ui.glide(id, touch.hovered as u8 as f32, 0.12);
        ui.c.fill(area, ui.style.item, ui.t.hover.fade(lit));
        if touch.hovered {
            ui.s.cursor = Cursor::Hand;
        }
        touch.clicked
    }

    fn hint(&mut self) {
        let (c, t) = (self.ui.c, self.ui.t);
        let row = self.take(ROW, 0.0);
        c.text(row, tr("줄을 눌러도 복사됩니다", "Clicking a line copies it, too"), SMALL, Align::Left, t.faint);
    }
}

/// The most important things in the upper left corner. Clicks go through to what is below.
fn draw_brief(ui: &mut Ui, facts: &Facts, shown: f32) {
    let (c, t, stage) = (ui.c, ui.t, ui.stage());
    let labels = facts.brief.iter().map(|line| c.text_width(line.label, SMALL)).fold(0.0, f32::max).ceil();
    let labels = if labels > 0.0 { labels + 12.0 } else { 0.0 };
    let most = (stage.w - 32.0).min(480.0) - 28.0;
    let widest = facts.brief.iter().map(|line| c.text_width(&line.text, SMALL) + labels).fold(c.text_width(&facts.name, STRONG), f32::max);
    // One more, because letters are not cut off at their last pixel.
    let width = (widest.ceil() + 1.0).min(most);
    let heights: Vec<f32> = facts.brief.iter().map(|line| if line.most > 1 { c.paragraph_height(width - labels, &line.text, SMALL, LINE, line.most) + 2.0 } else { 20.0 }).collect();
    let card = Rect::new(stage.x + 16.0, stage.y + HEAD + 8.0, width + 28.0, 24.0 + heights.iter().sum::<f32>() + 20.0);
    c.layer(card.inset(-1.0), 0.0, shown, || {
        c.fill(card, ui.style.card, BAR.alpha(0.84));
        c.border(card, ui.style.card, Color::WHITE.alpha(0.09), ui.style.edge(c));
        let mut rows = card.inset_xy(14.0, 10.0);
        c.text(rows.cut_top(22.0, 2.0), &facts.name, STRONG, Align::Left, t.text);
        for (line, height) in facts.brief.iter().zip(&heights) {
            let mut row = rows.cut_top(*height, 0.0);
            if labels > 0.0 {
                c.text(Rect { h: 20.0, ..row.cut_left(labels, 0.0) }, line.label, SMALL, Align::Left, t.dim);
            }
            if line.most > 1 {
                c.paragraph(row.moved(0.0, 1.0), &line.text, SMALL, Align::Left, if line.is_quiet { t.dim } else { t.text }, LINE, line.most);
            } else {
                c.text(row, &line.text, SMALL, Align::Left, t.text);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{Known, Picture};
    use crate::gfx::Canvas;
    use crate::imageinfo::tests::png;
    use crate::recipe::tests::WEBUI;
    use crate::theme::DARK;
    use crate::ui::{Key, State};

    fn facts() -> Facts {
        let known = Known::read(&png(&[(b"tEXt", &[b"parameters\0", WEBUI.as_bytes()].concat())]), None, "2026-12-28 10:00".into());
        let picture = Picture { name: "0001.png".into(), place: r"C:\그림".into(), in_archive: false, bytes: 2_000_000, pixels: Some((832, 1216)) };
        Facts::of_picture(&picture, Some(&known))
    }

    struct Stage {
        canvas: Canvas,
        state: State,
        view: FactsView,
        copied: Vec<Copied>,
    }

    impl Stage {
        fn new(width: f32) -> Stage {
            Stage { canvas: Canvas::offscreen(width, 800.0, 1.0).unwrap(), state: State::default(), view: FactsView::new(), copied: Vec::new() }
        }

        /// What is left for the picture.
        fn frame(&mut self, facts: &Facts) -> Rect {
            self.state.time += 0.05;
            self.state.dt = 0.05;
            self.canvas.begin(Color::BLACK);
            let mut ui = Ui::begin(&self.canvas, DARK, &mut self.state);
            self.view.begin(&mut ui, 1.0);
            let stage = ui.stage();
            self.copied.extend(self.view.frame(&mut ui, facts, 1.0));
            ui.end();
            self.canvas.end(false).unwrap();
            stage
        }

        fn settle(&mut self, facts: &Facts) -> Rect {
            (0..60).map(|_| self.frame(facts)).last().unwrap()
        }

        fn click(&mut self, facts: &Facts, at: (f32, f32)) {
            self.state.input.mouse = at;
            self.frame(facts);
            (self.state.input.down, self.state.input.pressed) = (true, true);
            self.frame(facts);
            (self.state.input.down, self.state.input.released) = (false, true);
            self.frame(facts);
        }
    }

    #[test]
    fn tab_leads_from_a_few_lines_to_everything() {
        let (mut stage, facts) = (Stage::new(1200.0), facts());
        assert_eq!((stage.settle(&facts).w, stage.view.is_needed()), (1200.0, false));
        let mut state = State::default();
        let canvas = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let mut ui = Ui::begin(&canvas, DARK, &mut state);
        // The lines take no room from the picture, but the column does.
        stage.view.next(&mut ui, TabKey::Both);
        assert_eq!(stage.settle(&facts).w, 1200.0);
        stage.view.next(&mut ui, TabKey::Both);
        let first = stage.frame(&facts).w;
        assert!((801.0..1200.0).contains(&first), "{first}");
        assert_eq!(stage.settle(&facts).w, 800.0);
        stage.view.toggle(&mut ui);
        assert_eq!((stage.settle(&facts).w, stage.view.is_needed()), (1200.0, false));
        crate::gfx::shutdown();
    }

    /// Everybody decides how often it has to be pressed.
    #[test]
    fn tab_does_what_was_chosen() {
        let canvas = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let mut state = State::default();
        let mut ui = Ui::begin(&canvas, DARK, &mut state);
        let mut press = |way: TabKey, first: Level, times: usize| {
            let mut view = FactsView::new();
            view.level = first;
            let hints: Vec<_> = (0..times).filter_map(|_| view.next(&mut ui, way)).collect();
            (view.level, hints.len())
        };
        let mut all = |way: TabKey, first: Level| [1, 2, 3].map(|times| press(way, first, times).0);
        assert_eq!(all(TabKey::Both, Level::Off), [Level::Brief, Level::Full, Level::Off]);
        assert_eq!(all(TabKey::Full, Level::Off), [Level::Full, Level::Off, Level::Full]);
        assert_eq!(all(TabKey::Brief, Level::Off), [Level::Brief, Level::Off, Level::Brief]);
        // Something else may have been chosen, or the menu used, while something was to be seen.
        assert_eq!([TabKey::Full, TabKey::Brief].map(|way| press(way, Level::Brief, 1).0), [Level::Full, Level::Off]);
        assert_eq!([TabKey::Both, TabKey::Full, TabKey::Brief].map(|way| press(way, Level::Full, 1).0), [Level::Off; 3]);
        // Nobody is told to press it again where that would lead to nothing.
        assert_eq!([TabKey::Both, TabKey::Full, TabKey::Brief].map(|way| press(way, Level::Off, 3).1), [1, 0, 0]);
        crate::gfx::shutdown();
    }

    #[test]
    fn what_is_said_about_tab_is_taken_back_in_time() {
        let canvas = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let mut state = State::default();
        let mut ui = Ui::begin(&canvas, DARK, &mut state);
        let mut stays = |text: &str| {
            [Level::Off, Level::Brief, Level::Full].map(|level| {
                let (mut view, mut toast) = (FactsView::new(), Toast::default());
                view.level = level;
                toast.say(&mut ui, text);
                view.take_back(&mut ui, &mut toast);
                toast.says(ui.s.time) == Some(text)
            })
        };
        assert_eq!(stays(MORE.get()), [false, true, false]);
        // Everything else can be read for as long as that takes.
        assert_eq!(stays("복사했습니다"), [true; 3]);
        crate::gfx::shutdown();
    }

    #[test]
    fn only_tab_by_itself_is_taken() {
        let canvas = Canvas::offscreen(16.0, 16.0, 1.0).unwrap();
        let tab = Key { code: VK_TAB.0, ctrl: false, shift: false, alt: false, again: false };
        let press = |keys: &[Key], shift: bool| {
            let mut state = State::default();
            state.input.keys = keys.to_vec();
            state.input.shift = shift;
            let mut ui = Ui::begin(&canvas, DARK, &mut state);
            (is_wanted(&mut ui), state.input.keys.len())
        };
        assert_eq!(press(&[tab], false), (true, 0));
        // Whoever holds it down does not want to see everything flicker, nor lose the keyboard.
        assert_eq!(press(&[Key { again: true, ..tab }; 3], false), (false, 0));
        assert_eq!(press(&[Key { shift: true, ..tab }], true), (false, 1));
        assert_eq!(press(&[Key { ctrl: true, ..tab }], false), (false, 1));
        crate::gfx::shutdown();
    }

    #[test]
    fn a_click_copies_what_is_under_the_mouse() {
        let (mut stage, facts) = (Stage::new(1200.0), facts());
        stage.view.level = Level::Full;
        stage.settle(&facts);
        // The column begins at 800, and its first text stands below its title and its name.
        stage.click(&facts, (1000.0, HEAD + 4.0 + 34.0 + 30.0 + 20.0));
        assert_eq!(stage.copied, [Copied { what: "프롬프트".into(), text: facts.sections[0].facts[0].value.clone() }]);
        // Every row has a button of its own, and does the same anywhere else.
        let tool = facts.sections[0].facts.iter().position(|fact| fact.name == "만든 도구").unwrap();
        let texts: f32 = facts.sections[0].facts[..tool].iter().map(|fact| 30.0 + stage.canvas.paragraph_height(400.0 - EDGE * 2.0 - 20.0, &fact.value, SMALL, LINE, 200) + 24.0).sum();
        let row = HEAD + 4.0 + 34.0 + texts + ROW / 2.0;
        for (x, name, value) in [(1200.0 - EDGE - 8.0, "만든 도구", "WebUI (A1111)"), (900.0, "만든 도구", "WebUI (A1111)")] {
            stage.click(&facts, (x, row));
            assert_eq!(stage.copied.pop(), Some(Copied { what: name.into(), text: value.into() }), "{x}");
        }
        stage.click(&facts, (1200.0 - EDGE - 8.0, row + ROW));
        assert_eq!(stage.copied.pop().map(|copied| copied.what).as_deref(), Some(facts.sections[0].facts[tool + 1].name.as_str()));
        // The button beside the title of the section, and the one for everything.
        stage.click(&facts, (1200.0 - EDGE - 8.0, HEAD + 4.0 + 16.0));
        assert_eq!((stage.copied[1].what.as_str(), stage.copied[1].text.as_str()), ("생성 정보", WEBUI));
        let title = stage.canvas.text_width("정보", STRONG).ceil();
        stage.click(&facts, (800.0 + 8.0 + 38.0 + title + 8.0 + 17.0, 23.0));
        assert_eq!((stage.copied.len(), stage.copied[2].text.as_str()), (3, facts.text().as_str()));
        // Beside the column, nothing is copied.
        stage.click(&facts, (400.0, 200.0));
        assert_eq!(stage.copied.len(), 3);
        crate::gfx::shutdown();
    }

    /// The wheel scrolls in the column, and does not turn any pages at the same time.
    #[test]
    fn the_wheel_belongs_to_what_is_under_the_mouse() {
        let (mut stage, mut facts) = (Stage::new(1200.0), facts());
        for i in 0..80 {
            facts.sections[1].facts.push(Fact::new(format!("이름 {i}"), "값"));
        }
        stage.view.level = Level::Full;
        stage.settle(&facts);
        let left_over = |stage: &mut Stage, x: f32| {
            stage.state.input.mouse = (x, 400.0);
            stage.state.input.wheel = 1.0;
            let mut ui = Ui::begin(&stage.canvas, DARK, &mut stage.state);
            stage.view.begin(&mut ui, 1.0);
            let left = ui.s.input.wheel;
            stage.view.frame(&mut ui, &facts, 1.0);
            let offset = ui.scroll_offset(id("facts"));
            ui.end();
            (left, offset)
        };
        assert_eq!(left_over(&mut stage, 300.0), (1.0, 0.0));
        assert_eq!(left_over(&mut stage, 1000.0), (0.0, 92.0));
        crate::gfx::shutdown();
    }

    /// The window does not stand still however much there is.
    #[test]
    fn long_columns_are_measured_bit_by_bit() {
        let (mut stage, mut facts) = (Stage::new(1200.0), facts());
        stage.view.level = Level::Full;
        stage.settle(&facts);
        let (before, known) = (stage.view.height, facts.sections[1].facts.len());
        for i in 0..150 {
            facts.sections[1].facts.push(Fact { is_text: true, ..Fact::new("글", format!("{i} {}", "word ".repeat(400))) });
        }
        // However fast the computer is, each frame has time for only one of those that cannot be seen.
        stage.view.patience = Duration::ZERO;
        stage.frame(&facts);
        assert!(stage.state.animating && stage.view.height > before + 150.0 * (30.0 + LINE + 24.0) - 1.0);
        let first = stage.view.height;
        let frames = (1..500).find(|_| {
            stage.frame(&facts);
            !stage.state.animating
        });
        // In the end everything has got its room.
        let height = |fact: &Fact| stage.canvas.paragraph_height(400.0 - EDGE * 2.0 - 20.0, &fact.value, SMALL, LINE, 200);
        let heights: Vec<f32> = facts.sections[1].facts[known..].iter().map(height).collect();
        let all: f32 = heights.iter().map(|height| 30.0 + height + 24.0).sum();
        assert!(heights.iter().all(|height| *height > LINE * 5.0) && (stage.view.height - before - all).abs() < 1.0, "{} {all}", stage.view.height - before);
        assert!(frames.is_some_and(|frames| frames > 100) && first < stage.view.height, "{frames:?} {first}");
        crate::gfx::shutdown();
    }

    #[test]
    fn narrow_windows_are_covered() {
        let facts = facts();
        for (width, left) in [(420.0, 420.0), (560.0, 560.0), (700.0, 400.0), (1920.0, 1520.0)] {
            let mut stage = Stage::new(width);
            stage.view.level = Level::Full;
            assert_eq!(stage.settle(&facts).w, left, "{width}");
        }
        assert_eq!((beginning("가나다라", 4), beginning("가나다라마", 4)), ("가나다라".into(), "가나다라…\n(모두 5자)".into()));
        crate::gfx::shutdown();
    }
}
