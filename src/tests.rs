//! End-to-end checks: write a log, press keys, read the screen.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::browse::browse;
use crate::export;
use crate::json::{self, Value};
use crate::link::Starts;
use crate::picker::{PickerFilter, SessionCache, choose_session, workspace_metadata};
use crate::screen::{CYAN, Cell, Key, REVERSE, Screen, Terminal};
use crate::search::SearchField;
use crate::session::{Input, read_snapshot, refresh_snapshot, session_elapsed};
use crate::shell::Launches;
use crate::text::{column, shorten, wrap_indented, wrap_words};

const CHILD: &str = "12345678-1111-2222-3333-444444444444";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("copilot-sessions-{}-{unique}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// Create `<id>/events.jsonl` from event lines.
    fn session(&self, id: &str, events: &[String]) -> PathBuf {
        let path = self.0.join(id).join("events.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, events.concat()).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One log line; `data` is the inside of a JSON object.
fn event(kind: &str, second: usize, data: &str) -> String {
    let (hours, minutes, seconds) = (second / 3600, second / 60 % 60, second % 60);
    let time = format!("{hours:02}:{minutes:02}:{seconds:02}");
    format!("{{\"type\":\"{kind}\",\"timestamp\":\"2026-01-01T{time}Z\",\"data\":{{{data}}}}}\n")
}

/// Start and completion of one tool call.
fn call(id: &str, second: usize, tool: &str, args: &str, result: &str) -> String {
    let start = format!(r#""toolName":"{tool}","toolCallId":"{id}","arguments":{{{args}}}"#);
    let done = format!(r#""toolCallId":"{id}",{result}"#);
    event("tool.execution_start", second, &start)
        + &event("tool.execution_complete", second + 1, &done)
}

fn usage(second: usize, model: &str, input: u64) -> String {
    let data = format!(r#""usage":{{"model":"{model}","inputTokens":{input},"outputTokens":1}}"#);
    event("session.usage_record", second, &data)
}

fn parse(events: &[String]) -> Vec<Rc<Input>> {
    let dir = TempDir::new();
    read_snapshot(&dir.session("log", events), &mut Starts::default())
        .unwrap()
        .inputs
}

fn append(path: &Path, text: &str) {
    let mut log = OpenOptions::new().append(true).open(path).unwrap();
    log.write_all(text.as_bytes()).unwrap();
}

/// Plays keys and keeps the frame that was showing when each was pressed.
struct Script {
    size: (usize, usize),
    keys: VecDeque<Key>,
    shown: String,
    frames: Vec<String>,
    /// The highlighted text in each frame.
    selected: Vec<String>,
    highlight: String,
    /// The cyan text in each frame, which is what marks children.
    cyan: Vec<String>,
    shown_cyan: String,
    /// Appended to a log just before this key is first pressed.
    growth: Option<(Key, PathBuf, String)>,
    /// Only waiting for a `Key::Tick` takes time.
    now: Instant,
}

impl Script {
    fn new(size: (usize, usize), keys: &[Key]) -> Self {
        Self {
            size,
            keys: keys.iter().copied().collect(),
            shown: String::new(),
            frames: Vec::new(),
            selected: Vec::new(),
            highlight: String::new(),
            cyan: Vec::new(),
            shown_cyan: String::new(),
            growth: None,
            now: Instant::now(),
        }
    }

    fn browse(&mut self, path: &Path) {
        let snapshot = read_snapshot(path, &mut Starts::default()).unwrap();
        browse(&mut Screen::new(self).unwrap(), snapshot, path, None).unwrap();
        assert!(self.keys.is_empty(), "unused keys: {:?}", self.keys);
    }
}

impl Terminal for Script {
    fn size(&mut self) -> io::Result<(usize, usize)> {
        Ok(self.size)
    }

    fn draw(&mut self, rows: &[Vec<Cell>]) -> io::Result<()> {
        let styled = |style| -> String {
            let cells = rows.iter().flatten().filter(|cell| cell.attr & style != 0);
            cells.map(|cell| cell.text.as_str()).collect()
        };
        self.highlight = styled(REVERSE);
        self.shown_cyan = styled(CYAN);
        let text = |row: &Vec<Cell>| row.iter().map(|cell| cell.text.as_str()).collect();
        let rows: Vec<String> = rows.iter().map(text).collect();
        self.shown = rows.join("\n");
        Ok(())
    }

    fn now(&self) -> Instant {
        self.now
    }

    fn read_key(&mut self, timeout: Option<Duration>) -> io::Result<Key> {
        if self.shown.contains("Linking sessions") {
            std::thread::sleep(Duration::from_millis(1));
            return Ok(Key::Tick);
        }
        self.frames.push(self.shown.clone());
        self.selected.push(self.highlight.clone());
        self.cyan.push(self.shown_cyan.clone());
        let key = self.keys.pop_front().expect("script ran out of keys");
        if key == Key::Tick {
            self.now += timeout.unwrap_or_default();
        }
        if let Some((_, path, text)) = self.growth.take_if(|(when, ..)| *when == key) {
            append(&path, &text);
        }
        Ok(key)
    }
}

/// A parent that launched one Copilot child, and the child's own log.
fn linked_sessions(dir: &TempDir) -> PathBuf {
    let resume = format!(
        r#""result":{{"content":"Resume  copilot --resume={CHILD}\n<shellId: 7 completed with exit code 0>"}}"#
    );
    let parent = dir.session(
        "parent",
        &[
            event("user.message", 0, r#""content":"Implement""#),
            event("assistant.turn_start", 1, ""),
            call(
                "a",
                2,
                "bash",
                r#""command":"cd repo && copilot --name check -p review""#,
                &resume,
            ),
        ],
    );
    dir.session(
        CHILD,
        &[
            event("session.start", 2, &format!(r#""sessionId":"{CHILD}""#)),
            event("user.message", 2, r#""content":"Review it""#),
            usage(3, "reviewer", 12),
            event(
                "tool.execution_start",
                5,
                r#""toolName":"view","toolCallId":"v""#,
            ),
            event(
                "assistant.message",
                6,
                r#""phase":"final_answer","content":"**No blockers.**\nFinal detail.""#,
            ),
            by_agent(event(
                "assistant.message",
                6,
                r#""phase":"final_answer","content":"From a subagent.""#,
            )),
            event("session.shutdown", 7, ""),
        ],
    );
    parent
}

#[test]
fn attributes_metrics_and_final_answers_to_their_input() {
    let inputs = parse(&[
        event(
            "user.message",
            0,
            r#""content":"First","interactionId":"i","messageId":"a""#,
        ),
        event("assistant.turn_start", 1, r#""interactionId":"i""#),
        usage(2, "one", 100),
        usage(3, "two", 200),
        event(
            "user.message",
            4,
            r#""content":"Follow-up","interactionId":"i","messageId":"b""#,
        ),
        event(
            "assistant.message",
            5,
            r#""phase":"final_answer","interactionId":"i","originatingMessageId":"a""#,
        ),
        event("abort", 7, r#""interactionId":"i""#),
    ]);
    assert_eq!(inputs[0].models, ["one", "two"]);
    assert_eq!(inputs[0].total(|usage| usage.input), Some(300));
    assert_eq!(inputs[0].total(|usage| usage.cache_read), None);
    let elapsed: Vec<String> = inputs.iter().map(|i| session_elapsed(i).label).collect();
    assert_eq!(elapsed, ["5.0s", "-"]);
}

#[test]
fn times_are_compared_by_instant_whatever_their_offset() {
    let answer = event(
        "assistant.message",
        0,
        r#""phase":"final_answer","interactionId":"i""#,
    );
    let input = event("user.message", 0, r#""content":"Go","interactionId":"i""#)
        .replace("T00:00:00Z", "T01:00:00+01:00");
    assert_eq!(session_elapsed(&parse(&[input, answer])[0]).label, "0.0s");
}

#[test]
fn marks_an_interruption_until_a_final_answer_replaces_it() {
    let mut events = vec![
        event("user.message", 0, r#""content":"Work","interactionId":"a""#),
        event("abort", 3, r#""interactionId":"a""#),
    ];
    let elapsed = session_elapsed(&parse(&events)[0]);
    assert_eq!((elapsed.label.as_str(), elapsed.marker), ("3.0s", '×'));
    events.push(event(
        "assistant.message",
        5,
        r#""interactionId":"a","phase":"final""#,
    ));
    let elapsed = session_elapsed(&parse(&events)[0]);
    assert_eq!((elapsed.label.as_str(), elapsed.marker), ("5.0s", ' '));
}

#[test]
fn only_a_matching_successful_recheck_clears_a_warning() {
    let check = |i: usize, command: &str, code: u8, output: &str| {
        let result = format!(
            r#""success":true,"result":{{"content":"{output}\n<shellId: s completed with exit code {code}>"}}"#
        );
        let args = format!(r#""command":"{command}""#);
        call(&i.to_string(), i, "bash", &args, &result)
    };
    let mut events = vec![
        event("user.message", 0, r#""content":"Lint""#),
        event("assistant.turn_start", 1, ""),
        check(2, "ruff check a.py", 1, "Found 1 error."),
        check(3, "ruff check b.py", 0, "All checks passed!"),
        check(4, "ruff check a.py || true", 0, "All checks passed!"),
        check(5, "ruff check a.py", 0, ""),
    ];
    let before = &parse(&events)[0].tools[0];
    assert!(before.flagged);
    assert_eq!(before.fields()[3], "Lint: no passing recheck found");
    events.push(check(6, "ruff check a.py", 0, "All checks passed!"));
    let after = &parse(&events)[0].tools[0];
    assert!(!after.flagged);
    assert_eq!(after.fields()[3], "Lint recheck passed");
}

#[test]
fn a_recorded_exit_code_counts_without_a_status_line() {
    let check = |id: &str, second, code: u8, output: &str| {
        let result = format!(
            r#""success":true,"result":{{"content":"{output}"}},"shellExecution":{{"exitCode":{code}}}"#
        );
        call(
            id,
            second,
            "bash",
            r#""command":"ruff check a.py""#,
            &result,
        )
    };
    let mut events = vec![
        event("user.message", 0, r#""content":"Lint""#),
        event("assistant.turn_start", 1, ""),
        check("a", 2, 1, "Found 1 error."),
    ];
    let failed = &parse(&events)[0].tools[0];
    assert!(failed.flagged);
    assert_eq!(failed.outcome, "tool completed, exit 1");
    assert_eq!(failed.issue, "Lint: no passing recheck found");
    events.push(check("b", 4, 0, "All checks passed!"));
    assert!(!parse(&events)[0].tools[0].flagged);
}

#[test]
fn argument_size_covers_the_whole_text_in_either_form() {
    let long = "x".repeat(8000);
    for args in [format!(r#"{{"command":"{long}"}}"#), format!(r#""{long}""#)] {
        let data = format!(r#""toolName":"bash","toolCallId":"a","arguments":{args}"#);
        let input = &parse(&[
            event("user.message", 0, r#""content":"Go""#),
            event("assistant.turn_start", 1, ""),
            event("tool.execution_start", 2, &data),
        ])[0];
        let tokens = input.tools[0].argument_tokens;
        assert!((2000..2010).contains(&tokens), "{tokens}");
    }
}

#[test]
fn denied_calls_do_not_expose_the_raw_error() {
    let denied = r#""success":false,"error":{"code":"denied","message":"Permission denied because no interactive user response was available. private detail"}"#;
    let input = &parse(&[
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        call("a", 2, "skill", r#""skill":"review""#, denied),
    ])[0];
    assert_eq!(input.tools[0].fields()[3], "Permission required");
    assert!(!input.tools[0].diagnostic.contains("private detail"));
    assert!(input.tools[0].result.is_empty());
}

/// A model request that read 900 of its 1,000 input tokens from the cache.
fn request(id: &str, second: usize) -> String {
    let data = format!(
        r#""usage":{{"accounting":{{"usageId":"{id}"}},"model":"m","inputTokens":1000,"outputTokens":20,"cacheReadTokens":900,"reasoningTokens":7,"duration":1500,"copilotUsage":{{"totalNanoAiu":2500000000}}}}"#
    );
    event("session.usage_record", second, &data)
}

fn message(id: &str, second: usize, rest: &str) -> String {
    let data = format!(r#""apiCallId":"{id}",{rest}"#);
    event("assistant.message", second, &data)
}

fn timeline_log() -> [String; 9] {
    [
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        request("one", 2),
        message("one", 3, r#""content":"I will **fix** the parser.""#),
        message(
            "one",
            3,
            r#""content":"","toolRequests":[{"toolCallId":"a","name":"bash"},{"toolCallId":"b","name":"apply_patch"}]"#,
        ),
        call(
            "a",
            4,
            "bash",
            r#""command":"cd /work && make check""#,
            r#""success":true,"result":{"content":"all good\n<exited with exit code 0>"}"#,
        ),
        event(
            "tool.execution_start",
            6,
            r#""toolName":"apply_patch","toolCallId":"b","arguments":"*** Begin Patch\n*** Update File: src/a.rs\n*** Add File: src/b.rs\n""#,
        ),
        event(
            "tool.execution_complete",
            9,
            r#""toolCallId":"b","success":true,"result":{"content":"Done"}"#,
        ),
        request("two", 10) + &message("two", 11, r#""phase":"final_answer","content":"Fixed.""#),
    ]
}

/// The line of a frame that contains `text`, with single spaces.
fn line_with(frame: &str, text: &str) -> String {
    let line = frame.lines().find(|line| line.contains(text));
    let words = line.unwrap_or_else(|| panic!("no {text:?} in:\n{frame}"));
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn timeline_shows_what_each_request_did_and_used() {
    use Key::*;
    let dir = TempDir::new();
    let path = dir.session("log", &timeline_log());
    let keys = [
        Enter,
        Tab,
        Right,
        Right,
        Right,
        Left,
        Left,
        Left,
        Char('b'),
        Char('q'),
    ];
    let mut script = Script::new((60, 150), &keys);
    script.browse(&path);
    let page = &script.frames[1];
    assert!(page.contains("2 requests · 5.0 credits · model 3.0s"));
    assert!(line_with(page, "Cached  ").starts_with("Cached 1,800 90.0% ██"));
    assert_eq!(
        line_with(page, "I will fix"),
        "▸ 1 “I will fix the parser.” 1k 90% 100 20 2.5 1.5s 5.0s"
    );
    assert!(page.contains("2 tools: Ran make check · Edited src/a.rs, src/b.rs"));
    assert_eq!(
        line_with(page, "Final answer:"),
        "▸ 2 Final answer: “Fixed.” 1k 90% 100 20 2.5 1.5s"
    );

    let opened = &script.frames[3];
    assert!(opened.contains("I will **fix** the parser."));
    assert!(opened.contains("7 reasoning tokens, not readable in the log"));
    assert!(!opened.contains("all good"));
    let inspected = &script.frames[5];
    assert!(inspected.contains("cd /work && make check"));
    assert!(inspected.contains("all good"));
    assert_eq!(&script.frames[2], &script.frames[8]);
}

#[test]
fn token_columns_use_one_unit_and_never_overstate_the_cache() {
    use crate::text::{cache_share, thousands};
    for (tokens, whole, tenths) in [
        (0, "0", "0"),
        (999, "999", "999"),
        (1_000, "1k", "1.0k"),
        (11_538, "12k", "11.5k"),
        (99_960, "100k", "100.0k"),
        (4_057_229, "4,057k", "4,057.2k"),
    ] {
        assert_eq!(thousands(Some(tokens), 0), whole);
        assert_eq!(thousands(Some(tokens), 1), tenths);
    }
    assert_eq!(thousands(None, 1), "?");

    for (input, cached, share) in [
        (Some(1_000), Some(1_000), "100%"),
        (Some(1_000), Some(999), "99%"),
        (Some(1_000), Some(0), "0%"),
        (Some(1_000), Some(1_001), "?"),
        (Some(0), Some(0), "?"),
        (Some(1_000), None, "?"),
    ] {
        assert_eq!(cache_share(input, cached), share);
    }
}

#[test]
fn narrow_timeline_drops_columns_before_the_description() {
    use Key::*;
    let dir = TempDir::new();
    let path = dir.session("log", &timeline_log());
    for (width, titles) in [
        (70, "# Did In Cache New in Model"),
        (52, "# Did In Cache"),
        (34, "# Did"),
    ] {
        let mut script = Script::new((70, width), &[Enter, Char('b'), Char('q')]);
        script.browse(&path);
        assert_eq!(line_with(&script.frames[1], "# "), titles);
        assert!(script.frames[1].contains("Final answer:"));
    }
}

#[test]
fn a_message_joins_only_the_usage_record_with_its_request_id() {
    let asks = r#""content":"First","toolRequests":[{"toolCallId":"a","name":"view"}]"#;
    let input = &parse(&[
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        message("one", 2, asks),
        event("assistant.message", 3, r#""content":"No request ID""#),
        request("one", 4),
        call("a", 5, "view", r#""path":"a""#, r#""success":true"#),
    ])[0];
    let steps = &input.steps.all;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].message, ["First"]);
    assert_eq!(steps[0].usage.as_ref().unwrap().new_input(), Some(100));
    assert_eq!(steps[0].calls, [0]);
    assert_eq!(steps[1].message, ["No request ID"]);
    assert!(steps[1].usage.is_none());
}

#[test]
fn timeline_groups_calls_that_no_request_claims() {
    let done = r#""success":true"#;
    let input = &parse(&[
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        message("old", 2, r#""content":"Looking""#),
        call("a", 3, "view", r#""path":"a""#, done),
        call("b", 5, "view", r#""path":"b""#, done),
        event("abort", 8, ""),
    ])[0];
    let steps = &input.steps.all;
    assert_eq!(steps.len(), 3);
    assert!(steps[0].is_request && steps[0].usage.is_none());
    assert_eq!(steps[1].calls, [0, 1]);
    assert_eq!(steps[1].tool_time(&input.tools), Some(3.0));
    assert_eq!(steps[2].note, "Interrupted");
    assert_eq!(input.total(|u| u.input), None);
}

#[test]
fn drills_from_an_input_into_its_child_session() {
    use Key::*;
    let dir = TempDir::new();
    let path = linked_sessions(&dir);
    let keys = [Right, Down, Right, Right, Left, Char('b'), Char('q')];
    let mut script = Script::new((30, 150), &keys);
    script.browse(&path);
    let frames = &script.frames;
    assert!(frames[0].contains("▸  Implement · 1 child"));
    assert!(frames[1].contains("▾  Implement · 1 child"));
    assert!(frames[1].contains("└─ check (12345678)"));
    assert!(frames[3].starts_with("Implement › check (12345678)"));
    assert!(frames[3].contains("› ▸ Child reported: No blockers."));
    assert!(!frames[3].contains("Recorded at L"));
    assert!(frames[4].contains("Recorded at L"));
    assert_eq!(frames[3], frames[5]);
}

/// An input whose first request starts two sessions, and whose second does not.
fn parent_of_two(dir: &TempDir) -> PathBuf {
    const OTHER: &str = "87654321-1111-2222-3333-444444444444";
    let launch = |id: &str, second, name: &str, child: &str| {
        let args = format!(r#""command":"copilot --name {name} -p review""#);
        let output =
            format!(r"Resume  copilot --resume={child}\n<shellId: 7 completed with exit code 0>");
        call(
            id,
            second,
            "bash",
            &args,
            &format!(r#""success":true,"result":{{"content":"{output}"}}"#),
        )
    };
    let asked = r#""content":"Reviewing","toolRequests":[{"toolCallId":"a","name":"bash"},{"toolCallId":"b","name":"bash"}]"#;
    let path = linked_sessions(dir);
    fs::write(
        &path,
        [
            event("user.message", 0, r#""content":"Implement""#),
            event("assistant.turn_start", 1, ""),
            request("one", 2) + &message("one", 2, asked),
            launch("a", 3, "check", CHILD),
            launch("b", 4, "gone", OTHER),
            request("two", 8) + &message("two", 8, r#""phase":"final_answer","content":"Done.""#),
        ]
        .concat(),
    )
    .unwrap();
    path
}

#[test]
fn details_list_children_and_open_their_pages() {
    use Key::*;
    let dir = TempDir::new();
    let path = parent_of_two(&dir);
    let keys = [
        Enter,
        Tab,
        Right,
        Left,
        Down,
        Enter,
        Char('q'),
        Left,
        Char('q'),
    ];
    let mut script = Script::new((60, 150), &keys);
    script.browse(&path);
    let frames = &script.frames;
    let page = &frames[1];
    let order = ["USAGE", "CHILD SESSIONS", "WHAT THE MODEL DID"].map(|title| page.find(title));
    assert!(order.is_sorted() && order[0].is_some(), "{page}");
    assert_eq!(
        line_with(page, "check (12345678)"),
        "? check (12345678) reviewer 12 1 1 1 5.0s"
    );
    assert!(line_with(page, "gone (87654321)").starts_with("? gone (87654321)"));
    assert!(page.contains("↳ started check") && page.contains("↳ started gone"));
    assert_eq!(page.matches("↳ started").count(), 2);
    assert_eq!(line_with(page, "Child   "), "Child ◆◆");
    let cyan = script.cyan[1].split_whitespace().collect::<Vec<_>>();
    assert_eq!(cyan.join(" "), "◆◆ ↳ started check↳ started gone");

    assert!(frames[2].contains("› ? check") && frames[2].contains("Right open child"));
    assert!(frames[3].starts_with("Implement › Input 1: Implement › check (12345678)"));
    assert!(frames[3].contains("Child reported: No blockers."));
    assert_eq!(frames[2], frames[4]);
    assert!(frames[6].contains("Child log unavailable"));
    assert_eq!(frames[5], frames[7]);
    assert_eq!(frames[0], frames[8]);
}

#[test]
fn commands_after_the_prompt_need_exactly_one_child_id() {
    const OTHER: &str = "87654321-1111-2222-3333-444444444444";
    let logged = "copilot --name check -p review > log 2>&1; status=$?; tail log; exit $status";
    let named = format!("copilot --session-id {CHILD} -p review; true");
    let resumed = format!("copilot -p review; copilot --resume={OTHER} -p more");
    let id = |id: &str| format!("Resume  copilot --resume={id}\n");
    let cases = [
        (logged, id(CHILD), Some(CHILD)),
        (logged, id(CHILD) + &id(OTHER), None),
        (logged, String::new(), None),
        (&named, id(CHILD), Some(CHILD)),
        (&named, String::new(), None),
        (&resumed, id(OTHER), None),
    ];
    for (command, output, child) in cases {
        let mut launches = Launches::default();
        launches.start("a", command, 1, None);
        let output = output + "<shellId: 7 completed with exit code 0>";
        let found = launches.complete("a", Some(&output), None);
        assert_eq!(found.as_deref(), child, "{command}\n{output}");
    }
}

#[test]
fn only_verified_launches_are_shown_as_children() {
    let children = |command: &str, output: &str| {
        let args = format!(r#""command":"copilot --session-id {CHILD} -p review{command}""#);
        let result =
            format!(r#""result":{{"content":"{output}<shellId: 7 completed with exit code 0>"}}"#);
        let inputs = parse(&[
            event("user.message", 0, r#""content":"Implement""#),
            event("assistant.turn_start", 1, ""),
            call("a", 2, "bash", &args, &result),
        ]);
        inputs[0].children.len()
    };
    let resume = format!(r"Resume  copilot --resume={CHILD}\n");
    assert_eq!(children("; true", ""), 0);
    assert_eq!(children("; true", &resume), 1);
    assert_eq!(children("", ""), 1);
}

#[test]
fn right_expands_an_input_then_opens_its_details() {
    use Key::*;
    let dir = TempDir::new();
    let path = linked_sessions(&dir);
    let keys = [Right, Right, Left, Left, Char('q')];
    let mut script = Script::new((30, 150), &keys);
    script.browse(&path);
    let frames = &script.frames;
    assert!(frames[1].contains("└─ check") && frames[1].contains("Right details"));
    assert!(frames[2].contains("Input 1: Implement"));
    assert_eq!(frames[3], frames[1]);
    assert_eq!(frames[4], frames[0]);
}

#[test]
fn log_text_cannot_send_control_characters_to_the_terminal() {
    let dir = TempDir::new();
    let content = r#""content":"Hi\u001b[31m\u0007 there\nsecond\u009b2J""#;
    let path = dir.session("log", &[event("user.message", 0, content)]);
    let mut script = Script::new((20, 80), &[Key::Enter, Key::Char('b'), Key::Char('q')]);
    script.browse(&path);
    for frame in &script.frames {
        assert!(!frame.contains(|c: char| c.is_control() && c != '\n'));
    }
    assert!(script.frames[1].contains("second"));
}

#[test]
fn live_refresh_keeps_the_selected_input_when_the_order_changes() {
    let dir = TempDir::new();
    let path = dir.session(
        "log",
        &[
            event(
                "user.message",
                0,
                r#""content":"Alpha","interactionId":"a""#,
            ),
            event("assistant.turn_start", 1, r#""interactionId":"a""#),
            usage(2, "m", 1),
            usage(3, "m", 1),
            event("assistant.turn_end", 4, ""),
            event("user.message", 5, r#""content":"Beta","interactionId":"b""#),
            event("assistant.turn_start", 6, r#""interactionId":"b""#),
            usage(7, "m", 1),
        ],
    );
    let keys = [Key::Char('r'), Key::Down, Key::Tick, Key::Char('q')];
    let mut script = Script::new((12, 100), &keys);
    script.growth = Some((
        Key::Tick,
        path.clone(),
        usage(8, "m", 1) + &usage(9, "m", 1),
    ));
    script.browse(&path);
    assert!(script.selected[2].starts_with("2   Beta"));
    assert!(script.selected[3].starts_with("1   Beta"));
}

#[test]
fn moving_between_inputs_does_not_reread_a_changed_log() {
    let dir = TempDir::new();
    let input = |second, text| event("user.message", second, &format!(r#""content":"{text}""#));
    let path = dir.session("log", &[input(0, "Alpha"), input(1, "Beta")]);
    let keys = [Key::Down, Key::Up, Key::Tick, Key::Char('q')];
    let mut script = Script::new((12, 100), &keys);
    script.growth = Some((Key::Down, path.clone(), input(2, "Gamma")));
    script.browse(&path);
    let frames = &script.frames;
    assert!(frames[1].contains("2/2 inputs") && frames[2].contains("2/2 inputs"));
    assert!(frames[3].contains("3/3 inputs"));
}

#[test]
fn a_half_written_line_keeps_the_last_valid_snapshot() {
    let dir = TempDir::new();
    let path = dir.session("log", &[event("user.message", 0, r#""content":"Task""#)]);
    let current = read_snapshot(&path, &mut Starts::default())
        .unwrap()
        .signature;
    append(&path, r#"{"type":"#);
    let warning = refresh_snapshot(&path, current, &mut Starts::default())
        .err()
        .unwrap();
    assert!(warning.contains("last valid snapshot"));
    append(&path, "\"other\",\"data\":{}}\n");
    let snapshot = refresh_snapshot(&path, current, &mut Starts::default())
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.inputs[0].text, "Task");
}

#[test]
fn empty_and_invalid_logs_are_errors() {
    let dir = TempDir::new();
    for log in ["", "not json\n", "[1]\n"] {
        assert!(read_snapshot(&dir.session("log", &[log.into()]), &mut Starts::default()).is_err());
    }
}

#[test]
fn picker_nests_a_child_and_finds_it_by_id() {
    let dir = TempDir::new();
    linked_sessions(&dir);
    let other = dir.session(
        "other",
        &[event("user.message", 0, r#""content":"Unrelated""#)],
    );
    // Files written together can share a timestamp, and the newest is selected.
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
    let file = fs::File::options().write(true).open(other).unwrap();
    file.set_modified(later).unwrap();
    let mut keys = vec![Key::Char('/')];
    keys.extend(CHILD.to_uppercase().chars().map(Key::Char));
    keys.extend([Key::Enter, Key::Enter]);
    let mut script = Script::new((20, 120), &keys);
    let picked = choose_session(
        &mut Screen::new(&mut script).unwrap(),
        &dir.0,
        &mut SessionCache::default(),
        None,
        &mut PickerFilter::default(),
    );
    assert_eq!(
        picked.unwrap(),
        Some(dir.0.join(CHILD).join("events.jsonl"))
    );
    let (first, last) = (&script.frames[0], script.frames.last().unwrap());
    assert!(first.contains("Implement") && first.contains("Unrelated"));
    assert!(!first.contains("└─"));
    assert!(last.contains("└─") && last.contains("Review it"));
    assert!(!last.contains("Unrelated"));
}

#[test]
fn picker_right_expands_a_parent_then_opens_it() {
    let dir = TempDir::new();
    let parent = linked_sessions(&dir);
    let mut script = Script::new((20, 120), &[Key::Right, Key::Right]);
    let picked = choose_session(
        &mut Screen::new(&mut script).unwrap(),
        &dir.0,
        &mut SessionCache::default(),
        Some("parent".into()),
        &mut PickerFilter::default(),
    );
    assert_eq!(picked.unwrap(), Some(parent));
    assert!(!script.frames[0].contains("└─"));
    assert!(script.frames[1].contains("└─") && script.frames[1].contains("Right open"));
}

#[test]
fn workspace_metadata_reads_quoted_and_plain_scalars() {
    let dir = TempDir::new();
    let path = dir.0.join("workspace.yaml");
    for (value, expected) in [
        ("'It''s fine' # note", "It's fine"),
        (r#""Say \"hi\"""#, r#"Say "hi""#),
        ("'''a'''", "'a'"),
        ("''", ""),
        ("Plain # comment", "Plain"),
        ("C#sharp", "C#sharp"),
    ] {
        fs::write(&path, format!("name: {value}\ncwd: /work\n")).unwrap();
        let (metadata, warning) = workspace_metadata(&path);
        assert_eq!(metadata.name.as_deref(), Some(expected));
        assert_eq!(metadata.cwd.as_deref(), Some("/work"));
        assert_eq!(warning, "");
    }
    let long = "it''s ".repeat(50_000);
    fs::write(&path, format!("name: '{long}'\n")).unwrap();
    assert_eq!(workspace_metadata(&path).1, "");
    for value in ["[a, b]", "'open", "'open''", "'a' b"] {
        fs::write(&path, format!("name: {value}\n")).unwrap();
        assert_ne!(workspace_metadata(&path).1, "", "{value}");
    }
}

/// The keys that type some text.
fn typed(text: &str) -> Vec<Key> {
    text.chars().map(Key::Char).collect()
}

/// Run the picker over two sessions starting "qui" and one that does not.
fn pick(keys: &[Key]) -> (Script, Option<PathBuf>, PickerFilter) {
    let dir = TempDir::new();
    for (id, title) in [("a", "Quick job"), ("b", "Quiet job"), ("c", "Other")] {
        let content = format!(r#""content":"{title}""#);
        dir.session(id, &[event("user.message", 0, &content)]);
    }
    let mut script = Script::new((20, 120), keys);
    let mut search = PickerFilter::default();
    let picked = choose_session(
        &mut Screen::new(&mut script).unwrap(),
        &dir.0,
        &mut SessionCache::default(),
        None,
        &mut search,
    );
    (script, picked.unwrap(), search)
}

#[test]
fn picker_filters_on_each_key_and_enter_keeps_the_filter() {
    // In the list, `q` quits and `k` moves up.
    let mut keys = typed("/quick");
    keys.extend([Key::Backspace, Key::Backspace, Key::Down]);
    keys.extend([Key::Enter, Key::Char('q')]);
    let (script, picked, search) = pick(&keys);
    assert_eq!((picked, search.query.as_str()), (None, "qui"));
    let frames = &script.frames;
    assert!(frames[1].contains("Search (Enter keeps") && frames[1].contains("Other"));
    assert!(frames[2].contains("| 2/3 | search: q") && !frames[2].contains("Other"));
    assert!(frames[6].contains("| 1/3 | search: quick") && !frames[6].contains("Quiet"));
    assert!(frames[8].contains("| 2/3 | search: qui"));
    assert_ne!(script.selected[8], script.selected[9]);
    assert_eq!(script.selected[9], script.selected[10]);
    assert!(!frames[10].contains("Search (Enter keeps"));
}

#[test]
fn picker_moves_by_a_page_and_stops_at_the_ends() {
    use Key::*;
    let dir = TempDir::new();
    for n in 0..8 {
        let content = format!(r#""content":"Job {n}""#);
        dir.session(&n.to_string(), &[event("user.message", 0, &content)]);
    }
    let mut keys = vec![Down; 7];
    keys.extend([
        PageUp,
        PageUp,
        PageUp,
        PageDown,
        PageDown,
        PageDown,
        Char('q'),
    ]);
    // Eight lines leave room for three sessions.
    let mut script = Script::new((8, 120), &keys);
    choose_session(
        &mut Screen::new(&mut script).unwrap(),
        &dir.0,
        &mut SessionCache::default(),
        None,
        &mut PickerFilter::default(),
    )
    .unwrap();
    let job = |row: &String| row[row.find("Job").unwrap()..].trim_end().to_string();
    let jobs: Vec<String> = script.selected.iter().map(job).collect();
    let moved: Vec<_> = jobs[8..]
        .iter()
        .map(|job| jobs[..8].iter().position(|other| other == job).unwrap())
        .collect();
    assert_eq!(moved, [4, 1, 0, 3, 6, 7]);
}

#[test]
fn both_lists_jump_ten_rows_and_to_either_end() {
    use Key::*;
    let dir = TempDir::new();
    let input = |n: usize| event("user.message", n, &format!(r#""content":"Job {n:02}""#));
    let keys = [
        ShiftDown,
        ShiftDown,
        ShiftDown,
        ShiftUp,
        Char('g'),
        Char('G'),
        Char('g'),
        ShiftUp,
        Char('/'),
        ShiftDown,
        Esc,
        Char('q'),
    ];
    let expected = [0, 10, 20, 24, 14, 0, 24, 0, 0, 0, 10];
    let job = |row: &str| row[row.find("Job").unwrap() + 4..][..2].parse().unwrap();

    let path = dir.session("log", &(0..25).map(input).collect::<Vec<_>>());
    let mut script = Script::new((40, 120), &keys);
    script.browse(&path);
    let rows: Vec<usize> = script.selected[..11].iter().map(|row| job(row)).collect();
    assert_eq!(rows, expected);

    let dir = TempDir::new();
    for n in 0..25 {
        dir.session(&format!("{n:02}"), &[input(n)]);
    }
    let mut script = Script::new((40, 120), &keys);
    choose_session(
        &mut Screen::new(&mut script).unwrap(),
        &dir.0,
        &mut SessionCache::default(),
        None,
        &mut PickerFilter::default(),
    )
    .unwrap();
    // Sessions are in order of modification, so compare places in the list.
    let frame = script.frames[0].lines();
    let listed: Vec<usize> = frame.filter(|line| line.contains("Job")).map(job).collect();
    let place = |row: &String| listed.iter().position(|&n| n == job(row)).unwrap();
    let rows: Vec<usize> = script.selected[..11].iter().map(place).collect();
    assert_eq!(rows, expected);
}

#[test]
fn picker_search_edits_the_old_filter_and_escape_restores_it() {
    let mut keys = typed("/qui");
    keys.extend([Key::Enter, Key::Down]);
    keys.extend(typed("/zz"));
    keys.extend([Key::Esc, Key::Enter]);
    let (script, picked, _) = pick(&keys);
    assert!(picked.is_some());
    let last = script.frames.len() - 1;
    assert!(script.frames[last - 1].contains("| 0/3 | search: quizz"));
    assert!(script.frames[last - 1].contains("No matching sessions."));
    assert!(script.frames[last].contains("| 2/3 | search: qui "));
    assert_ne!(script.selected[5], script.selected[6]);
    assert_eq!(script.selected[6], script.selected[last]);
}

#[test]
fn inputs_filter_on_each_key_and_escape_restores_the_selection() {
    let dir = TempDir::new();
    let input = |second, text| event("user.message", second, &format!(r#""content":"{text}""#));
    let path = dir.session(
        "log",
        &[input(0, "Alpha"), input(1, "Quote"), input(2, "Quiet")],
    );
    let mut keys = vec![Key::Down];
    keys.extend(typed("/qui"));
    keys.extend([Key::Left, Key::Tick, Key::Esc]);
    keys.extend(typed("/qu"));
    keys.extend([Key::Down, Key::Enter, Key::Enter]);
    keys.extend(typed("bq"));
    let mut script = Script::new((14, 100), &keys);
    script.growth = Some((Key::Tick, path.clone(), input(3, "Quit")));
    script.browse(&path);
    let frames = &script.frames;
    assert!(frames[3].contains("2/3 inputs") && frames[3].contains("1   Quote"));
    assert!(frames[5].contains("1/3 inputs") && frames[5].contains("search: qui"));
    assert_eq!(frames[5], frames[6]);
    assert!(frames[7].contains("2/4 inputs") && frames[7].contains("Quit"));
    assert!(frames[8].contains("4/4 inputs"));
    assert!(script.selected[8].starts_with("2   Quote"));
    assert!(script.selected[12].starts_with("2   Quiet"));
    assert!(frames[14].contains("Input 2: Quiet"));
}

#[test]
fn search_field_shows_the_end_of_a_long_entry() {
    let mut script = Script::new((10, 25), &[]);
    let mut screen = Screen::new(&mut script).unwrap();
    SearchField::new(CHILD).draw(&mut screen);
    screen.refresh().unwrap();
    assert!(script.shown.contains(&CHILD[CHILD.len() - 10..]));
}

#[test]
fn text_fits_by_cell_and_breaks_at_words_and_hyphens() {
    assert_eq!(column("日本語", 5), "日本~");
    assert_eq!(column("e\u{301}a", 3), "e\u{301}a ");
    assert_eq!(
        wrap_words("Models: gpt-6-luna", 9),
        ["Models: g", "pt-6-luna"]
    );
    assert_eq!(
        wrap_words("a well-known fact", 8),
        ["a well-", "known", "fact"]
    );
    assert_eq!(shorten("one two three", 8), "one two…");
    assert_eq!(wrap_words("Skills: 日本語", 11), ["Skills:", "日本語"]);
    assert_eq!(wrap_words("日本語日本", 5), ["日本", "語日", "本"]);
    assert_eq!(wrap_words("日e\u{301}本", 1), ["日", "e\u{301}", "本"]);
    assert_eq!(shorten("日本語 日本語 abc", 10), "日本語…");
    assert_eq!(
        wrap_indented("    let total = one", 14),
        ["    let total", "    = one"]
    );
    assert_eq!(wrap_indented("          deep", 8), ["    deep"]);
    assert_eq!(wrap_indented("   ", 8), [""]);
}

#[test]
fn a_check_passes_only_when_the_exit_code_is_its_own() {
    use crate::ending::verifications;
    let found = |command: &str| {
        let checks = verifications(command).into_iter().map(|check| {
            let certain = match (check.exit.success, check.exit.failure) {
                (true, true) => "",
                (true, false) => " if zero",
                _ => " unclear",
            };
            format!("{}{certain}", check.kind)
        });
        checks.collect::<Vec<_>>().join(", ")
    };
    for (command, expected) in [
        ("cd app && cargo test --quiet 2>&1", "Tests"),
        ("cargo test 2>&1 | tail -5", "Tests unclear"),
        ("set -o pipefail; cargo test | tail", "Tests"),
        ("cargo test | tail; set -o pipefail", "Tests unclear"),
        ("pytest; echo done", "Tests unclear"),
        ("pytest &", "Tests unclear"),
        ("set -e\npytest\necho done", "Tests"),
        ("pytest; set -e", "Tests unclear"),
        ("set -e; set +e; pytest; echo", "Tests unclear"),
        ("set -e; pytest && echo ok; echo", "Tests unclear"),
        ("set -e; cd app && pytest; echo", "Tests unclear"),
        ("pytest || true", "Tests unclear"),
        ("true || pytest", "Tests unclear"),
        ("(cd app && pytest)", "Tests"),
        ("(cd app && pytest) 2>&1", "Tests"),
        ("(cd app && pytest) > log 2>&1", "Tests if zero"),
        ("cd app && pytest > log 2>&1", "Tests"),
        ("cd app 2>/dev/null && pytest", "Tests if zero"),
        ("set -o pipefail; pytest | head", "Tests if zero"),
        ("(set -e); pytest; echo", "Tests unclear"),
        ("true || (cd app && pytest)", "Tests unclear"),
        ("echo $(cd app && pytest)", "Tests unclear"),
        ("set -e\nif x; then\npytest\nfi", "Tests unclear"),
        ("test -d app || exit 0; pytest", "Tests unclear"),
        ("test -d app || exit 1; pytest", "Tests if zero"),
        ("false && set -e; pytest; echo", "Tests unclear"),
        ("pytest - <<EOF\nx\nEOF\ntrue", "Tests unclear"),
        (
            "A=1 .venv/bin/python -m pytest -q && ruff check .",
            "Tests if zero, Lint if zero",
        ),
        (
            "pnpm --filter @a/b run typecheck && pnpm exec prettier --check x",
            "Types if zero, Formatting if zero",
        ),
        ("make -C tests lint", "Lint"),
        ("./host-check.sh", "Other checks"),
        ("scripts/build-latest.sh", "Build"),
        ("grep -r pytest . && test -f 'a; pytest'", ""),
        ("cat > x <<EOF\npytest\nEOF", ""),
        ("pytest --version", ""),
    ] {
        assert_eq!(found(command), expected, "{command}");
    }
}

/// The part of the first detail page that says how the input ended.
fn ending(events: &[String]) -> String {
    let dir = TempDir::new();
    let path = dir.session("log", events);
    let mut script = Script::new((60, 120), &[Key::Enter, Key::Char('b'), Key::Char('q')]);
    script.browse(&path);
    let page = script.frames[1].split("HOW IT ENDED").nth(1).unwrap();
    page.split("\n\n").next().unwrap().into()
}

#[test]
fn ending_shows_the_answer_checks_and_later_edits() {
    let done = r#""success":true,"result":{"content":"ok"},"shellExecution":{"exitCode":0}"#;
    let failed = r#""success":true,"result":{"content":"no"},"shellExecution":{"exitCode":1}"#;
    let edited = r#""success":true,"result":{"content":"ok"}"#;
    let page = ending(&[
        event("user.message", 0, r#""interactionId":"i","content":"Go""#),
        event("assistant.turn_start", 1, r#""interactionId":"i""#),
        call("a", 2, "bash", r#""command":"pytest""#, failed),
        call("b", 3, "bash", r#""command":"pytest""#, done),
        call("c", 4, "edit", r#""path":"/w/a.rs""#, edited),
        call("d", 5, "bash", r#""command":"mypy ." "#, failed),
        call("e", 6, "bash", r#""command":"ruff check . | tail" "#, done),
        request("two", 7) + &message("two", 8, r#""phase":"final_answer","content":"Fixed.""#),
        event("user.message", 20, r#""content":"Still broken""#),
    ]);
    assert_eq!(
        line_with(&page, "Final"),
        "Final answer after 1 request and 8.0s"
    );
    assert_eq!(line_with(&page, "Answer "), "Answer Fixed.");
    assert_eq!(line_with(&page, "Edited"), "Edited 1: /w/a.rs");
    assert_eq!(
        line_with(&page, "Tests"),
        "Tests passed, last of 2 runs. Files were edited afterwards"
    );
    assert_eq!(line_with(&page, "Types"), "Types failed (exit code 1)");
    assert_eq!(
        line_with(&page, "Lint"),
        "Lint result unclear from the exit code"
    );
    assert_eq!(line_with(&page, "Next input"), "Next input “Still broken”");
}

#[test]
fn a_failed_cd_does_not_count_as_a_failed_check() {
    let run = |output: &str| {
        let result = format!(
            r#""success":true,"result":{{"content":"{output}"}},"shellExecution":{{"exitCode":1}}"#
        );
        let page = ending(&[
            event("user.message", 0, r#""content":"Go""#),
            event("assistant.turn_start", 1, ""),
            call("a", 2, "bash", r#""command":"cd app && pytest""#, &result),
        ]);
        line_with(&page, "Tests")
    };
    let unclear = "Tests result unclear from the exit code";
    let missing = "cd: app: No such file or directory";
    assert_eq!(run(&format!("/bin/bash: line 1: {missing}")), unclear);
    assert_eq!(run(&format!("bash: {missing}")), unclear);
    assert_eq!(run("sh: 1: cd: can't cd to app"), unclear);
    assert_eq!(run("cd: no such file or directory: app"), unclear);
    let failed = "Tests failed (exit code 1)";
    assert_eq!(run("1 failed"), failed);
    assert_eq!(run(&format!("tests/run.sh: line 9: {missing}")), failed);
}

#[test]
fn the_latest_check_is_the_last_one_called_whatever_its_step() {
    let run = |id: &str, second, turn: u8, code: u8| {
        let start = format!(
            r#""turnId":"{turn}","toolName":"bash","toolCallId":"{id}","arguments":{{"command":"pytest"}}"#
        );
        let done =
            format!(r#""toolCallId":"{id}","success":true,"shellExecution":{{"exitCode":{code}}}"#);
        event("tool.execution_start", second, &start)
            + &event("tool.execution_complete", second + 1, &done)
    };
    let page = ending(&[
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        run("a", 2, 1, 0),
        run("b", 4, 2, 0),
        run("c", 6, 1, 1),
    ]);
    assert_eq!(
        line_with(&page, "Tests"),
        "Tests failed (exit code 1), last of 3 runs"
    );
}

#[test]
fn edited_files_come_from_paths_rather_than_labels() {
    let done = r#""success":true,"result":{"content":"ok"}"#;
    let page = ending(&[
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        call("a", 2, "create", r#""path":"/w/report, final.md""#, done),
        call(
            "b",
            4,
            "edit",
            r#""path":"/w/b.rs","description":"Fix it, now""#,
            done,
        ),
        call("c", 6, "edit", r#""path":"/w/b.rs""#, done),
    ]);
    assert_eq!(
        line_with(&page, "2: "),
        "Edited 2: /w/report, final.md, /w/b.rs"
    );
}

#[test]
fn details_end_with_the_notes_and_limitations() {
    let dir = TempDir::new();
    let events = [
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        call("a", 2, "bash", r#""command":"ls""#, r#""success":false"#),
        request("one", 3) + &message("one", 4, r#""content":"Looking.""#),
    ];
    let path = dir.session("log", &events);
    let mut script = Script::new((90, 120), &[Key::Enter, Key::Char('b'), Key::Char('q')]);
    script.browse(&path);
    let mut rest = script.frames[1].as_str();
    for part in [
        "YOUR INPUT",
        "HOW IT ENDED",
        "OUTSTANDING TOOL WARNINGS",
        "USAGE",
        "Model ",
        "WHAT THE MODEL DID",
        "NOTES",
        "Usage counts are",
        "LIMITATIONS",
    ] {
        let found = rest.split_once(part);
        rest = found
            .unwrap_or_else(|| panic!("{part} is missing or out of order"))
            .1;
    }
}

#[test]
fn arrows_move_between_items_and_scroll_through_long_text() {
    let long: Vec<String> = (0..60).map(|n| format!("Line {n:02}.")).collect();
    let ask = |text: &str, id: &str| {
        format!(r#""content":"{text}","toolRequests":[{{"toolCallId":"{id}","name":"bash"}}]"#)
    };
    let run = |id: &str, second| call(id, second, "bash", r#""command":"ls""#, r#""success":true"#);
    let dir = TempDir::new();
    let path = dir.session(
        "log",
        &[
            event("user.message", 0, r#""content":"Go""#),
            event("assistant.turn_start", 0, ""),
            request("one", 1) + &message("one", 2, &ask("Short.", "a")),
            run("a", 3),
            request("two", 5) + &message("two", 6, &ask(&long.join("\\n"), "b")),
            run("b", 7),
            request("three", 9) + &message("three", 10, r#""content":"Done.""#),
        ],
    );
    let pointer = |frame: &String| {
        let line = frame.lines().find(|line| line.starts_with('›')).unwrap();
        line.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let mut keys = vec![Key::Enter];
    keys.extend([Key::Down; 6]);
    keys.extend([Key::Up; 6]);
    keys.extend(typed("bq"));
    let mut script = Script::new((60, 120), &keys);
    script.browse(&path);
    let stops: Vec<String> = script.frames[1..14].iter().map(pointer).collect();
    for (stop, expected) in stops.iter().zip([
        "› YOUR INPUT",
        "› HOW IT ENDED",
        "› USAGE",
        "› WHAT THE MODEL DID",
        "› ▸ 1 “Short.”",
        "› ▸ 2 “Line 00.",
        "› ▸ 3 “Done.”",
    ]) {
        assert!(stop.starts_with(expected), "{expected:?} in {stops:#?}");
    }
    let back: Vec<_> = stops[7..].iter().rev().collect();
    assert_eq!(back, stops[..6].iter().collect::<Vec<_>>());

    // Open the second request on a short screen, then read down and back up.
    let mut keys = vec![Key::Enter];
    keys.extend([Key::Tab; 2]);
    keys.push(Key::Right);
    keys.extend([Key::Down; 14]);
    keys.extend([Key::Up; 14]);
    keys.extend(typed("bq"));
    let mut script = Script::new((20, 120), &keys);
    script.browse(&path);
    for frames in [&script.frames[4..19], &script.frames[18..33]] {
        for line in &long {
            let seen = |frame: &String| {
                frame
                    .lines()
                    .any(|text| text.trim_matches([' ', '›']) == line)
            };
            assert!(frames.iter().any(seen), "never showed {line}");
        }
    }
    let down = script.frames[4..19].iter().map(pointer);
    let calls = down.filter(|line| line.contains(" bash ")).count();
    assert_eq!(calls, 1);
}

#[test]
fn the_strip_and_column_titles_stay_while_the_timeline_scrolls() {
    let mut log = vec![
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 0, ""),
    ];
    for n in 1..=40 {
        let id = format!("r{n}");
        log.push(request(&id, n));
        log.push(message(&id, n, &format!(r#""content":"Reply {n:02}.""#)));
    }
    let dir = TempDir::new();
    let path = dir.session("log", &log);
    let mut keys = vec![Key::Enter];
    keys.extend([Key::Down; 44]);
    keys.extend([Key::Up; 39]);
    keys.extend(typed("bq"));
    // Only a tall screen has room for the strip.
    for (height, above) in [(40, "Message"), (20, "")] {
        let mut script = Script::new((height, 120), &keys);
        script.browse(&path);
        let frames = &script.frames[6..85];
        for frame in frames {
            let lines: Vec<&str> = frame.lines().collect();
            let count = |text: &str| lines.iter().filter(|line| line.contains(text)).count();
            assert_eq!(count("Cache  New in"), 1, "{frame}");
            assert_eq!(count("›"), 2, "breadcrumb and cursor in:\n{frame}");
            let titles = lines.iter().position(|line| line.contains("Cache  New in"));
            let cursor = lines.iter().rposition(|line| line.starts_with('›'));
            assert!(titles < cursor, "{frame}");
            if !above.is_empty() {
                assert_eq!(count(above), 1, "{frame}");
            }
        }
        let at_end = |frame: &&String| frame.contains("Reply 40.") && !frame.contains("Reply 01.");
        let last = frames.iter().find(at_end).unwrap();
        let at = last.lines().position(|line| line.contains("Cache  New in"));
        assert_eq!(at, Some(if above.is_empty() { 2 } else { 8 }), "{last}");
    }
}

#[test]
fn a_long_input_is_cut_until_expanded() {
    use Key::*;
    let frames = |height, count: usize, keys: &[Key]| {
        let text: Vec<String> = (1..=count).map(|n| format!("Line {n:02}.")).collect();
        let content = format!(r#""content":"{}""#, text.join("\\n"));
        let dir = TempDir::new();
        let path = dir.session("log", &[event("user.message", 0, &content)]);
        let mut script = Script::new((height, 80), keys);
        script.browse(&path);
        script.frames
    };
    let short = &frames(60, 10, &[Enter, Char('b'), Char('q')])[1];
    assert!(short.contains("› YOUR INPUT") && short.contains("Line 10."));
    assert!(!short.contains("more lines") && !short.contains("Right expand"));

    let long = frames(
        60,
        11,
        &[Enter, Right, Char('b'), Right, Char('b'), Char('q')],
    );
    let cut = &long[1];
    assert!(cut.contains("› ▸ YOUR INPUT") && cut.contains("Right expand"));
    assert!(cut.contains("│ Line 06.") && !cut.contains("│ Line 07."));
    assert!(cut.contains("│ … 5 more lines") && cut.contains("USAGE"));
    let open = &long[2];
    assert!(open.contains("› ▾ YOUR INPUT") && open.contains("Left collapse"));
    assert!(open.contains("Line 11.") && !open.contains("more lines"));
    // Leaving the page and coming back collapses the input again.
    assert_eq!(&long[4], cut);

    // Collapsing from inside the text returns to its title.
    let keys = [Enter, Right, PageDown, Left, Left, Char('q')];
    let inside = frames(20, 60, &keys);
    assert!(inside[3].contains("› ") && !inside[3].contains("YOUR INPUT"));
    assert_eq!(inside[4], inside[1]);
    assert_eq!(inside[5], inside[0]);
}

#[test]
fn usage_lines_up_and_shortens_long_values() {
    let usage = r#""usage":{"accounting":{"usageId":"u"},"model":"m","inputTokens":17761965,"outputTokens":62391,"cacheReadTokens":17343728,"duration":1279000,"copilotUsage":{"totalNanoAiu":1361200000000}}"#;
    let skill = |name: &str| event("skill.invoked", 3, &format!(r#""name":"{name}""#));
    let mut events = vec![
        event("user.message", 0, r#""interactionId":"i","content":"Go""#),
        event("assistant.turn_start", 1, ""),
        event("session.usage_record", 2, usage),
        skill("beta"),
        skill("alpha"),
        skill("beta"),
        message(
            "u",
            4010,
            r#""interactionId":"i","phase":"final_answer","content":"Done.""#,
        ),
    ];
    let page = |events: &[String], width| {
        let dir = TempDir::new();
        let path = dir.session("log", events);
        let mut script = Script::new((90, width), &[Key::Enter, Key::Char('b'), Key::Char('q')]);
        script.browse(&path);
        let rest = script.frames[1].split("USAGE").nth(1).unwrap();
        rest.split("WHAT THE").next().unwrap().to_string()
    };
    let wide = page(&events, 120);
    for row in [
        "  Time          1h 06m 50s elapsed · 21m 19s model (32%)",
        "  Credits       1,361.2",
        "  Tokens in     17,761,965",
        "    Cached      17,343,728   97.6%  ███████████████████▌",
        "    New            418,237    2.4%  ▌",
        "  Tokens out        62,391",
        "  Skills        beta ×2, alpha",
    ] {
        assert!(
            wide.lines().any(|line| line.trim_end() == row),
            "{row:?} in:\n{wide}"
        );
    }
    let narrow = page(&events, 50);
    assert!(
        narrow.contains("97.6%") && !narrow.contains('█'),
        "{narrow}"
    );
    assert!(!page(&events, 32).contains("97.6%"));

    events.pop();
    events.push(message(
        "u",
        4010,
        r#""interactionId":"i","content":"Still going.","toolRequests":[{"toolCallId":"a"}]"#,
    ));
    let open = page(&events, 120);
    assert_eq!(
        line_with(&open, "Time"),
        "Time at least 1h 06m 50s elapsed · 21m 19s model"
    );
}

#[test]
fn usage_marks_what_the_log_does_not_say() {
    let rows = |usage: &str| {
        let record = format!(r#""usage":{{"accounting":{{"usageId":"u"}},"model":"m"{usage}}}"#);
        let dir = TempDir::new();
        let events = [
            event("user.message", 0, r#""content":"Go""#).replace("2026-01-01T", "unknown "),
            event("assistant.turn_start", 1, ""),
            event("session.usage_record", 2, &record),
        ];
        let path = dir.session("log", &events);
        let mut script = Script::new((60, 120), &[Key::Enter, Key::Char('b'), Key::Char('q')]);
        script.browse(&path);
        let page = script.frames[1].split("USAGE").nth(1).unwrap().to_string();
        ["Tokens in", "  Cached  ", "  New  "]
            .map(|label| line_with(&page, label))
            .into_iter()
            .chain([line_with(&page, "Time  ")])
            .collect::<Vec<_>>()
    };
    let unknown = rows("");
    assert_eq!(unknown[..3], ["Tokens in ?", "Cached ?", "New ?"]);
    assert_eq!(unknown[3], "Time ? elapsed · ? model");
    assert_eq!(
        rows(r#","inputTokens":1200"#)[..3],
        ["Tokens in 1,200", "Cached ?", "New ?"]
    );
    assert_eq!(
        rows(r#","inputTokens":0,"cacheReadTokens":0"#)[..3],
        ["Tokens in 0", "Cached 0", "New 0"]
    );
    assert_eq!(
        rows(r#","inputTokens":5,"cacheReadTokens":1200"#)[..3],
        ["Tokens in 5", "Cached 1,200", "New ?"]
    );
}

#[test]
fn ending_separates_interrupted_unmarked_and_missing_answers() {
    let start = || {
        vec![
            event("user.message", 0, r#""interactionId":"i","content":"Go""#),
            event("assistant.turn_start", 1, r#""interactionId":"i""#),
        ]
    };
    let with = |events: [String; 2]| ending(&[start(), events.to_vec()].concat());
    let said = |text: &str| request("one", 2) + &message("one", 3, text);

    let page = with([
        said(r#""content":"Looking.""#),
        event("abort", 5, r#""reason":"user_initiated""#),
    ]);
    assert!(
        page.contains("× Interrupted after 1 request and 5.0s"),
        "{page}"
    );
    assert!(line_with(&page, "Last step").contains("Looking."));

    let page = with([said(r#""content":"All done.""#), String::new()]);
    assert!(page.contains("Last message after 1 request, not marked as a final answer"));

    let result = r#""success":true,"result":{"content":"ok"}"#;
    let marked = call("a", 3, "task_complete", r#""summary":"Done""#, result);
    let page = with([request("one", 2), marked]);
    assert!(page.contains("marked the task complete"), "{page}");

    let asked = r#""content":"Running.","toolRequests":[{"toolCallId":"a","name":"bash"}]"#;
    let page = with([said(asked), String::new()]);
    assert!(page.contains("? No final answer recorded. The session may still be running."));
}

#[test]
fn a_call_after_the_last_message_means_it_was_not_the_ending() {
    let result = r#""success":true,"result":{"content":"ok"}"#;
    let list = |id, second| {
        let args = r#""command":"ls""#;
        call(id, second, "bash", args, result)
    };
    let mut events = vec![
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
        list("a", 2),
        message("one", 4, r#""content":"Looking.""#),
    ];
    assert!(ending(&events).contains("Last message"));
    // This call joins the step of the first one, before the message.
    events.push(list("b", 5));
    assert!(ending(&events).contains("? No final answer recorded"));
}

#[test]
fn a_subagent_answers_its_own_prompt_but_not_its_parents() {
    let sub = |second, rest: &str| {
        let data = format!(r#""interactionId":"i","parentToolCallId":"t",{rest}"#);
        event("assistant.message", second, &data)
    };
    let final_sub = || sub(5, r#""phase":"final_answer","content":"Sub says.""#);
    let answer = |second| {
        let data = r#""interactionId":"i","phase":"final_answer","content":"Real answer.""#;
        message("m", second, data)
    };
    let log = |parent: &str, rest: &[String]| {
        let prompt = format!(r#""content":"Go","interactionId":"i"{parent}"#);
        let start = [
            event("user.message", 0, &prompt),
            event("assistant.turn_start", 1, r#""interactionId":"i""#),
        ];
        ending(&[&start, rest].concat())
    };

    let page = log("", &[final_sub()]);
    assert!(page.contains("? No final answer recorded"), "{page}");
    let page = log("", &[sub(5, r#""content":"Sub says.""#)]);
    assert!(page.contains("? No final answer recorded"), "{page}");
    for events in [[final_sub(), answer(40)], [answer(40), final_sub()]] {
        let page = log("", &events);
        assert!(
            line_with(&page, "Final answer").ends_with("40.0s"),
            "{page}"
        );
        assert_eq!(line_with(&page, "Answer "), "Answer Real answer.");
    }

    let sub_marks = event(
        "tool.execution_start",
        3,
        r#""interactionId":"i","parentToolCallId":"t","toolName":"task_complete","toolCallId":"c","arguments":{}"#,
    ) + &event(
        "tool.execution_complete",
        4,
        r#""toolCallId":"c","success":true"#,
    );
    let page = log("", std::slice::from_ref(&sub_marks));
    assert!(page.contains("? No final answer recorded"), "{page}");

    let own = r#","parentToolCallId":"t""#;
    let page = log(own, &[sub_marks]);
    assert!(page.contains("marked the task complete"), "{page}");
    let page = log(own, &[final_sub()]);
    assert!(line_with(&page, "Final answer").ends_with("5.0s"), "{page}");
    assert_eq!(line_with(&page, "Answer "), "Answer Sub says.");
    let page = log(own, &[sub(5, r#""content":"Sub says.""#)]);
    assert!(page.contains("Last message"), "{page}");
}

#[test]
fn strip_sizes_blocks_by_tokens_and_follows_the_selected_request() {
    use crate::strip::strip;
    let mut events = vec![
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
    ];
    for n in 1..=60 {
        let tokens = if n == 1 { 9000 } else { 100 };
        let ask =
            format!(r#""content":"Hm","toolRequests":[{{"toolCallId":"{n}","name":"bash"}}]"#);
        events.push(request(&n.to_string(), n) + &message(&n.to_string(), n, &ask));
        events.push(call(
            &n.to_string(),
            n,
            "bash",
            r#""command":"ls""#,
            &format!(
                r#""success":{},"result":{{"content":"x"}},"toolTelemetry":{{"metrics":{{"result_token_count":{tokens}}}}}"#,
                n != 1
            ),
        ));
    }
    let inputs = parse(&events);
    let lines = |current| strip(&inputs[0], current, 100).unwrap();
    let first = lines(None);
    let results = first[4].0.split_whitespace().nth(2).unwrap();
    assert!(results.chars().count() > 2, "{results}");
    assert!(first[3].0.contains('!'));
    assert!(first[5].0.ends_with('›'));
    assert!(!first[5].0.contains("60"));

    let last = lines(Some(59));
    assert!(last[5].0.starts_with("more ‹") && last[5].0.contains("60"));
    for (line, _) in first.iter().chain(&last) {
        assert!(crate::text::cell_width(line) <= 100);
    }
    assert!(strip(&inputs[0], None, 40).is_none());
}

#[test]
fn strip_keeps_every_child_under_its_own_tool_calls() {
    use crate::strip::strip;
    let mut events = vec![
        event("user.message", 0, r#""content":"Go""#),
        event("assistant.turn_start", 1, ""),
    ];
    for n in 1..=60 {
        let step = n.to_string();
        let ids: Vec<String> = (0..3).map(|i| format!("{n}-{i}")).collect();
        let asks: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"toolCallId":"{id}","name":"bash"}}"#))
            .collect();
        let ask = format!(r#""content":"Hm","toolRequests":[{}]"#, asks.join(","));
        events.push(request(&step, n) + &message(&step, n, &ask));
        for (i, id) in ids.iter().enumerate() {
            let command = match n {
                1 | 60 => r#""command":"copilot --name check -p review""#,
                _ => r#""command":"ls""#,
            };
            let child = format!("{n:08}-1111-2222-3333-{i:012}");
            let result = format!(
                r#""success":true,"result":{{"content":"Resume  copilot --resume={child}\n<shellId: 7 completed with exit code 0>"}}"#
            );
            events.push(call(id, n, "bash", command, &result));
        }
    }
    let inputs = parse(&events);
    for current in [0, 59] {
        let lines = strip(&inputs[0], Some(current), 100).unwrap();
        let (calls, children) = (&lines[3].0, &lines[4].0);
        assert_eq!(children.matches('◆').count(), 3, "{children}");
        for (call, child) in calls.chars().zip(children.chars()) {
            assert!(child != '◆' || call == '▄', "{calls}\n{children}");
        }
    }
}

/// The same event, sent by a subagent.
fn by_agent(event: String) -> String {
    event.replacen('{', r#"{"agentId":"a1","#, 1)
}

#[test]
fn subagents_nest_under_the_input_that_messaged_them_and_keep_their_usage() {
    let record = |id: &str, second, input: u64| {
        let data = format!(
            r#""usage":{{"accounting":{{"usageId":"{id}"}},"model":"m","inputTokens":{input},"outputTokens":1}}"#
        );
        event("session.usage_record", second, &data)
    };
    // Each input has its own ID, which it shares with the subagents that it messages.
    let shared = |second: usize| format!(r#""interactionId":"i{}""#, second / 20);
    let user = |second, text: &str| {
        event(
            "user.message",
            second,
            &format!(r#""content":"{text}",{}"#, shared(second)),
        )
    };
    let turn = |second| event("assistant.turn_start", second, &shared(second));
    let reply = |id: &str, second| {
        message(
            id,
            second,
            &format!(r#"{},"content":"Hm.""#, shared(second)),
        )
    };
    let args = r#""name":"checker","prompt":"Check it""#;
    let follow_up = r#""agent_id":"checker","message":"Check again""#;
    let inputs = parse(&[
        user(0, "Build it"),
        turn(1),
        call("t", 2, "task", args, r#""success":true"#),
        by_agent(event(
            "subagent.started",
            3,
            r#""toolCallId":"t","agentDisplayName":"General""#,
        )),
        by_agent(user(4, "Check it")),
        by_agent(turn(5)),
        // The subagent and its parent answer at the same time, under the same ID.
        record("parent", 6, 10),
        by_agent(record("child", 7, 200)),
        by_agent(reply("child", 8)),
        reply("parent", 9),
        user(20, "Now fix it"),
        turn(21),
        call("w", 22, "write_agent", follow_up, r#""success":true"#),
        by_agent(user(23, "Check again")),
        by_agent(turn(24)),
        by_agent(record("child2", 25, 3000)),
        by_agent(reply("child2", 26)),
        record("parent2", 27, 40000),
        reply("parent2", 28),
    ]);
    let tokens = |input: &Input| {
        input
            .steps
            .usage()
            .filter_map(|usage| usage.input)
            .sum::<u64>()
    };
    let rows: Vec<_> = inputs
        .iter()
        .map(|input| {
            let children: Vec<_> = input
                .children
                .iter()
                .filter_map(|child| child.input)
                .collect();
            (input.title(), tokens(input), input.nested, children)
        })
        .collect();
    let expected = [
        ("Build it", 10, false, vec![1]),
        ("checker: Check it", 200, true, vec![]),
        ("Now fix it", 40000, false, vec![3]),
        ("checker: Check again", 3000, true, vec![]),
    ];
    let expected = expected
        .map(|(title, tokens, nested, children)| (title.to_string(), tokens, nested, children));
    assert_eq!(rows, expected);
}

#[test]
fn usage_recorded_before_its_turn_is_known_is_claimed_by_the_message() {
    let usage =
        r#""usage":{"accounting":{"usageId":"u"},"model":"m","inputTokens":7,"outputTokens":1}"#;
    let mut log = vec![
        event("user.message", 0, r#""content":"Go","interactionId":"i""#),
        event("assistant.turn_start", 1, r#""interactionId":"i""#),
        event("user.message", 2, r#""content":"Wait","interactionId":"j""#),
        event("session.usage_record", 3, usage),
    ];
    let requests = |log: &[String]| {
        let dir = TempDir::new();
        let snapshot = read_snapshot(&dir.session("log", log), &mut Starts::default()).unwrap();
        let counts: Vec<_> = snapshot
            .inputs
            .iter()
            .map(|input| input.requests())
            .collect();
        (counts, snapshot.unassigned)
    };
    assert_eq!(requests(&log), (vec![0, 0], 1));
    log.push(message("u", 4, r#""interactionId":"i","content":"Done.""#));
    assert_eq!(requests(&log), (vec![1, 0], 0));
}

#[test]
fn a_loaded_skill_is_not_an_input_and_later_requests_still_count() {
    let usage = |id: &str| {
        format!(r#""usage":{{"accounting":{{"usageId":"{id}"}},"model":"m","inputTokens":7}}"#)
    };
    let skill = r#""interactionId":"i","source":"skill-tidy","content":"<skill-context>Tidy up.""#;
    let dir = TempDir::new();
    let log = dir.session(
        "log",
        &[
            event("user.message", 0, r#""interactionId":"i","content":"Go""#),
            event("assistant.turn_start", 1, r#""interactionId":"i""#),
            message("a", 2, r#""interactionId":"i","content":"Loading.""#),
            event("session.usage_record", 3, &usage("a")),
            event("user.message", 4, skill),
            event("assistant.turn_start", 5, r#""interactionId":"i""#),
            message("b", 6, r#""interactionId":"i","content":"Done.""#),
            event("session.usage_record", 7, &usage("b")),
        ],
    );
    let snapshot = read_snapshot(&log, &mut Starts::default()).unwrap();
    let inputs = snapshot.inputs.iter();
    let rows: Vec<_> = inputs.map(|i| (i.text.as_str(), i.requests())).collect();
    assert_eq!(rows, [("Go", 2)]);
    assert_eq!(snapshot.unassigned, 0);
}

#[test]
fn a_redirected_reviewer_is_linked_by_its_time_and_prompt() {
    const OTHER: &str = "87654321-1111-2222-3333-444444444444";
    let launch = r#"cd repo\nROOT=\"$(cd \"$X\" && pwd -P)\"\ncopilot -p \"Load the review skill and review PR #$PR against main\" > \"$ROOT/log\" 2>&1\necho done"#;
    let prompt = "Load the review skill and review PR #9 against main";
    let linked = |sessions: &[(&str, usize, &str)]| {
        let dir = TempDir::new();
        let log = dir.session(
            "parent",
            &[
                event("user.message", 0, r#""content":"Ship it""#),
                event("assistant.turn_start", 1, ""),
                call(
                    "a",
                    10,
                    "bash",
                    &format!(r#""command":"{launch}""#),
                    r#""result":{"content":"done"}"#,
                ),
            ],
        );
        for (id, second, prompt) in sessions {
            dir.session(
                id,
                &[
                    event("session.start", *second, &format!(r#""sessionId":"{id}""#)),
                    event("user.message", *second, &format!(r#""content":"{prompt}""#)),
                ],
            );
        }
        let snapshot = read_snapshot(&log, &mut Starts::default()).unwrap();
        let children = snapshot.inputs[0].children.iter();
        children
            .map(|child| child.session.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        linked(&[(CHILD, 13, prompt), (OTHER, 13, "Something else")]),
        [CHILD]
    );
    assert!(linked(&[(CHILD, 13, prompt), (OTHER, 14, prompt)]).is_empty());
    assert!(linked(&[(CHILD, 9, prompt)]).is_empty());
    assert!(linked(&[(CHILD, 60, prompt)]).is_empty());
}

#[test]
fn temporary_working_folders_are_marked() {
    let cases = [
        ("/private/tmp/demo/r", "temp: r"),
        ("/tmp/r", "temp: r"),
        ("/private/var/folders/ab/cd/T/tmp.X1", "temp: tmp.X1"),
        ("/private/tmp", "tmp"),
        ("/home/me/tmp/r", "r"),
        ("/tmpfiles/r", "r"),
        ("", "[unknown project]"),
    ];
    for (cwd, label) in cases {
        assert_eq!(crate::picker::folder_label(cwd), label, "{cwd}");
    }
}

fn compaction(second: usize) -> String {
    event(
        "session.compaction_complete",
        second,
        r#""success":true,"trigger":"auto","preCompactionTokens":218000,"postCompactionTokens":60000,"preCompactionMessagesLength":76,"summaryContent":"<overview>\nParser half done.\n</overview>","compactionTokensUsed":{"model":"m","inputTokens":200000,"outputTokens":4000,"cacheReadTokens":150000,"copilotUsage":{"totalNanoAiu":11100000000}}"#,
    )
}

#[test]
fn a_compaction_expands_to_its_summary_and_is_counted_apart() {
    use Key::*;
    let dir = TempDir::new();
    let mut log = timeline_log().to_vec();
    let before = parse(&log);
    log.insert(8, compaction(9));
    let after = parse(&log);
    let totals =
        |inputs: &[Rc<Input>]| (inputs[0].requests(), crate::table::table_values(&inputs[0]));
    assert_eq!(totals(&after), totals(&before));

    let path = dir.session("log", &log);
    let keys = [Enter, Tab, Tab, Right, Char('q'), Char('q')];
    let mut script = Script::new((60, 150), &keys);
    script.browse(&path);
    log.insert(1, compaction(0));
    log.insert(9, compaction(9));
    let early = dir.session("early", &log);
    let mut second = Script::new((60, 150), &[Enter, Char('q'), Char('q')]);
    second.browse(&early);
    let place = "3 times, before any request and after request 1 · ";
    assert!(second.frames[1].contains(place), "{}", second.frames[1]);

    let list = &script.frames[0];
    assert!(
        list.contains("≈ Go") && list.contains("≈ Compacted once"),
        "{list}"
    );
    let page = &script.frames[1];
    let cost = "once, after request 1 · 11.1 credits more · 200,000 tokens in, 4,000 out";
    assert!(page.contains(cost), "{page}");
    let numbers = page.lines().find(|line| line.trim().starts_with("1 "));
    let numbers: Vec<&str> = numbers.unwrap().split_whitespace().collect();
    assert_eq!(numbers, ["1", "≈", "2"], "{page}");
    let row = line_with(page, "≈ Compacted 218,000");
    assert!(
        row.contains("▸ ≈ Compacted 218,000 → 60,000 tokens"),
        "{row}"
    );
    assert!(row.contains("200k 75% 50.0k 4.0k 11.1"), "{row}");
    assert!(!page.contains("Parser half done."));
    let open = &script.frames[4];
    assert!(
        open.contains("Parser half done.") && open.contains("76 messages before"),
        "{open}"
    );
}

#[test]
fn compaction_marks_line_up_and_leave_out_failures() {
    let dir = TempDir::new();
    let failed = event(
        "session.compaction_complete",
        6,
        r#""success":false,"error":"Compaction Cancelled""#,
    );
    let log = [
        event("user.message", 0, r#""content":"First""#),
        compaction(1),
        compaction(2),
        event("user.message", 3, r#""content":"Second""#),
        compaction(4),
        event("user.message", 5, r#""content":"Third""#),
        failed,
    ];
    let path = dir.session("log", &log);
    let keys = [Key::Char('G'), Key::Enter, Key::Char('q'), Key::Char('q')];
    let mut script = Script::new((30, 150), &keys);
    script.browse(&path);
    let list = &script.frames[0];
    assert!(
        list.contains("≈2 First") && list.contains("≈  Second"),
        "{list}"
    );
    let column = |text: &str| {
        let line = list.lines().find(|line| line.contains(text)).unwrap();
        line[..line.find(text).unwrap()].chars().count()
    };
    for text in ["Second", "Third"] {
        assert_eq!(column(text), column("Input"), "{list}");
    }
    assert!(!script.frames[1].contains("Compacted"));
    let page = &script.frames[2];
    assert!(
        page.contains("≈ Compaction failed: Compaction Cancelled"),
        "{page}"
    );
}

#[test]
fn a_compaction_belongs_to_the_agent_whose_conversation_it_was() {
    let dir = TempDir::new();
    let path = linked_sessions(&dir);
    append(&dir.0.join(CHILD).join("events.jsonl"), &compaction(6));
    let mut script = Script::new((40, 150), &[Key::Right, Key::Char('q')]);
    script.browse(&path);
    assert!(!script.frames[0].contains('≈'));
    let list = &script.frames[1];
    assert!(list.contains("≈ check"), "{list}");
}

#[test]
fn a_compaction_follows_the_work_when_a_new_input_arrives_meanwhile() {
    let user = |second, id: &str| {
        let data = format!(r#""content":"Go","interactionId":"i","messageId":"{id}""#);
        event("user.message", second, &data)
    };
    let turn = |second| event("assistant.turn_start", second, r#""interactionId":"i""#);
    let reply = |id: &str, second, origin: &str| {
        let data =
            format!(r#""content":"Hm.","interactionId":"i","originatingMessageId":"{origin}""#);
        message(id, second, &data)
    };
    let inputs = parse(&[
        user(0, "first"),
        turn(1),
        reply("one", 2, "first"),
        user(3, "second"),
        turn(4),
        compaction(5),
        reply("two", 6, "first"),
        turn(7),
        reply("three", 8, "second"),
        compaction(9),
        compaction(10),
    ]);
    let counts: Vec<_> = inputs
        .iter()
        .map(|input| input.steps.compactions().count())
        .collect();
    assert_eq!(counts, [1, 2]);
}

/// The output of `copilot-sessions export <log> <args>`, read back from its text.
fn exported(log: &Path, args: &str) -> Value {
    try_export(log, args).unwrap_or_else(|err| panic!("{args}: {err}"))
}

fn try_export(log: &Path, args: &str) -> Result<Value, String> {
    let args = args.split_whitespace().map(Into::into);
    let options = export::parse_options([log.into()].into_iter().chain(args))?.unwrap();
    let value = export::export(&options).map_err(|err| err.to_string())?;
    Ok(json::parse(value.to_json(0).as_bytes()).unwrap())
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap_or_default()
}

#[test]
fn export_drills_from_an_input_to_a_call() {
    let dir = TempDir::new();
    let log = dir.session("log", &timeline_log());

    let overview = exported(&log, "");
    let input = &rows(&overview["inputs"])[0];
    assert_eq!(input["input"].as_str(), Some("1"));
    assert_eq!(input["ending"].as_str(), Some("answered"));
    assert_eq!(input["requests"].as_u64(), Some(2));
    assert_eq!(input["input_tokens"].as_u64(), Some(2000));
    assert_eq!(input["credits"], Value::Int(5));

    let input = exported(&log, "--input 1");
    assert_eq!(rows(&input["files_edited"]).len(), 2);
    let first = &rows(&input["steps"])[0];
    assert_eq!(first["request"].as_u64(), Some(1));
    assert_eq!(
        first["message"].as_str(),
        Some("I will **fix** the parser.")
    );
    let call_line = first["calls"].as_array().unwrap()[0]["line"]
        .as_u64()
        .unwrap();

    let request = exported(&log, "--input 1 --request 1");
    let calls = rows(&request["calls"]);
    assert_eq!(
        calls[0]["arguments"]["command"].as_str(),
        Some("cd /work && make check")
    );
    assert!(calls[0]["result"].as_str().unwrap().starts_with("all good"));
    assert!(
        calls[1]["arguments"]
            .as_str()
            .unwrap()
            .starts_with("*** Begin Patch")
    );

    // Either end of a call gives the whole call, and where it happened.
    for line in [call_line, call_line + 1] {
        let call = exported(&log, &format!("--line {line}"));
        assert_eq!(call["input"].as_str(), Some("1"));
        assert_eq!(call["request"].as_u64(), Some(1));
        assert_eq!(call["arguments"], calls[0]["arguments"]);
    }

    for line in [call_line, call_line + 1] {
        let only = exported(&log, &format!("--input 1 --lines {line} {line}"));
        assert_eq!(rows(&only["steps"]).len(), 1);
    }
    let none = exported(&log, "--available");
    assert_eq!(none["tool_snapshots"].as_array(), Some(&[][..]));
}

#[test]
fn export_lists_messages_milestones_and_calls_in_log_order() {
    let dir = TempDir::new();
    let log = dir.session(
        "log",
        &[
            event("session.start", 0, r#""selectedModel":"m1""#),
            event("user.message", 1, r#""content":"Go""#),
            event("assistant.turn_start", 2, ""),
            call("a", 3, "bash", r#""command":"ls""#, r#""success":true"#),
            message("", 5, r#""content":"Done""#),
            event("session.model_change", 6, r#""newModel":"m2""#),
        ],
    );
    let listed = |view: &str| -> Vec<(u64, String)> {
        let export = exported(&log, view);
        let row = |row: &Value| {
            let kind = row["type"].as_str().unwrap();
            (row["line"].as_u64().unwrap(), kind.to_string())
        };
        rows(&export["rows"]).iter().map(row).collect()
    };
    let expected = |rows: &[(u64, &str)]| -> Vec<(u64, String)> {
        rows.iter()
            .map(|(n, kind)| (*n, kind.to_string()))
            .collect()
    };
    let timeline = [
        (1, "session.start"),
        (2, "user.message"),
        (6, "assistant.message"),
        (7, "session.model_change"),
    ];
    assert_eq!(listed("--timeline"), expected(&timeline));
    assert_eq!(listed("--timeline --lines 2 6"), expected(&timeline[1..3]));
    let calls: Vec<_> = listed("--activity")
        .into_iter()
        .filter(|(_, kind)| kind.starts_with("tool."))
        .collect();
    let both = [(4, "tool.execution_start"), (5, "tool.execution_complete")];
    assert_eq!(calls, expected(&both));

    let overview = exported(&log, "");
    let milestones = rows(&overview["milestones"]);
    assert_eq!(milestones[0]["selectedModel"].as_str(), Some("m1"));
    assert_eq!(milestones[1]["newModel"].as_str(), Some("m2"));
}

#[test]
fn export_numbers_subagents_and_child_sessions_under_their_input() {
    let dir = TempDir::new();
    let shared = r#""interactionId":"i""#;
    let log = dir.session(
        "log",
        &[
            event("user.message", 0, &format!(r#""content":"Hello",{shared}"#)),
            event(
                "user.message",
                9,
                r#""content":"Build it","interactionId":"j""#,
            ),
            event("assistant.turn_start", 10, r#""interactionId":"j""#),
            call(
                "t",
                11,
                "task",
                r#""name":"checker","prompt":"Check it""#,
                r#""success":true"#,
            ),
            by_agent(event("subagent.started", 12, r#""toolCallId":"t""#)),
            by_agent(event(
                "user.message",
                13,
                r#""content":"Check it","interactionId":"j""#,
            )),
            by_agent(event("assistant.turn_start", 14, r#""interactionId":"j""#)),
            by_agent(message("", 15, r#""content":"Checking now.""#)),
        ],
    );
    let child = |log: &Path| rows(&exported(log, "--input 2")["children"])[0].clone();
    // A progress note is not a conclusion.
    let working = child(&log);
    assert_eq!(working["last_message"].as_str(), Some("Checking now."));
    assert_eq!(working["conclusion"], Value::Null);

    let answer = r#""content":"All checks passed.","phase":"final_answer""#;
    let mut text = fs::read_to_string(&log).unwrap();
    text += &by_agent(message("", 16, answer));
    fs::write(&log, text).unwrap();
    let child = child(&log);
    assert_eq!(child["last_message"], Value::Null);
    assert_eq!(child["conclusion"].as_str(), Some("All checks passed."));
    let line = child["conclusion_line"].as_u64().unwrap();
    let reply = exported(&log, &format!("--line {line}"));
    assert_eq!(reply["text"].as_str(), Some("All checks passed."));

    let overview = exported(&log, "");
    let inputs = rows(&overview["inputs"]);
    assert_eq!(inputs.len(), 2);
    assert_eq!(
        rows(&inputs[1]["children"])[0]["input"].as_str(),
        Some("2.1")
    );
    let child = exported(&log, "--input 2.1");
    assert_eq!(child["text"].as_str(), Some("Check it"));

    let parent = linked_sessions(&dir);
    let input = exported(&parent, "--input 1");
    let child = &rows(&input["children"])[0];
    assert_eq!(child["session"].as_str(), Some(CHILD));
    let conclusion = child["conclusion"].as_str().unwrap();
    assert!(conclusion.ends_with("Final detail."), "{conclusion}");
    let error = try_export(&parent, "--input 1.1").unwrap_err();
    assert!(
        error.contains("another session") && error.contains(CHILD),
        "{error}"
    );
}

#[test]
fn export_says_how_much_text_it_left_out_and_full_restores_it() {
    let dir = TempDir::new();
    let output = format!("first{}last", "é".repeat(3_000));
    let log = dir.session(
        "log",
        &[
            event("user.message", 0, r#""content":"Go""#),
            event("assistant.turn_start", 1, ""),
            request("one", 2),
            message(
                "one",
                3,
                r#""content":"","toolRequests":[{"toolCallId":"a"}]"#,
            ),
            call(
                "a",
                2,
                "bash",
                &format!(r#""description":"{}","command":"make""#, "d".repeat(400)),
                &format!(r#""success":true,"result":{{"content":"{output}"}}"#),
            ),
        ],
    );
    let calls = |args: &str| rows(&exported(&log, args)["calls"])[0].clone();
    let short = calls("--input 1 --request 1");
    let text = short["result"].as_str().unwrap();
    assert!(
        text.starts_with("first") && text.ends_with("last"),
        "{text}"
    );
    assert_eq!(short["result_omitted_characters"].as_u64(), Some(1_009));

    assert_eq!(short["target_omitted_characters"].as_u64(), Some(100));

    let full = calls("--input 1 --request 1 --full");
    assert_eq!(full["target"].as_str().map(str::len), Some(400));
    assert_eq!(full["result"].as_str(), Some(&*output));
    assert!(full.get("result_omitted_characters").is_none());
}

#[test]
fn export_leaves_out_private_text() {
    let dir = TempDir::new();
    let denied = r#""success":false,"error":{"code":"denied","message":"private detail"}"#;
    let log = dir.session(
        "log",
        &[
            event("user.message", 0, r#""content":"Go""#),
            event("assistant.turn_start", 1, ""),
            request("one", 2),
            message(
                "one",
                3,
                r#""content":"Hi","reasoningText":"private thought","toolRequests":[{"toolCallId":"a","name":"skill"}]"#,
            ),
            call("a", 4, "skill", r#""skill":"review""#, denied),
            event("model.response", 6, r#""text":"private prompt""#),
            event("user.message", 7, r#""content":"<system_reminder>private reminder""#),
            event("user.message", 8, r#""source":"memory","content":"private memory""#),
        ],
    );
    let mut views: Vec<String> = (1..=9)
        .map(|line| format!("--line {line} --full"))
        .collect();
    let others = [
        "",
        "--input 1",
        "--input 1 --request 1",
        "--evidence",
        "--activity",
    ];
    views.extend(others.map(|view| format!("{view} --full")));
    for view in &views {
        let text = exported(&log, view).to_json(0);
        assert!(!text.contains("private"), "{view}: {text}");
    }
    let hidden = exported(&log, "--line 7");
    assert_eq!(rows(&hidden["fields"])[0].as_str(), Some("text"));
    assert_eq!(exported(&log, "--line 5")["denied"].as_bool(), Some(true));
    for line in [8, 9] {
        let added = exported(&log, &format!("--line {line}"));
        assert_eq!(added["added_by_copilot"].as_bool(), Some(true));
    }
}

#[test]
fn export_evidence_covers_unclaimed_calls_open_shells_and_children() {
    let dir = TempDir::new();
    let parent = linked_sessions(&dir);
    let background = |id: &str, second| {
        let result = format!(
            r#""success":true,"result":{{"content":"<command started in background with shellId: {id}>"}}"#
        );
        call(
            &format!("s{id}"),
            second,
            "bash",
            r#""command":"serve""#,
            &result,
        )
    };
    let stop = r#""success":true,"result":{"content":"<command with id: stopped stopped>"}"#;
    let notice = r#""kind":{"type":"shell_completed","shellId":"noticed"},"content":"""#;
    let more = [
        background("open", 10),
        background("stopped", 12),
        background("noticed", 14),
        call("x", 16, "stop_bash", r#""shellId":"stopped""#, stop),
        event("system.notification", 18, notice),
    ];
    append(&parent, &more.concat());
    // A call before the first input belongs to none.
    let text = fs::read_to_string(&parent).unwrap();
    let early = event(
        "tool.execution_start",
        0,
        r#""toolName":"view","toolCallId":"early""#,
    );
    fs::write(&parent, early + &text).unwrap();

    let evidence = exported(&parent, "--evidence");
    let sessions = rows(&evidence["sessions"]);
    let found: Vec<_> = sessions
        .iter()
        .flat_map(|session| rows(&session["observations"]))
        .map(|row| (row["status"].as_str().unwrap(), row["shell"].as_str()))
        .collect();
    let expected = [
        ("no_completion", None),
        ("background_no_completion", Some("open")),
        ("no_completion", None),
    ];
    assert_eq!(found, expected);
    assert_eq!(rows(&evidence["links"])[0]["child"].as_str(), Some(CHILD));

    fs::remove_dir_all(dir.0.join(CHILD)).unwrap();
    let evidence = exported(&parent, "--evidence");
    let gaps = rows(&evidence["coverage"]);
    let missing = |gap: &Value| gap["issue"].as_str().unwrap().contains("log is missing");
    assert!(gaps.iter().any(missing));
}

#[test]
fn export_escapes_control_characters() {
    let dir = TempDir::new();
    let text = r#"a\u001b[2J\u202e\u0085\nb\\\""#;
    let data = format!(r#""content":"{text}""#);
    let log = dir.session("log", &[event("user.message", 0, &data)]);
    let options = export::parse_options([log.into(), "--line".into(), "1".into()].into_iter());
    let value = export::export(&options.unwrap().unwrap()).unwrap();
    let written = value.to_json(0);
    let raw = |c: char| c.is_control() && c != '\n' || c == '\u{202e}';
    assert!(!written.contains(raw), "{written:?}");
    assert_eq!(json::parse(written.as_bytes()).unwrap(), value);
}

#[test]
fn export_explains_bad_arguments() {
    let dir = TempDir::new();
    let log = dir.session("log", &timeline_log());
    for (args, expected) in [
        ("--input 2", "no input 2; the session has 1"),
        ("--input 1 --request 3", "no request 3; input 1 has 2"),
        ("--line 99", "no line 99; the log has 11"),
        ("--request 1", "--request needs --input"),
        ("--timeline --evidence", "choose only one view"),
        ("--lines 1 2", "--lines needs --input, --timeline"),
        ("--timeline --lines 3 2", "--lines needs the first line"),
        ("--line 0", "--line needs a number from 1, not 0"),
        ("--input", "--input needs a number"),
        ("--nope", "unrecognized arguments: --nope"),
    ] {
        let error = try_export(&log, args).unwrap_err();
        assert!(error.contains(expected), "{args}: {error}");
    }
}
