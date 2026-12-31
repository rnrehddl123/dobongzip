//! Dividing the chapters of a book into pages. Threads of their own do that, because a whole book takes a moment.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use dz_engine::streams::lock;
use dz_engine::util;

use crate::decode::{self, ImagingThread};
use crate::epub::{Block, Book, BookFonts, Chapter, Files, Kind, Picture, Row, Text};
use crate::gfx::Rect;
use crate::loader::Detail;
use crate::styles::{Align, Extent, PIXELS};
use crate::typeset::{Manner, Setting};
use crate::task::spawn;
use crate::window::Waker;

/// How a book is to be set. Every change means dividing it anew.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Form {
    pub manner: Manner,
    /// The part of a page that the text fills.
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    /// Where it begins in the chapter.
    pub at: u32,
    pub pieces: Vec<Piece>,
}

/// A block on a page, or a part of one.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub block: usize,
    /// Starts at the upper left corner of the text. For letters, it is as wide as the lines may be.
    pub rect: Rect,
    /// The first line that is on this page, and how many there are.
    pub first: u32,
    pub lines: u32,
}

/// The page on which a place in the chapter is.
pub fn page_at(pages: &[Page], at: u32) -> usize {
    pages.partition_point(|p| p.at <= at).saturating_sub(1)
}

/// In pixels.
type Size = Option<(f32, f32)>;

/// Empty space inside of a row, above and below the text, in ems.
pub const ROW_PADDING: f32 = 0.4;
/// Between two columns.
const COLUMN_GAP: f32 = 1.2;
/// Around pictures, even if the book does not ask for it.
const PICTURE_GAP: f32 = 0.7;
/// How small a picture may get, compared to what it is meant to be, before it goes to the next page.
const LEAST: f32 = 0.6;

/// Between two straight edges, the words in narrow columns would be torn apart.
pub fn in_cells(manner: &Manner) -> Manner {
    Manner { justified: false, ..*manner }
}

/// Divides a chapter. `fonts` are those of the book, and `size_of` knows the sizes of the pictures.
pub fn divide(chapter: &Chapter, form: &Form, fonts: &BookFonts, size_of: &mut dyn FnMut(u32) -> Size) -> Vec<Page> {
    let em = form.manner.em;
    let mut sheet = Sheet { form, pages: Vec::new(), page: Page::default(), y: 0.0 };
    if let Some(picture) = chapter.plate() {
        // A page of its own is there to be filled.
        if let Some(size) = size_of(picture.file) {
            let (w, h) = fitted(size, (form.width, form.height));
            sheet.put(0, 0, Rect::new((form.width - w) / 2.0, (form.height - h) / 2.0, w, h), 0, 1);
        }
        return sheet.finish();
    }
    // What the last block wants to have below.
    let mut below = 0.0f32;
    for (i, block) in chapter.blocks.iter().enumerate() {
        if block.breaks {
            sheet.turn();
        }
        // At the top of a page there is no need for a space, except where something begins.
        let begins = sheet.pages.is_empty() || block.breaks;
        let mut gap = if sheet.is_empty() && !begins { 0.0 } else { (block.above * em).max(below).min(form.height * 0.4) };
        if !sheet.is_empty() && block.keep && sheet.y + gap + needed(&chapter.blocks[i..], form, fonts, size_of) > form.height {
            sheet.turn();
            gap = 0.0;
        }
        below = 0.0;
        let (left, width) = sides(block, form);
        match &block.kind {
            Kind::Text(text) => {
                let Ok(setting) = Setting::new(text, width, &form.manner, fonts, None) else { continue };
                let counts = setting.lines();
                sheet.put_lines(i, block.at, &counts, setting.line, gap, (left, width));
            }
            Kind::Picture(picture) => {
                let Some(natural) = size_of(picture.file) else { continue };
                if !sheet.is_empty() {
                    gap = gap.max(PICTURE_GAP * em);
                }
                let (w, h) = extent(picture, natural, width, form);
                let words = words_below(chapter.blocks.get(i + 1), form, fonts);
                let mut room = form.height - sheet.y - gap - words;
                if h > room && room < h * LEAST && !sheet.is_empty() {
                    sheet.turn();
                    gap = 0.0;
                    room = form.height - words;
                }
                // Rather a little smaller than an empty half of a page.
                let by = (room.max(1.0) / h).min(1.0);
                sheet.put(i, block.at, Rect::new(left + (width - w * by) / 2.0, sheet.y + gap, w * by, h * by), 0, 1);
                below = PICTURE_GAP * em;
            }
            Kind::Rule => {
                if sheet.y + gap + em > form.height {
                    sheet.turn();
                    gap = 0.0;
                }
                sheet.put(i, block.at, Rect::new(left, sheet.y + gap, width, em), 0, 1);
            }
            Kind::Row(row) => {
                let (starts, line) = lines_in(row, width, form, fonts);
                let lines = starts.len() as u32;
                let padding = 2.0 * ROW_PADDING * em;
                if room_for_row((lines, line), form) > form.height - sheet.y - gap && !sheet.is_empty() {
                    sheet.turn();
                    gap = 0.0;
                }
                let (mut first, mut at, end) = (0, block.at, block.at + block.length());
                while first < lines {
                    // Every page needs a place of its own, or nobody could turn to it. Later lines have later places.
                    at = (block.at + starts[first as usize]).clamp(at, end - 1);
                    // Only such rows are torn apart.
                    let most = (((form.height - sheet.y - gap - padding) / line + 0.01) as u32).max(1);
                    // There are never more lines than letters, but if there were, the last page would have to hold them.
                    let here = if at + 1 < end { most.min(lines - first) } else { lines - first };
                    sheet.put(i, at, Rect::new(left, sheet.y + gap, width, here as f32 * line + padding), first, here);
                    first += here;
                    at += 1;
                    gap = 0.0;
                    if first < lines {
                        sheet.turn();
                    }
                }
            }
        }
    }
    sheet.finish()
}

/// The page in progress.
struct Sheet<'a> {
    form: &'a Form,
    pages: Vec<Page>,
    page: Page,
    /// Where the next block would begin.
    y: f32,
}

impl Sheet<'_> {
    fn is_empty(&self) -> bool {
        self.page.pieces.is_empty()
    }

    /// Goes on with the next page, if there is anything on this one.
    fn turn(&mut self) {
        if !self.is_empty() {
            self.pages.push(std::mem::take(&mut self.page));
            self.y = 0.0;
        }
    }

    fn put(&mut self, block: usize, at: u32, rect: Rect, first: u32, lines: u32) {
        if self.is_empty() {
            self.page.at = at;
        }
        self.page.pieces.push(Piece { block, rect, first, lines });
        self.y = rect.bottom();
    }

    /// Puts as many lines on this page as there is room for, and the others on the next ones.
    fn put_lines(&mut self, block: usize, mut at: u32, counts: &[u32], line: f32, mut gap: f32, (left, width): (f32, f32)) {
        let mut first = 0;
        while first < counts.len() {
            let room = ((self.form.height - self.y - gap) / line + 0.01).max(0.0) as usize;
            if room == 0 && !self.is_empty() {
                self.turn();
                gap = 0.0;
                continue;
            }
            let rest = counts.len() - first;
            // On a page without any room, a line has to do with what there is.
            let mut here = room.clamp(1, rest);
            // Neither the first line of a paragraph nor the last one is left alone.
            let keeps_one = rest - here == 1 && here > 1;
            here -= keeps_one as usize;
            if first == 0 && here == 1 && rest > 1 && !self.is_empty() {
                self.turn();
                gap = 0.0;
                continue;
            }
            let rect = Rect::new(left, self.y + gap, width, here as f32 * line);
            self.put(block, at, rect, first as u32, here as u32);
            at += counts[first..first + here].iter().sum::<u32>();
            first += here;
            gap = 0.0;
            if keeps_one {
                self.turn();
            }
        }
    }

    fn finish(mut self) -> Vec<Page> {
        self.turn();
        self.pages
    }
}

/// The room that headings need together with the beginning of what follows.
fn needed(blocks: &[Block], form: &Form, fonts: &BookFonts, size_of: &mut dyn FnMut(u32) -> Size) -> f32 {
    let em = form.manner.em;
    let mut height = 0.0;
    for (i, block) in blocks.iter().take(4).enumerate() {
        if i > 0 {
            if block.breaks {
                // Nothing follows on this page anyway.
                break;
            }
            height += block.above * em;
        }
        let width = sides(block, form).1;
        match &block.kind {
            Kind::Text(text) => {
                let lines = lines_of(block, text, form, fonts);
                // Of three lines, none can go to another page without leaving one alone.
                height += form.manner.line_of(text) * if block.keep || lines <= 3 { lines } else { 2 } as f32;
                if block.keep {
                    continue;
                }
            }
            Kind::Picture(picture) => {
                let Some(natural) = size_of(picture.file) else { continue };
                let gap = (PICTURE_GAP - block.above).max(0.0) * em;
                height += gap + extent(picture, natural, width, form).1 * LEAST + words_below(blocks.get(i + 1), form, fonts);
            }
            Kind::Rule => height += em,
            Kind::Row(row) => {
                let (starts, line) = lines_in(row, width, form, fonts);
                height += room_for_row((starts.len() as u32, line), form);
            }
        }
        break;
    }
    height
}

fn lines_of(block: &Block, text: &Text, form: &Form, fonts: &BookFonts) -> usize {
    Setting::new(text, sides(block, form).1, &form.manner, fonts, None).map_or(1, |s| s.lines().len())
}

/// The room for a few words that belong to the picture above them.
fn words_below(block: Option<&Block>, form: &Form, fonts: &BookFonts) -> f32 {
    const LONGEST: usize = 120;
    let Some(block) = block.filter(|b| !b.breaks && !b.keep) else { return 0.0 };
    match &block.kind {
        Kind::Text(text) if text.letters.len() <= LONGEST && (text.size < 1.0 || text.align == Align::Center) => {
            let gap = block.above.max(PICTURE_GAP) * form.manner.em;
            (gap + lines_of(block, text, form, fonts) as f32 * form.manner.line_of(text)).min(form.height * 0.3)
        }
        _ => 0.0,
    }
}

/// Left edge and width of a block. Whatever the book asks for, there has to be some room for the text.
fn sides(block: &Block, form: &Form) -> (f32, f32) {
    let (left, right) = (block.left * form.manner.em, block.right * form.manner.em);
    let by = (form.width * 0.5 / (left + right).max(1.0)).min(1.0);
    (left * by, form.width - (left + right) * by)
}

/// As large as possible.
fn fitted((width, height): (f32, f32), (most_w, most_h): (f32, f32)) -> (f32, f32) {
    let by = (most_w / width).min(most_h / height);
    (width * by, height * by)
}

/// How large a picture is on a page. Its proportions stay, whatever the book says.
fn extent(picture: &Picture, natural: (f32, f32), width: f32, form: &Form) -> (f32, f32) {
    let em = form.manner.em;
    let (w, h) = (natural.0 / PIXELS * em, natural.1 / PIXELS * em);
    let wanted = |extent: Option<Extent>, all: f32| {
        extent.map(|e| match e {
            Extent::Ems(n) => n * em,
            Extent::Part(n) => n * all,
        })
    };
    let across = wanted(picture.width, width).map(|wanted| wanted / w);
    let down = wanted(picture.height, form.height).map(|wanted| wanted / h);
    let by = match (across, down) {
        (Some(a), Some(b)) => a.min(b),
        (a, b) => a.or(b).unwrap_or(1.0),
    };
    let by = by.min(width / w).min(form.height / h);
    ((w * by).max(1.0), (h * by).max(1.0))
}

// ---- tables ----

/// Left edges and widths of the columns of a table.
pub fn columns(row: &Row, width: f32, em: f32) -> Vec<(f32, f32)> {
    let wishes: Vec<f32> = row.widths.iter().map(|w| (w + COLUMN_GAP) * em).collect();
    let mut given: Vec<Option<f32>> = vec![None; wishes.len()];
    let mut rest = width;
    // Whoever wants less than the others get has it. The others share what is left.
    loop {
        let waiting = given.iter().filter(|g| g.is_none()).count();
        if waiting == 0 {
            break;
        }
        let share = rest / waiting as f32;
        let mut is_settled = true;
        for (given, wish) in given.iter_mut().zip(&wishes).filter(|(given, wish)| given.is_none() && **wish <= share) {
            *given = Some(*wish);
            rest -= wish;
            is_settled = false;
        }
        if is_settled {
            given.iter_mut().filter(|g| g.is_none()).for_each(|g| *g = Some(share));
        }
    }
    let mut end = 0.0;
    let place = |w: f32| {
        end += w;
        (end - w, w)
    };
    given.into_iter().flatten().map(place).collect()
}

/// Where the lines of a row begin, counted in letters from its beginning, and how high they are. The cell with the most
/// lines decides.
fn lines_in(row: &Row, width: f32, form: &Form, fonts: &BookFonts) -> (Vec<u32>, f32) {
    let columns = columns(row, width, form.manner.em);
    let (mut starts, mut line, mut before) = (vec![0], form.manner.line(1.0), 0);
    for cell in row.cells.iter().filter(|c| !c.text.letters.is_empty()) {
        let (_, width) = cell_place(&columns, cell.column, cell.span, form.manner.em);
        if let Ok(setting) = Setting::new(&cell.text, width, &in_cells(&form.manner), fonts, None) {
            let counts = setting.lines();
            if counts.len() > starts.len() {
                let mut at = before;
                let start = |count: &u32| {
                    at += count;
                    at - count
                };
                starts = counts.iter().map(start).collect();
                // The cells before this one begin there as well.
                starts[0] = 0;
            }
            line = line.max(setting.line);
        }
        before += cell.text.letters.len() as u32;
    }
    (starts, line)
}

/// The room that a row needs to begin on a page. If it is higher than all pages, it can just as well begin anywhere.
fn room_for_row((lines, line): (u32, f32), form: &Form) -> f32 {
    let height = |lines: u32| lines as f32 * line + 2.0 * ROW_PADDING * form.manner.em;
    if height(lines) > form.height { height(4) } else { height(lines) }
}

/// Left edge and width of the text in a cell.
pub fn cell_place(columns: &[(f32, f32)], column: usize, span: usize, em: f32) -> (f32, f32) {
    let end = columns.len().min(column + span);
    let cells = &columns[column.min(end)..end];
    let width: f32 = cells.iter().map(|(_, w)| w).sum();
    let gap = COLUMN_GAP * em;
    (cells.first().map_or(0.0, |(x, _)| *x) + gap / 2.0, (width - gap).max(em))
}

// ---- in the background ----

/// Divides a whole book, and does it again whenever the form changes.
pub struct Press(Arc<Shared>);

struct Shared {
    book: Arc<Book>,
    files: Arc<Files>,
    order: Mutex<Order>,
    changed: Condvar,
    finished: Mutex<Vec<Finished>>,
    arrived: Condvar,
    waker: Waker,
}

#[derive(Default)]
struct Order {
    /// Counts the changes of the form.
    number: u64,
    form: Option<Form>,
    /// Where the reader is. The chapters around are done first.
    chapter: usize,
    /// The chapters that nobody has begun with, and how many are being divided.
    waiting: Vec<usize>,
    busy: usize,
    closed: bool,
}

impl Order {
    /// How long a chapter can wait. Rather the next one than the one before.
    fn distance(&self, chapter: usize) -> usize {
        if chapter >= self.chapter { (chapter - self.chapter) * 2 } else { (self.chapter - chapter) * 2 + 1 }
    }
}

/// The pages of a chapter.
#[derive(Clone)]
pub struct Finished {
    /// Which form it was, counted from 1.
    pub number: u64,
    pub form: Form,
    pub chapter: usize,
    pub pages: Arc<Vec<Page>>,
}

impl Press {
    pub fn start(book: Arc<Book>, files: Arc<Files>, waker: Waker) -> Press {
        let (order, finished) = (Mutex::default(), Mutex::default());
        // One thread is fast enough for most books. Some have more letters than others have in a hundred volumes.
        let letters: u64 = book.chapters.iter().map(|c| c.length as u64).sum();
        let threads = (letters / 250_000 + 1).min(util::cpu_count() as u64 / 2).clamp(1, 4);
        let shared = Arc::new(Shared { book, files, order, changed: Condvar::new(), finished, arrived: Condvar::new(), waker });
        for _ in 0..threads {
            let own = shared.clone();
            spawn(move || {
                let _imaging = ImagingThread::new();
                own.work();
            });
        }
        Press(shared)
    }

    pub fn order(&self, form: Form, chapter: usize) {
        let mut order = lock(&self.0.order);
        if order.form != Some(form) {
            order.form = Some(form);
            order.number += 1;
            order.waiting = (0..self.0.book.chapters.len()).collect();
        }
        order.chapter = chapter;
        self.0.changed.notify_all();
    }

    /// Everything that was finished since the last time.
    pub fn poll(&self) -> Vec<Finished> {
        std::mem::take(&mut *lock(&self.0.finished))
    }

    /// The same, but waits a moment for the pages of this chapter.
    pub fn wait(&self, form: &Form, chapter: usize, patience: Duration) -> Vec<Finished> {
        let is_missing = |list: &mut Vec<Finished>| !list.iter().any(|f| f.chapter == chapter && f.form == *form);
        let waited = self.0.arrived.wait_timeout_while(lock(&self.0.finished), patience, is_missing);
        std::mem::take(&mut *waited.unwrap_or_else(|e| e.into_inner()).0)
    }
}

impl Drop for Press {
    fn drop(&mut self) {
        lock(&self.0.order).closed = true;
        self.0.changed.notify_all();
    }
}

impl Shared {
    fn work(&self) {
        let mut sizes: HashMap<u32, Size> = HashMap::new();
        let mut size_of = |file: u32| *sizes.entry(file).or_insert_with(|| self.size_of(file));
        while let Some((number, form, chapter)) = self.next() {
            // A chapter that breaks something must not take the others down with it.
            let work = || divide(&self.book.chapters[chapter], &form, &self.book.fonts, &mut size_of);
            let pages = Arc::new(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_default());
            lock(&self.finished).push(Finished { number, form, chapter, pages });
            self.arrived.notify_all();
            let is_awaited = {
                let mut order = lock(&self.order);
                order.busy -= 1;
                // Nobody looks at the others until all of them are there, and then they can be counted.
                order.distance(chapter) < 6 || order.waiting.is_empty() && order.busy == 0
            };
            if is_awaited {
                self.waker.wake();
            }
        }
    }

    /// Waits for something to do: the chapter that is needed most. `None` when the book is closed.
    fn next(&self) -> Option<(u64, Form, usize)> {
        let nothing = |order: &mut Order| !order.closed && order.waiting.is_empty();
        let mut order = self.changed.wait_while(lock(&self.order), nothing).unwrap_or_else(|e| e.into_inner());
        let form = order.form.filter(|_| !order.closed)?;
        let next = (0..order.waiting.len()).min_by_key(|i| order.distance(order.waiting[*i]))?;
        order.busy += 1;
        Some((order.number, form, order.waiting.swap_remove(next)))
    }

    fn size_of(&self, file: u32) -> Size {
        let decoded = || decode::decode(&self.files.read(file)?, Detail::Thumb(16)).ok();
        self.files.size_of(file).or_else(|| decoded().map(|d| (d.width as f32, d.height as f32)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::tests::files;

    const MANNER: Manner = Manner { serif: false, use_book_font: false, em: 20.0, spacing: 1.7, justified: true, locale: "ko-kr", scale: 1.0 };
    const FORM: Form = Form { manner: MANNER, width: 400.0, height: 600.0 };

    fn book(body: &str) -> Book {
        Book::read(&files(&[("a.html", body.as_bytes()), ("a.png", b"a"), ("b.png", b"b")])).ok().unwrap()
    }

    /// `a.png` is flat, `b.png` is high.
    fn divided(body: &str) -> (Book, Vec<Page>) {
        let book = book(body);
        let pages = divide(&book.chapters[0], &FORM, &book.fonts, &mut |file| Some(if file == 1 { (320.0, 80.0) } else { (400.0, 800.0) }));
        for page in &pages {
            let mut y = 0.0;
            for piece in &page.pieces {
                assert!(piece.rect.y >= y - 0.01 && piece.rect.bottom() <= FORM.height + 0.01, "{piece:?}");
                assert!(piece.rect.x >= 0.0 && piece.rect.right() <= FORM.width + 0.01, "{piece:?}");
                y = piece.rect.bottom();
            }
        }
        (book, pages)
    }

    #[test]
    fn no_line_is_lost_between_pages() {
        let (book, pages) = divided(&format!("<h1>제목</h1>{}", format!("<p>{}</p>", "산에 오르니 바람이 차다. ".repeat(40)).repeat(9)));
        assert!(pages.len() > 5);
        let mut next = (0, 0);
        for page in &pages {
            assert!(page.pieces.len() > 1 || page.pieces[0].lines > 10);
            for piece in &page.pieces {
                assert_eq!((piece.block, piece.first), next);
                let text = book.chapters[0].blocks[piece.block].texts().next().unwrap().1;
                let all = Setting::new(text, FORM.width, &MANNER, &book.fonts, None).unwrap().lines();
                if piece.first == 0 && page.pieces[0] == *piece {
                    assert_eq!(page.at, book.chapters[0].blocks[piece.block].at);
                }
                let end = piece.first + piece.lines;
                next = if end as usize == all.len() { (piece.block + 1, 0) } else { (piece.block, end) };
            }
        }
        assert_eq!(next, (10, 0));
        assert!(pages.is_sorted_by(|a, b| a.at < b.at));
        // Every place is on the page that begins before it.
        assert_eq!((page_at(&pages, 0), page_at(&pages, pages[2].at), page_at(&pages, pages[3].at - 1), page_at(&pages, u32::MAX)), (0, 2, 2, pages.len() - 1));
        assert_eq!(page_at(&[], 5), 0);
        crate::gfx::shutdown();
    }

    #[test]
    fn headings_stay_with_their_text() {
        // Seventeen lines fit on a page. Whatever is above, the heading never comes last.
        for above in 10..20 {
            let (_, pages) = divided(&format!("{}<h2 style='margin: 0'>제목</h2><p style='margin: 0'>{}</p>", "<p style='margin: 0'>줄</p>".repeat(above), "글 ".repeat(200)));
            let page = pages.iter().find(|p| p.pieces.iter().any(|p| p.block == above)).unwrap();
            assert!(page.pieces.last().unwrap().block > above && page.pieces.last().unwrap().lines >= 2, "{above}");
        }
        // It does not matter what kind of thing follows.
        let row = |lines: usize| format!("<table><tr><td>가</td><td>{}</td></tr></table>", "나<br/>".repeat(lines));
        for next in ["<img src='b.png'/>", &row(3), &row(9), &row(40), "<hr/>"] {
            for above in 1..18 {
                let (_, pages) = divided(&format!("{}<h2 style='margin: 0'>제목</h2>{next}<p>뒤</p>", "<p style='margin: 0'>줄</p>".repeat(above)));
                let page = pages.iter().find(|p| p.pieces.iter().any(|p| p.block == above)).unwrap();
                assert!(page.pieces.iter().any(|p| p.block == above + 1), "{next} {above}");
            }
        }
        let (_, pages) = divided("<p>하나</p><h1 style='page-break-before: always; margin-top: 2em'>둘</h1><p>셋</p>");
        assert_eq!(pages.iter().map(|p| (p.at, p.pieces.len())).collect::<Vec<_>>(), [(0, 1), (2, 2)]);
        // It keeps its distance from the top, because something begins there.
        assert!(pages[1].pieces[0].rect.y > 30.0);
        // What begins on the next page anyway does not take a heading with it.
        let lines = "<p style='margin: 0'>줄</p>".repeat(15);
        let (_, pages) = divided(&format!("{lines}<h2 style='margin: 0'>끝</h2><p style='page-break-before: always'>{}</p>", "글 ".repeat(200)));
        assert_eq!(pages.iter().map(|p| p.pieces.len()).collect::<Vec<_>>(), [16, 1]);
        crate::gfx::shutdown();
    }

    #[test]
    fn pictures_fit_into_the_page() {
        let near = |a: f32, b: f32| (a - b).abs() < 0.1;
        // On its own, a picture fills the page.
        let (_, pages) = divided("<img src='a.png'/>");
        let rect = pages[0].pieces[0].rect;
        assert!(near(rect.w, 400.0) && near(rect.h, 100.0) && near(rect.y, 250.0), "{rect:?}");
        // 320 pixels are 20 ems, and that is as wide as the page. Given sizes go before.
        let (_, pages) = divided("<p>글</p><p><img src='a.png'/></p><p><img src='a.png' width='160'/></p><p><img src='a.png' style='width: 25%'/></p>");
        let widths: Vec<f32> = pages[0].pieces.iter().map(|p| p.rect.w).collect();
        assert!(near(widths[1], 400.0) && near(widths[2], 200.0) && near(widths[3], 100.0), "{widths:?}");
        assert!(near(pages[0].pieces[3].rect.x, 150.0));
        // A high one shrinks a little for the page, or moves to the next one.
        let above = |lines: usize| divided(&format!("{}<img src='b.png'/><p>뒤</p>", "<p style='margin: 0'>줄</p>".repeat(lines))).1;
        let (few, many) = (above(3), above(12));
        assert!(few[0].pieces.len() == 4 && few[0].pieces[3].rect.h < 500.0 && near(few[0].pieces[3].rect.bottom(), 600.0));
        assert!(many[0].pieces.len() == 12 && near(many[1].pieces[0].rect.h, 600.0) && many[1].pieces[0].rect.y == 0.0);
        crate::gfx::shutdown();
    }

    #[test]
    fn lines_are_not_left_alone() {
        // Wherever a page ends, two lines of a paragraph stay together.
        for above in 11..18 {
            for letters in [30, 50, 70, 90, 110] {
                let (_, pages) = divided(&format!("{}<p style='margin: 0'>{}</p>", "<p style='margin: 0'>줄</p>".repeat(above), "글 ".repeat(letters)));
                let parts: Vec<u32> = pages.iter().flat_map(|p| &p.pieces).filter(|p| p.block == above).map(|p| p.lines).collect();
                assert!(parts.len() < 3 && parts.iter().all(|lines| *lines > 1), "{above} {letters} {parts:?}");
            }
        }
        // What is written below a picture is on the same page.
        for above in 0..16 {
            let (_, pages) = divided(&format!("{}<img src='b.png'/><p style='text-align: center'>그림 1</p><p>뒤</p>", "<p style='margin: 0'>줄</p>".repeat(above)));
            let page = pages.iter().find(|p| p.pieces.iter().any(|p| p.block == above)).unwrap();
            assert!(page.pieces.iter().any(|p| p.block == above + 1), "{above}");
        }
        crate::gfx::shutdown();
    }

    #[test]
    fn short_cells_have_enough_room() {
        let book = book(&format!("<table><tr><th>봉우리</th><th>높이</th><th>글</th></tr><tr><td>자운봉</td><td>740 m</td><td>{}</td></tr></table>", "산 ".repeat(200)));
        for serif in [false, true] {
            let manner = in_cells(&Manner { serif, ..MANNER });
            for block in &book.chapters[0].blocks {
                let Kind::Row(row) = &block.kind else { panic!() };
                let columns = columns(row, FORM.width, manner.em);
                assert!((columns.iter().map(|(_, w)| w).sum::<f32>() - FORM.width).abs() < 0.1);
                for cell in &row.cells[..2] {
                    let width = cell_place(&columns, cell.column, cell.span, manner.em).1;
                    assert_eq!(Setting::new(&cell.text, width, &manner, &book.fonts, None).unwrap().lines().len(), 1);
                }
            }
        }
        crate::gfx::shutdown();
    }

    #[test]
    fn tables_share_the_width() {
        let row = |widths: &[f32]| Row { cells: Vec::new(), widths: Arc::new(widths.to_vec()), is_first: true };
        let places = columns(&row(&[2.0, 30.0, 10.0]), 400.0, 10.0);
        assert_eq!(places.iter().map(|(_, w)| *w).collect::<Vec<_>>(), [32.0, 256.0, 112.0]);
        assert_eq!(columns(&row(&[50.0, 60.0]), 400.0, 10.0), [(0.0, 200.0), (200.0, 200.0)]);
        assert_eq!(cell_place(&places, 1, 2, 10.0), (38.0, 356.0));
        assert_eq!(cell_place(&places, 9, 2, 10.0).1, 10.0);
        // Whoever gets less than expected leaves more for those who were waiting for that.
        let widths: Vec<f32> = columns(&row(&[13.0, 1.0, 11.0, 40.0]), 400.0, 10.0).iter().map(|(_, w)| *w).collect();
        assert!(widths.iter().zip([128.0, 22.0, 122.0, 128.0]).all(|(a, b)| (a - b).abs() < 0.01), "{widths:?}");

        let long = "글".repeat(600);
        let (_, pages) = divided(&format!("<table><tr><td>가</td><td>나</td></tr><tr><td>다</td><td>{long}</td></tr></table>"));
        // The second row is higher than a page, so it may begin right away.
        assert_eq!(pages[0].pieces.len(), 2);
        assert!(pages.len() >= 2 && pages[1].pieces[0].first == pages[0].pieces[1].lines);
        // Others stay in one piece.
        let above = "<p style='margin: 0'>줄</p>".repeat(13);
        let (_, pages) = divided(&format!("{above}<table><tr><td>가</td><td>나<br/>다<br/>라<br/>마</td></tr></table>"));
        assert_eq!((pages.len(), pages[1].pieces[0].first, pages[1].pieces[0].lines), (2, 0, 4));
        crate::gfx::shutdown();
    }

    #[test]
    fn a_row_over_many_pages_can_be_paged_through() {
        let long = "산에 오른다. ".repeat(700);
        for (row, block) in [
            (format!("<td>가</td><td>{long}</td><td>나</td>"), 1),
            (format!("<td>{long}</td><td>{}</td>", "물 ".repeat(300)), 1),
            // Lines with a single letter are as short as they can be.
            (format!("<td>가</td><td>{}</td>", "<p>나</p>".repeat(90)), 1),
        ] {
            let (book, pages) = divided(&format!("<p>앞에 있는 글</p><table><tr>{row}</tr></table><p>뒤에 있는 글</p>"));
            let blocks = &book.chapters[0].blocks;
            assert!(pages.len() > 4 && pages.is_sorted_by(|a, b| a.at < b.at), "{:?}", pages.iter().map(|p| p.at).collect::<Vec<_>>());
            // The way the reader does it: the beginning of the page beside this one is the new place.
            let (mut place, mut seen) = (0, vec![0]);
            while let Some(next) = pages.get(page_at(&pages, place) + 1) {
                place = next.at;
                seen.push(page_at(&pages, place));
            }
            assert_eq!(seen, (0..pages.len()).collect::<Vec<_>>());
            while let Some(last) = page_at(&pages, place).checked_sub(1) {
                place = pages[last].at;
                assert_eq!(seen.pop(), Some(last + 1));
            }
            assert_eq!((seen.len(), place), (1, 0));
            // All of its pages begin inside of the row, and what is written after it is not among them.
            let parts: Vec<&Page> = pages.iter().filter(|p| p.pieces[0].block == block && p.pieces[0].first > 0).collect();
            assert!(parts.iter().all(|p| p.at > blocks[block].at && p.at < blocks[block + 1].at));
            assert_eq!(page_at(&pages, blocks[block + 1].at), pages.len() - 1);
        }
        // The words of the longest cell are on the page that their place leads to.
        let (book, pages) = divided(&format!("<table><tr><td>가나다</td><td>{long}</td></tr></table>"));
        let Kind::Row(row) = &book.chapters[0].blocks[0].kind else { panic!() };
        let (starts, _) = lines_in(row, FORM.width, &FORM, &book.fonts);
        for page in &pages {
            assert_eq!(page.at, starts[page.pieces[0].first as usize]);
        }
        crate::gfx::shutdown();
    }

    #[cfg(debug_assertions)]
    #[test]
    fn the_whole_book_is_divided_in_the_background() {
        let page = "<p>글</p>".as_bytes();
        let names: Vec<String> = (0..20).map(|n| format!("{n:02}.html")).collect();
        let all = files(&names.iter().map(|n| (n.as_str(), page)).collect::<Vec<_>>());
        let press = Press::start(Arc::new(Book::read(&all).ok().unwrap()), Arc::new(all), Waker::none());
        let wait = |count: usize| {
            let mut found = Vec::new();
            while found.len() < count {
                found.extend(press.poll());
                std::thread::yield_now();
            }
            found
        };
        press.order(FORM, 10);
        let first = wait(20);
        assert_eq!(first.iter().take(4).map(|f| f.chapter).collect::<Vec<_>>(), [10, 11, 9, 12]);
        assert!(first.iter().all(|f| f.number == 1 && f.form == FORM && f.pages.len() == 1));
        // The same again is nothing new.
        press.order(FORM, 3);
        press.order(Form { width: 300.0, ..FORM }, 3);
        let second = wait(20);
        assert!(second.len() == 20 && second[0].chapter == 3 && second.iter().all(|f| f.number == 2));
        // Someone who cannot wait gets what is there.
        let wide = Form { width: 500.0, ..FORM };
        assert!(press.wait(&wide, 7, Duration::from_millis(1)).is_empty());
        press.order(wide, 7);
        let found = press.wait(&wide, 7, Duration::from_secs(60));
        assert!(found.iter().any(|f| f.chapter == 7 && f.form == wide));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn large_books_are_shared_out() {
        let page = format!("<p>{}</p>", "산에 오른다. ".repeat(1500));
        let names: Vec<String> = (0..40).map(|n| format!("{n:02}.html")).collect();
        let all = files(&names.iter().map(|n| (n.as_str(), page.as_bytes())).collect::<Vec<_>>());
        let press = Press::start(Arc::new(Book::read(&all).ok().unwrap()), Arc::new(all), Waker::none());
        // The form changes while the first chapters are being divided.
        press.order(FORM, 0);
        press.order(Form { width: 300.0, ..FORM }, 5);
        let mut chapters = Vec::new();
        while chapters.len() < 40 {
            chapters.extend(press.poll().into_iter().filter(|f| f.number == 2).map(|f| f.chapter));
            std::thread::yield_now();
        }
        // Two threads share the work, and it is not known which of them is faster.
        assert!(chapters[..4].iter().all(|chapter| (3..=8).contains(chapter)), "{chapters:?}");
        chapters.sort();
        assert_eq!(chapters, (0..40).collect::<Vec<_>>());
    }
}
