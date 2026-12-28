//! Reads JSON. Programs that paint pictures write down in it what they were asked for, and not all of them keep to the rules.

/// Nothing is nested deeper than this, except to do harm.
const DEEPEST: usize = 100;
/// Nor are there so many values. Each of them takes far more room than what is written in the file.
const MOST: usize = 1_000_000;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// As it is written, so that long ones do not lose any digits.
    Number(String),
    Text(String),
    List(Vec<Json>),
    /// In the order in which they are written.
    Map(Vec<(String, Json)>),
}

impl Json {
    /// `None` if there is anything else in it as well.
    pub fn read(text: &str) -> Option<Json> {
        let mut reader = Reader { text, at: 0, left: MOST };
        let value = reader.value(0)?;
        reader.skip_space();
        // Some of them end with a zero, as C writes its texts.
        text[reader.at..].trim_matches('\0').is_empty().then_some(value)
    }

    /// The same for texts that may just as well be something else.
    pub fn read_map(text: &str) -> Option<Json> {
        Json::read(text).filter(|json| text.trim_start().starts_with('{') && matches!(json, Json::Map(_)))
    }

    pub fn get(&self, name: &str) -> Option<&Json> {
        self.entries().iter().find(|(own, _)| own == name).map(|(_, value)| value)
    }

    pub fn entries(&self) -> &[(String, Json)] {
        if let Json::Map(entries) = self { entries } else { &[] }
    }

    pub fn list(&self) -> &[Json] {
        if let Json::List(list) = self { list } else { &[] }
    }

    pub fn text(&self) -> Option<&str> {
        if let Json::Text(text) = self { Some(text) } else { None }
    }

    /// As somebody would write it who does not know JSON. `None` if there is nothing to be written.
    pub fn plain(&self) -> Option<String> {
        let text = match self {
            Json::Null | Json::Map(_) => return None,
            Json::Bool(is_so) => is_so.to_string(),
            Json::Number(number) => tidy(number),
            Json::Text(text) => text.trim().to_string(),
            Json::List(list) => list.iter().filter_map(Json::plain).collect::<Vec<_>>().join(", "),
        };
        Some(text).filter(|text| !text.is_empty())
    }
}

/// "7.0" is 7, and "0.30000000000000004" is meant to be 0.3. Whole numbers stay as they are, however long.
fn tidy(number: &str) -> String {
    let Some((_, fraction)) = number.split_once('.').filter(|(_, f)| f.bytes().all(|b| b.is_ascii_digit())) else { return number.to_string() };
    let rounded = number.parse::<f64>().ok().filter(|_| fraction.len() > 5).map(|n| format!("{n:.5}"));
    rounded.as_deref().unwrap_or(number).trim_end_matches('0').trim_end_matches('.').to_string()
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    /// So many more values may come.
    left: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    /// Goes on behind this sign if it comes next.
    fn takes(&mut self, sign: u8) -> bool {
        self.skip_space();
        let is_there = self.peek() == Some(sign);
        self.at += is_there as usize;
        is_there
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        self.left = self.left.checked_sub(1)?;
        self.skip_space();
        match self.peek()? {
            _ if depth > DEEPEST => None,
            b'{' => {
                self.at += 1;
                let mut entries = Vec::new();
                while !self.takes(b'}') {
                    if !entries.is_empty() && !self.takes(b',') {
                        return None;
                    }
                    self.skip_space();
                    let name = self.string()?;
                    if !self.takes(b':') {
                        return None;
                    }
                    entries.push((name, self.value(depth + 1)?));
                }
                Some(Json::Map(entries))
            }
            b'[' => {
                self.at += 1;
                let mut list = Vec::new();
                while !self.takes(b']') {
                    if !list.is_empty() && !self.takes(b',') {
                        return None;
                    }
                    list.push(self.value(depth + 1)?);
                }
                Some(Json::List(list))
            }
            b'"' => self.string().map(Json::Text),
            _ => self.word(),
        }
    }

    /// Numbers and the few words there are. Python also writes "NaN" and "Infinity", which mean nothing here.
    fn word(&mut self) -> Option<Json> {
        let rest = &self.text[self.at..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).unwrap_or(rest.len());
        let word = &rest[..end];
        self.at += end;
        match word {
            "true" | "false" => Some(Json::Bool(word == "true")),
            "null" | "NaN" | "Infinity" | "-Infinity" => Some(Json::Null),
            // Words that other languages know as numbers do not come this far.
            _ if word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')) => word.parse::<f64>().ok().map(|_| Json::Number(word.to_string())),
            _ => None,
        }
    }

    fn string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.at += 1;
        let mut text = String::new();
        loop {
            let rest = &self.text[self.at..];
            let end = rest.find(['"', '\\'])?;
            text.push_str(&rest[..end]);
            self.at += end + 1;
            if rest.as_bytes()[end] == b'"' {
                return Some(text);
            }
            let sign = self.peek()?;
            // Only what is one byte long. Another letter stays where it is, and is read as a part of the text.
            self.at += sign.is_ascii() as usize;
            text.push(match sign {
                b'n' => '\n',
                b't' => '\t',
                b'r' => '\r',
                b'b' => '\u{8}',
                b'f' => '\u{C}',
                b'u' => self.unicode()?,
                sign if sign.is_ascii() => sign as char,
                _ => continue,
            });
        }
    }

    fn four_digits(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4).filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()))?;
        self.at += 4;
        u32::from_str_radix(digits, 16).ok()
    }

    /// Letters with large numbers come in two halves. One without the other is no letter at all.
    fn unicode(&mut self) -> Option<char> {
        let first = self.four_digits()?;
        let before = self.at;
        if (0xD800..0xDC00).contains(&first) && self.text[self.at..].starts_with("\\u") {
            self.at += 2;
            match self.four_digits() {
                Some(second @ 0xDC00..0xE000) => return char::from_u32(0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)),
                _ => self.at = before,
            }
        }
        Some(char::from_u32(first).unwrap_or(char::REPLACEMENT_CHARACTER))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_there_is() {
        let json = Json::read(r#" {"a": [1, -2.5e3, true, null, NaN, "\"글\"\n\u00e9\ud83d\ude00\/"], "b": {}, "a": 2, "긴": 18446744073709551615} "#).unwrap();
        let a = json.get("a").unwrap().list();
        assert_eq!(a[..5], [Json::Number("1".into()), Json::Number("-2.5e3".into()), Json::Bool(true), Json::Null, Json::Null]);
        assert_eq!(a[5].text(), Some("\"글\"\né😀/"));
        assert_eq!((json.entries().len(), json.get("b"), json.get("c")), (4, Some(&Json::Map(vec![])), None));
        // More digits than a double has.
        assert_eq!(json.get("긴").unwrap().plain().unwrap(), "18446744073709551615");
        assert_eq!(Json::read("[]\0\0"), Some(Json::List(vec![])));
        assert_eq!(Json::read(r#""\ud83d!\u12""#), None);
        assert_eq!(Json::read(r#""\ud83d!\\한\한""#).unwrap().text(), Some("\u{FFFD}!\\한한"));
    }

    #[test]
    fn nothing_else() {
        for text in ["", " ", "{", "[1", "[1 2]", "{\"a\" 1}", "{a: 1}", "{\"a\": 1,}", "\"a", "\"\\", "inf", "nan", "1.2.3", "0x10", "[1] x", "masterpiece, best quality"] {
            assert_eq!(Json::read(text), None, "{text}");
        }
        assert_eq!(Json::read_map("[1]"), None);
        assert!(Json::read_map(" {\"a\": 1}").is_some());
        // Deeper than anybody needs, and very deep.
        let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
        assert!(Json::read(&nested(100)).is_some());
        assert_eq!((Json::read(&nested(102)), Json::read(&"[".repeat(1_000_000)), Json::read(&"{\"a\":".repeat(1_000_000))), (None, None, None));
        // More than would fit into the memory of a small computer.
        let many = |count: usize| Json::read(&format!("[0{}]", ",0".repeat(count - 1))).map(|json| json.list().len());
        assert_eq!((many(MOST - 1), many(MOST)), (Some(MOST - 1), None));
    }

    #[test]
    fn values_are_written_like_people_do() {
        let plain = |text: &str| Json::read(text).unwrap().plain();
        for (text, wanted) in [("7.0", "7"), ("0.30000000000000004", "0.3"), ("3.5", "3.5"), ("1e-5", "1e-5"), ("120", "120"), ("0.0001", "0.0001"), ("-0.50", "-0.5"), ("\" a \"", "a"), ("[1.0, \"b\"]", "1, b")] {
            assert_eq!(plain(text).as_deref(), Some(wanted), "{text}");
        }
        assert_eq!((plain("null"), plain("\"\""), plain("{}"), plain("[]")), (None, None, None, None));
    }
}
