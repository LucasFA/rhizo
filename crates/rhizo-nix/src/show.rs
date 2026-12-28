//! Prints a syntax tree as `nix-instantiate --parse` does, to compare the two.

use crate::ast::*;
use std::collections::BTreeMap;
use std::fmt::Write;

/// `dir` is where relative paths start, and `home` is for `~/`.
pub fn show(e: &Expr, dir: &str, home: &str) -> String {
    let mut s = Shower { out: String::new(), dir, home };
    s.expr(e);
    s.out
}

struct Shower<'a> {
    out: String,
    dir: &'a str,
    home: &'a str,
}

fn quoted(s: &str) -> String {
    let mut out = String::from("\"");
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' if it.peek() == Some(&'{') => out.push_str("\\$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn ident(s: &str) -> String {
    let word = |c: char| c.is_ascii_alphanumeric() || "_'-".contains(c);
    let plain = s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.chars().all(word);
    let keyword = ["if", "then", "else", "assert", "with", "let", "in", "rec", "inherit"].contains(&s);
    if plain && !keyword { s.into() } else { quoted(s) }
}

/// `%g` of C.
fn float(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    let sci = format!("{n:.5e}");
    let (mantissa, exp) = sci.split_once('e').expect("has an exponent");
    let exp: i32 = exp.parse().expect("a number");
    let trim = |s: &str| {
        if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').into() } else { s.to_owned() }
    };
    if (-4..6).contains(&exp) {
        trim(&format!("{n:.*}", (5 - exp) as usize))
    } else {
        format!("{}e{}{:02}", trim(mantissa), if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// `path` without `.`, `..` and repeated slashes. A slash at the end stays.
fn absolute(dir: &str, path: &str) -> String {
    let full = if path.starts_with('/') { path.to_owned() } else { format!("{dir}/{path}") };
    let mut parts = Vec::new();
    for part in full.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let end = if path.len() > 1 && path.ends_with('/') { "/" } else { "" };
    format!("/{}{end}", parts.join("/"))
}

impl Shower<'_> {
    fn put(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn call(&mut self, f: &str, args: [&Expr; 2]) {
        write!(self.out, "({f} ").expect("a string");
        self.expr(args[0]);
        self.put(" ");
        self.expr(args[1]);
        self.put(")");
    }

    fn path(&mut self, path: &[AttrName]) {
        for (i, name) in path.iter().enumerate() {
            if i > 0 {
                self.put(".");
            }
            match &name.kind {
                AttrNameKind::Static(s) => self.put(&ident(s)),
                AttrNameKind::Dynamic(e) => {
                    self.put("\"${");
                    self.expr(e);
                    self.put("}\"");
                }
            }
        }
    }

    fn bindings(&mut self, set: &Attrs) {
        let mut inherited = String::new();
        let mut from: BTreeMap<usize, String> = BTreeMap::new();
        for (name, attr) in &set.attrs {
            let names = match attr.value {
                Value::Expr(_) => continue,
                Value::Inherit => &mut inherited,
                Value::InheritFrom(i) => from.entry(i).or_default(),
            };
            names.push(' ');
            names.push_str(&ident(name));
        }
        if !inherited.is_empty() {
            write!(self.out, "inherit{inherited}; ").expect("a string");
        }
        for (i, names) in from {
            self.put("inherit (");
            self.expr(&set.from[i]);
            write!(self.out, "){names}; ").expect("a string");
        }
        for (name, attr) in &set.attrs {
            if let Value::Expr(e) = &attr.value {
                write!(self.out, "{} = ", ident(name)).expect("a string");
                self.expr(e);
                self.put("; ");
            }
        }
        for (name, value) in &set.dynamic {
            self.put("\"${");
            self.expr(name);
            self.put("}\" = ");
            self.expr(value);
            self.put("; ");
        }
    }

    fn lambda(&mut self, l: &Lambda) {
        self.put("(");
        if let Some(f) = &l.formals {
            self.put("{ ");
            let mut list: Vec<_> = f.list.iter().collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            for (i, formal) in list.iter().enumerate() {
                if i > 0 {
                    self.put(", ");
                }
                self.put(&ident(&formal.name));
                if let Some(d) = &formal.default {
                    self.put(" ? ");
                    self.expr(d);
                }
            }
            if f.ellipsis {
                self.put(if list.is_empty() { "..." } else { ", ..." });
            }
            self.put(" }");
            if l.arg.is_some() {
                self.put(" @ ");
            }
        }
        if let Some((name, _)) = &l.arg {
            self.put(&ident(name));
        }
        self.put(": ");
        self.expr(&l.body);
        self.put(")");
    }

    fn joined(&mut self, parts: &[Expr]) {
        self.put("(");
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                self.put(" + ");
            }
            self.expr(part);
        }
        self.put(")");
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            Kind::Var(name) => self.put(&ident(name)),
            Kind::Int(n) => self.put(&n.to_string()),
            Kind::Float(n) => self.put(&float(*n)),
            Kind::Str(s) => self.put(&quoted(s)),
            Kind::Path(p) => {
                let path = match p.strip_prefix('~') {
                    Some(rest) => format!("{}{rest}", self.home),
                    None => absolute(self.dir, p),
                };
                self.put(&path);
            }
            Kind::SearchPath(p) => {
                write!(self.out, "(__findFile __nixPath {})", quoted(p)).expect("a string");
            }
            Kind::Concat { parts, .. } => self.joined(parts),
            Kind::Attrs(set) => {
                self.put(if set.rec { "rec { " } else { "{ " });
                self.bindings(set);
                self.put("}");
            }
            Kind::List(list) => {
                self.put("[ ");
                for e in list {
                    self.put("(");
                    self.expr(e);
                    self.put(") ");
                }
                self.put("]");
            }
            Kind::Select(from, path, default) => {
                self.put("(");
                self.expr(from);
                self.put(").");
                self.path(path);
                if let Some(d) = default {
                    self.put(" or (");
                    self.expr(d);
                    self.put(")");
                }
            }
            Kind::HasAttr(from, path) => {
                self.put("((");
                self.expr(from);
                self.put(") ? ");
                self.path(path);
                self.put(")");
            }
            Kind::Lambda(l) => self.lambda(l),
            Kind::Call(f, args) => {
                self.put("(");
                self.expr(f);
                for a in args {
                    self.put(" ");
                    self.expr(a);
                }
                self.put(")");
            }
            Kind::Let(binds, body) => {
                self.put("(let ");
                self.bindings(binds);
                self.put("in ");
                self.expr(body);
                self.put(")");
            }
            Kind::With(set, body) => {
                self.put("(with ");
                self.expr(set);
                self.put("; ");
                self.expr(body);
                self.put(")");
            }
            Kind::If(parts) => {
                for (word, e) in ["(if ", " then ", " else "].iter().zip(parts.iter()) {
                    self.put(word);
                    self.expr(e);
                }
                self.put(")");
            }
            Kind::Assert(cond, body) => {
                self.put("assert ");
                self.expr(cond);
                self.put("; ");
                self.expr(body);
            }
            Kind::Not(e) => {
                self.put("(! ");
                self.expr(e);
                self.put(")");
            }
            Kind::Neg(e) => {
                self.put("(__sub 0 ");
                self.expr(e);
                self.put(")");
            }
            Kind::Bin(op, sides) => {
                let [a, b] = &**sides;
                let infix = match op {
                    Op::Impl => "->",
                    Op::Or => "||",
                    Op::And => "&&",
                    Op::Eq => "==",
                    Op::NotEq => "!=",
                    Op::Update => "//",
                    Op::Concat => "++",
                    Op::Add => "+",
                    Op::Sub => return self.call("__sub", [a, b]),
                    Op::Mul => return self.call("__mul", [a, b]),
                    Op::Div => return self.call("__div", [a, b]),
                    Op::Less => return self.call("__lessThan", [a, b]),
                    Op::Greater => return self.call("__lessThan", [b, a]),
                    Op::LessEq | Op::GreaterEq => {
                        self.put("(! ");
                        let args = if *op == Op::LessEq { [b, a] } else { [a, b] };
                        self.call("__lessThan", args);
                        self.put(")");
                        return;
                    }
                };
                self.put("(");
                self.expr(a);
                write!(self.out, " {infix} ").expect("a string");
                self.expr(b);
                self.put(")");
            }
            Kind::CurPos => self.put("__curPos"),
            Kind::Typed(_, e) => self.expr(e),
        }
    }
}
