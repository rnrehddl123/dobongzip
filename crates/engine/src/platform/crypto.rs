//! The ciphers and checksums of Windows. The error is the number that Windows gives.

use std::ffi::c_void;
use std::{io, ptr};

/// These stand for the algorithms without having to open them.
const BCRYPT_SHA256_ALG_HANDLE: *mut c_void = 0x41 as _;
const BCRYPT_HMAC_SHA1_ALG_HANDLE: *mut c_void = 0xA1 as _;
const BCRYPT_AES_ECB_ALG_HANDLE: *mut c_void = 0x1B1 as _;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;

// Declared here, because that takes no further part of the "windows" crate.
windows_core::link!("bcrypt.dll" "system" fn BCryptHash(algorithm: *mut c_void, secret: *const u8, secret_len: u32, input: *const u8, input_len: u32, output: *mut u8, output_len: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptGenRandom(algorithm: *mut c_void, data: *mut u8, len: u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptDeriveKeyPBKDF2(prf: *mut c_void, password: *const u8, password_len: u32, salt: *const u8, salt_len: u32, rounds: u64, key: *mut u8, key_len: u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptGenerateSymmetricKey(algorithm: *mut c_void, key: *mut *mut c_void, object: *mut u8, object_len: u32, secret: *const u8, secret_len: u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptEncrypt(key: *mut c_void, input: *const u8, input_len: u32, padding: *const c_void, iv: *mut u8, iv_len: u32, output: *mut u8, output_len: u32, written: *mut u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptDestroyKey(key: *mut c_void) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptCreateHash(algorithm: *mut c_void, hash: *mut *mut c_void, object: *mut u8, object_len: u32, secret: *const u8, secret_len: u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptHashData(hash: *mut c_void, input: *const u8, input_len: u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptFinishHash(hash: *mut c_void, output: *mut u8, output_len: u32, flags: u32) -> i32);
windows_core::link!("bcrypt.dll" "system" fn BCryptDestroyHash(hash: *mut c_void) -> i32);

fn checked(status: i32) -> Result<(), i32> {
    if status == 0 { Ok(()) } else { Err(status) }
}

/// Windows takes no more than 4 GB at once.
fn len_of(data: &[u8]) -> Result<u32, i32> {
    u32::try_from(data.len()).map_err(|_| STATUS_INVALID_PARAMETER)
}

/// Something that Windows keeps, and how to give it back.
struct Handle(*mut c_void, unsafe extern "system" fn(*mut c_void) -> i32);

// Only one thread at a time has it, and it does not matter which one that is.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { (self.1)(self.0) };
    }
}

pub fn sha256(data: &[u8]) -> io::Result<[u8; 32]> {
    let len = u32::try_from(data.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut sum = [0; 32];
    match unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, ptr::null(), 0, data.as_ptr(), len, sum.as_mut_ptr(), 32) } {
        0 => Ok(sum),
        status => Err(io::Error::other(format!("BCryptHash: 0x{status:08X}"))),
    }
}

/// Fills all of it with what nobody can guess.
pub fn random(out: &mut [u8]) -> Result<(), i32> {
    let len = len_of(out)?;
    checked(unsafe { BCryptGenRandom(ptr::null_mut(), out.as_mut_ptr(), len, BCRYPT_USE_SYSTEM_PREFERRED_RNG) })
}

/// Makes a key as long as `key` from a password, with PBKDF2 and HMAC-SHA1.
pub fn derive_key(password: &[u8], salt: &[u8], rounds: u64, key: &mut [u8]) -> Result<(), i32> {
    let (password_len, salt_len, key_len) = (len_of(password)?, len_of(salt)?, len_of(key)?);
    checked(unsafe {
        BCryptDeriveKeyPBKDF2(BCRYPT_HMAC_SHA1_ALG_HANDLE, password.as_ptr(), password_len, salt.as_ptr(), salt_len, rounds, key.as_mut_ptr(), key_len, 0)
    })
}

/// AES that encrypts every block on its own.
pub struct Aes(Handle);

impl Aes {
    pub fn new(key: &[u8]) -> Result<Aes, i32> {
        let (len, mut raw) = (len_of(key)?, ptr::null_mut());
        checked(unsafe { BCryptGenerateSymmetricKey(BCRYPT_AES_ECB_ALG_HANDLE, &mut raw, ptr::null_mut(), 0, key.as_ptr(), len, 0) })?;
        Ok(Aes(Handle(raw, BCryptDestroyKey)))
    }

    /// What comes out takes the place of what goes in.
    #[inline]
    pub fn encrypt(&mut self, blocks: &mut [[u8; 16]]) -> Result<(), i32> {
        let data = blocks.as_flattened_mut();
        let (len, place, mut written) = (len_of(data)?, data.as_mut_ptr(), 0);
        checked(unsafe { BCryptEncrypt(self.0.0, place, len, ptr::null(), ptr::null_mut(), 0, place, len, &mut written, 0) })
    }
}

pub struct HmacSha1(Handle);

impl HmacSha1 {
    pub fn new(key: &[u8]) -> Result<HmacSha1, i32> {
        let (len, mut raw) = (len_of(key)?, ptr::null_mut());
        checked(unsafe { BCryptCreateHash(BCRYPT_HMAC_SHA1_ALG_HANDLE, &mut raw, ptr::null_mut(), 0, key.as_ptr(), len, 0) })?;
        Ok(HmacSha1(Handle(raw, BCryptDestroyHash)))
    }

    #[inline]
    pub fn update(&mut self, data: &[u8]) -> Result<(), i32> {
        let len = len_of(data)?;
        checked(unsafe { BCryptHashData(self.0.0, data.as_ptr(), len, 0) })
    }

    pub fn finish(self) -> Result<[u8; 20], i32> {
        let mut sum = [0; 20];
        checked(unsafe { BCryptFinishHash(self.0.0, sum.as_mut_ptr(), sum.len() as u32, 0) })?;
        Ok(sum)
    }
}
