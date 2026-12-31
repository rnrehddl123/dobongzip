//! PDF files. Windows itself can draw their pages, so this program does not have to understand any of it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use dz_engine::Control;
use windows::core::{Interface, Result, HSTRING};
use windows::Data::Pdf::PdfDocument;
use windows::Storage::Streams::{FileOpenDisposition, FileRandomAccessStream};
use windows::Storage::{FileAccessMode, StorageOpenOptions};
use windows::Win32::Foundation::ERROR_WRONG_PASSWORD;

use crate::chan::{channel, sync_channel, Receiver, RecvTimeoutError, Sender};
use crate::decode::{drawn, Decoded, ImagingThread};
use crate::gfx::{self, Pixels};
use crate::loader::Detail;
use crate::session::{Session, StayAlive};
use crate::task::spawn;

/// Why a file could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The password is missing, or it is not the right one.
    Locked,
    Broken,
}

/// An opened file. It belongs to a thread of its own that draws one page after the other, and that ends with this.
pub struct Pdf {
    orders: Sender<Order>,
    /// Pages have no pixels. This is how many they would have if they were scanned, see [`pixels`].
    sizes: Vec<(u32, u32)>,
    is_inside: bool,
}

struct Order {
    page: u32,
    size: (u32, u32),
    /// Gone if nobody waits for the page any more.
    wanted: Weak<()>,
    /// What is still to be done with the page on that thread. Forgotten if it cannot be drawn.
    finish: Box<dyn FnOnce(Pixels) + Send>,
}

/// How large a page is taken to be. Its own size is in units of which there are 96 in an inch, whatever the page consists
/// of.
fn pixels(width: f32, height: f32) -> (u32, u32) {
    /// What printers and scanners usually do.
    const SHARPNESS: f64 = 300.0 / 96.0;
    // Files may say anything.
    let length = |length: f32| if length.is_finite() { (length as f64).max(1.0) } else { 1.0 };
    let (width, height) = (length(width), length(height));
    let factor = (MOST as f64 / (width * height)).sqrt().min(SHARPNESS);
    within(width * factor, height * factor)
}

/// Everything together stays below that, even if somebody has made a poster or a ribbon out of it.
const MOST: u32 = 40 << 20;

/// Whole pixels. Each side has at least one of them, and that must not make the other one too long.
fn within(width: f64, height: f64) -> (u32, u32) {
    /// No side is longer, which is more than anybody has made a page of.
    const LONGEST: u32 = 1 << 18;
    let size = |length: f64| (length.round() as u32).clamp(1, LONGEST);
    let (w, h) = (size(width), size(height));
    if w >= h { (w.min(MOST / h), h) } else { (w, h.min(MOST / w)) }
}

fn load(path: &Path, password: Option<&str>) -> Result<PdfDocument> {
    let path = std::path::absolute(path).unwrap_or(path.to_path_buf());
    let path = HSTRING::from(path.as_os_str());
    let stream = FileRandomAccessStream::OpenWithOptionsAsync(&path, FileAccessMode::Read, StorageOpenOptions::AllowReadersAndWriters, FileOpenDisposition::OpenExisting)?;
    let stream = stream.join()?;
    match password {
        Some(password) => PdfDocument::LoadFromStreamWithPasswordAsync(&stream, &HSTRING::from(password))?.join(),
        None => PdfDocument::LoadFromStreamAsync(&stream)?.join(),
    }
}

fn sizes(document: &PdfDocument) -> Result<Vec<(u32, u32)>> {
    let size = |number: u32| -> Result<(u32, u32)> {
        let size = document.GetPage(number)?.Size()?;
        Ok(pixels(size.Width, size.Height))
    };
    // A page that cannot even be measured is not going to be drawn either, but it still counts.
    Ok((0..document.PageCount()?).map(|number| size(number).unwrap_or(pixels(794.0, 1123.0))).collect())
}

fn draw(document: &PdfDocument, page: u32, (width, height): (u32, u32)) -> Result<Pixels> {
    let page = document.GetPage(page)?;
    let page = page.cast()?;
    gfx::draw_page(&page, width, height).or_else(|_| {
        // The driver may have been restarted since the last page.
        gfx::forget_device(None);
        gfx::draw_page(&page, width, height)
    })
}

/// Draws what is ordered until nobody can order any more.
fn work(document: &PdfDocument, orders: Receiver<Order>) {
    for Order { page, size, wanted, finish } in orders {
        if wanted.strong_count() > 0 {
            if let Ok(pixels) = draw(document, page, size) {
                finish(pixels);
            }
        }
    }
}

impl Pdf {
    /// Takes a moment, so this belongs on a background thread. A temporary folder with the file goes away as soon as the
    /// document has let go of it.
    pub fn open(path: &Path, password: Option<&str>, session: &mut Option<Session>) -> std::result::Result<Pdf, Fault> {
        let (path, password): (PathBuf, Option<String>) = (path.to_path_buf(), password.map(str::to_string));
        let (orders, incoming) = channel();
        let (report, reported) = sync_channel(1);
        let (hand_over, taken) = channel::<Session>();
        // Whatever draws has to be gone before the program ends.
        let alive = StayAlive::new();
        spawn(move || {
            let _alive = alive;
            let _imaging = ImagingThread::new();
            let opened = load(&path, password.as_deref()).and_then(|document| Ok((sizes(&document)?, document)));
            let document = match opened {
                Ok((sizes, document)) if !sizes.is_empty() => {
                    let _ = report.send(Ok(sizes));
                    document
                }
                Err(e) if e.code() == ERROR_WRONG_PASSWORD.to_hresult() => return drop(report.send(Err(Fault::Locked))),
                _ => return drop(report.send(Err(Fault::Broken))),
            };
            work(&document, incoming);
            drop(document);
            drop(taken.recv());
        });
        let sizes = reported.recv().unwrap_or(Err(Fault::Broken))?;
        let is_inside = session.is_some();
        if let Some(session) = session.take() {
            let _ = hand_over.send(session);
        }
        Ok(Pdf { orders, sizes, is_inside })
    }

    /// The file has come out of an archive and is not going to stay.
    pub fn is_inside(&self) -> bool {
        self.is_inside
    }

    pub fn sizes(&self) -> &[(u32, u32)] {
        &self.sizes
    }

    /// Waits until a page has been drawn and something was made out of it.
    fn order<T: Send + 'static>(&self, page: u32, size: (u32, u32), stop: &Control, finish: impl FnOnce(Pixels) -> Option<T> + Send + 'static) -> Option<T> {
        let (sender, receiver) = sync_channel(1);
        let waiting = Arc::new(());
        let finish = Box::new(move |pixels| drop(sender.send(finish(pixels))));
        self.orders.send(Order { page, size, wanted: Arc::downgrade(&waiting), finish }).ok()?;
        loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) if !stop.is_cancelled() => {}
                Err(_) => return None,
            }
        }
    }

    /// A page as if it were a picture of its own. What is not needed is not drawn in the first place.
    pub fn draw(&self, page: u32, detail: Detail, stop: &Control) -> Option<Decoded> {
        let whole = *self.sizes.get(page as usize)?;
        let (w, h) = (whole.0 as f64, whole.1 as f64);
        let factor = match detail {
            Detail::Full => 1.0,
            Detail::Thumb(side) => side as f64 / w.min(h),
            Detail::Fit(most_w, most_h) => (most_w as f64 / w).min(most_h as f64 / h),
            Detail::Width(wanted) => wanted as f64 / w,
        };
        let factor = factor.min(1.0);
        self.order(page, within(w * factor, h * factor), stop, move |pixels| Some(drawn(pixels, whole, detail)))
    }

    /// A page as a file, for keeping it or for other programs.
    pub fn picture(&self, page: u32, stop: &Control) -> Option<Vec<u8>> {
        self.order(page, *self.sizes.get(page as usize)?, stop, |pixels| gfx::png(&pixels).ok())
    }
}
#[cfg(test)]
pub mod tests {
    use super::*;

    /// A file with these pages. They are as large as given, in points of which there are 72 in an inch, and the upper half
    /// is grey.
    pub fn document(pages: &[(u32, u32)]) -> Vec<u8> {
        let mut objects = vec!["<</Type/Catalog/Pages 2 0 R>>".to_string()];
        let kids: Vec<String> = (0..pages.len()).map(|n| format!("{} 0 R", 3 + n * 2)).collect();
        objects.push(format!("<</Type/Pages/Count {}/Kids[{}]>>", pages.len(), kids.join(" ")));
        for (n, (w, h)) in pages.iter().enumerate() {
            objects.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w} {h}]/Contents {} 0 R/Resources<<>>>>", 4 + n * 2));
            let drawing = format!("0.5 g 0 {} {w} {} re f", h / 2, h - h / 2);
            objects.push(format!("<</Length {}>>\nstream\n{drawing}\nendstream", drawing.len()));
        }
        file(&objects, "")
    }

    /// A file with one empty page that opens with "1234".
    pub fn locked() -> Vec<u8> {
        let objects = [
            "<</Type/Catalog/Pages 2 0 R>>",
            "<</Type/Pages/Count 1/Kids[3 0 R]>>",
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]/Resources<<>>>>",
            "<</Filter/Standard/V 1/R 2/P -4/O<D0A95F0219662A774442FB072E3D9F19E9D130EC09A4D0061E78FE920F7AB62F>\
             /U<0B7BBF25EF90BB7C3921B520156E38DDF50F52CB23D985B339CC96B5C3CFD054>>>",
        ];
        let id = "00112233445566778899AABBCCDDEEFF";
        file(&objects.map(str::to_string), &format!("/Encrypt 4 0 R/ID[<{id}><{id}>]"))
    }

    fn file(objects: &[String], trailer: &str) -> Vec<u8> {
        let mut file = "%PDF-1.4\n".to_string();
        let mut places = Vec::new();
        for (n, object) in objects.iter().enumerate() {
            places.push(file.len());
            file += &format!("{} 0 obj\n{object}\nendobj\n", n + 1);
        }
        let start = file.len();
        file += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        places.iter().for_each(|place| file += &format!("{place:010} 00000 n \n"));
        file += &format!("trailer\n<</Size {}/Root 1 0 R{trailer}>>\nstartxref\n{start}\n%%EOF\n", objects.len() + 1);
        file.into_bytes()
    }

    fn with_file<T>(data: &[u8], work: impl FnOnce(&Path) -> T) -> T {
        let path = std::env::temp_dir().join(format!("dz-pdf-{}.pdf", dz_engine::util::unique_id()));
        std::fs::write(&path, data).unwrap();
        let result = work(&path);
        // The thread may still have it open for a moment.
        let gone = (0..50).any(|_| std::fs::remove_file(&path).is_ok() || { std::thread::sleep(Duration::from_millis(20)); false });
        assert!(gone);
        result
    }

    #[test]
    fn pages_are_as_large_as_scanned_ones() {
        // A4, a slide, a poster and one of those long web comics.
        assert_eq!(pixels(793.7, 1122.5), (2480, 3508));
        assert_eq!(pixels(960.0, 540.0), (3000, 1688));
        for (w, h) in [(9000.0, 12000.0), (800.0, 40000.0)] {
            let (a, b) = pixels(w, h);
            assert!((39 << 20..41 << 20).contains(&(a * b)) && (b as f32 / a as f32 - h / w).abs() < 0.05, "{a} {b}");
        }
        assert_eq!(pixels(0.0, f32::NAN), (3, 3));
    }

    #[test]
    fn no_page_is_too_large() {
        let odd = [1e11, 1e8, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::MAX, f32::MIN_POSITIVE, -5.0, 0.0, 1.0, 3.5, 700.0, 65_000.0];
        for (w, h) in odd.into_iter().flat_map(|w| odd.map(|h| (w, h))) {
            let (a, b) = pixels(w, h);
            assert!(a > 0 && b > 0 && a as u64 * b as u64 <= MOST as u64, "{w} × {h}: {a} × {b}");
            // Neither are the small versions of it.
            for factor in [1.0, 0.5, 1e-9] {
                let (a, b) = within(a as f64 * factor, b as f64 * factor);
                assert!(a > 0 && b > 0 && a as u64 * b as u64 <= MOST as u64);
            }
        }
        assert_eq!(pixels(f32::INFINITY, 1.0), (3, 3));
        let (a, b) = pixels(1e11, 1.0);
        assert!(a > 100_000 && b == 1);
    }

    #[test]
    fn pages_become_pictures() {
        with_file(&document(&[(595, 842), (720, 405)]), |path| {
            let (pdf, stop) = (Pdf::open(path, None, &mut None).unwrap(), Control::default());
            assert_eq!(pdf.sizes(), [(2479, 3508), (3000, 1688)]);
            let page = pdf.draw(0, Detail::Fit(500, 400), &stop).unwrap();
            let (pixels, _) = &page.frames[0];
            assert_eq!((page.width, page.height, pixels.width, pixels.height), (2479, 3508, 283, 400));
            let shade = |row: usize| pixels.data[(row * 283 + 100) * 4..][..4].to_vec();
            assert!(shade(100).iter().take(3).all(|v| (120..136).contains(v)), "{:?}", shade(100));
            assert_eq!(shade(300), [255; 4]);
            assert!(page.content.is_some());

            let small = pdf.draw(1, Detail::Thumb(64), &stop).unwrap();
            assert_eq!((small.frames[0].0.width, small.frames[0].0.height), (114, 64));
            assert_eq!(pdf.draw(1, Detail::Width(800), &stop).unwrap().frames[0].0.width, 800);
            let whole = pdf.draw(1, Detail::Full, &stop).unwrap();
            assert_eq!((whole.frames[0].0.width, whole.frames[0].0.height), (3000, 1688));
            assert!(pdf.draw(2, Detail::Full, &stop).is_none());

            let file = pdf.picture(1, &stop).unwrap();
            assert!(file.starts_with(b"\x89PNG"));
            assert_eq!(crate::decode::size_of(&file), Some((3000, 1688)));
        });
    }

    #[test]
    fn very_long_pages_are_drawn_as_well() {
        with_file(&document(&[(400, 14000)]), |path| {
            let (pdf, stop) = (Pdf::open(path, None, &mut None).unwrap(), Control::default());
            let (w, h) = pdf.sizes()[0];
            for detail in [Detail::Thumb(120), Detail::Width(820), Detail::Full] {
                let page = pdf.draw(0, detail, &stop).unwrap_or_else(|| panic!("{detail:?} of {w} × {h}"));
                let (pixels, _) = &page.frames[0];
                assert!(pixels.width >= 119, "{detail:?}");
                if detail == Detail::Full {
                    assert_eq!((pixels.width, pixels.height), (w, h));
                    // It comes in pieces. Nothing is missing between them or at the end.
                    let shade = |row: u32| pixels.data[(w * row + 50) as usize * 4];
                    assert!((0..h / 2 - 2).all(|row| shade(row) == shade(5)) && shade(5) < 140);
                    assert!((h / 2 + 2..h).all(|row| shade(row) == 255));
                }
            }
        });
    }

    #[test]
    fn locked_files_want_the_right_password() {
        with_file(&locked(), |path| {
            for wrong in [None, Some(""), Some("4321")] {
                assert_eq!(Pdf::open(path, wrong, &mut None).err(), Some(Fault::Locked), "{wrong:?}");
            }
            let pdf = Pdf::open(path, Some("1234"), &mut None).unwrap();
            assert_eq!(pdf.sizes(), [(1250, 1667)]);
            assert!(pdf.draw(0, Detail::Thumb(64), &Control::default()).is_some());
        });
    }

    #[test]
    fn other_files_are_no_pdf() {
        for data in [&b""[..], b"hello", b"%PDF-1.4\n"] {
            assert_eq!(with_file(data, |path| Pdf::open(path, None, &mut None).err()), Some(Fault::Broken));
        }
        assert_eq!(Pdf::open(Path::new(r"C:\없는 폴더\a.pdf"), None, &mut None).err(), Some(Fault::Broken));
    }
}
