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

## Install and run

```sh
brew install chassweeting/tap/copilot-session-viewer
copilot-sessions
```

That lists the sessions in `~/.copilot/session-state`. It works on macOS and 64-bit Linux.

Use `↑` and `↓` to move, `→` to open, `←` to go back and `/` to search. Press `q` to go back a level, or to quit from the
list. The bottom of the screen shows the main keys for each view.

To skip the list and open a particular session, give its directory or log file:

```sh
copilot-sessions /path/to/session-directory
copilot-sessions /path/to/events.jsonl
```

## Learn more

- [Guide](docs/guide.md): every key, and what the icons, times and figures mean
- [Development](docs/development.md): build from source, try the demo sessions and find your way around the code

## Licence

[MIT](LICENSE)
