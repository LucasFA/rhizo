//! TOML 1.0, for `builtins.fromTOML`.

use crate::value::{Attr, Sym, Value};
use crate::{Error, Pos, R};
use std::collections::BTreeMap;

enum Node {
    Value(Value),
    Array(Vec<Node>),
    /// `[[name]]`
    Tables(Vec<Table>),
    Table(Table),
}

#[derive(Default)]
struct Table {
    entries: BTreeMap<String, Node>,
    how: How,
}

/// What made a table decides what may still add to it.
#[derive(Default, Clone, Copy, PartialEq)]
enum How {
    /// On the way to `[a.b]`.
    #[default]
    Implicit,
    Header,
    /// `a.b = 1`
    Dotted,
    /// `{ a = 1 }`
    Inline,
}

struct Parser<'t> {
    text: &'t str,
    at: usize,
}

type P<T> = Result<T, String>;

pub fn parse(text: &str) -> R {
    let mut parser = Parser { text, at: 0 };
    let table = parser.document().map_err(|e| {
        let (line, column) = rhizo_nix::position(text, parser.at as u32);
        Error::new(format!("while parsing TOML: {e} at line {line}, column {column}"))
    })?;
    Ok(table.value())
}

impl Table {
    fn value(self) -> Value {
        let attr = |(name, node): (String, Node)| Attr {
            name: Sym::new(&name),
            pos: Pos::NONE,
            value: node.value(),
        };
        Value::attrs(self.entries.into_iter().map(attr).collect())
    }

    fn insert(&mut self, path: &[String], node: Node) -> P<()> {
        let (last, path) = path.split_last().expect("a key has a name");
        let mut table = self;
        for name in path {
            let new = || Node::Table(Table { how: How::Dotted, ..Table::default() });
            table = match table.entries.entry(name.clone()).or_insert_with(new) {
                Node::Table(t) if t.how == How::Dotted => t,
                _ => return Err(format!("key '{name}' is already defined")),
            };
        }
        if table.entries.contains_key(last) {
            return Err(format!("key '{last}' is already defined"));
        }
        table.entries.insert(last.clone(), node);
        Ok(())
    }

    /// The table for `[path]` or `[[path]]`.
    fn header(&mut self, path: &[String], many: bool) -> P<&mut Table> {
        let (last, path) = path.split_last().expect("a key has a name");
        let mut table = self;
        for name in path {
            let new = || Node::Table(Table::default());
            table = match table.entries.entry(name.clone()).or_insert_with(new) {
                Node::Table(t) if t.how != How::Inline => t,
                Node::Tables(list) => list.last_mut().expect("never empty"),
                _ => return Err(format!("key '{name}' is already defined")),
            };
        }
        let new = || if many { Node::Tables(Vec::new()) } else { Node::Table(Table::default()) };
        match table.entries.entry(last.clone()).or_insert_with(new) {
            Node::Tables(list) if many => {
                list.push(Table { how: How::Header, ..Table::default() });
                Ok(list.last_mut().expect("just added"))
            }
            Node::Table(t) if !many && t.how == How::Implicit => {
                t.how = How::Header;
                Ok(t)
            }
            _ => Err(format!("key '{last}' is already defined")),
        }
    }
}

impl Node {
    fn value(self) -> Value {
        match self {
            Node::Value(v) => v,
            Node::Array(list) => Value::list(list.into_iter().map(Node::value).collect()),
            Node::Tables(list) => Value::list(list.into_iter().map(Table::value).collect()),
            Node::Table(t) => t.value(),
        }
    }
}

impl<'t> Parser<'t> {
    fn rest(&self) -> &'t str {
        &self.text[self.at..]
    }

    fn eat(&mut self, s: &str) -> bool {
        let hit = self.rest().starts_with(s);
        self.at += if hit { s.len() } else { 0 };
        hit
    }

    fn need(&mut self, s: &str) -> P<()> {
        if self.eat(s) { Ok(()) } else { Err(format!("expected '{s}'")) }
    }

    fn spaces(&mut self) {
        self.at += self.rest().len() - self.rest().trim_start_matches([' ', '\t']).len();
    }

    fn newline(&mut self) -> bool {
        self.eat("\n") || self.eat("\r\n")
    }

    /// Spaces and a comment, up to the end of the line.
    fn end_of_line(&mut self) -> P<()> {
        self.spaces();
        if self.rest().starts_with('#') {
            let line = self.rest().split('\n').next().expect("the first line");
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.contains(|c: char| c != '\t' && c.is_ascii_control()) {
                return Err("control character in a comment".into());
            }
            self.at += line.len();
        }
        if self.newline() || self.rest().is_empty() {
            Ok(())
        } else {
            Err("expected the end of the line".into())
        }
    }

    /// Everything between the values of an array.
    fn blank(&mut self) -> P<()> {
        loop {
            self.spaces();
            match self.rest().chars().next() {
                Some('#' | '\n' | '\r') => self.end_of_line()?,
                _ => return Ok(()),
            }
        }
    }

    fn document(&mut self) -> P<Table> {
        let mut root = Table::default();
        self.eat("\u{feff}");
        let mut table = &mut root;
        loop {
            self.blank()?;
            if self.rest().is_empty() {
                return Ok(root);
            }
            if self.eat("[") {
                let many = self.eat("[");
                let path = self.key()?;
                self.need(if many { "]]" } else { "]" })?;
                table = root.header(&path, many)?;
            } else {
                self.entry(table)?;
            }
            self.end_of_line()?;
        }
    }

    fn entry(&mut self, table: &mut Table) -> P<()> {
        let path = self.key()?;
        self.need("=")?;
        self.spaces();
        let value = self.value()?;
        table.insert(&path, value)
    }

    fn key(&mut self) -> P<Vec<String>> {
        let mut path = Vec::new();
        loop {
            self.spaces();
            path.push(match self.rest().as_bytes().first() {
                Some(b'"') => self.basic()?,
                Some(b'\'') => self.literal()?,
                _ => {
                    let bare = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
                    let len = self.rest().find(|c| !bare(c)).unwrap_or(self.rest().len());
                    if len == 0 {
                        return Err("expected a key".into());
                    }
                    self.at += len;
                    self.text[self.at - len..self.at].to_owned()
                }
            });
            self.spaces();
            if !self.eat(".") {
                return Ok(path);
            }
        }
    }

    fn value(&mut self) -> P<Node> {
        let string = |s: String| Ok(Node::Value(Value::str(s)));
        let rest = self.rest();
        if rest.starts_with("\"\"\"") {
            return string(self.long('"')?);
        }
        if rest.starts_with("'''") {
            return string(self.long('\'')?);
        }
        match rest.as_bytes().first() {
            Some(b'"') => return string(self.basic()?),
            Some(b'\'') => return string(self.literal()?),
            Some(b'[') => {
                self.at += 1;
                let mut list = Vec::new();
                loop {
                    self.blank()?;
                    if self.eat("]") {
                        return Ok(Node::Array(list));
                    }
                    if !list.is_empty() {
                        self.need(",")?;
                        self.blank()?;
                        if self.eat("]") {
                            return Ok(Node::Array(list));
                        }
                    }
                    list.push(self.value()?);
                }
            }
            Some(b'{') => {
                self.at += 1;
                let mut table = Table::default();
                self.spaces();
                if !self.eat("}") {
                    loop {
                        self.entry(&mut table)?;
                        self.spaces();
                        if self.eat("}") {
                            break;
                        }
                        self.need(",")?;
                    }
                }
                table.how = How::Inline;
                return Ok(Node::Table(table));
            }
            _ => {}
        }
        let len = rest.find([',', ']', '}', '#', ' ', '\t', '\n', '\r']).unwrap_or(rest.len());
        let word = &rest[..len];
        let value = scalar(word).ok_or_else(|| {
            let is_date =
                word.len() > 2 && word.as_bytes()[0].is_ascii_digit() && word[1..].contains(['-', ':']);
            if is_date {
                "dates and times are not supported".into()
            } else {
                format!("invalid value '{word}'")
            }
        })?;
        self.at += len;
        Ok(Node::Value(value))
    }

    fn literal(&mut self) -> P<String> {
        self.at += 1;
        let len = self.rest().find(['\'', '\n']).ok_or("unterminated string")?;
        let s = &self.rest()[..len];
        self.at += len;
        self.need("'")?;
        if s.contains(|c: char| c != '\t' && c.is_ascii_control()) {
            return Err("control character in a string".into());
        }
        Ok(s.to_owned())
    }

    fn basic(&mut self) -> P<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let c = self.rest().chars().next().filter(|c| *c != '\n').ok_or("unterminated string")?;
            self.at += c.len_utf8();
            match c {
                '"' => return checked(out),
                '\\' => out.push(self.escape()?),
                c if c != '\t' && c.is_ascii_control() => return Err("control character in a string".into()),
                c => out.push(c),
            }
        }
    }

    fn escape(&mut self) -> P<char> {
        let c = self.rest().chars().next().ok_or("unterminated string")?;
        self.at += c.len_utf8();
        Ok(match c {
            'b' => '\u{8}',
            't' => '\t',
            'n' => '\n',
            'f' => '\u{c}',
            'r' => '\r',
            '"' | '\\' => c,
            'u' | 'U' => {
                let len = if c == 'u' { 4 } else { 8 };
                let digits = self.rest().get(..len).filter(|d| d.bytes().all(|c| c.is_ascii_hexdigit()));
                self.at += digits.map_or(0, str::len);
                let code = digits.and_then(|d| u32::from_str_radix(d, 16).ok());
                code.and_then(char::from_u32).ok_or("invalid code point")?
            }
            c => return Err(format!("invalid escape '\\{c}'")),
        })
    }

    /// Between three quotes on each side.
    fn long(&mut self, quote: char) -> P<String> {
        self.at += 3;
        self.newline();
        let mut out = String::new();
        let end = String::from(quote).repeat(3);
        loop {
            if self.rest().starts_with(&end) {
                // Up to two more quotes belong to the string.
                let quotes = self.rest().len() - self.rest().trim_start_matches(quote).len();
                let extra = (quotes - 3).min(2);
                self.at += 3 + extra;
                out.extend(std::iter::repeat_n(quote, extra));
                return checked(out);
            }
            let c = self.rest().chars().next().ok_or("unterminated string")?;
            self.at += c.len_utf8();
            if c != '\\' || quote == '\'' {
                let allowed = matches!(c, '\t' | '\n') || c == '\r' && self.rest().starts_with('\n');
                if c.is_ascii_control() && !allowed {
                    return Err("control character in a string".into());
                }
                out.push(c);
                continue;
            }
            let after = self.rest().trim_start_matches([' ', '\t']);
            if after.starts_with(['\n', '\r']) {
                // The line goes on at the next text.
                self.at += self.rest().len() - self.rest().trim_start_matches([' ', '\t', '\n', '\r']).len();
            } else {
                out.push(self.escape()?);
            }
        }
    }
}

/// Escapes can make a null byte, which Nix refuses.
fn checked(s: String) -> P<String> {
    if s.contains('\0') { Err("a string with a null byte".into()) } else { Ok(s) }
}

/// A Boolean or number.
fn scalar(word: &str) -> Option<Value> {
    let digits = |s: &str, radix: u32| {
        s.split('_').all(|part| !part.is_empty() && part.chars().all(|c| c.is_digit(radix)))
    };
    match word {
        "true" => return Some(Value::Bool(true)),
        "false" => return Some(Value::Bool(false)),
        _ => {}
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(rest) = word.strip_prefix(prefix) {
            let n = digits(rest, radix).then(|| i64::from_str_radix(&rest.replace('_', ""), radix));
            return n?.ok().map(Value::Int);
        }
    }
    let unsigned = word.strip_prefix(['+', '-']).unwrap_or(word);
    match unsigned {
        "inf" => {
            return Some(Value::Float(if word.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY }));
        }
        "nan" => return Some(Value::Float(f64::NAN)),
        _ => {}
    }
    let (number, exponent) = unsigned.split_once(['e', 'E']).map_or((unsigned, None), |(n, e)| (n, Some(e)));
    let (whole, fraction) = number.split_once('.').map_or((number, None), |(w, f)| (w, Some(f)));
    let plain = word.replace('_', "");
    let valid = digits(whole, 10)
        && (whole.len() == 1 || !whole.starts_with('0'))
        && fraction.is_none_or(|f| digits(f, 10))
        && exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e), 10));
    if !valid {
        return None;
    }
    if fraction.is_none() && exponent.is_none() {
        return plain.parse().ok().map(Value::Int);
    }
    plain.parse().ok().map(Value::Float)
}
