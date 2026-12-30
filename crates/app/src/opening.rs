//! Opening archives in the background, including questions about passwords.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use dz_engine::error::{Error, Result};
use dz_engine::lang::tr;
use dz_engine::streams::lock;
use dz_engine::{Archive, ArchiveInfo, Control, OpenOptions};

use crate::config::{self, Config};
use crate::epub::{is_book_file, Fault};
use crate::place::way_to;
use crate::prompts::{PasswordBox, Typed};
use crate::reader::Volume;
use crate::store::Store;
use crate::task::Task;
use crate::tree::Tree;
use crate::ui::Ui;
use crate::window::Waker;

/// Lets a background thread ask the window something and wait for the answer.
pub struct Desk<Q, A> {
    talk: Mutex<Talk<Q, A>>,
    answered: Condvar,
    waker: Waker,
}

struct Talk<Q, A> {
    /// Waiting for an answer.
    question: Option<Q>,
    answer: Option<A>,
    /// The user has given up, so nobody will answer any more.
    closed: bool,
}

impl<Q: Clone, A> Desk<Q, A> {
    pub fn new(waker: Waker) -> Desk<Q, A> {
        Desk { talk: Mutex::new(Talk { question: None, answer: None, closed: false }), answered: Condvar::new(), waker }
    }

    pub fn question(&self) -> Option<Q> {
        lock(&self.talk).question.clone()
    }

    pub fn reply(&self, answer: A) {
        let mut talk = lock(&self.talk);
        if talk.question.take().is_some() {
            talk.answer = Some(answer);
            self.answered.notify_all();
        }
    }

    /// Ends the open question and every later one. It may come before the question.
    pub fn close(&self) {
        let mut talk = lock(&self.talk);
        talk.closed = true;
        talk.question = None;
        self.answered.notify_all();
    }

    /// Called on the background thread. `None` after the desk was closed.
    pub fn ask(&self, question: Q) -> Option<A> {
        let mut talk = lock(&self.talk);
        if talk.closed {
            return None;
        }
        talk.question = Some(question);
        self.waker.wake();
        let talk = self.answered.wait_while(talk, |t| !t.closed && t.answer.is_none());
        let mut talk = talk.unwrap_or_else(|e| e.into_inner());
        let answer = talk.answer.take().filter(|_| !talk.closed);
        self.waker.wake();
        answer
    }
}

/// Passwords typed for earlier archives.
#[derive(Default)]
pub struct Passwords(Vec<String>);

impl Passwords {
    fn settle(&mut self, password: &str, remember: bool) {
        if !self.0.iter().any(|p| p == password) {
            self.0.insert(0, password.to_string());
        }
        if remember {
            config::remember_password(password);
        }
    }
}

/// Opens an archive and makes sure that a needed password is right. Tries the given password, earlier and
/// remembered ones, and finally asks. `ask` learns whether the last answer was wrong and returns the password
/// with a wish to remember it, or `None` to give up.
pub fn open_with(
    path: &Path,
    options: &OpenOptions,
    first: Option<&str>,
    earlier: &mut Passwords,
    needs_password: &dyn Fn(&ArchiveInfo) -> bool,
    ask: &mut dyn FnMut(bool) -> Option<(String, bool)>,
) -> Result<Archive> {
    let mut known: Option<std::vec::IntoIter<String>> = None;
    let mut asked = false;
    // The next password to try, and whether to remember it if it is right. There is none after giving up.
    let mut next = |earlier: &Passwords| -> Option<(String, bool)> {
        if options.control.is_cancelled() {
            return None;
        }
        let list = known.get_or_insert_with(|| {
            let mut all: Vec<String> = Vec::new();
            for password in first.map(str::to_string).into_iter().chain(earlier.0.iter().cloned()).chain(config::passwords()) {
                if !all.contains(&password) {
                    all.push(password);
                }
            }
            all.into_iter()
        });
        list.next().map(|p| (p, false)).or_else(|| ask(std::mem::replace(&mut asked, true)))
    };

    let mut archive = match Archive::open(path, options) {
        // Even the file list is encrypted.
        Err(Error::PasswordRequired) => loop {
            let (password, remember) = next(earlier).ok_or(Error::Cancelled)?;
            match Archive::open(path, &OpenOptions { password: Some(password.clone()), ..options.clone() }) {
                Err(Error::WrongPassword | Error::PasswordRequired) => {}
                Ok(archive) => {
                    earlier.settle(&password, remember);
                    break archive;
                }
                Err(e) => return Err(e),
            }
        },
        other => other?,
    };
    if !archive.info.headers_encrypted && needs_password(&archive.info) {
        loop {
            let (password, remember) = next(earlier).ok_or(Error::Cancelled)?;
            if archive.unlock(&password, &options.control)? {
                earlier.settle(&password, remember);
                break;
            }
        }
    }
    Ok(archive)
}

/// Whether the last answer was wrong.
pub type PasswordDesk = Desk<bool, (String, bool)>;

/// The question for the password of a file, as the window sees it.
pub struct Asking {
    name: String,
    pub desk: Arc<PasswordDesk>,
    prompt: Option<PasswordBox>,
    /// The first state of the box in there.
    remember: bool,
}

impl Asking {
    pub fn new(path: &Path, config: &Config, waker: Waker) -> Asking {
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
        Asking { name, desk: Arc::new(PasswordDesk::new(waker)), prompt: None, remember: config.remember_passwords }
    }

    pub fn is_open(&self) -> bool {
        self.prompt.is_some()
    }

    /// Shows the prompt when needed. False if the user gives up.
    pub fn frame(&mut self, ui: &mut Ui) -> bool {
        if let Some(wrong) = self.desk.question() {
            let time = ui.s.time;
            let prompt = self.prompt.get_or_insert_with(|| PasswordBox::new(self.remember));
            if wrong && prompt.is_waiting() {
                prompt.wrong(time);
            }
        }
        match self.prompt.as_mut().and_then(|prompt| prompt.frame(ui, &self.name)) {
            Some(Typed::Password { text, remember }) => self.desk.reply((text, remember)),
            Some(Typed::Cancelled) => return false,
            None => {}
        }
        true
    }
}

pub struct Opened {
    pub info: Arc<ArchiveInfo>,
    pub tree: Arc<Tree>,
    pub store: Arc<Store>,
    pub password: Option<String>,
    /// The folders on the way to the archive, with their names as Explorer shows them.
    pub way: Vec<(String, PathBuf)>,
    /// If the archive is one, and as soon as its password is known.
    pub book: Option<std::result::Result<Volume, Fault>>,
}

/// An archive that is being opened for a window.
pub struct Opening {
    pub path: PathBuf,
    asking: Asking,
    task: Task<Result<Opened>>,
    control: Arc<Control>,
    /// In thousandths, for compressed tars that have to be unpacked first.
    progress: Arc<AtomicU64>,
}

impl Opening {
    /// `unlock` asks for the password even if only the contents are encrypted and the list is readable.
    pub fn start(path: &Path, code_page: Option<u32>, password: Option<String>, unlock: bool, waker: Waker) -> Opening {
        let (control, progress): (Arc<Control>, Arc<AtomicU64>) = Default::default();
        let config = Config::load();
        let asking = Asking::new(path, &config, waker);
        let options = OpenOptions {
            code_page,
            usual_code_page: Some(config.code_page).filter(|page| *page != 0),
            control: control.clone(),
            on_progress: Some(Arc::new({
                let progress = progress.clone();
                move |done, total| {
                    let now = done * 1000 / total.max(1);
                    if progress.swap(now, Ordering::Relaxed) != now {
                        waker.wake();
                    }
                }
            })),
            ..Default::default()
        };
        let (own_path, own_desk) = (path.to_path_buf(), asking.desk.clone());
        let task = Task::start(waker, move || {
            let mut ask = |wrong| own_desk.ask(wrong);
            let needs = |info: &ArchiveInfo| unlock && info.encrypted;
            let archive = open_with(&own_path, &options, password.as_deref(), &mut Passwords::default(), &needs, &mut ask)?;
            // All of this can take a moment with a slow disk or a long list.
            let (info, password) = (archive.info.clone(), archive.password.clone());
            let tree = Tree::build(&info);
            let is_book = is_book_file(&own_path) && !(info.encrypted && password.is_none());
            // Books consist of more than their pictures.
            let wanted: Vec<u32> = if is_book {
                info.items.iter().map(|item| item.index).collect()
            } else {
                tree.images_below(0).iter().filter_map(|n| tree.get(*n).item).map(|i| info.items[i as usize].index).collect()
            };
            let store = Arc::new(Store::archive(info.clone(), password.clone(), &wanted));
            let book = is_book.then(|| Volume::read(&info, &store));
            let way = way_to(info.path.parent().unwrap_or(Path::new("")));
            Ok(Opened { info, tree: Arc::new(tree), store, password, way, book })
        });
        Opening { path: path.to_path_buf(), asking, task, control, progress }
    }

    /// 0 to 1 while there is something to unpack.
    pub fn fraction(&self) -> f32 {
        self.progress.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn is_asking(&self) -> bool {
        self.asking.is_open()
    }

    /// Shows the password prompt when needed. Returns the result once.
    pub fn frame(&mut self, ui: &mut Ui) -> Option<Result<Opened>> {
        if let Some(result) = self.task.poll() {
            let crashed = Error::Other(tr("압축파일을 여는 중에 예상하지 못한 오류가 발생했습니다.", "An unexpected error occurred while opening the archive.").into());
            return Some(result.unwrap_or(Err(crashed)));
        }
        if !self.asking.frame(ui) {
            self.cancel();
        }
        None
    }

    pub fn cancel(&self) {
        self.control.cancel();
        self.asking.desk.close();
    }

    /// As if somebody had typed it.
    #[cfg(test)]
    pub fn answer(&self, password: &str) {
        self.asking.desk.reply((password.to_string(), false));
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.cancel();
    }
}

// Without a window there is nobody to wake, which only debug builds allow for.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    #[test]
    fn a_closed_desk_never_waits() {
        // The user may give up before the question is asked, while it is open, or after the answer.
        let desk = PasswordDesk::new(Waker::none());
        desk.close();
        assert!(desk.ask(false).is_none() && desk.question().is_none());
        desk.reply(("late".into(), false));
        assert!(desk.ask(true).is_none());

        let desk = PasswordDesk::new(Waker::none());
        std::thread::scope(|scope| {
            let asking = scope.spawn(|| desk.ask(false));
            while desk.question().is_none() {
                std::thread::yield_now();
            }
            desk.close();
            assert!(asking.join().unwrap().is_none());
        });
    }

    #[test]
    fn giving_up_ends_the_search_for_a_password() {
        use dz_engine::create::{create, CreateOptions, Kind};
        let dir = std::env::temp_dir().join(format!("dz-opening-{}", dz_engine::util::unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let secret = |name: &str, encrypt_names| {
            let options = CreateOptions { password: Some("right".into()), encrypt_names, ..CreateOptions::new(dir.join(name), Kind::SevenZip) };
            create(&[dir.join("a.txt")], &options, &Default::default()).unwrap().output
        };
        for path in [secret("contents.7z", false), secret("names.7z", true)] {
            // Nothing is tried any more after the window was closed during the question.
            let options = OpenOptions::default();
            let mut questions = 0;
            let mut ask = |_| {
                questions += 1;
                options.control.cancel();
                Some(("wrong".to_string(), false))
            };
            let result = open_with(&path, &options, None, &mut Passwords::default(), &|i| i.encrypted, &mut ask);
            assert_eq!((result.err(), questions), (Some(Error::Cancelled), 1), "{}", path.display());
            let mut ask = |_| Some(("right".to_string(), false));
            assert!(open_with(&path, &OpenOptions::default(), None, &mut Passwords::default(), &|i| i.encrypted, &mut ask).is_ok());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_question_gets_its_own_answer() {
        let desk = PasswordDesk::new(Waker::none());
        for _ in 0..2 {
            // Nobody has asked yet, or everything is settled already.
            desk.reply(("unasked".into(), false));
            std::thread::scope(|scope| {
                let asking = scope.spawn(|| (desk.ask(false), desk.ask(true)));
                for (wrong, text) in [(false, "one"), (true, "two")] {
                    while desk.question() != Some(wrong) {
                        std::thread::yield_now();
                    }
                    desk.reply((text.into(), wrong));
                }
                assert_eq!(asking.join().unwrap(), (Some(("one".into(), false)), Some(("two".into(), true))));
            });
        }
    }
}
