//! A box that is drawn with the mouse, and selects whatever it touches. All of its places are those of the content, so it grows when the
//! list is scrolled meanwhile.

use std::collections::HashSet;
use std::ops::Range;

use crate::gfx::Rect;

type Point = (f32, f32);

/// The mouse has to go this far, or it was only a click.
const SLACK: f32 = 6.0;
/// The list begins to scroll when the mouse is this close to its edge.
const EDGE: f32 = 20.0;

/// What becomes of the things that were selected before.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Replace,
    /// Shift: they stay.
    Add,
    /// Ctrl: whatever the box touches is the other way round.
    Toggle,
}

/// Cells of a grid that lie next to each other.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Patch {
    pub rows: Range<usize>,
    pub columns: Range<usize>,
}

impl Patch {
    /// Their numbers in a grid with `across` columns and `count` cells.
    fn numbers(&self, across: usize, count: usize) -> impl Iterator<Item = usize> + '_ {
        self.rows.clone().flat_map(move |row| self.columns.clone().map(move |column| row * across + column)).filter(move |i| *i < count)
    }
}

pub struct Marquee {
    /// Where the button went down, in the window and in the content.
    pressed: Point,
    from: Point,
    to: Point,
    mode: Mode,
    /// What was selected before the button went down.
    pub before: Vec<u32>,
    is_drawn: bool,
    /// What it touched the last time.
    touched: Option<Patch>,
}

impl Marquee {
    pub fn new(pressed: Point, from: Point, before: Vec<u32>, ctrl: bool, shift: bool) -> Marquee {
        let mode = if shift { Mode::Add } else if ctrl { Mode::Toggle } else { Mode::Replace };
        Marquee { pressed, from, to: from, mode, before, is_drawn: false, touched: None }
    }

    /// Whether the mouse has gone far enough. Until then it may still be a click.
    pub fn is_drawn(&self) -> bool {
        self.is_drawn
    }

    /// The mouse is at `mouse` in the window. True if there is a box now.
    pub fn follow(&mut self, mouse: Point) -> bool {
        self.is_drawn |= (mouse.0 - self.pressed.0).abs() + (mouse.1 - self.pressed.1).abs() > SLACK;
        self.is_drawn
    }

    pub fn reach(&mut self, to: Point) {
        self.to = to;
    }

    pub fn area(&self) -> Rect {
        let ((ax, ay), (bx, by)) = (self.from, self.to);
        Rect::new(ax.min(bx), ay.min(by), (ax - bx).abs(), (ay - by).abs())
    }

    /// What is selected now that it touches these cells. Nothing if they are the same as before, because the list may be long.
    pub fn select(&mut self, patch: Patch, across: usize, rows: &[u32]) -> Option<Vec<u32>> {
        if self.touched.as_ref() == Some(&patch) {
            return None;
        }
        let hits = patch.numbers(across, rows.len()).map(|i| rows[i]);
        let selected = match self.mode {
            Mode::Replace => hits.collect(),
            Mode::Add => self.before.iter().copied().chain(hits).collect(),
            Mode::Toggle => {
                let (hits, before): (HashSet<u32>, HashSet<u32>) = (hits.collect(), self.before.iter().copied().collect());
                hits.symmetric_difference(&before).copied().collect()
            }
        };
        self.touched = Some(patch);
        Some(selected)
    }
}

/// How far to scroll in this time, because the mouse is close to an edge or beyond it. The further away, the faster.
pub fn pull(mouse: f32, low: f32, high: f32, seconds: f32) -> f32 {
    let beyond = if mouse < low + EDGE { mouse - low - EDGE } else { (mouse - high + EDGE).max(0.0) };
    (beyond * 14.0).clamp(-2400.0, 2400.0) * seconds
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(rows: Range<usize>, columns: Range<usize>) -> Patch {
        Patch { rows, columns }
    }

    fn sorted(selected: Option<Vec<u32>>) -> Vec<u32> {
        let mut selected: Vec<u32> = selected.unwrap().into_iter().collect::<HashSet<_>>().into_iter().collect();
        selected.sort_unstable();
        selected
    }

    #[test]
    fn keys_decide_about_what_was_selected_before() {
        let rows = [10, 11, 12, 13, 14];
        // Without any key, with Ctrl, with Shift, and with both of them.
        for (ctrl, shift, first, second, nothing) in [
            (false, false, vec![11, 12], vec![11], vec![]),
            (true, false, vec![10, 11], vec![10, 11, 12], vec![10, 12]),
            (false, true, vec![10, 11, 12], vec![10, 11, 12], vec![10, 12]),
            (true, true, vec![10, 11, 12], vec![10, 11, 12], vec![10, 12]),
        ] {
            let mut marquee = Marquee::new((0.0, 0.0), (0.0, 0.0), vec![10, 12], ctrl, shift);
            assert_eq!(sorted(marquee.select(patch(1..3, 0..1), 1, &rows)), first, "{ctrl} {shift}");
            assert!(marquee.select(patch(1..3, 0..1), 1, &rows).is_none());
            // It always goes by what was there at the beginning.
            assert_eq!(sorted(marquee.select(patch(1..2, 0..1), 1, &rows)), second, "{ctrl} {shift}");
            assert_eq!(sorted(marquee.select(patch(0..0, 0..0), 1, &rows)), nothing, "{ctrl} {shift}");
        }
    }

    #[test]
    fn a_patch_is_a_part_of_every_row() {
        assert_eq!(patch(1..3, 1..3).numbers(4, 100).collect::<Vec<_>>(), [5, 6, 9, 10]);
        // The last row is not full.
        assert_eq!(patch(1..3, 1..3).numbers(4, 10).collect::<Vec<_>>(), [5, 6, 9]);
    }

    #[test]
    fn a_small_movement_is_still_a_click() {
        let mut marquee = Marquee::new((100.0, 100.0), (100.0, 900.0), Vec::new(), false, false);
        assert!(!marquee.follow((103.0, 97.0)) && !marquee.is_drawn());
        assert!(marquee.follow((100.0, 93.0)));
        // From then on it is a box, even if the mouse comes back.
        assert!(marquee.follow((100.0, 100.0)) && marquee.is_drawn());
        marquee.reach((40.0, 1000.0));
        assert_eq!(marquee.area(), Rect::new(40.0, 900.0, 60.0, 100.0));
    }

    #[test]
    fn it_scrolls_faster_the_further_away_the_mouse_is() {
        let at = |mouse| pull(mouse, 100.0, 500.0, 0.1);
        assert_eq!([120.0, 300.0, 480.0].map(at), [0.0; 3]);
        assert!(at(110.0) < 0.0 && at(50.0) < at(110.0) && at(490.0) > 0.0 && at(550.0) > at(490.0));
        assert_eq!((at(-1e4), at(1e4)), (-240.0, 240.0));
    }
}
