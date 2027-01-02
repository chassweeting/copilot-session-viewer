//! Terminal-safe text, cell widths and wrapping.

use std::collections::VecDeque;
use std::path::{Component, Path};

use crate::json::Value;
use crate::unicode;

fn in_table(c: char, table: &[(u32, u32)]) -> bool {
    let code = u32::from(c);
    let at = table.partition_point(|&(_, end)| end < code);
    table.get(at).is_some_and(|&(start, _)| start <= code)
}

pub fn is_control(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_control();
    }
    in_table(c, unicode::CONTROL)
}

/// Whether a typed character should be accepted by the search prompt.
pub fn is_printable(c: char) -> bool {
    c == ' ' || !(is_control(c) || c.is_whitespace())
}

/// Prevent logged control characters from affecting the terminal.
pub fn safe_display(text: &str) -> String {
    text.chars()
        .map(|c| if is_control(c) { ' ' } else { c })
        .collect()
}

pub fn safe_text(text: &str) -> String {
    let safe = safe_display(text);
    safe.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `safe_text` for a JSON value; anything other than a string is empty.
pub fn safe_value(value: &Value) -> String {
    value.as_str().map(safe_text).unwrap_or_default()
}

/// Text for comparing without case; expands characters such as `ß`.
pub fn casefold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn char_len(text: &str) -> usize {
    text.chars().count()
}

pub fn char_width(c: char) -> usize {
    if c.is_ascii() {
        1
    } else if in_table(c, unicode::ZERO_WIDTH) {
        0
    } else if in_table(c, unicode::WIDE) {
        2
    } else {
        1
    }
}

pub fn cell_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Pad or clip text to a cell width, marking clipped text with `marker`.
pub fn column_with(text: &str, width: usize, right: bool, marker: &str) -> String {
    let (mut used, mut end) = (0, 0);
    let mut clipped = None;
    for (i, c) in text.char_indices() {
        used += char_width(c);
        if used > width {
            let short = format!("{}{marker}", &text[..end]);
            used = cell_width(&short);
            clipped = Some(short);
            break;
        }
        if used < width {
            end = i + c.len_utf8();
        }
    }
    let text = clipped.unwrap_or_else(|| text.to_string());
    let padding = " ".repeat(width.saturating_sub(used));
    if right {
        padding + &text
    } else {
        text + &padding
    }
}

pub fn column(text: &str, width: usize) -> String {
    column_with(text, width, false, "~")
}

pub fn wrap_cells(text: &str, width: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (i, c) in text.char_indices() {
        let size = char_width(c);
        if used + size > width && i > start {
            parts.push(text[start..i].to_string());
            start = i;
            used = 0;
        }
        used += size;
    }
    parts.push(text[start..].to_string());
    parts
}

pub fn expand_tabs(text: &str, size: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut col = 0;
    for c in text.chars() {
        if c == '\t' {
            let pad = size - col % size;
            out.extend(std::iter::repeat_n(' ', pad));
            col += pad;
        } else {
            out.push(c);
            col = if matches!(c, '\n' | '\r') { 0 } else { col + 1 };
        }
    }
    out
}

/// Split on every line boundary a log author may have used, not only `\n`.
pub fn split_lines(text: &str) -> Vec<&str> {
    let is_boundary = |c: char| {
        matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'
                ..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    let mut lines = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((at, c)) = rest.char_indices().find(|&(_, c)| is_boundary(c)) else {
            lines.push(rest);
            break;
        };
        lines.push(&rest[..at]);
        let crlf = rest[at..].starts_with("\r\n");
        rest = &rest[at + if crlf { 2 } else { c.len_utf8() }..];
    }
    lines
}

/// Lines to show from a logged message, without blank lines at either end.
pub fn log_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = split_lines(text)
        .into_iter()
        .map(|line| safe_display(&expand_tabs(line, 4)).trim_end().to_string())
        .skip_while(String::is_empty)
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// Word wrap, marking text beyond `limit` lines with `…`.
pub fn wrap_limited(text: &str, width: usize, limit: usize) -> Vec<String> {
    let mut lines = wrap_words(text, width);
    if lines.len() > limit {
        lines.truncate(limit);
        if let Some(last) = lines.last_mut() {
            while cell_width(last) >= width && last.pop().is_some() {}
            last.push('…');
        }
    }
    lines
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_letter(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

/// Break text into whitespace runs, words, hyphenated word parts and dashes.
fn wrap_chunks(text: &str) -> VecDeque<Vec<char>> {
    let space = |c: char| c.is_ascii_whitespace() || c == '\u{b}';
    let chars: Vec<char> = text
        .chars()
        .map(|c| if space(c) { ' ' } else { c })
        .collect();
    let len = chars.len();
    let at = |i: usize| chars.get(i).copied();
    let letter = |i: usize| at(i).is_some_and(is_letter);
    let punct = |i: usize| at(i).is_some_and(|c| is_word(c) || "!\"'&.,?".contains(c));
    let dash_end = |i: usize| {
        let end = (i..len).find(|&n| chars[n] != '-').unwrap_or(len);
        (i > 0 && punct(i - 1) && end >= i + 2 && at(end).is_some_and(is_word)).then_some(end)
    };
    let word_end = |start: usize| {
        for end in start + 1..len {
            if chars[end] == ' ' {
                return end;
            }
            if chars[end] != '-' {
                continue;
            }
            let before = letter(end - 1) && end >= 2 && letter(end - 2)
                || end >= 3 && letter(end - 1) && chars[end - 2] == '-' && letter(end - 3);
            let after =
                letter(end + 1) && (letter(end + 2) || at(end + 2) == Some('-') && letter(end + 3));
            if before && after {
                return end + 1;
            }
            if dash_end(end).is_some() {
                return end;
            }
        }
        len
    };
    let mut chunks = VecDeque::new();
    let mut start = 0;
    while start < len {
        let end = if chars[start] == ' ' {
            (start..len).find(|&n| chars[n] != ' ').unwrap_or(len)
        } else {
            dash_end(start).unwrap_or_else(|| word_end(start))
        };
        chunks.push_back(chars[start..end].to_vec());
        start = end;
    }
    chunks
}

fn blank(chunk: &[char]) -> bool {
    chunk.iter().all(|c| c.is_whitespace())
}

fn cells(chars: &[char]) -> usize {
    chars.iter().copied().map(char_width).sum()
}

/// How many leading characters fit in `room` cells, with their combining marks.
fn fitting(chars: &[char], room: usize) -> usize {
    let mut used = 0;
    let over = chars.iter().position(|&c| {
        used += char_width(c);
        used > room
    });
    over.unwrap_or(chars.len())
}

fn next_line(chunks: &mut VecDeque<Vec<char>>, width: usize) -> Vec<Vec<char>> {
    let mut line: Vec<Vec<char>> = Vec::new();
    let mut used = 0;
    while let Some(chunk) = chunks.pop_front_if(|chunk| used + cells(chunk) <= width) {
        used += cells(&chunk);
        line.push(chunk);
    }
    if let Some(chunk) = chunks.front_mut().filter(|chunk| cells(chunk) > width) {
        let mut end = fitting(chunk, width - used);
        if end == 0 && line.is_empty() {
            // A wide character cannot fit in one cell, but must go somewhere.
            end = fitting(chunk, char_width(chunk[0])).max(1);
        }
        if let Some(hyphen) = chunk[..end].iter().rposition(|&c| c == '-')
            && chunk[..hyphen].iter().any(|&c| c != '-')
        {
            end = hyphen + 1;
        }
        let rest = chunk.split_off(end);
        line.push(std::mem::replace(chunk, rest));
    }
    if line.last().is_some_and(|chunk| blank(chunk)) {
        line.pop();
    }
    line
}

/// Greedy word wrap that prefers spaces and hyphens and splits overlong words.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut chunks = wrap_chunks(&expand_tabs(text, 8));
    let mut lines: Vec<String> = Vec::new();
    while !chunks.is_empty() {
        if !lines.is_empty() && blank(&chunks[0]) {
            chunks.pop_front();
        }
        let line = next_line(&mut chunks, width);
        if !line.is_empty() {
            lines.push(line.concat().into_iter().collect());
        }
    }
    lines
}

/// Word wrap that keeps blank lines and repeats the text's own indentation.
pub fn wrap_indented(text: &str, width: usize) -> Vec<String> {
    let body = text.trim_start_matches(' ');
    let indent = (text.len() - body.len()).min(width / 2);
    let lines = wrap_words(body, width - indent);
    if lines.is_empty() {
        return vec![String::new()];
    }
    let indent = " ".repeat(indent);
    lines.iter().map(|line| format!("{indent}{line}")).collect()
}

/// Collapse whitespace and cut at a word boundary, marking the cut with `…`.
pub fn shorten(text: &str, width: usize) -> String {
    let mut chunks = wrap_chunks(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    let mut line = next_line(&mut chunks, width);
    if !chunks.is_empty() {
        let full =
            |line: &[Vec<char>]| line.iter().map(|chunk| cells(chunk)).sum::<usize>() >= width;
        while line.last().is_some_and(|last| blank(last)) || !line.is_empty() && full(&line) {
            line.pop();
        }
        line.push(vec!['…']);
    }
    line.concat().into_iter().collect()
}

/// A rough token count for text that the log does not count.
pub fn estimated_tokens(text: &str) -> u64 {
    tokens_in(char_len(text))
}

/// A rough token count for a JSON value, from its keys and values.
pub fn estimated_value_tokens(value: &Value) -> u64 {
    fn length(value: &Value) -> usize {
        match value {
            Value::String(text) => char_len(text),
            Value::Array(items) => items.iter().map(length).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| char_len(key) + length(value))
                .sum(),
            _ => 1,
        }
    }
    tokens_in(length(value))
}

fn tokens_in(characters: usize) -> u64 {
    characters.div_ceil(4) as u64
}

pub fn number(value: Option<u64>) -> String {
    let Some(value) = value else {
        return "?".into();
    };
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A token count for a column. Every count from 1,000 is in thousands with the
/// same number of decimals, so that a longer number is a larger one.
pub fn thousands(value: Option<u64>, decimals: u32) -> String {
    let Some(tokens @ 1000..) = value else {
        return number(value);
    };
    let scale = 10_u64.pow(decimals);
    let unit = 1000 / scale;
    let rounded = tokens.saturating_add(unit / 2) / unit;
    let whole = number(Some(rounded / scale));
    match decimals {
        0 => format!("{whole}k"),
        _ => format!(
            "{whole}.{:0size$}k",
            rounded % scale,
            size = decimals as usize
        ),
    }
}

/// The share of input tokens read from the cache, rounded down so that only a
/// fully cached input is 100%.
pub fn cache_share(input: Option<u64>, cached: Option<u64>) -> String {
    match (input, cached) {
        (Some(input @ 1..), Some(cached)) if cached <= input => {
            format!("{}%", u128::from(cached) * 100 / u128::from(input))
        }
        _ => "?".into(),
    }
}

pub fn seconds(value: Option<f64>) -> String {
    value.map_or_else(|| "?".into(), |value| format!("{value:.1}s"))
}

/// The final component of a path, or an empty string.
pub fn file_name(path: &str) -> &str {
    match Path::new(path).components().next_back() {
        Some(Component::Normal(name)) => name.to_str().unwrap_or(""),
        _ => "",
    }
}

pub fn parent_name(path: &str) -> &str {
    let parent = Path::new(path).parent().and_then(Path::to_str);
    parent.map_or("", file_name)
}
