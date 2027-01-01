//! Makes faded scans easier to read: yellowed paper turns white, gray ink turns black, and soft lines become sharper.
//! Only what is on the screen is changed, never a file.

use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dz_engine::streams::lock;

use crate::config::{Amount, Sharpness};
use crate::decode::Decoded;
use crate::gfx::Pixels;
use crate::loader::Detail;
use crate::sorting;

/// What somebody wants to be done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Look {
    pub contrast: Amount,
    pub sharpness: Sharpness,
    /// All pictures are pages of the same book, so they are printed on the same paper.
    pub is_book: bool,
}

/// What a page is printed on and with. Colors are blue, green and red, brightness goes from 0 to 255.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct Tones {
    /// `None` if there is nothing that looks like paper.
    paper: Option<Paper>,
    /// Brightness of the darkest lines, if there are any.
    ink: Option<f32>,
    /// Brightness of nearly the darkest point, and nearly the most there is of any color.
    range: Option<(f32, f32)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Paper {
    color: [f32; 3],
    /// How much of the page is as bright as that, from 0 to 1.
    share: f32,
    /// How much is even brighter.
    above: f32,
}

fn light_of([b, g, r]: [f32; 3]) -> f32 {
    (b * 29.0 + g * 150.0 + r * 77.0) / 256.0
}

impl Tones {
    fn of(pixels: &Pixels) -> Tones {
        /// So many points say enough about a page.
        const ENOUGH: f32 = 300_000.0;
        let (w, h) = (pixels.width as usize, pixels.height as usize);
        // Scanners like to leave dark edges, or white ones around old paper.
        let (aside, down) = (w * 6 / 100, h * 6 / 100);
        let step = (((w * h) as f32 / ENOUGH).sqrt() as usize).max(1);
        // How many points there are of every brightness, and the sum of their colors.
        let mut counts = [0u32; 256];
        let mut colors = [[0u64; 3]; 256];
        let mut brightest = [0u32; 256];
        for y in (down..h - down).step_by(step) {
            for [b, g, r, a] in pixels.data[(y * w + aside) * 4..(y * w + w - aside) * 4].as_chunks::<4>().0.iter().step_by(step) {
                if *a == 255 {
                    let light = (*b as usize * 29 + *g as usize * 150 + *r as usize * 77) >> 8;
                    counts[light] += 1;
                    brightest[*b.max(g).max(r) as usize] += 1;
                    for (sum, value) in colors[light].iter_mut().zip([b, g, r]) {
                        *sum += *value as u64;
                    }
                }
            }
        }
        let all = counts.iter().sum::<u32>() as f32;
        // Icons and the like.
        if all < 400.0 {
            return Tones::default();
        }
        let share = |from: usize, to: usize| counts[from..to].iter().sum::<u32>() as f32 / all;
        // The value that so much of the page does not reach.
        let below = |counts: &[u32; 256], part: f32| {
            let mut so_far = 0;
            let reached = |count: &u32| {
                so_far += count;
                so_far as f32 >= part * all
            };
            counts.iter().position(reached).unwrap_or(255) as f32
        };

        /// Paper is never of one brightness only.
        const REACH: usize = 6;
        let near = |light: usize| light.saturating_sub(REACH)..(light + REACH + 1).min(256);
        let mass = |light: usize| share(near(light).start, near(light).end);
        // The brightest color that covers a good part of the page. From there it goes down to where most of it is.
        let paper = (150..256).rev().find(|n| mass(*n) >= 0.08).map(|first| {
            let mut light = first;
            while light > 140 && mass(light - 1) >= mass(light) {
                light -= 1;
            }
            let count = near(light).map(|n| counts[n] as f32).sum::<f32>().max(1.0);
            let color = [0, 1, 2].map(|c| near(light).map(|n| colors[n][c]).sum::<u64>() as f32 / count);
            Paper { color, share: mass(light), above: share(near(light).end, 256) }
        });
        // It turns yellow or brown with the years, but not blue or green.
        let paper = paper.filter(|Paper { color: [b, g, r], .. }| r + 10.0 >= *g && g + 10.0 >= *b && r - b <= r * 0.42);
        let darkest = below(&counts, 0.005);
        let ink = Some(darkest).filter(|ink| *ink <= paper.map_or(255.0, |p| light_of(p.color)) * 0.5);
        Tones { paper, ink, range: Some((darkest, below(&brightest, 0.995))) }
    }

    /// What most of some pages have in common.
    fn common(pages: &[Tones]) -> Tones {
        fn middle(values: impl Iterator<Item = f32>) -> Option<f32> {
            let mut values: Vec<f32> = values.collect();
            sorting::sort_by(&mut values, f32::total_cmp);
            values.get(values.len() / 2).copied()
        }
        let papers = || pages.iter().filter_map(|t| t.paper);
        // One picture with a bright sky among many others is no reason to believe that it is paper.
        let of_paper = |get: &dyn Fn(Paper) -> f32| middle(papers().map(get)).filter(|_| papers().count() * 2 >= pages.len());
        let paper = of_paper(&|p| p.share).map(|share| Paper {
            color: [0, 1, 2].map(|c| of_paper(&|p| p.color[c]).unwrap_or(255.0)),
            share,
            above: of_paper(&|p| p.above).unwrap_or(0.0),
        });
        let range = |get: fn((f32, f32)) -> f32| middle(pages.iter().filter_map(|t| t.range).map(get));
        Tones { paper, ink: middle(pages.iter().filter_map(|t| t.ink)), range: range(|r| r.0).zip(range(|r| r.1)) }
    }

    /// Those of a page in a book. They may be a little different from all the others, but the face that fills a page is not
    /// its paper, and what is dark on a page without any lines is not its ink.
    fn within(self, book: Tones) -> Tones {
        let is_near = |a: f32, b: f32| (a - b).abs() <= 30.0;
        let is_like = |a: Paper, b: Paper| {
            let (light, other) = (light_of(a.color), light_of(b.color));
            is_near(light, other) && (0..3).all(|c| (a.color[c] / light - b.color[c] / other).abs() <= 0.05)
        };
        let paper = book.paper.map(|usual| self.paper.filter(|paper| is_like(*paper, usual)).unwrap_or(usual));
        let ink = book.ink.map(|usual| self.ink.filter(|ink| is_near(*ink, usual)).unwrap_or(usual));
        Tones { paper, ink, range: book.range }
    }

    /// Those of a picture that has nothing to do with others. Something bright is only paper if it is nearly everywhere.
    fn alone(self) -> Tones {
        Tones { paper: self.paper.filter(|p| p.share >= 0.25 && p.above <= 0.02), ..self }
    }

    fn curve(&self, contrast: Amount) -> Curve {
        // How far the paper and the ink are moved, how much of its brightness makes paper white, and how much darker the
        // darker half becomes.
        let (far, edge, bend) = match contrast {
            Amount::Small => (0.6, 1.0, 0.15),
            Amount::Usual => (1.0, 0.985, 0.45),
            Amount::Large => (1.0, 0.95, 0.9),
        };
        let (black, white, cast) = match (self.paper, self.range) {
            (Some(paper), _) => {
                let light = light_of(paper.color).max(1.0);
                // Yellowed paper has made the ink yellow as well.
                (self.ink.unwrap_or(0.0) * 0.9, light * edge, paper.color.map(|c| c / light))
            }
            // The colors of a photo stay what they are, and one without any light in it stays dark.
            (None, Some((darkest, brightest))) => (darkest.min(70.0) * 0.9, brightest.max(170.0), [1.0; 3]),
            (None, None) => (0.0, 255.0, [1.0; 3]),
        };
        let (black, white) = (black * far, 255.0 + (white - 255.0) * far);
        let span = (white - black).max(60.0);
        let tables = cast.map(|cast| {
            let cast = (1.0 + (cast - 1.0) * far).max(0.1);
            std::array::from_fn(|value| {
                let x = ((value as f32 / cast - black) / span).clamp(0.0, 1.0);
                // Pale colors would be lost if they were moved just as far.
                let bend = if x < 0.5 { bend } else { bend * 0.25 };
                ((x + bend * x * (1.0 - x) * (2.0 * x - 1.0)) * 255.0).round() as u8
            })
        });
        Curve { tables, gain: 255.0 / span }
    }
}

/// What every value of blue, green and red becomes, and how much further apart they are then.
struct Curve {
    tables: [[u8; 256]; 3],
    gain: f32,
}

/// What has been found out about the pictures of a loader. It stays the same however strongly they are improved, and
/// whether they are shown small or large.
#[derive(Default)]
pub struct Polisher {
    known: Mutex<HashMap<u32, Tones>>,
    /// What its pages have in common, as soon as there are any to tell from.
    book: Mutex<Option<Tones>>,
    /// Nobody reads or decodes anything while holding this, or any of the others.
    samples: Mutex<Samples>,
    /// One more sample is done.
    sampled: Condvar,
}

/// The search for what the pages of a book have in common. All threads that need it share the work.
#[derive(Default)]
struct Samples {
    in_work: HashSet<u32>,
    /// `None` for pages that say nothing or cannot be read.
    done: HashMap<u32, Option<Tones>>,
    /// Pages that could not wait for the result. They go without it from then on, so that they look the same in every size.
    early: HashSet<u32>,
}

/// So long may a page wait for the others. After that, it is better to see it.
const PATIENCE: Duration = Duration::from_millis(400);

/// A sample that a thread has taken on. Whatever happens to that, others do not wait for it forever.
struct Claim<'a> {
    polisher: &'a Polisher,
    page: u32,
    found: Option<Tones>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut samples = lock(&self.polisher.samples);
        samples.in_work.remove(&self.page);
        samples.done.insert(self.page, self.found);
        self.polisher.sampled.notify_all();
    }
}

impl Polisher {
    /// Improves a picture that has just been loaded. `pages` are some from the same book, which `load` can get.
    pub fn improve(&self, decoded: &mut Decoded, (id, detail): (u32, Detail), look: Look, pages: &[u32], load: impl Fn(u32, Detail) -> Option<Decoded>) {
        // Nobody scans what moves. Small pictures only stand in for others.
        let [(pixels, _)] = decoded.frames.as_mut_slice() else { return };
        if matches!(detail, Detail::Thumb(_)) || decoded.reel.is_some() {
            return;
        }
        let own = self.tones(id, pixels);
        let tones = match look.is_book.then(|| self.book(id, pages, load)).flatten() {
            Some(book) => own.within(book),
            None => own.alone(),
        };
        let curve = tones.curve(look.contrast);
        recolor(pixels, &curve.tables);
        sharpen(pixels, look.sharpness, curve.gain);
    }

    /// What the book of a page has in common. `None` if there are no other pages, if none of them can be read right now, or
    /// if that takes too long. The next picture goes on with it then.
    fn book(&self, id: u32, pages: &[u32], load: impl Fn(u32, Detail) -> Option<Decoded>) -> Option<Tones> {
        let began = Instant::now();
        let mut samples = lock(&self.samples);
        loop {
            if samples.early.contains(&id) {
                return None;
            }
            if let Some(book) = *lock(&self.book) {
                return Some(book);
            }
            if pages.iter().all(|page| samples.done.contains_key(page)) {
                let some: Vec<Tones> = pages.iter().filter_map(|page| samples.done[page]).collect();
                samples.done.clear();
                let common = (!some.is_empty()).then(|| Tones::common(&some));
                *lock(&self.book) = common;
                return common;
            }
            let left = PATIENCE.saturating_sub(began.elapsed());
            if left.is_zero() {
                samples.early.insert(id);
                return None;
            }
            let open = pages.iter().copied().find(|page| !samples.done.contains_key(page) && !samples.in_work.contains(page));
            samples = match open {
                Some(page) => {
                    samples.in_work.insert(page);
                    drop(samples);
                    self.sample(page, &load);
                    lock(&self.samples)
                }
                // Others are busy with the rest.
                None => self.sampled.wait_timeout(samples, left).unwrap_or_else(PoisonError::into_inner).0,
            };
        }
    }

    /// Takes a look at a page, which may take a while.
    fn sample(&self, page: u32, load: &impl Fn(u32, Detail) -> Option<Decoded>) {
        let mut claim = Claim { polisher: self, page, found: None };
        let known = lock(&self.known).get(&page).copied();
        let tones = known.or_else(|| load(page, Detail::Fit(700, 700))?.frames.first().map(|(pixels, _)| self.tones(page, pixels)));
        claim.found = tones.filter(|tones| tones.range.is_some());
    }
    fn tones(&self, id: u32, pixels: &Pixels) -> Tones {
        if let Some(tones) = lock(&self.known).get(&id) {
            return *tones;
        }
        let tones = Tones::of(pixels);
        // Another thread may have seen the same picture in another size. Both have to come to the same result.
        *lock(&self.known).entry(id).or_insert(tones)
    }
}

fn recolor(pixels: &mut Pixels, tables: &[[u8; 256]; 3]) {
    for [b, g, r, a] in pixels.data.as_chunks_mut::<4>().0 {
        match *a {
            255 => {
                for (value, table) in [b, g, r].into_iter().zip(tables) {
                    *value = table[*value as usize];
                }
            }
            0 => {}
            // The colors have been multiplied with it.
            alpha => {
                let alpha = alpha as u32;
                for (value, table) in [b, g, r].into_iter().zip(tables) {
                    let plain = (*value as u32 * 255 / alpha).min(255);
                    *value = (table[plain as usize] as u32 * alpha / 255) as u8;
                }
            }
        }
    }
}

/// Adds what makes a point different from those around it once more. That is done for the brightness only, because colors
/// of scans are full of noise. `gain` says how much stronger the noise has become already.
fn sharpen(pixels: &mut Pixels, sharpness: Sharpness, gain: f32) {
    // Differences that are smaller are noise, too, or the grain of the paper.
    let quiet = (gain.max(1.0) * 3.0 * 16.0) as i32;
    /// More would leave bright and dark seams.
    const MOST: i32 = 64;
    let strength = match sharpness {
        Sharpness::None => return,
        Sharpness::Small => 110,
        Sharpness::Usual => 220,
        Sharpness::Large => 400,
    };
    let (w, h) = (pixels.width as usize, pixels.height as usize);
    if w == 0 || h == 0 {
        return;
    }
    let row = w * 4;
    // With one more point at both ends, which is the same as the one next to it.
    let read = |data: &[u8], y: usize, lights: &mut [i32]| {
        for (light, [b, g, r, _]) in lights[1..].iter_mut().zip(data[y * row..][..row].as_chunks::<4>().0) {
            *light = (*b as i32 * 29 + *g as i32 * 150 + *r as i32 * 77) >> 8;
        }
        (lights[0], lights[w + 1]) = (lights[1], lights[w]);
    };
    let [mut above, mut here, mut below, mut sums] = [0; 4].map(|zero| vec![zero; w + 2]);
    read(&pixels.data, 0, &mut here);
    above.copy_from_slice(&here);
    for y in 0..h {
        // Nothing below has been touched yet.
        if y + 1 < h {
            read(&pixels.data, y + 1, &mut below);
        } else {
            below.copy_from_slice(&here);
        }
        for (((sum, a), b), c) in sums.iter_mut().zip(&above).zip(&here).zip(&below) {
            *sum = a + 2 * b + c;
        }
        let around = sums.windows(3).map(|s| s[0] + 2 * s[1] + s[2]);
        for (([b, g, r, a], light), around) in pixels.data[y * row..][..row].as_chunks_mut::<4>().0.iter_mut().zip(&here[1..]).zip(around) {
            let apart = light * 16 - around;
            let apart = apart - apart.clamp(-quiet, quiet);
            let more = if *a == 255 { ((apart * strength) >> 12).clamp(-MOST, MOST) } else { 0 };
            for value in [b, g, r] {
                *value = (*value as i32 + more).clamp(0, 255) as u8;
            }
        }
        std::mem::swap(&mut above, &mut here);
        std::mem::swap(&mut here, &mut below);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOK: Look = Look { contrast: Amount::Usual, sharpness: Sharpness::None, is_book: true };
    const PHOTO: Look = Look { is_book: false, ..BOOK };

    /// Red, green and blue of every point.
    fn picture(w: u32, h: u32, color: impl Fn(u32, u32) -> [u8; 3]) -> Pixels {
        let data = (0..w * h).map(|i| color(i % w, i / w)).flat_map(|[r, g, b]| [b, g, r, 255]).collect();
        Pixels { width: w, height: h, data }
    }

    /// Lines of "text" on paper, both with some noise.
    fn page(paper: [u8; 3], ink: [u8; 3]) -> Pixels {
        picture(300, 400, |x, y| {
            let is_ink = y % 20 < 6 && (x / 3) % 3 == 0 && (40..260).contains(&x);
            let noise = (x * 7 + y * 13) % 5;
            (if is_ink { ink } else { paper }).map(|c| c.saturating_sub(noise as u8))
        })
    }

    fn at(pixels: &Pixels, x: u32, y: u32) -> [u8; 3] {
        let p = &pixels.data[((y * pixels.width + x) * 4) as usize..];
        [p[2], p[1], p[0]]
    }

    fn decoded(pixels: Pixels) -> Decoded {
        Decoded { width: pixels.width, height: pixels.height, frames: vec![(pixels, 0.0)], content: None, is_ink: false, is_short: false, is_drawing: false, reel: None }
    }

    /// The first page of a book that consists of these.
    fn improved(pages: &[Pixels], look: Look) -> Pixels {
        let mut first = decoded(pages[0].clone());
        let numbers: Vec<u32> = (0..pages.len() as u32).collect();
        Polisher::default().improve(&mut first, (0, Detail::Full), look, &numbers, |id, _| Some(decoded(pages[id as usize].clone())));
        first.frames.remove(0).0
    }

    const PAPER: (u32, u32) = (150, 13);
    const INK: (u32, u32) = (154, 202);

    #[test]
    fn faded_pages_become_black_and_white() {
        for (paper, ink) in [([228, 214, 184], [98, 90, 74]), ([205, 203, 200], [70, 70, 72]), ([236, 238, 246], [110, 112, 120])] {
            let faded = page(paper, ink);
            assert_eq!((at(&faded, PAPER.0, PAPER.1)[0] > paper[0] - 5, at(&faded, INK.0, INK.1)[0] <= ink[0]), (true, true));
            for look in [BOOK, PHOTO] {
                let clear = improved(std::slice::from_ref(&faded), look);
                let (paper, ink) = (at(&clear, PAPER.0, PAPER.1), at(&clear, INK.0, INK.1));
                assert!(paper.iter().all(|c| *c >= 250) && ink.iter().all(|c| *c <= 25), "{paper:?} {ink:?}");
            }
            // Less of it goes only a part of the way, and more of it is never less.
            let slightly = improved(std::slice::from_ref(&faded), Look { contrast: Amount::Small, ..BOOK });
            let strongly = improved(&[faded], Look { contrast: Amount::Large, ..BOOK });
            let ink = [&slightly, &strongly].map(|p| at(p, INK.0, INK.1)[0]);
            assert!(ink[0] > 30 && ink[0] < 75 && ink[1] <= 15, "{ink:?}");
        }
    }

    #[test]
    fn clean_pages_hardly_change() {
        let mut clean = page([255; 3], [4; 3]);
        // A gray and a red area.
        for (x, color) in [(100, [128, 128, 128]), (200, [30, 40, 200])] {
            for y in 100..180 {
                for x in x..x + 60 {
                    clean.data[((y * 300 + x) * 4) as usize..][..3].copy_from_slice(&color);
                }
            }
        }
        let clear = improved(std::slice::from_ref(&clean), BOOK);
        for (x, y) in [PAPER, INK, (120, 150), (230, 150)] {
            let (before, after) = (at(&clean, x, y), at(&clear, x, y));
            assert!(before.iter().zip(after).all(|(a, b)| a.abs_diff(b) <= 20), "{before:?} {after:?}");
        }
    }

    #[test]
    fn pages_without_paper_are_treated_like_the_others() {
        let usual = page([224, 212, 186], [90, 82, 70]);
        // A face from edge to edge, and a night.
        let face = picture(300, 400, |x, y| if (x / 4 + y / 4) % 9 == 0 { [90, 60, 50] } else { [236, 190, 160] });
        let night = picture(300, 400, |x, y| if (x / 4 + y / 4) % 9 == 0 { [120, 120, 140] } else { [96, 88, 84] });
        let book = |first: &Pixels| improved(&[first.clone(), usual.clone(), usual.clone(), usual.clone()], BOOK);
        let [_, _, blue] = at(&book(&face), 150, 200);
        assert!(blue < 235, "{blue}");
        // It was never darker than the ink of the others.
        assert!(at(&book(&night), 150, 200).iter().all(|c| *c < 30));
        // The paper of a page may be a little darker than that of the others.
        let darker = page([206, 194, 168], [84, 76, 64]);
        assert!(at(&book(&darker), PAPER.0, PAPER.1).iter().all(|c| *c >= 250));
        // Without any paper in the whole book, nothing has to become bright.
        let clear = improved(&[night.clone(), night.clone(), night.clone()], BOOK);
        assert!(at(&clear, 150, 200).iter().zip(at(&night, 150, 200)).all(|(now, before)| *now < before));
    }

    #[test]
    fn photos_keep_their_colors() {
        // A dull evening with a blue sky, and lots of different grays below it.
        let dull = picture(300, 400, |x, y| if y < 150 { [130, 150, 190] } else { [(60 + (x + y) % 90) as u8; 3] });
        let clear = improved(&[dull], PHOTO);
        let ([r, g, b], ground) = (at(&clear, 100, 80), at(&clear, 150, 300));
        assert!(b > g && g > r && b - r > 50, "{r} {g} {b}");
        assert!(ground[0] == ground[1] && ground[1] == ground[2]);
        // What is dark on purpose does not become as bright as day.
        let night = improved(&[picture(300, 400, |x, y| [(8 + (x * y) % 40) as u8; 3])], PHOTO);
        assert!(night.data.as_chunks::<4>().0.iter().all(|p| p[0] < 80));
    }

    #[test]
    fn lines_become_sharper_and_noise_does_not() {
        let soft = |x: u32| [200, 200, 180, 120, 60, 40, 40, 40][x.min(7) as usize];
        let sharpened = |sharpness, noise: u32| {
            let mut pixels = picture(40, 20, |x, y| [(soft(x) + if x > 20 { (x + y) % 2 * noise } else { 0 }) as u8; 3]);
            sharpen(&mut pixels, sharpness, 1.0);
            pixels
        };
        let row = |pixels: &Pixels| (0..8).map(|x| at(pixels, x, 10)[0]).collect::<Vec<_>>();
        assert_eq!(row(&sharpened(Sharpness::None, 0)), [200, 200, 180, 120, 60, 40, 40, 40]);
        let steps = [Sharpness::Small, Sharpness::Usual, Sharpness::Large].map(|s| row(&sharpened(s, 0)));
        // The further from the middle, the more there is to add. The middle itself and even areas stay the same.
        assert!(steps.windows(2).all(|s| s[1][2] > s[0][2] && s[1][4] < s[0][4]) && steps[0][2] > 180, "{steps:?}");
        assert!(steps.iter().all(|s| s[3] == 120 && s[0] == 200 && s[7] == 40), "{steps:?}");
        let noisy = sharpened(Sharpness::Large, 2);
        assert!((25..39).all(|x| (40..=42).contains(&at(&noisy, x, 10)[0])));
        // Both ends of the picture are like everything else.
        assert_eq!((at(&noisy, 39, 0)[0], at(&noisy, 39, 19)[0]), (42, 40));
    }

    #[test]
    fn whatever_is_there_can_be_improved() {
        for (w, h) in [(0, 0), (1, 1), (1, 9), (9, 1), (2, 2), (40, 30)] {
            for look in [BOOK, PHOTO].map(|l| Look { sharpness: Sharpness::Large, ..l }) {
                let clear = improved(&[picture(w, h, |x, y| [(x * 9) as u8, (y * 9) as u8, 200])], look);
                assert_eq!(clear.data.len(), (w * h * 4) as usize);
            }
        }
        // Colors are never brighter than their transparency allows.
        let mut glass = page([220; 3], [90; 3]);
        for (i, pixel) in glass.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let alpha = (i % 256) as u32;
            *pixel = [(pixel[0] as u32 * alpha / 255) as u8, (pixel[1] as u32 * alpha / 255) as u8, (pixel[2] as u32 * alpha / 255) as u8, alpha as u8];
        }
        let clear = improved(std::slice::from_ref(&glass), Look { sharpness: Sharpness::Large, ..PHOTO });
        for (before, after) in glass.data.as_chunks::<4>().0.iter().zip(clear.data.as_chunks::<4>().0) {
            assert!(before[3] == after[3] && after[..3].iter().all(|c| *c <= after[3]));
        }
        // Pages that cannot be read do not matter.
        let mut lonely = decoded(page([220, 210, 180], [90; 3]));
        Polisher::default().improve(&mut lonely, (0, Detail::Full), BOOK, &[1, 2], |_, _| None);
    }

    #[test]
    fn a_book_of_one_page_becomes_clear_as_well() {
        let faded = page([228, 214, 184], [98, 90, 74]);
        let alone = improved(std::slice::from_ref(&faded), PHOTO);
        let improve = |polisher: &Polisher, pages: &[u32], load: &dyn Fn(u32) -> Option<Decoded>| {
            let mut first = decoded(faded.clone());
            polisher.improve(&mut first, (0, Detail::Full), BOOK, pages, |id, _| load(id));
            first.frames.remove(0).0
        };
        let polisher = Polisher::default();
        assert!(improve(&polisher, &[], &|_| None).data == alone.data && alone.data != faded.data);

        // Pages that could not be read once are asked for again, but not after they have been.
        let asked = std::cell::Cell::new(0);
        let other = page([200, 190, 160], [60, 56, 48]);
        assert!(improve(&polisher, &[1, 2], &|_| None).data == alone.data && lock(&polisher.book).is_none());
        for _ in 0..2 {
            improve(&polisher, &[1, 2], &|_| {
                asked.set(asked.get() + 1);
                Some(decoded(other.clone()))
            });
        }
        assert!(asked.get() == 2 && lock(&polisher.book).is_some());
    }

    /// Several threads begin with a book at the same time.
    #[test]
    fn samples_are_shared_and_nobody_holds_a_lock_meanwhile() {
        let (faded, polisher) = (page([228, 214, 184], [98, 90, 74]), Polisher::default());
        let asked = Mutex::new(Vec::new());
        let results: Vec<Pixels> = std::thread::scope(|scope| {
            let work = |id: u32| {
                let mut one = decoded(faded.clone());
                polisher.improve(&mut one, (id, Detail::Full), BOOK, &[10, 11, 12, 13], |page, _| {
                    // This would never end if the thread had one of them already.
                    drop((lock(&polisher.samples), lock(&polisher.book)));
                    lock(&asked).push(page);
                    std::thread::sleep(Duration::from_millis(20));
                    Some(decoded(faded.clone()))
                });
                one.frames.remove(0).0
            };
            let threads: Vec<_> = (0..4).map(|id| scope.spawn(move || work(id))).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        let mut asked = asked.into_inner().unwrap();
        asked.sort_unstable();
        assert_eq!(asked, [10, 11, 12, 13]);
        assert!(results.iter().all(|pixels| pixels.data == results[0].data) && lock(&polisher.book).is_some());
    }

    #[test]
    fn a_page_does_not_wait_for_slow_samples() {
        let polisher = Polisher::default();
        // On its own, a face is no paper. Among pages of a book it is treated like them.
        let face = picture(300, 400, |x, y| if (x / 4 + y / 4) % 9 == 0 { [90, 60, 50] } else { [236, 190, 160] });
        let usual = page([224, 212, 186], [90, 82, 70]);
        let improve = |id: u32, wait: Duration| {
            let mut one = decoded(face.clone());
            polisher.improve(&mut one, (id, Detail::Full), BOOK, &[10, 11, 12], |_, _| {
                std::thread::sleep(wait);
                Some(decoded(usual.clone()))
            });
            one.frames.remove(0).0
        };
        // It has only seen the first one, and the next picture goes on from there.
        let first = improve(0, PATIENCE);
        assert!(lock(&polisher.book).is_none() && lock(&polisher.samples).done.len() == 1);
        let second = improve(1, Duration::ZERO);
        assert!(lock(&polisher.book).is_some() && second.data != first.data);
        // Its colors do not change any more.
        assert!(improve(0, Duration::ZERO).data == first.data);
    }

    #[test]
    fn a_sample_that_breaks_something_is_left_out() {
        let polisher = Polisher::default();
        let faded = page([228, 214, 184], [98, 90, 74]);
        let improve = |breaks: bool| {
            let mut one = decoded(faded.clone());
            polisher.improve(&mut one, (0, Detail::Full), BOOK, &[1, 2], |id, _| {
                assert!(!breaks || id != 1, "broken on purpose");
                Some(decoded(faded.clone()))
            });
        };
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| improve(true))).is_err());
        assert!(lock(&polisher.samples).in_work.is_empty());
        improve(false);
        assert!(lock(&polisher.book).is_some());
    }

    #[test]
    fn some_things_are_left_alone() {
        let faded = page([228, 214, 184], [98, 90, 74]);
        let mut animation = decoded(faded.clone());
        animation.frames.push((faded.clone(), 0.1));
        let polisher = Polisher::default();
        polisher.improve(&mut animation, (0, Detail::Full), BOOK, &[], |_, _| None);
        assert!(animation.frames.iter().all(|(pixels, _)| pixels.data == faded.data));
        let mut small = decoded(faded.clone());
        polisher.improve(&mut small, (0, Detail::Thumb(50)), BOOK, &[], |_, _| None);
        assert!(small.frames[0].0.data == faded.data);
    }

    /// Whoever enlarges a page must not see how its colors change.
    #[test]
    fn a_page_looks_the_same_in_every_size() {
        let (small, large) = (page([228, 214, 184], [98, 90, 74]), page([222, 208, 178], [110, 104, 90]));
        let polisher = Polisher::default();
        let show = |pixels: &Pixels, detail| {
            let mut decoded = decoded(pixels.clone());
            polisher.improve(&mut decoded, (7, detail), PHOTO, &[], |_, _| None);
            decoded.frames.remove(0).0
        };
        let first = show(&small, Detail::Fit(300, 300));
        show(&large, Detail::Full);
        assert_eq!(lock(&polisher.known).len(), 1);
        assert!(show(&small, Detail::Fit(200, 200)).data == first.data);
    }
}
