//! Disks, and what they are like.

use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_GET_DEVICE_NUMBER,
    IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows_core::PCWSTR;

use super::path::{long_path, wide};

/// Free bytes available to this user on the volume that holds `path` (or its nearest existing parent).
pub fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.is_dir())?;
    let name = wide(existing.as_os_str());
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(name.as_ptr()), Some(&mut free), None, None).ok()? };
    Some(free)
}

/// Root folder of the volume that holds `path` (or its nearest existing parent), null-terminated.
fn volume_root(path: &Path) -> Option<Vec<u16>> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskInfo {
    /// Physical disk number, when the volume lives on a single disk.
    pub number: Option<u32>,
    /// True only for drives that report a seek penalty (spinning disks).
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
        let info = DiskInfo { number: device_number(device), rotational: seek_penalty(device) };
        let _ = CloseHandle(device);
        info
    }
}

unsafe fn seek_penalty(device: HANDLE) -> bool {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut result = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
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
    .is_ok()
        && result.IncursSeekPenalty != 0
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
