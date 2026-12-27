//! Turning the pages of a book: a sheet of paper that bends while it goes over, seen from above.

use std::f32::consts::PI;

use windows_numerics::Matrix4x4;

use crate::gfx::{Canvas, Color, Image, Pixels, Rect};

/// How long it usually takes.
pub const SECONDS: f64 = 0.46;
/// The bent sheet consists of this many flat strips.
const STRIPS: usize = 40;

/// Pages as they are lying on the screen.
#[derive(Clone)]
pub struct Scene {
    pub image: Image,
    pub rect: Rect,
    /// Where the left and the right page meet. `None` for a single page.
    pub spine: Option<f32>,
}

impl Scene {
    pub fn draw(&self, c: &Canvas) {
        c.image_part(&self.image, self.rect, 1.0, true);
    }

    /// What lies left or right of a line, which is where it is bound.
    fn part(&self, left: bool, spine: f32) -> Option<Page> {
        let (from, to) = if left { (self.rect.x, spine) } else { (spine, self.rect.right()) };
        let pixels = self.image.width / self.rect.w;
        (to - from > 1.0).then(|| Page {
            image: self.image.clone(),
            columns: ((from - self.rect.x) * pixels, (to - self.rect.x) * pixels),
            rect: Rect::new(from, self.rect.y, to - from, self.rect.h),
            spine,
        })
    }

    fn whole(&self, spine: f32) -> Page {
        Page { image: self.image.clone(), columns: (0.0, self.image.width), rect: self.rect, spine }
    }
}

struct Page {
    image: Image,
    /// Columns of the image that belong to it.
    columns: (f32, f32),
    /// Its place when the book is bound at `spine`. It moves along with the spine.
    rect: Rect,
    spine: f32,
}

impl Page {
    fn is_larger_than(&self, other: &Page) -> bool {
        self.rect.w > other.rect.w * 1.01 || self.rect.h > other.rect.h * 1.01
    }
}

/// A sheet on its way from one side to the other.
pub struct Flip {
    since: f64,
    seconds: f64,
    leftward: bool,
    /// The sheet comes back from the other side.
    reverse: bool,
    /// Moves when a single page in the middle of the window becomes a pair.
    spine: (f32, f32),
    front: Page,
    /// Blank paper if there is nothing to show.
    back: Option<Page>,
    /// Lies below the sheet at first.
    revealed: Option<Page>,
    /// Lies where the sheet ends up.
    covered: Option<Page>,
    /// Black with more and more opacity from left to right.
    shades: Image,
    paper: Image,
    /// Without a graphics card, all these strips would take longer than there is time for. Then one side moves away and
    /// the other one follows it.
    plain: Option<(Scene, Scene)>,
}

impl Flip {
    /// Starts at `since` and takes some seconds.
    pub fn new(c: &Canvas, old: &Scene, new: &Scene, forward: bool, right_to_left: bool, (since, seconds): (f64, f64)) -> Option<Flip> {
        let is_plain = c.is_software();
        let flip = Flip::bent(c, old, new, forward, right_to_left, (since, if is_plain { seconds * 0.5 } else { seconds }))?;
        Some(Flip { plain: is_plain.then(|| (old.clone(), new.clone())), ..flip })
    }

    fn bent(c: &Canvas, old: &Scene, new: &Scene, forward: bool, right_to_left: bool, (since, seconds): (f64, f64)) -> Option<Flip> {
        let paper = c.upload(&Pixels { width: 1, height: 1, data: vec![0xE2, 0xE8, 0xEB, 255] })?;
        let shades = c.upload(&Pixels { width: 256, height: 1, data: (0..=255).flat_map(|a| [0, 0, 0, a]).collect() })?;
        if old.spine.is_none() && new.spine.is_none() {
            // Single pages lie on top of each other like in a notepad, bound at the side where reading begins.
            let (sheet, other) = if forward { (old, new) } else { (new, old) };
            let spine = if right_to_left { sheet.rect.right() } else { sheet.rect.x };
            return Some(Flip {
                since,
                seconds,
                leftward: !right_to_left,
                reverse: !forward,
                spine: (spine, spine),
                front: sheet.whole(spine),
                back: None,
                revealed: Some(other.whole(spine)),
                covered: None,
                shades,
                paper,
                plain: None,
            });
        }
        let leftward = forward != right_to_left;
        // A single page is always on the sheet that turns, so it leaves from one side and arrives at the other.
        let (from, to) = (
            old.spine.unwrap_or(if leftward { old.rect.x } else { old.rect.right() }),
            new.spine.unwrap_or(if leftward { new.rect.right() } else { new.rect.x }),
        );
        Some(Flip {
            since,
            seconds,
            leftward,
            reverse: false,
            spine: (from, to),
            front: old.part(!leftward, from)?,
            back: new.part(leftward, to),
            revealed: new.part(!leftward, to),
            covered: old.part(leftward, from),
            shades,
            paper,
            plain: None,
        })
    }

    /// Pages of another color than white have a back that looks like them.
    pub fn on_paper(self, c: &Canvas, color: Color) -> Option<Flip> {
        let data = [color.b, color.g, color.r, 1.0].map(|part| (part * 255.0).round() as u8).to_vec();
        Some(Flip { paper: c.upload(&Pixels { width: 1, height: 1, data })?, ..self })
    }

    pub fn is_over(&self, now: f64) -> bool {
        now - self.since >= self.seconds
    }

    /// Both pages side by side, of which the window shows more and more of the new one.
    fn slide(&self, c: &Canvas, view: Rect, (old, new): &(Scene, Scene), passed: f32) {
        // Turning back, the sheet starts on the other side.
        let way = if self.leftward != self.reverse { view.w } else { -view.w };
        let gone = c.snap(way * smooth(passed));
        c.clip(view, || {
            for (scene, by) in [(old, -gone), (new, c.snap(way) - gone)] {
                Scene { rect: scene.rect.moved(by, 0.0), ..scene.clone() }.draw(c);
            }
        });
    }

    pub fn draw(&self, c: &Canvas, view: Rect, now: f64) {
        let passed = ((now - self.since) / self.seconds).clamp(0.0, 1.0) as f32;
        if let Some(scenes) = &self.plain {
            return self.slide(c, view, scenes, passed);
        }
        let turned = if self.reverse { 1.0 - passed } else { passed };
        let spine = self.spine.0 + (self.spine.1 - self.spine.0) * smooth(passed);

        // Pages that would stick out from below the sheet come and go gently.
        let back = self.back.as_ref();
        let flat = |page: &Option<Page>, over: &Page, shown: f32| {
            if let Some(page) = page {
                let opacity = if page.is_larger_than(over) { (shown * 4.0).min(1.0) } else { 1.0 };
                c.image_columns(&page.image, page.columns, page.rect.moved(spine - page.spine, 0.0), opacity);
            }
        };
        flat(&self.revealed, &self.front, turned);
        flat(&self.covered, back.unwrap_or(&self.front), 1.0 - turned);

        // The sheet takes on the size of the page on its back while it goes over.
        let (a, b, t) = (self.front.rect, back.unwrap_or(&self.front).rect, smooth(turned));
        let (w, h, top) = (a.w + (b.w - a.w) * t, a.h + (b.h - a.h) * t, a.y + (b.y - a.y) * t);
        let sign = if self.leftward { 1.0 } else { -1.0 };
        let points = outline(turned).map(|(x, z)| (sign * x * w, z * w));
        let eye = Eye { x: spine, y: view.cy(), distance: w.max(h) * 3.0 };

        let height = points.iter().map(|p| p.1).fold(0.0, f32::max) / w;
        for side in [1.0, -1.0] {
            // From where the sheet ends on the screen, the shadow gets weaker with the distance.
            let edge = points.iter().map(|p| eye.sees(*p) * side).fold(0.0, f32::max);
            let lying = if side == sign { &self.revealed } else { &self.covered };
            let Some(page) = lying else { continue };
            let length = w * (0.04 + 0.55 * height);
            let start = spine + edge * side;
            let place = page.rect.moved(spine - page.spine, 0.0);
            let area = Rect::new(if side > 0.0 { start } else { start - length }, place.y, length, place.h).intersect(place);
            // The side that the sheet does not lean over only loses some light.
            let deepest = if edge > 1.0 { 0.42 } else { 0.22 };
            let strength = deepest * (height * 1.8).min(1.0);
            let stops = [(0.0, strength), (0.35, strength * 0.42), (1.0, 0.0)].map(|(at, a)| (at, Color::BLACK.alpha(a)));
            c.gradient(area, 0.0, (start, 0.0), (start + length * side, 0.0), &stops);
        }

        // A sheet with nothing on its back has nowhere to land, so it vanishes on the way.
        let opacity = if back.is_none() { 1.0 - smooth(((turned - 0.62) / 0.33).clamp(0.0, 1.0)) } else { 1.0 };
        if opacity >= 1.0 {
            self.sheet(c, turned, &points, &eye, (w, h, top));
        } else if opacity > 0.0 {
            c.layer(view, 0.0, opacity, || self.sheet(c, turned, &points, &eye, (w, h, top)));
        }
    }

    fn sheet(&self, c: &Canvas, turned: f32, points: &[(f32, f32); STRIPS + 1], eye: &Eye, (w, h, top): (f32, f32, f32)) {
        let length = w / STRIPS as f32;
        let seen = |i: usize| if i < STRIPS { eye.sees(points[i + 1]) - eye.sees(points[i]) } else { 0.0 };
        // The outer strips lie on top of the inner ones.
        for i in 0..STRIPS {
            let (a, b) = (points[i], points[i + 1]);
            // Each reaches a pixel below the next one, so that nothing shines through between them. Where the paper
            // turns back, it would stick out instead.
            let reach = if seen(i) * seen(i + 1) > 0.0 { seen(i + 1).abs().min(1.2 / c.scale) } else { 0.0 };
            let more = (1.0 + reach / seen(i).abs().max(0.02)).min(4.0).min((STRIPS - i) as f32);
            let end = (a.0 + (b.0 - a.0) * more, a.1 + (b.1 - a.1) * more);
            let (from, to) = (i as f32 / STRIPS as f32, (i as f32 + more) / STRIPS as f32);
            let right_hand = eye.sees(b) > eye.sees(a);
            let page = if right_hand == self.leftward { Some(&self.front) } else { self.back.as_ref() };
            let size = (length * more, h);
            let place = if right_hand { eye.place(a, end, top) } else { eye.place(end, a, top) };
            match page {
                Some(page) => {
                    let (left, right) = page.columns;
                    let columns = right - left;
                    // Pages on the right are bound at their left edge and the other way round.
                    let part = if right_hand { (left + from * columns, left + to * columns) } else { (right - to * columns, right - from * columns) };
                    c.image_in_space(&page.image, part, size, &place, 1.0);
                }
                None => c.image_in_space(&self.paper, (0.0, 1.0), size, &place, 1.0),
            }
        }
        // Paper that stands upright gets the least light. The numbers are columns of the shades.
        let dark = |i: usize| 0.5 + 255.0 * 0.40 * direction(turned, i as f32 / STRIPS as f32).sin().powi(2);
        c.hard_edged(|| {
            for i in 0..STRIPS {
                let (a, b, from, to) = (points[i], points[i + 1], dark(i), dark(i + 1));
                let (place, columns) = if from <= to { (eye.place(a, b, top), (from, to)) } else { (eye.place(b, a, top), (to, from)) };
                if columns.1 > 1.0 {
                    c.image_in_space(&self.shades, (columns.0, columns.1.max(columns.0 + 0.05)), (length, h), &place, 1.0);
                }
            }
        });
    }
}

fn smooth(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

/// Cross-section of the sheet: distance from the spine towards the side where it started, and height above the
/// table, for a page of width 1.
fn outline(turned: f32) -> [(f32, f32); STRIPS + 1] {
    let mut points = [(0.0, 0.0); STRIPS + 1];
    for i in 0..STRIPS {
        let angle = direction(turned, (i as f32 + 0.5) / STRIPS as f32);
        let (x, z) = points[i];
        points[i + 1] = (x + angle.cos() / STRIPS as f32, z + angle.sin() / STRIPS as f32);
    }
    points
}

/// Which way the paper goes at some distance from the spine: 0 lies flat where it started, π on the other side.
/// The outer edge is ahead, because that is where a hand would hold it.
fn direction(turned: f32, distance: f32) -> f32 {
    const LAG: f32 = 0.34;
    let own = (turned * (1.0 + LAG) - LAG * (1.0 - distance)).clamp(0.0, 1.0);
    PI * smooth(own)
}

/// Looks down at the book from above its spine.
struct Eye {
    x: f32,
    y: f32,
    distance: f32,
}

impl Eye {
    /// Distance from the spine on the screen for a point at some height. Higher means closer to the eye.
    fn sees(&self, point: (f32, f32)) -> f32 {
        point.0 / (1.0 - point.1 / self.distance)
    }

    /// Turns positions on a flat strip into positions on the screen. The strip begins at `from` with its left edge.
    fn place(&self, from: (f32, f32), to: (f32, f32), top: f32) -> Matrix4x4 {
        let length = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt().max(1e-6);
        let (cos, sin) = ((to.0 - from.0) / length, (to.1 - from.1) / length);
        let (d, w) = (self.distance, 1.0 - from.1 / self.distance);
        Matrix4x4 {
            m11: cos - self.x * sin / d,
            m12: -self.y * sin / d,
            m13: 0.0,
            m14: -sin / d,
            m21: 0.0,
            m22: 1.0,
            m23: 0.0,
            m24: 0.0,
            m31: 0.0,
            m32: 0.0,
            m33: 1.0,
            m34: 0.0,
            m41: self.x * w + from.0,
            m42: self.y * w + top - self.y,
            m43: 0.0,
            m44: w,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sheet_starts_and_ends_flat() {
        for (turned, side) in [(0.0, 1.0), (1.0, -1.0)] {
            for (i, (x, z)) in outline(turned).into_iter().enumerate() {
                assert!((x - side * i as f32 / STRIPS as f32).abs() < 1e-4 && z.abs() < 1e-4);
            }
        }
        // On the way it never goes below the table, and the outer edge arrives first.
        for step in 1..20 {
            let turned = step as f32 / 20.0;
            assert!(outline(turned).iter().all(|(_, z)| *z >= 0.0));
            assert!(direction(turned, 1.0) >= direction(turned, 0.0));
        }
    }

    #[test]
    fn perspective_keeps_the_table_in_place() {
        let eye = Eye { x: 500.0, y: 400.0, distance: 2000.0 };
        let see = |m: &Matrix4x4, x: f32, y: f32| {
            let w = x * m.m14 + y * m.m24 + m.m44;
            ((x * m.m11 + y * m.m21 + m.m41) / w, (x * m.m12 + y * m.m22 + m.m42) / w)
        };
        let flat = eye.place((100.0, 0.0), (150.0, 0.0), 30.0);
        assert_eq!(see(&flat, 0.0, 0.0), (600.0, 30.0));
        assert_eq!(see(&flat, 50.0, 200.0), (650.0, 230.0));
        // Straight above the spine only the size changes.
        let high = eye.place((0.0, 1000.0), (0.0, 1000.0), 300.0);
        let (x, y) = see(&high, 0.0, 0.0);
        assert!((x - 500.0).abs() < 1e-3 && (y - 200.0).abs() < 1e-3, "{x} {y}");
        assert_eq!(eye.sees((100.0, 1000.0)), 200.0);
    }

    /// At both ends the animation must look exactly like the pages at rest, or they would jump.
    #[test]
    fn begins_and_ends_with_the_pages_at_rest() {
        let c = Canvas::offscreen(300.0, 200.0, 1.5).unwrap();
        let view = Rect::new(0.0, 0.0, 300.0, 200.0);
        // Different colors in every corner of every page.
        let paint = |rect: Rect, seed: u32, spine: Option<f32>| {
            c.begin(Color::BLACK);
            let image = c.record(rect, || {
                for (i, (dx, dy)) in [(0.0, 0.0), (0.5, 0.0), (0.0, 0.5), (0.5, 0.5)].into_iter().enumerate() {
                    let color = Color::hex((seed + i as u32 * 0x2B).wrapping_mul(0x9E3779) & 0xFFFFFF);
                    c.fill(Rect::new(rect.x + rect.w * dx, rect.y + rect.h * dy, rect.w / 2.0, rect.h / 2.0), 0.0, color);
                }
            });
            c.end(false).unwrap();
            Scene { image: image.unwrap(), rect, spine }
        };
        let show = |draw: &dyn Fn()| {
            c.begin(Color::BLACK);
            draw();
            c.end(false).unwrap();
            c.read_pixels().unwrap().data
        };
        let pair = |seed| paint(Rect::new(50.0, 20.0, 200.0, 160.0), seed, Some(150.0));
        let single = |seed| paint(Rect::new(100.0, 20.0, 100.0, 160.0), seed, None);
        let cases = [(pair(1), pair(2)), (single(3), pair(4)), (pair(5), single(6)), (single(7), single(8))];
        for (i, (old, new)) in cases.iter().enumerate() {
            for (forward, right_to_left) in [(true, false), (false, false), (true, true), (false, true)] {
                // The way it is done with a graphics card and without one.
                for plain in [None, Some((old.clone(), new.clone()))] {
                    let is_plain = plain.is_some();
                    let flip = Flip { plain, ..Flip::bent(&c, old, new, forward, right_to_left, (0.0, SECONDS)).unwrap() };
                    for (time, scene) in [(0.0, old), (SECONDS, new)] {
                        let still = show(&|| scene.draw(&c));
                        let moving = show(&|| flip.draw(&c, view, time));
                        let wrong = still.iter().zip(&moving).filter(|(a, b)| a.abs_diff(**b) > 40).count();
                        // Only the edges may be smoothed differently.
                        assert!(wrong * 100 < still.len(), "case {i}, plain {is_plain}, forward {forward}, right to left {right_to_left}, at {time}: {wrong}");
                    }
                    let halfway = show(&|| flip.draw(&c, view, SECONDS / 2.0));
                    assert!(halfway != show(&|| old.draw(&c)));
                }
            }
        }
        drop(cases);
        drop(c);
        crate::gfx::shutdown();
    }
}
