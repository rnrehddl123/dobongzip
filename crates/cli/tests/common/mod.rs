//! Runs the real program and reads what it writes as strictly as anybody could. Whatever a command answers in JSON is compared with what
//! `dz schema` promises, in every test and without asking for it.
#![allow(dead_code)]

#[path = "../../../engine/tests/common/mod.rs"]
mod engine;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub use engine::*;

// ---- JSON ----

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    /// Nothing but one value may be there.
    pub fn parse(text: &str) -> Result<Value, String> {
        let mut parser = Parser { text, at: 0 };
        let value = parser.value()?;
        parser.space();
        if parser.at == text.len() { Ok(value) } else { Err(parser.wrong("something after the end")) }
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        let Value::Map(fields) = self else { panic!("not an object: {self:?}") };
        fields.iter().find(|(own, _)| own == name).map(|(_, value)| value)
    }

    pub fn keys(&self) -> Vec<&str> {
        let Value::Map(fields) = self else { panic!("not an object: {self:?}") };
        fields.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// Also for what is further inside: "error.code".
    #[track_caller]
    pub fn at(&self, path: &str) -> &Value {
        path.split('.').fold(self, |value, name| value.get(name).unwrap_or_else(|| panic!("no {name} ({path}) in {value:?}")))
    }

    #[track_caller]
    pub fn text(&self, path: &str) -> &str {
        match self.at(path) {
            Value::Text(text) => text,
            other => panic!("{path} is {other:?}"),
        }
    }

    #[track_caller]
    pub fn number(&self, path: &str) -> u64 {
        match self.at(path) {
            Value::Number(number) => *number as u64,
            other => panic!("{path} is {other:?}"),
        }
    }

    #[track_caller]
    pub fn flag(&self, path: &str) -> bool {
        match self.at(path) {
            Value::Bool(flag) => *flag,
            other => panic!("{path} is {other:?}"),
        }
    }

    #[track_caller]
    pub fn list(&self, path: &str) -> &[Value] {
        match self.at(path) {
            Value::List(list) => list,
            other => panic!("{path} is {other:?}"),
        }
    }

    #[track_caller]
    pub fn is_null(&self, path: &str) -> bool {
        *self.at(path) == Value::Null
    }

    /// One field of every object in a list.
    #[track_caller]
    pub fn texts(&self, path: &str, name: &str) -> Vec<String> {
        self.list(path).iter().map(|value| value.text(name).to_string()).collect()
    }
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn wrong(&self, what: &str) -> String {
        format!("{what} at {}: {:?}", self.at, self.text.get(self.at..).unwrap_or_default().chars().take(40).collect::<String>())
    }

    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn space(&mut self) {
        self.at += self.rest().len() - self.rest().trim_start_matches([' ', '\t', '\r', '\n']).len();
    }

    fn take(&mut self, what: &str) -> bool {
        let is_there = self.rest().starts_with(what);
        self.at += if is_there { what.len() } else { 0 };
        is_there
    }

    fn value(&mut self) -> Result<Value, String> {
        self.space();
        for (word, value) in [("null", Value::Null), ("true", Value::Bool(true)), ("false", Value::Bool(false))] {
            if self.take(word) {
                return Ok(value);
            }
        }
        match self.rest().chars().next() {
            Some('"') => self.string().map(Value::Text),
            Some('[') => {
                self.at += 1;
                let mut list = Vec::new();
                self.space();
                while !self.take("]") {
                    if !list.is_empty() && !self.take(",") {
                        return Err(self.wrong("no comma"));
                    }
                    list.push(self.value()?);
                    self.space();
                }
                Ok(Value::List(list))
            }
            Some('{') => {
                self.at += 1;
                let mut fields: Vec<(String, Value)> = Vec::new();
                self.space();
                while !self.take("}") {
                    if !fields.is_empty() && !self.take(",") {
                        return Err(self.wrong("no comma"));
                    }
                    self.space();
                    let name = self.string()?;
                    self.space();
                    if !self.take(":") {
                        return Err(self.wrong("no colon"));
                    }
                    if fields.iter().any(|(other, _)| *other == name) {
                        return Err(self.wrong(&format!("{name} is there twice, the second time")));
                    }
                    fields.push((name, self.value()?));
                    self.space();
                }
                Ok(Value::Map(fields))
            }
            _ => {
                let length = self.rest().find(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E')).unwrap_or(self.rest().len());
                let number = self.rest()[..length].parse().map_err(|_| self.wrong("no value"))?;
                self.at += length;
                Ok(Value::Number(number))
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        if !self.take("\"") {
            return Err(self.wrong("no string"));
        }
        let mut out = String::new();
        loop {
            let c = self.rest().chars().next().ok_or_else(|| self.wrong("the string does not end"))?;
            self.at += c.len_utf8();
            match c {
                '"' => return Ok(out),
                '\\' => {
                    let c = self.rest().chars().next().ok_or_else(|| self.wrong("nothing escaped"))?;
                    self.at += c.len_utf8();
                    out.push(match c {
                        '"' | '\\' | '/' => c,
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        'u' => {
                            let code = self.rest().get(..4).and_then(|code| u32::from_str_radix(code, 16).ok()).and_then(char::from_u32);
                            self.at += 4;
                            code.ok_or_else(|| self.wrong("no character"))?
                        }
                        _ => return Err(self.wrong("unknown escape")),
                    });
                }
                c if c < ' ' => return Err(self.wrong("a control character")),
                c => out.push(c),
            }
        }
    }
}

// ---- types ----

/// What a value has to look like, as the schema says it: "integer|null", "[string]", "{name: type, maybe?: type, anything, ...}", and after any
/// of them something in parentheses that is only for people.
#[derive(Debug)]
pub enum Shape {
    Anything,
    Null,
    Bool,
    Integer,
    Number,
    Text,
    Exactly(String),
    List(Box<Shape>),
    /// The names of the fields, whether each of them has to be there, and whether there may be others.
    Map(Vec<(String, bool, Shape)>, bool),
    OneOf(Vec<Shape>),
}

impl Shape {
    pub fn parse(text: &str) -> Result<Shape, String> {
        let mut parser = Parser { text, at: 0 };
        let shape = parser.shape()?;
        if parser.at == text.len() { Ok(shape) } else { Err(parser.wrong("something after the end")) }
    }

    /// What is wrong with a value of this type, if anything is.
    pub fn problem(&self, value: &Value) -> Option<String> {
        let fits = match (self, value) {
            (Shape::Anything, _) | (Shape::Null, Value::Null) | (Shape::Bool, Value::Bool(_)) | (Shape::Number, Value::Number(_)) | (Shape::Text, Value::Text(_)) => true,
            (Shape::Integer, Value::Number(number)) => number.fract() == 0.0,
            (Shape::Exactly(text), Value::Text(own)) => own == text,
            (Shape::OneOf(shapes), value) => shapes.iter().any(|shape| shape.problem(value).is_none()),
            (Shape::List(shape), Value::List(list)) => return list.iter().enumerate().find_map(|(at, value)| Some(format!("[{at}]{}", shape.problem(value)?))),
            (Shape::Map(shapes, is_open), Value::Map(fields)) => {
                let strange = fields.iter().find(|(name, _)| !is_open && !shapes.iter().any(|(known, _, _)| known == name)).map(|(name, _)| format!(".{name} is not in the schema"));
                let wrong = |(name, is_required, shape): &(String, bool, Shape)| match value.get(name) {
                    Some(value) => Some(format!(".{name}{}", shape.problem(value)?)),
                    None => is_required.then(|| format!(".{name} is not there")),
                };
                return strange.or_else(|| shapes.iter().find_map(wrong));
            }
            _ => false,
        };
        (!fits).then(|| format!(" has to be {self:?} and is {value:?}"))
    }
}

impl Parser<'_> {
    fn shape(&mut self) -> Result<Shape, String> {
        let mut shapes = Vec::new();
        loop {
            shapes.push(self.single_shape()?);
            if !self.take("|") {
                break;
            }
        }
        self.space();
        if self.take("(") {
            self.at += self.rest().find(')').ok_or_else(|| self.wrong("this does not end"))? + 1;
        }
        Ok(if shapes.len() == 1 { shapes.remove(0) } else { Shape::OneOf(shapes) })
    }

    fn single_shape(&mut self) -> Result<Shape, String> {
        self.space();
        if self.rest().starts_with('"') {
            return self.string().map(Shape::Exactly);
        }
        if self.take("[") {
            let shape = self.shape()?;
            return if self.take("]") { Ok(Shape::List(Box::new(shape))) } else { Err(self.wrong("the list does not end")) };
        }
        if self.take("{") {
            let (mut fields, mut is_open) = (Vec::new(), false);
            loop {
                self.space();
                if self.take("...") {
                    is_open = true;
                } else {
                    let name = self.word()?;
                    let is_required = !self.take("?");
                    fields.push((name, is_required, if self.take(":") { self.shape()? } else { Shape::Anything }));
                }
                self.space();
                if self.take("}") {
                    return Ok(Shape::Map(fields, is_open));
                }
                if !self.take(",") {
                    return Err(self.wrong("no comma"));
                }
            }
        }
        Ok(match self.word()?.as_str() {
            "null" => Shape::Null,
            "bool" => Shape::Bool,
            "integer" => Shape::Integer,
            "number" => Shape::Number,
            "string" => Shape::Text,
            other => return Err(self.wrong(&format!("no type is called {other}, right before this"))),
        })
    }

    fn word(&mut self) -> Result<String, String> {
        let length = self.rest().find(|c: char| !c.is_ascii_lowercase() && c != '_').unwrap_or(self.rest().len());
        if length == 0 {
            return Err(self.wrong("no name"));
        }
        self.at += length;
        Ok(self.text[self.at - length..self.at].to_string())
    }
}

// ---- the program ----

pub struct Dz {
    command: Command,
    input: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
    line: String,
}

/// The program as it starts for somebody who has never set anything. The messages are in English unless the test says something else.
pub fn command(folder: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dz"));
    command.current_dir(folder).env_remove("DZ_OUTPUT").env_remove("DZ_CODEC_PATH");
    if !args.iter().any(|arg| arg.starts_with("--lang")) {
        command.args(["--lang", "en"]);
    }
    command.args(args);
    command
}

impl Dz {
    pub fn new(folder: &Path, args: &[&str]) -> Dz {
        Dz { command: command(folder, args), input: None }
    }

    pub fn env(mut self, name: &str, value: &str) -> Dz {
        self.command.env(name, value);
        self
    }

    pub fn input(mut self, data: &[u8]) -> Dz {
        self.input = Some(data.to_vec());
        self
    }

    pub fn run(mut self) -> Run {
        let line = format!("{:?}", self.command);
        // Without input, whoever asks for some gets to know that there is none, and does not wait.
        self.command.stdin(if self.input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = self.command.spawn().unwrap();
        if let Some(data) = self.input {
            let _ = child.stdin.take().unwrap().write_all(&data);
        }
        let out = child.wait_with_output().unwrap();
        Run { code: out.status.code().unwrap(), stdout: out.stdout, stderr: String::from_utf8(out.stderr).unwrap(), line }
    }
}

/// In this folder, with these arguments.
pub fn dz(folder: &Path, args: &[&str]) -> Run {
    Dz::new(folder, args).run()
}

/// The same, and the answer.
#[track_caller]
pub fn json(folder: &Path, args: &[&str]) -> Value {
    dz(folder, &[args, &["--json"]].concat()).json()
}

impl Run {
    #[track_caller]
    pub fn expect(self, code: i32) -> Run {
        assert_eq!(self.code, code, "{}\n{}\n{}", self.line, String::from_utf8_lossy(&self.stdout), self.stderr);
        self
    }

    #[track_caller]
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.stdout).unwrap()
    }

    /// The only thing on the standard output, and nothing at all anywhere else.
    #[track_caller]
    pub fn json(&self) -> Value {
        let text = self.text();
        assert!(text.ends_with('\n') && text.lines().count() == 1, "{}\n{text}", self.line);
        assert_eq!(self.stderr, "", "{}", self.line);
        let value = Value::parse(text).unwrap_or_else(|e| panic!("{}\n{e}\n{text}", self.line));
        self.check(&value);
        value
    }

    /// All events, and the result at the end.
    #[track_caller]
    pub fn events(&self) -> (Vec<Value>, Value) {
        assert_eq!(self.stderr, "", "{}", self.line);
        let mut lines: Vec<Value> = self.text().lines().map(|line| Value::parse(line).unwrap_or_else(|e| panic!("{}\n{e}\n{line}", self.line))).collect();
        let summary = lines.pop().unwrap();
        assert_eq!(summary.text("event"), "summary", "{}", self.line);
        self.check(&summary);
        if let Value::Text(command) = summary.at("command") {
            for event in &lines {
                let Value::Map(mut fields) = event.clone() else { unreachable!() };
                fields.retain(|(name, _)| name != "event");
                let name = event.text("event");
                assert!(about(command).at("events").get(name).is_some(), "{} writes {event:?}, which is not in the schema", self.line);
                self.check_type(command, "events", name, &Value::Map(fields));
            }
        }
        (lines, summary)
    }

    /// The exit code, the answer and the schema have to say the same.
    #[track_caller]
    fn check(&self, value: &Value) {
        assert_eq!(value.flag("ok"), self.code == 0, "{}\n{value:?}", self.line);
        assert_eq!(value.get("error").is_some(), self.code != 0, "{}\n{value:?}", self.line);
        if self.code != 0 {
            let error = value.at("error");
            assert_eq!(error.number("exit_code") as i32, self.code, "{}\n{value:?}", self.line);
            let code = error.text("code");
            let known = schema().list("error_codes").iter().find(|known| known.text("code") == code).unwrap_or_else(|| panic!("{code} is not in the schema"));
            assert_eq!((known.number("exit_code") as i32, known.flag("retryable")), (self.code, error.flag("retryable")), "{code}");
            assert!(!error.text("message").is_empty() && error.get("hint").is_some(), "{value:?}");
            if let Value::Text(command) = value.at("command") {
                assert!(about(command).list("error_codes").contains(&Value::Text(code.into())), "{command} can end with {code}, which is not in its schema");
            }
        }
        if let Some(warnings) = value.get("warnings") {
            assert_eq!(Shape::parse("[string]").unwrap().problem(warnings), None, "{}", self.line);
        }
        let Value::Text(command) = value.at("command") else { return };
        // The help of any command is a part of the schema.
        let is_schema = value.get("commands").is_some();
        if !is_schema && value.get("version").is_some() {
            return;
        }
        let command = if is_schema { "schema" } else { command };
        let known = documented(command, "result");
        let fields = value.keys().into_iter().filter(|name| !["event", "ok", "command", "error", "warnings"].contains(name));
        let (fitting, strange): (Vec<&str>, Vec<&str>) = fields.partition(|name| known.contains(name));
        // That one has more to say than it says about itself.
        assert!(strange.is_empty() || is_schema, "{command} has these fields that are not in the schema: {strange:?}");
        fitting.iter().for_each(|name| self.check_type(command, "result", name, value.at(name)));
    }

    /// Whether a value is what the schema says about it.
    #[track_caller]
    fn check_type(&self, command: &str, what: &str, name: &str, value: &Value) {
        if let Some(problem) = shape(command, what, name).problem(value) {
            panic!("{}\n{command} promises something else about {name}{problem}", self.line);
        }
    }
}

/// What the program says about itself.
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let out = command(&std::env::temp_dir(), &["schema", "--json"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        Value::parse(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
    })
}

#[track_caller]
pub fn about(command: &str) -> &'static Value {
    schema().list("commands").iter().find(|known| known.text("name") == command).unwrap_or_else(|| panic!("{command} is not in the schema"))
}

fn documented(command: &str, what: &str) -> BTreeSet<&'static str> {
    about(command).at(what).keys().into_iter().collect()
}

/// The type of a field of a "result", or of one of the "events".
#[track_caller]
pub fn shape(command: &str, what: &str, name: &str) -> Shape {
    let Some(Value::Text(text)) = about(command).at(what).get(name) else { panic!("{command} says nothing about {name}") };
    Shape::parse(text).unwrap_or_else(|e| panic!("{command} {name}: {e}"))
}

// ---- archives ----

pub fn sample(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).with_file_name("engine").join("tests").join("data").join(name)
}

pub fn copy_sample(dir: &TempDir, from: &str, to: &str) {
    std::fs::copy(sample(from), dir.path(to)).unwrap();
}

/// "src/a.txt", "src/docs/b.txt", "src/docs/c.bin", and an empty folder.
pub fn write_source(dir: &TempDir) {
    dir.write("src/a.txt", "one\ntwo\nthree\n");
    dir.write("src/docs/b.txt", "도봉산에 오르자\n".repeat(200));
    dir.write("src/docs/c.bin", (0..=255).collect::<Vec<u8>>());
    std::fs::create_dir_all(dir.path("src/empty")).unwrap();
}

/// Every file with what is in it, to see whether anything has changed at all.
pub fn everything(dir: &TempDir) -> Vec<(String, Vec<u8>)> {
    dir.files().into_iter().map(|name| (name.clone(), std::fs::read(dir.path(&name)).unwrap())).collect()
}

/// A single ZIP in two volumes: "a.z01" and "a.zip". There is "1.txt" in the first one, and "2.txt" and the list in the other.
pub fn spanned_zip() -> [Vec<u8>; 2] {
    let mut zip = RawZip::default().file("1.txt", "first").file("2.txt", "second").build();
    let cut = 30 + 5 + 5;
    let list = cut + 30 + 5 + 6;
    let (other, end) = (list + 46 + 5, list + 2 * (46 + 5));
    // Where the files and the list are, by the number of the volume and the place in it.
    for (at, number) in [(list + 42, 4u8), (other + 34, 1), (other + 42, 0), (end + 4, 1), (end + 6, 1), (end + 16, (list - cut) as u8)] {
        zip[at] = number;
    }
    [[b"PK\x07\x08", &zip[..cut]].concat(), zip[cut..].to_vec()]
}

/// The same as an archive, made by the program itself.
#[track_caller]
pub fn pack(dir: &TempDir, name: &str, more: &[&str]) {
    write_source(dir);
    dz(&dir.0, &[&["create", name, "src"], more].concat()).expect(0);
}
