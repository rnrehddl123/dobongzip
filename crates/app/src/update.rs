//! Finds new versions of the program and brings them here.
//!
//! They are released on GitHub: `latest.txt` says what the newest version is, and the program lies next to it.
//! Nothing is believed that is not signed with the key of the author, so that not even GitHub can bring anything
//! else to the people who use this program. `scripts\publish.ps1` makes both files.
//!
//! What helps with films that Windows does not know comes from the people who make it, when somebody wants that. This program
//! knows beforehand what they have, and takes nothing else. The same is true for the font. Whoever has the full package has
//! the font in a folder next to the program already, and it has to be the very same file there. So does the codec, which is
//! built together with the program and comes with the full package only.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, io, ptr};

use dz_engine::error::os_message;
use dz_engine::lang::{tr, Text};
use dz_engine::trf;
use dz_engine::streams::lock;
use dz_engine::util::{self, format_size, unique_id};
use dz_engine::{Archive, Control, OpenOptions};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::*;

use crate::config::{Config, KEY};
use crate::ffmpeg;
use crate::gfx::EmbeddedFont;
use crate::licenses;
use crate::registry;
use crate::session::Session;
use crate::setup::{is_blocked, is_newer, patiently_if, runs_installed, VERSION};
use crate::typeface;

const GITHUB: &str = "github.com";
/// Where versions of this program are released, on [`GITHUB`]. Whoever changes the program and hands it on needs a place and
/// an [`AUTHOR`] of their own.
const RELEASES: &str = "/rnrehddl123/dobongzip/releases/";

/// Where the makers of ffmpeg say how to get it. They only have the source themselves, and point to others for programs.
pub const FFMPEG_PAGE: &str = "https://ffmpeg.org/download.html#build-windows";
/// One of those, and the place on [`GITHUB`] where everything stays that was ever released there.
const FFMPEG_MAKER: &str = "gyan.dev";
const FFMPEG_FOLDER: &str = "/GyanD/codexffmpeg/releases/download/";
/// Version, size and SHA-256 of what is taken from there. `scripts\ffmpeg.ps1` fills this in.
const FFMPEG: (&str, usize, &str) = ("9.1", 36_671_021, "835b9a733445ba7a56a37a26cf7bde84e2f3ce7da2a8ec984276bb2abb1b922c");

/// Where the maker of the font says to take it from. What is there for a version never changes.
const FONT_HOST: &str = "cdn.jsdelivr.net";
const FONT_PATH: &str = "/gh/orioncactus/pretendard@v1.3.9/packages/pretendard/dist/web/variable/woff2/PretendardVariable.woff2";
/// Version, size and SHA-256 of it.
const FONT: (&str, usize, &str) = ("1.3.9", 2_057_688, "9599f12fd42fc0bce1cd50b47a0c022e108d7aa64dd0d1bb0ed44f3282d900b4");

/// X and Y of a point on the curve P-256. The other half is only on the computer of the author.
const AUTHOR: &str = "c222ce8620bc582025b5f6573a92a64b0f7e303d5ac979eaad8a2fe23698776817c266d157aeaa3805abb063c52b6a2bdb8cb24cf634ef70d2b5178a9ec1d2de";

/// The first line of what is signed, so that a signature can never be mistaken for one of something else.
const KIND: &str = "dobongzip-update 1";

/// Much more than any version will need.
const LARGEST: usize = 200 << 20;

/// For people who use the program without having installed it.
pub fn page() -> String {
    format!("https://{GITHUB}{RELEASES}latest")
}

/// A version that can be downloaded.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub size: usize,
    sha256: [u8; 32],
    /// What is new, one thing per line.
    pub notes: String,
}

impl Release {
    fn is(&self, data: &[u8]) -> bool {
        data.len() == self.size && sha256(data) == Some(self.sha256)
    }

    #[cfg(debug_assertions)]
    pub fn sample() -> Release {
        let notes = "만화책에서 도구를 숨길 수 있습니다\n전체 화면 둘레의 얇은 선이 보이지 않습니다".into();
        Release { version: "9.9.9".into(), size: 12_286_464, sha256: [0; 32], notes }
    }
}

// ---- what can be believed ----

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != N * 2 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

fn sha256(data: &[u8]) -> Option<[u8; 32]> {
    let mut hash = [0; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut hash) }.is_ok().then_some(hash)
}

fn is_by_author(data: &[u8], signature: &[u8; 64]) -> bool {
    let (Some(point), Some(hash)) = (from_hex::<64>(AUTHOR), sha256(data)) else { return false };
    let mut blob = Vec::from(BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
    blob.extend(32u32.to_le_bytes());
    blob.extend(point);
    unsafe {
        let mut key = BCRYPT_KEY_HANDLE::default();
        if BCryptImportKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, None, BCRYPT_ECCPUBLIC_BLOB, &mut key, &blob, 0).is_err() {
            return false;
        }
        let good = BCryptVerifySignature(key, None, &hash, signature, BCRYPT_FLAGS(0)).is_ok();
        let _ = BCryptDestroyKey(key);
        good
    }
}

/// The signature is in the first line of `latest.txt` and covers everything after it.
fn read(data: &[u8]) -> Option<Release> {
    let end = data.iter().position(|b| *b == b'\n')?;
    let signature = from_hex::<64>(std::str::from_utf8(&data[..end]).ok()?)?;
    let signed = &data[end + 1..];
    if !is_by_author(signed, &signature) {
        return None;
    }
    let (head, notes) = std::str::from_utf8(signed).ok()?.split_once("\n\n")?;
    let mut lines = head.lines();
    if lines.next()? != KIND {
        return None;
    }
    let mut next = |name: &str| lines.next()?.strip_prefix(name)?.strip_prefix(' ');
    let version = next("version")?.to_string();
    // Becomes part of an address and of a file name.
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let size = next("size")?.parse().ok().filter(|s| *s <= LARGEST)?;
    Some(Release { version, size, sha256: from_hex(next("sha256")?)?, notes: notes.trim().to_string() })
}

// ---- the server ----

/// How far a download is.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    /// Out of how much, or 0 as long as nobody knows.
    pub whole: AtomicU64,
    /// Nobody waits for it any more.
    pub stop: Arc<Control>,
}

struct Handle(*mut c_void);

impl Handle {
    fn new(handle: *mut c_void) -> windows::core::Result<Handle> {
        if handle.is_null() { Err(windows::core::Error::from_thread()) } else { Ok(Handle(handle)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// `None` if there is something else than what was asked for. Never takes more than `limit` bytes, see [`gather`].
fn fetch(host: &str, path: &str, limit: usize, progress: &Progress) -> windows::core::Result<Option<Vec<u8>>> {
    // Nobody has to know which program this is. They may send it on to where they keep their files.
    unsafe {
        let session = Handle::new(WinHttpOpen(w!("WinHTTP"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0))?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000)?;
        let server = Handle::new(WinHttpConnect(session.0, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0))?;
        let path = HSTRING::from(path);
        let request = WinHttpOpenRequest(server.0, w!("GET"), &path, PCWSTR::null(), PCWSTR::null(), ptr::null(), WINHTTP_FLAG_SECURE);
        let request = Handle::new(request)?;
        WinHttpSetOption(Some(request.0), WINHTTP_OPTION_DISABLE_FEATURE, Some(&WINHTTP_DISABLE_COOKIES.to_le_bytes()))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, ptr::null_mut())?;
        let (mut status, mut size) = (0u32, 4);
        let what = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        WinHttpQueryHeaders(request.0, what, PCWSTR::null(), Some(&mut status as *mut u32 as _), &mut size, ptr::null_mut())?;
        if status != 200 {
            return Ok(None);
        }
        gather(limit, progress, |part| {
            let mut count = 0;
            WinHttpReadData(request.0, part.as_mut_ptr() as _, part.len() as u32, &mut count)?;
            Ok(count as usize)
        })
    }
}

/// Puts the parts together until nothing more comes. What is longer than `limit` is cut off there, so that whoever asks
/// for one byte more than there should be learns that it is too much. `None` if nobody waits for it any more.
fn gather(limit: usize, progress: &Progress, mut next: impl FnMut(&mut [u8]) -> windows::core::Result<usize>) -> windows::core::Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    // Something large would have to move again and again while it grows. If there is no room for it, that shows soon enough.
    let _ = data.try_reserve_exact(limit);
    let mut part = vec![0u8; 64 << 10];
    loop {
        let count = next(&mut part)?;
        if progress.stop.is_cancelled() {
            return Ok(None);
        }
        data.extend(&part[..count.min(limit - data.len())]);
        progress.done.store(data.len() as u64, Ordering::Relaxed);
        if count == 0 || data.len() == limit {
            return Ok(Some(data));
        }
    }
}

const NO_SERVER: Text = Text("업데이트 서버에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요.", "Could not connect to the update server.\nCheck your internet connection or try again later.");
const GIVEN_UP: Text = Text("그만두었습니다.", "Stopped.");
const DIFFERENT: Text = Text("받은 파일이 원래 파일과 달라서 쓰지 않았습니다.\n잠시 뒤에 다시 해 보세요.", "The downloaded file differs from the original, so it was not used.\nPlease try again in a moment.");

/// The newest version, if it is newer than this one.
fn newer_than(version: &str) -> Result<Option<Release>, String> {
    let data = fetch(GITHUB, &format!("{RELEASES}latest/download/latest.txt"), 64 << 10, &Progress::default()).ok().flatten().ok_or(NO_SERVER.get())?;
    let release = read(&data).ok_or(tr("서버가 알려 준 내용을 믿을 수 없어서 쓰지 않았습니다.", "The answer of the server could not be trusted, so it was not used."))?;
    Ok(is_newer(&release.version, version).then_some(release))
}

pub fn look() -> Result<Option<Release>, String> {
    newer_than(VERSION)
}

/// Where new versions wait to be installed.
fn folder() -> PathBuf {
    util::app_data_dir().join("update")
}

/// Brings the program here and returns where it is.
pub fn download(release: &Release, progress: &Progress) -> Result<PathBuf, String> {
    // One byte more, so that a program that is too long is not mistaken for a server that does not answer.
    let path = format!("{RELEASES}download/v{0}/DobongZip-{0}.exe", release.version);
    let data = fetch(GITHUB, &path, release.size + 1, progress).ok().flatten().ok_or(NO_SERVER.get())?;
    if !release.is(&data) {
        return Err(DIFFERENT.get().into());
    }
    let folder = folder();
    let file = folder.join(format!("DobongZip-{}-{}.exe", release.version, unique_id()));
    fs::create_dir_all(&folder).and_then(|()| fs::write(&file, data)).map_err(|e| format!("{}\n{}", folder.display(), os_message(&e)))?;
    Ok(file)
}

/// Deletes what was downloaded for earlier updates. The newest may be about to be started by another window.
pub fn clean_up() {
    sweep(&folder(), "", UNUSED);
    // Only when nothing is left in it.
    let _ = fs::remove_dir(folder());
    sweep(&tools(), HALFWAY, UNUSED);
    sweep(&fonts(), HALFWAY, UNUSED);
}

/// By then, whoever has put something there does not need it any more.
const UNUSED: Duration = Duration::from_secs(600);

/// Deletes the files with this ending that have been there for longer.
fn sweep(folder: &Path, ending: &str, unused: Duration) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > unused) && entry.file_name().to_string_lossy().ends_with(ending) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ---- what helps with films ----

/// What was not given its name yet. A virus scanner may keep it from being deleted at once.
const HALFWAY: &str = ".new";

/// Where ffmpeg is put.
fn tools() -> PathBuf {
    ffmpeg::own_place().parent().unwrap_or(Path::new(".")).to_path_buf()
}

/// The one build of ffmpeg that is taken.
fn ffmpeg_release() -> Release {
    let (version, size, sha256) = FFMPEG;
    Release { version: version.into(), size, sha256: from_hex(sha256).unwrap_or_default(), notes: String::new() }
}

/// For whoever wants to know that before it comes: who has made it, which one it is, and how much has to be loaded.
pub fn about_ffmpeg() -> String {
    let release = ffmpeg_release();
    trf!("{FFMPEG_MAKER} 빌드 {}  ·  {}", "{FFMPEG_MAKER} build {}  ·  {}", release.version, format_size(release.size as u64))
}

/// Brings ffmpeg here, for films that Windows does not know. It is no part of this program, because it is many times as large
/// and most people never need it.
pub fn bring_ffmpeg(progress: &Progress) -> Result<(), String> {
    const NO_ANSWER: Text = Text("FFmpeg를 받는 곳에 연결하지 못했습니다.", "Could not connect to the site that offers FFmpeg.");
    const NOTHING: Text = Text("지금은 FFmpeg를 받을 수 없습니다.", "FFmpeg cannot be downloaded right now.");
    let release = ffmpeg_release();
    progress.whole.store(release.size as u64, Ordering::Relaxed);
    let path = format!("{FFMPEG_FOLDER}{0}/ffmpeg-{0}-essentials_build.7z", release.version);
    let data = fetch(GITHUB, &path, release.size + 1, progress).map_err(|_| NO_ANSWER.get())?.ok_or(NOTHING.get())?;
    if !release.is(&data) {
        return Err(DIFFERENT.get().into());
    }
    sweep(&tools(), HALFWAY, UNUSED);
    install(data, &tools(), progress)
}

/// What is taken out of the archive, and what it is called from then on. The license goes wherever the program goes. That one
/// comes last, because whoever finds it uses it.
const PARTS: [(&str, &str); 3] = [("LICENSE", "LICENSE.txt"), ("README.txt", "README.txt"), ("bin/ffmpeg.exe", "ffmpeg.exe")];

fn install(packed: Vec<u8>, folder: &Path, progress: &Progress) -> Result<(), String> {
    const IN_USE: Text = Text("지금 쓰고 있는 FFmpeg를 새것으로 바꾸지 못했습니다.\n동영상을 보고 있는 다른 창을 닫고 다시 해 보세요.", "The FFmpeg in use could not be replaced.\nClose other windows that play videos and try again.");
    let files = unpack(packed, &progress.stop)?;
    fs::create_dir_all(folder).map_err(|e| format!("{}\n{}", folder.display(), os_message(&e)))?;
    for (name, data) in &files {
        if progress.stop.is_cancelled() {
            return Err(GIVEN_UP.get().into());
        }
        let target = folder.join(name);
        if let Err(e) = put(&target, data) {
            // What was there before stays, but it is something else.
            return Err(if is_blocked(&e) && target.is_file() { IN_USE.get().into() } else { format!("{}\n{}", folder.display(), os_message(&e)) });
        }
    }
    Ok(())
}

/// Puts a file in its place in one step, because another window may be looking for it right now. It is fine if that window was
/// faster and is using the same one already.
fn put(target: &Path, data: &[u8]) -> io::Result<()> {
    let is_there = || fs::metadata(target).is_ok_and(|m| m.is_file() && m.len() == data.len() as u64) && fs::read(target).is_ok_and(|there| there == data);
    if is_there() {
        return Ok(());
    }
    let new = target.with_file_name(format!("{}{HALFWAY}", unique_id()));
    // Virus scanners look at new programs, and nobody can move or delete them until they are done.
    let done = fs::write(&new, data).and_then(|()| patiently_if(is_blocked, || fs::rename(&new, target)));
    if done.is_err() {
        // If that takes too long, `clean_up` finds it later.
        let _ = patiently_if(is_blocked, || fs::remove_file(&new));
    }
    done.or_else(|e| if is_there() { Ok(()) } else { Err(e) })
}

/// Everything of [`PARTS`]. This is exactly the archive that was expected, so there is no need for a limit.
fn unpack(packed: Vec<u8>, stop: &Arc<Control>) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let session = Session::new().map_err(|e| os_message(&e))?;
    let file = session.root.join("ffmpeg.7z");
    // It is not needed in memory any longer after that.
    fs::write(&file, packed).map_err(|e| os_message(&e))?;
    let trouble = |e: dz_engine::Error| if stop.is_cancelled() { GIVEN_UP.get().to_string() } else { e.to_string() };
    let archive = Archive::open(&file, &OpenOptions { control: stop.clone(), ..Default::default() }).map_err(trouble)?;
    // All of it lies in a folder that is called like the version.
    let index = |name: &str| archive.info.items.iter().find(|i| i.path.split_once('/').is_some_and(|(_, rest)| rest == name)).map(|i| i.index);
    let found: Vec<(u32, &str)> = PARTS.iter().filter_map(|(name, own)| Some((index(name)?, *own))).collect();
    let mut wanted: Vec<u32> = found.iter().map(|(index, _)| *index).collect();
    wanted.sort_unstable();
    // In one go, because everything before a file has to be unpacked to get at it.
    let data = Arc::<Mutex<HashMap<u32, Vec<u8>>>>::default();
    let own = data.clone();
    let deliver = move |index, data: Option<Vec<u8>>| drop(data.map(|data| lock(&own).insert(index, data)));
    archive.read_each(&wanted, usize::MAX, stop.clone(), deliver).map_err(trouble)?;
    let mut data = std::mem::take(&mut *lock(&data));
    let files: Vec<_> = found.into_iter().filter_map(|(index, name)| Some((name, data.remove(&index)?))).collect();
    if files.len() == PARTS.len() { Ok(files) } else { Err(tr("받은 파일에 FFmpeg가 들어 있지 않습니다.", "There is no FFmpeg in the downloaded file.").into()) }
}

// ---- what everything is written in ----

/// Where the font is put.
fn fonts() -> PathBuf {
    typeface::own_place().parent().unwrap_or(Path::new(".")).to_path_buf()
}

fn font_release() -> Release {
    let (version, size, sha256) = FONT;
    Release { version: version.into(), size, sha256: from_hex(sha256).unwrap_or_default(), notes: String::new() }
}

/// How much has to be loaded.
pub fn font_size() -> String {
    format_size(FONT.1 as u64)
}

/// What comes, for whoever is waiting for it.
pub fn about_font() -> String {
    trf!("Pretendard {} (길형진)  ·  {}\nWindows에 설치하지 않고 도봉집에서만 씁니다.", "Pretendard {} (Kil Hyung-jin)  ·  {}\nOnly DobongZip uses it. It is not installed in Windows.", FONT.0, font_size())
}

/// Brings the font here. It is used from the next time on that somebody looks for it.
pub fn bring_font(progress: &Progress) -> Result<(), String> {
    bring_font_to(&typeface::own_place(), progress)
}

pub fn bring_font_to(target: &Path, progress: &Progress) -> Result<(), String> {
    const NO_ANSWER: Text = Text("글꼴을 받는 곳에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요.", "Could not connect to the site that offers the font.\nCheck your internet connection or try again later.");
    let release = font_release();
    progress.whole.store(release.size as u64, Ordering::Relaxed);
    let data = fetch(FONT_HOST, FONT_PATH, release.size + 1, progress).ok().flatten().ok_or(NO_ANSWER.get())?;
    if !release.is(&data) {
        return Err(DIFFERENT.get().into());
    }
    put_font(data, target)
}

/// Unpacks it once, so that nobody has to wait for that whenever the program starts. The license goes wherever the font goes.
fn put_font(packed: Vec<u8>, target: &Path) -> Result<(), String> {
    let data = EmbeddedFont::unpack(&Arc::new(packed), typeface::LARGEST).map_err(|_| tr("받은 글꼴을 Windows가 읽지 못했습니다.", "Windows could not read the downloaded font."))?;
    let folder = target.parent().unwrap_or(Path::new("."));
    let done = fs::create_dir_all(folder).and_then(|()| put(&folder.join("LICENSE.txt"), licenses::FONT.as_bytes())).and_then(|()| put(target, &data));
    done.map_err(|e| format!("{}\n{}", folder.display(), os_message(&e)))
}

// ---- what came along with the program ----

/// In the full package, this folder lies next to the program. The same files are in there that would be loaded otherwise, as
/// they are: nothing in it is ever run or used where it lies, because anything may lie next to a program that was downloaded.
/// Whatever is added to it one day needs a [`Release`] of its own and goes through [`read_exactly`] as well.
const COMPONENTS: &str = "components";
const FONT_FILE: &str = "PretendardVariable.woff2";
const CODEC_FILE: &str = "dz-codec.dll";

/// The folder that the program itself is in.
fn own_folder() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

/// The contents of a file, if they are exactly what is expected. Whatever happens to the file later does not matter then.
fn read_exactly(file: &Path, release: &Release) -> Option<Vec<u8>> {
    let file = fs::File::open(file).ok()?;
    if !file.metadata().is_ok_and(|m| m.is_file() && m.len() == release.size as u64) {
        return None;
    }
    let mut data = Vec::with_capacity(release.size + 1);
    file.take(release.size as u64 + 1).read_to_end(&mut data).ok()?;
    release.is(&data).then_some(data)
}

/// Whether `target` is there, after `install` has had one chance to take it out of the folder next to the program. Only the
/// first one who asks has to wait for that. Nothing is written if it is there already, or if there is no such folder.
fn from_bundle(tried: &Mutex<bool>, target: &Path, install: impl FnOnce(&Path) -> bool) -> bool {
    if target.is_file() {
        return true;
    }
    let Some(folder) = own_folder().map(|folder| folder.join(COMPONENTS)).filter(|folder| folder.is_dir()) else { return false };
    let mut tried = lock(tried);
    // Somebody else may have done it in the meantime, or the program has just been removed with everything that belongs to it.
    if *tried || registry::FROZEN.load(Ordering::Relaxed) {
        return target.is_file();
    }
    *tried = true;
    target.is_file() || install(&folder)
}

fn install_font_from(folder: &Path, release: &Release, target: &Path) -> bool {
    read_exactly(&folder.join(FONT_FILE), release).is_some_and(|data| put_font(data, target).is_ok())
}

/// Whether the font is where [`typeface::own_place`] says, perhaps only now.
pub fn try_install_bundled_font() -> bool {
    static TRIED: Mutex<bool> = Mutex::new(false);
    let target = typeface::own_place();
    from_bundle(&TRIED, &target, |folder| install_font_from(folder, &font_release(), &target))
}

/// The one codec that this program loads. `scripts\release.ps1` builds it first and says here which one it is. Trial builds
/// know of none.
fn codec_release() -> Option<Release> {
    expected_codec(option_env!("DZ_CODEC_SIZE"), option_env!("DZ_CODEC_SHA256"))
}

fn expected_codec(size: Option<&str>, sha256: Option<&str>) -> Option<Release> {
    let size = size?.parse().ok().filter(|size| (1..=LARGEST).contains(size))?;
    Some(Release { version: VERSION.into(), size, sha256: from_hex(sha256?)?, notes: String::new() })
}

/// Puts a file in the place of another one without waiting for anybody, because the program is just starting. A library that
/// another window has loaded cannot be replaced, but it can be renamed.
fn swap(target: &Path, data: &[u8]) -> io::Result<()> {
    let halfway = || target.with_file_name(format!("{}{HALFWAY}", unique_id()));
    let (new, old) = (halfway(), halfway());
    let make_room = |_| {
        fs::rename(target, &old)?;
        fs::rename(&new, target).inspect_err(|_| drop(fs::rename(&old, target)))
    };
    let done = fs::write(&new, data).and_then(|()| fs::rename(&new, target).or_else(make_room));
    // What is still in use now is found by `clean_up` later.
    let _ = fs::remove_file(&new);
    let _ = fs::remove_file(&old);
    done
}

fn install_codec_from(folder: &Path, release: &Release, target: &Path) -> bool {
    let install = |data: Vec<u8>| fs::create_dir_all(target.parent()?).and_then(|()| swap(target, &data)).ok();
    read_exactly(&folder.join(CODEC_FILE), release).and_then(install).is_some()
}

/// Whether the right codec is in its place, perhaps only now. Unlike the font, one that is there already may be that of
/// another version.
fn try_install_bundled_codec(release: &Release, target: &Path) -> bool {
    read_exactly(target, release).is_some()
        || !registry::FROZEN.load(Ordering::Relaxed) && own_folder().is_some_and(|folder| install_codec_from(&folder.join(COMPONENTS), release, target))
}

/// Has the engine use the codec if there is one. Otherwise 7-Zip does everything, and nobody has to know.
pub fn load_bundled_codec() {
    let Some(release) = codec_release() else { return };
    let target = tools().join(CODEC_FILE);
    let load = || dz_engine::codec::use_verified_codec(&target, release.size, release.sha256).is_ok();
    if !load() && try_install_bundled_codec(&release, &target) {
        load();
    }
}

/// Everything that came along. Without it the program works as well, so nobody has to know if something is wrong with it.
pub fn install_bundled_components() {
    try_install_bundled_font();
    if let Some(release) = codec_release() {
        try_install_bundled_codec(&release, &tools().join(CODEC_FILE));
    }
}

// ---- once a day ----

fn today() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| (d.as_secs() / 86_400) as u32)
}

/// Whether it is time to look for a new version without being asked. Trial builds never do.
pub fn is_due(config: &Config) -> bool {
    cfg!(not(debug_assertions)) && config.updates && registry::read_u32(KEY, "UpdateChecked") != Some(today()) && runs_installed()
}

/// That is enough for today: there is nothing new, or the user has just been told about it.
pub fn is_done() {
    registry::write_u32(KEY, "UpdateChecked", today());
}

/// Does everything but installing, as if this were an older version. False if the program did not come.
#[cfg(debug_assertions)]
pub fn try_from(version: &str) -> bool {
    match newer_than(version) {
        Ok(Some(release)) => {
            println!("found {} ({} bytes): {}", release.version, release.size, release.notes.replace('\n', " / "));
            match download(&release, &Progress::default()) {
                Ok(file) => {
                    println!("downloaded and checked: {}", file.display());
                    // Nobody is going to install it.
                    let _ = fs::remove_file(file);
                    let _ = fs::remove_dir(folder());
                    return true;
                }
                Err(text) => println!("not downloaded: {text}"),
            }
        }
        Ok(None) => println!("nothing newer than {version}"),
        Err(text) => println!("failed: {text}"),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNATURE: &str = "2c3b1599ec2ee4d0423be177fc31bd2705a866bb2b44ac693b0d7ce3a466489d34175a31fc0e7019aa08d75f11da83bc9ae26997839528be73e561f80ca752f9";
    const SIGNED: &str = "dobongzip-update 1\nversion 0.0.1\nsize 3\nsha256 ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n\n시험용입니다\n둘째 줄\n";

    /// Signed by the script with the real key, for a version that is older than all others.
    #[test]
    fn only_the_author_is_believed() {
        let release = read(format!("{SIGNATURE}\n{SIGNED}").as_bytes()).unwrap();
        assert_eq!((release.version.as_str(), release.size, release.notes.as_str()), ("0.0.1", 3, "시험용입니다\n둘째 줄"));
        assert_eq!(sha256(b"abc"), Some(release.sha256));
        assert_ne!(sha256(b"abd"), Some(release.sha256));

        let refused = |text: String| read(text.as_bytes()).is_none();
        // Another version, another program, one more word, one less, and a signature that is a little different.
        assert!(refused(format!("{SIGNATURE}\n{}", SIGNED.replace("0.0.1", "9.0.1"))));
        assert!(refused(format!("{SIGNATURE}\n{}", SIGNED.replace("ba78", "ba79"))));
        assert!(refused(format!("{SIGNATURE}\n{SIGNED}x")));
        assert!(refused(format!("{SIGNATURE}\n{}", SIGNED.trim_end())));
        assert!(refused(format!("{}\n{SIGNED}", SIGNATURE.replace("2c3b", "2c3c"))));
        assert!(refused(format!("{}\n{SIGNED}", "0".repeat(128))));
        assert!(refused(SIGNED.to_string()));
        for nonsense in ["", "\n", "\n\n", "<html>\n</html>", "é\né"] {
            assert!(refused(nonsense.to_string()));
        }
    }

    #[test]
    fn a_download_that_is_too_long_is_a_wrong_one() {
        let release = read(format!("{SIGNATURE}\n{SIGNED}").as_bytes()).unwrap();
        // The server sends two bytes at a time.
        let load = |sent: &str, progress: &Progress| {
            let mut left = sent.as_bytes().chunks(2);
            gather(release.size + 1, progress, |part| {
                let next = left.next().unwrap_or_default();
                part[..next.len()].copy_from_slice(next);
                Ok(next.len())
            })
        };
        let progress = Progress::default();
        assert!(release.is(&load("abc", &progress).unwrap().unwrap()));
        assert_eq!(progress.done.load(Ordering::Relaxed), 3);
        for wrong in ["", "ab", "abd", "abcd", "abcabcabcabc"] {
            let data = load(wrong, &progress).unwrap().unwrap();
            assert!(data.len() <= 4 && !release.is(&data), "{wrong}");
        }
        progress.stop.cancel();
        assert_eq!(load("abc", &progress).unwrap(), None);
        assert!(gather(4, &Progress::default(), |_| Err(windows::core::Error::empty())).is_err());
    }

    #[test]
    fn it_is_known_beforehand_what_comes_from_others() {
        let release = ffmpeg_release();
        // The version becomes part of an address.
        assert!(release.version.contains('.') && release.version.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
        assert!(release.size > 10 << 20 && release.size < LARGEST && release.sha256 != [0; 32]);
        assert!(!release.is(b"abc") && !release.is(&vec![0; release.size]));
        assert_eq!(about_ffmpeg(), format!("gyan.dev 빌드 {}  ·  {}", FFMPEG.0, format_size(FFMPEG.1 as u64)));
        assert_eq!(ffmpeg::own_place().file_name(), Some(PARTS[2].1.as_ref()));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn the_font_is_unpacked_before_it_is_kept() {
        let release = font_release();
        assert!(release.size > 1 << 20 && release.size < typeface::LARGEST && release.sha256 != [0; 32] && FONT_PATH.contains(FONT.0));
        let dir = crate::stream::tests::Folder::new("font");
        let target = dir.0.join("fonts").join("x.ttf");
        // Nothing is left of what is no font.
        assert!(put_font(b"wOF2 and nothing else in it".to_vec(), &target).is_err() && !target.exists());
        let packed = crate::gfx::tests::woff(&crate::gfx::tests::consolas());
        for _ in 0..2 {
            assert_eq!(put_font(packed.clone(), &target), Ok(()));
        }
        let data = fs::read(&target).unwrap();
        assert!(data != packed && EmbeddedFont::read(&Arc::new(data), typeface::LARGEST).unwrap().family == "Consolas");
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 2);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn only_what_is_needed_is_taken_out_of_the_archive() {
        use dz_engine::create::Kind;
        use std::os::windows::fs::OpenOptionsExt;

        let dir = crate::stream::tests::Folder::new("tool");
        // Some have the same name, but are something else.
        for name in ["bin/ffmpeg.exe", "bin/ffplay.exe", "doc/bin/ffmpeg.exe", "doc/LICENSE", "LICENSE", "README.txt"] {
            dir.write(&format!("ffmpeg-1.0-essentials_build/{name}"), format!("this is {name}"));
        }
        let pack = |name: &str| fs::read(dir.pack(&[dir.0.join("ffmpeg-1.0-essentials_build")], name, Kind::SevenZip, |_| {})).unwrap();
        let (good, tools) = (pack("good.7z"), dir.0.join("local").join("tools"));
        let there = || {
            let files = fs::read_dir(&tools).into_iter().flatten().flatten();
            let mut files: Vec<_> = files.map(|e| (e.file_name().into_string().unwrap(), fs::read_to_string(e.path()).unwrap())).collect();
            files.sort();
            files
        };

        // Nobody waits for it any more.
        let progress = Progress::default();
        progress.stop.cancel();
        assert!(install(good.clone(), &tools, &progress).is_err() && !tools.exists());
        // The second time, there is one already.
        let expected = [("LICENSE.txt", "this is LICENSE"), ("README.txt", "this is README.txt"), ("ffmpeg.exe", "this is bin/ffmpeg.exe")];
        for _ in 0..2 {
            assert_eq!(install(good.clone(), &tools, &Progress::default()), Ok(()));
            assert_eq!(there(), expected.map(|(name, text)| (name.to_string(), text.to_string())));
        }
        // Another window uses it. That is good enough.
        let used = fs::OpenOptions::new().read(true).share_mode(1).open(tools.join("ffmpeg.exe")).unwrap();
        assert_eq!(install(good.clone(), &tools, &Progress::default()), Ok(()));
        drop(used);
        assert_eq!(there().len(), 3);
        // It uses another one, which stays as it is. Nobody is told that the new one is there.
        fs::write(tools.join("ffmpeg.exe"), "old data").unwrap();
        let used = fs::OpenOptions::new().read(true).share_mode(1).open(tools.join("ffmpeg.exe")).unwrap();
        assert!(install(good.clone(), &tools, &Progress::default()).unwrap_err().contains("다른 창을 닫고"));
        assert_eq!((there().len(), fs::read_to_string(tools.join("ffmpeg.exe")).unwrap().as_str()), (3, "old data"));
        // As soon as the other window is gone, even while this one is trying, it works.
        let closes = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(used);
        });
        assert_eq!(install(good.clone(), &tools, &Progress::default()), Ok(()));
        closes.join().unwrap();
        assert_eq!(there(), expected.map(|(name, text)| (name.to_string(), text.to_string())));

        // Nothing can be written where a file is, and nothing comes from an archive without it.
        assert!(install(good, &tools.join("ffmpeg.exe"), &Progress::default()).is_err());
        fs::remove_file(dir.0.join("ffmpeg-1.0-essentials_build/bin/ffmpeg.exe")).unwrap();
        for bad in [pack("bad.7z"), b"This is no archive.".to_vec(), Vec::new()] {
            assert!(install(bad, &dir.0.join("nowhere"), &Progress::default()).is_err());
        }
        assert!(there().len() == 3 && !dir.0.join("nowhere").exists());
    }

    /// What lies next to a program that was downloaded can come from anybody.
    #[cfg(debug_assertions)]
    #[test]
    fn only_the_expected_font_is_taken_from_the_folder_of_the_program() {
        let dir = crate::stream::tests::Folder::new("bundle");
        let packed = crate::gfx::tests::woff(&crate::gfx::tests::consolas());
        let expected = Release { version: "1.0".into(), size: packed.len(), sha256: sha256(&packed).unwrap(), notes: String::new() };
        let (folder, target) = (dir.0.join(COMPONENTS), dir.0.join("local").join("fonts").join("x.ttf"));
        assert!(!install_font_from(&folder, &expected, &target));
        // One byte is different, one is missing, and one is too much.
        let mut other = packed.clone();
        *other.last_mut().unwrap() ^= 1;
        for wrong in [other, packed[1..].to_vec(), [packed.as_slice(), b"x"].concat()] {
            dir.write(&format!("{COMPONENTS}/{FONT_FILE}"), wrong);
            assert!(!install_font_from(&folder, &expected, &target) && !target.parent().unwrap().exists());
        }
        dir.write(&format!("{COMPONENTS}/{FONT_FILE}"), &packed);
        // A real font, but not the one that this program knows.
        assert!(!install_font_from(&folder, &font_release(), &target) && !target.parent().unwrap().exists());
        assert!(install_font_from(&folder, &expected, &target));
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 2);
    }

    #[test]
    fn without_a_known_codec_there_is_none() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let release = expected_codec(Some("3"), Some(hash)).unwrap();
        assert!(release.is(b"abc") && !release.is(b"abd"));
        let too_large = (LARGEST + 1).to_string();
        for (size, sha256) in [(None, None), (Some("3"), None), (None, Some(hash)), (Some(""), Some(hash)), (Some("0"), Some(hash)), (Some("3 "), Some(hash)), (Some(&too_large), Some(hash)), (Some("3"), Some("")), (Some("3"), Some(&hash[1..]))] {
            assert!(expected_codec(size, sha256).is_none(), "{size:?} {sha256:?}");
        }
    }

    /// It is going to be run, so nothing else may ever take its place.
    #[cfg(debug_assertions)]
    #[test]
    fn only_the_expected_codec_is_taken_from_the_folder_of_the_program() {
        let dir = crate::stream::tests::Folder::new("codec");
        let codec = b"MZ this is the codec".to_vec();
        let expected = Release { version: "1.0".into(), size: codec.len(), sha256: sha256(&codec).unwrap(), notes: String::new() };
        let (folder, target) = (dir.0.join(COMPONENTS), dir.0.join("local").join("tools").join(CODEC_FILE));
        let put = |data: &[u8]| dir.write(&format!("{COMPONENTS}/{CODEC_FILE}"), data);
        let mut other = codec.clone();
        *other.last_mut().unwrap() ^= 1;
        // One byte is different, one is missing, and one is too much.
        let wrong = [other.clone(), codec[1..].to_vec(), [codec.as_slice(), b"x"].concat()];
        assert!(!install_codec_from(&folder, &expected, &target));
        for data in &wrong {
            put(data);
            assert!(!install_codec_from(&folder, &expected, &target) && !target.parent().unwrap().exists());
        }
        put(&codec);
        assert!(install_codec_from(&folder, &expected, &target) && fs::read(&target).unwrap() == codec);
        assert!(try_install_bundled_codec(&expected, &target));

        // What is there stays if there is nothing better, but it does not count as the right one.
        fs::write(&target, &other).unwrap();
        for data in &wrong {
            put(data);
            assert!(!install_codec_from(&folder, &expected, &target) && fs::read(&target).unwrap() == other);
        }
        assert!(!try_install_bundled_codec(&expected, &target));
        put(&codec);
        assert!(install_codec_from(&folder, &expected, &target) && fs::read(&target).unwrap() == codec);
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
    }

    /// After an update, windows of the older version may still be open.
    #[cfg(debug_assertions)]
    #[test]
    fn a_codec_that_is_in_use_makes_room_for_the_new_one() {
        use windows::Win32::Foundation::FreeLibrary;
        use windows::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

        let dir = crate::stream::tests::Folder::new("codec-used");
        let target = dir.0.join(CODEC_FILE);
        fs::copy(Path::new(&std::env::var_os("SystemRoot").unwrap()).join(r"System32\version.dll"), &target).unwrap();
        let library = unsafe { LoadLibraryExW(&HSTRING::from(target.as_os_str()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.unwrap();
        // Otherwise this would prove nothing.
        assert!(fs::write(&target, "new").is_err() && fs::remove_file(&target).is_err());
        let begun = std::time::Instant::now();
        swap(&target, b"new").unwrap();
        assert!(begun.elapsed() < Duration::from_secs(2) && fs::read(&target).unwrap() == b"new");
        unsafe { FreeLibrary(library) }.unwrap();
        sweep(&dir.0, HALFWAY, Duration::ZERO);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn what_is_there_is_not_taken_from_the_package_again() {
        let there = std::env::current_exe().unwrap();
        let tried = Mutex::new(false);
        assert!(from_bundle(&tried, &there, |_| panic!()) && !*lock(&tried));
        // Tests have nothing next to them.
        assert!(!from_bundle(&tried, &there.join("missing"), |_| panic!()) && !*lock(&tried));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn nobody_has_to_wait_until_everything_is_unpacked() {
        use dz_engine::create::Kind;
        let dir = crate::stream::tests::Folder::new("tool-stop");
        for (part, _) in PARTS {
            dir.write(&format!("ffmpeg-1.0/{part}"), part);
        }
        let packed = fs::read(dir.pack(&[dir.0.join("ffmpeg-1.0")], "a.7z", Kind::SevenZip, |_| {})).unwrap();
        let control = Arc::<Control>::default();
        assert_eq!(unpack(packed.clone(), &control).unwrap().len(), PARTS.len());
        control.cancel();
        assert_eq!(unpack(packed, &control), Err(GIVEN_UP.get().to_string()));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn what_was_left_halfway_is_swept_away() {
        let dir = crate::stream::tests::Folder::new("tool-sweep");
        let files = ["1a.new", "ffmpeg.exe", "LICENSE.txt"].map(|name| dir.write(name, name));
        // Somebody may be about to give it its name.
        sweep(&dir.0, HALFWAY, UNUSED);
        assert!(files.iter().all(|file| file.exists()));
        std::thread::sleep(Duration::from_millis(30));
        sweep(&dir.0, HALFWAY, Duration::from_millis(1));
        assert_eq!(files.map(|file| file.exists()), [false, true, true]);
    }

    #[test]
    fn hexadecimal_numbers() {
        assert_eq!(from_hex::<2>("0aFf"), Some([10, 255]));
        for wrong in ["", "0a", "0aff0", "0aff00", "0ag0", "+a+f", "가a"] {
            assert_eq!(from_hex::<2>(wrong), None);
        }
    }
}
