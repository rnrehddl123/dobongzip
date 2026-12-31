//! Sorting for lists that are short, or that nobody waits for.
//!
//! The standard library has a copy of its sort for every kind of element and every way to compare them, and each has several KB. Here only
//! positions are sorted, by a function that is not known in advance, so one copy is enough for everything. Long lists that somebody waits
//! for, such as the one of a folder, are better off with the real one.

use std::cmp::Ordering;

/// The positions in their new order. Equal ones stay as they are.
#[inline(never)]
fn order(count: usize, compare: &mut dyn FnMut(usize, usize) -> Ordering) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by(|a, b| compare(*a, *b));
    order
}

/// The same as `sort_by` of a slice.
pub fn sort_by<T>(items: &mut [T], mut compare: impl FnMut(&T, &T) -> Ordering) {
    let mut order = order(items.len(), &mut |a, b| compare(&items[a], &items[b]));
    for at in 0..items.len() {
        // What was there at first may have made way for others already.
        let mut from = order[at];
        while from < at {
            from = order[from];
        }
        order[at] = from;
        items.swap(at, from);
    }
}

/// The same as `sort_by_key` of a slice.
pub fn sort_by_key<T, K: Ord>(items: &mut [T], mut key: impl FnMut(&T) -> K) {
    sort_by(items, |a, b| key(a).cmp(&key(b)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_the_same_as_that_of_the_standard_library() {
        let mut number = 1u32;
        for count in (0..60).chain([500, 5000]) {
            for kinds in [1, 3, 1000] {
                // Something that looks random, but is always the same. The second one tells equal ones apart.
                let mut items: Vec<(u32, String)> = (0..count)
                    .map(|n| {
                        number = number.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        ((number >> 8) % kinds, n.to_string())
                    })
                    .collect();
                let (mut expected, mut reversed) = (items.clone(), items.clone());
                expected.sort_by_key(|(n, _)| *n);
                sort_by_key(&mut items, |(n, _)| *n);
                assert_eq!(items, expected);
                sort_by_key(&mut items, |(n, _)| *n);
                assert_eq!(items, expected);
                let mut expected = reversed.clone();
                expected.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
                sort_by(&mut reversed, |a, b| b.0.cmp(&a.0));
                assert_eq!(reversed, expected);
            }
        }
    }
}
