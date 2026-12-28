//! The interactive terminal: raw mode, drawing and key decoding.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::screen::{
    Attr, BLUE, BOLD, CYAN, Cell, DIM, GREEN, Key, MAGENTA, ORANGE, REVERSE, Terminal, YELLOW,
};
use crate::sys;

/// How often to look for a resize while waiting for a key.
const RESIZE_CHECK: Duration = Duration::from_millis(100);
/// How long the rest of an escape sequence may take to arrive.
const ESCAPE_DELAY: Duration = Duration::from_millis(25);

pub struct Tty {
    input: File,
    /// Bytes read but not yet decoded.
    pending: Vec<u8>,
    saved_mode: String,
    size: (usize, usize),
    shown: Vec<Vec<Cell>>,
}

fn stty(args: &[&str]) -> io::Result<String> {
    let output = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("stty: {}", reason.trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

fn write_out(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

fn enter() -> io::Result<()> {
    stty(&["raw", "-echo"])?;
    // Alternate screen, cursor hidden, cleared.
    write_out("\x1b[?1049h\x1b[?25l\x1b[2J")
}

fn leave(saved_mode: &str) {
    let _ = write_out("\x1b[0m\x1b[?25h\x1b[?1049l");
    let _ = stty(&[saved_mode]);
}

impl Tty {
    pub fn new() -> io::Result<Self> {
        let saved_mode = stty(&["-g"])?;
        let tty = Tty {
            input: File::from(io::stdin().as_fd().try_clone_to_owned()?),
            pending: Vec::new(),
            saved_mode: saved_mode.clone(),
            size: sys::window_size()?,
            shown: Vec::new(),
        };
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            leave(&saved_mode);
            report(info);
        }));
        enter()?;
        Ok(tty)
    }

    fn suspend(&mut self) -> io::Result<()> {
        leave(&self.saved_mode);
        sys::suspend();
        self.shown.clear();
        enter()
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut buffer = [0; 1024];
        let count = self.input.read(&mut buffer)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the terminal was closed",
            ));
        }
        self.pending.extend_from_slice(&buffer[..count]);
        Ok(())
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        leave(&self.saved_mode);
    }
}

fn sgr(attr: Attr) -> String {
    let mut code = String::from("\x1b[0");
    for (flag, value) in [
        (BOLD, ";1"),
        (DIM, ";2"),
        (REVERSE, ";7"),
        (YELLOW, ";33"),
        (CYAN, ";36"),
        (BLUE, ";34"),
        (MAGENTA, ";35"),
        (GREEN, ";32"),
        // The basic colours have no orange, so this comes from the 256.
        (ORANGE, ";38;5;208"),
    ] {
        if attr & flag != 0 {
            code.push_str(value);
        }
    }
    code + "m"
}

/// The escape codes and text that turn `shown` into `rows`.
fn render(shown: &[Vec<Cell>], rows: &[Vec<Cell>]) -> String {
    let mut out = String::new();
    let blank = Cell::default();
    for (y, row) in rows.iter().enumerate() {
        if shown.get(y) == Some(row) {
            continue;
        }
        out += &format!("\x1b[{};1H", y + 1);
        let used = row.iter().rposition(|cell| *cell != blank);
        let used = used.map_or(0, |x| x + 1);
        let mut attr = 0;
        for cell in &row[..used] {
            if cell.attr != attr {
                attr = cell.attr;
                out += &sgr(attr);
            }
            out += &cell.text;
        }
        if attr != 0 {
            out += &sgr(0);
        }
        if used < row.len() {
            out += "\x1b[K";
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum Decoded {
    Key(Key),
    Interrupt,
    Suspend,
    /// More bytes are needed.
    Incomplete,
}

/// Decode the key at the start of `bytes`, and how many bytes it used.
fn decode(bytes: &[u8]) -> (Decoded, usize) {
    let key = |key| (Decoded::Key(key), 1);
    match bytes[0] {
        0x03 => (Decoded::Interrupt, 1),
        0x1a => (Decoded::Suspend, 1),
        b'\r' | b'\n' => key(Key::Enter),
        b'\t' => key(Key::Tab),
        0x08 | 0x7f => key(Key::Backspace),
        0x1b => decode_escape(bytes),
        0..0x20 => key(Key::Tick),
        first => {
            let size = match first {
                0xF0.. => 4,
                0xE0.. => 3,
                0xC0.. => 2,
                _ => 1,
            };
            if bytes.len() < size {
                return (Decoded::Incomplete, bytes.len());
            }
            let text = std::str::from_utf8(&bytes[..size]).ok();
            match text.and_then(|text| text.chars().next()) {
                Some(c) => (Decoded::Key(Key::Char(c)), size),
                None => key(Key::Tick),
            }
        }
    }
}

fn decode_escape(bytes: &[u8]) -> (Decoded, usize) {
    let introducer = match bytes.get(1) {
        None => return (Decoded::Incomplete, 1),
        Some(b @ (b'[' | b'O')) => *b,
        Some(0x1b) => return (Decoded::Key(Key::Esc), 1),
        // Alt with another key is not used.
        Some(_) => return (Decoded::Key(Key::Tick), 2),
    };
    let body = &bytes[2..];
    let Some(end) = body.iter().position(|b| (0x40..0x7f).contains(b)) else {
        return (Decoded::Incomplete, bytes.len());
    };
    let params = String::from_utf8_lossy(&body[..end]);
    let shift = params.ends_with(";2");
    let key = match (body[end], &*params) {
        (b'A', _) if shift => Key::ShiftUp,
        (b'B', _) if shift => Key::ShiftDown,
        (b'A', _) => Key::Up,
        (b'B', _) => Key::Down,
        (b'C', _) => Key::Right,
        (b'D', _) => Key::Left,
        (b'Z', _) => Key::BackTab,
        (b'M', _) if introducer == b'O' => Key::Enter,
        (b'~', "5") => Key::PageUp,
        (b'~', "6") => Key::PageDown,
        _ => Key::Tick,
    };
    (Decoded::Key(key), end + 3)
}

impl Terminal for Tty {
    fn size(&mut self) -> io::Result<(usize, usize)> {
        self.size = sys::window_size()?;
        Ok(self.size)
    }

    fn draw(&mut self, rows: &[Vec<Cell>]) -> io::Result<()> {
        let mut clear = "";
        if self.shown.len() != rows.len()
            || self.shown.first().map(Vec::len) != rows.first().map(Vec::len)
        {
            clear = "\x1b[2J";
            self.shown.clear();
        }
        let changes = render(&self.shown, rows);
        if clear.is_empty() && changes.is_empty() {
            return Ok(());
        }
        // Ask for the frame to be shown at once, where that is supported.
        write_out(&format!("\x1b[?2026h{clear}{changes}\x1b[?2026l"))?;
        self.shown = rows.to_vec();
        Ok(())
    }

    fn read_key(&mut self, timeout: Option<Duration>) -> io::Result<Key> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        while self.pending.is_empty() {
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            let wait = left.map_or(RESIZE_CHECK, |left| left.min(RESIZE_CHECK));
            if sys::input_ready(wait)? {
                self.fill()?;
            } else if left.is_some_and(|left| left <= wait) || sys::window_size()? != self.size {
                return Ok(Key::Tick);
            }
        }
        let (decoded, used) = loop {
            let (decoded, used) = decode(&self.pending);
            if decoded != Decoded::Incomplete {
                break (decoded, used);
            }
            if !sys::input_ready(ESCAPE_DELAY)? {
                let key = if self.pending == [0x1b] {
                    Key::Esc
                } else {
                    Key::Tick
                };
                break (Decoded::Key(key), used);
            }
            self.fill()?;
        };
        self.pending.drain(..used);
        match decoded {
            Decoded::Key(key) => Ok(key),
            Decoded::Suspend => self.suspend().map(|()| Key::Tick),
            _ => Err(io::ErrorKind::Interrupted.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_keys_from_terminal_bytes() {
        let cases: [(&[u8], Key, usize); 12] = [
            (b"\x1b[Aq", Key::Up, 3),
            (b"\x1bOB", Key::Down, 3),
            (b"\x1b[1;2A", Key::ShiftUp, 6),
            (b"\x1b[1;2B", Key::ShiftDown, 6),
            (b"\x1b[5~", Key::PageUp, 4),
            (b"\x1b[Z", Key::BackTab, 3),
            (b"\x1b[3~", Key::Tick, 4),
            (b"\x1b\x1b", Key::Esc, 1),
            (b"\x1bx", Key::Tick, 2),
            (b"\r", Key::Enter, 1),
            (b"\x7f", Key::Backspace, 1),
            ("界x".as_bytes(), Key::Char('界'), 3),
        ];
        for (bytes, key, used) in cases {
            assert_eq!(decode(bytes), (Decoded::Key(key), used), "{bytes:?}");
        }
        for partial in [&b"\x1b"[..], b"\x1b[1;", &"界".as_bytes()[..2]] {
            assert_eq!(decode(partial), (Decoded::Incomplete, partial.len()));
        }
    }

    #[test]
    fn redraws_only_changed_rows() {
        let row = |text: &str, attr| -> Vec<Cell> {
            let cell = |c: char| Cell {
                text: c.into(),
                attr,
            };
            text.chars().map(cell).collect()
        };
        let before = [row("same", 0), row("old ", 0)];
        let after = [row("same", 0), row("new ", REVERSE)];
        assert_eq!(render(&before, &after), "\x1b[2;1H\x1b[0;7mnew \x1b[0m");
        assert_eq!(render(&after, &after), "");
    }
}
