# Copilot Session Viewer

**Left Copilot CLI working on its own? See what it actually did, whether the work was checked, and what it cost.**

Browse your local GitHub Copilot CLI sessions in the terminal: inputs, child sessions, tool calls, tokens, elapsed time
and warnings. It is read-only. It never runs logged commands, changes logs or sends data anywhere. Logs can contain sensitive text.

**Pick up any past session, including the child sessions it started:**

![Session list with an expanded parent and its two child sessions](docs/images/session-list.png)

**Confirm that reviews really ran, on which model and for how long, and spot problems such as denied permissions or
missing skills:**

![Inputs in one session, with child reviews, a warning, token counts and elapsed times](docs/images/session.png)

**Come back to a long run and see how it ended, what changed, and whether the tests ran after the last edit:**

![How one input ended: the answer, the files edited, and tests that ran before the last edit](docs/images/ending.png)

**Follow each step the model took, and see where the time, tokens and credits went:**

![What the model did for one input: a coloured strip of its thinking, messages, tool calls and results, then each request with its tokens, credits and times](docs/images/timeline.png)

It runs on macOS and 64-bit Linux (ARM and Intel/AMD), and has been tested on both.

## Install and run

```sh
brew install chassweeting/tap/copilot-session-viewer

# Choose from the sessions in ~/.copilot/session-state
copilot-sessions

# Open one session directory or log
copilot-sessions /path/to/session-directory
copilot-sessions /path/to/events.jsonl
```

### Build from source

This needs Rust 1.93 or later. It uses only the Rust standard library, so there are no crates to download.

```sh
cargo build --release
./target/release/copilot-sessions
```

To install that build on your `PATH`, run `cargo install --path .`.

### Try the demo

The screenshots use the made-up sessions in `demo/`. To browse them instead of your own, run this from a clone of the repo:

```sh
HOME="$PWD/demo" copilot-sessions
```

`Last updated` shows when you cloned the repo, because it comes from the files' modification times.

## Controls

| Key | Session picker | Session or detail view |
|---|---|---|
| `↑` / `↓` or `j` / `k` | Move | Move; in details, to the previous or next request, tool call or section |
| `PgUp` / `PgDn` | Move a page | Move a page in details |
| `Enter` | Open session | Open input details or a child session; expand or collapse a row or section |
| `→` / `←` | `→` expands a parent, then opens it; `←` collapses it | The same for inputs with children; otherwise go deeper or back |
| `/` | Filter by ID, title or first request | Filter inputs by text, model or skill |
| `t` `d` `r` `c` `o` | | Sort by tokens, duration, requests, tool calls or original order |
| `Shift+↑` / `Shift+↓` | Move 10 rows | Move 10 rows; in details, to the previous or next section |
| `g` / `G` | First or last row | First or last row, except in details |
| `[` / `]` | | Previous or next section in details |
| `Tab` / `Shift+Tab` | | Next or previous action in details |
| `b` | | Back from details |
| `q` / `Esc` | Quit | Back, then leave the session |

The `/` filter applies as you type, and the arrow keys still move through the matches. `Enter` keeps the filter and returns
to the list; `Esc` cancels, restoring the previous filter and selection. Pressing `/` again edits the current filter;
delete all its text to clear it.

In details, `↑` / `↓` scroll by up to half a page when the text before the next item is too long to show at once.

Views refresh every two seconds.

## Reading the views

| Icon | Meaning |
|---|---|
| `▸` / `▾` | Has linked child sessions, collapsed or expanded |
| `!` | Outstanding tool warning, or unreadable metadata in the picker. A matching successful retry or recheck clears a tool warning |
| `?` | No recorded completion, an unreadable child log or an unknown metric |
| `✓` | Completed tool call |

`Elapsed` is in seconds, measured from the input. For a child session, it runs from start to shutdown.

| Example | Meaning |
|---|---|
| `346.3s` | Time to the first linked final answer |
| `130.0s ×` | Time to a recorded interruption |
| `≥ 200.0s` | Time to the last linked activity; the ending is unknown |
| `-` | No usable timestamps |

- **Requests** counts the usage records linked to an input.
- **In** counts all input tokens, including those read from the cache.
- **Tools** counts calls started, not calls that succeeded.
- **Child metrics** stay on the child's row and are never added to the parent's.
- **Child sessions** are linked when a session runs `copilot -p …` and the log shows the child's session ID. More commands
  may follow the prompt if the output has exactly one child session ID. Other ways of starting a session are not guessed.

### Your input

An input of more than 10 lines is cut to its first 6. Press `Enter` or `→` on **Your input** to read the rest, and `←` to
collapse it again.

### How it ended

An input's page says whether it got a final answer, was marked complete by the model, was interrupted, or stopped
without any of these. Some models never mark their final answer, so the page then shows the last message and says so.
Below that is what the log shows about the result:

- **Edited** lists files changed with the editing tools. Changes made by shell commands aren't detected.
- **Tests**, **Types**, **Lint**, **Formatting**, **Build** and **Other checks** show the last run of each kind of check,
  recognised from the command. `passed` and `failed` appear only when the exit code shows how that check went. The result
  is `unclear` for commands such as `cargo test | tail`, where the exit code is from `tail`, and for
  `cd app && cargo test` when the `cd` fails.
- **Files were edited afterwards** means that the check ran before the last edit, so it may not cover the final version.
- **Next input** is often the best clue to whether the answer was right.

None of this proves that an answer is correct.

### Usage

This adds up the whole input. **Cached** and **New** split the input tokens into those read from the cache and the rest.
The percentage beside the model time is its share of the elapsed time. `×2` after a skill means that it was loaded twice.
A child session shows the same figures under **Session details**.

### Child sessions

If an input started other sessions, they are listed below its usage with their own figures. Press `Enter` or `→` on one to
open its page, and `←` to come back. In the timeline, a cyan `↳ started` line marks the request that started each one.

### What the model did

Open an input or child session to see each request the model made, in order. A row quotes what the model wrote, then
lists the tools it called. Expand a row to read the whole message, then a tool call to see its command and result. Long
commands and results are cut to their first and last ten lines, and very long lines are shortened.

The coloured strip shows the order of the work: your input, then the model's thinking and messages, its tool calls and
their results. It stays at the top as you scroll if the terminal has at least 30 rows, and highlights the number of the
selected request. Wider blocks mean more tokens, not more time, so a long wait takes no extra room. Widths are square
roots, to keep small steps visible. Thinking and tool result sizes come from the log where it records them; the others are
estimated from the length of the text. A `◆` in the **Child** row marks a request whose tool calls started a child session,
one for each child. It is always the same width, because the child's tokens are not part of this session. The tool call
block is widened if needed to fit them.

| Column | Meaning |
|---|---|
| Cached | Input tokens read from the cache, which cost much less |
| New in | The rest of the input |
| Out | Output tokens, including any reasoning |
| Credits | AI credits recorded for the request |
| Model | Time the request took |
| Tools | Time from the first tool call's start to the last one's end |

Each request sends the whole conversation again, so ten short requests in a long session can add up to millions of input
tokens. Narrow terminals drop some columns; expanding a row still shows those figures. Logs from older Copilot CLI
versions may not record usage. Models often don't say why they did something, and most reasoning can't be read from the
log, so the row then shows only what happened.

## Renaming sessions

Copilot often names a session after its first request, so the name can go stale when the work moves on. To change it, run
one of these in that session in Copilot CLI:

- `/rename` generates a name from the conversation.
- `/rename <name>` sets your own.

The picker shows the new name at its next refresh.

## Code

| Files in `src/` | Purpose |
|---|---|
| `event`, `call`, `step`, `shell`, `session` | Read a log and link inputs, model requests, tool calls and child sessions |
| `picker`, `browse`, `detail`, `table`, `search` | The views and their search field |
| `screen`, `tty`, `sys` | Cell buffer, terminal input and output, system calls |
| `json`, `pattern`, `time`, `text`, `unicode` | Small replacements for library features |

`pattern` supports only the regular expression syntax used here and panics on anything else.
`unicode` holds tables generated from Python's `unicodedata`.

Run the tests with `cargo test`.

## Licence

[MIT](LICENSE)
