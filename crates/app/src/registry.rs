//! Small helpers for the registry. Everything the program writes stays below HKEY_CURRENT_USER. A portable copy writes nothing at
//! all there: its settings are in a file, see [`crate::portable`].

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
};
use windows::Win32::System::Registry::*;

use crate::config::KEY;
use crate::portable::{self, Ini, Portable};

/// What became of reading a value. Whoever writes back a longer list has to know whether there was none before, or whether
/// it just could not be read. In the second case everything in it would be lost.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Value(Vec<u8>),
    Missing,
    Error,
}

impl Found {
    fn value(self) -> Option<Vec<u8>> {
        match self {
            Found::Value(data) => Some(data),
            Found::Missing | Found::Error => None,
        }
    }

    /// The lines of a list. A missing one is empty, and none means that it could not be read.
    pub fn lines(self) -> Option<Vec<String>> {
        match self {
            Found::Value(data) => Some(lines(&data)),
            Found::Missing => Some(Vec::new()),
            Found::Error => None,
        }
    }
}

/// How often a value may grow while it is being read.
const TRIES: usize = 8;

/// `ask` fills the buffer, or only says how large it has to be without one.
fn read_with(mut ask: impl FnMut(Option<&mut [u8]>, &mut u32) -> WIN32_ERROR) -> Found {
    let failure = |error| match error {
        // Nobody could use a value of another kind, so that it may be replaced.
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => Found::Missing,
        _ => Found::Error,
    };
    let mut size = 0u32;
    match ask(None, &mut size) {
        ERROR_SUCCESS | ERROR_MORE_DATA => {}
        error => return failure(error),
    }
    for _ in 0..TRIES {
        let mut data = vec![0u8; size as usize];
        match ask(Some(&mut data), &mut size) {
            ERROR_SUCCESS => {
                data.truncate(size as usize);
                return Found::Value(data);
            }
            // Another window has written a longer value since. Usually its size is known now.
            ERROR_MORE_DATA => size = size.max((data.len() as u32).saturating_add(256)),
            error => return failure(error),
        }
    }
    Found::Error
}

fn find(root: HKEY, key: &str, name: &str, flags: REG_ROUTINE_FLAGS) -> Found {
    #[cfg(test)]
    if tests::allows(tests::Deed::Read, key).is_err() {
        return Found::Error;
    }
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    read_with(|data, size| unsafe { RegGetValueW(root, &key, &name, flags, None, data.map(|d| d.as_mut_ptr() as _), Some(size)) })
}

fn read(root: HKEY, key: &str, name: &str, flags: REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
    find(root, key, name, flags).value()
}

fn units(data: &[u8]) -> Vec<u16> {
    data.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).collect()
}

pub fn text(data: &[u8]) -> String {
    String::from_utf16_lossy(&units(data)).trim_end_matches('\0').to_string()
}

fn lines(data: &[u8]) -> Vec<String> {
    units(data).split(|u| *u == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// Where the values of a key are.
enum Place {
    Registry,
    /// In the file of a portable copy.
    File(&'static Portable),
    /// A portable copy acts as if there were no such key.
    Nowhere,
}

fn place(key: &str) -> Place {
    /// How Windows looks. Nothing else in there is of any interest to a portable copy.
    const LOOKS: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    match portable::current() {
        None => Place::Registry,
        Some(own) if key.eq_ignore_ascii_case(KEY) => Place::File(own),
        Some(_) if key.eq_ignore_ascii_case(LOOKS) => Place::Registry,
        Some(_) => Place::Nowhere,
    }
}

/// What a portable copy does instead of changing the registry. `None` if this is not one.
fn change(key: &str, change: impl FnOnce(&mut Ini)) -> Option<bool> {
    portable::current()?;
    Some(if let Place::File(own) = place(key) { own.change(change) } else { false })
}

/// The same for a value that is going to be changed.
fn find_in(key: &str, name: &str, flags: REG_ROUTINE_FLAGS, look_up: impl FnOnce(&Ini) -> Option<Vec<u8>>) -> Found {
    match place(key) {
        Place::Registry => find(HKEY_CURRENT_USER, key, name, flags),
        Place::File(own) => own.read().map_or(Found::Error, |ini| look_up(&ini).map_or(Found::Missing, Found::Value)),
        Place::Nowhere => Found::Missing,
    }
}

pub fn read_u32(key: &str, name: &str) -> Option<u32> {
    match place(key) {
        Place::Registry => {}
        Place::File(own) => return own.read()?.get(name)?.parse().ok(),
        Place::Nowhere => return None,
    }
    read(HKEY_CURRENT_USER, key, name, RRF_RT_REG_DWORD)?.try_into().ok().map(u32::from_le_bytes)
}

pub fn read_string(key: &str, name: &str) -> Option<String> {
    match place(key) {
        Place::Registry => {}
        Place::File(own) => return own.read()?.get(name).map(str::to_string),
        Place::Nowhere => return None,
    }
    read(HKEY_CURRENT_USER, key, name, RRF_RT_REG_SZ).map(|d| text(&d))
}

/// For whoever has to know whether there is none.
pub fn find_string(key: &str, name: &str) -> Found {
    find_in(key, name, RRF_RT_REG_SZ, |ini| ini.get(name).map(encoded))
}

pub fn read_machine_string(key: &str, name: &str) -> Option<String> {
    read(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_SZ).map(|d| text(&d))
}

pub fn read_strings(key: &str, name: &str) -> Vec<String> {
    find_strings(key, name).lines().unwrap_or_default()
}

/// For changing the list afterwards.
pub fn find_strings(key: &str, name: &str) -> Found {
    find_in(key, name, RRF_RT_REG_MULTI_SZ, |ini| ini.list(name).map(|list| joined(&list)))
}

pub fn read_binary(key: &str, name: &str) -> Option<Vec<u8>> {
    find_binary(key, name).value()
}

/// For changing it afterwards.
pub fn find_binary(key: &str, name: &str) -> Found {
    find_in(key, name, RRF_RT_REG_BINARY, |ini| from_hex(ini.get(name)?))
}

/// Set while drawing sample images, which must not change the user's settings.
pub static FROZEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn is_frozen() -> bool {
    FROZEN.load(std::sync::atomic::Ordering::Relaxed)
}

fn write(key: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> bool {
    if is_frozen() {
        return false;
    }
    #[cfg(test)]
    if tests::allows(tests::Deed::Write, key).is_err() {
        return false;
    }
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    // RegSetKeyValueW creates missing keys on the way.
    let result = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key, &name, kind.0, Some(data.as_ptr() as _), data.len() as u32) };
    result == ERROR_SUCCESS
}

pub fn to_hex(data: &[u8]) -> String {
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    let digit = |b: u8| char::from(b).to_digit(16).map(|d| d as u8);
    rest.is_empty().then_some(pairs)?.iter().map(|[high, low]| Some(digit(*high)? << 4 | digit(*low)?)).collect()
}

fn bytes(text: impl Iterator<Item = u16>) -> Vec<u8> {
    text.flat_map(u16::to_le_bytes).collect()
}

fn encoded(text: &str) -> Vec<u8> {
    bytes(text.encode_utf16().chain(Some(0)))
}

pub fn write_u32(key: &str, name: &str, value: u32) -> bool {
    change(key, |ini| ini.set(name, &value.to_string())).unwrap_or_else(|| write(key, name, REG_DWORD, &value.to_le_bytes()))
}

pub fn write_string(key: &str, name: &str, value: &str) -> bool {
    change(key, |ini| ini.set(name, value)).unwrap_or_else(|| write(key, name, REG_SZ, &encoded(value)))
}

fn joined(values: &[String]) -> Vec<u8> {
    let joined = values.iter().flat_map(|v| v.encode_utf16().chain(Some(0)));
    bytes(joined.chain(Some(0)))
}

pub fn write_strings(key: &str, name: &str, values: &[String]) -> bool {
    change(key, |ini| ini.set_list(name, values)).unwrap_or_else(|| write(key, name, REG_MULTI_SZ, &joined(values)))
}

pub fn write_binary(key: &str, name: &str, value: &[u8]) -> bool {
    change(key, |ini| ini.set(name, &to_hex(value))).unwrap_or_else(|| write(key, name, REG_BINARY, value))
}

pub fn delete_value(key: &str, name: &str) {
    if change(key, |ini| ini.remove(name)).is_some() || is_frozen() {
        return;
    }
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, &name) };
}

/// Deletes a key with everything below it. Missing keys are fine.
pub fn delete_tree(key: &str) {
    if portable::is_on() || is_frozen() {
        return;
    }
    // An empty path would wipe the whole user hive.
    assert!(key.starts_with(r"Software\") && key.trim_end_matches('\\').matches('\\').count() >= 1);
    let key = HSTRING::from(key);
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &key) };
}

pub fn key_exists(key: &str) -> bool {
    matches!(place(key), Place::Registry) && is_there(key) == Ok(true)
}

/// An error if Windows does not say.
fn is_there(key: &str) -> Result<bool, WIN32_ERROR> {
    let mut handle = HKEY::default();
    match unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(key), None, KEY_READ, &mut handle) } {
        ERROR_SUCCESS => {
            let _ = unsafe { RegCloseKey(handle) };
            Ok(true)
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        error => Err(error),
    }
}

/// Deletes a key if nothing is left in it, then the one above it and so on. The upper two levels always stay.
pub fn delete_empty_upwards(key: &str) {
    let mut key = key;
    while key.matches('\\').count() >= 2 {
        delete_empty(key);
        if key_exists(key) {
            break;
        }
        key = key.rsplit_once('\\').map_or("", |(above, _)| above);
    }
}

/// Deletes a key only if nothing is left in it.
pub fn delete_empty(key: &str) {
    if portable::is_on() || is_frozen() {
        return;
    }
    let name = HSTRING::from(key);
    let mut handle = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, &name, None, KEY_READ, &mut handle) != ERROR_SUCCESS {
            return;
        }
        let (mut keys, mut values) = (0, 0);
        let counted =
            RegQueryInfoKeyW(handle, None, None, None, Some(&mut keys), None, None, Some(&mut values), None, None, None, None);
        let _ = RegCloseKey(handle);
        if counted == ERROR_SUCCESS && keys == 0 && values == 0 {
            let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(name.as_ptr()));
        }
    }
}

// ---- putting things back ----

/// A value as it is, of whatever kind.
#[derive(Clone, Debug, PartialEq)]
struct Value {
    name: HSTRING,
    kind: u32,
    data: Vec<u8>,
}

/// What was at one place of the registry, to have it there again.
pub struct Saved {
    key: String,
    /// The lowest one of the keys above it, or the key itself, that was there.
    above: String,
    what: What,
}

enum What {
    /// The key and all keys below it, each of them after the one that it is in. Nothing if there was no such key.
    Tree(Vec<(String, Vec<Value>)>),
    /// One value among those of other programs.
    Value(HSTRING, Option<Value>),
}

/// The values of a key and the names of the keys in it.
type Contents = (Vec<Value>, Vec<String>);

/// `Ok(None)` if there is no such key.
fn contents(key: &str) -> Result<Option<Contents>, WIN32_ERROR> {
    #[cfg(test)]
    tests::allows(tests::Deed::Read, key)?;
    let mut handle = HKEY::default();
    match unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(key), None, KEY_READ, &mut handle) } {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
        error => return Err(error),
    }
    let found = unsafe { contents_of(handle) };
    let _ = unsafe { RegCloseKey(handle) };
    found.map(Some)
}

unsafe fn contents_of(key: HKEY) -> Result<Contents, WIN32_ERROR> {
    let (mut longest_key, mut longest_name, mut largest) = (0, 0, 0);
    let asked = RegQueryInfoKeyW(key, None, None, None, None, Some(&mut longest_key), None, None, Some(&mut longest_name), Some(&mut largest), None, None);
    if asked != ERROR_SUCCESS {
        return Err(asked);
    }
    let (mut values, mut keys) = (Vec::new(), Vec::new());
    // The end of a name counts as well.
    let mut name = vec![0u16; longest_key.max(longest_name) as usize + 1];
    loop {
        let (mut length, mut size, mut kind) = (name.len() as u32, largest, 0);
        let mut data = vec![0u8; largest as usize];
        match RegEnumValueW(key, values.len() as u32, Some(PWSTR(name.as_mut_ptr())), &mut length, None, Some(&mut kind), Some(data.as_mut_ptr()), Some(&mut size)) {
            ERROR_SUCCESS => {}
            ERROR_NO_MORE_ITEMS => break,
            error => return Err(error),
        }
        data.truncate(size as usize);
        values.push(Value { name: HSTRING::from_wide(&name[..length as usize]), kind, data });
    }
    loop {
        let mut length = name.len() as u32;
        match RegEnumKeyExW(key, keys.len() as u32, Some(PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None) {
            ERROR_SUCCESS => keys.push(String::from_utf16_lossy(&name[..length as usize])),
            ERROR_NO_MORE_ITEMS => return Ok((values, keys)),
            error => return Err(error),
        }
    }
}

fn look_through(key: &str, into: &mut Vec<(String, Vec<Value>)>) -> Result<(), WIN32_ERROR> {
    let Some((values, keys)) = contents(key)? else { return Ok(()) };
    into.push((key.to_string(), values));
    keys.iter().try_for_each(|name| look_through(&format!(r"{key}\{name}"), into))
}

fn value_at(key: &str, name: &HSTRING) -> Result<Option<Value>, WIN32_ERROR> {
    Ok(contents(key)?.and_then(|(values, _)| values.into_iter().find(|value| value.name == *name)))
}

fn create(key: &str) {
    let mut handle = HKEY::default();
    let key = HSTRING::from(key);
    let made = unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, &key, None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut handle, None) };
    if made == ERROR_SUCCESS {
        let _ = unsafe { RegCloseKey(handle) };
    }
}

impl Saved {
    fn new(key: &str, what: What) -> Result<Saved, WIN32_ERROR> {
        let mut above = key;
        while !above.is_empty() && !is_there(above)? {
            above = above.rsplit_once('\\').map_or("", |(above, _)| above);
        }
        Ok(Saved { key: key.into(), above: above.into(), what })
    }

    /// A key that belongs to this program alone, with everything below it. That there is none can be put back as well. After
    /// an error nobody knows what was there, and it had better stay as it is.
    pub fn tree(key: &str) -> Result<Saved, WIN32_ERROR> {
        let mut all = Vec::new();
        look_through(key, &mut all)?;
        Saved::new(key, What::Tree(all))
    }

    /// A single value. What other programs have next to it is none of its business.
    pub fn value(key: &str, name: &str) -> Result<Saved, WIN32_ERROR> {
        let name = HSTRING::from(name);
        let found = value_at(key, &name)?;
        Saved::new(key, What::Value(name, found))
    }

    /// Makes it what it was, and looks whether it is. False if anything is different or cannot be read.
    #[must_use]
    pub fn put_back(&self) -> bool {
        if !portable::is_on() && !is_frozen() {
            self.write_back();
        }
        self.is_back()
    }

    fn is_back(&self) -> bool {
        match &self.what {
            What::Tree(all) => {
                let mut now = Vec::new();
                let could_look = look_through(&self.key, &mut now).is_ok();
                // Values that were written again may come in another order.
                let is_same = |old: &[Value], new: &[Value]| old.len() == new.len() && old.iter().all(|value| new.contains(value));
                could_look && now.len() == all.len() && all.iter().all(|(key, old)| now.iter().any(|(at, new)| at == key && is_same(old, new)))
            }
            What::Value(name, old) => value_at(&self.key, name).is_ok_and(|new| new == *old),
        }
    }

    /// Only what is different is written, and that comes first: if Windows does not allow it, nothing is lost.
    fn write_back(&self) {
        if !self.above.is_empty() && !key_exists(&self.above) {
            create(&self.above);
        }
        match &self.what {
            What::Tree(all) => {
                all.iter().for_each(|(key, values)| put_values_back(key, values));
                let mut now = Vec::new();
                let _ = look_through(&self.key, &mut now);
                now.iter().filter(|(key, _)| !all.iter().any(|(old, _)| old == key)).for_each(|(key, _)| delete_tree(key));
            }
            What::Value(_, Some(value)) => set(&self.key, value),
            What::Value(name, None) => {
                let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(&self.key), name) };
            }
        }
        // Keys that have only been made to get there.
        let mut key = self.key.as_str();
        while key.len() > self.above.len() && key.contains('\\') {
            delete_empty(key);
            key = key.rsplit_once('\\').map_or("", |(above, _)| above);
        }
    }
}

fn set(key: &str, value: &Value) {
    #[cfg(test)]
    if tests::allows(tests::Deed::Write, key).is_err() {
        return;
    }
    let _ = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &value.name, value.kind, Some(value.data.as_ptr() as _), value.data.len() as u32) };
}

fn put_values_back(key: &str, values: &[Value]) {
    let now = contents(key).ok().flatten().map(|(values, _)| values);
    if now.is_none() {
        create(key);
    }
    let now = now.unwrap_or_default();
    values.iter().filter(|value| !now.contains(value)).for_each(|value| set(key, value));
    for value in now.iter().filter(|value| !values.iter().any(|old| old.name == value.name)) {
        let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &value.name) };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Deed {
        Read,
        Write,
    }

    thread_local! {
        /// What Windows does not allow this test to do, and how many times.
        static REFUSED: RefCell<Vec<(Deed, String, usize)>> = const { RefCell::new(Vec::new()) };
    }

    /// Only this very key, and not those below it.
    pub fn refuse(deed: Deed, key: &str, times: usize) {
        REFUSED.with_borrow_mut(|all| all.push((deed, key.into(), times)));
    }

    /// Goes back to normal. False if something was to be refused and nobody has asked for it often enough.
    pub fn refuse_nothing() -> bool {
        REFUSED.take().is_empty()
    }

    pub fn allows(deed: Deed, key: &str) -> Result<(), WIN32_ERROR> {
        REFUSED.with_borrow_mut(|all| {
            let Some(at) = all.iter().position(|(what, at, _)| *what == deed && at == key) else { return Ok(()) };
            all[at].2 -= 1;
            if all[at].2 == 0 {
                all.remove(at);
            }
            Err(ERROR_ACCESS_DENIED)
        })
    }

    /// Answers like Windows does for a value that has these contents one after another.
    fn growing(sizes: &[usize]) -> (Found, usize) {
        let mut asked = 0;
        let found = read_with(|data, size| {
            let value = vec![7u8; sizes[asked.min(sizes.len() - 1)]];
            asked += 1;
            let room = data.as_ref().map(|d| d.len());
            *size = value.len() as u32;
            match (data, room) {
                (Some(data), Some(room)) if room >= value.len() => data[..value.len()].copy_from_slice(&value),
                (Some(_), _) => return ERROR_MORE_DATA,
                _ => {}
            }
            ERROR_SUCCESS
        });
        (found, asked)
    }

    #[test]
    fn values_may_change_while_they_are_read() {
        assert_eq!(growing(&[10]), (Found::Value(vec![7; 10]), 2));
        assert_eq!(growing(&[0]), (Found::Value(Vec::new()), 2));
        assert_eq!(growing(&[10, 4]), (Found::Value(vec![7; 4]), 2));
        // Two others write more in between.
        assert_eq!(growing(&[10, 500, 4000]), (Found::Value(vec![7; 4000]), 4));
        // It does not go on forever.
        let endless: Vec<usize> = (1..100).map(|i| i * 1000).collect();
        assert_eq!(growing(&endless), (Found::Error, 1 + TRIES));
    }

    #[test]
    fn a_failure_is_not_a_missing_value() {
        let answers = |first: WIN32_ERROR, second: WIN32_ERROR| {
            read_with(|data, size| {
                *size = 2;
                if data.is_none() { first } else { second }
            })
        };
        assert_eq!(answers(ERROR_FILE_NOT_FOUND, ERROR_SUCCESS), Found::Missing);
        assert_eq!(answers(ERROR_SUCCESS, ERROR_FILE_NOT_FOUND), Found::Missing);
        assert_eq!(answers(ERROR_UNSUPPORTED_TYPE, ERROR_SUCCESS), Found::Missing);
        assert_eq!(answers(ERROR_ACCESS_DENIED, ERROR_SUCCESS), Found::Error);
        assert_eq!(answers(ERROR_SUCCESS, ERROR_ACCESS_DENIED), Found::Error);
        assert_eq!(answers(ERROR_SUCCESS, ERROR_MORE_DATA), Found::Error);

        assert_eq!((Found::Missing.lines(), Found::Error.lines()), (Some(Vec::new()), None));
        let list = Found::Value(bytes("가\0b c\0\0".encode_utf16()));
        assert_eq!(list.lines(), Some(vec!["가".to_string(), "b c".to_string()]));
    }

    /// Down to the kinds of the values and to keys with nothing in them.
    #[test]
    fn what_was_there_can_be_put_back() {
        crate::setup::tests::with_own_registry(|all| {
            const OWN: &str = r"Software\Classes\DobongZip.a";
            const SHARED: &str = r"Software\Classes\.a\OpenWithProgids";
            let save = || [Saved::tree(OWN), Saved::tree(r"Software\Classes\DobongZip.b\c"), Saved::value(SHARED, "DobongZip.a"), Saved::value(SHARED, "DobongZip.b")];
            let put_back = |saved: [Result<Saved, WIN32_ERROR>; 4]| saved.into_iter().for_each(|saved| assert!(saved.unwrap().put_back()));
            let spoil = || {
                delete_tree(OWN);
                write_string(&format!(r"{OWN}\new\deep"), "x", "y");
                write_string(OWN, "", "different");
                write_string(r"Software\Classes\DobongZip.b\c\d", "", "new");
                write_u32(SHARED, "DobongZip.a", 7);
                write_string(SHARED, "DobongZip.b", "new");
            };

            // Nothing is there yet but keys of somebody else. Windows may add some below the second one at any time.
            write_string(r"Software\Classes\Other", "", "x");
            write_string(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Other", "", "x");
            let (empty, saved) = (all(), save());
            spoil();
            put_back(saved);
            assert_eq!(all(), empty);

            write_string(OWN, "", "가");
            assert!(write(OWN, "Path", REG_EXPAND_SZ, &bytes("%TEMP%\0".encode_utf16())));
            assert!(write(OWN, "Nothing", REG_NONE, &[]));
            write_u32(&format!(r"{OWN}\shell\open"), "n", 5);
            create(&format!(r"{OWN}\empty"));
            write_string(SHARED, "Other", "");
            assert!(write(SHARED, "DobongZip.a", REG_NONE, &[]));
            let (full, saved) = (all(), save());
            // Nothing has happened.
            put_back(save());
            assert_eq!(all(), full);
            spoil();
            // Somebody else goes on meanwhile.
            write_string(SHARED, "Another", "");
            assert_ne!(all(), full);
            put_back(saved);
            assert!(read_string(SHARED, "Another").is_some());
            delete_value(SHARED, "Another");
            assert_eq!(all(), full);
            let kind = |key: &str, name: &str| contents(key).unwrap().unwrap().0.into_iter().find(|value| value.name == name).unwrap().kind;
            assert_eq!((kind(OWN, "Path"), kind(OWN, "Nothing"), kind(SHARED, "DobongZip.a")), (REG_EXPAND_SZ.0, REG_NONE.0, REG_NONE.0));

            // A key that was empty has been taken away with what was in it for a while.
            delete_value(SHARED, "DobongZip.a");
            delete_value(SHARED, "Other");
            let (bare, saved) = (all(), save());
            delete_empty_upwards(SHARED);
            assert_ne!(all(), bare);
            put_back(saved);
            assert_eq!(all(), bare);
        });
    }

    #[test]
    fn what_cannot_be_read_or_put_back_is_no_secret() {
        crate::setup::tests::with_own_registry(|all| {
            const OWN: &str = r"Software\Classes\DobongZip.a";
            let below = format!(r"{OWN}\shell\open");
            // There is nothing, which is as good as anything else.
            assert!(Saved::tree(OWN).unwrap().put_back() && Saved::value(OWN, "x").unwrap().put_back());
            write_string(&below, "x", "old");
            write_string(OWN, "x", "old");
            let old = all();
            for key in [OWN, &format!(r"{OWN}\shell"), &below] {
                refuse(Deed::Read, key, 1);
                assert_eq!(Saved::tree(OWN).err(), Some(ERROR_ACCESS_DENIED), "{key}");
                assert!(refuse_nothing());
            }
            refuse(Deed::Read, OWN, 2);
            assert_eq!((Saved::value(OWN, "x").err(), find_string(OWN, "x")), (Some(ERROR_ACCESS_DENIED), Found::Error));
            assert_eq!((find_string(OWN, "x"), find_string(OWN, "y")), (Found::Value(encoded("old")), Found::Missing));

            let (tree, value) = (Saved::tree(OWN).unwrap(), Saved::value(OWN, "x").unwrap());
            delete_tree(OWN);
            write_string(OWN, "x", "new");
            refuse(Deed::Write, OWN, 1);
            assert!(!value.put_back() && read_string(OWN, "x").unwrap() == "new");
            // The rest is put back all the same.
            refuse(Deed::Write, OWN, 1);
            assert!(!tree.put_back() && read_string(&below, "x").unwrap() == "old");
            assert!(refuse_nothing() && value.put_back() && tree.put_back());
            assert_eq!(all(), old);
            // It may be back, but nobody can tell.
            refuse(Deed::Read, &below, 3);
            assert!(!tree.put_back() && refuse_nothing());
            assert_eq!(all(), old);
        });
    }

    /// Only looks, at things that are the same on every computer.
    #[test]
    fn windows_answers_as_expected() {
        let version = |name| find(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", name, RRF_RT_REG_SZ);
        assert!(matches!(version("CurrentBuild"), Found::Value(_)));
        assert_eq!((version("There is no such value"), version("InstallDate")), (Found::Missing, Found::Missing));
        assert_eq!(find(HKEY_LOCAL_MACHINE, r"SOFTWARE\There is no such key", "a", RRF_RT_REG_SZ), Found::Missing);
    }
}
