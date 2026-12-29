//! Entries in Explorer's context menu. Nothing of this program is loaded into Explorer: it starts the program through
//! COM and hands over everything that is selected at once, however many files that are.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;

use windows::core::{implement, w, Interface, Ref, Result, BOOL, GUID, PCWSTR};
use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER, LPARAM, POINT, WPARAM};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::{
    CoRegisterClassObject, CoRevokeClassObject, IClassFactory, IClassFactory_Impl, CLSCTX_LOCAL_SERVER, REGCLS_SINGLEUSE,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    IExecuteCommand, IExecuteCommand_Impl, IInitializeCommand, IInitializeCommand_Impl, IObjectWithSelection, IObjectWithSelection_Impl,
    IShellItemArray,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use dz_engine::lang::{tr, Text};

use crate::icons::{Family, APP_ICON, FAMILIES};
use crate::setup::{Lines, CLASSES};
use crate::shell::path_of;
use crate::start::Order;

/// The object Explorer talks to.
const CLASS: GUID = GUID::from_u128(0x34bc2630_9e38_41fc_960d_972a2276b039);
pub const CLASS_KEY: &str = r"Software\Classes\CLSID\{34BC2630-9E38-41FC-960D-972A2276B039}";
const CLASS_TEXT: &str = "{34BC2630-9E38-41FC-960D-972A2276B039}";

/// One entry. Explorer sorts by name.
struct Verb {
    name: &'static str,
    label: Text,
    /// Command of [`Order::command`], for delete with the switch.
    command: &'static str,
    delete: bool,
}

impl Verb {
    const fn new(name: &'static str, label: Text, command: &'static str) -> Verb {
        Verb { name, label, command, delete: false }
    }
}

// These come before all others. The letters keep them in order, no matter whether numbers are compared as such.
const EXTRACT: Verb = Verb::new("DobongZip.0aExtract", Text("알아서 풀기", "Extract"), "x");
const EXTRACT_TO: Verb = Verb::new("DobongZip.0bExtractTo", Text("다른 곳에 풀기…", "Extract to…"), "xto");
const EXTRACT_DELETE: Verb = Verb { delete: true, ..Verb::new("DobongZip.0cExtractDelete", Text("풀고 삭제", "Extract and delete"), "x") };
const OPEN: Verb = Verb::new("DobongZip.1Open", Text("열기", "Open"), "open");
const READ: Verb = Verb::new("DobongZip.1Open", Text("읽기", "Read"), "open");
const LOOK: Verb = Verb::new("DobongZip.2Look", Text("사진 보기", "View pictures"), "view");
const LOOK_INSIDE: Verb = Verb::new("DobongZip.2Look", Text("안에 든 사진 보기", "View pictures inside"), "view");
const COMPRESS: Verb = Verb::new("DobongZip.3Compress", Text("압축하기…", "Compress…"), "a");
const ZIP: Verb = Verb::new("DobongZip.4Zip", Text("바로 ZIP으로 압축", "Compress to ZIP now"), "zip");
const TEST: Verb = Verb::new("DobongZip.5Test", Text("이상 없는지 검사", "Test for errors"), "t");

/// Name of the submenu's entry. It is the same everywhere, so that Explorer shows only the most specific one.
const SUBMENU: &str = "DobongZip.Menu";

/// The submenu depends on what was clicked. Books are there to be read: whoever deletes one after extracting it has lost it.
const SUBMENUS: [(&str, &[Verb]); 5] = [
    ("DobongZip.Menu.Archive", &[EXTRACT, EXTRACT_TO, EXTRACT_DELETE, OPEN, LOOK_INSIDE, COMPRESS, ZIP, TEST]),
    ("DobongZip.Menu.Book", &[READ, COMPRESS, ZIP, TEST]),
    ("DobongZip.Menu.Picture", &[LOOK, COMPRESS, ZIP]),
    ("DobongZip.Menu.Folder", &[OPEN, LOOK_INSIDE, COMPRESS, ZIP]),
    ("DobongZip.Menu.File", &[COMPRESS, ZIP]),
];

/// These used to be next to the submenu, in the menu of every archive.
const FORMER: [&str; 3] = ["DobongZip.Extract", "DobongZip.ExtractDelete", "DobongZip.ExtractTo"];

/// Extensions of archives and books that Windows is told about. Programs in Java are archives as well, but nobody wants
/// to extract them.
pub fn archive_extensions() -> impl Iterator<Item = (&'static str, &'static Family)> {
    FAMILIES.iter().flat_map(|f| f.extensions.iter().map(move |e| (*e, f))).filter(|(e, _)| *e != "jar")
}

fn add_verb(lines: &mut Lines, shell: &str, verb: &Verb, exe: &str, com: bool) {
    let key = format!(r"{shell}\{}", verb.name);
    lines.add(&key, "MUIVerb", verb.label.get());
    lines.add(&key, "Icon", format!("\"{exe}\",-{APP_ICON}"));
    lines.add(&key, "MultiSelectModel", "Player");
    let command = format!(r"{key}\command");
    let switch = if verb.delete { " --delete" } else { "" };
    lines.add(&command, "", format!("\"{exe}\" {}{switch} \"%1\"", verb.command));
    if com {
        lines.add(&command, "DelegateExecute", CLASS_TEXT);
    }
}

/// Keys that only older versions have written. Explorer goes on showing these entries until somebody deletes them.
pub fn former_keys() -> impl Iterator<Item = String> {
    archive_extensions().flat_map(|(extension, _)| FORMER.map(|name| format!(r"{CLASSES}\SystemFileAssociations\.{extension}\shell\{name}")))
}

/// The keys of the menu that nobody else has anything in, those of older versions as well.
pub fn own_keys() -> impl Iterator<Item = String> {
    let places = ["*", "Directory", r"SystemFileAssociations\image"].map(str::to_string).into_iter();
    let places = places.chain(archive_extensions().map(|(extension, _)| format!(r"SystemFileAssociations\.{extension}")));
    let submenus = SUBMENUS.iter().map(|(name, _)| format!(r"{CLASSES}\{name}"));
    [CLASS_KEY.to_string()].into_iter().chain(submenus).chain(places.map(|place| format!(r"{CLASSES}\{place}\shell\{SUBMENU}"))).chain(former_keys())
}

/// Everything in the registry that makes up the menu. Without COM, Explorer starts the program once for every file.
pub fn menu(exe: &str, com: bool) -> Lines {
    let mut lines = Lines::default();
    if com {
        lines.add(CLASS_KEY, "", tr("도봉집", "DobongZip"));
        lines.add(format!(r"{CLASS_KEY}\LocalServer32"), "", format!("\"{exe}\""));
    }
    for (name, verbs) in SUBMENUS {
        for verb in verbs {
            add_verb(&mut lines, &format!(r"{CLASSES}\{name}\shell"), verb, exe, com);
        }
    }
    let mut hang = |place: &str, submenu: &str| {
        let key = format!(r"{CLASSES}\{place}\shell\{SUBMENU}");
        lines.add(&key, "MUIVerb", tr("도봉집", "DobongZip"));
        lines.add(&key, "Icon", format!("\"{exe}\",-{APP_ICON}"));
        lines.add(&key, "MultiSelectModel", "Player");
        lines.add(&key, "ExtendedSubCommandsKey", submenu);
    };
    // "AllFilesystemObjects" would also cover folders, and Explorer prefers it to the entry for folders.
    hang("*", "DobongZip.Menu.File");
    hang("Directory", "DobongZip.Menu.Folder");
    hang(r"SystemFileAssociations\image", "DobongZip.Menu.Picture");
    for (extension, family) in archive_extensions() {
        let submenu = if family.key == "book" { "DobongZip.Menu.Book" } else { "DobongZip.Menu.Archive" };
        hang(&format!(r"SystemFileAssociations\.{extension}"), submenu);
    }
    lines
}

// ---- the object ----

// The program is started anew for every command, so there is only one of each. All calls arrive on the main thread.
thread_local! {
    /// The entry that was chosen.
    static NAME: RefCell<String> = const { RefCell::new(String::new()) };
    static SELECTION: RefCell<Option<IShellItemArray>> = const { RefCell::new(None) };
    /// What Explorer has asked for.
    static ORDER: RefCell<Option<Order>> = const { RefCell::new(None) };
    /// It has asked, even if nothing could be made of it. Nothing else is going to come.
    static DONE: Cell<bool> = const { Cell::new(false) };
}

// Calls have to arrive on the main thread, which is what "not agile" means.
#[implement(IClassFactory, Agile = false)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<windows::core::IUnknown>, class: *const GUID, object: *mut *mut c_void) -> Result<()> {
        if object.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *object = std::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let command: IExecuteCommand = Command.into();
        unsafe { command.query(class, object).ok() }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

/// Is told one after the other which entry was chosen and what was selected.
#[implement(IExecuteCommand, IObjectWithSelection, IInitializeCommand, Agile = false)]
struct Command;

impl IInitializeCommand_Impl for Command_Impl {
    fn Initialize(&self, name: &PCWSTR, _: Ref<IPropertyBag>) -> Result<()> {
        NAME.set(unsafe { name.to_string() }.unwrap_or_default());
        Ok(())
    }
}

impl IObjectWithSelection_Impl for Command_Impl {
    fn SetSelection(&self, items: Ref<IShellItemArray>) -> Result<()> {
        SELECTION.set(items.as_ref().cloned());
        Ok(())
    }

    fn GetSelection(&self, class: *const GUID, object: *mut *mut c_void) -> Result<()> {
        if class.is_null() || object.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *object = std::ptr::null_mut() };
        SELECTION.with_borrow(|items| match items {
            Some(items) => unsafe { items.query(class, object).ok() },
            None => Err(E_FAIL.into()),
        })
    }
}

impl IExecuteCommand_Impl for Command_Impl {
    fn SetKeyState(&self, _: u32) -> Result<()> {
        Ok(())
    }

    fn SetParameters(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn SetPosition(&self, _: &POINT) -> Result<()> {
        Ok(())
    }

    fn SetShowWindow(&self, _: i32) -> Result<()> {
        Ok(())
    }

    fn SetNoShowUI(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn SetDirectory(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    /// Explorer waits for this, so the work begins only after it has returned.
    fn Execute(&self) -> Result<()> {
        let result = wanted().map(|order| ORDER.set(Some(order)));
        DONE.set(true);
        // Wakes the loop below if this call did not come out of it.
        let _ = unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_NULL, WPARAM(0), LPARAM(0)) };
        result
    }
}

/// What the entry means for the files that were selected.
fn wanted() -> Result<Order> {
    let name = NAME.take();
    let verb = SUBMENUS.iter().flat_map(|(_, verbs)| *verbs).find(|v| v.name.eq_ignore_ascii_case(&name));
    // The list belongs to Explorer and may be gone a moment later.
    let (Some(verb), Some(items)) = (verb, SELECTION.take()) else { return Err(E_FAIL.into()) };
    let count = unsafe { items.GetCount()? };
    let paths: Vec<PathBuf> = (0..count).filter_map(|i| unsafe { path_of(&items.GetItemAt(i).ok()?) }).collect();
    Order::command(verb.command, paths, verb.delete).ok_or_else(|| E_FAIL.into())
}

/// Waits for Explorer to say what to do. `None` if it does not.
pub fn listen() -> Option<Order> {
    const PATIENCE: u32 = 30_000;
    let factory: IClassFactory = Factory.into();
    unsafe {
        // One selection for every start of the program.
        let registration = CoRegisterClassObject(&CLASS, &factory, CLSCTX_LOCAL_SERVER, REGCLS_SINGLEUSE).ok()?;
        let timer = SetTimer(None, 0, PATIENCE, None);
        let mut message = MSG::default();
        let mut order = None;
        // An error is reported as -1.
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let is_over = message.message == WM_TIMER && message.hwnd.is_invalid() && message.wParam.0 == timer;
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
            order = ORDER.take();
            if order.is_some() || DONE.take() || is_over {
                break;
            }
        }
        let _ = KillTimer(None, timer);
        let _ = CoRevokeClassObject(registration);
        order
    }
}

/// Tells Explorer to read icons and menus again.
pub fn refresh() {
    if cfg!(test) {
        // Tests have a registry of their own, which Explorer knows nothing about.
        return;
    }
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

/// Name of the program that opens files with this extension at the moment.
pub fn current_program(extension: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_INIT_IGNOREUNKNOWN, ASSOCSTR_FRIENDLYAPPNAME};
    let name = windows::core::HSTRING::from(format!(".{extension}"));
    let mut buffer = [0u16; 260];
    let mut length = buffer.len() as u32;
    let text = windows::core::PWSTR(buffer.as_mut_ptr());
    let found = unsafe { AssocQueryStringW(ASSOCF_INIT_IGNOREUNKNOWN, ASSOCSTR_FRIENDLYAPPNAME, &name, w!("open"), Some(text), &mut length) };
    (found.is_ok() && length > 1).then(|| String::from_utf16_lossy(&buffer[..length as usize - 1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_lead_to_commands() {
        for verb in SUBMENUS.iter().flat_map(|(_, verbs)| *verbs) {
            assert!(Order::command(verb.command, vec![PathBuf::from("x")], verb.delete).is_some(), "{}", verb.name);
        }
        // Without COM the command line has to do the same.
        let lines = menu(r"C:\내 프로그램\DobongZip.exe", false);
        let commands: Vec<_> = lines.0.iter().filter(|l| l.key.ends_with(r"\command")).collect();
        assert!(!commands.is_empty() && commands.iter().all(|l| l.name.is_empty()));
        let delete = commands.iter().find(|l| l.key.contains("ExtractDelete")).unwrap();
        assert_eq!(delete.value, r#""C:\내 프로그램\DobongZip.exe" x --delete "%1""#);
        let elsewhere = commands.iter().find(|l| l.key.contains("ExtractTo")).unwrap();
        assert_eq!(elsewhere.value, r#""C:\내 프로그램\DobongZip.exe" xto "%1""#);
        // One class is enough for all of them.
        let lines = menu(r"C:\DobongZip.exe", true);
        assert_eq!(format!("{{{CLASS:?}}}").to_uppercase(), CLASS_TEXT);
        assert!(CLASS_KEY.ends_with(CLASS_TEXT));
        assert!(lines.0.iter().filter(|l| l.name == "DelegateExecute").all(|l| l.value == CLASS_TEXT));
    }

    #[test]
    fn one_entry_holds_all_others() {
        let lines = menu(r"C:\DobongZip.exe", true);
        // What Explorer shows at once for every kind of file, and where it leads.
        let hung: Vec<_> = lines.0.iter().filter(|l| l.name == "ExtendedSubCommandsKey").collect();
        let submenu = |place: &str| {
            let key = format!(r"{CLASSES}\{place}\shell\DobongZip.Menu");
            let found: Vec<_> = hung.iter().filter(|l| l.key == key).map(|l| l.value.as_str()).collect();
            assert_eq!(found.len(), 1, "{place}");
            found[0]
        };
        assert_eq!(submenu("*"), "DobongZip.Menu.File");
        assert_eq!(submenu("Directory"), "DobongZip.Menu.Folder");
        assert_eq!(submenu(r"SystemFileAssociations\image"), "DobongZip.Menu.Picture");
        for (extension, family) in archive_extensions() {
            let expected = if family.key == "book" { "DobongZip.Menu.Book" } else { "DobongZip.Menu.Archive" };
            assert_eq!(submenu(&format!(r"SystemFileAssociations\.{extension}")), expected);
        }
        assert_eq!((submenu(r"SystemFileAssociations\.zip"), submenu(r"SystemFileAssociations\.epub")), ("DobongZip.Menu.Archive", "DobongZip.Menu.Book"));
        assert_eq!(hung.len(), 3 + archive_extensions().count());
        // Nothing is next to it, in particular none of what used to be there.
        let is_inside = |key: &str| SUBMENUS.iter().any(|(name, _)| key.starts_with(&format!(r"{CLASSES}\{name}\shell\")));
        for line in lines.0.iter().filter(|l| !l.key.starts_with(CLASS_KEY) && !is_inside(&l.key)) {
            assert!(hung.iter().any(|l| l.key == line.key), "{}", line.key);
        }

        // Explorer goes by the names, and people by the labels.
        assert!(SUBMENUS.iter().all(|(_, verbs)| verbs.is_sorted_by(|a, b| a.name < b.name)));
        let labels = |of: &str| SUBMENUS.iter().find(|(name, _)| *name == of).unwrap().1.iter().map(|v| v.label.0).collect::<Vec<_>>();
        assert_eq!(
            labels("DobongZip.Menu.Archive"),
            ["알아서 풀기", "다른 곳에 풀기…", "풀고 삭제", "열기", "안에 든 사진 보기", "압축하기…", "바로 ZIP으로 압축", "이상 없는지 검사"]
        );
        // Nobody loses a book by a click on the wrong line.
        assert_eq!(labels("DobongZip.Menu.Book"), ["읽기", "압축하기…", "바로 ZIP으로 압축", "이상 없는지 검사"]);
        for (name, verbs) in SUBMENUS.iter().filter(|(name, _)| *name != "DobongZip.Menu.Archive") {
            assert!(verbs.iter().all(|v| !v.delete && !["x", "xto"].contains(&v.command)), "{name}");
        }
    }

    /// The program ends right after that, instead of waiting for something that never comes.
    #[test]
    fn explorer_asks_only_once() {
        use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SHCreateShellItemArrayFromShellItem};
        let _com = crate::shell::ShellThread::new();
        let command: IExecuteCommand = Command.into();
        let (named, selecting): (IInitializeCommand, IObjectWithSelection) = (command.cast().unwrap(), command.cast().unwrap());
        // Whether it worked, what is to be done, and whether the loop ends.
        let execute = || {
            let good = unsafe { command.Execute() }.is_ok();
            let mut message = MSG::default();
            let woken = unsafe { PeekMessageW(&mut message, None, WM_NULL, WM_NULL, PM_REMOVE) }.as_bool();
            (good, ORDER.take(), DONE.take() && woken)
        };
        assert_eq!(execute(), (false, None, true));

        let file = std::env::temp_dir().join(format!("dz-explorer-{}.txt", dz_engine::util::unique_id()));
        std::fs::write(&file, "").unwrap();
        let items: IShellItemArray = unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(&windows::core::HSTRING::from(file.as_os_str()), None).unwrap();
            SHCreateShellItemArrayFromShellItem(&item).unwrap()
        };
        let choose = |name: PCWSTR, items: Option<&IShellItemArray>| unsafe {
            named.Initialize(name, None).unwrap();
            selecting.SetSelection(items).unwrap();
        };
        choose(w!("There is no such entry"), Some(&items));
        assert_eq!(execute(), (false, None, true));
        choose(w!("DobongZip.3Compress"), None);
        assert_eq!(execute(), (false, None, true));
        choose(w!("DobongZip.3Compress"), Some(&items));
        assert!(unsafe { selecting.GetSelection::<IShellItemArray>() }.is_ok());
        let (good, order, ends) = execute();
        assert!(good && ends && matches!(&order, Some(Order::Compress(paths)) if paths.len() == 1), "{order:?}");

        // All that is selected arrives at once.
        choose(w!("DobongZip.0bExtractTo"), Some(&items));
        assert!(matches!(execute(), (true, Some(Order::ExtractTo(paths)), true) if paths == [file.clone()]));
        // Every entry does the same as its command line.
        for verb in SUBMENUS.iter().flat_map(|(_, verbs)| *verbs) {
            let name = windows::core::HSTRING::from(verb.name);
            choose(PCWSTR(name.as_ptr()), Some(&items));
            assert_eq!(execute(), (true, Order::command(verb.command, vec![file.clone()], verb.delete), true), "{}", verb.name);
        }

        // Nothing is selected any more, and there is no place to put it either.
        unsafe {
            let get = Interface::vtable(&selecting).GetSelection;
            let mut object = std::ptr::dangling_mut::<c_void>();
            assert!(get(selecting.as_raw(), &IShellItemArray::IID, &mut object).is_err() && object.is_null());
            assert_eq!(get(selecting.as_raw(), &IShellItemArray::IID, std::ptr::null_mut()), E_POINTER);
        }
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn the_program_behind_a_file_type() {
        // Without it, Windows unloads the code in the middle of the question as soon as no other test needs COM any more.
        let _com = crate::shell::ShellThread::new();
        assert!(current_program("txt").is_some());
        assert_eq!(current_program("dobong-does-not-exist"), None);
    }
}
