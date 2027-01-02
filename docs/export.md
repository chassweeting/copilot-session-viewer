# Export for scripts and agents

`copilot-sessions export` prints a session as JSON. It reads the same things as the screens and needs no terminal, so a
script or a coding agent can use it. You don't need it to browse sessions yourself.

Start with the overview, then ask for more where it matters. Each view gives the numbers that the next one needs:

| Command | What you get |
|---|---|
| `copilot-sessions export <session>` | Every input: how it ended, what it used and which children it started |
| `… --input 4` | One input: its model requests, tool calls, edited files, checks and children |
| `… --input 4 --request 12` | One request: its whole message, and the arguments and result of each call |
| `… --line 412` | One line of the log: a tool call and its result, a message, a compaction summary or a loaded skill |

`<session>` is a session directory or its `events.jsonl`. Input and request numbers are the ones on screen, with inputs
in log order. A subagent is numbered under the input that started it, such as `4.2`. A child session is a log of its
own, so export it by the `log` path shown.

These views cut across the whole session:

| Option | What you get |
|---|---|
| `--evidence` | Tool warnings, retries, and calls and shells that never finished, here and in linked child sessions. `coverage` lists what couldn't be followed |
| `--timeline` | Visible messages, and events such as model changes, compactions and errors |
| `--activity` | The timeline, with the start and end of each tool call |
| `--available` | The tools that the model could use |

`--lines 400 520` limits `--input`, `--timeline` or `--activity` to part of the log.

## What to expect

- **Long text is shortened.** A field such as `result_omitted_characters` says how much was left out. Add `--full` to
  get all of it.
- **Messages in `--input` and `--request` are tidied**, as on screen. `--line` keeps the original spacing.
- **Most empty fields are left out.** A missing token count means that the log doesn't have it, not that it is zero.
- **Totals leave out children**, as they do on screen.
- **Private reasoning is never included**, nor is the text of user messages that Copilot added itself, such as system
  reminders. Some kinds of record hold hidden prompts, so `--line` names their fields without showing them.
- **A denied tool call shows what was asked for**, but not the error that came back.
- **Everything else can appear**, including file contents and command output. Treat an export as you would the log.

Bad arguments exit with 2. A log that can't be read, or an input, request or line that doesn't exist, exits with 1.
