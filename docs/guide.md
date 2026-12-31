# Guide

You don't need any of this to get started. It's here for when you want to know what a key does or what a figure means.

- [Controls](#controls)
- [Reading the views](#reading-the-views)
- [Renaming sessions](#renaming-sessions)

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
| `▸` / `▾` | Has subagents or child sessions, collapsed or expanded |
| `!` | Outstanding tool warning, or unreadable metadata in the picker. A matching successful retry or recheck clears a tool warning |
| `?` | No recorded completion, an unreadable child log or an unknown metric |
| `✓` | Completed tool call |
| `≈` | The conversation was compacted during this input. `≈2` means twice |

In the session list, `temp:` before a working folder means that it is in the system's temporary folder, such as `/tmp`.
These sessions are often tests that an agent ran.

`Elapsed` is in seconds, measured from the input or the subagent's prompt. For a child session, it runs from start to shutdown.

| Example | Meaning |
|---|---|
| `346.3s` | Time to the first linked final answer |
| `130.0s ×` | Time to a recorded interruption |
| `≥ 200.0s` | Time to the last linked activity; the ending is unknown |
| `-` | No usable timestamps |

- **Requests** counts the usage records linked to an input.
- **In** counts all input tokens, including those read from the cache.
- **Tools** counts calls started, not calls that succeeded.
- **Child metrics** stay on the row of the subagent or child session and are never added to the parent's.
- For which children are listed, and why one may be missing, see [How children are found](#how-children-are-found).

### Your input

An input of more than 10 lines is cut to its first 6. Press `Enter` or `→` on **Your input** to read the rest, and `←` to
collapse it again.

Copilot CLI also logs text that it adds itself, such as the contents of a loaded skill, as user messages. These are not
listed as inputs.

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

**Compaction** appears if the conversation was compacted, and says after which requests. Its tokens and credits are
extra, not part of the figures above or of the totals in the lists.

### Subagents and child sessions

If an input used subagents or started other sessions, they are listed below its usage with their own figures. Press `Enter`
or `→` on one to open its page, and `←` to come back. In the timeline, a cyan `↳ started` line marks the request that
started each one, and `↳ messaged` a later message to the same subagent.

### How children are found

An agent can hand over work in two ways, and they leave different evidence.

| | Subagent | Child session |
|---|---|---|
| Started with | The `task` tool | A `copilot -p …` command |
| Recorded in | The parent's log | A log of its own |
| Linked by | IDs in the log, or the text of a later message | The child's session ID, or its start time and prompt |
| In the session list | No, only inside its parent | Yes, under its parent if linked |

**Subagents** are listed under the input that started them, and again under each later input that messaged them.

- Copilot CLI starts some subagents itself. They are listed under your latest input at that point.
- Some older logs do not record a subagent's prompt. Its work then counts towards an input, marked "Subagent:".

**Child sessions** have no recorded parent, so the link comes from the command that started them:

1. If the command's output shows exactly one child session ID, that session is linked. Copilot CLI prints the ID in its
   closing `Resume` line.
2. If the output has no ID, for example because it went to a file, a session is linked only if it started while the command
   ran, or up to 10 seconds later, and has the same prompt. Variables in the prompt can stand for any text. A session ID
   written out after `--session-id` is compared instead of the prompt.
3. If more than one session or command could match, none is linked. A wrong link would be worse than a missing one.

A child session is therefore listed on its own, not under its parent, if:

- its prompt came from a file, as in `-p "$(cat brief.md)"`, and its ID is not in the output. The parent's log does not
  record what the file said;
- the same prompt was started several times at once, with no IDs in the output;
- one command started several sessions. Only one session per command can be linked;
- its prompt is almost all variables, which leaves too little text to compare, and its ID is not in the output;
- it was started in some other way, such as by a script that the parent ran.

To make sure that a child is linked, keep its `Resume` line in the command's output. For example, use `tee` or finish with
`tail` if you also want the output in a file.

### What the model did

Open an input or child session to see each request the model made, in order. A row quotes what the model wrote, then
lists the tools it called. Expand a row to read the whole message, then a tool call to see its command and result. Long
commands and results are cut to their first and last ten lines, and very long lines are shortened.

The coloured strip shows the order of the work: your input, then the model's thinking and messages, its tool calls and
their results. The number of the selected request is highlighted. The strip and the column titles stay at the top as you
scroll, or only the titles if the terminal has fewer than 30 rows. Wider blocks mean more tokens, not more time, so a long wait takes no extra room. Widths are square
roots, to keep small steps visible. Thinking and tool result sizes come from the log where it records them; the others are
estimated from the length of the text. A `◆` in the **Child** row marks a request that started or messaged a subagent
or child session, one for each. It is always the same width, because the child's tokens are not part of this input. The tool call
block is widened if needed to fit them.

| Column | Meaning |
|---|---|
| In | Input tokens: everything sent with the request, including the conversation so far |
| Cache | Share of the input read from the cache, which costs much less |
| New in | Input tokens that were not read from the cache |
| Out | Output tokens, including any reasoning |
| Credits | AI credits recorded for the request |
| Model | Time the request took |
| Tools | Time from the first tool call's start to the last one's end |

The token columns here and in the lists are rounded to thousands (`k`) from 1,000 up, always with the same number of
decimals in a column, so a longer number is a larger one. Cache is rounded down, so `100%` means all of it. Expand a row
for the exact figures.

Each request sends the whole conversation again, so ten short requests in a long session can add up to millions of input
tokens. Narrow terminals drop some columns; expanding a row still shows those figures. Logs from older Copilot CLI
versions may not record usage. Models often don't say why they did something, and most reasoning can't be read from the
log, so the row then shows only what happened.

### Compactions

When a conversation nears the model's limit, Copilot CLI replaces the older messages with a summary. The model then works
from that summary, so it no longer sees details that the summary left out. Look here if it seems to have forgotten something.

The timeline shows each one as `≈ Compacted`, with the size of the conversation before and after if the log records both.
Expand it to read the summary. A `≈` below the coloured strip marks the same point, which is when the summary was
finished. The agent usually keeps working while it is written, so no time is shown. A compaction that failed or was
cancelled is listed with its reason but does not get a `≈` in the list of inputs or below the strip.

The sizes on the left and the token columns on the right measure different things. For example:

```text
≈ Compacted 221,670 → 41,388 tokens      In 217k   Cache 0%   New in 217.1k   Out 2.7k
```

- **221,670 → 41,388** is the size of the agent's whole context, before and after.
- **217k in and 2.7k out** is what the one request that wrote the summary used. It read nearly the whole conversation,
  so its input is close to the first size. They differ a little because Copilot CLI estimates the context sizes.

The context afterwards is much larger than the summary, because it also holds the system prompt, the tool definitions and
the newest messages, which are kept as they were. The next request's input should be close to that second size.

## Renaming sessions

Copilot often names a session after its first request, so the name can go stale when the work moves on. To change it, run
one of these in that session in Copilot CLI:

- `/rename` generates a name from the conversation.
- `/rename <name>` sets your own.

The picker shows the new name at its next refresh.
