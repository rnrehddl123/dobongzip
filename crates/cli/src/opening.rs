//! Opening an archive, and finding out whether the password is right before anything else happens.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;

use dz_engine::identity::Identity;
use dz_engine::lang::tr;
use dz_engine::sevenzip::op_result;
use dz_engine::streams::{open_shared, Sink, Target};
use dz_engine::{trf, Archive, ArchiveInfo, Control, Error, Item, OpenOptions};

use crate::args::Args;
use crate::failure::{self, Failure};

/// Nobody has a password that is any longer. Without a limit, the wrong file would be read to its end.
const LONGEST_PASSWORD: u64 = 64 << 10;

/// Reads the password from where it is, if one was given at all. Nothing here ever says what it is, nor what was given instead of it.
pub fn password(args: &Args) -> Result<Option<String>, Failure> {
    const SOURCES: [&str; 4] = ["--password", "--password-env", "--password-file", "--password-stdin"];
    let given: Vec<&str> = SOURCES.into_iter().filter(|name| args.has(name)).collect();
    if let [one, other, ..] = given[..] {
        return Err(Failure::usage(trf!("{one}와 {other}는 함께 쓸 수 없습니다.", "{one} and {other} cannot be used together.")));
    }
    let Some(source) = given.first() else { return Ok(None) };
    let value = args.given(source).unwrap_or_default();
    let password = match *source {
        "--password" => value.to_str().map(str::to_string).ok_or_else(|| Failure::usage(tr("암호를 읽을 수 없습니다.", "The password cannot be read."))),
        "--password-env" => {
            let found = std::env::var(value).ok().filter(|password| !password.is_empty());
            found.ok_or_else(|| {
                Failure::usage(tr("--password-env로 지정한 환경 변수가 없거나 비어 있습니다.", "The environment variable given with --password-env is not set, or it is empty."))
                    .hint(tr("암호가 아니라 변수의 이름을 주고, 변수는 dz를 실행하기 전에 정하세요.", "Pass the name of the variable and not the password itself, and set it before running dz."))
            })
        }
        "--password-file" => {
            let path = Path::new(value);
            let read = std::fs::File::open(path).and_then(read_some);
            read.map_err(|e| Failure::io(tr("암호 파일을 읽지", "read the password file"), path, &e)).and_then(|data| decode(data, source))
        }
        // Nothing here asks anybody, so nobody would know that it is waiting.
        _ if std::io::stdin().is_terminal() => {
            let hint = tr("echo 암호 | dz ... --password-stdin 처럼 넘기거나 --password-env를 쓰세요.", "Pipe it in, as with: echo PASSWORD | dz ... --password-stdin, or use --password-env.");
            Err(Failure::usage(tr("--password-stdin은 터미널에서 입력받지 않습니다.", "--password-stdin does not read from a terminal.")).hint(hint))
        }
        _ => {
            let read = read_some(std::io::stdin().lock());
            read.map_err(|e| Failure::usage(trf!("표준 입력에서 암호를 읽지 못했습니다: {e}", "Could not read the password from the standard input: {e}"))).and_then(|data| decode(data, source))
        }
    }?;
    Ok(Some(password))
}

fn read_some(source: impl Read) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    source.take(LONGEST_PASSWORD + 1).read_to_end(&mut data)?;
    Ok(data)
}

fn decode(data: Vec<u8>, source: &str) -> Result<String, Failure> {
    if data.len() as u64 > LONGEST_PASSWORD {
        return Err(Failure::usage(trf!("{source}로 받은 암호가 너무 깁니다.", "What came from {source} is too long for a password.")));
    }
    let text = String::from_utf8(data).map_err(|_| Failure::usage(trf!("{source}로 받은 암호가 UTF-8이 아닙니다.", "The password from {source} is not UTF-8.")))?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    // Most programs end a text with this, and it is no part of the password.
    let text = text.strip_suffix('\n').map_or(text, |text| text.strip_suffix('\r').unwrap_or(text));
    if text.is_empty() {
        return Err(Failure::usage(trf!("{source}로 받은 암호가 비어 있습니다.", "The password from {source} is empty.")));
    }
    Ok(text.to_string())
}

/// The complete path, because that is what the results are about, whatever the current folder was.
pub fn absolute(path: &Path) -> Result<PathBuf, Failure> {
    std::path::absolute(path).map_err(|e| Failure::io(tr("경로를 읽지", "use this path"), path, &e))
}

/// Says what kind of problem it is if there is no file to begin with. The engine only has words for that.
pub fn existing_file(path: &Path) -> Result<PathBuf, Failure> {
    let path = absolute(path)?;
    let what = tr("압축파일을 열지", "open the archive");
    let meta = path.metadata().map_err(|e| Failure::io(what, &path, &e))?;
    if !meta.is_file() {
        let message = trf!("압축파일이 아니라 폴더입니다.\n{}", "This is a folder and not an archive.\n{}", path.display());
        return Err(Failure::new(failure::NOT_ARCHIVE, message).with("path", &path));
    }
    open_shared(&path).map_err(|e| Failure::io(what, &path, &e))?;
    Ok(path)
}

/// Opens the archive at the first place of the command. Only names and the like have been read then, so nothing is known about the password
/// unless the names are encrypted as well.
pub fn open(args: &Args, password: Option<String>, control: &Arc<Control>) -> Result<Archive, Failure> {
    let path = existing_file(args.place_path(0))?;
    // Nobody needs the tar in a .tar.gz twice here, so there is no reason to keep all of it.
    let options = OpenOptions { password, code_page: args.code_page(), control: control.clone(), streaming: true, ..Default::default() };
    let archive = Archive::open(&path, &options).map_err(|e| Failure::from(e).with("path", &path))?;
    if !belongs(&archive.info, &path) {
        let other = archive.info.file_name();
        let hint = if archive.info.volumes_unsure {
            trf!("{other}에 속한 분할 파일인지 확실하지 않습니다. 그 압축파일을 말한 것이면 그 이름을 쓰세요.", "It is not certain that this is a volume of {other}. If you mean that archive, use its name.")
        } else {
            trf!("{other}에 속한 분할 파일이 아닙니다. 그 압축파일을 말한 것이면 그 이름을 쓰세요.", "It is no volume of {other}. If you mean that archive, use its name.")
        };
        return Err(Failure::from(Error::NotArchive).hint(hint).with("path", &path));
    }
    Ok(archive)
}

/// Whether the archive really consists of this file, among others. The engine finds an archive by the name of any of its volumes, but next to
/// an "a.zip", an "a.z01" may be something else, and so may an "a.zip.002" next to an "a.zip.001". Whoever names that one does not mean the other.
pub fn belongs(info: &ArchiveInfo, path: &Path) -> bool {
    let name = |path: &Path| path.to_string_lossy().to_lowercase();
    let wanted = name(path);
    // If nobody can tell where the archive ends, only its beginning is certain.
    let certain = if info.volumes_unsure { 1 } else { info.volumes.len() };
    let is_known = |own: Identity| info.identities.iter().take(certain).any(|known| *known == Some(own));
    info.volumes.iter().take(certain).any(|volume| name(volume) == wanted) || Identity::of(path).is_ok_and(is_known)
}

/// Makes sure that those of the files that are encrypted can be read. Without a password or with a wrong one, this is where it ends.
pub fn unlock(archive: &mut Archive, control: &Arc<Control>, is_wanted: impl Fn(&Item) -> bool) -> Result<(), Failure> {
    let info = archive.info.clone();
    let locked = || info.items.iter().filter(|item| item.encrypted && !item.is_dir);
    let Some(wanted) = locked().filter(|item| is_wanted(item)).min_by_key(|item| (item.size == Some(0), item.size)) else { return Ok(()) };
    // Nobody could have read the names without it.
    if info.headers_encrypted {
        return Ok(());
    }
    let Some(password) = archive.password.clone() else { return Err(Error::PasswordRequired.into()) };
    if archive.unlock(&password, control)? {
        return Ok(());
    }
    // The one that was tried is the smallest of all. It may be damaged, or have another password than those that are wanted.
    let is_other = locked().any(|item| !is_wanted(item));
    if is_other && seems_right(archive, wanted.index, control)? { Ok(()) } else { Err(Error::WrongPassword.into()) }
}

/// Whether the beginning of this file can be decompressed.
fn seems_right(archive: &Archive, index: u32, control: &Arc<Control>) -> Result<bool, Failure> {
    /// Garbage does not get that far.
    const ENOUGH: u64 = 16 << 20;
    struct Probe {
        control: Arc<Control>,
        result: AtomicI32,
        seen: AtomicU64,
    }
    impl Sink for Probe {
        fn begin(&self, _: u32) -> dz_engine::Result<Option<Arc<dyn Target>>> {
            Ok(None)
        }
        fn end(&self, _: u32, result: i32) -> dz_engine::Result<()> {
            self.result.store(result, Ordering::Relaxed);
            Ok(())
        }
        fn completed(&self, bytes: u64) {
            self.seen.store(bytes, Ordering::Relaxed);
        }
        fn proceed(&self) -> bool {
            self.seen.load(Ordering::Relaxed) < ENOUGH && self.control.proceed()
        }
    }
    let probe = Arc::new(Probe { control: control.clone(), result: AtomicI32::new(op_result::UNAVAILABLE), seen: AtomicU64::new(0) });
    match archive.run(&[index], true, probe.clone()) {
        Err(Error::Cancelled) if !control.is_cancelled() => Ok(true),
        Err(e) => Err(e.into()),
        Ok(()) => Ok(matches!(probe.result.load(Ordering::Relaxed), op_result::OK | op_result::DATA_AFTER_END)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_break_is_no_part_of_a_password() {
        let read = |text: &str| decode(text.as_bytes().to_vec(), "--password-file").ok();
        for (text, password) in [("a b", Some("a b")), ("암호\r\n", Some("암호")), ("x\n", Some("x")), ("x\n\n", Some("x\n")), ("\u{FEFF}x", Some("x")), (" x ", Some(" x ")), ("", None), ("\n", None)] {
            assert_eq!(read(text).as_deref(), password, "{text:?}");
        }
        assert!(decode(vec![0xFF, 0xFE, b'x', 0], "--password-stdin").is_err() && decode(vec![b'x'; 70_000], "--password-stdin").is_err());
    }
}
