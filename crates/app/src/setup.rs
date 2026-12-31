//! Installing and removing the program, only for the account of the user and without administrator rights.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use dz_engine::error::os_message;
use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::util::{self, is_unique_id, unique_id};
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenElevationType, TokenElevationTypeDefault, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_QUERY,
};
use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_Programs, FOLDERID_System, IShellLinkW, ShellLink};

use crate::config::KEY;
use crate::explorer;
use crate::icons::{icon_number, APP_ICON};
use crate::portable;
use crate::registry::{self, Found, Saved};
use crate::shell::{self, ShellThread};
use crate::tree::PAPERS;
use crate::update;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const CLASSES: &str = r"Software\Classes";
const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DobongZip";
const APP_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\App Paths\DobongZip.exe";
const APPLICATION: &str = r"Software\Classes\Applications\DobongZip.exe";
const CAPABILITIES: &str = r"Software\DobongZip\Capabilities";
const REGISTERED: &str = r"Software\RegisteredApplications";
/// What Windows does once when the user signs in the next time.
const RUN_ONCE: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";

const EXE: &str = "DobongZip.exe";
/// How the names of files begin that [`set_aside`] has moved to the temporary folder.
const ASIDE: &str = "~dz-uninstall-";
/// The shortcut keeps the name that it had at first when the language is changed.
const LINKS: Text = Text("도봉집.lnk", "DobongZip.lnk");
const DESCRIPTION: Text = Text("압축파일을 풀고, 사진과 동영상, 책을 바로 봅니다", "Extracts archives and opens pictures, videos and books right away");
const NOT_UNDONE: Text = Text("이전 상태로 모두 되돌리지도 못했습니다. 다시 설치해 주세요.", "Not everything could be put back as it was, either. Please install it again.");

/// Pictures that Windows can be asked to open with this program.
pub const PICTURES: [&str; 13] =
    ["jpg", "jpeg", "jfif", "png", "gif", "webp", "bmp", "tif", "tiff", "avif", "heic", "heif", "jxl"];

// ---- what is written to the registry ----

pub struct Line {
    pub key: String,
    /// Empty for the default value of the key.
    pub name: String,
    pub value: String,
}

/// Text values below HKEY_CURRENT_USER.
#[derive(Default)]
pub struct Lines(pub Vec<Line>);

impl Lines {
    pub fn add(&mut self, key: impl Into<String>, name: impl Into<String>, value: impl Into<String>) {
        self.0.push(Line { key: key.into(), name: name.into(), value: value.into() });
    }

    fn write(&self) -> bool {
        self.0.iter().all(|l| registry::write_string(&l.key, &l.name, &l.value))
    }

    /// Takes away these values and every key that is empty afterwards. What other programs have written next to them
    /// stays.
    fn erase(&self) {
        self.0.iter().for_each(|l| registry::delete_value(&l.key, &l.name));
        let mut keys: Vec<&str> = self.0.iter().map(|l| l.key.as_str()).collect();
        keys.sort();
        keys.dedup();
        // The deepest ones first.
        keys.iter().rev().for_each(|k| registry::delete_empty_upwards(k));
    }
}

/// Extension, what Explorer calls such files, and the number of the icon.
fn file_types() -> Vec<(&'static str, String, usize)> {
    let archives = explorer::archive_extensions().map(|(extension, family)| {
        let title = match extension {
            "001" => tr("나눠진 압축파일", "Split archive").to_string(),
            _ => format!("{} {}", extension.to_uppercase(), family.title.get()),
        };
        (extension, title, icon_number(family.key))
    });
    let papers = PAPERS.iter().map(|e| (*e, trf!("{} 문서", "{} document", e.to_uppercase()), icon_number("book")));
    archives.chain(PICTURES.iter().map(|e| (*e, trf!("{} 사진", "{} picture", e.to_uppercase()), icon_number("picture")))).chain(papers).collect()
}

/// Makes the program known to Windows: as something that can be removed again, and as a candidate for opening files.
/// Which program really opens them is up to the user.
fn registration(exe: &Path, version: &str) -> Lines {
    let folder = exe.parent().unwrap_or(exe).display().to_string();
    let exe = exe.display();
    let mut lines = Lines::default();

    lines.add(UNINSTALL, "DisplayName", tr("도봉집", "DobongZip"));
    lines.add(UNINSTALL, "DisplayVersion", version);
    lines.add(UNINSTALL, "DisplayIcon", format!("{exe},0"));
    lines.add(UNINSTALL, "Publisher", "DobongZip");
    lines.add(UNINSTALL, "InstallLocation", folder);
    lines.add(UNINSTALL, "UninstallString", format!("\"{exe}\" --uninstall"));
    lines.add(UNINSTALL, "QuietUninstallString", format!("\"{exe}\" --uninstall --quiet"));
    // "DobongZip" in the box for running programs.
    lines.add(APP_PATH, "", exe.to_string());

    let open = format!("\"{exe}\" \"%1\"");
    lines.add(APPLICATION, "FriendlyAppName", tr("도봉집", "DobongZip"));
    lines.add(format!(r"{APPLICATION}\shell\open\command"), "", &open);
    lines.add(CAPABILITIES, "ApplicationName", tr("도봉집", "DobongZip"));
    lines.add(CAPABILITIES, "ApplicationDescription", DESCRIPTION.get());
    lines.add(CAPABILITIES, "ApplicationIcon", format!("{exe},-{APP_ICON}"));
    lines.add(REGISTERED, "DobongZip", CAPABILITIES);
    for (extension, title, icon) in file_types() {
        let class = format!("DobongZip.{extension}");
        let key = format!(r"{CLASSES}\{class}");
        lines.add(&key, "", title);
        lines.add(format!(r"{key}\DefaultIcon"), "", format!("{exe},-{icon}"));
        lines.add(format!(r"{key}\shell\open\command"), "", &open);
        lines.add(format!(r"{APPLICATION}\SupportedTypes"), format!(".{extension}"), "");
        lines.add(format!(r"{CAPABILITIES}\FileAssociations"), format!(".{extension}"), &class);
        lines.add(format!(r"{CLASSES}\.{extension}\OpenWithProgids"), &class, "");
    }
    lines
}

/// Programs that always run with full rights, because the user account control is off, do not see classes that
/// belong to a single user. Explorer is one of them then.
fn explorer_sees_classes() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return true;
        }
        let (mut raised, mut kind, mut size) = (TOKEN_ELEVATION::default(), TOKEN_ELEVATION_TYPE::default(), 0);
        let known = GetTokenInformation(token, TokenElevation, Some(&mut raised as *mut _ as _), size_of_val(&raised) as u32, &mut size).is_ok()
            && GetTokenInformation(token, TokenElevationType, Some(&mut kind as *mut _ as _), size_of_val(&kind) as u32, &mut size).is_ok();
        let _ = CloseHandle(token);
        !(known && raised.TokenIsElevated != 0 && kind == TokenElevationTypeDefault)
    }
}

fn menu_lines(exe: &Path, com: bool) -> Lines {
    explorer::menu(&exe.to_string_lossy(), com)
}

fn register(exe: &Path, version: &str, menu: bool) -> bool {
    let mut good = registration(exe, version).write();
    let size = exe.metadata().map_or(0, |m| m.len() / 1024) as u32;
    for (name, value) in [("EstimatedSize", size), ("NoModify", 1), ("NoRepair", 1)] {
        good &= registry::write_u32(UNINSTALL, name, value);
    }
    good & write_menu(exe, menu)
}

/// Takes the menu away, and with it what only older versions have written.
fn erase_menu(exe: &Path) {
    // Comes first: the keys above these go below, if they are empty by then.
    explorer::former_keys().for_each(|key| registry::delete_tree(&key));
    menu_lines(exe, true).erase();
}

fn write_menu(exe: &Path, on: bool) -> bool {
    // Older entries may have to go in both cases.
    erase_menu(exe);
    !on || menu_lines(exe, explorer_sees_classes()).write()
}

/// All that [`register`] and [`unregister`] may change, as it is now. The entries of another version can only be put back
/// this way: this one would write its own, which the other one does not understand. An error if any of it cannot be read,
/// because that would be missing afterwards.
fn registered() -> Result<Vec<Saved>, String> {
    let classes = file_types().into_iter().map(|(extension, ..)| format!(r"{CLASSES}\DobongZip.{extension}"));
    let own = [UNINSTALL, APP_PATH, APPLICATION, CAPABILITIES].map(str::to_string).into_iter().chain(classes).chain(explorer::own_keys());
    let shared = file_types().into_iter().map(|(extension, ..)| (format!(r"{CLASSES}\.{extension}\OpenWithProgids"), format!("DobongZip.{extension}")));
    let shared = shared.chain([(REGISTERED.to_string(), "DobongZip".to_string())]);
    let own = own.map(|key| Saved::tree(&key).map_err(|_| unreadable(&key)));
    own.chain(shared.map(|(key, name)| Saved::value(&key, &name).map_err(|_| unreadable(&key)))).collect()
}

fn unreadable(key: &str) -> String {
    trf!("지금 등록된 상태를 읽지 못해서, 아무것도 바꾸지 않고 멈췄습니다. 잠시 뒤에 다시 해 보세요.\n{key}", "Could not read what is registered now, so nothing was changed. Try again in a moment.\n{key}")
}

fn unregister(exe: &Path) {
    erase_menu(exe);
    for name in ["EstimatedSize", "NoModify", "NoRepair"] {
        registry::delete_value(UNINSTALL, name);
    }
    registration(exe, VERSION).erase();
    // Is not empty as long as there are settings.
    registry::delete_empty(r"Software\DobongZip");
}

// ---- files ----

/// Where things go.
struct Places {
    program: PathBuf,
    /// Is on the same drive as the program, wherever `%TEMP%` may be.
    temp: PathBuf,
    start_menu: Option<PathBuf>,
    desktop: Option<PathBuf>,
}

impl Places {
    fn find() -> Option<Places> {
        let local = shell::known_folder(&FOLDERID_LocalAppData)?;
        let program = local.join("Programs").join("DobongZip");
        Some(Places { program, temp: local.join("Temp"), start_menu: shell::known_folder(&FOLDERID_Programs), desktop: shell::desktop() })
    }
}

fn is_leftover(name: &str) -> bool {
    name.strip_prefix("DobongZip.")
        .and_then(|rest| rest.strip_suffix(".old").or_else(|| rest.strip_suffix(".new")))
        .is_some_and(is_unique_id)
}

/// Whether the entry is a regular file belonging to the program and goes with it. Directories, links and everything else
/// in its folder are somebody's own.
fn is_part(entry: &fs::DirEntry) -> bool {
    if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
        return false;
    }
    let name = entry.file_name();
    let name = name.to_string_lossy();
    name == EXE || is_leftover(&name)
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Whether anything has this name. An error if Windows does not say, because whoever takes that for nothing may delete what
/// is there.
fn is_present(path: &Path) -> io::Result<bool> {
    #[cfg(test)]
    tests::may_look()?;
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Virus scanners look at new programs right after they were written and block them for a moment.
fn patiently(work: impl Fn() -> io::Result<()>) -> io::Result<()> {
    patiently_if(|_| true, work)
}

/// Tries again only after errors that may pass.
pub(crate) fn patiently_if<T>(may_pass: impl Fn(&io::Error) -> bool, work: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let mut result = work();
    for wait in [50, 100, 200, 400, 800, 1500] {
        if !result.as_ref().is_err_and(&may_pass) {
            break;
        }
        std::thread::sleep(Duration::from_millis(wait));
        result = work();
    }
    result
}

/// Somebody else has the file open, or does not let anybody have it.
pub(crate) fn is_blocked(error: &io::Error) -> bool {
    [ERROR_SHARING_VIOLATION, ERROR_ACCESS_DENIED].iter().any(|e| error.raw_os_error() == Some(e.0 as i32))
}

/// Starts a program that has just been written. May take a moment, so it belongs on a background thread.
pub fn launch(exe: &Path, argument: &str) -> io::Result<()> {
    patiently_if(is_blocked, || std::process::Command::new(exe).arg(argument).spawn()).map(drop)
}

/// What was in the place of the program before.
#[derive(Debug)]
enum Before {
    Nothing,
    /// The very same file, which has not been touched.
    Itself,
    /// Another version, and where it is now.
    Old(PathBuf),
}

/// The program in its place.
#[derive(Debug)]
struct Placed {
    exe: PathBuf,
    before: Before,
}

impl Placed {
    /// The new version is here to stay. As long as the old one is running, it cannot be deleted, see [`clean_up_old`].
    fn keep(self) -> PathBuf {
        if let Before::Old(old) = &self.before {
            let _ = fs::remove_file(old);
        }
        self.exe
    }

    /// Puts the old version back over the new one, or takes the new one away if there was none. False if that did not work.
    fn undo(&self) -> bool {
        match &self.before {
            Before::Nothing => patiently(|| fs::remove_file(&self.exe)).is_ok(),
            Before::Itself => true,
            Before::Old(old) => patiently(|| fs::rename(old, &self.exe)).is_ok(),
        }
    }
}

/// Puts a copy of `own` into the folder, also over an older version that is just being used.
fn place_program(own: &Path, folder: &Path) -> io::Result<Placed> {
    let target = folder.join(EXE);
    if is_same_file(own, &target) {
        return Ok(Placed { exe: target, before: Before::Itself });
    }
    let replaces = is_present(&target)?;
    fs::create_dir_all(folder)?;
    // Written anew instead of copied: the mark of a downloaded file would make Windows ask again on every start.
    let fresh = folder.join(format!("DobongZip.{}.new", unique_id()));
    let old = folder.join(format!("DobongZip.{}.old", unique_id()));
    let result = fs::write(&fresh, fs::read(own)?).and_then(|()| {
        // A running program can be renamed, but not replaced.
        if replaces {
            patiently(|| fs::rename(&target, &old))?;
        }
        patiently(|| fs::rename(&fresh, &target)).inspect_err(|_| {
            if replaces {
                let _ = patiently(|| fs::rename(&old, &target));
            }
        })
    });
    let _ = fs::remove_file(&fresh);
    result.map(|()| Placed { exe: target, before: if replaces { Before::Old(old) } else { Before::Nothing } })
}

/// Puts the program into the folder and has it registered with its version and the menu. If that fails, the version from
/// before is there again as if nothing had happened, and `restore` does the same for what is registered. It says whether that
/// has worked, and if not, the error says so as well.
fn put_in_place(own: &Path, folder: &Path, menu: bool, register: impl Fn(&Path, &str, bool) -> bool, restore: impl Fn() -> bool) -> Result<PathBuf, String> {
    let failure = |text: String, is_undone: bool| if is_undone { text } else { format!("{text}\n{}", NOT_UNDONE.get()) };
    let placed = place_program(own, folder).map_err(|e| failure(format!("{}\n{}", folder.display(), os_message(&e)), restore()))?;
    if register(&placed.exe, VERSION, menu) {
        return Ok(placed.keep());
    }
    let is_undone = match (placed.undo(), &placed.before) {
        // If the new program has to stay, its own entries fit better than those of the old one.
        (false, Before::Old(_)) => false,
        (is_undone, _) => restore() && is_undone,
    };
    Err(failure(tr("Windows에 등록하지 못했습니다. 보안 프로그램이 막고 있을 수 있습니다.", "Could not register with Windows. Security software may be blocking it.").into(), is_undone))
}

/// Installs `own` into the folder. Nothing is changed before all that is registered has been read, no matter whether that looks
/// like an installation: a part of it may be missing, and the program from before is there all the same. If it fails, only
/// what it has made itself goes away again.
fn install_program(own: &Path, folder: &Path, menu: bool, register: impl Fn(&Path, &str, bool) -> bool) -> Result<PathBuf, String> {
    let look = |at: &Path| is_present(at).map_err(|e| unseen(at, &e));
    // Whether there is a program is asked again when it is replaced. Here it matters that Windows can tell.
    look(&folder.join(EXE))?;
    let has_folder = look(folder)?;
    let before = registered()?;
    // Comes first, because a version before 2.0 that was just removed may still be clearing the folder. It stops when it sees this.
    registry::write_string(UNINSTALL, "InstallLocation", &folder.to_string_lossy());
    // All of them, even if one does not work.
    let restore = || before.iter().filter(|saved| !saved.put_back()).count() == 0;
    // Half an installation is worse than none.
    put_in_place(own, folder, menu, register, restore).inspect_err(|_| {
        if !has_folder {
            // Only when nothing is left in it.
            let _ = fs::remove_dir(folder);
        }
        explorer::refresh();
    })
}

fn unseen(at: &Path, error: &io::Error) -> String {
    let (at, reason) = (at.display(), os_message(error));
    trf!("설치할 곳에 무엇이 있는지 확인하지 못해서, 아무것도 바꾸지 않고 멈췄습니다. 잠시 뒤에 다시 해 보세요.\n{at}\n{reason}", "Could not find out what is in the place to install to, so nothing was changed. Try again in a moment.\n{at}\n{reason}")
}

/// An existing shortcut.
fn read_link(at: &Path) -> windows::core::Result<IShellLinkW> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.cast::<IPersistFile>()?.Load(&HSTRING::from(at.as_os_str()), STGM_READ)?;
        Ok(link)
    }
}

/// Whether a shortcut is the one to this program. Somebody else may have made another one with the same name.
fn leads_to(at: &Path, exe: &Path) -> bool {
    let mut target = [0u16; 1024];
    if !read_link(at).is_ok_and(|link| unsafe { link.GetPath(&mut target, std::ptr::null_mut(), 0) }.is_ok()) {
        return false;
    }
    let length = target.iter().position(|c| *c == 0).unwrap_or(target.len());
    let target = PathBuf::from(String::from_utf16_lossy(&target[..length]));
    is_same_file(&target, exe) || target.to_string_lossy().to_lowercase() == exe.to_string_lossy().to_lowercase()
}

/// Makes the shortcut, or brings the own one up to date. Everything else that has this name stays as it is, and so does
/// what the user has set in the own one.
fn write_link(at: &Path, exe: &Path) -> windows::core::Result<()> {
    unsafe {
        let link = if at.symlink_metadata().is_err() {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(exe.as_os_str()))?;
            link
        } else if leads_to(at, exe) {
            read_link(at)?
        } else {
            return Ok(());
        };
        link.SetDescription(&HSTRING::from(DESCRIPTION.get()))?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(at.as_os_str()), true)
    }
}

/// Where the own shortcut is in a folder, or where it is to be made.
fn place_of_link(folder: &Path, exe: &Path) -> PathBuf {
    let own = [LINKS.0, LINKS.1].into_iter().map(|name| folder.join(name)).find(|at| leads_to(at, exe));
    own.unwrap_or_else(|| folder.join(LINKS.get()))
}

/// Takes away the own shortcut, and nothing else that has its name.
fn remove_link(at: &Path, exe: &Path) {
    if leads_to(at, exe) {
        let _ = fs::remove_file(at);
    }
}

/// Old versions that were still running when they were replaced, and new ones that have done their work.
pub fn clean_up_old() {
    std::thread::spawn(|| {
        update::clean_up();
        if portable::is_on() {
            return portable::clean_up();
        }
        let Some(folder) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) else { return };
        if !Places::find().is_some_and(|p| is_same_file(&p.program, &folder)) {
            return;
        }
        clear_aside(&folder);
    });
}

/// The number of a file that was moved out of the way while it was running, by an update or by [`set_aside`].
fn number_of(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(ASIDE).or_else(|| name.strip_prefix("DobongZip."))?;
    rest.strip_suffix(".old").filter(|number| is_unique_id(number))
}

/// Deletes such files if nobody uses them any more, and what Windows was asked to do about them.
fn clear_aside(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(number) = number_of(&name) else { continue };
        if fs::remove_file(entry.path()).is_ok() {
            registry::delete_value(RUN_ONCE, &cleanup_name(number));
        }
    }
}

// ---- for the dialogs ----

pub struct Installed {
    pub exe: PathBuf,
    pub version: String,
}

impl Installed {
    /// Whether it knows what this program would write into the menu of Explorer. Another one may have other entries, even if
    /// it calls itself the same version.
    pub fn is_alike(&self) -> bool {
        std::env::current_exe().is_ok_and(|own| self.is_like(&own))
    }

    /// The version counts as well: a window that was open during an update still has the path of the program that has
    /// taken its place.
    fn is_like(&self, own: &Path) -> bool {
        self.version == VERSION && (is_same_file(own, &self.exe) || has_same_contents(own, &self.exe))
    }
}

/// False if one of them cannot be read.
fn has_same_contents(a: &Path, b: &Path) -> bool {
    let size = |file: &Path| file.metadata().map(|m| m.len());
    matches!((size(a), size(b)), (Ok(a), Ok(b)) if a == b) && matches!((fs::read(a), fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

pub fn installed() -> Option<Installed> {
    find_installed().ok().flatten()
}

/// An error if nobody can tell. That there is none does not mean that nothing is left of one, see [`install_program`].
fn find_installed() -> Result<Option<Installed>, String> {
    let read = |name| match registry::find_string(UNINSTALL, name) {
        Found::Value(data) => Ok(Some(registry::text(&data))),
        Found::Missing => Ok(None),
        Found::Error => Err(unreadable(UNINSTALL)),
    };
    let (Some(folder), Some(version)) = (read("InstallLocation")?, read("DisplayVersion")?) else { return Ok(None) };
    let exe = PathBuf::from(folder).join(EXE);
    Ok(exe.is_file().then_some(Installed { exe, version }))
}

/// Whether this is the installed program and not a copy from somewhere else.
pub fn runs_installed() -> bool {
    matches!((std::env::current_exe(), installed()), (Ok(own), Some(there)) if is_same_file(&own, &there.exe))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Offer {
    Install,
    /// An older version is there.
    Update { from: String },
}

pub fn is_newer(version: &str, than: &str) -> bool {
    let numbers = |v: &str| v.split('.').map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    let (mut version, mut than) = (numbers(version), numbers(than));
    // "1.0" and "1.0.0" are the same.
    let length = version.len().max(than.len());
    version.resize(length, 0);
    than.resize(length, 0);
    version > than
}

/// What to suggest to someone who has just started the program.
pub fn offer() -> Option<Offer> {
    if portable::is_on() {
        return None;
    }
    match installed() {
        Some(there) => is_newer(VERSION, &there.version).then_some(Offer::Update { from: there.version }),
        None => registry::read_string(KEY, "SetupDeclined").is_none().then_some(Offer::Install),
    }
}

/// The user wants to use the program as it is and does not want to be asked again.
pub fn decline() {
    registry::write_string(KEY, "SetupDeclined", VERSION);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Wishes {
    /// Entries in Explorer's context menu.
    pub menu: bool,
    /// An icon on the desktop.
    pub desktop: bool,
}

impl Wishes {
    /// An update leaves everything as it is.
    pub fn current() -> Wishes {
        let fresh = installed().is_none();
        let has_link = |p: Places| p.desktop.is_some_and(|d| {
            let exe = p.program.join(EXE);
            leads_to(&place_of_link(&d, &exe), &exe)
        });
        let _com = ShellThread::new();
        let desktop = Places::find().is_some_and(has_link);
        Wishes { menu: fresh || has_menu(), desktop }
    }
}

pub fn has_menu() -> bool {
    registry::key_exists(r"Software\Classes\DobongZip.Menu.Archive")
}

/// Not for another program, see [`Installed::is_alike`].
pub fn set_menu(on: bool) {
    if let Ok(own) = std::env::current_exe() {
        set_menu_from(&own, on);
    }
}

fn set_menu_from(own: &Path, on: bool) {
    if let Some(there) = installed().filter(|there| there.is_like(own)) {
        write_menu(&there.exe, on);
        explorer::refresh();
    }
}

/// Writes down what Windows shows about the program in the language that it speaks now. Another program stays as it is until it
/// is updated.
pub fn translate() {
    if let Ok(own) = std::env::current_exe() {
        translate_from(&own);
    }
}

fn translate_from(own: &Path) {
    if let Some(there) = installed().filter(|there| there.is_like(own)) {
        register(&there.exe, &there.version, has_menu());
        explorer::refresh();
    }
}

/// Serializes installation and uninstallation across processes so an uninstall cannot delete a freshly placed exe.
fn take_setup_lock() -> Result<util::Exclusive, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    util::Exclusive::take("setup", || std::time::Instant::now() < deadline).ok_or_else(|| {
        tr("다른 설치 또는 제거 작업이 진행 중입니다. 잠시 뒤에 다시 시도하세요.", "Another installation or uninstallation is in progress. Please try again in a moment.").into()
    })
}

/// Installs this very program, or replaces an older version by it. Takes a moment.
pub fn install(wishes: Wishes) -> Result<PathBuf, String> {
    if portable::is_on() {
        return Err(portable::UNAVAILABLE.get().into());
    }
    let _lock = take_setup_lock()?;
    let _com = ShellThread::new();
    let places = Places::find().ok_or(tr("설치할 폴더를 찾지 못했습니다.", "The folder to install to was not found."))?;
    let own = std::env::current_exe().map_err(|e| os_message(&e))?;
    let exe = install_program(&own, &places.program, wishes.menu, register)?;
    // It may have been removed a moment ago. What is still in use there goes away as Windows was asked to.
    clear_aside(&places.temp);
    clear_aside(&places.program);
    // The installed program has no other files next to it.
    update::install_bundled_components();
    // Whoever removes it again one day may be asked again, too.
    registry::delete_value(KEY, "SetupDeclined");
    if let Some(folder) = &places.start_menu {
        let _ = write_link(&place_of_link(folder, &exe), &exe);
    }
    if let Some(folder) = &places.desktop {
        if wishes.desktop {
            let _ = write_link(&place_of_link(folder, &exe), &exe);
        }
    }
    explorer::refresh();
    Ok(exe)
}

/// Files that nobody needs without the program: copies of what is in it anyway, versions that were downloaded, and what
/// was downloaded to help with films or to write with. `everything` includes what has gone wrong so far.
fn clear_data(folder: &Path, everything: bool) {
    for part in ["engine", "update", "tools", "fonts"] {
        let _ = util::remove_tree(&folder.join(part));
    }
    if everything {
        let _ = util::remove_tree(folder);
    } else {
        // Only when nothing is left in it.
        let _ = fs::remove_dir(folder);
    }
}

/// Removes the program. `everything` includes settings, bookmarks and remembered passwords.
pub fn uninstall(everything: bool) -> Result<(), String> {
    // The one that is installed belongs to somebody else.
    if portable::is_on() {
        return Err(portable::UNAVAILABLE.get().into());
    }
    let _lock = take_setup_lock()?;
    let places = Places::find().ok_or(tr("설치한 폴더를 찾지 못했습니다.", "The installation folder was not found."))?;
    let exe = places.program.join(EXE);
    // It is still set if this has failed before.
    registry::FROZEN.store(false, Ordering::Relaxed);
    unregister(&exe);
    let com = ShellThread::new();
    for folder in [&places.start_menu, &places.desktop].into_iter().flatten() {
        remove_link(&folder.join(LINKS.0), &exe);
        remove_link(&folder.join(LINKS.1), &exe);
    }
    drop(com);
    explorer::refresh();
    // Writes to the registry, which nobody can do any more further below.
    let removed = remove_program(&places.program, &places.temp);
    if everything {
        registry::delete_tree(KEY);
    }
    clear_data(&util::app_data_dir(), everything);
    // The window still remembers its position when it is closed. That must not leave traces any more.
    registry::FROZEN.store(true, Ordering::Relaxed);
    removed
}

/// Deletes the program. What is still running cannot be deleted, not even by itself, but it can be moved. So it goes out of the way,
/// the folder is free at once, and Windows deletes the file when the user signs in the next time. Nothing of this program has to
/// run for that any more: a copy that waits and deletes is what virus scanners take for malware.
fn remove_program(folder: &Path, temp: &Path) -> Result<(), String> {
    if delete_program(folder) {
        return Ok(());
    }
    let folder_failure = |e: io::Error| {
        trf!("프로그램 파일을 모두 지우지 못했을 수 있습니다. 이 폴더를 열어 남은 도봉집 프로그램 파일이 있는지 확인하고 그 파일만 지워 주세요.\n{}\n{}", "Some program files may not have been deleted. Please open this folder, check for remaining DobongZip program files and delete only those.\n{}\n{}", folder.display(), os_message(&e))
    };
    let file_failure = |path: &Path, e: io::Error| {
        trf!("프로그램 파일을 지우지 못했습니다. 도봉집 창을 모두 닫은 뒤 이 파일을 직접 지워 주세요.\n{}\n{}", "A program file could not be deleted. Close all windows of DobongZip and delete this file yourself.\n{}\n{}", path.display(), os_message(&e))
    };
    // More than one if a window is still open from before an update. All of them first, because they may get another name in here.
    let entries: Vec<_> = fs::read_dir(folder).map_err(folder_failure)?.flatten().filter(is_part).collect();
    let moved: Vec<_> = entries.iter().map(|entry| set_aside(&entry.path(), folder, temp).map_err(|e| (entry.path(), e))).collect();
    // Never delete files again here — only remove the directory if it is now completely empty.
    let has_others = fs::read_dir(folder).ok().is_some_and(|list| list.flatten().any(|e| !is_part(&e)));
    let rest = if !has_others && fs::remove_dir(folder).is_err() && folder.exists() { Some(folder) } else { None };
    // Those that were moved are taken care of, no matter what happened to the others.
    let forgotten: Vec<_> = moved.iter().flatten().filter(|file| !clean_up_later(file, rest)).cloned().collect();
    let has_moved = !moved.is_empty();
    if let Some((path, e)) = moved.into_iter().find_map(Result::err) {
        return Err(file_failure(&path, e));
    }
    if let Some(file) = forgotten.first() {
        return Err(trf!("제거했지만, 아직 쓰고 있는 파일 하나가 남았습니다. 도봉집 창을 모두 닫은 뒤 직접 지워 주세요.\n{}", "Uninstalled, but one file is still in use. Close all windows of DobongZip and delete it yourself.\n{}", file.display()));
    }
    // Everything is gone, and only the empty folder is held by somebody.
    if rest.is_none() || has_moved { Ok(()) } else { patiently(|| fs::remove_dir(folder)).map_err(folder_failure) }
}

/// Moves a file that is in use out of the folder of the program, or at least gives it another name there. Returns where it is.
/// It is never copied, and no other file will ever have this name, so that it can be deleted later without looking.
fn set_aside(file: &Path, folder: &Path, temp: &Path) -> io::Result<PathBuf> {
    let number = unique_id();
    let move_to = |target: PathBuf| patiently_if(is_blocked, || fs::rename(file, &target)).map(|()| target);
    // Does not work if somebody has put one of the two folders on another drive.
    move_to(temp.join(format!("{ASIDE}{number}.old"))).or_else(|_| move_to(folder.join(format!("DobongZip.{number}.old"))))
}

/// What the entry for a file is called.
fn cleanup_name(number: &str) -> String {
    format!("DobongZipCleanup-{number}")
}

/// Has Windows delete a file that was set aside when the user signs in the next time, and the folder with it if that is empty then.
fn clean_up_later(file: &Path, folder: Option<&Path>) -> bool {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let command = shell::known_folder(&FOLDERID_System).and_then(|system| cleanup_command(&system, file, folder));
    number_of(&name).zip(command).is_some_and(|(number, command)| registry::write_string(RUN_ONCE, &cleanup_name(number), &command))
}

/// Deletes this very file and nothing else. `rmdir` without a switch leaves a folder alone that has anything in it, such as the
/// program that was installed again. None if the command prompt could take the path for something else, or if it is too long.
fn cleanup_command(system: &Path, file: &Path, folder: Option<&Path>) -> Option<String> {
    /// Windows does not run longer ones.
    const LONGEST: usize = 260;
    let (system, file) = (system.to_str()?, file.to_str()?);
    let folder = match folder {
        Some(folder) => Some(folder.to_str()?),
        None => None,
    };
    let is_safe = |text: &str| !text.contains(['%', '"', '\r', '\n']);
    if !is_safe(system) || !is_safe(file) || folder.is_some_and(|f| !is_safe(f)) {
        return None;
    }
    let mut command = format!(r#""{system}\cmd.exe" /d /v:off /c del /q "{file}""#);
    if let Some(folder) = folder {
        command += &format!(r#" & rmdir "{folder}""#);
    }
    (command.encode_utf16().count() <= LONGEST).then_some(command)
}

/// Deletes the program and the folder it was in. Files that do not belong to it stay there. True if there is nothing
/// left to do.
fn delete_program(folder: &Path) -> bool {
    let Ok(entries) = fs::read_dir(folder) else { return !folder.exists() };
    let (mut is_gone, mut has_others) = (true, false);
    for entry in entries.flatten() {
        if is_part(&entry) {
            is_gone &= fs::remove_file(entry.path()).is_ok();
        } else {
            has_others = true;
        }
    }
    fs::remove_dir(folder).is_ok() || is_gone && has_others
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::registry::tests::{refuse, refuse_nothing, Deed};
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Mutex;
    use windows::core::PWSTR;
    use windows::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READONLY, SEC_IMAGE};
    use windows::Win32::System::Registry::*;

    thread_local! {
        /// How many more times [`is_present`] works before Windows does not answer once.
        static BLIND_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub fn may_look() -> io::Result<()> {
        let left = BLIND_AFTER.take();
        BLIND_AFTER.set(left.and_then(|left| left.checked_sub(1)));
        if left == Some(0) { Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.0 as i32)) } else { Ok(()) }
    }

    fn temp(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("dz-setup-{name}-{}", unique_id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// Everything below a key: names of values with their contents.
    unsafe fn dump(key: HKEY, path: &str, into: &mut BTreeMap<String, Vec<u8>>) {
        into.insert(format!("{path}\\"), Vec::new());
        for i in 0.. {
            let (mut name, mut length) = ([0u16; 512], 512);
            let (mut data, mut size) = (vec![0u8; 4096], 4096);
            if RegEnumValueW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut length, None, None, Some(data.as_mut_ptr()), Some(&mut size)).is_err() {
                break;
            }
            data.truncate(size as usize);
            into.insert(format!("{path}\\@{}", String::from_utf16_lossy(&name[..length as usize])), data);
        }
        for i in 0.. {
            let (mut name, mut length) = ([0u16; 512], 512);
            if RegEnumKeyExW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None).is_err() {
                break;
            }
            let name = String::from_utf16_lossy(&name[..length as usize]);
            let mut child = HKEY::default();
            assert!(RegOpenKeyExW(key, &HSTRING::from(&name), None, KEY_READ, &mut child).is_ok());
            dump(child, &format!("{path}\\{name}"), into);
            let _ = RegCloseKey(child);
        }
    }

    /// Names of the keys right below one, in the order in which Windows goes through them.
    fn children(key: &str) -> Vec<String> {
        let mut names = Vec::new();
        unsafe {
            let mut handle = HKEY::default();
            assert!(RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(key), None, KEY_READ, &mut handle).is_ok(), "{key}");
            for i in 0.. {
                let (mut name, mut length) = ([0u16; 512], 512);
                if RegEnumKeyExW(handle, i, Some(PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None).is_err() {
                    break;
                }
                names.push(String::from_utf16_lossy(&name[..length as usize]));
            }
            let _ = RegCloseKey(handle);
        }
        names
    }

    /// Runs with a registry of its own in a file. The real one is not touched.
    pub fn with_own_registry(work: impl FnOnce(&dyn Fn() -> BTreeMap<String, Vec<u8>>)) {
        // It is the one of the whole process, so only one test at a time can have it.
        static ALONE: Mutex<()> = Mutex::new(());
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let folder = temp("registry");
        unsafe {
            let mut hive = HKEY::default();
            assert!(RegLoadAppKeyW(&HSTRING::from(folder.join("hive").as_os_str()), &mut hive, KEY_ALL_ACCESS.0, REG_PROCESS_APPKEY, None).is_ok());
            assert!(RegOverridePredefKey(HKEY_CURRENT_USER, Some(hive)).is_ok());
            // Windows keeps something there in every real account.
            let is_own = !registry::key_exists(r"Software\Microsoft\Windows");
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert!(is_own);
                work(&|| {
                    let mut all = BTreeMap::new();
                    dump(hive, "", &mut all);
                    // Other tests play films or make shortcuts at the same time, and what Windows does that with writes down settings of
                    // its own.
                    let is_own = |rest: &str| rest.is_empty() || rest.starts_with(r"Windows\") && !rest.starts_with(r"Windows\CurrentVersion\Internet Settings\");
                    let is_foreign = |path: &str| path.strip_prefix(r"\Software\Microsoft\").is_some_and(|rest| !is_own(rest));
                    all.retain(|path, _| !is_foreign(path));
                    all
                });
            }));
            let _ = RegOverridePredefKey(HKEY_CURRENT_USER, None);
            let _ = RegCloseKey(hive);
            let _ = fs::remove_dir_all(folder);
            if let Err(e) = result {
                std::panic::resume_unwind(e);
            }
        }
    }

    #[test]
    fn removing_leaves_no_trace() {
        let folder = temp("program");
        let exe = folder.join(EXE);
        fs::write(&exe, vec![0; 5000]).unwrap();
        with_own_registry(|all| {
            // What other programs have written.
            registry::write_string(r"Software\Classes\.zip\OpenWithProgids", "Other.zip", "");
            registry::write_string(r"Software\Classes\.zip", "", "Other.zip");
            registry::write_string(r"Software\Classes\Directory\shell\other", "", "다른 것");
            registry::write_string(REGISTERED, "Other", "x");
            registry::write_string(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Other", "DisplayName", "Other");
            registry::write_u32(KEY, "Theme", 2);
            let before = all();
            assert_eq!(before.len(), 21, "{before:#?}");

            assert!(installed().is_none() && !has_menu());
            assert_eq!(offer(), Some(Offer::Install));
            assert!(register(&exe, VERSION, true));
            let there = installed().unwrap();
            assert!(there.exe == exe && there.version == VERSION && has_menu() && offer().is_none());
            assert_eq!(registry::read_string(r"Software\Classes\DobongZip.gz", "").unwrap(), "GZ 압축파일");
            assert_eq!(registry::read_string(r"Software\Classes\DobongZip.cbz", "").unwrap(), "CBZ 만화책");
            assert_eq!(registry::read_string(r"Software\Classes\DobongZip.epub", "").unwrap(), "EPUB 전자책");
            assert_eq!(registry::read_string(r"Software\Classes\DobongZip.epub\DefaultIcon", "").unwrap(), format!("{},-10", exe.display()));
            assert_eq!(registry::read_string(r"Software\Classes\DobongZip.txt", "").unwrap(), "TXT 문서");
            assert!(registry::read_string(r"Software\Classes\.pdf\OpenWithProgids", "DobongZip.pdf").is_some());
            assert_eq!(registry::read_string(r"Software\Classes\DobongZip.gz\DefaultIcon", "").unwrap(), format!("{},-5", exe.display()));
            assert_eq!(registry::read_string(r"Software\Classes\.zip", "").unwrap(), "Other.zip");
            assert_eq!(registry::read_u32(UNINSTALL, "EstimatedSize"), Some(4));

            // An update that failed: the version from before is known again, with the menu as it was.
            let as_new = all();
            assert!(register(&exe, "0.9", false) && !has_menu());
            assert_eq!((installed().unwrap().version.as_str(), offer()), ("0.9", Some(Offer::Update { from: "0.9".into() })));
            assert!(register(&exe, VERSION, true));
            assert_eq!(all(), as_new);

            // Off and on again.
            let with_menu = all();
            assert!(write_menu(&exe, false) && !has_menu());
            assert!(write_menu(&exe, true));
            assert_eq!(all(), with_menu);

            unregister(&exe);
            assert_eq!(all(), before);
            // Nothing is running, so nothing is left to do later either.
            remove_program(&folder, Path::new(r"C:\없는 폴더")).unwrap();
            assert!(!folder.exists() && all() == before);
            decline();
            assert_eq!(offer(), None);
        });
    }

    /// Archives used to have entries of their own next to the submenu.
    #[test]
    fn former_entries_go_with_an_update() {
        let folder = temp("former");
        let exe = folder.join(EXE);
        fs::write(&exe, "").unwrap();
        with_own_registry(|all| {
            let shell = |extension: &str| format!(r"Software\Classes\SystemFileAssociations\.{extension}\shell");
            // What other programs have written. The upper two levels stay in any case.
            registry::write_string(&format!(r"{}\Other.Extract", shell("zip")), "MUIVerb", "다른 것");
            registry::write_string(REGISTERED, "Other", "x");
            registry::write_string(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Other", "DisplayName", "Other");
            let before = all();
            assert!(register(&exe, VERSION, true));
            let fresh = all();
            let write_former = || {
                for extension in ["zip", "7z", "rar", "001"] {
                    for (name, command) in [("Extract", "x"), ("ExtractDelete", "x --delete"), ("ExtractTo", "xto")] {
                        let key = format!(r"{}\DobongZip.{name}", shell(extension));
                        for value in ["MUIVerb", "Icon", "MultiSelectModel"] {
                            registry::write_string(&key, value, "x");
                        }
                        registry::write_string(&format!(r"{key}\command"), "", &format!("\"{}\" {command} \"%1\"", exe.display()));
                        registry::write_string(&format!(r"{key}\command"), "DelegateExecute", "x");
                    }
                }
            };

            // An update that keeps the menu.
            write_former();
            assert_eq!(children(&shell("7z")), ["DobongZip.Extract", "DobongZip.ExtractDelete", "DobongZip.ExtractTo", "DobongZip.Menu"]);
            assert!(register(&exe, VERSION, true));
            assert_eq!(all(), fresh);
            assert_eq!(children(&shell("7z")), ["DobongZip.Menu"]);
            assert_eq!(children(&shell("epub")), ["DobongZip.Menu"]);
            assert_eq!(children(&shell("zip")), ["DobongZip.Menu", "Other.Extract"]);
            // Explorer shows them in this order.
            assert_eq!(
                children(r"Software\Classes\DobongZip.Menu.Archive\shell"),
                ["0aExtract", "0bExtractTo", "0cExtractDelete", "1Open", "2Look", "3Compress", "4Zip", "5Test"].map(|name| format!("DobongZip.{name}"))
            );

            // An update without the menu.
            write_former();
            assert!(register(&exe, VERSION, false) && !has_menu());
            assert_eq!(children(&shell("zip")), ["Other.Extract"]);
            assert!(!registry::key_exists(&shell("7z")));

            // The switch in the settings, and removing the program.
            write_former();
            assert!(write_menu(&exe, true));
            assert_eq!(all(), fresh);
            write_former();
            unregister(&exe);
            assert_eq!(all(), before);
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// What 1.9.0 has written, with two entries next to the submenu. The number is one that this program never has.
    fn write_former(exe: &Path) {
        assert!(register(exe, "0.9", true));
        for name in ["0aExtract", "0bExtractTo", "0cExtractDelete"] {
            registry::delete_tree(&format!(r"Software\Classes\DobongZip.Menu.Archive\shell\DobongZip.{name}"));
        }
        for (extension, _) in explorer::archive_extensions().filter(|(_, family)| family.key != "book") {
            for (name, command) in [("Extract", "x"), ("ExtractDelete", "x --delete")] {
                let key = format!(r"Software\Classes\SystemFileAssociations\.{extension}\shell\DobongZip.{name}");
                for value in ["MUIVerb", "Icon", "MultiSelectModel"] {
                    registry::write_string(&key, value, "x");
                }
                registry::write_string(&format!(r"{key}\command"), "", &format!("\"{}\" {command} \"%1\"", exe.display()));
                registry::write_string(&format!(r"{key}\command"), "DelegateExecute", "x");
            }
        }
    }

    /// The program that is installed does not know the entries of this one.
    #[test]
    fn another_version_keeps_its_own_menu() {
        let folder = temp("alike");
        let exe = folder.join(EXE);
        fs::write(&exe, "old").unwrap();
        with_own_registry(|all| {
            registry::write_string(REGISTERED, "Other", "x");
            registry::write_string(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Other", "DisplayName", "Other");
            registry::write_string(r"Software\Classes\Other", "", "x");
            let bare = all();
            write_former(&exe);
            let old = all();
            assert_eq!(children(r"Software\Classes\DobongZip.Menu.Archive\shell"), ["1Open", "2Look", "3Compress", "4Zip", "5Test"].map(|name| format!("DobongZip.{name}")));
            assert!(!installed().unwrap().is_alike());
            // The switch in the settings, off and on, and another language.
            set_menu(false);
            assert_eq!(all(), old);
            set_menu(true);
            translate();
            assert_eq!(all(), old);

            // An update that Windows did not want to know about, wherever it has stopped.
            let own = folder.join("new.exe");
            fs::write(&own, "new").unwrap();
            for stops in ["at once", "before the menu", "without the menu", "at the end"] {
                let saved = registered().unwrap();
                registry::write_string(UNINSTALL, "InstallLocation", r"C:\Somewhere else");
                let register = |exe: &Path, version: &str, _: bool| {
                    match stops {
                        "at once" => {}
                        "before the menu" => assert!(registration(exe, version).write()),
                        _ => assert!(register(exe, version, stops == "at the end")),
                    }
                    false
                };
                assert!(put_in_place(&own, &folder, true, register, || saved.iter().all(Saved::put_back)).is_err());
                assert_eq!(all(), old, "{stops}");
                assert_eq!(fs::read(&exe).unwrap(), b"old");
            }

            // One that works, and then the menu is up to this program.
            put_in_place(&own, &folder, true, register, || panic!()).unwrap();
            let fresh = all();
            assert!(!fresh.keys().any(|key| key.contains(r"\DobongZip.Extract")));
            set_menu_from(&own, false);
            assert!(!has_menu());
            set_menu_from(&own, true);
            translate_from(&own);
            assert_eq!(all(), fresh);

            // This one can also remove the older one without leaving anything behind.
            unregister(&exe);
            write_former(&exe);
            unregister(&exe);
            assert_eq!(all(), bare);
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// Its number says nothing about its menu: it may have been built from something else.
    #[test]
    fn another_program_of_the_same_version_keeps_its_own_menu() {
        let folder = temp("same-version");
        let (exe, copy, other) = (folder.join(EXE), folder.join("copy.exe"), folder.join("other.exe"));
        fs::write(&exe, "eins").unwrap();
        fs::write(&copy, "eins").unwrap();
        fs::write(&other, "zwei").unwrap();
        with_own_registry(|all| {
            assert!(register(&exe, VERSION, true));
            let fresh = all();
            // Entries that this program would write in another way.
            registry::delete_tree(r"Software\Classes\DobongZip.Menu.Archive\shell\DobongZip.0bExtractTo");
            registry::write_string(r"Software\Classes\DobongZip.zip", "", "In another language");
            let old = all();
            assert_ne!(old, fresh);
            let there = installed().unwrap();
            assert_eq!(there.version, VERSION);
            // The last one is the program that runs this test.
            assert!(!there.is_like(&other) && !there.is_like(&folder.join("none.exe")) && !there.is_alike());
            for own in [&other, &folder.join("none.exe")] {
                set_menu_from(own, false);
                set_menu_from(own, true);
                translate_from(own);
                assert_eq!(all(), old);
            }
            set_menu(false);
            translate();
            assert_eq!(all(), old);

            // What has been installed from the same file, and the installed program itself.
            for own in [&copy, &exe] {
                assert!(there.is_like(own));
                set_menu_from(own, false);
                assert!(!has_menu());
                set_menu_from(own, true);
                translate_from(own);
                assert_eq!(all(), fresh);
            }

            // Another version has been installed while a window was open.
            write_former(&exe);
            let old = all();
            assert!(!installed().unwrap().is_like(&exe));
            set_menu_from(&exe, false);
            translate_from(&exe);
            assert_eq!(all(), old);
        });
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn nothing_is_changed_unless_all_of_it_can_be_put_back() {
        let folder = temp("unreadable");
        let (home, own) = (folder.join("home"), folder.join("new.exe"));
        let exe = home.join(EXE);
        fs::create_dir(&home).unwrap();
        fs::write(&exe, "old").unwrap();
        fs::write(&own, "new").unwrap();
        with_own_registry(|all| {
            write_former(&exe);
            let old = all();
            let keys = [
                UNINSTALL,
                REGISTERED,
                r"Software\Classes\.zip\OpenWithProgids",
                r"Software\Classes\DobongZip.Menu.Archive",
                r"Software\Classes\DobongZip.Menu.Archive\shell",
                r"Software\Classes\DobongZip.Menu.Archive\shell\DobongZip.1Open\command",
                r"Software\Classes\SystemFileAssociations\.zip\shell\DobongZip.Extract",
            ];
            for key in keys {
                refuse(Deed::Read, key, 1);
                let error = install_program(&own, &home, true, |_: &Path, _: &str, _: bool| panic!("{key}")).unwrap_err();
                assert!(refuse_nothing() && key.starts_with(error.lines().last().unwrap()), "{key}: {error}");
                assert_eq!(all(), old, "{key}");
                assert_eq!((fs::read(&exe).unwrap(), fs::read_dir(&home).unwrap().count()), (b"old".to_vec(), 1), "{key}");
            }
            // It was only for a moment.
            assert_eq!(install_program(&own, &home, true, register).unwrap(), exe);
            assert_eq!((fs::read(&exe).unwrap(), installed().unwrap().version.as_str()), (b"new".to_vec(), VERSION));
        });
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_failed_registration_is_undone_or_says_so() {
        const COMMAND: &str = r"Software\Classes\DobongZip.Menu.Archive\shell\DobongZip.1Open\command";
        let folder = temp("rollback");
        let (home, own) = (folder.join("home"), folder.join("new.exe"));
        let exe = home.join(EXE);
        fs::create_dir(&home).unwrap();
        fs::write(&exe, "old").unwrap();
        fs::write(&own, "new").unwrap();
        with_own_registry(|all| {
            write_former(&exe);
            let old = all();
            let is_old_program = || fs::read(&exe).unwrap() == b"old" && fs::read_dir(&home).unwrap().count() == 1;
            // The menu is written even if something before it has failed.
            let keys = [
                APP_PATH,
                r"Software\Classes\.zip\OpenWithProgids",
                explorer::CLASS_KEY,
                r"Software\Classes\DobongZip.Menu.Archive\shell\DobongZip.0bExtractTo",
                COMMAND,
                r"Software\Classes\SystemFileAssociations\.zip\shell\DobongZip.Menu",
            ];
            for key in keys {
                refuse(Deed::Write, key, 1);
                let error = install_program(&own, &home, true, register).unwrap_err();
                assert!(refuse_nothing() && error.contains("등록") && !error.contains(NOT_UNDONE.get()), "{key}: {error}");
                assert_eq!(all(), old, "{key}");
                assert!(is_old_program(), "{key}");
            }

            // Whatever is in the way does not go away. All the rest is as it was.
            refuse(Deed::Write, COMMAND, usize::MAX);
            let error = install_program(&own, &home, true, register).unwrap_err();
            assert!(!refuse_nothing() && error.contains(NOT_UNDONE.get()), "{error}");
            let rest = |all: BTreeMap<String, Vec<u8>>| all.into_iter().filter(|(path, _)| !path.contains(COMMAND)).collect::<BTreeMap<_, _>>();
            let now = all();
            assert_ne!(now, old);
            assert_eq!(rest(now), rest(old));
            assert!(is_old_program());
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// Something has taken away a part of what is registered, or all of it, but not the program.
    #[test]
    fn half_an_installation_is_not_taken_for_none() {
        let folder = temp("incomplete");
        let (home, own) = (folder.join("home"), folder.join("new.exe"));
        let exe = home.join(EXE);
        fs::create_dir(&home).unwrap();
        fs::write(&own, "new").unwrap();
        with_own_registry(|all| {
            registry::write_string(REGISTERED, "Other", "x");
            for missing in ["DisplayVersion", "InstallLocation", "both", "all of the key", "everything"] {
                fs::write(&exe, "old").unwrap();
                write_former(&exe);
                match missing {
                    "both" => ["DisplayVersion", "InstallLocation"].iter().for_each(|name| registry::delete_value(UNINSTALL, name)),
                    "all of the key" => registry::delete_tree(UNINSTALL),
                    "everything" => unregister(&exe),
                    name => registry::delete_value(UNINSTALL, name),
                }
                let old = all();
                assert!(installed().is_none(), "{missing}");
                // The second one is the program that is there already. It has nothing to go back to.
                for own in [&own, &exe] {
                    refuse(Deed::Write, APP_PATH, 1);
                    let error = install_program(own, &home, true, register).unwrap_err();
                    assert!(refuse_nothing() && error.contains("등록") && !error.contains(NOT_UNDONE.get()), "{missing}: {error}");
                    assert_eq!((fs::read(&exe).unwrap(), fs::read_dir(&home).unwrap().count()), (b"old".to_vec(), 1), "{missing}");
                    assert_eq!(all(), old, "{missing}");
                }
                // Neither is there anything to lose if the new program cannot be read.
                assert!(install_program(&folder.join("none.exe"), &home, true, register).is_err());
                assert_eq!((fs::read(&exe).unwrap(), all()), (b"old".to_vec(), old), "{missing}");

                assert_eq!(install_program(&own, &home, true, register).unwrap(), exe);
                assert_eq!((fs::read(&exe).unwrap(), installed().unwrap().version.as_str()), (b"new".to_vec(), VERSION), "{missing}");
            }
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// The program is there, but Windows does not say so for a moment.
    #[test]
    fn a_program_that_cannot_be_seen_is_not_taken_for_none() {
        let folder = temp("unseen");
        let (home, own) = (folder.join("home"), folder.join("new.exe"));
        let exe = home.join(EXE);
        fs::create_dir(&home).unwrap();
        fs::write(&exe, "old").unwrap();
        fs::write(&own, "new").unwrap();
        with_own_registry(|all| {
            write_former(&exe);
            for is_whole in [true, false] {
                if !is_whole {
                    registry::delete_value(UNINSTALL, "DisplayVersion");
                }
                let old = all();
                // The program and its folder before anything is changed, and the program again right before it is replaced.
                for (looks, at) in [Some(&exe), Some(&home), None].into_iter().enumerate() {
                    BLIND_AFTER.set(Some(looks));
                    // Nothing may be written either, not even for a moment.
                    if at.is_some() {
                        refuse(Deed::Write, UNINSTALL, 1);
                    }
                    let error = install_program(&own, &home, true, |_: &Path, _: &str, _: bool| panic!("{looks}")).unwrap_err();
                    assert_eq!((BLIND_AFTER.take(), refuse_nothing()), (None, at.is_none()), "{looks}");
                    assert!(at.is_none_or(|at| error.contains("아무것도 바꾸지 않고") && error.contains(&at.display().to_string())), "{error}");
                    assert!(!error.contains(NOT_UNDONE.get()), "{error}");
                    assert_eq!(all(), old, "{looks}");
                    assert_eq!((fs::read(&exe).unwrap(), fs::read_dir(&home).unwrap().count()), (b"old".to_vec(), 1), "{looks}");
                }
            }
            assert_eq!(install_program(&own, &home, true, register).unwrap(), exe);
            assert_eq!((fs::read(&exe).unwrap(), installed().unwrap().version.as_str()), (b"new".to_vec(), VERSION));
        });
        assert!(is_present(&exe).unwrap() && !is_present(&folder.join("none")).unwrap() && !is_present(&folder.join("none").join(EXE)).unwrap());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_first_installation_that_fails_takes_only_itself_away() {
        let folder = temp("first");
        let (home, own) = (folder.join("home"), folder.join("new.exe"));
        fs::write(&own, "new").unwrap();
        with_own_registry(|all| {
            registry::write_string(REGISTERED, "Other", "x");
            registry::write_string(r"Software\Classes\.zip\OpenWithProgids", "Other.zip", "");
            registry::write_string(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Other", "DisplayName", "Other");
            let bare = all();
            let fail = || {
                for own in [&own, &folder.join("none.exe")] {
                    let register = |exe: &Path, version: &str, menu: bool| {
                        assert!(register(exe, version, menu));
                        false
                    };
                    let error = install_program(own, &home, true, register).unwrap_err();
                    assert!(!error.contains(NOT_UNDONE.get()), "{error}");
                    assert_eq!(all(), bare);
                }
            };
            fail();
            assert!(!home.exists());
            // A folder that was there stays, and so does what is in it.
            fs::create_dir(&home).unwrap();
            fail();
            assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
            for name in ["DobongZip.1.old", "내 파일.txt"] {
                fs::write(home.join(name), name).unwrap();
            }
            fail();
            let left: Vec<_> = fs::read_dir(&home).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(left, ["DobongZip.1.old", "내 파일.txt"]);
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// Like a program that is running: it can be moved, but not deleted. Nothing is started for that, because virus scanners do not
    /// like programs that come and go in the temporary folder.
    struct Running(MEMORY_MAPPED_VIEW_ADDRESS);

    impl Running {
        /// Writes the file as well. It is a library of Windows, because only something that could run is held like that.
        fn new(file: &Path) -> Running {
            fs::write(file, fs::read(shell::known_folder(&FOLDERID_System).unwrap().join("version.dll")).unwrap()).unwrap();
            let file = OpenOptions::new().read(true).share_mode(5).open(file).unwrap();
            unsafe {
                let mapping = CreateFileMappingW(HANDLE(file.as_raw_handle()), None, PAGE_READONLY | SEC_IMAGE, 0, 0, None).unwrap();
                let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0);
                let _ = CloseHandle(mapping);
                assert!(!view.Value.is_null());
                Running(view)
            }
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = unsafe { UnmapViewOfFile(self.0) };
        }
    }

    fn names(folder: &Path) -> Vec<String> {
        fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }

    /// The folders of the program and for temporary files, both in one of its own.
    fn homes(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let folder = temp(name);
        let (home, aside) = (folder.join("Programs").join("DobongZip"), folder.join("Temp"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&aside).unwrap();
        (folder, home, aside)
    }

    /// What Windows was asked to do, by the name of the entry.
    fn asked(all: BTreeMap<String, Vec<u8>>) -> Vec<(String, String)> {
        let start = format!(r"\{RUN_ONCE}\@");
        all.into_iter().filter_map(|(path, data)| Some((path.strip_prefix(&start)?.to_string(), registry::text(&data)))).collect()
    }

    fn cmd() -> String {
        shell::known_folder(&FOLDERID_System).unwrap().join("cmd.exe").display().to_string()
    }

    #[test]
    fn a_running_program_makes_way_at_once() {
        let (folder, home, aside) = homes("running");
        let exe = home.join(EXE);
        fs::write(home.join(format!("DobongZip.{}.new", unique_id())), "").unwrap();
        with_own_registry(|all| {
            // Of another program.
            registry::write_string(RUN_ONCE, "Other", "x");
            let before = all();
            let running = Running::new(&exe);
            assert!(fs::remove_file(&exe).is_err(), "that is not like a running program");
            remove_program(&home, &aside).unwrap();
            assert!(!home.exists() && home.parent().unwrap().exists());
            let [name] = &names(&aside)[..] else { panic!() };
            let number = name.strip_prefix("~dz-uninstall-").unwrap().strip_suffix(".old").unwrap();
            assert!(is_unique_id(number));
            let command = format!(r#""{}" /d /v:off /c del /q "{}""#, cmd(), aside.join(name).display());
            assert_eq!(asked(all()), [(format!("DobongZipCleanup-{number}"), command), ("Other".into(), "x".into())]);

            // Installed again before the user has signed in again, first with the window still open.
            let own = folder.join("new.exe");
            fs::write(&own, "new").unwrap();
            assert_eq!(install_program(&own, &home, true, |_, _, _| true).unwrap(), exe);
            registry::delete_tree(UNINSTALL);
            clear_aside(&aside);
            assert_eq!((names(&aside).len(), asked(all()).len()), (1, 2));
            drop(running);
            // What others have there stays.
            let theirs = ["~dz-uninstall-1.old", "~dz-uninstall-mine.old", "notes.old"];
            theirs.iter().for_each(|name| fs::write(aside.join(name), "").unwrap());
            clear_aside(&aside);
            clear_aside(&home);
            assert_eq!(names(&aside), ["notes.old", "~dz-uninstall-1.old", "~dz-uninstall-mine.old"]);
            assert_eq!(asked(all()), asked(before));
            assert_eq!((fs::read(&exe).unwrap(), names(&home)), (b"new".to_vec(), vec![EXE.to_string()]));
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// One window is from before an update, and somebody has put something of their own next to the program.
    #[test]
    fn files_of_others_stay_when_running_programs_make_way() {
        let (folder, home, aside) = homes("others");
        let files = [EXE.to_string(), format!("DobongZip.{}.old", unique_id())].map(|name| home.join(name));
        fs::create_dir(home.join("내 폴더")).unwrap();
        for name in ["내 파일.txt", "DobongZip.txt", r"내 폴더\DobongZip.exe"] {
            fs::write(home.join(name), name).unwrap();
        }
        with_own_registry(|all| {
            let running = files.each_ref().map(|file| Running::new(file));
            remove_program(&home, &aside).unwrap();
            assert_eq!(names(&home), ["DobongZip.txt", "내 파일.txt", "내 폴더"]);
            assert!(home.join(r"내 폴더\DobongZip.exe").exists());
            let asked = asked(all());
            assert_eq!((asked.len(), names(&aside).len()), (2, 2));
            // Each of them has an entry, and none of them says anything about the folder.
            for name in names(&aside) {
                let end = format!(r#" del /q "{}""#, aside.join(name).display());
                assert_eq!(asked.iter().filter(|(_, command)| command.ends_with(&end)).count(), 1, "{asked:?}");
            }
            drop(running);
        });
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_program_that_cannot_leave_its_folder_gets_another_name() {
        // The command has both paths in it, and those of a test are longer than the real ones.
        let home = std::env::temp_dir().join(format!("dz-{}", unique_id()));
        fs::create_dir(&home).unwrap();
        let exe = home.join(EXE);
        with_own_registry(|all| {
            let running = Running::new(&exe);
            // Moving to another drive fails right away as well.
            remove_program(&home, &home.join("none")).unwrap();
            let [name] = &names(&home)[..] else { panic!() };
            let number = number_of(name).unwrap().to_string();
            assert!(is_leftover(name) && name != EXE);
            let command = format!(r#""{}" /d /v:off /c del /q "{}" & rmdir "{}""#, cmd(), home.join(name).display(), home.display());
            assert_eq!(asked(all()), [(cleanup_name(&number), command)]);

            // The one that is installed again is another file.
            drop(running);
            fs::write(&exe, "new").unwrap();
            clear_aside(&home);
            assert_eq!((names(&home), asked(all())), (vec![EXE.to_string()], Vec::new()));
        });
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn whoever_cannot_remove_the_program_says_so() {
        let (folder, home, aside) = homes("stuck");
        let exe = home.join(EXE);
        fs::write(&exe, "running").unwrap();
        with_own_registry(|all| {
            // Somebody does not even let it be moved. Then nothing may be planned, because the name is that of the next installation.
            let held = OpenOptions::new().read(true).share_mode(1).open(&exe).unwrap();
            let error = remove_program(&home, &aside).unwrap_err();
            assert!(error.contains(&exe.display().to_string()), "{error}");
            assert!(exe.exists() && names(&aside).is_empty() && asked(all()).is_empty());
            drop(held);

            // The program is gone, but Windows does not want to know about the rest.
            let running = Running::new(&exe);
            refuse(Deed::Write, RUN_ONCE, 1);
            let error = remove_program(&home, &aside).unwrap_err();
            assert!(refuse_nothing() && !home.exists());
            assert!(error.ends_with(&aside.join(&names(&aside)[0]).display().to_string()), "{error}");
            drop(running);
        });
        fs::remove_dir_all(folder).unwrap();
    }

    /// Looks at the command only.
    #[test]
    fn only_one_file_is_deleted_later() {
        let system = Path::new(r"C:\Windows\System32");
        let command = |file: &str, folder: Option<&str>| cleanup_command(system, Path::new(file), folder.map(Path::new));
        assert_eq!(command(r"C:\가 & 나\a.old", None).unwrap(), r#""C:\Windows\System32\cmd.exe" /d /v:off /c del /q "C:\가 & 나\a.old""#);
        assert_eq!(command(r"C:\b\a.old", Some(r"C:\b")).unwrap(), r#""C:\Windows\System32\cmd.exe" /d /v:off /c del /q "C:\b\a.old" & rmdir "C:\b""#);
        // The command prompt would put something else there.
        assert_eq!((command(r"C:\%TEMP%\a.old", None), command(r"C:\a.old", Some(r"C:\%TEMP%"))), (None, None));
        assert_eq!((command("C:\\a\"b.old", None), command("C:\\a\nb.old", None)), (None, None));
        // Longer ones are not run.
        let longest = 260 - command("", None).unwrap().len();
        assert!(command(&"가".repeat(longest), None).is_some() && command(&"가".repeat(longest + 1), None).is_none());
        // The longest name that an account can have.
        let local = format!(r"C:\Users\{}\AppData\Local", "a".repeat(20));
        let (number, home) = (format!("ffffffff-{}-ff", "f".repeat(16)), format!(r"{local}\Programs\DobongZip"));
        assert!(command(&format!(r"{local}\Temp\{ASIDE}{number}.old"), Some(&home)).is_some());
        assert!(command(&format!(r"{home}\DobongZip.{number}.old"), Some(&home)).is_some());

        assert_eq!(number_of(&format!("{ASIDE}{number}.old")), Some(number.as_str()));
        assert_eq!(number_of(&format!("DobongZip.{number}.old")), Some(number.as_str()));
        for name in [EXE, "DobongZip.old", "DobongZip.1.old", "DobongZip.notes.old", "~dz-uninstall-.old", "~dz-uninstall-1.old", &format!("{ASIDE}{number}.exe"), &format!("{number}.old")] {
            assert_eq!(number_of(name), None, "{name}");
        }
    }

    /// B1 & H2 regression: user files/folders with lookalike names are never touched, and concurrent setup operations serialize.
    #[test]
    fn user_lookalikes_stay_and_setup_lock_serializes() {
        let (folder, home, aside) = homes("lookalikes");
        let exe = home.join(EXE);
        let user_file = home.join("DobongZip.notes.old");
        let user_dir = home.join("DobongZip.backup.old");
        let id_dir = home.join(format!("DobongZip.{}.old", unique_id()));
        fs::write(&user_file, "my notes").unwrap();
        fs::create_dir(&user_dir).unwrap();
        fs::write(user_dir.join("사진.jpg"), "photo-bytes").unwrap();
        fs::create_dir(&id_dir).unwrap();
        fs::write(id_dir.join("keep.txt"), "keep-bytes").unwrap();
        with_own_registry(|all| {
            let running = Running::new(&exe);
            remove_program(&home, &aside).unwrap();
            // All user lookalike files & folders remain intact in place.
            assert_eq!(fs::read(&user_file).unwrap(), b"my notes");
            assert_eq!(fs::read(user_dir.join("사진.jpg")).unwrap(), b"photo-bytes");
            assert_eq!(fs::read(id_dir.join("keep.txt")).unwrap(), b"keep-bytes");
            // Only the running program exe was moved and scheduled for deletion.
            assert_eq!((names(&aside).len(), asked(all()).len()), (1, 1));
            assert!(!asked(all())[0].1.contains("rmdir"));
            drop(running);
        });

        // H2: Exclusive setup lock serializes concurrent operations.
        let lock = take_setup_lock().unwrap();
        let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_bg = entered.clone();
        let thread = std::thread::spawn(move || {
            let _second = take_setup_lock().unwrap();
            entered_bg.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(120));
        assert!(!entered.load(Ordering::SeqCst), "second setup entered while first still held the lock");
        drop(lock);
        thread.join().unwrap();
        assert!(entered.load(Ordering::SeqCst));
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn new_programs_may_be_blocked_for_a_moment() {
        let error = |e: windows::Win32::Foundation::WIN32_ERROR| io::Error::from_raw_os_error(e.0 as i32);
        let tries = Cell::new(0);
        let result = patiently_if(is_blocked, || {
            tries.set(tries.get() + 1);
            match tries.get() {
                1 => Err(error(ERROR_SHARING_VIOLATION)),
                2 => Err(error(ERROR_ACCESS_DENIED)),
                n => Ok(n),
            }
        });
        assert_eq!((result.unwrap(), tries.get()), (3, 3));

        // There is no point in waiting for what does not exist.
        tries.set(0);
        let result = patiently_if(is_blocked, || -> io::Result<()> {
            tries.set(tries.get() + 1);
            Err(io::ErrorKind::NotFound.into())
        });
        assert_eq!((result.unwrap_err().kind(), tries.get()), (io::ErrorKind::NotFound, 1));
        let folder = temp("launch");
        let began = std::time::Instant::now();
        assert_eq!(launch(&folder.join("none.exe"), "").unwrap_err().kind(), io::ErrorKind::NotFound);
        // Somebody who waits needs more than three seconds until giving up.
        assert!(began.elapsed() < Duration::from_secs(3));
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn a_failed_update_leaves_the_old_version() {
        use std::cell::RefCell;
        let folder = temp("undo");
        let (first, second) = (folder.join("v1"), folder.join("v2"));
        fs::write(&first, "eins").unwrap();
        fs::write(&second, "zwei").unwrap();
        let home = folder.join("home");
        let names = || fs::read_dir(&home).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        let told = RefCell::new(Vec::new());
        let register = |works: bool| {
            let (told, home) = (&told, &home);
            move |exe: &Path, version: &str, menu: bool| {
                // The other version is kept until this has worked.
                let olds = fs::read_dir(home).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".old")).count();
                told.borrow_mut().push((fs::read_to_string(exe).unwrap(), version.to_string(), menu, olds));
                works
            }
        };
        let restored = std::cell::Cell::new(0);
        let restore = || {
            restored.set(restored.get() + 1);
            true
        };
        let target = put_in_place(&first, &home, true, register(true), restore).unwrap();
        assert_eq!(told.take(), [("eins".to_string(), VERSION.to_string(), true, 0)]);


        // Windows opens running programs like this.
        let running = OpenOptions::new().read(true).share_mode(5).open(&target).unwrap();
        assert_eq!(restored.get(), 0);
        let is_back = || {
            assert_eq!(fs::read(&target).unwrap(), b"eins");
            restore()
        };
        assert!(put_in_place(&second, &home, true, register(false), is_back).unwrap_err().contains("등록"));
        assert_eq!((told.take(), restored.get()), (vec![("zwei".to_string(), VERSION.to_string(), true, 1)], 1));
        assert_eq!((fs::read(&target).unwrap(), names()), (b"eins".to_vec(), vec![EXE.to_string()]));
        drop(running);

        // Without a program there is nothing to register.
        assert!(put_in_place(&folder.join("none"), &home, true, register(true), restore).is_err());
        assert_eq!((fs::read(&target).unwrap(), told.take().len(), restored.get()), (b"eins".to_vec(), 0, 2));

        put_in_place(&second, &home, true, register(true), restore).unwrap();
        assert_eq!((fs::read(&target).unwrap(), names()), (b"zwei".to_vec(), vec![EXE.to_string()]));
        assert_eq!((told.take().len(), restored.get()), (1, 2));
        // If the program that is being installed is the installed one, only its entries can be put back.
        assert!(put_in_place(&target, &home, true, register(false), restore).is_err());
        assert_eq!((fs::read(&target).unwrap(), told.take().len(), restored.get()), (b"zwei".to_vec(), 1, 3));

        // Whoever could not put everything back says so, no matter what has gone wrong before.
        for own in [&first, &folder.join("none")] {
            assert!(put_in_place(own, &home, true, register(false), || false).unwrap_err().ends_with(NOT_UNDONE.get()));
            assert_eq!((fs::read(&target).unwrap(), names()), (b"zwei".to_vec(), vec![EXE.to_string()]));
        }
        fs::remove_dir_all(folder).unwrap();
    }

    /// In a folder of its own. The start menu and the desktop are not touched.
    #[test]
    fn only_the_own_shortcut_is_changed_or_removed() {
        let _com = ShellThread::new();
        let folder = temp("link");
        let (exe, other) = (folder.join(EXE), folder.join("Other.exe"));
        fs::write(&exe, "eins").unwrap();
        fs::write(&other, "zwei").unwrap();
        let at = place_of_link(&folder, &exe);
        assert_eq!(at, folder.join(LINKS.0));
        let description = || {
            let mut text = [0u16; 256];
            unsafe { read_link(&at).unwrap().GetDescription(&mut text) }.unwrap();
            String::from_utf16_lossy(&text).trim_end_matches('\0').to_string()
        };
        assert!(!leads_to(&at, &exe));
        write_link(&at, &exe).unwrap();
        assert!(leads_to(&at, &exe) && !leads_to(&at, &other));
        assert_eq!(description(), DESCRIPTION.get());
        remove_link(&at, &other);
        assert!(at.exists());

        // Whoever changes the language does not get a second one.
        let named_before = folder.join(LINKS.1);
        fs::rename(&at, &named_before).unwrap();
        assert_eq!(place_of_link(&folder, &exe), named_before);
        fs::rename(&named_before, &at).unwrap();

        // An update keeps what the user has added.
        unsafe {
            let link = read_link(&at).unwrap();
            link.SetArguments(&HSTRING::from("--settings")).unwrap();
            link.SetDescription(&HSTRING::from("old")).unwrap();
            link.cast::<IPersistFile>().unwrap().Save(&HSTRING::from(at.as_os_str()), true).unwrap();
        }
        write_link(&at, &exe).unwrap();
        let mut arguments = [0u16; 64];
        unsafe { read_link(&at).unwrap().GetArguments(&mut arguments) }.unwrap();
        assert_eq!((String::from_utf16_lossy(&arguments).trim_end_matches('\0'), description().as_str()), ("--settings", DESCRIPTION.get()));
        // Also when the program is gone already.
        fs::remove_file(&exe).unwrap();
        remove_link(&at, &exe);
        assert!(!at.exists());

        // What somebody else has put there stays, whether it is a shortcut or not.
        fs::write(&exe, "eins").unwrap();
        write_link(&at, &other).unwrap();
        let before = fs::read(&at).unwrap();
        for content in [before, b"no shortcut at all".to_vec()] {
            fs::write(&at, &content).unwrap();
            write_link(&at, &exe).unwrap();
            remove_link(&at, &exe);
            assert_eq!(fs::read(&at).unwrap(), content);
        }
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn downloads_go_with_the_program() {
        let folder = temp("data");
        let fill = |others: bool| {
            for name in ["engine/1/7z.dll", "update/DobongZip-9.9.9-1.exe", "tools/ffmpeg.exe", "fonts/x.ttf", "crash.log"].iter().take(if others { 5 } else { 4 }) {
                let file = folder.join(name);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, "").unwrap();
            }
        };
        fill(true);
        clear_data(&folder, false);
        let left: Vec<_> = fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["crash.log"]);
        clear_data(&folder, true);
        assert!(!folder.exists());
        fill(false);
        clear_data(&folder, false);
        assert!(!folder.exists());
        // Nothing to do.
        clear_data(&folder, true);
    }

    #[test]
    fn versions() {
        assert!(is_newer("1.10.0", "1.9.3") && is_newer("2.0.0", "1.9") && is_newer("1.0.1", "1.0"));
        assert!(!is_newer("1.0.0", "1.0.0") && !is_newer("0.9", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0") && !is_newer("1.0", "1.0.0") && !is_newer("1", "1.0.1") && is_newer("1.0.0.1", "1.0"));
    }

    #[test]
    fn programs_are_replaced_while_they_run() {
        let folder = temp("place");
        let (first, second) = (folder.join("v1"), folder.join("v2"));
        fs::write(&first, "eins").unwrap();
        fs::write(&second, "zwei").unwrap();
        let home = folder.join("Programs").join("DobongZip");
        let place = |own: &Path| place_program(own, &home).unwrap().keep();
        let target = place(&first);
        assert_eq!(fs::read(&target).unwrap(), b"eins");
        // Windows opens running programs like this.
        let running = OpenOptions::new().read(true).share_mode(5).open(&target).unwrap();
        assert_eq!(place(&second), target);
        assert_eq!(fs::read(&target).unwrap(), b"zwei");
        drop(running);
        // Installing the installed program changes nothing.
        assert_eq!(place(&target), target);

        // Nothing but the program is deleted.
        fs::write(home.join(format!("DobongZip.{}.old", unique_id())), "").unwrap();
        fs::write(home.join("내 파일.txt"), "").unwrap();
        assert!(delete_program(&home));
        let left: Vec<_> = fs::read_dir(&home).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["내 파일.txt"]);
        fs::remove_file(home.join("내 파일.txt")).unwrap();
        fs::write(&target, "").unwrap();
        assert!(delete_program(&home));
        assert!(!home.exists());
        fs::remove_dir_all(folder).unwrap();
    }
}
