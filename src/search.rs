//! The search field on the bottom row, which filters a list as you type.

use crate::screen::{Key, Screen};
use crate::text::{cell_width, char_len, is_printable, safe_text};

const LABEL: &str = "Search (Enter keeps, Esc cancels): ";

pub enum Edit {
    Changed,
    Accepted,
    Cancelled,
    /// The key does not edit text, so the list may use it.
    Unused,
}

pub struct SearchField {
    text: Vec<char>,
}

impl SearchField {
    pub fn new(query: &str) -> Self {
        Self {
            text: query.chars().collect(),
        }
    }

    pub fn query(&self) -> String {
        safe_text(&self.text.iter().collect::<String>())
    }

    pub fn handle(&mut self, key: Key) -> Edit {
        match key {
            Key::Enter => return Edit::Accepted,
            Key::Esc => return Edit::Cancelled,
            Key::Backspace if !self.text.is_empty() => {
                self.text.pop();
            }
            Key::Char(c) if is_printable(c) => self.text.push(c),
            _ => return Edit::Unused,
        }
        Edit::Changed
    }

    /// Draw over the last row, keeping the end of a long entry in view.
    pub fn draw(&self, screen: &mut Screen) {
        let label = if char_len(LABEL) + 4 < screen.width {
            LABEL
        } else {
            "/ "
        };
        let room = screen.width.saturating_sub(char_len(label) + 1).max(1);
        let mut start = self.text.len().saturating_sub(room);
        let mut tail: String = self.text[start..].iter().collect();
        while cell_width(&tail) > room {
            start += 1;
            tail = self.text[start..].iter().collect();
        }
        screen.replace_last_line(&format!("{label}{tail}"));
    }
}
