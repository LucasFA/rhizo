//! Splits Nix source into tokens, exactly as Nix's `lexer.l` does: at every
//! position the longest rule wins.

use crate::{Error, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Id(String),
    Int(i64),
    Float(f64),
    /// A keyword, operator or bracket.
    Sym(&'static str),
    /// `"`, both opening and closing.
    Quote,
    /// Literal text in a string or in a path, unescaped.
    Str(String),
    IndOpen,
    IndClose,
    /// Text in an indented string. `false` for an escape, which is no
    /// indentation even if it is a space.
    IndStr(String, bool),
    /// `./a`, `/a`, `a/b` or `~/a`. More text and interpolations may follow,
    /// up to `PathEnd`.
    Path(String),
    PathEnd,
    /// `<nixpkgs>`, without the brackets.
    SearchPath(String),
    Uri(String),
    Eof,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub span: Span,
}

/// Lines starting with `#:`, one under the other.
#[derive(Debug, Clone)]
pub struct TypeComment {
    /// From the first `#:` to the end of the last line.
    pub span: Span,
    /// Index of the token that follows.
    pub before: usize,
}

const KEYWORDS: [&str; 10] = ["if", "then", "else", "assert", "with", "let", "in", "rec", "inherit", "or"];
/// Longest first.
const SYMBOLS: [&str; 34] = [
    "...", "==", "!=", "<=", ">=", "&&", "||", "->", "//", "++", "<|", "|>", "${", "=", "<", ">", "!", "?",
    ":", ";", ",", ".", "@", "+", "-", "*", "/", "(", ")", "[", "]", "{", "}", "|",
];

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Code,
    Str,
    IndStr,
    /// After a piece of a path; `true` if it ended in a slash.
    Path(bool),
}

pub struct Lexer<'a> {
    src: &'a str,
    s: &'a [u8],
    pos: usize,
    modes: Vec<Mode>,
    pub tokens: Vec<Token>,
    pub comments: Vec<TypeComment>,
}

fn is_path_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"._-+".contains(&c)
}

fn is_id_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"_'-".contains(&c)
}

/// How many bytes at the start of `s` satisfy `f`.
fn run(s: &[u8], f: impl Fn(u8) -> bool) -> usize {
    s.iter().position(|c| !f(*c)).unwrap_or(s.len())
}

/// Length of `(/{PATH_CHAR}+)+/?` at the start of `s`, or 0.
fn path_tail(s: &[u8]) -> usize {
    let mut n = 0;
    while s.get(n) == Some(&b'/') {
        match run(&s[n + 1..], is_path_char) {
            0 => break,
            k => n += 1 + k,
        }
    }
    if n > 0 && s.get(n) == Some(&b'/') { n + 1 } else { n }
}

fn path(s: &[u8]) -> usize {
    let head = run(s, is_path_char);
    match path_tail(&s[head..]) {
        0 => 0,
        k => head + k,
    }
}

/// Length of `{PATH_CHAR}*/`, or 0.
fn path_segment(s: &[u8]) -> usize {
    let head = run(s, is_path_char);
    if s.get(head) == Some(&b'/') { head + 1 } else { 0 }
}

fn uri(s: &[u8]) -> usize {
    if !s.first().is_some_and(u8::is_ascii_alphabetic) {
        return 0;
    }
    let scheme = run(s, |c| c.is_ascii_alphanumeric() || b"+-.".contains(&c));
    if s.get(scheme) != Some(&b':') {
        return 0;
    }
    match run(&s[scheme + 1..], |c| c.is_ascii_alphanumeric() || b"%/?:@&=+$,-_.!~*'".contains(&c)) {
        0 => 0,
        k => scheme + 1 + k,
    }
}

fn float(s: &[u8]) -> usize {
    let digits = |s: &[u8]| run(s, |c| c.is_ascii_digit());
    let int = digits(s);
    if s.get(int) != Some(&b'.') {
        return 0;
    }
    let frac = digits(&s[int + 1..]);
    let ok = match int {
        0 => frac > 0,
        _ if s[0] == b'0' => int == 1 && frac > 0,
        _ => true,
    };
    if !ok {
        return 0;
    }
    let n = int + 1 + frac;
    if !matches!(s.get(n), Some(b'e' | b'E')) {
        return n;
    }
    let sign = usize::from(matches!(s.get(n + 1), Some(b'+' | b'-')));
    match digits(&s[n + 1 + sign..]) {
        0 => n,
        k => n + 1 + sign + k,
    }
}

fn search_path(s: &[u8]) -> usize {
    if s.first() != Some(&b'<') {
        return 0;
    }
    let mut n = 1;
    loop {
        match run(&s[n..], is_path_char) {
            0 => return 0,
            k => n += k,
        }
        match s.get(n) {
            Some(b'/') => n += 1,
            Some(b'>') => return n + 1,
            _ => return 0,
        }
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(c) => out.push(c),
                None => {}
            },
            '\r' => {
                out.push('\n');
                it.next_if_eq(&'\n');
            }
            c => out.push(c),
        }
    }
    out
}

impl<'a> Lexer<'a> {
    pub fn run(src: &'a str) -> Result<Self, Error> {
        let mut l = Lexer {
            src,
            s: src.as_bytes(),
            pos: 0,
            modes: vec![Mode::Code],
            tokens: vec![],
            comments: vec![],
        };
        loop {
            match *l.modes.last().expect("the bottom mode is never popped") {
                Mode::Code => l.code()?,
                Mode::Str => l.string()?,
                Mode::IndStr => l.indented()?,
                Mode::Path(slash) => l.in_path(slash)?,
            }
            if l.pos >= l.s.len() && l.modes.len() == 1 {
                l.push(Tok::Eof, 0);
                return Ok(l);
            }
        }
    }

    fn rest(&self) -> &'a [u8] {
        &self.s[self.pos..]
    }

    fn error<T>(&self, len: usize, message: impl Into<String>) -> Result<T, Error> {
        let end = (self.pos + len).min(self.s.len());
        Err(Error { span: Span::new(self.pos, end), message: message.into() })
    }

    fn push(&mut self, tok: Tok, len: usize) {
        self.tokens.push(Token { tok, span: Span::new(self.pos, self.pos + len) });
        self.pos += len;
    }

    fn text(&self, len: usize) -> &'a str {
        &self.src[self.pos..self.pos + len]
    }

    /// Whitespace and comments.
    fn skip(&mut self) {
        loop {
            let s = self.rest();
            match s.first() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => self.pos += 1,
                Some(b'#') => {
                    let len = run(s, |c| c != b'\n' && c != b'\r');
                    if s.starts_with(b"#:") {
                        self.type_comment(len);
                    }
                    self.pos += len;
                }
                Some(b'/') if s.starts_with(b"/*") => {
                    // Without an end it is no comment, but a `/`.
                    let Some(n) = self.src[self.pos + 2..].find("*/") else { return };
                    self.pos += n + 4;
                }
                _ => return,
            }
        }
    }

    fn type_comment(&mut self, len: usize) {
        let (span, before) = (Span::new(self.pos, self.pos + len), self.tokens.len());
        if let Some(last) = self.comments.last_mut() {
            // Only a line break and indentation between them: one comment.
            let between = &self.src[last.span.end as usize..self.pos];
            let one_line = between.matches('\n').count() == 1 && between.trim().is_empty();
            if one_line && last.before == before {
                last.span.end = span.end;
                return;
            }
        }
        self.comments.push(TypeComment { span, before });
    }

    fn code(&mut self) -> Result<(), Error> {
        self.skip();
        let s = self.rest();
        let Some(&c) = s.first() else {
            if self.modes.len() > 1 {
                return self.error(0, "unexpected end of file");
            }
            return Ok(());
        };
        let id = if c.is_ascii_alphabetic() || c == b'_' { run(s, is_id_char) } else { 0 };
        let int = run(s, |c| c.is_ascii_digit());
        let home = if c == b'~' { path_tail(&s[1..]) } else { 0 };
        let home = if home > 0 { home + 1 } else { 0 };
        // A path that starts with an interpolation after its first slash.
        let segment = if s.starts_with(b"~/") { 2 } else { path_segment(s) };
        let segment = if segment > 0 && s[segment..].starts_with(b"${") { segment } else { 0 };
        let symbol = SYMBOLS.into_iter().find(|p| s.starts_with(p.as_bytes()));
        // In the order of Nix's rules: of equally long ones the first wins.
        let candidates = [
            symbol.map_or(0, str::len),
            id,
            int,
            float(s),
            if segment > 0 { segment + 2 } else { 0 },
            path(s),
            home,
            search_path(s),
            uri(s),
        ];
        let mut best = 0;
        for (i, n) in candidates.iter().enumerate() {
            if *n > candidates[best] {
                best = i;
            }
        }
        let len = candidates[best];
        if s.starts_with(b"''") {
            let spaces = run(&s[2..], |c| c == b' ');
            let line = s.get(2 + spaces) == Some(&b'\n');
            self.push(Tok::IndOpen, if line { 3 + spaces } else { 2 });
            self.modes.push(Mode::IndStr);
        } else if c == b'"' {
            self.push(Tok::Quote, 1);
            self.modes.push(Mode::Str);
        } else if len == 0 {
            let c = self.src[self.pos..].chars().next().unwrap_or_default();
            return self.error(c.len_utf8(), format!("unexpected character {c:?}"));
        } else {
            let text = self.text(len);
            match best {
                0 => {
                    let symbol = symbol.expect("the longest");
                    match symbol {
                        "{" | "${" => self.modes.push(Mode::Code),
                        "}" if self.modes.len() > 1 => {
                            self.modes.pop();
                        }
                        _ => {}
                    }
                    self.push(Tok::Sym(symbol), len);
                }
                1 => match KEYWORDS.into_iter().find(|k| *k == text) {
                    Some(k) => self.push(Tok::Sym(k), len),
                    None => self.push(Tok::Id(text.into()), len),
                },
                2 => match text.parse() {
                    Ok(n) => self.push(Tok::Int(n), len),
                    Err(_) => return self.error(len, format!("invalid integer '{text}'")),
                },
                3 => match text.parse::<f64>() {
                    Ok(n) if n.is_finite() => self.push(Tok::Float(n), len),
                    _ => return self.error(len, format!("invalid float '{text}'")),
                },
                4..=6 => {
                    let len = if best == 4 { segment } else { len };
                    let text = self.text(len);
                    self.push(Tok::Path(text.into()), len);
                    self.modes.push(Mode::Path(text.ends_with('/')));
                }
                7 => self.push(Tok::SearchPath(text[1..len - 1].into()), len),
                _ => self.push(Tok::Uri(text.into()), len),
            }
        }
        Ok(())
    }

    /// `${` in a string or path.
    fn interpolation(&mut self) {
        self.push(Tok::Sym("${"), 2);
        self.modes.push(Mode::Code);
    }

    fn string(&mut self) -> Result<(), Error> {
        let s = self.rest();
        let mut n = 0;
        while n < s.len() {
            n += match (s[n], s.get(n + 1), s.get(n + 2)) {
                (b'"', ..) | (b'$', Some(b'{'), _) => break,
                (b'$', Some(b'"'), _) => 1,
                (b'$', Some(b'\\'), Some(_)) => 2 + self.char_len(self.pos + n + 2),
                (b'$', Some(b'\\') | None, _) | (b'\\', None, _) => return self.unterminated(),
                (b'\\' | b'$', Some(_), _) => 1 + self.char_len(self.pos + n + 1),
                _ => 1,
            };
        }
        if n > 0 {
            let text = unescape(self.text(n));
            self.push(Tok::Str(text), n);
        }
        match self.rest().first() {
            None => self.unterminated(),
            Some(b'"') => {
                self.push(Tok::Quote, 1);
                self.modes.pop();
                Ok(())
            }
            Some(_) => {
                self.interpolation();
                Ok(())
            }
        }
    }

    fn unterminated(&self) -> Result<(), Error> {
        let open = self.tokens.iter().rfind(|t| matches!(t.tok, Tok::Quote | Tok::IndOpen));
        let span = open.map_or(Span::new(self.pos, self.pos), |t| t.span);
        Err(Error { span, message: "this string has no end".into() })
    }

    fn char_len(&self, at: usize) -> usize {
        self.src[at..].chars().next().map_or(1, char::len_utf8)
    }

    fn indented(&mut self) -> Result<(), Error> {
        let s = self.rest();
        // `([^$']|$[^{']|'[^'$])+`
        let mut n = 0;
        while n < s.len() {
            n += match (s[n], s.get(n + 1)) {
                (b'$', Some(b'{' | b'\'') | None) | (b'\'', Some(b'\'' | b'$') | None) => break,
                (b'$' | b'\'', Some(_)) => 1 + self.char_len(self.pos + n + 1),
                _ => 1,
            };
        }
        if n > 0 {
            let text = self.text(n).into();
            self.push(Tok::IndStr(text, true), n);
            return Ok(());
        }
        match s {
            [] => return self.unterminated(),
            [b'$', b'{', ..] => self.interpolation(),
            [b'\'', b'\'', b'$', ..] => self.push(Tok::IndStr("$".into(), false), 3),
            [b'\'', b'\'', b'\'', ..] => self.push(Tok::IndStr("''".into(), false), 3),
            [b'\'', b'\'', b'\\', _, ..] => {
                let len = 3 + self.char_len(self.pos + 3);
                let text = unescape(&self.text(len)[2..]);
                self.push(Tok::IndStr(text, false), len);
            }
            [b'\'', b'\'', ..] => {
                self.push(Tok::IndClose, 2);
                self.modes.pop();
            }
            _ => self.push(Tok::IndStr(self.text(1).into(), false), 1),
        }
        Ok(())
    }

    fn in_path(&mut self, slash: bool) -> Result<(), Error> {
        let s = self.rest();
        let len = path(s).max(path_segment(s)).max(run(s, is_path_char));
        if s.starts_with(b"${") {
            *self.modes.last_mut().expect("in a path") = Mode::Path(false);
            self.interpolation();
        } else if len > 0 {
            let text = self.text(len);
            self.push(Tok::Str(text.into()), len);
            *self.modes.last_mut().expect("in a path") = Mode::Path(text.ends_with('/'));
        } else if slash {
            return self.error(0, "path has a trailing slash");
        } else {
            self.push(Tok::PathEnd, 0);
            self.modes.pop();
        }
        Ok(())
    }
}
