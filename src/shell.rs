//! Recognise literal shell invocations without evaluating shell text.

use std::collections::{HashMap, HashSet};
use std::iter::Peekable;

use crate::pattern::{Pattern, re};
use crate::text::{file_name, safe_text};
use crate::time::Stamp;

const SESSION_ID: &str = "[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}";

/// The characters that end a command, or start or end a group of them.
const OPERATORS: &str = ";&|()\n";

/// POSIX word splitting, keeping `$(…)` in one word. In a `script`, runs of
/// `OPERATORS` become their own words, and comments and here-documents are left
/// out. `None` means an unterminated quote, escape or substitution.
fn split(text: &str, script: bool) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.chars().peekable();
    let mut documents = Vec::new();
    while let Some(c) = chars.next() {
        match c {
            '\n' if script => {
                words.extend(word.take());
                words.push("\n".into());
                skip_documents(&mut chars, &mut documents);
            }
            ' ' | '\t' | '\r' | '\n' => words.extend(word.take()),
            '#' if script && word.is_none() => while chars.next_if(|&c| c != '\n').is_some() {},
            '\'' | '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        end if end == c => break,
                        '\\' if c == '"' => {
                            let escaped = chars.next()?;
                            if !matches!(escaped, '\\' | '"' | '$' | '`') {
                                word.push('\\');
                            }
                            word.push(escaped);
                        }
                        '$' if c == '"' => substitution(&mut chars, word)?,
                        other => word.push(other),
                    }
                }
            }
            '\\' => match chars.next()? {
                '\n' => {}
                escaped => word.get_or_insert_default().push(escaped),
            },
            '$' => substitution(&mut chars, word.get_or_insert_default())?,
            '<' if script && chars.peek() == Some(&'<') => {
                words.extend(word.take());
                documents.extend(here_document(&mut chars));
            }
            // `2>&1` and `&>file` redirect output rather than join commands.
            '&' if script
                && (word.as_ref().is_some_and(|word| word.ends_with(['>', '<']))
                    || chars.peek() == Some(&'>')) =>
            {
                word.get_or_insert_default().push(c);
            }
            _ if script && OPERATORS.contains(c) => {
                words.extend(word.take());
                let mut run = String::from(c);
                while let Some(next) =
                    chars.next_if(|&next| next != '\n' && OPERATORS.contains(next))
                {
                    run.push(next);
                }
                words.push(run);
            }
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    Some(words)
}

type Chars<'a> = Peekable<std::str::Chars<'a>>;

/// Copy a `$`, and all of a `$(…)` that it starts, without interpreting it.
fn substitution(chars: &mut Chars, word: &mut String) -> Option<()> {
    word.push('$');
    let Some(open) = chars.next_if_eq(&'(') else {
        return Some(());
    };
    word.push(open);
    let mut depth = 1;
    let mut quoted = false;
    let mut documents = Vec::new();
    while depth > 0 {
        let c = chars.next()?;
        match c {
            '$' => {
                substitution(chars, word)?;
                continue;
            }
            '<' if !quoted && chars.peek() == Some(&'<') => {
                documents.extend(here_document(chars));
                continue;
            }
            '\\' => {
                word.push(c);
                word.push(chars.next()?);
                continue;
            }
            '\n' => skip_documents(chars, &mut documents),
            '"' => quoted = !quoted,
            '\'' if !quoted => {
                word.push(c);
                while let Some(inner) = chars.next_if(|&c| c != '\'') {
                    word.push(inner);
                }
                chars.next()?;
            }
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            _ => {}
        }
        word.push(c);
    }
    Some(())
}

/// Read what follows the first `<` of `<<END`; returns `END` and whether its
/// line can be indented. A `<<<` starts a string instead.
fn here_document(chars: &mut Chars) -> Option<(String, bool)> {
    chars.next();
    if chars.next_if_eq(&'<').is_some() {
        return None;
    }
    let indented = chars.next_if_eq(&'-').is_some();
    while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
    let mut end = String::new();
    while let Some(c) = chars.next_if(|&c| !c.is_whitespace() && !";&|<>()".contains(c)) {
        if !matches!(c, '\'' | '"' | '\\') {
            end.push(c);
        }
    }
    (!end.is_empty()).then_some((end, indented))
}

fn skip_documents(chars: &mut Chars, documents: &mut Vec<(String, bool)>) {
    for (end, indented) in documents.drain(..) {
        while chars.peek().is_some() {
            let line: String = chars.by_ref().take_while(|&c| c != '\n').collect();
            let line = if indented {
                line.trim_start_matches('\t')
            } else {
                &line
            };
            if line == end {
                break;
            }
        }
    }
}

/// A tool call that started a child session or prompted a subagent.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub line: usize,
    pub name: String,
    pub session: String,
    /// The input that is the subagent's prompt, if it is in the same log.
    pub input: Option<usize>,
    /// Whether the subagent had been prompted before.
    pub again: bool,
    /// The completed launch confirmed `session` as its child, not just requested it.
    pub verified: bool,
    /// `session` was found by its start time and prompt.
    pub inferred: bool,
    /// The output named other sessions, so `session` may not be the child.
    pub disputed: bool,
    /// More shell follows the prompt, so the exit code may not be the child's.
    pub chained: bool,
    /// The prompt as written, with any variables.
    pub prompt: String,
    pub start: Option<Stamp>,
    pub end: Option<Stamp>,
}

impl Launch {
    pub fn is_linked(&self) -> bool {
        self.verified || self.inferred || self.input.is_some()
    }
}

/// Whether a word runs a command after it, as `timeout 600 copilot` does.
fn runs_next(word: &str) -> bool {
    re!(r"\A[A-Za-z_]\w*=").is_match(word)
        || re!(r"\A\d+[smh]?\z").is_match(word)
        || matches!(
            word,
            "timeout"
                | "gtimeout"
                | "nohup"
                | "env"
                | "time"
                | "exec"
                | "command"
                | "if"
                | "!"
                | "then"
                | "do"
                | "else"
                | "{"
        )
}

/// Recognise a direct one-shot CLI invocation.
pub fn reviewer_launch(command: &str, line: usize) -> Option<Launch> {
    if !command.contains("copilot") {
        return None;
    }
    let words = split(command.trim(), true)?;
    let operator = |word: &String| !word.is_empty() && word.chars().all(|c| OPERATORS.contains(c));
    let resumes = |word: &String| {
        matches!(word.as_str(), "--resume" | "--continue") || word.starts_with("--resume=")
    };
    for (i, word) in words.iter().enumerate() {
        let before = words[..i].iter().rev().find(|word| !runs_next(word));
        let piped = |word: &String| word.ends_with('|') && word != "||";
        if file_name(word) != "copilot" || before.is_some_and(|word| !operator(word) || piped(word))
        {
            continue;
        }
        let rest = &words[i + 1..];
        let args = &rest[..rest.iter().position(operator).unwrap_or(rest.len())];
        let Some(prompt) = args.iter().position(|w| w == "-p" || w == "--prompt") else {
            continue;
        };
        if rest.iter().any(resumes) {
            return None;
        }
        let option = |flag: &str| {
            let value = args.iter().enumerate().find_map(|(n, arg)| {
                let tail = arg.strip_prefix(flag)?;
                match tail.strip_prefix('=') {
                    None if tail.is_empty() => args.get(n + 1).map(String::as_str),
                    value => value,
                }
            });
            value.unwrap_or("")
        };
        let name = [option("--name"), option("--agent"), "Copilot session"]
            .into_iter()
            .find(|name| !name.is_empty());
        let session = option("--session-id");
        let valid = re!(&format!(r"\A{SESSION_ID}\z")).is_match(session);
        return Some(Launch {
            line,
            name: safe_text(name.unwrap_or_default()),
            session: if valid { session.into() } else { String::new() },
            chained: rest.len() > args.len(),
            prompt: args.get(prompt + 1).cloned().unwrap_or_default(),
            ..Launch::default()
        });
    }
    None
}

/// Whether `text` is what a shell could make of a prompt with variables in it.
/// `None` means that too little of the prompt is literal to tell.
pub fn prompt_matches(prompt: &str, text: &str) -> Option<bool> {
    /// Fewer literal characters than this could match an unrelated prompt.
    const ENOUGH: usize = 20;
    let mut parts = vec![String::new()];
    let mut chars = prompt.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '$' if chars.peek() == Some(&'(') => {
                substitution(&mut chars, &mut String::new())?;
                parts.push(String::new());
            }
            '$' if chars.next_if_eq(&'{').is_some() => {
                chars.by_ref().find(|&c| c == '}')?;
                parts.push(String::new());
            }
            '$' if chars
                .peek()
                .is_some_and(|&c| c == '_' || c.is_alphanumeric()) =>
            {
                while chars
                    .next_if(|&c| c == '_' || c.is_alphanumeric())
                    .is_some()
                {}
                parts.push(String::new());
            }
            '`' => {
                chars.by_ref().find(|&c| c == '`')?;
                parts.push(String::new());
            }
            _ => parts.last_mut()?.push(c),
        }
    }
    let text = text.trim();
    let (first, rest) = parts.split_first()?;
    let Some((last, middle)) = rest.split_last() else {
        return (!first.is_empty()).then(|| text == first);
    };
    if parts.iter().map(|part| part.trim().len()).sum::<usize>() < ENOUGH {
        return None;
    }
    let inner = || {
        let mut inner = text
            .strip_prefix(first.as_str())?
            .strip_suffix(last.as_str())?;
        for part in middle {
            inner = &inner[inner.find(part.as_str())? + part.len()..];
        }
        Some(())
    };
    Some(inner().is_some())
}

/// Launches seen so far, and the shells and tool calls that report on them.
#[derive(Default)]
pub struct Launches {
    pub all: Vec<Launch>,
    calls: HashMap<String, usize>,
    shells: HashMap<String, usize>,
}

impl Launches {
    /// Follow a `bash` call that launches a session; returns its index in `all`.
    pub fn start(
        &mut self,
        call_id: &str,
        command: &str,
        line: usize,
        start: Option<Stamp>,
    ) -> Option<usize> {
        let index = self.all.len();
        let launch = reviewer_launch(command, line)?;
        self.all.push(Launch { start, ..launch });
        self.calls.insert(call_id.into(), index);
        Some(index)
    }

    /// Follow a `read_bash` call on a shell that belongs to a launch.
    pub fn read(&mut self, call_id: &str, shell: &str) {
        if let Some(&index) = self.shells.get(shell) {
            self.calls.insert(call_id.into(), index);
        }
    }

    pub fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    pub fn has_shells(&self) -> bool {
        !self.shells.is_empty()
    }

    /// Consume a completion; returns the child session ID once it is verified.
    pub fn complete(
        &mut self,
        call_id: &str,
        output: Option<&str>,
        end: Option<Stamp>,
    ) -> Option<String> {
        let index = self.calls.remove(call_id)?;
        self.all[index].end = end;
        let output = output?;
        let footer = output.trim_end().rsplit('\n').next()?;
        let shell = re!(
            r"\A<(?:command (?:started in background )?with shellId: |shellId: )([\w.-]+)(?: [^<>]*)?>\z"
        )
        .captures(footer)
        .or_else(|| re!(r"\A<command with shellId: ([\w.-]+) is still running").captures(footer))?;
        if !footer.contains("completed with exit code") {
            self.shells.insert(shell[1].into(), index);
            self.all[index].end = None;
            return None;
        }
        self.shells.remove(&shell[1]);
        let launch = &mut self.all[index];
        let resume = re!(&format!(
            r"(?m)^Resume\s+copilot --resume=({SESSION_ID})(?:\s|$)"
        ));
        let ids: HashSet<String> = resume
            .captures_iter(output)
            .map(|found| found[1].to_string())
            .collect();
        if ids.len() == 1 && (launch.session.is_empty() || ids.contains(&launch.session)) {
            launch.session = ids.into_iter().next()?;
            launch.verified = true;
        } else {
            launch.disputed = !ids.is_empty();
            launch.verified = ids.is_empty()
                && !launch.chained
                && footer.ends_with(" completed with exit code 0>")
                && !launch.session.is_empty();
        }
        launch.verified.then(|| launch.session.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checker {
    Prettier,
    RuffCheck,
    RuffFormat,
}

impl Checker {
    pub fn kind(self) -> &'static str {
        match self {
            Checker::RuffCheck => "Lint",
            Checker::Prettier | Checker::RuffFormat => "Formatting",
        }
    }

    fn invocation(self) -> &'static Pattern {
        match self {
            Checker::Prettier => {
                re!(r"\A((?:pnpm (?:--filter [\w@/.-]+ )?exec )?prettier --check) (.+)\z")
            }
            Checker::RuffCheck => {
                re!(r"\A((?:(?:[\w./-]+/)?python\d* -m )?(?:[\w./-]+/)?ruff check) (.+)\z")
            }
            Checker::RuffFormat => {
                re!(r"\A((?:(?:[\w./-]+/)?python\d* -m )?(?:[\w./-]+/)?ruff format --check) (.+)\z")
            }
        }
    }

    pub fn failure(self) -> &'static Pattern {
        match self {
            Checker::Prettier => re!(r"(?m)^\[warn\] Code style issues found(?: in \d+ files?)?"),
            Checker::RuffCheck => re!(r"(?m)^Found \d+ errors?\."),
            Checker::RuffFormat => re!(r"(?m)^Would reformat:"),
        }
    }

    pub fn success(self) -> &'static Pattern {
        match self {
            Checker::Prettier => re!(r"(?m)^All matched files use Prettier code style!$"),
            Checker::RuffCheck => re!(r"(?m)^All checks passed!$"),
            Checker::RuffFormat => re!(r"(?m)^\d+ files? already formatted$"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Check {
    pub words: Vec<String>,
    pub checker: Checker,
    pub can_pass: bool,
}

/// Recognise literal checker invocations, including a final check in an `&&` chain.
pub fn check_scopes(command: &str) -> Vec<Check> {
    let mut checks: Vec<Check> = Vec::new();
    if re!(r"[\n`$(){}]|(?:^|[\s;&|])(?:cd|pushd|popd|export|source|alias)\s").is_match(command) {
        return checks;
    }
    // Only accept quotes around literal path components, never shell syntax.
    let unquoted =
        re!(r#"'[\w./@\[\]-]+'|"[\w./@\[\]-]+""#).replace_all(command, |_| "path".into());
    if unquoted.contains(['\'', '"']) {
        return checks;
    }
    let can_pass = re!(r"\A[\w./@ \[\]=-]+\z").is_match(&unquoted.replace("&&", " "));
    for segment in command.split("&&") {
        // A semicolon or pipe can mask an earlier check's status. Never use that
        // segment as passing evidence, but retain an identifiable failing checker.
        let tail = segment.rsplit(';').next().unwrap_or("").trim();
        if !re!(r#"\A[\w./@'"\[\] =-]+\z"#).is_match(tail) {
            continue;
        }
        let Some(words) = split(tail, false) else {
            continue;
        };
        let joined = words.join(" ");
        for checker in [Checker::Prettier, Checker::RuffCheck, Checker::RuffFormat] {
            let Some(found) = checker.invocation().captures(&joined) else {
                continue;
            };
            let targets = &words[found[1].split_whitespace().count()..];
            let literal = |word: &String| re!(r"\A[\w./\[\]-]+\.\w+\z").is_match(word);
            if targets.iter().all(literal) {
                checks.retain(|check| check.words != words);
                checks.push(Check {
                    words: words.clone(),
                    checker,
                    can_pass,
                });
            }
        }
    }
    checks
}

/// How a command is joined to the one after it.
#[derive(Clone, Copy, PartialEq)]
enum Join {
    And,
    Or,
    Pipe,
    Next,
    Background,
}

/// What a script's exit code says about one of its commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitMeaning {
    /// Zero means that the command succeeded.
    pub success: bool,
    /// Anything else means that the command failed, unless the output has an
    /// error from a command such as `cd`.
    pub failure: bool,
}

/// The simple commands in a script, and what its exit code says about each.
/// Quoted text is kept together, and nothing after a here-document is read.
pub fn commands(script: &str) -> Vec<(Vec<String>, ExitMeaning)> {
    let mut parts: Vec<(Vec<String>, Join)> = Vec::new();
    let (mut words, mut word) = (Vec::new(), String::new());
    let mut quote = None;
    let mut truncated = false;
    let (mut compound, mut hidden) = (false, false);
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && quote != Some('\'') {
            if let Some(next) = chars.next().filter(|&next| next != '\n') {
                word.push(next);
            }
            continue;
        }
        if quote.is_some() {
            if quote == Some(c) {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        let twice = chars.peek() == Some(&c);
        let join = match c {
            '\'' | '"' => {
                quote = Some(c);
                continue;
            }
            '#' if word.is_empty() => {
                while chars.next_if(|&next| next != '\n').is_some() {}
                continue;
            }
            '<' if twice => {
                truncated = true;
                break;
            }
            '&' if twice => Join::And,
            '|' if twice => Join::Or,
            '|' => Join::Pipe,
            // `2>&1` and `&>file` redirect rather than separate commands.
            '&' if word.ends_with(['>', '<']) || chars.peek() == Some(&'>') => {
                word.push(c);
                continue;
            }
            '&' => Join::Background,
            ';' | '\n' => Join::Next,
            '(' | '`' => {
                compound = true;
                // `$(…)`, `<(…)` and `f()` hide the exit code of what they run.
                hidden |= c == '`' || !word.is_empty();
                continue;
            }
            ')' => continue,
            _ if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                continue;
            }
            _ => {
                word.push(c);
                continue;
            }
        };
        if matches!(join, Join::And | Join::Or) {
            chars.next();
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if !words.is_empty() {
            parts.push((std::mem::take(&mut words), join));
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        parts.push((words, Join::Next));
    }

    if truncated {
        // Stands for whatever follows the here-document.
        parts.push((vec!["<<".into()], Join::Next));
    }
    // Groups, conditions and loops aren't parsed, so inside a script that has
    // them only an unbroken `&&` list shows that every command ran and succeeded.
    compound |= parts.iter().any(|(words, _)| {
        matches!(
            words[0].as_str(),
            "{" | "if" | "for" | "while" | "until" | "case" | "select" | "function"
        )
    });
    let last = parts.len().saturating_sub(1);
    hidden |= compound && parts[..last].iter().any(|(_, join)| *join != Join::And);
    let meaning = |index| {
        if hidden {
            ExitMeaning {
                success: false,
                failure: false,
            }
        } else {
            exit_meaning(&parts, index, compound)
        }
    };
    let meanings: Vec<_> = (0..parts.len()).map(meaning).collect();
    parts
        .into_iter()
        .map(|(words, _)| words)
        .zip(meanings)
        .collect()
}

/// Whether a word sends error messages somewhere other than the output.
fn hides_errors(word: &str) -> bool {
    word != "2>&1"
        && ["2>", "&>", ">&"]
            .iter()
            .any(|start| word.starts_with(start))
}

fn exit_meaning(parts: &[(Vec<String>, Join)], index: usize, compound: bool) -> ExitMeaning {
    // Shell options apply only to the commands after `set`.
    let (mut stops, mut pipefail) = (false, false);
    let mut may_skip = false;
    for (at, (words, join)) in parts[..index].iter().enumerate() {
        if matches!(words[0].as_str(), "exit" | "return" | "exec") {
            let code = words.get(1).and_then(|code| code.parse::<u8>().ok());
            may_skip |= code.unwrap_or(0) == 0;
        }
        if words[0] != "set" {
            continue;
        }
        let certain = (at == 0 || matches!(parts[at - 1].1, Join::Next | Join::Background))
            && matches!(join, Join::Next | Join::And);
        for pair in words.windows(2) {
            let on = certain && !pair[0].starts_with('+');
            match pair[1].as_str() {
                "pipefail" => pipefail = on,
                "errexit" => stops = on,
                word if word.starts_with('-') && word.contains('e') => stops = certain,
                word if word.starts_with('+') && word.contains('e') => stops = false,
                _ => {}
            }
        }
    }
    let joins = parts[..index].iter().rev().map(|(_, join)| *join);
    let before = joins.into_iter().find(|join| *join != Join::Pipe);
    let mut success = !may_skip && before != Some(Join::Or);
    let mut in_list = before == Some(Join::And);
    let last = parts.len() - 1;
    for (at, (_, join)) in parts.iter().enumerate().skip(index) {
        match join {
            Join::Background => success = false,
            _ if at == last => {}
            Join::And => {
                in_list = true;
                continue;
            }
            Join::Pipe if pipefail => continue,
            // `set -e` ignores a failure before the last command of an `&&` list.
            Join::Next if stops && !in_list => {}
            _ => success = false,
        }
        break;
    }
    // These rarely fail, and print an error when they do. `head` isn't one of
    // them, because it can stop the command that it reads from.
    let minor = |words: &[String]| {
        matches!(
            words[0].as_str(),
            "cd" | "set" | "export" | "echo" | "tail" | "tee" | "cat"
        ) && !words.iter().any(|word| hides_errors(word))
    };
    // A redirect after a group applies to every command in it.
    let redirected = |(words, _): &(Vec<String>, Join)| {
        words
            .iter()
            .any(|word| word.contains('>') && word != "2>&1")
    };
    let visible = !compound || !parts.iter().any(redirected);
    let mut others = parts.iter().enumerate().filter(|(at, _)| *at != index);
    ExitMeaning {
        success,
        failure: success && visible && others.all(|(_, (words, _))| minor(words)),
    }
}
