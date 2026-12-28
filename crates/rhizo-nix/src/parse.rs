//! The grammar, after Nix's `parser.y`.

use crate::ast::*;
use crate::lex::{Lexer, Tok, Token, TypeComment};
use crate::{Error, Span};
use std::collections::BTreeSet;
use std::collections::btree_map::Entry;

/// A parsed file.
#[derive(Debug)]
pub struct File {
    pub root: Expr,
    /// The type comments, each from its first `#:` to the end of its last line.
    pub comments: Vec<Span>,
    /// Those that are not above anything a type can describe.
    pub loose: Vec<usize>,
}

/// Each level takes about 4 KiB of stack, in a debug build 30. Nixpkgs needs
/// less than 100.
const MAX_DEPTH: usize = 1_000;

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    comments: Vec<TypeComment>,
    used: Vec<bool>,
    depth: usize,
}

type Result<T> = std::result::Result<T, Error>;

fn err<T>(span: Span, message: impl Into<String>) -> Result<T> {
    Err(Error { span, message: message.into() })
}

/// Parses a file.
pub fn parse(src: &str) -> Result<File> {
    if u32::try_from(src.len()).is_err() {
        return err(Span::default(), "file is larger than 4 GiB");
    }
    let Lexer { tokens, comments, .. } = Lexer::run(src)?;
    let used = vec![false; comments.len()];
    let mut p = Parser { tokens, pos: 0, comments, used, depth: 0 };
    let root = p.expr()?;
    if *p.peek() != Tok::Eof {
        return p.unexpected("the end of the file");
    }
    let loose = p.used.iter().enumerate().filter(|(_, u)| !**u).map(|(i, _)| i).collect();
    Ok(File { root, comments: p.comments.into_iter().map(|c| c.span).collect(), loose })
}

/// Binding strength, weakest first. `!` and `?` are not here.
fn binary(sym: &str) -> Option<(Op, u8, Assoc)> {
    use Assoc::*;
    Some(match sym {
        "->" => (Op::Impl, 1, Right),
        "||" => (Op::Or, 2, Left),
        "&&" => (Op::And, 3, Left),
        "==" => (Op::Eq, 4, None),
        "!=" => (Op::NotEq, 4, None),
        "<" => (Op::Less, 5, None),
        ">" => (Op::Greater, 5, None),
        "<=" => (Op::LessEq, 5, None),
        ">=" => (Op::GreaterEq, 5, None),
        "//" => (Op::Update, 6, Right),
        "+" => (Op::Add, 8, Left),
        "-" => (Op::Sub, 8, Left),
        "*" => (Op::Mul, 9, Left),
        "/" => (Op::Div, 9, Left),
        "++" => (Op::Concat, 10, Right),
        _ => return Option::None,
    })
}

const NOT: u8 = 7;
const HAS_ATTR: u8 = 11;
const NEGATE: u8 = 12;

#[derive(Clone, Copy, PartialEq)]
enum Assoc {
    Left,
    Right,
    None,
}

/// A string, or an expression where Nix also allows a dynamic name.
fn attr_name(e: Expr) -> AttrName {
    match e.kind {
        Kind::Str(s) => AttrName { span: e.span, kind: AttrNameKind::Static(s) },
        _ => AttrName { span: e.span, kind: AttrNameKind::Dynamic(e) },
    }
}

fn call(f: Expr, arg: Expr, span: Span) -> Expr {
    match f.kind {
        Kind::Call(f, mut args) => {
            args.push(arg);
            Expr { span, kind: Kind::Call(f, args) }
        }
        _ => Expr { span, kind: Kind::Call(Box::new(f), vec![arg]) },
    }
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.tokens[self.pos].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        let last = self.tokens.len() - 1;
        &self.tokens[(self.pos + n).min(last)].tok
    }

    fn span(&self) -> Span {
        self.tokens[self.pos].span
    }

    /// The span of the last token taken.
    fn last(&self) -> Span {
        self.tokens[self.pos.saturating_sub(1)].span
    }

    fn next(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn is(&self, sym: &str) -> bool {
        matches!(self.peek(), Tok::Sym(s) if *s == sym)
    }

    fn eat(&mut self, sym: &str) -> bool {
        let is = self.is(sym);
        if is {
            self.next();
        }
        is
    }

    fn expect(&mut self, sym: &str) -> Result<Span> {
        let span = self.span();
        if self.eat(sym) { Ok(span) } else { self.unexpected(&format!("'{sym}'")) }
    }

    fn unexpected<T>(&self, expected: &str) -> Result<T> {
        let found = match self.peek() {
            Tok::Id(s) => format!("'{s}'"),
            Tok::Sym(s) => format!("'{s}'"),
            Tok::Int(_) | Tok::Float(_) => "a number".into(),
            Tok::Path(_) | Tok::SearchPath(_) => "a path".into(),
            Tok::PathEnd => "the end of a path".into(),
            Tok::Uri(_) => "a URL".into(),
            Tok::Eof => "the end of the file".into(),
            _ => "a string".into(),
        };
        err(self.span(), format!("expected {expected}, found {found}"))
    }

    /// The type comment above the next token, if nothing else took it.
    fn comment(&mut self) -> Option<usize> {
        let i = self.comments.partition_point(|c| c.before <= self.pos).checked_sub(1)?;
        let free = self.comments.get(i)?.before == self.pos && !self.used[i];
        free.then(|| {
            self.used[i] = true;
            i
        })
    }

    fn expr(&mut self) -> Result<Expr> {
        if self.depth == MAX_DEPTH {
            return err(self.span(), "expressions are nested too deeply");
        }
        self.depth += 1;
        let comment = self.comment();
        let mut e = self.function()?;
        if let Some(i) = comment {
            e = Expr { span: e.span, kind: Kind::Typed(i, Box::new(e)) };
        }
        self.depth -= 1;
        Ok(e)
    }

    fn function(&mut self) -> Result<Expr> {
        let start = self.span();
        let kind = match (self.peek(), self.peek_at(1)) {
            (Tok::Id(_), Tok::Sym(":" | "@")) => return self.lambda(),
            (Tok::Sym("{"), _) if self.at_formals() => return self.lambda(),
            (Tok::Sym("assert"), _) => {
                self.next();
                let cond = self.expr()?;
                self.expect(";")?;
                Kind::Assert(Box::new(cond), Box::new(self.expr()?))
            }
            (Tok::Sym("with"), _) => {
                self.next();
                let set = self.expr()?;
                self.expect(";")?;
                Kind::With(Box::new(set), Box::new(self.expr()?))
            }
            (Tok::Sym("let"), next) if *next != Tok::Sym("{") => {
                self.next();
                let binds = self.bindings("in")?;
                if let Some((name, _)) = binds.dynamic.first() {
                    return err(name.span, "dynamic attributes not allowed in let");
                }
                Kind::Let(Box::new(binds), Box::new(self.expr()?))
            }
            (Tok::Sym("if"), _) => {
                self.next();
                let cond = self.expr()?;
                self.expect("then")?;
                let yes = self.expr()?;
                self.expect("else")?;
                Kind::If(Box::new([cond, yes, self.expr()?]))
            }
            _ => return self.pipes(),
        };
        Ok(Expr { span: start.to(self.last()), kind })
    }

    /// At a `{` that starts the arguments of a function, not a set.
    fn at_formals(&self) -> bool {
        matches!(
            (self.peek_at(1), self.peek_at(2)),
            (Tok::Sym("..."), _)
                | (Tok::Id(_), Tok::Sym("," | "?" | "}"))
                | (Tok::Sym("}"), Tok::Sym(":" | "@"))
        )
    }

    fn lambda(&mut self) -> Result<Expr> {
        let start = self.span();
        let (mut arg, mut formals) = (None, None);
        if self.is("{") {
            formals = Some(self.formals()?);
            if self.eat("@") {
                arg = Some(self.ident()?);
            }
        } else {
            arg = Some(self.ident()?);
            if self.eat("@") {
                formals = Some(self.formals()?);
            }
        }
        if let Some(f) = &formals {
            let mut seen: BTreeSet<&str> = arg.iter().map(|(n, _)| &**n).collect();
            if let Some(f) = f.list.iter().find(|f| !seen.insert(&f.name)) {
                return err(f.span, format!("duplicate formal function argument '{}'", f.name));
            }
        }
        self.expect(":")?;
        let body = self.expr()?;
        let kind = Kind::Lambda(Box::new(Lambda { arg, formals, body }));
        Ok(Expr { span: start.to(self.last()), kind })
    }

    fn ident(&mut self) -> Result<(Name, Span)> {
        let Tok::Id(name) = self.peek() else { return self.unexpected("a name") };
        Ok((name.as_str().into(), self.next().span))
    }

    fn formals(&mut self) -> Result<Formals> {
        let start = self.expect("{")?;
        let (mut list, mut ellipsis) = (Vec::new(), false);
        while !self.is("}") {
            if self.eat("...") {
                ellipsis = true;
                break;
            }
            let comment = self.comment();
            let (name, span) = self.ident()?;
            let default = if self.eat("?") { Some(self.expr()?) } else { None };
            list.push(Formal { name, span, default, comment });
            if !self.eat(",") {
                break;
            }
        }
        let end = self.expect("}")?;
        Ok(Formals { span: start.to(end), list, ellipsis })
    }

    /// `a |> f` and `f <| a`, which can't be mixed.
    fn pipes(&mut self) -> Result<Expr> {
        let mut e = self.op(0)?;
        if self.is("<|") {
            let mut items = vec![e];
            while self.eat("<|") {
                items.push(self.op(0)?);
            }
            let mut arg = items.pop().expect("at least two");
            while let Some(f) = items.pop() {
                let span = f.span.to(arg.span);
                arg = call(f, arg, span);
            }
            return Ok(arg);
        }
        while self.eat("|>") {
            let f = self.op(0)?;
            let span = e.span.to(f.span);
            e = call(f, e, span);
        }
        Ok(e)
    }

    /// An expression of operators that bind stronger than `min`.
    fn op(&mut self, min: u8) -> Result<Expr> {
        let start = self.span();
        let mut e = if self.is("!") || self.is("-") {
            if self.depth == MAX_DEPTH {
                return err(start, "expressions are nested too deeply");
            }
            self.depth += 1;
            let kind = match self.next().tok {
                Tok::Sym("!") => Kind::Not(Box::new(self.op(NOT)?)),
                _ => Kind::Neg(Box::new(self.op(NEGATE)?)),
            };
            self.depth -= 1;
            Expr { span: start.to(self.last()), kind }
        } else {
            self.application()?
        };
        let mut non_assoc = 0;
        while let Tok::Sym(sym) = *self.peek() {
            if sym == "?" && min < HAS_ATTR {
                self.next();
                let path = self.attr_path()?;
                e = Expr { span: start.to(self.last()), kind: Kind::HasAttr(Box::new(e), path) };
                continue;
            }
            let Some((op, level, assoc)) = binary(sym) else { break };
            if level <= min {
                break;
            }
            if non_assoc == level {
                return err(
                    self.span(),
                    format!("'{sym}' can't follow another comparison without parentheses"),
                );
            }
            self.next();
            let right = self.op(if assoc == Assoc::Right { level - 1 } else { level })?;
            non_assoc = if assoc == Assoc::None { level } else { 0 };
            e = Expr { span: start.to(self.last()), kind: Kind::Bin(op, Box::new([e, right])) };
        }
        Ok(e)
    }

    fn application(&mut self) -> Result<Expr> {
        let mut e = self.select()?;
        while self.at_simple() {
            let arg = self.select()?;
            let span = e.span.to(arg.span);
            e = call(e, arg, span);
        }
        Ok(e)
    }

    /// At the start of an `expr_simple`.
    fn at_simple(&self) -> bool {
        match self.peek() {
            Tok::Sym(s) => {
                ["(", "[", "{", "rec"].contains(s) || (*s == "let" && *self.peek_at(1) == Tok::Sym("{"))
            }
            Tok::Id(_) | Tok::Int(_) | Tok::Float(_) | Tok::Quote | Tok::IndOpen => true,
            Tok::Path(_) | Tok::SearchPath(_) | Tok::Uri(_) => true,
            _ => false,
        }
    }

    fn select(&mut self) -> Result<Expr> {
        let e = self.simple()?;
        let start = e.span;
        let kind = if self.eat(".") {
            let path = self.attr_path()?;
            let default = if self.eat("or") { Some(Box::new(self.select()?)) } else { None };
            Kind::Select(Box::new(e), path, default)
        } else if self.is("or") {
            // A function's argument named `or`, which Nix still allows.
            let span = self.next().span;
            return Ok(call(e, Expr { span, kind: Kind::Var("or".into()) }, start.to(span)));
        } else {
            return Ok(e);
        };
        Ok(Expr { span: start.to(self.last()), kind })
    }

    fn simple(&mut self) -> Result<Expr> {
        if !self.at_simple() {
            return self.unexpected("an expression");
        }
        let Token { tok, span: start } = self.next();
        let kind = match tok {
            Tok::Id(s) if s == "__curPos" => Kind::CurPos,
            Tok::Id(s) => Kind::Var(s.into()),
            Tok::Int(n) => Kind::Int(n),
            Tok::Float(n) => Kind::Float(n),
            Tok::Uri(s) => Kind::Str(s.into()),
            Tok::SearchPath(s) => Kind::SearchPath(s.into()),
            Tok::Quote => self.string_rest()?,
            Tok::IndOpen => self.indented_rest()?,
            Tok::Path(s) => {
                let first = Expr { span: start, kind: Kind::Path(s.into()) };
                let mut parts = vec![first];
                if matches!((self.peek(), self.peek_at(1)), (Tok::Str(_), next) if *next != Tok::Sym("${")) {
                    return self.unexpected("the end of the path"); // `./a//b`
                }
                while *self.peek() != Tok::PathEnd {
                    parts.push(self.string_part()?);
                }
                self.next();
                if parts.len() == 1 {
                    return Ok(parts.remove(0));
                }
                Kind::Concat { parts, path: true }
            }
            Tok::Sym("(") => {
                let e = self.expr()?;
                self.expect(")")?;
                // The parentheses are part of it, but a call flattens them.
                return Ok(Expr { span: start.to(self.last()), kind: e.kind });
            }
            Tok::Sym("[") => {
                let mut list = Vec::new();
                while self.at_simple() {
                    list.push(self.select()?);
                }
                self.expect("]")?;
                Kind::List(list)
            }
            Tok::Sym("{") => Kind::Attrs(Box::new(self.bindings("}")?)),
            Tok::Sym(word) => {
                // `rec { … }`, or the old `let { …; body = …; }`.
                self.expect("{")?;
                let set = Attrs { rec: true, ..self.bindings("}")? };
                let kind = Kind::Attrs(Box::new(set));
                if word == "rec" {
                    kind
                } else {
                    let span = start.to(self.last());
                    let body = AttrName { span, kind: AttrNameKind::Static("body".into()) };
                    Kind::Select(Box::new(Expr { span, kind }), vec![body], None)
                }
            }
            _ => unreachable!("at_simple"),
        };
        Ok(Expr { span: start.to(self.last()), kind })
    }

    /// Literal text or `${…}`.
    fn string_part(&mut self) -> Result<Expr> {
        let t = self.next();
        match t.tok {
            Tok::Str(s) => Ok(Expr { span: t.span, kind: Kind::Str(s.into()) }),
            _ => {
                let e = self.expr()?;
                self.expect("}")?;
                Ok(e)
            }
        }
    }

    fn string_rest(&mut self) -> Result<Kind> {
        let mut parts = Vec::new();
        let mut plain = true;
        while *self.peek() != Tok::Quote {
            plain &= matches!(self.peek(), Tok::Str(_));
            parts.push(self.string_part()?);
        }
        self.next();
        Ok(match parts.pop() {
            None => Kind::Str("".into()),
            Some(Expr { kind: kind @ Kind::Str(_), .. }) if plain => kind,
            Some(last) => {
                parts.push(last);
                Kind::Concat { parts, path: false }
            }
        })
    }

    fn indented_rest(&mut self) -> Result<Kind> {
        /// Text, with whether it can be indentation.
        enum Part {
            Text(Span, String, bool),
            Expr(Expr),
        }
        let mut parts = Vec::new();
        while *self.peek() != Tok::IndClose {
            let t = self.next();
            parts.push(match t.tok {
                Tok::IndStr(s, indentation) => Part::Text(t.span, s, indentation),
                _ => {
                    let e = self.expr()?;
                    self.expect("}")?;
                    Part::Expr(e)
                }
            });
        }
        self.next();

        // As `stripIndentation` in Nix. The last line doesn't count if it is
        // only spaces, as nothing ends it.
        let (mut line_start, mut min, mut current) = (true, usize::MAX, 0);
        for part in &parts {
            let Part::Text(_, text, true) = part else {
                if line_start {
                    line_start = false;
                    min = min.min(current);
                }
                continue;
            };
            for c in text.bytes() {
                match (line_start, c) {
                    (true, b' ') => current += 1,
                    (_, b'\n') => (line_start, current) = (true, 0),
                    (true, _) => {
                        line_start = false;
                        min = min.min(current);
                    }
                    (false, _) => {}
                }
            }
        }
        let (mut line_start, mut dropped) = (true, 0);
        let mut out = Vec::new();
        let last = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            let (span, text) = match part {
                Part::Text(span, text, _) => (span, text),
                Part::Expr(e) => {
                    (line_start, dropped) = (false, 0);
                    out.push(e);
                    continue;
                }
            };
            let mut kept = String::with_capacity(text.len());
            for c in text.chars() {
                match (line_start, c) {
                    (true, ' ') => {
                        if dropped >= min {
                            kept.push(c);
                        }
                        dropped += 1;
                    }
                    _ => {
                        kept.push(c);
                        line_start = c == '\n';
                        dropped = 0;
                    }
                }
            }
            if i + 1 == last {
                if let Some(p) = kept.rfind('\n') {
                    if kept[p + 1..].bytes().all(|c| c == b' ') {
                        kept.truncate(p + 1);
                    }
                }
            }
            if !kept.is_empty() {
                out.push(Expr { span, kind: Kind::Str(kept.into()) });
            }
        }
        Ok(match out.pop() {
            None => Kind::Str("".into()),
            Some(Expr { kind: kind @ Kind::Str(_), .. }) if out.is_empty() => kind,
            Some(e) => {
                out.push(e);
                Kind::Concat { parts: out, path: false }
            }
        })
    }

    fn attr(&mut self) -> Result<AttrName> {
        let Token { tok, span } = self.tokens[self.pos].clone();
        match tok {
            Tok::Id(s) => {
                self.next();
                Ok(AttrName { span, kind: AttrNameKind::Static(s.into()) })
            }
            Tok::Sym("or") => {
                self.next();
                Ok(AttrName { span, kind: AttrNameKind::Static("or".into()) })
            }
            Tok::Quote => {
                self.next();
                let kind = self.string_rest()?;
                Ok(attr_name(Expr { span: span.to(self.last()), kind }))
            }
            Tok::Sym("${") => {
                self.next();
                let e = self.expr()?;
                self.expect("}")?;
                Ok(attr_name(e))
            }
            _ => self.unexpected("an attribute name"),
        }
    }

    fn attr_path(&mut self) -> Result<Vec<AttrName>> {
        let mut path = vec![self.attr()?];
        while self.eat(".") {
            path.push(self.attr()?);
        }
        Ok(path)
    }

    /// Bindings, up to and including `end`.
    fn bindings(&mut self, end: &str) -> Result<Attrs> {
        let mut set = Attrs::default();
        while !self.eat(end) {
            let comment = self.comment();
            if self.eat("inherit") {
                if let Some(i) = comment {
                    self.used[i] = false; // It can't say which one it is for.
                }
                let value = if self.eat("(") {
                    set.from.push(self.expr()?);
                    self.expect(")")?;
                    Value::InheritFrom(set.from.len() - 1)
                } else {
                    Value::Inherit
                };
                while !self.eat(";") {
                    let AttrName { span, kind } = self.attr()?;
                    let AttrNameKind::Static(name) = kind else {
                        return err(span, "dynamic attributes not allowed in inherit");
                    };
                    insert(&mut set, name, Attr { span, comment: None, value: value.clone() })?;
                }
                continue;
            }
            if !matches!(self.peek(), Tok::Id(_) | Tok::Quote | Tok::Sym("or" | "${")) {
                return self.unexpected(&format!("an attribute name or '{end}'"));
            }
            let start = self.span();
            let path = self.attr_path()?;
            let span = start.to(self.last());
            self.expect("=")?;
            let value = Value::Expr(self.expr()?);
            self.expect(";")?;
            self.add(&mut set, path, Attr { span, comment, value })?;
        }
        Ok(set)
    }

    fn add(&mut self, set: &mut Attrs, mut path: Vec<AttrName>, attr: Attr) -> Result<()> {
        let last = path.pop().expect("a path has a name");
        let nested = |set: Attrs, span| Expr { span, kind: Kind::Attrs(Box::new(set)) };
        let Some(first) = (!path.is_empty()).then(|| path.remove(0)) else {
            return match last.kind {
                AttrNameKind::Static(name) => insert(set, name, attr),
                AttrNameKind::Dynamic(name) => {
                    let Value::Expr(e) = attr.value else { unreachable!("not an inherit") };
                    if let Some(i) = attr.comment {
                        self.used[i] = false;
                    }
                    set.dynamic.push((name, e));
                    Ok(())
                }
            };
        };
        path.push(last);
        let span = attr.span;
        match first.kind {
            AttrNameKind::Static(name) => {
                let entry = set.attrs.entry(name.clone()).or_insert_with(|| {
                    let value = Value::Expr(nested(Attrs::default(), span));
                    Attr { span, comment: None, value }
                });
                match &mut entry.value {
                    Value::Expr(Expr { kind: Kind::Attrs(inner), .. }) => self.add(inner, path, attr),
                    _ => err(span, format!("attribute '{name}' already defined")),
                }
            }
            AttrNameKind::Dynamic(name) => {
                let mut inner = Attrs::default();
                self.add(&mut inner, path, attr)?;
                set.dynamic.push((name, nested(inner, span)));
                Ok(())
            }
        }
    }
}

/// Adds an attribute. If there is one already, and both are sets, they are
/// merged, with the first one deciding whether the result is a `rec`.
fn insert(set: &mut Attrs, name: Name, attr: Attr) -> Result<()> {
    let mut entry = match set.attrs.entry(name) {
        Entry::Vacant(e) => {
            e.insert(attr);
            return Ok(());
        }
        Entry::Occupied(e) => e,
    };
    let (span, name) = (attr.span, entry.key().clone());
    match (&mut entry.get_mut().value, attr.value) {
        (
            Value::Expr(Expr { kind: Kind::Attrs(old), .. }),
            Value::Expr(Expr { kind: Kind::Attrs(new), .. }),
        ) => {
            let from = old.from.len();
            old.from.extend(new.from);
            old.dynamic.extend(new.dynamic);
            for (name, mut attr) in new.attrs {
                if let Value::InheritFrom(i) = &mut attr.value {
                    *i += from;
                }
                insert(old, name, attr)?;
            }
            Ok(())
        }
        _ => err(span, format!("attribute '{name}' already defined")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The comments of a file, and which of them describe nothing.
    fn comments(src: &str) -> (Vec<&str>, Vec<usize>) {
        let f = parse(src).unwrap();
        (f.comments.iter().map(|c| &src[c.start as usize..c.end as usize]).collect(), f.loose)
    }

    #[test]
    fn type_comments() {
        let src = "#: A\n{ x,\n  #: B\n  #:   C\n  y }:\nlet\n  #: D\n  a = 1; # : no\n\n  #: E\n\n  #: F\n  \
                   b =\n    #: G\n    f x;\nin\n#: H\na";
        let (all, loose) = comments(src);
        assert_eq!(all, ["#: A", "#: B\n  #:   C", "#: D", "#: E", "#: F", "#: G", "#: H"]);
        assert_eq!(loose, [3], "E is not right above F");

        let Kind::Typed(0, e) = parse(src).unwrap().root.kind else { panic!() };
        let Kind::Lambda(l) = e.kind else { panic!() };
        assert_eq!(l.formals.unwrap().list[1].comment, Some(1));
        let Kind::Let(binds, body) = l.body.kind else { panic!() };
        assert_eq!((binds.attrs["a"].comment, binds.attrs["b"].comment), (Some(2), Some(4)));
        assert!(matches!(body.kind, Kind::Typed(6, _)));

        // Nothing to describe: an operand, an `inherit`, the end.
        for src in ["1 +\n#: A\n2", "{\n#: A\ninherit a; }", "[\n#: A\n1 ]", "1\n#: A"] {
            assert_eq!(comments(src).1, [0], "{src}");
        }
        assert_eq!(comments("\"\n#: A\n\" + ''\n#: B\n''").0, [""; 0]);
    }

    #[test]
    fn too_deep_is_an_error() {
        let deep = |n: usize| "(".repeat(n) + "1" + &")".repeat(n);
        let parse = |s: String| {
            let t = std::thread::Builder::new().stack_size(64 << 20);
            t.spawn(move || parse(&s).map(|_| ()).map_err(|e| e.message)).unwrap().join().unwrap()
        };
        assert_eq!(parse(deep(900)), Ok(()));
        assert_eq!(parse(deep(5_000)), Err("expressions are nested too deeply".into()));
        assert_eq!(parse("-".repeat(5_000)), Err("expressions are nested too deeply".into()));
    }

    #[test]
    fn errors_say_where() {
        let at = |src: &str| {
            let e = parse(src).unwrap_err();
            (crate::position(src, e.span.start), e.message)
        };
        assert_eq!(at("{\n  é = 1;\n}"), ((2, 3), "unexpected character 'é'".into()));
        assert_eq!(at("{\n  a = 1\n  b = 2;\n}"), ((3, 5), "expected ';', found '='".into()));
        assert_eq!(at("a\n  \"b"), ((2, 3), "this string has no end".into()));
        assert_eq!(at("{ a = 1; a = 2; }"), ((1, 10), "attribute 'a' already defined".into()));
    }
}
