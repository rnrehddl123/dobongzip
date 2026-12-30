//! Raw 7-Zip interfaces and the loader for the bundled 7z.dll.
//!
//! Declarations follow CPP/7zip/{IStream,IProgress,IPassword,ICoder}.h and Archive/IArchive.h (26.06).
//! Interface pointers are plain `*mut c_void` so that reference ownership stays explicit.
#![allow(non_snake_case, non_camel_case_types, clippy::missing_safety_doc, clippy::too_many_arguments)]

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use windows::Win32::Foundation::{FreeLibrary, SysAllocStringLen, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_FLAGS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_core::{interface, s, IUnknown, BSTR, GUID};
/// What everybody needs who talks to 7-Zip, or whom it calls back.
pub(crate) use windows_core::{implement, Interface, HRESULT};

use crate::lang::tr;
use crate::trf;
use crate::util;

pub const S_OK: HRESULT = HRESULT(0);
pub const S_FALSE: HRESULT = HRESULT(1);
pub const E_ABORT: HRESULT = HRESULT(0x8000_4004_u32 as i32);
pub const E_POINTER: HRESULT = HRESULT(0x8000_4003_u32 as i32);
pub const E_FAIL: HRESULT = HRESULT(0x8000_4005_u32 as i32);
pub const E_NOTIMPL: HRESULT = HRESULT(0x8000_4001_u32 as i32);
pub const E_OUTOFMEMORY: HRESULT = HRESULT(0x8007_000E_u32 as i32);
pub const E_INVALIDARG: HRESULT = HRESULT(0x8007_0057_u32 as i32);

// ---- streams ----

#[interface("23170F69-40C1-278A-0000-000300010000")]
pub unsafe trait ISequentialInStream: IUnknown {
    pub fn Read(&self, data: *mut c_void, size: u32, processed: *mut u32) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000300020000")]
pub unsafe trait ISequentialOutStream: IUnknown {
    pub fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000300030000")]
pub unsafe trait IInStream: ISequentialInStream {
    pub fn Seek(&self, offset: i64, origin: u32, new_pos: *mut u64) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000300040000")]
pub unsafe trait IOutStream: ISequentialOutStream {
    pub fn Seek(&self, offset: i64, origin: u32, new_pos: *mut u64) -> HRESULT;
    pub fn SetSize(&self, size: u64) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000300060000")]
pub unsafe trait IStreamGetSize: IUnknown {
    pub fn GetSize(&self, size: *mut u64) -> HRESULT;
}

// ---- compression methods without an archive around them ----

#[interface("23170F69-40C1-278A-0000-000400050000")]
pub unsafe trait ICompressCoder: IUnknown {
    pub fn Code(&self, input: *mut c_void, output: *mut c_void, in_size: *const u64, out_size: *const u64, progress: *mut c_void) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000400200000")]
pub unsafe trait ICompressSetCoderProperties: IUnknown {
    pub fn SetCoderProperties(&self, ids: *const u32, values: *const PropVar, count: u32) -> HRESULT;
}

pub mod coder_prop {
    pub const NUM_FAST_BYTES: u32 = 8;
    pub const LEVEL: u32 = 15;
}

pub mod method_id {
    pub const DEFLATE: u64 = 0x04_0108;
}

// ---- progress, passwords ----

#[interface("23170F69-40C1-278A-0000-000000050000")]
pub unsafe trait IProgress: IUnknown {
    pub fn SetTotal(&self, total: u64) -> HRESULT;
    pub fn SetCompleted(&self, completed: *const u64) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000500100000")]
pub unsafe trait ICryptoGetTextPassword: IUnknown {
    pub fn CryptoGetTextPassword(&self, password: *mut *const u16) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000500110000")]
pub unsafe trait ICryptoGetTextPassword2: IUnknown {
    pub fn CryptoGetTextPassword2(&self, defined: *mut i32, password: *mut *const u16) -> HRESULT;
}

// ---- archives ----

#[interface("23170F69-40C1-278A-0000-000600030000")]
pub unsafe trait ISetProperties: IUnknown {
    pub fn SetProperties(&self, names: *const *const u16, values: *const PropVar, count: u32) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600090000")]
pub unsafe trait IArchiveRequestMemoryUseCallback: IUnknown {
    pub fn RequestMemoryUse(
        &self,
        flags: u32,
        index_type: u32,
        index: u32,
        path: *const u16,
        required: u64,
        allowed: *mut u64,
        answer: *mut u32,
    ) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600100000")]
pub unsafe trait IArchiveOpenCallback: IUnknown {
    pub fn SetTotal(&self, files: *const u64, bytes: *const u64) -> HRESULT;
    pub fn SetCompleted(&self, files: *const u64, bytes: *const u64) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600200000")]
pub unsafe trait IArchiveExtractCallback: IProgress {
    pub fn GetStream(&self, index: u32, out: *mut *mut c_void, ask_mode: i32) -> HRESULT;
    pub fn PrepareOperation(&self, ask_mode: i32) -> HRESULT;
    pub fn SetOperationResult(&self, result: i32) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600220000")]
pub unsafe trait IArchiveExtractCallbackMessage2: IUnknown {
    pub fn ReportExtractResult(&self, index_type: u32, index: u32, result: i32) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600300000")]
pub unsafe trait IArchiveOpenVolumeCallback: IUnknown {
    pub fn GetProperty(&self, prop: u32, value: *mut PropVar) -> HRESULT;
    pub fn GetStream(&self, name: *const u16, stream: *mut *mut c_void) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600600000")]
pub unsafe trait IInArchive: IUnknown {
    pub fn Open(&self, stream: *mut c_void, max_check: *const u64, callback: *mut c_void) -> HRESULT;
    pub fn Close(&self) -> HRESULT;
    pub fn GetNumberOfItems(&self, count: *mut u32) -> HRESULT;
    pub fn GetProperty(&self, index: u32, prop: u32, value: *mut PropVar) -> HRESULT;
    pub fn Extract(&self, indices: *const u32, count: u32, test: i32, callback: *mut c_void) -> HRESULT;
    pub fn GetArchiveProperty(&self, prop: u32, value: *mut PropVar) -> HRESULT;
    pub fn GetNumberOfProperties(&self, count: *mut u32) -> HRESULT;
    pub fn GetPropertyInfo(&self, index: u32, name: *mut *const u16, prop: *mut u32, vt: *mut u16) -> HRESULT;
    pub fn GetNumberOfArchiveProperties(&self, count: *mut u32) -> HRESULT;
    pub fn GetArchivePropertyInfo(&self, index: u32, name: *mut *const u16, prop: *mut u32, vt: *mut u16) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600800000")]
pub unsafe trait IArchiveUpdateCallback: IProgress {
    pub fn GetUpdateItemInfo(&self, index: u32, new_data: *mut i32, new_props: *mut i32, in_archive: *mut u32) -> HRESULT;
    pub fn GetProperty(&self, index: u32, prop: u32, value: *mut PropVar) -> HRESULT;
    pub fn GetStream(&self, index: u32, stream: *mut *mut c_void) -> HRESULT;
    pub fn SetOperationResult(&self, result: i32) -> HRESULT;
}

#[interface("23170F69-40C1-278A-0000-000600A00000")]
pub unsafe trait IOutArchive: IUnknown {
    pub fn UpdateItems(&self, out: *mut c_void, count: u32, callback: *mut c_void) -> HRESULT;
    pub fn GetFileTimeType(&self, kind: *mut u32) -> HRESULT;
}

// ---- property ids (PropID.h) ----

pub mod pid {
    pub const PATH: u32 = 3;
    pub const NAME: u32 = 4;
    pub const IS_DIR: u32 = 6;
    pub const SIZE: u32 = 7;
    pub const PACK_SIZE: u32 = 8;
    pub const ATTRIB: u32 = 9;
    pub const CTIME: u32 = 10;
    pub const ATIME: u32 = 11;
    pub const MTIME: u32 = 12;
    pub const SOLID: u32 = 13;
    pub const ENCRYPTED: u32 = 15;
    pub const SPLIT_AFTER: u32 = 17;
    pub const CRC: u32 = 19;
    pub const IS_ANTI: u32 = 21;
    pub const METHOD: u32 = 22;
    pub const BLOCK: u32 = 27;
    pub const COMMENT: u32 = 28;
    pub const OFFSET: u32 = 36;
    pub const NUM_VOLUMES: u32 = 39;
    pub const PHYSICAL_SIZE: u32 = 44;
    pub const POSIX_ATTRIB: u32 = 53;
    pub const SYM_LINK: u32 = 54;
    pub const IS_ALT_STREAM: u32 = 63;
    pub const IS_AUX: u32 = 64;
    pub const ERROR_FLAGS: u32 = 71;
    pub const HARD_LINK: u32 = 90;
}

pub mod error_flags {
    pub const IS_NOT_ARC: u32 = 1 << 0;
    pub const HEADERS_ERROR: u32 = 1 << 1;
    pub const ENCRYPTED_HEADERS_ERROR: u32 = 1 << 2;
    pub const UNEXPECTED_END: u32 = 1 << 5;
}

pub mod op_result {
    pub const OK: i32 = 0;
    pub const UNSUPPORTED_METHOD: i32 = 1;
    pub const DATA_ERROR: i32 = 2;
    pub const CRC_ERROR: i32 = 3;
    pub const UNAVAILABLE: i32 = 4;
    pub const UNEXPECTED_END: i32 = 5;
    pub const DATA_AFTER_END: i32 = 6;
    pub const IS_NOT_ARC: i32 = 7;
    pub const HEADERS_ERROR: i32 = 8;
    pub const WRONG_PASSWORD: i32 = 9;
}

pub const ASK_EXTRACT: i32 = 0;
pub const FLAG_FIND_SIGNATURE: u32 = 1 << 3;

// ---- PROPVARIANT ----

const VT_EMPTY: u16 = 0;
const VT_I4: u16 = 3;
const VT_BSTR: u16 = 8;
const VT_BOOL: u16 = 11;
const VT_UI1: u16 = 17;
const VT_UI2: u16 = 18;
const VT_UI4: u16 = 19;
const VT_I8: u16 = 20;
const VT_UI8: u16 = 21;
const VT_FILETIME: u16 = 64;

/// The subset of PROPVARIANT that 7-Zip uses. Same size and layout as the real one on x64.
#[repr(C)]
pub struct PropVar {
    vt: u16,
    reserved: [u16; 3],
    value: u64,
    value2: u64,
}

// With 32 bits it would look different.
const _: () = assert!(size_of::<*const u16>() == 8 && size_of::<PropVar>() == 24);

impl Default for PropVar {
    fn default() -> Self {
        Self { vt: VT_EMPTY, reserved: [0; 3], value: 0, value2: 0 }
    }
}

impl Drop for PropVar {
    fn drop(&mut self) {
        if self.vt == VT_BSTR {
            drop(unsafe { BSTR::from_raw(self.value as *const u16) });
        }
    }
}

impl PropVar {
    fn with(vt: u16, value: u64) -> Self {
        Self { vt, reserved: [0; 3], value, value2: 0 }
    }

    pub fn from_bool(value: bool) -> Self {
        Self::with(VT_BOOL, if value { 0xFFFF } else { 0 })
    }

    pub fn from_u32(value: u32) -> Self {
        Self::with(VT_UI4, value as u64)
    }

    pub fn from_u64(value: u64) -> Self {
        Self::with(VT_UI8, value)
    }

    pub fn from_filetime(value: u64) -> Self {
        Self::with(VT_FILETIME, value)
    }

    pub fn from_text(value: &str) -> Self {
        Self::with(VT_BSTR, alloc_bstr(value) as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.vt == VT_EMPTY
    }

    /// Raw UTF-16 contents of a string value. Binary values (GUIDs, signatures) use this too.
    fn bstr_bytes(&self) -> Option<&[u8]> {
        if self.vt != VT_BSTR || self.value == 0 {
            return None;
        }
        // SysStringByteLen keeps odd byte counts, which signatures need.
        let ptr = self.value as *const u8;
        unsafe {
            let len = (ptr as *const u32).sub(1).read_unaligned() as usize;
            Some(std::slice::from_raw_parts(ptr, len))
        }
    }

    pub fn as_string(&self) -> Option<String> {
        if self.vt != VT_BSTR {
            return None;
        }
        let bytes = self.bstr_bytes().unwrap_or(&[]);
        let wide: Vec<u16> = bytes.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        Some(String::from_utf16_lossy(&wide))
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self.vt {
            VT_UI1 => Some(self.value & 0xFF),
            VT_UI2 => Some(self.value & 0xFFFF),
            VT_UI4 | VT_I4 => Some(self.value & 0xFFFF_FFFF),
            VT_UI8 | VT_I8 => Some(self.value),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_u64().map(|v| v as u32)
    }

    pub fn as_bool(&self) -> bool {
        self.vt == VT_BOOL && self.value & 0xFFFF != 0
    }

    pub fn as_filetime(&self) -> Option<u64> {
        (self.vt == VT_FILETIME && self.value != 0).then_some(self.value)
    }

    /// Hands the value to 7-Zip through an out parameter; 7-Zip frees it.
    pub unsafe fn write_to(self, target: *mut PropVar) -> HRESULT {
        if target.is_null() {
            return E_POINTER;
        }
        target.write(self);
        S_OK
    }
}

/// Allocates a BSTR owned by the caller. Null when there is no memory left.
fn alloc_bstr(value: &str) -> *const u16 {
    let wide: Vec<u16> = value.encode_utf16().collect();
    unsafe { SysAllocStringLen(Some(&wide)).into_raw() }
}

/// Hands a password to 7-Zip through an out parameter; 7-Zip frees it.
pub unsafe fn write_password(password: &str, target: *mut *const u16) -> HRESULT {
    if target.is_null() {
        return E_POINTER;
    }
    *target = alloc_bstr(password);
    if (*target).is_null() {
        E_OUTOFMEMORY
    } else {
        S_OK
    }
}

pub unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

// ---- loader ----

static DLL: &[u8] = include_bytes!("../assets/7z.dll");
pub const DLL_VERSION: &str = "26.07";

#[derive(Debug, Clone)]
pub struct Format {
    pub name: String,
    pub clsid: GUID,
    /// (extension, extension given to the decompressed file or empty)
    pub extensions: Vec<(String, String)>,
    pub can_write: bool,
    pub signatures: Vec<Vec<u8>>,
    pub signature_offset: usize,
    pub flags: u32,
}

impl Format {
    pub fn has_extension(&self, ext: &str) -> bool {
        self.extensions.iter().any(|(e, _)| e.eq_ignore_ascii_case(ext))
    }
}

type CreateObjectFn = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CountFn = unsafe extern "system" fn(*mut u32) -> HRESULT;
type PropertyFn = unsafe extern "system" fn(u32, u32, *mut PropVar) -> HRESULT;

type CreateCoderFn = unsafe extern "system" fn(u32, *const GUID, *mut *mut c_void) -> HRESULT;

pub struct Library {
    create: CreateObjectFn,
    pub formats: Vec<Format>,
    /// `None` if another library than the built-in one does not have them.
    encoders: Option<Encoders>,
}

struct Encoders {
    create: CreateCoderFn,
    /// The method of every encoder, and its number in the library.
    list: Vec<(u64, u32)>,
}

static OTHER: OnceLock<PathBuf> = OnceLock::new();

/// Loads this library instead of the built-in one. Has to be called before anything else.
/// Only full paths with a drive letter count: what lies on a network share belongs to someone else.
pub fn use_library(path: PathBuf) {
    let is_drive = |c: Component| matches!(c, Component::Prefix(p) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)));
    if path.is_absolute() && path.components().next().is_some_and(is_drive) {
        let _ = OTHER.set(path);
    }
}

impl Library {
    /// The engine is loaded once per process and never unloaded. If that has not worked, whoever asks next tries it again.
    pub fn get() -> Result<&'static Library, String> {
        static LIBRARY: Kept<Library> = Kept::new();
        LIBRARY.get_or_try(Library::load)
    }

    fn load() -> Result<Library, String> {
        let (path, _unchanged, folders) = match OTHER.get() {
            Some(path) => (path.clone(), None, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32),
            None => {
                let (path, file) = find_dll(util::bundle_dir(), &util::cache_dir())?;
                // It needs nothing from its own folder, where other programs can leave files as well.
                (path, Some(file), LOAD_LIBRARY_SEARCH_SYSTEM32)
            }
        };
        Library::open(&path, folders)
    }

    /// One that turns out to be something else is let go of again. Otherwise nobody could put the right one in its place, and every
    /// attempt would load it once more.
    fn open(path: &Path, folders: LOAD_LIBRARY_FLAGS) -> Result<Library, String> {
        let module = load_module(path, folders)
            .map_err(|e| trf!("압축 엔진(7z.dll)을 불러오지 못했습니다: {}", "Could not load the compression engine (7z.dll): {}", e.message()))?;
        let library = Library::of(&module)?;
        std::mem::forget(module);
        Ok(library)
    }

    /// Only good for as long as the module is loaded.
    fn of(&Module(module): &Module) -> Result<Library, String> {
        unsafe {
            let missing = || tr("압축 엔진(7z.dll)의 형식이 올바르지 않습니다.", "The compression engine (7z.dll) is not valid.").to_string();
            let create: CreateObjectFn =
                std::mem::transmute(GetProcAddress(module, s!("CreateObject")).ok_or_else(missing)?);
            let count: CountFn =
                std::mem::transmute(GetProcAddress(module, s!("GetNumberOfFormats")).ok_or_else(missing)?);
            let property: PropertyFn =
                std::mem::transmute(GetProcAddress(module, s!("GetHandlerProperty2")).ok_or_else(missing)?);
            let mut n = 0;
            if count(&mut n).is_err() || n == 0 {
                return Err(missing());
            }
            let formats = (0..n).filter_map(|i| read_format(property, i)).collect();
            Ok(Library { create, formats, encoders: read_encoders(module) })
        }
    }

    pub fn format(&self, name: &str) -> Option<&Format> {
        self.formats.iter().find(|f| f.name.eq_ignore_ascii_case(name))
    }

    pub fn create_in(&self, format: &Format) -> Result<IInArchive, HRESULT> {
        self.create(format)
    }

    pub fn create_out(&self, format: &Format) -> Result<IOutArchive, HRESULT> {
        self.create(format)
    }

    /// Compresses with nothing but this method (see [`method_id`]). Not every library can do that, so there has to be
    /// another way as well.
    pub fn create_encoder(&self, method_id: u64) -> Result<ICompressCoder, HRESULT> {
        let encoders = self.encoders.as_ref().ok_or(E_NOTIMPL)?;
        let (_, index) = encoders.list.iter().find(|(id, _)| *id == method_id).ok_or(E_NOTIMPL)?;
        let mut raw = std::ptr::null_mut();
        unsafe {
            let hr = (encoders.create)(*index, &ICompressCoder::IID, &mut raw);
            if hr.is_err() || raw.is_null() {
                return Err(if hr.is_err() { hr } else { E_FAIL });
            }
            Ok(ICompressCoder::from_raw(raw))
        }
    }

    fn create<T: Interface>(&self, format: &Format) -> Result<T, HRESULT> {
        let mut raw = std::ptr::null_mut();
        unsafe {
            let hr = (self.create)(&format.clsid, &T::IID, &mut raw);
            if hr.is_err() || raw.is_null() {
                return Err(if hr.is_err() { hr } else { E_FAIL });
            }
            Ok(T::from_raw(raw))
        }
    }
}

unsafe fn read_encoders(module: HMODULE) -> Option<Encoders> {
    const ID: u32 = 0;
    const ENCODER: u32 = 3;
    let create: CreateCoderFn = std::mem::transmute(GetProcAddress(module, s!("CreateEncoder"))?);
    let count: CountFn = std::mem::transmute(GetProcAddress(module, s!("GetNumberOfMethods"))?);
    let property: PropertyFn = std::mem::transmute(GetProcAddress(module, s!("GetMethodProperty"))?);
    let mut n = 0;
    if count(&mut n).is_err() {
        return None;
    }
    let get = |index: u32, id: u32| {
        let mut value = PropVar::default();
        let _ = property(index, id, &mut value);
        value
    };
    let list = (0..n).filter(|i| !get(*i, ENCODER).is_empty()).filter_map(|i| Some((get(i, ID).as_u64()?, i))).collect();
    Some(Encoders { create, list })
}

/// Every file extension the engine can open, plus the volume suffixes.
pub fn known_extensions() -> Vec<String> {
    let mut list: Vec<String> = Library::get()
        .map(|lib| lib.formats.iter().flat_map(|f| f.extensions.iter().map(|(e, _)| e.to_lowercase())).collect())
        .unwrap_or_default();
    list.sort();
    list.dedup();
    list
}

unsafe fn read_format(property: PropertyFn, index: u32) -> Option<Format> {
    let get = |id: u32| {
        let mut value = PropVar::default();
        let _ = property(index, id, &mut value);
        value
    };
    let name = get(0).as_string()?;
    let clsid = {
        let value = get(1);
        let b = value.bstr_bytes().filter(|b| b.len() == 16)?;
        GUID::from_values(
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
        )
    };
    let exts = get(2).as_string().unwrap_or_default();
    let add = get(3).as_string().unwrap_or_default();
    let add: Vec<&str> = add.split_whitespace().collect();
    let extensions = exts
        .split_whitespace()
        .enumerate()
        .map(|(i, e)| (e.to_string(), add.get(i).filter(|a| **a != "*").map(|a| a.to_string()).unwrap_or_default()))
        .collect();
    let mut signatures = Vec::new();
    if let Some(sig) = get(6).bstr_bytes().filter(|b| !b.is_empty()) {
        signatures.push(sig.to_vec());
    }
    if let Some(mut data) = get(7).bstr_bytes() {
        // Sequence of (length, bytes).
        while let Some((&len, rest)) = data.split_first() {
            let len = len as usize;
            if len == 0 || len > rest.len() {
                break;
            }
            signatures.push(rest[..len].to_vec());
            data = &rest[len..];
        }
    }
    Some(Format {
        name,
        clsid,
        extensions,
        can_write: get(4).as_bool(),
        signatures,
        signature_offset: get(8).as_u32().unwrap_or(0) as usize,
        flags: get(11).as_u32().unwrap_or(0),
    })
}

/// Something that is made when somebody asks for it first, and only kept if that has worked.
struct Kept<T> {
    value: OnceLock<T>,
    /// Why it has not worked the last time. Only one at a time tries it.
    turn: Mutex<String>,
    /// How often it has not worked.
    failures: AtomicU32,
    /// How many have asked for it so far without finding it.
    #[cfg(test)]
    arrived: AtomicU32,
}

impl<T> Kept<T> {
    const fn new() -> Kept<T> {
        Kept {
            value: OnceLock::new(),
            turn: Mutex::new(String::new()),
            failures: AtomicU32::new(0),
            #[cfg(test)]
            arrived: AtomicU32::new(0),
        }
    }

    fn get_or_try(&self, make: impl FnOnce() -> Result<T, String>) -> Result<&T, String> {
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        let failures = self.failures.load(Ordering::Acquire);
        #[cfg(test)]
        self.arrived.fetch_add(1, Ordering::Release);
        let mut reason = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        // Somebody has just tried in vain while this one was waiting. If everybody did that again, the last one would wait for all of them.
        if self.failures.load(Ordering::Acquire) != failures {
            return Err(reason.clone());
        }
        match make() {
            Ok(value) => Ok(self.value.get_or_init(|| value)),
            Err(e) => {
                reason.clone_from(&e);
                self.failures.fetch_add(1, Ordering::Release);
                Err(e)
            }
        }
    }
}

/// Tries again for about three seconds after errors that may pass. Virus scanners look at new libraries right after they were written, and
/// block them for a moment.
fn patiently<T, E>(may_pass: impl Fn(&E) -> bool, mut work: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    for wait in [50, 100, 200, 400, 800, 1500] {
        match work() {
            Err(e) if may_pass(&e) => std::thread::sleep(Duration::from_millis(wait)),
            result => return result,
        }
    }
    work()
}

/// A library that is loaded, for as long as this is there.
struct Module(HMODULE);

impl Drop for Module {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

fn load_module(path: &Path, folders: LOAD_LIBRARY_FLAGS) -> windows_core::Result<Module> {
    let wide = util::wide(path.as_os_str());
    let is_blocked = |e: &windows_core::Error| util::is_in_use(&io::Error::from_raw_os_error(e.code().0 & 0xFFFF));
    patiently(is_blocked, || unsafe { LoadLibraryExW(windows_core::PCWSTR(wide.as_ptr()), None, folders) }).map(Module)
}

/// Writes the embedded DLL to the per-user cache and returns its path. The cached copy is compared
/// byte for byte on every start, so a damaged or replaced file is never loaded. Nobody can change it
/// before the returned file is closed.
fn write_dll(dir: &Path) -> io::Result<(PathBuf, File)> {
    patiently(util::is_in_use, || fs::create_dir_all(dir))?;
    let path = dir.join(format!("7z-{DLL_VERSION}-{:08x}.dll", util::fnv1a(DLL) as u32));
    // Whoever is in the way may also have taken the new file away, or put something else there.
    let may_pass = |e: &io::Error| util::is_in_use(e) || matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData);
    let file = patiently(may_pass, || {
        if let Ok(file) = open_intact(&path) {
            return Ok(file);
        }
        let temp = dir.join(format!("{}.tmp", util::unique_id()));
        let placed = fs::write(&temp, DLL).and_then(|_| fs::rename(&temp, &path)).inspect_err(|_| drop(fs::remove_file(&temp)));
        // Other instances may be doing the same right now. Then it is there, although this one could not put it there.
        open_intact(&path).map_err(|e| placed.err().unwrap_or(e))
    })?;
    Ok((path, file))
}

fn open_intact(path: &Path) -> io::Result<File> {
    const FILE_SHARE_READ: u32 = 1;
    let mut file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)?;
    if file.metadata()?.len() != DLL.len() as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(DLL.len());
    file.read_to_end(&mut bytes)?;
    if bytes == DLL {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

/// What the library is called in the folder of a portable copy.
const BUNDLED: &str = "7z.dll";

/// The library as a file that can be loaded, and that nobody can change before the returned one is closed. Whatever else may lie next to
/// a portable copy is as good as nothing. There, the cache is in the same folder, and no other place is ever tried.
fn find_dll(bundle: Option<&Path>, cache: &Path) -> Result<(PathBuf, File), String> {
    let bundled = bundle.map(|dir| dir.join(BUNDLED));
    if let Some(path) = bundled.as_ref() {
        if let Ok(file) = patiently(util::is_in_use, || open_intact(path)) {
            return Ok((path.clone(), file));
        }
    }
    write_dll(cache).map_err(|e| {
        let reason = trf!("압축 엔진(7z.dll)을 준비하지 못했습니다: {e}", "Could not prepare the compression engine (7z.dll): {e}");
        let Some(path) = bundled else { return reason };
        let advice = trf!("쓰기가 금지된 드라이브에서는 이 버전의 포터블 패키지에 들어 있는 파일이 그대로 있어야 합니다.\n{}", "On a write-protected drive, the file from the portable package of this version has to be there.\n{}", path.display());
        format!("{reason}\n{advice}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;

    #[test]
    fn only_libraries_on_a_drive_replace_the_engine() {
        for path in [r"\\server\share\7z.dll", r"\\?\UNC\server\share\7z.dll", r"\\.\pipe\7z.dll", r"7z.dll", r"C:7z.dll", r"\7z.dll", ""] {
            use_library(path.into());
            assert_eq!(OTHER.get(), None, "{path}");
        }
    }

    #[test]
    fn encoders_are_found_by_their_method() {
        let library = Library::get().unwrap();
        assert!(library.create_encoder(method_id::DEFLATE).is_ok());
        assert_eq!(library.create_encoder(0x7777_7777).err(), Some(E_NOTIMPL));
        // Another library may only know archives.
        let other = Library { create: library.create, formats: Vec::new(), encoders: None };
        assert_eq!(other.create_encoder(method_id::DEFLATE).err(), Some(E_NOTIMPL));
    }

    #[test]
    fn the_checked_library_cannot_be_exchanged() {
        let dir = std::env::temp_dir().join(format!("dz-engine-{}", util::unique_id()));
        // Several instances that are started for the first time together.
        util::for_each_parallel(&[(); 8], 8, |_| drop(write_dll(&dir).unwrap()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let (path, file) = write_dll(&dir).unwrap();
        assert!(fs::write(&path, "something else").is_err());
        assert!(fs::remove_file(&path).is_err());
        drop(file);
        fs::write(&path, "something else").unwrap();
        assert!(open_intact(&path).is_err());
        assert!(open_intact(&write_dll(&dir).unwrap().0).is_ok());
        util::remove_tree(&dir).unwrap();
    }

    /// Somebody may open a portable copy for the first time on a drive that cannot be written to.
    #[test]
    fn the_library_next_to_a_portable_copy_is_as_good_as_the_cache() {
        let dir = std::env::temp_dir().join(format!("dz-bundle-{}", util::unique_id()));
        let (bundle, cache) = (dir.join("components"), dir.join("data").join("cache"));
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join(BUNDLED), DLL).unwrap();
        let (path, file) = find_dll(Some(&bundle), &cache).unwrap();
        assert_eq!((path, dir.join("data").exists()), (bundle.join(BUNDLED), false));
        // Nobody can exchange it before it is loaded.
        assert!(fs::write(bundle.join(BUNDLED), "x").is_err());
        drop(file);

        // One byte is different, one is missing, one is too much, it is a folder, and there is none.
        let mut other = DLL.to_vec();
        *other.last_mut().unwrap() ^= 1;
        let long = [DLL, b"x"].concat();
        fs::write(dir.join("file"), "").unwrap();
        for wrong in [Some(other.as_slice()), Some(&DLL[1..]), Some(&long), None] {
            let _ = fs::remove_file(bundle.join(BUNDLED));
            match wrong {
                Some(data) => fs::write(bundle.join(BUNDLED), data).unwrap(),
                None => fs::create_dir(bundle.join(BUNDLED)).unwrap(),
            }
            let (path, _) = find_dll(Some(&bundle), &cache).unwrap();
            assert!(path.starts_with(&cache));
            // Nothing can be written there either.
            let nowhere = dir.join("file").join("cache");
            let reason = find_dll(Some(&bundle), &nowhere).unwrap_err();
            assert!(reason.contains("포터블") && reason.contains("components"), "{reason}");
            assert!(!find_dll(None, &nowhere).unwrap_err().contains("포터블"));
        }
        util::remove_tree(&dir).unwrap();
    }

    /// It is loaded without trouble, but there is nothing of 7-Zip in it.
    #[test]
    fn a_library_that_is_something_else_is_let_go_of() {
        let dir = std::env::temp_dir().join(format!("dz-wrong-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("7z.dll");
        fs::copy(Path::new(&std::env::var_os("SystemRoot").unwrap()).join(r"System32\version.dll"), &path).unwrap();
        for _ in 0..2 {
            let reason = Library::open(&path, LOAD_LIBRARY_SEARCH_SYSTEM32).err().unwrap();
            assert!(reason.contains("올바르지"), "{reason}");
        }
        // As long as it is loaded, that is not possible.
        let module = load_module(&path, LOAD_LIBRARY_SEARCH_SYSTEM32).unwrap();
        assert!(fs::remove_file(&path).is_err());
        drop(module);
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    /// Until somebody has restarted the program, nothing would work otherwise.
    #[test]
    fn only_what_has_worked_is_kept() {
        let (kept, attempts) = (Kept::<u32>::new(), Cell::new(0));
        let get = |result: Result<u32, &str>| {
            kept.get_or_try(|| {
                attempts.set(attempts.get() + 1);
                result.map_err(String::from)
            })
        };
        assert_eq!((get(Err("blocked")), get(Err("still blocked"))), (Err("blocked".into()), Err("still blocked".into())));
        assert_eq!((get(Ok(7)), attempts.get()), (Ok(&7), 3));
        // From then on, nobody tries it any more.
        assert_eq!((get(Err("blocked")), get(Ok(8)), attempts.get()), (Ok(&7), Ok(&7), 3));
    }

    /// Several windows may ask at the same time. None of them has to wait until all of the others have given up.
    #[test]
    fn whoever_waits_hears_why_it_has_not_worked() {
        let (kept, attempts) = (Kept::<u32>::new(), AtomicU32::new(0));
        std::thread::scope(|scope| {
            let (began, begin) = std::sync::mpsc::channel();
            let (end, ended) = std::sync::mpsc::channel::<()>();
            let (kept, attempts) = (&kept, &attempts);
            let first = scope.spawn(move || {
                kept.get_or_try(|| {
                    began.send(()).unwrap();
                    ended.recv().unwrap();
                    Err("blocked".into())
                })
            });
            begin.recv().unwrap();
            let others: Vec<_> = (0..4).map(|_| scope.spawn(move || kept.get_or_try(|| Err(attempts.fetch_add(1, Ordering::Relaxed).to_string())))).collect();
            // Whoever has arrived knows of no failure yet, and hears of the one that is about to come.
            let since = Instant::now();
            while kept.arrived.load(Ordering::Acquire) < 5 {
                assert!(since.elapsed() < Duration::from_secs(60), "some of them never came");
                std::thread::yield_now();
            }
            end.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Err("blocked".into()));
            assert!(others.into_iter().all(|other| other.join().unwrap() == Err("blocked".into())));
        });
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
        // Whoever comes later tries it again.
        assert_eq!((kept.get_or_try(|| Err("still blocked".into())), kept.get_or_try(|| Ok(7))), (Err("still blocked".into()), Ok(&7)));
    }

    #[test]
    fn only_errors_that_may_pass_are_waited_for() {
        const SHARING_VIOLATION: i32 = 32;
        const ACCESS_DENIED: i32 = 5;
        const DISK_FULL: i32 = 112;
        // Every attempt takes the next one of these errors, and works once there are none left.
        let run = |errors: &[i32]| {
            let mut attempts = 0;
            let result = patiently(util::is_in_use, || {
                attempts += 1;
                errors.get(attempts - 1).map_or(Ok(()), |code| Err(io::Error::from_raw_os_error(*code)))
            });
            (result.map_err(|e| e.raw_os_error().unwrap()), attempts)
        };
        assert_eq!(run(&[]), (Ok(()), 1));
        assert_eq!(run(&[SHARING_VIOLATION, ACCESS_DENIED]), (Ok(()), 3));
        assert_eq!(run(&[DISK_FULL]), (Err(DISK_FULL), 1));
        assert_eq!(run(&[ACCESS_DENIED, DISK_FULL]), (Err(DISK_FULL), 2));
        // Somebody who does not let go at all.
        let since = Instant::now();
        assert_eq!(run(&[ACCESS_DENIED; 10]), (Err(ACCESS_DENIED), 7));
        assert!((3..10).contains(&since.elapsed().as_secs()), "{:?}", since.elapsed());
    }

    /// Like a virus scanner that takes longer than a third of a second.
    #[test]
    fn a_library_that_is_blocked_for_a_moment_is_loaded_after_all() {
        const NOBODY: u32 = 0;
        const LONG: Duration = Duration::from_millis(900);
        let dir = std::env::temp_dir().join(format!("dz-blocked-{}", util::unique_id()));
        let path = write_dll(&dir).unwrap().0;
        let block = || OpenOptions::new().read(true).share_mode(NOBODY).open(&path).unwrap();
        std::thread::scope(|scope| {
            let scanner = block();
            assert!(open_intact(&path).is_err());
            scope.spawn(move || {
                std::thread::sleep(LONG);
                drop(scanner);
            });
            let since = Instant::now();
            assert_eq!(write_dll(&dir).unwrap().0, path);
            assert!(since.elapsed() > LONG / 2);
        });
        // Nothing is left of the attempts.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        std::thread::scope(|scope| {
            let scanner = block();
            scope.spawn(move || {
                std::thread::sleep(LONG);
                drop(scanner);
            });
            let since = Instant::now();
            let module = load_module(&path, LOAD_LIBRARY_SEARCH_SYSTEM32).unwrap();
            assert!(since.elapsed() > LONG / 2);
            drop(module);
        });
        // Nobody waits for one that is not there.
        let since = Instant::now();
        assert!(load_module(&dir.join("missing.dll"), LOAD_LIBRARY_SEARCH_SYSTEM32).is_err() && since.elapsed().as_secs() < 2);
        util::remove_tree(&dir).unwrap();
    }
}
