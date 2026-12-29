//! What the program was started for: by a double click, on a command line or from Explorer's context menu.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use dz_engine::names;

use crate::app::{self, Start};
use crate::compress;
use crate::job::{ExtractRequest, Request};
use crate::tree::{kind_of, Kind};
use crate::{config, explorer, forms, jobview, setup};

#[derive(Clone, Debug, PartialEq)]
pub enum Order {
    Home,
    Open(Vec<PathBuf>),
    /// Pictures right away, also those of an archive or folder.
    Look(Vec<PathBuf>),
    /// The same as opening, but in a process of its own that writes nothing down.
    Private(Vec<PathBuf>),
    Extract { archives: Vec<PathBuf>, delete: bool },
    /// Asks where to.
    ExtractTo(Vec<PathBuf>),
    /// Asks for name, format and so on.
    Compress(Vec<PathBuf>),
    /// A ZIP next to the files, without asking anything.
    Zip(Vec<PathBuf>),
    Test(Vec<PathBuf>),
    Settings,
    Install,
    /// The program was just installed and says hello.
    Welcome,
    /// This is a new version that the installed one has brought here.
    Update,
    /// The new version is in place.
    Updated,
    Uninstall { quiet: bool },
    /// The last step of removing the program: a copy of it waits for the original to end and deletes it.
    Sweep { process: u32, folder: PathBuf },
    /// Explorer has started the program and is going to say what to do.
    Listen,
}

/// The switch for [`Order::Private`].
pub const PRIVATE: &str = "--private";

/// Several files opened at once get a window each, but not dozens of them.
const WINDOWS: usize = 8;

/// `"C:\"` on a command line arrives as `C:"`, because the backslash protects the quotation mark.
fn path(argument: &OsStr) -> PathBuf {
    let text = argument.to_string_lossy();
    let path = text.strip_suffix('"').map_or_else(|| PathBuf::from(argument), |start| PathBuf::from(format!("{start}\\")));
    std::path::absolute(&path).unwrap_or(path)
}

impl Order {
    /// `arguments` come after the name of the program.
    pub fn parse(arguments: &[OsString]) -> Order {
        let Some(first) = arguments.first() else { return Order::Home };
        let rest = &arguments[1..];
        let has = |switch: &str| rest.iter().any(|a| a == switch);
        let word = first.to_string_lossy().to_lowercase();
        match word.as_str() {
            "--settings" => Order::Settings,
            "--install" => Order::Install,
            "--welcome" => Order::Welcome,
            "--update" => Order::Update,
            "--updated" => Order::Updated,
            "--uninstall" => Order::Uninstall { quiet: has("--quiet") },
            "--sweep" => match (rest.first().and_then(|p| p.to_string_lossy().parse().ok()), rest.get(1)) {
                (Some(process), Some(folder)) => Order::Sweep { process, folder: PathBuf::from(folder) },
                _ => Order::Home,
            },
            PRIVATE => Order::Private(rest.iter().map(|a| path(a)).collect()),
            "-embedding" | "/embedding" => Order::Listen,
            // A file may have the same name as a command, but then nothing follows.
            word if !rest.is_empty() => {
                // Everywhere else it is the name of a file.
                let delete = word == "x" && has("--delete");
                let paths = rest.iter().filter(|a| !delete || *a != "--delete").map(|a| path(a)).collect();
                Order::command(word, paths, delete).unwrap_or_else(|| Order::Open(arguments.iter().map(|a| path(a)).collect()))
            }
            _ => Order::Open(vec![path(first)]),
        }
    }

    /// The same words are used on the command line and by the context menu. Without files there is nothing to do.
    pub fn command(word: &str, paths: Vec<PathBuf>, delete: bool) -> Option<Order> {
        if paths.is_empty() {
            return None;
        }
        Some(match word {
            "open" => Order::Open(paths),
            "view" => Order::Look(paths),
            "x" => Order::Extract { archives: paths, delete },
            "xto" => Order::ExtractTo(paths),
            "a" => Order::Compress(paths),
            "zip" => Order::Zip(paths),
            "t" => Order::Test(paths),
            _ => return None,
        })
    }

    /// Opens the windows for it.
    pub fn run(self) {
        match self {
            Order::Home => app::open(Start::Home),
            Order::Open(paths) => paths.into_iter().take(WINDOWS).for_each(|p| app::open(Start::Path(p))),
            Order::Look(paths) => paths.into_iter().take(WINDOWS).for_each(|p| app::open(Start::Look(p))),
            Order::Private(paths) => {
                config::leave_no_records();
                if paths.is_empty() { Order::Home } else { Order::Open(paths) }.run();
            }
            Order::Extract { archives, delete } => {
                work(archives_among(archives).into_iter().map(|a| Request::Extract(ExtractRequest::new(a, delete))).collect());
            }
            Order::ExtractTo(paths) => forms::open_extract(archives_among(paths)),
            Order::Compress(paths) => compress::open(paths),
            Order::Zip(paths) => work(compress::quick(paths).into_iter().collect()),
            Order::Test(paths) => work(archives_among(paths).into_iter().map(Request::Test).collect()),
            Order::Settings => app::open(Start::Settings),
            Order::Install => app::open(Start::Install),
            Order::Welcome => app::open(Start::Welcome),
            Order::Update => app::open(Start::Update),
            Order::Updated => app::open(Start::Updated),
            Order::Uninstall { quiet: false } => app::open(Start::Uninstall),
            Order::Uninstall { quiet: true } => {
                if setup::uninstall(false).is_err() {
                    std::process::exit(1);
                }
            }
            Order::Sweep { process, folder } => setup::sweep(process, &folder),
            Order::Listen => {
                if let Some(order) = explorer::listen() {
                    order.run();
                }
            }
        }
    }
}

fn work(requests: Vec<Request>) {
    if !requests.is_empty() {
        jobview::open(requests, None, None);
    }
}

/// Other files that were selected together with archives are left alone. If there is nothing that looks like an
/// archive, the user will know why: many formats use an ending of their own.
fn archives_among(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let files: Vec<PathBuf> = paths.into_iter().filter(|p| !p.is_dir()).collect();
    let known: Vec<PathBuf> = files.iter().filter(|p| kind_of(&p.to_string_lossy()) == Kind::Archive).cloned().collect();
    names::distinct_archives(if known.is_empty() { &files } else { &known })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[&str]) -> Order {
        Order::parse(&line.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn command_lines() {
        let (zip, other) = (PathBuf::from(r"C:\가 나\a.zip"), PathBuf::from(r"D:\b.7z"));
        assert_eq!(parse(&[]), Order::Home);
        assert_eq!(parse(&[r"C:\가 나\a.zip"]), Order::Open(vec![zip.clone()]));
        assert_eq!(parse(&["x", r"C:\가 나\a.zip", r"D:\b.7z"]), Order::Extract { archives: vec![zip.clone(), other.clone()], delete: false });
        assert_eq!(parse(&["x", "--delete", r"C:\가 나\a.zip"]), Order::Extract { archives: vec![zip.clone()], delete: true });
        assert_eq!(parse(&["xto", r"C:\가 나\a.zip", r"D:\b.7z"]), Order::ExtractTo(vec![zip.clone(), other.clone()]));
        assert_eq!(parse(&["XTO", r"D:\b.7z"]), Order::ExtractTo(vec![other.clone()]));
        assert_eq!(parse(&["view", r"D:\b.7z"]), Order::Look(vec![other.clone()]));
        assert_eq!(parse(&["a", r"D:\b.7z"]), Order::Compress(vec![other.clone()]));
        assert_eq!(parse(&["zip", r"D:\b.7z"]), Order::Zip(vec![other.clone()]));
        assert_eq!(parse(&["t", r"D:\b.7z"]), Order::Test(vec![other.clone()]));
        assert_eq!((parse(&["--private", r"D:\b.7z"]), parse(&["--private"])), (Order::Private(vec![other.clone()]), Order::Private(Vec::new())));
        assert_eq!(parse(&["-Embedding"]), Order::Listen);
        assert_eq!((parse(&["--update"]), parse(&["--updated"])), (Order::Update, Order::Updated));
        assert_eq!(parse(&["--uninstall", "--quiet"]), Order::Uninstall { quiet: true });
        assert_eq!(parse(&["--sweep", "12", r"C:\x"]), Order::Sweep { process: 12, folder: PathBuf::from(r"C:\x") });
        // Several files without a command, and a file that is called like one.
        assert_eq!(parse(&[r"C:\가 나\a.zip", r"D:\b.7z"]), Order::Open(vec![zip, other]));
        assert_eq!(parse(&["zip"]), Order::Open(vec![std::env::current_dir().unwrap().join("zip")]));
        // The root of a drive in quotation marks.
        assert_eq!(parse(&["open", "C:\""]), Order::Open(vec![PathBuf::from("C:\\")]));
    }

    #[test]
    fn only_extracting_knows_a_switch() {
        let here = |name: &str| std::env::current_dir().unwrap().join(name);
        assert_eq!(parse(&["a", "--delete"]), Order::Compress(vec![here("--delete")]));
        // Whether the archive goes away is asked there as well.
        assert_eq!(parse(&["xto", "--delete", "foo.zip"]), Order::ExtractTo(vec![here("--delete"), here("foo.zip")]));
        assert_eq!(parse(&["open", "--delete", "foo.zip"]), Order::Open(vec![here("--delete"), here("foo.zip")]));
        assert_eq!(parse(&["x", "foo.zip", "--delete"]), Order::Extract { archives: vec![here("foo.zip")], delete: true });
        // There is nothing to extract, so these are two files.
        assert_eq!(parse(&["x", "--delete"]), Order::Open(vec![here("x"), here("--delete")]));
        for word in ["open", "view", "x", "xto", "a", "zip", "t"] {
            assert_eq!(Order::command(word, Vec::new(), true), None);
        }
    }

    #[test]
    fn only_archives_are_extracted() {
        let list = |names: &[&str]| archives_among(names.iter().map(|n| PathBuf::from(format!(r"C:\없는 폴더\{n}"))).collect());
        assert_eq!(list(&["a.zip", "메모.txt", "b.rar"]).len(), 2);
        assert_eq!(list(&["알 수 없음.pak"]).len(), 1);
    }
}
