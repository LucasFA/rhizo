//! Where names are defined, for editors and for `uses`.

use std::rc::Rc;

use crate::ast::{AttrName, AttrNameKind, Attrs, Expr, Kind, Lambda, Name, Value};
use crate::{File, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum Definition {
    Here(Span),
    /// A path, as written.
    Path(Rc<str>),
}

/// What the name or path at a byte of a file refers to, as far as the file
/// itself says.
pub fn definition(file: &File, at: u32) -> Option<Definition> {
    Finder { at, found: None }.search(&file.root)
}

/// Names around an expression: a list of scopes, innermost first.
#[derive(Clone, Default)]
pub(crate) struct Env<'a>(Option<Rc<(Scope<'a>, Env<'a>)>>);

#[derive(Clone, Copy)]
pub(crate) enum Scope<'a> {
    /// A `rec` or `let`.
    Set(&'a Attrs),
    Lambda(&'a Lambda),
    /// `with e;`, which `lookup` leaves out: what `e` has is often not known.
    With(&'a Expr),
}

/// Where something is defined, and what as, if that is an expression.
pub(crate) struct Def<'a> {
    span: Span,
    pub value: Option<(&'a Expr, Env<'a>)>,
    /// `e` of `inherit (e) …`, if what that has isn't known.
    pub from: Option<(&'a Expr, Env<'a>)>,
}

/// `let a = b; b = a; in a`, or nearly as bad.
const DEEP: usize = 32;

impl<'a> Env<'a> {
    pub fn with(&self, scope: Scope<'a>) -> Env<'a> {
        Env(Some(Rc::new((scope, self.clone()))))
    }

    /// The names that the values of a set can use.
    pub fn inside(&self, set: &'a Attrs) -> Env<'a> {
        if set.rec { self.with(Scope::Set(set)) } else { self.clone() }
    }

    /// The scopes, innermost first, each with what is around it.
    pub fn scopes(&self) -> impl Iterator<Item = &(Scope<'a>, Env<'a>)> {
        std::iter::successors(self.0.as_deref(), |scope| scope.1.0.as_deref())
    }

    pub fn lookup(&self, name: &Name, depth: usize) -> Option<Def<'a>> {
        let mut env = self;
        while let Some(scope) = &env.0 {
            let found = match scope.0 {
                Scope::Set(set) => attr(set, name, &scope.1, env, depth),
                Scope::Lambda(l) => {
                    let arg = l.arg.iter().map(|(name, span)| (name, *span));
                    let formals = l.formals.iter().flat_map(|f| &f.list).map(|f| (&f.name, f.span));
                    let mut all = arg.chain(formals);
                    all.find(|(n, _)| *n == name).map(|(_, span)| Def { span, value: None, from: None })
                }
                Scope::With(_) => None,
            };
            if found.is_some() {
                return found;
            }
            env = &scope.1;
        }
        None
    }
}

/// An attribute of a set whose values see `inner`.
fn attr<'a>(set: &'a Attrs, name: &Name, outer: &Env<'a>, inner: &Env<'a>, depth: usize) -> Option<Def<'a>> {
    let attr = set.attrs.get(name)?;
    let mut from = None;
    let origin = match &attr.value {
        Value::Expr(e) => return Some(Def { span: attr.span, value: Some((e, inner.clone())), from }),
        _ if depth > DEEP => None,
        Value::Inherit => outer.lookup(name, depth + 1),
        Value::InheritFrom(i) => {
            from = Some((&set.from[*i], inner.clone()));
            literal(&set.from[*i], inner, depth + 1).and_then(|(set, env)| member(set, name, &env, depth + 1))
        }
    };
    // It may come from something that isn't known.
    Some(origin.unwrap_or(Def { span: attr.span, value: None, from }))
}

fn member<'a>(set: &'a Attrs, name: &Name, env: &Env<'a>, depth: usize) -> Option<Def<'a>> {
    attr(set, name, env, &env.inside(set), depth)
}

/// The set literal that an expression is, and what is around that.
pub(crate) fn literal<'a>(e: &'a Expr, env: &Env<'a>, depth: usize) -> Option<(&'a Attrs, Env<'a>)> {
    if depth > DEEP {
        return None;
    }
    let def = match &e.kind {
        Kind::Attrs(set) => return Some((set, env.clone())),
        Kind::Typed(_, e) => return literal(e, env, depth + 1),
        Kind::Var(name) => env.lookup(name, depth + 1)?,
        Kind::Select(from, path, _) => select(from, path, env, depth + 1)?,
        _ => return None,
    };
    let (value, env) = def.value?;
    literal(value, &env, depth + 1)
}

/// What `from.a.b` is.
pub(crate) fn select<'a>(
    from: &'a Expr,
    path: &'a [AttrName],
    env: &Env<'a>,
    depth: usize,
) -> Option<Def<'a>> {
    let (last, path) = path.split_last()?;
    let (set, env) = match path {
        [] => literal(from, env, depth)?,
        path => {
            let (value, env) = select(from, path, env, depth)?.value?;
            literal(value, &env, depth)?
        }
    };
    let AttrNameKind::Static(name) = &last.kind else { return None };
    member(set, name, &env, depth)
}

struct Finder {
    at: u32,
    found: Option<Definition>,
}

impl Finder {
    fn search(mut self, root: &Expr) -> Option<Definition> {
        self.expr(root, &Env::default());
        self.found
    }

    fn is_at(&self, span: Span) -> bool {
        span.start <= self.at && self.at <= span.end
    }

    fn found(&mut self, def: Option<Def>) {
        self.found = def.map(|def| Definition::Here(def.span));
    }

    fn expr<'a>(&mut self, e: &'a Expr, env: &Env<'a>) {
        // Sets that are written in parts (`a.b = 1; a.c = 2;`) have the span
        // of the first.
        if !self.is_at(e.span) && !matches!(e.kind, Kind::Attrs(_)) {
            return;
        }
        match &e.kind {
            Kind::Var(name) => self.found(env.lookup(name, 0)),
            Kind::Path(path) => self.found = Some(Definition::Path(path.clone())),
            Kind::Int(_) | Kind::Float(_) | Kind::Str(_) | Kind::SearchPath(_) | Kind::CurPos => {}
            Kind::Concat { parts, .. } => parts.iter().for_each(|e| self.expr(e, env)),
            Kind::List(all) => all.iter().for_each(|e| self.expr(e, env)),
            Kind::Attrs(set) => self.attrs(set, env, &env.inside(set)),
            Kind::Let(set, body) => {
                let inner = env.with(Scope::Set(set));
                self.attrs(set, env, &inner);
                self.expr(body, &inner);
            }
            Kind::Select(from, path, default) => {
                self.expr(from, env);
                self.path(from, path, env);
                default.iter().for_each(|e| self.expr(e, env));
            }
            Kind::HasAttr(from, path) => {
                self.expr(from, env);
                self.path(from, path, env);
            }
            Kind::Lambda(l) => {
                let inner = env.with(Scope::Lambda(l));
                let defaults = l.formals.iter().flat_map(|f| &f.list).filter_map(|f| f.default.as_ref());
                defaults.for_each(|e| self.expr(e, &inner));
                self.expr(&l.body, &inner);
            }
            Kind::Call(f, args) => {
                self.expr(f, env);
                args.iter().for_each(|e| self.expr(e, env));
            }
            Kind::With(a, b) | Kind::Assert(a, b) => {
                self.expr(a, env);
                self.expr(b, env);
            }
            Kind::If(all) => all.iter().for_each(|e| self.expr(e, env)),
            Kind::Bin(_, all) => all.iter().for_each(|e| self.expr(e, env)),
            Kind::Not(e) | Kind::Neg(e) | Kind::Typed(_, e) => self.expr(e, env),
        }
    }

    fn path<'a>(&mut self, from: &'a Expr, path: &'a [AttrName], env: &Env<'a>) {
        for (i, name) in path.iter().enumerate() {
            match &name.kind {
                AttrNameKind::Dynamic(e) => self.expr(e, env),
                AttrNameKind::Static(_) if self.is_at(name.span) => {
                    self.found(select(from, &path[..=i], env, 0));
                }
                AttrNameKind::Static(_) => {}
            }
        }
    }

    fn attrs<'a>(&mut self, set: &'a Attrs, outer: &Env<'a>, inner: &Env<'a>) {
        for (name, a) in &set.attrs {
            match &a.value {
                Value::Expr(e) => self.expr(e, inner),
                _ if self.is_at(a.span) => self.found(attr(set, name, outer, inner, 0)),
                _ => {}
            }
        }
        set.from.iter().for_each(|e| self.expr(e, inner));
        for (name, value) in &set.dynamic {
            self.expr(name, inner);
            self.expr(value, inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `|` is where to look, and what is found is given with what follows it.
    fn finds(src: &str, expected: &str) {
        let at = src.find('|').unwrap();
        let src = src.replacen('|', "", 1);
        let file = crate::parse(&src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
        let found = match definition(&file, at as u32) {
            Some(Definition::Here(span)) => src[span.start as usize..].to_owned(),
            Some(Definition::Path(p)) => p.to_string(),
            None => String::new(),
        };
        assert!(found.starts_with(expected) && found.is_empty() == expected.is_empty(), "{src}: {found}");
    }

    #[test]
    fn definitions() {
        finds("let a = 1; b = a; in |b", "b = a");
        finds("let a = 1; in let a = 2; in |a", "a = 2");
        finds("let a = 1; in { a = |a; }", "a = 1");
        finds("let a = 1; in rec { a = 3; b = |a; }", "a = 3");
        finds("x: { y ? |x, z }: z", "x: {");
        finds("{ y, z }: \"${z.a or |y}\"", "y, z");
        finds("{ y, ... } @ all: al|l.y", "all: ");
        finds("let s = { a.b = 1; a.c = 2; }; in s.a.|c", "a.c = 2");
        finds("let s = { a.b = 1; }; in s.|a.b", "a.b = 1");
        finds("let s = rec { a = { x = 1; }; b = a; }; t = s; in t.b.|x", "x = 1");
        finds("let s = { a = 1; }; inherit (s) a; in |a", "a = 1");
        finds("let s = { a = 1; }; in { inherit (s) |a; }", "a = 1");
        finds("a: { inherit |a; }", "a: {");
        finds("{ pkgs }: let inherit (pkgs) lib; in l|ib", "lib; in");
        finds("import ./a/|b.nix", "./a/b.nix");
        finds("let a = b; b = a; in a.|x", "");
        finds("with { a = 1; }; |b", "");
        finds("let a = 1; in |2", "");
    }
}
