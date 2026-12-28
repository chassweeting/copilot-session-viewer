//! The input list for one session.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use crate::detail::DetailState;
use crate::picker::workspace_metadata;
use crate::screen::{BOLD, CYAN, DIM, Key, REVERSE, Screen, YELLOW};
use crate::search::{Edit, SearchField};
use crate::session::{ChildCache, Input, Snapshot, child_row, refresh_snapshot, session_elapsed};
use crate::table::{
    Order, RowStyle, Status, draw_breadcrumb, footer, order_inputs, table_header, table_layout,
    table_row, table_values, tool_status,
};
use crate::text::{casefold, cell_width, char_len, file_name, parent_name};

pub const REFRESH: Duration = Duration::from_secs(2);

struct Row {
    /// Position among the inputs; children have none.
    number: Option<usize>,
    prefix: &'static str,
    item: Rc<Input>,
    /// Index of the row for the input that this row belongs to.
    parent: usize,
}

/// The line and text of a row, which find it again after the rows change.
type Anchor = Option<(usize, String)>;

fn anchor_of(row: Option<&Row>) -> Anchor {
    row.map(|row| (row.item.line, row.item.text.clone()))
}

/// A search being typed, and what to restore if it is cancelled.
struct Search {
    field: SearchField,
    query: String,
    anchor: Anchor,
}

struct Browser<'a> {
    path: &'a Path,
    snapshot: Snapshot,
    route: Vec<String>,
    selected: usize,
    offset: usize,
    query: String,
    order: Order,
    /// Inputs whose children are shown, by log line.
    expanded: HashSet<usize>,
    children: ChildCache,
}

impl Browser<'_> {
    fn linked(&mut self, parent: &Input) -> Vec<Rc<Input>> {
        parent
            .children
            .iter()
            .map(|launch| child_row(self.path, launch, &mut self.children))
            .collect()
    }

    fn rows(&mut self) -> Vec<Row> {
        let needle = casefold(&self.query);
        let mut inputs = self.snapshot.inputs.clone();
        inputs.retain(|item| {
            let names = [item.models.as_slice(), &item.skills].concat().join(" ");
            needle.is_empty() || casefold(&format!("{} {names}", item.text)).contains(&needle)
        });
        order_inputs(&mut inputs, self.order);
        let has_tree = inputs.iter().any(|item| !item.children.is_empty());
        let mut rows = Vec::new();
        for (n, item) in inputs.into_iter().enumerate() {
            let parent = rows.len();
            let open = self.expanded.contains(&item.line);
            let children = if open { self.linked(&item) } else { Vec::new() };
            rows.push(Row {
                number: Some(n + 1),
                prefix: match (item.children.is_empty(), open) {
                    (true, _) if has_tree => "   ",
                    (true, _) => "",
                    (false, true) => "▾  ",
                    (false, false) => "▸  ",
                },
                item,
                parent,
            });
            let last = children.len();
            for (i, item) in children.into_iter().enumerate() {
                rows.push(Row {
                    number: None,
                    prefix: if i + 1 == last { "└─ " } else { "├─ " },
                    item,
                    parent,
                });
            }
        }
        rows
    }

    /// The input that followed this one in the log.
    fn next_input(&self, row: &Row) -> Option<Rc<Input>> {
        row.number?;
        let inputs = &self.snapshot.inputs;
        inputs
            .iter()
            .find(|item| item.line > row.item.line)
            .cloned()
    }

    fn draw_table(&mut self, screen: &mut Screen, rows: &[Row]) {
        let (height, width) = (screen.height, screen.width);
        let count = rows.iter().filter(|row| row.number.is_some()).count();
        let mut summary = format!(
            "{count}/{} inputs | sort: {}",
            self.snapshot.inputs.len(),
            self.order.name()
        );
        if !self.query.is_empty() {
            summary += &format!(" | search: {}", self.query);
        }
        draw_breadcrumb(screen, &self.route, "");
        screen.line(2, &summary, 0);
        let items: Vec<Rc<Input>> = rows.iter().map(|row| row.item.clone()).collect();
        let layout = table_layout(&items, width);
        let mut time_width = 0;
        if let Some(layout) = &layout {
            let tree = rows.iter().any(|row| !row.prefix.is_empty());
            screen.line(3, &table_header(layout, tree), 0);
        } else {
            let times = items.iter().map(|item| char_len(&table_values(item)[8]));
            time_width = times.max().unwrap_or(0);
            screen.line(3, "Input and elapsed time (widen terminal for metrics)", 0);
        }
        let visible = height.saturating_sub(6).max(1);
        self.offset = self
            .offset
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(visible));
        let mut notes = Vec::new();
        for (index, row) in rows.iter().enumerate().skip(self.offset).take(visible) {
            let y = index - self.offset + 4;
            let statuses = self.statuses(row);
            let status = statuses.first().map_or(' ', |status| status.marker);
            let mut attr = 0;
            if index == self.selected {
                attr = REVERSE;
                notes = statuses.iter().map(|status| status.text.clone()).collect();
                if cell_width(&notes.join(" | ")) + " | Right expand".len() >= width {
                    notes = statuses.into_iter().map(|status| status.compact).collect();
                }
            }
            let mut number = row.number.map(|n| n.to_string()).unwrap_or_default();
            if layout.is_none() {
                number = format!("{number:size$}", size = count.to_string().len());
            }
            let style = RowStyle {
                branch: row.prefix,
                status,
                time_width,
            };
            let text = table_row(&number, &row.item, width, layout.as_ref(), &style);
            screen.line(y, &text, attr);
            let x = layout.map_or(number.len() + 2, |layout| layout[0] + 1);
            if status != ' ' && x + 1 < width {
                let style = if status == '!' { YELLOW | BOLD } else { DIM };
                screen.style(y, x, 1, attr | style);
            }
            let marker = row.prefix.trim_end();
            let shown: String = text.chars().skip(x + 2).collect();
            if !marker.is_empty() && shown.starts_with(marker) && x + 2 + char_len(marker) < width {
                let style = if row.item.child.is_some() { DIM } else { BOLD };
                screen.style(y, x + 2, char_len(marker), attr | CYAN | style);
            }
        }
        if self.snapshot.unassigned > 0 {
            let count = self.snapshot.unassigned;
            screen.bottom_line(
                2,
                &format!("{count} relevant records could not be attributed."),
            );
        }
        screen.bottom_line(1, &self.hint(rows, &notes, width));
    }

    /// Problems in a row and in its children, most severe first.
    fn statuses(&mut self, row: &Row) -> Vec<Status> {
        let (own, short) = if row.item.child.is_some() {
            ("this child", "child")
        } else {
            ("this input", "input")
        };
        let children = self.linked(&row.item);
        let (theirs, short_theirs) = if children.len() == 1 {
            ("a child", "child")
        } else {
            ("children", "children")
        };
        let mut statuses = vec![
            tool_status(std::slice::from_ref(&row.item), own, short),
            tool_status(&children, theirs, short_theirs),
        ];
        statuses.retain(|status| !status.text.is_empty());
        statuses.sort_by_key(|status| status.marker != '!');
        statuses
    }

    fn hint(&self, rows: &[Row], notes: &[String], width: usize) -> String {
        let (mut tree, mut timing, mut enter) = ("", "", "");
        if let Some(row) = rows.get(self.selected) {
            let elapsed = session_elapsed(&row.item);
            if elapsed.marker == '×' {
                timing = "× Interrupted";
            } else if elapsed.label.starts_with('≥') {
                timing = "≥ Last linked activity";
            }
            tree = "Right details";
            if !row.item.children.is_empty() {
                enter = "Enter input details";
                if !self.expanded.contains(&row.item.line) {
                    tree = "Right show children";
                    let used: usize = notes.iter().map(|note| cell_width(note) + 3).sum();
                    if used + tree.len() >= width {
                        tree = "Right expand";
                    }
                }
            }
        }
        let mut parts: Vec<&str> = notes.iter().map(String::as_str).collect();
        parts.extend([
            tree,
            timing,
            enter,
            "Left back",
            "q Quit",
            "Up/down move",
            "/ Search",
            "Sort: o original, t tokens, d duration, r requests, c tools",
            "Shift+Up/Down 10 rows",
            "g/G ends",
        ]);
        footer(width.saturating_sub(1), &parts)
    }

    fn sort(&mut self, order: Order) {
        self.order = order;
        self.selected = 0;
        self.offset = 0;
    }
}

/// Browse one session until the reader leaves it.
pub fn browse(
    screen: &mut Screen,
    snapshot: Snapshot,
    path: &Path,
    route: Option<Vec<String>>,
) -> io::Result<()> {
    let route = route.unwrap_or_else(|| {
        let path_text = path.to_string_lossy();
        let (metadata, _) = workspace_metadata(&path.with_file_name("workspace.yaml"));
        let first = snapshot.inputs.first().map(|item| item.text.clone());
        let title = metadata
            .name
            .filter(|name| !name.is_empty())
            .or(first)
            .unwrap_or_else(|| parent_name(&path_text).into());
        vec![if title.is_empty() {
            file_name(&path_text).into()
        } else {
            title
        }]
    });
    let mut browser = Browser {
        path,
        snapshot,
        route,
        selected: 0,
        offset: 0,
        query: String::new(),
        order: Order::Chronological,
        expanded: HashSet::new(),
        children: ChildCache::new(),
    };
    let mut detail: Option<DetailState> = None;
    // A child session opened from the details page, by launch line.
    let mut visited: Option<(usize, DetailState)> = None;
    let mut anchor: Anchor = None;
    let mut search: Option<Search> = None;
    let mut refresh_warning = String::new();
    let mut key = Key::Tick;
    let mut refreshed = screen.now();
    // Whether to look for the anchor because its row may have moved.
    let mut moved = false;
    loop {
        // Reading a large live log takes time, so limit how often keys can cause
        // it, and wait for a pause in typing.
        let due = screen.now().duration_since(refreshed) >= REFRESH;
        if due && (search.is_none() || key == Key::Tick) {
            refresh_warning.clear();
            match refresh_snapshot(path, browser.snapshot.signature) {
                Ok(Some(snapshot)) => {
                    browser.snapshot = snapshot;
                    moved = true;
                }
                Ok(None) => {}
                Err(warning) => refresh_warning = warning,
            }
            refreshed = screen.now();
        }
        let rows = browser.rows();
        if std::mem::take(&mut moved)
            && let Some((line, text)) = &anchor
        {
            let same = |row: &Row| row.item.line == *line && row.item.text == *text;
            if let Some(index) = rows.iter().position(same) {
                browser.selected = index;
            } else {
                browser.selected = 0;
                browser.offset = 0;
                detail = None;
            }
        }
        browser.selected = browser.selected.min(rows.len().saturating_sub(1));
        screen.erase()?;
        let mut page = None;
        if let (Some(state), Some(row)) = (&mut detail, rows.get(browser.selected)) {
            let (width, height) = (screen.width, screen.height);
            let children = browser.linked(&row.item);
            let child = visited
                .as_ref()
                .and_then(|(line, _)| children.iter().find(|child| child.line == *line));
            if child.is_none() {
                visited = None;
            }
            let mut route = browser.route.clone();
            route.push(match row.number {
                Some(n) => format!("Input {n}: {}", row.item.text),
                None => row.item.text.clone(),
            });
            let (state, built) = match (&mut visited, child) {
                (Some((_, state)), Some(child)) => {
                    route.push(child.text.clone());
                    let built = state.build(child, None, &[], width, height);
                    (state, built)
                }
                _ => {
                    let next = browser.next_input(row);
                    let built = state.build(&row.item, next.as_deref(), &children, width, height);
                    (state, built)
                }
            };
            route.extend(built.inspected.clone());
            draw_breadcrumb(screen, &route, "");
            let hint = state.draw(&built, screen);
            if refresh_warning.is_empty() {
                screen.bottom_line(2, "Local log only; text may contain sensitive data.");
            }
            screen.bottom_line(1, &hint);
            page = Some(built);
        } else {
            detail = None;
            visited = None;
            browser.draw_table(screen, &rows);
        }
        if !refresh_warning.is_empty() {
            screen.bottom_line(
                2,
                &format!("{refresh_warning:<width$}", width = screen.width),
            );
        }
        if let Some(search) = &search {
            search.field.draw(screen);
        }
        screen.refresh()?;
        let timeout = if search.is_some() {
            REFRESH
        } else {
            REFRESH.saturating_sub(screen.now().duration_since(refreshed))
        };
        key = screen.read_key(Some(timeout))?;
        if let Some(typing) = &mut search {
            match (typing.field.handle(key), key) {
                (Edit::Changed, _) => {
                    browser.query = typing.field.query();
                    browser.selected = 0;
                    browser.offset = 0;
                    anchor = None;
                    continue;
                }
                (Edit::Accepted, _) => search = None,
                (Edit::Cancelled, _) => {
                    browser.query = std::mem::take(&mut typing.query);
                    anchor = typing.anchor.take();
                    moved = true;
                    search = None;
                    continue;
                }
                (Edit::Unused, _) => {
                    if let Some(row) = key.select(browser.selected, rows.len()) {
                        browser.selected = row;
                    }
                }
            }
        } else if let (Some((_, state)), Some(page)) = (&mut visited, &page) {
            if !state.handle(key, page) {
                visited = None;
            }
        } else if let (Some(state), Some(page)) = (&mut detail, &page) {
            if let Some(line) = state.opens_child(key, page) {
                visited = Some((line, DetailState::default()));
            } else if !state.handle(key, page) {
                detail = None;
            }
        } else {
            let row = rows.get(browser.selected);
            match (key, row) {
                (Key::Char('q') | Key::Esc, _) | (Key::Left, None) => return Ok(()),
                (Key::Left, Some(row)) => {
                    if row.parent != browser.selected {
                        browser.selected = row.parent;
                    } else if !browser.expanded.remove(&row.item.line) {
                        return Ok(());
                    }
                }
                (Key::Right, Some(row))
                    if !row.item.children.is_empty()
                        && !browser.expanded.contains(&row.item.line) =>
                {
                    browser.expanded.insert(row.item.line);
                }
                (Key::Right | Key::Enter, Some(_)) => detail = Some(DetailState::default()),
                (Key::Char('/'), _) => {
                    search = Some(Search {
                        field: SearchField::new(&browser.query),
                        query: browser.query.clone(),
                        anchor: anchor_of(row),
                    });
                }
                (Key::Char('o'), _) => browser.sort(Order::Chronological),
                (Key::Char('t'), _) => browser.sort(Order::Tokens),
                (Key::Char('d'), _) => browser.sort(Order::Elapsed),
                (Key::Char('r'), _) => browser.sort(Order::Requests),
                (Key::Char('c'), _) => browser.sort(Order::Tools),
                _ => {
                    if let Some(row) = key.select(browser.selected, rows.len()) {
                        browser.selected = row;
                    }
                }
            }
        }
        anchor = anchor_of(rows.get(browser.selected));
    }
}
