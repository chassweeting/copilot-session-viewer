//! Attribute logged events to user inputs and linked child sessions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::rc::Rc;

use crate::call::{Call, CallContext, match_rechecks, parse_args, shell_id};
use crate::event::{Event, Signature, elapsed, for_each_event, invalid, signature, user_text};
use crate::json::Value;
use crate::shell::{Launch, Launches};
use crate::text::{number, safe_text, safe_value, seconds, split_lines};
use crate::time::Stamp;

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TurnKey {
    Text(String),
    Number(i64),
    Sequence(usize),
}

/// Details that only a linked child session has.
#[derive(Clone, Debug, Default)]
pub struct Child {
    pub session: String,
    pub log_unavailable: bool,
    pub conclusion: String,
    pub conclusion_line: usize,
}

/// One user input, or one linked child session, and everything it did.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub line: usize,
    pub text: String,
    pub quoted_text: String,
    pub start: Option<Stamp>,
    pub end: Option<Stamp>,
    pub models: Vec<String>,
    pub skills: Vec<String>,
    pub usage: Vec<Usage>,
    pub tools: Vec<Call>,
    /// Indexes into `tools`, grouped by assistant turn.
    pub turns: Vec<Vec<usize>>,
    turn_keys: HashMap<TurnKey, usize>,
    pub events: Vec<(usize, String)>,
    pub warnings: BTreeSet<String>,
    pub children: Vec<Launch>,
    pub last: Option<Stamp>,
    pub last_kind: String,
    pub interrupted: bool,
    pub abort_time: Option<Stamp>,
    pub child: Option<Child>,
}

fn or_unknown(text: String, fallback: &str) -> String {
    if text.is_empty() {
        fallback.into()
    } else {
        text
    }
}

fn is_final(data: &Value) -> bool {
    matches!(data["phase"].as_str(), Some("final_answer" | "final"))
}

impl Input {
    fn observe_time(&mut self, when: Option<Stamp>, kind: &str) {
        if when.is_some() && when >= self.last {
            self.last = when;
            self.last_kind = kind.into();
        }
    }

    fn start_call(
        &mut self,
        event: &Event,
        context: &CallContext,
        fallback_turn: Option<usize>,
    ) -> usize {
        let index = self.tools.len();
        self.tools
            .push(Call::start(&event.data, event.line, event.when, context));
        let turn = &event.data["turnId"];
        let key = match (turn.as_str(), turn.as_i64()) {
            (Some(text), _) => TurnKey::Text(text.into()),
            (None, Some(number)) => TurnKey::Number(number),
            _ => TurnKey::Sequence(fallback_turn.unwrap_or(event.line)),
        };
        let group = *self.turn_keys.entry(key).or_insert(self.turns.len());
        if group == self.turns.len() {
            self.turns.push(Vec::new());
        }
        self.turns[group].push(index);
        index
    }

    fn add_model(&mut self, model: &Value) {
        let model = safe_value(model);
        if !model.is_empty() && !self.models.contains(&model) {
            self.models.push(model);
        }
    }

    fn add_usage(&mut self, usage: &Value) {
        self.usage.push(Usage {
            input: usage["inputTokens"].as_u64(),
            output: usage["outputTokens"].as_u64(),
            cache_read: usage["cacheReadTokens"].as_u64(),
            cache_write: usage["cacheWriteTokens"].as_u64(),
        });
        self.add_model(&usage["model"]);
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.insert(message.into());
    }

    /// A token total, or `None` when any usage record lacks that count.
    pub fn total(&self, count: impl Fn(&Usage) -> Option<u64>) -> Option<u64> {
        if self.usage.is_empty() {
            return None;
        }
        self.usage.iter().map(count).sum()
    }

    pub fn elapsed(&self) -> Option<f64> {
        elapsed(self.start, self.end)
    }
}

struct PendingCall {
    owner: usize,
    tool: usize,
    timing_owner: Option<usize>,
}

/// Attributes records by interaction and active turn. Owners are indexes into
/// `inputs`; log content is never interpreted as an instruction.
#[derive(Default)]
struct Reader {
    inputs: Vec<Input>,
    interactions: HashMap<String, usize>,
    ambiguous: HashSet<String>,
    calls: HashMap<String, PendingCall>,
    messages: HashMap<String, Option<usize>>,
    requests: HashMap<String, usize>,
    launches: Launches,
    launch_owners: Vec<usize>,
    active: Option<usize>,
    linked_turn: Option<usize>,
    active_turn: Option<usize>,
    context: CallContext,
    unassigned: usize,
}

impl Reader {
    fn observe_time(&mut self, owner: Option<usize>, event: &Event) {
        if let Some(owner) = owner {
            self.inputs[owner].observe_time(event.when, &event.kind);
        }
    }

    fn read(&mut self, event: &Event) {
        let data = &event.data;
        let interaction = data["interactionId"].as_str().filter(|id| !id.is_empty());
        match event.kind.as_str() {
            "session.start" if data["context"].is_object() => {
                self.context.cwd = safe_value(&data["context"]["cwd"]);
            }
            "user.message" => self.user_message(event, interaction),
            "assistant.turn_start" => self.turn_start(event, interaction),
            "tool.execution_complete" => self.tool_complete(event),
            "assistant.turn_end"
            | "assistant.message"
            | "session.usage_record"
            | "tool.execution_start"
            | "skill.invoked"
            | "skill.invoked_ref"
            | "abort" => self.activity(event, interaction),
            _ => {}
        }
    }

    fn user_message(&mut self, event: &Event, interaction: Option<&str>) {
        let text = user_text(&event.data);
        if text.is_empty() {
            return;
        }
        let current = self.inputs.len();
        let mut input = Input {
            line: event.line,
            text,
            quoted_text: event.data["content"].as_str().unwrap_or("").into(),
            start: event.when,
            ..Input::default()
        };
        if event.when.is_none() {
            input.warn("User timestamp unavailable or lacks a timezone.");
        }
        self.active = None;
        self.linked_turn = None;
        if let Some(id) = event.data["messageId"].as_str().filter(|id| !id.is_empty()) {
            self.messages
                .entry(id.into())
                .and_modify(|owner| *owner = None)
                .or_insert(Some(current));
        }
        if let Some(id) = interaction
            && let Some(previous) = self.interactions.insert(id.into(), current)
        {
            let shared = "Interaction ID is shared by multiple inputs.";
            self.ambiguous.insert(id.into());
            self.inputs[previous].warn(shared);
            input.warn(shared);
        }
        self.inputs.push(input);
    }

    fn turn_start(&mut self, event: &Event, interaction: Option<&str>) {
        self.active_turn = Some(event.line);
        self.active = match interaction {
            Some(id) if self.ambiguous.contains(id) => None,
            Some(id) => self.interactions.get(id).copied(),
            None => self.inputs.len().checked_sub(1),
        };
        if let Some(active) = self.active {
            let active = &mut self.inputs[active];
            if interaction.is_none() {
                active.warn("Some events are attributed by sequence, not interaction ID.");
            }
            active
                .events
                .push((event.line, "Assistant turn started".into()));
        }
        self.linked_turn = interaction.and(self.active);
        self.observe_time(self.linked_turn, event);
    }

    fn tool_complete(&mut self, event: &Event) {
        let data = &event.data;
        let call_id = data["toolCallId"].as_str();
        if let Some(id) = call_id {
            self.launches
                .complete(id, data["result"]["content"].as_str());
        }
        let Some(call) = call_id.and_then(|id| self.calls.remove(id)) else {
            self.unassigned += 1;
            return;
        };
        self.inputs[call.owner].tools[call.tool].complete(
            data,
            event.line,
            event.when,
            &mut self.context,
        );
        self.observe_time(call.timing_owner, event);
    }

    fn activity(&mut self, event: &Event, interaction: Option<&str>) {
        let data = &event.data;
        let mut owner = match interaction {
            Some(id) if self.ambiguous.contains(id) => None,
            Some(id) => self.interactions.get(id).copied(),
            None => self.active,
        };
        let mut timing_owner = match interaction {
            Some(_) => owner,
            None => self.linked_turn,
        };
        if let Some(origin) = data["originatingMessageId"].as_str() {
            owner = self.messages.get(origin).copied().flatten();
            timing_owner = owner;
        }
        if event.kind == "assistant.message"
            && let Some(owner) = timing_owner
        {
            for request in data["toolRequests"].as_array().into_iter().flatten() {
                if let Some(id) = request["toolCallId"].as_str() {
                    self.requests.insert(id.into(), owner);
                }
            }
        }
        if event.kind == "tool.execution_start"
            && let Some(id) = data["toolCallId"].as_str()
            && matches!(
                data.get("arguments"),
                None | Some(Value::Object(_) | Value::String(_))
            )
        {
            if let Some(requested) = self.requests.remove(id) {
                owner = Some(requested);
                timing_owner = owner;
            }
            self.follow_launch(id, event, owner);
        }
        self.observe_time(timing_owner, event);
        match owner {
            Some(owner) => self.owned_activity(event, interaction, owner, timing_owner),
            None => self.unassigned += 1,
        }
    }

    fn follow_launch(&mut self, call_id: &str, event: &Event, owner: Option<usize>) {
        let args = &event.data["arguments"];
        match event.data["toolName"].as_str() {
            Some("bash") => {
                let args = parse_args(args);
                if let Some(owner) = owner
                    && let Some(command) = args["command"].as_str()
                    && self.launches.start(call_id, command, event.line).is_some()
                {
                    self.launch_owners.push(owner);
                }
            }
            Some("read_bash") => {
                if let Some(shell) = shell_id(&parse_args(args)) {
                    self.launches.read(call_id, &shell);
                }
            }
            _ => {}
        }
    }

    fn owned_activity(
        &mut self,
        event: &Event,
        interaction: Option<&str>,
        owner: usize,
        timing_owner: Option<usize>,
    ) {
        let Event {
            line, data, when, ..
        } = event;
        let (line, when) = (*line, *when);
        let is_active = self.active == Some(owner);
        let item = &mut self.inputs[owner];
        match event.kind.as_str() {
            "assistant.turn_end" => {
                item.events.push((line, "Assistant turn ended".into()));
                if is_active {
                    self.active = None;
                    self.linked_turn = None;
                }
            }
            "assistant.message" => {
                item.add_model(&data["model"]);
                if !is_final(data) || timing_owner.is_none() {
                    return;
                }
                if item.end.is_none() && when.is_some() && when >= item.start {
                    item.end = when;
                }
                item.interrupted = false;
                item.events.push((line, "Final answer recorded".into()));
                if when.is_none() {
                    item.warn("Final answer timestamp unavailable or lacks a timezone.");
                } else if when < item.start {
                    item.warn("Final answer timestamp precedes the input.");
                }
            }
            "session.usage_record" => {
                let usage = &data["usage"];
                if !usage.is_object() {
                    item.warn("A usage record has no usable usage data.");
                    return;
                }
                item.add_usage(usage);
                let model = or_unknown(safe_value(&usage["model"]), "unknown model");
                let effort = safe_value(&usage["reasoningEffort"]);
                let effort = if effort.is_empty() {
                    effort
                } else {
                    format!(" ({effort})")
                };
                item.events.push((
                    line,
                    format!(
                        "Model request: {model}{effort}; input {}, output {} tokens",
                        number(usage["inputTokens"].as_u64()),
                        number(usage["outputTokens"].as_u64())
                    ),
                ));
                if interaction.is_none() {
                    item.warn(
                        "Usage records without interaction IDs are attributed to the active turn.",
                    );
                }
            }
            "tool.execution_start" => {
                let turn = self.active_turn.filter(|_| is_active);
                let tool = item.start_call(event, &self.context, turn);
                match data["toolCallId"].as_str() {
                    Some(id) if !id.is_empty() && !self.calls.contains_key(id) => {
                        let call = PendingCall {
                            owner,
                            tool,
                            timing_owner,
                        };
                        self.calls.insert(id.into(), call);
                    }
                    _ => item.warn("A tool call has a missing or duplicate call ID."),
                }
            }
            "skill.invoked" | "skill.invoked_ref" => {
                let name = or_unknown(safe_value(&data["name"]), "unknown skill");
                item.events.push((line, format!("Skill invoked: {name}")));
                item.skills.push(name);
            }
            "abort" => {
                if timing_owner.is_some() {
                    item.interrupted = true;
                    item.abort_time = when;
                    item.end = None;
                }
                item.warn("An abort was recorded.");
                item.events.push((line, "Abort recorded".into()));
            }
            _ => {}
        }
    }

    fn finish(mut self) -> (Vec<Input>, usize) {
        for call in self.calls.values() {
            let item = &mut self.inputs[call.owner];
            let line = item.tools[call.tool].line;
            item.warn(format!(
                "Tool start at line {line} has no matching completion."
            ));
        }
        for (launch, owner) in self.launches.all.into_iter().zip(self.launch_owners) {
            if !launch.session.is_empty() {
                self.inputs[owner].children.push(launch);
            }
        }
        for item in &mut self.inputs {
            match_rechecks(&mut item.tools);
            if item.end.is_none() && !item.interrupted {
                item.warn("No timestamped final answer was linked to this input.");
            }
            if item.usage.is_empty() {
                item.warn("No model usage records were attributed to this input.");
            } else if item.total(|u| u.input).is_none() || item.total(|u| u.output).is_none() {
                item.warn("Token totals are incomplete in at least one usage record.");
            }
        }
        (self.inputs, self.unassigned)
    }
}

pub struct Snapshot {
    pub inputs: Vec<Rc<Input>>,
    /// Relevant records that could not be attributed to an input.
    pub unassigned: usize,
    pub signature: Signature,
}

pub fn read_snapshot(path: &Path) -> io::Result<Snapshot> {
    let signature = signature(path)?;
    let mut reader = Reader::default();
    for_each_event(path, |event| {
        reader.read(&event);
        Ok(())
    })?;
    let (inputs, unassigned) = reader.finish();
    Ok(Snapshot {
        inputs: inputs.into_iter().map(Rc::new).collect(),
        unassigned,
        signature,
    })
}

/// Read the log again if it changed since `current`.
pub fn refresh_snapshot(path: &Path, current: Signature) -> Result<Option<Snapshot>, String> {
    let refreshed = signature(path).and_then(|now| {
        if now == current {
            Ok(None)
        } else {
            read_snapshot(path).map(Some)
        }
    });
    refreshed.map_err(|err| format!("Live refresh pending; showing last valid snapshot: {err}"))
}

#[derive(Default)]
struct ChildReader {
    pending: HashMap<String, usize>,
    context: CallContext,
    active_turn: Option<usize>,
}

impl ChildReader {
    fn read(&mut self, item: &mut Input, event: &Event) -> io::Result<()> {
        let Event {
            line,
            kind,
            data,
            when,
        } = event;
        let child = item.child.get_or_insert_default();
        if *line == 1 && (kind != "session.start" || data["sessionId"] != *child.session) {
            return Err(invalid(
                "Child log does not begin with the linked session ID.",
            ));
        }
        if kind == "assistant.message" && is_final(data) {
            let content = data["content"].as_str().unwrap_or("");
            let lines: Vec<_> = split_lines(content).into_iter().map(safe_text).collect();
            let text = lines.join("\n").trim().to_string();
            if !text.is_empty() {
                child.conclusion = text;
                child.conclusion_line = *line;
            }
        }
        if kind != "session.start" {
            item.observe_time(*when, kind);
        }
        match kind.as_str() {
            "session.start" => {
                item.start = *when;
                self.context.cwd = safe_value(&data["context"]["cwd"]);
            }
            "session.shutdown" => item.end = *when,
            "assistant.turn_start" => self.active_turn = Some(*line),
            "assistant.turn_end" | "user.message" => self.active_turn = None,
            "session.usage_record" if data["usage"].is_object() => item.add_usage(&data["usage"]),
            "tool.execution_start" => {
                let tool = item.start_call(event, &self.context, self.active_turn);
                if let Some(id) = data["toolCallId"].as_str().filter(|id| !id.is_empty()) {
                    self.pending.insert(id.into(), tool);
                }
            }
            "tool.execution_complete" => {
                let id = data["toolCallId"].as_str();
                match id.and_then(|id| self.pending.remove(id)) {
                    Some(tool) => {
                        item.tools[tool].complete(data, *line, *when, &mut self.context);
                    }
                    None => item.warn(format!("L{line}: completion without a matching start.")),
                }
            }
            "skill.invoked" | "skill.invoked_ref" => {
                let name = or_unknown(safe_value(&data["name"]), "unknown skill");
                item.skills.push(name);
            }
            _ => {}
        }
        Ok(())
    }
}

/// Child sessions that have been read, keyed by session ID.
pub type ChildCache = HashMap<String, (Signature, Rc<Input>)>;

fn load_child(
    path: &Path,
    launch: &Launch,
    item: &mut Input,
    cache: &mut ChildCache,
) -> io::Result<Option<Rc<Input>>> {
    let parent = path.parent().unwrap_or(path);
    let folder = parent.parent().unwrap_or(parent).join(&launch.session);
    let log = folder.join("events.jsonl");
    if log.is_symlink() || folder.is_symlink() || folder == parent {
        return Err(invalid("Invalid linked session path."));
    }
    let key = signature(&log)?;
    if let Some((previous, child)) = cache.get(&launch.session)
        && *previous == key
        && child.line == launch.line
    {
        return Ok(Some(child.clone()));
    }
    let mut reader = ChildReader::default();
    for_each_event(&log, |event| reader.read(item, &event))?;
    match_rechecks(&mut item.tools);
    let child = Rc::new(std::mem::take(item));
    cache.insert(launch.session.clone(), (key, child.clone()));
    Ok(Some(child))
}

/// The child session that a launch in the log at `path` started.
pub fn child_row(path: &Path, launch: &Launch, cache: &mut ChildCache) -> Rc<Input> {
    let empty = || Input {
        line: launch.line,
        text: format!("{} ({})", launch.name, &launch.session[..8]),
        child: Some(Child {
            session: launch.session.clone(),
            ..Child::default()
        }),
        ..Input::default()
    };
    match load_child(path, launch, &mut empty(), cache) {
        Ok(Some(child)) => child,
        result => {
            let mut item = empty();
            if let Some(child) = &mut item.child {
                child.log_unavailable = true;
            }
            if let Err(err) = result {
                item.warn(format!("Child log unavailable: {err}"));
            }
            Rc::new(item)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Elapsed {
    pub value: Option<f64>,
    pub label: String,
    pub explanation: String,
    pub marker: char,
}

fn activity_name(kind: &str) -> &str {
    match kind {
        "tool.execution_complete" => "tool call completed",
        "tool.execution_start" => "tool call started",
        "assistant.turn_start" => "assistant turn started",
        "assistant.turn_end" => "assistant turn ended",
        "assistant.message" => "assistant message",
        "session.usage_record" => "model usage recorded",
        "skill.invoked" | "skill.invoked_ref" => "skill invoked",
        other => other,
    }
}

pub fn session_elapsed(item: &Input) -> Elapsed {
    let (endpoint, marker) = if item.interrupted {
        (item.abort_time, '×')
    } else {
        (item.end, ' ')
    };
    if let Some(value) = elapsed(item.start, endpoint) {
        let reason = match (item.interrupted, &item.child) {
            (true, _) => "Recorded interruption",
            (false, Some(_)) => "Recorded session shutdown",
            (false, None) => "First linked final answer",
        };
        return Elapsed {
            value: Some(value),
            label: seconds(Some(value)),
            explanation: reason.into(),
            marker,
        };
    }
    if !item.interrupted
        && let (Some(start), Some(last)) = (item.start, item.last)
        && last >= start
    {
        // Round down, because this is a lower bound.
        let value = last.micros_since(start).div_euclid(100_000) as f64 / 10.0;
        return Elapsed {
            value: Some(value),
            label: format!("≥{value:.1}s"),
            explanation: format!("Last linked activity: {}", activity_name(&item.last_kind)),
            marker: ' ',
        };
    }
    let reason = if item.interrupted {
        "Recorded interruption; timing unavailable"
    } else {
        "No usable timing"
    };
    Elapsed {
        value: None,
        label: "-".into(),
        explanation: reason.into(),
        marker,
    }
}
