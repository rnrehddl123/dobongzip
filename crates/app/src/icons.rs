//! Icons for files. Archives and books have own ones; all others come from Windows, loaded on a thread of their own
//! because the first ones can take a while.

use std::collections::HashMap;

use dz_engine::lang::Text;
use dz_engine::names;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

use crate::chan::{channel, Receiver, Sender};
use crate::gfx::{icon_pixels, shape, Align, Canvas, Color, Font, Image, Pixels, Rect};
use crate::task::spawn;
use crate::theme::{icon, Theme};
use crate::tree::{kind_of, Kind};
use crate::ui::Ui;
use crate::window::Waker;

// ---- archives ----

/// Archives that share a color.
pub struct Family {
    /// Name of the icon file.
    pub key: &'static str,
    /// What Explorer calls these files, after the extension.
    pub title: Text,
    pub extensions: &'static [&'static str],
    colors: (u32, u32),
}

/// The last one also stands for everything that is not known.
pub const FAMILIES: [Family; 8] = [
    Family { key: "zip", title: Text("압축파일", "archive"), extensions: &["zip", "zipx"], colors: (0x43E0A2, 0x0A8C86) },
    Family { key: "7z", title: Text("압축파일", "archive"), extensions: &["7z", "001"], colors: (0x8CA2FA, 0x4655D4) },
    Family { key: "rar", title: Text("압축파일", "archive"), extensions: &["rar"], colors: (0xF985B6, 0xB62D7D) },
    Family {
        key: "tar",
        title: Text("압축파일", "archive"),
        extensions: &["tar", "gz", "tgz", "bz2", "tbz", "tbz2", "xz", "txz", "zst", "tzst", "z"],
        colors: (0xFFC75C, 0xE0721F),
    },
    Family { key: "comic", title: Text("만화책", "comic"), extensions: &["cbz", "cbr", "cb7", "cbt"], colors: (0xBBA0FC, 0x6838D2) },
    Family { key: "book", title: Text("전자책", "e-book"), extensions: &["epub"], colors: (0xFF9A80, 0xCB3A36) },
    Family { key: "disc", title: Text("디스크 이미지", "disc image"), extensions: &["iso", "wim"], colors: (0x9DB2C7, 0x4F6A84) },
    Family { key: "archive", title: Text("압축파일", "archive"), extensions: &["lzh", "lha", "cab", "arj", "jar"], colors: (0x6CD5EE, 0x1F7AB0) },
];

/// Number of the program's own icon in its file.
pub const APP_ICON: usize = 1;
/// The others follow in this order, which is that of `build.rs` as well. Windows remembers icons by their numbers, so
/// new ones go to the end.
const ICONS: [&str; 9] = ["zip", "7z", "rar", "tar", "comic", "disc", "archive", "picture", "book"];

/// Number of the icon that has this name.
pub fn icon_number(key: &str) -> usize {
    ICONS.iter().position(|name| *name == key).map_or(APP_ICON, |at| APP_ICON + 1 + at)
}

pub fn family(name: &str) -> &'static Family {
    let extension = names::extension(name);
    FAMILIES.iter().find(|f| f.extensions.contains(&extension.as_str())).unwrap_or(&FAMILIES[FAMILIES.len() - 1])
}

/// A parcel with a zipper; comics are a parcel with an open book on it, and books one that is closed. Large ones say
/// what they are.
pub fn parcel(c: &Canvas, rect: Rect, family: &Family, label: &str) {
    let s = rect.w / 64.0;
    let pixels = rect.w * c.scale;
    let at = |x: f32, y: f32| (rect.x + x * s, rect.y + y * s);
    let part = |x: f32, y: f32, w: f32, h: f32| c.snapped(Rect::new(rect.x + x * s, rect.y + y * s, w * s, h * s));
    let (light, dark) = (Color::hex(family.colors.0), Color::hex(family.colors.1));
    let body = part(5.0, 6.0, 54.0, 52.0);
    let radius = 12.0 * s;
    c.gradient(body, radius, at(10.0, 4.0), at(54.0, 60.0), &[(0.0, light), (1.0, dark)]);
    // Light falls onto the upper edge.
    if pixels >= 40.0 {
        c.border(body.inset(0.5 / c.scale), radius, Color::WHITE.alpha(0.22), 1.0 / c.scale);
    }

    if family.key == "comic" {
        let page = |side: f32, alpha: f32| {
            let x = |d: f32| 32.0 + side * d;
            let points = [at(x(0.8), 25.0), at(x(6.0), 21.4), at(x(12.0), 20.6), at(x(18.5), 22.0), at(x(18.5), 44.0), at(x(12.0), 42.6), at(x(6.0), 43.6), at(x(0.8), 47.0)];
            c.shape(&shape(|pen| pen.lines(&points, true)), Color::WHITE.alpha(alpha));
        };
        page(-1.0, 0.98);
        page(1.0, 0.80);
        if pixels >= 56.0 {
            for (i, y) in [28.0, 33.0, 38.0].into_iter().enumerate() {
                let width = [9.0, 9.0, 6.0][i];
                c.line(at(18.5, y - 0.6), at(18.5 + width, y + 0.2), dark.alpha(0.55), 1.7 * s);
            }
        }
        return;
    }

    if family.key == "book" {
        c.fill(part(18.0, 13.0, 28.0, 38.0), 4.0 * s, Color::WHITE.alpha(0.98));
        // The back of the book, and a ribbon between its pages.
        c.fill(part(23.0, 13.0, 2.0, 38.0), 0.0, dark.alpha(0.45));
        let ribbon = [at(35.0, 13.0), at(42.0, 13.0), at(42.0, 28.0), at(38.5, 24.6), at(35.0, 28.0)];
        c.shape(&shape(|pen| pen.lines(&ribbon, true)), dark);
        if pixels >= 56.0 {
            for (y, width) in [(35.0, 12.0), (40.0, 12.0), (45.0, 7.0)] {
                c.line(at(29.0, y), at(29.0 + width, y), dark.alpha(0.55), 1.7 * s);
            }
        }
        return;
    }

    // With a label, the zipper is closed further up.
    let labelled = pixels >= 60.0 && (1..=4).contains(&label.chars().count());
    let slider = if labelled { 25.0 } else { 32.0 };
    let track = part(25.0, 6.0, 14.0, slider - 2.0);
    c.fill(track, 0.0, Color::BLACK.alpha(0.13));
    let pitch = if pixels < 30.0 { 8.0 } else if pixels < 56.0 { 6.4 } else { 4.9 };
    let mut y = 8.5;
    let mut left = true;
    while y + pitch * 0.55 < slider {
        c.fill(part(if left { 26.0 } else { 32.0 }, y, 6.0, pitch * 0.55), 0.0, Color::WHITE.alpha(0.92));
        left = !left;
        y += pitch;
    }
    if !labelled {
        // The tab hangs down from the slider.
        c.fill(part(27.0, slider + 6.0, 10.0, 15.0), 4.0 * s, Color::WHITE);
        if pixels >= 28.0 {
            c.fill(part(30.0, slider + 12.0, 4.0, 5.5), 1.8 * s, dark);
        }
    }
    c.fill(part(23.0, slider, 18.0, 9.0), 3.6 * s, Color::WHITE);
    if labelled {
        c.fill(part(30.0, slider + 3.0, 4.0, 3.0), 1.4 * s, dark.alpha(0.75));
        let font = Font::new(if label.chars().count() > 3 { 13.5 } else { 15.5 } * s, 800);
        c.text(part(5.0, 36.0, 54.0, 20.0), label, font, Align::Center, Color::WHITE);
    }
}

/// Mountains in the sun, for files with pictures. Windows only shows it where there is no thumbnail.
#[cfg(debug_assertions)]
pub fn photo(c: &Canvas, rect: Rect) {
    let s = rect.w / 64.0;
    let at = |x: f32, y: f32| (rect.x + x * s, rect.y + y * s);
    let body = c.snapped(Rect::new(rect.x + 5.0 * s, rect.y + 6.0 * s, 54.0 * s, 52.0 * s));
    let radius = 12.0 * s;
    let (light, dark) = (Color::hex(0x8ED8FB), Color::hex(0x2F7DD8));
    c.gradient(body, radius, at(10.0, 4.0), at(54.0, 60.0), &[(0.0, light), (1.0, dark)]);
    c.layer(body, radius, 1.0, || {
        c.circle(at(21.5, 21.0), 5.0 * s, Color::WHITE);
        let range = |points: &[(f32, f32)], alpha: f32| {
            let points: Vec<_> = points.iter().map(|p| at(p.0, p.1)).collect();
            c.shape(&shape(|pen| pen.lines(&points, true)), Color::WHITE.alpha(alpha));
        };
        // They end above the edge, which would vanish on white otherwise.
        range(&[(26.0, 49.0), (39.4, 27.5), (42.4, 27.5), (54.0, 46.5), (52.8, 49.0)], 0.62);
        range(&[(11.4, 49.0), (10.2, 46.8), (22.6, 33.0), (25.6, 33.0), (39.6, 49.0)], 1.0);
    });
    if rect.w * c.scale >= 40.0 {
        c.border(body.inset(0.5 / c.scale), radius, Color::WHITE.alpha(0.22), 1.0 / c.scale);
    }
}

/// Writes the icon files that `build.rs` puts into the program, see `scripts\icons.ps1`.
#[cfg(debug_assertions)]
pub fn write_all(folder: &std::path::Path) -> windows::core::Result<()> {
    std::fs::create_dir_all(folder)?;
    write_ico(&folder.join("app.ico"), &crate::mountain::emblem)?;
    write_ico(&folder.join("picture.ico"), &photo)?;
    for family in &FAMILIES {
        let label = match family.key {
            "comic" | "book" | "archive" => String::new(),
            "disc" => "ISO".into(),
            key => key.to_uppercase(),
        };
        write_ico(&folder.join(format!("{}.ico", family.key)), &|c, rect| parcel(c, rect, family, &label))?;
    }
    Ok(())
}

/// An icon file with all sizes that Windows asks for.
#[cfg(debug_assertions)]
fn write_ico(path: &std::path::Path, draw: &dyn Fn(&Canvas, Rect)) -> windows::core::Result<()> {
    let mut images = Vec::new();
    for size in [16u32, 20, 24, 28, 32, 40, 48, 64, 96, 128, 256] {
        let c = Canvas::offscreen(size as f32, size as f32, 1.0)?;
        c.begin(Color::CLEAR);
        draw(&c, Rect::new(0.0, 0.0, size as f32, size as f32));
        c.end(false)?;
        // PNG for all: Windows reads that since Vista, and it keeps the program small.
        let file = std::env::temp_dir().join(format!("dz-icon-{}.png", dz_engine::util::unique_id()));
        crate::gfx::encode_png(&c.read_pixels()?, &file)?;
        images.push((size, std::fs::read(&file)?));
        let _ = std::fs::remove_file(file);
    }
    let mut data: Vec<u8> = [0u16, 1, images.len() as u16].iter().flat_map(|n| n.to_le_bytes()).collect();
    let mut offset = 6 + 16 * images.len();
    for (size, png) in &images {
        // 256 is written as 0.
        data.extend([*size as u8, *size as u8, 0, 0, 1, 0, 32, 0]);
        data.extend((png.len() as u32).to_le_bytes());
        data.extend((offset as u32).to_le_bytes());
        offset += png.len();
    }
    images.iter().for_each(|(_, png)| data.extend(png));
    Ok(std::fs::write(path, data)?)
}

// ---- everything else ----

/// Windows only hands out icons to threads with an apartment of their own. However the thread ends, what it has made with
/// COM goes first.
struct Apartment(bool);

impl Apartment {
    fn new() -> Apartment {
        Apartment(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        crate::gfx::shutdown();
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Extension, or "/" for folders, and whether the large version is meant.
type Key = (String, bool);

pub struct Icons {
    known: HashMap<Key, Option<(Pixels, Option<Image>)>>,
    requests: Sender<Key>,
    results: Receiver<(Key, Option<Pixels>)>,
}

impl Icons {
    pub fn new(waker: Waker) -> Icons {
        let (requests, incoming) = channel::<Key>();
        let (outgoing, results) = channel();
        spawn(move || {
            let _apartment = Apartment::new();
            for key in incoming {
                let pixels = load(&key.0, key.1).ok();
                if outgoing.send((key, pixels)).is_err() {
                    break;
                }
                waker.wake();
            }
        });
        Icons { known: HashMap::new(), requests, results }
    }

    /// Draws the icon for a file name, or a simple symbol until it is loaded.
    pub fn draw(&mut self, c: &Canvas, t: &Theme, rect: Rect, name: &str, folder: bool, opacity: f32) {
        while let Ok((key, pixels)) = self.results.try_recv() {
            self.known.insert(key, pixels.map(|p| (p, None)));
        }
        if !folder && matches!(kind_of(name), Kind::Archive | Kind::Book) {
            let label = names::extension(name).to_uppercase();
            let draw = || parcel(c, rect, family(name), if label == "001" { "7Z" } else { &label });
            return if opacity < 1.0 { c.layer(rect, 0.0, opacity, draw) } else { draw() };
        }
        let large = rect.w * c.scale > 72.0;
        let key = (if folder { "/".to_string() } else { names::extension(name) }, large);
        match self.known.get_mut(&key) {
            Some(Some((pixels, image))) => {
                if image.as_ref().is_none_or(|i| !c.owns(i)) {
                    *image = c.upload(pixels);
                }
                if let Some(image) = image {
                    c.image(image, rect, opacity);
                }
            }
            known => {
                if known.is_none() {
                    self.known.insert(key.clone(), None);
                    let _ = self.requests.send(key);
                }
                let glyph = match kind_of(name) {
                    _ if folder => icon::FOLDER,
                    Kind::Image => icon::PICTURE,
                    Kind::Audio => icon::MUSIC,
                    _ => icon::DOCUMENT,
                };
                c.icon(rect, glyph, rect.w * 0.7, t.faint.fade(opacity));
            }
        }
    }

    #[cfg(debug_assertions)]
    pub fn is_loading(&self) -> bool {
        self.known.values().any(Option::is_none)
    }
}

fn load(extension: &str, large: bool) -> windows::core::Result<Pixels> {
    unsafe {
        let (name, attributes) = if extension == "/" {
            (HSTRING::from("folder"), FILE_ATTRIBUTE_DIRECTORY)
        } else {
            (HSTRING::from(format!("x.{extension}")), FILE_ATTRIBUTE_NORMAL)
        };
        let mut info = SHFILEINFOW::default();
        let flags = SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES;
        SHGetFileInfoW(PCWSTR(name.as_ptr()), attributes, Some(&mut info), size_of::<SHFILEINFOW>() as u32, flags);
        let list: IImageList = SHGetImageList(if large { SHIL_JUMBO } else { SHIL_EXTRALARGE } as i32)?;
        let handle = list.GetIcon(info.iIcon, ILD_TRANSPARENT.0)?;
        let pixels = icon_pixels(handle);
        let _ = DestroyIcon(handle);
        pixels.map(trim)
    }
}

/// Programs without a large icon get a small one in the corner of an empty square. Cuts that corner out.
fn trim(pixels: Pixels) -> Pixels {
    let (w, h) = (pixels.width as usize, pixels.height as usize);
    let used = |x: usize, y: usize| pixels.data[(y * w + x) * 4 + 3] != 0;
    let right = (0..w).rev().find(|x| (0..h).any(|y| used(*x, y))).map_or(w, |x| x + 1);
    let bottom = (0..h).rev().find(|y| (0..w).any(|x| used(x, *y))).map_or(h, |y| y + 1);
    let side = right.max(bottom);
    if side * 2 > w {
        return pixels;
    }
    let data = (0..side).flat_map(|y| pixels.data[y * w * 4..][..side * 4].iter().copied()).collect();
    Pixels { width: side as u32, height: side as u32, data }
}

/// Small rounded label such as "ZIP". Returns its width.
pub fn chip(ui: &Ui, x: f32, cy: f32, label: &str, glyph: Option<char>, text: Color, back: Color) -> f32 {
    const FONT: Font = Font::new(11.0, 700);
    let c = ui.c;
    let glyph_space = if glyph.is_some() { 15.0 } else { 0.0 };
    let width = c.text_width(label, FONT) + 14.0 + glyph_space;
    let rect = Rect::new(x, cy - 9.5, width, 19.0);
    c.fill(rect, ui.style.chip, back);
    if let Some(glyph) = glyph {
        c.icon(Rect::new(x + 6.0, rect.y, 12.0, rect.h), glyph, 10.5, text);
    }
    c.text(Rect { x: x + 7.0 + glyph_space, w: width, ..rect }, label, FONT, Align::Left, text);
    width
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The thread that loads icons ends without leaving anything behind that needs COM.
    #[test]
    fn icons_are_loaded_on_a_thread_that_ends() {
        let load_and_end = |panics: bool| {
            std::thread::spawn(move || {
                let _apartment = Apartment::new();
                let pixels = load("txt", false).unwrap();
                assert!(pixels.width > 0 && !panics, "on purpose");
            })
            .join()
        };
        assert!(load_and_end(false).is_ok() && load_and_end(true).is_err());
        let icons = Icons::new(Waker::none());
        icons.requests.send(("txt".into(), false)).unwrap();
        let (key, pixels) = icons.results.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        assert!(key.0 == "txt" && pixels.is_some());
    }

    #[test]
    fn numbers_match_the_program_file() {
        assert!(include_str!("../build.rs").contains(&format!("{ICONS:?}")));
        assert!(FAMILIES.iter().all(|f| icon_number(f.key) > APP_ICON));
        // These have been given to users.
        assert_eq!(["zip", "comic", "archive", "picture", "book"].map(icon_number), [2, 6, 8, 9, 10]);
    }
}
