//! Which pages of a comic lie next to each other. Counted from the front, every page has another one beside it, unless it
//! stands alone: the cover, pages that are as wide as two of them, and those that somebody has moved.

use std::collections::BTreeSet;

/// Two pages that were scanned together. Scans that are hardly wider than high are still one page.
pub fn is_wide((w, h): (f32, f32)) -> bool {
    w > h * 1.1
}

pub struct Pairs<'a> {
    pub count: usize,
    pub alone: &'a BTreeSet<usize>,
    pub is_wide: &'a dyn Fn(usize) -> bool,
}

impl Pairs<'_> {
    fn stands_alone(&self, page: usize) -> bool {
        page >= self.count || self.alone.contains(&page) || (self.is_wide)(page)
    }

    /// How many pages can be seen when this is the first of them.
    pub fn len_at(&self, page: usize) -> usize {
        if self.stands_alone(page) || self.stands_alone(page + 1) { 1 } else { 2 }
    }

    /// The first of the pages that can be seen together with this one.
    pub fn start_of(&self, page: usize) -> usize {
        let mut start = 0;
        loop {
            let next = start + self.len_at(start);
            if next > page {
                return start;
            }
            start = next;
        }
    }
}

/// What has become of the wish to have other pairs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shift {
    /// This page and the next one lie next to each other now.
    Pair(usize),
    /// The first page stands alone now.
    Cover,
    /// Nothing: this page is as wide as two.
    Wide,
    /// Nothing: there is only a wide one next to it.
    BesideWide,
    /// Nothing: there is no other page.
    Nothing,
}

/// Puts a page together with the one behind it instead of the one before it, or the other way round if not `forward`. `at`
/// is the first page that can be seen. All pages far behind it keep their pairs if they can.
pub fn shift(count: usize, alone: &mut BTreeSet<usize>, is_wide: &dyn Fn(usize) -> bool, at: usize, forward: bool) -> Shift {
    if is_wide(at) {
        return Shift::Wide;
    }
    let is_pair = Pairs { count, alone, is_wide }.len_at(at) == 2;
    if at == 0 && is_pair {
        alone.insert(0);
        heal_after(count, alone, is_wide, 1);
        return Shift::Cover;
    }
    // Where the new pair may begin. If there is none in this direction, the other one is better than nothing.
    let (after, before) = (if is_pair { at + 1 } else { at }, at.checked_sub(1));
    let ways = if forward { [Some(after), before] } else { [before, Some(after)] };
    for start in ways.into_iter().flatten() {
        if let Some(changed) = pair_up(count, alone, is_wide, start) {
            *alone = changed;
            return Shift::Pair(start);
        }
    }
    let beside = [at.checked_sub(1), Some(at + 1), is_pair.then_some(at + 2)];
    if beside.into_iter().flatten().any(|p| p < count && is_wide(p)) { Shift::BesideWide } else { Shift::Nothing }
}

/// The pages that have to stand alone so that this one lies next to the one behind it.
fn pair_up(count: usize, alone: &BTreeSet<usize>, is_wide: &dyn Fn(usize) -> bool, start: usize) -> Option<BTreeSet<usize>> {
    if start + 1 >= count || is_wide(start) || is_wide(start + 1) {
        return None;
    }
    let mut alone = alone.clone();
    alone.remove(&start);
    alone.remove(&(start + 1));
    let pairs = |alone: &BTreeSet<usize>| {
        let pairs = Pairs { count, alone, is_wide };
        (pairs.start_of(start), pairs.len_at(start))
    };
    if pairs(&alone).0 != start {
        // The page before is in the way. If one stands alone right before that one, the two belong together. Otherwise there
        // would be two single pages in a row for no reason.
        let single = start.checked_sub(2).filter(|p| alone.contains(p) && !is_wide(*p));
        match single {
            Some(single) => alone.remove(&single),
            None => alone.insert(start - 1),
        };
    }
    if pairs(&alone) != (start, 2) {
        return None;
    }
    heal_after(count, &mut alone, is_wide, start + 2);
    Some(alone)
}

/// The same goes for what comes behind: a page that was left over lies next to one that was single on purpose. `page` is the
/// first one of those that have moved.
pub fn heal_after(count: usize, alone: &mut BTreeSet<usize>, is_wide: &dyn Fn(usize) -> bool, mut page: usize) {
    while page + 1 < count {
        if alone.contains(&page) || is_wide(page) {
            break;
        }
        if alone.contains(&(page + 1)) && !is_wide(page + 1) {
            alone.remove(&(page + 1));
            break;
        }
        page += Pairs { count, alone, is_wide }.len_at(page);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All pages as they lie next to each other.
    fn spreads(count: usize, alone: &[usize], wide: &[usize]) -> Vec<Vec<usize>> {
        let alone = alone.iter().copied().collect();
        let pairs = Pairs { count, alone: &alone, is_wide: &|p| wide.contains(&p) };
        let mut found = Vec::new();
        let mut page = 0;
        while page < count {
            let shown = pairs.len_at(page);
            assert!((page..page + shown).all(|p| pairs.start_of(p) == page));
            found.push((page..page + shown).collect());
            page += shown;
        }
        found
    }

    fn shifted(count: usize, alone: &[usize], wide: &[usize], at: usize, forward: bool) -> (Shift, Vec<usize>) {
        let mut alone = alone.iter().copied().collect();
        let outcome = shift(count, &mut alone, &|p| wide.contains(&p), at, forward);
        (outcome, alone.into_iter().collect())
    }

    #[test]
    fn hardly_wider_is_not_wide() {
        assert!(!is_wide((1000.0, 1000.0)) && !is_wide((1080.0, 1000.0)) && !is_wide((1100.0, 1000.0)));
        assert!(is_wide((1101.0, 1000.0)) && is_wide((2000.0, 1400.0)));
    }

    #[test]
    fn single_and_wide_pages_move_the_others() {
        assert_eq!(spreads(6, &[], &[]), [[0, 1], [2, 3], [4, 5]]);
        assert_eq!(spreads(6, &[0], &[]), [vec![0], vec![1, 2], vec![3, 4], vec![5]]);
        assert_eq!(spreads(8, &[0], &[4]), [vec![0], vec![1, 2], vec![3], vec![4], vec![5, 6], vec![7]]);
        assert_eq!(spreads(1, &[], &[]), [[0]]);
    }

    #[test]
    fn the_cover_is_taken_in_and_out() {
        assert_eq!(shifted(9, &[], &[], 0, true), (Shift::Cover, vec![0]));
        assert_eq!(shifted(9, &[0], &[], 0, true), (Shift::Pair(0), vec![]));
        // Older versions have left two of them in a row.
        for forward in [true, false] {
            assert_eq!(shifted(9, &[0, 1], &[], 0, forward), (Shift::Pair(0), vec![]));
        }
        assert_eq!(shifted(9, &[0], &[0], 0, true).0, Shift::Wide);
        assert_eq!(shifted(9, &[], &[1], 0, true), (Shift::BesideWide, vec![]));
        assert_eq!(shifted(1, &[], &[], 0, true), (Shift::Nothing, vec![]));
    }

    #[test]
    fn a_shift_shows_the_new_pair() {
        // The cover is not needed any more if the pairs begin with it.
        assert_eq!(shifted(9, &[0], &[], 1, true), (Shift::Pair(2), vec![]));
        assert_eq!(shifted(9, &[0], &[], 1, false), (Shift::Pair(0), vec![]));
        // Nothing stands alone near by, so somebody has to.
        assert_eq!(shifted(9, &[], &[], 4, true), (Shift::Pair(5), vec![4]));
        assert_eq!(shifted(9, &[], &[], 4, false), (Shift::Pair(3), vec![2]));
        // There and back again.
        assert_eq!(shifted(9, &[4], &[], 5, false), (Shift::Pair(4), vec![]));
        assert_eq!(shifted(9, &[2], &[], 3, true), (Shift::Pair(4), vec![]));
        // From a single page.
        assert_eq!(shifted(9, &[4], &[], 4, true), (Shift::Pair(4), vec![]));
        assert_eq!(shifted(9, &[4], &[], 4, false), (Shift::Pair(3), vec![2]));
    }

    #[test]
    fn wide_pages_stay_alone() {
        // 0 | 1 2 | 3 4 | W | 6 7 | 8
        assert_eq!(shifted(9, &[0], &[5], 5, true), (Shift::Wide, vec![0]));
        // The one behind is wide, so it is the other direction.
        assert_eq!(shifted(9, &[0], &[5], 3, true), (Shift::Pair(2), vec![]));
        assert_eq!(shifted(9, &[0], &[5], 6, false), (Shift::Pair(7), vec![0, 6]));
        assert_eq!(shifted(9, &[], &[1, 4], 2, true), (Shift::BesideWide, vec![]));
        assert_eq!(shifted(9, &[], &[3, 5], 4, true), (Shift::BesideWide, vec![]));
    }

    #[test]
    fn a_shift_leaves_no_two_single_pages_behind() {
        // 0 1 | 2 3 | 4 | 5 6: after moving the pairs in front, 4 lies next to 3.
        assert_eq!(shifted(9, &[4], &[], 0, true), (Shift::Cover, vec![0]));
        assert_eq!(spreads(9, &[0], &[]), [vec![0], vec![1, 2], vec![3, 4], vec![5, 6], vec![7, 8]]);
        // Nothing has moved behind a wide page.
        assert_eq!(shifted(9, &[6], &[4], 0, true), (Shift::Cover, vec![0, 6]));
        assert_eq!(shifted(12, &[6], &[], 2, true), (Shift::Pair(3), vec![2]));
        assert_eq!(spreads(12, &[2], &[]), [vec![0, 1], vec![2], vec![3, 4], vec![5, 6], vec![7, 8], vec![9, 10], vec![11]]);
    }

    /// Whatever somebody does, no page gets lost, and what was said is what can be seen.
    #[test]
    fn every_shift_keeps_its_word() {
        let mut seed = 11u32;
        let mut next = |below: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as usize % below
        };
        for _ in 0..4000 {
            let count = 1 + next(14);
            let wide: Vec<usize> = (0..count).filter(|_| next(6) == 0).collect();
            let mut alone: BTreeSet<usize> = (0..count).filter(|_| next(5) == 0).collect();
            let is_wide = |p: usize| wide.contains(&p);
            let at = Pairs { count, alone: &alone, is_wide: &is_wide }.start_of(next(count));
            let before = alone.clone();
            let outcome = shift(count, &mut alone, &is_wide, at, next(2) == 0);
            let pairs = Pairs { count, alone: &alone, is_wide: &is_wide };
            match outcome {
                Shift::Pair(start) => assert!(pairs.start_of(start) == start && pairs.len_at(start) == 2 && start.abs_diff(at) <= 1),
                Shift::Cover => assert!(at == 0 && pairs.len_at(0) == 1),
                Shift::Wide => assert!(is_wide(at) && alone == before),
                Shift::BesideWide | Shift::Nothing => assert_eq!(alone, before),
            }
        }
    }
}
