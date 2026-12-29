use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::lang::many;
use crate::trf;

#[inline]
pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ *b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// Unique within this machine: process id, time and a counter.
pub fn unique_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Whether [`unique_id`] may have made this. Whoever deletes leftovers asks that first, because a file with nearly the same name may be
/// somebody's own.
pub fn is_unique_id(text: &str) -> bool {
    let is_number = |part: &str, most: usize| (1..=most).contains(&part.len()) && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let mut parts = text.split('-');
    let (Some(process), Some(nanos), Some(count), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return false };
    // From 2006 until 2554, the time has all of its 16 digits.
    is_number(process, 8) && nanos.len() == 16 && is_number(nanos, 16) && is_number(count, 16)
}

/// Human-readable size with three significant digits, as Explorer shows it.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return trf!("{bytes}바이트"; "{}", many(bytes, "byte"));
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    // 1023.9 KB must not round up to "1024 KB".
    if value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if value >= 99.95 {
        0
    } else if value >= 9.995 {
        1
    } else {
        2
    };
    format!("{value:.digits$} {}", UNITS[unit])
}

/// 1234567 -> "1,234,567"
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

/// Runs `work` for every item on up to `threads` threads. If the system does not give any, this one does it all.
pub fn for_each_parallel<T: Sync>(items: &[T], threads: usize, work: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    let run = || {
        while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
            work(item);
        }
    };
    std::thread::scope(|scope| {
        let start = |_: &usize| std::thread::Builder::new().spawn_scoped(scope, run).is_ok();
        // One item alone is not worth a thread.
        if items.len() < 2 || (0..threads.min(items.len())).filter(start).count() == 0 {
            run();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_names_are_told_from_all_others() {
        assert!((0..100).all(|_| is_unique_id(&unique_id())));
        assert!(is_unique_id("1a2c-18a5d3f0c4b21e00-0"));
        for other in ["", "1", "1-2-3", "mine", "1a2c-18a5d3f0c4b21e00", "1a2c-18a5d3f0c4b21e00-", "-18a5d3f0c4b21e00-0", "1A2C-18a5d3f0c4b21e00-0", "1a2c-18a5d3f0c4b21e0-0", "1a2c-18a5d3f0c4b21e00-0-1", "1a2c-18a5d3f0c4b21e00-g", "123456789-18a5d3f0c4b21e00-0", " 1a2c-18a5d3f0c4b21e00-0", "2024-01-05"] {
            assert!(!is_unique_id(other), "{other}");
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(0), "0바이트");
        assert_eq!(format_size(1023), "1023바이트");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_size(1024 * 1024 - 1), "1.00 MB");
        assert_eq!(format_size(500 * 1024 * 1024 * 1024), "500 GB");
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1234567), "1,234,567");
    }
}
