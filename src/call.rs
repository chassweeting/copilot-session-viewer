//! Tool calls: labels, outcomes and evidence that a later retry succeeded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::ending::{Verification, verifications};
use crate::event::elapsed;
use crate::json::{self, Value};
use crate::pattern::re;
use crate::shell::{Check, Checker, check_scopes};
use crate::text::{
    casefold, estimated_tokens, estimated_value_tokens, file_name, log_lines, parent_name,
    safe_text, safe_value, seconds, split_lines,
};
use crate::time::Stamp;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RetryKey {
    Check { cwd: String, words: Vec<String> },
    SkillFile(String),
    Skill(String),
}

/// Session state that call labels depend on.
#[derive(Default)]
pub struct CallContext {
    pub cwd: String,
    /// Saved output paths and the line of the call that wrote each one.
    pub artifacts: HashMap<String, usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Call {
    pub line: usize,
    pub name: String,
    pub subagent: bool,
    pub label: String,
    /// Whether the label is the description that the model gave.
    described: bool,
    /// The start and end of the command and of the result.
    pub command: Vec<String>,
    pub result: Vec<String>,
    pub start: Option<Stamp>,
    pub end_line: Option<usize>,
    pub elapsed: Option<f64>,
    pub outcome: String,
    pub exit: Option<i64>,
    /// Whether a command such as `cd` reported an error, so that a nonzero exit
    /// code may not come from the check that ran with it.
    pub setup_failed: bool,
    /// The files that an editing tool was asked to change.
    pub edited: Vec<String>,
    pub verifications: Vec<Verification>,
    /// Estimated from the length of the arguments.
    pub argument_tokens: u64,
    /// As recorded, or estimated from the length of the result.
    pub result_tokens: u64,
    pub flagged: bool,
    checks: Vec<Check>,
    cwd: String,
    skill: String,
    skill_path: String,
    pub issue: String,
    pub diagnostic: String,
    passed: Vec<RetryKey>,
    pub retry_key: Option<RetryKey>,
    pub resolution: &'static str,
    pub retry_line: Option<usize>,
}

pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}

pub fn parse_args(args: &Value) -> Value {
    match args {
        Value::String(text) => json::parse(text.as_bytes())
            .filter(Value::is_object)
            .unwrap_or_default(),
        Value::Object(_) => args.clone(),
        _ => Value::Null,
    }
}

/// A shell ID as text, whether it was logged as a string or a number.
pub fn shell_id(args: &Value) -> Option<String> {
    match &args["shellId"] {
        Value::String(id) => Some(id.clone()),
        Value::Int(id) => Some(id.to_string()),
        _ => None,
    }
}

fn has_shell_id(args: &Value) -> bool {
    match &args["shellId"] {
        Value::Null | Value::Bool(false) => false,
        Value::String(id) => !id.is_empty(),
        Value::Int(id) => *id != 0,
        _ => true,
    }
}

fn compact_path(value: &Value, cwd: &str) -> String {
    let path = safe_value(value);
    let home = home();
    for (root, prefix) in [(cwd, ""), (home.to_str().unwrap_or(""), "~/")] {
        if !root.is_empty()
            && let Some(rest) = path
                .strip_prefix(root.trim_end_matches('/'))
                .and_then(|rest| rest.strip_prefix('/'))
        {
            return format!("{prefix}{rest}");
        }
    }
    path
}

fn call_label(name: &str, args: &Value, context: &CallContext) -> String {
    let label = match name {
        "view" => {
            let mut label = match context.artifacts.get(&safe_value(&args["path"])) {
                Some(line) => format!("Saved output from L{line}"),
                None => compact_path(&args["path"], &context.cwd),
            };
            if let Some([start, end]) = args["view_range"].as_array()
                && let (Some(start), Some(end)) = (start.as_i64(), end.as_i64())
            {
                let end = if end == -1 {
                    "end".into()
                } else {
                    end.to_string()
                };
                label += &format!(":{start}–{end}");
            }
            if label.is_empty() {
                label = "File read".into();
            }
            label
        }
        "rg" | "grep" | "glob" => {
            let paths = match &args["paths"] {
                Value::Array(paths) => paths.as_slice(),
                path => std::slice::from_ref(path),
            };
            let scope: Vec<_> = paths
                .iter()
                .map(|path| compact_path(path, &context.cwd))
                .collect();
            let scope = scope.join(", ");
            let scope = if scope.is_empty() { "." } else { &scope };
            format!("{} in {scope}", safe_value(&args["pattern"]))
        }
        "skill" => safe_value(&args["skill"]),
        "edit" | "create" => compact_path(&args["path"], &context.cwd),
        "bash" => {
            let command = safe_value(&args["command"]);
            let folder = re!(r#"\Acd (?:"[^"]*"|[^\s;&|]+) && "#).find(&command);
            command[folder.map_or(0, str::len)..].into()
        }
        "read_bash" | "stop_bash" => shell_id(args)
            .map(|id| format!("shell {}", safe_text(&id)))
            .unwrap_or_default(),
        "web_fetch" => safe_value(&args["url"]),
        "web_search" => safe_value(&args["query"]),
        "ask_user" => [&args["message"], &args["question"]]
            .map(safe_value)
            .concat(),
        _ => String::new(),
    };
    if label.is_empty() { name.into() } else { label }
}

/// The files that a patch adds, changes or deletes.
fn patched_files(patch: &str, cwd: &str) -> Vec<String> {
    split_lines(patch)
        .into_iter()
        .filter_map(|line| line.strip_prefix("*** ")?.split_once(" File: "))
        .filter(|(change, _)| matches!(*change, "Add" | "Update" | "Delete"))
        .map(|(_, path)| compact_path(&Value::String(path.into()), cwd))
        .collect()
}

/// The first and last lines of a command or result.
fn excerpt(text: &str) -> Vec<String> {
    const ENDS: usize = 10;
    let mut lines = log_lines(text);
    if lines.len() > 2 * ENDS + 1 {
        let hidden = lines.len() - 2 * ENDS;
        let gap = format!("… {hidden} more lines …");
        lines.splice(ENDS..ENDS + hidden, [gap]);
    }
    for line in &mut lines {
        if let Some((end, _)) = line.char_indices().nth(400) {
            line.truncate(end);
            line.push('…');
        }
    }
    lines
}

impl Call {
    pub fn start(data: &Value, line: usize, when: Option<Stamp>, context: &CallContext) -> Self {
        let mut name = safe_value(&data["toolName"]);
        if name.is_empty() {
            name = "unknown tool".into();
        }
        let args = parse_args(&data["arguments"]);
        let description = safe_value(&args["description"]);
        let patch = data["arguments"].as_str().unwrap_or("");
        let mut edited = match name.as_str() {
            "apply_patch" => patched_files(patch, &context.cwd),
            "edit" | "create" => vec![compact_path(&args["path"], &context.cwd)],
            _ => Vec::new(),
        };
        edited.retain(|path| !path.is_empty());
        let mut call = Call {
            line,
            described: !description.is_empty(),
            label: if !description.is_empty() {
                description
            } else if !edited.is_empty() {
                edited.join(", ")
            } else {
                call_label(&name, &args, context)
            },
            edited,
            command: excerpt(args["command"].as_str().unwrap_or("")),
            argument_tokens: estimated_value_tokens(&data["arguments"]),
            start: when,
            outcome: "no completion".into(),
            cwd: context.cwd.clone(),
            ..Call::default()
        };
        match name.as_str() {
            "bash" => {
                let command = args["command"].as_str().unwrap_or("");
                call.verifications = verifications(command);
                if !has_shell_id(&args) {
                    call.checks = check_scopes(command);
                }
            }
            "skill" => call.skill = safe_value(&args["skill"]),
            "view" => {
                let path = safe_value(&args["path"]);
                let folder = Path::new(&path).parent().and_then(Path::to_str);
                if file_name(&path) == "SKILL.md"
                    && let Some(folder) = folder
                    && parent_name(folder) == "skills"
                {
                    call.skill = file_name(folder).into();
                    let normal: PathBuf = Path::new(&path).components().collect();
                    call.skill_path = normal.to_string_lossy().into();
                }
            }
            _ => {}
        }
        call.name = name;
        call
    }

    pub fn complete(
        &mut self,
        data: &Value,
        line: usize,
        when: Option<Stamp>,
        context: &mut CallContext,
    ) {
        self.end_line = Some(line);
        self.elapsed = elapsed(self.start, when);
        let output = data["result"]["content"].as_str().unwrap_or("");
        self.flagged = data["success"] == Value::Bool(false);
        self.outcome = match data["success"].as_bool() {
            Some(false) => "tool failed",
            Some(true) => "tool completed",
            None => "tool outcome unknown",
        }
        .into();
        self.exit = data["shellExecution"]["exitCode"].as_i64();
        self.result_tokens = data["toolTelemetry"]["metrics"]["result_token_count"]
            .as_u64()
            .unwrap_or_else(|| estimated_tokens(output));
        let error = &data["error"];
        let message = safe_value(if error.is_object() {
            &error["message"]
        } else {
            error
        });
        if self.flagged && error["code"] == "denied" {
            self.deny(&message);
            return;
        }
        let diff = data["result"]["detailedContent"].as_str();
        self.result = excerpt(match self.name.as_str() {
            "edit" | "create" | "apply_patch" => diff.unwrap_or(output),
            _ => output,
        });
        if self.result.is_empty() {
            self.result = excerpt(&message);
        }
        if self.flagged
            && self.name == "view"
            && output.starts_with("Path ")
            && output.contains(" does not exist.")
        {
            self.outcome += ": file not found";
        }
        if matches!(self.name.as_str(), "bash" | "read_bash") {
            self.record_exit(output);
        }
        if !self.skill.is_empty() {
            self.record_skill(output, &message);
        }
        let saved = re!(r"\AOutput too large to read at once \([^\n]*?\)\. Saved to: ([^\n]+)");
        if let Some(saved) = saved.captures(output) {
            context.artifacts.insert(safe_text(&saved[1]), self.line);
            self.outcome += ", output saved";
        }
    }

    fn deny(&mut self, message: &str) {
        self.issue = "Permission denied".into();
        if casefold(message).contains("no interactive user response was available") {
            let revision =
                self.name == "bash" && casefold(&self.label) == "identify review skill revision";
            self.issue = if revision {
                "Could not verify skill version: permission required"
            } else {
                "Permission required"
            }
            .into();
            self.diagnostic =
                "The tool required approval, but no one was available to approve this call.".into();
        }
    }

    fn record_exit(&mut self, output: &str) {
        let status = re!(r"(?:^|\n)<shellId: [\w.-]+ completed with exit code (-?\d+)>\s*\z");
        let reported = || status.captures(output)?[1].parse().ok();
        let Some(exit) = self.exit.or_else(reported) else {
            return;
        };
        self.exit = Some(exit);
        self.outcome += &format!(", exit {exit}");
        self.flagged |= exit != 0;
        let setup_error = re!(
            r"(?m)^(?:(?:/[^\s]*/)?\w*sh: ?)?(?:(?:line )?\d+: ?)?(?:cd|set|export|tail|tee|cat)(?::\d+)?: "
        );
        self.setup_failed = exit != 0 && setup_error.find(output).is_some();
        for check in &self.checks {
            let checker = check.checker;
            let key = RetryKey::Check {
                cwd: self.cwd.clone(),
                words: check.words.clone(),
            };
            let same = self.checks.iter().filter(|c| c.checker == checker).count();
            let failure = checker.failure().find(output);
            if let Some(failure) = failure.filter(|_| self.flagged && same == 1) {
                self.issue = format!("{}: no passing recheck found", checker.kind());
                self.retry_key = Some(key);
                self.resolution = match checker.kind() {
                    "Lint" => "Lint recheck passed",
                    _ => "Formatting recheck passed",
                };
                let rule = re!(r"(?m)^([A-Z]+\d+) (Line too long \(\d+ > \d+\))$").find(output);
                self.diagnostic = match rule {
                    Some(rule) if checker == Checker::RuffCheck => rule.into(),
                    _ => safe_text(failure),
                };
            } else if check.can_pass
                && self.outcome == "tool completed, exit 0"
                && checker.success().is_match(output)
            {
                self.passed.push(key);
            }
        }
        let missing = re!(r"(?m)^E\s+ModuleNotFoundError: No module named '([\w.]+)'");
        if self.flagged
            && let Some(missing) = missing.captures(output)
        {
            self.issue = format!("Missing Python module: {}", &missing[1]);
        }
    }

    fn record_skill(&mut self, output: &str, message: &str) {
        let from_file = !self.skill_path.is_empty();
        let key = if from_file {
            RetryKey::SkillFile(self.skill_path.clone())
        } else {
            RetryKey::Skill(self.skill.clone())
        };
        let unavailable =
            re!(r"(?i)(?:not found|does not exist|unknown skill|no such skill|unavailable)");
        let missing = self.outcome.contains("file not found")
            || self.name == "skill" && unavailable.is_match(&format!("{output} {message}"));
        if self.flagged && missing {
            self.issue = format!("Skill unavailable: {}", self.skill);
            self.retry_key = Some(key);
            (self.diagnostic, self.resolution) = if from_file {
                (
                    "The skill file was not found.".into(),
                    "Skill file read on retry",
                )
            } else {
                (
                    "The requested skill was not available.".into(),
                    "Skill loaded on retry",
                )
            };
        } else if self.outcome == "tool completed" {
            self.passed.push(key);
        }
    }

    /// A verb and what it applies to, such as `Read` and a path.
    pub fn action(&self) -> (&'static str, &str) {
        if self.described {
            return ("", &self.label);
        }
        let verb = match self.name.as_str() {
            "task_complete" => return ("", "Marked the task complete"),
            _ if self.label == self.name => "Used",
            "view" => "Read",
            "edit" | "apply_patch" => "Edited",
            "create" => "Created",
            "skill" => "Loaded skill",
            "bash" => "Ran",
            "read_bash" => "Checked",
            "stop_bash" => "Stopped",
            "rg" | "grep" => "Searched for",
            "glob" => "Looked for files matching",
            "web_fetch" => "Fetched",
            "web_search" => "Searched the web for",
            "ask_user" => "Asked you:",
            _ => "Used",
        };
        (verb, &self.label)
    }

    pub fn outcome_label(&self) -> String {
        if self.retry_line.is_some() {
            return self.resolution.into();
        }
        if !self.issue.is_empty() {
            return self.issue.clone();
        }
        let outcome = self.outcome.as_str();
        let outcome = outcome.strip_prefix("tool completed, ").unwrap_or(outcome);
        let outcome = outcome.strip_prefix("tool failed: ").unwrap_or(outcome);
        match self.outcome.as_str() {
            "tool completed" | "tool completed, exit 0" => return "✓".into(),
            "tool completed, exit 0, output saved" => return "✓ Output saved".into(),
            "tool failed" => return "Failed".into(),
            _ => {}
        }
        let outcome = re!(r", exit 0\b").replace_all(outcome, |_| String::new());
        let outcome = re!(r"\bexit (-?\d+)\b")
            .replace_all(&outcome, |found| format!("check result ({})", &found[1]));
        let mut chars = outcome.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default()
    }

    /// Whether the tool itself worked, whatever its command reported.
    pub fn succeeded(&self) -> bool {
        self.outcome.starts_with("tool completed")
    }

    pub fn exit_code(&self) -> Option<&str> {
        re!(r"\bexit (-?\d+)").captures(&self.outcome)?.get(1)
    }

    /// Values for the line, tool, target, outcome and time columns.
    pub fn fields(&self) -> [String; 5] {
        [
            format!("L{}", self.line),
            self.name.clone(),
            self.label.clone(),
            self.outcome_label(),
            seconds(self.elapsed),
        ]
    }

    pub fn source_lines(&self) -> String {
        match self.end_line {
            Some(end) => format!("L{}–L{end}", self.line),
            None => format!("L{}", self.line),
        }
    }
}

/// Clear warnings whose exact check or skill succeeded in a later call.
pub fn match_rechecks(calls: &mut [Call]) {
    let mut pending: HashMap<RetryKey, Vec<usize>> = HashMap::new();
    for i in 0..calls.len() {
        if let Some(key) = calls[i].retry_key.clone() {
            pending.entry(key).or_default().push(i);
        }
        let (line, end_line) = (calls[i].line, calls[i].end_line);
        for key in calls[i].passed.clone() {
            for &earlier in pending.get(&key).into_iter().flatten() {
                let earlier = &mut calls[earlier];
                if earlier.end_line < Some(line) && earlier.retry_line.is_none() {
                    earlier.retry_line = end_line;
                    earlier.flagged = false;
                }
            }
        }
    }
}
