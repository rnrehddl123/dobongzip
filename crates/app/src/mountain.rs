//! Dobongsan: the program's emblem, and the ridge that fills up while files are extracted.

use std::f32::consts::PI;

use crate::gfx::{shape, Canvas, Color, Rect, Shape};
use crate::theme::Theme;

/// Smooth line through control points (x and height between 0 and 1), as many short segments.
pub struct Ridge {
    line: Vec<(f32, f32)>,
}

impl Ridge {
    pub fn new(points: &[(f32, f32)]) -> Ridge {
        const STEPS: usize = 14;
        let at = |i: isize| points[i.clamp(0, points.len() as isize - 1) as usize];
        let mut line = Vec::with_capacity(points.len() * STEPS);
        for i in 0..points.len() as isize - 1 {
            let (a, b, c, d) = (at(i - 1), at(i), at(i + 1), at(i + 2));
            for step in 0..STEPS {
                let t = step as f32 / STEPS as f32;
                // Hermite curve with gentle tangents: rounded tops, no overshooting between them.
                let tangent = |p: (f32, f32), q: (f32, f32), r: (f32, f32)| {
                    let slope = (r.1 - p.1) / (r.0 - p.0).max(1e-4);
                    let peak = (q.1 - p.1) * (r.1 - q.1) <= 0.0;
                    if peak { 0.0 } else { slope * 0.8 }
                };
                let width = c.0 - b.0;
                let (m0, m1) = (tangent(a, b, c) * width, tangent(b, c, d) * width);
                let (t2, t3) = (t * t, t * t * t);
                let y = (2.0 * t3 - 3.0 * t2 + 1.0) * b.1 + (t3 - 2.0 * t2 + t) * m0 + (3.0 * t2 - 2.0 * t3) * c.1 + (t3 - t2) * m1;
                line.push((b.0 + width * t, y));
            }
        }
        line.push(*points.last().unwrap());
        Ridge { line }
    }

    /// The three granite towers: Seoninbong, Manjangbong and the summit, Jaunbong.
    pub fn climb() -> Ridge {
        Ridge::new(&[
            (0.00, 0.10),
            (0.07, 0.19),
            (0.12, 0.17),
            (0.20, 0.31),
            (0.255, 0.28),
            (0.33, 0.42),
            (0.375, 0.40),
            (0.44, 0.50),
            (0.485, 0.70),
            (0.52, 0.735),
            (0.555, 0.60),
            (0.60, 0.64),
            (0.635, 0.84),
            (0.67, 0.875),
            (0.705, 0.74),
            (0.745, 0.76),
            (0.785, 0.95),
            (0.82, 1.00),
            (0.86, 0.88),
            (0.895, 0.70),
            (0.93, 0.66),
            (0.97, 0.50),
            (1.00, 0.44),
        ])
    }

    /// Hazy range in the background.
    pub fn far() -> Ridge {
        Ridge::new(&[
            (0.00, 0.44),
            (0.09, 0.56),
            (0.17, 0.50),
            (0.27, 0.70),
            (0.34, 0.62),
            (0.45, 0.80),
            (0.52, 0.72),
            (0.63, 0.86),
            (0.74, 0.70),
            (0.84, 0.76),
            (0.92, 0.60),
            (1.00, 0.66),
        ])
    }

    /// Foothills in front.
    pub fn near() -> Ridge {
        Ridge::new(&[
            (0.00, 0.62),
            (0.10, 0.50),
            (0.22, 0.60),
            (0.36, 0.38),
            (0.50, 0.46),
            (0.62, 0.30),
            (0.76, 0.42),
            (0.88, 0.34),
            (1.00, 0.52),
        ])
    }

    /// Position of the summit of [`Ridge::climb`].
    pub const SUMMIT: f32 = 0.82;

    pub fn height(&self, x: f32) -> f32 {
        let i = self.line.partition_point(|p| p.0 < x).clamp(1, self.line.len() - 1);
        let (a, b) = (self.line[i - 1], self.line[i]);
        let t = ((x - a.0) / (b.0 - a.0).max(1e-6)).clamp(0.0, 1.0);
        a.1 + (b.1 - a.1) * t
    }

    /// Point on the ridge inside `area`.
    pub fn point(&self, area: Rect, x: f32) -> (f32, f32) {
        (area.x + area.w * x, area.bottom() - area.h * self.height(x))
    }

    /// The land below the ridge, filled down to `floor`.
    pub fn land(&self, area: Rect, floor: f32) -> Shape {
        let mut points: Vec<_> = self.line.iter().map(|p| (area.x + area.w * p.0, area.bottom() - area.h * p.1)).collect();
        points.push((area.right(), floor));
        points.push((area.x, floor));
        shape(|pen| pen.lines(&points, true))
    }

    /// The ridge line from the left edge up to `end`.
    pub fn path(&self, area: Rect, end: f32) -> Shape {
        let mut points: Vec<_> =
            self.line.iter().take_while(|p| p.0 < end).map(|p| (area.x + area.w * p.0, area.bottom() - area.h * p.1)).collect();
        points.push(self.point(area, end));
        shape(|pen| pen.lines(&points, false))
    }
}

/// Shapes of one mountain view, rebuilt only when its size changes.
#[derive(Default)]
pub struct Scenery {
    area: Rect,
    layers: Vec<Shape>,
}

impl Scenery {
    pub fn layers(&mut self, area: Rect, build: impl FnOnce(Rect) -> Vec<Shape>) -> &[Shape] {
        if self.area != area || self.layers.is_empty() {
            self.layers = build(area);
            self.area = area;
        }
        &self.layers
    }
}

/// Wide landscape for the start page. `lean` (-1..1) shifts the layers against each other.
pub fn landscape(c: &Canvas, t: &Theme, scenery: &mut Scenery, area: Rect, lean: f32, time: f64) {
    let floor = area.bottom() + 4.0;
    // Wider than visible, so that shifting never uncovers the edges.
    let layers = scenery.layers(area, |a| {
        let wide = |top: f32, height: f32| Rect::new(a.x - 30.0, a.y + a.h * top, a.w + 60.0, a.h * height);
        vec![Ridge::far().land(wide(0.22, 0.52), floor), Ridge::climb().land(wide(0.12, 0.80), floor), Ridge::near().land(wide(0.62, 0.46), floor)]
    });
    let sun = (area.x + area.w * 0.70 + lean * 3.0, area.y + area.h * 0.34);
    let breath = 1.0 + 0.03 * (time * 0.8).sin() as f32;
    let light = if t.dark { Color::hex(0xFFE3A0) } else { Color::hex(0xFFC75A) };
    c.glow(sun, area.h * 0.62 * breath, light.alpha(if t.dark { 0.16 } else { 0.38 }));
    c.circle(sun, area.h * 0.105, light.alpha(if t.dark { 0.80 } else { 0.95 }));

    // Each range is darkest at its ridge and dissolves into mist towards the valley.
    let paper = if t.dark { t.base } else { Color::WHITE };
    let shades: [[Color; 2]; 3] = if t.dark {
        [
            [t.glow2.mix(paper, 0.80), t.glow2.mix(paper, 0.94)],
            [t.glow1.mix(paper, 0.52), t.glow2.mix(paper, 0.90)],
            [t.glow1.mix(paper, 0.74), t.glow1.mix(paper, 0.93)],
        ]
    } else {
        [
            [t.glow2.mix(paper, 0.70), t.glow2.mix(paper, 0.90)],
            [t.glow1.mix(t.glow2, 0.35).mix(paper, 0.16), t.glow2.mix(paper, 0.80)],
            [Color::hex(0x0C8A72), Color::hex(0x0B8794).mix(paper, 0.45)],
        ]
    };
    let spans = [(0.22, 0.80), (0.10, 0.86), (0.70, 1.05)];
    for (i, layer) in layers.iter().enumerate() {
        let shift = lean * [4.0, 9.0, 18.0][i];
        let (from, to) = (area.y + area.h * spans[i].0, area.y + area.h * spans[i].1);
        c.transformed(1.0, (0.0, 0.0), (shift, 0.0), || {
            let stops = [(0.0, shades[i][0]), (1.0, shades[i][1])];
            c.shape_gradient(layer, (area.x + area.w * 0.55, from), (area.x + area.w * 0.45, to), &stops);
        });
    }
}

/// The program icon.
pub fn emblem(c: &Canvas, rect: Rect) {
    let s = rect.w / 64.0;
    let small = rect.w * c.scale < 28.0;
    let at = |x: f32, y: f32| (rect.x + x * s, rect.y + y * s);
    let radius = 14.5 * s;
    c.gradient(rect, radius, at(6.0, 0.0), at(58.0, 64.0), &[(0.0, Color::hex(0x35D9A0)), (0.55, Color::hex(0x12A58C)), (1.0, Color::hex(0x0A6F86))]);
    c.layer(rect, radius, 1.0, || {
        let sun = at(47.0, 17.0);
        c.glow(sun, 17.0 * s, Color::hex(0xFFF1B8).alpha(0.75));
        c.circle(sun, 5.6 * s, Color::hex(0xFFE58A));

        // Two layers of rock with rounded granite tops.
        let back = Ridge::new(&[(0.0, 0.42), (0.14, 0.60), (0.24, 0.56), (0.36, 0.78), (0.50, 0.66), (0.70, 0.90), (0.84, 0.70), (1.0, 0.56)]);
        c.shape(&back.land(Rect::new(rect.x, rect.y + 14.0 * s, rect.w, 50.0 * s), rect.bottom()), Color::WHITE.alpha(0.30));
        let front = Ridge::new(&[
            (0.00, 0.20),
            (0.12, 0.34),
            (0.20, 0.33),
            (0.29, 0.62),
            (0.355, 0.66),
            (0.41, 0.54),
            (0.465, 0.94),
            (0.53, 1.00),
            (0.60, 0.62),
            (0.67, 0.74),
            (0.73, 0.76),
            (0.80, 0.44),
            (0.90, 0.36),
            (1.00, 0.18),
        ]);
        let land = front.land(Rect::new(rect.x, rect.y + 16.0 * s, rect.w, 48.0 * s), rect.bottom());
        c.shape_gradient(&land, at(32.0, 14.0), at(32.0, 64.0), &[(0.0, Color::WHITE), (1.0, Color::hex(0xCFF6E6))]);

        // A zipper runs down from the summit.
        let ink = Color::hex(0x0C7F78);
        if small {
            c.line(at(32.7, 34.0), at(32.7, 60.0), Color::hex(0xFFB92E), 8.0 * s);
        } else {
            let mut y = 24.0;
            let mut left = true;
            while y < 40.0 {
                let (ax, ay) = at(if left { 28.0 } else { 32.4 }, y);
                c.fill(Rect::new(ax, ay, 5.0 * s, 2.5 * s), 0.9 * s, ink.alpha(((y - 20.0) / 9.0).clamp(0.35, 1.0)));
                y += 3.1;
                left = !left;
            }
            // Below the slider the zipper is open.
            let gap = shape(|pen| pen.lines(&[at(31.0, 44.0), at(34.4, 44.0), at(40.5, 64.5), at(24.9, 64.5)], true));
            c.shape_gradient(&gap, at(32.0, 44.0), at(32.0, 64.0), &[(0.0, ink), (1.0, Color::hex(0x0A6F86))]);
            let gold = [(0.0, Color::hex(0xFFE08A)), (1.0, Color::hex(0xFFBE3D))];
            let body = Rect::new(at(26.2, 0.0).0, at(0.0, 38.5).1, 13.0 * s, 9.0 * s);
            let tab = Rect::new(at(28.9, 0.0).0, at(0.0, 45.0).1, 7.6 * s, 14.0 * s);
            c.gradient(tab, 3.4 * s, (0.0, tab.y), (0.0, tab.bottom()), &gold);
            c.gradient(body, 3.6 * s, (0.0, body.y), (0.0, body.bottom()), &gold);
            c.fill(Rect::new(at(31.0, 0.0).0, at(0.0, 51.0).1, 3.4 * s, 4.8 * s), 1.6 * s, ink);
        }
    });
}

/// Progress as a climb: the ridge lights up behind a small marker on its way to the summit.
#[derive(Default)]
pub struct Climb {
    scenery: Scenery,
}

impl Climb {
    /// `done` is 0 to 1, `finish` animates from 0 to 1 once everything is complete, `trouble` tints it red.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, c: &Canvas, t: &Theme, area: Rect, done: f32, finish: f32, trouble: f32, time: f64) {
        let ridge = Ridge::climb();
        let mountain = Rect::new(area.x, area.y + area.h * 0.20, area.w, area.h * 0.74);
        let floor = area.bottom() + 2.0;
        let layers = self.scenery.layers(area, |a| {
            vec![Ridge::far().land(Rect::new(a.x, a.y + a.h * 0.22, a.w, a.h * 0.52), floor), ridge.land(mountain, floor)]
        });
        let glow1 = t.glow1.mix(t.danger, trouble);
        let glow2 = t.glow2.mix(t.warn, trouble);

        // The sun rises with the progress.
        let rise = done.max(finish);
        let summit = ridge.point(mountain, Ridge::SUMMIT);
        let sun = (summit.0 - area.w * 0.16, area.bottom() - area.h * (0.10 + 0.78 * rise));
        let light = if t.dark { Color::hex(0xFFE3A0) } else { Color::hex(0xFFC75A) }.mix(t.danger, trouble * 0.7);
        // It must not shine through whatever is below the landscape.
        c.clip(Rect::new(area.x, 0.0, area.w, area.bottom()), || {
            c.glow(sun, area.h * (0.55 + 0.35 * finish), light.alpha(if t.dark { 0.10 + 0.14 * rise } else { 0.20 + 0.25 * rise }));
            c.circle(sun, area.h * 0.075, light.alpha(0.35 + 0.6 * rise));
        });

        let haze = if t.dark { t.glow2.mix(t.base, 0.72) } else { t.glow2.mix(Color::WHITE, 0.76) };
        c.shape_gradient(&layers[0], (0.0, area.y + area.h * 0.2), (0.0, floor), &[(0.0, haze.alpha(0.9)), (1.0, haze.alpha(0.1))]);

        let stone = if t.dark { Color::hex(0x2B3532) } else { Color::hex(0xDCE7E2) };
        c.shape(&layers[1], stone);
        // The marker begins where all of it is visible and stops at the summit; the far slope lights up at the end.
        const START: f32 = 0.035;
        let reach = START + (Ridge::SUMMIT - START) * done;
        let lit = reach + (1.0 - reach) * finish;
        let edge = area.x + area.w * lit;
        let (top, bottom) = ((area.x, area.y + area.h * 0.1), (area.x + area.w * 0.35, floor));
        c.clip(Rect::new(area.x, area.y, edge - area.x, area.h + 4.0), || {
            c.shape_gradient(&layers[1], top, bottom, &[(0.0, glow1), (1.0, glow2.mix(t.base, 0.25))]);
        });
        c.outline(&ridge.path(mountain, 1.0), t.text.fade(0.10), 1.5);
        c.outline(&ridge.path(mountain, lit), glow1.mix(Color::WHITE, if t.dark { 0.45 } else { 0.10 }), 2.5);

        let marker = ridge.point(mountain, reach);
        let hide = 1.0 - finish;
        if hide > 0.01 {
            let pulse = 0.5 + 0.5 * (time as f32 * 2.0 * PI / 1.8).sin();
            c.glow(marker, 15.0 + 5.0 * pulse, glow1.alpha(0.55 * hide));
            c.circle(marker, 6.0, Color::WHITE.alpha(hide));
            c.circle(marker, 3.6, glow1.mix(glow2, 0.4).fade(hide));
        }
        if finish > 0.01 && trouble < 0.5 {
            flag(c, t, summit, finish, time);
        }
    }
}

/// Flag on the summit that unfolds and waves.
fn flag(c: &Canvas, t: &Theme, foot: (f32, f32), shown: f32, time: f64) {
    let pole = 25.0 * shown.min(1.2);
    let top = (foot.0, foot.1 - pole);
    c.line(foot, top, t.text.fade(0.85), 2.0);
    let (width, height) = (20.0 * shown.min(1.1), 12.0 * shown.min(1.0));
    let wave = |i: usize| (time as f32 * 5.0 - i as f32 * 0.55).sin() * 1.5 * i as f32 / 8.0;
    let upper = (0..=8).map(|i| (top.0 + width * i as f32 / 8.0, top.1 + 1.0 + wave(i)));
    let lower = (0..=8).rev().map(|i| (top.0 + width * i as f32 / 8.0, top.1 + 1.0 + height + wave(i)));
    let points: Vec<_> = upper.chain(lower).collect();
    c.shape(&shape(|pen| pen.lines(&points, true)), Color::hex(0xFF7A45).alpha(shown.min(1.0)));
}
