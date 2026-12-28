//! Values as text, the way `nix-instantiate --eval` prints them.

use crate::value::{Attrs, CtxElem, Sym, Value};
use crate::{Eval, R};
use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;

impl Eval {
    /// A value as a Nix expression, as far as it is evaluated.
    pub fn show(&self, v: &Value) -> String {
        let mut out = String::new();
        show(v, usize::MAX, &mut HashSet::new(), &mut out);
        out
    }

    /// All of a value for people, as `nix eval` prints it: evaluated as far as
    /// possible, with only the paths of derivations.
    pub fn present(&self, v: &Value) -> R<String> {
        let mut out = String::new();
        self.present_in(&self.force(v)?, &mut HashSet::new(), &mut out)?;
        Ok(out)
    }

    fn present_in(&self, v: &Value, seen: &mut Seen, out: &mut String) -> R<()> {
        let at = |pos| match self.locate(pos) {
            Some((file, line, column)) => format!(" @ {file}:{line}:{column}"),
            None => String::new(),
        };
        match v {
            Value::List(list) if !list.is_empty() => {
                if !seen.insert(Rc::as_ptr(list).cast()) {
                    out.push_str("«repeated»");
                    return Ok(());
                }
                out.push_str("[ ");
                for v in list.iter() {
                    self.present_item(v, seen, out)?;
                    out.push(' ');
                }
                out.push(']');
            }
            Value::Attrs(set) if self.is_derivation(set).unwrap_or(false) => {
                let path = set.get(Sym::new("drvPath")).map(|path| self.to_text(path));
                let path = path.transpose()?.unwrap_or("???".into());
                let _ = write!(out, "«derivation {path}»");
            }
            Value::Attrs(set) if !set.is_empty() => {
                if !seen.insert(Rc::as_ptr(set).cast()) {
                    out.push_str("«repeated»");
                    return Ok(());
                }
                out.push_str("{ ");
                for a in set.by_name() {
                    show_name(a.name, out);
                    out.push_str(" = ");
                    self.present_item(&a.value, seen, out)?;
                    out.push_str("; ");
                }
                out.push('}');
            }
            Value::Lambda(f) => {
                let name = f.code.name.map_or(String::new(), |name| format!(" {}", name.name()));
                let _ = write!(out, "«lambda{name}{}»", at(f.code.pos));
            }
            Value::Builtin(b) => drop(write!(out, "«primop {}»", b.name.trim_start_matches(['_', '=']))),
            Value::Partial(_) => out.push_str("«partially applied primop»"),
            v => show(v, usize::MAX, &mut HashSet::new(), out),
        }
        Ok(())
    }

    fn present_item(&self, v: &Value, seen: &mut Seen, out: &mut String) -> R<()> {
        match self.force(v) {
            Ok(v) => self.deeper(|| self.present_in(&v, seen, out)),
            Err(e) if matches!(e.code, "eval.error" | "eval.throw" | "eval.assert" | "eval.abort") => {
                let _ = write!(out, "«error: {}»", e.message);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// What it is, for messages: `an integer: 3`.
    pub fn describe(&self, v: &Value) -> String {
        let mut out = v.kind();
        if let Value::Int(_) | Value::Str(_) | Value::Attrs(_) | Value::List(_) | Value::Path(_) = v {
            out += ": ";
            show(v, 80, &mut HashSet::new(), &mut out);
        }
        out
    }

    /// The text of `v`, which must be a string, or something with an
    /// `outPath` and so on.
    pub fn to_text(&self, v: &Value) -> R<String> {
        Ok(self.to_text_and_context(v)?.0)
    }

    /// The text, and what it refers to in the store.
    pub fn to_text_and_context(&self, v: &Value) -> R<(String, BTreeSet<CtxElem>)> {
        let how = crate::eval::Coerce { more: false, copy: false };
        let (mut out, mut ctx) = (Vec::new(), None);
        self.coerce(v, how, &mut out, &mut ctx)?;
        Ok((String::from_utf8_lossy(&out).into_owned(), ctx.map(|ctx| (*ctx).clone()).unwrap_or_default()))
    }
}

/// Lists and sets that were shown already.
type Seen = HashSet<*const ()>;

/// Stops once `out` is longer than `limit`.
fn show(v: &Value, limit: usize, seen: &mut Seen, out: &mut String) {
    if out.len() > limit {
        out.push('…');
        return;
    }
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(n) => drop(write!(out, "{n}")),
        Value::Float(n) => out.push_str(&general(*n)),
        Value::Str(s) => quote(&s.text(), out),
        Value::Path(p) => out.push_str(p),
        Value::List(list) if !list.is_empty() && !seen.insert(Rc::as_ptr(list).cast()) => {
            out.push_str("«repeated»");
        }
        Value::Attrs(set) if !set.is_empty() && !seen.insert(Rc::as_ptr(set).cast()) => {
            out.push_str("«repeated»");
        }
        Value::List(list) => {
            out.push_str("[ ");
            for v in list.iter() {
                show(v, limit, seen, out);
                if out.ends_with('…') {
                    return;
                }
                out.push(' ');
            }
            out.push(']');
        }
        Value::Attrs(set) => attrs(set, limit, seen, out),
        Value::Lambda(_) => out.push_str("<LAMBDA>"),
        Value::Builtin(_) => out.push_str("<PRIMOP>"),
        Value::Partial(_) => out.push_str("<PRIMOP-APP>"),
        Value::Thunk(t) => match t.done() {
            Some(v) => show(&v, limit, seen, out),
            None => out.push_str("<CODE>"),
        },
    }
}

fn attrs(set: &Attrs, limit: usize, seen: &mut Seen, out: &mut String) {
    out.push_str("{ ");
    for a in set.by_name() {
        show_name(a.name, out);
        out.push_str(" = ");
        show(&a.value, limit, seen, out);
        if out.ends_with('…') {
            return;
        }
        out.push_str("; ");
    }
    out.push('}');
}

fn show_name(name: Sym, out: &mut String) {
    const KEYWORDS: [&str; 9] = ["if", "then", "else", "assert", "with", "let", "in", "rec", "inherit"];
    let name = name.name();
    let start = |c: char| c.is_ascii_alphabetic() || c == '_';
    let plain = name.starts_with(start)
        && name.chars().all(|c| start(c) || c.is_ascii_digit() || c == '-' || c == '\'')
        && !KEYWORDS.contains(&name);
    if plain { out.push_str(name) } else { quote(name, out) }
}

fn quote(s: &str, out: &mut String) {
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// As C's `%g`: six digits.
pub fn general(n: f64) -> String {
    if !n.is_finite() {
        let sign = if n.is_sign_negative() { "-" } else { "" };
        return format!("{sign}{}", if n.is_nan() { "nan" } else { "inf" });
    }
    let scientific = format!("{n:.5e}");
    let (digits, exponent) = scientific.split_once('e').expect("it has an exponent");
    let exponent: i32 = exponent.parse().expect("a number");
    let trim = |s: &str| match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_owned(),
        false => s.to_owned(),
    };
    if (-4..6).contains(&exponent) {
        return trim(&format!("{n:.*}", (5 - exponent) as usize));
    }
    format!("{}{}", trim(digits), short_exponent(exponent))
}

/// `e+07`, as C writes it.
pub fn short_exponent(exponent: i32) -> String {
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("e{sign}{:02}", exponent.abs())
}
