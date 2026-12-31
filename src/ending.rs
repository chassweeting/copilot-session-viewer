//! How an input ended, and what the log shows about its result.

use crate::call::Call;
use crate::session::Input;
use crate::shell::{ExitMeaning, commands};
use crate::step::{INTERRUPTED, Step};
use crate::text::file_name;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The message was marked as the final answer.
    Answered,
    /// The model called `task_complete`.
    MarkedComplete,
    Interrupted,
    /// The last step is a message without tool calls, not marked as final.
    Message,
    Unknown,
}

pub fn outcome(item: &Input) -> Outcome {
    let completed =
        |call: &Call| call.name == "task_complete" && call.succeeded() && item.owns(call.subagent);
    // Calls that no request claims can join an earlier step, so compare lines.
    let ends_with = |step: &Step| {
        let later = |call: &Call| call.line > step.message_line && item.owns(call.subagent);
        !step.message.is_empty()
            && step.calls.is_empty()
            && step.requested.is_empty()
            && !item.tools.iter().any(later)
    };
    // Without an interaction ID, an abort is only a note at the end.
    let aborted = |step: &Step| step.note == INTERRUPTED;
    // A summary can be finished after the work has ended.
    let last = item.steps.all.iter().rfind(|s| s.compaction.is_none());
    if item.interrupted || last.is_some_and(aborted) {
        Outcome::Interrupted
    } else if answer(item).is_some() {
        Outcome::Answered
    } else if item.tools.iter().any(completed) {
        Outcome::MarkedComplete
    } else if last_request(item).is_some_and(ends_with) {
        Outcome::Message
    } else {
        Outcome::Unknown
    }
}

/// The last message marked as the final answer to this input.
pub fn answer(item: &Input) -> Option<&Step> {
    let is_answer = |step: &&Step| step.is_answer && item.owns(step.subagent);
    item.steps.all.iter().rfind(is_answer)
}

/// The last request made for this input, leaving out its subagents.
pub fn last_request(item: &Input) -> Option<&Step> {
    let is_request = |step: &&Step| step.is_request && item.owns(step.subagent);
    item.steps.all.iter().rfind(is_request)
}

/// A check that a command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    pub kind: &'static str,
    pub exit: ExitMeaning,
}

/// The checks in a shell command, such as tests or lint.
pub fn verifications(command: &str) -> Vec<Verification> {
    let mut found: Vec<Verification> = Vec::new();
    for (words, exit) in commands(command) {
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let Some(kind) = check_kind(&words) else {
            continue;
        };
        match found.iter_mut().find(|check| check.kind == kind) {
            Some(check) => {
                check.exit.success &= exit.success;
                check.exit.failure &= exit.failure;
            }
            None => found.push(Verification { kind, exit }),
        }
    }
    found
}

fn check_kind(words: &[&str]) -> Option<&'static str> {
    let mut words = words;
    let mut script = false;
    loop {
        let (first, rest) = words.split_first()?;
        let is_assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| name.chars().all(|c| c.is_alphanumeric() || c == '_'));
        words = match file_name(first) {
            _ if is_assignment => rest,
            "time" | "exec" | "command" | "npx" | "env" => rest,
            "timeout" => rest.get(1..)?,
            "uv" | "poetry" if rest.first() == Some(&"run") => &rest[1..],
            "npm" | "pnpm" | "yarn" | "bun" => {
                script = true;
                let mut rest = rest;
                while let Some((option, after)) = rest.split_first() {
                    rest = match *option {
                        "--filter" | "-F" | "-C" | "--dir" | "--prefix" => after.get(1..)?,
                        "run" | "exec" => after,
                        _ if option.starts_with('-') => after,
                        _ => break,
                    };
                }
                rest
            }
            name if name.starts_with("python") && rest.first() == Some(&"-m") => &rest[1..],
            _ => break,
        };
    }
    let (first, rest) = words.split_first()?;
    let has = |word: &str| rest.contains(&word);
    if ["--version", "--help", "--collect-only", "--no-run"]
        .into_iter()
        .any(has)
    {
        return None;
    }
    let starts = |word: &str| rest.first() == Some(&word);
    let named = |name: &str| {
        let parts = name.split(|c: char| !c.is_alphanumeric());
        let has = |start: &str| parts.clone().any(|part| part.starts_with(start));
        if has("test") || has("unittest") || has("pytest") {
            Some("Tests")
        } else if has("type") {
            Some("Types")
        } else if has("lint") {
            Some("Lint")
        } else if has("format") && has("check") {
            Some("Formatting")
        } else if has("build") {
            Some("Build")
        } else if has("check") {
            Some("Other checks")
        } else {
            None
        }
    };
    match file_name(first) {
        "pytest" | "unittest" | "vitest" | "jest" | "nextest" => Some("Tests"),
        "playwright" | "go" | "dotnet" | "mvn" | "swift" if starts("test") => Some("Tests"),
        "mypy" | "pyright" | "tsc" => Some("Types"),
        "ty" if starts("check") => Some("Types"),
        "ruff" if starts("check") => Some("Lint"),
        "eslint" => Some("Lint"),
        "ruff" if starts("format") && has("--check") => Some("Formatting"),
        "prettier" if has("--check") || has("-c") => Some("Formatting"),
        "go" | "dotnet" | "swift" if starts("build") => Some("Build"),
        "cargo" => match *rest.iter().find(|word| !word.starts_with(['+', '-']))? {
            "test" | "nextest" => Some("Tests"),
            "clippy" => Some("Lint"),
            "fmt" if has("--check") => Some("Formatting"),
            "build" | "check" => Some("Build"),
            _ => None,
        },
        "make" => rest.iter().enumerate().find_map(|(at, target)| {
            let is_value = at > 0 && matches!(rest[at - 1], "-C" | "-f");
            named(target).filter(|_| !is_value && !target.contains('='))
        }),
        "bash" | "sh" => named(file_name(
            rest.first().filter(|word| word.ends_with(".sh"))?,
        )),
        name if script || name.ends_with(".sh") => named(name),
        _ => None,
    }
}

/// The last run of one kind of check.
#[derive(Debug, PartialEq, Eq)]
pub struct Checked {
    pub kind: &'static str,
    pub runs: usize,
    /// The step that ran it.
    pub step: usize,
    pub result: String,
    /// Whether an editing tool changed a file afterwards.
    pub stale: bool,
}

fn is_edit(call: &Call) -> bool {
    matches!(call.name.as_str(), "edit" | "create" | "apply_patch") && call.succeeded()
}

/// Files changed with the editing tools, in the order they were first edited.
pub fn edited_files(item: &Input) -> Vec<&str> {
    let mut files = Vec::new();
    for call in item.tools.iter().filter(|call| is_edit(call)) {
        for file in call.edited.iter().map(String::as_str) {
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    files
}

pub fn checked(item: &Input) -> Vec<Checked> {
    let last_edit = item.tools.iter().rposition(is_edit);
    let mut found: Vec<Checked> = Vec::new();
    let steps = item.steps.all.iter().enumerate();
    let mut calls: Vec<_> = steps
        .flat_map(|(step, value)| value.calls.iter().map(move |&index| (index, step)))
        .collect();
    // A step can hold calls made after those of a later step.
    calls.sort_unstable();
    for (index, step) in calls {
        let call = &item.tools[index];
        for check in &call.verifications {
            let result = match call.exit {
                None if call.end_line.is_some() && !call.succeeded() => "did not run".into(),
                None => "result not recorded".into(),
                Some(0) if check.exit.success => "passed".into(),
                Some(code) if code != 0 && check.exit.failure && !call.setup_failed => {
                    format!("failed (exit code {code})")
                }
                Some(_) => "result unclear from the exit code".into(),
            };
            let runs = match found.iter().position(|other| other.kind == check.kind) {
                Some(at) => found.remove(at).runs + 1,
                None => 1,
            };
            found.push(Checked {
                kind: check.kind,
                runs,
                step,
                result,
                stale: last_edit.is_some_and(|edit| edit > index),
            });
        }
    }
    found
}
