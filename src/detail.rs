//! The detail page for one input or child session.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use crate::call::Call;
use crate::event::{elapsed, iso_format};
use crate::pattern::re;
use crate::screen::{Attr, BOLD, DIM, Key, REVERSE, Screen, YELLOW};
use crate::session::{Child, Input, session_elapsed};
use crate::table::{CALL_COLUMNS, CallLayout, call_layout, call_rows, footer, hang};
use crate::text::{
    cell_width, char_len, expand_tabs, file_name, number, parent_name, safe_display, seconds,
    shorten, split_lines, wrap_cells, wrap_words,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Conclusion,
    Metadata,
}

/// A call whose evidence can be shown, as its first row and log line.
type Target = (usize, usize);

/// What the reader has opened, and where they are.
#[derive(Default)]
pub struct DetailState {
    offset: usize,
    cursor: usize,
    /// Turns that are expanded, by the log line of their first call.
    open_turns: HashSet<usize>,
    inspection: Option<Target>,
    sections: HashSet<Section>,
}

/// The rendered page, with what each line belongs to.
#[derive(Default)]
pub struct Page {
    pub lines: Vec<String>,
    /// Label of the call being inspected, for the breadcrumb.
    pub inspected: Option<String>,
    turn_at: HashMap<usize, usize>,
    turn_headers: HashMap<usize, usize>,
    inspect_at: HashMap<usize, Target>,
    section_at: HashMap<usize, Section>,
    /// Lines inside an opened item, and the line that opened it.
    enclosing: HashMap<usize, usize>,
    focus_stops: Vec<usize>,
    heading_stops: Vec<usize>,
    warning_rows: HashSet<usize>,
    /// Column and length of dimmed text.
    muted: HashMap<usize, Vec<(usize, usize)>>,
    visible: usize,
}

struct Builder<'a> {
    page: Page,
    item: &'a Input,
    state: &'a DetailState,
    available: usize,
}

fn reviewer_title(item: &Input, child: &Child) -> String {
    let mut status = String::from(if item.end.is_some() {
        "Completed"
    } else {
        "End not recorded"
    });
    let mut span = item.elapsed();
    if span.is_some() {
        status += " · ";
    } else {
        span = elapsed(item.start, item.last);
        if span.is_some() {
            status += " · Observed for ";
        }
    }
    if let Some(span) = span {
        let total = span.round_ties_even() as u64;
        status += &format!("{}m {:02}s", total / 60, total % 60);
    }
    let suffix = format!(" ({})", &child.session[..8.min(child.session.len())]);
    let name = item.text.strip_suffix(&suffix).unwrap_or(&item.text);
    format!("{name}   {status}")
}

fn or<'a>(text: &'a str, fallback: &'a str) -> &'a str {
    if text.is_empty() { fallback } else { text }
}

fn request_count(item: &Input) -> String {
    if item.usage.is_empty() {
        "?".into()
    } else {
        item.usage.len().to_string()
    }
}

fn reviewer_metadata(item: &Input, child: &Child) -> Vec<String> {
    let mut lines = vec![
        format!("Session: {}", child.session),
        format!("Parent launch: L{}", item.line),
        format!("Started: {}", iso_format(item.start)),
        format!("Ended: {}", iso_format(item.end)),
        format!(
            "Models: {}   Requests: {}",
            or(&item.models.join(", "), "?"),
            request_count(item)
        ),
        format!(
            "Tokens in/out: {} / {}",
            number(item.total(|u| u.input)),
            number(item.total(|u| u.output))
        ),
        format!(
            "Cache read/write: {} / {}",
            number(item.total(|u| u.cache_read)),
            number(item.total(|u| u.cache_write))
        ),
        format!("Skills: {}", or(&item.skills.join(", "), "none recorded")),
    ];
    if item.end.is_some()
        && item.last != item.end
        && let Some(span) = elapsed(item.start, item.last)
    {
        lines.push(format!("Observed log span: {}", seconds(Some(span))));
    }
    lines
}

fn detail_lines(item: &Input) -> Vec<String> {
    let timing = session_elapsed(item);
    vec![
        format!("Models: {}", or(&item.models.join(", "), "unknown")),
        format!(
            "Recorded model usage records (requests): {}",
            request_count(item)
        ),
        format!(
            "Input tokens: {}   Output tokens: {}",
            number(item.total(|u| u.input)),
            number(item.total(|u| u.output))
        ),
        format!(
            "Cache read tokens: {}   Cache write tokens: {}",
            number(item.total(|u| u.cache_read)),
            number(item.total(|u| u.cache_write))
        ),
        format!(
            "Tool starts: {}   Skills: {}",
            item.tools.len(),
            or(&item.skills.join(", "), "none recorded")
        ),
        format!("Elapsed: {} · {}", timing.label, timing.explanation),
        String::new(),
        "Usage counts are recorded API usage events, not guaranteed complete request counts."
            .into(),
        "Tokens are summed per request; cached tokens are shown separately, not added.".into(),
        "Tool success is a tool outcome, not proof that a command or test passed.".into(),
        "Tool durations may overlap; do not sum them to calculate elapsed time.".into(),
        "Only this log is included; child-agent logs are not attributed.".into(),
    ]
}

/// Why a call ended as it did, with the log lines that show it.
fn evidence(call: &Call) -> String {
    let label = call.outcome_label();
    let reason = if label.starts_with('✓') && call.outcome.contains("exit 0") {
        "Command reported success"
    } else if !call.diagnostic.is_empty() {
        &call.diagnostic
    } else if !call.issue.is_empty() {
        &call.issue
    } else if call.flagged && call.outcome.contains("exit ") {
        "No specific cause identified in the log"
    } else {
        &label
    };
    let mut info = format!("{}: {reason}", call.source_lines());
    if call.flagged && call.name == "view" {
        info += &format!(" · {}", call.label);
    }
    if let Some(code) = call.exit_code() {
        info += &format!(" (exit code {code})");
    }
    if let Some(line) = call.retry_line {
        info += &format!(". {} at L{line}.", call.resolution);
    } else if call.retry_key.is_some() {
        info += ". No matching successful retry recorded.";
    }
    info
}

fn call_marker(call: &Call) -> char {
    match (call.flagged, call.end_line) {
        (true, _) => '!',
        (false, None) => '?',
        _ => ' ',
    }
}

impl Builder<'_> {
    fn next(&self) -> usize {
        self.page.lines.len()
    }

    fn push(&mut self, line: impl Into<String>) {
        self.page.lines.push(line.into());
    }

    fn wrap(&mut self, text: &str) {
        self.page.lines.extend(wrap_cells(text, self.available));
    }

    fn enclose(&mut self, rows: Range<usize>, owner: usize) {
        self.page.enclosing.extend(rows.map(|row| (row, owner)));
    }

    fn heading(&mut self, title: &str) {
        if self.page.lines.last().is_some_and(|line| !line.is_empty()) {
            self.push("");
        }
        self.page.heading_stops.push(self.next());
        let title = wrap_words(&title.to_uppercase(), self.available);
        self.page.lines.extend(title);
    }

    /// Start a collapsible section; returns whether it is open.
    fn section(&mut self, section: Section, label: &str) -> bool {
        let row = self.next();
        let open = self.state.sections.contains(&section);
        self.page.focus_stops.push(row);
        self.page.section_at.insert(row, section);
        self.push(format!("{} {label}", if open { '▾' } else { '▸' }));
        open
    }

    fn call(&mut self, rows: Vec<String>, call: &Call, evidence_indent: usize) {
        let start = self.next();
        let target = (start, call.line);
        self.page.focus_stops.push(start);
        self.page.lines.extend(rows);
        let end = self.next();
        self.page
            .inspect_at
            .extend((start..end).map(|row| (row, target)));
        if self.state.inspection != Some(target) {
            return;
        }
        self.page.inspected = Some(or(&call.label, &call.name).into());
        let indent = evidence_indent.min(self.available.saturating_sub(2));
        let chunks = wrap_cells(&evidence(call), (self.available - indent).max(2));
        for chunk in chunks {
            self.push(" ".repeat(indent) + &chunk);
        }
        self.enclose(end..self.next(), start);
    }

    fn warnings(&mut self) {
        let item = self.item;
        if item.tools.is_empty() {
            return;
        }
        let outstanding: Vec<&Call> = item
            .tools
            .iter()
            .filter(|call| call.flagged || call.end_line.is_none())
            .collect();
        if outstanding.is_empty() {
            self.push("No outstanding tool warnings");
            return;
        }
        self.heading("Outstanding tool warnings");
        for call in outstanding {
            if call.flagged {
                self.page.warning_rows.insert(self.next());
            }
            let outcome = call.outcome_label();
            let place = format!("{} L{}", call_marker(call), call.line);
            let title = if call.flagged && call.name == "view" && outcome == "Failed" {
                let (name, folder) = (file_name(&call.label), parent_name(&call.label));
                let separator = if folder.is_empty() { "" } else { "/" };
                format!("{place}  Could not read {folder}{separator}{name}")
            } else {
                format!("{place}  {outcome} · {}", call.label)
            };
            self.call(wrap_cells(&title, self.available.max(2)), call, 2);
        }
    }

    fn child_summary(&mut self, child: &Child) {
        let item = self.item;
        if child.conclusion.is_empty() {
            self.push("No final child statement recorded.");
        } else {
            let statement = re!(r"\*\*(.+?)\*\*|`([^`\n]+)`")
                .replace_all(&child.conclusion, |found| [&found[1], &found[2]].concat());
            let lead = re!(r"\A\*\*(.+?)\*\*(?:\s|[.:,]|$)").captures(&child.conclusion);
            let first = match &lead {
                Some(lead) => &lead[1],
                None => split_lines(&statement).first().copied().unwrap_or(""),
            };
            let preview = shorten(first, self.available.saturating_sub(21).max(2));
            let owner = self.next();
            if self.section(Section::Conclusion, &format!("Child reported: {preview}")) {
                self.push(format!("Recorded at L{}:", child.conclusion_line));
                for paragraph in split_lines(&statement) {
                    self.wrap(paragraph);
                }
                self.enclose(owner + 1..self.next(), owner);
            }
        }
        self.warnings();
        self.push(format!(
            "{} tool calls · {} flagged · {} unmatched",
            item.tools.len(),
            item.tools.iter().filter(|call| call.flagged).count(),
            item.tools.iter().filter(|c| c.end_line.is_none()).count()
        ));
        let owner = self.next();
        if self.section(Section::Metadata, "Session details") {
            for line in reviewer_metadata(item, child) {
                self.wrap(&line);
            }
            self.enclose(owner + 1..self.next(), owner);
        }
        self.push(reviewer_title(item, child));
    }

    fn input_summary(&mut self) {
        let item = self.item;
        self.page.heading_stops.push(self.next());
        self.wrap(&format!("YOUR INPUT · line {}", item.line));
        let quote = or(&item.quoted_text, &item.text)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        for paragraph in quote.split('\n') {
            let text = safe_display(&expand_tabs(paragraph, 4));
            for chunk in wrap_cells(&text, self.available.saturating_sub(2).max(1)) {
                self.push(format!("│ {chunk}"));
            }
        }
        self.push("");
        self.warnings();
        if !item.tools.is_empty() {
            self.push("");
        }
        for line in detail_lines(item) {
            if line.is_empty() {
                self.push("");
            }
            let lines = wrap_words(&line, self.available);
            self.page.lines.extend(lines);
        }
    }

    fn turns(&mut self) {
        let item = self.item;
        let layout = call_layout(&item.tools, self.available);
        if layout.is_some() {
            let header = CALL_COLUMNS.map(String::from);
            let rows = call_rows(&header, ' ', layout.as_ref(), self.available, None);
            self.page.lines.extend(rows);
        }
        for turn in &item.turns {
            let calls: Vec<&Call> = turn.iter().map(|&i| &item.tools[i]).collect();
            if let [call] = calls[..] {
                self.turn_call(call, layout.as_ref(), None, 4);
                continue;
            }
            let first = calls[0].line;
            let header = self.next();
            let indent = self.turn_header(&calls, layout.as_ref());
            if self.state.open_turns.contains(&first) {
                for call in calls {
                    self.turn_call(call, layout.as_ref(), Some((first, header)), indent);
                }
            }
        }
    }

    /// Draw the summary row of a multi-call turn; returns the evidence indent.
    fn turn_header(&mut self, calls: &[&Call], layout: Option<&CallLayout>) -> usize {
        let first = calls[0];
        let row = self.next();
        let extra = calls.len() - 1;
        let flagged = calls.iter().filter(|call| call.flagged).count();
        let missing = calls.iter().filter(|call| call.end_line.is_none()).count();
        let mut summary = format!(
            "{} · {extra} more call{}",
            first.label,
            if extra == 1 { "" } else { "s" }
        );
        if flagged > 0 {
            summary += &format!(" · {flagged} flagged");
        }
        if missing > 0 {
            summary += &format!(" · {missing} unmatched");
        }
        let marker = match (flagged, missing) {
            (1.., _) => '!',
            (0, 1..) => '?',
            _ => ' ',
        };
        let glyph = if self.state.open_turns.contains(&first.line) {
            '▾'
        } else {
            '▸'
        };
        let location = format!("L{}", first.line);
        let size = layout.map_or(0, |layout| layout[0]);
        let prefix = format!("{marker} {glyph} {location:size$} ");
        let room = self.available.saturating_sub(char_len(&prefix)).max(2);
        self.page.focus_stops.push(row);
        self.page.turn_headers.insert(first.line, row);
        self.page.muted.insert(row, vec![(4, location.len())]);
        if flagged > 0 {
            self.page.warning_rows.insert(row);
        }
        self.page
            .lines
            .extend(hang(&prefix, wrap_cells(&summary, room)));
        let rows = row..self.next();
        self.page.turn_at.extend(rows.map(|row| (row, first.line)));
        cell_width(&prefix) + 2
    }

    /// Draw one call; `parent` is its turn's first log line and header row.
    fn turn_call(
        &mut self,
        call: &Call,
        layout: Option<&CallLayout>,
        parent: Option<(usize, usize)>,
        evidence_indent: usize,
    ) {
        let row = self.next();
        if call.flagged {
            self.page.warning_rows.insert(row);
        }
        let fields = call.fields();
        let parent_line = parent.map(|(line, _)| line);
        let rows = call_rows(
            &fields,
            call_marker(call),
            layout,
            self.available,
            parent_line,
        );
        let mut spans = Vec::new();
        if parent.is_none() {
            spans.push((4, fields[0].len()));
        }
        if fields[3].starts_with('✓') {
            if let Some(layout) = layout {
                spans.push((7 + layout[..3].iter().sum::<usize>(), 1));
            } else if let Some((before, _)) = rows[0].split_once(" · ✓") {
                spans.push((cell_width(before) + 3, 1));
            }
        }
        if call.retry_line.is_some() {
            spans.push((0, self.available.min(cell_width(&rows[0]))));
        }
        self.page.muted.insert(row, spans);
        if let Some((_, header)) = parent {
            self.enclose(row..row + rows.len(), header);
        }
        self.call(rows, call, evidence_indent);
    }
}

fn detail_footer(width: usize, action: &str, has_actions: bool, has_headings: bool) -> String {
    let (mut back, mut action) = ("Left back", action);
    if !action.is_empty() && cell_width(&format!("{back} | {action}")) > width {
        back = "b";
        action = match action {
            "Right conclusion" => "> report",
            "Right details" => "> details",
            "Left collapse" => "Left close",
            "Right evidence" => "Right info",
            "Right first call" => "Right call",
            _ => "Right open",
        };
    }
    footer(
        width,
        &[
            back,
            action,
            "Up/down scroll",
            if has_actions {
                "Tab/Shift+Tab actions"
            } else {
                ""
            },
            if has_headings {
                "Shift+Up/Down or [/] sections"
            } else {
                ""
            },
        ],
    )
}

impl Page {
    fn before(stops: &[usize], cursor: usize) -> Option<usize> {
        stops.iter().rev().copied().find(|&stop| stop < cursor)
    }

    fn after(stops: &[usize], cursor: usize) -> Option<usize> {
        stops.iter().copied().find(|&stop| stop > cursor)
    }
}

impl DetailState {
    /// Lay out the page and keep the cursor on screen.
    pub fn build(&mut self, item: &Input, width: usize, height: usize) -> Page {
        let mut builder = Builder {
            page: Page::default(),
            item,
            state: self,
            available: width.saturating_sub(3).max(1),
        };
        match &item.child {
            Some(child) => builder.child_summary(child),
            None => builder.input_summary(),
        }
        if !item.warnings.is_empty() {
            builder.heading("Limitations");
            let warnings: &BTreeSet<String> = &item.warnings;
            for warning in warnings {
                let lines = wrap_words(&format!("  {warning}"), builder.available);
                builder.page.lines.extend(lines);
            }
        }
        if !item.tools.is_empty() || item.child.is_some() {
            builder.heading("Tool activity by turn");
        }
        if !item.turns.is_empty() {
            builder.turns();
        }
        if !item.events.is_empty() {
            builder.heading("Other recorded evidence");
            for (line, text) in &item.events {
                let chunks = wrap_cells(&format!("  L{line}: {text}"), builder.available.max(2));
                builder.page.lines.extend(chunks);
            }
        }
        let mut page = builder.page;
        page.visible = height.saturating_sub(4).max(1);
        let count = page.lines.len();
        self.cursor = self.cursor.min(count - 1);
        self.offset = self
            .offset
            .max((self.cursor + 1).saturating_sub(page.visible))
            .min(self.cursor)
            .min(count.saturating_sub(page.visible));
        page
    }

    fn action(&self, page: &Page) -> &'static str {
        if let Some(section) = page.section_at.get(&self.cursor) {
            match section {
                _ if self.sections.contains(section) => "Left collapse",
                Section::Conclusion => "Right conclusion",
                Section::Metadata => "Right details",
            }
        } else if let Some(target) = page.inspect_at.get(&self.cursor) {
            if self.inspection == Some(*target) {
                "Left collapse"
            } else {
                "Right evidence"
            }
        } else if let Some(turn) = page.turn_at.get(&self.cursor) {
            if self.open_turns.contains(turn) {
                "Right first call"
            } else {
                "Right expand"
            }
        } else {
            ""
        }
    }

    /// Draw the page below the breadcrumb; returns the footer hint.
    pub fn draw(&self, page: &Page, screen: &mut Screen) -> String {
        let action = self.action(page);
        let available = screen.width.saturating_sub(3).max(1);
        let shown = page.lines.iter().enumerate();
        for (index, line) in shown.skip(self.offset).take(page.visible) {
            let y = index - self.offset + 2;
            let current = index == self.cursor;
            let attr: Attr = if current && !action.is_empty() {
                REVERSE
            } else {
                0
            };
            let pointer = if current { "› " } else { "  " };
            screen.line(y, &format!("{pointer}{line}"), attr);
            if attr == 0 {
                for &(x, size) in page.muted.get(&index).into_iter().flatten() {
                    if x + size <= available.min(cell_width(line)) {
                        screen.style(y, x + 2, size, DIM);
                    }
                }
            }
            if page.warning_rows.contains(&index) && screen.width > 3 {
                screen.style(y, 2, 1, attr | YELLOW | BOLD);
            }
        }
        detail_footer(
            screen.width.saturating_sub(1),
            action,
            !page.focus_stops.is_empty(),
            !page.heading_stops.is_empty(),
        )
    }

    /// Handle a key; returns false when the reader leaves the page.
    pub fn handle(&mut self, key: Key, page: &Page) -> bool {
        if matches!(key, Key::Char('q' | 'b') | Key::Esc | Key::Backspace) {
            return false;
        }
        let opens = matches!(key, Key::Enter | Key::Left | Key::Right);
        if key == Key::Left
            && !page.inspect_at.contains_key(&self.cursor)
            && let Some(&owner) = page.enclosing.get(&self.cursor)
        {
            self.cursor = owner;
        }
        if opens {
            if let Some(&section) = page.section_at.get(&self.cursor) {
                return self.toggle_section(key, section);
            }
            if let Some(&target) = page.inspect_at.get(&self.cursor) {
                return self.toggle_evidence(key, target, page);
            }
            if let Some(&turn) = page.turn_at.get(&self.cursor) {
                return self.toggle_turn(key, turn, page);
            }
            return key != Key::Left;
        }
        let (cursor, last) = (self.cursor, page.lines.len() - 1);
        let (focus, headings) = (&page.focus_stops, &page.heading_stops);
        self.cursor = match key {
            Key::Char('[') | Key::ShiftUp => Page::before(headings, cursor).unwrap_or(cursor),
            Key::Char(']') | Key::ShiftDown => Page::after(headings, cursor).unwrap_or(cursor),
            Key::Tab => Page::after(focus, cursor)
                .or(focus.first().copied())
                .unwrap_or(cursor),
            Key::BackTab => Page::before(focus, cursor)
                .or(focus.last().copied())
                .unwrap_or(cursor),
            Key::Down | Key::Char('j') => (cursor + 1).min(last),
            Key::Up | Key::Char('k') => cursor.saturating_sub(1),
            Key::PageDown => (cursor + page.visible).min(last),
            Key::PageUp => cursor.saturating_sub(page.visible),
            _ => cursor,
        };
        true
    }

    fn toggle_section(&mut self, key: Key, section: Section) -> bool {
        self.inspection = None;
        let open = self.sections.contains(&section);
        if key == Key::Left && !open {
            return false;
        }
        if key == Key::Right || !open {
            self.sections.insert(section);
        } else {
            self.sections.remove(&section);
        }
        true
    }

    fn toggle_evidence(&mut self, key: Key, target: Target, page: &Page) -> bool {
        if key == Key::Right {
            self.inspection = Some(target);
        } else if self.inspection == Some(target) {
            self.inspection = None;
            self.cursor = target.0;
        } else if key == Key::Enter {
            self.inspection = Some(target);
        } else if let Some(&owner) = page.enclosing.get(&self.cursor) {
            self.cursor = owner;
        } else {
            return false;
        }
        true
    }

    fn toggle_turn(&mut self, key: Key, turn: usize, page: &Page) -> bool {
        let header = page.turn_headers[&turn];
        if !self.open_turns.contains(&turn) {
            if key == Key::Left {
                return false;
            }
            self.open_turns.insert(turn);
        } else if key == Key::Right {
            self.cursor = Page::after(&page.focus_stops, header).unwrap_or(header);
        } else {
            self.open_turns.remove(&turn);
            self.cursor = header;
        }
        true
    }
}
