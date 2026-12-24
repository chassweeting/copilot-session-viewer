//! Layout of the input table, tool-call rows and footer hints.

use std::rc::Rc;

use crate::call::Call;
use crate::screen::Screen;
use crate::session::{Input, session_elapsed};
use crate::text::{cell_width, char_len, column, column_with, number, safe_text, wrap_cells};

/// Join as many of the non-empty parts as fit.
pub fn footer(width: usize, parts: &[&str]) -> String {
    let mut line = String::new();
    for part in parts.iter().filter(|part| !part.is_empty()) {
        let separator = if line.is_empty() { "" } else { " | " };
        if cell_width(&line) + separator.len() + cell_width(part) <= width {
            line = line + separator + part;
        }
    }
    line
}

pub fn draw_breadcrumb(screen: &mut Screen, route: &[String], status: &str) {
    let room = screen.width.saturating_sub(1).max(1);
    let mut labels: Vec<String> = route
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let limit = if i + 1 < route.len() {
                room.min(48)
            } else {
                room
            };
            column(&safe_text(label), limit).trim_end().to_string()
        })
        .collect();
    while labels.len() > 1 && cell_width(&labels.join(" › ")) > room {
        labels.remove(0);
    }
    let mut trail = labels.join(" › ");
    if labels.len() < route.len() && cell_width(&trail) + 4 <= room {
        trail = format!("… › {trail}");
    }
    screen.line(0, &(trail + status), 0);
    if screen.height > 2 {
        screen.rule(1);
    }
}

pub const CALL_COLUMNS: [&str; 5] = ["Line", "Tool", "Action or target", "Outcome", "Time"];
pub type CallLayout = [usize; 5];

pub fn call_layout(calls: &[Call], width: usize) -> Option<CallLayout> {
    let mut sizes = CALL_COLUMNS.map(str::len);
    for call in calls {
        for (size, value) in sizes.iter_mut().zip(call.fields()) {
            *size = (*size).max(cell_width(&value));
        }
    }
    sizes[1] = sizes[1].min(14) + 2;
    sizes[3] = sizes[3].min(24).min((width / 4).max(8));
    sizes[2] = width.checked_sub(8 + sizes[0] + sizes[1] + sizes[3] + sizes[4])?;
    (sizes[2] >= 6).then_some(sizes)
}

/// Lines for one call; `parent_line` is set when it is nested under a turn.
pub fn call_rows(
    fields: &[String; 5],
    marker: char,
    layout: Option<&CallLayout>,
    width: usize,
    parent_line: Option<usize>,
) -> Vec<String> {
    let [location, tool, action, outcome, duration] = fields;
    let Some(layout) = layout else {
        let prefix = match parent_line {
            Some(line) => format!("{marker}{}", " ".repeat(6 + format!("L{line}").len())),
            None => format!("{marker}   {location} "),
        };
        let prefix: String = prefix
            .chars()
            .take(width.saturating_sub(2).max(1))
            .collect();
        let indent = char_len(&prefix);
        let text = format!("{tool} · {outcome} · {duration} · {action}");
        return hang(
            &prefix,
            wrap_cells(&text, width.saturating_sub(indent).max(2)),
        );
    };
    let mut cells: Vec<Vec<String>> = fields
        .iter()
        .zip(layout)
        .map(|(value, &size)| wrap_cells(value, size))
        .collect();
    if parent_line.is_some() {
        cells[0] = vec![String::new()];
        cells[1] = wrap_cells(tool, layout[1] - 2)
            .into_iter()
            .map(|part| format!("  {part}"))
            .collect();
    }
    let height = cells.iter().map(Vec::len).max().unwrap_or(0);
    (0..height)
        .map(|line| {
            let row: Vec<String> = cells
                .iter()
                .zip(layout)
                .enumerate()
                .map(|(i, (parts, &size))| {
                    let part = parts.get(line).map_or("", String::as_str);
                    column_with(part, size, i == 4, "~")
                })
                .collect();
            let marker = if line == 0 { marker } else { ' ' };
            format!("{marker}   {}", row.join(" "))
        })
        .collect()
}

/// Prefix the first chunk and indent the rest to line up with it.
pub fn hang(prefix: &str, chunks: Vec<String>) -> Vec<String> {
    let indent = " ".repeat(char_len(prefix));
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| if i == 0 { prefix } else { &indent }.to_string() + &chunk)
        .collect()
}

/// Values for every table column after the row number.
pub fn table_values(item: &Input) -> [String; 9] {
    let or = |text: String, fallback: &str| {
        if text.is_empty() {
            fallback.to_string()
        } else {
            text
        }
    };
    let timing = session_elapsed(item);
    let (bound, label) = match timing.label.strip_prefix('≥') {
        Some(label) => ("≥", label),
        None => ("", timing.label.as_str()),
    };
    [
        item.text.clone(),
        or(item.models.join(","), "?"),
        number(item.total(|u| u.input)),
        number(item.total(|u| u.output)),
        if item.usage.is_empty() {
            "?".into()
        } else {
            item.usage.len().to_string()
        },
        item.tools.len().to_string(),
        or(item.skills.join(","), "-"),
        bound.into(),
        format!("{label} {}", timing.marker),
    ]
}

const HEADERS: [&str; 10] = [
    "#",
    "Input",
    "Model(s)",
    "In",
    "Out",
    "Req",
    "Tool",
    "Skills",
    "",
    "Elapsed  ",
];
const NUMERIC: [usize; 5] = [3, 4, 5, 6, 9];
pub type TableLayout = [usize; 10];

/// Column widths, or `None` when the terminal is too narrow for metrics.
pub fn table_layout(items: &[Rc<Input>], width: usize) -> Option<TableLayout> {
    let mut widths = [1, 10, 8, 2, 3, 3, 4, 6, 1, 4];
    let mut desired = [0; 10];
    for item in items {
        for (size, value) in desired[1..].iter_mut().zip(table_values(item)) {
            *size = (*size).max(cell_width(&value));
        }
    }
    widths[0] = items.len().to_string().len();
    for i in NUMERIC {
        widths[i] = desired[i].max(HEADERS[i].len());
    }
    let mut remaining = width.checked_sub(widths.iter().sum::<usize>() + widths.len())?;
    let flexible = [1, 1, 2, 7];
    while remaining > 0 && flexible.iter().any(|&i| widths[i] < desired[i]) {
        for i in flexible {
            if remaining > 0 && widths[i] < desired[i] {
                widths[i] += 1;
                remaining -= 1;
            }
        }
    }
    widths[1] += remaining;
    Some(widths)
}

fn table_line(values: &[&str; 10], layout: &TableLayout) -> String {
    let cells: Vec<String> = values
        .iter()
        .zip(layout)
        .enumerate()
        .map(|(i, (value, &size))| column_with(value, size, NUMERIC.contains(&i), "~"))
        .collect();
    cells.join(" ")
}

pub fn table_header(layout: &TableLayout, tree: bool) -> String {
    let mut headers = HEADERS;
    headers[1] = if tree { "     Input" } else { "  Input" };
    table_line(&headers, layout)
}

pub struct RowStyle<'a> {
    pub branch: &'a str,
    pub status: char,
    /// Width of the time column when there is no layout.
    pub time_width: usize,
}

pub fn table_row(
    number: &str,
    item: &Input,
    width: usize,
    layout: Option<&TableLayout>,
    style: &RowStyle,
) -> String {
    let values = table_values(item);
    let time = &values[8];
    let suffix = format!(" {:1} {time:>size$}", values[7], size = style.time_width);
    let available = match layout {
        Some(layout) => layout[1],
        None => width
            .saturating_sub(3 + number.len() + char_len(&suffix))
            .max(1),
    };
    let mut label = item.text.clone();
    if !item.children.is_empty() {
        let badge = child_badge(item.children.len());
        let used = 2 + char_len(style.branch) + char_len(&badge);
        if available >= used + 4 {
            label = column(&label, available - used).trim_end().to_string() + &badge;
        }
    }
    let label = format!("{} {}{label}", style.status, style.branch);
    let Some(layout) = layout else {
        return format!("{number}  {}{suffix}", column(&label, available));
    };
    let mut cells = [""; 10];
    cells[0] = number;
    for (cell, value) in cells[1..].iter_mut().zip(&values) {
        *cell = value;
    }
    cells[1] = &label;
    table_line(&cells, layout)
}

pub fn child_badge(count: usize) -> String {
    format!(
        " · {count} {}",
        if count == 1 { "child" } else { "children" }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Chronological,
    Tokens,
    Elapsed,
    Requests,
    Tools,
}

impl Order {
    pub fn name(self) -> &'static str {
        match self {
            Order::Chronological => "chronological",
            Order::Tokens => "tokens",
            Order::Elapsed => "elapsed",
            Order::Requests => "requests",
            Order::Tools => "tools",
        }
    }
}

/// Sort largest first, keeping unknown metrics last.
pub fn order_inputs(inputs: &mut [Rc<Input>], order: Order) {
    let metric = |item: &Rc<Input>| match order {
        Order::Chronological => None,
        Order::Tokens => Some((item.total(|u| u.input)? + item.total(|u| u.output)?) as f64),
        Order::Elapsed => session_elapsed(item).value,
        Order::Requests => Some(item.usage.len() as f64).filter(|&count| count > 0.0),
        Order::Tools => Some(item.tools.len() as f64),
    };
    inputs.sort_by(|a, b| {
        let (a, b) = (metric(a).unwrap_or(-1.0), metric(b).unwrap_or(-1.0));
        b.total_cmp(&a)
    });
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub marker: char,
    pub text: String,
    pub compact: String,
}

/// Summarise warnings and gaps for a row, or for the children under it.
pub fn tool_status(items: &[Rc<Input>], source: &str, short_source: &str) -> Status {
    let calls = || items.iter().flat_map(|item| &item.tools);
    let warnings = calls().filter(|call| call.flagged).count();
    let unmatched = calls().filter(|call| call.end_line.is_none()).count();
    let unavailable = items
        .iter()
        .filter(|item| item.child.as_ref().is_some_and(|c| c.log_unavailable))
        .count();
    let mut parts = Vec::new();
    let plural = |count| if count == 1 { "" } else { "s" };
    for (count, noun) in [(warnings, "warning"), (unmatched, "unmatched call")] {
        if count > 0 {
            parts.push(format!("{count} {noun}{} in {source}", plural(count)));
        }
    }
    if unavailable > 0 {
        parts.push(format!(
            "{unavailable} child log{} unavailable",
            plural(unavailable)
        ));
    }
    let mut compact = String::new();
    if warnings > 0 {
        compact += &format!("!{warnings} ");
    }
    if unmatched + unavailable > 0 {
        compact += &format!("?{} ", unmatched + unavailable);
    }
    if !compact.is_empty() {
        compact += short_source;
    }
    Status {
        marker: match (warnings, parts.is_empty()) {
            (1.., _) => '!',
            (0, false) => '?',
            (0, true) => ' ',
        },
        text: parts.join(", "),
        compact,
    }
}
