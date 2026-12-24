# Copilot Session Viewer

Browse your local GitHub Copilot CLI sessions in the terminal: inputs, child sessions, tool calls, tokens, elapsed time
and warnings. It is read-only. It never runs logged commands, changes logs or sends data anywhere. Logs can contain sensitive text.

![Session list with an expanded parent and its two child sessions](docs/images/session-list.png)

![Inputs in one session, with child reviews, a warning, token counts and elapsed times](docs/images/session.png)

It uses only the Rust standard library, so building needs no crate downloads. It runs on macOS and 64-bit Linux
(only macOS has been tested) and needs Rust 1.93 or later.

## Build and run

```sh
cargo build --release

# Choose from the sessions in ~/.copilot/session-state
./target/release/session-tui

# Open one session directory or log
./target/release/session-tui /path/to/session-directory
./target/release/session-tui /path/to/events.jsonl
```

To install it on your `PATH`, run `cargo install --path .`.

### Try the demo

The screenshots use the made-up sessions in `demo/`. To browse them instead of your own:

```sh
HOME="$PWD/demo" ./target/release/session-tui
```

`Last updated` shows when you cloned the repo, because it comes from the files' modification times.

## Controls

| Key | Session picker | Session or detail view |
|---|---|---|
| `↑` / `↓` or `j` / `k` | Move | Move |
| `PgUp` / `PgDn` | Move a page | Move a page in details |
| `Enter` | Open session | Open input details; show or hide a section or evidence |
| `→` / `←` | `→` expands a parent, then opens it; `←` collapses it | The same for inputs with children; otherwise go deeper or back |
| `/` | Filter by ID, title or first request | Filter inputs by text, model or skill |
| `t` `d` `r` `c` `o` | | Sort by tokens, duration, requests, tool calls or original order |
| `Shift+↑` / `Shift+↓` or `[` / `]` | | Previous or next section in details |
| `Tab` / `Shift+Tab` | | Next or previous action in details |
| `b` | | Back from details |
| `q` / `Esc` | Quit | Back, then leave the session |

The `/` filter applies as you type, and `↑` / `↓` still move through the matches. `Enter` keeps the filter and returns
to the list; `Esc` cancels, restoring the previous filter and selection. Pressing `/` again edits the current filter;
delete all its text to clear it.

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

- **Requests** counts the usage records linked to an input. Cache tokens are not added to input tokens.
- **Tools** counts calls started, not calls that succeeded.
- **Child metrics** stay on the child's row and are never added to the parent's.
- **Child sessions** are linked when a session runs `copilot -p …` and the log shows the child's session ID. More commands
  may follow the prompt if the output has exactly one child session ID. Other ways of starting a session are not guessed.

## Renaming sessions

Copilot often names a session after its first request, so the name can go stale when the work moves on. To change it, run
one of these in that session in Copilot CLI:

- `/rename` generates a name from the conversation.
- `/rename <name>` sets your own.

The picker shows the new name at its next refresh.

## Code

| Files in `src/` | Purpose |
|---|---|
| `event`, `call`, `shell`, `session` | Read a log and link inputs, tool calls and child sessions |
| `picker`, `browse`, `detail`, `table`, `search` | The views and their search field |
| `screen`, `tty`, `sys` | Cell buffer, terminal input and output, system calls |
| `json`, `pattern`, `time`, `text`, `unicode` | Small replacements for library features |

`pattern` supports only the regular expression syntax used here and panics on anything else.
`unicode` holds tables generated from Python's `unicodedata`.

Run the tests with `cargo test`.

## Licence

[MIT](LICENSE)
