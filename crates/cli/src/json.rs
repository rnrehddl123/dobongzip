//! Writes JSON. Nothing in here ever reads any.

use std::fmt::{self, Write};
use std::path::{Path, PathBuf};

/// In the order in which they are written.
pub type Fields = Vec<(&'static str, Json)>;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(u64),
    /// A share of something. Four digits behind the point are enough for that.
    Ratio(f64),
    Text(String),
    List(Vec<Json>),
    Map(Fields),
}

/// `fields! { "name" => value, ... }`
#[macro_export]
macro_rules! fields {
    ($($name:literal => $value:expr),* $(,)?) => { vec![$(($name, $crate::json::Json::from($value))),*] };
}

impl Json {
    /// Spread over several lines, for people.
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        let _ = self.spread(&mut out, 0);
        out
    }

    fn spread(&self, out: &mut String, depth: usize) -> fmt::Result {
        match self {
            // What is short enough stays on one line.
            Json::List(list) if list.iter().any(|value| matches!(value, Json::Map(_) | Json::List(_))) => {
                out.push_str("[\n");
                for (at, value) in list.iter().enumerate() {
                    indent(out, depth + 1);
                    value.spread(out, depth + 1)?;
                    out.push_str(if at + 1 < list.len() { ",\n" } else { "\n" });
                }
                indent(out, depth);
                out.push(']');
                Ok(())
            }
            Json::Map(fields) if !fields.is_empty() => {
                out.push_str("{\n");
                for (at, (name, value)) in fields.iter().enumerate() {
                    indent(out, depth + 1);
                    write!(out, "\"{name}\": ")?;
                    value.spread(out, depth + 1)?;
                    out.push_str(if at + 1 < fields.len() { ",\n" } else { "\n" });
                }
                indent(out, depth);
                out.push('}');
                Ok(())
            }
            other => write!(out, "{other}"),
        }
    }
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

impl fmt::Display for Json {
    /// Everything on one line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Json::Null => f.write_str("null"),
            Json::Bool(is_so) => write!(f, "{is_so}"),
            Json::Number(number) => write!(f, "{number}"),
            Json::Ratio(ratio) if ratio.is_finite() => write!(f, "{}", (ratio * 10_000.0).round() / 10_000.0),
            Json::Ratio(_) => f.write_str("null"),
            Json::Text(text) => write_text(f, text),
            Json::List(list) => {
                f.write_char('[')?;
                for (at, value) in list.iter().enumerate() {
                    write!(f, "{}{value}", if at > 0 { "," } else { "" })?;
                }
                f.write_char(']')
            }
            Json::Map(fields) => {
                f.write_char('{')?;
                for (at, (name, value)) in fields.iter().enumerate() {
                    write!(f, "{}\"{name}\":{value}", if at > 0 { "," } else { "" })?;
                }
                f.write_char('}')
            }
        }
    }
}

fn write_text(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    f.write_char('"')?;
    let mut start = 0;
    for (at, c) in text.char_indices() {
        let escaped = match c {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            // JSON would allow most of these, but some programs take them for the end of a line, and then an event is cut in two.
            c if is_unseen(c) => None,
            _ => continue,
        };
        if start < at {
            f.write_str(&text[start..at])?;
        }
        match escaped {
            Some(escaped) => f.write_str(escaped)?,
            None => write!(f, "\\u{:04x}", c as u32)?,
        }
        start = at + c.len_utf8();
    }
    if start < text.len() {
        f.write_str(&text[start..])?;
    }
    f.write_char('"')
}

/// Characters that a terminal obeys instead of showing them, or that turn around how others are shown. What an archive calls its files can be
/// full of them.
pub fn is_unseen(c: char) -> bool {
    c.is_control() || matches!(c, '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A name from an archive as it can be written to a terminal.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unseen(c) {
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        } else {
            out.push(c);
        }
    }
    out
}

impl From<bool> for Json {
    fn from(value: bool) -> Json {
        Json::Bool(value)
    }
}

impl From<u64> for Json {
    fn from(value: u64) -> Json {
        Json::Number(value)
    }
}

impl From<u32> for Json {
    fn from(value: u32) -> Json {
        Json::Number(value as u64)
    }
}

impl From<usize> for Json {
    fn from(value: usize) -> Json {
        Json::Number(value as u64)
    }
}

impl From<f64> for Json {
    fn from(value: f64) -> Json {
        Json::Ratio(value)
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Json {
        Json::Text(value.into())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Json {
        Json::Text(value)
    }
}

impl From<&Path> for Json {
    fn from(value: &Path) -> Json {
        Json::Text(value.to_string_lossy().into_owned())
    }
}

impl From<&PathBuf> for Json {
    fn from(value: &PathBuf) -> Json {
        Json::from(value.as_path())
    }
}

impl From<Fields> for Json {
    fn from(value: Fields) -> Json {
        Json::Map(value)
    }
}

impl From<Vec<Json>> for Json {
    fn from(value: Vec<Json>) -> Json {
        Json::List(value)
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Json {
        value.map_or(Json::Null, Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_written_on_one_line() {
        let json = Json::from(fields! {
            "text" => "a\"b\\c\n\u{1b}[31m\u{2028}\u{202e}도봉\u{7f}",
            "none" => Json::Null,
            "list" => vec![Json::from(1u32), Json::from(true), Json::from(0.123456), Json::from(f64::NAN), Json::from(1.0)],
            "map" => Json::Map(Vec::new()),
        });
        let expected = r#"{"text":"a\"b\\c\n\u001b[31m\u2028\u202e도봉\u007f","none":null,"list":[1,true,0.1235,null,1],"map":{}}"#;
        assert_eq!(json.to_string(), expected);
        assert_eq!(Json::from(u64::MAX).to_string(), "18446744073709551615");
    }

    #[test]
    fn people_get_several_lines() {
        let json = Json::from(fields! { "a" => vec![Json::from(1u32), Json::from(2u32)], "b" => vec![Json::from(fields! { "c" => "d" })] });
        assert_eq!(json.pretty(), "{\n  \"a\": [1,2],\n  \"b\": [\n    {\n      \"c\": \"d\"\n    }\n  ]\n}");
    }

    #[test]
    fn a_name_cannot_command_the_terminal() {
        assert_eq!(printable("a\u{1b}]0;x\u{7}\u{202e}gpj.exe"), "a\\u{1b}]0;x\\u{7}\\u{202e}gpj.exe");
        assert_eq!(printable("도봉산 2.jpg"), "도봉산 2.jpg");
    }
}
