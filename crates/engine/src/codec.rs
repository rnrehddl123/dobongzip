//! A faster Deflate than that of 7z.dll, from a library of its own (`crates/codec`) that only comes with the full version of
//! the program. Without it, or with one that is not what it should be, 7z.dll does everything.
//!
//! Loading it is the only thing that somebody else has to do. Whatever starts from then on uses it on its own account.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, GETFINALPATHNAMEBYHANDLE_FLAGS};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_core::{s, PCWSTR};

use crate::error::{Error, Result};
use crate::lang::tr;
use crate::streams::lock;
use crate::trf;
use crate::util;

/// What [`Codec::load`] can work with, see `dz_codec_version`.
const VERSION: u32 = 1;

type VersionFn = unsafe extern "C" fn() -> u32;
type DeflateNewFn = unsafe extern "C" fn(i32) -> *mut c_void;
type DeflateChunkFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize, i32, *mut u8, usize, *mut usize) -> i32;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type InflateNewFn = unsafe extern "C" fn() -> *mut c_void;
type InflateResetFn = unsafe extern "C" fn(*mut c_void) -> i32;
type InflateStepFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut usize, *mut u8, usize, *mut usize) -> i32;

/// Length and SHA-256 that a library has to have.
type Proof = (usize, [u8; 32]);

/// The loaded library. It stays for as long as the program runs.
#[derive(Debug)]
pub(crate) struct Codec {
    path: PathBuf,
    proof: Option<Proof>,
    deflate_new: DeflateNewFn,
    deflate_chunk: DeflateChunkFn,
    deflate_free: FreeFn,
    inflate_new: InflateNewFn,
    inflate_reset: InflateResetFn,
    inflate_step: InflateStepFn,
    inflate_free: FreeFn,
}

static LOADED: OnceLock<Codec> = OnceLock::new();

/// Loads the codec from this file, whatever is in it. Only for files that nobody else can have changed.
pub fn use_codec(path: &Path) -> Result<()> {
    set(path, None)
}

/// Loads the codec if the file has exactly this length and SHA-256. From looking at it until it is loaded, nobody can change
/// it or put another one in its place. After an error, everything goes on without it.
///
/// Like [`crate::use_library`], this only takes full paths with a drive letter.
pub fn use_verified_codec(path: &Path, expected_size: usize, expected_sha256: [u8; 32]) -> Result<()> {
    set(path, Some((expected_size, expected_sha256)))
}

/// Whether ZIP files are read and written with the codec.
pub fn is_loaded() -> bool {
    LOADED.get().is_some()
}

/// There can only be one. Asking for the same one again is no mistake.
fn set(path: &Path, proof: Option<Proof>) -> Result<()> {
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = lock(&TURN);
    if let Some(loaded) = LOADED.get() {
        let is_same = loaded.path == path && (proof.is_none() || proof == loaded.proof);
        return if is_same { Ok(()) } else { Err(Error::Other(tr("다른 압축 코덱을 이미 쓰고 있습니다.", "Another compression codec is in use already.").into())) };
    }
    let _ = LOADED.set(Codec::load(path, proof)?);
    Ok(())
}

/// The codec for a job that begins now. Whoever starts the job asks once and tells the others, so that all of them do the
/// same.
#[cfg(not(test))]
pub(crate) fn get() -> Option<&'static Codec> {
    LOADED.get()
}

/// Tests choose for themselves, because all of them run in the same program.
#[cfg(test)]
pub(crate) use tests::get;

impl Codec {
    fn load(path: &Path, proof: Option<Proof>) -> Result<Codec> {
        let is_drive = |c: Component| matches!(c, Component::Prefix(p) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)));
        if !path.is_absolute() || !path.components().next().is_some_and(is_drive) {
            return Err(cannot_load(tr("전체 경로가 아님", "not a full path")));
        }
        let (file, real_path) = open_intact(path, proof).map_err(|e| cannot_load(&crate::error::os_message(&e)))?;
        let wide = util::wide(real_path.as_os_str());
        // It needs nothing from its own folder, where other programs can leave files as well.
        let module = unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.map_err(|e| cannot_load(&e.message()))?;
        // From here on, Windows itself does not let anybody write to it.
        drop(file);
        let wrong = || cannot_load(tr("형식이나 버전이 맞지 않음", "wrong kind or version"));
        macro_rules! find {
            ($name:literal as $kind:ty) => {
                unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $kind>(GetProcAddress(module, s!($name)).ok_or_else(wrong)?) }
            };
        }
        let version = find!("dz_codec_version" as VersionFn);
        if unsafe { version() } != VERSION {
            return Err(wrong());
        }
        Ok(Codec {
            path: path.to_path_buf(),
            proof,
            deflate_new: find!("dz_deflate_new" as DeflateNewFn),
            deflate_chunk: find!("dz_deflate_chunk" as DeflateChunkFn),
            deflate_free: find!("dz_deflate_free" as FreeFn),
            inflate_new: find!("dz_inflate_new" as InflateNewFn),
            inflate_reset: find!("dz_inflate_reset" as InflateResetFn),
            inflate_step: find!("dz_inflate_step" as InflateStepFn),
            inflate_free: find!("dz_inflate_free" as FreeFn),
        })
    }

    /// Something that compresses one piece after the other, with a level from 1 to 9.
    pub fn deflater(&'static self, level: i32) -> Result<Deflater> {
        let context = NonNull::new(unsafe { (self.deflate_new)(level) }).ok_or(Error::OutOfMemory)?;
        Ok(Deflater { codec: self, context })
    }

    pub fn inflater(&'static self) -> Result<Inflater> {
        let context = NonNull::new(unsafe { (self.inflate_new)() }).ok_or(Error::OutOfMemory)?;
        Ok(Inflater { codec: self, context })
    }
}

fn cannot_load(why: &str) -> Error {
    Error::Other(trf!("압축 코덱을 불러오지 못했습니다: {why}", "Could not load the compression codec: {why}"))
}

/// Opens the file if it is the right one, and tells where it really is, without any links on the way there. As long as it is
/// open here, nobody can write to it, delete it, or give it or one of its folders another name.
fn open_intact(path: &Path, proof: Option<Proof>) -> io::Result<(File, PathBuf)> {
    const FILE_SHARE_READ: u32 = 1;
    let mut file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)?;
    if let Some((size, sum)) = proof {
        let wrong = || io::Error::other(tr("파일 내용이 다름", "the file is not the right one"));
        if file.metadata()?.len() != size as u64 {
            return Err(wrong());
        }
        let mut bytes = Vec::with_capacity(size);
        (&mut file).take(size as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() != size || sha256(&bytes)? != sum {
            return Err(wrong());
        }
    }
    let mut name = vec![0; 1 << 15];
    let len = unsafe { GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut name, GETFINALPATHNAMEBYHANDLE_FLAGS(0)) } as usize;
    match name.get(..len) {
        Some(name) if len > 0 => Ok((file, std::ffi::OsString::from_wide(name).into())),
        _ => Err(io::Error::last_os_error()),
    }
}

// Declared here, because that takes no further part of the "windows" crate.
windows_core::link!("bcrypt.dll" "system" fn BCryptHash(algorithm: *mut c_void, secret: *const u8, secret_len: u32, input: *const u8, input_len: u32, output: *mut u8, output_len: u32) -> i32);

fn sha256(data: &[u8]) -> io::Result<[u8; 32]> {
    /// Stands for the algorithm without having to open it.
    const BCRYPT_SHA256_ALG_HANDLE: *mut c_void = 0x41 as _;
    let len = u32::try_from(data.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut sum = [0; 32];
    match unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, data.as_ptr(), len, sum.as_mut_ptr(), 32) } {
        0 => Ok(sum),
        status => Err(io::Error::other(format!("BCryptHash: 0x{status:08X}"))),
    }
}

const OK: i32 = 0;
const STREAM_END: i32 = 1;
const BUF_ERROR: i32 = 2;

fn failed(code: i32) -> Error {
    Error::Other(trf!("압축 코덱 오류 ({code})", "Compression codec error ({code})"))
}

/// Compresses without any header around it. It can be used again and again, also after an error.
pub(crate) struct Deflater {
    codec: &'static Codec,
    context: NonNull<c_void>,
}

// Whoever has it is the only one who uses the context, and the library does not care about threads.
unsafe impl Send for Deflater {}

impl Deflater {
    /// Compresses a piece of a stream. `before` is what comes right before it in the same stream, of which the last 32 KB
    /// are enough. If it is not the last piece, another one can follow right behind it.
    ///
    /// Returns how long the result is, or `None` if it does not fit into `out`. There has to be at least one byte more than
    /// it needs.
    pub fn compress(&mut self, before: &[u8], data: &[u8], is_last: bool, out: &mut [u8]) -> Result<Option<usize>> {
        let mut len = 0;
        let code = unsafe {
            (self.codec.deflate_chunk)(
                self.context.as_ptr(), before.as_ptr(), before.len(), data.as_ptr(), data.len(), is_last as i32, out.as_mut_ptr(), out.len(), &mut len,
            )
        };
        match code {
            OK if len <= out.len() => Ok(Some(len)),
            BUF_ERROR => Ok(None),
            code => Err(failed(code)),
        }
    }
}

impl Drop for Deflater {
    fn drop(&mut self) {
        unsafe { (self.codec.deflate_free)(self.context.as_ptr()) }
    }
}

/// How far a stream has got in one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Step {
    pub used: usize,
    pub made: usize,
    pub is_end: bool,
}

/// Decompresses what has no header around it.
pub(crate) struct Inflater {
    codec: &'static Codec,
    context: NonNull<c_void>,
}

// Like that of `Deflater`.
unsafe impl Send for Inflater {}

impl Inflater {
    /// Forgets everything. The next step begins a new stream.
    pub fn reset(&mut self) -> Result<()> {
        match unsafe { (self.codec.inflate_reset)(self.context.as_ptr()) } {
            OK => Ok(()),
            code => Err(failed(code)),
        }
    }

    /// Goes on as far as there is something to read and room for what comes out. If nothing happens at all, one of them is
    /// missing. `None` if the data is damaged.
    pub fn step(&mut self, data: &[u8], out: &mut [u8]) -> Option<Step> {
        let (mut used, mut made) = (0, 0);
        let code = unsafe { (self.codec.inflate_step)(self.context.as_ptr(), data.as_ptr(), data.len(), &mut used, out.as_mut_ptr(), out.len(), &mut made) };
        let is_possible = used <= data.len() && made <= out.len();
        (matches!(code, OK | STREAM_END) && is_possible).then_some(Step { used, made, is_end: code == STREAM_END })
    }
}

impl Drop for Inflater {
    fn drop(&mut self) {
        unsafe { (self.codec.inflate_free)(self.context.as_ptr()) }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::process::Command;

    thread_local! {
        static CHOSEN: Cell<Option<&'static Codec>> = const { Cell::new(None) };
    }

    pub(crate) fn get() -> Option<&'static Codec> {
        CHOSEN.get()
    }

    /// Runs this without the codec and once more with it. The jobs have to be started on this very thread.
    pub(crate) fn both_ways(test: impl Fn(bool)) {
        choose(None, || test(false));
        with_codec(|| test(true));
    }

    pub(crate) fn with_codec<T>(work: impl FnOnce() -> T) -> T {
        choose(Some(codec()), work)
    }

    fn choose<T>(codec: Option<&'static Codec>, work: impl FnOnce() -> T) -> T {
        /// Also after a panic, because the thread may go on with another test. What was chosen before counts again.
        struct Reset(Option<&'static Codec>);
        impl Drop for Reset {
            fn drop(&mut self) {
                CHOSEN.set(self.0);
            }
        }
        let _reset = Reset(CHOSEN.replace(codec));
        work()
    }

    pub(crate) fn codec() -> &'static Codec {
        static CODEC: OnceLock<Codec> = OnceLock::new();
        CODEC.get_or_init(|| Codec::load(dll(), None).unwrap())
    }

    /// The one that DZ_CODEC_DLL names. Without that, it gets built next to everything else that belongs to the tests.
    fn dll() -> &'static Path {
        static DLL: OnceLock<PathBuf> = OnceLock::new();
        DLL.get_or_init(|| {
            if let Some(path) = std::env::var_os("DZ_CODEC_DLL").filter(|path| !path.is_empty()) {
                return path.into();
            }
            let program = std::env::current_exe().unwrap();
            let profile = program.ancestors().find(|p| p.file_name().is_some_and(|n| n == "debug" || n == "release")).unwrap();
            let target = profile.with_file_name("dz-codec");
            let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).with_file_name("codec").join("Cargo.toml");
            let cargo = std::env::var_os("CARGO").unwrap_or("cargo".into());
            let mut build = Command::new(cargo);
            build.args(["build", "--release", "--locked", "--offline", "--manifest-path"]).arg(&manifest).arg("--target-dir").arg(&target);
            let built = build.output().unwrap();
            let said = String::from_utf8_lossy(&built.stderr);
            assert!(built.status.success(), "Without a network, \"cargo fetch\" has to come first for {}.\n{said}", manifest.display());
            target.join("release").join("dz_codec.dll")
        })
    }

    #[test]
    fn known_sums() {
        let hex = |data: &[u8]| sha256(data).unwrap().iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    /// The only test that loads it the way the program does.
    #[test]
    fn only_the_right_library_is_loaded() {
        let dir = std::env::temp_dir().join(format!("dz-codec-{}", util::unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let good = fs::read(dll()).unwrap();
        let sum = sha256(&good).unwrap();
        let write = |name: &str, data: &[u8]| {
            fs::write(dir.join(name), data).unwrap();
            dir.join(name)
        };
        let path = write("copy.dll", &good);
        // One bit in the header, in the middle, and in the last byte.
        for at in [100, good.len() / 2, good.len() - 1] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert!(use_verified_codec(&write("bad.dll", &bad), good.len(), sum).is_err(), "{at}");
        }
        assert!(use_verified_codec(&write("short.dll", &good[..good.len() - 1]), good.len(), sum).is_err());
        assert!(use_verified_codec(&write("long.dll", &[&good, b"x".as_slice()].concat()), good.len(), sum).is_err());
        assert!(use_verified_codec(&path, good.len() + 1, sum).is_err() && use_verified_codec(&path, good.len(), [0; 32]).is_err());
        assert!(use_verified_codec(&dir.join("missing.dll"), good.len(), sum).is_err());
        // Neither a library at all, nor another one that is.
        assert!(use_codec(&write("text.dll", b"not a library")).is_err());
        let other = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\version.dll");
        assert!(use_codec(&other).is_err());
        for path in ["dz_codec.dll", r"C:dz_codec.dll", r"\dz_codec.dll", r"\\server\share\dz_codec.dll", r"\\?\UNC\server\share\dz_codec.dll", ""] {
            assert!(use_codec(Path::new(path)).is_err(), "{path}");
        }
        assert!(!is_loaded());

        // While somebody still writes to it, it could become something else.
        let writer = OpenOptions::new().append(true).open(&path).unwrap();
        assert!(use_verified_codec(&path, good.len(), sum).is_err() && !is_loaded());
        drop(writer);
        // While it is being looked at, nobody can exchange it or a folder that it is in.
        let (file, real_path) = open_intact(&path, Some((good.len(), sum))).unwrap();
        assert!(fs::write(&path, "something else").is_err() && fs::rename(&path, dir.join("x.dll")).is_err() && fs::remove_file(&path).is_err());
        assert!(fs::rename(&dir, dir.with_extension("moved")).is_err());
        assert_eq!(real_path, path.canonicalize().unwrap());
        drop(file);

        // Not the copy, because nobody could delete it as long as the program runs.
        use_verified_codec(dll(), good.len(), sum).unwrap();
        assert!(is_loaded());
        assert!(use_verified_codec(dll(), good.len(), sum).is_ok() && use_codec(dll()).is_ok());
        assert!(use_verified_codec(dll(), good.len(), [0; 32]).is_err() && use_codec(&path).is_err());
        assert!(is_loaded() && OpenOptions::new().write(true).open(dll()).is_err());
        util::remove_tree(&dir).unwrap();
    }

    #[test]
    fn what_was_compressed_comes_out_again() {
        let data: Vec<u8> = (0..200_000u32).flat_map(|i| (i / 7 % 1000).to_le_bytes()).collect();
        let (mut deflater, mut inflater) = (codec().deflater(6).unwrap(), codec().inflater().unwrap());
        let mut out = vec![0; data.len()];
        let mut unpacked = vec![0; data.len() + 1];
        for cut in [1, 32_768, 500_000] {
            let mut stream = Vec::new();
            for (before, piece, is_last) in [([].as_slice(), &data[..cut], false), (&data[..cut], &data[cut..], true)] {
                let len = deflater.compress(before, piece, is_last, &mut out).unwrap().unwrap();
                stream.extend_from_slice(&out[..len]);
            }
            inflater.reset().unwrap();
            let step = inflater.step(&stream, &mut unpacked).unwrap();
            assert_eq!(step, Step { used: stream.len(), made: data.len(), is_end: true });
            assert!(unpacked[..data.len()] == data, "{cut}");
        }
        assert_eq!(deflater.compress(&[], &data, true, &mut out[..100]), Ok(None));
        // It is of use again after damage, and on another thread.
        inflater.reset().unwrap();
        assert_eq!(inflater.step(&[0xFF; 50], &mut unpacked), None);
        std::thread::spawn(move || {
            inflater.reset().unwrap();
            assert_eq!(inflater.step(&[3, 0], &mut [0; 5]), Some(Step { used: 2, made: 0, is_end: true }));
        })
        .join()
        .unwrap();
    }
}
