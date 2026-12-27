//! dz_codec.dll: raw Deflate, without any header around it, for the engine of DobongZip. All the work is done by zlib-rs.
//!
//! Whoever calls this keeps every context to one thread at a time. Nothing in here unwinds into the caller: a panic becomes
//! an error, and the context that it happened in refuses to do anything else but to be freed.
//!
//! Whenever a function or the meaning of a number changes, [`dz_codec_version`] has to change as well.

use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::panic::{catch_unwind, AssertUnwindSafe};

use zlib_rs::{Deflate, DeflateError, DeflateFlush, Inflate, InflateError, InflateFlush, Status};

const OK: i32 = 0;
const STREAM_END: i32 = 1;
/// What comes out does not fit.
const BUF_ERROR: i32 = 2;
/// Something is wrong with the arguments, or with the context.
const STREAM_ERROR: i32 = -2;
const DATA_ERROR: i32 = -3;
const MEM_ERROR: i32 = -4;
const PANIC: i32 = -100;

const WINDOW_BITS: u8 = 15;
/// Deflate never looks back further than this.
const WINDOW: usize = 1 << WINDOW_BITS;

/// What a context pointer leads to.
struct Context<T> {
    coder: T,
    /// It has panicked in the middle of something.
    broken: bool,
}

/// A new context, or null if there is no memory for it.
fn create<T>(make: impl FnOnce() -> T) -> *mut c_void {
    let context = catch_unwind(AssertUnwindSafe(|| Box::into_raw(Box::new(Context { coder: make(), broken: false }))));
    context.map_or(std::ptr::null_mut(), |context| context as *mut c_void)
}

/// # Safety
/// `context` is null or comes from [`create`] with the same type, and nobody else is using it.
unsafe fn with<T>(context: *mut c_void, work: impl FnOnce(&mut T) -> i32) -> i32 {
    let Some(context) = (unsafe { (context as *mut Context<T>).as_mut() }) else { return STREAM_ERROR };
    if context.broken {
        return STREAM_ERROR;
    }
    let result = catch_unwind(AssertUnwindSafe(|| work(&mut context.coder)));
    context.broken = result.is_err();
    result.unwrap_or(PANIC)
}

/// # Safety
/// Like [`with`], and the context is gone afterwards.
unsafe fn free<T>(context: *mut c_void) {
    if !context.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(context as *mut Context<T>) })));
    }
}

/// `None` if there cannot be such a piece of memory. Nothing at all may be null.
///
/// # Safety
/// If `data` is not null, there are `len` bytes that nobody changes in the meantime.
unsafe fn input<'a>(data: *const u8, len: usize) -> Option<&'a [u8]> {
    match len {
        0 => Some(&[]),
        _ if data.is_null() || len > isize::MAX as usize => None,
        _ => Some(unsafe { std::slice::from_raw_parts(data, len) }),
    }
}

/// The same for memory that is written to. It does not matter what is in there.
///
/// # Safety
/// If `data` is not null, there is room for `len` bytes that nobody else uses in the meantime.
unsafe fn output<'a>(data: *mut u8, len: usize) -> Option<&'a mut [MaybeUninit<u8>]> {
    match len {
        0 => Some(&mut []),
        _ if data.is_null() || len > isize::MAX as usize => None,
        _ => Some(unsafe { std::slice::from_raw_parts_mut(data as *mut MaybeUninit<u8>, len) }),
    }
}

/// What the functions below are and what they return. The engine loads no other version than the one that it knows.
#[no_mangle]
pub extern "C" fn dz_codec_version() -> u32 {
    1
}

// ---- compressing ----

/// Levels go from 1 to 9. Null if there is no memory left.
#[no_mangle]
pub extern "C" fn dz_deflate_new(level: i32) -> *mut c_void {
    create(|| Deflate::new(level.clamp(1, 9), false, WINDOW_BITS))
}

/// Compresses a piece of a stream, whatever the context was used for before. `dict` is what comes right before the piece, as
/// far as it is known; only the last 32 KB of it count. With `finish`, the stream ends here. Otherwise the piece ends at a
/// whole byte, so that the next one can simply follow it.
///
/// Returns 0 if everything is in `out`, 2 if there is not enough room for that, or a negative number. Only with 0 does
/// `out_len` tell a length that means anything.
///
/// # Safety
/// `ctx` comes from [`dz_deflate_new`] and is not in use. The other pointers lead to as much memory as they say, and `out`
/// does not overlap with anything.
#[no_mangle]
pub unsafe extern "C" fn dz_deflate_chunk(
    ctx: *mut c_void,
    dict: *const u8,
    dict_len: usize,
    inp: *const u8,
    in_len: usize,
    finish: i32,
    out: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some(out_len) = (unsafe { out_len.as_mut() }) else { return STREAM_ERROR };
    *out_len = 0;
    let (Some(dict), Some(data), Some(out)) = (unsafe { input(dict, dict_len) }, unsafe { input(inp, in_len) }, unsafe { output(out, out_cap) }) else {
        return STREAM_ERROR;
    };
    // Inside, lengths have 32 bits.
    if in_len > u32::MAX as usize {
        return STREAM_ERROR;
    }
    let work = |deflate: &mut Deflate| {
        deflate.reset();
        let dict = &dict[dict.len().saturating_sub(WINDOW)..];
        if !dict.is_empty() && deflate.set_dictionary(dict).is_err() {
            return STREAM_ERROR;
        }
        let room = out.len();
        let flush = if finish != 0 { DeflateFlush::Finish } else { DeflateFlush::SyncFlush };
        let result = deflate.compress_uninit(data, out, flush);
        let written = deflate.total_out() as usize;
        let is_all = match result {
            Ok(Status::StreamEnd) => finish != 0,
            // Once the room is used up, there may be more to come.
            Ok(Status::Ok) => finish == 0 && deflate.total_in() == data.len() as u64 && written < room,
            Ok(Status::BufError) => false,
            Err(DeflateError::MemError) => return MEM_ERROR,
            Err(DeflateError::StreamError | DeflateError::DataError) => return STREAM_ERROR,
        };
        *out_len = written;
        if is_all { OK } else { BUF_ERROR }
    };
    unsafe { with(ctx, work) }
}

/// # Safety
/// `ctx` is null or comes from [`dz_deflate_new`], and nobody uses it any more.
#[no_mangle]
pub unsafe extern "C" fn dz_deflate_free(ctx: *mut c_void) {
    unsafe { free::<Deflate>(ctx) }
}

// ---- decompressing ----

/// Null if there is no memory left.
#[no_mangle]
pub extern "C" fn dz_inflate_new() -> *mut c_void {
    create(|| Inflate::new(false, WINDOW_BITS))
}

/// Has to come before every stream but the first one, also if the one before has not ended well.
///
/// # Safety
/// `ctx` comes from [`dz_inflate_new`] and is not in use.
#[no_mangle]
pub unsafe extern "C" fn dz_inflate_reset(ctx: *mut c_void) -> i32 {
    let work = |inflate: &mut Inflate| {
        inflate.reset(false);
        OK
    };
    unsafe { with(ctx, work) }
}

/// Goes on with a stream as far as input and room allow. Returns 0 if there may be more, 1 at the end of the stream, or a
/// negative number if the data is damaged or something else is wrong. With 0 and nothing used on either side, it needs more
/// input or more room to go on.
///
/// # Safety
/// `ctx` comes from [`dz_inflate_new`] and is not in use. The other pointers lead to as much memory as they say, and `out`
/// does not overlap with anything.
#[no_mangle]
pub unsafe extern "C" fn dz_inflate_step(
    ctx: *mut c_void,
    inp: *const u8,
    in_len: usize,
    in_used: *mut usize,
    out: *mut u8,
    out_len: usize,
    out_used: *mut usize,
) -> i32 {
    let (Some(in_used), Some(out_used)) = (unsafe { in_used.as_mut() }, unsafe { out_used.as_mut() }) else { return STREAM_ERROR };
    (*in_used, *out_used) = (0, 0);
    let (Some(data), Some(out)) = (unsafe { input(inp, in_len) }, unsafe { output(out, out_len) }) else { return STREAM_ERROR };
    let work = |inflate: &mut Inflate| {
        let before = (inflate.total_in(), inflate.total_out());
        let result = inflate.decompress_uninit(data, out, InflateFlush::NoFlush);
        (*in_used, *out_used) = ((inflate.total_in() - before.0) as usize, (inflate.total_out() - before.1) as usize);
        match result {
            Ok(Status::Ok | Status::BufError) => OK,
            Ok(Status::StreamEnd) => STREAM_END,
            Err(InflateError::MemError) => MEM_ERROR,
            Err(InflateError::StreamError) => STREAM_ERROR,
            Err(InflateError::DataError | InflateError::NeedDict { .. }) => DATA_ERROR,
        }
    };
    unsafe { with(ctx, work) }
}

/// # Safety
/// `ctx` is null or comes from [`dz_inflate_new`], and nobody uses it any more.
#[no_mangle]
pub unsafe extern "C" fn dz_inflate_free(ctx: *mut c_void) {
    unsafe { free::<Inflate>(ctx) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::{null, null_mut};

    fn pack(ctx: *mut c_void, dict: &[u8], data: &[u8], finish: bool, room: usize) -> (i32, Vec<u8>) {
        let (mut out, mut len) = (vec![0; room], 0);
        let code = unsafe { dz_deflate_chunk(ctx, dict.as_ptr(), dict.len(), data.as_ptr(), data.len(), finish as i32, out.as_mut_ptr(), room, &mut len) };
        out.truncate(len);
        (code, out)
    }

    /// In small steps on both sides. What came out, and the last code.
    fn unpack(ctx: *mut c_void, mut data: &[u8]) -> (i32, Vec<u8>) {
        assert_eq!(unsafe { dz_inflate_reset(ctx) }, OK);
        let mut out = Vec::new();
        loop {
            let (mut buffer, mut used, mut made) = ([0; 1000], 0, 0);
            let now = &data[..data.len().min(777)];
            let code = unsafe { dz_inflate_step(ctx, now.as_ptr(), now.len(), &mut used, buffer.as_mut_ptr(), buffer.len(), &mut made) };
            out.extend(&buffer[..made]);
            data = &data[used..];
            if code != OK || (used, made) == (0, 0) {
                return (code, out);
            }
        }
    }

    fn text(len: usize) -> Vec<u8> {
        (0u32..).flat_map(|i| format!("{} {} ", i.wrapping_mul(2654435761) >> 20, i % 97).into_bytes()).take(len).collect()
    }

    #[test]
    fn pieces_follow_each_other() {
        let (deflate, inflate) = (dz_deflate_new(6), dz_inflate_new());
        let data = text(300_000);
        for size in [1, 32_767, 32_768, 32_769, 100_000, 300_000] {
            if data.len() / size > 1000 {
                continue;
            }
            let mut stream = Vec::new();
            for (number, piece) in data.chunks(size).enumerate() {
                let start = number * size;
                let (code, packed) = pack(deflate, &data[..start], piece, start + piece.len() == data.len(), 400_000);
                assert_eq!(code, OK, "{size}");
                stream.extend(packed);
            }
            let (code, out) = unpack(inflate, &stream);
            assert!(code == STREAM_END && out == data, "{size}: {code}");
        }
        // Nothing at all, as a piece in between and as the end.
        let stream = [pack(deflate, &[], &[], false, 100).1, pack(deflate, &[], b"x", false, 100).1, pack(deflate, b"x", &[], true, 100).1].concat();
        assert_eq!(unpack(inflate, &stream), (STREAM_END, b"x".to_vec()));
        unsafe { (dz_deflate_free(deflate), dz_inflate_free(inflate)) };
    }

    #[test]
    fn too_little_room_is_told_and_does_no_harm() {
        let (deflate, inflate) = (dz_deflate_new(4), dz_inflate_new());
        let data = text(50_000);
        for finish in [false, true] {
            let (code, whole) = pack(deflate, &[], &data, finish, 100_000);
            assert_eq!(code, OK);
            for room in [0, 1, 100, whole.len() - 1] {
                assert_eq!(pack(deflate, &[], &data, finish, room).0, BUF_ERROR, "{room}");
            }
            assert_eq!(pack(deflate, &[], &data, finish, whole.len() + 1), (OK, whole));
        }
        let (_, stream) = pack(deflate, &[], &data, true, 100_000);
        // Cut off, and changed in the middle.
        assert_eq!(unpack(inflate, &stream[..stream.len() - 1]).0, OK);
        assert_eq!(unpack(inflate, &[0xFF; 100]).0, DATA_ERROR);
        assert_eq!(unpack(inflate, &stream), (STREAM_END, data));
        unsafe { (dz_deflate_free(deflate), dz_inflate_free(inflate)) };
    }

    #[test]
    fn nonsense_is_refused() {
        let (deflate, inflate) = (dz_deflate_new(-5), dz_inflate_new());
        assert!(!deflate.is_null() && !inflate.is_null());
        let (mut a, mut b, mut out) = (7, 7, [0u8; 100]);
        unsafe {
            assert_eq!(dz_deflate_chunk(null_mut(), null(), 0, null(), 0, 1, out.as_mut_ptr(), 100, &mut a), STREAM_ERROR);
            assert_eq!(dz_deflate_chunk(deflate, null(), 1, null(), 0, 1, out.as_mut_ptr(), 100, &mut a), STREAM_ERROR);
            assert_eq!(dz_deflate_chunk(deflate, null(), 0, null(), 1, 1, out.as_mut_ptr(), 100, &mut a), STREAM_ERROR);
            assert_eq!(dz_deflate_chunk(deflate, null(), 0, null(), 0, 1, null_mut(), 100, &mut a), STREAM_ERROR);
            assert_eq!(dz_deflate_chunk(deflate, null(), 0, null(), 0, 1, out.as_mut_ptr(), 100, null_mut()), STREAM_ERROR);
            assert_eq!((dz_deflate_chunk(deflate, null(), 0, null(), 0, 1, out.as_mut_ptr(), 100, &mut a), a), (OK, 2));
            assert_eq!(dz_inflate_step(null_mut(), null(), 0, &mut a, null_mut(), 0, &mut b), STREAM_ERROR);
            assert_eq!(dz_inflate_step(inflate, null(), 1, &mut a, null_mut(), 0, &mut b), STREAM_ERROR);
            assert_eq!(dz_inflate_step(inflate, null(), 0, null_mut(), null_mut(), 0, &mut b), STREAM_ERROR);
            assert_eq!((dz_inflate_step(inflate, null(), 0, &mut a, null_mut(), 0, &mut b), a, b), (OK, 0, 0));
            assert_eq!(dz_inflate_reset(null_mut()), STREAM_ERROR);
            dz_deflate_free(null_mut());
            dz_inflate_free(null_mut());
            dz_deflate_free(deflate);
            dz_inflate_free(inflate);
        }
    }

    /// A panic stays in here, and what it leaves behind is not used again.
    #[test]
    fn panics_become_errors() {
        assert!(create(|| -> u8 { panic!("on purpose") }).is_null());
        let context = create(|| 5u8);
        unsafe {
            assert_eq!(with(context, |n: &mut u8| *n as i32), 5);
            assert_eq!(with(context, |_: &mut u8| panic!("on purpose")), PANIC);
            assert_eq!(with(context, |n: &mut u8| *n as i32), STREAM_ERROR);
            free::<u8>(context);
        }
    }
}
