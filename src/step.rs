//! What the model did in each request, and what the request used.

use std::collections::HashMap;

use crate::call::Call;
use crate::event::{Event, elapsed};
use crate::json::Value;
use crate::text::{log_lines, number, safe_text, safe_value};

/// The note for a recorded abort.
pub const INTERRUPTED: &str = "Interrupted";

#[derive(Clone, Debug, Default)]
pub struct Usage {
    /// All input tokens, including those read from the cache.
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub reasoning: Option<u64>,
    /// Billionths of an AI credit.
    pub nano_credits: Option<u64>,
    pub millis: Option<u64>,
}

impl Usage {
    fn new(usage: &Value) -> Self {
        Self {
            input: usage["inputTokens"].as_u64(),
            output: usage["outputTokens"].as_u64(),
            cache_read: usage["cacheReadTokens"].as_u64(),
            reasoning: usage["reasoningTokens"].as_u64(),
            nano_credits: usage["copilotUsage"]["totalNanoAiu"].as_u64(),
            millis: usage["duration"].as_u64(),
        }
    }

    /// Input tokens that were not read from the cache.
    pub fn new_input(&self) -> Option<u64> {
        self.input?.checked_sub(self.cache_read?)
    }
}

/// The older part of a conversation being replaced with a summary.
#[derive(Clone, Debug, Default)]
pub struct Compaction {
    pub succeeded: bool,
    pub trigger: String,
    pub messages: Option<u64>,
    pub model: String,
    /// What writing the summary used, which no usage record includes.
    pub usage: Usage,
    pub summary: Vec<String>,
}

/// One model request and the calls it made. Calls that no request claims are
/// grouped by turn, and other events are notes.
#[derive(Clone, Debug, Default)]
pub struct Step {
    pub line: usize,
    pub is_request: bool,
    pub subagent: bool,
    pub model: String,
    pub effort: String,
    pub usage: Option<Usage>,
    pub message: Vec<String>,
    pub message_line: usize,
    pub reasoning: Vec<String>,
    pub is_answer: bool,
    /// Names of the tools that the model asked for.
    pub requested: Vec<String>,
    /// Indexes into the input's `tools`.
    pub calls: Vec<usize>,
    pub note: String,
    pub compaction: Option<Compaction>,
}

impl Step {
    /// Seconds from the first call's start to the last call's end.
    pub fn tool_time(&self, tools: &[Call]) -> Option<f64> {
        let calls = || self.calls.iter().map(|&i| &tools[i]);
        let first = calls().map(|call| call.start).min()?;
        calls()
            .map(|call| Some(elapsed(first, call.start)? + call.elapsed?))
            .try_fold(0.0, |latest: f64, end| Some(latest.max(end?)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TurnKey {
    Text(String),
    Number(i64),
    Sequence(usize),
}

#[derive(Clone, Debug, Default)]
pub struct Steps {
    pub all: Vec<Step>,
    /// Steps by the API call that usage records and messages share.
    requests: HashMap<String, usize>,
    /// Steps by the tool calls that their messages asked for.
    requested: HashMap<String, usize>,
    turns: HashMap<TurnKey, usize>,
}

pub fn is_final(data: &Value) -> bool {
    matches!(data["phase"].as_str(), Some("final_answer" | "final"))
}

fn id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| !id.is_empty())
}

impl Steps {
    fn add(&mut self, event: &Event, is_request: bool) -> usize {
        self.all.push(Step {
            line: event.line,
            is_request,
            subagent: event.subagent,
            ..Step::default()
        });
        self.all.len() - 1
    }

    fn request(&mut self, api_call: Option<&str>, event: &Event) -> usize {
        if let Some(&step) = api_call.and_then(|id| self.requests.get(id)) {
            return step;
        }
        let step = self.add(event, true);
        if let Some(id) = api_call {
            self.requests.insert(id.into(), step);
        }
        step
    }

    pub fn add_usage(&mut self, event: &Event) {
        let usage = &event.data["usage"];
        let mut step = self.request(id(&usage["accounting"]["usageId"]), event);
        if self.all[step].usage.is_some() {
            step = self.add(event, true);
        }
        let step = &mut self.all[step];
        step.usage = Some(Usage::new(usage));
        step.model = safe_value(&usage["model"]);
        step.effort = safe_value(&usage["reasoningEffort"]);
    }

    pub fn add_message(&mut self, event: &Event) {
        let data = &event.data;
        let index = self.request(id(&data["apiCallId"]), event);
        let step = &mut self.all[index];
        step.subagent |= event.subagent;
        if step.model.is_empty() {
            step.model = safe_value(&data["model"]);
        }
        let message = log_lines(data["content"].as_str().unwrap_or(""));
        if !message.is_empty() {
            if step.message.is_empty() {
                step.message_line = event.line;
            }
            step.message.extend(message);
        }
        let reasoning = data["reasoningText"].as_str().unwrap_or("");
        step.reasoning.extend(log_lines(reasoning));
        step.is_answer |= is_final(data);
        for request in data["toolRequests"].as_array().into_iter().flatten() {
            step.requested.push(safe_value(&request["name"]));
            if let Some(id) = id(&request["toolCallId"]) {
                self.requested.insert(id.into(), index);
            }
        }
    }

    pub fn add_call(&mut self, event: &Event, call: usize, fallback_turn: Option<usize>) {
        let data = &event.data;
        let requested = id(&data["toolCallId"]).and_then(|id| self.requested.get(id));
        let step = if let Some(&step) = requested {
            step
        } else {
            let turn = &data["turnId"];
            let key = match (turn.as_str(), turn.as_i64()) {
                (Some(text), _) => TurnKey::Text(text.into()),
                (None, Some(number)) => TurnKey::Number(number),
                _ => TurnKey::Sequence(fallback_turn.unwrap_or(event.line)),
            };
            if let Some(&step) = self.turns.get(&key) {
                step
            } else {
                let step = self.add(event, false);
                self.turns.insert(key, step);
                step
            }
        };
        self.all[step].calls.push(call);
    }

    pub fn add_note(&mut self, event: &Event, note: String) {
        let step = self.add(event, false);
        self.all[step].note = note;
    }

    pub fn add_compaction(&mut self, event: &Event) {
        let data = &event.data;
        let succeeded = data["success"] == Value::Bool(true);
        let note = if succeeded {
            let before = number(data["preCompactionTokens"].as_u64());
            match data["postCompactionTokens"].as_u64() {
                Some(after) => format!("≈ Compacted {before} → {} tokens", number(Some(after))),
                None => format!("≈ Compacted {before} tokens"),
            }
        } else {
            let error = data["error"].as_str().unwrap_or("no reason recorded");
            format!("≈ Compaction failed: {}", safe_text(error))
        };
        let used = &data["compactionTokensUsed"];
        let step = self.add(event, false);
        self.all[step].note = note;
        self.all[step].compaction = Some(Compaction {
            succeeded,
            trigger: safe_value(&data["trigger"]),
            messages: data["preCompactionMessagesLength"].as_u64(),
            model: safe_value(&used["model"]),
            usage: Usage::new(used),
            summary: log_lines(data["summaryContent"].as_str().unwrap_or("")),
        });
    }

    /// The compactions that replaced part of the conversation.
    pub fn compactions(&self) -> impl Iterator<Item = &Compaction> {
        let all = self.all.iter().filter_map(|step| step.compaction.as_ref());
        all.filter(|compaction| compaction.succeeded)
    }

    pub fn usage(&self) -> impl Iterator<Item = &Usage> {
        self.all.iter().filter_map(|step| step.usage.as_ref())
    }
}
