//! Puts the pages of a book on the screen, and knows which letter is where.

use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;
use std::sync::Arc;

use windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush;

use dz_engine::lang::tr;
use dz_engine::util;

use crate::epub::{Block, Book, Files, Kind, Run, Text};
use crate::gfx::{Align, Canvas, Color, Rect};
use crate::loader::{Detail, Loader};
use crate::pages::{cell_place, columns, in_cells, Form, Page, Piece, ROW_PADDING};
use crate::styles;
use crate::theme::{Theme, SMALL};
use crate::typeset::{is_from_right, Manner, Setting, MIDDLE};
use crate::window::Waker;

/// Paragraphs are only kept for as long as somebody may come back to them.
const MOST: usize = 400;
/// Stands for what is in front of an item in a list, instead of the number of a cell.
const MARKER: u32 = u32::MAX;
/// The room for that, in ems.
const MARKER_WIDTH: f32 = 5.0;

/// Chapter, block and cell.
type Place = (usize, usize, u32);

/// Letters on a ground of another color, by their places in the chapter.
#[derive(Clone, Copy)]
pub struct Lit {
    pub from: u32,
    pub to: u32,
    pub color: Color,
}

pub struct Printer {
    book: Arc<Book>,
    pictures: Loader,
    /// For pictures that fill the window. All others are asked for in exactly the size that they have on their page.
    whole: Detail,
    /// Pixels on the screen for each unit of length.
    scale: f32,
    /// What the paragraphs were set for: the form, the graphics device and the color of links.
    state: Option<(Form, u64, Color)>,
    links: Option<ID2D1SolidColorBrush>,
    /// With the number of the drawing that has needed it last.
    settings: HashMap<Place, (u64, Option<Rc<Set>>)>,
    drawings: u64,
}

struct Set {
    setting: Setting,
    lines: u32,
}

/// A text on a page.
struct Placed<'a> {
    /// Where it begins in the chapter.
    at: u32,
    text: &'a Text,
    set: Rc<Set>,
    /// The upper left corner of its first line, which may belong to an earlier page.
    corner: (f32, f32),
    width: f32,
}

/// How many bytes pictures may take up that cannot be seen at the moment, if this much memory is free. Without a graphics
/// card of its own, a computer keeps them in there as well.
fn room_for_pictures(free: u64) -> usize {
    (free / 16).clamp(64 << 20, 256 << 20) as usize
}

/// Forgets what has not been needed for the longest time, until about `keep` are left. What was needed at the same time
/// stays or goes together.
fn thin_out<K: Eq + Hash, V>(known: &mut HashMap<K, (u64, V)>, keep: usize) {
    if keep == 0 || known.len() <= keep {
        return;
    }
    let mut ages: Vec<u64> = known.values().map(|(used, _)| *used).collect();
    let first = ages.len() - keep;
    let oldest = *ages.select_nth_unstable(first).1;
    known.retain(|_, (used, _)| *used >= oldest);
}

impl Printer {
    pub fn new(book: Arc<Book>, files: Arc<Files>, waker: Waker) -> Printer {
        let pictures = Loader::new(files, 2, room_for_pictures(util::memory().1), waker);
        Printer { book, pictures, whole: Detail::Full, scale: 1.0, state: None, links: None, settings: HashMap::new(), drawings: 0 }
    }

    /// To be called once per frame before anything is drawn.
    pub fn update(&mut self, c: &Canvas, (width, height): (u32, u32)) {
        self.pictures.update(c);
        self.whole = Detail::Fit(width, height);
        self.scale = c.scale;
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        self.pictures.is_loading()
    }

    fn prepare(&mut self, c: &Canvas, form: &Form, links: Color) {
        let state = Some((*form, c.generation(), links));
        if self.state != state {
            self.settings.clear();
            self.links = c.brush(links);
            self.state = state;
        } else if self.settings.len() > MOST {
            // Setting everything anew at once would make turning the page stutter.
            thin_out(&mut self.settings, MOST * 3 / 4);
        }
        self.drawings += 1;
    }

    fn set(&mut self, key: Place, text: &Text, width: f32, manner: &Manner) -> Option<Rc<Set>> {
        let (links, fonts) = (self.links.as_ref(), &self.book.fonts);
        let set = || {
            let setting = Setting::new(text, width, manner, fonts, links).ok()?;
            Some(Rc::new(Set { lines: setting.lines().len() as u32, setting }))
        };
        let (used, set) = self.settings.entry(key).or_insert_with(|| (0, set()));
        *used = self.drawings;
        set.clone()
    }

    /// The texts of a piece. `corner` is the upper left corner of the page.
    fn texts<'a>(&mut self, chapter: usize, block: &'a Block, piece: &Piece, corner: (f32, f32)) -> Vec<Placed<'a>> {
        let Some((Form { manner, .. }, ..)) = self.state else { return Vec::new() };
        let em = manner.em;
        let (x, y) = (corner.0 + piece.rect.x, corner.1 + piece.rect.y);
        // Only cells do not have the whole width.
        let (places, padding, manner) = match &block.kind {
            Kind::Row(row) => {
                let columns = columns(row, piece.rect.w, em);
                let places = row.cells.iter().map(|cell| cell_place(&columns, cell.column, cell.span, em)).collect();
                (places, ROW_PADDING * em, in_cells(&manner))
            }
            _ => (vec![(0.0, piece.rect.w)], 0.0, manner),
        };
        let mut found = Vec::new();
        for (number, ((at, text), (left, width))) in block.texts().zip(places).enumerate() {
            if text.letters.is_empty() {
                continue;
            }
            if let Some(set) = self.set((chapter, piece.block, number as u32), text, width, &manner) {
                let corner = (x + left, y + padding - piece.first as f32 * set.setting.line);
                found.push(Placed { at, text, set, corner, width });
            }
        }
        found
    }

    /// Draws a page with its upper left corner at `corner`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, c: &Canvas, t: &Theme, form: &Form, chapter: usize, page: &Page, corner: (f32, f32), lit: &[Lit]) {
        self.prepare(c, form, t.accent);
        let book = self.book.clone();
        let em = form.manner.em;
        for piece in &page.pieces {
            let block = &book.chapters[chapter].blocks[piece.block];
            let rect = piece.rect.moved(corner.0, corner.1);
            match &block.kind {
                Kind::Picture(picture) => self.exact_picture(c, t, picture.file, rect),
                Kind::Rule => {
                    let width = (rect.w * 0.4).min(12.0 * em);
                    c.fill(c.snapped(Rect::new(rect.cx() - width / 2.0, rect.cy(), width, 1.0)), 0.0, t.text.fade(0.35));
                }
                kind => {
                    if let Kind::Row(row) = kind {
                        let line = |y: f32| c.fill(c.snapped(Rect::new(rect.x, y, rect.w, 1.0)), 0.0, t.text.fade(0.22));
                        if row.is_first && piece.first == 0 {
                            line(rect.y);
                        }
                        line(rect.bottom());
                    }
                    for placed in self.texts(chapter, block, piece, corner) {
                        self.text(c, t, (chapter, piece), &placed, lit);
                    }
                }
            }
        }
    }

    fn text(&mut self, c: &Canvas, t: &Theme, (chapter, piece): (usize, &Piece), placed: &Placed, lit: &[Lit]) {
        let Some((Form { manner, .. }, ..)) = self.state else { return };
        let Placed { at, text, set, width, .. } = placed;
        let (line, em) = (set.setting.line, manner.em);
        // Everything below is measured from where the letters really are.
        let corner = (c.snap(placed.corner.0), c.snap(placed.corner.1));
        let is_part = piece.first > 0 || piece.lines < set.lines;
        if is_part {
            // The rest is on other pages. Beside the lines there may be more, like the marks of a list.
            let side = MARKER_WIDTH * em;
            c.push_clip(Rect::new(corner.0 - side, corner.1 + piece.first as f32 * line, width + 2.0 * side, piece.lines as f32 * line));
        }
        for part in lit {
            let (from, to) = (part.from.max(*at), part.to.min(at + text.letters.len() as u32));
            if from < to {
                let height = line.min(text.size * em * 1.5);
                for (left, top, width) in set.setting.places(from - at, to - at) {
                    let ground = Rect::new(corner.0 + left, corner.1 + top + (line - height) / 2.0, width, height);
                    c.fill(c.snapped(ground), 2.0, part.color);
                }
            }
        }
        set.setting.draw(c, corner, t.text);
        if !text.marker.is_empty() && piece.first == 0 {
            let room = MARKER_WIDTH * em;
            let (align, x) = match is_from_right(&text.letters) {
                true => (styles::Align::Normal, corner.0 + width + 0.5 * em),
                false => (styles::Align::Right, corner.0 - 0.5 * em - room),
            };
            // Always in the usual font. The book has not written it, and its own font may show something else for numbers.
            let marker = Text { letters: text.marker.encode_utf16().collect(), size: text.size, align, ..Text::EMPTY };
            if let Some(set) = self.set((chapter, piece.block, MARKER), &marker, room, &manner) {
                set.setting.draw(c, (x, corner.1), t.text);
            }
        }
        for (at, picture) in &text.pictures {
            if let Some((left, top, _)) = set.setting.places(*at, at + 1).first() {
                let [w, h, up] = picture.small_size(text.size).map(|length| length * em);
                let stands = corner.1 + top + line / 2.0 + text.size * em * MIDDLE;
                self.exact_picture(c, t, picture.file, Rect::new(corner.0 + left, stands - up, w, h));
            }
        }
        if is_part {
            c.pop_clip();
        }
        // This reaches a little beyond the lines of the page, and what belongs to the line after them must not.
        set.setting.draw_above(c, corner, t.text, piece.first..piece.first + piece.lines);
    }

    /// The size of a picture in pixels, if it fills this much of a page.
    fn pixels(&self, (width, height): (f32, f32)) -> (u32, u32) {
        let pixels = |length: f32| (length * self.scale).round().max(1.0) as u32;
        (pixels(width), pixels(height))
    }

    fn exact_picture(&mut self, c: &Canvas, t: &Theme, file: u32, rect: Rect) {
        let (w, h) = self.pixels((rect.w, rect.h));
        self.picture(c, t, (file, Detail::Fit(w, h)), Rect::new(rect.x, rect.y, w as f32 / self.scale, h as f32 / self.scale));
    }

    fn picture(&mut self, c: &Canvas, t: &Theme, (file, detail): (u32, Detail), rect: Rect) {
        let rect = c.snapped(rect);
        let picture = match self.pictures.get((file, detail)) {
            // While the pages change, the one from before is better than nothing.
            Ok(None) => Ok(self.pictures.best(file)),
            found => found,
        };
        match picture {
            // It belongs to the letters around it, and nobody could see black on dark paper.
            Ok(Some(picture)) if picture.is_ink => picture.stamp(c, rect, t.text),
            Ok(Some(picture)) => {
                if t.dark {
                    // Drawings are often black on nothing at all.
                    c.fill(rect, 0.0, Color::hex(0xE4E6E3));
                }
                picture.draw(c, rect, 0.0, f32::INFINITY);
            }
            Ok(None) => c.fill(rect, 0.0, t.text.fade(0.03)),
            Err(()) => {
                c.fill(rect, 0.0, t.text.fade(0.05));
                if rect.w > 130.0 {
                    c.text(rect, tr("볼 수 없는 그림입니다", "This image cannot be shown"), SMALL, Align::Center, t.dim);
                }
            }
        }
    }

    /// Draws a picture that has a page of its own as large as possible, but not many times larger than it is.
    pub fn plate(&mut self, c: &Canvas, t: &Theme, page: &Page, file: u32, area: Rect) {
        const LARGEST: f32 = 3.0;
        // Its place on the page has the right proportions already.
        let Some(place) = page.pieces.first().map(|p| p.rect).filter(|r| r.w > 0.0 && r.h > 0.0) else { return };
        let mut by = (area.w / place.w).min(area.h / place.h);
        if let Ok(Some(picture)) = self.pictures.get((file, self.whole)) {
            by = by.min(picture.width as f32 * LARGEST / place.w);
        }
        self.picture(c, t, (file, self.whole), area.center(place.w * by, place.h * by));
    }

    /// Says which pictures are needed, those on the most important page first.
    pub fn want<'a>(&self, em: f32, pages: impl Iterator<Item = (usize, &'a Page)>) {
        let exact = |file: u32, size: (f32, f32)| {
            let (w, h) = self.pixels(size);
            (file, Detail::Fit(w, h))
        };
        let mut wanted = Vec::new();
        for (chapter, page) in pages {
            let chapter = &self.book.chapters[chapter];
            if let Some(picture) = chapter.plate() {
                wanted.push((picture.file, self.whole));
                continue;
            }
            for piece in &page.pieces {
                let block = &chapter.blocks[piece.block];
                if let Kind::Picture(picture) = &block.kind {
                    wanted.push(exact(picture.file, (piece.rect.w, piece.rect.h)));
                }
                for (_, text) in block.texts() {
                    for (_, picture) in &text.pictures {
                        let [w, h, _] = picture.small_size(text.size).map(|length| length * em);
                        wanted.push(exact(picture.file, (w, h)));
                    }
                }
            }
        }
        self.pictures.want(wanted.into_iter());
    }

    /// The letter under a point, and the run that it belongs to. Counts from the beginning of the chapter.
    pub fn letter_at(&mut self, chapter: usize, page: &Page, corner: (f32, f32), point: (f32, f32)) -> Option<(u32, Option<Run>)> {
        let book = self.book.clone();
        let piece = page.pieces.iter().find(|p| p.rect.moved(corner.0, corner.1).contains(point))?;
        let texts = self.texts(chapter, &book.chapters[chapter].blocks[piece.block], piece, corner);
        texts.iter().find_map(|placed| {
            let at = placed.set.setting.letter_at((point.0 - placed.corner.0, point.1 - placed.corner.1))?;
            let run = placed.text.runs.iter().find(|r| (r.from..r.to).contains(&at)).copied();
            Some((placed.at + at, run))
        })
    }

    /// The gap between two letters that is closest to a point on or beside the page.
    pub fn gap_at(&mut self, chapter: usize, page: &Page, corner: (f32, f32), point: (f32, f32)) -> Option<u32> {
        let book = self.book.clone();
        let blocks = &book.chapters[chapter].blocks;
        let place = |piece: &Piece| piece.rect.moved(corner.0, corner.1);
        let above = |piece: &&Piece| (place(piece).y - point.1).max(point.1 - place(piece).bottom()).max(0.0);
        let written = page.pieces.iter().filter(|p| blocks[p.block].texts().any(|(_, text)| !text.letters.is_empty()));
        let piece = written.min_by(|a, b| above(a).total_cmp(&above(b)))?;
        // Of the lines that are on other pages, none can be meant.
        let area = place(piece);
        let y = point.1.clamp(area.y + 1.0, (area.bottom() - 1.0).max(area.y + 1.0));
        let texts = self.texts(chapter, &blocks[piece.block], piece, corner);
        let beside = |p: &&Placed| (p.corner.0 - point.0).max(point.0 - p.corner.0 - p.width).max(0.0);
        let placed = texts.iter().min_by(|a, b| beside(a).total_cmp(&beside(b)))?;
        Some(placed.at + placed.set.setting.gap_at((point.0 - placed.corner.0, y - placed.corner.1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_leave_memory_to_others() {
        const GB: u64 = 1 << 30;
        assert_eq!([0, GB, 2 * GB, 4 * GB, 64 * GB].map(|free| room_for_pictures(free) >> 20), [64, 64, 128, 256, 256]);
    }

    #[test]
    fn only_the_oldest_are_forgotten() {
        // Ten in every drawing.
        let mut known: HashMap<u32, (u64, ())> = (0..100).map(|n| (n, (n as u64 / 10, ()))).collect();
        thin_out(&mut known, 100);
        assert_eq!(known.len(), 100);
        thin_out(&mut known, 75);
        // All or none of the same drawing.
        assert!(known.len() == 80 && (20..100).all(|n| known.contains_key(&n)));
        // Whatever is on the page right now stays, even if that is a lot.
        known.values_mut().for_each(|(used, _)| *used = 50);
        thin_out(&mut known, 10);
        assert_eq!(known.len(), 80);
    }
}
