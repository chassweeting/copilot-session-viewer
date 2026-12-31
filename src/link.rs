//! Find the child session of a launch whose output does not name it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::event::{for_each_line, user_text};
use crate::json;
use crate::shell::{Launch, prompt_matches};
use crate::time::Stamp;

const SECOND: i64 = 1_000_000;
/// A child can start this long after a launch that runs in the background returns.
const LATE: i64 = 10 * SECOND;
/// The longest wait for a child when the launch has no recorded end.
const LONGEST: i64 = 3600 * SECOND;

/// When each session started, which never changes, by log.
#[derive(Default)]
pub struct Starts(HashMap<PathBuf, Option<Stamp>>);

/// When a log's session started, and its first user request.
fn opening(log: &Path, want_prompt: bool) -> (Option<Stamp>, String) {
    let mut start = None;
    let mut prompt = String::new();
    let _ = for_each_line(log, |line, raw| {
        let event = json::parse(raw).unwrap_or_default();
        if line == 1 && event["type"] == "session.start" {
            start = event["timestamp"].as_str().and_then(Stamp::parse);
        } else if event["type"] == "user.message" {
            prompt = user_text(&event["data"]);
        }
        Ok(want_prompt && start.is_some() && prompt.is_empty() && line < 1000)
    });
    (start, prompt)
}

fn could_link(launch: &Launch) -> bool {
    !launch.is_linked()
        && !launch.disputed
        && launch.input.is_none()
        && launch.start.is_some()
        && (!launch.session.is_empty() || prompt_matches(&launch.prompt, "").is_some())
}

/// Whether the child of a launch may not have written its log yet.
pub fn is_waiting(launch: &Launch) -> bool {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = Stamp::from_micros(now.map_or(0, |now| now.as_micros() as i64));
    could_link(launch)
        && launch.end.is_none()
        && launch
            .start
            .is_some_and(|start| now.micros_since(start) < LONGEST)
}

/// Link each launch to the only session that started while it ran, from the same
/// prompt or with the ID that it asked for. Anything less certain stays unlinked.
pub fn link_by_prompt(log: &Path, launches: &mut [Launch], starts: &mut Starts) {
    if !launches.iter().any(could_link) {
        return;
    }
    let Some(own) = log.parent() else { return };
    let folders = own.parent().and_then(|root| std::fs::read_dir(root).ok());
    let mut sessions: Vec<(String, PathBuf, Stamp)> = Vec::new();
    for entry in folders.into_iter().flatten().flatten() {
        let path = entry.path().join("events.jsonl");
        let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_folder || entry.path() == own || path.is_symlink() {
            continue;
        }
        let start = match starts.0.get(&path) {
            Some(Some(start)) => Some(*start),
            _ => {
                let (start, _) = opening(&path, false);
                starts.0.insert(path.clone(), start);
                start
            }
        };
        if let Some(start) = start {
            let id = entry.file_name().to_string_lossy().into_owned();
            sessions.push((id, path, start));
        }
    }
    let mut prompts: HashMap<&str, String> = HashMap::new();
    let mut candidates: Vec<(usize, Vec<&str>)> = Vec::new();
    for (index, launch) in launches.iter().enumerate() {
        let (true, Some(start)) = (could_link(launch), launch.start) else {
            continue;
        };
        let longest = launch
            .end
            .map_or(LONGEST, |end| end.micros_since(start) + LATE);
        let mut found = Vec::new();
        for (id, path, began) in &sessions {
            if !(0..=longest).contains(&began.micros_since(start)) {
                continue;
            }
            let matches = if launch.session.is_empty() {
                let prompt = prompts.entry(id).or_insert_with(|| opening(path, true).1);
                prompt_matches(&launch.prompt, prompt) == Some(true)
            } else {
                launch.session == *id
            };
            if matches {
                found.push(id.as_str());
            }
        }
        candidates.push((index, found));
    }
    let known = launches.iter().filter(|launch| launch.verified);
    let mut taken: HashSet<String> = known.map(|launch| launch.session.clone()).collect();
    // Each link can leave another launch with only one session to choose from.
    loop {
        let free = |found: &[&str]| -> Vec<String> {
            let free = found.iter().filter(|id| !taken.contains(**id));
            free.map(|id| id.to_string()).collect()
        };
        let certain = candidates
            .iter()
            .enumerate()
            .find_map(|(at, (index, found))| {
                let only = free(found);
                let rivals = candidates.iter().filter(|(_, found)| free(found) == only);
                let [session] = &only[..] else {
                    return None;
                };
                (rivals.count() == 1).then(|| (at, *index, session.clone()))
            });
        let Some((at, index, session)) = certain else {
            return;
        };
        candidates.remove(at);
        taken.insert(session.clone());
        launches[index].session = session;
        launches[index].inferred = true;
    }
}
