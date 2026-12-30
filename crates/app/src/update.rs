//! Finds new versions of the program and brings them here.
//!
//! They are released on GitHub: `latest.txt` says what the newest version is, and the program lies next to it.
//! Nothing is believed that is not signed with the key of the author, so that not even GitHub can bring anything
//! else to the people who use this program. `scripts\publish.ps1` makes both files.
//!
//! What helps with films that Windows does not know comes from the people who make it, when somebody wants that. This program
//! knows beforehand what they have, and takes nothing else. The same is true for the font. Whoever has the full package has
//! the font in a folder next to the program already, and it has to be the very same file there. So does the codec, which is
//! built together with the program. Whoever took the program alone can have both brought here later, see [`Parts`].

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
use dz_engine::util::{format_size, is_unique_id, unique_id};
use dz_engine::{Archive, Control, OpenOptions};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::*;

use crate::config::{Config, KEY};
use crate::ffmpeg;
use crate::gfx::EmbeddedFont;
use crate::licenses;
use crate::portable;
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
/// Another key of the author, for the day on which the first one is lost, or nothing as long as there is none. It only helps
/// whoever has a version that knows it already. `scripts\backup-key.ps1` makes it and says what belongs here.
const BACKUP_AUTHOR: &str = "";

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
    verify_with_keys(data, signature, &[AUTHOR, BACKUP_AUTHOR])
}

/// Whether it was signed with any of these keys. What is no key, such as an empty one, has signed nothing.
fn verify_with_keys(data: &[u8], signature: &[u8; 64], keys: &[&str]) -> bool {
    let Some(hash) = sha256(data) else { return false };
    keys.iter().filter_map(|key| from_hex::<64>(key)).any(|point| is_signed(&hash, signature, &point))
}

fn is_signed(hash: &[u8; 32], signature: &[u8; 64], point: &[u8; 64]) -> bool {
    let Some(key) = PublicKey::new(point) else { return false };
    unsafe { BCryptVerifySignature(key.0, None, hash, signature, BCRYPT_FLAGS(0)) }.is_ok()
}

struct PublicKey(BCRYPT_KEY_HANDLE);

impl PublicKey {
    /// `None` if the point does not lie on the curve.
    fn new(point: &[u8; 64]) -> Option<PublicKey> {
        let mut blob = Vec::from(BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
        blob.extend(32u32.to_le_bytes());
        blob.extend(point);
        let mut key = BCRYPT_KEY_HANDLE::default();
        unsafe { BCryptImportKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, None, BCRYPT_ECCPUBLIC_BLOB, &mut key, &blob, 0) }.is_ok().then_some(PublicKey(key))
    }
}

impl Drop for PublicKey {
    fn drop(&mut self) {
        let _ = unsafe { BCryptDestroyKey(self.0) };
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

/// A file that is known beforehand, and nothing else. Whoever has given up in the meantime does not get it any more, so that nothing
/// happens with it.
fn fetch_exactly(host: &str, path: &str, release: &Release, progress: &Progress, no_answer: Text) -> Result<Vec<u8>, String> {
    let go_on = || if progress.stop.is_cancelled() { Err(GIVEN_UP.get().to_string()) } else { Ok(()) };
    // Something else may have come before.
    go_on()?;
    // One byte more, so that a file that is too long is not mistaken for a server that does not answer.
    let data = fetch(host, path, release.size + 1, progress).ok().flatten().ok_or(no_answer.get())?;
    if !release.is(&data) {
        return Err(DIFFERENT.get().into());
    }
    go_on().map(|()| data)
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
        let count = count.min(limit - data.len());
        data.extend(&part[..count]);
        // Something else may have come before.
        progress.done.fetch_add(count as u64, Ordering::Relaxed);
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
    portable::data().join("update")
}

/// Brings the program here and returns where it is.
pub fn download(release: &Release, progress: &Progress) -> Result<PathBuf, String> {
    let path = format!("{RELEASES}download/v{0}/DobongZip-{0}.exe", release.version);
    let data = fetch_exactly(GITHUB, &path, release, progress, NO_SERVER)?;
    let folder = folder();
    let file = folder.join(format!("DobongZip-{}-{}.exe", release.version, unique_id()));
    fs::create_dir_all(&folder).and_then(|()| fs::write(&file, data)).map_err(|e| format!("{}\n{}", folder.display(), os_message(&e)))?;
    Ok(file)
}

/// Deletes what was downloaded for earlier updates. The newest may be about to be started by another window.
pub fn clean_up() {
    sweep(&tools(), is_halfway, UNUSED);
    sweep(&fonts(), is_halfway, UNUSED);
    if portable::is_on() {
        sweep(&codecs(), is_halfway, UNUSED);
        // It never downloads any updates. A folder with that name next to it belongs to somebody else.
        return;
    }
    sweep(&folder(), is_download, UNUSED);
    // Only when nothing is left in it.
    let _ = fs::remove_dir(folder());
}

/// By then, whoever has put something there does not need it any more.
const UNUSED: Duration = Duration::from_secs(600);

/// Whether [`download`] may have given a file this name.
fn is_download(name: &str) -> bool {
    let rest = name.strip_prefix("DobongZip-").and_then(|rest| rest.strip_suffix(".exe"));
    rest.and_then(|rest| rest.split_once('-')).is_some_and(|(version, id)| !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.') && is_unique_id(id))
}

/// Whether this was not given its name yet, see [`HALFWAY`].
fn is_halfway(name: &str) -> bool {
    name.strip_suffix(HALFWAY).is_some_and(is_unique_id)
}

/// Deletes the files that are from here and have been there for longer. Nothing else is touched, whoever has put it there.
fn sweep(folder: &Path, is_own: fn(&str) -> bool, unused: Duration) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > unused) && is_own(&entry.file_name().to_string_lossy()) {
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
    install_ffmpeg(data, progress)
}

/// Takes it out of its archive and puts it where [`ffmpeg::own_place`] says.
pub fn install_ffmpeg(packed: Vec<u8>, progress: &Progress) -> Result<(), String> {
    sweep(&tools(), is_halfway, UNUSED);
    install(packed, &tools(), progress)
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
pub fn bring_font(target: &Path, progress: &Progress) -> Result<(), String> {
    const NO_ANSWER: Text = Text("글꼴을 받는 곳에 연결하지 못했습니다.\n인터넷 연결을 확인하거나 나중에 다시 해 보세요.", "Could not connect to the site that offers the font.\nCheck your internet connection or try again later.");
    put_font(fetch_exactly(FONT_HOST, FONT_PATH, &font_release(), progress, NO_ANSWER)?, target)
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
pub const COMPONENTS: &str = "components";
const FONT_FILE: &str = "PretendardVariable.woff2";
const CODEC_FILE: &str = "dz-codec.dll";

/// The folder that the program itself is in.
fn own_folder() -> Option<PathBuf> {
    if let Some(own) = portable::current() {
        return Some(own.root().to_path_buf());
    }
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

/// The same font without keeping it.
pub fn unpack_bundled_font() -> Option<Arc<Vec<u8>>> {
    let packed = read_exactly(&own_folder()?.join(COMPONENTS).join(FONT_FILE), &font_release())?;
    EmbeddedFont::unpack(&Arc::new(packed), typeface::LARGEST).ok()
}

/// Where the codec is loaded from. A portable copy takes the one that came along right from where it lies. Nothing but the
/// expected one is loaded there either, and nobody can exchange it after it has been checked.
pub fn codec_place() -> PathBuf {
    portable::current().map_or_else(tools, |own| own.root().join(COMPONENTS)).join(CODEC_FILE)
}

fn codecs() -> PathBuf {
    codec_place().parent().unwrap_or(Path::new(".")).to_path_buf()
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

/// Puts a file in the place of another one, see [`take_place`].
fn swap(target: &Path, data: &[u8], stop: Option<&Control>) -> io::Result<()> {
    let new = target.with_file_name(format!("{}{HALFWAY}", unique_id()));
    let done = fs::write(&new, data).and_then(|()| take_place(&new, target, stop));
    // What is still in use now is found by `clean_up` later.
    let _ = fs::remove_file(&new);
    done
}

/// Gives one file the name of another one. A library that another window has loaded cannot be replaced, but it can be renamed. If
/// a virus scanner or another window is looking at one of the two just now, this tries again for as long as nobody cancels
/// `stop`. While the program is starting, there is none, because nobody should have to wait then.
fn take_place(new: &Path, target: &Path, stop: Option<&Control>) -> io::Result<()> {
    let old = target.with_file_name(format!("{}{HALFWAY}", unique_id()));
    let make_room = |error| {
        // If nothing is in the way there, what went wrong before is what somebody has to know.
        fs::rename(target, &old).map_err(|_| error)?;
        fs::rename(new, target).inspect_err(|_| drop(fs::rename(&old, target)))
    };
    let place = || if stop.is_some_and(Control::is_cancelled) { Err(io::ErrorKind::Interrupted.into()) } else { fs::rename(new, target).or_else(make_room) };
    let done = patiently_if(|error| stop.is_some() && is_blocked(error), place);
    let _ = fs::remove_file(&old);
    done
}

fn install_codec_from(folder: &Path, release: &Release, target: &Path) -> bool {
    let install = |data: Vec<u8>| fs::create_dir_all(target.parent()?).and_then(|()| swap(target, &data, None)).ok();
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
    let target = codec_place();
    let load = || dz_engine::codec::use_verified_codec(&target, release.size, release.sha256).is_ok();
    if !load() && try_install_bundled_codec(&release, &target) {
        load();
    }
}

/// Everything that came along. Without it the program works as well, so nobody has to know if something is wrong with it.
pub fn install_bundled_components() {
    try_install_bundled_font();
    let Some(release) = codec_release() else { return };
    try_install_bundled_codec(&release, &codec_place());
    // Whoever installs the full package wants the full version, whatever was said before.
    if own_folder().is_some_and(|folder| read_exactly(&folder.join(COMPONENTS).join(CODEC_FILE), &release).is_some()) {
        set_wish(true);
    }
}

// ---- the full version ----

/// What the full package has besides the program. Whoever took the program alone may want it later.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Parts {
    pub codec: bool,
    pub font: bool,
}

impl Parts {
    pub const FONT: Parts = Parts { codec: false, font: true };
    pub const CODEC: Parts = Parts { codec: true, font: false };

    /// What this copy lacks to be the full version. Trial builds lack nothing, because they know of no codec.
    pub fn missing() -> Option<Parts> {
        codec_release()?;
        Parts { codec: true, font: true }.left()
    }

    /// Without what is there by now, if that is not all of it. The font counts as well if Windows has it.
    pub fn left(self) -> Option<Parts> {
        let left = Parts { codec: self.codec && !dz_engine::codec::is_loaded(), font: self.font && !typeface::about().1 };
        (left.codec || left.font).then_some(left)
    }

    /// How much has to be loaded.
    fn bytes(self) -> u64 {
        let codec = codec_release().filter(|_| self.codec).map_or(0, |release| release.size);
        (codec + if self.font { FONT.1 } else { 0 }) as u64
    }

    pub fn size(self) -> String {
        format_size(self.bytes())
    }

    /// The Korean ones all end in such a way that "을" and "도" fit behind them.
    pub fn names(self) -> &'static str {
        match (self.codec, self.font) {
            (true, true) => tr("ZIP 가속 부품과 Pretendard 글꼴", "the ZIP accelerator and Pretendard font"),
            (true, false) => tr("ZIP 가속 부품", "the ZIP accelerator"),
            _ => tr("Pretendard 글꼴", "the Pretendard font"),
        }
    }

    /// For whoever is about to have them, or is waiting for them.
    pub fn about(self) -> String {
        let what = trf!("{}을 받습니다 ({}).", "Adds {} ({}).", self.names(), self.size());
        if self.codec { format!("{}\n{what}", tr("ZIP을 더 빠르게 압축하고 풉니다. 설정은 그대로 둡니다.", "Handles ZIP files faster and keeps your settings.")) } else { what }
    }

    /// Brings them here. The codec is used from then on, and the font as soon as somebody looks for it again.
    pub fn bring(self, progress: &Progress) -> Result<(), String> {
        progress.whole.store(self.bytes(), Ordering::Relaxed);
        if self.codec {
            bring_codec(progress)?;
        }
        if self.font {
            bring_font(&typeface::own_place(), progress)?;
        }
        Ok(())
    }
}

/// The codec is released next to the program that it was built with. This program takes no other one.
fn bring_codec(progress: &Progress) -> Result<(), String> {
    const UNUSABLE: Text = Text("받은 ZIP 가속 부품을 쓸 수 없습니다.\n보안 프로그램이 막고 있을 수 있습니다.", "The ZIP accelerator could not be used.\nSecurity software may be blocking it.");
    let load = || {
        load_bundled_codec();
        if dz_engine::codec::is_loaded() { Ok(()) } else { Err(io::Error::from(io::ErrorKind::NotFound)) }
    };
    let release = codec_release().ok_or(UNUSABLE.get())?;
    // Another window may have brought it in the meantime.
    if load().is_ok() {
        return Ok(());
    }
    let data = fetch_exactly(GITHUB, &format!("{RELEASES}download/v{VERSION}/{CODEC_FILE}"), &release, progress, NO_SERVER)?;
    let folder = codecs();
    let placed = fs::create_dir_all(&folder).and_then(|()| swap(&folder.join(CODEC_FILE), &data, Some(&progress.stop)));
    // Virus scanners look at a new library first. If it could not be put there, another window may have been faster.
    let loaded = patiently_if(|_| placed.is_ok() && !progress.stop.is_cancelled(), load);
    match placed {
        _ if loaded.is_ok() => Ok(()),
        Ok(()) => Err(UNUSABLE.get().into()),
        Err(e) => Err(format!("{}\n{}", folder.display(), os_message(&e))),
    }
}

/// Which one this is, for people. Nothing for trial builds.
pub fn edition() -> &'static str {
    match (codec_release(), Parts::missing()) {
        (None, _) => "",
        (_, None) => " Full",
        _ => " Lite",
    }
}

/// Whether there is a codec that this program cannot use. Usually it is that of another version. It is only there because somebody
/// has had the full version.
fn has_other_codec() -> bool {
    codec_release().is_some() && !dz_engine::codec::is_loaded() && codec_place().is_file()
}

const WISH: &str = "FullVersion";

/// What somebody has said last: that this is to be the full version, or that it is not. Nothing if that has not come up so far.
/// Every version since 1.8.1 looks there, so this is also how one version tells the next one. There is never anything but 0 or 1.
pub fn wish() -> Option<bool> {
    registry::read_u32(KEY, WISH).map(|value| value != 0)
}

/// Trial builds know of no codec and have no say in this. False if it could not be written down.
pub fn set_wish(full: bool) -> bool {
    codec_release().is_some() && registry::write_u32(KEY, WISH, full as u32)
}

/// What is to happen so that this is what somebody wants it to be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Next {
    /// To become the full version.
    Full(Parts),
    /// To stay the full version, although this one needs another codec than the one before.
    Codec,
}

impl Next {
    fn of(missing: Option<Parts>, wish: Option<bool>, has_other_codec: bool) -> Option<Next> {
        let parts = missing?;
        match wish {
            Some(false) => None,
            _ if has_other_codec && parts == Parts::CODEC => Some(Next::Codec),
            // Nobody has said anything yet. The window of the next update asks, and so do the settings.
            None if !has_other_codec => None,
            _ => Some(Next::Full(parts)),
        }
    }

    /// After an update.
    pub fn after_update() -> Option<Next> {
        Next::of(Parts::missing(), wish(), has_other_codec())
    }

    /// What somebody wanted and does not have, for example because the server did not answer or the window was closed too early.
    /// It is worth one more try, but nobody hears of it a third time. A new version that has only come to replace the installed
    /// one leaves that to it.
    pub fn left_over() -> Option<Next> {
        Next::after_update().filter(|_| runs_installed() && set_wish(false))
    }

    /// For whoever is offered that once more.
    pub fn reminder(self) -> String {
        match self {
            Next::Full(parts) => trf!("Full 버전으로 바꾸기를 마치지 못했습니다 ({})", "Switching to the full version is not finished ({})", parts.size()),
            Next::Codec => trf!("이 버전에 맞는 ZIP 가속 부품을 받지 못했습니다 ({})", "This version still needs its ZIP accelerator ({})", Parts::CODEC.size()),
        }
    }
}

// ---- once a day ----

fn today() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| (d.as_secs() / 86_400) as u32)
}

/// Whether it is time to look for a new version without being asked. Trial builds never do. Whoever has only downloaded the program is
/// told as well, because nothing else would say that there is a safer one by now. A portable copy has to be asked to, see
/// [`Config::usual`].
pub fn is_due(config: &Config) -> bool {
    cfg!(not(debug_assertions)) && is_time(config)
}

fn is_time(config: &Config) -> bool {
    if let Some(own) = portable::current() {
        let Some(ini) = own.read() else { return false };
        let allowed = ini.get("Updates").is_some_and(|value| value == "1");
        let checked = ini.get("UpdateChecked").and_then(|value| value.parse::<u32>().ok());
        return allowed && checked != Some(today());
    }
    config.updates && registry::read_u32(KEY, "UpdateChecked") != Some(today())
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

    use crate::portable::tests::with_portable;
    use crate::setup::tests::with_own_registry;

    /// It does not matter what is installed: neither the program itself nor a copy that somebody has downloaded is left out, and nobody
    /// hears of it more than once.
    #[test]
    fn everybody_hears_of_new_versions_once_a_day() {
        let folder = std::env::temp_dir().join(format!("dz-installed-{}", unique_id()));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("DobongZip.exe"), "another copy").unwrap();
        let result = std::panic::catch_unwind(|| {
            with_own_registry(|_| {
                let uninstall = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DobongZip";
                for installed in [false, true] {
                    if installed {
                        registry::write_string(uninstall, "InstallLocation", &folder.to_string_lossy());
                        registry::write_string(uninstall, "DisplayVersion", VERSION);
                    }
                    // This is a download in both cases.
                    assert!(crate::setup::installed().is_some() == installed && !runs_installed());
                    registry::delete_value(KEY, "UpdateChecked");
                    let config = Config::load();
                    assert!(config.updates && is_time(&config), "{installed}");
                    // Somebody may not want that.
                    assert!(!is_time(&Config { updates: false, ..config.clone() }), "{installed}");
                    is_done();
                    assert_eq!(registry::read_u32(KEY, "UpdateChecked"), Some(today()));
                    assert!(!is_time(&config), "{installed}");
                    registry::write_u32(KEY, "UpdateChecked", today() - 1);
                    assert!(is_time(&config), "{installed}");
                    // Trial builds, such as this one, leave everybody alone.
                    assert_eq!(is_due(&config), cfg!(not(debug_assertions)));
                }
            });
        });
        let _ = fs::remove_file(folder.join("DobongZip.exe"));
        let _ = fs::remove_dir(&folder);
        result.unwrap_or_else(|e| std::panic::resume_unwind(e));
    }

    /// It runs on computers of other people, and neither asks the internet by itself nor leaves anything in their registry.
    #[test]
    fn a_portable_copy_only_looks_if_its_file_says_so() {
        with_own_registry(|all| {
            // The program that is installed there has its own opinion, and has looked today.
            registry::write_u32(KEY, "Updates", 1);
            is_done();
            let before = all();
            assert!(!is_time(&Config::load()));
            for ini in ["", "[DobongZip]\r\nTile=200\r\n", "Updates=0", "Updates=", "Updates=yes", "Updates=2"] {
                with_portable(ini.as_bytes(), |_| assert!(!Config::load().updates && !is_time(&Config::load()) && !is_due(&Config::load()), "{ini}"));
            }
            with_portable(b"[DobongZip]\r\nUpdates=1\r\n", |own| {
                let there = || fs::read_to_string(own.root().join("DobongZip.ini")).unwrap();
                assert!(is_time(&Config::load()), "what counts in the registry does not count here");
                is_done();
                assert!(!is_time(&Config::load()));
                assert_eq!(there(), format!("[DobongZip]\r\nUpdates=1\r\nUpdateChecked={}\r\n", today()));
                own.change(|ini| ini.set("UpdateChecked", &(today() - 1).to_string()));
                assert!(is_time(&Config::load()));
            });
            // The switch in the settings writes it down, and back to how it was at first means off.
            with_portable(b"", |own| {
                let there = || fs::read_to_string(own.root().join("DobongZip.ini")).unwrap();
                assert_eq!(Config::load(), Config::usual());
                Config::update(|c| c.updates = true);
                assert!(is_time(&Config::load()) && there().contains("Updates=1\r\n"), "{}", there());
                Config::update(|c| *c = Config::usual());
                assert!(!is_time(&Config::load()) && there().contains("Updates=0\r\n"), "{}", there());
            });
            assert!(all() == before, "a portable copy has written to the registry");
            assert!(Config::usual() == Config::default() && Config::load().updates);
        });
    }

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

    /// A key that only this test knows, and that is gone after it.
    struct Signer(BCRYPT_KEY_HANDLE);

    impl Signer {
        fn new() -> Signer {
            let mut key = BCRYPT_KEY_HANDLE::default();
            unsafe {
                BCryptGenerateKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, &mut key, 256, 0).ok().unwrap();
                BCryptFinalizeKeyPair(key, 0).ok().unwrap();
            }
            Signer(key)
        }

        /// The public half, written like [`AUTHOR`].
        fn point(&self) -> String {
            let (mut blob, mut size) = ([0; 72], 0);
            unsafe { BCryptExportKey(self.0, None, BCRYPT_ECCPUBLIC_BLOB, Some(&mut blob), &mut size, 0) }.ok().unwrap();
            assert_eq!((size, &blob[..4]), (72, BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes().as_slice()));
            blob[8..].iter().map(|byte| format!("{byte:02x}")).collect()
        }

        fn sign(&self, data: &[u8]) -> [u8; 64] {
            let (mut signature, mut size) = ([0; 64], 0);
            unsafe { BCryptSignHash(self.0, None, &sha256(data).unwrap(), Some(&mut signature), &mut size, BCRYPT_FLAGS(0)) }.ok().unwrap();
            assert_eq!(size, 64);
            signature
        }
    }

    impl Drop for Signer {
        fn drop(&mut self) {
            let _ = unsafe { BCryptDestroyKey(self.0) };
        }
    }

    #[test]
    fn a_second_key_is_as_good_as_the_first() {
        let (first, second, stranger) = (Signer::new(), Signer::new(), Signer::new());
        let (one, two) = (first.point(), second.point());
        let data = SIGNED.as_bytes();
        let changed = SIGNED.replace("0.0.1", "9.0.1");
        for signer in [&first, &second] {
            let signature = signer.sign(data);
            assert!(verify_with_keys(data, &signature, &[&one, &two]) && verify_with_keys(data, &signature, &[&two, &one]));
            assert!(!verify_with_keys(changed.as_bytes(), &signature, &[&one, &two]));
            let mut other = signature;
            other[63] ^= 1;
            assert!(!verify_with_keys(data, &other, &[&one, &two]));
        }
        assert!(!verify_with_keys(data, &stranger.sign(data), &[&one, &two]));

        // Without a second key, or with something that is none, only the first one counts, wherever it stands.
        let nowhere = "1".repeat(128);
        for none in ["", " ", &two[1..], &nowhere, &"0".repeat(128)] {
            for keys in [[one.as_str(), none], [none, one.as_str()]] {
                assert!(verify_with_keys(data, &first.sign(data), &keys), "{none}");
                assert!(!verify_with_keys(data, &second.sign(data), &keys), "{none}");
            }
            assert!(!verify_with_keys(data, &first.sign(data), &[none]) && !verify_with_keys(data, &[0; 64], &[none]), "{none}");
        }
        assert!(!verify_with_keys(data, &first.sign(data), &[]));
    }

    /// Otherwise nobody would notice before the first key is lost, and then it would be too late.
    #[test]
    fn the_keys_of_the_author_are_keys() {
        let keys: Vec<_> = [AUTHOR, BACKUP_AUTHOR].into_iter().filter(|key| !key.is_empty()).collect();
        for key in &keys {
            assert!(from_hex(key).is_some_and(|point| PublicKey::new(&point).is_some()), "{key}");
            // The script that signs looks for it as it is written here.
            assert_eq!(*key, key.to_lowercase());
        }
        assert!(keys[0] == AUTHOR && keys.get(1) != Some(&AUTHOR));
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
        // One thing after the other counts together.
        for sum in [3, 6] {
            assert!(release.is(&load("abc", &progress).unwrap().unwrap()));
            assert_eq!(progress.done.load(Ordering::Relaxed), sum);
        }
        for wrong in ["", "ab", "abd", "abcd", "abcabcabcabc"] {
            let data = load(wrong, &progress).unwrap().unwrap();
            assert!(data.len() <= 4 && !release.is(&data), "{wrong}");
        }
        // What is not taken does not count either.
        assert_eq!(progress.done.load(Ordering::Relaxed), 6 + 2 + 3 + 4 + 4);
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
    fn everybody_hears_what_the_full_version_brings() {
        let (all, codec) = (Parts { codec: true, font: true }, Parts::CODEC);
        assert_eq!([all, codec, Parts::FONT].map(Parts::names), ["ZIP 가속 부품과 Pretendard 글꼴", "ZIP 가속 부품", "Pretendard 글꼴"]);
        assert!(all.about().ends_with(&format!("\nZIP 가속 부품과 Pretendard 글꼴을 받습니다 ({}).", all.size())));
        // The font makes nothing faster.
        assert_eq!(Parts::FONT.about(), format!("Pretendard 글꼴을 받습니다 ({}).", font_size()));
        // Tests know of no codec, so there is nothing that could be missing, and they have no say in what somebody wants.
        assert_eq!((codec_release().is_some(), Parts::missing(), edition(), has_other_codec(), Next::after_update()), (false, None, "", false, None));
        assert!(codec.bytes() == 0 && all.bytes() == FONT.1 as u64 && codec.bring(&Progress::default()).is_err() && !set_wish(true));
    }

    #[test]
    fn it_becomes_what_somebody_wants_it_to_be() {
        let (all, codec, font) = (Parts { codec: true, font: true }, Parts::CODEC, Parts::FONT);
        // What is missing, what somebody has said, whether there is a codec of another version, and what comes of that.
        for (missing, wish, has_other_codec, next) in [
            // Up to 1.8.0 nobody was asked, and nobody is right after the update.
            (Some(all), None, false, None),
            (Some(codec), None, false, None),
            (Some(font), None, false, None),
            // Whoever has one of these had the full version.
            (Some(codec), None, true, Some(Next::Codec)),
            (Some(all), None, true, Some(Next::Full(all))),
            (Some(codec), Some(true), true, Some(Next::Codec)),
            (Some(all), Some(true), true, Some(Next::Full(all))),
            (Some(all), Some(true), false, Some(Next::Full(all))),
            (Some(font), Some(true), false, Some(Next::Full(font))),
            // But whoever says no gets nothing, whatever there is.
            (Some(all), Some(false), false, None),
            (Some(codec), Some(false), true, None),
            (Some(all), Some(false), true, None),
            (None, None, false, None),
            (None, Some(true), false, None),
        ] {
            assert_eq!(Next::of(missing, wish, has_other_codec), next, "{missing:?} {wish:?} {has_other_codec}");
        }
    }

    #[test]
    fn nobody_is_asked_for_anything_after_somebody_has_given_up() {
        // There is no such server, and whoever asked for it would hear that.
        let release = Release { version: "1.0".into(), size: 3, sha256: sha256(b"abc").unwrap(), notes: String::new() };
        let progress = Progress::default();
        let get = || fetch_exactly("dobongzip.invalid", "/x", &release, &progress, NO_SERVER);
        assert_eq!(get(), Err(NO_SERVER.get().to_string()));
        progress.stop.cancel();
        assert_eq!(get(), Err(GIVEN_UP.get().to_string()));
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
        swap(&target, b"new", None).unwrap();
        assert!(begun.elapsed() < Duration::from_secs(2) && fs::read(&target).unwrap() == b"new");
        unsafe { FreeLibrary(library) }.unwrap();
        sweep(&dir.0, is_halfway, Duration::ZERO);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    /// Virus scanners look at a library that has just been written, and other windows whether it is the right one. Meanwhile nobody
    /// can give it another name.
    #[cfg(debug_assertions)]
    #[test]
    fn whoever_waits_gets_past_somebody_who_only_looks() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = crate::stream::tests::Folder::new("codec-blocked");
        let (new, target) = (dir.0.join("1.new"), dir.0.join(CODEC_FILE));
        // What was there before, and what somebody looks at.
        for (old, looked_at) in [(None, &new), (Some("old"), &new), (Some("old"), &target)] {
            let _ = fs::remove_file(&target);
            if let Some(text) = old {
                fs::write(&target, text).unwrap();
            }
            fs::write(&new, "new").unwrap();
            let held = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(looked_at).unwrap();
            let begun = std::time::Instant::now();
            // It has to be the true reason, also if there is nothing to be renamed.
            let error = take_place(&new, &target, None).unwrap_err();
            assert!(is_blocked(&error) && begun.elapsed() < Duration::from_secs(1), "{old:?}: {error}");
            // Whoever gives up while waiting leaves everything as it was.
            let stop = Control::default();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(100));
                    stop.cancel();
                });
                assert_eq!(take_place(&new, &target, Some(&stop)).unwrap_err().kind(), io::ErrorKind::Interrupted);
            });
            assert_eq!(fs::read(&target).ok(), old.map(Vec::from));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(300));
                    drop(held);
                });
                take_place(&new, &target, Some(&Control::default())).unwrap();
            });
            assert_eq!((fs::read(&target).unwrap(), fs::read_dir(&dir.0).unwrap().count()), (b"new".to_vec(), 1), "{old:?}");
        }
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
        let (halfway, download) = (format!("{}.new", unique_id()), format!("DobongZip-1.9.0-{}.exe", unique_id()));
        let names = [halfway.as_str(), &download, "ffmpeg.exe", "LICENSE.txt", "mine.new", "1a.new", "DobongZip-1.9.0.exe", "DobongZip-1.9.0-mine.exe", "notes.txt"];
        let files = names.map(|name| dir.write(name, name));
        let there = || files.iter().map(|file| file.exists()).collect::<Vec<_>>();
        // Somebody may be about to give it its name.
        sweep(&dir.0, is_halfway, UNUSED);
        assert_eq!(there(), [true; 9]);
        std::thread::sleep(Duration::from_millis(30));
        sweep(&dir.0, is_halfway, Duration::from_millis(1));
        assert_eq!(there(), [false, true, true, true, true, true, true, true, true]);
        sweep(&dir.0, is_download, Duration::from_millis(1));
        assert_eq!(there(), [false, false, true, true, true, true, true, true, true]);
    }

    #[test]
    fn hexadecimal_numbers() {
        assert_eq!(from_hex::<2>("0aFf"), Some([10, 255]));
        for wrong in ["", "0a", "0aff0", "0aff00", "0ag0", "+a+f", "가a"] {
            assert_eq!(from_hex::<2>(wrong), None);
        }
    }
}
