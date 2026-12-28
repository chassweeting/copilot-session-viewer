//! A small cell buffer with curses-like drawing, independent of the terminal.

use std::io;
use std::time::{Duration, Instant};

use crate::text::{char_width, safe_display};

pub type Attr = u16;
pub const REVERSE: Attr = 1;
pub const BOLD: Attr = 2;
pub const DIM: Attr = 4;
pub const CYAN: Attr = 8;
pub const YELLOW: Attr = 16;
pub const BLUE: Attr = 32;
pub const MAGENTA: Attr = 64;
pub const GREEN: Attr = 128;
pub const ORANGE: Attr = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Left,
    Right,
    Up,
    Down,
    ShiftUp,
    ShiftDown,
    PageUp,
    PageDown,
    /// The read timed out, the terminal was resized, or the key is unused.
    Tick,
}

impl Key {
    /// The row that this key selects in a list, if it is a movement key.
    pub fn select(self, selected: usize, rows: usize) -> Option<usize> {
        const JUMP: usize = 10;
        let last = rows.checked_sub(1)?;
        let row = match self {
            Key::Up | Key::Char('k') => selected.saturating_sub(1),
            Key::Down | Key::Char('j') => selected + 1,
            Key::ShiftUp => selected.saturating_sub(JUMP),
            Key::ShiftDown => selected + JUMP,
            Key::Char('g') => 0,
            Key::Char('G') => last,
            _ => return None,
        };
        Some(row.min(last))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Empty for the second half of a wide character.
    pub text: String,
    pub attr: Attr,
}

/// A blank cell.
impl Default for Cell {
    fn default() -> Self {
        Cell {
            text: " ".into(),
            attr: 0,
        }
    }
}

pub trait Terminal {
    /// Rows, then columns.
    fn size(&mut self) -> io::Result<(usize, usize)>;
    fn draw(&mut self, rows: &[Vec<Cell>]) -> io::Result<()>;
    fn read_key(&mut self, timeout: Option<Duration>) -> io::Result<Key>;
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub struct Screen<'t> {
    terminal: &'t mut dyn Terminal,
    rows: Vec<Vec<Cell>>,
    pub height: usize,
    pub width: usize,
}

impl<'t> Screen<'t> {
    pub fn new(terminal: &'t mut dyn Terminal) -> io::Result<Self> {
        let mut screen = Screen {
            terminal,
            rows: Vec::new(),
            height: 0,
            width: 0,
        };
        screen.erase()?;
        Ok(screen)
    }

    /// Adopt the current terminal size, keeping what still fits.
    fn fit(&mut self) -> io::Result<()> {
        (self.height, self.width) = self.terminal.size()?;
        self.rows.resize_with(self.height, Vec::new);
        for row in &mut self.rows {
            row.resize_with(self.width, Cell::default);
        }
        Ok(())
    }

    pub fn erase(&mut self) -> io::Result<()> {
        self.rows.clear();
        self.fit()
    }

    fn put(&mut self, y: usize, text: &str, limit: usize, attr: Attr) {
        let Some(row) = self.rows.get_mut(y) else {
            return;
        };
        let limit = limit.min(row.len());
        let mut x = 0;
        for c in safe_display(text).chars() {
            let size = char_width(c);
            if size == 0 {
                if let Some(cell) = row[..x].iter_mut().rfind(|cell| !cell.text.is_empty()) {
                    cell.text.push(c);
                }
                continue;
            }
            if x + size > limit {
                break;
            }
            for (i, cell) in row[x..x + size].iter_mut().enumerate() {
                let text = if i == 0 { c.into() } else { String::new() };
                *cell = Cell { text, attr };
            }
            x += size;
        }
    }

    /// Draw a line, leaving the last column free.
    pub fn line(&mut self, y: usize, text: &str, attr: Attr) {
        self.put(y, text, self.width.saturating_sub(1), attr);
    }

    /// Draw a line `up` rows above the bottom edge, where 1 is the last row.
    pub fn bottom_line(&mut self, up: usize, text: &str) {
        if let Some(y) = self.height.checked_sub(up) {
            self.line(y, text, 0);
        }
    }

    /// Replace the last row, clearing what was there.
    pub fn replace_last_line(&mut self, text: &str) {
        if let Some(row) = self.rows.last_mut() {
            row.fill_with(Cell::default);
        }
        self.bottom_line(1, text);
    }

    pub fn rule(&mut self, y: usize) {
        self.put(y, &"─".repeat(self.width), self.width, 0);
    }

    /// Restyle cells that have already been drawn.
    pub fn style(&mut self, y: usize, x: usize, count: usize, attr: Attr) {
        if let Some(row) = self.rows.get_mut(y) {
            for cell in row.iter_mut().skip(x).take(count) {
                cell.attr = attr;
            }
        }
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        self.terminal.draw(&self.rows)
    }

    pub fn read_key(&mut self, timeout: Option<Duration>) -> io::Result<Key> {
        self.terminal.read_key(timeout)
    }

    pub fn now(&self) -> Instant {
        self.terminal.now()
    }
}
