//! Pictures in a random order, like a deck of cards: every one of them comes once, and going back leads to those that
//! were there before.

use std::hash::{BuildHasher, RandomState};

/// The numbers of the pictures in the store. Unlike positions, they stay the same when a picture is deleted.
pub struct Deck(Vec<u32>);

impl Deck {
    /// Begins with the picture that is on the screen already.
    pub fn new(first: u32, all: impl Iterator<Item = u32>) -> Deck {
        let mut cards: Vec<u32> = Some(first).into_iter().chain(all.filter(|id| *id != first)).collect();
        // Different for every one of these, which is all that is needed here.
        let dice = RandomState::new();
        for last in (2..cards.len()).rev() {
            cards.swap(last, 1 + (dice.hash_one(last) % last as u64) as usize);
        }
        Deck(cards)
    }

    fn at(&self, id: u32) -> Option<usize> {
        self.0.iter().position(|card| *card == id)
    }

    /// The picture after this one, or before it.
    pub fn next(&self, now: u32, forward: bool) -> Option<u32> {
        let at = self.at(now)?;
        self.0.get(if forward { at + 1 } else { at.checked_sub(1)? }).copied()
    }

    /// What is worth having ready, most likely needed first. The picture itself is the first of them.
    pub fn around(&self, now: u32) -> Vec<u32> {
        let at = self.at(now).unwrap_or(0);
        [0, 1, -1, 2, 3].iter().filter_map(|step| self.0.get(at.checked_add_signed(*step)?).copied()).collect()
    }

    /// Somebody has picked another picture. It comes right after the last one, so that everything else is still to come.
    pub fn bring(&mut self, last: u32, picked: u32) {
        let is_next = |forward| self.next(last, forward) == Some(picked);
        if last == picked || is_next(true) || is_next(false) {
            return;
        }
        self.remove(picked);
        let at = self.at(last).map_or(0, |at| at + 1);
        self.0.insert(at, picked);
    }

    pub fn remove(&mut self, id: u32) {
        self.0.retain(|card| *card != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(deck: &Deck, from: u32, forward: bool) -> Vec<u32> {
        std::iter::successors(Some(from), |now| deck.next(*now, forward)).collect()
    }

    #[test]
    fn every_picture_comes_once() {
        for count in [1, 2, 3, 50] {
            let deck = Deck::new(count / 2, 0..count);
            let mut seen = walk(&deck, count / 2, true);
            assert_eq!(seen[0], count / 2);
            let mut back = walk(&deck, *seen.last().unwrap(), false);
            back.reverse();
            assert_eq!(back, seen);
            seen.sort_unstable();
            assert_eq!(seen, (0..count).collect::<Vec<_>>());
        }
        // The chance for two equal ones out of these is nothing to worry about.
        let order = || walk(&Deck::new(0, 0..50), 0, true);
        assert_ne!(order(), order());
        // Any of the others may be the second one.
        let seconds: std::collections::BTreeSet<_> = (0..500).map(|_| order()[1]).collect();
        assert!(seconds.len() > 40 && !seconds.contains(&0), "{seconds:?}");
    }

    #[test]
    fn picked_pictures_do_not_shorten_the_rest() {
        let mut deck = Deck(vec![4, 1, 3, 0, 2]);
        assert_eq!(deck.around(1), [1, 3, 4, 0, 2]);
        assert_eq!(deck.around(4), [4, 1, 3, 0]);
        // Steps change nothing.
        deck.bring(1, 3);
        deck.bring(3, 1);
        assert_eq!(deck.0, [4, 1, 3, 0, 2]);
        // From far ahead, and one that was there before.
        deck.bring(1, 2);
        assert_eq!(deck.0, [4, 1, 2, 3, 0]);
        deck.bring(2, 4);
        assert_eq!(deck.0, [1, 2, 4, 3, 0]);
        deck.remove(4);
        assert_eq!((deck.next(2, true), deck.next(4, true), deck.next(0, true)), (Some(3), None, None));
    }
}
