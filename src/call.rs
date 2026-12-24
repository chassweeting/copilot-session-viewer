//! Tool calls: labels, outcomes and evidence that a later retry succeeded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::event::elapsed;
use crate::json::{self, Value};
use crate::pattern::re;
use crate::shell::{Check, Checker, check_scopes};
use crate::text::{casefold, file_name, parent_name, safe_text, safe_value, seconds};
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
    pub label: String,
    pub start: Option<Stamp>,
    pub end_line: Option<usize>,
    pub elapsed: Option<f64>,
    pub outcome: String,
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
    let description = safe_value(&args["description"]);
    if !description.is_empty() {
        return description;
    }
    match name {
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
                "File read".into()
            } else {
                label
            }
        }
        "rg" | "glob" => {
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
        _ => name.into(),
    }
}

impl Call {
    pub fn start(data: &Value, line: usize, when: Option<Stamp>, context: &CallContext) -> Self {
        let mut name = safe_value(&data["toolName"]);
        if name.is_empty() {
            name = "unknown tool".into();
        }
        let args = parse_args(&data["arguments"]);
        let mut call = Call {
            line,
            label: call_label(&name, &args, context),
            start: when,
            outcome: "no completion".into(),
            cwd: context.cwd.clone(),
            ..Call::default()
        };
        match name.as_str() {
            "bash" if !has_shell_id(&args) => {
                call.checks = args["command"]
                    .as_str()
                    .map(check_scopes)
                    .unwrap_or_default();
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
        let Some(status) = status.captures(output) else {
            return;
        };
        self.outcome += &format!(", exit {}", &status[1]);
        self.flagged |= &status[1] != "0";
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
