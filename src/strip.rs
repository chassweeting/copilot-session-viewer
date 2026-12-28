//! A strip of coloured blocks that shows the shape of an input's work.

use crate::screen::{Attr, BLUE, BOLD, CYAN, DIM, GREEN, MAGENTA, ORANGE, REVERSE, YELLOW};
use crate::session::Input;
use crate::step::Step;
use crate::text::{column, estimated_tokens};

const LANES: [(&str, Attr); 5] = [
    ("Input", BLUE),
    ("Thinking", MAGENTA),
    ("Message", ORANGE),
    ("Tool call", YELLOW),
    ("Tool result", GREEN),
];
const TOOL_CALL: usize = 3;
const LABEL: usize = 13;
const CHILD: char = '◆';

/// A line, with the column, length and style of each coloured part.
pub type Line = (String, Vec<(usize, usize, Attr)>);

/// Tokens in each lane for one step.
struct Group {
    number: Option<usize>,
    tokens: [u64; LANES.len()],
    flagged: bool,
    children: usize,
}

fn group(step: &Step, number: Option<usize>, item: &Input) -> Group {
    let calls = || step.calls.iter().map(|&i| &item.tools[i]);
    let recorded = step.usage.as_ref().and_then(|usage| usage.reasoning);
    let thinking = match recorded {
        Some(tokens @ 1..) => tokens,
        _ => step
            .reasoning
            .iter()
            .map(|line| estimated_tokens(line))
            .sum(),
    };
    Group {
        number,
        tokens: [
            0,
            thinking,
            step.message.iter().map(|line| estimated_tokens(line)).sum(),
            calls().map(|call| call.argument_tokens.max(1)).sum(),
            calls().map(|call| call.result_tokens).sum(),
        ],
        flagged: calls().any(|call| call.flagged),
        children: item.launched(step).count(),
    }
}

/// Block length. Square roots keep both 20 and 20,000 tokens visible.
fn length(tokens: u64, scale: f64) -> usize {
    match tokens {
        0 => 0,
        _ => ((tokens as f64).sqrt() / scale).round().max(1.0) as usize,
    }
}

impl Group {
    /// Block length in each lane, with room for a mark per child in the tool calls.
    fn lengths(&self, scale: f64) -> [usize; LANES.len()] {
        let mut lengths = self.tokens.map(|tokens| length(tokens, scale));
        lengths[TOOL_CALL] = lengths[TOOL_CALL].max(self.children);
        lengths
    }
}

/// Lay out the strip, or nothing when there is too little to show or no room.
/// `current` is the index of the step to mark and keep in view.
pub fn strip(item: &Input, current: Option<usize>, available: usize) -> Option<Vec<Line>> {
    let room = available
        .checked_sub(LABEL + 1)
        .filter(|&room| room >= 30)?;
    let is_work = |step: &&Step| step.note.is_empty();
    if item.steps.all.iter().filter(is_work).count() < 2 {
        return None;
    }
    let mut number = 0;
    let mut groups = vec![Group {
        number: None,
        tokens: [item.prompt_tokens, 0, 0, 0, 0],
        flagged: false,
        children: 0,
    }];
    for step in &item.steps.all {
        number += usize::from(step.is_request);
        groups.push(group(step, step.is_request.then_some(number), item));
    }
    let current = current.map(|step| step + 1);

    // Shrink the blocks to fit, then scroll rather than lose their proportions.
    let mut scale = 2.0;
    let total = |scale| -> usize { groups.iter().flat_map(|group| group.lengths(scale)).sum() };
    while total(scale) > room && scale < 14.0 {
        scale *= 1.2;
    }
    let width = total(scale);

    let mut lanes = vec![vec![' '; width]; LANES.len()];
    let mut children = vec![' '; width];
    let mut starts = Vec::new();
    let mut at = 0;
    for group in &groups {
        starts.push(at);
        for (lane, length) in group.lengths(scale).into_iter().enumerate() {
            let end = at + length;
            lanes[lane][at..end].fill('▄');
            if group.flagged && lane == TOOL_CALL {
                lanes[lane][at] = '!';
            }
            if lane == TOOL_CALL {
                children[at..at + group.children].fill(CHILD);
            }
            at = end;
        }
    }
    let first = match current {
        Some(current) => starts[current]
            .saturating_sub(room / 2)
            .min(width.saturating_sub(room)),
        None => 0,
    };
    let last = width.min(first + room);

    let mut lines: Vec<Line> = LANES
        .iter()
        .zip(&lanes)
        .map(|(&(label, colour), lane)| {
            let blocks: String = lane[first..last].iter().collect();
            let mut spans = vec![(0, LABEL, DIM), (LABEL, last - first, colour)];
            let marks = lane[first..last].iter().enumerate();
            spans.extend(
                marks
                    .filter(|(_, mark)| **mark == '!')
                    .map(|(x, _)| (LABEL + x, 1, colour | BOLD)),
            );
            (column(label, LABEL) + &blocks, spans)
        })
        .collect();
    if !item.children.is_empty() {
        let marks: String = children[first..last].iter().collect();
        let spans = vec![(0, LABEL, DIM), (LABEL, last - first, CYAN)];
        lines.insert(TOOL_CALL + 1, (column("Child", LABEL) + &marks, spans));
    }
    lines.push(numbers(&groups, &starts, current, first..last, width));
    Some(lines)
}

/// Request numbers below their blocks, where they fit.
fn numbers(
    groups: &[Group],
    starts: &[usize],
    current: Option<usize>,
    shown: std::ops::Range<usize>,
    width: usize,
) -> Line {
    let size = shown.len();
    let mut row = vec![' '; size];
    let mut spans = vec![(0, LABEL + size, DIM)];
    let others = (0..groups.len()).filter(|&i| Some(i) != current);
    for i in current.into_iter().chain(others) {
        let Some(label) = groups[i].number.map(|number| number.to_string()) else {
            continue;
        };
        if !shown.contains(&starts[i]) || label.len() > size {
            continue;
        }
        let at = (starts[i] - shown.start).min(size - label.len());
        let around = at.saturating_sub(1)..(at + label.len() + 1).min(size);
        if row[around].iter().any(|&c| c != ' ') {
            continue;
        }
        if Some(i) == current {
            spans.push((LABEL + at, label.len(), REVERSE));
        }
        for (cell, c) in row[at..].iter_mut().zip(label.chars()) {
            *cell = c;
        }
    }
    let before = if shown.start > 0 { "more ‹" } else { "" };
    let after = if shown.end < width { "›" } else { "" };
    let row: String = row.iter().collect();
    (column(before, LABEL) + &row + after, spans)
}
