//! What the program was started for: by a double click, on a command line or from Explorer's context menu.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};

use dz_engine::names;

use crate::app::{self, Start};
use crate::compress;
use crate::job::{ExtractRequest, Request};
use crate::mediaform::{self, FormKind, Preset, Trim};
use crate::tree::{kind_of, kind_of_file, Kind};
use crate::{config, convert, explorer, forms, jobview, setup};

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
    /// Asks what a film or a song is to become, with this part of it marked already. In milliseconds, and never the wrong way round.
    Trim { path: PathBuf, start_ms: Option<u64>, end_ms: Option<u64> },
    /// The same with a format that is chosen already. `None` is the usual one.
    Convert { path: PathBuf, preset: Option<Preset> },
    /// The same for nothing but the sound of a film.
    ExtractAudio(PathBuf),
    /// Another program wants to know what this one can do.
    Capabilities,
    Settings,
    Install,
    /// The program was just installed and says hello.
    Welcome,
    /// This is a new version that the installed one has brought here.
    Update,
    /// The new version is in place.
    Updated,
    Uninstall { quiet: bool },
    /// Explorer has started the program and is going to say what to do.
    Listen,
}

/// The switch for [`Order::Private`].
pub const PRIVATE: &str = "--private";

/// What DobongCam reads before it offers to cut or convert its recordings here. It ignores names that it does not know.
pub const CAPABILITIES: &str = r#"{"trim":true,"convert":true,"extract_audio":true,"multitrack_audio":true,"chapters":true,"hevc_av1_fast_copy":true}"#;

/// The answer to [`Order::Capabilities`]. Whoever has asked may be gone by now, or there may be no console at all, so it does not matter
/// whether anybody gets it. `println!` would panic then.
pub fn tell_capabilities(out: &mut impl Write) {
    let _ = out.write_all(CAPABILITIES.as_bytes());
    let _ = out.flush();
}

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
            "--capabilities-json" => Order::Capabilities,
            "--settings" => Order::Settings,
            "--install" => Order::Install,
            "--welcome" => Order::Welcome,
            "--update" => Order::Update,
            "--updated" => Order::Updated,
            "--uninstall" => Order::Uninstall { quiet: has("--quiet") },
            PRIVATE => Order::Private(rest.iter().map(|a| path(a)).collect()),
            "-embedding" | "/embedding" => Order::Listen,
            // A file may have the same name as a command, but then nothing follows.
            word if !rest.is_empty() => {
                if let Some(order) = Order::about_media(word, rest) {
                    return order;
                }
                // Everywhere else it is the name of a file.
                let delete = word == "x" && has("--delete");
                let paths = rest.iter().filter(|a| !delete || *a != "--delete").map(|a| path(a)).collect();
                Order::command(word, paths, delete).unwrap_or_else(|| Order::Open(arguments.iter().map(|a| path(a)).collect()))
            }
            _ => Order::Open(vec![path(first)]),
        }
    }

    /// What DobongCam asks for. There is one file, and the switches may stand before or behind it. `None` for other words, and without a
    /// file. What cannot be read counts as not given, because the form can still be opened and asks for it.
    fn about_media(word: &str, rest: &[OsString]) -> Option<Order> {
        let switches: &[&str] = match word {
            "trim" => &["--start-ms", "--end-ms"],
            "convert" => &["--format"],
            "extract-audio" => &[],
            _ => return None,
        };
        let (mut file, mut values) = (None, [None, None]);
        let mut rest = rest.iter();
        while let Some(argument) = rest.next() {
            if let Some(at) = switches.iter().position(|switch| argument == switch) {
                values[at] = rest.next().map(|value| value.to_string_lossy().to_lowercase());
            } else if file.is_none() && !argument.to_string_lossy().starts_with("--") {
                // A newer version of the other program may have switches that nobody knows here.
                file = Some(path(argument));
            }
        }
        let path = file?;
        Some(match word {
            "trim" => {
                let [start, end] = values.map(|value| value?.parse().ok());
                let (start_ms, end_ms) = if start.zip(end).is_some_and(|(start, end): (u64, u64)| start > end) { (end, start) } else { (start, end) };
                Order::Trim { path, start_ms, end_ms }
            }
            "convert" => {
                let preset = match values[0].as_deref() {
                    Some("gif") => Some(Preset::Gif),
                    Some("mp4-compact") => Some(Preset::Mp4Small),
                    _ => None,
                };
                Order::Convert { path, preset }
            }
            _ => Order::ExtractAudio(path),
        })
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
            Order::Trim { path, start_ms, end_ms } => ask(form_kind(&path), path, None, marked(start_ms, end_ms)),
            Order::Convert { path, preset } => ask(form_kind(&path), path, preset, None),
            Order::ExtractAudio(path) => {
                // There is nothing to be heard in a GIF.
                let kind = form_kind(&path).filter(|kind| *kind != FormKind::AnimatedGif);
                let preset = (kind == Some(FormKind::Video)).then(|| sound_of(&path));
                ask(kind, path, preset, None);
            }
            // `main` has done that long before.
            Order::Capabilities => tell_capabilities(&mut std::io::stdout()),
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
            Order::Listen => {
                if let Some(order) = explorer::listen() {
                    order.run();
                }
            }
        }
    }
}

/// Opens the form for it. What is not there or cannot be converted is opened like any other file, and the window for that says what is wrong.
fn ask(kind: Option<FormKind>, path: PathBuf, preset: Option<Preset>, trim: Option<Trim>) {
    match kind {
        Some(kind) => mediaform::launch_preset(path.into(), kind, preset, trim, &config::Config::load()),
        None => app::open(Start::Path(path)),
    }
}

/// `None` if this is no file, or none that has a form.
fn form_kind(path: &Path) -> Option<FormKind> {
    let there = std::fs::metadata(path).ok().filter(|there| there.is_file())?;
    let name = path.to_string_lossy();
    match kind_of_file(&name, there.len()) {
        Kind::Video => Some(FormKind::Video),
        Kind::Audio => Some(FormKind::Audio),
        // One that does not move is a picture like any other.
        Kind::Image if names::extension(&name) == "gif" && convert::is_animated_gif(path) => Some(FormKind::AnimatedGif),
        _ => None,
    }
}

/// The sound of these is nearly always AAC, as in every recording of DobongCam. An M4A file takes that as it is, in a moment and without any
/// loss. Everything else becomes an MP3 file, which plays anywhere.
fn sound_of(path: &Path) -> Preset {
    match names::extension(&path.to_string_lossy()).as_str() {
        "mp4" | "m4v" | "mov" => Preset::SoundM4a,
        _ => Preset::SoundMp3,
    }
}

/// In seconds. `None` if neither end is given, and then all of the file is meant.
fn marked(start_ms: Option<u64>, end_ms: Option<u64>) -> Option<Trim> {
    let seconds = |time: Option<u64>| time.map(|ms| ms as f64 / 1000.0);
    (start_ms.is_some() || end_ms.is_some()).then(|| (seconds(start_ms), seconds(end_ms)))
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
    use crate::json::Json;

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
    fn films_can_be_cut_and_converted_from_a_command_line() {
        let (film, name) = (PathBuf::from(r"C:\녹화 파일\a & b.mp4"), r"C:\녹화 파일\a & b.mp4");
        let trim = |start_ms, end_ms| Order::Trim { path: film.clone(), start_ms, end_ms };
        // Exactly what DobongCam says.
        assert_eq!(parse(&["trim", name, "--start-ms", "1000", "--end-ms", "31000"]), trim(Some(1000), Some(31_000)));
        for line in [["trim", "--end-ms", "5", "--start-ms", "0", name], ["TRIM", "--start-ms", "0", name, "--end-ms", "5"], ["trim", name, "--start-ms", "5", "--end-ms", "0"]] {
            assert_eq!(parse(&line), trim(Some(0), Some(5)), "{line:?}");
        }
        assert_eq!(parse(&["trim", name]), trim(None, None));
        assert_eq!(parse(&["trim", name, "--end-ms", "5"]), trim(None, Some(5)));
        assert_eq!(parse(&["trim", name, "--start-ms", "5", "--end-ms"]), trim(Some(5), None));
        for wrong in ["-5", "1.5", "x", "", "99999999999999999999"] {
            assert_eq!(parse(&["trim", name, "--start-ms", wrong, "--end-ms", "7"]), trim(None, Some(7)), "{wrong}");
        }
        assert_eq!(parse(&["trim", "--new", name]), trim(None, None));

        let convert = |preset| Order::Convert { path: film.clone(), preset };
        assert_eq!(parse(&["convert", name, "--format", "gif"]), convert(Some(Preset::Gif)));
        assert_eq!(parse(&["convert", "--format", "MP4-Compact", name]), convert(Some(Preset::Mp4Small)));
        for line in [&["convert", name][..], &["convert", name, "--format"], &["convert", name, "--format", "xyz"]] {
            assert_eq!(parse(line), convert(None), "{line:?}");
        }
        assert_eq!(parse(&["extract-audio", name]), Order::ExtractAudio(film.clone()));

        // Without a file, these are names of files themselves.
        let here = |names: &[&str]| Order::Open(names.iter().map(|name| std::env::current_dir().unwrap().join(name)).collect());
        for word in ["trim", "convert", "extract-audio"] {
            assert_eq!(parse(&[word]), here(&[word]));
            // Explorer's menu knows nothing of them.
            assert_eq!(Order::command(word, vec![film.clone()], false), None);
        }
        assert_eq!(parse(&["trim", "--start-ms", "5"]), here(&["trim", "--start-ms", "5"]));
    }

    #[test]
    fn milliseconds_become_seconds() {
        assert_eq!(marked(None, None), None);
        assert_eq!(marked(Some(0), Some(15_000)), Some((Some(0.0), Some(15.0))));
        assert_eq!((marked(Some(1500), None), marked(None, Some(1))), (Some((Some(1.5), None)), Some((None, Some(0.001)))));
    }

    #[test]
    fn other_programs_are_told_what_is_possible() {
        assert_eq!((parse(&["--capabilities-json"]), parse(&["--Capabilities-JSON"])), (Order::Capabilities, Order::Capabilities));
        let mut said = Vec::new();
        tell_capabilities(&mut said);
        let said = Json::read_map(std::str::from_utf8(&said).unwrap()).unwrap();
        let names: Vec<&str> = said.entries().iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["trim", "convert", "extract_audio", "multitrack_audio", "chapters", "hevc_av1_fast_copy"]);
        assert!(said.entries().iter().all(|(_, value)| matches!(value, Json::Bool(true))));

        // Nobody is listening any more.
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        tell_capabilities(&mut Closed);
    }

    #[test]
    fn only_films_music_and_moving_pictures_have_a_form() {
        let folder = crate::stream::tests::Folder::new("start-form");
        let kind = |name: &str, data: &[u8]| form_kind(&folder.write(name, data));
        assert_eq!((kind("가.MP4", b"x"), kind("a.mkv", b"x"), kind("a.flac", b"x")), (Some(FormKind::Video), Some(FormKind::Video), Some(FormKind::Audio)));
        let gif = crate::convert::tests::gif;
        assert_eq!((kind("a.gif", &gif(2)), kind("still.gif", &gif(1)), kind("b.gif", b"x")), (Some(FormKind::AnimatedGif), None, None));
        // The last one is what programmers write.
        for name in ["a.zip", "a.txt", "a.png", "a.exe", "a", "a.ts"] {
            assert_eq!(kind(name, b"x"), None, "{name}");
        }
        std::fs::create_dir(folder.0.join("folder.mp4")).unwrap();
        assert_eq!((form_kind(&folder.0.join("folder.mp4")), form_kind(&folder.0.join("gone.mp4"))), (None, None));

        let sounds = ["a.mp4", "a.M4V", "a.mov", "a.mkv", "a.webm", "a.avi"].map(|name| sound_of(Path::new(name)));
        assert_eq!(sounds, [Preset::SoundM4a, Preset::SoundM4a, Preset::SoundM4a, Preset::SoundMp3, Preset::SoundMp3, Preset::SoundMp3]);
    }

    #[test]
    fn only_archives_are_extracted() {
        let list = |names: &[&str]| archives_among(names.iter().map(|n| PathBuf::from(format!(r"C:\없는 폴더\{n}"))).collect());
        assert_eq!(list(&["a.zip", "메모.txt", "b.rar"]).len(), 2);
        assert_eq!(list(&["알 수 없음.pak"]).len(), 1);
    }
}
