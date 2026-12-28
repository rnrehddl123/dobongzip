//! Reading XML and XHTML. Books come out of many programs, so nothing here insists on the rules: tags may stay open,
//! values may lack their quotes, and a stray "<" is just a letter.

use std::borrow::Cow;

use dz_engine::zipnames;

/// Elements of HTML that never have anything inside, whether or not they say so.
const VOID: [&str; 14] =
    ["br", "hr", "img", "meta", "link", "input", "col", "area", "base", "wbr", "embed", "source", "track", "param"];

pub enum Event<'a> {
    Open(Tag<'a>),
    /// The name of the element that ends.
    Close(String),
    Text(Cow<'a, str>),
}

pub struct Tag<'a> {
    /// In small letters and without the prefix of its namespace.
    pub name: String,
    /// The same with both.
    pub whole_name: &'a str,
    /// Nothing is inside, and no end follows.
    pub is_empty: bool,
    attributes: &'a str,
}

impl<'a> Tag<'a> {
    /// All attributes as they are written.
    pub fn written(&self) -> &'a str {
        self.attributes
    }

    /// The value of an attribute. Its name has to include the prefix, if there is one.
    pub fn get(&self, name: &str) -> Option<Cow<'a, str>> {
        self.attributes().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| unescape(value))
    }

    /// Names and values as they are written.
    pub fn attributes(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        let mut rest = self.attributes;
        std::iter::from_fn(move || {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
            if rest.is_empty() {
                return None;
            }
            // A "=" without a name before it must not stop the search for ever.
            let end = rest.char_indices().skip(1).find(|(_, c)| c.is_whitespace() || matches!(c, '=' | '/')).map_or(rest.len(), |(i, _)| i);
            let (name, after) = rest.split_at(end);
            let Some(value) = after.trim_start().strip_prefix('=').map(str::trim_start) else {
                rest = after;
                return Some((name, ""));
            };
            let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
            let (value, after) = match quote {
                Some(quote) => value[1..].split_once(quote).unwrap_or((&value[1..], "")),
                None => value.split_at(value.find(char::is_whitespace).unwrap_or(value.len())),
            };
            rest = after;
            Some((name, value))
        })
    }
}

/// Goes through a document from the beginning to the end.
#[derive(Clone)]
pub struct Markup<'a> {
    rest: &'a str,
    html: bool,
    /// The script or style that has just begun. Up to its end, everything is text.
    raw: Option<String>,
}

impl<'a> Markup<'a> {
    pub fn xml(text: &'a str) -> Markup<'a> {
        Markup { rest: text, html: false, raw: None }
    }

    /// Like XML, except that some elements are known to be empty and others to hold no markup.
    pub fn html(text: &'a str) -> Markup<'a> {
        Markup { rest: text, html: true, raw: None }
    }

    /// Everything inside of the element that has just begun, as it is written. Goes on behind its end, or before the next
    /// one of the same name if there are too many of them in each other.
    pub fn inside(&mut self, name: &str) -> &'a str {
        let (whole, mut depth) = (self.rest, 1);
        loop {
            let left = self.rest.len();
            match self.next() {
                Some(Event::Open(tag)) if tag.name == name && !tag.is_empty => depth += 1,
                Some(Event::Close(ended)) if ended == name => depth -= 1,
                Some(_) => {}
                None => return whole,
            }
            if depth > DEEPEST {
                // Otherwise somebody who asks again for each of them would never come to an end.
                self.rest = &whole[whole.len() - left..];
            }
            if depth == 0 || depth > DEEPEST {
                return &whole[..whole.len() - left];
            }
        }
    }

    /// Goes on behind the next `end`, or not at all if there is none.
    fn skip_past(&mut self, end: &str) {
        self.rest = self.rest.find(end).map_or("", |at| &self.rest[at + end.len()..]);
    }

    fn take(&mut self, length: usize) -> &'a str {
        let (text, rest) = self.rest.split_at(length);
        self.rest = rest;
        text
    }
}

impl<'a> Iterator for Markup<'a> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        loop {
            if let Some(name) = self.raw.take() {
                let text = self.take(end_of_raw(self.rest, &name));
                if !text.is_empty() {
                    return Some(Event::Text(Cow::Borrowed(text)));
                }
            }
            if self.rest.is_empty() {
                return None;
            }
            if !self.rest.starts_with('<') {
                let end = self.rest.find('<').unwrap_or(self.rest.len());
                return Some(Event::Text(unescape(self.take(end))));
            }
            if self.rest.starts_with("<!--") {
                self.skip_past("-->");
                continue;
            }
            if let Some(inner) = self.rest.strip_prefix("<![CDATA[") {
                let (text, rest) = inner.split_once("]]>").unwrap_or((inner, ""));
                self.rest = rest;
                return Some(Event::Text(Cow::Borrowed(text)));
            }
            if self.rest.starts_with("<?") {
                self.skip_past(">");
                continue;
            }
            if self.rest.starts_with("<!") {
                // The type of the document may come with declarations in brackets.
                let end = self.rest.find('>').unwrap_or(self.rest.len());
                let has_more = self.rest[..end].contains('[');
                self.skip_past(if has_more { "]" } else { ">" });
                if has_more {
                    self.skip_past(">");
                }
                continue;
            }
            let closes = self.rest.starts_with("</");
            let start = 1 + closes as usize;
            if !self.rest[start..].starts_with(|c: char| c.is_alphabetic() || c == '_') {
                let end = self.rest[1..].find('<').map_or(self.rest.len(), |at| at + 1);
                return Some(Event::Text(unescape(self.take(end))));
            }
            let end = start + end_of_tag(&self.rest[start..]);
            let inner = &self.take(end)[start..];
            self.rest = self.rest.strip_prefix('>').unwrap_or(self.rest);

            let name_end = inner.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(inner.len());
            let name = inner[..name_end].rsplit(':').next().unwrap_or_default().to_ascii_lowercase();
            let is_void = self.html && VOID.contains(&name.as_str());
            if closes {
                if is_void {
                    continue;
                }
                return Some(Event::Close(name));
            }
            let is_empty = is_void || inner.ends_with('/');
            if self.html && !is_empty && matches!(name.as_str(), "script" | "style") {
                self.raw = Some(name.clone());
            }
            // The sign at the end does not belong to the last value, even if that has no quotes.
            let attributes = &inner[name_end..];
            return Some(Event::Open(Tag { name, whole_name: &inner[..name_end], is_empty, attributes: attributes.strip_suffix('/').unwrap_or(attributes) }));
        }
    }
}

/// Where the ">" of a tag is. Those in quotes do not count, but a quote that never ends does not hide the document.
fn end_of_tag(text: &str) -> usize {
    let (mut quote, mut last) = (None, 0);
    for (at, byte) in text.bytes().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if matches!(byte, b'"' | b'\'') && last == b'=' => quote = Some(byte),
            None if matches!(byte, b'>' | b'<') => return at,
            None => {}
        }
        if !byte.is_ascii_whitespace() {
            last = byte;
        }
    }
    text.find('>').unwrap_or(text.len())
}

fn end_of_raw(text: &str, name: &str) -> usize {
    let mut from = 0;
    while let Some(at) = text[from..].find("</").map(|at| from + at) {
        let is_same = text[at + 2..].get(..name.len()).is_some_and(|n| n.eq_ignore_ascii_case(name));
        // "</scripture>" does not end a script.
        let next = text.as_bytes().get(at + 2 + name.len());
        if is_same && next.is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/')) {
            return at;
        }
        from = at + 2;
    }
    text.len()
}

// ---- small documents as a whole ----

pub struct Element {
    pub name: String,
    /// Names in small letters, and values.
    pub attributes: Vec<(String, String)>,
    pub nodes: Vec<Node>,
}

pub enum Node {
    Element(Element),
    Text(String),
}

/// Whatever is nested deeper than anybody would write by hand stays out.
const DEEPEST: usize = 200;

impl Element {
    pub fn read(markup: Markup) -> Element {
        let new = |name: String, attributes| Element { name, attributes, nodes: Vec::new() };
        let mut open = vec![new(String::new(), Vec::new())];
        fn close(open: &mut Vec<Element>) {
            if let Some(element) = open.pop() {
                open.last_mut().unwrap().nodes.push(Node::Element(element));
            }
        }
        for event in markup {
            match event {
                Event::Open(tag) => {
                    let attributes = tag.attributes().map(|(n, v)| (n.to_ascii_lowercase(), unescape(v).into_owned())).collect();
                    let is_empty = tag.is_empty;
                    if open.len() < DEEPEST {
                        open.push(new(tag.name, attributes));
                        if is_empty {
                            close(&mut open);
                        }
                    }
                }
                Event::Close(name) => {
                    // Whatever was left open inside ends here as well. An end without a beginning means nothing.
                    if let Some(at) = open.iter().skip(1).rposition(|e| e.name == name) {
                        while open.len() > at + 1 {
                            close(&mut open);
                        }
                    }
                }
                Event::Text(text) => open.last_mut().unwrap().nodes.push(Node::Text(text.into_owned())),
            }
        }
        while open.len() > 1 {
            close(&mut open);
        }
        open.pop().unwrap()
    }

    pub fn get(&self, attribute: &str) -> Option<&str> {
        self.attributes.iter().find(|(n, _)| n == attribute).map(|(_, v)| v.as_str())
    }

    pub fn children(&self) -> impl Iterator<Item = &Element> {
        self.nodes.iter().filter_map(|n| if let Node::Element(e) = n { Some(e) } else { None })
    }

    /// All elements with this name below, in the order they are written.
    pub fn all(&self, name: &str) -> Vec<&Element> {
        let mut found = Vec::new();
        for child in self.children() {
            if child.name == name {
                found.push(child);
            }
            found.extend(child.all(name));
        }
        found
    }

    pub fn find(&self, name: &str) -> Option<&Element> {
        self.children().find_map(|child| if child.name == name { Some(child) } else { child.find(name) })
    }

    /// Everything written inside, in one line.
    pub fn text(&self) -> String {
        fn collect(element: &Element, all: &mut String) {
            for node in &element.nodes {
                match node {
                    // How letters are read stands above them in print, and what is around that is only there for old programs.
                    Node::Element(element) if matches!(element.name.as_str(), "rt" | "rp") => {}
                    Node::Element(element) => collect(element, all),
                    Node::Text(text) => all.push_str(text),
                }
            }
        }
        let mut all = String::new();
        collect(self, &mut all);
        in_one_line(&all)
    }
}

/// Without line breaks, and with one space where there were several.
pub fn in_one_line(text: &str) -> String {
    text.split(is_space).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

/// White space that means nothing by itself. Spaces that must not break are letters like any other.
pub fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C')
}

// ---- letters ----

/// Names of letters in the order of their numbers, after the number of the first.
const LETTERS: [(u32, &str); 74] = [
    (38, "amp apos"),
    (60, "lt"),
    (62, "gt"),
    (34, "quot"),
    (
        160,
        "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr deg plusmn sup2 sup3 acute micro para middot \
         cedil sup1 ordm raquo frac14 frac12 frac34 iquest Agrave Aacute Acirc Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml \
         Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc Otilde Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig \
         agrave aacute acirc atilde auml aring aelig ccedil egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute \
         ocirc otilde ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml",
    ),
    (8216, "lsquo rsquo sbquo"),
    (8220, "ldquo rdquo bdquo"),
    (8211, "ndash mdash"),
    (8230, "hellip"),
    (8226, "bull"),
    (8224, "dagger Dagger"),
    (8194, "ensp emsp"),
    (8201, "thinsp"),
    (8204, "zwnj zwj lrm rlm"),
    (338, "OElig oelig"),
    (352, "Scaron scaron"),
    (376, "Yuml"),
    (402, "fnof"),
    (710, "circ"),
    (732, "tilde"),
    (913, "Alpha Beta Gamma Delta Epsilon Zeta Eta Theta Iota Kappa Lambda Mu Nu Xi Omicron Pi Rho"),
    (931, "Sigma Tau Upsilon Phi Chi Psi Omega"),
    (945, "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigmaf sigma tau upsilon phi chi psi omega"),
    (977, "thetasym upsih"),
    (982, "piv"),
    (8240, "permil"),
    (8242, "prime Prime"),
    (8249, "lsaquo rsaquo"),
    (8254, "oline"),
    (8260, "frasl"),
    (8364, "euro"),
    (8465, "image"),
    (8472, "weierp"),
    (8476, "real"),
    (8482, "trade"),
    (8501, "alefsym"),
    (8592, "larr uarr rarr darr harr"),
    (8629, "crarr"),
    (8656, "lArr uArr rArr dArr hArr"),
    (8704, "forall"),
    (8706, "part exist"),
    (8709, "empty"),
    (8711, "nabla isin notin"),
    (8715, "ni"),
    (8719, "prod"),
    (8721, "sum minus"),
    (8727, "lowast"),
    (8730, "radic"),
    (8733, "prop infin"),
    (8736, "ang"),
    (8743, "and or cap cup int"),
    (8756, "there4"),
    (8764, "sim"),
    (8773, "cong"),
    (8776, "asymp"),
    (8800, "ne equiv"),
    (8804, "le ge"),
    (8834, "sub sup nsub"),
    (8838, "sube supe"),
    (8853, "oplus"),
    (8855, "otimes"),
    (8869, "perp"),
    (8901, "sdot"),
    (8968, "lceil rceil lfloor rfloor"),
    (9001, "lang rang"),
    (9674, "loz"),
    (9824, "spades"),
    (9827, "clubs"),
    (9829, "hearts diams"),
    // Not in the oldest lists, but often used.
    (9633, "square"),
    (9650, "utrif"),
    (9660, "dtrif"),
    (9733, "starf star"),
    (10003, "check"),
];

/// What the numbers from 128 to 159 stand for in documents that mean the letters of Windows.
const WINDOWS_LETTERS: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—',
    '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
];

/// Puts letters in the places of "&amp;" and "&#44032;".
pub fn unescape(text: &str) -> Cow<'_, str> {
    let Some(first) = text.find('&') else { return Cow::Borrowed(text) };
    let mut result = String::with_capacity(text.len());
    result.push_str(&text[..first]);
    let mut rest = &text[first..];
    while let Some(at) = rest.find('&') {
        result.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        match end.and_then(|end| letter(&rest[..end])) {
            Some(letter) => {
                result.push(letter);
                rest = &rest[end.unwrap() + 1..];
            }
            None => result.push('&'),
        }
    }
    result.push_str(rest);
    Cow::Owned(result)
}

fn letter(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return match code {
            0 => Some(char::REPLACEMENT_CHARACTER),
            0x80..=0x9F => Some(WINDOWS_LETTERS[code as usize - 0x80]),
            _ => char::from_u32(code),
        };
    }
    LETTERS.iter().find_map(|(first, names)| names.split(' ').position(|n| n == name).and_then(|i| char::from_u32(first + i as u32)))
}

// ---- encodings ----

/// The text of a file, whatever it is encoded in.
pub fn text_of(data: &[u8]) -> String {
    match data {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => wide(rest, u16::from_be_bytes),
        [b'<', 0, ..] => wide(data, u16::from_le_bytes),
        [0, b'<', ..] => wide(data, u16::from_be_bytes),
        _ => match std::str::from_utf8(data) {
            Ok(text) => text.to_string(),
            // Old books from here are often in the Korean code page without saying so.
            Err(_) => match declared_page(data) {
                Some(UTF_8) => None,
                page => zipnames::decode(page.unwrap_or(949), data),
            }
            .unwrap_or_else(|| String::from_utf8_lossy(data).into_owned()),
        },
    }
}

/// A text with two bytes for each letter.
pub fn wide(data: &[u8], number: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|pair| number(*pair)).collect();
    String::from_utf16_lossy(&units)
}

const UTF_8: u32 = 65001;

/// The code page that the beginning of a document names.
fn declared_page(data: &[u8]) -> Option<u32> {
    let head = String::from_utf8_lossy(&data[..data.len().min(1024)]).to_ascii_lowercase();
    let after = ["encoding=", "charset="].iter().find_map(|key| head.find(key).map(|at| &head[at + key.len()..]))?;
    let name: String = after.trim_start_matches(['"', '\'', ' ']).chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    Some(match name.as_str() {
        "utf-8" | "utf8" => UTF_8,
        "euc-kr" | "ks_c_5601-1987" | "ksc5601" | "cp949" | "ms949" | "uhc" | "x-windows-949" => 949,
        "shift_jis" | "shift-jis" | "sjis" | "x-sjis" | "windows-31j" => 932,
        "euc-jp" => 20932,
        "gb2312" | "gbk" => 936,
        "gb18030" => 54936,
        "big5" => 950,
        "iso-8859-1" | "latin1" | "us-ascii" | "ascii" => 1252,
        "iso-8859-2" => 28592,
        "koi8-r" => 20866,
        other => other.strip_prefix("windows-")?.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "+p" and "-p" for the ends of an element, "+br/" for an empty one, anything else in quotes.
    fn events(markup: Markup) -> String {
        let one = |event: Event| match event {
            Event::Open(tag) => format!("+{}{}", tag.name, if tag.is_empty { "/" } else { "" }),
            Event::Close(name) => format!("-{name}"),
            Event::Text(text) => format!("“{text}”"),
        };
        markup.map(one).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn reads_what_books_are_made_of() {
        let text = "<?xml version=\"1.0\"?>\n<!DOCTYPE html [ <!ENTITY a \"b > c\"> ]><!-- <p> --><html:P class=\"a\">가&amp;나<br/>\
                    <![CDATA[<b>]]></html:P>";
        assert_eq!(events(Markup::html(text)), "“\n” +p “가&나” +br/ “<b>” -p");
        assert_eq!(events(Markup::html("<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" \"x.dtd\"><p>[1]</p>")), "+p “[1]” -p");
        // Only HTML has elements that are always empty.
        assert_eq!(events(Markup::html("a<br>b</br><hr>")), "“a” +br/ “b” +hr/");
        assert_eq!(events(Markup::xml("<dc:source>a</dc:source><meta>b</meta>")), "+source “a” -source +meta “b” -meta");
        assert_eq!(events(Markup::html("<style>a > b { } </b></style><p/>")), "+style “a > b { } </b>” -style +p/");

        let mut markup = Markup::html("<svg a='1'><svg/><g><svg>x</svg></g> &amp;</svg><p/>");
        assert!(matches!(markup.next(), Some(Event::Open(tag)) if tag.written() == " a='1'"));
        assert_eq!(markup.inside("svg"), "<svg/><g><svg>x</svg></g> &amp;");
        assert_eq!(events(markup), "+p/");
        assert_eq!(Markup::html("<g>never ends").inside("svg"), "<g>never ends");
        // Too many in each other end early, and nothing is lost.
        let deep = "<svg>".repeat(1000);
        let mut markup = Markup::html(&deep);
        assert_eq!((markup.inside("svg").len(), markup.rest.len()), ((DEEPEST - 1) * 5, (1001 - DEEPEST) * 5));
    }

    #[test]
    fn forgives_mistakes() {
        assert_eq!(events(Markup::html("1 < 2 <3 <p>a<b")), "“1 ” “< 2 ” “<3 ” +p “a” +b");
        assert_eq!(events(Markup::html("<p <i>a</i>")), "+p +i “a” -i");
        assert_eq!(events(Markup::html("<p title=\"a>b\">c</p><p title=\"open>d")), "+p “c” -p +p “d”");
        assert_eq!(events(Markup::html("<!-- never ends <p>")), "");
        assert_eq!(events(Markup::html("<script>while (a < b)")), "+script “while (a < b)”");
        assert_eq!(events(Markup::html("<script>a</scripture>b</SCRIPT >c")), "+script “a</scripture>b” -script “c”");
        assert_eq!(events(Markup::html("<style>a</styles></style/>b<style>c</style")), "+style “a</styles>” -style “b” +style “c” -style");
        // Nobody looks through all of the rest for each of them.
        assert_eq!(events(Markup::html(&("<!a>".repeat(300_000) + "<!b [ <c> ] ><p>"))), "+p");
        assert_eq!(events(Markup::html("<!a [ never ends > <p>")), "");
        assert_eq!(events(Markup::html("<")), "“<”");
        assert_eq!(events(Markup::html("</>")), "“</>”");
    }

    #[test]
    fn attributes_come_in_many_forms() {
        let get = |text: &str, name: &str| match Markup::html(text).next() {
            Some(Event::Open(tag)) => tag.get(name).map(|v| v.into_owned()),
            _ => None,
        };
        let tag = "<a HREF = 'a b.html#c' id=x epub:type=\"note &amp; more\" hidden class=\"\"/>";
        assert_eq!(get(tag, "href").as_deref(), Some("a b.html#c"));
        assert_eq!(get(tag, "id").as_deref(), Some("x"));
        assert_eq!(get(tag, "epub:type").as_deref(), Some("note & more"));
        assert_eq!(get(tag, "hidden").as_deref(), Some(""));
        assert_eq!(get(tag, "class").as_deref(), Some(""));
        assert_eq!(get(tag, "type"), None);
        assert_eq!(get("<a = b href=c>", "href").as_deref(), Some("c"));
        assert_eq!(get("<a href=/x/y.html>", "href").as_deref(), Some("/x/y.html"));
        // The end of the tag is not a part of the last value.
        assert_eq!(get("<a id=note1/>", "id").as_deref(), Some("note1"));
        let rect = "<rect width=10 height=20/>";
        assert_eq!((get(rect, "width").as_deref(), get(rect, "height").as_deref()), (Some("10"), Some("20")));
        assert_eq!((get("<a href='b/'/>", "href").as_deref(), get("<a href=b/ />", "href").as_deref()), (Some("b/"), Some("b/")));
    }

    #[test]
    fn letters_have_names_and_numbers() {
        assert_eq!(unescape("&lt;&#44032;&#xAC01;&nbsp;&hellip;&Omega;&yuml;"), "<가각\u{A0}…Ωÿ");
        assert_eq!(unescape("a & b &unknown; &; &#xZZ; &amp"), "a & b &unknown; &; &#xZZ; &amp");
        assert_eq!(unescape("&#147;가&#148;"), "“가”");
        for (first, names) in LETTERS {
            assert!(names.split(' ').all(|n| !n.is_empty()) && char::from_u32(first).is_some());
        }
        assert_eq!(LETTERS[4].1.split(' ').count(), 96);
    }

    #[test]
    fn small_documents_become_trees() {
        let text = "<nav><h1>차례</h1><ol><li><a href='1.html'>첫\n  <b>째</b> 장</a><ol><li>안쪽</li></ol></li><li>둘째</ol></nav>";
        let tree = Element::read(Markup::html(text));
        assert_eq!(tree.find("a").unwrap().text(), "첫 째 장");
        assert_eq!(tree.find("a").unwrap().get("href"), Some("1.html"));
        assert_eq!(tree.all("li").iter().map(|e| e.text()).collect::<Vec<_>>(), ["첫 째 장안쪽", "안쪽", "둘째"]);
        assert_eq!(tree.find("nav").unwrap().children().count(), 2);
        // Nobody can end the program with a document.
        let deep = Element::read(Markup::html(&"<b>".repeat(100_000)));
        assert!(deep.all("b").len() < DEEPEST);
    }

    #[test]
    fn encodings_are_recognized() {
        let korean = b"\xB0\xA1\xB3\xAA";
        assert_eq!(text_of("가나".as_bytes()), "가나");
        assert_eq!(text_of(&[b"\xEF\xBB\xBF".as_slice(), "가".as_bytes()].concat()), "가");
        assert_eq!(text_of(&[0xFF, 0xFE, 0x00, 0xAC]), "가");
        assert_eq!(text_of(&[0xFE, 0xFF, 0xAC, 0x00]), "가");
        assert_eq!(text_of(&[0x3C, 0, 0x00, 0xAC]), "<가");
        assert_eq!(text_of(korean), "가나");
        assert_eq!(text_of(&[b"<?xml encoding=\"euc-kr\"?>".as_slice(), korean].concat()), "<?xml encoding=\"euc-kr\"?>가나");
        assert_eq!(text_of(b"<meta charset=windows-1252>caf\xE9"), "<meta charset=windows-1252>café");
        // One broken letter does not spoil the others.
        assert_eq!(text_of(&[b"<?xml encoding='utf-8'?>".as_slice(), "가".as_bytes(), b"\xB0"].concat()), "<?xml encoding='utf-8'?>가\u{FFFD}");
    }
}
