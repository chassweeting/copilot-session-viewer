//! A session as JSON, for scripts and agents. Each view gives the numbers that
//! the next, more detailed one needs.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;

use crate::call::{Call, CallContext, parse_args, shell_id};
use crate::ending::{Outcome, checked, edited_files, outcome};
use crate::event::{Event, for_each_event, invalid, iso_format, user_text};
use crate::json::Value;
use crate::link::{Starts, link_by_prompt};
use crate::resolve;
use crate::session::{ChildCache, Input, Snapshot, child_row, read_snapshot, session_elapsed};
use crate::shell::{Launch, Launches, commands};
use crate::step::{Step, Usage, is_final};
use crate::text::{file_name, safe_value};

const USAGE: &str = "usage: copilot-sessions export [-h] session [view] [--full]";
const HELP: &str = "
Print a Copilot CLI session as JSON. Nothing in the log is run.

positional arguments:
  session              events.jsonl file or session directory

views, from the least detail to the most:
  (none)               every input, with its ending, cost and children
  --input N            one input: its model requests, tool calls and children
  --input N --request N
                       one request: its whole message, and each call's result
  --line N             one log line: a tool call and its result, a message,
                       a compaction summary or a loaded skill

other views:
  --evidence           tool warnings, retries, unfinished calls and shells, here
                       and in linked child sessions, and what couldn't be followed
  --timeline           visible messages and milestones
  --activity           the timeline, with the start and end of each tool call
  --available          the tools that the model could use

options:
  --lines FIRST LAST   limit --input, --timeline or --activity to these log lines
  --full               don't shorten long text
  -h, --help           show this help message and exit

Input and request numbers are the ones on screen, with inputs in log order. A
subagent is numbered under the input that started it, such as 4.2. Totals leave
out children. Shortened text has a matching ..._omitted_characters field. The
model's private reasoning is never included.";

/// Characters to keep of text in a list, in a detailed view, and on its own.
const SHORT: usize = 300;
const MEDIUM: usize = 2_000;
const LONG: usize = 8_000;

#[derive(Debug, PartialEq)]
enum View {
    Overview,
    Input(String),
    Request(String, usize),
    Line(usize),
    Evidence,
    Timeline,
    Activity,
    Available,
}

#[derive(Debug, PartialEq)]
pub struct Options {
    path: PathBuf,
    view: View,
    lines: Option<(usize, usize)>,
    full: bool,
}

/// Read the arguments after `export`; `None` asks for help.
pub fn parse_options(args: impl Iterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut args = args;
    let (mut path, mut view, mut request, mut lines) = (None, None, None, None);
    let (mut full, mut options) = (false, true);
    while let Some(arg) = args.next() {
        let flag = arg.to_str().filter(|_| options).unwrap_or("").to_string();
        let mut value = || {
            let value = args.next().and_then(|value| value.into_string().ok());
            value.ok_or_else(|| format!("{flag} needs a number"))
        };
        let count = |value: &str| match value.parse() {
            Ok(number @ 1..) => Ok(number),
            _ => Err(format!("{flag} needs a number from 1, not {value}")),
        };
        let next = match flag.as_str() {
            "-h" | "--help" => return Ok(None),
            "--" => {
                options = false;
                continue;
            }
            "--full" => {
                full = true;
                continue;
            }
            "--lines" => {
                let (first, last) = (count(&value()?)?, count(&value()?)?);
                if first > last {
                    return Err("--lines needs the first line before the last".into());
                }
                lines = Some((first, last));
                continue;
            }
            "--request" => {
                request = Some(count(&value()?)?);
                continue;
            }
            "--input" => {
                let number = value()?;
                for part in number.split('.') {
                    count(part)?;
                }
                View::Input(number)
            }
            "--line" => View::Line(count(&value()?)?),
            "--evidence" => View::Evidence,
            "--timeline" => View::Timeline,
            "--activity" => View::Activity,
            "--available" => View::Available,
            _ if flag.len() > 1 && flag.starts_with('-') => {
                return Err(format!("unrecognized arguments: {flag}"));
            }
            _ if path.is_some() => return Err("expected only one session".into()),
            _ => {
                path = Some(PathBuf::from(arg));
                continue;
            }
        };
        if view.replace(next).is_some() {
            return Err("choose only one view".into());
        }
    }
    let view = match (view.unwrap_or(View::Overview), request) {
        (View::Input(input), Some(request)) => View::Request(input, request),
        (_, Some(_)) => return Err("--request needs --input".into()),
        (view, None) => view,
    };
    if lines.is_some() && !matches!(view, View::Input(_) | View::Timeline | View::Activity) {
        return Err("--lines needs --input, --timeline or --activity".into());
    }
    Ok(Some(Options {
        path: path.ok_or("a session is required")?,
        view,
        lines,
        full,
    }))
}

pub fn main(args: impl Iterator<Item = OsString>) -> ExitCode {
    let text = match parse_options(args) {
        Ok(None) => format!("{USAGE}\n{HELP}"),
        Ok(Some(options)) => match export(&options) {
            Ok(value) => value.to_json(0),
            Err(err) => {
                eprintln!("copilot-sessions: {err}");
                return ExitCode::FAILURE;
            }
        },
        Err(err) => {
            eprintln!("{USAGE}\ncopilot-sessions: error: {err}");
            return ExitCode::from(2);
        }
    };
    match writeln!(io::stdout(), "{text}") {
        // The reader, such as `head`, had enough.
        Err(err) if err.kind() != io::ErrorKind::BrokenPipe => {
            eprintln!("copilot-sessions: {err}");
            ExitCode::FAILURE
        }
        _ => ExitCode::SUCCESS,
    }
}

pub fn export(options: &Options) -> io::Result<Value> {
    let log = Log {
        path: &resolve(&options.path)?,
        full: options.full,
    };
    let view = match &options.view {
        View::Overview => log.overview()?,
        View::Input(number) => log.input(number, options.lines)?,
        View::Request(number, request) => log.request(number, *request)?,
        View::Line(line) => log.line(*line)?,
        View::Evidence => log.evidence()?,
        View::Timeline | View::Activity => {
            let calls = options.view == View::Activity;
            Fields::default().list("rows", log.rows(calls, options.lines)?)
        }
        View::Available => Fields::default().list("tool_snapshots", log.inventory()?.snapshots),
    };
    Ok(Fields::default()
        .with("log", path_text(log.path))
        .join(view)
        .into())
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// An object being built. Nulls, empty text and empty lists are left out.
#[derive(Default)]
struct Fields(Vec<(String, Value)>);

impl Fields {
    fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        let empty = match &value {
            Value::Null => true,
            Value::String(text) => text.is_empty(),
            Value::Array(items) => items.is_empty(),
            _ => false,
        };
        if !empty {
            self.0.push((key.into(), value));
        }
        self
    }

    /// Add a list that was asked for, even when it is empty.
    fn list<T: Into<Value>>(mut self, key: &str, items: Vec<T>) -> Self {
        self.0.push((key.into(), items.into()));
        self
    }

    /// Add a flag only when it is set.
    fn mark(self, key: &str, set: bool) -> Self {
        self.with(key, set.then_some(true))
    }

    /// Add a count only when there is something to count.
    fn count(self, key: &str, count: usize) -> Self {
        self.with(key, (count > 0).then_some(count))
    }

    fn join(mut self, other: Fields) -> Self {
        self.0.extend(other.0);
        self
    }

    fn without(mut self, names: &[&str]) -> Self {
        self.0.retain(|(name, _)| !names.contains(&name.as_str()));
        self
    }
}

impl From<Fields> for Value {
    fn from(fields: Fields) -> Self {
        Value::Object(fields.0)
    }
}

/// Shorten a text, and say how many characters were left out. Longer limits
/// keep the end too, because that is where a command reports its result.
fn cut(text: &str, limit: usize) -> (String, usize) {
    let count = text.chars().count();
    if count <= limit {
        return (text.into(), 0);
    }
    let tail = if limit >= MEDIUM { limit / 2 } else { 0 };
    let at = |index| {
        let found = text.char_indices().nth(index);
        found.map_or(text.len(), |(at, _)| at)
    };
    let (start, end) = (&text[..at(limit - tail)], &text[at(count - tail)..]);
    let short = format!("{start} […] {end}");
    (short.trim_end().into(), count - limit)
}

/// Shorten every string in a value.
fn cut_value(value: &Value, limit: usize) -> (Value, usize) {
    let mut omitted = 0;
    let mut shorten = |value: &Value| {
        let (value, count) = cut_value(value, limit);
        omitted += count;
        value
    };
    let value = match value {
        Value::String(text) => {
            let (text, count) = cut(text, limit);
            return (text.into(), count);
        }
        Value::Array(items) => Value::Array(items.iter().map(shorten).collect()),
        Value::Object(fields) => {
            let fields = fields.iter();
            Value::Object(fields.map(|(k, v)| (k.clone(), shorten(v))).collect())
        }
        other => other.clone(),
    };
    (value, omitted)
}

fn time(event: &Event) -> Value {
    event.when.map(|_| iso_format(event.when)).into()
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

fn usage_fields(count: impl Fn(fn(&Usage) -> Option<u64>) -> Option<u64>) -> Fields {
    let credits = count(|u| u.nano_credits).map(|nano| round(nano as f64 / 1e9, 3));
    let seconds = count(|u| u.millis).map(|millis| round(millis as f64 / 1e3, 1));
    Fields::default()
        .with("input_tokens", count(|u| u.input))
        .with("cached_tokens", count(|u| u.cache_read))
        .with("output_tokens", count(|u| u.output))
        .with("reasoning_tokens", count(|u| u.reasoning))
        .with("credits", credits)
        .with("model_seconds", seconds)
}

fn ending(item: &Input) -> &'static str {
    match outcome(item) {
        Outcome::Answered => "answered",
        Outcome::MarkedComplete => "marked complete",
        Outcome::Interrupted => "interrupted",
        Outcome::Message => "ended with a message",
        Outcome::Unknown => "unknown",
    }
}

/// The fields worth listing from a log record that isn't a message or a call.
fn milestone(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "session.start" => &[
            "copilotVersion",
            "selectedModel",
            "reasoningEffort",
            "autoTier",
        ],
        "session.model_change" => &["previousModel", "newModel", "reasoningEffort", "source"],
        "session.auto_mode_resolved" => &["autoTier", "chosenModel", "fallback"],
        "session.mode_changed" => &["previousMode", "newMode"],
        "session.compaction_complete" => &["success", "messagesRemoved", "trigger"],
        "session.context_changed" => &["branch", "headCommit"],
        "session.error" => &["errorType", "message"],
        "subagent.failed" => &["agentName", "error"],
        "skill.invoked" | "skill.invoked_ref" => &["name", "model", "source", "trigger"],
        "abort" => &["reason"],
        _ => return None,
    })
}

/// The number of each input: its place on screen, then its place under a parent.
fn numbers(snapshot: &Snapshot) -> Vec<String> {
    fn add(inputs: &[Rc<Input>], index: usize, name: String, found: &mut [String]) {
        for (i, launch) in inputs[index].children.iter().enumerate() {
            if let Some(child) = launch.input.filter(|&child| found[child].is_empty()) {
                add(inputs, child, format!("{name}.{}", i + 1), found);
            }
        }
        found[index] = name;
    }
    let inputs = &snapshot.inputs;
    let mut found = vec![String::new(); inputs.len()];
    let top = (0..inputs.len()).filter(|&i| !inputs[i].nested);
    for (i, index) in top.enumerate() {
        add(inputs, index, (i + 1).to_string(), &mut found);
    }
    found
}

/// Each step with its request number, as on screen. Notes have none.
fn numbered(item: &Input) -> impl Iterator<Item = (Option<usize>, &Step)> {
    item.steps.all.iter().scan(0, |number, step| {
        *number += usize::from(step.is_request);
        Some((step.is_request.then_some(*number), step))
    })
}

fn child_log(path: &Path, launch: &Launch) -> PathBuf {
    let root = path.parent().and_then(Path::parent).unwrap_or(path);
    root.join(&launch.session).join("events.jsonl")
}

/// What is in a log as a whole.
#[derive(Default)]
struct Inventory {
    first: Value,
    last: Value,
    events: BTreeMap<String, usize>,
    tools: BTreeMap<String, usize>,
    /// Usage records by model and effort, in the order they first appear.
    models: Vec<((String, String), usize)>,
    snapshots: Vec<Value>,
    milestones: Vec<Value>,
}

struct Log<'a> {
    path: &'a Path,
    full: bool,
}

impl Log<'_> {
    /// A value, and how much of its text was left out.
    fn short(&self, key: &str, value: &Value, limit: usize) -> Fields {
        let limit = if self.full { usize::MAX } else { limit };
        let (value, omitted) = cut_value(value, limit);
        Fields::default()
            .with(key, value)
            .count(&format!("{key}_omitted_characters"), omitted)
    }

    fn text(&self, key: &str, text: &str, limit: usize) -> Fields {
        self.short(key, &text.into(), limit)
    }

    /// What a call did, without its full command and result.
    fn call_fields(&self, call: &Call) -> Fields {
        Fields::default()
            .with("line", call.line)
            .with("end_line", call.end_line)
            .with("tool", call.name.as_str())
            .join(self.text("target", &call.label, SHORT))
            .with("outcome", call.outcome.as_str())
            .with("seconds", call.elapsed.map(|seconds| round(seconds, 1)))
            .mark("flagged", call.flagged)
            .with("issue", call.issue.as_str())
            .with("diagnostic", call.diagnostic.as_str())
            .with("retry_line", call.retry_line)
            .with("resolution", call.retry_line.map(|_| call.resolution))
    }

    fn row(&self, event: &Event) -> Fields {
        Fields::default()
            .with("line", event.line)
            .with("time", time(event))
            .with("type", event.kind.as_str())
            .mark("subagent", event.subagent)
    }

    fn milestone(&self, event: &Event, names: &[&str]) -> Fields {
        names.iter().fold(self.row(event), |row, name| {
            row.join(self.short(name, &event.data[*name], SHORT))
        })
    }

    fn inventory(&self) -> io::Result<Inventory> {
        let mut found = Inventory::default();
        for_each_event(self.path, |event| {
            let data = &event.data;
            if event.line == 1 {
                found.first = time(&event);
            }
            found.last = time(&event);
            *found.events.entry(event.kind.clone()).or_default() += 1;
            match event.kind.as_str() {
                "session.tool_baseline" => {
                    let tools = data["tools"].as_array().unwrap_or_default();
                    let names = tools.iter().map(|tool| safe_value(&tool["name"]));
                    let names: Vec<String> = names.filter(|name| !name.is_empty()).collect();
                    let row = self.row(&event).with("count", names.len());
                    found.snapshots.push(row.with("tools", names).into());
                }
                "session.usage_record" => {
                    let usage = &data["usage"];
                    let key = (
                        safe_value(&usage["model"]),
                        safe_value(&usage["reasoningEffort"]),
                    );
                    match found.models.iter_mut().find(|(model, _)| *model == key) {
                        Some((_, count)) => *count += 1,
                        None => found.models.push((key, 1)),
                    }
                }
                "tool.execution_start" => {
                    let name = safe_value(&data["toolName"]);
                    *found.tools.entry(name).or_default() += 1;
                }
                kind => {
                    if let Some(names) = milestone(kind) {
                        found.milestones.push(self.milestone(&event, names).into());
                    }
                }
            }
            Ok(())
        })?;
        Ok(found)
    }

    fn overview(&self) -> io::Result<Fields> {
        let snapshot = read_snapshot(self.path, &mut Starts::default())?;
        let found = self.inventory()?;
        let cache = &mut ChildCache::new();
        let mut inputs = Vec::new();
        for (item, number) in snapshot.inputs.iter().zip(numbers(&snapshot)) {
            if !item.nested {
                let children = self.children(item, &number, &snapshot, cache, false);
                inputs.push(self.summary(item, &number).with("children", children));
            }
        }
        let counts = |counts: BTreeMap<String, usize>| {
            let fields = counts.into_iter().map(|(name, count)| (name, count.into()));
            Value::Object(fields.collect())
        };
        // `--available` has the names, because there can be hundreds.
        let snapshots = found.snapshots.into_iter().map(|snapshot| match snapshot {
            Value::Object(fields) => Fields(fields).without(&["tools"]).into(),
            other => other,
        });
        let models = found.models.into_iter().map(|((model, effort), requests)| {
            Fields::default()
                .with("model", model)
                .with("effort", effort)
                .with("requests", requests)
        });
        Ok(Fields::default()
            .with("first", found.first)
            .with("last", found.last)
            .list("inputs", inputs)
            .count("unassigned_records", snapshot.unassigned)
            .with("model_usage", models.collect::<Vec<_>>())
            .with("milestones", found.milestones)
            .with("tool_starts", counts(found.tools))
            .with("tool_snapshots", snapshots.collect::<Vec<Value>>())
            .with("event_types", counts(found.events)))
    }

    /// What an input asked for, how it ended and what it used.
    fn summary(&self, item: &Input, number: &str) -> Fields {
        let elapsed = session_elapsed(item);
        let flagged = item.tools.iter().filter(|call| call.flagged).count();
        Fields::default()
            .with("input", number)
            .with("line", item.line)
            .with("agent", item.agent.as_str())
            .join(self.text("text", &item.text, SHORT))
            .with("started", item.start.map(|_| iso_format(item.start)))
            .with(
                "elapsed_seconds",
                elapsed.value.map(|value| round(value, 1)),
            )
            .mark("elapsed_is_lower_bound", elapsed.label.starts_with('≥'))
            .with("ending", ending(item))
            .with("models", item.models.clone())
            .with("skills", item.skills.clone())
            .with("requests", item.requests())
            .join(usage_fields(|count| item.total(count)))
            .with("tool_calls", item.tools.len())
            .count("flagged_calls", flagged)
            .count("compactions", item.steps.compactions().count())
    }

    /// The child sessions and subagents of an input.
    fn children(
        &self,
        item: &Input,
        number: &str,
        snapshot: &Snapshot,
        cache: &mut ChildCache,
        conclusions: bool,
    ) -> Vec<Fields> {
        let mut children = Vec::new();
        for (i, launch) in item.children.iter().enumerate() {
            let number = format!("{number}.{}", i + 1);
            let started = Fields::default().with("started_by_line", launch.line);
            if let Some(child) = snapshot.nested(launch) {
                let nested = self.children(&child, &number, snapshot, cache, false);
                let mut fields = started.join(self.summary(&child, &number));
                if conclusions {
                    let steps = child.steps.all.iter().rev();
                    let mut said = steps.filter(|step| !step.message.is_empty());
                    let last = said.clone().next();
                    // An unmarked message may only be a progress note.
                    let (key, step) = match said.find(|step| step.is_answer) {
                        Some(answer) => ("conclusion", Some(answer)),
                        None => ("last_message", last),
                    };
                    if let Some(step) = step {
                        fields = fields
                            .count(&format!("{key}_line"), step.message_line)
                            .join(self.text(key, &step.message.join("\n"), LONG));
                    }
                }
                children.push(fields.with("children", nested));
                continue;
            }
            let started = started
                .with("session", launch.session.as_str())
                .with("log", path_text(&child_log(self.path, launch)))
                .mark("found_by_prompt", launch.inferred);
            let row = child_row(self.path, launch, cache);
            let about = row.child.clone().unwrap_or_default();
            if about.log_unavailable {
                children.push(started.mark("log_unavailable", true));
                continue;
            }
            // `started_by_line` already has this line, and the log has the input.
            let summary = self.summary(&row, &number).without(&["input", "line"]);
            let mut child = started.join(summary);
            if conclusions {
                child = child
                    .count("conclusion_line", about.conclusion_line)
                    .join(self.text("conclusion", &about.conclusion, LONG));
            }
            children.push(child);
        }
        children
    }

    fn find(&self, number: &str) -> io::Result<(Snapshot, Rc<Input>)> {
        let snapshot = read_snapshot(self.path, &mut Starts::default())?;
        let numbers = numbers(&snapshot);
        let find = |number: &str| {
            let index = numbers.iter().position(|found| found == number)?;
            Some(snapshot.inputs[index].clone())
        };
        if let Some(item) = find(number) {
            return Ok((snapshot, item));
        }
        let session = number.rsplit_once('.').and_then(|(parent, child)| {
            let at = child.parse::<usize>().ok()?.checked_sub(1)?;
            let parent = find(parent)?;
            Some(child_log(self.path, parent.children.get(at)?))
        });
        Err(invalid(match session {
            Some(log) => format!("input {number} is another session: {}", log.display()),
            None => {
                let count = snapshot.top_level().count();
                format!("no input {number}; the session has {count}")
            }
        }))
    }

    fn input(&self, number: &str, lines: Option<(usize, usize)>) -> io::Result<Fields> {
        let (snapshot, item) = self.find(number)?;
        let requests: Vec<Option<usize>> = numbered(&item).map(|(number, _)| number).collect();
        let checks = checked(&item).into_iter().map(|check| {
            Fields::default()
                .with("kind", check.kind)
                .with("runs", check.runs)
                .with("last_result", check.result)
                .with("request", requests[check.step])
                .with("line", item.steps.all[check.step].line)
                .mark("files_edited_since", check.stale)
        });
        let is_shown = |step: &Step| {
            let calls = step.calls.iter().map(|&i| &item.tools[i]);
            let calls = calls.flat_map(|call| [Some(call.line), call.end_line]);
            let mut all = calls.flatten().chain([step.line, step.message_line]);
            lines.is_none_or(|(first, last)| all.any(|line| (first..=last).contains(&line)))
        };
        let steps = numbered(&item).filter(|(_, step)| is_shown(step));
        let steps = steps.map(|(number, step)| {
            let calls = step.calls.iter().map(|&i| self.call_fields(&item.tools[i]));
            self.step(number, step, SHORT)
                .with("calls", calls.collect::<Vec<_>>())
        });
        let children = self.children(&item, number, &snapshot, &mut ChildCache::new(), true);
        let summary = self.summary(&item, number);
        Ok(summary
            .without(&["text", "text_omitted_characters"])
            .join(self.text("text", item.quoted_text.trim(), LONG))
            .with("notes", item.warnings.iter().cloned().collect::<Vec<_>>())
            .with("files_edited", edited_files(&item))
            .with("checks", checks.collect::<Vec<_>>())
            .with("children", children)
            .list("steps", steps.collect::<Vec<_>>()))
    }

    /// A model request or a note, without its calls.
    fn step(&self, number: Option<usize>, step: &Step, limit: usize) -> Fields {
        let fields = Fields::default()
            .with("request", number)
            .with("line", step.line)
            .mark("subagent", step.subagent)
            .with("model", step.model.as_str())
            .with("effort", step.effort.as_str());
        if let Some(compaction) = &step.compaction {
            return fields
                .with("note", step.note.trim_start_matches("≈ "))
                .with("trigger", compaction.trigger.as_str())
                .with("messages_before", compaction.messages)
                .with("summary_model", compaction.model.as_str())
                .join(usage_fields(|count| count(&compaction.usage)));
        }
        let usage = step.usage.as_ref();
        fields
            .with("note", step.note.as_str())
            .join(usage_fields(|count| usage.and_then(count)))
            .mark("final_answer", step.is_answer)
            .count("message_line", step.message_line)
            .join(self.text("message", &step.message.join("\n"), limit))
    }

    fn request(&self, number: &str, request: usize) -> io::Result<Fields> {
        let (_, item) = self.find(number)?;
        let Some((_, step)) = numbered(&item).find(|(number, _)| *number == Some(request)) else {
            let count = item.steps.all.iter().filter(|step| step.is_request).count();
            return Err(invalid(format!(
                "no request {request}; input {number} has {count}"
            )));
        };
        let calls: Vec<&Call> = step.calls.iter().map(|&i| &item.tools[i]).collect();
        let records = self.records(&calls)?;
        let calls = calls
            .into_iter()
            .map(|call| self.call(call, &records, MEDIUM));
        Ok(Fields::default()
            .with("input", number)
            .join(self.step(Some(request), step, LONG))
            .with("calls", calls.collect::<Vec<_>>()))
    }

    /// The log records of some calls, by line.
    fn records(&self, calls: &[&Call]) -> io::Result<HashMap<usize, Event>> {
        let lines = calls
            .iter()
            .flat_map(|call| [Some(call.line), call.end_line]);
        let lines: HashSet<usize> = lines.flatten().collect();
        let mut found = HashMap::new();
        for_each_event(self.path, |event| {
            if lines.contains(&event.line) {
                found.insert(event.line, event);
            }
            Ok(())
        })?;
        Ok(found)
    }

    /// A call with its arguments and result.
    fn call(&self, call: &Call, records: &HashMap<usize, Event>, limit: usize) -> Fields {
        let mut fields = self.call_fields(call).mark("subagent", call.subagent);
        if let Some(start) = records.get(&call.line) {
            let logged = &start.data["arguments"];
            let args = match parse_args(logged) {
                Value::Null => logged.clone(),
                args => args,
            };
            fields = fields.join(self.short("arguments", &args, limit));
        }
        let Some(end) = call.end_line.and_then(|line| records.get(&line)) else {
            return fields;
        };
        let (result, error) = (&end.data["result"], &end.data["error"]);
        // The screen leaves out what a denied call reported too.
        if error["code"] == "denied" {
            return fields.mark("denied", true);
        }
        let output = result["content"].as_str().unwrap_or("");
        fields = fields.join(self.text("result", output, limit));
        let is_edit = matches!(call.name.as_str(), "edit" | "create" | "apply_patch");
        if let Some(diff) = result["detailedContent"].as_str()
            && is_edit
            && diff != output
        {
            fields = fields.join(self.text("diff", diff, limit));
        }
        let error = if error.is_object() {
            &error["message"]
        } else {
            error
        };
        match error.as_str() {
            Some(error) if error != output => fields.join(self.text("error", error, limit)),
            _ => fields,
        }
    }

    fn line(&self, line: usize) -> io::Result<Fields> {
        let mut found = None;
        let mut count = 0;
        let mut skills: HashMap<String, usize> = HashMap::new();
        for_each_event(self.path, |event| {
            count = event.line;
            if event.line < line && event.kind == "skill.invoked" {
                skills.insert(safe_value(&event.data["name"]), event.line);
            }
            if event.line == line {
                found = Some(event);
            }
            Ok(())
        })?;
        let event = found.ok_or_else(|| invalid(format!("no line {line}; the log has {count}")))?;
        let snapshot = read_snapshot(self.path, &mut Starts::default())?;
        let place = place(&snapshot, line);
        let (kind, data) = (event.kind.as_str(), &event.data);
        if matches!(kind, "tool.execution_start" | "tool.execution_complete") {
            let activity = Activity::read(self.path)?;
            let mut calls = snapshot.inputs.iter().flat_map(|item| &item.tools);
            let is_at = |call: &&Call| call.line == line || call.end_line == Some(line);
            let call = calls.find(is_at);
            if let Some(call) = call.or_else(|| activity.calls.iter().find(is_at)) {
                let records = self.records(&[call])?;
                return Ok(place.join(self.call(call, &records, LONG)));
            }
            let note = "This completion has no matching start.";
            return Ok(place.join(self.row(&event)).with("note", note));
        }
        let names = milestone(kind);
        let row = place.join(self.milestone(&event, names.unwrap_or_default()));
        let text = |key: &str| self.short("text", &data[key], LONG);
        Ok(match kind {
            "user.message" => {
                if user_text(data).is_empty() && data["content"] != "" {
                    let note = "Copilot added this message, so its text is left out.";
                    row.mark("added_by_copilot", true).with("note", note)
                } else {
                    row.join(text("content"))
                }
            }
            "assistant.message" => {
                let tools = data["toolRequests"].as_array().unwrap_or_default();
                let tools = tools.iter().map(|tool| safe_value(&tool["name"]));
                row.with("model", safe_value(&data["model"]))
                    .mark("final_answer", is_final(data))
                    .with("requested_tools", tools.collect::<Vec<_>>())
                    .join(text("content"))
            }
            "session.task_complete" => row.join(text("summary")),
            "session.compaction_complete" => row.join(text("summaryContent")),
            "skill.invoked" | "system.notification" => row.join(text("content")),
            "skill.invoked_ref" => {
                let loaded = skills.get(&safe_value(&data["name"]));
                row.with("content_line", loaded.copied())
            }
            _ if names.is_some() => row,
            _ => {
                let Value::Object(fields) = data else {
                    return Ok(row);
                };
                let names = fields.iter().map(|(name, _)| name.as_str());
                let note = "The contents of this kind of record aren't exported.";
                row.with("fields", names.collect::<Vec<_>>())
                    .with("note", note)
            }
        })
    }

    fn rows(&self, calls: bool, lines: Option<(usize, usize)>) -> io::Result<Vec<Value>> {
        const ROW: usize = 500;
        let mut rows = Vec::new();
        let mut pending: HashMap<String, (usize, String)> = HashMap::new();
        for_each_event(self.path, |event| {
            let data = &event.data;
            let id = safe_value(&data["toolCallId"]);
            let said = |text: String| {
                let row = self.row(&event).mark("final_answer", is_final(data));
                (!text.is_empty()).then(|| row.join(self.text("text", &text, ROW)))
            };
            let row = match event.kind.as_str() {
                "user.message" => said(user_text(data)),
                "assistant.message" => said(safe_value(&data["content"])),
                "session.task_complete" => said(safe_value(&data["summary"])),
                "tool.execution_start" => {
                    let name = safe_value(&data["toolName"]);
                    let args = parse_args(&data["arguments"]);
                    let purpose = [&args["description"], &args["agent_type"]].map(safe_value);
                    let purpose = purpose.into_iter().find(|text| !text.is_empty());
                    let row = self.row(&event).with("tool", name.as_str());
                    if !id.is_empty() {
                        pending.insert(id, (event.line, name));
                    }
                    Some(row.join(self.text("purpose", &purpose.unwrap_or_default(), ROW)))
                }
                "tool.execution_complete" => {
                    let (line, name) = pending.remove(&id).unzip();
                    Some(
                        self.row(&event)
                            .with("tool", name)
                            .with("start_line", line)
                            .with("success", data["success"].as_bool())
                            .with("exit", data["shellExecution"]["exitCode"].as_i64()),
                    )
                }
                kind => milestone(kind).map(|names| self.milestone(&event, names)),
            };
            let wanted = lines.is_none_or(|(first, last)| (first..=last).contains(&event.line));
            if let Some(row) = row
                && wanted
                && (calls || !event.kind.starts_with("tool."))
            {
                rows.push(row.into());
            }
            Ok(())
        })?;
        Ok(rows)
    }

    /// Calls with a warning, a retry or no completion, and shells left running.
    fn observations(&self, snapshot: &Snapshot, activity: &Activity) -> Vec<Fields> {
        let numbers = numbers(snapshot);
        let all = activity.calls.iter().map(|call| (call.line, (call, "")));
        let mut calls: BTreeMap<usize, (&Call, &str)> = all.collect();
        for (item, number) in snapshot.inputs.iter().zip(&numbers) {
            for call in &item.tools {
                calls.insert(call.line, (call, number));
            }
        }
        let mut found = Vec::new();
        for (call, number) in calls.into_values() {
            let status = if call.retry_line.is_some() {
                "matching_retry"
            } else if call.end_line.is_none() {
                "no_completion"
            } else if call.flagged {
                "needs_context"
            } else {
                continue;
            };
            let about = Fields::default()
                .with("status", status)
                .with("input", number);
            found.push(about.join(self.call_fields(call).without(&["flagged"])));
        }
        for (shell, line) in &activity.shells {
            let about = Fields::default().with("status", "background_no_completion");
            found.push(about.with("line", *line).with("shell", shell.as_str()));
        }
        found
    }

    /// Things to look into, in this log and its linked child sessions.
    fn evidence(&self) -> io::Result<Fields> {
        let mut found = Evidence::default();
        let mut pending = VecDeque::from([self.path.to_path_buf()]);
        let mut visited = HashSet::new();
        while let Some(log) = pending.pop_front() {
            if !visited.insert(log.canonicalize().unwrap_or_else(|_| log.clone())) {
                continue;
            }
            match found.read(self, &log) {
                Ok(children) => pending.extend(children),
                Err(err) if log == self.path => return Err(err),
                Err(err) => found.coverage.push(
                    Fields::default()
                        .with("log", path_text(&log))
                        .with("issue", format!("Log unavailable: {err}")),
                ),
            }
        }
        Ok(Fields::default()
            .list("sessions", found.sessions)
            .list("links", found.links)
            .list("coverage", found.coverage))
    }
}

/// The input and request that a line belongs to.
fn place(snapshot: &Snapshot, line: usize) -> Fields {
    for (item, number) in snapshot.inputs.iter().zip(numbers(snapshot)) {
        let call_at = |call: &Call| call.line == line || call.end_line == Some(line);
        let is_at = |step: &Step| {
            let lines = [step.line, step.message_line];
            lines.contains(&line) || step.calls.iter().any(|&i| call_at(&item.tools[i]))
        };
        let step = numbered(item).find(|(_, step)| is_at(step));
        if step.is_some() || item.line == line {
            return Fields::default()
                .with("input", number)
                .with("request", step.and_then(|(request, _)| request));
        }
    }
    Fields::default()
}

/// The shell that a tool result ends with, and whether it is still running.
fn shell_state(output: &str) -> Option<(&str, bool)> {
    let footer = output.trim_end().rsplit('\n').next()?;
    let (before, rest) = footer.strip_prefix('<')?.split_once("shellId: ")?;
    let end = rest.find(|c: char| !(c.is_alphanumeric() || "_.-".contains(c)))?;
    let (id, after) = rest.split_at(end);
    let running = before.starts_with("command started in ")
        || after.starts_with(" is still running")
        || after.starts_with(" moved to background");
    let ended = after.starts_with(" completed") || after.starts_with(" was cancelled");
    (running || ended).then_some((id, running))
}

/// Every call and launch in a log, whether or not an input claims it.
#[derive(Default)]
struct Activity {
    session: String,
    calls: Vec<Call>,
    launches: Launches,
    /// Shells that are still running, and the lines of the calls that started them.
    shells: Vec<(String, usize)>,
    /// The line and text of each shell command.
    commands: Vec<(usize, String)>,
    /// The lines of calls that started a subagent.
    tasks: Vec<usize>,
}

impl Activity {
    fn read(path: &Path) -> io::Result<Self> {
        let mut found = Self::default();
        let mut context = CallContext::default();
        let mut pending: HashMap<String, usize> = HashMap::new();
        for_each_event(path, |event| {
            let data = &event.data;
            let id = data["toolCallId"].as_str().unwrap_or("");
            match event.kind.as_str() {
                "session.start" => {
                    context.cwd = safe_value(&data["context"]["cwd"]);
                    found.session = safe_value(&data["sessionId"]);
                }
                "system.notification" => {
                    let kind = &data["kind"];
                    let about = kind["type"].as_str().unwrap_or("");
                    if about.starts_with("shell_") && about.ends_with("completed") {
                        let shell = shell_id(kind).unwrap_or_default();
                        found.shells.retain(|(id, _)| *id != shell);
                    }
                }
                "tool.execution_start" => {
                    let call = Call::start(data, event.line, event.when, &context);
                    let args = parse_args(&data["arguments"]);
                    match call.name.as_str() {
                        "bash" => {
                            let command = args["command"].as_str().unwrap_or("");
                            found.launches.start(id, command, event.line, event.when);
                            found.commands.push((event.line, command.into()));
                        }
                        "read_bash" => {
                            let shell = shell_id(&args).unwrap_or_default();
                            found.launches.read(id, &shell);
                        }
                        "task" => found.tasks.push(event.line),
                        _ => {}
                    }
                    if !id.is_empty() {
                        pending.entry(id.into()).or_insert(found.calls.len());
                    }
                    found.calls.push(call);
                }
                "tool.execution_complete" => {
                    let output = data["result"]["content"].as_str();
                    found.launches.complete(id, output, event.when);
                    if let Some(index) = pending.remove(id) {
                        found.calls[index].complete(data, event.line, event.when, &mut context);
                        found.follow_shell(index, output.unwrap_or(""));
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(found)
    }

    fn follow_shell(&mut self, call: usize, output: &str) {
        let call = &self.calls[call];
        let state = match call.name.as_str() {
            "bash" | "read_bash" => shell_state(output),
            "stop_bash" => {
                let stopped = output.trim().strip_prefix("<command with id: ");
                let shell = stopped.and_then(|rest| rest.strip_suffix(" stopped>"));
                shell.map(|shell| (shell, false))
            }
            _ => None,
        };
        let Some((shell, running)) = state else {
            return;
        };
        if !running {
            self.shells.retain(|(id, _)| id != shell);
        } else if !self.shells.iter().any(|(id, _)| id == shell) {
            self.shells.push((shell.into(), call.line));
        }
    }
}

/// What a command that names `copilot` may have started without a link to it.
fn launch_gaps(command: &str, launch: Option<&Launch>) -> Vec<&'static str> {
    let words = commands(command).into_iter().flat_map(|(words, _)| words);
    let words = words.filter(|word| file_name(word) == "copilot").count();
    let part = |c: char| c.is_alphanumeric() || "_.-".contains(c);
    let mentions = command.match_indices("copilot").filter(|(at, name)| {
        !command[..*at].ends_with(part) && !command[at + name.len()..].starts_with(part)
    });
    let mut gaps = Vec::new();
    if mentions.count() > words {
        gaps.push("The command mentions copilot inside other text, which may launch a session.");
    }
    if words > 1 {
        gaps.push("The command names copilot more than once, and only one launch is followed.");
    }
    match launch {
        Some(launch) if !launch.is_linked() => {
            gaps.push("This Copilot launch has no verified child session.");
        }
        None if words == 1 => {
            gaps.push("The command names copilot in a form that isn't followed.");
        }
        _ => {}
    }
    gaps
}

#[derive(Default)]
struct Evidence {
    sessions: Vec<Fields>,
    links: Vec<Fields>,
    coverage: Vec<Fields>,
    starts: Starts,
    cache: ChildCache,
}

impl Evidence {
    /// Add one log; returns the logs of its child sessions.
    fn read(&mut self, reader: &Log, log: &Path) -> io::Result<Vec<PathBuf>> {
        let snapshot = read_snapshot(log, &mut self.starts)?;
        let mut activity = Activity::read(log)?;
        let session = activity.session.as_str();
        self.sessions.push(
            Fields::default()
                .with("session", session)
                .with("log", path_text(log))
                .list("observations", reader.observations(&snapshot, &activity)),
        );

        let all = &mut activity.launches.all;
        link_by_prompt(log, all, &mut self.starts);
        let mut launches: BTreeMap<usize, &Launch> =
            all.iter().map(|launch| (launch.line, launch)).collect();
        let mut prompted = HashSet::new();
        for launch in snapshot.inputs.iter().flat_map(|item| &item.children) {
            if launch.input.is_some() {
                prompted.insert(launch.line);
            } else {
                launches.insert(launch.line, launch);
            }
        }

        let coverage = &mut self.coverage;
        let mut gap = |line: Option<usize>, issue: &str| {
            let gap = Fields::default().with("session", session);
            coverage.push(gap.with("line", line).with("issue", issue));
        };
        let mut children = Vec::new();
        for launch in launches.values().filter(|launch| launch.is_linked()) {
            let child = child_log(log, launch);
            self.links.push(
                Fields::default()
                    .with("parent", session)
                    .with("line", launch.line)
                    .with("child", launch.session.as_str())
                    .with("log", path_text(&child))
                    .mark("found_by_prompt", launch.inferred),
            );
            let row = child_row(log, launch, &mut self.cache);
            if row.child.as_ref().is_some_and(|c| c.log_unavailable) {
                gap(
                    Some(launch.line),
                    "The linked child log is missing or invalid.",
                );
            } else {
                children.push(child);
            }
        }
        for (line, command) in &activity.commands {
            for issue in launch_gaps(command, launches.get(line).copied()) {
                gap(Some(*line), issue);
            }
        }
        for line in activity
            .tasks
            .iter()
            .filter(|line| !prompted.contains(line))
        {
            gap(
                Some(*line),
                "This subagent's prompt isn't in the log, so its work isn't listed separately.",
            );
        }
        if snapshot.unassigned > 0 {
            let count = snapshot.unassigned;
            gap(
                None,
                &format!("Records that no input could be matched to: {count}"),
            );
        }
        Ok(children)
    }
}
