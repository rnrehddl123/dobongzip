//! Draws windows into image files without showing them, for looking at the design. Not part of release builds.
//!
//! `DobongZip --shots <folder> [group] [light|dark] [--design default|classic] [--scale 1|1.25|1.5|1.75|2] [--lang ko|en]
//! [--font pretendard|malgun] [--tree]`
//!
//! With `--tree`, every kind of picture has a folder of its own: `<folder>\<design>\<lang>\<theme>\<font>\<dpi>`. The samples that can
//! be seen in them are always in `<folder>\demo`, and "none" as the group only makes those.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use dz_engine::create::{create, CreateOptions, Kind, Level};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::{App, Start};
use crate::config::{self, Config, Design};
use crate::gfx::{self, Align, Canvas, Color, Font, Pixels, Rect};
use crate::job::{CreateRequest, ExtractRequest, Request};
use crate::mountain::{landscape, Scenery};
use crate::player::{Films, Player};
use crate::theme::{Theme, BODY, DARK, LIGHT, TITLE};
use crate::ui::{Key, State, Ui};
use crate::viewer::Origin;
use crate::window::{self, set_theme, ThemeChoice, View, Waker};

/// So many percent of the usual size, for all windows.
static SCALE: AtomicU32 = AtomicU32::new(150);


#[derive(Clone, Copy, Debug, PartialEq)]
enum Face {
    Pretendard,
    /// What Windows has.
    Malgun,
}

/// What somebody wants to see.
#[derive(Debug, PartialEq)]
pub struct Order {
    /// Only what begins like this.
    only: Option<String>,
    is_dark: Option<bool>,
    design: Design,
    scale: u32,
    is_english: Option<bool>,
    /// `None` takes the one that everybody sees on this computer.
    face: Option<Face>,
    is_tree: bool,
}

impl Order {
    pub fn parse(words: &[&str]) -> Result<Order, String> {
        let mut order = Order { only: None, is_dark: None, design: Design::Default, scale: 150, is_english: None, face: None, is_tree: false };
        let (mut words, mut plain) = (words.iter().copied(), Vec::new());
        while let Some(word) = words.next() {
            if !word.starts_with("--") {
                plain.push(word);
                continue;
            }
            if word == "--tree" {
                order.is_tree = true;
                continue;
            }
            let value = words.next().unwrap_or_default();
            match (word, value) {
                ("--design", "default") => order.design = Design::Default,
                ("--design", "classic") => order.design = Design::Classic,
                ("--lang", "ko" | "en") => order.is_english = Some(value == "en"),
                ("--font", "pretendard") => order.face = Some(Face::Pretendard),
                ("--font", "malgun") => order.face = Some(Face::Malgun),
                ("--scale", _) => {
                    let percent = value.parse::<f32>().map_or(0, |scale| (scale * 100.0).round() as u32);
                    order.scale = Some(percent).filter(|p| [100, 125, 150, 175, 200].contains(p)).ok_or(format!("there is no scale {value:?}"))?;
                }
                _ => return Err(format!("nobody knows {word} {value:?}")),
            }
        }
        match plain.as_slice() {
            [] => {}
            [only] => order.only = Some(only.to_string()),
            [only, theme @ ("light" | "dark")] => (order.only, order.is_dark) = (Some(only.to_string()), Some(*theme == "dark")),
            _ => return Err(format!("what is that supposed to mean: {plain:?}")),
        }
        Ok(order)
    }

    /// Where the pictures go.
    fn place(&self, root: &Path, dark: bool) -> PathBuf {
        if !self.is_tree {
            return root.to_path_buf();
        }
        let names = [
            if self.design == Design::Classic { "classic" } else { "default" },
            if self.is_english == Some(true) { "en" } else { "ko" },
            if dark { "dark" } else { "light" },
            if self.face == Some(Face::Malgun) { "malgun" } else { "pretendard" },
        ];
        names.iter().fold(root.to_path_buf(), |path, name| path.join(name)).join(self.scale.to_string())
    }

    pub fn run(mut self, folder: &Path) {
        crate::registry::FROZEN.store(true, Ordering::Relaxed);
        window::set_design(self.design);
        use_sample(Config::default());
        std::fs::create_dir_all(folder).unwrap();
        if self.is_tree {
            // The names of the folders have to be true.
            self.is_english.get_or_insert(dz_engine::lang::is_english());
            self.face.get_or_insert(Face::Pretendard);
        }
        if let Some(english) = self.is_english {
            dz_engine::lang::set_english(english);
        }
        match self.face {
            None => samples(folder),
            Some(face) => {
                // Some of the samples have letters in them, which must not depend on what this one is written with.
                let made = std::process::Command::new(std::env::current_exe().unwrap()).arg("--shots").arg(folder).arg("none").env_remove("DOBONGZIP_FACE").status();
                assert!(made.unwrap().success(), "there are no samples");
                // Nobody has written anything yet, so it is not too late for this.
                std::env::set_var("DOBONGZIP_FACE", if face == Face::Malgun { "Malgun Gothic" } else { "Pretendard Variable,Pretendard,own" });
                let (name, is_best) = crate::typeface::about();
                assert!(is_best == (face == Face::Pretendard), "{face:?} is not on this computer, only {name}");
            }
        }
        SCALE.store(self.scale, Ordering::Relaxed);
        dz_engine::util::pretend_free_space(164 << 30);

        if self.only.as_deref() != Some("none") {
            draw(&self, folder);
        }
    }
}

/// Everything is drawn with these settings from now on, but in the design that was asked for.
fn use_sample(config: Config) {
    config::use_sample(Config { design: window::design(), ..config });
}

/// A window that exists only in memory.
pub struct Screen {
    canvas: Canvas,
    theme: Theme,
    state: State,
}

impl Screen {
    fn new(width: f32, height: f32, dark: bool) -> Screen {
        let canvas = Canvas::offscreen(width, height, SCALE.load(Ordering::Relaxed) as f32 / 100.0).unwrap();
        let mut state = State::default();
        state.active_window = true;
        state.monitor = (2560, 1440);
        // Books look at this by themselves.
        set_theme(if dark { ThemeChoice::Dark } else { ThemeChoice::Light });
        Screen { canvas, theme: if dark { DARK } else { LIGHT }, state }
    }

    fn frame(&mut self, view: &mut dyn View) {
        self.frame_after(view, 1.0 / 60.0);
    }

    fn frame_after(&mut self, view: &mut dyn View, seconds: f32) {
        self.state.dt = seconds;
        self.state.time += self.state.dt as f64;
        let own = view.backdrop();
        let (color, theme) = own.unwrap_or((self.theme.base, self.theme));
        self.canvas.begin(color);
        self.state.style = window::design().style();
        let mut ui = Ui::begin(&self.canvas, theme, &mut self.state);
        view.frame(&mut ui);
        ui.end();
        self.canvas.end(false).unwrap();
        self.state.later.clear();
    }

    /// Runs for some seconds of the window's own time, a few times faster than that in reality.
    fn run(&mut self, view: &mut dyn View, seconds: f32) {
        for _ in 0..(seconds * 60.0).ceil() as u32 {
            self.frame(view);
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    fn mouse(&mut self, x: f32, y: f32) {
        self.state.input.mouse = (x, y);
    }

    fn click(&mut self, view: &mut dyn View, x: f32, y: f32, double: bool) {
        self.mouse(x, y);
        self.frame(view);
        self.state.input.down = true;
        self.state.input.pressed = true;
        self.state.input.double = double;
        self.frame(view);
        self.state.input.down = false;
        self.state.input.released = true;
        self.frame(view);
    }

    fn key(&mut self, view: &mut dyn View, code: VIRTUAL_KEY) {
        self.state.input.keys.push(Key { code: code.0, ctrl: false, shift: false, alt: false, again: false });
        self.frame(view);
    }

    fn save(&self, path: &Path) {
        gfx::encode_png(&self.canvas.read_pixels().unwrap(), path).unwrap();
    }
}

/// Paints pictures of mountains to have something to look at.
fn paint(folder: &Path, count: usize) {
    std::fs::create_dir_all(folder).unwrap();
    for i in 0..count {
        let tall = i % 5 == 3;
        let (w, h) = if tall { (600.0, 900.0) } else { (1200.0, 800.0) };
        let hue = i as f32 / count as f32;
        let sky = Color::hex([0xFCE8D5, 0xDDEBFA, 0x1D2440, 0xF6D3D9, 0xE7F3E4, 0x20182E][i % 6]);
        let theme = if i % 6 == 2 || i % 6 == 5 { DARK } else { LIGHT };
        let theme = Theme {
            glow1: Color::hex([0xE2725B, 0x3B82C4, 0x5B6CD9, 0xC2557A, 0x4F9D69, 0x9A63C9][i % 6]),
            glow2: Color::hex([0xF2A65A, 0x6BB7D6, 0x8FA2F0, 0xF29AA8, 0xA4C96B, 0xE08BC0][i % 6]),
            base: sky,
            ..theme
        };
        let c = Canvas::offscreen(w, h, 1.0).unwrap();
        c.begin(sky);
        let area = Rect::new(0.0, h * (0.25 + 0.1 * hue), w, h * (0.75 - 0.1 * hue));
        landscape(&c, &theme, &mut Scenery::default(), area, hue * 2.0 - 1.0, i as f64);
        c.end(false).unwrap();
        gfx::encode_png(&c.read_pixels().unwrap(), &folder.join(format!("IMG_{:04}.png", 2301 + i * 7))).unwrap();
    }
}

/// Draws a page of a comic about a hike, with margins like a scan. The cover has number 0.
fn comic_page(number: usize, volume: usize, wide: bool) -> Pixels {
    const INK: Color = Color::hex(0x1B1B1F);
    let (w, h) = (if wide { 1400.0 } else { 700.0 }, 1000.0);
    let c = Canvas::offscreen(w, h, 1.0).unwrap();
    let large = |size: f32| Font { size, ..TITLE };
    let colors = [(0xE2725B, 0xF2A65A, 0xFCE8D5), (0x3B82C4, 0x6BB7D6, 0xDDEBFA), (0x5B6CD9, 0x8FA2F0, 0x1D2440), (0x4F9D69, 0xA4C96B, 0xE7F3E4)];
    let scene = |area: Rect, seed: usize| {
        let (one, two, sky) = colors[seed % colors.len()];
        let theme = Theme { glow1: Color::hex(one), glow2: Color::hex(two), base: Color::hex(sky), ..if seed % 4 == 2 { DARK } else { LIGHT } };
        c.clip(area, || {
            c.fill(area, 0.0, theme.base);
            let ground = Rect::new(area.x, area.y + area.h * 0.22, area.w, area.h * 0.78);
            landscape(&c, &theme, &mut Scenery::default(), ground, (seed % 5) as f32 / 2.0 - 1.0, seed as f64);
        });
    };
    c.begin(Color::hex(0xF7F4EC));
    if number == 0 {
        scene(Rect::new(0.0, 0.0, w, h), volume);
        c.text(Rect::new(0.0, 90.0, w, 90.0), "산행일기", large(76.0), Align::Center, INK);
        c.text(Rect::new(0.0, 190.0, w, 40.0), &format!("{volume}권 · 도봉산 편"), large(26.0), Align::Center, INK);
    } else {
        let page = Rect::new(62.0, 70.0, w - 124.0, h - 160.0);
        let seed = number * 3 + volume;
        let rows: Vec<Rect> = if wide {
            vec![page]
        } else {
            let (a, b) = (page.h * (0.30 + 0.05 * (number % 3) as f32), page.h * 0.30);
            let half = page.w * (0.42 + 0.08 * (number % 2) as f32);
            vec![
                Rect { h: a, ..page },
                Rect { y: page.y + a + 14.0, w: half, h: b, ..page },
                Rect { x: page.x + half + 14.0, y: page.y + a + 14.0, w: page.w - half - 14.0, h: b },
                Rect { y: page.y + a + b + 28.0, h: page.h - a - b - 28.0, ..page },
            ]
        };
        let words = ["여기가 정상이야!", "조금만 더 가면 돼", "김밥은 챙겼지?", "바람 좋다…", "길이 두 갈래네"];
        for (i, panel) in rows.iter().enumerate() {
            scene(*panel, seed + i);
            c.border(*panel, 0.0, INK, 4.0);
            let words = words[(seed + i) % words.len()];
            let bubble = Rect::new(panel.x + 22.0 + (i % 2) as f32 * 30.0, panel.y + 20.0, c.text_width(words, large(22.0)) + 44.0, 58.0);
            c.fill(bubble, 29.0, Color::WHITE);
            c.border(bubble, 29.0, INK, 3.0);
            c.text(bubble, words, large(22.0), Align::Center, INK);
        }
        c.text(Rect::new(0.0, h - 62.0, w, 24.0), &number.to_string(), Font { size: 18.0, ..BODY }, Align::Center, INK);
    }
    c.end(false).unwrap();
    c.read_pixels().unwrap()
}

/// A folder of its own for whatever a sample is made from, which is gone afterwards. Someone else may be making the same at the same
/// time, or have files there that are none of our business.
fn workshop(root: &Path) -> PathBuf {
    let folder = root.join(format!("source-{}", dz_engine::util::unique_id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// A folder for what is written while pictures are drawn. Others may be drawing the same ones at the same time. Its own name must
/// not be seen in them, because it is another one each time.
struct Desk(PathBuf);

impl Desk {
    fn new(root: &Path) -> Desk {
        let folder = root.join(format!("work-{}", dz_engine::util::unique_id()));
        std::fs::create_dir_all(&folder).unwrap();
        Desk(folder)
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        // Something that was closed just now may still be on its way out, or a virus scanner is looking at it.
        for _ in 0..40 {
            if dz_engine::util::remove_tree(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        eprintln!("{} could not be deleted", self.0.display());
    }
}

/// Two volumes, made once. The first one has a drawing across two pages.
fn comics(folder: &Path) -> PathBuf {
    let root = folder.join("demo").join("만화");
    let first = root.join("산행일기 01권.cbz");
    for (volume, pages) in [(1, 16), (2, 7)] {
        let archive = root.join(format!("산행일기 {volume:02}권.cbz"));
        if archive.is_file() {
            continue;
        }
        let source = workshop(&root);
        for number in 0..pages {
            gfx::encode_png(&comic_page(number, volume, volume == 1 && number == 7), &source.join(format!("{number:03}.png"))).unwrap();
        }
        let sources: Vec<PathBuf> = std::fs::read_dir(&source).unwrap().map(|e| e.unwrap().path()).collect();
        create(&sources, &CreateOptions::new(archive, Kind::Zip), &Default::default()).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
    }
    first
}

/// A page after forty years on a shelf and a minute on a cheap scanner.
fn faded(page: Pixels, seed: usize) -> Pixels {
    let (w, h) = (page.width as usize, page.height as usize);
    let mut data = page.data.clone();
    for y in 0..h {
        for x in 0..w {
            // A little out of focus, with some grain, and every page with slightly different light.
            let near = |c: usize| (0..9).map(|n| page.data[((y + n / 3).clamp(1, h) - 1) * w * 4 + ((x + n % 3).clamp(1, w) - 1) * 4 + c] as usize).sum::<usize>() / 9;
            let grain = (x * 7919 + y * 104729 + x * y * 31) % 9;
            for (c, (black, white)) in [(70, 178), (82, 208), (90, 222)].into_iter().enumerate() {
                data[(y * w + x) * 4 + c] = (black + near(c) * (white - black) / 255 - grain - seed % 3 * 3) as u8;
            }
        }
    }
    Pixels { data, ..page }
}

/// A book that nobody has read for a long time.
fn old_comic(folder: &Path) -> PathBuf {
    let root = folder.join("demo").join("헌책");
    let archive = root.join("옛날 산행일기 01권.cbz");
    if !archive.is_file() {
        let source = workshop(&root);
        for number in 0..7 {
            gfx::encode_png(&faded(comic_page(number, 1, false), number), &source.join(format!("{number:03}.png"))).unwrap();
        }
        let sources: Vec<PathBuf> = std::fs::read_dir(&source).unwrap().map(|e| e.unwrap().path()).collect();
        create(&sources, &CreateOptions::new(archive.clone(), Kind::Zip), &Default::default()).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
    }
    archive
}

/// What the letters in the sample book tell.
const LETTERS: [&str; 8] = [
    "새벽 다섯 시 사십 분, 첫차는 생각보다 붐볐다. 배낭을 무릎에 올린 사람들이 저마다 창밖을 보고 있었고, 아직 어두운 강 위로 불빛 몇 개가 천천히 흘러갔다. 나는 보온병을 품에 안은 채 오늘 걸을 길을 머릿속으로 한 번 더 그려 보았다.",
    "역을 나서자 산 냄새가 먼저 마중을 나왔다. 젖은 흙과 솔잎, 그리고 어디선가 피어오르는 두부 끓이는 냄새. 포장마차 주인은 말없이 어묵 국물을 한 컵 내밀었다. “바람이 셀 거예요. 모자 눌러쓰고 가요.” 그 말이 하루 종일 등을 밀어 주었다.",
    "숲길은 계곡을 왼쪽에 두고 이어진다. 물소리가 가까워졌다가 멀어지기를 되풀이하는 동안 말수는 줄고 숨은 깊어진다. 누군가 쌓아 둔 작은 돌탑 위에 우리도 돌을 하나씩 얹었다. 소원은 서로 묻지 않기로 했다.",
    "바위가 나타나면 손도 발이 된다. 차가운 쇠줄을 잡고 한 걸음씩 몸을 끌어 올리다 보면, 산이 높다는 말보다 내가 작다는 말이 먼저 떠오른다. 그런데 그 말이 이상하게도 싫지 않다.",
    "능선에 올라서자 바람이 방향을 바꾸었다. 서쪽으로는 북한산의 흰 바위가, 동쪽으로는 수락산의 둥근 어깨가 보였다. 도시는 그 사이에 낮게 엎드려 있었다. 저 많은 창문 가운데 하나가 우리 집이라는 사실이 새삼스러웠다.",
    "점심은 김밥 두 줄과 귤 세 개였다. 산에서 먹는 김밥은 언제나 집에서 먹는 것보다 반 뼘쯤 더 맛있다. 까마귀 한 마리가 바위 끝에 앉아 우리 쪽을 흘끔거렸다. 나눠 달라는 눈빛이었지만, 산짐승에게 먹이를 주지 않는 것이 이 산의 약속이다.",
    "내려오는 길은 늘 짧게 느껴진다. 올라갈 때 보지 못한 것들이 그제야 눈에 들어온다. 나무에 걸린 낡은 리본, 이끼 낀 계단의 글씨, 바위틈에 뿌리내린 어린 소나무. 서두를 까닭이 없는 사람에게만 보이는 것들이 있다.",
    "해가 기울자 산은 제 그림자를 마을 위로 길게 눕혔다. 우리는 무릎을 두드리며 마지막 계단을 내려왔고, 절 앞 약수터에서 물을 한 바가지씩 나누어 마셨다. 이가 시리도록 찬 물이었다.",
];

const BOOK_STYLE: &str = "body { margin: 0; font-family: serif; line-height: 1.6 } p { margin: 0; text-indent: 1em }
    h1 { font-size: 1.7em; text-align: center; margin: 3em 0 2.4em } h2 { font-size: 1.2em; margin: 2em 0 0.8em }
    .place { text-align: right; text-indent: 0; margin-bottom: 2em } .caption { font-size: 0.85em; text-align: center; text-indent: 0; margin: 0.4em 0 1.4em }
    blockquote { margin: 1.4em 2em } sup { font-size: 0.7em } table { margin: 1.2em 0 } ul, ol { margin: 1em 0 }";

/// A picture of a mountain with some words above it.
fn view_with(words: &[(f32, f32, &str)], (w, h): (f32, f32), seed: usize) -> Pixels {
    let (one, two, sky) = [(0x4F9D69, 0xA4C96B, 0xE7F3E4), (0xE2725B, 0xF2A65A, 0xFCE8D5), (0x3B82C4, 0x6BB7D6, 0xDDEBFA)][seed % 3];
    let theme = Theme { glow1: Color::hex(one), glow2: Color::hex(two), base: Color::hex(sky), ..LIGHT };
    let c = Canvas::offscreen(w, h, 1.0).unwrap();
    c.begin(theme.base);
    landscape(&c, &theme, &mut Scenery::default(), Rect::new(0.0, h * 0.35, w, h * 0.65), 0.0, seed as f64);
    for (y, size, words) in words {
        c.text(Rect::new(0.0, *y, w, size * 1.4), words, Font { size: *size, ..TITLE }, Align::Center, Color::hex(0x1E2F28));
    }
    c.end(false).unwrap();
    c.read_pixels().unwrap()
}

/// Two volumes of letters from a mountain, a book that only the app of its shop can open, and an empty one. Made once.
fn books(folder: &Path) -> PathBuf {
    let root = folder.join("demo").join("책");
    let first = root.join("산에서 온 편지 1권.epub");
    if first.is_file() {
        return first;
    }
    let page = |title: &str, body: &str| {
        format!("<?xml version=\"1.0\" encoding=\"utf-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>{title}</title><link rel=\"stylesheet\" href=\"style.css\"/></head><body>{body}</body></html>")
    };
    let told = |from: usize, count: usize| (from..from + count).map(|i| format!("<p>{}</p>", LETTERS[i % LETTERS.len()])).collect::<String>();
    let note = |number: usize| format!("<sup><a href=\"notes.xhtml#n{number}\">{number}</a></sup>");
    let volume = |number: usize| {
        let mut chapters = vec![("표지".to_string(), "<div><img src=\"cover.png\" alt=\"표지\"/></div>".to_string())];
        let mut add = |title: &str, body: String| chapters.push((title.to_string(), page(title, &format!("<h1>{title}</h1>{body}"))));
        if number == 1 {
            let noted = told(0, 3).replacen("첫차는", &format!("첫차{}는", note(1)), 1).replacen("어묵 국물", "<b>어묵 국물</b>", 1);
            add("첫차", format!("<p class=\"place\">도봉산역에서, 시월</p>{noted}{}", told(3, 3)));
            let list = "<ul><li>물 1리터와 따뜻한 차</li><li>장갑: 쇠줄이 차갑고 미끄럽기 때문에 손바닥에 고무를 댄 것이 좋다. 얇은 것을 하나 더 넣어 두면 쉴 때 편하다.</li><li>여벌 양말</li></ul>";
            add("돌탑", format!("{}<h2>배낭에 넣은 것</h2>{list}{}<blockquote><p>돌 하나를 얹는 데에는 힘이 들지 않는다. 다만 그 위에 또 하나를 얹을 사람을 믿어야 한다.</p></blockquote>{}", told(2, 1), told(1, 2), told(3, 3)));
            add("쇠줄", told(3, 9));
            let table = "<table><tr><th>봉우리</th><th>높이</th><th>눈에 띄는 것</th></tr><tr><td>자운봉</td><td>740 m</td><td>가장 높지만 사람이 오를 수는 없다</td></tr><tr><td>신선대</td><td>726 m</td><td>쇠줄을 잡고 오르는 꼭대기. 맑은 날에는 인천 앞바다까지 보인다고 한다.</td></tr><tr><td>만장봉</td><td>718 m</td><td>이른 아침의 빛</td></tr></table>";
            let picture = "<p style=\"text-indent: 0\"><img src=\"view.png\" alt=\"신선대\"/></p><p class=\"caption\">신선대에서 바라본 아침</p>";
            add("신선대", format!("{}{picture}{}<h2>세 봉우리</h2>{table}{}", told(4, 2), told(6, 1).replacen("소나무", &format!("소나무{}", note(2)), 1), told(7, 3)));
            let ruby = "<p>산 이름은 <ruby>道峰<rt>도봉</rt></ruby>이라 쓴다. <i>The mountain does not care who climbs it, and that is exactly why people do.</i> 길잡이는 <a href=\"https://example.com/\">바깥 누리집</a>과 <a href=\"c04.xhtml\">앞 장의 표</a>에 있다. <img src=\"small.png\" alt=\"\"/> 표시가 있는 갈림길에서 왼쪽이다.</p>";
            // Drawings that are nothing but black lines take the color of the letters.
            let formula = "<svg width=\"7.4em\" height=\"1.2em\" viewBox=\"0 0 74 12\" style=\"vertical-align: -0.3em\"><text y=\"9\" font-size=\"10\" font-family=\"serif\" font-style=\"italic\">t = 15 − 0.0065 h</text></svg>";
            let way = "<svg viewBox=\"0 0 400 96\"><polyline points=\"10,76 120,68 190,42 262,16 300,38 390,72\" fill=\"none\" stroke=\"#000\" stroke-width=\"1.5\"/><g font-size=\"11\"><text x=\"10\" y=\"92\">도봉산역</text><text x=\"262\" y=\"10\" text-anchor=\"middle\">신선대</text><text x=\"390\" y=\"92\" text-anchor=\"end\">버스 정류장</text></g></svg>";
            let drawn = format!("<p>높이 h에서 기온은 {formula}쯤이다. 신선대는 산 아래보다 5도쯤 춥다.</p>{way}");
            add("김밥 두 줄", format!("{ruby}<pre>05:40  첫차\n07:10  도봉산역\n09:30  신선대</pre>{drawn}{}", told(5, 6)));
        }
        add(if number == 1 { "내려오는 길" } else { "다시, 첫차" }, told(6, 12));
        if number == 1 {
            let notes = "<p id=\"n1\">1. 평일 기준. 주말과 공휴일에는 십 분쯤 늦게 떠나니 서두르지 않아도 된다.</p><p id=\"n2\">2. 소나무는 바위틈의 아주 적은 흙에서도 자란다.</p>";
            add("주석", notes.to_string());
        }
        chapters[0].1 = page("표지", &chapters[0].1);
        chapters
    };
    let own = workshop(&root);
    let pack = |name: &str, files: Vec<(String, Vec<u8>)>| {
        let source = own.join("files");
        for (path, data) in files {
            let path = source.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        let sources: Vec<PathBuf> = std::fs::read_dir(&source).unwrap().map(|e| e.unwrap().path()).collect();
        create(&sources, &CreateOptions::new(own.join(name), Kind::Zip), &Default::default()).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        if !root.join(name).is_file() {
            let _ = std::fs::rename(own.join(name), root.join(name));
        }
    };
    let png = |pixels: Pixels| {
        let path = own.join("picture.png");
        gfx::encode_png(&pixels, &path).unwrap();
        std::fs::read(path).unwrap()
    };
    let container = "<container><rootfiles><rootfile full-path=\"OEBPS/book.opf\"/></rootfiles></container>";
    for number in [2, 1] {
        let chapters = volume(number);
        let name = |i: usize| format!("c{i:02}.xhtml");
        let last = chapters.len() - 1;
        let file = |i: usize| if number == 1 && i == last { "notes.xhtml".to_string() } else { name(i) };
        let items: String = (0..=last).map(|i| format!("<item id=\"i{i}\" href=\"{}\" media-type=\"application/xhtml+xml\"/>", file(i))).collect();
        let order: String = (0..=last).map(|i| format!("<itemref idref=\"i{i}\"/>")).collect();
        let package = format!("<package version=\"3.0\"><metadata><dc:title>산에서 온 편지 {number}</dc:title><dc:creator>도봉이</dc:creator><dc:language>ko</dc:language></metadata><manifest>{items}<item id=\"nav\" href=\"nav.xhtml\" properties=\"nav\"/></manifest><spine>{order}</spine></package>");
        let line = |i: usize, below: &str| format!("<li><a href=\"{}\">{}</a>{below}</li>", file(i), chapters[i].0);
        let part = |title: &str, range: std::ops::Range<usize>| format!("<li><span>{title}</span><ol>{}</ol></li>", range.map(|i| line(i, "")).collect::<String>());
        let inside = if number == 1 { part("1부  오르는 길", 1..4) + &part("2부  정상 그리고 그 다음", 4..last) + &line(last, "") } else { line(last, "") };
        let nav = format!("<html><body><nav epub:type=\"toc\"><ol>{}{inside}</ol></nav></body></html>", line(0, ""));
        let cover = view_with(&[(110.0, 78.0, "산에서 온 편지"), (230.0, 30.0, &format!("{number}권 · 도봉이 지음"))], (900.0, 1300.0), number - 1);
        let mut files: Vec<(String, Vec<u8>)> = vec![
            ("mimetype".into(), b"application/epub+zip".to_vec()),
            ("META-INF/container.xml".into(), container.into()),
            ("OEBPS/book.opf".into(), package.into()),
            ("OEBPS/nav.xhtml".into(), nav.into()),
            ("OEBPS/style.css".into(), BOOK_STYLE.into()),
            ("OEBPS/cover.png".into(), png(cover)),
            ("OEBPS/view.png".into(), png(view_with(&[], (1200.0, 700.0), 1))),
            ("OEBPS/small.png".into(), png(view_with(&[], (32.0, 32.0), 2))),
        ];
        files.extend(chapters.iter().enumerate().map(|(i, (_, page))| (format!("OEBPS/{}", file(i)), page.clone().into_bytes())));
        if number == 2 {
            let locked = "<encryption><enc:EncryptedData><enc:EncryptionMethod Algorithm=\"http://www.w3.org/2001/04/xmlenc#aes128-cbc\"/><enc:CipherData><enc:CipherReference URI=\"OEBPS/c01.xhtml\"/></enc:CipherData></enc:EncryptedData></encryption>";
            let more = ("META-INF/encryption.xml".to_string(), locked.as_bytes().to_vec());
            pack("잠긴 책.epub", files.iter().cloned().chain([more]).collect());
            pack("빈 책.epub", vec![("메모.txt".into(), b"?".to_vec())]);
        }
        pack(&format!("산에서 온 편지 {number}권.epub"), files);
    }
    let _ = std::fs::remove_dir_all(&own);
    first
}

/// A PDF file with a picture on every page.
fn pdf_of(pictures: &[Pixels]) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec!["<</Type/Catalog/Pages 2 0 R>>".into()];
    let kids: String = (0..pictures.len()).map(|n| format!("{} 0 R ", 3 + n * 3)).collect();
    objects.push(format!("<</Type/Pages/Count {}/Kids[{kids}]>>", pictures.len()).into());
    for (n, Pixels { width, height, data }) in pictures.iter().enumerate() {
        // As large as if there were 150 pixels in an inch.
        let (w, h) = (*width as f32 * 0.48, *height as f32 * 0.48);
        let (content, picture) = (4 + n * 3, 5 + n * 3);
        objects.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w} {h}]/Contents {content} 0 R/Resources<</XObject<</P {picture} 0 R>>>>>>").into());
        let drawing = format!("q {w} 0 0 {h} 0 0 cm /P Do Q");
        objects.push(format!("<</Length {}>>\nstream\n{drawing}\nendstream", drawing.len()).into());
        let colors: Vec<u8> = data.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
        let head = format!("<</Type/XObject/Subtype/Image/Width {width}/Height {height}/ColorSpace/DeviceRGB/BitsPerComponent 8/Length {}>>\nstream\n", colors.len());
        objects.push([head.as_bytes(), &colors, b"\nendstream"].concat());
    }
    let (mut file, mut places) = (b"%PDF-1.4\n".to_vec(), String::new());
    for (n, object) in objects.iter().enumerate() {
        places += &format!("{:010} 00000 n \n", file.len());
        file.extend([format!("{} 0 obj\n", n + 1).as_bytes(), object, b"\nendobj\n"].concat());
    }
    let (start, count) = (file.len(), objects.len() + 1);
    file.extend(format!("xref\n0 {count}\n0000000000 65535 f \n{places}trailer\n<</Size {count}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n").into_bytes());
    file
}

/// A novel as plain text, a PDF file, and an archive with both of them. Made once.
fn papers(folder: &Path) -> PathBuf {
    let root = folder.join("demo").join("글");
    let archive = root.join("읽을거리.zip");
    if archive.is_file() {
        return root;
    }
    std::fs::create_dir_all(&root).unwrap();
    let names = ["첫차", "돌탑", "쇠줄", "능선", "김밥 두 줄", "내려오는 길", "약수터"];
    let told = |from: usize| (0..9).map(|i| format!("{}\n\n", LETTERS[(from + i) % LETTERS.len()])).collect::<String>();
    let novel: String = names.iter().enumerate().map(|(i, name)| format!("제{}화 {name}\n\n\n{}\n* * *\n\n{}\n", i + 1, told(i), told(i + 4))).collect();
    let text = root.join("산에서 온 편지.txt");
    std::fs::write(&text, format!("산에서 온 편지\n\n도봉이 지음\n\n\n{novel}")).unwrap();
    let pages: Vec<Pixels> = (0..9).map(|n| comic_page(n, 1, n == 5)).collect();
    let pdf = root.join("산행일기 화집.pdf");
    std::fs::write(&pdf, pdf_of(&pages)).unwrap();
    create(&[text, pdf], &CreateOptions::new(archive, Kind::Zip), &Default::default()).unwrap();
    root
}

/// Files for the demonstration, made once.
fn demo(folder: &Path) -> PathBuf {
    let root = folder.join("demo");
    let archive = root.join("도봉산 가을 산행.zip");
    if archive.is_file() {
        return archive;
    }
    let source = root.join("source");
    paint(&source.join("정상에서"), 24);
    paint(&source.join("내려오는 길"), 6);
    for (name, size) in [("코스 안내.pdf", 1_830_000), ("일정표.xlsx", 23_400), ("준비물.txt", 812), ("GPS 기록.gpx", 418_000), ("영상 모음.mp4", 9_400_000)] {
        std::fs::write(source.join(name), (0..size).map(|i: usize| ((i * 7919) >> 5) as u8).collect::<Vec<u8>>()).unwrap();
    }
    let sources: Vec<PathBuf> = std::fs::read_dir(&source).unwrap().map(|e| e.unwrap().path()).collect();
    create(&sources, &CreateOptions::new(archive.clone(), Kind::Zip), &Default::default()).unwrap();
    archive
}

/// A short film with subtitles in two languages, and one that nobody can play. Made once.
fn films(folder: &Path) -> PathBuf {
    let root = folder.join("demo").join("영상");
    let first = root.join("1 정상에서.mp4");
    std::fs::create_dir_all(&root).unwrap();
    let line = |words: &str| format!("1\n00:00:00,000 --> 00:00:03,000\n{words}\n").into_bytes();
    let files = [
        ("1 정상에서.mp4", include_bytes!("../tests/tiny.mp4").to_vec()),
        ("1 정상에서.ko.srt", line("여기가 정상이야!\n바람 좋다…")),
        ("1 정상에서.en.srt", line("We made it!")),
        ("2 내려오는 길.mkv", b"This is not a film. ".repeat(500)),
    ];
    for (name, data) in files.into_iter().filter(|(name, _)| !root.join(name).is_file()) {
        std::fs::write(root.join(name), data).unwrap();
    }
    first
}

/// Half a minute of a quiet tone, twice.
fn songs(folder: &Path) -> PathBuf {
    const RATE: u32 = 44100;
    let root = folder.join("demo").join("음악");
    std::fs::create_dir_all(&root).unwrap();
    for name in ["01 산에 오르는 아침.wav", "02 바람이 부는 능선.wav"] {
        if !root.join(name).is_file() {
            let samples: Vec<u8> = (0..RATE * 30).flat_map(|i| (((i as f32 * 0.06).sin() * 300.0) as i16).to_le_bytes()).collect();
            let numbers = |all: &[u32]| all.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<u8>>();
            // Not packed, one channel, 16 bits.
            let format = numbers(&[16, 1 | 1 << 16, RATE, RATE * 2, 2 | 16 << 16]);
            let size = samples.len() as u32;
            std::fs::write(root.join(name), [&b"RIFF"[..], &numbers(&[36 + size]), b"WAVEfmt ", &format, b"data", &numbers(&[size]), &samples].concat()).unwrap();
        }
    }
    root.join("01 산에 오르는 아침.wav")
}

/// The same in an archive that has to unpack them first.
fn packed_films(folder: &Path) -> PathBuf {
    let archive = folder.join("packed").join("산행 영상.zip");
    if !archive.is_file() {
        let films = films(folder).parent().unwrap().to_path_buf();
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        create(&[films], &CreateOptions { level: Level::Fast, ..CreateOptions::new(archive.clone(), Kind::Zip) }, &Default::default()).unwrap();
    }
    archive
}

/// A folder with archives of all kinds, some of which nobody can look into. Made once.
fn searched(archive: &Path) -> PathBuf {
    let root = archive.parent().unwrap().parent().unwrap().join("searched").join("백업");
    let source = archive.with_file_name("source");
    if root.is_dir() {
        return root;
    }
    let desk = workshop(archive.parent().unwrap());
    let deep = desk.join("2026").join("가을 산행 사진과 영상 원본 모음");
    let memo = desk.join("북한산 백운대 지나서 우이동으로 내려오는 길 메모.txt");
    std::fs::create_dir_all(&deep).unwrap();
    for file in [deep.join("산 정상에서.jpg"), deep.join("산길.mp4"), memo.clone()] {
        std::fs::write(file, vec![7u8; 420_000]).unwrap();
    }
    let made = desk.join("made");
    std::fs::create_dir_all(made.join("작년")).unwrap();
    let pack = |sources: &[PathBuf], name: &str, kind: Kind, password: Option<&str>| {
        let options = CreateOptions { password: password.map(str::to_string), encrypt_names: password.is_some(), ..CreateOptions::new(made.join(name), kind) };
        create(sources, &options, &Default::default()).unwrap();
    };
    pack(&[source.join("준비물.txt"), desk.join("2026")], "산행 사진.zip", Kind::Zip, None);
    pack(std::slice::from_ref(&memo), "문서 모음.7z", Kind::SevenZip, None);
    pack(std::slice::from_ref(&memo), "비밀.7z", Kind::SevenZip, Some("1234"));
    pack(&[memo, desk.join("2026")], "작년/작년에 다녀온 곳을 모두 모아 둔 아주 긴 이름의 압축파일.zip", Kind::Zip, None);
    std::fs::write(made.join("서버 백업.tar.gz"), "x").unwrap();
    std::fs::write(made.join("깨진 파일.zip"), "x").unwrap();
    std::fs::write(made.join("등산 일지.txt"), "x").unwrap();
    std::fs::create_dir_all(root.parent().unwrap()).unwrap();
    std::fs::rename(&made, &root).unwrap();
    std::fs::remove_dir_all(&desk).unwrap();
    root
}

/// Puts more parts into a PNG file, right at its beginning.
fn with_parts(png: &[u8], parts: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let sum = |data: &[u8]| {
        !data.iter().fold(!0u32, |sum, byte| (0..8).fold(sum ^ *byte as u32, |sum, _| if sum & 1 == 1 { sum >> 1 ^ 0xEDB8_8320 } else { sum >> 1 }))
    };
    let part = |(kind, body): &(&[u8; 4], Vec<u8>)| {
        let named = [&kind[..], body].concat();
        [&(body.len() as u32).to_be_bytes()[..], &named, &sum(&named).to_be_bytes()].concat()
    };
    let (head, rest) = png.split_at(33);
    [head.to_vec(), parts.iter().flat_map(part).collect(), rest.to_vec()].concat()
}

/// One picture that a program has painted, one with the notes of a camera, and one without anything. Made once.
fn telling(folder: &Path) -> PathBuf {
    use crate::exif::sample::{ascii, write};
    let root = folder.join("demo").join("정보");
    let names = ["00012-2718281828.png", "IMG_4821.png", "그냥 그림.png"].map(|name| root.join(name));
    if names.iter().all(|path| path.is_file()) {
        return names[0].clone();
    }
    let source = workshop(&root);
    paint(&source, 5);
    let mut painted: Vec<PathBuf> = std::fs::read_dir(&source).unwrap().map(|e| e.unwrap().path()).collect();
    painted.sort();
    let words = "masterpiece, best quality, dobong mountain in autumn, granite peak above a sea of clouds, winding stone path, red and gold maple leaves, \
                 morning light through mist, distant city skyline, (highly detailed:1.2), painterly, wide view <lora:mountain_style_v2:0.7>\n\
                 Negative prompt: lowres, bad anatomy, text, watermark, signature, jpeg artifacts, blurry\n\
                 Steps: 28, Sampler: DPM++ 2M, Schedule type: Karras, CFG scale: 6.5, Seed: 2718281828, Size: 832x1216, Model hash: 67ab2fd8ec, \
                 Model: ponyDiffusionV6XL_v6StartWithThisOne, VAE: sdxl_vae.safetensors, Denoising strength: 0.35, Clip skip: 2, Hires upscale: 1.5, \
                 Hires steps: 12, Hires upscaler: 4x-UltraSharp, Lora hashes: \"mountain_style_v2: 8c1f3a90d2b7\", Version: v1.10.1";
    let workflow = format!("{{\"last_node_id\": 9, \"nodes\": [{}]}}", vec!["{\"id\": 3, \"type\": \"KSampler\", \"pos\": [863, 186]}"; 40].join(", "));
    let ratio = |above: u32, below: u32| [above.to_le_bytes(), below.to_le_bytes()].concat();
    let ratios = |all: [(u32, u32); 3]| all.iter().flat_map(|(above, below)| ratio(*above, *below)).collect::<Vec<u8>>();
    let notes = write(
        true,
        [
            vec![ascii(0x010F, "Canon"), ascii(0x0110, "Canon EOS R5"), ascii(0x0131, "Adobe Lightroom 8.1"), ascii(0x010E, "신선대에서 바라본 아침"), ascii(0x013B, "도봉이")],
            vec![
                (0x829A, 5, 1, ratio(1, 320)),
                (0x829D, 5, 1, ratio(28, 10)),
                (0x8822, 3, 1, vec![3, 0]),
                (0x8827, 3, 1, vec![200, 0]),
                ascii(0x9003, "2026:10:24 07:42:18"),
                ascii(0x9011, "+09:00"),
                (0x9204, 10, 1, ratio(1, 3)),
                (0x9207, 3, 1, vec![5, 0]),
                (0x9209, 3, 1, vec![16, 0]),
                (0x920A, 5, 1, ratio(35, 1)),
                (0xA403, 3, 1, vec![0, 0]),
                ascii(0xA434, "RF24-70mm F2.8 L IS USM"),
            ],
            vec![ascii(1, "N"), (2, 5, 3, ratios([(37, 1), (41, 1), (5534, 100)])), ascii(3, "E"), (4, 5, 3, ratios([(127, 1), (0, 1), (5210, 100)])), (6, 5, 1, ratio(7260, 10))],
        ],
    );
    let text = |name: &str, text: &str| (b"iTXt", [name.as_bytes(), &[0; 5], text.as_bytes()].concat());
    let parts = [vec![text("parameters", words), text("workflow", &workflow)], vec![(b"eXIf", notes)], Vec::new()];
    for ((name, parts), picture) in names.iter().zip(parts).zip([&painted[3], &painted[0], &painted[1]]) {
        // Nobody gets to see half of one, and those that are there already stay.
        let whole = source.join("whole.png");
        std::fs::write(&whole, with_parts(&std::fs::read(picture).unwrap(), &parts)).unwrap();
        if !name.is_file() {
            let _ = std::fs::rename(whole, name);
        }
    }
    std::fs::remove_dir_all(&source).unwrap();
    names[0].clone()
}

/// All of them, whatever is wanted: some pictures show the folder that they are in.
fn samples(folder: &Path) {
    searched(&demo(folder));
    packed_films(folder);
    comics(folder);
    old_comic(folder);
    books(folder);
    papers(folder);
    telling(folder);
}

fn draw(order: &Order, folder: &Path) {
    let archive = demo(folder);
    let wanted = |name: &str| order.only.as_ref().is_none_or(|o| name.starts_with(o));
    let drawn = std::cell::Cell::new(0);
    for dark in [false, true] {
        if order.is_dark.is_some_and(|d| d != dark) {
            continue;
        }
        let place = order.place(folder, dark);
        std::fs::create_dir_all(&place).unwrap();
        let file = |name: &str| {
            drawn.set(drawn.get() + 1);
            place.join(format!("{name}-{}.png", if dark { "dark" } else { "light" }))
        };
        if wanted("job") {
            job(&archive, folder, dark, &file);
        }
        if wanted("home") {
            home(dark, &file);
        }
        if wanted("shelf") {
            shelf(&archive, &packed_films(folder), dark, &file);
        }
        if wanted("dialog") {
            dialogs(&archive, dark, &file);
        }
        for (name, expert) in [("options-beginner", false), ("options-expert", true)] {
            if wanted(name) {
                options(&archive, folder, dark, expert, &file);
            }
        }
        if wanted("options-viewer") && dark {
            viewer_options(&archive, &file);
        }
        if wanted("icons") {
            icons(dark, &file);
        }
        if wanted("viewer") && dark {
            viewer(&archive, &file);
        }
        if wanted("player") && dark {
            player(&films(folder), &file);
        }
        if wanted("music") && dark {
            music(&songs(folder), &file);
        }
        if wanted("facts") && dark {
            facts(&telling(folder), &file);
            facts_of_films(&films(folder), &file);
        }
        if wanted("comic") && dark {
            comic(&comics(folder), &file);
            clear_comic(&old_comic(folder), &file);
        }
        if wanted("book") {
            book(&books(folder), dark, &file);
        }
        if wanted("paper") {
            paper(&papers(folder), dark, &file);
        }
    }
    // Whoever has misspelled a name must not believe that everything looks right.
    assert!(drawn.get() > 0, "there are no pictures called {:?}, or not in this theme", order.only);
}

fn job(archive: &Path, folder: &Path, dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    use crate::config::NewFolder;
    use crate::job::Phase;
    use crate::jobview::{JobView, Pretended};
    let desk = Desk::new(folder);
    let output = desk.0.join("out");
    let start = |request: Request| {
        let mut view = JobView::new(vec![request], Config::default(), Waker::none(), None);
        view.pretend_folder(&output, r"D:\사진\산행");
        view
    };
    let request = || ExtractRequest { destination: Some(output.clone()), ..ExtractRequest::new(archive.to_path_buf(), false) };

    let mut view = start(Request::Extract(request()));
    let mut screen = Screen::new(500.0, 330.0, dark);
    screen.run(&mut view, 0.25);
    view.pretend(Some(Pretended::default()));
    screen.run(&mut view, 2.0);
    screen.save(&file("job-running"));
    view.pretend(None);
    screen.run(&mut view, 1.2);
    screen.save(&file("job-done"));

    // A damaged archive with one good and two broken files.
    let mut data = std::fs::read(archive).unwrap();
    let middle = data.len() / 3;
    data[middle..middle + 200_000].fill(0x55);
    let broken = output.join("깨진 파일.zip");
    std::fs::create_dir_all(&output).unwrap();
    std::fs::write(&broken, data).unwrap();
    let mut view = start(Request::Extract(ExtractRequest { destination: Some(output.clone()), ..ExtractRequest::new(broken, true) }));
    let mut screen = Screen::new(500.0, 330.0, dark);
    screen.run(&mut view, 2.5);
    screen.save(&file("job-trouble"));

    let nothing = output.join("메모.zip");
    std::fs::write(&nothing, "이건 압축파일이 아닙니다").unwrap();
    let mut view = start(Request::Extract(ExtractRequest::new(nothing, true)));
    let mut screen = Screen::new(500.0, 330.0, dark);
    screen.run(&mut view, 1.5);
    screen.save(&file("job-error"));

    let locked = output.join("비밀.7z");
    let options = CreateOptions { password: Some("1234".into()), encrypt_names: true, ..CreateOptions::new(locked.clone(), Kind::SevenZip) };
    create(&[folder.join("demo/source/준비물.txt")], &options, &Default::default()).unwrap();
    let mut view = start(Request::Extract(ExtractRequest { destination: Some(output.clone()), ..ExtractRequest::new(locked, false) }));
    let mut screen = Screen::new(500.0, 330.0, dark);
    screen.run(&mut view, 0.8);
    screen.state.input.text = "wrong".into();
    screen.frame(&mut view);
    screen.key(&mut view, VK_RETURN);
    screen.run(&mut view, 1.2);
    screen.save(&file("job-password"));
    drop(view);

    let options = CreateOptions::new(output.join("새 압축.zip"), Kind::Zip);
    let sources = vec![folder.join("demo/source/준비물.txt")];
    let mut view = start(Request::Create(CreateRequest { sources, options, verify: false, delete_sources: false, away: None }));
    let mut screen = Screen::new(500.0, 330.0, dark);
    screen.run(&mut view, 1.8);
    screen.save(&file("job-created"));

    let options = CreateOptions::new(output.join("새 압축.zip"), Kind::Zip);
    let sources = vec![folder.join("demo/source/준비물.txt")];
    let mut view = start(Request::Create(CreateRequest { sources, options, verify: false, delete_sources: false, away: Some(r"\\nas\share\압축".into()) }));
    let mut screen = Screen::new(500.0, 330.0, dark);
    screen.run(&mut view, 1.8);
    screen.save(&file("job-created-elsewhere"));
    if window::design() != Design::Classic {
        return;
    }

    // Only the bar shows the difference between all of these.
    let opening = Pretended { phase: Phase::Opening, fraction: 0.0, done: 0, total: 0, files: (0, 0), ..Pretended::default() };
    let second = Pretended { number: 1, count: 3, ..Pretended::default() };
    for (name, pretended, pauses) in [("job-opening", opening, false), ("job-paused", Pretended::default(), true), ("job-queue", second, false)] {
        let mut view = start(Request::Extract(request()));
        let mut screen = Screen::new(500.0, 330.0, dark);
        screen.run(&mut view, 0.25);
        view.pretend(Some(pretended));
        screen.run(&mut view, 1.0);
        if pauses {
            view.pause();
            screen.run(&mut view, 0.1);
        }
        screen.save(&file(name));
    }

    // Everything is there already the second time.
    let config = Config { new_folder: NewFolder::Never, ..Config::default() };
    let request = || Request::Extract(ExtractRequest { destination: Some(output.join("same")), ..ExtractRequest::new(archive.to_path_buf(), false) });
    for _ in 0..2 {
        let mut view = JobView::new(vec![request()], config.clone(), Waker::none(), None);
        let mut screen = Screen::new(500.0, 330.0, dark);
        screen.run(&mut view, 1.5);
        screen.save(&file("job-conflict"));
    }
}

/// The main window with its own clock.
struct Stage {
    screen: Screen,
    app: App,
}

impl Stage {
    fn new(start: Start, size: (f32, f32), dark: bool) -> Stage {
        Stage { screen: Screen::new(size.0, size.1, dark), app: App::new(start, Config::load(), Waker::none()) }
    }

    /// Runs until everything is loaded and stands still.
    fn settle(&mut self) {
        let mut calm = 0;
        for _ in 0..6000 {
            self.screen.frame(&mut self.app);
            calm = if self.app.is_calm() { calm + 1 } else { 0 };
            if calm > 45 {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("never got ready");
    }

    fn run(&mut self, seconds: f32) {
        self.screen.run(&mut self.app, seconds);
    }

    /// The same for pictures of something that moves. What has been loaded by then must not depend on how fast this computer is.
    fn run_loaded(&mut self, seconds: f32) {
        for _ in 0..(seconds * 60.0).ceil() as u32 {
            self.load();
            self.screen.frame(&mut self.app);
        }
        self.load();
    }

    /// Runs until everything is loaded while the clock of the window stands still.
    fn load(&mut self) {
        let mut calm = 0;
        for _ in 0..6000 {
            self.screen.frame_after(&mut self.app, 0.0);
            calm = if self.app.is_loading() { 0 } else { calm + 1 };
            // What has only just come into view is asked for a little later.
            if calm > 5 {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("never loaded");
    }

    fn click(&mut self, x: f32, y: f32) {
        self.screen.click(&mut self.app, x, y, false);
    }

    fn double_click(&mut self, x: f32, y: f32) {
        self.click(x, y);
        self.screen.click(&mut self.app, x, y, true);
    }

    fn right_click(&mut self, x: f32, y: f32) {
        self.screen.mouse(x, y);
        self.screen.state.input.right = true;
        self.screen.frame(&mut self.app);
    }

    fn key(&mut self, code: VIRTUAL_KEY) {
        self.screen.key(&mut self.app, code);
    }

    /// In the classic design, with the keyboard, because where the button is depends on the font and the language.
    fn open_view_menu(&mut self) {
        self.screen.state.focus = Some(crate::toolbar::tool_id(crate::command::MENU_VIEW));
        self.key(VK_DOWN);
        self.run(0.2);
    }

    /// Presses the mouse button at one place and lets go of it at another one.
    fn drag(&mut self, from: (f32, f32), to: (f32, f32)) {
        for (at, is_pressed) in [(from, true), (to, false)] {
            self.screen.mouse(at.0, at.1);
            self.screen.frame(&mut self.app);
            let input = &mut self.screen.state.input;
            (input.down, input.pressed, input.released) = (is_pressed, is_pressed, !is_pressed);
            self.screen.frame(&mut self.app);
        }
    }

    fn key_with_shift(&mut self, code: VIRTUAL_KEY) {
        self.screen.state.input.keys.push(Key { code: code.0, ctrl: false, shift: true, alt: false, again: false });
        self.screen.frame(&mut self.app);
    }

    fn key_with_ctrl(&mut self, code: VIRTUAL_KEY) {
        self.screen.state.input.keys.push(Key { code: code.0, ctrl: true, shift: false, alt: false, again: false });
        self.screen.frame(&mut self.app);
    }

    fn write(&mut self, text: &str) {
        self.screen.state.input.text = text.into();
        self.screen.frame(&mut self.app);
    }

    fn save(&mut self, path: PathBuf) {
        self.screen.frame(&mut self.app);
        self.screen.save(&path);
    }
}

const SIZE: (f32, f32) = (1040.0, 700.0);

/// Where to click for a row of the list, counted from zero. In the default design that is `usual`.
fn row(number: usize, usual: f32) -> f32 {
    if window::design() == Design::Classic { 145.0 + 26.0 * number as f32 } else { usual }
}

fn home(dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    let recent = [
        r"D:\사진\도봉산 가을 산행.zip",
        r"C:\Users\나\Downloads\여름 휴가 원본.7z",
        r"D:\사진\2026 제주도",
        r"H:\백업\프로젝트 자료 최종.part01.rar",
        r"C:\Users\나\Downloads\만화 단행본 모음.cbz",
        r"C:\Users\나\Desktop\회의록.zip",
    ];
    for (name, size, recent) in [("home", SIZE, &recent[..]), ("home-first", SIZE, &[]), ("home-small", (640.0, 470.0), &recent[..])] {
        let mut stage = Stage::new(Start::Home, size, dark);
        stage.app.pretend_recent(recent.iter().map(PathBuf::from).collect());
        stage.settle();
        stage.save(file(name));
    }
    for (name, size) in [("home-font", SIZE), ("home-font-small", (640.0, 470.0))] {
        let mut stage = Stage::new(Start::Home, size, dark);
        stage.app.pretend_recent(recent.iter().map(PathBuf::from).collect());
        stage.app.pretend_no_font();
        stage.settle();
        stage.save(file(name));
    }
    if window::design() != Design::Classic {
        return;
    }

    let small = (640.0, 470.0);
    use_sample(Config { no_records: true, ..Config::default() });
    for (name, recent) in [("home-secret", &recent[..]), ("home-secret-empty", &[])] {
        let mut stage = Stage::new(Start::Home, SIZE, dark);
        stage.app.pretend_recent(recent.iter().map(PathBuf::from).collect());
        stage.settle();
        stage.save(file(name));
    }
    use_sample(Config::default());
    // More drives than there is room for, and a row with the mouse over it.
    let mut stage = Stage::new(Start::Home, small, dark);
    stage.app.pretend_recent(recent.iter().map(PathBuf::from).collect());
    stage.app.pretend_drives(('C'..='N').map(|letter| format!(r"{letter}:\").into()).collect());
    stage.screen.mouse(120.0, row(2, 0.0));
    stage.settle();
    stage.run(0.6);
    stage.save(file("home-drives"));
    stage.screen.state.focus = Some(crate::ui::id("more-drives"));
    stage.key(VK_DOWN);
    stage.run(0.2);
    stage.save(file("home-drives-menu"));
}

fn shelf(archive: &Path, films: &Path, dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), SIZE, dark);
    stage.settle();
    stage.save(file("shelf-archive"));
    let at = row(3, 260.0);
    stage.click(300.0, at);
    stage.right_click(300.0, at);
    stage.run(0.4);
    stage.save(file("shelf-menu"));
    stage.key(VK_ESCAPE);
    stage.key(VK_ESCAPE);
    if window::design() == Design::Classic {
        stage.right_click(300.0, row(0, 0.0) - 26.0);
        stage.run(0.4);
        stage.save(file("shelf-columns-menu"));
        stage.key(VK_ESCAPE);
    }

    // Into the folder with the pictures.
    stage.double_click(300.0, row(1, 190.0));
    stage.run_loaded(0.05);
    stage.save(file("shelf-enter"));
    stage.settle();
    let is_classic = window::design() == Design::Classic;
    let mut tile = (420.0, 330.0);
    if is_classic {
        // Nothing but the menu leads from the list to the pictures with the keyboard.
        stage.open_view_menu();
        stage.save(file("shelf-view-menu"));
        stage.key(VK_DOWN);
        stage.key(VK_DOWN);
        stage.key(VK_RETURN);
        stage.settle();
        tile = stage.app.middle_of_tile(1).expect("the menu shows no pictures");
    }
    stage.screen.mouse(tile.0, tile.1);
    stage.run(0.6);
    stage.save(file("shelf-gallery"));

    // A thumbnail grows into the viewer and shrinks back.
    stage.double_click(tile.0, tile.1);
    let flights = [("flight-1", 0.034), ("flight-2", 0.05), ("flight-3", 0.09)];
    // Without motion, it is there with the first of them.
    for (name, seconds) in flights.into_iter().take(if is_classic { 1 } else { 3 }) {
        stage.run_loaded(seconds);
        stage.save(file(name));
    }
    stage.settle();
    stage.key(VK_ESCAPE);
    stage.run_loaded(0.08);
    stage.save(file("flight-back"));
    stage.settle();

    stage.screen.state.input.dragging = true;
    stage.screen.mouse(300.0, 400.0);
    stage.run(0.5);
    stage.save(file("shelf-drop"));
    stage.screen.state.input.dragging = false;

    // The folder on disk that holds the archive.
    let folder = archive.parent().unwrap().to_path_buf();
    let mut stage = Stage::new(Start::Path(folder), SIZE, dark);
    stage.settle();
    stage.click(300.0, row(1, 198.0));
    stage.settle();
    stage.save(file("shelf-folder"));

    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), (640.0, 470.0), dark);
    stage.settle();
    stage.save(file("shelf-small"));
    if is_classic {
        // The other end of a list that is wider than the window.
        stage.screen.mouse(300.0, 300.0);
        stage.run(0.1);
        (stage.screen.state.input.wheel, stage.screen.state.input.shift) = (9.0, true);
        stage.run(0.1);
        stage.screen.state.input.shift = false;
        stage.save(file("shelf-small-end"));
    }
    // A box from the empty place below the rows, with the button still down.
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), SIZE, dark);
    stage.settle();
    stage.screen.mouse(900.0, 560.0);
    stage.run(0.1);
    (stage.screen.state.input.down, stage.screen.state.input.pressed) = (true, true);
    stage.run(0.1);
    stage.screen.mouse(420.0, row(1, 210.0));
    stage.run(0.6);
    stage.save(file("shelf-box"));

    // Looking for a name in all archives of a folder.
    let many = searched(archive);
    for (name, size) in [("shelf-search", SIZE), ("shelf-search-small", (640.0, 470.0))] {
        let mut stage = Stage::new(Start::Path(many.clone()), size, dark);
        stage.settle();
        stage.screen.state.input.keys.push(Key { code: VK_F.0, ctrl: true, shift: true, alt: false, again: false });
        stage.run(0.5);
        stage.save(file(&format!("{name}-empty")));
        stage.write("산");
        stage.save(file(&format!("{name}-begins")));
        stage.settle();
        // Also below the folder.
        stage.screen.state.focus = Some(crate::ui::id("in-subfolders"));
        stage.key(VK_SPACE);
        stage.settle();
        stage.key(VK_DOWN);
        stage.key(VK_DOWN);
        stage.run(0.4);
        stage.save(file(name));
    }

    // The button says what it takes to play a film, and the mouse asks why.
    for (name, archive) in [("shelf-film-stored", archive), ("shelf-film-packed", films)] {
        let mut stage = Stage::new(Start::Path(archive.to_path_buf()), SIZE, dark);
        stage.settle();
        if is_classic {
            stage.open_view_menu();
        } else {
            stage.screen.mouse(560.0, 666.0);
        }
        stage.run(0.8);
        stage.save(file(name));
    }
}

fn dialogs(archive: &Path, dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    use crate::app::Go;
    use crate::compress::CompressForm;
    use crate::convert::ConvertOutcome;
    use crate::convertform::ConvertForm;
    use crate::forms::{Dialog, ExtractForm};
    use crate::licenses::Licenses;
    use crate::partsform::PartsForm;
    use crate::settings::Tab;
    use crate::setup::Offer;
    use crate::setupform::SetupForm;
    use crate::update::{Next, Parts, Release};
    use crate::updateform::UpdateForm;
    let sources = vec![archive.with_file_name("source").join("준비물.txt"), archive.to_path_buf()];
    let request = || vec![ExtractRequest::new(archive.to_path_buf(), false)];
    let home = archive.parent().unwrap().to_path_buf();
    let whole = Parts { codec: true, font: true };
    let all = [
        ("dialog-extract", Dialog::Extract(Box::new(ExtractForm::new(request(), home, "도봉산 가을 산행.zip".into(), true)))),
        ("dialog-compress", Dialog::Compress(Box::new(CompressForm::new(sources.clone())))),
        ("dialog-compress-elsewhere", Dialog::Compress(Box::new(CompressForm::sample(sources)))),
        ("dialog-settings", Dialog::settings(Tab::General)),
        ("dialog-archives", Dialog::Archives(vec![archive.to_path_buf(), archive.with_file_name("b.zip")])),
        ("dialog-notice", Dialog::notice("열지 못했습니다", "메모.zip\n압축파일이 아니거나 지원하지 않는 형식입니다.")),
        ("dialog-confirm", Dialog::confirm("압축파일에서 삭제할까요?", "‘준비물.txt’\n압축파일에서 빼면 되돌릴 수 없습니다.", "삭제", true, Go::Home)),
        ("dialog-install", Dialog::Setup(SetupForm::offer(Offer::Install))),
        ("dialog-update", Dialog::Setup(SetupForm::offer(Offer::Update { from: "0.9.0".into() }))),
        ("dialog-welcome", Dialog::Setup(SetupForm::welcome())),
        ("dialog-remove", Dialog::Setup(SetupForm::remove())),
        ("dialog-update-found", Dialog::Update(UpdateForm::found(Release::sample()))),
        ("dialog-update-full", Dialog::Update(UpdateForm::sample(Release::sample()))),
        ("dialog-update-failed", Dialog::Update(UpdateForm::failed("업데이트 서버에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요."))),
        ("dialog-font-failed", Dialog::Parts(PartsForm::font().failed("글꼴을 받는 곳에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요."))),
        ("dialog-full-failed", Dialog::Parts(PartsForm::new(Next::Full(whole)).failed("업데이트 서버에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요."))),
        ("dialog-codec-failed", Dialog::Parts(PartsForm::new(Next::Codec).failed("업데이트 서버에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요."))),
        ("dialog-licenses", Dialog::Licenses(Licenses::new())),
    ];
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), SIZE, dark);
    stage.settle();
    for (name, dialog) in all {
        stage.app.ask(dialog);
        stage.run(0.8);
        stage.save(file(name));
        if name == "dialog-settings" {
            stage.screen.mouse(520.0, 400.0);
            stage.screen.state.input.wheel = 30.0;
            stage.run(1.0);
            stage.save(file("dialog-settings-end"));
        }
        stage.key(VK_ESCAPE);
        stage.run(0.1);
    }
    stage.screen.state.input.keys.push(Key { code: VK_RETURN.0, ctrl: false, shift: false, alt: true, again: false });
    stage.run(0.8);
    stage.save(file("dialog-info"));
    stage.key(VK_ESCAPE);
    stage.run(0.1);
    // By key, for whatever comes first in there. The second one is a name that nothing can have.
    stage.key(VK_DOWN);
    stage.key(VK_F2);
    stage.run(0.8);
    stage.save(file("dialog-rename"));
    stage.write("a?");
    stage.run(0.1);
    stage.save(file("dialog-rename-refused"));
    stage.key(VK_ESCAPE);
    stage.run(0.1);
    let photos = || ["IMG_2301.heic", "IMG_2308.heic", "도봉산 정상.png", "단풍.jpg"].map(PathBuf::from).to_vec();
    let outcome = ConvertOutcome {
        converted: photos()[1..3].to_vec(),
        skipped: 1,
        failed: vec![("IMG_2301.heic".into(), "이 컴퓨터의 Windows가 읽지 못하는 형식입니다. FFmpeg가 있어야 변환할 수 있습니다.".into())],
        was_stopped: false,
        source_bytes: 14_889_779,
        output_bytes: 2_936_013,
    };
    let forms = [
        ("dialog-convert", ConvertForm::new(photos())),
        ("dialog-convert-ffmpeg", ConvertForm::new(photos()).lacking()),
        ("dialog-convert-done", ConvertForm::new(photos()).done(outcome)),
    ];
    for (name, form) in forms {
        stage.app.ask(Dialog::Convert(Box::new(form)));
        stage.run(0.8);
        stage.save(file(name));
        stage.key(VK_ESCAPE);
        stage.run(0.1);
    }
    stage.settle();
    // Only with the new design, because it looks the same in both of them but for the shapes.
    if window::design() == Design::Classic {
        stage.app.ask(Dialog::Design);
        stage.run(0.8);
        stage.save(file("dialog-design"));
    }
}

fn viewer(archive: &Path, file: &dyn Fn(&str) -> PathBuf) {
    let mut stage = Stage::new(Start::Look(archive.to_path_buf()), (1100.0, 720.0), false);
    stage.screen.mouse(500.0, 300.0);
    stage.settle();
    for _ in 0..4 {
        stage.key(VK_RIGHT);
    }
    stage.screen.mouse(520.0, 640.0);
    stage.settle();
    stage.run(0.8);
    stage.save(file("viewer"));

    for _ in 0..3 {
        stage.key(VK_ADD);
    }
    stage.run(0.5);
    stage.save(file("viewer-zoom"));
    stage.key(VK_0);

    stage.right_click(700.0, 260.0);
    stage.run(0.5);
    stage.save(file("viewer-menu"));
    stage.key(VK_ESCAPE);

    // A part of it is chosen, in the shape that comes first after the free one, and then of the picture in a mirror.
    stage.key(VK_C);
    stage.run(0.8);
    stage.save(file("viewer-crop"));
    stage.screen.state.focus = Some(crate::ui::id("crop-aspect") ^ (10 + 4));
    stage.key(VK_SPACE);
    for button in ["crop-turn", "crop-mirror"] {
        stage.screen.state.focus = Some(crate::ui::id(button));
        stage.key(VK_SPACE);
    }
    stage.screen.state.focus = None;
    stage.run(0.8);
    stage.save(file("viewer-crop-turned"));
    stage.key(VK_ESCAPE);
    stage.run(0.8);

    // Like a book, then one long strip, chosen in the toolbar.
    stage.click(631.0, 625.0);
    stage.settle();
    stage.save(file("viewer-comic"));
    stage.click(667.0, 625.0);
    stage.settle();
    stage.screen.state.input.wheel = 3.0;
    stage.run(1.0);
    stage.settle();
    stage.save(file("viewer-strip"));
}

/// What is known about pictures.
fn facts(first: &Path, file: &dyn Fn(&str) -> PathBuf) {
    let mut stage = Stage::new(Start::Path(first.to_path_buf()), (1100.0, 720.0), true);
    stage.settle();
    stage.key(VK_TAB);
    stage.run(0.6);
    stage.save(file("facts-hint"));
    // Until the tools have gone away.
    stage.run(4.0);
    stage.save(file("facts-brief"));
    stage.key(VK_TAB);
    stage.run(0.8);
    stage.screen.mouse(900.0, 330.0);
    stage.run(0.3);
    stage.save(file("facts-full"));
    stage.click(900.0, 330.0);
    stage.screen.state.input.wheel = 6.0;
    stage.run(0.6);
    stage.save(file("facts-more"));
    stage.key(VK_RIGHT);
    stage.screen.mouse(400.0, 640.0);
    stage.settle();
    stage.save(file("facts-photo"));
    for _ in 0..2 {
        stage.key(VK_TAB);
    }
    stage.screen.mouse(-1e4, -1e4);
    stage.run(4.0);
    stage.save(file("facts-photo-brief"));
    stage.key(VK_RIGHT);
    stage.settle();
    stage.key(VK_TAB);
    stage.settle();
    stage.save(file("facts-nothing"));
}

/// The same for films.
fn facts_of_films(film: &Path, file: &dyn Fn(&str) -> PathBuf) {
    use_sample(Config { video_volume: 0, video_loop: true, ..Config::default() });
    let mut stage = Stage::new(Start::Path(film.to_path_buf()), (1100.0, 720.0), true);
    stage.settle();
    stage.key(VK_SPACE);
    // Everything can be seen from before. The controls go away again.
    stage.settle();
    stage.run(4.0);
    stage.screen.mouse(900.0, 200.0);
    stage.run(0.5);
    stage.save(file("facts-film"));
    stage.screen.state.input.wheel = 6.0;
    stage.run(0.6);
    stage.save(file("facts-film-more"));
    stage.key(VK_TAB);
    stage.key(VK_TAB);
    stage.screen.mouse(-1e4, -1e4);
    stage.run(4.0);
    stage.save(file("facts-film-brief"));
    stage.key(VK_NEXT);
    stage.settle();
    stage.run(4.0);
    stage.save(file("facts-film-card"));
    use_sample(Config::default());
}

/// A player without a window around it.
struct Page(Player);
impl View for Page {
    fn frame(&mut self, ui: &mut Ui) {
        self.0.frame(ui, 1.0, true);
    }

    fn backdrop(&self) -> Option<(Color, Theme)> {
        Some(self.0.backdrop())
    }
}

fn player(film: &Path, file: &dyn Fn(&str) -> PathBuf) {
    // Nobody wants to hear it.
    use_sample(Config { video_volume: 0, video_loop: true, ..Config::default() });
    let mut stage = Stage::new(Start::Path(film.to_path_buf()), (1100.0, 720.0), true);
    stage.settle();
    stage.key(VK_SPACE);
    stage.screen.mouse(520.0, 640.0);
    stage.run(0.6);
    // It has come to a stop somewhere. This is always the same place.
    stage.click(334.0, 709.0);
    stage.screen.mouse(520.0, 640.0);
    stage.settle();
    stage.run(0.6);
    stage.save(file("player"));
    stage.click(727.0, 676.0);
    stage.run(0.5);
    stage.save(file("player-subtitles"));
    stage.key(VK_ESCAPE);
    stage.right_click(300.0, 200.0);
    stage.run(0.5);
    stage.save(file("player-menu"));
    stage.key(VK_ESCAPE);
    // The next one is no film.
    stage.key(VK_NEXT);
    stage.settle();
    stage.screen.mouse(530.0, 640.0);
    stage.run(0.5);
    stage.save(file("player-card"));

    // The same one on a computer without ffmpeg, before it comes and on its way.

    let (films, at) = Films::around(&film.with_file_name("2 내려오는 길.mkv")).unwrap();
    let mut page = Page(Player::without_ffmpeg(films, at, &Config::load()));
    let mut screen = Screen::new(1100.0, 720.0, true);
    while page.0.is_loading() {
        screen.run(&mut page, 0.1);
    }
    screen.run(&mut page, 0.5);
    screen.save(&file("player-ask"));
    screen.click(&mut page, 710.0, 421.0, false);
    screen.run(&mut page, 0.5);
    screen.save(&file("player-bring"));
    use_sample(Config::default());
}

/// In the window that it is opened in, in the smallest one, and in one that it shares with other things.
fn music(song: &Path, file: &dyn Fn(&str) -> PathBuf) {
    use_sample(Config { video_volume: 0, ..Config::default() });
    for (name, size) in [("music", (500.0, 165.0)), ("music-smallest", (380.0, 148.0)), ("music-large", (1040.0, 700.0))] {
        let mut stage = Stage::new(Start::Path(song.to_path_buf()), size, true);
        stage.settle();
        stage.save(file(name));
        stage.key(VK_SPACE);
        // Somewhere in the middle, and always at the same place.
        stage.click(size.0 * 0.36, size.1 - 54.0);
        stage.settle();
        stage.screen.mouse(-1e4, -1e4);
        stage.run(1.5);
        stage.save(file(&format!("{name}-paused")));
        stage.right_click(150.0, 60.0);
        stage.run(0.5);
        stage.save(file(&format!("{name}-menu")));
        stage.key(VK_ESCAPE);
        stage.key(VK_PRIOR);
        stage.run(0.3);
        stage.save(file(&format!("{name}-says")));
        stage.click(size.0 - 17.0, size.1 - 54.0);
        stage.screen.mouse(-1e4, -1e4);
        stage.key(VK_SPACE);
        for _ in 0..60 {
            stage.run(0.05);
            std::thread::sleep(Duration::from_millis(10));
        }
        stage.save(file(&format!("{name}-over")));
    }
    // What the window makes of itself for that.
    let mut stage = Stage::new(Start::Path(song.to_path_buf()), (700.0, 400.0), true);
    stage.settle();
    stage.key(VK_TAB);
    stage.settle();
    stage.save(file("music-facts"));
    stage.key(VK_TAB);
    // Something that Windows does not know, on a computer without ffmpeg.
    let strange = song.with_file_name("다른 형식").join("노래.ape");
    std::fs::create_dir_all(strange.parent().unwrap()).unwrap();
    std::fs::write(&strange, b"This is no music. ".repeat(500)).unwrap();
    let (songs, at) = Films::around(&strange).unwrap();
    let mut page = Page(Player::without_ffmpeg(songs, at, &Config::load()));
    let mut screen = Screen::new(560.0, 310.0, true);
    while page.0.is_loading() {
        screen.run(&mut page, 0.1);
    }
    screen.run(&mut page, 0.5);
    screen.save(&file("music-ask"));
    use_sample(Config::default());
}

/// What can be set, for beginners or for experts.
fn options(archive: &Path, folder: &Path, dark: bool, expert: bool, file: &dyn Fn(&str) -> PathBuf) {
    use crate::compress::CompressForm;
    use crate::config::{Counter, NewFolder};
    use crate::forms::{Dialog, ExtractForm};
    use crate::jobview::JobView;
    use crate::settings::Tab;

    // As many pictures as it takes to see all of a list.
    let scroll_through = |dialog: Dialog, size: (f32, f32), name: &str, prepare: &dyn Fn(&mut Stage)| {
        let mut stage = Stage::new(Start::Home, size, dark);
        stage.settle();
        stage.app.ask(dialog);
        stage.run(0.5);
        prepare(&mut stage);
        let mut last = Vec::new();
        for part in 1..=6 {
            // A blinking caret would look like something new.
            stage.screen.state.focus = if part > 1 { None } else { stage.screen.state.focus };
            stage.screen.mouse(20.0, size.1 / 2.0);
            for _ in 0..100 {
                stage.screen.frame(&mut stage.app);
            }
            let pixels = stage.screen.canvas.read_pixels().unwrap().data;
            if pixels == last {
                break;
            }
            last = pixels;
            stage.save(file(&format!("options-{}-{name}-{part}", if expert { "expert" } else { "beginner" })));
            stage.screen.state.input.wheel = 5.4;
            stage.screen.frame(&mut stage.app);
        }
    };
    use_sample(Config { expert, ..Config::default() });
    for tab in Tab::ALL {
        scroll_through(Dialog::settings(tab), (644.0, 664.0), &format!("{tab:?}"), &|_| {});
    }
    let sources = || vec![archive.with_file_name("source").join("준비물.txt"), archive.to_path_buf()];
    let form = || Dialog::Compress(Box::new(CompressForm::new(sources())));
    scroll_through(form(), (584.0, 704.0), "create", &|_| {});
    scroll_through(form(), (640.0, 470.0), "create-low", &|stage| {
        // Down to the password, which has to come into view. ZIP cannot handle this one.
        for _ in 0..if expert { 17 } else { 13 } {
            stage.key(VK_TAB);
        }
        stage.screen.state.input.text = "비밀".into();
        stage.screen.frame(&mut stage.app);
    });
    let requests = vec![ExtractRequest::new(archive.to_path_buf(), false)];
    let extract = ExtractForm::new(requests, archive.parent().unwrap().to_path_buf(), "도봉산 가을 산행.zip".into(), true);
    scroll_through(Dialog::Extract(Box::new(extract)), (640.0, 640.0), "extract", &|_| {});

    // Something has been changed, which beginners get to know as well.
    let method = dz_engine::create::Method::Lzma;
    use_sample(Config { expert, zip_method: method, threads: 2, counter: Counter::Never, ..Config::default() });
    scroll_through(Dialog::settings(Tab::Compressing), (644.0, 664.0), "changed", &|stage| {
        if expert {
            // The list of all sizes.
            stage.click(541.0, if window::design() == Design::Classic { 463.0 } else { 540.0 });
            stage.run(0.4);
            stage.save(file("options-expert-list"));
            stage.key(VK_ESCAPE);
        }
    });
    if !expert {
        return scroll_through(form(), (584.0, 704.0), "changed-create", &|_| {});
    }

    // Files with the same names.
    let desk = Desk::new(folder);
    let output = desk.0.join("same");
    let config = Config { expert: true, new_folder: NewFolder::Never, ..Config::default() };
    let request = || Request::Extract(ExtractRequest { destination: Some(output.clone()), ..ExtractRequest::new(archive.to_path_buf(), false) });
    for _ in 0..2 {
        let mut view = JobView::new(vec![request()], config.clone(), Waker::none(), None);
        let mut screen = Screen::new(500.0, 330.0, dark);
        screen.run(&mut view, 1.5);
        screen.save(&file("options-expert-same-names"));
    }
}

/// What the viewer makes of its options.
fn viewer_options(archive: &Path, file: &dyn Fn(&str) -> PathBuf) {
    use crate::config::{Amount, Background, Controls, Counter, PageMode, PhotoSize};
    let look = |config: Config| {
        use_sample(config);
        let mut stage = Stage::new(Start::Look(archive.to_path_buf()), (1100.0, 720.0), false);
        stage.screen.mouse(500.0, 300.0);
        stage.settle();
        stage.run(0.7);
        for _ in 0..4 {
            stage.key(VK_RIGHT);
        }
        stage.settle();
        stage
    };
    let mut stage = look(Config { controls: Controls::Near, ..Config::default() });
    for (name, x, y) in [("away", 520.0, 330.0), ("below", 520.0, 690.0), ("above", 480.0, 12.0)] {
        stage.screen.mouse(x, y);
        stage.run(2.5);
        stage.save(file(&format!("options-viewer-near-{name}")));
    }
    let gray = Config { controls: Controls::Always, background: Background::Gray, film: false, click_sides: true, ..Config::default() };
    let mut stage = look(gray);
    stage.screen.mouse(1080.0, 330.0);
    stage.run(2.5);
    stage.save(file("options-viewer-always"));
    let white = Config { background: Background::White, checkerboard: true, counter: Counter::Always, photo_size: PhotoSize::Actual, ..Config::default() };
    let mut stage = look(white);
    stage.run(2.5);
    stage.save(file("options-viewer-white"));
    let pairs = Config { photos: PageMode::Comic, film_size: Amount::Large, controls: Controls::Always, ..Config::default() };
    look(pairs).save(file("options-viewer-pairs"));
    // A comic without anything on top of it, even where a click turns the page.
    let mut stage = look(Config { comic_controls: Controls::Near, comic_counter: Counter::Never, ..Config::default() });
    stage.key(VK_B);
    stage.settle();
    stage.key(VK_RIGHT);
    for (name, x, y) in [("side", 1080.0, 330.0), ("below", 520.0, 690.0)] {
        stage.screen.mouse(x, y);
        // Still moving, so that tools would be there if they were not to wait.
        stage.run(0.5);
        stage.save(file(&format!("options-viewer-comic-{name}")));
    }
    use_sample(Config::default());
}

/// All icons in the sizes of Explorer, without any scaling.
fn icons(dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    use crate::icons::{parcel, FAMILIES};
    let labels = ["ZIP", "7Z", "RAR", "GZ", "CBZ", "EPUB", "ISO", "LZH", "", ""];
    let c = Canvas::offscreen(1000.0, labels.len() as f32 * 145.0 + 20.0, 1.0).unwrap();
    c.begin(Color::hex(if dark { 0x202020 } else { 0xFFFFFF }));
    for (row, label) in labels.into_iter().enumerate() {
        let mut x = 14.0;
        for size in [16.0, 20.0, 24.0, 32.0, 36.0, 48.0, 64.0, 96.0, 128.0, 256.0] {
            let rect = Rect::new(x, 10.0 + row as f32 * 145.0, size, size);
            let rect = if size == 256.0 { Rect { w: 128.0, h: 128.0, ..rect } } else { rect };
            match FAMILIES.get(row) {
                Some(family) => parcel(&c, rect, family, label),
                None if row == FAMILIES.len() => crate::icons::photo(&c, rect),
                None => crate::mountain::emblem(&c, rect),
            }
            x += rect.w + 22.0;
        }
    }
    c.end(false).unwrap();
    c_save(&c, &file("icons"));
}

fn c_save(c: &Canvas, path: &Path) {
    gfx::encode_png(&c.read_pixels().unwrap(), path).unwrap();
}

fn comic(archive: &Path, file: &dyn Fn(&str) -> PathBuf) {
    // A comic archive opens in the viewer right away.
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), (1280.0, 800.0), false);
    stage.screen.mouse(640.0, 720.0);
    stage.settle();
    stage.save(file("comic-cover"));
    stage.key(VK_RIGHT);
    stage.run(0.2);
    stage.save(file("comic-open"));
    stage.settle();
    // What was said about the pages is gone.
    stage.run(4.0);
    stage.screen.mouse(1200.0, 400.0);
    stage.run(0.4);
    stage.save(file("comic-pair"));
    stage.key(VK_RIGHT);
    for name in ["comic-flip-1", "comic-flip-2", "comic-flip-3", "comic-flip-4"] {
        stage.run(0.075);
        stage.save(file(name));
    }
    stage.settle();
    stage.key(VK_T);
    stage.settle();
    stage.save(file("comic-trimmed"));
    stage.key(VK_T);
    stage.settle();

    // Up to the drawing across both pages, and halfway back.
    for _ in 0..2 {
        stage.key(VK_RIGHT);
        stage.settle();
    }
    stage.save(file("comic-wide"));
    stage.key(VK_LEFT);
    stage.run(0.2);
    stage.save(file("comic-wide-flip"));
    stage.settle();

    // The last pages, the way to the next volume, and its cover.
    stage.key(VK_END);
    stage.settle();
    stage.key(VK_RIGHT);
    stage.run(0.6);
    stage.save(file("comic-end"));
    stage.key(VK_RIGHT);
    stage.settle();
    stage.screen.mouse(640.0, 720.0);
    stage.run(0.5);
    stage.save(file("comic-next"));

    // Other pairs, and what else can be done about them.
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), (1280.0, 800.0), false);
    stage.settle();
    stage.key(VK_RIGHT);
    stage.settle();
    stage.key_with_shift(VK_RIGHT);
    stage.settle();
    stage.run(0.4);
    stage.save(file("comic-shifted"));
    stage.right_click(300.0, 60.0);
    stage.run(0.4);
    stage.save(file("comic-pair-menu"));

    // Not enough room for two pages.
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), (640.0, 800.0), false);
    stage.settle();
    stage.key(VK_RIGHT);
    stage.settle();
    stage.key(VK_RIGHT);
    stage.run(0.2);
    stage.save(file("comic-narrow"));
    stage.settle();
    stage.right_click(300.0, 160.0);
    stage.run(0.4);
    stage.save(file("comic-menu"));
}

/// Faded pages, and how they look when somebody wants them to be clearer.
fn clear_comic(archive: &Path, file: &dyn Fn(&str) -> PathBuf) {
    let mut stage = Stage::new(Start::Path(archive.to_path_buf()), (1280.0, 800.0), false);
    stage.screen.mouse(1200.0, 400.0);
    stage.settle();
    stage.key(VK_RIGHT);
    stage.settle();
    stage.save(file("comic-faded"));
    stage.key(VK_E);
    stage.run(0.6);
    stage.save(file("comic-clear"));
    stage.settle();
    for name in ["comic-clear-flip", "comic-clear-next"] {
        stage.key(VK_RIGHT);
        stage.run(0.2);
        stage.save(file(name));
        stage.settle();
    }
    stage.key(VK_HOME);
    stage.settle();
    stage.right_click(700.0, 100.0);
    stage.run(0.4);
    stage.save(file("comic-clear-cover"));
}

/// Draws pages from all over a book, for trying real ones.
pub fn leaf(path: &Path, folder: &Path) {
    const SIZE: (f32, f32) = (1280.0, 800.0);
    crate::registry::FROZEN.store(true, std::sync::atomic::Ordering::Relaxed);
    use_sample(Config::default());
    std::fs::create_dir_all(folder).unwrap();
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    let clock = std::time::Instant::now();
    let mut stage = Stage::new(Start::Path(path.to_path_buf()), SIZE, false);
    stage.screen.mouse(640.0, 400.0);
    stage.settle();
    println!("{name}: ready after {:.1} s", clock.elapsed().as_secs_f32());
    stage.save(folder.join(format!("{name}-0.png")));
    stage.key(VK_T);
    stage.run(0.4);
    stage.save(folder.join(format!("{name}-contents.png")));
    stage.key(VK_ESCAPE);
    for part in 1..=5 {
        // On the line along the lower edge.
        stage.screen.mouse(640.0, 760.0);
        stage.run(0.3);
        stage.click(12.0 + (SIZE.0 - 24.0) * part as f32 / 5.5, 790.0);
        stage.settle();
        stage.save(folder.join(format!("{name}-{part}.png")));
    }
}

/// Texts and PDF files, from a folder and out of an archive.
fn paper(root: &Path, dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    let wide = (1280.0, 800.0);
    let mut stage = Stage::new(Start::Path(root.join("산에서 온 편지.txt")), wide, dark);
    stage.screen.mouse(640.0, 40.0);
    stage.settle();
    stage.save(file("paper-text"));
    for _ in 0..2 {
        stage.key(VK_RIGHT);
        stage.settle();
    }
    stage.key(VK_T);
    stage.run(0.5);
    stage.save(file("paper-contents"));
    stage.key(VK_ESCAPE);
    stage.right_click(700.0, 300.0);
    stage.run(0.4);
    stage.save(file("paper-menu"));
    stage.key(VK_ESCAPE);
    // The folder that it lies in.
    stage.key(VK_G);
    stage.settle();
    stage.save(file("paper-folder"));
    stage.right_click(300.0, 230.0);
    stage.run(0.4);
    stage.save(file("paper-folder-menu"));

    let mut stage = Stage::new(Start::Path(root.join("산행일기 화집.pdf")), wide, dark);
    stage.screen.mouse(640.0, 720.0);
    stage.settle();
    stage.save(file("paper-pdf"));
    stage.key(VK_RIGHT);
    stage.settle();
    stage.run(0.8);
    stage.save(file("paper-pdf-pair"));
    for _ in 0..6 {
        stage.key(VK_ADD);
    }
    stage.settle();
    stage.run(0.6);
    stage.save(file("paper-pdf-zoom"));

    // Out of an archive, and back into it.
    let mut stage = Stage::new(Start::Path(root.join("읽을거리.zip")), SIZE, dark);
    stage.settle();
    stage.double_click(300.0, row(1, 198.0));
    stage.settle();
    stage.save(file("paper-inside"));
    stage.key(VK_ESCAPE);
    stage.settle();
    stage.save(file("paper-back"));

    // How much of everything has been read, in a window that writes nothing down.
    let folders = root.with_file_name("source");
    let own = |origin: Origin| crate::comic::keys(&origin).own;
    let files = [("산에서 온 편지.txt", 42), ("산행일기 화집.pdf", 100), ("읽을거리.zip", 7)].map(|(name, read)| (own(Origin::Archive(root.join(name))), read));
    let covers = [("정상에서", 65), ("내려오는 길", 100)].map(|(name, read)| (own(Origin::Folder(folders.join(name))), read));
    config::use_sample_progress(files.into_iter().chain(covers).collect());
    use_sample(Config { no_records: true, ..Config::default() });
    for (name, folder) in [("files", root), ("covers", &folders)] {
        let mut stage = Stage::new(Start::Path(folder.to_path_buf()), SIZE, dark);
        stage.settle();
        stage.save(file(&format!("paper-read-{name}")));
        if window::design() == Design::Classic {
            stage.app.show_pictures();
        } else {
            stage.click(960.0, 75.0);
        }
        stage.settle();
        stage.save(file(&format!("paper-read-{name}-tiles")));
    }
    config::use_sample_progress(Default::default());
    use_sample(Config::default());
}

/// Books with text.
fn book(first: &Path, dark: bool, file: &dyn Fn(&str) -> PathBuf) {
    use crate::config::{BookFont, Paper};
    let open = |path: &Path, size: (f32, f32)| {
        let mut stage = Stage::new(Start::Path(path.to_path_buf()), size, dark);
        stage.screen.mouse(size.0 / 2.0, size.1 / 2.0);
        stage.settle();
        stage
    };
    let wide = (1280.0, 800.0);
    let mut stage = open(first, wide);
    stage.save(file("book-cover"));
    stage.key(VK_RIGHT);
    stage.run(0.25);
    stage.save(file("book-flip"));
    stage.settle();
    stage.run(4.0);
    stage.save(file("book-pages"));

    // The number of a note, letters that are selected, and a mark.
    // It is somewhere else in the font that Windows has.
    let note = if crate::typeface::about().1 { 253.5 } else { 289.5 };
    stage.click(note, 358.7);
    stage.run(0.4);
    stage.save(file("book-note"));
    stage.key(VK_ESCAPE);
    stage.drag((120.0, 455.0), (420.0, 517.0));
    stage.right_click(300.0, 440.0);
    stage.run(0.4);
    stage.save(file("book-menu"));
    stage.key(VK_ESCAPE);
    stage.key(VK_ESCAPE);
    stage.key(VK_B);
    stage.run(0.5);
    stage.save(file("book-mark"));

    // Everything else that may be on a page.
    for name in ["book-list", "book-plain", "book-picture", "book-table", "book-code"] {
        stage.key(VK_RIGHT);
        stage.settle();
        stage.run(3.0);
        stage.save(file(name));
    }
    stage.key(VK_B);
    stage.key(VK_T);
    stage.run(0.5);
    stage.save(file("book-contents"));
    stage.click(186.0, 81.0);
    stage.run(0.4);
    stage.save(file("book-marks"));
    stage.key_with_ctrl(VK_F);
    stage.run(0.3);
    stage.write("바람");
    stage.settle();
    stage.save(file("book-find"));
    stage.key(VK_RETURN);
    stage.settle();
    stage.run(0.3);
    stage.save(file("book-hit"));
    stage.screen.mouse(777.0, 756.0);
    stage.run(0.6);
    stage.click(777.0, 756.0);
    stage.run(0.5);
    stage.save(file("book-dress"));
    stage.key(VK_ESCAPE);

    // The next volume, and the files that the book consists of.
    stage.key(VK_END);
    stage.settle();
    stage.key(VK_RIGHT);
    stage.run(0.6);
    stage.save(file("book-end"));
    stage.key(VK_RIGHT);
    stage.settle();
    stage.save(file("book-next"));
    stage.key(VK_G);
    stage.settle();
    stage.save(file("book-files"));
    let folder = first.parent().unwrap();
    let mut stage = open(folder, SIZE);
    stage.click(300.0, row(1, 198.0));
    stage.settle();
    stage.save(file("book-folder"));
    for (name, picture) in [("잠긴 책.epub", "book-locked"), ("빈 책.epub", "book-empty")] {
        let mut stage = open(&folder.join(name), SIZE);
        stage.run(0.5);
        stage.save(file(picture));
    }

    // The smallest window.
    let mut stage = open(first, (640.0, 470.0));
    for _ in 0..2 {
        stage.key(VK_RIGHT);
        stage.settle();
    }
    stage.save(file("book-small"));
    stage.key(VK_T);
    stage.run(0.5);
    stage.save(file("book-small-contents"));
    stage.key(VK_ESCAPE);
    stage.run(0.3);
    stage.click(457.0, 426.0);
    stage.run(0.5);
    stage.save(file("book-small-dress"));

    // Another font, larger letters, and paper that does not depend on the theme.
    use_sample(Config { paper: Paper::Cream, book_font: BookFont::Serif, book_size: 21, justify: false, ..Config::default() });
    let mut stage = open(first, (860.0, 1000.0));
    stage.key(VK_RIGHT);
    stage.settle();
    stage.run(3.0);
    stage.save(file("book-cream"));
    use_sample(Config::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_say_what_to_draw_and_where() {
        let place = |words: &[&str], dark| Order::parse(words).unwrap().place(Path::new("out"), dark);
        let usual = Order::parse(&["job", "dark"]).unwrap();
        assert_eq!((usual.only.as_deref(), usual.is_dark, usual.scale, usual.face), (Some("job"), Some(true), 150, None));
        assert_eq!(place(&["job", "dark"], true), Path::new("out"));
        assert_eq!(place(&["--tree"], false), Path::new(r"out\default\ko\light\pretendard\150"));
        let all = ["facts", "--tree", "--design", "classic", "dark", "--scale", "1.25", "--lang", "en", "--font", "malgun"];
        assert_eq!(place(&all, true), Path::new(r"out\classic\en\dark\malgun\125"));
        // Nobody should look at something else than what was asked for.
        for wrong in [&["job", "drak"][..], &["job", "dark", "more"], &["--scale", "1.3"], &["--scale"], &["--font", "arial"], &["--lang"], &["--desing", "classic"]] {
            assert!(Order::parse(wrong).is_err(), "{wrong:?}");
        }
    }
}
