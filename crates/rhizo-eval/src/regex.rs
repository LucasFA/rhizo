//! POSIX extended regular expressions, as `std::regex` of libstdc++ matches
//! them. Nix uses that, and it isn't what POSIX says: `(a|ab)(c|bcd)` on
//! "abcd" gives "a" and "bcd". So this follows its algorithm: backtracking
//! that tries both sides of `|`, and takes the longest match, or the first of
//! those that are equally long.

/// Bytes that something matches.
type Set = Box<[bool; 256]>;

enum Node {
    Set(Set),
    /// A group with its number, from 1.
    Group(usize, Box<Node>),
    Seq(Vec<Node>),
    Or(Box<[Node; 2]>),
    /// At least, and at most or without end.
    Repeat(Box<Node>, u32, Option<u32>),
    Start,
    End,
}

enum Step {
    Set(Set, usize),
    Open(usize, usize),
    Close(usize, usize),
    /// Both, the first one first.
    Or(usize, usize),
    /// Again, or else on.
    Loop(usize, usize),
    Start(usize),
    End(usize),
    Accept,
}

pub struct Regex {
    steps: Vec<Step>,
    first: usize,
    groups: usize,
}

struct Parser<'p> {
    pattern: &'p [u8],
    at: usize,
    groups: usize,
}

/// `None` for an invalid pattern.
type Parsed = Option<Node>;

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.pattern.get(self.at).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.at += usize::from(hit);
        hit
    }

    fn alternatives(&mut self) -> Parsed {
        let mut node = self.sequence()?;
        while self.eat(b'|') {
            node = Node::Or(Box::new([node, self.sequence()?]));
        }
        Some(node)
    }

    fn sequence(&mut self) -> Parsed {
        let mut seq = Vec::new();
        while let Some(c) = self.peek() {
            self.at += 1;
            let atom = match c {
                b'^' | b'$' => {
                    seq.push(if c == b'^' { Node::Start } else { Node::End });
                    continue;
                }
                b'|' | b')' => {
                    self.at -= 1;
                    break;
                }
                b'*' | b'+' | b'?' | b'{' => return None,
                b'.' => set(|c| c != 0),
                b'(' => {
                    self.groups += 1;
                    let number = self.groups;
                    let inner = self.alternatives()?;
                    if !self.eat(b')') {
                        return None;
                    }
                    Node::Group(number, Box::new(inner))
                }
                b'[' => self.bracket()?,
                b'\\' => {
                    let c = self.peek().filter(|c| b".[\\()*+?{|^$".contains(c))?;
                    self.at += 1;
                    set(|x| x == c)
                }
                c => set(|x| x == c),
            };
            seq.push(self.repeats(atom)?);
        }
        Some(Node::Seq(seq))
    }

    fn repeats(&mut self, mut node: Node) -> Parsed {
        loop {
            let (min, max) = match self.peek() {
                Some(b'*') => (0, None),
                Some(b'+') => (1, None),
                Some(b'?') => (0, Some(1)),
                Some(b'{') => {
                    self.at += 1;
                    let min = self.number()?;
                    let max = if !self.eat(b',') {
                        Some(min)
                    } else if self.peek() == Some(b'}') {
                        None
                    } else {
                        Some(self.number()?)
                    };
                    if self.peek() != Some(b'}') || max.is_some_and(|max| max < min) {
                        return None;
                    }
                    (min, max)
                }
                _ => return Some(node),
            };
            self.at += 1;
            node = Node::Repeat(Box::new(node), min, max);
        }
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        // Libstdc++ also refuses to make more than 100,000 states.
        let n = std::str::from_utf8(&self.pattern[start..self.at]).ok()?.parse().ok()?;
        (n <= 10_000).then_some(n)
    }

    /// After the `[`.
    fn bracket(&mut self) -> Parsed {
        let not = self.eat(b'^');
        let mut has = [false; 256];
        // A character that may turn out to start a range.
        let mut last = None;
        let mut first = true;
        loop {
            let c = self.peek()?;
            self.at += 1;
            match c {
                b']' if !first => break,
                b'-' if !first => {
                    let next = self.peek()?;
                    let Some(from) = last else {
                        // Only at the end, after a range or class.
                        if next != b']' {
                            return None;
                        }
                        has[usize::from(b'-')] = true;
                        continue;
                    };
                    if next == b']' {
                        has[usize::from(b'-')] = true;
                        continue;
                    }
                    self.at += 1;
                    let to = match next {
                        b'[' => self.symbol()??,
                        c => c,
                    };
                    // Its characters are signed.
                    let (from, to) = (from as i8, to as i8);
                    if from > to {
                        return None;
                    }
                    (from..=to).for_each(|c| has[usize::from(c as u8)] = true);
                    last = None;
                }
                b'[' if self.peek() == Some(b':') => {
                    let class = class(self.until(b':')?)?;
                    (0..=255u8).filter(class).for_each(|c| has[usize::from(c)] = true);
                    last = None;
                }
                c => {
                    let c = if c == b'[' { self.symbol()?? } else { c };
                    has[usize::from(c)] = true;
                    last = Some(c);
                }
            }
            first = false;
        }
        Some(set(|c| has[usize::from(c)] != not))
    }

    /// What `[`, inside brackets, means: itself, or `[.a.]`, or `[=a=]`.
    #[allow(clippy::option_option)]
    fn symbol(&mut self) -> Option<Option<u8>> {
        let Some(kind @ (b'.' | b'=')) = self.peek() else { return Some(Some(b'[')) };
        match self.until(kind)? {
            [c] => Some(Some(*c)),
            _ => None,
        }
    }

    /// The name in `[:name:]`.
    fn until(&mut self, mark: u8) -> Option<&[u8]> {
        let rest = &self.pattern[self.at + 1..];
        let len = rest.windows(2).position(|w| w == [mark, b']'])?;
        self.at += len + 3;
        Some(&rest[..len])
    }
}

fn set(has: impl Fn(u8) -> bool) -> Node {
    Node::Set(Box::new(std::array::from_fn(|c| has(c as u8))))
}

fn class(name: &[u8]) -> Option<fn(&u8) -> bool> {
    Some(match name.to_ascii_lowercase().as_slice() {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"blank" => |c| matches!(c, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"digit" | b"d" => u8::is_ascii_digit,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"print" => |c| matches!(c, b' '..=b'~'),
        b"punct" => u8::is_ascii_punctuation,
        b"space" | b"s" => |c| matches!(c, b' ' | b'\t'..=b'\r'),
        b"upper" => u8::is_ascii_uppercase,
        b"w" => |c| c.is_ascii_alphanumeric() || *c == b'_',
        b"xdigit" => u8::is_ascii_hexdigit,
        _ => return None,
    })
}

impl Regex {
    pub fn new(pattern: &str) -> Option<Regex> {
        let mut parser = Parser { pattern: pattern.as_bytes(), at: 0, groups: 0 };
        let node = parser.alternatives()?;
        if parser.at < pattern.len() {
            return None;
        }
        let mut regex = Regex { steps: vec![Step::Accept], first: 0, groups: parser.groups };
        regex.first = regex.compile(&node, 0)?;
        Some(regex)
    }

    fn push(&mut self, step: Step) -> Option<usize> {
        self.steps.push(step);
        (self.steps.len() <= 100_000).then_some(self.steps.len() - 1)
    }

    /// The step that starts `node`, after which `next` follows.
    fn compile(&mut self, node: &Node, next: usize) -> Option<usize> {
        match node {
            Node::Set(set) => self.push(Step::Set(set.clone(), next)),
            Node::Group(n, inner) => {
                let close = self.push(Step::Close(*n, next))?;
                let inner = self.compile(inner, close)?;
                self.push(Step::Open(*n, inner))
            }
            Node::Seq(seq) => seq.iter().rev().try_fold(next, |next, node| self.compile(node, next)),
            Node::Or(sides) => {
                let (a, b) = (self.compile(&sides[0], next)?, self.compile(&sides[1], next)?);
                self.push(Step::Or(a, b))
            }
            Node::Repeat(node, min, max) => {
                let (mut start, mut min) = (next, *min);
                if let Some(max) = max {
                    for _ in min..*max {
                        let again = self.compile(node, start)?;
                        start = self.push(Step::Loop(again, next))?;
                    }
                } else {
                    let repeat = self.push(Step::Loop(0, next))?;
                    let again = self.compile(node, repeat)?;
                    self.steps[repeat] = Step::Loop(again, next);
                    // For `+`, the first time is part of the loop.
                    start = if min == 1 { again } else { repeat };
                    min -= u32::from(min == 1);
                }
                (0..min).try_fold(start, |next, _| self.compile(node, next))
            }
            Node::Start => self.push(Step::Start(next)),
            Node::End => self.push(Step::End(next)),
        }
    }

    /// The groups, if the pattern matches the whole text.
    pub fn matches<'t>(&self, text: &'t [u8]) -> Option<Vec<Option<&'t [u8]>>> {
        let run = self.run(text, 0, Mode { whole: true, not_first: false, not_empty: false })?;
        Some(run[1..].iter().map(|g| g.map(|(from, to)| &text[from..to])).collect())
    }

    /// Each match, from left to right: its range, and the groups.
    pub fn find_all(&self, text: &[u8]) -> Vec<Vec<Group>> {
        let mut found = Vec::new();
        let (mut at, mut mode) = (0, Mode { whole: false, not_first: false, not_empty: false });
        while let Some(groups) = self.search(text, at, mode) {
            let (from, to) = groups[0].expect("the whole match");
            found.push(groups);
            at = to;
            if from == to {
                if at == text.len() {
                    break;
                }
                // Something here that isn't empty, or else anything further on.
                if let Some(groups) = self.run(text, at, Mode { not_empty: true, ..mode }) {
                    at = groups[0].expect("the whole match").1;
                    found.push(groups);
                } else {
                    at += 1;
                }
            }
            mode.not_first = true;
        }
        found
    }

    fn search(&self, text: &[u8], start: usize, mode: Mode) -> Option<Vec<Group>> {
        (start..=text.len())
            .find_map(|at| self.run(text, at, Mode { not_first: mode.not_first || at > start, ..mode }))
    }

    fn run(&self, text: &[u8], start: usize, mode: Mode) -> Option<Vec<Group>> {
        let mut run = Run {
            steps: &self.steps,
            text,
            start,
            mode,
            open: vec![0; self.groups + 1],
            groups: vec![None; self.groups + 1],
            loops: vec![(0, 0); self.steps.len()],
            found: false,
            best: None,
        };
        run.go(self.first, start);
        let (end, mut groups) = run.best?;
        groups[0] = Some((start, end));
        Some(groups)
    }
}

/// Where it starts and ends.
type Group = Option<(usize, usize)>;

#[derive(Clone, Copy)]
struct Mode {
    /// Up to the end of the text.
    whole: bool,
    /// The start is not that of the text, for `^`.
    not_first: bool,
    not_empty: bool,
}

struct Run<'r> {
    steps: &'r [Step],
    text: &'r [u8],
    start: usize,
    mode: Mode,
    open: Vec<usize>,
    groups: Vec<Group>,
    /// Where each loop was last, and how often without getting further.
    loops: Vec<(usize, u8)>,
    found: bool,
    best: Option<(usize, Vec<Group>)>,
}

impl Run<'_> {
    fn go(&mut self, mut step: usize, mut at: usize) {
        loop {
            // Nothing can be longer.
            if self.best.as_ref().is_some_and(|(end, _)| *end == self.text.len()) {
                self.found = true;
                return;
            }
            match &self.steps[step] {
                Step::Set(set, next) => {
                    if !self.text.get(at).is_some_and(|c| set[usize::from(*c)]) {
                        return;
                    }
                    (step, at) = (*next, at + 1);
                }
                Step::Open(n, next) => {
                    let old = std::mem::replace(&mut self.open[*n], at);
                    // An earlier match of the group stays, up to its end.
                    let before = self.groups[*n];
                    if let Some((from, _)) = &mut self.groups[*n] {
                        *from = at;
                    }
                    self.go(*next, at);
                    self.open[*n] = old;
                    self.groups[*n] = before;
                    return;
                }
                Step::Close(n, next) => {
                    let old = self.groups[*n].replace((self.open[*n], at));
                    self.go(*next, at);
                    self.groups[*n] = old;
                    return;
                }
                Step::Or(a, b) => {
                    self.go(*a, at);
                    let found = std::mem::replace(&mut self.found, false);
                    self.go(*b, at);
                    self.found |= found;
                    return;
                }
                Step::Loop(again, next) => {
                    let old = self.loops[step];
                    // At the same place, twice is enough.
                    let count = if old.1 == 0 || old.0 != at { 0 } else { old.1 };
                    if count < 2 {
                        self.loops[step] = (at, count + 1);
                        self.go(*again, at);
                        self.loops[step] = old;
                    }
                    if self.found {
                        return;
                    }
                    step = *next;
                }
                Step::Start(next) => {
                    if at != self.start || self.mode.not_first {
                        return;
                    }
                    step = *next;
                }
                Step::End(next) => {
                    if at != self.text.len() {
                        return;
                    }
                    step = *next;
                }
                Step::Accept => {
                    let empty = self.mode.not_empty && at == self.start;
                    if !empty && (!self.mode.whole || at == self.text.len()) {
                        self.found = true;
                        if self.best.as_ref().is_none_or(|(end, _)| *end < at) {
                            self.best = Some((at, self.groups.clone()));
                        }
                    }
                    return;
                }
            }
        }
    }
}
