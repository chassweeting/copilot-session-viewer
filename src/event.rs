//! Reading JSONL event logs.

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::json::{self, Value};
use crate::text::safe_value;
use crate::time::Stamp;

#[derive(Clone, Debug)]
pub struct Event {
    pub line: usize,
    pub kind: String,
    pub data: Value,
    pub when: Option<Stamp>,
    pub subagent: bool,
    /// The subagent that this event belongs to, or an empty string.
    pub agent: String,
}

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub fn iso_format(stamp: Option<Stamp>) -> String {
    stamp.map_or_else(|| "unknown".into(), Stamp::iso_format)
}

/// Seconds between two times, unless either is missing or they are reversed.
pub fn elapsed(start: Option<Stamp>, end: Option<Stamp>) -> Option<f64> {
    let micros = end?.micros_since(start?);
    (micros >= 0).then_some(micros as f64 / 1e6)
}

/// The text of a genuine user request, or an empty string. Copilot CLI also logs
/// context that it adds, such as a loaded skill, as a user message.
pub fn user_text(data: &Value) -> String {
    let text = safe_value(&data["content"]);
    let source = data["source"].as_str().unwrap_or("");
    let added = source == "memory" || source.starts_with("skill-");
    let injected = ["<system_reminder>", "<system_notification>", "<memories>"];
    if added || injected.iter().any(|tag| text.starts_with(tag)) {
        return String::new();
    }
    text
}

/// Visit every line of a log, reusing one buffer.
pub fn for_each_line(
    path: &Path,
    mut visit: impl FnMut(usize, &[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    let mut stream = BufReader::with_capacity(1 << 16, File::open(path)?);
    let mut raw = Vec::new();
    let mut line = 0;
    while stream.read_until(b'\n', &mut raw)? > 0 {
        line += 1;
        if !visit(line, &raw)? {
            return Ok(());
        }
        raw.clear();
    }
    if line == 0 {
        return Err(invalid("empty event log"));
    }
    Ok(())
}

pub fn for_each_event(
    path: &Path,
    mut visit: impl FnMut(Event) -> io::Result<()>,
) -> io::Result<()> {
    for_each_line(path, |line, raw| {
        let fail = |reason| invalid(format!("line {line}: invalid JSONL event ({reason})"));
        let mut event = json::parse(raw).ok_or_else(|| fail("not valid JSON"))?;
        let when = event["timestamp"].as_str().and_then(Stamp::parse);
        let kind = event["type"].as_str().map(String::from);
        let data = event.take("data");
        let logged = |id: &Value| id.as_str().is_some_and(|id| !id.is_empty());
        let subagent = logged(&event["agentId"]) || logged(&data["parentToolCallId"]);
        let agent = event["agentId"].as_str().unwrap_or("").into();
        let (Some(kind), data @ Value::Object(_)) = (kind, data) else {
            return Err(fail("missing or invalid type or data"));
        };
        visit(Event {
            line,
            kind,
            data,
            when,
            subagent,
            agent,
        })?;
        Ok(true)
    })
}

/// Identifies one version of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signature {
    pub inode: u64,
    pub modified_ns: i128,
    pub size: u64,
}

pub fn signature(path: &Path) -> io::Result<Signature> {
    let stat = std::fs::metadata(path)?;
    Ok(Signature {
        inode: stat.ino(),
        modified_ns: i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec()),
        size: stat.size(),
    })
}
