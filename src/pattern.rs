//! A small backtracking regular expression engine.
//!
//! It covers what the patterns in this crate use: literals, `.`, classes,
//! `\w \d \s \b \A \z`, `^`, `$`, groups, alternation, greedy and lazy
//! repetition, and the leading flags `(?m)` and `(?i)`. Patterns are constants,
//! so an unsupported one panics the first time that it is used.

use std::iter::Peekable;
use std::ops::{Index, Range};
use std::str::Chars;

/// A pattern compiled once, on first use.
macro_rules! re {
    ($pattern:expr) => {{
        static RE: std::sync::LazyLock<$crate::pattern::Pattern> =
            std::sync::LazyLock::new(|| $crate::pattern::Pattern::new($pattern));
        &*RE
    }};
}
pub(crate) use re;

#[derive(Debug)]
enum Set {
    Char(char),
    Range(char, char),
    Word,
    Digit,
    Space,
}

#[derive(Debug)]
enum Node {
    Char(char),
    Any,
    Class {
        sets: Vec<Set>,
        negated: bool,
    },
    TextStart,
    TextEnd,
    LineStart,
    LineEnd,
    WordBoundary,
    Group {
        branches: Vec<Vec<Node>>,
        capture: Option<usize>,
    },
    Repeat {
        node: Box<Node>,
        min: usize,
        max: usize,
        lazy: bool,
    },
}

#[derive(Debug)]
pub struct Pattern {
    root: Node,
    groups: usize,
    ignore_case: bool,
}

pub struct Captures<'t> {
    text: &'t str,
    groups: Vec<Option<Range<usize>>>,
}

impl<'t> Captures<'t> {
    pub fn get(&self, group: usize) -> Option<&'t str> {
        let range = self.groups.get(group)?.clone()?;
        Some(&self.text[range])
    }
}

/// Groups that did not take part in the match read as empty text.
impl Index<usize> for Captures<'_> {
    type Output = str;

    fn index(&self, group: usize) -> &str {
        self.get(group).unwrap_or("")
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Set {
    fn contains(&self, c: char) -> bool {
        match *self {
            Set::Char(set) => c == set,
            Set::Range(from, to) => (from..=to).contains(&c),
            Set::Word => is_word(c),
            Set::Digit => c.is_numeric() && (c.is_ascii_digit() || !c.is_ascii()),
            Set::Space => c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c),
        }
    }
}

struct Parser<'p> {
    pattern: &'p str,
    chars: Peekable<Chars<'p>>,
    groups: usize,
    multi_line: bool,
}

impl Parser<'_> {
    fn unsupported(&self) -> ! {
        panic!("unsupported pattern: {}", self.pattern)
    }

    fn next(&mut self) -> char {
        self.chars.next().unwrap_or_else(|| self.unsupported())
    }

    fn branches(&mut self) -> Vec<Vec<Node>> {
        let mut branches = vec![Vec::new()];
        while let Some(&c) = self.chars.peek() {
            if c == ')' {
                break;
            }
            self.chars.next();
            if c == '|' {
                branches.push(Vec::new());
                continue;
            }
            let node = self.atom(c);
            let node = self.repeat(node);
            branches.last_mut().unwrap().push(node);
        }
        branches
    }

    fn atom(&mut self, c: char) -> Node {
        match c {
            '.' => Node::Any,
            '^' if self.multi_line => Node::LineStart,
            '^' => Node::TextStart,
            '$' if self.multi_line => Node::LineEnd,
            '$' => Node::TextEnd,
            '[' => self.class(),
            '(' => self.group(),
            '\\' => match self.next() {
                'A' => Node::TextStart,
                'z' => Node::TextEnd,
                'b' => Node::WordBoundary,
                escaped => match self.escape(escaped) {
                    Set::Char(c) => Node::Char(c),
                    set => Node::Class {
                        sets: vec![set],
                        negated: false,
                    },
                },
            },
            _ => Node::Char(c),
        }
    }

    fn escape(&self, c: char) -> Set {
        match c {
            'w' => Set::Word,
            'd' => Set::Digit,
            's' => Set::Space,
            'n' => Set::Char('\n'),
            _ if !c.is_alphanumeric() => Set::Char(c),
            _ => self.unsupported(),
        }
    }

    fn class(&mut self) -> Node {
        let negated = self.chars.next_if_eq(&'^').is_some();
        let mut sets = Vec::new();
        loop {
            let set = match self.next() {
                ']' => return Node::Class { sets, negated },
                '\\' => {
                    let escaped = self.next();
                    self.escape(escaped)
                }
                c => Set::Char(c),
            };
            let Set::Char(from) = set else {
                sets.push(set);
                continue;
            };
            let mut ahead = self.chars.clone();
            if ahead.next() == Some('-') && ahead.next().is_some_and(|c| c != ']') {
                self.chars.next();
                sets.push(Set::Range(from, self.next()));
            } else {
                sets.push(set);
            }
        }
    }

    fn group(&mut self) -> Node {
        let capture = if self.chars.next_if_eq(&'?').is_some() {
            if self.next() != ':' {
                self.unsupported();
            }
            None
        } else {
            self.groups += 1;
            Some(self.groups)
        };
        let branches = self.branches();
        if self.next() != ')' {
            self.unsupported();
        }
        Node::Group { branches, capture }
    }

    fn repeat(&mut self, node: Node) -> Node {
        let (min, max) = match self.chars.peek() {
            Some('*') => (0, usize::MAX),
            Some('+') => (1, usize::MAX),
            Some('?') => (0, 1),
            Some('{') => {
                self.chars.next();
                let mut count = 0;
                while let Some(digit) = self.chars.peek().and_then(|c| c.to_digit(10)) {
                    count = count * 10 + digit as usize;
                    self.chars.next();
                }
                if self.chars.peek() != Some(&'}') {
                    self.unsupported();
                }
                (count, count)
            }
            _ => return node,
        };
        self.chars.next();
        Node::Repeat {
            node: Box::new(node),
            min,
            max,
            lazy: self.chars.next_if_eq(&'?').is_some(),
        }
    }
}

struct Matcher<'a> {
    text: &'a str,
    ignore_case: bool,
    groups: Vec<Option<Range<usize>>>,
}

/// What remains to be matched after the current node.
type Rest<'r, 'a> = &'r mut dyn FnMut(&mut Matcher<'a>, usize) -> bool;

impl<'a> Matcher<'a> {
    fn before(&self, at: usize) -> Option<char> {
        self.text[..at].chars().next_back()
    }

    fn after(&self, at: usize) -> Option<char> {
        self.text[at..].chars().next()
    }

    /// Match one character, returning where it ends.
    fn single(&self, node: &Node, at: usize) -> Option<usize> {
        let c = self.after(at)?;
        let matched = match node {
            Node::Any => c != '\n',
            Node::Char(want) if self.ignore_case => want.to_lowercase().eq(c.to_lowercase()),
            Node::Char(want) => *want == c,
            Node::Class { sets, negated } => sets.iter().any(|set| set.contains(c)) != *negated,
            _ => false,
        };
        matched.then(|| at + c.len_utf8())
    }

    fn sequence(&mut self, nodes: &[Node], at: usize, rest: Rest<'_, 'a>) -> bool {
        match nodes.split_first() {
            None => rest(self, at),
            Some((node, nodes)) => self.node(node, at, &mut |matcher, at| {
                matcher.sequence(nodes, at, rest)
            }),
        }
    }

    fn node(&mut self, node: &Node, at: usize, rest: Rest<'_, 'a>) -> bool {
        let holds = match node {
            Node::TextStart => at == 0,
            Node::TextEnd => at == self.text.len(),
            Node::LineStart => matches!(self.before(at), None | Some('\n')),
            Node::LineEnd => matches!(self.after(at), None | Some('\n')),
            Node::WordBoundary => {
                self.before(at).is_some_and(is_word) != self.after(at).is_some_and(is_word)
            }
            Node::Group { branches, capture } => {
                return branches.iter().any(|branch| {
                    self.sequence(branch, at, &mut |matcher, end| {
                        let Some(group) = *capture else {
                            return rest(matcher, end);
                        };
                        let previous = matcher.groups[group].replace(at..end);
                        rest(matcher, end) || {
                            matcher.groups[group] = previous;
                            false
                        }
                    })
                });
            }
            Node::Repeat {
                node,
                min,
                max,
                lazy,
            } => {
                return match **node {
                    Node::Group { .. } => self.repeat(node, *min, *max, *lazy, at, rest),
                    _ => self.repeat_single(node, *min, *max, *lazy, at, rest),
                };
            }
            single => return self.single(single, at).is_some_and(|end| rest(self, end)),
        };
        holds && rest(self, at)
    }

    /// Repeat a one-character node without recursion, so long text is safe.
    fn repeat_single(
        &mut self,
        node: &Node,
        min: usize,
        max: usize,
        lazy: bool,
        start: usize,
        rest: Rest<'_, 'a>,
    ) -> bool {
        let (mut at, mut count) = (start, 0);
        loop {
            if lazy && count >= min && rest(self, at) {
                return true;
            }
            match self.single(node, at) {
                Some(end) if count < max => at = end,
                _ => break,
            }
            count += 1;
        }
        if lazy {
            return false;
        }
        while count >= min {
            if rest(self, at) {
                return true;
            }
            let Some(c) = self.before(at).filter(|_| count > 0) else {
                return false;
            };
            at -= c.len_utf8();
            count -= 1;
        }
        false
    }

    fn repeat(
        &mut self,
        node: &Node,
        min: usize,
        max: usize,
        lazy: bool,
        at: usize,
        rest: Rest<'_, 'a>,
    ) -> bool {
        if lazy && min == 0 && rest(self, at) {
            return true;
        }
        let more = max > 0
            && self.node(node, at, &mut |matcher, end| {
                end > at
                    && matcher.repeat(
                        node,
                        min.saturating_sub(1),
                        max.saturating_sub(1),
                        lazy,
                        end,
                        rest,
                    )
            });
        more || !lazy && min == 0 && rest(self, at)
    }
}

impl Pattern {
    pub fn new(pattern: &str) -> Self {
        let (mut body, mut multi_line, mut ignore_case) = (pattern, false, false);
        if let Some(rest) = body.strip_prefix("(?m)") {
            (body, multi_line) = (rest, true);
        } else if let Some(rest) = body.strip_prefix("(?i)") {
            (body, ignore_case) = (rest, true);
        }
        let mut parser = Parser {
            pattern,
            chars: body.chars().peekable(),
            groups: 0,
            multi_line,
        };
        let branches = parser.branches();
        if parser.chars.next().is_some() {
            parser.unsupported();
        }
        Pattern {
            root: Node::Group {
                branches,
                capture: Some(0),
            },
            groups: parser.groups + 1,
            ignore_case,
        }
    }

    fn find_at<'t>(&self, text: &'t str, start: usize) -> Option<Captures<'t>> {
        let mut matcher = Matcher {
            text,
            ignore_case: self.ignore_case,
            groups: vec![None; self.groups],
        };
        // A pattern that is anchored to the start cannot match later.
        let anchored = matches!(&self.root, Node::Group { branches, .. }
            if branches.iter().all(|branch| matches!(branch.first(), Some(Node::TextStart))));
        for (offset, _) in text[start..]
            .char_indices()
            .chain([(text.len() - start, ' ')])
        {
            let at = start + offset;
            if anchored && at > 0 {
                return None;
            }
            if matcher.node(&self.root, at, &mut |_, _| true) {
                return Some(Captures {
                    text,
                    groups: matcher.groups,
                });
            }
        }
        None
    }

    pub fn captures<'t>(&self, text: &'t str) -> Option<Captures<'t>> {
        self.find_at(text, 0)
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.captures(text).is_some()
    }

    /// The text of the first match.
    pub fn find<'t>(&self, text: &'t str) -> Option<&'t str> {
        self.captures(text)?.get(0)
    }

    /// Every match in order, without overlaps. Matches must not be empty.
    pub fn captures_iter<'t>(&self, text: &'t str) -> impl Iterator<Item = Captures<'t>> {
        let mut start = 0;
        std::iter::from_fn(move || {
            let found = self.find_at(text, start)?;
            let end = found.groups[0].as_ref()?.end;
            assert!(end > start, "empty match");
            start = end;
            Some(found)
        })
    }

    pub fn replace_all(&self, text: &str, with: impl Fn(&Captures) -> String) -> String {
        let mut out = String::new();
        let mut from = 0;
        for found in self.captures_iter(text) {
            if let Some(range) = &found.groups[0] {
                out.push_str(&text[from..range.start]);
                out.push_str(&with(&found));
                from = range.end;
            }
        }
        out + &text[from..]
    }
}

#[cfg(test)]
mod tests {
    use super::Pattern;

    #[test]
    fn matches_like_a_conventional_engine() {
        let find = |pattern: &str, text: &str| Pattern::new(pattern).find(text).map(String::from);
        assert_eq!(find(r"(?m)^b+$", "a\nbb\nc").as_deref(), Some("bb"));
        assert_eq!(
            find(r"\bexit (-?\d+)\b", "exits, exit -12").as_deref(),
            Some("exit -12")
        );
        assert_eq!(
            find(r"\*\*(.+?)\*\*", "**a** **b**").as_deref(),
            Some("**a**")
        );
        assert_eq!(find(r"[^\d.]{2}", "1é2ab").as_deref(), Some("ab"));
        assert_eq!(
            find(r"(?i)NOT found", "Not Found").as_deref(),
            Some("Not Found")
        );
        assert_eq!(find(r"\Aa(?:b|bc)d\z", "abcd").as_deref(), Some("abcd"));
        assert_eq!(find(r"a{3}", "aab"), None);
    }
}
