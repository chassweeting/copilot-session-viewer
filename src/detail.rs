//! The detail page for one input or child session.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use crate::call::Call;
use crate::ending::{Outcome, answer, checked, edited_files, last_request, outcome};
use crate::event::{elapsed, iso_format};
use crate::pattern::re;
use crate::screen::{Attr, BLUE, BOLD, CYAN, DIM, Key, REVERSE, Screen, YELLOW};
use crate::session::{Child, Input, session_elapsed};
use crate::step::{Compaction, Step, Usage};
use crate::strip::strip;
use crate::table::{CallLayout, call_layout, call_rows, footer, table_values, times, tool_status};
use crate::text::{
    cache_share, cell_width, column_with, expand_tabs, file_name, number, parent_name,
    safe_display, seconds, shorten, split_lines, thousands, wrap_cells, wrap_indented,
    wrap_limited, wrap_words,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Input,
    Conclusion,
    Metadata,
}

/// Where a call is listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Place {
    Warnings,
    Timeline,
}

/// A call whose evidence can be shown, by its log line.
type Target = (Place, usize);

/// Columns after the description of each step, with the order in which they
/// are dropped to fit a narrow terminal.
const STEP_COLUMNS: [(&str, usize); 7] = [
    ("In", 6),
    ("Cache", 5),
    ("New in", 3),
    ("Out", 0),
    ("Credits", 1),
    ("Model", 4),
    ("Tools", 2),
];
/// The same for the columns after the name of each child session.
const CHILD_COLUMNS: [(&str, usize); 7] = [
    ("Model", 4),
    ("In", 2),
    ("Cache", 0),
    ("Out", 1),
    ("Requests", 5),
    ("Tools", 3),
    ("Elapsed", 6),
];
/// Columns before the name of a child session, for a marker.
const CHILD_INDENT: usize = 2;
/// Columns before the description: a marker, an arrow and the request number.
const STEP_INDENT: usize = 8;

/// What the reader has opened, and where they are.
#[derive(Default)]
pub struct DetailState {
    offset: usize,
    cursor: usize,
    /// Steps that are expanded, by log line.
    open_steps: HashSet<usize>,
    inspected: HashSet<Target>,
    sections: HashSet<Section>,
}

/// The rendered page, with what each line belongs to.
#[derive(Default)]
pub struct Page {
    pub lines: Vec<String>,
    /// Label of the call being inspected, for the breadcrumb.
    pub inspected: Option<String>,
    /// The first row and log line of the step that each row describes.
    step_at: HashMap<usize, (usize, usize)>,
    /// The first row of the call that each row describes.
    inspect_at: HashMap<usize, (usize, Target)>,
    section_at: HashMap<usize, Section>,
    /// The launch line of the child session that each row describes.
    child_at: HashMap<usize, usize>,
    /// Lines inside an opened item, and the line that opened it.
    enclosing: HashMap<usize, usize>,
    focus_stops: Vec<usize>,
    heading_stops: Vec<usize>,
    warning_rows: HashSet<usize>,
    /// Column and length of dimmed text.
    muted: HashMap<usize, Vec<(usize, usize)>>,
    /// Column, length and style of other coloured text.
    styled: HashMap<usize, Vec<(usize, usize, Attr)>>,
    /// Rows of the strip.
    strip: Range<usize>,
    /// The row of the timeline's column titles.
    titles: Option<usize>,
    /// Rows that stay at the top while the timeline scrolls under them.
    pin: Range<usize>,
    /// How many rows they cover at the current position.
    covered: usize,
    visible: usize,
}

/// Width of the labels beside facts about the input.
const LABEL: usize = 14;
/// Width of the bars that show shares of the input tokens.
const BAR: usize = 20;

/// An input longer than this many lines is cut to the first few until expanded.
const LONG_INPUT: usize = 10;
const INPUT_PREVIEW: usize = 6;

/// A terminal needs this many rows before the strip can stay in view.
const PIN_HEIGHT: usize = 30;

struct Builder<'a> {
    page: Page,
    item: &'a Input,
    next_input: Option<&'a Input>,
    children: &'a [Rc<Input>],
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

fn credits(nano: Option<u64>) -> String {
    match nano {
        None => "?".into(),
        Some(nano @ 1..1_000_000_000) => format!("{:.2}", nano as f64 / 1e9),
        Some(nano) => format!("{:.1}", nano as f64 / 1e9),
    }
}

fn model_time(millis: Option<u64>) -> String {
    seconds(millis.map(|millis| millis as f64 / 1000.0))
}

/// A length of time that is easy to read when it is long.
fn duration(value: f64) -> String {
    if value < 60.0 {
        return seconds(Some(value));
    }
    let total = value.round_ties_even() as u64;
    let (hours, minutes, rest) = (total / 3600, total / 60 % 60, total % 60);
    if hours == 0 {
        format!("{minutes}m {rest:02}s")
    } else {
        format!("{hours}h {minutes:02}m {rest:02}s")
    }
}

/// A bar of up to `BAR` cells. Only a share of exactly 0 or 1 looks empty or full.
fn bar(share: f64) -> String {
    let halves = match (share * 2.0 * BAR as f64).round() as usize {
        0 if share > 0.0 => 1,
        halves if share < 1.0 => halves.min(2 * BAR - 1),
        _ => 2 * BAR,
    };
    "█".repeat(halves / 2) + if halves % 2 == 1 { "▌" } else { "" }
}

/// Skill names in the order they were first loaded, with repeats counted.
fn skill_list(skills: &[String]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for skill in skills {
        match counts.iter_mut().find(|(name, _)| name == skill) {
            Some((_, count)) => *count += 1,
            None => counts.push((skill, 1)),
        }
    }
    let names = counts.into_iter().map(|(name, count)| match count {
        1 => name.to_string(),
        _ => format!("{name} ×{count}"),
    });
    names.collect::<Vec<_>>().join(", ")
}

/// Text without the most common Markdown markers.
fn plain(text: &str) -> String {
    re!(r"\*\*(.+?)\*\*|`([^`\n]+)`").replace_all(text, |found| [&found[1], &found[2]].concat())
}

/// How to read the numbers on an input's page.
const NOTES: [&str; 6] = [
    "Usage counts are recorded API usage events, not guaranteed complete request counts.",
    "Each request sends the whole conversation again, so input tokens add up quickly.",
    "Tokens read from the cache are part of the input and cost much less.",
    "Tool success is a tool outcome, not proof that a command or test passed.",
    "Tool durations may overlap; do not sum them to calculate elapsed time.",
    "Subagents and child sessions with their own page are not in these totals.",
];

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

    fn call(&mut self, rows: Vec<String>, call: &Call, place: Place, indent: usize) {
        let start = self.next();
        let target = (place, call.line);
        self.page.focus_stops.push(start);
        self.page.lines.extend(rows);
        let end = self.next();
        self.page
            .inspect_at
            .extend((start..end).map(|row| (row, (start, target))));
        if !self.state.inspected.contains(&target) {
            return;
        }
        self.indented(&evidence(call), indent, wrap_words);
        for (title, lines) in [("Command:", &call.command), ("Result:", &call.result)] {
            if !lines.is_empty() {
                self.indented(title, indent, wrap_words);
            }
            for line in lines {
                self.indented(line, indent + 2, wrap_cells);
            }
        }
        if (start..self.next()).contains(&self.state.cursor) {
            self.page.inspected = Some(or(&call.label, &call.name).into());
        }
        self.enclose(end..self.next(), start);
    }

    fn indented(&mut self, text: &str, indent: usize, wrap: impl Fn(&str, usize) -> Vec<String>) {
        let indent = indent.min(self.available.saturating_sub(2));
        for chunk in wrap(text, (self.available - indent).max(2)) {
            self.push(" ".repeat(indent) + &chunk);
        }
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
            let rows = wrap_cells(&title, self.available.max(2));
            self.call(rows, call, Place::Warnings, 2);
        }
    }

    fn child_summary(&mut self, child: &Child) {
        let item = self.item;
        if child.conclusion.is_empty() {
            self.push("No final child statement recorded.");
        } else {
            let statement = plain(&child.conclusion);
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
        self.ending();
        self.push("");
        self.warnings();
        self.push(format!(
            "{} tool calls · {} flagged · {} unmatched",
            item.tools.len(),
            item.tools.iter().filter(|call| call.flagged).count(),
            item.tools.iter().filter(|c| c.end_line.is_none()).count()
        ));
        let owner = self.next();
        if self.section(Section::Metadata, "Session details") {
            self.fact("Session", &child.session);
            self.fact("Parent launch", &format!("L{}", item.line));
            self.fact("Started", &iso_format(item.start));
            self.fact("Ended", &iso_format(item.end));
            if item.end.is_some()
                && item.last != item.end
                && let Some(span) = elapsed(item.start, item.last)
            {
                self.fact("Log span", &duration(span));
            }
            self.usage();
            self.enclose(owner + 1..self.next(), owner);
        }
        self.push(reviewer_title(item, child));
    }

    fn input_summary(&mut self) {
        let item = self.item;
        self.page.heading_stops.push(self.next());
        let quote = or(&item.quoted_text, &item.text)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let wrapped = |indent: usize| -> Vec<String> {
            let room = self.available.saturating_sub(indent + 2).max(1);
            quote
                .split('\n')
                .flat_map(|line| wrap_indented(&safe_display(&expand_tabs(line, 4)), room))
                .collect()
        };
        let title = match (item.subagent, item.agent.as_str()) {
            (false, _) => format!("YOUR INPUT · line {}", item.line),
            (true, "") => format!("PROMPT TO SUBAGENT · line {}", item.line),
            (true, name) => format!("PROMPT TO {name} · line {}", item.line),
        };
        let mut lines = wrapped(0);
        if lines.len() <= LONG_INPUT {
            self.wrap(&title);
            for line in lines {
                self.push(format!("│ {line}"));
            }
        } else {
            lines = wrapped(2);
            let owner = self.next();
            if !self.section(Section::Input, &title) {
                let hidden = lines.len() - INPUT_PREVIEW;
                lines.truncate(INPUT_PREVIEW);
                lines.push(format!("… {} more lines", number(Some(hidden as u64))));
            }
            for line in lines {
                self.push(format!("  │ {line}"));
            }
            self.enclose(owner + 1..self.next(), owner);
        }
        self.ending();
        self.push("");
        self.warnings();
        self.heading("Usage");
        self.usage();
        self.child_sessions();
    }

    /// The sessions and subagents that this input started, each of which has its own page.
    fn child_sessions(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let sessions = self.children.iter().any(|item| item.child.is_some());
        let subagents = self.children.iter().any(|item| item.child.is_none());
        self.heading(match (subagents, sessions) {
            (true, true) => "Subagents and child sessions",
            (true, false) => "Subagents",
            (false, _) => "Child sessions",
        });
        let values: Vec<[String; 7]> = self
            .children
            .iter()
            .map(|item| child_values(item))
            .collect();
        let (columns, room) = fit_columns(&CHILD_COLUMNS, &values, CHILD_INDENT, self.available);
        let titles = cells(&columns, CHILD_COLUMNS.map(|(title, _)| title));
        let row = self.next();
        self.push(format!(
            "  {}{titles}",
            column_with("Name", room, false, "~")
        ));
        self.page.muted.insert(row, vec![(0, self.available)]);
        for (item, values) in self.children.iter().zip(&values) {
            let row = self.next();
            let marker = tool_status(std::slice::from_ref(item), "", "").marker;
            let name = column_with(&item.title(), room, false, "~");
            let cells = cells(&columns, values.each_ref().map(String::as_str));
            self.push(format!("{marker} {name}{cells}"));
            if marker == '!' {
                self.page.warning_rows.insert(row);
            }
            self.page.focus_stops.push(row);
            self.page.child_at.insert(row, item.line);
        }
    }

    fn fact(&mut self, label: &str, text: &str) {
        let room = self.available.saturating_sub(LABEL).max(2);
        self.fact_lines(label, wrap_words(text, room));
    }

    /// Lines beside a dimmed label.
    fn fact_lines(&mut self, label: &str, lines: Vec<String>) {
        for (i, line) in lines.iter().enumerate() {
            let row = self.next();
            let label = if i == 0 { label } else { "" };
            self.push(column_with(label, LABEL, false, "~") + line);
            self.page.muted.insert(row, vec![(0, LABEL)]);
        }
    }

    /// Models, time, credits, tokens and skills for the whole input.
    fn usage(&mut self) {
        let item = self.item;
        let label = if item.models.len() > 1 {
            "Models"
        } else {
            "Model"
        };
        self.fact(label, or(&item.models.join(", "), "unknown"));

        let shown = item.steps.all.iter().filter(|step| step.is_request).count();
        let recorded = item.requests();
        let count = |count: usize, name: &str| {
            let plural = if count == 1 { "" } else { "s" };
            format!("{} {name}{plural}", number(Some(count as u64)))
        };
        let mut activity = count(shown, "request");
        if recorded < shown {
            activity += &format!(" (usage recorded for {recorded})");
        }
        activity += &format!(" · {}", count(item.tools.len(), "tool call"));
        self.fact("Activity", &activity);

        let timing = session_elapsed(item);
        let at_least = timing.label.starts_with('≥');
        // A lower bound must not be rounded up.
        let value = timing.value.map(|value| match at_least && value >= 60.0 {
            true => value.floor(),
            false => value,
        });
        let mut time = match value {
            Some(value) if at_least => format!("at least {} elapsed", duration(value)),
            Some(value) => format!("{} elapsed", duration(value)),
            None => "? elapsed".into(),
        };
        if let Some(millis) = item.total(|u| u.millis) {
            let model = millis as f64 / 1000.0;
            time += &format!(" · {} model", duration(model));
            // Requests can overlap, and a lower bound would overstate the share.
            if let Some(value) = value.filter(|&value| !at_least && value >= model)
                && value > 0.0
            {
                time += &format!(" ({:.0}%)", model * 100.0 / value);
            }
        } else {
            time += " · ? model";
        }
        self.fact("Time", &time);

        let credits = credits(item.total(|u| u.nano_credits));
        let credits = match credits.split_once('.') {
            Some((whole, rest)) => format!("{}.{rest}", number(whole.parse().ok())),
            None => credits,
        };
        self.fact("Credits", &credits);
        self.compactions();
        self.push("");
        self.tokens();
        self.push("");
        self.fact("Skills", or(&skill_list(&item.skills), "none recorded"));
    }

    /// What the summaries cost, which is not in the other figures.
    fn compactions(&mut self) {
        let used: Vec<&Usage> = self.item.steps.compactions().map(|c| &c.usage).collect();
        if used.is_empty() {
            return;
        }
        let (mut request, mut after) = (0, Vec::new());
        let mut places = Vec::new();
        for step in &self.item.steps.all {
            request += usize::from(step.is_request);
            if step.compaction.as_ref().is_some_and(|c| c.succeeded) {
                match request {
                    0 => places = vec!["before any request".to_string()],
                    _ => after.push(request.to_string()),
                }
            }
        }
        after.dedup();
        if !after.is_empty() {
            let plural = if after.len() == 1 { "" } else { "s" };
            places.push(format!("after request{plural} {}", after.join(", ")));
        }
        let total = |count: fn(&Usage) -> Option<u64>| used.iter().map(|u| count(u)).sum();
        let text = format!(
            "{}, {} · {} credits more · {} tokens in, {} out",
            times(used.len()),
            places.join(" and "),
            credits(total(|u| u.nano_credits)),
            number(total(|u| u.input)),
            number(total(|u| u.output))
        );
        self.fact("Compaction", &text);
    }

    fn tokens(&mut self) {
        let item = self.item;
        let (input, cached) = (item.total(|u| u.input), item.total(|u| u.cache_read));
        let output = number(item.total(|u| u.output));
        let total = number(input);
        let size = [input, cached].map(|n| number(n).len());
        let size = size[0].max(size[1]).max(output.len());
        self.fact("Tokens in", &format!("{total:>size$}"));
        let new = input
            .zip(cached)
            .and_then(|(input, cached)| input.checked_sub(cached));
        // The new tokens' percentage is the remainder, so that the two add up to 100.
        let share = match (input, cached, new) {
            (Some(input @ 1..), Some(cached), Some(_)) => Some(cached as f64 / input as f64),
            _ => None,
        };
        let percent = share.map(|share| (share * 1000.0).round() / 10.0);
        let rest = |whole: f64| move |part: f64| whole - part;
        for (label, tokens, share, percent) in [
            ("  Cached", cached, share, percent),
            ("  New", new, share.map(rest(1.0)), percent.map(rest(100.0))),
        ] {
            let row = self.next();
            let mut text = format!("{:>size$}", number(tokens));
            if let Some((share, percent)) = share.zip(percent) {
                let percent = format!("  {percent:>5.1}%");
                if LABEL + size + percent.len() <= self.available {
                    text += &percent;
                }
                let start = LABEL + text.len() + 2;
                let bar = bar(share);
                if start + BAR <= self.available && !bar.is_empty() {
                    text += &format!("  {bar}");
                    let blocks = (start, cell_width(&bar), BLUE);
                    self.page.styled.insert(row, vec![blocks]);
                }
            }
            self.fact_lines(label, vec![text]);
        }
        self.fact("Tokens out", &format!("{output:>size$}"));
    }

    /// How the input ended, then evidence about its result. The log cannot show
    /// that an answer is right, so this never says so.
    fn ending(&mut self) {
        let item = self.item;
        if item.steps.all.is_empty() {
            return;
        }
        self.heading("How it ended");
        let mut numbers = Vec::new();
        let mut count = 0;
        for step in &item.steps.all {
            count += usize::from(step.is_request);
            numbers.push(count);
        }
        let plural = if count == 1 { "" } else { "s" };
        let after = |end| {
            let time = match elapsed(item.start, end) {
                Some(time) => format!(" and {}", seconds(Some(time))),
                None => String::new(),
            };
            format!("after {count} request{plural}{time}")
        };
        let outcome = outcome(item);
        let summary = match outcome {
            Outcome::Answered => format!("Final answer {}", after(item.end)),
            Outcome::MarkedComplete => {
                format!("The model marked the task complete {}", after(item.end))
            }
            Outcome::Interrupted => {
                self.page.warning_rows.insert(self.next());
                format!("× Interrupted {}", after(item.abort_time))
            }
            Outcome::Message => format!(
                "Last message {}, not marked as a final answer",
                after(item.end)
            ),
            Outcome::Unknown
                if self.next_input.is_some() || item.nested || item.child.is_some() =>
            {
                "? No final answer recorded".into()
            }
            Outcome::Unknown => {
                "? No final answer recorded. The session may still be running.".into()
            }
        };
        self.wrap(&summary);

        let steps = &item.steps.all;
        let last = match outcome {
            Outcome::Answered => answer(item),
            Outcome::Message => last_request(item),
            _ => steps.iter().rfind(|step| step.note.is_empty()),
        };
        let mut facts: Vec<(&str, String)> = Vec::new();
        match (outcome, last) {
            // The page of a child session starts with its statement.
            (Outcome::Answered | Outcome::Message, _) if item.child.is_some() => {}
            (Outcome::Answered | Outcome::Message, Some(step)) => {
                facts.push(("Answer", plain(&step.message.join(" "))));
            }
            (Outcome::Interrupted | Outcome::Unknown, Some(step)) => {
                let text = step_text(step, item, 2 * self.available).join(" · ");
                facts.push(("Last step", text));
            }
            _ => {}
        }
        let files = edited_files(item);
        if !files.is_empty() {
            facts.push(("Edited", format!("{}: {}", files.len(), files.join(", "))));
        }
        let checks = checked(item);
        for check in &checks {
            let mut text = check.result.clone();
            if numbers[check.step] > 0 {
                text += &format!(", request {}", numbers[check.step]);
            }
            if check.runs > 1 {
                text += &format!(", last of {} runs", check.runs);
            }
            if check.stale {
                text += ". Files were edited afterwards";
            }
            facts.push((check.kind, text));
        }
        if checks.is_empty() && !files.is_empty() {
            facts.push(("Checks", "none recognised".into()));
        }
        if let Some(next) = self.next_input {
            facts.push(("Next input", format!("“{}”", next.text)));
        }
        let room = self.available.saturating_sub(LABEL).max(2);
        for (label, text) in facts {
            if text.is_empty() {
                continue;
            }
            // A preview needs only the start of a long answer.
            let text: String = text.chars().take(4 * room).collect();
            self.fact_lines(label, wrap_limited(&text, room, 2));
        }
    }

    fn timeline(&mut self) {
        let item = self.item;
        self.heading("What the model did");
        let requests = item.steps.all.iter().filter(|step| step.is_request);
        let (shown, recorded) = (requests.count(), item.requests());
        let plural = if shown == 1 { "" } else { "s" };
        let mut totals = vec![format!("{shown} request{plural}")];
        if recorded < shown {
            totals.push(format!("usage recorded for {recorded}"));
        }
        if let Some(nano) = item.total(|u| u.nano_credits) {
            totals.push(format!("{} credits", credits(Some(nano))));
        }
        if let Some(millis) = item.total(|u| u.millis) {
            totals.push(format!("model {}", model_time(Some(millis))));
        }
        if item.steps.all.is_empty() {
            self.push("No model activity recorded.");
            return;
        }
        self.wrap(&totals.join(" · "));
        if let Some(lines) = strip(item, None, self.available) {
            let row = self.next();
            let mut key = String::from(
                "Wider blocks mean more tokens, on a compressed scale. ! marks a tool warning.",
            );
            if !item.children.is_empty() {
                key += " ◆ marks a child.";
            }
            if item.steps.compactions().next().is_some() {
                key += " ≈ marks a compaction.";
            }
            self.page.lines.extend(wrap_words(&key, self.available));
            for row in row..self.next() {
                self.page
                    .muted
                    .insert(row, vec![(0, cell_width(&self.page.lines[row]))]);
            }
            let start = self.next();
            self.page.strip = start..start + lines.len();
            self.page
                .lines
                .extend(lines.into_iter().map(|(line, _)| line));
        }

        let values: Vec<[String; 7]> = item
            .steps
            .all
            .iter()
            .map(|step| step_values(step, &item.tools))
            .collect();
        let (columns, room) = fit_columns(&STEP_COLUMNS, &values, STEP_INDENT, self.available);
        let titles = cells(&columns, STEP_COLUMNS.map(|(title, _)| title));
        let row = self.next();
        self.page.titles = Some(row);
        self.push(format!(
            "     # {}{titles}",
            column_with("  Did", room + 1, false, "~")
        ));
        self.page.muted.insert(row, vec![(0, self.available)]);

        let calls = call_layout(&item.tools, self.available);
        let mut number = 0;
        for (step, values) in item.steps.all.iter().zip(&values) {
            number += usize::from(step.is_request);
            let label = if step.is_request {
                number.to_string()
            } else {
                String::new()
            };
            let start = self.next();
            let marker = self.step_marker(step);
            let open = self.state.open_steps.contains(&step.line);
            let summary = step.compaction.as_ref().map(|c| !c.summary.is_empty());
            let can_open = summary.unwrap_or(step.note.is_empty());
            let arrow = match (can_open, open) {
                (false, _) => ' ',
                (_, true) => '▾',
                (_, false) => '▸',
            };
            for (i, text) in step_text(step, item, room).iter().enumerate() {
                let line = if i == 0 {
                    let text = column_with(text, room, false, "~");
                    let cells = cells(&columns, values.each_ref().map(String::as_str));
                    format!("{marker} {arrow} {label:>3} {text}{cells}")
                } else {
                    " ".repeat(STEP_INDENT) + text
                };
                self.push(line.trim_end());
            }
            if marker == '!' {
                self.page.warning_rows.insert(start);
            }
            self.page.muted.insert(start, vec![(4, 3)]);
            if !can_open {
                continue;
            }
            self.page.focus_stops.push(start);
            let end = self.next();
            if step.compaction.is_some() {
                for row in start..end {
                    let size = room.min(cell_width(&self.page.lines[row]) - STEP_INDENT);
                    let style = (STEP_INDENT, size, CYAN);
                    self.page.styled.insert(row, vec![style]);
                }
            }
            for row in end - item.launched(step).count()..end {
                let size = cell_width(&self.page.lines[row]) - STEP_INDENT;
                self.page
                    .styled
                    .insert(row, vec![(STEP_INDENT, size, CYAN)]);
            }
            self.page
                .step_at
                .extend((start..end).map(|row| (row, (start, step.line))));
            if open && let Some(compaction) = &step.compaction {
                self.compaction_details(step.line, compaction, start);
            } else if open {
                self.step_details(step, start);
                for &call in &step.calls {
                    self.step_call(&item.tools[call], calls.as_ref(), start);
                }
            }
        }
    }

    fn step_marker(&self, step: &Step) -> char {
        let markers = || step.calls.iter().map(|&i| call_marker(&self.item.tools[i]));
        ['!', '?']
            .into_iter()
            .find(|&marker| markers().any(|found| found == marker))
            .unwrap_or(' ')
    }

    /// Where a compaction is in the log, and the summary that the model went on with.
    fn compaction_details(&mut self, line: usize, compaction: &Compaction, header: usize) {
        let start = self.next();
        let mut about = vec![format!("L{line}")];
        if !compaction.model.is_empty() {
            about.push(format!("written by {}", compaction.model));
        }
        if !compaction.trigger.is_empty() {
            about.push(format!("trigger: {}", compaction.trigger));
        }
        if compaction.messages.is_some() {
            about.push(format!("{} messages before", number(compaction.messages)));
        }
        about.extend(usage_text(&compaction.usage));
        self.indented(&about.join(" · "), STEP_INDENT, wrap_words);
        self.indented(
            "Summary that replaced the older messages:",
            STEP_INDENT,
            wrap_words,
        );
        for line in &compaction.summary {
            self.indented(line, STEP_INDENT + 2, wrap_words);
        }
        self.enclose(start..self.next(), header);
    }

    /// Everything recorded about one step, apart from its calls.
    fn step_details(&mut self, step: &Step, header: usize) {
        let start = self.next();
        let mut about = vec![format!("L{}", step.line)];
        if !step.model.is_empty() {
            let effort = if step.effort.is_empty() {
                String::new()
            } else {
                format!(" ({})", step.effort)
            };
            about.push(format!("{}{effort}", step.model));
        }
        if let Some(usage) = &step.usage {
            about.extend(usage_text(usage));
            about.push(model_time(usage.millis));
        }
        self.indented(&about.join(" · "), STEP_INDENT, wrap_words);
        if !step.message.is_empty() {
            self.indented(
                &format!("Message at L{}:", step.message_line),
                STEP_INDENT,
                wrap_words,
            );
        }
        for line in &step.message {
            self.indented(line, STEP_INDENT + 2, wrap_words);
        }
        let hidden = step.usage.as_ref().and_then(|usage| usage.reasoning);
        if !step.reasoning.is_empty() {
            self.indented("Reasoning:", STEP_INDENT, wrap_words);
            for line in &step.reasoning {
                self.indented(line, STEP_INDENT + 2, wrap_words);
            }
        } else if let Some(tokens @ 1..) = hidden {
            let text = format!(
                "{} reasoning tokens, not readable in the log",
                number(Some(tokens))
            );
            self.indented(&text, STEP_INDENT, wrap_words);
        }
        self.enclose(start..self.next(), header);
    }

    fn step_call(&mut self, call: &Call, layout: Option<&CallLayout>, header: usize) {
        let row = self.next();
        if call.flagged {
            self.page.warning_rows.insert(row);
        }
        let fields = call.fields();
        let rows = call_rows(&fields, call_marker(call), layout, self.available);
        let mut spans = vec![(4, fields[0].len())];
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
        self.enclose(row..row + rows.len(), header);
        self.call(rows, call, Place::Timeline, STEP_INDENT);
    }
}

/// Tokens and credits, in words.
fn usage_text(usage: &Usage) -> [String; 3] {
    [
        format!(
            "{} tokens in: {} cached, {} new",
            number(usage.input),
            number(usage.cache_read),
            number(usage.new_input())
        ),
        format!("{} tokens out", number(usage.output)),
        format!("{} credits", credits(usage.nano_credits)),
    ]
}

/// Values for `STEP_COLUMNS`. Only requests have usage to show or to lack.
fn step_values(step: &Step, tools: &[Call]) -> [String; 7] {
    let tool_time = if step.calls.is_empty() {
        String::new()
    } else {
        seconds(step.tool_time(tools))
    };
    let compaction = step.compaction.as_ref().filter(|c| c.succeeded);
    if !step.is_request && compaction.is_none() {
        let mut values = [const { String::new() }; 7];
        values[6] = tool_time;
        return values;
    }
    let usage = compaction.map(|c| &c.usage).or(step.usage.as_ref());
    let usage = usage.cloned().unwrap_or_default();
    [
        thousands(usage.input, 0),
        cache_share(usage.input, usage.cache_read),
        thousands(usage.new_input(), 1),
        thousands(usage.output, 1),
        credits(usage.nano_credits),
        // A summary is written while the agent keeps working, so its time is not a delay.
        if compaction.is_some() {
            String::new()
        } else {
            model_time(usage.millis)
        },
        tool_time,
    ]
}

/// Values for `CHILD_COLUMNS`, as they are in the list of inputs.
fn child_values(item: &Input) -> [String; 7] {
    let [
        _,
        model,
        input,
        cache,
        output,
        requests,
        tools,
        _,
        bound,
        time,
    ] = table_values(item);
    let time = format!("{bound} {time}").trim().to_string();
    [model, input, cache, output, requests, tools, time]
}

fn cells(columns: &[(usize, usize)], values: [&str; 7]) -> String {
    columns
        .iter()
        .map(|&(i, size)| "  ".to_string() + &column_with(values[i], size, true, "~"))
        .collect()
}

/// The columns that fit, with their sizes, and the room for what is before them.
fn fit_columns(
    titles: &[(&str, usize); 7],
    values: &[[String; 7]],
    indent: usize,
    available: usize,
) -> (Vec<(usize, usize)>, usize) {
    const DESCRIPTION: usize = 28;
    let known = |i: usize| values.iter().any(|row| !matches!(&*row[i], "" | "?"));
    let mut columns: Vec<(usize, usize)> = (0..titles.len())
        .filter(|&i| known(i))
        .map(|i| {
            let widest = values.iter().map(|row| cell_width(&row[i])).max();
            (i, titles[i].0.len().max(widest.unwrap_or(0)))
        })
        .collect();
    loop {
        let used: usize = columns.iter().map(|(_, size)| size + 2).sum();
        let room = available.saturating_sub(indent + used);
        let first = (0..columns.len()).min_by_key(|&at| titles[columns[at].0].1);
        match first {
            Some(first) if room < DESCRIPTION => columns.remove(first),
            _ => return (columns, room.max(2)),
        };
    }
}

/// What a step did, in a few lines: what the model wrote, its calls, then the
/// children they started.
fn step_text(step: &Step, item: &Input, width: usize) -> Vec<String> {
    let tools = &item.tools;
    // Every row on a subagent's own page is the subagent's.
    let mixed = step.subagent && item.agent.is_empty();
    let who = if mixed { "Subagent: " } else { "" };
    if !step.note.is_empty() {
        return wrap_words(&format!("{who}{}", step.note), width);
    }
    let quote = |lines: &[String]| {
        // A preview needs only the start of a long message.
        let start: String = lines.join(" ").chars().take(2 * width + 80).collect();
        shorten(&plain(&start), (2 * width).saturating_sub(20).max(width))
    };
    let mut parts = Vec::new();
    let answer = if step.is_answer { "Final answer: " } else { "" };
    if !step.message.is_empty() {
        parts.push(format!("{answer}“{}”", quote(&step.message)));
    } else if !step.reasoning.is_empty() {
        parts.push(format!("Thinking: “{}”", quote(&step.reasoning)));
    } else if step.is_answer {
        parts.push("Final answer".into());
    }

    let calls: Vec<&Call> = step.calls.iter().map(|&i| &tools[i]).collect();
    if !calls.is_empty() {
        let mut actions = String::new();
        let mut previous = "";
        for (verb, target) in calls.iter().map(|call| call.action()) {
            // Commands and searches can contain commas, so keep those apart.
            if verb == previous && !matches!(verb, "" | "Ran" | "Searched for") {
                actions += &format!(", {target}");
            } else {
                let separator = if actions.is_empty() { "" } else { " · " };
                actions += &format!("{separator}{}", format!("{verb} {target}").trim_start());
            }
            previous = verb;
        }
        let mut counts = Vec::new();
        if calls.len() > 1 {
            counts.push(format!("{} tools", calls.len()));
        }
        let flagged = calls.iter().filter(|call| call.flagged).count();
        let missing = calls.iter().filter(|call| call.end_line.is_none()).count();
        for (count, label) in [(flagged, "flagged"), (missing, "unmatched")] {
            if count > 0 {
                counts.push(format!("{count} {label}"));
            }
        }
        let counts = if counts.is_empty() {
            String::new()
        } else {
            counts.join(", ") + ": "
        };
        parts.push(counts + &actions);
    } else if !step.requested.is_empty() {
        parts.push(format!(
            "Asked for {}, with no start recorded",
            step.requested.join(", ")
        ));
    }
    if parts.is_empty() {
        parts.push("No message or tool call recorded".into());
    }
    parts[0].insert_str(0, who);
    let children = item.launched(step).map(|launch| {
        let verb = if launch.again { "messaged" } else { "started" };
        shorten(&format!("↳ {verb} {}", launch.name), width)
    });
    parts
        .iter()
        .flat_map(|part| wrap_limited(part, width, 2))
        .chain(children)
        .collect()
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
            "Up/down move",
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

    /// The last row of the step or call that `row` describes, without its details.
    fn item_end(&self, row: usize) -> usize {
        let item = |row| {
            let step = self.step_at.get(&row).map(|&(start, _)| start);
            step.or(self.inspect_at.get(&row).map(|&(start, _)| start))
        };
        match item(row) {
            None => row,
            start => (row..)
                .take_while(|&row| item(row) == start)
                .last()
                .unwrap_or(row),
        }
    }

    /// The first call listed under an open step.
    fn first_call(&self, header: usize) -> Option<usize> {
        Page::after(&self.focus_stops, header)
            .filter(|stop| self.enclosing.get(stop) == Some(&header))
    }
}

impl DetailState {
    /// Lay out the page and keep the cursor on screen.
    pub fn build(
        &mut self,
        item: &Input,
        next_input: Option<&Input>,
        children: &[Rc<Input>],
        width: usize,
        height: usize,
    ) -> Page {
        let mut builder = Builder {
            page: Page::default(),
            item,
            next_input,
            children,
            state: self,
            available: width.saturating_sub(3).max(1),
        };
        match &item.child {
            Some(child) => builder.child_summary(child),
            None => builder.input_summary(),
        }
        if !item.steps.all.is_empty() || item.child.is_some() {
            builder.timeline();
        }
        if item.child.is_none() {
            builder.heading("Notes");
            for note in NOTES {
                let lines = wrap_words(note, builder.available);
                builder.page.lines.extend(lines);
            }
            let timing = session_elapsed(item);
            if timing.value.is_some() {
                let mut end = timing.explanation;
                end[..1].make_ascii_lowercase();
                let note = format!("Elapsed time is measured to the {end}.");
                let lines = wrap_words(&note, builder.available);
                builder.page.lines.extend(lines);
            }
        }
        if !item.warnings.is_empty() {
            builder.heading("Limitations");
            let warnings: &BTreeSet<String> = &item.warnings;
            for warning in warnings {
                let lines = wrap_words(&format!("  {warning}"), builder.available);
                builder.page.lines.extend(lines);
            }
        }
        let available = builder.available;
        let mut page = builder.page;
        page.visible = height.saturating_sub(4).max(1);
        self.cursor = self.cursor.min(page.lines.len() - 1);
        if let Some(titles) = page.titles.filter(|_| page.visible > 2) {
            let strip = height >= PIN_HEIGHT && !page.strip.is_empty();
            page.pin = if strip { page.strip.start } else { titles }..titles + 1;
        }
        self.scroll(&page);
        if self.offset >= page.pin.start {
            page.covered = page.pin.len();
        }
        if !page.strip.is_empty() {
            let mut row = self.cursor;
            while !page.step_at.contains_key(&row)
                && let Some(&owner) = page.enclosing.get(&row)
            {
                row = owner;
            }
            let line = page.step_at.get(&row).map(|(_, line)| *line);
            let steps = &item.steps.all;
            let current = line.and_then(|line| steps.iter().position(|step| step.line == line));
            let rows = page.strip.clone();
            for (row, (line, spans)) in
                rows.zip(strip(item, current, available).into_iter().flatten())
            {
                page.lines[row] = line;
                page.styled.insert(row, spans);
            }
        }
        page
    }

    /// The launch line of the child session that a key opens.
    pub fn opens_child(&self, key: Key, page: &Page) -> Option<usize> {
        let opens = matches!(key, Key::Enter | Key::Right);
        page.child_at.get(&self.cursor).copied().filter(|_| opens)
    }

    fn action(&self, page: &Page) -> &'static str {
        if page.child_at.contains_key(&self.cursor) {
            "Right open child"
        } else if let Some(section) = page.section_at.get(&self.cursor) {
            match section {
                _ if self.sections.contains(section) => "Left collapse",
                Section::Input => "Right expand",
                Section::Conclusion => "Right conclusion",
                Section::Metadata => "Right details",
            }
        } else if let Some((_, target)) = page.inspect_at.get(&self.cursor) {
            if self.inspected.contains(target) {
                "Left collapse"
            } else {
                "Right evidence"
            }
        } else if let Some((header, step)) = page.step_at.get(&self.cursor) {
            if !self.open_steps.contains(step) {
                "Right expand"
            } else if page.first_call(*header).is_some() {
                "Right first call"
            } else {
                "Left collapse"
            }
        } else {
            ""
        }
    }

    /// Move the view as little as possible to show the item at the cursor.
    fn scroll(&mut self, page: &Page) {
        let end = page.item_end(self.cursor);
        let top = if self.cursor >= page.pin.end {
            self.cursor - page.pin.len()
        } else if page.pin.contains(&self.cursor) {
            page.pin.start
        } else {
            self.cursor
        };
        self.offset = self
            .offset
            .max((end + 1).saturating_sub(page.visible))
            .min(top)
            .min(page.lines.len().saturating_sub(page.visible));
    }

    /// Draw the page below the breadcrumb; returns the footer hint.
    pub fn draw(&self, page: &Page, screen: &mut Screen) -> String {
        let action = self.action(page);
        let available = screen.width.saturating_sub(3).max(1);
        let pinned = page.pin.clone().take(page.covered);
        let shown = self.offset + page.covered..page.lines.len().min(self.offset + page.visible);
        for (y, index) in pinned.chain(shown).enumerate() {
            let (y, line) = (y + 2, &page.lines[index]);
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
            for &(x, size, style) in page.styled.get(&index).into_iter().flatten() {
                screen.style(y, x + 2, size, style);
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
            if let Some(&step) = page.step_at.get(&self.cursor) {
                return self.toggle_step(key, step, page);
            }
            return key != Key::Left;
        }
        let (cursor, last) = (self.cursor, page.lines.len() - 1);
        let (focus, headings) = (&page.focus_stops, &page.heading_stops);
        let room = page.visible - page.covered;
        let half = (room / 2).max(1);
        self.cursor = match key {
            Key::Char('[') | Key::ShiftUp => Page::before(headings, cursor).unwrap_or(cursor),
            Key::Char(']') | Key::ShiftDown => Page::after(headings, cursor).unwrap_or(cursor),
            Key::Tab => Page::after(focus, cursor)
                .or(focus.first().copied())
                .unwrap_or(cursor),
            Key::BackTab => Page::before(focus, cursor)
                .or(focus.last().copied())
                .unwrap_or(cursor),
            // Go to the next item, but scroll through text too long to show at once.
            Key::Down | Key::Char('j') => {
                let next = [focus, headings].map(|stops| Page::after(stops, cursor));
                let next = next.into_iter().flatten().min().unwrap_or(last);
                next.min(self.offset + page.visible - 1 + half)
            }
            Key::Up | Key::Char('k') => {
                let previous = [focus, headings].map(|stops| Page::before(stops, cursor));
                let previous = previous.into_iter().flatten().max().unwrap_or(0);
                previous.max((self.offset + page.covered).saturating_sub(half))
            }
            Key::PageDown => (cursor + room).min(last),
            Key::PageUp => cursor.saturating_sub(room),
            _ => cursor,
        };
        true
    }

    fn toggle_section(&mut self, key: Key, section: Section) -> bool {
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

    /// Scroll so that what the cursor just opened has room to show.
    fn reveal(&mut self, page: &Page) {
        let above = page.covered + (page.visible - page.covered) / 3;
        let top = self.cursor.saturating_sub(above);
        self.offset = self.offset.max(top);
    }

    fn toggle_evidence(&mut self, key: Key, target: (usize, Target), page: &Page) -> bool {
        let (start, target) = target;
        let open = self.inspected.contains(&target);
        if key == Key::Right || (key == Key::Enter && !open) {
            self.inspected.insert(target);
            self.reveal(page);
        } else if open {
            self.inspected.remove(&target);
            self.cursor = start;
        } else if let Some(&owner) = page.enclosing.get(&self.cursor) {
            self.cursor = owner;
        } else {
            return false;
        }
        true
    }

    fn toggle_step(&mut self, key: Key, step: (usize, usize), page: &Page) -> bool {
        let (header, step) = step;
        if !self.open_steps.contains(&step) {
            if key == Key::Left {
                return false;
            }
            self.open_steps.insert(step);
            self.reveal(page);
        } else if key == Key::Right {
            self.cursor = page.first_call(header).unwrap_or(header);
        } else {
            self.open_steps.remove(&step);
            self.cursor = header;
        }
        true
    }
}
