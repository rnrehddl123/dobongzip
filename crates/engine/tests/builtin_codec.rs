//! A codec that is a part of the program. There can only be one in a program, so this file is one of its own. What the real functions do with
//! files is tested where they are built in, in `crates/cli`.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::null_mut;

use dz_engine::codec::{is_loaded, use_builtin, use_codec, use_verified_codec, Functions};

extern "C" fn right_version() -> u32 {
    1
}

extern "C" fn wrong_version() -> u32 {
    2
}

extern "C" fn deflate_new(_: i32) -> *mut c_void {
    null_mut()
}

extern "C" fn inflate_new() -> *mut c_void {
    null_mut()
}

extern "C" fn free(_: *mut c_void) {}

extern "C" fn reset(_: *mut c_void) -> i32 {
    -2
}

unsafe extern "C" fn chunk(_: *mut c_void, _: *const u8, _: usize, _: *const u8, _: usize, _: i32, _: *mut u8, _: usize, _: *mut usize) -> i32 {
    -2
}

unsafe extern "C" fn step(_: *mut c_void, _: *const u8, _: usize, _: *mut usize, _: *mut u8, _: usize, _: *mut usize) -> i32 {
    -2
}

#[test]
fn there_is_only_one_and_it_has_the_right_version() {
    let functions = Functions { version: right_version, deflate_new, deflate_chunk: chunk, deflate_free: free, inflate_new, inflate_reset: reset, inflate_step: step, inflate_free: free };
    // One that is refused leaves room for another.
    assert!(unsafe { use_builtin(Functions { version: wrong_version, ..functions }) }.is_err() && !is_loaded());
    unsafe { use_builtin(functions) }.unwrap();
    assert!(is_loaded());
    unsafe { use_builtin(functions) }.unwrap();
    // A file is another one, whatever is in it.
    let file = Path::new(r"C:\dz_codec.dll");
    let refused = use_codec(file).unwrap_err().to_string();
    assert!(refused.contains("이미 쓰고"), "{refused}");
    assert_eq!(use_verified_codec(file, 1, [0; 32]).unwrap_err().to_string(), refused);
    assert!(is_loaded());
}
