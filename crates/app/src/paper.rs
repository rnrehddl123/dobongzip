//! Texts and PDF files: single files that are read here without being archives.

use std::path::{Path, PathBuf};

use dz_engine::error::{os_message, Error, Result};
use dz_engine::lang::tr;
use dz_engine::names;

use crate::comic;
use crate::config::{self, Config};
use crate::novel;
use crate::opening::{Asking, PasswordDesk};
use crate::pdf::{Fault, Pdf};
use crate::reader::Volume;
use crate::session::Session;
use crate::task::Task;
use crate::tree::{kind_of, Kind};
use crate::ui::Ui;
use crate::viewer::Album;
use crate::window::Waker;

/// What a book turns out to be.
pub enum Reading {
    Pictures(Album),
    Text(Volume),
}

pub fn is_paper(path: &Path) -> bool {
    kind_of(&path.to_string_lossy()) == Kind::Paper
}

pub fn is_pdf(path: &Path) -> bool {
    names::extension(&path.to_string_lossy()) == "pdf"
}

pub fn is_text(path: &Path) -> bool {
    is_paper(path) && !is_pdf(path)
}

/// Whether a double click opens such a file here. Whoever says so with other words gets it here in any case.
pub fn opens_here(name: &str, config: &Config) -> bool {
    let path = Path::new(name);
    is_text(path) && config.open_texts || is_pdf(path) && config.open_pdfs
}

/// A file that is being opened for a window.
pub struct Paper {
    pub path: PathBuf,
    /// It has come out of an archive, into a temporary folder.
    pub is_inside: bool,
    asking: Asking,
    task: Task<Result<Reading>>,
}

impl Paper {
    /// `session` holds the file if it has come out of an archive.
    pub fn start(path: &Path, session: Option<Session>, waker: Waker) -> Paper {
        let asking = Asking::new(path, &Config::load(), waker);
        let (own, desk, is_inside) = (path.to_path_buf(), asking.desk.clone(), session.is_some());
        let task = Task::start(waker, move || if is_pdf(&own) { open_pdf(&own, session, &desk) } else { open_text(&own, session) });
        Paper { path: path.to_path_buf(), is_inside, asking, task }
    }

    pub fn is_asking(&self) -> bool {
        self.asking.is_open()
    }

    /// Shows the password prompt when needed. Returns the result once.
    pub fn frame(&mut self, ui: &mut Ui) -> Option<Result<Reading>> {
        if let Some(result) = self.task.poll() {
            let crashed = Error::Other(tr("파일을 여는 중에 예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred while opening the file.").into());
            return Some(result.unwrap_or(Err(crashed)));
        }
        if !self.asking.frame(ui) {
            self.asking.desk.close();
        }
        None
    }
}

impl Drop for Paper {
    fn drop(&mut self) {
        self.asking.desk.close();
    }
}

fn open_text(path: &Path, session: Option<Session>) -> Result<Reading> {
    let failed = |e: std::io::Error| Error::Other(os_message(&e));
    if path.metadata().map_err(failed)?.len() > novel::LARGEST {
        return Err(Error::Other(tr("책으로 읽기에는 너무 큰 파일입니다.", "This file is too large to read as a book.").into()));
    }
    let data = std::fs::read(path).map_err(failed)?;
    let book = novel::read(&data).ok_or(Error::Other(tr("읽을 글이 들어 있지 않습니다.", "There is no text in it to read.").into()))?;
    Ok(Reading::Text(Volume::of_text(book, comic::print_in(std::io::Cursor::new(&data)), session)))
}

/// Tries the passwords that are remembered, and then asks.
fn open_pdf(path: &Path, mut session: Option<Session>, desk: &PasswordDesk) -> Result<Reading> {
    let mut known = None;
    let mut asked = false;
    let mut password: Option<(String, bool)> = None;
    let pdf = loop {
        match Pdf::open(path, password.as_ref().map(|(text, _)| text.as_str()), &mut session) {
            Ok(pdf) => break pdf,
            Err(Fault::Broken) => return Err(Error::Other(tr("망가졌거나 PDF가 아닌 파일입니다.", "The file is damaged or not a PDF.").into())),
            Err(Fault::Locked) => {
                let next = known.get_or_insert_with(|| config::passwords().into_iter()).next().map(|text| (text, false));
                password = next.or_else(|| desk.ask(std::mem::replace(&mut asked, true)));
                if password.is_none() {
                    return Err(Error::Cancelled);
                }
            }
        }
    };
    if let Some((password, true)) = password {
        config::remember_password(&password);
    }
    Ok(Reading::Pictures(Album::of_pdf(path, pdf)))
}

// Without a window there is nobody to wake, which only debug builds allow for.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::{novel, pdf};

    #[test]
    fn papers_are_told_by_their_names() {
        let config = Config::default();
        assert!(is_text(Path::new(r"C:\a.pdf\소설.TXT")) && is_pdf(Path::new("화집.Pdf")) && !is_paper(Path::new("a.epub")));
        assert!(opens_here("소설.txt", &config) && opens_here("화집.pdf", &config) && !opens_here("a.zip", &config));
        let only_pdfs = Config { open_texts: false, ..Config::default() };
        assert!(!opens_here("소설.txt", &only_pdfs) && opens_here("화집.pdf", &only_pdfs));
        assert!(!opens_here("화집.pdf", &Config { open_pdfs: false, ..config }));
    }

    #[test]
    fn papers_are_opened_from_temporary_folders() {
        let desk = PasswordDesk::new(Waker::none());
        let put = |name: &str, data: &[u8]| {
            let session = Session::new().unwrap();
            let path = session.root.join(name);
            std::fs::write(&path, data).unwrap();
            (session, path)
        };
        let gone = |path: &Path| (0..150).any(|_| !path.exists() || { std::thread::sleep(std::time::Duration::from_millis(20)); false });

        let (session, path) = put("소설.txt", novel::tests::novel(&["1화 시작", "2화 고개", "3화 끝"], 30).as_bytes());
        let Ok(Reading::Text(volume)) = open_text(&path, Some(session)) else { panic!() };
        assert!(volume.is_text() && volume.is_inside() && volume.book.contents.len() == 3 && path.exists());
        drop(volume);
        assert!(gone(&path));

        let (session, path) = put("화집 2.pdf", &pdf::tests::document(&[(300, 400); 12]));
        let Ok(Reading::Pictures(album)) = open_pdf(&path, Some(session), &desk) else { panic!() };
        assert_eq!((album.entries.len(), album.entries[0].name.as_str(), album.entries[11].id), (12, "화집 2 01.png", 11));
        assert!(album.is_book && album.whole && path.exists());
        assert!(album.store.read(3, &Default::default()).unwrap().starts_with(b"\x89PNG"));
        drop(album);
        // The document has to let go of the file first.
        assert!(gone(&path));

        for (name, data) in [("빈 것.txt", &b"  \r\n"[..]), ("그림.pdf", b"GIF89a")] {
            let (session, path) = put(name, data);
            let result = if is_pdf(&path) { open_pdf(&path, Some(session), &desk) } else { open_text(&path, Some(session)) };
            assert!(matches!(result, Err(Error::Other(_))), "{name}");
            assert!(gone(&path), "{name}");
        }
    }
}
