# Copilot Session Viewer

**Left Copilot CLI working on its own? See what it actually did, whether the work was checked, and what it cost.**

Browse your local GitHub Copilot CLI sessions in the terminal: inputs, subagents, child sessions, tool calls, tokens,
elapsed time and warnings. It is read-only. It never runs logged commands, changes logs or sends data anywhere.
Logs can contain sensitive text.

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

On a Mac, use [Homebrew](https://brew.sh):

```sh
brew install chassweeting/tap/copilot-session-viewer
```

On 64-bit Linux, download the program. There is nothing else to install:

```sh
curl -fsSL "https://github.com/chassweeting/copilot-session-viewer/releases/latest/download/copilot-sessions-linux-$(uname -m).tar.gz" | sudo tar -xz -C /usr/local/bin
```

On Windows, do the same inside [WSL](https://learn.microsoft.com/windows/wsl/install). You'll see the sessions you run in
WSL, not those you run directly in Windows.

Then start it, to list the sessions in `~/.copilot/session-state`:

```sh
copilot-sessions
```

**You only need the arrow keys to get around:** `↑` and `↓` to move, `→` to open and `←` to go back. Press `/` to search,
and `q` in the list to quit.

To skip the list and open a particular session, give its directory or log file:

```sh
copilot-sessions /path/to/session-directory
copilot-sessions /path/to/events.jsonl
```

To check which version you have, run `copilot-sessions --version`.

## Learn more

- [Guide](docs/guide.md): a legend for the icons, times and figures, plus some shortcuts. We try to keep the screens
  self-explanatory, so you may never need it
- [Export](docs/export.md): read a session as JSON from a script or a coding agent
- [Development](docs/development.md): build from source, try the demo sessions and find your way around the code

## Licence

[MIT](LICENSE)
