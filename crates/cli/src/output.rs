//! Everything that is written. Only results go to the standard output, in exactly one of three forms, and whatever else there is to say goes to
//! the standard error stream.

use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dz_engine::extract::Progress;
use dz_engine::lang::tr;
use dz_engine::streams::lock;

use crate::failure::{self, Failure};
use crate::fields;
use crate::json::{Fields, Json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// For people.
    Text,
    /// One object at the end.
    Json,
    /// An object on every line, the last of which is the result.
    Ndjson,
}

impl Mode {
    pub const NAMES: [&str; 3] = ["text", "json", "ndjson"];

    pub fn named(name: &str) -> Option<Mode> {
        let at = Mode::NAMES.iter().position(|known| known.eq_ignore_ascii_case(name.trim()))?;
        Some([Mode::Text, Mode::Json, Mode::Ndjson][at])
    }
}

/// What a command has found out.
#[derive(Debug, Default)]
pub struct Reply {
    pub fields: Fields,
    /// It did something, or at least knows something, but not everything went well.
    pub failure: Option<Failure>,
}

impl From<Fields> for Reply {
    fn from(fields: Fields) -> Reply {
        Reply { fields, failure: None }
    }
}

pub struct Output {
    pub mode: Mode,
    quiet: bool,
    command: Option<&'static str>,
    stdout: Mutex<BufWriter<Stdout>>,
    /// Why nobody gets to see anything any more.
    broken: Mutex<Option<io::Error>>,
    warnings: Mutex<Vec<String>>,
}

impl Output {
    pub fn new(mode: Mode, quiet: bool, command: Option<&'static str>) -> Output {
        Output { mode, quiet, command, stdout: Mutex::new(BufWriter::with_capacity(64 << 10, io::stdout())), broken: Mutex::default(), warnings: Mutex::default() }
    }

    pub fn is_text(&self) -> bool {
        self.mode == Mode::Text
    }

    /// Writes to the standard output. False if that does not work any more, and then there is no point in going on.
    pub fn put(&self, data: &[u8]) -> bool {
        self.attempt(|stdout| stdout.write_all(data))
    }

    pub fn flush(&self) -> bool {
        self.attempt(|stdout| stdout.flush())
    }

    /// Remembers a write error from a caller that wrote to stdout directly.
    pub fn record_io_error(&self, error: io::Error) {
        let mut broken = lock(&self.broken);
        if broken.is_none() {
            *broken = Some(error);
        }
    }

    fn attempt(&self, work: impl FnOnce(&mut BufWriter<Stdout>) -> io::Result<()>) -> bool {
        let mut stdout = lock(&self.stdout);
        let mut broken = lock(&self.broken);
        if broken.is_none() {
            *broken = work(&mut stdout).err();
        }
        broken.is_none()
    }

    /// A line for people. In the other modes, nothing happens.
    pub fn line(&self, text: &str) -> bool {
        !self.is_text() || self.put(format!("{text}\n").as_bytes())
    }

    /// The same about something that was done. It can be seen from the exit code as well.
    pub fn done(&self, text: &str) {
        if !self.quiet {
            self.line(text);
        }
    }

    /// Something on the side. Programs have their own ways to find out about it.
    pub fn note(&self, text: &str) {
        if self.is_text() && !self.quiet {
            eprintln!("dz: {text}");
        }
    }

    /// Something that did not keep anybody from going on.
    pub fn warn(&self, text: impl Into<String>) {
        let text = text.into();
        self.note(&text);
        lock(&self.warnings).push(text);
    }

    /// Something that has just happened, for those who read along.
    pub fn event(&self, name: &str, mut fields: Fields) -> bool {
        if self.mode != Mode::Ndjson {
            return true;
        }
        fields.insert(0, ("event", name.into()));
        self.put(format!("{}\n", Json::Map(fields)).as_bytes())
    }

    /// Does something that takes a while and tells about it meanwhile.
    pub fn watch<T>(&self, phase: &'static str, progress: &Arc<Progress>, work: impl FnOnce() -> T) -> T {
        const PAUSE: Duration = Duration::from_millis(500);
        let on_screen = self.is_text() && !self.quiet && io::stderr().is_terminal();
        let in_events = self.mode == Mode::Ndjson && !self.quiet;
        if !on_screen && !in_events {
            return work();
        }
        let tell = || {
            if in_events {
                self.event("progress", numbers(phase, progress));
                self.flush();
            } else {
                let name = crate::json::printable(&lock(&progress.current));
                // Short enough to stay on one line.
                let name: String = name.chars().take(40).collect();
                eprint!("\r{:>3.0}% {name:<40}", progress.fraction() * 100.0);
            }
        };
        let result = std::thread::scope(|scope| {
            let (working, is_over) = channel::<()>();
            scope.spawn(move || while is_over.recv_timeout(PAUSE) == Err(RecvTimeoutError::Timeout) { tell() });
            // Also if it panics, because this goes away then.
            let _working = working;
            work()
        });
        if in_events {
            // At least one, so that nobody has to wonder whether there are any.
            self.event("progress", numbers(phase, progress));
            self.flush();
        } else {
            eprint!("\r{:<46}\r", "");
        }
        result
    }

    /// The last thing that is written. Returns the exit code.
    pub fn finish(&self, result: Result<Reply, Failure>) -> i32 {
        let Reply { mut fields, failure } = result.unwrap_or_else(|failure| Reply { fields: Vec::new(), failure: Some(failure) });
        if self.is_text() {
            self.flush();
            if let Some(failure) = &failure {
                eprintln!("dz: {} [{}]", failure.message, failure.code.name);
                if let Some(hint) = &failure.hint {
                    eprintln!("dz: {}: {hint}", tr("도움말", "hint"));
                }
            }
        } else {
            let mut envelope = fields! { "ok" => failure.is_none(), "command" => self.command };
            if self.mode == Mode::Ndjson {
                envelope.insert(0, ("event", "summary".into()));
            }
            envelope.append(&mut fields);
            let warnings = std::mem::take(&mut *lock(&self.warnings));
            if !warnings.is_empty() {
                envelope.push(("warnings", warnings.into_iter().map(Json::from).collect::<Vec<_>>().into()));
            }
            if let Some(failure) = &failure {
                envelope.push(("error", failure.json()));
            }
            self.put(format!("{}\n", Json::Map(envelope)).as_bytes());
            self.flush();
        }
        let code = failure.map_or(0, |failure| failure.code.exit);
        match &*lock(&self.broken) {
            // Whoever reads this has seen enough, as with "dz list a.zip | select -First 3".
            Some(e) if e.kind() != io::ErrorKind::BrokenPipe && code == 0 => {
                let code = if matches!(e.raw_os_error(), Some(39 | 112)) { failure::NO_SPACE } else { failure::OPERATION_FAILED };
                let hint = if e.kind() == io::ErrorKind::InvalidData { tr(" 터미널에는 글자만 쓸 수 있습니다. 파일로 보내거나 --json을 쓰세요.", " A terminal only takes text. Redirect this to a file, or use --json.") } else { "" };
                eprintln!("dz: {}: {e}{hint} [{}]", tr("결과를 쓰지 못했습니다", "Could not write the result"), code.name);
                code.exit
            }
            _ => code,
        }
    }
}

fn numbers(phase: &'static str, progress: &Progress) -> Fields {
    let number = |number: &std::sync::atomic::AtomicU64| number.load(Ordering::Relaxed);
    fields! {
        "phase" => phase,
        "fraction" => progress.fraction(),
        "bytes_done" => number(&progress.done),
        "bytes_total" => number(&progress.total),
        "files_done" => number(&progress.files_done),
        "files_total" => number(&progress.files_total),
        "current" => lock(&progress.current).as_str(),
    }
}
