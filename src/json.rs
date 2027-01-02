//! A small JSON reader for event logs, and a writer for exports.

use std::fmt::Write;
use std::ops::Index;

use crate::text::is_control;

/// Deeper nesting is rejected rather than risking the stack.
const MAX_DEPTH: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

static NULL: Value = Value::Null;

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_i64()?.try_into().ok()
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    /// Look up a key; when a key is repeated, the last one wins.
    pub fn get(&self, key: &str) -> Option<&Value> {
        let Value::Object(fields) = self else {
            return None;
        };
        let found = fields.iter().rev().find(|(name, _)| name == key);
        found.map(|(_, value)| value)
    }

    /// Remove a value from an object, leaving null in its place.
    pub fn take(&mut self, key: &str) -> Value {
        let Value::Object(fields) = self else {
            return Value::Null;
        };
        let found = fields.iter_mut().rev().find(|(name, _)| name == key);
        found
            .map(|(_, value)| std::mem::take(value))
            .unwrap_or_default()
    }
}

/// Lists and objects that fit in this many bytes stay on one line.
const LINE: usize = 100;

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            // Keeps logged text from controlling a terminal.
            c if is_control(c) => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Value {
    /// This value as indented JSON.
    pub fn to_json(&self, depth: usize) -> String {
        let (open, close, items): (_, _, Vec<String>) = match self {
            Value::Null => return "null".into(),
            Value::Bool(value) => return value.to_string(),
            Value::Int(value) => return value.to_string(),
            Value::Float(value) if value.is_finite() => return value.to_string(),
            Value::Float(_) => return "null".into(),
            Value::String(text) => {
                let mut out = String::new();
                write_string(text, &mut out);
                return out;
            }
            Value::Array(items) => {
                let items = items.iter().map(|item| item.to_json(depth + 1));
                ('[', ']', items.collect())
            }
            Value::Object(fields) => {
                let fields = fields.iter().map(|(key, value)| {
                    let mut out = String::new();
                    write_string(key, &mut out);
                    out + ": " + &value.to_json(depth + 1)
                });
                ('{', '}', fields.collect())
            }
        };
        let length: usize = items.iter().map(|item| item.len() + 2).sum();
        if length <= LINE && !items.iter().any(|item| item.contains('\n')) {
            return format!("{open}{}{close}", items.join(", "));
        }
        let space = "  ".repeat(depth + 1);
        let items = items.join(&format!(",\n{space}"));
        format!("{open}\n{space}{items}\n{}{close}", "  ".repeat(depth))
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Value::String(text.into())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Value::String(text)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Bool(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Value::Int(value)
    }
}

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Value::Int(value.try_into().unwrap_or(i64::MAX))
    }
}

impl From<usize> for Value {
    fn from(value: usize) -> Self {
        (value as u64).into()
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Value::Float(value)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Value::Null, Into::into)
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(items: Vec<T>) -> Self {
        Value::Array(items.into_iter().map(Into::into).collect())
    }
}

/// Missing keys read as null.
impl Index<&str> for Value {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&NULL)
    }
}

impl PartialEq<str> for Value {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}

impl PartialEq<&str> for Value {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(other)
    }
}

/// Parse one complete JSON document.
pub fn parse(raw: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(raw).ok()?;
    let (value, end) = parse_prefix(text)?;
    text[end..].bytes().all(is_space).then_some(value)
}

/// Parse a value at the start of `text`; also returns where it ended.
pub fn parse_prefix(text: &str) -> Option<(Value, usize)> {
    let mut parser = Parser { text, at: 0 };
    let value = parser.value(0)?;
    Some((value, parser.at))
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn space(&mut self) {
        while self.peek().is_some_and(is_space) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &str, value: Value) -> Option<Value> {
        self.text[self.at..].starts_with(word).then(|| {
            self.at += word.len();
            value
        })
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.space();
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string().map(Value::String),
            b't' => self.literal("true", Value::Bool(true)),
            b'f' => self.literal("false", Value::Bool(false)),
            b'n' => self.literal("null", Value::Null),
            _ => self.number(),
        }
    }

    fn object(&mut self, depth: usize) -> Option<Value> {
        self.at += 1;
        let mut fields = Vec::new();
        self.space();
        if self.eat(b'}') {
            return Some(Value::Object(fields));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return None;
            }
            let key = self.string()?;
            self.space();
            if !self.eat(b':') {
                return None;
            }
            fields.push((key, self.value(depth + 1)?));
            self.space();
            if self.eat(b'}') {
                return Some(Value::Object(fields));
            }
            if !self.eat(b',') {
                return None;
            }
        }
    }

    fn array(&mut self, depth: usize) -> Option<Value> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.eat(b']') {
            return Some(Value::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.space();
            if self.eat(b']') {
                return Some(Value::Array(items));
            }
            if !self.eat(b',') {
                return None;
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text.as_bytes()[self.at..];
            let run = rest
                .iter()
                .position(|&byte| byte == b'"' || byte == b'\\' || byte < b' ')?;
            out.push_str(&self.text[self.at..self.at + run]);
            self.at += run + 1;
            match rest[run] {
                b'"' => return Some(out),
                b'\\' => out.push(self.escape()?),
                _ => return None,
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        let byte = self.peek()?;
        self.at += 1;
        Some(match byte {
            b'"' | b'\\' | b'/' => byte.into(),
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => self.unicode()?,
            _ => return None,
        })
    }

    fn unit(&self) -> Option<u32> {
        let digits = self.text.as_bytes().get(self.at..self.at + 4)?;
        digits.iter().try_fold(0, |unit, &digit| {
            Some(unit * 16 + char::from(digit).to_digit(16)?)
        })
    }

    /// Decode `\u` digits. JavaScript leaves half a surrogate pair when it
    /// truncates text inside an emoji; that is read as a space.
    fn unicode(&mut self) -> Option<char> {
        let first = self.unit()?;
        self.at += 4;
        if (0xD800..0xDC00).contains(&first) && self.text[self.at..].starts_with("\\u") {
            self.at += 2;
            match self.unit() {
                Some(second @ 0xDC00..=0xDFFF) => {
                    self.at += 4;
                    return char::from_u32(0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00));
                }
                _ => self.at -= 2,
            }
        }
        Some(char::from_u32(first).unwrap_or(' '))
    }

    fn digits(&mut self) -> Option<()> {
        let start = self.at;
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > start).then_some(())
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        let mut whole = true;
        if self.eat(b'.') {
            whole = false;
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            whole = false;
            let _ = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        let text = &self.text[start..self.at];
        if whole && let Ok(value) = text.parse() {
            return Some(Value::Int(value));
        }
        text.parse().ok().map(Value::Float)
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn decodes_escapes_and_rejects_malformed_input() {
        let value =
            parse(br#" {"a":[1,-2.5e3,true,null],"b":"\u00e9\ud83d\ude42\n\ud800"} "#).unwrap();
        assert_eq!(value["a"].as_array().unwrap()[0].as_i64(), Some(1));
        assert_eq!(value["b"].as_str(), Some("é🙂\n "));
        for bad in [
            "",
            "{",
            "{\"a\":1,}",
            "[1 2]",
            "01",
            "\"a\nb\"",
            "{} x",
            "\"\\x\"",
        ] {
            assert!(parse(bad.as_bytes()).is_none(), "{bad:?}");
        }
        assert!(parse("[".repeat(100_000).as_bytes()).is_none());
    }
}
