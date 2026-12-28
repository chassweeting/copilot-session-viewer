# Development

## Build from source

This needs Rust 1.93 or later. It uses only the Rust standard library, so there are no crates to download.

```sh
cargo build --release
./target/release/copilot-sessions
```

To install that build on your `PATH`, run `cargo install --path .`.

## Try the demo

The screenshots use the made-up sessions in `demo/`. To browse them instead of your own, run this from a clone of the repo:

```sh
HOME="$PWD/demo" copilot-sessions
```

`Last updated` shows when you cloned the repo, because it comes from the files' modification times.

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
