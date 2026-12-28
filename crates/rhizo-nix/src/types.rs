//! Types, and the syntax for them in `#:` comments.
//!
//! ```text
//! type     = union [ "->" type ]
//! union    = both { "|" both }
//! both     = atom { "&" atom }
//! atom     = Name | "text" | "[" type "]" | "(" type ")" | "{" fields "}" | "Fix" atom
//! fields   = [ field { "," field } ] [ "," "..." [ ":" type ] ]
//! field    = name [ "?" ] ":" type
//! ```
//!
//! A comment has at most one type, and any number of these:
//!
//! ```text
//! type Name = type
//! import Name { "," Name } from ./file.nix
//! ```
//!
//! A name that starts with a small letter is a type variable. `A & B` is the
//! set type `A` with the attributes of `B`, as `a // b` would have.

use crate::ast::Name;
use crate::{Error, Span};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    /// Not checked: anything can be used as this, and this as anything.
    Any,
    /// The type of `throw`, which never gives a value.
    Never,
    Null,
    Bool,
    Int,
    Float,
    Str,
    Path,
    /// One string.
    Text(Name),
    List(Rc<Type>),
    Record(Rc<Record>),
    Fun(Rc<(Type, Type)>),
    /// At least two, none of them a union.
    Union(Rc<[Type]>),
    /// A type variable.
    Var(Name),
    /// A type by its name. For one from a file, that ends in `\0` and the path.
    Named(Name),
    /// A package in nixpkgs, by its name there: a `Drv` with known attributes.
    Package(Name),
    /// `T`, or a function from the final `T` to `T`, as `mkDerivation` takes.
    Fix(Rc<Type>),
    /// `A & B`. [`settle`](Type::settle) turns it into a record.
    Both(Rc<(Type, Type)>),
    /// Of an expression that is only looked at when it is needed. The checker
    /// knows which.
    Lazy(usize),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Record {
    pub fields: BTreeMap<Name, Field>,
    /// The type of attributes that are not in `fields`, if there may be any.
    pub rest: Option<Type>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub ty: Type,
    pub optional: bool,
}

impl Field {
    pub fn required(ty: Type) -> Self {
        Field { ty, optional: false }
    }
}

impl Type {
    pub fn list(t: Type) -> Type {
        Type::List(Rc::new(t))
    }

    pub fn fun(arg: Type, result: Type) -> Type {
        Type::Fun(Rc::new((arg, result)))
    }

    pub fn record(r: Record) -> Type {
        Type::Record(Rc::new(r))
    }

    /// `{ ... }`
    pub fn any_record() -> Type {
        Type::record(Record { rest: Some(Type::Any), ..Record::default() })
    }

    /// Either of the types.
    pub fn union(types: impl IntoIterator<Item = Type>) -> Type {
        let mut out: Vec<Type> = Vec::new();
        for t in types {
            let parts = match &t {
                Type::Never => continue,
                Type::Union(parts) => parts.to_vec(),
                _ => vec![t],
            };
            for t in parts {
                if t == Type::Any {
                    return Type::Any;
                }
                let covered = out.contains(&t) || matches!(t, Type::Text(_)) && out.contains(&Type::Str);
                if !covered {
                    if t == Type::Str {
                        out.retain(|o| !matches!(o, Type::Text(_)));
                    }
                    out.push(t);
                }
            }
        }
        // Which packages they are doesn't matter if they are many.
        if out.iter().filter(|t| matches!(t, Type::Package(_))).count() > 8 {
            out.retain(|t| !matches!(t, Type::Package(_)) && *t != Type::Named("Drv".into()));
            out.push(Type::Named("Drv".into()));
        }
        // Lists of data can have thousands of different elements.
        if out.iter().filter(|t| matches!(t, Type::Text(_))).count() > 40 {
            out.retain(|t| !matches!(t, Type::Text(_)));
            out.push(Type::Str);
        }
        match out.len() {
            0 => Type::Never,
            1 => out.remove(0),
            2..=60 => Type::Union(out.into()),
            _ => Type::Any,
        }
    }

    /// The types this is a union of, or itself.
    pub fn parts(&self) -> &[Type] {
        match self {
            Type::Union(parts) => parts,
            t => std::slice::from_ref(t),
        }
    }

    pub fn has_vars(&self) -> bool {
        match self {
            Type::Var(_) => true,
            Type::List(t) | Type::Fix(t) => t.has_vars(),
            Type::Fun(f) | Type::Both(f) => f.0.has_vars() || f.1.has_vars(),
            Type::Union(parts) => parts.iter().any(Type::has_vars),
            Type::Record(r) => {
                r.fields.values().any(|f| f.ty.has_vars()) || r.rest.as_ref().is_some_and(Type::has_vars)
            }
            _ => false,
        }
    }

    /// Replaces type variables.
    pub fn replace(&self, f: &impl Fn(&Name) -> Type) -> Type {
        if !self.has_vars() {
            return self.clone();
        }
        self.map(&mut |t| match t {
            Type::Var(v) => Some(f(v)),
            _ => None,
        })
    }

    /// Replaces the types inside for which `f` gives another.
    pub fn map(&self, f: &mut impl FnMut(&Type) -> Option<Type>) -> Type {
        if let Some(t) = f(self) {
            return t;
        }
        match self {
            Type::List(t) => Type::list(t.map(f)),
            Type::Fix(t) => Type::Fix(Rc::new(t.map(f))),
            Type::Fun(t) => Type::fun(t.0.map(f), t.1.map(f)),
            Type::Both(t) => Type::Both(Rc::new((t.0.map(f), t.1.map(f)))),
            Type::Union(parts) => Type::union(parts.iter().map(|t| t.map(f)).collect::<Vec<_>>()),
            Type::Record(r) => {
                let mut r = (**r).clone();
                r.fields.values_mut().for_each(|x| x.ty = x.ty.map(f));
                r.rest = r.rest.map(|t| t.map(f));
                Type::record(r)
            }
            t => t.clone(),
        }
    }

    fn has_both(&self) -> bool {
        match self {
            Type::Both(_) => true,
            Type::List(t) | Type::Fix(t) => t.has_both(),
            Type::Fun(f) => f.0.has_both() || f.1.has_both(),
            Type::Union(parts) => parts.iter().any(Type::has_both),
            Type::Record(r) => {
                r.fields.values().any(|f| f.ty.has_both()) || r.rest.as_ref().is_some_and(Type::has_both)
            }
            _ => false,
        }
    }

    /// Replaces each `A & B` by a record. `Err` has a type that isn't a set.
    pub fn settle(&self, aliases: &BTreeMap<Name, Type>) -> Result<Type, Type> {
        /// The record that a type stands for.
        fn record(t: &Type, aliases: &BTreeMap<Name, Type>, depth: usize) -> Result<Record, Type> {
            match t {
                Type::Record(r) => Ok((**r).clone()),
                Type::Named(n) if depth < 20 => {
                    record(aliases.get(n).ok_or_else(|| t.clone())?, aliases, depth + 1)
                }
                Type::Both(t) if depth < 20 => {
                    let (mut a, b) = (record(&t.0, aliases, depth + 1)?, record(&t.1, aliases, depth + 1)?);
                    a.fields.extend(b.fields);
                    a.rest = b.rest.or(a.rest);
                    Ok(a)
                }
                t => Err(t.clone()),
            }
        }
        if !self.has_both() {
            return Ok(self.clone());
        }
        Ok(match self {
            Type::Both(_) => Type::record(record(self, aliases, 0)?).settle(aliases)?,
            Type::List(t) => Type::list(t.settle(aliases)?),
            Type::Fix(t) => Type::Fix(Rc::new(t.settle(aliases)?)),
            Type::Fun(t) => Type::fun(t.0.settle(aliases)?, t.1.settle(aliases)?),
            Type::Union(parts) => {
                Type::union(parts.iter().map(|t| t.settle(aliases)).collect::<Result<Vec<_>, _>>()?)
            }
            Type::Record(r) => {
                let mut r = (**r).clone();
                for f in r.fields.values_mut() {
                    f.ty = f.ty.settle(aliases)?;
                }
                r.rest = r.rest.map(|t| t.settle(aliases)).transpose()?;
                Type::record(r)
            }
            t => t.clone(),
        })
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let atom = |t: &Type| match t {
            Type::Fun(_) | Type::Union(_) => format!("({t})"),
            t => t.to_string(),
        };
        match self {
            Type::Any => f.write_str("Any"),
            Type::Never => f.write_str("Never"),
            Type::Null => f.write_str("Null"),
            Type::Bool => f.write_str("Bool"),
            Type::Int => f.write_str("Int"),
            Type::Float => f.write_str("Float"),
            Type::Str => f.write_str("String"),
            Type::Path => f.write_str("Path"),
            Type::Text(s) => write!(f, "{s:?}"),
            Type::List(t) => write!(f, "[{t}]"),
            Type::Fun(t) => match t.0 {
                Type::Fun(_) => write!(f, "({}) -> {}", t.0, t.1),
                _ => write!(f, "{} -> {}", t.0, t.1),
            },
            Type::Union(parts) => {
                f.write_str(&parts.iter().take(8).map(atom).collect::<Vec<_>>().join(" | "))?;
                f.write_str(if parts.len() > 8 { " | …" } else { "" })
            }
            Type::Var(v) => f.write_str(v),
            // Without the file that it comes from.
            Type::Named(n) => f.write_str(n.split('\0').next().unwrap_or(n)),
            Type::Package(p) => write!(f, "the package {p}"),
            Type::Fix(t) => write!(f, "Fix {}", atom(t)),
            Type::Both(t) => write!(f, "{} & {}", atom(&t.0), atom(&t.1)),
            Type::Lazy(_) => f.write_str("_"),
            Type::Record(r) => {
                let field = |(n, x): (&Name, &Field)| {
                    let name = if is_name(n) { n.to_string() } else { format!("{n:?}") };
                    format!("{name}{} : {}", if x.optional { "?" } else { "" }, x.ty)
                };
                let mut all: Vec<_> = r.fields.iter().take(4).map(field).collect();
                if r.fields.len() > 4 {
                    all.push("…".into());
                }
                match &r.rest {
                    Some(Type::Any) => all.push("...".into()),
                    Some(t) => all.push(format!("... : {t}")),
                    None => {}
                }
                match all.len() {
                    0 => f.write_str("{ }"),
                    _ => write!(f, "{{ {} }}", all.join(", ")),
                }
            }
        }
    }
}

/// The names of types that are part of the syntax.
pub(crate) const PRIMITIVES: [&str; 9] =
    ["Any", "Never", "Null", "Bool", "Int", "Float", "String", "Path", "Fix"];

pub(crate) fn is_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-'".contains(c))
}

/// `import Name from ./file.nix`
#[derive(Debug)]
pub struct Import {
    pub names: Vec<(Name, Span)>,
    pub path: String,
    /// Of the path.
    pub span: Span,
}

/// What a comment says.
#[derive(Debug, Default)]
pub struct Comment {
    pub aliases: Vec<(Name, Span, Type)>,
    pub imports: Vec<Import>,
    pub ty: Option<Type>,
    /// Names of types it uses, to check that they exist.
    pub uses: Vec<(Name, Span)>,
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    end: usize,
    /// Of the last token.
    last: usize,
    out: Comment,
}

/// Parses a comment: the bytes `span` of `src`, or a whole text without `#:`.
pub fn parse_comment(src: &str, span: Span) -> Result<Comment, Error> {
    let (pos, end) = (span.start as usize, span.end as usize);
    let mut p = Parser { src, pos, end, last: pos, out: Comment::default() };
    loop {
        p.skip();
        if p.pos == p.end {
            return Ok(p.out);
        }
        let start = p.pos;
        let word = p.word();
        if word == Some("type") {
            let (name, span) = p.type_name()?;
            p.expect("=")?;
            let ty = p.ty()?;
            p.out.aliases.push((name, span, ty));
        } else if word == Some("import") {
            let mut names = vec![p.type_name()?];
            while p.eat(",") {
                names.push(p.type_name()?);
            }
            p.expect("from")?;
            p.skip();
            let at = p.pos;
            let len = p.rest().find(char::is_whitespace).unwrap_or(p.rest().len());
            let path = &p.rest()[..len];
            if !path.starts_with("./") && !path.starts_with("../") {
                return p.error_at(at, "expected a path that starts with ./ or ../");
            }
            p.pos += len;
            p.last = p.pos;
            p.out.imports.push(Import { names, path: path.into(), span: Span::new(at, p.pos) });
        } else if p.out.ty.is_some() {
            return p.error_at(start, "expected an operator or the end of the type");
        } else {
            p.pos = start;
            p.out.ty = Some(p.ty()?);
        }
    }
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..self.end]
    }

    /// Spaces, and `#:` at the start of lines.
    fn skip(&mut self) {
        loop {
            let rest = self.rest();
            let trimmed = rest.trim_start();
            let after = trimmed.strip_prefix("#:").unwrap_or(trimmed);
            if after.len() == rest.len() {
                return;
            }
            self.pos = self.end - after.len();
        }
    }

    fn error_at<T>(&self, at: usize, message: impl Into<String>) -> Result<T, Error> {
        let len = self.src[at..self.end].chars().next().map_or(0, char::len_utf8);
        Err(Error { span: Span::new(at, at + len), message: message.into() })
    }

    fn eat(&mut self, s: &str) -> bool {
        self.skip();
        let found = self.rest().starts_with(s);
        if found {
            self.pos += s.len();
            self.last = self.pos;
        }
        found
    }

    fn type_name(&mut self) -> Result<(Name, Span), Error> {
        self.skip();
        let at = self.pos;
        match self.word().filter(|n| n.starts_with(|c: char| c.is_ascii_uppercase())) {
            Some(name) => Ok((name.into(), Span::new(at, self.pos))),
            None => self.error_at(at, "expected a name that starts with a capital letter"),
        }
    }

    fn expect(&mut self, s: &str) -> Result<(), Error> {
        if self.eat(s) {
            return Ok(());
        }
        let what = match self.pos == self.end {
            true => "the end of the comment".into(),
            false => format!("{:?}", self.rest().chars().next().unwrap_or_default()),
        };
        let at = if self.pos == self.end { self.last } else { self.pos };
        self.error_at(at, format!("expected '{s}' in this type, found {what}"))
    }

    fn word(&mut self) -> Option<&'a str> {
        self.skip();
        let rest = self.rest();
        let len =
            rest.find(|c: char| !(c.is_ascii_alphanumeric() || "_-'".contains(c))).unwrap_or(rest.len());
        // `a->b`
        let len = if rest[..len].ends_with('-') && rest[len..].starts_with('>') { len - 1 } else { len };
        let word = &rest[..len];
        if !is_name(word) {
            return None;
        }
        self.pos += len;
        self.last = self.pos;
        Some(word)
    }

    fn text(&mut self) -> Result<Name, Error> {
        let start = self.pos;
        self.expect("\"")?;
        match self.rest().find(['"', '\n']) {
            Some(n) if self.rest()[n..].starts_with('"') => {
                let text = self.rest()[..n].into();
                self.pos += n + 1;
                self.last = self.pos;
                Ok(text)
            }
            _ => self.error_at(start, "this text has no end"),
        }
    }

    fn ty(&mut self) -> Result<Type, Error> {
        let left = self.union()?;
        Ok(if self.eat("->") { Type::fun(left, self.ty()?) } else { left })
    }

    fn union(&mut self) -> Result<Type, Error> {
        self.eat("|");
        let mut parts = vec![self.both()?];
        while self.eat("|") {
            parts.push(self.both()?);
        }
        Ok(if parts.len() == 1 { parts.remove(0) } else { Type::union(parts) })
    }

    fn both(&mut self) -> Result<Type, Error> {
        let mut t = self.atom()?;
        while self.eat("&") {
            t = Type::Both(Rc::new((t, self.atom()?)));
        }
        Ok(t)
    }

    fn atom(&mut self) -> Result<Type, Error> {
        self.skip();
        let start = self.pos;
        if self.rest().starts_with('"') {
            return Ok(Type::Text(self.text()?));
        }
        if self.eat("[") {
            let t = self.ty()?;
            self.expect("]")?;
            return Ok(Type::list(t));
        }
        if self.eat("(") {
            let t = self.ty()?;
            self.expect(")")?;
            return Ok(t);
        }
        if self.eat("{") {
            return self.record();
        }
        let Some(word) = self.word() else {
            return self.error_at(start, "expected a type");
        };
        Ok(match word {
            "Any" => Type::Any,
            "Never" => Type::Never,
            "Null" => Type::Null,
            "Bool" => Type::Bool,
            "Int" => Type::Int,
            "Float" => Type::Float,
            "String" => Type::Str,
            "Path" => Type::Path,
            "Fix" => Type::Fix(Rc::new(self.atom()?)),
            _ if word.starts_with(|c: char| c.is_ascii_uppercase()) => {
                self.out.uses.push((word.into(), Span::new(start, self.pos)));
                Type::Named(word.into())
            }
            _ => Type::Var(word.into()),
        })
    }

    fn record(&mut self) -> Result<Type, Error> {
        let mut r = Record::default();
        let mut seen = BTreeSet::new();
        while !self.eat("}") {
            if self.eat("...") {
                r.rest = Some(if self.eat(":") { self.ty()? } else { Type::Any });
                self.eat(",");
                self.expect("}")?;
                break;
            }
            self.skip();
            let start = self.pos;
            let name: Name = match self.rest().starts_with('"') {
                true => self.text()?,
                false => match self.word() {
                    Some(w) => w.into(),
                    None => return self.error_at(start, "expected the name of an attribute"),
                },
            };
            if !seen.insert(name.clone()) {
                return self.error_at(start, format!("attribute '{name}' is already there"));
            }
            let optional = self.eat("?");
            self.expect(":")?;
            r.fields.insert(name, Field { ty: self.ty()?, optional });
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        Ok(Type::record(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Comment, Error> {
        parse_comment(s, Span::new(0, s.len()))
    }

    #[test]
    fn syntax() {
        for (src, shown) in [
            (
                "#: { name : String, script:Path , doCheck? : Bool, } -> Drv",
                "{ doCheck? : Bool, name : String, script : Path } -> Drv",
            ),
            ("#: (a -> b)\n  #:   -> [a] -> [b]", "(a -> b) -> [a] -> [b]"),
            ("a->b", "a -> b"),
            ("| \"x\" | \"a b\" | Null", "\"x\" | \"a b\" | Null"),
            ("[Int | (Int -> Int)]", "[Int | (Int -> Int)]"),
            ("{ ... }", "{ ... }"),
            ("{ \"a b\" : Fix { a : Int }, ... : Drv }", "{ \"a b\" : Fix { a : Int }, ... : Drv }"),
            ("{}", "{ }"),
            ("String | \"x\"", "String"),
            ("(String)", "String"),
        ] {
            let t = parse(src).unwrap().ty.unwrap();
            assert_eq!(t.to_string(), shown);
            assert_eq!(parse(shown).unwrap().ty.unwrap(), t);
        }
        let c = parse("#: type A = Int\n#: type B = [A]\n#:   | Null\n#: B -> A").unwrap();
        assert_eq!(
            c.aliases.iter().map(|a| format!("{} = {}", a.0, a.2)).collect::<Vec<_>>(),
            ["A = Int", "B = [A] | Null"]
        );
        assert_eq!((c.ty.unwrap().to_string(), c.uses.len()), ("B -> A".into(), 3));
        assert!(parse("#:").unwrap().ty.is_none());
    }

    #[test]
    fn syntax_errors() {
        for (src, at, message) in [
            ("Int Int", 4, "expected an operator or the end of the type"),
            ("{ a : }", 6, "expected a type"),
            ("{ a Int }", 4, "expected ':' in this type, found 'I'"),
            ("[Int", 4, "expected ']' in this type, found the end of the comment"),
            ("\"a", 0, "this text has no end"),
            ("{ a : Int, a : Int }", 11, "attribute 'a' is already there"),
            ("type a = Int", 5, "expected a name that starts with a capital letter"),
        ] {
            let e = parse(src).unwrap_err();
            assert_eq!((e.span.start, e.message.as_str()), (at, message), "{src}");
        }
    }
}
