//! Attribute logged events to user inputs and linked child sessions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::rc::Rc;

use crate::call::{Call, CallContext, match_rechecks, parse_args, shell_id};
use crate::event::{Event, Signature, elapsed, for_each_event, invalid, signature, user_text};
use crate::json::Value;
use crate::link::{Starts, is_waiting, link_by_prompt};
use crate::shell::{Launch, Launches};
use crate::step::{INTERRUPTED, Step, Steps, Usage, is_final};
use crate::text::{estimated_tokens, safe_text, safe_value, seconds, split_lines};
use crate::time::Stamp;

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
    /// Whether this is the prompt of a subagent in the same log.
    pub subagent: bool,
    /// The subagent's name, if it has one.
    pub agent: String,
    /// Whether this is listed under the input that prompted it.
    pub nested: bool,
    pub text: String,
    pub quoted_text: String,
    pub start: Option<Stamp>,
    pub end: Option<Stamp>,
    pub models: Vec<String>,
    pub skills: Vec<String>,
    pub tools: Vec<Call>,
    pub steps: Steps,
    /// Estimated from the length of the message.
    pub prompt_tokens: u64,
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

impl Input {
    /// Whether an event answers this input, rather than being the work of a
    /// subagent that it started.
    pub fn owns(&self, from_subagent: bool) -> bool {
        self.subagent || !from_subagent
    }

    /// The text to list this under.
    pub fn title(&self) -> String {
        if self.agent.is_empty() {
            self.text.clone()
        } else {
            format!("{}: {}", self.agent, self.text)
        }
    }

    /// The child sessions and subagents that a step's calls started.
    pub fn launched<'a>(&'a self, step: &'a Step) -> impl Iterator<Item = &'a Launch> {
        let calls = || step.calls.iter().map(|&i| &self.tools[i]);
        self.children
            .iter()
            .filter(move |launch| calls().any(|call| call.line == launch.line))
    }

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
        let mut call = Call::start(&event.data, event.line, event.when, context);
        call.subagent = event.subagent;
        self.tools.push(call);
        self.steps.add_call(event, index, fallback_turn);
        index
    }

    fn add_model(&mut self, model: &Value) {
        let model = safe_value(model);
        if !model.is_empty() && !self.models.contains(&model) {
            self.models.push(model);
        }
    }

    fn add_usage(&mut self, event: &Event) {
        self.steps.add_usage(event);
        self.add_model(&event.data["usage"]["model"]);
    }

    /// Record a loaded skill, unless a tool call already shows it.
    fn add_skill(&mut self, event: &Event) {
        let name = or_unknown(safe_value(&event.data["name"]), "unknown skill");
        let shown = |call: &Call| call.name == "skill" && call.label == name;
        if !self.tools.iter().any(shown) {
            self.steps.add_note(event, format!("Skill loaded: {name}"));
        }
        self.skills.push(name);
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.insert(message.into());
    }

    /// A token total, or `None` when any usage record lacks that count.
    pub fn total(&self, count: impl Fn(&Usage) -> Option<u64>) -> Option<u64> {
        if self.requests() == 0 {
            return None;
        }
        self.steps.usage().map(count).sum()
    }

    /// The number of requests that have a usage record.
    pub fn requests(&self) -> usize {
        self.steps.usage().count()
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

/// The turns of the main agent, or of one subagent. They run at the same time and
/// can share interaction IDs, so each has its own.
#[derive(Default)]
struct Track {
    interactions: HashMap<String, usize>,
    ambiguous: HashSet<String>,
    active: Option<usize>,
    linked_turn: Option<usize>,
    active_turn: Option<usize>,
    /// The latest input.
    latest: Option<usize>,
    /// The input that the last message was for. It can be older than `latest`, as
    /// a new input can arrive before that work is done.
    working: Option<usize>,
}

/// A message to one or more subagents.
struct Prompting {
    sender: String,
    owner: usize,
    line: usize,
    /// The subagent's ID, unless the call used a name or a group.
    to: String,
    text: String,
}

#[derive(Default)]
struct Subagent {
    name: String,
    /// The `task` call that started it.
    call: String,
}

/// Attributes records by interaction and active turn. Owners are indexes into
/// `inputs`; log content is never interpreted as an instruction.
#[derive(Default)]
struct Reader {
    inputs: Vec<Input>,
    /// By subagent ID, with an empty one for the main agent.
    tracks: HashMap<String, Track>,
    subagents: HashMap<String, Subagent>,
    /// The owner, line and subagent name of each `task` call.
    tasks: HashMap<String, (usize, usize, String)>,
    sent: Vec<Prompting>,
    /// Usage records that no turn claims, by API call, until a message does.
    unclaimed: HashMap<String, Event>,
    prompted: Vec<(usize, Launch)>,
    calls: HashMap<String, PendingCall>,
    messages: HashMap<String, Option<usize>>,
    requests: HashMap<String, usize>,
    launches: Launches,
    launch_owners: Vec<usize>,
    context: CallContext,
    unassigned: usize,
}

impl Reader {
    /// The turns that an event belongs to. Older logs do not record the prompt
    /// of a subagent, so its work counts towards the input that started it.
    fn track(&mut self, event: &Event) -> &mut Track {
        let known = self.tracks.contains_key(&event.agent);
        let agent = if known { event.agent.as_str() } else { "" };
        self.tracks.entry(agent.into()).or_default()
    }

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
            "subagent.started" if !event.agent.is_empty() => {
                let subagent = Subagent {
                    name: safe_value(&data["agentDisplayName"]),
                    call: safe_value(&data["toolCallId"]),
                };
                self.subagents.insert(event.agent.clone(), subagent);
            }
            "user.message" => self.user_message(event, interaction),
            "assistant.turn_start" => self.turn_start(event, interaction),
            "tool.execution_complete" => self.tool_complete(event),
            "session.compaction_complete" => {
                let track = self.track(event);
                if let Some(owner) = track.active.or(track.working).or(track.latest) {
                    self.inputs[owner].steps.add_compaction(event);
                }
            }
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
            subagent: event.subagent,
            text: text.clone(),
            quoted_text: event.data["content"].as_str().unwrap_or("").into(),
            start: event.when,
            prompt_tokens: estimated_tokens(event.data["content"].as_str().unwrap_or("")),
            ..Input::default()
        };
        if event.when.is_none() {
            input.warn("User timestamp unavailable or lacks a timezone.");
        }
        let again = self.tracks.contains_key(&event.agent);
        self.prompt(event, &text, again, current, &mut input);
        let track = self.tracks.entry(event.agent.clone()).or_default();
        track.active = None;
        track.linked_turn = None;
        track.latest = Some(current);
        if let Some(id) = interaction
            && track.interactions.insert(id.into(), current).is_some()
        {
            track.ambiguous.insert(id.into());
        }
        if let Some(id) = event.data["messageId"].as_str().filter(|id| !id.is_empty()) {
            self.messages
                .entry(id.into())
                .and_modify(|owner| *owner = None)
                .or_insert(Some(current));
        }
        self.inputs.push(input);
    }

    /// Link the prompt of a subagent to the call that sent it.
    fn prompt(&mut self, event: &Event, text: &str, again: bool, index: usize, input: &mut Input) {
        if event.agent.is_empty() {
            return;
        }
        let started = self.subagents.get(&event.agent);
        let task = started.and_then(|started| self.tasks.get(&started.call));
        if let Some(started) = started {
            input.agent = match task {
                Some((.., name)) if !name.is_empty() => name.clone(),
                _ => started.name.clone(),
            };
        }
        let sent = || {
            let others = || self.sent.iter().rev().filter(|m| m.sender != event.agent);
            others()
                .find(|message| message.text == text)
                .or_else(|| others().find(|message| message.to == event.agent))
                .map(|message| (message.owner, message.line))
        };
        // Copilot CLI starts some subagents itself, with no call.
        let source = match task {
            _ if again => sent(),
            Some(&(owner, line, _)) => Some((owner, line)),
            None => {
                let main = self.tracks.get("").and_then(|track| track.latest);
                main.map(|owner| (owner, event.line))
            }
        };
        if let Some((owner, line)) = source {
            input.nested = true;
            let launch = Launch {
                line,
                name: input.agent.clone(),
                input: Some(index),
                again,
                ..Launch::default()
            };
            self.prompted.push((owner, launch));
        }
    }

    fn turn_start(&mut self, event: &Event, interaction: Option<&str>) {
        let track = self.track(event);
        track.active_turn = Some(event.line);
        track.active = match interaction {
            Some(id) if track.ambiguous.contains(id) => None,
            Some(id) => track.interactions.get(id).copied(),
            None => track.latest,
        };
        let active = track.active;
        track.linked_turn = interaction.and(active);
        if let Some(active) = active {
            if interaction.is_none() {
                self.inputs[active]
                    .warn("Some events are attributed by sequence, not interaction ID.");
            } else {
                self.observe_time(Some(active), event);
            }
        }
    }

    fn tool_complete(&mut self, event: &Event) {
        let data = &event.data;
        let call_id = data["toolCallId"].as_str();
        if let Some(id) = call_id {
            self.launches
                .complete(id, data["result"]["content"].as_str(), event.when);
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
        let track = self.track(event);
        let shared = interaction.is_some_and(|id| track.ambiguous.contains(id));
        let mut owner = match interaction {
            Some(_) if shared && event.kind == "assistant.turn_end" => track.active,
            Some(_) if shared => None,
            Some(id) => track.interactions.get(id).copied(),
            None => track.active,
        };
        let mut timing_owner = match interaction {
            Some(_) => owner,
            None => track.linked_turn,
        };
        if let Some(origin) = data["originatingMessageId"].as_str() {
            owner = self.messages.get(origin).copied().flatten();
            timing_owner = owner;
        }
        if event.kind == "assistant.message"
            && let Some(owner) = timing_owner
        {
            let track = self.track(event);
            if track.active.is_none() {
                track.active = Some(owner);
                track.linked_turn = Some(owner);
            }
            if let Some(id) = data["apiCallId"].as_str()
                && let Some(usage) = self.unclaimed.remove(id)
            {
                self.unassigned -= 1;
                self.observe_time(Some(owner), &usage);
                self.add_usage(&usage, owner);
            }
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
        if let Some(owner) = owner {
            self.owned_activity(event, interaction, owner, timing_owner);
            return;
        }
        self.unassigned += 1;
        if event.kind == "session.usage_record"
            && let Some(id) = data["usage"]["accounting"]["usageId"].as_str()
        {
            self.unclaimed.insert(id.into(), event.clone());
        }
    }

    fn add_usage(&mut self, event: &Event, owner: usize) -> bool {
        let usable = event.data["usage"].is_object();
        if usable {
            self.inputs[owner].add_usage(event);
        } else {
            self.inputs[owner].warn("A usage record has no usable usage data.");
        }
        usable
    }

    fn follow_launch(&mut self, call_id: &str, event: &Event, owner: Option<usize>) {
        let args = &event.data["arguments"];
        match event.data["toolName"].as_str() {
            Some("task") => {
                if let Some(owner) = owner {
                    let name = safe_value(&parse_args(args)["name"]);
                    self.tasks
                        .insert(safe_text(call_id), (owner, event.line, name));
                }
            }
            Some("write_agent") => {
                if let Some(owner) = owner {
                    let args = parse_args(args);
                    self.sent.push(Prompting {
                        sender: event.agent.clone(),
                        owner,
                        line: event.line,
                        to: args["agent_id"].as_str().unwrap_or("").into(),
                        text: safe_value(&args["message"]),
                    });
                }
            }
            Some("bash") => {
                let args = parse_args(args);
                if let Some(owner) = owner
                    && let Some(command) = args["command"].as_str()
                    && self
                        .launches
                        .start(call_id, command, event.line, event.when)
                        .is_some()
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
        let Event { data, when, .. } = event;
        let when = *when;
        if event.kind == "session.usage_record" {
            if self.add_usage(event, owner) && interaction.is_none() {
                self.inputs[owner].warn(
                    "Usage records without interaction IDs are attributed to the active turn.",
                );
            }
            return;
        }
        let track = self.track(event);
        let is_active = track.active == Some(owner);
        if event.kind == "assistant.message" {
            track.working = Some(owner);
        }
        let turn = track.active_turn.filter(|_| is_active);
        if event.kind == "assistant.turn_end" && is_active {
            track.active = None;
            track.linked_turn = None;
        }
        let item = &mut self.inputs[owner];
        match event.kind.as_str() {
            "assistant.message" => {
                item.add_model(&data["model"]);
                item.steps.add_message(event);
                if !is_final(data) || timing_owner.is_none() || !item.owns(event.subagent) {
                    return;
                }
                if item.end.is_none() && when.is_some() && when >= item.start {
                    item.end = when;
                }
                item.interrupted = false;
                if when.is_none() {
                    item.warn("Final answer timestamp unavailable or lacks a timezone.");
                } else if when < item.start {
                    item.warn("Final answer timestamp precedes the input.");
                }
            }
            "tool.execution_start" => {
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
                item.add_skill(event);
            }
            "abort" => {
                if timing_owner.is_some() {
                    item.interrupted = true;
                    item.abort_time = when;
                    item.end = None;
                }
                item.warn("An abort was recorded.");
                item.steps.add_note(event, INTERRUPTED.into());
            }
            _ => {}
        }
    }

    fn finish(mut self) -> (Vec<Input>, Vec<(usize, Launch)>, usize) {
        for call in self.calls.values() {
            let item = &mut self.inputs[call.owner];
            let line = item.tools[call.tool].line;
            item.warn(format!(
                "Tool start at line {line} has no matching completion."
            ));
        }
        for (owner, launch) in self.prompted {
            let children = &mut self.inputs[owner].children;
            children.push(launch);
            children.sort_by_key(|launch| launch.line);
        }
        for item in &mut self.inputs {
            match_rechecks(&mut item.tools);
            if item.end.is_none() && !item.interrupted {
                item.warn("No timestamped final answer was linked to this input.");
            }
            if item.requests() == 0 {
                item.warn("No model usage records were attributed to this input.");
            } else if item.total(|u| u.input).is_none() || item.total(|u| u.output).is_none() {
                item.warn("Token totals are incomplete in at least one usage record.");
            }
        }
        let launches = self.launch_owners.into_iter().zip(self.launches.all);
        (self.inputs, launches.collect(), self.unassigned)
    }
}

pub struct Snapshot {
    pub inputs: Vec<Rc<Input>>,
    /// Relevant records that could not be attributed to an input.
    pub unassigned: usize,
    pub signature: Signature,
    /// Launches with no child yet, by the index of their input.
    unlinked: Vec<(usize, Launch)>,
}

impl Snapshot {
    /// The input behind a child of another input, if they share this log.
    pub fn nested(&self, launch: &Launch) -> Option<Rc<Input>> {
        launch.input.map(|index| self.inputs[index].clone())
    }

    /// The inputs that are not listed under another one.
    pub fn top_level(&self) -> impl Iterator<Item = &Rc<Input>> {
        self.inputs.iter().filter(|item| !item.nested)
    }

    /// Look again for a child that a running launch has only just started.
    pub fn link_waiting(&mut self, path: &Path, starts: &mut Starts) {
        if self.unlinked.iter().any(|(_, launch)| is_waiting(launch)) {
            self.link(path, starts);
        }
    }

    fn link(&mut self, path: &Path, starts: &mut Starts) {
        let (owners, mut launches): (Vec<_>, Vec<_>) = self.unlinked.drain(..).unzip();
        link_by_prompt(path, &mut launches, starts);
        for (owner, launch) in owners.into_iter().zip(launches) {
            if launch.is_linked() {
                let children = &mut Rc::make_mut(&mut self.inputs[owner]).children;
                children.push(launch);
                children.sort_by_key(|launch| launch.line);
            } else {
                self.unlinked.push((owner, launch));
            }
        }
    }
}

pub fn read_snapshot(path: &Path, starts: &mut Starts) -> io::Result<Snapshot> {
    let signature = signature(path)?;
    let mut reader = Reader::default();
    for_each_event(path, |event| {
        reader.read(&event);
        Ok(())
    })?;
    let (inputs, unlinked, unassigned) = reader.finish();
    let mut snapshot = Snapshot {
        inputs: inputs.into_iter().map(Rc::new).collect(),
        unassigned,
        signature,
        unlinked,
    };
    snapshot.link(path, starts);
    Ok(snapshot)
}

/// Read the log again if it changed since `current`.
pub fn refresh_snapshot(
    path: &Path,
    current: Signature,
    starts: &mut Starts,
) -> Result<Option<Snapshot>, String> {
    let refreshed = signature(path).and_then(|now| {
        if now == current {
            Ok(None)
        } else {
            read_snapshot(path, starts).map(Some)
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
            ..
        } = event;
        let child = item.child.get_or_insert_default();
        if *line == 1 && (kind != "session.start" || data["sessionId"] != *child.session) {
            return Err(invalid(
                "Child log does not begin with the linked session ID.",
            ));
        }
        if kind == "assistant.message" && is_final(data) && !event.subagent {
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
            "session.usage_record" if data["usage"].is_object() => item.add_usage(event),
            "assistant.message" => item.steps.add_message(event),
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
            "skill.invoked" | "skill.invoked_ref" => item.add_skill(event),
            "session.compaction_complete" => item.steps.add_compaction(event),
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
        "session.compaction_start" => "compaction started",
        "session.compaction_complete" => "compaction ended",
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
