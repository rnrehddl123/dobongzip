//! The card beside the pages of a book: its contents, the places that were marked in it, and looking for words.

use std::sync::Arc;

use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;

use dz_engine::lang::{many, tr};
use dz_engine::trf;

use crate::edit::Edit;
use crate::epub::{Book, Spot, PICTURE};
use crate::gfx::{Align, Rect};
use crate::task::Task;
use crate::theme::{icon, BODY, SMALL, STRONG};
use crate::ui::{id, Cursor, Id, Ui};
use crate::window::Waker;

/// More places than this do not help anybody.
const MOST: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Contents,
    Marks,
    Find,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Contents, Tab::Marks, Tab::Find];
}

/// What was chosen from the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Place(Spot),
    /// One of the places with the words that were looked for.
    Hit(usize),
    /// A mark that is not needed any more.
    Forget(Spot),
}

/// What the card needs to know about the book.
pub struct About<'a> {
    pub book: &'a Arc<Book>,
    pub marks: &'a [Spot],
    /// Where the reader is.
    pub here: Spot,
    /// Says on which page a place is.
    pub page: &'a dyn Fn(Spot) -> String,
}

pub struct Sidebar {
    /// `None` while it is closed.
    pub open: Option<Tab>,
    /// What can still be seen while it goes away.
    last: Tab,
    /// The list has to begin with what is important.
    fresh: bool,
    pub finder: Finder,
}

impl Sidebar {
    pub fn new() -> Sidebar {
        Sidebar { open: None, last: Tab::Contents, fresh: false, finder: Finder::default() }
    }

    pub fn show(&mut self, ui: &mut Ui, tab: Tab) {
        (self.open, self.last, self.fresh) = (Some(tab), tab, true);
        if tab == Tab::Find {
            ui.s.focus = Some(id("find-words"));
            self.finder.edit.select_all();
        }
        ui.s.animating = true;
    }

    /// The same button opens and closes it.
    pub fn toggle(&mut self, ui: &mut Ui, tab: Tab) {
        if self.open == Some(tab) {
            self.close(ui);
        } else {
            self.show(ui, tab);
        }
    }

    pub fn close(&mut self, ui: &mut Ui) {
        self.open = None;
        ui.s.animating = true;
    }

    /// Clicks outside of `area` and `tools` close it.
    pub fn frame(&mut self, ui: &mut Ui, area: Rect, tools: Rect, about: &About, waker: Waker) -> Option<Choice> {
        let shown = ui.glide_from(id("sidebar"), 0.0, self.open.is_some() as u8 as f32, 0.2);
        if self.open.is_none() && shown < 0.01 {
            return None;
        }
        let (c, t, style) = (ui.c, ui.t, ui.style);
        let card = c.snapped(area.moved(-28.0 * (1.0 - shown), 0.0));
        let blocked = ui.is_blocked();
        ui.block(blocked || self.open.is_none());
        // Clicks between the rows do not reach the page.
        ui.touch(id("sidebar-card"), card);
        let mut choice = None;
        style.shadow(c, card.moved(0.0, 5.0), style.dialog, 20.0, if t.dark { 0.5 } else { 0.2 } * shown);
        c.layer(card.inset(-1.0), 0.0, shown, || {
            c.fill(card, style.dialog, t.popup);
            c.border(card, style.dialog, t.popup_line, style.edge(c));
            let mut rows = card.inset_xy(0.0, 12.0);
            let tabs = rows.cut_top(34.0, 10.0).inset_xy(12.0, 0.0);
            let mut at = Tab::ALL.iter().position(|tab| *tab == self.last).unwrap_or(0);
            if ui.segments("sidebar-tabs", tabs, &[tr("목차", "Contents"), tr("책갈피", "Bookmarks"), tr("찾기", "Find")], &mut at) {
                self.show(ui, Tab::ALL[at]);
            }
            choice = match self.last {
                Tab::Contents => self.contents(ui, rows, about),
                Tab::Marks => self.marks(ui, rows, about),
                Tab::Find => self.find(ui, rows, about, waker),
            };
            self.fresh = false;
        });
        let mouse = ui.s.input.mouse;
        let is_elsewhere = ui.s.input.pressed && !card.contains(mouse) && !tools.contains(mouse);
        if !ui.is_blocked() && (is_elsewhere || ui.key_once(VK_ESCAPE)) {
            self.close(ui);
        }
        ui.block(blocked);
        choice
    }

    fn contents(&mut self, ui: &mut Ui, area: Rect, about: &About) -> Option<Choice> {
        const ROW: f32 = 34.0;
        let entries = &about.book.contents;
        if entries.is_empty() {
            nothing(ui, area, tr("이 책에는 목차가 없습니다", "This book has no table of contents"));
            return None;
        }
        let current = about.book.entry_at(about.here);
        if self.fresh {
            ui.scroll_to("contents", current.map_or(0.0, |at| (at as f32 + 0.5) * ROW - area.h / 2.0));
        }
        let mut choice = None;
        list(ui, "contents", area, entries.len(), ROW, |ui, number, area| {
            let entry = &entries[number];
            let (is_current, t) = (current == Some(number), ui.t);
            if row(ui, id(("entry", number)), area, is_current) {
                choice = Some(Choice::Place(entry.spot));
            }
            let mut inner = area.inset_xy(20.0, 0.0);
            let page = (about.page)(entry.spot);
            let width = ui.c.text_width(&page, SMALL.tabular());
            ui.c.text(inner.cut_right(width + 1.0, 12.0), &page, SMALL.tabular(), Align::Right, t.faint);
            inner.cut_left(14.0 * entry.level.min(6) as f32, 0.0);
            let (font, color) = match entry.level {
                _ if is_current => (STRONG, t.accent),
                0 => (BODY, t.text),
                _ => (BODY, t.text.fade(0.82)),
            };
            ui.c.text(inner, &entry.title, font, Align::Left, color);
        });
        choice
    }

    fn marks(&mut self, ui: &mut Ui, area: Rect, about: &About) -> Option<Choice> {
        if about.marks.is_empty() {
            nothing(ui, area, tr("아직 책갈피가 없습니다\nB를 누르면 지금 쪽에 책갈피가 달립니다", "No bookmarks yet\nPress B to bookmark the current page"));
            return None;
        }
        let mut choice = None;
        list(ui, "marks", area, about.marks.len(), 56.0, |ui, number, area| {
            let (spot, t) = (about.marks[number], ui.t);
            if row(ui, id(("mark-row", number)), area, false) {
                choice = Some(Choice::Place(spot));
            }
            let mut inner = area.inset_xy(20.0, 0.0);
            let button = inner.cut_right(28.0, 8.0).moved(6.0, 0.0).center(28.0, 28.0);
            let mut lines = inner.center(inner.w, 42.0);
            let [_, _, words] = words_at(about.book, spot, 0, 0);
            let words = if words.is_empty() { tr("그림", "Picture") } else { &words };
            ui.c.text(lines.cut_top(22.0, 0.0), words, BODY, Align::Left, t.text);
            ui.c.text(lines, &whereabouts(about, spot), SMALL, Align::Left, t.dim);
            if ui.is_over(area) && ui.icon_button(("forget-mark", number), button, icon::CLOSE, tr("책갈피 떼기", "Remove bookmark"), true) {
                choice = Some(Choice::Forget(spot));
            }
        });
        choice
    }

    fn find(&mut self, ui: &mut Ui, mut area: Rect, about: &About, waker: Waker) -> Option<Choice> {
        let field = area.cut_top(36.0, 6.0).inset_xy(12.0, 0.0);
        let (_, entered) = ui.field("find-words", field, &mut self.finder.edit, Some(icon::SEARCH), tr("책에서 찾을 말", "Find in book"), false);
        let composing = if ui.is_focused(id("find-words")) { ui.s.input.composing.clone() } else { String::new() };
        self.finder.look(about.book, &composing, waker);

        let (finder, t) = (&self.finder, ui.t);
        let mut choice = None;
        if entered && !finder.hits.is_empty() {
            choice = Some(Choice::Hit(finder.next_from(about.here, true)));
        }
        if finder.asked.is_empty() {
            nothing(ui, area, tr("찾은 곳을 고르면 그 쪽이 펼쳐집니다\nF3으로 다음 곳, Shift+F3으로 앞 곳을 봅니다", "Choose a result to open its page\nF3 goes to the next one, Shift+F3 to the previous one"));
            return choice;
        }
        if finder.hits.is_empty() {
            if finder.task.is_none() {
                nothing(ui, area, tr("찾는 말이 이 책에는 없습니다", "This book does not contain it"));
            }
            return choice;
        }
        let found = match finder.hits.len() {
            MOST => trf!("{MOST}곳 넘게 있어 앞에서부터 {MOST}곳만 보입니다", "More than {MOST} results, showing the first {MOST}"),
            count => trf!("{count}곳에서 찾았습니다"; "Found in {}", many(count as u64, "place")),
        };
        ui.c.text(area.cut_top(24.0, 4.0).inset_xy(20.0, 0.0), &found, SMALL, Align::Left, t.dim);
        const ROW: f32 = 52.0;
        if self.fresh {
            ui.scroll_to("hits", (finder.next_from(about.here, true) as f32 - 1.0) * ROW);
        }
        list(ui, "hits", area, finder.hits.len(), ROW, |ui, number, area| {
            let spot = finder.hits[number];
            if row(ui, id(("hit", number)), area, finder.current == Some(number)) {
                choice = Some(Choice::Hit(number));
            }
            let inner = area.inset_xy(20.0, 0.0);
            let mut lines = inner.center(inner.w, 40.0);
            let mut line = lines.cut_top(21.0, 0.0);
            let [before, words, after] = words_at(about.book, spot, finder.length, 9);
            for (part, font, color) in [(before, BODY, t.dim), (words, STRONG, t.accent), (after, BODY, t.dim)] {
                let width = ui.c.text(line, &part, font, Align::Left, color);
                line.cut_left(width, 0.0);
            }
            ui.c.text(lines, &whereabouts(about, spot), SMALL, Align::Left, t.faint);
        });
        choice
    }
}

/// Rows of the same height, of which only those are drawn that can be seen.
fn list(ui: &mut Ui, key: &str, area: Rect, count: usize, height: f32, mut draw: impl FnMut(&mut Ui, usize, Rect)) {
    let all = count as f32 * height;
    let offset = ui.scroll(key, area, all);
    ui.push_clip(area);
    let first = (offset / height) as usize;
    for number in first..count.min(first + (area.h / height) as usize + 2) {
        draw(ui, number, Rect::new(area.x, area.y - offset + number as f32 * height, area.w, height));
    }
    ui.pop_clip();
    ui.scroll_bar(key, area, all);
}

/// The ground of a row that can be clicked.
fn row(ui: &mut Ui, id: Id, area: Rect, is_current: bool) -> bool {
    let touch = ui.touch(id, area);
    let ground = area.inset_xy(10.0, 1.0);
    if is_current {
        ui.c.fill(ground, ui.style.tool, ui.t.tint);
    }
    if touch.hovered {
        ui.s.cursor = Cursor::Hand;
        ui.c.fill(ground, ui.style.tool, ui.t.hover);
    }
    touch.clicked
}

/// Says why a list is empty.
fn nothing(ui: &Ui, area: Rect, text: &str) {
    let place = Rect::new(area.x + 20.0, area.y + (area.h * 0.3).min(120.0), area.w - 40.0, 60.0);
    ui.c.paragraph(place, text, BODY, Align::Center, ui.t.dim, 23.0, 4);
}

/// "3장 산길 · 57쪽"
fn whereabouts(about: &About, spot: Spot) -> String {
    let page = (about.page)(spot);
    match about.book.entry_at(spot) {
        Some(entry) => format!("{page}  ·  {}", about.book.contents[entry].title),
        None => page,
    }
}

/// What is written at a place, on one line: a little of what comes before, as many letters as were asked for, and what
/// follows them.
pub fn words_at(book: &Book, spot: Spot, length: u32, before: usize) -> [String; 3] {
    let Some(chapter) = book.chapters.get(spot.chapter as usize) else { return Default::default() };
    let block = chapter.blocks.get(chapter.block_at(spot.at));
    let Some((start, text)) = block.and_then(|b| b.texts().take_while(|(at, _)| *at <= spot.at).last()) else { return Default::default() };
    let letters = &text.letters;
    let from = ((spot.at - start) as usize).min(letters.len());
    let to = (from + length as usize).min(letters.len());
    // Letters that need two units must stay in one piece.
    let whole = |at: usize| if letters.get(at).is_some_and(|unit| unit & 0xFC00 == 0xDC00) { at + 1 } else { at };
    let (first, last) = (whole(from.saturating_sub(before)), whole((to + 60).min(letters.len())));
    let plain = |part: &[u16]| {
        let units: Vec<u16> = part.iter().copied().filter(|unit| *unit != PICTURE).collect();
        // At the end of a line, other spaces would have no width.
        String::from_utf16_lossy(&units).replace(['\n', ' '], "\u{A0}")
    };
    let more = if first > 0 && before > 0 { "…" } else { "" };
    [format!("{more}{}", plain(&letters[first..from.max(first)])), plain(&letters[from..to]), plain(&letters[to..last.max(to)])]
}

// ---- looking for words ----

#[derive(Default)]
pub struct Finder {
    edit: Edit,
    /// What was looked for the last time.
    asked: String,
    /// The places, and how many letters each of them has.
    pub hits: Vec<Spot>,
    pub length: u32,
    /// The one that was looked at last.
    pub current: Option<usize>,
    task: Option<(u32, Task<Vec<Spot>>)>,
    /// The words are not in the book, but older places are still shown because the last syllable was not finished.
    is_vain: bool,
}

impl Finder {
    /// Forgets the places, but not the words.
    pub fn clear(&mut self) {
        *self = Finder { edit: std::mem::take(&mut self.edit), ..Default::default() };
    }

    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.task.is_some()
    }

    /// Starts looking whenever the words are other ones, and takes what was found.
    fn look(&mut self, book: &Arc<Book>, composing: &str, waker: Waker) {
        let words = format!("{}{composing}", self.edit.text()).trim().to_string();
        if words.is_empty() {
            self.clear();
        } else if words != self.asked {
            let (own, wanted) = (book.clone(), words.clone());
            self.task = Some((words.encode_utf16().count() as u32, Task::start(waker, move || find(&own, &wanted))));
            self.asked = words;
            self.is_vain = false;
        }
        if self.is_vain && composing.is_empty() {
            // The syllable has turned out to be what was looked for already.
            (self.hits, self.current, self.is_vain) = (Vec::new(), None, false);
        }
        let Some((length, found)) = self.task.as_ref().and_then(|(length, task)| Some((*length, task.poll()?))) else { return };
        self.task = None;
        let found = found.unwrap_or_default();
        // A syllable that is not finished yet is hardly ever in the book.
        if !found.is_empty() || composing.is_empty() {
            (self.hits, self.length, self.current) = (found, length, None);
        } else {
            self.is_vain = true;
        }
    }

    /// The first hit from a place on, or the last one before it. After the end it goes on at the beginning.
    pub fn next_from(&self, here: Spot, forward: bool) -> usize {
        if self.hits.is_empty() {
            return 0;
        }
        let before = self.hits.partition_point(|hit| *hit < here);
        let next = if forward { before } else { before + self.hits.len() - 1 };
        next % self.hits.len()
    }

    /// The hit after the one that was looked at last, or before it.
    pub fn step(&self, here: Spot, forward: bool) -> Option<usize> {
        let count = self.hits.len();
        match self.current {
            _ if count == 0 => None,
            Some(at) => Some((at + if forward { 1 } else { count - 1 }) % count),
            None => Some(self.next_from(here, forward)),
        }
    }
}

/// All places where a book has these words. Capitals do not matter, and neither does the kind of spaces and quotes.
fn find(book: &Book, words: &str) -> Vec<Spot> {
    let wanted: Vec<u16> = words.encode_utf16().map(fold).collect();
    let Some((first, rest)) = wanted.split_first() else { return Vec::new() };
    let mut found = Vec::new();
    for (number, chapter) in book.chapters.iter().enumerate() {
        for (start, text) in chapter.blocks.iter().flat_map(|b| b.texts()) {
            let (letters, mut at) = (&text.letters, 0);
            while at + wanted.len() <= letters.len() {
                let is_here = fold(letters[at]) == *first && rest.iter().zip(&letters[at + 1..]).all(|(a, b)| *a == fold(*b));
                if !is_here {
                    at += 1;
                    continue;
                }
                found.push(Spot { chapter: number as u32, at: start + at as u32 });
                if found.len() == MOST {
                    return found;
                }
                at += wanted.len();
            }
        }
    }
    found
}

/// Makes the same out of letters that count as equal.
fn fold(letter: u16) -> u16 {
    match letter {
        // Most of them, so they come first.
        0xAC00..=0xD7A3 | 0x61..=0x7A => letter,
        0x41..=0x5A => letter + 0x20,
        0x09 | 0x0A | 0xA0 | 0x3000 => 0x20,
        0x2018 | 0x2019 => 0x27,
        0x201C | 0x201D => 0x22,
        0..=0x7F => letter,
        _ => {
            let mut lower = char::from_u32(letter as u32).into_iter().flat_map(char::to_lowercase);
            match (lower.next(), lower.next()) {
                (Some(one), None) => u16::try_from(one as u32).unwrap_or(letter),
                _ => letter,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::tests::files;

    fn book(chapters: &[&str]) -> Arc<Book> {
        let names: Vec<String> = (0..chapters.len()).map(|n| format!("{n}.html")).collect();
        let all: Vec<(&str, &[u8])> = names.iter().zip(chapters).map(|(name, body)| (name.as_str(), body.as_bytes())).collect();
        Arc::new(Book::read(&files(&all)).ok().unwrap())
    }

    fn spot(chapter: u32, at: u32) -> Spot {
        Spot { chapter, at }
    }

    #[test]
    fn words_are_found_however_they_are_written() {
        let book = book(&["<p>산에 산이 있다</p><table><tr><td>가</td><td>강산</td></tr></table>", "<p>Mount Dobong</p><p>dobong “산”<br/>끝</p>"]);
        assert_eq!(find(&book, "산"), [spot(0, 0), spot(0, 3), spot(0, 10), spot(1, 20)]);
        assert_eq!(find(&book, "DOBONG"), [spot(1, 6), spot(1, 12)]);
        // Quotes from the keyboard are straight.
        assert_eq!(find(&book, "dobong \"산\""), [spot(1, 12)]);
        assert!(find(&book, "바다").is_empty() && find(&book, "").is_empty());
        // A new line inside of a cell is only a space.
        let lines = self::book(&["<table><tr><td>가</td><td><p>나</p><p>다</p></td></tr></table>"]);
        assert_eq!(find(&lines, "나 다"), [spot(0, 1)]);
        // Words that stay in one line are the same for whoever looks for them, and they are where they always were.
        let bound = self::book(&["<p style='word-break: keep-all'>강산은 <b style='white-space: nowrap'>큰 강산</b>이다</p>"]);
        assert_eq!((find(&bound, "강산"), find(&bound, "큰 강산이다")), (vec![spot(0, 0), spot(0, 6)], vec![spot(0, 4)]));
        assert_eq!(words_at(&bound, spot(0, 6), 2, 9), ["강산은\u{A0}큰\u{A0}", "강산", "이다"]);
        // Every letter belongs to one place only.
        assert_eq!(find(&self::book(&["<p>가가가가가</p>"]), "가가"), [spot(0, 0), spot(0, 2)]);
        assert_eq!(find(&self::book(&[&format!("<p>{}</p>", "가 ".repeat(3000))]), "가").len(), MOST);
    }

    #[test]
    fn hits_come_one_after_the_other() {
        let mut finder = Finder { hits: vec![spot(0, 5), spot(1, 0), spot(1, 9)], ..Default::default() };
        let from = |finder: &Finder, here: Spot| (finder.step(here, true).unwrap(), finder.step(here, false).unwrap());
        assert_eq!(from(&finder, spot(0, 0)), (0, 2));
        assert_eq!(from(&finder, spot(1, 0)), (1, 0));
        assert_eq!(from(&finder, spot(1, 1)), (2, 1));
        assert_eq!(from(&finder, spot(3, 0)), (0, 2));
        // From one that was looked at, the place of the reader does not count.
        finder.current = Some(2);
        assert_eq!(from(&finder, spot(0, 0)), (0, 1));
        assert_eq!(Finder::default().step(spot(0, 0), true), None);
        assert_eq!([true, false].map(|forward| Finder::default().next_from(spot(1, 0), forward)), [0, 0]);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn places_go_away_when_a_syllable_is_finished() {
        let book = book(&["<p>산에 산이 있다</p>"]);
        let mut finder = Finder::default();
        let look = |finder: &mut Finder, text: &str, composing: &str| {
            finder.edit.set(text);
            finder.look(&book, composing, Waker::none());
            while finder.is_busy() {
                std::thread::yield_now();
                finder.look(&book, composing, Waker::none());
            }
            finder.hits.len()
        };
        assert_eq!(look(&mut finder, "", "산"), 2);
        // Nothing has this syllable. While it is being typed, the places from before stay.
        assert_eq!((look(&mut finder, "", "살"), finder.length), (2, 1));
        assert_eq!(look(&mut finder, "", "살"), 2);
        // Now it is finished. The words are the same as before, so nobody looks for them again.
        assert_eq!((look(&mut finder, "살", ""), finder.current), (0, None));
        // With a syllable that leads to something, everything is as usual.
        assert_eq!([look(&mut finder, "", "살"), look(&mut finder, "", "산")], [0, 2]);
        assert_eq!([look(&mut finder, "산", ""), look(&mut finder, "산", "ㅇ"), look(&mut finder, "산", "이")], [2, 2, 1]);
        assert_eq!([look(&mut finder, "산이", ""), look(&mut finder, "산이", "ㅋ"), look(&mut finder, "산이ㅋ", "")], [1, 1, 0]);
    }

    #[test]
    fn lists_show_the_words_around_a_place() {
        let book = book(&["<p>높은 산에 오르니\u{1F600} 바람이 차다</p><hr/>"]);
        let words = |at, length, before| words_at(&book, spot(0, at), length, before).map(|part| part.replace('\u{A0}', " "));
        assert_eq!(words(3, 2, 9), ["높은 ", "산에", " 오르니\u{1F600} 바람이 차다"]);
        // Half of a letter is none.
        assert_eq!(words(13, 1, 4), ["…\u{1F600} 바", "람", "이 차다"]);
        assert_eq!(words(13, 1, 3), ["… 바", "람", "이 차다"]);
        assert_eq!(words_at(&book, spot(7, 0), 1, 1), ["", "", ""]);
        assert_eq!(words_at(&book, spot(0, 900), 1, 1), ["", "", ""]);
    }
}
