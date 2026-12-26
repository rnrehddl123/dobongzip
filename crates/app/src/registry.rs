//! Small helpers for the registry. Everything the program writes stays below HKEY_CURRENT_USER.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
};
use windows::Win32::System::Registry::*;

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
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    read_with(|data, size| unsafe { RegGetValueW(root, &key, &name, flags, None, data.map(|d| d.as_mut_ptr() as _), Some(size)) })
}

fn read(root: HKEY, key: &str, name: &str, flags: REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
    find(root, key, name, flags).value()
}

fn units(data: &[u8]) -> Vec<u16> {
    data.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).collect()
}

fn text(data: &[u8]) -> String {
    String::from_utf16_lossy(&units(data)).trim_end_matches('\0').to_string()
}

fn lines(data: &[u8]) -> Vec<String> {
    units(data).split(|u| *u == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

pub fn read_u32(key: &str, name: &str) -> Option<u32> {
    read(HKEY_CURRENT_USER, key, name, RRF_RT_REG_DWORD)?.try_into().ok().map(u32::from_le_bytes)
}

pub fn read_string(key: &str, name: &str) -> Option<String> {
    read(HKEY_CURRENT_USER, key, name, RRF_RT_REG_SZ).map(|d| text(&d))
}

pub fn read_machine_string(key: &str, name: &str) -> Option<String> {
    read(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_SZ).map(|d| text(&d))
}

pub fn read_strings(key: &str, name: &str) -> Vec<String> {
    find_strings(key, name).lines().unwrap_or_default()
}

/// For changing the list afterwards.
pub fn find_strings(key: &str, name: &str) -> Found {
    find(HKEY_CURRENT_USER, key, name, RRF_RT_REG_MULTI_SZ)
}

pub fn read_binary(key: &str, name: &str) -> Option<Vec<u8>> {
    find_binary(key, name).value()
}

/// For changing it afterwards.
pub fn find_binary(key: &str, name: &str) -> Found {
    find(HKEY_CURRENT_USER, key, name, RRF_RT_REG_BINARY)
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
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    // RegSetKeyValueW creates missing keys on the way.
    let result = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key, &name, kind.0, Some(data.as_ptr() as _), data.len() as u32) };
    result == ERROR_SUCCESS
}

fn bytes(text: impl Iterator<Item = u16>) -> Vec<u8> {
    text.flat_map(u16::to_le_bytes).collect()
}

pub fn write_u32(key: &str, name: &str, value: u32) -> bool {
    write(key, name, REG_DWORD, &value.to_le_bytes())
}

pub fn write_string(key: &str, name: &str, value: &str) -> bool {
    write(key, name, REG_SZ, &bytes(value.encode_utf16().chain(Some(0))))
}

pub fn write_strings(key: &str, name: &str, values: &[String]) -> bool {
    let joined = values.iter().flat_map(|v| v.encode_utf16().chain(Some(0)));
    write(key, name, REG_MULTI_SZ, &bytes(joined.chain(Some(0))))
}

pub fn write_binary(key: &str, name: &str, value: &[u8]) -> bool {
    write(key, name, REG_BINARY, value)
}

pub fn delete_value(key: &str, name: &str) {
    if is_frozen() {
        return;
    }
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, &name) };
}

/// Deletes a key with everything below it. Missing keys are fine.
pub fn delete_tree(key: &str) {
    if is_frozen() {
        return;
    }
    // An empty path would wipe the whole user hive.
    assert!(key.starts_with(r"Software\") && key.trim_end_matches('\\').matches('\\').count() >= 1);
    let key = HSTRING::from(key);
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &key) };
}

pub fn key_exists(key: &str) -> bool {
    let key = HSTRING::from(key);
    let mut handle = HKEY::default();
    let found = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &key, None, KEY_READ, &mut handle) } == ERROR_SUCCESS;
    if found {
        let _ = unsafe { RegCloseKey(handle) };
    }
    found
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
    if is_frozen() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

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

    /// Only looks, at things that are the same on every computer.
    #[test]
    fn windows_answers_as_expected() {
        let version = |name| find(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", name, RRF_RT_REG_SZ);
        assert!(matches!(version("CurrentBuild"), Found::Value(_)));
        assert_eq!((version("There is no such value"), version("InstallDate")), (Found::Missing, Found::Missing));
        assert_eq!(find(HKEY_LOCAL_MACHINE, r"SOFTWARE\There is no such key", "a", RRF_RT_REG_SZ), Found::Missing);
    }
}
