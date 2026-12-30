//! The list of local sessions, nested by the launches that link them.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crate::browse::REFRESH;
use crate::call::{parse_args, shell_id};
use crate::event::{Signature, for_each_line, invalid, signature, user_text};
use crate::json;
use crate::link::{Starts, is_waiting, link_by_prompt};
use crate::pattern::re;
use crate::screen::{Key, REVERSE, Screen};
use crate::search::{Edit, SearchField};
use crate::shell::Launches;
use crate::sys;
use crate::table::{child_badge, draw_breadcrumb, footer};
use crate::text::{casefold, cell_width, char_len, column, column_with, file_name, safe_text};
use crate::time::Stamp;

/// Child session IDs, and whether the log names each one.
type Children = HashMap<String, bool>;

/// What the background index has found for a session.
#[derive(Clone, Default)]
struct Links {
    children: Children,
    /// A launch is running, so its child may appear later.
    waiting: bool,
    current: bool,
    warning: String,
}

pub struct Session {
    pub path: PathBuf,
    pub id: String,
    pub title: String,
    pub project: String,
    pub warning: String,
    modified_ns: i128,
    /// Case-folded ID, title and first request.
    search_text: [String; 3],
    prompt_preview: String,
    links: RefCell<Links>,
}

impl Session {
    pub fn matches(&self, needle: &str) -> bool {
        self.search_text.iter().any(|text| text.contains(needle))
    }
}

fn contains(line: &[u8], needle: &[u8]) -> bool {
    let first = needle[0];
    let mut rest = line;
    while let Some(at) = rest.iter().position(|&byte| byte == first) {
        if rest[at..].starts_with(needle) {
            return true;
        }
        rest = &rest[at + 1..];
    }
    false
}

/// The event type, when it is the first field, without parsing the line.
fn leading_type(line: &[u8]) -> Option<&[u8]> {
    let after = |text: &'_ [u8], token: &[u8]| -> Option<usize> {
        let space = text.len() - text.trim_ascii_start().len();
        text[space..]
            .starts_with(token)
            .then(|| space + token.len())
    };
    let mut rest = line;
    for token in [&b"{"[..], b"\"type\"", b":", b"\""] {
        rest = &rest[after(rest, token)?..];
    }
    let end = rest
        .iter()
        .position(|&b| !(b.is_ascii_alphanumeric() || b"._-".contains(&b)))?;
    (end > 0 && rest[end] == b'"').then(|| &rest[..end])
}

/// Find the child sessions that a log launched, parsing as few lines as possible.
fn index_children(
    path: &Path,
    starts: &mut Starts,
    stopped: &AtomicBool,
) -> io::Result<(Children, bool)> {
    let mut launches = Launches::default();
    for_each_line(path, |line, raw| {
        if stopped.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let skip = match leading_type(raw) {
            Some(b"tool.execution_start") => {
                !launches.has_shells() && !contains(raw, b"copilot") && !contains(raw, b"\\u")
            }
            Some(b"tool.execution_complete") => !launches.has_calls(),
            Some(_) => true,
            None => false,
        };
        if skip {
            return Ok(true);
        }
        let event = json::parse(raw)
            .filter(|event| event["data"].is_object())
            .ok_or_else(|| invalid(format!("Invalid event at line {line}")))?;
        let data = &event["data"];
        let Some(call_id) = data["toolCallId"].as_str() else {
            return Ok(true);
        };
        let when = event["timestamp"].as_str().and_then(Stamp::parse);
        match event["type"].as_str() {
            Some("tool.execution_start") => {
                let args = parse_args(&data["arguments"]);
                match data["toolName"].as_str() {
                    Some("bash") => {
                        if let Some(command) = args["command"].as_str() {
                            launches.start(call_id, command, line, when);
                        }
                    }
                    Some("read_bash") => {
                        if let Some(shell) = shell_id(&args) {
                            launches.read(call_id, &shell);
                        }
                    }
                    _ => {}
                }
            }
            Some("tool.execution_complete") => {
                launches.complete(call_id, data["result"]["content"].as_str(), when);
            }
            _ => {}
        }
        Ok(true)
    })?;
    let mut launches = launches.all;
    link_by_prompt(path, &mut launches, starts);
    let waiting = launches.iter().any(is_waiting);
    let linked = launches.into_iter().filter(|launch| launch.is_linked());
    let children = linked.map(|launch| (launch.session, launch.verified));
    Ok((children.collect(), waiting))
}

type Indexed = (PathBuf, io::Result<(Children, bool)>);

/// Indexes logs one at a time on a background thread.
struct Indexer {
    stopped: Arc<AtomicBool>,
    jobs: Option<Sender<PathBuf>>,
    results: Receiver<Indexed>,
    worker: Option<JoinHandle<()>>,
    pending: HashMap<PathBuf, Rc<Session>>,
    failed: HashMap<PathBuf, Rc<Session>>,
}

impl Indexer {
    fn new() -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let (jobs, queue) = channel::<PathBuf>();
        let (done, results) = channel();
        let stop = stopped.clone();
        let worker = std::thread::spawn(move || {
            let mut starts = Starts::default();
            for path in queue {
                let children = index_children(&path, &mut starts, &stop);
                if stop.load(Ordering::Relaxed) || done.send((path, children)).is_err() {
                    return;
                }
            }
        });
        Indexer {
            stopped,
            jobs: Some(jobs),
            results,
            worker: Some(worker),
            pending: HashMap::new(),
            failed: HashMap::new(),
        }
    }

    /// Collect finished work and queue any session that needs indexing.
    fn update(&mut self, sessions: &[Rc<Session>]) {
        for (path, result) in self.results.try_iter() {
            let Some(session) = self.pending.remove(&path) else {
                continue;
            };
            let mut links = session.links.borrow_mut();
            match result {
                Ok((children, waiting)) => {
                    links.children = children;
                    links.waiting = waiting;
                    links.current = true;
                    links.warning.clear();
                }
                Err(err) => {
                    links.warning = safe_text(&err.to_string());
                    self.failed.insert(path, session.clone());
                }
            }
        }
        for session in sessions {
            let failed = self.failed.get(&session.path);
            if session.links.borrow().current
                || self.pending.contains_key(&session.path)
                || failed.is_some_and(|failed| Rc::ptr_eq(failed, session))
            {
                continue;
            }
            self.pending.insert(session.path.clone(), session.clone());
            if let Some(jobs) = &self.jobs {
                let _ = jobs.send(session.path.clone());
            }
        }
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.jobs = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Read a single-line YAML string; `None` means the form is unsupported.
fn workspace_scalar(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.starts_with('#') || matches!(&*value.to_lowercase(), "null" | "~")
    {
        return Some(String::new());
    }
    if value.starts_with('"') {
        let (text, end) = json::parse_prefix(value)?;
        let rest = value[end..].trim();
        let complete = rest.is_empty() || rest.starts_with('#');
        return text.as_str().filter(|_| complete).map(String::from);
    }
    if let Some(quoted) = value.strip_prefix('\'') {
        // The text ends at the first quote that is not doubled.
        let mut text = String::new();
        let mut parts = quoted.split('\'');
        text.push_str(parts.next()?);
        let mut end = text.len() + 1;
        while quoted.get(end..).is_some_and(|rest| rest.starts_with('\'')) {
            parts.next();
            let part = parts.next()?;
            text.push('\'');
            text.push_str(part);
            end += part.len() + 2;
        }
        let rest = quoted.get(end..)?.trim();
        return (rest.is_empty() || rest.starts_with('#')).then_some(text);
    }
    if value.starts_with(|c| "|>!&*[]{},%@`".contains(c)) {
        return None;
    }
    let comment = re!(r"\s+#").find(value);
    let plain = comment.and_then(|comment| value.split(comment).next());
    Some(plain.unwrap_or(value).trim().into())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub name: Option<String>,
    pub cwd: Option<String>,
}

/// Session details and a warning about anything that could not be read.
pub fn workspace_metadata(path: &Path) -> (Metadata, &'static str) {
    let mut metadata = Metadata::default();
    let text = match std::fs::read(path).map(String::from_utf8) {
        Ok(Ok(text)) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return (metadata, "Workspace metadata is missing.");
        }
        _ => return (metadata, "Workspace metadata could not be read."),
    };
    let mut warning = "";
    for line in text.lines() {
        let field = match line.split_once(':') {
            Some(("name", value)) => (&mut metadata.name, value),
            Some(("cwd", value)) => (&mut metadata.cwd, value),
            _ => continue,
        };
        match workspace_scalar(field.1) {
            Some(value) => *field.0 = Some(safe_text(&value)),
            None => warning = "Workspace metadata has an unsupported value.",
        }
    }
    (metadata, warning)
}

/// The first genuine user request, or a warning that explains its absence.
fn first_request(path: &Path) -> (String, String) {
    let mut request = String::new();
    let mut warning = String::new();
    let read = for_each_line(path, |line, raw| {
        if line > 5000 {
            warning = "First user request was not found in the first 5,000 events.".into();
            return Ok(false);
        }
        let Some(event) = json::parse(raw).filter(|event| event["data"].is_object()) else {
            warning = format!("Event log is invalid at line {line}.");
            return Ok(false);
        };
        if event["type"] == "user.message" {
            request = user_text(&event["data"]);
        }
        Ok(request.is_empty())
    });
    match read {
        Err(err) if err.kind() != io::ErrorKind::InvalidData => {
            warning = "Event log could not be read.".into();
        }
        _ => {}
    }
    (request, warning)
}

type CacheKey = (Signature, Result<Signature, Option<i32>>);

/// Sessions already read, with the file versions they came from.
#[derive(Default)]
pub struct SessionCache(HashMap<PathBuf, (CacheKey, Rc<Session>)>);

impl SessionCache {
    pub fn get(&self, path: &Path) -> Option<&Rc<Session>> {
        self.0.get(path).map(|(_, session)| session)
    }

    fn load(&mut self, path: &Path, id: String, key: CacheKey) -> Rc<Session> {
        let previous = self.0.get(path);
        if let Some((known, session)) = previous
            && *known == key
        {
            return session.clone();
        }
        let (metadata, metadata_warning) =
            workspace_metadata(&path.with_file_name("workspace.yaml"));
        let (initial, request_warning) = first_request(path);
        let name = metadata.name.unwrap_or_default();
        let cwd = metadata.cwd.unwrap_or_default();
        let title = [name.as_str(), &initial, "[no user request]"]
            .into_iter()
            .find(|title| !title.is_empty())
            .unwrap_or_default()
            .to_string();
        let project = folder_label(&cwd);
        let mut links = Links::default();
        if let Some(((log, _), session)) = previous {
            let unchanged = *log == key.0;
            let grew = log.inode == key.0.inode && key.0.size > log.size;
            if unchanged || grew {
                let known = session.links.borrow();
                links.children = known.children.clone();
                links.waiting = known.waiting;
                links.current = unchanged && known.current;
            }
        }
        let search_text = [casefold(&id), casefold(&title), casefold(&initial)];
        let distinct = !name.is_empty() && search_text[1] != search_text[2];
        let session = Rc::new(Session {
            path: path.into(),
            id,
            title,
            project,
            warning: format!("{metadata_warning} {request_warning}")
                .trim()
                .into(),
            modified_ns: key.0.modified_ns,
            search_text,
            prompt_preview: if distinct { initial } else { String::new() },
            links: RefCell::new(links),
        });
        self.0.insert(path.into(), (key, session.clone()));
        session
    }
}

/// Every session in a directory, most recently updated first.
pub fn local_sessions(directory: &Path, cache: &mut SessionCache) -> Vec<Rc<Session>> {
    let mut sessions = Vec::new();
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path().join("events.jsonl");
        let Ok(log) = signature(&path) else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        let metadata =
            signature(&path.with_file_name("workspace.yaml")).map_err(|err| err.raw_os_error());
        let id = entry.file_name().to_string_lossy().into_owned();
        sessions.push(cache.load(&path, id, (log, metadata)));
    }
    let seen: HashSet<&PathBuf> = sessions.iter().map(|session| &session.path).collect();
    cache.0.retain(|path, _| seen.contains(path));
    sessions.sort_by_key(|session| std::cmp::Reverse(session.modified_ns));
    sessions
}

pub fn relative_time(modified: f64, now: f64) -> String {
    let delta = now - modified;
    let ago = delta.abs();
    if ago < 1.0 {
        return "just now".into();
    }
    let (count, unit) = match ago {
        ..60.0 => (ago, "second"),
        ..3600.0 => (ago / 60.0, "minute"),
        ..86400.0 => (ago / 3600.0, "hour"),
        _ => (ago / 86400.0, "day"),
    };
    let count = count as u64;
    let text = format!("{count} {unit}{}", if count == 1 { "" } else { "s" });
    if delta >= 0.0 {
        format!("{text} ago")
    } else {
        format!("in {text}")
    }
}

/// The picker's search and open rows, kept while a session is open.
#[derive(Clone, Default)]
pub struct PickerFilter {
    pub query: String,
    pub expanded: HashSet<String>,
    /// Rows closed by hand during a search, which otherwise opens matches.
    search_closed: HashSet<String>,
}

struct TreeRow {
    session: Rc<Session>,
    tree: String,
    children: usize,
    expandable: bool,
    open: bool,
}

struct Tree {
    rows: Vec<TreeRow>,
    owners: HashMap<String, String>,
    matches: usize,
}

/// Map each child to its only parent, leaving out ambiguous links and cycles. A
/// parent whose log names the child takes precedence over one that only fits.
fn find_owners(catalog: &[Rc<Session>]) -> HashMap<String, String> {
    let ids: HashSet<&str> = catalog.iter().map(|session| session.id.as_str()).collect();
    let mut claimed: HashMap<String, Option<String>> = HashMap::new();
    for named in [true, false] {
        let mut claims: HashMap<String, Option<String>> = HashMap::new();
        for parent in catalog {
            for (child, by_name) in &parent.links.borrow().children {
                if *by_name == named && ids.contains(child.as_str()) && *child != parent.id {
                    claims
                        .entry(child.clone())
                        .and_modify(|owner| *owner = None)
                        .or_insert_with(|| Some(parent.id.clone()));
                }
            }
        }
        for (child, parent) in claims {
            claimed.entry(child).or_insert(parent);
        }
    }
    let mut owners: HashMap<String, String> = claimed
        .into_iter()
        .filter_map(|(child, parent)| Some((child, parent?)))
        .collect();
    for child in owners.keys().cloned().collect::<Vec<_>>() {
        let mut chain: Vec<String> = Vec::new();
        let mut node = child;
        while let Some(parent) = owners.get(&node).cloned() {
            if let Some(start) = chain.iter().position(|member| *member == node) {
                for member in &chain[start..] {
                    owners.remove(member);
                }
                break;
            }
            chain.push(node);
            node = parent;
        }
    }
    owners
}

struct TreeBuilder<'a> {
    children: HashMap<Option<&'a str>, Vec<&'a Rc<Session>>>,
    included: HashSet<&'a str>,
    opened: HashSet<&'a str>,
    rows: Vec<TreeRow>,
}

impl TreeBuilder<'_> {
    fn visit(&mut self, session: &Rc<Session>, prefix: &str, branch: &str) {
        let children = self.children.get(&Some(session.id.as_str()));
        let children = children.cloned().unwrap_or_default();
        let total = children.len();
        let shown: Vec<_> = children
            .into_iter()
            .filter(|child| self.included.contains(child.id.as_str()))
            .collect();
        let expandable = !shown.is_empty();
        let open = expandable && self.opened.contains(session.id.as_str());
        let glyph = match (expandable, open) {
            (true, true) => "▾",
            (true, false) => "▸",
            _ => "",
        };
        self.rows.push(TreeRow {
            session: session.clone(),
            tree: format!("{prefix}{branch}{glyph}"),
            children: total,
            expandable,
            open,
        });
        if !open {
            return;
        }
        let indent = match branch {
            "├─" => "│ ",
            "└─" => "  ",
            _ => "",
        };
        for (i, child) in shown.iter().enumerate() {
            let branch = if i + 1 == shown.len() {
                "└─"
            } else {
                "├─"
            };
            self.visit(child, &format!("{prefix}{indent}"), branch);
        }
    }
}

/// Arrange sessions as a tree, revealing search matches and `keep_visible`.
fn picker_tree(
    catalog: &[Rc<Session>],
    search: &mut PickerFilter,
    keep_visible: Option<&str>,
) -> Tree {
    let owners = find_owners(catalog);
    let needle = casefold(&search.query);
    let matches: Vec<&str> = catalog
        .iter()
        .filter(|session| needle.is_empty() || session.matches(&needle))
        .map(|session| session.id.as_str())
        .collect();
    let ancestors =
        |id: &str| std::iter::successors(owners.get(id), |id| owners.get(*id)).map(String::as_str);
    let mut included: HashSet<&str> = matches.iter().copied().collect();
    let mut revealed: HashSet<&str> = HashSet::new();
    if !needle.is_empty() {
        for node in &matches {
            revealed.extend(ancestors(node));
        }
        included.extend(&revealed);
        revealed.retain(|node| !search.search_closed.contains(*node));
    }
    if let Some(id) = keep_visible.filter(|id| included.contains(id)) {
        revealed.extend(ancestors(id));
        if needle.is_empty() {
            search.expanded.extend(ancestors(id).map(String::from));
        }
    }
    let manual = search.expanded.iter().map(String::as_str);
    let closed = |node: &&str| !needle.is_empty() && search.search_closed.contains(*node);
    let mut opened: HashSet<&str> = manual.filter(|node| !closed(node)).collect();
    opened.extend(revealed);
    let mut children: HashMap<Option<&str>, Vec<&Rc<Session>>> = HashMap::new();
    for session in catalog {
        let owner = owners.get(&session.id).map(String::as_str);
        children.entry(owner).or_default().push(session);
    }
    let roots = children.get(&None).cloned().unwrap_or_default();
    let mut builder = TreeBuilder {
        children,
        included,
        opened,
        rows: Vec::new(),
    };
    for root in roots {
        if builder.included.contains(root.id.as_str()) {
            builder.visit(root, "", "");
        }
    }
    Tree {
        rows: builder.rows,
        matches: matches.len(),
        owners,
    }
}

/// The name of a working folder, marked if it is a temporary one.
pub fn folder_label(cwd: &str) -> String {
    let name = [file_name(cwd), cwd, "[unknown project]"]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or_default();
    // macOS keeps these folders under /private, and logs can have either form.
    let path = cwd.strip_prefix("/private").unwrap_or(cwd);
    let temporary = path.starts_with("/tmp/")
        || path.starts_with("/var/tmp/")
        || path.starts_with("/var/folders/") && path.contains("/T/");
    // The mark comes first so that shortening a long name does not hide it.
    format!("{}{name}", if temporary { "temp: " } else { "" })
}

struct Columns {
    width: usize,
    tree: usize,
    folder: usize,
}

impl Columns {
    fn new(rows: &[TreeRow], width: usize) -> Self {
        let tree = rows.iter().map(|row| char_len(&row.tree)).max();
        let folders = rows.iter().map(|row| cell_width(&row.session.project));
        Columns {
            width,
            tree: tree.unwrap_or(0).min((width / 8).max(1)).max(1),
            folder: folders.fold(14, usize::max).min(26).min((width / 5).max(1)),
        }
    }

    fn prefix(&self, tree: &str, marker: &str, age: &str, id: &str, folder: &str) -> String {
        let wide = self.width >= 55;
        let mut cells = vec![column(tree, self.tree), column(marker, 1)];
        if wide {
            cells.push(column(age, 16));
        }
        cells.push(column(id, 10));
        if wide {
            cells.push(column(folder, self.folder));
        }
        cells.join(" ") + " "
    }

    fn title_room(&self, prefix: &str) -> usize {
        self.width.saturating_sub(cell_width(prefix) + 1).max(1)
    }

    fn row(&self, row: &TreeRow, now: f64) -> String {
        let session = &row.session;
        let links = session.links.borrow();
        let flawed = !session.warning.is_empty() || !links.warning.is_empty();
        let id: String = session.id.chars().take(8).collect();
        let prefix = self.prefix(
            &row.tree,
            if flawed { "!" } else { " " },
            &relative_time(session.modified_ns as f64 / 1e9, now),
            &id,
            &session.project,
        );
        let room = self.title_room(&prefix);
        let mut badge = match row.children {
            0 => String::new(),
            count => child_badge(count),
        };
        if char_len(&badge) + 3 >= room {
            badge.clear();
        }
        let title_room = room - char_len(&badge);
        let mut shown = column(&session.title, title_room).trim_end().to_string();
        let preview_room = title_room.saturating_sub(cell_width(&shown) + r#" ("")"#.len());
        if !session.prompt_preview.is_empty() && preview_room >= 6 {
            let preview = column_with(&session.prompt_preview, preview_room, false, "…");
            let preview = preview.trim_end();
            if preview.chars().any(char::is_alphanumeric) {
                shown += &format!(" (\"{preview}\")");
            }
        }
        prefix + &shown + &badge
    }
}

/// Let the reader pick a session; `None` means they quit.
pub fn choose_session(
    screen: &mut Screen,
    directory: &Path,
    cache: &mut SessionCache,
    selected_id: Option<String>,
    search: &mut PickerFilter,
) -> io::Result<Option<PathBuf>> {
    let mut indexer = Indexer::new();
    let mut selected_id = selected_id;
    let mut selected = 0;
    let mut offset = 0;
    let mut catalog: Vec<Rc<Session>> = Vec::new();
    let mut refreshed: Option<Instant> = None;
    // The search being typed, and what to restore if it is cancelled.
    let mut typing: Option<(SearchField, PickerFilter, Option<String>)> = None;
    loop {
        if refreshed.is_none_or(|at| at.elapsed() >= REFRESH) {
            let latest = local_sessions(directory, cache);
            let changed =
                |session: &Rc<Session>| !catalog.iter().any(|old| Rc::ptr_eq(old, session));
            if latest.iter().any(changed) {
                // One of these could be the child that a running launch started.
                for session in &latest {
                    let mut links = session.links.borrow_mut();
                    links.current &= !links.waiting;
                }
            }
            catalog = latest;
            refreshed = Some(Instant::now());
        }
        indexer.update(&catalog);
        let indexing = !indexer.pending.is_empty();
        let tree = picker_tree(&catalog, search, selected_id.as_deref());
        let rows = &tree.rows;
        if let Some(id) = &selected_id {
            let index = rows.iter().position(|row| row.session.id == *id);
            selected = index.unwrap_or(selected);
        } else if !search.query.is_empty() {
            let needle = casefold(&search.query);
            let index = rows.iter().position(|row| row.session.matches(&needle));
            selected = index.unwrap_or(0);
        }
        selected = selected.min(rows.len().saturating_sub(1));
        selected_id = rows.get(selected).map(|row| row.session.id.clone());

        screen.erase()?;
        let (height, width) = (screen.height, screen.width);
        let mut title = String::new();
        if !search.query.is_empty() {
            let (count, total) = (tree.matches, catalog.len());
            title += &format!(" | {count}/{total} | search: {}", search.query);
        }
        if indexing {
            title += " | Linking sessions…";
        }
        draw_breadcrumb(screen, &["Sessions".into()], &title);
        let visible = height.saturating_sub(5).max(1);
        offset = offset
            .min(selected)
            .min(rows.len().saturating_sub(visible))
            .max((selected + 1).saturating_sub(visible));
        let columns = Columns::new(rows, width);
        let header = columns.prefix("", "", "Last updated", "Session ID", "Working folder");
        let room = columns.title_room(&header);
        screen.line(2, &(header + &column("Title or first prompt", room)), 0);
        if rows.is_empty() {
            let message = if search.query.is_empty() {
                "No local sessions found; waiting for updates."
            } else if typing.is_some() {
                "No matching sessions."
            } else {
                "No matching sessions. Press / to change or clear the search."
            };
            screen.line(3, message, 0);
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        for (index, row) in rows.iter().enumerate().skip(offset).take(visible) {
            let attr = if index == selected { REVERSE } else { 0 };
            screen.line(index - offset + 3, &columns.row(row, now), attr);
        }
        screen.bottom_line(2, &status_line(rows.get(selected), &catalog));
        screen.bottom_line(1, &hint(rows.get(selected), &tree.owners, width));
        if let Some((field, ..)) = &typing {
            field.draw(screen);
        }
        screen.refresh()?;

        let timeout = if indexing {
            Duration::from_millis(75)
        } else {
            REFRESH
        };
        let key = screen.read_key(Some(timeout))?;
        if let Some((field, saved, saved_id)) = &mut typing {
            match (field.handle(key), key) {
                (Edit::Changed, _) => {
                    search.query = field.query();
                    search.search_closed.clear();
                    selected_id = None;
                    selected = 0;
                    offset = 0;
                }
                (Edit::Accepted, _) => typing = None,
                (Edit::Cancelled, _) => {
                    *search = std::mem::take(saved);
                    selected_id = saved_id.take();
                    typing = None;
                }
                (Edit::Unused, _) => {
                    if let Some(row) = key.select(selected, rows.len()) {
                        selected_id = Some(rows[row].session.id.clone());
                    }
                }
            }
            continue;
        }
        match (key, rows.get(selected)) {
            (Key::Char('q') | Key::Esc, _) => return Ok(None),
            (Key::Char('/'), _) => {
                let field = SearchField::new(&search.query);
                typing = Some((field, search.clone(), selected_id.clone()));
            }
            (_, None) => {}
            (Key::PageUp | Key::PageDown, _) => {
                let row = if key == Key::PageDown {
                    (selected + visible).min(rows.len() - 1)
                } else {
                    selected.saturating_sub(visible)
                };
                selected_id = Some(rows[row].session.id.clone());
            }
            (Key::Right, Some(row)) if row.expandable && !row.open => {
                let id = &row.session.id;
                if search.query.is_empty() {
                    search.expanded.insert(id.clone());
                } else {
                    search.search_closed.remove(id);
                }
            }
            (Key::Left, Some(row)) => {
                let id = &row.session.id;
                if row.open {
                    if search.query.is_empty() {
                        search.expanded.remove(id);
                    } else {
                        search.search_closed.insert(id.clone());
                    }
                } else if let Some(owner) = tree.owners.get(id) {
                    selected_id = Some(owner.clone());
                }
            }
            (Key::Enter | Key::Right, Some(row)) => return Ok(Some(row.session.path.clone())),
            _ => {
                if let Some(row) = key.select(selected, rows.len()) {
                    selected_id = Some(rows[row].session.id.clone());
                }
            }
        }
    }
}

fn status_line(row: Option<&TreeRow>, catalog: &[Rc<Session>]) -> String {
    let mut status = String::from("Refreshes every 2 seconds");
    if let Some(TreeRow { session, .. }) = row {
        let seconds = session.modified_ns.div_euclid(1_000_000_000) as i64;
        status = format!(
            "Updated: {} | {status}",
            sys::local_time(seconds).unwrap_or_else(|| "unknown".into())
        );
        let warnings = format!("{} {}", session.warning, session.links.borrow().warning);
        if !warnings.trim().is_empty() {
            status = format!("! {} | {status}", warnings.trim());
        }
    }
    let incomplete = catalog
        .iter()
        .filter(|session| !session.links.borrow().warning.is_empty())
        .count();
    if incomplete > 0 {
        status = format!("Session index incomplete for {incomplete} session(s). | {status}");
    }
    status
}

fn hint(row: Option<&TreeRow>, owners: &HashMap<String, String>, width: usize) -> String {
    let width = width.saturating_sub(1);
    let Some(row) = row else {
        return footer(width, &["/ Search", "q Quit"]);
    };
    let right = match (row.expandable, row.open) {
        (true, true) => "Right open",
        (true, false) => "Right expand",
        _ => "",
    };
    let left = if row.open || owners.contains_key(&row.session.id) {
        "Left back"
    } else {
        ""
    };
    footer(
        width,
        &[
            right,
            "Enter open",
            left,
            "/ Search",
            "q Quit",
            "Up/down move",
            "Shift+Up/Down 10 rows",
            "g/G ends",
        ],
    )
}
