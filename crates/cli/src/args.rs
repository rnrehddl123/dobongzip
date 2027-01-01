//! Reads the command line by the table in `spec.rs`. Every value is checked here, so that no command begins with something that it cannot use.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use dz_engine::lang::tr;
use dz_engine::{trf, zipnames};

use crate::failure::Failure;
use crate::output::Mode;
use crate::spec::{Command, Flag, Kind, COMMANDS, GLOBAL};

#[derive(Debug, Default)]
pub struct Args {
    pub command: Option<&'static Command>,
    places: Vec<OsString>,
    values: Vec<(&'static Flag, OsString)>,
}

impl Args {
    pub fn has(&self, name: &str) -> bool {
        self.values.iter().any(|(flag, _)| flag.name == name)
    }

    /// Everything that was given for this flag, in this order.
    pub fn all(&self, name: &str) -> impl Iterator<Item = String> + use<'_> {
        let name = name.to_string();
        self.values.iter().filter(move |(flag, _)| flag.name == name).map(|(_, value)| value.to_string_lossy().into_owned())
    }

    /// Only what was really given.
    pub fn given(&self, name: &str) -> Option<&OsStr> {
        self.values.iter().rev().find(|(flag, _)| flag.name == name).map(|(_, value)| value.as_os_str())
    }

    /// The same, or what the table says if it was not.
    pub fn text(&self, name: &str) -> Option<String> {
        let usual = || self.command?.flags().find(|flag| flag.name == name)?.default.map(str::to_string);
        self.given(name).map(|value| value.to_string_lossy().into_owned()).or_else(usual)
    }

    pub fn path(&self, name: &str) -> Option<PathBuf> {
        self.given(name).map(PathBuf::from).or_else(|| self.text(name).map(PathBuf::from))
    }

    /// Also for sizes. Without a value and a default, it is `None`.
    pub fn number(&self, name: &str) -> Option<u64> {
        parse_size(&self.text(name)?)
    }

    pub fn code_page(&self) -> Option<u32> {
        parse_code_page(&self.text("--codepage")?)
    }

    /// The one at this position. There is always one, because that has been checked.
    pub fn place(&self, at: usize) -> String {
        self.place_path(at).to_string_lossy().into_owned()
    }

    pub fn place_path(&self, at: usize) -> &Path {
        Path::new(self.places.get(at).map_or(OsStr::new(""), OsString::as_os_str))
    }

    pub fn places_from(&self, at: usize) -> impl Iterator<Item = &Path> {
        self.places.iter().skip(at).map(Path::new)
    }

    /// What was asked for, if anything was.
    pub fn mode(&self) -> Option<Mode> {
        self.values.iter().rev().find_map(|(flag, _)| Mode::named(flag.name.trim_start_matches('-')))
    }

    /// Two flags that contradict each other.
    pub fn forbid_both(&self, one: &str, other: &str) -> Result<(), Failure> {
        if self.has(one) && self.has(other) {
            return Err(Failure::usage(trf!("{one}와 {other}는 함께 쓸 수 없습니다.", "{one} and {other} cannot be used together.")));
        }
        Ok(())
    }
}

/// How the arguments could be meant, for telling somebody that they are wrong: in which way, in which language, and about which command.
pub fn guess(words: &[OsString]) -> (Option<Mode>, Option<String>, Option<&'static Command>) {
    let (mut mode, mut lang, mut command) = (None, None, None::<&'static Command>);
    let mut words = words.iter().map(|word| word.to_string_lossy());
    let mut only_places = false;
    while let Some(word) = words.next() {
        if only_places || !word.starts_with('-') {
            command = command.or_else(|| Command::named(&word));
            continue;
        }
        match word.as_ref() {
            "--" => only_places = true,
            "--json" => mode = Some(Mode::Json),
            "--ndjson" => mode = Some(Mode::Ndjson),
            "--text" => mode = Some(Mode::Text),
            "--lang" => lang = words.next().map(String::from),
            word => match word.strip_prefix("--lang=") {
                Some(value) => lang = Some(value.to_string()),
                // Whatever comes next is the value, even if it looks like a flag.
                None if takes_value(command, word) => drop(words.next()),
                None => {}
            },
        }
    }
    (mode, lang, command)
}

/// Whether the next word belongs to this flag. If the command does not have it, the flag of another one may have been meant.
fn takes_value(command: Option<&'static Command>, name: &str) -> bool {
    let is_it = |flag: &&Flag| flag.name == name || flag.short == Some(name);
    let own = command.iter().flat_map(|command| command.flags()).chain(GLOBAL).find(is_it);
    own.or_else(|| COMMANDS.iter().flat_map(|command| command.flags()).filter(is_it).find(|flag| flag.kind != Kind::Switch)).is_some_and(|flag| flag.kind != Kind::Switch)
}

pub fn parse(words: &[OsString]) -> Result<Args, Failure> {
    let mut args = Args::default();
    let mut words = words.iter();
    let mut only_places = false;
    while let Some(word) = words.next() {
        let text = word.to_string_lossy();
        if only_places || !text.starts_with('-') || text == "-" {
            match args.command {
                None => args.command = Some(Command::named(&text).ok_or_else(|| no_command(&text))?),
                Some(command) => {
                    if command.places.last().is_none_or(|last| !last.repeats) && args.places.len() >= command.places.len() {
                        return Err(wrong(command, trf!("남는 인자입니다: {text}", "There is one argument too many: {text}")));
                    }
                    args.places.push(word.clone());
                }
            }
            continue;
        }
        if text == "--" {
            only_places = true;
            continue;
        }
        let (name, inline) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (text.as_ref(), None),
        };
        let flag = args.command.iter().flat_map(|command| command.flags()).chain(GLOBAL).find(|flag| flag.name == name || flag.short == Some(name));
        let flag = flag.ok_or_else(|| no_flag(args.command, name))?;
        if flag.kind == Kind::Switch {
            if inline.is_some() {
                return Err(Failure::usage(trf!("{name}에는 값을 줄 수 없습니다.", "{name} does not take a value.")));
            }
            args.values.push((flag, OsString::new()));
            continue;
        }
        let value = match inline {
            // Otherwise it would be another path than the one that was meant.
            Some(_) if word.to_str().is_none() => return Err(Failure::usage(trf!("{name}의 값을 읽을 수 없습니다. 띄어 써 보세요.", "The value of {name} cannot be read. Put a space in front of it."))),
            Some(value) => value.into(),
            None => words.next().cloned().ok_or_else(|| Failure::usage(trf!("{name}에 값이 없습니다.", "{name} needs a value.")))?,
        };
        if !flag.repeats && args.has(flag.name) {
            return Err(Failure::usage(trf!("{name}를 두 번 쓸 수 없습니다.", "{name} can only be given once.")));
        }
        check(flag, &value)?;
        args.values.push((flag, value));
    }
    let wants_help = args.has("--help") || args.has("--version");
    match args.command {
        None if !wants_help => Err(Failure::usage(tr("명령이 없습니다.", "There is no command.")).hint(tr("dz --help로 명령을 볼 수 있습니다.", "Run dz --help to see all commands."))),
        Some(command) if !wants_help => {
            let missing = command.places.iter().enumerate().find(|(at, place)| place.is_required && args.places.get(*at).is_none_or(|word| word.is_empty()));
            match missing {
                Some((_, place)) => Err(wrong(command, trf!("<{}>가 없습니다: {}", "<{}> is missing: {}", place.name, place.about.get()))),
                None => Ok(args),
            }
        }
        _ => Ok(args),
    }
}

fn wrong(command: &Command, message: String) -> Failure {
    let usage = crate::schema::usage(command);
    Failure::usage(message).hint(trf!("사용법: {usage}", "Usage: {usage}"))
}

pub fn no_command(name: &str) -> Failure {
    let similar = closest(name, COMMANDS.iter().map(|command| command.name));
    let hint = similar.map_or_else(|| tr("dz --help로 명령을 볼 수 있습니다.", "Run dz --help to see all commands.").into(), |similar| trf!("혹시 {similar} 인가요?", "Did you mean {similar}?"));
    Failure::usage(trf!("모르는 명령입니다: {name}", "Unknown command: {name}")).hint(hint)
}

fn no_flag(command: Option<&'static Command>, name: &str) -> Failure {
    let similar = closest(name, command.iter().flat_map(|command| command.flags()).chain(GLOBAL).map(|flag| flag.name));
    let owner = command.map_or("dz".to_string(), |command| format!("dz {}", command.name));
    let hint = match similar {
        Some(similar) => trf!("혹시 {similar} 인가요?", "Did you mean {similar}?"),
        None if command.is_none() => tr("명령의 옵션은 명령 뒤에 씁니다.", "The flags of a command come after the command.").into(),
        None => trf!("{owner} --help로 옵션을 볼 수 있습니다.", "Run {owner} --help to see all flags."),
    };
    Failure::usage(trf!("{owner}에 없는 옵션입니다: {name}", "{owner} has no such flag: {name}")).hint(hint)
}

/// The one that looks most like a name that does not exist.
fn closest(name: &str, known: impl Iterator<Item = &'static str>) -> Option<&'static str> {
    let near = known.map(|other| (distance(name, other), other)).min()?;
    (near.0 <= 2.max(name.len() / 3) && near.0 < name.len()).then_some(near.1)
}

/// How many letters have to be changed, added or left out to make one of the other.
fn distance(one: &str, other: &str) -> usize {
    let other: Vec<char> = other.chars().collect();
    let mut row: Vec<usize> = (0..=other.len()).collect();
    for (i, a) in one.chars().enumerate() {
        let mut before = std::mem::replace(&mut row[0], i + 1);
        for (j, b) in other.iter().enumerate() {
            let changed = before + (a != *b) as usize;
            before = row[j + 1];
            row[j + 1] = changed.min(before + 1).min(row[j] + 1);
        }
    }
    row[other.len()]
}

fn check(flag: &Flag, value: &OsStr) -> Result<(), Failure> {
    let text = value.to_string_lossy();
    let name = flag.name;
    let wrong = |expected: String| Err(Failure::usage(trf!("{name}의 값이 잘못되었습니다: {text}", "Wrong value for {name}: {text}")).hint(expected));
    match flag.kind {
        Kind::Number if !is_number(&text) => wrong(tr("0 이상의 정수를 주세요.", "It takes a whole number.").into()),
        Kind::Size if parse_size(&text).is_none() => wrong(tr("바이트 수나 64K, 100MiB, 1G 같은 크기를 주세요.", "It takes a number of bytes, or a size such as 64K, 100MiB or 1G.").into()),
        Kind::CodePage if parse_code_page(&text).is_none() => wrong(tr("949, 932, 936, 950, 437, 65001 같은 번호나 cp949, sjis, gbk, big5, utf8을 주세요.", "It takes a number such as 949, 932, 936, 950, 437 or 65001, or cp949, sjis, gbk, big5 or utf8.").into()),
        Kind::Choice(choices) if !choices.contains(&text.as_ref()) => {
            let choices = choices.join(", ");
            wrong(trf!("다음 가운데 하나입니다: {choices}", "It is one of these: {choices}"))
        }
        // That is what becomes of a variable that is not set.
        Kind::Text | Kind::Path if text.is_empty() => wrong(tr("값이 비어 있습니다.", "The value is empty.").into()),
        _ => Ok(()),
    }
}

/// Only digits, as [`parse_size`] reads them. The standard library would take "+2" as well.
fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) && text.parse::<u64>().is_ok()
}

/// "1048576", "64K", "10MB", "100MiB", "1g". As everywhere else in this program, a unit is 1024 times the one before it.
pub fn parse_size(text: &str) -> Option<u64> {
    let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let unit = unit.trim().to_ascii_uppercase();
    let shift = match unit.strip_suffix("IB").or_else(|| unit.strip_suffix('B')).unwrap_or(&unit) {
        "" if !unit.ends_with("IB") => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(1 << shift)
}

fn parse_code_page(text: &str) -> Option<u32> {
    let name = text.to_ascii_lowercase().replace(['-', '_'], "");
    let page = match name.as_str() {
        "utf8" => zipnames::UTF8,
        "euckr" | "uhc" | "korean" => zipnames::KOREAN,
        "sjis" | "shiftjis" | "japanese" => zipnames::JAPANESE,
        "gbk" | "gb2312" => zipnames::CHINESE_SIMPLIFIED,
        "big5" => zipnames::CHINESE_TRADITIONAL,
        other => other.strip_prefix("cp").unwrap_or(other).parse().ok()?,
    };
    // Windows does not know every number.
    (page > 0 && zipnames::decode(page, b"a").is_some()).then_some(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure;

    fn parse_line(line: &str) -> Result<Args, Failure> {
        parse(&line.split(' ').map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn flags_are_found_wherever_they_are() {
        let args = parse_line("--json list a.zip --limit=5 --glob *.rs --glob --odd -q --offset 7").unwrap();
        assert_eq!((args.command.unwrap().name, args.place(0).as_str(), args.mode()), ("list", "a.zip", Some(Mode::Json)));
        assert_eq!((args.number("--limit"), args.number("--offset"), args.has("--quiet"), args.has("--reverse")), (Some(5), Some(7), true, false));
        // Whatever follows a flag is its value, however that looks.
        assert_eq!(args.all("--glob").collect::<Vec<_>>(), ["*.rs", "--odd"]);
        let args = parse_line("list --ndjson --json --text -- -a.zip").unwrap();
        assert_eq!((args.place(0).as_str(), args.mode(), args.number("--limit")), ("-a.zip", Some(Mode::Text), Some(200)));
        assert_eq!(args.given("--limit"), None);
        let args = parse_line("create a.zip b c d -q").unwrap();
        assert_eq!(args.places_from(1).count(), 3);
    }

    #[test]
    fn whatever_is_wrong_is_said() {
        for (line, part) in [
            ("lst a.zip", "list"), ("list a.zip --limt 5", "--limit"), ("list a.zip --limit x", "--limit"), ("list a.zip --limit", "--limit"), ("list a.zip --limit -1", "--limit"),
            ("list a.zip --sort color", "modified"), ("list", "<archive>"), ("list a.zip b.zip", "b.zip"), ("create a.zip", "<inputs>"), ("list a.zip --json=1", "--json"),
            ("list a.zip --limit 1 --limit 2", "--limit"), ("extract a.zip -o", "-o"), ("create a.zip b --split 10X", "--split"), ("info a.zip --codepage 99999", "--codepage"), ("-q", "--help"),
            ("--limit 5 list a.zip", "--limit"), ("list a.zip --limit +2", "--limit"), ("list a.zip --offset=+100", "--offset"), ("search . a --max-archives +1", "--max-archives"), ("list a.zip --limit 99999999999999999999", "--limit"),
        ] {
            let failure = parse_line(line).unwrap_err();
            assert_eq!(failure.code, failure::USAGE, "{line}");
            assert!(format!("{} {}", failure.message, failure.hint.unwrap_or_default()).contains(part), "{line}: {}", failure.message);
        }
        // Nobody has to be complete who only wants to know how it goes.
        assert!(parse_line("extract --help").is_ok() && parse_line("--version").is_ok());
    }

    #[test]
    fn sizes_and_code_pages_have_many_names() {
        for (text, expected) in [
            ("0", Some(0)), ("1048576", Some(1 << 20)), ("64K", Some(64 << 10)), ("10MB", Some(10 << 20)), ("100MiB", Some(100 << 20)), ("1g", Some(1 << 30)), ("2T", Some(2 << 40)), ("5B", Some(5)),
            ("", None), ("K", None), ("1.5G", None), ("-1", None), ("1X", None), ("5iB", None), ("99999999999G", None),
        ] {
            assert_eq!(parse_size(text), expected, "{text}");
        }
        for (text, expected) in [("949", Some(949)), ("CP949", Some(949)), ("euc-kr", Some(949)), ("Shift_JIS", Some(932)), ("utf-8", Some(65001)), ("0", None), ("99999", None), ("latin", None)] {
            assert_eq!(parse_code_page(text), expected, "{text}");
        }
    }

    #[test]
    fn a_wrong_line_still_tells_how_to_answer() {
        let words: Vec<OsString> = ["extract", "--nope", "--ndjson", "--lang=en", "--", "--json"].map(OsString::from).into();
        let (mode, lang, command) = guess(&words);
        assert_eq!((mode, lang.as_deref(), command.unwrap().name), (Some(Mode::Ndjson), Some("en"), "extract"));
    }

    #[test]
    fn a_value_says_nothing_about_how_to_answer() {
        for (line, mode, lang, command) in [
            ("--json list . --glob --text --limit invalid", Some(Mode::Json), None, Some("list")), ("--json -- list .", Some(Mode::Json), None, Some("list")),
            ("info a.zip --password --lang=ko --lang en", None, Some("en"), Some("info")), ("info a.zip --password=--json --nope", None, None, Some("info")),
            // This one has a value with one command and none with another.
            ("search . a --glob --json", Some(Mode::Json), None, Some("search")), ("list a --glob --json", None, None, Some("list")),
            ("extract a.zip -o --json -q", None, None, Some("extract")), ("--codec list --json info", Some(Mode::Json), None, Some("info")),
            // Nobody knows the command yet, or it has no such flag.
            ("--password --json list", None, None, Some("list")), ("test a.zip --limit --json --text", Some(Mode::Text), None, Some("test")), ("lst --nope --json", Some(Mode::Json), None, None),
            ("list a.zip --limit", None, None, Some("list")), ("-- --json", None, None, None),
        ] {
            let words: Vec<OsString> = line.split(' ').map(OsString::from).collect();
            let (own_mode, own_lang, own_command) = guess(&words);
            assert_eq!((own_mode, own_lang.as_deref(), own_command.map(|command| command.name)), (mode, lang, command), "{line}");
        }
    }
}
