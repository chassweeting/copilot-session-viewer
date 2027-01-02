//! Explore a Copilot CLI session locally without executing its contents.

mod browse;
mod call;
mod detail;
mod ending;
mod event;
mod export;
mod json;
mod link;
mod pattern;
mod picker;
mod screen;
mod search;
mod session;
mod shell;
mod step;
mod strip;
mod sys;
mod table;
#[cfg(test)]
mod tests;
mod text;
mod time;
mod tty;
mod unicode;

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use browse::browse;
use link::Starts;
use picker::{PickerFilter, SessionCache, choose_session};
use screen::{Key, Screen};
use session::read_snapshot;
use tty::Tty;

const USAGE: &str = "usage: copilot-sessions [-h] [-V] [session]";
const HELP: &str = "
Explore a Copilot CLI session locally without executing its contents.

positional arguments:
  session        events.jsonl file or session directory; omit to choose a local session

options:
  -h, --help     show this help message and exit
  -V, --version  show the version and exit

Scripts and agents can read a session as JSON: see copilot-sessions export --help";

fn run_app(screen: &mut Screen, direct_path: Option<&Path>) -> io::Result<()> {
    if let Some(path) = direct_path {
        return browse(
            screen,
            read_snapshot(path, &mut Starts::default())?,
            path,
            None,
        );
    }
    let directory = call::home().join(".copilot/session-state");
    let mut cache = SessionCache::default();
    let mut search = PickerFilter::default();
    let mut selected = None;
    while let Some(path) = choose_session(screen, &directory, &mut cache, selected, &mut search)? {
        let session = cache.get(&path);
        selected = session.map(|session| session.id.clone());
        match read_snapshot(&path, &mut Starts::default()) {
            Ok(snapshot) => {
                let route = session.map(|session| vec!["Sessions".into(), session.title.clone()]);
                browse(screen, snapshot, &path, route)?;
            }
            Err(err) => {
                screen.erase()?;
                screen.line(0, &format!("Could not open session: {err}"), 0);
                screen.line(1, "Press any key to return to the session list.", 0);
                screen.refresh()?;
                while screen.read_key(None)? == Key::Tick {}
            }
        }
    }
    Ok(())
}

/// The log to open, from a path that may name a session directory.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    let path = match path.strip_prefix("~") {
        Ok(rest) => call::home().join(rest),
        Err(_) => std::path::absolute(path)?,
    };
    Ok(if path.is_dir() {
        path.join("events.jsonl")
    } else {
        path
    })
}

fn run(direct_path: Option<&Path>) -> io::Result<()> {
    let path = direct_path.map(resolve).transpose()?;
    let mut tty = Tty::new()?;
    let mut screen = Screen::new(&mut tty)?;
    run_app(&mut screen, path.as_deref())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "export") {
        return export::main(args);
    }
    let mut paths = Vec::new();
    let mut options = true;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("-h" | "--help") if options => {
                println!("{USAGE}\n{HELP}");
                return ExitCode::SUCCESS;
            }
            Some("-V" | "--version") if options => {
                println!("copilot-sessions {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Some("--") if options => options = false,
            Some(flag) if options && flag.len() > 1 && flag.starts_with('-') => {
                eprintln!("{USAGE}\ncopilot-sessions: error: unrecognized arguments: {flag}");
                return ExitCode::from(2);
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    if paths.len() > 1 {
        eprintln!("{USAGE}\ncopilot-sessions: error: expected at most one session");
        return ExitCode::from(2);
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("copilot-sessions: an interactive terminal is required");
        return ExitCode::FAILURE;
    }
    match run(paths.first().map(PathBuf::as_path)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.kind() == io::ErrorKind::Interrupted => ExitCode::from(130),
        Err(err) => {
            eprintln!("copilot-sessions: {err}");
            ExitCode::FAILURE
        }
    }
}
