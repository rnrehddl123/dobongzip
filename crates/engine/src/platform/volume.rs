//! Disks, and what they are like.

use std::borrow::Cow;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    BusType1394, BusTypeUsb, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, STORAGE_BUS_TYPE,
};
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_DESCRIPTOR, STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_ID,
    STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows_core::PCWSTR;

use super::path::{long_path, wide};

/// With all of its parents. Those of "a.zip" end with a path that is empty, and Windows does not know such a folder. An empty path stays
/// what it is: nobody has named a place then.
fn whole(path: &Path) -> Cow<'_, Path> {
    std::path::absolute(path).map_or(Cow::Borrowed(path), Cow::Owned)
}

/// Free bytes available to this user on the volume that holds `path` (or its nearest existing parent).
pub fn free_space(path: &Path) -> Option<u64> {
    let path = whole(path);
    let existing = path.ancestors().find(|p| p.is_dir())?;
    let name = wide(existing.as_os_str());
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(name.as_ptr()), Some(&mut free), None, None).ok()? };
    Some(free)
}

/// Root folder of the volume that holds `path` (or its nearest existing parent), null-terminated.
fn volume_root(path: &Path) -> Option<Vec<u16>> {
    let path = whole(path);
    let name = long_path(path.ancestors().find(|p| p.exists())?).ok()?;
    let mut root = vec![0u16; name.len().max(512)];
    unsafe { GetVolumePathNameW(PCWSTR(name.as_ptr()), &mut root) }.ok()?;
    Some(root)
}

/// Whether `path` is on another computer. Where nobody can tell, it could be.
pub fn is_remote(path: &Path) -> bool {
    // UNKNOWN, NO_ROOT_DIR and REMOTE
    volume_root(path).is_none_or(|root| matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 0 | 1 | 4))
}

/// How large a file can get on the volume that holds `path` (or its nearest existing parent). `None` if that is more than any disk has room
/// for, or if nobody can tell.
pub fn max_file_size(path: &Path) -> Option<u64> {
    let name = file_system(path)?;
    #[cfg(test)]
    if let Some(bytes) = tests::pretended_limit() {
        return Some(bytes);
    }
    limit_of(&name)
}

/// By the name that Windows has for a file system. FAT12 and FAT16 are both called "FAT".
fn limit_of(file_system: &str) -> Option<u64> {
    // The driver counts with 32 bits for all of them. exFAT has another one, and no such limit.
    ["FAT", "FAT32"].iter().any(|name| name.eq_ignore_ascii_case(file_system)).then_some(u32::MAX as u64)
}

fn file_system(path: &Path) -> Option<String> {
    let root = volume_root(path)?;
    // No name is longer than that.
    let mut name = [0u16; 261];
    unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, None, Some(&mut name)) }.ok()?;
    let length = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..length]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskInfo {
    /// Physical disk number, when the volume lives on a single disk.
    pub number: Option<u32>,
    /// Whether it has to move its head, see [`has_head`].
    pub rotational: bool,
}

/// What kind of disk holds `path`. Network shares and unknown devices count as non-rotational.
pub fn disk_info(path: &Path) -> DiskInfo {
    let unknown = DiskInfo { number: None, rotational: false };
    let Some(root) = volume_root(path) else { return unknown };
    unsafe {
        let mut volume = [0u16; 64];
        if GetVolumeNameForVolumeMountPointW(PCWSTR(root.as_ptr()), &mut volume).is_err() {
            return unknown;
        }
        // "\\?\Volume{...}\" names the root folder; without the last backslash it names the device.
        let len = volume.iter().position(|c| *c == 0).unwrap_or(0);
        if len > 0 && volume[len - 1] == b'\\' as u16 {
            volume[len - 1] = 0;
        }
        // No access rights are needed for these queries, so this works without elevation.
        let Ok(device) = CreateFileW(
            PCWSTR(volume.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) else {
            return unknown;
        };
        let info = DiskInfo { number: device_number(device), rotational: has_head(seek_penalty(device), || bus_type(device)) };
        let _ = CloseHandle(device);
        info
    }
}

/// Whether a disk has to move its head. If it says so itself, that is how it is, also for an SSD in a USB case. Many of these cases do not
/// pass the question on, though, and then there could be anything in them. To take an SSD for a hard disk costs a little time, and the other
/// way round costs a lot of it. Disks inside of the computer that do not answer are something else: behind a RAID controller or in a virtual
/// machine, that says nothing about them, and it would be a pity to slow down an SSD.
fn has_head(penalty: Option<bool>, bus: impl FnOnce() -> Option<STORAGE_BUS_TYPE>) -> bool {
    penalty.unwrap_or_else(|| bus().is_some_and(|bus| [BusTypeUsb, BusType1394].contains(&bus)))
}

/// `None` if the disk does not know the question.
unsafe fn seek_penalty(device: HANDLE) -> Option<bool> {
    property::<DEVICE_SEEK_PENALTY_DESCRIPTOR>(device, StorageDeviceSeekPenaltyProperty).map(|answer| answer.IncursSeekPenalty != 0)
}

unsafe fn bus_type(device: HANDLE) -> Option<STORAGE_BUS_TYPE> {
    // The names of the disk would follow. Without room for them, there is still everything else.
    property::<STORAGE_DEVICE_DESCRIPTOR>(device, StorageDeviceProperty).map(|answer| answer.BusType)
}

/// `T` has to be what belongs to this property, and nothing but numbers.
unsafe fn property<T: Default>(device: HANDLE, id: STORAGE_PROPERTY_ID) -> Option<T> {
    let query = STORAGE_PROPERTY_QUERY { PropertyId: id, QueryType: PropertyStandardQuery, ..Default::default() };
    let mut result = T::default();
    let mut returned = 0;
    DeviceIoControl(
        device,
        IOCTL_STORAGE_QUERY_PROPERTY,
        Some(&query as *const _ as *const _),
        size_of_val(&query) as u32,
        Some(&mut result as *mut _ as *mut _),
        size_of_val(&result) as u32,
        Some(&mut returned),
        None,
    )
    .ok()?;
    Some(result)
}
unsafe fn device_number(device: HANDLE) -> Option<u32> {
    let mut result = STORAGE_DEVICE_NUMBER::default();
    let mut returned = 0;
    DeviceIoControl(
        device,
        IOCTL_STORAGE_GET_DEVICE_NUMBER,
        None,
        0,
        Some(&mut result as *mut _ as *mut _),
        size_of_val(&result) as u32,
        Some(&mut returned),
        None,
    )
    .ok()?;
    Some(result.DeviceNumber)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use windows::Win32::Storage::FileSystem::{
        BusTypeAta, BusTypeAtapi, BusTypeFileBackedVirtual, BusTypeMmc, BusTypeNvme, BusTypeRAID, BusTypeSCM, BusTypeSas, BusTypeSata, BusTypeScsi,
        BusTypeSd, BusTypeSpaces, BusTypeUfs, BusTypeUnknown, BusTypeVirtual, BusTypeiScsi,
    };

    thread_local! {
        static LIMIT: Cell<Option<u64>> = const { Cell::new(None) };
    }

    pub fn pretended_limit() -> Option<u64> {
        LIMIT.get()
    }

    /// As if no file could get larger than that wherever this thread looks. Nobody wants to write 4 GB to find out what happens then.
    pub fn with_file_limit<T>(bytes: u64, work: impl FnOnce() -> T) -> T {
        /// Even if a test fails, the next one on this thread begins without it.
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                LIMIT.set(None);
            }
        }
        LIMIT.set(Some(bytes));
        let _reset = Reset;
        work()
    }

    #[test]
    fn only_old_file_systems_limit_the_size_of_a_file() {
        for name in ["FAT32", "FAT", "fat32"] {
            assert_eq!(limit_of(name), Some(0xFFFF_FFFF), "{name}");
        }
        for name in ["NTFS", "exFAT", "ReFS", "CDFS", "UDF", ""] {
            assert_eq!(limit_of(name), None, "{name}");
        }
        // The tests can be on any disk, but every one of them has a file system with a name.
        let dir = std::env::temp_dir();
        let name = file_system(&dir).unwrap();
        assert!(!name.is_empty() && file_system(&dir.join("not").join("there.txt")) == Some(name.clone()));
        assert_eq!((max_file_size(&dir), max_file_size(Path::new(""))), (limit_of(&name), None));
        assert_eq!((with_file_limit(5, || max_file_size(&dir)), max_file_size(&dir)), (Some(5), limit_of(&name)));
    }

    #[test]
    fn disks_are_what_they_say() {
        // Whoever answers is not asked for anything else, whatever it is connected to.
        for answer in [false, true] {
            assert_eq!(has_head(Some(answer), || panic!("nobody has to ask for that")), answer);
        }
        assert!([BusTypeUsb, BusType1394].into_iter().all(|bus| has_head(None, || Some(bus))));
        // An SSD in the computer is never taken for a hard disk, even if a driver keeps the answer to itself.
        for bus in [BusTypeUnknown, BusTypeScsi, BusTypeAtapi, BusTypeAta, BusTypeRAID, BusTypeiScsi, BusTypeSas, BusTypeSata, BusTypeSd, BusTypeMmc, BusTypeVirtual, BusTypeFileBackedVirtual, BusTypeSpaces, BusTypeNvme, BusTypeSCM, BusTypeUfs] {
            assert!(!has_head(None, || Some(bus)), "{bus:?}");
        }
        assert!(!has_head(None, || None));
    }

    /// Somebody may name a file without its folder.
    #[test]
    fn paths_begin_where_the_program_is() {
        let here = std::env::current_dir().unwrap();
        for path in ["not there.zip", r"not\there.zip", ".", r".\x", r"..\x"] {
            let (path, same) = (Path::new(path), here.join(path));
            assert!(file_system(path).is_some() && file_system(path) == file_system(&same), "{path:?}");
            assert_eq!((max_file_size(path), is_remote(path), disk_info(path)), (max_file_size(&same), is_remote(&same), disk_info(&same)), "{path:?}");
            assert_eq!((with_file_limit(5, || max_file_size(path)), free_space(path).is_some()), (Some(5), true), "{path:?}");
        }
        assert_eq!((with_file_limit(5, || max_file_size(Path::new(""))), free_space(Path::new("")), is_remote(Path::new(""))), (None, None, true));
    }
}
