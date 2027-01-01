//! `dz read`: a single file of an archive, or a part of it, without anything on the disk.

use std::io::{self, BufWriter, Write};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use dz_engine::archive::Link;
use dz_engine::error::describe_result;
use dz_engine::lang::tr;
use dz_engine::sevenzip::op_result;
use dz_engine::streams::{lock, Sink, Target};
use dz_engine::util::format_size;
use dz_engine::{trf, Archive, Control, Error, Item};

use crate::args::Args;
use crate::failure::{self, Failure};
use crate::fields;
use crate::json::Json;
use crate::output::{Mode, Output, Reply};
use crate::{console, opening, paths};

/// What is written without asking for it. All of it is checked before, because it fits into the memory.
const MOST_RAW: u64 = 1 << 20;
/// A language model would not want to have more at once.
const MOST_JSON: u64 = 64 << 10;
/// It has to be in the memory as a whole, and that several times.
const MOST_AT_ONCE: u64 = 64 << 20;

pub fn run(args: &Args, output: &Output) -> Result<Reply, Failure> {
    let password = opening::password(args)?;
    let control = console::control();
    let mut archive = opening::open(args, password, &control)?;
    let info = archive.info.clone();
    let wanted = args.place(1);
    let item = find_file(&info, &wanted)?;
    opening::unlock(&mut archive, &control, |other| other.index == item.index)?;

    let offset = args.number("--offset").unwrap_or(0);
    let most = args.number("--max-bytes");
    let lines = args.number("--head-lines").filter(|lines| *lines > 0);
    let most = match output.mode {
        Mode::Text => match most {
            Some(0) => u64::MAX,
            Some(most) => most,
            None if lines.is_some() => u64::MAX,
            None => return read_whole(&archive, item, offset, &control, output),
        },
        _ => most.map_or(MOST_JSON, |most| if most == 0 { MOST_AT_ONCE } else { most.min(MOST_AT_ONCE) }),
    };
    if output.is_text() {
        // There is nothing to keep, however much it is.
        output.flush();
        let writer = Arc::new(Mutex::new((BufWriter::with_capacity(64 << 10, io::stdout()), None::<io::Error>)));
        let sink = writer.clone();
        let taken = Part { offset, most, lines }.take(&archive, item, &control, move |data| {
            let mut writer = lock(&sink);
            if writer.1.is_none() {
                writer.1 = writer.0.write_all(data).err();
            }
            writer.1.is_none()
        })?;
        let mut writer = lock(&writer);
        if writer.1.is_none() {
            writer.1 = writer.0.flush().err();
        }
        if let Some(error) = writer.1.take() {
            output.record_io_error(error);
        }
        if taken.is_cut {
            let (shown, all) = (format_size(taken.length), item.size.map_or("?".to_string(), format_size));
            output.note(&trf!("{shown}까지만 썼습니다(전체 {all}). 이어서 읽으려면 --offset {}", "Stopped after {shown} of {all}. Go on with --offset {}", offset + taken.length));
        }
        return Ok(Reply::default());
    }

    let (data, taken) = Part { offset, most, lines }.take_bytes(&archive, item, &control)?;
    let Encoded { encoding, content, length, is_lossy } = encode(&data, args.text("--encoding").as_deref(), taken.is_cut);
    let is_cut = taken.is_cut || length < data.len();
    let content = Json::from(content);
    let mut fields = fields! {
        "archive" => &info.path,
        "entry" => item.path.as_str(),
        "index" => item.index,
        "size" => item.size,
        "offset" => offset,
        "bytes_read" => length,
        "truncated" => is_cut,
        "next_offset" => is_cut.then_some(offset + length as u64),
        "encoding" => encoding,
        "lossy" => is_lossy,
    };
    if output.mode == Mode::Ndjson {
        output.event("content", fields! { "offset" => offset, "encoding" => encoding, "content" => content });
    } else {
        fields.push(("content", content));
    }
    Ok(fields.into())
}

fn find_file<'a>(info: &'a dz_engine::ArchiveInfo, wanted: &str) -> Result<&'a Item, Failure> {
    let found = paths::find(info, wanted)?;
    let item = match found.files[..] {
        [item] => item,
        [] => {
            let message = trf!("파일이 아니라 폴더입니다: {wanted}", "This is a folder and not a file: {wanted}");
            return Err(Failure::new(failure::ENTRY_IS_FOLDER, message).hint(tr("dz list --dir로 안에 든 것을 볼 수 있습니다.", "Run dz list --dir to see what is in it.")).with("entry", wanted));
        }
        _ => {
            let hint = tr("dz extract --entry는 모두 서로 다른 이름으로 풉니다.", "dz extract --entry extracts all of them under different names.");
            return Err(paths::ambiguous(wanted, found.files.iter().map(|file| fields! { "index" => file.index, "path" => file.path.as_str(), "size" => file.size }.into()).collect(), hint));
        }
    };
    // The content of a link without a target is its target.
    if let Some(link @ (Link::Symbolic(Some(target)) | Link::Hard(target))) = &item.link {
        let message = trf!("다른 항목을 가리키는 링크입니다: {wanted} -> {target}", "This is a link to another entry: {wanted} -> {target}");
        return Err(Failure::new(failure::ENTRY_IS_LINK, message).hint(tr("링크가 가리키는 항목을 읽으세요.", "Read the entry that it leads to.")).with("entry", item.path.as_str()).with("link", paths::link_json(link)));
    }
    Ok(item)
}

/// All that there is, if it is not too much. Nothing is written before it is clear that nothing is wrong with it.
fn read_whole(archive: &Archive, item: &Item, offset: u64, control: &Arc<Control>, output: &Output) -> Result<Reply, Failure> {
    let too_large = || {
        let size = item.size.map_or_else(|| trf!("{} 이상", "more than {}", format_size(MOST_RAW)), format_size);
        let message = trf!("한도를 정하지 않고 쓰기에는 너무 큽니다({size}).", "This is too large to be written without a limit ({size}).");
        let hint = tr("--max-bytes나 --head-lines로 한도를 정하세요. --max-bytes 0은 끝까지 씁니다.", "Set a limit with --max-bytes or --head-lines. --max-bytes 0 writes all of it.");
        Failure::new(failure::OUTPUT_TOO_LARGE, message).hint(hint).with("size", item.size).with("limit", MOST_RAW)
    };
    if item.size.is_some_and(|size| size.saturating_sub(offset) > MOST_RAW) {
        return Err(too_large());
    }
    let (data, taken) = Part { offset, most: MOST_RAW, lines: None }.take_bytes(archive, item, control)?;
    if taken.is_cut {
        return Err(too_large());
    }
    output.put(&data);
    Ok(Reply::default())
}

// ---- reading ----

/// Which part of a file is wanted.
#[derive(Clone, Copy)]
struct Part {
    offset: u64,
    most: u64,
    lines: Option<u64>,
}

/// What came out of it.
#[derive(Clone, Copy, Default)]
struct Taken {
    length: u64,
    /// More would have followed.
    is_cut: bool,
}

struct State<F> {
    skip: u64,
    /// Bytes and lines that are still wanted.
    room: u64,
    lines: Option<u64>,
    taken: Taken,
    /// Gone as soon as 7-Zip has nothing more to say.
    give: Option<F>,
}

struct Reader<F>(Mutex<State<F>>);

impl<F: FnMut(&[u8]) -> bool + Send> Target for Reader<F> {
    fn write(&self, mut data: &[u8]) -> dz_engine::Result<()> {
        let mut state = lock(&self.0);
        let skipped = usize::try_from(state.skip).unwrap_or(usize::MAX).min(data.len());
        state.skip -= skipped as u64;
        data = &data[skipped..];
        if data.is_empty() {
            return Ok(());
        }
        let mut length = usize::try_from(state.room).unwrap_or(usize::MAX).min(data.len());
        if let Some(lines) = &mut state.lines {
            let ends = data[..length].iter().enumerate().filter(|(_, byte)| **byte == b'\n').map(|(at, _)| at + 1);
            if *lines == 0 {
                length = 0;
            } else {
                for end in ends {
                    *lines -= 1;
                    if *lines == 0 {
                        length = end;
                        break;
                    }
                }
            }
        }
        state.room -= length as u64;
        state.taken.length += length as u64;
        state.taken.is_cut = length < data.len();
        // This is the only way to tell 7-Zip that there is no need for more.
        let goes_on = length == 0 || state.give.as_mut().is_some_and(|give| give(&data[..length]));
        if goes_on && !state.taken.is_cut { Ok(()) } else { Err(Error::Cancelled) }
    }
}

struct ReadSink<F> {
    reader: Arc<Reader<F>>,
    control: Arc<Control>,
    result: AtomicI32,
}

impl<F: FnMut(&[u8]) -> bool + Send + 'static> Sink for ReadSink<F> {
    fn begin(&self, _: u32) -> dz_engine::Result<Option<Arc<dyn Target>>> {
        Ok(Some(self.reader.clone()))
    }

    fn end(&self, _: u32, result: i32) -> dz_engine::Result<()> {
        self.result.store(result, Ordering::Relaxed);
        Ok(())
    }

    fn proceed(&self) -> bool {
        self.control.proceed()
    }
}

impl Part {
    /// Collects the bytes into memory without copying each chunk twice.
    fn take_bytes(self, archive: &Archive, item: &Item, control: &Arc<Control>) -> Result<(Vec<u8>, Taken), Failure> {
        let cap = item.size.map_or(0, |size| size.saturating_sub(self.offset)).min(self.most).min(MOST_AT_ONCE) as usize;
        let data = Arc::new(Mutex::new(Vec::with_capacity(cap)));
        let keep = data.clone();
        let taken = self.take(archive, item, control, move |bytes| {
            lock(&keep).extend_from_slice(bytes);
            true
        })?;
        let data = std::mem::take(&mut *lock(&data));
        Ok((data, taken))
    }

    /// Hands over the bytes as they come. Whoever takes them says whether there is a point in going on.
    fn take<F: FnMut(&[u8]) -> bool + Send + 'static>(self, archive: &Archive, item: &Item, control: &Arc<Control>, give: F) -> Result<Taken, Failure> {
        let state = State { skip: self.offset, room: self.most, lines: self.lines, taken: Taken::default(), give: Some(give) };
        let sink = Arc::new(ReadSink { reader: Arc::new(Reader(Mutex::new(state))), control: control.clone(), result: AtomicI32::new(op_result::UNAVAILABLE) });
        let result = archive.run(&[item.index], false, sink.clone());
        let verdict = sink.result.load(Ordering::Relaxed);
        let mut state = lock(&sink.reader.0);
        let taken = state.taken;
        state.give = None;
        match result {
            Err(Error::Cancelled) if !control.is_cancelled() => Ok(taken),
            Err(e) => Err(e.into()),
            Ok(()) => match verdict {
                op_result::OK | op_result::DATA_AFTER_END => Ok(taken),
                op_result::WRONG_PASSWORD => Err(Error::WrongPassword.into()),
                op_result::UNSUPPORTED_METHOD => Err(Failure::new(failure::UNSUPPORTED_FORMAT, format!("{}: {}", describe_result(verdict), item.method)).with("entry", item.path.as_str())),
                _ => {
                    let code = if archive.info.missing_volume.is_some() { failure::MISSING_VOLUME } else { failure::CORRUPT_ARCHIVE };
                    Err(Failure::new(code, format!("{}: {}", item.path, describe_result(verdict))).with("entry", item.path.as_str()).with("bytes_read", taken.length))
                }
            },
        }
    }
}

// ---- writing it down ----

struct Encoded {
    encoding: &'static str,
    content: String,
    /// So many bytes are in there. A character that is not complete stays out.
    length: usize,
    is_lossy: bool,
}

/// As text if it is some, and if nobody wants something else. `is_cut` tells that the end of the data is not that of the file.
fn encode(data: &[u8], wanted: Option<&str>, is_cut: bool) -> Encoded {
    let text = match std::str::from_utf8(data) {
        Ok(text) => Some(text),
        // Only the last character is missing something. Without any other, there would be no way to get past it.
        Err(e) if is_cut && e.error_len().is_none() && e.valid_up_to() > 0 => std::str::from_utf8(&data[..e.valid_up_to()]).ok(),
        Err(_) => None,
    };
    let is_text = text.filter(|text| wanted == Some("utf8") || !text.contains('\0'));
    match (wanted, is_text) {
        (None | Some("utf8"), Some(text)) => Encoded { encoding: "utf8", content: text.to_string(), length: text.len(), is_lossy: false },
        (Some("utf8"), None) => Encoded { encoding: "utf8", content: String::from_utf8_lossy(data).into_owned(), length: data.len(), is_lossy: true },
        _ => Encoded { encoding: "base64", content: base64(data), length: data.len(), is_lossy: false },
    }
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for three in data.chunks(3) {
        let bits = (0..3).fold(0, |bits, at| bits << 8 | three.get(at).copied().unwrap_or(0) as usize);
        for at in 0..4 {
            out.push(if at <= three.len() { LETTERS[bits >> (18 - 6 * at) & 63] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_what_everybody_else_writes() {
        for (data, expected) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(data.as_bytes()), expected);
        }
        assert_eq!(base64(&[0xFB, 0xEF, 0xFF]), "++//");
    }

    #[test]
    fn no_character_is_cut_in_two() {
        let text = "도봉".as_bytes();
        let told = |data: &[u8], wanted, is_cut| {
            let encoded = encode(data, wanted, is_cut);
            (encoded.encoding, encoded.content, encoded.length, encoded.is_lossy)
        };
        assert_eq!(told(&text[..5], None, true), ("utf8", "도".into(), 3, false));
        // At the end of a file, it is no text any more.
        assert_eq!(told(&text[..5], None, false).0, "base64");
        // Whoever asks for less than a character still gets on.
        assert_eq!(told(&text[..2], None, true), ("base64", base64(&text[..2]), 2, false));
        assert_eq!(told(&text[..2], Some("utf8"), true), ("utf8", "\u{FFFD}".into(), 2, true));
        assert_eq!(told(b"a\0b", None, false).0, "base64");
        assert_eq!(told(b"a\0b", Some("utf8"), false), ("utf8", "a\0b".into(), 3, false));
        assert_eq!(told(b"abc", Some("base64"), false), ("base64", "YWJj".into(), 3, false));
        assert_eq!(told(b"", None, false), ("utf8", String::new(), 0, false));
    }

    /// Whatever pieces 7-Zip hands over, the same comes out.
    #[test]
    fn a_part_is_a_part() {
        let data = b"one\ntwo\nthree";
        let take = |offset: u64, most: u64, lines: Option<u64>, step: usize| {
            let out = Arc::new(Mutex::new(Vec::new()));
            let keep = out.clone();
            let give = move |bytes: &[u8]| {
                lock(&keep).extend_from_slice(bytes);
                true
            };
            let reader = Reader(Mutex::new(State { skip: offset, room: most, lines, taken: Taken::default(), give: Some(give) }));
            for piece in data.chunks(step) {
                if reader.write(piece).is_err() {
                    break;
                }
            }
            let taken = lock(&reader.0).taken;
            let text = String::from_utf8(lock(&out).clone()).unwrap();
            assert_eq!(taken.length as usize, text.len());
            (text, taken.is_cut)
        };
        for step in [1, 2, 3, 5, 100] {
            assert_eq!(take(0, u64::MAX, None, step), ("one\ntwo\nthree".into(), false));
            assert_eq!(take(0, 13, None, step), ("one\ntwo\nthree".into(), false), "{step}");
            assert_eq!(take(0, 5, None, step), ("one\nt".into(), true), "{step}");
            assert_eq!(take(4, 3, None, step), ("two".into(), true), "{step}");
            assert_eq!(take(8, 100, None, step), ("three".into(), false), "{step}");
            assert_eq!(take(100, 100, None, step), (String::new(), false), "{step}");
            assert_eq!(take(0, u64::MAX, Some(2), step), ("one\ntwo\n".into(), true), "{step}");
            assert_eq!(take(0, u64::MAX, Some(3), step), ("one\ntwo\nthree".into(), false), "{step}");
            assert_eq!(take(0, 6, Some(2), step), ("one\ntw".into(), true), "{step}");
        }
    }
}
